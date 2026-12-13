//! Writes MPEG-TS: one H.264 video stream plus up to three AAC (ADTS) tracks.
//!
//! Just what the buffer's chunks need, nothing else: each chunk opens with the
//! tables (PAT, PMT) and a keyframe, so any run of chunks joins into a clip with a
//! plain stream copy.

use std::io::{self, Write};

/// Timestamps are in 90 kHz ticks.
pub const CLOCK: u64 = 90_000;
/// Samples in one AAC frame.
pub const AAC_FRAME: u64 = 1024;

const PACKET: usize = 188;
const PMT_PID: u16 = 0x1000;
const VIDEO_PID: u16 = 0x100;
const AUDIO_PID: u16 = 0x101;
/// How far the clock reference runs behind the timestamps (players buffer this much).
const PCR_DELAY: u64 = CLOCK * 7 / 10;
/// Tables are repeated this often, so a player can start mid-file.
const TABLE_EVERY: u64 = CLOCK / 2;

pub struct Writer<W: Write> {
    out: W,
    tracks: usize,
    /// Continuity counters: PAT, PMT, video, then the audio tracks.
    cc: [u8; 6],
    buf: Vec<u8>,
    tables_at: Option<u64>,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W, audio_tracks: usize) -> Self {
        Self { out, tracks: audio_tracks.min(3), cc: [0; 6], buf: Vec::with_capacity(256 * 1024), tables_at: None }
    }

    /// One encoded picture (Annex B: start codes, parameter sets in front of keyframes).
    pub fn video(&mut self, pts: u64, key: bool, data: &[u8]) -> io::Result<()> {
        self.buf.clear();
        if key || self.tables_at.is_none_or(|t| pts >= t + TABLE_EVERY) {
            self.tables();
            self.tables_at = Some(pts);
        }
        self.pes(VIDEO_PID, 2, 0xE0, pts, Some(pts.saturating_sub(PCR_DELAY)), key, data, false);
        self.out.write_all(&self.buf)
    }

    /// One AAC frame with its ADTS header.
    pub fn audio(&mut self, track: usize, pts: u64, data: &[u8]) -> io::Result<()> {
        if track >= self.tracks {
            return Ok(());
        }
        self.buf.clear();
        self.pes(AUDIO_PID + track as u16, 3 + track, 0xC0 + track as u8, pts, None, false, data, true);
        self.out.write_all(&self.buf)
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }

    fn tables(&mut self) {
        // PAT: program 1 is described by the PMT.
        let mut pat = vec![0x00, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00];
        pat.extend_from_slice(&[0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8]);
        self.section(0, 0, pat);

        // PMT: the streams, video first (it carries the clock).
        let mut pmt = vec![0x02, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00];
        pmt.extend_from_slice(&[0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0x00]);
        pmt.extend_from_slice(&[0x1B, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0x00]);
        for t in 0..self.tracks as u16 {
            let pid = AUDIO_PID + t;
            pmt.extend_from_slice(&[0x0F, 0xE0 | (pid >> 8) as u8, pid as u8, 0xF0, 0x00]);
        }
        self.section(PMT_PID, 1, pmt);
    }

    /// Finishes a table (length, checksum) and puts it in one packet.
    fn section(&mut self, pid: u16, cc: usize, mut s: Vec<u8>) {
        let len = s.len() - 3 + 4; // everything after the length field, checksum included
        s[1] = 0xB0 | (len >> 8) as u8;
        s[2] = len as u8;
        let crc = crc32(&s);
        s.extend_from_slice(&crc.to_be_bytes());

        let start = self.buf.len();
        self.buf.extend_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | self.cc[cc], 0x00]);
        self.cc[cc] = (self.cc[cc] + 1) & 0x0F;
        self.buf.extend_from_slice(&s);
        self.buf.resize(start + PACKET, 0xFF);
    }

    /// Wraps `payload` in a PES packet and cuts it into transport packets.
    #[allow(clippy::too_many_arguments)]
    fn pes(&mut self, pid: u16, cc: usize, stream_id: u8, pts: u64, pcr: Option<u64>, key: bool, payload: &[u8], sized: bool) {
        let mut head = [0u8; 14];
        head[2] = 1;
        head[3] = stream_id;
        // Video leaves the length open (a picture can be bigger than 64 KiB).
        let len = if sized { (payload.len() + 8).min(0xFFFF) as u16 } else { 0 };
        head[4..6].copy_from_slice(&len.to_be_bytes());
        head[6] = 0x84; // data starts at the beginning of the payload
        head[7] = 0x80; // a PTS follows (no B-frames, so no separate DTS)
        head[8] = 5;
        head[9] = 0x21 | ((pts >> 29) & 0x0E) as u8;
        head[10] = (pts >> 22) as u8;
        head[11] = 0x01 | ((pts >> 14) & 0xFE) as u8;
        head[12] = (pts >> 7) as u8;
        head[13] = 0x01 | ((pts << 1) & 0xFE) as u8;

        let total = head.len() + payload.len();
        self.buf.reserve(total + (total / 184 + 2) * 4 + 184);
        let mut pos = 0;
        while pos < total {
            let first = pos == 0;
            let left = total - pos;
            let flags = if first { (key as u8) << 6 | (pcr.is_some() as u8) << 4 } else { 0 };
            // The adaptation field: flags and clock on the first packet, and padding
            // on the last so every packet is exactly 188 bytes.
            let mut af = match (flags != 0, first && pcr.is_some()) {
                (false, _) => 0,
                (true, false) => 2,
                (true, true) => 8,
            };
            if left < 184 - af {
                af = 184 - left;
            }
            let start = self.buf.len();
            self.buf.push(0x47);
            self.buf.push((first as u8) << 6 | (pid >> 8) as u8);
            self.buf.push(pid as u8);
            self.buf.push(if af > 0 { 0x30 } else { 0x10 } | self.cc[cc]);
            self.cc[cc] = (self.cc[cc] + 1) & 0x0F;
            if af > 0 {
                self.buf.push((af - 1) as u8);
                if af > 1 {
                    self.buf.push(flags);
                    if let Some(p) = pcr.filter(|_| first) {
                        let p = p & 0x1_FFFF_FFFF;
                        self.buf.extend_from_slice(&[(p >> 25) as u8, (p >> 17) as u8, (p >> 9) as u8, (p >> 1) as u8, ((p & 1) << 7) as u8 | 0x7E, 0]);
                    }
                    self.buf.resize(start + 4 + af, 0xFF);
                }
            }
            let take = 184 - af;
            // What's left of the PES header first, then the payload.
            let of_head = head.len().saturating_sub(pos).min(take);
            self.buf.extend_from_slice(&head[pos.min(head.len())..][..of_head]);
            let at = (pos + of_head).saturating_sub(head.len());
            self.buf.extend_from_slice(&payload[at..at + take - of_head]);
            pos += take;
            debug_assert_eq!(self.buf.len(), start + PACKET);
        }
    }
}

