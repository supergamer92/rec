//! The clips window (`rec.exe --library`).
//!
//! Runs as its own process so it costs nothing until you open it: close the window
//! and the process, and the WebView2 engine with it, is gone. The recorder process
//! never loads any of this.
//!
//! Plumbing: the UI (ui/library.html) is served from a private `rec://` protocol,
//! which also streams clip files with HTTP range support so seeking is instant.
//! JS talks to Rust with `window.ipc.postMessage({id, cmd, args})`; Rust answers
//! by calling `__reply(id, data, error)` in the page.

use crate::clips::{self, Clip};
use crate::config::Config;
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, Theme, WindowBuilder};
use wry::WebViewBuilder;
use wry::http::{Request, Response, StatusCode, header};

const TITLE: &str = crate::config::APP_NAME;
const HTML: &str = include_str!("../ui/library.html");
const CHUNK: u64 = 4 << 20;
/// Other people's software in Rec, with their licences (Settings shows it).
const NOTICES: &str = include_str!("../THIRD-PARTY-NOTICES.md");

enum UserEvent {
    Js(String),
    /// The page has painted its first frame: show the window (no white flash).
    Show,
    /// Custom title bar actions from the page: drag, min, max, close, resize-<edge>.
    Win(String),
}

struct Shared {
    root: Mutex<PathBuf>,
    ffmpeg: Mutex<Option<PathBuf>>,
    thumb_queue: Mutex<VecDeque<Clip>>,
    thumb_pending: Mutex<HashSet<String>>,
    thumb_worker: Mutex<bool>,
    /// "Hear my mic" playback, while switched on in Settings.
    monitor: Mutex<Option<crate::monitor::Monitor>>,
    /// The window, for dialogs that open over it.
    hwnd: std::sync::atomic::AtomicIsize,
}

