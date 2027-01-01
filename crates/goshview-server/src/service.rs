//! The host as a background user service, so that it can run without a
//! terminal, be stopped, and be launched at login:
//! - Linux: systemd user service (`systemctl --user`)
//! - Windows: detached user process (`host.pid` + named stop event) and
//!   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! - macOS: user LaunchAgent (`~/Library/LaunchAgents/com.goshitsarch.goshview-host.plist`
//!   and `launchctl`)

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
use std::path::PathBuf;

pub const UNIT: &str = "goshview-host.service";

/// Where a user can look when the background host fails to start.
#[cfg(target_os = "linux")]
pub const LOGS: &str = "journalctl --user -u goshview-host";
#[cfg(target_os = "windows")]
pub const LOGS: &str = "%APPDATA%\\goshview\\host.log";
#[cfg(target_os = "macos")]
pub const LOGS: &str = "~/Library/Logs/goshview-host.log";
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub const LOGS: &str = "goshview-host";

/// `goshview-host` beside this program, else whichever the `PATH` has.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn host_program() -> PathBuf {
    let name = if cfg!(windows) {
        "goshview-host.exe"
    } else {
        "goshview-host"
    };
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

#[cfg(target_os = "linux")]
mod platform {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{UNIT, host_program};

    /// Marks a unit as ours to rewrite, unlike one somebody wrote themselves.
    const MARK: &str = "# Written by goshview.";
    /// Where a package would put it.
    const PACKAGED: &str = "/usr/lib/systemd/user";

    pub struct Service {
        pub(super) systemctl: PathBuf,
        /// The user's own units.
        pub(super) units: PathBuf,
        pub(super) packaged: PathBuf,
        /// What the unit runs.
        pub(super) program: PathBuf,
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
            let wanted = super::unit(&self.program)?;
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
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, FILETIME, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, GetExitCodeProcess, GetProcessTimes, INFINITE,
        OpenEventW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, SetEvent, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::PCWSTR;

    use super::host_program;

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE: &str = "goshview-host";
    const STOP_EVENT: &str = "Local\\GoshviewHostStop";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Registers a waiter on the per-session named stop event so `Service::stop()`
    /// can shut down `goshview-host.exe` gracefully without `TerminateProcess`.
    pub fn install_stop_event(on_stop: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let name = wide(STOP_EVENT);
        // SAFETY: `name` is NUL-terminated UTF-16; returned handle is moved to the waiter thread.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) }
            .map_err(|error| io::Error::other(format!("cannot create stop event: {error}")))?;
        let raw = handle.0 as usize;
        thread::Builder::new()
            .name("stop-event".into())
            .spawn(move || {
                let handle = HANDLE(raw as *mut _);
                // SAFETY: `handle` is exclusively owned by this thread until closed below.
                unsafe {
                    let waited = WaitForSingleObject(handle, INFINITE);
                    let _ = CloseHandle(handle);
                    if waited == WAIT_OBJECT_0 {
                        on_stop();
                    }
                }
            })?;
        Ok(())
    }

    pub struct Service {
        pub(super) dir: PathBuf,
        pub(super) program: PathBuf,
        pub(super) run_key: String,
        pub(super) run_value: String,
        pub(super) stop_event: String,
    }

    impl Service {
        /// This user's background host, running the `goshview-host.exe` beside this program.
        pub fn system() -> Self {
            Self {
                dir: crate::settings::default_dir(),
                program: host_program(),
                run_key: RUN_KEY.to_owned(),
                run_value: RUN_VALUE.to_owned(),
                stop_event: STOP_EVENT.to_owned(),
            }
        }

        fn pid_file(&self) -> PathBuf {
            self.dir.join("host.pid")
        }

        fn log_file(&self) -> PathBuf {
            self.dir.join("host.log")
        }

        fn recorded(&self) -> Option<(u32, u64)> {
            let text = fs::read_to_string(self.pid_file()).ok()?;
            let mut parts = text.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let created = parts.next()?.parse().ok()?;
            Some((pid, created))
        }

        pub fn is_running(&self) -> bool {
            let Some((pid, created)) = self.recorded() else {
                return false;
            };
            process_alive(pid, created)
        }

        pub fn starts_at_login(&self) -> bool {
            let subkey = wide(&self.run_key);
            let value = wide(&self.run_value);
            // SAFETY: keys are opened read-only and closed before returning.
            unsafe {
                let mut key = HKEY::default();
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut key,
                )
                .is_err()
                {
                    return false;
                }
                let mut kind = REG_VALUE_TYPE::default();
                let mut len = 0u32;
                let ok = RegQueryValueExW(
                    key,
                    PCWSTR(value.as_ptr()),
                    None,
                    Some(&mut kind),
                    None,
                    Some(&mut len),
                )
                .is_ok();
                let _ = RegCloseKey(key);
                ok && kind == REG_SZ && len > 2
            }
        }

