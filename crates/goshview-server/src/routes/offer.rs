//! `POST /api/offer`: who may view, with which settings, and in whose place.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goshview_proto::api;
use serde_json::Value;

use super::{flag, object, text};
use crate::access::Caller;
use crate::backend::{Codec, Error, Offer};
use crate::http::{Request, Response};
use crate::peers::PeerRequest;
use crate::server::{App, lan_addresses};
use crate::sessions::{Admission, Reservation, locked, reverse_control};
use crate::settings::whole;
use crate::{lock, token};

const DEFAULT_FPS: u32 = 60;
const INITIAL_BITRATE: u32 = 12_000_000;
const HEVC_LEVELS: [u64; 10] = [90, 93, 120, 123, 150, 153, 156, 180, 183, 186];
const LONGEST_CLIENT_ID: usize = 64;
const PROBE_TIMEOUT: Duration = Duration::from_millis(3000);
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(2000);

pub(super) fn offer(
    app: &Arc<App>,
    caller: Caller,
    request: &mut Request<'_>,
) -> Result<Response, Error> {
    if !caller.direct && !app.config.allow_local_offer && caller.local {
        return Err(Error::forbidden(
            "Open TailRemote from another tailnet device",
        ));
    }
    if app.backend.session_locked() {
        return Err(locked());
    }
    let body = object(app, request)?;
    let terms = Terms::parse(&body)?;

    app.reap();
    let permit = || {
        let revoked = caller.direct
            && (caller.generation != app.direct_generation.load(Ordering::SeqCst)
                || !app.config.direct_mode && !app.direct_listening.load(Ordering::SeqCst));
        match revoked {
            true => Err(Error::new(401, "Direct Network token revoked")),
            false => Ok(()),
        }
    };
    let reservation = app.sessions.reserve(
        caller.address,
        terms.client_id.clone(),
        caller.direct,
        permit,
    )?;
    app.report_activity();
    let answer = negotiate(app, caller, terms, reservation, permit);
    // Published or dropped, the offer is no longer pending.
    app.report_activity();
    answer
}

/// Turns a reserved place into a session.
fn negotiate(
    app: &App,
    caller: Caller,
    terms: Terms,
    reservation: Reservation<'_>,
    permit: impl Fn() -> Result<(), Error>,
) -> Result<Response, Error> {
    if !caller.direct && is_viewed_by_us(app, caller.address, terms.switch_direction) {
        return Err(reverse_control());
    }
    let display = app
        .backend
        .displays()
        .into_iter()
        .find(|display| display.id == terms.display_id)
        .ok_or_else(|| Error::not_found("Display unavailable"))?;

    let session_id =
        token::random_hex::<16>().map_err(|_| Error::internal("No random numbers."))?;
    let codec = terms.codec(&app.backend.desktop_status().codecs);
    let negotiated = app
        .backend
        .negotiate(Offer {
            session_id: session_id.clone(),
            sdp: terms.sdp,
            display,
            fps: terms.fps,
            max_bitrate_bps: terms.max_bitrate_bps,
            initial_bitrate_bps: terms.max_bitrate_bps.min(INITIAL_BITRATE),
            show_cursor: terms.show_cursor,
            audio: terms.audio,
            hdr: terms.hdr,
            codec,
            hevc_level: terms.hevc_level,
            max_size: terms.max_size,
            host_addresses: host_addresses(app, caller),
            direct: caller.direct,
        })
        .inspect_err(|error| {
            let why = error
                .detail
                .clone()
                .unwrap_or_else(|| error.message.clone());
            app.sessions.set_last_error(why);
        })?;

    // The screen may have locked while we negotiated; locking after this check
    // closes the pending offer.
    let now_locked = app.backend.session_locked();
    let admission = Admission {
        id: session_id.clone(),
        session: negotiated.session,
    };
    reservation.publish(admission, || {
        if now_locked {
            return Err(locked());
        }
        permit()
    })?;
    Ok(Response::ok(&api::OfferResponse {
        session_id,
        sdp: negotiated.answer_sdp,
    }))
}

/// What the caller asks for, within what may be asked.
struct Terms {
    sdp: String,
    display_id: String,
    fps: u32,
    max_bitrate_bps: u32,
    show_cursor: bool,
    audio: bool,
    hdr: bool,
    switch_direction: bool,
    client_id: Option<String>,
    codec: String,
    preferred_codec: String,
    hevc_level: Option<u32>,
    max_size: Option<(u32, u32)>,
}

