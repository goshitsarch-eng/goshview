//! Runs a session over a UDP socket on two threads: one blocks on the socket,
//! the other owns the session and sleeps until a datagram, a command or a
//! deadline.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket as RawSocket, Type};

use super::{HostEvent, HostSession, ViewerEvent, ViewerSession, Wire, WireError};

const SOCKET_BUFFER: usize = 1024 * 1024;
const RECEIVE_POLL: Duration = Duration::from_millis(100);
/// Datagrams handled before deadlines are looked at again.
const BATCH: usize = 64;

/// A session the driver can run.
pub trait Peer: Send + 'static {
    type Event;
    fn handle_datagram(
        &mut self,
        now: Instant,
        from: SocketAddr,
        datagram: &mut [u8],
        wire: &mut dyn Wire,
    );
    fn pump(&mut self, now: Instant, wire: &mut dyn Wire) -> Instant;
    fn poll_event(&mut self) -> Option<Self::Event>;
    fn close(&mut self, now: Instant, wire: &mut dyn Wire);
}

macro_rules! peer {
    ($session:ty, $event:ty) => {
        impl Peer for $session {
            type Event = $event;
            fn handle_datagram(
                &mut self,
                now: Instant,
                from: SocketAddr,
                datagram: &mut [u8],
                wire: &mut dyn Wire,
            ) {
                <$session>::handle_datagram(self, now, from, datagram, wire);
            }
            fn pump(&mut self, now: Instant, wire: &mut dyn Wire) -> Instant {
                <$session>::pump(self, now, wire)
            }
            fn poll_event(&mut self) -> Option<$event> {
                <$session>::poll_event(self)
            }
            fn close(&mut self, now: Instant, wire: &mut dyn Wire) {
                <$session>::close(self, now, wire);
            }
        }
    };
}

peer!(HostSession, HostEvent);
peer!(ViewerSession, ViewerEvent);

/// A bound UDP socket, dual-stack where the system allows.
pub struct Socket {
    udp: UdpSocket,
    dual_stack: bool,
}

impl Socket {
    /// Binds an ephemeral port on all interfaces.
    pub fn bind() -> io::Result<Self> {
        match Self::bind_to(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)) {
            Ok(socket) => Ok(socket),
            Err(_) => Self::bind_to(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        }
    }

    fn bind_to(addr: SocketAddr) -> io::Result<Self> {
        let raw = RawSocket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
        let dual_stack = addr.is_ipv6();
        if dual_stack {
            raw.set_only_v6(false)?;
        }
        // Larger buffers are an optimisation the system may refuse.
        let _ = raw.set_send_buffer_size(SOCKET_BUFFER);
        let _ = raw.set_recv_buffer_size(SOCKET_BUFFER);
        raw.bind(&addr.into())?;
        Ok(Self {
            udp: raw.into(),
            dual_stack,
        })
    }

    pub fn port(&self) -> io::Result<u16> {
        Ok(self.udp.local_addr()?.port())
    }

    /// Whether IPv6 addresses can be reached as well as IPv4.
    pub fn is_dual_stack(&self) -> bool {
        self.dual_stack
    }
}

struct SocketWire<'a>(&'a Socket);

impl Wire for SocketWire<'_> {
    fn send(&mut self, to: SocketAddr, datagram: &[u8]) -> Result<(), WireError> {
        let to = match to {
            SocketAddr::V4(v4) if self.0.dual_stack => {
                SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
            }
            other => other,
        };
        match self.0.udp.send_to(datagram, to) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(WireError::WouldBlock),
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => Err(WireError::NoBuffers),
            Err(_) => Err(WireError::Failed),
        }
    }
}

type Command<P> = Box<dyn FnOnce(&mut P, Instant, &mut dyn Wire) + Send>;

enum Input<P: Peer> {
    Datagram(SocketAddr, Vec<u8>),
    Command(Command<P>),
    Stop,
}

/// A session running on its own threads. Dropping it closes the session.
pub struct Driver<P: Peer> {
    input: mpsc::Sender<Input<P>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    session_thread: ThreadId,
}

