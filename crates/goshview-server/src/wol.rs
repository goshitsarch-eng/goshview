//! Wake-on-LAN, as TailRemote does it. A host notes the network cards of the
//! hosts it sees. One that has since gone to sleep is woken with a magic packet
//! from here if it is on a local network of ours, and otherwise by asking a
//! host that is on its network to send it.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::Duration;

use goshview_proto::api::{self, LanInterface, WakeRequest, WakeResponse, WakeablePeer};
use serde::{Deserialize, Serialize};

use crate::backend::Error;
use crate::peers::{self, PeerRequest, PeerTransport};
use crate::settings::Settings;
use crate::tailscale::{Node, Tailscale};

const PORT: u16 = 9;
const RELAY_TIMEOUT: Duration = Duration::from_secs(5);
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MOST_INTERFACES: usize = 16;
/// Hosts whose network cards are remembered.
pub(crate) const MOST_REMEMBERED: usize = 128;

const BAD_MAC: &str = "Invalid MAC address. Expected XX:XX:XX:XX:XX:XX.";

/// This computer's local networks.
pub trait Lan: Send + Sync {
    fn interfaces(&self) -> Vec<LanInterface>;
    /// Sends `packet` to UDP port 9 of each of `to`. An error if none took it.
    fn broadcast(&self, packet: &[u8], to: &[Ipv4Addr]) -> io::Result<()>;
}

/// The real ones.
pub struct SystemLan;

impl Lan for SystemLan {
    fn interfaces(&self) -> Vec<LanInterface> {
        let mut found: Vec<((u8, u8), LanInterface)> = Vec::new();
        for interface in if_addrs::get_if_addrs().unwrap_or_default() {
            let if_addrs::IfAddr::V4(address) = &interface.addr else {
                continue;
            };
            if interface.is_loopback()
                || interface.is_p2p()
                || !interface.is_oper_up()
                || is_virtual(&interface.name)
                || !is_local_network(address.ip)
            {
                continue;
            }
            let Some(mac) = interface.mac_addr().filter(|mac| !mac.is_zero()) else {
                continue;
            };
            let mask = u32::from(address.netmask);
            let network = u32::from(address.ip) & mask;
            let entry = LanInterface {
                mac: format_mac(mac.octets()),
                ip: address.ip.to_string(),
                broadcast: Ipv4Addr::from(network | !mask).to_string(),
                subnet: format!("{}/{}", Ipv4Addr::from(network), mask.count_ones()),
            };
            // Wired and wireless before others, private addresses first.
            let wired = ["en", "eth", "wl"]
                .iter()
                .any(|kind| interface.name.starts_with(kind));
            let rank = (u8::from(!wired), u8::from(!address.ip.is_private()));
            if !found.iter().any(|(_, other)| *other == entry) {
                found.push((rank, entry));
            }
        }
        found.sort_by_key(|(rank, _)| *rank);
        found.truncate(MOST_INTERFACES);
        found.into_iter().map(|(_, entry)| entry).collect()
    }

    fn broadcast(&self, packet: &[u8], to: &[Ipv4Addr]) -> io::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        let mut failure = io::Error::other("nowhere to send");
        let mut sent = false;
        for address in to {
            match socket.send_to(packet, (*address, PORT)) {
                Ok(_) => sent = true,
                Err(error) => failure = error,
            }
        }
        if sent { Ok(()) } else { Err(failure) }
    }
}

/// Tunnels, bridges and containers, which wake nothing.
fn is_virtual(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "lo",
        "tailscale",
        "utun",
        "wg",
        "zt",
        "tun",
        "tap",
        "docker",
        "br-",
        "veth",
        "virbr",
        "podman",
        "cni",
        "flannel",
        "cali",
        "cilium",
        "kube",
        "bridge",
        "dummy",
        "sit",
        "ip6tnl",
        "gre",
        "ppp",
        "vethernet",
        "loopback",
        "wsl",
        "vmware",
        "virtualbox",
        "hyper-v",
        "isatap",
        "teredo",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        || lower.contains("tailscale")
        || lower.contains("vethernet")
}

