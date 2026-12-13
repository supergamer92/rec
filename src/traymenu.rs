//! The tray icon's menu: a small panel in the same materials as the rest of Rec
//! (lit near-black plate, hairlines, red only where it means something), instead
//! of Windows' stock menu. Plain Win32 + GDI like the clip
//! pop-up: no webview, and its animation timer only runs while it's open.
//!
//! It runs on the main thread; picking something posts `WM_TRAY_CMD` (wParam = a
//! `Cmd`) to that thread's message loop.

use crate::overlay::{
    EDGE, EDGE_LIT, INK, LABEL_2, PLATE_BL, PLATE_BR, PLATE_TL, PLATE_TR, REC, Rgb, TEXT, ease_out, fill, gradient_h,
    gradient_quad, make_font, mix, rgb, wide,
};
use std::sync::Mutex;
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SetFocus, TME_LEAVE, VK_LBUTTON, VK_RBUTTON, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_SPACE, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const WM_TRAY_CMD: u32 = WM_APP + 7;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_ANIM: usize = 1;
const FRAME_MS: u32 = 15;
const OPEN_MS: f32 = 150.0;
const HOVER_MS: f32 = 110.0;
const RISE: f32 = 6.0;

// Layout in 96-DPI pixels.
const W: f32 = 272.0;
const HEAD: f32 = 62.0;
const ROW: f32 = 32.0;
const GAP: f32 = 9.0; // a separator
const PAD: f32 = 6.0; // above the first row and below the last
const SIDE: f32 = 16.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmd {
    Save = 1,
    SaveLong,
    LastClip,
    Open,
    Folder,
    AutoClip,
    Autostart,
    Settings,
    Quit,
    Record,
    Update,
    Pause,
}

impl Cmd {
    const ALL: [Cmd; 12] = [
        Cmd::Save,
        Cmd::SaveLong,
        Cmd::LastClip,
        Cmd::Open,
        Cmd::Folder,
        Cmd::AutoClip,
        Cmd::Autostart,
        Cmd::Settings,
        Cmd::Quit,
        Cmd::Record,
        Cmd::Update,
        Cmd::Pause,
    ];

