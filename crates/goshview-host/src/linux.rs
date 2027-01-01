//! Sharing a Linux desktop.
//!
//! On a wlroots compositor (sway, Hyprland) the host captures and injects
//! through Wayland protocols. Elsewhere (KDE Plasma, GNOME), where
//! `wlr-screencopy` is missing, it goes through the desktop portal: see
//! [`goshview_portal`].

use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, OnceLock, PoisonError};

use goshview_audio::AudioCapture;
use goshview_audio::pipewire::PipeWireCapture;
use goshview_capture::wlr::WlrCapture;
use goshview_capture::{CaptureOptions, Compositor, Protocols};
use goshview_codec::{Backend as VideoBackend, Encoder};
use goshview_input::{Clipboard, Contents, WaylandInput};
use goshview_media::{BoxError, Codec, EncoderConfig, InputSink, ScreenCapture, VideoEncoder};
use goshview_portal::{Portal, PortalConfig, PortalInput};
use goshview_proto::api;
use goshview_rtc::VideoCodec;
use goshview_server::Error;
use goshview_server::backend::{ClipboardWrite, VirtualDisplaySize};

use crate::backend::Desktop;
use crate::fit::EncoderSizes;
use crate::pipeline::{CaptureRequest, Injector, Make, MakeCapture, Media};

const TEXT: &str = "text/plain;charset=utf-8";
/// How a clipboard names the files it holds.
const FILES: &str = "text/uri-list";

#[derive(Default)]
pub struct LinuxDesktop {
    compositor: OnceLock<Compositor>,
    clipboard: Mutex<Option<std::sync::Arc<Clipboard>>>,
    /// Use the portal whatever the compositor offers, configured like this.
    portal: Option<PortalConfig>,
    sharing: OnceLock<Sharing>,
}

/// Which way a desktop is to be shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Wlroots,
    Portal { wlr_input: bool },
}

/// The portal where the screen cannot be copied through wlroots, or where it is
/// `forced`. `None` while there is no compositor to ask.
fn choose(found: Option<Protocols>, forced: bool) -> Option<Backend> {
    let wlr_input = found.is_some_and(|p| p.virtual_pointer && p.virtual_keyboard);
    match found {
        _ if forced => Some(Backend::Portal { wlr_input }),
        None => None,
        Some(found) if found.screencopy => Some(Backend::Wlroots),
        Some(_) => Some(Backend::Portal { wlr_input }),
    }
}

/// How this desktop is captured and controlled.
#[derive(Clone)]
enum Sharing {
    Wlroots,
    Portal {
        portal: Portal,
        /// The compositor takes virtual pointers and keyboards all the same.
        wlr_input: bool,
    },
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

    /// A desktop captured through the portal, whatever protocols the
    /// compositor offers.
    pub fn with_portal(config: PortalConfig) -> Self {
        Self {
            portal: Some(config),
            ..Self::default()
        }
    }

