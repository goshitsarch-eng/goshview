//! Inbound data: duplicate detection, out-of-order buffering, reassembly,
//! SACK generation and FORWARD-TSN.

use std::collections::VecDeque;

use super::{
    Association, CHUNK_SACK, DATA_FLAG_B, DATA_FLAG_E, DATA_FLAG_U, MAX_MESSAGE_SIZE, MAX_STREAMS,
    PPID_DCEP, RX_RWND, State, tsn_gt, tsn_le, tsn_lt,
};
use crate::wire::{rd_be16, rd_be32, wr_be16, wr_be32};

/// One bit for each value of the low 16 bits of a TSN.
const BITMAP_LEN: usize = 8192;
/// Out-of-order buffer: payload bytes plus `RECORD_OVERHEAD` for each chunk.
const BUFFER_CAP: usize = RX_RWND as usize * (RECORD_OVERHEAD + 1);
const RECORD_OVERHEAD: usize = 16;
const SACK_DELAY_MS: u64 = 20;
const MAX_DUPLICATES: usize = 8;
const MAX_SACK_CHUNK: usize = 1188;

struct Record {
    tsn: u32,
    ppid: u32,
    stream_id: u16,
    stream_seq: u16,
    flags: u8,
    data: Vec<u8>,
}

struct Reassembly {
    stream_id: u16,
    stream_seq: u16,
    ppid: u32,
    data: Vec<u8>,
}

pub(super) struct Receiver {
    /// Everything up to and including this TSN has arrived or been skipped.
    pub(super) cum_tsn: u32,
    pub(super) has_cum: bool,
    /// Receipt bits for TSNs above `cum_tsn`.
    received: Vec<u8>,
    high_tsn: u32,
    ooo_count: u32,
    /// Chunks above `cum_tsn` still awaiting delivery, in TSN order.
    records: VecDeque<Record>,
    used: usize,
    buffered: usize,
    message: Option<Reassembly>,
    in_ssn: [u16; MAX_STREAMS as usize],
    duplicates: Vec<u32>,
    unacked: u32,
    pub(super) sack_timer: Option<u64>,
    pub(super) sack_now: bool,
}

impl Receiver {
    pub(super) fn new() -> Self {
        Self {
            cum_tsn: 0,
            has_cum: false,
            received: vec![0; BITMAP_LEN],
            high_tsn: 0,
            ooo_count: 0,
            records: VecDeque::new(),
            used: 0,
            buffered: 0,
            message: None,
            in_ssn: [0; MAX_STREAMS as usize],
            duplicates: Vec::new(),
            unacked: 0,
            sack_timer: None,
            sack_now: false,
        }
    }

    fn bit(tsn: u32) -> (usize, u8) {
        (usize::from(tsn as u16 >> 3), 1 << (tsn & 7))
    }

    fn has(&self, tsn: u32) -> bool {
        let (byte, mask) = Self::bit(tsn);
        self.received[byte] & mask != 0
    }

    fn set(&mut self, tsn: u32) {
        let (byte, mask) = Self::bit(tsn);
        self.received[byte] |= mask;
    }

    fn unset(&mut self, tsn: u32) {
        let (byte, mask) = Self::bit(tsn);
        self.received[byte] &= !mask;
    }

    /// The first offset from `cum_tsn`, at or after `d`, whose receipt differs
    /// from `present`. Offsets beyond `span` are not examined.
    fn skip_run(&self, mut d: u32, span: u32, present: bool) -> u32 {
        while d <= span {
            let tsn = self.cum_tsn.wrapping_add(d);
            let bits = self.received[Self::bit(tsn).0];
            if bits == if present { 0xff } else { 0 } {
                d += 8 - (tsn & 7);
            } else if self.has(tsn) == present {
                d += 1;
            } else {
                break;
            }
        }
        d
    }

    fn advance_ssn(&mut self, stream_id: u16, completed: u16) -> bool {
        let Some(slot) = self.in_ssn.get_mut(usize::from(stream_id)) else {
            return false;
        };
        let next = completed.wrapping_add(1);
        let advance = next.wrapping_sub(*slot) as i16 > 0;
        if advance {
            *slot = next;
        }
        advance
    }

    /// Stores a chunk that has to wait. False if the buffer is full.
    fn buffer(&mut self, record: Record) -> bool {
        let size = RECORD_OVERHEAD + record.data.len();
        if size > BUFFER_CAP - self.used {
            return false;
        }
        self.used += size;
        self.buffered += record.data.len();
        let mut pos = self.records.len();
        if self.ooo_count > 0 && tsn_lt(record.tsn, self.high_tsn) {
            pos = self.records.partition_point(|r| !tsn_lt(record.tsn, r.tsn));
        }
        self.records.insert(pos, record);
        true
    }

