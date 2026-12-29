//! The part of OpenH264's C API the decoder uses, declared by hand and checked
//! against `<wels/codec_api.h>` by this module's tests.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
use std::ptr::NonNull;

use libloading::Library;

use super::openh264::SONAMES;

const VIDEO_FORMAT_I420: c_int = 23;
const OPTION_TRACE_LEVEL: c_int = 9;
const LOG_QUIET: c_int = 0;
/// `VIDEO_PROPERTY.size`, which is `sizeof(SVideoProperty)`.
const VIDEO_PROPERTY_SIZE: c_uint = 8;
/// The largest side a picture may have; no level of H.264 reaches it.
const MAX_SIDE: c_int = 16384;

#[repr(C)]
struct DecodingParam {
    file_name: *mut c_char,
    cpu_load: c_uint,
    target_dq_layer: u8,
    error_concealment: c_int,
    parse_only: bool,
    video_property_size: c_uint,
    video_bitstream_type: c_int,
}

#[repr(C)]
struct SystemBuffer {
    width: c_int,
    height: c_int,
    format: c_int,
    stride: [c_int; 2],
}

#[repr(C)]
struct BufferInfo {
    status: c_int,
    in_timestamp: u64,
    out_timestamp: u64,
    system: SystemBuffer,
    planes: [*mut u8; 3],
}

type Object = *const Vtbl;

#[repr(C)]
struct Vtbl {
    initialize: unsafe extern "C" fn(*mut Object, *const DecodingParam) -> c_long,
    uninitialize: unsafe extern "C" fn(*mut Object) -> c_long,
    decode_frame: *const c_void,
    decode_frame_no_delay:
        unsafe extern "C" fn(*mut Object, *const u8, c_int, *mut *mut u8, *mut BufferInfo) -> c_int,
    decode_frame2: *const c_void,
    flush_frame: unsafe extern "C" fn(*mut Object, *mut *mut u8, *mut BufferInfo) -> c_int,
    decode_parser: *const c_void,
    decode_frame_ex: *const c_void,
    set_option: unsafe extern "C" fn(*mut Object, c_int, *mut c_void) -> c_long,
}

type CreateDecoder = unsafe extern "C" fn(*mut *mut Object) -> c_long;
type DestroyDecoder = unsafe extern "C" fn(*mut Object);

/// Why the library did not produce a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The `DECODING_STATE` bits.
    State(c_int),
    /// The library described a picture that cannot be right.
    Picture,
}

/// The planes of a decoded picture, as the library holds them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Planes<'a> {
    pub width: usize,
    pub height: usize,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

pub(crate) struct Decoder {
    object: NonNull<Object>,
    destroy: DestroyDecoder,
    _library: Library,
}

// SAFETY: an OpenH264 decoder is not tied to the thread that made it, and every
// call goes through `&mut self`, so no two threads are ever inside it at once.
unsafe impl Send for Decoder {}

impl Decoder {
    /// `None` if the library is missing or will not start a decoder.
    pub(crate) fn new() -> Option<Self> {
        let library = super::load(&SONAMES)?;
        // SAFETY: the types are those of `codec_api.h`, and the library is
        // kept alongside the pointers.
        let (create, destroy) = unsafe {
            (
                super::symbol::<CreateDecoder>(&library, "WelsCreateDecoder")?,
                super::symbol::<DestroyDecoder>(&library, "WelsDestroyDecoder")?,
            )
        };
        let mut object: *mut Object = std::ptr::null_mut();
        // SAFETY: writes the new decoder to `object`.
        let created = unsafe { create(&mut object) };
        let object = NonNull::new(object).filter(|_| created == 0)?;
        // SAFETY: a non-null object starts with its table pointer.
        if unsafe { *object.as_ptr() }.is_null() {
            return None;
        }
        let decoder = Self {
            object,
            destroy,
            _library: library,
        };

        let mut level = LOG_QUIET;
        // SAFETY: this option takes a pointer to an int.
        unsafe {
            (decoder.vtbl().set_option)(
                decoder.object.as_ptr(),
                OPTION_TRACE_LEVEL,
                (&raw mut level).cast(),
            );
        }
        // No error concealment: a damaged stream should fail, so that the
        // viewer asks for a keyframe, rather than be patched over.
        let parameters = DecodingParam {
            file_name: std::ptr::null_mut(),
            cpu_load: 0,
            target_dq_layer: u8::MAX,
            error_concealment: 0,
            parse_only: false,
            video_property_size: VIDEO_PROPERTY_SIZE,
            video_bitstream_type: 0,
        };
        // SAFETY: the object is a new decoder.
        let result = unsafe { (decoder.vtbl().initialize)(decoder.object.as_ptr(), &parameters) };
        (result == 0).then_some(decoder)
    }

    fn vtbl(&self) -> &Vtbl {
        // SAFETY: a decoder object starts with its table pointer.
        unsafe { &**self.object.as_ptr() }
    }

