//! macOS system audio loopback capture via ScreenCaptureKit audio output.

#![allow(unsafe_code)]

use std::error::Error as StdError;
use std::ffi::{CStr, c_char, c_void};
use std::fmt;
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use goshview_media::BoxError;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::NSArray;

use crate::{AudioCapture, AudioChunk, CHANNELS, SAMPLE_RATE};

#[derive(Debug)]
pub struct MacAudioError(String);

impl fmt::Display for MacAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for MacAudioError {}

fn err(msg: impl Into<String>) -> BoxError {
    Box::new(MacAudioError(msg.into()))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList2 {
    number_buffers: u32,
    buffers: [AudioBuffer; 2],
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sbuf: *const CMSampleBuffer,
        buffer_list_size_needed_out: *mut usize,
        buffer_list_out: *mut c_void,
        buffer_list_size: usize,
        block_buffer_structure_allocator: *const c_void,
        block_buffer_memory_allocator: *const c_void,
        flags: u32,
        block_buffer_out: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

struct OwnedChunk {
    samples: Vec<f32>,
    captured: Instant,
    discontinuity: bool,
}

struct DelegateIvars {
    tx: Mutex<SyncSender<OwnedChunk>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "GoshviewMacAudioDelegate"]
    #[ivars = DelegateIvars]
    struct AudioDelegate;

    impl AudioDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: *mut AnyObject,
            sample_buffer: *const CMSampleBuffer,
            output_type: isize,
        ) {
            // SCStreamOutputTypeAudio == 1
            if output_type != 1 || sample_buffer.is_null() {
                return;
            }
            if let Some(samples) = extract_f32_stereo(sample_buffer) {
                let tx = self
                    .ivars()
                    .tx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _ = tx.try_send(OwnedChunk {
                    samples,
                    captured: Instant::now(),
                    discontinuity: false,
                });
            }
        }
    }
);

impl AudioDelegate {
    fn new(tx: SyncSender<OwnedChunk>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { tx: Mutex::new(tx) });
        // SAFETY: standard NSObject `init`.
        unsafe { msg_send![super(this), init] }
    }
}

