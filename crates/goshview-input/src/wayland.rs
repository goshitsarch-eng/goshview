//! The virtual pointer and keyboard, over the wlroots protocols.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;

use goshview_media::{GesturePhase, InputSink, Modifiers};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::time::{ClockId, clock_gettime};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_keyboard::{self, KeymapFormat, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use crate::Error;
use crate::connection::{self, Done};
use crate::keyboard::{Device, Keyboard, MAX_KEYMAP_BYTES, ModState};

/// The most characters one [`InputSink::text`] call types.
const MAX_TEXT_KEYS: usize = 4096;
/// How many characters are typed before waiting for the compositor to catch up.
const TEXT_CHUNK: usize = 64;
/// Scales a browser's scroll distance, in pixels, to the compositor's.
const SCROLL_SCALE: f64 = 0.30;

/// A virtual pointer and keyboard on a wlroots compositor, aimed at one output.
///
/// Positions are fractions of that output. Without an output, or while the
/// named one does not exist, they are fractions of the whole layout.
///
/// On a rotated or flipped output the compositor reads positions in the
/// output's own orientation, before its transform: that of the buffers screen
/// copy yields. A capture that turns the picture upright has to turn positions
/// back.
///
/// The keyboard uses the seat's layout, so a viewer's key codes mean what the
/// same keys would mean on the host's keyboard. Dropping releases every held
/// key and button.
///
/// Nothing reads the connection between calls. A host that keeps one idle for
/// long should call [`Self::sync`] now and then, and replace it if that fails.
pub struct WaylandInput {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
}

struct State {
    seat: Option<WlSeat>,
    seat_keyboard: Option<WlKeyboard>,
    /// With the protocol version, which decides whether an output can be named.
    pointer_manager: Option<(ZwlrVirtualPointerManagerV1, u32)>,
    keyboard_manager: Option<ZwpVirtualKeyboardManagerV1>,
    xdg_manager: Option<ZxdgOutputManagerV1>,
    outputs: Vec<Output>,
    /// The output to point at.
    target: Option<String>,
    outputs_changed: bool,
    /// Something new was bound whose first events are still to come.
    needs_roundtrip: bool,
    pointer: Option<Pointer>,
    /// The held buttons, one bit per DOM button number.
    buttons: u8,
    keyboard: Keyboard,
    device: Option<VirtualKeyboard>,
}

struct Output {
    /// The registry name of the global.
    global: u32,
    proxy: WlOutput,
    xdg: Option<ZxdgOutputV1>,
    name: Option<String>,
    xdg_name: Option<String>,
}

impl Output {
    /// The name capture knows this output by.
    fn name(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.xdg_name.clone())
            .unwrap_or_else(|| format!("wl_output-{}", self.global))
    }
}

struct Pointer {
    proxy: ZwlrVirtualPointerV1,
    /// The output it is bound to, by registry name.
    output: Option<u32>,
}

struct VirtualKeyboard {
    proxy: ZwpVirtualKeyboardV1,
    connection: Connection,
}

/// A keymap in an anonymous file, NUL terminated as compositors expect.
fn keymap_file(keymap: &str) -> std::io::Result<(OwnedFd, u32)> {
    let mut file = File::from(memfd_create("goshview-keymap", MemfdFlags::CLOEXEC)?);
    file.write_all(keymap.as_bytes())?;
    file.write_all(&[0])?;
    let size = u32::try_from(keymap.len() + 1).map_err(std::io::Error::other)?;
    Ok((file.into(), size))
}

impl Device for VirtualKeyboard {
    fn keymap(&mut self, keymap: &str) -> bool {
        let Ok((fd, size)) = keymap_file(keymap) else {
            return false;
        };
        self.proxy
            .keymap(KeymapFormat::XkbV1.into(), fd.as_fd(), size);
        // Each keymap queued holds a file descriptor.
        connection::flush(&self.connection).is_ok()
    }

