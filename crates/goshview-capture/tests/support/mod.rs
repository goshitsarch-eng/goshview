//! Driving the private headless sway from tests: its outputs, their
//! backgrounds, and a client that draws shapes and moves the pointer.
//!
//! Nothing here may run against anyone's real desktop, so every way in goes
//! through [`require_headless`].

use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use goshview_capture::{Compositor, wlr::WlrCapture};
use goshview_media::{Frame, PixelFormat, Pixels, ScreenCapture};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

pub const FIRST: &str = "HEADLESS-1";

/// Red, green, blue.
pub type Rgb = [u8; 3];

pub fn require_headless() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "run this through tools/headless.sh: it would capture your real screen"
    );
}

/// The tests share one compositor, so they take turns. Restores one 1280x720
/// output and no other.
pub fn session() -> MutexGuard<'static, ()> {
    static SESSION: Mutex<()> = Mutex::new(());
    require_headless();
    let guard = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    for output in Compositor::from_env().list_displays().unwrap() {
        if output.id != FIRST {
            swaymsg(&["output", &output.id, "unplug"]);
        }
    }
    swaymsg(&[
        "output",
        FIRST,
        "mode",
        "1280x720",
        "scale",
        "1",
        "transform",
        "normal",
    ]);
    swaymsg(&["output", FIRST, "power", "on"]);
    swaymsg(&["focus", "output", FIRST]);
    guard
}

pub fn swaymsg(args: &[&str]) {
    require_headless();
    let status = Command::new("swaymsg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "swaymsg {args:?}: {status}");
}

pub fn background(output: &str, [r, g, b]: Rgb) {
    let colour = format!("#{r:02x}{g:02x}{b:02x}");
    swaymsg(&["output", output, "bg", &colour, "solid_color"]);
}

pub fn pixel(frame: &Frame<'_>, x: u32, y: u32) -> Rgb {
    let Pixels::Memory {
        data,
        stride,
        format,
    } = frame.pixels
    else {
        panic!("not a memory frame");
    };
    assert!(!frame.y_invert);
    assert!(x < frame.width && y < frame.height);
    let at = (y * stride + x * 4) as usize;
    let p = &data[at..at + 4];
    match format {
        PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => [p[2], p[1], p[0]],
        PixelFormat::Xbgr8888 | PixelFormat::Abgr8888 => [p[0], p[1], p[2]],
        other => panic!("unexpected format {other:?}"),
    }
}

/// The bounding box of pixels that are not `colour`.
pub fn other_than(frame: &Frame<'_>, colour: Rgb) -> Option<(u32, u32, u32, u32)> {
    // Comparing whole rows first keeps this quick in a debug build: a test
    // that dawdles with a frame misses the repeats that fall due meanwhile.
    let Pixels::Memory { data, stride, .. } = frame.pixels else {
        panic!("not a memory frame");
    };
    let row = |y: u32| &data[(y * stride) as usize..][..frame.width as usize * 4];
    let plain: Vec<u8> = (0..frame.height)
        .find(|&y| pixel(frame, 0, y) == colour)
        .map(|y| row(y)[..4].repeat(frame.width as usize))
        .unwrap_or_default();

    let mut found: Option<(u32, u32, u32, u32)> = None;
    for y in (0..frame.height).filter(|&y| row(y) != plain) {
        for x in 0..frame.width {
            if pixel(frame, x, y) != colour {
                let (x0, y0, x1, y1) = found.unwrap_or((x, y, x, y));
                found = Some((x0.min(x), y0.min(y), x1.max(x), y1.max(y)));
            }
        }
    }
    found
}

/// Takes frames until one satisfies `wanted`.
pub fn wait_for(capture: &mut WlrCapture, what: &str, wanted: impl Fn(&Frame<'_>) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while Instant::now() < deadline {
        if let Some(frame) = capture.next_frame(Duration::from_millis(100)).unwrap() {
            seen += 1;
            if wanted(&frame) {
                return;
            }
        }
    }
    panic!("no frame with {what} among {seen}");
}

/// Waits for a frame of this size that is this colour all over.
pub fn wait_for_fill(capture: &mut WlrCapture, width: u32, height: u32, colour: Rgb) {
    wait_for(capture, &format!("{width}x{height} of {colour:?}"), |f| {
        (f.width, f.height) == (width, height)
            && pixel(f, width / 2, height / 2) == colour
            && other_than(f, colour).is_none()
    });
}

/// Takes frames until none arrives for `quiet`.
pub fn drain(capture: &mut WlrCapture, quiet: Duration) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while capture.next_frame(quiet).unwrap().is_some() {
        assert!(Instant::now() < deadline, "the screen never settled");
    }
}

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layers: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pointers: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    configured: bool,
    frame_done: bool,
}

