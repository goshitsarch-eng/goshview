//! Whether a loopback connection was made by the Tailscale daemon.
//!
//! `tailscale serve` forwards to the host over loopback and says who the caller
//! is in `X-Forwarded-For`. Any local user can connect to a loopback port and
//! send that header, so it counts only if the socket at the other end belongs
//! to the system Tailscale daemon:
//! - Linux: `/proc/net/tcp{,6}` reports uid 0.
//! - Windows: `GetExtendedTcpTable` maps the socket to the `Tailscale` Windows
//!   service PID or a `LocalSystem` `tailscaled.exe` process.
//! - macOS: `netstat -anv -p tcp` maps the socket to a PID whose executable is
//!   a root `tailscaled` or code-signed Tailscale app extension.

use std::net::SocketAddr;
#[cfg(any(target_os = "linux", test))]
use std::net::{IpAddr, Ipv4Addr};

/// Whether the connection from `client` to the loopback port `server_port` is
/// the Tailscale daemon's. Anything unclear is `false`.
pub(crate) fn is_root_connection(client: SocketAddr, server_port: u16) -> bool {
    if !client.ip().to_canonical().is_loopback() || client.port() == 0 || server_port == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // An IPv4 connection made from an IPv6 socket is listed with the latter.
        ["/proc/net/tcp", "/proc/net/tcp6"].into_iter().any(|path| {
            std::fs::read_to_string(path)
                .is_ok_and(|table| owned_by_root(&table, client, server_port))
        })
    }
    #[cfg(target_os = "windows")]
    {
        windows_peer::is_tailscale_connection(client, server_port)
    }
    #[cfg(target_os = "macos")]
    {
        macos_peer::is_tailscale_connection(client, server_port)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (client, server_port);
        false
    }
}

/// Looks for the client's end of the connection in a table of the format of
/// `/proc/net/tcp` or `tcp6`: established, from the client's address to the
/// server's, owned by uid 0.
#[cfg(any(target_os = "linux", test))]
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
#[cfg(any(target_os = "linux", test))]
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

