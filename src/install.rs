//! Installing and uninstalling, per user (no admin prompt):
//! Rec goes to %LOCALAPPDATA%\Programs\Rec with its ffmpeg, gets a Start menu
//! shortcut, starts with Windows, and shows up in Settings > Apps with an
//! uninstaller. `Rec Setup.exe` is rec.exe with ffmpeg packed onto its end (see
//! `pack` and tools/package.ps1): run, it sees its payload and installs itself.
//! Running a newer one again updates in place.
//!
//! Uninstalling keeps your clips and settings.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RegDeleteTreeW, RegSetKeyValueW};
use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE, SetEvent};

/// Signalled to ask a running Rec to quit (so its files can be replaced).
pub const QUIT_EVENT: &str = "Local\\rec-quit\0";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Rec";

/// Set REC_QUIET_SETUP=1 to install/uninstall without asking or starting Rec (tests).
fn quiet() -> bool {
    std::env::var_os("REC_QUIET_SETUP").is_some()
}

/// Run by Rec's auto-update (`Rec Setup.exe --update [--open]`): no message boxes,
/// and Rec comes back in the tray (with the clips window too if `--open`).
fn updating() -> bool {
    std::env::args().any(|a| a == "--update")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Programs").join(crate::config::APP_NAME)
}

fn shortcut() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs").join(format!("{}.lnk", crate::config::APP_NAME)))
}

/// Marks the end of a packed setup: [rec.exe][compressed files...][index json][len u64][MAGIC].
/// Unchanged since 0.2.0, whose updater checks it (and reads the index) before it
/// runs a downloaded setup; what changed is said by `Index::format`.
const MAGIC: &[u8; 8] = b"RECPACK1";

/// `Index::format` for LZMA2 (xz's compression) after the x86 branch filter: makes
/// ffmpeg ~35% smaller than 0.2.0's deflate (format 0), so downloads and updates are too.
const LZMA2_BCJ: u32 = 2;

/// xz -9's dictionary: 64 MB, which is also what unpacking needs.
const DICT: u32 = 64 << 20;

/// Compresses `r` into `w`; returns the compressed size.
fn compress_to(mut r: impl std::io::Read, w: &mut impl std::io::Write) -> Result<u64> {
    let mut opts = lzma_rust2::Lzma2Options::with_preset(9);
    opts.lzma_options.dict_size = DICT;
    let counted = CountingWriter { inner: w, n: 0 };
    let mut enc = lzma_rust2::filter::bcj::BcjWriter::new_x86(lzma_rust2::Lzma2Writer::new(counted, opts), 0);
    std::io::copy(&mut r, &mut enc)?;
    let lz = enc.finish().map_err(|e| anyhow::anyhow!("compressing failed: {e}"))?;
    Ok(lz.finish().map_err(|e| anyhow::anyhow!("compressing failed: {e}"))?.n)
}

/// Unpacks `len` compressed bytes of `r` into `w`; returns the unpacked size.
fn decompress_to(r: impl std::io::Read, len: u64, w: &mut impl std::io::Write) -> Result<u64> {
    let lz = lzma_rust2::Lzma2Reader::new(std::io::Read::take(r, len), DICT, None);
    let mut dec = lzma_rust2::filter::bcj::BcjReader::new_x86(lz, 0);
    Ok(std::io::copy(&mut dec, w).context("the setup is damaged. Download it again")?)
}

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
struct Index {
    /// Length of the plain rec.exe at the start.
    exe: u64,
    /// (name, offset, compressed length). Kept to three so 0.2.0 can read it.
    files: Vec<(String, u64, u64)>,
    /// How `files` are compressed (0.2.0 didn't say: deflate).
    #[serde(default)]
    format: u32,
    /// Each file's unpacked length, to check it came out whole.
    #[serde(default)]
    sizes: Vec<u64>,
}

/// `rec.exe --pack <out> <files...>`: writes a setup, this exe with `files`
/// compressed onto its end.
pub fn pack(out: &Path, files: &[PathBuf]) -> Result<()> {
    use std::io::Write;
    let me = std::env::current_exe()?;
    let exe = match index(&me) {
        Some(i) => i.exe, // packing from a setup: just its exe part
        None => std::fs::metadata(&me)?.len(),
    };
    let mut w = std::io::BufWriter::new(std::fs::File::create(out)?);
    std::io::copy(&mut std::io::Read::take(std::fs::File::open(&me)?, exe), &mut w)?;
    let mut idx = Index { exe, files: Vec::new(), format: LZMA2_BCJ, sizes: Vec::new() };
    let mut at = exe;
    for f in files {
        let name = f.file_name().context("file name")?.to_string_lossy().into_owned();
        let size = std::fs::metadata(f)?.len();
        let len = compress_to(std::io::BufReader::new(std::fs::File::open(f)?), &mut w)?;
        idx.files.push((name, at, len));
        idx.sizes.push(size);
        at += len;
    }
    let json = serde_json::to_vec(&idx)?;
    w.write_all(&json)?;
    w.write_all(&(json.len() as u64).to_le_bytes())?;
    w.write_all(MAGIC)?;
    w.flush()?;
    Ok(())
}