    /// Takes the next access unit and returns a picture if one is ready.
    pub(crate) fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Planes<'_>>, Failure> {
        let length = c_int::try_from(access_unit.len()).map_err(|_| Failure::Picture)?;
        let mut planes = [std::ptr::null_mut(); 3];
        // SAFETY: zeros are valid for the buffer information.
        let mut info: BufferInfo = unsafe { std::mem::zeroed() };
        // SAFETY: the input is that long; the library owns the output.
        let state = unsafe {
            (self.vtbl().decode_frame_no_delay)(
                self.object.as_ptr(),
                access_unit.as_ptr(),
                length,
                planes.as_mut_ptr(),
                &mut info,
            )
        };
        if state != 0 {
            return Err(Failure::State(state));
        }
        self.take(planes, &info)
    }

    /// A picture still held, once the stream has ended.
    pub(crate) fn flush(&mut self) -> Result<Option<Planes<'_>>, Failure> {
        let mut planes = [std::ptr::null_mut(); 3];
        // SAFETY: zeros are valid for the buffer information.
        let mut info: BufferInfo = unsafe { std::mem::zeroed() };
        // SAFETY: the library owns the output.
        let state = unsafe {
            (self.vtbl().flush_frame)(self.object.as_ptr(), planes.as_mut_ptr(), &mut info)
        };
        if state != 0 {
            return Err(Failure::State(state));
        }
        self.take(planes, &info)
    }

    /// Borrows the picture the library handed over, which lasts until the
    /// decoder is next called.
    fn take(&self, planes: [*mut u8; 3], info: &BufferInfo) -> Result<Option<Planes<'_>>, Failure> {
        if info.status != 1 {
            return Ok(None);
        }
        let system = &info.system;
        let [y_stride, uv_stride] = system.stride;
        let sound = system.format == VIDEO_FORMAT_I420
            && (1..=MAX_SIDE).contains(&system.width)
            && (1..=MAX_SIDE).contains(&system.height)
            && (system.width..=2 * MAX_SIDE).contains(&y_stride)
            && ((system.width + 1) / 2..=2 * MAX_SIDE).contains(&uv_stride)
            && planes.iter().all(|plane| !plane.is_null());
        if !sound {
            return Err(Failure::Picture);
        }
        let (width, height) = (system.width as usize, system.height as usize);
        let (y_stride, uv_stride) = (y_stride as usize, uv_stride as usize);
        let plane = |data: *mut u8, stride: usize, width: usize, height: usize| {
            // SAFETY: the library's plane has `height` rows `stride` bytes
            // apart, of which the last need only be `width` long. It is not
            // touched again until a call that needs `&mut self`.
            unsafe { std::slice::from_raw_parts(data, stride * (height - 1) + width) }
        };
        let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
        Ok(Some(Planes {
            width,
            height,
            y: plane(planes[0], y_stride, width, height),
            u: plane(planes[1], uv_stride, chroma_width, chroma_height),
            v: plane(planes[2], uv_stride, chroma_width, chroma_height),
            y_stride,
            uv_stride,
        }))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the object came from `create` and is destroyed once, before
        // `_library` unloads the code.
        unsafe {
            (self.vtbl().uninitialize)(self.object.as_ptr());
            (self.destroy)(self.object.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::ffi::abi_check;

    #[test]
    fn declarations_match_the_headers() {
        let checks = [
            ("sizeof(SDecodingParam)", size_of::<DecodingParam>()),
            (
                "offsetof(SDecodingParam, uiTargetDqLayer)",
                offset_of!(DecodingParam, target_dq_layer),
            ),
            (
                "offsetof(SDecodingParam, eEcActiveIdc)",
                offset_of!(DecodingParam, error_concealment),
            ),
            (
                "offsetof(SDecodingParam, bParseOnly)",
                offset_of!(DecodingParam, parse_only),
            ),
            (
                "offsetof(SDecodingParam, sVideoProperty)",
                offset_of!(DecodingParam, video_property_size),
            ),
            ("sizeof(SVideoProperty)", VIDEO_PROPERTY_SIZE as usize),
            ("sizeof(SBufferInfo)", size_of::<BufferInfo>()),
            (
                "offsetof(SBufferInfo, UsrData.sSystemBuffer)",
                offset_of!(BufferInfo, system),
            ),
            (
                "offsetof(SBufferInfo, pDst)",
                offset_of!(BufferInfo, planes),
            ),
            (
                "offsetof(ISVCDecoderVtbl, DecodeFrameNoDelay)",
                offset_of!(Vtbl, decode_frame_no_delay),
            ),
            (
                "offsetof(ISVCDecoderVtbl, FlushFrame)",
                offset_of!(Vtbl, flush_frame),
            ),
            (
                "offsetof(ISVCDecoderVtbl, SetOption)",
                offset_of!(Vtbl, set_option),
            ),
            ("DECODER_OPTION_TRACE_LEVEL", OPTION_TRACE_LEVEL as usize),
            ("videoFormatI420", VIDEO_FORMAT_I420 as usize),
        ];
        let expressions: Vec<&str> = checks.iter().map(|&(c, _)| c).collect();
        let preamble = "#include <stdbool.h>\n#include <wels/codec_api.h>";
        let include = std::env::var("OPENH264_INCLUDE_DIR").ok();
        if let Some(actual) = abi_check::evaluate(
            "openh264-decoder",
            preamble,
            include.as_deref(),
            &expressions,
        ) {
            abi_check::compare("the OpenH264 decoder", &checks, &actual);
        }
    }
}
