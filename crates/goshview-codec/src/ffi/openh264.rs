//! The part of OpenH264's C API the encoder uses, declared by hand and checked
//! against `<wels/codec_api.h>` by this module's tests.
//!
//! OpenH264 2.6 added PSNR fields to the bitstream structures, so there are two
//! layouts to read, chosen by the version the library reports. The parameter
//! structures only grew at their ends.

use std::ffi::{c_int, c_uint, c_void};
use std::ptr::NonNull;

use libloading::Library;

use crate::convert::I420;

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) const SONAMES: [&str; 4] = [
    "libopenh264.so",
    "libopenh264.so.8",
    "libopenh264.so.7",
    "libopenh264.so.6",
];
/// Homebrew's, which a program is not shown by name alone.
#[cfg(target_os = "macos")]
pub(super) const SONAMES: [&str; 3] = [
    "libopenh264.dylib",
    "/opt/homebrew/lib/libopenh264.dylib",
    "/usr/local/lib/libopenh264.dylib",
];
#[cfg(windows)]
pub(super) const SONAMES: [&str; 3] = ["openh264.dll", "libopenh264-8.dll", "libopenh264-7.dll"];

const MAX_SPATIAL_LAYERS: usize = 4;
const MAX_LAYERS_OF_FRAME: usize = 128;
const MAX_SLICES: usize = 35;

const VIDEO_FORMAT_I420: c_int = 23;
const CAMERA_VIDEO_REAL_TIME: c_int = 0;
const RC_BITRATE_MODE: c_int = 1;
const LOW_COMPLEXITY: c_int = 0;
const CONSTANT_ID: c_int = 0;
const SM_SINGLE_SLICE: c_int = 0;
const LOG_QUIET: c_int = 0;
const SPATIAL_LAYER_0: c_int = 0;

const OPTION_DATAFORMAT: c_int = 0;
const OPTION_BITRATE: c_int = 5;
const OPTION_MAX_BITRATE: c_int = 6;
const OPTION_TRACE_LEVEL: c_int = 25;

const FRAME_INVALID: c_int = 0;
const FRAME_IDR: c_int = 1;
const FRAME_I: c_int = 2;
const FRAME_SKIP: c_int = 4;

#[repr(C)]
struct SliceArgument {
    slice_mode: c_int,
    slice_num: c_uint,
    slice_mb_num: [c_uint; MAX_SLICES],
    slice_size_constraint: c_uint,
}

#[repr(C)]
struct SpatialLayer {
    video_width: c_int,
    video_height: c_int,
    frame_rate: f32,
    spatial_bitrate: c_int,
    max_spatial_bitrate: c_int,
    profile_idc: c_int,
    level_idc: c_int,
    dlayer_qp: c_int,
    slice_argument: SliceArgument,
    video_signal_type_present: bool,
    video_format: u8,
    full_range: bool,
    color_description_present: bool,
    color_primaries: u8,
    transfer_characteristics: u8,
    color_matrix: u8,
    aspect_ratio_present: bool,
    aspect_ratio: c_int,
    aspect_ratio_width: u16,
    aspect_ratio_height: u16,
}

#[repr(C)]
struct EncParamExt {
    usage_type: c_int,
    pic_width: c_int,
    pic_height: c_int,
    target_bitrate: c_int,
    rc_mode: c_int,
    max_frame_rate: f32,
    temporal_layer_num: c_int,
    spatial_layer_num: c_int,
    spatial_layers: [SpatialLayer; MAX_SPATIAL_LAYERS],
    complexity_mode: c_int,
    intra_period: c_uint,
    num_ref_frame: c_int,
    sps_pps_id_strategy: c_int,
    prefix_nal_adding: bool,
    enable_ssei: bool,
    simulcast_avc: bool,
    padding_flag: c_int,
    entropy_coding_mode: c_int,
    enable_frame_skip: bool,
    max_bitrate: c_int,
    max_qp: c_int,
    min_qp: c_int,
    max_nal_size: c_uint,
    enable_long_term_reference: bool,
    ltr_ref_num: c_int,
    ltr_mark_period: c_uint,
    multiple_thread_idc: u16,
    use_load_balancing: bool,
    loop_filter_disable_idc: c_int,
    loop_filter_alpha_c0_offset: c_int,
    loop_filter_beta_offset: c_int,
    enable_denoise: bool,
    enable_background_detection: bool,
    enable_adaptive_quant: bool,
    enable_frame_cropping: bool,
    enable_scene_change_detect: bool,
    is_lossless_link: bool,
    fix_rc_overshoot: bool,
    idr_bitrate_ratio: c_int,
    psnr_y: bool,
    psnr_u: bool,
    psnr_v: bool,
}

