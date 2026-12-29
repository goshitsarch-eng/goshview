//! Includes the cases of `linux/tests/test_input_xkb.c`.

use super::*;

const SHIFT: u32 = 1 << 0;
const CAPS: u32 = 1 << 1;
const CTRL: u32 = 1 << 2;
const ALT: u32 = 1 << 3;
const META: u32 = 1 << 6;

#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Layout,
    Temporary(char),
    Down(u32),
    Up(u32),
    /// Depressed, locked.
    Mods(u32, u32),
}
use Sent::{Down, Layout, Mods, Temporary, Up};

#[derive(Default)]
struct Log {
    sent: Vec<Sent>,
    /// Refuse keymaps, as when no file descriptor can be made.
    broken: bool,
}

impl Log {
    fn take(&mut self) -> Vec<Sent> {
        std::mem::take(&mut self.sent)
    }
}

impl Device for Log {
    fn keymap(&mut self, keymap: &str) -> bool {
        if self.broken {
            return false;
        }
        if keymap.contains(TEMPORARY_SECTION) {
            let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
            let keymap = compile(&context, keymap).expect("temporary keymap compiles");
            let code = xkb::State::new(&keymap).key_get_utf32(xkb::Keycode::new(255));
            self.sent.push(Temporary(char::from_u32(code).unwrap()));
        } else {
            self.sent.push(Layout);
        }
        true
    }

    fn key(&mut self, key: u32, down: bool) {
        self.sent.push(if down { Down(key) } else { Up(key) });
    }

    fn modifiers(&mut self, m: ModState) {
        assert_eq!((m.latched, m.group), (0, 0));
        self.sent.push(Mods(m.depressed, m.locked));
    }
}

fn attached() -> (Keyboard, Log) {
    let mut keyboard = Keyboard::new().unwrap();
    let mut log = Log::default();
    assert!(keyboard.attach(&mut log));
    assert_eq!(log.take(), [Layout]);
    (keyboard, log)
}

const NONE: Modifiers = Modifiers {
    shift: false,
    ctrl: false,
    alt: false,
    meta: false,
};

/// US with the Q and A keys' symbols exchanged, as on a French keyboard.
fn swapped_keymap() -> String {
    US_KEYMAP
        .replace("key <AD01> { [ q, Q ] };", "key <AD01> { [ a, A ] };")
        .replace("key <AC01> { [ a, A ] };", "key <AC01> { [ q, Q ] };")
}

#[test]
fn us_keymap() {
    let keyboard = Keyboard::new().unwrap();
    assert_eq!(keyboard.keymap.num_layouts(), 1);
    for led in ["Caps Lock", "Num Lock", "Scroll Lock"] {
        assert_ne!(
            keyboard.keymap.led_get_index(led),
            xkb::MOD_INVALID,
            "{led}"
        );
    }
    assert_eq!(mask(&keyboard.keymap, xkb::MOD_NAME_SHIFT), SHIFT);
    assert_eq!(mask(&keyboard.keymap, xkb::MOD_NAME_CTRL), CTRL);
    assert_eq!(mask(&keyboard.keymap, xkb::MOD_NAME_ALT), ALT);
    assert_eq!(mask(&keyboard.keymap, xkb::MOD_NAME_LOGO), META);
}

#[test]
fn reverse_lookup() {
    let keyboard = Keyboard::new().unwrap();
    let find = |c| keyboard.lookup(c).map(|k| (k.key, k.mods));
    assert_eq!(find('a'), Some((30, 0)));
    assert_eq!(find('A'), Some((30, SHIFT)));
    assert_eq!(find('@'), Some((3, SHIFT)));
    assert_eq!(find(' '), Some((57, 0)));
    assert_eq!(find('~'), Some((41, SHIFT)));
    assert_eq!(find('\n'), Some((28, 0)));
    assert_eq!(find('\r'), Some((28, 0)));
    assert_eq!(find('\t'), Some((15, 0)));
    // Digits come from the main row, not the keypad.
    for (key, digit) in (2..).zip("1234567890".chars()) {
        assert_eq!(find(digit), Some((key, 0)));
    }
    for c in ' '..='~' {
        assert!(find(c).is_some(), "{c:?}");
    }
    for c in ['\u{7}', '\u{1b}', '\u{7f}', '\u{85}', 'é', '中'] {
        assert_eq!(find(c), None, "{c:?}");
    }
}

#[test]
fn temporary_keymaps() {
    let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
    for c in ['é', '你', '好', '日', '한', '€', '🚀', '\u{10ffff}'] {
        let keymap = compile(&context, &temporary_keymap(c).unwrap()).unwrap();
        let state = xkb::State::new(&keymap);
        assert_eq!(
            state.key_get_utf32(xkb::Keycode::new(255)),
            u32::from(c),
            "{c:?}"
        );
    }
    for c in ['\0', '\u{1f}', '\u{7f}', '\u{9f}'] {
        assert_eq!(temporary_keymap(c), None);
    }
}

