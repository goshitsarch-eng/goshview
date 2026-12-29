//! Stand-ins for the screen, the encoder, the sound and the input devices, and
//! a viewer that connects over loopback.

#![allow(dead_code)] // Each test binary uses its own part.

pub mod host;
pub mod sound;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use goshview_audio::{AudioCapture, AudioChunk, SAMPLE_RATE};
use goshview_host::pipeline::{CaptureRequest, Injector, Media};
use goshview_media::{
    BoxError, Codec, EncodedFrame, EncoderConfig, Frame, InputSink, Modifiers, PixelFormat, Pixels,
    ScreenCapture, VideoEncoder,
};
use goshview_proto::input::{HostMessage, ModifierBits, ViewerMessage};
use goshview_rtc::rtp::AccessUnit;
use goshview_rtc::session::driver::{Driver, Socket};
use goshview_rtc::session::{ViewerEvent, ViewerSession};

pub const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct State {
    pub log: Vec<String>,
    /// The screen keeps changing.
    pub moving: bool,
    /// The display being captured has been unplugged.
    pub unplugged: bool,
    /// The sound capture fails, once.
    pub mute: bool,
}

/// What the stand-ins share with the test.
#[derive(Clone, Default)]
pub struct World(pub Arc<Mutex<State>>);

impl World {
    pub fn note(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().log.push(entry.into());
    }

    pub fn log(&self) -> Vec<String> {
        self.0.lock().unwrap().log.clone()
    }

    pub fn wait_for(&self, entry: &str) {
        let end = Instant::now() + WAIT;
        while !self.log().iter().any(|e| e == entry) {
            assert!(Instant::now() < end, "no {entry:?} in {:?}", self.log());
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct FakeScreen {
    world: World,
    display: String,
    settle: bool,
}

impl ScreenCapture for FakeScreen {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        thread::sleep(Duration::from_millis(10).min(timeout));
        let (moving, unplugged) = {
            let state = self.world.0.lock().unwrap();
            (state.moving, state.unplugged)
        };
        if unplugged {
            self.display = "PHYSICAL".into();
        }
        if !(moving || unplugged || std::mem::take(&mut self.settle)) {
            return Ok(None);
        }
        Ok(Some(Frame {
            width: 1920,
            height: 1080,
            pixels: Pixels::Memory {
                data: &[0; 4],
                stride: 1920 * 4,
                format: PixelFormat::Xrgb8888,
            },
            captured: Instant::now(),
            y_invert: false,
            settle: false,
            cursor_shape: Some(1),
        }))
    }

    fn set_max_fps(&mut self, fps: u32) {
        self.world.note(format!("max fps {fps}"));
    }

    fn set_show_cursor(&mut self, show: bool) {
        self.world.note(format!("show cursor {show}"));
    }

    fn request_settle(&mut self) {
        self.settle = true;
    }

    fn display_id(&self) -> String {
        self.display.clone()
    }
}

struct FakeEncoder {
    data: Vec<u8>,
}

impl VideoEncoder for FakeEncoder {
    fn encode(
        &mut self,
        _frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame<'_>>, BoxError> {
        const START: [u8; 4] = [0, 0, 0, 1];
        self.data.clear();
        if force_keyframe {
            for nal in [
                &[0x67, 0x64, 0x00, 0x34, 0xac][..],
                &[0x68, 0xee, 0x3c, 0x80],
            ] {
                self.data.extend_from_slice(&START);
                self.data.extend_from_slice(nal);
            }
        }
        self.data.extend_from_slice(&START);
        self.data.push(if force_keyframe { 0x65 } else { 0x41 });
        // Enough to need fragmenting.
        self.data.extend_from_slice(&[0x9a; 5000]);
        Ok(Some(EncodedFrame {
            data: &self.data,
            keyframe: force_keyframe,
        }))
    }

    fn set_bitrate(&mut self, _bitrate_bps: u32) -> Result<(), BoxError> {
        Ok(())
    }

    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn backend_name(&self) -> &'static str {
        "fake"
    }
}

struct FakeInput(World);

impl InputSink for FakeInput {
    fn pointer_move(&mut self, _x: f64, _y: f64) {}
    fn pointer_button(&mut self, _button: u32, _down: bool) {}
    fn scroll(&mut self, _dx: f64, _dy: f64) {}
    fn key(&mut self, code: &str, down: bool, _modifiers: Modifiers) {
        self.0.note(format!("key {code} {down}"));
    }
    fn text(&mut self, text: &str) {
        self.0.note(format!("text {text}"));
    }
    fn release_all(&mut self) {
        self.0.note("release all");
    }
}

impl Injector for FakeInput {
    fn set_display(&mut self, display_id: &str) {
        self.0.note(format!("input display {display_id}"));
    }
}

/// The pairs in each chunk of the stand-in sound, not a whole Opus frame.
const CHUNK: u64 = 512;

/// A tone on each channel, delivered as fast as it would be played.
struct FakeAudio {
    world: World,
    started: Instant,
    /// Sample pairs delivered.
    sent: u64,
    chunk: Vec<f32>,
}

impl AudioCapture for FakeAudio {
    fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk<'_>>, BoxError> {
        if std::mem::take(&mut self.world.0.lock().unwrap().mute) {
            return Err("the sound went away".into());
        }
        let time = |pairs| Duration::from_micros(pairs * 1_000_000 / u64::from(SAMPLE_RATE));
        let captured = self.started + time(self.sent);
        let wait =
            (self.started + time(self.sent + CHUNK)).saturating_duration_since(Instant::now());
        if wait > timeout {
            thread::sleep(timeout);
            return Ok(None);
        }
        thread::sleep(wait);
        let first = self.sent;
        self.chunk.clear();
        self.chunk.extend((first..first + CHUNK).flat_map(|n| {
            let at = |hz: f32| 0.25 * (TAU * hz * n as f32 / SAMPLE_RATE as f32).sin();
            [at(440.0), at(880.0)]
        }));
        self.sent += CHUNK;
        Ok(Some(AudioChunk {
            samples: &self.chunk,
            captured,
            discontinuity: false,
        }))
    }
}

