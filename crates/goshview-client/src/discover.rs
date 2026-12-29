//! The machines on this computer's tailnet that run a host, found the way the
//! TailRemote app finds them: ask Tailscale who is online, then ask each.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use goshview_proto::api;
use serde::Deserialize;
use ureq::Agent;

use crate::host::{agent, decode};

/// How many machines are asked at once.
const AT_ONCE: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(2500);
const TIMEOUT: Duration = Duration::from_secs(4);
/// The longest answer read.
const LARGEST_ANSWER: u64 = 64 << 10;

/// A machine running a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    /// What [`Address::parse`](crate::Address::parse) takes.
    pub address: String,
    /// `linux`, `macOS` or `windows`, as Tailscale names them.
    pub os: String,
    /// The machine says this computer already has a session with it.
    pub viewing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Machines {
    /// Those running a host, by name.
    pub found: Vec<Machine>,
    /// How many online computers were asked.
    pub asked: usize,
}

/// Why there is no telling who is on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// There is no `tailscale` program.
    NotInstalled,
    /// It could not say who is online.
    NotRunning,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotInstalled => "Tailscale is not installed on this computer",
            Self::NotRunning => "Tailscale is not running",
        })
    }
}

impl std::error::Error for Unavailable {}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tailnet {
    #[serde(rename = "BackendState")]
    state: String,
    #[serde(rename = "Peer")]
    peers: Option<HashMap<String, Peer>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Peer {
    #[serde(rename = "HostName")]
    host_name: String,
    #[serde(rename = "DNSName")]
    dns: String,
    #[serde(rename = "OS")]
    os: String,
    #[serde(rename = "Online")]
    online: bool,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
}

impl Peer {
    /// Whether it is up, could run a host and can be reached by name, which its
    /// certificate needs.
    fn worth_asking(&self) -> bool {
        let desktop = ["", "linux", "macos", "windows"]
            .iter()
            .any(|os| self.os.eq_ignore_ascii_case(os));
        let exit_node = self.dns.ends_with(".mullvad.ts.net")
            || self
                .tags
                .iter()
                .flatten()
                .any(|tag| tag == "tag:mullvad-exit-node");
        let named = !self.dns.is_empty()
            && self
                .dns
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b));
        self.online && desktop && !exit_node && named
    }
}

/// Those of `tailscale status --json` worth asking.
fn worth_asking(status: &[u8]) -> Result<Vec<Peer>, Unavailable> {
    let tailnet: Tailnet = serde_json::from_slice(status).map_err(|_| Unavailable::NotRunning)?;
    if tailnet.state != "Running" {
        return Err(Unavailable::NotRunning);
    }
    Ok(tailnet
        .peers
        .unwrap_or_default()
        .into_values()
        .map(|mut peer| {
            peer.dns.truncate(peer.dns.trim_end_matches('.').len());
            peer
        })
        .filter(Peer::worth_asking)
        .collect())
}

/// The name the machine gives itself, unless it was renamed in Tailscale.
fn name(own: &str, host_name: &str, dns: &str) -> String {
    let label = dns.split('.').next().unwrap_or(dns);
    // Whether `name` is what Tailscale made the label from, perhaps with a
    // number added to tell it from another.
    let gave_label = |name: &str| {
        let mut plain = String::new();
        for c in name.chars().filter(|c| !"'’".contains(*c)) {
            if c.is_ascii_alphanumeric() {
                plain.push(c.to_ascii_lowercase());
            } else if !plain.ends_with('-') {
                plain.push('-');
            }
        }
        let plain = plain.trim_matches('-');
        !plain.is_empty()
            && label.strip_prefix(plain).is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .strip_prefix('-')
                        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            })
    };
    let usable = |name: &&str| !name.trim().is_empty() && !name.chars().any(char::is_control);
    match [own, host_name].into_iter().find(usable) {
        Some(chosen) if gave_label(chosen) || gave_label(host_name) => chosen.to_owned(),
        _ => label.to_owned(),
    }
}

/// What the host at `origin` says about itself, if there is one.
fn ask(agent: &Agent, origin: &str) -> Option<api::Device> {
    let mut response = agent.get(format!("{origin}/api/device")).call().ok()?;
    if response.status() != 200 {
        return None;
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(LARGEST_ANSWER)
        .read_to_vec()
        .ok()?;
    decode::<api::Device>(&body)
        .ok()
        .filter(|device| device.service == api::SERVICE_NAME)
}

/// Asks every peer, several at a time.
fn ask_all(peers: &[Peer], origin: impl Fn(&Peer) -> String + Sync) -> Vec<Machine> {
    let agent = agent(CONNECT_TIMEOUT, TIMEOUT);
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..peers.len().min(AT_ONCE) {
            scope.spawn(|| {
                while let Some(peer) = peers.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let origin = origin(peer);
                    if let Some(device) = ask(&agent, &origin) {
                        let machine = Machine {
                            name: name(&device.name, &peer.host_name, &peer.dns),
                            address: origin,
                            os: peer.os.clone(),
                            viewing: device.viewing,
                        };
                        found
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(machine);
                    }
                }
            });
        }
    });
    let mut found = found.into_inner().unwrap_or_else(PoisonError::into_inner);
    found.sort_by_cached_key(|m| (m.name.to_lowercase(), m.address.clone()));
    found
}

