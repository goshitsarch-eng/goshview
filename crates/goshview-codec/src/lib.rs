//! Video encoders for the goshview host.
//!
//! [`Encoder`] is the [`VideoEncoder`] the host uses. It picks the first
//! [`Backend`] that starts, and moves to the next one if frames in memory keep
//! failing to encode, as `linux/src/encoder/tr_encoder.c` does.
//!
//! The backends so far are software H.264 through libx264 or libopenh264,
//! whichever is installed, loaded at run time. Neither is needed to build.
//!
//! ```no_run
//! use std::time::Instant;
//! use goshview_codec::Encoder;
//! use goshview_media::*;
//!
//! let mut encoder = Encoder::new(EncoderConfig {
//!     codec: Codec::H264,
//!     width: 1280,
//!     height: 720,
//!     fps: 60,
//!     bitrate_bps: 8_000_000,
//!     h264_profile_idc: 100,
//!     h264_profile_iop: 0,
//!     hdr: false,
//! })?;
//! let pixels = vec![0; 1280 * 720 * 4];
//! let frame = Frame {
//!     width: 1280,
//!     height: 720,
//!     pixels: Pixels::Memory { data: &pixels, stride: 1280 * 4, format: PixelFormat::Xrgb8888 },
//!     captured: Instant::now(),
//!     y_invert: false,
//!     settle: false,
//!     cursor_shape: None,
//! };
//! if let Some(packet) = encoder.encode(&frame, false)? {
//!     println!("{} bytes, keyframe: {}", packet.data.len(), packet.keyframe);
//! }
//! # Ok::<(), goshview_media::BoxError>(())
//! ```

#![deny(unsafe_code)]

pub mod convert;
pub mod decode;
mod error;
mod ffi;
// Parsed for the VA-API decoder, which is Linux's.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod h264;
#[cfg_attr(target_os = "macos", path = "hardware_vt.rs")]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    path = "hardware_none.rs"
)]
mod hardware;
mod software;

use goshview_media::{BoxError, Codec, EncodedFrame, EncoderConfig, Frame, Pixels, VideoEncoder};

pub use convert::FrameError;
pub use error::EncodeError;

/// Failures of frames in memory after which the next backend is tried.
const FAILURES_BEFORE_FALLBACK: u32 = 3;

/// A way of encoding. Hardware backends will join ahead of the software ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
    X264,
    OpenH264,
}

impl Backend {
    /// Every backend, most preferred first.
    pub const ALL: [Backend; 2] = [Backend::X264, Backend::OpenH264];

    /// The tag [`VideoEncoder::backend_name`] reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::X264 => "sw_x264",
            Self::OpenH264 => "sw_openh264",
        }
    }

    /// Whether what the backend needs is present and working on this machine.
    /// It may still refuse a particular configuration.
    pub fn is_available(self) -> bool {
        match self {
            Self::X264 => ffi::x264::available(),
            Self::OpenH264 => ffi::openh264::available(),
        }
    }

    fn start(self, config: &EncoderConfig) -> Result<Box<dyn BackendEncoder>, EncodeError> {
        match self {
            Self::X264 | Self::OpenH264 => Ok(Box::new(software::Software::new(self, config)?)),
        }
    }
}

/// What this machine can encode with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// The backend that would be tried first.
    pub backend: Option<Backend>,
    pub h264: bool,
    pub hevc: bool,
}

/// Looks for an encoder without starting one.
pub fn probe() -> Probe {
    let backend = Backend::ALL.into_iter().find(|b| b.is_available());
    Probe {
        backend,
        h264: backend.is_some(),
        hevc: false,
    }
}

/// One started backend. Output is kept by the backend so that a failed frame
/// can be retried on another before anything borrows from either.
trait BackendEncoder: Send {
    /// Whether what [`Self::output`] now holds is a keyframe, or `None` if
    /// nothing was emitted.
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError>;
    fn output(&self) -> &[u8];
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), EncodeError>;
}

type Start = fn(Backend, &EncoderConfig) -> Result<Box<dyn BackendEncoder>, EncodeError>;

/// The host's encoder: one backend at a time, with others to fall back on.
///
/// - Frames of any size and packed format are accepted in memory; DMA-BUF
///   frames are refused with [`FrameError::DmaBuf`].
/// - Odd configured sides are rounded down to even.
/// - [`Frame::settle`] needs nothing special: a repeated picture is encoded
///   like any other, and the encoder spends the bits sharpening it.
/// - A requested keyframe stays requested until one has been emitted.
/// - libopenh264 does not always follow the bitrate. It skips no frames, so busy
///   pictures cannot be squeezed below some rate, and raised from a very low one
///   it takes around twenty seconds of video to climb to the new target.
/// - [`EncoderConfig::h264_profile_iop`] is not used. libx264 emits constrained
///   baseline whatever profile is asked for, its fastest preset using nothing
///   more; libopenh264 follows [`EncoderConfig::h264_profile_idc`].
pub struct Encoder {
    config: EncoderConfig,
    active: Box<dyn BackendEncoder>,
    backend: Backend,
    /// Backends after the active one.
    fallbacks: Vec<Backend>,
    start: Start,
    failures: u32,
}

impl Encoder {
    /// Starts the most preferred backend that accepts `config`.
    pub fn new(config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::with_backends(config, &Backend::ALL)
    }

    /// Like [`Self::new`], choosing only among `backends`, in order.
    pub fn with_backends(config: EncoderConfig, backends: &[Backend]) -> Result<Self, EncodeError> {
        Self::starting_with(config, backends, |backend, config| backend.start(config))
    }