/// The parameters with room after them for fields a newer library might add.
#[repr(C)]
struct ParamBuf {
    ext: EncParamExt,
    spare: [u8; 3072],
}

#[repr(C)]
struct Version {
    major: c_uint,
    minor: c_uint,
    revision: c_uint,
    reserved: c_uint,
}

#[repr(C)]
struct LayerBsInfo {
    temporal_id: u8,
    spatial_id: u8,
    quality_id: u8,
    frame_type: c_int,
    layer_type: u8,
    sub_seq_id: c_int,
    nal_count: c_int,
    nal_lengths: *const c_int,
    bitstream: *const u8,
    psnr: [f32; 3],
}

/// `LayerBsInfo` before OpenH264 2.6.
#[repr(C)]
struct LegacyLayerBsInfo {
    temporal_id: u8,
    spatial_id: u8,
    quality_id: u8,
    frame_type: c_int,
    layer_type: u8,
    sub_seq_id: c_int,
    nal_count: c_int,
    nal_lengths: *const c_int,
    bitstream: *const u8,
}

#[repr(C)]
struct FrameBsInfo<L> {
    layer_num: c_int,
    layers: [L; MAX_LAYERS_OF_FRAME],
    frame_type: c_int,
    frame_size_in_bytes: c_int,
    timestamp: i64,
}

/// What the two bitstream layouts have in common.
trait Layer {
    fn nals(&self) -> (c_int, *const c_int, *const u8);
}

impl Layer for LayerBsInfo {
    fn nals(&self) -> (c_int, *const c_int, *const u8) {
        (self.nal_count, self.nal_lengths, self.bitstream)
    }
}

impl Layer for LegacyLayerBsInfo {
    fn nals(&self) -> (c_int, *const c_int, *const u8) {
        (self.nal_count, self.nal_lengths, self.bitstream)
    }
}

#[repr(C)]
struct SourcePicture {
    color_format: c_int,
    stride: [c_int; 4],
    data: [*mut u8; 4],
    width: c_int,
    height: c_int,
    timestamp: i64,
    psnr_y: bool,
    psnr_u: bool,
    psnr_v: bool,
}

#[repr(C)]
struct BitrateInfo {
    layer: c_int,
    bitrate: c_int,
}

/// An encoder object is a pointer to its table of functions.
type Object = *const Vtbl;

#[repr(C)]
struct Vtbl {
    initialize: unsafe extern "C" fn(*mut Object, *const c_void) -> c_int,
    initialize_ext: unsafe extern "C" fn(*mut Object, *const EncParamExt) -> c_int,
    get_default_params: unsafe extern "C" fn(*mut Object, *mut EncParamExt) -> c_int,
    uninitialize: unsafe extern "C" fn(*mut Object) -> c_int,
    encode_frame: unsafe extern "C" fn(*mut Object, *const SourcePicture, *mut c_void) -> c_int,
    encode_parameter_sets: unsafe extern "C" fn(*mut Object, *mut c_void) -> c_int,
    // The C header leaves out the layer argument, but the C++ method behind the
    // entry takes one, -1 meaning every layer.
    force_intra_frame: unsafe extern "C" fn(*mut Object, bool, c_int) -> c_int,
    set_option: unsafe extern "C" fn(*mut Object, c_int, *mut c_void) -> c_int,
    get_option: unsafe extern "C" fn(*mut Object, c_int, *mut c_void) -> c_int,
}

