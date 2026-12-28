//! Differential tests against the C engine. Each scenario family is generated
//! from a seeded PRNG, exactly as in `golden_harness.c`, and everything observable
//! is serialized and hashed. `golden_digests.rs` holds the C results.

use super::Rng;
use super::golden_digests::*;
use crate::VideoCodec;
use crate::rtp::build_rtx_packet;
use crate::rtp::media_clock::{AudioClock, AudioRtpClock, VideoClock};
use crate::rtp::rtcp::{self, FirState};
use crate::rtp::{NalFormat, PathState, PlayoutDelayPolicy, RtpSender, VideoFrame};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(FNV_OFFSET, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(FNV_PRIME)
    })
}

fn put(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn check(family: &str, expected: &[u64], per_block: u64, run: impl Fn(u64, &mut Vec<u8>)) {
    let mut out = Vec::new();
    for (block, &want) in expected.iter().enumerate() {
        let first = block as u64 * per_block + 1;
        let mut hash = FNV_OFFSET;
        for seed in first..first + per_block {
            out.clear();
            run(seed, &mut out);
            hash = (hash ^ fnv(&out)).wrapping_mul(FNV_PRIME);
        }
        assert_eq!(
            hash,
            want,
            "{family} differs from C in seeds {first}..{}",
            first + per_block
        );
    }
}

fn frame_byte(rng: &mut Rng) -> u8 {
    match rng.below(8) {
        0 => 0,
        1 => 1,
        _ => rng.below(256) as u8,
    }
}

/// Sizes on and around the packetizer's decision points.
#[derive(Clone, Copy)]
struct Boundary {
    h265: bool,
    max: u32,
}

impl Boundary {
    fn len(self, rng: &mut Rng) -> u32 {
        let k = 1 + rng.below(3);
        let r = if rng.below(2) != 0 {
            self.max
        } else if self.h265 {
            k * (self.max - 3) + 2
        } else {
            k * (self.max - 2) + 1
        };
        r + rng.below(3) - 1
    }

    /// Parameter sets whose aggregate is about `max` bytes.
    fn sets(self, rng: &mut Rng) -> [Vec<u8>; 3] {
        let total = self.max + rng.below(3) - 1;
        let (v, s, p) = if self.h265 {
            let sum = total - 8;
            let v = 2 + rng.below(sum / 3);
            let s = 2 + rng.below(sum / 3);
            (v, s, sum - v - s)
        } else {
            let sum = total - 5;
            let s = 2 + rng.below(sum - 3);
            (2, s, sum - s)
        };
        [v, s, p].map(|len| (0..len).map(|_| rng.below(256) as u8).collect())
    }
}

fn gen_frame(rng: &mut Rng, avcc: bool, boundary: Option<Boundary>) -> Vec<u8> {
    let mut f = Vec::new();
    let nals = if rng.below(12) == 0 {
        0
    } else {
        1 + rng.below(5)
    };
    if !avcc && rng.below(8) == 0 {
        for _ in 0..1 + rng.below(5) {
            f.push(frame_byte(rng));
        }
    }
    for _ in 0..nals {
        let mut len = if rng.below(3) == 0 {
            200 + rng.below(3000)
        } else {
            1 + rng.below(40)
        };
        if let Some(b) = boundary
            && rng.below(2) != 0
        {
            len = b.len(rng);
        }
        if avcc {
            let mut coded = len;
            if rng.below(20) == 0 {
                coded = if rng.below(2) != 0 {
                    0
                } else {
                    len + 1 + rng.below(5000)
                };
            }
            f.extend_from_slice(&coded.to_be_bytes());
        } else {
            if rng.below(2) != 0 {
                f.push(0);
            }
            f.extend_from_slice(&[0, 0, 1]);
        }
        for _ in 0..len {
            f.push(frame_byte(rng));
        }
    }
    if nals == 0 {
        for _ in 0..1 + rng.below(6) {
            f.push((2 + rng.below(250)) as u8);
        }
    }
    if avcc && rng.below(10) == 0 {
        for _ in 0..1 + rng.below(3) {
            f.push(frame_byte(rng));
        }
    }
    f
}

fn gen_set(rng: &mut Rng) -> Vec<u8> {
    let len = match rng.below(10) {
        0 => 0,
        1 => 1,
        2 => 300 + rng.below(700),
        _ => 2 + rng.below(30),
    };
    (0..len).map(|_| rng.below(256) as u8).collect()
}

fn packetizer(seed: u64, out: &mut Vec<u8>) {
    let rng = &mut Rng::new(seed);
    let h265 = rng.below(2) != 0;
    let avcc = rng.below(2) != 0;
    let pays = [0u16, 256, 257, 300, 500, 1180, 1200];
    let pi = rng.below(8);
    let max_payload = if pi == 7 {
        (257 + rng.below(1000)) as u16
    } else {
        pays[pi as usize]
    };
    let pt = rng.below(128) as u8;
    let ssrc = rng.next() as u32;
    let mut s = RtpSender::new(ssrc, pt, max_payload);
    s.seq = if rng.below(4) == 0 {
        (65530 + rng.below(6)) as u16
    } else {
        rng.below(65536) as u16
    };
    let pd = rng.below(17) as u8;
    let cc = rng.below(17) as u8;
    s.set_playout_delay_extension(pd);
    s.set_transport_cc_extension(cc);
    if rng.below(2) != 0 {
        let min = rng.below(8192);
        let max = rng.below(8192);
        s.set_playout_delay_bounds(min, max);
    }
    if rng.below(2) != 0 {
        s.update_playout_delay(f64::from(rng.below(300)) / 10.0 - 1.0);
    }

    let boundary = (rng.below(4) == 0).then(|| Boundary {
        h265,
        max: s.effective_max_payload() as u32,
    });
    let data = gen_frame(rng, avcc, boundary);
    let mut keyframe = rng.below(2) != 0;
    let mut vps = gen_set(rng);
    let mut sps = gen_set(rng);
    let mut pps = gen_set(rng);
    if let Some(b) = boundary
        && rng.below(2) != 0
    {
        [vps, sps, pps] = b.sets(rng);
        keyframe = true;
    }
    let rtp_timestamp = rng.next() as u32;
    let frame = VideoFrame {
        codec: if h265 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        },
        data: &data,
        format: if avcc {
            NalFormat::LengthPrefixed
        } else {
            NalFormat::AnnexB
        },
        rtp_timestamp,
        keyframe,
        vps: &vps,
        sps: &sps,
        pps: &pps,
    };

    put(out, u64::from(s.packet_count(&frame)));
    put(out, s.header_len() as u64);
    put(out, s.transport_cc_offset().unwrap_or(0) as u64);
    put(out, s.effective_max_payload() as u64);
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let count = s.packetize(&frame, 0, &mut packets).expect("packetize");
    assert_eq!(count, packets.len());
    for p in &packets {
        put(out, p.len() as u64);
        out.extend_from_slice(p);
    }
    put(out, count as u64);
    put(out, u64::from(s.packets_sent()));
    put(out, u64::from(s.octets_sent()));
    put(out, u64::from(s.next_seq()));
    put(out, u64::from(s.last_rtp_timestamp()));

    if let Some(first) = packets.first() {
        let header_len = s.header_len();
        let rtx_pt = rng.below(256) as u8;
        let rtx_ssrc = rng.next() as u32;
        let rtx_seq = rng.below(65536) as u16;
        let offset = if rng.below(3) == 0 {
            rng.below(32) as usize
        } else {
            s.transport_cc_offset().unwrap_or(0)
        };
        let twcc_seq = rng.below(65536) as u16;
        let mut rtx = vec![0u8; 70000];
        let n = build_rtx_packet(
            first,
            header_len,
            rtx_pt,
            rtx_ssrc,
            rtx_seq,
            Some((offset, twcc_seq)),
            &mut rtx,
        )
        .expect("rtx");
        put(out, n as u64);
        out.extend_from_slice(&rtx[..n]);
    }

    s.last_rtp_ms = if rng.below(3) == 0 {
        0
    } else {
        u64::from(1000 + rng.below(100_000))
    };
    s.clock_ms = if rng.below(2) != 0 {
        0
    } else {
        u64::from(1000 + rng.below(100_000))
    };
    s.clock_rtp_ts = rng.next() as u32;
    let unix_us = rng.next() % 4_000_000_000_000_000;
    let now_ms = u64::from(1000 + rng.below(100_000));
    let rate = if rng.below(2) != 0 { 90_000 } else { 48_000 };
    let mut sr = [0u8; 28];
    let n = s
        .build_sender_report(rate, unix_us, now_ms, &mut sr)
        .expect("sr");
    put(out, n as u64);
    out.extend_from_slice(&sr);
}

