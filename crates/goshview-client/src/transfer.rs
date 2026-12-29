//! Sending files to a host, and fetching the ones it offers.
//!
//! Files go one request each, as the original viewer sends them, so that
//! every host takes them: a folder is sent as the files in it, each with its
//! path from that folder, and as the empty folders nothing else would make.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use goshview_proto::input::ClipboardFile;

use crate::Error;
use crate::host::{Destination, Host, Sending};

/// The folders deep a file may be, which is as deep as hosts take them.
const DEEPEST: usize = 32;

/// The most files and folders sent at once.
const MOST: usize = 20_000;

/// The longest name given to a fetched file, in bytes.
const LONGEST_NAME: usize = 200;

/// How far a transfer has got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub bytes: u64,
    pub of_bytes: u64,
    /// Files finished.
    pub files: usize,
    pub of_files: usize,
}

/// Who is told how a transfer goes, and who may stop it.
#[derive(Clone, Copy)]
pub struct Watch<'a> {
    /// Called often: after every piece read or written.
    pub progress: &'a (dyn Fn(Progress) + Sync),
    /// Set to stop the transfer. What was not finished is not kept.
    pub stop: &'a AtomicBool,
}

#[derive(Debug)]
pub enum TransferError {
    /// It was stopped.
    Stopped,
    /// A file or folder here could not be read or written.
    File {
        path: PathBuf,
        error: io::Error,
    },
    /// More, or deeper, than is sent at once.
    TooMuch,
    Host(Error),
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => f.write_str("stopped"),
            Self::File { path, error } => write!(f, "{}: {error}", path.display()),
            Self::TooMuch => f.write_str("too many files, or folders too deep"),
            Self::Host(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TransferError {}

impl From<Error> for TransferError {
    fn from(error: Error) -> Self {
        Self::Host(error)
    }
}

/// One thing to send.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    path: PathBuf,
    name: String,
    /// Its path from the folder being sent, that folder's name first.
    relative: Option<String>,
    size: u64,
    /// An empty folder.
    folder: bool,
}

/// Sends files, and folders with all that is in them, to where on the host
/// `destination` says. Returns how many files went and where the host put
/// them, by its own account.
pub fn send(
    host: &Host,
    paths: &[PathBuf],
    destination: Destination,
    watch: Watch<'_>,
) -> Result<Progress, TransferError> {
    let items = plan(paths)?;
    let mut progress = Progress {
        of_bytes: items.iter().map(|item| item.size).sum(),
        of_files: items.iter().filter(|item| !item.folder).count(),
        ..Progress::default()
    };
    (watch.progress)(progress);
    let transfer = transfer_id();
    for item in &items {
        if watch.stop.load(Ordering::Acquire) {
            return Err(TransferError::Stopped);
        }
        let sending = Sending {
            name: &item.name,
            relative: item.relative.as_deref(),
            transfer: &transfer,
            destination,
        };
        if item.folder {
            host.make_folder(&sending)?;
            continue;
        }
        let unreadable = |error| TransferError::File {
            path: item.path.clone(),
            error,
        };
        let file = File::open(&item.path).map_err(unreadable)?;
        let before = progress.bytes;
        let mut body = Counted {
            inner: file,
            watch,
            progress: &mut progress,
            failed: None,
        };
        let sent = host.upload(&sending, item.size, &mut body);
        let failed = body.failed.take();
        if watch.stop.load(Ordering::Acquire) {
            return Err(TransferError::Stopped);
        }
        if let Some(error) = failed {
            return Err(unreadable(error));
        }
        sent?;
        // A file that shrank while it was read still counts in full.
        progress.bytes = before + item.size;
        progress.files += 1;
        (watch.progress)(progress);
    }
    Ok(progress)
}

/// Reads a file for a request, counting, and failing once the transfer is
/// stopped: that is what ends the request.
struct Counted<'a, R> {
    inner: R,
    watch: Watch<'a>,
    progress: &'a mut Progress,
    /// Why the file itself could not be read.
    failed: Option<io::Error>,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.watch.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("stopped"));
        }
        match self.inner.read(buffer) {
            Ok(read) => {
                self.progress.bytes += read as u64;
                (self.watch.progress)(*self.progress);
                Ok(read)
            }
            Err(error) => {
                self.failed = Some(io::Error::new(error.kind(), error.to_string()));
                Err(error)
            }
        }
    }
}

