//! The media pipeline against the viewer's session over loopback, with
//! stand-ins for the screen, the encoder and the input devices.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use goshview_host::fit::h264_limits;
use goshview_host::pipeline::{
    CaptureRequest, Injector, Media, MediaSession, SessionNotice, StreamChange, StreamSettings,
};
use goshview_media::{
    BoxError, Codec, EncodedFrame, EncoderConfig, Frame, InputSink, Modifiers, PixelFormat, Pixels,
    ScreenCapture, VideoEncoder,
};
use goshview_proto::input::{HostMessage, ModifierBits, ViewerMessage};
use goshview_rtc::rtp::AccessUnit;
use goshview_rtc::session::driver::{Driver, Socket};
use goshview_rtc::session::{HostConfig, HostSession, ViewerConfig, ViewerEvent, ViewerSession};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    log: Vec<String>,
    /// The screen keeps changing.
    moving: bool,
    /// The display being captured has been unplugged.
    unplugged: bool,
}

/// What the stand-ins share with the test.
#[derive(Clone, Default)]
struct World(Arc<Mutex<State>>);

impl World {
    fn note(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().log.push(entry.into());
    }

    fn log(&self) -> Vec<String> {
        self.0.lock().unwrap().log.clone()
    }

    fn wait_for(&self, entry: &str) {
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

fn media(world: &World) -> Media {
    let (screens, encoders, inputs) = (world.clone(), world.clone(), world.clone());
    Media {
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

struct Call {
    world: World,
    host: MediaSession,
    notices: Receiver<SessionNotice>,
    viewer: Driver<ViewerSession>,
    events: Receiver<ViewerEvent>,
    /// Events received while waiting for something else.
    unmatched: RefCell<VecDeque<ViewerEvent>>,
}

fn call(display: &str) -> Call {
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let host_socket = Socket::bind().unwrap();
    let viewer_socket = Socket::bind().unwrap();
    let host_port = host_socket.port().unwrap();
    let (mut viewer, offer) = ViewerSession::new(
        &ViewerConfig::default(),
        &[loopback(viewer_socket.port().unwrap())],
    )
    .unwrap();
    let (session, answer) = HostSession::new(
        &HostConfig::default(),
        &offer,
        host_port,
        &[loopback(host_port).ip()],
        Instant::now(),
    )
    .unwrap();
    viewer.handle_answer(&answer).unwrap();

    let world = World::default();
    let settings = StreamSettings {
        display_id: display.into(),
        fps: 60,
        max_bitrate_bps: 10_000_000,
        initial_bitrate_bps: 5_000_000,
        limits: h264_limits("640034"),
        client_max: (0, 0),
        show_cursor: true,
        h264_profile: (0x64, 0),
    };
    let (notify, notices) = mpsc::channel();
    let host = MediaSession::start(
        session,
        host_socket,
        settings,
        media(&world),
        move |notice| {
            let _ = notify.send(notice);
        },
    )
    .unwrap();
    let (send_event, events) = mpsc::channel();
    let viewer = Driver::spawn(viewer, viewer_socket, move |event| {
        let _ = send_event.send(event);
    })
    .unwrap();
    Call {
        world,
        host,
        notices,
        viewer,
        events,
        unmatched: RefCell::default(),
    }
}

impl Call {
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(&ViewerEvent) -> Option<T>) -> T {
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

    fn video(&self, keyframe: bool) -> AccessUnit {
        self.wait("video", |event| match event {
            ViewerEvent::Video(unit) if unit.keyframe == keyframe => Some(unit.clone()),
            _ => None,
        })
    }

    fn message(&self, wanted: &HostMessage) {
        self.wait(&format!("{wanted:?}"), |event| match event {
            ViewerEvent::Message { data, .. } => {
                (HostMessage::decode(data).as_ref() == Some(wanted)).then_some(())
            }
            _ => None,
        });
    }

    fn send(&self, message: ViewerMessage) {
        let payload = message.encode().unwrap();
        self.viewer.send(move |viewer, _, _| {
            viewer.send_data(payload.binary, &payload.data).unwrap();
        });
    }

    fn drain(&self) {
        thread::sleep(Duration::from_millis(200));
        while self.events.try_recv().is_ok() {}
        self.unmatched.borrow_mut().clear();
    }

    fn key(&self, code: &str) {
        self.send(ViewerMessage::Key {
            down: true,
            modifiers: ModifierBits::default(),
            repeat: false,
            code: code.into(),
        });
        self.world.wait_for(&format!("key {code} true"));
    }
}

#[test]
fn a_viewer_sees_the_screen_and_types_on_it() {
    let call = call("FAKE-1");
    // The screen is still, so this first picture was asked for.
    call.video(true);
    call.message(&HostMessage::CursorEmbedded { embedded: true });
    assert_eq!(
        call.notices.recv_timeout(WAIT),
        Ok(SessionNotice::Connected)
    );
    call.world.wait_for("encoder 1920x1080");
    call.key("KeyA");

    call.drain();
    call.send(ViewerMessage::RequestKeyframe);
    call.video(true);

    call.world.0.lock().unwrap().moving = true;
    let first = call.video(false);
    let second = call.video(false);
    assert_ne!(first.rtp_timestamp, second.rtp_timestamp);
    let status = call.host.video_status();
    assert!(status.frames_encoded >= 3, "{status:?}");
    assert_eq!((status.width, status.height), (1920, 1080));
    assert_eq!(status.backend, "fake");

    call.host.change(StreamChange {
        fps: Some(30),
        show_cursor: Some(false),
        client_max: Some((640, 640)),
        ..StreamChange::default()
    });
    call.world.wait_for("max fps 30");
    call.world.wait_for("show cursor false");
    call.world.wait_for("encoder 640x360");
    call.message(&HostMessage::CursorEmbedded { embedded: false });

    call.host.switch_display("FAKE-2").unwrap();
    call.world.wait_for("capture FAKE-2");
    call.world.wait_for("input display FAKE-2");
    assert!(call.host.switch_display("MISSING").is_err());
    call.drain();
    call.video(false);

    let Call {
        world,
        host,
        viewer,
        events,
        ..
    } = call;
    drop(host);
    assert_eq!(world.log().last().map(String::as_str), Some("release all"));
    let end = Instant::now() + WAIT;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(ViewerEvent::Disconnected) => break,
            Ok(_) => {}
            Err(error) => panic!("the viewer was not told: {error}"),
        }
    }
    drop(viewer);
}

#[test]
fn a_replaced_screen_is_not_sent() {
    let call = call("VIRTUAL");
    call.video(true);
    assert_eq!(
        call.notices.recv_timeout(WAIT),
        Ok(SessionNotice::Connected)
    );
    call.drain();
    let sent = call.host.video_status().frames_encoded;
    call.world.0.lock().unwrap().unplugged = true;
    assert!(matches!(
        call.notices.recv_timeout(WAIT),
        Ok(SessionNotice::Failed(_))
    ));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(call.host.video_status().frames_encoded, sent);
}

#[test]
fn a_display_that_cannot_be_captured_fails_the_session() {
    let call = call("MISSING");
    let end = Instant::now() + WAIT;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match call.notices.recv_timeout(left).expect("no failure") {
            SessionNotice::Failed(reason) => {
                assert!(reason.contains("no such display"), "{reason}");
                break;
            }
            _ => continue,
        }
    }
}
