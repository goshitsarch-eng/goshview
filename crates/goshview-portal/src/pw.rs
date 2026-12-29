//! One PipeWire video stream, read on a thread of its own.
//!
//! The newest picture and the pointer are left in a [`Mailbox`]; buffers go
//! back to PipeWire as soon as they are copied, so the compositor is never
//! kept waiting by a slow encoder. Only shared memory is asked for, so no
//! GPU is touched.

use std::collections::BTreeMap;
use std::io::Cursor as Bytes;
use std::mem::size_of;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use goshview_media::PixelFormat;
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::Error;
use crate::bus::lock;
use crate::cursor::{Cursor, MAX_CURSOR};

const MAX_SIDE: u32 = 16384;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A picture, its rows packed without padding.
#[derive(Debug, Clone)]
pub(crate) struct Image {
    pub data: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub at: Instant,
}

/// The newest of what the stream has sent.
#[derive(Debug, Default)]
pub(crate) struct Mailbox {
    pub image: Option<Image>,
    /// Counts the pictures.
    pub image_serial: u64,
    pub cursor: Cursor,
    /// Counts the changes to the pointer.
    pub cursor_serial: u64,
    pub cursor_at: Option<Instant>,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub mailbox: Mutex<Mailbox>,
    /// Something was put in the mailbox.
    pub arrived: Condvar,
}

impl Shared {
    fn fail(&self, error: impl Into<String>) {
        lock(&self.mailbox)
            .error
            .get_or_insert_with(|| error.into());
        self.arrived.notify_all();
    }
}

enum Command {
    SetMaxFps(u32),
    Quit,
}

/// The stream's thread. Dropping it disconnects.
pub(crate) struct VideoStream {
    pub shared: Arc<Shared>,
    commands: pw::channel::Sender<Command>,
    thread: Option<JoinHandle<()>>,
    rates: Mutex<Rates>,
}

/// The frame rates the holders of a stream want.
#[derive(Default)]
struct Rates {
    next: u64,
    wanted: BTreeMap<u64, u32>,
    /// What the compositor was last asked for.
    current: u32,
}

/// One capture's hold on a stream.
///
/// Captures of one screen share a stream. A second consumer of the same node
/// would see nothing until the screen next changed.
pub(crate) struct Subscription {
    stream: Arc<VideoStream>,
    id: u64,
}

impl Subscription {
    pub fn shared(&self) -> &Shared {
        &self.stream.shared
    }

    pub fn set_max_fps(&self, fps: u32) {
        self.stream.want(self.id, Some(fps));
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stream.want(self.id, None);
    }
}

impl VideoStream {
    /// Connects to node `node` over `remote`, asking for at most `max_fps`
    /// pictures a second.
    pub fn start(remote: OwnedFd, node: u32, max_fps: u32) -> Result<Self, Error> {
        let shared = Arc::new(Shared::default());
        let (commands, receiver) = pw::channel::channel();
        let (ready, connected) = mpsc::channel();
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("goshview-pipewire".into())
                .spawn(move || {
                    if let Err(error) = run(remote, node, max_fps, &shared, receiver, &ready) {
                        let _ = ready.send(Err(error.to_string()));
                        shared.fail(error.to_string());
                    }
                })
                .map_err(|e| Error::PipeWire(e.to_string()))?
        };
        let stream = Self {
            shared,
            commands,
            thread: Some(thread),
            rates: Mutex::new(Rates {
                current: max_fps,
                ..Rates::default()
            }),
        };
        match connected.recv_timeout(CONNECT_TIMEOUT) {
            Ok(Ok(())) => Ok(stream),
            Ok(Err(error)) => Err(Error::PipeWire(error)),
            Err(_) => Err(Error::PipeWire("connecting took too long".into())),
        }
    }

    /// Whether the stream still delivers.
    pub fn is_alive(&self) -> bool {
        lock(&self.shared.mailbox).error.is_none()
    }

    pub fn subscribe(self: &Arc<Self>, max_fps: u32) -> Subscription {
        let id = {
            let mut rates = lock(&self.rates);
            rates.next += 1;
            rates.next
        };
        self.want(id, Some(max_fps));
        Subscription {
            stream: self.clone(),
            id,
        }
    }

    /// Records what one holder wants, and asks for the highest rate wanted.
    fn want(&self, id: u64, fps: Option<u32>) {
        let mut rates = lock(&self.rates);
        match fps {
            Some(fps) => rates.wanted.insert(id, fps),
            None => rates.wanted.remove(&id),
        };
        if let Some(&highest) = rates.wanted.values().max()
            && highest != rates.current
        {
            rates.current = highest;
            let _ = self.commands.send(Command::SetMaxFps(highest));
        }
    }
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the stream's callbacks keep between calls.
struct Receiving {
    shared: Arc<Shared>,
    format: Option<(PixelFormat, u32, u32)>,
    /// Picture buffers; those nobody else holds are written again.
    pool: Vec<Arc<Vec<u8>>>,
    /// The thread's own copy of the pointer.
    cursor: Cursor,
    connected: bool,
}

