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
    /// The host's H.265 is more than this computer decodes. A session started
    /// now would be in H.264.
    Unsupported,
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
    pub fn start(notify: impl Fn(VideoEvent) + Send + Sync + 'static) -> std::io::Result<Self> {
        let (units, inbox) = mpsc::sync_channel::<AccessUnit>(QUEUE);
        let shared = Arc::new(Shared::default());
        let notify: Arc<dyn Fn(VideoEvent) + Send + Sync> = Arc::new(notify);
        let (state, report) = (Arc::clone(&shared), Arc::clone(&notify));
        thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || decode(inbox.iter(), &state, &*report))?;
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
    units: impl Iterator<Item = AccessUnit>,
    shared: &Shared,
    notify: &(dyn Fn(VideoEvent) + Send + Sync),
) {
    let mut decoder: Option<(VideoCodec, Decoder)> = None;
    // The planes of the picture handed on last.
    let mut shown = Vec::new();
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
        let active = match &mut decoder {
            Some((_, active)) => active,
            None => {
                let codec = match unit.codec {
                    VideoCodec::H264 => Codec::H264,
                    VideoCodec::H265 => Codec::H265,
                };
                match Decoder::for_codec(codec) {
                    Ok(new) => &mut decoder.insert((unit.codec, new)).1,
                    Err(DecodeError::Unsupported) => {
                        notify(VideoEvent::Unsupported);
                        return;
                    }
                    Err(error) => {
                        notify(VideoEvent::Failed(error.to_string()));
                        return;
                    }
                }
            }
        };
        let decoded = active.decode(&unit.data).map(|picture| {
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
            Ok(None) => {}
            Err(DecodeError::Stream(_) | DecodeError::Picture) => {
                shared.broken.store(true, Ordering::Release);
                notify(VideoEvent::KeyframeNeeded);
            }
            Err(DecodeError::Unsupported) => {
                notify(VideoEvent::Unsupported);
                return;
            }
            Err(error @ DecodeError::Unavailable) => {
                notify(VideoEvent::Failed(error.to_string()));
                return;
            }
        }
    }
}
