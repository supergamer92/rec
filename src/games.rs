//! The games Rec clips kills in, and how it spots your kills in each.
//!
//! Siege has its own double-checked detector (`autoclip`, `killfeed`). Counter-Strike
//! 2 tells us itself (`cs2`, Valve's game state integration). The others have no API,
//! so, like Medal, we look at one small part of the screen a few times a second while
//! the game is focused, and every rule here was worked out and checked on real clips:
//! - Valorant: your own kill-feed rows (top right) are the only ones with a gold edge.
//! - Marvel Rivals: your own kill-feed rows are the only ones on a white plate.
//! - Fortnite: "ELIMINATION!" over a pink name plate under the crosshair (a knock
//!   says "KNOCKED!" on a gold one). Read with Windows' text recognition, only
//!   when the pink is there.
//!
//! Looking costs about a millisecond per look; nothing runs when no such game is
//! focused.

use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Title {
    Siege,
    Valorant,
    Rivals,
    Fortnite,
    Cs2,
}

impl Title {
    /// The game behind a focused exe (file name without ".exe").
    pub fn from_exe(stem: &str) -> Option<Title> {
        let s = stem.to_ascii_lowercase();
        Some(match s.as_str() {
            _ if s.starts_with("rainbowsix") => Title::Siege,
            "valorant-win64-shipping" => Title::Valorant,
            "marvel-win64-shipping" | "marvelrivals" => Title::Rivals,
            "fortniteclient-win64-shipping" => Title::Fortnite,
            "cs2" => Title::Cs2,
            _ => return None,
        })
    }

    /// The game called `name()`.
    pub fn from_name(name: &str) -> Option<Title> {
        [Title::Siege, Title::Valorant, Title::Rivals, Title::Fortnite, Title::Cs2].into_iter().find(|t| t.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Title::Siege => "Siege",
            Title::Valorant => "Valorant",
            Title::Rivals => "Marvel Rivals",
            Title::Fortnite => "Fortnite",
            Title::Cs2 => "Counter-Strike 2",
        }
    }

    /// How kills group into one clip: kills further apart than `gap` don't, and a clip
    /// never spans more than `max` from its first kill. Round games use a round;
    /// the others a fight.
    pub fn timing(self) -> (Duration, Duration) {
        let s = Duration::from_secs;
        match self {
            // Round end, operator select and 45 s of prep between rounds; 3 min rounds.
            Title::Siege => (s(90), s(210)),
            // 100 s rounds plus 45 s for the spike; ~40 s from one round's end to the
            // next one's first fight.
            Title::Valorant => (s(40), s(150)),
            // The game says when a round ends (`cs2`); this is the fallback.
            Title::Cs2 => (s(40), s(160)),
            // No rounds: one fight.
            Title::Rivals | Title::Fortnite => (s(20), s(120)),
        }
    }

    /// Its screen watcher (Siege and CS2 have their own ways).
    pub fn watcher(self) -> Option<Box<dyn Watch>> {
        match self {
            Title::Valorant => Some(Box::new(Valorant::default())),
            Title::Rivals => Some(Box::new(Rivals::default())),
            Title::Fortnite => Some(Box::new(Fortnite::default())),
            Title::Siege | Title::Cs2 => None,
        }
    }
}

/// A screen watcher for one game.
pub trait Watch: Send {
    /// The area to watch, for a `w`x`h` game picture: (x, y, width, height), even.
    fn area(&self, w: i32, h: i32) -> (i32, i32, i32, i32);
    /// Looks per second.
    fn fps(&self) -> u32 {
        4
    }
    /// One look at the area (BGRA, `w`x`h`), `t` seconds after watching began;
    /// `game_h` is the game's height in pixels. Returns how many new kills it saw.
    fn look(&mut self, bgra: &[u8], w: usize, h: usize, game_h: f32, t: f32) -> u32;
}

fn even(v: f32) -> i32 {
    (v as i32) / 2 * 2
}

/// The pixel at (x, y) of a BGRA picture `w` wide, as (r, g, b).
#[inline]
fn rgb(bgra: &[u8], w: usize, x: usize, y: usize) -> (i32, i32, i32) {
    let i = (y * w + x) * 4;
    (bgra[i + 2] as i32, bgra[i + 1] as i32, bgra[i] as i32)
}

// ---------------------------------------------------------------------------------
// Valorant

