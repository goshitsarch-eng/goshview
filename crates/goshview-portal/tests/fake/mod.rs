//! A stand-in for xdg-desktop-portal on a private bus of its own, which
//! records what is asked of it. It hands out connections to the private
//! PipeWire of `tools/headless.sh` and to [`eis`].

pub mod eis;
pub mod screen;

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use zbus::connection::Builder;
use zbus::message::Header;
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant, interface};

const PATH: &str = "/org/freedesktop/portal/desktop";

pub fn require_headless() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "run this through tools/headless.sh: it uses the session's PipeWire"
    );
}

pub fn runtime() -> PathBuf {
    require_headless();
    PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"))
}

/// What happened, in order.
#[derive(Clone, Default)]
pub struct Log(Arc<(Mutex<Vec<String>>, Condvar)>);

impl Log {
    pub fn push(&self, line: impl Into<String>) {
        self.0.0.lock().unwrap().push(line.into());
        self.0.1.notify_all();
    }

    /// Waits for a line, then takes everything up to and including it.
    #[track_caller]
    pub fn take_until(&self, wanted: &str) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(5);
        let mut lines = self.0.0.lock().unwrap();
        loop {
            if let Some(at) = lines.iter().position(|line| line == wanted) {
                return lines.drain(..=at).collect();
            }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {wanted:?} in {lines:#?}");
            lines = self.0.1.wait_timeout(lines, left).unwrap().0;
        }
    }

    /// Everything not yet taken.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.0.lock().unwrap())
    }
}

/// A bus of the test's own.
pub struct PrivateBus {
    daemon: Child,
    pub address: String,
}

impl PrivateBus {
    pub fn start(name: &str) -> Self {
        let config = runtime().join(format!("{name}-bus.conf"));
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                 <auth>EXTERNAL</auth><policy context=\"default\">\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                runtime().display()
            ),
        )
        .unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg("--nofork")
            .arg("--print-address=1")
            .arg(format!("--config-file={}", config.display()))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            daemon,
            address: address.trim().to_owned(),
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A shared stream: PipeWire node, mapping id, position and size.
pub type Stream = (u32, String, (i32, i32), (i32, i32));

/// How the fake portal behaves.
#[derive(Default)]
pub struct Behaviour {
    /// The RemoteDesktop interface's version; `None` for a portal without it.
    pub remote: Option<u32>,
    pub cursor_modes: u32,
    /// The response codes of the coming `Start` calls; 0 once used up.
    pub start_codes: VecDeque<u32>,
    /// Leave `Start` unanswered, as a dialog nobody touches.
    pub hold_start: bool,
    /// Given back by the next `Start` that succeeds.
    pub restore_token: Option<String>,
    pub streams: Vec<Stream>,
    pub devices: eis::Devices,
}

type Shared = Arc<Mutex<Behaviour>>;

#[derive(Clone)]
struct Fake {
    behaviour: Shared,
    log: Log,
    /// The path of the last session made.
    session: Arc<Mutex<String>>,
}

type Options = HashMap<String, OwnedVariant>;

fn text(options: &Options, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|value| value.downcast_ref::<&str>().ok())
        .map(str::to_owned)
}

fn number(options: &Options, key: &str) -> Option<u32> {
    options
        .get(key)
        .and_then(|value| value.downcast_ref::<u32>().ok())
}

fn sender(header: &Header<'_>) -> String {
    header.sender().unwrap().to_string()
}

fn in_path(sender: &str) -> String {
    sender.trim_start_matches(':').replace('.', "_")
}

struct Request(Log);

#[interface(name = "org.freedesktop.portal.Request")]
impl Request {
    fn close(&self) {
        self.0.push("Request.Close");
    }
}

struct Session(Log);

#[interface(name = "org.freedesktop.portal.Session")]
impl Session {
    fn close(&self) {
        self.0.push("Session.Close");
    }
}

