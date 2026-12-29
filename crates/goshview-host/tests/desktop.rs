//! The host against a real compositor: wlroots capture, the software encoder,
//! Wayland input and the clipboard, watched by the viewer's session.
//!
//! Only run it under `tools/headless.sh`; it changes what is on the screen.

#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::host::Host;
use common::{Viewer, WAIT, World};
use goshview_codec::decode::Decoder;
use goshview_host::linux::LinuxDesktop;
use goshview_proto::input::{ModifierBits, Position, ViewerMessage};
use goshview_rtc::session::ViewerEvent;
use serde_json::json;

fn swaymsg(args: &[&str]) {
    let status = Command::new("swaymsg")
        .args(args)
        .stdout(Stdio::null())
        .status()
        .expect("swaymsg runs");
    assert!(status.success(), "swaymsg {args:?}");
}

/// The picture's size and the colour in its middle, as blue, green, red.
fn show(viewer: &Viewer, decoder: &mut Decoder) -> (usize, usize, [u8; 3]) {
    let unit = viewer.wait("video", |event| match event {
        ViewerEvent::Video(unit) => Some(unit.clone()),
        _ => None,
    });
    // The stream is High profile, which the decoder delivers one behind.
    let Some(picture) = decoder.decode(&unit.data).expect("a sound stream") else {
        viewer.send(ViewerMessage::RequestKeyframe);
        return show(viewer, decoder);
    };
    let mut bgra = Vec::new();
    picture.to_bgra(&mut bgra);
    let (width, height) = (picture.width(), picture.height());
    let middle = (height / 2 * width + width / 2) * 4;
    (
        width,
        height,
        [bgra[middle], bgra[middle + 1], bgra[middle + 2]],
    )
}

/// Reads pictures until one satisfies `wanted`.
fn until(
    viewer: &Viewer,
    decoder: &mut Decoder,
    what: &str,
    mut wanted: impl FnMut((usize, usize, [u8; 3])) -> bool,
) {
    let end = Instant::now() + WAIT;
    loop {
        // A still screen sends nothing more, so ask.
        viewer.send(ViewerMessage::RequestKeyframe);
        let shown = show(viewer, decoder);
        if wanted(shown) {
            return;
        }
        assert!(Instant::now() < end, "no {what}; last was {shown:?}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 10)
}

struct Wev {
    child: Child,
    lines: Receiver<String>,
}

impl Wev {
    fn start() -> Self {
        let mut child = Command::new("stdbuf")
            .args(["-oL", "wev"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("wev runs");
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn wait_for(&self, what: &str) {
        let end = Instant::now() + WAIT;
        loop {
            let line = self
                .lines
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("wev never printed {what:?}"));
            if line.contains(what) {
                return;
            }
        }
    }
}

impl Drop for Wev {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "needs a compositor: run under tools/headless.sh"]
fn a_viewer_sees_and_controls_a_real_desktop() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
    const BACKGROUND: [u8; 3] = [0x28, 0x78, 0xc8];
    swaymsg(&["output", "HEADLESS-1", "bg", "#c87828", "solid_color"]);

    let host = Host::start("desktop", World::default(), LinuxDesktop::new());
    let (status, displays) = host.request("GET", "/api/displays", None);
    assert_eq!(status, 200, "{displays}");
    assert!(displays.to_string().contains("HEADLESS-1"), "{displays}");

    let (id, viewer) = host.view("first", "HEADLESS-1");
    viewer.wait("input channel", |event| {
        matches!(event, ViewerEvent::DataChannelOpen(label) if label == "input").then_some(())
    });
    let mut decoder = Decoder::new().unwrap();
    until(&viewer, &mut decoder, "background", |(w, h, colour)| {
        (w, h) == (1280, 720) && near(colour, BACKGROUND)
    });

    // A window covers the background, and the viewer's input reaches it.
    let wev = Wev::start();
    wev.wait_for("wl_keyboard] enter");
    until(&viewer, &mut decoder, "window", |(_, _, colour)| {
        !near(colour, BACKGROUND)
    });
    viewer.send(ViewerMessage::PointerMove {
        modifiers: ModifierBits::default(),
        position: Position::from_normalized(0.5, 0.5),
        seq: 1,
    });
    wev.wait_for("wl_pointer] motion");
    for down in [true, false] {
        viewer.send(ViewerMessage::Key {
            down,
            modifiers: ModifierBits::default(),
            repeat: false,
            code: "KeyA".into(),
        });
    }
    wev.wait_for("sym: a ");

    let copied = json!({"text": "copied by a viewer"});
    let (status, reply) = host.request("POST", "/api/clipboard", Some(copied.clone()));
    assert_eq!(status, 200, "{reply}");
    let (status, held) = host.request("GET", "/api/clipboard", None);
    assert_eq!((status, held), (200, copied));

    // Another display, made for the viewer, at its own size.
    let size = json!({"width": 800, "height": 600});
    let (status, made) = host.request("POST", "/api/displays", Some(size));
    assert_eq!(status, 200, "{made}");
    let virtual_id = made["id"].as_str().expect("a display").to_owned();
    let switch = json!({"displayId": virtual_id});
    let path = format!("/api/sessions/{id}/display");
    let (status, reply) = host.request("POST", &path, Some(switch));
    assert_eq!(status, 200, "{reply}");
    until(&viewer, &mut decoder, "virtual display", |(w, h, _)| {
        (w, h) == (800, 600)
    });

    let (status, stats) = host.request("GET", &format!("/api/sessions/{id}/stats"), None);
    assert_eq!(status, 200, "{stats}");
    // The GPU's encoder where it has room for one more, software otherwise.
    let encoder = stats["encoderImplementation"].as_str().unwrap_or_default();
    assert!(
        goshview_codec::Backend::ALL
            .iter()
            .any(|backend| backend.name() == encoder),
        "{stats}"
    );
    assert_eq!(stats["error"], "", "{stats}");

    let (status, reply) = host.request("DELETE", &format!("/api/sessions/{id}"), None);
    assert_eq!(status, 200, "{reply}");
    viewer.wait_for_disconnect();
    let path = format!("/api/displays/{virtual_id}");
    let (status, reply) = host.request("DELETE", &path, None);
    assert_eq!(status, 200, "{reply}");
}