/// Valorant's kill feed: rows stack down from the top right; a new row is added at
/// the bottom and the oldest fade from the top after a few seconds (the rest move
/// up). Rows where you're the killer have a gold edge: a bright yellow left end
/// running the row's height, and a top edge that runs right from it. The victim of
/// your kill is always an enemy, so the row also has their red name box near the
/// right end. Rows are tracked by height, so each counts once.
#[derive(Default)]
pub struct Valorant {
    /// Rows seen: (centre height in game heights, looks since last seen).
    known: Vec<(f32, u32)>,
}

impl Valorant {
    /// One row to the next, in game heights.
    const STEP: f32 = 0.036;

    fn gold((r, g, b): (i32, i32, i32)) -> bool {
        r >= 170 && g >= 190 && b <= 160 && g - b >= 70
    }

    fn edge((r, g, b): (i32, i32, i32)) -> bool {
        // The top edge: yellow on the left, fading to green.
        g >= 160 && r >= 120 && g - b >= 45
    }

    fn red((r, g, b): (i32, i32, i32)) -> bool {
        r >= 170 && r - g >= 90 && r - b >= 60
    }

    /// Your rows in one look: their centre heights, in game heights from the area's top.
    pub fn rows(bgra: &[u8], w: usize, h: usize, game_h: f32) -> Vec<f32> {
        let px = |x: usize, y: usize| rgb(bgra, w, x, y);
        let gold3 = |x: usize, y: usize| Self::gold(px(x, y)) || (x > 0 && Self::gold(px(x - 1, y))) || (x + 1 < w && Self::gold(px(x + 1, y)));
        let (min_run, max_run) = ((0.020 * game_h) as usize, (0.045 * game_h) as usize);
        let span = (0.08 * game_h) as usize;
        let mut found: Vec<f32> = Vec::new();
        // A row's left end is at least a name and a victim's box from the right edge.
        let last_x = w.saturating_sub((0.2 * game_h) as usize);
        for x in 0..last_x {
            let mut y = 0;
            while y < h {
                if !gold3(x, y) {
                    y += 1;
                    continue;
                }
                let y0 = y;
                let mut miss = 0;
                while y < h && miss <= 2 {
                    miss = if gold3(x, y) { 0 } else { miss + 1 };
                    y += 1;
                }
                let y1 = y - miss;
                if !(min_run..=max_run).contains(&(y1 - y0)) {
                    continue;
                }
                let centre = (y0 + y1) as f32 / 2.0 / game_h;
                if found.iter().any(|&c| (c - centre).abs() < 0.024) {
                    continue;
                }
                // The top edge running right from the corner (a pixel of slop).
                let top = (y0.saturating_sub(1)..(y0 + 2).min(h)).any(|ty| {
                    (x..(x + span).min(w)).filter(|&xx| Self::edge(px(xx, ty))).count() as f32 >= span as f32 * 0.8
                });
                if !top {
                    continue;
                }
                // A kill-feed row: the victim's red name box near the right end (on
                // the scanlines above and below the name too: letters break it up).
                let lo = w.saturating_sub((0.22 * game_h) as usize);
                let hi = w.saturating_sub((0.05 * game_h) as usize);
                let inset = ((y1 - y0) / 4).max(1);
                let reds = [y0 + inset, (y0 + y1) / 2, y1 - inset]
                    .into_iter()
                    .map(|yy| (lo..hi).filter(|&xx| Self::red(px(xx, yy))).count())
                    .max()
                    .unwrap_or(0);
                if reds as f32 >= 0.03 * game_h {
                    found.push(centre);
                }
            }
        }
        found.sort_by(f32::total_cmp);
        found
    }

    /// Follows rows from look to look -> how many are new. Rows only move up (by a
    /// row at a time) and go after ~5 s; new ones come in at the bottom, so a row
    /// above one we know isn't new (it's one we lost for a look).
    fn track(&mut self, rows: &[f32]) -> u32 {
        const SLACK: f32 = 0.008;
        let lowest = self.known.iter().map(|k| k.0).fold(f32::MIN, f32::max);
        let mut taken = vec![false; self.known.len()];
        let mut new = 0;
        let mut seen = Vec::new();
        for &y in rows {
            let best = (0..self.known.len())
                .filter(|&i| !taken[i] && self.known[i].0 >= y - SLACK && self.known[i].0 <= y + Self::STEP + SLACK)
                .min_by(|&a, &b| (self.known[a].0 - y).abs().total_cmp(&(self.known[b].0 - y).abs()));
            match best {
                Some(i) => taken[i] = true,
                None if y > lowest - Self::STEP / 2.0 => new += 1,
                None => {}
            }
            seen.push((y, 0));
        }
        for (i, k) in self.known.iter().enumerate() {
            // Briefly hidden (scoreboard, a flash): remember it for 2 s.
            if !taken[i] && k.1 < 8 {
                seen.push((k.0, k.1 + 1));
            }
        }
        self.known = seen;
        new
    }
}

