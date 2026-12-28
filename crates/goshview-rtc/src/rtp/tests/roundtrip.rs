//! Packetize, mangle, depacketize; and the RTCP and header builders against
//! the parsers.

use std::collections::{BTreeMap, HashMap};

use super::Rng;
use crate::VideoCodec;
use crate::rtp::rtcp::{self, FirState, ReportBlock};
use crate::rtp::{
    Depacketizer, NalFormat, ReceptionStats, RtpPacket, RtpSender, VideoFrame, VideoReceiver,
    VideoReceiverConfig, build_rtx_packet, nal_units,
};

const PT: u8 = 96;
const RTX_PT: u8 = 97;
const SSRC: u32 = 0x1111_1111;
const RTX_SSRC: u32 = 0x2222_2222;

/// A stand-in encoder whose frames are recognisable.
struct Encoder {
    codec: VideoCodec,
    format: NalFormat,
    /// Pass parameter sets beside the frame (macOS) instead of in it.
    separate_sets: bool,
    rng: Rng,
    index: u32,
}

#[derive(Clone)]
struct Encoded {
    data: Vec<u8>,
    sets: [Vec<u8>; 3],
    keyframe: bool,
    timestamp: u32,
    index: u32,
    /// What the depacketizer must produce.
    annex_b: Vec<u8>,
}

impl Encoded {
    fn frame(&self, enc: &Encoder) -> VideoFrame<'_> {
        VideoFrame {
            codec: enc.codec,
            data: &self.data,
            format: enc.format,
            rtp_timestamp: self.timestamp,
            keyframe: self.keyframe,
            vps: &self.sets[0],
            sps: &self.sets[1],
            pps: &self.sets[2],
        }
    }
}

impl Encoder {
    fn new(codec: VideoCodec, format: NalFormat, separate_sets: bool, seed: u64) -> Self {
        Self {
            codec,
            format,
            separate_sets,
            rng: Rng::new(seed),
            index: 0,
        }
    }

    /// Never zero, so that no start code appears inside.
    fn nal(&mut self, header: &[u8], len: usize) -> Vec<u8> {
        let mut nal = header.to_vec();
        nal.extend((0..len).map(|_| 1 + (self.rng.next() % 255) as u8));
        nal
    }

    fn encode(&mut self, keyframe: bool) -> Encoded {
        let h264 = self.codec == VideoCodec::H264;
        let sets = if h264 {
            [Vec::new(), self.nal(&[0x67], 12), self.nal(&[0x68], 4)]
        } else {
            [
                self.nal(&[0x40, 1], 20),
                self.nal(&[0x42, 1], 30),
                self.nal(&[0x44, 1], 6),
            ]
        };
        let header: &[u8] = match (h264, keyframe) {
            (true, true) => &[0x65],
            (true, false) => &[0x41],
            (false, true) => &[19 << 1, 1],
            (false, false) => &[1 << 1, 1],
        };
        let mut nals = Vec::new();
        let slices = 1 + usize::from(self.rng.chance(20));
        for slice in 0..slices {
            let mut len = match self.rng.below(4) {
                0 => self.rng.below(8) + 2,
                1 => self.rng.below(900) + 2,
                _ => self.rng.below(6000) + 2,
            } as usize;
            if keyframe {
                len += 3000;
            }
            let mut nal = self.nal(header, len);
            // first_mb_in_slice / first_slice_segment_in_pic_flag
            let at = header.len();
            nal[at] = if slice == 0 {
                nal[at] | 0x80
            } else {
                (nal[at] & 0x7F).max(1)
            };
            nals.push(nal);
        }

        let mut expected: Vec<Vec<u8>> = Vec::new();
        let mut in_band: Vec<Vec<u8>> = Vec::new();
        if keyframe {
            let present: Vec<_> = sets.iter().filter(|s| !s.is_empty()).cloned().collect();
            expected.extend(present.clone());
            if !self.separate_sets {
                in_band.extend(present);
            }
        }
        expected.extend(nals.clone());
        in_band.extend(nals);

        let mut data = Vec::new();
        for nal in &in_band {
            match self.format {
                NalFormat::AnnexB => {
                    data.extend_from_slice(if self.rng.chance(50) {
                        &[0, 0, 1]
                    } else {
                        &[0, 0, 0, 1]
                    });
                }
                NalFormat::LengthPrefixed => data.extend((nal.len() as u32).to_be_bytes()),
            }
            data.extend_from_slice(nal);
        }
        let annex_b = expected
            .iter()
            .flat_map(|n| [&[0, 0, 0, 1][..], n].concat())
            .collect();
        let sets = if keyframe && self.separate_sets {
            sets
        } else {
            Default::default()
        };
        let index = self.index;
        self.index += 1;
        Encoded {
            data,
            sets,
            keyframe,
            timestamp: 0xFFFF_0000u32.wrapping_add(index * 3000),
            index,
            annex_b,
        }
    }
}

