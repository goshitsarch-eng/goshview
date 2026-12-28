//! Outbound data: the chunk ring, SACK processing, retransmission and
//! abandonment of partially reliable messages (RFC 3758).

use std::collections::VecDeque;

use super::{
    Association, CHUNK_DATA, CHUNK_FORWARD_TSN, DATA_FLAG_B, DATA_FLAG_E, DATA_FLAG_U,
    DEFAULT_RWND, MAX_MESSAGE_SIZE, MAX_STREAMS, PPID_BINARY, PPID_BINARY_EMPTY, PPID_STRING,
    PPID_STRING_EMPTY, RTO_MIN_MS, SendError, State, padded, tsn_le, tsn_lt,
};
use crate::wire::{rd_be16, rd_be32, wr_be16, wr_be32};

/// Payload bytes per DATA chunk.
pub(super) const CHUNK_PAYLOAD: usize = 1024;
/// Chunks that may be queued or in flight.
pub(super) const WINDOW: usize = 512;
/// Messages and bytes that may wait for room in the window.
pub(super) const MAX_PENDING_MESSAGES: usize = 32;
pub(super) const MAX_PENDING_BYTES: usize = 524_288;

const CWND_INITIAL: u32 = 65_536;
const CWND_MIN: u32 = 4 * CHUNK_PAYLOAD as u32;
const T3_BURST: usize = 16;
const FAST_RTX_BURST: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ack {
    No,
    /// Reported in a gap block of the latest SACK.
    Gap,
    /// Was gap-acked; the SACK being processed has not confirmed it yet.
    Unconfirmed,
}

struct TxChunk {
    tsn: u32,
    ppid: u32,
    stream_id: u16,
    stream_seq: u16,
    flags: u8,
    data: Vec<u8>,
    sent: bool,
    ack: Ack,
    miss_indications: u8,
    retransmits: u16,
    max_retransmits: Option<u16>,
    abandoned: bool,
}

impl TxChunk {
    fn len(&self) -> u32 {
        self.data.len() as u32
    }

    fn out_of_retransmits(&self) -> bool {
        self.max_retransmits
            .is_some_and(|max| self.retransmits >= max)
    }

    fn encode(&self) -> Vec<u8> {
        let len = 16 + self.data.len();
        let mut chunk = vec![0; padded(len)];
        chunk[0] = CHUNK_DATA;
        chunk[1] = self.flags;
        wr_be16(&mut chunk[2..], len as u16);
        wr_be32(&mut chunk[4..], self.tsn);
        wr_be16(&mut chunk[8..], self.stream_id);
        wr_be16(&mut chunk[10..], self.stream_seq);
        wr_be32(&mut chunk[12..], self.ppid);
        chunk[16..len].copy_from_slice(&self.data);
        chunk
    }
}

/// How one message is to be delivered.
#[derive(Clone, Copy)]
pub(super) struct Delivery {
    pub stream_id: u16,
    pub ppid: u32,
    pub unordered: bool,
    pub max_retransmits: Option<u16>,
}

impl Delivery {
    pub(super) fn reliable(stream_id: u16, ppid: u32) -> Self {
        Self {
            stream_id,
            ppid,
            unordered: false,
            max_retransmits: None,
        }
    }
}

struct Pending {
    delivery: Delivery,
    data: Vec<u8>,
}

fn user_ppid(binary: bool, data: &[u8]) -> u32 {
    match (binary, data.is_empty()) {
        (true, false) => PPID_BINARY,
        (true, true) => PPID_BINARY_EMPTY,
        (false, false) => PPID_STRING,
        (false, true) => PPID_STRING_EMPTY,
    }
}

pub(super) struct Sender {
    /// Oldest unacknowledged chunk first. TSNs are consecutive.
    chunks: VecDeque<TxChunk>,
    /// Index of the first chunk not yet transmitted.
    next_send: usize,
    next_tsn: u32,
    out_ssn: [u16; MAX_STREAMS as usize],
    pending: VecDeque<Pending>,
    pending_bytes: usize,
    pub(super) peer_rwnd: u32,
    cwnd: u32,
    ssthresh: u32,
    flight_bytes: u32,
    pub(super) t3: Option<u64>,
}

