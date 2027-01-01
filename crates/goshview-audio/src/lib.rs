//! Sound for goshview: the host captures what its computer is playing, and the
//! viewer plays it through a [`JitterBuffer`].
//!
//! [`AudioCapture`] is what the host reads from. It delivers one format,
//! [`SAMPLE_RATE`] stereo, which is what the Opus encoder takes. On Linux it
//! is `pipewire::PipeWireCapture`, which loads libpipewire at run time, so it
//! is not needed to build or to start.

#![deny(unsafe_code)]

mod buffer;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
pub mod pipewire;
#[cfg(target_os = "windows")]
pub mod wasapi;

pub use buffer::JitterBuffer;

use std::time::{Duration, Instant};

use goshview_media::BoxError;

/// Sample pairs a second.
pub const SAMPLE_RATE: u32 = 48_000;
/// Left and right.
pub const CHANNELS: usize = 2;

/// Some audio as it was captured, of any length.
#[derive(Debug, Clone, Copy)]
pub struct AudioChunk<'a> {
    /// Interleaved left and right at [`SAMPLE_RATE`], full scale ±1.0.
    pub samples: &'a [f32],
    /// When the first pair was captured, on the clock video frames use.
    pub captured: Instant,
    /// Audio was lost just before this chunk.
    pub discontinuity: bool,
}

/// A running capture of what the computer is playing.
pub trait AudioCapture {
    /// Waits up to `timeout` for more audio. `Ok(None)` means none arrived,
    /// for example because there is nothing to play through. An error means
    /// that no more will. The chunk is valid until the next call.
    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk<'_>>, BoxError>;
}
