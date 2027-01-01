//! `goshview-host`: shares this computer's screen with goshview viewers, and
//! manages the host that does.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod commands;

use std::process::ExitCode;

use goshview_server::ServerConfig;

use commands::{DirectAction, report};

const HELP: &str = "\
Usage: goshview-host [up] [options]
       goshview-host COMMAND

Shares this computer's screen with goshview viewers on your tailnet. Without a
command it runs in this terminal.

Commands:
  start               Run in the background as a user service
  stop                Stop that service
  status              Show the address, displays and viewers
  direct on [--port N]
  direct off          Share on the local network too, behind a token, or not
  direct port N       Choose the port for that
  direct rotate-token Make a new token, which signs viewers out
  direct no-token     Let anyone on the local network in without the token
  direct need-token   Ask for the token again
  direct status       Show whether it is on, and its addresses
  direct token        Print the token
  password set        Ask viewers for a password from now on
  password clear      Stop asking for one
  wake NAME|MAC [--broadcast ADDRESS]
                      Wake a sleeping computer that was seen before
  settings            Open the settings window

Options when running:
  --port N            Local port to listen on
  --https-port N      Port that `tailscale serve` offers the host on
  --direct            No Tailscale: listen on the local network, behind a token
  --token T           Use this token for direct access
  --no-token          With --direct, ask the local network for no token
  --bind ADDRESS      With --direct, listen only on this IPv4 address
  --no-serve          Do not run `tailscale serve`
  --allow-local       Accept viewers running on this computer
  --headless          Create a virtual display if there is no monitor
  -h, --help          Show this help
  -V, --version       Show the version";

#[derive(Debug, Default)]
struct Options {
    config: ServerConfig,
    headless: bool,
}

#[derive(Debug)]
enum Command {
    Run(Box<Options>),
    Print(String),
    Start,
    Stop,
    Status,
    Direct(DirectAction),
    SetPassword,
    ClearPassword,
    Wake {
        query: String,
        broadcast: Option<String>,
    },
    Settings,
}

fn port(text: &str) -> Result<u16, String> {
    text.parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| format!("not a port: {text}"))
}