impl Sender {
    pub(super) fn new(init_tsn: u32) -> Self {
        Self {
            chunks: VecDeque::new(),
            next_send: 0,
            next_tsn: init_tsn,
            out_ssn: [0; MAX_STREAMS as usize],
            pending: VecDeque::new(),
            pending_bytes: 0,
            peer_rwnd: DEFAULT_RWND,
            cwnd: CWND_INITIAL,
            ssthresh: DEFAULT_RWND,
            flight_bytes: 0,
            t3: None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.chunks.clear();
        self.next_send = 0;
        self.pending.clear();
        self.pending_bytes = 0;
        self.flight_bytes = 0;
        self.t3 = None;
    }

    /// Splits a message into chunks and assigns their TSNs.
    pub(super) fn enqueue(&mut self, delivery: Delivery, data: &[u8]) -> Result<(), SendError> {
        if data.len() > MAX_MESSAGE_SIZE {
            return Err(SendError::TooLarge);
        }
        let mut ppid = delivery.ppid;
        let mut data = data;
        if data.is_empty() {
            // RFC 8831 section 6.6: one zero byte under an "empty" PPID.
            data = &[0];
            ppid = match ppid {
                PPID_STRING => PPID_STRING_EMPTY,
                PPID_BINARY => PPID_BINARY_EMPTY,
                other => other,
            };
        }
        let count = data.len().div_ceil(CHUNK_PAYLOAD);
        if self.chunks.len() + count > WINDOW {
            return Err(SendError::Full);
        }
        let stream_seq = if delivery.unordered {
            0
        } else {
            let slot = &mut self.out_ssn[usize::from(delivery.stream_id % MAX_STREAMS)];
            let seq = *slot;
            *slot = seq.wrapping_add(1);
            seq
        };
        for (i, piece) in data.chunks(CHUNK_PAYLOAD).enumerate() {
            let mut flags = if delivery.unordered { DATA_FLAG_U } else { 0 };
            if i == 0 {
                flags |= DATA_FLAG_B;
            }
            if i + 1 == count {
                flags |= DATA_FLAG_E;
            }
            self.chunks.push_back(TxChunk {
                tsn: self.next_tsn,
                ppid,
                stream_id: delivery.stream_id,
                stream_seq,
                flags,
                data: piece.to_vec(),
                sent: false,
                ack: Ack::No,
                miss_indications: 0,
                retransmits: 0,
                max_retransmits: delivery.max_retransmits,
                abandoned: false,
            });
            self.next_tsn = self.next_tsn.wrapping_add(1);
        }
        Ok(())
    }

    /// Accepts a user message, holding it until the window has room.
    pub(super) fn queue(&mut self, delivery: Delivery, data: &[u8]) -> Result<(), SendError> {
        if self.pending.len() >= MAX_PENDING_MESSAGES
            || self.pending_bytes + data.len() > MAX_PENDING_BYTES
        {
            return Err(SendError::Full);
        }
        self.pending_bytes += data.len();
        self.pending.push_back(Pending {
            delivery,
            data: data.to_vec(),
        });
        Ok(())
    }

    pub(super) fn flush_pending(&mut self) {
        while let Some(front) = self.pending.front() {
            let count = front.data.len().max(1).div_ceil(CHUNK_PAYLOAD);
            if self.chunks.len() + count > WINDOW {
                break;
            }
            let Some(msg) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes -= msg.data.len();
            // Cannot fail: the size was checked on the way in and there is room.
            let _ = self.enqueue(msg.delivery, &msg.data);
        }
    }

    /// Bytes of user data on `stream_id` not yet transmitted.
    pub(super) fn buffered_amount(&self, stream_id: u16) -> usize {
        let queued: usize = self
            .pending
            .iter()
            .filter(|m| m.delivery.stream_id == stream_id)
            .map(|m| m.data.len())
            .sum();
        let unsent: usize = self
            .chunks
            .iter()
            .skip(self.next_send)
            .filter(|c| c.stream_id == stream_id)
            .filter(|c| !matches!(c.ppid, PPID_STRING_EMPTY | PPID_BINARY_EMPTY))
            .map(|c| c.data.len())
            .sum();
        queued + unsent
    }

    fn remove_from_flight(&mut self, len: u32) {
        self.flight_bytes = self.flight_bytes.saturating_sub(len);
    }

    /// Gives up on the whole message that chunk `index` belongs to.
    fn abandon(&mut self, index: usize) {
        let mut first = index;
        while first > 0 && self.chunks[first].flags & DATA_FLAG_B == 0 {
            first -= 1;
        }
        for i in first..self.chunks.len() {
            let in_range = i < self.next_send;
            let chunk = &mut self.chunks[i];
            let last = chunk.flags & DATA_FLAG_E != 0;
            if !chunk.abandoned {
                chunk.abandoned = true;
                if in_range && chunk.ack == Ack::No {
                    let len = chunk.len();
                    self.remove_from_flight(len);
                }
            }
            if last {
                break;
            }
        }
        // Fragments that were never transmitted never will be.
        while self.chunks.get(self.next_send).is_some_and(|c| c.abandoned) {
            self.next_send += 1;
        }
    }

    /// The FORWARD-TSN chunk that moves the peer past abandoned chunks at the
    /// head of the window, if there are any.
    fn forward_tsn(&self) -> Option<Vec<u8>> {
        let mut new_cum = None;
        let mut skipped = [None; MAX_STREAMS as usize];
        for chunk in self.chunks.iter().take(self.next_send) {
            if !chunk.abandoned {
                break;
            }
            new_cum = Some(chunk.tsn);
            if chunk.flags & DATA_FLAG_U == 0 && chunk.stream_id < MAX_STREAMS {
                skipped[usize::from(chunk.stream_id)] = Some(chunk.stream_seq);
            }
        }
        let new_cum = new_cum?;
        let mut out = vec![CHUNK_FORWARD_TSN, 0, 0, 0];
        out.extend_from_slice(&new_cum.to_be_bytes());
        for (stream_id, seq) in skipped.iter().enumerate() {
            if let Some(seq) = seq {
                out.extend_from_slice(&(stream_id as u16).to_be_bytes());
                out.extend_from_slice(&seq.to_be_bytes());
            }
        }
        let len = out.len() as u16;
        wr_be16(&mut out[2..], len);
        Some(out)
    }
}

impl Association {
    /// Sends a message on a channel, with that channel's delivery guarantees.
    /// Before the channel is acknowledged it goes ordered, as RFC 8832 section 6
    /// requires.
    pub fn send(&mut self, stream_id: u16, data: &[u8], binary: bool) -> Result<(), SendError> {
        self.check_send(data)?;
        let (unordered, max_retransmits) = self
            .channels
            .delivery(stream_id)
            .ok_or(SendError::NotOpen)?;
        let delivery = Delivery {
            stream_id,
            ppid: user_ppid(binary, data),
            unordered,
            max_retransmits,
        };
        self.submit(delivery, data)
    }

