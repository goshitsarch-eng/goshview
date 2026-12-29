//! Capture and input against a fake portal, a PipeWire producer and an EIS
//! server of the test's own.
//!
//! This shows that the client speaks the portal, PipeWire and libei protocols
//! as written; it does not show how KWin or Mutter answer.
//!
//! ```sh
//! tools/headless.sh cargo test -p goshview-portal -- --include-ignored
//! ```
#![cfg(target_os = "linux")]

mod fake;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use goshview_capture::{CaptureOptions, Compositor};
use goshview_media::{Frame, GesturePhase, InputSink, Modifiers, Pixels, ScreenCapture};
use goshview_portal::{Error, Portal, PortalCapture, PortalConfig};

use fake::screen::{self, Screen};
use fake::{Behaviour, PrivateBus, require_headless, runtime};

const BLUE: [u8; 3] = [0x33, 0x66, 0x99];
const RED: [u8; 3] = [0xc0, 0x20, 0x10];
const WHITE: [u8; 3] = [255, 255, 255];
const WIDTH: u32 = screen::WIDTH;
const HEIGHT: u32 = screen::HEIGHT;

const NONE: Modifiers = Modifiers {
    shift: false,
    ctrl: false,
    alt: false,
    meta: false,
};

fn tokens(name: &str) -> PathBuf {
    let directory = runtime().join(format!("tokens-{name}"));
    let _ = std::fs::remove_dir_all(&directory);
    directory
}

/// The token kept in a file.
fn kept(token: &std::path::Path) -> String {
    std::fs::read_to_string(token)
        .unwrap()
        .trim_end()
        .to_owned()
}

/// What the EIS server saw, in order.
fn eis_events(log: &[String]) -> Vec<&str> {
    log.iter()
        .map(String::as_str)
        .filter(|line| line.starts_with("eis ") && *line != "eis emulating")
        .collect()
}

fn client(bus: &PrivateBus, directory: &std::path::Path) -> Portal {
    Portal::new(
        Compositor::from_env(),
        PortalConfig {
            session_bus: Some(bus.address.clone()),
            // No test may reach the computer's system bus.
            system_bus: Some(bus.address.clone()),
            token_dir: Some(directory.to_owned()),
            step_timeout: Duration::from_secs(3),
            dialog_timeout: Duration::from_secs(3),
        },
    )
}

/// One stream over the headless output, which is 1280x720 at the origin.
fn behaviour(node: u32) -> Behaviour {
    Behaviour {
        remote: Some(1),
        cursor_modes: 7,
        streams: vec![(node, String::new(), (0, 0), (WIDTH as i32, HEIGHT as i32))],
        ..Behaviour::default()
    }
}

fn options(show_cursor: bool) -> CaptureOptions {
    CaptureOptions {
        display_id: String::new(),
        max_fps: 30,
        show_cursor,
    }
}

fn pixel(frame: &Frame<'_>, x: u32, y: u32) -> [u8; 3] {
    let Pixels::Memory { data, stride, .. } = frame.pixels else {
        panic!("not a memory frame");
    };
    let at = (y * stride + x * 4) as usize;
    [data[at + 2], data[at + 1], data[at]]
}

/// How many pixels are not `colour`.
fn others(frame: &Frame<'_>, colour: [u8; 3]) -> usize {
    (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(frame, x, y) != colour)
        .count()
}

#[track_caller]
fn wait_for(capture: &mut PortalCapture, what: &str, wanted: impl Fn(&Frame<'_>) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while Instant::now() < end {
        if let Some(frame) = capture.next_frame(Duration::from_millis(100)).unwrap() {
            assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
            seen += 1;
            if wanted(&frame) {
                return;
            }
        }
    }
    panic!("no frame with {what} among {seen}");
}