    fn starting_with(
        config: EncoderConfig,
        backends: &[Backend],
        start: Start,
    ) -> Result<Self, EncodeError> {
        let mut tried = Vec::new();
        for (index, &backend) in backends.iter().enumerate() {
            match start(backend, &config) {
                Ok(active) => {
                    return Ok(Self {
                        config,
                        active,
                        backend,
                        fallbacks: backends[index + 1..].to_vec(),
                        start,
                        failures: 0,
                    });
                }
                Err(why) => tried.push((backend, Box::new(why))),
            }
        }
        Err(EncodeError::NoBackend(tried))
    }

    /// Moves to the next backend that starts, if there is one.
    fn fall_back(&mut self) -> bool {
        for index in 0..self.fallbacks.len() {
            let backend = self.fallbacks[index];
            if let Ok(active) = (self.start)(backend, &self.config) {
                self.active = active;
                self.backend = backend;
                self.fallbacks.drain(..=index);
                self.failures = 0;
                return true;
            }
        }
        false
    }

    fn encode_or_fall_back(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError> {
        let error = match self.active.encode(frame, force_keyframe) {
            Ok(keyframe) => {
                self.failures = 0;
                return Ok(keyframe);
            }
            Err(error) => error,
        };
        // A DMA-BUF failure is for the host to handle, by capturing into
        // memory instead.
        if !matches!(frame.pixels, Pixels::Memory { .. }) {
            return Err(error);
        }
        self.failures += 1;
        if self.failures < FAILURES_BEFORE_FALLBACK || !self.fall_back() {
            return Err(error);
        }
        self.active.encode(frame, true)
    }
}

impl VideoEncoder for Encoder {
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame<'_>>, BoxError> {
        let keyframe = self.encode_or_fall_back(frame, force_keyframe)?;
        Ok(keyframe.map(|keyframe| EncodedFrame {
            data: self.active.output(),
            keyframe,
        }))
    }

    /// The bitrate is held between 200 kbit/s and 50 Mbit/s.
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), BoxError> {
        // Kept so that a fallback starts at the current rate.
        self.config.bitrate_bps = bitrate_bps;
        self.active.set_bitrate(bitrate_bps)?;
        Ok(())
    }

    fn codec(&self) -> Codec {
        self.config.codec
    }

    fn backend_name(&self) -> &'static str {
        self.backend.name()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use goshview_media::PixelFormat;

    use super::*;

    /// Fails x264 whenever the frame is one pixel wide, and reports the
    /// bitrate it was started with as its output.
    struct Fake {
        backend: Backend,
        output: Vec<u8>,
    }

    impl BackendEncoder for Fake {
        fn encode(
            &mut self,
            frame: &Frame<'_>,
            force_keyframe: bool,
        ) -> Result<Option<bool>, EncodeError> {
            if self.backend == Backend::X264 && frame.width == 1 {
                return Err(EncodeError::Start("no"));
            }
            Ok(Some(force_keyframe))
        }

        fn output(&self) -> &[u8] {
            &self.output
        }

        fn set_bitrate(&mut self, _bitrate_bps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    fn fake(
        backend: Backend,
        config: &EncoderConfig,
    ) -> Result<Box<dyn BackendEncoder>, EncodeError> {
        Ok(Box::new(Fake {
            backend,
            output: config.bitrate_bps.to_be_bytes().to_vec(),
        }))
    }

    const CONFIG: EncoderConfig = EncoderConfig {
        codec: Codec::H264,
        width: 64,
        height: 64,
        fps: 30,
        bitrate_bps: 1_000_000,
        h264_profile_idc: 100,
        h264_profile_iop: 0,
        hdr: false,
    };

    fn frame(width: u32) -> Frame<'static> {
        Frame {
            width,
            height: 1,
            pixels: Pixels::Memory {
                data: &[0; 8],
                stride: 0,
                format: PixelFormat::Xrgb8888,
            },
            captured: Instant::now(),
            y_invert: false,
            settle: false,
            cursor_shape: None,
        }
    }

    #[test]
    fn three_failures_move_to_the_next_backend() {
        let mut encoder = Encoder::starting_with(CONFIG, &Backend::ALL, fake).unwrap();
        encoder.set_bitrate(2_000_000).unwrap();
        for _ in 0..2 {
            assert!(encoder.encode(&frame(1), false).is_err());
            assert_eq!(encoder.backend_name(), "sw_x264");
        }
        // A good frame forgives the earlier ones.
        assert!(encoder.encode(&frame(2), false).is_ok());
        for _ in 0..2 {
            assert!(encoder.encode(&frame(1), false).is_err());
        }
        assert_eq!(encoder.backend_name(), "sw_x264");

        // The third in a row is retried as a keyframe on the next backend,
        // started with the latest bitrate.
        let packet = encoder.encode(&frame(1), false).unwrap().unwrap();
        assert!(packet.keyframe);
        assert_eq!(packet.data, 2_000_000u32.to_be_bytes());
        assert_eq!(encoder.backend_name(), "sw_openh264");
    }

    #[test]
    fn the_last_backend_keeps_reporting_failures() {
        let mut encoder = Encoder::starting_with(CONFIG, &[Backend::X264], fake).unwrap();
        for _ in 0..5 {
            assert!(encoder.encode(&frame(1), false).is_err());
        }
        assert_eq!(encoder.backend_name(), "sw_x264");
        assert!(encoder.encode(&frame(2), false).is_ok());
    }

    #[test]
    fn nothing_to_try_is_an_error() {
        assert!(matches!(
            Encoder::with_backends(CONFIG, &[]),
            Err(EncodeError::NoBackend(tried)) if tried.is_empty()
        ));
    }
}