    fn key(&mut self, key: u32, down: bool) {
        let state = if down {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.proxy.key(now_ms(), key, state.into());
    }

    fn modifiers(&mut self, m: ModState) {
        self.proxy
            .modifiers(m.depressed, m.latched, m.locked, m.group);
    }
}

/// The time on input events, on the clock compositors use. It wraps.
fn now_ms() -> u32 {
    let now = clock_gettime(ClockId::Monotonic);
    (now.tv_sec as u64)
        .wrapping_mul(1000)
        .wrapping_add(now.tv_nsec as u64 / 1_000_000) as u32
}

/// The evdev code of a DOM button number.
fn button_code(button: u32) -> Option<u32> {
    // BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_EXTRA.
    [0x110, 0x112, 0x111, 0x113, 0x114]
        .get(button as usize)
        .copied()
}

fn finite_or_zero(n: f64) -> f64 {
    if n.is_finite() { n } else { 0.0 }
}

fn motion(pointer: &ZwlrVirtualPointerV1, x: f64, y: f64) {
    let scale = |n: f64| (finite_or_zero(n).clamp(0.0, 1.0) * 65535.0).round() as u32;
    pointer.motion_absolute(now_ms(), scale(x), scale(y), 65535, 65535);
    pointer.frame();
}

fn scroll_axis(pointer: &ZwlrVirtualPointerV1, axis: Axis, distance: f64) {
    // The wire has steps of 1/256; a movement never rounds away to nothing.
    let mut steps = (distance * 256.0).round();
    if steps == 0.0 {
        steps = distance.signum();
    }
    pointer.axis(now_ms(), axis, steps / 256.0);
    // Before 0.20, wlroots gave the source to the axis named last, so this has
    // to follow each axis.
    pointer.axis_source(AxisSource::Continuous);
}

impl State {
    fn release_buttons(&mut self) {
        let held = std::mem::take(&mut self.buttons);
        let Some(pointer) = &self.pointer else {
            return;
        };
        if held == 0 {
            return;
        }
        let time = now_ms();
        for button in (0..8).filter(|button| held & (1 << button) != 0) {
            if let Some(code) = button_code(button) {
                pointer.proxy.button(time, code, ButtonState::Released);
            }
        }
        pointer.proxy.frame();
    }

    fn destroy_pointer(&mut self) {
        self.release_buttons();
        if let Some(pointer) = self.pointer.take() {
            pointer.proxy.destroy();
        }
    }

    /// Makes the virtual pointer, or remakes it if the output to bind it to has
    /// changed.
    fn bind_pointer(&mut self, queue: &QueueHandle<Self>) {
        self.outputs_changed = false;
        let Some((manager, version)) = self.pointer_manager.clone() else {
            return;
        };
        let output = self
            .target
            .as_ref()
            .filter(|_| version >= 2)
            .and_then(|target| self.outputs.iter().find(|o| o.name() == *target))
            .map(|o| (o.global, o.proxy.clone()));
        let global = output.as_ref().map(|(global, _)| *global);
        if self.pointer.as_ref().is_some_and(|p| p.output == global) {
            return;
        }
        self.destroy_pointer();
        let seat = self.seat.as_ref();
        let proxy = match &output {
            Some((_, output)) => {
                manager.create_virtual_pointer_with_output(seat, Some(output), queue, ())
            }
            None => manager.create_virtual_pointer(seat, queue, ()),
        };
        self.pointer = Some(Pointer {
            proxy,
            output: global,
        });
    }

    fn attach_xdg_outputs(&mut self, queue: &QueueHandle<Self>) {
        let Some(manager) = &self.xdg_manager else {
            return;
        };
        for output in self.outputs.iter_mut().filter(|o| o.xdg.is_none()) {
            output.xdg = Some(manager.get_xdg_output(&output.proxy, queue, output.global));
            self.needs_roundtrip = true;
        }
    }

    fn remove_output(&mut self, global: u32) {
        let Some(index) = self.outputs.iter().position(|o| o.global == global) else {
            return;
        };
        if self
            .pointer
            .as_ref()
            .is_some_and(|p| p.output == Some(global))
        {
            self.destroy_pointer();
        }
        let output = self.outputs.remove(index);
        if let Some(xdg) = output.xdg {
            xdg.destroy();
        }
        if output.proxy.version() >= 3 {
            output.proxy.release();
        }
        self.outputs_changed = true;
    }
}

impl WaylandInput {
    /// Connects to the compositor at `$WAYLAND_DISPLAY` and aims the pointer at
    /// `output`, a [`goshview_media::Display::id`].
    pub fn new(output: Option<&str>) -> Result<Self, Error> {
        let connection = Connection::connect_to_env().map_err(Error::Connect)?;
        let keyboard = Keyboard::new().ok_or(Error::Keymap)?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut input = Self {
            connection,
            queue,
            state: State {
                seat: None,
                seat_keyboard: None,
                pointer_manager: None,
                keyboard_manager: None,
                xdg_manager: None,
                outputs: Vec::new(),
                target: output.map(str::to_owned),
                outputs_changed: false,
                needs_roundtrip: false,
                pointer: None,
                buttons: 0,
                keyboard,
                device: None,
            },
        };
        input.settle()?;

        let state = &mut input.state;
        if state.pointer_manager.is_none() && state.keyboard_manager.is_none() {
            return Err(Error::Unsupported("virtual pointer or virtual keyboard"));
        }
        let queue = input.queue.handle();
        state.bind_pointer(&queue);
        if let (Some(manager), Some(seat)) = (&state.keyboard_manager, &state.seat) {
            let mut device = VirtualKeyboard {
                proxy: manager.create_virtual_keyboard(seat, &queue, ()),
                connection: input.connection.clone(),
            };
            if state.keyboard.attach(&mut device) {
                state.device = Some(device);
            } else {
                device.proxy.destroy();
            }
        }
        input.settle()?;
        Ok(input)
    }

