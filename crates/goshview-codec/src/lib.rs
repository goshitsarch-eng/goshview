//! Video encoders for the goshview host.
//!
//! [`Encoder`] is the [`VideoEncoder`] the host uses. It picks the first
//! [`Backend`] that starts, and moves to the next one if frames in memory keep
//! failing to encode, as `linux/src/encoder/tr_encoder.c` does.
//!
//! On Linux the GPU is tried first, through VA-API: H.264 and HEVC, where its
//! driver writes the stream's headers itself. Software HEVC is bundled.
//! H.264 software encoding uses libx264 or libopenh264 at run time.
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
#[cfg_attr(
    any(target_os = "macos", target_os = "windows"),
    path = "hardware_system.rs"
)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", target_os = "windows")),
    path = "hardware_none.rs"
)]
mod hardware;
// Parsed for the VA-API decoder too.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod h265;
#[cfg_attr(
    any(target_os = "macos", target_os = "windows"),
    path = "hevc_system.rs"
)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", target_os = "windows")),
    path = "hevc_none.rs"
)]
mod hardware_hevc;
mod software;
mod software_avc;
mod software_hevc;
#[cfg(target_os = "linux")]
mod vaapi;

use goshview_media::{BoxError, Codec, EncodedFrame, EncoderConfig, Frame, Pixels, VideoEncoder};

pub use convert::FrameError;
pub use error::EncodeError;

/// Failures of frames in memory after which the next backend is tried.
const FAILURES_BEFORE_FALLBACK: u32 = 3;

/// A way of encoding. The GPU comes ahead of software.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
    /// The GPU through VA-API, on Linux. It is used only with drivers that
    /// write the stream's headers themselves, and has been tried on one chip
    /// only, the Apple M5.
    Vaapi,
    /// Media Foundation on Windows (hardware preferred, software H.264 MFT fallback).
    MediaFoundation,
    /// VideoToolbox on macOS.
    VideoToolbox,
    SoftwareHevc,
    X264,
    OpenH264,
    /// Bundled pure-Rust H.264 encoder, available on every platform.
    SoftwareAvc,
}

impl Backend {
    /// Every backend there is on this system, most preferred first.
    #[cfg(target_os = "linux")]
    pub const ALL: [Backend; 5] = [
        Backend::Vaapi,
        Backend::SoftwareHevc,
        Backend::X264,
        Backend::OpenH264,
        Backend::SoftwareAvc,
    ];
    #[cfg(target_os = "windows")]
    pub const ALL: [Backend; 5] = [
        Backend::MediaFoundation,
        Backend::SoftwareHevc,
        Backend::X264,
        Backend::OpenH264,
        Backend::SoftwareAvc,
    ];
    #[cfg(target_os = "macos")]
    pub const ALL: [Backend; 5] = [
        Backend::VideoToolbox,
        Backend::SoftwareHevc,
        Backend::X264,
        Backend::OpenH264,
        Backend::SoftwareAvc,
    ];
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    pub const ALL: [Backend; 4] = [
        Backend::SoftwareHevc,
        Backend::X264,
        Backend::OpenH264,
        Backend::SoftwareAvc,
    ];

    /// The tag [`VideoEncoder::backend_name`] reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::MediaFoundation => "mf",
            Self::VideoToolbox => "videotoolbox",
            Self::SoftwareHevc => "sw_hevc",
            Self::X264 => "sw_x264",
            Self::OpenH264 => "sw_openh264",
            Self::SoftwareAvc => "sw_avc",
        }
    }

    /// Whether what the backend needs is present and working on this machine.
    /// It may still refuse a particular configuration.
    pub fn is_available(self) -> bool {
        self.encodes(Codec::H264) || self.encodes(Codec::H265)
    }

    /// Whether the backend is available and encodes `codec`.
    pub fn encodes(self, codec: Codec) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::Vaapi => vaapi::encodes(codec).is_some(),
            #[cfg(not(target_os = "linux"))]
            Self::Vaapi => false,
            #[cfg(target_os = "windows")]
            Self::MediaFoundation => ffi::mf_encode::available(codec),
            #[cfg(not(target_os = "windows"))]
            Self::MediaFoundation => false,
            #[cfg(target_os = "macos")]
            Self::VideoToolbox => ffi::vt_encode::available(codec),
            #[cfg(not(target_os = "macos"))]
            Self::VideoToolbox => false,
            Self::SoftwareHevc => codec == Codec::H265,
            Self::X264 => codec == Codec::H264 && ffi::x264::available(),
            Self::OpenH264 => codec == Codec::H264 && ffi::openh264::available(),
            Self::SoftwareAvc => codec == Codec::H264,
        }
    }

    fn start(self, config: &EncoderConfig) -> Result<Box<dyn BackendEncoder>, EncodeError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Vaapi => Ok(Box::new(vaapi::Vaapi::new(config)?)),
            #[cfg(not(target_os = "linux"))]
            Self::Vaapi => Err(EncodeError::Unsupported("VA-API is Linux's")),
            #[cfg(target_os = "windows")]
            Self::MediaFoundation => Ok(Box::new(ffi::mf_encode::MfEncoder::new(config)?)),
            #[cfg(not(target_os = "windows"))]
            Self::MediaFoundation => Err(EncodeError::Unsupported("Media Foundation is Windows's")),
            #[cfg(target_os = "macos")]
            Self::VideoToolbox => Ok(Box::new(ffi::vt_encode::VtEncoder::new(config)?)),
            #[cfg(not(target_os = "macos"))]
            Self::VideoToolbox => Err(EncodeError::Unsupported("VideoToolbox is macOS's")),
            Self::SoftwareHevc => Ok(Box::new(software_hevc::Hevc::new(config)?)),
            Self::X264 | Self::OpenH264 => Ok(Box::new(software::Software::new(self, config)?)),
            Self::SoftwareAvc => Ok(Box::new(software_avc::Avc::new(config)?)),
        }
    }
}

