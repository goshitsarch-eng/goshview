//! A host and a viewer talking over a simulated network with a virtual clock,
//! plus one exchange over real sockets.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::driver::{Driver, Socket};
use super::*;
use crate::VideoCodec;
use crate::rtp::{NalFormat, VideoFrame};
use crate::sdp::CodecPreference;

fn host_addr() -> SocketAddr {
    "10.0.0.1:5000".parse().unwrap()
}

fn viewer_addr() -> SocketAddr {
    "10.0.0.2:6000".parse().unwrap()
}

/// Which datagrams the simulated network loses.
type Loss = Box<dyn FnMut(SocketAddr, &[u8]) -> bool>;

#[derive(Default)]
struct Network {
    queue: VecDeque<(SocketAddr, SocketAddr, Vec<u8>)>,
    loss: Option<Loss>,
}

struct Port<'a> {
    network: &'a mut Network,
    addr: SocketAddr,
}

impl Wire for Port<'_> {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]) -> Result<(), WireError> {
        let lost = self
            .network
            .loss
            .as_mut()
            .is_some_and(|loss| loss(self.addr, datagram));
        if !lost {
            self.network
                .queue
                .push_back((self.addr, to, datagram.to_vec()));
        }
        Ok(())
    }
}

struct Pair {
    host: HostSession,
    viewer: ViewerSession,
    offer: String,
    network: Network,
    now: Instant,
    host_events: Vec<HostEvent>,
    viewer_events: Vec<ViewerEvent>,
}

impl Pair {
    fn new() -> Self {
        Self::with(|offer| offer, |answer| answer)
    }

    /// Negotiates a session, letting the test rewrite the descriptions on the
    /// way.
    fn with(
        offer_filter: impl FnOnce(String) -> String,
        answer_filter: impl FnOnce(String) -> String,
    ) -> Self {
        let now = Instant::now();
        let (mut viewer, offer) =
            ViewerSession::new(&ViewerConfig::default(), &[viewer_addr()]).unwrap();
        let offer = offer_filter(offer);
        let (host, answer) = HostSession::new(
            &HostConfig::default(),
            &offer,
            host_addr().port(),
            &[host_addr().ip()],
            now,
        )
        .unwrap();
        viewer.handle_answer(&answer_filter(answer)).unwrap();
        Self {
            host,
            viewer,
            offer,
            network: Network::default(),
            now,
            host_events: Vec::new(),
            viewer_events: Vec::new(),
        }
    }

    /// One millisecond: everything in flight arrives, then both peers run.
    fn step(&mut self) {
        let arriving: Vec<_> = self.network.queue.drain(..).collect();
        for (from, to, mut datagram) in arriving {
            let network = &mut self.network;
            if to == host_addr() {
                let mut wire = Port {
                    network,
                    addr: host_addr(),
                };
                self.host
                    .handle_datagram(self.now, from, &mut datagram, &mut wire);
            } else {
                let mut wire = Port {
                    network,
                    addr: viewer_addr(),
                };
                self.viewer
                    .handle_datagram(self.now, from, &mut datagram, &mut wire);
            }
        }
        let mut wire = Port {
            network: &mut self.network,
            addr: host_addr(),
        };
        self.host.pump(self.now, &mut wire);
        let mut wire = Port {
            network: &mut self.network,
            addr: viewer_addr(),
        };
        self.viewer.pump(self.now, &mut wire);
        self.host_events
            .extend(std::iter::from_fn(|| self.host.poll_event()));
        self.viewer_events
            .extend(std::iter::from_fn(|| self.viewer.poll_event()));
        self.now += Duration::from_millis(1);
    }

    fn run(&mut self, millis: u32) {
        for _ in 0..millis {
            self.step();
        }
    }

    fn run_until(&mut self, millis: u32, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..millis {
            if done(self) {
                return true;
            }
            self.step();
        }
        done(self)
    }

    fn open_channels(&self) -> usize {
        self.viewer_events
            .iter()
            .filter(|e| matches!(e, ViewerEvent::DataChannelOpen(_)))
            .count()
    }

    fn connect(&mut self) {
        let connected = self.run_until(5000, |p| {
            p.host.is_connected() && p.viewer.is_connected() && p.open_channels() == 2
        });
        assert!(
            connected,
            "host {:?}\nviewer {:?}",
            self.host.stats(),
            self.viewer.stats()
        );
    }