pub fn run() -> Result<()> {
    // Debug builds: CLIPR_SELFTEST=1 runs the page hidden, exercises the backend
    // end to end, prints the results and exits. It never touches a real window.
    let selftest = cfg!(debug_assertions) && std::env::var_os("CLIPR_SELFTEST").is_some();
    if !selftest && focus_existing() {
        return Ok(());
    }
    let (cfg, _) = Config::load();
    std::thread::spawn(clips::cleanup_shares);
    let shared = Arc::new(Shared {
        root: Mutex::new(cfg.output_dir.clone()),
        ffmpeg: Mutex::new(None),
        thumb_queue: Mutex::new(VecDeque::new()),
        thumb_pending: Mutex::new(HashSet::new()),
        thumb_worker: Mutex::new(false),
        monitor: Mutex::new(None),
        hwnd: Default::default(),
    });
    let _ = std::fs::create_dir_all(&cfg.output_dir);

    if selftest {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(40));
            println!("SELFTEST TIMEOUT");
            std::process::exit(2);
        });
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let place = Placement::load().filter(|p| p.on_screen(&event_loop));
    #[allow(unused_mut)]
    let mut builder = WindowBuilder::new()
        .with_visible(false)
        .with_title(TITLE)
        .with_inner_size(tao::dpi::LogicalSize::new(1320.0, 840.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(940.0, 600.0))
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Some(window_icon()))
        // Our own title bar (the toolbar): no Windows frame, but keep the system
        // drop shadow, snapping and square corners.
        .with_decorations(false);
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder = builder.with_undecorated_shadow(true);
    }
    if let Some(p) = &place {
        builder = builder
            .with_position(tao::dpi::PhysicalPosition::new(p.x, p.y))
            .with_inner_size(tao::dpi::PhysicalSize::new(p.w, p.h))
            .with_maximized(p.max);
    }
    let window = builder.build(&event_loop)?;
    native_chrome(&window);
    {
        use tao::platform::windows::WindowExtWindows;
        shared.hwnd.store(window.hwnd() as isize, std::sync::atomic::Ordering::Relaxed);
    }
    if !selftest {
        // Fallback in case the page never says it's ready.
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = proxy.send_event(UserEvent::Show);
        });
    }

    let proto_shared = shared.clone();
    let ipc_shared = shared.clone();
    let ipc_proxy = proxy.clone();
    use wry::WebViewBuilderExtWindows;
    let webview = WebViewBuilder::new()
        .with_background_color((6, 6, 7, 255))
        .with_hotkeys_zoom(false)
        .with_browser_accelerator_keys(cfg!(debug_assertions))
        .with_devtools(cfg!(debug_assertions))
        .with_asynchronous_custom_protocol("rec".into(), move |_id, req, responder| {
            let shared = proto_shared.clone();
            std::thread::spawn(move || responder.respond(serve(&shared, &req)));
        })
        .with_ipc_handler(move |req: Request<String>| {
            handle_ipc(&ipc_shared, &ipc_proxy, req.body());
        })
        .with_url(if selftest {
            "http://rec.localhost/?selftest"
        } else if std::env::args().any(|a| a == "--settings") {
            "http://rec.localhost/#settings"
        } else {
            "http://rec.localhost/"
        })
        .build(&window)?;

    let mut shown = false;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Js(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::Show) if !shown && !selftest => {
                shown = true;
                window.set_visible(true);
                window.set_focus();
                let _ = webview.evaluate_script(&format!("__event('win',{{\"max\":{}}})", window.is_maximized()));
            }
            Event::UserEvent(UserEvent::Win(op)) => {
                use tao::window::ResizeDirection as D;
                let edge = |d| {
                    let _ = window.drag_resize_window(d);
                };
                match op.as_str() {
                    "drag" => {
                        let _ = window.drag_window();
                    }
                    "min" => window.set_minimized(true),
                    "max" => window.set_maximized(!window.is_maximized()),
                    "close" => {
                        if shown {
                            Placement::save(&window);
                        }
                        *flow = ControlFlow::Exit;
                    }
                    "resize-n" => edge(D::North),
                    "resize-s" => edge(D::South),
                    "resize-e" => edge(D::East),
                    "resize-w" => edge(D::West),
                    "resize-ne" => edge(D::NorthEast),
                    "resize-nw" => edge(D::NorthWest),
                    "resize-se" => edge(D::SouthEast),
                    "resize-sw" => edge(D::SouthWest),
                    _ => {}
                }
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } => {
                // Keeps the maximize/restore button and resize edges in step.
                let _ = webview.evaluate_script(&format!("__event('win',{{\"max\":{}}})", window.is_maximized()));
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if shown {
                    Placement::save(&window);
                }
                *flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

/// Title bar in the app's own colours and square corners, so the window reads as
/// one surface instead of a web page inside a Windows frame (Windows 11; older
/// versions ignore the attributes).
fn native_chrome(window: &tao::window::Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let set = |attr: u32, v: u32| unsafe {
        DwmSetWindowAttribute(hwnd, attr as _, &v as *const u32 as *const _, 4);
    };
    set(20, 1); // DWMWA_USE_IMMERSIVE_DARK_MODE
    set(33, 2); // DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND (Windows 11 rounded corners)
    set(34, 0x001d1b1b); // DWMWA_BORDER_COLOR  #1b1b1d (COLORREF is 0x00BBGGRR)
    set(35, 0x000e0c0c); // DWMWA_CAPTION_COLOR #0c0c0e, same as the toolbar
    set(36, 0x00cfcbcb); // DWMWA_TEXT_COLOR    #cbcbcf
}

/// Window size/position, remembered between opens (physical pixels).
#[derive(serde::Serialize, serde::Deserialize)]
struct Placement {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    max: bool,
}

impl Placement {
    fn path() -> PathBuf {
        crate::config::cache_dir().join("window.json")
    }
    fn load() -> Option<Placement> {
        serde_json::from_str(&std::fs::read_to_string(Self::path()).ok()?).ok()
    }
    fn save(window: &tao::window::Window) {
        let max = window.is_maximized();
        let (Ok(pos), size) = (window.outer_position(), window.inner_size()) else { return };
        // Keep the restored size when closing maximized.
        let prev = Self::load();
        let p = match (max, prev) {
            (true, Some(prev)) => Placement { max, ..prev },
            _ => Placement { x: pos.x, y: pos.y, w: size.width, h: size.height, max },
        };
        if window.is_minimized() || p.w < 200 || p.h < 200 {
            return;
        }
        if let Ok(json) = serde_json::to_string(&p) {
            let _ = std::fs::create_dir_all(crate::config::cache_dir());
            let _ = std::fs::write(Self::path(), json);
        }
    }
    /// The saved title bar must land on a monitor that still exists.
    fn on_screen<T>(&self, el: &tao::event_loop::EventLoop<T>) -> bool {
        el.available_monitors().any(|m| {
            let (p, s) = (m.position(), m.size());
            let (cx, cy) = (self.x + 80, self.y + 16);
            cx >= p.x && cy >= p.y && cx < p.x + s.width as i32 && cy < p.y + s.height as i32
        })
    }
}

/// Single library window: if one is open, bring it to the front instead.
/// Matches on title *and* owner: other apps can have a "Clipr" window too (an
/// Explorer tab on the Clipr folder did, which made the window never open).
fn focus_existing() -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    unsafe extern "system" fn visit(hwnd: HWND, found: LPARAM) -> i32 {
        unsafe {
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) as usize;
            if String::from_utf16_lossy(&buf[..n]) != TITLE || IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == std::process::id() {
                return 1;
            }
            let ours = crate::winutil::window_exe_path(hwnd)
                .and_then(|p| std::path::Path::new(&p).file_stem().map(|s| {
                    // rec.exe (or clipr.exe from before the rename, incl. renamed old builds)
                    let s = s.to_string_lossy().to_ascii_lowercase();
                    ["rec", "clipr"].iter().any(|n| s == *n || s.starts_with(&format!("{n}.")))
                }))
                .unwrap_or(false);
            if !ours {
                return 1;
            }
            *(found as *mut HWND) = hwnd;
            0 // stop
        }
    }
    let mut found: HWND = std::ptr::null_mut();
    unsafe {
        EnumWindows(Some(visit), &mut found as *mut HWND as LPARAM);
        if found.is_null() {
            return false;
        }
        if IsIconic(found) != 0 {
            ShowWindow(found, SW_RESTORE);
        }
        SetForegroundWindow(found);
    }
    true
}

