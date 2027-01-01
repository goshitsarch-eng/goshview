//! The part of libx264 the encoder uses, declared by hand and checked against
//! `<x264.h>` by this module's tests.
//!
//! `x264_param_t` changes between releases, so only its leading fields are
//! declared and everything else is set by name.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::NonNull;

use libloading::Library;

use crate::convert::I420;

#[cfg(target_os = "windows")]
const SONAMES: [&str; 4] = [
    "libx264.dll",
    "libx264-165.dll",
    "libx264-164.dll",
    "x264.dll",
];
#[cfg(target_os = "macos")]
const SONAMES: [&str; 4] = [
    "libx264.dylib",
    "/opt/homebrew/lib/libx264.dylib",
    "/usr/local/lib/libx264.dylib",
    "libx264.164.dylib",
];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const SONAMES: [&str; 4] = [
    "libx264.so",
    "libx264.so.165",
    "libx264.so.164",
    "libx264.so.163",
];
/// Releases whose `x264_encoder_open_<build>` is looked for, newest first.
const BUILDS: std::ops::RangeInclusive<u32> = 155..=170;

const CSP_I420: c_int = 0x0002;
const TYPE_AUTO: c_int = 0;
const TYPE_IDR: c_int = 1;

#[repr(C)]
struct Nal {
    ref_idc: c_int,
    kind: c_int,
    long_start_code: c_int,
    first_mb: c_int,
    last_mb: c_int,
    payload_len: c_int,
    payload: *const u8,
    padding: c_int,
}

#[repr(C)]
struct Image {
    csp: c_int,
    plane_count: c_int,
    stride: [c_int; 4],
    plane: [*mut u8; 4],
}

/// The start of `x264_param_t`.
#[repr(C)]
struct ParamHead {
    cpu: u32,
    threads: c_int,
    lookahead_threads: c_int,
    sliced_threads: c_int,
    deterministic: c_int,
    cpu_independent: c_int,
    sync_lookahead: c_int,
    width: c_int,
    height: c_int,
    csp: c_int,
    bitdepth: c_int,
    level_idc: c_int,
    frame_total: c_int,
}

/// Room for any release's `x264_param_t`, which is about a kilobyte.
#[repr(C, align(16))]
struct Param {
    head: ParamHead,
    rest: [u8; 4096 - size_of::<ParamHead>()],
}

/// The start of `x264_picture_t`, with room for the rest.
#[repr(C)]
struct Picture {
    kind: c_int,
    qpplus1: c_int,
    pic_struct: c_int,
    keyframe: c_int,
    pts: i64,
    dts: i64,
    param: *mut c_void,
    image: Image,
    rest: [u8; 512],
}

type ParamDefaultPreset = unsafe extern "C" fn(*mut Param, *const c_char, *const c_char) -> c_int;
type ParamParse = unsafe extern "C" fn(*mut Param, *const c_char, *const c_char) -> c_int;
type ParamApplyProfile = unsafe extern "C" fn(*mut Param, *const c_char) -> c_int;
type PictureInit = unsafe extern "C" fn(*mut Picture);
type EncoderOpen = unsafe extern "C" fn(*mut Param) -> *mut c_void;
type EncoderReconfig = unsafe extern "C" fn(*mut c_void, *mut Param) -> c_int;
type EncoderEncode = unsafe extern "C" fn(
    *mut c_void,
    *mut *mut Nal,
    *mut c_int,
    *mut Picture,
    *mut Picture,
) -> c_int;
type EncoderClose = unsafe extern "C" fn(*mut c_void);

struct Lib {
    param_default_preset: ParamDefaultPreset,
    param_parse: ParamParse,
    param_apply_profile: ParamApplyProfile,
    picture_init: PictureInit,
    encoder_open: EncoderOpen,
    encoder_reconfig: EncoderReconfig,
    encoder_encode: EncoderEncode,
    encoder_close: EncoderClose,
    /// Keeps the function pointers valid.
    _library: Library,
}

fn load() -> Option<Lib> {
    let library = super::load(&SONAMES)?;
    // SAFETY: the types are those `x264.h` declares for these names, and
    // `library` travels with the pointers.
    unsafe {
        let encoder_open = BUILDS
            .rev()
            .find_map(|build| super::symbol(&library, &format!("x264_encoder_open_{build}")))?;
        Some(Lib {
            param_default_preset: super::symbol(&library, "x264_param_default_preset")?,
            param_parse: super::symbol(&library, "x264_param_parse")?,
            param_apply_profile: super::symbol(&library, "x264_param_apply_profile")?,
            picture_init: super::symbol(&library, "x264_picture_init")?,
            encoder_open,
            encoder_reconfig: super::symbol(&library, "x264_encoder_reconfig")?,
            encoder_encode: super::symbol(&library, "x264_encoder_encode")?,
            encoder_close: super::symbol(&library, "x264_encoder_close")?,
            _library: library,
        })
    }
}

