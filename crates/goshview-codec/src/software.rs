//! The software H.264 backends, ported from
//! `linux/src/encoder/tr_encoder_sw.c`.

use std::time::Instant;

use goshview_media::{Codec, EncoderConfig, Frame};

use crate::convert::I420;
use crate::error::EncodeError;
use crate::ffi::{openh264, x264};
use crate::{Backend, BackendEncoder};

const MIN_BITRATE: u32 = 200_000;
const MAX_BITRATE: u32 = 50_000_000;
const DEFAULT_BITRATE: u32 = 4_000_000;
const DEFAULT_FPS: u32 = 60;
const MAX_FPS: u32 = 240;
/// The largest frame capture hands out, and far past what H.264 levels allow.
const MAX_SIDE: u32 = 16384;

pub(crate) fn clamp_bitrate(bitrate_bps: u32) -> u32 {
    bitrate_bps.clamp(MIN_BITRATE, MAX_BITRATE)
}

/// The nearest even size not above `side`, and at least 2.
fn even(side: u32) -> u32 {
    (side & !1).max(2)
}

fn thread_count() -> u16 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4) as u16)
}

/// The settings every backend takes, made safe to hand on.
pub(crate) struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

fn settings(config: &EncoderConfig) -> Result<Settings, EncodeError> {
    if config.codec != Codec::H264 {
        return Err(EncodeError::Unsupported("software encodes H.264 only"));
    }
    if config.hdr {
        return Err(EncodeError::Unsupported("software does not encode HDR"));
    }
    sized(config)
}

/// The size, frame rate and bitrate of `config`, held to what any backend
/// could take.
pub(crate) fn sized(config: &EncoderConfig) -> Result<Settings, EncodeError> {
    if config.width == 0 || config.height == 0 {
        return Err(EncodeError::Unsupported("the picture has no size"));
    }
    if config.width > MAX_SIDE || config.height > MAX_SIDE {
        return Err(EncodeError::Unsupported("the picture is too large"));
    }
    Ok(Settings {
        width: even(config.width),
        height: even(config.height),
        fps: match config.fps {
            fps @ 1..=MAX_FPS => fps,
            _ => DEFAULT_FPS,
        },
        bitrate_bps: clamp_bitrate(match config.bitrate_bps {
            0 => DEFAULT_BITRATE,
            bitrate => bitrate,
        }),
    })
}

enum Library {
    X264(x264::Encoder),
    OpenH264(openh264::Encoder),
}

pub(crate) struct Software {
    library: Library,
    bitrate_bps: u32,
    picture: I420,
    output: Vec<u8>,
    /// When the first frame was captured; timestamps count from here.
    epoch: Option<Instant>,
    frames: i64,
    /// A keyframe was asked for and none has come out yet.
    keyframe_wanted: bool,
}

impl Software {
    pub(crate) fn new(backend: Backend, config: &EncoderConfig) -> Result<Self, EncodeError> {
        let Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = settings(config)?;
        // Smaller than a macroblock, OpenH264 starts and then fails every frame.
        if backend == Backend::OpenH264 && width.min(height) < 16 {
            return Err(EncodeError::Unsupported(
                "OpenH264 needs sides of at least 16",
            ));
        }
        let profile_idc = config.h264_profile_idc;
        let threads = thread_count();
        let library = match backend {
            Backend::X264 => x264::Encoder::new(&x264::Params {
                width,
                height,
                fps,
                bitrate_bps,
                profile_idc,
                threads,
            })
            .map(Library::X264),
            Backend::OpenH264 => openh264::Encoder::new(&openh264::Params {
                width,
                height,
                fps,
                bitrate_bps,
                profile_idc,
                threads,
            })
            .map(Library::OpenH264),
            Backend::Vaapi
            | Backend::MediaFoundation
            | Backend::VideoToolbox
            | Backend::SoftwareHevc
            | Backend::SoftwareAvc => Err("not a software H.264 backend"),
        }
        .map_err(EncodeError::Start)?;
        Ok(Self {
            library,
            bitrate_bps,
            picture: I420::new(width, height),
            output: Vec::with_capacity(256 * 1024),
            epoch: None,
            frames: 0,
            keyframe_wanted: false,
        })
    }
}

impl BackendEncoder for Software {
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError> {
        // Held until it is met, so a frame that fails does not lose it.
        self.keyframe_wanted |= force_keyframe;
        self.output.clear();
        self.picture.load(frame).map_err(EncodeError::Frame)?;

        let keyframe = match &mut self.library {
            Library::X264(x264) => {
                let pts = self.frames;
                x264.encode(
                    &mut self.picture,
                    self.keyframe_wanted,
                    pts,
                    &mut self.output,
                )
            }
            Library::OpenH264(openh264) => {
                let epoch = *self.epoch.get_or_insert(frame.captured);
                let milliseconds = frame.captured.saturating_duration_since(epoch).as_millis();
                openh264.encode(
                    &mut self.picture,
                    self.keyframe_wanted,
                    milliseconds as i64,
                    &mut self.output,
                )
            }
        }
        .map_err(|code| EncodeError::Library {
            operation: "encode",
            code,
        })?;
        self.frames += 1;
        if keyframe == Some(true) {
            self.keyframe_wanted = false;
        }
        Ok(keyframe)
    }

    fn output(&self) -> &[u8] {
        &self.output
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), EncodeError> {
        let previous = self.bitrate_bps;
        self.bitrate_bps = clamp_bitrate(bitrate_bps);
        match &mut self.library {
            Library::X264(x264) => x264.set_bitrate(self.bitrate_bps),
            Library::OpenH264(openh264) => openh264.set_bitrate(previous, self.bitrate_bps),
        }
        .map_err(|code| EncodeError::Library {
            operation: "set bitrate",
            code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> EncoderConfig {
        EncoderConfig {
            codec: Codec::H264,
            width: 1281,
            height: 1,
            fps: 0,
            bitrate_bps: 0,
            h264_profile_idc: 100,
            h264_profile_iop: 0,
            hdr: false,
        }
    }

    #[test]
    fn settings_are_clamped_as_in_c() {
        let clamped = settings(&config()).unwrap();
        assert_eq!((clamped.width, clamped.height), (1280, 2));
        assert_eq!((clamped.fps, clamped.bitrate_bps), (60, 4_000_000));

        let mut wild = config();
        (wild.fps, wild.bitrate_bps) = (241, 1);
        let clamped = settings(&wild).unwrap();
        assert_eq!((clamped.fps, clamped.bitrate_bps), (60, 200_000));
        (wild.fps, wild.bitrate_bps) = (240, u32::MAX);
        let clamped = settings(&wild).unwrap();
        assert_eq!((clamped.fps, clamped.bitrate_bps), (240, 50_000_000));
    }

    #[test]
    fn unsupported_settings_are_refused() {
        for change in [
            |c: &mut EncoderConfig| c.codec = Codec::H265,
            |c: &mut EncoderConfig| c.hdr = true,
            |c: &mut EncoderConfig| c.width = 0,
            |c: &mut EncoderConfig| c.height = 0,
            |c: &mut EncoderConfig| c.width = 20_000,
        ] {
            let mut config = config();
            change(&mut config);
            assert!(matches!(
                settings(&config),
                Err(EncodeError::Unsupported(_))
            ));
        }
    }
}
