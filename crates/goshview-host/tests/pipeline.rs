//! The media pipeline against the viewer's session over loopback, with
//! stand-ins for the screen, the encoder and the input devices.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::sound::{Listener, assert_tones};
use common::{Viewer, WAIT, World, media};
use goshview_host::fit::h264_limits;
use goshview_host::pipeline::{MediaSession, SessionNotice, StreamChange, StreamSettings};
use goshview_proto::input::{HostMessage, ViewerMessage};
use goshview_rtc::session::driver::Socket;
use goshview_rtc::session::{HostConfig, HostSession, ViewerConfig, ViewerSession};

struct Call {
    host: MediaSession,
    notices: Receiver<SessionNotice>,
    viewer: Viewer,
}

fn loopback_ip() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn call(display: &str) -> Call {
    call_with(display, &ViewerConfig::default(), false)
}

fn call_with(display: &str, config: &ViewerConfig, audio: bool) -> Call {
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let host_socket = Socket::bind().unwrap();
    let viewer_socket = Socket::bind().unwrap();
    let host_port = host_socket.port().unwrap();
    let (mut viewer, offer) =
        ViewerSession::new(config, &[loopback(viewer_socket.port().unwrap())]).unwrap();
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
        audio,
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
    Call {
        host,
        notices,
        viewer: Viewer::start(world, viewer, viewer_socket),
    }
}

#[test]
fn a_viewer_sees_the_screen_and_types_on_it() {
    let call = call("FAKE-1");
    // The screen is still, so this first picture was asked for.
    call.viewer.video(true);
    call.viewer
        .message(&HostMessage::CursorEmbedded { embedded: true });
    assert_eq!(
        call.notices.recv_timeout(WAIT),
        Ok(SessionNotice::Connected)
    );
    call.viewer.world.wait_for("encoder 1920x1080");
    call.viewer.key("KeyA");

    call.viewer.drain();
    call.viewer.send(ViewerMessage::RequestKeyframe);
    call.viewer.video(true);

    call.viewer.world.0.lock().unwrap().moving = true;
    let first = call.viewer.video(false);
    let second = call.viewer.video(false);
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
    call.viewer.world.wait_for("max fps 30");
    call.viewer.world.wait_for("show cursor false");
    call.viewer.world.wait_for("encoder 640x360");
    call.viewer
        .message(&HostMessage::CursorEmbedded { embedded: false });

    call.host.switch_display("FAKE-2").unwrap();
    call.viewer.world.wait_for("capture FAKE-2");
    call.viewer.world.wait_for("input display FAKE-2");
    assert!(call.host.switch_display("MISSING").is_err());
    call.viewer.drain();
    call.viewer.video(false);

    let Call { host, viewer, .. } = call;
    drop(host);
    assert_eq!(
        viewer.world.log().last().map(String::as_str),
        Some("release all")
    );
    viewer.wait_for_disconnect();
}

#[test]
fn modest_fps_change_keeps_the_encoder() {
    let call = call("FAKE-1");
    call.viewer.video(true);
    call.viewer.world.wait_for("encoder 1920x1080");
    call.viewer.world.0.lock().unwrap().moving = true;
    call.viewer.video(false);

    // Stepping 60 -> 45 -> 30 stays within 2x of the encoder's 60 fps and
    // should not tear down the encoder or emit an extra keyframe.
    for fps in [45, 30, 60] {
        call.host.change(StreamChange {
            fps: Some(fps),
            ..StreamChange::default()
        });
        call.viewer.world.wait_for(&format!("max fps {fps}"));
        let frame = call.viewer.video(false);
        assert!(!frame.keyframe, "fps {fps} forced an unnecessary keyframe");
    }
    let encoder_starts = call
        .viewer
        .world
        .log()
        .iter()
        .filter(|entry| entry.starts_with("encoder "))
        .count();
    assert_eq!(encoder_starts, 1, "encoder should not have been recreated");

    // Dropping below half (60 -> 15) recreates the encoder at the lower rate.
    call.host.change(StreamChange {
        fps: Some(15),
        ..StreamChange::default()
    });
    call.viewer.world.wait_for("max fps 15");
    call.viewer.video(true);
    let encoder_starts = call
        .viewer
        .world
        .log()
        .iter()
        .filter(|entry| entry.starts_with("encoder "))
        .count();
    assert_eq!(encoder_starts, 2);
}

