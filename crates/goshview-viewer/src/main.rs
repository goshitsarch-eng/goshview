//! `goshview`: see and control a computer shared by a goshview or TailRemote
//! host.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
#![deny(unsafe_code)]

use std::sync::Arc;

const HELP: &str = "\
Usage: goshview [address]
       goshview --list

See and control another computer. Without an address, pick a machine found on
your tailnet, or type what its host prints, such as desk.tailnet.ts.net or
http://192.168.1.5:7444/t/TOKEN. A host that asks no token on its local network
needs only its IP address. --list prints the machines found.

The same window shares this computer: start or stop its host, share on the
local network, set a password and wake sleeping computers.

Several computers can be open at once, each in a tab.

While viewing, every key goes to the other computer. With Ctrl+Alt+Shift, Q
disconnects, F switches full screen, T opens another tab, N and P go to the next
and previous one, and K types the password saved for that computer. Elsewhere,
Ctrl+K lists the window's commands and their shortcuts.

Video is decoded on the GPU where VA-API (Linux) or VideoToolbox (macOS) can,
and on the CPU otherwise. Set GOSHVIEW_SOFTWARE_DECODE=1 to keep it on the
CPU.";

fn list() {
    match goshview_client::discover::machines() {
        Ok(machines) => {
            for machine in &machines.found {
                println!("{}\t{}\t{}", machine.name, machine.os, machine.address);
            }
            eprintln!(
                "{} of {} online computers share their screen",
                machines.found.len(),
                machines.asked
            );
        }
        Err(why) => {
            eprintln!("goshview: {why}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let start = std::env::args().nth(1);
    match start.as_deref() {
        Some("-h" | "--help") => return println!("{HELP}"),
        Some("--list") => return list(),
        Some("-V" | "--version") => return println!("goshview {}", env!("CARGO_PKG_VERSION")),
        _ => {}
    }
    goshview_viewer::run(
        Arc::new(goshview_viewer::system::Real),
        goshview_viewer::config::path(),
        start,
    );
}
