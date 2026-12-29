//! Starting the real xdg-desktop-portal and its wlroots backend on the private
//! bus of `tools/headless.sh`, which activates nothing by itself.
//!
//! Also used by goshview-host's tests.

use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

pub fn require_headless() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "run this through tools/headless.sh: it would share your real screen"
    );
}

/// The private session's runtime directory.
pub fn runtime() -> PathBuf {
    require_headless();
    PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"))
}

fn installed(name: &str) -> PathBuf {
    ["/usr/libexec", "/usr/lib", "/usr/lib/xdg-desktop-portal"]
        .into_iter()
        .map(|directory| PathBuf::from(directory).join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("this test needs {name} to be installed"))
}

/// What fills the screen: a wallpaper client for each colour shown, the newest
/// on top.
///
/// `swaymsg output … bg` would do, but it makes sway apply the output's
/// configuration again, on which xdg-desktop-portal-wlr 0.9.0 renegotiates its
/// stream and now and then dies of a protocol error.
#[derive(Default)]
pub struct Wallpaper(Vec<Child>);

impl Wallpaper {
    pub fn show(&mut self, output: &str, [r, g, b]: [u8; 3]) {
        require_headless();
        let colour = format!("#{r:02x}{g:02x}{b:02x}");
        let child = Command::new("swaybg")
            .args(["-o", output, "-c", &colour])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("swaybg runs");
        self.0.push(child);
    }
}

impl Drop for Wallpaper {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A service this test started, stopped again when dropped.
struct Service(Child);

impl Service {
    fn start(command: &mut Command, bus_name: &str, log: &str) -> Self {
        let log = File::create(runtime().join(log)).expect("a log file");
        let child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("a log file"))
            .stderr(log)
            .spawn()
            .expect("the service starts");
        let service = Self(child);
        let status = Command::new("gdbus")
            .args(["wait", "--session", "--timeout", "10", bus_name])
            .status()
            .expect("gdbus runs");
        assert!(status.success(), "{bus_name} did not appear");
        service
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The portal, sharing the output `output` without asking anyone.
pub struct Portals {
    // Stopped in this order.
    _frontend: Service,
    backend: Option<Service>,
}

impl Portals {
    pub fn start(output: &str) -> Self {
        let config = runtime().join("xdg-desktop-portal-wlr.conf");
        std::fs::write(
            &config,
            format!("[screencast]\nchooser_type=none\noutput_name={output}\n"),
        )
        .expect("the backend's configuration");
        let backend = Service::start(
            Command::new(installed("xdg-desktop-portal-wlr"))
                .args(["-l", "DEBUG", "-c"])
                .arg(&config),
            "org.freedesktop.impl.portal.desktop.wlr",
            "xdg-desktop-portal-wlr.log",
        );
        let frontend = Service::start(
            Command::new(installed("xdg-desktop-portal")).arg("-v"),
            "org.freedesktop.portal.Desktop",
            "xdg-desktop-portal.log",
        );
        Self {
            _frontend: frontend,
            backend: Some(backend),
        }
    }

    /// Stops the backend, which also ends what it was streaming.
    #[allow(dead_code)]
    pub fn stop_backend(&mut self) {
        self.backend = None;
    }
}
