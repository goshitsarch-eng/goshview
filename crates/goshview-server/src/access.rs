//! Who may ask what. Everything here happens before a request's body is read.
//!
//! A request is one of three kinds:
//!
//! - **Direct**: on the direct network listener (or any request in direct
//!   mode). Plain HTTP from the local network; the token is the only proof.
//! - **Local**: on the loopback listener, addressed to `127.0.0.1:<port>`, not
//!   forwarded, and carrying the key only the user can read.
//! - **Tailnet**: everything else on the loopback listener. It must come from
//!   the Tailscale daemon, name this host's MagicDNS name and be forwarded for
//!   a tailnet address.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Instant;

use goshview_proto::api;

use crate::http::{Head, Request, Response};
use crate::lock;
use crate::ratelimit::{Attempt, RetryAfter};
use crate::server::App;
use crate::token;

/// A request that may go on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Caller {
    pub local: bool,
    pub direct: bool,
    /// Whose sessions the request may touch: the forwarded tailnet address, or
    /// the peer's.
    pub address: IpAddr,
    /// The direct network access that admitted a direct request.
    pub generation: u64,
}

/// Turns away requests that are not from anyone, and state changes from web
/// pages of other origins.
pub(crate) fn admit(
    app: &App,
    direct: bool,
    head: &Head,
    peer: SocketAddr,
) -> Result<Caller, Response> {
    if head.header("Tailscale-Funnel-Request").is_some() {
        return Err(Response::error(403, "Private connection required."));
    }
    let host = head
        .header("Host")
        .filter(|host| !host.is_empty())
        .ok_or_else(|| Response::error(403, "Host header required."))?;

    let loopback = peer.ip().to_canonical().is_loopback();
    let local_origin = format!("127.0.0.1:{}", app.port);
    let local = !direct
        && loopback
        && head.header("X-Forwarded-For").is_none()
        && host == local_origin
        && head
            .header(api::LOCAL_KEY_HEADER)
            .is_some_and(|key| token::secret_eq(key, &app.local_key));

    let mut address = peer.ip();
    let origin = if direct {
        format!("http://{host}")
    } else if local {
        format!("http://{local_origin}")
    } else {
        // The proxy appends the address it forwards for, so only the last one
        // is its word.
        let forwarded = head
            .headers("X-Forwarded-For")
            .last()
            .and_then(|value| value.rsplit(',').next())
            .and_then(|value| value.trim().parse::<IpAddr>().ok());
        address = forwarded
            .filter(|_| loopback && app.tailscale.is_serve_connection(peer, app.port))
            .ok_or_else(|| Response::error(403, "Private connection required."))?;
        let tailnet = app.tailnet_address(&lock(&app.network).status);
        match tailnet {
            Some((url, authority)) if host == authority && is_tailnet(address) => url,
            _ => return Err(Response::error(403, "Unknown host.")),
        }
    };

    if matches!(head.method.as_str(), "POST" | "DELETE" | "PUT" | "PATCH")
        && head
            .headers("Origin")
            .any(|sent| !sent.is_empty() && !sent.eq_ignore_ascii_case(&origin))
    {
        return Err(Response::error(403, "Open this action from TailRemote."));
    }

    Ok(Caller {
        local,
        direct,
        address,
        generation: app.direct_generation.load(Ordering::SeqCst),
    })
}

/// Tailscale's address ranges.
fn is_tailnet(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => u32::from(address) & 0xffc0_0000 == 0x6440_0000,
        IpAddr::V6(address) => address.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

fn limited(wait: RetryAfter) -> Response {
    Response::auth_required(429, "Too many failed attempts. Try again in a minute.")
        .header("Retry-After", wait.to_string())
}

fn without_cookie(response: Response) -> Response {
    let cookie = format!(
        "{}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
        api::AUTH_COOKIE
    );
    response.header("Set-Cookie", cookie)
}

/// The token check of a direct request: its cookie, which every `/api/` request
/// needs.
pub(crate) fn check_cookie(app: &App, caller: &mut Caller, head: &Head) -> Result<(), Response> {
    let mut known = false;
    let mut stale = false;
    if let Some(cookie) = head.cookie(api::AUTH_COOKIE) {
        let verify = || {
            // The token and its generation are read together.
            let direct = lock(&app.direct);
            caller.generation = app.direct_generation.load(Ordering::SeqCst);
            token::secret_eq(cookie, &direct.token)
        };
        match app
            .limiter
            .attempt(caller.address, Instant::now(), false, verify)
        {
            Attempt::Accepted => known = true,
            Attempt::Limited(wait) => return Err(limited(wait)),
            Attempt::Rejected(Some(wait)) => return Err(without_cookie(limited(wait))),
            Attempt::Rejected(None) => stale = true,
        }
    }
    if known || !head.path.starts_with("/api/") {
        return Ok(());
    }
    let response = Response::auth_required(401, "Authentication required.");
    Err(if stale {
        without_cookie(response)
    } else {
        response
    })
}

/// `POST /api/auth`: exchanges a typed token for the cookie.
pub(crate) fn sign_in(app: &App, caller: Caller, request: &mut Request<'_>) -> Response {
    if let Some(wait) = app.limiter.retry_after(caller.address, Instant::now()) {
        return limited(wait);
    }
    // Far more than any token needs, and no more, for someone unknown.
    let body = match request.body.read_all(4096) {
        Ok(body) => body,
        Err(error) => return crate::routes::body_error(error),
    };
    let candidate = serde_json::from_slice::<api::AuthRequest>(&body)
        .map(|request| request.token)
        .unwrap_or_default();
    let mut expected = String::new();
    let verify = || {
        expected.clone_from(&lock(&app.direct).token);
        token::matches(&candidate, &expected)
    };
    match app
        .limiter
        .attempt(caller.address, Instant::now(), true, verify)
    {
        Attempt::Accepted => Response::done().header(
            "Set-Cookie",
            format!(
                "{}={expected}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000",
                api::AUTH_COOKIE
            ),
        ),
        Attempt::Limited(wait) => limited(wait),
        Attempt::Rejected(_) => Response::auth_required(401, "Invalid access token."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailnet_ranges() {
        for address in [
            "100.64.0.0",
            "100.127.255.255",
            "fd7a:115c:a1e0::1",
            "fd7a:115c:a1e0:ab12::7",
        ] {
            assert!(is_tailnet(address.parse().unwrap()), "{address}");
        }
        for address in [
            "100.63.255.255",
            "100.128.0.0",
            "192.168.1.2",
            "127.0.0.1",
            "::1",
            "fd7a:115c:a1e1::1",
            "::ffff:100.64.0.1",
        ] {
            assert!(!is_tailnet(address.parse().unwrap()), "{address}");
        }
    }
}