    /// Aims the pointer at another output, releasing any held buttons.
    pub fn set_output(&mut self, output: Option<&str>) -> Result<(), Error> {
        self.state.target = output.map(str::to_owned);
        self.settle()?;
        self.state.bind_pointer(&self.queue.handle());
        connection::flush(&self.connection)
    }

    /// Whether the pointer is bound to the output asked for.
    pub fn is_on_output(&self) -> bool {
        self.state
            .pointer
            .as_ref()
            .is_some_and(|p| p.output.is_some())
    }

    pub fn has_pointer(&self) -> bool {
        self.state.pointer.is_some()
    }

    pub fn has_keyboard(&self) -> bool {
        self.state.device.is_some()
    }

    /// Waits for the compositor to have handled all the input so far. An error
    /// means this can inject nothing more and should be replaced.
    pub fn sync(&mut self) -> Result<(), Error> {
        connection::sync(&self.connection, &mut self.queue, &mut self.state)
    }

    /// Syncs until the compositor announces nothing new.
    fn settle(&mut self) -> Result<(), Error> {
        for _ in 0..3 {
            self.state.needs_roundtrip = false;
            self.sync()?;
            if !self.state.needs_roundtrip {
                break;
            }
        }
        Ok(())
    }

    /// Takes in what has changed on the compositor since the last input.
    /// Injection is best effort: a broken connection shows in [`Self::sync`].
    fn prepare(&mut self) {
        let _ = connection::pump(&mut self.queue, &mut self.state);
        if self.state.needs_roundtrip {
            let _ = self.settle();
        }
        if self.state.outputs_changed || self.state.pointer.is_none() {
            self.state.bind_pointer(&self.queue.handle());
        }
    }

    fn flush(&self) {
        let _ = connection::flush(&self.connection);
    }

    fn with_keyboard(&mut self, f: impl FnOnce(&mut Keyboard, &mut VirtualKeyboard)) {
        if let Some(device) = &mut self.state.device {
            f(&mut self.state.keyboard, device);
        }
    }
}

impl InputSink for WaylandInput {
    fn pointer_move(&mut self, x: f64, y: f64) {
        self.prepare();
        if let Some(pointer) = &self.state.pointer {
            motion(&pointer.proxy, x, y);
        }
        self.flush();
    }

    fn pointer_button(&mut self, button: u32, down: bool) {
        let Some(code) = button_code(button) else {
            return;
        };
        self.prepare();
        if let Some(pointer) = &self.state.pointer {
            let state = if down {
                self.state.buttons |= 1 << button;
                ButtonState::Pressed
            } else {
                self.state.buttons &= !(1 << button);
                ButtonState::Released
            };
            pointer.proxy.button(now_ms(), code, state);
            pointer.proxy.frame();
        }
        self.flush();
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        let [dx, dy] = [dx, dy].map(|d| finite_or_zero(d).clamp(-10000.0, 10000.0));
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        self.prepare();
        if let Some(pointer) = &self.state.pointer {
            for (axis, distance) in [(Axis::VerticalScroll, dy), (Axis::HorizontalScroll, dx)] {
                if distance != 0.0 {
                    scroll_axis(&pointer.proxy, axis, distance * SCROLL_SCALE);
                }
            }
            pointer.proxy.frame();
        }
        self.flush();
    }

    fn key(&mut self, code: &str, down: bool, modifiers: Modifiers) {
        self.prepare();
        self.with_keyboard(|keyboard, device| keyboard.key(code, down, modifiers, device));
        self.flush();
    }

