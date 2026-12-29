//! GNOME will not start a sharing session while its screensaver has blanked
//! the screen. If this computer's own graphical session is not locked, ending
//! the blanking is no more than touching the mouse would do.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use zbus::connection::Builder;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::bus::Bus;

const TIMEOUT: Duration = Duration::from_secs(1);
const LOGIN: &str = "org.freedesktop.login1";
const SCREENSAVER: &str = "org.gnome.ScreenSaver";

/// Whether the screensaver was ended, so that sharing is worth trying again.
pub(crate) fn wake(bus: &Bus, system_bus: Option<&str>, cancel: &AtomicBool) -> bool {
    if !bus.name_has_owner("org.gnome.Mutter.RemoteDesktop") {
        return false;
    }
    let builder = match system_bus {
        Some(address) => Builder::address(address),
        None => Builder::system(),
    };
    let Ok(system) = zbus::block_on(builder.method_timeout(TIMEOUT).build()) else {
        return false;
    };
    if !unlocked(&system) || !blanked(bus) {
        return false;
    }
    // Look again right before acting: the screen may have been locked since.
    if !unlocked(&system) || cancel.load(Ordering::Acquire) {
        return false;
    }
    bus.call(
        SCREENSAVER,
        "/org/gnome/ScreenSaver",
        SCREENSAVER,
        "SetActive",
        &false,
    )
    .is_ok()
}

fn blanked(bus: &Bus) -> bool {
    // Do not start a screensaver that is not running just to ask it.
    bus.name_has_owner(SCREENSAVER)
        && bus
            .call(
                SCREENSAVER,
                "/org/gnome/ScreenSaver",
                SCREENSAVER,
                "GetActive",
                &(),
            )
            .and_then(|reply| reply.body().deserialize::<bool>())
            .unwrap_or(false)
}

fn property(system: &Connection, path: &str, interface: &str, name: &str) -> Option<OwnedVariant> {
    zbus::block_on(system.call_method(
        Some(LOGIN),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(interface, name),
    ))
    .ok()?
    .body()
    .deserialize()
    .ok()
}

/// Whether this user's graphical session is a Wayland one that is not locked.
fn unlocked(system: &Connection) -> bool {
    let user = format!(
        "/org/freedesktop/login1/user/_{}",
        rustix::process::getuid().as_raw()
    );
    let display =
        property(system, &user, "org.freedesktop.login1.User", "Display").and_then(|value| {
            let value: &Variant<'static> = &value;
            <(String, OwnedObjectPath)>::try_from(value.try_clone().ok()?).ok()
        });
    let Some((_, session)) = display else {
        return false;
    };
    let read = |name| {
        property(
            system,
            session.as_str(),
            "org.freedesktop.login1.Session",
            name,
        )
    };
    let wayland = read("Type").is_some_and(|v| v.downcast_ref::<&str>() == Ok("wayland"));
    wayland && read("LockedHint").is_some_and(|v| v.downcast_ref::<bool>() == Ok(false))
}
