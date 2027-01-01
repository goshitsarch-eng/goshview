//! macOS display listing (CoreGraphics) and screen capture (ScreenCaptureKit).

use std::error::Error as StdError;
use std::ffi::{CStr, c_char, c_void};
use std::fmt;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use goshview_media::{BoxError, Display, Frame, PixelFormat, Pixels, ScreenCapture};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::NSArray;

use crate::CaptureOptions;
use crate::pacing::{Pacer, Settle};

#[derive(Debug)]
pub struct MacCaptureError(String);

impl fmt::Display for MacCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for MacCaptureError {}

fn err(msg: impl Into<String>) -> BoxError {
    Box::new(MacCaptureError(msg.into()))
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sbuf: *const CMSampleBuffer) -> *mut CVImageBuffer;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

/// Lists active macOS displays via CoreGraphics.
pub fn list_displays() -> Result<Vec<Display>, BoxError> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: `ids` has capacity 32 matching `max_displays`.
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 {
        return Err(err(format!("CGGetActiveDisplayList failed ({status})")));
    }
    let main_id = unsafe { CGMainDisplayID() };
    let mut out = Vec::with_capacity(count as usize);
    for &id in &ids[..(count as usize).min(ids.len())] {
        // SAFETY: `id` is an active CGDirectDisplayID returned by CoreGraphics.
        let bounds = unsafe { CGDisplayBounds(id) };
        let mode = unsafe { CGDisplayCopyDisplayMode(id) };
        let (width, height, refresh_hz) = if !mode.is_null() {
            let pw = unsafe { CGDisplayModeGetPixelWidth(mode) } as u32;
            let ph = unsafe { CGDisplayModeGetPixelHeight(mode) } as u32;
            let hz = unsafe { CGDisplayModeGetRefreshRate(mode) };
            unsafe { CGDisplayModeRelease(mode) };
            (pw, ph, if hz > 1.0 { hz.round() as u32 } else { 60 })
        } else {
            (bounds.size.width as u32, bounds.size.height as u32, 60)
        };
        if width == 0 || height == 0 {
            continue;
        }
        let scale = if bounds.size.width > 0.0 {
            (f64::from(width) / bounds.size.width).max(1.0) as f32
        } else {
            1.0
        };
        let builtin = unsafe { CGDisplayIsBuiltin(id) != 0 };
        let name = if builtin {
            "Built-in Display".to_owned()
        } else {
            format!("Display {id}")
        };
        out.push(Display {
            id: id.to_string(),
            name,
            x: bounds.origin.x as i32,
            y: bounds.origin.y as i32,
            width,
            height,
            refresh_hz,
            scale,
            primary: id == main_id,
            headless: false,
        });
    }
    Ok(out)
}

#[derive(Default)]
struct FrameSlot {
    data: Vec<u8>,
    width: u32,
    height: u32,
    captured: Option<Instant>,
    seq: u64,
    stopped: bool,
    error: Option<String>,
}

struct SharedState {
    slot: Mutex<FrameSlot>,
    wake: Condvar,
}

impl SharedState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::default(),
            wake: Condvar::new(),
        })
    }

    fn push_sample(&self, sample_buffer: *const CMSampleBuffer) {
        if sample_buffer.is_null() {
            return;
        }
        // SAFETY: `sample_buffer` is valid for the duration of the SCStreamOutput callback.
        let image = unsafe { CMSampleBufferGetImageBuffer(sample_buffer) };
        if image.is_null() {
            return;
        }
        // SAFETY: `image` is a valid CVPixelBuffer locked read-only until unlocked below.
        unsafe {
            let img_ref = &*image;
            if CVPixelBufferLockBaseAddress(img_ref, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return;
            }
            let width = CVPixelBufferGetWidth(img_ref);
            let height = CVPixelBufferGetHeight(img_ref);
            let stride = CVPixelBufferGetBytesPerRow(img_ref);
            let base = CVPixelBufferGetBaseAddress(img_ref).cast::<u8>();
            let row_bytes = width * 4;
            if !base.is_null() && width > 0 && height > 0 && stride >= row_bytes {
                let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                slot.data.resize(row_bytes * height, 0);
                for y in 0..height {
                    let src = std::slice::from_raw_parts(base.add(y * stride), row_bytes);
                    slot.data[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
                }
                slot.width = width as u32;
                slot.height = height as u32;
                slot.captured = Some(Instant::now());
                slot.seq = slot.seq.wrapping_add(1);
                self.wake.notify_all();
            }
            CVPixelBufferUnlockBaseAddress(img_ref, CVPixelBufferLockFlags::ReadOnly);
        }
    }

    fn mark_stopped(&self, error: Option<String>) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        slot.stopped = true;
        if slot.error.is_none() {
            slot.error = error;
        }
        self.wake.notify_all();
    }
}

