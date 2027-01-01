//! The server's view of Tailscale: its status, `tailscale serve`, and whether a
//! connection comes from the daemon.
//!
//! [`Tailscale`] is a trait so that tests, and hosts on systems the built in
//! implementation cannot serve, can provide their own.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const SERVE_TIMEOUT: Duration = Duration::from_secs(10);
const LARGEST_STATUS: u64 = 16 * 1024 * 1024;
const LARGEST_MESSAGE: u64 = 8 * 1024;

/// What `tailscale status` says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// There is a Tailscale command to run.
    pub installed: bool,
    /// The daemon is connected.
    pub running: bool,
    /// Why `running` is false, else empty.
    pub error: String,
    pub hostname: String,
    /// The MagicDNS name, without a trailing dot.
    pub dns_name: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub peers: Vec<Node>,
}

/// Another machine on the tailnet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub hostname: String,
    pub dns_name: String,
    pub os: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    /// The address of a direct path, empty without one.
    pub cur_addr: String,
    pub peer_relay: String,
    /// The DERP region.
    pub relay: String,
    pub last_seen: String,
    pub online: bool,
    pub mullvad_exit_node: bool,
}

impl Node {
    pub(crate) fn has_address(&self, address: IpAddr) -> bool {
        match address {
            IpAddr::V4(address) => self.ipv4 == Some(address),
            IpAddr::V6(address) => self.ipv6 == Some(address),
        }
    }

    /// Phones and tablets do not host.
    pub(crate) fn is_desktop(&self) -> bool {
        ["macos", "windows", "linux"]
            .iter()
            .any(|os| self.os.eq_ignore_ascii_case(os))
    }

    /// `direct`, `peer-relay` or `relay:<region>`.
    pub(crate) fn network_path(&self) -> Option<String> {
        if !self.cur_addr.is_empty() {
            Some("direct".to_owned())
        } else if !self.peer_relay.is_empty() {
            Some("peer-relay".to_owned())
        } else if !self.relay.is_empty() {
            Some(format!("relay:{}", self.relay))
        } else {
            None
        }
    }
}

impl Status {
    /// Reads the output of `tailscale status --json`.
    pub fn parse(json: &[u8]) -> Self {
        let mut status = Self {
            installed: true,
            ..Self::default()
        };
        let Ok(Value::Object(root)) = serde_json::from_slice(json) else {
            status.error = "Invalid tailscale status JSON".to_owned();
            return status;
        };
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let dns_name = |value: &Value| text(value, "DNSName").trim_end_matches('.').to_owned();
        let addresses = |value: &Value| {
            let list: Vec<IpAddr> = value
                .get("TailscaleIPs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|ip| ip.as_str()?.parse().ok())
                .collect();
            let v4 = list.iter().find_map(|ip| match ip {
                IpAddr::V4(ip) => Some(*ip),
                IpAddr::V6(_) => None,
            });
            let v6 = list.iter().find_map(|ip| match ip {
                IpAddr::V6(ip) => Some(*ip),
                IpAddr::V4(_) => None,
            });
            (v4, v6)
        };

        let state = root
            .get("BackendState")
            .and_then(Value::as_str)
            .unwrap_or_default();
        status.running = state == "Running";
        if !status.running {
            let state = if state.is_empty() { "stopped" } else { state };
            status.error = format!("Tailscale state: {state}");
        }
        if let Some(own) = root.get("Self") {
            status.hostname = text(own, "HostName");
            status.dns_name = dns_name(own);
            (status.ipv4, status.ipv6) = addresses(own);
        }
        let peers = root.get("Peer").and_then(Value::as_object);
        for (key, peer) in peers.into_iter().flatten() {
            if !peer.is_object() {
                continue;
            }
            let dns = dns_name(peer);
            let (ipv4, ipv6) = addresses(peer);
            let tagged = peer
                .get("Tags")
                .and_then(Value::as_array)
                .is_some_and(|tags| tags.iter().any(|tag| tag == "tag:mullvad-exit-node"));
            status.peers.push(Node {
                id: match text(peer, "ID") {
                    id if id.is_empty() => key.clone(),
                    id => id,
                },
                hostname: text(peer, "HostName"),
                os: text(peer, "OS"),
                ipv4,
                ipv6,
                cur_addr: text(peer, "CurAddr"),
                peer_relay: text(peer, "PeerRelay"),
                relay: text(peer, "Relay"),
                last_seen: text(peer, "LastSeen"),
                online: peer.get("Online").and_then(Value::as_bool).unwrap_or(false),
                mullvad_exit_node: tagged || dns.to_ascii_lowercase().ends_with(".mullvad.ts.net"),
                dns_name: dns,
            });
        }
        status
    }

    fn failed(installed: bool, error: &str) -> Self {
        Self {
            installed,
            error: error.to_owned(),
            ..Self::default()
        }
    }
}

pub trait Tailscale: Send + Sync {
    fn status(&self) -> Status;

