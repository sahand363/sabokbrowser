#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Sabok: a tiny browser with tabs that spots video and audio on any page and saves them.

mod download;
mod media;

use media::{Detected, Kind, Media};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Fullscreen, Icon, Window, WindowBuilder},
};
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

/// Tab strip (36) + toolbar (44).
const BAR: f64 = 80.0;
const PANEL: f64 = 340.0;
const HOME: &str = "https://duckduckgo.com/";

enum UserEvent {
    // From a tab (first field is the tab id).
    Found(u64, Detected, Vec<(String, String)>),
    Segment(u64, String),
    YtStream(u64),
    PageIpc(u64, String),
    Url(u64, String),
    Title(u64, String),
    NewWindow(u64, String),
    Fullscreen(u64, bool),
    // From the toolbar/panel.
    Ipc(String),
    // From downloads (first field is the media id).
    Cookies(u64, Option<String>),
    Progress(u64, f64, u64),
    Done(u64, String),
    Failed(u64, String),
}

// ---------- settings ----------

fn config_path() -> PathBuf {
    download::data_dir().join("config.json")
}

fn default_folder() -> PathBuf {
    // The real Downloads folder (it may be moved to another drive or OneDrive).
    dirs::download_dir()
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Downloads")))
        .unwrap_or_else(|| ".".into())
        .join("Sabok")
}

fn load_folder() -> PathBuf {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["folder"].as_str().map(PathBuf::from))
        .unwrap_or_else(default_folder)
}

fn save_folder(p: &std::path::Path) {
    let _ = std::fs::create_dir_all(download::data_dir());
    let _ = std::fs::write(config_path(), serde_json::json!({ "folder": p }).to_string());
}

// ---------- helpers ----------

fn to_url(input: &str) -> String {
    let s = input.trim();
    if s.contains("://") || s.starts_with("about:") {
        return s.to_string();
    }
    if !s.contains(' ') && s.contains('.') {
        return format!("https://{s}");
    }
    let q: String = url::form_urlencoded::byte_serialize(s.as_bytes()).collect();
    format!("https://duckduckgo.com/?q={q}")
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn clean_title(t: &str) -> String {
    let mut t = t.trim().trim_end_matches(" - YouTube").trim();
    // Drop a notification counter such as "(3) " in front of the title.
    if let Some(rest) = t.strip_prefix('(') {
        if let Some((n, after)) = rest.split_once(") ") {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '+') {
                t = after.trim();
            }
        }
    }
    t.to_string()
}

fn open_folder(p: &std::path::Path) {
    let _ = std::fs::create_dir_all(p);
    let _ = std::process::Command::new("explorer").arg(p).spawn();
}

/// Opens Explorer with the file selected. The argument must reach explorer as
/// /select,"C:\path with spaces\file.mp4" exactly, so it is passed raw.
fn reveal(p: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{p}\"")).spawn();
    }
    #[cfg(not(windows))]
    let _ = p;
}

fn dir_of(u: &str) -> String {
    let base = u.split(['?', '#']).next().unwrap_or(u);
    match base.rfind('/') {
        Some(i) => base[..=i].to_string(),
        None => base.to_string(),
    }
}

fn host_of(u: &str) -> String {
    url::Url::parse(u).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default()
}

struct Tab {
    id: u64,
    wv: WebView,
    url: String,
    title: String,
}

fn layout(window: &Window, ui: &WebView, tab: Option<&Tab>, panel_open: bool, fullscreen: bool) {
    let scale = window.scale_factor();
    let size: LogicalSize<f64> = window.inner_size().to_logical(scale);
    let _ = ui.set_bounds(Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: LogicalSize::new(size.width, size.height).into(),
    });
    let Some(tab) = tab else { return };
    let (y, w, h) = if fullscreen {
        (0.0, size.width, size.height)
    } else {
        let w = if panel_open { (size.width - PANEL).max(100.0) } else { size.width };
        (BAR, w, (size.height - BAR).max(50.0))
    };
    let _ = tab.wv.set_bounds(Rect {
        position: LogicalPosition::new(0.0, y).into(),
        size: LogicalSize::new(w, h).into(),
    });
}

