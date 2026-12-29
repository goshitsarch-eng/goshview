//! Playback through PipeWire to the default output, wherever the person has
//! pointed it, with whatever the sound server does on the way.

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use goshview_media::BoxError;

use super::ffi;
use super::stream::{Setup, Stream, failure};
use crate::{CHANNELS, JitterBuffer};

/// Bytes of one left and right pair.
const PAIR: usize = CHANNELS * size_of::<f32>();
/// Pairs written when the library does not say how many it wants.
const UNASKED: usize = 960;

struct Shared {
    api: &'static ffi::Api,
    stream: AtomicPtr<c_void>,
    buffer: Mutex<JitterBuffer>,
    failed: Mutex<Option<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sound being played. Dropping it stops at once.
pub struct PipeWirePlayback {
    /// Dropped first: its thread reads `shared`.
    _stream: Stream,
    shared: Arc<Shared>,
}

impl PipeWirePlayback {
    /// Connects to the user's PipeWire.
    #[allow(unsafe_code)]
    pub fn start() -> Result<Self, BoxError> {
        static EVENTS: ffi::StreamEvents = ffi::StreamEvents::new(state_changed, process);
        let api = ffi::api().map_err(|error| format!("PipeWire is unavailable: {error}"))?;
        let shared = Arc::new(Shared {
            api,
            stream: AtomicPtr::default(),
            buffer: Mutex::default(),
            failed: Mutex::default(),
        });
        let setup = Setup {
            name: c"goshview-playback",
            properties: &[
                (c"media.type", c"Audio"),
                (c"media.category", c"Playback"),
                (c"media.role", c"Movie"),
                (c"node.latency", c"960/48000"),
                (c"node.name", c"goshview-playback"),
                (c"application.name", c"goshview"),
            ],
            remote: None,
            direction: ffi::DIRECTION_OUTPUT,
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
        })
    }

    /// Queues interleaved stereo at [`SAMPLE_RATE`](crate::SAMPLE_RATE).
    pub fn play(&self, samples: &[f32]) {
        lock(&self.shared.buffer).push(samples);
    }

    /// Why nothing more will be heard, if the stream has failed.
    pub fn failed(&self) -> Option<String> {
        lock(&self.shared.failed).clone()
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
    let shared = unsafe { &*data.cast::<Shared>() };
    // SAFETY: the caller's promise.
    if let Some(why) = unsafe { failure(old, new, error) } {
        lock(&shared.failed).get_or_insert(why);
    }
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
    unsafe { write(buffer, shared) };
    // SAFETY: dequeued above, and not used after this.
    unsafe { (shared.api.stream_queue)(stream, buffer) };
}

/// Fills a buffer with what comes next.
///
/// # Safety
///
/// `buffer` came from the stream, which maps its buffers, and is dequeued.
#[allow(unsafe_code)]
unsafe fn write(buffer: *mut ffi::Buffer, shared: &Shared) {
    // SAFETY: a dequeued buffer points at a valid SPA buffer, whose first data
    // and chunk are valid if present.
    let Some(data) = (unsafe {
        (*buffer)
            .buffer
            .as_ref()
            .filter(|spa| spa.n_datas > 0)
            .and_then(|spa| spa.datas.as_ref())
    }) else {
        return;
    };
    // SAFETY: as above.
    let Some(chunk) = (unsafe { data.chunk.as_mut() }) else {
        return;
    };
    if data.data.is_null() {
        return;
    }
    let room = data.maxsize as usize / PAIR;
    // Every release that says when a buffer was filled also says how much is
    // wanted.
    let asked = if shared.api.buffer_time {
        // SAFETY: this release of the library has the field.
        unsafe { (*buffer).requested }
    } else {
        0
    };
    let pairs = match usize::try_from(asked) {
        Ok(0) | Err(_) => room.min(UNASKED),
        Ok(asked) => room.min(asked),
    };
    let mut samples = vec![0.0; pairs * CHANNELS];
    lock(&shared.buffer).fill(&mut samples);
    // SAFETY: `maxsize` bytes are mapped writable at `data`, which the pairs
    // fit within, and nothing else touches them while the buffer is ours.
    let bytes = unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), pairs * PAIR) };
    for (to, from) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&samples) {
        *to = from.to_ne_bytes();
    }
    chunk.offset = 0;
    chunk.stride = PAIR as i32;
    chunk.size = (pairs * PAIR) as u32;
}