/// The compositor echoes a keymap as libxkbcommon writes it out, not as it was
/// sent, so that form has to be recognised too.
#[test]
fn recognises_the_compositors_form_of_a_temporary_keymap() {
    let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
    let keymap = compile(&context, &temporary_keymap('é').unwrap()).unwrap();
    let echo = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    assert!(echo.contains(TEMPORARY_SECTION), "{echo}");
}

#[test]
fn types_a_key_with_shift() {
    let (mut keyboard, mut log) = attached();
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    keyboard.key("ShiftLeft", true, shift, &mut log);
    keyboard.key("KeyA", true, shift, &mut log);
    keyboard.key("KeyA", false, shift, &mut log);
    keyboard.key("ShiftLeft", false, NONE, &mut log);
    assert_eq!(
        log.take(),
        [
            Down(42),
            Mods(SHIFT, 0),
            Down(30),
            Up(30),
            Up(42),
            Mods(0, 0)
        ]
    );
    keyboard.key("Unidentified", true, NONE, &mut log);
    assert_eq!(log.take(), []);
}

#[test]
fn hints_stand_in_for_modifier_keys_never_sent() {
    let (mut keyboard, mut log) = attached();
    let all = Modifiers {
        shift: true,
        ctrl: true,
        alt: true,
        meta: true,
    };
    keyboard.key("KeyC", true, all, &mut log);
    assert_eq!(log.take(), [Mods(SHIFT | CTRL | ALT | META, 0), Down(46)]);
    keyboard.key("KeyC", false, NONE, &mut log);
    assert_eq!(log.take(), [Mods(0, 0), Up(46)]);
}

#[test]
fn alt_gr_drops_the_control_hint() {
    let (mut keyboard, mut log) = attached();
    let altgr = Modifiers {
        ctrl: true,
        alt: true,
        ..NONE
    };
    keyboard.key("AltRight", true, altgr, &mut log);
    keyboard.key("KeyE", true, altgr, &mut log);
    // Right Alt is Mod1 in the US keymap.
    assert_eq!(log.take(), [Down(100), Mods(ALT, 0), Down(18)]);
}

#[test]
fn both_shifts_survive_a_new_keymap() {
    let (mut keyboard, mut log) = attached();
    keyboard.key("ShiftLeft", true, NONE, &mut log);
    keyboard.key("ShiftRight", true, NONE, &mut log);
    keyboard.seat_keymap(&format!("{US_KEYMAP} "));
    log.take();
    keyboard.key("ShiftLeft", false, NONE, &mut log);
    // The new keymap goes to the device first, with the modifiers again.
    assert_eq!(log.take(), [Layout, Mods(SHIFT, 0), Up(42)]);
    keyboard.key("ShiftRight", false, NONE, &mut log);
    assert_eq!(log.take(), [Up(54), Mods(0, 0)]);
}

#[test]
fn caps_lock_stays_locked_across_keymaps_until_released_all() {
    let (mut keyboard, mut log) = attached();
    keyboard.key("CapsLock", true, NONE, &mut log);
    keyboard.key("CapsLock", false, NONE, &mut log);
    assert_eq!(
        log.take(),
        [Down(58), Mods(CAPS, CAPS), Up(58), Mods(0, CAPS)]
    );
    keyboard.seat_keymap(&swapped_keymap());
    keyboard.flush(&mut log);
    assert_eq!(log.take(), [Layout, Mods(0, CAPS)]);
    keyboard.release_all(&mut log);
    assert_eq!(log.take(), [Mods(0, 0)]);
}

/// A key held down that locked something must not lock it a second time when
/// the state is rebuilt.
#[test]
fn a_held_lock_key_is_not_replayed() {
    let (mut keyboard, mut log) = attached();
    keyboard.key("CapsLock", true, NONE, &mut log);
    keyboard.seat_keymap(&swapped_keymap());
    log.take();
    keyboard.flush(&mut log);
    assert_eq!(log.take(), [Layout, Mods(0, CAPS)]);
}

#[test]
fn follows_the_seat_keymap() {
    let (mut keyboard, mut log) = attached();
    keyboard.seat_keymap(&format!("{}\0", swapped_keymap()));
    assert_eq!(keyboard.lookup('a').map(|k| k.key), Some(16));
    keyboard.flush(&mut log);
    assert_eq!(log.take(), [Layout, Mods(0, 0)]);
    // The compositor echoes what the device was given: nothing to do.
    keyboard.seat_keymap(&swapped_keymap());
    keyboard.seat_keymap(&temporary_keymap('é').unwrap());
    keyboard.flush(&mut log);
    assert_eq!(log.take(), []);
    assert_eq!(keyboard.lookup('a').map(|k| k.key), Some(16));
}

