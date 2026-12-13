# Working on Rec

## What matters

Rec runs next to a game, so **being light comes first**. A change that makes Rec use more processor, memory or graphics memory while it records needs a very good reason, and a measurement. The README's table shows the numbers to beat.

Rec must never get in the way of the game: it doesn't take focus, flash a window, or put anything on screen except its pop-up.

## Building and testing

You need [Rust](https://rustup.rs) (stable, MSVC) and `ffmpeg.exe` 8.0 or newer on your PATH.

```
cargo build
cargo test
```

Many tests use a real screen, a sound device and FFmpeg, and the recorder's use an NVIDIA card, so run them on your own PC: GitHub's build machines have none of those, and the checks there only build Rec and run the tests that need nothing.

Debug builds have a few extra switches for checking things without showing anything on screen:

| | |
|---|---|
| `rec.exe --render-tray <folder>` | Draws the tray menu in each of its states into BMP files |
| `rec.exe --render-toasts <folder>` | Draws each pop-up into BMP files |
| `rec.exe --engine-test <folder> [seconds]` | Records the screen with Rec's own recorder into that folder |
| `tools\screenshots.ps1` | Opens the clips window in a browser without a window, with a made-up library, and takes pictures of it |

Don't pass a switch to a release build to see whether it exists: a switch `rec.exe` doesn't know starts the whole app.

## Where things are

- `src/main.rs`: the tray icon, hotkeys and the message loop.
- `src/engine/`: Rec's own recorder. `capture.rs` (Windows.Graphics.Capture), `nvenc.rs` (NVIDIA's encoder, called directly), `aac.rs` (Windows' AAC encoder), `ts.rs` (writes the chunks), `join.rs` (chunks to MP4, for saving), `tap.rs` (screen areas for the kill detectors and the pop-up's thumbnail), `mod.rs` (the timeline: which frame goes where, chunks, pausing).
- `src/recorder.rs`: starts and watches whichever is recording (the recorder above or FFmpeg), and picks the encoder.
- `src/buffer.rs`: the rolling buffer of chunks, saving clips, record mode.
- `src/audio.rs`, `src/procaudio.rs`, `src/monitor.rs`: game sound, the microphone, the mixer, Hear My Mic.
- `src/autoclip.rs`, `src/games.rs`, `src/killfeed.rs`, `src/cs2.rs`: kill clips, and how each game's kills are spotted.
- `src/markers.rs`: kill markers and stars.
- `src/clips.rs`, `src/library.rs`, `ui/library.html`: the clips window. It's a separate process (`rec.exe --library`) drawn by WebView2; the page and `library.rs` talk through `call(command, arguments)`.
- `src/traymenu.rs`, `src/overlay.rs`, `src/logo.rs`: the tray menu, the pop-up and the mark, all drawn by Rec itself.
- `src/diag.rs`: what Rec is doing right now, and the details for a problem report.
- `src/install.rs`, `src/update.rs`: the installer, the uninstaller and updates.
- `build.rs`: puts the icon, version details and manifest into `rec.exe`.

## Before you send a change

- `cargo test` passes on your PC.
- If you changed what's drawn (the tray menu, a pop-up, the clips window), look at it with the switches above.
- If you added or updated a dependency, run `tools\notices.ps1` so `THIRD-PARTY-NOTICES.md` matches.
- Say what you tested and how. If something couldn't be tested (a game you don't own, a card you don't have), say that too.

## Making a release

1. Raise `version` in `Cargo.toml` and add the version to `CHANGELOG.md`.
2. `tools\release.ps1 -Notes "What's new"` builds the installer and publishes it as a GitHub release in `supergamer92/rec-releases`, the installers-only repo. Installed copies pick it up within a few hours.
3. Tag the commit it was built from (`git tag v0.3.0`, `git push --tags`).
