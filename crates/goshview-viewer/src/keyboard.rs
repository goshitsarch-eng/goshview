//! Physical keys. GPUI reports what a key means under the local layout, but the
//! host needs to know which key it was and applies its own layout.
//!
//! On Wayland a second `wl_keyboard` on GPUI's own connection tells us. Other
//! window systems have no such source here yet, so key names are mapped back to
//! the US layout's keys.

/// What the keyboard did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    /// `code` is a W3C `KeyboardEvent.code`.
    Key { code: &'static str, down: bool },
    /// The window lost the keyboard: whatever was held has been let go.
    Lost,
}

#[cfg(target_os = "linux")]
mod wayland {
    #![allow(unsafe_code)]

    use std::mem::ManuallyDrop;

    use goshview_proto::keys::code_from_evdev;
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    use wayland_backend::client::Backend;
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};

    use super::KeyEvent;

    #[derive(Default)]
    struct State {
        keyboard: Option<wl_keyboard::WlKeyboard>,
        events: Vec<KeyEvent>,
    }

    /// Never destroyed: its objects live on GPUI's connection to the
    /// compositor, which may be gone by the time an owner is dropped at exit.
    pub struct RawKeyboard {
        queue: ManuallyDrop<EventQueue<State>>,
        state: ManuallyDrop<State>,
    }

    impl RawKeyboard {
        /// `None` if the window is not on Wayland. A seat without a keyboard
        /// will do: one may be plugged in later.
        pub fn new(window: &impl HasDisplayHandle) -> Option<Self> {
            let RawDisplayHandle::Wayland(handle) = window.display_handle().ok()?.as_raw() else {
                return None;
            };
            // SAFETY: the display is the live connection behind `window`, and
            // a "foreign" backend never closes it.
            let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
            let connection = Connection::from_backend(backend);
            let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
            let _seat: wl_seat::WlSeat = globals.bind(&queue.handle(), 1..=5, ()).ok()?;
            let mut state = State::default();
            // Once for the seat's capabilities, once for the keyboard.
            queue.roundtrip(&mut state).ok()?;
            queue.roundtrip(&mut state).ok()?;
            Some(Self {
                queue: ManuallyDrop::new(queue),
                state: ManuallyDrop::new(state),
            })
        }

        /// Appends what has arrived. GPUI reads the socket; this only takes our
        /// share of what it read.
        pub fn poll(&mut self, events: &mut Vec<KeyEvent>) {
            // A failure here is the connection's, which GPUI will report.
            let _ = self.queue.dispatch_pending(&mut self.state);
            let _ = self.queue.flush();
            events.append(&mut self.state.events);
        }
    }

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for State {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            queue: &QueueHandle<Self>,
        ) {
            let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            } = event
            else {
                return;
            };
            // Keyboards come and go: unplugged, or switched to another computer.
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(queue, ()));
                }
            } else if let Some(gone) = state.keyboard.take() {
                if gone.version() >= 3 {
                    gone.release();
                }
                state.events.push(KeyEvent::Lost);
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
        fn event(
            state: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_keyboard::Event::Key {
                    key,
                    state: WEnum::Value(pressed),
                    ..
                } => {
                    if let Some(code) = code_from_evdev(key) {
                        let down = pressed == wl_keyboard::KeyState::Pressed;
                        state.events.push(KeyEvent::Key { code, down });
                    }
                }
                wl_keyboard::Event::Leave { .. } => state.events.push(KeyEvent::Lost),
                _ => {}
            }
        }
    }
}

/// The physical keys, where the window system can report them.
#[derive(Default)]
pub struct Keyboard {
    #[cfg(target_os = "linux")]
    raw: Option<wayland::RawKeyboard>,
}