struct DelegateIvars {
    shared: Arc<SharedState>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "GoshviewMacVideoDelegate"]
    #[ivars = DelegateIvars]
    struct VideoDelegate;

    impl VideoDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: *mut AnyObject,
            sample_buffer: *const CMSampleBuffer,
            output_type: isize,
        ) {
            // SCStreamOutputTypeScreen == 0
            if output_type == 0 {
                self.ivars().shared.push_sample(sample_buffer);
            }
        }

        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop_with_error(&self, _stream: *mut AnyObject, error: *mut AnyObject) {
            let msg = if error.is_null() {
                None
            } else {
                Some("ScreenCaptureKit stream stopped".to_owned())
            };
            self.ivars().shared.mark_stopped(msg);
        }
    }
);

impl VideoDelegate {
    fn new(shared: Arc<SharedState>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { shared });
        // SAFETY: standard NSObject `init`.
        unsafe { msg_send![super(this), init] }
    }
}

pub struct MacCapture {
    display: Display,
    stream: Retained<AnyObject>,
    config: Retained<AnyObject>,
    _delegate: Retained<VideoDelegate>,
    queue: *mut c_void,
    shared: Arc<SharedState>,
    pacer: Pacer,
    settle: Settle,
    buffer: Vec<u8>,
    width: u32,
    height: u32,
    last_seq: u64,
    has_frame: bool,
    quiet_since: Option<Instant>,
}

// SAFETY: `MacCapture` is owned by the single host video capture thread; Objective-C
// objects are retained and released cleanly on drop.
unsafe impl Send for MacCapture {}

impl MacCapture {
    pub fn start(options: &CaptureOptions) -> Result<Self, BoxError> {
        let displays = list_displays()?;
        let display = displays
            .iter()
            .find(|d| !options.display_id.is_empty() && d.id == options.display_id)
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned()
            .ok_or_else(|| err("no macOS display available to capture"))?;
        let target_cg_id: u32 = display.id.parse().map_err(|_| err("invalid display id"))?;
        let fps = if options.max_fps == 0 {
            60
        } else {
            options.max_fps
        };

        let content = fetch_shareable_content()?;
        // SAFETY: `SCShareableContent.displays` returns an `NSArray<SCDisplay>`.
        let sc_displays: Retained<NSArray<AnyObject>> = unsafe { msg_send![&*content, displays] };
        let mut sc_display: Option<Retained<AnyObject>> = None;
        for i in 0..sc_displays.count() {
            let item = sc_displays.objectAtIndex(i);
            let did: u32 = unsafe { msg_send![&*item, displayID] };
            if did == target_cg_id {
                sc_display = Some(item);
                break;
            }
        }
        let sc_display = sc_display.ok_or_else(|| err("ScreenCaptureKit did not find display"))?;

        let filter_cls =
            AnyClass::get(c"SCContentFilter").ok_or_else(|| err("SCContentFilter unavailable"))?;
        let empty_windows: Retained<NSArray<AnyObject>> = NSArray::new();
        // SAFETY: `[[SCContentFilter alloc] initWithDisplay:excludingWindows:]`
        let filter: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![filter_cls, alloc];
            msg_send![alloc, initWithDisplay: &*sc_display, excludingWindows: &*empty_windows]
        };
        let filter = filter.ok_or_else(|| err("failed to create SCContentFilter"))?;

        let cfg_cls = AnyClass::get(c"SCStreamConfiguration")
            .ok_or_else(|| err("SCStreamConfiguration unavailable"))?;
        // SAFETY: `[[SCStreamConfiguration alloc] init]`
        let config: Retained<AnyObject> = unsafe {
            let alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
            msg_send![alloc, init]
        };
        // SAFETY: configuring documented SCStreamConfiguration properties.
        unsafe {
            let _: () = msg_send![&*config, setWidth: display.width as usize];
            let _: () = msg_send![&*config, setHeight: display.height as usize];
            let _: () = msg_send![&*config, setPixelFormat: kCVPixelFormatType_32BGRA];
            let _: () = msg_send![&*config, setShowsCursor: Bool::new(options.show_cursor)];
            let _: () = msg_send![&*config, setQueueDepth: 3isize];
            let interval = CMTime {
                value: 1,
                timescale: fps as i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            let _: () = msg_send![&*config, setMinimumFrameInterval: interval];
        }

        let shared = SharedState::new();
        let delegate = VideoDelegate::new(Arc::clone(&shared));

        let stream_cls = AnyClass::get(c"SCStream").ok_or_else(|| err("SCStream unavailable"))?;
        // SAFETY: `[[SCStream alloc] initWithFilter:configuration:delegate:]`
        let stream: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![stream_cls, alloc];
            msg_send![alloc, initWithFilter: &*filter, configuration: &*config, delegate: &*delegate]
        };
        let stream = stream.ok_or_else(|| err("failed to create SCStream"))?;

        let label = CStr::from_bytes_with_nul(b"goshview.capture.video\0").unwrap();
        // SAFETY: creates a serial GCD queue released in Drop.
        let queue = unsafe { dispatch_queue_create(label.as_ptr(), ptr::null()) };
        if queue.is_null() {
            return Err(err("dispatch_queue_create failed"));
        }