// ---------------------------------------------------------------- protocol

fn serve(shared: &Shared, req: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let uri = req.uri();
    match uri.path() {
        "/" | "/index.html" => Response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Cow::Borrowed(HTML.as_bytes()))
            .unwrap(),
        "/media" => {
            let path = uri.query().and_then(|q| query_param(q, "p")).map(PathBuf::from);
            match path.filter(|p| allowed(shared, p)) {
                Some(p) => serve_file(&p, req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()))
                    .unwrap_or_else(|_| status(StatusCode::NOT_FOUND)),
                None => status(StatusCode::FORBIDDEN),
            }
        }
        _ => status(StatusCode::NOT_FOUND),
    }
}

fn status(code: StatusCode) -> Response<Cow<'static, [u8]>> {
    Response::builder().status(code).body(Cow::Borrowed(&[][..])).unwrap()
}

/// Only files inside the clips folder or the thumbnail cache are served.
fn allowed(shared: &Shared, p: &Path) -> bool {
    let Ok(p) = p.canonicalize() else { return false };
    let roots = [shared.root.lock().unwrap().clone(), clips::thumb_dir(), crate::icons::dir()];
    roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| p.starts_with(r))
}

fn serve_file(path: &Path, range: Option<&str>) -> Result<Response<Cow<'static, [u8]>>> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mime = match path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref() {
        Some("mp4") => "video/mp4",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    };
    let parsed = range.and_then(|r| {
        let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
        let start: u64 = a.parse().ok()?;
        let end: u64 = if b.is_empty() { len.saturating_sub(1) } else { b.parse().ok()? };
        Some((start, end))
    });
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-cache");
    match parsed {
        Some((start, end)) if start < len => {
            let end = end.min(len - 1).min(start + CHUNK - 1);
            let mut buf = vec![0u8; (end - start + 1) as usize];
            f.seek(SeekFrom::Start(start))?;
            f.read_exact(&mut buf)?;
            Ok(builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, buf.len())
                .body(Cow::Owned(buf))?)
        }
        Some(_) => Ok(builder
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Cow::Borrowed(&[][..]))?),
        None => {
            let mut buf = Vec::with_capacity(len as usize);
            f.read_to_end(&mut buf)?;
            Ok(builder.header(header::CONTENT_LENGTH, buf.len()).body(Cow::Owned(buf))?)
        }
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- IPC