    /// Sends a text message on the primary channel (see
    /// [`Association::primary_stream`]), always reliable and ordered.
    pub fn send_text(&mut self, text: &str) -> Result<(), SendError> {
        self.send_primary(text.as_bytes(), false)
    }

    /// Sends a binary message on the primary channel, always reliable and
    /// ordered.
    pub fn send_binary(&mut self, data: &[u8]) -> Result<(), SendError> {
        self.send_primary(data, true)
    }

    fn send_primary(&mut self, data: &[u8], binary: bool) -> Result<(), SendError> {
        self.check_send(data)?;
        let stream_id = self.primary_stream().ok_or(SendError::NotOpen)?;
        self.submit(Delivery::reliable(stream_id, user_ppid(binary, data)), data)
    }

    fn check_send(&self, data: &[u8]) -> Result<(), SendError> {
        if data.len() > self.cfg.max_send_size {
            Err(SendError::TooLarge)
        } else if self.state != State::Established {
            Err(SendError::NotOpen)
        } else {
            Ok(())
        }
    }

    fn submit(&mut self, delivery: Delivery, data: &[u8]) -> Result<(), SendError> {
        // Get queued channel opens into the window ahead of this message.
        self.drain_pending();
        self.tx.queue(delivery, data)?;
        self.drain_pending();
        Ok(())
    }