/// Not loopback, link local, Tailscale's range or a benchmarking one.
fn is_local_network(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    !(a == 0
        || address.is_loopback()
        || address.is_link_local()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && (b == 18 || b == 19)))
}

fn format_mac(octets: [u8; 6]) -> String {
    octets.map(|byte| format!("{byte:02x}")).join(":")
}

/// Six octets, written with `:`, `-` or nothing between them.
pub(crate) fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let text = text.trim();
    let digits: Vec<u8> = match text.len() {
        12 => text.bytes().collect(),
        17 => {
            let separator = text.as_bytes()[2];
            if !matches!(separator, b':' | b'-')
                || !text.bytes().skip(2).step_by(3).all(|b| b == separator)
            {
                return None;
            }
            text.split(char::from(separator))
                .filter(|pair| pair.len() == 2)
                .flat_map(str::bytes)
                .collect()
        }
        _ => return None,
    };
    if digits.len() != 12 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut octets = [0; 6];
    for (octet, pair) in octets.iter_mut().zip(digits.chunks(2)) {
        *octet = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(octets)
}

/// Six bytes of ones, then the address sixteen times.
fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for copy in packet[6..].chunks_mut(6) {
        copy.copy_from_slice(&mac);
    }
    packet
}

/// Sends the magic packet for `mac` from here: to `broadcast`, if that is one
/// of ours, or else to every local network. Returns the address as written.
pub(crate) fn send(lan: &dyn Lan, mac: &str, broadcast: Option<&str>) -> Result<String, Error> {
    let octets = parse_mac(mac).ok_or_else(|| Error::bad_request(BAD_MAC))?;
    let local: Vec<Ipv4Addr> = lan
        .interfaces()
        .iter()
        .filter_map(|interface| interface.broadcast.parse().ok())
        .collect();
    let mut to = match broadcast {
        // Nowhere else: this must not send packets wherever someone says.
        Some(text) => vec![
            text.parse()
                .ok()
                .filter(|to| *to == Ipv4Addr::BROADCAST || local.contains(to))
                .ok_or_else(|| {
                    Error::bad_request(
                        "Broadcast address must match a local LAN broadcast address or \
                         255.255.255.255.",
                    )
                })?,
        ],
        None => local,
    };
    if !to.contains(&Ipv4Addr::BROADCAST) {
        to.push(Ipv4Addr::BROADCAST);
    }
    lan.broadcast(&magic_packet(octets), &to)
        .map_err(|error| Error::internal(format!("Could not send Wake-on-LAN packet: {error}")))?;
    Ok(format_mac(octets))
}

/// What waking a host needs.
pub(crate) struct Waker<'a> {
    pub settings: &'a Settings,
    pub lan: &'a dyn Lan,
    pub tailscale: &'a dyn Tailscale,
    pub transport: &'a dyn PeerTransport,
    /// This computer's name.
    pub name: String,
}

