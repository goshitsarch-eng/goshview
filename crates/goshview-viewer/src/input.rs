//! From the window's events to what the host is told. Nothing here touches the
//! window, so it can be tested.

use std::collections::BTreeSet;

use goshui::kit::{CursorStyle, MouseButton, NavigationDirection};
use goshview_proto::input::{ModifierBits, Position, ViewerMessage};

/// Where the picture sits in the window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl Fit {
    /// The largest rectangle of the picture's shape, centred in the area that
    /// starts at `origin` in the window.
    pub fn new(origin: (f32, f32), area: (f32, f32), picture: (u32, u32)) -> Self {
        let (aw, ah) = (area.0.max(1.0), area.1.max(1.0));
        let (pw, ph) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
        // The side that limits takes the area's length exactly.
        let (width, height) = if aw * ph <= ah * pw {
            (aw, ph * aw / pw)
        } else {
            (pw * ah / ph, ah)
        };
        Self {
            left: origin.0 + (aw - width) / 2.0,
            top: origin.1 + (ah - height) / 2.0,
            width,
            height,
        }
    }

    /// The point of the picture under a window position, held to its edges.
    pub fn position(&self, x: f32, y: f32) -> Position {
        Position::from_normalized(
            f64::from((x - self.left) / self.width),
            f64::from((y - self.top) / self.height),
        )
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.left + self.width && y >= self.top && y < self.top + self.height
    }
}

/// The DOM's number for a button, which the protocol uses.
pub fn button_number(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::Navigate(NavigationDirection::Back) => 3,
        MouseButton::Navigate(NavigationDirection::Forward) => 4,
    }
}

/// The host's pointer shape as the local one.
pub fn cursor_style(name: &str) -> CursorStyle {
    match name {
        "text" => CursorStyle::IBeam,
        "pointer" => CursorStyle::PointingHand,
        "ew-resize" => CursorStyle::ResizeLeftRight,
        "ns-resize" => CursorStyle::ResizeUpDown,
        "nwse-resize" => CursorStyle::ResizeUpLeftDownRight,
        "nesw-resize" => CursorStyle::ResizeUpRightDownLeft,
        "move" | "grabbing" => CursorStyle::ClosedHand,
        "grab" => CursorStyle::OpenHand,
        "crosshair" => CursorStyle::Crosshair,
        "not-allowed" => CursorStyle::OperationNotAllowed,
        _ => CursorStyle::Arrow,
    }
}

/// The keys held down, by `KeyboardEvent.code`.
#[derive(Debug, Default)]
pub struct Held(BTreeSet<&'static str>);

impl Held {
    pub fn modifiers(&self) -> ModifierBits {
        let any = |codes: [&str; 2]| codes.iter().any(|c| self.0.contains(c));
        let mut bits = 0;
        for (codes, bit) in [
            (["ShiftLeft", "ShiftRight"], ModifierBits::SHIFT),
            (["ControlLeft", "ControlRight"], ModifierBits::CTRL),
            (["AltLeft", "AltRight"], ModifierBits::ALT),
            (["MetaLeft", "MetaRight"], ModifierBits::META),
        ] {
            if any(codes) {
                bits |= bit;
            }
        }
        ModifierBits(bits)
    }

    /// What to send for a key going down or up. `None` for the release of a key
    /// whose press the host never saw.
    pub fn key(&mut self, code: &'static str, down: bool) -> Option<ViewerMessage> {
        let repeat = if down {
            !self.0.insert(code)
        } else if self.0.remove(code) {
            false
        } else {
            return None;
        };
        Some(ViewerMessage::Key {
            down,
            modifiers: self.modifiers(),
            repeat,
            code: code.to_owned(),
        })
    }

    /// Lets everything go.
    pub fn release(&mut self) -> Vec<ViewerMessage> {
        let held: Vec<_> = self.0.iter().copied().collect();
        held.into_iter()
            .filter_map(|code| self.key(code, false))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_is_centred_and_positions_follow_it() {
        let fit = Fit::new((0.0, 40.0), (1000.0, 1000.0), (1920, 1080));
        assert_eq!((fit.width, fit.height), (1000.0, 562.5));
        assert_eq!((fit.left, fit.top), (0.0, 258.75));
        let at = |x, y| {
            let p = fit.position(x, y);
            (p.x, p.y)
        };
        assert_eq!(at(0.0, 258.75), (0, 0));
        assert_eq!(at(1000.0, 821.25), (65535, 65535));
        assert_eq!(at(500.0, 540.0), (32768, 32768));
        // Outside, as while dragging, stays on the edge.
        assert_eq!(at(-50.0, 2000.0), (0, 65535));
        assert!(fit.contains(1.0, 300.0) && !fit.contains(1.0, 100.0));
        // The area need not start at the window's left edge.
        let beside = Fit::new((256.0, 40.0), (1000.0, 1000.0), (1920, 1080));
        assert_eq!((beside.left, beside.top), (256.0, 258.75));
    }

    #[test]
    fn held_keys_carry_modifiers_and_are_released() {
        let mut held = Held::default();
        assert!(held.key("KeyA", false).is_none());
        held.key("ShiftLeft", true).unwrap();
        let Some(ViewerMessage::Key {
            modifiers, repeat, ..
        }) = held.key("KeyA", true)
        else {
            panic!("no key");
        };
        assert_eq!((modifiers.0, repeat), (ModifierBits::SHIFT, false));
        assert!(matches!(
            held.key("KeyA", true),
            Some(ViewerMessage::Key { repeat: true, .. })
        ));
        let released = held.release();
        assert_eq!(released.len(), 2);
        assert!(
            released
                .iter()
                .all(|m| matches!(m, ViewerMessage::Key { down: false, .. }))
        );
        assert_eq!(held.modifiers().0, 0);
    }
}
