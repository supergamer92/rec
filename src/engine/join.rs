//! Joins the engine's chunks into an MP4, without ffmpeg.
//!
//! ffmpeg needed about a second just to start, then wrote the clip twice (once to
//! join it, once more to move the index to the front, where players on the web
//! want it): 3-4 s for a 30 s clip at 1440p. The chunks are our own (`ts`), so
//! reading them back is simple. Each one is read twice from the disk cache: first
//! for the times (which say exactly how big the index will be), then for the data,
//! which is written once, behind the index. Nothing is re-encoded.

use anyhow::{Context, Result, bail, ensure};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PACKET: usize = 188;
const VIDEO_PID: u16 = 0x100;
const AUDIO_PID: u16 = 0x101;
const MAX_AUDIO: usize = 3;
/// Timestamps in the chunks, and the MP4's clock: ticks a second.
const CLOCK: i64 = 90_000;
/// Samples in one AAC frame.
const AAC_FRAME: i64 = 1024;
/// Chunks carry on from one another when the next starts this soon (ticks) after
/// the last picture of the one before. Otherwise the recorder paused or restarted
/// in between, and its clock started over.
const CONTINUES: i64 = CLOCK / 10;
/// Picture and sound are laid out in turns of about this long (ticks), so a
/// player reading from the web has both for the moment it's showing.
const TURN: u64 = 45_000;

/// One transport packet: whose it is, whether a picture or sound frame starts in
/// it, whether that's a keyframe, and its payload.
struct Packet<'a> {
    pid: u16,
    start: bool,
    key: bool,
    payload: &'a [u8],
}

fn packet(p: &[u8]) -> Result<Packet<'_>> {
    ensure!(p.len() == PACKET && p[0] == 0x47, "not a chunk of ours");
    let pid = ((p[1] & 0x1F) as u16) << 8 | p[2] as u16;
    let (mut at, mut key) = (4, false);
    if p[3] & 0x20 != 0 {
        let n = p[4] as usize;
        ensure!(5 + n <= PACKET, "broken packet");
        key = n > 0 && p[5] & 0x40 != 0;
        at = 5 + n;
    }
    Ok(Packet { pid, start: p[1] & 0x40 != 0, key, payload: if p[3] & 0x10 != 0 { &p[at..] } else { &[] } })
}

/// The timestamp in a PES header, and how long the header is.
fn pes(payload: &[u8]) -> Result<(u64, usize)> {
    // One time only: a second one means pictures stored out of order (B-frames),
    // which our chunks never have and this writer doesn't describe.
    ensure!(payload.len() >= 14 && payload[..3] == [0, 0, 1] && payload[7] & 0xC0 == 0x80, "not a frame of ours");
    let t = &payload[9..14];
    let pts = (t[0] as u64 & 0x0E) << 29 | (t[1] as u64) << 22 | (t[2] as u64 & 0xFE) << 14 | (t[3] as u64) << 7 | (t[4] as u64) >> 1;
    let header = 9 + payload[8] as usize;
    ensure!(header <= payload.len(), "broken frame header");
    Ok((pts, header))
}

/// How long an AAC frame says it is, header included (from its ADTS header).
fn adts_len(h: &[u8]) -> usize {
    (h[3] as usize & 3) << 11 | (h[4] as usize) << 3 | (h[5] as usize) >> 5
}

/// Which sound track a packet belongs to, if any.
fn audio_track(pid: u16) -> Option<usize> {
    (AUDIO_PID..AUDIO_PID + MAX_AUDIO as u16).contains(&pid).then(|| (pid - AUDIO_PID) as usize)
}

/// The NAL units of an H.264 picture in start-code form.
fn nals(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    // Where each unit starts (after its 00 00 01).
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        match au[i + 2] {
            1 if au[i] == 0 && au[i + 1] == 0 => {
                starts.push(i + 3);
                i += 3;
            }
            0 => i += 1,
            _ => i += 3,
        }
    }
    let ends: Vec<usize> = starts.iter().skip(1).map(|s| s - 3).chain(std::iter::once(au.len())).collect();
    starts.into_iter().zip(ends).filter_map(move |(a, b)| {
        // Zeros before the next start code aren't part of the unit.
        let mut b = b;
        while b > a && au[b - 1] == 0 {
            b -= 1;
        }
        (b > a).then(|| &au[a..b])
    })
}

/// Reads bits (and the codes H.264 headers are written in) from a NAL unit.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = self.at / 8;
        // Skip the 03 that keeps 00 00 0x from looking like a start code.
        if self.at % 8 == 0 && byte >= 2 && self.data.get(byte) == Some(&3) && self.data[byte - 1] == 0 && self.data[byte - 2] == 0 {
            self.at += 8;
            return self.bit();
        }
        let b = *self.data.get(byte).context("header cut short")?;
        let v = (b >> (7 - self.at % 8)) & 1;
        self.at += 1;
        Ok(v as u32)
    }

    fn bits(&mut self, n: u32) -> Result<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Ok(v)
    }

    /// An unsigned Exp-Golomb code.
    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            ensure!(zeros < 32, "broken header");
        }
        Ok((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
}

/// The picture size an H.264 sequence header (SPS) describes.
fn picture_size(sps: &[u8]) -> Result<(u32, u32)> {
    ensure!(sps.len() > 4, "no sequence header");
    let profile = sps[1];
    let mut b = Bits { data: sps, at: 32 };
    b.ue()?; // id
    let mut chroma = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134].contains(&profile) {
        chroma = b.ue()?;
        if chroma == 3 {
            b.bit()?;
        }
        b.ue()?;
        b.ue()?;
        b.bit()?;
        ensure!(b.bit()? == 0, "scaling lists");
    }
    b.ue()?; // frame number bits
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        2 => {}
        _ => bail!("picture order type"),
    }
    b.ue()?; // reference frames
    b.bit()?;
    let (w, h) = (b.ue()? + 1, b.ue()? + 1);
    let frames_only = b.bit()?;
    if frames_only == 0 {
        b.bit()?;
    }
    b.bit()?;
    let (mut width, mut height) = (w * 16, h * 16 * (2 - frames_only));
    if b.bit()? == 1 {
        let (l, r, t, bt) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        let (ux, uy) = if chroma == 1 { (2, 2 * (2 - frames_only)) } else { (1, 2 - frames_only) };
        width = width.checked_sub((l + r) * ux).context("cropping")?;
        height = height.checked_sub((t + bt) * uy).context("cropping")?;
    }
    Ok((width, height))
}