    fn frames(&self) -> Vec<&[u8]> {
        self.viewer_events
            .iter()
            .filter_map(|e| match e {
                ViewerEvent::Video(unit) => Some(unit.data.as_slice()),
                _ => None,
            })
            .collect()
    }

    fn send_frame(&mut self, index: u32, data: &[u8]) {
        let frame = VideoFrame {
            codec: VideoCodec::H264,
            data,
            format: NalFormat::AnnexB,
            rtp_timestamp: index * 1500,
            keyframe: index == 0,
            ..VideoFrame::default()
        };
        assert!(self.host.send_video(&frame, self.now).unwrap() > 0);
    }

    /// Sends `count` frames 16 ms apart and returns them.
    fn stream(&mut self, count: u32) -> Vec<Vec<u8>> {
        let frames: Vec<Vec<u8>> = (0..count).map(access_unit).collect();
        for (index, frame) in frames.iter().enumerate() {
            self.send_frame(index as u32, frame);
            self.run(16);
        }
        self.run(300);
        frames
    }
}

fn nal(kind: u8, len: usize, seed: u32) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, kind];
    // Bytes with the top bit set never form a start code.
    out.extend((0..len).map(|i| 0x80 | ((i as u32).wrapping_mul(31).wrapping_add(seed) as u8)));
    out
}

/// A synthetic H.264 access unit: a keyframe first, then slices of many sizes.
fn access_unit(index: u32) -> Vec<u8> {
    if index == 0 {
        [nal(0x67, 20, 1), nal(0x68, 6, 2), nal(0x65, 30_000, 3)].concat()
    } else {
        nal(0x41, 100 + (index as usize * 977) % 9000, index)
    }
}

fn is_rtp(datagram: &[u8]) -> bool {
    datagram.len() >= 12
        && (128..=191).contains(&datagram[0])
        && !(192..=223).contains(&datagram[1])
}

