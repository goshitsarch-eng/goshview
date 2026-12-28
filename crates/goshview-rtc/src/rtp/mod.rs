//! RTP and RTCP.
//!
//! The sending side is a port of TailRTC's `rtp_rtcp.c`, `slab.c` and
//! `shared/media_clock.h`, byte-exact on the wire. The receiving side
//! (parsing, RTX, depacketizing, reordering, feedback) is new: the C engine
//! relied on a browser for it.
//!
//! Nothing here does I/O or reads a clock; times are passed in.

pub mod depacketizer;
pub mod header;
pub mod jitter;
pub mod media_clock;
pub mod packetizer;
pub mod playout;
pub mod receiver;
pub mod rtcp;
pub mod slab;
pub mod stats;

pub use depacketizer::{AccessUnit, Depacketizer};
pub use header::{PlayoutDelay, RTP_HEADER_LEN, RtpPacket};
pub use jitter::{BufferedPacket, Insert, JitterBuffer, JitterConfig, JitterPoll};
pub use packetizer::{
    DEFAULT_MAX_PAYLOAD, MAX_AUDIO_PAYLOAD, NalFormat, NalUnits, PacketSink, PacketizeError,
    RtpSender, VideoFrame, build_rtx_packet, nal_units,
};
pub use playout::{PathState, PlayoutDelayPolicy};
pub use receiver::{Feedback, VideoReceiver, VideoReceiverConfig, VideoReceiverStats};
pub use rtcp::{FirState, ReportBlock, RtcpEvents, SenderReport};
pub use slab::{PacketSlab, SLAB_MAX_PACKET, SLAB_SLOT_SIZE, SLAB_SLOTS, SlabSlot, SlabWriter};
pub use stats::ReceptionStats;

#[cfg(test)]
mod tests;
