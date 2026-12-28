//! Sent video packets kept, before encryption, for retransmission.

const SLOTS: usize = 2048;
const MAX_AGE_MS: u64 = 2000;

#[derive(Debug, Default, Clone)]
pub(super) struct Entry {
    valid: bool,
    seq: u16,
    pub header_len: usize,
    /// Offset of the transport-cc sequence number, if the header has one.
    pub twcc_offset: Option<usize>,
    send_ms: u64,
    pub last_rtx_ms: u64,
    pub packet: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct History {
    slots: Vec<Entry>,
}

impl History {
    pub fn new() -> Self {
        Self {
            slots: vec![Entry::default(); SLOTS],
        }
    }

    pub fn record(
        &mut self,
        packet: &[u8],
        header_len: usize,
        twcc_offset: Option<usize>,
        now_ms: u64,
    ) {
        if packet.len() < 12 {
            return;
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let entry = &mut self.slots[usize::from(seq) % SLOTS];
        entry.valid = true;
        entry.seq = seq;
        entry.header_len = header_len.max(12);
        entry.twcc_offset = twcc_offset;
        entry.send_ms = now_ms;
        entry.last_rtx_ms = 0;
        // Reusing the buffer means each slot allocates once.
        entry.packet.clear();
        entry.packet.extend_from_slice(packet);
    }

    /// The packet with this sequence number, if it was sent recently enough to
    /// be worth repeating.
    pub fn get(&mut self, seq: u16, now_ms: u64) -> Option<&mut Entry> {
        let entry = &mut self.slots[usize::from(seq) % SLOTS];
        let fresh = entry.valid
            && entry.seq == seq
            && now_ms >= entry.send_ms
            && now_ms - entry.send_ms <= MAX_AGE_MS;
        fresh.then_some(entry)
    }
}