type CreateEncoder = unsafe extern "C" fn(*mut *mut Object) -> c_int;
type DestroyEncoder = unsafe extern "C" fn(*mut Object);
type GetVersion = unsafe extern "C" fn(*mut Version);
type GetVersionByValue = unsafe extern "C" fn() -> Version;

struct Lib {
    create: CreateEncoder,
    destroy: DestroyEncoder,
    /// Whether the bitstream structures are those of 2.6 and later.
    has_psnr: bool,
    /// Keeps the function pointers valid.
    _library: Library,
}

fn has_psnr(major: c_uint, minor: c_uint) -> bool {
    (major, minor) >= (2, 6)
}

fn load() -> Option<Lib> {
    let library = super::load(&SONAMES)?;
    // SAFETY: the types are those `codec_api.h` declares for these names, and
    // `library` travels with the pointers.
    unsafe {
        let create = super::symbol(&library, "WelsCreateSVCEncoder")?;
        let destroy = super::symbol(&library, "WelsDestroySVCEncoder")?;
        let mut version = Version {
            major: 0,
            minor: 0,
            revision: 0,
            reserved: 0,
        };
        if let Some(get) = super::symbol::<GetVersion>(&library, "WelsGetCodecVersionEx") {
            get(&mut version);
        } else if let Some(get) =
            super::symbol::<GetVersionByValue>(&library, "WelsGetCodecVersion")
        {
            version = get();
        }
        Some(Lib {
            create,
            destroy,
            has_psnr: has_psnr(version.major, version.minor),
            _library: library,
        })
    }
}

/// A new, uninitialized encoder object.
fn create(lib: &Lib) -> Option<NonNull<Object>> {
    let mut object: *mut Object = std::ptr::null_mut();
    // SAFETY: `create` writes the new encoder's address to `object`.
    let created = unsafe { (lib.create)(&mut object) };
    let object = NonNull::new(object).filter(|_| created == 0)?;
    // SAFETY: a non-null object starts with its table pointer.
    let table = unsafe { *object.as_ptr() };
    (!table.is_null()).then_some(object)
}

/// Whether the library loads and can make an encoder. Loading is not enough:
/// Fedora ships a stand-in, `noopenh264`, that loads and refuses.
pub(crate) fn available() -> bool {
    load().is_some_and(|lib| {
        create(&lib).is_some_and(|object| {
            // SAFETY: the object is destroyed once, while the library is loaded.
            unsafe { (lib.destroy)(object.as_ptr()) };
            true
        })
    })
}

/// Set in a test, this thread's next encoders use what asks most of a decoder:
/// several reference pictures, some kept for the long term, and several slices.
#[cfg(test)]
pub(crate) mod demanding {
    thread_local!(pub(crate) static ENCODERS: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    });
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
    object: NonNull<Object>,
    width: u32,
    height: u32,
    /// Reused between frames; holds either layout.
    bitstream: Box<FrameBsInfo<LayerBsInfo>>,
    lib: Lib,
}

// SAFETY: an OpenH264 encoder is not tied to the thread that made it, and every
// call goes through `&mut self`, so no two threads are ever inside it at once.
// The pointers in `bitstream` are only read during `encode`.
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: `object` came from `create` and is destroyed once, before
        // `lib` unloads the code. Uninitializing an encoder that never got as
        // far as initializing is allowed.
        unsafe {
            (self.vtbl().uninitialize)(self.object.as_ptr());
            (self.lib.destroy)(self.object.as_ptr());
        }
    }
}

impl Encoder {
    fn vtbl(&self) -> &Vtbl {
        // SAFETY: `create` checked that both pointers are set, and the object
        // lives as long as `self`.
        unsafe { &**self.object.as_ptr() }
    }

    fn set_option<T>(&mut self, option: c_int, value: &mut T) -> c_int {
        let set = self.vtbl().set_option;
        // SAFETY: each caller passes the type the option is documented to take.
        unsafe {
            set(
                self.object.as_ptr(),
                option,
                (value as *mut T).cast::<c_void>(),
            )
        }
    }

