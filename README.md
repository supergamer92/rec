# Rec

A lightweight replay-buffer clipper for Windows, written in Rust. It sits in the tray, always keeps the last N seconds, and saves them when you press a hotkey (F8 by default).

## Why it's light
- **GPU capture → GPU encode.** Desktop Duplication (`ddagrab`) gives D3D11 textures that NVENC/AMF encode directly. Raw frames never go to the CPU.
- **Saving costs nothing.** The buffer is 2s MPEG-TS chunks already encoded on disk, and a clip is a lossless stream-copy concat (no re-encode).
- **No UI runtime.** A tray icon and a blocking Win32 message loop, with no Electron or webview.
- **No orphan processes.** ffmpeg runs in a kill-on-close Job Object.

Measured on an RTX 4060 at 1440p60 with system audio: rec ~0.03% CPU / 18 MB, ffmpeg ~0.3% CPU.

## Features
- Replay buffer with hotkey (default F8), lossless instant save to MP4
- Game audio + optional mic (mixed, or separate Game/Mic tracks), follows device changes
- **Copy for Discord** (player button, card hover button, right-click, or D): clips over Discord's 10 MB free limit are shrunk on your GPU (resolution/fps picked from the bitrate that fits, ~5s for a 20s 1080p60 clip), then the file goes on your clipboard to paste. Clips that already fit are copied instantly; shrunk copies are cached in `%LOCALAPPDATA%\Rec\share` and cleaned up after 3 days. Nothing is uploaded.
- **Sounds**: a real camera shutter (recorded Minolta SLR) the moment you press the clip hotkey, a quieter click for auto-clipped kills, a glass tap when something is copied. Volume in Settings; swap any of them by dropping `saved.wav` / `kill.wav` / `copied.wav` / `error.wav` into `%APPDATA%\Rec\sounds`. Sources (all CC0) in `assets/sounds/CREDITS.txt`.
- **Hear My Mic** in Settings: live mic playback with a level meter, using the same device and volume as recording
- Clips auto-named and filed by game: `Videos\Rec\<Game>\<Game> <date>.mp4`
- In-game pop-up (gradient, countdown bar), hidden from capture so it never appears in clips
- Survives fullscreen switches / UAC / resolution changes without losing the buffer
- Settings apply live on save; Start with Windows toggle in the tray
- **Clips window** (tray icon → left-click): grid with thumbnails + hover previews, filter by game, search, player with frame-accurate trim, Copy (paste straight into Discord), rename, delete to Recycle Bin, and a full settings page. It's a separate process that only exists while the window is open.
- **Auto clips (Rainbow Six Siege):** saves a clip by itself when you get a kill. While Siege is focused, a tiny second capture watches only the crosshair area (64x64 at 15 fps) for Siege's red kill marker; kills close together become one clip (`<Game> <date> 2 kills.mp4`). Nothing runs when Siege isn't focused. Toggle and before/after seconds in Settings.
- `rec.exe --save` triggers a clip from Stream Deck / macros / scripts

## Use
```
cargo build --release
target\release\rec.exe
```
Needs `ffmpeg.exe` (6.1+, with ddagrab) next to `rec.exe` or on PATH.
Clips go to `%USERPROFILE%\Videos\Rec`. Settings are in `%APPDATA%\Rec\config.toml` (hotkey, clip length, fps, encoder, quality, monitor, audio). The log is in `%APPDATA%\Rec\rec.log`.

## Layout
- `recorder.rs`: ffmpeg pipeline, encoder auto-detect (NVENC → AMF → QSV → x264), restart supervisor
- `buffer.rs`: rolling chunk buffer and clip saving
- `audio.rs`: WASAPI loopback, plus a clock-driven feeder that pads silence so A/V stays in sync
- `sounds.rs`: embedded sound effects, played from memory with PlaySound
- `monitor.rs`: Hear My Mic (live mic playback + level meter)
- `autoclip.rs`: kill-marker detector and auto-clip timing
- `main.rs`: tray, hotkey, message loop