/// The 7-byte ADTS header for a raw AAC-LC frame of `payload` bytes (48 kHz stereo).
pub fn adts_header(payload: usize) -> [u8; 7] {
    let len = payload + 7;
    [0xFF, 0xF1, 0x4C, 0x80 | (len >> 11) as u8, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC]
}

/// CRC-32/MPEG-2, as the tables use.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_the_standard() {
        // The well-known check value for CRC-32/MPEG-2.
        assert_eq!(crc32(b"123456789"), 0x0376_E6E7);
    }

    /// Every packet is 188 bytes and starts with the sync byte, each stream's
    /// counter goes up by one, and the payload comes back out byte for byte.
    #[test]
    fn packets_are_well_formed_and_carry_the_payload() {
        let mut w = Writer::new(Vec::new(), 2);
        let video: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let audio: Vec<u8> = (0..300u32).map(|i| (i * 3) as u8).collect();
        w.video(126_000, true, &video).unwrap();
        w.audio(0, 126_000, &audio).unwrap();
        w.audio(1, 126_000, &audio).unwrap();
        w.video(127_500, false, &video[..183]).unwrap();
        w.video(129_000, false, &video[..170]).unwrap();
        let out = w.finish().unwrap();
        assert_eq!(out.len() % PACKET, 0);

        let mut last_cc = std::collections::HashMap::new();
        let mut payloads: std::collections::HashMap<u16, Vec<u8>> = Default::default();
        for p in out.chunks(PACKET) {
            assert_eq!(p[0], 0x47);
            let pid = ((p[1] & 0x1F) as u16) << 8 | p[2] as u16;
            let cc = p[3] & 0x0F;
            if let Some(prev) = last_cc.insert(pid, cc) {
                assert_eq!(cc, (prev + 1) & 0x0F, "pid {pid:#x}");
            }
            let body = if p[3] & 0x20 != 0 { 5 + p[4] as usize } else { 4 };
            assert!(body <= PACKET);
            payloads.entry(pid).or_default().extend_from_slice(&p[body..]);
        }
        // Three pictures: strip each 14-byte PES header and compare.
        let v = &payloads[&VIDEO_PID];
        assert_eq!(v.len(), 14 * 3 + 5000 + 183 + 170);
        assert_eq!(&v[..4], &[0, 0, 1, 0xE0]);
        assert_eq!(&v[14..14 + 5000], &video[..]);
        let a = &payloads[&AUDIO_PID];
        assert_eq!(&a[..4], &[0, 0, 1, 0xC0]);
        assert_eq!(u16::from_be_bytes([a[4], a[5]]) as usize, 300 + 8);
        assert_eq!(&a[14..], &audio[..]);
        assert_eq!(&payloads[&(AUDIO_PID + 1)][14..], &audio[..]);
    }

    #[test]
    fn adts_header_holds_the_frame_length() {
        let h = adts_header(505);
        let len = ((h[3] & 3) as usize) << 11 | (h[4] as usize) << 3 | (h[5] >> 5) as usize;
        assert_eq!(len, 512);
        assert_eq!(h[0], 0xFF);
        assert_eq!(h[1] & 0xF0, 0xF0);
    }
}
