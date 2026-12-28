//! Port of `tailrtc/tests/test_bwe.c`.

use std::collections::VecDeque;

use super::*;
use crate::wire::{wr_be16, wr_be32};

/// An RTCP transport-cc header; `finalize_twcc` fills in the length.
fn build_twcc_header(base_seq: u16, count: u16, ref_time_64ms: u32, fb_cnt: u8) -> Vec<u8> {
    let mut buf = vec![0u8; 20];
    buf[0] = 0x8F; // V=2, P=0, FMT=15
    buf[1] = 205; // PT=RTPFB
    wr_be32(&mut buf[4..], 0x1111_1111);
    wr_be32(&mut buf[8..], 0x2222_2222);
    wr_be16(&mut buf[12..], base_seq);
    wr_be16(&mut buf[14..], count);
    buf[16..19].copy_from_slice(&ref_time_64ms.to_be_bytes()[1..]);
    buf[19] = fb_cnt;
    buf
}

fn finalize_twcc(mut buf: Vec<u8>) -> Vec<u8> {
    buf.resize(buf.len().next_multiple_of(4), 0);
    let words = (buf.len() / 4 - 1) as u16;
    wr_be16(&mut buf[2..], words);
    buf
}

/// A run-length chunk of small deltas, one per packet.
fn build_twcc_rl_small(
    base_seq: u16,
    ref_time_64ms: u32,
    fb_cnt: u8,
    deltas_250us: &[u8],
) -> Vec<u8> {
    let count = deltas_250us.len() as u16;
    let mut buf = build_twcc_header(base_seq, count, ref_time_64ms, fb_cnt);
    let chunk: u16 = (1 << 13) | (count & 0x1FFF);
    buf.extend_from_slice(&chunk.to_be_bytes());
    buf.extend_from_slice(deltas_250us);
    finalize_twcc(buf)
}

/// The feedback for consecutive packets that arrived at `recv_us`, with each
/// delta clamped to what a small delta can express.
fn feedback(base_seq: u16, fb_cnt: &mut u8, recv_us: &[i64]) -> Vec<u8> {
    let ref_64ms = (recv_us[0] / 64_000) as u32;
    let mut prev = i64::from(ref_64ms) * 64_000;
    let deltas: Vec<u8> = recv_us
        .iter()
        .map(|&recv| {
            let d = ((recv - prev) / 250).clamp(0, 255);
            prev += d * 250;
            d as u8
        })
        .collect();
    let pkt = build_twcc_rl_small(base_seq, ref_64ms, *fb_cnt, &deltas);
    *fb_cnt = fb_cnt.wrapping_add(1);
    pkt
}

fn send(bwe: &mut BandwidthEstimator, seq: &mut u16, send_us: i64, size: u16) {
    bwe.on_packet_sent(*seq, send_us, size);
    *seq = seq.wrapping_add(1);
}

fn reported(bwe: &BandwidthEstimator, seq: u16) -> Report {
    bwe.sent_ring[usize::from(seq) & PKT_MASK].reported
}

#[test]
fn twcc_malformed_and_truncated() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    let untouched = bwe.clone();
    let mut reject = |pkt: &[u8], error| {
        assert_eq!(bwe.on_twcc_feedback(pkt, 1000), Err(error));
    };

    reject(&[], FeedbackError::TooShort);
    let mut short_pkt = [0u8; 16];
    short_pkt[..4].copy_from_slice(&[0x8F, 205, 0, 3]);
    reject(&short_pkt, FeedbackError::TooShort);

    let mut wrong_fmt = [0u8; 24];
    wrong_fmt[0] = 0x81;
    wrong_fmt[1] = 205;
    reject(&wrong_fmt, FeedbackError::NotTransportFeedback);

    let mut zero_cnt = [0u8; 24];
    zero_cnt[0] = 0x8F;
    zero_cnt[1] = 205;
    reject(&zero_cnt, FeedbackError::BadStatusCount);

    // The chunk says 10 small deltas, only 2 bytes follow.
    let mut trunc_delta = [0u8; 24];
    trunc_delta[0] = 0x8F;
    trunc_delta[1] = 205;
    wr_be16(&mut trunc_delta[14..], 10);
    wr_be16(&mut trunc_delta[20..], (1 << 13) | 10);
    reject(&trunc_delta, FeedbackError::TruncatedDeltas);

    // Padding longer than the payload.
    let mut bad_pad = [0u8; 24];
    bad_pad[0] = 0xAF;
    bad_pad[1] = 205;
    wr_be16(&mut bad_pad[14..], 1);
    bad_pad[23] = 200;
    reject(&bad_pad, FeedbackError::BadPadding);

    assert!(bwe == untouched);
}

