//! The session bus: calls to the portal, and the signals that answer them.
//!
//! A thread of its own reads the connection for as long as it is open, so that
//! a sharing session the desktop ends is noticed even while nothing is being
//! asked of the portal. Every other thread calls through the same connection.

use std::collections::HashMap;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use futures_core::Stream;
use zbus::connection::Builder;
use zbus::message::{Flags, Type};
use zbus::{Connection, Message, MessageStream, ObjectPath, OwnedVariant, Variant};

use crate::Error;

pub(crate) const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub(crate) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub(crate) const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
pub(crate) const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";

/// How often a wait for an answer looks at whether it is still wanted.
const TICK: Duration = Duration::from_millis(50);

/// The `a{sv}` argument most portal methods take.
pub(crate) type Options<'a> = HashMap<&'a str, Variant<'a>>;
pub(crate) type Results = HashMap<String, OwnedVariant>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the reading thread watches for.
#[derive(Default)]
struct Watch {
    /// The path of the session whose `Closed` signal matters.
    session: Mutex<String>,
    /// The session was closed from the other end, or the connection was lost.
    closed: AtomicBool,
}

pub(crate) struct Bus {
    connection: Connection,
    responses: Mutex<Receiver<Message>>,
    watch: Arc<Watch>,
    requests: AtomicU64,
}

impl Bus {
    /// Connects to the bus at `address`, or the session bus of the
    /// environment.
    pub fn connect(address: Option<&str>, call_timeout: Duration) -> Result<Self, Error> {
        let builder = match address {
            Some(address) => Builder::address(address),
            None => Builder::session(),
        }
        .method_timeout(call_timeout);
        let watch = Arc::new(Watch::default());
        let (ready, connected) = mpsc::channel();
        let (forward, responses) = mpsc::channel();
        let watched = watch.clone();
        thread::Builder::new()
            .name("goshview-portal-bus".into())
            .spawn(move || zbus::block_on(read(builder, ready, forward, watched)))
            .map_err(|e| Error::Bus(e.to_string()))?;
        let connection = connected
            .recv()
            .map_err(|_| Error::Bus("the reading thread stopped".into()))??;
        Ok(Self {
            connection,
            responses: Mutex::new(responses),
            watch,
            requests: AtomicU64::new(0),
        })
    }

    /// Whether the session was closed by the desktop, or the bus was lost.
    pub fn closed(&self) -> bool {
        self.watch.closed.load(Ordering::Acquire)
    }

    /// A token for a request or session, unique on this connection.
    pub fn token(&self) -> String {
        let n = self.requests.fetch_add(1, Ordering::Relaxed);
        format!("goshview{}_{n}", std::process::id())
    }

