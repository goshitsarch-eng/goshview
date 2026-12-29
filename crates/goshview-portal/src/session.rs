//! One portal sharing session: asking for it, and what it gives.
//!
//! A RemoteDesktop session shares the screen and takes input. Where the portal
//! has no RemoteDesktop (xdg-desktop-portal-wlr, say), a ScreenCast session
//! shares the screen alone.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use goshview_capture::Compositor;
use goshview_media::Display;
use zbus::{ObjectPath, Variant};

use crate::bus::{self, Bus, Options, Results, lock};
use crate::eis::Eis;
use crate::pw::{Subscription, VideoStream};
use crate::streams::{self, SharedStream};
use crate::{Error, PortalConfig, gnome, token};

const KEYBOARD_AND_POINTER: u32 = 3;
const MONITORS: u32 = 1;
const PERSIST_UNTIL_REVOKED: u32 = 2;
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const CURSOR_METADATA: u32 = 4;
/// Assumed of a stream whose size nothing has said.
const UNKNOWN_SIZE: (u32, u32) = (1920, 1080);
/// How long the shared displays are remembered between looks at the outputs.
const GEOMETRY_LIFETIME: Duration = Duration::from_secs(1);

/// Where a shared stream lies in the compositor's logical space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Place {
    pub width: f64,
    pub height: f64,
    /// The output's scale.
    pub scale: f64,
}

pub(crate) struct Session {
    bus: Bus,
    path: String,
    outputs: Compositor,
    pub streams: Vec<SharedStream>,
    /// A RemoteDesktop session: input can be sent.
    pub remote: bool,
    pub mutter: bool,
    pub kde: bool,
    pub eis: Option<Eis>,
    /// The size of each stream's picture, once it is known.
    pictures: Mutex<Vec<Option<(u32, u32)>>>,
    /// Each stream's PipeWire connection, while something is capturing it.
    videos: Mutex<Vec<Weak<VideoStream>>>,
    listed: Mutex<Option<(Instant, Arc<Vec<Display>>)>>,
}

/// What `Start` granted.
struct Granted {
    path: String,
    results: Results,
}

impl Session {
    /// Asks the portal for a session, which may show a dialog on the computer's
    /// screen. Blocks until answered, or until `cancel` is set.
    pub fn open(
        config: &PortalConfig,
        outputs: &Compositor,
        show_cursor: bool,
        cancel: &AtomicBool,
    ) -> Result<Self, Error> {
        let bus = Bus::connect(config.session_bus.as_deref(), config.step_timeout)?;
        if bus.property(bus::SCREEN_CAST, "version").is_none() {
            return Err(Error::Unavailable("screen sharing (ScreenCast)"));
        }
        let version = bus.property(bus::REMOTE_DESKTOP, "version");
        let remote = version.is_some();
        let modes = bus
            .property(bus::SCREEN_CAST, "AvailableCursorModes")
            .unwrap_or(0);
        let cursor = if modes & CURSOR_METADATA != 0 {
            CURSOR_METADATA
        } else if show_cursor {
            CURSOR_EMBEDDED
        } else {
            CURSOR_HIDDEN
        };

        let kind = if remote {
            token::REMOTE_DESKTOP
        } else {
            token::SCREEN_CAST
        };
        let directory: Option<&PathBuf> = config.token_dir.as_ref();
        let mut restore = directory.and_then(|dir| token::load(dir, kind));
        let mut retried = false;
        let granted = loop {
            match negotiate(&bus, config, remote, cursor, restore.as_deref(), cancel) {
                Ok(granted) => break granted,
                Err(error) => {
                    // A refusal by the person is final: asking again would only
                    // put the dialog back up.
                    let failed = matches!(error, Error::Failed { .. });
                    if retried || !failed || cancel.load(Ordering::Acquire) {
                        return Err(error);
                    }
                    retried = true;
                    if gnome::wake(&bus, config.system_bus.as_deref(), cancel) {
                        thread::sleep(Duration::from_millis(200));
                    } else if restore.take().is_some() {
                        // The stored token may be what it objects to.
                        if let Some(dir) = directory {
                            token::remove(dir, kind);
                        }
                    } else {
                        return Err(error);
                    }
                }
            }
        };

        let Granted { path, results } = granted;
        let streams = streams::parse(&results);
        // A token works once. Keep the new one, or forget the spent one.
        if let Some(dir) = directory {
            let next = results
                .get("restore_token")
                .and_then(|value| value.downcast_ref::<&str>().ok())
                .filter(|next| token::valid(next));
            match next {
                Some(next) => {
                    if let Err(error) = token::save(dir, kind, next) {
                        eprintln!(
                            "goshview-host: cannot keep the screen sharing permission: {error}"
                        );
                    }
                }
                None => token::remove(dir, kind),
            }
        }

        let mutter = bus.name_has_owner("org.gnome.Mutter.RemoteDesktop");
        let kde = bus.name_has_owner("org.freedesktop.impl.portal.desktop.kde");
        let mut session = Self {
            pictures: Mutex::new(vec![None; streams.len()]),
            videos: Mutex::new(streams.iter().map(|_| Weak::new()).collect()),
            bus,
            path,
            outputs: outputs.clone(),
            streams,
            remote,
            mutter,
            kde,
            eis: None,
            listed: Mutex::new(None),
        };
        if session.streams.is_empty() {
            return Err(Error::Failed {
                step: "Start",
                reason: "no screen was shared".into(),
            });
        }
        // Once ConnectToEIS is called the Notify methods stop working, so it
        // is used only where its regions are known to identify the streams.
        let identifiable = session.streams.len() == 1
            || session
                .streams
                .iter()
                .all(|s| !s.mapping_id.is_empty() || s.position.is_some());
        if version.is_some_and(|v| v >= 2) && (mutter || (kde && identifiable)) {
            match session.connect_eis() {
                Ok(eis) => session.eis = Some(eis),
                Err(error) => eprintln!("goshview-host: {error}"),
            }
        }
        if session.is_open() {
            Ok(session)
        } else {
            Err(Error::Stopped)
        }
    }

