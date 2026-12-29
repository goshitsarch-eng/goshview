//! `POST /api/wake`.

use goshview_proto::api::WakeRequest;

use super::object;
use crate::access::Caller;
use crate::backend::Error;
use crate::http::{Request, Response};
use crate::server::App;
use crate::wol::Waker;

pub(super) fn wake(
    app: &App,
    caller: Caller,
    request: &mut Request<'_>,
) -> Result<Response, Error> {
    if caller.direct {
        return Err(Error::forbidden("Tailnet access required."));
    }
    let body: WakeRequest = serde_json::from_value(object(app, request)?)
        .map_err(|_| Error::bad_request("Invalid JSON body"))?;
    let waker = Waker {
        settings: &app.settings,
        lan: app.lan.as_ref(),
        tailscale: app.tailscale.as_ref(),
        transport: app.transport.as_ref(),
        name: app.name(),
    };
    waker
        .wake(&body, caller.local)
        .map(|response| Response::ok(&response))
}