fn handle_ipc(shared: &Arc<Shared>, proxy: &EventLoopProxy<UserEvent>, body: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(body) else { return };
    let id = msg["id"].as_u64().unwrap_or(0);
    let cmd = msg["cmd"].as_str().unwrap_or("").to_string();
    let args = msg["args"].clone();
    if cmd == "win" {
        // Title bar actions go straight to the event loop (no thread hop): a drag
        // has to start while the mouse button is still down.
        let _ = proxy.send_event(UserEvent::Win(args["op"].as_str().unwrap_or("").to_string()));
        let _ = proxy.send_event(UserEvent::Js(format!("__reply({id},null,null)")));
        return;
    }
    let (shared, proxy) = (shared.clone(), proxy.clone());
    // Everything runs off the UI thread; slow work (trim, ffmpeg) never blocks it.
    std::thread::spawn(move || {
        let result = dispatch(&shared, &proxy, &cmd, &args);
        let js = match result {
            Ok(v) => format!("__reply({id},{v},null)"),
            Err(e) => format!("__reply({id},null,{})", json!(format!("{e:#}"))),
        };
        let _ = proxy.send_event(UserEvent::Js(js));
    });
}

/// Reports an encode's progress on `clip` to the page (at most ~50 updates).
fn progress(proxy: &EventLoopProxy<UserEvent>, clip: &Path) -> impl Fn(f32) {
    let (proxy, tag) = (proxy.clone(), json!(clip.to_string_lossy()));
    let last = std::sync::atomic::AtomicU32::new(0);
    move |p| {
        let pct = (p * 50.0) as u32;
        if pct > last.swap(pct, std::sync::atomic::Ordering::Relaxed) {
            let _ = proxy.send_event(UserEvent::Js(format!("__event('shareProgress',{{\"path\":{tag},\"p\":{p:.3}}})")));
        }
    }
}

fn arg_path(args: &Value) -> Result<PathBuf> {
    Ok(PathBuf::from(args["path"].as_str().context("missing path")?))
}