#[test]
fn every_frame_survives_a_perfect_network() {
    let mut frames = 0;
    let mut packets_total = 0;
    for seed in 1..=300u64 {
        let mut rng = Rng::new(seed ^ 0xABCD);
        let codec = if rng.chance(50) {
            VideoCodec::H264
        } else {
            VideoCodec::H265
        };
        let format = if rng.chance(50) {
            NalFormat::AnnexB
        } else {
            NalFormat::LengthPrefixed
        };
        let mut enc = Encoder::new(codec, format, rng.chance(50), seed);
        let mut sender = RtpSender::new(SSRC, PT, 257 + rng.below(1000) as u16);
        sender.seq = rng.below(65536) as u16;
        if rng.chance(50) {
            sender.set_playout_delay_extension(5);
        }
        if rng.chance(50) {
            sender.set_transport_cc_extension(3);
        }
        let mut depacketizer = Depacketizer::new(codec);
        for i in 0..20 {
            let encoded = enc.encode(i == 0 || rng.chance(15));
            let frame = encoded.frame(&enc);
            let mut packets = Vec::new();
            let count = sender.packetize(&frame, 0, &mut packets).unwrap();
            assert_eq!(count as u32, sender.packet_count(&frame));
            let mut out = Vec::new();
            for bytes in &packets {
                let p = RtpPacket::parse(bytes).unwrap();
                assert!(p.payload.len() <= sender.effective_max_payload());
                out.extend(depacketizer.push(p.seq, p.timestamp, p.marker, p.payload));
            }
            assert_eq!(out.len(), 1, "seed {seed} frame {i}");
            assert_eq!(out[0].data, encoded.annex_b, "seed {seed} frame {i}");
            assert_eq!(out[0].keyframe, encoded.keyframe);
            assert_eq!(out[0].rtp_timestamp, encoded.timestamp);
            assert!(!depacketizer.needs_keyframe());
            frames += 1;
            packets_total += packets.len();
        }
    }
    println!("perfect network: {frames} frames, {packets_total} packets");
}

#[derive(Clone, Copy)]
struct Network {
    loss_percent: u32,
    duplicate_percent: u32,
    jitter_us: u32,
    retransmit: bool,
}

#[derive(Debug, Default)]
struct Outcome {
    sent: u32,
    emitted: u32,
    keyframe_requests: u64,
    nacked: u64,
    retransmissions: u64,
}