struct CountingWriter<W> {
    inner: W,
    n: u64,
}

impl<W: std::io::Write> std::io::Write for CountingWriter<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let k = self.inner.write(b)?;
        self.n += k as u64;
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The payload index if `exe` is a packed setup (reads 16 bytes for a plain exe).
fn index(exe: &Path) -> Option<Index> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(exe).ok()?;
    let size = f.seek(SeekFrom::End(0)).ok()?;
    let mut tail = [0u8; 16];
    f.seek(SeekFrom::End(-16)).ok()?;
    f.read_exact(&mut tail).ok()?;
    if &tail[8..] != MAGIC {
        return None;
    }
    let len = u64::from_le_bytes(tail[..8].try_into().ok()?);
    f.seek(SeekFrom::Start(size.checked_sub(16 + len)?)).ok()?;
    let mut json = vec![0u8; len as usize];
    f.read_exact(&mut json).ok()?;
    serde_json::from_slice(&json).ok()
}

/// Is this running copy a setup (has a payload)?
pub fn is_setup() -> bool {
    std::env::current_exe().ok().is_some_and(|e| is_setup_file(&e))
}

/// Is `file` a Rec setup (an exe with Rec's payload on its end)?
pub fn is_setup_file(file: &Path) -> bool {
    index(file).is_some()
}

/// Copies this exe (and ffmpeg, from the payload or from beside it) into place,
/// registers everything, then starts the installed Rec. Run by a setup, or by
/// `rec.exe --install`. Failures are shown, since a setup has no console.
pub fn install() -> Result<()> {
    let r = install_files();
    if let Err(e) = &r {
        crate::log!("install failed: {e:#}");
        if updating() {
            // Don't leave the user without Rec: start whatever is installed.
            let exe = dir().join("rec.exe");
            if exe.exists() {
                let _ = std::process::Command::new(&exe).arg("--background").current_dir(dir()).spawn();
            }
        } else if !quiet() {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
            let text = wide(&format!("Rec couldn't be installed.

{e:#}"));
            let caption = wide(crate::config::APP_NAME);
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR) };
        }
    }
    r
}

fn install_files() -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let src = std::env::current_exe()?;
    let src_dir = src.parent().context("no folder")?.to_path_buf();
    let dest = dir();
    std::fs::create_dir_all(&dest)?;
    let exe = dest.join("rec.exe");
    if !same_file(&src, &exe) {
        stop_running(&exe);
        match index(&src) {
            Some(idx) => {
                if idx.format != LZMA2_BCJ || idx.sizes.len() != idx.files.len() {
                    bail!("this setup is from another version of Rec; download it again");
                }
                put(&exe, |w| {
                    std::io::copy(&mut std::fs::File::open(&src)?.take(idx.exe), w)?;
                    Ok(())
                })?;
                for ((name, at, len), size) in idx.files.iter().zip(&idx.sizes) {
                    put(&dest.join(name), |w| {
                        let mut f = std::fs::File::open(&src)?;
                        f.seek(SeekFrom::Start(*at))?;
                        if decompress_to(std::io::BufReader::new(f), *len, w)? != *size {
                            bail!("the setup is damaged. Download it again");
                        }
                        Ok(())
                    })?;
                }
            }
            None => {
                put(&exe, |w| {
                    std::io::copy(&mut std::fs::File::open(&src)?, w)?;
                    Ok(())
                })?;
                // ffmpeg does the recording; it's GPL software, so its licence travels with it.
                for name in ["ffmpeg.exe", "ffmpeg-LICENSE.txt"] {
                    let f = src_dir.join(name);
                    if f.exists() {
                        put(&dest.join(name), |w| {
                            std::io::copy(&mut std::fs::File::open(&f)?, w)?;
                            Ok(())
                        })?;
                    }
                }
            }
        }
    }
    let icon = dest.join("rec.ico");
    let _ = std::fs::write(&icon, app_icon());
    if let Some(lnk) = shortcut() {
        if let Err(e) = make_shortcut(&lnk, &exe, &icon) {
            crate::log!("install: no Start menu shortcut: {e:#}");
        }
    }
    register(&dest, &exe, &icon);
    set_run(&exe);
    crate::log!("installed to {}", dest.display());
    if quiet() {
        return Ok(());
    }
    let mut start = std::process::Command::new(&exe);
    if updating() && !std::env::args().any(|a| a == "--open") {
        start.arg("--background"); // back in the tray, as it was
    }
    start.current_dir(&dest).spawn().context("starting Rec")?;
    Ok(())
}