/// Listen to the page's network traffic (frames included), its address changes
/// (YouTube navigates without reloading) and its fullscreen requests.
#[cfg(windows)]
fn hook_webview(wv: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) -> windows_core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2HttpRequestHeaders, ICoreWebView2HttpResponseHeaders, ICoreWebView2_2};
    use webview2_com::{
        take_pwstr, ContainsFullScreenElementChangedEventHandler, SourceChangedEventHandler,
        WebResourceResponseReceivedEventHandler,
    };
    use windows_core::{Interface, BOOL, HSTRING, PWSTR};
    use wry::WebViewExtWindows;

    fn resp_header(h: &ICoreWebView2HttpResponseHeaders, name: &str) -> Option<String> {
        let mut v = PWSTR::null();
        unsafe { h.GetHeader(&HSTRING::from(name), &mut v) }.ok()?;
        Some(take_pwstr(v))
    }
    fn req_header(h: &ICoreWebView2HttpRequestHeaders, name: &str) -> Option<String> {
        let mut v = PWSTR::null();
        unsafe { h.GetHeader(&HSTRING::from(name), &mut v) }.ok()?;
        Some(take_pwstr(v))
    }

    let core = wv.webview();
    let core2: ICoreWebView2_2 = core.cast()?;
    let mut token = 0i64;

    let p = proxy.clone();
    let handler = WebResourceResponseReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let (req, resp) = unsafe { (args.Request()?, args.Response()?) };
        let uri = {
            let mut s = PWSTR::null();
            unsafe { req.Uri(&mut s)? };
            take_pwstr(s)
        };
        if media::is_youtube_stream(&uri) {
            let _ = p.send_event(UserEvent::YtStream(tab));
            return Ok(());
        }
        let mut status = 0i32;
        unsafe { resp.StatusCode(&mut status)? };
        let rh = unsafe { resp.Headers()? };
        let ct = resp_header(&rh, "Content-Type").unwrap_or_default();
        if media::is_segment(&uri, &ct) {
            let _ = p.send_event(UserEvent::Segment(tab, uri));
            return Ok(());
        }
        let cl = resp_header(&rh, "Content-Length").and_then(|v| v.trim().parse().ok());
        let cr = resp_header(&rh, "Content-Range").and_then(|v| v.rsplit('/').next().and_then(|t| t.trim().parse().ok()));
        let r = media::Response { url: &uri, status, content_type: &ct, content_length: cl, content_range_total: cr };
        if let Some(d) = media::detect(&r) {
            let mut headers = Vec::new();
            if let Ok(qh) = unsafe { req.Headers() } {
                for name in ["Referer", "Origin", "Cookie", "User-Agent", "Accept-Language", "Authorization"] {
                    if let Some(v) = req_header(&qh, name) {
                        headers.push((name.to_string(), v));
                    }
                }
            }
            let _ = p.send_event(UserEvent::Found(tab, d, headers));
        }
        Ok(())
    }));
    unsafe { core2.add_WebResourceResponseReceived(&handler, &mut token)? };

    let p = proxy.clone();
    let src = SourceChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(s) = sender {
            let mut u = PWSTR::null();
            unsafe { s.Source(&mut u)? };
            let _ = p.send_event(UserEvent::Url(tab, take_pwstr(u)));
        }
        Ok(())
    }));
    unsafe { core.add_SourceChanged(&src, &mut token)? };

    let p = proxy;
    let fs = ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(s) = sender {
            let mut b = BOOL::default();
            unsafe { s.ContainsFullScreenElement(&mut b)? };
            let _ = p.send_event(UserEvent::Fullscreen(tab, b.as_bool()));
        }
        Ok(())
    }));
    unsafe { core.add_ContainsFullScreenElementChanged(&fs, &mut token)? };
    Ok(())
}

#[cfg(not(windows))]
fn hook_webview(_wv: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) -> Result<(), ()> {
    Ok(())
}

