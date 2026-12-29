//! From an admitted request to what answers it.

mod direct;
mod displays;
mod files;
mod offer;
mod session;
mod status;
mod unlock;
mod wake;

pub(crate) use direct::direct_port;
pub(crate) use unlock::Unlocking;

use std::sync::Arc;

use serde_json::Value;

use crate::access::{self, Caller};
use crate::backend::Error;
use crate::http::{BodyError, Handler, Request, Response};
use crate::server::App;

/// Takes a listener's requests.
pub(crate) struct Front {
    pub app: Arc<App>,
    pub direct_listener: bool,
}

impl Handler for Front {
    fn handle(&self, request: &mut Request<'_>) -> Response {
        let app = &self.app;
        let direct = self.direct_listener || app.config.direct_mode;
        let mut caller = match access::admit(app, direct, &request.head, request.peer) {
            Ok(caller) => caller,
            Err(response) => return response,
        };
        if direct {
            if request.head.method == "POST" && request.head.path == "/api/auth" {
                return access::sign_in(app, caller, request);
            }
            if let Err(response) = access::check_cookie(app, &mut caller, &request.head) {
                return response;
            }
        }
        if request.head.method == "POST" && request.head.path == "/api/password" {
            return access::sign_in_password(app, caller, request);
        }
        if let Err(response) = access::check_password(app, caller, &request.head) {
            return response;
        }
        route(app, caller, request).unwrap_or_else(Response::from)
    }
}

fn route(app: &Arc<App>, caller: Caller, request: &mut Request<'_>) -> Result<Response, Error> {
    let method = request.head.method.clone();
    let path = request.head.path.clone();
    match (method.as_str(), path.as_str()) {
        // Typing at the lock screen takes more than being nearby.
        ("POST", "/api/unlock") if caller.tokenless => {
            Err(Error::forbidden("The token is needed for that."))
        }
        ("POST", "/api/unlock") => Ok(unlock::unlock(app, request)),
        ("GET", "/api/device") => Ok(status::device(app, caller)),
        ("GET", "/api/status") => Ok(status::status(app, caller)),
        ("GET", "/api/peers") => status::peers(app, caller, request),
        ("POST", "/api/direct") => direct::change(app, caller, request),
        ("POST", "/api/wake") => wake::wake(app, caller, request),
        ("GET" | "POST", "/api/control-state") => Ok(session::control_state(app, caller, &method)),
        ("POST", "/api/offer") => offer::offer(app, caller, request),
        ("GET" | "POST", "/api/drop-target") => files::drop_target(app, request),
        ("GET" | "POST", "/api/clipboard") => files::clipboard(app, request),
        ("POST", "/api/files/upload") => files::upload(app, request),
        ("GET", "/api/files/download") => files::download(app, request),
        _ => {
            if let Some(rest) = path.strip_prefix("/api/sessions/") {
                session::session(app, caller, request, rest)
            } else if path == "/api/displays" || path.starts_with("/api/displays/") {
                displays::displays(app, request)
            } else if path.starts_with("/api/") {
                Err(Error::not_found("Endpoint not implemented"))
            } else {
                Err(Error::not_found("Not found"))
            }
        }
    }
}

pub(crate) fn body_error(error: BodyError) -> Response {
    match error {
        BodyError::TooLarge => Response::error(413, "Payload too large"),
        BodyError::Invalid => Response::error(400, "Invalid request body"),
    }
}

/// The body as JSON, `null` if it is none.
fn json(app: &App, request: &mut Request<'_>) -> Result<Value, Error> {
    match request.body.read_all(app.config.limits.max_body) {
        Ok(body) => Ok(serde_json::from_slice(&body).unwrap_or(Value::Null)),
        Err(BodyError::TooLarge) => Err(Error::new(413, "Payload too large")),
        Err(BodyError::Invalid) => Err(Error::bad_request("Invalid request body")),
    }
}

/// The body as a JSON object.
fn object(app: &App, request: &mut Request<'_>) -> Result<Value, Error> {
    Some(json(app, request)?)
        .filter(Value::is_object)
        .ok_or_else(|| Error::bad_request("Invalid JSON body"))
}

/// A string field, empty if there is none.
fn text<'a>(body: &'a Value, name: &str) -> &'a str {
    body.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// A field that is `true`.
fn flag(body: &Value, name: &str) -> bool {
    body.get(name).and_then(Value::as_bool).unwrap_or(false)
}