fn run(
    remote: OwnedFd,
    node: u32,
    max_fps: u32,
    shared: &Arc<Shared>,
    commands: pw::channel::Receiver<Command>,
    ready: &mpsc::Sender<Result<(), String>>,
) -> Result<(), pw::Error> {
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_fd_rc(remote, None)?;
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "goshview-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            // If the shared node goes, the session manager must not give this
            // stream another source: it could be a camera.
            *pw::keys::NODE_DONT_RECONNECT => "true",
        },
    )?;

    let lost = shared.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, _, message| {
            // Errors of the connection itself, not of one object.
            if id == pw::core::PW_ID_CORE {
                lost.fail(format!("PipeWire: {message}"));
            }
        })
        .register();
    let _listener = stream
        .add_local_listener_with_user_data(Receiving {
            shared: shared.clone(),
            format: None,
            pool: Vec::new(),
            cursor: Cursor::default(),
            connected: false,
        })
        .state_changed(|_, receiving, _, state| receiving.state(state))
        .param_changed(|stream, receiving, id, param| {
            if id == ParamType::Format.as_raw()
                && let Some(param) = param
                && let Err(error) = receiving.negotiate(stream, param)
            {
                receiving.shared.fail(error);
            }
        })
        .process(|stream, receiving| receiving.process(stream))
        .register()?;

    let format = serialize(enum_format(max_fps));
    let mut params = [Pod::from_bytes(&format).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let _commands = commands.attach(main_loop.loop_(), {
        let (main_loop, stream, shared) = (main_loop.clone(), stream.clone(), shared.clone());
        move |command| match command {
            Command::Quit => main_loop.quit(),
            Command::SetMaxFps(fps) => {
                // The compositor paces itself by the agreed rate.
                let format = serialize(enum_format(fps));
                if let Some(pod) = Pod::from_bytes(&format)
                    && let Err(error) = stream.update_params(&mut [pod])
                {
                    shared.fail(format!("cannot change the frame rate: {error}"));
                }
            }
        }
    });

    let _ = ready.send(Ok(()));
    main_loop.run();
    let _ = stream.disconnect();
    Ok(())
}