    /// This connection's name, as it appears in request and session paths.
    fn sender(&self) -> String {
        self.connection
            .unique_name()
            .map(|name| name.as_str().trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default()
    }

    /// Watches for the end of the session that will be made with `token`.
    /// Returns the path it is expected to have.
    pub fn watch_session(&self, token: &str) -> String {
        let path = format!("{PORTAL_PATH}/session/{}/{token}", self.sender());
        self.watch_path(&path);
        path
    }

    pub fn watch_path(&self, path: &str) {
        path.clone_into(&mut lock(&self.watch.session));
        self.watch.closed.store(false, Ordering::Release);
    }

    pub fn call<B>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) -> zbus::Result<Message>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        zbus::block_on(self.connection.call_method(
            Some(destination),
            path,
            Some(interface),
            member,
            body,
        ))
    }

    /// Calls a portal method without waiting for, or wanting, an answer.
    pub fn send<B>(&self, interface: &str, member: &str, body: &B) -> zbus::Result<()>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        let message = Message::method_call(PORTAL_PATH, member)
            .destination(PORTAL)
            .interface(interface)
            .with_flags(Flags::NO_REPLY_EXPECTED)
            .build(body)?;
        zbus::block_on(self.connection.send(&message))
    }

    /// Reads a property of one of the portal's interfaces. `None` if the
    /// portal does not have it.
    pub fn property(&self, interface: &str, name: &str) -> Option<u32> {
        let reply = self
            .call(
                PORTAL,
                PORTAL_PATH,
                "org.freedesktop.DBus.Properties",
                "Get",
                &(interface, name),
            )
            .ok()?;
        let value: OwnedVariant = reply.body().deserialize().ok()?;
        value.downcast_ref::<u32>().ok()
    }

    pub fn name_has_owner(&self, name: &str) -> bool {
        self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            &name,
        )
        .and_then(|reply| reply.body().deserialize::<bool>())
        .unwrap_or(false)
    }

    /// Makes a portal call that is answered through a `Request` object, and
    /// waits for that answer.
    ///
    /// `body` is given the `handle_token` to put in the options. Giving up,
    /// through `cancel` or `timeout`, closes the request, which also takes its
    /// dialog off the screen.
    pub fn request<B>(
        &self,
        interface: &str,
        member: &str,
        step: &'static str,
        body: impl FnOnce(&str) -> B,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Results, Error>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        if cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let token = self.token();
        let expected = format!("{PORTAL_PATH}/request/{}/{token}", self.sender());
        let responses = lock(&self.responses);
        while responses.try_recv().is_ok() {}

        let reply = self
            .call(PORTAL, PORTAL_PATH, interface, member, &body(&token))
            .map_err(|error| failed(step, &error))?;
        let handle: zbus::OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|error| failed(step, &error))?;
        let portal = reply.header().sender().map(|name| name.to_string());

        let deadline = Instant::now() + timeout;
        loop {
            match responses.recv_timeout(TICK) {
                Ok(message) => {
                    let header = message.header();
                    let Some(path) = header.path() else {
                        continue;
                    };
                    let from_portal =
                        header.sender().map(|name| name.as_str()) == portal.as_deref();
                    if !from_portal
                        || (path.as_str() != handle.as_str() && path.as_str() != expected)
                    {
                        continue;
                    }
                    let (code, results): (u32, Results) = message
                        .body()
                        .deserialize()
                        .map_err(|error| failed(step, &error))?;
                    return match code {
                        0 => Ok(results),
                        1 => Err(Error::Denied(step)),
                        code => Err(Error::Failed {
                            step,
                            reason: format!("response {code}"),
                        }),
                    };
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Bus("the connection was lost".into()));
                }
            }
            let cancelled = cancel.load(Ordering::Acquire);
            if cancelled || Instant::now() >= deadline {
                let _ = self.call(PORTAL, handle.as_str(), REQUEST, "Close", &());
                return Err(if cancelled {
                    Error::Cancelled
                } else {
                    Error::TimedOut(step)
                });
            }
        }
    }

    /// Ends the session at `path`, if the desktop has not already.
    pub fn close_session(&self, path: &str) {
        if !self.closed() {
            let _ = self.call(PORTAL, path, SESSION, "Close", &());
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        // Ends the reading thread.
        let _ = zbus::block_on(self.connection.clone().close());
    }
}

fn failed(step: &'static str, error: &zbus::Error) -> Error {
    match error {
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            Error::TimedOut(step)
        }
        error => Error::Failed {
            step,
            reason: error.to_string(),
        },
    }
}

/// An object path from a result the portal may send as a string or a path.
pub(crate) fn path_string(value: &OwnedVariant) -> Option<String> {
    value
        .downcast_ref::<&str>()
        .map(str::to_owned)
        .or_else(|_| {
            value
                .downcast_ref::<ObjectPath<'_>>()
                .map(|path| path.as_str().to_owned())
        })
        .ok()
}

/// Connects, then passes on every signal until the connection closes.
async fn read(
    builder: Builder<'_>,
    ready: mpsc::Sender<Result<Connection, Error>>,
    responses: mpsc::Sender<Message>,
    watch: Arc<Watch>,
) {
    let connection = match builder.build().await {
        Ok(connection) => connection,
        Err(error) => {
            let _ = ready.send(Err(error.into()));
            return;
        }
    };
    let mut messages = MessageStream::from(&connection);
    // Signals sent to this connection arrive anyway; these cover a portal that
    // broadcasts them.
    for rule in [
        "type='signal',interface='org.freedesktop.portal.Request',member='Response'",
        "type='signal',interface='org.freedesktop.portal.Session',member='Closed'",
    ] {
        let added = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "AddMatch",
                &rule,
            )
            .await;
        if let Err(error) = added {
            let _ = ready.send(Err(error.into()));
            return;
        }
    }
    let _ = ready.send(Ok(connection));

    while let Some(Ok(message)) =
        poll_fn(|context| Pin::new(&mut messages).poll_next(context)).await
    {
        let header = message.header();
        if header.message_type() != Type::Signal {
            continue;
        }
        let interface = header.interface().map(|i| i.as_str());
        let member = header.member().map(|m| m.as_str());
        match (interface, member) {
            (Some(REQUEST), Some("Response")) => {
                drop(header);
                let _ = responses.send(message);
            }
            (Some(SESSION), Some("Closed")) => {
                let ours = header
                    .path()
                    .is_some_and(|path| path.as_str() == *lock(&watch.session));
                if ours {
                    watch.closed.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
    }
    watch.closed.store(true, Ordering::Release);
}