/// Whether the library can be loaded.
pub(crate) fn available() -> bool {
    load().is_some()
}

/// What an encoder is set up with.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Params {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub profile_idc: u8,
    pub threads: u16,
}

pub(crate) struct Encoder {
    handle: NonNull<c_void>,
    param: Box<Param>,
    width: u32,
    height: u32,
    lib: Lib,
}

// SAFETY: an x264 encoder is not tied to the thread that opened it, and every
// call goes through `&mut self`, so no two threads are ever inside it at once.
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from `encoder_open` and is closed once,
        // before `lib` unloads the code.
        unsafe { (self.lib.encoder_close)(self.handle.as_ptr()) };
    }
}

fn text(value: impl std::fmt::Display) -> CString {
    CString::new(value.to_string()).expect("numbers have no NUL")
}

fn parse(lib: &Lib, param: &mut Param, name: &CStr, value: &CStr) {
    // SAFETY: both strings are terminated and `param` was filled by the preset.
    let result = unsafe { (lib.param_parse)(param, name.as_ptr(), value.as_ptr()) };
    // As in the C, a release that does not know a name keeps its default.
    debug_assert_eq!(result, 0, "x264 refused {name:?} = {value:?}");
}

fn set_rate(lib: &Lib, param: &mut Param, bitrate_bps: u32) {
    let kbps = (bitrate_bps / 1000).max(200);
    // Half a second of video.
    let buffer = (kbps / 2).max(200);
    parse(lib, param, c"bitrate", &text(kbps));
    parse(lib, param, c"vbv-maxrate", &text(kbps));
    parse(lib, param, c"vbv-bufsize", &text(buffer));
}

impl Encoder {
    pub(crate) fn new(params: &Params) -> Result<Self, &'static str> {
        let lib = load().ok_or("libx264 is not installed")?;
        // SAFETY: the structure holds numbers and pointers; zeros are valid.
        let mut param: Box<Param> = unsafe { Box::new(std::mem::zeroed()) };
        // SAFETY: the buffer is larger than any `x264_param_t`.
        let preset = unsafe {
            (lib.param_default_preset)(&mut *param, c"ultrafast".as_ptr(), c"zerolatency".as_ptr())
        };
        if preset != 0 {
            return Err("x264_param_default_preset failed");
        }

        param.head.width = params.width as c_int;
        param.head.height = params.height as c_int;
        param.head.csp = CSP_I420;
        param.head.bitdepth = 8;

        let fps = text(format_args!("{}/1", params.fps));
        let threads = text(params.threads);
        let settings: [(&CStr, &CStr); 13] = [
            (c"fps", &fps),
            (c"threads", &threads),
            (c"keyint", c"infinite"),
            (c"scenecut", c"0"),
            (c"bframes", c"0"),
            (c"repeat-headers", c"1"),
            (c"annexb", c"1"),
            (c"aud", c"0"),
            (c"colorprim", c"bt709"),
            (c"transfer", c"iec61966-2-1"),
            (c"colormatrix", c"bt709"),
            (c"fullrange", c"off"),
            // X264_LOG_NONE.
            (c"log", c"-1"),
        ];
        for (name, value) in settings {
            parse(&lib, &mut param, name, value);
        }
        set_rate(&lib, &mut param, params.bitrate_bps);

        let profile = match params.profile_idc {
            66 => c"baseline",
            77 => c"main",
            _ => c"high",
        };
        // SAFETY: as above.
        unsafe { (lib.param_apply_profile)(&mut *param, profile.as_ptr()) };

