//! Writing responses.

use std::fmt::Write as _;
use std::io::{self, Read, Write};

use goshview_proto::api;
use serde::Serialize;

use crate::backend::Error;

const JSON: &str = "application/json; charset=utf-8";

enum Payload {
    Bytes(Vec<u8>),
    Stream(Box<dyn Read + Send>, u64),
}

pub(crate) struct Response {
    pub status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Payload,
}

impl Response {
    pub fn json(status: u16, value: &impl Serialize) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Self {
                status,
                content_type: JSON,
                headers: vec![("Cache-Control", "no-store".to_owned())],
                body: Payload::Bytes(body),
            },
            // Only a non-finite number from a backend can get here.
            Err(_) => Self::error(500, "Could not encode the response."),
        }
    }

    pub fn ok(value: &impl Serialize) -> Self {
        Self::json(200, value)
    }

    /// `200 {}`
    pub fn done() -> Self {
        Self::ok(&api::Empty {})
    }

    fn failure(status: u16, message: &str, code: Option<&str>, auth_required: bool) -> Self {
        let body = api::ErrorBody {
            error: message.to_owned(),
            code: code.map(str::to_owned),
            auth_required,
        };
        Self::json(status, &body)
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self::failure(status, message, None, false)
    }

    /// An error that the direct network token would lift.
    pub fn auth_required(status: u16, message: &str) -> Self {
        Self::failure(status, message, None, true)
    }

    pub fn stream(content_type: &'static str, reader: Box<dyn Read + Send>, length: u64) -> Self {
        Self {
            status: 200,
            content_type,
            headers: Vec::new(),
            body: Payload::Stream(reader, length),
        }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub(super) fn write(
        self,
        out: &mut impl Write,
        head_only: bool,
        keep_alive: bool,
    ) -> io::Result<()> {
        let length = match &self.body {
            Payload::Bytes(bytes) => bytes.len() as u64,
            Payload::Stream(_, length) => *length,
        };
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        let mut header = |name: &str, value: &str| {
            // Nothing may smuggle a header of its own in.
            let value = value.replace(['\r', '\n', '\0'], " ");
            let _ = write!(head, "{name}: {value}\r\n");
        };
        header("Content-Type", self.content_type);
        header("Content-Length", &length.to_string());
        header("X-Content-Type-Options", "nosniff");
        header(
            "Connection",
            if keep_alive { "keep-alive" } else { "close" },
        );
        for (name, value) in &self.headers {
            header(name, value);
        }
        head.push_str("\r\n");
        let mut head = head.into_bytes();
        match self.body {
            Payload::Bytes(body) => {
                if !head_only {
                    head.extend_from_slice(&body);
                }
                out.write_all(&head)
            }
            Payload::Stream(reader, length) => {
                out.write_all(&head)?;
                if !head_only && io::copy(&mut reader.take(length), out)? < length {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(())
            }
        }
    }
}

impl From<Error> for Response {
    fn from(error: Error) -> Self {
        let status = if (400..600).contains(&error.status) {
            error.status
        } else {
            500
        };
        Self::failure(status, &error.message, error.code, false)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}