    fn file_descriptor(&self, interface: &str, member: &'static str) -> Result<OwnedFd, Error> {
        let path =
            ObjectPath::try_from(self.path.as_str()).map_err(|e| Error::Bus(e.to_string()))?;
        let failed = |e: zbus::Error| Error::Failed {
            step: member,
            reason: e.to_string(),
        };
        let reply = self
            .bus
            .call(
                bus::PORTAL,
                bus::PORTAL_PATH,
                interface,
                member,
                &(path, Options::new()),
            )
            .map_err(failed)?;
        let fd: zbus::OwnedFd = reply.body().deserialize().map_err(failed)?;
        Ok(fd.into())
    }

    /// A PipeWire connection that can see the session's streams.
    fn pipewire_remote(&self) -> Result<OwnedFd, Error> {
        self.file_descriptor(bus::SCREEN_CAST, "OpenPipeWireRemote")
    }

    /// The pictures of stream `stream`, connecting to it if nothing is.
    pub fn video(&self, stream: usize, max_fps: u32) -> Result<Subscription, Error> {
        let node = self.streams.get(stream).ok_or(Error::Stopped)?.node;
        let mut videos = lock(&self.videos);
        if let Some(video) = videos[stream].upgrade().filter(|v| v.is_alive()) {
            return Ok(video.subscribe(max_fps));
        }
        let video = Arc::new(VideoStream::start(self.pipewire_remote()?, node, max_fps)?);
        videos[stream] = Arc::downgrade(&video);
        Ok(video.subscribe(max_fps))
    }

    fn connect_eis(&self) -> Result<Eis, Error> {
        Eis::connect(self.file_descriptor(bus::REMOTE_DESKTOP, "ConnectToEIS")?)
    }

    /// Whether the desktop still honours the session.
    pub fn is_open(&self) -> bool {
        !self.bus.closed()
    }

    /// Calls one of the RemoteDesktop `Notify` methods. `arguments` follow the
    /// session and options.
    pub fn notify<A>(&self, member: &str, arguments: A)
    where
        A: NotifyArguments,
    {
        if let Ok(path) = ObjectPath::try_from(self.path.as_str())
            && self.is_open()
            && let Err(error) = arguments.send(&self.bus, member, path)
        {
            eprintln!("goshview-host: input was not sent: {error}");
        }
    }

    /// The displays being shared, one for each stream and in the same order.
    pub fn displays(&self) -> Arc<Vec<Display>> {
        let mut listed = lock(&self.listed);
        if let Some((at, displays)) = listed.as_ref()
            && at.elapsed() < GEOMETRY_LIFETIME
        {
            return displays.clone();
        }
        let outputs = self.outputs.list_displays_cached().unwrap_or_default();
        let displays = Arc::new(streams::displays(&self.streams, &outputs));
        *listed = Some((Instant::now(), displays.clone()));
        displays
    }

    /// The stream that shows the display `id`.
    pub fn find(&self, id: &str) -> Option<usize> {
        self.displays().iter().position(|display| display.id == id)
    }

    /// Records the size of a stream's picture.
    pub fn set_picture_size(&self, stream: usize, width: u32, height: u32) {
        if let Some(size) = lock(&self.pictures).get_mut(stream) {
            *size = Some((width, height));
        }
    }