#[test]
fn trendline_overuse_and_recovery() {
    let mut bwe = BandwidthEstimator::new(300_000, 20_000_000);
    let start_bps = bwe.target_bps();
    assert!(start_bps >= 3_000_000);

    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let mut recv_us = 1_020_000i64;
    let mut fb_cnt = 0u8;

    let mut phase = |bwe: &mut BandwidthEstimator, rounds, packets, recv_step, pause| {
        for _ in 0..rounds {
            let base = seq;
            let mut recv = Vec::new();
            for _ in 0..packets {
                send(bwe, &mut seq, send_us, 1200);
                recv.push(recv_us);
                send_us += 1000;
                recv_us += recv_step;
            }
            send_us += pause;
            recv_us += pause;
            let pkt = feedback(base, &mut fb_cnt, &recv);
            assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
        }
        bwe.target_bps()
    };

    // Clean 10 Mbps delivery: the bitrate ramps up.
    let p1_bps = phase(&mut bwe, 20, 10, 1000, 20_000);
    assert!(p1_bps > start_bps);

    // The bottleneck drops to about 1.5 Mbps and the queue grows.
    let p2_bps = phase(&mut bwe, 35, 4, 4000, 25_000);
    assert!(f64::from(p2_bps) < f64::from(p1_bps) * 0.7);
    assert!(p2_bps < 2_200_000);

    // The link recovers.
    let p3_bps = phase(&mut bwe, 60, 6, 1000, 30_000);
    assert!(f64::from(p3_bps) > f64::from(p2_bps) * 1.4);
}

#[test]
fn twcc_status_vector_and_loss() {
    let mut bwe = BandwidthEstimator::new(300_000, 10_000_000);
    let init_bps = bwe.target_bps();

    // 28 packets, half of them lost, in two one-bit status vectors.
    let seq = 100u16;
    let t = 5_000_000i64;
    for i in 0..28 {
        bwe.on_packet_sent(seq + i, t + i64::from(i) * 2000, 1200);
    }

    let mut pkt = build_twcc_header(seq, 28, 100, 1);
    pkt.extend_from_slice(&0xAAAAu16.to_be_bytes());
    pkt.extend_from_slice(&0xAAAAu16.to_be_bytes());
    pkt.extend_from_slice(&[8; 14]); // 2 ms each
    let pkt = finalize_twcc(pkt);

    assert!(bwe.on_twcc_feedback(&pkt, t + 100_000).is_ok());
    assert!(bwe.target_bps() < init_bps);
}

#[test]
fn twcc_2bit_vector_signed_deltas_sym3_and_late_arrival() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);

    let t = 2_000_000i64;
    for i in 0..7u16 {
        bwe.on_packet_sent(50 + i, t + i64::from(i) * 6000, 1200);
    }

    // Seven two-bit symbols: small, large, large negative, no delta, lost,
    // small, no delta.
    let chunk: u16 = 0xC000 | (1 << 12) | (2 << 10) | (2 << 8) | (3 << 6) | (1 << 2) | 3;
    let mut pkt = build_twcc_header(50, 7, 100, 1);
    pkt.extend_from_slice(&chunk.to_be_bytes());
    pkt.push(4); // +1 ms
    pkt.extend_from_slice(&400i16.to_be_bytes()); // +100 ms
    pkt.extend_from_slice(&(-40i16).to_be_bytes()); // -10 ms
    pkt.push(8); // +2 ms
    let pkt = finalize_twcc(pkt);

    assert!(bwe.on_twcc_feedback(&pkt, t + 100_000).is_ok());

    for seq in [50, 51, 52, 53, 55, 56] {
        assert_eq!(reported(&bwe, seq), Report::Received);
    }
    assert_eq!(reported(&bwe, 54), Report::Lost);

    // "No delta" is not a loss.
    assert_eq!(bwe.loss_win_recv, 6);
    assert_eq!(bwe.loss_win_lost, 1);
    assert_eq!(bwe.ack_window.count, 1);
    assert_eq!(bwe.ack_window.ring[0].bytes, 6 * 1200);

    // Seq 54 turns up late.
    let pkt2 = build_twcc_rl_small(54, 101, 2, &[12]);
    assert!(bwe.on_twcc_feedback(&pkt2, t + 164_000).is_ok());

    assert_eq!(reported(&bwe, 54), Report::Received);
    assert_eq!(bwe.loss_win_recv, 7);
    assert_eq!(bwe.ack_window.count, 2);
    assert_eq!(bwe.ack_window.ring[1].bytes, 1200);
}

