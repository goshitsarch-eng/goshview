//! What differs between compositors: listing displays, headless outputs,
//! waking screens and hiding the pointer.

mod command;
mod hyprland;
mod sway;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use goshview_media::Display;
use serde_json::Value;

use self::command::Tool;
use crate::{Error, outputs};

/// The name given to the headless output created on Hyprland.
pub const HYPRLAND_HEADLESS_NAME: &str = "TAILREMOTE";

const CACHE_LIFETIME: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositorKind {
    Hyprland,
    Sway,
    /// A compositor whose outputs can be listed and captured, not changed.
    Other,
}

/// The headless output [`Compositor::ensure_headless`] settled on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessOutput {
    /// The display id.
    pub name: String,
    /// Whether it was created by this call rather than resized.
    pub created: bool,
}

#[derive(Debug, Clone, Copy)]
struct Mode {
    width: u32,
    height: u32,
    fps: u32,
    scale: f32,
}

#[derive(Debug)]
enum Control {
    Hyprland(Tool),
    Sway(Tool),
    None,
}

#[derive(Debug)]
struct Inner {
    control: Control,
    /// Whether to ask the Wayland server for outputs when there is no tool to
    /// ask, or it fails.
    wayland_list: bool,
    /// The sway output this process created.
    owned_sway: Mutex<Option<String>>,
    /// Serializes creating, resizing and removing outputs.
    changes: Mutex<()>,
    cache: Mutex<Option<(Instant, Vec<Display>)>>,
    /// How many captures want the Hyprland pointer hidden.
    cursor_hides: Mutex<u32>,
}

/// The compositor of the current session. Cheap to clone; clones share which
/// headless output is owned, so keep one for the whole host.
#[derive(Debug, Clone)]
pub struct Compositor(Arc<Inner>);

impl Compositor {
    /// Looks at the environment for Hyprland or sway.
    pub fn from_env() -> Self {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let control = if set("HYPRLAND_INSTANCE_SIGNATURE") {
            Control::Hyprland(Tool::new("hyprctl"))
        } else if set("SWAYSOCK") {
            Control::Sway(Tool::new("swaymsg"))
        } else {
            Control::None
        };
        Self::new(control, true)
    }

    fn new(control: Control, wayland_list: bool) -> Self {
        Self(Arc::new(Inner {
            control,
            wayland_list,
            owned_sway: Mutex::new(None),
            changes: Mutex::new(()),
            cache: Mutex::new(None),
            cursor_hides: Mutex::new(0),
        }))
    }

    pub fn kind(&self) -> CompositorKind {
        match self.0.control {
            Control::Hyprland(_) => CompositorKind::Hyprland,
            Control::Sway(_) => CompositorKind::Sway,
            Control::None => CompositorKind::Other,
        }
    }

    /// Whether [`ensure_headless`](Self::ensure_headless) can work here.
    pub fn supports_virtual_display(&self) -> bool {
        self.kind() != CompositorKind::Other
    }

    /// The enabled displays. One of them is marked primary.
    pub fn list_displays(&self) -> Result<Vec<Display>, Error> {
        let listed = match &self.0.control {
            Control::Hyprland(hyprctl) => self.0.hypr_list(hyprctl),
            Control::Sway(swaymsg) => self.0.sway_list(swaymsg),
            Control::None => Err(Error::Unsupported("listing displays")),
        };
        match listed {
            Err(_) if self.0.wayland_list => outputs::list(|name| self.is_headless(name)),
            listed => listed,
        }
    }

    /// Like [`list_displays`](Self::list_displays), but may answer with a list
    /// up to 2.5 seconds old.
    pub fn list_displays_cached(&self) -> Result<Vec<Display>, Error> {
        let mut cache = lock(&self.0.cache);
        if let Some((at, displays)) = cache.as_ref()
            && at.elapsed() < CACHE_LIFETIME
        {
            return Ok(displays.clone());
        }
        let at = Instant::now();
        let displays = self.list_displays()?;
        *cache = (!displays.is_empty()).then(|| (at, displays.clone()));
        Ok(displays)
    }

