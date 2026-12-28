//! SDP offer/answer.
//!
//! The host side ([`Offer::parse`], [`generate_answer`]) is a port of TailRTC's
//! `sdp.c` and `sdp_answer.c`, and accepts, rejects and answers as the C does.
//! The viewer side ([`create_offer`], [`Answer::parse`]) is new, because
//! TailRTC left that half to the browser.

mod answer;
mod answer_parse;
mod offer;
mod offer_gen;
mod scan;
#[cfg(test)]
mod tests;

use std::fmt;

pub use answer::{AnswerParams, generate_answer};
pub use answer_parse::{Answer, AnswerAudio, AnswerDataChannel, AnswerVideo};
pub use offer::{CodecPreference, MediaSection, Offer, OfferAudio, OfferDataChannel, OfferVideo};
pub use offer_gen::{OfferCodec, OfferParams, create_offer};

/// Remote candidates kept from one description; later ones are ignored.
pub const MAX_CANDIDATES: usize = 16;
/// `m=` sections kept from one description; later ones are ignored.
pub const MAX_MEDIA_SECTIONS: usize = 8;
/// Longest ICE ufrag or password accepted (RFC 8839 section 5.4).
pub const MAX_ICE_CREDENTIAL_LEN: usize = 256;
/// Largest data channel message either side advertises or accepts.
pub const MAX_MESSAGE_SIZE: u32 = 262_144;
/// Message size a peer that omits `a=max-message-size` accepts (RFC 8841).
pub const DEFAULT_MAX_MESSAGE_SIZE: u32 = 65_536;
/// SCTP port used when `a=sctp-port` is absent.
pub const DEFAULT_SCTP_PORT: u16 = 5000;

const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
const TWCC_URI: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

/// The `a=setup` DTLS role of the peer that wrote a description.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Setup {
    #[default]
    ActPass,
    /// The peer is the DTLS client.
    Active,
    /// The peer is the DTLS server.
    Passive,
}

/// Media direction, from the point of view of the peer that wrote it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    SendRecv,
    RecvOnly,
    SendOnly,
    Inactive,
}

impl Direction {
    /// Whether the peer is willing to send media.
    pub fn sends(self) -> bool {
        matches!(self, Self::SendRecv | Self::SendOnly)
    }

    /// Whether the peer is willing to receive media.
    pub fn receives(self) -> bool {
        matches!(self, Self::SendRecv | Self::RecvOnly)
    }

    fn from_line(line: &[u8]) -> Option<Self> {
        match line {
            b"a=sendrecv" => Some(Self::SendRecv),
            b"a=recvonly" => Some(Self::RecvOnly),
            b"a=sendonly" => Some(Self::SendOnly),
            b"a=inactive" => Some(Self::Inactive),
            _ => None,
        }
    }
}

/// The `a=rtcp-fb` mechanisms negotiated for a video payload type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Feedback {
    pub nack: bool,
    pub nack_pli: bool,
    pub ccm_fir: bool,
    pub transport_cc: bool,
}

impl Feedback {
    fn add(&mut self, value: &[u8]) {
        let value = scan::trim_start_blank(value);
        if value.eq_ignore_ascii_case(b"nack") {
            self.nack = true;
        } else if value.eq_ignore_ascii_case(b"nack pli") {
            self.nack_pli = true;
        } else if value.eq_ignore_ascii_case(b"ccm fir") {
            self.ccm_fir = true;
        } else if value.eq_ignore_ascii_case(b"transport-cc") {
            self.transport_cc = true;
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            nack: self.nack || other.nack,
            nack_pli: self.nack_pli || other.nack_pli,
            ccm_fir: self.ccm_fir || other.ccm_fir,
            transport_cc: self.transport_cc || other.transport_cc,
        }
    }
}

/// Why a description was rejected or could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdpError {
    /// A line holds a control character other than tab.
    ControlCharacter,
    /// An ICE ufrag or password is empty or longer than [`MAX_ICE_CREDENTIAL_LEN`].
    IceCredentialLength,
    /// There is no active video section.
    MissingVideo,
    MissingIceCredentials,
    MissingFingerprint,
    /// No H.264 (packetization mode 1) or H.265 payload type is on offer.
    NoSupportedCodec,
    /// An answer does not say whether its DTLS role is active or passive.
    MissingSetup,
    /// An answer was requested without any host address.
    NoHostAddress,
    /// A value passed to [`create_offer`] cannot be written into SDP.
    InvalidParameter(&'static str),
}

impl fmt::Display for SdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ControlCharacter => f.write_str("SDP holds a control character"),
            Self::IceCredentialLength => f.write_str("ICE credential is empty or too long"),
            Self::MissingVideo => f.write_str("SDP has no active video section"),
            Self::MissingIceCredentials => f.write_str("SDP has no ICE credentials"),
            Self::MissingFingerprint => f.write_str("SDP has no SHA-256 DTLS fingerprint"),
            Self::NoSupportedCodec => f.write_str("SDP offers no usable H.264 or H.265 codec"),
            Self::MissingSetup => f.write_str("SDP answer has no active or passive DTLS role"),
            Self::NoHostAddress => f.write_str("no host address to answer with"),
            Self::InvalidParameter(name) => write!(f, "invalid SDP offer parameter: {name}"),
        }
    }
}

impl std::error::Error for SdpError {}
