//! The sessions and the offers on their way to becoming one.
//!
//! The table's lock is never held while a session is called. Each session has
//! a lock of its own that orders [`Session::start`], changes and
//! [`Session::close`]; it is taken after the session is out of the table, or
//! without the table's lock.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use goshview_proto::api::error_code;

use crate::backend::{Activity, CloseReason, Error, Session, SessionState};
use crate::config::Limits;
use crate::lock;

pub(crate) const MOST_SESSIONS: usize = 8;

pub(crate) fn locked() -> Error {
    Error::conflict("The host is locked. Unlock it on the host, then reconnect.")
        .with_code(error_code::SESSION_LOCKED)
}

pub(crate) fn reverse_control() -> Error {
    Error::conflict("The other desktop is controlling this one.")
        .with_code(error_code::REVERSE_CONTROL)
}

#[derive(Default)]
struct Life {
    connected_once: bool,
    lost_since: Option<Instant>,
}

pub(crate) struct Entry {
    pub id: String,
    /// The viewer's address, which alone may use the session.
    pub owner: IpAddr,
    pub client_id: Option<String>,
    /// Admitted over the direct network.
    pub direct: bool,
    created: Instant,
    /// Held across calls that change the session. True once closed.
    closed: Mutex<bool>,
    life: Mutex<Life>,
    pub session: Box<dyn Session>,
}

impl Entry {
    /// Runs a change, unless the session is closed.
    pub fn change<T>(
        &self,
        change: impl FnOnce(&dyn Session) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let closed = lock(&self.closed);
        if *closed {
            return Err(Error::session_closed());
        }
        change(self.session.as_ref())
    }

    fn close_locked(&self, mut closed: MutexGuard<'_, bool>, reason: CloseReason) {
        if !std::mem::replace(&mut *closed, true) {
            self.session.close(reason);
        }
    }

    pub fn close(&self, reason: CloseReason) {
        self.close_locked(lock(&self.closed), reason);
    }

    /// Whether the session has had its time, and why if it failed.
    fn expired(&self, limits: &Limits, now: Instant) -> Option<Option<String>> {
        let state = self.session.state();
        let mut life = lock(&self.life);
        let lost = match state {
            SessionState::Failed { error } => return Some(Some(error)),
            SessionState::Connected => {
                *life = Life {
                    connected_once: true,
                    lost_since: None,
                };
                return None;
            }
            SessionState::Disconnected => true,
            SessionState::Connecting => life.connected_once,
        };
        let (since, patience) = if lost {
            (
                *life.lost_since.get_or_insert(now),
                limits.session_disconnect,
            )
        } else {
            (self.created, limits.session_connect)
        };
        (now.saturating_duration_since(since) >= patience).then_some(None)
    }
}

struct Pending {
    key: u64,
    owner: IpAddr,
    client_id: Option<String>,
    /// The caller asked to be viewed instead.
    invalidated: bool,
    /// Another viewer's session was admitted.
    replaced: bool,
    /// Every session was closed meanwhile.
    closed: Option<CloseReason>,
}

#[derive(Default)]
struct Table {
    sessions: Vec<Arc<Entry>>,
    pending: Vec<Pending>,
    next_key: u64,
    stopping: bool,
    last_error: Option<String>,
}

impl Table {
    fn take(&mut self, mut which: impl FnMut(&Entry) -> bool) -> Vec<Arc<Entry>> {
        let (taken, kept) = std::mem::take(&mut self.sessions)
            .into_iter()
            .partition(|entry| which(entry));
        self.sessions = kept;
        taken
    }
}

#[derive(Default)]
pub(crate) struct Sessions(Mutex<Table>);

/// What an admitted session is to be.
pub(crate) struct Admission {
    pub id: String,
    pub session: Box<dyn Session>,
}

/// A place held for an offer being negotiated, given up when dropped.
pub(crate) struct Reservation<'a> {
    sessions: &'a Sessions,
    key: u64,
    owner: IpAddr,
    client_id: Option<String>,
    direct: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(&self.sessions.0)
            .pending
            .retain(|pending| pending.key != self.key);
    }
}

impl Sessions {
    /// Holds a place for an offer. `permit` runs with the table locked, so
    /// that what it checks cannot change before the place is taken.
    pub fn reserve(
        &self,
        owner: IpAddr,
        client_id: Option<String>,
        direct: bool,
        permit: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Reservation<'_>, Error> {
        let mut table = lock(&self.0);
        if table.stopping {
            return Err(Error::new(503, "Host shutting down"));
        }
        permit()?;
        // A viewer replaces the others, so it need not wait for one to go.
        let replaces = client_id.is_some()
            && table
                .sessions
                .iter()
                .any(|entry| entry.client_id != client_id);
        if (table.sessions.len() >= MOST_SESSIONS && !replaces)
            || table.pending.len() >= MOST_SESSIONS
        {
            return Err(Error::new(429, "Host session limit reached"));
        }
        table.next_key += 1;
        let key = table.next_key;
        table.pending.push(Pending {
            key,
            owner,
            client_id: client_id.clone(),
            invalidated: false,
            replaced: false,
            closed: None,
        });
        Ok(Reservation {
            sessions: self,
            key,
            owner,
            client_id,
            direct,
        })
    }

    pub fn find(&self, id: &str, owner: IpAddr) -> Result<Arc<Entry>, Error> {
        lock(&self.0)
            .sessions
            .iter()
            .find(|entry| entry.id == id && entry.owner == owner)
            .cloned()
            .ok_or_else(Error::session_closed)
    }

