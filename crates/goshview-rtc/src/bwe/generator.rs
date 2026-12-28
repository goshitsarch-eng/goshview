//! Receive side of transport-wide congestion control: record when each packet
//! arrived and report it back to the sender as RTCP feedback
//! (draft-holmer-rmcat-transport-wide-cc-extensions-01).
//!
//! The encoding choices follow libwebrtc, which produced the feedback the
//! estimator was tuned against.

use super::feedback::{
    DELTA_US, HEADER_LEN, MAX_STATUS_COUNT, REFERENCE_US, RTCP_FMT_TRANSPORT_CC, RTCP_PT_RTPFB,
};
use crate::wire::{wr_be16, wr_be32};

/// How often feedback is sent while packets are arriving.
pub const DEFAULT_FEEDBACK_INTERVAL_US: i64 = 50_000;
/// Largest RTCP message produced, leaving room for SRTCP, UDP and tunnel
/// overhead within a normal MTU.
pub const DEFAULT_MAX_FEEDBACK_LEN: usize = 1200;
/// Smallest limit that still fits a header, two chunks and one delta.
const MIN_FEEDBACK_LEN: usize = 28;

/// Arrivals kept for reporting. A power of two, at least [`MAX_STATUS_COUNT`].
const HISTORY: i64 = 8192;

const SYMBOL_LOST: u8 = 0;
const SYMBOL_SMALL: u8 = 1;
const SYMBOL_LARGE: u8 = 2;

const ONE_BIT_CAPACITY: usize = 14;
const TWO_BIT_CAPACITY: usize = 7;
const RUN_CAPACITY: usize = 0x1FFF;

#[derive(Debug, Clone, Copy)]
struct Arrival {
    /// Unwrapped sequence number.
    seq: i64,
    at_us: i64,
}

/// Builds the transport-cc feedback for one incoming transport.
///
/// Create a new one for each transport session: sequence numbers are expected
/// to continue, not to restart.
#[derive(Debug, Clone)]
pub struct TwccFeedbackGenerator {
    sender_ssrc: u32,
    media_ssrc: u32,
    interval_us: i64,
    max_packet_len: usize,

    /// Indexed by sequence number modulo [`HISTORY`]; a slot is current only
    /// if its `seq` matches.
    history: Vec<Option<Arrival>>,
    /// Highest unwrapped sequence number received.
    newest: Option<i64>,
    /// First sequence number the next feedback reports.
    next_to_report: i64,
    /// Arrival time of the oldest packet not yet reported.
    pending_since_us: Option<i64>,
    last_feedback_us: Option<i64>,
    feedback_count: u8,
}

impl TwccFeedbackGenerator {
    /// `sender_ssrc` identifies this receiver in the messages; `media_ssrc`
    /// is the SSRC of the stream being reported on.
    pub fn new(sender_ssrc: u32, media_ssrc: u32) -> Self {
        Self {
            sender_ssrc,
            media_ssrc,
            interval_us: DEFAULT_FEEDBACK_INTERVAL_US,
            max_packet_len: DEFAULT_MAX_FEEDBACK_LEN,
            history: vec![None; HISTORY as usize],
            newest: None,
            next_to_report: 0,
            pending_since_us: None,
            last_feedback_us: None,
            feedback_count: 0,
        }
    }

    pub fn set_media_ssrc(&mut self, media_ssrc: u32) {
        self.media_ssrc = media_ssrc;
    }

    pub fn set_interval_us(&mut self, interval_us: i64) {
        self.interval_us = interval_us.max(0);
    }

    /// Limits the size of each RTCP message. Values too small to hold a report
    /// are raised to the smallest that can.
    pub fn set_max_packet_len(&mut self, len: usize) {
        self.max_packet_len = len.max(MIN_FEEDBACK_LEN);
    }

    /// Records the arrival of the packet carrying transport sequence number
    /// `twcc_seq`, at `arrival_us` on the same clock as [`poll`](Self::poll).
    /// Duplicates keep their first arrival time.
    pub fn on_packet_received(&mut self, twcc_seq: u16, arrival_us: i64) {
        let seq = self.unwrap_seq(twcc_seq);
        if self.arrival(seq).is_some() {
            return;
        }
        self.history[slot(seq)] = Some(Arrival {
            seq,
            at_us: arrival_us,
        });

        // A late packet moves the report back, so that the sender learns it
        // was not lost after all.
        if self.newest.is_none() || seq < self.next_to_report {
            self.next_to_report = seq;
        }
        let newest = self.newest.map_or(seq, |newest| newest.max(seq));
        self.newest = Some(newest);
        self.next_to_report = self.next_to_report.max(newest - HISTORY + 1);
        self.pending_since_us.get_or_insert(arrival_us);
    }

