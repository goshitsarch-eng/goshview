//! The capture against a real PipeWire.
//!
//! Only run it under `tools/headless.sh`; it plays sound.

#![cfg(target_os = "linux")]

use std::f64::consts::PI;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use goshview_audio::pipewire::PipeWireCapture;
use goshview_audio::{AudioCapture, CHANNELS, SAMPLE_RATE};

fn require_headless() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
}

/// A child process that does not outlive the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A WAV file of a tone for each channel.
fn tone(seconds: u32, left: f64, right: f64) -> Vec<u8> {
    let samples: Vec<u8> = (0..seconds * SAMPLE_RATE)
        .flat_map(|n| {
            let at = |hz: f64| {
                let phase = 2.0 * PI * hz * f64::from(n) / f64::from(SAMPLE_RATE);
                (12_000.0 * phase.sin()) as i16
            };
            [at(left), at(right)]
        })
        .flat_map(i16::to_le_bytes)
        .collect();
    let mut wav = Vec::new();
    let data = samples.len() as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    for field in [1u16, 2] {
        wav.extend_from_slice(&field.to_le_bytes());
    }
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
    for field in [4u16, 16] {
        wav.extend_from_slice(&field.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data.to_le_bytes());
    wav.extend_from_slice(&samples);
    wav
}

/// The share of one channel's energy that is at `hz`: 1 for that tone alone.
fn share(samples: &[f32], channel: usize, hz: f64) -> f64 {
    let coefficient = 2.0 * (2.0 * PI * hz / f64::from(SAMPLE_RATE)).cos();
    let (mut previous, mut before, mut energy, mut count) = (0.0, 0.0, 0.0, 0.0);
    for pair in samples.as_chunks::<CHANNELS>().0 {
        let x = f64::from(pair[channel]);
        (previous, before) = (x + coefficient * previous - before, previous);
        energy += x * x;
        count += 1.0;
    }
    let power = previous * previous + before * before - coefficient * previous * before;
    2.0 * power / (count * energy)
}

#[test]
#[ignore = "needs PipeWire: run under tools/headless.sh"]
fn what_is_played_is_captured() {
    require_headless();
    let path = std::env::temp_dir().join(format!("goshview-tone-{}.wav", std::process::id()));
    std::fs::write(&path, tone(2, 440.0, 880.0)).unwrap();
    let mut capture = PipeWireCapture::start().unwrap();

    // Silence flows before anything plays. A session that has only just started
    // may take a while to link the stream.
    let chunk = capture.next_chunk(Duration::from_secs(10)).unwrap();
    let chunk = chunk.expect("nothing captured");
    let first = chunk.captured;
    let mut heard = chunk.samples.to_vec();
    let mut times = vec![first];
    let started = Instant::now();
    let mut player = None;
    while started.elapsed() < Duration::from_secs(4) {
        if player.is_none() && started.elapsed() > Duration::from_millis(500) {
            assert!(heard.iter().all(|&s: &f32| s == 0.0), "not silent");
            let child = Command::new("pw-play")
                .arg(&path)
                .stdout(Stdio::null())
                .spawn()
                .expect("pw-play runs");
            player = Some(Running(child));
        }
        let Some(chunk) = capture.next_chunk(Duration::from_millis(100)).unwrap() else {
            continue;
        };
        assert!(!chunk.discontinuity);
        assert_eq!(chunk.samples.len() % CHANNELS, 0);
        times.push(chunk.captured);
        heard.extend_from_slice(chunk.samples);
    }
    std::fs::remove_file(&path).ok();

    assert!(times.windows(2).all(|w| w[0] < w[1]), "times went back");
    // As many samples as time passed.
    let spanned = (*times.last().unwrap() - first).as_secs_f64();
    let samples = (heard.len() / CHANNELS) as f64 / f64::from(SAMPLE_RATE);
    assert!(
        (samples - spanned).abs() < 0.05,
        "{samples} s in {spanned} s"
    );

    // A second from the middle of the tone.
    let start = heard.iter().position(|s| s.abs() > 0.1).expect("no tone") / CHANNELS;
    let middle = &heard[(start + 24_000) * CHANNELS..(start + 72_000) * CHANNELS];
    // A tenth at a time, and not all of them: a player that underruns leaves a
    // moment of silence.
    for (channel, hz) in [(0, 440.0), (1, 880.0)] {
        let shares: Vec<f64> = middle
            .chunks(4800 * CHANNELS)
            .map(|window| share(window, channel, hz))
            .collect();
        let pure = shares.iter().filter(|&&share| share > 0.99).count();
        assert!(pure >= 8, "channel {channel} at {hz} Hz: {shares:.3?}");
    }
    let peak = middle.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
    assert!((peak - 12_000.0 / 32_768.0).abs() < 0.01, "peak {peak}");
}

#[test]
#[ignore = "needs PipeWire: run under tools/headless.sh"]
fn a_server_that_goes_away_is_reported() {
    require_headless();
    // A second server of this test's own, to stop without harming the others.
    let remote = format!("goshview-lost-{}", std::process::id());
    let server = Command::new("pipewire")
        .env("PIPEWIRE_CORE", &remote)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("pipewire runs");
    let server = Running(server);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut capture = loop {
        match PipeWireCapture::start_on(&remote) {
            Ok(capture) => break capture,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        thread::sleep(Duration::from_millis(50));
    };
    // With no session manager there is nothing to hear, and nothing wrong.
    let nothing = capture.next_chunk(Duration::from_millis(500)).unwrap();
    assert!(nothing.is_none());
    // One that starts late still links the stream.
    let manager = Command::new("wireplumber")
        .arg("--profile=policy")
        .env("PIPEWIRE_REMOTE", &remote)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("wireplumber runs");
    let _manager = Running(manager);
    let linked = capture.next_chunk(Duration::from_secs(10)).unwrap();
    assert!(linked.is_some());

    drop(server);
    let deadline = Instant::now() + Duration::from_secs(10);
    while capture.next_chunk(Duration::from_millis(100)).is_ok() {
        assert!(Instant::now() < deadline, "the loss went unnoticed");
    }
}

#[test]
#[ignore = "needs PipeWire: run under tools/headless.sh"]
fn a_missing_server_is_an_error() {
    require_headless();
    let error = PipeWireCapture::start_on("goshview-no-such-server")
        .err()
        .expect("connected to nothing");
    assert!(error.to_string().contains("connect"), "{error}");
}