fn tailscale_status() -> Result<Output, Unavailable> {
    let mut places = vec!["tailscale"];
    if cfg!(target_os = "macos") {
        places.push("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    }
    if cfg!(windows) {
        places.push(r"C:\Program Files\Tailscale\tailscale.exe");
    }
    for place in places {
        let mut command = Command::new(place);
        command.args(["status", "--json"]);
        #[cfg(windows)]
        {
            // Without this a console window flashes up.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        }
        match command.output() {
            Ok(output) => return Ok(output),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(Unavailable::NotRunning),
        }
    }
    Err(Unavailable::NotInstalled)
}

/// Looks for hosts on the tailnet. Blocks for some seconds.
pub fn machines() -> Result<Machines, Unavailable> {
    let peers = worth_asking(&tailscale_status()?.stdout)?;
    let found = ask_all(&peers, |peer| {
        format!("https://{}:{}", peer.dns, api::DEFAULT_HTTPS_PORT)
    });
    Ok(Machines {
        found,
        asked: peers.len(),
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    const STATUS: &str = r#"{"BackendState":"Running","Peer":{
        "a":{"HostName":"Desk","DNSName":"desk.tail1.ts.net.","OS":"linux","Online":true},
        "b":{"HostName":"off","DNSName":"off.tail1.ts.net.","OS":"linux","Online":false},
        "c":{"HostName":"phone","DNSName":"phone.tail1.ts.net.","OS":"iOS","Online":true},
        "d":{"HostName":"vpn","DNSName":"se1.mullvad.ts.net.","OS":"linux","Online":true},
        "e":{"HostName":"tagged","DNSName":"x.tail1.ts.net.","OS":"linux","Online":true,
             "Tags":["tag:mullvad-exit-node"]},
        "f":{"HostName":"nameless","DNSName":"","OS":"windows","Online":true},
        "g":{"HostName":"Studio","DNSName":"studio.tail1.ts.net.","OS":"macOS","Online":true,
             "Tags":null}}}"#;

    #[test]
    fn only_computers_that_are_up_are_asked() {
        let mut dns: Vec<String> = worth_asking(STATUS.as_bytes())
            .unwrap()
            .into_iter()
            .map(|peer| peer.dns)
            .collect();
        dns.sort();
        assert_eq!(dns, ["desk.tail1.ts.net", "studio.tail1.ts.net"]);
        for stopped in [r#"{"BackendState":"Stopped"}"#, "not json", ""] {
            assert_eq!(
                worth_asking(stopped.as_bytes()).err(),
                Some(Unavailable::NotRunning)
            );
        }
    }

    #[test]
    fn a_name_the_machine_chose_is_kept_unless_tailscale_renamed_it() {
        for (own, host, dns, shown) in [
            (
                "Ann's MacBook Pro",
                "Anns-MacBook-Pro",
                "anns-macbook-pro.t.ts.net",
                "Ann's MacBook Pro",
            ),
            ("desk", "desk", "desk-1.t.ts.net", "desk"),
            ("", "Studio", "studio.t.ts.net", "Studio"),
            ("The Tower", "tower", "tower.t.ts.net", "The Tower"),
            ("DESKTOP-9F2", "DESKTOP-9F2", "gaming.t.ts.net", "gaming"),
        ] {
            assert_eq!(name(own, host, dns), shown);
        }
    }

    /// One HTTP server that answers for `desk` as a host and for the rest as
    /// something else.
    fn server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = [0u8; 2048];
                let read = stream.read(&mut request).unwrap_or(0);
                let body = if request[..read].starts_with(b"GET /desk.tail1.ts.net/api/device ") {
                    r#"{"service":"tailremote","name":"desk","viewing":true,"deviceId":null}"#
                } else {
                    r#"{"service":"something else"}"#
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    #[test]
    fn those_that_answer_as_a_host_are_listed() {
        let port = server();
        let peers = worth_asking(STATUS.as_bytes()).unwrap();
        let origin = |peer: &Peer| format!("http://127.0.0.1:{port}/{}", peer.dns);
        assert_eq!(
            ask_all(&peers, origin),
            [Machine {
                name: "desk".into(),
                address: format!("http://127.0.0.1:{port}/desk.tail1.ts.net"),
                os: "linux".into(),
                viewing: true,
            }]
        );
    }
}
