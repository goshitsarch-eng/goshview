//! The part of libpipewire-0.3 goshview uses, declared by hand, loaded at
//! run time and checked against the headers by this module's tests.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use libloading::Library;

const SONAME: &str = "libpipewire-0.3.so.0";

pub const DIRECTION_INPUT: c_int = 0;
pub const DIRECTION_OUTPUT: c_int = 1;
pub const ID_ANY: u32 = u32::MAX;
pub const FLAG_AUTOCONNECT: c_int = 1 << 0;
pub const FLAG_MAP_BUFFERS: c_int = 1 << 2;
pub const STATE_ERROR: c_int = -1;
pub const STATE_UNCONNECTED: c_int = 0;
const VERSION_STREAM_EVENTS: u32 = 2;
/// The first release whose `pw_buffer` says when it was filled.
const BUFFER_TIME_SINCE: [u32; 3] = [1, 0, 5];

#[repr(C)]
pub struct Buffer {
    pub buffer: *mut SpaBuffer,
    pub user_data: *mut c_void,
    pub size: u64,
    pub requested: u64,
    /// Only there from [`BUFFER_TIME_SINCE`] on.
    pub time: u64,
}

#[repr(C)]
pub struct SpaBuffer {
    pub n_metas: u32,
    pub n_datas: u32,
    pub metas: *mut c_void,
    pub datas: *mut SpaData,
}

#[repr(C)]
pub struct SpaData {
    pub kind: u32,
    pub flags: u32,
    pub fd: i64,
    pub mapoffset: u32,
    pub maxsize: u32,
    pub data: *mut c_void,
    pub chunk: *mut SpaChunk,
}

#[repr(C)]
pub struct SpaChunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

type Unused = Option<unsafe extern "C" fn()>;

#[repr(C)]
pub struct StreamEvents {
    pub version: u32,
    pub destroy: Unused,
    pub state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    pub control_info: Unused,
    pub io_changed: Unused,
    pub param_changed: Unused,
    pub add_buffer: Unused,
    pub remove_buffer: Unused,
    pub process: Option<unsafe extern "C" fn(*mut c_void)>,
    pub drained: Unused,
    pub command: Unused,
    pub trigger_done: Unused,
}

impl StreamEvents {
    pub const fn new(
        state_changed: unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char),
        process: unsafe extern "C" fn(*mut c_void),
    ) -> Self {
        Self {
            version: VERSION_STREAM_EVENTS,
            destroy: None,
            state_changed: Some(state_changed),
            control_info: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: Some(process),
            drained: None,
            command: None,
            trigger_done: None,
        }
    }
}

macro_rules! api {
    ($($field:ident = $symbol:literal: $signature:ty;)*) => {
        pub struct Api {
            $(pub $field: $signature,)*
            /// Whether [`Buffer::time`] exists.
            pub buffer_time: bool,
            /// The functions above point into it.
            _library: Library,
        }

        impl Api {
            fn load() -> Result<Self, String> {
                // SAFETY: loading runs the library's initializers. The name is
                // PipeWire's, resolved by the system's own search path.
                let library = unsafe { Library::new(SONAME) }.map_err(|e| e.to_string())?;
                $(
                    // SAFETY: the type is the declaration of this symbol in
                    // the PipeWire headers, and the pointer is kept no longer
                    // than the library.
                    let $field = *unsafe { library.get::<$signature>($symbol) }
                        .map_err(|e| e.to_string())?;
                )*
                Ok(Self { $($field,)* buffer_time: false, _library: library })
            }
        }
    };
}

api! {
    init = "pw_init": unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
    library_version = "pw_get_library_version": unsafe extern "C" fn() -> *const c_char;
    loop_new = "pw_thread_loop_new":
        unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
    loop_get = "pw_thread_loop_get_loop": unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    loop_lock = "pw_thread_loop_lock": unsafe extern "C" fn(*mut c_void);
    loop_unlock = "pw_thread_loop_unlock": unsafe extern "C" fn(*mut c_void);
    loop_start = "pw_thread_loop_start": unsafe extern "C" fn(*mut c_void) -> c_int;
    loop_stop = "pw_thread_loop_stop": unsafe extern "C" fn(*mut c_void);
    loop_destroy = "pw_thread_loop_destroy": unsafe extern "C" fn(*mut c_void);
    properties_new = "pw_properties_new":
        unsafe extern "C" fn(*const c_char, ...) -> *mut c_void;
    properties_set = "pw_properties_set":
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    stream_new_simple = "pw_stream_new_simple":
        unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *mut c_void,
            *const StreamEvents,
            *mut c_void,
        ) -> *mut c_void;
    stream_connect = "pw_stream_connect":
        unsafe extern "C" fn(*mut c_void, c_int, u32, c_int, *mut *const c_void, u32) -> c_int;
    stream_destroy = "pw_stream_destroy": unsafe extern "C" fn(*mut c_void);
    stream_dequeue = "pw_stream_dequeue_buffer":
        unsafe extern "C" fn(*mut c_void) -> *mut Buffer;
    stream_queue = "pw_stream_queue_buffer":
        unsafe extern "C" fn(*mut c_void, *mut Buffer) -> c_int;
}

fn release(version: &str) -> [u32; 3] {
    let mut numbers = version.split('.').map(|n| n.parse().unwrap_or(0));
    std::array::from_fn(|_| numbers.next().unwrap_or(0))
}