/// Runs a sender and a [`VideoReceiver`] over a lossy link, with a host that
/// answers NACKs from its history and PLIs with keyframes. The last second is
/// loss free.
fn simulate(codec: VideoCodec, net: Network, seed: u64) -> Outcome {
    const FRAMES: u32 = 300;
    const ONE_WAY_US: u64 = 15_000;
    let mut rng = Rng::new(seed);
    let mut enc = Encoder::new(codec, NalFormat::AnnexB, seed % 2 == 0, seed + 7);
    let mut sender = RtpSender::new(SSRC, PT, 1180);
    sender.seq = 65_000; // wraps early on
    sender.set_playout_delay_extension(5);
    sender.set_transport_cc_extension(3);
    let mut config = VideoReceiverConfig::new(codec, PT);
    config.ssrc = Some(SSRC);
    config.playout_delay_ext_id = Some(5);
    if net.retransmit {
        config.rtx_payload_type = Some(RTX_PT);
        config.rtx_ssrc = Some(RTX_SSRC);
    }
    let mut receiver = VideoReceiver::new(config);

    let mut wire: BTreeMap<(u64, u64), Vec<u8>> = BTreeMap::new();
    let mut feedback: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut history: HashMap<u16, Vec<u8>> = HashMap::new();
    let mut sent: HashMap<u32, Encoded> = HashMap::new();
    let mut fir = FirState::default();
    let mut rtx_seq = 0u16;
    let mut order = 0u64;
    let mut want_keyframe = true;
    let mut last_emitted: Option<u32> = None;
    let mut out = Outcome::default();
    let clean_from = u64::from(FRAMES - 60) * 16_000;

    let mut transmit =
        |wire: &mut BTreeMap<(u64, u64), Vec<u8>>, rng: &mut Rng, packet: &[u8], now: u64| {
            let lossy = now < clean_from;
            if lossy && rng.chance(net.loss_percent) {
                return;
            }
            let copies = 1 + usize::from(rng.chance(net.duplicate_percent));
            for _ in 0..copies {
                let delay = ONE_WAY_US + u64::from(rng.below(net.jitter_us + 1));
                order += 1;
                wire.insert((now + delay, order), packet.to_vec());
            }
        };

    let mut now = 0u64;
    while out.sent < FRAMES || !wire.is_empty() {
        if now % 16_000 == 0 && out.sent < FRAMES {
            let encoded = enc.encode(want_keyframe);
            want_keyframe = false;
            let mut packets = Vec::new();
            sender
                .packetize(&encoded.frame(&enc), now / 1000, &mut packets)
                .unwrap();
            for (i, p) in packets.iter().enumerate() {
                history.insert(u16::from_be_bytes([p[2], p[3]]), p.clone());
                // Paced 50 us apart.
                transmit(&mut wire, &mut rng, p, now + i as u64 * 50);
            }
            sent.insert(encoded.timestamp, encoded);
            out.sent += 1;
        }

        while let Some(entry) = wire.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let bytes = entry.remove();
            let packet = RtpPacket::parse(&bytes).unwrap();
            assert!(receiver.handle_rtp(&packet, now));
        }

        let fb = receiver.poll(now);
        if !fb.is_empty() {
            let mut buf = [0u8; 2048];
            let mut len = rtcp::build_receiver_report(9, &[], &mut buf).unwrap();
            let media = receiver.ssrc().unwrap();
            if !fb.nacks.is_empty() {
                len += rtcp::build_nack(9, media, &fb.nacks, &mut buf[len..]).unwrap();
            }
            if fb.request_keyframe {
                len += rtcp::build_pli(9, media, &mut buf[len..]).unwrap();
            }
            if !(now < clean_from && rng.chance(net.loss_percent)) {
                feedback.insert(now + ONE_WAY_US, buf[..len].to_vec());
            }
        }

        while let Some(entry) = feedback.first_entry() {
            if *entry.key() > now {
                break;
            }
            let compound = entry.remove();
            let ev = rtcp::parse_compound(&compound, SSRC, 0, &mut fir);
            want_keyframe |= ev.got_pli;
            for seq in ev.nack_seqs {
                let Some(original) = history.get(&seq) else {
                    continue;
                };
                let header_len = RtpPacket::parse(original).unwrap().header_len;
                let mut rtx = vec![0u8; original.len() + 2];
                build_rtx_packet(
                    original, header_len, RTX_PT, RTX_SSRC, rtx_seq, None, &mut rtx,
                )
                .unwrap();
                rtx_seq = rtx_seq.wrapping_add(1);
                if net.retransmit {
                    transmit(&mut wire, &mut rng, &rtx, now);
                }
            }
        }

        while let Some(au) = receiver.next_frame() {
            let want = &sent[&au.rtp_timestamp];
            assert_eq!(au.data, want.annex_b, "damaged frame {}", want.index);
            assert_eq!(au.keyframe, want.keyframe);
            if let Some(last) = last_emitted {
                assert!(want.index > last, "frames out of order");
                assert!(
                    want.index == last + 1 || au.keyframe,
                    "frame {} follows {last} across a hole",
                    want.index
                );
            } else {
                assert!(au.keyframe);
            }
            last_emitted = Some(want.index);
            out.emitted += 1;
        }
        now += 1000;
    }
    assert_eq!(last_emitted, Some(FRAMES - 1), "stream did not recover");
    out.keyframe_requests = receiver.stats().keyframe_requests;
    out.nacked = receiver.stats().nacked;
    out.retransmissions = receiver.stats().retransmissions;
    out
}

const CODECS: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::H265];

#[test]
fn reordering_and_duplication_lose_nothing() {
    for codec in CODECS {
        for seed in 1..=4 {
            let out = simulate(
                codec,
                Network {
                    loss_percent: 0,
                    duplicate_percent: 10,
                    jitter_us: 4_000,
                    retransmit: true,
                },
                seed,
            );
            println!("reorder+dup {codec:?} seed {seed}: {out:?}");
            // Only reordering of the very first packet may cost the start.
            assert!(out.emitted >= out.sent - 3, "{out:?}");
        }
    }
}