impl Watch for Valorant {
    fn area(&self, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hf = h as f32;
        let x = even(w as f32 - 0.62 * hf).max(0);
        (x, even(0.06 * hf), (w - x) / 2 * 2, even(0.30 * hf))
    }

    fn look(&mut self, bgra: &[u8], w: usize, h: usize, game_h: f32, _t: f32) -> u32 {
        let rows = Self::rows(bgra, w, h, game_h);
        self.track(&rows)
    }
}

// ---------------------------------------------------------------------------------
// Marvel Rivals

/// Marvel Rivals' kill feed: rows enter at the top right and push older ones down;
/// each lasts ~4.5 s. Rows where you're the killer sit on an opaque near-white
/// plate; all others are dark. A plate counts once it's seen in two looks in a row,
/// and plates are tracked by slot (a row's slot only ever grows), so a row hidden by
/// the scoreboard and shown again doesn't count twice.
#[derive(Default)]
pub struct Rivals {
    /// Slots seen in the last look.
    prev: Vec<i32>,
    /// Rows being followed: (slot, first seen, last seen), in seconds.
    tracks: Vec<(i32, f32, f32)>,
}

impl Rivals {
    const SLOT0_TOP: f32 = 0.0347;
    const PITCH: f32 = 0.0347;
    const PLATE_H: f32 = 0.0194;
    const RUN_MIN: f32 = 0.10;
    /// A plate ends this far from the right edge (where the victim's portrait starts).
    const RIGHT: std::ops::RangeInclusive<f32> = 0.030..=0.097;
    /// A row is on screen at most this long; one that vanishes after `EXPIRE` is gone.
    const MAX_AGE: f32 = 5.5;
    const EXPIRE: f32 = 4.0;

    fn white((r, g, b): (i32, i32, i32)) -> bool {
        let lo = r.min(g).min(b);
        lo >= 165 && r.max(g).max(b) - lo <= 50
    }

    /// The longest run of plate white on scanline `y`: (length, first x, last x),
    /// allowing gaps of `gap` pixels.
    fn run(bgra: &[u8], w: usize, y: usize, gap: usize) -> (usize, usize, usize) {
        let (mut best, mut start, mut last) = ((0, 0, 0), None::<usize>, 0usize);
        for x in 0..w {
            if Self::white(rgb(bgra, w, x, y)) {
                if start.is_none() || x - last > gap + 1 {
                    start = Some(x);
                }
                last = x;
                let s = start.unwrap();
                if x - s + 1 > best.0 {
                    best = (x - s + 1, s, x);
                }
            }
        }
        best
    }

    /// Your rows in one look: their plates' top edges, in pixels from the area's top.
    pub fn plates(bgra: &[u8], w: usize, h: usize, game_h: f32) -> Vec<usize> {
        let gap = ((3.0 * game_h / 720.0).round() as usize).max(1);
        let run_min = (Self::RUN_MIN * game_h) as usize;
        let (rmin, rmax) = (w as f32 - Self::RIGHT.end() * game_h, w as f32 - Self::RIGHT.start() * game_h);
        let ph = (Self::PLATE_H * game_h).round() as usize;
        if h < ph + 8 {
            return Vec::new();
        }
        let runs: Vec<(usize, usize, usize)> = (0..h).map(|y| Self::run(bgra, w, y, gap)).collect();
        let ok = |r: (usize, usize, usize)| r.0 >= run_min && (rmin..=rmax).contains(&(r.2 as f32));
        let cover = |y: usize, x0: usize, x1: usize| {
            (x0..=x1).filter(|&x| Self::white(rgb(bgra, w, x, y))).count() as f32 / (x1 + 1 - x0) as f32
        };
        let mut plates = Vec::new();
        let mut y = 3;
        while y + ph + 4 < h {
            let top = runs[y];
            if ok(top) && ok(runs[y + 1]) {
                // The bottom edge (by coverage: descenders break a run).
                let bottom = (ph - 2..ph + 2).filter(|k| y + k < h).any(|k| cover(y + k, top.1, top.2) >= 0.75);
                let above = runs[y - 3].0 < run_min;
                let below = runs[(y + ph + 3).min(h - 1)].0 < run_min;
                // Text on it (not a white wall).
                let text = (y + 4..y + ph.saturating_sub(3)).all(|yy| yy < h) && (y + 4..y + ph.saturating_sub(3)).any(|yy| (runs[yy].0 as f32) < 0.8 * top.0 as f32);
                if bottom && above && below && text {
                    plates.push(y);
                    y += ph + 4;
                    continue;
                }
            }
            y += 1;
        }
        plates
    }