    /// Offers `http://127.0.0.1:<local_port>` to the tailnet with HTTPS on
    /// `https_port`, or says why not.
    fn serve(&self, local_port: u16, https_port: u16) -> Result<(), String>;

    fn serve_off(&self, https_port: u16);

    /// Whether the loopback connection from `client` to `server_port` was made
    /// by the Tailscale daemon, so that its `X-Forwarded-For` can be believed.
    fn is_serve_connection(&self, client: SocketAddr, server_port: u16) -> bool;
}

/// The `tailscale` command.
///
/// On systems other than Linux there is no way here to tell the daemon's
/// connections from anyone's, so it neither serves nor trusts.
pub struct Cli {
    /// The program to run, else the installed one.
    binary: Option<PathBuf>,
}

impl Cli {
    /// The installed command, looked for on each call. Only a program that
    /// nobody but root could have changed is run.
    pub fn system() -> Self {
        Self { binary: None }
    }

    /// Runs `binary`; the caller vouches for it.
    pub fn at(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(binary.into()),
        }
    }

    fn binary(&self) -> Option<PathBuf> {
        match &self.binary {
            Some(binary) => Some(binary.clone()),
            None => installed(),
        }
    }
}

impl Tailscale for Cli {
    fn status(&self) -> Status {
        let Some(binary) = self.binary() else {
            return Status::failed(false, "tailscale CLI not found");
        };
        let Ok(output) = run(&binary, &["status", "--json"], STATUS_TIMEOUT) else {
            return Status::failed(true, "Cannot run tailscale CLI");
        };
        match output.code {
            Some(0) if !output.stdout.is_empty() => Status::parse(&output.stdout),
            None | Some(127) => Status::failed(true, "Cannot run tailscale CLI"),
            _ => Status::failed(true, "tailscale is not running"),
        }
    }

    fn serve(&self, local_port: u16, https_port: u16) -> Result<(), String> {
        if !cfg!(any(
            target_os = "linux",
            target_os = "windows",
            target_os = "macos"
        )) {
            return Err("Tailscale access is not supported on this system yet".to_owned());
        }
        let binary = self.binary().ok_or("tailscale CLI not found")?;
        let https = format!("--https={https_port}");
        let target = format!("http://127.0.0.1:{local_port}");
        let output = run(&binary, &["serve", "--bg", &https, &target], SERVE_TIMEOUT)
            .map_err(|error| format!("Cannot run tailscale CLI: {error}"))?;
        if output.code == Some(0) {
            return Ok(());
        }
        let mut message = output.stdout;
        message.extend(output.stderr);
        let message = String::from_utf8_lossy(&message);
        Err(match (message.trim(), output.code) {
            ("", Some(code)) => format!("tailscale serve failed (exit {code})"),
            ("", None) => "tailscale serve failed".to_owned(),
            (message, _) => message.to_owned(),
        })
    }

    fn serve_off(&self, https_port: u16) {
        if let Some(binary) = self.binary() {
            let https = format!("--https={https_port}");
            let _ = run(&binary, &["serve", &https, "off"], SERVE_TIMEOUT);
        }
    }

    fn is_serve_connection(&self, client: SocketAddr, server_port: u16) -> bool {
        crate::proxy_peer::is_root_connection(client, server_port)
    }
}

