#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Sabok: a tiny browser that spots video and audio on any page and saves them.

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
    window::{Fullscreen, Icon, WindowBuilder},
};
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

const BAR: f64 = 44.0;
const PANEL: f64 = 340.0;
const HOME: &str = "https://duckduckgo.com/";

enum UserEvent {
    Found(Detected, Vec<(String, String)>),
    Segment(String),
    Ipc(String),
    PageIpc(String),
    Url(String),
    Title(String),
    NewWindow(String),
    Fullscreen(bool),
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

fn layout(window: &tao::window::Window, ui: &WebView, content: &WebView, panel_open: bool, fullscreen: bool) {
    let scale = window.scale_factor();
    let size: LogicalSize<f64> = window.inner_size().to_logical(scale);
    let _ = ui.set_bounds(Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: LogicalSize::new(size.width, size.height).into(),
    });
    let (y, w, h) = if fullscreen {
        (0.0, size.width, size.height)
    } else {
        let w = if panel_open { (size.width - PANEL).max(100.0) } else { size.width };
        (BAR, w, (size.height - BAR).max(50.0))
    };
    let _ = content.set_bounds(Rect {
        position: LogicalPosition::new(0.0, y).into(),
        size: LogicalSize::new(w, h).into(),
    });
}

/// Listen to the page's network traffic (frames included), its address changes
/// (YouTube navigates without reloading) and its fullscreen requests.
#[cfg(windows)]
fn hook_webview(wv: &WebView, proxy: EventLoopProxy<UserEvent>) -> windows_core::Result<()> {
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
        let mut status = 0i32;
        unsafe { resp.StatusCode(&mut status)? };
        let rh = unsafe { resp.Headers()? };
        let ct = resp_header(&rh, "Content-Type").unwrap_or_default();
        if media::is_segment(&uri, &ct) {
            let _ = p.send_event(UserEvent::Segment(uri));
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
            let _ = p.send_event(UserEvent::Found(d, headers));
        }
        Ok(())
    }));
    unsafe { core2.add_WebResourceResponseReceived(&handler, &mut token)? };

    let p = proxy.clone();
    let src = SourceChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(s) = sender {
            let mut u = PWSTR::null();
            unsafe { s.Source(&mut u)? };
            let _ = p.send_event(UserEvent::Url(take_pwstr(u)));
        }
        Ok(())
    }));
    unsafe { core.add_SourceChanged(&src, &mut token)? };

    let p = proxy;
    let fs = ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(s) = sender {
            let mut b = BOOL::default();
            unsafe { s.ContainsFullScreenElement(&mut b)? };
            let _ = p.send_event(UserEvent::Fullscreen(b.as_bool()));
        }
        Ok(())
    }));
    unsafe { core.add_ContainsFullScreenElementChanged(&fs, &mut token)? };
    Ok(())
}

