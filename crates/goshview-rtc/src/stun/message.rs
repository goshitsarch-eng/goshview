use std::error::Error;
use std::fmt;
use std::net::{IpAddr, SocketAddr};

use super::same_endpoint;
use crate::crypto::{ct_eq, hmac_sha1_parts, hmac_sha256_parts, random_fill};
use crate::wire::{crc32, rd_be16, rd_be32};

const HEADER_LEN: usize = 20;
const MAGIC_COOKIE: u32 = 0x2112_A442;
const FINGERPRINT_XOR: u32 = 0x5354_554E;

const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const BINDING_ERROR: u16 = 0x0111;

const ATTR_USERNAME: u16 = 0x0006;
const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_MESSAGE_INTEGRITY_SHA256: u16 = 0x001C;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_PRIORITY: u16 = 0x0024;
const ATTR_USE_CANDIDATE: u16 = 0x0025;
const ATTR_FINGERPRINT: u16 = 0x8028;
const ATTR_ICE_CONTROLLED: u16 = 0x8029;
const ATTR_ICE_CONTROLLING: u16 = 0x802A;

/// PRIORITY sent with every check: peer-reflexive type preference, component 1.
const CHECK_PRIORITY: u32 = 0x6E00_01FF;
/// A USERNAME of this length or more is refused, in both directions.
const USERNAME_LIMIT: usize = 520;
/// An integrity attribute starting beyond this offset is refused.
const MAX_INTEGRITY_OFFSET: usize = 1500;

/// The 96-bit identifier that pairs a response with its request.
pub type TransactionId = [u8; 12];

/// A check that was sent and may still be answered.
///
/// A response is only accepted from `dest`. An all-zero `id` never matches, so
/// it can mark a spent slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transaction {
    pub id: TransactionId,
    pub dest: SocketAddr,
}

/// The short-term credentials of both ICE agents, as exchanged in SDP.
#[derive(Clone, Copy)]
pub struct Credentials<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub remote_ufrag: &'a str,
    pub remote_pwd: &'a str,
}

/// The ICE role declared in an outgoing check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IceRole {
    /// The answering side (the host).
    Controlled,
    /// The offering side (the viewer). `use_candidate` nominates the pair.
    Controlling { use_candidate: bool },
}

/// Which MESSAGE-INTEGRITY attribute to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    Sha1,
    Sha256,
}

/// The outcome of an accepted STUN message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StunEvent {
    /// The peer's check passed authentication. Send `response` back to it.
    BindingRequest {
        use_candidate: bool,
        response: Vec<u8>,
    },
    /// Our check succeeded. `transaction` is its position in `pending`.
    BindingSuccess { transaction: usize },
    /// Our check was refused with a STUN error code; 403 revokes consent.
    BindingError { transaction: usize, code: u16 },
    /// A well-formed message of a type that ICE checks do not use.
    Ignored,
}

/// Why a STUN message was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StunError {
    /// Bad header, lengths or ERROR-CODE.
    Malformed,
    /// A credential needed here is empty, or the USERNAME would be too long.
    BadCredentials,
    /// The request's USERNAME is not `local_ufrag:remote_ufrag`.
    WrongUsername,
    /// Integrity is missing, wrong or repeated, or a request has no USERNAME.
    Unauthenticated,
    /// FINGERPRINT is wrong, precedes integrity or is not the last attribute.
    BadFingerprint,
    /// The response matches no pending transaction from that address.
    UnknownTransaction,
}

impl fmt::Display for StunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed STUN message",
            Self::BadCredentials => "unusable ICE credentials",
            Self::WrongUsername => "STUN USERNAME does not match",
            Self::Unauthenticated => "STUN message is not authenticated",
            Self::BadFingerprint => "bad STUN FINGERPRINT",
            Self::UnknownTransaction => "unexpected STUN response",
        })
    }
}

impl Error for StunError {}

/// A random transaction ID, never all zero.
pub fn new_transaction_id() -> TransactionId {
    let mut id = TransactionId::default();
    random_fill(&mut id);
    if id == TransactionId::default() {
        id[0] = 1;
    }
    id
}

