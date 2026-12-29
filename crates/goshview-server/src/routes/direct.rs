//! `POST /api/direct`: for programs on the host, and for viewers that already
//! hold the token. Only the host's own programs may open it to everyone.

use std::sync::Arc;

use serde_json::Value;

use super::{flag, json};
use crate::access::Caller;
use crate::backend::Error;
use crate::http::{Request, Response};
use crate::server::{App, DirectChange};
use crate::settings::{valid_direct_port, whole};

const BAD_PORT: &str = "Port must be between 1024 and 65535 (excluding 7443 and 17581).";

pub(crate) fn direct_port(port: u64, host_port: u16) -> Result<u16, Error> {
    valid_direct_port(port, host_port).ok_or_else(|| Error::bad_request(BAD_PORT))
}

pub(super) fn change(
    app: &Arc<App>,
    caller: Caller,
    request: &mut Request<'_>,
) -> Result<Response, Error> {
    if !caller.local && !caller.direct || caller.tokenless {
        return Err(Error::forbidden("Local access required."));
    }
    let body = json(app, request)?;
    if !caller.local && body.get("open").is_some() {
        return Err(Error::forbidden("Local access required."));
    }
    let port = body
        .get("port")
        .map(|port| match whole(port) {
            Some(port) => direct_port(port, app.port),
            None => Err(Error::bad_request(BAD_PORT)),
        })
        .transpose()?;
    let change = DirectChange {
        // Anything but `true` turns it off.
        enabled: body.get("enabled").map(|on| on == &Value::Bool(true)),
        port,
        rotate: flag(&body, "rotate") || flag(&body, "rotateToken"),
        open: body.get("open").and_then(Value::as_bool),
    };
    let status = app.change_direct(change, Some(request.connection))?;
    Ok(Response::ok(&status))
}
