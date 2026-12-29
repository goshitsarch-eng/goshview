//! The clipboard, over ext-data-control-v1 or wlr-data-control-unstable-v1.
//!
//! A selection lives only as long as the client that set it answers requests to
//! paste it, so a thread keeps doing that until the [`Clipboard`] is dropped.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::pipe::{PipeFlags, pipe_with};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

use crate::Error;
use crate::connection::{self, Done, TIMEOUT, wayland_error};

/// The most that is read from or written to the clipboard.
pub const MAX_CLIPBOARD_BYTES: usize = 16 << 20;
/// How long a client that asked to paste may take nothing before it is dropped.
const PASTE_STALL: Duration = Duration::from_secs(30);

const TEXT: &str = "text/plain;charset=utf-8";
/// What password managers offer alongside a secret.
const SECRET: &str = "x-kde-passwordManagerHint";
/// Offered with any textual data, as `wl-copy` does, for clients that only ask
/// for plain text.
const TEXT_ALIASES: [&str; 5] = [TEXT, "text/plain", "TEXT", "STRING", "UTF8_STRING"];

/// What [`Clipboard::read`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Contents {
    Empty,
    /// A password manager's secret, which is not to be passed on.
    Secret,
    /// Text comes as `text/plain;charset=utf-8` unless another type was asked
    /// for.
    Data {
        mime: String,
        data: Vec<u8>,
    },
    /// Only formats that are neither text, PNG nor the one asked for.
    Other,
}

type Offers = Vec<(String, Arc<[u8]>)>;

/// The formats to offer for one piece of data.
fn offers_for(mime: &str, data: Vec<u8>) -> Offers {
    let data: Arc<[u8]> = data.into();
    let mut offers = vec![(mime.to_owned(), data.clone())];
    let textual = mime.starts_with("text/") || TEXT_ALIASES.contains(&mime);
    if textual {
        add_aliases(&mut offers, &data);
    }
    offers
}

fn add_aliases(offers: &mut Offers, text: &Arc<[u8]>) {
    for alias in TEXT_ALIASES {
        if !offers.iter().any(|(mime, _)| mime == alias) {
            offers.push((alias.to_owned(), text.clone()));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Choice<'a> {
    Secret,
    /// The type to ask for, and the type to report it as.
    Take(&'a str, &'a str),
    Other,
}

/// Picks which of the offered types to read.
fn choose<'a>(offered: &'a [String], preferred: Option<&str>) -> Choice<'a> {
    let find = |wanted: &str| {
        offered
            .iter()
            .map(String::as_str)
            .find(|mime| mime.eq_ignore_ascii_case(wanted))
    };
    if find(SECRET).is_some() {
        return Choice::Secret;
    }
    let as_text = |mime: &'a str| {
        let plain = mime == "text/plain" || mime == "UTF8_STRING";
        Choice::Take(mime, if plain { TEXT } else { mime })
    };
    if let Some(mime) = preferred.and_then(find) {
        return as_text(mime);
    }
    if let Some(mime) = [TEXT, "text/plain", "UTF8_STRING"]
        .into_iter()
        .find_map(find)
    {
        return Choice::Take(mime, TEXT);
    }
    if let Some(mime) = find("image/png") {
        return Choice::Take(mime, "image/png");
    }
    // Whatever other text there is stands in for plain text.
    offered
        .iter()
        .find(|mime| mime.starts_with("text/") || *mime == "STRING" || *mime == "TEXT")
        .map_or(Choice::Other, |mime| Choice::Take(mime, TEXT))
}

#[derive(Default)]
struct Changes {
    count: Mutex<u64>,
    changed: Condvar,
}

impl Changes {
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        *self.lock() += 1;
        self.changed.notify_all();
    }
}

/// The answer to a read: either nothing to transfer, or a pipe to drain.
enum Reading {
    Done(Contents),
    Pipe { mime: String, pipe: OwnedFd },
}

enum Command {
    Read {
        preferred: Option<String>,
        reply: Sender<Result<Reading, Error>>,
    },
    Write {
        offers: Offers,
        reply: Sender<Result<(), Error>>,
    },
}