impl Fake {
    /// Answers a request: its path now, its `Response` signal shortly after.
    async fn respond(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        options: &Options,
        response: Option<(u32, Vec<(&'static str, Variant<'static>)>)>,
    ) -> OwnedObjectPath {
        let sender = sender(header);
        let token = text(options, "handle_token").expect("a handle_token");
        let path = format!("{PATH}/request/{}/{token}", in_path(&sender));
        connection
            .object_server()
            .at(path.as_str(), Request(self.log.clone()))
            .await
            .unwrap();
        if let Some((code, results)) = response {
            let (connection, path) = (connection.clone(), path.clone());
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(5));
                let results: HashMap<&str, Variant<'_>> = results.into_iter().collect();
                zbus::block_on(connection.emit_signal(
                    Some(sender.as_str()),
                    path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(code, results),
                ))
                .unwrap();
            });
        }
        ObjectPath::try_from(path).unwrap().into()
    }

    async fn create(
        &self,
        interface: &str,
        connection: &Connection,
        header: &Header<'_>,
        options: Options,
    ) -> OwnedObjectPath {
        let token = text(&options, "session_handle_token").expect("a session token");
        let path = format!("{PATH}/session/{}/{token}", in_path(&sender(header)));
        connection
            .object_server()
            .at(path.as_str(), Session(self.log.clone()))
            .await
            .unwrap();
        path.clone_into(&mut self.session.lock().unwrap());
        self.log.push(format!("{interface}.CreateSession"));
        let results = vec![("session_handle", Variant::from(path))];
        self.respond(connection, header, &options, Some((0, results)))
            .await
    }

    async fn start(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        options: Options,
    ) -> OwnedObjectPath {
        let response = {
            let mut behaviour = self.behaviour.lock().unwrap();
            let code = behaviour.start_codes.pop_front().unwrap_or(0);
            let mut results = Vec::new();
            if code == 0 {
                let streams: Vec<(u32, HashMap<String, Variant<'static>>)> = behaviour
                    .streams
                    .iter()
                    .map(|(node, mapping, position, size)| {
                        let mut properties = HashMap::from([
                            ("position".to_owned(), Variant::new(*position)),
                            ("size".to_owned(), Variant::new(*size)),
                        ]);
                        if !mapping.is_empty() {
                            properties
                                .insert("mapping_id".to_owned(), Variant::from(mapping.clone()));
                        }
                        (*node, properties)
                    })
                    .collect();
                results.push(("streams", Variant::new(streams)));
                if let Some(token) = behaviour.restore_token.take() {
                    results.push(("restore_token", Variant::from(token)));
                }
            }
            (!behaviour.hold_start).then_some((code, results))
        };
        self.log.push("Start");
        self.respond(connection, header, &options, response).await
    }
}

struct ScreenCast(Fake);

#[interface(name = "org.freedesktop.portal.ScreenCast")]
impl ScreenCast {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        5
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        self.0.behaviour.lock().unwrap().cursor_modes
    }

    async fn create_session(
        &self,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0
            .create("ScreenCast", connection, &header, options)
            .await
    }

    async fn select_sources(
        &self,
        _session: OwnedObjectPath,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0.log.push(format!(
            "SelectSources types={} multiple={} cursor={} persist={} restore={}",
            number(&options, "types").unwrap_or(0),
            options
                .get("multiple")
                .and_then(|v| v.downcast_ref::<bool>().ok())
                .unwrap_or(false),
            number(&options, "cursor_mode").unwrap_or(0),
            number(&options, "persist_mode").unwrap_or(0),
            text(&options, "restore_token").unwrap_or_default(),
        ));
        self.0
            .respond(connection, &header, &options, Some((0, Vec::new())))
            .await
    }

    async fn start(
        &self,
        _session: OwnedObjectPath,
        _parent: String,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0.start(connection, &header, options).await
    }

    #[zbus(name = "OpenPipeWireRemote")]
    fn open_pipe_wire_remote(&self, _session: OwnedObjectPath, _options: Options) -> zbus::OwnedFd {
        self.0.log.push("OpenPipeWireRemote");
        let socket = UnixStream::connect(runtime().join("pipewire-0")).expect("PipeWire");
        zbus::OwnedFd::from(OwnedFd::from(socket))
    }
}

struct RemoteDesktop(Fake);

#[interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl RemoteDesktop {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        self.0.behaviour.lock().unwrap().remote.unwrap_or(0)
    }

    async fn create_session(
        &self,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0
            .create("RemoteDesktop", connection, &header, options)
            .await
    }

    async fn select_devices(
        &self,
        _session: OwnedObjectPath,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0.log.push(format!(
            "SelectDevices types={} persist={} restore={}",
            number(&options, "types").unwrap_or(0),
            number(&options, "persist_mode").unwrap_or(0),
            text(&options, "restore_token").unwrap_or_default(),
        ));
        self.0
            .respond(connection, &header, &options, Some((0, Vec::new())))
            .await
    }

    async fn start(
        &self,
        _session: OwnedObjectPath,
        _parent: String,
        options: Options,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> OwnedObjectPath {
        self.0.start(connection, &header, options).await
    }

    #[zbus(name = "ConnectToEIS")]
    fn connect_to_eis(&self, _session: OwnedObjectPath, _options: Options) -> zbus::OwnedFd {
        self.0.log.push("ConnectToEIS");
        let (ours, theirs) = UnixStream::pair().expect("a socket pair");
        let devices = self.0.behaviour.lock().unwrap().devices.clone();
        eis::serve(ours, devices, self.0.log.clone());
        zbus::OwnedFd::from(OwnedFd::from(theirs))
    }

    fn notify_pointer_motion_absolute(
        &self,
        _session: OwnedObjectPath,
        _options: Options,
        stream: u32,
        x: f64,
        y: f64,
    ) {
        self.0.log.push(format!("motion {stream} {x} {y}"));
    }

    fn notify_pointer_button(
        &self,
        _session: OwnedObjectPath,
        _options: Options,
        button: i32,
        state: u32,
    ) {
        self.0.log.push(format!("button {button} {state}"));
    }

    fn notify_pointer_axis(&self, _session: OwnedObjectPath, _options: Options, dx: f64, dy: f64) {
        self.0.log.push(format!("axis {dx} {dy}"));
    }

    fn notify_keyboard_keycode(
        &self,
        _session: OwnedObjectPath,
        _options: Options,
        key: i32,
        state: u32,
    ) {
        self.0.log.push(format!("keycode {key} {state}"));
    }

    fn notify_keyboard_keysym(
        &self,
        _session: OwnedObjectPath,
        _options: Options,
        key: i32,
        state: u32,
    ) {
        self.0.log.push(format!("keysym {key} {state}"));
    }
}

