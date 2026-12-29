//! A viewer against the whole host: the signaling server, the backend and the
//! media pipeline over loopback, with a stand-in desktop and Tailscale.

mod common;

use common::host::Host;
use common::{World, media};
use goshview_host::backend::Desktop;
use goshview_host::pipeline::Media;
use goshview_proto::api;
use goshview_proto::input::HostMessage;
use goshview_rtc::session::ViewerEvent;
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