    pub(crate) fn new(params: &Params) -> Result<Self, &'static str> {
        let lib = load().ok_or("libopenh264 is not installed")?;
        let object = create(&lib).ok_or("WelsCreateSVCEncoder failed")?;
        let mut encoder = Self {
            object,
            width: params.width,
            height: params.height,
            // SAFETY: integers and null pointers are all valid as zeros.
            bitstream: unsafe { Box::new(std::mem::zeroed()) },
            lib,
        };
        let mut trace_level = LOG_QUIET;
        encoder.set_option(OPTION_TRACE_LEVEL, &mut trace_level);
        encoder.initialize(params)?;
        let mut format = VIDEO_FORMAT_I420;
        encoder.set_option(OPTION_DATAFORMAT, &mut format);
        Ok(encoder)
    }

    fn initialize(&mut self, params: &Params) -> Result<(), &'static str> {
        // SAFETY: every field is a number or a boolean, so zeros are valid.
        let mut buffer: Box<ParamBuf> = unsafe { Box::new(std::mem::zeroed()) };
        let get_default = self.vtbl().get_default_params;
        // SAFETY: the buffer has room for the structure of any known version.
        // The pointer covers the whole buffer, not only `ext`.
        let got = unsafe {
            get_default(
                self.object.as_ptr(),
                (&raw mut *buffer).cast::<EncParamExt>(),
            )
        };
        if got != 0 {
            return Err("GetDefaultParams failed");
        }

        let (width, height) = (params.width as c_int, params.height as c_int);
        let bitrate = params.bitrate_bps as c_int;
        let ext = &mut buffer.ext;
        ext.usage_type = CAMERA_VIDEO_REAL_TIME;
        ext.pic_width = width;
        ext.pic_height = height;
        ext.target_bitrate = bitrate;
        ext.max_bitrate = bitrate;
        ext.rc_mode = RC_BITRATE_MODE;
        ext.max_frame_rate = params.fps as f32;
        ext.temporal_layer_num = 1;
        ext.spatial_layer_num = 1;
        ext.complexity_mode = LOW_COMPLEXITY;
        ext.intra_period = 0;
        ext.sps_pps_id_strategy = CONSTANT_ID;
        ext.prefix_nal_adding = false;
        ext.enable_ssei = false;
        ext.enable_frame_skip = false;
        ext.entropy_coding_mode = c_int::from(params.profile_idc != 66);
        ext.multiple_thread_idc = params.threads;
        ext.enable_denoise = false;
        ext.enable_background_detection = false;
        ext.enable_adaptive_quant = false;
        ext.enable_frame_cropping = true;
        ext.enable_scene_change_detect = false;

        let layer = &mut ext.spatial_layers[0];
        layer.video_width = width;
        layer.video_height = height;
        layer.frame_rate = params.fps as f32;
        layer.spatial_bitrate = bitrate;
        layer.max_spatial_bitrate = bitrate;
        layer.profile_idc = match params.profile_idc {
            66 | 77 | 100 => params.profile_idc.into(),
            _ => 100,
        };
        layer.level_idc = 0;
        layer.slice_argument.slice_mode = SM_SINGLE_SLICE;
        layer.video_signal_type_present = true;
        layer.video_format = 5;
        layer.full_range = false;
        layer.color_description_present = true;
        layer.color_primaries = 1;
        layer.transfer_characteristics = 13;
        layer.color_matrix = 1;

        #[cfg(test)]
        if demanding::ENCODERS.get() {
            /// `SM_FIXEDSLCNUM_SLICE`.
            const FIXED_SLICE_COUNT: c_int = 1;
            layer.slice_argument.slice_mode = FIXED_SLICE_COUNT;
            layer.slice_argument.slice_num = 4;
            ext.temporal_layer_num = 3;
            ext.num_ref_frame = 4;
            ext.enable_long_term_reference = true;
            ext.ltr_ref_num = 2;
            ext.ltr_mark_period = 3;
            ext.multiple_thread_idc = 1;
        }

        let initialize = self.vtbl().initialize_ext;
        let object = self.object.as_ptr();
        // SAFETY: `buffer` holds the library's own defaults with our changes.
        let start = |buffer: &ParamBuf| unsafe {
            initialize(object, (&raw const *buffer).cast::<EncParamExt>())
        };
        if start(&buffer) != 0 {
            buffer.ext.entropy_coding_mode = 0;
            buffer.ext.spatial_layers[0].profile_idc = 66;
            if start(&buffer) != 0 {
                return Err("InitializeExt failed");
            }
        }
        Ok(())
    }

    /// Encodes a picture and appends its NAL units to `out`. Returns whether
    /// they make a keyframe, or `None` if the encoder emitted nothing. `Err`
    /// holds the library's result code.
    pub(crate) fn encode(
        &mut self,
        picture: &mut I420,
        force_keyframe: bool,
        timestamp_ms: i64,
        out: &mut Vec<u8>,
    ) -> Result<Option<bool>, c_int> {
        // The library reads this many rows of each plane.
        assert_eq!(
            (picture.width(), picture.height()),
            (self.width, self.height)
        );
        let (y_stride, uv_stride) = (picture.y_stride() as c_int, picture.uv_stride() as c_int);
        let [y, u, v] = picture.planes_mut();
        let source = SourcePicture {
            color_format: VIDEO_FORMAT_I420,
            stride: [y_stride, uv_stride, uv_stride, 0],
            data: [
                y.as_mut_ptr(),
                u.as_mut_ptr(),
                v.as_mut_ptr(),
                std::ptr::null_mut(),
            ],
            width: self.width as c_int,
            height: self.height as c_int,
            timestamp: timestamp_ms,
            psnr_y: false,
            psnr_u: false,
            psnr_v: false,
        };

        if force_keyframe {
            let force = self.vtbl().force_intra_frame;
            // SAFETY: the object is an initialized encoder.
            unsafe { force(self.object.as_ptr(), true, -1) };
        }

        // SAFETY: zeros are valid for the structure, as above.
        unsafe { std::ptr::write_bytes(&raw mut *self.bitstream, 0, 1) };
        let encode = self.vtbl().encode_frame;
        // SAFETY: the planes outlive the call and are as large as the strides
        // and size say; `bitstream` is as large as either layout.
        let result = unsafe {
            encode(
                self.object.as_ptr(),
                &source,
                (&raw mut *self.bitstream).cast::<c_void>(),
            )
        };
        if result != 0 {
            return Err(result);
        }

        let bitstream: *const FrameBsInfo<LayerBsInfo> = &raw const *self.bitstream;
        // SAFETY: the library filled the buffer with the layout its version
        // uses, and its NAL pointers stay valid until the next call.
        let frame_type = unsafe {
            if self.lib.has_psnr {
                collect(&*bitstream, out)
            } else {
                collect(&*bitstream.cast::<FrameBsInfo<LegacyLayerBsInfo>>(), out)
            }
        };
        Ok(frame_type.map(|kind| kind == FRAME_IDR || kind == FRAME_I))
    }

    /// Changes the target and ceiling bitrate, `previous` being the one in use.
    pub(crate) fn set_bitrate(&mut self, previous: u32, bitrate_bps: u32) -> Result<(), c_int> {
        let mut info = BitrateInfo {
            layer: SPATIAL_LAYER_0,
            bitrate: bitrate_bps as c_int,
        };
        // The library refuses a ceiling below the target, so move the one that
        // makes room first.
        let order = if bitrate_bps >= previous {
            [OPTION_MAX_BITRATE, OPTION_BITRATE]
        } else {
            [OPTION_BITRATE, OPTION_MAX_BITRATE]
        };
        let results = order.map(|option| self.set_option(option, &mut info));
        match results.into_iter().find(|&result| result != 0) {
            None => Ok(()),
            Some(code) => Err(code),
        }
    }
}

