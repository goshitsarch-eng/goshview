//! Nothing that parses network input may panic, whatever it is fed.

use super::Rng;
use crate::VideoCodec;
use crate::rtp::rtcp::{self, FirState};
use crate::rtp::{
    Depacketizer, JitterBuffer, JitterConfig, NalFormat, ReceptionStats, RtpPacket, RtpSender,
    VideoFrame, VideoReceiver, VideoReceiverConfig, build_rtx_packet, nal_units,
};

/// Random bytes, biased towards the values that steer the parsers.
fn junk(rng: &mut Rng, max: u32) -> Vec<u8> {
    let len = rng.below(max + 1) as usize;
    let mut data = rng.bytes(len);
    for b in &mut data {
        if rng.chance(30) {
            let interesting = [
                0, 1, 2, 4, 5, 7, 24, 28, 49, 0x60, 0x62, 0x7C, 0x80, 0x90, 0xB0, 0xBE, 0xC8, 0xC9,
                0xCD, 0xCE, 0xDE, 0xFF,
            ];
            *b = interesting[rng.below(interesting.len() as u32) as usize];
        }
    }
    data
}

#[test]
fn rtp_parser() {
    let mut rng = Rng::new(1);
    let mut parsed = 0;
    for _ in 0..200_000 {
        let mut data = junk(&mut rng, 80);
        if !data.is_empty() && rng.chance(70) {
            data[0] = 0x80 | (data[0] & 0x3F);
        }
        if data.len() > 20 && rng.chance(50) {
            // Plausible extension preamble.
            data[0] = 0x90;
            let profile = if rng.chance(50) {
                [0xBE, 0xDE]
            } else {
                [0x10, 0]
            };
            data[12..14].copy_from_slice(&profile);
            data[14] = 0;
            data[15] = rng.below(8) as u8;
        }
        let Some(p) = RtpPacket::parse(&data) else {
            continue;
        };
        parsed += 1;
        assert!(p.header_len + p.payload.len() <= data.len());
        assert!(p.extensions().count() <= data.len());
        for id in 0..=15 {
            let _ = (p.playout_delay(id), p.transport_sequence_number(id));
        }
        if let Some(original) = p.unwrap_rtx(1, 2) {
            assert_eq!(original.payload.len(), p.payload.len() - 2);
        }
    }
    assert!(parsed > 50_000);
}

#[test]
fn rtcp_parsers() {
    let mut rng = Rng::new(2);
    let mut fir = FirState::default();
    for _ in 0..200_000 {
        let mut data = junk(&mut rng, 120);
        if data.len() >= 4 && rng.chance(80) {
            data[0] = 0x80 | (data[0] & 0x1F);
            data[1] = 200 + rng.below(7) as u8;
            data[2] = 0;
            data[3] = rng.below(30) as u8;
        }
        let ssrc = if data.len() >= 12 {
            u32::from_be_bytes([data[8], data[9], data[10], data[11]])
        } else {
            0
        };
        let ev = rtcp::parse_compound(&data, ssrc, rng.next(), &mut fir);
        assert!(ev.nack_seqs.len() <= rtcp::MAX_NACK_SEQS);
        for sr in rtcp::sender_reports(&data) {
            let _ = sr.lsr();
        }
        assert!(
            rtcp::rtcp_packets(&data)
                .map(|p| p.data.len())
                .sum::<usize>()
                <= data.len()
        );
    }
}

#[test]
fn nal_splitting_and_packetizing() {
    let mut rng = Rng::new(3);
    for _ in 0..30_000 {
        let data = junk(&mut rng, 600);
        for format in [NalFormat::AnnexB, NalFormat::LengthPrefixed] {
            assert!(nal_units(&data, format).map(<[u8]>::len).sum::<usize>() <= data.len());
            let codec = if rng.chance(50) {
                VideoCodec::H264
            } else {
                VideoCodec::H265
            };
            let mut sender = RtpSender::new(1, 96, 257);
            let frame = VideoFrame {
                codec,
                data: &data,
                format,
                keyframe: rng.chance(50),
                vps: &data,
                sps: &data,
                pps: &data[..data.len() / 2],
                ..Default::default()
            };
            let mut packets = Vec::new();
            let result = sender.packetize(&frame, 0, &mut packets);
            assert_eq!(result.is_err(), data.is_empty());
        }
        let mut out = vec![0; data.len() + 2];
        let header_len = rng.below(700) as usize;
        let offset = if rng.chance(10) {
            usize::MAX
        } else {
            rng.below(700) as usize
        };
        build_rtx_packet(&data, header_len, 1, 2, 3, Some((offset, 4)), &mut out);
    }
}