    /// When [`poll`](Self::poll) will next have something to return, or `None`
    /// while nothing new has arrived.
    pub fn next_deadline_us(&self) -> Option<i64> {
        let pending_since = self.pending_since_us?;
        Some(match self.last_feedback_us {
            Some(last) => last.saturating_add(self.interval_us),
            None => pending_since,
        })
    }

    /// Returns the feedback messages due at `now_us`, usually one and often
    /// none. Each is a whole RTCP message, to be protected and sent. When
    /// there are several, put each in its own packet: TailRTC's RTCP reader
    /// acts on only the last feedback message of a compound packet.
    pub fn poll(&mut self, now_us: i64) -> Vec<Vec<u8>> {
        match self.next_deadline_us() {
            Some(deadline) if now_us >= deadline => {
                self.last_feedback_us = Some(now_us);
                self.build()
            }
            _ => Vec::new(),
        }
    }

    fn unwrap_seq(&self, twcc_seq: u16) -> i64 {
        // Start one cycle up so reordering cannot go below zero.
        let Some(newest) = self.newest else {
            return i64::from(twcc_seq) + 0x1_0000;
        };
        // Reordering reaches back less than HISTORY packets. Anything further
        // is a jump forward, as after an outage in which the sender carried on.
        let ahead = i64::from(twcc_seq.wrapping_sub(newest as u16));
        if ahead > 0x1_0000 - HISTORY {
            newest + ahead - 0x1_0000
        } else {
            newest + ahead
        }
    }

    fn arrival(&self, seq: i64) -> Option<i64> {
        self.history[slot(seq)]
            .filter(|a| a.seq == seq)
            .map(|a| a.at_us)
    }

    fn build(&mut self) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        let Some(newest) = self.newest else {
            return messages;
        };
        let end = newest + 1;
        let mut next = self.next_to_report;

        while let Some((first, first_us)) =
            (next..end).find_map(|seq| self.arrival(seq).map(|at| (seq, at)))
        {
            // Losses from longer ago than one message can describe are dropped.
            let base = next.max(first - (MAX_STATUS_COUNT as i64 - 1));
            let reference = first_us.div_euclid(REFERENCE_US);
            let mut builder = Builder::new(reference * REFERENCE_US, self.max_packet_len);
            next = base;
            for seq in first..end {
                let Some(at_us) = self.arrival(seq) else {
                    continue;
                };
                if !builder.add_received((seq - next) as usize, at_us) {
                    break;
                }
                next = seq + 1;
            }
            // The first packet of a message always fits.
            debug_assert!(next > first);
            messages.push(builder.finish(
                self.sender_ssrc,
                self.media_ssrc,
                base as u16,
                reference,
                self.feedback_count,
            ));
            self.feedback_count = self.feedback_count.wrapping_add(1);
        }

        self.next_to_report = end;
        self.pending_since_us = None;
        messages
    }
}

fn slot(seq: i64) -> usize {
    seq.rem_euclid(HISTORY) as usize
}

/// The status symbols not yet written out as a chunk.
#[derive(Debug, Clone, Copy)]
struct PendingChunk {
    /// The first symbols; a run longer than this repeats `symbols[0]`.
    symbols: [u8; ONE_BIT_CAPACITY],
    len: usize,
    all_same: bool,
    has_large: bool,
}

impl PendingChunk {
    const EMPTY: Self = Self {
        symbols: [0; ONE_BIT_CAPACITY],
        len: 0,
        all_same: true,
        has_large: false,
    };

    fn can_add(&self, symbol: u8) -> bool {
        self.len < TWO_BIT_CAPACITY
            || (self.len < ONE_BIT_CAPACITY && !self.has_large && symbol != SYMBOL_LARGE)
            || (self.len < RUN_CAPACITY && self.all_same && self.symbols[0] == symbol)
    }

