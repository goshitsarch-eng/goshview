//! The clipboard against `wl-copy` and `wl-paste`:
//!
//! ```text
//! tools/headless.sh cargo test -p goshview-input -- --include-ignored
//! ```
#![cfg(target_os = "linux")]

mod support;

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use goshview_input::{Clipboard, Contents, Error, MAX_CLIPBOARD_BYTES};
use support::headless;

const TEXT: &str = "text/plain;charset=utf-8";

fn start_copy(args: &[&str], data: &[u8]) -> Child {
    let mut child = Command::new("wl-copy")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("wl-copy runs");
    child.stdin.take().unwrap().write_all(data).unwrap();
    child
}

/// Copies with `wl-copy` and waits for `clipboard` to hear of it.
fn copy(clipboard: &Clipboard, args: &[&str], data: &[u8]) {
    let seen = clipboard.changes();
    // It leaves a child behind to serve the selection until it is replaced.
    start_copy(args, data).wait().unwrap();
    assert!(clipboard.wait_for_change(seen, Duration::from_secs(5)) > seen);
}

/// What `wl-paste` prints, or `None` if it fails.
fn paste(args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("timeout")
        .args(["10", "wl-paste"])
        .args(args)
        .stderr(Stdio::null())
        .output()
        .expect("wl-paste runs");
    output.status.success().then_some(output.stdout)
}

fn data(mime: &str, data: &[u8]) -> Contents {
    Contents::Data {
        mime: mime.into(),
        data: data.into(),
    }
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn reads_what_another_client_copies() {
    let _seat = headless();
    let clipboard = Clipboard::new().expect("connects");
    let read = |preferred| clipboard.read(preferred).unwrap();

    let text = "héllo 世界 🚀\nsecond line\n";
    copy(&clipboard, &[], text.as_bytes());
    assert_eq!(read(None), data(TEXT, text.as_bytes()));
    assert_eq!(read(None), data(TEXT, text.as_bytes()), "and again");

    let png = b"\x89PNG\r\n\x1a\n\0\0\0\0";
    copy(&clipboard, &["--type", "image/png"], png);
    assert_eq!(read(None), data("image/png", png));

    copy(&clipboard, &["--type", "text/html"], b"<i>x</i>");
    assert_eq!(read(Some("text/html")), data("text/html", b"<i>x</i>"));

    // Not passed off as text.
    copy(&clipboard, &["--type", "image/jpeg"], b"\xff\xd8\xff");
    assert_eq!(read(None), Contents::Other);

    copy(&clipboard, &["--sensitive"], b"hunter2");
    assert_eq!(read(None), Contents::Secret);

    copy(&clipboard, &["--clear"], b"");
    assert_eq!(read(None), Contents::Empty);

    // What is there already when connecting is seen.
    copy(&clipboard, &[], b"before");
    let late = Clipboard::new().unwrap();
    assert_eq!(late.read(None).unwrap(), data(TEXT, b"before"));
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn other_clients_read_what_is_written() {
    let _seat = headless();
    let clipboard = Clipboard::new().expect("connects");

    let text = "né 中\n";
    let seen = clipboard.changes();
    clipboard.write(TEXT, text.into()).unwrap();
    assert!(clipboard.changes() > seen);
    assert_eq!(paste(&["--no-newline"]).unwrap(), text.as_bytes());
    let types = String::from_utf8(paste(&["--list-types"]).unwrap()).unwrap();
    for mime in [TEXT, "text/plain", "TEXT", "STRING", "UTF8_STRING"] {
        assert!(types.lines().any(|line| line == mime), "{mime}: {types}");
    }
    assert_eq!(clipboard.read(None).unwrap(), data(TEXT, text.as_bytes()));

    let png = b"\x89PNG\r\n\x1a\n";
    clipboard.write("image/png", png.to_vec()).unwrap();
    assert_eq!(paste(&["--type", "image/png"]).unwrap(), png);
    assert_eq!(paste(&["--list-types"]).unwrap(), b"image/png\n");

    clipboard.write_html("<b>bold</b>", "bold").unwrap();
    assert_eq!(
        paste(&["--no-newline", "--type", "text/html"]).unwrap(),
        b"<b>bold</b>"
    );
    assert_eq!(
        paste(&["--no-newline", "--type", "text/plain"]).unwrap(),
        b"bold"
    );
    assert_eq!(paste(&["--no-newline"]).unwrap(), b"bold");

    // Another client takes over, and then this one again.
    copy(&clipboard, &[], b"theirs");
    assert_eq!(clipboard.read(None).unwrap(), data(TEXT, b"theirs"));
    clipboard.write(TEXT, b"ours".to_vec()).unwrap();
    assert_eq!(paste(&["--no-newline"]).unwrap(), b"ours");

    drop(clipboard);
    assert_eq!(paste(&[]), None, "the selection goes with its owner");
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn large_data_goes_both_ways() {
    let _seat = headless();
    let clipboard = Clipboard::new().expect("connects");
    let mut large: Vec<u8> = (b'a'..=b'z').cycle().take(MAX_CLIPBOARD_BYTES).collect();

    clipboard.write(TEXT, large.clone()).unwrap();
    assert_eq!(paste(&["--no-newline"]).unwrap(), large);
    assert_eq!(clipboard.read(None).unwrap(), data(TEXT, &large));

    large.push(b'!');
    assert!(matches!(
        clipboard.write(TEXT, large.clone()),
        Err(Error::TooLarge)
    ));
    copy(&clipboard, &[], &large);
    assert!(matches!(clipboard.read(None), Err(Error::TooLarge)));
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn a_stuck_client_holds_nothing_up() {
    let _seat = headless();
    let clipboard = Clipboard::new().expect("connects");

    // One that asks to paste and then takes nothing.
    clipboard.write(TEXT, vec![b'x'; 4 << 20]).unwrap();
    let mut paster = Command::new("wl-paste")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    clipboard.write(TEXT, b"next".to_vec()).unwrap();
    assert_eq!(clipboard.read(None).unwrap(), data(TEXT, b"next"));
    paster.kill().unwrap();
    paster.wait().unwrap();

    // One that offers a selection and then answers nothing.
    let seen = clipboard.changes();
    let mut owner = start_copy(&["--foreground"], b"never sent");
    assert!(clipboard.wait_for_change(seen, Duration::from_secs(5)) > seen);
    let signal = |name: &str| {
        let status = Command::new("kill")
            .args([name, &owner.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    signal("-STOP");
    let read = clipboard.read(None);
    signal("-CONT");
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert!(matches!(read, Err(Error::Timeout)), "{read:?}");
}