/// What this machine can encode with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// The backend that would be tried first.
    pub backend: Option<Backend>,
    pub h264: bool,
    /// HEVC Main is available in hardware or software.
    pub hevc: bool,
}

/// Looks for an encoder without starting one.
pub fn probe() -> Probe {
    let encodes = |codec| Backend::ALL.into_iter().any(|b| b.encodes(codec));
    Probe {
        backend: Backend::ALL.into_iter().find(|b| b.is_available()),
        h264: encodes(Codec::H264),
        hevc: encodes(Codec::H265),
    }
}

/// The pictures an encoder takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizes {
    /// The smallest width and height.
    pub min: (u32, u32),
    /// The largest width and height.
    pub max: (u32, u32),
    /// The most pixels in a picture whose sides are rounded up to multiples
    /// of 16, as it is encoded. The largest sides together may exceed it.
    pub max_pixels: u64,
}

/// The pictures that can be encoded as `codec` here, where something here
/// bounds them. `None` if software encodes `codec`, which takes over whatever
/// the GPU refuses, or if nothing encodes it at all.
pub fn sizes(codec: Codec) -> Option<Sizes> {
    let software = [
        Backend::SoftwareHevc,
        Backend::X264,
        Backend::OpenH264,
        Backend::SoftwareAvc,
    ];
    if software.into_iter().any(|backend| backend.encodes(codec)) {
        return None;
    }
    hardware_sizes(codec)
}

/// Driver bounds for a hardware-only encoder.
pub fn hardware_sizes(codec: Codec) -> Option<Sizes> {
    #[cfg(target_os = "linux")]
    return vaapi::encodes(codec);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = codec;
        None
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
/// - The GPU is used where it takes the configuration: see [`sizes`] for the
///   pictures it takes. Software can take over either SDR codec.
/// - The GPU encodes the H.264 profile asked for, or a lower one, and follows
///   the bitrate with its own rate control, which lets the first half second
///   of a busy picture run well over.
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
        let software = [Backend::X264, Backend::OpenH264];
        let mut encoder = Encoder::starting_with(CONFIG, &software, fake).unwrap();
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

    #[test]
    fn bundled_software_avc_encodes_and_decodes() {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            width: 128,
            height: 64,
            fps: 30,
            bitrate_bps: 1_000_000,
            h264_profile_idc: 100,
            h264_profile_iop: 0,
            hdr: false,
        };
        let mut encoder = Encoder::with_backends(cfg, &[Backend::SoftwareAvc]).unwrap();
        let mut decoder = decode::Decoder::software_for(Codec::H264).unwrap();
        let pixels = vec![0x80u8; 128 * 64 * 4];
        let f = Frame {
            width: 128,
            height: 64,
            pixels: Pixels::Memory {
                data: &pixels,
                stride: 128 * 4,
                format: PixelFormat::Xrgb8888,
            },
            captured: Instant::now(),
            y_invert: false,
            settle: false,
            cursor_shape: None,
        };
        let packet = encoder.encode(&f, true).unwrap().unwrap();
        assert!(packet.keyframe);
        // OpenH264 holds High-profile frames back by one picture until flushed.
        let decoded =
            decoder.decode(packet.data).unwrap().is_some() || decoder.flush().unwrap().is_some();
        assert!(decoded);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn media_foundation_h264_encodes_and_decodes() {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            width: 256,
            height: 128,
            fps: 30,
            bitrate_bps: 2_000_000,
            h264_profile_idc: 100,
            h264_profile_iop: 0,
            hdr: false,
        };
        let mut encoder = Encoder::with_backends(cfg, &[Backend::MediaFoundation]).unwrap();
        let mut decoder = decode::Decoder::software_for(Codec::H264).unwrap();
        let pixels = vec![0x60u8; 256 * 128 * 4];
        let mut got_frame = false;
        for i in 0..8 {
            let f = Frame {
                width: 256,
                height: 128,
                pixels: Pixels::Memory {
                    data: &pixels,
                    stride: 256 * 4,
                    format: PixelFormat::Xrgb8888,
                },
                captured: Instant::now(),
                y_invert: false,
                settle: false,
                cursor_shape: None,
            };
            if let Some(packet) = encoder.encode(&f, i == 0).unwrap()
                && decoder.decode(packet.data).unwrap().is_some()
            {
                got_frame = true;
                break;
            }
        }
        if !got_frame {
            got_frame = decoder.flush().unwrap().is_some();
        }
        assert!(
            got_frame,
            "Media Foundation did not produce a decodable H.264 frame"
        );
    }
}