#[test]
fn ignores_keymaps_it_cannot_use() {
    let mut keyboard = Keyboard::new().unwrap();
    let too_long = " ".repeat(MAX_KEYMAP_BYTES + 1);
    for bad in ["", "\0\0", "ab\0c", "not an xkb keymap {", &too_long] {
        keyboard.seat_keymap(bad);
    }
    assert!(!keyboard.new_keymap);
    assert_eq!(keyboard.lookup('a').map(|k| k.key), Some(30));
}

#[test]
fn types_text_from_the_layout() {
    let (mut keyboard, mut log) = attached();
    assert_eq!(keyboard.text("aA\r\n\u{7}b", 100, &mut log), 4);
    assert_eq!(
        log.take(),
        [
            Down(30),
            Up(30),
            Mods(SHIFT, 0),
            Down(30),
            Up(30),
            Mods(0, 0),
            Down(28),
            Up(28),
            Down(48),
            Up(48),
            Mods(0, 0),
        ]
    );
}

#[test]
fn types_characters_the_layout_lacks() {
    let (mut keyboard, mut log) = attached();
    assert_eq!(keyboard.text("日本a€", 100, &mut log), 4);
    assert_eq!(
        log.take(),
        [
            Temporary('日'),
            Mods(0, 0),
            Down(247),
            Up(247),
            Temporary('本'),
            Mods(0, 0),
            Down(247),
            Up(247),
            Layout,
            Mods(0, 0),
            Down(30),
            Up(30),
            Temporary('€'),
            Mods(0, 0),
            Down(247),
            Up(247),
            Layout,
            Mods(0, 0),
        ]
    );
}

#[test]
fn text_is_unaffected_by_held_keys_and_locks() {
    let (mut keyboard, mut log) = attached();
    keyboard.key("CapsLock", true, NONE, &mut log);
    keyboard.key("CapsLock", false, NONE, &mut log);
    keyboard.key("ControlLeft", true, NONE, &mut log);
    keyboard.key("KeyA", true, NONE, &mut log);
    log.take();
    keyboard.text("aa", 100, &mut log);
    assert_eq!(
        log.take(),
        [
            // The held A is lifted once, then typed with no modifiers or lock.
            Up(30),
            Mods(0, 0),
            Down(30),
            Up(30),
            Down(30),
            Up(30),
            // Control and Caps Lock are back, and A is held again.
            Mods(CTRL, CAPS),
            Down(30),
        ]
    );
}

#[test]
fn stops_at_the_limit() {
    let (mut keyboard, mut log) = attached();
    assert_eq!(keyboard.text("\u{1}\u{2}abc", 2, &mut log), 2);
    assert_eq!(log.take(), [Down(30), Up(30), Down(48), Up(48), Mods(0, 0)]);
}

#[test]
fn keys_wait_until_the_layout_is_back() {
    let (mut keyboard, mut log) = attached();
    keyboard.temporary = true;
    log.broken = true;
    keyboard.key("KeyA", true, NONE, &mut log);
    assert_eq!(keyboard.text("a", 100, &mut log), 0);
    assert_eq!(log.take(), []);
    log.broken = false;
    keyboard.key("KeyA", true, NONE, &mut log);
    assert_eq!(log.take(), [Layout, Mods(0, 0), Down(30)]);
}

#[test]
fn pinch_holds_control() {
    let (mut keyboard, mut log) = attached();
    keyboard.pinch_ctrl(true, &mut log);
    keyboard.pinch_ctrl(true, &mut log);
    assert_eq!(log.take(), [Down(29), Mods(CTRL, 0)]);
    keyboard.pinch_ctrl(false, &mut log);
    keyboard.pinch_ctrl(false, &mut log);
    assert_eq!(log.take(), [Up(29), Mods(0, 0)]);

    // A Control the viewer holds is left alone.
    keyboard.key("ControlLeft", true, NONE, &mut log);
    log.take();
    keyboard.pinch_ctrl(true, &mut log);
    keyboard.pinch_ctrl(false, &mut log);
    assert_eq!(log.take(), []);

    // The viewer takes over a Control the pinch holds.
    keyboard.release_all(&mut log);
    keyboard.pinch_ctrl(true, &mut log);
    log.take();
    keyboard.key("ControlLeft", true, NONE, &mut log);
    keyboard.pinch_ctrl(false, &mut log);
    assert_eq!(log.take(), [Down(29)]);
    keyboard.key("ControlLeft", false, NONE, &mut log);
    assert_eq!(log.take(), [Up(29), Mods(0, 0)]);
}

#[test]
fn release_all_lifts_everything() {
    let (mut keyboard, mut log) = attached();
    keyboard.key("ShiftLeft", true, NONE, &mut log);
    keyboard.key("KeyA", true, NONE, &mut log);
    keyboard.pinch_ctrl(true, &mut log);
    log.take();
    keyboard.release_all(&mut log);
    assert_eq!(log.take(), [Up(29), Up(30), Up(42), Mods(0, 0)]);
    keyboard.release_all(&mut log);
    assert_eq!(log.take(), []);
}
