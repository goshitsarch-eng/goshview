//! The one sharing session captures and input share.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::Duration;

use goshview_capture::{CaptureOptions, Compositor};
use goshview_media::Display;

use crate::bus::lock;
use crate::session::Session;
use crate::{Error, PortalCapture, PortalInput};

/// How to reach the portal, and where to keep its permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalConfig {
    /// The session bus's address; `None` for `$DBUS_SESSION_BUS_ADDRESS`.
    pub session_bus: Option<String>,
    /// The system bus's address, used to wake a blanked GNOME screen; `None`
    /// for the usual one.
    pub system_bus: Option<String>,
    /// Where restore tokens are kept, so that the computer is asked only once.
    /// `None` asks every time.
    pub token_dir: Option<PathBuf>,
    /// How long the portal may take to answer a step that needs no person.
    pub step_timeout: Duration,
    /// How long the person at the computer may take to answer its dialog.
    pub dialog_timeout: Duration,
}

impl Default for PortalConfig {
    fn default() -> Self {
        Self {
            session_bus: None,
            system_bus: None,
            token_dir: None,
            step_timeout: Duration::from_secs(10),
            dialog_timeout: Duration::from_secs(60),
        }
    }
}

/// A session being asked for on a thread of its own.
pub(crate) struct Opening {
    outcome: Mutex<Option<Result<Arc<Session>, Error>>>,
    done: Condvar,
    cancel: AtomicBool,
    waiters: AtomicUsize,
}

/// One capture's interest in an [`Opening`]. When the last is dropped, the
/// asking is given up and its dialog closed.
pub(crate) struct Waiter(Arc<Opening>);

impl Waiter {
    fn new(opening: Arc<Opening>) -> Self {
        opening.waiters.fetch_add(1, Ordering::SeqCst);
        Self(opening)
    }

    /// The answer, waiting up to `timeout` for it.
    pub fn wait(&self, timeout: Duration) -> Option<Result<Arc<Session>, Error>> {
        let outcome = lock(&self.0.outcome);
        let (outcome, _) = self
            .0
            .done
            .wait_timeout_while(outcome, timeout, |outcome| outcome.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        outcome.clone()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if self.0.waiters.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.cancel.store(true, Ordering::Release);
        }
    }
}

pub(crate) enum Acquired {
    Open(Arc<Session>),
    Opening(Waiter),
}

#[derive(Default)]
struct State {
    /// The session, while something holds it.
    session: Weak<Session>,
    opening: Weak<Opening>,
    /// Ids asked for that were not shared, and the shared display given
    /// instead.
    aliases: HashMap<String, String>,
    /// The displays the last session shared.
    shared: Vec<String>,
}

struct Inner {
    config: PortalConfig,
    outputs: Compositor,
    state: Mutex<State>,
}

/// Screen sharing through the desktop's portal.
///
/// Captures and input made from one `Portal` use one sharing session, so the
/// person at the computer is asked once. The session ends when the last of
/// them is dropped.
#[derive(Clone)]
pub struct Portal {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Portal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Portal")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl Portal {
    /// `outputs` lists the displays. Nothing is asked of the portal until
    /// something is captured.
    pub fn new(outputs: Compositor, config: PortalConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                outputs,
                state: Mutex::default(),
            }),
        }
    }

    /// The displays that can be captured: those being shared, while a session
    /// is open, and otherwise those of the computer, narrowed to what the last
    /// session shared.
    pub fn displays(&self) -> Result<Vec<Display>, Error> {
        if let Some(session) = self.current() {
            return Ok(session.displays().to_vec());
        }
        let outputs = self
            .inner
            .outputs
            .list_displays_cached()
            .map_err(|error| Error::Displays(error.to_string()))?;
        let shared = lock(&self.inner.state).shared.clone();
        if outputs.iter().any(|output| shared.contains(&output.id)) {
            Ok(outputs
                .into_iter()
                .filter(|output| shared.contains(&output.id))
                .collect())
        } else {
            Ok(outputs)
        }
    }

    /// Starts capturing a display.
    ///
    /// If no session is open this returns at once: the portal is asked in the
    /// background, and [`next_frame`](goshview_media::ScreenCapture::next_frame)
    /// yields nothing until it has answered. If one is open, a display it does
    /// not share is an error.
    pub fn capture(&self, options: &CaptureOptions) -> Result<PortalCapture, Error> {
        PortalCapture::start(self, options)
    }

    /// Input for the display `display_id` of whatever session is open when the
    /// input arrives.
    pub fn input(&self, display_id: &str) -> PortalInput {
        PortalInput::new(self.clone(), display_id)
    }

    /// The open session, if there is one.
    pub(crate) fn current(&self) -> Option<Arc<Session>> {
        lock(&self.inner.state)
            .session
            .upgrade()
            .filter(|session| session.is_open())
    }

    /// The open session, or the asking for one, started if need be.
    pub(crate) fn acquire(&self, show_cursor: bool) -> Result<Acquired, Error> {
        let mut state = lock(&self.inner.state);
        if let Some(session) = state.session.upgrade().filter(|s| s.is_open()) {
            return Ok(Acquired::Open(session));
        }
        if let Some(opening) = state.opening.upgrade()
            && !opening.cancel.load(Ordering::Acquire)
            && lock(&opening.outcome).is_none()
        {
            return Ok(Acquired::Opening(Waiter::new(opening)));
        }
        let opening = Arc::new(Opening {
            outcome: Mutex::new(None),
            done: Condvar::new(),
            cancel: AtomicBool::new(false),
            waiters: AtomicUsize::new(0),
        });
        state.opening = Arc::downgrade(&opening);
        let waiter = Waiter::new(opening.clone());
        let inner = self.inner.clone();
        thread::Builder::new()
            .name("goshview-portal".into())
            .spawn(move || open(&inner, &opening, show_cursor))
            .map_err(|error| Error::Bus(error.to_string()))?;
        Ok(Acquired::Opening(waiter))
    }

    /// The stream of `session` that `display_id` stands for. Empty means the
    /// first.
    pub(crate) fn resolve(&self, session: &Session, display_id: &str) -> Option<usize> {
        if display_id.is_empty() {
            return Some(0);
        }
        session.find(display_id).or_else(|| {
            let alias = lock(&self.inner.state).aliases.get(display_id).cloned();
            session.find(&alias?)
        })
    }

    /// Lets `requested` stand for the shared display `given`.
    pub(crate) fn alias(&self, requested: &str, given: &str) {
        lock(&self.inner.state)
            .aliases
            .insert(requested.to_owned(), given.to_owned());
    }
}

fn open(inner: &Inner, opening: &Opening, show_cursor: bool) {
    let outcome =
        Session::open(&inner.config, &inner.outputs, show_cursor, &opening.cancel).map(Arc::new);
    if let Ok(session) = &outcome
        && !opening.cancel.load(Ordering::Acquire)
    {
        let shared = session.displays().iter().map(|d| d.id.clone()).collect();
        let mut state = lock(&inner.state);
        state.session = Arc::downgrade(session);
        state.aliases.clear();
        state.shared = shared;
    }
    *lock(&opening.outcome) = Some(outcome);
    opening.done.notify_all();
    // If nobody waits any more, `opening` is dropped here and the session
    // with it.
}
