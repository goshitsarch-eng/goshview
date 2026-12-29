//! The Linux keys the keyboard treats specially.

pub(crate) const LEFT_CTRL: u32 = 29;
pub(crate) const LEFT_SHIFT: u32 = 42;
pub(crate) const RIGHT_SHIFT: u32 = 54;
pub(crate) const LEFT_ALT: u32 = 56;
pub(crate) const RIGHT_CTRL: u32 = 97;
pub(crate) const RIGHT_ALT: u32 = 100;
pub(crate) const LEFT_META: u32 = 125;
pub(crate) const RIGHT_META: u32 = 126;

pub(crate) fn is_modifier(key: u32) -> bool {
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