impl Drop for FakeAudio {
    fn drop(&mut self) {
        self.world.note("audio stop");
    }
}

pub fn media(world: &World) -> Media {
    let (screens, encoders, inputs) = (world.clone(), world.clone(), world.clone());
    let speakers = world.clone();
    Media {
        audio: Some(Box::new(move || {
            speakers.note("audio start");
            Ok(Box::new(FakeAudio {
                world: speakers.clone(),
                started: Instant::now(),
                sent: 0,
                chunk: Vec::new(),
            }) as Box<dyn AudioCapture>)
        })),
        capture: Box::new(move |request: &CaptureRequest| {
            if request.display_id == "MISSING" {
                return Err("no such display".into());
            }
            screens.note(format!("capture {}", request.display_id));
            Ok(Box::new(FakeScreen {
                world: screens.clone(),
                display: request.display_id.clone(),
                settle: true,
            }) as Box<dyn ScreenCapture>)
        }),
        encoder: Box::new(move |config: &EncoderConfig| {
            encoders.note(format!("encoder {}x{}", config.width, config.height));
            Ok(Box::new(FakeEncoder { data: Vec::new() }) as Box<dyn VideoEncoder>)
        }),
        input: Some(Box::new(move || {
            Ok(Box::new(FakeInput(inputs)) as Box<dyn Injector>)
        })),
    }
}

/// The viewer's end of a call.
pub struct Viewer {
    pub world: World,
    pub driver: Driver<ViewerSession>,
    pub events: Receiver<ViewerEvent>,
    /// Events received while waiting for something else.
    unmatched: RefCell<VecDeque<ViewerEvent>>,
}

impl Viewer {
    pub fn start(world: World, session: ViewerSession, socket: Socket) -> Self {
        let (send_event, events) = mpsc::channel();
        let driver = Driver::spawn(session, socket, move |event| {
            let _ = send_event.send(event);
        })
        .unwrap();
        Self {
            world,
            driver,
            events,
            unmatched: RefCell::default(),
        }
    }

    pub fn wait<T>(&self, what: &str, mut pick: impl FnMut(&ViewerEvent) -> Option<T>) -> T {
        let mut unmatched = self.unmatched.borrow_mut();
        let earlier = unmatched
            .iter()
            .enumerate()
            .find_map(|(i, event)| Some((i, pick(event)?)));
        if let Some((i, found)) = earlier {
            unmatched.remove(i);
            return found;
        }
        let end = Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {what}; host log {:?}", self.world.log()));
            if let Some(found) = pick(&event) {
                return found;
            }
            unmatched.push_back(event);
        }
    }

    pub fn video(&self, keyframe: bool) -> AccessUnit {
        self.wait("video", |event| match event {
            ViewerEvent::Video(unit) if unit.keyframe == keyframe => Some(unit.clone()),
            _ => None,
        })
    }

    /// The next packet of sound and its timestamp.
    pub fn audio(&self) -> (Vec<u8>, u32) {
        self.wait("audio", |event| match event {
            ViewerEvent::Audio {
                opus,
                rtp_timestamp,
                ..
            } => Some((opus.clone(), *rtp_timestamp)),
            _ => None,
        })
    }

    /// The offer that asks the host for sound.
    pub fn offer_audio(&self) -> String {
        self.driver
            .query(|viewer| viewer.offer_audio().unwrap())
            .unwrap()
    }

    pub fn answer(&self, sdp: &str) {
        let sdp = sdp.to_owned();
        self.driver
            .query(move |viewer| viewer.handle_answer(&sdp).unwrap())
            .unwrap();
    }

    pub fn message(&self, wanted: &HostMessage) {
        self.wait(&format!("{wanted:?}"), |event| match event {
            ViewerEvent::Message { data, .. } => {
                (HostMessage::decode(data).as_ref() == Some(wanted)).then_some(())
            }
            _ => None,
        });
    }

    pub fn send(&self, message: ViewerMessage) {
        let payload = message.encode().unwrap();
        self.driver.send(move |viewer, _, _| {
            viewer.send_data(payload.binary, &payload.data).unwrap();
        });
    }

    pub fn drain(&self) {
        thread::sleep(Duration::from_millis(200));
        while self.events.try_recv().is_ok() {}
        self.unmatched.borrow_mut().clear();
    }

    pub fn key(&self, code: &str) {
        self.send(ViewerMessage::Key {
            down: true,
            modifiers: ModifierBits::default(),
            repeat: false,
            code: code.into(),
        });
        self.world.wait_for(&format!("key {code} true"));
    }

    pub fn wait_for_disconnect(&self) {
        self.wait("disconnect", |event| {
            matches!(event, ViewerEvent::Disconnected).then_some(())
        });
    }
}
