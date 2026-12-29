//! Who may ask what. Everything here happens before a request's body is read.
//!
//! A request is one of three kinds:
//!
//! - **Direct**: on the direct network listener (or any request in direct
//!   mode). Plain HTTP from the local network; the token is the only proof,
//!   unless the host was opened to everyone [`nearby`].
//! - **Local**: on the loopback listener, addressed to `127.0.0.1:<port>`, not
//!   forwarded, and carrying the key only the user can read.
//! - **Tailnet**: everything else on the loopback listener. It must come from
//!   the Tailscale daemon, name this host's MagicDNS name and be forwarded for
//!   a tailnet address.
//!
//! A host with a password asks Direct and Tailnet requests for it as well.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Instant;

use goshview_proto::api;

use crate::backend::Error;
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
    /// Admitted for being nearby alone, to a host that asks for no token.
    pub tokenless: bool,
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
        tokenless: false,
    })
}

/// Whether a request is from the local network and names this host in a way no
/// web page elsewhere can point at it: by an address, as `localhost` or by a
/// `.local` name. Without a token, that is what keeps a page on the internet
/// from driving this computer through a browser here.
fn nearby(peer: IpAddr, host: &str) -> bool {
    let local = |ip: Ipv4Addr| ip.is_private() || ip.is_loopback() || ip.is_link_local();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    let named = name.parse::<Ipv4Addr>().is_ok_and(local)
        || name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".local");
    // The listener is IPv4's. Tailscale's addresses are not local ones: carriers
    // hand the same range to strangers.
    named && matches!(peer.to_canonical(), IpAddr::V4(peer) if local(peer))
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
    if head
        .header("Host")
        .is_some_and(|host| nearby(caller.address, host))
    {
        // Openness and its generation are read together.
        let direct = lock(&app.direct);
        if direct.open {
            caller.generation = app.direct_generation.load(Ordering::SeqCst);
            caller.tokenless = true;
            return Ok(());
        }
    }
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

fn password_refusal(status: u16, message: &str, code: &'static str) -> Response {
    Response::from(Error::new(status, message).with_code(code))
}

fn password_limited(wait: RetryAfter) -> Response {
    password_refusal(
        429,
        "Too many wrong passwords. Try again in a minute.",
        api::error_code::PASSWORD_LIMITED,
    )
    .header("Retry-After", wait.to_string())
}

/// The password check of a request from anywhere but the host itself. The
/// device probe, by which viewers find hosts, needs none. Nor does a tailnet
/// caller asking to have a neighbour woken: hosts ask that of each other and
/// have no way to give a password.
pub(crate) fn check_password(app: &App, caller: Caller, head: &Head) -> Result<(), Response> {
    let open = head.path == "/api/device" || (head.path == "/api/wake" && !caller.direct);
    if caller.local || open || !head.path.starts_with("/api/") {
        return Ok(());
    }
    let password = lock(&app.password);
    let known = password.as_ref().is_none_or(|guard| {
        head.cookie(api::PASSWORD_COOKIE)
            .is_some_and(|cookie| token::secret_eq(cookie, &guard.key))
    });
    known.then_some(()).ok_or_else(|| {
        password_refusal(
            401,
            "This host needs a password.",
            api::error_code::PASSWORD_REQUIRED,
        )
    })
}

/// `POST /api/password`: exchanges the password for the cookie.
pub(crate) fn sign_in_password(app: &App, caller: Caller, request: &mut Request<'_>) -> Response {
    let limiter = &app.password_limiter;
    if let Some(wait) = limiter.retry_after(caller.address, Instant::now()) {
        return password_limited(wait);
    }
    let body = match request.body.read_all(4096) {
        Ok(body) => body,
        Err(error) => return crate::routes::body_error(error),
    };
    let candidate = serde_json::from_slice::<api::PasswordRequest>(&body)
        .map(|request| request.password)
        .unwrap_or_default();
    let Some(guard) = lock(&app.password).clone() else {
        return Response::done();
    };
    // The limiter's lock makes attempts take turns, so that many at once cost
    // no more memory than one.
    match limiter.attempt(caller.address, Instant::now(), true, || {
        guard.verify(&candidate)
    }) {
        Attempt::Accepted => Response::done().header(
            "Set-Cookie",
            format!(
                "{}={}; HttpOnly; SameSite=Strict; Path=/",
                api::PASSWORD_COOKIE,
                guard.key
            ),
        ),
        Attempt::Limited(wait) | Attempt::Rejected(Some(wait)) => password_limited(wait),
        Attempt::Rejected(None) => {
            password_refusal(401, "Wrong password.", api::error_code::PASSWORD_INCORRECT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_nearby() {
        for (peer, host) in [
            ("192.168.1.9", "192.168.1.5:7444"),
            ("10.0.0.9", "10.0.0.5"),
            ("172.20.1.1", "172.20.1.2:8000"),
            ("169.254.3.4", "169.254.3.5:7444"),
            ("127.0.0.1", "localhost:7444"),
            ("192.168.1.9", "Desk.local:7444"),
            ("::ffff:192.168.1.9", "192.168.1.5:7444"),
        ] {
            assert!(nearby(peer.parse().unwrap(), host), "{peer} {host}");
        }
        for (peer, host) in [
            // Strangers, carriers' and Tailscale's addresses among them.
            ("203.0.113.9", "192.168.1.5:7444"),
            ("100.64.0.9", "192.168.1.5:7444"),
            ("172.32.0.1", "192.168.1.5:7444"),
            ("fe80::1", "192.168.1.5:7444"),
            // Names that a page elsewhere can point here, and public addresses.
            ("192.168.1.9", "evil.example:7444"),
            ("192.168.1.9", "192.168.1.5.evil.example"),
            ("192.168.1.9", "desk:7444"),
            ("192.168.1.9", "evil.local.example"),
            ("192.168.1.9", "203.0.113.5:7444"),
            ("192.168.1.9", ""),
        ] {
            assert!(!nearby(peer.parse().unwrap(), host), "{peer} {host}");
        }
    }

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
