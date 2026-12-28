//! Data channel establishment (RFC 8832) and message dispatch.

use super::tx::{Delivery, Sender};
use super::{
    Association, ChannelOptions, Event, MAX_STREAMS, PPID_BINARY, PPID_BINARY_EMPTY, PPID_DCEP,
    PPID_STRING, PPID_STRING_EMPTY, SendError,
};
use crate::wire::{rd_be16, rd_be32, wr_be16, wr_be32};

const ACK: u8 = 0x02;
const OPEN: u8 = 0x03;

const TYPE_RELIABLE: u8 = 0x00;
const TYPE_REXMIT: u8 = 0x01;
const TYPE_UNORDERED: u8 = 0x80;
/// "Normal" priority (RFC 8831 section 6.4).
const PRIORITY: u16 = 256;
/// Longest label kept. Longer labels from the peer are cut.
pub(super) const MAX_LABEL: usize = 127;

struct Channel {
    label: String,
    options: ChannelOptions,
    /// We sent the OPEN and are the one waiting for the ACK.
    awaiting_ack: bool,
    /// The OPEN has not yet found room in the send window.
    open_unsent: bool,
}

impl Channel {
    fn encode_open(&self) -> Vec<u8> {
        let label = self.label.as_bytes();
        let mut msg = vec![0; 12];
        msg[0] = OPEN;
        msg[1] = match self.options.max_retransmits {
            Some(_) => TYPE_REXMIT,
            None => TYPE_RELIABLE,
        };
        if !self.options.ordered {
            msg[1] |= TYPE_UNORDERED;
        }
        wr_be16(&mut msg[2..], PRIORITY);
        wr_be32(
            &mut msg[4..],
            u32::from(self.options.max_retransmits.unwrap_or(0)),
        );
        wr_be16(&mut msg[8..], label.len() as u16);
        msg.extend_from_slice(label);
        msg
    }
}

pub(super) struct Channels {
    /// Indexed by stream id.
    table: Vec<Option<Channel>>,
    /// Streams whose DCEP ACK is waiting for room in the send window.
    unsent_acks: u64,
    /// The stream `send_text` and `send_binary` use.
    primary: Option<u16>,
    /// Streams whose data may be acknowledged with a delay.
    bulk: u64,
}

impl Channels {
    pub(super) fn new() -> Self {
        Self {
            table: (0..MAX_STREAMS).map(|_| None).collect(),
            unsent_acks: 0,
            primary: None,
            bulk: 0,
        }
    }

    pub(super) fn close(&mut self) {
        self.table.iter_mut().for_each(|c| *c = None);
        self.unsent_acks = 0;
        self.primary = None;
    }

    fn get(&self, stream_id: u16) -> Option<&Channel> {
        self.table.get(usize::from(stream_id))?.as_ref()
    }

    /// Whether to send unordered, and the retransmission limit, on a stream.
    pub(super) fn delivery(&self, stream_id: u16) -> Option<(bool, Option<u16>)> {
        match self.get(stream_id) {
            Some(c) => Some((
                !c.options.ordered && !c.awaiting_ack,
                c.options.max_retransmits,
            )),
            // A peer may use a stream id we keep no state for.
            None => (self.primary == Some(stream_id)).then_some((false, None)),
        }
    }

    pub(super) fn is_bulk(&self, stream_id: u16) -> bool {
        stream_id < MAX_STREAMS && self.bulk & (1 << stream_id) != 0
    }

    /// "input" and "mouse" are acknowledged at once; anything else may wait.
    fn classify(&mut self, stream_id: u16, label: &str) {
        if stream_id < MAX_STREAMS {
            if label == "input" || label == "mouse" {
                self.bulk &= !(1 << stream_id);
            } else {
                self.bulk |= 1 << stream_id;
            }
        }
    }

    /// "input" is preferred as the primary channel and "mouse" never is.
    fn consider_primary(&mut self, stream_id: u16, label: &str) {
        if label != "mouse" && (self.primary.is_none() || label == "input") {
            self.primary = Some(stream_id);
        }
    }

    /// Puts waiting ACKs and OPENs into the window. False if some did not fit,
    /// in which case user data has to wait behind them.
    pub(super) fn flush_control(&mut self, tx: &mut Sender) -> bool {
        while self.unsent_acks != 0 {
            let stream_id = self.unsent_acks.trailing_zeros() as u16;
            let delivery = Delivery::reliable(stream_id, PPID_DCEP);
            if tx.enqueue(delivery, &[ACK]).is_err() {
                return false;
            }
            self.unsent_acks &= self.unsent_acks - 1;
        }
        for (stream_id, channel) in self.table.iter_mut().enumerate() {
            if let Some(channel) = channel.as_mut().filter(|c| c.open_unsent) {
                let delivery = Delivery::reliable(stream_id as u16, PPID_DCEP);
                if tx.enqueue(delivery, &channel.encode_open()).is_err() {
                    return false;
                }
                channel.open_unsent = false;
            }
        }
        true
    }
}

