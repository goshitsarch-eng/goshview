use aes::Aes128;
use aes::cipher::{BlockCipherEncrypt, KeyInit};

use super::golden;
use super::*;
use crate::crypto::hmac_sha1;

/// The operations recorded in the golden vectors.
#[derive(Debug, Clone, Copy)]
pub(super) enum Op {
    ProtectRtp,
    ProtectRtcp,
    UnprotectRtp,
    UnprotectRtcp,
}

const KEY: [u8; MASTER_KEY_SALT_LEN] = [0x5A; MASTER_KEY_SALT_LEN];
const OTHER_KEY: [u8; MASTER_KEY_SALT_LEN] = [0xC3; MASTER_KEY_SALT_LEN];

fn pair() -> (SrtpSender, SrtpReceiver) {
    (SrtpSender::new(&KEY), SrtpReceiver::new(&KEY))
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn rtp_packet(ssrc: u32, seq: u16, ts: u32, csrcs: u8, extension: bool, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80 | if extension { 0x10 } else { 0 } | csrcs, 0xE8];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    for i in 0..csrcs {
        p.extend_from_slice(&[0xAA, 0xBB, 0xCC, i]);
    }
    if extension {
        // RFC 8285 one-byte form, two words.
        p.extend_from_slice(&[0xBE, 0xDE, 0, 2, 0x12, 0, 5, 0x21, 0, 1, 0, 0]);
    }
    p.extend_from_slice(payload);
    p
}

fn rtcp_packet(ssrc: u32, packet_type: u8, body: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, packet_type, 0, (body.len() / 4 + 1) as u8];
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(body);
    p
}

fn protect(
    packet: &[u8],
    room: usize,
    f: impl FnOnce(&mut [u8], usize) -> Result<usize, SrtpError>,
) -> Result<Vec<u8>, SrtpError> {
    let mut buf = packet.to_vec();
    buf.resize(packet.len() + room, 0);
    let len = f(&mut buf, packet.len())?;
    buf.truncate(len);
    Ok(buf)
}

fn protect_rtp(sender: &mut SrtpSender, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
    protect(packet, RTP_OVERHEAD, |buf, len| {
        sender.protect_rtp(buf, len)
    })
}

fn protect_rtcp(sender: &mut SrtpSender, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
    protect(packet, RTCP_OVERHEAD, |buf, len| {
        sender.protect_rtcp(buf, len)
    })
}

fn unprotect(
    packet: &[u8],
    f: impl FnOnce(&mut [u8]) -> Result<usize, SrtpError>,
) -> Result<Vec<u8>, SrtpError> {
    let mut buf = packet.to_vec();
    match f(&mut buf) {
        Ok(len) => {
            buf.truncate(len);
            Ok(buf)
        }
        Err(error) => {
            assert_eq!(buf, packet, "a refused packet must be left untouched");
            Err(error)
        }
    }
}

fn unprotect_rtp(receiver: &mut SrtpReceiver, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
    unprotect(packet, |buf| receiver.unprotect_rtp(buf))
}

fn unprotect_rtcp(receiver: &mut SrtpReceiver, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
    unprotect(packet, |buf| receiver.unprotect_rtcp(buf))
}

/// AES-128-CTR built from the block cipher, independent of the `ctr` crate.
fn reference_ctr(key: &[u8], iv: [u8; 16], data: &mut [u8]) {
    let aes = Aes128::new_from_slice(key).unwrap();
    let mut counter = u128::from_be_bytes(iv);
    for chunk in data.chunks_mut(16) {
        let mut block = counter.to_be_bytes().into();
        aes.encrypt_block(&mut block);
        for (byte, key_byte) in chunk.iter_mut().zip(block) {
            *byte ^= key_byte;
        }
        counter = counter.wrapping_add(1);
    }
}