/// `rec.exe --uninstall` (from Settings > Apps).
pub fn uninstall() -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW};
    let text = wide("Uninstall Rec?\n\nYour clips and settings stay where they are.");
    let caption = wide(crate::config::APP_NAME);
    if !quiet() && unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_YESNO | MB_ICONQUESTION) } != IDYES {
        return Ok(());
    }
    let dest = dir();
    let exe = dest.join("rec.exe");
    stop_running(&exe);
    crate::winutil::set_autostart(false);
    if let Some(lnk) = shortcut() {
        let _ = std::fs::remove_file(lnk);
    }
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(UNINSTALL_KEY).as_ptr()) };
    let _ = std::fs::remove_dir_all(crate::config::cache_dir());
    // This exe is running from that folder: remove it once we've exited.
    // (raw: cmd doesn't understand Rust's \" quoting)
    use std::os::windows::process::CommandExt;
    std::process::Command::new("cmd")
        .raw_arg(format!("/c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dest.display()))
        .current_dir(std::env::temp_dir())
        .creation_flags(0x0800_0000) // no console window
        .spawn()?;
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Writes `to` via a temp name, so a half-written exe never sits in place.
fn put(to: &Path, write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> Result<()>) -> Result<()> {
    use std::io::Write;
    let tmp = to.with_extension("new");
    {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        write(&mut w).with_context(|| format!("writing {}", to.display()))?;
        w.flush()?;
    }
    // An old copy may still be held for a moment after its process exits.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::rename(&tmp, to) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() > deadline => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e).with_context(|| format!("replacing {}", to.display()));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// Asks a running Rec to quit, then ends any copy of `exe` still running (the clips
/// window, or an old Rec that doesn't know the quit signal).
fn stop_running(exe: &Path) {
    unsafe {
        let ev = OpenEventW(EVENT_MODIFY_STATE, 0, wide(QUIT_EVENT).as_ptr());
        if !ev.is_null() {
            SetEvent(ev);
            CloseHandle(ev);
        }
    }
    // The tray Rec finishes a save in progress and goes; give it a few seconds,
    // then stop whatever's left (clips windows don't hold anything worth keeping).
    let start = Instant::now();
    while !running(exe).is_empty() && start.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(200));
        if start.elapsed() > Duration::from_secs(5) {
            for pid in running(exe) {
                terminate(pid);
            }
        }
    }
}

/// Processes (other than this one) running `exe`.
fn running(exe: &Path) -> Vec<u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    let Ok(target) = exe.canonicalize() else { return Vec::new() };
    let me = std::process::id();
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let name = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0)]);
            if e.th32ProcessID != me && name.eq_ignore_ascii_case("rec.exe") {
                if let Some(p) = image_path(e.th32ProcessID) {
                    if p.canonicalize().is_ok_and(|p| p == target) {
                        out.push(e.th32ProcessID);
                    }
                }
            }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

fn image_path(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

fn terminate(pid: u32) {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 0);
            CloseHandle(h);
        }
    }
}

fn reg_str(name: &str, value: &str) {
    let v = wide(value);
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, wide(UNINSTALL_KEY).as_ptr(), wide(name).as_ptr(), REG_SZ, v.as_ptr() as *const _, (v.len() * 2) as u32);
    }
}

fn reg_dword(name: &str, value: u32) {
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, wide(UNINSTALL_KEY).as_ptr(), wide(name).as_ptr(), REG_DWORD, &value as *const u32 as *const _, 4);
    }
}