#[test]
fn twcc_wraparound_and_atomic_rejection() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);

    // Sequence numbers 0xFFF8..=0x0007 and reference times 0xFFFFFE -> 2.
    let t = 3_000_000i64;
    for i in 0..16u16 {
        bwe.on_packet_sent(0xFFF8u16.wrapping_add(i), t + i64::from(i) * 2000, 1000);
    }
    let deltas = [8u8; 16]; // 2 ms

    let pkt1 = build_twcc_rl_small(0xFFF8, 0xFF_FFFE, 1, &deltas[..8]);
    assert!(bwe.on_twcc_feedback(&pkt1, t + 50_000).is_ok());
    assert!(bwe.has_ref_time);
    assert_eq!(bwe.last_ref_time_24, 0xFF_FFFE);
    assert_eq!(bwe.ref_time_base_us, 0);

    let pkt2 = build_twcc_rl_small(0x0000, 0x00_0002, 2, &deltas[8..]);
    assert!(bwe.on_twcc_feedback(&pkt2, t + 306_000).is_ok());
    assert_eq!(bwe.last_ref_time_24, 0x00_0002);
    assert_eq!(bwe.ref_time_base_us, 256_000);

    for i in 0..16u16 {
        assert_eq!(reported(&bwe, 0xFFF8u16.wrapping_add(i)), Report::Received);
    }

    // Malformed messages change nothing at all.
    let snapshot = bwe.clone();

    // A run of length zero, with a new reference time.
    let mut bad_rl = build_twcc_header(0x0008, 4, 0x12_3456, 3);
    bad_rl.extend_from_slice(&(1u16 << 13).to_be_bytes());
    let bad_rl = finalize_twcc(bad_rl);
    assert_eq!(
        bwe.on_twcc_feedback(&bad_rl, t + 400_000),
        Err(FeedbackError::BadChunk)
    );
    assert!(bwe == snapshot);

    // One byte of a two-byte delta.
    let mut trunc_2b = build_twcc_header(0x0008, 1, 0x22_2222, 4);
    trunc_2b.extend_from_slice(&(0xC000u16 | (2 << 12)).to_be_bytes());
    trunc_2b.push(0);
    assert_eq!(
        bwe.on_twcc_feedback(&trunc_2b, t + 450_000),
        Err(FeedbackError::TruncatedDeltas)
    );
    assert!(bwe == snapshot);

    // Truncated one-byte deltas whose first packets are in the history.
    bwe.on_packet_sent(0x0010, t + 500_000, 1200);
    bwe.on_packet_sent(0x0011, t + 502_000, 1200);
    let snapshot = bwe.clone();
    let mut trunc_1b = build_twcc_header(0x0010, 10, 0x33_3333, 5);
    trunc_1b.extend_from_slice(&((1u16 << 13) | 10).to_be_bytes());
    trunc_1b.extend_from_slice(&[4, 4]);
    assert_eq!(
        bwe.on_twcc_feedback(&trunc_1b, t + 520_000),
        Err(FeedbackError::TruncatedDeltas)
    );
    assert!(bwe == snapshot);
}

#[test]
fn acked_bitrate_250ms_intervals() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);

    // 2 Mbps with feedback every 250 ms must measure 2 Mbps, not 4.
    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let mut recv_us = 1_010_000i64;
    let mut fb_cnt = 0u8;

    for _ in 0..8 {
        let base = seq;
        let mut recv = Vec::new();
        for _ in 0..50 {
            send(&mut bwe, &mut seq, send_us, 1250);
            recv.push(recv_us);
            send_us += 5000;
            recv_us += 5000;
        }
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
    }

    assert!((1_700_000.0..=2_300_000.0).contains(&bwe.acked_bps()));
}

#[test]
fn idle_alr_jitter_and_had_overuse_decay() {
    let mut bwe = BandwidthEstimator::new(300_000, 20_000_000);

    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let mut recv_us = 1_020_000i64;
    let mut fb_cnt = 0u8;

    // Clean delivery at about 12 Mbps.
    for _ in 0..60 {
        let base = seq;
        let mut recv = Vec::new();
        for _ in 0..12 {
            send(&mut bwe, &mut seq, send_us, 1200);
            recv.push(recv_us);
            send_us += 800;
            recv_us += 800;
        }
        send_us += 40_000;
        recv_us += 40_000;
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
    }
    let peak_bps = bwe.target_bps();
    assert!(peak_bps >= 10_000_000);

    // A 100 kbps keepalive whose arrivals slip 20 ms further each time, as on
    // an occluded desktop: neither a collapse nor an overuse.
    for _ in 0..25 {
        let base = seq;
        let recv = [recv_us];
        send(&mut bwe, &mut seq, send_us, 1200);
        send_us += 100_000;
        recv_us += 120_000;
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
    }
    assert!(bwe.acked_bps() < 500_000.0);
    assert!(bwe.target_bps() >= peak_bps);
    assert!(!bwe.had_overuse());

    // After an overuse, nine seconds of clean operation clear the flag.
    bwe.had_overuse = true;
    bwe.last_decrease_us = send_us;
    bwe.last_loss_rate = 0.0;
    send_us += 9_000_000;
    recv_us += 9_000_000;
    let base = seq;
    send(&mut bwe, &mut seq, send_us, 1200);
    let pkt = feedback(base, &mut fb_cnt, &[recv_us]);
    assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
    assert!(!bwe.had_overuse());
}

