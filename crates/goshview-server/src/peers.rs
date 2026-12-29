//! Finding the other hosts of the tailnet: each desktop peer that is online is
//! asked for `/api/device`, and the answers are cached.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use goshview_proto::api;

use crate::tailscale::Node;
use crate::wol::Remembered;
use crate::{lock, settings};

const PROBES_AT_ONCE: usize = 16;
const PROBE_TIMEOUT: Duration = Duration::from_millis(2200);
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const MOST_PEERS: usize = 64;
/// A list this old is collected again.
const STALE: Duration = Duration::from_secs(5);
/// How long a request waits for the first list.
const PATIENCE: Duration = Duration::from_millis(500);
const LARGEST_ANSWER: u64 = 64 * 1024;

/// A request to another host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRequest {
    /// Always `https`.
    pub url: String,
    pub post: bool,
    /// The `Origin` header, for a `post`.
    pub origin: Option<String>,
    /// JSON, sent with a `post`. Empty for none.
    pub body: Vec<u8>,
    pub timeout: Duration,
    pub connect_timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// How the server asks other hosts. [`Https`] is the real one.
pub trait PeerTransport: Send + Sync {
    /// `None` if no complete answer came.
    fn request(&self, request: &PeerRequest) -> Option<PeerResponse>;
}

/// HTTPS with the system's TLS library and roots, without proxies or
/// redirects.
pub struct Https;

impl PeerTransport for Https {
    fn request(&self, request: &PeerRequest) -> Option<PeerResponse> {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(request.timeout))
            .timeout_connect(Some(request.connect_timeout))
            .build()
            .into();
        let result = if request.post {
            let mut post = agent.post(&request.url);
            if let Some(origin) = &request.origin {
                post = post.header("Origin", origin);
            }
            if request.body.is_empty() {
                post.send_empty()
            } else {
                post.header("Content-Type", "application/json")
                    .send(&request.body[..])
            }
        } else {
            agent.get(&request.url).call()
        };
        let mut response = result.ok()?;
        let body = response
            .body_mut()
            .with_config()
            .limit(LARGEST_ANSWER)
            .read_to_vec()
            .ok()?;
        Some(PeerResponse {
            status: response.status().as_u16(),
            body,
        })
    }
}

#[derive(Default)]
struct Cache {
    rows: Vec<api::Peer>,
    /// When the last sweep finished.
    refreshed: Option<Instant>,
    sweeping: bool,
}