    fn released(&mut self, record: &Record) {
        self.used -= RECORD_OVERHEAD + record.data.len();
        self.buffered -= record.data.len();
    }
}

impl Association {
    pub(super) fn send_sack(&mut self) {
        if !self.rx.has_cum || self.state != State::Established {
            return;
        }
        let rx = &mut self.rx;
        let dups = rx.duplicates.len();
        let mut chunk = [0u8; MAX_SACK_CHUNK];
        let mut gaps = 0u16;
        let mut off = 16;
        let span = if rx.ooo_count > 0 {
            rx.high_tsn.wrapping_sub(rx.cum_tsn)
        } else {
            0
        };
        let mut d = 2;
        while d <= span && off + 4 + dups * 4 <= chunk.len() {
            d = rx.skip_run(d, span, false);
            if d > span {
                break;
            }
            wr_be16(&mut chunk[off..], d as u16);
            d = rx.skip_run(d, span, true);
            wr_be16(&mut chunk[off + 2..], (d - 1) as u16);
            gaps += 1;
            off += 4;
        }
        let len = off + dups * 4;
        chunk[0] = CHUNK_SACK;
        wr_be16(&mut chunk[2..], len as u16);
        wr_be32(&mut chunk[4..], rx.cum_tsn);
        // Keep the peer within the range that SACK gap offsets can express.
        let rwnd = RX_RWND
            .saturating_sub(rx.buffered as u32)
            .min(u32::from(u16::MAX).saturating_sub(span));
        wr_be32(&mut chunk[8..], rwnd);
        wr_be16(&mut chunk[12..], gaps);
        wr_be16(&mut chunk[14..], dups as u16);
        for tsn in rx.duplicates.drain(..) {
            wr_be32(&mut chunk[off..], tsn);
            off += 4;
        }
        rx.unacked = 0;
        rx.sack_timer = None;
        rx.sack_now = false;
        self.push_packet(self.peer_vtag, &chunk[..len]);
    }

    fn deliver(&mut self, stream_id: u16, stream_seq: u16, ppid: u32, flags: u8, payload: &[u8]) {
        let unordered = flags & DATA_FLAG_U != 0;
        let begin = flags & DATA_FLAG_B != 0;
        let end = flags & DATA_FLAG_E != 0;

        if begin && end {
            if !unordered {
                self.rx.advance_ssn(stream_id, stream_seq);
            }
            self.dispatch_message(stream_id, ppid, payload.to_vec());
            return;
        }

        if begin {
            self.rx.message = Some(Reassembly {
                stream_id,
                stream_seq,
                ppid,
                data: Vec::new(),
            });
        }
        let Some(message) = &mut self.rx.message else {
            return;
        };
        if message.stream_id != stream_id
            || (!unordered && message.stream_seq != stream_seq)
            || message.data.len() + payload.len() > MAX_MESSAGE_SIZE
        {
            self.rx.message = None;
            return;
        }
        message.data.extend_from_slice(payload);

        if end && let Some(message) = self.rx.message.take() {
            if !unordered {
                self.rx.advance_ssn(message.stream_id, message.stream_seq);
            }
            self.dispatch_message(message.stream_id, message.ppid, message.data);
        }
    }

    /// Delivers buffered whole messages that are next in order on a stream,
    /// even though other TSNs before them are still missing.
    fn release_stream(&mut self, stream_id: u16) {
        if stream_id >= MAX_STREAMS || self.rx.message.is_some() {
            return;
        }
        let mut next = self.rx.in_ssn[usize::from(stream_id)];
        let mut ready = Vec::new();
        self.rx.records.retain_mut(|r| {
            let whole =
                r.flags & (DATA_FLAG_U | DATA_FLAG_B | DATA_FLAG_E) == DATA_FLAG_B | DATA_FLAG_E;
            let take = r.stream_id == stream_id && r.stream_seq == next && whole;
            if take {
                next = next.wrapping_add(1);
                ready.push((r.ppid, std::mem::take(&mut r.data)));
            }
            !take
        });
        self.rx.in_ssn[usize::from(stream_id)] = next;
        for (ppid, data) in ready {
            self.rx.used -= RECORD_OVERHEAD + data.len();
            self.rx.buffered -= data.len();
            self.dispatch_message(stream_id, ppid, data);
        }
    }