/// What the first pass learns from a chunk: when each picture and sound frame is.
#[derive(Default)]
struct Scan {
    /// (timestamp, keyframe) of every picture.
    video: Vec<(u64, bool)>,
    audio: [Vec<u64>; MAX_AUDIO],
}

/// What the streams are, from the start of the first chunk.
#[derive(Default, PartialEq)]
struct Format {
    sps: Vec<u8>,
    pps: Vec<u8>,
    /// Each sound track's two-byte description (AAC kind, rate, channels).
    audio: Vec<[u8; 2]>,
}

fn scan(data: &[u8], format: Option<&mut Format>) -> Result<Scan> {
    ensure!(!data.is_empty() && data.len() % PACKET == 0, "chunk cut short");
    let mut s = Scan::default();
    // The first picture's bytes, for its headers.
    let mut first = Vec::new();
    let mut headers: [Option<[u8; 2]>; MAX_AUDIO] = [None; MAX_AUDIO];
    for p in data.chunks_exact(PACKET) {
        let p = packet(p)?;
        if p.pid == VIDEO_PID {
            if p.start {
                let (pts, header) = pes(p.payload)?;
                s.video.push((pts, p.key));
                if s.video.len() == 1 {
                    first.extend_from_slice(&p.payload[header..]);
                }
            } else if s.video.len() == 1 {
                first.extend_from_slice(p.payload);
            }
        } else if let Some(t) = audio_track(p.pid).filter(|_| p.start) {
            let (pts, header) = pes(p.payload)?;
            s.audio[t].push(pts);
            let h = p.payload.get(header..header + 7).context("sound frame cut short")?;
            // One AAC frame to a packet, as we write them (ffmpeg's chunks put
            // several in one: those are left to ffmpeg to join).
            let packet_len = u16::from_be_bytes([p.payload[4], p.payload[5]]) as usize;
            ensure!(h[0] == 0xFF && h[1] & 0xF6 == 0xF0 && packet_len == adts_len(h) + header - 6, "not a sound frame of ours");
            if headers[t].is_none() {
                // ADTS says: kind - 1 (2 bits), rate index (4), channels (3).
                let (kind, rate, channels) = ((h[2] >> 6) + 1, (h[2] >> 2) & 0x0F, (h[2] & 1) << 2 | h[3] >> 6);
                headers[t] = Some([kind << 3 | rate >> 1, (rate & 1) << 7 | channels << 3]);
            }
        }
    }
    ensure!(s.video.first().is_some_and(|v| v.1), "chunk doesn't start with a keyframe");
    if let Some(f) = format {
        for nal in nals(&first) {
            match nal[0] & 0x1F {
                7 => f.sps = nal.to_vec(),
                8 => f.pps = nal.to_vec(),
                _ => {}
            }
        }
        ensure!(!f.sps.is_empty() && !f.pps.is_empty(), "no video headers");
        // Tracks are numbered without gaps.
        f.audio = headers.iter().map_while(|h| *h).collect();
    }
    Ok(s)
}

/// One track of the MP4 being written.
#[derive(Default)]
struct Track {
    /// When each sample is, in the track's own units from the clip's first picture:
    /// 90 kHz ticks for pictures, 48 kHz samples for sound (which may start a
    /// little before 0 or after it).
    times: Vec<i64>,
    /// Sample numbers (from 1) of the keyframes.
    keys: Vec<u32>,
    /// How many samples each run in the file holds, and where each run starts.
    runs: Vec<u32>,
    offsets: Vec<u64>,
    sizes: Vec<u32>,
}

impl Track {
    /// How long each sample lasts, as (how many in a row, length).
    fn lengths(&self, usual: i64) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut last = usual;
        for i in 0..self.times.len() {
            let d = match self.times.get(i + 1) {
                Some(next) => (next - self.times[i]).max(1),
                None => last,
            };
            last = d;
            match out.last_mut() {
                Some((n, len)) if *len == d as u32 => *n += 1,
                _ => out.push((1, d as u32)),
            }
        }
        out
    }

    /// The whole track, in its own units.
    fn length(&self, usual: i64) -> i64 {
        self.lengths(usual).iter().map(|(n, d)| *n as i64 * *d as i64).sum()
    }
}

fn atom(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    body(out);
    let size = (out.len() - at) as u32;
    out[at..at + 4].copy_from_slice(&size.to_be_bytes());
}

