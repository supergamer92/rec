//! Kill detection from Siege's score feed. Every kill you get adds a "+100 / Kill"
//! entry to the score popups on the right of the screen (assists, spots and bonuses
//! read differently), and it stays a few seconds, so a few looks per second can't miss
//! it the way a 100 ms crosshair flash can. We read that small area with Windows' own
//! text recognition and count new "Kill" lines; two kills stack as two lines.

use anyhow::{Context, Result};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

/// Looks per second at the score feed.
pub const RATE: u32 = 4;

/// The score-feed area for a `w`x`h` game picture: right of the crosshair, below the
/// kill feed. Siege lays its HUD out from the screen height around the centre, so
/// this holds for any 16:9 or wider resolution. Returns (x, y, width, height), even.
pub fn region(w: i32, h: i32) -> (i32, i32, i32, i32) {
    let hf = h as f32;
    let even = |v: f32| (v as i32) / 2 * 2;
    let x = even(w as f32 / 2.0 + 0.40 * hf);
    let y = even(0.44 * hf);
    let rw = even(0.29 * hf).min((w - x) / 2 * 2);
    let rh = even(0.27 * hf);
    (x, y, rw, rh)
}

pub struct Reader {
    engine: OcrEngine,
}

impl Reader {
    /// Needs COM/WinRT initialised on this thread (MTA).
    pub fn new() -> Result<Reader> {
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().context("Windows text recognition isn't available")?;
        Ok(Reader { engine })
    }

    /// Reads one picture (BGRA) of the feed.
    pub fn look(&self, bgra: &[u8], w: u32, h: u32) -> Result<Look> {
        let clean = ink_local(bgra, w as usize, h as usize);
        let lines = self.recognize(&clean, w, h)?;
        let ink = clean.chunks_exact(4).map(|p| 255 - p[0]).collect();
        Ok(Look { lines, ink, w: w as usize, h: h as usize })
    }

    /// The text lines in a picture (BGRA), as it is.
    pub fn read(&self, bgra: &[u8], w: u32, h: u32) -> Result<Vec<String>> {
        Ok(self.recognize(bgra, w, h)?.into_iter().map(|l| l.text).collect())
    }

    fn recognize(&self, clean: &[u8], w: u32, h: u32) -> Result<Vec<Line>> {
        let writer = DataWriter::new()?;
        writer.WriteBytes(clean)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w as i32, h as i32)?;
        let result = self.engine.RecognizeAsync(&bitmap)?.join()?;
        let mut lines = Vec::new();
        for line in result.Lines()? {
            let text = line.Text()?.to_string_lossy();
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, 0f32, 0f32);
            for word in &line.Words()? {
                let r = word.BoundingRect()?;
                x0 = x0.min(r.X);
                y0 = y0.min(r.Y);
                x1 = x1.max(r.X + r.Width);
                y1 = y1.max(r.Y + r.Height);
            }
            if x1 > x0 {
                lines.push(Line { text, x0, y0, x1, y1 });
            }
        }
        Ok(lines)
    }
}

/// A text line, with its box in pixels.
#[derive(Clone, Debug)]
pub struct Line {
    pub text: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// What one look at the feed found: the text, and the cleaned-up picture (0 = page,
/// 255 = ink) for measuring what couldn't be read.
pub struct Look {
    pub lines: Vec<Line>,
    ink: Vec<u8>,
    w: usize,
    h: usize,
}

impl Look {
    fn y(&self, l: &Line) -> f32 {
        (l.y0 + l.y1) / 2.0 / self.h as f32
    }

    /// Width of the label under a "+100", as a multiple of the "+100"'s width,
    /// measured from the pixels, so it works when the word itself can't be read.
    /// Labels are right-aligned under the number: "Kill" is narrower than "+100",
    /// "Round Win", "Defuser Planted", "Enemy Identified" are far wider.
    pub fn label_width(&self, score: &Line) -> Option<f32> {
        let sh = (score.y1 - score.y0).max(4.0);
        let sw = (score.x1 - score.x0).max(4.0);
        let top = (score.y1 + 0.15 * sh) as usize;
        let bottom = ((score.y1 + 1.25 * sh) as usize).min(self.h);
        let right = ((score.x1 + 0.4 * sh) as usize).min(self.w);
        let left = (score.x1 - 5.0 * sw).max(0.0) as usize;
        if top >= bottom || left >= right {
            return None;
        }
        let col = |x: usize| (top..bottom).filter(|&y| self.ink[y * self.w + x] > 140).count() >= 2;
        // The label's right end sits under the number's right end.
        let start = (score.x1 - 0.6 * sh).max(0.0) as usize;
        let end = (start..right).rev().find(|&x| col(x))?;
        let max_gap = (0.7 * sh) as usize;
        let (mut x, mut first, mut gap) = (end, end, 0);
        while x > left {
            x -= 1;
            if col(x) {
                first = x;
                gap = 0;
            } else {
                gap += 1;
                if gap > max_gap {
                    break;
                }
            }
        }
        Some((end - first + 1) as f32 / sw)
    }
}

/// The feed's text is white over the game. Turn it into dark text on a plain light
/// page, which is what text recognition reads best, by local contrast: a pixel is
/// ink when it's bright and clearly brighter than
/// the area around it (about one text height). Works on light walls, where white
/// text is only a little brighter than what's behind it, and over the feed's tinted
/// bars, where a fixed "near-white" test fails.
fn ink_local(bgra: &[u8], w: usize, h: usize) -> Vec<u8> {
    let luma: Vec<i32> = bgra.chunks_exact(4).map(|p| (p[0] as i32 + 5 * p[1] as i32 + 2 * p[2] as i32) / 8).collect();
    // Integral image for box means.
    let mut sum = vec![0i64; (w + 1) * (h + 1)];
    for y in 0..h {
        let mut row = 0i64;
        for x in 0..w {
            row += luma[y * w + x] as i64;
            sum[(y + 1) * (w + 1) + x + 1] = sum[y * (w + 1) + x + 1] + row;
        }
    }
    let r = (h / 24).max(4);
    let mut out = vec![255u8; bgra.len()];
    for y in 0..h {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
        for x in 0..w {
            let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(w));
            let n = ((y1 - y0) * (x1 - x0)) as i64;
            let total = sum[y1 * (w + 1) + x1] - sum[y0 * (w + 1) + x1] - sum[y1 * (w + 1) + x0] + sum[y0 * (w + 1) + x0];
            let l = luma[y * w + x];
            let lift = l - (total / n) as i32;
            let ink = if l < 130 { 0 } else { ((lift - 14) * 6).clamp(0, 255) };
            let g = (255 - ink) as u8;
            let o = &mut out[(y * w + x) * 4..][..4];
            o[0] = g;
            o[1] = g;
            o[2] = g;
        }
    }
    out
}