#[test]
fn severe_congestion_high_send_low_ack() {
    let mut bwe = BandwidthEstimator::new(300_000, 20_000_000);
    assert_eq!(bwe.target_bps(), 4_000_000);

    // Send 4.8 Mbps into a bottleneck that delivers 300 kbps without loss.
    // The idle guard must look at the send rate, or the target sticks.
    let mut send_seq = 1u16;
    let mut ack_seq = 1u16;
    let mut send_us = 1_000_000i64;
    let mut recv_us = 1_020_000i64;
    let mut fb_cnt = 0u8;

    for _ in 0..18 {
        for _ in 0..32 {
            send(&mut bwe, &mut send_seq, send_us, 1200);
            send_us += 2000;
        }
        let base = ack_seq;
        let recv = [recv_us, recv_us + 32_000];
        recv_us += 64_000;
        ack_seq += 2;
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
    }

    assert!(bwe.sent_bps() >= 4_000_000.0);
    assert!(bwe.acked_bps() > 0.0 && bwe.acked_bps() <= 400_000.0);
    assert!(bwe.target_bps() <= 500_000);
    assert!(bwe.had_overuse());
}

#[test]
fn reordered_twcc_after_ring_wraparound() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    let start_bps = bwe.target_bps();

    // Sequence numbers 0..=903 are overwritten in the 4096-slot history.
    let mut t = 1_000_000i64;
    for seq in 0..5000u16 {
        bwe.on_packet_sent(seq, t, 1200);
        t += 1000;
    }

    // 100..=199 are reported first, then 0..=99 as lost.
    let fb_recv = build_twcc_rl_small(100, 100, 1, &[4; 100]);
    assert!(bwe.on_twcc_feedback(&fb_recv, t + 20_000).is_ok());

    let mut fb_lost = build_twcc_header(0, 100, 101, 2);
    fb_lost.extend_from_slice(&100u16.to_be_bytes()); // run of 100 lost
    let fb_lost = finalize_twcc(fb_lost);

    assert!(bwe.on_twcc_feedback(&fb_lost, t + 40_000).is_ok());
    assert!(bwe.last_loss_rate() > 0.4);
    assert!(bwe.target_bps() < start_bps);
    let backed_off_bps = bwe.target_bps();

    // A replay after the cooldown is not counted again.
    assert!(bwe.on_twcc_feedback(&fb_lost, t + 600_000).is_ok());
    assert_eq!(bwe.loss_win_lost, 0);
    assert_eq!(bwe.target_bps(), backed_off_bps);
}

#[test]
fn owd_slow_queue_ramp() {
    // A queue growing 2 ms every 50 ms must not pass for a route change.
    let mut bwe = BandwidthEstimator::new(300_000, 20_000_000);
    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let mut recv_us = 1_020_000i64;
    let mut fb_cnt = 0u8;

    for _ in 0..=100 {
        let base = seq;
        send(&mut bwe, &mut seq, send_us, 1200);
        let pkt = feedback(base, &mut fb_cnt, &[recv_us]);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
        send_us += 50_000;
        recv_us += 52_000;
    }
    assert!(bwe.qdelay_ms() >= 180.0);
}

#[test]
fn owd_route_shift() {
    // A permanent 80 ms shift held flat for 800 ms resets the baseline.
    let mut bwe = BandwidthEstimator::new(300_000, 20_000_000);
    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let base_owd_us = 20_000i64;
    let mut fb_cnt = 0u8;

    for round in 0..19 {
        let mut owd_us = base_owd_us;
        if round >= 1 {
            owd_us = base_owd_us + 80_000 + if round & 1 != 0 { 1000 } else { -1000 };
        }
        let base = seq;
        send(&mut bwe, &mut seq, send_us, 1200);
        let pkt = feedback(base, &mut fb_cnt, &[send_us + owd_us]);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
        send_us += 50_000;
    }
    assert!(bwe.qdelay_ms() <= 5.0);
}

