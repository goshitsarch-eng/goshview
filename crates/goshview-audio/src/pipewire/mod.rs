//! Sound through PipeWire: capture of the default output, a port of
//! `tr_audio_pipewire.c`, and [`PipeWirePlayback`] to it.
//!
//! The stream records the monitor of whichever sink is the default, and follows
//! it when that changes. While nothing plays it delivers silence; without a
//! sink or a session manager it delivers nothing.

#[allow(unsafe_code)]
mod ffi;
mod playback;
mod pod;
mod stream;

pub use playback::PipeWirePlayback;

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use goshview_media::BoxError;
use rustix::time::{ClockId, clock_gettime};

use self::stream::{Setup, Stream, failure};

use crate::{AudioCapture, AudioChunk};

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
    /// Dropped first: its thread reads `shared`.
    _stream: Stream,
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
        static EVENTS: ffi::StreamEvents = ffi::StreamEvents::new(state_changed, process);
        let api = ffi::api().map_err(|error| format!("PipeWire is unavailable: {error}"))?;
        let shared = Arc::new(Shared {
            api,
            stream: AtomicPtr::default(),
            queue: Mutex::default(),
            ready: Condvar::new(),
        });
        let setup = Setup {
            name: c"goshview-loopback",
            properties: &[
                (c"media.type", c"Audio"),
                (c"media.category", c"Capture"),
                (c"media.role", c"Music"),
                // Record what a sink plays, not what a microphone hears.
                (c"stream.capture.sink", c"true"),
                (c"node.latency", c"960/48000"),
                (c"node.name", c"goshview-loopback"),
                (c"application.name", c"goshview"),
            ],
            remote,
            direction: ffi::DIRECTION_INPUT,
            events: &EVENTS,
        };
        // SAFETY: the callbacks take a `Shared`, which the returned value keeps
        // alive until after the stream is gone.
        let stream = unsafe {
            Stream::connect(
                api,
                &setup,
                Arc::as_ptr(&shared).cast_mut().cast(),
                &shared.stream,
            )
        }?;
        Ok(Self {
            _stream: stream,
            shared,
            held: None,
        })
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
    // SAFETY: the caller's promise.
    let Some(why) = (unsafe { failure(old, new, error) }) else {
        return;
    };
    // SAFETY: the caller's promise.
    let shared = unsafe { &*data.cast::<Shared>() };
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
