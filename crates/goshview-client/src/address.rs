//! What a person types to say which host they mean.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use goshview_proto::api;

use crate::Error;

/// How the host is reached, which decides how much is trusted on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Over a tailnet: Tailscale encrypts and identifies.
    Tailnet,
    /// Over a local network, admitted by the host's token.
    Lan,
    /// This computer.
    Loopback,
}

/// Where a host is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub https: bool,
    /// A name or an IP address, without brackets.
    pub host: String,
    pub port: u16,
    /// The direct network token, if the address carried one.
    pub token: Option<String>,
}

/// Whether `ip` is one Tailscale assigns.
pub(crate) fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => u32::from(ip) & 0xffc0_0000 == 0x6440_0000,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

impl Address {
    /// Understands what hosts print (`https://name.ts.net:7443` and
    /// `http://192.168.1.5:7444/t/TOKEN`) as well as a bare name or address.
    ///
    /// Without a scheme, a tailnet name or any other dotless name means HTTPS;
    /// an IP address or a `.local` name means the direct network's plain HTTP.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let bad = || Error::Address(text.trim().to_owned());
        let text = text.trim();
        let (scheme, rest) = match text.split_once("://") {
            Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
            None => (None, text),
        };
        let https = match scheme.as_deref() {
            Some("https") => Some(true),
            Some("http") => Some(false),
            None => None,
            Some(_) => return Err(bad()),
        };
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let token = match path {
            "" | "/" => None,
            _ => {
                let token = path
                    .strip_prefix("/t/")
                    .or_else(|| path.strip_prefix("/T/"))
                    .ok_or_else(bad)?
                    .trim_end_matches('/');
                Some(token.to_owned())
                    .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()))
                    .ok_or_else(bad)?
                    .into()
            }
        };

        let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
            let (host, after) = bracketed.split_once(']').ok_or_else(bad)?;
            host.parse::<Ipv6Addr>().map_err(|_| bad())?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':').ok_or_else(bad)?),
            };
            (host, port)
        } else if authority.parse::<Ipv6Addr>().is_ok() {
            (authority, None)
        } else {
            match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            }
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let named = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._:".contains(&b));
        if !named {
            return Err(bad());
        }
        let port = match port {
            Some(port) => Some(
                port.parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(bad)?,
            ),
            None => None,
        };

        let ip = host.parse::<IpAddr>().ok();
        let https = https.unwrap_or_else(|| match ip {
            Some(_) => false,
            None => !host.ends_with(".local"),
        });
        let port = port.unwrap_or(match (https, ip) {
            (true, _) => api::DEFAULT_HTTPS_PORT,
            (false, Some(ip)) if ip.is_loopback() => api::DEFAULT_PORT,
            (false, _) => api::DEFAULT_DIRECT_PORT,
        });
        Ok(Self {
            https,
            host,
            port,
            token,
        })
    }

    pub fn route(&self) -> Route {
        match self.host.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => Route::Loopback,
            Ok(ip) if is_tailscale(ip) => Route::Tailnet,
            Ok(_) => Route::Lan,
            Err(_) if self.host == "localhost" => Route::Loopback,
            Err(_) if self.host.ends_with(".local") => Route::Lan,
            Err(_) => Route::Tailnet,
        }
    }

    /// `scheme://host:port`, without the token.
    pub fn origin(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let host = &self.host;
        if host.contains(':') {
            format!("{scheme}://[{host}]:{}", self.port)
        } else {
            format!("{scheme}://{host}:{}", self.port)
        }
    }
}

impl Address {
    /// The `Origin` a browser would send: [`origin`](Self::origin) without the
    /// port its scheme implies. Hosts compare it to the letter.
    pub(crate) fn web_origin(&self) -> String {
        let mut origin = self.origin();
        let implied = if self.https { 443 } else { 80 };
        if self.port == implied {
            origin.truncate(origin.len() - format!(":{implied}").len());
        }
        origin
    }
}

impl Default for Address {
    fn default() -> Self {
        Self {
            https: false,
            host: Ipv4Addr::LOCALHOST.to_string(),
            port: api::DEFAULT_PORT,
            token: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> (String, Option<String>, Route) {
        let address = Address::parse(text).unwrap();
        (address.origin(), address.token.clone(), address.route())
    }

    #[test]
    fn what_hosts_print_and_what_people_type() {
        let token = || Some("AB12CD".to_owned());
        for (text, origin, token, route) in [
            (
                "https://desk.tail1234.ts.net:7443",
                "https://desk.tail1234.ts.net:7443",
                None,
                Route::Tailnet,
            ),
            (
                " Desk.Tail1234.ts.net. ",
                "https://desk.tail1234.ts.net:7443",
                None,
                Route::Tailnet,
            ),
            ("desk", "https://desk:7443", None, Route::Tailnet),
            (
                "http://192.168.1.5:7444/t/AB12CD",
                "http://192.168.1.5:7444",
                token(),
                Route::Lan,
            ),
            (
                "192.168.1.5/T/AB12CD/",
                "http://192.168.1.5:7444",
                token(),
                Route::Lan,
            ),
            ("desk.local", "http://desk.local:7444", None, Route::Lan),
            (
                "100.101.102.103",
                "http://100.101.102.103:7444",
                None,
                Route::Tailnet,
            ),
            ("127.0.0.1", "http://127.0.0.1:7442", None, Route::Loopback),
            (
                "localhost:9000",
                "https://localhost:9000",
                None,
                Route::Loopback,
            ),
            ("::1", "http://[::1]:7442", None, Route::Loopback),
            (
                "[fd7a:115c:a1e0::1]:80",
                "http://[fd7a:115c:a1e0::1]:80",
                None,
                Route::Tailnet,
            ),
        ] {
            assert_eq!(parsed(text), (origin.to_owned(), token, route), "{text}");
        }
    }

    #[test]
    fn nonsense_is_refused() {
        for text in [
            "",
            "ftp://desk",
            "desk:0",
            "desk:99999",
            "desk/other",
            "desk/t/",
            "desk/t/a b",
            "[::1",
            "[desk]",
            "user@desk",
            "de sk",
        ] {
            assert!(Address::parse(text).is_err(), "{text:?}");
        }
    }
}