/// Appends every layer's NAL units to `out` and returns the frame type, or
/// `None` when there is nothing to send.
///
/// # Safety
///
/// `info` must be as the library left it, so that each layer's lengths and
/// bytes can be read.
unsafe fn collect<L: Layer>(info: &FrameBsInfo<L>, out: &mut Vec<u8>) -> Option<c_int> {
    if info.frame_type == FRAME_SKIP || info.frame_type == FRAME_INVALID || info.layer_num <= 0 {
        return None;
    }
    let start = out.len();
    for layer in info.layers.iter().take(info.layer_num as usize) {
        let (count, lengths, bytes) = layer.nals();
        if count <= 0 || lengths.is_null() || bytes.is_null() {
            continue;
        }
        // SAFETY: `lengths` has `count` entries, and `bytes` holds that many
        // NAL units one after another.
        unsafe {
            let size = std::slice::from_raw_parts(lengths, count as usize)
                .iter()
                .map(|&length| length.max(0) as usize)
                .sum();
            out.extend_from_slice(std::slice::from_raw_parts(bytes, size));
        }
    }
    (out.len() > start).then_some(info.frame_type)
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::ffi::abi_check;

    #[test]
    fn versions_with_psnr_fields() {
        assert!(!has_psnr(2, 1));
        assert!(!has_psnr(2, 5));
        assert!(has_psnr(2, 6));
        assert!(has_psnr(3, 0));
    }

    /// Two layers of two NAL units and one, as either layout holds them.
    fn collects<L: Layer>(layer: impl Fn(c_int, *const c_int, *const u8) -> L) {
        let lengths = [[3, 2], [4, 0]];
        let bytes: [&[u8]; 2] = [&[1, 2, 3, 4, 5], &[6, 7, 8, 9]];
        let mut info = FrameBsInfo {
            layer_num: 2,
            layers: std::array::from_fn(|i| {
                let i = i.min(1);
                layer(2 - i as c_int, lengths[i].as_ptr(), bytes[i].as_ptr())
            }),
            frame_type: FRAME_IDR,
            frame_size_in_bytes: 9,
            timestamp: 0,
        };
        let mut out = vec![0];
        // SAFETY: the lengths and bytes above match.
        assert_eq!(unsafe { collect(&info, &mut out) }, Some(FRAME_IDR));
        assert_eq!(out, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

        for (frame_type, layer_num) in [(FRAME_SKIP, 2), (FRAME_INVALID, 2), (FRAME_IDR, 0)] {
            (info.frame_type, info.layer_num) = (frame_type, layer_num);
            // SAFETY: as above.
            assert_eq!(unsafe { collect(&info, &mut out) }, None);
        }
        assert_eq!(out.len(), 10);
    }

    #[test]
    fn layers_are_joined_in_either_layout() {
        collects(|nal_count, nal_lengths, bitstream| LayerBsInfo {
            temporal_id: 0,
            spatial_id: 0,
            quality_id: 0,
            frame_type: FRAME_IDR,
            layer_type: 0,
            sub_seq_id: 0,
            nal_count,
            nal_lengths,
            bitstream,
            psnr: [0.0; 3],
        });
        collects(|nal_count, nal_lengths, bitstream| LegacyLayerBsInfo {
            temporal_id: 0,
            spatial_id: 0,
            quality_id: 0,
            frame_type: FRAME_IDR,
            layer_type: 0,
            sub_seq_id: 0,
            nal_count,
            nal_lengths,
            bitstream,
        });
    }

    /// `OPENH264_INCLUDE_DIR` checks another version's headers, such as a
    /// pre-2.6 copy for the legacy layout.
    #[test]
    fn declarations_match_the_headers() {
        let include = std::env::var("OPENH264_INCLUDE_DIR").ok();
        let preamble = "#include <stdbool.h>\n#include <wels/codec_api.h>";
        let Some(sizes) = abi_check::evaluate(
            "openh264-layout",
            preamble,
            include.as_deref(),
            &["sizeof(SLayerBSInfo)"],
        ) else {
            return;
        };
        let legacy = sizes[0] == size_of::<LegacyLayerBsInfo>();

        macro_rules! field {
            ($c:literal, $rust:ty, $c_field:literal, $($field:tt)+) => {
                (
                    concat!("offsetof(", $c, ", ", $c_field, ")"),
                    offset_of!($rust, $($field)+),
                )
            };
        }
        let mut checks = vec![
            ("sizeof(SSliceArgument)", size_of::<SliceArgument>()),
            field!("SSliceArgument", SliceArgument, "uiSliceMode", slice_mode),
            field!("SSliceArgument", SliceArgument, "uiSliceNum", slice_num),
            field!(
                "SSliceArgument",
                SliceArgument,
                "uiSliceMbNum",
                slice_mb_num
            ),
            field!(
                "SSliceArgument",
                SliceArgument,
                "uiSliceSizeConstraint",
                slice_size_constraint
            ),
            ("sizeof(SSpatialLayerConfig)", size_of::<SpatialLayer>()),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "iVideoWidth",
                video_width
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "iVideoHeight",
                video_height
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "fFrameRate",
                frame_rate
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "iSpatialBitrate",
                spatial_bitrate
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "iMaxSpatialBitrate",
                max_spatial_bitrate
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "uiProfileIdc",
                profile_idc
            ),
            field!("SSpatialLayerConfig", SpatialLayer, "uiLevelIdc", level_idc),
            field!("SSpatialLayerConfig", SpatialLayer, "iDLayerQp", dlayer_qp),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "sSliceArgument",
                slice_argument
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "bVideoSignalTypePresent",
                video_signal_type_present
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "uiVideoFormat",
                video_format
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "bFullRange",
                full_range
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "bColorDescriptionPresent",
                color_description_present
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "uiColorPrimaries",
                color_primaries
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "uiTransferCharacteristics",
                transfer_characteristics
            ),
            field!(
                "SSpatialLayerConfig",
                SpatialLayer,
                "uiColorMatrix",
                color_matrix
            ),
            field!("SEncParamExt", EncParamExt, "iUsageType", usage_type),
            field!("SEncParamExt", EncParamExt, "iPicWidth", pic_width),
            field!("SEncParamExt", EncParamExt, "iPicHeight", pic_height),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iTargetBitrate",
                target_bitrate
            ),
            field!("SEncParamExt", EncParamExt, "iRCMode", rc_mode),
            field!("SEncParamExt", EncParamExt, "fMaxFrameRate", max_frame_rate),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iTemporalLayerNum",
                temporal_layer_num
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iSpatialLayerNum",
                spatial_layer_num
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "sSpatialLayers",
                spatial_layers
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iComplexityMode",
                complexity_mode
            ),
            field!("SEncParamExt", EncParamExt, "uiIntraPeriod", intra_period),
            field!("SEncParamExt", EncParamExt, "iNumRefFrame", num_ref_frame),
            field!(
                "SEncParamExt",
                EncParamExt,
                "eSpsPpsIdStrategy",
                sps_pps_id_strategy
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bPrefixNalAddingCtrl",
                prefix_nal_adding
            ),
            field!("SEncParamExt", EncParamExt, "bEnableSSEI", enable_ssei),
            field!("SEncParamExt", EncParamExt, "bSimulcastAVC", simulcast_avc),
            field!("SEncParamExt", EncParamExt, "iPaddingFlag", padding_flag),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iEntropyCodingModeFlag",
                entropy_coding_mode
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableFrameSkip",
                enable_frame_skip
            ),
            field!("SEncParamExt", EncParamExt, "iMaxBitrate", max_bitrate),
            field!(
                "SEncParamExt",
                EncParamExt,
                "iMultipleThreadIdc",
                multiple_thread_idc
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bUseLoadBalancing",
                use_load_balancing
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableDenoise",
                enable_denoise
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableBackgroundDetection",
                enable_background_detection
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableAdaptiveQuant",
                enable_adaptive_quant
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableFrameCroppingFlag",
                enable_frame_cropping
            ),
            field!(
                "SEncParamExt",
                EncParamExt,
                "bEnableSceneChangeDetect",
                enable_scene_change_detect
            ),
            ("sizeof(SSourcePicture) >= 72", 1),
            field!(
                "SSourcePicture",
                SourcePicture,
                "iColorFormat",
                color_format
            ),
            field!("SSourcePicture", SourcePicture, "iStride", stride),
            field!("SSourcePicture", SourcePicture, "pData", data),
            field!("SSourcePicture", SourcePicture, "iPicWidth", width),
            field!("SSourcePicture", SourcePicture, "iPicHeight", height),
            field!("SSourcePicture", SourcePicture, "uiTimeStamp", timestamp),
            ("sizeof(SBitrateInfo)", size_of::<BitrateInfo>()),
            ("sizeof(OpenH264Version)", size_of::<Version>()),
            (
                "offsetof(ISVCEncoderVtbl, InitializeExt)",
                offset_of!(Vtbl, initialize_ext),
            ),
            (
                "offsetof(ISVCEncoderVtbl, GetDefaultParams)",
                offset_of!(Vtbl, get_default_params),
            ),
            (
                "offsetof(ISVCEncoderVtbl, Uninitialize)",
                offset_of!(Vtbl, uninitialize),
            ),
            (
                "offsetof(ISVCEncoderVtbl, EncodeFrame)",
                offset_of!(Vtbl, encode_frame),
            ),
            (
                "offsetof(ISVCEncoderVtbl, ForceIntraFrame)",
                offset_of!(Vtbl, force_intra_frame),
            ),
            (
                "offsetof(ISVCEncoderVtbl, SetOption)",
                offset_of!(Vtbl, set_option),
            ),
            ("videoFormatI420", VIDEO_FORMAT_I420 as usize),
            ("CAMERA_VIDEO_REAL_TIME", CAMERA_VIDEO_REAL_TIME as usize),
            ("RC_BITRATE_MODE", RC_BITRATE_MODE as usize),
            ("LOW_COMPLEXITY", LOW_COMPLEXITY as usize),
            ("CONSTANT_ID", CONSTANT_ID as usize),
            ("SM_SINGLE_SLICE", SM_SINGLE_SLICE as usize),
            ("WELS_LOG_QUIET", LOG_QUIET as usize),
            ("SPATIAL_LAYER_0", SPATIAL_LAYER_0 as usize),
            ("ENCODER_OPTION_DATAFORMAT", OPTION_DATAFORMAT as usize),
            ("ENCODER_OPTION_BITRATE", OPTION_BITRATE as usize),
            ("ENCODER_OPTION_MAX_BITRATE", OPTION_MAX_BITRATE as usize),
            ("ENCODER_OPTION_TRACE_LEVEL", OPTION_TRACE_LEVEL as usize),
            ("videoFrameTypeInvalid", FRAME_INVALID as usize),
            ("videoFrameTypeIDR", FRAME_IDR as usize),
            ("videoFrameTypeI", FRAME_I as usize),
            ("videoFrameTypeSkip", FRAME_SKIP as usize),
        ];

        macro_rules! bitstream {
            ($layer:ty) => {
                checks.extend([
                    ("sizeof(SLayerBSInfo)", size_of::<$layer>()),
                    field!("SLayerBSInfo", $layer, "iNalCount", nal_count),
                    field!("SLayerBSInfo", $layer, "pNalLengthInByte", nal_lengths),
                    field!("SLayerBSInfo", $layer, "pBsBuf", bitstream),
                    ("sizeof(SFrameBSInfo)", size_of::<FrameBsInfo<$layer>>()),
                    field!("SFrameBSInfo", FrameBsInfo<$layer>, "iLayerNum", layer_num),
                    field!("SFrameBSInfo", FrameBsInfo<$layer>, "sLayerInfo", layers),
                    field!(
                        "SFrameBSInfo",
                        FrameBsInfo<$layer>,
                        "eFrameType",
                        frame_type
                    ),
                ])
            };
        }
        if legacy {
            bitstream!(LegacyLayerBsInfo);
        } else {
            bitstream!(LayerBsInfo);
            // Fields that only the newest headers have.
            checks.extend([
                ("sizeof(SEncParamExt)", size_of::<EncParamExt>()),
                ("sizeof(SSourcePicture)", size_of::<SourcePicture>()),
                field!("SEncParamExt", EncParamExt, "bPsnrV", psnr_v),
                field!("SSourcePicture", SourcePicture, "bPsnrV", psnr_v),
            ]);
        }

        let expressions: Vec<&str> = checks.iter().map(|&(c, _)| c).collect();
        let actual = abi_check::evaluate("openh264", preamble, include.as_deref(), &expressions)
            .expect("the header was there a moment ago");
        abi_check::compare("OpenH264", &checks, &actual);
    }
}