/// "Kill" as OCR may read it from small game text: "Kill", "KiIl", "Kil1", "K!ll".
/// Only a line that is just that word (or "+100 Kill"), so "Kill Assist" and the
/// like don't count.
pub fn is_kill_line(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| w.chars().filter(|c| c.is_alphanumeric() || "|!".contains(*c)).collect::<String>().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let kill = |w: &str| {
        let mut c = w.chars();
        c.next() == Some('k') && (3..=5).contains(&w.len()) && c.all(|ch| "il1|!t".contains(ch))
    };
    match words.as_slice() {
        [w] => kill(w),
        [n, w] => n.trim_start_matches('+').chars().all(|c| c.is_ascii_digit()) && kill(w),
        _ => false,
    }
}

/// The "Round Win" label (the round is over and your team won it).
pub fn is_round_win(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("round") || t.split(|c: char| !c.is_alphabetic()).any(|w| w == "win")
}

/// The "+100" above "Kill" (a kill's score; spots, assists and bonuses are other
/// numbers). Its plus sign often reads as "." or "*", and a stray mark can stick on.
/// "-100" is a team kill's.
pub fn is_kill_score(text: &str) -> bool {
    let t = text.trim();
    if t.contains(char::is_alphabetic) || t.starts_with(['-', '\u{2212}', '\u{2013}']) {
        return false;
    }
    let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
    digits == "100" || (t.contains("+100") && digits.len() <= 4)
}

/// A team kill's "-100".
fn is_team_kill_score(text: &str) -> bool {
    let t = text.trim();
    t.starts_with(['-', '\u{2212}', '\u{2013}']) && t.chars().filter(|c| c.is_ascii_digit()).collect::<String>() == "100"
}

/// One entry of the score feed as read in one look: where its "+100" line is, and
/// which of its parts were read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Seen {
    pub y: f32,
    /// "+100" read.
    pub score: bool,
    /// "Kill" read under it.
    pub word: bool,
    /// Something else read under it ("Round Win", "Enemy Identified", ...).
    pub other: bool,
    /// The label under it is "Kill"-sized / clearly longer (measured, not read).
    pub short: bool,
    pub long: bool,
}

/// "+100" line to the label under it, as a share of the region height.
const GAP: f32 = 0.06;

/// Label width (in "+100" widths) that looks like "Kill", and from which on it's
/// some longer label.
const SHORT: std::ops::RangeInclusive<f32> = 0.30..=0.60;
const LONG: f32 = 0.65;

/// Groups one look's text lines into feed entries.
pub fn entries(look: &Look) -> Vec<Seen> {
    let mut out: Vec<Seen> = Vec::new();
    for l in &look.lines {
        let y = look.y(l);
        if is_kill_score(&l.text) && !out.iter().any(|o| (o.y - y).abs() < 0.04) {
            let w = look.label_width(l);
            let short = w.is_some_and(|w| SHORT.contains(&w));
            let long = w.is_some_and(|w| w >= LONG);
            out.push(Seen { y, score: true, short, long, ..Default::default() });
        } else if is_team_kill_score(&l.text) && !out.iter().any(|o| (o.y - y).abs() < 0.04) {
            // A team kill's entry: never a kill, but it's what the marker and the
            // kill-feed row at that moment were about.
            out.push(Seen { y, other: true, ..Default::default() });
        }
    }
    for l in &look.lines {
        let at = look.y(l) - GAP;
        let word = is_kill_line(&l.text);
        let other = !word && l.text.chars().filter(|c| c.is_alphabetic()).count() >= 4;
        if !word && !other {
            continue;
        }
        match out.iter_mut().find(|o| (o.y - at).abs() < 0.04) {
            Some(o) => {
                o.word |= word;
                o.other |= other;
            }
            // A lone "Kill" stands for its entry; a lone other label is no kill entry.
            None if word && whole_label(look, l) => out.push(Seen { y: at, word: true, ..Default::default() }),
            None => {}
        }
    }
    out
}

/// Is `l` a whole label, not the end of a longer one read in pieces? "Adrenal
/// Surge Kill +10" can come out as "Ad" and "Kill," on one row: that "Kill" isn't
/// a kill entry's. A label is alone on its row and, like every line in the feed,
/// ends at the feed's right edge (where the numbers end).
fn whole_label(look: &Look, l: &Line) -> bool {
    let lh = (l.y1 - l.y0).max(4.0);
    let same_row = |o: &Line| ((o.y0 + o.y1) - (l.y0 + l.y1)).abs() / 2.0 < 0.6 * lh;
    if look.lines.iter().any(|o| !std::ptr::eq(o, l) && same_row(o)) {
        return false;
    }
    let edge = look.lines.iter().filter(|o| o.text.contains(|c: char| c.is_ascii_digit())).map(|o| o.x1).fold(f32::MIN, f32::max);
    edge == f32::MIN || l.x1 >= edge - 0.8 * lh
}