#[test]
fn retransmission_repairs_loss() {
    for codec in CODECS {
        for seed in 1..=4 {
            let out = simulate(
                codec,
                Network {
                    loss_percent: 3,
                    duplicate_percent: 2,
                    jitter_us: 2_000,
                    retransmit: true,
                },
                seed,
            );
            println!("3% loss with RTX {codec:?} seed {seed}: {out:?}");
            assert!(out.retransmissions > 0);
            assert!(out.emitted >= out.sent * 9 / 10, "{out:?}");
        }
    }
}

#[test]
fn keyframe_requests_recover_without_retransmission() {
    for codec in CODECS {
        for seed in 1..=4 {
            let out = simulate(
                codec,
                Network {
                    loss_percent: 1,
                    duplicate_percent: 0,
                    jitter_us: 1_000,
                    retransmit: false,
                },
                seed,
            );
            println!("1% loss without RTX {codec:?} seed {seed}: {out:?}");
            assert!(out.keyframe_requests > 0);
            assert_eq!(out.nacked, 0);
        }
    }
}

#[test]
fn survives_heavy_loss() {
    for codec in CODECS {
        for seed in 1..=4 {
            let out = simulate(
                codec,
                Network {
                    loss_percent: 25,
                    duplicate_percent: 5,
                    jitter_us: 20_000,
                    retransmit: true,
                },
                seed,
            );
            println!("25% loss {codec:?} seed {seed}: {out:?}");
        }
    }
}

/// Packetizes a keyframe followed by P frames, for targeted damage.
fn stream(codec: VideoCodec, frames: usize, keyframes: &[usize]) -> Vec<(Encoded, Vec<Vec<u8>>)> {
    let mut enc = Encoder::new(codec, NalFormat::AnnexB, true, 5);
    let mut sender = RtpSender::new(SSRC, PT, 400);
    (0..frames)
        .map(|i| {
            let mut encoded = enc.encode(keyframes.contains(&i));
            // Make sure every frame spans several packets.
            while encoded.data.len() < 1500 {
                enc.index -= 1;
                encoded = enc.encode(keyframes.contains(&i));
            }
            let mut packets = Vec::new();
            sender
                .packetize(&encoded.frame(&enc), 0, &mut packets)
                .unwrap();
            (encoded, packets)
        })
        .collect()
}

/// Feeds the packets `keep` accepts and returns the indices of frames out.
fn feed(
    d: &mut Depacketizer,
    frames: &[(Encoded, Vec<Vec<u8>>)],
    keep: impl Fn(usize, usize, usize) -> bool,
) -> Vec<u32> {
    let mut out = Vec::new();
    for (f, (_, packets)) in frames.iter().enumerate() {
        for (p, bytes) in packets.iter().enumerate() {
            if keep(f, p, packets.len()) {
                let r = RtpPacket::parse(bytes).unwrap();
                if let Some(au) = d.push(r.seq, r.timestamp, r.marker, r.payload) {
                    let (want, _) = frames
                        .iter()
                        .find(|(e, _)| e.timestamp == au.rtp_timestamp)
                        .unwrap();
                    assert_eq!(au.data, want.annex_b);
                    out.push(want.index);
                }
            }
        }
    }
    out
}

#[test]
fn any_lost_packet_withholds_frames_until_a_keyframe() {
    for codec in CODECS {
        let frames = stream(codec, 6, &[0, 4]);
        // Every single packet of frame 2, first and marker included.
        for lost in 0..frames[2].1.len() {
            let mut d = Depacketizer::new(codec);
            let out = feed(&mut d, &frames, |f, p, _| (f, p) != (2, lost));
            assert_eq!(out, [0, 1, 4, 5], "{codec:?} lost packet {lost}");
            assert!(!d.needs_keyframe());
        }
        // Every single packet of the first keyframe: nothing until the next.
        for lost in 0..frames[0].1.len() {
            let mut d = Depacketizer::new(codec);
            let out = feed(&mut d, &frames, |f, p, _| (f, p) != (0, lost));
            assert_eq!(out, [4, 5], "{codec:?} lost packet {lost}");
        }
        // A whole frame.
        let mut d = Depacketizer::new(codec);
        assert_eq!(feed(&mut d, &frames, |f, _, _| f != 1), [0, 4, 5]);
    }
}

