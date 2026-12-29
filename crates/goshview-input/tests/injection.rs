//! Injects into a real compositor and reads back, from `wev`, what a client of
//! it receives:
//!
//! ```text
//! tools/headless.sh cargo test -p goshview-input -- --include-ignored
//! ```
#![cfg(target_os = "linux")]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use goshview_input::{Dispatcher, WaylandInput};
use goshview_media::{GesturePhase, InputSink, Modifiers};
use goshview_proto::input::{ModifierBits, Position, ViewerMessage};
use support::{headless, swaymsg};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use xkbcommon::xkb;

const NONE: Modifiers = Modifiers {
    shift: false,
    ctrl: false,
    alt: false,
    meta: false,
};
const SHIFT: u32 = 1;
const CAPS: u32 = 2;
const CTRL: u32 = 4;
const ALT: u32 = 8;
const LOGO: u32 = 0x40;

/// A running `wev`, fullscreen on one output.
struct Wev {
    child: Child,
    lines: Receiver<String>,
}

impl Wev {
    fn start(output: &str) -> Self {
        swaymsg(&["focus", "output", output]);
        let mut child = Command::new("stdbuf")
            .args(["-oL", "wev"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("wev runs");
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                if sender
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
        let wev = Self { child, lines };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !wev
            .lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("wev gets the keyboard")
            .contains("wl_keyboard] enter")
        {}
        swaymsg(&["[app_id=\"wev\"]", "fullscreen", "enable"]);
        wev.events();
        wev
    }

    /// What `wev` prints until it has been quiet for a moment.
    fn events(&self) -> Events {
        let mut lines = Vec::new();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(300)) {
            lines.push(line);
        }
        Events(lines)
    }
}

impl Drop for Wev {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Events(Vec<String>);

/// The word after `name` in a line like `axis: 0 (vertical), value: 15`.
fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let at = line
        .rfind(name)
        .unwrap_or_else(|| panic!("{name} in {line}"));
    line[at + name.len()..]
        .split([';', ',', ' '])
        .next()
        .unwrap()
}

fn number<T: std::str::FromStr>(line: &str, name: &str) -> T {
    field(line, name)
        .parse()
        .ok()
        .unwrap_or_else(|| panic!("{name} in {line}"))
}

impl Events {
    fn of<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
        self.0
            .iter()
            .enumerate()
            .filter(move |(_, line)| line.contains(kind))
            .map(|(at, line)| (at, line.as_str()))
    }

    /// Evdev code and whether it went down.
    fn keys(&self) -> Vec<(u32, bool)> {
        self.of("wl_keyboard] key:")
            .map(|(_, line)| {
                let code: u32 = number(line, "key: ");
                (code - 8, number::<u32>(line, "state: ") == 1)
            })
            .collect()
    }

    /// The text of the keys pressed.
    fn typed(&self) -> String {
        self.of("wl_keyboard] key:")
            .filter(|(_, line)| number::<u32>(line, "state: ") == 1)
            .map(|(at, _)| {
                let sym = &self.0[at + 1];
                let text = &sym[sym.find("utf8: '").expect("utf8") + 7..sym.rfind('\'').unwrap()];
                match text {
                    "\\r" | "\r" => "\n",
                    "\\t" => "\t",
                    text => text,
                }
            })
            .collect()
    }

    /// Depressed and locked modifiers, for each change.
    fn modifiers(&self) -> Vec<(u32, u32)> {
        let mask = |at: usize, name: &str| {
            let line = &self.0[at];
            u32::from_str_radix(field(line, name).trim_end_matches(':'), 16).unwrap()
        };
        self.of("wl_keyboard] modifiers:")
            .map(|(at, _)| (mask(at + 1, "depressed: "), mask(at + 3, "locked: ")))
            .collect()
    }

    fn motions(&self) -> Vec<(f64, f64)> {
        self.0
            .iter()
            .filter(|line| {
                line.contains("wl_pointer] motion:") || line.contains("wl_pointer] enter:")
            })
            .map(|line| {
                let (_, at) = line.split_once("x, y: ").unwrap();
                let (x, y) = at.split_once(", ").unwrap();
                (x.trim().parse().unwrap(), y.trim().parse().unwrap())
            })
            .collect()
    }

    /// Evdev button and whether it went down.
    fn buttons(&self) -> Vec<(u32, bool)> {
        self.of("wl_pointer] button:")
            .map(|(_, line)| {
                (
                    number(line, "button: "),
                    number::<u32>(line, "state: ") == 1,
                )
            })
            .collect()
    }

    /// Axis (0 vertical, 1 horizontal) and distance.
    fn axes(&self) -> Vec<(u32, f64)> {
        self.of("wl_pointer] axis:")
            .map(|(_, line)| (number(line, "; axis: "), number(line, "value: ")))
            .collect()
    }