fn pixel_format(format: VideoFormat) -> Option<PixelFormat> {
    // DRM formats name channels from the high byte of a little-endian word,
    // SPA's in the order of the bytes.
    match format {
        VideoFormat::BGRx => Some(PixelFormat::Xrgb8888),
        VideoFormat::BGRA => Some(PixelFormat::Argb8888),
        VideoFormat::RGBx => Some(PixelFormat::Xbgr8888),
        VideoFormat::RGBA => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

impl Receiving {
    fn state(&mut self, state: pw::stream::StreamState) {
        use pw::stream::StreamState;
        match state {
            StreamState::Error(error) => self.shared.fail(error),
            StreamState::Unconnected if self.connected => {
                self.shared.fail("the stream ended");
            }
            StreamState::Paused | StreamState::Streaming => self.connected = true,
            _ => {}
        }
    }

    /// The compositor chose a format: says what buffers to use for it.
    fn negotiate(&mut self, stream: &pw::stream::Stream, param: &Pod) -> Result<(), String> {
        let unreadable = |_| "the video format cannot be read".to_owned();
        let (media_type, subtype) =
            spa::param::format_utils::parse_format(param).map_err(unreadable)?;
        if media_type != MediaType::Video || subtype != MediaSubtype::Raw {
            return Err("the stream is not raw video".into());
        }
        let mut info = VideoInfoRaw::new();
        info.parse(param).map_err(unreadable)?;
        let format = pixel_format(info.format())
            .ok_or_else(|| format!("unsupported video format {:?}", info.format()))?;
        let Rectangle { width, height } = info.size();
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return Err(format!("unusable picture size {width}x{height}"));
        }
        self.format = Some((format, width, height));

        let pods = [buffers(), cursor_meta(), header_meta()].map(serialize);
        let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
        stream.update_params(&mut params).map_err(|e| e.to_string())
    }

    /// Takes every waiting buffer: the pointer from each, the picture from the
    /// last that has one.
    fn process(&mut self, stream: &pw::stream::Stream) {
        let mut newest: *mut pw::sys::pw_buffer = std::ptr::null_mut();
        let mut moved = false;
        loop {
            // SAFETY: every buffer taken here is given back below, once.
            let buffer = unsafe { stream.dequeue_raw_buffer() };
            if buffer.is_null() {
                break;
            }
            // SAFETY: the buffer is ours until it is queued again.
            moved |= unsafe { self.read_cursor((*buffer).buffer) };
            // SAFETY: as above.
            if unsafe { has_picture((*buffer).buffer) } {
                let older = std::mem::replace(&mut newest, buffer);
                if !older.is_null() {
                    // SAFETY: dequeued above and not yet queued.
                    unsafe { stream.queue_raw_buffer(older) };
                }
            } else {
                // SAFETY: as above.
                unsafe { stream.queue_raw_buffer(buffer) };
            }
        }
        let image = if newest.is_null() {
            None
        } else {
            // SAFETY: still ours.
            let image = unsafe { self.copy((*newest).buffer) };
            // SAFETY: dequeued above and not yet queued.
            unsafe { stream.queue_raw_buffer(newest) };
            image
        };
        if image.is_none() && !moved {
            return;
        }
        let mut mailbox = lock(&self.shared.mailbox);
        if let Some(image) = image {
            mailbox.image = Some(image);
            mailbox.image_serial += 1;
        }
        if moved {
            mailbox.cursor = self.cursor.clone();
            mailbox.cursor_serial += 1;
            mailbox.cursor_at = Some(Instant::now());
        }
        drop(mailbox);
        self.shared.arrived.notify_all();
    }

    /// # Safety
    /// `buffer` must be a dequeued buffer of the stream.
    unsafe fn read_cursor(&mut self, buffer: *mut spa::sys::spa_buffer) -> bool {
        // SAFETY: a meta block is `size` bytes at `data`, alive while the
        // buffer is dequeued.
        unsafe {
            if buffer.is_null() {
                return false;
            }
            let meta = spa::sys::spa_buffer_find_meta(buffer, spa::sys::SPA_META_Cursor);
            if meta.is_null() || (*meta).data.is_null() {
                return false;
            }
            let block =
                std::slice::from_raw_parts((*meta).data.cast::<u8>(), (*meta).size as usize);
            self.cursor.update(block)
        }
    }

    /// A buffer for a picture of `length` bytes that nobody else is reading.
    fn spare(&mut self, length: usize) -> Arc<Vec<u8>> {
        let free = self
            .pool
            .iter()
            .position(|buffer| Arc::strong_count(buffer) == 1);
        let mut buffer = free.map(|i| self.pool.swap_remove(i)).unwrap_or_default();
        match Arc::get_mut(&mut buffer) {
            Some(data) => data.resize(length, 0),
            None => buffer = Arc::new(vec![0; length]),
        }
        buffer
    }

    /// # Safety
    /// `buffer` must be a dequeued buffer of the stream for which
    /// [`has_picture`] said yes.
    unsafe fn copy(&mut self, buffer: *mut spa::sys::spa_buffer) -> Option<Image> {
        let (format, width, height) = self.format?;
        // SAFETY: `has_picture` checked that there is a mapped data block with
        // a chunk; it is `maxsize` bytes at `data`.
        let (data, chunk) = unsafe {
            let data = &*(*buffer).datas;
            (
                std::slice::from_raw_parts(data.data.cast::<u8>(), data.maxsize as usize),
                *data.chunk,
            )
        };
        let row = width as usize * 4;
        let stride = match usize::try_from(chunk.stride) {
            Ok(0) | Err(_) => row,
            Ok(stride) => stride,
        };
        let start = chunk.offset as usize % data.len();
        let length = (chunk.size as usize).min(data.len() - start);
        let needed = stride.checked_mul(height as usize - 1)?.checked_add(row)?;
        if stride < row || needed > length {
            return None;
        }
        let pixels = &data[start..start + needed];
        let mut spare = self.spare(row * height as usize);
        let out = Arc::get_mut(&mut spare)?;
        if stride == row {
            out.copy_from_slice(pixels);
        } else {
            for (to, from) in out.chunks_exact_mut(row).zip(pixels.chunks(stride)) {
                to.copy_from_slice(&from[..row]);
            }
        }
        if self.pool.len() < 4 {
            self.pool.push(spare.clone());
        }
        Some(Image {
            data: spare,
            width,
            height,
            format,
            at: Instant::now(),
        })
    }
}

/// Whether a buffer holds a picture: one that only moves the pointer does not.
///
/// # Safety
/// `buffer` must be a dequeued buffer of the stream.
unsafe fn has_picture(buffer: *mut spa::sys::spa_buffer) -> bool {
    // SAFETY: the pointers of a dequeued buffer are valid or null, and each is
    // checked before it is followed.
    unsafe {
        if buffer.is_null() || (*buffer).n_datas == 0 || (*buffer).datas.is_null() {
            return false;
        }
        let header = spa::sys::spa_buffer_find_meta_data(
            buffer,
            spa::sys::SPA_META_Header,
            size_of::<spa::sys::spa_meta_header>(),
        )
        .cast::<spa::sys::spa_meta_header>();
        if !header.is_null() && (*header).flags & spa::sys::SPA_META_HEADER_FLAG_CORRUPTED != 0 {
            return false;
        }
        let data = &*(*buffer).datas;
        !data.data.is_null()
            && data.maxsize > 0
            && !data.chunk.is_null()
            && (*data.chunk).size > 0
            && (*data.chunk).flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 == 0
    }
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Bytes::new(Vec::new()), &Value::Object(object))
        .map(|(bytes, _)| bytes.into_inner())
        .unwrap_or_default()
}