#[track_caller]
fn failure(capture: &mut PortalCapture) -> String {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match capture.next_frame(Duration::from_millis(100)) {
            Err(error) => return error.to_string(),
            Ok(_) => assert!(Instant::now() < end, "capture did not fail"),
        }
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn captures_and_controls_through_the_notify_methods() {
    require_headless();
    let screen = Screen::start(BLUE);
    let bus = PrivateBus::start("notify");
    let portal = fake::Portal::serve(&bus, behaviour(screen.node), &[]);
    portal.behaviour.lock().unwrap().restore_token = Some("token-1".into());
    let directory = tokens("notify");
    let client = client(&bus, &directory);

    let mut capture = client.capture(&options(true)).unwrap();
    // Every pixel: the rows' padding is not part of the picture.
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    let asked = portal.log.take_until("OpenPipeWireRemote");
    assert_eq!(
        asked,
        [
            "RemoteDesktop.CreateSession",
            "SelectDevices types=3 persist=2 restore=",
            "SelectSources types=1 multiple=true cursor=4 persist=0 restore=",
            "Start",
            "OpenPipeWireRemote",
        ]
    );
    let token = directory.join("portal_restore_token");
    assert_eq!(kept(&token), "token-1");
    assert_eq!(capture.display_id(), "HEADLESS-1");

    // The pointer comes beside the picture and is drawn here: opaque above,
    // half transparent and premultiplied below.
    screen.point(Some((10, 20)));
    let mixed = BLUE.map(|c| 128 + ((u32::from(c) * 127 + 127) / 255) as u8);
    wait_for(&mut capture, "a pointer", |f| {
        pixel(f, 10, 20) == WHITE && pixel(f, 13, 23) == mixed && others(f, BLUE) == 16
    });
    screen.point(Some((100, 50)));
    wait_for(&mut capture, "a moved pointer", |f| {
        pixel(f, 100, 50) == WHITE && pixel(f, 10, 20) == BLUE && others(f, BLUE) == 16
    });
    screen.show(RED);
    wait_for(&mut capture, "red under the pointer", |f| {
        pixel(f, 100, 50) == WHITE && others(f, RED) == 16
    });
    screen.point(None);
    wait_for(&mut capture, "no pointer", |f| others(f, RED) == 0);
    screen.point(Some((0, 0)));
    wait_for(&mut capture, "the pointer back", |f| others(f, RED) == 16);
    capture.set_show_cursor(false);
    capture.request_settle();
    wait_for(&mut capture, "the pointer off", |f| others(f, RED) == 0);

    // A new rate is renegotiated with the compositor, and frames go on.
    assert_eq!(screen.agreed_fps(), 30);
    for fps in [10, 60] {
        capture.set_max_fps(fps);
        let end = Instant::now() + Duration::from_secs(5);
        while screen.agreed_fps() != fps {
            assert!(
                Instant::now() < end,
                "the rate stayed {}",
                screen.agreed_fps()
            );
            capture.next_frame(Duration::from_millis(20)).unwrap();
        }
        let colour = if fps == 10 { BLUE } else { RED };
        screen.show(colour);
        wait_for(&mut capture, "a picture at the new rate", |f| {
            others(f, colour) == 0
        });
    }

    // Input. Positions are in the output's logical space.
    let mut input = client.input("HEADLESS-1");
    let node = screen.node;
    input.pointer_move(0.5, 0.25);
    input.pointer_move(1.0, -3.0);
    input.pointer_button(0, true);
    input.pointer_button(0, true);
    input.pointer_button(0, false);
    input.pointer_button(2, true);
    input.scroll(10.0, -100.0);
    let ctrl = Modifiers { ctrl: true, ..NONE };
    input.key("KeyC", true, ctrl);
    input.key("KeyC", false, ctrl);
    input.key("NoSuchKey", true, NONE);
    input.key("ShiftLeft", true, NONE);
    input.text("a€\r\n\u{7}");
    input.key("ShiftLeft", false, NONE);
    input.magnify(GesturePhase::Change, Some((0.5, 0.5)), 0.5);
    input.magnify(GesturePhase::End, None, 0.0);
    input.release_all();
    let sent = portal.log.take_until("button 273 0");
    let expected = [
        format!("motion {node} 640 180"),
        format!("motion {node} 1279 0"),
        "button 272 1".into(),
        "button 272 0".into(),
        "button 273 1".into(),
        "axis 3 -30".into(),
        "keycode 29 1".into(),
        "keycode 46 1".into(),
        "keycode 46 0".into(),
        "keycode 29 0".into(),
        "keycode 42 1".into(),
        // Shift is lifted while the text is typed.
        "keycode 42 0".into(),
        "keysym 97 1".into(),
        "keysym 97 0".into(),
        "keysym 16785580 1".into(),
        "keysym 16785580 0".into(),
        "keysym 65293 1".into(),
        "keysym 65293 0".into(),
        "keycode 42 1".into(),
        "keycode 42 0".into(),
        format!("motion {node} 640 360"),
        "keycode 29 1".into(),
        "axis 0 -50".into(),
        "keycode 29 0".into(),
        "button 273 0".into(),
    ];
    assert_eq!(sent, expected);

    // What is held when the input goes is let go.
    input.key("KeyA", true, NONE);
    drop(input);
    portal.log.take_until("keycode 30 0");

    // The desktop ends the session, as with KDE's "stop sharing".
    portal.close_session();
    assert_eq!(
        failure(&mut capture),
        Error::Stopped.to_string(),
        "the capture should say sharing stopped"
    );
    let mut input = client.input("HEADLESS-1");
    input.pointer_move(0.5, 0.5);
    drop(capture);
    std::thread::sleep(Duration::from_millis(100));
    // Nothing is sent to a closed session, and it is not closed again.
    assert_eq!(portal.log.take(), Vec::<String>::new());

    // Sharing again presents the token, and keeps the new one.
    portal.behaviour.lock().unwrap().restore_token = Some("token-2".into());
    let mut capture = client.capture(&options(false)).unwrap();
    wait_for(&mut capture, "red again", |f| others(f, RED) == 0);
    let asked = portal.log.take_until("OpenPipeWireRemote");
    assert_eq!(asked[1], "SelectDevices types=3 persist=2 restore=token-1");
    assert_eq!(kept(&token), "token-2");
    drop(capture);
    portal.log.take_until("Session.Close");
}

/// A session over EIS, as on GNOME, and the capture that keeps it open.
fn eis_session(text: bool) -> (Screen, PrivateBus, fake::Portal, Portal, PortalCapture) {
    let screen = Screen::start(BLUE);
    let bus = PrivateBus::start(if text { "eis-text" } else { "eis-keys" });
    let mut behaviour = behaviour(screen.node);
    behaviour.remote = Some(2);
    behaviour.streams[0].1 = "screen".into();
    behaviour.devices = fake::eis::Devices {
        regions: vec![
            ("another".into(), 5000, 0, 100, 100),
            ("screen".into(), 1920, 100, 1280, 720),
        ],
        text,
    };
    let portal = fake::Portal::serve(&bus, behaviour, &["org.gnome.Mutter.RemoteDesktop"]);
    let client = client(&bus, &tokens(if text { "eis-text" } else { "eis-keys" }));
    let mut capture = client.capture(&options(false)).unwrap();
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    portal.log.take_until("ConnectToEIS");
    (screen, bus, portal, client, capture)
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn controls_through_eis() {
    require_headless();
    let (_screen, _bus, portal, client, capture) = eis_session(false);
    let mut input = client.input("");
    input.pointer_move(0.5, 0.5);
    input.pointer_button(1, true);
    input.pointer_button(1, false);
    input.scroll(0.0, 100.0);
    input.key("KeyA", true, NONE);
    input.key("KeyA", false, NONE);
    // Typed with the keymap's keys; the layout has no euro sign.
    input.text("aB€!\n");
    input.pointer_button(0, true);
    drop(input);
    let sent = portal.log.take_until("eis button 272 0");
    assert_eq!(
        eis_events(&sent),
        [
            // The region with the stream's mapping id, not the first.
            "eis motion 2560 460",
            "eis button 274 1",
            "eis button 274 0",
            "eis scroll 0 30",
            "eis key 30 1",
            "eis key 30 0",
            "eis key 30 1",
            "eis key 30 0",
            "eis key 42 1",
            "eis key 48 1",
            "eis key 48 0",
            "eis key 42 0",
            "eis key 42 1",
            "eis key 2 1",
            "eis key 2 0",
            "eis key 42 0",
            "eis key 28 1",
            "eis key 28 0",
            "eis button 272 1",
            "eis button 272 0",
        ]
    );
    // No Notify method was called: they stop working after ConnectToEIS.
    drop(capture);
    portal.log.take_until("eis closed");
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn types_any_character_where_eis_takes_text() {
    require_headless();
    let (_screen, _bus, portal, client, capture) = eis_session(true);
    let mut input = client.input("");
    input.text("héllo €\nx");
    let sent = portal.log.take_until("eis text \"x\"");
    assert_eq!(
        eis_events(&sent),
        [
            "eis text \"héllo €\"",
            "eis key 28 1",
            "eis key 28 0",
            "eis text \"x\"",
        ]
    );
    // A long paste goes in pieces the protocol allows.
    input.text(&"é".repeat(300));
    let sent = portal
        .log
        .take_until(&format!("eis text {:?}", "é".repeat(46)));
    let full = format!("eis text {:?}", "é".repeat(127));
    assert_eq!(eis_events(&sent)[..2], [full.as_str(), full.as_str()]);
    drop(input);
    drop(capture);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn takes_a_refusal_as_final_and_retries_a_failure_without_the_token() {
    require_headless();
    let screen = Screen::start(BLUE);
    let bus = PrivateBus::start("refusals");
    let portal = fake::Portal::serve(&bus, behaviour(screen.node), &[]);
    let directory = tokens("refusals");
    let client = client(&bus, &directory);
    let token = directory.join("portal_restore_token");
    let mut log = Vec::new();

    // The person says no: once, and the stored permission is left alone.
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(&token, "stored").unwrap();
    portal.behaviour.lock().unwrap().start_codes = VecDeque::from([1]);
    let mut capture = client.capture(&options(false)).unwrap();
    assert_eq!(failure(&mut capture), Error::Denied("Start").to_string());
    log.extend(portal.log.take_until("Session.Close"));
    assert_eq!(log.iter().filter(|line| *line == "Start").count(), 1);
    assert!(token.exists());
    drop(capture);

    // The portal fails: the token may be why, so once more without it.
    portal.behaviour.lock().unwrap().start_codes = VecDeque::from([2]);
    let mut capture = client.capture(&options(false)).unwrap();
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    let asked = portal.log.take_until("OpenPipeWireRemote");
    let devices: Vec<&String> = asked
        .iter()
        .filter(|line| line.starts_with("SelectDevices"))
        .collect();
    assert_eq!(
        devices,
        [
            "SelectDevices types=3 persist=2 restore=stored",
            "SelectDevices types=3 persist=2 restore=",
        ]
    );
    // None was given back, so there is none to keep.
    assert!(!token.exists());
    drop(capture);
    portal.log.take_until("Session.Close");

    // Nobody answers, and the viewer leaves: the dialog is taken down.
    portal.behaviour.lock().unwrap().hold_start = true;
    let mut capture = client.capture(&options(false)).unwrap();
    assert!(
        capture
            .next_frame(Duration::from_millis(300))
            .unwrap()
            .is_none()
    );
    drop(capture);
    portal.log.take_until("Request.Close");
    portal.log.take_until("Session.Close");

    // Nobody answers, and the viewer stays.
    let mut capture = client.capture(&options(false)).unwrap();
    assert_eq!(failure(&mut capture), Error::TimedOut("Start").to_string());
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn ends_gnomes_screen_blanking_only_while_unlocked() {
    require_headless();
    let screen = Screen::start(BLUE);
    let bus = PrivateBus::start("gnome");
    let system = PrivateBus::start("gnome-system");
    let mut behaviour = behaviour(screen.node);
    behaviour.restore_token = None;
    let portal = fake::Portal::serve(&bus, behaviour, &["org.gnome.Mutter.RemoteDesktop"]);
    let gnome = fake::Gnome::serve(&bus, &system, portal.log.clone());
    let directory = tokens("gnome");
    std::fs::create_dir_all(&directory).unwrap();
    let token = directory.join("portal_restore_token");
    let client = Portal::new(
        Compositor::from_env(),
        PortalConfig {
            session_bus: Some(bus.address.clone()),
            system_bus: Some(system.address.clone()),
            token_dir: Some(directory),
            ..PortalConfig::default()
        },
    );
    let selections = |log: &[String]| -> Vec<String> {
        log.iter()
            .filter(|line| line.starts_with("SelectDevices") || line.starts_with("SetActive"))
            .cloned()
            .collect()
    };

    // Unlocked and blanked: wake, and try again with the same permission.
    std::fs::write(&token, "stored").unwrap();
    portal.behaviour.lock().unwrap().start_codes = VecDeque::from([2]);
    let mut capture = client.capture(&options(false)).unwrap();
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    assert_eq!(
        selections(&portal.log.take_until("OpenPipeWireRemote")),
        [
            "SelectDevices types=3 persist=2 restore=stored",
            "SetActive false",
            "SelectDevices types=3 persist=2 restore=stored",
        ]
    );
    drop(capture);
    portal.log.take_until("Session.Close");

    // Locked: the screensaver is left alone, and only the token is dropped.
    gnome.set_locked(true);
    std::fs::write(&token, "stored").unwrap();
    portal.behaviour.lock().unwrap().start_codes = VecDeque::from([2]);
    let mut capture = client.capture(&options(false)).unwrap();
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    assert_eq!(
        selections(&portal.log.take_until("OpenPipeWireRemote")),
        [
            "SelectDevices types=3 persist=2 restore=stored",
            "SelectDevices types=3 persist=2 restore=",
        ]
    );
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn shares_the_screen_alone_where_there_is_no_remote_desktop() {
    require_headless();
    let screen = Screen::start(BLUE);
    let bus = PrivateBus::start("screencast");
    let mut behaviour = behaviour(screen.node);
    behaviour.remote = None;
    // And with no cursor beside the picture, the compositor draws it.
    behaviour.cursor_modes = 3;
    behaviour.restore_token = Some("cast".into());
    let portal = fake::Portal::serve(&bus, behaviour, &[]);
    let directory = tokens("screencast");
    let client = client(&bus, &directory);
    let mut capture = client.capture(&options(true)).unwrap();
    wait_for(&mut capture, "blue", |f| others(f, BLUE) == 0);
    assert_eq!(
        portal.log.take_until("OpenPipeWireRemote"),
        [
            "ScreenCast.CreateSession",
            "SelectSources types=1 multiple=true cursor=2 persist=2 restore=",
            "Start",
            "OpenPipeWireRemote",
        ]
    );
    assert_eq!(
        kept(&directory.join("portal_screencast_restore_token")),
        "cast"
    );
    let mut input = client.input("");
    input.pointer_move(0.5, 0.5);
    input.text("x");
    drop(input);
    drop(capture);
    assert_eq!(portal.log.take_until("Session.Close"), ["Session.Close"]);
}
