//! The libei side: input through the connection `ConnectToEIS` gives.
//!
//! The pointer is placed in the compositor's own coordinates, in the region of
//! an input device that belongs to the shared stream, and keys are sent as
//! evdev codes under the compositor's keymap.

use std::io::ErrorKind;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use reis::handshake::{EiHandshaker, HandshakeResp};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::time::{ClockId, clock_gettime};

use crate::Error;
use crate::bus::lock;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long connecting waits for the first device, so that the first input is
/// not lost.
const DEVICE_WAIT: Duration = Duration::from_millis(500);
const MAX_KEYMAP: u32 = 4 << 20;
/// How long a server that is slow to read may hold up input.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// The most one `ei_text.utf8` request may carry; more breaks the protocol.
const MAX_TEXT_BYTES: usize = 254;

/// `text` in pieces one request can carry.
fn pieces(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(MAX_TEXT_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, rest) = text.split_at(end);
        text = rest;
        Some(piece)
    })
}

/// The stream that pointer positions are relative to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Aim<'a> {
    pub mapping_id: &'a str,
    pub position: Option<(i32, i32)>,
    /// KDE's regions may carry no mapping id, only their place.
    pub kde: bool,
    pub only_stream: bool,
}

/// What an input device's region is matched on.
#[derive(Debug, Clone, PartialEq)]
struct Area {
    mapping_id: Option<String>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// The index of the region that covers the stream `aim`: by mapping id, on
/// KDE by place, and failing those if there is only one of each.
fn find_area(areas: &[Area], aim: Aim<'_>) -> Option<usize> {
    let id = |area: &Area| area.mapping_id.clone().filter(|id| !id.is_empty());
    areas
        .iter()
        .position(|area| !aim.mapping_id.is_empty() && id(area).as_deref() == Some(aim.mapping_id))
        .or_else(|| {
            let (x, y) = aim.position.filter(|_| aim.kde)?;
            areas
                .iter()
                .position(|area| id(area).is_none() && area.x as i32 == x && area.y as i32 == y)
        })
        .or_else(|| (aim.only_stream && areas.len() == 1).then_some(0))
}

/// Where in `area` the position `(fx, fy)`, from 0 to 1, lies.
fn place(area: &Area, fx: f64, fy: f64) -> (f32, f32) {
    let along = |origin: u32, length: u32, fraction: f64| {
        let within = (fraction * f64::from(length)).clamp(0.0, f64::from(length.saturating_sub(1)));
        (f64::from(origin) + within) as f32
    };
    (
        along(area.x, area.width, fx),
        along(area.y, area.height, fy),
    )
}

/// The keyboard device, as needed to choose key codes for characters.
#[derive(Debug, Clone, Default)]
pub(crate) struct Keyboard {
    /// The XKB keymap's text.
    pub keymap: Option<Arc<str>>,
    pub locked: u32,
    pub group: u32,
}

struct Device {
    device: reis::event::Device,
    resumed: bool,
    keyboard: Keyboard,
}

#[derive(Default)]
struct State {
    devices: Vec<Device>,
    sequence: u32,
    dead: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// A device was resumed, or the connection ended.
    changed: Condvar,
    stop: AtomicBool,
}

pub(crate) struct Eis {
    context: ei::Context,
    connection: reis::event::Connection,
    shared: Arc<Shared>,
    wake: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

fn failed(error: impl std::fmt::Display) -> Error {
    Error::Failed {
        step: "ConnectToEIS",
        reason: error.to_string(),
    }
}

impl Eis {
    pub fn connect(fd: OwnedFd) -> Result<Self, Error> {
        let context = ei::Context::new(UnixStream::from(fd)).map_err(failed)?;
        let shared = Arc::new(Shared::default());
        let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC).map_err(failed)?);
        let (ready, connected) = mpsc::channel();
        let thread = {
            let (context, shared, wake) = (context.clone(), shared.clone(), wake.clone());
            thread::Builder::new()
                .name("goshview-eis".into())
                .spawn(move || run(&context, &shared, &wake, &ready))
                .map_err(failed)?
        };
        let connection = connected
            .recv()
            .map_err(|_| failed("the EIS thread stopped"))??;
        let eis = Self {
            context,
            connection,
            shared,
            wake,
            thread: Some(thread),
        };
        drop(eis.shared.changed.wait_timeout_while(
            lock(&eis.shared.state),
            DEVICE_WAIT,
            |state| !state.dead && !state.devices.iter().any(|d| d.resumed),
        ));
        Ok(eis)
    }