    fn slot(y: usize, game_h: f32) -> i32 {
        ((y as f32 - Self::SLOT0_TOP * game_h) / (Self::PITCH * game_h)).round() as i32
    }

    fn track(&mut self, slots: Vec<i32>, t: f32, fps: f32) -> u32 {
        let confirmed: Vec<i32> = slots.iter().copied().filter(|s| self.prev.contains(s)).collect();
        self.prev = slots;
        self.tracks.retain(|&(_, born, seen)| t - born <= Self::MAX_AGE && (t - born < Self::EXPIRE || t - seen <= 1.5 / fps));
        let mut free: Vec<usize> = (0..self.tracks.len()).collect();
        free.sort_by_key(|&i| -self.tracks[i].0);
        let mut new = 0;
        let mut confirmed = confirmed;
        confirmed.sort_unstable_by(|a, b| b.cmp(a));
        for s in confirmed {
            match free.iter().position(|&i| self.tracks[i].0 <= s) {
                Some(p) => {
                    let i = free.remove(p);
                    self.tracks[i].0 = s;
                    self.tracks[i].2 = t;
                }
                None => {
                    self.tracks.push((s, t, t));
                    new += 1;
                }
            }
        }
        new
    }
}

impl Watch for Rivals {
    fn area(&self, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hf = h as f32;
        let x = even(w as f32 - 0.45 * hf).max(0);
        (x, 0, (w - x) / 2 * 2, even(0.28 * hf))
    }

    fn fps(&self) -> u32 {
        5
    }

    fn look(&mut self, bgra: &[u8], w: usize, h: usize, game_h: f32, t: f32) -> u32 {
        let slots: Vec<i32> = Self::plates(bgra, w, h, game_h).into_iter().map(|y| Self::slot(y, game_h)).collect();
        let fps = self.fps() as f32;
        self.track(slots, t, fps)
    }
}

// ---------------------------------------------------------------------------------
// Fortnite

/// Fortnite says "ELIMINATION!" just under the crosshair for ~2 s when you eliminate
/// someone, above the victim's name on a hot-pink plate ("KNOCKED!" on a gold plate
/// for a knock; your squad's team wipes and assists read differently and sit
/// elsewhere). The pink gates the text recognition, which runs only then.
#[derive(Default)]
pub struct Fortnite {
    reader: Option<Option<crate::killfeed::Reader>>,
    /// When the banner was last seen, and the victim's name on it.
    last: Option<(f32, String)>,
}

// The reader holds a WinRT object that's only used from the watcher's thread.
unsafe impl Send for Fortnite {}

impl Fortnite {
    fn pink((r, g, b): (i32, i32, i32)) -> bool {
        r >= 200 && g <= 110 && (120..=200).contains(&b) && r - g >= 120 && r >= b
    }

