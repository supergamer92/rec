// Release builds are a tray app with no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autoclip;
mod cs2;
mod game;
mod games;
mod install;
mod traymenu;
mod killfeed;
mod procaudio;
mod icons;
mod logo;
mod markers;
mod migrate;
mod sounds;
mod update;
mod buffer;
mod clips;
mod config;
mod diag;
mod engine;
mod job;
mod library;
mod log;
mod monitor;
mod overlay;
mod recorder;
mod winutil;

use anyhow::{Context, Result};
use config::Config;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use overlay::{Overlay, Tone};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentThreadId, INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, MB_ICONERROR, MSG, MessageBoxW, PostThreadMessageW,
    SetTimer, TranslateMessage, WM_APP, WM_TIMER,
};

fn main() {
    if let Err(e) = run() {
        log!("fatal: {e:#}");
        let text: Vec<u16> = format!("{e:#}\0").encode_utf16().collect();
        let caption: Vec<u16> = format!("{}\0", config::APP_NAME).encode_utf16().collect();
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_ICONERROR) };
        std::process::exit(1);
    }
}

enum Exit {
    Quit,
    Reload,
}

const SAVE_EVENT: &str = "Local\\clipr-save-clip\0";
/// Starts or stops a recording (`rec.exe --record`, the clips window's Record button).
pub const RECORD_EVENT: &str = "Local\\rec-toggle-record\0";
const WM_REMOTE_SAVE: u32 = WM_APP + 2;
const WM_REMOTE_QUIT: u32 = WM_APP + 8;
const WM_REMOTE_RECORD: u32 = WM_APP + 9;
/// A background thread (recording, kill detector...) crashed: rebuild everything.
const WM_THREAD_PANIC: u32 = WM_APP + 10;
/// An update finished downloading (update.rs).
const WM_UPDATE_READY: u32 = WM_APP + 11;
/// "Restart to Update" in the clips window.
pub const UPDATE_EVENT: &str = "Local\\rec-update-now\0";
const WM_REMOTE_UPDATE: u32 = WM_APP + 12;
/// Pauses Rec or turns it back on (`rec.exe --pause`; the tray menu's switch).
const PAUSE_EVENT: &str = "Local\\rec-toggle-pause\0";
const WM_REMOTE_PAUSE: u32 = WM_APP + 14;