impl Waker<'_> {
    /// Does what `request` asks. `local`: it comes from a program on this
    /// computer, which may name a remembered host. Others give a card.
    pub fn wake(&self, request: &WakeRequest, local: bool) -> Result<WakeResponse, Error> {
        let given = |field: &Option<String>| field.clone().filter(|text| !text.is_empty());
        let broadcast = given(&request.broadcast);
        let Some(query) = given(&request.peer).filter(|_| local) else {
            let mac = given(&request.mac).ok_or_else(|| Error::bad_request(BAD_MAC))?;
            return self.send_here(&mac, broadcast.as_deref());
        };
        let remembered = self.settings.remembered();
        let Some(host) = find(&remembered, &query) else {
            // A card nothing is known of can still be on one of our networks.
            if parse_mac(&query).is_none() {
                return Err(Error::not_found(format!(
                    "No cached MAC address found for '{query}'."
                )));
            }
            return self.send_here(&query, broadcast.as_deref());
        };
        let only = parse_mac(&query).map(format_mac);
        let cards: Vec<&LanInterface> = host
            .lan
            .iter()
            .filter(|card| only.as_ref().is_none_or(|mac| card.mac == *mac))
            .collect();
        self.cards(&cards, broadcast.as_deref())
    }

    fn send_here(&self, mac: &str, broadcast: Option<&str>) -> Result<WakeResponse, Error> {
        Ok(WakeResponse {
            ok: true,
            mac: send(self.lan, mac, broadcast)?,
            via: self.name.clone(),
            relayed: false,
        })
    }

    /// Wakes by every card of a host, each from where its network is.
    fn cards(
        &self,
        cards: &[&LanInterface],
        broadcast: Option<&str>,
    ) -> Result<WakeResponse, Error> {
        let local = self.lan.interfaces();
        let mut relays = None;
        let mut woken = None;
        let (mut here, mut there) = (None, None);
        for card in cards {
            let unplaced = card.ip.is_empty() && card.subnet.is_empty();
            let ours = same_network(&local, card);
            if unplaced || ours.is_some() {
                let to = broadcast.or(ours.map(|ours| ours.broadcast.as_str()));
                match self.send_here(&card.mac, to) {
                    Ok(response) => drop(woken.get_or_insert(response)),
                    Err(error) => drop(here.get_or_insert(error)),
                }
                continue;
            }
            let relays = relays.get_or_insert_with(|| self.relays());
            for (dns, name, lan) in relays.iter() {
                if same_network(lan, card).is_none() {
                    continue;
                }
                match self.relay(dns, &card.mac, broadcast) {
                    Ok(via) => {
                        woken.get_or_insert(WakeResponse {
                            ok: true,
                            mac: card.mac.clone(),
                            via: via.unwrap_or_else(|| name.clone()),
                            relayed: true,
                        });
                        break;
                    }
                    Err(error) => there = Some(error),
                }
            }
        }
        woken.ok_or_else(|| {
            here.or(there).unwrap_or_else(|| {
                let networks: Vec<&str> = cards.iter().map(|card| card.subnet.as_str()).collect();
                Error::conflict(format!(
                    "Not on {} and no online TailRemote peer on that LAN is available to relay \
                     Wake-on-LAN.",
                    networks.join(", ")
                ))
            })
        })
    }

    /// The hosts that are up, with the networks they are on.
    fn relays(&self) -> Vec<(String, String, Vec<LanInterface>)> {
        let nodes = self.tailscale.status().peers;
        peers::sweep(&nodes, self.transport, &Default::default())
            .into_iter()
            .filter_map(|(peer, host)| Some((peer.dns, peer.name, host?.lan)))
            .collect()
    }

    /// Has the host at `dns` send the packet. Returns what it calls itself.
    fn relay(
        &self,
        dns: &str,
        mac: &str,
        broadcast: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let unreachable = || Error::new(502, "Relay peer did not respond.");
        let origin = peers::origin(dns).ok_or_else(unreachable)?;
        let request = WakeRequest {
            peer: None,
            mac: Some(mac.to_owned()),
            broadcast: broadcast.map(str::to_owned),
        };
        let answer = self
            .transport
            .request(&PeerRequest {
                url: format!("{origin}/api/wake"),
                post: true,
                origin: Some(origin),
                body: serde_json::to_vec(&request).map_err(|_| unreachable())?,
                timeout: RELAY_TIMEOUT,
                connect_timeout: RELAY_CONNECT_TIMEOUT,
            })
            .ok_or_else(unreachable)?;
        if answer.status != 200 {
            let said = serde_json::from_slice::<api::ErrorBody>(&answer.body).ok();
            return Err(Error::new(
                502,
                said.map_or_else(
                    || format!("Relay peer returned HTTP {}.", answer.status),
                    |body| body.error,
                ),
            ));
        }
        let response: WakeResponse = serde_json::from_slice(&answer.body).unwrap_or_default();
        Ok(Some(response.via).filter(|via| !via.is_empty()))
    }
}