/// The pictures wanted: any of the four 32-bit layouts, of any size.
fn enum_format(max_fps: u32) -> Object {
    let fps = max_fps.clamp(1, 240);
    let rate = |num| Fraction { num, denom: 1 };
    let highest = rate(fps.max(60));
    let size = |width, height| Rectangle { width, height };
    spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            size(1920, 1080),
            size(1, 1),
            size(MAX_SIDE, MAX_SIDE)
        ),
        // KWin and Mutter offer a variable rate, 0/1.
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            rate(fps),
            rate(0),
            highest
        ),
        spa::pod::property!(
            FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            rate(fps),
            rate(1),
            highest
        ),
    )
}

fn int_range(default: usize, min: usize, max: usize) -> Value {
    Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: default as i32,
            min: min as i32,
            max: max as i32,
        },
    )))
}

fn buffers() -> Object {
    let memory = (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr);
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_BUFFERS_buffers, int_range(4, 2, 8)),
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: memory,
                        flags: vec![memory],
                    },
                ))),
            ),
        ],
    }
}

fn meta(kind: u32, size: Value) -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
            Property::new(spa::sys::SPA_PARAM_META_size, size),
        ],
    }
}

fn cursor_meta() -> Object {
    let size = |side: u32| {
        size_of::<spa::sys::spa_meta_cursor>()
            + size_of::<spa::sys::spa_meta_bitmap>()
            + side as usize * side as usize * 4
    };
    // The compositor names the size it uses; it has to fall in this range.
    meta(
        spa::sys::SPA_META_Cursor,
        int_range(size(64), size(1), size(MAX_CURSOR)),
    )
}

fn header_meta() -> Object {
    meta(
        spa::sys::SPA_META_Header,
        Value::Int(size_of::<spa::sys::spa_meta_header>() as i32),
    )
}
