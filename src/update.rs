//! Auto-update from GitHub Releases (`REPO`, public; it holds only installers).
//!
//! The installed Rec checks a minute after it starts and then every 6 hours: one
//! small HTTPS request (`auto_update = false` in the settings turns that off, and
//! then nothing is applied unless you ask). When there's a newer version it downloads that release's
//! `Rec-Setup.exe` in the background and checks it (size, SHA-256 from GitHub, and
//! that it really is a Rec setup). The update is then applied:
//! - when Rec next starts with Windows (before it starts recording), or
//! - by itself once you've been away for a while (no game, no recording, no input
//!   for `IDLE_MINUTES`), so it never interrupts a game or eats a clip you want, or
//! - right away from "Restart to Update" in the tray or the clips window.
//!
//! Applying runs the setup with `--update`: it asks Rec to quit (a recording in
//! progress is saved), replaces the files and starts Rec again in the tray.
//!
//! A copy that isn't installed (run from a build folder) never updates itself.
//! Downloads use Windows' own curl.exe, so there's no HTTP library in Rec.

use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// owner/name of the public repo whose releases are the updates.
pub const REPO: &str = "supergamer92/rec-releases";
/// Where problems are reported: the report form in the repo that has the source.
pub const ISSUES: &str = "https://github.com/supergamer92/rec/issues/new?template=bug_report.yml";
/// The release asset to download (spaces in uploaded names become dots on GitHub,
/// so the release script uploads it under this name).
const ASSET: &str = "Rec-Setup.exe";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const IDLE_MINUTES: u32 = 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// "1.2.3" (or "v1.2.3") as numbers, for comparing.
fn parse(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-', '+']).map(|p| p.parse::<u32>());
    Some((it.next()?.ok()?, it.next().unwrap_or(Ok(0)).ok()?, it.next().unwrap_or(Ok(0)).ok()?))
}

pub fn newer(candidate: &str, than: &str) -> bool {
    matches!((parse(candidate), parse(than)), (Some(a), Some(b)) if a > b)
}

fn dir() -> PathBuf {
    crate::config::cache_dir().join("update")
}

/// An update that's downloaded, checked and waiting to be applied.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Ready {
    pub version: String,
    pub setup: PathBuf,
}

fn ready_file() -> PathBuf {
    dir().join("ready.json")
}

/// The downloaded update, if there is one newer than this Rec (the clips window
/// reads this too).
pub fn ready() -> Option<Ready> {
    let r: Ready = serde_json::from_slice(&std::fs::read(ready_file()).ok()?).ok()?;
    (newer(&r.version, current()) && r.setup.exists()).then_some(r)
}

/// Is this the installed copy (the only one that updates itself)?
pub fn installed() -> bool {
    let (Ok(me), Ok(inst)) = (std::env::current_exe(), std::fs::canonicalize(crate::install::dir().join("rec.exe"))) else {
        return false;
    };
    std::fs::canonicalize(me).is_ok_and(|me| me == inst)
}

/// curl.exe from Windows itself (there since Windows 10 1803), never one on PATH.
fn curl() -> PathBuf {
    let sys = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    sys.join("System32").join("curl.exe")
}

fn fetch(url: &str, accept: &str, out: Option<&Path>) -> Result<Vec<u8>> {
    let mut cmd = std::process::Command::new(curl());
    // A generic client name: nothing about the user goes out.
    cmd.args(["-fsSL", "--proto", "=https", "--max-time", "600", "-A", "Rec-updater", "-H"])
        .arg(format!("Accept: {accept}"))
        .arg(url)
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(o) = out {
        cmd.arg("-o").arg(o);
    }
    let r = cmd.output().context("running curl")?;
    if !r.status.success() {
        bail!("{}", String::from_utf8_lossy(&r.stderr).trim());
    }
    Ok(r.stdout)
}

#[derive(Debug, PartialEq)]
struct Release {
    version: String,
    url: String,
    size: u64,
    sha256: Option<String>,
}

/// The parts of GitHub's "latest release" answer that matter.
fn parse_release(json: &[u8]) -> Result<Release> {
    let v: serde_json::Value = serde_json::from_slice(json).context("bad release info")?;
    let version = v["tag_name"].as_str().context("no tag")?.trim_start_matches('v').to_string();
    let asset = v["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(ASSET))))
        .with_context(|| format!("release {version} has no {ASSET}"))?;
    Ok(Release {
        version,
        url: asset["browser_download_url"].as_str().context("no download link")?.to_string(),
        size: asset["size"].as_u64().unwrap_or(0),
        sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_lowercase),
    })
}

fn sha256(path: &Path) -> Result<String> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let data = std::fs::read(path)?;
    let mut out = [0u8; 32];
    let st = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), 32) };
    if st != 0 {
        bail!("hashing failed ({st:#x})");
    }
    Ok(out.iter().map(|b| format!("{b:02x}")).collect())
}

