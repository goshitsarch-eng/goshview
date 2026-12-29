//! The host as a systemd user service, so that it can run without a terminal,
//! be stopped, and be launched at login.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT: &str = "goshview-host.service";
/// Marks a unit as ours to rewrite, unlike one somebody wrote themselves.
const MARK: &str = "# Written by goshview.";
/// Where a package would put it.
const PACKAGED: &str = "/usr/lib/systemd/user";

pub struct Service {
    systemctl: PathBuf,
    /// The user's own units.
    units: PathBuf,
    packaged: PathBuf,
    /// What the unit runs.
    program: PathBuf,
}

/// `goshview-host` beside this program, else whichever the `PATH` has.
fn host_program() -> PathBuf {
    let name = "goshview-host";
    std::env::current_exe()
        .ok()
        .and_then(|own| Some(own.parent()?.join(name)))
        .filter(|beside| beside.is_file())
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|directory| directory.join(name))
                .find(|found| found.is_file())
        })
        .unwrap_or_else(|| name.into())
}

impl Service {
    /// This user's, running the `goshview-host` that goes with this program.
    pub fn system() -> Self {
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let config = set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| set("HOME").map(|home| Path::new(&home).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            systemctl: "systemctl".into(),
            units: config.join("systemd").join("user"),
            packaged: PACKAGED.into(),
            program: host_program(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.run(&["is-active", "--quiet", UNIT]).is_ok()
    }

    pub fn starts_at_login(&self) -> bool {
        self.run(&["is-enabled", "--quiet", UNIT]).is_ok()
    }

    pub fn start(&self) -> io::Result<()> {
        self.install()?;
        self.run(&["start", UNIT])
    }

    pub fn stop(&self) -> io::Result<()> {
        self.run(&["stop", UNIT])
    }

    pub fn set_starts_at_login(&self, on: bool) -> io::Result<()> {
        if !on {
            return self.run(&["disable", UNIT]);
        }
        self.install()?;
        // Again, in case the unit now names other targets.
        self.run(&["reenable", UNIT])
    }

    /// Writes the unit, unless there is one that is not ours.
    fn install(&self) -> io::Result<()> {
        if self.packaged.join(UNIT).is_file() {
            return Ok(());
        }
        let path = self.units.join(UNIT);
        let wanted = unit(&self.program)?;
        match fs::read_to_string(&path) {
            Ok(there) if there == wanted || !there.starts_with(MARK) => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::create_dir_all(&self.units)?;
        fs::write(&path, wanted)?;
        self.run(&["daemon-reload"])
    }

    fn run(&self, arguments: &[&str]) -> io::Result<()> {
        let output = Command::new(&self.systemctl)
            .arg("--user")
            .args(arguments)
            .output()
            .map_err(|error| io::Error::new(error.kind(), format!("systemctl: {error}")))?;
        if output.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(match said.trim() {
            "" => format!("systemctl {} failed", arguments.join(" ")),
            said => said.to_owned(),
        }))
    }
}

/// The unit that runs `program`.
fn unit(program: &Path) -> io::Result<String> {
    let program = program
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("the path of goshview-host cannot go in a unit"))?;
    // Quoted, with systemd's specifiers and variables kept from expanding.
    let quoted = program
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    Ok(format!(
        "{MARK}
[Unit]
Description=goshview host
After=graphical-session.target pipewire.service wireplumber.service
PartOf=graphical-session.target
StartLimitIntervalSec=60
StartLimitBurst=10

[Service]
ExecStart=\"{quoted}\"
Restart=on-failure
RestartSec=3
TimeoutStopSec=5

[Install]
WantedBy=graphical-session.target
"
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A service whose `systemctl` only notes what it was asked.
    fn fake(name: &str) -> (Service, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("goshview-service-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (systemctl, asked) = (dir.join("systemctl"), dir.join("asked"));
        let script = dir.join("script");
        fs::write(
            &script,
            format!("#!/bin/sh\necho \"$*\" >> {}\n", asked.display()),
        )
        .unwrap();
        // Written by another process: were it open for writing here, a test
        // starting a program meanwhile would keep it so, and it could not run.
        let installed = Command::new("install")
            .args(["-m", "755"])
            .args([&script, &systemctl])
            .status()
            .unwrap();
        assert!(installed.success());
        let service = Service {
            systemctl,
            units: dir.join("units"),
            packaged: dir.join("packaged"),
            program: "/opt/go sh/100%/goshview-host".into(),
        };
        (service, dir)
    }

    #[test]
    fn writes_its_unit_and_asks_systemd() {
        let (service, dir) = fake("own");
        service.start().unwrap();
        service.start().unwrap();
        service.set_starts_at_login(true).unwrap();
        service.set_starts_at_login(false).unwrap();
        service.stop().unwrap();
        let asked = fs::read_to_string(dir.join("asked")).unwrap();
        assert_eq!(
            asked.lines().collect::<Vec<_>>(),
            [
                "--user daemon-reload",
                "--user start goshview-host.service",
                "--user start goshview-host.service",
                "--user reenable goshview-host.service",
                "--user disable goshview-host.service",
                "--user stop goshview-host.service",
            ]
        );
        let unit = fs::read_to_string(dir.join("units").join(UNIT)).unwrap();
        assert!(
            unit.contains("ExecStart=\"/opt/go sh/100%%/goshview-host\"\n"),
            "{unit}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaves_other_units_alone() {
        let (service, dir) = fake("others");
        let path = dir.join("units").join(UNIT);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[Service]\nExecStart=/mine\n").unwrap();
        service.start().unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("/mine"));

        fs::remove_file(&path).unwrap();
        fs::create_dir_all(dir.join("packaged")).unwrap();
        fs::write(dir.join("packaged").join(UNIT), "").unwrap();
        service.start().unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