        // SAFETY: the parameters are complete.
        let handle = unsafe { (lib.encoder_open)(&mut *param) };
        let handle = NonNull::new(handle).ok_or("x264_encoder_open failed")?;
        Ok(Self {
            handle,
            param,
            width: params.width,
            height: params.height,
            lib,
        })
    }

    /// Encodes a picture and appends its NAL units to `out`. Returns whether
    /// they make a keyframe, or `None` if the encoder emitted nothing. `Err`
    /// holds the library's result code.
    pub(crate) fn encode(
        &mut self,
        picture: &mut I420,
        force_keyframe: bool,
        pts: i64,
        out: &mut Vec<u8>,
    ) -> Result<Option<bool>, c_int> {
        // The library reads this many rows of each plane.
        assert_eq!(
            (picture.width(), picture.height()),
            (self.width, self.height)
        );
        let (y_stride, uv_stride) = (picture.y_stride() as c_int, picture.uv_stride() as c_int);
        let [y, u, v] = picture.planes_mut();

        // SAFETY: numbers and null pointers are all valid as zeros.
        let mut input: Picture = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let mut output: Picture = unsafe { std::mem::zeroed() };
        // SAFETY: `Picture` is larger than `x264_picture_t`.
        unsafe { (self.lib.picture_init)(&mut input) };
        input.kind = if force_keyframe { TYPE_IDR } else { TYPE_AUTO };
        input.pts = pts;
        input.image = Image {
            csp: CSP_I420,
            plane_count: 3,
            stride: [y_stride, uv_stride, uv_stride, 0],
            plane: [
                y.as_mut_ptr(),
                u.as_mut_ptr(),
                v.as_mut_ptr(),
                std::ptr::null_mut(),
            ],
        };

        let mut nals: *mut Nal = std::ptr::null_mut();
        let mut count: c_int = 0;
        // SAFETY: the planes outlive the call and are as large as the strides
        // and size say.
        let size = unsafe {
            (self.lib.encoder_encode)(
                self.handle.as_ptr(),
                &mut nals,
                &mut count,
                &mut input,
                &mut output,
            )
        };
        if size < 0 {
            return Err(size);
        }
        if size == 0 || count <= 0 || nals.is_null() {
            return Ok(None);
        }

        // SAFETY: `nals` has `count` entries, valid until the next call.
        let nals = unsafe { std::slice::from_raw_parts(nals, count as usize) };
        let start = out.len();
        for nal in nals {
            if nal.payload_len < 0 || nal.payload.is_null() {
                out.truncate(start);
                return Err(-1);
            }
            // SAFETY: the payload is that long.
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(nal.payload, nal.payload_len as usize)
            });
        }
        Ok(Some(output.keyframe != 0 || output.kind == TYPE_IDR))
    }

    /// Changes the bitrate and the buffer that goes with it.
    pub(crate) fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), c_int> {
        set_rate(&self.lib, &mut self.param, bitrate_bps);
        // SAFETY: the parameters are those the encoder was opened with, plus
        // the new rate.
        let result = unsafe { (self.lib.encoder_reconfig)(self.handle.as_ptr(), &mut *self.param) };
        if result == 0 { Ok(()) } else { Err(result) }
    }
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;
    use crate::ffi::abi_check;

    /// `X264_INCLUDE_DIR` points at headers outside the compiler's search path.
    #[test]
    fn declarations_match_the_header() {
        let include = std::env::var("X264_INCLUDE_DIR").ok();
        let checks = [
            ("offsetof(x264_param_t, cpu)", offset_of!(ParamHead, cpu)),
            (
                "offsetof(x264_param_t, i_threads)",
                offset_of!(ParamHead, threads),
            ),
            (
                "offsetof(x264_param_t, i_width)",
                offset_of!(ParamHead, width),
            ),
            (
                "offsetof(x264_param_t, i_height)",
                offset_of!(ParamHead, height),
            ),
            ("offsetof(x264_param_t, i_csp)", offset_of!(ParamHead, csp)),
            (
                "offsetof(x264_param_t, i_bitdepth)",
                offset_of!(ParamHead, bitdepth),
            ),
            (
                "offsetof(x264_param_t, i_frame_total)",
                offset_of!(ParamHead, frame_total),
            ),
            ("sizeof(x264_param_t) <= 4096", 1),
            (
                "offsetof(x264_picture_t, i_type)",
                offset_of!(Picture, kind),
            ),
            (
                "offsetof(x264_picture_t, b_keyframe)",
                offset_of!(Picture, keyframe),
            ),
            ("offsetof(x264_picture_t, i_pts)", offset_of!(Picture, pts)),
            (
                "offsetof(x264_picture_t, param)",
                offset_of!(Picture, param),
            ),
            ("offsetof(x264_picture_t, img)", offset_of!(Picture, image)),
            // The library writes whole pictures into ours.
            (
                "sizeof(x264_picture_t) <= offsetof(x264_picture_t, img) + sizeof(x264_image_t) + 512",
                1,
            ),
            ("sizeof(x264_image_t)", size_of::<Image>()),
            ("offsetof(x264_image_t, plane)", offset_of!(Image, plane)),
            ("sizeof(x264_nal_t)", size_of::<Nal>()),
            (
                "offsetof(x264_nal_t, i_payload)",
                offset_of!(Nal, payload_len),
            ),
            ("offsetof(x264_nal_t, p_payload)", offset_of!(Nal, payload)),
            ("X264_CSP_I420", CSP_I420 as usize),
            ("X264_TYPE_AUTO", TYPE_AUTO as usize),
            ("X264_TYPE_IDR", TYPE_IDR as usize),
        ];
        let expressions: Vec<&str> = checks.iter().map(|&(c, _)| c).collect();
        let Some(actual) = abi_check::evaluate(
            "x264",
            "#include <x264.h>",
            include.as_deref(),
            &expressions,
        ) else {
            return;
        };
        abi_check::compare("x264", &checks, &actual);
    }
}