#[test]
fn joining_mid_stream_waits_for_a_keyframe() {
    for codec in CODECS {
        let frames = stream(codec, 5, &[3]);
        let mut d = Depacketizer::new(codec);
        assert!(d.needs_keyframe());
        assert_eq!(feed(&mut d, &frames, |_, _, _| true), [3, 4]);
    }
}

#[test]
fn a_frame_cut_short_by_the_sender_is_dropped() {
    for codec in CODECS {
        let mut frames = stream(codec, 5, &[0, 3]);
        // Lose the marker packet of frame 1 and close up the numbering.
        let mut seq = u16::from_be_bytes([frames[0].1[0][2], frames[0].1[0][3]]);
        frames[1].1.pop();
        for (_, packets) in &mut frames {
            for p in packets {
                p[2..4].copy_from_slice(&seq.to_be_bytes());
                seq = seq.wrapping_add(1);
            }
        }
        let mut d = Depacketizer::new(codec);
        assert_eq!(feed(&mut d, &frames, |_, _, _| true), [0, 3, 4]);
    }
}

#[test]
fn duplicates_and_stale_packets_are_ignored() {
    let frames = stream(VideoCodec::H264, 3, &[0]);
    let mut d = Depacketizer::new(VideoCodec::H264);
    let mut out = 0;
    let mut seen: Vec<&Vec<u8>> = Vec::new();
    for bytes in frames.iter().flat_map(|(_, p)| p) {
        seen.push(bytes);
        for again in [bytes, seen[seen.len() / 2]] {
            let r = RtpPacket::parse(again).unwrap();
            out += usize::from(d.push(r.seq, r.timestamp, r.marker, r.payload).is_some());
        }
    }
    assert_eq!(out, 3);
    assert!(!d.needs_keyframe());
    d.request_keyframe();
    assert!(d.needs_keyframe());
}

#[test]
fn keyframes_without_parameter_sets_need_an_unbroken_stream() {
    // IDR frames with the parameter sets sent only once.
    let idr = |seq: u16, ts: u32| (seq, ts, vec![0x65, 0x88, 1]);
    let sps = (1u16, 0u32, vec![0x67, 1, 2]);
    let pps = (2u16, 0u32, vec![0x68, 3]);
    let push = |d: &mut Depacketizer, (seq, ts, payload): &(u16, u32, Vec<u8>)| {
        let marker = payload[0] & 0x1F == 5 || payload[0] == 0x41;
        d.push(*seq, *ts, marker, payload).is_some()
    };
    let mut d = Depacketizer::new(VideoCodec::H264);
    assert!(!push(&mut d, &sps));
    assert!(!push(&mut d, &pps));
    assert!(push(&mut d, &idr(3, 0)));
    // A decoder error: the next IDR follows on without loss and is accepted.
    d.request_keyframe();
    assert!(!push(&mut d, &(4, 1, vec![0x41, 0x80])));
    assert!(push(&mut d, &idr(5, 2)));
    // After a gap, one without parameter sets might be missing new ones.
    assert!(!push(&mut d, &idr(7, 3)));
    assert!(d.needs_keyframe());
    assert!(push(&mut d, &idr(8, 4)));
}

#[test]
fn padding_packets_do_not_disturb_the_stream() {
    let mut d = Depacketizer::new(VideoCodec::H264);
    assert_eq!(d.push(1, 0, false, &[0x67, 1]), None);
    assert_eq!(d.push(2, 0, false, &[0x68, 1]), None);
    assert!(d.is_assembling());
    assert_eq!(d.push(3, 0, false, &[]), None);
    assert!(d.push(4, 0, true, &[0x65, 0x80]).is_some());
    assert_eq!(d.push(5, 0, false, &[]), None);
    assert!(d.push(6, 1, true, &[0x41, 0x80]).is_some());
}

