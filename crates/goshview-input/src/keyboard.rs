//! What the virtual keyboard sends: keymaps, keys and modifiers.
//!
//! The compositor does not derive modifiers from a virtual keyboard's keys, so
//! this tracks them with xkbcommon and sends them itself. It does no I/O; the
//! requests go to a [`Device`].

use goshview_media::Modifiers;
use xkbcommon::xkb;

use goshview_proto::keys::evdev_from_code;

use crate::keycodes::{self, is_modifier};

/// The keymap until the seat's own is known: US, evdev key codes.
const US_KEYMAP: &str = include_str!("us.xkb");
/// Marks the one-key keymaps used to type characters the layout lacks, so that
/// they are not taken for the seat's layout when the compositor echoes them.
const TEMPORARY_SECTION: &str = "xkb_symbols \"goshview_unicode\"";
/// The key of those keymaps: xkb key code 255, which no real keyboard uses.
const TEMPORARY_KEY: u32 = 247;
pub(crate) const MAX_KEYMAP_BYTES: usize = 4 << 20;

/// Where the virtual keyboard's requests go.
pub(crate) trait Device {
    /// Replaces the keymap. False if it could not be sent.
    fn keymap(&mut self, keymap: &str) -> bool;
    fn key(&mut self, key: u32, down: bool);
    fn modifiers(&mut self, modifiers: ModState);
}

/// The arguments of the virtual keyboard's `modifiers` request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModState {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

/// A set of evdev key codes below 256.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct KeySet([u64; 4]);

impl KeySet {
    fn contains(&self, key: u32) -> bool {
        self.0
            .get(key as usize / 64)
            .is_some_and(|word| word & (1 << (key % 64)) != 0)
    }