    /// Decided when first needed, from what the compositor offers.
    fn sharing(&self) -> Sharing {
        if let Some(sharing) = self.sharing.get() {
            return sharing.clone();
        }
        let found = goshview_capture::protocols().ok();
        let Some(backend) = choose(found, self.portal.is_some()) else {
            // Ask again next time: the host may have started first.
            return Sharing::Wlroots;
        };
        self.sharing
            .get_or_init(|| match backend {
                Backend::Wlroots => Sharing::Wlroots,
                Backend::Portal { wlr_input } => {
                    let config = self.portal.clone().unwrap_or_else(|| PortalConfig {
                        token_dir: Some(goshview_server::settings::default_dir()),
                        ..PortalConfig::default()
                    });
                    Sharing::Portal {
                        portal: Portal::new(self.compositor().clone(), config),
                        wlr_input,
                    }
                }
            })
            .clone()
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

impl Injector for PortalInput {
    fn idle(&mut self) {
        PortalInput::idle(self);
    }

    fn set_display(&mut self, display_id: &str) {
        PortalInput::set_display(self, display_id);
    }
}

/// Input through the wlroots protocols, aimed at `display_id`.
fn wayland_input(display_id: String) -> Make<Box<dyn Injector>> {
    Box::new(move || {
        let input = WaylandInput::new(Some(&display_id))?;
        Ok(Box::new(Input(input)) as Box<dyn Injector>)
    })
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
        let found = match self.sharing() {
            // While sharing, only what is shared can be shown.
            Sharing::Portal { portal, .. } => portal.displays().map_err(BoxError::from),
            Sharing::Wlroots => self
                .compositor()
                .list_displays_cached()
                .map_err(BoxError::from),
        };
        match found {
            Ok(found) => found.into_iter().map(display).collect(),
            Err(error) => {
                eprintln!("goshview-host: cannot list displays: {error}");
                Vec::new()
            }
        }
    }

    fn media(&self, display_id: &str) -> Media {
        let output = display_id.to_owned();
        let options = |request: &CaptureRequest| CaptureOptions {
            display_id: request.display_id.clone(),
            max_fps: request.fps,
            show_cursor: request.show_cursor,
        };
        let (capture, input): (MakeCapture, Make<Box<dyn Injector>>) = match self.sharing() {
            Sharing::Wlroots => {
                let compositor = self.compositor().clone();
                let capture = Box::new(move |request: &CaptureRequest| {
                    let capture = WlrCapture::start(&compositor, &options(request))?;
                    Ok(Box::new(capture) as Box<dyn ScreenCapture>)
                });
                (capture, wayland_input(output))
            }
            Sharing::Portal { portal, wlr_input } => {
                let input = if wlr_input {
                    wayland_input(output)
                } else {
                    let portal = portal.clone();
                    Box::new(move || Ok(Box::new(portal.input(&output)) as Box<dyn Injector>))
                };
                let capture = Box::new(move |request: &CaptureRequest| {
                    let capture = portal.capture(&options(request))?;
                    Ok(Box::new(capture) as Box<dyn ScreenCapture>)
                });
                (capture, input)
            }
        };
        Media {
            capture,
            encoder: Box::new(|config: &EncoderConfig| {
                let encoder = Encoder::new(*config).map_err(BoxError::from)?;
                Ok(Box::new(encoder) as Box<dyn VideoEncoder>)
            }),
            audio: Some(Box::new(|| {
                Ok(Box::new(PipeWireCapture::start()?) as Box<dyn AudioCapture>)
            })),
            input: Some(input),
        }
    }

    fn encoder_free(&self, codec: VideoCodec) -> bool {
        // The viewer offers AVC alongside HEVC. Prefer an available AVC GPU
        // over a CPU HEVC encoder when the HEVC GPU is absent or occupied.
        if codec != VideoCodec::H265 {
            return true;
        }
        // A small one, started and let go: there is no other way to ask.
        let trial = EncoderConfig {
            codec: Codec::H265,
            width: 640,
            height: 360,
            fps: 30,
            bitrate_bps: 1_000_000,
            h264_profile_idc: 66,
            h264_profile_iop: 0,
            hdr: false,
        };
        let gpu = |codec| {
            Encoder::with_backends(EncoderConfig { codec, ..trial }, &[VideoBackend::Vaapi]).is_ok()
        };
        gpu(Codec::H265) || (!gpu(Codec::H264) && VideoBackend::SoftwareHevc.encodes(Codec::H265))
    }

    fn encoder_sizes(&self, codec: VideoCodec) -> Option<EncoderSizes> {
        let codec = match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        // Respect any bounds imposed by the available encoders.
        goshview_codec::sizes(codec).map(|sizes| EncoderSizes {
            min: sizes.min,
            max: sizes.max,
            max_pixels: sizes.max_pixels,
        })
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

    fn clipboard_paths(&self) -> Vec<std::path::PathBuf> {
        let Ok(clipboard) = self.clipboard() else {
            return Vec::new();
        };
        match clipboard.read(Some(FILES)) {
            Ok(Contents::Data { mime, data }) if mime == FILES => {
                crate::files::listed(&String::from_utf8_lossy(&data))
            }
            _ => Vec::new(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_portal_only_without_screen_copying() {
        let offers = |screencopy, virtual_pointer, virtual_keyboard| {
            Some(Protocols {
                screencopy,
                virtual_pointer,
                virtual_keyboard,
            })
        };
        let portal = |wlr_input| Some(Backend::Portal { wlr_input });
        // sway and Hyprland.
        assert_eq!(
            choose(offers(true, true, true), false),
            Some(Backend::Wlroots)
        );
        // KDE Plasma and GNOME.
        assert_eq!(choose(offers(false, false, false), false), portal(false));
        // Input stays with the compositor only if it takes both.
        assert_eq!(choose(offers(false, true, true), false), portal(true));
        assert_eq!(choose(offers(false, true, false), false), portal(false));
        assert_eq!(choose(None, false), None);
        assert_eq!(choose(None, true), portal(false));
        assert_eq!(choose(offers(true, true, true), true), portal(true));
    }
}