const LOCAL_SSRC: u32 = 0xCAFE_BABE;

fn gen_rtcp(rng: &mut Rng, now_us: u64) -> Vec<u8> {
    let mut p: Vec<u8> = Vec::new();
    for _ in 0..1 + rng.below(4) {
        let pts = [200u8, 201, 202, 204, 205, 205, 206, 206];
        let pt = pts[rng.below(8) as usize];
        let fmts = [0u8, 1, 1, 1, 2, 3, 4, 4, 15, 15, 31];
        let fmt = fmts[rng.below(11) as usize];
        let words = if rng.below(5) == 0 {
            rng.below(90)
        } else {
            rng.below(14)
        };
        let bytes = (words as usize + 1) * 4;
        let version = if rng.below(30) == 0 {
            rng.below(4) as u8
        } else {
            2
        };
        let n = p.len();
        p.resize(n + bytes, 0);
        p[n] = (version << 6) | fmt;
        p[n + 1] = pt;
        p[n + 2..n + 4].copy_from_slice(&(words as u16).to_be_bytes());
        for i in (4..bytes).step_by(4) {
            let mut v = if rng.below(2) != 0 {
                LOCAL_SSRC
            } else {
                rng.next() as u32
            };
            if rng.below(6) == 0 {
                v = rng.below(4);
            }
            p[n + i..n + i + 4].copy_from_slice(&v.to_be_bytes());
        }
        if pt == 201 && bytes >= 32 && rng.below(2) != 0 {
            let sec = now_us / 1_000_000 + 2_208_988_800;
            let usec = now_us % 1_000_000;
            let mid = (((sec & 0xFFFF) << 16) | (((usec << 16) / 1_000_000) & 0xFFFF)) as u32;
            let dlsr = if rng.below(3) == 0 {
                0
            } else {
                rng.below(200_000)
            };
            let mut rtt = if rng.below(5) == 0 {
                0
            } else {
                rng.below(100_000)
            };
            if rng.below(8) == 0 {
                rtt = 0u32.wrapping_sub(rtt);
            }
            if rng.below(8) == 0 {
                rtt = rng.below(4);
            }
            let lsr = mid.wrapping_sub(dlsr).wrapping_sub(rtt);
            p[n + 8..n + 12].copy_from_slice(&LOCAL_SSRC.to_be_bytes());
            p[n + 24..n + 28].copy_from_slice(&lsr.to_be_bytes());
            p[n + 28..n + 32].copy_from_slice(&dlsr.to_be_bytes());
        }
    }
    if rng.below(5) == 0 {
        let cut = rng.below(p.len().min(12) as u32) as usize;
        p.truncate(p.len() - cut);
    }
    if rng.below(8) == 0 && !p.is_empty() {
        let at = rng.below(p.len() as u32) as usize;
        p[at] = rng.below(256) as u8;
    }
    p
}