    /// Makes the next cached listing ask again.
    pub fn invalidate_displays(&self) {
        *lock(&self.0.cache) = None;
    }

    /// Creates a headless output, or resizes the one created before. `width`
    /// and `height` are in pixels. Zeros mean 1920x1080 at 60 Hz, scale 1.
    pub fn ensure_headless(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        scale: f32,
    ) -> Result<HeadlessOutput, Error> {
        let or = |value, default| if value == 0 { default } else { value };
        let mode = Mode {
            width: or(width, 1920),
            height: or(height, 1080),
            fps: or(fps, 60),
            scale: if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            },
        };
        let _changing = lock(&self.0.changes);
        self.invalidate_displays();
        let result = match &self.0.control {
            Control::Hyprland(hyprctl) => self.0.hypr_ensure(hyprctl, mode),
            Control::Sway(swaymsg) => self.0.sway_ensure(swaymsg, mode),
            Control::None => Err(Error::Unsupported(
                "headless displays need sway or Hyprland",
            )),
        };
        self.invalidate_displays();
        result.map(|(name, created)| HeadlessOutput { name, created })
    }

    /// Removes the headless output. `name` is its id, or empty or `virtual`.
    pub fn remove_headless(&self, name: &str) -> Result<(), Error> {
        let _changing = lock(&self.0.changes);
        self.invalidate_displays();
        let result = match &self.0.control {
            Control::Hyprland(hyprctl) => self.0.hypr_remove(hyprctl, name),
            Control::Sway(swaymsg) => self.0.sway_remove(swaymsg, name),
            Control::None => Err(Error::Unsupported(
                "headless displays need sway or Hyprland",
            )),
        };
        self.invalidate_displays();
        result
    }

    /// Turns powered-off displays back on, as far as the compositor allows.
    pub fn wake_displays(&self) {
        match &self.0.control {
            Control::Hyprland(hyprctl) => self.0.hypr_wake(hyprctl),
            Control::Sway(swaymsg) => {
                let _ = swaymsg.run(&["output", "*", "power", "on"]);
            }
            Control::None => {}
        }
    }

    /// Whether `name` is a headless output of ours.
    pub(crate) fn is_headless(&self, name: &str) -> bool {
        name == HYPRLAND_HEADLESS_NAME || lock(&self.0.owned_sway).as_deref() == Some(name)
    }

    /// Hides Hyprland's pointer until the guard is dropped. Hyprland draws it
    /// into captures of headless outputs even when asked not to. The setting
    /// is global: the pointer disappears from real monitors too.
    pub(crate) fn hide_cursor(&self) -> Option<CursorHide> {
        let Control::Hyprland(hyprctl) = &self.0.control else {
            return None;
        };
        let mut hides = lock(&self.0.cursor_hides);
        if *hides == 0 {
            self.0.hypr_set_cursor_invisible(hyprctl, true);
        }
        *hides += 1;
        Some(CursorHide(self.clone()))
    }
}

#[derive(Debug)]
pub(crate) struct CursorHide(Compositor);

impl Drop for CursorHide {
    fn drop(&mut self) {
        let inner = &self.0.0;
        let mut hides = lock(&inner.cursor_hides);
        *hides = hides.saturating_sub(1);
        if *hides == 0
            && let Control::Hyprland(hyprctl) = &inner.control
        {
            inner.hypr_set_cursor_invisible(hyprctl, false);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn int(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f as i64))
        .unwrap_or(0)
}

fn mark_primary(displays: &mut [Display]) {
    if !displays.iter().any(|d| d.primary)
        && let Some(first) = displays.first_mut()
    {
        first.primary = true;
    }
}

#[cfg(test)]
mod tests;
