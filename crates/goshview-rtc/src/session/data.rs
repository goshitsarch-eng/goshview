//! Joins an SCTP association to the sessions, which keep time as [`Instant`]s
//! and do not care about stream ids.

use std::time::{Duration, Instant};

use super::SessionError;
use super::clock::now_ms;
use crate::sctp::{Association, ChannelOptions, Config, Event, SendError};

/// Delivery guarantees a viewer asks for when it opens a channel.
#[derive(Debug, Clone, Copy)]
pub(super) enum Delivery {
    Reliable,
    /// Unordered and never resent, for pointer motion.
    Latest,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DataEvent {
    Open(String),
    Message { binary: bool, data: Vec<u8> },
}

pub(super) struct DataChannel {
    association: Association,
}

impl DataChannel {
    /// `is_client` is the DTLS role; `port` is the SCTP port both ends use and
    /// `max_send` the largest message the peer accepts.
    pub fn new(is_client: bool, port: u16, max_send: usize) -> Self {
        Self {
            association: Association::new(Config {
                local_port: port,
                remote_port: port,
                is_client,
                max_send_size: max_send,
            }),
        }
    }

    pub fn start(&mut self, now: Instant) {
        self.association.start(now_ms(now));
    }

    /// Opens a channel and returns its stream id.
    pub fn open(&mut self, label: &str, delivery: Delivery) -> Option<u16> {
        let options = match delivery {
            Delivery::Reliable => ChannelOptions::RELIABLE,
            Delivery::Latest => ChannelOptions::UNRELIABLE,
        };
        self.association.open_channel(label, options).ok()
    }

    pub fn is_open(&self) -> bool {
        self.association.is_dc_open()
    }

    pub fn handle_packet(&mut self, now: Instant, packet: &[u8]) {
        // A malformed or unexpected packet is dropped, as SCTP requires.
        let _ = self.association.feed_packet(packet, now_ms(now));
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        self.association.tick(now_ms(now));
    }

    pub fn next_timeout(&self, now: Instant) -> Option<Instant> {
        self.association
            .next_timeout_ms(now_ms(now))
            .map(|ms| now + Duration::from_millis(ms))
    }

    pub fn poll_transmit(&mut self, now: Instant) -> Option<Vec<u8>> {
        self.association.poll_transmit(now_ms(now))
    }

    /// Sends reliably on the main channel.
    pub fn send(&mut self, binary: bool, data: &[u8]) -> Result<(), SessionError> {
        let result = if binary {
            self.association.send_binary(data)
        } else {
            match std::str::from_utf8(data) {
                Ok(text) => self.association.send_text(text),
                Err(_) => return Err(SessionError::NotText),
            }
        };
        result.map_err(send_error)
    }

    /// Sends on one particular channel, unless an earlier message is still
    /// waiting there. Queued motion would only arrive late.
    pub fn send_latest(&mut self, stream: u16, data: &[u8]) -> Result<(), SessionError> {
        if self.association.buffered_amount(stream) > 0 {
            return Err(SessionError::Backlogged);
        }
        self.association
            .send(stream, data, true)
            .map_err(send_error)
    }

    pub fn poll_event(&mut self) -> Option<DataEvent> {
        loop {
            match self.association.poll_event()? {
                Event::ChannelOpen { label, .. } => return Some(DataEvent::Open(label)),
                Event::Message { binary, data, .. } => {
                    return Some(DataEvent::Message { binary, data });
                }
                Event::Established | Event::Closed => {}
            }
        }
    }
}

/// The largest message to send to a peer that advertised `offered`. 0 is
/// treated like a missing attribute, as TailRTC does.
pub(super) fn peer_limit(offered: u32) -> usize {
    let offered = if offered == 0 {
        crate::sdp::DEFAULT_MAX_MESSAGE_SIZE
    } else {
        offered
    };
    offered.min(crate::sdp::MAX_MESSAGE_SIZE) as usize
}

fn send_error(error: SendError) -> SessionError {
    match error {
        SendError::TooLarge => SessionError::MessageTooLarge,
        SendError::NotOpen => SessionError::NotConnected,
        SendError::Full => SessionError::Backlogged,
    }
}