/// Clean 20 Mbps delivery until the target reaches 25 Mbps.
fn ramp_to_25mbps(
    bwe: &mut BandwidthEstimator,
    seq: &mut u16,
    send_us: &mut i64,
    base_owd_us: i64,
    fb_cnt: &mut u8,
) {
    for _ in 0..260 {
        let base = *seq;
        let mut recv = Vec::new();
        for i in 0..40 {
            let pkt_send_us = *send_us + i * 500;
            send(bwe, seq, pkt_send_us, 1250);
            recv.push(pkt_send_us + base_owd_us);
        }
        *send_us += 20_000;
        let pkt = feedback(base, fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, *send_us).is_ok());
    }
    assert_eq!(bwe.target_bps(), 25_000_000);
}

#[test]
fn semi_idle_occluded_space_app_nap() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let base_owd_us = 15_000i64;
    let mut fb_cnt = 0u8;

    ramp_to_25mbps(&mut bwe, &mut seq, &mut send_us, base_owd_us, &mut fb_cnt);

    // 1.2 Mbps with the receiver napping for 200-350 ms now and then: the
    // target must hold.
    let naps: [(i64, i64); 6] = [
        (20, 200),
        (60, 280),
        (100, 350),
        (140, 250),
        (180, 320),
        (220, 350),
    ];
    let mut max_qdelay_ms = 0.0f64;
    let mut min_target_bps = bwe.target_bps();
    let mut observe = |bwe: &BandwidthEstimator| {
        max_qdelay_ms = max_qdelay_ms.max(bwe.qdelay_ms());
        min_target_bps = min_target_bps.min(bwe.target_bps());
    };

    let mut round = 0;
    while round < 250 {
        if let Some(&(_, nap_ms)) = naps.iter().find(|(r, _)| *r == round) {
            // The sender carries on; everything is stamped on wake-up.
            let nap_slots = nap_ms / 50;
            let nap_start_us = send_us;
            let mut slot_base = Vec::new();
            for _ in 0..nap_slots {
                slot_base.push(seq);
                for i in 0..6 {
                    send(&mut bwe, &mut seq, send_us + i * 1000, 1250);
                }
                send_us += 50_000;
            }
            let wake_recv_us = nap_start_us + nap_ms * 1000 + base_owd_us;
            for (slot, &base) in slot_base.iter().enumerate() {
                let slot = slot as i64;
                let slot_recv_us = wake_recv_us + slot * 2000;
                let recv: Vec<i64> = (0..6).map(|i| slot_recv_us + i * 250).collect();
                let pkt = feedback(base, &mut fb_cnt, &recv);
                assert!(bwe.on_twcc_feedback(&pkt, send_us + slot * 2000).is_ok());
                observe(&bwe);
            }
            round += nap_slots;
            continue;
        }

        let base = seq;
        let mut recv = Vec::new();
        for i in 0..6 {
            let pkt_send_us = send_us + i * 1000;
            send(&mut bwe, &mut seq, pkt_send_us, 1250);
            recv.push(pkt_send_us + base_owd_us);
        }
        send_us += 50_000;
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, send_us).is_ok());
        observe(&bwe);
        round += 1;
    }

    assert!((800_000.0..=1_800_000.0).contains(&bwe.sent_bps()));
    assert!(max_qdelay_ms >= 200.0);
    assert!(min_target_bps >= 15_000_000);
    assert!(bwe.target_bps() >= 15_000_000);
}

#[test]
fn semi_idle_slow_204_to_200_bottleneck() {
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    let mut seq = 1u16;
    let mut send_us = 1_000_000i64;
    let base_owd_us = 15_000i64;
    let mut fb_cnt = 0u8;

    ramp_to_25mbps(&mut bwe, &mut seq, &mut send_us, base_owd_us, &mut fb_cnt);

    // 2.04 Mbps into a 2.00 Mbps FIFO: a sustained queue must override the
    // semi-idle allowance.
    let mut link_free_us = send_us;
    for _ in 0..375 {
        let base = seq;
        let mut recv = Vec::new();
        for i in 0..10 {
            let pkt_send_us = send_us + i * 4000;
            send(&mut bwe, &mut seq, pkt_send_us, 1020);
            link_free_us = pkt_send_us.max(link_free_us) + 4080;
            recv.push(link_free_us + base_owd_us);
        }
        send_us += 40_000;
        let pkt = feedback(base, &mut fb_cnt, &recv);
        assert!(bwe.on_twcc_feedback(&pkt, recv[9]).is_ok());
    }

    assert!(bwe.had_overuse());
    assert!(bwe.target_bps() <= 4_000_000);
}

