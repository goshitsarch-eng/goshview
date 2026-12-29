//! `/api/control-state` and `/api/sessions/{id}/...`: a caller sees only the
//! sessions of its own address.

use goshview_proto::api;
use serde_json::Value;

use super::offer::{bitrate, frame_rate};
use super::{flag, json, object, text};
use crate::access::Caller;
use crate::backend::{CloseReason, DisplaySwitch, Error, StreamUpdate};
use crate::http::{Request, Response};
use crate::lock;
use crate::server::App;
use crate::sessions::Entry;

/// Whether the caller views this host; a `POST` ends that, so the direction can
/// be switched.
pub(super) fn control_state(app: &App, caller: Caller, method: &str) -> Response {
    let viewing = if method == "POST" {
        if app.sessions.switch_direction(caller.address) > 0 {
            app.report_activity();
        }
        false
    } else {
        app.sessions.viewing(caller.address, true)
    };
    Response::ok(&api::ControlState { viewing })
}

/// The changes a request asks for.
struct Changes {
    fps: Option<u32>,
    max_bitrate_bps: Option<u32>,
    show_cursor: Option<bool>,
}

impl Changes {
    /// What cannot be applied is left alone.
    fn parse(body: &Value) -> Self {
        Self {
            fps: body.get("fps").and_then(frame_rate),
            max_bitrate_bps: flag(body, "updateBitrate").then(|| bitrate(body)).flatten(),
            show_cursor: body.get("showCursor").and_then(Value::as_bool),
        }
    }
}

pub(super) fn session(
    app: &App,
    caller: Caller,
    request: &mut Request<'_>,
    rest: &str,
) -> Result<Response, Error> {
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let entry = app.sessions.find(id, caller.address)?;
    match (request.head.method.as_str(), action) {
        ("DELETE", "") => {
            app.sessions.close_where(CloseReason::Ended, |other| {
                std::ptr::eq(other, entry.as_ref())
            });
            app.report_activity();
            Ok(Response::done())
        }
        ("GET", "stats") => Ok(stats(app, &entry)),
        ("POST", "audio") => {
            let body = json(app, request)?;
            let sdp = Some(text(&body, "sdp"))
                .filter(|sdp| !sdp.is_empty())
                .ok_or_else(|| Error::bad_request("Missing sdp"))?;
            let sdp = entry.change(|session| session.add_audio(sdp))?;
            Ok(Response::ok(&api::AudioResponse { sdp }))
        }
        ("POST", "stream") => {
            let body = object(app, request)?;
            let changes = Changes::parse(&body);
            let resize = flag(&body, "updateMaxSize");
            let max_size = resize
                .then(|| {
                    let side = |name| body.get(name).and_then(Value::as_u64);
                    let both = |w: u64, h: u64| {
                        let valid = |side| (320..=16384).contains(&side);
                        (w, h) == (0, 0) || valid(w) && valid(h)
                    };
                    side("maxWidth")
                        .zip(side("maxHeight"))
                        .filter(|&(w, h)| both(w, h))
                        .map(|(w, h)| (w as u32, h as u32))
                        .ok_or_else(|| Error::bad_request("Invalid capture size"))
                })
                .transpose()?;
            entry.change(|session| {
                session.update_stream(StreamUpdate {
                    fps: changes.fps,
                    max_bitrate_bps: changes.max_bitrate_bps,
                    show_cursor: changes.show_cursor,
                    max_size,
                })
            })?;
            Ok(Response::ok(&api::StreamResponse {
                max_size_applied: resize,
            }))
        }
        ("POST", "display") => {
            let body = object(app, request)?;
            let id = match body.get("displayId").and_then(Value::as_str) {
                Some(id) => id,
                None => text(&body, "displayID"),
            };
            if id.is_empty() {
                return Err(Error::bad_request("Missing displayId"));
            }
            let display = app
                .backend
                .displays()
                .into_iter()
                .find(|display| display.id == id)
                .ok_or_else(|| Error::not_found("Display not found"))?;
            let changes = Changes::parse(&body);
            entry.change(|session| {
                session.switch_display(DisplaySwitch {
                    display,
                    fps: changes.fps,
                    max_bitrate_bps: changes.max_bitrate_bps,
                    show_cursor: changes.show_cursor,
                })
            })?;
            Ok(Response::done())
        }
        _ => Err(Error::not_found("Not found")),
    }
}

fn stats(app: &App, entry: &Entry) -> Response {
    let mut stats = entry.session.stats();
    stats.network_path = network_path(app, entry);
    Response::ok(&stats)
}

/// How the tailnet reaches a session's viewer.
pub(super) fn network_path(app: &App, entry: &Entry) -> Option<String> {
    if entry.direct {
        return None;
    }
    lock(&app.network)
        .status
        .peers
        .iter()
        .find(|peer| peer.has_address(entry.owner))?
        .network_path()
}