    pub fn place(&self, stream: usize) -> Place {
        let outputs = self.outputs.list_displays_cached().unwrap_or_default();
        let matched = streams::match_outputs(&self.streams, &outputs)
            .get(stream)
            .copied()
            .flatten()
            .map(|j| &outputs[j]);
        let picture = lock(&self.pictures).get(stream).copied().flatten();
        let shared = self.streams.get(stream);
        let scale = matched
            .map(|output| f64::from(output.scale))
            .filter(|&scale| scale > 0.0)
            .unwrap_or(1.0);
        // The output as it is now; the stream's size is from when it started.
        let (width, height) = matched
            .filter(|output| output.width > 0 && output.height > 0)
            .map(|output| {
                (
                    (f64::from(output.width) / scale).round(),
                    (f64::from(output.height) / scale).round(),
                )
            })
            .or_else(|| {
                let (w, h) = shared.and_then(|s| s.size).or(picture)?;
                Some((f64::from(w), f64::from(h)))
            })
            .unwrap_or((f64::from(UNKNOWN_SIZE.0), f64::from(UNKNOWN_SIZE.1)));
        Place {
            width,
            height,
            scale,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.eis = None;
        self.bus.close_session(&self.path);
    }
}

/// The arguments of a `Notify` method after the session and its options.
pub(crate) trait NotifyArguments {
    fn send(self, bus: &Bus, member: &str, session: ObjectPath<'_>) -> zbus::Result<()>;
}

macro_rules! notify_arguments {
    ($($name:ident: $type:ty),+) => {
        impl NotifyArguments for ($($type,)+) {
            fn send(self, bus: &Bus, member: &str, session: ObjectPath<'_>) -> zbus::Result<()> {
                let ($($name,)+) = self;
                let options: Options<'_> = HashMap::new();
                bus.send(bus::REMOTE_DESKTOP, member, &(session, options, $($name),+))
            }
        }
    };
}
// NotifyPointerMotionAbsolute, NotifyPointerAxis, and the button and keys.
notify_arguments!(stream: u32, x: f64, y: f64);
notify_arguments!(x: f64, y: f64);
notify_arguments!(code: i32, state: u32);

/// The portal calls that make a session, up to and including `Start`.
fn negotiate(
    bus: &Bus,
    config: &PortalConfig,
    remote: bool,
    cursor: u32,
    restore: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Granted, Error> {
    let interface = if remote {
        bus::REMOTE_DESKTOP
    } else {
        bus::SCREEN_CAST
    };
    let session_token = bus.token();
    let mut path = bus.watch_session(&session_token);
    let created = bus.request(
        interface,
        "CreateSession",
        "CreateSession",
        |handle| {
            (HashMap::from([
                ("handle_token", Variant::from(handle.to_owned())),
                (
                    "session_handle_token",
                    Variant::from(session_token.as_str()),
                ),
            ]),)
        },
        config.step_timeout,
        cancel,
    )?;
    if let Some(given) = created.get("session_handle").and_then(bus::path_string) {
        path = given;
        bus.watch_path(&path);
    }

    let rest = || -> Result<Results, Error> {
        let session = ObjectPath::try_from(path.as_str()).map_err(|e| Error::Bus(e.to_string()))?;
        // Permission is remembered by whichever interface made the session.
        let persist = |options: &mut Options<'_>| {
            options.insert("persist_mode", Variant::from(PERSIST_UNTIL_REVOKED));
            if let Some(restore) = restore {
                options.insert("restore_token", Variant::from(restore.to_owned()));
            }
        };
        if remote {
            bus.request(
                bus::REMOTE_DESKTOP,
                "SelectDevices",
                "SelectDevices",
                |handle| {
                    let mut options: Options<'_> = HashMap::from([
                        ("handle_token", Variant::from(handle.to_owned())),
                        ("types", Variant::from(KEYBOARD_AND_POINTER)),
                    ]);
                    persist(&mut options);
                    (session.clone(), options)
                },
                config.step_timeout,
                cancel,
            )?;
        }
        bus.request(
            bus::SCREEN_CAST,
            "SelectSources",
            "SelectSources",
            |handle| {
                let mut options: Options<'_> = HashMap::from([
                    ("handle_token", Variant::from(handle.to_owned())),
                    ("types", Variant::from(MONITORS)),
                    ("multiple", Variant::from(true)),
                    ("cursor_mode", Variant::from(cursor)),
                ]);
                if !remote {
                    persist(&mut options);
                }
                (session.clone(), options)
            },
            config.step_timeout,
            cancel,
        )?;
        bus.request(
            interface,
            "Start",
            "Start",
            |handle| {
                let options: Options<'_> =
                    HashMap::from([("handle_token", Variant::from(handle.to_owned()))]);
                (session.clone(), "", options)
            },
            config.dialog_timeout,
            cancel,
        )
    };
    match rest() {
        Ok(results) => Ok(Granted { path, results }),
        Err(error) => {
            bus.close_session(&path);
            Err(error)
        }
    }
}