#[derive(Default)]
struct Shared {
    cache: Mutex<Cache>,
    changed: Condvar,
    stopped: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Peers(Arc<Shared>);

impl Peers {
    /// The list, and whether it is one a whole sweep made. Starts a sweep of
    /// `nodes` if there is no list, it is stale or `refresh` asks. `remember`
    /// is told what the hosts found can be woken by.
    pub fn list(
        &self,
        refresh: bool,
        nodes: impl FnOnce() -> Vec<Node>,
        transport: &Arc<dyn PeerTransport>,
        remember: impl FnOnce(Vec<Remembered>) + Send + 'static,
    ) -> (Vec<api::Peer>, bool) {
        let shared = &self.0;
        let mut cache = lock(&shared.cache);
        let stale = cache.refreshed.is_none_or(|at| at.elapsed() >= STALE);
        if !shared.stopped.load(Ordering::SeqCst) && !cache.sweeping && (stale || refresh) {
            let (nodes, transport, sweeping) = (nodes(), transport.clone(), shared.clone());
            // Left to finish by itself: a stopping server does not wait.
            cache.sweeping = thread::Builder::new()
                .name("peers".to_owned())
                .spawn(move || {
                    let (rows, seen): (Vec<_>, Vec<_>) =
                        sweep(&nodes, transport.as_ref(), &sweeping.stopped)
                            .into_iter()
                            .unzip();
                    remember(seen.into_iter().flatten().collect());
                    let mut cache = lock(&sweeping.cache);
                    cache.rows = rows;
                    cache.refreshed = Some(Instant::now());
                    cache.sweeping = false;
                    sweeping.changed.notify_all();
                })
                .is_ok();
        }
        let until = Instant::now() + PATIENCE;
        while cache.refreshed.is_none() && cache.sweeping && !shared.stopped.load(Ordering::SeqCst)
        {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            cache = shared
                .changed
                .wait_timeout(cache, left)
                .map(|(cache, _)| cache)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
        (cache.rows.clone(), cache.refreshed.is_some())
    }

    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        // Under the lock, so a waiter cannot miss it.
        let _cache = lock(&self.0.cache);
        self.0.changed.notify_all();
    }
}

/// A host found, and what it can be woken by.
type Found = (api::Peer, Option<Remembered>);

pub(crate) fn sweep(
    nodes: &[Node],
    transport: &dyn PeerTransport,
    stopped: &AtomicBool,
) -> Vec<Found> {
    let candidates: Vec<(&Node, String)> = nodes
        .iter()
        .filter(|node| {
            node.online && !node.mullvad_exit_node && (node.os.is_empty() || node.is_desktop())
        })
        .filter_map(|node| Some((node, address(node)?)))
        .collect();
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..candidates.len().min(PROBES_AT_ONCE) {
            scope.spawn(|| {
                while !stopped.load(Ordering::SeqCst) {
                    let Some((node, url)) = candidates.get(next.fetch_add(1, Ordering::Relaxed))
                    else {
                        break;
                    };
                    if let Some(peer) = probe(node, url, transport) {
                        lock(&found).push(peer);
                    }
                }
            });
        }
    });
    let mut rows = found.into_inner().unwrap_or_else(|e| e.into_inner());
    rows.sort_by_cached_key(|(peer, _): &Found| (peer.name.to_lowercase(), peer.id.clone()));
    rows.truncate(MOST_PEERS);
    rows
}

/// Where a peer's host would be, by name if it has one.
pub(crate) fn address(node: &Node) -> Option<String> {
    if node.dns_name.is_empty() {
        origin(&node.ipv4?.to_string())
    } else {
        origin(&node.dns_name)
    }
}

/// The origin of the host of that name, if it is nothing that could turn a URL
/// into another one.
pub(crate) fn origin(host: &str) -> Option<String> {
    let plain = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    plain.then(|| format!("https://{host}:{}", api::DEFAULT_HTTPS_PORT))
}