/// Extracts interleaved stereo f32 PCM samples from a ScreenCaptureKit audio
/// `CMSampleBuffer` (supports planar 2-buffer float32 and interleaved 1-buffer float32).
fn extract_f32_stereo(sample_buffer: *const CMSampleBuffer) -> Option<Vec<f32>> {
    let mut list = AudioBufferList2 {
        number_buffers: 0,
        buffers: [
            AudioBuffer {
                number_channels: 0,
                data_byte_size: 0,
                data: ptr::null_mut(),
            },
            AudioBuffer {
                number_channels: 0,
                data_byte_size: 0,
                data: ptr::null_mut(),
            },
        ],
    };
    let mut block_buf: *mut c_void = ptr::null_mut();
    // SAFETY: `list` holds space for up to 2 AudioBuffers; `block_buf` is released below.
    let status = unsafe {
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sample_buffer,
            ptr::null_mut(),
            (&raw mut list).cast(),
            std::mem::size_of::<AudioBufferList2>(),
            ptr::null(),
            ptr::null(),
            0,
            &mut block_buf,
        )
    };
    let result = if status == 0 {
        match list.number_buffers {
            2 => {
                // Non-interleaved planar stereo (left in buffer 0, right in buffer 1).
                let b0 = list.buffers[0];
                let b1 = list.buffers[1];
                if !b0.data.is_null() && !b1.data.is_null() {
                    let n0 = (b0.data_byte_size as usize) / 4;
                    let n1 = (b1.data_byte_size as usize) / 4;
                    let frames = n0.min(n1);
                    if frames > 0 {
                        // SAFETY: buffers are backed by `block_buf` for the duration of this scope.
                        let left =
                            unsafe { std::slice::from_raw_parts(b0.data.cast::<f32>(), frames) };
                        let right =
                            unsafe { std::slice::from_raw_parts(b1.data.cast::<f32>(), frames) };
                        let mut out = Vec::with_capacity(frames * CHANNELS);
                        for i in 0..frames {
                            out.push(left[i]);
                            out.push(right[i]);
                        }
                        Some(out)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            1 => {
                let b0 = list.buffers[0];
                if !b0.data.is_null() && b0.data_byte_size >= 4 {
                    let count = (b0.data_byte_size as usize) / 4;
                    // SAFETY: buffer is backed by `block_buf` for the duration of this scope.
                    let src = unsafe { std::slice::from_raw_parts(b0.data.cast::<f32>(), count) };
                    if b0.number_channels == 1 {
                        let mut out = Vec::with_capacity(count * 2);
                        for &s in src {
                            out.push(s);
                            out.push(s);
                        }
                        Some(out)
                    } else {
                        Some(src.to_vec())
                    }
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        None
    };
    if !block_buf.is_null() {
        // SAFETY: retained by CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer.
        unsafe { CFRelease(block_buf) };
    }
    result
}

pub struct MacAudioCapture {
    stream: Retained<AnyObject>,
    _delegate: Retained<AudioDelegate>,
    queue: *mut c_void,
    inbox: Receiver<OwnedChunk>,
    current: Vec<f32>,
}

// SAFETY: `MacAudioCapture` is owned by the host audio thread; Objective-C objects
// are retained and released cleanly on drop.
unsafe impl Send for MacAudioCapture {}

impl MacAudioCapture {
    pub fn start() -> Result<Self, BoxError> {
        let content = fetch_shareable_content()?;
        // SAFETY: `SCShareableContent.displays` returns `NSArray<SCDisplay>`.
        let displays: Retained<NSArray<AnyObject>> = unsafe { msg_send![&*content, displays] };
        if displays.count() == 0 {
            return Err(err("no macOS display available for ScreenCaptureKit audio"));
        }
        let sc_display = displays.objectAtIndex(0);

        let filter_cls =
            AnyClass::get(c"SCContentFilter").ok_or_else(|| err("SCContentFilter unavailable"))?;
        let empty_windows: Retained<NSArray<AnyObject>> = NSArray::new();
        let filter: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![filter_cls, alloc];
            msg_send![alloc, initWithDisplay: &*sc_display, excludingWindows: &*empty_windows]
        };
        let filter = filter.ok_or_else(|| err("failed to create SCContentFilter"))?;

        let cfg_cls = AnyClass::get(c"SCStreamConfiguration")
            .ok_or_else(|| err("SCStreamConfiguration unavailable"))?;
        let config: Retained<AnyObject> = unsafe {
            let alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
            msg_send![alloc, init]
        };
        // Minimal video footprint; capture 48 kHz stereo system audio excluding our own process.
        unsafe {
            let _: () = msg_send![&*config, setWidth: 2usize];
            let _: () = msg_send![&*config, setHeight: 2usize];
            let interval = CMTime {
                value: 1,
                timescale: 1,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            let _: () = msg_send![&*config, setMinimumFrameInterval: interval];
            let _: () = msg_send![&*config, setCapturesAudio: Bool::YES];
            let _: () = msg_send![&*config, setExcludesCurrentProcessAudio: Bool::YES];
            let _: () = msg_send![&*config, setSampleRate: SAMPLE_RATE as isize];
            let _: () = msg_send![&*config, setChannelCount: CHANNELS as isize];
        }

        let (tx, rx) = mpsc::sync_channel(32);
        let delegate = AudioDelegate::new(tx);

        let stream_cls = AnyClass::get(c"SCStream").ok_or_else(|| err("SCStream unavailable"))?;
        let stream: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![stream_cls, alloc];
            msg_send![alloc, initWithFilter: &*filter, configuration: &*config, delegate: ptr::null::<AnyObject>()]
        };
        let stream = stream.ok_or_else(|| err("failed to create SCStream for audio"))?;

        let label = CStr::from_bytes_with_nul(b"goshview.capture.audio\0").unwrap();
        let queue = unsafe { dispatch_queue_create(label.as_ptr(), ptr::null()) };
        if queue.is_null() {
            return Err(err("dispatch_queue_create failed"));
        }

        let mut ns_err: *mut AnyObject = ptr::null_mut();
        // SCStreamOutputTypeAudio == 1
        let added: Bool = unsafe {
            msg_send![
                &*stream,
                addStreamOutput: &*delegate,
                type: 1isize,
                sampleHandlerQueue: queue,
                error: &mut ns_err
            ]
        };
        if !added.as_bool() {
            unsafe { dispatch_release(queue) };
            return Err(err("SCStream addStreamOutput (audio) failed"));
        }

        start_stream_sync(&stream).inspect_err(|_| unsafe {
            dispatch_release(queue);
        })?;

        Ok(Self {
            stream,
            _delegate: delegate,
            queue,
            inbox: rx,
            current: Vec::new(),
        })
    }
}

impl Drop for MacAudioCapture {
    fn drop(&mut self) {
        stop_stream_sync(&self.stream);
        unsafe { dispatch_release(self.queue) };
    }
}

impl AudioCapture for MacAudioCapture {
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
            Err(RecvTimeoutError::Disconnected) => Err(err("macOS audio capture stopped")),
        }
    }
}

fn fetch_shareable_content() -> Result<Retained<AnyObject>, BoxError> {
    let cls = AnyClass::get(c"SCShareableContent")
        .ok_or_else(|| err("ScreenCaptureKit is unavailable on this macOS version"))?;
    let pair = Arc::new((
        Mutex::new(None::<Result<Retained<AnyObject>, String>>),
        Condvar::new(),
    ));
    let pair_cb = Arc::clone(&pair);
    let block = RcBlock::new(move |content: *mut AnyObject, error: *mut AnyObject| {
        let outcome = if !content.is_null() {
            unsafe { Retained::retain(content) }
                .ok_or_else(|| "SCShareableContent was null".to_owned())
        } else if !error.is_null() {
            Err("Screen Recording permission required for system audio capture".to_owned())
        } else {
            Err("SCShareableContent returned nothing".to_owned())
        };
        let (lock, cv) = &*pair_cb;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        cv.notify_all();
    });
    unsafe {
        let _: () = msg_send![
            cls,
            getShareableContentExcludingDesktopWindows: Bool::NO,
            onScreenWindowsOnly: Bool::YES,
            completionHandler: &*block
        ];
    }
    let (lock, cv) = &*pair;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err(err(
                "timed out waiting for ScreenCaptureKit shareable content",
            ));
        }
        let (g, _) = cv
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(PoisonError::into_inner);
        guard = g;
    }
    guard.take().unwrap().map_err(err)
}

