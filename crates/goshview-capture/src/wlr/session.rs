//! The capture thread.

use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use goshview_media::PixelFormat;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

use super::shm::Mapping;
use super::{Picture, Shared, lock};
use crate::compositor::CursorHide;
use crate::outputs::Outputs;
use crate::pacing::{Pacer, Settle};
use crate::{Compositor, Error};

/// One buffer for the compositor to write, one with the newest frame and one
/// with the consumer.
const SLOTS: usize = 3;

/// How long to leave a compositor that failed to copy a frame.
const RETRY: Duration = Duration::from_millis(50);

/// The shape of a shared-memory buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Layout {
    wl_format: wl_shm::Format,
    format: PixelFormat,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug)]
struct Slot {
    buffer: wl_buffer::WlBuffer,
    memory: Arc<Mapping>,
    layout: Layout,
}

/// A frame asked for and not yet delivered.
#[derive(Debug)]
struct InFlight {
    proxy: zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    slot: usize,
    offered: Option<Layout>,
    /// When the copy was requested.
    copy_sent: Option<Instant>,
    y_invert: bool,
}

#[derive(Debug, Clone, Copy)]
enum Outcome {
    Ready,
    Failed,
}

struct Session {
    compositor: Compositor,
    shared: Arc<Shared>,

    outputs: Outputs,
    shm: Option<wl_shm::WlShm>,
    surfaces: Option<wl_compositor::WlCompositor>,
    screencopy: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    idle_manager: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,

    /// The display asked for; empty for the primary one.
    wanted: String,
    /// The registry name of the output being captured.
    target: Option<u32>,
    target_name: String,
    headless: bool,

    slots: [Option<Slot>; SLOTS],
    frame: Option<InFlight>,
    outcome: Option<Outcome>,
    /// Whether to wait for the screen to change, rather than copy it as is.
    use_damage: bool,
    /// The shape of the newest frame delivered.
    published: Option<Layout>,
    show_cursor: bool,
    cursor_hide: Option<CursorHide>,
    pacer: Pacer,
    settle: Settle,
    next_capture: Instant,
    started: Instant,
    /// Set when capture cannot go on.
    fatal: Option<Error>,
}

/// Records why the thread ended and wakes whoever waits for a frame, also if
/// it panics.
struct Close {
    shared: Arc<Shared>,
    reason: String,
}

impl Drop for Close {
    fn drop(&mut self) {
        lock(&self.shared.mailbox).closed = Some(std::mem::take(&mut self.reason));
        self.shared.arrived.notify_all();
    }
}

pub(super) fn run(
    compositor: Compositor,
    wanted: String,
    shared: Arc<Shared>,
    started: SyncSender<Result<(), Error>>,
) {
    let mut close = Close {
        shared: shared.clone(),
        reason: "the capture thread died".into(),
    };
    let (mut session, connection, mut queue) = match Session::open(compositor, wanted, shared) {
        Ok(open) => open,
        Err(error) => {
            close.reason = error.to_string();
            let _ = started.send(Err(error));
            return;
        }
    };
    let _ = started.send(Ok(()));
    close.reason = match session.run(&connection, &mut queue) {
        Ok(()) => "capture stopped".into(),
        Err(error) => error.to_string(),
    };
}

fn wayland(error: impl std::fmt::Display) -> Error {
    Error::Wayland(error.to_string())
}

impl Session {
    fn open(
        compositor: Compositor,
        wanted: String,
        shared: Arc<Shared>,
    ) -> Result<(Self, Connection, EventQueue<Self>), Error> {
        compositor.wake_displays();
        let connection = Connection::connect_to_env().map_err(wayland)?;
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());