fn dispatch(shared: &Arc<Shared>, proxy: &EventLoopProxy<UserEvent>, cmd: &str, args: &Value) -> Result<Value> {
    let root = shared.root.lock().unwrap().clone();
    match cmd {
        "list" => {
            let list = clips::list(&root);
            queue_thumbs(shared, proxy, &list);
            let (cfg, _) = Config::load();
            let mut icons = serde_json::Map::new();
            for c in &list {
                if !icons.contains_key(&c.game) {
                    let p = crate::icons::path(&c.game);
                    if p.exists() {
                        icons.insert(c.game.clone(), json!(media_url(&p)));
                    }
                }
            }
            Ok(json!({
                "clips": list.iter().map(|c| clip_json(c)).collect::<Vec<_>>(),
                "icons": icons,
                "root": root,
                "hotkey": cfg.hotkey,
                "clipSeconds": cfg.clip_seconds,
                "recordHotkey": cfg.record_hotkey,
                "longHotkey": cfg.long_hotkey,
                "running": recorder_running(),
                "paused": recorder_status().is_some_and(|s| s.state == "paused"),
                "recording": recording_json(),
                "update": crate::update::ready().filter(|_| crate::update::installed()).map(|r| r.version),
            }))
        }
        "restartUpdate" => {
            anyhow::ensure!(recorder_running(), "Rec isn't running");
            crate::signal(crate::UPDATE_EVENT);
            Ok(Value::Null)
        }
        "checkUpdate" => {
            anyhow::ensure!(crate::update::installed(), "This copy of Rec isn't installed, so it doesn't update itself");
            let r = crate::update::check()?;
            Ok(json!({ "update": r.map(|r| r.version) }))
        }
        "recording" => Ok(recording_json()),
        "toggleRecord" => {
            anyhow::ensure!(recorder_running(), "Rec isn't running");
            crate::signal(crate::RECORD_EVENT);
            Ok(Value::Null)
        }
        "star" => {
            let path = arg_path(args)?;
            crate::markers::star(&path, args["on"].as_bool().unwrap_or(true));
            Ok(Value::Null)
        }
        "montage" => {
            let paths: Vec<PathBuf> = args["paths"].as_array().context("missing paths")?.iter().filter_map(|p| p.as_str().map(PathBuf::from)).collect();
            let quality = Config::load().0.quality;
            let tag = PathBuf::from("montage");
            let out = clips::montage(&ffmpeg(shared)?, &paths, quality, progress(proxy, &tag))?;
            info_json(&out)
        }
        "startRecorder" => {
            if !recorder_running() {
                std::process::Command::new(std::env::current_exe()?).spawn()?;
            }
            Ok(Value::Null)
        }
        "reveal" => {
            clips::reveal(&arg_path(args)?);
            Ok(Value::Null)
        }
        "open" => {
            clips::open_default(&arg_path(args)?);
            Ok(Value::Null)
        }
        "openFolder" => {
            let _ = std::process::Command::new("explorer").arg(&root).spawn();
            Ok(Value::Null)
        }
        "openLogs" => {
            let _ = std::process::Command::new("explorer").arg(crate::config::app_dir()).spawn();
            Ok(Value::Null)
        }
        "copy" => {
            // What goes on the clipboard carries the logo; the saved clip stays clean.
            let src = arg_path(args)?;
            let quality = Config::load().0.quality;
            let stamped = clips::with_logo(&ffmpeg(shared)?, &src, quality, false, progress(proxy, &src))?;
            if !cfg!(debug_assertions) || std::env::var_os("CLIPR_SELFTEST").is_none() {
                clips::copy_to_clipboard(&stamped)?;
            }
            Ok(Value::Null)
        }
        "prepareCopy" => {
            // A clip was opened: make its logo'd copy now, so Copy is instant later.
            let src = arg_path(args)?;
            let quality = Config::load().0.quality;
            let _ = clips::with_logo(&ffmpeg(shared)?, &src, quality, true, progress(proxy, &src));
            Ok(Value::Null)
        }
        "shareDiscord" => {
            let src = arg_path(args)?;
            let dst = clips::share_discord(&ffmpeg(shared)?, &src, progress(proxy, &src))?;
            if !cfg!(debug_assertions) || std::env::var_os("CLIPR_SELFTEST").is_none() {
                clips::copy_to_clipboard(&dst)?;
            }
            let size = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
            Ok(json!({ "path": dst.to_string_lossy(), "size": size, "reencoded": dst != src }))
        }
        "delete" => {
            clips::recycle(&arg_path(args)?)?;
            Ok(Value::Null)
        }
        "rename" => {
            let src = arg_path(args)?;
            let dst = clips::rename(&src, args["name"].as_str().unwrap_or(""))?;
            crate::markers::rename(&src, &dst);
            info_json(&dst)
        }
        "trim" => {
            let src = arg_path(args)?;
            let (start, end) = (args["start"].as_f64().unwrap_or(0.0), args["end"].as_f64().unwrap_or(0.0));
            let dst = clips::trim(&ffmpeg(shared)?, &src, start, end)?;
            crate::markers::trimmed(&src, &dst, start, end);
            info_json(&dst)
        }
        "settings" => {
            let (cfg, err) = Config::load();
            Ok(json!({
                "config": cfg,
                "error": err,
                "autostart": crate::winutil::autostart_enabled(),
                "hdr": crate::game::hdr(cfg.monitor),
                "mics": mic_names(),
                "onboarded": onboarded_flag().exists(),
                "version": env!("CARGO_PKG_VERSION"),
                "installed": crate::update::installed(),
                "update": crate::update::ready().map(|r| r.version),
                "logDir": crate::config::app_dir(),
                "monitors": crate::game::outputs(),
                "usage": usage_json(&cfg.output_dir),
                "status": recorder_status().map(|s| s.describe()),
                // Rec's own recorder works on this PC (otherwise ffmpeg records).
                "engine": crate::engine::supported(),
            }))
        }
        "usage" => Ok(usage_json(&PathBuf::from(args["path"].as_str().context("missing path")?))),
        "browse" => {
            // Windows' folder picker, over this window. Null when it's cancelled.
            let start = PathBuf::from(args["path"].as_str().unwrap_or(""));
            let owner = shared.hwnd.load(std::sync::atomic::Ordering::Relaxed);
            let picked = crate::winutil::pick_folder(owner, "Save Clips To", &start)?;
            Ok(json!(picked.map(|p| p.to_string_lossy().into_owned())))
        }
        "report" => {
            // What a problem report needs, put on the clipboard and shown first.
            let text = crate::diag::report();
            let testing = cfg!(debug_assertions) && std::env::var_os("CLIPR_SELFTEST").is_some();
            let copied = testing || crate::winutil::copy_text(&text);
            Ok(json!({ "text": text, "copied": copied }))
        }
        "openIssues" => {
            crate::winutil::open_url(crate::update::ISSUES);
            Ok(Value::Null)
        }
        "licenses" => Ok(json!(NOTICES)),
        "onboarded" => {
            // The welcome tour has been seen (or skipped): don't show it again.
            std::fs::create_dir_all(crate::config::app_dir())?;
            std::fs::write(onboarded_flag(), b"")?;
            Ok(Value::Null)
        }
        "micMonitor" => {
            let on = args["on"].as_bool().unwrap_or(false);
            let device = args["device"].as_str().unwrap_or("default").to_string();
            let volume = args["volume"].as_f64().unwrap_or(1.0) as f32;
            let mut guard = shared.monitor.lock().unwrap();
            if !on {
                *guard = None;
                return Ok(Value::Null);
            }
            match guard.as_ref() {
                Some(m) if m.device == device => m.set_volume(volume),
                _ => {
                    *guard = None; // stop the old device first
                    *guard = Some(crate::monitor::Monitor::start(&device, volume)?);
                    // Meter: ~20 updates a second while listening.
                    let (shared, proxy) = (shared.clone(), proxy.clone());
                    std::thread::spawn(move || loop {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        let level = match shared.monitor.lock().unwrap().as_ref() {
                            Some(m) => m.take_level(),
                            None => break,
                        };
                        if proxy.send_event(UserEvent::Js(format!("__event('micLevel',{level:.3})"))).is_err() {
                            break;
                        }
                    });
                }
            }
            Ok(Value::Null)
        }
        "saveSettings" => {
            let cfg: Config = serde_json::from_value(args["config"].clone()).context("invalid settings")?;
            cfg.hotkey
                .parse::<global_hotkey::hotkey::HotKey>()
                .map_err(|e| anyhow!("hotkey \"{}\" isn't valid: {e}", cfg.hotkey))?;
            if !cfg.long_hotkey.is_empty() {
                cfg.long_hotkey
                    .parse::<global_hotkey::hotkey::HotKey>()
                    .map_err(|e| anyhow!("hotkey \"{}\" isn't valid: {e}", cfg.long_hotkey))?;
                anyhow::ensure!(!cfg.long_hotkey.eq_ignore_ascii_case(&cfg.hotkey), "the two clip hotkeys need to be different");
            }
            if !cfg.record_hotkey.is_empty() {
                cfg.record_hotkey
                    .parse::<global_hotkey::hotkey::HotKey>()
                    .map_err(|e| anyhow!("hotkey \"{}\" isn't valid: {e}", cfg.record_hotkey))?;
                anyhow::ensure!(
                    !cfg.record_hotkey.eq_ignore_ascii_case(&cfg.hotkey) && !cfg.record_hotkey.eq_ignore_ascii_case(&cfg.long_hotkey),
                    "the record hotkey needs to be different from the clip hotkeys"
                );
            }
            let text = toml::to_string_pretty(&cfg)?;
            std::fs::create_dir_all(crate::config::app_dir())?;
            std::fs::write(Config::path(), text)?; // the recorder picks this up live
            if let Some(on) = args["autostart"].as_bool() {
                crate::winutil::set_autostart(on);
            }
            let _ = std::fs::create_dir_all(&cfg.output_dir);
            *shared.root.lock().unwrap() = cfg.output_dir.clone();
            Ok(Value::Null)
        }
        "sound" => {
            // UI sounds follow the same switch and volume; Settings can preview a volume.
            let cfg = Config::load().0;
            let sound = crate::sounds::Sound::from_name(args["name"].as_str().unwrap_or("")).context("unknown sound")?;
            let volume = args["volume"].as_f64().map(|v| v as f32).unwrap_or(cfg.sound_volume);
            if cfg.sound || args["preview"].as_bool() == Some(true) {
                crate::sounds::play(sound, volume);
            }
            Ok(Value::Null)
        }
        "ready" => {
            let _ = proxy.send_event(UserEvent::Show);
            Ok(Value::Null)
        }
        "selftestDone" if cfg!(debug_assertions) => {
            println!("SELFTEST {}", serde_json::to_string_pretty(args)?);
            std::process::exit(0);
        }
        _ => Err(anyhow!("unknown command {cmd}")),
    }
}

