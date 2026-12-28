//! The part of a session both peers share: ICE connectivity checks, choosing
//! the remote address, consent freshness, DTLS and SRTP.
//!
//! The controlled (host) behaviour is a port of the receive paths in TailRTC's
//! `tailrtc_transport.c`. The controlling (viewer) behaviour replaces what the
//! browser did.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Instant;

use super::Wire;
use super::clock::now_us;
use crate::crypto::random_fill;
use crate::dtls::{DtlsEndpoint, DtlsEvent, Identity, Role};
use crate::srtp::{SrtpReceiver, SrtpSender};
use crate::stun::{
    self, Credentials, IceRole, PacketKind, StunEvent, Transaction, is_tailscale, same_endpoint,
};

const MAX_PENDING_PEERS: usize = 8;
const MAX_CANDIDATES: usize = 16;
const TRANSACTION_RING: usize = 128;
/// Check interval before connectivity, while verifying a second path, and once
/// settled.
const CHECK_CONNECTING_US: u64 = 50_000;
const CHECK_PENDING_US: u64 = 250_000;
const CHECK_KEEPALIVE_US: u64 = 5_000_000;
/// The viewer has no receiver reports to time, so its checks are also how it
/// measures the round trip.
const CHECK_VIEWER_US: u64 = 1_000_000;
/// RFC 7675 consent freshness.
const CONSENT_TIMEOUT_US: u64 = 30_000_000;
const ALPHANUMERIC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Returns `len` random characters usable as an ICE ufrag or password.
pub(crate) fn random_token(len: usize) -> String {
    let mut raw = vec![0u8; len];
    random_fill(&mut raw);
    raw.iter()
        .map(|b| ALPHANUMERIC[usize::from(*b) % ALPHANUMERIC.len()] as char)
        .collect()
}

