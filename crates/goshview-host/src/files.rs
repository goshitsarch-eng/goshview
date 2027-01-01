//! Files that viewers send, and files offered to them.
//!
//! What a viewer sends goes to the Downloads folder or the desktop of whoever
//! runs the host, and nowhere else: names and paths come from the network and
//! are trusted for nothing. What is offered is named by a token that only a
//! viewer told of it knows.

use std::collections::VecDeque;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use goshview_proto::api;
use goshview_proto::desktop::{UserFolder, user_folder};
use goshview_proto::input::ClipboardFile;
use goshview_server::Error;
use goshview_server::backend::{Download, Upload};

/// The folders deep a file may be sent, as for the original hosts.
const DEEPEST: usize = 32;
/// The longest name kept, in bytes.
const LONGEST_NAME: usize = 200;
/// The offers remembered: the newest.
const OFFERS: usize = 64;
/// The most files offered at once.
const OFFERED_AT_ONCE: usize = 16;

/// Where sent files go, and what has been offered.
pub struct Files {
    downloads: PathBuf,
    desktop: PathBuf,
    offers: Mutex<VecDeque<Offer>>,
}

struct Offer {
    token: String,
    path: PathBuf,
    name: String,
    identity: Identity,
}

/// What tells a file from another that has taken its name since.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity(u64, u64);

impl Identity {
    #[cfg(unix)]
    fn of(about: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self(about.dev(), about.ino())
    }

    #[cfg(not(unix))]
    fn of(about: &Metadata) -> Self {
        let changed = about
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
        Self(
            about.len(),
            changed.map_or(0, |since| since.as_nanos() as u64),
        )
    }
}

impl Files {
    /// For the folders of whoever runs this.
    pub fn for_user() -> Self {
        Self::in_folders(
            user_folder(UserFolder::Downloads),
            user_folder(UserFolder::Desktop),
        )
    }

    pub fn in_folders(downloads: PathBuf, desktop: PathBuf) -> Self {
        Self {
            downloads,
            desktop,
            offers: Mutex::default(),
        }
    }

    /// Stores one file a viewer sends, or makes one folder.
    pub fn store(&self, upload: &Upload, body: &mut dyn Read) -> Result<api::UploadResult, Error> {
        // Anywhere else a viewer names, the clipboard included, is not
        // somewhere this host puts files.
        let (root, destination) = match upload.destination {
            "desktop" => (&self.desktop, "desktop"),
            _ => (&self.downloads, "downloads"),
        };
        let invalid = || Error::bad_request("Invalid relative path.");
        let mut parts = match &upload.relative_path {
            Some(relative) => split(relative).ok_or_else(invalid)?,
            None => Vec::new(),
        };
        // The end of the path, when there is one, is the name.
        let leaf = match upload.directory {
            true => None,
            false => Some(parts.pop().unwrap_or_else(|| clean(&upload.filename))),
        };
        if upload.directory && parts.is_empty() {
            parts.push(clean(&upload.filename));
        }

        let failed =
            |error: io::Error| Error::internal("File upload failed").with_detail(error.to_string());
        fs::create_dir_all(root).map_err(failed)?;
        let mut folder = root.clone();
        for part in &parts {
            folder.push(part);
            match fs::symlink_metadata(&folder) {
                Ok(about) if about.is_dir() => {}
                // A link, or a file: not a folder to write into.
                Ok(_) => return Err(invalid()),
                Err(_) => fs::create_dir(&folder).map_err(failed)?,
            }
        }
        let below = |name: &str| {
            let mut path = parts.join("/");
            if !path.is_empty() && !name.is_empty() {
                path.push('/');
            }
            path + name
        };
        let Some(leaf) = leaf else {
            return Ok(api::UploadResult {
                name: parts.last().cloned().unwrap_or_default(),
                path: below(""),
                destination: destination.to_owned(),
                size: 0,
            });
        };

        let (place, path) = reserve(&folder, &leaf).map_err(failed)?;
        drop(place);
        let part = path.with_file_name(format!(".goshview-{}.part", stamp()));
        let written = write(body, &part).and_then(|size| {
            fs::rename(&part, &path)?;
            Ok(size)
        });
        let size = written.map_err(|error| {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&path);
            failed(error)
        })?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or(leaf);
        Ok(api::UploadResult {
            path: below(&name),
            name,
            destination: destination.to_owned(),
            size,
        })
    }

    /// Offers files to viewers: the plain files among `paths` that hold
    /// something, the first few of them. `token` makes each a name nobody can
    /// guess.
    pub fn offer(
        &self,
        paths: &[PathBuf],
        mut token: impl FnMut() -> io::Result<String>,
    ) -> Vec<ClipboardFile> {
        let mut offered = Vec::new();
        let mut offers = self.offers.lock().unwrap_or_else(PoisonError::into_inner);
        for path in paths {
            if offered.len() == OFFERED_AT_ONCE {
                break;
            }
            let Ok(about) = fs::symlink_metadata(path) else {
                continue;
            };
            let (Some(name), true) = (path.file_name(), about.is_file() && about.len() > 0) else {
                continue;
            };
            let identity = Identity::of(&about);
            // Offered before and unchanged, it keeps its token.
            let known = offers
                .iter()
                .find(|offer| offer.path == *path && offer.identity == identity);
            let token = match known {
                Some(offer) => offer.token.clone(),
                None => {
                    let Ok(token) = token() else {
                        continue;
                    };
                    offers.push_back(Offer {
                        token: token.clone(),
                        path: path.clone(),
                        name: name.to_string_lossy().into_owned(),
                        identity,
                    });
                    token
                }
            };
            offered.push(ClipboardFile {
                size: about.len(),
                token,
                name: name.to_string_lossy().into_owned(),
            });
        }
        while offers.len() > OFFERS {
            offers.pop_front();
        }
        offered
    }

    /// Opens an offered file, if it is still the file that was offered.
    pub fn open(&self, token: &str) -> Result<Download, Error> {
        let gone = || Error::not_found("File is no longer available.");
        let (path, name, identity) = {
            let offers = self.offers.lock().unwrap_or_else(PoisonError::into_inner);
            let offer = offers.iter().find(|offer| offer.token == token);
            let offer = offer.ok_or_else(gone)?;
            (offer.path.clone(), offer.name.clone(), offer.identity)
        };
        let linked = fs::symlink_metadata(&path).map_err(|_| gone())?;
        if !linked.is_file() {
            return Err(gone());
        }
        let file = File::open(&path).map_err(|_| gone())?;
        // Asked of the open file, so that nothing can change in between.
        let about = file.metadata().map_err(|_| gone())?;
        if !about.is_file() || Identity::of(&about) != identity {
            return Err(gone());
        }
        let size = about.len();
        Ok(Download {
            name,
            size,
            reader: Box::new(file.take(size)),
        })
    }
}