    /// Takes out and closes the sessions `which` picks.
    pub fn close_where(&self, reason: CloseReason, which: impl FnMut(&Entry) -> bool) -> usize {
        let closing = lock(&self.0).take(which);
        for entry in &closing {
            entry.close(reason);
        }
        closing.len()
    }

    /// Closes every session and refuses the offers being negotiated.
    pub fn close_all(&self, reason: CloseReason) {
        let closing = {
            let mut table = lock(&self.0);
            for pending in &mut table.pending {
                pending.closed = Some(reason);
            }
            table.take(|_| true)
        };
        for entry in &closing {
            entry.close(reason);
        }
    }

    /// The caller takes over from a session it had here, and drops the offers
    /// it was making.
    pub fn switch_direction(&self, owner: IpAddr) -> usize {
        let closing = {
            let mut table = lock(&self.0);
            for pending in &mut table.pending {
                pending.invalidated |= pending.owner == owner;
            }
            table.take(|entry| entry.owner == owner)
        };
        for entry in &closing {
            entry.close(CloseReason::DirectionSwitched);
        }
        closing.len()
    }

    /// Whether the caller has or is setting up a session.
    pub fn viewing(&self, owner: IpAddr, count_pending: bool) -> bool {
        let table = lock(&self.0);
        table.sessions.iter().any(|entry| entry.owner == owner)
            || count_pending
                && table
                    .pending
                    .iter()
                    .any(|pending| pending.owner == owner && !pending.invalidated)
    }

    pub fn all(&self) -> Vec<Arc<Entry>> {
        lock(&self.0).sessions.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.0).last_error.clone()
    }

    pub fn set_last_error(&self, error: String) {
        lock(&self.0).last_error = Some(error);
    }

    pub fn activity(&self) -> Activity {
        let (sessions, pending_offers) = {
            let table = lock(&self.0);
            (table.sessions.clone(), table.pending.len())
        };
        Activity {
            sessions: sessions.len(),
            pending_offers,
            connected: sessions
                .iter()
                .any(|entry| entry.session.state() == SessionState::Connected),
        }
    }

    /// Closes the sessions that did not connect, lost their connection for too
    /// long or failed. True if any did.
    pub fn reap(&self, limits: &Limits) -> bool {
        let now = Instant::now();
        let expired: Vec<_> = self
            .all()
            .into_iter()
            .filter_map(|entry| Some((entry.expired(limits, now)?, entry)))
            .collect();
        let mut closing = Vec::new();
        {
            let mut table = lock(&self.0);
            for (error, entry) in expired {
                // Someone else may have removed it meanwhile.
                let taken = table.take(|other| std::ptr::eq(other, entry.as_ref()));
                if !taken.is_empty() {
                    table.last_error = error.or(table.last_error.take());
                    closing.extend(taken);
                }
            }
        }
        for entry in &closing {
            entry.close(CloseReason::Expired);
        }
        !closing.is_empty()
    }

    /// Closes everything and takes no more offers.
    pub fn stop(&self) {
        let closing = {
            let mut table = lock(&self.0);
            table.stopping = true;
            table.take(|_| true)
        };
        for entry in &closing {
            entry.close(CloseReason::Shutdown);
        }
    }
}

impl Reservation<'_> {
    /// Turns the place into a session and starts it, closing the sessions of
    /// other viewers. `permit` runs with the table locked, for what may have
    /// changed during the negotiation.
    pub fn publish(
        self,
        admission: Admission,
        permit: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let entry = Arc::new(Entry {
            id: admission.id,
            owner: self.owner,
            client_id: self.client_id.clone(),
            direct: self.direct,
            created: Instant::now(),
            closed: Mutex::new(false),
            life: Mutex::default(),
            session: admission.session,
        });
        // Whoever finds the session in the table waits until it has started.
        let starting = lock(&entry.closed);
        let mut displaced = Vec::new();
        let admitted = {
            let mut table = lock(&self.sessions.0);
            self.admit(&mut table, permit).and_then(|()| {
                if entry.client_id.is_some() {
                    for pending in &mut table.pending {
                        pending.replaced |= pending.client_id != entry.client_id;
                    }
                    displaced = table.take(|other| other.client_id != entry.client_id);
                }
                if table.sessions.len() >= MOST_SESSIONS {
                    return Err(Error::new(429, "Host session limit reached"));
                }
                table.sessions.push(entry.clone());
                Ok(())
            })
        };
        for other in &displaced {
            other.close(CloseReason::Replaced);
        }
        if let Err(error) = admitted {
            entry.close_locked(starting, CloseReason::Rejected);
            return Err(error);
        }
        if let Err(error) = entry.session.start() {
            lock(&self.sessions.0).take(|other| std::ptr::eq(other, entry.as_ref()));
            entry.close_locked(starting, CloseReason::Expired);
            return Err(error);
        }
        Ok(())
    }

    fn admit(
        &self,
        table: &mut Table,
        permit: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let index = table.pending.iter().position(|p| p.key == self.key);
        let pending = index.map(|index| table.pending.swap_remove(index));
        if table.stopping {
            return Err(Error::new(503, "Host shutting down"));
        }
        permit()?;
        let pending = pending.ok_or_else(Error::session_closed)?;
        match pending.closed {
            Some(CloseReason::Locked) => Err(locked()),
            Some(_) => Err(Error::session_closed()),
            None if pending.invalidated => Err(reverse_control()),
            None if pending.replaced => Err(Error::session_closed()),
            None => Ok(()),
        }
    }
}
