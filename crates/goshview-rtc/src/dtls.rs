//! DTLS 1.2 with the `use_srtp` extension (RFC 5764), for either role.
//!
//! This replaces TailRTC's Mbed TLS and OpenSSL wrappers (`dtls.c`,
//! `dtls_openssl.c`). The protocol itself comes from the `dimpl` crate; this
//! module pins the parameters TailRTC used and checks the peer certificate
//! against the fingerprint from the SDP. No keys or application data reach the
//! caller unless that check has passed.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dimpl::certificate::{calculate_fingerprint, generate_self_signed_certificate};
use dimpl::crypto::{Dtls12CipherSuite, KeyingMaterial, SrtpProfile};
use dimpl::{Config, Dtls, DtlsCertificate, Output};

use crate::crypto::ct_eq;

/// SRTP master key length for AES128_CM_HMAC_SHA1_80.
pub const SRTP_KEY_LEN: usize = 16;
/// SRTP master salt length for AES128_CM_HMAC_SHA1_80.
pub const SRTP_SALT_LEN: usize = 14;

/// Largest datagram this endpoint produces, as in TailRTC.
const DTLS_MTU: usize = 1200;
/// First retransmission delay, as in TailRTC. It doubles on each retry.
const FIRST_RETRANSMIT: Duration = Duration::from_millis(250);
const RETRANSMITS: usize = 7;

/// Master key followed by master salt, for one direction.
pub type SrtpMaster = [u8; SRTP_KEY_LEN + SRTP_SALT_LEN];

/// The two SRTP master keys exported from the handshake, already assigned to
/// this endpoint's send and receive directions.
#[derive(Clone, PartialEq, Eq)]
pub struct SrtpKeys {
    pub local: SrtpMaster,
    pub remote: SrtpMaster,
}

impl fmt::Debug for SrtpKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SrtpKeys(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

/// A self-signed ECDSA P-256 certificate, fresh for each session.
pub struct Identity {
    certificate: DtlsCertificate,
    fingerprint: String,
}

impl Identity {
    pub fn generate() -> Result<Self, DtlsError> {
        let certificate = generate_self_signed_certificate().map_err(|_| DtlsError::Certificate)?;
        let fingerprint = format_fingerprint(&calculate_fingerprint(&certificate.certificate));
        Ok(Self {
            certificate,
            fingerprint,
        })
    }

    /// SHA-256 fingerprint as `AB:CD:...`, the form used in `a=fingerprint`.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

fn format_fingerprint(digest: &[u8]) -> String {
    dimpl::certificate::format_fingerprint(digest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DtlsEvent {
    /// The handshake finished and the peer certificate matched.
    Connected(SrtpKeys),
    /// Decrypted application data (an SCTP packet).
    Data(Vec<u8>),
    /// The peer sent `close_notify`.
    Closed,
}

/// Every variant is fatal: drop the endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DtlsError {
    Certificate,
    /// The expected fingerprint is not 32 hex bytes separated by colons.
    BadFingerprint,
    /// The peer certificate does not match the fingerprint from the SDP.
    FingerprintMismatch,
    /// The handshake finished without a certificate check or SRTP keys.
    Incomplete,
    Protocol(String),
}

impl fmt::Display for DtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Certificate => f.write_str("could not create a DTLS certificate"),
            Self::BadFingerprint => f.write_str("malformed certificate fingerprint"),
            Self::FingerprintMismatch => {
                f.write_str("peer certificate does not match the signalled fingerprint")
            }
            Self::Incomplete => f.write_str("DTLS handshake finished without verified keys"),
            Self::Protocol(e) => write!(f, "DTLS: {e}"),
        }
    }
}

impl std::error::Error for DtlsError {}

/// Sans-IO DTLS endpoint. Feed it datagrams and time, then drain
/// [`poll_transmit`](Self::poll_transmit) and [`poll_event`](Self::poll_event).
pub struct DtlsEndpoint {
    dtls: Dtls,
    expected: String,
    peer_verified: bool,
    handshake_done: bool,
    keys: Option<SrtpKeys>,
    connected: bool,
    role: Role,
    buf: Vec<u8>,
    next_timeout: Instant,
    transmits: VecDeque<Vec<u8>>,
    events: VecDeque<DtlsEvent>,
    failed: Option<DtlsError>,
}

impl DtlsEndpoint {
    pub fn new(
        identity: &Identity,
        role: Role,
        expected_remote_fingerprint: &str,
        now: Instant,
    ) -> Result<Self, DtlsError> {
        let expected = normalize_fingerprint(expected_remote_fingerprint)?;
        let config = Config::builder()
            .mtu(DTLS_MTU)
            .dtls12_cipher_suites(&[Dtls12CipherSuite::ECDHE_ECDSA_AES128_GCM_SHA256])
            .srtp_profiles(&[SrtpProfile::AES128_CM_SHA1_80])
            .flight_start_rto(FIRST_RETRANSMIT)
            .flight_retries(RETRANSMITS)
            .build()
            .map_err(protocol)?;
        let mut dtls = Dtls::new_12(Arc::new(config), identity.certificate.clone(), now);
        dtls.set_active(role == Role::Client);

        let mut endpoint = Self {
            dtls,
            expected,
            peer_verified: false,
            handshake_done: false,
            keys: None,
            connected: false,
            role,
            buf: vec![0; 2048],
            next_timeout: now,
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            failed: None,
        };
        // For a client this queues the ClientHello.
        endpoint.handle_timeout(now)?;
        Ok(endpoint)
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// When [`handle_timeout`](Self::handle_timeout) is next due.
    pub fn timeout(&self) -> Instant {
        self.next_timeout
    }

    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), DtlsError> {
        self.check_failed()?;
        let result = self.dtls.handle_timeout(now);
        self.finish(result)
    }