/// The entry in Settings > Apps.
fn register(dest: &Path, exe: &Path, icon: &Path) {
    let size_kb: u64 = std::fs::read_dir(dest).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len() / 1024).sum();
    reg_str("DisplayName", crate::config::APP_NAME);
    reg_str("DisplayVersion", env!("CARGO_PKG_VERSION"));
    reg_str("DisplayIcon", &icon.display().to_string());
    reg_str("InstallLocation", &dest.display().to_string());
    reg_str("UninstallString", &format!("\"{}\" --uninstall", exe.display()));
    reg_dword("EstimatedSize", size_kb.min(u32::MAX as u64) as u32);
    reg_dword("NoModify", 1);
    reg_dword("NoRepair", 1);
}

/// Start with Windows, from the installed copy.
fn set_run(exe: &Path) {
    let v = wide(&format!("\"{}\" --background", exe.display()));
    unsafe {
        let ok = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Run").as_ptr(),
            wide(crate::config::APP_NAME).as_ptr(),
            REG_SZ,
            v.as_ptr() as *const _,
            (v.len() * 2) as u32,
        );
        if ok != ERROR_SUCCESS {
            crate::log!("install: couldn't set start with Windows");
        }
    }
}

fn make_shortcut(lnk: &Path, exe: &Path, icon: &Path) -> Result<()> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};
    if let Some(parent) = lnk.parent() {
        std::fs::create_dir_all(parent)?;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(exe.parent().context("no folder")?.as_os_str()))?;
        link.SetIconLocation(&HSTRING::from(icon.as_os_str()), 0)?;
        link.SetDescription(&HSTRING::from("Clips your games"))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(lnk.as_os_str()), true)?;
    }
    Ok(())
}

/// Rec's icon as an .ico: the mark on a near-black tile with rounded corners, at
/// the sizes Windows asks for (PNG-compressed entries, fine since Vista).
///
/// The same icon is built into rec.exe (build.rs) from `assets/logo/rec.ico`,
/// which a test keeps identical to this.
pub fn app_icon() -> Vec<u8> {
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 256];
    let images: Vec<Vec<u8>> = sizes.iter().map(|&n| png(n, &tile(n))).collect();
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (n, img) in sizes.iter().zip(&images) {
        let b = if *n >= 256 { 0 } else { *n as u8 };
        ico.extend_from_slice(&[b, b, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(img.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        ico.extend_from_slice(&img);
    }
    ico
}

/// The mark at about 62% of the tile, centred, on the plate colour.
fn tile(n: u32) -> Vec<u8> {
    let m = ((n as f32 * 0.62) as u32).max(12) & !1;
    let mark = crate::logo::rgba(m, false);
    let off = (n - m) / 2;
    // Rounded corners (a little under a quarter of the side), soft at the edge.
    let (half, radius) = (n as f32 / 2.0, n as f32 * 0.225);
    let cover = |x: u32, y: u32| {
        let (dx, dy) = ((x as f32 + 0.5 - half).abs() - (half - radius), (y as f32 + 0.5 - half).abs() - (half - radius));
        let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() - radius;
        (0.5 - outside).clamp(0.0, 1.0)
    };
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            // A faint light from the top left, like the app's panels.
            let t = (x + y) as f32 / (2 * n) as f32;
            let base = [(24.0 - 12.0 * t) as u8, (17.0 - 6.0 * t) as u8, (19.0 - 7.0 * t) as u8];
            let (mx, my) = (x as i64 - off as i64, y as i64 - off as i64);
            let px = if mx >= 0 && my >= 0 && (mx as u32) < m && (my as u32) < m {
                let i = ((my as u32 * m + mx as u32) * 4) as usize;
                let a = mark[i + 3] as f32 / 255.0;
                [0, 1, 2].map(|c| (base[c] as f32 * (1.0 - a) + mark[i + c] as f32 * a) as u8)
            } else {
                base
            };
            out.extend_from_slice(&[px[0], px[1], px[2], (cover(x, y) * 255.0 + 0.5) as u8]);
        }
    }
    out
}