    /// How much of the picture is the plate's pink (every other pixel).
    pub fn pink_share(bgra: &[u8], w: usize, h: usize) -> f32 {
        let (mut n, mut all) = (0, 0);
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                all += 1;
                n += Self::pink(rgb(bgra, w, x, y)) as u32;
            }
        }
        n as f32 / all.max(1) as f32
    }

    /// Does `pattern` (one set of allowed characters per position; a leading '?'
    /// makes a position optional) occur in `text` (upper case)?
    fn has(text: &[char], pattern: &[&str]) -> bool {
        fn at(t: &[char], p: &[&str]) -> bool {
            let Some((first, rest)) = p.split_first() else { return true };
            let (opt, set) = match first.strip_prefix('?') {
                Some(s) => (true, s),
                None => (false, *first),
            };
            (t.first().is_some_and(|c| set.contains(*c)) && at(&t[1..], rest)) || (opt && at(t, rest))
        }
        (0..text.len()).any(|i| at(&text[i..], pattern))
    }

    /// "ELIMINATION!" as Windows reads Fortnite's italic heading with the skull on it:
    /// "ELIMINATIO", "EUMI'$TION'", "EUMWTION!", "ar10N!"...
    pub fn is_heading(line: &str) -> bool {
        let t: Vec<char> = line.to_uppercase().chars().collect();
        const I: &str = "IL1";
        [
            &["E", "LU", "?IL1U", "M", "IL1W"][..],
            &["M", I, "N", "A", "T"],
            &["A", "T", I, "O0", "N"],
            &["T", I, "O0", "N", "!"],
            &[I, "O0", "N", "!"],
        ]
        .iter()
        .any(|p| Self::has(&t, p))
    }

    /// Text that means it isn't your elimination (a knock, a team wipe, an assist).
    pub fn is_other(line: &str) -> bool {
        let t = line.to_uppercase();
        ["OCKED", "NOCK", "WIPED", "TEAM", "ASSIST"].iter().any(|w| t.contains(w))
    }

    fn name(line: &str) -> Option<String> {
        let n: String = line.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
        (n.chars().filter(|c| c.is_alphabetic()).count() >= 3 && line.chars().count() <= 24 && !Self::is_heading(line) && !Self::is_other(line)).then_some(n)
    }

    /// How alike two names read (0..1, shared letter pairs), since the same name
    /// reads a little differently from look to look.
    fn alike(a: &str, b: &str) -> f32 {
        let pairs = |s: &str| s.as_bytes().windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>();
        let (pa, mut pb) = (pairs(a), pairs(b));
        if pa.is_empty() || pb.is_empty() {
            return 0.0;
        }
        let total = pa.len() + pb.len();
        let mut shared = 0;
        for p in pa {
            if let Some(i) = pb.iter().position(|q| *q == p) {
                pb.swap_remove(i);
                shared += 1;
            }
        }
        2.0 * shared as f32 / total as f32
    }

    /// Black text on white from the white heading (for a second try).
    fn threshold(bgra: &[u8]) -> Vec<u8> {
        bgra.chunks_exact(4)
            .flat_map(|p| {
                let l = (p[0] as u32 + 5 * p[1] as u32 + 2 * p[2] as u32) / 8;
                let v = if l > 200 { 0 } else { 255 };
                [v, v, v, 255]
            })
            .collect()
    }

    /// What one look's text says: Some(victim) for your elimination.
    pub fn judge(lines: &[String]) -> Option<Option<String>> {
        if lines.iter().any(|l| Self::is_other(l)) || !lines.iter().any(|l| Self::is_heading(l)) {
            return None;
        }
        // The longest: bits of the skull or the heading read as short junk.
        Some(lines.iter().filter_map(|l| Self::name(l)).max_by_key(|n| n.len()))
    }
}

impl Watch for Fortnite {
    fn area(&self, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let hf = h as f32;
        (even(w as f32 / 2.0 - 0.25 * hf).max(0), even(0.64 * hf), even(0.50 * hf), even(0.18 * hf))
    }

