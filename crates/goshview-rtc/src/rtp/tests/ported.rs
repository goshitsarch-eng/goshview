//! Ports of `tailrtc/tests/test_rtp_packetizer.c`, `tailrtc/tests/media_clock.c`
//! and `tests/media/media_clock_contract.c`. The cases that drive a whole C
//! session (socket pacer, keyframe debounce, bitrate step-down) belong to the
//! session layer and are not here.

use crate::VideoCodec;
use crate::rtp::media_clock::{AudioClock, AudioRtpClock, VideoClock};
use crate::rtp::rtcp::{self, FirState, MAX_NACK_SEQS};
use crate::rtp::slab::{PacketSlab, SLAB_SLOTS};
use crate::rtp::{
    NalFormat, PathState, PlayoutDelayPolicy, RtpSender, VideoFrame, build_rtx_packet,
};
use crate::wire::{rd_be16, rd_be32};

const UNIX_US: u64 = 1_700_000_000_000_000;

fn run(sender: &mut RtpSender, frame: VideoFrame<'_>) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let count = sender.packetize(&frame, 0, &mut packets).unwrap();
    assert_eq!(count, packets.len());
    packets
}

fn avcc(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend((nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

fn h264<'a>(data: &'a [u8], format: NalFormat, ts: u32) -> VideoFrame<'a> {
    VideoFrame {
        data,
        format,
        rtp_timestamp: ts,
        ..Default::default()
    }
}

#[test]
fn h264_packetization() {
    let mut sender = RtpSender::new(0xAABB_CCDD, 104, 1180);

    // Keyframe with SPS+PPS and a 3000 byte IDR: STAP-A and 3 FU-A packets.
    let mut sps = [0x42u8; 16];
    sps[0] = 0x47; // NRI 2, type 7
    let mut pps = [0x24u8; 8];
    pps[0] = 0x28; // NRI 1, type 8
    let idr: Vec<u8> = (0..3000)
        .map(|i| if i == 0 { 0x65 } else { i as u8 })
        .collect();
    let data = avcc(&[&idr]);
    let pkts = run(
        &mut sender,
        VideoFrame {
            keyframe: true,
            sps: &sps,
            pps: &pps,
            ..h264(&data, NalFormat::LengthPrefixed, 90_000)
        },
    );
    assert_eq!(pkts.len(), 4);
    assert_eq!(pkts[0][1], 104); // M=0
    assert_eq!(pkts[0][12], 0x40 | 24);
    assert_eq!(pkts[1][12] & 0x1F, 28);
    assert_eq!(pkts[1][13], 0x80 | 5);
    assert_eq!(pkts[2][1] & 0x80, 0);
    assert_eq!(pkts[2][13] & 0xC0, 0);
    assert_eq!(pkts[3][1] & 0x80, 0x80);
    assert_eq!(pkts[3][13] & 0xC0, 0x40);

    // A length prefix of 00 00 01 2C must not be mistaken for a start code.
    let mut nal = vec![0x55u8; 300];
    nal[0] = 0x41;
    let data = avcc(&[&nal]);
    let pkts = run(&mut sender, h264(&data, NalFormat::LengthPrefixed, 91_000));
    assert_eq!(pkts.len(), 1);
    assert_eq!(pkts[0].len(), 12 + 300);
    assert_eq!(pkts[0][12], 0x41);

    // Nor a 1-byte NAL's 00 00 00 01.
    let mut second = [0x77u8; 10];
    second[0] = 0x41;
    let data = avcc(&[&[0x09], &second]);
    let pkts = run(&mut sender, h264(&data, NalFormat::LengthPrefixed, 92_000));
    assert_eq!(pkts.len(), 2);
    assert_eq!(
        (pkts[0].len(), pkts[0][12], pkts[0][1] & 0x80),
        (13, 0x09, 0)
    );
    assert_eq!(
        (pkts[1].len(), pkts[1][12], pkts[1][1] & 0x80),
        (22, 0x41, 0x80)
    );

    // Overflowing and truncated lengths.
    for bad in [
        [0xFF, 0xFF, 0xFF, 0xFF, 0x41, 0, 0, 0],
        [0x00, 0x00, 0x01, 0x00, 0x41, 0, 0, 0],
    ] {
        assert!(run(&mut sender, h264(&bad, NalFormat::LengthPrefixed, 92_500)).is_empty());
    }

    // 100 NAL units in one frame.
    let nals: Vec<[u8; 4]> = (0..100).map(|i| [0x41, i, 0xAA, 0xBB]).collect();
    let refs: Vec<&[u8]> = nals.iter().map(|n| n.as_slice()).collect();
    let data = avcc(&refs);
    let pkts = run(&mut sender, h264(&data, NalFormat::LengthPrefixed, 93_000));
    assert_eq!(pkts.len(), 100);
    assert!(pkts[..99].iter().all(|p| p[1] & 0x80 == 0));
    assert_eq!(pkts[99][1] & 0x80, 0x80);

    // Small Annex B P frame with the playout-delay extension.
    sender.set_playout_delay_extension(5);
    let mut data = vec![0xAAu8; 4 + 200];
    data[..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
    let pkts = run(&mut sender, h264(&data, NalFormat::AnnexB, 94_000));
    assert_eq!(pkts.len(), 1);
    let p = &pkts[0];
    assert_eq!(p[0], 0x90);
    assert_eq!(p[1] & 0x80, 0x80);
    assert_eq!(&p[12..20], &[0xBE, 0xDE, 0, 1, (5 << 4) | 2, 0, 0, 0]);
    assert_eq!(p[20], 0x41);
    assert_eq!(p.len(), 20 + 200);

    // Sender report, extrapolated from the last frame sent.
    sender.last_rtp_ms = 10_000;
    let mut sr = [0u8; 64];
    assert_eq!(
        sender.build_sender_report(90_000, UNIX_US, 10_500, &mut sr),
        Some(28)
    );
    assert_eq!(sr[1], 200);
    assert_eq!(rd_be32(&sr[16..]), 94_000 + 500 * 90);
}

#[test]
fn pli_and_fir() {
    let mut fir = FirState::default();
    let parse = |data: &[u8], fir: &mut FirState| {
        let ev = rtcp::parse_compound(data, 0xAABB_CCDD, UNIX_US, fir);
        (ev.got_pli, ev.got_fir, ev.got_rr)
    };

    let truncated = [0x81, 206, 0x00, 0x02, 0x00, 0x00];
    assert_eq!(parse(&truncated, &mut fir), (false, false, false));

    let wrong_ssrc = [
        0x81, 206, 0x00, 0x02, 0, 0, 0, 1, 0x11, 0x22, 0x33, 0x44, //
        0x84, 206, 0x00, 0x04, 0, 0, 0, 1, 0x11, 0x22, 0x33, 0x44, //
        0x11, 0x22, 0x33, 0x44, 0x01, 0, 0, 0,
    ];
    assert_eq!(parse(&wrong_ssrc, &mut fir), (false, false, false));

    let mut ok = [
        0x81, 206, 0x00, 0x02, 0, 0, 0, 1, 0xAA, 0xBB, 0xCC, 0xDD, //
        0x84, 206, 0x00, 0x04, 0, 0, 0, 1, 0xAA, 0xBB, 0xCC, 0xDD, //
        0xAA, 0xBB, 0xCC, 0xDD, 0x01, 0, 0, 0,
    ];
    assert_eq!(parse(&ok, &mut fir), (true, true, false));
    // A repeated FIR command is ignored, the next one is not.
    assert!(!parse(&ok[12..], &mut fir).1);
    ok[28] = 0x02;
    assert!(parse(&ok[12..], &mut fir).1);
}

#[test]
fn slab_capacity_drops_and_wraparound() {
    assert_eq!(SLAB_SLOTS, 2048);
    let half = SLAB_SLOTS as u32 / 2;
    let mut slab = PacketSlab::new();
    let push = |slab: &mut PacketSlab, seq: u32| {
        use crate::rtp::PacketSink;
        slab.writer(0, None, 1000 + u64::from(seq))
            .write_packet(4, |b| b.copy_from_slice(&seq.to_be_bytes()))
    };
    let pop = |slab: &mut PacketSlab, expected: u32| {
        let slot = slab.front_mut().unwrap();
        assert_eq!(slot.enqueue_ms, 1000 + u64::from(expected));
        assert_eq!(slot.packet(), expected.to_be_bytes());
        slab.pop_front();
    };
    assert_eq!(slab.used(), 0);
    for seq in 0..SLAB_SLOTS as u32 {
        assert!(push(&mut slab, seq));
    }
    assert_eq!((slab.used(), slab.drops()), (SLAB_SLOTS, 0));
    assert!(!push(&mut slab, 0));
    assert!(!push(&mut slab, 0));
    assert_eq!(slab.drops(), 2);
    for seq in 0..half {
        pop(&mut slab, seq);
    }
    assert_eq!(slab.used(), half as usize);
    for seq in SLAB_SLOTS as u32..SLAB_SLOTS as u32 + half {
        assert!(push(&mut slab, seq));
    }
    assert_eq!((slab.used(), slab.drops()), (SLAB_SLOTS, 2));
    assert!(!push(&mut slab, 0));
    assert_eq!(slab.drops(), 3);
    for seq in half..SLAB_SLOTS as u32 + half {
        pop(&mut slab, seq);
    }
    assert_eq!(slab.used(), 0);
    assert!(slab.front_mut().is_none());
}

#[test]
fn hevc_extensions_rtx_and_nack() {
    let mut sender = RtpSender::new(0xCAFE_BABE, 108, 1180);
    sender.set_playout_delay_extension(5);
    sender.set_transport_cc_extension(3);
    assert_eq!(sender.header_len(), 24);
    assert_eq!(sender.transport_cc_offset(), Some(21));

    let vps = [
        0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00,
    ];
    let sps = [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90];
    let pps = [0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40, 0x00];
    let mut idr: Vec<u8> = (0..2600).map(|i| i as u8).collect();
    idr[0] = 19 << 1;
    idr[1] = 1;
    let data = avcc(&[&idr]);
    let h265 = |data, ts| VideoFrame {
        codec: VideoCodec::H265,
        data,
        format: NalFormat::LengthPrefixed,
        rtp_timestamp: ts,
        ..Default::default()
    };
    let pkts = run(
        &mut sender,
        VideoFrame {
            keyframe: true,
            vps: &vps,
            sps: &sps,
            pps: &pps,
            ..h265(&data, 180_000)
        },
    );
    assert_eq!(pkts.len(), 4); // AP and 3 FU

    let p = &pkts[0];
    assert_eq!(p[0], 0x90);
    assert_eq!(&p[12..16], &[0xBE, 0xDE, 0, 2]);
    assert_eq!((p[16], p[20], p[23]), ((5 << 4) | 2, (3 << 4) | 1, 0));
    assert_eq!((p[24] >> 1) & 0x3F, 48);
    assert_eq!(p[25] & 7, 1);
    assert_eq!(p[1] & 0x80, 0);
    for p in &pkts[1..] {
        assert_eq!(((p[24] >> 1) & 0x3F, p[25] & 7), (49, 1));
    }
    assert_eq!(pkts[1][26], 0x80 | 19);
    assert_eq!((pkts[2][26], pkts[2][1] & 0x80), (19, 0));
    assert_eq!((pkts[3][26], pkts[3][1] & 0x80), (0x40 | 19, 0x80));
    let reassembled: Vec<u8> = pkts[1..].iter().flat_map(|p| p[27..].to_vec()).collect();
    assert_eq!(reassembled, idr[2..]);

    // RTX of the first fragment.
    let orig = &pkts[1];
    let header = 24;
    let mut rtx = [0u8; 1500];
    let len = build_rtx_packet(
        orig,
        header,
        109,
        0xDEAD_BEEF,
        42,
        Some((21, 0x1234)),
        &mut rtx,
    )
    .unwrap();
    assert_eq!(len, orig.len() + 2);
    assert_eq!(rtx[1] & 0x7F, 109);
    assert_eq!(rd_be16(&rtx[2..]), 42);
    assert_eq!(rd_be32(&rtx[8..]), 0xDEAD_BEEF);
    assert_eq!(rd_be16(&rtx[21..]), 0x1234);
    assert_eq!(rtx[24..26], orig[2..4]);
    assert_eq!(rtx[26..len], orig[header..]);
    // Too small an output and an implausible header length.
    let too_small = &mut rtx[..len - 1];
    assert_eq!(
        build_rtx_packet(orig, header, 109, 1, 42, None, too_small),
        None
    );
    assert_eq!(build_rtx_packet(orig, 8, 109, 1, 42, None, &mut rtx), None);

    let mut fir = FirState::default();
    let mut nack = |data: &[u8]| {
        let ev = rtcp::parse_compound(data, 0xCAFE_BABE, UNIX_US, &mut fir);
        assert!(ev.got_nack);
        ev.nack_seqs
    };
    let simple = [
        0x81, 205, 0, 3, 0, 0, 0, 1, 0xCA, 0xFE, 0xBA, 0xBE, 0x01, 0xF4, 0x00, 0x05,
    ];
    assert_eq!(nack(&simple), [500, 501, 503]);
    let wrap = [
        0x81, 205, 0, 3, 0, 0, 0, 1, 0xCA, 0xFE, 0xBA, 0xBE, 0xFF, 0xFF, 0x00, 0x05,
    ];
    assert_eq!(nack(&wrap), [0xFFFF, 0x0000, 0x0002]);
    let mut huge = vec![0x81, 205, 0, 22, 0, 0, 0, 0, 0xCA, 0xFE, 0xBA, 0xBE];
    for i in 0..20u16 {
        huge.extend((i * 20).to_be_bytes());
        huge.extend([0xFF, 0xFF]);
    }
    assert_eq!(nack(&huge).len(), MAX_NACK_SEQS);

    // 1- and 2-byte HEVC NAL units.
    let data = avcc(&[&[0x46], &[0x02, 0x01]]);
    let pkts = run(&mut sender, h265(&data, 181_000));
    assert_eq!(pkts.len(), 2);
    assert_eq!((pkts[0].len(), pkts[0][1] & 0x80), (25, 0));
    assert_eq!((pkts[1].len(), pkts[1][1] & 0x80), (26, 0x80));

    // Parameter sets too big to aggregate go one per packet.
    let mut big = [[0x40u8; 500], [0x42; 500], [0x44; 500]];
    for set in &mut big {
        set[1] = 1;
    }
    let mut idr = [0x99u8; 16];
    idr[..2].copy_from_slice(&[19 << 1, 1]);
    let data = avcc(&[&idr]);
    let pkts = run(
        &mut sender,
        VideoFrame {
            keyframe: true,
            vps: &big[0],
            sps: &big[1],
            pps: &big[2],
            ..h265(&data, 182_000)
        },
    );
    assert_eq!(pkts.len(), 4);
    for (p, first) in pkts.iter().zip([0x40, 0x42, 0x44]) {
        assert_eq!((p.len(), p[24]), (524, first));
    }
    assert_eq!((pkts[3].len(), pkts[3][1] & 0x80), (40, 0x80));
}

/// The part of the C admission test that does not need a session: the count is
/// exact, so a frame can be refused before any of it is queued.
#[test]
fn exact_packet_count_and_atomic_admission() {
    let mut sender = RtpSender::new(0x1122_3344, 96, 1180);
    let mut data = Vec::new();
    for i in 0..10u8 {
        data.extend([0, 0, 0, 1, 0x41]);
        data.extend(std::iter::repeat_n(0x10 + i, 1199));
    }
    let frame = h264(&data, NalFormat::AnnexB, 90_000);
    assert_eq!(sender.packet_count(&frame), 20);

    use crate::rtp::PacketSink;
    let mut slab = PacketSlab::new();
    for _ in 0..SLAB_SLOTS - 19 {
        assert!(slab.writer(0, None, 1000).write_packet(12, |b| b.fill(0)));
    }
    assert!(sender.packet_count(&frame) as usize > slab.free_slots());
    slab.pop_front();
    assert_eq!(sender.packet_count(&frame) as usize, slab.free_slots());
    let header_len = sender.header_len();
    let offset = sender.transport_cc_offset();
    let mut sink = slab.writer(header_len, offset, 1000);
    assert_eq!(sender.packetize(&frame, 0, &mut sink), Ok(20));
    assert_eq!(slab.used(), SLAB_SLOTS);

    // An oversized frame reports more packets than the slab can ever hold.
    let mut huge = vec![0u8; 4 + (SLAB_SLOTS + 10) * 1180];
    huge[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
    let frame = h264(&huge, NalFormat::AnnexB, 180_000);
    assert!(sender.packet_count(&frame) as usize > SLAB_SLOTS);
}

fn parse_playout_delay(packet: &[u8], id: u8) -> (u16, u16) {
    let delay = crate::rtp::RtpPacket::parse(packet)
        .unwrap()
        .playout_delay(id)
        .unwrap();
    (delay.min_10ms, delay.max_10ms)
}

#[test]
fn playout_delay_follows_rtt_on_the_wire() {
    let mut sender = RtpSender::new(0x1234_5678, 104, 1180);
    sender.set_playout_delay_extension(5);
    let mut data = [0x5Au8; 36];
    data[..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
    for (i, (rtt, max)) in [(1.5, 0), (8.0, 2), (45.0, 10)].into_iter().enumerate() {
        sender.update_playout_delay(rtt);
        let frame = h264(&data, NalFormat::AnnexB, 90_000 + i as u32 * 3000);
        let pkts = run(&mut sender, frame);
        assert_eq!(pkts.len(), 1);
        assert_eq!(parse_playout_delay(&pkts[0], 5), (0, max));
    }
}

/// `test_media_clock_contract`: the audio-aware playout delay policy.
#[test]
fn playout_delay_policy_contract() {
    let mut video = RtpSender::new(123, 104, 1180);
    video.set_playout_delay_extension(5);
    let mut policy = PlayoutDelayPolicy::default();
    let mut path = PathState::default();
    let mut audio = true;
    let mut now = 10_000_000u64;

    let check = |video: &mut RtpSender, max: u16| {
        let pkts = run(
            video,
            h264(&[0, 0, 0, 1, 0x41, 0x80], NalFormat::AnnexB, 90_000),
        );
        assert_eq!(parse_playout_delay(&pkts[0], 5), (0, max));
    };
    let update = |policy: &mut PlayoutDelayPolicy,
                  video: &mut RtpSender,
                  path: &PathState,
                  audio: bool,
                  rtt: f64,
                  now: u64| policy.update(video, path, audio, rtt, now);

    update(&mut policy, &mut video, &path, audio, 1.0, now);
    check(&mut video, 0);
    policy.last_audio_send_us = now;
    for (rtt, max) in [(1.0, 8), (16.0, 11), (60.0, 20), (140.0, 35)] {
        update(&mut policy, &mut video, &path, audio, rtt, now);
        check(&mut video, max);
    }
    path.queue_delay_ms = 25.0;
    update(&mut policy, &mut video, &path, audio, 2.0, now);
    check(&mut video, 35);
    path.queue_delay_ms = 0.0;

    // Disabling audio drops the bound again (the session passes its last RTT).
    audio = false;
    update(&mut policy, &mut video, &path, audio, 0.0, now);
    check(&mut video, 0);
    update(&mut policy, &mut video, &path, audio, 16.0, now);
    check(&mut video, 0);

    audio = true;
    policy.last_audio_send_us = now;
    update(&mut policy, &mut video, &path, audio, 16.0, now);
    check(&mut video, 11);
    now += 2_000_001;
    update(&mut policy, &mut video, &path, audio, 0.0, now);
    check(&mut video, 0);
    update(&mut policy, &mut video, &path, audio, 16.0, now);
    check(&mut video, 0);
}

#[test]
fn sender_report_follows_the_media_clock() {
    let host_ns = 123_456_789_012_345u64;
    let anchor_ms = host_ns / 1_000_000;
    let now_ms = anchor_ms + 17;
    for rate in [90_000u32, 48_000] {
        let mut sender = RtpSender::new(123, 104, 1180);
        sender.set_media_clock(host_ns, rate);
        sender.last_rtp_ts = 0xDEAD_BEEF;
        sender.last_rtp_ms = now_ms;
        let anchor = ((host_ns / 1_000_000_000) * u64::from(rate)
            + (host_ns % 1_000_000_000) * u64::from(rate) / 1_000_000_000)
            as u32;
        for (i, tick) in [now_ms, now_ms + 17, now_ms + 2000].into_iter().enumerate() {
            let mut sr = [0u8; 28];
            let unix = UNIX_US + i as u64 * 10_000_000;
            assert_eq!(
                sender.build_sender_report(rate, unix, tick, &mut sr),
                Some(28)
            );
            let expected =
                anchor.wrapping_add(((tick - anchor_ms) * u64::from(rate) / 1000) as u32);
            assert_eq!(rd_be32(&sr[16..]), expected);
        }
    }
}

#[test]
fn audio_clock_contract() {
    let anchor = 123_456_789i64;
    let mut clock = AudioClock::anchored_at(anchor);
    // 24 hours of 512-sample buffers without drift.
    for buffer in 0..8_100_000u64 {
        assert_eq!(
            clock.take(512, 48_000),
            anchor + (buffer * 32_000 / 3) as i64
        );
    }
    assert_eq!(clock.take(0, 48_000), anchor + 86_400_000_000);

    let base = anchor + 90_000_000_000;
    let mut clock = AudioClock::anchored_at(base);
    let mut packet = 0i64;
    let mut accumulated = 0u64;
    for _ in 0..100_001 {
        let mut left = 512u64;
        while left > 0 {
            let take = left.min(960 - accumulated);
            let pts = clock.take(take, 48_000);
            if accumulated == 0 {
                assert_eq!(pts, base + packet * 20_000);
                packet += 1;
            }
            accumulated = (accumulated + take) % 960;
            left -= take;
        }
    }
}

#[test]
fn audio_jitter_contract() {
    let mut rtp = AudioRtpClock::default();
    let base_ts = 0xFFFF_FF00u32; // also exercises wraparound
    let jitter = [0i32, -240, 240, -180, 195, -5, 5, 120, -120, 40];
    let mut accum = 0u32;
    let mut prev_sent = 0u32;
    let mut packets = 0;
    for i in 0..200u32 {
        let noisy = base_ts
            .wrapping_add(i * 480)
            .wrapping_add_signed(jitter[i as usize % jitter.len()]);
        let reset = rtp.sync(noisy, true, accum, 960, false);
        assert_eq!(reset, i == 0);
        if reset {
            accum = 0;
        }
        accum += 480;
        if accum == 960 {
            let sent = rtp.commit(960);
            if packets > 0 {
                assert_eq!(sent.wrapping_sub(prev_sent), 960);
            }
            prev_sent = sent;
            packets += 1;
            accum = 0;
        }
    }
    assert_eq!(packets, 100);

    let jump = prev_sent.wrapping_add(960 + 3840);
    assert!(rtp.sync(jump, true, 0, 960, false));
    let after_jump = rtp.commit(960);
    assert_eq!(after_jump, jump);

    let backward = after_jump.wrapping_sub(4800);
    assert!(rtp.sync(backward, true, 0, 960, true));
    let mut accum = 0;
    let mut previous = after_jump;
    let mut sent_packets = 0;
    for i in 0..10u32 {
        assert!(!rtp.sync(backward.wrapping_add(i * 480), true, accum, 960, false));
        accum += 480;
        if accum == 960 {
            let sent = rtp.commit(960);
            assert_eq!(sent.wrapping_sub(previous) as i32, 960);
            previous = sent;
            sent_packets += 1;
            accum = 0;
        }
    }
    assert_eq!(sent_packets, 5);

    let mut clock = AudioClock::default();
    let mut last: Option<i64> = None;
    let jitter_us = [0i64, -5000, 5000, -3200, 4100, -150, 150];
    for i in 0..60i64 {
        let noisy = 10_000_000 + i * 20_000 + jitter_us[i as usize % jitter_us.len()];
        let reset = clock.sync(noisy, true, last, 48_000, 960, false);
        assert_eq!(reset, i == 0);
        let pts = clock.take(960, 48_000);
        if let Some(last) = last {
            assert_eq!(pts - last, 20_000);
            let ticks = |us: i64| (us * 48 / 1000) as u32;
            assert_eq!(ticks(pts).wrapping_sub(ticks(last)), 960);
        }
        last = Some(pts);
    }
    let mut last = last.unwrap();
    assert!(clock.sync(last + 100_000, true, Some(last), 48_000, 960, false));
    let jumped = clock.take(960, 48_000);
    assert_eq!(jumped, last + 100_000);
    last = jumped;

    let back = last - 100_000;
    assert!(clock.sync(back, true, Some(last), 48_000, 960, true));
    let mut accum = 0u64;
    let mut frame_pts = 0;
    let mut sent_packets = 0;
    for buffer in 0..16i64 {
        let lagging = back + buffer * 512 * 1_000_000 / 48_000;
        assert!(!clock.sync(lagging, true, Some(last), 48_000, 960, false));
        let mut left = 512u64;
        while left > 0 {
            let take = left.min(960 - accum);
            let pts = clock.take(take, 48_000);
            if accum == 0 {
                frame_pts = pts;
            }
            accum += take;
            left -= take;
            if accum == 960 {
                assert_eq!(frame_pts - last, 20_000);
                last = frame_pts;
                sent_packets += 1;
                accum = 0;
            }
        }
    }
    assert_eq!(sent_packets, 8);
}

#[test]
fn video_clock_contract() {
    for base in [1_000_000u64, 47_721_858_000, 95_443_717_000] {
        let offsets = [0u64, 250_000, 100_000, 100_000, 250_001, 266_667];
        let mut clock = VideoClock::default();
        let mut previous = 0;
        let mut previous_rtp = 0u32;
        for (frame, offset) in offsets.into_iter().enumerate() {
            let input = base + offset;
            let pts = clock.next_pts_us(input);
            let rtp = (pts * 9 / 100) as u32;
            assert!(pts >= input);
            if frame == 0 {
                assert_eq!(pts, input);
            } else {
                assert!(pts > previous);
                assert!(rtp.wrapping_sub(previous_rtp) as i32 > 0);
            }
            previous = pts;
            previous_rtp = rtp;
        }
        assert_eq!(previous, base + offsets[5]);
    }
}
