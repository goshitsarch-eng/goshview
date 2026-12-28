//! SCTP over DTLS (RFC 9260, RFC 8261) with DCEP data channels (RFC 8831,
//! RFC 8832) and partial reliability (RFC 3758).
//!
//! Port of TailRTC's `sctp.c` and `sctp_data.c`, extended so that either end of
//! the association can be the viewer: it can open channels, send on any of
//! them, and send unordered or unreliable messages.
//!
//! The [`Association`] does no I/O. The caller feeds it decrypted DTLS records
//! and the time, then drains what it produced:
//!
//! 1. Call one of [`Association::start`], [`Association::feed_packet`],
//!    [`Association::tick`], [`Association::open_channel`] or a `send` method.
//! 2. Drain [`Association::poll_event`] and [`Association::poll_transmit`].
//! 3. Call [`Association::tick`] again no later than
//!    [`Association::next_timeout_ms`] milliseconds from now.
//!
//! When the transport cannot take a packet, stop calling `poll_transmit`. New
//! data stays queued and no retransmission timer runs for it.
//!
//! Times are milliseconds from any monotonic origin. An association is used
//! once: after [`Event::Closed`] it stays closed.

use std::collections::VecDeque;
use std::fmt;

use crate::crypto::{ct_eq, hmac_sha256, random_fill};
use crate::wire::{crc32c, rd_be16, rd_be32, wr_be16, wr_be32, wr_be64};

mod dcep;
mod rx;
#[cfg(test)]
mod tests;
mod tx;

/// Largest data channel message that can be sent or reassembled.
pub const MAX_MESSAGE_SIZE: usize = 262_144;
/// Streams offered in each direction. Channel stream ids are below this.
pub const MAX_STREAMS: u16 = 64;

/// Payload protocol identifiers (RFC 8831).
pub const PPID_DCEP: u32 = 50;
pub const PPID_STRING: u32 = 51;
pub const PPID_BINARY: u32 = 53;
pub const PPID_STRING_EMPTY: u32 = 56;
pub const PPID_BINARY_EMPTY: u32 = 57;

const CHUNK_DATA: u8 = 0;
const CHUNK_INIT: u8 = 1;
const CHUNK_INIT_ACK: u8 = 2;
const CHUNK_SACK: u8 = 3;
const CHUNK_HEARTBEAT: u8 = 4;
const CHUNK_HEARTBEAT_ACK: u8 = 5;
const CHUNK_ABORT: u8 = 6;
const CHUNK_SHUTDOWN: u8 = 7;
const CHUNK_SHUTDOWN_ACK: u8 = 8;
const CHUNK_COOKIE_ECHO: u8 = 10;
const CHUNK_COOKIE_ACK: u8 = 11;
const CHUNK_SHUTDOWN_COMPLETE: u8 = 14;
const CHUNK_FORWARD_TSN: u8 = 192;

const DATA_FLAG_E: u8 = 0x01;
const DATA_FLAG_B: u8 = 0x02;
const DATA_FLAG_U: u8 = 0x04;
const ABORT_FLAG_T: u8 = 0x01;

const DEFAULT_PORT: u16 = 5000;
const HEADER_LEN: usize = 12;
const MAX_PACKET: usize = 1400;
/// Largest HEARTBEAT-ACK. Bigger HEARTBEATs are path MTU probes (RFC 4821).
const MAX_HEARTBEAT_ACK: usize = 1120;

const COOKIE_MAGIC: u32 = 0x5452_4331; // "TRC1"
const COOKIE_LEN: usize = 48;
const COOKIE_LIFETIME_MS: u64 = 60_000;
const MAX_PEER_COOKIE: usize = 512;
const PARAM_STATE_COOKIE: u16 = 0x0007;
const PARAM_FORWARD_TSN: u16 = 0xC000;

/// Receive window advertised to the peer.
const RX_RWND: u32 = 8192;
/// Peer window assumed until it tells us otherwise.
const DEFAULT_RWND: u32 = 262_144;

const RTO_MIN_MS: u64 = 200;
const RTO_MAX_MS: u64 = 1000;