        let mut ns_err: *mut AnyObject = ptr::null_mut();
        // SAFETY: adds screen output (type 0) on our serial dispatch queue.
        let added: Bool = unsafe {
            msg_send![
                &*stream,
                addStreamOutput: &*delegate,
                type: 0isize,
                sampleHandlerQueue: queue,
                error: &mut ns_err
            ]
        };
        if !added.as_bool() {
            unsafe { dispatch_release(queue) };
            return Err(err("SCStream addStreamOutput failed"));
        }

        start_stream_sync(&stream).inspect_err(|_| unsafe {
            dispatch_release(queue);
        })?;

        let now = Instant::now();
        let (width, height) = (display.width, display.height);
        Ok(Self {
            display,
            stream,
            config,
            _delegate: delegate,
            queue,
            shared,
            pacer: Pacer::new(fps),
            settle: Settle::new(now),
            buffer: Vec::new(),
            width,
            height,
            last_seq: 0,
            has_frame: false,
            quiet_since: None,
        })
    }

    fn update_config(&self) {
        let block = RcBlock::new(|_err: *mut AnyObject| {});
        // SAFETY: asynchronous configuration update on live SCStream.
        unsafe {
            let _: () = msg_send![
                &*self.stream,
                updateConfiguration: &*self.config,
                completionHandler: &*block
            ];
        }
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        stop_stream_sync(&self.stream);
        // SAFETY: `self.queue` was created by `dispatch_queue_create` and is non-null.
        unsafe {
            dispatch_release(self.queue);
        }
    }
}

impl ScreenCapture for MacCapture {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if self.has_frame
                && let Some(due) = self.settle.due(self.pacer.interval(), self.quiet_since)
                && now >= due
            {
                self.settle.step(now);
                return Ok(Some(Frame {
                    width: self.width,
                    height: self.height,
                    pixels: Pixels::Memory {
                        data: &self.buffer,
                        stride: self.width * 4,
                        format: PixelFormat::Xrgb8888,
                    },
                    captured: now,
                    y_invert: false,
                    settle: true,
                    cursor_shape: None,
                }));
            }

            let mut slot = self
                .shared
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.seq != self.last_seq && !slot.data.is_empty() {
                self.last_seq = slot.seq;
                self.width = slot.width;
                self.height = slot.height;
                self.buffer.resize(slot.data.len(), 0);
                self.buffer.copy_from_slice(&slot.data);
                let captured = slot.captured.unwrap_or_else(Instant::now);
                drop(slot);
                self.has_frame = true;
                self.quiet_since = None;
                self.settle.frame_ready(captured);
                return Ok(Some(Frame {
                    width: self.width,
                    height: self.height,
                    pixels: Pixels::Memory {
                        data: &self.buffer,
                        stride: self.width * 4,
                        format: PixelFormat::Xrgb8888,
                    },
                    captured,
                    y_invert: false,
                    settle: false,
                    cursor_shape: None,
                }));
            }
            if slot.stopped {
                let msg = slot
                    .error
                    .clone()
                    .unwrap_or_else(|| "ScreenCaptureKit stream stopped".to_owned());
                return Err(err(msg));
            }
            let now = Instant::now();
            if now >= deadline {
                self.quiet_since.get_or_insert(now);
                return Ok(None);
            }
            let wait = deadline - now;
            let _ = self.shared.wake.wait_timeout(slot, wait);
        }
    }

    fn set_max_fps(&mut self, fps: u32) {
        let fps = if fps == 0 { 60 } else { fps };
        if self.pacer.set_fps(fps) {
            let interval = CMTime {
                value: 1,
                timescale: fps as i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            // SAFETY: updates `SCStreamConfiguration.minimumFrameInterval`.
            unsafe {
                let _: () = msg_send![&*self.config, setMinimumFrameInterval: interval];
            }
            self.update_config();
        }
    }

    fn set_show_cursor(&mut self, show: bool) {
        // SAFETY: updates `SCStreamConfiguration.showsCursor`.
        unsafe {
            let _: () = msg_send![&*self.config, setShowsCursor: Bool::new(show)];
        }
        self.update_config();
    }

    fn request_settle(&mut self) {
        self.settle.request(Instant::now());
    }

    fn display_id(&self) -> String {
        self.display.id.clone()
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
            // SAFETY: retain the Objective-C object handed to the completion handler.
            unsafe { Retained::retain(content) }
                .ok_or_else(|| "SCShareableContent was null".to_owned())
        } else if !error.is_null() {
            Err("Screen Recording permission denied or ScreenCaptureKit unavailable".to_owned())
        } else {
            Err("SCShareableContent returned nothing".to_owned())
        };
        let (lock, cv) = &*pair_cb;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        cv.notify_all();
    });
    // SAFETY: calls class method with completion block; we block below until completion.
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
            Err("SCStream failed to start capture".to_owned())
        };
        let (lock, cv) = &*pair_cb;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        cv.notify_all();
    });
    // SAFETY: calls `startCaptureWithCompletionHandler:` and waits for completion.
    unsafe {
        let _: () = msg_send![stream, startCaptureWithCompletionHandler: &*block];
    }
    let (lock, cv) = &*pair;
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err(err("timed out waiting for SCStream to start"));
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
    // SAFETY: calls `stopCaptureWithCompletionHandler:` and waits briefly.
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