fn run() -> Result<()> {
    #[cfg(debug_assertions)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some("--render-toasts") {
            let dir = PathBuf::from(args.get(2).cloned().unwrap_or_else(|| ".".into()));
            let scale = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1.0);
            overlay::render_to_files(&dir, args.get(3).map(PathBuf::from), scale);
            return Ok(());
        }
        if args.get(1).map(String::as_str) == Some("--render-tray") {
            let dir = PathBuf::from(args.get(2).cloned().unwrap_or_else(|| ".".into()));
            traymenu::render_to_files(&dir, args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1.0));
            return Ok(());
        }
        if args.get(1).map(String::as_str) == Some("--migrate-test") {
            // Point APPDATA/LOCALAPPDATA/USERPROFILE at fake folders first.
            for m in migrate::from_clipr(false) {
                println!("{m}");
            }
            return Ok(());
        }
        if args.get(1).map(String::as_str) == Some("--detect-file") {
            // Replays a Siege recording through the kill detector (same crop, scale,
            // marker test and debounce as live). Optional 3rd arg: dir for hit frames.
            let ffmpeg = recorder::find_ffmpeg(&config::Config::default())?;
            use std::path::Path;
            let video = Path::new(args.get(2).context("video")?);
            let markers = autoclip::simulate_file(&ffmpeg, video, args.get(3).map(Path::new))?;
            let kills = killfeed::simulate_file(&ffmpeg, video, markers, std::env::var_os("REC_VERBOSE").is_some())?;
            // Then as rounds, with the default settings: what would be saved.
            let d = config::Config::default();
            let mut rounds = autoclip::Rounds::new(d.auto_clip_min_kills, d.auto_clip_before, d.auto_clip_after);
            let t0 = Instant::now();
            let at = |s: f32| t0 + Duration::from_secs_f32(s);
            let mut kills = kills;
            kills.sort_by(|a, b| a.total_cmp(b));
            let end = kills.last().copied().unwrap_or(0.0) + 300.0;
            let (mut k, mut s) = (0, 0.0f32);
            while s < end {
                while k < kills.len() && kills[k] <= s {
                    if let Some(due) = rounds.kill(at(kills[k]), at(s)) {
                        println!("  round over at {s:.0}s: {due:?}");
                    }
                    k += 1;
                }
                if let Some(due) = rounds.tick(at(s)) {
                    println!("  round over at {s:.0}s: {due:?}");
                }
                s += 0.25;
            }
            return Ok(());
        }
        if args.get(1).map(String::as_str) == Some("--detect-game") {
            // `--detect-game <exe name> <videos...>`: another game's watcher over clips.
            let ffmpeg = recorder::find_ffmpeg(&config::Config::default())?;
            let title = games::Title::from_exe(args.get(2).context("exe name")?).context("not a game Rec knows")?;
            for v in &args[3..] {
                let kills = games::simulate_file(&ffmpeg, title, std::path::Path::new(v))?;
                println!("{v}	{kills:?}");
            }
            return Ok(());
        }
        if args.get(1).map(String::as_str) == Some("--detect-test") {
            // Raw 64x64 rgb24 frames (as the detector's ffmpeg produces) -> hit per frame.
            let data = std::fs::read(args.get(2).context("file")?)?;
            let hits: String = data.chunks_exact(64 * 64 * 3).map(|f| if autoclip::is_marker(f) { '1' } else { '0' }).collect();
            println!("{hits}");
            return Ok(());
        }
    }
    {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some("--pack") {
            // tools/package.ps1: `rec.exe --pack "Rec Setup.exe" ffmpeg.exe ...`
            let out = args.get(2).context("--pack <out> <files...>")?;
            let files: Vec<std::path::PathBuf> = args[3..].iter().map(Into::into).collect();
            return install::pack(std::path::Path::new(out), &files);
        }
    }
    if std::env::args().nth(1).as_deref() == Some("--engine-test") {
        let args: Vec<String> = std::env::args().collect();
        // `--engine-test <folder> [seconds] [0|2|6 sound channels]`: records the
        // main screen with the built-in engine, nothing else running. REC_TEST_CUT
        // (seconds in) ends a chunk early; REC_TEST_PAUSE lets it pause for a still
        // screen; REC_TEST_TAP=x,y,w,h,fps[,shrink][;...] reads those areas like
        // kill detectors would and counts the pictures.
        let dir = PathBuf::from(args.get(2).context("folder")?);
        let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(10);
        let channels: u32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(2);
        std::fs::create_dir_all(&dir)?;
        let (hmon, _, _) = game::output_monitor(0).context("no monitor")?;
        let stop = Arc::new(AtomicBool::new(false));
        let mix = (channels > 0).then(|| audio::Mix {
            game: Some(audio::spawn_source(audio::Kind::Loopback, stop.clone())),
            mic: (channels == 6).then(|| audio::spawn_source(audio::Kind::Mic("default".into()), stop.clone())),
            game_volume: 1.0,
            mic_volume: 1.0,
            separate_tracks: channels == 6,
        });
        let params = engine::Params { hmon, fps: 60, cursor: true, quality: 23, segment_seconds: 2, audio_offset_ms: 0 };
        let mut e = engine::Engine::start(params, dir, 0, mix);
        let control = e.control();
        control.keep_awake.store(std::env::var_os("REC_TEST_PAUSE").is_none(), Ordering::Relaxed);
        let tapped = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tap_specs = std::env::var("REC_TEST_TAP").unwrap_or_default();
        for spec in tap_specs.split(';') {
            let tap_spec: Vec<u32> = spec.split(',').filter_map(|v| v.parse().ok()).collect();
            let [x, y, w, h, fps, ..] = tap_spec[..] else { continue };
            let (count, shrink) = (tapped.clone(), tap_spec.get(5).copied());
            std::thread::spawn(move || {
                use std::io::Read;
                let size = shrink.map_or((w * h * 4) as usize, |n| (n * n * 3) as usize);
                let mut frame = vec![0u8; size];
                // The engine takes a moment to get going.
                let area = engine::tap::Area { x: x as i32, y: y as i32, w, h };
                let opened = (0..100).find_map(|_| {
                    std::thread::sleep(Duration::from_millis(50));
                    engine::tap::open(hmon, area, fps, shrink)
                });
                let Some((mut tap, _handle)) = opened else { return eprintln!("tap: the engine never came up") };
                while tap.read_exact(&mut frame).is_ok() {
                    if count.fetch_add(1, Ordering::Relaxed) == 20 {
                        if let Some(p) = std::env::var_os("REC_TEST_TAP_DUMP") {
                            let _ = std::fs::write(p, &frame);
                        }
                    }
                }
            });
        }
        let cut_at = std::env::var("REC_TEST_CUT").ok().and_then(|v| v.parse::<f32>().ok());
        let t = Instant::now();
        let mut cut_done = false;
        while t.elapsed() < Duration::from_secs(secs) && e.finished().is_none() {
            if !cut_done && cut_at.is_some_and(|at| t.elapsed().as_secs_f32() >= at) {
                control.cut.store(true, Ordering::Relaxed);
                cut_done = true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let paused = e.paused();
        e.stop();
        stop.store(true, Ordering::Relaxed);
        let n = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        println!(
            "{}: {} pictures, {} repeated, {} screen frames unused{}{}",
            e.finished().unwrap_or_default(),
            n(&e.stats.pictures),
            n(&e.stats.repeated),
            n(&e.stats.unused),
            if paused { ", paused at the end" } else { "" },
            if tap_specs.is_empty() { String::new() } else { format!(", {} tap pictures", n(&tapped)) }
        );
        return Ok(());
    }
    if std::env::args().any(|a| a == "--install") || install::is_setup() {
        return install::install(); // Rec Setup.exe, or by hand
    }
    if std::env::args().any(|a| a == "--uninstall") {
        return install::uninstall(); // from Settings > Apps
    }
    if std::env::args().any(|a| a == "--library") {
        // The clips window: a separate, short-lived process (see library.rs).
        return library::run();
    }
    let wants_save = std::env::args().any(|a| a == "--save");
    let wants_record = std::env::args().any(|a| a == "--record");
    let wants_pause = std::env::args().any(|a| a == "--pause");
    if already_running() {
        // `rec.exe --save` / `--record` / `--pause`: ask the running instance for a
        // clip, to start/stop recording, or to pause (Stream Deck, macro keys, scripts...).
        if wants_save || wants_record || wants_pause {
            signal(if wants_save { SAVE_EVENT } else if wants_record { RECORD_EVENT } else { PAUSE_EVENT });
            return Ok(());
        }
        // Launched again from a shortcut / Start / the exe: Rec is already
        // recording in the tray, so show the clips window (or focus it).
        return library::run();
    }
    if wants_pause {
        return Ok(()); // nothing is running, so there's nothing to pause
    }
    let moved = migrate::from_clipr(true); // the app used to be called Clipr
    log::init(); // only the primary instance owns the log file
    for m in moved {
        log!("{m}");
    }
    log!("Rec {}", update::current());
    // Starting with Windows and an update is waiting: install it before anything
    // starts recording (the setup starts Rec again).
    if std::env::args().any(|a| a == "--background") && update::installed() && Config::load().0.auto_update {
        if let Some(r) = update::ready() {
            match update::apply(&r, false) {
                Ok(()) => return Ok(()),
                Err(e) => log!("update: {e:#}"),
            }
        }
    }
    listen_for_remote_save();
    listen_for(install::QUIT_EVENT, WM_REMOTE_QUIT);
    listen_for(RECORD_EVENT, WM_REMOTE_RECORD);
    listen_for(PAUSE_EVENT, WM_REMOTE_PAUSE);
    listen_for(UPDATE_EVENT, WM_REMOTE_UPDATE);
    catch_crashes();
    update::spawn_checker(unsafe { GetCurrentThreadId() }, WM_UPDATE_READY);
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let job = Arc::new(job::Job::new().context("creating job object")?);
    let overlay = overlay::create();
    let menu = traymenu::create();
    if winutil::autostart_enabled() {
        winutil::set_autostart(true); // keep the path current if the exe moved
    }

    // Opened by hand: show the clips window too. Windows startup passes
    // --background and stays quietly in the tray.
    if !wants_save && !std::env::args().any(|a| a == "--background") {
        open_library();
    }

    let mut cache = Cache::default();
    let mut crashes: Vec<Instant> = Vec::new();
    loop {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session(&job, overlay, menu, &mut cache)));
        match run {
            Ok(Ok(Exit::Quit)) => break,
            Ok(Ok(Exit::Reload)) => log!("reloading"),
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // Logged by the panic hook. Start over (a fresh buffer: the old one
                // may be what broke), unless it keeps happening.
                crashes.retain(|t| t.elapsed() < Duration::from_secs(120));
                crashes.push(Instant::now());
                if crashes.len() > 3 {
                    anyhow::bail!("Rec keeps crashing. The log has the details: {}", config::app_dir().join("rec.log").display());
                }
                cache.format = None;
                overlay.show(Tone::Error, "Rec hit a problem", "Recording restarted", None);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    // Recordings left by a crash or reload may still be saving.
    let deadline = Instant::now() + Duration::from_secs(300);
    while LEFT_SAVING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    diag::clear();
    log!("bye");
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rec"));
    Ok(())
}

/// Survives settings reloads so a reload is near-instant and keeps the buffer.
#[derive(Default)]
struct Cache {
    /// (ffmpeg_path setting, resolved ffmpeg)
    ffmpeg: Option<(Option<PathBuf>, PathBuf)>,
    /// (encoder setting, monitor, detected encoder)
    encoder: Option<(String, u32, String)>,
    /// Everything that affects the format of buffer chunks.
    format: Option<String>,
}

/// Everything that depends on settings lives here. Changing config.toml ends the
/// session and starts a fresh one.
fn session(job: &Arc<job::Job>, overlay: Overlay, menu: traymenu::TrayMenu, cache: &mut Cache) -> Result<Exit> {
    let (cfg, cfg_error) = Config::load();
    let cfg_mtime = Config::modified();
    log!("config: {}", Config::path().display());
    if let Some(e) = cfg_error {
        overlay.show(Tone::Error, "Settings file has an error", &format!("Using defaults: {e}"), None);
    }

    let ffmpeg = match &cache.ffmpeg {
        Some((setting, path)) if *setting == cfg.ffmpeg_path => path.clone(),
        _ => {
            let path = recorder::find_ffmpeg(&cfg)?;
            cache.ffmpeg = Some((cfg.ffmpeg_path.clone(), path.clone()));
            path
        }
    };
    let encoder = match &cache.encoder {
        Some((setting, monitor, enc)) if *setting == cfg.encoder && *monitor == cfg.monitor => enc.clone(),
        _ => {
            recorder::init_capture(&ffmpeg);
            let enc = recorder::detect_encoder(&ffmpeg, &cfg);
            cache.encoder = Some((cfg.encoder.clone(), cfg.monitor, enc.clone()));
            enc
        }
    };
    log!("ffmpeg: {}  encoder: {encoder}", ffmpeg.display());
    // The clips window reads this to trim on the same (GPU) encoder.
    let _ = std::fs::write(config::app_dir().join("encoder.txt"), &encoder);

    let audio_channels = match (cfg.game_audio, cfg.microphone) {
        (true, true) if cfg.separate_audio_tracks => 6,
        (false, false) => 0,
        _ => 2,
    };
    // (Chunks from the built-in engine and from ffmpeg don't join into one clip.)
    let engine = if recorder::native_engine(&cfg, &encoder) { "built-in" } else { "ffmpeg" };
    let format = format!(
        "{encoder}|{engine}|{}|{}|{}|{}|{}|{audio_channels}",
        cfg.fps, cfg.quality, cfg.monitor, cfg.draw_mouse, cfg.segment_seconds
    );
    let keep_buffer = cache.format.as_deref() == Some(format.as_str());
    cache.format = Some(format);
    let buffer_dir = std::env::temp_dir().join("rec").join("buffer");
    if !keep_buffer {
        // A recording from before (Rec crashed or closed while recording, or the new
        // settings record differently): save what it has.
        if let Some(aside) = buffer::take_recording(&buffer_dir) {
            save_left_recording(&ffmpeg, &cfg, aside, overlay);
        }
    }
    let buffer = Arc::new(buffer::Buffer::new(
        buffer_dir,
        cfg.segment_seconds,
        cfg.longest_clip(),
        keep_buffer,
    )?);

    let stop = Arc::new(AtomicBool::new(false));
    // If this session panics, its threads (and ffmpeg) still stop.
    let _stop_on_unwind = StopOnDrop(stop.clone());
    let game_kind = if cfg.game_audio_only { audio::Kind::GameOnly } else { audio::Kind::Loopback };
    let game = cfg.game_audio.then(|| audio::spawn_source(game_kind, stop.clone()));
    let mic = cfg
        .microphone
        .then(|| audio::spawn_source(audio::Kind::Mic(cfg.microphone_device.clone()), stop.clone()));
    let mix = (game.is_some() || mic.is_some()).then(|| audio::Mix {
        game,
        mic,
        game_volume: cfg.game_volume,
        mic_volume: cfg.microphone_volume,
        separate_tracks: cfg.separate_audio_tracks,
    });
    let supervisor = {
        let (cfg, ffmpeg, encoder, buffer, job, stop) =
            (cfg.clone(), ffmpeg.clone(), encoder.clone(), buffer.clone(), job.clone(), stop.clone());
        std::thread::spawn(move || recorder::supervise(cfg, ffmpeg, encoder, buffer, mix, job, stop))
    };

    let autoclip = autoclip::spawn(&cfg, ffmpeg.clone(), buffer.clone(), job.clone(), stop.clone(), unsafe { GetCurrentThreadId() });

    // Hotkey. A bad/taken hotkey isn't fatal: the tray menu still works.
    let hotkey_mgr = GlobalHotKeyManager::new().context("creating hotkey manager")?;
    let hotkey: Option<HotKey> = match cfg.hotkey.parse::<HotKey>() {
        Ok(hk) => match hotkey_mgr.register(hk) {
            Ok(()) => Some(hk),
            Err(e) => {
                log!("can't register hotkey {}: {e}", cfg.hotkey);
                overlay.show(Tone::Error, &format!("Hotkey {} is taken", cfg.hotkey), "Another app is using it. Pick a new one in Settings", None);
                None
            }
        },
        Err(e) => {
            log!("invalid hotkey '{}': {e}", cfg.hotkey);
            overlay.show(Tone::Error, &format!("Invalid hotkey \"{}\"", cfg.hotkey), "Set a new one in Settings", None);
            None
        }
    };

    // The long-clip hotkey: optional, and never the same key as the main one.
    let long_hotkey: Option<HotKey> = match cfg.long_hotkey.parse::<HotKey>() {
        _ if cfg.long_hotkey.is_empty() => None,
        Ok(hk) if hotkey.is_some_and(|h| h.id() == hk.id()) => None,
        Ok(hk) => match hotkey_mgr.register(hk) {
            Ok(()) => Some(hk),
            Err(e) => {
                log!("can't register long-clip hotkey {}: {e}", cfg.long_hotkey);
                None
            }
        },
        Err(e) => {
            log!("invalid long-clip hotkey '{}': {e}", cfg.long_hotkey);
            None
        }
    };

    // Record mode's start/stop hotkey: optional, never one of the clip hotkeys.
    let record_hotkey: Option<HotKey> = match cfg.record_hotkey.parse::<HotKey>() {
        _ if cfg.record_hotkey.is_empty() => None,
        Ok(hk) if [hotkey, long_hotkey].iter().flatten().any(|h| h.id() == hk.id()) => None,
        Ok(hk) => match hotkey_mgr.register(hk) {
            Ok(()) => Some(hk),
            Err(e) => {
                log!("can't register record hotkey {}: {e}", cfg.record_hotkey);
                None
            }
        },
        Err(e) => {
            log!("invalid record hotkey '{}': {e}", cfg.record_hotkey);
            None
        }
    };
    let record_key = record_hotkey.map(|_| pretty_key(&cfg.record_hotkey)).unwrap_or_default();

    // Tray: left click opens the clips window, right click our menu panel.
    let tooltip = format!("{}: {} saves the last {}s", config::APP_NAME, cfg.hotkey, cfg.clip_seconds);
    let tray_look = std::cell::Cell::new((buffer.recording().is_some(), recorder::paused()));
    let tray = TrayIconBuilder::new()
        .with_tooltip(&tooltip)
        .with_icon(make_icon(tray_look.get().0, tray_look.get().1))
        .build()
        .context("creating tray icon")?;
    log!("ready. {tooltip}");

    let saving = Arc::new(AtomicBool::new(false));
    let last_clip: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let main_thread = unsafe { GetCurrentThreadId() };
    let started = Instant::now();
    // `kills` = 0 for a clip you asked for, otherwise an auto clip of that many kills.
    // `skip_end`: leave off the newest seconds (a round clip ends at its last kill).
    let save = |seconds: u32, skip_end: u32, kills: u32| {
        let auto = kills > 0;
        if recorder::paused() && buffer.segments().is_empty() {
            let why = if recorder::user_paused() { "Rec is paused. Turn Pause off in the tray menu" } else { "Rec records while a game is running (Settings)" };
            overlay.show(Tone::Error, "Nothing to save", why, None);
            return;
        }
        if saving.swap(true, Ordering::SeqCst) {
            if auto {
                // Don't lose an auto clip to a save in progress: retry when it's done.
                let saving = saving.clone();
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while saving.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    let w = autoclip::pack(seconds, skip_end);
                    unsafe { PostThreadMessageW(main_thread, autoclip::WM_AUTO_SAVE, w, kills as isize) };
                });
            }
            return; // one save at a time
        }
        // Look at what's focused *now*, not after the save finishes.
        let app = if auto {
            Some(autoclip.game.lock().unwrap().clone()).filter(|g| !g.is_empty())
        } else {
            autoclip.dump("manual"); // real footage for tuning the kill detector
            None
        };
        let fg = winutil::foreground_app_exe();
        let app = app.or_else(|| fg.as_ref().map(|(n, _)| n.clone())).unwrap_or_else(|| "Desktop".into());
        // The game's exe, for its icon in the library (only if it's the one we're naming).
        let exe = fg.filter(|(n, _)| *n == app).map(|(_, p)| p);
        let dir = if cfg.folder_per_game { cfg.output_dir.join(&app) } else { cfg.output_dir.clone() };
        let suffix = match kills {
            0 => String::new(),
            1 => " kill".into(),
            n => format!(" {n} kills"),
        };
        let out = dir.join(format!("{app} {}{suffix}.mp4", chrono::Local::now().format("%Y-%m-%d %H-%M-%S")));
        // Sound on the press itself (not when the file is done): it marks the moment.
        if cfg.sound {
            sounds::play(if auto { sounds::Sound::Kill } else { sounds::Sound::Saved }, cfg.sound_volume);
        }
        // Auto clips stay quiet until they're saved: no "Saving" pop-up mid-fight.
        if cfg.notification && !auto {
            overlay.show(Tone::Busy, &app, &format!("Saving the last {seconds}s"), None);
        }
        let (buffer, ffmpeg, cfg, saving, last_clip, encoder, detector) =
            (buffer.clone(), ffmpeg.clone(), cfg.clone(), saving.clone(), last_clip.clone(), encoder.clone(), autoclip.clone());
        std::thread::spawn(move || {
            let t = Instant::now();
            match buffer.save_clip(&ffmpeg, seconds, skip_end, &out) {
                Ok((thumb, end)) => {
                    log!("saved {} in {:.1}s", out.display(), t.elapsed().as_secs_f32());
                    // Kill markers for the clips window's timeline (any save, auto or not).
                    if let (Some(end), Some((duration, _, _))) = (end, clips::mp4_info(&out)) {
                        let kills = markers::offsets(&detector.recent_kills(), end, duration);
                        if !kills.is_empty() {
                            log!("kill markers at {kills:.1?}");
                            markers::set(&out, &kills);
                        }
                    }
                    if let Some(exe) = &exe {
                        icons::ensure(&app, exe);
                    }
                    clips::enforce_limit(&cfg.output_dir, cfg.storage_limit_gb, &out);
                    if cfg.notification {
                        let mb = std::fs::metadata(&out).map(|m| m.len() as f64 / 1048576.0).unwrap_or(0.0);
                        let detail = match kills {
                            0 => format!("Saved · {seconds}s · {mb:.1} MB"),
                            1 => format!("Saved · Kill · {mb:.1} MB"),
                            n => format!("Saved · {n} kills · {mb:.1} MB"),
                        };
                        overlay.show(Tone::Success, &app, &detail, thumb);
                    }
                    *last_clip.lock().unwrap() = Some(out.clone());
                    // Smaller clips: shrink on the graphics card now that it's saved.
                    if cfg.clip_height > 0 {
                        let t = Instant::now();
                        match clips::shrink(&ffmpeg, &cfg, &encoder, &out, cfg.clip_height) {
                            Ok(true) => log!("shrunk to {}p in {:.1}s", cfg.clip_height, t.elapsed().as_secs_f32()),
                            Ok(false) => {}
                            Err(e) => log!("couldn't shrink {}: {e:#}", out.display()),
                        }
                    }
                }
                Err(e) => {
                    log!("save failed: {e:#}");
                    overlay.show(Tone::Error, "Couldn't save clip", &format!("{e:#}"), None);
                    if cfg.sound {
                        sounds::play(sounds::Sound::Error, cfg.sound_volume);
                    }
                }
            }
            saving.store(false, Ordering::SeqCst);
        });
    };

    // A downloaded update, waiting for a restart (installed copies only).
    let pending_update = std::cell::RefCell::new(if update::installed() { update::ready() } else { None });
    let mut update_check = Instant::now();

    // Record mode: start, or stop and save. `why` says why it stopped by itself.
    let rec_saving = Arc::new(AtomicBool::new(false));
    let refresh_tray = || {
        let look = (buffer.recording().is_some(), recorder::paused());
        let tip = match buffer.recording() {
            Some(r) => format!("{}: recording {}", config::APP_NAME, traymenu::clock(r.elapsed().as_secs())),
            None if recorder::user_paused() => format!("{}: paused", config::APP_NAME),
            None if look.1 => format!("{}: paused until a game is running", config::APP_NAME),
            None => tooltip.clone(),
        };
        let _ = tray.set_tooltip(Some(tip));
        if look != tray_look.get() {
            tray_look.set(look);
            let _ = tray.set_icon(Some(make_icon(look.0, look.1)));
        }
    };
    let toggle_record = |why: Option<&str>| {
        if rec_saving.load(Ordering::SeqCst) {
            return; // already stopping
        }
        if let Some(rec) = buffer.recording() {
            rec_saving.store(true, Ordering::SeqCst);
            log!("recording stopped after {}{}", traymenu::clock(rec.elapsed().as_secs()), why.map(|w| format!(" ({w})")).unwrap_or_default());
            if cfg.sound {
                sounds::play(sounds::Sound::Saved, cfg.sound_volume);
            }
            if cfg.notification || why.is_some() {
                let detail = format!("{}Saving recording · {}", why.map(|w| format!("{w} · ")).unwrap_or_default(), traymenu::clock(rec.elapsed().as_secs()));
                overlay.show(Tone::Busy, &rec.app, &detail, None);
            }
            let (buffer, ffmpeg, cfg, rec_saving, last_clip, detector) =
                (buffer.clone(), ffmpeg.clone(), cfg.clone(), rec_saving.clone(), last_clip.clone(), autoclip.clone());
            std::thread::spawn(move || {
                let result = buffer.stop_recording(&ffmpeg, &recording_path(&cfg, &rec));
                if let Some(f) = finish_recording(&cfg, overlay, &rec, result, &detector.recent_kills()) {
                    *last_clip.lock().unwrap() = Some(f);
                }
                rec_saving.store(false, Ordering::SeqCst);
            });
        } else {
            let fg = winutil::foreground_app_exe();
            let app = fg.as_ref().map(|(n, _)| n.clone()).unwrap_or_else(|| "Desktop".into());
            // Asking for a recording is asking Rec to record again.
            recorder::set_user_paused(false);
            let rec = buffer.start_recording(app, fg.map(|(_, p)| p));
            log!("recording started ({}, from chunk {})", rec.app, rec.start);
            if cfg.sound {
                sounds::play(sounds::Sound::Kill, cfg.sound_volume);
            }
            if cfg.notification {
                let how = if record_key.is_empty() { "Stop it from the tray".to_string() } else { format!("Press {record_key} to stop") };
                overlay.show(Tone::Busy, "Recording", &how, None);
            }
        }
        refresh_tray();
    };

    // The tray menu's Pause switch, or `rec.exe --pause`.
    let toggle_pause = || {
        // A recording you started keeps going: there's nothing to pause then.
        recorder::set_user_paused(!recorder::user_paused() && buffer.recording().is_none());
        refresh_tray();
    };

    // Blocking message loop: zero CPU while idle. A 2s timer checks config.toml.
    let timer = unsafe { SetTimer(std::ptr::null_mut(), 0, 2000, None) };
    let exit = unsafe {
        let mut msg: MSG = std::mem::zeroed();
        loop {
            if GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) <= 0 {
                break Exit::Quit;
            }
            if msg.message == WM_REMOTE_QUIT && msg.hwnd.is_null() {
                break Exit::Quit; // the installer is updating or removing Rec
            }
            if msg.message == WM_REMOTE_SAVE && msg.hwnd.is_null() {
                save(cfg.clip_seconds, 0, 0);
                continue;
            }
            if msg.message == WM_REMOTE_RECORD && msg.hwnd.is_null() {
                toggle_record(None);
                continue;
            }
            if msg.message == WM_REMOTE_PAUSE && msg.hwnd.is_null() {
                toggle_pause();
                continue;
            }
            if msg.message == WM_UPDATE_READY && msg.hwnd.is_null() {
                *pending_update.borrow_mut() = update::ready();
                continue;
            }
            if msg.message == WM_REMOTE_UPDATE && msg.hwnd.is_null() {
                if buffer.recording().is_some() || rec_saving.load(Ordering::SeqCst) {
                    overlay.show(Tone::Error, "Recording in progress", "Stop it first, then restart to update", None);
                } else if let Some(r) = update::ready() {
                    if let Err(e) = update::apply(&r, true) {
                        overlay.show(Tone::Error, "Couldn't update", &format!("{e:#}"), None);
                    }
                }
                continue;
            }
            if msg.message == WM_THREAD_PANIC && msg.hwnd.is_null() {
                overlay.show(Tone::Error, "Rec hit a problem", "Recording restarted", None);
                break Exit::Reload;
            }
            if msg.message == autoclip::WM_AUTO_SAVE && msg.hwnd.is_null() {
                let (seconds, skip_end) = autoclip::unpack(msg.wParam);
                save(seconds, skip_end, msg.lParam as u32);
                continue;
            }
            if msg.message == traymenu::WM_TRAY_CMD && msg.hwnd.is_null() {
                use traymenu::Cmd;
                match Cmd::from(msg.wParam) {
                    Some(Cmd::Save) => save(cfg.clip_seconds, 0, 0),
                    Some(Cmd::SaveLong) => save(cfg.long_clip_seconds, 0, 0),
                    Some(Cmd::LastClip) => {
                        if let Some(p) = last_clip.lock().unwrap().as_ref() {
                            let _ = std::process::Command::new("explorer").arg(format!("/select,{}", p.display())).spawn();
                        }
                    }
                    Some(Cmd::Open) => open_library(),
                    Some(Cmd::Folder) => {
                        let _ = std::fs::create_dir_all(&cfg.output_dir);
                        let _ = std::process::Command::new("explorer").arg(&cfg.output_dir).spawn();
                    }
                    Some(Cmd::AutoClip) => {
                        // Saved to config.toml; the reload that follows applies it.
                        let (mut c, err) = Config::load();
                        if err.is_none() {
                            c.auto_clip = !cfg.auto_clip;
                            if let Err(e) = c.save() {
                                log!("can't save settings: {e}");
                            }
                        }
                    }
                    Some(Cmd::Autostart) => {
                        winutil::set_autostart(!winutil::autostart_enabled());
                    }
                    Some(Cmd::Settings) => {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::process::Command::new(exe).args(["--library", "--settings"]).spawn();
                        }
                    }
                    Some(Cmd::Quit) => break Exit::Quit,
                    Some(Cmd::Record) => toggle_record(None),
                    Some(Cmd::Pause) => toggle_pause(),
                    Some(Cmd::Update) => {
                        if buffer.recording().is_some() || rec_saving.load(Ordering::SeqCst) {
                            overlay.show(Tone::Error, "Recording in progress", "Stop it first, then restart to update", None);
                        } else if let Some(r) = pending_update.borrow().as_ref() {
                            if let Err(e) = update::apply(r, false) {
                                overlay.show(Tone::Error, "Couldn't update", &format!("{e:#}"), None);
                            }
                        }
                    }
                    None => {}
                }
                continue;
            }
            if msg.message == WM_TIMER && msg.hwnd.is_null() {
                if Config::modified() != cfg_mtime {
                    break Exit::Reload;
                }
                // A long recording fills the disk: stop it while there's room to save.
                if buffer.recording().is_some() && winutil::free_space(&std::env::temp_dir()).is_some_and(|b| b < 2 << 30) {
                    toggle_record(Some("Disk almost full"));
                }
                refresh_tray();
                // An update waiting: put it in once you've been away for a while.
                if update_check.elapsed() > Duration::from_secs(60) {
                    update_check = Instant::now();
                    let busy = saving.load(Ordering::SeqCst) || rec_saving.load(Ordering::SeqCst);
                    if let Some(r) = pending_update.borrow().as_ref() {
                        if !busy && cfg.auto_update && update::quiet_moment(buffer.recording().is_some()) {
                            if let Err(e) = update::apply(r, false) {
                                log!("update: {e:#}");
                            }
                        }
                    }
                }
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);

            while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
                if hotkey.is_some_and(|hk| ev.id == hk.id()) && ev.state == HotKeyState::Pressed {
                    save(cfg.clip_seconds, 0, 0);
                }
                if long_hotkey.is_some_and(|hk| ev.id == hk.id()) && ev.state == HotKeyState::Pressed {
                    save(cfg.long_clip_seconds, 0, 0);
                }
                if record_hotkey.is_some_and(|hk| ev.id == hk.id()) && ev.state == HotKeyState::Pressed {
                    toggle_record(None);
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                match ev {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => open_library(),
                    TrayIconEvent::Click { button: MouseButton::Right, button_state: MouseButtonState::Up, position, .. } => {
                        let state = traymenu::State {
                            recording: if recorder::user_paused() {
                                traymenu::Recording::Held
                            } else if recorder::paused() {
                                traymenu::Recording::Paused
                            } else {
                                recording_state(&buffer, started)
                            },
                            record: buffer.recording().map(|r| r.elapsed().as_secs()),
                            record_hotkey: record_key.clone(),
                            update: pending_update.borrow().as_ref().map(|r| r.version.clone()),
                            clip_seconds: cfg.clip_seconds,
                            hotkey: cfg.hotkey.clone(),
                            long: long_hotkey.map(|_| (cfg.long_hotkey.clone(), cfg.long_clip_seconds)),
                            watching: *autoclip.watching.lock().unwrap(),
                            has_last: last_clip.lock().unwrap().is_some(),
                            auto_clip: cfg.auto_clip,
                            autostart: winutil::autostart_enabled(),
                        };
                        menu.show((position.x as i32, position.y as i32), state);
                    }
                    _ => {}
                }
            }
        }
    };
    unsafe { KillTimer(std::ptr::null_mut(), timer) };

    // Tear down: let an in-flight save finish, then stop capture.
    let deadline = Instant::now() + Duration::from_secs(15);
    while saving.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Quitting mid-recording saves it (a reload carries on recording instead).
    if matches!(exit, Exit::Quit) && !rec_saving.load(Ordering::SeqCst) {
        if let Some(rec) = buffer.recording() {
            log!("quitting while recording: saving it");
            let result = buffer.stop_recording(&ffmpeg, &recording_path(&cfg, &rec));
            finish_recording(&cfg, overlay, &rec, result, &autoclip.recent_kills());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(300);
    while rec_saving.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = supervisor.join();
    Ok(exit)
}

/// Sets `stop` when dropped, including when a panic unwinds the session.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Crashes go in the log (with where they happened). A crash on a background thread
/// (the recording, the kill detector...) restarts the session, since that thread is
/// gone; one on the main thread is caught in `run`.
fn catch_crashes() {
    let main_thread = unsafe { GetCurrentThreadId() };
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        log!("crash on thread {}: {info}", thread.name().unwrap_or("?"));
        if unsafe { GetCurrentThreadId() } != main_thread {
            unsafe { PostThreadMessageW(main_thread, WM_THREAD_PANIC, 0, 0) };
        }
    }));
}