#[test]
fn round_trips_and_refuses_tampering_and_replay() {
    let (mut tx, mut rx) = pair();
    let rtp = rtp_packet(0x1234_5678, 1, 0, 0, false, b"Hello TailRTC SRTP!");
    let protected = protect_rtp(&mut tx, &rtp).unwrap();
    assert_eq!(protected.len(), rtp.len() + 10);
    assert_ne!(protected[12..rtp.len()], rtp[12..]);

    let mut bad = protected.clone();
    *bad.last_mut().unwrap() ^= 0xFF;
    assert_eq!(unprotect_rtp(&mut rx, &bad), Err(SrtpError::Authentication));
    assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), rtp);
    assert_eq!(unprotect_rtp(&mut rx, &protected), Err(SrtpError::Replay));

    let rtcp = rtcp_packet(0x1234_5678, 200, &[0; 20]);
    let protected = protect_rtcp(&mut tx, &rtcp).unwrap();
    let mut bad = protected.clone();
    *bad.last_mut().unwrap() ^= 0x80;
    assert_eq!(
        unprotect_rtcp(&mut rx, &bad),
        Err(SrtpError::Authentication)
    );
    assert_eq!(unprotect_rtcp(&mut rx, &protected).unwrap(), rtcp);
}

#[test]
fn keys_must_match() {
    let mut tx = SrtpSender::new(&KEY);
    let mut rx = SrtpReceiver::new(&OTHER_KEY);
    let rtp = protect_rtp(&mut tx, &rtp_packet(1, 1, 1, 0, false, b"x")).unwrap();
    assert_eq!(unprotect_rtp(&mut rx, &rtp), Err(SrtpError::Authentication));
    let rtcp = protect_rtcp(&mut tx, &rtcp_packet(1, 200, &[0; 4])).unwrap();
    assert_eq!(
        unprotect_rtcp(&mut rx, &rtcp),
        Err(SrtpError::Authentication)
    );
}

/// RFC 3711 Appendix B.3 key derivation, checked through the packet output.
#[test]
fn rfc3711_key_derivation_vector() {
    let master = hex("e1f97a0d3e018be0d64fa32c06de41390ec675ad498afeebb6960b3aabe6");
    let k_e = hex("c61e7a93744f39ee10734afe3ff7a087");
    let k_a = hex("cebe321f6ff7716b6fd4ab49af256a156d38baa4");
    let k_s = hex("30cbbc08863d8c85d49db34a9ae1");
    let master: [u8; MASTER_KEY_SALT_LEN] = master.try_into().unwrap();
    let mut tx = SrtpSender::new(&master);
    let mut rx = SrtpReceiver::new(&master);

    let plain = rtp_packet(0xCAFE_BABE, 0x1234, 0xDECA_DE00, 0, false, &[0xAB; 16]);
    assert_eq!(plain.len(), 28);

    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(&k_s);
    for (byte, x) in iv[4..8].iter_mut().zip([0xCA, 0xFE, 0xBA, 0xBE]) {
        *byte ^= x;
    }
    iv[12] ^= 0x12;
    iv[13] ^= 0x34;
    let mut expected = plain.clone();
    reference_ctr(&k_e, iv, &mut expected[12..]);
    let mut authenticated = expected.clone();
    authenticated.extend_from_slice(&[0; 4]);
    expected.extend_from_slice(&hmac_sha1(&k_a, &authenticated)[..10]);

    let protected = protect_rtp(&mut tx, &plain).unwrap();
    assert_eq!(protected, expected);
    assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), plain);
}

#[test]
fn leaves_csrcs_and_extension_in_the_clear() {
    let (mut tx, mut rx) = pair();
    let payload = b"CSRC + RFC 8285 extension payload!\0";
    let plain = rtp_packet(0x1122_3344, 42, 90000, 2, true, payload);
    assert_eq!(plain.len(), 32 + payload.len());
    let protected = protect_rtp(&mut tx, &plain).unwrap();
    assert_eq!(protected.len(), plain.len() + 10);
    assert_eq!(protected[..32], plain[..32]);
    assert_ne!(protected[32..plain.len()], plain[32..]);
    assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), plain);
}

