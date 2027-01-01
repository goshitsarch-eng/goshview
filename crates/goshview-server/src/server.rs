//! The server: its state, how it starts and stops, the Tailscale side, the
//! direct network listener and the once a second housekeeping.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use goshview_proto::api;

use crate::backend::{Backend, CloseReason, Error};
use crate::config::ServerConfig;
use crate::http::Listener;
use crate::pacer::Pacer;
use crate::password::Guard;
use crate::peers::{Https, PeerTransport, Peers};
use crate::ratelimit::RateLimiter;
use crate::routes::{Front, Unlocking};
use crate::sessions::Sessions;
use crate::settings::{self, Settings};
use crate::tailscale::{self, Tailscale};
use crate::wol::{Lan, SystemLan};
use crate::{lock, token};

const TICK: Duration = Duration::from_secs(1);
/// How often a Tailscale problem is looked at again.
const RECOVER: Duration = Duration::from_secs(4);
/// How often Tailscale is asked when all is well.
const RECHECK: Duration = Duration::from_secs(30);
/// How long stopping waits for requests in progress.
const DRAIN: Duration = Duration::from_secs(2);

/// What the server reaches outside of itself, apart from the [`Backend`].
pub struct Services {
    pub tailscale: Arc<dyn Tailscale>,
    pub peers: Arc<dyn PeerTransport>,
    pub lan: Arc<dyn Lan>,
}

impl Services {
    /// The installed Tailscale and HTTPS to other hosts.
    pub fn system() -> Self {
        Self {
            tailscale: Arc::new(tailscale::Cli::system()),
            peers: Arc::new(Https),
            lan: Arc::new(SystemLan),
        }
    }
}

/// The Tailscale side, as last seen.
#[derive(Default)]
pub(crate) struct Network {
    pub status: tailscale::Status,
    /// Where viewers reach the host.
    pub url: String,
    /// `tailscale serve` is forwarding to us.
    serving: bool,
    /// It did at some point, so it is turned off when the server stops.
    served: bool,
}

pub(crate) struct Direct {
    pub token: String,
    pub port: u16,
    pub listener: Option<Listener>,
    pub error: Option<String>,
    /// Viewers on the local network need no token.
    pub open: bool,
}

/// A change asked of the direct network listener.
pub(crate) struct DirectChange {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub rotate: bool,
    pub open: Option<bool>,
}

pub(crate) struct App {
    pub config: ServerConfig,
    pub backend: Arc<dyn Backend>,
    pub tailscale: Arc<dyn Tailscale>,
    pub transport: Arc<dyn PeerTransport>,
    pub lan: Arc<dyn Lan>,
    pub settings: Settings,
    /// The main listener's port.
    pub port: u16,
    /// Empty in direct mode.
    pub local_key: String,
    pub device_id: Option<String>,
    pub device_type: String,
    name: Mutex<String>,
    pub network: Mutex<Network>,
    main: Mutex<Option<Listener>>,
    pub direct: Mutex<Direct>,
    /// Counts the times direct network access was withdrawn.
    pub direct_generation: AtomicU64,
    pub direct_listening: AtomicBool,
    /// Serializes changes to the direct network listener.
    direct_control: Mutex<()>,
    pub sessions: Sessions,
    pub limiter: RateLimiter,
    /// `None` asks viewers for no password.
    pub password: Mutex<Option<Guard>>,
    /// Apart from the token's limiter, which knowing the token relaxes.
    pub password_limiter: RateLimiter,
    pub peers: Peers,
    pub unlock: Unlocking,
    pub pacer: Arc<Pacer>,
    pub stopping: AtomicBool,
    /// Held by the thread that is telling the backend about activity.
    reporting: Mutex<()>,
    activity_changed: AtomicBool,
    tick: (Mutex<()>, Condvar),
}

impl App {
    pub fn name(&self) -> String {
        lock(&self.name).clone()
    }

    /// `https://<authority>` and the authority, if the tailnet has a name for
    /// this host.
    pub fn tailnet_address(&self, status: &tailscale::Status) -> Option<(String, String)> {
        if status.dns_name.is_empty() {
            return None;
        }
        let authority = match self.config.https_port {
            443 => status.dns_name.clone(),
            port => format!("{}:{port}", status.dns_name),
        };
        Some((format!("https://{authority}"), authority))
    }

