//! Turns the access units of a session into pictures, on a thread of its own.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use goshview_codec::decode::{Codec, DecodeError, Decoder};
use goshview_rtc::VideoCodec;
use goshview_rtc::rtp::AccessUnit;

/// Access units waiting to be decoded before the decoder is judged too slow.
const QUEUE: usize = 30;

/// A retry may only move down this list. Each new call starts at the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Gpu265,
    Gpu264,
    Cpu265,
    Cpu264,
}

impl Mode {
    pub fn hevc(self) -> bool {
        matches!(self, Self::Gpu265 | Self::Cpu265)
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Gpu265 => Some(Self::Gpu264),
            Self::Gpu264 => Some(Self::Cpu265),
            Self::Cpu265 => Some(Self::Cpu264),
            Self::Cpu264 => None,
        }
    }

    pub fn choose(mut self, hevc: bool, avc: bool, gpu: impl Fn(Codec) -> bool) -> Option<Self> {
        loop {
            let available = match self {
                Self::Gpu265 => hevc && gpu(Codec::H265),
                Self::Gpu264 => avc && gpu(Codec::H264),
                Self::Cpu265 => hevc,
                Self::Cpu264 => avc,
            };
            if available {
                return Some(self);
            }
            self = self.next()?;
        }
    }

    // An H.265 offer includes H.264. Respect an H.264 answer without
    // asking the host for the same unavailable codec again.
    fn negotiated(self, codec: VideoCodec) -> Self {
        match (self, codec) {
            (Self::Gpu265, VideoCodec::H264) => Self::Gpu264,
            (Self::Cpu265, VideoCodec::H264) => Self::Cpu264,
            _ => self,
        }
    }

    fn open(self) -> Result<Decoder, DecodeError> {
        let codec = if self.hevc() {
            Codec::H265
        } else {
            Codec::H264
        };
        match self {
            Self::Gpu265 | Self::Gpu264 => Decoder::hardware_only(codec),
            Self::Cpu265 | Self::Cpu264 => Decoder::software_for(codec),
        }
    }

    fn failure(self) -> VideoEvent {
        self.next().map(VideoEvent::Retry).unwrap_or_else(|| {
            VideoEvent::Failed("No video decoder could display this stream".into())
        })
    }
}

/// A picture ready to draw: blue, green, red, alpha.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// Decoded on the GPU.
    pub hardware: bool,
    pub codec: VideoCodec,
}

/// What the decoder tells the application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEvent {
    /// A newer picture is waiting in [`Video::take`].
    Picture,
    /// Nothing more can be shown until the host sends a keyframe.
    KeyframeNeeded,
    /// Reconnect with the next choice for this call only.
    Retry(Mode),
    Failed(String),
}

#[derive(Default)]
struct Shared {
    /// Only the newest picture: one that was never drawn is not worth keeping.
    newest: Mutex<Option<Picture>>,
    /// A unit was dropped, so the next one that helps is a keyframe.
    broken: AtomicBool,
    /// Nobody is looking: nothing is decoded.
    paused: AtomicBool,
    /// Bytes of video that have arrived.
    received: AtomicU64,
}

/// The decoding thread. It ends when this is dropped.
#[derive(Clone)]
pub struct Video {
    units: SyncSender<AccessUnit>,
    shared: Arc<Shared>,
    notify: Arc<dyn Fn(VideoEvent) + Send + Sync>,
}

impl Video {
    pub fn start(
        mode: Mode,
        notify: impl Fn(VideoEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let (units, inbox) = mpsc::sync_channel::<AccessUnit>(QUEUE);
        let shared = Arc::new(Shared::default());
        let notify: Arc<dyn Fn(VideoEvent) + Send + Sync> = Arc::new(notify);
        let (state, report) = (Arc::clone(&shared), Arc::clone(&notify));
        thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || decode(mode, inbox.iter(), &state, &*report))?;
        Ok(Self {
            units,
            shared,
            notify,
        })
    }

    /// Queues one access unit. Never blocks.
    pub fn push(&self, unit: AccessUnit) {
        let bytes = unit.data.len() as u64;
        self.shared.received.fetch_add(bytes, Ordering::Relaxed);
        if self.shared.paused.load(Ordering::Acquire) {
            return;
        }
        if matches!(self.units.try_send(unit), Err(TrySendError::Full(_)))
            && !self.shared.broken.swap(true, Ordering::AcqRel)
        {
            (self.notify)(VideoEvent::KeyframeNeeded);
        }
    }

    /// Stops or resumes decoding. What was dropped meanwhile is built upon by
    /// what follows, so ask the host for a keyframe on resuming.
    pub fn set_paused(&self, paused: bool) {
        if !paused {
            self.shared.broken.store(true, Ordering::Release);
        }
        self.shared.paused.store(paused, Ordering::Release);
    }

    /// Bytes of video that have arrived so far.
    pub fn received(&self) -> u64 {
        self.shared.received.load(Ordering::Relaxed)
    }

