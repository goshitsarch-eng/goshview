//! The window of goshview, as a library: the program in `main.rs` runs it
//! against this computer, and the tests and the demonstration run it against a
//! stand-in.
#![deny(unsafe_code)]

pub mod app;
mod computers;
pub mod config;
pub mod connect;
mod files;
mod input;
mod keyboard;
mod login;
mod pace;
pub mod preferences;
mod row;
mod session;
mod settings;
mod share;
pub mod sound;
pub mod system;
#[cfg(test)]
mod tests;
pub mod video;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use goshui::kit::{
    App, AppContext as _, Bounds, TaskExt as _, WindowBounds, WindowOptions, px, size,
};
use goshui::platform::Store;
use goshui::shell::title_bar_window;

use crate::app::{Goshview, NAME, Setup};
use crate::preferences::Preferences;
use crate::system::System;

/// Opens the window and returns once it is closed.
///
/// `config_path` is where hosts are remembered; the window's own settings are
/// kept beside it. `start` is an address to connect to at once.
pub fn run(system: Arc<dyn System>, config_path: Option<PathBuf>, start: Option<String>) {
    goshui::application().run(move |cx: &mut App| {
        goshui::init(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let store = config_path.as_deref().and_then(Path::parent).map(Store::at);
        let preferences = Preferences::load(store.as_ref());
        let place = preferences.window;
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1100.), px(700.)),
                cx,
            ))),
            window_min_size: Some(size(px(360.), px(320.))),
            app_id: Some("goshview".into()),
            icon: window_icon(),
            ..title_bar_window(NAME)
        };
        if let Some(place) = place {
            options = place.apply(options, cx);
        }
        let setup = Setup {
            system,
            config_path,
            store,
            preferences,
            start,
        };
        goshui::kit::open_window(options, cx, move |window, cx| {
            if let Some(place) = place {
                place.opened(window, cx);
            }
            cx.new(|cx| Goshview::new(setup, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

/// The window's icon under X11. Wayland takes it from the desktop entry named
/// after `app_id`, Windows from the program and macOS from the bundle.
fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let png = include_bytes!("../../../packaging/icon/png/256.png");
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png);
    image.ok().map(|image| Arc::new(image.into_rgba8()))
}