    /// Where viewers reach the host.
    pub fn url(&self) -> String {
        if self.config.direct_mode {
            let (token, open) = {
                let direct = lock(&self.direct);
                (direct.token.clone(), direct.open)
            };
            let token = (!open).then_some(token.as_str());
            return share_url(self.config.direct_bind, self.port, token);
        }
        lock(&self.network).url.clone()
    }

    fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Asks Tailscale how things are and has it serve the host. Without
    /// `force` only if something was wrong. True if something still is.
    fn refresh_network(&self, force: bool) -> bool {
        if self.config.direct_mode || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        let (serving, ready, previous_error) = {
            let network = lock(&self.network);
            let status = &network.status;
            let ready = status.running
                && !status.dns_name.is_empty()
                && (self.config.no_serve || network.serving)
                && status.error.is_empty();
            (network.serving, ready, status.error.clone())
        };
        if ready && !force {
            return false;
        }
        let mut status = self.tailscale.status();
        if status.running && status.dns_name.is_empty() && status.error.is_empty() {
            status.error = "Tailscale MagicDNS URL unavailable".to_owned();
        }
        if self.config.hostname.is_none() && !status.hostname.is_empty() {
            *lock(&self.name) = status.hostname.clone();
        }
        let address = self.tailnet_address(&status).filter(|_| status.running);
        let mut now_serving = serving && address.is_some();
        let mut url = self.local_url();
        let mut wrong = address.is_none();
        if let Some((https, _)) = address {
            url = https;
            if !self.config.no_serve && !serving {
                match self.tailscale.serve(self.port, self.config.https_port) {
                    Ok(()) => now_serving = true,
                    Err(message) => {
                        let message = tailscale::one_line(&message);
                        let message = match message.is_empty() {
                            true => "tailscale serve failed".to_owned(),
                            false => message,
                        };
                        if message != previous_error {
                            eprintln!(
                                "[tailscale] serve failed (falling back to local URL): {message}"
                            );
                        }
                        status.error = message;
                        url = self.local_url();
                        wrong = true;
                    }
                }
            }
        }
        if self.stopping.load(Ordering::SeqCst) {
            if now_serving && !serving {
                self.tailscale.serve_off(self.config.https_port);
            }
            return false;
        }
        let mut network = lock(&self.network);
        network.status = status;
        network.url = url;
        network.serving = now_serving;
        network.served |= now_serving;
        wrong
    }

    fn start_direct(self: &Arc<Self>, port: u16) -> io::Result<Listener> {
        let bind = SocketAddr::from((self.config.direct_bind, port));
        let listener = TcpListener::bind(bind)?;
        Listener::start(
            listener,
            self.config.limits,
            Some(self.config.limits.max_connections_per_address),
            Arc::new(Front {
                app: self.clone(),
                direct_listener: true,
            }),
        )
    }

    /// The direct network listener as programs on the host see it.
    pub fn direct_status(&self) -> api::DirectStatus {
        let direct = lock(&self.direct);
        let main = self.config.direct_mode;
        api::DirectStatus {
            enabled: main || direct.listener.is_some(),
            port: if main { self.port } else { direct.port },
            token: direct.token.clone(),
            open: direct.open,
            error: direct.error.clone(),
        }
    }