fn rtcp_events(seed: u64, out: &mut Vec<u8>) {
    let rng = &mut Rng::new(seed);
    let mut fir = FirState::default();
    for _ in 0..8 {
        let now_us = rng.next() % 4_000_000_000_000_000;
        let pkt = gen_rtcp(rng, now_us);
        let ev = rtcp::parse_compound(&pkt, LOCAL_SSRC, now_us, &mut fir);
        put(
            out,
            u64::from(ev.got_rr)
                | u64::from(ev.got_pli) << 1
                | u64::from(ev.got_fir) << 2
                | u64::from(ev.got_nack) << 3
                | u64::from(ev.transport_cc.is_some()) << 4,
        );
        put(out, ev.rtt_ms.map_or(0, f64::to_bits));
        put(out, ev.nack_seqs.len() as u64);
        for &seq in &ev.nack_seqs {
            put(out, u64::from(seq));
        }
        put(
            out,
            ev.transport_cc
                .map_or(0, |t| (t.as_ptr() as usize - pkt.as_ptr() as usize) as u64),
        );
        put(out, ev.transport_cc.map_or(0, |t| t.len() as u64));
    }
}

fn media_clock(seed: u64, out: &mut Vec<u8>) {
    let rng = &mut Rng::new(seed);
    let mut audio = AudioClock::default();
    let mut last_sent: Option<i64> = None;
    let mut rtp = AudioRtpClock::default();
    let mut video = VideoClock::default();
    let mut pts_base = i64::from(rng.below(1_000_000));
    let mut ts_base = rng.next() as u32;
    let mut vpts = u64::from(rng.below(1000));
    for _ in 0..200 {
        pts_base += i64::from(rng.below(30_000));
        if rng.below(10) == 0 {
            pts_base += i64::from(rng.below(400_000)) - 200_000;
        }
        let has = rng.below(8) != 0;
        let disc = rng.below(30) == 0;
        let frames = 1 + rng.below(960);
        let reset = audio.sync(pts_base, has, last_sent, 48_000, 960, disc);
        let pts = audio.take(u64::from(frames), 48_000);
        put(out, u64::from(reset));
        put(out, pts as u64);
        if rng.below(3) == 0 {
            last_sent = Some(pts);
        }

        ts_base = ts_base.wrapping_add(rng.below(1500));
        if rng.below(10) == 0 {
            ts_base = ts_base.wrapping_add(rng.below(20_000).wrapping_sub(10_000));
        }
        let rhas = rng.below(8) != 0;
        let rdisc = rng.below(30) == 0;
        let accum = rng.below(960);
        let rreset = rtp.sync(ts_base, rhas, accum, 960, rdisc);
        put(out, u64::from(rreset));
        if rng.below(2) == 0 {
            put(out, u64::from(rtp.commit(960)));
        }
        // The next timestamp, read without advancing the clock.
        let mut peek = rtp;
        put(out, u64::from(peek.commit(960)));

        if rng.below(4) != 0 {
            vpts += u64::from(rng.below(40_000));
        }
        let input = if rng.below(20) == 0 { vpts / 2 } else { vpts };
        put(out, video.next_pts_us(input));
    }
}

