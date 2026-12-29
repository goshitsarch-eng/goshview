//! `/api/displays`.

use goshview_proto::api;
use serde_json::Value;

use super::{flag, json};
use crate::backend::{Error, VirtualDisplaySize};
use crate::http::{Request, Response};
use crate::server::App;

pub(super) fn displays(app: &App, request: &mut Request<'_>) -> Result<Response, Error> {
    let method = request.head.method.clone();
    let path = request.head.path.clone();
    let rest = path
        .strip_prefix("/api/displays")
        .and_then(|rest| rest.strip_prefix('/'));
    let is_virtual = |id: &str| {
        app.backend
            .displays()
            .iter()
            .any(|display| display.id == id && display.is_virtual)
    };
    match (method.as_str(), rest) {
        ("GET", None) => Ok(Response::ok(&api::DisplayList {
            displays: app.backend.displays(),
        })),
        ("POST", None | Some("virtual")) => {
            let size = virtual_size(&json(app, request)?)?;
            let display = app.backend.create_virtual_display(size)?;
            Ok(Response::ok(&display))
        }
        ("DELETE", Some(id)) => {
            if !is_virtual(id) {
                return Err(Error::not_found("Virtual display not found."));
            }
            app.backend.remove_virtual_display(id)?;
            Ok(Response::done())
        }
        (method, Some(rest)) => match (method, rest.split_once('/')) {
            ("GET", Some((id, "modes"))) => Ok(Response::ok(&app.backend.display_modes(id))),
            ("POST", Some((id, "mode"))) => {
                if !is_virtual(id) {
                    return Err(Error::unprocessable(
                        "Display mode changes are only supported on virtual displays.",
                    ));
                }
                let size = virtual_size(&json(app, request)?)?;
                let display = app.backend.set_display_mode(id, size)?;
                Ok(Response::ok(&display))
            }
            _ => Err(Error::not_found("Not found")),
        },
        _ => Err(Error::not_found("Not found")),
    }
}

/// A logical size and refresh rate, 1920x1080 at 60 where unsaid.
fn virtual_size(body: &Value) -> Result<VirtualDisplaySize, Error> {
    let number = |name, default: i64| {
        body.get(name)
            .and_then(Value::as_f64)
            .map_or(default, |n| n as i64)
    };
    let hi_dpi = flag(body, "hiDPI");
    let largest = if hi_dpi { 4096 } else { 8192 };
    let width = number("width", 1920);
    let height = number("height", 1080);
    if !(640..=largest).contains(&width) || !(480..=largest).contains(&height) {
        return Err(Error::bad_request("Invalid display dimensions"));
    }
    let refresh_rate = match number("refreshRate", 60) {
        rate if rate <= 0 => 60,
        rate => rate.clamp(24, 120) as u32,
    };
    let scale = if hi_dpi { 2 } else { 1 };
    let pixels = |logical: i64| (logical as u32 * scale).min(8192) & !1;
    Ok(VirtualDisplaySize {
        width: pixels(width),
        height: pixels(height),
        scale,
        refresh_rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn size(body: Value) -> Option<(u32, u32, u32, u32)> {
        virtual_size(&body)
            .ok()
            .map(|s| (s.width, s.height, s.scale, s.refresh_rate))
    }

    #[test]
    fn virtual_sizes() {
        assert_eq!(size(Value::Null), Some((1920, 1080, 1, 60)));
        assert_eq!(
            size(json!({"width": 1281, "height": 721, "refreshRate": 1000})),
            Some((1280, 720, 1, 120))
        );
        assert_eq!(
            size(json!({"width": 4096, "height": 4096, "hiDPI": true, "refreshRate": 1})),
            Some((8192, 8192, 2, 24))
        );
        assert_eq!(size(json!({"refreshRate": -1})), Some((1920, 1080, 1, 60)));
        for body in [
            json!({"width": 639}),
            json!({"height": 479}),
            json!({"width": 8193}),
            json!({"width": 4097, "hiDPI": true}),
            json!({"width": -1920}),
            json!({"width": 1e300}),
        ] {
            assert_eq!(size(body.clone()), None, "{body}");
        }
    }
}
