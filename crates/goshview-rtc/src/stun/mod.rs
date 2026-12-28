//! STUN for ICE connectivity checks (RFC 8489, RFC 8445), with the packet
//! classification and address rules that go with it.
//!
//! Port of TailRTC's `ice_stun.c`, extended with the controlling-role check
//! that a native viewer sends.

mod addr;
mod message;
mod packet;

pub use addr::{is_tailscale, same_endpoint};
pub use message::{
    Credentials, IceRole, Integrity, StunError, StunEvent, Transaction, TransactionId,
    build_binding_request, build_binding_response, handle_packet, new_transaction_id,
};
pub use packet::{PacketKind, demux};

#[cfg(test)]
mod golden;
#[cfg(test)]
mod tests;
