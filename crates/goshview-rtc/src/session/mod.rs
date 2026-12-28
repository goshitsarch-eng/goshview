//! The two ends of a connection.
//!
//! [`HostSession`] sends media and is a port of TailRTC's session layer.
//! [`ViewerSession`] receives it and replaces the browser. Both are sans-IO:
//! the caller passes in datagrams and the time and gives them a [`Wire`] to
//! send on. [`driver`] runs either one over a UDP socket.

mod clock;
mod data;
pub mod driver;
mod history;
mod host;
mod link;
mod pacer;
#[cfg(test)]
mod tests;
mod viewer;

use std::fmt;
use std::net::SocketAddr;

pub use clock::media_time_ns;
pub use host::{HostConfig, HostEvent, HostSession, HostStats};
pub use viewer::{
    INPUT_CHANNEL, MOUSE_CHANNEL, ViewerConfig, ViewerEvent, ViewerSession, ViewerStats,
};

use crate::dtls::DtlsError;
use crate::rtp::PacketizeError;
use crate::sdp::SdpError;

/// Why a datagram was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// The socket buffer is full; try again shortly.
    WouldBlock,
    /// The system is out of network buffers; try again shortly.
    NoBuffers,
    /// This datagram cannot be sent.
    Failed,
}

/// Where a session sends its datagrams.
pub trait Wire {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]) -> Result<(), WireError>;
}

#[derive(Debug)]
pub enum SessionError {
    Sdp(SdpError),
    Dtls(DtlsError),
    /// A renegotiation tried to change the live video stream.
    VideoChanged,
    AlreadyNegotiated,
    NotConnected,
    NoDataChannel,
    MessageTooLarge,
    /// A text message was not UTF-8.
    NotText,
    EmptyFrame,
    Packetize(PacketizeError),
    /// The send queue is full. For video a keyframe will be requested.
    Backlogged,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sdp(e) => write!(f, "session description: {e}"),
            Self::Dtls(e) => write!(f, "{e}"),
            Self::VideoChanged => f.write_str("renegotiation cannot change the video stream"),
            Self::AlreadyNegotiated => f.write_str("the session is already negotiated"),
            Self::NotConnected => f.write_str("not connected"),
            Self::NoDataChannel => f.write_str("no data channel was negotiated"),
            Self::MessageTooLarge => f.write_str("message exceeds what the peer accepts"),
            Self::NotText => f.write_str("a text message must be UTF-8"),
            Self::EmptyFrame => f.write_str("empty or oversized media payload"),
            Self::Packetize(e) => write!(f, "packetizing: {e}"),
            Self::Backlogged => f.write_str("the send queue is full"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<SdpError> for SessionError {
    fn from(e: SdpError) -> Self {
        Self::Sdp(e)
    }
}

impl From<DtlsError> for SessionError {
    fn from(e: DtlsError) -> Self {
        Self::Dtls(e)
    }
}

impl From<PacketizeError> for SessionError {
    fn from(e: PacketizeError) -> Self {
        Self::Packetize(e)
    }
}
