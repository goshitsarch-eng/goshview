//! Capture of the default output through PipeWire, a port of
//! `tr_audio_pipewire.c`.
//!
//! The stream records the monitor of whichever sink is the default, and follows
//! it when that changes. While nothing plays it delivers silence; without a
//! sink or a session manager it delivers nothing.

#[allow(unsafe_code)]
mod ffi;
mod pod;

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use goshview_media::BoxError;
use rustix::time::{ClockId, clock_gettime};

use crate::{AudioCapture, AudioChunk, SAMPLE_RATE};

/// Buffers kept for a reader that has fallen behind, about 0.7 s of them.
const MAX_QUEUED: usize = 64;

struct Block {
    samples: Vec<f32>,
    captured: Instant,
    discontinuity: bool,
}

#[derive(Default)]
struct Queue {
    blocks: VecDeque<Block>,
    /// Why no more will come.
    failed: Option<String>,
}

impl Queue {
    /// Adds a block, making room by dropping the oldest and saying so.
    fn push(&mut self, samples: Vec<f32>, captured: Instant) {
        let mut block = Block {
            samples,
            captured,
            discontinuity: false,
        };
        if self.blocks.len() >= MAX_QUEUED {
            self.blocks.pop_front();
            match self.blocks.front_mut() {
                Some(next) => next.discontinuity = true,
                None => block.discontinuity = true,
            }
        }
        self.blocks.push_back(block);
    }
}

/// What the PipeWire thread and the reader share.
struct Shared {
    api: &'static ffi::Api,
    stream: AtomicPtr<c_void>,
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A running capture of what the computer is playing.
pub struct PipeWireCapture {
    api: &'static ffi::Api,
    thread_loop: NonNull<c_void>,
    stream: *mut c_void,
    shared: Arc<Shared>,
    /// The chunk the last call returned.
    held: Option<Block>,
}

impl PipeWireCapture {
    /// Connects to the user's PipeWire.
    pub fn start() -> Result<Self, BoxError> {
        Self::connect(None)
    }

    /// Connects to the PipeWire server of another name.
    pub fn start_on(remote: &str) -> Result<Self, BoxError> {
        Self::connect(Some(&CString::new(remote)?))
    }

    #[allow(unsafe_code)]
    fn connect(remote: Option<&CStr>) -> Result<Self, BoxError> {
        let api = ffi::api().map_err(|error| format!("PipeWire is unavailable: {error}"))?;
        // SAFETY: the name is a string and properties are optional.
        let thread_loop = unsafe { (api.loop_new)(c"goshview-audio".as_ptr(), ptr::null()) };
        let mut capture = Self {
            api,
            thread_loop: NonNull::new(thread_loop)
                .ok_or_else(|| last_error("could not create a thread loop"))?,
            stream: ptr::null_mut(),
            shared: Arc::new(Shared {
                api,
                stream: AtomicPtr::default(),
                queue: Mutex::default(),
                ready: Condvar::new(),
            }),
            held: None,
        };
        // SAFETY: the loop was just made. Its lock is held while the stream is
        // made, and released before `capture` can be dropped.
        unsafe { (api.loop_lock)(thread_loop) };
        let opened = capture.open(remote);
        // SAFETY: locked above.
        unsafe { (api.loop_unlock)(thread_loop) };
        opened?;
        Ok(capture)
    }

