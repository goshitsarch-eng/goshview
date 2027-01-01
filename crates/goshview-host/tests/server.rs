//! A viewer against the whole host: the signaling server, the backend and the
//! media pipeline over loopback, with a stand-in desktop and Tailscale.

mod common;

use common::host::Host;
use common::sound::{Listener, assert_tones};
use common::{World, media};
use goshview_host::backend::Desktop;
use goshview_host::pipeline::Media;
use goshview_proto::api;
use goshview_proto::input::{HostMessage, INPUT_CHANNEL};
use goshview_rtc::session::{ViewerConfig, ViewerEvent};
use serde_json::json;

struct FakeDesktop(World);

impl Desktop for FakeDesktop {
    fn status(&self) -> api::DesktopStatus {
        api::DesktopStatus {
            accessibility: true,
            codecs: vec!["H264".into()],
            ..Default::default()
        }
    }

    fn displays(&self) -> Vec<api::Display> {
        ["FAKE-1", "FAKE-2"]
            .into_iter()
            .map(|id| {
                api::Display::from_pixels(id, id, 1920, 1080, 1.0, 60, id == "FAKE-1", false, false)
            })
            .collect()
    }

    fn media(&self, _display_id: &str) -> Media {
        media(&self.0)
    }
}

#[test]
fn a_viewer_connects_through_the_signaling_server() {
    let world = World::default();
    let host = Host::start("connect", world.clone(), FakeDesktop(world));
    let (id, viewer) = host.view("first", "FAKE-1");
    viewer.video(true);
    // Video can arrive before the reliable input channel finishes opening.
    viewer.wait("input channel", |event| {
        matches!(event, ViewerEvent::DataChannelOpen(label) if label == INPUT_CHANNEL).then_some(())
    });
    viewer.key("KeyA");

    let path = |action: &str| format!("/api/sessions/{id}{action}");
    let (status, stats) = host.request("GET", &path("/stats"), None);
    assert_eq!(status, 200, "{stats}");
    assert_eq!(stats["encoderImplementation"], "fake");
    assert_eq!(
        (&stats["frameWidth"], &stats["frameHeight"]),
        (&json!(1920), &json!(1080))
    );
    assert!(stats["framesEncoded"].as_u64() >= Some(1), "{stats}");

    let update = json!({"fps": 30, "updateMaxSize": true, "maxWidth": 640, "maxHeight": 640});
    let (status, reply) = host.request("POST", &path("/stream"), Some(update));
    assert_eq!(status, 200, "{reply}");
    viewer.world.wait_for("max fps 30");
    viewer.world.wait_for("encoder 640x360");

    let switch = json!({"displayId": "FAKE-2"});
    let (status, reply) = host.request("POST", &path("/display"), Some(switch));
    assert_eq!(status, 200, "{reply}");
    viewer.world.wait_for("capture FAKE-2");

    // A second viewer takes over, and the first is told why it was cut off.
    let (_, second) = host.view("second", "FAKE-1");
    viewer.message(&HostMessage::SessionReplaced);
    viewer.wait_for_disconnect();
    second.video(true);
    let (status, _) = host.request("GET", &path("/stats"), None);
    assert_eq!(status, 404);

    drop(host);
    second.wait("disconnect", |event| {
        matches!(event, ViewerEvent::Disconnected).then_some(())
    });
}

#[test]
fn a_viewer_hears_the_host_from_the_offer_or_later() {
    let world = World::default();
    let host = Host::start("audio", world.clone(), FakeDesktop(world.clone()));
    let (_, viewer) = host.view_with("first", "FAKE-1", &ViewerConfig::default(), true);
    viewer.video(true);
    assert_tones(&mut Listener::new(), &viewer);

    let silent = ViewerConfig {
        audio: false,
        ..ViewerConfig::default()
    };
    let (id, viewer) = host.view_with("second", "FAKE-1", &silent, false);
    viewer.video(true);
    // The first session's capture ended with it.
    world.wait_for("audio stop");
    let path = format!("/api/sessions/{id}/audio");
    let (status, reply) = host.request("POST", &path, Some(json!({"sdp": "v=0"})));
    assert_eq!(status, 400, "{reply}");
    assert_eq!(reply["error"], "Audio renegotiation failed");

    let offer = viewer.offer_audio();
    let (status, reply) = host.request("POST", &path, Some(json!({"sdp": offer})));
    assert_eq!(status, 200, "{reply}");
    viewer.answer(reply["sdp"].as_str().unwrap());
    assert_tones(&mut Listener::new(), &viewer);
}