/// A command waiting for the compositor to catch up before it is answered.
enum Request {
    Read {
        preferred: Option<String>,
        reply: Sender<Result<Reading, Error>>,
    },
    Written {
        reply: Sender<Result<(), Error>>,
    },
}

type Pending = Mutex<Option<Request>>;

/// A paste in progress.
struct Transfer {
    pipe: File,
    data: Arc<[u8]>,
    written: usize,
    deadline: Instant,
}

impl Transfer {
    /// Writes what the pipe will take. False once there is nothing left to do.
    fn progress(&mut self) -> bool {
        while self.written < self.data.len() {
            match self.pipe.write(&self.data[self.written..]) {
                Ok(0) => return false,
                Ok(count) => {
                    self.written += count;
                    self.deadline = Instant::now() + PASTE_STALL;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    return Instant::now() < self.deadline;
                }
                Err(_) => return false,
            }
        }
        false
    }
}

/// The MIME types an offer lists.
type Offered = Mutex<Vec<String>>;

macro_rules! both_protocols {
    ($name:ident, $ext:ty, $wlr:ty) => {
        enum $name {
            Ext($ext),
            Wlr($wlr),
        }
    };
}
both_protocols!(
    Manager,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1
);
both_protocols!(
    Device,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1
);
both_protocols!(
    Source,
    ext_data_control_source_v1::ExtDataControlSourceV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1
);
both_protocols!(
    Offer,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1
);

impl Offer {
    fn types(&self) -> Vec<String> {
        let types = match self {
            Self::Ext(offer) => offer.data::<Offered>(),
            Self::Wlr(offer) => offer.data::<Offered>(),
        };
        types.map_or_else(Vec::new, |types| {
            types.lock().unwrap_or_else(PoisonError::into_inner).clone()
        })
    }

    fn receive(&self, mime: &str, pipe: &OwnedFd) {
        match self {
            Self::Ext(offer) => offer.receive(mime.to_owned(), pipe.as_fd()),
            Self::Wlr(offer) => offer.receive(mime.to_owned(), pipe.as_fd()),
        }
    }