    fn axis_sources(&self) -> Vec<u32> {
        self.of("wl_pointer] axis_source:")
            .map(|(_, line)| number(line, "axis_source: "))
            .collect()
    }
}

#[track_caller]
fn assert_at(events: &Events, x: f64, y: f64) {
    let motions = events.motions();
    let &(px, py) = motions.last().expect("the pointer moved");
    assert!(
        (px - x).abs() < 0.1 && (py - y).abs() < 0.1,
        "at ({px}, {py}), not ({x}, {y})"
    );
}

fn input_on(output: &str) -> WaylandInput {
    let input = WaylandInput::new(Some(output)).expect("connects");
    assert!(input.has_pointer() && input.has_keyboard());
    input
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn pointer_positions_and_buttons() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    assert!(input.is_on_output());
    let wev = Wev::start("HEADLESS-1");

    for ((x, y), at) in [
        ((0.0, 0.0), (0.0, 0.0)),
        ((0.5, 0.25), (640.0, 180.0)),
        ((0.75, 0.75), (960.0, 540.0)),
        // Out of range is the edge; not a number is zero.
        ((-3.0, 0.5), (0.0, 360.0)),
        ((0.5, f64::NAN), (640.0, 0.0)),
    ] {
        input.pointer_move(x, y);
        input.sync().unwrap();
        assert_at(&wev.events(), at.0, at.1);
    }

    for button in [0, 1, 2, 3, 4, 7] {
        input.pointer_button(button, true);
        input.pointer_button(button, false);
    }
    input.sync().unwrap();
    // BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_EXTRA.
    let expected: Vec<_> = [272, 274, 273, 275, 276]
        .into_iter()
        .flat_map(|code| [(code, true), (code, false)])
        .collect();
    assert_eq!(wev.events().buttons(), expected);
}

/// Unplugs a created output again.
struct Output(&'static str);

impl Drop for Output {
    fn drop(&mut self) {
        swaymsg(&["output", self.0, "unplug"]);
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn scaled_offset_and_hotplugged_output() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-2");
    assert!(!input.is_on_output());

    swaymsg(&["create_output"]);
    let output = Output("HEADLESS-2");
    swaymsg(&["output HEADLESS-2 resolution 1920x1080 position 1280 100 scale 2"]);
    let wev = Wev::start("HEADLESS-2");

    // 960 by 540 logical pixels.
    input.pointer_move(0.25, 0.75);
    input.sync().unwrap();
    assert!(input.is_on_output());
    assert_at(&wev.events(), 240.0, 405.0);

    // Bound to no output, fractions are of the whole 2240 by 720 layout.
    input.set_output(None).unwrap();
    assert!(!input.is_on_output());
    input.pointer_move(0.75, 0.5);
    input.sync().unwrap();
    assert_at(&wev.events(), 400.0, 260.0);
    input.set_output(Some("HEADLESS-2")).unwrap();
    assert!(input.is_on_output());

    // Turned a quarter, it is 540 by 960, but positions are still read in the
    // unturned buffer: (x, y) there is (y, 1 - x) on the desktop.
    swaymsg(&["output HEADLESS-2 transform 90"]);
    wev.events();
    for ((x, y), at) in [((0.25, 0.75), (405.0, 720.0)), ((0.1, 0.2), (108.0, 864.0))] {
        input.pointer_move(x, y);
        input.sync().unwrap();
        assert_at(&wev.events(), at.0, at.1);
    }

    // Unplugged, the pointer goes on working on what is left.
    drop(wev);
    drop(output);
    input.pointer_move(0.5, 0.5);
    input.sync().unwrap();
    assert!(!input.is_on_output() && input.has_pointer());
    let wev = Wev::start("HEADLESS-1");
    input.pointer_move(0.25, 0.25);
    input.sync().unwrap();
    assert_at(&wev.events(), 320.0, 180.0);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn keys_and_modifiers() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");
    let shift = Modifiers {
        shift: true,
        ..NONE
    };

    input.key("ShiftLeft", true, shift);
    input.key("KeyA", true, shift);
    // Autorepeat from the viewer is another press.
    input.key("KeyA", true, shift);
    input.key("KeyA", false, shift);
    input.key("ShiftLeft", false, NONE);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(
        events.keys(),
        [(42, true), (30, true), (30, true), (30, false), (42, false)]
    );
    assert_eq!(events.typed(), "AA");
    assert_eq!(events.modifiers().last(), Some(&(0, 0)));
    assert!(events.modifiers().contains(&(SHIFT, 0)));

    // A modifier the viewer reports without having sent its key.
    let ctrl = Modifiers { ctrl: true, ..NONE };
    input.key("KeyC", true, ctrl);
    input.key("KeyC", false, NONE);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.keys(), [(46, true), (46, false)]);
    assert_eq!(events.modifiers(), [(CTRL, 0), (0, 0)]);

    for (code, evdev, modifier) in [
        ("ControlRight", 97, CTRL),
        ("AltLeft", 56, ALT),
        ("MetaLeft", 125, LOGO),
    ] {
        input.key(code, true, NONE);
        input.key(code, false, NONE);
        input.sync().unwrap();
        let events = wev.events();
        assert_eq!(events.keys(), [(evdev, true), (evdev, false)], "{code}");
        assert_eq!(events.modifiers(), [(modifier, 0), (0, 0)], "{code}");
    }

    let codes = [
        ("ArrowLeft", 105),
        ("F5", 63),
        ("F12", 88),
        ("NumpadEnter", 96),
        ("IntlBackslash", 86),
        ("Delete", 111),
        ("Escape", 1),
    ];
    for (code, _) in codes {
        input.key(code, true, NONE);
        input.key(code, false, NONE);
    }
    input.sync().unwrap();
    let expected: Vec<_> = codes
        .into_iter()
        .flat_map(|(_, evdev)| [(evdev, true), (evdev, false)])
        .collect();
    assert_eq!(wev.events().keys(), expected);

    input.key("CapsLock", true, NONE);
    input.key("CapsLock", false, NONE);
    input.key("KeyA", true, NONE);
    input.key("KeyA", false, NONE);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.typed(), "A");
    assert_eq!(events.modifiers().last(), Some(&(0, CAPS)));
    input.release_all();
    input.sync().unwrap();
    assert_eq!(wev.events().modifiers().last(), Some(&(0, 0)));
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn text_beyond_ascii() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");

    let text = "Hello, World! @~|\\{}[] é ß € Ω 你好 日本語 한글 🚀 👨\u{200d}👩 \u{10fffd}\ttab\nline\r\nend";
    input.text(text);
    input.sync().unwrap();
    assert_eq!(wev.events().typed(), text.replace("\r\n", "\n"));

    // Held keys and Caps Lock change nothing, and are as they were after.
    input.key("CapsLock", true, NONE);
    input.key("CapsLock", false, NONE);
    input.key("ShiftLeft", true, NONE);
    input.sync().unwrap();
    wev.events();
    input.text("mixed Case é");
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.typed(), "mixed Case é");
    assert_eq!(events.modifiers().last(), Some(&(SHIFT, CAPS)));
    // And the layout is back.
    input.key("KeyA", true, NONE);
    input.key("KeyA", false, NONE);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.keys(), [(30, true), (30, false)]);
    input.release_all();
}

