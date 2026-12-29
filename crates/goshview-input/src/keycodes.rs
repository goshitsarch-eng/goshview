//! The Linux (evdev) keys that are treated specially.

pub const LEFT_CTRL: u32 = 29;
pub const LEFT_SHIFT: u32 = 42;
pub const RIGHT_SHIFT: u32 = 54;
pub const LEFT_ALT: u32 = 56;
pub const RIGHT_CTRL: u32 = 97;
pub const RIGHT_ALT: u32 = 100;
pub const LEFT_META: u32 = 125;
pub const RIGHT_META: u32 = 126;

/// Whether `key` is a Shift, Control, Alt or Meta key.
pub fn is_modifier(key: u32) -> bool {
    matches!(
        key,
        LEFT_SHIFT
            | RIGHT_SHIFT
            | LEFT_CTRL
            | RIGHT_CTRL
            | LEFT_ALT
            | RIGHT_ALT
            | LEFT_META
            | RIGHT_META
    )
}