/// A second client of the headless compositor.
pub struct Client {
    queue: EventQueue<State>,
    state: State,
    pointer: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
}

impl Client {
    pub fn new() -> Self {
        require_headless();
        let connection = Connection::connect_to_env().unwrap();
        let mut queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut state = State {
            compositor: None,
            shm: None,
            layers: None,
            pointers: None,
            configured: false,
            frame_done: false,
        };
        queue.roundtrip(&mut state).unwrap();
        Self {
            queue,
            state,
            pointer: None,
        }
    }

    fn roundtrip(&mut self) {
        self.queue.roundtrip(&mut self.state).unwrap();
    }

    fn buffer(&mut self, width: u32, height: u32, [r, g, b]: Rgb) -> wl_buffer::WlBuffer {
        let qh = self.queue.handle();
        let fd = rustix::fs::memfd_create("test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let mut file = File::from(fd);
        file.write_all(&[b, g, r, 0xff].repeat((width * height) as usize))
            .unwrap();
        let size = (width * height * 4) as i32;
        let pool = self
            .state
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), size, &qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Xrgb8888,
            &qh,
            (),
        );
        pool.destroy();
        buffer
    }

    /// Puts a rectangle in the top left corner of the focused output, above
    /// everything else.
    pub fn rectangle(&mut self, width: u32, height: u32, colour: Rgb) -> wl_surface::WlSurface {
        use zwlr_layer_surface_v1::Anchor;
        let qh = self.queue.handle();
        let buffer = self.buffer(width, height, colour);
        let surface = self
            .state
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let layer = self.state.layers.as_ref().unwrap().get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "goshview-test".into(),
            &qh,
            (),
        );
        layer.set_size(width, height);
        layer.set_anchor(Anchor::Top | Anchor::Left);
        layer.set_exclusive_zone(-1);
        self.state.configured = false;
        surface.commit();
        while !self.state.configured {
            self.queue.blocking_dispatch(&mut self.state).unwrap();
        }
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self.roundtrip();
        surface
    }

    /// Moves the pointer to a pixel of a layout `width` by `height`. The first
    /// call gives the seat a pointer, which this client keeps until dropped.
    pub fn move_pointer(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let qh = self.queue.handle();
        let manager = self.state.pointers.clone().unwrap();
        let pointer = self
            .pointer
            .get_or_insert_with(|| manager.create_virtual_pointer(None, &qh, ()));
        pointer.motion_absolute(0, x, y, width, height);
        pointer.frame();
        self.roundtrip();
    }
}

/// Keeps a small rectangle in the top left corner changing colour as fast as
/// the compositor draws, until dropped.
pub struct Animation {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Animation {
    pub fn start() -> Self {
        let mut client = Client::new();
        let surface = client.rectangle(64, 64, [255, 255, 255]);
        let buffers = [
            client.buffer(64, 64, [0, 0, 0]),
            client.buffer(64, 64, [255, 255, 255]),
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            let qh = client.queue.handle();
            for buffer in buffers.iter().cycle() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                client.state.frame_done = false;
                surface.frame(&qh, ());
                surface.attach(Some(buffer), 0, 0);
                surface.damage_buffer(0, 0, 64, 64);
                surface.commit();
                while !client.state.frame_done && !stopping.load(Ordering::SeqCst) {
                    client.roundtrip();
                    sleep(Duration::from_millis(1));
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Animation {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_layer_shell_v1::ZwlrLayerShellV1 as Layers;
        use zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Pointers;
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        if interface == wl_compositor::WlCompositor::interface().name {
            state.compositor = Some(registry.bind(name, 4, qh, ()));
        } else if interface == wl_shm::WlShm::interface().name {
            state.shm = Some(registry.bind(name, 1, qh, ()));
        } else if interface == Layers::interface().name {
            state.layers = Some(registry.bind(name, 1, qh, ()));
        } else if interface == Pointers::interface().name {
            state.pointers = Some(registry.bind(name, 1, qh, ()));
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_done = true;
        }
    }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(State: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
