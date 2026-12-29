//! Capture through the real xdg-desktop-portal and xdg-desktop-portal-wlr,
//! the headless sway and a private PipeWire.
//!
//! ```sh
//! tools/headless.sh cargo test -p goshview-portal -- --include-ignored
//! ```
#![cfg(target_os = "linux")]

mod portals;

use std::time::{Duration, Instant};

use goshview_capture::{CaptureOptions, Compositor};
use goshview_media::{Frame, InputSink, PixelFormat, Pixels, ScreenCapture};
use goshview_portal::{Error, Portal, PortalCapture, PortalConfig};

use portals::{Portals, Wallpaper, require_headless, runtime};

const OUTPUT: &str = "HEADLESS-1";
/// Red, green, blue.
const BLUE: [u8; 3] = [0x33, 0x66, 0x99];
const RED: [u8; 3] = [0xc0, 0x20, 0x10];
const GREEN: [u8; 3] = [0x10, 0xa0, 0x40];

fn middle(frame: &Frame<'_>) -> [u8; 3] {
    let Pixels::Memory {
        data,
        stride,
        format,
    } = frame.pixels
    else {
        panic!("not a memory frame");
    };
    assert_eq!(data.len(), (stride * frame.height) as usize);
    let at = (frame.height / 2 * stride + frame.width / 2 * 4) as usize;
    let p = &data[at..at + 4];
    match format {
        PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => [p[2], p[1], p[0]],
        PixelFormat::Xbgr8888 | PixelFormat::Abgr8888 => [p[0], p[1], p[2]],
        other => panic!("unexpected format {other:?}"),
    }
}

/// Takes frames until one is this colour, and says how long that took.
#[track_caller]
fn wait_for(capture: &mut PortalCapture, colour: [u8; 3]) -> Duration {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < Duration::from_secs(10) {
        if let Some(frame) = capture.next_frame(Duration::from_millis(100)).unwrap() {
            assert_eq!((frame.width, frame.height), (1280, 720));
            if middle(&frame) == colour {
                return start.elapsed();
            }
            seen.push(middle(&frame));
        }
    }
    panic!("no frame of {colour:?}; saw {seen:?}");
}

/// Takes frames until none comes for a second; says how many were new and how
/// many were repeats.
fn drain(capture: &mut PortalCapture) -> (u32, u32) {
    let (mut new, mut repeats) = (0, 0);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match capture.next_frame(Duration::from_secs(1)).unwrap() {
            Some(frame) if frame.settle => repeats += 1,
            Some(_) => new += 1,
            None => return (new, repeats),
        }
        assert!(Instant::now() < end, "the screen never settled");
    }
}

fn options(display_id: &str, max_fps: u32) -> CaptureOptions {
    CaptureOptions {
        display_id: display_id.into(),
        max_fps,
        show_cursor: false,
    }
}

#[test]
#[ignore = "needs tools/headless.sh and xdg-desktop-portal-wlr"]
fn shares_the_screen_through_the_real_portal() {
    require_headless();
    let mut wallpaper = Wallpaper::default();
    wallpaper.show(OUTPUT, BLUE);
    let mut portals = Portals::start(OUTPUT);
    let tokens = runtime().join("goshview-tokens");
    let config = PortalConfig {
        token_dir: Some(tokens.clone()),
        ..PortalConfig::default()
    };
    let portal = Portal::new(Compositor::from_env(), config.clone());

    let ids = |portal: &Portal| -> Vec<String> {
        portal
            .displays()
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect()
    };
    assert_eq!(ids(&portal), [OUTPUT]);

    // Starting does not wait for the portal.
    let started = Instant::now();
    let mut capture = portal.capture(&options(OUTPUT, 30)).unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    wait_for(&mut capture, BLUE);
    assert_eq!(capture.display_id(), OUTPUT);
    assert_eq!(ids(&portal), [OUTPUT]);

    // A still screen is repeated a few times, then nothing comes.
    let (new, repeats) = drain(&mut capture);
    eprintln!("still screen: {new} more new frames, {repeats} repeats");
    assert!((1..=12).contains(&repeats), "{repeats}");
    assert!(
        capture
            .next_frame(Duration::from_millis(500))
            .unwrap()
            .is_none()
    );
    capture.request_settle();
    let repeat = capture.next_frame(Duration::from_secs(1)).unwrap();
    assert!(repeat.is_some_and(|f| f.settle && middle(&f) == BLUE));

    // What changes on screen arrives.
    wallpaper.show(OUTPUT, RED);
    let took = wait_for(&mut capture, RED);
    eprintln!("a change arrived after {took:?}");

    wallpaper.show(OUTPUT, GREEN);
    wait_for(&mut capture, GREEN);
    wallpaper.show(OUTPUT, BLUE);
    wait_for(&mut capture, BLUE);
    // The frame rate is left alone: xdg-desktop-portal-wlr 0.9.0 dies with a
    // protocol error when a stream is renegotiated while a frame is pending.
    // tests/fake_portal.rs renegotiates with a producer of its own.

    // Another capture of the same session, as when a viewer switches display.
    let mut second = portal.capture(&options("", 30)).unwrap();
    wait_for(&mut second, BLUE);
    assert_eq!(second.display_id(), OUTPUT);
    assert!(matches!(
        portal.capture(&options("NOPE", 30)),
        Err(Error::NotShared(id)) if id == "NOPE"
    ));
    drop(second);
    wallpaper.show(OUTPUT, RED);
    wait_for(&mut capture, RED);

    // This portal has no RemoteDesktop: input goes nowhere, and says nothing.
    let mut input = portal.input(OUTPUT);
    input.pointer_move(0.5, 0.5);
    input.text("x");
    input.release_all();
    drop(input);

    let token = tokens.join("portal_screencast_restore_token");
    eprintln!("restore token kept: {}", token.exists());

    // Closed, then opened again.
    drop(capture);
    let mut again = portal.capture(&options(OUTPUT, 30)).unwrap();
    wait_for(&mut again, RED);
    drop(again);
    let mut fresh = Portal::new(Compositor::from_env(), config)
        .capture(&options(OUTPUT, 30))
        .unwrap();
    wait_for(&mut fresh, RED);

    // The producer goes away: capture fails instead of standing still.
    portals.stop_backend();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match fresh.next_frame(Duration::from_millis(100)) {
            Err(error) => break eprintln!("after the backend went: {error}"),
            Ok(_) => assert!(Instant::now() < end, "the loss went unnoticed"),
        }
    }
}