/// Copies the YouTube cookies of Sabok's profile into a cookies.txt for yt-dlp,
/// so a signed-in session carries over. Answers with UserEvent::Cookies.
#[cfg(windows)]
fn export_cookies(wv: &WebView, media_id: u64, proxy: EventLoopProxy<UserEvent>) -> bool {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2CookieList, ICoreWebView2_2};
    use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
    use windows_core::{Interface, BOOL, HSTRING, PWSTR};
    use wry::WebViewExtWindows;

    fn write(list: &ICoreWebView2CookieList, media_id: u64) -> Option<String> {
        let mut n = 0u32;
        unsafe { list.Count(&mut n) }.ok()?;
        let mut out = String::from("# Netscape HTTP Cookie File\n");
        for i in 0..n {
            let Ok(c) = (unsafe { list.GetValueAtIndex(i) }) else { continue };
            let text = |f: &dyn Fn(*mut PWSTR) -> windows_core::Result<()>| {
                let mut p = PWSTR::null();
                if f(&mut p).is_ok() && !p.is_null() { take_pwstr(p) } else { String::new() }
            };
            let name = text(&|p| unsafe { c.Name(p) });
            let value = text(&|p| unsafe { c.Value(p) });
            let domain = text(&|p| unsafe { c.Domain(p) });
            let path = text(&|p| unsafe { c.Path(p) });
            let mut expires = 0f64;
            let _ = unsafe { c.Expires(&mut expires) };
            let (mut http, mut secure) = (BOOL::default(), BOOL::default());
            let _ = unsafe { c.IsHttpOnly(&mut http) };
            let _ = unsafe { c.IsSecure(&mut secure) };
            if name.is_empty() || domain.is_empty() {
                continue;
            }
            let exp = if expires > 0.0 { expires as i64 } else { 0 };
            out.push_str(&format!(
                "{}{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                if http.as_bool() { "#HttpOnly_" } else { "" },
                domain,
                if domain.starts_with('.') { "TRUE" } else { "FALSE" },
                if path.is_empty() { "/" } else { &path },
                if secure.as_bool() { "TRUE" } else { "FALSE" },
                exp,
                name,
                value
            ));
        }
        let file = download::data_dir().join(format!("cookies-{media_id}.txt"));
        std::fs::create_dir_all(download::data_dir()).ok()?;
        std::fs::write(&file, out).ok()?;
        Some(file.display().to_string())
    }

    let Ok(core2) = wv.webview().cast::<ICoreWebView2_2>() else { return false };
    let Ok(mgr) = (unsafe { core2.CookieManager() }) else { return false };
    let handler = GetCookiesCompletedHandler::create(Box::new(move |_hr, list| {
        let path = list.as_ref().and_then(|l| write(l, media_id));
        let _ = proxy.send_event(UserEvent::Cookies(media_id, path));
        Ok(())
    }));
    unsafe { mgr.GetCookies(&HSTRING::from("https://www.youtube.com"), &handler) }.is_ok()
}

#[cfg(not(windows))]
fn export_cookies(_wv: &WebView, _media_id: u64, _proxy: EventLoopProxy<UserEvent>) -> bool {
    false
}

fn make_tab(window: &Window, ctx: &mut WebContext, proxy: &EventLoopProxy<UserEvent>, id: u64, url: &str) -> wry::Result<WebView> {
    let (p1, p2, p3, p4) = (proxy.clone(), proxy.clone(), proxy.clone(), proxy.clone());
    // No custom user agent: pages see the stock Microsoft Edge (Chromium) agent,
    // so YouTube and other sites treat Sabok as a full modern browser.
    let wv = WebViewBuilder::new_with_web_context(ctx)
        .with_url(url)
        .with_devtools(true)
        .with_autoplay(true)
        .with_visible(false)
        .with_initialization_script_for_main_only(include_str!("page.js"), false)
        .with_ipc_handler(move |req| {
            let _ = p4.send_event(UserEvent::PageIpc(id, req.body().clone()));
        })
        .with_on_page_load_handler(move |_, url| {
            let _ = p1.send_event(UserEvent::Url(id, url));
        })
        .with_document_title_changed_handler(move |t| {
            let _ = p2.send_event(UserEvent::Title(id, t));
        })
        .with_new_window_req_handler(move |url, _| {
            let _ = p3.send_event(UserEvent::NewWindow(id, url));
            NewWindowResponse::Deny
        })
        .build_as_child(window)?;
    let _ = hook_webview(&wv, id, proxy.clone());
    Ok(wv)
}

struct State {
    items: HashMap<u64, Media>,
    seen: HashMap<String, u64>,
    active: HashMap<u64, Instant>,
    told: HashMap<u64, Instant>,
    next_id: u64,
}

