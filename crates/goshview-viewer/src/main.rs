//! `goshview`: see and control a computer shared by a goshview or TailRemote
//! host.
#![deny(unsafe_code)]

mod app;
mod config;
mod input;
mod keyboard;
mod session;
mod share;
mod sound;
mod text;
mod ui;
mod video;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};

const HELP: &str = "\
Usage: goshview [address]
       goshview --list

See and control another computer. Without an address, pick a machine found on
your tailnet, or type what its host prints, such as desk.tailnet.ts.net or
http://192.168.1.5:7444/t/TOKEN. --list prints the machines found.

The same window shares this computer: start or stop its host, share on the
local network, set a password and wake sleeping computers.

Video is decoded on the GPU where VA-API can, and on the CPU otherwise. Set
GOSHVIEW_SOFTWARE_DECODE=1 to keep it on the CPU.";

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
    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1100.), px(700.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("goshview".into()),
                ..Default::default()
            }),
            app_id: Some("goshview".into()),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            cx.new(|cx| app::Root::new(start, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