/// Lists what sending `paths` means: every file, and every empty folder.
/// Links are left out, wherever they lead.
fn plan(paths: &[PathBuf]) -> Result<Vec<Item>, TransferError> {
    let mut items = Vec::new();
    for path in paths {
        let unreadable = |error| TransferError::File {
            path: path.clone(),
            error,
        };
        let about = fs::symlink_metadata(path).map_err(unreadable)?;
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if about.is_dir() {
            walk(path, &name, 1, &mut items)?;
        } else if about.is_file() {
            items.push(Item {
                path: path.clone(),
                name,
                relative: None,
                size: about.len(),
                folder: false,
            });
        }
        if items.len() > MOST {
            return Err(TransferError::TooMuch);
        }
    }
    Ok(items)
}

fn walk(
    folder: &Path,
    relative: &str,
    depth: usize,
    items: &mut Vec<Item>,
) -> Result<(), TransferError> {
    if depth >= DEEPEST || items.len() > MOST {
        return Err(TransferError::TooMuch);
    }
    let unreadable = |error| TransferError::File {
        path: folder.to_owned(),
        error,
    };
    let mut entries = fs::read_dir(folder)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(unreadable)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    let before = items.len();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let below = format!("{relative}/{name}");
        let about = entry.metadata().map_err(unreadable)?;
        if about.is_dir() {
            walk(&entry.path(), &below, depth + 1, items)?;
        } else if about.is_file() {
            items.push(Item {
                path: entry.path(),
                name,
                relative: Some(below),
                size: about.len(),
                folder: false,
            });
        }
    }
    if items.len() == before {
        let name = relative.rsplit('/').next().unwrap_or(relative).to_owned();
        items.push(Item {
            path: folder.to_owned(),
            name,
            relative: Some(relative.to_owned()),
            size: 0,
            folder: true,
        });
    }
    Ok(())
}

/// A name for everything sent together, unlike any other from here.
fn transfer_id() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!(
        "tr-{:x}-{:x}-{count:x}",
        now.as_millis(),
        now.subsec_nanos() ^ std::process::id()
    )
}

/// Fetches the files a host offered into `folder`, which is made if need be.
/// Nothing there is replaced: a file whose name is taken gets a number after
/// it. Returns where each file is.
pub fn fetch(
    host: &Host,
    files: &[ClipboardFile],
    folder: &Path,
    watch: Watch<'_>,
) -> Result<Vec<PathBuf>, TransferError> {
    let failed = |path: &Path| {
        let path = path.to_owned();
        move |error| TransferError::File { path, error }
    };
    fs::create_dir_all(folder).map_err(failed(folder))?;
    let mut progress = Progress {
        of_bytes: files.iter().map(|file| file.size).sum(),
        of_files: files.len(),
        ..Progress::default()
    };
    (watch.progress)(progress);
    let mut saved = Vec::new();
    for file in files {
        if watch.stop.load(Ordering::Acquire) {
            return Err(TransferError::Stopped);
        }
        let incoming = host.download(&file.token)?;
        // The place is held under the final name while the file arrives under
        // another, so that a half of it is never taken for the whole.
        let (place, path) = reserve(folder, &safe_name(&file.name)).map_err(failed(folder))?;
        drop(place);
        let part = path.with_file_name(format!(".{}.part", transfer_id()));
        let before = progress.bytes;
        let written = write(incoming.reader, &part, watch, &mut progress)
            .and_then(|()| fs::rename(&part, &path));
        if let Err(error) = written {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&path);
            return Err(match watch.stop.load(Ordering::Acquire) {
                true => TransferError::Stopped,
                false => failed(&path)(error),
            });
        }
        progress.bytes = progress.bytes.max(before + file.size);
        progress.files += 1;
        (watch.progress)(progress);
        saved.push(path);
    }
    Ok(saved)
}

fn write(
    mut from: impl Read,
    to: &Path,
    watch: Watch<'_>,
    progress: &mut Progress,
) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(to)?;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        if watch.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("stopped"));
        }
        let read = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        file.write_all(&buffer[..read])?;
        progress.bytes += read as u64;
        (watch.progress)(*progress);
    }
    file.sync_all()
}

/// Makes an empty file in `folder` called `name`, or `name` with the first
/// number after it that is free.
fn reserve(folder: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    for number in 1..=1000 {
        let path = folder.join(match number {
            1 => name.to_owned(),
            _ => format!("{stem} ({number}){extension}"),
        });
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files of that name",
    ))
}