impl State {
    fn add(&mut self, ui: &WebView, key: String, mut m: Media) -> u64 {
        if let Some(&id) = self.seen.get(&key) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        m.id = id;
        self.seen.insert(key, id);
        let json = serde_json::to_string(&m).unwrap_or_default();
        let _ = ui.evaluate_script(&format!("sabok.add({json})"));
        self.items.insert(id, m);
        self.active.insert(id, Instant::now());
        id
    }

    /// Marks an item as still streaming; tells the panel at most every 1.5 s.
    fn touch(&mut self, ui: &WebView, id: u64) {
        let now = Instant::now();
        self.active.insert(id, now);
        if self.told.get(&id).map_or(true, |t| now.duration_since(*t) > Duration::from_millis(1500)) {
            self.told.insert(id, now);
            let _ = ui.evaluate_script(&format!("sabok.active({id})"));
        }
    }

    fn forget(&mut self, id: u64) {
        self.items.remove(&id);
        self.active.remove(&id);
        self.told.remove(&id);
        self.seen.retain(|_, v| *v != id);
    }

    /// The stream that is playing right now: the one with the latest network activity.
    fn now_playing(&self, want_audio: bool) -> Option<u64> {
        let pick = |audio_ok: bool| {
            self.items
                .values()
                .filter(|m| match m.kind {
                    Kind::Video | Kind::Hls => true,
                    Kind::Audio => audio_ok,
                    _ => false,
                })
                .filter_map(|m| self.active.get(&m.id).map(|t| (*t, m.id)))
                .max()
                .map(|(_, id)| id)
        };
        if want_audio { pick(true) } else { pick(false).or_else(|| pick(true)) }
    }
}


fn spawn_download(m: Media, dir: PathBuf, proxy: &EventLoopProxy<UserEvent>) {
    let id = m.id;
    let px = proxy.clone();
    std::thread::spawn(move || {
        let pp = px.clone();
        let prog = move |pct: f64, bytes: u64| {
            let _ = pp.send_event(UserEvent::Progress(id, pct, bytes));
        };
        let res = download::run(&m, &dir, &prog);
        let _ = px.send_event(match res {
            Ok(p) => UserEvent::Done(id, p.display().to_string()),
            Err(e) => UserEvent::Failed(id, e),
        });
    });
}

fn youtube_item(page: &str, title: &str) -> Option<(String, Media)> {
    let vid = media::youtube_id(page)?;
    let url = format!("https://www.youtube.com/watch?v={vid}");
    Some((
        format!("ytpage:{vid}"),
        Media {
            id: 0,
            url,
            kind: Kind::Youtube,
            mime: "video/mp4".into(),
            size: None,
            title: title.to_string(),
            host: "youtube.com".into(),
            ext: "mp4".into(),
            headers: vec![],
        },
    ))
}

struct App {
    window: Window,
    ui: WebView,
    ctx: WebContext,
    proxy: EventLoopProxy<UserEvent>,
    tabs: Vec<Tab>,
    active: u64,
    next_tab: u64,
    panel_open: bool,
    fullscreen: bool,
    folder: PathBuf,
    st: State,
}