    /// Makes the stream and starts the loop, which must be locked.
    #[allow(unsafe_code)]
    fn open(&mut self, remote: Option<&CStr>) -> Result<(), BoxError> {
        static EVENTS: ffi::StreamEvents = ffi::StreamEvents::new(state_changed, process);
        let api = self.api;
        let properties: [(&CStr, &CStr); 7] = [
            (c"media.type", c"Audio"),
            (c"media.category", c"Capture"),
            (c"media.role", c"Music"),
            // Record what a sink plays, not what a microphone hears.
            (c"stream.capture.sink", c"true"),
            (c"node.latency", c"960/48000"),
            (c"node.name", c"goshview-loopback"),
            (c"application.name", c"goshview"),
        ];
        // SAFETY: a null key ends the list, so this makes empty properties.
        let props = unsafe { (api.properties_new)(ptr::null::<c_char>()) };
        if props.is_null() {
            return Err(last_error("could not create stream properties"));
        }
        let remote = remote.map(|name| (c"remote.name", name));
        for (key, value) in properties.into_iter().chain(remote) {
            // SAFETY: both are strings, which are copied.
            unsafe { (api.properties_set)(props, key.as_ptr(), value.as_ptr()) };
        }
        // SAFETY: the loop is live; the stream takes the properties even if it
        // fails; the events are static; and the data outlives the stream,
        // which `drop` destroys before releasing `shared`.
        self.stream = unsafe {
            (api.stream_new_simple)(
                (api.loop_get)(self.thread_loop.as_ptr()),
                c"goshview-loopback".as_ptr(),
                props,
                &EVENTS,
                Arc::as_ptr(&self.shared).cast_mut().cast(),
            )
        };
        if self.stream.is_null() {
            return Err(last_error("could not create a stream"));
        }
        self.shared.stream.store(self.stream, Ordering::Release);

        let format = pod::Format::stereo_f32(SAMPLE_RATE);
        let mut params = [format.0.as_ptr().cast::<c_void>()];
        // SAFETY: one parameter, a complete and aligned pod that is copied
        // during the call.
        let connected = unsafe {
            (api.stream_connect)(
                self.stream,
                ffi::DIRECTION_INPUT,
                ffi::ID_ANY,
                ffi::FLAG_AUTOCONNECT | ffi::FLAG_MAP_BUFFERS,
                params.as_mut_ptr(),
                1,
            )
        };
        if connected < 0 {
            let error = io::Error::from_raw_os_error(-connected);
            return Err(format!("could not connect to PipeWire: {error}").into());
        }
        // SAFETY: the loop is live and not yet running.
        if unsafe { (api.loop_start)(self.thread_loop.as_ptr()) } < 0 {
            return Err(last_error("could not start the PipeWire thread"));
        }
        Ok(())
    }
}

fn last_error(what: &str) -> BoxError {
    format!("{what}: {}", io::Error::last_os_error()).into()
}

impl Drop for PipeWireCapture {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: stopping, without the lock held, joins the loop's thread, so
        // no callback runs while the stream and loop are destroyed, each once.
        unsafe {
            (self.api.loop_stop)(self.thread_loop.as_ptr());
            if !self.stream.is_null() {
                (self.api.stream_destroy)(self.stream);
            }
            (self.api.loop_destroy)(self.thread_loop.as_ptr());
        }
    }
}

