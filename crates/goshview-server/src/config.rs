//! How the server is set up.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use goshview_proto::api;

/// Size, concurrency and time limits. The defaults are TailRemote's, plus
/// overall deadlines it lacks.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Connections each listener serves at once; more are closed at once.
    pub max_connections: usize,
    /// Connections one address may hold on the direct network listener.
    pub max_connections_per_address: usize,
    /// The largest request body, uploads aside.
    pub max_body: usize,
    /// How long a new connection may take to send its first byte.
    pub idle: Duration,
    /// How long a kept-alive connection may wait for its next request.
    pub keep_alive: Duration,
    /// How long a request head may take from its first byte.
    pub head: Duration,
    /// How long a buffered request body may take.
    pub body: Duration,
    /// How long one read of a body may stall.
    pub read: Duration,
    /// How long one write may stall.
    pub write: Duration,
    /// How long a session may take to connect.
    pub session_connect: Duration,
    /// How long a disconnected session is kept.
    pub session_disconnect: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 64,
            max_connections_per_address: 16,
            max_body: 4 * 1024 * 1024,
            idle: Duration::from_secs(30),
            keep_alive: Duration::from_secs(15),
            head: Duration::from_secs(30),
            body: Duration::from_secs(60),
            read: Duration::from_secs(30),
            write: Duration::from_secs(30),
            session_connect: Duration::from_secs(30),
            session_disconnect: Duration::from_secs(5),
        }
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    /// The main listener's port, 0 for any free one. It binds 127.0.0.1,
    /// except in direct mode.
    pub port: u16,
    /// The port `tailscale serve` offers the host on.
    pub https_port: u16,
    /// No Tailscale: the main listener is the direct network listener, open to
    /// the local network and protected by the token.
    pub direct_mode: bool,
    /// Use this direct network token instead of the saved or a new one.
    pub direct_token: Option<String>,
    /// In direct mode, ask viewers on the local network for no token.
    pub direct_open: bool,
    /// Do not run `tailscale serve`; something else forwards to the host.
    pub no_serve: bool,
    /// Take offers from programs on the host itself.
    pub allow_local_offer: bool,
    /// Where settings and the local key are kept.
    pub settings_dir: PathBuf,
    /// The host's name, else its Tailscale name, else the machine's.
    pub hostname: Option<String>,
    /// `desktop` or `laptop`, else detected.
    pub device_type: Option<String>,
    /// What the direct network listener binds.
    pub direct_bind: Ipv4Addr,
    /// The direct network port when none is saved, 0 for any free one.
    pub direct_default_port: u16,
    pub limits: Limits,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: api::DEFAULT_PORT,
            https_port: api::DEFAULT_HTTPS_PORT,
            direct_mode: false,
            direct_token: None,
            no_serve: false,
            allow_local_offer: false,
            settings_dir: crate::settings::default_dir(),
            hostname: None,
            device_type: None,
            direct_bind: Ipv4Addr::UNSPECIFIED,
            direct_open: false,
            direct_default_port: api::DEFAULT_DIRECT_PORT,
            limits: Limits::default(),
        }
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerConfig")
            .field("port", &self.port)
            .field("https_port", &self.https_port)
            .field("direct_mode", &self.direct_mode)
            .field("no_serve", &self.no_serve)
            .field("allow_local_offer", &self.allow_local_offer)
            .field("settings_dir", &self.settings_dir)
            .finish_non_exhaustive()
    }
}
