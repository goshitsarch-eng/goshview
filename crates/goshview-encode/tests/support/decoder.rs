//! OpenH264's decoder, so tests can look at what the encoders produced.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
use std::mem::{offset_of, size_of};
use std::ptr::NonNull;

use libloading::Library;

use super::abi_check;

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
}

type CreateDecoder = unsafe extern "C" fn(*mut *mut Object) -> c_long;
type DestroyDecoder = unsafe extern "C" fn(*mut Object);

/// A decoded picture, its planes packed without padding.
#[derive(Debug, Clone)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

pub struct Decoder {
    object: NonNull<Object>,
    destroy: DestroyDecoder,
    _library: Library,
}

impl Decoder {
    pub fn new() -> Self {
        // SAFETY: the codec library the encoder under test uses.
        let library = ["libopenh264.so", "libopenh264.so.8", "libopenh264.so.7"]
            .iter()
            .find_map(|name| unsafe { Library::new(*name) }.ok())
            .expect("libopenh264 is needed to decode");
        // SAFETY: the types are those of `codec_api.h`, and the library is
        // kept alongside the pointers.
        let (create, destroy) = unsafe {
            (
                *library.get::<CreateDecoder>("WelsCreateDecoder").unwrap(),
                *library.get::<DestroyDecoder>("WelsDestroyDecoder").unwrap(),
            )
        };
        let mut object: *mut Object = std::ptr::null_mut();
        // SAFETY: writes the new decoder to `object`.
        assert_eq!(unsafe { create(&mut object) }, 0);
        let decoder = Self {
            object: NonNull::new(object).unwrap(),
            destroy,
            _library: library,
        };
        // SAFETY: zeros are valid for the parameters.
        let mut param: DecodingParam = unsafe { std::mem::zeroed() };
        param.target_dq_layer = u8::MAX;
        // VIDEO_BITSTREAM_AVC, and no error concealment: a damaged stream
        // should fail rather than be patched over.
        param.video_property_size = 8;
        // SAFETY: the object is a new decoder.
        let result = unsafe { (decoder.vtbl().initialize)(decoder.object.as_ptr(), &param) };
        assert_eq!(result, 0);
        decoder
    }

    fn vtbl(&self) -> &Vtbl {
        // SAFETY: a decoder object starts with its table pointer.
        unsafe { &**self.object.as_ptr() }
    }

    /// Takes the next access unit and returns a picture if one is ready. For
    /// Main and High streams that is the previous one: the decoder holds each
    /// back in case a later one is to be shown first.
    pub fn push(&mut self, access_unit: &[u8]) -> Option<Picture> {
        let mut planes = [std::ptr::null_mut(); 3];
        // SAFETY: zeros are valid for the buffer information.
        let mut info: BufferInfo = unsafe { std::mem::zeroed() };
        // SAFETY: the input is that long; the library owns the output.
        let state = unsafe {
            (self.vtbl().decode_frame_no_delay)(
                self.object.as_ptr(),
                access_unit.as_ptr(),
                access_unit.len() as c_int,
                planes.as_mut_ptr(),
                &mut info,
            )
        };
        assert_eq!(state, 0, "the decoder reported state {state:#x}");
        take(planes, &info)
    }

    /// The pictures still held, once the stream has ended.
    pub fn finish(self) -> Vec<Picture> {
        std::iter::from_fn(|| {
            let mut planes = [std::ptr::null_mut(); 3];
            // SAFETY: as above.
            let mut info: BufferInfo = unsafe { std::mem::zeroed() };
            // SAFETY: as above.
            let state = unsafe {
                (self.vtbl().flush_frame)(self.object.as_ptr(), planes.as_mut_ptr(), &mut info)
            };
            assert_eq!(state, 0, "the decoder reported state {state:#x}");
            take(planes, &info)
        })
        .collect()
    }
}

/// Copies the picture the decoder handed over, if it did.
fn take(planes: [*mut u8; 3], info: &BufferInfo) -> Option<Picture> {
    if info.status != 1 {
        return None;
    }
    let (width, height) = (info.system.width as usize, info.system.height as usize);
    let [y_stride, uv_stride] = info.system.stride.map(|s| s as usize);
    let copy = |plane: *mut u8, stride: usize, width: usize, height: usize| {
        let mut out = Vec::with_capacity(width * height);
        for row in 0..height {
            // SAFETY: the decoder's plane has `height` rows of `stride` bytes,
            // of which `width` are picture.
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(plane.add(row * stride), width)
            });
        }
        out
    };
    Some(Picture {
        width,
        height,
        y: copy(planes[0], y_stride, width, height),
        u: copy(planes[1], uv_stride, width / 2, height / 2),
        v: copy(planes[2], uv_stride, width / 2, height / 2),
    })
}

/// Decodes a stream from its first keyframe: one picture for each access unit,
/// in order.
pub fn decode<U: AsRef<[u8]>>(access_units: &[U]) -> Vec<Picture> {
    let mut decoder = Decoder::new();
    let mut pictures: Vec<Picture> = access_units
        .iter()
        .filter_map(|unit| decoder.push(unit.as_ref()))
        .collect();
    pictures.extend(decoder.finish());
    assert_eq!(pictures.len(), access_units.len(), "pictures went missing");
    pictures
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the object came from `create` and is destroyed once.
        unsafe {
            (self.vtbl().uninitialize)(self.object.as_ptr());
            (self.destroy)(self.object.as_ptr());
        }
    }
}

/// Checks the declarations above against the installed headers.
pub fn check_abi() {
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
        ("sizeof(SVideoProperty)", 8),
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