/// Checks for a newer release and downloads it. Ok(Some) once one is ready.
pub fn check() -> Result<Option<Ready>> {
    if let Some(r) = ready() {
        return Ok(Some(r));
    }
    let api = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let rel = parse_release(&fetch(&api, "application/vnd.github+json", None)?)?;
    if !newer(&rel.version, current()) {
        return Ok(None);
    }
    crate::log!("update: {} is out, downloading", rel.version);
    std::fs::create_dir_all(dir())?;
    let setup = dir().join(format!("Rec Setup {}.exe", rel.version));
    let part = setup.with_extension("part");
    let _ = std::fs::remove_file(&part);
    fetch(&rel.url, "application/octet-stream", Some(&part))?;
    let size = std::fs::metadata(&part)?.len();
    let verified = (|| {
        if rel.size > 0 && size != rel.size {
            bail!("download is {size} bytes, expected {}", rel.size);
        }
        if let Some(want) = &rel.sha256 {
            let got = sha256(&part)?;
            if &got != want {
                bail!("download is damaged (SHA-256 {got}, expected {want})");
            }
        }
        if !crate::install::is_setup_file(&part) {
            bail!("download isn't a Rec setup");
        }
        Ok(())
    })();
    if let Err(e) = verified {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &setup)?;
    let r = Ready { version: rel.version, setup };
    std::fs::write(ready_file(), serde_json::to_vec(&r)?)?;
    crate::log!("update: {} downloaded and checked", r.version);
    Ok(Some(r))
}

/// How many times we've tried to apply `version` (so a broken update doesn't
/// restart Rec over and over).
fn attempts(version: &str) -> u32 {
    std::fs::read_to_string(dir().join(format!("tries-{version}"))).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// Starts the setup for `r`. It asks this Rec to quit, so the caller just carries on
/// (the quit message arrives in a moment). `open`: show the clips window after.
pub fn apply(r: &Ready, open: bool) -> Result<()> {
    let n = attempts(&r.version);
    if n >= 3 {
        bail!("update {} failed {n} times; get it from github.com/{REPO}/releases", r.version);
    }
    let _ = std::fs::write(dir().join(format!("tries-{}", r.version)), (n + 1).to_string());
    crate::log!("update: installing {}", r.version);
    let mut cmd = std::process::Command::new(&r.setup);
    cmd.arg("--update");
    if open {
        cmd.arg("--open");
    }
    cmd.creation_flags(CREATE_NO_WINDOW).spawn().context("starting the update")?;
    Ok(())
}

/// After an update: clear out old downloads.
pub fn tidy() {
    if ready().is_none() {
        let _ = std::fs::remove_dir_all(dir());
    }
}

/// Has the user been away from the keyboard and mouse for `minutes`?
fn idle_for(minutes: u32) -> bool {
    crate::winutil::ms_since_input() >= minutes * 60_000
}

/// Is now a good time to restart Rec for an update by itself?
pub fn quiet_moment(recording: bool) -> bool {
    !recording && crate::game::fullscreen_foreground().is_none() && idle_for(IDLE_MINUTES)
}

/// The background checker (installed copies only): posts `msg` to the main thread
/// when an update is ready.
pub fn spawn_checker(main_thread: u32, msg: u32) {
    if !installed() {
        crate::log!("update: not the installed copy, not checking");
        return;
    }
    tidy();
    std::thread::Builder::new()
        .name("update".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            loop {
                // Read each time: the switch in Settings can change while Rec runs.
                if crate::config::Config::load().0.auto_update {
                    match check() {
                        Ok(Some(_)) => unsafe {
                            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(main_thread, msg, 0, 0);
                        },
                        Ok(None) => {}
                        Err(e) => crate::log!("update check failed: {e:#}"),
                    }
                }
                std::thread::sleep(CHECK_EVERY);
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_compare_by_number() {
        assert!(super::newer("0.10.0", "0.9.9"));
        assert!(super::newer("v1.0", "0.9.0"));
        assert!(!super::newer("0.2.0", "0.2.0"));
        assert!(!super::newer("0.1.9", "0.2.0"));
        assert!(!super::newer("garbage", "0.2.0"));
    }

    #[test]
    fn reads_the_latest_release_from_github() {
        let json = br#"{"tag_name":"v0.3.0","assets":[
            {"name":"notes.txt","browser_download_url":"https://x/notes.txt","size":3},
            {"name":"Rec-Setup.exe","browser_download_url":"https://github.com/o/r/releases/download/v0.3.0/Rec-Setup.exe","size":90000000,
             "digest":"sha256:ABCDEF"}]}"#;
        let r = super::parse_release(json).unwrap();
        assert_eq!(r.version, "0.3.0");
        assert!(r.url.ends_with("/v0.3.0/Rec-Setup.exe"));
        assert_eq!((r.size, r.sha256.as_deref()), (90000000, Some("abcdef")));
        assert!(super::parse_release(br#"{"tag_name":"v1","assets":[]}"#).is_err());
    }

    #[test]
    fn hashes_like_everyone_else() {
        let p = std::env::temp_dir().join(format!("rec-sha-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(super::sha256(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = std::fs::remove_file(&p);
    }
}