        pub fn start(&self) -> io::Result<()> {
            if self.is_running() {
                return Ok(());
            }
            if !self.program.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("goshview-host not found at {}", self.program.display()),
                ));
            }
            fs::create_dir_all(&self.dir)?;
            let log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.log_file())?;
            let err_log = log.try_clone()?;
            let child = Command::new(&self.program)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(err_log))
                .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                .spawn()
                .map_err(|error| {
                    io::Error::new(error.kind(), format!("cannot start goshview-host: {error}"))
                })?;
            let pid = child.id();
            let created = process_creation_time(pid).unwrap_or(0);
            fs::write(self.pid_file(), format!("{pid} {created}\n"))?;
            Ok(())
        }

        pub fn stop(&self) -> io::Result<()> {
            let Some((pid, created)) = self.recorded() else {
                return Ok(());
            };
            if process_alive(pid, created) {
                signal_event(&self.stop_event);
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if !process_alive(pid, created) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                if process_alive(pid, created) {
                    terminate_matching(pid, created)?;
                }
            }
            let _ = fs::remove_file(self.pid_file());
            Ok(())
        }

        pub fn set_starts_at_login(&self, on: bool) -> io::Result<()> {
            let subkey = wide(&self.run_key);
            let value = wide(&self.run_value);
            if !on {
                // SAFETY: opens HKCU key, deletes the value if present, and closes key.
                unsafe {
                    let mut key = HKEY::default();
                    let open = RegOpenKeyExW(
                        HKEY_CURRENT_USER,
                        PCWSTR(subkey.as_ptr()),
                        Some(0),
                        KEY_SET_VALUE,
                        &mut key,
                    );
                    if open == ERROR_FILE_NOT_FOUND {
                        return Ok(());
                    }
                    if open.is_err() {
                        return Err(io::Error::other(format!(
                            "cannot open startup registry key: {}",
                            open.to_hresult()
                        )));
                    }
                    let del = RegDeleteValueW(key, PCWSTR(value.as_ptr()));
                    let _ = RegCloseKey(key);
                    if del.is_err() && del != ERROR_FILE_NOT_FOUND {
                        return Err(io::Error::other(format!(
                            "cannot remove startup entry: {}",
                            del.to_hresult()
                        )));
                    }
                }
                return Ok(());
            }
            let command = format!("\"{}\"", self.program.display());
            let data = wide(&command);
            // SAFETY: `data` is a NUL-terminated UTF-16 slice; byte length matches `REG_SZ`.
            unsafe {
                let mut key = HKEY::default();
                let created = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    Some(0),
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut key,
                    None,
                );
                if created.is_err() {
                    return Err(io::Error::other(format!(
                        "cannot open startup registry key: {}",
                        created.to_hresult()
                    )));
                }
                let bytes = std::slice::from_raw_parts(
                    data.as_ptr().cast::<u8>(),
                    data.len() * std::mem::size_of::<u16>(),
                );
                let set = RegSetValueExW(key, PCWSTR(value.as_ptr()), Some(0), REG_SZ, Some(bytes));
                let _ = RegCloseKey(key);
                if set.is_err() {
                    return Err(io::Error::other(format!(
                        "cannot write startup entry: {}",
                        set.to_hresult()
                    )));
                }
            }
            Ok(())
        }
    }

    fn filetime_u64(ft: FILETIME) -> u64 {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    }

    fn process_creation_time(pid: u32) -> Option<u64> {
        // SAFETY: handle is opened and closed within this function.
        unsafe {
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let (mut created, mut exit, mut kernel, mut user) = Default::default();
            let ok = GetProcessTimes(proc, &mut created, &mut exit, &mut kernel, &mut user).is_ok();
            let _ = CloseHandle(proc);
            ok.then(|| filetime_u64(created))
        }
    }

    fn process_alive(pid: u32, expected_created: u64) -> bool {
        // SAFETY: handle is opened and closed within this function.
        unsafe {
            let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut code = 0u32;
            let active =
                GetExitCodeProcess(proc, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
            let matches = if expected_created == 0 {
                true
            } else {
                let (mut created, mut exit, mut kernel, mut user) = Default::default();
                GetProcessTimes(proc, &mut created, &mut exit, &mut kernel, &mut user).is_ok()
                    && filetime_u64(created) == expected_created
            };
            let _ = CloseHandle(proc);
            active && matches
        }
    }

    fn signal_event(event_name: &str) {
        let name = wide(event_name);
        // SAFETY: opens existing event by name, signals it, and closes handle.
        unsafe {
            if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) {
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
            }
        }
    }

    fn terminate_matching(pid: u32, expected_created: u64) -> io::Result<()> {
        // SAFETY: verifies process identity before terminating, then waits briefly and closes handle.
        unsafe {
            let Ok(proc) = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                false,
                pid,
            ) else {
                return Ok(());
            };
            let mut should_kill = true;
            if expected_created != 0 {
                let (mut created, mut exit, mut kernel, mut user) = Default::default();
                should_kill =
                    GetProcessTimes(proc, &mut created, &mut exit, &mut kernel, &mut user).is_ok()
                        && filetime_u64(created) == expected_created;
            }
            let result = if should_kill {
                let res = TerminateProcess(proc, 0).map_err(|error| {
                    io::Error::other(format!("cannot stop goshview-host: {error}"))
                });
                if res.is_ok() {
                    let _ = WaitForSingleObject(proc, 2000);
                }
                res
            } else {
                Ok(())
            };
            let _ = CloseHandle(proc);
            result
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::host_program;

    pub(super) const LABEL: &str = "com.goshitsarch.goshview-host";
    const PLIST: &str = "com.goshitsarch.goshview-host.plist";
    const MARK: &str = "<!-- Written by goshview. -->";

    pub struct Service {
        pub(super) launchctl: PathBuf,
        pub(super) agents: PathBuf,
        pub(super) logs: PathBuf,
        pub(super) program: PathBuf,
        pub(super) uid: u32,
    }

    impl Service {
        /// This user's LaunchAgent, running the `goshview-host` beside this program.
        pub fn system() -> Self {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let library = home.join("Library");
            Self {
                launchctl: PathBuf::from("/bin/launchctl"),
                agents: library.join("LaunchAgents"),
                logs: library.join("Logs").join("goshview-host.log"),
                program: host_program(),
                uid: rustix::process::getuid().as_raw(),
            }
        }

        fn domain(&self) -> String {
            format!("gui/{}", self.uid)
        }

        fn target(&self) -> String {
            format!("gui/{}/{LABEL}", self.uid)
        }

        fn plist_path(&self) -> PathBuf {
            self.agents.join(PLIST)
        }

        pub fn is_running(&self) -> bool {
            let Ok(output) = Command::new(&self.launchctl)
                .args(["print", &self.target()])
                .output()
            else {
                return false;
            };
            if !output.status.success() {
                return false;
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout.lines().any(|line| line.trim() == "state = running")
        }

        pub fn starts_at_login(&self) -> bool {
            fs::read_to_string(self.plist_path())
                .is_ok_and(|text| text.contains("<key>RunAtLoad</key>") && text.contains("<true/>"))
        }

        pub fn start(&self) -> io::Result<()> {
            let run_at_login = self.starts_at_login();
            self.install(run_at_login)?;
            let path = self.plist_path();
            let path_str = path
                .to_str()
                .ok_or_else(|| io::Error::other("LaunchAgent path is not UTF-8"))?;
            // Bootstrap if not yet loaded (ignore if already loaded), then kickstart.
            let _ = self.run(&["bootstrap", &self.domain(), path_str]);
            self.run(&["kickstart", &self.target()])
        }

        pub fn stop(&self) -> io::Result<()> {
            let _ = self.run(&["bootout", &self.target()]);
            Ok(())
        }

        pub fn set_starts_at_login(&self, on: bool) -> io::Result<()> {
            let running = self.is_running();
            self.install(on)?;
            if !on && !running {
                let path = self.plist_path();
                if let Ok(there) = fs::read_to_string(&path)
                    && there.contains(MARK)
                {
                    let _ = fs::remove_file(&path);
                }
            }
            Ok(())
        }

        fn install(&self, run_at_load: bool) -> io::Result<()> {
            let path = self.plist_path();
            let wanted = super::launch_agent_plist(&self.program, &self.logs, run_at_load)?;
            match fs::read_to_string(&path) {
                Ok(there) if there == wanted || !there.contains(MARK) => return Ok(()),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::create_dir_all(&self.agents)?;
            if let Some(parent) = Path::new(&self.logs).parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&path, wanted)
        }

        fn run(&self, arguments: &[&str]) -> io::Result<()> {
            let output = Command::new(&self.launchctl)
                .args(arguments)
                .output()
                .map_err(|error| io::Error::new(error.kind(), format!("launchctl: {error}")))?;
            if output.status.success() {
                return Ok(());
            }
            let said = String::from_utf8_lossy(&output.stderr);
            Err(io::Error::other(match said.trim() {
                "" => format!("launchctl {} failed", arguments.join(" ")),
                said => said.to_owned(),
            }))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod platform {
    use std::io;

    pub struct Service;

    impl Service {
        pub fn system() -> Self {
            Self
        }
        pub fn is_running(&self) -> bool {
            false
        }
        pub fn starts_at_login(&self) -> bool {
            false
        }
        pub fn start(&self) -> io::Result<()> {
            Err(io::Error::other(
                "background host service is not supported on this system",
            ))
        }
        pub fn stop(&self) -> io::Result<()> {
            Ok(())
        }
        pub fn set_starts_at_login(&self, _on: bool) -> io::Result<()> {
            Err(io::Error::other(
                "start at login is not supported on this system",
            ))
        }
    }
}

pub use platform::Service;
#[cfg(target_os = "windows")]
pub use platform::install_stop_event;

/// The Linux systemd unit that runs `program`.
#[cfg(target_os = "linux")]
fn unit(program: &Path) -> io::Result<String> {
    const MARK: &str = "# Written by goshview.";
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

/// The macOS LaunchAgent plist that runs `program`.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_plist(program: &Path, log: &Path, run_at_load: bool) -> io::Result<String> {
    let escape = |path: &Path| -> io::Result<String> {
        let text = path
            .to_str()
            .filter(|p| !p.chars().any(char::is_control))
            .ok_or_else(|| io::Error::other("the path of goshview-host cannot go in a plist"))?;
        Ok(text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"))
    };
    let program = escape(program)?;
    let log = escape(log)?;
    let run = if run_at_load { "<true/>" } else { "<false/>" };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!-- Written by goshview. -->
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
    <key>Label</key>
    <string>com.goshitsarch.goshview-host</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
    </array>
    <key>RunAtLoad</key>
    {run}
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_plist_escapes_paths_and_toggles_run_at_load() {
        let plist = launch_agent_plist(
            Path::new("/Applications/gosh & view/goshview-host"),
            Path::new("/Users/me/Library/Logs/goshview-host.log"),
            true,
        )
        .unwrap();
        assert!(plist.contains("<!-- Written by goshview. -->"));
        assert!(plist.contains("<string>/Applications/gosh &amp; view/goshview-host</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));

        let off = launch_agent_plist(
            Path::new("/usr/local/bin/goshview-host"),
            Path::new("/tmp/host.log"),
            false,
        )
        .unwrap();
        assert!(off.contains("<key>RunAtLoad</key>\n    <false/>"));
    }

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use std::fs;
        use std::process::Command;

        use super::*;

        /// A service whose `systemctl` only notes what it was asked.
        fn fake(name: &str) -> (Service, PathBuf) {
            let dir = std::env::temp_dir()
                .join(format!("goshview-service-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let (systemctl, asked) = (dir.join("systemctl"), dir.join("asked"));
            let script = dir.join("script");
            fs::write(
                &script,
                format!("#!/bin/sh\necho \"$*\" >> {}\n", asked.display()),
            )
            .unwrap();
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

    #[cfg(target_os = "windows")]
    #[allow(unsafe_code)]
    mod windows_tests {
        use super::*;
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
        use windows::core::PCWSTR;

        struct RegCleanup(String);

        impl Drop for RegCleanup {
            fn drop(&mut self) {
                let subkey: Vec<u16> = self.0.encode_utf16().chain(std::iter::once(0)).collect();
                // SAFETY: deletes only our temporary test subkey under HKCU.
                unsafe {
                    let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()));
                }
            }
        }

        #[test]
        fn toggles_startup_registry_entry_and_stops_cleanly_when_absent() {
            let subkey = format!("Software\\goshview-test-{}", std::process::id());
            let _cleanup = RegCleanup(subkey.clone());
            let dir = std::env::temp_dir().join(format!("goshview-win-svc-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let service = Service {
                dir: dir.clone(),
                program: dir.join("missing-goshview-host.exe"),
                run_key: subkey,
                run_value: "goshview-host-test".to_owned(),
                stop_event: format!("Local\\GoshviewTestStop-{}", std::process::id()),
            };
            assert!(!service.is_running());
            assert!(!service.starts_at_login());
            service.set_starts_at_login(true).unwrap();
            assert!(service.starts_at_login());
            service.set_starts_at_login(false).unwrap();
            assert!(!service.starts_at_login());
            service.stop().unwrap();
            assert!(service.start().is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
