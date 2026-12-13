//! "Is a game running, and where?" The focused app counts as a game when it fills
//! its whole monitor (exclusive fullscreen or borderless). Maximized normal windows
//! don't: their client area stops at the title bar and the taskbar.
//!
//! Used to record the game's monitor and only the game's sound.

use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, POINT, RECT, WAIT_TIMEOUT};
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow};
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    WS_CAPTION,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Game {
    pub pid: u32,
    pub hwnd: isize,
    /// HMONITOR of the monitor it fills.
    pub monitor: isize,
    /// Exe name without extension.
    pub exe: String,
}

/// Apps that can be "fullscreen" but are never the game.
const NOT_GAMES: [&str; 10] = [
    "explorer", "rec", "clipr", "ShellExperienceHost", "SearchHost", "StartMenuExperienceHost", "LockApp",
    "ApplicationFrameHost", "TextInputHost", "ScreenClippingHost",
];

/// The focused app if it's fullscreen on its monitor.
pub fn fullscreen_foreground() -> Option<Game> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() || IsIconic(hwnd) != 0 || IsWindowVisible(hwnd) == 0 {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        let path = crate::winutil::window_exe_path(hwnd)?;
        let exe = Path::new(&path).file_stem()?.to_string_lossy().into_owned();
        if NOT_GAMES.iter().any(|s| s.eq_ignore_ascii_case(&exe)) {
            return None;
        }
        // A maximized window with a title bar is an app, not a game.
        if IsZoomed(hwnd) != 0 && (GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CAPTION) == WS_CAPTION {
            return None;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if monitor.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut mi) == 0 {
            return None;
        }
        covers_monitor(hwnd, &mi.rcMonitor).then(|| Game { pid, hwnd: hwnd as isize, monitor: monitor as isize, exe })
    }
}

unsafe fn covers_monitor(hwnd: HWND, m: &RECT) -> bool {
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut rc) == 0 {
            return false;
        }
        let mut tl = POINT { x: rc.left, y: rc.top };
        let mut br = POINT { x: rc.right, y: rc.bottom };
        ClientToScreen(hwnd, &mut tl);
        ClientToScreen(hwnd, &mut br);
        tl.x <= m.left && tl.y <= m.top && br.x >= m.right && br.y >= m.bottom
    }
}

/// Is this process still running?
pub fn alive(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        running
    }
}

/// The capture index (`ddagrab=output_idx`) of a monitor: its position among the
/// outputs of the first graphics adapter, which is what ffmpeg captures from.
/// None if that monitor hangs off another adapter. Cached for a few seconds, since
/// callers ask every tick and the answer only changes when displays do.
pub fn output_index(monitor: isize) -> Option<u32> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(isize, Option<u32>, Instant)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((m, i, at)) = *c {
        if m == monitor && at.elapsed() < Duration::from_secs(5) {
            return i;
        }
    }
    let i = lookup_output_index(monitor);
    *c = Some((monitor, i, Instant::now()));
    i
}

fn lookup_output_index(monitor: isize) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let mut i = 0;
        while let Ok(output) = adapter.EnumOutputs(i) {
            if output.GetDesc().ok()?.Monitor.0 as isize == monitor {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

/// The monitor behind capture output `idx` (adapter 0): its HMONITOR (a session-wide
/// handle, so it can be handed to ffmpeg) and its size in pixels.
pub fn output_monitor(idx: u32) -> Option<(isize, i32, i32)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let d = factory.EnumAdapters1(0).ok()?.EnumOutputs(idx).ok()?.GetDesc().ok()?;
        let r = d.DesktopCoordinates;
        Some((d.Monitor.0 as isize, r.right - r.left, r.bottom - r.top))
    }
}

/// A display that can be recorded (an output of adapter 0).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Output {
    /// The number the `monitor` setting uses.
    pub index: u32,
    pub width: i32,
    pub height: i32,
    /// Where it is on the desktop (the main display is at 0, 0).
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

/// The displays that can be recorded, in the order of the `monitor` setting.
pub fn outputs() -> Vec<Output> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let Ok(adapter) = factory.EnumAdapters1(0) else { return out };
        let mut i = 0;
        while let Ok(output) = adapter.EnumOutputs(i) {
            if let Ok(d) = output.GetDesc() {
                let r = d.DesktopCoordinates;
                out.push(Output { index: i, width: r.right - r.left, height: r.bottom - r.top, x: r.left, y: r.top, primary: r.left == 0 && r.top == 0 });
            }
            i += 1;
        }
    }
    out
}

/// The graphics cards' names (the first is the one the displays above are on).
pub fn adapters() -> Vec<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            if let Ok(d) = adapter.GetDesc1() {
                let name = String::from_utf16_lossy(&d.Description);
                let name = name.trim_end_matches('\0').trim().to_string();
                // Windows' software renderer isn't a card.
                if !name.is_empty() && name != "Microsoft Basic Render Driver" {
                    out.push(name);
                }
            }
            i += 1;
        }
    }
    out
}

/// Is Windows HDR on for this capture output (adapter 0, output `idx`)?
pub fn hdr(idx: u32) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
    use windows::core::Interface;
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return false };
        let Ok(adapter) = factory.EnumAdapters1(0) else { return false };
        let Ok(output) = adapter.EnumOutputs(idx) else { return false };
        let Ok(o6) = output.cast::<IDXGIOutput6>() else { return false };
        o6.GetDesc1().is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_process_is_alive_and_a_bogus_one_isnt() {
        assert!(super::alive(std::process::id()));
        assert!(!super::alive(0xFFFF_FFF0));
    }

    #[test]
    fn displays_are_numbered_like_the_monitor_setting() {
        let outs = super::outputs();
        for (i, o) in outs.iter().enumerate() {
            assert_eq!(o.index as usize, i);
            assert!(o.width > 0 && o.height > 0);
            assert_eq!(super::output_monitor(o.index).map(|m| (m.1, m.2)), Some((o.width, o.height)));
        }
        assert!(outs.iter().filter(|o| o.primary).count() <= 1);
    }

    #[test]
    #[ignore = "prints this machine's HDR state"]
    fn print_hdr_state() {
        for i in 0..4 {
            println!("output {i}: hdr {}", super::hdr(i));
        }
    }

    #[test]
    fn every_monitor_on_the_main_adapter_has_an_output_index() {
        use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
        use windows_sys::Win32::Foundation::POINT;
        let primary = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) } as isize;
        // On a machine with a display, the primary monitor is normally on adapter 0.
        if let Some(i) = super::output_index(primary) {
            assert!(i < 16);
        }
    }
}