/// The computers that are off and were seen before, as a list of peers shows
/// them after those that answer.
pub(crate) fn asleep(remembered: &[Remembered], nodes: &[Node]) -> Vec<api::Peer> {
    let mut rows: Vec<api::Peer> = nodes
        .iter()
        .filter(|node| {
            !node.online && !node.mullvad_exit_node && (node.os.is_empty() || node.is_desktop())
        })
        .filter_map(|node| {
            let host = remembered.iter().find(|host| host.is(node))?;
            Some(api::Peer {
                id: node.id.clone(),
                device_id: host.device_id.clone(),
                name: peers::display_name(&host.name, &node.dns_name, &node.hostname),
                dns: node.dns_name.clone(),
                os: node.os.clone(),
                url: peers::address(node)?,
                device_type: match host.device_type.as_str() {
                    "laptop" => "laptop".to_owned(),
                    _ => "desktop".to_owned(),
                },
                available: false,
                can_wake: !host.lan.is_empty(),
                viewing: false,
                latency_ms: None,
                network_path: None,
                last_seen: Some(node.last_seen.clone())
                    .filter(|seen| !seen.is_empty() && !seen.starts_with("0001-")),
            })
        })
        .collect();
    rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.id.clone()));
    rows
}

/// What this computer sees of the other hosts, asked without one running here:
/// those that answer, then those that are off and were seen before. What the
/// first are woken by is remembered. Blocks for some seconds.
pub fn look_around(settings: &Settings) -> Vec<api::Peer> {
    let status = crate::tailscale::Cli::system().status();
    if !status.running {
        return Vec::new();
    }
    let found = peers::sweep(
        &status.peers,
        &peers::Https,
        &std::sync::atomic::AtomicBool::new(false),
    );
    let (mut rows, seen): (Vec<_>, Vec<_>) = found.into_iter().unzip();
    if let Err(error) = settings.remember(seen.into_iter().flatten().collect()) {
        eprintln!("[settings] cannot save what hosts are woken by: {error}");
    }
    rows.extend(asleep(&settings.remembered(), &status.peers));
    rows
}

/// Wakes a host without one running here, from what was remembered when one
/// was. `query` is a name or a card.
pub fn wake_from_here(
    settings: &Settings,
    query: &str,
    broadcast: Option<&str>,
) -> Result<WakeResponse, Error> {
    let waker = Waker {
        settings,
        lan: &SystemLan,
        tailscale: &crate::tailscale::Cli::system(),
        transport: &peers::Https,
        name: "this computer".to_owned(),
    };
    let request = WakeRequest {
        peer: Some(query.to_owned()),
        mac: None,
        broadcast: broadcast.map(str::to_owned),
    };
    waker.wake(&request, true)
}

/// `192.168.1.0/24` as network and mask.
fn subnet(text: &str) -> Option<(u32, u32)> {
    let (address, prefix) = text.split_once('/')?;
    let prefix: u32 = prefix.parse().ok().filter(|prefix| *prefix <= 32)?;
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    let address: Ipv4Addr = address.parse().ok()?;
    Some((u32::from(address) & mask, mask))
}

/// The network of `local` that the card `theirs` is on.
pub(crate) fn same_network<'a>(
    local: &'a [LanInterface],
    theirs: &LanInterface,
) -> Option<&'a LanInterface> {
    let address: Option<Ipv4Addr> = theirs.ip.parse().ok();
    local.iter().find(|ours| {
        let Some((network, mask)) = subnet(&ours.subnet) else {
            return false;
        };
        match address {
            Some(address) => u32::from(address) & mask == network,
            None => subnet(&theirs.subnet) == Some((network, mask)),
        }
    })
}