    /// Turns the direct network listener on or off, moves it or replaces its
    /// token. `current` is the connection asking, which outlives the change.
    pub fn change_direct(
        self: &Arc<Self>,
        change: DirectChange,
        current: Option<u64>,
    ) -> Result<api::DirectStatus, Error> {
        let _control = lock(&self.direct_control);
        if self.stopping.load(Ordering::SeqCst) {
            return Err(Error::new(503, "Host shutting down"));
        }
        let main = self.config.direct_mode;
        let (was_enabled, previous_port, mut token, was_open) = {
            let direct = lock(&self.direct);
            (
                direct.listener.is_some(),
                direct.port,
                direct.token.clone(),
                direct.open,
            )
        };
        let open = change.open.unwrap_or(was_open);
        if change.rotate {
            token = token::generate()
                .map_err(|_| Error::internal("Failed to generate Direct Network token."))?;
        }
        let mut port = change.port.unwrap_or(previous_port);
        let port_changed = port != previous_port;
        let enabled = main || change.enabled.unwrap_or(was_enabled);
        let mut started = None;
        if !main && enabled && (!was_enabled || port_changed) {
            match self.start_direct(port) {
                Ok(listener) => {
                    port = listener.port();
                    started = Some(listener);
                }
                Err(_) => {
                    let message = format!("Failed to bind Direct Network port {port}.");
                    lock(&self.direct).error = Some(message.clone());
                    return Err(Error::internal(message));
                }
            }
        }
        if !main {
            self.settings
                .save_direct(enabled, port, &token, open)
                .map_err(|_| Error::internal("Failed to persist Direct Network settings."))?;
        }
        // Those who came in without a token go when one is needed again.
        let revoke =
            change.rotate || port_changed || change.enabled == Some(false) || was_open && !open;
        let replaced = {
            let mut direct = lock(&self.direct);
            direct.token = token;
            direct.open = open;
            if revoke {
                self.direct_generation.fetch_add(1, Ordering::SeqCst);
            }
            if main {
                None
            } else {
                direct.port = port;
                direct.error = None;
                let replaced = match started {
                    Some(listener) => direct.listener.replace(listener),
                    None if !enabled => direct.listener.take(),
                    None => None,
                };
                self.direct_listening
                    .store(direct.listener.is_some(), Ordering::SeqCst);
                replaced
            }
        };
        if revoke {
            self.limiter.clear();
            self.sessions
                .close_where(CloseReason::Revoked, |session| session.direct);
            // Uploads and the like must not outlast the access.
            if main {
                if let Some(listener) = lock(&self.main).as_ref() {
                    listener.disconnect(current);
                }
            } else if let Some(listener) = lock(&self.direct).listener.as_ref() {
                listener.disconnect(current);
            }
        }
        if let Some(mut listener) = replaced {
            listener.close(current);
        }
        self.report_activity();
        Ok(self.direct_status())
    }

    /// Tells the backend how busy we are. One thread tells it at a time, so
    /// what it hears last is current, and nobody waits for anybody.
    pub fn report_activity(&self) {
        self.activity_changed.store(true, Ordering::SeqCst);
        while self.activity_changed.load(Ordering::SeqCst) {
            let _turn = match self.reporting.try_lock() {
                Ok(turn) => turn,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                // Whoever has the turn will see the flag.
                Err(TryLockError::WouldBlock) => return,
            };
            while self.activity_changed.swap(false, Ordering::SeqCst) {
                let activity = self.sessions.activity();
                if !activity.connected {
                    // No video to make room for.
                    self.pacer.reset();
                }
                self.backend.activity(activity);
            }
        }
    }

    /// Takes up a password set, changed or removed while running. One that
    /// cannot be read leaves things as they were.
    fn refresh_password(&self) {
        let Ok(hash) = self.settings.password_hash() else {
            return;
        };
        let mut password = lock(&self.password);
        if password.as_ref().map(|guard| &guard.hash) == hash.as_ref() {
            return;
        }
        let Ok(guard) = hash.map(Guard::new).transpose() else {
            return;
        };
        let demanded = guard.is_some();
        *password = guard;
        drop(password);
        if demanded {
            // Whoever is connected has not given it.
            self.password_limiter.clear();
            self.sessions.close_where(CloseReason::Revoked, |_| true);
            if let Some(listener) = lock(&self.main).as_ref() {
                listener.disconnect(None);
            }
            if let Some(listener) = lock(&self.direct).listener.as_ref() {
                listener.disconnect(None);
            }
        }
    }

    /// Closes the sessions that are over. See [`Sessions::reap`].
    pub fn reap(&self) {
        if self.sessions.reap(&self.config.limits) {
            self.report_activity();
        }
    }

    fn keep_house(self: &Arc<Self>, mut wrong: bool) {
        let mut checked = Instant::now();
        let mut asleep = lock(&self.tick.0);
        while !self.stopping.load(Ordering::SeqCst) {
            asleep = self
                .tick
                .1
                .wait_timeout(asleep, TICK)
                .map(|(asleep, _)| asleep)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            self.refresh_password();
            self.sessions.reap(&self.config.limits);
            self.report_activity();
            let periodic = checked.elapsed() >= RECHECK;
            if periodic || (wrong && checked.elapsed() >= RECOVER) {
                checked = Instant::now();
                wrong = self.refresh_network(periodic);
            }
        }
    }
}

