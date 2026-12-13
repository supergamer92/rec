# Changelog

## 0.3.0

**Recording**
- Rec has its own recorder. On NVIDIA cards it records inside its one process instead of running FFmpeg in the background: less processor, about half the memory, and one process instead of four. FFmpeg still records on AMD and Intel cards, and takes over by itself if the recorder can't start. Settings > Capture > Recorder switches back to FFmpeg by hand.
- Clips save in about a fifth of a second (it was one to two seconds): Rec joins its own chunks into the MP4, and the pop-up's thumbnail comes from the recorder's own picture of the screen.
- Fixed choppy recordings: slow sound can no longer hold the picture back.
- Siege kills are no longer counted twice, and sound stays in step after the capture stalls.

**New**
- **Pause Rec** in the tray menu (or `rec.exe --pause`): nothing is recorded until you turn it back on. Starting a recording turns it back on too.
- Settings shows what Rec is doing right now (resolution, frame rate, encoder, which recorder), and the clips window says when Rec is paused.
- **Report a Problem** (Settings > Help) gathers the details a report needs, shows them to you, puts them on the clipboard and opens the report page. Your user folder's name is left out.
- The Monitor setting lists your displays by name and size instead of asking for a number.
- A **Browse** button for where clips are saved, and how much space your clips take and how much is free.
- **Update Automatically** can be turned off.
- Press **?** in the clips window for its keyboard shortcuts.
- Acknowledgements: the software and sounds Rec is built with, and their licences.
- `rec.exe` has its icon and version details in Explorer and Task Manager.

**Clips window**
- A new look, with clearer controls and more readable labels.

## 0.2.0

- Record mode: start and stop a full recording, like OBS.
- Kill clips in Valorant, Marvel Rivals, Fortnite, Deadlock and Counter-Strike 2, next to Rainbow Six Siege.
- Stars, selecting several clips, and kill montages.
- Only While Gaming: recording pauses while no game is running.
- Rec restarts recording by itself after a crash, and saves a recording that a crash interrupted.
- Automatic updates from GitHub Releases, and a smaller installer.

## 0.1.0

- The first version: a replay buffer with a hotkey, game sound and microphone, kill clips in Rainbow Six Siege, and the clips window.
