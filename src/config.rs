use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Settings live in %APPDATA%\Rec\config.toml. Edits apply as soon as you save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Global hotkey that saves a clip, e.g. "F8", "alt+F10", "ctrl+shift+S".
    pub hotkey: String,
    /// How many seconds of history each clip contains.
    pub clip_seconds: u32,
    /// A second hotkey that saves a longer clip ("" = off).
    pub long_hotkey: String,
    pub long_clip_seconds: u32,
    /// Starts and stops a full recording, like OBS ("" = off). Recordings come from
    /// the same buffer, so they cost nothing extra while they run.
    pub record_hotkey: String,
    /// Only keep the buffer running while a game is (fullscreen app, until it closes).
    /// Saves the graphics card and disk the work of recording the desktop all day.
    pub record_only_in_games: bool,
    /// Shrink saved clips to this height (1080, 720...) on the graphics card after
    /// saving. 0 = keep the recording's resolution.
    pub clip_height: u32,
    /// Capture framerate.
    pub fps: u32,
    /// "auto", or a specific ffmpeg encoder: h264_nvenc, hevc_nvenc, av1_nvenc,
    /// h264_amf, hevc_amf, h264_qsv, hevc_qsv, libx264.
    pub encoder: String,
    /// What does the recording: "auto" uses Rec's built-in engine where it can
    /// (NVIDIA cards, h264_nvenc) and ffmpeg otherwise; "ffmpeg" always uses ffmpeg.
    pub engine: String,
    /// Constant-quality level (lower = better quality, bigger files). ~18-28 is sane.
    pub quality: u32,
    /// Which monitor to capture (0 = primary).
    pub monitor: u32,
    /// Switch to whichever monitor a fullscreen game is on.
    pub follow_game: bool,
    pub draw_mouse: bool,

    /// Record what you hear (follows your default output device).
    pub game_audio: bool,
    /// While a game is running, record only its sound (no Discord, music, ...).
    pub game_audio_only: bool,
    pub game_volume: f32,
    /// Record your microphone.
    pub microphone: bool,
    /// "default" (follows Windows' default mic) or part of a device name, e.g. "Yeti".
    pub microphone_device: String,
    pub microphone_volume: f32,
    /// Also store game and mic as separate tracks (track 1 is always the mix).
    pub separate_audio_tracks: bool,
    /// Shift audio relative to video if they're out of sync (positive = audio later).
    pub audio_offset_ms: i64,

    /// Where finished clips go.
    pub output_dir: PathBuf,
    /// Put clips in a subfolder named after the game/app that was focused.
    pub folder_per_game: bool,
    /// Keep the clips folder under this many GB by recycling the oldest clips (0 = no limit).
    pub storage_limit_gb: u32,
    /// Show the "Clip saved" pop-up.
    pub notification: bool,
    /// Sound effects: shutter when you clip, a click for auto clips, and a few
    /// in the clips window.
    pub sound: bool,
    /// 0..1
    pub sound_volume: f32,

    /// Save a clip by itself when you get kills (the games in `games`).
    pub auto_clip: bool,
    /// Seconds of footage kept before the first kill of an auto clip.
    pub auto_clip_before: u32,
    /// Seconds kept after the last kill (more kills in this window join the clip).
    pub auto_clip_after: u32,
    /// Save a round (or a fight, in games without rounds) once you've got this many
    /// kills in it.
    pub auto_clip_min_kills: u32,

    /// Length of each chunk in the rolling buffer. Smaller = clips end closer to the
    /// moment you pressed the hotkey, but more files.
    pub segment_seconds: u32,
    /// The installed Rec looks for a newer version on GitHub a few times a day and
    /// puts it in while you're away. Off: only "Check Now" in Settings looks.
    pub auto_update: bool,
    /// Optional explicit path to ffmpeg.exe. Otherwise: next to rec.exe, then PATH.
    pub ffmpeg_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Self {
            hotkey: "F8".into(),
            clip_seconds: 30,
            long_hotkey: "F9".into(),
            long_clip_seconds: 120,
            record_hotkey: "ctrl+F9".into(),
            record_only_in_games: false,
            clip_height: 0,
            fps: 60,
            encoder: "auto".into(),
            engine: "auto".into(),
            quality: 23,
            monitor: 0,
            follow_game: true,
            storage_limit_gb: 0,
            draw_mouse: true,
            game_audio: true,
            game_audio_only: true,
            game_volume: 1.0,
            microphone: false,
            microphone_device: "default".into(),
            microphone_volume: 1.0,
            separate_audio_tracks: false,
            audio_offset_ms: 0,
            output_dir: home.join("Videos").join(APP_NAME),
            folder_per_game: true,
            notification: true,
            sound: true,
            sound_volume: 0.7,
            auto_clip: true,
            auto_clip_before: 10,
            auto_clip_after: 4,
            auto_clip_min_kills: 2,
            segment_seconds: 2,
            auto_update: true,
            ffmpeg_path: None,
        }
    }
}

