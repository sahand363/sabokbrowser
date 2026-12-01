#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Sabok: a tiny browser that spots video and audio on any page and saves them.

mod download;
mod media;

use media::{Detected, Media};
use std::collections::HashMap;
use std::path::PathBuf;
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::WindowBuilder,
};
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

const BAR: f64 = 44.0;
const PANEL: f64 = 340.0;
const HOME: &str = "https://duckduckgo.com/";

enum UserEvent {
    Found(Detected, Vec<(String, String)>),
    Ipc(String),
    Url(String),
    Title(String),
    NewWindow(String),
    Progress(u64, f64, u64),
    Done(u64, String),
    Failed(u64, String),
}

fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| ".".into());
    home.join("Downloads").join("Sabok")
}

fn data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Sabok")
}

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

fn layout(window: &tao::window::Window, ui: &WebView, content: &WebView, panel_open: bool) {
    let scale = window.scale_factor();
    let size: LogicalSize<f64> = window.inner_size().to_logical(scale);
    let _ = ui.set_bounds(Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: LogicalSize::new(size.width, size.height).into(),
    });
    let w = if panel_open { (size.width - PANEL).max(100.0) } else { size.width };
    let _ = content.set_bounds(Rect {
        position: LogicalPosition::new(0.0, BAR).into(),
        size: LogicalSize::new(w, (size.height - BAR).max(50.0)).into(),
    });
}

/// Listen to every network response the page receives (frames included)
/// and forward anything that looks like media.
#[cfg(windows)]
fn hook_network(wv: &WebView, proxy: EventLoopProxy<UserEvent>) -> windows_core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2_2, ICoreWebView2HttpRequestHeaders, ICoreWebView2HttpResponseHeaders};
    use webview2_com::{take_pwstr, WebResourceResponseReceivedEventHandler};
    use windows_core::{Interface, HSTRING, PWSTR};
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

    let core: ICoreWebView2_2 = wv.webview().cast()?;
    let mut token = 0i64;
    let handler = WebResourceResponseReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let (req, resp) = unsafe { (args.Request()?, args.Response()?) };
        let uri = {
            let mut p = PWSTR::null();
            unsafe { req.Uri(&mut p)? };
            take_pwstr(p)
        };
        let mut status = 0i32;
        unsafe { resp.StatusCode(&mut status)? };
        let rh = unsafe { resp.Headers()? };
        let ct = resp_header(&rh, "Content-Type").unwrap_or_default();
        let cl = resp_header(&rh, "Content-Length").and_then(|v| v.trim().parse().ok());
        let cr = resp_header(&rh, "Content-Range")
            .and_then(|v| v.rsplit('/').next().and_then(|t| t.trim().parse().ok()));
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
            let _ = proxy.send_event(UserEvent::Found(d, headers));
        }
        Ok(())
    }));
    unsafe { core.add_WebResourceResponseReceived(&handler, &mut token)? };
    Ok(())
}

#[cfg(not(windows))]
fn hook_network(_wv: &WebView, _proxy: EventLoopProxy<UserEvent>) -> Result<(), ()> {
    Ok(())
}

fn main() -> wry::Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("Sabok")
        .with_inner_size(LogicalSize::new(1200.0, 780.0))
        .with_min_inner_size(LogicalSize::new(520.0, 360.0))
        .build(&event_loop)
        .expect("window");

    let mut ctx = WebContext::new(Some(data_dir()));

    let p = event_loop.create_proxy();
    let ui = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_html(include_str!("ui.html"))
        .with_ipc_handler(move |req| {
            let _ = p.send_event(UserEvent::Ipc(req.body().clone()));
        })
        .build_as_child(&window)?;

    let (p1, p2, p3) = (event_loop.create_proxy(), event_loop.create_proxy(), event_loop.create_proxy());
    let start = std::env::args().nth(1).map(|a| to_url(&a)).unwrap_or_else(|| HOME.to_string());
    let content = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_url(start)
        .with_devtools(true)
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

    let _ = hook_network(&content, event_loop.create_proxy());

    let mut panel_open = false;
    layout(&window, &ui, &content, panel_open);

    let mut title = String::from("media");
    let mut items: HashMap<u64, Media> = HashMap::new();
    let mut seen: HashMap<String, u64> = HashMap::new();
    let mut next_id: u64 = 1;
    let proxy = event_loop.create_proxy();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *control_flow = ControlFlow::Exit,
            Event::WindowEvent { event: WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }, .. } => {
                layout(&window, &ui, &content, panel_open)
            }
            Event::UserEvent(ev) => match ev {
                UserEvent::Url(u) => {
                    let _ = ui.evaluate_script(&format!("sabok.url({})", js_str(&u)));
                }
                UserEvent::Title(t) => {
                    if !t.trim().is_empty() {
                        window.set_title(&format!("{t} - Sabok"));
                        title = t;
                    }
                }
                UserEvent::NewWindow(u) => {
                    let _ = content.load_url(&u);
                }
                UserEvent::Found(d, headers) => {
                    if seen.contains_key(&d.key) {
                        return;
                    }
                    let id = next_id;
                    next_id += 1;
                    seen.insert(d.key.clone(), id);
                    let host = url::Url::parse(&d.url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
                    let m = Media {
                        id,
                        url: d.url,
                        kind: d.kind,
                        mime: d.mime,
                        size: d.size,
                        title: title.clone(),
                        host,
                        ext: d.ext,
                        headers,
                    };
                    let json = serde_json::to_string(&m).unwrap_or_default();
                    let _ = ui.evaluate_script(&format!("sabok.add({json})"));
                    items.insert(id, m);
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
                UserEvent::Ipc(body) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
                    match v["cmd"].as_str().unwrap_or("") {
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
                            layout(&window, &ui, &content, panel_open);
                        }
                        "clear" => {
                            items.clear();
                            seen.clear();
                        }
                        "folder" => {
                            let d = downloads_dir();
                            let _ = std::fs::create_dir_all(&d);
                            let _ = std::process::Command::new("explorer").arg(d).spawn();
                        }
                        "reveal" => {
                            if let Some(p) = v["path"].as_str() {
                                let _ = std::process::Command::new("explorer").arg(format!("/select,{p}")).spawn();
                            }
                        }
                        "save" => {
                            let id = v["id"].as_u64().unwrap_or(0);
                            if let Some(m) = items.get(&id).cloned() {
                                let px = proxy.clone();
                                std::thread::spawn(move || {
                                    let pp = px.clone();
                                    let prog = move |pct: f64, bytes: u64| {
                                        let _ = pp.send_event(UserEvent::Progress(id, pct, bytes));
                                    };
                                    let res = download::run(&m, &downloads_dir(), &prog);
                                    let _ = px.send_event(match res {
                                        Ok(p) => UserEvent::Done(id, p.display().to_string()),
                                        Err(e) => UserEvent::Failed(id, e),
                                    });
                                });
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
