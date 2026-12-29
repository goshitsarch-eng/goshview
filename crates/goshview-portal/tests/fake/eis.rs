//! An EIS server, the compositor's side of libei, that records what arrives.

use std::io::{ErrorKind, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::thread;

use reis::PendingRequestResult;
use reis::eis;
use reis::handshake::EisHandshaker;
use reis::request::{DeviceCapability, EisRequest, EisRequestConverter, Seat};
use rustix::event::{PollFd, PollFlags, poll};

use super::Log;

/// The keymap the keyboard comes with.
const KEYMAP: &str = include_str!("../../../goshview-input/src/us.xkb");

#[derive(Debug, Clone, Default)]
pub struct Devices {
    /// The regions of the absolute pointer: mapping id, x, y, width, height.
    pub regions: Vec<(String, u32, u32, u32, u32)>,
    /// Offers `ei_text`.
    pub text: bool,
}

pub fn serve(socket: UnixStream, devices: Devices, log: Log) {
    thread::spawn(move || run(socket, devices, &log));
}

fn run(socket: UnixStream, devices: Devices, log: &Log) {
    let context = eis::Context::new(socket).expect("an EIS context");
    let readable = || {
        let mut fds = [PollFd::from_borrowed_fd(context.as_fd(), PollFlags::IN)];
        let _ = poll(&mut fds, None);
        match context.read() {
            Ok(_) => true,
            Err(error) => error.kind() == ErrorKind::WouldBlock,
        }
    };
    let next = || loop {
        match context.pending_request() {
            Some(PendingRequestResult::Request(request)) => break Some(request),
            Some(PendingRequestResult::InvalidObject(_)) => {}
            Some(PendingRequestResult::ParseError(error)) => panic!("EIS: {error}"),
            None => break None,
        }
    };

    let mut handshaker = EisHandshaker::new(&context, 1);
    let response = 'handshake: loop {
        assert!(readable(), "the client hung up during the handshake");
        while let Some(request) = next() {
            if let Some(done) = handshaker.handle_request(request).expect("a handshake") {
                break 'handshake done;
            }
        }
        let _ = context.flush();
    };
    let mut converter = EisRequestConverter::new(&context, response, 1);
    let connection = converter.handle().clone();
    let _seat = connection.add_seat(
        Some("seat"),
        DeviceCapability::Pointer
            | DeviceCapability::PointerAbsolute
            | DeviceCapability::Button
            | DeviceCapability::Scroll
            | DeviceCapability::Keyboard
            | DeviceCapability::Text,
    );
    let _ = connection.flush();

    let mut bound = false;
    let mut open = true;
    while open {
        while let Some(request) = next() {
            converter.handle_request(request).expect("a valid request");
        }
        while let Some(request) = converter.next_request() {
            match request {
                EisRequest::Disconnect => open = false,
                EisRequest::Bind(bind) if !bound => {
                    bound = true;
                    add_devices(&bind.seat, &devices);
                }
                EisRequest::DeviceStartEmulating(_) => log.push("eis emulating"),
                EisRequest::PointerMotionAbsolute(e) => {
                    log.push(format!("eis motion {} {}", e.dx_absolute, e.dy_absolute))
                }
                EisRequest::Button(e) => {
                    log.push(format!("eis button {} {}", e.button, e.state as u32))
                }
                EisRequest::ScrollDelta(e) => log.push(format!("eis scroll {} {}", e.dx, e.dy)),
                EisRequest::KeyboardKey(e) => {
                    log.push(format!("eis key {} {}", e.key, e.state as u32));
                }
                EisRequest::TextUtf8(e) => {
                    // The protocol's limit, which this server does not check.
                    assert!(e.text.len() <= 254, "{} bytes of text", e.text.len());
                    log.push(format!("eis text {:?}", e.text));
                }
                _ => {}
            }
        }
        let _ = connection.flush();
        open = open && readable();
    }
    log.push("eis closed");
}

fn add_devices(seat: &Seat, devices: &Devices) {
    let device = |name: &str, capabilities, before: &dyn Fn(&reis::request::Device)| {
        let device = seat.add_device(
            Some(name),
            eis::device::DeviceType::Virtual,
            capabilities,
            |device| before(device),
        );
        device.resumed();
    };
    device(
        "pointer",
        DeviceCapability::PointerAbsolute | DeviceCapability::Button | DeviceCapability::Scroll,
        &|device| {
            for (id, x, y, width, height) in &devices.regions {
                if !id.is_empty() {
                    device.device().region_mapping_id(id);
                }
                device.device().region(*x, *y, *width, *height, 1.0);
            }
        },
    );
    device("keyboard", DeviceCapability::Keyboard.into(), &|device| {
        let file =
            rustix::fs::memfd_create("keymap", rustix::fs::MemfdFlags::CLOEXEC).expect("a memfd");
        let mut file = std::fs::File::from(file);
        file.write_all(KEYMAP.as_bytes()).expect("the keymap");
        file.write_all(&[0]).expect("the keymap");
        let keyboard = device
            .interface::<eis::Keyboard>()
            .expect("a keyboard interface");
        keyboard.keymap(
            eis::keyboard::KeymapType::Xkb,
            KEYMAP.len() as u32 + 1,
            file.as_fd(),
        );
    });
    if devices.text {
        device("text", DeviceCapability::Text.into(), &|_| {});
    }
}
