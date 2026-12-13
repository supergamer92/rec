//! AAC encoding with the encoder that ships with Windows (Media Foundation).
//! 48 kHz stereo in, ADTS frames (1024 samples each) out.

use super::ts::adts_header;
use anyhow::{Context, Result, anyhow};
use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFSTARTUP_LITE, MFStartup, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

const RATE: u32 = crate::audio::RATE;
/// Bytes a second of AAC: 192 kbit/s (the encoder takes 96, 128, 160 or 192).
const BYTES_PER_SECOND: u32 = 24_000;
/// How many samples later than it went in a sound comes out of a decoder, counting
/// from the first frame. None with this encoder (measured: see the test); the
/// engine's timestamps would be moved back by it.
pub const DELAY: u64 = 0;

pub struct Aac {
    mft: IMFTransform,
    /// Where the encoder puts its output; emptied and used again every time.
    out: IMFSample,
    out_buffer: IMFMediaBuffer,
    /// The encoder writes ADTS headers itself (else we add them).
    adts: bool,
    /// Output not yet cut into frames.
    pending: Vec<u8>,
    bytes: Vec<u8>,
    fed: i64,
}

// Created and used on the audio thread only.
unsafe impl Send for Aac {}

fn audio_type(format: &windows::core::GUID) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, format)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        Ok(t)
    }
}

impl Aac {
    /// The calling thread must have COM initialised.
    pub fn new() -> Result<Self> {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        });
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER).context("Windows' AAC encoder isn't available")?;
            let input = audio_type(&MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 4)?;
            mft.SetInputType(0, &input, 0).context("AAC encoder input format")?;
            // Ask for ADTS framing; fall back to raw frames (we add the headers).
            let mut adts = true;
            let mut result = Ok(());
            for payload in [1u32, 0] {
                let output = audio_type(&MFAudioFormat_AAC)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, BYTES_PER_SECOND)?;
                output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, payload)?;
                output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
                result = mft.SetOutputType(0, &output, 0);
                adts = payload == 1;
                if result.is_ok() {
                    break;
                }
            }
            result.context("AAC encoder output format")?;
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            let out_buffer = MFCreateMemoryBuffer(mft.GetOutputStreamInfo(0)?.cbSize.max(8192))?;
            let out = MFCreateSample()?;
            out.AddBuffer(&out_buffer)?;
            Ok(Self { mft, out, out_buffer, adts, pending: Vec::new(), bytes: Vec::new(), fed: 0 })
        }
    }

    /// Feeds interleaved stereo samples; `frame` gets each finished ADTS frame.
    pub fn encode(&mut self, pcm: &[f32], mut frame: impl FnMut(&[u8])) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.bytes.clear();
        for &s in pcm {
            self.bytes.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
        }
        unsafe {
            let buffer = MFCreateMemoryBuffer(self.bytes.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let mut p = std::ptr::null_mut();
            buffer.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(self.bytes.as_ptr(), p, self.bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(self.bytes.len() as u32)?;
            let frames = (pcm.len() / 2) as i64;
            sample.SetSampleTime(self.fed * 10_000_000 / RATE as i64)?;
            sample.SetSampleDuration(frames * 10_000_000 / RATE as i64)?;
            self.fed += frames;
            self.mft.ProcessInput(0, &sample, 0).context("AAC encoder input")?;

            loop {
                self.out_buffer.SetCurrentLength(0)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(self.out.clone())),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.mft.ProcessOutput(0, &mut buffers, &mut status);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pSample);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(anyhow!("AAC encoder output: {e}")),
                }
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                self.out_buffer.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p, len as usize);
                if self.adts {
                    self.pending.extend_from_slice(data);
                } else if !data.is_empty() {
                    self.pending.extend_from_slice(&adts_header(data.len()));
                    self.pending.extend_from_slice(data);
                }
                self.out_buffer.Unlock()?;
            }
        }
        // Cut what's ready into frames (each header holds its frame's length).
        let mut at = 0;
        while self.pending.len() - at >= 7 {
            let h = &self.pending[at..];
            if h[0] != 0xFF || h[1] & 0xF0 != 0xF0 {
                at += 1; // not a header: resync
                continue;
            }
            let len = ((h[3] & 3) as usize) << 11 | (h[4] as usize) << 3 | (h[5] >> 5) as usize;
            if len < 7 {
                at += 1;
                continue;
            }
            if self.pending.len() - at < len {
                break;
            }
            frame(&self.pending[at..at + len]);
            at += len;
        }
        self.pending.drain(..at);
        Ok(())
    }
}
