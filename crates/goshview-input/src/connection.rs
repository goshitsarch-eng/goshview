//! Talking to the compositor without ever blocking on it for good.

use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::{Connection, Dispatch, EventQueue};

use crate::Error;

/// How long the compositor or another client gets to answer.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(2);

/// Set when the compositor answers a [`sync`].
pub(crate) type Done = Arc<AtomicBool>;

pub(crate) fn wayland_error(error: impl std::fmt::Display) -> Error {
    Error::Wayland(error.to_string())
}

/// Waits for `fd` to be ready. False if `deadline` passes first.
pub(crate) fn wait(fd: impl AsFd, flags: PollFlags, deadline: Instant) -> bool {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(timeout) = Timespec::try_from(left) else {
            return false;
        };
        let mut fds = [PollFd::new(&fd, flags)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(ready) => return ready > 0,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// Sends the queued requests, giving a compositor that is behind a moment to
/// take them. What it does not take stays queued for the next flush.
pub(crate) fn flush(connection: &Connection) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match connection.flush() {
            Ok(()) => return Ok(()),
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                if !wait(connection.backend().poll_fd(), PollFlags::OUT, deadline) {
                    return Ok(());
                }
            }
            Err(error) => return Err(wayland_error(error)),
        }
    }
}

/// Handles the events that have arrived, without waiting for more.
pub(crate) fn pump<S>(queue: &mut EventQueue<S>, state: &mut S) -> Result<(), Error> {
    // Bounded, so that a compositor that never stops talking cannot keep us.
    for _ in 0..256 {
        queue.dispatch_pending(state).map_err(wayland_error)?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => return Err(wayland_error(error)),
        }
    }
    queue.dispatch_pending(state).map_err(wayland_error)?;
    Ok(())
}

/// Waits until the compositor has handled every request sent so far, handling
/// the events it sends.
pub(crate) fn sync<S>(
    connection: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
) -> Result<(), Error>
where
    S: Dispatch<WlCallback, Done> + 'static,
{
    let done = Done::default();
    connection.display().sync(&queue.handle(), done.clone());
    let deadline = Instant::now() + TIMEOUT;
    loop {
        flush(connection)?;
        queue.dispatch_pending(state).map_err(wayland_error)?;
        if done.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        if !wait(guard.connection_fd(), PollFlags::IN, deadline) {
            return Err(Error::Timeout);
        }
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => return Err(wayland_error(error)),
        }
    }
}