/// "ctrl+shift+F9" -> "Ctrl+Shift+F9".
fn pretty_key(key: &str) -> String {
    key.split('+')
        .map(|p| {
            let mut c = p.trim().chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join("+")
}

/// Where a recording is saved: like a clip, named for when it started.
fn recording_path(cfg: &Config, rec: &buffer::Recording) -> PathBuf {
    let dir = if cfg.folder_per_game { cfg.output_dir.join(&rec.app) } else { cfg.output_dir.clone() };
    let when = chrono::DateTime::from_timestamp(rec.started as i64, 0)
        .map(|t| t.with_timezone(&chrono::Local))
        .unwrap_or_else(chrono::Local::now);
    dir.join(format!("{} {} recording.mp4", rec.app, when.format("%Y-%m-%d %H-%M-%S")))
}

/// After a recording is saved: kill markers, the game's icon, the storage limit,
/// and the pop-up. Returns the (first) file.
fn finish_recording(
    cfg: &Config,
    overlay: Overlay,
    rec: &buffer::Recording,
    result: Result<Vec<(PathBuf, Option<std::time::SystemTime>)>>,
    kills: &[std::time::SystemTime],
) -> Option<PathBuf> {
    match result {
        Ok(files) => {
            let mut seconds = 0.0;
            let mut bytes = 0;
            for (f, end) in &files {
                log!("saved recording {}", f.display());
                bytes += std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
                if let Some((duration, _, _)) = clips::mp4_info(f) {
                    seconds += duration;
                    if let Some(end) = end {
                        let k = markers::offsets(kills, *end, duration);
                        if !k.is_empty() {
                            markers::set(f, &k);
                        }
                    }
                }
            }
            if let Some(exe) = &rec.exe {
                icons::ensure(&rec.app, exe);
            }
            let first = files[0].0.clone();
            clips::enforce_limit(&cfg.output_dir, cfg.storage_limit_gb, &first);
            if cfg.notification {
                let size = if bytes >= 1 << 30 { format!("{:.1} GB", bytes as f64 / 1073741824.0) } else { format!("{} MB", bytes >> 20) };
                let parts = if files.len() > 1 { format!(" · {} files", files.len()) } else { String::new() };
                overlay.show(Tone::Success, &rec.app, &format!("Recording saved · {} · {size}{parts}", traymenu::clock(seconds as u64)), None);
            }
            Some(first)
        }
        Err(e) => {
            log!("recording not saved: {e:#}");
            overlay.show(Tone::Error, "Couldn't save the recording", &format!("{e:#}"), None);
            None
        }
    }
}

/// Recordings being saved from a previous session (see `save_left_recording`).
static LEFT_SAVING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Saves a recording left in `aside` (see `buffer::take_recording`), in the
/// background, then deletes its chunks.
fn save_left_recording(ffmpeg: &std::path::Path, cfg: &Config, aside: PathBuf, overlay: Overlay) {
    let (ffmpeg, cfg) = (ffmpeg.to_path_buf(), cfg.clone());
    LEFT_SAVING.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        if let Ok(b) = buffer::Buffer::new(aside.clone(), cfg.segment_seconds, 0, true) {
            if let (Some(rec), Some((last, _))) = (b.recording(), b.segments().last().cloned()) {
                log!("saving the recording left from before ({})", traymenu::clock(rec.elapsed().as_secs()));
                let result = b.save_recording(&ffmpeg, &rec, last, &recording_path(&cfg, &rec));
                finish_recording(&cfg, overlay, &rec, result, &[]);
            }
        }
        let _ = std::fs::remove_dir_all(&aside);
        LEFT_SAVING.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Signals a named event (`name` ends in a NUL) that the running instance listens for.
fn signal(name: &str) {
    let name: Vec<u16> = name.encode_utf16().collect();
    unsafe {
        let ev = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if !ev.is_null() {
            SetEvent(ev);
        }
    }
}

/// A named event other processes can signal; we turn it into a message on the
/// main thread so it's handled exactly like the hotkey.
fn listen_for_remote_save() {
    listen_for(SAVE_EVENT, WM_REMOTE_SAVE);
}

/// Turns a named event (`name` ends in a NUL) into `msg` on the main thread.
fn listen_for(name: &str, msg: u32) {
    let main_thread = unsafe { GetCurrentThreadId() };
    let name: Vec<u16> = name.encode_utf16().collect();
    let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) } as isize;
    if ev == 0 {
        return;
    }
    std::thread::spawn(move || loop {
        unsafe {
            WaitForSingleObject(ev as _, INFINITE);
            PostThreadMessageW(main_thread, msg, 0, 0);
        }
    });
}

fn already_running() -> bool {
    let name: Vec<u16> = "Local\\clipr-single-instance\0".encode_utf16().collect();
    unsafe {
        // Leaked on purpose: the mutex must live as long as the process.
        CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        GetLastError() == ERROR_ALREADY_EXISTS
    }
}

/// The Rec mark, drawn at the tray's exact size (16 px at 100%, 20 at 125%...)
/// in the colours that suit the taskbar.
fn make_icon(recording: bool, paused: bool) -> Icon {
    let n = (unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSMICON) }).clamp(16, 64) as u32;
    Icon::from_rgba(logo::tray(n, winutil::taskbar_light(), recording, paused), n, n).expect("valid icon")
}

/// Is the recording running? It is when a buffer chunk was written in the last few
/// seconds.
fn recording_state(buffer: &buffer::Buffer, started: Instant) -> traymenu::Recording {
    let fresh = buffer
        .segments()
        .last()
        .and_then(|(_, p)| std::fs::metadata(p).ok()?.modified().ok())
        .is_some_and(|m| m.elapsed().map_or(true, |e| e < Duration::from_secs(6)));
    if fresh {
        traymenu::Recording::On
    } else if started.elapsed() < Duration::from_secs(10) {
        traymenu::Recording::Starting
    } else {
        traymenu::Recording::Off
    }
}

fn open_library() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--library").spawn();
    }
}
