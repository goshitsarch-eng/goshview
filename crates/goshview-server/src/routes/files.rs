//! The clipboard, drop targets and file transfer.

use std::io::Read;

use goshview_proto::api::{self, upload_header};
use serde_json::Value;

use super::{flag, json, object, text};
use crate::backend::{ClipboardWrite, Error, PasteAt, TrackedWindow, Upload};
use crate::http::{Head, Request, Response, percent_decode};
use crate::pacer::Paced;
use crate::server::App;

const DOWNLOAD_TOKEN_DIGITS: usize = 64;

pub(super) fn drop_target(app: &App, request: &mut Request<'_>) -> Result<Response, Error> {
    let (x, y, display) = if request.head.method == "GET" {
        let number = |name| request.head.query_param(name)?.parse::<f64>().ok();
        let display = request.head.query_param("display").unwrap_or_default();
        (number("x"), number("y"), display)
    } else {
        let body = json(app, request)?;
        let number = |name| body.get(name).and_then(Value::as_f64);
        (number("x"), number("y"), text(&body, "display").to_owned())
    };
    let (Some(x), Some(y)) = (x.filter(|x| x.is_finite()), y.filter(|y| y.is_finite())) else {
        return Err(Error::bad_request("Supply finite x and y coordinates."));
    };
    let display = Some(display.as_str()).filter(|display| !display.is_empty());
    Ok(Response::ok(&app.backend.drop_target(x, y, display)?))
}

pub(super) fn clipboard(app: &App, request: &mut Request<'_>) -> Result<Response, Error> {
    if request.head.method == "GET" {
        let text = app.backend.clipboard_text()?;
        let files = app.backend.clipboard_files();
        return Ok(Response::ok(&api::ClipboardText { text, files }));
    }
    let write = clipboard_write(&object(app, request)?)?;
    Ok(Response::ok(&app.backend.set_clipboard(write)?))
}

fn clipboard_write(body: &Value) -> Result<ClipboardWrite, Error> {
    let string = |name| body.get(name).and_then(Value::as_str);
    if let Some(html) = string("html") {
        return Ok(ClipboardWrite::Html {
            html: html.to_owned(),
            text: text(body, "text").to_owned(),
        });
    }
    if let Some(text) = string("text") {
        return Ok(ClipboardWrite::Text(text.to_owned()));
    }
    let Some(files) = body.get("files").and_then(Value::as_array) else {
        return Err(Error::bad_request(
            "Expected clipboard text, html, or files",
        ));
    };
    let paths: Vec<String> = files
        .iter()
        .filter_map(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    if paths.is_empty() {
        return Err(Error::bad_request("No valid files found."));
    }
    let number = |name| body.get(name).and_then(Value::as_f64);
    let integer = |name, default| {
        body.get(name)
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(default)
    };
    let paste = match (number("x"), number("y")) {
        (Some(x), Some(y)) if flag(body, "paste") => Some(PasteAt {
            x,
            y,
            display: Some(text(body, "display").to_owned()).filter(|d| !d.is_empty()),
            window: Some(text(body, "windowId"))
                .filter(|id| !id.is_empty())
                .map(|id| TrackedWindow {
                    id: id.to_owned(),
                    rel_x: integer("relX", -1),
                    rel_y: integer("relY", -1),
                    width: integer("winW", 0),
                    height: integer("winH", 0),
                }),
            interacted: flag(body, "interacted"),
        }),
        _ => None,
    };
    Ok(ClipboardWrite::Files { paths, paste })
}

fn upload_request(head: &Head) -> Result<Upload, Error> {
    let invalid = || Error::bad_request("Invalid upload header");
    let decoded = |name| -> Result<Option<String>, Error> {
        head.header(name)
            .map(|value| {
                percent_decode(value)
                    .filter(|value| !value.chars().any(char::is_control))
                    .ok_or_else(invalid)
            })
            .transpose()
    };
    let destination = head
        .header(upload_header::DESTINATION)
        .unwrap_or_default()
        .to_ascii_lowercase();
    Ok(Upload {
        filename: decoded(upload_header::FILENAME)?
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "file".to_owned()),
        relative_path: decoded(upload_header::RELATIVE_PATH)?,
        transfer_id: decoded(upload_header::TRANSFER_ID)?,
        destination: ["desktop", "clipboard", "folder"]
            .into_iter()
            .find(|known| *known == destination)
            .unwrap_or("downloads"),
        destination_path: decoded(upload_header::DESTINATION_PATH)?,
        directory: head
            .header(upload_header::ENTRY_TYPE)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("directory")),
    })
}

/// Downloads from this size on make room for video, as every upload does.
const PACED_DOWNLOAD: u64 = 256 * 1024;

/// The one request whose body has no size limit: it goes to the backend as it
/// arrives.
pub(super) fn upload(app: &App, request: &mut Request<'_>) -> Result<Response, Error> {
    let upload = upload_request(&request.head)?;
    request.body.unhurried();
    let mut body = Paced {
        inner: &mut request.body,
        pacer: app.pacer.clone(),
    };
    let result = app.backend.upload(upload, &mut body)?;
    if !request.body.is_finished() {
        return Err(Error::internal("File upload failed"));
    }
    Ok(Response::ok(&result))
}

pub(super) fn download(app: &App, request: &mut Request<'_>) -> Result<Response, Error> {
    let token = request
        .head
        .query_param("token")
        .filter(|token| {
            token.len() == DOWNLOAD_TOKEN_DIGITS
                && token
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| Error::not_found("File is no longer available."))?;
    let file = app.backend.download(&token)?;
    let reader: Box<dyn Read + Send> = match file.size < PACED_DOWNLOAD {
        true => file.reader,
        false => Box::new(Paced {
            inner: file.reader,
            pacer: app.pacer.clone(),
        }),
    };
    Ok(
        Response::stream("application/octet-stream", reader, file.size)
            .header("Content-Disposition", attachment(&file.name))
            .header("X-Frame-Options", "DENY"),
    )
}

/// `Content-Disposition` for a file name of any characters.
fn attachment(name: &str) -> String {
    let plain: String = name
        .bytes()
        .map(|b| match b {
            b'"' | b'\\' => '_',
            b' '..=b'~' => char::from(b),
            _ => '_',
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_names_cannot_escape() {
        assert_eq!(
            attachment("a \"b\"\\\r\né.txt"),
            "attachment; filename=\"a _b______.txt\"; \
             filename*=UTF-8''a%20%22b%22%5C%0D%0A%C3%A9.txt"
        );
    }
}