/// What is remembered of a host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Remembered {
    /// The Tailscale node ID.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub dns: String,
    pub name: String,
    pub device_type: String,
    /// Seconds since 1970.
    pub updated_at: u64,
    pub lan: Vec<LanInterface>,
}

impl Remembered {
    fn is(&self, node: &Node) -> bool {
        (!self.id.is_empty() && self.id == node.id)
            || (!self.dns.is_empty() && self.dns == node.dns_name)
    }

    /// The cards that are not what they were sent as are left out.
    pub(crate) fn usable(mut self) -> Option<Self> {
        self.lan.retain_mut(|card| match parse_mac(&card.mac) {
            Some(octets) => {
                card.mac = format_mac(octets);
                true
            }
            None => false,
        });
        self.lan.truncate(MOST_INTERFACES);
        (!self.lan.is_empty()).then_some(self)
    }
}

/// The host that `query` names: by card, node ID, name or part of one, the
/// closest match first.
pub(crate) fn find<'a>(remembered: &'a [Remembered], query: &str) -> Option<&'a Remembered> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    if let Some(mac) = parse_mac(query) {
        let mac = format_mac(mac);
        return remembered
            .iter()
            .find(|host| host.lan.iter().any(|card| card.mac == mac));
    }
    let wanted = query.to_lowercase();
    remembered
        .iter()
        .filter_map(|host| {
            let (name, dns) = (host.name.to_lowercase(), host.dns.to_lowercase());
            let rank = if host.id.eq_ignore_ascii_case(query) {
                0
            } else if name == wanted {
                1
            } else if dns == wanted {
                2
            } else if dns.split('.').next() == Some(wanted.as_str()) {
                3
            } else if name.contains(&wanted) || dns.contains(&wanted) {
                4
            } else {
                return None;
            };
            Some((rank, host))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, host)| host)
}

/// The remembered hosts that are offline and on a network of ours, by name.
pub(crate) fn wakeable(
    remembered: &[Remembered],
    nodes: &[Node],
    local: &[LanInterface],
) -> Vec<WakeablePeer> {
    let mut rows: Vec<WakeablePeer> = remembered
        .iter()
        .filter_map(|host| {
            let node = nodes.iter().find(|node| host.is(node));
            if node.is_some_and(|node| node.online) {
                return None;
            }
            let (card, ours) = host
                .lan
                .iter()
                .find_map(|card| Some((card, same_network(local, card)?)))?;
            Some(WakeablePeer {
                id: host.id.clone(),
                name: host.name.clone(),
                mac: card.mac.clone(),
                broadcast: ours.broadcast.clone(),
                subnet: card.subnet.clone(),
                device_type: host.device_type.clone(),
                last_seen: node
                    .map(|node| node.last_seen.clone())
                    .filter(|seen| !seen.is_empty() && !seen.starts_with("0001-")),
            })
        })
        .collect();
    rows.sort_by_cached_key(|row| row.name.to_lowercase());
    rows
}

