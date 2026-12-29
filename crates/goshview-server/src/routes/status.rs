//! `/api/status`, `/api/device` and `/api/peers`.

use std::net::IpAddr;

use goshview_proto::api::{self, error_code};

use super::session::network_path;
use crate::access::Caller;
use crate::backend::{Error, SessionState};
use crate::http::{Request, Response};
use crate::lock;
use crate::server::App;
use crate::sessions::locked;
use crate::wol;

const LANGUAGE: &str = "en";

/// What the tailnet calls the machine at `address`.
fn tailnet_name(app: &App, address: IpAddr) -> Option<String> {
    lock(&app.network)
        .status
        .peers
        .iter()
        .find(|node| node.has_address(address))
        .map(|node| node.hostname.clone())
        .filter(|name| !name.is_empty())
}

/// The network cards to be woken by, which are no business of the direct
/// network's.
fn lan(app: &App, caller: Caller) -> Vec<api::LanInterface> {
    match caller.direct {
        true => Vec::new(),
        false => app.lan.interfaces(),
    }
}

pub(super) fn device(app: &App, caller: Caller) -> Response {
    app.reap();
    Response::ok(&api::Device {
        service: api::SERVICE_NAME.to_owned(),
        device_id: app.device_id.clone(),
        name: app.name(),
        device_type: app.device_type.clone(),
        language: LANGUAGE.to_owned(),
        viewing: app.sessions.viewing(caller.address, false),
        lan: lan(app, caller),
    })
}

pub(super) fn status(app: &App, caller: Caller) -> Response {
    app.reap();
    let displays = app.backend.displays();
    let desktop = app.backend.desktop_status();
    let can_unlock = app.backend.can_unlock();
    let session_locked = app.backend.session_locked();
    let sessions: Vec<api::SessionSummary> = app
        .sessions
        .all()
        .iter()
        .map(|entry| {
            let info = entry.session.info();
            let connected = entry.session.state() == SessionState::Connected;
            let word = |yes: &str, no: &str| if connected { yes } else { no }.to_owned();
            api::SessionSummary {
                id: entry.id.clone(),
                client_ip: Some(entry.owner.to_string()),
                client_name: tailnet_name(app, entry.owner),
                direct: entry.direct,
                connection_state: word("connected", "connecting"),
                ice_state: word("connected", "checking"),
                width: info.width,
                height: info.height,
                fps: info.fps,
                frames_encoded: info.frames_encoded,
                encoder: info.encoder,
                capture: if info.dmabuf { "dmabuf" } else { "shm" }.to_owned(),
                network_path: network_path(app, entry),
            }
        })
        .collect();
    let ours = lan(app, caller);
    let wakeable_peers = match ours.is_empty() {
        true => Vec::new(),
        false => wol::wakeable(
            &app.settings.remembered(),
            &lock(&app.network).status.peers,
            &ours,
        ),
    };
    let (code, error) = if session_locked {
        let locked = locked();
        (Some(error_code::SESSION_LOCKED), Some(locked.message))
    } else {
        (None, app.sessions.last_error())
    };
    Response::ok(&api::Status {
        device_id: app.device_id.clone(),
        name: app.name(),
        platform: match std::env::consts::OS {
            "macos" => "macos",
            "windows" => "windows",
            _ => "linux",
        }
        .to_owned(),
        device_type: app.device_type.clone(),
        language: LANGUAGE.to_owned(),
        url: app.url(),
        screen_recording: !displays.is_empty(),
        same_device: caller.local && !app.config.allow_local_offer,
        desktop_session: goshview_proto::desktop::session().unwrap_or_default(),
        local_settings: caller.local,
        connections: sessions.len() as u32,
        network_error: lock(&app.network).status.error.clone(),
        remote_unlock: can_unlock,
        can_unlock,
        session_locked,
        virtual_display_driver_installed: desktop.virtual_displays,
        desktop,
        displays,
        sessions,
        last_session_error_code: code.map(str::to_owned),
        last_session_error: error,
        // It holds the token.
        direct: caller.local.then(|| app.direct_status()),
        lan: ours,
        wakeable_peers,
    })
}

/// The other hosts on the tailnet.
pub(super) fn peers(app: &App, caller: Caller, request: &Request<'_>) -> Result<Response, Error> {
    if caller.direct {
        return Err(Error::forbidden("Tailnet access required."));
    }
    let available = {
        let network = lock(&app.network);
        network.status.running && !network.status.dns_name.is_empty()
    };
    let (peers, complete) = if available {
        let settings = app.settings.clone();
        app.peers.list(
            request.head.query_param("refresh").as_deref() == Some("1"),
            || lock(&app.network).status.peers.clone(),
            &app.transport,
            move |seen| {
                if let Err(error) = settings.remember(seen) {
                    eprintln!("[settings] cannot save what hosts are woken by: {error}");
                }
            },
        )
    } else {
        (Vec::new(), true)
    };
    let mut peers = peers;
    if available {
        let asleep = wol::asleep(&app.settings.remembered(), &lock(&app.network).status.peers);
        peers.extend(asleep);
    }
    Ok(Response::ok(&peers).header(
        api::DISCOVERY_COMPLETE_HEADER,
        if complete { "1" } else { "0" },
    ))
}