    fn set(&mut self, key: u32, present: bool) {
        if let Some(word) = self.0.get_mut(key as usize / 64) {
            if present {
                *word |= 1 << (key % 64);
            } else {
                *word &= !(1 << (key % 64));
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = u32> {
        (0..256).filter(|&key| self.contains(key))
    }
}

/// The key, modifiers and layout that produce a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CharKey {
    key: u32,
    mods: u32,
    group: u32,
}

pub(crate) struct Keyboard {
    context: xkb::Context,
    keymap: xkb::Keymap,
    state: xkb::State,
    /// The text `keymap` was compiled from.
    source: String,
    /// The last such text the device was given.
    uploaded: String,
    group: u32,
    /// Keys the viewer holds down.
    pressed: KeySet,
    /// The held keys that toggled a lock when pressed. Replaying them into a
    /// new state would toggle it back.
    toggles: KeySet,
    /// The last modifiers the device was given.
    sent: ModState,
    /// A pinch is holding Control down.
    pinch_ctrl: bool,
    /// The seat's keymap changed and the device does not have it yet.
    new_keymap: bool,
    /// The device has a temporary keymap.
    temporary: bool,
    modifiers_dirty: bool,
}

// SAFETY: the context, keymap and state are created here, never handed out and
// never cloned, so they move between threads together with every reference to
// them. libxkbcommon objects have no thread affinity; only concurrent use of
// one is unsafe, and `&mut self` or shared access to plain fields rules it out
// (the type is not `Sync`).
#[allow(unsafe_code)]
unsafe impl Send for Keyboard {}

fn compile(context: &xkb::Context, text: &str) -> Option<xkb::Keymap> {
    xkb::Keymap::new_from_string(
        context,
        text.to_owned(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
}

/// A state for `keymap` with the given locks and layout and the keys in `held`
/// down.
fn replay(keymap: &xkb::Keymap, locked: u32, group: u32, held: KeySet) -> xkb::State {
    let mut state = xkb::State::new(keymap);
    if locked != 0 || group != 0 {
        state.update_mask(0, 0, locked, 0, 0, group);
    }
    for key in held.iter() {
        state.update_key(xkb::Keycode::new(key + 8), xkb::KeyDirection::Down);
    }
    state
}

fn mask(keymap: &xkb::Keymap, modifier: &str) -> u32 {
    let index = keymap.mod_get_index(modifier);
    if index == xkb::MOD_INVALID {
        0
    } else {
        1u32.checked_shl(index).unwrap_or(0)
    }
}

/// A keymap with one key that types `c`, or `None` if `c` cannot be typed.
fn temporary_keymap(c: char) -> Option<String> {
    if c.is_control() {
        return None;
    }
    let code = u32::from(c);
    let keysym = if code < 0x100 {
        code
    } else {
        0x0100_0000 | code
    };
    Some(format!(
        "xkb_keymap {{ xkb_keycodes {{ minimum=8; maximum=255; <TEXT>=255; }}; \
         xkb_types {{ type \"ONE_LEVEL\" {{ modifiers=None; map[None]=Level1; }}; }}; \
         xkb_compatibility {{}}; {TEMPORARY_SECTION} {{ key <TEXT> {{ type=\"ONE_LEVEL\", \
         [ 0x{keysym:08X} ] }}; }}; }};"
    ))
}

fn is_keypad(key: u32) -> bool {
    matches!(key, 55 | 71..=83 | 96 | 98 | 117 | 121)
}

impl Keyboard {
    pub fn new() -> Option<Self> {
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
        context.set_log_level(xkb::LogLevel::Critical);
        let keymap = compile(&context, US_KEYMAP)?;
        let state = xkb::State::new(&keymap);
        Some(Self {
            context,
            keymap,
            state,
            source: US_KEYMAP.to_owned(),
            uploaded: String::new(),
            group: 0,
            pressed: KeySet::default(),
            toggles: KeySet::default(),
            sent: ModState::default(),
            pinch_ctrl: false,
            new_keymap: false,
            temporary: false,
            modifiers_dirty: false,
        })
    }

    /// Gives a newly created device its keymap.
    pub fn attach(&mut self, device: &mut dyn Device) -> bool {
        if !self.upload(device) {
            return false;
        }
        self.new_keymap = false;
        if self.group != 0 {
            let modifiers = ModState {
                group: self.group,
                ..ModState::default()
            };
            self.push(device, modifiers, true);
        }
        true
    }

    /// Takes on the seat keyboard's keymap, so that the viewer's keys mean what
    /// they would on the host's keyboard. [`Self::flush`] gives it to the
    /// device.
    pub fn seat_keymap(&mut self, text: &str) {
        let text = text.trim_end_matches('\0');
        if text.is_empty()
            || text.len() > MAX_KEYMAP_BYTES
            || text.contains('\0')
            || text.contains(TEMPORARY_SECTION)
            || text == self.uploaded
            || text == self.source
        {
            return;
        }
        let Some(keymap) = compile(&self.context, text) else {
            return;
        };
        let group = if self.group < keymap.num_layouts() {
            self.group
        } else {
            0
        };
        let locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        self.state = replay(&keymap, locked, group, self.held_without_toggles());
        self.keymap = keymap;
        self.group = group;
        self.source = text.to_owned();
        self.new_keymap = true;
    }

    /// Takes on the seat keyboard's active layout.
    pub fn seat_group(&mut self, group: u32) {
        let group = if group < self.keymap.num_layouts() {
            group
        } else {
            0
        };
        if group == self.group {
            return;
        }
        let locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        self.state = replay(&self.keymap, locked, group, self.held_without_toggles());
        self.group = group;
        self.modifiers_dirty = true;
    }

    /// Brings the device up to date with the seat.
    pub fn flush(&mut self, device: &mut dyn Device) {
        if (self.new_keymap || self.temporary) && self.upload(device) {
            self.new_keymap = false;
            self.modifiers_dirty = true;
        }
        if self.modifiers_dirty {
            self.modifiers_dirty = false;
            let modifiers = self.serialize(None);
            self.push(device, modifiers, true);
        }
    }

    /// Presses or releases a key. `hints` are the modifiers the viewer says are
    /// held, which apply even if it never sent their keys.
    pub fn key(&mut self, code: &str, down: bool, hints: Modifiers, device: &mut dyn Device) {
        let Some(key) = evdev_from_code(code) else {
            return;
        };
        self.flush(device);
        if self.temporary {
            return;
        }
        let was_down =
            self.pressed.contains(key) || (key == keycodes::LEFT_CTRL && self.pinch_ctrl);
        if down && key == keycodes::LEFT_CTRL {
            self.pinch_ctrl = false;
        }
        self.pressed.set(key, down);
        let modifier = is_modifier(key);
        // A key sees the modifiers in force before it.
        if !modifier {
            let modifiers = self.serialize(Some(hints));
            self.push(device, modifiers, false);
        }
        device.key(key, down);
        if down != was_down {
            self.update_key(key, down);
        }
        // Releasing a modifier must not be undone by the viewer's stale hint.
        let modifiers = self.serialize((!modifier || down).then_some(hints));
        self.push(device, modifiers, false);
    }

    /// Types up to `limit` characters of `text`, whatever the layout, and
    /// returns how many it typed. Held keys and modifiers do not affect the
    /// result and are restored afterwards.
    pub fn text(&mut self, text: &str, limit: usize, device: &mut dyn Device) -> usize {
        self.flush(device);
        if self.temporary {
            return 0;
        }
        let mut typed = 0;
        let mut lifted = KeySet::default();
        let mut chars = text.chars().peekable();
        while typed < limit {
            let Some(c) = chars.next() else {
                break;
            };
            if c == '\r' {
                chars.next_if_eq(&'\n');
            }
            let target = match self.lookup(c) {
                Some(target) => {
                    if self.temporary {
                        if !self.upload(device) {
                            break;
                        }
                        let modifiers = ModState {
                            group: target.group,
                            ..ModState::default()
                        };
                        self.push(device, modifiers, true);
                    }
                    target
                }
                None => {
                    let Some(keymap) = temporary_keymap(c) else {
                        continue;
                    };
                    if !device.keymap(&keymap) {
                        continue;
                    }
                    self.temporary = true;
                    self.push(device, ModState::default(), true);
                    CharKey {
                        key: TEMPORARY_KEY,
                        mods: 0,
                        group: 0,
                    }
                }
            };
            if self.pressed.contains(target.key) && !lifted.contains(target.key) {
                device.key(target.key, false);
                lifted.set(target.key, true);
            }
            let modifiers = ModState {
                depressed: target.mods,
                group: target.group,
                ..ModState::default()
            };
            self.push(device, modifiers, false);
            device.key(target.key, true);
            device.key(target.key, false);
            typed += 1;
        }
        if self.temporary {
            self.upload(device);
        }
        if typed > 0 && !self.temporary {
            let modifiers = self.serialize(None);
            self.push(device, modifiers, true);
            for key in lifted.iter() {
                device.key(key, true);
            }
        }
        typed
    }

    /// Holds Control for a pinch, or lets it go. Leaves a Control the viewer
    /// itself holds alone.
    pub fn pinch_ctrl(&mut self, down: bool, device: &mut dyn Device) {
        self.flush(device);
        if self.temporary {
            return;
        }
        let held = self.pressed.contains(keycodes::LEFT_CTRL);
        if down == self.pinch_ctrl || (down && held) {
            return;
        }
        self.pinch_ctrl = down;
        if !down && held {
            return;
        }
        device.key(keycodes::LEFT_CTRL, down);
        self.update_key(keycodes::LEFT_CTRL, down);
        let modifiers = self.serialize(None);
        self.push(device, modifiers, false);
    }

    /// Releases every held key and clears all modifiers, locks included.
    pub fn release_all(&mut self, device: &mut dyn Device) {
        if self.pinch_ctrl && !self.pressed.contains(keycodes::LEFT_CTRL) {
            device.key(keycodes::LEFT_CTRL, false);
        }
        self.pinch_ctrl = false;
        for key in self.pressed.iter() {
            device.key(key, false);
        }
        self.pressed = KeySet::default();
        self.toggles = KeySet::default();
        self.state = replay(&self.keymap, 0, self.group, KeySet::default());
        if (self.sent.depressed | self.sent.latched | self.sent.locked) != 0 {
            let modifiers = ModState {
                group: self.group,
                ..ModState::default()
            };
            self.push(device, modifiers, true);
        }
    }

    fn upload(&mut self, device: &mut dyn Device) -> bool {
        let sent = device.keymap(&self.source);
        if sent {
            self.uploaded.clone_from(&self.source);
            self.temporary = false;
        }
        sent
    }

    fn push(&mut self, device: &mut dyn Device, modifiers: ModState, force: bool) {
        if force || modifiers != self.sent {
            self.sent = modifiers;
            device.modifiers(modifiers);
        }
    }

    fn held_without_toggles(&self) -> KeySet {
        let mut held = self.pressed;
        for key in self.toggles.iter() {
            held.set(key, false);
        }
        held
    }

    fn update_key(&mut self, key: u32, down: bool) {
        let direction = if down {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        let changed = self.state.update_key(xkb::Keycode::new(key + 8), direction);
        let locks = xkb::STATE_MODS_LOCKED | xkb::STATE_LAYOUT_LOCKED;
        self.toggles.set(key, down && changed & locks != 0);
        if changed & xkb::STATE_LAYOUT_LOCKED != 0 {
            let group = self.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED);
            if group < self.keymap.num_layouts() {
                self.group = group;
            }
        }
    }

    /// The current modifiers, plus those in `hints` that no held key accounts
    /// for.
    fn serialize(&self, hints: Option<Modifiers>) -> ModState {
        let mut modifiers = ModState {
            depressed: self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        };
        let Some(hints) = hints else {
            return modifiers;
        };
        let held = |a, b| self.pressed.contains(a) || self.pressed.contains(b);
        let mut add = |wanted: bool, name| {
            if wanted {
                modifiers.depressed |= mask(&self.keymap, name);
            }
        };
        add(
            hints.shift && !held(keycodes::LEFT_SHIFT, keycodes::RIGHT_SHIFT),
            xkb::MOD_NAME_SHIFT,
        );
        // Windows viewers report AltGr as Control and Alt: with the right Alt
        // down, neither hint is real.
        add(
            hints.ctrl
                && !held(keycodes::LEFT_CTRL, keycodes::RIGHT_CTRL)
                && !self.pressed.contains(keycodes::RIGHT_ALT),
            xkb::MOD_NAME_CTRL,
        );
        add(
            hints.alt && !held(keycodes::LEFT_ALT, keycodes::RIGHT_ALT),
            xkb::MOD_NAME_ALT,
        );
        add(
            hints.meta && !held(keycodes::LEFT_META, keycodes::RIGHT_META),
            xkb::MOD_NAME_LOGO,
        );
        modifiers
    }

    /// The key of the current keymap that types `c`, preferring the active
    /// layout.
    fn lookup(&self, c: char) -> Option<CharKey> {
        let plain = |key| CharKey {
            key,
            mods: 0,
            group: self.group,
        };
        match c {
            '\n' | '\r' => Some(plain(28)),
            '\t' => Some(plain(15)),
            c if c.is_control() => None,
            c => {
                let layouts = self.keymap.num_layouts().max(1);
                let active = if self.group < layouts { self.group } else { 0 };
                std::iter::once(active)
                    .chain((0..layouts).filter(|&group| group != active))
                    .find_map(|group| self.lookup_in_group(c, group))
            }
        }
    }

    /// The simplest way to type `c` in one layout.
    fn lookup_in_group(&self, c: char, group: u32) -> Option<CharKey> {
        find_key(&self.keymap, c, group).map(|(key, mods)| CharKey { key, mods, group })
    }
}

/// The simplest way to type `c` in one layout of `keymap`: the evdev key code
/// and the modifier mask to hold, preferring keys off the keypad, then fewer
/// modifiers, then lower levels. `None` if the layout cannot type it.
pub fn find_key(keymap: &xkb::Keymap, c: char, group: u32) -> Option<(u32, u32)> {
    let unwanted = [
        xkb::MOD_NAME_CTRL,
        xkb::MOD_NAME_ALT,
        xkb::MOD_NAME_LOGO,
        xkb::MOD_NAME_CAPS,
        xkb::MOD_NAME_NUM,
    ]
    .iter()
    .fold(0, |all, name| all | mask(keymap, name));
    let first = keymap.min_keycode().raw().max(8);
    let last = keymap.max_keycode().raw().min(255 + 8);
    let mut best: Option<(u32, (u32, u32))> = None;
    for keycode in first..=last {
        let key = keycode - 8;
        let keycode = xkb::Keycode::new(keycode);
        for level in 0..keymap.num_levels_for_key(keycode, group).min(8) {
            let &[keysym] = keymap.key_get_syms_by_level(keycode, group, level) else {
                continue;
            };
            if xkb::keysym_to_utf32(keysym) != u32::from(c) {
                continue;
            }
            let mut masks = [0; 8];
            let count = keymap.key_get_mods_for_level(keycode, group, level, &mut masks);
            let Some(mods) = masks[..count.min(masks.len())]
                .iter()
                .copied()
                .filter(|mods| mods & unwanted == 0)
                .min_by_key(|mods| mods.count_ones())
            else {
                continue;
            };
            let score = u32::from(is_keypad(key)) * 1000 + mods.count_ones() * 10 + level;
            if best.is_none_or(|(lowest, _)| score < lowest) {
                best = Some((score, (key, mods)));
            }
        }
    }
    best.map(|(_, target)| target)
}

#[cfg(test)]
mod tests;
