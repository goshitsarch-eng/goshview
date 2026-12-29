//! Which keys to press: for the viewer's keys and modifier hints, and for
//! typing characters.
//!
//! The portal takes keys one at a time and works out the modifiers itself, so
//! a modifier the viewer only hints at has to be pressed for real.

use std::collections::BTreeSet;

use goshview_input::find_key;
use goshview_input::keycodes::{
    LEFT_ALT, LEFT_CTRL, LEFT_META, LEFT_SHIFT, RIGHT_ALT, RIGHT_CTRL, RIGHT_META, RIGHT_SHIFT,
    is_modifier,
};
use goshview_media::Modifiers;
use xkbcommon::xkb;

const ESCAPE: u32 = 1;
const BACKSPACE: u32 = 14;
const TAB: u32 = 15;
const ENTER: u32 = 28;
/// The modifier keys tried, in this order, to reach a modifier mask.
const MODIFIER_KEYS: [u32; 8] = [
    LEFT_SHIFT,
    RIGHT_SHIFT,
    LEFT_CTRL,
    RIGHT_CTRL,
    LEFT_ALT,
    RIGHT_ALT,
    LEFT_META,
    RIGHT_META,
];

/// One key going down or up.
pub(crate) type Stroke = (u32, bool);

/// The keys that are down on the computer because of this viewer.
#[derive(Debug, Default)]
pub(crate) struct Keys {
    /// Keys the viewer holds.
    held: BTreeSet<u32>,
    /// Modifiers pressed because a key press said they were on.
    hinted: BTreeSet<u32>,
    /// A pinch is holding Control down.
    pinch: bool,
}

impl Keys {
    fn down(&self, key: u32) -> bool {
        self.held.contains(&key) || self.hinted.contains(&key) || (key == LEFT_CTRL && self.pinch)
    }

    /// The viewer's `key` went down or up. `hints` says which modifiers the
    /// viewer had on.
    pub fn key(&mut self, key: u32, down: bool, hints: Modifiers) -> Vec<Stroke> {
        let mut strokes = Vec::new();
        if down {
            // The compositor's clients repeat a held key themselves.
            if self.held.contains(&key) {
                return strokes;
            }
            if !is_modifier(key) {
                self.follow(hints, &mut strokes);
            }
            let already = self.down(key);
            // The key is the viewer's now, however it came to be down.
            self.hinted.remove(&key);
            if key == LEFT_CTRL {
                self.pinch = false;
            }
            self.held.insert(key);
            if !already {
                strokes.push((key, true));
            }
        } else if self.held.remove(&key) {
            strokes.push((key, false));
            if self.held.iter().all(|&key| is_modifier(key)) {
                strokes.extend(
                    std::mem::take(&mut self.hinted)
                        .into_iter()
                        .map(|k| (k, false)),
                );
            }
        }
        strokes
    }

    /// Presses and releases hinted modifiers so that they are what `hints`
    /// says, beyond what the viewer holds.
    fn follow(&mut self, hints: Modifiers, strokes: &mut Vec<Stroke>) {
        let held = |a, b| self.held.contains(&a) || self.held.contains(&b);
        let mut wanted = BTreeSet::new();
        if hints.shift && !held(LEFT_SHIFT, RIGHT_SHIFT) {
            wanted.insert(LEFT_SHIFT);
        }
        // Windows viewers report AltGr as Control and Alt: with the right Alt
        // down, neither hint is real.
        if hints.ctrl && !held(LEFT_CTRL, RIGHT_CTRL) && !self.held.contains(&RIGHT_ALT) {
            wanted.insert(LEFT_CTRL);
        }
        if hints.alt && !held(LEFT_ALT, RIGHT_ALT) {
            wanted.insert(LEFT_ALT);
        }
        if hints.meta && !held(LEFT_META, RIGHT_META) {
            wanted.insert(LEFT_META);
        }
        let pinch = self.pinch;
        let pressed_anyway = |key: u32| key == LEFT_CTRL && pinch;
        for &key in self.hinted.difference(&wanted) {
            if !pressed_anyway(key) {
                strokes.push((key, false));
            }
        }
        for &key in wanted.difference(&self.hinted) {
            if !pressed_anyway(key) {
                strokes.push((key, true));
            }
        }
        self.hinted = wanted;
    }

    /// Holds Control for a pinch, or lets it go, leaving alone a Control that
    /// is down for another reason.
    pub fn pinch(&mut self, down: bool) -> Option<Stroke> {
        let other = self.held.contains(&LEFT_CTRL) || self.hinted.contains(&LEFT_CTRL);
        if down == self.pinch || (down && other) {
            return None;
        }
        self.pinch = down;
        (!other).then_some((LEFT_CTRL, down))
    }

    /// The modifiers that are down, to be lifted while text is typed and then
    /// pressed again.
    pub fn modifiers_down(&self) -> Vec<u32> {
        let mut down: BTreeSet<u32> = self
            .held
            .iter()
            .chain(&self.hinted)
            .copied()
            .filter(|&key| is_modifier(key))
            .collect();
        if self.pinch {
            down.insert(LEFT_CTRL);
        }
        down.into_iter().collect()
    }