    fn destroy(self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

impl Source {
    fn id(&self) -> ObjectId {
        match self {
            Self::Ext(source) => source.id(),
            Self::Wlr(source) => source.id(),
        }
    }

    fn destroy(self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

struct State {
    seat: Option<WlSeat>,
    ext: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    wlr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    /// The current selection, if there is one.
    selection: Option<Offer>,
    /// The selection this client set, while it is current.
    source: Option<Source>,
    transfers: Vec<Transfer>,
    /// Requests the compositor has caught up with.
    ready: Vec<Request>,
    changes: Arc<Changes>,
    /// The compositor took the device away.
    finished: bool,
}

impl State {
    fn select(&mut self, offer: Option<Offer>) {
        if let Some(old) = std::mem::replace(&mut self.selection, offer) {
            old.destroy();
        }
        self.changes.bump();
    }

    fn paste(&mut self, offers: &Offers, mime: &str, pipe: OwnedFd) {
        let Some((_, data)) = offers.iter().find(|(offered, _)| offered == mime) else {
            return;
        };
        if fcntl_setfl(&pipe, OFlags::NONBLOCK).is_ok() {
            self.transfers.push(Transfer {
                pipe: pipe.into(),
                data: data.clone(),
                written: 0,
                deadline: Instant::now() + PASTE_STALL,
            });
        }
    }

    /// Another client's selection replaced this source.
    fn cancelled(&mut self, id: &ObjectId) {
        if self.source.as_ref().is_some_and(|s| s.id() == *id)
            && let Some(source) = self.source.take()
        {
            source.destroy();
        }
    }
}

impl State {
    /// Connects and takes in what the compositor offers.
    fn connect() -> Result<(Connection, EventQueue<Self>, Self), Error> {
        let connection = Connection::connect_to_env().map_err(Error::Connect)?;
        let mut queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut state = Self {
            seat: None,
            ext: None,
            wlr: None,
            selection: None,
            source: None,
            transfers: Vec::new(),
            ready: Vec::new(),
            changes: Arc::default(),
            finished: false,
        };
        connection::sync(&connection, &mut queue, &mut state)?;
        Ok((connection, queue, state))
    }
}

struct Worker {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    device: Device,
    commands: Receiver<Command>,
    /// Becomes readable when there are commands.
    wake: OwnedFd,
}

impl Worker {
    fn handle(&mut self, command: Command) {
        let request = match command {
            Command::Read { preferred, reply } => Request::Read { preferred, reply },
            Command::Write { offers, reply } => {
                self.set_selection(offers);
                Request::Written { reply }
            }
        };
        // The answer to this comes after every event already on its way.
        self.connection
            .display()
            .sync(&self.queue.handle(), Mutex::new(Some(request)));
    }

    fn set_selection(&mut self, offers: Offers) {
        let queue = self.queue.handle();
        let mimes: Vec<String> = offers.iter().map(|(mime, _)| mime.clone()).collect();
        let data = Arc::new(offers);
        let source = match (&self.manager, &self.device) {
            (Manager::Ext(manager), Device::Ext(device)) => {
                let source = manager.create_data_source(&queue, data);
                mimes.into_iter().for_each(|mime| source.offer(mime));
                device.set_selection(Some(&source));
                Source::Ext(source)
            }
            (Manager::Wlr(manager), Device::Wlr(device)) => {
                let source = manager.create_data_source(&queue, data);
                mimes.into_iter().for_each(|mime| source.offer(mime));
                device.set_selection(Some(&source));
                Source::Wlr(source)
            }
            // The device comes from the manager.
            _ => return,
        };
        if let Some(old) = self.state.source.replace(source) {
            old.destroy();
        }
    }

    fn answer(&mut self, request: Request) {
        match request {
            Request::Written { reply } => {
                let _ = reply.send(Ok(()));
            }
            Request::Read { preferred, reply } => {
                let _ = reply.send(self.start_read(preferred.as_deref()));
            }
        }
    }

    fn start_read(&mut self, preferred: Option<&str>) -> Result<Reading, Error> {
        let Some(offer) = &self.state.selection else {
            return Ok(Reading::Done(Contents::Empty));
        };
        let offered = offer.types();
        let (ask, report) = match choose(&offered, preferred) {
            Choice::Secret => return Ok(Reading::Done(Contents::Secret)),
            Choice::Other => return Ok(Reading::Done(Contents::Other)),
            Choice::Take(ask, report) => (ask, report),
        };
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).map_err(std::io::Error::from)?;
        offer.receive(ask, &write);
        connection::flush(&self.connection)?;
        Ok(Reading::Pipe {
            mime: report.to_owned(),
            pipe: read,
        })
    }

    /// Serves the compositor and the commands until the clipboard is dropped.
    fn run(mut self) -> Result<(), Error> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(wayland_error)?;
            loop {
                match self.commands.try_recv() {
                    Ok(command) => self.handle(command),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            for request in std::mem::take(&mut self.state.ready) {
                self.answer(request);
            }
            if self.state.finished {
                return Err(Error::Wayland("the data control device is gone".into()));
            }
            self.wait()?;
            self.state.transfers.retain_mut(Transfer::progress);
        }
    }

    /// Sleeps until there is something to do.
    fn wait(&mut self) -> Result<(), Error> {
        let flushed = match self.connection.flush() {
            Ok(()) => true,
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) => return Err(wayland_error(error)),
        };
        let Some(guard) = self.queue.prepare_read() else {
            return Ok(());
        };
        let socket = guard.connection_fd();
        let mut flags = PollFlags::IN;
        flags.set(PollFlags::OUT, !flushed);
        let mut fds = vec![
            PollFd::new(&socket, flags),
            PollFd::new(&self.wake, PollFlags::IN),
        ];
        let transfers = &self.state.transfers;
        fds.extend(
            transfers
                .iter()
                .map(|t| PollFd::new(&t.pipe, PollFlags::OUT)),
        );
        let timeout = transfers
            .iter()
            .map(|t| t.deadline)
            .min()
            .and_then(|deadline| {
                Timespec::try_from(deadline.saturating_duration_since(Instant::now())).ok()
            });
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(()),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let readable = fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
        let woken = !fds[1].revents().is_empty();
        drop(fds);
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(wayland_error(error)),
            }
        }
        if woken {
            // The pipe does not block, and holds only wake-ups.
            let _ = rustix::io::read(&self.wake, &mut [0u8; 64]);
        }
        Ok(())
    }
}