/// An atom that starts with a version and flags.
fn full(out: &mut Vec<u8>, kind: &[u8; 4], version_flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    atom(out, kind, |o| {
        u32be(o, version_flags);
        body(o);
    });
}

fn u16be(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u32be(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// The tables every track has: sample lengths, keyframes, runs, sizes, places.
fn tables(o: &mut Vec<u8>, t: &Track, usual: i64, wide: bool) {
    full(o, b"stts", 0, |o| {
        let l = t.lengths(usual);
        u32be(o, l.len() as u32);
        for (n, d) in l {
            u32be(o, n);
            u32be(o, d);
        }
    });
    if !t.keys.is_empty() {
        full(o, b"stss", 0, |o| {
            u32be(o, t.keys.len() as u32);
            t.keys.iter().for_each(|k| u32be(o, *k));
        });
    }
    full(o, b"stsc", 0, |o| {
        // (first run with this many samples, samples per run, description).
        let mut entries: Vec<(u32, u32)> = Vec::new();
        for (i, n) in t.runs.iter().enumerate() {
            if entries.last().is_none_or(|e| e.1 != *n) {
                entries.push((i as u32 + 1, *n));
            }
        }
        u32be(o, entries.len() as u32);
        for (first, n) in entries {
            u32be(o, first);
            u32be(o, n);
            u32be(o, 1);
        }
    });
    full(o, b"stsz", 0, |o| {
        u32be(o, 0);
        u32be(o, t.times.len() as u32);
        (0..t.times.len()).for_each(|i| u32be(o, t.sizes.get(i).copied().unwrap_or(0)));
    });
    full(o, if wide { b"co64" } else { b"stco" }, 0, |o| {
        u32be(o, t.runs.len() as u32);
        for i in 0..t.runs.len() {
            let at = t.offsets.get(i).copied().unwrap_or(0);
            if wide {
                o.extend_from_slice(&at.to_be_bytes());
            } else {
                u32be(o, at as u32);
            }
        }
    });
}

fn data_reference(o: &mut Vec<u8>) {
    atom(o, b"dinf", |o| {
        full(o, b"dref", 0, |o| {
            u32be(o, 1);
            full(o, b"url ", 1, |_| {});
        });
    });
}

fn handler(o: &mut Vec<u8>, kind: &[u8; 4], name: &str) {
    full(o, b"hdlr", 0, |o| {
        u32be(o, 0);
        o.extend_from_slice(kind);
        o.extend_from_slice(&[0; 12]);
        o.extend_from_slice(name.as_bytes());
        o.push(0);
    });
}

/// The index: what's in the file, and where. To go in front of the data it's
/// built twice: before the data is written (sizes and places still zero, to know
/// how long it is) and after.
fn index(video: &Track, format: &Format, audio: &[Track], wide: bool) -> Result<Vec<u8>> {
    let size = picture_size(&format.sps)?;
    let frame = video.lengths(1500).last().map_or(1500, |l| l.1 as i64);
    let video_len = video.length(frame);
    // Each sound track: its length in samples, and in the movie's ticks with the
    // wait before it starts (or less what's cut from its start).
    let sound: Vec<(i64, i64)> = audio
        .iter()
        .map(|a| {
            let len = a.length(AAC_FRAME);
            (len, (len + a.times.first().copied().unwrap_or(0)).max(0) * 15 / 8)
        })
        .collect();
    let movie_len = sound.iter().map(|s| s.1).fold(video_len, i64::max);
    ensure!(movie_len < u32::MAX as i64 && sound.iter().all(|s| s.0 < u32::MAX as i64), "too long for this writer");

    let mut out = Vec::new();
    atom(&mut out, b"moov", |o| {
        full(o, b"mvhd", 0, |o| {
            u32be(o, 0);
            u32be(o, 0);
            u32be(o, CLOCK as u32);
            u32be(o, movie_len as u32);
            u32be(o, 0x10000); // speed 1
            u16be(o, 0x100); // volume 1
            o.extend_from_slice(&[0; 10]);
            MATRIX.iter().for_each(|m| u32be(o, *m));
            o.extend_from_slice(&[0; 24]);
            u32be(o, audio.len() as u32 + 2); // next track number
        });
        // (number, shown and played by default, length, sound?, size)
        let header = |o: &mut Vec<u8>, id: u32, on: bool, len: i64, sound: bool, size: (u32, u32)| {
            full(o, b"tkhd", if on { 3 } else { 2 }, |o| {
                u32be(o, 0);
                u32be(o, 0);
                u32be(o, id);
                u32be(o, 0);
                u32be(o, len as u32);
                o.extend_from_slice(&[0; 8]);
                u16be(o, 0);
                u16be(o, sound as u16); // sound tracks are alternatives to each other
                u16be(o, if sound { 0x100 } else { 0 });
                u16be(o, 0);
                MATRIX.iter().for_each(|m| u32be(o, *m));
                u32be(o, size.0 << 16);
                u32be(o, size.1 << 16);
            });
        };
        let media_header = |o: &mut Vec<u8>, clock: u32, len: i64| {
            full(o, b"mdhd", 0, |o| {
                u32be(o, 0);
                u32be(o, 0);
                u32be(o, clock);
                u32be(o, len as u32);
                u16be(o, 0x55C4); // language: undetermined
                u16be(o, 0);
            });
        };
        atom(o, b"trak", |o| {
            header(o, 1, true, video_len, false, size);
            atom(o, b"mdia", |o| {
                media_header(o, CLOCK as u32, video_len);
                handler(o, b"vide", "VideoHandler");
                atom(o, b"minf", |o| {
                    full(o, b"vmhd", 1, |o| o.extend_from_slice(&[0; 8]));
                    data_reference(o);
                    atom(o, b"stbl", |o| {
                        full(o, b"stsd", 0, |o| {
                            u32be(o, 1);
                            atom(o, b"avc1", |o| {
                                o.extend_from_slice(&[0; 6]);
                                u16be(o, 1);
                                o.extend_from_slice(&[0; 16]);
                                u16be(o, size.0 as u16);
                                u16be(o, size.1 as u16);
                                u32be(o, 0x48_0000); // 72 dpi
                                u32be(o, 0x48_0000);
                                u32be(o, 0);
                                u16be(o, 1); // one picture per sample
                                o.extend_from_slice(&[0; 32]);
                                u16be(o, 24);
                                u16be(o, 0xFFFF);
                                atom(o, b"avcC", |o| {
                                    let sps = &format.sps;
                                    o.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xFF, 0xE1]);
                                    u16be(o, sps.len() as u16);
                                    o.extend_from_slice(sps);
                                    o.push(1);
                                    u16be(o, format.pps.len() as u16);
                                    o.extend_from_slice(&format.pps);
                                    if [100, 110, 122, 144].contains(&sps[1]) {
                                        // 4:2:0, 8 bits, no extensions.
                                        o.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]);
                                    }
                                });
                                // BT.709, limited range (as the stream itself says).
                                atom(o, b"colr", |o| {
                                    o.extend_from_slice(b"nclx");
                                    o.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0]);
                                });
                            });
                        });
                        tables(o, video, frame, wide);
                    });
                });
            });
        });
        for (i, (a, (len, shown))) in audio.iter().zip(&sound).enumerate() {
            let id = i as u32 + 2;
            let starts = a.times.first().copied().unwrap_or(0);
            atom(o, b"trak", |o| {
                // Only the first sound track plays by default (the mix).
                header(o, id, i == 0, *shown, true, (0, 0));
                if starts != 0 {
                    atom(o, b"edts", |o| {
                        full(o, b"elst", 0, |o| {
                            // (length in the movie's ticks, where in the track, speed 1)
                            let edit = |o: &mut Vec<u8>, len: i64, from: i32| {
                                u32be(o, len as u32);
                                o.extend_from_slice(&from.to_be_bytes());
                                u32be(o, 0x10000);
                            };
                            if starts > 0 {
                                // It starts later than the picture: nothing until then.
                                u32be(o, 2);
                                edit(o, starts * 15 / 8, -1);
                                edit(o, len * 15 / 8, 0);
                            } else {
                                // Its first frame began before the picture: skip that part.
                                u32be(o, 1);
                                edit(o, (len + starts).max(0) * 15 / 8, (-starts) as i32);
                            }
                        });
                    });
                }
                atom(o, b"mdia", |o| {
                    media_header(o, 48_000, *len);
                    handler(o, b"soun", "SoundHandler");
                    atom(o, b"minf", |o| {
                        full(o, b"smhd", 0, |o| u32be(o, 0));
                        data_reference(o);
                        atom(o, b"stbl", |o| {
                            full(o, b"stsd", 0, |o| {
                                u32be(o, 1);
                                atom(o, b"mp4a", |o| {
                                    o.extend_from_slice(&[0; 6]);
                                    u16be(o, 1);
                                    o.extend_from_slice(&[0; 8]);
                                    u16be(o, 2); // channels
                                    u16be(o, 16);
                                    u32be(o, 0);
                                    u32be(o, 48_000 << 16);
                                    full(o, b"esds", 0, |o| {
                                        let bytes: u64 = a.sizes.iter().map(|s| *s as u64).sum();
                                        let rate = if *len > 0 { (bytes * 8 * 48_000 / *len as u64) as u32 } else { 0 };
                                        let config = format.audio[i];
                                        o.extend_from_slice(&[0x03, 25]);
                                        u16be(o, id as u16);
                                        o.push(0);
                                        // AAC, a sound stream, no buffer size given.
                                        o.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]);
                                        u32be(o, rate);
                                        u32be(o, rate);
                                        o.extend_from_slice(&[0x05, 2, config[0], config[1]]);
                                        o.extend_from_slice(&[0x06, 1, 2]);
                                    });
                                });
                            });
                            tables(o, a, AAC_FRAME, wide);
                        });
                    });
                });
            });
        }
    });
    Ok(out)
}

