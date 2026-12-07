//! "Hear my mic": plays the microphone back through your speakers/headphones live,
//! using the same device selection and volume as recording, and reports its level
//! for the meter in Settings. Only runs while you have it switched on.

use crate::audio::{self, Kind, RATE};
use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Monitor {
    pub device: String,
    stop: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    level: Arc<AtomicU32>,
}

impl Monitor {
    pub fn start(device: &str, volume: f32) -> Result<Monitor> {
        let stop = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let level = Arc::new(AtomicU32::new(0f32.to_bits()));
        let src = audio::spawn_source(Kind::Mic(device.to_string()), stop.clone());

        let out = cpal::default_host().default_output_device().context("no speakers or headphones found")?;
        let config = out.default_output_config().context("can't read the output device format")?;
        let (rate, channels) = (config.sample_rate().0, config.channels() as usize);
        let format = config.sample_format();

        // The playback stream lives on its own thread (cpal streams can't move
        // between threads) until `stop` is set.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let (stop2, volume2, level2) = (stop.clone(), volume.clone(), level.clone());
        std::thread::spawn(move || {
            let mut player = Player { src, step: RATE as f64 / rate as f64, pos: 0.0, buf: Vec::new(), peak: 0.0 };
            let err = |e| crate::log!("mic monitor: {e}");
            let stream = match format {
                cpal::SampleFormat::F32 => out.build_output_stream(
                    &config.config(),
                    move |data: &mut [f32], _| player.fill(data, channels, &volume2, &level2, |s| s),
                    err,
                    None,
                ),
                cpal::SampleFormat::I16 => out.build_output_stream(
                    &config.config(),
                    move |data: &mut [i16], _| player.fill(data, channels, &volume2, &level2, |s| (s * 32767.0) as i16),
                    err,
                    None,
                ),
                f => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("unsupported output format {f:?}")));
                    return;
                }
            };
            let stream = match stream.map_err(anyhow::Error::from).and_then(|s| s.play().map(|_| s).map_err(Into::into)) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            while !stop2.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
            drop(stream);
        });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                return Err(e.context("can't play to your speakers"));
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                bail!("speakers didn't respond");
            }
        }
        Ok(Monitor { device: device.to_string(), stop, volume, level })
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
    }

    /// Peak level since the last call, 0..1.
    pub fn take_level(&self) -> f32 {
        f32::from_bits(self.level.swap(0f32.to_bits(), Ordering::Relaxed))
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Pulls 48 kHz stereo from the mic source and resamples (linear) to the device.
struct Player {
    src: Arc<audio::Source>,
    step: f64,
    pos: f64,
    buf: Vec<f32>,
    peak: f32,
}

impl Player {
    fn fill<T: Copy>(&mut self, data: &mut [T], channels: usize, volume: &AtomicU32, level: &AtomicU32, conv: impl Fn(f32) -> T) {
        let frames = data.len() / channels.max(1);
        let need = ((frames as f64 * self.step).ceil() as usize + 2) * 2;
        if self.buf.len() < need {
            // ~40 ms backlog max: low enough to feel live, enough to absorb jitter.
            let want = need - self.buf.len();
            self.src.take_live(&mut self.buf, want, RATE as usize * 2 * 40 / 1000);
        }
        let vol = f32::from_bits(volume.load(Ordering::Relaxed));
        let avail = self.buf.len() / 2;
        let mut peak = self.peak;
        for f in 0..frames {
            let i = self.pos as usize;
            let (l, r) = if i + 1 < avail {
                let t = (self.pos - i as f64) as f32;
                let at = |k: usize, c: usize| self.buf[k * 2 + c];
                (at(i, 0) + (at(i + 1, 0) - at(i, 0)) * t, at(i, 1) + (at(i + 1, 1) - at(i, 1)) * t)
            } else {
                (0.0, 0.0) // ran dry: silence rather than a stutter loop
            };
            let (l, r) = ((l * vol).clamp(-1.0, 1.0), (r * vol).clamp(-1.0, 1.0));
            peak = peak.max(l.abs()).max(r.abs());
            let frame = &mut data[f * channels..(f + 1) * channels];
            for (c, s) in frame.iter_mut().enumerate() {
                *s = conv(match c {
                    0 => l,
                    1 => r,
                    _ => 0.0,
                });
            }
            if i + 1 < avail {
                self.pos += self.step;
            }
        }
        let used = (self.pos as usize).min(avail);
        self.buf.drain(..used * 2);
        self.pos -= used as f64;
        self.peak = 0.0;
        let prev = f32::from_bits(level.load(Ordering::Relaxed));
        level.store(prev.max(peak).to_bits(), Ordering::Relaxed);
    }
}