/// Reads a paste to its end, within the time and size allowed.
fn drain(pipe: OwnedFd) -> Result<Vec<u8>, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let mut pipe = File::from(pipe);
    let mut data = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        if !connection::wait(&pipe, PollFlags::IN, deadline) {
            return Err(Error::Timeout);
        }
        match pipe.read(&mut chunk) {
            Ok(0) => return Ok(data),
            Ok(count) if data.len() + count > MAX_CLIPBOARD_BYTES => return Err(Error::TooLarge),
            Ok(count) => data.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// The seat's clipboard. What is written stays on it until the `Clipboard` is
/// dropped or another client copies something, so keep one for as long as the
/// host runs.
pub struct Clipboard {
    commands: Option<Sender<Command>>,
    wake: OwnedFd,
    changes: Arc<Changes>,
    worker: Option<JoinHandle<()>>,
}

fn lost() -> Error {
    Error::Wayland("the clipboard connection is lost".into())
}

impl Clipboard {
    /// Connects to the compositor at `$WAYLAND_DISPLAY`. Fails if it has no
    /// data-control protocol.
    pub fn new() -> Result<Self, Error> {
        Self::connect(true)
    }

    fn connect(allow_ext: bool) -> Result<Self, Error> {
        let (connection, mut queue, mut state) = State::connect()?;
        let handle = queue.handle();
        let changes = state.changes.clone();
        let manager = state
            .ext
            .take()
            .filter(|_| allow_ext)
            .map(Manager::Ext)
            .or_else(|| state.wlr.take().map(Manager::Wlr))
            .ok_or(Error::Unsupported("data control"))?;
        let seat = state.seat.as_ref().ok_or(Error::Unsupported("seat"))?;
        let device = match &manager {
            Manager::Ext(manager) => Device::Ext(manager.get_data_device(seat, &handle, ())),
            Manager::Wlr(manager) => Device::Wlr(manager.get_data_device(seat, &handle, ())),
        };
        // Takes in the selection there already is.
        connection::sync(&connection, &mut queue, &mut state)?;

        let (sender, commands) = mpsc::channel();
        let (wake_read, wake) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(std::io::Error::from)?;
        let worker = Worker {
            connection,
            queue,
            state,
            manager,
            device,
            commands,
            wake: wake_read,
        };
        let worker = std::thread::Builder::new()
            .name("goshview-clipboard".into())
            // A failure shows as a lost connection at the next call.
            .spawn(move || drop(worker.run()))?;
        Ok(Self {
            commands: Some(sender),
            wake,
            changes,
            worker: Some(worker),
        })
    }

    fn wake(&self) {
        // A full pipe already wakes the worker.
        let _ = rustix::io::write(&self.wake, &[0]);
    }

    fn ask<T>(
        &self,
        command: impl FnOnce(Sender<Result<T, Error>>) -> Command,
    ) -> Result<T, Error> {
        let (reply, answer) = mpsc::channel();
        self.commands
            .as_ref()
            .ok_or_else(lost)?
            .send(command(reply))
            .map_err(|_| lost())?;
        self.wake();
        answer.recv_timeout(TIMEOUT).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => Error::Timeout,
            mpsc::RecvTimeoutError::Disconnected => lost(),
        })?
    }

    /// Reads the clipboard, in the `preferred` MIME type if it is offered and
    /// otherwise as text or a PNG.
    pub fn read(&self, preferred: Option<&str>) -> Result<Contents, Error> {
        let preferred = preferred.map(str::to_owned);
        match self.ask(|reply| Command::Read { preferred, reply })? {
            Reading::Done(contents) => Ok(contents),
            Reading::Pipe { mime, pipe } => Ok(Contents::Data {
                mime,
                data: drain(pipe)?,
            }),
        }
    }

    /// Puts `data` on the clipboard as `mime`. Textual types are offered as
    /// plain text too.
    pub fn write(&self, mime: &str, data: Vec<u8>) -> Result<(), Error> {
        if data.len() > MAX_CLIPBOARD_BYTES {
            return Err(Error::TooLarge);
        }
        let offers = offers_for(mime, data);
        self.ask(|reply| Command::Write { offers, reply })
    }

    /// Puts HTML on the clipboard, with `text` for applications that paste
    /// plain text. With no `text`, those get the markup.
    pub fn write_html(&self, html: &str, text: &str) -> Result<(), Error> {
        if html.len().max(text.len()) > MAX_CLIPBOARD_BYTES {
            return Err(Error::TooLarge);
        }
        let mut offers = vec![("text/html".to_owned(), Arc::from(html.as_bytes()))];
        let plain = if text.is_empty() { html } else { text };
        add_aliases(&mut offers, &Arc::from(plain.as_bytes()));
        self.ask(|reply| Command::Write { offers, reply })
    }

    /// Counts how often the clipboard has changed, including by this
    /// `Clipboard`'s own writes.
    pub fn changes(&self) -> u64 {
        *self.changes.lock()
    }

    /// Waits up to `timeout` for [`Self::changes`] to pass `seen`, and returns
    /// the count.
    pub fn wait_for_change(&self, seen: u64, timeout: Duration) -> u64 {
        let (count, _) = self
            .changes
            .changed
            .wait_timeout_while(self.changes.lock(), timeout, |count| *count <= seen)
            .unwrap_or_else(PoisonError::into_inner);
        *count
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.commands = None;
        self.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        if interface == WlSeat::interface().name && state.seat.is_none() {
            state.seat = Some(registry.bind(name, 1, queue, ()));
        } else if interface
            == ext_data_control_manager_v1::ExtDataControlManagerV1::interface().name
        {
            state.ext = Some(registry.bind(name, 1, queue, ()));
        } else if interface
            == zwlr_data_control_manager_v1::ZwlrDataControlManagerV1::interface().name
        {
            state.wlr = Some(registry.bind(name, 1, queue, ()));
        }
    }
}