/// Authenticates and interprets a datagram that [`demux`](super::demux)
/// classified as STUN.
///
/// `pending` lists the checks sent so far; it is only read for responses, and
/// the `transaction` index in the event counts in its iteration order. Remove
/// that entry once handled, so a replayed response is refused.
pub fn handle_packet<'a>(
    packet: &[u8],
    from: SocketAddr,
    credentials: &Credentials<'_>,
    pending: impl IntoIterator<Item = &'a Transaction>,
) -> Result<StunEvent, StunError> {
    if packet.len() < HEADER_LEN || rd_be32(&packet[4..]) != MAGIC_COOKIE {
        return Err(StunError::Malformed);
    }
    let body_len = usize::from(rd_be16(&packet[2..]));
    if body_len % 4 != 0 {
        return Err(StunError::Malformed);
    }
    // Bytes past the declared length are ignored.
    let Some(message) = packet.get(..HEADER_LEN + body_len) else {
        return Err(StunError::Malformed);
    };
    match rd_be16(message) {
        BINDING_REQUEST => handle_request(message, from, credentials),
        BINDING_SUCCESS | BINDING_ERROR => {
            handle_response(message, from, credentials.remote_pwd, pending)
        }
        _ => Ok(StunEvent::Ignored),
    }
}

fn handle_request(
    message: &[u8],
    from: SocketAddr,
    credentials: &Credentials<'_>,
) -> Result<StunEvent, StunError> {
    let Credentials {
        local_ufrag,
        local_pwd,
        remote_ufrag,
        ..
    } = *credentials;
    if local_ufrag.is_empty() || local_pwd.is_empty() || remote_ufrag.is_empty() {
        return Err(StunError::BadCredentials);
    }
    let expected_username = username(local_ufrag, remote_ufrag)?;

    let mut auth = Auth::default();
    let mut saw_username = false;
    let mut use_candidate = false;
    for attribute in attributes(message) {
        let attribute = attribute?;
        // RFC 8489 §14.5: what follows MESSAGE-INTEGRITY is not covered by it.
        if auth.check(message, &attribute, local_pwd)? || auth.has_integrity() {
            continue;
        }
        match attribute.kind {
            ATTR_USE_CANDIDATE => use_candidate = true,
            ATTR_USERNAME => {
                if !ct_eq(attribute.value, expected_username.as_bytes()) {
                    return Err(StunError::WrongUsername);
                }
                saw_username = true;
            }
            _ => {}
        }
    }
    if !saw_username || !auth.has_integrity() {
        return Err(StunError::Unauthenticated);
    }

    // Answer with the strongest algorithm the peer proved it supports.
    let integrity = if auth.sha256 {
        Integrity::Sha256
    } else {
        Integrity::Sha1
    };
    let mut transaction_id = TransactionId::default();
    transaction_id.copy_from_slice(&message[8..HEADER_LEN]);
    Ok(StunEvent::BindingRequest {
        use_candidate,
        response: build_binding_response(&transaction_id, from, local_pwd, integrity)?,
    })
}

fn handle_response<'a>(
    message: &[u8],
    from: SocketAddr,
    remote_pwd: &str,
    pending: impl IntoIterator<Item = &'a Transaction>,
) -> Result<StunEvent, StunError> {
    if remote_pwd.is_empty() {
        return Err(StunError::UnknownTransaction);
    }
    let id = &message[8..HEADER_LEN];
    let transaction = pending
        .into_iter()
        .position(|tx| {
            tx.id != TransactionId::default() && ct_eq(id, &tx.id) && same_endpoint(from, tx.dest)
        })
        .ok_or(StunError::UnknownTransaction)?;

    let is_error = rd_be16(message) == BINDING_ERROR;
    let mut auth = Auth::default();
    let mut error_code = None;
    for attribute in attributes(message) {
        let attribute = attribute?;
        if auth.check(message, &attribute, remote_pwd)? || auth.has_integrity() {
            continue;
        }
        if is_error && attribute.kind == ATTR_ERROR_CODE {
            error_code = Some(parse_error_code(attribute.value)?);
        }
    }
    if !auth.has_integrity() {
        return Err(StunError::Unauthenticated);
    }
    if is_error {
        let code = error_code.ok_or(StunError::Malformed)?;
        Ok(StunEvent::BindingError { transaction, code })
    } else {
        Ok(StunEvent::BindingSuccess { transaction })
    }
}

