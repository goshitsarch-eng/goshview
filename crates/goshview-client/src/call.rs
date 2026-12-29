//! A session with a host: the offer, the answer and the running connection.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use goshview_proto::api;
use goshview_proto::input::ViewerMessage;
use goshview_rtc::sdp::OfferCodec;
use goshview_rtc::session::driver::{Driver, Socket};
use goshview_rtc::session::{SessionError, ViewerConfig, ViewerEvent, ViewerSession, ViewerStats};

use crate::address::is_tailscale;
use crate::{Error, Host, Route};

/// What to ask a host for.
#[derive(Debug, Clone, PartialEq)]
pub struct CallOptions {
    pub display_id: String,
    /// 30, 60, 90 or 120.
    pub fps: u32,
    pub max_bitrate_mbps: f64,
    pub show_cursor: bool,
    pub audio: bool,
    /// The largest picture wanted.
    pub max_size: Option<(u32, u32)>,
    /// Take H.265 from a host that prefers to send it. H.264 is always taken.
    pub h265: bool,
    /// Identifies this viewer; a host drops other viewers' sessions when a new
    /// one arrives.
    pub client_id: String,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            display_id: String::new(),
            fps: 60,
            // What a host allows when it is not told, and the web viewer does
            // not tell it. A link that cannot carry this much gets less.
            max_bitrate_mbps: 50.0,
            show_cursor: true,
            audio: false,
            max_size: None,
            h265: false,
            client_id: String::new(),
        }
    }
}

/// The addresses of this computer that a host reached by `route` may send to,
/// all with `port`.
pub fn candidates(route: Route, port: u16) -> Vec<SocketAddr> {
    let loopback = || vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
    if route == Route::Loopback {
        return loopback();
    }
    let mut found: Vec<IpAddr> = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = interface.ip();
        let usable = !interface.is_loopback()
            && interface.is_oper_up()
            && match ip {
                IpAddr::V4(ip) => !ip.is_link_local(),
                IpAddr::V6(ip) => !ip.is_unicast_link_local(),
            }
            && (route != Route::Tailnet || is_tailscale(ip));
        if usable && !found.contains(&ip) {
            found.push(ip);
        }
    }
    // IPv4 first: it is what hosts on a local network answer on.
    found.sort_by_key(|ip| ip.is_ipv6());
    found.truncate(8);
    found
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
}

/// A running session. Dropping it closes the connection; [`end`](Self::end)
/// also tells the host, which frees the session at once.
pub struct Call {
    host: Arc<Host>,
    session_id: String,
    driver: Driver<ViewerSession>,
    /// Orders pointer messages, which may arrive out of order.
    pointer_seq: AtomicU32,
}

impl Call {
    /// Negotiates a session. `on_event` runs on the session's thread and must
    /// not block it, nor drop the `Call`.
    pub fn start(
        host: Arc<Host>,
        options: &CallOptions,
        on_event: impl FnMut(ViewerEvent) + Send + 'static,
    ) -> Result<Self, Error> {
        let route = host.address().route();
        let socket = Socket::bind()?;
        let candidates = candidates(route, socket.port()?);
        if candidates.is_empty() {
            let why = match route {
                Route::Tailnet => "Tailscale is not connected on this computer",
                _ => "this computer has no network address",
            };
            return Err(Error::Unreachable(why.into()));
        }
        let config = ViewerConfig {
            codecs: if options.h265 {
                vec![OfferCodec::H265_MAIN, OfferCodec::H264_BASELINE]
            } else {
                vec![OfferCodec::H264_BASELINE]
            },
            audio: options.audio,
            tailscale_only: route == Route::Tailnet,
        };
        let (mut session, offer) = ViewerSession::new(&config, &candidates)?;
        let answer = host.offer(&api::OfferRequest {
            sdp: offer,
            display_id: options.display_id.clone(),
            fps: Some(options.fps),
            max_bitrate_mbps: Some(options.max_bitrate_mbps),
            hdr: false,
            audio: options.audio,
            show_cursor: options.show_cursor,
            switch_direction: false,
            client_id: Some(options.client_id.clone()).filter(|id| !id.is_empty()),
            codec: None,
            preferred_codec: options.h265.then(|| "H265".to_owned()),
            hevc_level: None,
            max_width: options.max_size.map(|s| s.0),
            max_height: options.max_size.map(|s| s.1),
        })?;
        let started = session
            .handle_answer(&answer.sdp)
            .map_err(Error::from)
            .and_then(|()| Ok(Driver::spawn(session, socket, on_event)?));
        match started {
            Ok(driver) => Ok(Self {
                host,
                session_id: answer.session_id,
                driver,
                pointer_seq: AtomicU32::new(0),
            }),
            Err(error) => {
                let _ = host.end_session(&answer.session_id);
                Err(error)
            }
        }
    }

    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Sends input. Pointer movement goes unreliably, and is dropped when the
    /// network is behind, since the next movement replaces it; its `seq` is
    /// filled in here.
    pub fn send(&self, mut message: ViewerMessage) {
        let movement = match &mut message {
            ViewerMessage::PointerMove { seq, .. } => {
                *seq = self.next_seq();
                true
            }
            ViewerMessage::PointerButton { seq, .. } => {
                *seq = self.next_seq();
                false
            }
            _ => false,
        };
        let Some(payload) = message.encode() else {
            return;
        };
        self.driver.send(move |session, _, _| {
            // Failures mean the channel is not open (yet, or any more).
            if movement {
                match session.send_mouse(&payload.data) {
                    Ok(()) | Err(SessionError::Backlogged) => {}
                    // Not open: fall back on the reliable channel.
                    Err(_) => {
                        let _ = session.send_data(payload.binary, &payload.data);
                    }
                }
            } else {
                let _ = session.send_data(payload.binary, &payload.data);
            }
        });
    }

    /// Never zero, which means unnumbered.
    fn next_seq(&self) -> u32 {
        match self
            .pointer_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
        {
            0 => self.next_seq(),
            seq => seq,
        }
    }

    /// Asks for a picture that can be decoded on its own.
    pub fn request_keyframe(&self) {
        self.driver.send(|session, _, _| session.request_keyframe());
    }

    /// An offer that asks for sound, for a session set up without it. Post it
    /// with [`Host::add_audio`] and give the answer to
    /// [`accept_audio`](Self::accept_audio).
    pub fn offer_audio(&self) -> Result<String, Error> {
        let offer = self.driver.query(|session| session.offer_audio());
        Ok(offer.unwrap_or(Err(SessionError::NotConnected))?)
    }

    pub fn accept_audio(&self, answer_sdp: &str) -> Result<(), Error> {
        let answer = answer_sdp.to_owned();
        let taken = self
            .driver
            .query(move |session| session.handle_answer(&answer));
        Ok(taken.unwrap_or(Err(SessionError::NotConnected))?)
    }

    pub fn stats(&self) -> Option<ViewerStats> {
        self.driver.query(|session| session.stats())
    }

    /// Ends the session on the host too. Blocks while the host answers.
    pub fn end(self) -> Result<(), Error> {
        let Self {
            host,
            session_id,
            driver,
            ..
        } = self;
        let ended = host.end_session(&session_id);
        drop(driver);
        ended
    }
}