/// A track's pictures or sound frames from one chunk, taken out of their packets.
#[derive(Default)]
struct Loose {
    data: Vec<u8>,
    /// Where each one starts in `data`.
    at: Vec<usize>,
}

impl Loose {
    fn get(&self, i: usize) -> &[u8] {
        &self.data[self.at[i]..self.at.get(i + 1).copied().unwrap_or(self.data.len())]
    }
}

/// The clip being put together.
#[derive(Default)]
struct Movie {
    format: Format,
    video: Track,
    audio: Vec<Track>,
    /// Chunks looked at so far.
    chunks: usize,
    /// Added to a chunk's timestamps to get times in the clip.
    shift: i64,
    /// The last picture so far: its timestamp in its chunk, and how long a
    /// picture lasts there.
    before: Option<(i64, i64)>,
    loose: [Loose; MAX_AUDIO + 1],
}

impl Movie {
    /// Notes when everything in a chunk is, and decides the order it will be
    /// written in: turns of (track: 0 the picture, then the sound tracks; how
    /// many pictures or sound frames).
    fn add(&mut self, data: &[u8]) -> Result<Vec<(usize, u32)>> {
        let first_chunk = self.chunks == 0;
        let s = scan(data, first_chunk.then_some(&mut self.format))?;
        if first_chunk {
            self.audio = (0..self.format.audio.len()).map(|_| Track::default()).collect();
        }
        self.chunks += 1;
        ensure!((0..MAX_AUDIO).all(|t| s.audio[t].is_empty() || t < self.audio.len()), "sound tracks changed");
        let first = s.video[0].0 as i64;
        match self.before {
            None => self.shift = -first,
            // Not carrying on from the chunk before (the recorder paused or
            // restarted, and its clock with it): straight after its last picture.
            Some((last, frame)) if !(1..=CONTINUES).contains(&(first - last)) => {
                self.shift = self.video.times.last().copied().unwrap_or(0) + frame - first;
            }
            Some(_) => {}
        }
        for (pts, key) in &s.video {
            let t = *pts as i64 + self.shift;
            ensure!(self.video.times.last().is_none_or(|l| t > *l), "pictures out of order");
            self.video.times.push(t);
            if *key {
                self.video.keys.push(self.video.times.len() as u32);
            }
        }
        let count = s.video.len();
        let frame = if count > 1 { s.video[count - 1].0 as i64 - s.video[count - 2].0 as i64 } else { self.before.map_or(1500, |b| b.1) };
        self.before = Some((s.video[count - 1].0 as i64, frame.max(1)));
        for (t, a) in self.audio.iter_mut().enumerate() {
            // 90 kHz ticks to 48 kHz samples (a frame is 1920 ticks: exactly 1024).
            a.times.extend(s.audio[t].iter().map(|pts| ((*pts as i64 + self.shift) * 8).div_euclid(15)));
        }

        // Turns: about half a second of pictures, then each track's sound up to
        // where the next turn's pictures start.
        let mut turns = Vec::new();
        let (mut v, mut heard) = (0, [0usize; MAX_AUDIO]);
        while v < count {
            let mut end = v + 1;
            while end < count && s.video[end].0 - s.video[v].0 < TURN {
                end += 1;
            }
            let until = s.video.get(end).map_or(u64::MAX, |p| p.0);
            self.video.runs.push((end - v) as u32);
            turns.push((0, (end - v) as u32));
            for (t, a) in self.audio.iter_mut().enumerate() {
                let from = heard[t];
                while heard[t] < s.audio[t].len() && s.audio[t][heard[t]] < until {
                    heard[t] += 1;
                }
                if heard[t] > from {
                    a.runs.push((heard[t] - from) as u32);
                    turns.push((t + 1, (heard[t] - from) as u32));
                }
            }
            v = end;
        }
        Ok(turns)
    }