    /// The newest picture, if there is one not yet taken.
    pub fn take(&self) -> Option<Picture> {
        self.shared
            .newest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

fn decode(
    mode: Mode,
    units: impl Iterator<Item = AccessUnit>,
    shared: &Shared,
    notify: &(dyn Fn(VideoEvent) + Send + Sync),
) {
    let mut decoder: Option<(VideoCodec, Decoder)> = None;
    // The planes of the picture handed on last.
    let mut shown = Vec::new();
    // A decoder can accept a stream but never return a picture. Allow for
    // buffering and transient packet loss, then advance instead of stalling.
    let mut empty = 0;
    let mut bad_keys = 0;
    for unit in units {
        if shared.broken.load(Ordering::Acquire) {
            if !unit.keyframe {
                continue;
            }
            shared.broken.store(false, Ordering::Release);
            if let Some((_, active)) = &mut decoder
                && active.reset().is_err()
            {
                decoder = None;
            }
        }
        // A session's codec can change when it is negotiated again.
        decoder = decoder.filter(|(codec, _)| *codec == unit.codec);
        let selected = mode.negotiated(unit.codec);
        if selected.hevc() != (unit.codec == VideoCodec::H265) {
            notify(VideoEvent::Failed(
                "The host sent an unrequested codec".into(),
            ));
            return;
        }
        let active = match &mut decoder {
            Some((_, active)) => active,
            None => match selected.open() {
                Ok(new) => &mut decoder.insert((unit.codec, new)).1,
                Err(_) => {
                    notify(selected.failure());
                    return;
                }
            },
        };
        let decoded = active.decode(&unit.data).map(|picture| {
            if picture.is_some() {
                empty = 0;
                bad_keys = 0;
            } else {
                empty += 1;
            }
            let changed = picture.filter(|picture| picture.differs_from(&mut shown));
            changed.map(|picture| {
                let mut bgra = Vec::new();
                picture.to_bgra(&mut bgra);
                (picture.width() as u32, picture.height() as u32, bgra)
            })
        });
        match decoded {
            Ok(Some((width, height, bgra))) => {
                let picture = Picture {
                    width,
                    height,
                    bgra,
                    hardware: active.is_hardware(),
                    codec: unit.codec,
                };
                let waiting = shared
                    .newest
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replace(picture);
                // One notice covers however many pictures replace each other.
                if waiting.is_none() {
                    notify(VideoEvent::Picture);
                }
            }
            Ok(None) if empty >= 12 => {
                notify(selected.failure());
                return;
            }
            Ok(None) => {}
            Err(DecodeError::Stream(_) | DecodeError::Picture) => {
                if unit.keyframe {
                    bad_keys += 1;
                    if bad_keys >= 3 {
                        notify(selected.failure());
                        return;
                    }
                }
                shared.broken.store(true, Ordering::Release);
                notify(VideoEvent::KeyframeNeeded);
            }
            Err(DecodeError::Unsupported) => {
                notify(selected.failure());
                return;
            }
            Err(error @ DecodeError::Unavailable) => {
                notify(VideoEvent::Failed(error.to_string()));
                return;
            }
        }
    }
}

#[cfg(test)]
mod preference_tests {
    use super::{AccessUnit, Codec, Mode::*, Shared, VideoCodec, VideoEvent, decode};

    #[test]
    fn failed_keyframes_advance_once_after_recovery_attempts() {
        let units = (0..5).map(|rtp_timestamp| AccessUnit {
            codec: VideoCodec::H265,
            keyframe: true,
            data: vec![0, 0, 0, 1, 38, 1, 0],
            rtp_timestamp,
        });
        let events = std::sync::Mutex::new(Vec::new());
        decode(Cpu265, units, &Shared::default(), &|event| {
            events.lock().unwrap().push(event)
        });
        assert_eq!(
            events.into_inner().unwrap(),
            [
                VideoEvent::KeyframeNeeded,
                VideoEvent::KeyframeNeeded,
                VideoEvent::Retry(Cpu264)
            ]
        );
    }

    #[test]
    fn hardware_before_software_and_hevc_first_in_each() {
        let mut mode = Some(Gpu265);
        for expected in [Gpu265, Gpu264, Cpu265, Cpu264] {
            let choice = mode.unwrap().choose(true, true, |_| true).unwrap();
            assert_eq!(choice, expected);
            mode = choice.next();
        }
        assert_eq!(mode, None);
        assert_eq!(Gpu265.negotiated(VideoCodec::H264), Gpu264);
        assert_eq!(Cpu265.negotiated(VideoCodec::H264), Cpu264);
        assert!(matches!(Cpu264.failure(), VideoEvent::Failed(_)));
        assert_eq!(
            Gpu265.choose(true, true, |c| c == Codec::H264),
            Some(Gpu264)
        );
        assert_eq!(Gpu265.choose(true, true, |_| false), Some(Cpu265));
        assert_eq!(Gpu265.choose(false, true, |_| false), Some(Cpu264));
        assert_eq!(Gpu264.choose(true, false, |_| true), Some(Cpu265));
        assert_eq!(Cpu264.choose(true, false, |_| true), None);
    }
}
