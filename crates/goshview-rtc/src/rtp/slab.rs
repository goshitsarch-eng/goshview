//! Fixed ring of preallocated packet buffers between the packetizer and the
//! pacer (port of TailRTC's `slab.c`). It has a single owner; a session that
//! packetizes on another thread puts it behind a lock.

use super::packetizer::PacketSink;

pub const SLAB_SLOTS: usize = 2048;
pub const SLAB_SLOT_SIZE: usize = 1500;
/// Largest packet accepted, leaving room for the SRTP authentication tag.
pub const SLAB_MAX_PACKET: usize = SLAB_SLOT_SIZE - 32;

/// A queued packet. The pacer may rewrite it in place (transport-wide sequence
/// number, SRTP protection).
#[derive(Debug, Clone, Copy)]
pub struct SlabSlot {
    pub data: [u8; SLAB_SLOT_SIZE],
    pub len: u16,
    pub header_len: u8,
    pub transport_cc_offset: Option<u8>,
    pub enqueue_ms: u64,
}

const EMPTY_SLOT: SlabSlot = SlabSlot {
    data: [0; SLAB_SLOT_SIZE],
    len: 0,
    header_len: 0,
    transport_cc_offset: None,
    enqueue_ms: 0,
};

impl SlabSlot {
    pub fn packet(&self) -> &[u8] {
        &self.data[..usize::from(self.len).min(SLAB_SLOT_SIZE)]
    }
}

#[derive(Debug, Clone)]
pub struct PacketSlab {
    slots: Vec<SlabSlot>,
    head: u32,
    tail: u32,
    drops: u64,
}

impl Default for PacketSlab {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketSlab {
    pub fn new() -> Self {
        Self {
            slots: vec![EMPTY_SLOT; SLAB_SLOTS],
            head: 0,
            tail: 0,
            drops: 0,
        }
    }

    pub fn used(&self) -> usize {
        self.head.wrapping_sub(self.tail) as usize
    }

    pub fn free_slots(&self) -> usize {
        SLAB_SLOTS - self.used()
    }

    /// Packets refused because the slab was full, plus [`add_drops`](Self::add_drops).
    pub fn drops(&self) -> u64 {
        self.drops
    }

    pub fn add_drops(&mut self, count: u64) {
        self.drops += count;
    }

    /// A sink that queues packets, recording the metadata the pacer needs.
    pub fn writer(
        &mut self,
        header_len: usize,
        transport_cc_offset: Option<usize>,
        enqueue_ms: u64,
    ) -> SlabWriter<'_> {
        SlabWriter {
            slab: self,
            header_len: header_len as u8,
            transport_cc_offset: transport_cc_offset.map(|o| o as u8),
            enqueue_ms,
        }
    }

    /// The oldest queued packet.
    pub fn front_mut(&mut self) -> Option<&mut SlabSlot> {
        if self.used() == 0 {
            return None;
        }
        Some(&mut self.slots[self.tail as usize % SLAB_SLOTS])
    }

    pub fn pop_front(&mut self) {
        if self.used() != 0 {
            self.tail = self.tail.wrapping_add(1);
        }
    }

    pub fn clear(&mut self) {
        self.tail = self.head;
    }
}

/// Sink returned by [`PacketSlab::writer`].
#[derive(Debug)]
pub struct SlabWriter<'a> {
    slab: &'a mut PacketSlab,
    header_len: u8,
    transport_cc_offset: Option<u8>,
    enqueue_ms: u64,
}

impl PacketSink for SlabWriter<'_> {
    fn write_packet(&mut self, len: usize, fill: impl FnOnce(&mut [u8])) -> bool {
        let slab = &mut *self.slab;
        if slab.used() >= SLAB_SLOTS {
            slab.drops += 1;
            return false;
        }
        if len == 0 || len > SLAB_MAX_PACKET {
            return false;
        }
        let slot = &mut slab.slots[slab.head as usize % SLAB_SLOTS];
        fill(&mut slot.data[..len]);
        slot.len = len as u16;
        slot.header_len = self.header_len;
        slot.transport_cc_offset = self.transport_cc_offset;
        slot.enqueue_ms = self.enqueue_ms;
        slab.head = slab.head.wrapping_add(1);
        true
    }
}