    /// Sends a reliable ordered message with an explicit PPID, without needing a
    /// channel on the stream. Data channel users want [`Association::send`].
    pub fn send_message(
        &mut self,
        stream_id: u16,
        ppid: u32,
        data: &[u8],
    ) -> Result<(), SendError> {
        if self.state != State::Established {
            return Err(SendError::NotOpen);
        }
        self.tx.enqueue(Delivery::reliable(stream_id, ppid), data)
    }

    /// Bytes accepted for `stream_id` and not yet handed to `poll_transmit`,
    /// like `RTCDataChannel.bufferedAmount`.
    pub fn buffered_amount(&self, stream_id: u16) -> usize {
        self.tx.buffered_amount(stream_id)
    }

    /// Moves whatever was waiting for the association or for window room.
    pub(super) fn drain_pending(&mut self) {
        if self.state != State::Established {
            return;
        }
        if self.channels.flush_control(&mut self.tx) {
            self.tx.flush_pending();
        }
    }

    /// The next new DATA chunk that congestion and flow control allow.
    pub(super) fn next_data_packet(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if self.state != State::Established {
            return None;
        }
        let tx = &mut self.tx;
        let chunk = tx.chunks.get(tx.next_send)?;
        let len = chunk.len();
        if tx.peer_rwnd == 0 {
            // RFC 9260 section 6.1: one zero window probe at a time.
            if tx.flight_bytes > 0 {
                return None;
            }
        } else if tx.flight_bytes > 0 && tx.flight_bytes + len > tx.cwnd.min(tx.peer_rwnd) {
            return None;
        }
        let encoded = chunk.encode();
        let pkt = self.build_packet(self.peer_vtag, &encoded)?;
        let tx = &mut self.tx;
        tx.chunks[tx.next_send].sent = true;
        tx.flight_bytes += len;
        tx.next_send += 1;
        tx.t3.get_or_insert(now_ms.saturating_add(self.rto_ms));
        Some(pkt)
    }

    fn retransmit(&mut self, index: usize) {
        let chunk = &mut self.tx.chunks[index];
        chunk.retransmits = chunk.retransmits.saturating_add(1);
        let encoded = chunk.encode();
        self.push_packet(self.peer_vtag, &encoded);
    }

    fn send_forward_tsn(&mut self) {
        if let Some(chunk) = self.tx.forward_tsn() {
            self.push_packet(self.peer_vtag, &chunk);
        }
    }

    /// T3-rtx expiry.
    pub(super) fn handle_t3(&mut self, now_ms: u64) {
        if self.tx.next_send == 0 {
            self.tx.t3 = None;
            return;
        }
        self.tx.ssthresh = (self.tx.cwnd / 2).max(CWND_MIN);
        self.tx.cwnd = CWND_MIN;

        let mut budget = T3_BURST;
        let mut i = 0;
        while i < self.tx.next_send {
            let chunk = &self.tx.chunks[i];
            if chunk.ack == Ack::No && !chunk.abandoned {
                if chunk.out_of_retransmits() {
                    self.tx.abandon(i);
                } else if budget > 0 {
                    self.retransmit(i);
                    self.tx.chunks[i].miss_indications = 0;
                    budget -= 1;
                }
            }
            i += 1;
        }
        self.send_forward_tsn();
        self.back_off();
        self.tx.t3 = Some(now_ms.saturating_add(self.rto_ms));
    }