#[test]
fn a_replaced_screen_is_not_sent() {
    let call = call("VIRTUAL");
    call.viewer.video(true);
    assert_eq!(
        call.notices.recv_timeout(WAIT),
        Ok(SessionNotice::Connected)
    );
    call.viewer.drain();
    let sent = call.host.video_status().frames_encoded;
    call.viewer.world.0.lock().unwrap().unplugged = true;
    // Bitrate updates arrive independently of the capture thread. They must
    // neither satisfy the display-loss check nor extend its deadline.
    let end = Instant::now() + WAIT;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match call.notices.recv_timeout(left).expect("no display failure") {
            SessionNotice::Congested => continue,
            SessionNotice::Failed(reason) => {
                assert_eq!(reason, "The shared display is no longer available");
                break;
            }
            notice => panic!("unexpected notice after display loss: {notice:?}"),
        }
    }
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

fn silent() -> ViewerConfig {
    ViewerConfig {
        audio: false,
        ..ViewerConfig::default()
    }
}

/// Audio and video timestamps are counts of one clock.
fn assert_in_step(call: &Call) {
    call.viewer.drain();
    call.viewer.send(ViewerMessage::RequestKeyframe);
    let video_ms = call.viewer.video(true).rtp_timestamp / 90;
    let audio_ms = call.viewer.audio().1 / 48;
    assert!(
        video_ms.abs_diff(audio_ms) < 250,
        "video at {video_ms} ms, audio at {audio_ms} ms"
    );
}

#[test]
fn sound_is_sent_from_the_start_when_asked_for() {
    let call = call_with("FAKE-1", &ViewerConfig::default(), true);
    call.viewer.video(true);
    assert_tones(&mut Listener::new(), &call.viewer);
    assert_in_step(&call);

    let Call { host, viewer, .. } = call;
    drop(host);
    assert!(viewer.world.log().contains(&"audio stop".into()));
    viewer.wait_for_disconnect();
}

#[test]
fn sound_that_was_not_asked_for_is_not_captured() {
    // The offer would take audio, but the request did not ask for it.
    let call = call("FAKE-1");
    call.viewer.video(true);
    thread::sleep(Duration::from_millis(100));
    assert!(!call.viewer.world.log().contains(&"audio start".into()));
    assert_eq!(call.host.network_stats().unwrap().audio_packets_sent, 0);
}

#[test]
fn sound_can_be_added_to_a_running_session() {
    let call = call_with("FAKE-1", &silent(), true);
    call.viewer.video(true);
    thread::sleep(Duration::from_millis(100));
    // The request asked for audio, but the offer did not.
    assert!(!call.viewer.world.log().contains(&"audio start".into()));

    assert!(call.host.add_audio("v=0", &[loopback_ip()]).is_err());
    let offer = call.viewer.offer_audio();
    let answer = call.host.add_audio(&offer, &[loopback_ip()]).unwrap();
    call.viewer.answer(&answer);
    assert_tones(&mut Listener::new(), &call.viewer);
    assert_in_step(&call);
    // Asking again does not capture twice.
    let offer = call.viewer.offer_audio();
    let answer = call.host.add_audio(&offer, &[loopback_ip()]).unwrap();
    call.viewer.answer(&answer);
    let starts = |log: Vec<String>| log.iter().filter(|e| *e == "audio start").count();
    assert_eq!(starts(call.viewer.world.log()), 1);

    let Call { host, viewer, .. } = call;
    drop(host);
    assert!(viewer.world.log().contains(&"audio stop".into()));
}

#[test]
fn losing_the_sound_does_not_end_the_session() {
    let call = call_with("FAKE-1", &ViewerConfig::default(), true);
    call.viewer.video(true);
    call.viewer.audio();
    call.viewer.world.0.lock().unwrap().mute = true;
    call.viewer.world.wait_for("audio stop");
    call.viewer.drain();
    call.viewer.send(ViewerMessage::RequestKeyframe);
    call.viewer.video(true);
    call.viewer.key("KeyA");

    // Asking again captures afresh.
    let offer = call.viewer.offer_audio();
    let answer = call.host.add_audio(&offer, &[loopback_ip()]).unwrap();
    call.viewer.answer(&answer);
    call.viewer.drain();
    call.viewer.audio();
}
