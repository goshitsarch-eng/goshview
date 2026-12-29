//! The host capturing through the real xdg-desktop-portal and
//! xdg-desktop-portal-wlr, as it does on KDE Plasma and GNOME, on the headless
//! sway.
//!
//! Only run it under `tools/headless.sh`; it changes what is on the screen.

#![cfg(target_os = "linux")]

mod common;
#[path = "../../goshview-portal/tests/portals/mod.rs"]
mod portals;

use std::thread;
use std::time::{Duration, Instant};

use common::host::Host;
use common::{Viewer, WAIT, World};
use goshview_codec::decode::Decoder;
use goshview_host::linux::LinuxDesktop;
use goshview_portal::PortalConfig;
use goshview_proto::input::ViewerMessage;
use goshview_rtc::session::ViewerEvent;
use portals::{Portals, Wallpaper, require_headless, runtime};

const OUTPUT: &str = "HEADLESS-1";

/// Reads pictures until one is 1280x720 and this colour, as blue, green, red,
/// a quarter of the way in: the middle may have a pointer on it.
fn until(viewer: &Viewer, decoder: &mut Decoder, wanted: [u8; 3]) {
    let end = Instant::now() + WAIT;
    let mut shown = None;
    while Instant::now() < end {
        // A still screen sends nothing more, so ask.
        viewer.send(ViewerMessage::RequestKeyframe);
        let unit = viewer.wait("video", |event| match event {
            ViewerEvent::Video(unit) => Some(unit.clone()),
            _ => None,
        });
        // The stream is High profile, which the decoder delivers one behind.
        let Some(picture) = decoder.decode(&unit.data).expect("a sound stream") else {
            continue;
        };
        let mut bgra = Vec::new();
        picture.to_bgra(&mut bgra);
        let (width, height) = (picture.width(), picture.height());
        let at = (height / 4 * width + width / 4) * 4;
        let colour = [bgra[at], bgra[at + 1], bgra[at + 2]];
        if (width, height) == (1280, 720)
            && colour.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 10)
        {
            return;
        }
        shown = Some((width, height, colour));
        thread::sleep(Duration::from_millis(100));
    }
    panic!("no picture of {wanted:?}; last was {shown:?}");
}

#[test]
#[ignore = "needs tools/headless.sh and xdg-desktop-portal-wlr"]
fn a_viewer_sees_a_desktop_captured_through_the_portal() {
    require_headless();
    let mut wallpaper = Wallpaper::default();
    wallpaper.show(OUTPUT, [0xc8, 0x78, 0x28]);
    let _portals = Portals::start(OUTPUT);
    let config = PortalConfig {
        token_dir: Some(runtime().join("goshview-host-tokens")),
        ..PortalConfig::default()
    };
    let host = Host::start(
        "portal",
        World::default(),
        LinuxDesktop::with_portal(config),
    );

    let (status, displays) = host.request("GET", "/api/displays", None);
    assert_eq!(status, 200, "{displays}");
    assert!(displays.to_string().contains(OUTPUT), "{displays}");

    let (id, viewer) = host.view("first", OUTPUT);
    viewer.wait("input channel", |event| {
        matches!(event, ViewerEvent::DataChannelOpen(label) if label == "input").then_some(())
    });
    let mut decoder = Decoder::new().unwrap();
    until(&viewer, &mut decoder, [0x28, 0x78, 0xc8]);
    wallpaper.show(OUTPUT, [0x10, 0xa0, 0x40]);
    until(&viewer, &mut decoder, [0x40, 0xa0, 0x10]);

    let (status, stats) = host.request("GET", &format!("/api/sessions/{id}/stats"), None);
    assert_eq!(status, 200, "{stats}");
    assert_eq!(stats["error"], "", "{stats}");

    let (status, reply) = host.request("DELETE", &format!("/api/sessions/{id}"), None);
    assert_eq!(status, 200, "{reply}");
    viewer.wait_for_disconnect();
}
