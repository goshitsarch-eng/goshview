//! Running `swaymsg` and `hyprctl` with a time and output limit.

use std::ffi::OsString;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::Error;

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_OUTPUT: usize = 1024 * 1024;

/// A command-line tool: the program and the arguments it always gets.
#[derive(Debug, Clone)]
pub(crate) struct Tool {
    program: OsString,
    prefix: Vec<OsString>,
    timeout: Duration,
}

impl Tool {
    pub(crate) fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            prefix: Vec::new(),
            timeout: TIMEOUT,
        }
    }

    /// Runs a shell script in place of the real tool.
    #[cfg(test)]
    pub(crate) fn script(path: &std::path::Path) -> Self {
        Self {
            program: "/bin/sh".into(),
            prefix: vec![path.into()],
            timeout: TIMEOUT,
        }
    }

    /// Returns what the tool printed, if it exited successfully in time.
    pub(crate) fn run(&self, args: &[&str]) -> Result<String, Error> {
        let what = || {
            let mut line = self.program.to_string_lossy().into_owned();
            for arg in args {
                line.push(' ');
                line.push_str(arg);
            }
            line
        };
        let fail = |why: String| Error::Command(format!("{}: {why}", what()));

        let mut child = Command::new(&self.program)
            .args(&self.prefix)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| fail(e.to_string()))?;

        let result = collect(&mut child, Instant::now() + self.timeout);
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result.map_err(fail)
    }
}

fn collect(child: &mut Child, deadline: Instant) -> Result<String, String> {
    let mut pipe = child.stdout.take().ok_or("no stdout")?;
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timed out".into());
        }
        let left = Timespec::try_from(left).map_err(|e| e.to_string())?;
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&left)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(e) => return Err(e.to_string()),
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if data.len() + n > MAX_OUTPUT => return Err("too much output".into()),
            Ok(n) => data.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => break,
            Some(status) => return Err(status.to_string()),
            None if Instant::now() >= deadline => return Err("timed out".into()),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(timeout_ms: u64) -> Tool {
        Tool {
            program: "/bin/sh".into(),
            prefix: vec!["-c".into()],
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    #[test]
    fn returns_output_of_a_successful_command() {
        assert_eq!(sh(2000).run(&["echo hello"]).unwrap(), "hello\n");
    }

    #[test]
    fn a_nonzero_exit_is_an_error() {
        assert!(sh(2000).run(&["echo partial; exit 2"]).is_err());
    }

    #[test]
    fn a_missing_program_is_an_error() {
        assert!(Tool::new("/nonexistent/tool").run(&[]).is_err());
    }

    #[test]
    fn a_hung_command_is_killed() {
        let started = Instant::now();
        assert!(sh(100).run(&["exec sleep 30"]).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_command_that_closes_stdout_and_hangs_is_killed() {
        let started = Instant::now();
        assert!(sh(100).run(&["exec sleep 30 >&-"]).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn unbounded_output_is_an_error() {
        let error = sh(2000).run(&["exec cat /dev/zero"]).unwrap_err();
        assert!(error.to_string().contains("too much output"), "{error}");
    }
}