fn start_stream_sync(stream: &AnyObject) -> Result<(), BoxError> {
    let pair = Arc::new((Mutex::new(None::<Result<(), String>>), Condvar::new()));
    let pair_cb = Arc::clone(&pair);
    let block = RcBlock::new(move |error: *mut AnyObject| {
        let outcome = if error.is_null() {
            Ok(())
        } else {
            Err("SCStream audio capture failed to start".to_owned())
        };
        let (lock, cv) = &*pair_cb;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        cv.notify_all();
    });
    unsafe {
        let _: () = msg_send![stream, startCaptureWithCompletionHandler: &*block];
    }
    let (lock, cv) = &*pair;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err(err("timed out waiting for audio SCStream to start"));
        }
        let (g, _) = cv
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(PoisonError::into_inner);
        guard = g;
    }
    guard.take().unwrap().map_err(err)
}

fn stop_stream_sync(stream: &AnyObject) {
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let pair_cb = Arc::clone(&pair);
    let block = RcBlock::new(move |_error: *mut AnyObject| {
        let (lock, cv) = &*pair_cb;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    });
    unsafe {
        let _: () = msg_send![stream, stopCaptureWithCompletionHandler: &*block];
    }
    let (lock, cv) = &*pair;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !*guard {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (g, _) = cv
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(PoisonError::into_inner);
        guard = g;
    }
}