    /// Writes a chunk's pictures and sound, in the order `add` gave, at `at` in
    /// the file (which it moves on), and notes where and how big each is.
    fn write(&mut self, data: &[u8], turns: &[(usize, u32)], file: &mut impl Write, at: &mut u64) -> Result<()> {
        for l in &mut self.loose {
            l.data.clear();
            l.at.clear();
        }
        for p in data.chunks_exact(PACKET) {
            let p = packet(p)?;
            let to = if p.pid == VIDEO_PID {
                &mut self.loose[0]
            } else if let Some(t) = audio_track(p.pid) {
                &mut self.loose[t + 1]
            } else {
                continue;
            };
            if p.start {
                to.at.push(to.data.len());
                to.data.extend_from_slice(&p.payload[pes(p.payload)?.1..]);
            } else if !to.at.is_empty() {
                to.data.extend_from_slice(p.payload);
            }
        }
        let mut next = [0usize; MAX_AUDIO + 1];
        for &(track, count) in turns {
            let from = &self.loose[track];
            let t = if track == 0 { &mut self.video } else { &mut self.audio[track - 1] };
            ensure!(next[track] + count as usize <= from.at.len(), "the chunk changed while it was being joined");
            t.offsets.push(*at);
            for i in next[track]..next[track] + count as usize {
                let mut len = 0u32;
                if track == 0 {
                    // Start codes become lengths; the headers live in the index.
                    for nal in nals(from.get(i)) {
                        match nal[0] & 0x1F {
                            9 => continue,
                            7 => ensure!(nal == &self.format.sps[..], "the video format changed"),
                            8 => ensure!(nal == &self.format.pps[..], "the video format changed"),
                            _ => {
                                file.write_all(&(nal.len() as u32).to_be_bytes())?;
                                file.write_all(nal)?;
                                len += 4 + nal.len() as u32;
                            }
                        }
                    }
                } else {
                    // Without the ADTS header (7 bytes, 9 with a checksum).
                    let f = from.get(i);
                    ensure!(f.len() > 9 && f[0] == 0xFF && f[1] & 0xF6 == 0xF0 && adts_len(f) == f.len(), "not a sound frame of ours");
                    let body = &f[if f[1] & 1 == 1 { 7 } else { 9 }..];
                    file.write_all(body)?;
                    len = body.len() as u32;
                }
                ensure!(len > 0, "empty frame");
                t.sizes.push(len);
                *at += len as u64;
            }
            next[track] += count as usize;
        }
        Ok(())
    }
}

fn read(path: &Path, into: &mut Vec<u8>) -> Result<()> {
    into.clear();
    File::open(path).and_then(|mut f| f.read_to_end(into)).with_context(|| format!("reading {}", path.display()))?;
    Ok(())
}