#[cfg(target_os = "linux")]
fn installed() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    // Root's, and nothing on the way to it writable by others.
    let trusted_directories = |path: &Path| -> Option<()> {
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        parent.ancestors().try_for_each(|dir| {
            let metadata = std::fs::symlink_metadata(dir).ok()?;
            (metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0).then_some(())
        })
    };
    [
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/bin/tailscale",
    ]
    .into_iter()
    .map(Path::new)
    .find_map(|candidate| {
        let resolved = std::fs::canonicalize(candidate).ok()?;
        let metadata = std::fs::symlink_metadata(&resolved).ok()?;
        let program = metadata.is_file()
            && metadata.uid() == 0
            && metadata.mode() & 0o022 == 0
            && metadata.mode() & 0o111 != 0;
        trusted_directories(candidate)?;
        trusted_directories(&resolved)?;
        program.then_some(resolved)
    })
}

#[cfg(target_os = "macos")]
fn installed() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    let my_uid = rustix::process::getuid().as_raw();
    // Owned by root or the installing user (for Homebrew), and never writable by others.
    let trusted_directories = |path: &Path, allow_user: bool| -> Option<()> {
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        parent.ancestors().try_for_each(|dir| {
            let metadata = std::fs::symlink_metadata(dir).ok()?;
            let owner_ok = metadata.uid() == 0 || (allow_user && metadata.uid() == my_uid);
            // /Applications is root:admin 0775 on macOS; reject world-writable everywhere.
            let mode_ok = metadata.mode() & 0o002 == 0
                && (metadata.mode() & 0o020 == 0 || dir == Path::new("/Applications"));
            (metadata.is_dir() && owner_ok && mode_ok).then_some(())
        })
    };
    [
        ("/Applications/Tailscale.app/Contents/MacOS/Tailscale", true),
        (
            "/Applications/Tailscale.localized/Tailscale.app/Contents/MacOS/Tailscale",
            true,
        ),
        ("/opt/homebrew/bin/tailscale", true),
        ("/usr/local/bin/tailscale", true),
        ("/usr/bin/tailscale", false),
    ]
    .into_iter()
    .find_map(|(candidate, allow_user)| {
        let candidate = Path::new(candidate);
        let resolved = std::fs::canonicalize(candidate).ok()?;
        let metadata = std::fs::symlink_metadata(&resolved).ok()?;
        let owner_ok = metadata.uid() == 0 || (allow_user && metadata.uid() == my_uid);
        let program = metadata.is_file()
            && owner_ok
            && metadata.mode() & 0o002 == 0
            && metadata.mode() & 0o111 != 0;
        trusted_directories(candidate, allow_user)?;
        trusted_directories(&resolved, allow_user)?;
        program.then_some(resolved)
    })
}