fn probe(node: &Node, url: &str, transport: &dyn PeerTransport) -> Option<Found> {
    let start = Instant::now();
    let response = transport.request(&PeerRequest {
        url: format!("{url}/api/device"),
        post: false,
        origin: None,
        body: Vec::new(),
        timeout: PROBE_TIMEOUT,
        connect_timeout: PROBE_CONNECT_TIMEOUT,
    })?;
    let latency = start.elapsed();
    if response.status != 200 {
        return None;
    }
    let device: serde_json::Value = serde_json::from_slice(&response.body).ok()?;
    let text = |key| {
        device
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    if text("service") != api::SERVICE_NAME {
        return None;
    }
    let device_type = match text("deviceType") {
        "laptop" => "laptop",
        _ => "desktop",
    };
    let lan =
        serde_json::from_value(device.get("lan").cloned().unwrap_or_default()).unwrap_or_default();
    let peer = api::Peer {
        id: node.id.clone(),
        device_id: Some(text("deviceId").to_owned()).filter(|id| settings::is_device_id(id)),
        name: display_name(text("name"), &node.dns_name, &node.hostname),
        dns: node.dns_name.clone(),
        os: node.os.clone(),
        url: url.to_owned(),
        device_type: device_type.to_owned(),
        available: true,
        can_wake: false,
        viewing: device
            .get("viewing")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        latency_ms: u32::try_from(latency.as_millis()).ok(),
        network_path: node.network_path(),
        // Tailscale uses year 1 for never.
        last_seen: Some(node.last_seen.clone())
            .filter(|seen| !seen.is_empty() && !seen.starts_with("0001-")),
    };
    let host = Remembered {
        id: peer.id.clone(),
        device_id: peer.device_id.clone(),
        dns: peer.dns.clone(),
        name: peer.name.clone(),
        device_type: peer.device_type.clone(),
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        lan,
    }
    .usable();
    let can_wake = host.is_some();
    Some((api::Peer { can_wake, ..peer }, host))
}

/// Tailscale's `SanitizeHostname`: what a machine's name becomes in MagicDNS.
fn sanitize_hostname(name: &str) -> String {
    let mut name = name;
    for suffix in [".local", ".localdomain", ".lan"] {
        name = name.strip_suffix(suffix).unwrap_or(name);
    }
    let bytes = &name.as_bytes()[..name.len().min(63)];
    let start = bytes.iter().position(u8::is_ascii_alphanumeric);
    let end = bytes.iter().rposition(u8::is_ascii_alphanumeric);
    let (Some(start), Some(end)) = (start, end) else {
        return String::new();
    };
    let bytes = &bytes[start..=end];
    bytes
        .iter()
        .filter_map(|&b| match b {
            b' ' | b'.' | b'@' | b'_' | b'-' => Some('-'),
            b if b.is_ascii_alphanumeric() => Some(char::from(b.to_ascii_lowercase())),
            _ => None,
        })
        .collect()
}

/// The name to show for a peer: what it calls itself, unless the tailnet
/// renamed the machine, in which case the MagicDNS label.
pub(crate) fn display_name(own: &str, dns_name: &str, tailscale_name: &str) -> String {
    let usable = |name: &str| !name.chars().any(char::is_control) && !name.trim().is_empty();
    let own = if usable(own) { own } else { "" };
    let fallback = if usable(tailscale_name) {
        tailscale_name
    } else {
        ""
    };
    let candidate = if own.is_empty() { fallback } else { own };
    let label = dns_name
        .trim()
        .trim_matches('.')
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if label.is_empty() {
        let name = if candidate.is_empty() {
            dns_name
        } else {
            candidate
        };
        return name.to_owned();
    }
    // Several machines of one name get -1, -2 and so on.
    let is_label_of = |name: &str| {
        let sanitized = sanitize_hostname(name);
        !sanitized.is_empty()
            && label.strip_prefix(&sanitized).is_some_and(|rest| {
                rest.is_empty()
                    || rest.strip_prefix('-').is_some_and(|number| {
                        !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
                    })
            })
    };
    if !candidate.is_empty() && (is_label_of(candidate) || is_label_of(fallback)) {
        candidate.to_owned()
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_like_tailscale() {
        for (name, expected) in [
            ("Johns MacBook.local", "johns-macbook"),
            ("  _Desk_Top!_  ", "desk-top"),
            ("a.localdomain", "a"),
            ("x.lan", "x"),
            ("...", ""),
            ("é-PC", "pc"),
        ] {
            assert_eq!(sanitize_hostname(name), expected, "{name:?}");
        }
        assert_eq!(sanitize_hostname(&"a".repeat(80)).len(), 63);
    }

    #[test]
    fn names_peers() {
        let dns = "johns-macbook-1.tail.ts.net";
        assert_eq!(display_name("Johns MacBook", dns, "x"), "Johns MacBook");
        assert_eq!(display_name("", dns, "Johns MacBook"), "Johns MacBook");
        assert_eq!(display_name("Johns MacBook", "den.tail.ts.net", "x"), "den");
        assert_eq!(display_name("Nick", "den.tail.ts.net", "den"), "Nick");
        assert_eq!(display_name("a\u{1b}b", "den.tail.ts.net", ""), "den");
        assert_eq!(display_name("Desk", "", ""), "Desk");
        assert_eq!(display_name("", "", ""), "");
    }

    #[test]
    fn urls_cannot_be_redirected_by_a_peer_name() {
        let node = |dns: &str| Node {
            dns_name: dns.to_owned(),
            ..Node::default()
        };
        assert_eq!(
            address(&node("a.ts.net")).as_deref(),
            Some("https://a.ts.net:7443")
        );
        assert_eq!(address(&node("evil.example/x?")), None);
        assert_eq!(address(&node("user@evil.example")), None);
        assert_eq!(address(&node("")), None);
    }
}
