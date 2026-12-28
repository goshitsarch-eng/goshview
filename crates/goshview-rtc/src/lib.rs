//! Rust port of TailRTC, the WebRTC engine of TailRemote.
//!
//! Unlike the C original, which only implements the sending host, this crate
//! also covers the receiving side, because goshview ships a native viewer
//! instead of relying on a browser.
#![forbid(unsafe_code)]

pub mod bwe;
pub mod crypto;
pub mod dtls;
pub mod rtp;
pub mod sctp;
pub mod sdp;
pub mod session;
pub mod srtp;
pub mod stun;
pub mod wire;

/// Negotiated video codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}
