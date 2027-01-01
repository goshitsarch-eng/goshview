//! A small HTTP/1.1 server: a thread per connection, with limits on their
//! number, the size of requests and every wait.

mod request;
mod response;

pub(crate) use request::{Body, BodyError, Head, percent_decode};
pub(crate) use response::Response;

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::Limits;
use crate::lock;
use request::{Deadline, HeadError, Reader, read_head};

/// How long a closing connection reads what the client still sends, so that the
/// response is not lost to a reset.
const LINGER: Duration = Duration::from_secs(1);
const LINGER_BYTES: usize = 1024 * 1024;

pub(crate) struct Request<'a> {
    pub head: Head,
    pub body: Body<'a>,
    pub peer: SocketAddr,
    /// Unique among all connections of the process.
    pub connection: u64,
}

pub(crate) trait Handler: Send + Sync + 'static {
    fn handle(&self, request: &mut Request<'_>) -> Response;
}

struct Shared {
    limits: Limits,
    per_address: Option<usize>,
    stopping: AtomicBool,
    open: Mutex<HashMap<u64, (IpAddr, TcpStream)>>,
    closed: Condvar,
}

/// Removes a connection from the count however its thread ends.
struct Open {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Open {
    fn drop(&mut self) {
        lock(&self.shared.open).remove(&self.id);
        self.shared.closed.notify_all();
    }
}

pub(crate) struct Listener {
    shared: Arc<Shared>,
    address: SocketAddr,
    acceptor: Option<JoinHandle<()>>,
}

impl Listener {
    /// Serves `listener`, which the caller bound.
    pub fn start(
        listener: TcpListener,
        limits: Limits,
        per_address: Option<usize>,
        handler: Arc<dyn Handler>,
    ) -> io::Result<Self> {
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            limits,
            per_address,
            stopping: AtomicBool::new(false),
            open: Mutex::default(),
            closed: Condvar::new(),
        });
        let accepting = shared.clone();
        let acceptor = thread::Builder::new()
            .name("http-accept".to_owned())
            .spawn(move || accept(&listener, &accepting, &handler))?;
        Ok(Self {
            shared,
            address,
            acceptor: Some(acceptor),
        })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// Shuts down every connection but `keep`.
    pub fn disconnect(&self, keep: Option<u64>) {
        for (id, (_, stream)) in lock(&self.shared.open).iter() {
            if Some(*id) != keep {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }

    /// Stops listening and shuts down every connection but `keep`, which may
    /// still send its response.
    pub fn close(&mut self, keep: Option<u64>) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        if let Some(acceptor) = self.acceptor.take() {
            // Wake the accept call with a connection of our own.
            let mut wake = self.address;
            if wake.ip().is_unspecified() {
                wake.set_ip(match wake {
                    SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                    SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
                });
            }
            if TcpStream::connect_timeout(&wake, Duration::from_secs(1)).is_ok() {
                let _ = acceptor.join();
            }
        }
        self.disconnect(keep);
    }

    /// Waits for the connections of a closed listener to end.
    pub fn wait(&self, patience: Duration) {
        let until = Instant::now() + patience;
        let mut open = lock(&self.shared.open);
        while !open.is_empty() {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            open = self
                .shared
                .closed
                .wait_timeout(open, left)
                .map(|(open, _)| open)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if self.acceptor.is_some() {
            self.close(None);
        }
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>, handler: &Arc<dyn Handler>) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let accepted = listener.accept();
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok((stream, peer)) = accepted else {
            // Out of file descriptors, say: do not spin.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        #[cfg(test)]
        let peer = crate::test_clients::accepted(peer, stream.local_addr().unwrap());
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        {
            let mut open = lock(&shared.open);
            let full = open.len() >= shared.limits.max_connections
                || shared.per_address.is_some_and(|most| {
                    open.values().filter(|(ip, _)| *ip == peer.ip()).count() >= most
                });
            if full {
                continue;
            }
            let Ok(clone) = stream.try_clone() else {
                continue;
            };
            open.insert(id, (peer.ip(), clone));
        }
        let guard = Open {
            shared: shared.clone(),
            id,
        };
        let handler = handler.clone();
        // If no thread can be had, dropping the closure undoes the admission.
        let _ = thread::Builder::new()
            .name("http".to_owned())
            .spawn(move || serve(stream, peer, &guard, handler.as_ref()));
    }
}

fn serve(stream: TcpStream, peer: SocketAddr, connection: &Open, handler: &dyn Handler) {
    let shared = &connection.shared;
    let limits = &shared.limits;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(limits.write));
    let mut reader = Reader::new(stream);
    let mut patience = limits.idle;
    while !shared.stopping.load(Ordering::SeqCst) {
        let (head, framing) = match read_head(&mut reader, patience, limits) {
            Ok(parsed) => parsed,
            Err(HeadError::Gone) => return,
            Err(HeadError::Status(status)) => {
                let message = match status {
                    431 => "Request header fields too large",
                    _ => "Bad request",
                };
                let _ = Response::error(status, message).write(&mut reader.stream(), false, false);
                linger(&mut reader);
                return;
            }
        };
        patience = limits.keep_alive;
        let keep_alive = head.keep_alive();
        let head_only = head.method == "HEAD";
        let expects_continue = head.http11
            && head
                .header("Expect")
                .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
        let body = Body::new(
            &mut reader,
            framing,
            expects_continue,
            Deadline::within(limits.body, limits.read),
        );
        let mut request = Request {
            head,
            body,
            peer,
            connection: connection.id,
        };
        let response = handler.handle(&mut request);
        let consumed = request.body.is_finished();
        let keep_alive = keep_alive
            && consumed
            && response.status < 400
            && !shared.stopping.load(Ordering::SeqCst);
        if response
            .write(&mut reader.stream(), head_only, keep_alive)
            .is_err()
        {
            return;
        }
        if !keep_alive {
            if !consumed || !reader.buffered().is_empty() {
                linger(&mut reader);
            }
            return;
        }
    }
}

fn linger(reader: &mut Reader) {
    let mut stream = reader.stream();
    let _ = stream.shutdown(Shutdown::Write);
    let until = Instant::now() + LINGER;
    let mut rest = [0; 4096];
    let mut total = 0;
    while total < LINGER_BYTES {
        let Some(left) = until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            break;
        };
        if stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut rest) {
            Ok(0) | Err(_) => break,
            Ok(count) => total += count,
        }
    }
}
