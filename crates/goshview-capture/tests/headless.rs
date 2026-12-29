//! Capture and display handling against a real compositor: the private
//! headless sway of `tools/headless.sh`.
//!
//! ```sh
//! tools/headless.sh cargo test -p goshview-capture -- --include-ignored
//! ```
#![cfg(target_os = "linux")]

mod support;

use std::time::{Duration, Instant};

use goshview_capture::wlr::WlrCapture;
use goshview_capture::{CaptureOptions, Compositor, CompositorKind, Error};
use goshview_media::{Pixels, ScreenCapture};

use support::*;

const BLUE: Rgb = [0x33, 0x66, 0x99];
const RED: Rgb = [0xc0, 0x20, 0x10];
const GREEN: Rgb = [0x10, 0xa0, 0x40];

fn capture(compositor: &Compositor, display_id: &str) -> WlrCapture {
    let options = CaptureOptions {
        display_id: display_id.into(),
        ..CaptureOptions::default()
    };
    WlrCapture::start(compositor, &options).unwrap()
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn lists_the_outputs() {
    let _session = session();
    let compositor = Compositor::from_env();
    assert_eq!(compositor.kind(), CompositorKind::Sway);
    assert!(compositor.supports_virtual_display());

    let displays = compositor.list_displays().unwrap();
    assert_eq!(displays.len(), 1, "{displays:?}");
    let only = &displays[0];
    assert_eq!(only.id, FIRST);
    assert_eq!((only.x, only.y), (0, 0));
    assert_eq!((only.width, only.height), (1280, 720));
    assert_eq!(only.scale, 1.0);
    assert!(only.primary && !only.headless);
    assert_eq!(compositor.list_displays_cached().unwrap(), displays);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn captures_what_is_on_screen_and_follows_changes() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), "");
    assert_eq!(capture.display_id(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);

    background(FIRST, RED);
    wait_for_fill(&mut capture, 1280, 720, RED);
    background(FIRST, GREEN);
    wait_for_fill(&mut capture, 1280, 720, GREEN);
    assert!(capture.is_active());
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn rows_and_columns_are_where_they_belong() {
    let _session = session();
    background(FIRST, BLUE);
    let mut client = Client::new();
    client.rectangle(101, 53, RED);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for(&mut capture, "a rectangle in the top left corner", |f| {
        pixel(f, 0, 0) == RED
            && pixel(f, 100, 52) == RED
            && pixel(f, 101, 0) == BLUE
            && pixel(f, 0, 53) == BLUE
            && pixel(f, 0, f.height - 1) == BLUE
            && other_than(f, BLUE) == Some((0, 0, 100, 52))
    });
    let frame_stride = capture
        .next_frame(Duration::from_secs(1))
        .unwrap()
        .map(|f| match f.pixels {
            Pixels::Memory { data, stride, .. } => (data.len(), stride),
            Pixels::DmaBuf { .. } => unreachable!(),
        });
    assert_eq!(frame_stride, Some((1280 * 4 * 720, 1280 * 4)));
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_still_screen_is_repeated_six_times_and_then_left_alone() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
    drain(&mut capture, Duration::from_millis(600));

    let asked = Instant::now();
    capture.request_settle();
    let mut times = Vec::new();
    while let Some(frame) = capture.next_frame(Duration::from_millis(600)).unwrap() {
        times.push(asked.elapsed());
        assert!(frame.settle);
        assert!(frame.captured >= asked);
        assert_eq!(other_than(&frame, BLUE), None);
    }
    assert_eq!(times.len(), 6, "{times:?}");
    assert!(times[0] < Duration::from_millis(100), "{times:?}");
    assert!(times[5] >= Duration::from_millis(450), "{times:?}");

    // A change is a new frame, not a repeat, and settles in turn.
    background(FIRST, RED);
    let mut real = 0;
    let mut repeats_of_red = 0;
    while let Some(frame) = capture.next_frame(Duration::from_millis(800)).unwrap() {
        if !frame.settle {
            real += 1;
            repeats_of_red = 0;
        } else if pixel(&frame, 640, 360) == RED {
            repeats_of_red += 1;
        }
    }
    assert!(real >= 1);
    assert_eq!(repeats_of_red, 6);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn headless_outputs_are_created_resized_captured_and_removed() {
    let _session = session();
    let compositor = Compositor::from_env();
    background(FIRST, RED);

    let output = compositor.ensure_headless(800, 600, 60, 1.0).unwrap();
    assert!(output.created);
    assert_ne!(output.name, FIRST);
    background(&output.name, GREEN);
    let find = |name: &str| {
        compositor
            .list_displays()
            .unwrap()
            .into_iter()
            .find(|d| d.id == name)
    };
    let listed = find(&output.name).unwrap();
    assert_eq!((listed.width, listed.height), (800, 600));
    assert_eq!((listed.x, listed.y), (1280, 0));
    assert_eq!(listed.refresh_hz, 60);
    assert!(listed.headless && !listed.primary);
    assert!(!find(FIRST).unwrap().headless);

    // Two outputs at once, each with its own picture.
    let mut first = capture(&compositor, FIRST);
    let mut second = capture(&compositor, &output.name);
    wait_for_fill(&mut first, 1280, 720, RED);
    wait_for_fill(&mut second, 800, 600, GREEN);
    assert_eq!(second.display_id(), output.name);

    let resized = compositor.ensure_headless(1024, 768, 30, 1.0).unwrap();
    assert_eq!(resized.name, output.name);
    assert!(!resized.created);
    wait_for_fill(&mut second, 1024, 768, GREEN);
    wait_for_fill(&mut first, 1280, 720, RED);

    // Frames are in pixels, whatever the scale.
    compositor.ensure_headless(800, 600, 60, 2.0).unwrap();
    assert_eq!(find(&output.name).unwrap().scale, 2.0);
    wait_for_fill(&mut second, 800, 600, GREEN);

    // As in the C host, a capture whose output goes away moves to another.
    compositor.remove_headless(&output.name).unwrap();
    assert!(find(&output.name).is_none());
    wait_for_fill(&mut second, 1280, 720, RED);
    assert_eq!(second.display_id(), FIRST);

    for name in [&output.name, FIRST, ""] {
        assert!(matches!(
            compositor.remove_headless(name),
            Err(Error::NotRemovable(_))
        ));
    }
    assert_eq!(compositor.list_displays().unwrap().len(), 1);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_display_that_does_not_exist_means_the_primary_one() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), "DP-9");
    assert_eq!(capture.display_id(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn the_pointer_is_drawn_only_when_asked_for() {
    let _session = session();
    background(FIRST, BLUE);
    let mut client = Client::new();
    client.move_pointer(300, 200, 1280, 720);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
    drain(&mut capture, Duration::from_millis(600));

    // The change alone brings a new frame, though nothing on screen moved.
    capture.set_show_cursor(true);
    wait_for(&mut capture, "a pointer at 300,200", |f| {
        !f.settle
            && other_than(f, BLUE)
                .is_some_and(|(x0, y0, x1, y1)| x0 >= 270 && y0 >= 170 && x1 < 340 && y1 < 240)
    });

    // It moves with the pointer.
    client.move_pointer(900, 500, 1280, 720);
    wait_for(&mut capture, "a pointer at 900,500", |f| {
        other_than(f, BLUE).is_some_and(|(x0, y0, _, _)| x0 >= 870 && y0 >= 470)
    });

    let asked = Instant::now();
    capture.set_show_cursor(false);
    // A frame asked for without the pointer shows that the compositor is done
    // with the requests that had it.
    wait_for(&mut capture, "a new frame", |f| {
        !f.settle && f.captured > asked
    });
    // wlroots takes a pointer it drew for a capture out of the picture only
    // when the pointer's image next changes.
    swaymsg(&["seat", "seat0", "xcursor_theme", "default", "48"]);
    wait_for(&mut capture, "no pointer", |f| {
        other_than(f, BLUE).is_none()
    });
    swaymsg(&["seat", "seat0", "xcursor_theme", "default", "24"]);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_new_mode_on_a_still_screen_brings_a_frame() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
    for (width, height) in [(800, 600), (1920, 1080), (640, 480), (1280, 720)] {
        drain(&mut capture, Duration::from_millis(600));
        swaymsg(&["output", FIRST, "mode", &format!("{width}x{height}")]);
        wait_for_fill(&mut capture, width, height, BLUE);
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_moving_screen_is_held_to_the_requested_rate() {
    let _session = session();
    background(FIRST, BLUE);
    let _animation = Animation::start();
    // HEADLESS-1 reports no refresh rate; the second output reports 60 Hz.
    let compositor = Compositor::from_env();
    let mut capture = capture(&compositor, FIRST);
    let control = capture.control();

    let mut measure = |fps: u32| {
        control.set_max_fps(fps);
        let settle_in = Instant::now() + Duration::from_millis(500);
        while Instant::now() < settle_in {
            capture.next_frame(Duration::from_millis(100)).unwrap();
        }
        let started = Instant::now();
        let (mut frames, mut repeats) = (0u32, 0u32);
        while started.elapsed() < Duration::from_secs(2) {
            if let Some(frame) = capture.next_frame(Duration::from_millis(100)).unwrap() {
                if frame.settle {
                    repeats += 1;
                } else {
                    frames += 1;
                }
            }
        }
        let rate = f64::from(frames) / started.elapsed().as_secs_f64();
        println!("asked for {fps} fps: {rate:.1}, and {repeats} repeats");
        // A busy machine can stall the compositor long enough for a repeat or
        // two. The C host repeats after nearly every frame at low rates.
        assert!(repeats <= 2, "a moving screen was taken for a still one");
        // One frame more than the rate fits in the window at its edges.
        let most = f64::from(fps) + 1.5;
        assert!(rate <= most, "asked for {fps} fps, got {rate}");
        assert!(
            rate >= f64::from(fps) * 0.7,
            "asked for {fps} fps, got {rate}"
        );
    };

    for fps in [5, 10, 30, 60] {
        measure(fps);
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_frame_in_hand_is_not_written_over() {
    let _session = session();
    background(FIRST, BLUE);
    let _animation = Animation::start();
    let mut capture = capture(&Compositor::from_env(), FIRST);
    for _ in 0..20 {
        let frame = capture.next_frame(Duration::from_secs(1)).unwrap().unwrap();
        let Pixels::Memory { data, .. } = frame.pixels else {
            unreachable!();
        };
        let before = data.to_vec();
        // Several frames are drawn and captured meanwhile.
        std::thread::sleep(Duration::from_millis(60));
        assert!(before == data, "the buffer changed while it was lent out");
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_waiting_capture_gets_the_newest_frame_not_a_queue() {
    let _session = session();
    background(FIRST, BLUE);
    let _animation = Animation::start();
    let mut capture = capture(&Compositor::from_env(), FIRST);
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(200));
        let asked = Instant::now();
        let frame = capture.next_frame(Duration::from_secs(1)).unwrap().unwrap();
        let age = asked.saturating_duration_since(frame.captured);
        assert!(age < Duration::from_millis(100), "{age:?} old");
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn waits_no_longer_than_asked_and_stops_when_dropped() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
    drain(&mut capture, Duration::from_millis(600));
    for wait in [Duration::ZERO, Duration::from_millis(50)] {
        let started = Instant::now();
        assert!(capture.next_frame(wait).unwrap().is_none());
        assert!(started.elapsed() >= wait);
        assert!(started.elapsed() < wait + Duration::from_millis(100));
    }
    let control = capture.control();
    assert!(control.is_active());
    let started = Instant::now();
    drop(capture);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(!control.is_active());
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_change_made_between_paced_requests_is_not_lost() {
    let _session = session();
    background(FIRST, BLUE);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    capture.set_max_fps(1);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
    drain(&mut capture, Duration::from_millis(2500));
    // A new frame, after which nothing is asked for during about a second.
    let mut client = Client::new();
    client.rectangle(64, 64, RED);
    wait_for(&mut capture, "the first rectangle", |f| {
        !f.settle && pixel(f, 63, 63) == RED
    });
    // Drawn once, while no request is waiting for it.
    client.rectangle(100, 100, GREEN);
    wait_for(&mut capture, "the second rectangle", |f| {
        pixel(f, 99, 99) == GREEN
    });
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn starting_a_capture_wakes_a_powered_off_output() {
    let _session = session();
    background(FIRST, BLUE);
    swaymsg(&["output", FIRST, "power", "off"]);
    let mut capture = capture(&Compositor::from_env(), FIRST);
    wait_for_fill(&mut capture, 1280, 720, BLUE);
}