/// A name a host gave, made fit for a file here: no folders, nothing unseen,
/// nothing any system refuses, and not too long.
fn safe_name(given: &str) -> String {
    let leaf = given.rsplit(['/', '\\']).next().unwrap_or_default();
    let unseen = |c: char| {
        c.is_control()
            // The marks that turn the direction of text, and so can hide what
            // a name ends in.
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut name: String = leaf
        .chars()
        .filter(|c| !unseen(*c))
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            other => other,
        })
        .collect();
    name = name.trim().trim_end_matches('.').trim().to_owned();
    if name.len() > LONGEST_NAME {
        // The end stays, for what kind of file it is.
        let extension = match name.rfind('.') {
            Some(dot) if name.len() - dot <= 16 => name.split_off(dot),
            _ => String::new(),
        };
        let mut keep = LONGEST_NAME - extension.len();
        while !name.is_char_boundary(keep) {
            keep -= 1;
        }
        name.truncate(keep);
        name.push_str(&extension);
    }
    match name.as_str() {
        "" | "." | ".." => "file".to_owned(),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for one test, removed afterwards.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("goshview-transfer-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_folder_is_sent_as_its_files_and_its_empty_folders() {
        let folder = Folder::new("plan");
        let top = folder.0.join("Top");
        fs::create_dir_all(top.join("sub/deeper")).unwrap();
        fs::create_dir_all(top.join("empty")).unwrap();
        fs::write(top.join("a.txt"), b"12345").unwrap();
        fs::write(top.join("sub/deeper/b.bin"), b"123").unwrap();
        fs::write(folder.0.join("alone.txt"), b"1").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", top.join("link")).unwrap();

        let items = plan(&[top.clone(), folder.0.join("alone.txt")]).unwrap();
        let seen: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item.name.as_str(),
                    item.relative.as_deref(),
                    item.size,
                    item.folder,
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("a.txt", Some("Top/a.txt"), 5, false),
                ("empty", Some("Top/empty"), 0, true),
                ("b.bin", Some("Top/sub/deeper/b.bin"), 3, false),
                ("alone.txt", None, 1, false),
            ]
        );
        // A folder with nothing in it at all is itself what is sent.
        let bare = folder.0.join("Bare");
        fs::create_dir(&bare).unwrap();
        let items = plan(&[bare]).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].folder && items[0].relative.as_deref() == Some("Bare"));
        // What is not there is said, not skipped.
        let missing = plan(&[folder.0.join("nothing")]);
        assert!(matches!(missing, Err(TransferError::File { .. })));
    }

    #[test]
    fn folders_too_deep_are_refused() {
        let folder = Folder::new("deep");
        let mut path = folder.0.join("Top");
        for _ in 0..DEEPEST {
            path.push("d");
        }
        fs::create_dir_all(&path).unwrap();
        let planned = plan(&[folder.0.join("Top")]);
        assert!(matches!(planned, Err(TransferError::TooMuch)));
    }

    #[test]
    fn names_from_a_host_are_made_safe() {
        assert_eq!(safe_name("report.pdf"), "report.pdf");
        assert_eq!(safe_name("../../.ssh/authorized_keys"), "authorized_keys");
        assert_eq!(safe_name("C:\\Users\\me\\a.txt"), "a.txt");
        assert_eq!(safe_name("a\u{0}b\n.txt"), "ab.txt");
        assert_eq!(safe_name("what?<is>:this*.txt"), "what__is__this_.txt");
        // Text that runs backwards could show "exe.txt" as "txt.exe".
        assert_eq!(safe_name("a\u{202e}txt.exe"), "atxt.exe");
        assert_eq!(safe_name("  spaced.txt. "), "spaced.txt");
        for empty in ["", ".", "..", "/", " . ", "a/.."] {
            assert_eq!(safe_name(empty), "file", "{empty:?}");
        }
        let long = format!("{}.tar.gz", "é".repeat(300));
        let short = safe_name(&long);
        assert!(short.len() <= LONGEST_NAME && short.ends_with(".gz"));
        assert!(short.starts_with("é"));
    }

    #[test]
    fn a_name_that_is_taken_gets_a_number() {
        let folder = Folder::new("reserve");
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name(&reserve(&folder.0, "a.tar.gz").unwrap().1), "a.tar.gz");
        assert_eq!(
            name(&reserve(&folder.0, "a.tar.gz").unwrap().1),
            "a.tar (2).gz"
        );
        assert_eq!(
            name(&reserve(&folder.0, "a.tar.gz").unwrap().1),
            "a.tar (3).gz"
        );
        assert_eq!(name(&reserve(&folder.0, ".hidden").unwrap().1), ".hidden");
        assert_eq!(
            name(&reserve(&folder.0, ".hidden").unwrap().1),
            ".hidden (2)"
        );
        assert_eq!(name(&reserve(&folder.0, "plain").unwrap().1), "plain");
        assert_eq!(name(&reserve(&folder.0, "plain").unwrap().1), "plain (2)");
    }

    #[test]
    fn transfers_have_names_hosts_take() {
        let (one, other) = (transfer_id(), transfer_id());
        assert_ne!(one, other);
        assert!(one.len() <= 48, "{one}");
        assert!(
            one.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }
}