    pub fn from(w: usize) -> Option<Cmd> {
        Cmd::ALL.into_iter().find(|c| *c as usize == w)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Recording {
    On,
    Starting,
    Off,
    /// Waiting for a game (record_only_in_games).
    Paused,
    /// Paused by you, with the switch in this menu.
    Held,
}

/// What the panel shows; filled in by the main loop each time it opens.
#[derive(Clone, Debug)]
pub struct State {
    pub recording: Recording,
    pub clip_seconds: u32,
    pub hotkey: String,
    /// The long-clip hotkey and length, if it's set.
    pub long: Option<(String, u32)>,
    /// The game the kill detector is watching right now.
    pub watching: Option<&'static str>,
    pub has_last: bool,
    pub auto_clip: bool,
    pub autostart: bool,
    /// Record mode: seconds since the recording started, if one is running.
    pub record: Option<u64>,
    pub record_hotkey: String,
    /// A downloaded update's version, waiting for a restart.
    pub update: Option<String>,
}

/// "12:34", or "1:02:03" past an hour.
pub fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Switch(bool),
    Quiet,
}

struct Row {
    cmd: Cmd,
    label: &'static str,
    hint: String,
    kind: Kind,
    enabled: bool,
    /// A separator goes above this row.
    gap: bool,
}

fn rows(s: &State) -> Vec<Row> {
    let row = |cmd, label, hint: &str, kind, enabled, gap| Row { cmd, label, hint: hint.into(), kind, enabled, gap };
    let recording = matches!(s.recording, Recording::On | Recording::Starting);
    let mut v = vec![row(Cmd::Save, "Save Clip", &s.hotkey, Kind::Plain, recording, false)];
    if let Some((key, _)) = &s.long {
        v.push(row(Cmd::SaveLong, "Save Long Clip", key, Kind::Plain, recording, false));
    }
    v.push(match s.record {
        Some(secs) => row(Cmd::Record, "Stop Recording", &clock(secs), Kind::Plain, true, false),
        None => row(Cmd::Record, "Start Recording", &s.record_hotkey, Kind::Plain, true, false),
    });
    v.extend([
        row(Cmd::LastClip, "Show Last Clip", "", Kind::Plain, s.has_last, false),
        row(Cmd::Open, "Open Rec", "", Kind::Plain, true, true),
        row(Cmd::Folder, "Clips Folder", "", Kind::Plain, true, false),
        // A recording you started runs whatever this says, so it can't be set then.
        row(Cmd::Pause, "Pause Rec", "", Kind::Switch(s.recording == Recording::Held), s.record.is_none(), true),
        row(Cmd::AutoClip, "Clip My Kills", "", Kind::Switch(s.auto_clip), true, false),
        row(Cmd::Autostart, "Start with Windows", "", Kind::Switch(s.autostart), true, false),
        row(Cmd::Settings, "Settings", "", Kind::Plain, true, false),
        row(Cmd::Quit, "Quit Rec", "", Kind::Quiet, true, true),
    ]);
    if let Some(ver) = &s.update {
        // Just above Quit.
        let at = v.len() - 1;
        v.insert(at, row(Cmd::Update, "Restart to Update", ver, Kind::Plain, true, true));
        v[at + 1].gap = false;
    }
    v
}

/// Each row's top and bottom, in 96-DPI pixels, and the panel's height.
fn layout(rows: &[Row]) -> (Vec<(f32, f32)>, f32) {
    let mut y = HEAD + PAD;
    let mut out = Vec::new();
    for r in rows {
        if r.gap {
            y += GAP;
        }
        out.push((y, y + ROW));
        y += ROW;
    }
    (out, y + PAD)
}

struct Panel {
    state: State,
    rows: Vec<Row>,
    hover: Option<usize>,
    /// Per row: highlight (0..1) and switch position (0 off .. 1 on), animated.
    glow: Vec<f32>,
    knob: Vec<f32>,
    opened: Instant,
    last_frame: Instant,
    scale: f32,
    /// Final position (physical pixels).
    x: i32,
    y: i32,
}

static PANEL: Mutex<Option<Panel>> = Mutex::new(None);
static MAIN_THREAD: Mutex<u32> = Mutex::new(0);

#[derive(Clone, Copy)]
pub struct TrayMenu(isize);

/// Create on the main thread (its messages go through the main loop).
pub fn create() -> TrayMenu {
    unsafe {
        *MAIN_THREAD.lock().unwrap() = GetCurrentThreadId();
        let class = wide("RecTrayMenu");
        let hinst = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_DROPSHADOW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE); // never in your clips
        TrayMenu(hwnd as isize)
    }
}

impl TrayMenu {
    /// Opens the panel next to `at` (the click, in physical screen pixels).
    pub fn show(&self, at: (i32, i32), state: State) {
        unsafe {
            let hwnd = self.0 as HWND;
            let pt = POINT { x: at.0, y: at.1 };
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let (mut dx, mut dy) = (96u32, 96u32);
            GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let s = dx.max(96) as f32 / 96.0;
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(mon, &mut mi);
            let work = mi.rcWork;
            let rows = rows(&state);
            let (_, height) = layout(&rows);
            let (w, h) = ((W * s) as i32, (height * s) as i32);
            let m = (8.0 * s) as i32;
            // Right-aligned to the click, above the taskbar (or below it if it's on top).
            let x = (at.0 - w + m * 2).clamp(work.left + m, (work.right - w - m).max(work.left + m));
            let y = if at.1 < work.top {
                work.top + m
            } else {
                (at.1.min(work.bottom) - h - m).clamp(work.top + m, (work.bottom - h - m).max(work.top + m))
            };
            let knob = rows.iter().map(|r| if let Kind::Switch(true) = r.kind { 1.0 } else { 0.0 }).collect();
            let n = rows.len();
            *PANEL.lock().unwrap() = Some(Panel {
                state,
                rows,
                hover: None,
                glow: vec![0.0; n],
                knob,
                opened: Instant::now(),
                last_frame: Instant::now(),
                scale: s,
                x,
                y,
            });
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
            SetWindowPos(hwnd, HWND_TOPMOST, x, y + (RISE * s) as i32, w, h, SWP_SHOWWINDOW);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            SetTimer(hwnd, TIMER_ANIM, FRAME_MS, None);
        }
    }
}