impl App {
    fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }
    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }
    fn current(&self) -> Option<&Tab> {
        self.tab(self.active)
    }
    fn js(&self, code: &str) {
        let _ = self.ui.evaluate_script(code);
    }
    fn toast(&self, msg: &str) {
        self.js(&format!("sabok.toast({})", js_str(msg)));
    }

    fn layout(&self) {
        layout(&self.window, &self.ui, self.current(), self.panel_open, self.fullscreen);
    }

    fn render_tabs(&self) {
        let list: Vec<_> = self
            .tabs
            .iter()
            .map(|t| serde_json::json!({ "id": t.id, "title": if t.title.is_empty() { &t.url } else { &t.title } }))
            .collect();
        self.js(&format!("sabok.tabs({}, {})", serde_json::Value::Array(list), self.active));
    }

    fn new_tab(&mut self, url: &str) {
        let id = self.next_tab;
        self.next_tab += 1;
        match make_tab(&self.window, &mut self.ctx, &self.proxy, id, url) {
            Ok(wv) => {
                self.tabs.push(Tab { id, wv, url: url.to_string(), title: String::new() });
                self.switch(id);
            }
            Err(e) => self.toast(&format!("تب جدید باز نشد: {e}")),
        }
    }

    fn switch(&mut self, id: u64) {
        if self.tab(id).is_none() {
            return;
        }
        if self.fullscreen {
            self.set_fullscreen(false);
        }
        self.active = id;
        for t in &self.tabs {
            let _ = t.wv.set_visible(t.id == id);
        }
        self.layout();
        if let Some(t) = self.current() {
            let _ = t.wv.focus();
            self.js(&format!("sabok.url({}, true)", js_str(&t.url)));
            let title = if t.title.is_empty() { "Sabok".to_string() } else { format!("{} - Sabok", t.title) };
            self.window.set_title(&title);
        }
        self.render_tabs();
    }

    fn close_tab(&mut self, id: u64) {
        let Some(i) = self.tabs.iter().position(|t| t.id == id) else { return };
        let t = self.tabs.remove(i);
        let _ = t.wv.set_visible(false);
        drop(t);
        if self.tabs.is_empty() {
            self.new_tab(HOME);
        } else if self.active == id {
            let next = self.tabs[i.min(self.tabs.len() - 1)].id;
            self.switch(next);
        } else {
            self.render_tabs();
        }
    }

    fn cycle(&mut self, step: isize) {
        let n = self.tabs.len() as isize;
        if n < 2 {
            return;
        }
        let i = self.tabs.iter().position(|t| t.id == self.active).unwrap_or(0) as isize;
        let next = self.tabs[((i + step).rem_euclid(n)) as usize].id;
        self.switch(next);
    }

    fn set_fullscreen(&mut self, on: bool) {
        self.fullscreen = on;
        self.window.set_fullscreen(if on { Some(Fullscreen::Borderless(None)) } else { None });
        self.layout();
    }

    fn youtube_for_tab(&mut self, tab: u64) -> Option<u64> {
        let (url, title) = self.tab(tab).map(|t| (t.url.clone(), clean_title(&t.title)))?;
        let (key, m) = youtube_item(&url, &title)?;
        Some(self.st.add(&self.ui, key, m))
    }

    fn start_save(&mut self, id: u64) {
        let Some(m) = self.st.items.get(&id).cloned() else { return };
        self.js(&format!("sabok.started({id})"));
        if m.kind == Kind::Youtube {
            if let Some(t) = self.tabs.first() {
                if export_cookies(&t.wv, id, self.proxy.clone()) {
                    return; // continues at UserEvent::Cookies
                }
            }
        }
        spawn_download(m, self.folder.clone(), &self.proxy);
    }

    fn page_pick(&mut self, tab: u64, v: &serde_json::Value) {
        let src = v["src"].as_str().unwrap_or("").to_string();
        let tag = v["tag"].as_str().unwrap_or("video").to_string();
        let (page_url, title) = self.tab(tab).map(|t| (t.url.clone(), clean_title(&t.title))).unwrap_or_default();
        let page = v["page"].as_str().map(String::from).unwrap_or_else(|| page_url.clone());
        self.js("sabok.openPanel()");
        if !self.panel_open {
            self.panel_open = true;
            self.layout();
        }
        // YouTube: save the page itself with yt-dlp.
        let id = if let Some(id) = self.youtube_for_tab(tab) {
            Some(id)
        } else if let Some((key, m)) = youtube_item(&page, &title) {
            Some(self.st.add(&self.ui, key, m))
        } else if src.starts_with("http") {
            let existing = self.st.items.values().find(|m| m.url == src).map(|m| m.id);
            match existing {
                Some(id) => Some(id),
                None => {
                    let audio = tag == "audio";
                    let ext = src
                        .split(['?', '#'])
                        .next()
                        .and_then(|p| p.rsplit('/').next())
                        .and_then(|f| f.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
                        .filter(|e| e.len() <= 4 && !e.is_empty())
                        .unwrap_or_else(|| if audio { "m4a".into() } else { "mp4".into() });
                    let kind = if ext == "m3u8" { Kind::Hls } else if audio { Kind::Audio } else { Kind::Video };
                    let m = Media {
                        id: 0,
                        host: host_of(&src),
                        url: src.clone(),
                        kind,
                        mime: String::new(),
                        size: None,
                        title,
                        ext: if kind == Kind::Hls { "mp4".into() } else { ext },
                        headers: vec![("Referer".into(), page.clone())],
                    };
                    Some(self.st.add(&self.ui, src.clone(), m))
                }
            }
        } else {
            // blob: (streamed) player: take whatever is streaming right now.
            self.st.now_playing(tag == "audio")
        };
        match id {
            Some(id) => self.start_save(id),
            None => self.toast("هنوز جریانی از این ویدیو دیده نشده؛ چند ثانیه پخشش کن و دوباره امتحان کن."),
        }
    }

    fn handle(&mut self, ev: UserEvent) {
        match ev {
            UserEvent::Url(tab, u) => {
                let Some(t) = self.tab_mut(tab) else { return };
                if t.url == u {
                    return;
                }
                t.url = u.clone();
                if tab == self.active {
                    self.js(&format!("sabok.url({}, false)", js_str(&u)));
                }
                self.youtube_for_tab(tab);
                self.render_tabs();
            }
            UserEvent::Title(tab, title) => {
                if title.trim().is_empty() {
                    return;
                }
                let Some(t) = self.tab_mut(tab) else { return };
                t.title = title.clone();
                let url = t.url.clone();
                if tab == self.active {
                    self.window.set_title(&format!("{title} - Sabok"));
                }
                self.render_tabs();
                // YouTube updates the title after the address; fix the item's name.
                if let Some(vid) = media::youtube_id(&url) {
                    if let Some(&id) = self.st.seen.get(&format!("ytpage:{vid}")) {
                        let ct = clean_title(&title);
                        if let Some(m) = self.st.items.get_mut(&id) {
                            if m.title != ct && !ct.is_empty() && ct != "YouTube" {
                                m.title = ct.clone();
                                self.js(&format!("sabok.retitle({id},{})", js_str(&ct)));
                            }
                        }
                    }
                }
            }
            UserEvent::NewWindow(_, u) => self.new_tab(&u),
            UserEvent::Fullscreen(tab, on) => {
                if tab == self.active {
                    self.set_fullscreen(on);
                }
            }
            UserEvent::YtStream(tab) => {
                if let Some(id) = self.youtube_for_tab(tab) {
                    self.st.touch(&self.ui, id);
                }
            }
            UserEvent::Found(tab, d, headers) => {
                if let Some(&id) = self.st.seen.get(&d.key) {
                    self.st.touch(&self.ui, id);
                    return;
                }
                let title = self.tab(tab).map(|t| clean_title(&t.title)).unwrap_or_default();
                let m = Media {
                    id: 0,
                    host: host_of(&d.url),
                    url: d.url,
                    kind: d.kind,
                    mime: d.mime,
                    size: d.size,
                    title: if title.is_empty() { "media".into() } else { title },
                    ext: d.ext,
                    headers,
                };
                self.st.add(&self.ui, d.key, m);
            }
            UserEvent::Segment(_, u) => {
                // Credit the playlist this segment belongs to.
                let host = host_of(&u);
                let st = &self.st;
                let best = st
                    .items
                    .values()
                    .filter(|m| m.kind == Kind::Hls && m.host == host)
                    .max_by_key(|m| {
                        let d = dir_of(&m.url);
                        (if u.starts_with(&d) { d.len() } else { 0 }, st.active.get(&m.id).copied())
                    })
                    .map(|m| m.id);
                if let Some(id) = best {
                    self.st.touch(&self.ui, id);
                }
            }
            UserEvent::Cookies(id, path) => {
                if let Some(mut m) = self.st.items.get(&id).cloned() {
                    if let Some(p) = path {
                        m.headers.push(("x-sabok-cookies".into(), p));
                    }
                    spawn_download(m, self.folder.clone(), &self.proxy);
                }
            }
            UserEvent::Progress(id, pct, bytes) => self.js(&format!("sabok.progress({id},{pct},{bytes})")),
            UserEvent::Done(id, path) => self.js(&format!("sabok.done({id},{})", js_str(&path))),
            UserEvent::Failed(id, msg) => self.js(&format!("sabok.fail({id},{})", js_str(&msg))),
            UserEvent::PageIpc(tab, body) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
                match v["cmd"].as_str().unwrap_or("") {
                    "pick" => self.page_pick(tab, &v),
                    "key" => self.key(v["k"].as_str().unwrap_or("")),
                    _ => {}
                }
            }
            UserEvent::Ipc(body) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
                self.ipc(&v);
            }
        }
    }

    fn key(&mut self, k: &str) {
        match k {
            "t" => self.new_tab(HOME),
            "w" => self.close_tab(self.active),
            "next" => self.cycle(1),
            "prev" => self.cycle(-1),
            "l" => {
                let _ = self.ui.focus();
                self.js("sabok.focusAddr()");
            }
            _ => {}
        }
    }

    fn ipc(&mut self, v: &serde_json::Value) {
        let cur = self.current().map(|t| &t.wv);
        match v["cmd"].as_str().unwrap_or("") {
            "ready" => {
                self.js(&format!("sabok.folder({})", js_str(&self.folder.display().to_string())));
                self.render_tabs();
            }
            "nav" => {
                if let Some(wv) = cur {
                    let _ = wv.load_url(&to_url(v["url"].as_str().unwrap_or("")));
                    let _ = wv.focus();
                }
            }
            "back" => {
                if let Some(wv) = cur {
                    let _ = wv.evaluate_script("history.back()");
                }
            }
            "fwd" => {
                if let Some(wv) = cur {
                    let _ = wv.evaluate_script("history.forward()");
                }
            }
            "reload" => {
                if let Some(wv) = cur {
                    let _ = wv.reload();
                }
            }
            "key" => self.key(v["k"].as_str().unwrap_or("")),
            "newtab" => self.new_tab(HOME),
            "tab" => self.switch(v["id"].as_u64().unwrap_or(0)),
            "close" => self.close_tab(v["id"].as_u64().unwrap_or(0)),
            "panel" => {
                self.panel_open = v["open"].as_bool().unwrap_or(false);
                self.layout();
            }
            "clear" => {
                let ids: Vec<u64> = self.st.items.keys().copied().collect();
                for id in ids {
                    self.st.forget(id);
                }
                // Keep offering the YouTube video that is open.
                self.youtube_for_tab(self.active);
            }
            "forget" => {
                for id in v["ids"].as_array().into_iter().flatten().filter_map(|x| x.as_u64()) {
                    self.st.forget(id);
                }
            }
            "folder" => open_folder(&self.folder),
            "choose" => {
                if let Some(p) = rfd::FileDialog::new().set_directory(&self.folder).pick_folder() {
                    self.folder = p;
                    save_folder(&self.folder);
                    self.js(&format!("sabok.folder({})", js_str(&self.folder.display().to_string())));
                }
            }
            "reveal" => {
                if let Some(p) = v["path"].as_str() {
                    reveal(p);
                }
            }
            "save" => {
                let id = v["id"].as_u64().unwrap_or(0);
                self.start_save(id);
            }
            _ => {}
        }
    }
}

