//! What Rec is doing right now, for the clips window (a separate process), and
//! the summary that goes with a problem report.

use crate::config::{APP_NAME, Config, app_dir};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

/// What the recorder is up to. Written next to the settings whenever it changes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// "recording", "paused" (by you, from the tray) or "waiting" (for a game).
    pub state: String,
    /// What's recording: "engine" (Rec's own) or "ffmpeg".
    pub recorder: String,
    pub encoder: String,
    pub monitor: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Status {
    /// In a few words, for Settings and the report.
    pub fn describe(&self) -> String {
        let what = match self.state.as_str() {
            "paused" => return "Paused".into(),
            "waiting" => return "Waiting for a game".into(),
            _ => "Recording",
        };
        let encoder = match self.encoder.as_str() {
            "h264_nvenc" => "NVIDIA H.264",
            "hevc_nvenc" => "NVIDIA HEVC",
            "av1_nvenc" => "NVIDIA AV1",
            "h264_amf" => "AMD H.264",
            "hevc_amf" => "AMD HEVC",
            "h264_qsv" => "Intel H.264",
            "hevc_qsv" => "Intel HEVC",
            "libx264" => "CPU x264",
            other => other,
        };
        let by = if self.recorder == "engine" { "built-in recorder" } else { "ffmpeg" };
        // (The size is unknown if the display went away as recording started.)
        let size = if self.width > 0 { format!("{} × {} at ", self.width, self.height) } else { String::new() };
        format!("{what} · {size}{} fps · {encoder} · {by}", self.fps)
    }
}

fn status_file() -> PathBuf {
    app_dir().join("status.json")
}

static LAST: Mutex<Option<Status>> = Mutex::new(None);

/// Notes what the recorder is doing (a file write only when it changed).
pub fn set(status: Status) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&status) {
        if let Ok(text) = serde_json::to_vec(&status) {
            let _ = std::fs::write(status_file(), text);
        }
        *last = Some(status);
    }
}

/// Rec is quitting: nothing is recording.
pub fn clear() {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = std::fs::remove_file(status_file());
}

/// What the running Rec last said it was doing.
pub fn get() -> Option<Status> {
    serde_json::from_slice(&std::fs::read(status_file()).ok()?).ok()
}

/// Takes your Windows user folder (and so your name) out of paths.
fn scrub(text: &str) -> String {
    let Some(home) = std::env::var_os("USERPROFILE").map(|h| h.to_string_lossy().into_owned()).filter(|h| h.len() > 3) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len());
    let (lower, home_lower) = (text.to_lowercase(), home.to_lowercase());
    // Lowercasing can change a string's length in a few languages; only use the
    // matches' places when it didn't.
    if lower.len() != text.len() {
        return text.replace(&home, "%USERPROFILE%");
    }
    let alt = home_lower.replace('\\', "/");
    let mut at = 0;
    while at < text.len() {
        let rest = &lower[at..];
        let next = [rest.find(&home_lower), rest.find(&alt)].into_iter().flatten().min();
        match next {
            Some(i) => {
                out.push_str(&text[at..at + i]);
                out.push_str("%USERPROFILE%");
                at += i + home.len();
            }
            None => {
                out.push_str(&text[at..]);
                break;
            }
        }
    }
    out
}

fn windows_version() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let get = |name: &str| crate::winutil::machine_reg_string(key, name).unwrap_or_default();
    let build: u32 = get("CurrentBuildNumber").parse().unwrap_or(0);
    let name = if build >= 22000 { "Windows 11" } else { "Windows 10" };
    format!("{name} {} (build {build})", get("DisplayVersion")).replace("  ", " ")
}

/// A summary of this PC and of what Rec has been doing, to paste into a problem
/// report: version, Windows, graphics cards, displays, settings and the end of
/// the log. Your user folder is taken out of every path.
pub fn report() -> String {
    let (cfg, error) = Config::load();
    let log = std::fs::read(app_dir().join("rec.log")).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    compose(&cfg, error.as_deref(), &log, get())
}

fn compose(cfg: &Config, error: Option<&str>, log: &str, status: Option<Status>) -> String {
    let mut out = String::new();
    let installed = if crate::update::installed() { "installed" } else { "not installed" };
    out.push_str(&format!("{APP_NAME} {} ({installed})\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("{}\n", windows_version()));
    for (i, name) in crate::game::adapters().iter().enumerate() {
        out.push_str(&format!("Graphics {i}: {name}\n"));
    }
    for o in crate::game::outputs() {
        let hdr = if crate::game::hdr(o.index) { ", HDR on" } else { "" };
        out.push_str(&format!("Display {}: {} x {}{}{hdr}\n", o.index + 1, o.width, o.height, if o.primary { ", main" } else { "" }));
    }
    out.push_str(&format!("Status: {}\n", status.map_or("Not running".into(), |s| s.describe())));
    let ffmpeg = crate::recorder::find_ffmpeg(cfg).map_or("not found".to_string(), |p| p.display().to_string());
    out.push_str(&format!("ffmpeg: {ffmpeg}\n"));
    if let Some(e) = error {
        out.push_str(&format!("Settings file error: {e}\n"));
    }
    out.push_str("\nSettings\n");
    out.push_str(&toml::to_string_pretty(cfg).unwrap_or_default());
    out.push_str("\nLog\n");
    let lines: Vec<&str> = log.lines().collect();
    for line in &lines[lines.len().saturating_sub(80)..] {
        out.push_str(line);
        out.push('\n');
    }
    scrub(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_leaves_your_user_folder_out() {
        let Some(home) = std::env::var_os("USERPROFILE").map(|h| h.to_string_lossy().into_owned()) else { return };
        let text = format!("saved {home}\\Videos\\Rec\\a.mp4\nconfig: {}/AppData/x\n", home.to_uppercase().replace('\\', "/"));
        let clean = scrub(&text);
        assert_eq!(clean, "saved %USERPROFILE%\\Videos\\Rec\\a.mp4\nconfig: %USERPROFILE%/AppData/x\n");
        // A whole report: the clips folder is under the user folder by default.
        let log: String = (0..200).map(|i| format!("[00:00:{:02}] saved {home}\\Videos\\Rec\\clip {i}.mp4\n", i % 60)).collect();
        let report = compose(&Config::default(), None, &log, None);
        assert!(!report.to_lowercase().contains(&home.to_lowercase()), "the report names the user folder");
        assert!(report.starts_with("Rec "));
        assert!(report.contains("Windows 1"), "{report}");
        assert!(report.contains("Status: Not running\n"));
        assert!(report.contains("\nSettings\n") && report.contains("clip_seconds = 30"));
        // The end of the log, not all of it.
        assert!(report.contains("clip 199.mp4") && report.contains("clip 120.mp4") && !report.contains("clip 119.mp4"));
    }

    #[test]
    fn status_reads_as_a_sentence() {
        let s = Status { state: "recording".into(), recorder: "engine".into(), encoder: "h264_nvenc".into(), monitor: 0, width: 2560, height: 1440, fps: 60 };
        assert_eq!(s.describe(), "Recording · 2560 × 1440 at 60 fps · NVIDIA H.264 · built-in recorder");
        assert_eq!(Status { width: 0, recorder: "ffmpeg".into(), encoder: "hevc_amf".into(), ..s.clone() }.describe(), "Recording · 60 fps · AMD HEVC · ffmpeg");
        assert_eq!(Status { state: "paused".into(), ..s.clone() }.describe(), "Paused");
        assert_eq!(Status { state: "waiting".into(), ..s }.describe(), "Waiting for a game");
    }
}