fn playout(seed: u64, out: &mut Vec<u8>) {
    let rng = &mut Rng::new(seed);
    let ages: [u64; 8] = [
        0, 500_000, 1_500_000, 2_500_000, 5_000_000, 9_000_000, 12_000_000, 30_000_000,
    ];
    let rtts = [
        0.0, 1.5, 2.9, 3.0, 14.0, 15.0, 17.0, 19.9, 20.0, 45.0, 140.0, 400.0,
    ];
    let qds = [-3.0, 0.0, 4.5, 19.0, 20.0, 34.0, 35.0, 80.0];
    let mut sender = RtpSender::new(1, 96, 1180);
    let mut policy = PlayoutDelayPolicy::default();
    let now: u64 = 1_000_000_000_000;
    for _ in 0..24 {
        let queue_delay_ms = qds[rng.below(8) as usize];
        let overuse = rng.below(10) == 0;
        let loss_rate = if rng.below(10) == 0 { 0.05 } else { 0.001 };
        let had_overuse = rng.below(6) == 0;
        let dec = rng.below(9) as usize;
        let path = PathState {
            queue_delay_ms,
            overuse,
            loss_rate,
            had_overuse,
            last_decrease_us: if dec == 8 {
                0
            } else {
                (now - ages[dec] - 1000) as i64
            },
        };
        let audio = rng.below(2) == 0;
        let aa = rng.below(12) as usize;
        if aa < 8 {
            policy.last_audio_send_us = now - ages[aa];
        }
        let ia = rng.below(16) as usize;
        if ia < 8 {
            policy.last_impairment_us = now - ages[ia];
        } else if ia == 8 {
            policy.last_impairment_us = 0;
        }
        let rtt = rtts[rng.below(12) as usize];
        policy.update(&mut sender, &path, audio, rtt, now);
        let (min, max) = sender.playout_delay_bounds();
        put(out, u64::from(min) << 12 | u64::from(max));
        put(out, u64::from(policy.elevated));
        put(out, u64::from(policy.last_audio_send_us != 0));
        if policy.last_impairment_us != 0 {
            policy.last_impairment_us = now - 4_000_000;
        }
        if policy.last_audio_send_us != 0 {
            policy.last_audio_send_us = now - 1_000_000;
        }
    }
}

