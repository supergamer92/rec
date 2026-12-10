//! Small Win32 helpers: "start with Windows" and naming clips after the focused game.

use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = crate::config::APP_NAME;

/// How long since the last keyboard or mouse input, in ms (0 if Windows won't say).
pub fn ms_since_input() -> u32 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if unsafe { GetLastInputInfo(&mut li) } == 0 {
        return 0;
    }
    let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() };
    now.wrapping_sub(li.dwTime)
}

pub fn autostart_enabled() -> bool {
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(RUN_NAME).as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == ERROR_SUCCESS
    }
}

/// A text value under HKEY_CURRENT_USER.
pub fn user_reg_string(key: &str, name: &str) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        )
    } == ERROR_SUCCESS;
    ok.then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

/// Whether the taskbar/tray uses Windows' light theme (default is dark).
pub fn taskbar_light() -> bool {
    let mut v: u32 = 0;
    let mut len = 4u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut v as *mut u32 as *mut _,
            &mut len,
        )
    } == ERROR_SUCCESS;
    ok && v == 1
}

/// Removes a Run entry by name (used to drop the old "Clipr" one). True if it existed.
pub fn remove_run_entry(name: &str) -> bool {
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(name).as_ptr()) == ERROR_SUCCESS }
}

pub fn set_autostart(on: bool) -> bool {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return false };
            // --background: starting with Windows goes straight to the tray, no window.
            let val = wide(&format!("\"{}\" --background", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_NAME).as_ptr(),
                REG_SZ,
                val.as_ptr() as *const _,
                (val.len() * 2) as u32,
            ) == ERROR_SUCCESS
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(RUN_NAME).as_ptr()) == ERROR_SUCCESS
        }
    }
}

/// A folder/file-friendly name for whatever app is focused right now: the window
/// title if it's short (games usually title their window with their name),
/// otherwise the exe's description ("Discord"), otherwise the exe name.
/// Returns None for the desktop/taskbar.
/// The focused window and the full path of its process's exe.
fn foreground_process() -> Option<(windows_sys::Win32::Foundation::HWND, String)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        Some((hwnd, window_exe_path(hwnd)?))
    }
}

/// Full exe path of the process that owns `hwnd`.
pub fn window_exe_path(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(proc);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// The focused window (as an integer, so it can cross threads) and its exe name
/// without extension, e.g. "RainbowSix".
pub fn foreground_exe() -> Option<(isize, String)> {
    let (hwnd, path) = foreground_process()?;
    Some((hwnd as isize, Path::new(&path).file_stem()?.to_string_lossy().into_owned()))
}

pub fn foreground_app() -> Option<String> {
    foreground_app_exe().map(|(name, _)| name)
}

/// `foreground_app()` plus the full path of its exe (for its icon).
pub fn foreground_app_exe() -> Option<(String, String)> {
    unsafe {
        let (hwnd, path) = foreground_process()?;
        let stem = Path::new(&path).file_stem()?.to_string_lossy().into_owned();
        const SHELL: [&str; 8] = [
            "explorer", "rec", "clipr", "ShellExperienceHost", "SearchHost", "StartMenuExperienceHost", "LockApp", "ApplicationFrameHost",
        ];
        if SHELL.iter().any(|s| s.eq_ignore_ascii_case(&stem)) {
            return None;
        }

        // Product name from the exe ("Discord", "Roblox"), but not for generic
        // runtimes that host games (javaw.exe -> Minecraft): use the window title there.
        let desc = file_description(&path).filter(|d| {
            let d = d.to_lowercase();
            !["java", "platform binary", "python", "electron", "unity", "launcher"].iter().any(|g| d.contains(g))
        });
        let title = || {
            let mut tbuf = [0u16; 256];
            let tlen = GetWindowTextW(hwnd, tbuf.as_mut_ptr(), tbuf.len() as i32);
            String::from_utf16_lossy(&tbuf[..tlen.max(0) as usize])
        };
        let name = desc.map(|d| sanitize(&d)).filter(|d| !d.is_empty() && d.chars().count() <= 40);
        let name = name.or_else(|| {
            let t = sanitize(&title());
            (!t.is_empty() && t.chars().count() <= 32).then_some(t)
        });
        Some((name.unwrap_or_else(|| sanitize(&clean_stem(&stem))), path))
    }
}

/// "VALORANT-Win64-Shipping" -> "VALORANT", "game_x64" -> "game".
fn clean_stem(stem: &str) -> String {
    let mut s = stem.to_string();
    for suffix in ["-Win64-Shipping", "-WinGDK-Shipping", "-Shipping", "-Win64", "_x64", "64", "_dx12", "_DX11"] {
        if s.len() > suffix.len() && s.to_lowercase().ends_with(&suffix.to_lowercase()) {
            s.truncate(s.len() - suffix.len());
        }
    }
    s
}

fn file_description(path: &str) -> Option<String> {
    unsafe {
        let wpath = wide(path);
        let size = GetFileVersionInfoSizeW(wpath.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(wpath.as_ptr(), 0, size, data.as_mut_ptr() as *mut _) == 0 {
            return None;
        }
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        if VerQueryValueW(data.as_ptr() as *const _, wide(r"\VarFileInfo\Translation").as_ptr(), &mut ptr, &mut len) == 0 || len < 4 {
            return None;
        }
        let lang = *(ptr as *const u16);
        let cp = *(ptr as *const u16).add(1);
        let key = wide(&format!(r"\StringFileInfo\{lang:04x}{cp:04x}\FileDescription"));
        if VerQueryValueW(data.as_ptr() as *const _, key.as_ptr(), &mut ptr, &mut len) == 0 || len == 0 {
            return None;
        }
        let s = std::slice::from_raw_parts(ptr as *const u16, len as usize);
        Some(String::from_utf16_lossy(s).trim_end_matches('\0').to_string())
    }
}

fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ").trim_matches(['.', ' ']).to_string()
}

/// Free bytes on the drive holding `path`.
pub fn free_space(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}