#[test]
fn media_and_data_cross_in_both_directions() {
    let mut pair = Pair::new();
    pair.connect();
    assert!(pair.host_events.contains(&HostEvent::Connected));
    for label in [INPUT_CHANNEL, MOUSE_CHANNEL] {
        assert!(
            pair.host_events
                .contains(&HostEvent::DataChannelOpen(label.into())),
            "{label}"
        );
    }

    let sent: Vec<Vec<u8>> = (0..60).map(access_unit).collect();
    let opus: Vec<Vec<u8>> = (0..48u8).map(|i| vec![0xfc, i, i, i]).collect();
    let mut audio = opus.iter().enumerate();
    for (index, frame) in sent.iter().enumerate() {
        pair.send_frame(index as u32, frame);
        if index % 5 != 4
            && let Some((i, packet)) = audio.next()
        {
            pair.host.send_audio(packet, i as u32 * 960).unwrap();
        }
        pair.run(16);
    }
    pair.run(300);

    let received = pair.frames();
    assert_eq!(received.len(), sent.len());
    for (i, (got, want)) in received.iter().zip(&sent).enumerate() {
        assert_eq!(got, want, "frame {i}");
    }
    let heard: Vec<&[u8]> = pair
        .viewer_events
        .iter()
        .filter_map(|e| match e {
            ViewerEvent::Audio { opus, .. } => Some(opus.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(heard, opus.iter().map(Vec::as_slice).collect::<Vec<_>>());

    pair.viewer.send_data(false, b"key down").unwrap();
    pair.viewer.send_mouse(&[1, 2, 3]).unwrap();
    pair.host.send_data(true, &[9; 70]).unwrap();
    pair.run(100);
    assert!(pair.host_events.contains(&HostEvent::Message {
        binary: false,
        data: b"key down".to_vec()
    }));
    assert!(pair.host_events.contains(&HostEvent::Message {
        binary: true,
        data: vec![1, 2, 3]
    }));
    assert!(pair.viewer_events.contains(&ViewerEvent::Message {
        binary: true,
        data: vec![9; 70]
    }));

    let stats = pair.host.stats();
    assert_eq!(stats.frames_sent, 60);
    assert_eq!(stats.retransmitted_packets_sent, 0);
    assert!(stats.rtcp_rr_received > 0);
    assert!(stats.rtt_ms > 0.0);
    assert!(
        pair.host.estimator().acked_bps() > 0.0,
        "congestion feedback arrived"
    );
}

#[test]
fn lost_packets_are_retransmitted() {
    let mut pair = Pair::new();
    pair.connect();
    let mut count = 0u32;
    pair.network.loss = Some(Box::new(move |from, datagram| {
        count += u32::from(from == host_addr() && is_rtp(datagram));
        from == host_addr() && is_rtp(datagram) && count % 13 == 7
    }));
    let sent = pair.stream(60);
    assert_eq!(pair.frames(), sent);
    assert!(pair.host.stats().retransmitted_packets_sent > 0);
    assert!(pair.viewer.stats().retransmissions > 0);
}

#[test]
fn a_viewer_can_ask_for_a_keyframe() {
    let mut pair = Pair::new();
    pair.connect();
    let sent = pair.stream(3);
    assert_eq!(pair.frames(), sent);
    assert!(!pair.host_events.contains(&HostEvent::KeyframeNeeded));

    // The decoder lost its state; only delta frames are on the way.
    pair.viewer.request_keyframe();
    for index in 3..10 {
        pair.send_frame(index, &access_unit(index));
        pair.run(16);
    }
    assert!(pair.host_events.contains(&HostEvent::KeyframeNeeded));
    assert!(pair.host.stats().pli_count > 0);
    assert_eq!(pair.frames().len(), 3, "delta frames are withheld");
}

#[test]
fn a_passive_offer_makes_the_host_the_dtls_client() {
    let mut pair = Pair::with(
        |offer| offer.replace("a=setup:actpass", "a=setup:passive"),
        |answer| {
            assert!(answer.contains("a=setup:active"));
            answer
        },
    );
    pair.connect();
    let sent = pair.stream(5);
    assert_eq!(pair.frames(), sent);
}

#[test]
fn a_wrong_fingerprint_is_refused() {
    let mut pair = Pair::with(
        |offer| offer,
        |answer| {
            let start = answer.find("a=fingerprint:sha-256 ").unwrap() + 22;
            let mut answer = answer.into_bytes();
            answer[start] = if answer[start] == b'0' { b'1' } else { b'0' };
            String::from_utf8(answer).unwrap()
        },
    );
    pair.run(3000);
    assert!(!pair.viewer.is_connected());
    assert!(pair.viewer_events.contains(&ViewerEvent::Disconnected));
}

#[test]
fn closing_tells_the_other_side() {
    let mut pair = Pair::new();
    pair.connect();
    let mut wire = Port {
        network: &mut pair.network,
        addr: viewer_addr(),
    };
    pair.viewer.close(pair.now, &mut wire);
    assert!(pair.run_until(100, |p| p.host_events.contains(&HostEvent::Disconnected)));
    assert!(!pair.host.is_connected());
}

#[test]
fn silence_disconnects_after_consent_expires() {
    let mut pair = Pair::new();
    pair.connect();
    pair.network.loss = Some(Box::new(|_, _| true));
    pair.run(29_000);
    assert!(pair.host.is_connected() && pair.viewer.is_connected());
    pair.run(8_000);
    assert!(pair.host_events.contains(&HostEvent::Disconnected));
    assert!(pair.viewer_events.contains(&ViewerEvent::Disconnected));
}

#[test]
fn renegotiation_keeps_the_stream() {
    let mut pair = Pair::new();
    pair.connect();
    let answer = pair
        .host
        .renegotiate(&pair.offer.clone(), &[host_addr().ip()])
        .unwrap();
    assert!(answer.contains("m=video"));
    let sent = pair.stream(5);
    assert_eq!(pair.frames(), sent);

    let (_, other) = ViewerSession::new(
        &ViewerConfig {
            codecs: vec![crate::sdp::OfferCodec::H265_MAIN],
            ..ViewerConfig::default()
        },
        &[viewer_addr()],
    )
    .unwrap();
    assert!(pair.host.renegotiate(&other, &[host_addr().ip()]).is_err());
}

#[test]
fn audio_can_be_added_to_a_running_session() {
    let now = Instant::now();
    let silent = ViewerConfig {
        audio: false,
        ..ViewerConfig::default()
    };
    let (viewer, offer) = ViewerSession::new(&silent, &[viewer_addr()]).unwrap();
    let (host, answer) = HostSession::new(
        &HostConfig::default(),
        &offer,
        host_addr().port(),
        &[host_addr().ip()],
        now,
    )
    .unwrap();
    let mut pair = Pair {
        host,
        viewer,
        offer,
        network: Network::default(),
        now,
        host_events: Vec::new(),
        viewer_events: Vec::new(),
    };
    // Nothing to renegotiate yet.
    assert!(pair.viewer.offer_audio().is_err());
    pair.viewer.handle_answer(&answer).unwrap();
    pair.connect();
    assert_eq!(pair.host.stats().audio_pt, None);
    pair.host.send_audio(&[0xfc, 1], 0).unwrap();
    pair.run(100);

    let offer = pair.viewer.offer_audio().unwrap();
    let answer = pair.host.renegotiate(&offer, &[host_addr().ip()]).unwrap();
    pair.viewer.handle_answer(&answer).unwrap();
    assert!(pair.viewer.handle_answer(&answer).is_err());
    assert!(pair.host.stats().audio_pt.is_some());

    for i in 0..5 {
        pair.host
            .send_audio(&[0xfc, i], u32::from(i) * 960)
            .unwrap();
        pair.run(20);
    }
    pair.run(100);
    let heard: Vec<u8> = pair
        .viewer_events
        .iter()
        .filter_map(|e| match e {
            ViewerEvent::Audio { opus, .. } => Some(opus[1]),
            _ => None,
        })
        .collect();
    assert_eq!(heard, [0, 1, 2, 3, 4]);
    // Video is undisturbed.
    let sent = pair.stream(5);
    assert_eq!(pair.frames(), sent);
}

#[test]
fn h265_is_negotiated_when_preferred() {
    let (mut viewer, offer) = ViewerSession::new(
        &ViewerConfig {
            codecs: vec![
                crate::sdp::OfferCodec::H265_MAIN,
                crate::sdp::OfferCodec::H264_HIGH,
            ],
            ..ViewerConfig::default()
        },
        &[viewer_addr()],
    )
    .unwrap();
    let config = HostConfig {
        preferred_codec: CodecPreference::H265,
        ..HostConfig::default()
    };
    let (host, answer) = HostSession::new(
        &config,
        &offer,
        host_addr().port(),
        &[host_addr().ip()],
        Instant::now(),
    )
    .unwrap();
    assert_eq!(host.codec(), VideoCodec::H265);
    viewer.handle_answer(&answer).unwrap();
    assert_eq!(viewer.stats().codec, VideoCodec::H265);
}

#[test]
fn drivers_connect_over_loopback_sockets() {
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let host_socket = Socket::bind().unwrap();
    let viewer_socket = Socket::bind().unwrap();
    let host_port = host_socket.port().unwrap();
    let (mut viewer, offer) = ViewerSession::new(
        &ViewerConfig::default(),
        &[loopback(viewer_socket.port().unwrap())],
    )
    .unwrap();
    let (host, answer) = HostSession::new(
        &HostConfig::default(),
        &offer,
        host_port,
        &[loopback(host_port).ip()],
        Instant::now(),
    )
    .unwrap();
    viewer.handle_answer(&answer).unwrap();

    let (host_events, from_host) = mpsc::channel();
    let (viewer_events, from_viewer) = mpsc::channel();
    let host = Driver::spawn(host, host_socket, move |e| {
        let _ = host_events.send(e);
    })
    .unwrap();
    let viewer = Driver::spawn(viewer, viewer_socket, move |e| {
        let _ = viewer_events.send(e);
    })
    .unwrap();

    let wait = Duration::from_secs(10);
    while from_host.recv_timeout(wait).expect("host connects") != HostEvent::Connected {}
    while from_viewer.recv_timeout(wait).expect("viewer connects") != ViewerEvent::Connected {}

    let frame = access_unit(0);
    let sent = frame.clone();
    assert!(host.send(move |session, now, _| {
        let video = VideoFrame {
            codec: VideoCodec::H264,
            data: &sent,
            format: NalFormat::AnnexB,
            keyframe: true,
            ..VideoFrame::default()
        };
        session.send_video(&video, now).unwrap();
    }));
    loop {
        if let ViewerEvent::Video(unit) = from_viewer.recv_timeout(wait).expect("the frame arrives")
        {
            assert_eq!(unit.data, frame);
            break;
        }
    }
    assert_eq!(host.query(|s| s.stats().frames_sent), Some(1));

    drop(viewer);
    while from_host.recv_timeout(wait).expect("host hears goodbye") != HostEvent::Disconnected {}
}
