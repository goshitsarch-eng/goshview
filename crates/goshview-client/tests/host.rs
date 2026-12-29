//! The client against the real server and host backend, over loopback, with a
//! stand-in screen.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use goshview_client::{Address, Call, CallOptions, Error, Host};
use goshview_host::backend::{Desktop, HostBackend};
use goshview_host::pipeline::Media;
use goshview_media::{
    BoxError, Codec, EncodedFrame, EncoderConfig, Frame, PixelFormat, Pixels, ScreenCapture,
    VideoEncoder,
};
use goshview_proto::api;
use goshview_proto::input::HostMessage;
use goshview_rtc::session::ViewerEvent;
use goshview_server::{Server, ServerConfig, Settings};

const WAIT: Duration = Duration::from_secs(10);

struct Screen {
    display: String,
}

impl ScreenCapture for Screen {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        thread::sleep(timeout.min(Duration::from_millis(10)));
        Ok(Some(Frame {
            width: 640,
            height: 480,
            pixels: Pixels::Memory {
                data: &[0; 4],
                stride: 2560,
                format: PixelFormat::Xrgb8888,
            },
            captured: Instant::now(),
            y_invert: false,
            settle: false,
            cursor_shape: None,
        }))
    }
    fn set_max_fps(&mut self, _fps: u32) {}
    fn set_show_cursor(&mut self, _show: bool) {}
    fn request_settle(&mut self) {}
    fn display_id(&self) -> String {
        self.display.clone()
    }
}

struct Encoder;