#[test]
fn initial_rtt_bwe_start() {
    // A long or unmeasured path stays at 4 Mbps.
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    assert_eq!(bwe.on_initial_rtt(0.0), None);
    assert_eq!(bwe.on_initial_rtt(20.0), None);
    assert_eq!(bwe.on_initial_rtt(45.0), None);
    assert_eq!(bwe.target_bps(), 4_000_000);

    // 15 to 20 ms starts at 10 Mbps.
    assert_eq!(bwe.on_initial_rtt(15.0), Some(10_000_000));
    assert_eq!(bwe.target_bps(), 10_000_000);

    // Below 15 ms starts at 12 Mbps, once.
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    assert_eq!(bwe.on_initial_rtt(2.5), Some(12_000_000));
    assert_eq!(bwe.target_bps(), 12_000_000);
    assert_eq!(bwe.on_initial_rtt(1.0), None);

    let mut bwe = BandwidthEstimator::new(300_000, 8_000_000);
    assert_eq!(bwe.on_initial_rtt(1.2), Some(8_000_000));

    // Ignored once feedback has started.
    let mut bwe = BandwidthEstimator::new(300_000, 25_000_000);
    bwe.trend.num_deltas = 1;
    assert_eq!(bwe.on_initial_rtt(1.0), None);
    assert_eq!(bwe.target_bps(), 4_000_000);
}

#[test]
fn rtt_window() {
    let mut bwe = BandwidthEstimator::new(300_000, 60_000_000);
    bwe.on_rtt(0.0, 1_000_000);
    bwe.on_rtt(-5.0, 1_000_000);
    bwe.on_rtt(f64::NAN, 1_000_000);
    assert!(bwe.rtt_ms() == 0.0 && bwe.min_rtt_ms() == 0.0);
    let mut check = |rtt, now, min| {
        bwe.on_rtt(rtt, now);
        assert_eq!(bwe.min_rtt_ms(), min, "after {rtt} at {now}");
    };
    check(5.0, 1_000_000, 5.0);
    check(210.0, 3_000_000, 5.0);
    check(120.0, 6_000_000, 5.0);
    check(120.0, 11_000_000, 120.0);
    check(6.0, 12_000_000, 6.0);
}

#[test]
fn lan_to_wan_path_change_ages_out_min_rtt() {
    let mut tr = BandwidthEstimator::new(300_000, 60_000_000);
    tr.on_initial_rtt(5.0);
    assert_eq!(tr.min_rtt_ms(), 5.0);
    let mut t_us = 1_000_000i64;
    let mut seq = 1u16;
    for sec in 0..14u32 {
        tr.on_rtt(120.0, t_us);
        for f in 0..20u32 {
            let send_us = t_us + i64::from(f) * 50_000;
            let s0 = seq;
            for p in 0..8 {
                send(&mut tr, &mut seq, send_us + p * 400, 1200);
            }
            let deltas = [0, 2, 2, 2, 2, 2, 2, 2]; // about 500 us apart
            let ref_64ms = ((send_us + 60_000) / 64_000) as u32;
            let fb = build_twcc_rl_small(s0, ref_64ms, (sec * 20 + f) as u8, &deltas);
            assert!(tr.on_twcc_feedback(&fb, send_us + 120_000).is_ok());
        }
        t_us += 1_000_000;
    }
    assert!(tr.min_rtt_ms() >= 100.0);
    assert!(tr.target_bps() <= 24_000_000);
}

#[derive(Default)]
struct WanSimResult {
    phase1_end_target_bps: u32,
    phase2_end_target_bps: u32,
    phase2_peak_q_ms: f64,
    phase2_lost_pkts: u32,
}

