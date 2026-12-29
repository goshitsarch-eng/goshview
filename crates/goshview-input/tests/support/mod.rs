//! What the compositor tests share. They only run inside `tools/headless.sh`.

use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Every test calls this before connecting to anything, so that none can touch
/// the desktop of whoever runs the tests. It also runs them one at a time: they
/// share a seat.
pub fn headless() -> MutexGuard<'static, ()> {
    static SEAT: Mutex<()> = Mutex::new(());
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
    SEAT.lock().unwrap_or_else(PoisonError::into_inner)
}

#[allow(dead_code)]
pub fn swaymsg(args: &[&str]) {
    let status = Command::new("swaymsg")
        .args(args)
        .stdout(Stdio::null())
        .status()
        .expect("swaymsg runs");
    assert!(status.success(), "swaymsg {args:?}");
}