    pub fn handle_packet(&mut self, now: Instant, packet: &[u8]) -> Result<(), DtlsError> {
        // dimpl takes its clock only from handle_timeout.
        self.handle_timeout(now)?;
        let result = self.dtls.handle_packet(packet);
        self.finish(result)
    }

    /// Encrypts application data. Only valid once connected.
    pub fn send(&mut self, data: &[u8]) -> Result<(), DtlsError> {
        self.check_failed()?;
        if !self.connected {
            return Err(DtlsError::Incomplete);
        }
        let result = self.dtls.send_application_data(data).map(|_| ());
        self.finish(result)
    }

    /// Queues a `close_notify` alert.
    pub fn close(&mut self) -> Result<(), DtlsError> {
        self.check_failed()?;
        let result = self.dtls.close();
        self.finish(result)
    }

    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.transmits.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<DtlsEvent> {
        self.events.pop_front()
    }

    fn check_failed(&self) -> Result<(), DtlsError> {
        match &self.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn finish(&mut self, result: Result<(), dimpl::Error>) -> Result<(), DtlsError> {
        let outcome = result.map_err(protocol).and_then(|()| self.drain());
        if let Err(e) = &outcome {
            self.failed = Some(e.clone());
            // Nothing decrypted by a failed endpoint may be delivered.
            self.events.clear();
            self.connected = false;
        }
        outcome
    }

    /// Polls dimpl until it has nothing left, which it signals with `Timeout`.
    fn drain(&mut self) -> Result<(), DtlsError> {
        loop {
            match self.dtls.poll_output(&mut self.buf) {
                Output::Packet(p) => self.transmits.push_back(p.to_vec()),
                Output::BufferTooSmall { needed } => self.buf.resize(needed, 0),
                Output::Timeout(at) => {
                    self.next_timeout = at;
                    return Ok(());
                }
                Output::PeerCert(der) => {
                    let actual = format_fingerprint(&calculate_fingerprint(der));
                    if !ct_eq(actual.as_bytes(), self.expected.as_bytes()) {
                        return Err(DtlsError::FingerprintMismatch);
                    }
                    self.peer_verified = true;
                }
                Output::Connected => {
                    if !self.peer_verified {
                        return Err(DtlsError::Incomplete);
                    }
                    self.handshake_done = true;
                }
                Output::KeyingMaterial(material, profile) => {
                    self.keys = Some(split_keys(&material, profile, self.role)?);
                }
                Output::ApplicationData(data) => {
                    if !self.connected {
                        return Err(DtlsError::Incomplete);
                    }
                    self.events.push_back(DtlsEvent::Data(data.to_vec()));
                }
                Output::CloseNotify => self.events.push_back(DtlsEvent::Closed),
                // Output is non-exhaustive; nothing else concerns SRTP or SCTP.
                _ => {}
            }
            if !self.connected
                && self.handshake_done
                && let Some(keys) = self.keys.take()
            {
                self.connected = true;
                self.events.push_back(DtlsEvent::Connected(keys));
            }
        }
    }
}

fn protocol(e: dimpl::Error) -> DtlsError {
    DtlsError::Protocol(e.to_string())
}

/// RFC 5764 section 4.2 lays the exported block out as client key, server key,
/// client salt, server salt.
fn split_keys(
    material: &KeyingMaterial,
    profile: SrtpProfile,
    role: Role,
) -> Result<SrtpKeys, DtlsError> {
    const TOTAL: usize = 2 * (SRTP_KEY_LEN + SRTP_SALT_LEN);
    if profile != SrtpProfile::AES128_CM_SHA1_80 || material.len() != TOTAL {
        return Err(DtlsError::Incomplete);
    }
    let (keys, salts) = material.split_at(2 * SRTP_KEY_LEN);
    let master = |i: usize| {
        let mut out: SrtpMaster = [0; SRTP_KEY_LEN + SRTP_SALT_LEN];
        out[..SRTP_KEY_LEN].copy_from_slice(&keys[i * SRTP_KEY_LEN..][..SRTP_KEY_LEN]);
        out[SRTP_KEY_LEN..].copy_from_slice(&salts[i * SRTP_SALT_LEN..][..SRTP_SALT_LEN]);
        out
    };
    let (client, server) = (master(0), master(1));
    Ok(match role {
        Role::Client => SrtpKeys {
            local: client,
            remote: server,
        },
        Role::Server => SrtpKeys {
            local: server,
            remote: client,
        },
    })
}

fn normalize_fingerprint(text: &str) -> Result<String, DtlsError> {
    let upper = text.trim().to_ascii_uppercase();
    let well_formed = upper.split(':').count() == 32
        && upper
            .split(':')
            .all(|byte| byte.len() == 2 && byte.bytes().all(|c| c.is_ascii_hexdigit()));
    if well_formed {
        Ok(upper)
    } else {
        Err(DtlsError::BadFingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pair {
        client: DtlsEndpoint,
        server: DtlsEndpoint,
        now: Instant,
    }

    impl Pair {
        fn new(client_expects: Option<&str>, server_expects: Option<&str>) -> Self {
            let client_id = Identity::generate().unwrap();
            let server_id = Identity::generate().unwrap();
            let now = Instant::now();
            let client = DtlsEndpoint::new(
                &client_id,
                Role::Client,
                client_expects.unwrap_or(server_id.fingerprint()),
                now,
            )
            .unwrap();
            let server = DtlsEndpoint::new(
                &server_id,
                Role::Server,
                server_expects.unwrap_or(client_id.fingerprint()),
                now,
            )
            .unwrap();
            Self {
                client,
                server,
                now,
            }
        }

        /// Exchanges datagrams, dropping those for which `drop` returns true,
        /// and advances time whenever both sides fall silent.
        fn run(
            &mut self,
            mut drop: impl FnMut(usize) -> bool,
        ) -> Result<(Vec<DtlsEvent>, Vec<DtlsEvent>), DtlsError> {
            let (mut client_events, mut server_events) = (Vec::new(), Vec::new());
            let mut sent = 0;
            for _ in 0..200 {
                let mut moved = false;
                while let Some(p) = self.client.poll_transmit() {
                    moved = true;
                    sent += 1;
                    if !drop(sent) {
                        self.server.handle_packet(self.now, &p)?;
                    }
                }
                while let Some(p) = self.server.poll_transmit() {
                    moved = true;
                    sent += 1;
                    if !drop(sent) {
                        self.client.handle_packet(self.now, &p)?;
                    }
                }
                while let Some(e) = self.client.poll_event() {
                    client_events.push(e);
                }
                while let Some(e) = self.server.poll_event() {
                    server_events.push(e);
                }
                if !moved {
                    if self.client.is_connected() && self.server.is_connected() {
                        break;
                    }
                    self.now += Duration::from_millis(100);
                    self.client.handle_timeout(self.now)?;
                    self.server.handle_timeout(self.now)?;
                }
            }
            Ok((client_events, server_events))
        }
    }

    fn keys(events: &[DtlsEvent]) -> &SrtpKeys {
        events
            .iter()
            .find_map(|e| match e {
                DtlsEvent::Connected(k) => Some(k),
                _ => None,
            })
            .expect("no Connected event")
    }

    #[test]
    fn handshake_gives_mirrored_keys() {
        let mut pair = Pair::new(None, None);
        let (client, server) = pair.run(|_| false).unwrap();
        assert_eq!(keys(&client).local, keys(&server).remote);
        assert_eq!(keys(&client).remote, keys(&server).local);
        assert_ne!(keys(&client).local, keys(&client).remote);
    }

    #[test]
    fn application_data_round_trips_both_ways() {
        let mut pair = Pair::new(None, None);
        pair.run(|_| false).unwrap();
        pair.client.send(b"from client").unwrap();
        pair.server.send(b"from server").unwrap();
        let (client, server) = pair.run(|_| false).unwrap();
        assert!(client.contains(&DtlsEvent::Data(b"from server".to_vec())));
        assert!(server.contains(&DtlsEvent::Data(b"from client".to_vec())));
    }

    #[test]
    fn handshake_survives_loss() {
        for lost in 1..=6 {
            let mut pair = Pair::new(None, None);
            let (client, server) = pair.run(|n| n == lost).unwrap();
            assert_eq!(keys(&client).local, keys(&server).remote, "lost #{lost}");
        }
    }

    #[test]
    fn wrong_fingerprint_is_rejected_by_either_side() {
        let wrong = vec!["00"; 32].join(":");
        for (client_expects, server_expects) in
            [(Some(wrong.as_str()), None), (None, Some(wrong.as_str()))]
        {
            let mut pair = Pair::new(client_expects, server_expects);
            assert_eq!(
                pair.run(|_| false).unwrap_err(),
                DtlsError::FingerprintMismatch
            );
        }
    }

    #[test]
    fn fingerprints_are_case_insensitive_and_validated() {
        let lower = vec!["ab"; 32].join(":");
        assert_eq!(
            normalize_fingerprint(&lower).unwrap(),
            vec!["AB"; 32].join(":")
        );
        for bad in ["", "AB:CD", &vec!["G0"; 32].join(":")] {
            assert_eq!(normalize_fingerprint(bad), Err(DtlsError::BadFingerprint));
        }
    }

    #[test]
    fn sending_before_the_handshake_fails() {
        let mut pair = Pair::new(None, None);
        assert_eq!(pair.client.send(b"early"), Err(DtlsError::Incomplete));
    }
}