/// Builds a connectivity check to send to a remote candidate.
///
/// Record the transaction ID and destination so the response can be matched.
pub fn build_binding_request(
    credentials: &Credentials<'_>,
    role: IceRole,
    tie_breaker: u64,
    transaction_id: &TransactionId,
) -> Result<Vec<u8>, StunError> {
    let username = username(credentials.remote_ufrag, credentials.local_ufrag)?;
    let mut message = Writer::new(BINDING_REQUEST, transaction_id);
    message.attribute(ATTR_USERNAME, username.as_bytes());
    message.attribute(ATTR_PRIORITY, &CHECK_PRIORITY.to_be_bytes());
    match role {
        IceRole::Controlled => {
            message.attribute(ATTR_ICE_CONTROLLED, &tie_breaker.to_be_bytes());
        }
        IceRole::Controlling { use_candidate } => {
            message.attribute(ATTR_ICE_CONTROLLING, &tie_breaker.to_be_bytes());
            if use_candidate {
                message.attribute(ATTR_USE_CANDIDATE, &[]);
            }
        }
    }
    message.integrity(credentials.remote_pwd, Integrity::Sha1);
    Ok(message.finish())
}

/// Builds a success response reporting `mapped`, the source of the request.
///
/// An IPv4-mapped IPv6 address is reported as IPv4.
pub fn build_binding_response(
    transaction_id: &TransactionId,
    mapped: SocketAddr,
    local_pwd: &str,
    integrity: Integrity,
) -> Result<Vec<u8>, StunError> {
    if local_pwd.is_empty() {
        return Err(StunError::BadCredentials);
    }

    // XOR-MAPPED-ADDRESS: reserved, family, then port and address each XORed
    // with the leading bytes of magic cookie || transaction ID.
    let mut mask = [0u8; 16];
    mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    mask[4..].copy_from_slice(transaction_id);
    let mut value = vec![0, 0];
    value.extend_from_slice(&mapped.port().to_be_bytes());
    match mapped.ip().to_canonical() {
        IpAddr::V4(ip) => {
            value[1] = 0x01;
            value.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            value[1] = 0x02;
            value.extend_from_slice(&ip.octets());
        }
    }
    for (byte, mask) in value[2..4].iter_mut().zip(mask) {
        *byte ^= mask;
    }
    for (byte, mask) in value[4..].iter_mut().zip(mask) {
        *byte ^= mask;
    }

    let mut message = Writer::new(BINDING_SUCCESS, transaction_id);
    message.attribute(ATTR_XOR_MAPPED_ADDRESS, &value);
    message.integrity(local_pwd, integrity);
    Ok(message.finish())
}

fn username(first: &str, second: &str) -> Result<String, StunError> {
    let username = format!("{first}:{second}");
    if username.len() >= USERNAME_LIMIT {
        return Err(StunError::BadCredentials);
    }
    Ok(username)
}

fn parse_error_code(value: &[u8]) -> Result<u16, StunError> {
    let &[_, _, class, number, ..] = value else {
        return Err(StunError::Malformed);
    };
    let class = class & 0x07;
    if !(3..=6).contains(&class) || number > 99 {
        return Err(StunError::Malformed);
    }
    Ok(u16::from(class) * 100 + u16::from(number))
}

struct Attribute<'a> {
    /// Offset of the attribute header within the message.
    offset: usize,
    kind: u16,
    value: &'a [u8],
}

/// Walks the attributes of a message cut to its declared length.
fn attributes(message: &[u8]) -> impl Iterator<Item = Result<Attribute<'_>, StunError>> {
    let mut offset = HEADER_LEN;
    std::iter::from_fn(move || {
        if offset + 4 > message.len() {
            return None;
        }
        let kind = rd_be16(&message[offset..]);
        let len = usize::from(rd_be16(&message[offset + 2..]));
        let Some(value) = message.get(offset + 4..offset + 4 + len) else {
            offset = message.len();
            return Some(Err(StunError::Malformed));
        };
        let attribute = Attribute {
            offset,
            kind,
            value,
        };
        // The message length and every offset are multiples of four, so the
        // padding of a value that fits also fits.
        offset += 4 + len.next_multiple_of(4);
        Some(Ok(attribute))
    })
}