impl VideoEncoder for Encoder {
    fn encode(
        &mut self,
        _frame: &Frame<'_>,
        _force_keyframe: bool,
    ) -> Result<Option<EncodedFrame<'_>>, BoxError> {
        Ok(Some(EncodedFrame {
            // Parameter sets and a slice: enough for the receiver, though not
            // for a decoder.
            data: &[
                0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1,
                0x65, 0x88, 0x84, 0x21,
            ],
            keyframe: true,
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

struct FakeDesktop;

impl Desktop for FakeDesktop {
    fn status(&self) -> api::DesktopStatus {
        api::DesktopStatus {
            codecs: vec!["H264".into()],
            ..Default::default()
        }
    }
    fn displays(&self) -> Vec<api::Display> {
        vec![api::Display::from_pixels(
            "FAKE-1", "Fake", 640, 480, 1.0, 60, true, false, false,
        )]
    }
    fn media(&self, _display_id: &str) -> Media {
        Media {
            capture: Box::new(|request| {
                Ok(Box::new(Screen {
                    display: request.display_id.clone(),
                }) as Box<dyn ScreenCapture>)
            }),
            encoder: Box::new(|_: &EncoderConfig| Ok(Box::new(Encoder) as Box<dyn VideoEncoder>)),
            input: None,
            audio: None,
        }
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Running {
    server: Server,
    settings: Scratch,
}

/// A host in direct network mode, listening only on loopback.
fn serve(name: &str) -> Running {
    let settings = Scratch(std::env::temp_dir().join(format!(
        "goshview-client-test-{}-{name}",
        std::process::id()
    )));
    std::fs::create_dir(&settings.0).unwrap();
    let backend = Arc::new(HostBackend::new(FakeDesktop, true));
    let config = ServerConfig {
        port: 0,
        direct_mode: true,
        direct_bind: Ipv4Addr::LOCALHOST,
        direct_token: Some("AB12CD".into()),
        settings_dir: settings.0.clone(),
        hostname: Some("desk".into()),
        ..ServerConfig::default()
    };
    let server = Server::start(config, backend).unwrap();
    Running { server, settings }
}

fn video(events: &Receiver<ViewerEvent>) {
    let end = Instant::now() + WAIT;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match events.recv_timeout(left).expect("no video") {
            ViewerEvent::Video(_) => return,
            _ => continue,
        }
    }
}

#[test]
fn gives_the_password_when_asked() {
    let running = serve("password");
    let port = running.server.port();
    let address = Address::parse(&format!("127.0.0.1:{port}/t/AB12CD")).unwrap();

    // Nothing to give where nothing is asked.
    let host = Host::new(address.clone());
    host.connect_with(Some("unused")).unwrap();
    assert!(!host.used_password());

    Settings::new(&running.settings.0)
        .set_password("correct horse")
        .unwrap();
    let end = Instant::now() + WAIT;
    while !running.server.has_password() {
        assert!(Instant::now() < end, "the password was not taken up");
        thread::sleep(Duration::from_millis(50));
    }

    let without = Host::new(address.clone()).connect();
    assert!(matches!(&without, Err(error) if error.needs_password() && !error.wrong_password()));
    let wrong = Host::new(address.clone()).connect_with(Some("battery staple"));
    assert!(matches!(&wrong, Err(error) if error.wrong_password()));

    let host = Arc::new(Host::new(address));
    assert_eq!(
        host.connect_with(Some("correct horse")).unwrap().name,
        "desk"
    );
    assert!(host.used_password());
    // Both cookies go with what follows.
    let options = CallOptions {
        display_id: "FAKE-1".into(),
        client_id: "test".into(),
        ..CallOptions::default()
    };
    let (send, events) = mpsc::channel();
    let call = Call::start(Arc::clone(&host), &options, move |event| {
        let _ = send.send(event);
    })
    .unwrap();
    video(&events);
    call.end().unwrap();
}

#[test]
fn signs_in_with_the_token_and_watches() {
    let running = serve("watch");
    let port = running.server.port();

    let wrong = Host::new(Address::parse(&format!("127.0.0.1:{port}/t/ZZZZZZ")).unwrap());
    assert!(matches!(wrong.connect(), Err(error) if error.needs_token()));

    // However it is typed.
    let mut address = Address::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let host = Host::new(address.clone());
    assert!(matches!(host.connect(), Err(error) if error.needs_token()));
    address.token = Some("ab-12 cd".into());
    let host = Arc::new(Host::new(address));
    let status = host.connect().unwrap();
    assert_eq!(status.name, "desk");
    // What tells a viewer not to view its own screen.
    if let Some(ours) = goshview_proto::desktop::session() {
        assert_eq!(status.desktop_session, ours);
    }
    assert_eq!(host.displays().unwrap()[0].id, "FAKE-1");

    let options = CallOptions {
        display_id: "FAKE-1".into(),
        client_id: "test".into(),
        ..CallOptions::default()
    };
    let (send, events) = mpsc::channel();
    let call = Call::start(Arc::clone(&host), &options, move |event| {
        let _ = send.send(event);
    })
    .unwrap();
    video(&events);
    assert!(call.stats().unwrap().connected);
    assert_eq!(
        host.session_stats(call.session_id()).unwrap().frame_width,
        640
    );
    let session = call.session_id().to_owned();
    call.end().unwrap();
    assert!(matches!(
        host.session_stats(&session),
        Err(Error::Refused { status: 404, .. })
    ));
}

#[test]
fn messages_from_the_host_arrive() {
    let running = serve("messages");
    let port = running.server.port();
    let host = Arc::new(Host::new(
        Address::parse(&format!("127.0.0.1:{port}/t/AB12CD")).unwrap(),
    ));
    host.connect().unwrap();
    let options = CallOptions {
        display_id: "FAKE-1".into(),
        client_id: "one".into(),
        ..CallOptions::default()
    };
    let (send, events) = mpsc::channel();
    let _first = Call::start(Arc::clone(&host), &options, move |event| {
        let _ = send.send(event);
    })
    .unwrap();
    video(&events);
    let second = CallOptions {
        client_id: "two".into(),
        ..options
    };
    let _second = Call::start(Arc::clone(&host), &second, |_| {}).unwrap();
    let end = Instant::now() + WAIT;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match events.recv_timeout(left).expect("not told") {
            ViewerEvent::Message { data, .. }
                if HostMessage::decode(&data) == Some(HostMessage::SessionReplaced) =>
            {
                break;
            }
            _ => continue,
        }
    }
}