/// The library, loaded and initialized on first use and never unloaded: it
/// starts threads and loads plugins of its own.
pub fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| {
        let mut api = Api::load()?;
        // SAFETY: both arguments may be null, and this runs once.
        unsafe { (api.init)(std::ptr::null_mut(), std::ptr::null_mut()) };
        // SAFETY: it returns a static string.
        let version = unsafe { CStr::from_ptr((api.library_version)()) };
        api.buffer_time = release(&version.to_string_lossy()) >= BUFFER_TIME_SINCE;
        Ok(api)
    })
    .as_ref()
    .map_err(Clone::clone)
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};
    use std::process::Command;

    use super::*;

    /// What a C compiler makes of each expression with the real headers, or
    /// `None`, after saying why, when it or they are missing.
    fn evaluate(expressions: &[&str]) -> Option<Vec<usize>> {
        let flags = match Command::new("pkg-config")
            .args(["--cflags", "libpipewire-0.3"])
            .output()
        {
            Ok(found) if found.status.success() => String::from_utf8(found.stdout).unwrap(),
            _ => {
                eprintln!("skipping the PipeWire ABI check: its headers are not installed");
                return None;
            }
        };
        let dir = std::env::temp_dir().join(format!("goshview-abi-{}-pw", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = String::from(
            "#include <stddef.h>\n#include <stdio.h>\n#include <pipewire/pipewire.h>\n\
             #include <spa/param/audio/format-utils.h>\nint main(void) {\n",
        );
        for expression in expressions {
            text += &format!("printf(\"%zu\\n\", (size_t)({expression}));\n");
        }
        text += "return 0;\n}\n";
        std::fs::write(dir.join("abi.c"), text).unwrap();
        let compiled = Command::new("cc")
            .args(flags.split_whitespace())
            .arg("-o")
            .arg(dir.join("abi"))
            .arg(dir.join("abi.c"))
            .output();
        let values = match compiled {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let printed = Command::new(dir.join("abi")).output().unwrap().stdout;
                let lines = String::from_utf8(printed).unwrap();
                Some(lines.lines().map(|line| line.parse().unwrap()).collect())
            }
            Err(error) => {
                eprintln!("skipping the PipeWire ABI check: no C compiler ({error})");
                None
            }
        };
        std::fs::remove_dir_all(&dir).ok();
        values
    }

    #[test]
    fn the_declarations_match_the_headers() {
        macro_rules! field {
            ($c:literal, $rust:ty, $name:ident, $c_name:literal) => {
                (
                    concat!("offsetof(struct ", $c, ", ", $c_name, ")"),
                    offset_of!($rust, $name),
                )
            };
        }
        let checks: &[(&str, usize)] = &[
            ("sizeof(struct pw_buffer)", size_of::<Buffer>()),
            field!("pw_buffer", Buffer, buffer, "buffer"),
            field!("pw_buffer", Buffer, requested, "requested"),
            field!("pw_buffer", Buffer, time, "time"),
            ("sizeof(struct spa_buffer)", size_of::<SpaBuffer>()),
            field!("spa_buffer", SpaBuffer, n_datas, "n_datas"),
            field!("spa_buffer", SpaBuffer, datas, "datas"),
            ("sizeof(struct spa_data)", size_of::<SpaData>()),
            field!("spa_data", SpaData, maxsize, "maxsize"),
            field!("spa_data", SpaData, data, "data"),
            field!("spa_data", SpaData, chunk, "chunk"),
            ("sizeof(struct spa_chunk)", size_of::<SpaChunk>()),
            field!("spa_chunk", SpaChunk, offset, "offset"),
            field!("spa_chunk", SpaChunk, size, "size"),
            field!("spa_chunk", SpaChunk, stride, "stride"),
            ("sizeof(struct pw_stream_events)", size_of::<StreamEvents>()),
            field!(
                "pw_stream_events",
                StreamEvents,
                state_changed,
                "state_changed"
            ),
            field!("pw_stream_events", StreamEvents, process, "process"),
            field!(
                "pw_stream_events",
                StreamEvents,
                trigger_done,
                "trigger_done"
            ),
            ("PW_VERSION_STREAM_EVENTS", VERSION_STREAM_EVENTS as usize),
            ("PW_DIRECTION_INPUT", DIRECTION_INPUT as usize),
            ("PW_DIRECTION_OUTPUT", DIRECTION_OUTPUT as usize),
            ("PW_ID_ANY", ID_ANY as usize),
            ("PW_STREAM_FLAG_AUTOCONNECT", FLAG_AUTOCONNECT as usize),
            ("PW_STREAM_FLAG_MAP_BUFFERS", FLAG_MAP_BUFFERS as usize),
            ("(int)PW_STREAM_STATE_ERROR", STATE_ERROR as usize),
            ("PW_STREAM_STATE_UNCONNECTED", STATE_UNCONNECTED as usize),
            (
                "SPA_AUDIO_FORMAT_F32",
                crate::pipewire::pod::AUDIO_FORMAT_F32 as usize,
            ),
        ];
        let expressions: Vec<&str> = checks.iter().map(|(c, _)| *c).collect();
        let Some(actual) = evaluate(&expressions) else {
            return;
        };
        assert_eq!(actual.len(), checks.len());
        for ((expression, ours), c) in checks.iter().zip(actual) {
            assert_eq!(*ours, c, "{expression}");
        }
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(release("1.6.12") >= BUFFER_TIME_SINCE);
        assert!(release("1.0.5") >= BUFFER_TIME_SINCE);
        assert!(release("1.0.4") < BUFFER_TIME_SINCE);
        assert!(release("0.3.65") < BUFFER_TIME_SINCE);
    }
}