#[test]
fn a_frame_stalled_mid_way_asks_for_a_keyframe() {
    let frames = stream(VideoCodec::H264, 2, &[0]);
    let mut receiver = VideoReceiver::new(VideoReceiverConfig::new(VideoCodec::H264, PT));
    let tail = frames[1].1.len() - 1;
    for bytes in frames[0].1.iter().chain(&frames[1].1[..tail]) {
        receiver.handle_rtp(&RtpPacket::parse(bytes).unwrap(), 1000);
    }
    assert!(receiver.next_frame().is_some());
    assert!(receiver.poll(2000).is_empty());
    assert_eq!(receiver.next_timeout_us(), Some(301_000));
    let fb = receiver.poll(301_000);
    assert!(fb.request_keyframe && fb.nacks.is_empty());
    assert!(!receiver.poll(302_000).request_keyframe); // rate limited
    assert!(receiver.poll(651_000).request_keyframe);
    // The tail turning up after all still completes the frame.
    receiver.handle_rtp(&RtpPacket::parse(&frames[1].1[tail]).unwrap(), 700_000);
    assert!(receiver.next_frame().is_some());
    assert!(receiver.poll(2_000_000).is_empty());
}

#[test]
fn receiver_ignores_other_streams_and_reads_playout_delay() {
    let mut config = VideoReceiverConfig::new(VideoCodec::H264, PT);
    config.ssrc = Some(SSRC);
    config.rtx_payload_type = Some(RTX_PT);
    config.playout_delay_ext_id = Some(5);
    let mut receiver = VideoReceiver::new(config);
    let mut packets = Vec::new();
    let mut other = RtpSender::new(SSRC + 1, PT, 1180);
    other
        .packetize_audio(&[1, 2, 3], 0, 0, &mut packets)
        .unwrap();
    let mut audio = RtpSender::new(SSRC, 111, 1200);
    audio
        .packetize_audio(&[1, 2, 3], 0, 0, &mut packets)
        .unwrap();
    for bytes in &packets {
        assert!(!receiver.handle_rtp(&RtpPacket::parse(bytes).unwrap(), 0));
    }
    assert_eq!(receiver.report_block(0), None);
    assert!(receiver.poll(0).is_empty());

    let mut sender = RtpSender::new(SSRC, PT, 1180);
    sender.set_playout_delay_extension(5);
    sender.set_playout_delay_bounds(1, 20);
    packets.clear();
    let data = [0, 0, 1, 0x41, 0x80];
    sender
        .packetize(
            &VideoFrame {
                data: &data,
                ..Default::default()
            },
            0,
            &mut packets,
        )
        .unwrap();
    assert!(receiver.handle_rtp(&RtpPacket::parse(&packets[0]).unwrap(), 0));
    let delay = receiver.playout_delay().unwrap();
    assert_eq!((delay.min_10ms, delay.max_10ms), (1, 20));
    // A P frame first: a keyframe is wanted right away.
    assert!(receiver.poll(0).request_keyframe);
}

#[test]
fn audio_packets() {
    let mut sender = RtpSender::new(5, 111, 1200);
    let mut packets = Vec::new();
    sender
        .packetize_audio(&[9; 100], 960, 1, &mut packets)
        .unwrap();
    sender
        .packetize_audio(&[8; 80], 1920, 21, &mut packets)
        .unwrap();
    assert!(sender.packetize_audio(&[], 0, 0, &mut packets).is_err());
    assert!(
        sender
            .packetize_audio(&[0; 1201], 0, 0, &mut packets)
            .is_err()
    );
    let first = RtpPacket::parse(&packets[0]).unwrap();
    let second = RtpPacket::parse(&packets[1]).unwrap();
    assert_eq!((first.marker, second.marker), (true, false));
    assert_eq!((first.seq, second.seq, second.timestamp), (1, 2, 1920));
    assert_eq!((first.ssrc, first.payload_type), (5, 111));
    assert_eq!(second.payload, [8; 80]);
    assert_eq!((sender.packets_sent(), sender.octets_sent()), (2, 180));
}

#[test]
fn rtx_unwraps_to_the_original() {
    let mut sender = RtpSender::new(SSRC, PT, 1180);
    sender.set_transport_cc_extension(3);
    let data = [0, 0, 1, 0x41, 0x80, 7, 7];
    let mut packets = Vec::new();
    sender
        .packetize(
            &VideoFrame {
                data: &data,
                rtp_timestamp: 77,
                ..Default::default()
            },
            0,
            &mut packets,
        )
        .unwrap();
    let original = RtpPacket::parse(&packets[0]).unwrap();
    let mut rtx = [0u8; 64];
    let offset = sender.transport_cc_offset().unwrap();
    let len = build_rtx_packet(
        &packets[0],
        original.header_len,
        RTX_PT,
        RTX_SSRC,
        500,
        Some((offset, 0xBEEF)),
        &mut rtx,
    )
    .unwrap();
    let wrapped = RtpPacket::parse(&rtx[..len]).unwrap();
    assert_eq!(wrapped.transport_sequence_number(3), Some(0xBEEF));
    assert_eq!((wrapped.seq, wrapped.ssrc), (500, RTX_SSRC));
    let back = wrapped.unwrap_rtx(SSRC, PT).unwrap();
    assert_eq!(
        (back.seq, back.ssrc, back.payload_type, back.marker),
        (original.seq, SSRC, PT, true)
    );
    assert_eq!(back.timestamp, 77);
    assert_eq!(back.payload, original.payload);
}