/// Every other character needs a new keymap, each with a file descriptor that
/// goes on to the focused client.
#[test]
#[ignore = "needs tools/headless.sh"]
fn long_text_arrives_whole() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let mut wev = Wev::start("HEADLESS-1");

    let text: String = "a界".chars().cycle().take(5000).collect();
    let started = Instant::now();
    input.text(&text);
    input.sync().unwrap();
    println!("4096 characters took {:?} to send", started.elapsed());
    let typed = wev.events().typed();
    assert_eq!(typed.chars().count(), 4096);
    assert!(text.starts_with(&typed));
    assert!(wev.child.try_wait().unwrap().is_none(), "wev was dropped");
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn scrolling_and_pinching() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");
    input.pointer_move(0.5, 0.5);
    input.sync().unwrap();
    wev.events();

    let mut scroll = |dx, dy| {
        input.scroll(dx, dy);
        input.sync().unwrap();
        let events = wev.events();
        assert!(events.axis_sources().iter().all(|&s| s == 2), "continuous");
        events.axes()
    };
    assert_eq!(scroll(0.0, 100.0), [(0, 30.0)]);
    assert_eq!(scroll(-50.0, 0.0), [(1, -15.0)]);
    assert_eq!(scroll(20.0, -10.0), [(0, -3.0), (1, 6.0)]);
    // Too little for the wire still moves one step.
    assert_eq!(scroll(-0.001, 0.001), [(0, 0.003_906), (1, -0.003_906)]);
    assert_eq!(scroll(f64::NAN, f64::INFINITY), []);
    assert_eq!(scroll(0.0, 1e12), [(0, 3000.0)]);

    input.magnify(GesturePhase::Begin, Some((0.25, 0.5)), 0.0);
    input.magnify(GesturePhase::Change, None, 0.25);
    input.sync().unwrap();
    let events = wev.events();
    assert_at(&events, 320.0, 360.0);
    assert_eq!(events.keys(), [(29, true)]);
    assert_eq!(events.modifiers(), [(CTRL, 0)]);
    assert_eq!(events.axes(), [(0, -25.0)]);
    input.magnify(GesturePhase::End, None, 0.0);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.keys(), [(29, false)]);
    assert_eq!(events.modifiers(), [(0, 0)]);
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn release_all_and_drop_let_go() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");
    let hold = |input: &mut WaylandInput| {
        input.key("ShiftLeft", true, NONE);
        input.key("KeyW", true, NONE);
        input.pointer_button(0, true);
        input.pointer_button(2, true);
        input.sync().unwrap();
    };
    let check = |events: Events| {
        assert_eq!(events.keys(), [(17, false), (42, false)]);
        assert_eq!(events.buttons(), [(272, false), (273, false)]);
        assert_eq!(events.modifiers().last(), Some(&(0, 0)));
    };

    hold(&mut input);
    wev.events();
    input.release_all();
    input.sync().unwrap();
    check(wev.events());

    hold(&mut input);
    wev.events();
    drop(input);
    check(wev.events());
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn applies_decoded_messages() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");
    let mut dispatcher = Dispatcher::new();
    let position = Position::from_normalized(0.5, 0.5);
    for message in [
        ViewerMessage::PointerButton {
            down: true,
            modifiers: ModifierBits::default(),
            button: 0,
            position,
            seq: 1,
        },
        ViewerMessage::PointerButton {
            down: false,
            modifiers: ModifierBits::default(),
            button: 0,
            position,
            seq: 2,
        },
        ViewerMessage::Key {
            down: true,
            modifiers: ModifierBits::default(),
            repeat: false,
            code: "Digit7".into(),
        },
        ViewerMessage::Key {
            down: false,
            modifiers: ModifierBits::default(),
            repeat: false,
            code: "Digit7".into(),
        },
        ViewerMessage::Text { text: "né".into() },
    ] {
        let wire = message.encode().expect("encodes");
        let decoded = ViewerMessage::decode(&wire.data).expect("decodes");
        assert!(dispatcher.apply(&decoded, &mut input));
    }
    input.sync().unwrap();
    let events = wev.events();
    assert_at(&events, 640.0, 360.0);
    assert_eq!(events.buttons(), [(272, true), (272, false)]);
    assert_eq!(events.typed(), "7né");
}