#[test]
fn handles_header_only_packets() {
    let (mut tx, mut rx) = pair();
    let plain = rtp_packet(0x1122_3344, 43, 93000, 0, false, &[]);
    let protected = protect_rtp(&mut tx, &plain).unwrap();
    assert_eq!(protected.len(), 22);
    assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), plain);
}

#[test]
fn rejects_malformed_rtp_headers() {
    let (mut tx, mut rx) = pair();
    let mut bad = [0u8; 34];
    for (first, words) in [(0x40, 0), (0x8F, 0), (0x90, 0x20)] {
        bad[0] = first;
        bad[15] = words;
        assert_eq!(
            tx.protect_rtp(&mut bad, 24),
            Err(SrtpError::Malformed),
            "{first:#x}"
        );
        assert_eq!(rx.unprotect_rtp(&mut bad), Err(SrtpError::Malformed));
    }
    bad[0] = 0x80;
    assert_eq!(tx.protect_rtp(&mut bad, 11), Err(SrtpError::Malformed));
    assert_eq!(rx.unprotect_rtp(&mut bad[..21]), Err(SrtpError::Malformed));
}

#[test]
fn needs_room_for_the_trailer() {
    let (mut tx, _) = pair();
    let mut buf = rtp_packet(1, 1, 1, 0, false, &[0; 8]);
    let len = buf.len();
    buf.resize(len + 9, 0);
    assert_eq!(
        tx.protect_rtp(&mut buf, len),
        Err(SrtpError::BufferTooSmall)
    );
    assert_eq!(
        tx.protect_rtp(&mut buf, usize::MAX),
        Err(SrtpError::BufferTooSmall)
    );
    let mut buf = rtcp_packet(1, 200, &[0; 8]);
    let len = buf.len();
    buf.resize(len + 13, 0);
    assert_eq!(
        tx.protect_rtcp(&mut buf, len),
        Err(SrtpError::BufferTooSmall)
    );
    // Neither attempt consumed the packet index.
    buf.push(0);
    assert_eq!(tx.protect_rtcp(&mut buf, len), Ok(len + 14));
}

#[test]
fn follows_the_rollover_counter_across_sequence_wrap() {
    let (mut tx, mut rx) = pair();
    let ssrc = 0x2233_4455;
    let late = rtp_packet(ssrc, 65533, 1000, 0, false, b"delayed-pre-wrap");
    let late_protected = protect_rtp(&mut tx, &late).unwrap();

    let mut wrapped = Vec::new();
    for (i, seq) in [65534, 65535, 0, 1].into_iter().enumerate() {
        let plain = rtp_packet(ssrc, seq, 2000 + i as u32 * 3000, 0, false, &[0x30; 16]);
        let protected = protect_rtp(&mut tx, &plain).unwrap();
        assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), plain);
        if seq == 0 {
            wrapped = protected;
        }
    }
    assert_eq!(unprotect_rtp(&mut rx, &late_protected).unwrap(), late);

    // A receiver that never saw the wrap still expects a rollover counter of 0.
    let mut fresh = SrtpReceiver::new(&KEY);
    assert_eq!(
        unprotect_rtp(&mut fresh, &wrapped),
        Err(SrtpError::Authentication)
    );
}

#[test]
fn enforces_the_replay_window() {
    let (mut tx, mut rx) = pair();
    let plain: Vec<Vec<u8>> = (0..65)
        .map(|i| {
            rtp_packet(
                0x3344_5566,
                99 + i,
                5000 + u32::from(i),
                0,
                false,
                &[i as u8; 8],
            )
        })
        .collect();
    let sent: Vec<Vec<u8>> = plain
        .iter()
        .map(|p| protect_rtp(&mut tx, p).unwrap())
        .collect();

    assert_eq!(unprotect_rtp(&mut rx, &sent[64]).unwrap(), plain[64]);
    assert_eq!(unprotect_rtp(&mut rx, &sent[64]), Err(SrtpError::Replay));
    // 64 behind the highest is outside the window, 63 behind is inside.
    assert_eq!(unprotect_rtp(&mut rx, &sent[0]), Err(SrtpError::Replay));
    assert_eq!(unprotect_rtp(&mut rx, &sent[1]).unwrap(), plain[1]);
    assert_eq!(unprotect_rtp(&mut rx, &sent[1]), Err(SrtpError::Replay));
    for i in [31, 63, 2] {
        assert_eq!(unprotect_rtp(&mut rx, &sent[i]).unwrap(), plain[i]);
    }
}