#[test]
fn header_parsing() {
    // Two CSRCs, a two-byte extension with padding between elements, and RTP
    // padding.
    let packet = [
        0xB2, 0xE0, 0x12, 0x34, 0, 0, 0, 9, 0, 0, 0, 7, // header
        0, 0, 0, 1, 0, 0, 0, 2, // CSRC
        0x10, 0x00, 0, 3, 5, 3, 0x12, 0x3a, 0xbc, 0, 20, 0, 6, 2, 0xAB, 0xCD, // ext
        1, 2, 3, 0, 0, 3, // payload and padding
    ];
    let p = RtpPacket::parse(&packet).unwrap();
    assert_eq!(
        (p.marker, p.payload_type, p.seq, p.csrc_count, p.header_len),
        (true, 96, 0x1234, 2, 36)
    );
    assert_eq!(p.payload, [1, 2, 3]);
    let ids: Vec<_> = p.extensions().map(|(id, v)| (id, v.len())).collect();
    assert_eq!(ids, [(5, 3), (20, 0), (6, 2)]);
    let delay = p.playout_delay(5).unwrap();
    assert_eq!((delay.min_10ms, delay.max_10ms), (0x123, 0xabc));
    assert_eq!(p.transport_sequence_number(6), Some(0xABCD));
    assert_eq!(p.extension(9), None);

    // The reserved one-byte id 15 ends the list.
    let packet = [
        0x90, 96, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xBE, 0xDE, 0, 2, 0x10, 0xAA, 0xF0, 0, 0x20, 1, 0,
        0,
    ];
    let p = RtpPacket::parse(&packet).unwrap();
    assert_eq!(p.extensions().collect::<Vec<_>>(), [(1, &[0xAAu8][..])]);

    // Wrong version, truncations and bad padding.
    assert_eq!(RtpPacket::parse(&[0x40; 20]), None);
    assert_eq!(RtpPacket::parse(&packet[..11]), None);
    assert_eq!(RtpPacket::parse(&packet[..17]), None);
    let mut bad = [0xA0, 96, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 5];
    assert_eq!(RtpPacket::parse(&bad), None);
    bad[12] = 0;
    assert_eq!(RtpPacket::parse(&bad), None);
    bad[12] = 1;
    assert_eq!(RtpPacket::parse(&bad).unwrap().payload, [0u8; 0]);
}

#[test]
fn annex_b_splitting() {
    let data = [9, 0, 0, 0, 1, 1, 2, 0, 0, 1, 0, 0, 1, 3, 0, 0];
    let nals: Vec<_> = nal_units(&data, NalFormat::AnnexB).collect();
    assert_eq!(nals, [&[1u8, 2][..], &[3, 0, 0]]);
}

#[test]
fn receiver_report_round_trip_measures_rtt() {
    let mut host = RtpSender::new(SSRC, PT, 1180);
    let unix = 1_700_000_000_000_000u64;
    let mut sr = [0u8; 28];
    host.build_sender_report(90_000, unix, 0, &mut sr).unwrap();

    let mut stats = ReceptionStats::new(90_000);
    let mut packets = Vec::new();
    for i in 0..10u32 {
        host.packetize_audio(&[1], i * 3000, 0, &mut packets)
            .unwrap();
    }
    for (i, bytes) in packets.iter().enumerate() {
        if i != 3 && i != 4 {
            let p = RtpPacket::parse(bytes).unwrap();
            stats.on_packet(p.seq, p.timestamp, 33_333 * i as u64);
        }
    }
    let reports: Vec<_> = rtcp::sender_reports(&sr).collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].ssrc, SSRC);
    stats.on_sender_report(&reports[0], 1_000_000);
    // Held for 500 ms, on a path of 40 ms round trip.
    let block = stats.report_block(SSRC, 1_500_000).unwrap();
    assert_eq!((block.cumulative_lost, block.fraction_lost), (2, 51));
    assert_eq!(block.highest_seq, 10);
    assert_eq!(block.dlsr, 32768);
    assert!(block.jitter < 5);

    let mut buf = [0u8; 128];
    let len = rtcp::build_receiver_report(9, &[block], &mut buf).unwrap();
    assert_eq!(len, 32);
    let mut fir = FirState::default();
    let ev = rtcp::parse_compound(&buf[..len], SSRC, unix + 540_000, &mut fir);
    assert!(ev.got_rr);
    let rtt = ev.rtt_ms.unwrap();
    assert!((rtt - 40.0).abs() < 0.1, "{rtt}");

    // Nothing new: an empty interval.
    let block = stats.report_block(SSRC, 2_000_000).unwrap();
    assert_eq!((block.cumulative_lost, block.fraction_lost), (2, 0));
}

