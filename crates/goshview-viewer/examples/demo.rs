//! The window against invented computers, for screenshots and for working on
//! the interface without a network. It asks nothing of this computer's host,
//! Tailscale or systemd, and keeps its settings in a folder of its own.
//!
//! ```sh
//! cargo run -p goshview-viewer --example demo -- [--dir FOLDER] [ADDRESS]
//! ```
//!
//! The computer called `reading-room` asks for a password, and `media-shelf`
//! starts a session in which no picture ever arrives. The others refuse: there
//! is nobody at the other end.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use goshview_client::Host;
use goshview_client::discover::{Machine, Machines, Unavailable};
use goshview_proto::api;
use goshview_viewer::config::{Config, Recent};
use goshview_viewer::connect::{Connected, Dial, Failure};
use goshview_viewer::sound::Sound;
use goshview_viewer::system::{Snapshot, System};
use goshview_viewer::video::Video;

/// Addresses kept for documentation, which belong to nobody.
const LOCAL: &str = "192.0.2.15";

struct Demo;

fn address(name: &str) -> String {
    format!("https://{name}.example.ts.net:7443")
}

fn machine(name: &str, os: &str, viewing: bool) -> Machine {
    Machine {
        name: name.into(),
        address: address(name),
        os: os.into(),
        viewing,
    }
}

fn peer(name: &str, latency: u32, path: Option<&str>) -> api::Peer {
    api::Peer {
        id: name.into(),
        name: name.into(),
        url: address(name),
        available: true,
        latency_ms: Some(latency),
        network_path: path.map(str::to_owned),
        ..Default::default()
    }
}

/// `seconds` since 1970 as Tailscale writes a time.
fn written(seconds: u64) -> String {
    let (days, time) = ((seconds / 86400) as i64 + 719_468, seconds % 86400);
    let (era, of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = year + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (time / 3600, time / 60 % 60, time % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

impl System for Demo {
    fn machines(&self) -> Result<Machines, Unavailable> {
        Ok(Machines {
            found: vec![
                machine("workshop", "linux", true),
                machine("reading-room", "windows", false),
                machine("media-shelf", "linux", false),
            ],
            asked: 4,
        })
    }

    fn around(&self) -> Vec<api::Peer> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        vec![
            peer("workshop", 4, None),
            peer("reading-room", 38, Some("relay:fra")),
            peer("media-shelf", 7, None),
            api::Peer {
                id: "attic".into(),
                name: "attic-server".into(),
                can_wake: true,
                last_seen: Some(written(now.saturating_sub(3 * 3600))),
                ..Default::default()
            },
        ]
    }

    fn snapshot(&self) -> Snapshot {
        let token = "demonstration-token";
        Snapshot {
            host: Ok(api::Status {
                name: "studio".into(),
                url: "https://studio.example.ts.net:7443".into(),
                displays: vec![api::Display::default()],
                direct: Some(api::DirectStatus {
                    enabled: true,
                    port: 7444,
                    token: token.into(),
                    open: false,
                    error: None,
                }),
                sessions: vec![api::SessionSummary {
                    client_name: Some("workshop".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            service: true,
            at_login: true,
            password: Ok(true),
            direct_urls: vec![format!("http://{LOCAL}:7444/t/{token}")],
        }
    }

    fn start_sharing(&self) -> Result<(), String> {
        Ok(())
    }

    fn stop_sharing(&self) -> Result<(), String> {
        Ok(())
    }

    fn set_at_login(&self, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_direct(&self, _: api::DirectRequest) -> Result<(), String> {
        Ok(())
    }

    fn set_password(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn clear_password(&self) -> Result<(), String> {
        Ok(())
    }

    fn login(&self, _origin: &str) -> Result<Option<String>, String> {
        Ok(Some("Demonstration-1".into()))
    }

    fn keep_login(&self, _origin: &str, _password: &str) -> Result<(), String> {
        Ok(())
    }

    fn forget_login(&self, _origin: &str) -> Result<(), String> {
        Ok(())
    }

    fn wake(&self, _: &str) -> Result<String, String> {
        Ok("workshop".into())
    }

    fn dial(&self, request: Dial) -> Result<Box<Connected>, Failure> {
        if request.address.host.starts_with("reading-room") {
            return Err(Failure {
                message: "This host asks for a password".into(),
                needs_password: true,
                ..Failure::default()
            });
        }
        let nobody = || Failure {
            message: "This is a demonstration: there is no computer at the other end.".into(),
            ..Failure::default()
        };
        // Two of them, so that there is something to have tabs of.
        let name = request.address.host.split('.').next().unwrap_or_default();
        if !["media-shelf", "workshop"].contains(&name) {
            return Err(nobody());
        }
        let name = name.to_owned();
        let display = |id: &str, name: &str, primary| api::Display {
            id: id.into(),
            name: name.into(),
            primary,
            ..Default::default()
        };
        Ok(Box::new(Connected {
            host: Arc::new(Host::new(request.address)),
            call: None,
            video: Video::start(request.mode, |_| {}).map_err(|_| nobody())?,
            sound: Sound::default(),
            has_audio: true,
            name,
            displays: vec![display("1", "Left", true), display("2", "Right", false)],
            display_id: "1".into(),
        }))
    }

    fn raw_keys(&self) -> bool {
        false
    }
}

fn main() {
    let mut folder = None;
    let mut start = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--dir" {
            folder = arguments.next().map(PathBuf::from);
        } else {
            start = Some(argument);
        }
    }
    let folder = folder.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("goshview-demo-{}", std::process::id()))
    });
    let config_path = folder.join("viewer.json");
    let mut config = Config::load(Some(&config_path));
    if config.recent.is_empty() {
        for name in ["workshop", "media-shelf"] {
            config.remember(Recent {
                address: address(name),
                token: None,
            });
        }
        if let Err(error) = config.save(&config_path) {
            eprintln!("demo: cannot write {}: {error}", config_path.display());
        }
    }
    goshview_viewer::run(Arc::new(Demo), Some(config_path), start);
}