/// Another keyboard on the seat, as a physical one with its own layout would be.
struct Other {
    keyboard: ZwpVirtualKeyboardV1,
    _queue: EventQueue<Seat>,
    _connection: Connection,
}

struct Seat;

impl Dispatch<WlRegistry, GlobalListContents> for Seat {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(Seat: ignore WlSeat);
delegate_noop!(Seat: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Seat: ZwpVirtualKeyboardV1);

impl Other {
    /// Appears with the system's `layout` and presses a key, which makes it the
    /// seat's current keyboard.
    fn new(layout: &str) -> Self {
        let connection = Connection::connect_to_env().unwrap();
        let (globals, mut queue) = registry_queue_init::<Seat>(&connection).unwrap();
        let handle = queue.handle();
        let seat: WlSeat = globals.bind(&handle, 1..=7, ()).unwrap();
        let manager: ZwpVirtualKeyboardManagerV1 = globals.bind(&handle, 1..=1, ()).unwrap();
        let keyboard = manager.create_virtual_keyboard(&seat, &handle, ());
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&context, "", "", layout, "", None, 0)
            .expect("system layout")
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let mut file = std::fs::File::from(
            rustix::fs::memfd_create("test-keymap", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        file.write_all(keymap.as_bytes()).unwrap();
        file.write_all(&[0]).unwrap();
        keyboard.keymap(1, file.as_fd(), keymap.len() as u32 + 1);
        // F13, which nothing acts on.
        keyboard.key(0, 183, 1);
        keyboard.key(1, 183, 0);
        queue.roundtrip(&mut Seat).unwrap();
        Self {
            keyboard,
            _queue: queue,
            _connection: connection,
        }
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        self.keyboard.destroy();
        let _ = self._queue.roundtrip(&mut Seat);
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn follows_the_seats_layout() {
    let _seat = headless();
    let mut input = input_on("HEADLESS-1");
    let wev = Wev::start("HEADLESS-1");
    let _french = Other::new("fr");
    input.sync().unwrap();
    wev.events();

    // The viewer's physical Q types what the host's layout has there.
    input.key("KeyQ", true, NONE);
    input.key("KeyQ", false, NONE);
    input.sync().unwrap();
    let events = wev.events();
    assert_eq!(events.keys(), [(16, true), (16, false)]);
    assert_eq!(events.typed(), "a");

    // Text is the same in every layout, including AltGr characters.
    let text = "aqzw 019 &é\"'(- @#{[|€ ù µ 中";
    input.text(text);
    input.sync().unwrap();
    assert_eq!(wev.events().typed(), text);
}
