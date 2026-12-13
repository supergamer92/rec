# Rec

A lightweight replay-buffer clipper for Windows, written in Rust. It sits in the tray, always keeps the last N seconds, and saves them when you press a hotkey (F8 by default).

## Why it's light
- **Its own recording engine.** On NVIDIA cards Rec records by itself, inside its one process: Windows.Graphics.Capture hands D3D11 textures straight to NVENC, sound goes through Windows' AAC encoder, and Rec writes the chunks. No ffmpeg running in the background. Pictures and sound are timed from the same clock as they're captured, so they can't drift apart.
- **GPU capture → GPU encode everywhere else too.** On AMD and Intel cards an ffmpeg child does the same job (`gfxcapture`; Desktop Duplication as a fallback) with AMF/QSV, and it's the fallback if the engine can't start. Raw frames never go through the CPU, and capture keeps going through exclusive fullscreen, alt-tabs and mode switches.
- **Kill detection without a second capture.** The detectors read their small areas of the screen out of the frames the engine already has, instead of each running an ffmpeg with a screen capture of its own.
- **Nothing to record, nothing running.** When the screen hasn't changed for a while the engine pauses until it does.
- **Saving costs nothing.** The buffer is 2 s MPEG-TS chunks already encoded on disk; a clip is a lossless join of the newest ones (no re-encode). Rec writes the MP4 itself, with the index in front so it plays from the web straight away, and the pop-up's thumbnail is the engine's own picture of the screen: nothing is started to save a clip.
- **Recording costs nothing extra either.** Record mode keeps the buffer's chunks instead of deleting them, so a 2-hour recording uses no more GPU or CPU than the replay buffer.
- **No UI runtime in the background.** A tray icon and a blocking Win32 message loop. The clips window is a separate process that only exists while it's open.
- **No orphan processes.** Any ffmpeg Rec starts runs in a kill-on-close Job Object.

Measured in Rainbow Six Siege on an RTX 4060 at 1440p60, game sound and mic on separate tracks, kill detection on, old and new running side by side on the same gameplay:

| | Through ffmpeg (before) | Built-in engine |
|---|---|---|
| Processes | 3 ffmpeg + Rec | Rec |
| CPU (of one core) | 19.2% + Rec's own sound capture | 15.7% (13% running alone) |
| Memory | 511 MB | 272 MB |
| GPU memory | 345 MB | 191 MB |
| Threads | 290 | 31 |
| Key press to saved clip (10 s clip) | 1.3 to 1.8 s | 0.2 s |
| Joining 40 s of gameplay (185 MB) | 3.3 to 4.4 s | 0.35 to 0.65 s |

(The two save times were measured separately: the first in the running app on the desktop, the second on chunks recorded in that game.)

Smoothness: on the same 30 s of gameplay the ffmpeg path repeated 17% of its pictures and the engine 9% (the screen is 144 Hz and the game's frames aren't evenly spaced). Placing frames better since then took the engine to under 1% during play: 5 repeats in 22 s where the earlier rule gave 153 on the same frames.

Most of what's left is NVIDIA's encoder, Windows' capture and the three AAC sound tracks (about a third of the total: one mixed track instead of three saves two thirds of that).