        let now = Instant::now();
        let mut session = Self {
            compositor,
            pacer: Pacer::new(shared.fps.load(Ordering::SeqCst)),
            show_cursor: shared.show_cursor.load(Ordering::SeqCst),
            shared,
            outputs: Outputs::default(),
            shm: None,
            surfaces: None,
            screencopy: None,
            idle_manager: None,
            wanted,
            target: None,
            target_name: String::new(),
            headless: false,
            slots: Default::default(),
            frame: None,
            outcome: None,
            use_damage: false,
            published: None,
            cursor_hide: None,
            settle: Settle::new(now),
            next_capture: now,
            started: now,
            fatal: None,
        };
        // The globals, then what the outputs say about themselves.
        queue.roundtrip(&mut session).map_err(wayland)?;
        queue.roundtrip(&mut session).map_err(wayland)?;
        session.outputs.name_the_rest();

        if session.shm.is_none() || session.screencopy.is_none() {
            return Err(Error::Unsupported("the compositor has no wlr-screencopy"));
        }
        session.outputs.changed = false;
        session.select_target(now);
        if session.target.is_none() {
            return Err(Error::NoOutput);
        }
        // Keeps the screen from blanking for as long as the connection lasts.
        if let (Some(surfaces), Some(manager)) = (&session.surfaces, &session.idle_manager) {
            let surface = surfaces.create_surface(&qh, ());
            manager.create_inhibitor(&surface, &qh, ());
        }
        Ok((session, connection, queue))
    }

    fn run(&mut self, connection: &Connection, queue: &mut EventQueue<Self>) -> Result<(), Error> {
        let qh = queue.handle();
        loop {
            queue.dispatch_pending(self).map_err(wayland)?;
            if self.shared.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            if let Some(error) = self.fatal.take() {
                return Err(error);
            }
            let now = Instant::now();
            self.apply_controls(now);
            self.finish_frame(now);
            self.follow_outputs(now);
            if now >= self.next_capture {
                self.start_frame(&qh);
            }
            self.repeat_last(now);
            match connection.flush() {
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                flushed => flushed.map_err(wayland)?,
            }
            self.wait(queue)?;
        }
    }

    /// Sleeps until the compositor speaks, a handle wakes us or something is
    /// due.
    fn wait(&mut self, queue: &mut EventQueue<Self>) -> Result<(), Error> {
        let Some(guard) = queue.prepare_read() else {
            // Events are already waiting to be dispatched.
            return Ok(());
        };
        let next_capture =
            (self.frame.is_none() && self.target.is_some()).then_some(self.next_capture);
        let timeout = [next_capture, self.repeat_due()]
            .into_iter()
            .flatten()
            .min()
            .map(|at| Timespec::try_from(at.saturating_duration_since(Instant::now())))
            .transpose()
            .map_err(wayland)?;
        let (readable, woken) = {
            let socket = guard.connection_fd();
            let mut fds = [
                PollFd::new(&socket, PollFlags::IN),
                PollFd::from_borrowed_fd(self.shared.wake.as_fd(), PollFlags::IN),
            ];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(wayland(e)),
            }
            (
                fds[0]
                    .revents()
                    .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
                fds[1].revents().contains(PollFlags::IN),
            )
        };
        if readable {
            match guard.read() {
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                read => {
                    read.map_err(wayland)?;
                }
            }
        }
        if woken {
            let _ = rustix::io::read(&self.shared.wake, &mut [0u8; 8]);
        }
        Ok(())
    }

    fn apply_controls(&mut self, now: Instant) {
        if self.pacer.set_fps(self.shared.fps.load(Ordering::SeqCst)) {
            self.next_capture = self.next_capture.min(now);
        }
        let show_cursor = self.shared.show_cursor.load(Ordering::SeqCst);
        if show_cursor != self.show_cursor {
            self.show_cursor = show_cursor;
            self.sync_cursor_hide();
            self.restart(now);
        }
        if self.shared.settle.swap(false, Ordering::SeqCst) {
            self.settle.request(now);
        }
    }

    /// Gives up the frame in flight and asks for the screen as it is now.
    fn restart(&mut self, now: Instant) {
        if let Some(frame) = self.frame.take() {
            frame.proxy.destroy();
        }
        self.outcome = None;
        self.use_damage = false;
        self.next_capture = now;
    }

    fn follow_outputs(&mut self, now: Instant) {
        if self
            .target
            .is_some_and(|global| self.outputs.get(global).is_none())
        {
            self.target = None;
            self.restart(now);
            self.sync_cursor_hide();
            self.outputs.changed = true;
        }
        if self.target.is_none() && std::mem::take(&mut self.outputs.changed) {
            self.select_target(now);
        }
    }

    fn target_mode(&self) -> Option<(i32, i32)> {
        let output = self.target.and_then(|global| self.outputs.get(global));
        output.map(|o| o.mode)
    }

    /// Picks the output asked for, else the primary one, else any.
    fn select_target(&mut self, now: Instant) {
        let primary = self
            .compositor
            .list_displays()
            .ok()
            .and_then(|list| list.into_iter().find(|d| d.primary))
            .map(|d| d.id);
        let wanted = [&self.wanted, &self.target_name]
            .into_iter()
            .find(|name| !name.is_empty())
            .or(primary.as_ref());

        let named = || self.outputs.list.iter().filter(|o| !o.name.is_empty());
        let chosen = named()
            .find(|o| Some(&o.name) == wanted)
            .or_else(|| named().find(|o| Some(&o.name) == primary.as_ref()))
            .or_else(|| named().next());
        let Some(chosen) = chosen else {
            return;
        };
        self.target = Some(chosen.global);
        self.target_name = chosen.name.clone();
        self.headless = self.compositor.is_headless(&self.target_name);
        *lock(&self.shared.display_id) = self.target_name.clone();
        self.sync_cursor_hide();
        self.restart(now);
    }

    fn sync_cursor_hide(&mut self) {
        let hide = self.target.is_some() && self.headless && !self.show_cursor;
        if !hide {
            self.cursor_hide = None;
        } else if self.cursor_hide.is_none() {
            self.cursor_hide = self.compositor.hide_cursor();
        }
    }

    fn start_frame(&mut self, qh: &QueueHandle<Self>) {
        if self.frame.is_some() {
            return;
        }
        let output = self.target.and_then(|global| self.outputs.get(global));
        let (Some(screencopy), Some(output)) = (&self.screencopy, output) else {
            return;
        };
        // Not the newest frame's buffer, nor the consumer's.
        let free = |s: &Option<Slot>| s.as_ref().is_none_or(|s| Arc::strong_count(&s.memory) == 1);
        let Some(slot) = self.slots.iter().position(free) else {
            return;
        };
        let overlay_cursor = i32::from(self.show_cursor);
        let proxy = screencopy.capture_output(overlay_cursor, &output.proxy, qh, ());
        self.frame = Some(InFlight {
            proxy,
            slot,
            offered: None,
            copy_sent: None,
            y_invert: false,
        });
    }

    /// Hands the compositor a buffer of the shape it offered.
    fn copy(&mut self, qh: &QueueHandle<Self>) {
        let (Some(frame), Some(shm)) = (&mut self.frame, &self.shm) else {
            return;
        };
        if frame.copy_sent.is_some() {
            return;
        }
        let Some(layout) = frame.offered else {
            self.fatal = Some(Error::Unsupported(
                "the compositor offers no 32-bit pixel format",
            ));
            return;
        };
        let slot = &mut self.slots[frame.slot];
        if slot.as_ref().is_none_or(|s| s.layout != layout) {
            if let Some(old) = slot.take() {
                old.buffer.destroy();
            }
            match Slot::new(shm, layout, qh) {
                Ok(new) => *slot = Some(new),
                Err(_) => {
                    self.outcome = Some(Outcome::Failed);
                    return;
                }
            }
        }
        let Some(slot) = slot else {
            return;
        };
        // A frame of a new shape is wanted now: the damage that came with the
        // change may already have gone into a frame of the old one.
        let same_shape = self.published == Some(layout);
        if self.use_damage && same_shape && frame.proxy.version() >= 2 {
            frame.proxy.copy_with_damage(&slot.buffer);
        } else {
            frame.proxy.copy(&slot.buffer);
        }
        frame.copy_sent = Some(Instant::now());
    }

    fn finish_frame(&mut self, now: Instant) {
        let Some(outcome) = self.outcome.take() else {
            return;
        };
        let Some(frame) = self.frame.take() else {
            return;
        };
        frame.proxy.destroy();
        match outcome {
            Outcome::Ready => self.publish(&frame, now),
            Outcome::Failed => {
                self.use_damage = false;
                self.next_capture = now + RETRY;
            }
        }
    }

    fn publish(&mut self, frame: &InFlight, now: Instant) {
        let Some(slot) = &mut self.slots[frame.slot] else {
            return;
        };
        let layout = slot.layout;
        let mut y_invert = frame.y_invert;
        if y_invert && let Some(memory) = Arc::get_mut(&mut slot.memory) {
            // SAFETY: the copy is finished and no other has been requested.
            let data = unsafe { memory.bytes_mut() };
            flip_rows(data, layout.stride as usize);
            y_invert = false;
        }
        let picture = Picture {
            memory: slot.memory.clone(),
            width: layout.width,
            height: layout.height,
            stride: layout.stride,
            format: layout.format,
            captured: now,
            y_invert,
        };
        let mut mailbox = lock(&self.shared.mailbox);
        mailbox.latest = Some(picture);
        mailbox.fresh = true;
        mailbox.settle = false;
        drop(mailbox);
        self.shared.arrived.notify_all();

        self.published = Some(layout);
        self.use_damage = true;
        let monitor_hz = self
            .target
            .and_then(|global| self.outputs.get(global))
            .map_or(0, |o| o.refresh_hz);
        self.next_capture = self.pacer.frame_ready(now, monitor_hz);
        self.settle.frame_ready(now);
    }

    fn repeat_due(&self) -> Option<Instant> {
        // Nothing to repeat before the first frame.
        self.published?;
        // The screen is known to be still from the moment a request for its
        // next change goes unanswered. With no output, nothing will change.
        let quiet_since = match &self.frame {
            Some(frame) => frame.copy_sent,
            None => self.target.is_none().then_some(self.started),
        };
        self.settle.due(self.pacer.interval(), quiet_since)
    }

    fn repeat_last(&mut self, now: Instant) {
        if self.repeat_due().is_none_or(|due| now < due) {
            return;
        }
        let mut mailbox = lock(&self.shared.mailbox);
        // A consumer that is still busy does without this one.
        if !mailbox.fresh
            && !mailbox.lent
            && let Some(latest) = &mut mailbox.latest
        {
            latest.captured = now;
            mailbox.fresh = true;
            mailbox.settle = true;
            self.shared.arrived.notify_all();
        }
        drop(mailbox);
        self.settle.step(now);
    }
}