/// A video sender over a drop-tail bottleneck: one phase at `demand.0`, then
/// one at `demand.1`, with feedback built the way the C test builds it.
fn run_two_phase_link_sim(
    rtt_ms: f64,
    cap_bps: f64,
    queue_max_ms: f64,
    max_bps: u32,
    seconds: (f64, f64),
    demand: (f64, f64),
) -> WanSimResult {
    let mut bwe = BandwidthEstimator::new(300_000, max_bps);
    bwe.on_initial_rtt(rtt_ms);
    bwe.on_rtt(rtt_ms, 1_000_000);

    let frame_us = 16_667i64;
    let one_way_us = (rtt_ms * 500.0) as i64;
    let qmax_us = queue_max_ms * 1000.0;
    let p1_frames = (seconds.0 * 60.0) as i32;
    let total_frames = p1_frames + (seconds.1 * 60.0) as i32;

    // (sequence number, arrival time)
    let mut rx_ring: Vec<Option<(u16, i64)>> = vec![None; 4096];
    // (delivery time, message)
    let mut fb_q: VecDeque<(i64, Vec<u8>)> = VecDeque::new();

    let mut now_us = 1_000_000i64;
    let mut queue_drain_us = now_us;
    let mut last_fb_us = now_us;
    let mut next_seq = 1u16;
    let mut next_fb_seq = 1u16;
    let mut highest_rx_seq: Option<u16> = None;
    let mut fb_cnt = 0u8;
    let mut byte_credit = 0.0f64;
    let mut out = WanSimResult::default();

    for f in 0..total_frames {
        now_us += frame_us;

        while fb_q.front().is_some_and(|(at, _)| *at <= now_us) {
            let (at, buf) = fb_q.pop_front().unwrap();
            assert!(bwe.on_twcc_feedback(&buf, at).is_ok());
        }

        let in_p2 = f >= p1_frames;
        let demand = if in_p2 { demand.1 } else { demand.0 };
        let send_bps = demand.min(f64::from(bwe.target_bps()));
        byte_credit += send_bps * (frame_us as f64 / 1e6) / 8.0;
        let mut frame_bytes = byte_credit as u32;
        byte_credit -= f64::from(frame_bytes);

        let npkts = frame_bytes.div_ceil(1200);
        for k in 0..npkts {
            let sz = frame_bytes.min(1200) as u16;
            frame_bytes -= u32::from(sz);
            let spread = if npkts > 1 {
                i64::from(k) * 4000 / i64::from(npkts)
            } else {
                0
            };
            let send_us = now_us + spread;
            let seq = next_seq;
            send(&mut bwe, &mut next_seq, send_us, sz);

            queue_drain_us = queue_drain_us.max(send_us);
            let q_wait_us = queue_drain_us - send_us;
            let ser_us = ((f64::from(sz) * 8.0 * 1e6 / cap_bps) as i64).max(1);
            if (q_wait_us + ser_us) as f64 > qmax_us {
                rx_ring[usize::from(seq & 4095)] = None;
                if in_p2 {
                    out.phase2_lost_pkts += 1;
                }
                continue;
            }
            queue_drain_us += ser_us;
            let q_ms = (queue_drain_us - send_us) as f64 / 1000.0;
            if in_p2 && q_ms > out.phase2_peak_q_ms {
                out.phase2_peak_q_ms = q_ms;
            }
            rx_ring[usize::from(seq & 4095)] = Some((seq, queue_drain_us + one_way_us));
            if highest_rx_seq.is_none_or(|h| (seq.wrapping_sub(h) as i16) > 0) {
                highest_rx_seq = Some(seq);
            }
        }

        if f == p1_frames - 1 {
            out.phase1_end_target_bps = bwe.target_bps();
        }

        // Feedback every 50 ms for what has arrived.
        let Some(highest) = highest_rx_seq else {
            continue;
        };
        if now_us - last_fb_us < 50_000 {
            continue;
        }
        let arrived = |s: u16| {
            rx_ring[usize::from(s & 4095)]
                .filter(|&(seq, at)| seq == s && at <= now_us)
                .map(|(_, at)| at)
        };
        let span = highest.wrapping_sub(next_fb_seq).wrapping_add(1).min(256);
        let mut first_recv_us = None;
        let mut count = 0u16;
        for i in 0..span {
            if let Some(at) = arrived(next_fb_seq.wrapping_add(i)) {
                first_recv_us.get_or_insert(at);
                count = i + 1;
            }
        }
        let Some(first_recv_us) = first_recv_us else {
            continue;
        };
        if fb_q.len() < 63 {
            let ref_64ms = (first_recv_us / 64_000) as u32;
            let mut buf = build_twcc_header(next_fb_seq, count, ref_64ms, fb_cnt);
            fb_cnt = fb_cnt.wrapping_add(1);
            let mut syms = Vec::new();
            let mut deltas = Vec::new();
            let mut prev = i64::from(ref_64ms) * 64_000;
            for i in 0..count {
                let Some(at) = arrived(next_fb_seq.wrapping_add(i)) else {
                    syms.push(0u16);
                    continue;
                };
                let mut d = (at - prev) / 250;
                if (0..=255).contains(&d) {
                    syms.push(1);
                    deltas.push(d as u8);
                } else {
                    d = d.clamp(-32768, 32767);
                    syms.push(2);
                    deltas.extend_from_slice(&(d as i16).to_be_bytes());
                }
                prev += d * 250;
            }
            for group in syms.chunks(7) {
                let chunk = group
                    .iter()
                    .enumerate()
                    .fold(0xC000u16, |c, (j, s)| c | (s << (12 - 2 * j)));
                buf.extend_from_slice(&chunk.to_be_bytes());
            }
            buf.extend_from_slice(&deltas);
            fb_q.push_back((now_us + one_way_us, finalize_twcc(buf)));
        }
        next_fb_seq = next_fb_seq.wrapping_add(count);
        last_fb_us = now_us;
    }

    out.phase2_end_target_bps = bwe.target_bps();
    out
}