impl Entry {
    fn describe(&self) -> String {
        format!(
            "{:6.2}s {}{}{}[short {} long {}] {}{}{}",
            self.born,
            if self.score { "+100 " } else { "" },
            if self.word { "Kill " } else { "" },
            if self.other { "other-label " } else { "" },
            self.short,
            self.long,
            self.marker.map(|m| format!("marker@{m:.1} ")).unwrap_or_default(),
            self.row.map(|m| format!("killfeed@{m:.1} ")).unwrap_or_default(),
            if self.counted { "=> KILL" } else { "-> ignored" }
        )
    }
}

struct Entry {
    y: f32,
    missed: u32,
    /// When it showed up (seconds).
    born: f32,
    /// First seen at the bottom of the feed, where new entries come in. One found
    /// higher up is an old entry we lost track of: never counted again.
    fresh: bool,
    score: bool,
    word: bool,
    other: bool,
    /// Looks in which the label measured "Kill"-sized / longer.
    short: u32,
    long: u32,
    marker: Option<f32>,
    /// A kill-feed row with you as the killer.
    row: Option<f32>,
    counted: bool,
}

/// Turns looks at the score feed, crosshair kill-marker flashes and your kill-feed
/// rows into kills.
///
/// Double check: a kill needs two independent signs to agree, out of: the "+100" in
/// the score feed, the "Kill" under it (read, or measured "Kill"-sized), the red
/// marker on the crosshair, and a new kill-feed row with you as the killer. So a
/// "+100 Round Win", a misread "+100", or a red muzzle flash never makes a clip.
///
/// Entries only move up the feed (newer ones push in below) and fade after ~5 s.
/// One the reader loses for a while isn't forgotten during that time.
#[derive(Default)]
pub struct Tracker {
    entries: Vec<Entry>,
    /// Crosshair marker flashes not yet matched to an entry (seconds).
    markers: Vec<f32>,
    /// Your kill-feed rows not yet matched to an entry (seconds).
    rows: Vec<f32>,
    /// Debug: every new entry that has left the feed, as "time: signs".
    #[cfg(debug_assertions)]
    pub history: Vec<String>,
}

impl Tracker {
    /// The red marker flashed on the crosshair at `t`.
    pub fn marker(&mut self, t: f32) {
        if self.markers.last().is_none_or(|&m| t - m > 0.25) {
            self.markers.push(t);
        }
    }

    /// A new kill-feed row with you as the killer appeared at `t`.
    pub fn row(&mut self, t: f32) {
        self.rows.push(t);
    }

    /// One look at the feed at time `t` -> times of newly confirmed kills.
    #[cfg(any(test, debug_assertions))]
    pub fn feed(&mut self, t: f32, seen: Vec<Seen>) -> Vec<f32> {
        self.feed_detailed(t, seen).into_iter().map(|k| k.0).collect()
    }