    /// Moves `cum_tsn` over what has arrived, and over gaps up to `forward`.
    fn drain_out_of_order(&mut self, forward: u32) {
        let mut ordered_streams = 0u64;
        while self.rx.ooo_count > 0 {
            let tsn = self.rx.cum_tsn.wrapping_add(1);
            if !self.rx.has(tsn) {
                if tsn_gt(tsn, forward) {
                    break;
                }
                self.rx.message = None;
            } else {
                self.rx.unset(tsn);
                self.rx.ooo_count -= 1;
                if self.rx.records.front().is_some_and(|r| r.tsn == tsn)
                    && let Some(r) = self.rx.records.pop_front()
                {
                    self.rx.released(&r);
                    self.deliver(r.stream_id, r.stream_seq, r.ppid, r.flags, &r.data);
                    if r.flags & DATA_FLAG_U == 0 && r.stream_id < MAX_STREAMS {
                        ordered_streams |= 1 << r.stream_id;
                    }
                }
            }
            self.rx.cum_tsn = tsn;
        }
        if tsn_gt(forward, self.rx.cum_tsn) {
            self.rx.cum_tsn = forward;
            self.rx.message = None;
        }
        for stream_id in 0..MAX_STREAMS {
            if ordered_streams & (1 << stream_id) != 0 {
                self.release_stream(stream_id);
            }
        }
    }

    pub(super) fn handle_data(&mut self, flags: u8, body: &[u8], now_ms: u64) {
        if self.state != State::Established || body.len() < 12 || self.events_full() {
            return;
        }
        let tsn = rd_be32(body);
        let stream_id = rd_be16(&body[4..]);
        let stream_seq = rd_be16(&body[6..]);
        let ppid = rd_be32(&body[8..]);
        let payload = &body[12..];
        let unordered = flags & DATA_FLAG_U != 0;

        if !self.rx.has_cum {
            self.rx.cum_tsn = tsn.wrapping_sub(1);
            self.rx.has_cum = true;
        }

        let diff = tsn.wrapping_sub(self.rx.cum_tsn);
        let in_window = diff <= u32::from(u16::MAX);
        if tsn_le(tsn, self.rx.cum_tsn) || (in_window && self.rx.has(tsn)) {
            if self.rx.duplicates.len() < MAX_DUPLICATES {
                self.rx.duplicates.push(tsn);
            }
            self.rx.sack_now = true;
            return;
        }

        if diff == 1 {
            self.rx.cum_tsn = tsn;
            self.deliver(stream_id, stream_seq, ppid, flags, payload);
            self.drain_out_of_order(tsn);
            if !unordered {
                self.release_stream(stream_id);
            }

            self.rx.unacked = self.rx.unacked.saturating_add(1);
            let interactive = !self.channels.is_bulk(stream_id) && flags & DATA_FLAG_E != 0;
            if self.rx.unacked >= 2 || self.rx.ooo_count > 0 || ppid == PPID_DCEP || interactive {
                self.rx.sack_now = true;
            } else {
                self.rx
                    .sack_timer
                    .get_or_insert(now_ms.saturating_add(SACK_DELAY_MS));
            }
            return;
        }

        if in_window && !payload.is_empty() {
            let whole = flags & (DATA_FLAG_B | DATA_FLAG_E) == DATA_FLAG_B | DATA_FLAG_E;
            let immediate = whole
                && (unordered
                    || (self.rx.message.is_none()
                        && self.rx.in_ssn.get(usize::from(stream_id)) == Some(&stream_seq)));
            let stored = immediate
                || self.rx.buffer(Record {
                    tsn,
                    ppid,
                    stream_id,
                    stream_seq,
                    flags,
                    data: payload.to_vec(),
                });
            if stored {
                if self.rx.ooo_count == 0 || tsn_gt(tsn, self.rx.high_tsn) {
                    self.rx.high_tsn = tsn;
                }
                self.rx.ooo_count += 1;
                self.rx.set(tsn);
                if immediate {
                    self.deliver(stream_id, stream_seq, ppid, flags, payload);
                    if !unordered {
                        self.release_stream(stream_id);
                    }
                }
            }
        }
        self.rx.sack_now = true;
    }

    pub(super) fn handle_forward_tsn(&mut self, body: &[u8]) {
        if self.state != State::Established || body.len() < 4 {
            return;
        }
        let new_cum = rd_be32(body);
        if !self.rx.has_cum {
            self.rx.cum_tsn = new_cum;
            self.rx.has_cum = true;
        } else if tsn_gt(new_cum, self.rx.cum_tsn) {
            self.rx.message = None;
            self.drain_out_of_order(new_cum);

            // RFC 3758 section 3.6: skip the abandoned stream sequence numbers.
            let mut released = 0u64;
            for pair in body[4..].as_chunks::<4>().0 {
                let stream_id = rd_be16(pair);
                let advanced = self.rx.advance_ssn(stream_id, rd_be16(&pair[2..]));
                if stream_id < MAX_STREAMS && (advanced || released & (1 << stream_id) == 0) {
                    released |= 1 << stream_id;
                    self.release_stream(stream_id);
                }
            }
        }
        self.rx.sack_now = true;
    }
}
