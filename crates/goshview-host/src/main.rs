//! `goshview-host`: shares this computer's screen with goshview viewers.

use std::process::ExitCode;

use goshview_server::ServerConfig;

const HELP: &str = "\
Usage: goshview-host [options]

Shares this computer's screen with goshview viewers on your tailnet.

  --port N         Local port to listen on
  --https-port N   Port that `tailscale serve` offers the host on
  --direct         No Tailscale: listen on the local network, behind a token
  --token T        Use this token for direct access
  --bind ADDRESS   With --direct, listen only on this IPv4 address
  --no-serve       Do not run `tailscale serve`
  --allow-local    Accept viewers running on this computer
  --headless       Create a virtual display if there is no monitor
  -h, --help       Show this help
  -V, --version    Show the version";

#[derive(Debug, Default)]
struct Options {
    config: ServerConfig,
    headless: bool,
}

#[derive(Debug)]
enum Command {
    Run(Box<Options>),
    Print(String),
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        let port = |text: String| {
            text.parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or_else(|| format!("not a port: {text}"))
        };
        match arg.as_str() {
            "--port" => options.config.port = port(value()?)?,
            "--https-port" => options.config.https_port = port(value()?)?,
            "--direct" => options.config.direct_mode = true,
            "--token" => options.config.direct_token = Some(value()?),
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
    Ok(Command::Run(Box::new(options)))
}

#[cfg(target_os = "linux")]
fn run(options: Options) -> Result<(), String> {
    use std::sync::{Arc, mpsc};

    use goshview_host::backend::{Desktop, HostBackend};
    use goshview_host::linux::LinuxDesktop;
    use goshview_server::backend::VirtualDisplaySize;
    use goshview_server::{Backend, Server};

    let (stop, stopped) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = stop.send(());
    })
    .map_err(|error| format!("cannot catch signals: {error}"))?;

    let desktop = LinuxDesktop::new();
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

#[cfg(not(target_os = "linux"))]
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
        Err(error) => {
            eprintln!("goshview-host: {error}\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_with(args: &[&str]) -> Result<Options, String> {
        match parse(args.iter().map(|a| (*a).to_owned()))? {
            Command::Run(options) => Ok(*options),
            Command::Print(text) => Err(text),
        }
    }

    #[test]
    fn options_reach_the_server() {
        let options = run_with(&[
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
        ])
        .unwrap();
        let config = options.config;
        assert_eq!((config.port, config.https_port), (8000, 444));
        assert!(config.direct_mode && config.no_serve && config.allow_local_offer);
        assert_eq!(config.direct_token.as_deref(), Some("AB12CD"));
        assert!(config.direct_bind.is_loopback());
        assert!(options.headless);
    }

    #[test]
    fn mistakes_are_refused() {
        for bad in [
            &["--port"][..],
            &["--port", "0"],
            &["--port", "70000"],
            &["up"],
            &["--bind", "127.0.0.1"],
            &["--direct", "--bind", "example.org"],
        ] {
            assert!(run_with(bad).is_err(), "{bad:?}");
        }
    }
}