impl<P: Peer> Driver<P> {
    /// Starts running `peer`. `on_event` is called on the session thread.
    pub fn spawn(
        mut peer: P,
        socket: Socket,
        mut on_event: impl FnMut(P::Event) + Send + 'static,
    ) -> io::Result<Self> {
        let (input, inputs) = mpsc::channel::<Input<P>>();
        let stop = Arc::new(AtomicBool::new(false));

        socket.udp.set_read_timeout(Some(RECEIVE_POLL))?;
        let reader = socket.udp.try_clone()?;
        let reader_input = input.clone();
        let reader_stop = Arc::clone(&stop);
        let receive = thread::Builder::new()
            .name("rtc-receive".into())
            .spawn(move || receive(reader, reader_input, reader_stop))?;

        let session_stop = Arc::clone(&stop);
        let session = thread::Builder::new()
            .name("rtc-session".into())
            .spawn(move || {
                let mut wire = SocketWire(&socket);
                let mut wake = peer.pump(Instant::now(), &mut wire);
                // Only `Input::Stop` ends the loop, so that everything queued
                // before it is still done.
                'running: loop {
                    let wait = wake.saturating_duration_since(Instant::now());
                    let mut next = match inputs.recv_timeout(wait) {
                        Ok(input) => Some(input),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    let mut handled = 0;
                    while let Some(input) = next {
                        let now = Instant::now();
                        match input {
                            Input::Datagram(from, mut datagram) => {
                                peer.handle_datagram(now, from, &mut datagram, &mut wire);
                            }
                            Input::Command(command) => command(&mut peer, now, &mut wire),
                            Input::Stop => break 'running,
                        }
                        handled += 1;
                        next = if handled < BATCH {
                            inputs.try_recv().ok()
                        } else {
                            None
                        };
                    }
                    wake = peer.pump(Instant::now(), &mut wire);
                    while let Some(event) = peer.poll_event() {
                        on_event(event);
                    }
                }
                // Send what the last commands queued, then say goodbye.
                peer.pump(Instant::now(), &mut wire);
                peer.close(Instant::now(), &mut wire);
                session_stop.store(true, Ordering::Release);
            })?;

        let session_thread = session.thread().id();
        Ok(Self {
            input,
            stop,
            threads: vec![receive, session],
            session_thread,
        })
    }

    /// Runs `command` on the session thread. Returns false if it has stopped.
    pub fn send(
        &self,
        command: impl FnOnce(&mut P, Instant, &mut dyn Wire) + Send + 'static,
    ) -> bool {
        !self.stop.load(Ordering::Acquire)
            && self.input.send(Input::Command(Box::new(command))).is_ok()
    }

    /// Runs `query` on the session thread and waits for its result. Returns
    /// `None` if the session has stopped or this is the session thread.
    pub fn query<T: Send + 'static>(
        &self,
        query: impl FnOnce(&mut P) -> T + Send + 'static,
    ) -> Option<T> {
        if thread::current().id() == self.session_thread {
            return None;
        }
        let (reply, answer) = mpsc::sync_channel(1);
        self.send(move |peer, _, _| {
            let _ = reply.send(query(peer));
        });
        answer.recv().ok()
    }
}

impl<P: Peer> Driver<P> {
    /// Closes the session and waits for its threads.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.input.send(Input::Stop);
        // A driver stopped from its own event callback cannot join itself.
        if thread::current().id() != self.session_thread {
            for thread in self.threads.drain(..) {
                let _ = thread.join();
            }
        }
    }
}

impl<P: Peer> Drop for Driver<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn receive<P: Peer>(socket: UdpSocket, input: mpsc::Sender<Input<P>>, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Acquire) {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => {
                if input
                    .send(Input::Datagram(from, buf[..len].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        // Windows reports an ICMP port-unreachable this way.
                        | io::ErrorKind::ConnectionReset
                ) => {}
            // Do not spin if the socket has become unusable.
            Err(_) => thread::sleep(RECEIVE_POLL),
        }
    }
}
