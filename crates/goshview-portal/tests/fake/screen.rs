//! A PipeWire video source that behaves as KWin's screencast does: a variable
//! frame rate, the pointer sent beside the picture, buffers that only move the
//! pointer, and rows with padding.

use std::io::Cursor;
use std::mem::size_of;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

pub const WIDTH: u32 = 320;
pub const HEIGHT: u32 = 180;
const STRIDE: u32 = WIDTH * 4 + 32;
pub const CURSOR_SIDE: u32 = 4;

#[derive(Debug, Default, Clone)]
struct State {
    /// Red, green, blue.
    colour: [u8; 3],
    /// Where the pointer is, if it is over this screen.
    pointer: Option<(i32, i32)>,
    send_picture: bool,
    send_bitmap: bool,
    pending: bool,
    /// The most frames a second last agreed on.
    agreed_fps: u32,
}

enum Command {
    Show([u8; 3]),
    Point(Option<(i32, i32)>),
    Quit,
}

pub struct Screen {
    pub node: u32,
    commands: pw::channel::Sender<Command>,
    state: Arc<Mutex<State>>,
    thread: Option<JoinHandle<()>>,
}

impl Screen {
    pub fn start(colour: [u8; 3]) -> Self {
        let state = Arc::new(Mutex::new(State {
            colour,
            send_picture: true,
            send_bitmap: true,
            pending: true,
            ..State::default()
        }));
        let (commands, receiver) = pw::channel::channel();
        let (ready, node) = mpsc::channel();
        let thread = {
            let state = state.clone();
            thread::spawn(move || run(state, receiver, ready).expect("the test screen"))
        };
        let node = node
            .recv_timeout(Duration::from_secs(5))
            .expect("the test screen did not start");
        Self {
            node,
            commands,
            state,
            thread: Some(thread),
        }
    }

    /// Fills the screen with a colour.
    pub fn show(&self, colour: [u8; 3]) {
        let _ = self.commands.send(Command::Show(colour));
    }

    /// Moves the pointer, or takes it off the screen. The picture is not sent
    /// again.
    pub fn point(&self, at: Option<(i32, i32)>) {
        let _ = self.commands.send(Command::Point(at));
    }

    pub fn agreed_fps(&self) -> u32 {
        self.state.lock().unwrap().agreed_fps
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    state: Arc<Mutex<State>>,
    commands: pw::channel::Receiver<Command>,
    ready: mpsc::Sender<u32>,
) -> Result<(), pw::Error> {
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "goshview-test-screen",
        pw::properties::properties! {
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::NODE_NAME => "goshview-test-screen",
        },
    )?;
    let _listener = stream
        .add_local_listener_with_user_data((state.clone(), Some(ready)))
        .state_changed(|stream, (_, ready), _, new| match new {
            pw::stream::StreamState::Paused => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(stream.node_id());
                }
            }
            pw::stream::StreamState::Streaming => {
                let _ = stream.trigger_process();
            }
            _ => {}
        })
        .param_changed(|stream, (state, _), id, param| {
            let Some(param) = param.filter(|_| id == ParamType::Format.as_raw()) else {
                return;
            };
            let mut info = VideoInfoRaw::new();
            info.parse(param).expect("a format");
            {
                let mut state = state.lock().unwrap();
                state.agreed_fps = info.max_framerate().num;
                // New buffers: send everything again.
                state.send_picture = true;
                state.send_bitmap = true;
                state.pending = true;
            }
            let pods = [buffers(), meta_cursor(), meta_header()].map(serialize);
            let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
            stream.update_params(&mut params).expect("buffer params");
        })
        .process(|stream, (state, _)| {
            let mut state = state.lock().unwrap();
            if !state.pending {
                return;
            }
            // SAFETY: queued again below.
            let buffer = unsafe { stream.dequeue_raw_buffer() };
            if buffer.is_null() {
                return;
            }
            // SAFETY: the buffer is ours until queued, and was allocated with
            // the sizes asked for in `buffers` and `meta_cursor`.
            unsafe {
                fill((*buffer).buffer, &state);
                stream.queue_raw_buffer(buffer);
            }
            state.pending = false;
            state.send_picture = false;
            state.send_bitmap = false;
        })
        .register()?;

    let format = serialize(format());
    let mut params = [Pod::from_bytes(&format).expect("a pod")];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // Sends what could not be sent at once, for want of a buffer.
    let timer = main_loop.loop_().add_timer({
        let (stream, state) = (stream.clone(), state.clone());
        move |_| {
            if state.lock().unwrap().pending {
                let _ = stream.trigger_process();
            }
        }
    });
    let tick = Duration::from_millis(10);
    let _ = timer.update_timer(Some(tick), Some(tick));

    let _commands = commands.attach(main_loop.loop_(), {
        let (main_loop, stream) = (main_loop.clone(), stream.clone());
        move |command| {
            {
                let mut state = state.lock().unwrap();
                match command {
                    Command::Quit => {
                        main_loop.quit();
                        return;
                    }
                    Command::Show(colour) => {
                        state.colour = colour;
                        state.send_picture = true;
                    }
                    // The picture of the pointer goes with its arrival, not
                    // with each movement.
                    Command::Point(at) => {
                        state.send_bitmap |= at.is_some() && state.pointer.is_none();
                        state.pointer = at;
                    }
                }
                state.pending = true;
            }
            let _ = stream.trigger_process();
        }
    });
    main_loop.run();
    Ok(())
}