impl Terms {
    fn parse(body: &Value) -> Result<Self, Error> {
        let sdp = text(body, "sdp");
        let display_id = match body.get("displayID").and_then(Value::as_str) {
            Some(id) => id,
            None => text(body, "displayId"),
        };
        if sdp.is_empty() || display_id.is_empty() {
            return Err(Error::bad_request("Missing sdp or displayID"));
        }
        let fps = match body.get("fps") {
            None => DEFAULT_FPS,
            Some(value) => {
                frame_rate(value).ok_or_else(|| Error::bad_request("Unsupported frame rate"))?
            }
        };
        let max_bitrate_bps =
            bitrate(body).ok_or_else(|| Error::bad_request("Invalid maxBitrateMbps"))?;
        let mut client_id = text(body, "clientId").trim().to_owned();
        let mut end = client_id.len().min(LONGEST_CLIENT_ID);
        while !client_id.is_char_boundary(end) {
            end -= 1;
        }
        client_id.truncate(end);
        let side = |name| {
            body.get(name)
                .and_then(Value::as_u64)
                .filter(|side| (320..=16384).contains(side))
                .map(|side| side as u32)
        };
        Ok(Self {
            sdp: sdp.to_owned(),
            display_id: display_id.to_owned(),
            fps,
            max_bitrate_bps,
            show_cursor: flag(body, "showCursor"),
            audio: flag(body, "audio"),
            hdr: flag(body, "hdr"),
            switch_direction: flag(body, "switchDirection"),
            client_id: Some(client_id).filter(|id| !id.is_empty()),
            codec: text(body, "codec").to_owned(),
            preferred_codec: text(body, "preferredCodec").to_owned(),
            hevc_level: body
                .get("hevcLevel")
                .and_then(Value::as_u64)
                .filter(|level| HEVC_LEVELS.contains(level))
                .map(|level| level as u32),
            max_size: side("maxWidth").zip(side("maxHeight")),
        })
    }

    /// The codec asked for by name, else H.265 for HDR, else the preference.
    fn codec(&self, supported: &[String]) -> Codec {
        let wanted = if !self.codec.is_empty() && !self.codec.eq_ignore_ascii_case("auto") {
            &self.codec
        } else if self.hdr {
            "H265"
        } else {
            &self.preferred_codec
        };
        let hevc =
            |name: &str| name.eq_ignore_ascii_case("H265") || name.eq_ignore_ascii_case("HEVC");
        if hevc(wanted) && supported.iter().any(|codec| hevc(codec)) {
            Codec::H265
        } else {
            Codec::H264
        }
    }
}

/// 30, 60, 90 or 120.
pub(super) fn frame_rate(value: &Value) -> Option<u32> {
    whole(value)
        .filter(|fps| [30, 60, 90, 120].contains(fps))
        .map(|fps| fps as u32)
}

/// `maxBitrateMbps` in bits per second: 1 to 50 million, the latter if absent.
pub(super) fn bitrate(body: &Value) -> Option<u32> {
    let megabits = match body.get("maxBitrateMbps") {
        None | Some(Value::Null) => 50.0,
        Some(value) => value.as_f64()?,
    };
    Some((megabits.clamp(1.0, 50.0) * 1e6) as u32)
}

/// Whether the caller's desktop is being viewed by this one, so that viewing
/// back would loop: asks the host there. With `switch` it is told to end that
/// instead.
fn is_viewed_by_us(app: &App, address: IpAddr, switch: bool) -> bool {
    let name = {
        let network = lock(&app.network);
        let status = &network.status;
        let own = match address {
            IpAddr::V4(address) => status.ipv4 == Some(address),
            IpAddr::V6(address) => status.ipv6 == Some(address),
        };
        if own || !status.running {
            return false;
        }
        status
            .peers
            .iter()
            .find(|peer| {
                peer.has_address(address) && !peer.dns_name.is_empty() && peer.is_desktop()
            })
            .map(|peer| peer.dns_name.clone())
    };
    let Some(name) = name.filter(|name| {
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    }) else {
        return false;
    };
    let origin = match app.config.https_port {
        443 => format!("https://{name}"),
        port => format!("https://{name}:{port}"),
    };
    let answer = app.transport.request(&PeerRequest {
        url: format!("{origin}/api/control-state"),
        post: switch,
        origin: switch.then_some(origin),
        body: Vec::new(),
        timeout: PROBE_TIMEOUT,
        connect_timeout: PROBE_CONNECT_TIMEOUT,
    });
    !switch
        && answer.is_some_and(|answer| {
            answer.status == 200
                && serde_json::from_slice::<api::ControlState>(&answer.body)
                    .is_ok_and(|state| state.viewing)
        })
}

