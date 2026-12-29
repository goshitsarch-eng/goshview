//! Which of the wlroots protocols the Wayland server offers.

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

use crate::Error;

/// What the compositor lets a client do itself. KDE Plasma and GNOME offer
/// none of these: there, the desktop portals do the work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Protocols {
    /// `zwlr_screencopy_manager_v1`, which [`wlr::WlrCapture`](crate::wlr::WlrCapture) needs.
    pub screencopy: bool,
    /// `zwlr_virtual_pointer_manager_v1`.
    pub virtual_pointer: bool,
    /// `zwp_virtual_keyboard_manager_v1`.
    pub virtual_keyboard: bool,
}

impl Protocols {
    fn note(&mut self, interface: &str) {
        match interface {
            "zwlr_screencopy_manager_v1" => self.screencopy = true,
            "zwlr_virtual_pointer_manager_v1" => self.virtual_pointer = true,
            "zwp_virtual_keyboard_manager_v1" => self.virtual_keyboard = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Protocols {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            state.note(&interface);
        }
    }
}

/// Asks the Wayland server of `$WAYLAND_DISPLAY` what it offers.
pub fn protocols() -> Result<Protocols, Error> {
    let wayland = |e: &dyn std::fmt::Display| Error::Wayland(e.to_string());
    let connection = Connection::connect_to_env().map_err(|e| wayland(&e))?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut found = Protocols::default();
    queue.roundtrip(&mut found).map_err(|e| wayland(&e))?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_only_the_wlroots_protocols() {
        let mut found = Protocols::default();
        for interface in ["wl_compositor", "zwlr_screencopy_manager_v1", "wl_seat"] {
            found.note(interface);
        }
        assert!(found.screencopy && !found.virtual_pointer && !found.virtual_keyboard);
        found.note("zwlr_virtual_pointer_manager_v1");
        found.note("zwp_virtual_keyboard_manager_v1");
        assert!(found.virtual_pointer && found.virtual_keyboard);
    }
}
