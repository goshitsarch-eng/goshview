//! Capture of one output through `wlr-screencopy`, into shared memory.
//!
//! A thread of its own talks to the compositor and keeps the newest frame.
//! While the screen changes, frames arrive at up to the requested rate. Once
//! it stops, the last one is repeated a few times at growing intervals
//! (`settle` frames), and then nothing arrives until something changes.

mod pacing;
mod session;
mod shm;

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use goshview_media::{BoxError, Frame, PixelFormat, Pixels, ScreenCapture};
use rustix::event::{EventfdFlags, eventfd};

use self::shm::Mapping;
use crate::{CaptureOptions, Compositor, Error};

/// A frame as the capture thread hands it over.
#[derive(Debug, Clone)]
struct Picture {
    /// Holding this keeps the capture thread from reusing the buffer.
    memory: Arc<Mapping>,
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
    captured: Instant,
    y_invert: bool,
}

/// Where the newest frame waits to be taken.
#[derive(Debug, Default)]
struct Mailbox {
    latest: Option<Picture>,
    /// `latest` has not been taken.
    fresh: bool,
    /// `latest` is a repeat.
    settle: bool,
    /// The consumer is busy with a frame.
    lent: bool,
    /// Why the capture thread ended.
    closed: Option<String>,
}

/// What the capture thread and its handles have in common.
#[derive(Debug)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    arrived: Condvar,
    /// Written to interrupt the thread's wait.
    wake: OwnedFd,
    stop: AtomicBool,
    fps: AtomicU32,
    show_cursor: AtomicBool,
    settle: AtomicBool,
    display_id: Mutex<String>,
}

impl Shared {
    fn wake(&self) {
        // Failing means the counter is full, so the thread is being woken.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Adjusts a running capture from any thread, including while another one is
/// waiting for or using a frame.
#[derive(Debug, Clone)]
pub struct CaptureControl {
    shared: Arc<Shared>,
}

impl CaptureControl {
    /// Delivers at most this many frames a second. Zero is ignored.
    pub fn set_max_fps(&self, fps: u32) {
        if fps > 0 && self.shared.fps.swap(fps, Ordering::SeqCst) != fps {
            self.shared.wake();
        }
    }

    /// Whether the pointer is drawn into the frames. A change brings a new
    /// frame even if the screen is still.
    ///
    /// Turning it off is up to the compositor. wlroots (sway) leaves a pointer
    /// it has once drawn for a capture in the picture until the pointer's
    /// image next changes.
    pub fn set_show_cursor(&self, show: bool) {
        if self.shared.show_cursor.swap(show, Ordering::SeqCst) != show {
            self.shared.wake();
        }
    }

    /// Asks for the last frame again, without waiting for the screen to
    /// change: for a keyframe, or for a viewer that just connected.
    pub fn request_settle(&self) {
        self.shared.settle.store(true, Ordering::SeqCst);
        self.shared.wake();
    }

    /// The output being captured. It differs from the one asked for if that
    /// one did not exist or has gone away.
    pub fn display_id(&self) -> String {
        lock(&self.shared.display_id).clone()
    }

    /// False once capture has ended, by drop or by failure.
    pub fn is_active(&self) -> bool {
        lock(&self.shared.mailbox).closed.is_none()
    }
}

/// A running capture of one output. Dropping it stops it.
#[derive(Debug)]
pub struct WlrCapture {
    control: CaptureControl,
    thread: Option<JoinHandle<()>>,
    /// The frame last returned by `next_frame`.
    lent: Option<Picture>,
}

impl WlrCapture {
    /// Connects to `$WAYLAND_DISPLAY` and starts capturing. If the display
    /// asked for does not exist, the primary one is captured, and likewise if
    /// it goes away later.
    pub fn start(compositor: &Compositor, options: &CaptureOptions) -> Result<Self, Error> {
        let wake = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(|e| Error::Wayland(format!("eventfd: {e}")))?;
        let shared = Arc::new(Shared {
            mailbox: Mutex::default(),
            arrived: Condvar::new(),
            wake,
            stop: AtomicBool::new(false),
            fps: AtomicU32::new(match options.max_fps {
                0 => 60,
                fps => fps,
            }),
            show_cursor: AtomicBool::new(options.show_cursor),
            settle: AtomicBool::new(false),
            display_id: Mutex::new(options.display_id.clone()),
        });

        let (started, result) = mpsc::sync_channel(1);
        let compositor = compositor.clone();
        let wanted = options.display_id.clone();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("goshview-capture".into())
            .spawn(move || session::run(compositor, wanted, thread_shared, started))
            .map_err(|e| Error::Wayland(format!("capture thread: {e}")))?;

        let capture = Self {
            control: CaptureControl { shared },
            thread: Some(thread),
            lent: None,
        };
        match result.recv() {
            Ok(Ok(())) => Ok(capture),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(Error::Wayland("the capture thread died".into())),
        }
    }

    /// A handle for adjusting the capture from elsewhere.
    pub fn control(&self) -> CaptureControl {
        self.control.clone()
    }

    /// See [`CaptureControl::display_id`].
    pub fn display_id(&self) -> String {
        self.control.display_id()
    }

    /// See [`CaptureControl::request_settle`].
    pub fn request_settle(&self) {
        self.control.request_settle();
    }

    /// See [`CaptureControl::is_active`].
    pub fn is_active(&self) -> bool {
        self.control.is_active()
    }
}

impl ScreenCapture for WlrCapture {
    fn request_settle(&mut self) {
        self.control.request_settle();
    }

    fn display_id(&self) -> String {
        self.control.display_id()
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        self.lent = None;
        let deadline = Instant::now().checked_add(timeout);
        let shared = &self.control.shared;
        let mut mailbox = lock(&shared.mailbox);
        mailbox.lent = false;
        loop {
            if mailbox.fresh
                && let Some(picture) = mailbox.latest.clone()
            {
                mailbox.fresh = false;
                mailbox.lent = true;
                let settle = mailbox.settle;
                drop(mailbox);
                let picture = self.lent.insert(picture);
                // SAFETY: the capture thread does not hand a buffer to the
                // compositor again while `self.lent` holds its memory, and
                // the slice cannot outlive that: both are released only by
                // calls that take `self` by unique reference.
                let data = unsafe { picture.memory.bytes() };
                return Ok(Some(Frame {
                    width: picture.width,
                    height: picture.height,
                    pixels: Pixels::Memory {
                        data,
                        stride: picture.stride,
                        format: picture.format,
                    },
                    captured: picture.captured,
                    y_invert: picture.y_invert,
                    settle,
                    cursor_shape: None,
                }));
            }
            if let Some(reason) = &mailbox.closed {
                return Err(reason.clone().into());
            }
            let wait = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::from_secs(3600),
            };
            if wait.is_zero() {
                return Ok(None);
            }
            mailbox = shared
                .arrived
                .wait_timeout(mailbox, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn set_max_fps(&mut self, fps: u32) {
        self.control.set_max_fps(fps);
    }

    fn set_show_cursor(&mut self, show: bool) {
        self.control.set_show_cursor(show);
    }
}

impl Drop for WlrCapture {
    fn drop(&mut self) {
        self.control.shared.stop.store(true, Ordering::SeqCst);
        self.control.shared.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host moves captures and their handles between threads.
    #[test]
    fn capture_and_handles_cross_threads() {
        fn send<T: Send + 'static>() {}
        fn shared<T: Send + Sync + 'static>() {}
        send::<WlrCapture>();
        shared::<CaptureControl>();
        shared::<Compositor>();
    }
}