/// The app's name, used for its folders, window, tray and startup entry.
pub const APP_NAME: &str = "Rec";

pub fn app_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join(APP_NAME)
}

/// %LOCALAPPDATA%\Rec: caches (thumbnails, Discord copies, window placement).
pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join(APP_NAME)
}

impl Config {
    pub fn path() -> PathBuf {
        app_dir().join("config.toml")
    }

    pub fn modified() -> Option<std::time::SystemTime> {
        std::fs::metadata(Self::path()).and_then(|m| m.modified()).ok()
    }

    /// Writes these settings to config.toml (the running session reloads on its own).
    pub fn save(&self) -> std::io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(app_dir())?;
        std::fs::write(Self::path(), text)
    }

    /// Load config, writing a default one on first run. A broken file is reported
    /// (second value) and ignored, never overwritten, so the user keeps their edits.
    pub fn load() -> (Config, Option<String>) {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => {
                    // Add settings introduced by newer versions to the user's file.
                    if let Ok(full) = toml::to_string_pretty(&c) {
                        if missing_keys(&text, &full) {
                            let _ = std::fs::write(&path, full);
                        }
                    }
                    (c.sanitized(), None)
                }
                Err(e) => {
                    let msg = e.message().to_string();
                    crate::log!("config error in {}: {e}", path.display());
                    (Config::default(), Some(msg))
                }
            },
            Err(_) => {
                let c = Config::default();
                if let Ok(text) = toml::to_string_pretty(&c) {
                    let _ = std::fs::create_dir_all(app_dir());
                    let _ = std::fs::write(&path, text);
                }
                (c, None)
            }
        }
    }

    /// How much the buffer must hold: the longest clip a hotkey can save.
    pub fn longest_clip(&self) -> u32 {
        if self.long_hotkey.is_empty() { self.clip_seconds } else { self.clip_seconds.max(self.long_clip_seconds) }
    }

    fn sanitized(mut self) -> Self {
        self.fps = self.fps.clamp(10, 240);
        self.clip_seconds = self.clip_seconds.clamp(5, 600);
        self.long_clip_seconds = self.long_clip_seconds.clamp(30, 600);
        if !matches!(self.clip_height, 0 | 720 | 1080 | 1440) {
            self.clip_height = 0;
        }
        self.segment_seconds = self.segment_seconds.clamp(1, 10);
        self.quality = self.quality.clamp(1, 51);
        self.game_volume = self.game_volume.clamp(0.0, 4.0);
        self.microphone_volume = self.microphone_volume.clamp(0.0, 4.0);
        self.auto_clip_before = self.auto_clip_before.clamp(2, 60);
        self.auto_clip_after = self.auto_clip_after.clamp(1, 15);
        self.auto_clip_min_kills = self.auto_clip_min_kills.clamp(1, 5);
        self.sound_volume = self.sound_volume.clamp(0.0, 1.0);
        self
    }
}

fn missing_keys(user: &str, full: &str) -> bool {
    let keys = |s: &str| -> Vec<String> {
        s.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k.trim().to_string())).collect()
    };
    let have = keys(user);
    keys(full).iter().any(|k| !have.contains(k))
}