## Features
**Capture**
- Replay buffer with a hotkey (F8 by default), plus an optional long-clip hotkey (F9, 2 minutes)
- **Record mode** (Ctrl+F9, the tray, or the clips window's Record button): starts and stops a full recording, like OBS. A recording survives settings changes; if Rec crashes or quits mid-recording, it's saved the next time it starts; it stops by itself before the disk fills up. A resolution change mid-recording carries on in a second file ("part 2").
- **Only While Gaming** (Settings): pauses everything while no game is running, so the graphics card and disk rest on the desktop
- Game audio (only the game's, or everything) + optional mic, mixed or also on separate tracks, following device changes; audio is lined up with the first video frame
- Follows the game to whichever monitor it's on; survives fullscreen switches, UAC and resolution changes without losing the buffer
- In-game pop-up, hidden from capture so it never shows up in clips
- `rec.exe --save` saves a clip and `rec.exe --record` starts/stops recording, for Stream Deck, macro keys and scripts

**Kill clips** (Clip My Kills)
- Saves the round (or, in games without rounds, the fight) by itself when you get enough kills in it (2+ by default), with kill markers on every clip and recording's timeline; hover previews start at the first kill
- **Rainbow Six Siege:** kills are double-checked (red hit marker, +100 in the score feed, the "Kill" label, and a new row in the kill feed)
- **Valorant:** your kill-feed rows (the gold-edged ones)
- **Marvel Rivals:** your kill-feed rows (the white ones)
- **Fortnite:** the "ELIMINATION!" banner (knocks, assists and team wipes don't count)
- **Deadlock:** the red "KILL" medallion over the crosshair (assists don't count)
- **Counter-Strike 2:** straight from the game (Valve's game state integration; Rec adds its config file to CS2's cfg folder)
- Screen-watched games are looked at only while they're focused: one small area, a few times a second

**Clips window** (tray icon → left-click)
- Grid with thumbnails and hover previews, filter by game, Kills and Starred views, search, sort
- Player with frame-accurate trim, kill markers, ambient light behind the video
- **Copy** (paste straight into Discord) and **Copy for Discord** (shrunk on the GPU to fit the 10 MB free limit). What you copy gets a small logo in the corner; saved clips stay clean. Copies are made ahead of time where possible, so they're usually instant. Nothing is uploaded.
- **Stars:** starred clips are never deleted by the storage limit
- **Select several clips** (Ctrl/Shift+click, Ctrl+A) to star, delete or turn into a montage
- **Kill montage:** every kill in the chosen clips, a few seconds before to just after, back to back in one video (with its own kill markers)
- Rename, delete to the Recycle Bin with Undo, and a full settings page

**Everything else**
- Sounds (CC0 recordings) when you clip, for kills, and when something is copied; swap any of them by dropping `saved.wav` / `kill.wav` / `copied.wav` / `error.wav` into `%APPDATA%\Rec\sounds`
- Storage limit (oldest clips go to the Recycle Bin, starred ones never)
- Crash safety: a crash is logged and recording restarts by itself
- Per-user installer (`tools/package.ps1` → `dist\Rec Setup.exe`, no admin prompt), uninstall from Settings > Apps (keeps your clips)

## Use
```
cargo build --release
target\release\rec.exe
```
Needs `ffmpeg.exe` (8.0+ for `gfxcapture`; 6.1+ works with Desktop Duplication) next to `rec.exe` or on PATH: it makes the clips window's thumbnails, trims, Discord copies and smaller clips, and on non-NVIDIA cards it records and joins the clips. `tools/package.ps1` builds the installer with ffmpeg inside. `engine = "ffmpeg"` in the settings file turns the built-in engine off.
Clips go to `%USERPROFILE%\Videos\Rec`. Settings are in `%APPDATA%\Rec\config.toml` (hotkey, clip length, fps, encoder, quality, monitor, audio). The log is in `%APPDATA%\Rec\rec.log`.

## Layout
- `engine/`: the built-in recorder. `capture.rs` (Windows.Graphics.Capture), `nvenc.rs` (NVIDIA's encoder, called directly), `aac.rs` (Windows' AAC encoder), `ts.rs` (MPEG-TS writer), `join.rs` (chunks to MP4, for saving), `tap.rs` (screen areas for the kill detectors, the pop-up's thumbnail), `mod.rs` (the timeline: which frame goes where, chunks, pausing)
- `recorder.rs`: starts and watches whichever is recording (engine or ffmpeg), the ffmpeg pipeline, encoder auto-detect (NVENC → AMF → QSV → x264)
- `buffer.rs`: rolling chunk buffer, clip saving and record mode
- `audio.rs`: WASAPI loopback and mic, the mixer, plus (for the ffmpeg path) a clock-driven feeder that pads silence so A/V stays in sync
- `sounds.rs`: embedded sound effects, played from memory with PlaySound
- `monitor.rs`: Hear My Mic (live mic playback + level meter)
- `autoclip.rs`: kill clips (rounds and fights); `games.rs`: which games and how each one's kills are spotted; `killfeed.rs`: Siege's; `cs2.rs`: Counter-Strike 2's game state integration
- `markers.rs`: kill markers and stars, kept in small JSON indexes next to the settings
- `clips.rs`, `library.rs`, `ui/library.html`: the clips window (copies, trims, montages)
- `install.rs`: the self-extracting installer and uninstaller
- `main.rs`: tray, hotkey, message loop
