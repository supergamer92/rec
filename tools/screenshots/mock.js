// A stand-in for Rec's backend, so the clips window (ui/library.html) can be opened
// in a browser and photographed for the README: see tools\screenshots.ps1.
// Everything here is made up: the clips, the PC, the pictures.
(() => {
  const shot = new URLSearchParams(location.search).get('shot') || 'library';
  const random = seed => () => (seed = (seed * 1664525 + 1013904223) >>> 0) / 4294967296;

  // A drawn scene in place of a real thumbnail: a sky, some ridges, a hint of a HUD.
  function picture(seed, hue) {
    const r = random(seed);
    const warm = (hue + 30 + r() * 70) % 360;
    let s = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 180" preserveAspectRatio="xMidYMid slice"><defs>
      <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="hsl(${hue},48%,${13 + r() * 9}%)"/><stop offset=".62" stop-color="hsl(${warm},58%,${32 + r() * 14}%)"/><stop offset="1" stop-color="hsl(${warm},40%,9%)"/></linearGradient>
      <radialGradient id="sun"><stop offset="0" stop-color="hsl(${warm},95%,88%)" stop-opacity=".95"/><stop offset="1" stop-color="hsl(${warm},90%,60%)" stop-opacity="0"/></radialGradient></defs>
      <rect width="320" height="180" fill="url(#sky)"/><circle cx="${70 + r() * 180}" cy="${52 + r() * 36}" r="${46 + r() * 44}" fill="url(#sun)"/>`;
    for (let layer = 0; layer < 3; layer++) {
      const base = 96 + layer * 25;
      let d = `M0 180V${base}`;
      for (let x = 0; x <= 336; x += 14 + r() * 30) d += `L${x.toFixed(0)} ${(base - r() * (36 - layer * 9)).toFixed(0)}`;
      s += `<path d="${d}V180z" fill="hsl(${hue},32%,${17 - layer * 5}%)" opacity="${0.72 + layer * 0.13}"/>`;
    }
    s += `<path d="M160 83v-5M160 97v5M153 90h-5M167 90h5" stroke="#fff" stroke-opacity=".85"/>
      <rect x="10" y="10" width="34" height="34" rx="3" fill="#000" fill-opacity=".35" stroke="#fff" stroke-opacity=".22"/>
      <rect x="12" y="162" width="72" height="5" rx="2.5" fill="#000" fill-opacity=".4"/><rect x="12" y="162" width="${28 + r() * 42}" height="5" rx="2.5" fill="#fff" fill-opacity=".85"/>
      <rect x="282" y="157" width="26" height="10" rx="2" fill="#fff" fill-opacity=".7"/>`;
    for (let i = 0; i < 3; i++) s += `<rect x="${(248 - r() * 18).toFixed(0)}" y="${12 + i * 9}" width="${(48 + r() * 14).toFixed(0)}" height="5" rx="2.5" fill="#fff" fill-opacity="${0.5 - i * 0.13}"/>`;
    return 'data:image/svg+xml,' + encodeURIComponent(s + '</svg>');
  }

  const HOUR = 3600e3;
  const now = Date.now();
  const stamp = ms => {
    const d = new Date(ms), p = n => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}-${p(d.getMinutes())}-${p(d.getSeconds())}`;
  };
  // game, hours ago, seconds long, kill times, starred, kind
  const made = [
    ['Valorant', 0.4, 34, [9, 14.5, 21, 26], true, '4 kills'],
    ['Valorant', 0.9, 30, [], false, ''],
    ['Counter-Strike 2', 1.6, 22, [6.5, 12], false, '2 kills'],
    ['Rainbow Six Siege', 2.2, 41, [11, 19, 30], false, '3 kills'],
    ['Fortnite', 3.1, 30, [], true, ''],
    ['Marvel Rivals', 3.6, 28, [8, 16], false, '2 kills'],
    ['Valorant', 26, 754, [], false, 'recording'],
    ['Counter-Strike 2', 27, 30, [], false, ''],
    ['Deadlock', 28.5, 36, [10, 22], false, '2 kills'],
    ['Fortnite', 30, 30, [], false, ''],
    ['Rainbow Six Siege', 51, 45, [7, 13, 20, 28, 37], true, '5 kills'],
    ['Marvel Rivals', 52, 30, [], false, ''],
    ['Valorant', 53.5, 60, [], false, ''],
    ['Deadlock', 75, 30, [], false, ''],
    ['Counter-Strike 2', 76, 25, [9], false, 'kill'],
    ['Fortnite', 99, 120, [], false, ''],
  ];
  const HUES = { 'Valorant': 350, 'Counter-Strike 2': 28, 'Rainbow Six Siege': 215, 'Fortnite': 265, 'Marvel Rivals': 5, 'Deadlock': 160 };
  const clips = made.map(([game, hoursAgo, duration, kills, starred, kind], i) => {
    const modified = now - hoursAgo * HOUR;
    const name = `${game} ${stamp(modified)}${kind ? ' ' + kind : ''}`;
    return {
      path: `D:\\Clips\\${game}\\${name}.mp4`, name, game, modified, duration, kills, starred,
      size: Math.round(duration * 2.6e6 * (0.8 + (i % 5) * 0.1)), width: 2560, height: 1440,
      key: 'mock' + i, thumb: picture(i * 7919 + 13, HUES[game] + (i % 3) * 8), url: '',
    };
  });

  const config = {
    hotkey: 'F8', clip_seconds: 30, long_hotkey: 'F9', long_clip_seconds: 120, record_hotkey: 'ctrl+F9', record_only_in_games: false,
    clip_height: 0, fps: 60, encoder: 'auto', engine: 'auto', quality: 21, monitor: 0, follow_game: true, draw_mouse: false,
    game_audio: true, game_audio_only: true, game_volume: 1, microphone: true, microphone_device: 'default', microphone_volume: 1,
    separate_audio_tracks: false, audio_offset_ms: 0, output_dir: 'D:\\Clips', folder_per_game: true, storage_limit_gb: 100,
    notification: true, sound: true, sound_volume: 0.7, auto_clip: true, auto_clip_before: 10, auto_clip_after: 4, auto_clip_min_kills: 2,
    segment_seconds: 2, auto_update: true, ffmpeg_path: '',
  };
  const report = `Rec 0.3.0 (installed)
Windows 11 24H2 (build 26100)
Graphics 0: NVIDIA GeForce RTX 3060
Display 1: 2560 x 1440, main
Display 2: 1920 x 1080
Status: Recording · 2560 × 1440 at 60 fps · NVIDIA H.264 · built-in recorder
ffmpeg: %USERPROFILE%\\AppData\\Local\\Rec\\ffmpeg.exe

Settings
hotkey = "F8"
clip_seconds = 30
fps = 60
encoder = "auto"
engine = "auto"
quality = 21
monitor = 0
output_dir = 'D:\\Clips'

Log
[21:14:02] ready. Rec: F8 saves the last 30s
[21:14:02] recording monitor 0 with the built-in engine
[21:31:47] saved D:\\Clips\\Valorant\\Valorant ${stamp(now - 0.4 * HOUR)} 4 kills.mp4 in 0.2s
`;
  const replies = {
    list: () => ({
      clips, icons: {}, root: 'D:\\Clips', hotkey: config.hotkey, clipSeconds: config.clip_seconds, recordHotkey: config.record_hotkey,
      longHotkey: config.long_hotkey, running: shot !== 'stopped', paused: shot === 'paused', recording: null, update: null,
    }),
    settings: () => ({
      config, error: null, autostart: true, hdr: false, mics: ['Microphone (USB Audio Device)', 'Headset Microphone'], onboarded: shot !== 'welcome',
      version: '0.3.0', installed: true, update: null, logDir: '',
      monitors: [{ index: 0, width: 2560, height: 1440, x: 0, y: 0, primary: true }, { index: 1, width: 1920, height: 1080, x: 2560, y: 180, primary: false }],
      usage: { clips: 214, bytes: 38.2 * 2 ** 30, free: 412.6 * 2 ** 30 },
      status: 'Recording · 2560 × 1440 at 60 fps · NVIDIA H.264 · built-in recorder', engine: true,
    }),
    report: () => ({ text: report, copied: true }),
    licenses: () => window.NOTICES || '# Third-party notices\n\n## Rust crates\n\n- **example** 1.0.0: MIT\n',
  };
  window.ipc = {
    postMessage(body) {
      const m = JSON.parse(body);
      const reply = replies[m.cmd];
      setTimeout(() => window.__reply(m.id, reply ? reply(m.args) : null, null), 0);
    },
  };

  // What each picture shows. (These names are the page's own functions.)
  const settingsAt = title => () => {
    openSettings();
    setTimeout(() => {
      const sec = [...document.querySelectorAll('#settings .sec')].find(s => s.querySelector('h3').textContent === title);
      if (sec) document.querySelector('#settings').scrollTop = sec.offsetTop - 70;
    }, 300);
  };
  const scenes = {
    settings: () => openSettings(),
    'settings-capture': settingsAt('Capture'),
    'settings-clips': settingsAt('Clips'),
    'settings-help': settingsAt('Help'),
    shortcuts: () => showShortcuts(),
    credits: () => showCredits(),
    report: () => { openSettings(); setTimeout(() => document.querySelector('[data-act="__report"]').click(), 300); },
  };
  addEventListener('load', () => setTimeout(() => scenes[shot] && scenes[shot](), 300));
})();