    /// Ends one group of events on `device` and sends it.
    fn frame(&self, device: &reis::event::Device) -> bool {
        let now = clock_gettime(ClockId::Monotonic);
        let micros = now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000;
        device.device().frame(self.connection.serial(), micros);
        self.flush()
    }

    /// Sends everything buffered, waiting for room in the socket: what stayed
    /// behind would go only with the next input.
    fn flush(&self) -> bool {
        let deadline = Instant::now() + FLUSH_TIMEOUT;
        loop {
            match self.context.flush() {
                Ok(()) => return true,
                Err(rustix::io::Errno::AGAIN) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    let mut fds = [PollFd::from_borrowed_fd(
                        self.context.as_fd(),
                        PollFlags::OUT,
                    )];
                    let _ = poll(&mut fds, Timespec::try_from(left).ok().as_ref());
                }
                Err(_) => return false,
            }
        }
    }

    /// The device to use for `capability` over the stream `aim`: one with a
    /// region there if there is one, else any.
    fn pointing(
        &self,
        state: &State,
        capability: DeviceCapability,
        aim: Aim<'_>,
    ) -> Option<reis::event::Device> {
        let usable = |d: &&Device| d.resumed && d.device.has_capability(capability);
        let absolute = self.absolute(state, aim).map(|(device, _)| device);
        absolute
            .filter(|device| device.has_capability(capability))
            .or_else(|| state.devices.iter().find(usable).map(|d| d.device.clone()))
    }

    /// The absolute pointing device and region for the stream `aim`.
    fn absolute(&self, state: &State, aim: Aim<'_>) -> Option<(reis::event::Device, Area)> {
        let (devices, areas): (Vec<_>, Vec<_>) = state
            .devices
            .iter()
            .filter(|d| d.resumed && d.device.has_capability(DeviceCapability::PointerAbsolute))
            .flat_map(|d| {
                d.device.regions().iter().map(|region| {
                    (
                        d.device.clone(),
                        Area {
                            mapping_id: region.mapping_id.clone(),
                            x: region.x,
                            y: region.y,
                            width: region.width,
                            height: region.height,
                        },
                    )
                })
            })
            .unzip();
        let found = find_area(&areas, aim)?;
        Some((devices[found].clone(), areas[found].clone()))
    }

    /// Moves the pointer to `(fx, fy)`, from 0 to 1, across the stream.
    pub fn motion(&self, aim: Aim<'_>, fx: f64, fy: f64) -> bool {
        let state = lock(&self.shared.state);
        let Some((device, area)) = self.absolute(&state, aim) else {
            return false;
        };
        let Some(pointer) = device.interface::<ei::PointerAbsolute>() else {
            return false;
        };
        let (x, y) = place(&area, fx, fy);
        pointer.motion_absolute(x, y);
        self.frame(&device)
    }

    pub fn button(&self, aim: Aim<'_>, code: u32, down: bool) -> bool {
        let state = lock(&self.shared.state);
        let Some(device) = self.pointing(&state, DeviceCapability::Button, aim) else {
            return false;
        };
        let Some(button) = device.interface::<ei::Button>() else {
            return false;
        };
        let state = if down {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        button.button(code, state);
        self.frame(&device)
    }

    pub fn scroll(&self, aim: Aim<'_>, dx: f64, dy: f64) -> bool {
        let state = lock(&self.shared.state);
        let Some(device) = self.pointing(&state, DeviceCapability::Scroll, aim) else {
            return false;
        };
        let Some(scroll) = device.interface::<ei::Scroll>() else {
            return false;
        };
        scroll.scroll(dx as f32, dy as f32);
        self.frame(&device)
    }

    fn resumed(state: &State, capability: DeviceCapability) -> Option<&Device> {
        state
            .devices
            .iter()
            .find(|d| d.resumed && d.device.has_capability(capability))
    }

    /// The keyboard that keys would go to now.
    pub fn keyboard(&self) -> Option<Keyboard> {
        let state = lock(&self.shared.state);
        Self::resumed(&state, DeviceCapability::Keyboard).map(|d| d.keyboard.clone())
    }

    /// Sends one evdev key code.
    pub fn key(&self, code: u32, down: bool) -> bool {
        let state = lock(&self.shared.state);
        let Some(device) = Self::resumed(&state, DeviceCapability::Keyboard) else {
            return false;
        };
        let Some(keyboard) = device.device.interface::<ei::Keyboard>() else {
            return false;
        };
        let key = if down {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        keyboard.key(code, key);
        self.frame(&device.device)
    }

    /// Types `text` through `ei_text`, which only newer compositors offer.
    /// False if there is no such device.
    pub fn text(&self, text: &str) -> bool {
        let state = lock(&self.shared.state);
        let Some(device) = Self::resumed(&state, DeviceCapability::Text) else {
            return false;
        };
        let Some(sink) = device.device.interface::<ei::Text>() else {
            return false;
        };
        for piece in pieces(text) {
            sink.utf8(piece);
            // One request to a frame.
            if !self.frame(&device.device) {
                break;
            }
        }
        true
    }
}

impl Drop for Eis {
    fn drop(&mut self) {
        // Says goodbye, so that the server does not take it for a crash.
        self.connection.connection().disconnect();
        let _ = self.context.flush();
        self.shared.stop.store(true, Ordering::Release);
        let _ = rustix::io::write(&*self.wake, &1u64.to_ne_bytes());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits until the socket has something to read, `wake` is written to, or
/// `timeout` passes. False on the last.
fn wait(context: &ei::Context, wake: &OwnedFd, timeout: Option<Duration>) -> bool {
    let mut fds = [
        PollFd::from_borrowed_fd(context.as_fd(), PollFlags::IN),
        PollFd::new(wake, PollFlags::IN),
    ];
    let timeout = timeout.and_then(|t| Timespec::try_from(t).ok());
    match poll(&mut fds, timeout.as_ref()) {
        Ok(ready) => ready > 0,
        Err(error) => error == rustix::io::Errno::INTR,
    }
}

/// Reads what has arrived. False once the connection has ended.
fn read(context: &ei::Context) -> bool {
    match context.read() {
        Ok(_) => true,
        Err(error) => error.kind() == ErrorKind::WouldBlock,
    }
}

fn next(context: &ei::Context) -> Result<Option<ei::Event>, String> {
    loop {
        match context.pending_event() {
            None => return Ok(None),
            Some(PendingRequestResult::Request(event)) => return Ok(Some(event)),
            // An event for an object already given up.
            Some(PendingRequestResult::InvalidObject(_)) => {}
            Some(PendingRequestResult::ParseError(error)) => return Err(error.to_string()),
        }
    }
}

fn handshake(context: &ei::Context, wake: &OwnedFd) -> Result<HandshakeResp, String> {
    let mut handshaker = EiHandshaker::new("goshview", ei::handshake::ContextType::Sender);
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !wait(context, wake, Some(left)) {
            return Err("the EIS server did not answer".into());
        }
        if !read(context) {
            return Err("the EIS server hung up".into());
        }
        while let Some(event) = next(context)? {
            if let Some(done) = handshaker.handle_event(event).map_err(|e| e.to_string())? {
                return Ok(done);
            }
        }
        context.flush().map_err(|e| e.to_string())?;
    }
}

/// The EIS thread: connects, then follows devices coming, going and changing.
fn run(
    context: &ei::Context,
    shared: &Shared,
    wake: &OwnedFd,
    ready: &mpsc::Sender<Result<reis::event::Connection, Error>>,
) {
    let response = match handshake(context, wake) {
        Ok(response) => response,
        Err(error) => {
            let _ = ready.send(Err(failed(error)));
            return;
        }
    };
    let mut converter = EiEventConverter::new(context, response);
    let _ = ready.send(Ok(converter.connection().clone()));

    // The handshake may have read past its own end.
    let mut open = true;
    while open && !shared.stop.load(Ordering::Acquire) {
        loop {
            match next(context) {
                Ok(Some(event)) => {
                    if converter.handle_event(event).is_err() {
                        open = false;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    open = false;
                    break;
                }
            }
        }
        while let Some(event) = converter.next_event() {
            open &= follow(shared, converter.connection(), event);
        }
        let _ = context.flush();
        if open {
            wait(context, wake, None);
            open = shared.stop.load(Ordering::Acquire) || read(context);
        }
    }
    let mut state = lock(&shared.state);
    state.devices.clear();
    state.dead = true;
    shared.changed.notify_all();
}

/// Applies one event. False once the server has disconnected us.
fn follow(shared: &Shared, connection: &reis::event::Connection, event: EiEvent) -> bool {
    let mut state = lock(&shared.state);
    match event {
        EiEvent::Disconnected(_) => return false,
        EiEvent::SeatAdded(added) => added.seat.bind_capabilities(
            DeviceCapability::Pointer
                | DeviceCapability::PointerAbsolute
                | DeviceCapability::Button
                | DeviceCapability::Scroll
                | DeviceCapability::Keyboard
                | DeviceCapability::Text,
        ),
        EiEvent::DeviceAdded(added) => {
            let keyboard = Keyboard {
                keymap: added.device.keymap().and_then(read_keymap),
                ..Keyboard::default()
            };
            state.devices.push(Device {
                device: added.device,
                resumed: false,
                keyboard,
            });
        }
        EiEvent::DeviceRemoved(removed) => state.devices.retain(|d| d.device != removed.device),
        EiEvent::DevicePaused(paused) => {
            if let Some(d) = state.devices.iter_mut().find(|d| d.device == paused.device) {
                d.resumed = false;
            }
        }
        EiEvent::DeviceResumed(resumed) => {
            state.sequence += 1;
            let sequence = state.sequence;
            if let Some(d) = state
                .devices
                .iter_mut()
                .find(|d| d.device == resumed.device)
            {
                d.resumed = true;
                d.device
                    .device()
                    .start_emulating(connection.serial(), sequence);
                shared.changed.notify_all();
            }
        }
        EiEvent::KeyboardModifiers(modifiers) => {
            if let Some(d) = state
                .devices
                .iter_mut()
                .find(|d| d.device == modifiers.device)
            {
                d.keyboard.locked = modifiers.locked;
                d.keyboard.group = modifiers.group;
            }
        }
        _ => {}
    }
    true
}

fn read_keymap(keymap: &reis::event::Keymap) -> Option<Arc<str>> {
    if keymap.type_ != ei::keyboard::KeymapType::Xkb || keymap.size > MAX_KEYMAP {
        return None;
    }
    let mut text = vec![0; keymap.size as usize];
    let mut filled = 0;
    while filled < text.len() {
        match rustix::io::pread(keymap.fd.as_fd(), &mut text[filled..], filled as u64) {
            Ok(0) | Err(_) => break,
            Ok(count) => filled += count,
        }
    }
    text.truncate(filled);
    // The server sends it with its terminating NUL.
    while text.last() == Some(&0) {
        text.pop();
    }
    String::from_utf8(text).ok().map(Arc::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(id: Option<&str>, x: u32, y: u32) -> Area {
        Area {
            mapping_id: id.map(str::to_owned),
            x,
            y,
            width: 1920,
            height: 1080,
        }
    }

    fn aim(mapping_id: &str, position: Option<(i32, i32)>) -> Aim<'_> {
        Aim {
            mapping_id,
            position,
            kde: false,
            only_stream: false,
        }
    }

    #[test]
    fn finds_the_region_by_mapping_id() {
        let areas = [area(Some("a"), 0, 0), area(Some("b"), 1920, 0)];
        assert_eq!(find_area(&areas, aim("b", None)), Some(1));
        assert_eq!(find_area(&areas, aim("c", None)), None);
        assert_eq!(find_area(&areas, aim("", None)), None);
    }

    #[test]
    fn places_match_only_on_kde_and_only_without_an_id() {
        let areas = [area(None, 0, 0), area(None, 1920, 0)];
        let mut wanted = aim("", Some((1920, 0)));
        assert_eq!(find_area(&areas, wanted), None);
        wanted.kde = true;
        assert_eq!(find_area(&areas, wanted), Some(1));
        assert_eq!(find_area(&[area(Some("x"), 1920, 0)], wanted), None);
    }

    #[test]
    fn a_single_region_serves_a_single_stream() {
        let mut wanted = aim("", None);
        wanted.only_stream = true;
        // Also when the region has an id and the stream none.
        assert_eq!(find_area(&[area(Some("x"), 0, 0)], wanted), Some(0));
        assert_eq!(
            find_area(&[area(None, 0, 0), area(None, 1920, 0)], wanted),
            None
        );
    }

    #[test]
    fn splits_text_between_characters() {
        assert_eq!(pieces("").count(), 0);
        assert_eq!(pieces("abc").collect::<Vec<_>>(), ["abc"]);
        let long = "é€😀".repeat(100);
        let cut: Vec<&str> = pieces(&long).collect();
        assert!(
            cut.iter()
                .all(|p| !p.is_empty() && p.len() <= MAX_TEXT_BYTES)
        );
        assert_eq!(cut.concat(), long);
        assert_eq!(cut.len(), 4);
    }

    #[test]
    fn keeps_positions_inside_the_region() {
        let area = area(None, 1920, 100);
        assert_eq!(place(&area, 0.0, 0.0), (1920.0, 100.0));
        assert_eq!(place(&area, 0.5, 0.5), (2880.0, 640.0));
        assert_eq!(place(&area, 1.0, 1.0), (3839.0, 1179.0));
        assert_eq!(place(&area, -1.0, 7.0), (1920.0, 1179.0));
    }
}