#[test]
fn depacketizer() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let mut rng = Rng::new(4);
        let mut d = Depacketizer::new(codec);
        let mut seq = 0u16;
        let mut ts = 0;
        let mut frames = 0;
        for _ in 0..400_000 {
            seq = seq.wrapping_add(match rng.below(20) {
                0 => rng.below(65536) as u16,
                1 => 0,
                _ => 1,
            });
            ts += u32::from(rng.chance(30));
            let mut payload = junk(&mut rng, 40);
            if !payload.is_empty() && rng.chance(60) {
                // Steer into aggregation and fragmentation.
                payload[0] = match codec {
                    VideoCodec::H264 => {
                        [0x65, 0x67, 0x68, 0x41, 24, 28, 0x7C][rng.below(7) as usize]
                    }
                    VideoCodec::H265 => {
                        [0x26, 0x40, 0x42, 0x44, 0x02, 0x60, 0x62][rng.below(7) as usize]
                    }
                };
            }
            if let Some(au) = d.push(seq, ts, rng.chance(30), &payload) {
                assert!(au.data.starts_with(&[0, 0, 0, 1]));
                frames += 1;
            }
        }
        println!("{codec:?}: {frames} frames out of random payloads");
    }
}

#[test]
fn jitter_buffer_and_statistics() {
    for capacity in [16, 256, 2048] {
        let mut rng = Rng::new(5 + u64::from(capacity));
        let mut b = JitterBuffer::new(JitterConfig {
            capacity,
            ..JitterConfig::default()
        });
        let mut stats = ReceptionStats::new(90_000);
        let mut newest = 0u16;
        let mut now = 0u64;
        let mut last_released: Option<u16> = None;
        for _ in 0..100_000 {
            now += u64::from(rng.below(2_000));
            let seq = match rng.below(100) {
                0 => rng.below(65536) as u16,
                1..=10 => newest.wrapping_sub(rng.below(300) as u16),
                11..=15 => newest.wrapping_add(rng.below(3500) as u16),
                _ => {
                    newest = newest.wrapping_add(1 + u16::from(rng.chance(5)));
                    newest
                }
            };
            let rtx = rng.chance(5);
            let result = b.insert(seq, 0, false, &[1], rtx, now);
            stats.on_packet(seq, now as u32, now);
            if matches!(result, crate::rtp::Insert::Restarted) {
                last_released = None;
                newest = seq;
            }
            if rng.chance(20) {
                let poll = b.poll(now);
                assert!(poll.nacks.len() <= rtcp::MAX_NACK_SEQS);
                let _ = b.next_timeout_us();
            }
            if rng.chance(70) {
                while let Some(p) = b.pop() {
                    if let Some(last) = last_released {
                        // Forward only.
                        assert!(p.seq.wrapping_sub(last) as i16 > 0);
                    }
                    last_released = Some(p.seq);
                }
            }
            let _ = stats.report_block(1, now);
        }
    }
}

#[test]
fn receiver_under_mutated_traffic() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let mut rng = Rng::new(6);
        let mut config = VideoReceiverConfig::new(codec, 96);
        config.rtx_payload_type = Some(97);
        config.playout_delay_ext_id = Some(5);
        let mut receiver = VideoReceiver::new(config);
        let mut sender = RtpSender::new(7, 96, 300);
        sender.set_playout_delay_extension(5);
        let mut now = 0;
        for i in 0..3000u32 {
            let len = 1 + rng.below(2000) as usize;
            let mut data = vec![0, 0, 1];
            data.extend((0..len).map(|_| 1 + rng.below(255) as u8));
            data[3] = 0x41;
            let mut packets = Vec::new();
            sender
                .packetize(
                    &VideoFrame {
                        codec,
                        data: &data,
                        rtp_timestamp: i * 3000,
                        keyframe: i % 10 == 0,
                        vps: &[0x40, 1],
                        sps: &[0x67, 1],
                        pps: &[0x68, 1],
                        ..Default::default()
                    },
                    0,
                    &mut packets,
                )
                .unwrap();
            for mut p in packets {
                for _ in 0..rng.below(3) {
                    let at = rng.below(p.len() as u32) as usize;
                    p[at] = rng.next() as u8;
                }
                if rng.chance(5) {
                    p.truncate(rng.below(p.len() as u32) as usize);
                }
                if rng.chance(3) && p.len() > 1 {
                    p[1] = 97;
                }
                now += 500;
                if let Some(packet) = RtpPacket::parse(&p) {
                    receiver.handle_rtp(&packet, now);
                }
                if rng.chance(10) {
                    receiver.poll(now);
                    let _ = receiver.next_timeout_us();
                    let _ = receiver.report_block(now);
                }
                while receiver.next_frame().is_some() {}
            }
        }
    }
}