fn info_json(path: &Path) -> Result<Value> {
    let game = path.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut clip = clips::clip_info(path, &game).context("clip not found")?;
    clip.kills = crate::markers::of(&crate::markers::all(), path).to_vec();
    clip.starred = crate::markers::is_starred(&crate::markers::starred(), path);
    Ok(clip_json(&clip))
}

/// Record mode, for the Record button: null, or how long it's been going.
fn recording_json() -> Value {
    match crate::buffer::current_recording().filter(|_| recorder_running()) {
        Some(r) => json!({ "elapsed": r.elapsed().as_secs(), "app": r.app }),
        None => Value::Null,
    }
}

/// What the running Rec says it's doing (nothing if it isn't running).
fn recorder_status() -> Option<crate::diag::Status> {
    crate::diag::get().filter(|_| recorder_running())
}

/// How much the clips in `root` take, and what's left on that drive.
fn usage_json(root: &Path) -> Value {
    let (clips, bytes) = clips::usage(root);
    // A folder that doesn't exist yet: ask about the nearest one that does.
    let free = root.ancestors().find(|p| p.exists()).and_then(crate::winutil::free_space);
    json!({ "clips": clips, "bytes": bytes, "free": free })
}

fn onboarded_flag() -> PathBuf {
    crate::config::app_dir().join("onboarded")
}

