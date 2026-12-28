//! Bounded reorder buffer: releases packets in sequence order, decides which
//! missing ones to NACK and when to give up on them. All times are monotonic
//! microseconds supplied by the caller.

use super::rtcp::MAX_NACK_SEQS;

/// Forward jumps smaller than this are losses; larger ones suggest the stream
/// restarted (RFC 3550 A.1).
const MAX_DROPOUT: u16 = 3000;
/// Packets this far behind the newest are always merely late.
const MIN_MISORDER: u16 = 100;
const DEFAULT_RTT_US: u64 = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterConfig {
    /// Sequence numbers the buffer can span; rounded to a power of two between
    /// 16 and 16384.
    pub capacity: u16,
    /// Longest payload accepted.
    pub max_payload: usize,
    /// NACKs sent per missing packet; 0 disables retransmission requests.
    pub max_nacks: u8,
    /// Reordering tolerance before the first NACK.
    pub nack_delay_us: u64,
    /// Minimum time a gap is waited for. With NACKs it grows with the RTT.
    pub max_wait_us: u64,
}

impl Default for JitterConfig {
    /// Suited to video.
    fn default() -> Self {
        Self {
            capacity: 2048,
            max_payload: 2048,
            max_nacks: 10,
            nack_delay_us: 5_000,
            max_wait_us: 200_000,
        }
    }
}

impl JitterConfig {
    /// Suited to audio, which the host does not retransmit.
    pub fn audio() -> Self {
        Self {
            capacity: 64,
            max_nacks: 0,
            max_wait_us: 60_000,
            ..Self::default()
        }
    }
}

/// A packet released in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferedPacket<'a> {
    pub seq: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: &'a [u8],
}

/// What [`JitterBuffer::insert`] did with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insert {
    Queued,
    Duplicate,
    /// Arrived after it was given up on or already released.
    Late,
    Oversized,
    /// Queued, but it did not fit beside the older packets, which were dropped.
    Overflow,
    /// Queued as the first packet of a restarted stream.
    Restarted,
}

/// Result of [`JitterBuffer::poll`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JitterPoll {
    /// Sequence numbers to NACK now, oldest first.
    pub nacks: Vec<u16>,
    /// Packets were abandoned; a video stream now needs a keyframe.
    pub gave_up: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Empty,
    Missing {
        since_us: u64,
        nacks: u8,
        first_nack_us: u64,
        last_nack_us: u64,
    },
    Present,
}

#[derive(Debug, Clone, Default)]
struct Slot {
    state: State,
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct JitterBuffer {
    config: JitterConfig,
    slots: Box<[Slot]>,
    /// Next sequence number to release.
    next: u16,
    /// Sequence numbers from `next` to the newest received, inclusive.
    len: u16,
    missing: u16,
    started: bool,
    released: bool,
    restart_seq: Option<u16>,
    rtt_us: u64,
}

impl JitterBuffer {
    pub fn new(mut config: JitterConfig) -> Self {
        config.capacity = config.capacity.clamp(16, 16384).next_power_of_two();
        Self {
            config,
            slots: vec![Slot::default(); usize::from(config.capacity)].into_boxed_slice(),
            next: 0,
            len: 0,
            missing: 0,
            started: false,
            released: false,
            restart_seq: None,
            rtt_us: DEFAULT_RTT_US,
        }
    }

    /// Overrides the RTT estimate, which otherwise follows the delay of
    /// retransmissions.
    pub fn set_rtt_us(&mut self, rtt_us: u64) {
        self.rtt_us = rtt_us.min(10_000_000);
    }

    pub fn rtt_us(&self) -> u64 {
        self.rtt_us
    }

    /// Whether a gap is currently being waited for.
    pub fn has_gap(&self) -> bool {
        self.missing != 0
    }

    fn index(&self, seq: u16) -> usize {
        usize::from(seq & (self.config.capacity - 1))
    }

    fn newest(&self) -> u16 {
        self.next.wrapping_add(self.len).wrapping_sub(1)
    }

    fn store(&mut self, seq: u16, timestamp: u32, marker: bool, payload: &[u8]) {
        let index = self.index(seq);
        let slot = &mut self.slots[index];
        slot.state = State::Present;
        slot.timestamp = timestamp;
        slot.marker = marker;
        slot.payload.clear();
        slot.payload.extend_from_slice(payload);
    }

    fn mark_missing(&mut self, seq: u16, now_us: u64) {
        let index = self.index(seq);
        self.slots[index].state = State::Missing {
            since_us: now_us,
            nacks: 0,
            first_nack_us: 0,
            last_nack_us: 0,
        };
        self.missing += 1;
    }

    fn flush(&mut self) {
        for slot in &mut self.slots {
            slot.state = State::Empty;
        }
        self.len = 0;
        self.missing = 0;
    }

    /// Discards everything, as for a new stream.
    pub fn reset(&mut self) {
        self.flush();
        self.started = false;
        self.released = false;
        self.restart_seq = None;
    }