/// The ICE host candidates for a viewer: over the tailnet, this host's
/// addresses there, else those on the local network.
fn host_addresses(app: &App, caller: Caller) -> Vec<IpAddr> {
    if !caller.direct {
        let network = lock(&app.network);
        let status = &network.status;
        let tailnet: Vec<IpAddr> = status
            .ipv4
            .map(IpAddr::V4)
            .into_iter()
            .chain(status.ipv6.map(IpAddr::V6))
            .collect();
        if !tailnet.is_empty() {
            return tailnet;
        }
    }
    let mut local: Vec<IpAddr> = lan_addresses()
        .into_iter()
        .take(7)
        .map(IpAddr::V4)
        .collect();
    if local.is_empty() {
        local.push(Ipv4Addr::LOCALHOST.into());
    }
    local
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terms(extra: Value) -> Result<Terms, Error> {
        let mut body = json!({"sdp": "v=0", "displayID": "1"});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        Terms::parse(&body)
    }

    #[test]
    fn defaults_and_bounds() {
        let plain = terms(json!({})).unwrap();
        assert_eq!((plain.fps, plain.max_bitrate_bps), (60, 50_000_000));
        assert_eq!(
            (plain.client_id, plain.max_size, plain.hevc_level),
            (None, None, None)
        );
        assert_eq!(
            terms(json!({"maxBitrateMbps": 0.2}))
                .unwrap()
                .max_bitrate_bps,
            1_000_000
        );
        assert_eq!(
            terms(json!({"maxBitrateMbps": 1e9}))
                .unwrap()
                .max_bitrate_bps,
            50_000_000
        );
        assert_eq!(terms(json!({"fps": 120.0})).unwrap().fps, 120);
        for fps in [json!(59), json!(60.5), json!("60"), json!(null), json!(-60)] {
            let error = terms(json!({"fps": fps})).err().unwrap();
            assert_eq!(error.message, "Unsupported frame rate", "{fps}");
        }
        assert!(terms(json!({"maxBitrateMbps": "5"})).is_err());
        let sized = terms(json!({"maxWidth": 320, "maxHeight": 16384, "hevcLevel": 153})).unwrap();
        assert_eq!(
            (sized.max_size, sized.hevc_level),
            (Some((320, 16384)), Some(153))
        );
        for (w, h) in [(319, 500), (500, 16385)] {
            assert_eq!(
                terms(json!({"maxWidth": w, "maxHeight": h}))
                    .unwrap()
                    .max_size,
                None
            );
        }
        let id = format!("  {}é  ", "x".repeat(63));
        assert_eq!(
            terms(json!({"clientId": id})).unwrap().client_id,
            Some("x".repeat(63))
        );
        assert!(Terms::parse(&json!({"sdp": "v=0"})).is_err());
        assert!(Terms::parse(&json!({"sdp": "", "displayID": "1"})).is_err());
        assert!(Terms::parse(&json!({"sdp": "v=0", "displayId": "1"})).is_ok());
    }

    #[test]
    fn codec_choice() {
        let both = ["H265".to_owned(), "H264".to_owned()];
        let h264 = ["H264".to_owned()];
        let pick = |extra, supported: &[String]| terms(extra).unwrap().codec(supported);
        assert_eq!(pick(json!({}), &both), Codec::H264);
        assert_eq!(pick(json!({"codec": "hevc"}), &both), Codec::H265);
        assert_eq!(pick(json!({"codec": "H265"}), &h264), Codec::H264);
        assert_eq!(pick(json!({"hdr": true}), &both), Codec::H265);
        assert_eq!(
            pick(json!({"hdr": true, "codec": "H264"}), &both),
            Codec::H264
        );
        assert_eq!(
            pick(json!({"codec": "auto", "preferredCodec": "H265"}), &both),
            Codec::H265
        );
    }
}