unsafe fn hide(hwnd: HWND) {
    unsafe {
        KillTimer(hwnd, TIMER_ANIM);
        ShowWindow(hwnd, SW_HIDE);
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        *PANEL.lock().unwrap() = None;
    }
}

unsafe fn post(cmd: Cmd) {
    unsafe {
        PostThreadMessageW(*MAIN_THREAD.lock().unwrap(), WM_TRAY_CMD, cmd as usize, 0);
    }
}

/// Picks row `i`: switches flip in place and stay open; everything else closes.
unsafe fn pick(hwnd: HWND, i: usize) {
    unsafe {
        let mut guard = PANEL.lock().unwrap();
        let Some(p) = guard.as_mut() else { return };
        let Some(r) = p.rows.get_mut(i) else { return };
        if !r.enabled {
            return;
        }
        let cmd = r.cmd;
        if let Kind::Switch(on) = r.kind {
            r.kind = Kind::Switch(!on);
            if cmd == Cmd::Pause {
                // The header and the save rows follow the switch at once.
                p.state.recording = if on { Recording::Starting } else { Recording::Held };
                for (row, fresh) in p.rows.iter_mut().zip(rows(&p.state)) {
                    row.enabled = fresh.enabled;
                }
            }
            drop(guard);
            post(cmd);
            return;
        }
        drop(guard);
        hide(hwnd);
        post(cmd);
    }
}

/// The row under a point (client pixels).
fn row_at(p: &Panel, y: i32) -> Option<usize> {
    let (spans, _) = layout(&p.rows);
    let y = y as f32 / p.scale;
    spans.iter().position(|&(t, b)| y >= t && y < b)
}

