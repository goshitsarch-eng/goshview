//! Port of `tests/sctp/support.h`.

use std::collections::VecDeque;

use crate::sctp::*;
use crate::wire::{crc32c, rd_be32, wr_be16, wr_be32};

/// Packets an endpoint has sent and the other has not yet received.
#[derive(Default)]
pub struct Wire {
    pub queue: VecDeque<Vec<u8>>,
    pub drop_every_n: u32,
    pub tx_counter: u32,
    pub dropped: u32,
}

impl Wire {
    fn send(&mut self, pkt: Vec<u8>) {
        self.tx_counter += 1;
        if self.drop_every_n > 0 && self.tx_counter.is_multiple_of(self.drop_every_n) {
            self.dropped += 1;
        } else {
            self.queue.push_back(pkt);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub stream_id: u16,
    pub binary: bool,
    pub data: Vec<u8>,
}

/// An association plus what it has sent and reported. Every operation drains
/// both, which is what the C callbacks did.
pub struct Ep {
    pub sctp: Association,
    pub wire: Wire,
    pub msgs: Vec<Msg>,
    pub opens: Vec<(u16, String)>,
    pub established: usize,
    pub closed: usize,
}

impl Ep {
    pub fn new(is_client: bool) -> Self {
        Self::with(Association::new(Config {
            is_client,
            ..Config::default()
        }))
    }

    pub fn with(sctp: Association) -> Self {
        Self {
            sctp,
            wire: Wire::default(),
            msgs: Vec::new(),
            opens: Vec::new(),
            established: 0,
            closed: 0,
        }
    }

    pub fn flush(&mut self, now: u64) {
        while let Some(pkt) = self.sctp.poll_transmit(now) {
            self.wire.send(pkt);
        }
        while let Some(event) = self.sctp.poll_event() {
            match event {
                Event::Established => self.established += 1,
                Event::Closed => self.closed += 1,
                Event::ChannelOpen { stream_id, label } => self.opens.push((stream_id, label)),
                Event::Message {
                    stream_id,
                    binary,
                    data,
                } => self.msgs.push(Msg {
                    stream_id,
                    binary,
                    data,
                }),
            }
        }
    }

    pub fn start(&mut self, now: u64) {
        self.sctp.start(now);
        self.flush(now);
    }

    pub fn feed(&mut self, pkt: &[u8], now: u64) -> Result<(), PacketError> {
        let result = self.sctp.feed_packet(pkt, now);
        self.flush(now);
        result
    }

    pub fn tick(&mut self, now: u64) {
        self.sctp.tick(now);
        self.flush(now);
    }

    pub fn send_text(&mut self, text: &[u8], now: u64) -> Result<(), SendError> {
        let text = std::str::from_utf8(text).expect("test text is UTF-8");
        let result = self.sctp.send_text(text);
        self.flush(now);
        result
    }

    pub fn send(&mut self, sid: u16, data: &[u8], binary: bool, now: u64) -> Result<(), SendError> {
        let result = self.sctp.send(sid, data, binary);
        self.flush(now);
        result
    }

    pub fn send_message(
        &mut self,
        sid: u16,
        ppid: u32,
        data: &[u8],
        now: u64,
    ) -> Result<(), SendError> {
        let result = self.sctp.send_message(sid, ppid, data);
        self.flush(now);
        result
    }

    pub fn open(&mut self, label: &str, options: ChannelOptions, now: u64) -> u16 {
        let sid = self
            .sctp
            .open_channel(label, options)
            .expect("open_channel");
        self.flush(now);
        sid
    }

    pub fn last(&self) -> &[u8] {
        &self.msgs.last().expect("a message").data
    }

    pub fn payloads(&self) -> Vec<&[u8]> {
        self.msgs.iter().map(|m| m.data.as_slice()).collect()
    }

    pub fn discard(&mut self) {
        self.wire.queue.clear();
    }
}

pub fn pump(a: &mut Ep, b: &mut Ep, now: &mut u64, steps: usize) {
    for _ in 0..steps {
        let mut progressed = false;
        while let Some(pkt) = a.wire.queue.pop_front() {
            b.feed(&pkt, *now).expect("a to b");
            progressed = true;
        }
        while let Some(pkt) = b.wire.queue.pop_front() {
            a.feed(&pkt, *now).expect("b to a");
            progressed = true;
        }
        if !progressed {
            *now += 25;
        }
        a.tick(*now);
        b.tick(*now);
    }
}

/// A client and a server that have completed the handshake.
pub fn connected(now: &mut u64) -> (Ep, Ep) {
    let mut client = Ep::new(true);
    let mut server = Ep::new(false);
    client.start(*now);
    pump(&mut client, &mut server, now, 10);
    assert!(client.sctp.is_established());
    assert!(server.sctp.is_established());
    (client, server)
}

/// The body of a DCEP OPEN for a reliable channel, with zero priority.
pub fn dcep_open(channel_type: u8, label: &str) -> Vec<u8> {
    let mut msg = vec![0; 12];
    msg[0] = 0x03;
    msg[1] = channel_type;
    wr_be16(&mut msg[8..], label.len() as u16);
    msg.extend_from_slice(label.as_bytes());
    msg
}

pub fn build_raw(vtag: u32, chunks: &[u8]) -> Vec<u8> {
    let mut pkt = vec![0; 12];
    wr_be16(&mut pkt[0..], 5000);
    wr_be16(&mut pkt[2..], 5000);
    wr_be32(&mut pkt[4..], vtag);
    pkt.extend_from_slice(chunks);
    reseal(&mut pkt);
    pkt
}

/// Recomputes the checksum of a packet.
pub fn reseal(pkt: &mut [u8]) {
    pkt[8..12].fill(0);
    let crc = crc32c(pkt);
    pkt[8..12].copy_from_slice(&crc.to_le_bytes());
}

pub fn chunk(kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut chunk = vec![kind, flags, 0, 0];
    chunk.extend_from_slice(body);
    let len = chunk.len() as u16;
    wr_be16(&mut chunk[2..], len);
    chunk.resize(chunk.len().next_multiple_of(4), 0);
    chunk
}

pub fn data_chunk(tsn: u32, sid: u16, ssn: u16, ppid: u32, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&tsn.to_be_bytes());
    body.extend_from_slice(&sid.to_be_bytes());
    body.extend_from_slice(&ssn.to_be_bytes());
    body.extend_from_slice(&ppid.to_be_bytes());
    body.extend_from_slice(payload);
    chunk(0, flags, &body)
}

pub fn build_data(
    vtag: u32,
    tsn: u32,
    sid: u16,
    ssn: u16,
    ppid: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    build_raw(vtag, &data_chunk(tsn, sid, ssn, ppid, flags, payload))
}

pub fn build_sack(vtag: u32, cum: u32, rwnd: u32, gaps: &[(u16, u16)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&cum.to_be_bytes());
    body.extend_from_slice(&rwnd.to_be_bytes());
    body.extend_from_slice(&(gaps.len() as u16).to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    for &(start, end) in gaps {
        body.extend_from_slice(&start.to_be_bytes());
        body.extend_from_slice(&end.to_be_bytes());
    }
    build_raw(vtag, &chunk(3, 0, &body))
}

pub struct Handshake {
    pub server_vtag: u32,
    pub cookie: Vec<u8>,
}

impl Handshake {
    pub fn cookie_echo(&self) -> Vec<u8> {
        build_raw(self.server_vtag, &chunk(10, 0, &self.cookie))
    }
}

/// Runs INIT and INIT-ACK against `server` as a peer with a chosen initial TSN,
/// and COOKIE-ECHO too if `complete`.
pub fn synthetic_peer(
    server: &mut Ep,
    peer_vtag: u32,
    peer_tsn: u32,
    now: u64,
    complete: bool,
) -> Handshake {
    let mut body = Vec::new();
    body.extend_from_slice(&peer_vtag.to_be_bytes());
    body.extend_from_slice(&262_144u32.to_be_bytes());
    body.extend_from_slice(&64u16.to_be_bytes());
    body.extend_from_slice(&64u16.to_be_bytes());
    body.extend_from_slice(&peer_tsn.to_be_bytes());
    let init = build_raw(0, &chunk(1, 0, &body));
    assert_eq!(server.feed(&init, now), Ok(()));
    assert_eq!(server.wire.queue.len(), 1);

    let ack = server.wire.queue.pop_front().expect("INIT-ACK");
    assert!(ack.len() >= 12 + 24 + 48);
    assert_eq!(ack[12], 2);
    let handshake = Handshake {
        server_vtag: rd_be32(&ack[16..]),
        cookie: ack[36..84].to_vec(),
    };
    assert_ne!(handshake.server_vtag, 0);

    if complete {
        assert_eq!(server.feed(&handshake.cookie_echo(), now + 5), Ok(()));
        assert!(server.sctp.is_established());
        server.discard();
    }
    handshake
}