#[test]
fn tampering_does_not_disturb_replay_state() {
    let (mut tx, mut rx) = pair();
    let plain = rtp_packet(0x4455_6677, 200, 12345, 0, false, b"tamper-integrity-check");
    let protected = protect_rtp(&mut tx, &plain).unwrap();
    for (index, bit) in [(5, 0x01), (12, 0x80), (protected.len() - 1, 0x01)] {
        let mut copy = protected.clone();
        copy[index] ^= bit;
        assert_eq!(
            unprotect_rtp(&mut rx, &copy),
            Err(SrtpError::Authentication)
        );
    }
    assert_eq!(unprotect_rtp(&mut rx, &protected).unwrap(), plain);
}

#[test]
fn srtcp_authenticates_and_refuses_replay() {
    let (mut tx, mut rx) = pair();
    let plain: Vec<Vec<u8>> = (0..66u8)
        .map(|i| {
            let body: Vec<u8> = (8..28).map(|b| i.wrapping_add(b)).collect();
            rtcp_packet(0x5566_7788, 200, &body)
        })
        .collect();
    let sent: Vec<Vec<u8>> = plain
        .iter()
        .map(|p| protect_rtcp(&mut tx, p).unwrap())
        .collect();
    for (i, (packet, plain)) in sent.iter().zip(&plain).enumerate() {
        assert_eq!(packet.len(), 28 + 4 + 10);
        assert_eq!(packet[..8], plain[..8]);
        assert_ne!(packet[8..28], plain[8..]);
        assert_eq!(rd_be32(&packet[28..]), 0x8000_0000 | i as u32);
    }

    for (index, bit) in [(1, 0x01), (10, 0x40), (31, 0x01), (41, 0x80)] {
        let mut bad = sent[0].clone();
        bad[index] ^= bit;
        assert_eq!(
            unprotect_rtcp(&mut rx, &bad),
            Err(SrtpError::Authentication)
        );
    }

    assert_eq!(unprotect_rtcp(&mut rx, &sent[65]).unwrap(), plain[65]);
    assert_eq!(unprotect_rtcp(&mut rx, &sent[65]), Err(SrtpError::Replay));
    assert_eq!(unprotect_rtcp(&mut rx, &sent[1]), Err(SrtpError::Replay));
    assert_eq!(unprotect_rtcp(&mut rx, &sent[2]).unwrap(), plain[2]);
    assert_eq!(unprotect_rtcp(&mut rx, &sent[2]), Err(SrtpError::Replay));
}

#[test]
fn never_protects_an_rtp_index_twice() {
    let (mut tx, _) = pair();
    protect_rtp(&mut tx, &rtp_packet(0xDEAD_BEEF, 42, 0, 0, false, b"first")).unwrap();
    let again = rtp_packet(0xDEAD_BEEF, 42, 0, 0, false, b"second");
    assert_eq!(protect_rtp(&mut tx, &again), Err(SrtpError::Replay));
}

#[test]
fn refuses_unencrypted_srtcp() {
    let (mut tx, mut rx) = pair();
    // The SRTCP authentication key is label 4 of the derivation.
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(&KEY[16..]);
    iv[7] ^= 0x04;
    let mut k_a = [0u8; 20];
    reference_ctr(&KEY[..16], iv, &mut k_a);

    let mut clear = rtcp_packet(0x3344_5566, 201, b"PLAIN_RTCP_BODY!");
    clear.extend_from_slice(&1u32.to_be_bytes());
    let tag = hmac_sha1(&k_a, &clear);
    clear.extend_from_slice(&tag[..10]);
    assert_eq!(
        unprotect_rtcp(&mut rx, &clear),
        Err(SrtpError::NotEncrypted)
    );

    let plain = rtcp_packet(0x3344_5566, 201, b"ENCR_RTCP_BODY!!");
    let protected = protect_rtcp(&mut tx, &plain).unwrap();
    assert_eq!(unprotect_rtcp(&mut rx, &protected).unwrap(), plain);
}

