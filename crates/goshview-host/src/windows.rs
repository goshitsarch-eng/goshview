//! Sharing a Windows desktop.

use std::path::PathBuf;

use goshview_audio::AudioCapture;
use goshview_audio::wasapi::WasapiCapture;
use goshview_capture::CaptureOptions;
use goshview_capture::windows::{WindowsCapture, ensure_dpi_aware, list_displays};
use goshview_codec::{Backend as VideoBackend, Encoder};
use goshview_input::windows::{WindowsClipboard, WindowsInput};
use goshview_media::{BoxError, Codec, EncoderConfig, InputSink, ScreenCapture, VideoEncoder};
use goshview_proto::api;
use goshview_rtc::VideoCodec;
use goshview_server::Error;
use goshview_server::backend::ClipboardWrite;
use goshview_server::service::Service;

use crate::backend::Desktop;
use crate::fit::EncoderSizes;
use crate::pipeline::{CaptureRequest, Injector, Media};

#[derive(Default)]
pub struct WindowsDesktop {
    clipboard: WindowsClipboard,
}

impl WindowsDesktop {
    pub fn new() -> Self {
        ensure_dpi_aware();
        Self::default()
    }
}

struct WinInjector(WindowsInput);

impl InputSink for WinInjector {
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

impl Injector for WinInjector {
    fn set_display(&mut self, display_id: &str) {
        self.0.set_display(display_id);
    }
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

impl Desktop for WindowsDesktop {
    fn status(&self) -> api::DesktopStatus {
        let probe = goshview_codec::probe();
        let mut codecs = Vec::new();
        if probe.hevc {
            codecs.push("H265".to_owned());
        }
        if probe.h264 {
            codecs.push("H264".to_owned());
        }
        api::DesktopStatus {
            desktop_session_unavailable: false,
            running_as_root: false,
            accessibility: true,
            stylus: false,
            codecs,
            launch_at_login: Service::system().starts_at_login(),
            display_modes: false,
            virtual_displays: false,
            omarchy: None,
        }
    }

    fn displays(&self) -> Vec<api::Display> {
        match list_displays() {
            Ok(found) => found.into_iter().map(display).collect(),
            Err(error) => {
                eprintln!("goshview-host: cannot list displays: {error}");
                Vec::new()
            }
        }
    }

    fn media(&self, display_id: &str) -> Media {
        let output = display_id.to_owned();
        Media {
            capture: Box::new(|request: &CaptureRequest| {
                let options = CaptureOptions {
                    display_id: request.display_id.clone(),
                    max_fps: request.fps,
                    show_cursor: request.show_cursor,
                };
                Ok(Box::new(WindowsCapture::start(&options)?) as Box<dyn ScreenCapture>)
            }),
            encoder: Box::new(|config: &EncoderConfig| {
                let encoder = Encoder::new(*config).map_err(BoxError::from)?;
                Ok(Box::new(encoder) as Box<dyn VideoEncoder>)
            }),
            audio: Some(Box::new(|| {
                Ok(Box::new(WasapiCapture::start()?) as Box<dyn AudioCapture>)
            })),
            input: Some(Box::new(move || {
                Ok(Box::new(WinInjector(WindowsInput::new(Some(&output)))) as Box<dyn Injector>)
            })),
        }
    }

    fn encoder_free(&self, codec: VideoCodec) -> bool {
        if codec != VideoCodec::H265 {
            return true;
        }
        // Prefer hardware HEVC over software HEVC when hardware H.264 is available.
        VideoBackend::MediaFoundation.encodes(Codec::H265)
            || (!VideoBackend::MediaFoundation.encodes(Codec::H264)
                && VideoBackend::SoftwareHevc.encodes(Codec::H265))
    }

    fn encoder_sizes(&self, codec: VideoCodec) -> Option<EncoderSizes> {
        let codec = match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        goshview_codec::sizes(codec).map(|sizes| EncoderSizes {
            min: sizes.min,
            max: sizes.max,
            max_pixels: sizes.max_pixels,
        })
    }

    fn clipboard_text(&self) -> Result<String, Error> {
        self.clipboard
            .read_text()
            .map_err(|detail| Error::internal("Could not read the clipboard.").with_detail(detail))
    }

    fn clipboard_paths(&self) -> Vec<PathBuf> {
        self.clipboard.read_paths()
    }

    fn set_clipboard(&self, write: ClipboardWrite) -> Result<api::ClipboardResponse, Error> {
        let result = match write {
            ClipboardWrite::Text(text) => self.clipboard.write_text(&text),
            ClipboardWrite::Html { html, text } => self.clipboard.write_html(&html, &text),
            ClipboardWrite::Files { .. } => return Err(Error::not_supported()),
        };
        result.map_err(|detail| {
            Error::internal("Could not write the clipboard.").with_detail(detail)
        })?;
        Ok(api::ClipboardResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reports_available_video_codecs() {
        let desktop = WindowsDesktop::new();
        let status = desktop.status();
        assert!(status.accessibility);
        assert!(status.codecs.iter().any(|c| c == "H264"));
        assert!(status.codecs.iter().any(|c| c == "H265"));
    }
}
