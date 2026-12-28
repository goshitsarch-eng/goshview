//! The Rust viewer against the original C host, over loopback UDP.
//!
//! Ignored by default because it needs the C library; run
//! `tests/c_host/run.sh`.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use goshview_rtc::VideoCodec;
use goshview_rtc::sdp::OfferCodec;
use goshview_rtc::session::{
    INPUT_CHANNEL, MOUSE_CHANNEL, ViewerConfig, ViewerEvent, ViewerSession, Wire, WireError,
};

struct UdpWire<'a>(&'a UdpSocket);

impl Wire for UdpWire<'_> {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]) -> Result<(), WireError> {
        match self.0.send_to(datagram, to) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err(WireError::WouldBlock),
            Err(_) => Err(WireError::Failed),
        }
    }
}

/// The host process, killed if the test fails before stopping it.
struct CHost(Child);

impl Drop for CHost {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn nal(header: &[u8], len: usize, seed: u32) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(header);
    out.extend((0..len).map(|i| 0x80 | ((i as u32).wrapping_mul(31).wrapping_add(seed) as u8)));
    out
}

/// The frames `c_host.c` sends.
fn access_unit(codec: VideoCodec, index: u32, keyframe: bool) -> Vec<u8> {
    let slice_len = 100 + (index as usize * 977) % 9000;
    match (codec, keyframe) {
        (VideoCodec::H264, true) => [
            nal(&[0x67], 20, 1),
            nal(&[0x68], 6, 2),
            nal(&[0x65], 30_000, index),
        ]
        .concat(),
        (VideoCodec::H264, false) => nal(&[0x41], slice_len, index),
        (VideoCodec::H265, true) => [
            nal(&[0x40, 0x01], 16, 1),
            nal(&[0x42, 0x01], 20, 2),
            nal(&[0x44, 0x01], 6, 3),
            nal(&[0x26, 0x01], 30_000, index),
        ]
        .concat(),
        (VideoCodec::H265, false) => nal(&[0x02, 0x01], slice_len, index),
    }
}

/// Streams about four seconds from the C host, losing every `drop_every`th
/// video datagram when that is not zero.
fn run(codec: VideoCodec, drop_every: u32) {
    let program = std::env::var("GOSHVIEW_C_HOST").expect("GOSHVIEW_C_HOST is set by run.sh");
    let (name, offer_codec) = match codec {
        VideoCodec::H264 => ("H264", OfferCodec::H264_HIGH),
        VideoCodec::H265 => ("H265", OfferCodec::H265_MAIN),
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "interop-{name}-{drop_every}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let offer_path = dir.join("offer.sdp");
    let answer_path = dir.join("answer.sdp");
    let _ = std::fs::remove_file(&answer_path);

    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(2)))
        .unwrap();
    let config = ViewerConfig {
        codecs: vec![offer_codec],
        ..ViewerConfig::default()
    };
    let (mut viewer, offer) = ViewerSession::new(&config, &[socket.local_addr().unwrap()]).unwrap();
    std::fs::write(&offer_path, offer).unwrap();

    let mut host = CHost(
        Command::new(program)
            .arg(&offer_path)
            .arg(&answer_path)
            .arg(name)
            .spawn()
            .expect("the C host starts"),
    );
    let started = Instant::now();
    let answer = loop {
        if let Ok(answer) = std::fs::read_to_string(&answer_path) {
            break answer;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "no answer");
        std::thread::sleep(Duration::from_millis(5));
    };
    viewer.handle_answer(&answer).unwrap();

    let mut connected = false;
    let mut channels = Vec::new();
    let mut frames = 0u32;
    let mut newest = 0u32;
    let mut audio = 0u32;
    let mut echoes = Vec::new();
    let mut greeted = false;
    let mut datagrams = 0u32;
    let mut buf = [0u8; 2048];
    let mut wire = UdpWire(&socket);

    while frames < 240 {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "stalled: connected={connected} channels={channels:?} frames={frames} {:?}",
            viewer.stats()
        );
        if let Ok((len, from)) = socket.recv_from(&mut buf) {
            // RTP, not RTCP, STUN or DTLS.
            let video = len > 12 && (128..=191).contains(&buf[0]) && !(192..=223).contains(&buf[1]);
            datagrams += u32::from(video);
            if !(drop_every != 0 && video && datagrams % drop_every == drop_every - 1) {
                viewer.handle_datagram(Instant::now(), from, &mut buf[..len], &mut wire);
            }
        }
        viewer.pump(Instant::now(), &mut wire);
        while let Some(event) = viewer.poll_event() {
            match event {
                ViewerEvent::Connected => connected = true,
                ViewerEvent::Disconnected => panic!("disconnected"),
                ViewerEvent::DataChannelOpen(label) => channels.push(label),
                ViewerEvent::Video(unit) => {
                    let keyframe = unit.rtp_timestamp % 1500 == 1;
                    let index = unit.rtp_timestamp / 1500;
                    assert_eq!(unit.keyframe, keyframe, "frame {index}");
                    assert!(
                        unit.data == access_unit(codec, index, keyframe),
                        "frame {index} differs"
                    );
                    assert!(frames == 0 || index > newest, "frame {index} out of order");
                    newest = index;
                    frames += 1;
                }
                ViewerEvent::Audio { opus, .. } => {
                    assert_eq!((opus.len(), opus[0], opus[3]), (4, 0xfc, 0x55));
                    audio += 1;
                }
                ViewerEvent::Message { binary, data } => {
                    assert!(binary);
                    echoes.push(data);
                }
            }
        }
        if !greeted && channels.len() == 2 {
            greeted = true;
            viewer.send_data(false, b"hello from rust").unwrap();
            viewer.send_mouse(&[1, 2, 3, 4]).unwrap();
        }
    }

    channels.sort();
    assert_eq!(channels, [INPUT_CHANNEL, MOUSE_CHANNEL]);
    echoes.sort();
    assert_eq!(echoes, [vec![1, 2, 3, 4], b"hello from rust".to_vec()]);
    assert!(audio > 100, "audio packets: {audio}");
    let stats = viewer.stats();
    println!(
        "{name} drop_every={drop_every}: {frames} frames (newest {newest}), {audio} audio, {stats:?}"
    );
    if drop_every == 0 {
        assert_eq!(newest + 1, frames, "no frame was skipped");
    } else {
        assert!(stats.retransmissions > 0, "losses were repaired");
    }

    viewer.send_data(false, b"stop").unwrap();
    let stopping = Instant::now();
    let status = loop {
        viewer.pump(Instant::now(), &mut wire);
        if let Ok((len, from)) = socket.recv_from(&mut buf) {
            viewer.handle_datagram(Instant::now(), from, &mut buf[..len], &mut wire);
        }
        if let Some(status) = host.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "host ignored stop"
        );
    };
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "needs the C host built by tests/c_host/run.sh"]
fn h264_from_the_c_host() {
    run(VideoCodec::H264, 0);
}

#[test]
#[ignore = "needs the C host built by tests/c_host/run.sh"]
fn h265_from_the_c_host() {
    run(VideoCodec::H265, 0);
}

#[test]
#[ignore = "needs the C host built by tests/c_host/run.sh"]
fn losses_are_repaired_by_the_c_host() {
    run(VideoCodec::H264, 20);
}