#[test]
fn tracks_at_most_16_streams_each() {
    let (mut tx, mut rx) = pair();
    let mut other = SrtpSender::new(&KEY);
    for ssrc in 0..16 {
        let rtp = protect_rtp(&mut tx, &rtp_packet(ssrc, 1, 1, 0, false, b"x")).unwrap();
        unprotect_rtp(&mut rx, &rtp).unwrap();
        let rtcp = protect_rtcp(&mut tx, &rtcp_packet(ssrc, 200, &[0; 4])).unwrap();
        unprotect_rtcp(&mut rx, &rtcp).unwrap();
    }
    let rtp = rtp_packet(16, 1, 1, 0, false, b"x");
    let rtcp = rtcp_packet(16, 200, &[0; 4]);
    assert_eq!(protect_rtp(&mut tx, &rtp), Err(SrtpError::TooManyStreams));
    assert_eq!(protect_rtcp(&mut tx, &rtcp), Err(SrtpError::TooManyStreams));
    let rtp = protect_rtp(&mut other, &rtp).unwrap();
    let rtcp = protect_rtcp(&mut other, &rtcp).unwrap();
    assert_eq!(unprotect_rtp(&mut rx, &rtp), Err(SrtpError::TooManyStreams));
    assert_eq!(
        unprotect_rtcp(&mut rx, &rtcp),
        Err(SrtpError::TooManyStreams)
    );
    // Known streams carry on.
    let next = protect_rtp(&mut tx, &rtp_packet(3, 2, 2, 0, false, b"y")).unwrap();
    unprotect_rtp(&mut rx, &next).unwrap();
}

#[test]
fn forged_packets_do_not_occupy_stream_slots() {
    let (mut tx, mut rx) = pair();
    for ssrc in 0..100 {
        let mut forged = rtp_packet(ssrc, 1, 1, 0, false, &[0; 14]);
        assert_eq!(
            rx.unprotect_rtp(&mut forged),
            Err(SrtpError::Authentication)
        );
    }
    let real = protect_rtp(&mut tx, &rtp_packet(500, 1, 1, 0, false, b"x")).unwrap();
    unprotect_rtp(&mut rx, &real).unwrap();
}

#[test]
fn stops_at_the_last_srtcp_index() {
    let (mut tx, mut rx) = pair();
    tx.rtcp_streams.set(7, 0x7FFF_FFFF);
    let plain = rtcp_packet(7, 200, &[1; 4]);
    let last = protect_rtcp(&mut tx, &plain).unwrap();
    assert_eq!(unprotect_rtcp(&mut rx, &last).unwrap(), plain);
    assert_eq!(
        protect_rtcp(&mut tx, &plain),
        Err(SrtpError::IndexExhausted)
    );
}

#[test]
fn matches_c_call_for_call() {
    let key: [u8; MASTER_KEY_SALT_LEN] = hex(golden::KEY).try_into().unwrap();
    let mut tx = SrtpSender::new(&key);
    let mut rx = SrtpReceiver::new(&key);
    for (call, &(op, input, output)) in golden::OPS.iter().enumerate() {
        let input = hex(input);
        let result = match op {
            Op::ProtectRtp => protect(&input, 64, |buf, len| tx.protect_rtp(buf, len)),
            Op::ProtectRtcp => protect(&input, 64, |buf, len| tx.protect_rtcp(buf, len)),
            Op::UnprotectRtp => unprotect_rtp(&mut rx, &input),
            Op::UnprotectRtcp => unprotect_rtcp(&mut rx, &input),
        };
        assert_eq!(result.ok(), output.map(hex), "call {call}: {op:?}");
    }
}