/// The commands, which take nothing but what they name.
fn command(words: &[&str]) -> Option<Result<Command, String>> {
    let done = |command| Some(Ok(command));
    let direct = |action| Some(Ok(Command::Direct(action)));
    match words {
        ["start"] => done(Command::Start),
        ["stop"] => done(Command::Stop),
        ["status"] => done(Command::Status),
        ["settings"] => done(Command::Settings),
        ["password", "set"] => done(Command::SetPassword),
        ["password", "clear"] => done(Command::ClearPassword),
        ["direct", "on"] => direct(DirectAction::On(None)),
        ["direct", "on", "--port", number] => {
            Some(port(number).map(|port| Command::Direct(DirectAction::On(Some(port)))))
        }
        ["direct", "off"] => direct(DirectAction::Off),
        ["direct", "port", number] => {
            Some(port(number).map(|port| Command::Direct(DirectAction::Port(port))))
        }
        ["direct", "rotate-token"] => direct(DirectAction::Rotate),
        ["direct", "no-token"] => direct(DirectAction::Open(true)),
        ["direct", "need-token"] => direct(DirectAction::Open(false)),
        ["direct", "status"] => direct(DirectAction::Status),
        ["direct", "token"] => direct(DirectAction::Token),
        ["wake", query] if !query.starts_with('-') => done(Command::Wake {
            query: (*query).to_owned(),
            broadcast: None,
        }),
        ["wake", query, "--broadcast", address] if !query.starts_with('-') => done(Command::Wake {
            query: (*query).to_owned(),
            broadcast: Some((*address).to_owned()),
        }),
        [
            "start" | "stop" | "status" | "settings" | "password" | "direct" | "wake",
            ..,
        ] => Some(Err(format!("not understood: {}", words.join(" ")))),
        _ => None,
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let args: Vec<String> = args.collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(command) = command(&words) {
        return command;
    }
    let up = words.first() == Some(&"up");
    let mut args = args.into_iter().skip(usize::from(up));
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--port" => options.config.port = port(&value()?)?,
            "--https-port" => options.config.https_port = port(&value()?)?,
            "--direct" => options.config.direct_mode = true,
            "--token" => options.config.direct_token = Some(value()?),
            "--no-token" => options.config.direct_open = true,
            "--bind" => {
                let text = value()?;
                options.config.direct_bind = text
                    .parse()
                    .map_err(|_| format!("not an IPv4 address: {text}"))?;
            }
            "--no-serve" => options.config.no_serve = true,
            "--allow-local" => options.config.allow_local_offer = true,
            "--headless" => options.headless = true,
            "-h" | "--help" => return Ok(Command::Print(HELP.into())),
            "-V" | "--version" => {
                return Ok(Command::Print(format!(
                    "goshview-host {}",
                    env!("CARGO_PKG_VERSION")
                )));
            }
            _ => return Err(format!("unknown option: {arg}")),
        }
    }
    // Ignoring it would leave someone believing they had limited who can reach
    // the host.
    if !options.config.direct_bind.is_unspecified() && !options.config.direct_mode {
        return Err("--bind needs --direct".into());
    }
    if options.config.direct_open && !options.config.direct_mode {
        return Err("--no-token needs --direct".into());
    }
    Ok(Command::Run(Box::new(options)))
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn run(options: Options) -> Result<(), String> {
    use std::sync::{Arc, mpsc};

    use goshview_host::backend::{Desktop, HostBackend};
    use goshview_server::backend::VirtualDisplaySize;
    use goshview_server::{Backend, Server};

    let (stop, stopped) = mpsc::channel();
    let stop_ctrlc = stop.clone();
    let _ = ctrlc::set_handler(move || {
        let _ = stop_ctrlc.send(());
    });
    #[cfg(target_os = "windows")]
    {
        let stop_event = stop.clone();
        if let Err(error) = goshview_server::service::install_stop_event(move || {
            let _ = stop_event.send(());
        }) {
            eprintln!("goshview-host: stop event unavailable: {error}");
        }
    }

    #[cfg(target_os = "linux")]
    let desktop = goshview_host::linux::LinuxDesktop::new();
    #[cfg(target_os = "windows")]
    let desktop = goshview_host::windows::WindowsDesktop::new();
    #[cfg(target_os = "macos")]
    let desktop = goshview_host::macos::MacDesktop::new();

    let mut created = None;
    if options.headless && desktop.displays().is_empty() {
        let size = VirtualDisplaySize {
            width: 1920,
            height: 1080,
            scale: 1,
            refresh_rate: 60,
        };
        let made = desktop
            .create_virtual_display(size)
            .map_err(|error| error.to_string())?;
        created = Some(made.id);
    }

    let (direct, port) = (options.config.direct_mode, options.config.port);
    let backend = Arc::new(HostBackend::new(desktop, options.config.allow_local_offer));
    let server = Server::start(options.config, backend.clone())
        .map_err(|error| format!("cannot listen on port {port}: {error}"))?;
    backend.attach(server.handle());

    println!("goshview-host {} is running", env!("CARGO_PKG_VERSION"));
    if direct {
        // The address holds the access token.
        println!("  Direct access:  {}", server.url());
    } else {
        let url = server.url();
        let error = server.handle().network_error();
        if !url.is_empty() {
            println!("  Viewer address: {url}");
        }
        if !error.is_empty() {
            println!("  Tailscale: {error}");
        }
    }
    match server.has_password() {
        true => println!("  Password:       asked of viewers"),
        false => println!("  Password:       none (`goshview-host password set` asks for one)"),
    }
    println!("Press Ctrl+C to stop.");

    let _ = stopped.recv();
    println!("Stopping.");
    server.stop();
    if let Some(id) = created
        && let Err(error) = backend.remove_virtual_display(&id)
    {
        eprintln!("goshview-host: {error}");
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn run(_options: Options) -> Result<(), String> {
    Err("sharing this system's screen is not implemented yet".into())
}

fn main() -> ExitCode {
    match parse(std::env::args().skip(1)) {
        Ok(Command::Print(text)) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Ok(Command::Run(options)) => match run(*options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("goshview-host: {error}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Start) => report(commands::start()),
        Ok(Command::Stop) => report(commands::stop()),
        Ok(Command::Status) => report(commands::status()),
        Ok(Command::Direct(action)) => report(commands::direct(action)),
        Ok(Command::SetPassword) => report(commands::set_password()),
        Ok(Command::ClearPassword) => report(commands::clear_password()),
        Ok(Command::Wake { query, broadcast }) => report(commands::wake(query, broadcast)),
        Ok(Command::Settings) => report(commands::settings_window()),
        Err(error) => {
            eprintln!("goshview-host: {error}\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|a| (*a).to_owned()))
    }

    fn run_with(args: &[&str]) -> Result<Options, String> {
        match parsed(args)? {
            Command::Run(options) => Ok(*options),
            other => Err(format!("{other:?}")),
        }
    }

    #[test]
    fn options_reach_the_server() {
        let all = [
            "--port",
            "8000",
            "--https-port",
            "444",
            "--direct",
            "--token",
            "AB12CD",
            "--bind",
            "127.0.0.1",
            "--no-serve",
            "--allow-local",
            "--headless",
        ];
        let after_up: Vec<&str> = ["up"].into_iter().chain(all).collect();
        for args in [&all[..], &after_up] {
            let options = run_with(args).unwrap();
            let config = options.config;
            assert_eq!((config.port, config.https_port), (8000, 444));
            assert!(config.direct_mode && config.no_serve && config.allow_local_offer);
            assert_eq!(config.direct_token.as_deref(), Some("AB12CD"));
            assert!(config.direct_bind.is_loopback());
            // Only when asked for.
            assert!(!config.direct_open);
            assert!(options.headless);
        }
    }

    #[test]
    fn going_without_a_token_is_for_direct_mode() {
        let options = run_with(&["--direct", "--no-token"]).unwrap();
        assert!(options.config.direct_open);
        assert!(run_with(&["--no-token"]).is_err());
    }

    #[test]
    fn commands_are_those_of_tailremote() {
        for (args, expected) in [
            (&["start"][..], "Start"),
            (&["stop"], "Stop"),
            (&["status"], "Status"),
            (&["direct", "on"], "Direct(On(None))"),
            (
                &["direct", "on", "--port", "8444"],
                "Direct(On(Some(8444)))",
            ),
            (&["direct", "off"], "Direct(Off)"),
            (&["direct", "port", "8444"], "Direct(Port(8444))"),
            (&["direct", "rotate-token"], "Direct(Rotate)"),
            (&["direct", "no-token"], "Direct(Open(true))"),
            (&["direct", "need-token"], "Direct(Open(false))"),
            (&["direct", "status"], "Direct(Status)"),
            (&["direct", "token"], "Direct(Token)"),
            (&["password", "set"], "SetPassword"),
            (&["password", "clear"], "ClearPassword"),
            (&["wake", "den"], "Wake { query: \"den\", broadcast: None }"),
            (&["settings"], "Settings"),
        ] {
            assert_eq!(format!("{:?}", parsed(args).unwrap()), expected);
        }
    }

    #[test]
    fn mistakes_are_refused() {
        for bad in [
            &["--port"][..],
            &["--port", "0"],
            &["--port", "70000"],
            &["down"],
            &["--bind", "127.0.0.1"],
            &["--direct", "--bind", "example.org"],
            &["--direct", "start"],
            &["start", "--direct"],
            &["direct"],
            &["direct", "port"],
            &["direct", "port", "0"],
            &["wake"],
            &["wake", "--broadcast", "1.2.3.4"],
            // Nor is a password ever an argument, where others could see it.
            &["password", "set", "hunter2"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }
}
