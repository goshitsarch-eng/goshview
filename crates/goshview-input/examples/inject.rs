//! Moves the pointer and presses keys in the compositor named by
//! `WAYLAND_DISPLAY`, for the end to end test. It refuses to run outside
//! `tools/headless.sh`.
//!
//! Commands: `move X Y` (fractions of the output), `click`, `key CODE`,
//! `down CODE`, `up CODE`, `sleep MILLISECONDS`.

#[cfg(target_os = "linux")]
use goshview_input::{Dispatcher, WaylandInput};
#[cfg(target_os = "linux")]
use goshview_proto::input::{ModifierBits, Position, ViewerMessage};

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("inject drives a Wayland compositor, which only Linux has");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::thread;
    use std::time::Duration;

    if std::env::var_os("GOSHVIEW_HEADLESS").is_none() {
        return Err("run under tools/headless.sh: this would drive your desktop".into());
    }
    let mut sink = WaylandInput::new(None)?;
    let mut dispatcher = Dispatcher::new();
    let mut words = std::env::args().skip(1);
    let mut held = ModifierBits(0);
    let mut position = Position::from_normalized(0.5, 0.5);
    let mut seq = 0;
    let next = |words: &mut dyn Iterator<Item = String>| {
        words.next().ok_or("a command is missing a value")
    };
    while let Some(command) = words.next() {
        let mut messages = Vec::new();
        match command.as_str() {
            "move" => {
                let x: f64 = next(&mut words)?.parse()?;
                let y: f64 = next(&mut words)?.parse()?;
                position = Position::from_normalized(x, y);
                seq += 1;
                messages.push(ViewerMessage::PointerMove {
                    modifiers: held,
                    position,
                    seq,
                });
            }
            "click" | "right-click" => {
                for down in [true, false] {
                    seq += 1;
                    messages.push(ViewerMessage::PointerButton {
                        down,
                        modifiers: held,
                        button: if command == "click" { 0 } else { 2 },
                        position,
                        seq,
                    });
                }
            }
            "key" | "down" | "up" => {
                let code = next(&mut words)?;
                let states: &[bool] = match command.as_str() {
                    "key" => &[true, false],
                    "down" => &[true],
                    _ => &[false],
                };
                for &down in states {
                    if code.starts_with("Shift") {
                        held = ModifierBits(if down { ModifierBits::SHIFT } else { 0 });
                    }
                    messages.push(ViewerMessage::Key {
                        down,
                        modifiers: held,
                        repeat: false,
                        code: code.clone(),
                    });
                }
            }
            "sleep" => {
                thread::sleep(Duration::from_millis(next(&mut words)?.parse()?));
            }
            other => return Err(format!("unknown command {other}").into()),
        }
        for message in messages {
            dispatcher.apply(&message, &mut sink);
            sink.sync()?;
            thread::sleep(Duration::from_millis(30));
        }
    }
    Ok(())
}