    fn look(&mut self, bgra: &[u8], w: usize, h: usize, _game_h: f32, t: f32) -> u32 {
        if Self::pink_share(bgra, w, h) < 0.001 {
            return 0;
        }
        let reader = self.reader.get_or_insert_with(|| {
            crate::killfeed::Reader::new().map_err(|e| crate::log!("auto clip: Fortnite needs text recognition: {e:#}")).ok()
        });
        let Some(reader) = reader else { return 0 };
        let mut lines = reader.read(bgra, w as u32, h as u32).unwrap_or_default();
        if Self::judge(&lines).is_none() {
            lines.extend(reader.read(&Self::threshold(bgra), w as u32, h as u32).unwrap_or_default());
        }
        if cfg!(debug_assertions) && std::env::var_os("REC_DEBUG_FN").is_some() {
            eprintln!("  {t:6.2} {lines:?}");
        }
        let Some(victim) = Self::judge(&lines) else { return 0 };
        // The banner stays ~2 s: it's new after a pause, or with another name on it.
        let new = match (&self.last, &victim) {
            (None, _) => true,
            (Some((at, _)), _) if t - at > 2.5 => true,
            (Some((_, before)), Some(now)) => !before.is_empty() && Self::alike(before, now) < 0.4,
            _ => false,
        };
        let name = victim.or_else(|| self.last.as_ref().map(|l| l.1.clone())).unwrap_or_default();
        self.last = Some((t, name));
        new as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: usize, h: usize, bgr: [u8; 3]) -> Vec<u8> {
        (0..w * h).flat_map(|_| [bgr[0], bgr[1], bgr[2], 255]).collect()
    }
    fn fill(img: &mut [u8], w: usize, (x0, y0, x1, y1): (usize, usize, usize, usize), rgb: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                let i = (y * w + x) * 4;
                img[i..i + 3].copy_from_slice(&[rgb[2], rgb[1], rgb[0]]);
            }
        }
    }

    #[test]
    fn fortnite_reads_eliminations_not_knocks_or_wipes() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // As Windows read them off real clips.
        for h in ["ELIMINATIO", "EUMI'$TION'", "EUMWTION!", "ar10N!", "gumwar10N!", "ELIMINATION!"] {
            assert!(Fortnite::is_heading(h), "{h}");
        }
        assert_eq!(Fortnite::judge(&s(&["ELIMINATION!", "LootTrooper51"])), Some(Some("loottrooper51".into())));
        assert_eq!(Fortnite::judge(&s(&["KNOCKED!", "LootTrooper51"])), None);
        assert_eq!(Fortnite::judge(&s(&["ENEMY TEAM WIPED!"])), None);
        assert_eq!(Fortnite::judge(&s(&["+150 ELIMINATION ASSISTED"])), None);
        assert_eq!(Fortnite::judge(&s(&["Storm shrinking"])), None);
    }

    #[test]
    fn games_are_known_by_their_exe() {
        assert_eq!(Title::from_exe("RainbowSix_Vulkan"), Some(Title::Siege));
        assert_eq!(Title::from_exe("VALORANT-Win64-Shipping"), Some(Title::Valorant));
        assert_eq!(Title::from_exe("Marvel-Win64-Shipping"), Some(Title::Rivals));
        assert_eq!(Title::from_exe("cs2"), Some(Title::Cs2));
        assert_eq!(Title::from_exe("notepad"), None);
    }

    /// A 720p Valorant feed area with one row; `mine`: with the gold edge.
    fn valorant_row(mine: bool, y0: usize) -> (Vec<u8>, usize, usize) {
        let v = Valorant::default();
        let (_, _, w, h) = v.area(1280, 720);
        let (w, h) = (w as usize, h as usize);
        let mut img = canvas(w, h, [40, 30, 60]);
        let (x0, x1) = (200, w - 6);
        // Killer half teal, victim half red, 22 px tall.
        fill(&mut img, w, (x0, y0, x0 + 120, y0 + 22), [110, 200, 160]);
        fill(&mut img, w, (x0 + 120, y0, x1 - 40, y0 + 22), [226, 77, 89]);
        fill(&mut img, w, (x1 - 40, y0, x1, y0 + 22), [60, 60, 120]);
        if mine {
            fill(&mut img, w, (x0, y0, x0 + 2, y0 + 22), [230, 245, 120]); // left edge
            fill(&mut img, w, (x0, y0, x0 + 80, y0 + 1), [225, 235, 140]); // top edge
        }
        (img, w, h)
    }

    #[test]
    fn valorant_counts_your_rows_once() {
        let (img, w, h) = valorant_row(true, 46);
        assert_eq!(Valorant::rows(&img, w, h, 720.0).len(), 1);
        let (other, ..) = valorant_row(false, 46);
        assert!(Valorant::rows(&other, w, h, 720.0).is_empty());

        let mut v = Valorant::default();
        assert_eq!(v.look(&img, w, h, 720.0, 0.0), 1);
        assert_eq!(v.look(&img, w, h, 720.0, 0.25), 0); // the same row
        // The row above went: it moves up a row; still the same kill.
        let (up, ..) = valorant_row(true, 46 - 26);
        assert_eq!(v.look(&up, w, h, 720.0, 0.5), 0);
    }

    #[test]
    fn valorant_ignores_yellow_scenery() {
        let v = Valorant::default();
        let (_, _, w, h) = v.area(1280, 720);
        let (w, h) = (w as usize, h as usize);
        let mut img = canvas(w, h, [40, 30, 60]);
        // A lime wall with an edge, but no kill-feed row around it.
        fill(&mut img, w, (100, 30, 300, 120), [200, 250, 120]);
        assert!(Valorant::rows(&img, w, h, 720.0).is_empty());
    }

    /// A 720p Rivals feed area with white plates in the given slots.
    fn rivals(slots: &[i32]) -> (Vec<u8>, usize, usize) {
        let r = Rivals::default();
        let (_, _, w, h) = r.area(1280, 720);
        let (w, h) = (w as usize, h as usize);
        let mut img = canvas(w, h, [30, 30, 40]);
        for &s in slots {
            let top = (25 + s * 25) as usize;
            let (x0, x1) = (w - 60 - 150, w - 60);
            fill(&mut img, w, (x0, top, x1, top + 15), [215, 218, 228]);
            // Dark letters in the middle.
            fill(&mut img, w, (x0 + 20, top + 5, x0 + 60, top + 10), [20, 20, 30]);
        }
        (img, w, h)
    }

    #[test]
    fn rivals_counts_white_plates_once_each() {
        let mut r = Rivals::default();
        let look = |r: &mut Rivals, slots: &[i32], t: f32| {
            let (img, w, h) = rivals(slots);
            r.look(&img, w, h, 720.0, t)
        };
        assert_eq!(look(&mut r, &[0], 0.0), 0); // needs two looks
        assert_eq!(look(&mut r, &[0], 0.2), 1);
        assert_eq!(look(&mut r, &[0], 0.4), 0);
        // Another kill pushes it down a slot: one new.
        assert_eq!(look(&mut r, &[0, 1], 0.6), 0);
        assert_eq!(look(&mut r, &[0, 1], 0.8), 1);
        // Hidden by the scoreboard, then back: not counted again.
        assert_eq!(look(&mut r, &[], 1.0), 0);
        assert_eq!(look(&mut r, &[0, 1], 1.4), 0);
        assert_eq!(look(&mut r, &[0, 1], 1.6), 0);
        // A white wall without text isn't a plate.
        let (_, _, w, h) = Rivals::default().area(1280, 720);
        let (w, h) = (w as usize, h as usize);
        let mut img = canvas(w, h, [30, 30, 40]);
        fill(&mut img, w, (w - 210, 25, w - 60, 40), [215, 218, 228]);
        assert!(Rivals::plates(&img, w, h, 720.0).is_empty());
    }
}