impl Dispatch<WlCallback, Done> for State {
    fn event(
        _: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        done: &Done,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        done.store(true, Ordering::Relaxed);
    }
}

impl Dispatch<WlCallback, Pending> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        pending: &Pending,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let request = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        state.ready.extend(request);
    }
}

delegate_noop!(State: ignore WlSeat);

/// The two protocols differ only in their names.
macro_rules! data_control {
    ($variant:ident, $device_mod:ident::$Device:ident, $manager_mod:ident::$Manager:ident,
     $source_mod:ident::$Source:ident, $offer_mod:ident::$Offer:ident) => {
        delegate_noop!(State: $manager_mod::$Manager);

        impl Dispatch<$device_mod::$Device, ()> for State {
            fn event(
                state: &mut Self,
                _: &$device_mod::$Device,
                event: $device_mod::Event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device_mod::Event::Selection { id } => state.select(id.map(Offer::$variant)),
                    $device_mod::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    $device_mod::Event::Finished => state.finished = true,
                    _ => {}
                }
            }

            event_created_child!(State, $device_mod::$Device, [
                $device_mod::EVT_DATA_OFFER_OPCODE => ($offer_mod::$Offer, Offered::default()),
            ]);
        }

        impl Dispatch<$offer_mod::$Offer, Offered> for State {
            fn event(
                _: &mut Self,
                _: &$offer_mod::$Offer,
                event: $offer_mod::Event,
                offered: &Offered,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer_mod::Event::Offer { mime_type } = event {
                    offered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(mime_type);
                }
            }
        }

        impl Dispatch<$source_mod::$Source, Arc<Offers>> for State {
            fn event(
                state: &mut Self,
                source: &$source_mod::$Source,
                event: $source_mod::Event,
                offers: &Arc<Offers>,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source_mod::Event::Send { mime_type, fd } => {
                        state.paste(offers, &mime_type, fd);
                    }
                    $source_mod::Event::Cancelled => state.cancelled(&source.id()),
                    _ => {}
                }
            }
        }
    };
}

data_control!(
    Ext,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_source_v1::ExtDataControlSourceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1
);
data_control!(
    Wlr,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1
);

#[cfg(test)]
mod tests;