fn main() -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let icon = Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64).ok();
    let window = WindowBuilder::new()
        .with_title("Sabok")
        .with_window_icon(icon)
        .with_inner_size(LogicalSize::new(1200.0, 800.0))
        .with_min_inner_size(LogicalSize::new(560.0, 380.0))
        .build(&event_loop)
        .expect("window");

    let mut ctx = WebContext::new(Some(download::data_dir()));
    let p = event_loop.create_proxy();
    let ui = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_html(include_str!("ui.html"))
        .with_ipc_handler(move |req| {
            let _ = p.send_event(UserEvent::Ipc(req.body().clone()));
        })
        .build_as_child(&window)?;

    let mut app = App {
        window,
        ui,
        ctx,
        proxy: event_loop.create_proxy(),
        tabs: Vec::new(),
        active: 0,
        next_tab: 1,
        panel_open: false,
        fullscreen: false,
        folder: load_folder(),
        st: State { items: HashMap::new(), seen: HashMap::new(), active: HashMap::new(), told: HashMap::new(), next_id: 1 },
    };
    let start = std::env::args().nth(1).map(|a| to_url(&a)).unwrap_or_else(|| HOME.to_string());
    app.new_tab(&start);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *control_flow = ControlFlow::Exit,
            Event::WindowEvent { event: WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }, .. } => app.layout(),
            Event::UserEvent(ev) => app.handle(ev),
            _ => {}
        }
    });
}