impl Keyboard {
    /// Looks for a source of physical keys, once.
    #[cfg(target_os = "linux")]
    pub fn start(&mut self, window: &goshui::kit::Window) {
        if self.raw.is_none() {
            self.raw = wayland::RawKeyboard::new(window);
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn start(&mut self, _window: &goshui::kit::Window) {}

    /// Whether [`poll`](Self::poll) reports keys, rather than GPUI's events.
    pub fn is_raw(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.raw.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub fn poll(&mut self) -> Vec<KeyEvent> {
        #[allow(unused_mut)]
        let mut events = Vec::new();
        #[cfg(target_os = "linux")]
        if let Some(raw) = &mut self.raw {
            raw.poll(&mut events);
        }
        events
    }
}

/// One thing to do while typing text on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stroke {
    Key {
        code: &'static str,
        down: bool,
    },
    /// A character the US layout has no key for.
    Text(char),
}

/// The key presses that type `text` on a host with a US layout, as somebody at
/// its keyboard would. A real Shift goes down for what needs one: virtual
/// machines and login screens look for the key, not for a flag on the letter.
pub fn strokes(text: &str) -> Vec<Stroke> {
    let mut strokes = Vec::new();
    for character in text.chars() {
        let key = match character {
            ' ' => Some("Space"),
            _ if character.is_ascii_graphic() => {
                code_for_key_name(character.encode_utf8(&mut [0; 4]))
            }
            _ => None,
        };
        let Some(code) = key else {
            strokes.push(Stroke::Text(character));
            continue;
        };
        let shift = character.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(character);
        let press = |code, down| Stroke::Key { code, down };
        if shift {
            strokes.push(press("ShiftLeft", true));
        }
        strokes.extend([press(code, true), press(code, false)]);
        if shift {
            strokes.push(press("ShiftLeft", false));
        }
    }
    strokes
}

/// The US-layout key that types `name`, a GPUI key name.
pub fn code_for_key_name(name: &str) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK",
        "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV",
        "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const DIGITS: [&str; 10] = [
        "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
        "Digit9",
    ];
    const FUNCTION: [&str; 12] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
    ];
    let mut chars = name.chars();
    if let (Some(only), None) = (chars.next(), chars.next()) {
        let shifted = ")!@#$%^&*(";
        match only {
            'a'..='z' | 'A'..='Z' => {
                return Some(LETTERS[usize::from(only.to_ascii_lowercase() as u8 - b'a')]);
            }
            '0'..='9' => return Some(DIGITS[usize::from(only as u8 - b'0')]),
            _ => {
                if let Some(digit) = shifted.find(only) {
                    return Some(DIGITS[digit]);
                }
            }
        }
    }
    Some(match name {
        "-" | "_" => "Minus",
        "=" | "+" => "Equal",
        "[" | "{" => "BracketLeft",
        "]" | "}" => "BracketRight",
        "\\" | "|" => "Backslash",
        ";" | ":" => "Semicolon",
        "'" | "\"" => "Quote",
        "," | "<" => "Comma",
        "." | ">" => "Period",
        "/" | "?" => "Slash",
        "`" | "~" => "Backquote",
        "enter" => "Enter",
        "escape" => "Escape",
        "backspace" => "Backspace",
        "tab" => "Tab",
        "space" => "Space",
        "delete" => "Delete",
        "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        _ => {
            let number: usize = name.strip_prefix('f')?.parse().ok()?;
            return FUNCTION.get(number.checked_sub(1)?).copied();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use goshview_proto::keys::evdev_from_code;

    #[test]
    fn typing_holds_shift_for_what_needs_it() {
        let press = |code, down| Stroke::Key { code, down };
        let tap = |code| [press(code, true), press(code, false)];
        let shifted = |code| {
            let [down, up] = tap(code);
            [
                press("ShiftLeft", true),
                down,
                up,
                press("ShiftLeft", false),
            ]
        };
        assert_eq!(
            strokes("aB1! é"),
            [
                &tap("KeyA")[..],
                &shifted("KeyB"),
                &tap("Digit1"),
                &shifted("Digit1"),
                &tap("Space"),
                &[Stroke::Text('é')],
            ]
            .concat()
        );
    }

    #[test]
    fn every_printable_ascii_character_has_a_key() {
        let all: String = (' '..='~').collect();
        for stroke in strokes(&all) {
            let Stroke::Key { code, .. } = stroke else {
                panic!("{stroke:?} has no key");
            };
            assert!(evdev_from_code(code).is_some(), "{code}");
        }
    }

    #[test]
    fn key_names_map_to_keys_the_host_knows() {
        let names = "a z 0 9 - = [ ] \\ ; ' , . / ` ! ) enter escape backspace tab space delete \
                     insert home end pageup pagedown left right up down f1 f12";
        for name in names.split_whitespace() {
            let code = code_for_key_name(name).unwrap_or_else(|| panic!("{name}"));
            assert!(evdev_from_code(code).is_some(), "{name} gave {code}");
        }
        assert_eq!(code_for_key_name("f13"), None);
        assert_eq!(code_for_key_name("f0"), None);
        assert_eq!(code_for_key_name("é"), None);
    }
}
