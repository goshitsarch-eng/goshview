//! Windows system audio loopback capture via WASAPI (`IAudioClient` +
//! `AUDCLNT_STREAMFLAGS_LOOPBACK`).

#![allow(unsafe_code)]

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use goshview_media::BoxError;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};

use crate::{AudioCapture, AudioChunk, CHANNELS, SAMPLE_RATE};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

#[derive(Debug)]
pub struct WasapiError(String);

impl fmt::Display for WasapiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for WasapiError {}

struct OwnedChunk {
    samples: Vec<f32>,
    captured: Instant,
    discontinuity: bool,
}

/// Captures what Windows is currently playing on the default output device.
pub struct WasapiCapture {
    stop: Arc<AtomicBool>,
    inbox: Receiver<OwnedChunk>,
    current: Vec<f32>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiCapture {
    pub fn start() -> Result<Self, BoxError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel::<OwnedChunk>(32);
        let stop_bg = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || capture_loop(&stop_bg, &tx))
            .map_err(|e| {
                Box::new(WasapiError(format!("cannot spawn audio thread: {e}"))) as BoxError
            })?;
        Ok(Self {
            stop,
            inbox: rx,
            current: Vec::new(),
            thread: Some(thread),
        })
    }
}

impl Drop for WasapiCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl AudioCapture for WasapiCapture {
    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk<'_>>, BoxError> {
        match self.inbox.recv_timeout(timeout) {
            Ok(chunk) => {
                self.current = chunk.samples;
                Ok(Some(AudioChunk {
                    samples: &self.current,
                    captured: chunk.captured,
                    discontinuity: chunk.discontinuity,
                }))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Box::new(WasapiError(
                "WASAPI loopback capture stopped".into(),
            ))),
        }
    }
}

fn capture_loop(stop: &AtomicBool, tx: &SyncSender<OwnedChunk>) {
    // SAFETY: COM is initialized on this dedicated audio capture thread and uninitialized before exit.
    let com_ok = unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        hr.is_ok()
    };
    while !stop.load(Ordering::Acquire) {
        let result = run_endpoint(stop, tx);
        if stop.load(Ordering::Acquire) {
            break;
        }
        // Re-acquire after default device change or transient audio service error.
        let wait_ms = match result {
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => 50,
            _ => 300,
        };
        let steps = wait_ms / 25;
        for _ in 0..steps {
            if stop.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    if com_ok {
        // SAFETY: paired with CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
}

fn run_endpoint(stop: &AtomicBool, tx: &SyncSender<OwnedChunk>) -> windows::core::Result<()> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * (CHANNELS as u32) * 4,
        nBlockAlign: (CHANNELS as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    // SAFETY: all WASAPI COM interfaces are created, used, and released on this thread.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;

        let mut next_discontinuity = true;
        let outcome = loop {
            if stop.load(Ordering::Acquire) {
                break Ok(());
            }
            let packet_frames = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => break Err(e),
            };
            if packet_frames == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let mut data_ptr = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut buf_flags = 0u32;
            if let Err(e) =
                capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
            {
                break Err(e);
            }
            let captured = Instant::now();
            let sample_count = (num_frames as usize) * CHANNELS;
            let samples =
                if (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    vec![0.0f32; sample_count]
                } else {
                    std::slice::from_raw_parts(data_ptr.cast::<f32>(), sample_count).to_vec()
                };
            let discontinuity = next_discontinuity
                || (buf_flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
            next_discontinuity = false;
            let _ = capture.ReleaseBuffer(num_frames);

            if !samples.is_empty() {
                let _ = tx.try_send(OwnedChunk {
                    samples,
                    captured,
                    discontinuity,
                });
            }
        };
        let _ = client.Stop();
        outcome
    }
}
