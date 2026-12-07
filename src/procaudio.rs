//! Records one app's sound and nothing else (WASAPI process loopback, Windows 10
//! 2004+). That's how game audio leaves out Discord, music and notifications: we
//! capture the game's process tree only. Delivers 48 kHz stereo straight into an
//! audio `Source`, so the rest of the pipeline doesn't know the difference.

use anyhow::{Context, Result, anyhow};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, implement};

/// A running capture of one process tree. Stops when dropped.
pub struct Capture {
    pub pid: u32,
    stop: Arc<AtomicBool>,
    pub broken: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Starts capturing `pid` (and its children) into `push`. Returns once the stream is
/// running, or the error if Windows refused.
pub fn start(pid: u32, push: impl Fn(&[f32]) + Send + 'static) -> Result<Capture> {
    let stop = Arc::new(AtomicBool::new(false));
    let broken = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = channel::<Result<()>>();
    let (s, b) = (stop.clone(), broken.clone());
    let thread = std::thread::Builder::new()
        .name("game audio (app)".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Err(e) = run(pid, &push, &s, &ready_tx) {
                let _ = ready_tx.send(Err(anyhow!("{e:#}")));
                b.store(true, Ordering::Relaxed);
            }
            unsafe { CoUninitialize() };
        })?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(Capture { pid, stop, broken, thread: Some(thread) }),
        Ok(Err(e)) => {
            stop.store(true, Ordering::Relaxed);
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err(anyhow!("audio for that app didn't start in time"))
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

fn run(pid: u32, push: &impl Fn(&[f32]), stop: &AtomicBool, ready: &Sender<Result<()>>) -> Result<()> {
    unsafe {
        // "Capture this process tree" goes in as a blob in a PROPVARIANT. The blob
        // points at our stack, so the PROPVARIANT must never be cleared/freed.
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        let mut pv = ManuallyDrop::new(PROPVARIANT::default());
        {
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &params as *const _ as *mut u8,
            };
        }

        let (tx, rx) = channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv as *const _), &handler)
            .context("process audio capture isn't available (needs Windows 10 2004 or newer)")?;
        rx.recv_timeout(Duration::from_secs(5)).context("Windows didn't answer the audio request")?;
        let mut hr = windows::core::HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok().context("Windows refused to capture that app's audio")?;
        let client: IAudioClient = unk.context("no audio client")?.cast()?;

        // 48 kHz stereo 16-bit; Windows converts from whatever the app plays.
        let wf = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: crate::audio::RATE,
            nAvgBytesPerSec: crate::audio::RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            200_000, // 20 ms in 100 ns units
            0,
            &wf,
            None,
        )?;
        let event: HANDLE = CreateEventW(None, false, false, None)?;
        let result = (|| -> Result<()> {
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            let _ = ready.send(Ok(()));

            let mut out: Vec<f32> = Vec::with_capacity(4096);
            while !stop.load(Ordering::Relaxed) {
                // Woken per packet; the timeout just lets us notice `stop`.
                if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                    continue;
                }
                loop {
                    let n = capture.GetNextPacketSize()?;
                    if n == 0 {
                        break;
                    }
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    out.clear();
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        out.resize(frames as usize * 2, 0.0);
                    } else {
                        let s = std::slice::from_raw_parts(data as *const i16, frames as usize * 2);
                        out.extend(s.iter().map(|&v| v as f32 / 32768.0));
                    }
                    capture.ReleaseBuffer(frames)?;
                    push(&out);
                }
            }
            let _ = client.Stop();
            Ok(())
        })();
        let _ = CloseHandle(event);
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn windows_accepts_a_process_capture() {
        // Our own process: silent, but the stream must start and deliver packets.
        let got = Arc::new(AtomicUsize::new(0));
        let g = got.clone();
        let cap = super::start(std::process::id(), move |s| {
            g.fetch_add(s.len(), Ordering::Relaxed);
        })
        .expect("process loopback should start");
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(!cap.broken.load(Ordering::Relaxed));
        drop(cap);
        eprintln!("samples in 400ms: {}", got.load(Ordering::Relaxed));
    }
}