/// # Safety
/// `buffer` must be a dequeued buffer with one mapped block of
/// `STRIDE * HEIGHT` bytes and the metadata asked for.
unsafe fn fill(buffer: *mut spa::sys::spa_buffer, state: &State) {
    // SAFETY: as the caller promises.
    unsafe {
        let data = &mut *(*buffer).datas;
        let chunk = &mut *data.chunk;
        chunk.offset = 0;
        chunk.stride = STRIDE as i32;
        chunk.flags = 0;
        if state.send_picture {
            let bytes =
                std::slice::from_raw_parts_mut(data.data.cast::<u8>(), (STRIDE * HEIGHT) as usize);
            let [r, g, b] = state.colour;
            for row in bytes.as_chunks_mut::<{ STRIDE as usize }>().0 {
                // The padding is another colour, to show if it is read.
                row.fill(0x55);
                for pixel in row[..WIDTH as usize * 4].as_chunks_mut::<4>().0 {
                    pixel.copy_from_slice(&[b, g, r, 0]);
                }
            }
            chunk.size = STRIDE * HEIGHT;
        } else {
            chunk.size = 0;
        }

        let cursor = spa::sys::spa_buffer_find_meta_data(
            buffer,
            spa::sys::SPA_META_Cursor,
            size_of::<spa::sys::spa_meta_cursor>(),
        )
        .cast::<spa::sys::spa_meta_cursor>();
        assert!(!cursor.is_null(), "no cursor metadata was agreed on");
        std::ptr::write_bytes(cursor, 0, 1);
        if let Some((x, y)) = state.pointer {
            (*cursor).id = 1;
            (*cursor).position = spa::sys::spa_point { x, y };
            if state.send_bitmap || state.send_picture {
                (*cursor).bitmap_offset = size_of::<spa::sys::spa_meta_cursor>() as u32;
                let bitmap = cursor.add(1).cast::<spa::sys::spa_meta_bitmap>();
                *bitmap = spa::sys::spa_meta_bitmap {
                    format: spa::sys::SPA_VIDEO_FORMAT_RGBA,
                    size: spa::sys::spa_rectangle {
                        width: CURSOR_SIDE,
                        height: CURSOR_SIDE,
                    },
                    stride: CURSOR_SIDE as i32 * 4,
                    offset: size_of::<spa::sys::spa_meta_bitmap>() as u32,
                };
                let pixels = std::slice::from_raw_parts_mut(
                    bitmap.add(1).cast::<u8>(),
                    (CURSOR_SIDE * CURSOR_SIDE * 4) as usize,
                );
                // White, but half transparent in the lower half, with the
                // colours premultiplied.
                for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let value = if i < pixels_in_half() { 255 } else { 128 };
                    pixel.fill(value);
                }
            }
        }
    }
}

fn pixels_in_half() -> usize {
    (CURSOR_SIDE * CURSOR_SIDE / 2) as usize
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .expect("a pod")
        .0
        .into_inner()
}

fn format() -> Object {
    let rate = |num| Fraction { num, denom: 1 };
    spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Rectangle,
            Rectangle {
                width: WIDTH,
                height: HEIGHT
            }
        ),
        spa::pod::property!(FormatProperties::VideoFramerate, Fraction, rate(0)),
        spa::pod::property!(
            FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            rate(60),
            rate(1),
            rate(144)
        ),
    )
}

fn integer(key: u32, value: u32) -> Property {
    Property::new(key, Value::Int(value as i32))
}

fn buffers() -> Object {
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            integer(spa::sys::SPA_PARAM_BUFFERS_blocks, 1),
            integer(spa::sys::SPA_PARAM_BUFFERS_size, STRIDE * HEIGHT),
            integer(spa::sys::SPA_PARAM_BUFFERS_stride, STRIDE),
            integer(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                1 << spa::sys::SPA_DATA_MemFd,
            ),
        ],
    }
}

fn meta(kind: u32, size: usize) -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
            integer(spa::sys::SPA_PARAM_META_size, size as u32),
        ],
    }
}

fn meta_cursor() -> Object {
    // As Mutter does: one fixed size, room for 384 on a side.
    meta(
        spa::sys::SPA_META_Cursor,
        size_of::<spa::sys::spa_meta_cursor>()
            + size_of::<spa::sys::spa_meta_bitmap>()
            + 384 * 384 * 4,
    )
}

fn meta_header() -> Object {
    meta(
        spa::sys::SPA_META_Header,
        size_of::<spa::sys::spa_meta_header>(),
    )
}