/// Joins `chunks` (in order) into the MP4 `out`.
///
/// `index_first` puts the index in front of the data, where players on the web
/// want it, at the price of reading the chunks twice (the first time only for
/// their times). Without it they're read once and the index goes at the end:
/// for long recordings.
pub fn join(chunks: &[PathBuf], out: &Path, index_first: bool) -> Result<()> {
    ensure!(!chunks.is_empty(), "nothing to join");
    let mut data = Vec::new();
    let mut movie = Movie::default();
    let mut plan: Vec<Vec<(usize, u32)>> = Vec::new();
    let mut input_bytes = 0u64;
    for path in chunks {
        if index_first {
            read(path, &mut data)?;
            input_bytes += data.len() as u64;
            plan.push(movie.add(&data)?);
        } else {
            input_bytes += std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?.len();
        }
    }
    // Places in the file need 64 bits past 4 GB (the MP4 is a little smaller
    // than the chunks it's made from).
    let wide = input_bytes > 0xF000_0000;
    let mut head = Vec::new();
    atom(&mut head, b"ftyp", |o| {
        o.extend_from_slice(b"isom");
        u32be(o, 0x200);
        o.extend_from_slice(b"isomiso2avc1mp41");
    });
    let index_len = if index_first { index(&movie.video, &movie.format, &movie.audio, wide)?.len() as u64 } else { 0 };

    let mut file = BufWriter::with_capacity(1 << 20, File::create(out).with_context(|| format!("creating {}", out.display()))?);
    file.write_all(&head)?;
    let data_at = head.len() as u64 + index_len;
    file.seek(SeekFrom::Start(data_at))?;
    // "mdat", with a 64-bit length (filled in at the end).
    file.write_all(&[0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 0])?;
    let mut at = data_at + 16;
    for (n, path) in chunks.iter().enumerate() {
        read(path, &mut data)?;
        let turns = if index_first { std::mem::take(&mut plan[n]) } else { movie.add(&data)? };
        movie.write(&data, &turns, &mut file, &mut at)?;
    }
    let complete = |t: &Track| t.sizes.len() == t.times.len() && t.offsets.len() == t.runs.len();
    ensure!(complete(&movie.video) && movie.audio.iter().all(complete), "the chunks changed while they were being joined");
    ensure!(wide || at <= u32::MAX as u64, "file too big for its index");

    let index = index(&movie.video, &movie.format, &movie.audio, wide)?;
    if index_first {
        ensure!(index.len() as u64 == index_len, "index size changed");
        file.seek(SeekFrom::Start(head.len() as u64))?;
    }
    file.write_all(&index)?;
    file.seek(SeekFrom::Start(data_at + 8))?;
    file.write_all(&(at - data_at).to_be_bytes())?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_split_into_their_units() {
        // Three- and four-byte start codes, zeros in front, a unit with zeros inside.
        let au = [0, 0, 0, 1, 9, 0xF0, 0, 0, 1, 0x67, 1, 0, 2, 0, 0, 3, 1, 0, 0, 0, 1, 0x65, 0x88, 0x80];
        let got: Vec<&[u8]> = nals(&au).collect();
        assert_eq!(got, vec![&[9u8, 0xF0][..], &[0x67, 1, 0, 2, 0, 0, 3, 1][..], &[0x65, 0x88, 0x80][..]]);
        assert_eq!(nals(&[1, 2, 3]).count(), 0);
        assert_eq!(nals(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn header_numbers_read_back() {
        // 1, 010, 011, 00100, 00111, then 8 bits across an escape (00 00 03).
        let mut b = Bits { data: &[0b1010_0110, 0b0100_0011, 0b1000_0000, 0, 0, 3, 0xFF], at: 0 };
        assert_eq!([b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap()], [0, 1, 2, 3, 6]);
        assert_eq!(b.bits(7 + 16).unwrap(), 0);
        assert_eq!(b.bits(8).unwrap(), 0xFF, "the 03 after two zero bytes isn't data");
        assert!(b.bit().is_err());
    }

    /// The sound's description, as the MP4 wants it, from a frame's own header.
    #[test]
    fn sound_frames_describe_themselves() {
        let frame = [&super::super::ts::adts_header(100)[..], &[0u8; 100]].concat();
        assert_eq!(adts_len(&frame), 107);
        let mut w = super::super::ts::Writer::new(Vec::new(), 1);
        w.video(1000, true, &[0, 0, 1, 0x67, 1, 2, 3, 4, 0, 0, 1, 0x68, 5, 0, 0, 1, 0x65, 6]).unwrap();
        w.audio(0, 1000, &frame).unwrap();
        let chunk = w.finish().unwrap();
        let mut f = Format::default();
        let s = scan(&chunk, Some(&mut f)).unwrap();
        assert_eq!(s.video, vec![(1000, true)]);
        assert_eq!(s.audio[0], vec![1000]);
        assert_eq!((f.sps, f.pps), (vec![0x67, 1, 2, 3, 4], vec![0x68, 5]));
        // AAC-LC, 48 kHz, stereo.
        assert_eq!(f.audio, vec![[0x11, 0x90]]);
    }

    fn ffmpeg() -> Option<PathBuf> {
        crate::recorder::find_ffmpeg(&crate::config::Config::default()).ok()
    }

    fn run(ffmpeg: &Path, args: &[&str]) -> (String, String) {
        let out = crate::recorder::ffmpeg_cmd(ffmpeg).args(["-hide_banner", "-v", "error"]).args(args).output().unwrap();
        (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// What ffmpeg makes of a file's pictures: each one's time and a hash of it
    /// decoded (or, with `copy`, of its bytes as stored).
    fn pictures(ffmpeg: &Path, file: &Path, copy: bool, limit: Option<u32>) -> Vec<(i64, String)> {
        let file = file.to_string_lossy();
        let limit = limit.map(|n| n.to_string());
        let mut args = vec!["-i", &file, "-map", "0:v"];
        if copy {
            args.extend(["-c", "copy"]);
        }
        if let Some(n) = &limit {
            args.extend(["-frames:v", n]);
        }
        args.extend(["-f", "framemd5", "-"]);
        let (out, err) = run(ffmpeg, &args);
        assert!(err.is_empty(), "{file}: {err}");
        out.lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| {
                let f: Vec<&str> = l.split(',').map(str::trim).collect();
                (f[2].parse().unwrap(), f[5].to_string())
            })
            .collect()
    }

    /// Real pictures and sound (made by ffmpeg, so no graphics card is needed) go
    /// through our chunks and the join, and ffmpeg plays back every picture, at
    /// an even pace, with all of the sound: also across a recorder restart, with
    /// the index in front or at the end.
    #[test]
    fn a_joined_clip_plays_back_every_picture_and_all_the_sound() {
        let Some(ffmpeg) = ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("rec_join_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (h264, adts) = (dir.join("v.h264"), dir.join("a.aac"));
        // 4 s at 30 pictures a second, a keyframe every second; 320x180 doesn't
        // divide into whole blocks, so the size has to come from the cropping.
        let (_, err) = run(
            &ffmpeg,
            &["-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=30", "-f", "lavfi", "-i", "sine=f=440:sample_rate=48000"]
                .into_iter()
                .chain(["-t", "4", "-map", "0:v", "-c:v", "libx264", "-bf", "0", "-g", "30", "-sc_threshold", "0"])
                .chain(["-x264-params", "aud=1", "-pix_fmt", "yuv420p", "-f", "h264", &h264.to_string_lossy()])
                .chain(["-t", "4", "-map", "1:a", "-c:a", "aac", "-ac", "2", "-f", "adts", &adts.to_string_lossy()])
                .collect::<Vec<_>>(),
        );
        assert!(err.is_empty(), "{err}");

        // Pictures start at their "new picture" marks; sound frames say how long they are.
        let video = std::fs::read(&h264).unwrap();
        let mut cuts: Vec<usize> = video.windows(4).enumerate().filter(|(_, w)| *w == [0, 0, 1, 9]).map(|(i, _)| i).collect();
        cuts.push(video.len());
        let frames: Vec<&[u8]> = cuts.windows(2).map(|c| &video[c[0]..c[1]]).collect();
        assert_eq!(frames.len(), 120);
        let sound = std::fs::read(&adts).unwrap();
        let mut sounds = Vec::new();
        let mut at = 0;
        while at + 7 <= sound.len() {
            let len = adts_len(&sound[at..]);
            sounds.push(&sound[at..at + len]);
            at += len;
        }
        assert!(sounds.len() >= 186, "{} sound frames", sounds.len());

        // Four chunks of a second each, two sound tracks. The sound starts a
        // little after the picture, and the clock starts over at the third chunk,
        // as it does when the recorder pauses.
        let mut chunks = Vec::new();
        for c in 0..4u64 {
            let stamp = |ticks: u64| if c < 2 { 126_000 + ticks } else { 9_000 + ticks - 180_000 };
            let path = dir.join(format!("seg_{c:08}.ts"));
            let mut w = super::super::ts::Writer::new(File::create(&path).unwrap(), 2);
            for i in c * 30..(c + 1) * 30 {
                let key = nals(frames[i as usize]).any(|n| n[0] & 0x1F == 5);
                assert_eq!(key, i % 30 == 0);
                w.video(stamp(i * 3000), key, frames[i as usize]).unwrap();
            }
            for (k, f) in sounds.iter().enumerate().filter(|(k, _)| (*k as u64 * 1920 / 90_000).min(3) == c) {
                w.audio(0, stamp(900 + k as u64 * 1920), f).unwrap();
                w.audio(1, stamp(900 + k as u64 * 1920), f).unwrap();
            }
            w.finish().unwrap();
            chunks.push(path);
        }

        let original = pictures(&ffmpeg, &h264, false, None);
        assert_eq!(original.len(), 120);
        for index_first in [true, false] {
            let out = dir.join(format!("out_{index_first}.mp4"));
            join(&chunks, &out, index_first).unwrap();

            let got = pictures(&ffmpeg, &out, false, None);
            assert_eq!(got.iter().map(|p| &p.1).collect::<Vec<_>>(), original.iter().map(|p| &p.1).collect::<Vec<_>>(), "the pictures, decoded");
            assert_eq!(got.iter().map(|p| p.0).collect::<Vec<_>>(), (0..120).collect::<Vec<_>>(), "one picture every 30th of a second");
            let (length, w, h) = crate::clips::mp4_info(&out).unwrap();
            assert_eq!((w, h), (320, 180));
            assert!((length - 4.0).abs() < 0.05, "{length} s");

            // Both sound tracks decode, to as much sound as went in.
            for track in ["0:a:0", "0:a:1"] {
                let pcm = crate::recorder::ffmpeg_cmd(&ffmpeg)
                    .args(["-hide_banner", "-v", "error", "-i"])
                    .arg(&out)
                    .args(["-map", track, "-f", "s16le", "-ac", "1", "-"])
                    .output()
                    .unwrap();
                assert!(pcm.stderr.is_empty(), "{}", String::from_utf8_lossy(&pcm.stderr));
                let (samples, want) = (pcm.stdout.len() as i64 / 2, sounds.len() as i64 * 1024);
                assert!((samples - want).abs() <= 2048, "{samples} samples decoded of {want}");
            }

            // The index is where it was asked for.
            let bytes = std::fs::read(&out).unwrap();
            let find = |kind: &[u8]| bytes.windows(4).position(|w| w == kind).unwrap();
            assert_eq!(find(b"moov") < find(b"mdat"), index_first);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Chunks from a real session join to the same thing as ffmpeg's join of them:
    /// `REC_TEST_CHUNKS=<folder of seg_*.ts> cargo test joins_like_ffmpeg -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn joins_like_ffmpeg() {
        let folder = PathBuf::from(std::env::var("REC_TEST_CHUNKS").expect("REC_TEST_CHUNKS"));
        let ffmpeg = ffmpeg().expect("ffmpeg");
        let mut chunks: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ts")).collect();
        chunks.sort();
        let dir = std::env::temp_dir().join(format!("rec_join_real_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bytes: u64 = chunks.iter().map(|c| std::fs::metadata(c).unwrap().len()).sum();
        println!("{} chunks, {:.1} MB", chunks.len(), bytes as f64 / 1048576.0);

        let ours = dir.join("ours.mp4");
        for index_first in [true, false, true] {
            let t = std::time::Instant::now();
            join(&chunks, &ours, index_first).unwrap();
            println!("joined in {:.3} s (index {})", t.elapsed().as_secs_f64(), if index_first { "in front" } else { "at the end" });
        }
        let theirs = dir.join("ffmpeg.mp4");
        // The list Rec gives ffmpeg: each chunk, and how long it is (the time to
        // the next one's first picture), without which ffmpeg leaves a hitch at
        // every chunk boundary.
        let starts: Vec<u64> = chunks.iter().map(|c| crate::buffer::first_video_pts(c).unwrap()).collect();
        let mut list = String::new();
        for (n, c) in chunks.iter().enumerate() {
            list.push_str(&format!("file '{}'\n", c.to_string_lossy().replace('\\', "/")));
            if let Some(next) = starts.get(n + 1).filter(|next| (1..=450_000).contains(&next.wrapping_sub(starts[n]))) {
                list.push_str(&format!("duration {:.6}\n", (next - starts[n]) as f64 / 90_000.0));
            }
        }
        let list_file = dir.join("list.txt");
        std::fs::write(&list_file, list).unwrap();
        let t = std::time::Instant::now();
        let (_, err) = run(&ffmpeg, &["-y", "-f", "concat", "-safe", "0", "-i", &list_file.to_string_lossy(), "-map", "0", "-c", "copy", "-movflags", "+faststart", &theirs.to_string_lossy()]);
        println!("ffmpeg joined in {:.3} s {err}", t.elapsed().as_secs_f64());

        // The same number of pictures, at the same times; the first few seconds
        // decode to the same pictures; the whole clip decodes without complaint.
        let (a, b) = (pictures(&ffmpeg, &ours, true, None), pictures(&ffmpeg, &theirs, true, None));
        println!("{} pictures in ours, {} in ffmpeg's", a.len(), b.len());
        assert_eq!(a.len(), b.len());
        let step = |p: &[(i64, String)]| p.windows(2).map(|w| w[1].0 - w[0].0).collect::<Vec<_>>();
        let uneven = |steps: &[i64]| steps.iter().filter(|s| **s != steps[0]).count();
        let (ours_steps, their_steps) = (step(&a), step(&b));
        println!("time between pictures: {} ticks; uneven: {} in ours, {} in ffmpeg's", ours_steps[0], uneven(&ours_steps), uneven(&their_steps));
        assert!(ours_steps == their_steps, "time between pictures differs");
        let same = pictures(&ffmpeg, &ours, false, Some(200)) == pictures(&ffmpeg, &theirs, false, Some(200));
        assert!(same, "the first 200 pictures decode differently");
        let (_, err) = run(&ffmpeg, &["-i", &ours.to_string_lossy(), "-map", "0", "-f", "null", "-"]);
        assert!(err.is_empty(), "{err}");
        // Each sound track holds the same frames.
        for track in 0..3 {
            let map = format!("0:a:{track}");
            let hash = |f: &Path| run(&ffmpeg, &["-i", &f.to_string_lossy(), "-map", &map, "-c", "copy", "-f", "md5", "-"]);
            let (ours, theirs) = (hash(&ours), hash(&theirs));
            println!("sound track {track}: {} / {}", ours.0.trim(), theirs.0.trim());
            if ours.0.is_empty() && theirs.0.is_empty() {
                continue; // no such track
            }
            assert_eq!(ours.0, theirs.0, "sound track {track}");
        }
        let (length, w, h) = crate::clips::mp4_info(&ours).unwrap();
        let (length2, w2, h2) = crate::clips::mp4_info(&theirs).unwrap();
        println!("ours {length:.3} s {w}x{h}, ffmpeg's {length2:.3} s {w2}x{h2}");
        assert_eq!((w, h), (w2, h2));
        assert!((length - length2).abs() < 0.05);
        if std::env::var("REC_TEST_KEEP").is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            println!("kept {}", dir.display());
        }
    }
}
