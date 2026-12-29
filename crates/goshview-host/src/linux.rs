//! Sharing a Linux desktop on a wlroots compositor (sway, Hyprland).

use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, OnceLock, PoisonError};

use goshview_audio::AudioCapture;
use goshview_audio::pipewire::PipeWireCapture;
use goshview_capture::wlr::WlrCapture;
use goshview_capture::{CaptureOptions, Compositor};
use goshview_codec::Encoder;
use goshview_input::{Clipboard, Contents, WaylandInput};
use goshview_media::{BoxError, EncoderConfig, InputSink, ScreenCapture, VideoEncoder};
use goshview_proto::api;
use goshview_server::Error;
use goshview_server::backend::{ClipboardWrite, VirtualDisplaySize};

use crate::backend::Desktop;
use crate::pipeline::{CaptureRequest, Injector, Media};

const TEXT: &str = "text/plain;charset=utf-8";

#[derive(Default)]
pub struct LinuxDesktop {
    compositor: OnceLock<Compositor>,
    clipboard: Mutex<Option<std::sync::Arc<Clipboard>>>,
}

fn display(found: goshview_media::Display) -> api::Display {
    api::Display::from_pixels(
        &found.id,
        &found.name,
        found.width,
        found.height,
        found.scale,
        found.refresh_hz,
        found.primary,
        found.headless,
        false,
    )
}

impl LinuxDesktop {
    pub fn new() -> Self {
        Self::default()
    }

    fn compositor(&self) -> &Compositor {
        self.compositor.get_or_init(Compositor::from_env)
    }

    /// Connects on first use, so a host can start before the compositor does.
    fn clipboard(&self) -> Result<std::sync::Arc<Clipboard>, Error> {
        let mut held = self
            .clipboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(clipboard) = held.as_ref() {
            return Ok(clipboard.clone());
        }
        let clipboard = std::sync::Arc::new(Clipboard::new().map_err(|error| {
            Error::internal("The clipboard is unavailable.").with_detail(error.to_string())
        })?);
        *held = Some(clipboard.clone());
        Ok(clipboard)
    }
}

struct Input(WaylandInput);

impl InputSink for Input {
    fn pointer_move(&mut self, x: f64, y: f64) {
        self.0.pointer_move(x, y);
    }
    fn pointer_button(&mut self, button: u32, down: bool) {
        self.0.pointer_button(button, down);
    }
    fn scroll(&mut self, dx: f64, dy: f64) {
        self.0.scroll(dx, dy);
    }
    fn key(&mut self, code: &str, down: bool, modifiers: goshview_media::Modifiers) {
        self.0.key(code, down, modifiers);
    }
    fn text(&mut self, text: &str) {
        self.0.text(text);
    }
    fn magnify(
        &mut self,
        phase: goshview_media::GesturePhase,
        position: Option<(f64, f64)>,
        amount: f64,
    ) {
        self.0.magnify(phase, position, amount);
    }
    fn release_all(&mut self) {
        self.0.release_all();
    }
}

impl Injector for Input {
    fn idle(&mut self) {
        // Failures also show on the next event.
        let _ = self.0.sync();
    }

    fn set_display(&mut self, display_id: &str) {
        if let Err(error) = self.0.set_output(Some(display_id)) {
            eprintln!("goshview-host: input cannot follow the display: {error}");
        }
    }
}

impl Desktop for LinuxDesktop {
    fn status(&self) -> api::DesktopStatus {
        let probe = goshview_codec::probe();
        let mut codecs = Vec::new();
        if probe.hevc {
            codecs.push("H265".to_owned());
        }
        if probe.h264 {
            codecs.push("H264".to_owned());
        }
        let session = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        api::DesktopStatus {
            desktop_session_unavailable: !session,
            running_as_root: std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0),
            accessibility: true,
            stylus: false,
            codecs,
            launch_at_login: false,
            display_modes: false,
            virtual_displays: self.compositor().supports_virtual_display(),
            omarchy: None,
        }
    }

    fn displays(&self) -> Vec<api::Display> {
        match self.compositor().list_displays_cached() {
            Ok(found) => found.into_iter().map(display).collect(),
            Err(error) => {
                eprintln!("goshview-host: cannot list displays: {error}");
                Vec::new()
            }
        }
    }

    fn media(&self, display_id: &str) -> Media {
        let compositor = self.compositor().clone();
        let output = display_id.to_owned();
        Media {
            capture: Box::new(move |request: &CaptureRequest| {
                let options = CaptureOptions {
                    display_id: request.display_id.clone(),
                    max_fps: request.fps,
                    show_cursor: request.show_cursor,
                };
                let capture = WlrCapture::start(&compositor, &options)?;
                Ok(Box::new(capture) as Box<dyn ScreenCapture>)
            }),
            encoder: Box::new(|config: &EncoderConfig| {
                let encoder = Encoder::new(*config).map_err(BoxError::from)?;
                Ok(Box::new(encoder) as Box<dyn VideoEncoder>)
            }),
            audio: Some(Box::new(|| {
                Ok(Box::new(PipeWireCapture::start()?) as Box<dyn AudioCapture>)
            })),
            input: Some(Box::new(move || {
                let input = WaylandInput::new(Some(&output))?;
                Ok(Box::new(Input(input)) as Box<dyn Injector>)
            })),
        }
    }

    fn create_virtual_display(&self, size: VirtualDisplaySize) -> Result<api::Display, Error> {
        let failed = |detail: String| {
            Error::internal("Failed to create virtual display.").with_detail(detail)
        };
        let compositor = self.compositor();
        let made = compositor
            .ensure_headless(
                size.width,
                size.height,
                size.refresh_rate,
                size.scale as f32,
            )
            .map_err(|error| failed(error.to_string()))?;
        compositor
            .list_displays()
            .map_err(|error| failed(error.to_string()))?
            .into_iter()
            .find(|found| found.id == made.name)
            .map(display)
            .ok_or_else(|| failed(format!("{} is not listed", made.name)))
    }

    fn remove_virtual_display(&self, id: &str) -> Result<(), Error> {
        self.compositor().remove_headless(id).map_err(|error| {
            Error::internal("Failed to remove virtual display.").with_detail(error.to_string())
        })
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        match self.clipboard()?.read(Some(TEXT)) {
            Ok(Contents::Data { mime, data }) if mime.starts_with("text/") => {
                Ok(String::from_utf8_lossy(&data).into_owned())
            }
            Ok(_) => Ok(String::new()),
            Err(error) => {
                Err(Error::internal("Could not read the clipboard.").with_detail(error.to_string()))
            }
        }
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        let clipboard = self.clipboard()?;
        let written = match write {
            ClipboardWrite::Text(text) => clipboard.write(TEXT, text.into_bytes()),
            ClipboardWrite::Html { html, text } => clipboard.write_html(&html, &text),
            ClipboardWrite::Files { .. } => return Err(Error::not_supported()),
        };
        written.map_err(|error| {
            Error::internal("Could not write the clipboard.").with_detail(error.to_string())
        })?;
        Ok(api::ClipboardResponse::default())
    }
}
