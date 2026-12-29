//! Whether a loopback connection was made by the Tailscale daemon.
//!
//! `tailscale serve` forwards to the host over loopback and says who the caller
//! is in `X-Forwarded-For`. Any local user can connect to a loopback port and
//! send that header, so it counts only if the socket at the other end belongs
//! to root, which the kernel's socket tables tell. Only Linux has them; other
//! systems get `false`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// Whether the connection from `client` to the loopback port `server_port` is
/// root's. Anything unclear is `false`.
pub(crate) fn is_root_connection(client: SocketAddr, server_port: u16) -> bool {
    if !cfg!(target_os = "linux") || !client.ip().to_canonical().is_loopback() {
        return false;
    }
    // An IPv4 connection made from an IPv6 socket is listed with the latter.
    ["/proc/net/tcp", "/proc/net/tcp6"].into_iter().any(|path| {
        std::fs::read_to_string(path).is_ok_and(|table| owned_by_root(&table, client, server_port))
    })
}

/// Looks for the client's end of the connection in a table of the format of
/// `/proc/net/tcp` or `tcp6`: established, from the client's address to the
/// server's, owned by uid 0.
fn owned_by_root(table: &str, client: SocketAddr, server_port: u16) -> bool {
    let address = client.ip().to_canonical();
    let client_end = (address, client.port());
    let server_end = (address, server_port);
    table.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let (local, remote, state) = (fields.next(), fields.next(), fields.next());
        let uid = fields.nth(3);
        state == Some("01")
            && local.and_then(endpoint) == Some(client_end)
            && remote.and_then(endpoint) == Some(server_end)
            && uid == Some("0")
    })
}

/// `0100007F:1F90`: an address as 32 bit words in the machine's byte order, and
/// a port.
fn endpoint(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |i: usize| {
        let digits = address.get(i * 8..i * 8 + 8)?;
        u32::from_str_radix(digits, 16).ok().map(u32::to_ne_bytes)
    };
    let address = match address.len() {
        8 => IpAddr::from(Ipv4Addr::from(word(0)?)),
        32 => {
            let mut bytes = [0; 16];
            for (i, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                chunk.copy_from_slice(&word(i)?);
            }
            IpAddr::from(bytes).to_canonical()
        }
        _ => return None,
    };
    Some((address, port))
}

#[cfg(all(test, target_endian = "little"))]
mod tests {
    use super::*;

    const SERVER: u16 = 7442; // 1D12
    const CLIENT: u16 = 45678; // B26E

    fn row(local: &str, remote: &str, state: &str, uid: u32) -> String {
        format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
             0: {local} {remote} {state} 00000000:00000000 00:00000000 00000000  {uid:>4}        0 1234 1\n"
        )
    }

    fn check(table: &str, client: &str) -> bool {
        owned_by_root(table, client.parse().unwrap(), SERVER)
    }

    #[test]
    fn only_roots_established_connection_counts() {
        let client = format!("127.0.0.1:{CLIENT}");
        let (from, to) = ("0100007F:B26E", "0100007F:1D12");
        assert!(check(&row(from, to, "01", 0), &client));
        for table in [
            row(from, to, "01", 1000),
            row(from, to, "05", 0),
            row(from, to, "06", 0),
            row(to, from, "01", 0),
            row("0200007F:B26E", to, "01", 0),
            row(from, "0200007F:1D12", "01", 0),
            row(from, "0100007F:1D13", "01", 0),
            row("0100007F:B26F", to, "01", 0),
            String::new(),
            "garbage\nmore garbage\n".to_owned(),
        ] {
            assert!(!check(&table, &client), "{table}");
        }
        // The server's own end, listed first and owned by someone else, does
        // not hide the client's.
        let both = format!(
            "{}{}",
            row(to, from, "01", 1000),
            row(from, to, "01", 0).split_once('\n').unwrap().1
        );
        assert!(check(&both, &client));
    }

    #[test]
    fn ipv6_tables() {
        let loopback = "00000000000000000000000001000000";
        let mapped = "0000000000000000FFFF00000100007F";
        let six = row(
            &format!("{loopback}:B26E"),
            &format!("{loopback}:1D12"),
            "01",
            0,
        );
        assert!(check(&six, &format!("[::1]:{CLIENT}")));
        assert!(!check(&six, &format!("127.0.0.1:{CLIENT}")));
        let four = row(
            &format!("{mapped}:B26E"),
            &format!("{mapped}:1D12"),
            "01",
            0,
        );
        assert!(check(&four, &format!("127.0.0.1:{CLIENT}")));
        assert!(check(&four, &format!("[::ffff:127.0.0.1]:{CLIENT}")));
        assert!(!check(&four, &format!("[::1]:{CLIENT}")));
    }

    #[test]
    fn our_own_connections_are_not_roots() {
        if !cfg!(target_os = "linux") || rustix_uid() == 0 {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_, peer) = listener.accept().unwrap();
        assert!(!is_root_connection(peer, port));
    }

    #[cfg(unix)]
    fn rustix_uid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[cfg(not(unix))]
    fn rustix_uid() -> u32 {
        0
    }
}