impl Slot {
    fn new(
        shm: &wl_shm::WlShm,
        layout: Layout,
        qh: &QueueHandle<Session>,
    ) -> std::io::Result<Self> {
        let size = u64::from(layout.stride) * u64::from(layout.height);
        let size = i32::try_from(size).map_err(std::io::Error::other)?;
        let (memory, file) = Mapping::new(size as usize)?;
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(
            0,
            layout.width as i32,
            layout.height as i32,
            layout.stride as i32,
            layout.wl_format,
            qh,
            (),
        );
        pool.destroy();
        Ok(Self {
            buffer,
            memory: Arc::new(memory),
            layout,
        })
    }
}

fn pixel_format(format: wl_shm::Format) -> Option<PixelFormat> {
    use wl_shm::Format;
    Some(match format {
        Format::Xrgb8888 => PixelFormat::Xrgb8888,
        Format::Argb8888 => PixelFormat::Argb8888,
        Format::Xbgr8888 => PixelFormat::Xbgr8888,
        Format::Abgr8888 => PixelFormat::Abgr8888,
        Format::Bgrx8888 => PixelFormat::Bgrx8888,
        Format::Bgra8888 => PixelFormat::Bgra8888,
        Format::Rgbx8888 => PixelFormat::Rgbx8888,
        Format::Rgba8888 => PixelFormat::Rgba8888,
        Format::Xbgr2101010 => PixelFormat::Xbgr2101010,
        Format::Abgr2101010 => PixelFormat::Abgr2101010,
        _ => return None,
    })
}