/// The integrity and fingerprint attributes verified so far.
#[derive(Default)]
struct Auth {
    sha1: bool,
    sha256: bool,
    fingerprint: bool,
}

impl Auth {
    /// Verifies `attribute` if it is one that authenticates the message.
    /// `Ok(false)` means it is some other attribute.
    fn check(
        &mut self,
        message: &[u8],
        attribute: &Attribute<'_>,
        password: &str,
    ) -> Result<bool, StunError> {
        if self.fingerprint {
            return Err(StunError::BadFingerprint);
        }
        let preceding = &message[..attribute.offset];
        let verify = |integrity: Integrity| {
            !password.is_empty()
                && preceding.len() <= MAX_INTEGRITY_OFFSET
                && ct_eq(&integrity.mac(password, preceding), attribute.value)
        };
        match attribute.kind {
            ATTR_MESSAGE_INTEGRITY => {
                if self.has_integrity() || !verify(Integrity::Sha1) {
                    return Err(StunError::Unauthenticated);
                }
                self.sha1 = true;
            }
            ATTR_MESSAGE_INTEGRITY_SHA256 => {
                if self.sha256 || !verify(Integrity::Sha256) {
                    return Err(StunError::Unauthenticated);
                }
                self.sha256 = true;
            }
            ATTR_FINGERPRINT => {
                if !self.has_integrity() || attribute.value != fingerprint(preceding) {
                    return Err(StunError::BadFingerprint);
                }
                self.fingerprint = true;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn has_integrity(&self) -> bool {
        self.sha1 || self.sha256
    }
}

impl Integrity {
    fn attribute_type(self) -> u16 {
        match self {
            Self::Sha1 => ATTR_MESSAGE_INTEGRITY,
            Self::Sha256 => ATTR_MESSAGE_INTEGRITY_SHA256,
        }
    }

    fn mac_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    /// The MAC for an integrity attribute that follows `preceding`. The header
    /// length is hashed as if the message ended with that attribute.
    fn mac(self, password: &str, preceding: &[u8]) -> Vec<u8> {
        let length = (preceding.len() - HEADER_LEN + 4 + self.mac_len()) as u16;
        let length = length.to_be_bytes();
        let parts = [&preceding[..2], &length, &preceding[4..]];
        match self {
            Self::Sha1 => hmac_sha1_parts(password.as_bytes(), &parts).to_vec(),
            Self::Sha256 => hmac_sha256_parts(password.as_bytes(), &parts).to_vec(),
        }
    }
}

fn fingerprint(preceding: &[u8]) -> [u8; 4] {
    (crc32(preceding) ^ FINGERPRINT_XOR).to_be_bytes()
}

/// Serializes a message, ending with MESSAGE-INTEGRITY and FINGERPRINT.
struct Writer(Vec<u8>);

impl Writer {
    fn new(message_type: u16, transaction_id: &TransactionId) -> Self {
        let mut bytes = Vec::with_capacity(128);
        bytes.extend_from_slice(&message_type.to_be_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        bytes.extend_from_slice(transaction_id);
        Self(bytes)
    }

    fn attribute(&mut self, kind: u16, value: &[u8]) {
        self.0.extend_from_slice(&kind.to_be_bytes());
        self.0
            .extend_from_slice(&(value.len() as u16).to_be_bytes());
        self.0.extend_from_slice(value);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }

    fn integrity(&mut self, password: &str, integrity: Integrity) {
        let mac = integrity.mac(password, &self.0);
        self.attribute(integrity.attribute_type(), &mac);
    }

    fn finish(mut self) -> Vec<u8> {
        // The header length must already count FINGERPRINT when the CRC is taken.
        let length = (self.0.len() - HEADER_LEN + 8) as u16;
        self.0[2..4].copy_from_slice(&length.to_be_bytes());
        let crc = fingerprint(&self.0);
        self.attribute(ATTR_FINGERPRINT, &crc);
        self.0
    }
}