    pub(super) fn handle_sack(&mut self, body: &[u8], now_ms: u64) {
        if self.state != State::Established || body.len() < 12 {
            return;
        }
        let cum = rd_be32(body);
        let rwnd = rd_be32(&body[4..]);
        let gaps = usize::from(rd_be16(&body[8..]));
        if 12 + gaps * 4 > body.len() {
            return;
        }

        let tx = &mut self.tx;
        // A SACK older than what has already been acknowledged is stale.
        if tx.next_send > 0 && tsn_lt(cum, tx.chunks[0].tsn.wrapping_sub(1)) {
            return;
        }
        tx.peer_rwnd = rwnd;

        let mut acked = 0u32;
        let mut cum_advanced = false;
        while tx.next_send > 0 && tsn_le(tx.chunks[0].tsn, cum) {
            let Some(chunk) = tx.chunks.pop_front() else {
                break;
            };
            tx.next_send -= 1;
            cum_advanced = true;
            if chunk.sent && chunk.ack == Ack::No && !chunk.abandoned {
                tx.remove_from_flight(chunk.len());
                acked += chunk.len();
            }
        }

        // RFC 9260 section 6.2: the peer may withdraw an earlier gap ack.
        for chunk in tx.chunks.iter_mut().take(tx.next_send) {
            if chunk.ack == Ack::Gap {
                chunk.ack = Ack::Unconfirmed;
            }
        }

        let mut highest_gap = cum;
        for block in body[12..12 + gaps * 4].as_chunks::<4>().0 {
            let start = rd_be16(block);
            let end = rd_be16(&block[2..]);
            if start == 0 || end < start {
                continue;
            }
            let lo = cum.wrapping_add(u32::from(start));
            let hi = cum.wrapping_add(u32::from(end));
            if tsn_lt(highest_gap, hi) {
                highest_gap = hi;
            }
            for i in 0..tx.next_send {
                let chunk = &mut tx.chunks[i];
                if tsn_le(lo, chunk.tsn) && tsn_le(chunk.tsn, hi) {
                    let newly = chunk.ack == Ack::No && !chunk.abandoned;
                    chunk.ack = Ack::Gap;
                    if newly {
                        let len = chunk.len();
                        tx.remove_from_flight(len);
                        acked += len;
                    }
                }
            }
        }

        let mut reneged = false;
        for chunk in tx.chunks.iter_mut().take(tx.next_send) {
            if chunk.ack == Ack::Unconfirmed {
                chunk.ack = Ack::No;
                if !chunk.abandoned {
                    tx.flight_bytes += chunk.data.len() as u32;
                    reneged = true;
                }
            }
        }
        if reneged && tx.t3.is_none() {
            tx.t3 = Some(now_ms.saturating_add(self.rto_ms));
        }

        if gaps > 0 {
            let mut budget = FAST_RTX_BURST;
            let mut i = 0;
            while i < self.tx.next_send && budget > 0 {
                let chunk = &mut self.tx.chunks[i];
                if chunk.ack == Ack::No && !chunk.abandoned && tsn_lt(chunk.tsn, highest_gap) {
                    chunk.miss_indications = chunk.miss_indications.saturating_add(1);
                    if chunk.miss_indications == 3 {
                        if chunk.out_of_retransmits() {
                            self.tx.abandon(i);
                        } else {
                            self.retransmit(i);
                            budget -= 1;
                        }
                    }
                }
                i += 1;
            }
        }

        let tx = &mut self.tx;
        if acked > 0 {
            let grow = if tx.cwnd < tx.ssthresh {
                acked
            } else {
                CHUNK_PAYLOAD as u32
            };
            tx.cwnd = tx.cwnd.saturating_add(grow).min(DEFAULT_RWND);
        }
        if tx.next_send == 0 {
            tx.t3 = None;
            self.rto_ms = RTO_MIN_MS;
        } else if cum_advanced {
            self.rto_ms = RTO_MIN_MS;
            tx.t3 = Some(now_ms.saturating_add(self.rto_ms));
        }

        self.send_forward_tsn();
        self.drain_pending();
    }
}
