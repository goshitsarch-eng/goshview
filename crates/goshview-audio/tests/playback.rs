//! What is played comes out of the default output, checked by capturing it.
#![cfg(target_os = "linux")]

use std::f32::consts::TAU;
use std::process::Command;
use std::time::{Duration, Instant};

use goshview_audio::pipewire::{PipeWireCapture, PipeWirePlayback};
use goshview_audio::{AudioCapture, SAMPLE_RATE};

#[path = "support/measure.rs"]
mod support;
use support::measure;

fn require_headless() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
    // The private PipeWire must not have any of the machine's sound cards.
    let devices = Command::new("pw-cli")
        .args(["ls", "Device"])
        .output()
        .expect("pw-cli runs");
    assert_eq!(String::from_utf8_lossy(&devices.stdout).trim(), "");
}

/// Plays `play` of a 660 Hz tone, or nothing, while capturing for as long.
fn heard(capture: &mut PipeWireCapture, playback: Option<&PipeWirePlayback>) -> (f32, f32) {
    let start = Instant::now();
    let mut pushed = 0u32;
    let mut samples = Vec::new();
    while start.elapsed() < Duration::from_millis(1200) {
        // Keep a little ahead of real time, as packets from a network would.
        while u64::from(pushed) * 20 < start.elapsed().as_millis() as u64 + 60 {
            if let Some(playback) = playback {
                let block: Vec<f32> = (pushed * 960..(pushed + 1) * 960)
                    .flat_map(|n| [(TAU * 660.0 * n as f32 / SAMPLE_RATE as f32).sin() * 0.5; 2])
                    .collect();
                playback.play(&block);
            }
            pushed += 1;
        }
        if let Some(chunk) = capture.next_chunk(Duration::from_millis(5)).unwrap() {
            // The first moments are the streams finding each other.
            if start.elapsed() > Duration::from_millis(500) {
                samples.extend_from_slice(chunk.samples);
            }
        }
    }
    assert!(samples.len() > SAMPLE_RATE as usize / 2, "nothing captured");
    measure(&samples)
}

#[test]
#[ignore = "needs PipeWire: run under tools/headless.sh"]
fn what_is_played_comes_out_of_the_default_output() {
    require_headless();
    let mut capture = PipeWireCapture::start().unwrap();
    let playback = PipeWirePlayback::start().unwrap();
    let (peak, frequency) = heard(&mut capture, Some(&playback));
    assert_eq!(playback.failed(), None);
    assert!(peak > 0.3 && peak < 0.7, "peak {peak}");
    assert!((650.0..670.0).contains(&frequency), "{frequency} Hz");

    drop(playback);
    let (peak, _) = heard(&mut capture, None);
    assert!(peak < 0.01, "still heard at {peak} after stopping");
}
