//! What `goshview-host` does besides hosting: managing the service and the
//! settings of one that runs, or that will.

use std::io::{self, BufRead, IsTerminal};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use goshview_proto::api;
use goshview_server::local::{Local, Trouble};
use goshview_server::service::{LOGS, Service};
use goshview_server::settings::{default_dir, valid_direct_port};
use goshview_server::tailscale::{Cli, Tailscale};
use goshview_server::{Settings, direct_urls, token};

/// How long a started service has to answer.
const STARTING: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectAction {
    On(Option<u16>),
    Off,
    Port(u16),
    Rotate,
    /// Whether viewers on the local network need no token.
    Open(bool),
    Status,
    Token,
}

pub fn report(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("goshview-host: {error}");
            ExitCode::FAILURE
        }
    }
}

fn settings() -> Settings {
    Settings::new(default_dir())
}

fn local() -> Local {
    Local::new(settings())
}

fn password_line() -> io::Result<String> {
    Ok(match settings().password_hash()? {
        Some(_) => "asked of viewers".to_owned(),
        None => "none".to_owned(),
    })
}

fn print_status(status: &api::Status) -> io::Result<()> {
    println!("Status:     Running");
    let url = if status.url.is_empty() {
        "(unavailable)"
    } else {
        &status.url
    };
    println!("URL:        {url}");
    if let Some(direct) = &status.direct {
        match direct.enabled {
            true if direct.open => println!(
                "Direct:     enabled (port {}), no token asked of the local network",
                direct.port
            ),
            true => println!("Direct:     enabled (port {})", direct.port),
            false => println!("Direct:     disabled"),
        }
    }
    println!("Password:   {}", password_line()?);
    println!("Displays:   {}", status.displays.len());
    for display in &status.displays {
        println!(
            "  - {} ({}x{} @ {} Hz)",
            display.name, display.pixel_width, display.pixel_height, display.refresh_rate
        );
    }
    match status.sessions.is_empty() {
        true => println!("Sessions:   none"),
        false => println!("Sessions:"),
    }
    for session in &status.sessions {
        println!(
            "  - {} ({}, {}x{} @ {})",
            session.client_ip.as_deref().unwrap_or("unknown"),
            session.connection_state,
            session.width,
            session.height,
            session.fps
        );
    }
    if let Some(error) = &status.last_session_error {
        println!("LastError:  {error}");
    }
    if !status.network_error.is_empty() {
        println!("NetworkError: {}", status.network_error);
    }
    let login = Service::system().starts_at_login();
    println!(
        "At login:   {}",
        if login { "starts" } else { "does not start" }
    );
    Ok(())
}

pub fn status() -> io::Result<()> {
    match local().status() {
        Ok(status) => print_status(&status),
        Err(trouble) if trouble.is_absent() => {
            println!("Status:     Not running (start with: goshview-host start)");
            println!("Password:   {}", password_line()?);
            Err(io::Error::other(trouble))
        }
        Err(trouble) => Err(io::Error::other(trouble)),
    }
}

pub fn start() -> io::Result<()> {
    let local = local();
    match local.status() {
        Ok(status) => return print_status(&status),
        // Ours would only fail to listen, over and over.
        Err(trouble @ (Trouble::OtherHost(_) | Trouble::DirectMode)) => {
            return Err(io::Error::other(trouble));
        }
        Err(_) => {}
    }
    Service::system().start()?;
    let until = Instant::now() + STARTING;
    loop {
        thread::sleep(Duration::from_millis(250));
        match local.status() {
            Ok(status) => return print_status(&status),
            Err(trouble) if Instant::now() >= until => {
                return Err(io::Error::other(format!("{trouble}; see: {LOGS}")));
            }
            Err(_) => {}
        }
    }
}

pub fn stop() -> io::Result<()> {
    Service::system().stop()?;
    // Give it the moment it takes to close its sessions.
    thread::sleep(Duration::from_millis(500));
    match local().status() {
        Err(trouble) if trouble.is_absent() => {
            println!("Stopped.");
            Ok(())
        }
        _ => Err(io::Error::other(
            "a host started from a terminal is still running; stop it there",
        )),
    }
}

fn print_direct(enabled: bool, port: u16, token: &str, open: bool) {
    if !enabled {
        println!("Direct:   disabled");
        return;
    }
    println!("Direct:   enabled (port {port})");
    for url in direct_urls(port, (!open).then_some(token)) {
        println!("URL:      {url}");
    }
    if open {
        println!("Token:    none asked. Anyone on this network who can reach the port");
        println!("          can see and control this computer, unless a password is set.");
    }
}