    fn add(&mut self, symbol: u8) {
        if self.len < ONE_BIT_CAPACITY {
            self.symbols[self.len] = symbol;
        }
        self.len += 1;
        self.all_same &= symbol == self.symbols[0];
        self.has_large |= symbol == SYMBOL_LARGE;
    }

    /// Writes out one chunk to make room, when [`can_add`](Self::can_add)
    /// said no.
    fn emit(&mut self) -> u16 {
        if self.all_same {
            let chunk = self.run_length();
            *self = Self::EMPTY;
            chunk
        } else if self.len == ONE_BIT_CAPACITY {
            let chunk = self.one_bit();
            *self = Self::EMPTY;
            chunk
        } else {
            let chunk = self.two_bit(TWO_BIT_CAPACITY);
            let mut rest = Self::EMPTY;
            for &symbol in &self.symbols[TWO_BIT_CAPACITY..self.len] {
                rest.add(symbol);
            }
            *self = rest;
            chunk
        }
    }

    /// The chunk for whatever is left at the end of a message.
    fn last(&self) -> u16 {
        if self.all_same {
            self.run_length()
        } else if self.len <= TWO_BIT_CAPACITY {
            self.two_bit(self.len)
        } else {
            self.one_bit()
        }
    }

    fn run_length(&self) -> u16 {
        (u16::from(self.symbols[0]) << 13) | self.len as u16
    }

    fn one_bit(&self) -> u16 {
        self.symbols[..self.len]
            .iter()
            .enumerate()
            .fold(0x8000, |chunk, (i, &s)| chunk | (u16::from(s) << (13 - i)))
    }

    fn two_bit(&self, len: usize) -> u16 {
        self.symbols[..len]
            .iter()
            .enumerate()
            .fold(0xC000, |chunk, (i, &s)| {
                chunk | (u16::from(s) << (12 - 2 * i))
            })
    }
}

/// One feedback message under construction.
struct Builder {
    max_len: usize,
    chunks: Vec<u16>,
    pending: PendingChunk,
    deltas: Vec<u8>,
    count: usize,
    /// Arrival time of the last packet as the sender will reconstruct it, so
    /// that rounding does not accumulate.
    last_us: i64,
}

impl Builder {
    fn new(reference_us: i64, max_len: usize) -> Self {
        Self {
            max_len,
            chunks: Vec::new(),
            pending: PendingChunk::EMPTY,
            deltas: Vec::new(),
            count: 0,
            last_us: reference_us,
        }
    }

    fn push_symbol(&mut self, symbol: u8) {
        if !self.pending.can_add(symbol) {
            let chunk = self.pending.emit();
            self.chunks.push(chunk);
        }
        self.pending.add(symbol);
        self.count += 1;
    }

    /// Length of the finished message before padding.
    fn len(&self) -> usize {
        let chunks = self.chunks.len() + usize::from(self.pending.len > 0);
        HEADER_LEN + 2 * chunks + self.deltas.len()
    }

    /// Appends `lost` missing packets and then one received at `at_us`.
    /// Returns false, adding nothing, if they do not fit in this message.
    fn add_received(&mut self, lost: usize, at_us: i64) -> bool {
        if self.count + lost + 1 > MAX_STATUS_COUNT {
            return false;
        }
        let delta_us = at_us - self.last_us;
        let half = if delta_us < 0 {
            -DELTA_US / 2
        } else {
            DELTA_US / 2
        };
        let Ok(ticks) = i16::try_from((delta_us + half) / DELTA_US) else {
            return false;
        };

        let (chunks_len, pending, count, deltas_len) = (
            self.chunks.len(),
            self.pending,
            self.count,
            self.deltas.len(),
        );
        for _ in 0..lost {
            self.push_symbol(SYMBOL_LOST);
        }
        if let Ok(small) = u8::try_from(ticks) {
            self.push_symbol(SYMBOL_SMALL);
            self.deltas.push(small);
        } else {
            self.push_symbol(SYMBOL_LARGE);
            self.deltas.extend_from_slice(&ticks.to_be_bytes());
        }

        if self.len().next_multiple_of(4) > self.max_len {
            self.chunks.truncate(chunks_len);
            self.pending = pending;
            self.count = count;
            self.deltas.truncate(deltas_len);
            return false;
        }
        self.last_us += i64::from(ticks) * DELTA_US;
        true
    }