/// The fake portal, serving until dropped.
pub struct Portal {
    connection: Connection,
    pub behaviour: Arc<Mutex<Behaviour>>,
    pub log: Log,
    session: Arc<Mutex<String>>,
}

impl Portal {
    /// `names` are claimed besides the portal's own, to look like a desktop.
    pub fn serve(bus: &PrivateBus, behaviour: Behaviour, names: &[&str]) -> Self {
        let remote = behaviour.remote.is_some();
        let behaviour = Arc::new(Mutex::new(behaviour));
        let fake = Fake {
            behaviour: behaviour.clone(),
            log: Log::default(),
            session: Arc::default(),
        };
        let mut builder = Builder::address(bus.address.as_str())
            .serve_at(PATH, ScreenCast(fake.clone()))
            .name("org.freedesktop.portal.Desktop");
        if remote {
            builder = builder.serve_at(PATH, RemoteDesktop(fake.clone()));
        }
        for name in names {
            builder = builder.name(*name);
        }
        let connection = zbus::block_on(builder.build()).expect("the fake portal");
        Self {
            connection,
            behaviour,
            log: fake.log,
            session: fake.session,
        }
    }

    /// Ends the session from the desktop's side.
    pub fn close_session(&self) {
        let path = self.session.lock().unwrap().clone();
        zbus::block_on(self.connection.emit_signal(
            None::<&str>,
            path.as_str(),
            "org.freedesktop.portal.Session",
            "Closed",
            &HashMap::<&str, Variant<'_>>::new(),
        ))
        .unwrap();
    }
}

/// What waking GNOME asks of login1 and of the screensaver, which is blanked.
pub struct Gnome {
    locked: Arc<Mutex<bool>>,
    _screensaver: Connection,
    _login: Connection,
}

struct ScreenSaver(Log);

#[interface(name = "org.gnome.ScreenSaver")]
impl ScreenSaver {
    fn get_active(&self) -> bool {
        true
    }

    fn set_active(&self, active: bool) {
        self.0.push(format!("SetActive {active}"));
    }
}

const LOGIN_SESSION: &str = "/org/freedesktop/login1/session/_31";

struct User;

#[interface(name = "org.freedesktop.login1.User")]
impl User {
    #[zbus(property)]
    fn display(&self) -> (String, OwnedObjectPath) {
        (
            "1".into(),
            ObjectPath::try_from(LOGIN_SESSION).unwrap().into(),
        )
    }
}

struct LoginSession(Arc<Mutex<bool>>);

#[interface(name = "org.freedesktop.login1.Session")]
impl LoginSession {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "wayland".into()
    }

    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        *self.0.lock().unwrap()
    }
}

impl Gnome {
    pub fn serve(session: &PrivateBus, system: &PrivateBus, log: Log) -> Self {
        let locked = Arc::new(Mutex::new(false));
        let screensaver = zbus::block_on(
            Builder::address(session.address.as_str())
                .serve_at("/org/gnome/ScreenSaver", ScreenSaver(log))
                .name("org.gnome.ScreenSaver")
                .build(),
        )
        .expect("the fake screensaver");
        let user = format!(
            "/org/freedesktop/login1/user/_{}",
            rustix::process::getuid().as_raw()
        );
        let login = zbus::block_on(
            Builder::address(system.address.as_str())
                .serve_at(user, User)
                .serve_at(LOGIN_SESSION, LoginSession(locked.clone()))
                .name("org.freedesktop.login1")
                .build(),
        )
        .expect("the fake login1");
        Self {
            locked,
            _screensaver: screensaver,
            _login: login,
        }
    }

    pub fn set_locked(&self, locked: bool) {
        *self.locked.lock().unwrap() = locked;
    }
}