/// Turns a bottom-to-top image the right way up.
fn flip_rows(data: &mut [u8], stride: usize) {
    if stride == 0 {
        return;
    }
    let rows = data.len() / stride;
    let (top, bottom) = data.split_at_mut(rows / 2 * stride);
    for (a, b) in top
        .chunks_exact_mut(stride)
        .zip(bottom.rchunks_exact_mut(stride))
    {
        a.swap_with_slice(b);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Session {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                use zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as Screencopy;
                use zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 as IdleManager;
                if interface == wl_shm::WlShm::interface().name {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                } else if interface == wl_compositor::WlCompositor::interface().name {
                    state.surfaces = Some(registry.bind(name, version.min(4), qh, ()));
                } else if interface == Screencopy::interface().name {
                    state.screencopy = Some(registry.bind(name, version.min(3), qh, ()));
                } else if interface == IdleManager::interface().name {
                    state.idle_manager = Some(registry.bind(name, 1, qh, ()));
                } else {
                    state
                        .outputs
                        .global(registry, name, &interface, version, qh);
                }
            }
            wl_registry::Event::GlobalRemove { name } => state.outputs.remove(name),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Session {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let before = state.target_mode();
        state.outputs.output_event(*global, event);
        // A request made for the old mode would deliver a cropped frame, or
        // wait for a change that it has already missed.
        if state.target_mode() != before {
            state.restart(Instant::now());
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for Session {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.outputs.xdg_event(*global, event);
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for Session {
    fn event(
        state: &mut Self,
        proxy: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::{Event, Flags};
        // Events can still arrive for a frame that was given up.
        let Some(frame) = state.frame.as_mut().filter(|f| f.proxy == *proxy) else {
            return;
        };
        match event {
            Event::Buffer {
                format: WEnum::Value(wl_format),
                width,
                height,
                stride,
            } => {
                if frame.offered.is_none()
                    && let Some(format) = pixel_format(wl_format)
                    && width > 0
                    && height > 0
                    && u64::from(stride) >= u64::from(width) * 4
                {
                    frame.offered = Some(Layout {
                        wl_format,
                        format,
                        width,
                        height,
                        stride,
                    });
                }
                // Before version 3 nothing follows this.
                if proxy.version() < 3 {
                    state.copy(qh);
                }
            }
            Event::BufferDone => state.copy(qh),
            Event::Flags {
                flags: WEnum::Value(flags),
            } => frame.y_invert = flags.contains(Flags::YInvert),
            Event::Ready { .. } => state.outcome = Some(Outcome::Ready),
            Event::Failed => state.outcome = Some(Outcome::Failed),
            _ => {}
        }
    }
}

delegate_noop!(Session: ignore wl_shm::WlShm);
delegate_noop!(Session: wl_shm_pool::WlShmPool);
delegate_noop!(Session: ignore wl_buffer::WlBuffer);
delegate_noop!(Session: wl_compositor::WlCompositor);
delegate_noop!(Session: ignore wl_surface::WlSurface);
delegate_noop!(Session: zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(Session: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(Session: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(Session: zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flips_rows_in_place() {
        let mut even = *b"aabbccdd";
        flip_rows(&mut even, 2);
        assert_eq!(&even, b"ddccbbaa");
        let mut odd = *b"aaabbbccc";
        flip_rows(&mut odd, 3);
        assert_eq!(&odd, b"cccbbbaaa");
        let mut one = *b"abc";
        flip_rows(&mut one, 3);
        assert_eq!(&one, b"abc");
        flip_rows(&mut one, 0);
    }

    #[test]
    fn knows_the_32_bit_formats() {
        use wl_shm::Format;
        assert_eq!(pixel_format(Format::Xrgb8888), Some(PixelFormat::Xrgb8888));
        assert_eq!(
            pixel_format(Format::Xbgr2101010),
            Some(PixelFormat::Xbgr2101010)
        );
        assert_eq!(pixel_format(Format::Bgr888), None);
        assert_eq!(pixel_format(Format::Rgb565), None);
    }
}