    fn finish(
        mut self,
        sender_ssrc: u32,
        media_ssrc: u32,
        base_seq: u16,
        reference: i64,
        feedback_count: u8,
    ) -> Vec<u8> {
        if self.pending.len > 0 {
            self.chunks.push(self.pending.last());
        }
        let unpadded = HEADER_LEN + 2 * self.chunks.len() + self.deltas.len();
        let len = unpadded.next_multiple_of(4);
        let padding = len - unpadded;

        let mut msg = Vec::with_capacity(len);
        msg.resize(HEADER_LEN, 0);
        msg[0] = 0x80 | RTCP_FMT_TRANSPORT_CC;
        msg[1] = RTCP_PT_RTPFB;
        // Limited by MAX_STATUS_COUNT to far below 65536 words.
        wr_be16(&mut msg[2..], (len / 4 - 1) as u16);
        wr_be32(&mut msg[4..], sender_ssrc);
        wr_be32(&mut msg[8..], media_ssrc);
        wr_be16(&mut msg[12..], base_seq);
        wr_be16(&mut msg[14..], self.count as u16);
        msg[16..19].copy_from_slice(&(reference as u32).to_be_bytes()[1..]);
        msg[19] = feedback_count;
        for chunk in &self.chunks {
            msg.extend_from_slice(&chunk.to_be_bytes());
        }
        msg.extend_from_slice(&self.deltas);
        if padding > 0 {
            msg[0] |= 0x20;
            msg.resize(len, 0);
            msg[len - 1] = padding as u8;
        }
        msg
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::bwe::{PacketStatus, TransportFeedback};

    /// What the generator said, decoded: (sequence number, arrival time on a
    /// continuous clock, or `None` if reported missing).
    struct Decoded {
        reference_us: Option<i64>,
        last_count: Option<u8>,
    }

    impl Decoded {
        fn new() -> Self {
            Self {
                reference_us: None,
                last_count: None,
            }
        }

        fn read(&mut self, msg: &[u8], max_len: usize) -> Vec<(u16, Option<i64>)> {
            assert!(msg.len() <= max_len, "{} > {max_len}", msg.len());
            assert_eq!(msg.len() % 4, 0);
            let words = u16::from_be_bytes([msg[2], msg[3]]);
            assert_eq!((usize::from(words) + 1) * 4, msg.len());

            let fb = TransportFeedback::parse(msg).expect("own feedback parses");
            assert_eq!((fb.sender_ssrc, fb.media_ssrc), (7, 9));
            if let Some(prev) = self.last_count {
                assert_eq!(fb.feedback_count, prev.wrapping_add(1));
            }
            self.last_count = Some(fb.feedback_count);

            // Unwrap the 24-bit reference time.
            let raw = i64::from(fb.reference_time) * 64_000;
            let period = 64_000i64 << 24;
            let reference = match self.reference_us {
                None => raw,
                Some(prev) => prev + (raw - prev + period / 2).rem_euclid(period) - period / 2,
            };
            self.reference_us = Some(reference);

            assert!(fb.packets.last().unwrap().is_received(), "trailing loss");
            let mut clock = reference;
            fb.packets
                .iter()
                .enumerate()
                .map(|(i, status)| {
                    let at = status.delta_us().map(|d| {
                        clock += d;
                        clock
                    });
                    assert_eq!(at.is_some(), status.is_received());
                    (fb.base_seq.wrapping_add(i as u16), at)
                })
                .collect()
        }
    }

    fn generator() -> TwccFeedbackGenerator {
        TwccFeedbackGenerator::new(7, 9)
    }

    fn statuses(msg: &[u8]) -> Vec<PacketStatus> {
        TransportFeedback::parse(msg).unwrap().packets
    }

    fn chunk_words(msg: &[u8], n: usize) -> Vec<u16> {
        (0..n)
            .map(|i| u16::from_be_bytes([msg[20 + 2 * i], msg[21 + 2 * i]]))
            .collect()
    }

    #[test]
    fn nothing_to_report_until_something_arrives() {
        let mut g = generator();
        assert_eq!(g.next_deadline_us(), None);
        assert!(g.poll(1_000_000).is_empty());
        g.on_packet_received(1, 1_000_000);
        assert_eq!(g.next_deadline_us(), Some(1_000_000));
        assert_eq!(g.poll(1_000_000).len(), 1);
        assert_eq!(g.next_deadline_us(), None);

        // The next one waits for the interval.
        g.on_packet_received(2, 1_001_000);
        assert_eq!(g.next_deadline_us(), Some(1_050_000));
        assert!(g.poll(1_049_999).is_empty());
        assert_eq!(g.poll(1_050_000).len(), 1);

        // A duplicate is not news.
        g.on_packet_received(2, 1_060_000);
        assert_eq!(g.next_deadline_us(), None);
    }

    #[test]
    fn run_length_and_vector_chunks() {
        // 20 small deltas: one run.
        let mut g = generator();
        for i in 0..20 {
            g.on_packet_received(i, 1_000_000 + i64::from(i) * 1000);
        }
        let msg = g.poll(2_000_000).remove(0);
        assert_eq!(chunk_words(&msg, 1), [0x2014]);

        // Every other packet lost: a one-bit vector, then the last five in a
        // two-bit one.
        let mut g = generator();
        for i in 0..10 {
            g.on_packet_received(i * 2, 1_000_000 + i64::from(i) * 1000);
        }
        let msg = g.poll(2_000_000).remove(0);
        assert_eq!(chunk_words(&msg, 2), [0xAAAA, 0xD110]);
        assert_eq!(statuses(&msg).len(), 19);

        // A long gap between arrivals needs a two-bit vector.
        let mut g = generator();
        g.on_packet_received(0, 1_000_000);
        g.on_packet_received(1, 1_100_000);
        g.on_packet_received(2, 1_090_000);
        let msg = g.poll(2_000_000).remove(0);
        assert_eq!(
            chunk_words(&msg, 1),
            [0xC000 | (1 << 12) | (2 << 10) | (2 << 8)]
        );
        assert_eq!(
            statuses(&msg)[1..],
            [PacketStatus::LargeDelta(400), PacketStatus::LargeDelta(-40)]
        );
    }

    #[test]
    fn rounding_does_not_accumulate() {
        let mut g = generator();
        let mut decoded = Decoded::new();
        let arrivals: Vec<i64> = (0..400).map(|i| 5_000_000 + i * 373).collect();
        for (i, &at) in arrivals.iter().enumerate() {
            g.on_packet_received(i as u16, at);
        }
        let got = decoded.read(&g.poll(6_000_000).remove(0), DEFAULT_MAX_FEEDBACK_LEN);
        for ((_, at), want) in got.iter().zip(&arrivals) {
            assert!((at.unwrap() - want).abs() <= 125);
        }
    }

    #[test]
    fn gap_too_long_for_a_delta_starts_a_new_message() {
        let mut g = generator();
        g.on_packet_received(0, 1_000_000);
        g.on_packet_received(1, 1_000_000 + 8_300_000);
        g.on_packet_received(2, 1_000_000 + 8_301_000);
        let msgs = g.poll(20_000_000);
        assert_eq!(msgs.len(), 2);
        let mut decoded = Decoded::new();
        let first = decoded.read(&msgs[0], DEFAULT_MAX_FEEDBACK_LEN);
        let second = decoded.read(&msgs[1], DEFAULT_MAX_FEEDBACK_LEN);
        assert_eq!(first.len(), 1);
        assert_eq!(second.iter().map(|p| p.0).collect::<Vec<_>>(), [1, 2]);
        assert!((second[0].1.unwrap() - 9_300_000).abs() <= 125);
    }

    #[test]
    fn late_packet_is_reported_again_from_its_position() {
        let mut g = generator();
        let mut decoded = Decoded::new();
        for seq in [0xFFFEu16, 0xFFFF, 1, 2] {
            g.on_packet_received(seq, 1_000_000);
        }
        let got = decoded.read(&g.poll(1_000_000).remove(0), DEFAULT_MAX_FEEDBACK_LEN);
        let lost: Vec<u16> = got.iter().filter(|p| p.1.is_none()).map(|p| p.0).collect();
        assert_eq!(lost, [0]);

        g.on_packet_received(0, 1_010_000);
        let got = decoded.read(&g.poll(1_100_000).remove(0), DEFAULT_MAX_FEEDBACK_LEN);
        assert_eq!(got.iter().map(|p| p.0).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(got.iter().all(|p| p.1.is_some()));
    }

    #[test]
    fn outage_longer_than_half_the_sequence_space() {
        let mut g = generator();
        g.on_packet_received(10, 1_000_000);
        g.poll(1_000_000);
        // 50 000 packets later.
        g.on_packet_received(50_010, 20_000_000);
        let msgs = g.poll(20_000_000);
        assert_eq!(msgs.len(), 1);
        let fb = TransportFeedback::parse(&msgs[0]).unwrap();
        assert_eq!(fb.packets.len(), MAX_STATUS_COUNT);
        assert_eq!(
            fb.base_seq.wrapping_add(MAX_STATUS_COUNT as u16 - 1),
            50_010
        );
    }

    /// Random loss, reordering, duplication, gaps and message size limits:
    /// every report is truthful and every arrival gets reported.
    #[test]
    fn random_round_trip() {
        for (seed, max_len) in [(1u64, 1200), (2, 60), (3, 28), (4, 200), (5, 1200)] {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = move |n: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % n
            };
            let mut g = generator();
            g.set_max_packet_len(max_len);
            let mut decoded = Decoded::new();

            // Keyed by continuous sequence number, starting near the wrap and
            // with the clock near the 24-bit reference time wrap.
            let mut arrived: BTreeMap<u64, i64> = BTreeMap::new();
            let mut reported: BTreeSet<u64> = BTreeSet::new();
            let mut in_flight: Vec<(u64, u32)> = Vec::new();
            let mut next_seq = 0xFF00u64;
            let mut highest = next_seq;
            let mut now = (64_000i64 << 24) - 3_000_000;

            for step in 0..60_000u32 {
                now += 1 + random(2000) as i64;
                if step % 9973 == 9000 {
                    now += 9_000_000 + random(3_000_000) as i64; // long stall
                }
                if step % 7001 == 7000 {
                    next_seq += 300 + random(5000); // burst of loss
                }
                if random(10) != 0 {
                    // Deliver now, later (reordering), or never.
                    match random(20) {
                        0 => {}
                        1 | 2 => in_flight.push((next_seq, step + 1 + random(200) as u32)),
                        _ => in_flight.push((next_seq, step)),
                    }
                }
                next_seq += 1;

                let mut i = 0;
                while i < in_flight.len() {
                    let (seq, due) = in_flight[i];
                    if due > step {
                        i += 1;
                        continue;
                    }
                    in_flight.swap_remove(i);
                    // Very late packets are indistinguishable from new ones.
                    if highest.saturating_sub(seq) >= 4000 {
                        continue;
                    }
                    highest = highest.max(seq);
                    g.on_packet_received(seq as u16, now);
                    arrived.entry(seq).or_insert(now);
                    if random(50) == 0 {
                        g.on_packet_received(seq as u16, now + 5);
                    }
                }

                for msg in g.poll(now) {
                    let packets = decoded.read(&msg, max_len.max(28));
                    // Anchor the 16-bit numbers below the highest received.
                    let last = packets.last().unwrap().0;
                    let last = highest - u64::from((highest as u16).wrapping_sub(last));
                    let first = last + 1 - packets.len() as u64;
                    for (i, (seq16, at)) in packets.into_iter().enumerate() {
                        let seq = first + i as u64;
                        assert_eq!(seq as u16, seq16);
                        match (at, arrived.get(&seq)) {
                            (Some(at), Some(&want)) => {
                                assert!((at - want).abs() <= 125, "{at} != {want}");
                                reported.insert(seq);
                            }
                            (None, None) => {}
                            (got, want) => panic!("seq {seq}: {got:?} but {want:?}"),
                        }
                    }
                }
            }
            for msg in g.poll(now + 1_000_000) {
                for (seq16, at) in decoded.read(&msg, max_len.max(28)) {
                    if at.is_some() {
                        reported.insert(highest - u64::from((highest as u16).wrapping_sub(seq16)));
                    }
                }
            }
            let missing: Vec<_> = arrived.keys().filter(|s| !reported.contains(s)).collect();
            assert!(
                missing.is_empty(),
                "seed {seed}: never reported {missing:?}"
            );
        }
    }
}