    /// Adds a media packet. `retransmission` marks packets recovered from RTX.
    pub fn insert(
        &mut self,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        retransmission: bool,
        now_us: u64,
    ) -> Insert {
        if payload.len() > self.config.max_payload {
            return Insert::Oversized;
        }
        if !self.started {
            if retransmission {
                return Insert::Late;
            }
            self.started = true;
            self.next = seq;
        }
        let capacity = self.config.capacity;
        let ahead = seq.wrapping_sub(self.newest());
        let behind = self.newest().wrapping_sub(seq);
        if ahead != 0 && ahead < MAX_DROPOUT {
            self.restart_seq = None;
            let mut result = Insert::Queued;
            if seq.wrapping_sub(self.next) >= capacity {
                self.flush();
                self.next = seq;
                result = Insert::Overflow;
            }
            while self.len < seq.wrapping_sub(self.next) {
                self.mark_missing(self.next.wrapping_add(self.len), now_us);
                self.len += 1;
            }
            self.store(seq, timestamp, marker, payload);
            self.len += 1;
            return result;
        }
        if behind < capacity.max(MIN_MISORDER) {
            if seq.wrapping_sub(self.next) < self.len {
                let State::Missing {
                    nacks,
                    first_nack_us,
                    ..
                } = self.slots[self.index(seq)].state
                else {
                    return Insert::Duplicate;
                };
                if retransmission && nacks > 0 {
                    let sample = now_us.saturating_sub(first_nack_us).min(10_000_000);
                    self.rtt_us = (self.rtt_us * 7 + sample) / 8;
                }
                self.missing -= 1;
                self.store(seq, timestamp, marker, payload);
                return Insert::Queued;
            }
            // Older than the release point. Before anything has been released,
            // reordering at the start of the stream can still be honoured.
            let gap = self.next.wrapping_sub(seq);
            if !self.released && !retransmission && behind < capacity {
                for i in 1..gap {
                    self.mark_missing(seq.wrapping_add(i), now_us);
                }
                self.next = seq;
                self.len += gap;
                self.store(seq, timestamp, marker, payload);
                return Insert::Queued;
            }
            return Insert::Late;
        }
        // A wild jump: believe it once a second packet follows on from it.
        if retransmission {
            return Insert::Late;
        }
        if self.restart_seq != Some(seq) {
            self.restart_seq = Some(seq.wrapping_add(1));
            return Insert::Late;
        }
        self.restart_seq = None;
        self.flush();
        self.next = seq;
        self.len = 1;
        self.released = false;
        self.store(seq, timestamp, marker, payload);
        Insert::Restarted
    }

    /// Releases the next packet in order, if it has arrived.
    pub fn pop(&mut self) -> Option<BufferedPacket<'_>> {
        if self.len == 0 {
            return None;
        }
        let seq = self.next;
        let index = self.index(seq);
        if self.slots[index].state != State::Present {
            return None;
        }
        self.next = seq.wrapping_add(1);
        self.len -= 1;
        self.released = true;
        let slot = &mut self.slots[index];
        slot.state = State::Empty;
        Some(BufferedPacket {
            seq,
            timestamp: slot.timestamp,
            marker: slot.marker,
            payload: &slot.payload,
        })
    }

    fn max_wait_us(&self) -> u64 {
        if self.config.max_nacks == 0 {
            self.config.max_wait_us
        } else {
            self.config
                .max_wait_us
                .max(self.rtt_us.saturating_mul(4).min(1_000_000))
        }
    }

    fn nack_interval_us(&self) -> u64 {
        (self.rtt_us + self.rtt_us / 4).clamp(20_000, 500_000)
    }

    /// When the gap at the release point is abandoned.
    fn head_deadline_us(&self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let State::Missing {
            since_us,
            nacks,
            last_nack_us,
            ..
        } = self.slots[self.index(self.next)].state
        else {
            return None;
        };
        let deadline = since_us.saturating_add(self.max_wait_us());
        if self.config.max_nacks != 0 && nacks >= self.config.max_nacks {
            Some(deadline.min(last_nack_us.saturating_add(self.nack_interval_us())))
        } else {
            Some(deadline)
        }
    }

    /// When a missing packet is next due to be NACKed.
    fn nack_due_us(&self, state: State) -> Option<u64> {
        match state {
            State::Missing {
                since_us,
                nacks,
                last_nack_us,
                ..
            } if nacks < self.config.max_nacks => Some(if nacks == 0 {
                since_us.saturating_add(self.config.nack_delay_us)
            } else {
                last_nack_us.saturating_add(self.nack_interval_us())
            }),
            _ => None,
        }
    }

    /// Runs the timers. Call [`pop`](Self::pop) afterwards: abandoning a gap
    /// frees the packets behind it.
    pub fn poll(&mut self, now_us: u64) -> JitterPoll {
        let mut out = JitterPoll::default();
        if self.head_deadline_us().is_some_and(|t| now_us >= t) {
            out.gave_up = true;
            self.released = true;
            while self.len != 0 {
                let index = self.index(self.next);
                if !matches!(self.slots[index].state, State::Missing { .. }) {
                    break;
                }
                self.slots[index].state = State::Empty;
                self.next = self.next.wrapping_add(1);
                self.len -= 1;
                self.missing -= 1;
            }
        }
        if self.missing == 0 {
            return out;
        }
        for i in 0..self.len {
            if out.nacks.len() >= MAX_NACK_SEQS {
                break;
            }
            let seq = self.next.wrapping_add(i);
            let index = self.index(seq);
            if self
                .nack_due_us(self.slots[index].state)
                .is_none_or(|t| now_us < t)
            {
                continue;
            }
            if let State::Missing {
                nacks,
                first_nack_us,
                last_nack_us,
                ..
            } = &mut self.slots[index].state
            {
                if *nacks == 0 {
                    *first_nack_us = now_us;
                }
                *nacks += 1;
                *last_nack_us = now_us;
                out.nacks.push(seq);
            }
        }
        out
    }

    /// When [`poll`](Self::poll) next has something to do.
    pub fn next_timeout_us(&self) -> Option<u64> {
        if self.missing == 0 {
            return None;
        }
        (0..self.len)
            .filter_map(|i| {
                let index = self.index(self.next.wrapping_add(i));
                self.nack_due_us(self.slots[index].state)
            })
            .chain(self.head_deadline_us())
            .min()
    }
}