    /// Like `feed`, with what confirmed each kill (for the log).
    pub fn feed_detailed(&mut self, t: f32, mut seen: Vec<Seen>) -> Vec<(f32, String)> {
        const SLACK: f32 = 0.09; // reading jitter
        const RISE: f32 = 0.45; // how far an entry can move up between looks
        const BOTTOM: f32 = 0.27; // new entries come in at or below this
        const KEEP: u32 = 4; // looks an unseen entry is remembered...
        const LIFE: f32 = 5.0; // ...or until it would have faded anyway
        const SETTLE: f32 = 0.5; // let an entry's label be read before judging it
        // What an entry says is read in its first moments. Later, entries move up as
        // new ones come in and the reader can pair a look with the wrong one, so what
        // it reads then doesn't change what an entry is.
        const EVIDENCE: f32 = 1.5;
        seen.sort_by(|a, b| a.y.total_cmp(&b.y));
        self.entries.sort_by(|a, b| a.y.total_cmp(&b.y));
        let mut used = vec![false; self.entries.len()];
        let mut fresh_ones = Vec::new();
        for s in &seen {
            let m = self.entries.iter().enumerate().position(|(i, e)| {
                !used[i] && e.y >= s.y - SLACK && e.y <= s.y + RISE * (e.missed + 1) as f32
            });
            match m {
                Some(i) => {
                    used[i] = true;
                    let e = &mut self.entries[i];
                    e.y = s.y;
                    e.missed = 0;
                    if t - e.born > EVIDENCE {
                        continue;
                    }
                    e.score |= s.score;
                    e.word |= s.word;
                    e.other |= s.other;
                    e.short += s.short as u32;
                    e.long += s.long as u32;
                }
                None => fresh_ones.push(Entry {
                    y: s.y,
                    missed: 0,
                    born: t,
                    fresh: false, // decided below
                    score: s.score,
                    word: s.word,
                    other: s.other,
                    short: s.short as u32,
                    long: s.long as u32,
                    marker: None,
                    row: None,
                    counted: false,
                }),
            }
        }
        // New entries come in at the bottom, so several that arrived since the last
        // look stack upwards from there (a kill and "+100 Round Win" together). A new
        // one is fresh if it's at the bottom, or right above another fresh one with no
        // entry we already know in between.
        fresh_ones.sort_by(|a, b| b.y.total_cmp(&a.y));
        let mut below: Option<f32> = None;
        for f in &mut fresh_ones {
            let chained = below.is_some_and(|b| !self.entries.iter().any(|e| e.missed == 0 && e.y > f.y && e.y < b));
            f.fresh = f.y >= BOTTOM || chained;
            if f.fresh {
                below = Some(f.y);
            }
        }
        for (i, e) in self.entries.iter_mut().enumerate() {
            if !used[i] {
                e.missed += 1;
            }
        }
        #[cfg(debug_assertions)]
        for e in self.entries.iter().filter(|e| e.missed > KEEP && t - e.born >= LIFE && e.fresh) {
            self.history.push(e.describe());
        }
        self.entries.retain(|e| e.missed <= KEEP || t - e.born < LIFE);
        self.entries.extend(fresh_ones);

        // The marker flashes as the kill lands; the feed entry and kill-feed row show
        // up within about a second. Oldest entries first: when a kill and "+100 Round
        // Win" come in together, the kill is the upper one.
        self.markers.retain(|&m| t - m < 4.0);
        self.rows.retain(|&r| t - r < 4.0);
        let mut kills = Vec::new();
        let mut order: Vec<usize> = (0..self.entries.len()).filter(|&i| self.entries[i].fresh && !self.entries[i].counted).collect();
        order.sort_by(|&a, &b| self.entries[a].y.total_cmp(&self.entries[b].y));
        for i in order {
            let e = &mut self.entries[i];
            if t - e.born < SETTLE {
                continue;
            }
            // Read as some other label: never a kill. Measured longer than "Kill": only
            // if it also measured "Kill"-sized now and then (wall art behind can throw
            // the measure; "Round Win" is twice as long and never does) and the kill
            // feed vouches for it.
            let read_other = e.other && !e.word;
            // The measure is for labels that couldn't be read. A line under the label
            // ("Covered by H.U.L.L Shield +5") can make a "Kill" measure long, so a
            // "Kill" that was read stands.
            let measured_other = !e.word && e.long >= 2 && e.long > e.short;
            if e.marker.is_none() && !read_other {
                if let Some(k) = self.markers.iter().position(|&m| m >= e.born - 2.5 && m <= e.born + 0.5) {
                    e.marker = Some(self.markers.remove(k));
                }
            }
            if e.row.is_none() && !read_other {
                if let Some(k) = self.rows.iter().position(|&r| r >= e.born - 2.0 && r <= e.born + 1.5) {
                    e.row = Some(self.rows.remove(k));
                }
            }
            let label = e.word || (e.short >= 2 && e.short > e.long);
            let signs = e.score as u32 + label as u32 + e.marker.is_some() as u32 + e.row.is_some() as u32;
            // Measured long and not read: "+100 Round Win" with a teammate's last kill
            // in the kill feed looks like this too, so it takes the feed row and
            // your own marker (or the label measuring "Kill"-sized now and then).
            if signs >= 2 && !read_other && (!measured_other || (e.row.is_some() && (e.short >= 2 || e.marker.is_some()))) {
                e.counted = true;
                kills.push((e.marker.or(e.row).unwrap_or(e.born), e.describe()));
            }
        }
        // The score feed missed it entirely: the marker and a kill-feed row agree. Only
        // then: a row can be a teammate's kill, so when the feed has an entry around
        // that marker, it's that entry's (a teammate's row a second before yours
        // would otherwise make your kill count twice).
        while let Some(ri) = self.rows.iter().position(|&r| t - r >= 2.0) {
            let r = self.rows.remove(ri);
            let feed_has_it = |m: f32| self.entries.iter().any(|e| e.fresh && e.born >= m - 1.0 && e.born <= m + 2.5);
            if let Some(mi) = self.markers.iter().position(|&m| (m - r).abs() <= 1.5 && !feed_has_it(m)) {
                let m = self.markers.remove(mi);
                kills.push((m, format!("{m:6.2}s marker + killfeed@{r:.1} => KILL")));
            }
        }
        kills
    }
}

/// How far right of the game's centre kill-feed rows end, in game heights.
pub const ROW_END: f32 = 0.645;

/// The kill feed's right end, where each row's victim sits, for a `w`x`h` game
/// picture, like `region`. Rows are right-aligned and stack up from about 0.32 h.
pub fn feed_region(w: i32, h: i32) -> (i32, i32, i32, i32) {
    let hf = h as f32;
    let even = |v: f32| (v as i32) / 2 * 2;
    let x = even(w as f32 / 2.0 + 0.36 * hf);
    let y = even(0.18 * hf);
    let rw = even(0.36 * hf).min((w - x) / 2 * 2);
    let rh = even(0.26 * hf);
    (x, y, rw, rh)
}