/// Packets waiting for `poll_transmit`. Data chunks are not queued here until
/// they are retransmitted, so this only fills if the caller stops draining.
const MAX_QUEUED_PACKETS: usize = 512;
/// Once this much is waiting for `poll_event`, incoming data is left
/// unacknowledged so that the peer retransmits it later.
const MAX_PENDING_EVENTS: usize = 1024;
const MAX_PENDING_EVENT_BYTES: usize = 1 << 20;

/// Fixed settings of one association.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Config {
    /// SCTP source port. 0 means 5000.
    pub local_port: u16,
    /// SCTP destination port. 0 means 5000.
    pub remote_port: u16,
    /// True on the DTLS client. That end sends INIT and uses even stream ids.
    pub is_client: bool,
    /// Largest message the peer accepts (SDP `a=max-message-size`). 0, or more
    /// than [`MAX_MESSAGE_SIZE`], means [`MAX_MESSAGE_SIZE`]. TailRTC's session
    /// layer assumes 65536 when the SDP has no such attribute.
    pub max_send_size: usize,
}

/// Delivery guarantees of a data channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelOptions {
    pub ordered: bool,
    /// `None` is fully reliable. `Some(n)` gives up on a message after `n`
    /// retransmissions, like `maxRetransmits` in the browser API.
    pub max_retransmits: Option<u16>,
}

impl ChannelOptions {
    /// Reliable and ordered: the "input" channel.
    pub const RELIABLE: Self = Self {
        ordered: true,
        max_retransmits: None,
    };
    /// Unordered and never retransmitted: the "mouse" channel.
    pub const UNRELIABLE: Self = Self {
        ordered: false,
        max_retransmits: Some(0),
    };
}

impl Default for ChannelOptions {
    fn default() -> Self {
        Self::RELIABLE
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The four-way handshake finished.
    Established,
    /// The peer opened a channel, or acknowledged one we opened.
    ChannelOpen { stream_id: u16, label: String },
    /// A complete data channel message. Text is not checked to be UTF-8.
    Message {
        stream_id: u16,
        binary: bool,
        data: Vec<u8>,
    },
    /// The peer shut down or aborted the association.
    Closed,
}

/// Why a received packet was not fully processed. Chunks before the faulty one
/// have already taken effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    BadChecksum,
    BadChunkLength,
    /// Wrong verification tag, invalid cookie, or otherwise not acceptable.
    Rejected,
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooShort => "SCTP packet too short",
            Self::BadChecksum => "SCTP checksum mismatch",
            Self::BadChunkLength => "SCTP chunk length out of range",
            Self::Rejected => "SCTP chunk rejected",
        })
    }
}

impl std::error::Error for PacketError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The message or label is larger than allowed.
    TooLarge,
    /// The association or channel is not open.
    NotOpen,
    /// The send buffer (or the stream id space) is full. Try again later.
    Full,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "message too large",
            Self::NotOpen => "data channel not open",
            Self::Full => "send buffer full",
        })
    }
}

impl std::error::Error for SendError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Listen,
    CookieWait,
    CookieEchoed,
    Established,
}

/// Serial number arithmetic (RFC 1982) for TSNs.
fn tsn_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn tsn_le(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 <= 0
}

