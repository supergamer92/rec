<h1><img src="docs/icon.png" width="36" height="36" alt="" align="top"> Rec</h1>

A lightweight clipper for Windows. Rec sits in the tray, always keeps the last 30 seconds of your screen, and saves them when you press **F8**. No account, no uploads, nothing running that doesn't need to be.

![The clips window](docs/library.png)

## Download

Get **Rec-Setup.exe** from the [latest release](https://github.com/supergamer92/rec-releases/releases/latest) and run it. It installs for your user only (no admin prompt), starts Rec in the tray and keeps itself up to date.

The installer isn't signed, so Windows SmartScreen will say it doesn't recognise it: choose **More info**, then **Run anyway**.

**You need**
- Windows 11, or Windows 10 version 2004 or newer, 64-bit. (Rec is developed and tested on Windows 11.)
- A graphics card with a hardware video encoder. On NVIDIA cards Rec's own recorder does the work; on AMD and Intel cards the bundled FFmpeg records.

To remove it: Settings > Apps > Rec > Uninstall. Your clips stay.

## Using it

| | |
|---|---|
| **F8** | Save the last 30 seconds |
| **F9** | Save a long clip (the last 2 minutes) |
| **Ctrl+F9** | Start or stop a full recording |
| Tray icon, left click | Open the clips window |
| Tray icon, right click | Save, record, pause, settings, quit |

Every key and length can be changed in Settings. Clips go to `Videos\Rec`, in a folder per game.

<img src="docs/tray.png" width="272" alt="The tray menu" align="right">

**Pause Rec** in the tray menu stops recording until you turn it back on, for when you'd rather nothing was kept. **Only While Gaming** in Settings does that by itself whenever no game is running.

`rec.exe --save` saves a clip, `rec.exe --record` starts or stops a recording and `rec.exe --pause` pauses Rec or turns it back on, for a Stream Deck, macro keys or scripts.

<br clear="right">

## What it does

**Capture**
- A replay buffer with a hotkey, an optional long-clip hotkey, and a record mode that works like OBS. A recording survives settings changes; if Rec crashes or quits mid-recording it's saved the next time it starts; it stops by itself before the disk fills up.
- Game sound (only the game's, or everything you hear) and optionally your microphone, mixed, or also kept on separate tracks.
- Follows the game to whichever monitor it's on, and keeps going through fullscreen switches, alt-tabs and resolution changes.
- A pop-up in the game when a clip is saved, hidden from the capture so it never shows up in a clip.

**Kill clips** (Clip My Kills)
- Saves the round, or in games without rounds the fight, by itself when you get enough kills in it (2 or more by default). Kills are marked on every clip's timeline, and hover previews start at the first one.
- Works in Rainbow Six Siege, Valorant, Marvel Rivals, Fortnite, Deadlock and Counter-Strike 2.
- Rec never touches the game: it reads what's on screen (one small area, a few times a second, only while the game is focused). Counter-Strike 2 reports kills itself through Valve's game state integration, for which Rec adds one config file to CS2's `cfg` folder.

**Clips window**
- A grid with thumbnails and hover previews, a view per game, Kills and Starred views, search and sorting.
- A player with frame-accurate trimming and kill markers.
- **Copy** puts the clip on the clipboard to paste straight into Discord or anywhere else. **Copy for Discord** shrinks it on the graphics card to fit Discord's 10 MB limit first. What you copy carries a small Rec mark in the corner; the saved clip stays clean.
- Stars (a starred clip is never removed by the storage limit), multi-select, rename, and delete to the Recycle Bin with Undo.
- **Kill montage**: every kill in the clips you select, back to back in one video.

![Settings](docs/settings.png)

**Everything else**
- A storage limit that sends the oldest clips to the Recycle Bin.
- Sounds when you clip and for kills; replace any of them by dropping `saved.wav`, `kill.wav`, `copied.wav` or `error.wav` into `%APPDATA%\Rec\sounds`.
- If Rec crashes, the crash is logged and recording starts again by itself.
- Press **?** in the clips window for its keyboard shortcuts.

## Why it's light

- **Its own recorder.** On NVIDIA cards Rec records inside its one process: Windows.Graphics.Capture hands Direct3D textures straight to the card's encoder, sound goes through Windows' AAC encoder, and Rec writes the files. Raw frames never pass through the processor, and no second program runs in the background. Pictures and sound are timed from the same clock as they're captured, so they can't drift apart.
- **Kill detection without a second capture.** The detectors read their small areas out of the frames the recorder already has.
- **Nothing to record, nothing running.** When the screen hasn't changed for a while, the recorder waits until it does.
- **Saving costs nothing.** The buffer is two-second chunks, already encoded, on disk. A clip is a lossless join of the newest ones: no re-encode, and Rec writes the MP4 itself, with its index at the front so it plays from the web straight away.
- **Recording costs nothing extra.** Record mode keeps the buffer's chunks instead of deleting them, so a two-hour recording uses no more of your PC than the replay buffer does.
- **No interface running in the background.** A tray icon and a message loop that sleeps. The clips window is a separate process that only exists while it's open.

Measured in Rainbow Six Siege on an RTX 4060 at 1440p and 60 fps, with game sound and microphone on separate tracks and kill detection on. "Through FFmpeg" is how Rec recorded before it had its own recorder, running side by side on the same gameplay:

| | Through FFmpeg | Rec's own recorder |
|---|---|---|
| Processes | 3 FFmpeg + Rec | Rec |
| CPU (of one core) | 19.2% + Rec's own sound capture | 15.7% (13% running alone) |
| Memory | 511 MB | 272 MB |
| Graphics memory | 345 MB | 191 MB |
| Threads | 290 | 31 |
| Key press to saved clip (10 s clip) | 1.3 to 1.8 s | 0.2 s |
| Joining 40 s of gameplay (185 MB) | 3.3 to 4.4 s | 0.35 to 0.65 s |

The two save times were measured separately: the first in the running app on the desktop, the second on chunks recorded in that game. Most of what's left is NVIDIA's encoder, Windows' capture and the sound tracks.

## Privacy

- Rec has no account and no telemetry, and it never uploads a clip. Clips are files in your Videos folder.
- The installed Rec asks GitHub a few times a day whether there's a newer version (one small request to `api.github.com`), downloads it if there is, and puts it in while you're away from the PC. **Update Automatically** in Settings turns that off.
- **Report a Problem** in Settings puts details about your PC, your settings and the end of Rec's log on your clipboard, shows them to you, and opens the report page. Nothing is sent unless you paste it.
- For Counter-Strike 2, Rec listens on a port on your own PC (`127.0.0.1`) for the game's reports.

## If something's wrong

- **Clips look washed out.** Windows HDR is on for that screen. Turn it off in Display Settings while you play (Settings in Rec tells you when this is the case).
- **A recording looks or sounds wrong on an NVIDIA card.** Settings > Capture > Recorder > ffmpeg switches from Rec's own recorder to FFmpeg. Please report it too.
- **"Not recording" in the clips window.** Rec isn't running: press Start there, or start Rec from the Start menu.
- **Nothing saves on the desktop.** With Only While Gaming on, Rec records only while a game is running.
- **Anything else.** Settings > Help > Report a Problem, or [open an issue](https://github.com/supergamer92/rec/issues) here. The log is at `%APPDATA%\Rec\rec.log`, and settings are in `%APPDATA%\Rec\config.toml`.

## Building it yourself

You need [Rust](https://rustup.rs) (stable, the MSVC toolchain) and `ffmpeg.exe` 8.0 or newer on your PATH.

```
git clone https://github.com/supergamer92/rec
cd rec
cargo build --release
target\release\rec.exe
```

FFmpeg makes the clips window's thumbnails, trims, Discord copies and smaller clips, and on AMD and Intel cards it records and joins the clips.

| | |
|---|---|
| `cargo test` | The tests. Many need a real screen, a sound device and FFmpeg, and the recorder's need an NVIDIA card |
| `tools\package.ps1` | Builds the installer, `dist\Rec Setup.exe`, with FFmpeg inside |
| `tools\release.ps1` | Publishes the installer as a GitHub release in [rec-releases](https://github.com/supergamer92/rec-releases), which installed copies update from |
| `tools\notices.ps1` | Rewrites `THIRD-PARTY-NOTICES.md` after dependencies change |
| `tools\screenshots.ps1` | Retakes this page's pictures of the clips window, with a made-up library |

See [CONTRIBUTING.md](CONTRIBUTING.md) for how the code is laid out.

## Licence

Rec is released under the [MIT License](LICENSE). It's built with other people's work, listed with their licences in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and in Settings > About > Acknowledgements. The installer includes a build of [FFmpeg](https://ffmpeg.org), which is licensed under the GPL and runs as a separate program.

Rec isn't affiliated with or endorsed by the makers of any game or app named here.