/// Kill-feed rows whose victim is an enemy (a red name box at the row's right end),
/// as (centre height, box width) in game heights, from the top of the picture. `h` is
/// the game's height in this picture's pixels. Found by shape, not by reading: a
/// solid red bar about a row tall, with no red just above or below it (so red walls
/// and blood don't count), with light letters in it, ending where rows end (`end`,
/// in this picture's pixels: `ROW_END` right of the game's centre), and no teammate
/// (teal) box to its right.
pub fn enemy_rows(bgra: &[u8], w: usize, rows: usize, h: f32, end: f32) -> Vec<(f32, f32)> {
    let red = |p: &[u8]| {
        let (b, g, r) = (p[0] as u32, p[1] as u32, p[2] as u32);
        // Siege's crimson (blue at least green), not orange-brown brick or wood.
        r >= 70 && r * 10 >= g * 28 && r * 10 >= b * 22 && b + 6 >= g
    };
    let teal = |p: &[u8]| {
        let (b, g, r) = (p[0] as u32, p[1] as u32, p[2] as u32);
        g >= 50 && b >= 55 && g * 10 >= r * 15 && b * 10 >= r * 16
    };
    let px = |x: usize, y: usize| &bgra[(y * w + x) * 4..][..4];
    // Red per scanline; a name box makes a band of scanlines with plenty of it.
    let count: Vec<usize> = (0..rows).map(|y| (0..w).filter(|&x| red(px(x, y))).count()).collect();
    let enough = (0.010 * h) as usize;
    let mut found: Vec<(f32, f32)> = Vec::new();
    let mut y = 0;
    while y < rows {
        if count[y] < enough {
            y += 1;
            continue;
        }
        // Through the scanlines where the name's letters thin the red out.
        let bridge = (0.004 * h) as usize + 1;
        let y0 = y;
        let mut y1 = y;
        while y < rows && y - y1 <= bridge {
            if count[y] >= enough {
                y1 = y + 1;
            }
            y += 1;
        }
        y = y1;
        let bh = (y1 - y0) as f32 / h;
        if !(0.008..=0.024).contains(&bh) {
            continue;
        }
        // Clear edges: a box, not a patch of red wall.
        let peak = count[y0..y1].iter().copied().max().unwrap_or(0);
        let edge = |yy: Option<usize>| yy.filter(|&v| v < rows).map_or(peak, |v| count[v]);
        if edge(y0.checked_sub(2)) * 4 > peak || edge(Some(y1 + 1)) * 4 > peak {
            continue;
        }
        // The box: where the band's middle scanlines are red.
        let mid = (y0 + y1) / 2;
        // The box at the row's end: red columns near `end`, walking left through
        // the gaps between letters.
        let col = |x: usize| (y0 + 1..(y1 - 1).max(y0 + 2)).any(|yy| yy < rows && red(px(x, yy)));
        let lo = (end - 0.02 * h).max(0.0) as usize;
        let hi = ((end + 0.02 * h) as usize).min(w);
        let Some(x1) = (lo..hi).rev().find(|&x| col(x)) else { continue };
        let gap = (0.008 * h) as usize + 1;
        let mut x0 = x1;
        let mut x = x1;
        while x > 0 && x1 - x < (0.30 * h) as usize {
            x -= 1;
            if col(x) {
                x0 = x;
            } else if x0 - x > gap {
                break;
            }
        }
        let bw = (x1 + 1 - x0) as f32 / h;
        if bw < 0.010 || !(0.012..=0.022).contains(&bh) {
            continue;
        }
        // Light letters inside (a name or icon), as wall paint has none.
        let (mut lit, mut all) = (0, 0);
        for yy in y0..y1 {
            for x in x0..=x1 {
                let p = px(x, yy);
                all += 1;
                if (p[0] as u32 + 5 * p[1] as u32 + 2 * p[2] as u32) / 8 > 150 {
                    lit += 1;
                }
            }
        }
        let lit = lit as f32 / all.max(1) as f32;
        if lit < 0.08 {
            continue;
        }
        // Teammate box further right on the row: the red one is the killer.
        let right = (x1 + 1..w).filter(|&x| teal(px(x, mid))).count() as f32 / h;
        if cfg!(debug_assertions) && std::env::var_os("REC_ROWS_DEBUG").is_some() {
            eprintln!("      cand y{:.3} h{bh:.4} w{bw:.3} end {:+.3} lit {lit:.2} teal-right {right:.3}", (y0 + y1) as f32 / 2.0 / h + 0.18, (x1 as f32 - end) / h);
        }
        if right > 0.012 {
            continue;
        }
        found.push(((y0 + y1) as f32 / 2.0 / h, bw));
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found
}

/// Follows enemy rows in the kill feed and reports new ones. Rows only move up (a new
/// one pushes in at the bottom, one row height below) and fade after ~5 s; the width
/// of the name box tells rows in the same slot apart.
#[derive(Default)]
pub struct Rows {
    /// (centre height, box width), and looks since each was last seen.
    known: Vec<(f32, f32, u32)>,
}

impl Rows {
    pub const STEP: f32 = 0.024; // one row, in game heights

    /// One look (`enemy_rows`) -> how many rows are new.
    pub fn look(&mut self, rows: &[(f32, f32)]) -> usize {
        const SLACK: f32 = 0.006;
        const WIDTH: f32 = 0.016;
        let mut taken = vec![false; self.known.len()];
        let mut new = 0;
        let mut seen = Vec::new();
        for &(y, bw) in rows {
            // The same box, at this height or up to one row below.
            let best = (0..self.known.len())
                .filter(|&i| {
                    let k = self.known[i];
                    !taken[i] && k.0 >= y - SLACK && k.0 <= y + Self::STEP + SLACK && (k.1 - bw).abs() <= WIDTH
                })
                .min_by(|&a, &b| (self.known[a].0 - y).abs().total_cmp(&(self.known[b].0 - y).abs()));
            match best {
                Some(i) => taken[i] = true,
                None => new += 1,
            }
            seen.push((y, bw, 0));
        }
        for (i, k) in self.known.iter().enumerate() {
            if !taken[i] && k.2 < 8 {
                seen.push((k.0, k.1, k.2 + 1));
            }
        }
        self.known = seen;
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_kill_lines_only() {
        for t in ["Kill", "+100 Kill", "KiIl", "Kil1", "+100 KIll", "kill"] {
            assert!(is_kill_line(t), "{t}");
        }
        for t in ["Enemy Identified", "Head Shot +20", "Kill Assist", "Assist", "+100", "Killed", "Covered by X"] {
            assert!(!is_kill_line(t), "{t}");
        }
        for t in ["+100", "*100", ".100", "100", "+100'"] {
            assert!(is_kill_score(t), "{t}");
        }
        for t in ["-100", "\u{2212}100", "+10", "+120"] {
            assert!(!is_kill_score(t), "{t}");
        }
    }

    fn score(y: f32) -> Seen {
        Seen { y, score: true, ..Default::default() }
    }
    fn full(y: f32) -> Seen {
        Seen { y, score: true, word: true, ..Default::default() }
    }

    #[test]
    fn groups_number_and_label_into_one_entry() {
        let l = |t: &str, y: f32| Line { text: t.into(), x0: 50.0, x1: 80.0, y0: y * 100.0 - 3.0, y1: y * 100.0 + 3.0 };
        let look = |lines: Vec<Line>| Look { lines, ink: vec![0; 100 * 100], w: 100, h: 100 };
        let e = entries(&look(vec![l("+100", 0.19), l("Kill", 0.25), l("*100", 0.35), l("Round Win", 0.41), l("Head Shot +20", 0.5)]));
        assert_eq!(e, vec![full(0.19), Seen { y: 0.35, score: true, other: true, ..Default::default() }]);
        let e = entries(&look(vec![l("Kill", 0.41)])); // only the label read
        assert_eq!(e.len(), 1);
        assert!(e[0].word && !e[0].score && (e[0].y - 0.35).abs() < 0.01);
        // "Adrenal Surge Kill +10" read in pieces is no "Kill" label: one piece sits
        // beside it, or it stops short of the edge where the numbers end.
        let at = |t: &str, y: f32, x0: f32, x1: f32| Line { text: t.into(), x0, x1, y0: y * 100.0 - 3.0, y1: y * 100.0 + 3.0 };
        assert!(entries(&look(vec![at("Ad", 0.5, 30.0, 40.0), at("Kill,", 0.5, 60.0, 70.0)])).is_empty());
        assert!(entries(&look(vec![at("+5", 0.19, 70.0, 80.0), at("Kill,", 0.5, 55.0, 66.0)])).is_empty());
        assert_eq!(entries(&look(vec![at("+5", 0.19, 70.0, 80.0), at("Kill", 0.5, 66.0, 79.0)])).len(), 1);
    }

    #[test]
    fn needs_two_signs() {
        let mut t = Tracker::default();
        assert!(t.feed(0.0, vec![score(0.35)]).is_empty()); // "+100" alone: not yet
        assert!(t.feed(0.25, vec![score(0.35)]).is_empty());
        assert_eq!(t.feed(0.5, vec![full(0.35)]), vec![0.0]); // "Kill" read: confirmed
        assert!(t.feed(0.75, vec![full(0.35)]).is_empty()); // counted once

        let mut t = Tracker::default();
        t.marker(9.6);
        assert!(t.feed(10.0, vec![score(0.35)]).is_empty()); // give the label a moment
        assert_eq!(t.feed(10.5, vec![score(0.35)]), vec![9.6]); // marker + "+100"

        let mut t = Tracker::default();
        t.row(20.0); // your (or a teammate's) kill-feed row
        t.feed(20.25, vec![score(0.35)]);
        assert_eq!(t.feed(20.75, vec![score(0.35)]), vec![20.0]); // row + "+100"

        let mut t = Tracker::default();
        t.row(30.0); // a teammate's kill: no marker, no score
        for k in 0..12 {
            assert!(t.feed(30.0 + k as f32 * 0.5, vec![]).is_empty());
        }

        let mut t = Tracker::default();
        t.marker(40.0);
        t.row(40.5); // the score feed missed it: marker + row agree
        assert!(t.feed(41.0, vec![]).is_empty());
        assert_eq!(t.feed(42.75, vec![]), vec![40.0]);

        let mut t = Tracker::default();
        t.marker(5.0); // a red flash with no feed entry
        assert!(t.feed(5.25, vec![]).is_empty());
        assert!(t.feed(9.0, vec![score(0.35)]).is_empty()); // too late to belong to it
    }

    #[test]
    fn round_win_is_not_a_kill() {
        let mut t = Tracker::default();
        t.marker(1.0);
        t.feed(1.25, vec![full(0.35)]);
        assert_eq!(t.feed(1.75, vec![full(0.35)]), vec![1.0]);
        let rw = Seen { y: 0.35, score: true, other: true, ..Default::default() };
        // The last kill's entry moves up; "+100 Round Win" comes in below.
        for k in 0..8 {
            assert!(t.feed(2.0 + k as f32 * 0.25, vec![full(0.19), rw]).is_empty());
        }
    }

    #[test]
    fn kill_and_round_win_arriving_together_both_count_right() {
        let mut t = Tracker::default();
        t.marker(10.0);
        let rw = Seen { y: 0.35, score: true, other: true, ..Default::default() };
        // Both entries appeared between two looks: the kill already pushed up.
        t.feed(10.25, vec![score(0.19), rw]);
        assert_eq!(t.feed(10.75, vec![score(0.19), rw]), vec![10.0]);
        assert!(t.feed(11.0, vec![full(0.19), rw]).is_empty());

        // A teammate's last kill: "+100 Round Win" (measured long, not read) with
        // their kill-feed row is still not yours.
        let mut t = Tracker::default();
        t.row(50.0);
        let long = Seen { y: 0.35, score: true, long: true, ..Default::default() };
        for k in 0..8 {
            assert!(t.feed(50.25 + k as f32 * 0.25, vec![long]).is_empty());
        }
    }

    #[test]
    fn two_kills_stack_and_lost_entries_are_not_recounted() {
        let mut t = Tracker::default();
        t.feed(0.0, vec![full(0.35)]);
        assert_eq!(t.feed(0.5, vec![full(0.19), full(0.35)]), vec![0.0]);
        assert_eq!(t.feed(1.0, vec![full(0.19), full(0.35)]), vec![0.5]);
        for k in 0..6 {
            assert!(t.feed(1.25 + k as f32 * 0.25, vec![]).is_empty()); // reader loses both
        }
        // The older one is read again up top: it was already counted, not new.
        assert!(t.feed(3.0, vec![full(0.19)]).is_empty());
    }

    #[test]
    fn a_teammates_row_doesnt_make_your_kill_count_twice() {
        // A teammate's kill (row at 23.75), then yours a second later: your marker,
        // your row and your "+100 Kill" entry. One kill.
        let mut t = Tracker::default();
        let mut kills = Vec::new();
        t.row(23.75);
        for k in 0..20 {
            let at = 24.0 + k as f32 * 0.25;
            if at == 25.25 {
                t.marker(25.1);
                t.row(25.25);
            }
            let seen = if at >= 25.5 { vec![full(0.35)] } else { vec![] };
            kills.extend(t.feed(at, seen));
        }
        assert_eq!(kills, vec![25.1]);
    }

    #[test]
    fn a_team_kill_is_no_kill_even_with_its_marker_and_row() {
        let l = |t: &str, y: f32| Line { text: t.into(), x0: 50.0, x1: 80.0, y0: y * 100.0 - 3.0, y1: y * 100.0 + 3.0 };
        let look = Look { lines: vec![l("-100", 0.35), l("Team Kill", 0.41)], ink: vec![0; 100 * 100], w: 100, h: 100 };
        let seen = entries(&look);
        assert_eq!(seen.len(), 1);
        let mut t = Tracker::default();
        let mut kills = Vec::new();
        t.marker(10.4);
        t.row(9.6);
        for k in 0..16 {
            kills.extend(t.feed(10.75 + k as f32 * 0.25, seen.clone()));
        }
        assert!(kills.is_empty(), "{kills:?}");
    }

    #[test]
    fn an_unread_label_measured_long_still_counts_with_your_marker_and_row() {
        // "Kill" not read, a line under it making it measure long: your marker and
        // a kill-feed row back it.
        let mut t = Tracker::default();
        let mut kills = Vec::new();
        t.marker(12.8);
        t.row(13.06);
        let long = Seen { y: 0.35, score: true, long: true, ..Default::default() };
        for k in 0..8 {
            kills.extend(t.feed(13.56 + k as f32 * 0.25, vec![long]));
        }
        assert_eq!(kills, vec![12.8]);
    }

    #[test]
    fn late_reads_dont_turn_an_entry_into_a_kill() {
        // A "Kill" read with nothing else, then (once it would have settled) the
        // reader pairs a later "+100" with it: still one sign, as it was.
        let mut t = Tracker::default();
        let word = Seen { y: 0.44, word: true, ..Default::default() };
        assert!(t.feed(0.0, vec![word]).is_empty());
        for k in 1..8 {
            assert!(t.feed(k as f32 * 0.25, vec![]).is_empty());
        }
        assert!(t.feed(2.25, vec![score(0.36)]).is_empty());
        assert!(t.feed(2.5, vec![score(0.36)]).is_empty());
    }

    /// A 300x200 BGRA picture of wall, from a 720-high game.
    fn wall(bgr: [u8; 3]) -> Vec<u8> {
        [bgr[0], bgr[1], bgr[2], 255].repeat(300 * 200)
    }

    fn fill(img: &mut [u8], (x0, y0, x1, y1): (usize, usize, usize, usize), bgr: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                img[(y * 300 + x) * 4..][..3].copy_from_slice(&bgr);
            }
        }
    }

    const CRIMSON: [u8; 3] = [35, 30, 110];

    /// A red name box with light letters in it.
    fn name_box(img: &mut [u8], x0: usize, x1: usize, y0: usize) {
        fill(img, (x0, y0, x1, y0 + 11), CRIMSON);
        for x in (x0 + 3..x1 - 3).step_by(5) {
            fill(img, (x, y0 + 3, x + 2, y0 + 8), [200, 190, 240]);
        }
    }

    #[test]
    fn finds_red_name_boxes_but_not_brick_or_a_teammate_victim() {
        let mut img = wall([40, 60, 90]);
        name_box(&mut img, 180, 240, 120);
        name_box(&mut img, 205, 240, 103);
        name_box(&mut img, 40, 90, 150); // not at the row's end
        let rows = enemy_rows(&img, 300, 200, 720.0, 240.0);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!((rows[1].0 - 125.5 / 720.0).abs() < 0.002 && (rows[1].1 - 60.0 / 720.0).abs() < 0.003);

        // Orange-brown brick, even in stripes, isn't a name box.
        let mut brick = wall([20, 31, 73]);
        for y in (0..200).step_by(12) {
            fill(&mut brick, (0, y, 300, y + 2), [40, 50, 60]);
        }
        assert!(enemy_rows(&brick, 300, 200, 720.0, 240.0).is_empty());

        // A big red patch has no box edges.
        let mut patch = wall([40, 60, 90]);
        fill(&mut patch, (50, 20, 250, 180), CRIMSON);
        assert!(enemy_rows(&patch, 300, 200, 720.0, 240.0).is_empty());

        // Red killer, teal victim: an enemy killed a teammate.
        let mut team = wall([40, 60, 90]);
        name_box(&mut team, 120, 170, 120);
        fill(&mut team, (220, 120, 270, 131), [70, 61, 31]);
        assert!(enemy_rows(&team, 300, 200, 720.0, 270.0).is_empty());
    }

    #[test]
    fn a_kill_feed_row_is_new_once() {
        let mut r = Rows::default();
        assert_eq!(r.look(&[(0.322, 0.050)]), 1); // slides in
        assert_eq!(r.look(&[(0.322, 0.060)]), 0);
        assert_eq!(r.look(&[]), 0); // missed a look
        assert_eq!(r.look(&[(0.323, 0.058)]), 0);
        // A second kill pushes the first up a row.
        assert_eq!(r.look(&[(0.298, 0.060), (0.322, 0.080)]), 1);
        // Seen only in its new place: still not new.
        assert_eq!(r.look(&[(0.322, 0.080)]), 0);
        // A different name in the same slot later is.
        for _ in 0..10 {
            r.look(&[]);
        }
        assert_eq!(r.look(&[(0.322, 0.030)]), 1);
    }

    #[test]
    fn region_sits_right_of_centre_below_the_kill_feed() {
        let (x, y, w, h) = region(1280, 720);
        assert!((900..960).contains(&x) && (300..340).contains(&y) && x + w <= 1280 && h > 150);
        let (x2, _, w2, _) = region(2560, 1440);
        assert_eq!((x2, w2), (x * 2, w * 2));
    }
}