    /// The other keys that are down.
    pub fn is_held(&self, key: u32) -> bool {
        self.held.contains(&key)
    }

    /// Lets go of everything, plain keys before modifiers.
    pub fn release_all(&mut self) -> Vec<Stroke> {
        let mut down: BTreeSet<u32> = std::mem::take(&mut self.held);
        down.append(&mut self.hinted);
        if std::mem::take(&mut self.pinch) {
            down.insert(LEFT_CTRL);
        }
        let (modifiers, plain): (Vec<u32>, Vec<u32>) =
            down.into_iter().partition(|&key| is_modifier(key));
        plain
            .into_iter()
            .chain(modifiers)
            .map(|key| (key, false))
            .collect()
    }
}

/// The X keysym that stands for `c`, or `None` for a control character that
/// no key types.
pub(crate) fn keysym(c: char) -> Option<u32> {
    match u32::from(c) {
        _ if c == '\n' || c == '\r' => Some(0xff0d),
        _ if c == '\t' => Some(0xff09),
        0x08 => Some(0xff08),
        0x1b => Some(0xff1b),
        code @ (0x20..=0x7e | 0xa0..=0xff) => Some(code),
        code @ 0x100.. => Some(0x0100_0000 | code),
        _ => None,
    }
}

/// The key code of a character that no layout moves.
fn fixed_key(c: char) -> Option<u32> {
    match c {
        '\n' | '\r' => Some(ENTER),
        '\t' => Some(TAB),
        '\u{8}' => Some(BACKSPACE),
        '\u{1b}' => Some(ESCAPE),
        _ => None,
    }
}

/// A compiled keymap, and what typing with it needs.
pub(crate) struct Layout {
    keymap: xkb::Keymap,
    /// What each of [`MODIFIER_KEYS`] sets.
    masks: [u32; 8],
}

/// How to type one character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Typing {
    pub key: u32,
    /// The modifier keys to hold meanwhile.
    pub modifiers: Vec<u32>,
}