#[test]
fn statistics_count_sequence_cycles_and_jitter() {
    let mut stats = ReceptionStats::new(90_000);
    assert_eq!(stats.report_block(1, 0), None);
    for i in 0..70_000u64 {
        // Every other packet arrives 10 ms (900 ticks) late.
        let arrival = i * 10_000 + (i % 2) * 10_000;
        stats.on_packet(i as u16, (i * 900) as u32, arrival);
    }
    let block = stats.report_block(1, 0).unwrap();
    assert_eq!(block.highest_seq, 69_999);
    assert_eq!(block.cumulative_lost, 0);
    assert!((890..=900).contains(&block.jitter), "{}", block.jitter);
    assert_eq!((block.lsr, block.dlsr), (0, 0));
}

#[test]
fn nacks_round_trip() {
    let mut rng = Rng::new(42);
    let mut fir = FirState::default();
    for _ in 0..5000 {
        let mut seq = rng.below(65536) as u16;
        let seqs: Vec<u16> = (0..1 + rng.below(80))
            .map(|_| {
                let span = if rng.chance(10) { 200 } else { 4 };
                seq = seq.wrapping_add(1 + rng.below(span) as u16);
                seq
            })
            .collect();
        let mut buf = [0u8; 12 + 80 * 4];
        let len = rtcp::build_nack(9, SSRC, &seqs, &mut buf).unwrap();
        let ev = rtcp::parse_compound(&buf[..len], SSRC, 0, &mut fir);
        assert!(ev.got_nack);
        assert_eq!(ev.nack_seqs, seqs);
    }
    let mut buf = [0u8; 16];
    assert_eq!(rtcp::build_nack(9, SSRC, &[], &mut buf), None);
    assert_eq!(rtcp::build_nack(9, SSRC, &[1, 100], &mut buf), None);
}

#[test]
fn keyframe_requests_round_trip_in_a_compound() {
    let mut fir = FirState::default();
    let mut buf = [0u8; 256];
    let block = ReportBlock {
        ssrc: SSRC,
        cumulative_lost: -5,
        ..Default::default()
    };
    let mut len = rtcp::build_receiver_report(9, &[block], &mut buf).unwrap();
    assert_eq!(buf[13..16], [0xFF, 0xFF, 0xFB]);
    len += rtcp::build_nack(9, SSRC, &[7], &mut buf[len..]).unwrap();
    len += rtcp::build_pli(9, SSRC, &mut buf[len..]).unwrap();
    len += rtcp::build_fir(9, SSRC, 0, &mut buf[len..]).unwrap();
    let ev = rtcp::parse_compound(&buf[..len], SSRC, 0, &mut fir);
    assert!(ev.got_rr && ev.got_nack && ev.got_pli && ev.got_fir);
    assert_eq!((ev.nack_seqs, ev.rtt_ms), (vec![7], None));
    // Same command repeated, then a new one.
    assert!(!rtcp::parse_compound(&buf[..len], SSRC, 0, &mut fir).got_fir);
    let len = rtcp::build_fir(9, SSRC, 1, &mut buf).unwrap();
    assert!(rtcp::parse_compound(&buf[..len], SSRC, 0, &mut fir).got_fir);
    assert!(!rtcp::parse_compound(&buf[..len], SSRC + 1, 0, &mut fir).got_fir);
    assert_eq!(rtcp::build_pli(9, SSRC, &mut buf[..11]), None);
}