impl AudioCapture for PipeWireCapture {
    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk<'_>>, BoxError> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.shared.queue();
        let block = loop {
            if let Some(block) = queue.blocks.pop_front() {
                break block;
            }
            if let Some(why) = &queue.failed {
                return Err(why.clone().into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            queue = self
                .shared
                .ready
                .wait_timeout(queue, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        drop(queue);
        let block = self.held.insert(block);
        Ok(Some(AudioChunk {
            samples: &block.samples,
            captured: block.captured,
            discontinuity: block.discontinuity,
        }))
    }
}

/// # Safety
///
/// `data` is the [`Shared`] given with these events, and `error` is null or a
/// string.
#[allow(unsafe_code)]
unsafe extern "C" fn state_changed(
    data: *mut c_void,
    old: c_int,
    new: c_int,
    error: *const c_char,
) {
    let lost = new == ffi::STATE_UNCONNECTED && old != ffi::STATE_UNCONNECTED;
    if new != ffi::STATE_ERROR && !lost {
        return;
    }
    // SAFETY: the caller's promise.
    let shared = unsafe { &*data.cast::<Shared>() };
    let why = if error.is_null() {
        "PipeWire disconnected the stream".to_owned()
    } else {
        // SAFETY: the caller's promise.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    shared.queue().failed.get_or_insert(why);
    shared.ready.notify_one();
}

/// # Safety
///
/// `data` is the [`Shared`] given with these events.
#[allow(unsafe_code)]
unsafe extern "C" fn process(data: *mut c_void) {
    // SAFETY: the caller's promise.
    let shared = unsafe { &*data.cast::<Shared>() };
    let stream = shared.stream.load(Ordering::Acquire);
    // SAFETY: the stream is the one calling.
    let buffer = unsafe { (shared.api.stream_dequeue)(stream) };
    if buffer.is_null() {
        return;
    }
    // SAFETY: a dequeued buffer is ours until it is queued again.
    if let Some(samples) = unsafe { samples(buffer) } {
        let now = Instant::now();
        let filled = if shared.api.buffer_time {
            // SAFETY: this release of the library has the field.
            unsafe { (*buffer).time }
        } else {
            0
        };
        shared.queue().push(samples, captured_at(now, filled));
        shared.ready.notify_one();
    }
    // SAFETY: dequeued above, and not used after this.
    unsafe { (shared.api.stream_queue)(stream, buffer) };
}

/// The samples of a buffer of interleaved stereo float.
///
/// # Safety
///
/// `buffer` came from the stream, which maps its buffers, and is dequeued.
#[allow(unsafe_code)]
unsafe fn samples(buffer: *const ffi::Buffer) -> Option<Vec<f32>> {
    // SAFETY: a dequeued buffer points at a valid SPA buffer, whose first data
    // and chunk are valid if present.
    let (data, chunk) = unsafe {
        let spa = (*buffer).buffer.as_ref()?;
        if spa.n_datas == 0 {
            return None;
        }
        let data = spa.datas.as_ref()?;
        (data, data.chunk.as_ref()?)
    };
    if data.data.is_null() {
        return None;
    }
    let offset = chunk.offset.min(data.maxsize);
    let size = chunk.size.min(data.maxsize - offset);
    // SAFETY: `maxsize` bytes are mapped at `data`, and the range is within.
    let bytes = unsafe {
        std::slice::from_raw_parts(data.data.cast::<u8>().add(offset as usize), size as usize)
    };
    let (pairs, _) = bytes.as_chunks::<8>();
    let samples: Vec<f32> = pairs
        .iter()
        .flat_map(|&[a, b, c, d, e, f, g, h]| {
            [
                f32::from_ne_bytes([a, b, c, d]),
                f32::from_ne_bytes([e, f, g, h]),
            ]
        })
        .collect();
    (!samples.is_empty()).then_some(samples)
}

/// `filled` is when the graph cycle that filled the buffer began, on the
/// monotonic clock, or 0 if unknown. It stays right for a buffer that waited.
fn captured_at(now: Instant, filled: u64) -> Instant {
    let clock = clock_gettime(ClockId::Monotonic);
    let monotonic = clock.tv_sec as u64 * 1_000_000_000 + clock.tv_nsec as u64;
    let age = match filled {
        0 => Duration::ZERO,
        filled => Duration::from_nanos(monotonic.saturating_sub(filled)),
    };
    // Anything older than this is not on the clock it was taken for.
    if age > Duration::from_secs(1) {
        return now;
    }
    now.checked_sub(age).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_that_falls_behind_is_told_what_it_lost() {
        let mut queue = Queue::default();
        let now = Instant::now();
        for i in 0..MAX_QUEUED + 3 {
            queue.push(vec![i as f32; 2], now);
        }
        assert_eq!(queue.blocks.len(), MAX_QUEUED);
        assert_eq!(queue.blocks[0].samples, [3.0, 3.0]);
        assert!(queue.blocks[0].discontinuity);
        assert!(queue.blocks.iter().skip(1).all(|b| !b.discontinuity));
    }

    #[test]
    fn a_buffer_that_waited_keeps_its_time() {
        let now = Instant::now();
        let clock = clock_gettime(ClockId::Monotonic);
        let monotonic = clock.tv_sec as u64 * 1_000_000_000 + clock.tv_nsec as u64;
        let age = now - captured_at(now, monotonic - 100_000_000);
        assert!(age >= Duration::from_millis(100) && age < Duration::from_millis(150));
        // Unknown, or not on the monotonic clock.
        assert_eq!(captured_at(now, 0), now);
        assert_eq!(captured_at(now, 1), now);
    }
}