fn clip_json(c: &Clip) -> Value {
    let thumb = clips::thumb_path(&c.key);
    let mut v = serde_json::to_value(c).unwrap();
    v["thumb"] = if thumb.exists() { json!(media_url(&thumb)) } else { Value::Null };
    v["url"] = json!(media_url(Path::new(&c.path)));
    v
}

fn media_url(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut enc = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("/media?p={enc}")
}

fn ffmpeg(shared: &Shared) -> Result<PathBuf> {
    let mut slot = shared.ffmpeg.lock().unwrap();
    if slot.is_none() {
        *slot = Some(crate::recorder::find_ffmpeg(&Config::load().0)?);
    }
    Ok(slot.clone().unwrap())
}

/// Missing thumbnails are made in the background, in batches (one ffmpeg launch
/// each), and pushed to the page as they finish.
fn queue_thumbs(shared: &Arc<Shared>, proxy: &EventLoopProxy<UserEvent>, list: &[Clip]) {
    {
        let mut pending = shared.thumb_pending.lock().unwrap();
        let mut q = shared.thumb_queue.lock().unwrap();
        for c in list {
            if !clips::thumb_path(&c.key).exists() && pending.insert(c.key.clone()) {
                q.push_back(c.clone());
            }
        }
    }
    let mut running = shared.thumb_worker.lock().unwrap();
    if *running {
        return;
    }
    *running = true;
    let (shared, proxy) = (shared.clone(), proxy.clone());
    std::thread::spawn(move || {
        loop {
            let batch: Vec<Clip> = {
                let mut q = shared.thumb_queue.lock().unwrap();
                let n = q.len().min(12);
                q.drain(..n).collect()
            };
            if batch.is_empty() {
                *shared.thumb_worker.lock().unwrap() = false;
                break;
            }
            let Ok(ff) = ffmpeg(&shared) else {
                *shared.thumb_worker.lock().unwrap() = false;
                break;
            };
            let items: Vec<_> = batch.iter().map(|c| (PathBuf::from(&c.path), clips::thumb_path(&c.key))).collect();
            clips::generate_thumbs(&ff, &items);
            let mut done = serde_json::Map::new();
            for c in &batch {
                let t = clips::thumb_path(&c.key);
                if t.exists() {
                    done.insert(c.key.clone(), json!(media_url(&t)));
                }
            }
            let _ = proxy.send_event(UserEvent::Js(format!("__event('thumbs',{})", Value::Object(done))));
        }
    });
}

/// The recorder holds a named mutex for its whole life (single-instance guard).
fn recorder_running() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let name: Vec<u16> = "Local\\clipr-single-instance\0".encode_utf16().collect();
    unsafe {
        let h = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
        if h.is_null() {
            return false;
        }
        CloseHandle(h);
        true
    }
}

fn mic_names() -> Vec<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    cpal::default_host()
        .input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Taskbar / Alt+Tab icon: 64 px is an exact 4x of the mark's grid, so Windows
/// only ever scales it down.
fn window_icon() -> Icon {
    Icon::from_rgba(crate::logo::rgba(64, crate::winutil::taskbar_light()), 64, 64).expect("icon")
}