/// Parses `netstat -anv -p tcp` output on macOS to find the PID owning an
/// established loopback socket from `client_port` to `server_port`.
#[cfg(any(target_os = "macos", test))]
fn parse_macos_netstat_pid(output: &str, client_port: u16, server_port: u16) -> Option<u32> {
    if client_port == 0 || server_port == 0 {
        return None;
    }
    let mut trailing_cols: Option<usize> = None;
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if trailing_cols.is_none() {
            if cols.first() == Some(&"Proto")
                && let Some(idx) = cols.iter().position(|c| *c == "process:pid" || *c == "pid")
            {
                trailing_cols = Some(cols.len() - 1 - idx);
            }
            continue;
        }
        let trailing = trailing_cols?;
        if cols.len() < 7 + trailing {
            continue;
        }
        if !matches!(cols[0], "tcp4" | "tcp6" | "tcp46") || cols[5] != "ESTABLISHED" {
            continue;
        }
        if !matches_macos_loopback_endpoint(cols[3], client_port)
            || !matches_macos_loopback_endpoint(cols[4], server_port)
        {
            continue;
        }
        let pid_idx = cols.len().checked_sub(trailing + 1)?;
        if pid_idx < 6 {
            continue;
        }
        let token = cols[pid_idx];
        let pid_part = token.rsplit_once(':').map_or(token, |(_, pid)| pid);
        if let Ok(pid) = pid_part.parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn matches_macos_loopback_endpoint(token: &str, port: u16) -> bool {
    let Some((host, port_str)) = token.rsplit_once('.') else {
        return false;
    };
    if port_str.parse::<u16>().ok() != Some(port) {
        return false;
    }
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "::1" | "::ffff:127.0.0.1" | "::ffff:7f00:1"
    )
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_peer {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, NO_ERROR,
    };
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID,
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::{PWSTR, w};

    pub(super) fn is_tailscale_connection(client: SocketAddr, server_port: u16) -> bool {
        let Some(peer_pid) =
            find_loopback_peer_pid(client.ip().to_canonical(), client.port(), server_port)
        else {
            return false;
        };
        let service_pid = tailscale_service_pid();
        if service_pid.is_some_and(|pid| pid == peer_pid) {
            return true;
        }
        is_system_tailscaled(peer_pid, service_pid)
    }

    fn find_loopback_peer_pid(addr: IpAddr, client_port: u16, server_port: u16) -> Option<u32> {
        match addr {
            IpAddr::V4(v4) => find_ipv4_peer_pid(v4, client_port, server_port),
            IpAddr::V6(v6) => find_ipv6_peer_pid(v6, client_port, server_port),
        }
    }

    fn find_ipv4_peer_pid(v4: Ipv4Addr, client_port: u16, server_port: u16) -> Option<u32> {
        let mut size = 0u32;
        // SAFETY: querying buffer size with null pointer is documented Win32 usage.
        let status = unsafe {
            GetExtendedTcpTable(
                None,
                &mut size,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status != ERROR_INSUFFICIENT_BUFFER.0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` has at least `size` bytes.
        let status = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status != NO_ERROR.0 || (size as usize) < std::mem::size_of::<u32>() {
            return None;
        }
        let target_ip = u32::from_ne_bytes(v4.octets());
        // SAFETY: `GetExtendedTcpTable` fills a `MIB_TCPTABLE_OWNER_PID` header followed by `dwNumEntries` rows.
        unsafe {
            let table = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
            let count = (*table).dwNumEntries as usize;
            let header = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
            let max_rows = (size as usize).saturating_sub(header)
                / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
            let rows = std::slice::from_raw_parts(
                buf.as_ptr().add(header).cast::<MIB_TCPROW_OWNER_PID>(),
                count.min(max_rows),
            );
            rows.iter().find_map(|row| {
                let state_ok = row.dwState == MIB_TCP_STATE_ESTAB.0 as u32;
                let local_port = u16::from_be(row.dwLocalPort as u16);
                let remote_port = u16::from_be(row.dwRemotePort as u16);
                (state_ok
                    && row.dwLocalAddr == target_ip
                    && row.dwRemoteAddr == target_ip
                    && local_port == client_port
                    && remote_port == server_port
                    && row.dwOwningPid != 0)
                    .then_some(row.dwOwningPid)
            })
        }
    }

    fn find_ipv6_peer_pid(v6: Ipv6Addr, client_port: u16, server_port: u16) -> Option<u32> {
        let mut size = 0u32;
        // SAFETY: querying buffer size with null pointer is documented Win32 usage.
        let status = unsafe {
            GetExtendedTcpTable(
                None,
                &mut size,
                false,
                u32::from(AF_INET6.0),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status != ERROR_INSUFFICIENT_BUFFER.0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` has at least `size` bytes.
        let status = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                false,
                u32::from(AF_INET6.0),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status != NO_ERROR.0 || (size as usize) < std::mem::size_of::<u32>() {
            return None;
        }
        let target_ip = v6.octets();
        // SAFETY: `GetExtendedTcpTable` fills a `MIB_TCP6TABLE_OWNER_PID` header followed by `dwNumEntries` rows.
        unsafe {
            let table = buf.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>();
            let count = (*table).dwNumEntries as usize;
            let header = std::mem::offset_of!(MIB_TCP6TABLE_OWNER_PID, table);
            let max_rows = (size as usize).saturating_sub(header)
                / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
            let rows = std::slice::from_raw_parts(
                buf.as_ptr().add(header).cast::<MIB_TCP6ROW_OWNER_PID>(),
                count.min(max_rows),
            );
            rows.iter().find_map(|row| {
                let state_ok = row.dwState == MIB_TCP_STATE_ESTAB.0 as u32;
                let local_port = u16::from_be(row.dwLocalPort as u16);
                let remote_port = u16::from_be(row.dwRemotePort as u16);
                (state_ok
                    && row.ucLocalAddr == target_ip
                    && row.ucRemoteAddr == target_ip
                    && local_port == client_port
                    && remote_port == server_port
                    && row.dwOwningPid != 0)
                    .then_some(row.dwOwningPid)
            })
        }
    }

    fn tailscale_service_pid() -> Option<u32> {
        // SAFETY: SCM handles are opened and closed in this scope.
        unsafe {
            let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).ok()?;
            let svc = match OpenServiceW(scm, w!("Tailscale"), SERVICE_QUERY_STATUS) {
                Ok(svc) => svc,
                Err(_) => {
                    let _ = CloseServiceHandle(scm);
                    return None;
                }
            };
            let mut ssp = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0u32;
            let bytes = std::slice::from_raw_parts_mut(
                (&raw mut ssp).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            );
            let ok =
                QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed).is_ok();
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            (ok && ssp.dwCurrentState == SERVICE_RUNNING && ssp.dwProcessId != 0)
                .then_some(ssp.dwProcessId)
        }
    }

    fn is_system_tailscaled(peer_pid: u32, service_pid: Option<u32>) -> bool {
        // SAFETY: Win32 process/token/snapshot handles are closed before return.
        unsafe {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, peer_pid) {
                Ok(proc) => {
                    let mut img = [0u16; 1024];
                    let mut len = img.len() as u32;
                    let image_ok = QueryFullProcessImageNameW(
                        proc,
                        PROCESS_NAME_FORMAT(0),
                        PWSTR(img.as_mut_ptr()),
                        &mut len,
                    )
                    .is_ok()
                        && std::path::Path::new(&String::from_utf16_lossy(&img[..len as usize]))
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("tailscaled.exe"));
                    let mut is_system = false;
                    if image_ok {
                        let mut tok = windows::Win32::Foundation::HANDLE::default();
                        if OpenProcessToken(proc, TOKEN_QUERY, &mut tok).is_ok() {
                            let mut size = 0u32;
                            let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut size);
                            if size > 0 {
                                let mut buf = vec![0u8; size as usize];
                                if GetTokenInformation(
                                    tok,
                                    TokenUser,
                                    Some(buf.as_mut_ptr().cast()),
                                    size,
                                    &mut size,
                                )
                                .is_ok()
                                {
                                    let user = buf.as_ptr().cast::<TOKEN_USER>();
                                    let sid = (*user).User.Sid;
                                    is_system = !sid.is_invalid()
                                        && IsWellKnownSid(sid, WinLocalSystemSid).as_bool();
                                }
                            }
                            let _ = CloseHandle(tok);
                        }
                    }
                    let _ = CloseHandle(proc);
                    image_ok && is_system
                }
                Err(error) => {
                    // Match LocalSystem tailscaled.exe child workers when OpenProcess is denied.
                    if error.code() != ERROR_ACCESS_DENIED.to_hresult() {
                        return false;
                    }
                    let Some(parent_pid) = service_pid else {
                        return false;
                    };
                    let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                        return false;
                    };
                    let mut entry = PROCESSENTRY32W {
                        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                        ..Default::default()
                    };
                    let mut matched = false;
                    if Process32FirstW(snap, &mut entry).is_ok() {
                        loop {
                            if entry.th32ProcessID == peer_pid {
                                let end = entry
                                    .szExeFile
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(entry.szExeFile.len());
                                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                                matched = entry.th32ParentProcessID == parent_pid
                                    && name.eq_ignore_ascii_case("tailscaled.exe");
                                break;
                            }
                            if Process32NextW(snap, &mut entry).is_err() {
                                break;
                            }
                        }
                    }
                    let _ = CloseHandle(snap);
                    matched
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_peer {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock, PoisonError};

    use super::parse_macos_netstat_pid;

    const TAILSCALE_REQUIREMENT: &str = "anchor apple generic and (certificate leaf[subject.OU] = \"W5364U7YZB\" or \
         (certificate leaf[field.1.2.840.113635.100.6.1.9] and \
         (identifier \"io.tailscale.ipn.macos.network-extension\" or identifier \"io.tailscale.ipn.macos\")))";

    unsafe extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
    }

    pub(super) fn is_tailscale_connection(client: SocketAddr, server_port: u16) -> bool {
        let output = Command::new("/usr/sbin/netstat")
            .args(["-anv", "-p", "tcp"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(output) = output else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(pid) = parse_macos_netstat_pid(&text, client.port(), server_port) else {
            return false;
        };
        is_trusted_tailscale_pid(pid)
    }

    fn process_path(pid: u32) -> Option<String> {
        let mut buf = [0u8; 4096];
        // SAFETY: `buf` has length `buf.len()` and `proc_pidpath` writes UTF-8 path bytes within it.
        let len = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr(), buf.len() as u32) };
        if len <= 0 {
            return None;
        }
        String::from_utf8(buf[..len as usize].to_vec()).ok()
    }

    fn process_uid(pid: u32) -> Option<u32> {
        let out = Command::new("/bin/ps")
            .args(["-o", "uid=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }

    fn verify_codesign(path: &str) -> bool {
        static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
        let cache = CACHE.get_or_init(Mutex::default);
        if let Some(&ok) = cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
        {
            return ok;
        }
        let ok = Command::new("/usr/bin/codesign")
            .args(["--verify", "-R", TAILSCALE_REQUIREMENT, path])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_owned(), ok);
        ok
    }

    fn is_trusted_tailscale_pid(pid: u32) -> bool {
        let Some(path) = process_path(pid) else {
            return false;
        };
        let Some(name) = Path::new(&path).file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let is_tailscale_name =
            name == "tailscaled" || name == "IPNExtension" || name.starts_with("io.tailscale.ipn");
        if !is_tailscale_name {
            return false;
        }
        if verify_codesign(&path) {
            return true;
        }
        name == "tailscaled" && process_uid(pid) == Some(0)
    }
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
    fn parses_macos_netstat_pid() {
        let sample = "\
Active Internet connections (including servers)
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)     rhiwat shiwat    pid   epid  state    options
tcp4       0      0  127.0.0.1.7442         127.0.0.1.45678        ESTABLISHED 131072 131072    999      0 0x0102 0x00000000
tcp4       0      0  127.0.0.1.45678        127.0.0.1.7442         ESTABLISHED 131072 131072  tailscaled:4242      0 0x0102 0x00000000
";
        assert_eq!(parse_macos_netstat_pid(sample, CLIENT, SERVER), Some(4242));
        assert_eq!(parse_macos_netstat_pid(sample, CLIENT + 1, SERVER), None);
    }

    #[test]
    fn our_own_connections_are_not_roots() {
        if cfg!(target_os = "linux") && rustix_uid() == 0 {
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