/// Debug: replays a recording through the score-feed reader as live play would go
/// (`RATE` looks per second at `region`). Videos below 1440p are scaled up to it, the
/// size the game runs at here, so the text is as large as the reader would see live.
#[cfg(debug_assertions)]
pub fn simulate_file(ffmpeg: &std::path::Path, video: &std::path::Path, mut markers: Vec<f32>, verbose: bool) -> Result<Vec<f32>> {
    use std::io::Read;
    use std::process::Stdio;
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let probe = std::process::Command::new(ffmpeg.with_file_name("ffprobe.exe"))
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"])
        .arg(video)
        .output()?;
    let dims = String::from_utf8_lossy(&probe.stdout);
    let mut it = dims.trim().split(',').map(|v| v.parse::<i32>().unwrap_or(0));
    let (w, h) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    anyhow::ensure!(w > 0 && h > 0, "couldn't read the video size");
    let (x, y, rw, rh) = region(w, h);
    let k = (1440 / h).max(1) as i32;
    let (ow, oh) = (rw * k, rh * k);
    let vf = format!("fps={RATE},crop={rw}:{rh}:{x}:{y},scale={ow}:{oh}:flags=bicubic,format=bgra");
    let phase = sim_phase();
    let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{phase}"), "-i"])
        .arg(video)
        .args(["-vf", &vf, "-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    let reader = Reader::new()?;
    let mut feed_rows = read_feed_rows(ffmpeg, video, w, h, verbose)?;
    let mut tracker = Tracker::default();
    let mut frame = vec![0u8; (ow * oh * 4) as usize];
    let (mut i, mut kills, mut spent) = (0u32, Vec::new(), std::time::Duration::ZERO);
    while out.read_exact(&mut frame).is_ok() {
        let t0 = std::time::Instant::now();
        let look = reader.look(&frame, ow as u32, oh as u32)?;
        spent += t0.elapsed();
        let seen = entries(&look);
        let t = phase + i as f32 / RATE as f32;
        while markers.first().is_some_and(|&m| m <= t) {
            tracker.marker(markers.remove(0));
        }
        while feed_rows.first().is_some_and(|&r| r <= t) {
            tracker.row(feed_rows.remove(0));
        }
        let new = tracker.feed(t, seen);
        if verbose && !look.lines.is_empty() {
            let txt: Vec<String> = look
                .lines
                .iter()
                .map(|l| {
                    let w = if is_kill_score(&l.text) { look.label_width(l).map(|w| format!(" w{w:.2}")).unwrap_or_default() } else { String::new() };
                    format!("{:?}@{:.2}{w}", l.text, look.y(l))
                })
                .collect();
            println!("    {t:6.2}s {}{}", txt.join("  "), if new.is_empty() { String::new() } else { format!("   <== kill {new:?}") });
        }
        kills.extend(new);
        i += 1;
    }
    let _ = child.wait();
    for e in tracker.entries.iter().filter(|e| e.fresh) {
        tracker.history.push(e.describe());
    }
    for h in &tracker.history {
        println!("    entry {h}");
    }
    println!(
        "  => {} kill(s) at {:?}  ({i} looks, {:.1} ms per read, region {rw}x{rh} read at {ow}x{oh})",
        kills.len(),
        kills.iter().map(|t| (t * 10.0).round() / 10.0).collect::<Vec<_>>(),
        spent.as_secs_f64() * 1000.0 / i.max(1) as f64
    );
    Ok(kills)
}

/// Debug: REC_SIM_PHASE=0.1 starts the replay's looks that far in, as live looks
/// fall anywhere between a video's frames.
#[cfg(debug_assertions)]
fn sim_phase() -> f32 {
    std::env::var("REC_SIM_PHASE").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

/// Debug: new enemy kill-feed rows in a video, as times.
#[cfg(debug_assertions)]
fn read_feed_rows(ffmpeg: &std::path::Path, video: &std::path::Path, w: i32, h: i32, verbose: bool) -> Result<Vec<f32>> {
    use std::io::Read;
    use std::process::Stdio;
    let (x, y, rw, rh) = feed_region(w, h);
    let vf = format!("fps={RATE},crop={rw}:{rh}:{x}:{y},format=bgra");
    let phase = sim_phase();
    let mut child = crate::recorder::ffmpeg_cmd(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{phase}"), "-i"])
        .arg(video)
        .args(["-vf", &vf, "-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    let mut frame = vec![0u8; (rw * rh * 4) as usize];
    let (mut i, mut spent, mut all) = (0u32, std::time::Duration::ZERO, Vec::new());
    let mut rows = Rows::default();
    while out.read_exact(&mut frame).is_ok() {
        let t = phase + i as f32 / RATE as f32;
        let t0 = std::time::Instant::now();
        let ys = enemy_rows(&frame, rw as usize, rh as usize, h as f32, w as f32 / 2.0 + ROW_END * h as f32 - x as f32);
        let new = rows.look(&ys);
        spent += t0.elapsed();
        if verbose && !ys.is_empty() {
            let at: Vec<String> = ys.iter().map(|y| format!("{:.3}/w{:.3}", y.0 + 0.18, y.1)).collect();
            println!("    rows {t:6.2}s {}{}", at.join(" "), if new > 0 { format!("   <== {new} new") } else { String::new() });
        }
        for _ in 0..new {
            all.push(t);
        }
        i += 1;
    }
    let _ = child.wait();
    println!("  (kill feed: {i} looks, {:.2} ms per look, enemy rows at {:?})", spent.as_secs_f64() * 1000.0 / i.max(1) as f64, all);
    Ok(all)
}
