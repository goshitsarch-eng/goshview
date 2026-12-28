use std::net::{IpAddr, SocketAddr};

/// Whether two socket addresses name the same peer.
///
/// An IPv4 address equals its IPv4-mapped IPv6 form, so this works on both
/// plain and dual-stack sockets. The IPv6 flow label is ignored.
pub fn same_endpoint(a: SocketAddr, b: SocketAddr) -> bool {
    fn scope_id(addr: SocketAddr) -> u32 {
        match addr {
            SocketAddr::V4(_) => 0,
            SocketAddr::V6(v6) => v6.scope_id(),
        }
    }

    a.port() == b.port()
        && match (a.ip().to_canonical(), b.ip().to_canonical()) {
            (IpAddr::V4(x), IpAddr::V4(y)) => x == y,
            (IpAddr::V6(x), IpAddr::V6(y)) => x == y && scope_id(a) == scope_id(b),
            _ => false,
        }
}

/// Whether the address is inside Tailscale's ranges: `100.64.0.0/10` (also
/// when IPv4-mapped) or `fd7a:115c:a1e0::/48`.
pub fn is_tailscale(addr: SocketAddr) -> bool {
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => u32::from(ip) & 0xFFC0_0000 == 0x6440_0000,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}