#[test]
fn wan_app_limited_then_burst() {
    // 107 ms WAN, 22 Mbps bottleneck: 10 s at 12 Mbps, then a 60 Mbps burst.
    let wan = run_two_phase_link_sim(107.0, 22e6, 150.0, 60_000_000, (10.0, 5.0), (12e6, 60e6));
    assert!(wan.phase1_end_target_bps <= 27_000_000);
    assert!(wan.phase2_lost_pkts <= 25);
    assert!(wan.phase2_peak_q_ms < 150.0);
}

#[test]
fn high_capacity_wan_ramps_on_demand() {
    let wan = run_two_phase_link_sim(107.0, 50e6, 150.0, 60_000_000, (5.0, 5.0), (12e6, 45e6));
    assert!(wan.phase2_end_target_bps >= 35_000_000);
}

#[test]
fn lan_ramps_fast() {
    let lan = run_two_phase_link_sim(5.0, 100e6, 150.0, 60_000_000, (4.0, 3.0), (12e6, 60e6));
    assert!(lan.phase1_end_target_bps >= 45_000_000);
    assert!(lan.phase2_end_target_bps >= 50_000_000);
}

#[test]
fn set_limits_and_step_down() {
    let mut bwe = BandwidthEstimator::default();
    assert_eq!((bwe.min_bps(), bwe.max_bps()), (300_000, 25_000_000));
    bwe.set_limits(0, 2_000_000);
    assert_eq!((bwe.min_bps(), bwe.target_bps()), (300_000, 2_000_000));
    // Changing limits is not by itself a notification.
    assert_eq!(bwe.last_notified_bps(), 4_000_000);
    bwe.mark_notified(5);
    assert_eq!(bwe.last_notified_bps(), 2_000_000);

    assert_eq!(bwe.step_down(10), Some(1_500_000));
    assert_eq!(bwe.delay_target_bps(), 1_500_000);
    assert_eq!(bwe.loss_target_bps(), 1_500_000);
    assert_eq!(bwe.last_notified_bps(), 1_500_000);

    bwe.set_limits(1_500_000, 0);
    assert_eq!(bwe.step_down(20), None);

    // A minimum above the maximum raises the maximum.
    bwe.set_limits(3_000_000, 0);
    assert_eq!((bwe.max_bps(), bwe.target_bps()), (3_000_000, 3_000_000));
}

/// Random corruption of real feedback must be rejected or absorbed, never
/// panic.
#[test]
fn hostile_feedback_does_not_panic() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut bwe = BandwidthEstimator::new(0, 0);
    let mut seq = 0u16;
    let mut now = 1_000_000i64;
    for _ in 0..200_000 {
        for _ in 0..(random() % 8) {
            send(&mut bwe, &mut seq, now, (random() % 0x1_0000) as u16);
            now += (random() % 500) as i64;
        }
        now += (random() % 2000) as i64;
        if random() % 1000 == 0 {
            now += 3_000_000;
        }
        let len = (random() % 80) as usize;
        let mut pkt: Vec<u8> = (0..len).map(|_| random() as u8).collect();
        // Mostly keep the fixed fields plausible so parsing goes deep.
        if len >= 20 && random() % 8 != 0 {
            pkt[0] = if random() % 4 == 0 { 0xAF } else { 0x8F };
            pkt[1] = 205;
            let base = seq.wrapping_sub((random() % 64) as u16);
            wr_be16(&mut pkt[12..], base);
            let count = if random() % 16 == 0 {
                random() % 4200
            } else {
                1 + random() % 40
            };
            wr_be16(&mut pkt[14..], count as u16);
        }
        let _ = bwe.on_twcc_feedback(&pkt, now);
        assert!((bwe.min_bps()..=bwe.max_bps()).contains(&bwe.target_bps()));
    }
}

/// Reference times that jump as far as the field allows must not overflow.
#[test]
fn extreme_reference_times_do_not_overflow() {
    let mut bwe = BandwidthEstimator::new(0, 0);
    let mut seq = 0u16;
    let mut now = 1_000_000i64;
    let mut reference = 0u32;
    for i in 0..5000 {
        let base = seq;
        send(&mut bwe, &mut seq, now, 1200);
        now += 10_000;
        // The largest forward step of the 24-bit field, repeatedly.
        reference = (reference + if i < 4000 { 0x7F_FFFF } else { 0x80_0000 }) & 0xFF_FFFF;
        let pkt = build_twcc_rl_small(base, reference, i as u8, &[255]);
        assert!(bwe.on_twcc_feedback(&pkt, now).is_ok());
    }
    // And with the clock already at its limit.
    for limit in [1i64 << 60, -(1i64 << 60)] {
        bwe.ref_time_base_us = limit;
        let base = seq;
        send(&mut bwe, &mut seq, now, 1200);
        now += 10_000;
        let pkt = build_twcc_rl_small(base, reference, 0, &[255]);
        assert!(bwe.on_twcc_feedback(&pkt, now).is_ok());
    }
}