/// The files a clipboard's `text/uri-list` names on this computer.
pub fn listed(uri_list: &str) -> Vec<PathBuf> {
    uri_list
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let rest = line.strip_prefix("file://")?;
            // Before the path there may be this computer's name, or nothing.
            let path = &rest[rest.find('/')?..];
            let host = &rest[..rest.len() - path.len()];
            (host.is_empty() || host == "localhost").then_some(path)
        })
        .filter_map(|path| {
            let mut bytes = Vec::with_capacity(path.len());
            let mut rest = path.bytes();
            while let Some(byte) = rest.next() {
                bytes.push(match byte {
                    b'%' => {
                        let digits = [rest.next()?, rest.next()?];
                        u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?
                    }
                    plain => plain,
                });
            }
            let path = String::from_utf8(bytes).ok()?;
            (!path.contains('\0')).then(|| PathBuf::from(path))
        })
        .collect()
}

/// The parts of a path a viewer sent, each made fit for a name here. `None`
/// for a path that tries to leave where it is put, or goes too deep.
fn split(relative: &str) -> Option<Vec<String>> {
    let parts: Vec<&str> = relative.split(['/', '\\']).collect();
    let plain = |part: &&str| !part.is_empty() && *part != "." && *part != "..";
    if parts.is_empty() || parts.len() > DEEPEST || !parts.iter().all(plain) {
        return None;
    }
    Some(parts.into_iter().map(clean).collect())
}

/// A name from the network made fit for a file here: no folders, nothing
/// unseen, and not too long.
fn clean(given: &str) -> String {
    let leaf = given.rsplit(['/', '\\']).next().unwrap_or_default();
    let unseen = |c: char| {
        c.is_control()
            // The marks that turn the direction of text, and so can hide what
            // a name ends in.
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut name: String = leaf.chars().filter(|c| !unseen(*c)).collect();
    name = name.trim().to_owned();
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

/// Makes an empty file in `folder` called `name`, or `name` with the first
/// number after it that is free. A link of that name counts as taken.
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

/// Writes all of `from` to a new file. A read that fails is an upload cut off.
fn write(from: &mut dyn Read, to: &Path) -> io::Result<u64> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(to)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut size = 0;
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        file.write_all(&buffer[..read])?;
        size += read as u64;
    }
    file.flush()?;
    Ok(size)
}

