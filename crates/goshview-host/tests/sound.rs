//! The host's sound against a real PipeWire: what is played into the headless
//! speakers reaches the viewer.
//!
//! Only run it under `tools/headless.sh`; it plays sound.

#![cfg(target_os = "linux")]

mod common;

use std::f64::consts::TAU;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::host::Host;
use common::sound::{Listener, assert_tones};
use common::{Viewer, WAIT, World};
use goshview_host::linux::LinuxDesktop;
use goshview_proto::input::ViewerMessage;
use goshview_rtc::session::{ViewerConfig, ViewerEvent};
use serde_json::json;

/// What `program` prints.
fn output(program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("{program} runs: {error}"));
    assert!(output.status.success(), "{program} {args:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// How many streams of the host's are recording.
fn recording() -> usize {
    output("pw-cli", &["ls", "Node"])
        .matches("node.name = \"goshview-loopback\"")
        .count()
}

fn wait_for_recording(count: usize) {
    let end = Instant::now() + WAIT;
    while recording() != count {
        assert!(Instant::now() < end, "{} recording", recording());
        thread::sleep(Duration::from_millis(50));
    }
}

/// `pw-play` playing 440 Hz on the left and 880 Hz on the right.
struct Tone {
    player: Child,
    file: PathBuf,
}

impl Tone {
    fn play() -> Self {
        const RATE: u32 = 48_000;
        let samples: Vec<u8> = (0..30 * RATE)
            .flat_map(|n| {
                let at = |hz: f64| (8192.0 * (TAU * hz * f64::from(n) / 48_000.0).sin()) as i16;
                [at(440.0), at(880.0)]
            })
            .flat_map(i16::to_le_bytes)
            .collect();
        let data = samples.len() as u32;
        // A WAV header for 16-bit stereo.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for word in [16, 0x0002_0001, RATE, RATE * 4, 0x0010_0004] {
            wav.extend_from_slice(&u32::to_le_bytes(word));
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.extend_from_slice(&samples);

        let file = std::env::temp_dir().join(format!("goshview-sound-{}.wav", std::process::id()));
        std::fs::write(&file, wav).unwrap();
        let player = Command::new("pw-play")
            .arg(&file)
            .stdout(Stdio::null())
            .spawn()
            .expect("pw-play runs");
        Self { player, file }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.player.kill();
        let _ = self.player.wait();
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Audio and video timestamps are counts of one clock.
fn assert_in_step(viewer: &Viewer) {
    viewer.drain();
    viewer.send(ViewerMessage::RequestKeyframe);
    let video_ms = viewer.video(true).rtp_timestamp / 90;
    let audio_ms = viewer.audio().1 / 48;
    assert!(
        video_ms.abs_diff(audio_ms) < 250,
        "video at {video_ms} ms, audio at {audio_ms} ms"
    );
}

#[test]
#[ignore = "needs a compositor and PipeWire: run under tools/headless.sh"]
fn a_viewer_hears_what_the_desktop_plays() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
    // The private PipeWire must not have any of the machine's sound cards.
    assert_eq!(output("pw-cli", &["ls", "Device"]).trim(), "");

    let host = Host::start("sound", World::default(), LinuxDesktop::new());
    let (id, viewer) = host.view_with("first", "HEADLESS-1", &ViewerConfig::default(), true);
    viewer.wait("input channel", |event| {
        matches!(event, ViewerEvent::DataChannelOpen(label) if label == "input").then_some(())
    });
    wait_for_recording(1);
    let _tone = Tone::play();
    assert_tones(&mut Listener::new(), &viewer);
    assert_in_step(&viewer);

    let (status, reply) = host.request("DELETE", &format!("/api/sessions/{id}"), None);
    assert_eq!(status, 200, "{reply}");
    viewer.wait_for_disconnect();
    wait_for_recording(0);

    // A session without sound, which then asks for it.
    let silent = ViewerConfig {
        audio: false,
        ..ViewerConfig::default()
    };
    let (id, viewer) = host.view_with("first", "HEADLESS-1", &silent, false);
    viewer.wait("input channel", |event| {
        matches!(event, ViewerEvent::DataChannelOpen(label) if label == "input").then_some(())
    });
    assert_eq!(recording(), 0);
    let offer = viewer.offer_audio();
    let path = format!("/api/sessions/{id}/audio");
    let (status, reply) = host.request("POST", &path, Some(json!({"sdp": offer})));
    assert_eq!(status, 200, "{reply}");
    viewer.answer(reply["sdp"].as_str().unwrap());
    assert_tones(&mut Listener::new(), &viewer);

    // Stopping the server lets go of the capture too.
    drop(host);
    wait_for_recording(0);
}