pub(crate) fn random_u32() -> u32 {
    let mut raw = [0u8; 4];
    random_fill(&mut raw);
    u32::from_le_bytes(raw)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Agent {
    Controlled,
    Controlling,
}

#[derive(Debug, PartialEq)]
pub(crate) enum LinkEvent {
    /// DTLS finished and SRTP is keyed.
    Connected,
    Disconnected,
    /// Decrypted DTLS application data.
    Data(Vec<u8>),
    /// A round trip measured by a connectivity check, in milliseconds. 0 means
    /// the path changed and earlier measurements no longer apply.
    Rtt(f64),
}

/// A decrypted media packet, borrowed from the receive buffer.
#[derive(Debug)]
pub(crate) enum Media<'a> {
    Rtp(&'a [u8]),
    Rtcp(&'a [u8]),
}

#[derive(Debug, Clone, Copy)]
struct PendingPeer {
    addr: SocketAddr,
    verified: bool,
}

#[derive(Default)]
struct Remote {
    ufrag: String,
    pwd: String,
    fingerprint: String,
}

pub(crate) struct Link {
    agent: Agent,
    identity: Identity,
    pub local_ufrag: String,
    pub local_pwd: String,
    remote: Option<Remote>,
    dtls_role: Role,
    tie_breaker: u64,
    tailscale_only: bool,
    candidates: Vec<SocketAddr>,
    active: Option<SocketAddr>,
    nominated: bool,
    pending: Vec<PendingPeer>,
    transactions: VecDeque<(Transaction, u64)>,
    ice_connected: bool,
    dtls: Option<DtlsEndpoint>,
    dtls_rx_seen: bool,
    srtp: Option<(SrtpSender, SrtpReceiver)>,
    last_consent_us: u64,
    last_check_us: u64,
    failed: bool,
    events: VecDeque<LinkEvent>,
}

impl Link {
    pub fn new(agent: Agent, identity: Identity, tailscale_only: bool) -> Self {
        let mut tie = [0u8; 8];
        random_fill(&mut tie);
        Self {
            agent,
            identity,
            local_ufrag: random_token(8),
            local_pwd: random_token(24),
            remote: None,
            dtls_role: Role::Server,
            tie_breaker: u64::from_le_bytes(tie),
            tailscale_only,
            candidates: Vec::new(),
            active: None,
            nominated: false,
            pending: Vec::new(),
            transactions: VecDeque::new(),
            ice_connected: false,
            dtls: None,
            dtls_rx_seen: false,
            srtp: None,
            last_consent_us: 0,
            last_check_us: 0,
            failed: false,
            events: VecDeque::new(),
        }
    }

    pub fn fingerprint(&self) -> &str {
        self.identity.fingerprint()
    }

    /// Supplies what signalling learned about the peer. Checks start on the
    /// next [`handle_timeout`](Self::handle_timeout).
    pub fn set_remote(
        &mut self,
        ufrag: &str,
        pwd: &str,
        fingerprint: &str,
        candidates: &[SocketAddr],
        dtls_role: Role,
    ) {
        self.remote = Some(Remote {
            ufrag: ufrag.to_owned(),
            pwd: pwd.to_owned(),
            fingerprint: fingerprint.to_owned(),
        });
        self.dtls_role = dtls_role;
        self.candidates = candidates
            .iter()
            .copied()
            .filter(|c| !self.tailscale_only || is_tailscale(*c))
            .take(MAX_CANDIDATES)
            .collect();
    }

    pub fn dtls_role(&self) -> Role {
        self.dtls_role
    }

    pub fn is_ice_connected(&self) -> bool {
        self.ice_connected
    }

    /// Connected and not since failed.
    pub fn is_connected(&self) -> bool {
        self.srtp.is_some() && !self.failed
    }

    pub fn poll_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }

    /// Handles one datagram. STUN and DTLS are consumed; media that passes SRTP
    /// authentication is returned.
    pub fn handle_datagram<'a>(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &'a mut [u8],
        wire: &mut dyn Wire,
    ) -> Option<Media<'a>> {
        if self.tailscale_only && !is_tailscale(from) {
            return None;
        }
        match stun::demux(datagram) {
            PacketKind::Stun => self.handle_stun(now, from, datagram, wire),
            PacketKind::Dtls => self.handle_dtls(now, from, datagram, wire),
            PacketKind::Rtp => {
                let len = self.srtp.as_mut()?.1.unprotect_rtp(datagram).ok()?;
                return Some(Media::Rtp(&datagram[..len]));
            }
            PacketKind::Rtcp => {
                let len = self.srtp.as_mut()?.1.unprotect_rtcp(datagram).ok()?;
                return Some(Media::Rtcp(&datagram[..len]));
            }
            PacketKind::Unknown => {}
        }
        None
    }

    /// Runs consent expiry, connectivity checks and DTLS retransmission.
    pub fn handle_timeout(&mut self, now: Instant, wire: &mut dyn Wire) {
        let now_us = now_us(now);
        if self.is_connected()
            && self.last_consent_us > 0
            && now_us.saturating_sub(self.last_consent_us) > CONSENT_TIMEOUT_US
        {
            self.fail();
        }
        if self.failed || self.remote.is_none() {
            return;
        }
        if now_us.saturating_sub(self.last_check_us) >= self.check_interval_us() {
            self.send_checks(now_us, wire);
            self.last_check_us = now_us;
        }
        if let Some(dtls) = &mut self.dtls
            && now >= dtls.timeout()
        {
            let result = dtls.handle_timeout(now);
            self.after_dtls(now, result.is_err(), wire);
        }
    }

    /// Protects an RTP packet of `len` bytes held in `buf`, which needs room
    /// for the authentication tag.
    pub fn protect_rtp(&mut self, buf: &mut [u8], len: usize) -> Option<usize> {
        self.srtp.as_mut()?.0.protect_rtp(buf, len).ok()
    }

    pub fn protect_rtcp(&mut self, buf: &mut [u8], len: usize) -> Option<usize> {
        self.srtp.as_mut()?.0.protect_rtcp(buf, len).ok()
    }

    /// The address media goes to, once connected.
    pub fn peer(&self) -> Option<SocketAddr> {
        if self.is_connected() {
            self.active
        } else {
            None
        }
    }

    /// Encrypts and sends application data over DTLS.
    pub fn send_data(&mut self, now: Instant, data: &[u8], wire: &mut dyn Wire) {
        let Some(dtls) = self.dtls.as_mut().filter(|d| d.is_connected()) else {
            return;
        };
        let result = dtls.send(data);
        self.after_dtls(now, result.is_err(), wire);
    }

    /// Tells the peer the session is over.
    pub fn close(&mut self, now: Instant, wire: &mut dyn Wire) {
        if let Some(dtls) = &mut self.dtls {
            let result = dtls.close();
            self.after_dtls(now, result.is_err(), wire);
        }
    }

    fn fail(&mut self) {
        if !self.failed {
            self.failed = true;
            self.events.push_back(LinkEvent::Disconnected);
        }
    }

    fn check_interval_us(&self) -> u64 {
        if !self.ice_connected {
            CHECK_CONNECTING_US
        } else if self.pending.iter().any(|p| !p.verified) {
            CHECK_PENDING_US
        } else if self.agent == Agent::Controlling {
            CHECK_VIEWER_US
        } else {
            CHECK_KEEPALIVE_US
        }
    }

    fn is_active(&self, addr: SocketAddr) -> bool {
        self.active.is_some_and(|a| same_endpoint(a, addr))
    }

    fn find_pending(&self, addr: SocketAddr) -> Option<usize> {
        self.pending
            .iter()
            .position(|p| same_endpoint(p.addr, addr))
    }

    fn set_active(&mut self, addr: SocketAddr) -> bool {
        if self.tailscale_only && !is_tailscale(addr) {
            return false;
        }
        let changed = !self.is_active(addr);
        self.active = Some(addr);
        if changed && !self.is_connected() {
            self.events.push_back(LinkEvent::Rtt(0.0));
        }
        true
    }

    fn add_pending(&mut self, addr: SocketAddr) -> Option<usize> {
        if self.tailscale_only && !is_tailscale(addr) {
            return None;
        }
        if let Some(i) = self.find_pending(addr) {
            self.pending[i].addr = addr;
            return Some(i);
        }
        if self.pending.len() >= MAX_PENDING_PEERS {
            let evict = self.pending.iter().position(|p| !p.verified).unwrap_or(0);
            self.pending.remove(evict);
        }
        self.pending.push(PendingPeer {
            addr,
            verified: false,
        });
        Some(self.pending.len() - 1)
    }

    fn mark_ice_connected(&mut self, now: Instant, refresh_consent: bool, wire: &mut dyn Wire) {
        if refresh_consent || !self.ice_connected {
            self.last_consent_us = now_us(now);
        }
        self.ice_connected = true;
        if self.dtls.is_none() {
            self.start_dtls(now, wire);
        }
    }

    fn start_dtls(&mut self, now: Instant, wire: &mut dyn Wire) {
        let Some(remote) = &self.remote else { return };
        match DtlsEndpoint::new(&self.identity, self.dtls_role, &remote.fingerprint, now) {
            Ok(dtls) => {
                self.dtls = Some(dtls);
                self.after_dtls(now, false, wire);
            }
            Err(_) => self.fail(),
        }
    }

    /// Sends what DTLS queued and acts on what it reported.
    fn after_dtls(&mut self, now: Instant, errored: bool, wire: &mut dyn Wire) {
        if self.dtls.is_none() {
            return;
        }
        while let Some(packet) = self.dtls.as_mut().and_then(DtlsEndpoint::poll_transmit) {
            let Some(active) = self.active else { continue };
            // A lost datagram is recovered by the DTLS retransmission timer.
            let _ = wire.send(active, &packet);
            // Until the server answers, a DTLS client also tries every other
            // path that has proved it works.
            if self.dtls_role == Role::Client && !self.dtls_rx_seen && !self.is_connected() {
                for peer in self.pending.iter().filter(|p| p.verified) {
                    let _ = wire.send(peer.addr, &packet);
                }
            }
        }
        while let Some(event) = self.dtls.as_mut().and_then(DtlsEndpoint::poll_event) {
            match event {
                DtlsEvent::Connected(keys) => {
                    if self.failed {
                        continue;
                    }
                    self.srtp = Some((
                        SrtpSender::new(&keys.local),
                        SrtpReceiver::new(&keys.remote),
                    ));
                    if self.last_consent_us == 0 {
                        self.last_consent_us = now_us(now);
                    }
                    self.pending.clear();
                    self.events.push_back(LinkEvent::Connected);
                }
                DtlsEvent::Data(data) => self.events.push_back(LinkEvent::Data(data)),
                DtlsEvent::Closed => self.fail(),
            }
        }
        if errored {
            self.fail();
        }
    }

    fn handle_dtls(&mut self, now: Instant, from: SocketAddr, packet: &[u8], wire: &mut dyn Wire) {
        if self.failed || !self.ice_connected || self.active.is_none() {
            return;
        }
        let mut from_active = self.is_active(from);
        if !from_active && !self.dtls_rx_seen && !self.is_connected() {
            // The peer chose a different verified path than we did.
            if let Some(i) = self.find_pending(from)
                && self.pending[i].verified
                && self.set_active(from)
            {
                self.pending.remove(i);
                self.nominated = true;
                self.last_consent_us = now_us(now);
                from_active = true;
            }
        }
        if !from_active {
            return;
        }
        let Some(dtls) = &mut self.dtls else { return };
        let result = dtls.handle_packet(now, packet);
        if result.is_ok() {
            self.dtls_rx_seen = true;
        }
        self.after_dtls(now, result.is_err(), wire);
    }

    fn send_check(&mut self, now_us: u64, dest: SocketAddr, wire: &mut dyn Wire) {
        if self.tailscale_only && !is_tailscale(dest) {
            return;
        }
        let Some(remote) = &self.remote else { return };
        let credentials = Credentials {
            local_ufrag: &self.local_ufrag,
            local_pwd: &self.local_pwd,
            remote_ufrag: &remote.ufrag,
            remote_pwd: &remote.pwd,
        };
        let role = match self.agent {
            Agent::Controlled => IceRole::Controlled,
            // Nominate only the path already chosen.
            Agent::Controlling => IceRole::Controlling {
                use_candidate: self.is_active(dest),
            },
        };
        let id = stun::new_transaction_id();
        let Ok(request) = stun::build_binding_request(&credentials, role, self.tie_breaker, &id)
        else {
            return;
        };
        if self.transactions.len() >= TRANSACTION_RING {
            self.transactions.pop_front();
        }
        self.transactions
            .push_back((Transaction { id, dest }, now_us));
        let _ = wire.send(dest, &request);
    }

    fn send_checks(&mut self, now_us: u64, wire: &mut dyn Wire) {
        if self.ice_connected
            && let Some(active) = self.active
        {
            self.send_check(now_us, active, wire);
            let unverified: Vec<SocketAddr> = self
                .pending
                .iter()
                .filter(|p| !p.verified)
                .map(|p| p.addr)
                .collect();
            for addr in unverified {
                self.send_check(now_us, addr, wire);
            }
        } else {
            for addr in self.candidates.clone() {
                self.send_check(now_us, addr, wire);
            }
        }
    }

    fn handle_stun(&mut self, now: Instant, from: SocketAddr, packet: &[u8], wire: &mut dyn Wire) {
        let Some(remote) = &self.remote else { return };
        let credentials = Credentials {
            local_ufrag: &self.local_ufrag,
            local_pwd: &self.local_pwd,
            remote_ufrag: &remote.ufrag,
            remote_pwd: &remote.pwd,
        };
        let pending = self.transactions.iter().map(|(t, _)| t);
        let Ok(event) = stun::handle_packet(packet, from, &credentials, pending) else {
            return;
        };
        match event {
            StunEvent::BindingRequest {
                use_candidate,
                response,
            } => {
                let _ = wire.send(from, &response);
                match self.agent {
                    Agent::Controlled => self.on_request(now, from, use_candidate, wire),
                    Agent::Controlling => self.on_controlled_request(now, from, wire),
                }
            }
            StunEvent::BindingSuccess { transaction } => {
                let sent_us = self.take_transaction(transaction);
                match self.agent {
                    Agent::Controlled => self.on_success(now, from, wire),
                    Agent::Controlling => self.on_controlling_success(now, from, wire),
                }
                if sent_us > 0 && self.is_active(from) {
                    let rtt_us = now_us(now).saturating_sub(sent_us).max(1);
                    self.events
                        .push_back(LinkEvent::Rtt(rtt_us as f64 / 1000.0));
                }
            }
            StunEvent::BindingError { transaction, code } => {
                self.take_transaction(transaction);
                if code == 403 {
                    if self.is_active(from) {
                        self.fail();
                    } else if let Some(i) = self.find_pending(from) {
                        self.pending.remove(i);
                    }
                }
            }
            StunEvent::Ignored => {}
        }
    }

    /// Forgets an answered check so that a replayed response is not accepted,
    /// and returns when it was sent.
    fn take_transaction(&mut self, index: usize) -> u64 {
        self.transactions.remove(index).map_or(0, |(_, sent)| sent)
    }

    /// An authenticated check from the controlling peer (host side).
    fn on_request(
        &mut self,
        now: Instant,
        from: SocketAddr,
        use_candidate: bool,
        wire: &mut dyn Wire,
    ) {
        if self.active.is_none() {
            if self.set_active(from) {
                self.nominated = use_candidate;
                self.pending.clear();
                self.mark_ice_connected(now, false, wire);
            }
        } else if use_candidate {
            if self.is_active(from) {
                self.nominated = true;
                if self.is_connected() {
                    self.pending.clear();
                }
                self.mark_ice_connected(now, false, wire);
            } else if !self.ice_connected
                || (!self.nominated && !self.dtls_rx_seen && !self.is_connected())
            {
                if self.set_active(from) {
                    self.nominated = true;
                    self.pending.clear();
                    self.mark_ice_connected(now, true, wire);
                }
            } else if let Some(i) = self.add_pending(from)
                && !self.pending[i].verified
            {
                // Migrating needs proof the new path works in both directions.
                self.send_check(now_us(now), from, wire);
            }
        }
    }

    /// The controlled peer answered one of our checks (host side).
    fn on_success(&mut self, now: Instant, from: SocketAddr, wire: &mut dyn Wire) {
        if self.active.is_none() {
            if self.set_active(from) {
                self.pending.clear();
                self.mark_ice_connected(now, true, wire);
            }
        } else if let Some(i) = self.find_pending(from) {
            if self.is_connected() {
                if self.set_active(from) {
                    self.nominated = true;
                    self.pending.clear();
                    self.last_consent_us = now_us(now);
                }
            } else {
                self.pending[i].verified = true;
            }
        } else if self.is_active(from) {
            self.mark_ice_connected(now, true, wire);
        }
    }

    /// A check arriving at the viewer. It may reveal an address the answer did
    /// not list.
    fn on_controlled_request(&mut self, now: Instant, from: SocketAddr, wire: &mut dyn Wire) {
        let known = self.candidates.iter().any(|c| same_endpoint(*c, from));
        if !known && self.candidates.len() < MAX_CANDIDATES {
            self.candidates.push(from);
            if self.active.is_none() {
                self.send_check(now_us(now), from, wire);
            }
        }
    }

    /// One of the viewer's checks succeeded. The first path to do so is chosen
    /// and nominated.
    fn on_controlling_success(&mut self, now: Instant, from: SocketAddr, wire: &mut dyn Wire) {
        if self.active.is_none() {
            if self.set_active(from) {
                self.nominated = true;
                // Nominate before the ClientHello so the host is on this path.
                self.send_check(now_us(now), from, wire);
                self.mark_ice_connected(now, true, wire);
            }
        } else if self.is_active(from) {
            self.mark_ice_connected(now, true, wire);
        }
    }
}