/// Something to tell this host's unfinished files apart by.
fn stamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{count:x}", now.as_nanos(), std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Folders of its own for one test, removed afterwards.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> (Self, Files) {
            let path =
                std::env::temp_dir().join(format!("goshview-files-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            let files = Files::in_folders(path.join("Downloads"), path.join("Desktop"));
            (Self(path), files)
        }

        fn read(&self, below: &str) -> String {
            fs::read_to_string(self.0.join(below)).unwrap()
        }

        /// Every file under this, links included, sorted.
        fn all(&self) -> Vec<String> {
            fn walk(folder: &Path, root: &Path, found: &mut Vec<String>) {
                for entry in fs::read_dir(folder).unwrap().flatten() {
                    let path = entry.path();
                    if entry.file_type().unwrap().is_dir() {
                        walk(&path, root, found);
                    } else {
                        let below = path.strip_prefix(root).unwrap();
                        // The expected inventories use '/' on every platform.
                        // A literal backslash remains part of a Unix filename.
                        found.push(
                            below
                                .to_string_lossy()
                                .replace(std::path::MAIN_SEPARATOR, "/"),
                        );
                    }
                }
            }
            let mut found = Vec::new();
            walk(&self.0, &self.0, &mut found);
            found.sort();
            found
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn upload(filename: &str, relative: Option<&str>) -> Upload {
        Upload {
            filename: filename.to_owned(),
            relative_path: relative.map(str::to_owned),
            transfer_id: Some("tr-1".to_owned()),
            destination: "downloads",
            destination_path: None,
            directory: false,
        }
    }

    #[test]
    fn a_file_goes_to_downloads_and_never_replaces_another() {
        let (home, files) = Home::new("store");
        let first = files
            .store(&upload("a.txt", None), &mut &b"one"[..])
            .unwrap();
        assert_eq!(
            (
                first.name.as_str(),
                first.path.as_str(),
                first.destination.as_str(),
                first.size
            ),
            ("a.txt", "a.txt", "downloads", 3)
        );
        let second = files
            .store(&upload("a.txt", None), &mut &b"second"[..])
            .unwrap();
        assert_eq!((second.name.as_str(), second.size), ("a (2).txt", 6));
        assert_eq!(home.read("Downloads/a.txt"), "one");
        assert_eq!(home.read("Downloads/a (2).txt"), "second");

        let desktop = Upload {
            destination: "desktop",
            ..upload("b.txt", None)
        };
        let third = files.store(&desktop, &mut &b"3"[..]).unwrap();
        assert_eq!(third.destination, "desktop");
        assert_eq!(home.read("Desktop/b.txt"), "3");
        // The clipboard and other folders are not places this host puts files.
        let elsewhere = Upload {
            destination: "folder",
            destination_path: Some("/etc".to_owned()),
            ..upload("c.txt", None)
        };
        assert_eq!(
            files.store(&elsewhere, &mut &b"4"[..]).unwrap().destination,
            "downloads"
        );
        assert_eq!(
            home.all(),
            [
                "Desktop/b.txt",
                "Downloads/a (2).txt",
                "Downloads/a.txt",
                "Downloads/c.txt"
            ]
        );
    }

    #[test]
    fn a_folder_arrives_as_its_files_and_empty_folders() {
        let (home, files) = Home::new("folder");
        let file = upload("ignored.txt", Some("Top/sub/a.txt"));
        let stored = files.store(&file, &mut &b"a"[..]).unwrap();
        assert_eq!(
            (stored.name.as_str(), stored.path.as_str()),
            ("a.txt", "Top/sub/a.txt")
        );
        // Windows separates with the other stroke.
        let file = upload("b.txt", Some("Top\\sub\\b.txt"));
        files.store(&file, &mut &b"b"[..]).unwrap();
        let empty = Upload {
            directory: true,
            ..upload("empty", Some("Top/empty"))
        };
        let made = files.store(&empty, &mut io::empty()).unwrap();
        assert_eq!(
            (made.name.as_str(), made.path.as_str(), made.size),
            ("empty", "Top/empty", 0)
        );
        assert!(home.0.join("Downloads/Top/empty").is_dir());
        assert_eq!(
            home.all(),
            ["Downloads/Top/sub/a.txt", "Downloads/Top/sub/b.txt"]
        );
    }

    #[test]
    fn paths_that_leave_the_folder_are_refused() {
        let (home, files) = Home::new("escape");
        fs::create_dir_all(home.0.join("Downloads")).unwrap();
        fs::create_dir_all(home.0.join("outside")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(home.0.join("outside"), home.0.join("Downloads/link")).unwrap();
        let deep = vec!["d"; DEEPEST + 1].join("/");
        for path in [
            "../a.txt",
            "Top/../../a.txt",
            "/etc/passwd",
            "Top//a.txt",
            "./a.txt",
            "..\\a.txt",
            "",
            "link/a.txt",
            deep.as_str(),
        ] {
            if cfg!(not(unix)) && path.starts_with("link") {
                continue;
            }
            let refused = files.store(&upload("a.txt", Some(path)), &mut &b"x"[..]);
            assert!(refused.is_err(), "{path:?} was stored");
        }
        // A name is only ever its last part.
        let stored = files
            .store(&upload("../../evil.txt", None), &mut &b"x"[..])
            .unwrap();
        assert_eq!(stored.name, "evil.txt");
        // A name that is a link is taken, not written through.
        #[cfg(unix)]
        {
            let target = home.0.join("outside/target.txt");
            fs::write(&target, "kept").unwrap();
            std::os::unix::fs::symlink(&target, home.0.join("Downloads/t.txt")).unwrap();
            let stored = files
                .store(&upload("t.txt", None), &mut &b"new"[..])
                .unwrap();
            assert_eq!(stored.name, "t (2).txt");
            assert_eq!(fs::read_to_string(&target).unwrap(), "kept");
        }
        let all = home.all();
        assert!(
            all.iter()
                .all(|path| !path.starts_with("outside") || path == "outside/target.txt"),
            "{all:?}"
        );
        assert!(!home.0.join("a.txt").exists());
    }

    /// A body that fails part of the way, as a connection that drops does.
    struct CutOff(usize);

    impl Read for CutOff {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::other("cut off"));
            }
            let read = self.0.min(buffer.len());
            buffer[..read].fill(b'x');
            self.0 -= read;
            Ok(read)
        }
    }

    #[test]
    fn an_upload_cut_off_leaves_nothing_behind() {
        let (home, files) = Home::new("cut");
        assert!(
            files
                .store(&upload("big.bin", None), &mut CutOff(100_000))
                .is_err()
        );
        assert_eq!(home.all(), Vec::<String>::new());
    }

    #[test]
    fn offered_files_are_fetched_by_their_tokens_only() {
        let (home, files) = Home::new("offer");
        let (plain, empty) = (home.0.join("plain.txt"), home.0.join("empty.txt"));
        fs::write(&plain, "offered").unwrap();
        fs::write(&empty, "").unwrap();
        let mut count = 0;
        let mut token = || {
            count += 1;
            Ok(format!("{count:064x}"))
        };
        let paths = [plain.clone(), empty, home.0.clone(), home.0.join("missing")];
        let offered = files.offer(&paths, &mut token);
        assert_eq!(offered.len(), 1);
        assert_eq!(
            (offered[0].name.as_str(), offered[0].size),
            ("plain.txt", 7)
        );
        // Offered again, it is the same offer.
        assert_eq!(files.offer(&paths, &mut token), offered);

        let mut download = files.open(&offered[0].token).expect("the file");
        assert_eq!((download.name.as_str(), download.size), ("plain.txt", 7));
        let mut text = String::new();
        download.reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "offered");
        assert!(files.open(&format!("{:064x}", 99)).is_err());

        // Another file under the same name is not the one that was offered.
        fs::remove_file(&plain).unwrap();
        fs::write(home.0.join("other.txt"), "secret!").unwrap();
        fs::rename(home.0.join("other.txt"), &plain).unwrap();
        #[cfg(unix)]
        assert!(files.open(&offered[0].token).is_err());
    }

    #[test]
    fn a_clipboard_list_names_the_files_of_this_computer() {
        let list = "# copied\r\nfile:///home/me/a%20b.txt\r\nfile://localhost/tmp/c.bin\n\
                    file://elsewhere/tmp/d\nhttps://example.com/e\nfile:///bad%zz\n/plain/path\n";
        assert_eq!(
            listed(list),
            [
                PathBuf::from("/home/me/a b.txt"),
                PathBuf::from("/tmp/c.bin")
            ]
        );
        assert!(listed("").is_empty());
    }
}