/// Next enabled row from `from`, going `dir` (+1 / -1), wrapping.
fn step(p: &Panel, dir: i32) -> Option<usize> {
    let n = p.rows.len() as i32;
    let mut i = p.hover.map_or(if dir > 0 { -1 } else { n }, |h| h as i32);
    for _ in 0..n {
        i = (i + dir).rem_euclid(n);
        if p.rows[i as usize].enabled {
            return Some(i as usize);
        }
    }
    None
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TIMER if wp == TIMER_ANIM => {
                tick(hwnd);
                0
            }
            WM_ACTIVATE => {
                if (wp & 0xFFFF) as u32 == WA_INACTIVE {
                    hide(hwnd); // clicked elsewhere
                }
                0
            }
            WM_MOUSEMOVE => {
                let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
                if let Some(p) = PANEL.lock().unwrap().as_mut() {
                    p.hover = row_at(p, y).filter(|&i| p.rows[i].enabled);
                }
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                TrackMouseEvent(&mut tme);
                0
            }
            WM_MOUSELEAVE => {
                if let Some(p) = PANEL.lock().unwrap().as_mut() {
                    p.hover = None;
                }
                0
            }
            WM_LBUTTONUP => {
                let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let i = PANEL.lock().unwrap().as_ref().and_then(|p| row_at(p, y));
                if let Some(i) = i {
                    pick(hwnd, i);
                }
                0
            }
            WM_KEYDOWN => {
                let key = wp as u16;
                if key == VK_ESCAPE {
                    hide(hwnd);
                } else if key == VK_UP || key == VK_DOWN {
                    if let Some(p) = PANEL.lock().unwrap().as_mut() {
                        p.hover = step(p, if key == VK_DOWN { 1 } else { -1 });
                    }
                } else if key == VK_RETURN || key == VK_SPACE {
                    let i = PANEL.lock().unwrap().as_ref().and_then(|p| p.hover);
                    if let Some(i) = i {
                        pick(hwnd, i);
                    }
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                if let Some(p) = PANEL.lock().unwrap().as_ref() {
                    let mut rc: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut rc);
                    let mem = CreateCompatibleDC(hdc);
                    let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
                    let old = SelectObject(mem, bmp);
                    draw(mem, rc.right, rc.bottom, p);
                    BitBlt(hdc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                    DeleteObject(bmp);
                    DeleteDC(mem);
                }
                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// How much of the pixel at (x, y) a shape with round ends covers. The shape fills
/// (0, 0)..(w, h) and its ends are half-circles (a circle when w == h).
fn pill_cover(x: i32, y: i32, w: f32, h: f32) -> f32 {
    let r = h / 2.0;
    let mut inside = 0;
    for sy in 0..4 {
        for sx in 0..4 {
            let (px, py) = (x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0);
            // Distance from the line down the middle of the shape.
            let dx = px - px.clamp(r, (w - r).max(r));
            let dy = py - r;
            if dx * dx + dy * dy <= r * r {
                inside += 1;
            }
        }
    }
    inside as f32 / 16.0
}

/// Fills a shape with round ends, its edge blended into what's drawn there already.
unsafe fn pill(mem: HDC, x0: i32, y0: i32, x1: i32, y1: i32, c: Rgb) {
    let (w, h) = (x1 - x0, y1 - y0);
    if w <= 0 || h <= 0 {
        return;
    }
    // Only the ends are curved: the stretch between them is one rectangle.
    let cap = ((h + 1) / 2).min(w);
    unsafe {
        if w > cap * 2 {
            fill(mem, x0 + cap, y0, x1 - cap, y1, c);
        }
        for y in 0..h {
            for x in (0..cap).chain((w - cap).max(cap)..w) {
                let cover = pill_cover(x, y, w as f32, h as f32);
                if cover >= 0.999 {
                    SetPixelV(mem, x0 + x, y0 + y, rgb(c));
                } else if cover > 0.0 {
                    let under = GetPixel(mem, x0 + x, y0 + y);
                    let under = ((under & 0xFF) as u8, ((under >> 8) & 0xFF) as u8, ((under >> 16) & 0xFF) as u8);
                    SetPixelV(mem, x0 + x, y0 + y, rgb(mix(under, c, cover)));
                }
            }
        }
    }
}

/// One frame: open (fade + rise), hover glows and switch knobs ease toward where
/// they should be, the recording square breathes.
unsafe fn tick(hwnd: HWND) {
    unsafe {
        // A click anywhere else closes it, even if Windows didn't let it take focus.
        let opened = PANEL.lock().unwrap().as_ref().map(|p| p.opened);
        let pressed = |vk: u16| GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0;
        if opened.is_some_and(|o| o.elapsed().as_millis() > 150) && (pressed(VK_LBUTTON) || pressed(VK_RBUTTON)) {
            let (mut pt, mut rc): (POINT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut rc);
            if pt.x < rc.left || pt.x >= rc.right || pt.y < rc.top || pt.y >= rc.bottom {
                hide(hwnd);
                return;
            }
        }
        let mut guard = PANEL.lock().unwrap();
        let Some(p) = guard.as_mut() else { return };
        let dt = p.last_frame.elapsed().as_secs_f32() * 1000.0;
        p.last_frame = Instant::now();
        let k = (dt / HOVER_MS).min(1.0);
        for i in 0..p.rows.len() {
            let want = if p.hover == Some(i) { 1.0 } else { 0.0 };
            p.glow[i] += (want - p.glow[i]) * k.max(0.15);
            let on = if let Kind::Switch(true) = p.rows[i].kind { 1.0 } else { 0.0 };
            p.knob[i] += (on - p.knob[i]) * k.max(0.2);
        }
        let open = ease_out(p.opened.elapsed().as_secs_f32() * 1000.0 / OPEN_MS);
        SetLayeredWindowAttributes(hwnd, 0, (250.0 * open) as u8, LWA_ALPHA);
        let rise = ((1.0 - open) * RISE * p.scale) as i32;
        SetWindowPos(hwnd, std::ptr::null_mut(), p.x, p.y + rise, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

unsafe fn draw(mem: HDC, w: i32, h: i32, p: &Panel) {
    unsafe {
        let s = p.scale;
        let px = |v: f32| (v * s).round() as i32;
        let one = px(1.0).max(1);
        let base = mix(PLATE_BL, PLATE_BR, 0.5);
        let t = p.opened.elapsed().as_secs_f32();

        // Plate, lit from the top left, hairline frame with a brighter top edge.
        gradient_quad(mem, 0, 0, w, h, PLATE_TL, PLATE_TR, PLATE_BL, PLATE_BR);
        fill(mem, 0, 0, w, one, EDGE);
        fill(mem, 0, h - one, w, h, EDGE);
        fill(mem, 0, 0, one, h, EDGE);
        fill(mem, w - one, 0, w, h, EDGE);
        gradient_h(mem, one, 0, w - one, one, EDGE_LIT, EDGE);
        SetBkMode(mem, TRANSPARENT as i32);
        let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;

        // Header: the mark, the name, and what Rec is doing.
        let n = px(22.0) & !1;
        let (ox, oy) = (px(SIDE) as i64, px(14.0) as i64);
        let (brackets, dot) = crate::logo::shapes(n as u32);
        let rect = |(x0, y0, x1, y1): crate::logo::Px, c: Rgb| fill(mem, (ox + x0) as i32, (oy + y0) as i32, (ox + x1) as i32, (oy + y1) as i32, c);
        let breathe = 0.45 + 0.55 * (0.5 + 0.5 * (t * 3.2).cos());
        let status = match p.state.recording {
            _ if p.state.record.is_some() => mix(base, REC, breathe),
            Recording::On => mix(base, REC, breathe),
            Recording::Starting => mix(base, (226, 176, 92), breathe),
            Recording::Off | Recording::Paused | Recording::Held => (88, 88, 94),
        };
        for r in brackets {
            rect(r, if p.state.record.is_some() { REC } else { INK });
        }
        let idle = matches!(p.state.recording, Recording::Off | Recording::Paused | Recording::Held) && p.state.record.is_none();
        rect(dot, if idle { (88, 88, 94) } else { mix(base, REC, 0.5 + 0.5 * breathe) });

        let tx = px(SIDE) + n + px(12.0);
        let title_font = make_font(px(14.5), 600, "Segoe UI Variable Display");
        let small = make_font(px(12.0), 400, "Segoe UI Variable Text");
        let label_font = make_font(px(13.0), 400, "Segoe UI Variable Text");
        let old_font = SelectObject(mem, title_font);
        SetTextColor(mem, rgb(TEXT));
        let title = wide(crate::config::APP_NAME);
        let mut r = RECT { left: tx, top: px(12.0), right: w - px(SIDE), bottom: px(30.0) };
        DrawTextW(mem, title.as_ptr(), -1, &mut r, flags);
        if let Some(game) = p.state.watching {
            // The kill detector is on a game right now.
            SelectObject(mem, small);
            SetTextColor(mem, rgb(mix(LABEL_2, REC, 0.45)));
            let watching = wide(&format!("Watching {game}"));
            let mut r = RECT { left: tx + px(40.0), top: px(12.0), right: w - px(SIDE), bottom: px(30.0) };
            DrawTextW(mem, watching.as_ptr(), -1, &mut r, flags | DT_RIGHT);
        }

        let sq = px(6.0).max(4);
        let mid = px(41.0);
        fill(mem, tx, mid - sq / 2, tx + sq, mid - sq / 2 + sq, status);
        SelectObject(mem, small);
        SetTextColor(mem, rgb(LABEL_2));
        let what = match p.state.recording {
            _ if p.state.record.is_some() => format!("Recording · {}", clock(p.state.record.unwrap_or(0))),
            Recording::On => format!("Ready · Last {}s", p.state.clip_seconds),
            Recording::Starting => "Starting".to_string(),
            Recording::Off => "Not Recording".to_string(),
            Recording::Paused => "Paused · Waiting for a Game".to_string(),
            Recording::Held => "Paused".to_string(),
        };
        let what = wide(&what);
        let mut r = RECT { left: tx + sq + px(8.0), top: mid - px(9.0), right: w - px(SIDE), bottom: mid + px(9.0) };
        DrawTextW(mem, what.as_ptr(), -1, &mut r, flags);
        fill(mem, one, px(HEAD) - one, w - one, px(HEAD), EDGE);

        // Rows.
        let (spans, _) = layout(&p.rows);
        for (i, (row, &(top, bottom))) in p.rows.iter().zip(&spans).enumerate() {
            if row.gap {
                let y = px(top - GAP / 2.0);
                gradient_h(mem, px(SIDE), y, w - px(SIDE), y + one, EDGE, mix(EDGE, base, 0.6));
            }
            let (t0, b0) = (px(top), px(bottom));
            let g = p.glow[i];
            if g > 0.01 {
                // A faint lift with the red light coming in from the left edge.
                let lift = mix(base, (255, 255, 255), 0.05 * g);
                gradient_h(mem, one, t0, w - one, b0, mix(lift, REC, 0.10 * g), lift);
                fill(mem, one, t0, one + px(2.0), b0, mix(base, REC, g));
            }
            let color = if !row.enabled {
                (78, 78, 84)
            } else if row.kind == Kind::Quiet {
                mix(LABEL_2, TEXT, g)
            } else {
                TEXT
            };
            SelectObject(mem, label_font);
            SetTextColor(mem, rgb(color));
            let label = wide(row.label);
            let mut r = RECT { left: px(SIDE), top: t0, right: w - px(SIDE + 60.0), bottom: b0 };
            DrawTextW(mem, label.as_ptr(), -1, &mut r, flags);

            let right = w - px(SIDE);
            match row.kind {
                Kind::Switch(_) => {
                    // The same switch as in Settings: a round track, red when on,
                    // and a white knob.
                    let (tw, th) = (px(30.0), px(18.0));
                    let (x0, y0) = (right - tw, (t0 + b0) / 2 - th / 2);
                    let on = p.knob[i];
                    let dim = if row.enabled { 0.0 } else { 0.55 };
                    let track = mix(mix((62, 62, 68), mix(base, REC, 0.86), on), base, dim);
                    pill(mem, x0, y0, x0 + tw, y0 + th, track);
                    let inset = px(2.0);
                    let kw = th - inset * 2;
                    let kx = x0 + inset + ((tw - kw - inset * 2) as f32 * on) as i32;
                    pill(mem, kx, y0 + inset, kx + kw, y0 + inset + kw, mix(mix((214, 214, 220), (255, 255, 255), on), base, dim));
                }
                _ if !row.hint.is_empty() => {
                    SelectObject(mem, small);
                    SetTextColor(mem, rgb(if row.enabled { LABEL_2 } else { (70, 70, 76) }));
                    let hint = wide(&row.hint);
                    let mut r = RECT { left: right - px(90.0), top: t0, right, bottom: b0 };
                    DrawTextW(mem, hint.as_ptr(), -1, &mut r, flags | DT_RIGHT);
                }
                _ => {}
            }
        }

        SelectObject(mem, old_font);
        DeleteObject(title_font);
        DeleteObject(small);
        DeleteObject(label_font);
    }
}

/// Debug builds: `rec.exe --render-tray <dir> [scale]` draws the panel in a few
/// states into BMP files, to check the design without showing anything on screen.
#[cfg(debug_assertions)]
pub fn render_to_files(dir: &std::path::Path, scale: f32) {
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let state = |recording, watching, has_last, auto_clip, record| State {
            recording,
            clip_seconds: 30,
            hotkey: "F8".into(),
            long: Some(("F9".into(), 120)),
            watching,
            has_last,
            auto_clip,
            autostart: true,
            record,
            record_hotkey: "Ctrl+F9".into(),
            update: record.is_none().then(|| "0.3.0".to_string()),
        };
        let cases = [
            (state(Recording::On, None, true, true, None), Some(0), 0.4),
            (state(Recording::On, Some("Valorant"), true, true, Some(754)), Some(2), 1.3),
            (state(Recording::Off, None, false, false, None), Some(7), 0.0),
            (state(Recording::Paused, None, true, true, None), None, 0.0),
            (state(Recording::Held, None, true, false, None), Some(6), 0.0),
            // As it usually looks, for the README (no update waiting).
            (State { update: None, ..state(Recording::On, None, true, true, None) }, Some(0), 0.4),
        ];
        for (i, (st, hover, t)) in cases.into_iter().enumerate() {
            let rows = rows(&st);
            let (_, height) = layout(&rows);
            let (w, h) = ((W * scale) as i32, (height * scale) as i32);
            let n = rows.len();
            let knob = rows.iter().map(|r| if let Kind::Switch(true) = r.kind { 1.0 } else { 0.0 }).collect();
            let mut glow = vec![0.0; n];
            if let Some(h) = hover {
                glow[h] = 1.0;
            }
            let p = Panel {
                state: st,
                rows,
                hover,
                glow,
                knob,
                opened: Instant::now() - std::time::Duration::from_secs_f32(t),
                last_frame: Instant::now(),
                scale,
                x: 0,
                y: 0,
            };
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp);
            draw(mem, w, h, &p);
            SelectObject(mem, old);
            crate::overlay::save_bmp(mem, bmp, w, h, &dir.join(format!("tray_{i}.bmp")));
            DeleteObject(bmp);
            DeleteDC(mem);
        }
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            recording: Recording::On,
            clip_seconds: 30,
            hotkey: "F8".into(),
            long: None,
            watching: None,
            has_last: false,
            auto_clip: true,
            autostart: false,
            record: None,
            record_hotkey: String::new(),
            update: None,
        }
    }

    #[test]
    fn rows_and_separators_lay_out_top_to_bottom() {
        let rows = rows(&state());
        let (spans, height) = layout(&rows);
        assert_eq!(spans.len(), rows.len());
        assert!(spans.windows(2).all(|w| w[1].0 >= w[0].1));
        assert_eq!(spans[0].0, HEAD + PAD);
        let gaps = rows.iter().filter(|r| r.gap).count() as f32;
        assert_eq!(height, HEAD + PAD * 2.0 + ROW * rows.len() as f32 + GAP * gaps);
    }

    #[test]
    fn keys_skip_rows_that_cant_be_picked() {
        let rows = rows(&state()); // no last clip yet: that row is off
        assert!(rows[1].cmd == Cmd::Record && rows[2].cmd == Cmd::LastClip && !rows[2].enabled);
        let n = rows.len();
        let mut p = Panel {
            state: state(),
            rows,
            hover: Some(1),
            glow: vec![0.0; n],
            knob: vec![0.0; n],
            opened: Instant::now(),
            last_frame: Instant::now(),
            scale: 1.0,
            x: 0,
            y: 0,
        };
        assert_eq!(step(&p, 1), Some(3));
        p.hover = Some(0);
        assert_eq!(step(&p, -1), Some(n - 1)); // wraps to Quit
        assert_eq!(row_at(&p, (HEAD + PAD + 1.0) as i32), Some(0));
        assert_eq!(row_at(&p, 5), None); // the header
    }

    #[test]
    fn a_round_switch_is_round() {
        // A 30 x 18 track: square in the middle, nothing in the corners, and a
        // soft edge where the curve crosses a pixel.
        assert_eq!(pill_cover(15, 9, 30.0, 18.0), 1.0);
        assert_eq!(pill_cover(0, 0, 30.0, 18.0), 0.0);
        assert_eq!(pill_cover(29, 17, 30.0, 18.0), 0.0);
        assert_eq!(pill_cover(0, 9, 30.0, 18.0), 1.0);
        let edge = pill_cover(2, 2, 30.0, 18.0);
        assert!(edge > 0.0 && edge < 1.0, "{edge}");
        // The same on both ends, and a knob (w == h) is a circle.
        for y in 0..18 {
            for x in 0..15 {
                assert_eq!(pill_cover(x, y, 30.0, 18.0), pill_cover(29 - x, y, 30.0, 18.0));
            }
        }
        let area: f32 = (0..14).flat_map(|y| (0..14).map(move |x| pill_cover(x, y, 14.0, 14.0))).sum();
        assert!((area - std::f32::consts::PI * 49.0).abs() < 2.0, "{area}");
    }

    #[test]
    fn commands_round_trip() {
        for c in Cmd::ALL {
            assert_eq!(Cmd::from(c as usize), Some(c));
        }
        assert_eq!(Cmd::from(0), None);
        assert_eq!(Cmd::from(Cmd::Pause as usize + 1), None, "a new command is missing from Cmd::ALL");
    }

    #[test]
    fn pausing_turns_saving_off_and_a_recording_locks_the_switch() {
        let find = |s: &State, cmd| rows(s).into_iter().find(|r| r.cmd == cmd).unwrap();
        let on = state();
        assert!(find(&on, Cmd::Save).enabled);
        assert!(find(&on, Cmd::Pause).kind == Kind::Switch(false) && find(&on, Cmd::Pause).enabled);
        let held = State { recording: Recording::Held, ..state() };
        assert!(!find(&held, Cmd::Save).enabled);
        assert!(find(&held, Cmd::Pause).kind == Kind::Switch(true));
        // Starting a recording is how you record anyway while paused.
        assert!(find(&held, Cmd::Record).enabled);
        let recording = State { record: Some(12), ..state() };
        assert!(!find(&recording, Cmd::Pause).enabled);
    }
}