/// The address to type or paste into a viewer for the direct network. An open
/// host has no token in it.
fn share_url(bind: Ipv4Addr, port: u16, token: Option<&str>) -> String {
    // A listener bound to one address is reachable at no other.
    let address = if bind.is_unspecified() {
        lan_addresses()
            .first()
            .copied()
            .unwrap_or(Ipv4Addr::LOCALHOST)
    } else {
        bind
    };
    direct_url(address, port, token)
}

fn direct_url(address: Ipv4Addr, port: u16, token: Option<&str>) -> String {
    match token {
        Some(token) => format!("http://{address}:{port}/t/{token}"),
        None => format!("http://{address}:{port}"),
    }
}

/// The addresses a viewer on the local network could type, best first.
pub fn direct_urls(port: u16, token: Option<&str>) -> Vec<String> {
    let mut addresses = lan_addresses();
    // Tunnels and containers after the local network.
    addresses.sort_by_key(|address| !address.is_private());
    if addresses.is_empty() {
        addresses.push(Ipv4Addr::LOCALHOST);
    }
    addresses
        .into_iter()
        .map(|address| direct_url(address, port, token))
        .collect()
}

/// The IPv4 addresses of the interfaces that are up, loopback aside.
pub(crate) fn lan_addresses() -> Vec<Ipv4Addr> {
    let mut addresses = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let IpAddr::V4(address) = interface.ip()
            && !interface.is_loopback()
            && interface.is_oper_up()
            && !addresses.contains(&address)
        {
            addresses.push(address);
        }
    }
    addresses
}

fn machine_name() -> Option<String> {
    #[cfg(unix)]
    let name = rustix::system::uname().nodename().to_str().ok()?.to_owned();
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").ok()?;
    Some(name).filter(|name| !name.is_empty())
}

/// `laptop` if the system has a battery of its own, else `desktop`.
fn device_type(power_supplies: &std::path::Path) -> &'static str {
    let Ok(supplies) = std::fs::read_dir(power_supplies) else {
        return "desktop";
    };
    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let battery = supplies.flatten().any(|supply| {
        supply.file_name().to_string_lossy().starts_with("BAT")
            // Mice and headsets have batteries too, of "Device" scope.
            || read(supply.path().join("type")).starts_with("Battery")
                && !read(supply.path().join("scope")).starts_with("Device")
    });
    if battery { "laptop" } else { "desktop" }
}

/// A running server. Dropping it stops it.
pub struct Server {
    app: Arc<App>,
    keeper: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts with the installed Tailscale.
    pub fn start(config: ServerConfig, backend: Arc<dyn Backend>) -> io::Result<Self> {
        Self::start_with(config, backend, Services::system())
    }