/// Debug: runs a recorded video through a game's watcher as live play would (the
/// same area, rate and rules) and returns the kill times, in seconds.
#[cfg(debug_assertions)]
pub fn simulate_file(ffmpeg: &std::path::Path, title: Title, video: &std::path::Path) -> anyhow::Result<Vec<f32>> {
    use std::io::Read;
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut watch = title.watcher().ok_or_else(|| anyhow::anyhow!("{} has no screen watcher", title.name()))?;
    let probe = std::process::Command::new(ffmpeg.with_file_name("ffprobe.exe"))
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"])
        .arg(video)
        .output()?;
    let dims = String::from_utf8_lossy(&probe.stdout);
    let mut it = dims.trim().split(',').map(|v| v.parse::<i32>().unwrap_or(0));
    let (vw, vh) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    anyhow::ensure!(vw > 0 && vh > 0, "couldn't read the video size");
    let (x, y, w, h) = watch.area(vw, vh);
    let fps = watch.fps();
    // REC_SIM_UPSCALE: look at a 720p clip as if it were 1440p (text recognition).
    let k = if std::env::var_os("REC_SIM_UPSCALE").is_some() { 1440 / vh.max(1) } else { 1 }.max(1);
    let (sw, sh, game_h) = (w * k, h * k, (vh * k) as f32);
    let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video)
        .args(["-vf", &format!("fps={fps},crop={w}:{h}:{x}:{y},scale={sw}:{sh}:flags=bicubic"), "-pix_fmt", "bgra", "-f", "rawvideo", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    let mut frame = vec![0u8; (sw * sh * 4) as usize];
    let (mut i, mut kills) = (0u32, Vec::new());
    while out.read_exact(&mut frame).is_ok() {
        let t = i as f32 / fps as f32;
        for _ in 0..watch.look(&frame, sw as usize, sh as usize, game_h, t) {
            kills.push(t);
        }
        i += 1;
    }
    let _ = child.wait();
    Ok(kills)
}