#[cfg(test)]
mod tests {
    #[test]
    fn those_that_are_off_and_known_are_listed() {
        let node = |id: &str, os: &str, online| Node {
            id: id.into(),
            hostname: id.into(),
            dns_name: format!("{id}.tail1.ts.net"),
            os: os.into(),
            online,
            last_seen: "2026-01-02T03:04:05Z".into(),
            ..Node::default()
        };
        let known = |id: &str| Remembered {
            id: id.into(),
            name: id.to_uppercase(),
            lan: vec![LanInterface {
                mac: "02:00:00:00:00:01".into(),
                ..LanInterface::default()
            }],
            ..Remembered::default()
        };
        let nodes = [
            node("off", "linux", false),
            node("up", "linux", true),
            node("new", "linux", false),
            node("phone", "iOS", false),
        ];
        let rows = asleep(&[known("off"), known("up"), known("phone")], &nodes);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "https://off.tail1.ts.net:7443");
        assert!(rows[0].can_wake && !rows[0].available);
        assert!(rows[0].last_seen.is_some());
    }

    use super::*;

    fn card(mac: &str, ip: &str, subnet: &str) -> LanInterface {
        LanInterface {
            mac: mac.into(),
            ip: ip.into(),
            broadcast: "192.168.1.255".into(),
            subnet: subnet.into(),
        }
    }

    fn host(id: &str, name: &str, dns: &str) -> Remembered {
        Remembered {
            id: id.into(),
            name: name.into(),
            dns: dns.into(),
            lan: vec![card("aa:bb:cc:dd:ee:ff", "192.168.1.9", "192.168.1.0/24")],
            ..Remembered::default()
        }
    }

    #[test]
    fn addresses_are_read_however_written() {
        let mac = [0xaa, 0xbb, 0xcc, 0x0d, 0xee, 0xff];
        for text in ["aa:bb:cc:0d:ee:ff", "AA-BB-CC-0D-EE-FF", "aabbcc0deeff"] {
            assert_eq!(parse_mac(text), Some(mac), "{text}");
        }
        for text in [
            "",
            "aa:bb:cc:0d:ee",
            "aa:bb:cc:0d:ee:fg",
            "aa:bb-cc:0d:ee:ff",
            "aa:bbb:c:0d:ee:ff",
            "aabbcc0deef+",
        ] {
            assert_eq!(parse_mac(text), None, "{text}");
        }
        let packet = magic_packet(mac);
        assert_eq!(packet[..6], [0xff; 6]);
        assert!(packet[6..].chunks(6).all(|copy| copy == mac));
    }

    #[test]
    fn networks_are_matched_by_address() {
        let ours = [card("", "192.168.1.2", "192.168.1.0/24")];
        let on = |ip: &str, subnet: &str| same_network(&ours, &card("", ip, subnet)).is_some();
        assert!(on("192.168.1.9", ""));
        assert!(!on("192.168.2.9", "192.168.1.0/24"));
        assert!(on("", "192.168.1.0/24"));
        assert!(!on("", "192.168.1.0/25"));
        assert!(!on("", ""));
        assert_eq!(subnet("10.1.2.3/0"), Some((0, 0)));
        assert_eq!(subnet("10.1.2.3/33"), None);
    }

    #[test]
    fn the_closest_name_wins() {
        let hosts = [
            host("n1", "Big desk", "bigdesk.tail.ts.net"),
            host("n2", "Desk", "desk.tail.ts.net"),
        ];
        let id = |query| find(&hosts, query).map(|host| host.id.as_str());
        assert_eq!(id("desk"), Some("n2"));
        assert_eq!(id("N1"), Some("n1"));
        assert_eq!(id("bigdesk"), Some("n1"));
        assert_eq!(id("big"), Some("n1"));
        assert_eq!(id("AA:BB:CC:DD:EE:FF"), Some("n1"));
        assert_eq!(id("laptop"), None);
        assert_eq!(id(" "), None);
    }

    #[test]
    fn only_sleeping_neighbours_are_wakeable() {
        let node = |id: &str, online| Node {
            id: id.into(),
            online,
            last_seen: "2026-01-02T03:04:05Z".into(),
            ..Node::default()
        };
        let mut far = host("n3", "Far", "far.ts.net");
        far.lan[0].ip = "10.0.0.9".into();
        let hosts = [
            host("n1", "Up", "up.ts.net"),
            host("n2", "Down", "d.ts.net"),
            far,
        ];
        let ours = [card("", "192.168.1.2", "192.168.1.0/24")];
        let rows = wakeable(
            &hosts,
            &[node("n1", true), node("n2", false), node("n3", false)],
            &ours,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].name.as_str(), rows[0].mac.as_str()),
            ("Down", "aa:bb:cc:dd:ee:ff")
        );
        assert!(rows[0].last_seen.is_some());
    }
}