impl Layout {
    pub fn new(keymap: &str) -> Option<Self> {
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
        context.set_log_level(xkb::LogLevel::Critical);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            keymap.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        let masks = MODIFIER_KEYS.map(|key| {
            let mut state = xkb::State::new(&keymap);
            state.update_key(xkb::Keycode::new(key + 8), xkb::KeyDirection::Down);
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED)
        });
        Some(Self { keymap, masks })
    }

    /// How to type `c` in layout `group` with the locks `locked` on. `None` if
    /// that layout cannot.
    pub fn typing(&self, c: char, group: u32, locked: u32) -> Option<Typing> {
        if let Some(key) = fixed_key(c) {
            return Some(Typing {
                key,
                modifiers: Vec::new(),
            });
        }
        if c.is_control() {
            return None;
        }
        let group = if group < self.keymap.num_layouts() {
            group
        } else {
            0
        };
        let (key, mut mods) = find_key(&self.keymap, c, group)?;
        // With Caps Lock on, a letter may need Shift the other way round.
        let produces = |mods| {
            let mut state = xkb::State::new(&self.keymap);
            state.update_mask(mods, 0, locked, 0, 0, group);
            let symbol = state.key_get_one_sym(xkb::Keycode::new(key + 8));
            xkb::keysym_to_utf32(symbol) == u32::from(c)
        };
        if locked != 0 && !produces(mods) {
            let shift = self.masks[0];
            if !produces(mods ^ shift) {
                return None;
            }
            mods ^= shift;
        }
        let mut modifiers = Vec::new();
        for (&modifier, &mask) in MODIFIER_KEYS.iter().zip(&self.masks) {
            if mask != 0 && mods & mask == mask {
                modifiers.push(modifier);
                mods &= !mask;
            }
        }
        (mods == 0).then_some(Typing { key, modifiers })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: &str = include_str!("../../goshview-input/src/us.xkb");

    fn hints(shift: bool, ctrl: bool, alt: bool, meta: bool) -> Modifiers {
        Modifiers {
            shift,
            ctrl,
            alt,
            meta,
        }
    }

    const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };
    const A: u32 = 30;
    const C: u32 = 46;

    #[test]
    fn presses_a_hinted_modifier_for_the_key_and_releases_it_after() {
        let mut keys = Keys::default();
        let ctrl = hints(false, true, false, false);
        assert_eq!(keys.key(C, true, ctrl), [(LEFT_CTRL, true), (C, true)]);
        // Repeats are the clients' business.
        assert_eq!(keys.key(C, true, ctrl), []);
        assert_eq!(keys.key(C, false, ctrl), [(C, false), (LEFT_CTRL, false)]);
        assert_eq!(keys.key(C, false, NONE), []);
    }

    #[test]
    fn does_not_press_what_the_viewer_holds() {
        let mut keys = Keys::default();
        let shift = hints(true, false, false, false);
        assert_eq!(keys.key(RIGHT_SHIFT, true, shift), [(RIGHT_SHIFT, true)]);
        assert_eq!(keys.key(A, true, shift), [(A, true)]);
        assert_eq!(keys.key(A, false, shift), [(A, false)]);
        assert_eq!(keys.key(RIGHT_SHIFT, false, shift), [(RIGHT_SHIFT, false)]);
    }

    #[test]
    fn follows_hints_from_one_key_to_the_next() {
        let mut keys = Keys::default();
        let ctrl = hints(false, true, false, false);
        let shift = hints(true, false, false, false);
        keys.key(A, true, ctrl);
        assert_eq!(
            keys.key(C, true, shift),
            [(LEFT_CTRL, false), (LEFT_SHIFT, true), (C, true)]
        );
        // Still a key down: the modifier stays.
        assert_eq!(keys.key(A, false, NONE), [(A, false)]);
        assert_eq!(keys.key(C, false, NONE), [(C, false), (LEFT_SHIFT, false)]);
    }

    #[test]
    fn a_modifier_the_viewer_then_presses_becomes_theirs() {
        let mut keys = Keys::default();
        keys.key(C, true, hints(false, true, false, false));
        assert_eq!(keys.key(LEFT_CTRL, true, NONE), []);
        assert_eq!(keys.key(C, false, NONE), [(C, false)]);
        assert_eq!(keys.key(LEFT_CTRL, false, NONE), [(LEFT_CTRL, false)]);
    }

    #[test]
    fn alt_gr_is_not_control_and_alt() {
        let mut keys = Keys::default();
        keys.key(RIGHT_ALT, true, NONE);
        assert_eq!(
            keys.key(A, true, hints(false, true, true, false)),
            [(A, true)]
        );
    }

    #[test]
    fn pinching_holds_control_only_if_nothing_else_does() {
        let mut keys = Keys::default();
        assert_eq!(keys.pinch(true), Some((LEFT_CTRL, true)));
        assert_eq!(keys.pinch(true), None);
        assert_eq!(keys.modifiers_down(), [LEFT_CTRL]);
        assert_eq!(keys.pinch(false), Some((LEFT_CTRL, false)));

        keys.key(LEFT_CTRL, true, NONE);
        assert_eq!(keys.pinch(true), None);
        assert_eq!(keys.pinch(false), None);

        // The viewer presses Control during a pinch: it stays after it.
        keys.release_all();
        keys.pinch(true);
        assert_eq!(keys.key(LEFT_CTRL, true, NONE), []);
        assert_eq!(keys.pinch(false), None);
        assert_eq!(keys.key(LEFT_CTRL, false, NONE), [(LEFT_CTRL, false)]);
    }

    #[test]
    fn releases_everything_once_plain_keys_first() {
        let mut keys = Keys::default();
        keys.key(LEFT_SHIFT, true, NONE);
        keys.key(C, true, hints(true, true, false, false));
        keys.pinch(true);
        assert_eq!(
            keys.release_all(),
            [(C, false), (LEFT_CTRL, false), (LEFT_SHIFT, false)]
        );
        assert_eq!(keys.release_all(), []);
    }

    #[test]
    fn knows_the_keysyms() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('€'), Some(0x0100_20ac));
        assert_eq!(keysym('😀'), Some(0x0101_f600));
        assert_eq!(keysym('\r'), Some(0xff0d));
        assert_eq!(keysym('\u{7}'), None);
        assert_eq!(keysym('\u{85}'), None);
    }

    #[test]
    fn types_with_the_layouts_own_keys() {
        let layout = Layout::new(US).unwrap();
        let typing = |c, locked| layout.typing(c, 0, locked);
        let plain = |key| {
            Some(Typing {
                key,
                modifiers: Vec::new(),
            })
        };
        let shifted = |key| {
            Some(Typing {
                key,
                modifiers: vec![LEFT_SHIFT],
            })
        };
        assert_eq!(typing('a', 0), plain(A));
        assert_eq!(typing('A', 0), shifted(A));
        assert_eq!(typing('!', 0), shifted(2));
        assert_eq!(typing('\n', 0), plain(ENTER));
        assert_eq!(typing('é', 0), None);
        assert_eq!(typing('\u{7}', 0), None);
        // A group the keymap does not have means the first.
        assert_eq!(layout.typing('a', 9, 0), plain(A));

        let mut state = xkb::State::new(&layout.keymap);
        state.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Down);
        state.update_key(xkb::Keycode::new(58 + 8), xkb::KeyDirection::Up);
        let caps = state.serialize_mods(xkb::STATE_MODS_LOCKED);
        assert_ne!(caps, 0);
        assert_eq!(typing('a', caps), shifted(A));
        assert_eq!(typing('A', caps), plain(A));
        assert_eq!(typing('1', caps), plain(2));
    }

    #[test]
    fn a_keymap_that_will_not_compile_is_none() {
        assert!(Layout::new("not a keymap").is_none());
    }
}