#[cfg(target_os = "windows")]
fn installed() -> Option<PathBuf> {
    // Only administrators can write under Program Files.
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        let path = PathBuf::from(program_files).join("Tailscale\\tailscale.exe");
        if path.is_file() {
            return Some(path);
        }
    }
    windows_service_tailscale_cli()
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn windows_service_tailscale_cli() -> Option<PathBuf> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
        QueryServiceConfigW, SC_MANAGER_CONNECT, SERVICE_QUERY_CONFIG,
    };
    use windows::core::w;

    // SAFETY: Win32 SCM handles are opened and closed in this scope; buffer is sized by QueryServiceConfigW.
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).ok()?;
        let svc = match OpenServiceW(scm, w!("Tailscale"), SERVICE_QUERY_CONFIG) {
            Ok(svc) => svc,
            Err(_) => {
                let _ = CloseServiceHandle(scm);
                return None;
            }
        };
        let mut needed = 0u32;
        let _ = QueryServiceConfigW(svc, None, 0, &mut needed);
        let result = if needed > 0 {
            let mut buf = vec![0u8; needed as usize];
            let cfg = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            if QueryServiceConfigW(svc, Some(cfg), needed, &mut needed).is_ok() {
                let raw = (*cfg).lpBinaryPathName;
                if !raw.is_null() {
                    raw.to_string()
                        .ok()
                        .and_then(|cmd| cli_from_service_binary(&cmd))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        result
    }
}

#[cfg(target_os = "windows")]
fn cli_from_service_binary(command_line: &str) -> Option<PathBuf> {
    let trimmed = command_line.trim();
    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        trimmed.split_whitespace().next()?
    };
    let cli = std::path::Path::new(exe).parent()?.join("tailscale.exe");
    cli.is_file().then_some(cli)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn installed() -> Option<PathBuf> {
    None
}

struct Output {
    /// `None` if it had to be killed or died of a signal.
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a program with a deadline, keeping bounded amounts of what it prints.
fn run(binary: &std::path::Path, args: &[&str], timeout: Duration) -> std::io::Result<Output> {
    let until = Instant::now() + timeout;
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // Without this a console window flashes up when spawned from a GUI process.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    // Readers send what they got: waiting on them must not outlast the
    // deadline, even if something else still holds the pipe.
    let collect = |pipe: Option<Box<dyn Read + Send>>, most: u64| {
        let (sender, receiver) = mpsc::channel();
        if let Some(mut pipe) = pipe {
            thread::spawn(move || {
                let mut all = Vec::new();
                let _ = (&mut pipe).take(most).read_to_end(&mut all);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
                let _ = sender.send(all);
            });
        }
        receiver
    };
    let stdout = collect(
        child.stdout.take().map(|p| Box::new(p) as Box<_>),
        LARGEST_STATUS,
    );
    let stderr = collect(
        child.stderr.take().map(|p| Box::new(p) as Box<_>),
        LARGEST_MESSAGE,
    );
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let receive = |receiver: mpsc::Receiver<Vec<u8>>| {
        let left = until.saturating_duration_since(Instant::now());
        receiver
            .recv_timeout(left.max(Duration::from_millis(200)))
            .unwrap_or_default()
    };
    Ok(Output {
        code,
        stdout: receive(stdout),
        stderr: receive(stderr),
    })
}

/// A message of another program made safe for a one line log entry.
pub(crate) fn one_line(message: &str) -> String {
    let mut line = String::new();
    for c in message.chars() {
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if !line.is_empty() && !line.ends_with(' ') {
                line.push(' ');
            }
        } else if c.is_ascii_graphic() {
            line.push(c);
        }
        if line.len() >= 255 {
            break;
        }
    }
    line.truncate(line.trim_end().len());
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: &str = r#"{
        "BackendState": "Running",
        "Self": {"HostName": "desk", "DNSName": "desk.tail1234.ts.net.",
                 "TailscaleIPs": ["100.64.0.1", "fd7a:115c:a1e0::1"]},
        "Peer": {
            "k1": {"ID": "n1", "HostName": "lap", "DNSName": "lap.tail1234.ts.net.", "OS": "linux",
                   "TailscaleIPs": ["fd7a:115c:a1e0::2", "100.64.0.2"], "Relay": "fra", "Online": true},
            "k2": {"DNSName": "se-mma.mullvad.ts.net.", "OS": ""},
            "k3": {"HostName": 7, "Tags": ["tag:mullvad-exit-node"]},
            "k4": null
        }
    }"#;

    #[test]
    fn parses_status() {
        let status = Status::parse(RUNNING.as_bytes());
        assert!(status.installed && status.running && status.error.is_empty());
        assert_eq!(status.dns_name, "desk.tail1234.ts.net");
        assert_eq!(status.ipv4, Some(Ipv4Addr::new(100, 64, 0, 1)));
        assert_eq!(status.ipv6, Some("fd7a:115c:a1e0::1".parse().unwrap()));
        assert_eq!(status.peers.len(), 3);
        let lap = &status.peers[0];
        assert_eq!((lap.id.as_str(), lap.online), ("n1", true));
        assert!(lap.has_address("100.64.0.2".parse().unwrap()));
        assert_eq!(lap.network_path().as_deref(), Some("relay:fra"));
        assert!(!lap.mullvad_exit_node);
        assert_eq!(status.peers[1].id, "k2");
        assert!(status.peers[1].mullvad_exit_node && status.peers[2].mullvad_exit_node);
    }

    #[test]
    fn reports_what_is_wrong() {
        for text in ["", "[]", "{"] {
            assert_eq!(
                Status::parse(text.as_bytes()).error,
                "Invalid tailscale status JSON"
            );
        }
        let stopped = Status::parse(br#"{"BackendState":"NeedsLogin"}"#);
        assert_eq!(stopped.error, "Tailscale state: NeedsLogin");
        assert!(!stopped.running);
        assert_eq!(Status::parse(b"{}").error, "Tailscale state: stopped");
    }

    #[test]
    fn log_lines_are_single_and_printable() {
        let dirty = "line1\r\n\t\u{1b}[31mred\u{7}\u{7f}\u{9b}2J  line2\n";
        assert_eq!(one_line(dirty), "line1 [31mred2J line2");
        assert_eq!(one_line(&"x".repeat(400)).len(), 255);
    }

    /// Stand-ins for the command, as shell scripts.
    #[cfg(target_os = "linux")]
    mod scripts {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        struct Script(PathBuf);

        impl Script {
            fn new(body: &str) -> Self {
                let name = format!("goshview-ts-{}", crate::token::random_hex::<8>().unwrap());
                let path = std::env::temp_dir().join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
                Self(path)
            }

            fn cli(&self) -> Cli {
                // Another test forking while the script was open for writing
                // makes it "busy" for a moment.
                for _ in 0..100 {
                    match Command::new(&self.0).arg("warm-up").output() {
                        Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        _ => break,
                    }
                }
                Cli::at(&self.0)
            }
        }

        impl Drop for Script {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        #[test]
        fn status_of_a_large_tailnet_with_warnings() {
            let script = Script::new(
                r#"echo "warning: something" >&2
printf '{"BackendState":"Running","Self":{"DNSName":"a.ts.net."},"Peer":{'
i=0
while [ $i -lt 600 ]; do
  printf '"k%d":{"DNSName":"peer%d.ts.net.","OS":"linux","Online":true,"Padding":"%0200d"},' $i $i 0
  i=$((i+1))
done
printf '"last":{}}}'"#,
            );
            let status = script.cli().status();
            assert!(status.running, "{}", status.error);
            assert_eq!(status.peers.len(), 601);
        }

        #[test]
        fn failures() {
            for (body, error) in [
                ("echo nonsense", "Invalid tailscale status JSON"),
                ("echo '{}'; exit 1", "tailscale is not running"),
                ("true", "tailscale is not running"),
                ("exit 127", "Cannot run tailscale CLI"),
            ] {
                let status = Script::new(body).cli().status();
                assert_eq!((status.running, status.installed), (false, true));
                assert_eq!(status.error, error, "{body}");
            }
            let missing = Cli::at("/nonexistent/tailscale").status();
            assert_eq!(missing.error, "Cannot run tailscale CLI");
        }

        #[test]
        fn serving() {
            let script = Script::new(
                r#"[ "$*" = "serve --bg --https=7443 http://127.0.0.1:81" ] && exit 0
[ "$1" = warm-up ] && exit 0
printf 'Serve is not enabled.\nTo enable, visit\n\n' >&2; exit 1"#,
            );
            let cli = script.cli();
            assert_eq!(cli.serve(81, 7443), Ok(()));
            assert_eq!(
                cli.serve(82, 7443),
                Err("Serve is not enabled.\nTo enable, visit".to_owned())
            );
            let silent = Script::new("exit 3");
            assert_eq!(
                silent.cli().serve(1, 2),
                Err("tailscale serve failed (exit 3)".to_owned())
            );
        }

        #[test]
        fn a_hung_command_is_killed() {
            let script = Script::new("[ \"$1\" = warm-up ] && exit 0\nexec sleep 30");
            script.cli();
            let start = Instant::now();
            let output = run(&script.0, &["status"], Duration::from_millis(200)).unwrap();
            assert_eq!(output.code, None);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }
}