impl Association {
    /// Opens a data channel and returns its stream id. It may be called before
    /// the association is established; the OPEN is then sent once it is.
    /// [`Event::ChannelOpen`] reports the peer's acknowledgement.
    pub fn open_channel(&mut self, label: &str, options: ChannelOptions) -> Result<u16, SendError> {
        if self.closed {
            return Err(SendError::NotOpen);
        }
        if label.len() > MAX_LABEL {
            return Err(SendError::TooLarge);
        }
        // RFC 8832 section 6: even stream ids for the DTLS client, odd for the server.
        let first = u16::from(!self.cfg.is_client);
        let stream_id = (first..MAX_STREAMS)
            .step_by(2)
            .find(|&id| self.channels.get(id).is_none())
            .ok_or(SendError::Full)?;
        self.channels.classify(stream_id, label);
        self.channels.table[usize::from(stream_id)] = Some(Channel {
            label: label.to_owned(),
            options,
            awaiting_ack: true,
            open_unsent: true,
        });
        self.drain_pending();
        Ok(stream_id)
    }

    /// True once a channel usable as the primary one is open.
    pub fn is_dc_open(&self) -> bool {
        self.channels.primary.is_some()
    }

    /// The stream `send_text` and `send_binary` use: the "input" channel if
    /// there is one, otherwise the first channel that is not "mouse".
    pub fn primary_stream(&self) -> Option<u16> {
        self.channels.primary
    }

    /// Marks a channel we opened as acknowledged.
    fn confirm_channel(&mut self, stream_id: u16) {
        let Some(Some(channel)) = self.channels.table.get_mut(usize::from(stream_id)) else {
            return;
        };
        if channel.awaiting_ack {
            channel.awaiting_ack = false;
            let label = channel.label.clone();
            self.channels.consider_primary(stream_id, &label);
            self.push_event(Event::ChannelOpen { stream_id, label });
        }
    }

    pub(super) fn dispatch_message(&mut self, stream_id: u16, ppid: u32, mut data: Vec<u8>) {
        let binary = match ppid {
            PPID_DCEP => return self.handle_dcep(stream_id, &data),
            PPID_STRING => false,
            PPID_BINARY => true,
            PPID_STRING_EMPTY => {
                data.clear();
                false
            }
            PPID_BINARY_EMPTY => {
                data.clear();
                true
            }
            _ => return,
        };
        // Data from the peer on our channel implies it saw the OPEN.
        self.confirm_channel(stream_id);
        self.push_event(Event::Message {
            stream_id,
            binary,
            data,
        });
    }

    fn handle_dcep(&mut self, stream_id: u16, msg: &[u8]) {
        match msg.first() {
            Some(&OPEN) if msg.len() >= 12 => self.handle_open(stream_id, msg),
            Some(&ACK) => {
                if self.channels.get(stream_id).is_some() {
                    self.confirm_channel(stream_id);
                } else if self.channels.primary.is_none() {
                    // An ACK for an OPEN sent through `send_message`.
                    self.channels.primary = Some(stream_id);
                }
            }
            _ => {}
        }
    }

    fn handle_open(&mut self, stream_id: u16, msg: &[u8]) {
        let label_len = usize::from(rd_be16(&msg[8..]));
        let protocol_len = usize::from(rd_be16(&msg[10..]));
        if 12 + label_len + protocol_len > msg.len() {
            return;
        }
        let raw = &msg[12..12 + label_len.min(MAX_LABEL)];
        let raw = raw.split(|&b| b == 0).next().unwrap_or_default();
        let label = String::from_utf8_lossy(raw).into_owned();

        self.channels.classify(stream_id, &label);
        self.channels.consider_primary(stream_id, &label);
        if stream_id < MAX_STREAMS {
            let max_retransmits = (msg[1] & 0x7f == TYPE_REXMIT)
                .then(|| rd_be32(&msg[4..]).min(u32::from(u16::MAX)) as u16);
            self.channels.table[usize::from(stream_id)] = Some(Channel {
                label: label.clone(),
                options: ChannelOptions {
                    ordered: msg[1] & TYPE_UNORDERED == 0,
                    max_retransmits,
                },
                awaiting_ack: false,
                open_unsent: false,
            });
        }
        if self
            .tx
            .enqueue(Delivery::reliable(stream_id, PPID_DCEP), &[ACK])
            .is_err()
            && stream_id < MAX_STREAMS
        {
            self.channels.unsent_acks |= 1 << stream_id;
        }
        self.push_event(Event::ChannelOpen { stream_id, label });
    }
}
