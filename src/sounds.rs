//! Sound effects: real recordings (CC0, see assets/sounds/CREDITS.txt) embedded in
//! the exe and played with PlaySound straight from memory, so there's nothing to
//! load from disk and no audio engine running. Put your own `<name>.wav` in
//! %APPDATA%\Clipr\sounds to replace one (saved, kill, copied, error).

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Sound {
    /// You pressed the clip hotkey: a soft confirm chime.
    Saved,
    /// An auto clip of a kill: short, quieter click.
    Kill,
    /// Copied / ready to paste.
    Copied,
    Error,
}

impl Sound {
    pub fn from_name(s: &str) -> Option<Sound> {
        Some(match s {
            "saved" => Sound::Saved,
            "kill" => Sound::Kill,
            "copied" => Sound::Copied,
            "error" => Sound::Error,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Sound::Saved => "saved",
            Sound::Kill => "kill",
            Sound::Copied => "copied",
            Sound::Error => "error",
        }
    }
    fn builtin(self) -> &'static [u8] {
        match self {
            Sound::Saved => include_bytes!("../assets/sounds/saved.wav"),
            Sound::Kill => include_bytes!("../assets/sounds/kill.wav"),
            Sound::Copied => include_bytes!("../assets/sounds/copied.wav"),
            Sound::Error => include_bytes!("../assets/sounds/error.wav"),
        }
    }
}

/// Volume-scaled copies, kept for the life of the process: PlaySound reads the
/// buffer while it plays asynchronously, so it must never be freed. Volume is
/// quantized to 5% steps, which bounds this to a few MB at the very worst.
type Key = (Sound, u32, u64);
static CACHE: Mutex<Option<HashMap<Key, &'static [u8]>>> = Mutex::new(None);

pub fn play(sound: Sound, volume: f32) {
    let step = (volume.clamp(0.0, 1.0) * 20.0).round() as u32;
    if step == 0 {
        return;
    }
    let custom_path = crate::config::app_dir().join("sounds").join(format!("{}.wav", sound.name()));
    let custom = std::fs::metadata(&custom_path).ok().filter(|m| m.len() > 44 && m.len() < 8 << 20);
    let stamp = custom
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64 ^ custom.as_ref().map(|m| m.len()).unwrap_or(0))
        .unwrap_or(0);
    let buf = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let cache = cache.get_or_insert_with(HashMap::new);
        *cache.entry((sound, step, stamp)).or_insert_with(|| {
            let wav = custom.and_then(|_| std::fs::read(&custom_path).ok()).unwrap_or_else(|| sound.builtin().to_vec());
            Box::leak(scaled(wav, step as f32 / 20.0).into_boxed_slice())
        })
    };
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    unsafe { PlaySoundW(buf.as_ptr() as *const u16, std::ptr::null_mut(), SND_MEMORY | SND_ASYNC | SND_NODEFAULT) };
}

/// Scales 16-bit PCM samples in a WAV file. Anything else plays at full volume.
fn scaled(mut wav: Vec<u8>, gain: f32) -> Vec<u8> {
    if gain >= 0.999 || wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav;
    }
    let (mut at, mut pcm16) = (12usize, false);
    while at + 8 <= wav.len() {
        let id = [wav[at], wav[at + 1], wav[at + 2], wav[at + 3]];
        let len = u32::from_le_bytes([wav[at + 4], wav[at + 5], wav[at + 6], wav[at + 7]]) as usize;
        let body = at + 8;
        let end = (body + len).min(wav.len());
        if &id == b"fmt " && end >= body + 16 {
            let format = u16::from_le_bytes([wav[body], wav[body + 1]]);
            let bits = u16::from_le_bytes([wav[body + 14], wav[body + 15]]);
            pcm16 = (format == 1 || format == 0xFFFE) && bits == 16;
        } else if &id == b"data" && pcm16 {
            for s in wav[body..end].chunks_exact_mut(2) {
                let v = (i16::from_le_bytes([s[0], s[1]]) as f32 * gain) as i16;
                s.copy_from_slice(&v.to_le_bytes());
            }
            break;
        }
        at = body + len + (len & 1);
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_pcm16_and_scale() {
        for s in [Sound::Saved, Sound::Kill, Sound::Copied, Sound::Error] {
            let wav = s.builtin().to_vec();
            let half = scaled(wav.clone(), 0.5);
            assert_eq!(wav.len(), half.len());
            assert_ne!(wav, half, "{s:?} wasn't scaled (not 16-bit PCM?)");
        }
    }
}