fn png(n: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, n, n);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut w) = enc.write_header() {
            let _ = w.write_image_data(rgba);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_has_every_size_and_valid_entries() {
        let ico = super::app_icon();
        assert_eq!(&ico[..4], &[0, 0, 1, 0]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, 8);
        for i in 0..count {
            let e = &ico[6 + 16 * i..][..16];
            let (len, at) = (u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize, u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize);
            assert_eq!(&ico[at..at + 8], b"\x89PNG\r\n\x1a\n");
            assert!(at + len <= ico.len());
        }
        // The copy built into rec.exe is this one. After changing the icon:
        // `REC_WRITE_ICON=1 cargo test icon_has_every_size`, then build again.
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/logo/rec.ico");
        if std::env::var_os("REC_WRITE_ICON").is_some() {
            std::fs::write(&file, &ico).unwrap();
        }
        assert!(std::fs::read(&file).is_ok_and(|f| f == ico), "assets/logo/rec.ico is out of date (see above)");
    }

    #[test]
    fn a_packed_setup_knows_its_files() {
        let dir = std::env::temp_dir().join(format!("rec-pack-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.txt");
        std::fs::write(&file, "hello ".repeat(1000)).unwrap();
        let out = dir.join("setup.exe");
        super::pack(&out, &[file]).unwrap();
        let idx = super::index(&out).expect("payload");
        assert_eq!(idx.exe, std::fs::metadata(std::env::current_exe().unwrap()).unwrap().len());
        assert_eq!(idx.files.len(), 1);
        assert_eq!(idx.files[0].0, "hello.txt");
        assert!(idx.files[0].2 < 200, "compressed");
        // inflate it back
        use std::io::{Seek, SeekFrom};
        let mut f = std::fs::File::open(&out).unwrap();
        f.seek(SeekFrom::Start(idx.files[0].1)).unwrap();
        let mut back = Vec::new();
        assert_eq!(super::decompress_to(&mut f, idx.files[0].2, &mut back).unwrap(), 6000);
        assert_eq!(idx.sizes, [6000]);
        assert_eq!(idx.format, super::LZMA2_BCJ);
        assert_eq!(back, "hello ".repeat(1000).as_bytes());
        assert!(super::index(&std::env::current_exe().unwrap()).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 0.2.0's updater checks a download with its own `index`, which wants this
    /// exact shape; a setup it can't read would stop updates for good.
    #[test]
    fn setups_stay_readable_by_0_2_0() {
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldIndex {
            exe: u64,
            files: Vec<(String, u64, u64)>,
        }
        let idx = super::Index { exe: 1, files: vec![("ffmpeg.exe".into(), 1, 2)], format: super::LZMA2_BCJ, sizes: vec![3] };
        let json = serde_json::to_vec(&idx).unwrap();
        assert!(serde_json::from_slice::<OldIndex>(&json).is_ok());
        assert_eq!(super::MAGIC, b"RECPACK1");
    }

    /// A real exe comes back byte for byte. Set REC_PACK_FILE to try another
    /// (like ffmpeg.exe).
    #[test]
    fn packs_an_exe_back_exactly() {
        let file = std::env::var_os("REC_PACK_FILE").map(std::path::PathBuf::from).unwrap_or_else(|| std::env::current_exe().unwrap());
        let data = std::fs::read(&file).unwrap();
        let mut packed = Vec::new();
        let t = std::time::Instant::now();
        let len = super::compress_to(&data[..], &mut packed).unwrap();
        let packing = t.elapsed();
        assert_eq!(len, packed.len() as u64);
        let mut back = Vec::new();
        let t = std::time::Instant::now();
        assert_eq!(super::decompress_to(&packed[..], len, &mut back).unwrap(), data.len() as u64);
        assert!(back == data, "round trip");
        eprintln!("{}: {} -> {} bytes (packed in {packing:?}, unpacked in {:?})", file.display(), data.len(), len, t.elapsed());
    }

    /// REC_SETUP_FILE=dist\Rec Setup.exe REC_SETUP_DIR=dist\stage: checks a built
    /// setup unpacks to exactly the files it was made from.
    #[test]
    fn a_built_setup_unpacks_exactly() {
        let (Some(setup), Some(stage)) = (std::env::var_os("REC_SETUP_FILE"), std::env::var_os("REC_SETUP_DIR")) else { return };
        let idx = super::index(std::path::Path::new(&setup)).expect("a setup");
        use std::io::{Seek, SeekFrom};
        for ((name, at, len), size) in idx.files.iter().zip(&idx.sizes) {
            let mut f = std::fs::File::open(&setup).unwrap();
            f.seek(SeekFrom::Start(*at)).unwrap();
            let mut back = Vec::new();
            assert_eq!(super::decompress_to(std::io::BufReader::new(f), *len, &mut back).unwrap(), *size);
            assert!(back == std::fs::read(std::path::Path::new(&stage).join(name)).unwrap(), "{name}");
            eprintln!("{name}: {len} -> {size} bytes, identical");
        }
    }

    #[test]
    fn installs_per_user_without_admin() {
        let d = super::dir();
        assert!(d.ends_with(r"Programs\Rec"));
        let local = std::env::var("LOCALAPPDATA").unwrap();
        assert!(d.starts_with(local));
    }
}