pub fn direct(action: DirectAction) -> io::Result<()> {
    let change = |enabled, port, rotate_token| api::DirectRequest {
        enabled,
        port,
        rotate_token,
        open: None,
    };
    let request = match action {
        DirectAction::On(port) => Some(change(Some(true), port, false)),
        DirectAction::Off => Some(change(Some(false), None, false)),
        DirectAction::Port(port) => Some(change(None, Some(port), false)),
        DirectAction::Rotate => Some(change(None, None, true)),
        DirectAction::Open(open) => Some(api::DirectRequest {
            open: Some(open),
            ..change(None, None, false)
        }),
        DirectAction::Status | DirectAction::Token => None,
    };
    let stopped = Trouble::is_absent;
    if let Some(request) = request {
        match local().set_direct(request) {
            Ok(now) => print_direct(now.enabled, now.port, &now.token, now.open),
            Err(error) if stopped(&error) => {
                let (enabled, port, token, open) = save_direct(request)?;
                print_direct(enabled, port, &token, open);
                println!("The host is not running; this holds from its next start.");
            }
            Err(error) => return Err(io::Error::other(error)),
        }
        return Ok(());
    }
    let (enabled, port, token, open) = match local().status() {
        Ok(status) => {
            let direct = status.direct.unwrap_or_default();
            (direct.enabled, direct.port, direct.token, direct.open)
        }
        Err(error) if stopped(&error) => {
            let saved = settings().direct();
            (
                saved.enabled.unwrap_or(false),
                saved.port.unwrap_or(api::DEFAULT_DIRECT_PORT),
                saved.token.unwrap_or_default(),
                saved.open.unwrap_or(false),
            )
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    match action {
        DirectAction::Token if token.is_empty() => Err(io::Error::other(
            "no token yet; run `goshview-host direct on` first",
        )),
        DirectAction::Token => {
            println!("{token}");
            Ok(())
        }
        _ => {
            print_direct(enabled, port, &token, open);
            Ok(())
        }
    }
}

/// What a host that is not running finds when it starts.
fn save_direct(request: api::DirectRequest) -> io::Result<(bool, u16, String, bool)> {
    let settings = settings();
    let saved = settings.direct();
    // As the host decides it when nothing was ever saved.
    let enabled = request
        .enabled
        .or(saved.enabled)
        .unwrap_or_else(|| !Cli::system().status().installed);
    let port = match request.port {
        Some(port) => valid_direct_port(port.into(), api::DEFAULT_PORT).ok_or_else(|| {
            io::Error::other("the port must be 1024 to 65535, other than 7442, 7443 and 17581")
        })?,
        None => saved.port.unwrap_or(api::DEFAULT_DIRECT_PORT),
    };
    let token = match saved.token.filter(|_| !request.rotate_token) {
        Some(token) => token,
        None => token::generate()?,
    };
    let open = request.open.or(saved.open).unwrap_or(false);
    settings.save_direct(enabled, port, &token, open)?;
    Ok((enabled, port, token, open))
}

/// A new password, typed twice unseen, or the first line of a pipe.
fn new_password() -> io::Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    let password = rpassword::prompt_password("New password: ")?;
    if rpassword::prompt_password("Again: ")? != password {
        return Err(io::Error::other("the two differ"));
    }
    Ok(password)
}

pub fn set_password() -> io::Result<()> {
    settings().set_password(&new_password()?)?;
    println!("Viewers are asked for this password from now on. Those connected are dropped.");
    Ok(())
}

pub fn clear_password() -> io::Result<()> {
    settings().clear_password()?;
    println!("Viewers are no longer asked for a password.");
    Ok(())
}

pub fn wake(query: String, broadcast: Option<String>) -> io::Result<()> {
    let sent = local()
        .wake(&query, broadcast.as_deref())
        .map_err(io::Error::other)?;
    println!("Wake packet sent via {} ({}).", sent.via, sent.mac);
    Ok(())
}

/// The settings window is the viewer's.
pub fn settings_window() -> io::Result<()> {
    let name = if cfg!(windows) {
        "goshview.exe"
    } else {
        "goshview"
    };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|own| Some(own.parent()?.join(name)))
        .filter(|beside| beside.is_file());
    let mut command = std::process::Command::new(beside.unwrap_or_else(|| name.into()));
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    let status = command
        .status()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot open {name}: {error}")))?;
    match status.success() {
        true => Ok(()),
        false => Err(io::Error::other(format!("{name} {status}"))),
    }
}