    pub fn start_with(
        config: ServerConfig,
        backend: Arc<dyn Backend>,
        services: Services,
    ) -> io::Result<Self> {
        if config
            .direct_token
            .as_deref()
            .is_some_and(|token| !token::is_usable(token))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the direct network token must be 1 to 63 visible ASCII characters \
                 without spaces, quotes, backslashes, commas or semicolons",
            ));
        }
        let direct_mode = config.direct_mode;
        let settings = Settings::new(&config.settings_dir);
        // Refusing to start beats sharing without the password asked for.
        let password = settings
            .password_hash()
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot read the password file: {error}"),
                )
            })?
            .map(Guard::new)
            .transpose()?;
        let status = if direct_mode {
            tailscale::Status::default()
        } else {
            services.tailscale.status()
        };

        // The direct network: as saved, else on only where there is no
        // Tailscale.
        let saved = if direct_mode {
            settings::DirectSettings::default()
        } else {
            settings.direct()
        };
        let want_direct = !direct_mode && saved.enabled.unwrap_or(!status.installed);
        let direct_port = saved
            .port
            .filter(|&port| settings::valid_direct_port(port.into(), config.port).is_some())
            .unwrap_or(config.direct_default_port);
        let configured = config.direct_token.clone().or(saved.token.clone());
        let generated = configured.is_none();
        let direct_token = match configured {
            Some(token) => token,
            None => token::generate()?,
        };
        // Direct mode takes it from the command line alone.
        let direct_open = match direct_mode {
            true => config.direct_open,
            false => saved.open.unwrap_or(false),
        };

        let bind = match direct_mode {
            true => config.direct_bind,
            false => Ipv4Addr::LOCALHOST,
        };
        let main = TcpListener::bind((bind, config.port))?;
        let port = main.local_addr()?.port();

        let local_key = match direct_mode {
            true => String::new(),
            false => token::random_hex::<32>()?,
        };
        // What programs on the host prove themselves with, and where they find
        // us. Direct mode takes no orders from them and writes nothing.
        if !direct_mode
            && let Err(error) = settings
                .write_local_key(&local_key)
                .and_then(|()| settings.write_local_port(port))
        {
            eprintln!("[settings] cannot write the local key: {error}");
        }
        let device_id = match direct_mode {
            true => None,
            false => settings.device_id().ok(),
        };
        let name = config
            .hostname
            .clone()
            .or_else(machine_name)
            .unwrap_or_else(|| format!("{}-host", std::env::consts::OS));
        let device_type = config
            .device_type
            .clone()
            .unwrap_or_else(|| device_type("/sys/class/power_supply".as_ref()).to_owned());

        let app = Arc::new(App {
            backend,
            tailscale: services.tailscale,
            transport: services.peers,
            lan: services.lan,
            settings,
            port,
            local_key,
            device_id,
            device_type,
            name: Mutex::new(name),
            network: Mutex::default(),
            main: Mutex::new(None),
            direct: Mutex::new(Direct {
                token: direct_token,
                port: direct_port,
                listener: None,
                error: None,
                open: direct_open,
            }),
            direct_generation: AtomicU64::new(0),
            direct_listening: AtomicBool::new(false),
            direct_control: Mutex::new(()),
            sessions: Sessions::default(),
            limiter: RateLimiter::default(),
            password: Mutex::new(password),
            password_limiter: RateLimiter::default(),
            peers: Peers::default(),
            unlock: Unlocking::default(),
            stopping: AtomicBool::new(false),
            reporting: Mutex::new(()),
            pacer: Arc::new(Pacer::new()),
            activity_changed: AtomicBool::new(false),
            tick: (Mutex::new(()), Condvar::new()),
            config,
        });
        // Dropped on any failure below, which undoes what was done.
        let mut server = Self {
            app: app.clone(),
            keeper: None,
        };

        // Tailscale is set up before the first request is taken.
        lock(&app.network).url = app.local_url();
        let wrong = app.refresh_network(true);

        *lock(&app.main) = Some(Listener::start(
            main,
            app.config.limits,
            None,
            Arc::new(Front {
                app: app.clone(),
                direct_listener: false,
            }),
        )?);

        if want_direct {
            let started = app.start_direct(direct_port);
            let mut direct = lock(&app.direct);
            match started {
                Ok(listener) => {
                    direct.port = listener.port();
                    direct.listener = Some(listener);
                    app.direct_listening.store(true, Ordering::SeqCst);
                    if generated {
                        let saved =
                            app.settings
                                .save_direct(true, direct.port, &direct.token, direct.open);
                        if let Err(error) = saved {
                            eprintln!("[settings] cannot save the direct network token: {error}");
                        }
                    }
                }
                Err(_) => {
                    direct.error =
                        Some(format!("Failed to bind Direct Network port {direct_port}."));
                }
            }
        }

        let keeper = app.clone();
        server.keeper = Some(
            thread::Builder::new()
                .name("housekeeping".to_owned())
                .spawn(move || keeper.keep_house(wrong))?,
        );
        Ok(server)
    }

    /// Whether viewers are asked for a password.
    pub fn has_password(&self) -> bool {
        lock(&self.app.password).is_some()
    }

    /// The main listener's port.
    pub fn port(&self) -> u16 {
        self.app.port
    }

    /// A handle for other threads, which may outlive the server.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle(Arc::downgrade(&self.app))
    }

    /// Where viewers reach the host.
    pub fn url(&self) -> String {
        self.app.url()
    }

    /// Stops listening, closes the sessions and turns `tailscale serve` off.
    pub fn stop(self) {}

    fn shut_down(&mut self) {
        let app = &self.app;
        app.stopping.store(true, Ordering::SeqCst);
        app.peers.stop();
        {
            let _asleep = lock(&app.tick.0);
            app.tick.1.notify_all();
        }
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
        let main = lock(&app.main).take();
        let direct = {
            let _control = lock(&app.direct_control);
            app.direct_listening.store(false, Ordering::SeqCst);
            lock(&app.direct).listener.take()
        };
        let mut listeners: Vec<_> = main.into_iter().chain(direct).collect();
        for listener in &mut listeners {
            listener.close(None);
        }
        app.sessions.stop();
        for listener in &listeners {
            listener.wait(DRAIN);
        }
        if !app.local_key.is_empty() {
            app.settings.remove_local_key(&app.local_key);
        }
        let served = lock(&app.network).served;
        if served {
            app.tailscale.serve_off(app.config.https_port);
        }
        app.report_activity();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// Controls a running [`Server`] from elsewhere, such as the [`Backend`]'s own
/// threads. Does nothing once the server is gone.
#[derive(Clone)]
pub struct ServerHandle(Weak<App>);

impl ServerHandle {
    // A request thread can still own the app after its listener closes.
    // The handle stops working at shutdown, independent of the last Arc.
    fn running(&self) -> Option<Arc<App>> {
        self.0
            .upgrade()
            .filter(|app| !app.stopping.load(Ordering::SeqCst))
    }

    /// Closes every session and refuses the offers being negotiated, for
    /// instance with [`CloseReason::Locked`] when the screen locks.
    pub fn close_sessions(&self, reason: CloseReason) {
        if let Some(app) = self.running() {
            app.sessions.close_all(reason);
            app.report_activity();
        }
    }

    /// Slows file transfers so that video keeps its room. Call it when the
    /// network makes a session lower its bitrate, by 5% or more. The limit
    /// eases by itself and is lifted when no session is connected.
    pub fn note_congestion(&self) {
        if let Some(app) = self.running() {
            app.pacer.congest();
        }
    }

    pub fn session_count(&self) -> usize {
        self.running().map_or(0, |app| app.sessions.all().len())
    }

    /// Where viewers reach the host.
    pub fn url(&self) -> Option<String> {
        self.running().map(|app| app.url())
    }

    /// Why Tailscale access does not work, or empty.
    pub fn network_error(&self) -> String {
        self.running()
            .map_or_else(String::new, |app| lock(&app.network).status.error.clone())
    }

    /// The direct network listener, token included.
    pub fn direct(&self) -> Option<api::DirectStatus> {
        self.running().map(|app| app.direct_status())
    }

    pub fn set_direct(&self, request: api::DirectRequest) -> Result<api::DirectStatus, Error> {
        let app = self
            .running()
            .ok_or_else(|| Error::new(503, "Host shutting down"))?;
        let port = request
            .port
            .map(|port| crate::routes::direct_port(port.into(), app.port))
            .transpose()?;
        let change = DirectChange {
            enabled: request.enabled,
            port,
            rotate: request.rotate_token,
            open: request.open,
        };
        app.change_direct(change, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_laptops_by_their_battery() {
        let dir = std::env::temp_dir().join(format!(
            "goshview-power-{}",
            token::random_hex::<8>().unwrap()
        ));
        let supply = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            for (file, text) in files {
                std::fs::write(dir.join(name).join(file), text).unwrap();
            }
        };
        assert_eq!(device_type(&dir), "desktop");
        supply("AC", &[("type", "Mains\n")]);
        supply("mouse", &[("type", "Battery\n"), ("scope", "Device\n")]);
        assert_eq!(device_type(&dir), "desktop");
        supply("macsmc-battery", &[("type", "Battery\n")]);
        assert_eq!(device_type(&dir), "laptop");
        std::fs::remove_dir_all(dir.join("macsmc-battery")).unwrap();
        supply("BAT0", &[]);
        assert_eq!(device_type(&dir), "laptop");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