#[cfg(not(windows))]
fn hook_webview(_wv: &WebView, _proxy: EventLoopProxy<UserEvent>) -> Result<(), ()> {
    Ok(())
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

fn start_save(ui: &WebView, m: Media, dir: PathBuf, proxy: &EventLoopProxy<UserEvent>) {
    let id = m.id;
    let _ = ui.evaluate_script(&format!("sabok.started({id})"));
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

fn main() -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let icon = Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64).ok();
    let window = WindowBuilder::new()
        .with_title("Sabok")
        .with_window_icon(icon)
        .with_inner_size(LogicalSize::new(1200.0, 780.0))
        .with_min_inner_size(LogicalSize::new(520.0, 360.0))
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

    let (p1, p2, p3, p4) = (
        event_loop.create_proxy(),
        event_loop.create_proxy(),
        event_loop.create_proxy(),
        event_loop.create_proxy(),
    );
    let start = std::env::args().nth(1).map(|a| to_url(&a)).unwrap_or_else(|| HOME.to_string());
    // No custom user agent: the page sees the stock Microsoft Edge (Chromium) agent,
    // so YouTube and other sites treat Sabok as a full modern browser.
    let content = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_url(start)
        .with_devtools(true)
        .with_autoplay(true)
        .with_initialization_script_for_main_only(include_str!("page.js"), false)
        .with_ipc_handler(move |req| {
            let _ = p4.send_event(UserEvent::PageIpc(req.body().clone()));
        })
        .with_on_page_load_handler(move |_, url| {
            let _ = p1.send_event(UserEvent::Url(url));
        })
        .with_document_title_changed_handler(move |t| {
            let _ = p2.send_event(UserEvent::Title(t));
        })
        .with_new_window_req_handler(move |url, _| {
            let _ = p3.send_event(UserEvent::NewWindow(url));
            NewWindowResponse::Deny
        })
        .build_as_child(&window)?;

    let _ = hook_webview(&content, event_loop.create_proxy());

    let mut panel_open = false;
    let mut fullscreen = false;
    layout(&window, &ui, &content, panel_open, fullscreen);

    let mut folder = load_folder();
    let mut title = String::from("media");
    let mut page_url = String::new();
    let mut st = State { items: HashMap::new(), seen: HashMap::new(), active: HashMap::new(), told: HashMap::new(), next_id: 1 };
    let proxy = event_loop.create_proxy();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *control_flow = ControlFlow::Exit,
            Event::WindowEvent { event: WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }, .. } => {
                layout(&window, &ui, &content, panel_open, fullscreen)
            }
            Event::UserEvent(ev) => match ev {
                UserEvent::Url(u) => {
                    if u == page_url {
                        return;
                    }
                    page_url = u.clone();
                    let _ = ui.evaluate_script(&format!("sabok.url({})", js_str(&u)));
                    if let Some((key, m)) = youtube_item(&u, &clean_title(&title)) {
                        st.add(&ui, key, m);
                    }
                }
                UserEvent::Title(t) => {
                    if t.trim().is_empty() {
                        return;
                    }
                    window.set_title(&format!("{t} - Sabok"));
                    title = t;
                    // YouTube updates the title after the address; fix the item's name.
                    if let Some(vid) = media::youtube_id(&page_url) {
                        if let Some(&id) = st.seen.get(&format!("ytpage:{vid}")) {
                            let ct = clean_title(&title);
                            if let Some(m) = st.items.get_mut(&id) {
                                if m.title != ct && !ct.is_empty() && ct != "YouTube" {
                                    m.title = ct.clone();
                                    let _ = ui.evaluate_script(&format!("sabok.retitle({id},{})", js_str(&ct)));
                                }
                            }
                        }
                    }
                }
                UserEvent::NewWindow(u) => {
                    let _ = content.load_url(&u);
                }
                UserEvent::Fullscreen(on) => {
                    fullscreen = on;
                    window.set_fullscreen(if on { Some(Fullscreen::Borderless(None)) } else { None });
                    layout(&window, &ui, &content, panel_open, fullscreen);
                }
                UserEvent::Found(d, headers) => {
                    if let Some(&id) = st.seen.get(&d.key) {
                        st.touch(&ui, id);
                        return;
                    }
                    let m = Media {
                        id: 0,
                        host: host_of(&d.url),
                        url: d.url,
                        kind: d.kind,
                        mime: d.mime,
                        size: d.size,
                        title: clean_title(&title),
                        ext: d.ext,
                        headers,
                    };
                    st.add(&ui, d.key, m);
                }
                UserEvent::Segment(u) => {
                    // Credit the playlist this segment belongs to.
                    let host = host_of(&u);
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
                        st.touch(&ui, id);
                    }
                }
                UserEvent::Progress(id, pct, bytes) => {
                    let _ = ui.evaluate_script(&format!("sabok.progress({id},{pct},{bytes})"));
                }
                UserEvent::Done(id, path) => {
                    let _ = ui.evaluate_script(&format!("sabok.done({id},{})", js_str(&path)));
                }
                UserEvent::Failed(id, msg) => {
                    let _ = ui.evaluate_script(&format!("sabok.fail({id},{})", js_str(&msg)));
                }
                UserEvent::PageIpc(body) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
                    if v["cmd"] != "pick" {
                        return;
                    }
                    let src = v["src"].as_str().unwrap_or("").to_string();
                    let tag = v["tag"].as_str().unwrap_or("video");
                    let page = v["page"].as_str().unwrap_or(&page_url).to_string();
                    let _ = ui.evaluate_script("sabok.openPanel()");
                    if !panel_open {
                        panel_open = true;
                        layout(&window, &ui, &content, panel_open, fullscreen);
                    }
                    // YouTube: save the page itself with yt-dlp.
                    let yt = youtube_item(&page_url, &clean_title(&title)).or_else(|| youtube_item(&page, &clean_title(&title)));
                    let id = if let Some((key, m)) = yt {
                        Some(st.add(&ui, key, m))
                    } else if src.starts_with("http") {
                        let found = st.items.values().find(|m| m.url == src).map(|m| m.id);
                        found.or_else(|| {
                            let audio = tag == "audio";
                            let ext = src.split(['?', '#']).next().and_then(|p| p.rsplit('/').next())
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
                                title: clean_title(&title),
                                ext: if kind == Kind::Hls { "mp4".into() } else { ext },
                                headers: vec![("Referer".into(), page.clone())],
                            };
                            Some(st.add(&ui, src.clone(), m))
                        })
                    } else {
                        // blob: (streamed) player: take whatever is streaming right now.
                        st.now_playing(tag == "audio")
                    };
                    match id.and_then(|id| st.items.get(&id).cloned()) {
                        Some(m) => start_save(&ui, m, folder.clone(), &proxy),
                        None => {
                            let _ = ui.evaluate_script(&format!(
                                "sabok.toast({})",
                                js_str("هنوز جریانی از این ویدیو دیده نشده؛ چند ثانیه پخشش کن و دوباره امتحان کن.")
                            ));
                        }
                    }
                }
                UserEvent::Ipc(body) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
                    match v["cmd"].as_str().unwrap_or("") {
                        "ready" => {
                            let _ = ui.evaluate_script(&format!("sabok.folder({})", js_str(&folder.display().to_string())));
                        }
                        "nav" => {
                            let _ = content.load_url(&to_url(v["url"].as_str().unwrap_or("")));
                        }
                        "back" => {
                            let _ = content.evaluate_script("history.back()");
                        }
                        "fwd" => {
                            let _ = content.evaluate_script("history.forward()");
                        }
                        "reload" => {
                            let _ = content.reload();
                        }
                        "panel" => {
                            panel_open = v["open"].as_bool().unwrap_or(false);
                            layout(&window, &ui, &content, panel_open, fullscreen);
                        }
                        "clear" => {
                            let ids: Vec<u64> = st.items.keys().copied().collect();
                            for id in ids {
                                st.forget(id);
                            }
                            // Keep offering the YouTube video that is open.
                            if let Some((key, m)) = youtube_item(&page_url, &clean_title(&title)) {
                                st.add(&ui, key, m);
                            }
                        }
                        "forget" => {
                            for id in v["ids"].as_array().into_iter().flatten().filter_map(|x| x.as_u64()) {
                                st.forget(id);
                            }
                        }
                        "folder" => open_folder(&folder),
                        "choose" => {
                            if let Some(p) = rfd::FileDialog::new().set_directory(&folder).pick_folder() {
                                folder = p;
                                save_folder(&folder);
                                let _ = ui.evaluate_script(&format!("sabok.folder({})", js_str(&folder.display().to_string())));
                            }
                        }
                        "reveal" => {
                            if let Some(p) = v["path"].as_str() {
                                reveal(p);
                            }
                        }
                        "save" => {
                            let id = v["id"].as_u64().unwrap_or(0);
                            if let Some(m) = st.items.get(&id).cloned() {
                                start_save(&ui, m, folder.clone(), &proxy);
                            }
                        }
                        _ => {}
                    }
                }
            },
            _ => {}
        }
    });
}