#[test]
fn packetizer_matches_c() {
    check("packetizer", &PACKETIZER, PACKETIZER_PER_BLOCK, packetizer);
}

#[test]
fn rtcp_parser_matches_c() {
    check("rtcp", &RTCP, RTCP_PER_BLOCK, rtcp_events);
}

#[test]
fn media_clock_matches_c() {
    check("clock", &CLOCK, CLOCK_PER_BLOCK, media_clock);
}

#[test]
fn playout_policy_matches_c() {
    check("playout", &PLAYOUT, PLAYOUT_PER_BLOCK, playout);
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// A few packets as the C engine emits them, readable.
#[test]
fn fixed_vectors_match_c() {
    let mut frame = vec![0, 0, 0, 1, 0x06, 0x05, 0, 0, 1, 0x65];
    frame.extend((0..500).map(|i| 2 + (i % 200) as u8));
    let mut s = RtpSender::new(0x1122_3344, 104, 257);
    s.set_playout_delay_extension(5);
    s.set_transport_cc_extension(3);
    s.set_playout_delay_bounds(0x123, 0xabc);
    let mut packets = Vec::new();
    s.packetize(
        &VideoFrame {
            data: &frame,
            rtp_timestamp: 0x0102_0304,
            keyframe: true,
            sps: &[0x67, 0x42, 0xc0, 0x1f],
            pps: &[0x28, 0xce, 0x3c, 0x80],
            ..Default::default()
        },
        0,
        &mut packets,
    )
    .unwrap();
    assert_eq!(packets.len(), 5);
    // STAP-A, a single NAL, then three FU-A fragments.
    assert_eq!(
        hex(&packets[0]),
        "906800010102030411223344bede000252123abc310000007800046742c01f000428ce3c80"
    );
    assert_eq!(
        hex(&packets[1]),
        "906800020102030411223344bede000252123abc310000000605"
    );
    assert!(
        hex(&packets[2]).starts_with("906800030102030411223344bede000252123abc310000007c850203")
    );
    assert!(
        hex(&packets[3]).starts_with("906800040102030411223344bede000252123abc310000007c052d2e")
    );
    assert_eq!(
        hex(&packets[4]),
        "90e800050102030411223344bede000252123abc310000007c4558595a5b5c5d5e5f606162636465"
    );

    let mut hevc = 400u32.to_be_bytes().to_vec();
    hevc.extend([19 << 1, 1]);
    hevc.extend((2..400).map(|i| (i % 251) as u8));
    let mut s = RtpSender::new(0xcafe_babe, 108, 300);
    let mut packets = Vec::new();
    s.packetize(
        &VideoFrame {
            codec: VideoCodec::H265,
            data: &hevc,
            format: NalFormat::LengthPrefixed,
            rtp_timestamp: 0x0a0b_0c0d,
            keyframe: true,
            vps: &[0x40, 0x01, 0x0c],
            sps: &[0x42, 0x01, 0x01],
            pps: &[0x44, 0x01, 0xc1],
        },
        0,
        &mut packets,
    )
    .unwrap();
    assert_eq!(packets.len(), 3);
    assert_eq!(
        hex(&packets[0]),
        "806c00010a0b0c0dcafebabe6001000340010c000342010100034401c1"
    );
    assert!(hex(&packets[1]).starts_with("806c00020a0b0c0dcafebabe620193020304"));
    assert!(hex(&packets[2]).starts_with("80ec00030a0b0c0dcafebabe620153303132"));

    s.last_rtp_ms = 10_000;
    let mut sr = [0u8; 28];
    s.build_sender_report(90_000, 1_700_000_000_123_456, 10_500, &mut sr)
        .unwrap();
    assert_eq!(
        hex(&sr),
        "80c80006cafebabee8fe6f801f9acffa0a0bbbd500000003000001a5"
    );
}
