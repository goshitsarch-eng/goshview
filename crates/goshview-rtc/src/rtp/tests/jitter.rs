use crate::rtp::jitter::{Insert, JitterBuffer, JitterConfig};

fn put(b: &mut JitterBuffer, seq: u16, now: u64) -> Insert {
    b.insert(seq, 0, false, &seq.to_be_bytes(), false, now)
}

fn drain(b: &mut JitterBuffer) -> Vec<u16> {
    let mut out = Vec::new();
    while let Some(p) = b.pop() {
        assert_eq!(p.payload, p.seq.to_be_bytes());
        out.push(p.seq);
    }
    out
}

fn video() -> JitterBuffer {
    JitterBuffer::new(JitterConfig::default())
}

#[test]
fn releases_in_order() {
    let mut b = video();
    assert_eq!(put(&mut b, 10, 0), Insert::Queued);
    assert_eq!(drain(&mut b), [10]);
    put(&mut b, 12, 0);
    assert!(b.has_gap());
    assert_eq!(drain(&mut b), [0u16; 0]);
    assert_eq!(put(&mut b, 12, 0), Insert::Duplicate);
    put(&mut b, 11, 0);
    assert_eq!(drain(&mut b), [11, 12]);
    assert!(!b.has_gap());
    assert_eq!(put(&mut b, 11, 0), Insert::Late);
    assert_eq!(put(&mut b, 12, 0), Insert::Late);
    assert_eq!(b.next_timeout_us(), None);
}

#[test]
fn nacks_then_repeats_after_an_rtt() {
    let mut b = video();
    b.set_rtt_us(40_000);
    put(&mut b, 1, 0);
    drain(&mut b);
    put(&mut b, 4, 1000);
    assert!(b.poll(1000).nacks.is_empty()); // reordering tolerance
    assert_eq!(b.next_timeout_us(), Some(6000));
    assert_eq!(b.poll(6000).nacks, [2, 3]);
    assert!(b.poll(40_000).nacks.is_empty());
    assert_eq!(b.next_timeout_us(), Some(56_000)); // 6 ms + 1.25 RTT
    assert_eq!(b.poll(56_000).nacks, [2, 3]);
    assert_eq!(b.insert(2, 0, false, &[0, 2], true, 60_000), Insert::Queued);
    assert_eq!(drain(&mut b), [2]);
    assert_eq!(b.poll(110_000).nacks, [3]);
}

#[test]
fn gives_up_after_the_maximum_wait() {
    let mut b = video();
    put(&mut b, 1, 0);
    drain(&mut b);
    put(&mut b, 5, 0);
    assert!(!b.poll(199_999).gave_up);
    let out = b.poll(200_000);
    assert!(out.gave_up && out.nacks.is_empty());
    assert_eq!(drain(&mut b), [5]);
    assert_eq!(put(&mut b, 2, 200_001), Insert::Late);
}

#[test]
fn gives_up_after_the_last_nack() {
    let mut b = JitterBuffer::new(JitterConfig {
        max_nacks: 2,
        max_wait_us: 10_000_000,
        ..JitterConfig::default()
    });
    b.set_rtt_us(16_000);
    put(&mut b, 1, 0);
    drain(&mut b);
    put(&mut b, 3, 0);
    assert_eq!(b.poll(5_000).nacks, [2]);
    assert_eq!(b.poll(25_000).nacks, [2]);
    assert!(!b.poll(44_999).gave_up);
    assert_eq!(b.next_timeout_us(), Some(45_000));
    assert!(b.poll(45_000).gave_up);
    assert_eq!(drain(&mut b), [3]);
}

#[test]
fn tracks_gaps_across_wraparound() {
    let mut b = video();
    put(&mut b, 65533, 0);
    assert_eq!(drain(&mut b), [65533]);
    put(&mut b, 2, 0);
    assert_eq!(b.poll(5000).nacks, [65534, 65535, 0, 1]);
    for seq in [0, 65535, 1, 65534] {
        assert_eq!(put(&mut b, seq, 6000), Insert::Queued);
    }
    assert_eq!(drain(&mut b), [65534, 65535, 0, 1, 2]);
}

#[test]
fn honours_reordering_at_the_start() {
    let mut b = video();
    put(&mut b, 1, 0);
    assert_eq!(put(&mut b, 65534, 0), Insert::Queued);
    assert_eq!(b.poll(5000).nacks, [65535, 0]);
    put(&mut b, 65535, 5000);
    put(&mut b, 0, 5000);
    assert_eq!(drain(&mut b), [65534, 65535, 0, 1]);
}

#[test]
fn is_bounded() {
    let mut b = JitterBuffer::new(JitterConfig {
        capacity: 16,
        ..JitterConfig::default()
    });
    put(&mut b, 0, 0);
    drain(&mut b);
    for seq in 2..17 {
        assert_eq!(put(&mut b, seq, 0), Insert::Queued);
    }
    assert_eq!(put(&mut b, 17, 0), Insert::Overflow);
    assert_eq!(drain(&mut b), [17]);
    assert!(!b.has_gap());
    assert_eq!(put(&mut b, 2000, 0), Insert::Overflow);
    assert_eq!(drain(&mut b), [2000]);
    assert_eq!(
        b.insert(2001, 0, false, &[0; 4096], false, 0),
        Insert::Oversized
    );
}

#[test]
fn resynchronises_after_a_restart() {
    let mut b = video();
    put(&mut b, 100, 0);
    drain(&mut b);
    assert_eq!(put(&mut b, 40_000, 0), Insert::Late);
    assert_eq!(put(&mut b, 101, 0), Insert::Queued);
    assert_eq!(drain(&mut b), [101]);
    assert_eq!(put(&mut b, 40_000, 0), Insert::Late);
    assert_eq!(put(&mut b, 40_001, 0), Insert::Restarted);
    assert_eq!(drain(&mut b), [40_001]);
    // A stray retransmission never moves the window.
    assert_eq!(b.insert(9, 0, false, &[0, 9], true, 0), Insert::Late);
    assert_eq!(b.insert(10, 0, false, &[0, 10], true, 0), Insert::Late);
}

#[test]
fn audio_waits_briefly_and_never_nacks() {
    let mut b = JitterBuffer::new(JitterConfig::audio());
    b.set_rtt_us(500_000);
    put(&mut b, 1, 0);
    drain(&mut b);
    put(&mut b, 3, 1000);
    assert_eq!(b.next_timeout_us(), Some(61_000));
    let out = b.poll(60_999);
    assert!(!out.gave_up && out.nacks.is_empty());
    assert!(b.poll(61_000).gave_up);
    assert_eq!(drain(&mut b), [3]);
}

#[test]
fn learns_the_rtt_from_retransmissions() {
    let mut b = video();
    let start = b.rtt_us();
    put(&mut b, 1, 0);
    drain(&mut b);
    put(&mut b, 3, 0);
    b.poll(5000);
    b.insert(2, 0, false, &[0, 2], true, 85_000);
    assert_eq!(b.rtt_us(), (start * 7 + 80_000) / 8);
}
