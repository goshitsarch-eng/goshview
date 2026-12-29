//! Files on their way to a host or from it, for one session.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use goshview_client::transfer::{self, Progress, TransferError, Watch};
use goshview_client::{Destination, Host};
use goshview_proto::input::ClipboardFile;

use crate::connect::{Event, Events};

/// One lot of files being sent or saved. It goes on by itself, on a thread of
/// its own, and says how it ended with [`Event::Transferred`].
pub struct Transfer {
    sending: bool,
    progress: Arc<Mutex<Progress>>,
    stop: Arc<AtomicBool>,
}

impl Transfer {
    /// Sends files, and folders with all that is in them, to the host's
    /// Downloads folder.
    pub fn send(host: Arc<Host>, paths: Vec<PathBuf>, events: Events) -> Self {
        Self::start(true, events, move |watch| {
            match transfer::send(&host, &paths, Destination::Downloads, watch) {
                Ok(sent) if sent.of_files == 0 => "Sent to the host's Downloads folder".to_owned(),
                Ok(sent) => format!("Sent {} to the host's Downloads folder", files(sent.files)),
                Err(TransferError::Stopped) => {
                    "Stopped. What had already arrived stays on the host.".to_owned()
                }
                Err(error) => format!("Could not send: {error}"),
            }
        })
    }

    /// Saves files the host offered into `folder`.
    pub fn fetch(
        host: Arc<Host>,
        offered: Vec<ClipboardFile>,
        folder: PathBuf,
        events: Events,
    ) -> Self {
        Self::start(false, events, move |watch| {
            let place = folder.file_name().unwrap_or(folder.as_os_str());
            let place = place.to_string_lossy();
            match transfer::fetch(&host, &offered, &folder, watch) {
                Ok(saved) => format!("Saved {} to {place}", files(saved.len())),
                Err(TransferError::Stopped) => "Stopped saving the host's files".to_owned(),
                Err(error) => format!("Could not save the host's files: {error}"),
            }
        })
    }

    fn start(
        sending: bool,
        events: Events,
        work: impl FnOnce(Watch<'_>) -> String + Send + 'static,
    ) -> Self {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped) = (Arc::clone(&progress), Arc::clone(&stop));
        thread::spawn(move || {
            let report = |now: Progress| {
                *shared.lock().unwrap_or_else(PoisonError::into_inner) = now;
            };
            let watch = Watch {
                progress: &report,
                stop: &stopped,
            };
            events.send(Event::Transferred(work(watch)));
        });
        Self {
            sending,
            progress,
            stop,
        }
    }

    /// One that does nothing, for tests of what is shown while one goes on.
    #[cfg(test)]
    pub fn idle() -> Self {
        Self {
            sending: true,
            progress: Arc::default(),
            stop: Arc::default(),
        }
    }

    #[cfg(test)]
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Ends it early. Its last word still comes as an event.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// How far it has got, in a line.
    pub fn line(&self) -> String {
        let now = *self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        line(self.sending, now)
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".to_owned(),
        _ => format!("{count} files"),
    }
}

fn line(sending: bool, now: Progress) -> String {
    let what = if sending { "Sending" } else { "Saving" };
    if now.of_files == 0 && now.of_bytes == 0 {
        return format!("{what} files…");
    }
    let percent = match now.of_bytes {
        0 => 100,
        all => (now.bytes.min(all) * 100 / all).min(99),
    };
    // The file being worked on, not the ones done.
    let current = (now.files + 1).min(now.of_files);
    format!(
        "{what} file {current} of {}  {percent}% of {}",
        now.of_files,
        megabytes(now.of_bytes)
    )
}

fn megabytes(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} kB", bytes.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_how_far_it_is() {
        assert_eq!(line(true, Progress::default()), "Sending files…");
        let half = Progress {
            bytes: 1_500_000,
            of_bytes: 3_000_000,
            files: 1,
            of_files: 3,
        };
        assert_eq!(line(true, half), "Sending file 2 of 3  50% of 3.0 MB");
        assert_eq!(line(false, half), "Saving file 2 of 3  50% of 3.0 MB");
        // Done but for the host's answer, it is not yet called complete.
        let all = Progress {
            bytes: 3_000_000,
            files: 3,
            ..half
        };
        assert_eq!(line(true, all), "Sending file 3 of 3  99% of 3.0 MB");
        let empty = Progress {
            of_files: 1,
            ..Progress::default()
        };
        assert_eq!(line(true, empty), "Sending file 1 of 1  100% of 0 kB");
        assert_eq!(megabytes(999), "1 kB");
        assert_eq!(megabytes(2_500_000_000), "2.50 GB");
        assert_eq!((files(1), files(2)), ("1 file".into(), "2 files".into()));
    }
}