fn tsn_gt(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

/// Bytes a chunk of length `len` occupies, including padding.
fn padded(len: usize) -> usize {
    (len + 3) & !3
}

/// One SCTP association and its data channels.
pub struct Association {
    cfg: Config,
    state: State,
    /// Set once the peer closes; `start` does nothing afterwards.
    closed: bool,

    local_vtag: u32,
    peer_vtag: u32,
    local_init_tsn: u32,
    cookie_secret: [u8; 32],
    peer_cookie: Vec<u8>,

    /// T1-init or T1-cookie deadline.
    t1: Option<u64>,
    /// Retransmission timeout shared by T1 and T3.
    rto_ms: u64,

    tx: tx::Sender,
    rx: rx::Receiver,
    channels: dcep::Channels,

    out: VecDeque<Vec<u8>>,
    events: VecDeque<Event>,
    event_bytes: usize,
}

impl fmt::Debug for Association {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Association")
            .field("config", &self.cfg)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Drop for Association {
    fn drop(&mut self) {
        self.cookie_secret.fill(0);
        std::hint::black_box(&self.cookie_secret);
    }
}

impl Association {
    pub fn new(config: Config) -> Self {
        let mut seed = [0u8; 40];
        random_fill(&mut seed);
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&seed[8..]);
        Self::with_secrets(config, rd_be32(&seed[0..]), rd_be32(&seed[4..]), secret)
    }

    fn with_secrets(mut cfg: Config, vtag: u32, init_tsn: u32, cookie_secret: [u8; 32]) -> Self {
        if cfg.local_port == 0 {
            cfg.local_port = DEFAULT_PORT;
        }
        if cfg.remote_port == 0 {
            cfg.remote_port = DEFAULT_PORT;
        }
        if cfg.max_send_size == 0 || cfg.max_send_size > MAX_MESSAGE_SIZE {
            cfg.max_send_size = MAX_MESSAGE_SIZE;
        }
        Self {
            cfg,
            state: if cfg.is_client {
                State::Closed
            } else {
                State::Listen
            },
            closed: false,
            local_vtag: if vtag == 0 { 0x5452_4301 } else { vtag },
            peer_vtag: 0,
            local_init_tsn: init_tsn,
            cookie_secret,
            peer_cookie: Vec::new(),
            t1: None,
            rto_ms: RTO_MIN_MS,
            tx: tx::Sender::new(init_tsn),
            rx: rx::Receiver::new(),
            channels: dcep::Channels::new(),
            out: VecDeque::new(),
            events: VecDeque::new(),
            event_bytes: 0,
        }
    }

    /// Begins the handshake on the client. The server just waits.
    pub fn start(&mut self, now_ms: u64) {
        if self.cfg.is_client && self.state == State::Closed && !self.closed {
            self.state = State::CookieWait;
            self.send_init(now_ms);
        }
    }

    pub fn is_established(&self) -> bool {
        self.state == State::Established
    }

    /// Handles one SCTP packet received over DTLS.
    pub fn feed_packet(&mut self, pkt: &[u8], now_ms: u64) -> Result<(), PacketError> {
        if pkt.len() < 16 {
            return Err(PacketError::TooShort);
        }
        let mut zeroed = pkt.to_vec();
        zeroed[8..12].fill(0);
        if crc32c(&zeroed).to_le_bytes() != pkt[8..12] {
            return Err(PacketError::BadChecksum);
        }

        self.rx.sack_now = false;
        let result = self.feed_chunks(rd_be32(&pkt[4..]), pkt, now_ms);
        let sack = result.is_ok() && self.rx.sack_now && self.state == State::Established;
        self.rx.sack_now = false;
        if sack {
            self.send_sack();
        }
        result
    }

    fn feed_chunks(&mut self, vtag: u32, pkt: &[u8], now_ms: u64) -> Result<(), PacketError> {
        let mut off = HEADER_LEN;
        while off + 4 <= pkt.len() {
            let kind = pkt[off];
            let flags = pkt[off + 1];
            let len = usize::from(rd_be16(&pkt[off + 2..]));
            if len < 4 || off + len > pkt.len() {
                return Err(PacketError::BadChunkLength);
            }
            let body = &pkt[off + 4..off + len];
            let ours = vtag == self.local_vtag;
            let require_ours = || {
                if ours {
                    Ok(())
                } else {
                    Err(PacketError::Rejected)
                }
            };

            match kind {
                CHUNK_INIT => self.handle_init(vtag, body, now_ms)?,
                CHUNK_INIT_ACK => {
                    require_ours()?;
                    self.handle_init_ack(body, now_ms)?;
                }
                CHUNK_COOKIE_ECHO => self.handle_cookie_echo(vtag, body, now_ms)?,
                CHUNK_COOKIE_ACK => {
                    require_ours()?;
                    if self.state == State::CookieEchoed {
                        self.establish();
                        self.drain_pending();
                    }
                }
                CHUNK_DATA => {
                    require_ours()?;
                    self.handle_data(flags, body, now_ms);
                }
                CHUNK_SACK => {
                    require_ours()?;
                    self.handle_sack(body, now_ms);
                }
                CHUNK_FORWARD_TSN => {
                    require_ours()?;
                    self.handle_forward_tsn(body);
                }
                CHUNK_HEARTBEAT => {
                    require_ours()?;
                    self.handle_heartbeat(body);
                }
                CHUNK_SHUTDOWN => {
                    if ours {
                        self.push_packet(self.peer_vtag, &[CHUNK_SHUTDOWN_ACK, 0, 0, 4]);
                        self.close();
                    }
                }
                CHUNK_SHUTDOWN_ACK => {
                    if ours {
                        self.push_packet(self.peer_vtag, &[CHUNK_SHUTDOWN_COMPLETE, 0, 0, 4]);
                        self.close();
                    }
                }
                CHUNK_ABORT => {
                    let associated = matches!(
                        self.state,
                        State::CookieWait | State::CookieEchoed | State::Established
                    );
                    let tag_ok = if flags & ABORT_FLAG_T != 0 {
                        self.peer_vtag != 0 && vtag == self.peer_vtag
                    } else {
                        ours
                    };
                    if !(associated && tag_ok) {
                        return Err(PacketError::Rejected);
                    }
                    self.close();
                    return Ok(());
                }
                _ => {}
            }

            if padded(len) > pkt.len() - off {
                break;
            }
            off += padded(len);
        }
        Ok(())
    }

    fn handle_init(&mut self, vtag: u32, body: &[u8], now_ms: u64) -> Result<(), PacketError> {
        if vtag != 0 || body.len() < 16 {
            return Err(PacketError::Rejected);
        }
        let peer_vtag = rd_be32(body);
        if peer_vtag == 0 {
            return Err(PacketError::Rejected);
        }
        self.send_init_ack(peer_vtag, rd_be32(&body[12..]), rd_be32(&body[4..]), now_ms);
        Ok(())
    }

    fn handle_init_ack(&mut self, body: &[u8], now_ms: u64) -> Result<(), PacketError> {
        if body.len() < 16 {
            return Err(PacketError::Rejected);
        }
        if self.state != State::CookieWait {
            return Ok(());
        }
        let peer_vtag = rd_be32(body);
        let peer_rwnd = rd_be32(&body[4..]);
        let peer_tsn = rd_be32(&body[12..]);
        if peer_vtag == 0 {
            return Err(PacketError::Rejected);
        }

        let mut off = 16;
        let mut cookie = None;
        while off + 4 <= body.len() {
            let kind = rd_be16(&body[off..]);
            let len = usize::from(rd_be16(&body[off + 2..]));
            if len < 4 || off + len > body.len() {
                break;
            }
            if kind == PARAM_STATE_COOKIE {
                cookie = Some(&body[off + 4..off + len]);
                break;
            }
            if padded(len) > body.len() - off {
                break;
            }
            off += padded(len);
        }

        if let Some(cookie) = cookie.filter(|c| !c.is_empty() && c.len() <= MAX_PEER_COOKIE) {
            self.set_peer(peer_vtag, peer_tsn, peer_rwnd);
            self.peer_cookie = cookie.to_vec();
            self.state = State::CookieEchoed;
            self.send_cookie_echo(now_ms);
        }
        Ok(())
    }

    fn set_peer(&mut self, vtag: u32, init_tsn: u32, rwnd: u32) {
        self.peer_vtag = vtag;
        self.rx.cum_tsn = init_tsn.wrapping_sub(1);
        self.rx.has_cum = true;
        self.tx.peer_rwnd = if rwnd > 0 { rwnd } else { DEFAULT_RWND };
    }

    fn handle_cookie_echo(
        &mut self,
        vtag: u32,
        body: &[u8],
        now_ms: u64,
    ) -> Result<(), PacketError> {
        if self.state == State::Closed || vtag != self.local_vtag || body.len() != COOKIE_LEN {
            return Err(PacketError::Rejected);
        }
        if rd_be32(body) != COOKIE_MAGIC || rd_be32(&body[4..]) != self.local_vtag {
            return Err(PacketError::Rejected);
        }
        let mac = hmac_sha256(&self.cookie_secret, &body[..32]);
        if !ct_eq(&mac[..16], &body[32..]) {
            return Err(PacketError::Rejected);
        }
        let issued = (u64::from(rd_be32(&body[24..])) << 32) | u64::from(rd_be32(&body[28..]));
        if now_ms < issued || now_ms - issued > COOKIE_LIFETIME_MS {
            return Err(PacketError::Rejected);
        }
        if self.state != State::Established {
            self.set_peer(
                rd_be32(&body[8..]),
                rd_be32(&body[16..]),
                rd_be32(&body[20..]),
            );
            self.establish();
        }
        self.push_packet(self.peer_vtag, &[CHUNK_COOKIE_ACK, 0, 0, 4]);
        self.drain_pending();
        Ok(())
    }

    fn handle_heartbeat(&mut self, body: &[u8]) {
        let len = 4 + body.len();
        if HEADER_LEN + padded(len) > MAX_HEARTBEAT_ACK {
            return;
        }
        let mut chunk = vec![0; padded(len)];
        chunk[0] = CHUNK_HEARTBEAT_ACK;
        wr_be16(&mut chunk[2..], len as u16);
        chunk[4..len].copy_from_slice(body);
        self.push_packet(self.peer_vtag, &chunk);
    }

    fn establish(&mut self) {
        self.state = State::Established;
        self.t1 = None;
        self.push_event(Event::Established);
    }

    fn close(&mut self) {
        self.state = State::Closed;
        self.t1 = None;
        self.tx.clear();
        self.rx.sack_timer = None;
        self.rx.sack_now = false;
        self.channels.close();
        if !self.closed {
            self.closed = true;
            self.push_event(Event::Closed);
        }
    }

    /// Runs the timers that are due.
    pub fn tick(&mut self, now_ms: u64) {
        if self.t1.is_some_and(|t| now_ms >= t) {
            self.back_off();
            match self.state {
                State::CookieWait => self.send_init(now_ms),
                State::CookieEchoed => self.send_cookie_echo(now_ms),
                _ => self.t1 = None,
            }
        }
        if self.rx.sack_timer.is_some_and(|t| now_ms >= t) {
            self.send_sack();
        }
        if self.state == State::Established && self.tx.t3.is_some_and(|t| now_ms >= t) {
            self.handle_t3(now_ms);
        }
        self.drain_pending();
    }

    fn back_off(&mut self) {
        if self.rto_ms < RTO_MAX_MS {
            self.rto_ms = (self.rto_ms * 2).min(RTO_MAX_MS);
        }
    }

    /// Milliseconds until [`Association::tick`] has work, or `None` if no timer
    /// is running.
    pub fn next_timeout_ms(&self, now_ms: u64) -> Option<u64> {
        let t3 = self.tx.t3.filter(|_| self.state == State::Established);
        [self.rx.sack_timer, self.t1, t3]
            .into_iter()
            .flatten()
            .map(|t| t.saturating_sub(now_ms))
            .min()
    }

    /// The next SCTP packet to send over DTLS. Call until it returns `None`,
    /// or stop early while the transport cannot send.
    pub fn poll_transmit(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if let Some(pkt) = self.out.pop_front() {
            return Some(pkt);
        }
        self.next_data_packet(now_ms)
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        let event = self.events.pop_front()?;
        self.event_bytes -= event_cost(&event);
        Some(event)
    }

    fn push_event(&mut self, event: Event) {
        self.event_bytes += event_cost(&event);
        self.events.push_back(event);
    }

    fn events_full(&self) -> bool {
        self.events.len() >= MAX_PENDING_EVENTS || self.event_bytes >= MAX_PENDING_EVENT_BYTES
    }

    /// Frames `chunks` as a packet, or `None` if it would exceed the MTU.
    fn build_packet(&self, vtag: u32, chunks: &[u8]) -> Option<Vec<u8>> {
        let len = HEADER_LEN + chunks.len();
        if len > MAX_PACKET {
            return None;
        }
        let mut pkt = Vec::with_capacity(len);
        pkt.extend_from_slice(&self.cfg.local_port.to_be_bytes());
        pkt.extend_from_slice(&self.cfg.remote_port.to_be_bytes());
        pkt.extend_from_slice(&vtag.to_be_bytes());
        pkt.extend_from_slice(&[0; 4]);
        pkt.extend_from_slice(chunks);
        let crc = crc32c(&pkt);
        pkt[8..12].copy_from_slice(&crc.to_le_bytes());
        Some(pkt)
    }

    fn push_packet(&mut self, vtag: u32, chunks: &[u8]) {
        if let Some(pkt) = self.build_packet(vtag, chunks) {
            if self.out.len() >= MAX_QUEUED_PACKETS {
                self.out.pop_front();
            }
            self.out.push_back(pkt);
        }
    }

    /// The fields INIT and INIT-ACK have in common.
    fn write_init_fields(&self, chunk: &mut [u8]) {
        wr_be32(&mut chunk[4..], self.local_vtag);
        wr_be32(&mut chunk[8..], RX_RWND);
        wr_be16(&mut chunk[12..], MAX_STREAMS);
        wr_be16(&mut chunk[14..], MAX_STREAMS);
        wr_be32(&mut chunk[16..], self.local_init_tsn);
    }

    fn send_init(&mut self, now_ms: u64) {
        let mut chunk = [0u8; 24];
        chunk[0] = CHUNK_INIT;
        wr_be16(&mut chunk[2..], 24);
        self.write_init_fields(&mut chunk);
        wr_be16(&mut chunk[20..], PARAM_FORWARD_TSN);
        wr_be16(&mut chunk[22..], 4);
        self.push_packet(0, &chunk);
        self.t1 = Some(now_ms.saturating_add(self.rto_ms));
    }

    fn send_init_ack(&mut self, peer_vtag: u32, peer_tsn: u32, peer_rwnd: u32, now_ms: u64) {
        let mut cookie = [0u8; COOKIE_LEN];
        wr_be32(&mut cookie[0..], COOKIE_MAGIC);
        wr_be32(&mut cookie[4..], self.local_vtag);
        wr_be32(&mut cookie[8..], peer_vtag);
        wr_be32(&mut cookie[12..], self.local_init_tsn);
        wr_be32(&mut cookie[16..], peer_tsn);
        wr_be32(&mut cookie[20..], peer_rwnd);
        wr_be64(&mut cookie[24..], now_ms);
        let mac = hmac_sha256(&self.cookie_secret, &cookie[..32]);
        cookie[32..].copy_from_slice(&mac[..16]);

        let mut chunk = [0u8; 20 + 4 + COOKIE_LEN + 4];
        chunk[0] = CHUNK_INIT_ACK;
        let len = chunk.len() as u16;
        wr_be16(&mut chunk[2..], len);
        self.write_init_fields(&mut chunk);
        wr_be16(&mut chunk[20..], PARAM_STATE_COOKIE);
        wr_be16(&mut chunk[22..], (4 + COOKIE_LEN) as u16);
        chunk[24..24 + COOKIE_LEN].copy_from_slice(&cookie);
        wr_be16(&mut chunk[24 + COOKIE_LEN..], PARAM_FORWARD_TSN);
        wr_be16(&mut chunk[26 + COOKIE_LEN..], 4);
        self.push_packet(peer_vtag, &chunk);
    }

    fn send_cookie_echo(&mut self, now_ms: u64) {
        let n = self.peer_cookie.len();
        if n == 0 || n > MAX_PEER_COOKIE {
            return;
        }
        let len = 4 + n;
        let mut chunk = vec![0; padded(len)];
        chunk[0] = CHUNK_COOKIE_ECHO;
        wr_be16(&mut chunk[2..], len as u16);
        chunk[4..len].copy_from_slice(&self.peer_cookie);
        self.push_packet(self.peer_vtag, &chunk);
        self.t1 = Some(now_ms.saturating_add(self.rto_ms));
    }
}

fn event_cost(event: &Event) -> usize {
    match event {
        Event::Message { data, .. } => data.len(),
        Event::ChannelOpen { label, .. } => label.len(),
        Event::Established | Event::Closed => 0,
    }
}