    fn text(&mut self, text: &str) {
        self.prepare();
        let mut left = MAX_TEXT_KEYS;
        let mut rest = text;
        while !rest.is_empty() && left > 0 {
            let mut end = rest
                .char_indices()
                .nth(TEXT_CHUNK)
                .map_or(rest.len(), |(at, _)| at);
            // A CR LF pair is one Enter, so it stays together.
            if rest[..end].ends_with('\r') && rest[end..].starts_with('\n') {
                end += 1;
            }
            let (chunk, tail) = rest.split_at(end);
            rest = tail;
            self.with_keyboard(|keyboard, device| left -= keyboard.text(chunk, left, device));
            // Unread events, and keymaps the focused client has yet to read,
            // would otherwise pile up until the connection is dropped.
            if !rest.is_empty() && self.sync().is_err() {
                return;
            }
        }
        self.flush();
    }

    /// A pinch is Control plus scrolling, which is what applications zoom on.
    fn magnify(&mut self, phase: GesturePhase, position: Option<(f64, f64)>, amount: f64) {
        self.prepare();
        if phase == GesturePhase::End {
            self.with_keyboard(|keyboard, device| keyboard.pinch_ctrl(false, device));
        } else {
            if let (Some(pointer), Some((x, y))) = (&self.state.pointer, position) {
                motion(&pointer.proxy, x, y);
            }
            self.with_keyboard(|keyboard, device| keyboard.pinch_ctrl(true, device));
            let amount = finite_or_zero(amount).clamp(-4.0, 4.0);
            if let Some(pointer) = &self.state.pointer
                && amount != 0.0
            {
                scroll_axis(&pointer.proxy, Axis::VerticalScroll, -amount * 100.0);
                pointer.proxy.frame();
            }
        }
        self.flush();
    }

    fn release_all(&mut self) {
        self.state.release_buttons();
        self.with_keyboard(|keyboard, device| keyboard.release_all(device));
        self.flush();
    }
}

impl Drop for WaylandInput {
    fn drop(&mut self) {
        self.release_all();
        // A compositor may drop what is still unread when a client hangs up.
        let _ = self.sync();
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
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == WlSeat::interface().name && state.seat.is_none() {
                    state.seat = Some(registry.bind(name, version.min(9), queue, ()));
                    state.needs_roundtrip = true;
                } else if interface == ZwlrVirtualPointerManagerV1::interface().name
                    && state.pointer_manager.is_none()
                {
                    let version = version.min(2);
                    let manager = registry.bind(name, version, queue, ());
                    state.pointer_manager = Some((manager, version));
                } else if interface == ZwpVirtualKeyboardManagerV1::interface().name
                    && state.keyboard_manager.is_none()
                {
                    state.keyboard_manager = Some(registry.bind(name, 1, queue, ()));
                } else if interface == ZxdgOutputManagerV1::interface().name
                    && state.xdg_manager.is_none()
                {
                    state.xdg_manager = Some(registry.bind(name, version.min(3), queue, ()));
                    state.attach_xdg_outputs(queue);
                } else if interface == WlOutput::interface().name {
                    state.outputs.push(Output {
                        global: name,
                        proxy: registry.bind(name, version.min(4), queue, name),
                        xdg: None,
                        name: None,
                        xdg_name: None,
                    });
                    state.outputs_changed = true;
                    state.needs_roundtrip = true;
                    state.attach_xdg_outputs(queue);
                }
            }
            wl_registry::Event::GlobalRemove { name } => state.remove_output(name),
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        if capabilities.contains(wl_seat::Capability::Keyboard) {
            if state.seat_keyboard.is_none() {
                state.seat_keyboard = Some(seat.get_keyboard(queue, ()));
                state.needs_roundtrip = true;
            }
        } else if let Some(keyboard) = state.seat_keyboard.take()
            && keyboard.version() >= 3
        {
            keyboard.release();
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let size = size as usize;
                if size == 0 || size > MAX_KEYMAP_BYTES {
                    return;
                }
                let mut keymap = vec![0; size];
                if File::from(fd).read_exact_at(&mut keymap, 0).is_ok()
                    && let Ok(keymap) = std::str::from_utf8(&keymap)
                {
                    state.keyboard.seat_keymap(keymap);
                }
            }
            wl_keyboard::Event::Modifiers { group, .. } => state.keyboard.seat_group(group),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.iter_mut().find(|o| o.global == global)
        {
            output.name = Some(name);
            state.outputs_changed = true;
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event
            && let Some(output) = state.outputs.iter_mut().find(|o| o.global == global)
        {
            output.xdg_name = Some(name);
            state.outputs_changed = true;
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

delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ZxdgOutputManagerV1);
