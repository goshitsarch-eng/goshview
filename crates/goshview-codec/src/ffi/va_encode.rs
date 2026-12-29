//! The part of VA-API the hardware encoder uses, declared by hand and checked
//! against `<va/va.h>` by this module's tests. libva is loaded at run time, so
//! it is needed neither to build nor to start.
//!
//! The decoder's part is in `va.rs`; what the two share is declared twice so
//! that neither depends on the other.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

use libloading::Library;

pub(crate) const PROFILE_H264_MAIN: c_int = 6;
pub(crate) const PROFILE_H264_HIGH: c_int = 7;
pub(crate) const PROFILE_H264_CONSTRAINED_BASELINE: c_int = 13;
pub(crate) const PROFILE_HEVC_MAIN: c_int = 17;
const ENTRYPOINT_ENCODE: c_int = 6;
pub(crate) const RT_FORMAT_YUV420: u32 = 1;
const PROGRESSIVE: c_int = 1;
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");

const ATTRIBUTE_RT_FORMAT: c_int = 0;
const ATTRIBUTE_RATE_CONTROL: c_int = 5;
const ATTRIBUTE_PACKED_HEADERS: c_int = 10;
const ATTRIBUTE_MAX_WIDTH: c_int = 18;
const ATTRIBUTE_MAX_HEIGHT: c_int = 19;
/// What a driver answers for an attribute it does not know.
const NOT_SUPPORTED: u32 = 0x8000_0000;
/// Constant bitrate.
pub(crate) const RATE_CONTROL_CBR: u32 = 2;

const SURFACE_PIXEL_FORMAT: c_int = 1;
const SURFACE_MIN_WIDTH: c_int = 2;
const SURFACE_MAX_WIDTH: c_int = 3;
const SURFACE_MIN_HEIGHT: c_int = 4;
const SURFACE_MAX_HEIGHT: c_int = 5;
const SURFACE_SETTABLE: u32 = 2;
const VALUE_INTEGER: c_int = 1;

const CODED_BUFFER: c_int = 21;
const SEQUENCE_BUFFER: c_int = 22;
const PICTURE_BUFFER: c_int = 23;
const SLICE_BUFFER: c_int = 24;
const MISC_BUFFER: c_int = 27;
const MISC_FRAME_RATE: u32 = 0;
const MISC_RATE_CONTROL: u32 = 1;
const MISC_HRD: u32 = 5;

/// The coded buffer was too small for the picture.
const SEGMENT_OVERFLOW: u32 = 0x200;

/// No surface or buffer.
pub(crate) const INVALID_ID: u32 = u32::MAX;
pub(crate) const H264_INVALID: u32 = 0x01;
pub(crate) const H264_SHORT_TERM: u32 = 0x08;
pub(crate) const HEVC_INVALID: u32 = 0x01;
/// A reference shown before the current picture.
pub(crate) const HEVC_BEFORE: u32 = 0x10;

/// Where the members of `VAEncSequenceParameterBufferH264.seq_fields` start.
pub(crate) mod h264_sequence {
    /// `chroma_format_idc` of 1, in bits 0 and 1.
    pub const CHROMA_420: u32 = 1;
    pub const FRAMES_ONLY: u32 = 2;
    pub const DIRECT_8X8: u32 = 5;
    pub const FRAME_NUM_BITS: u32 = 6;
    pub const POC_TYPE: u32 = 10;
    pub const POC_LSB_BITS: u32 = 12;
}

/// Where the members of `VAEncSequenceParameterBufferH264.vui_fields` start.
pub(crate) mod h264_vui {
    pub const TIMING: u32 = 1;
    pub const RESTRICTION: u32 = 2;
    pub const MV_LENGTH_HORIZONTAL: u32 = 3;
    pub const MV_LENGTH_VERTICAL: u32 = 8;
    pub const FIXED_FRAME_RATE: u32 = 13;
    pub const MV_OVER_EDGES: u32 = 15;
}

/// Where the members of `VAEncPictureParameterBufferH264.pic_fields` start.
pub(crate) mod h264_picture {
    pub const IDR: u32 = 0;
    pub const REFERENCE: u32 = 1;
    pub const CABAC: u32 = 3;
    pub const TRANSFORM_8X8: u32 = 8;
    pub const DEBLOCKING_CONTROL: u32 = 9;
}

/// Where the members of `VAEncSequenceParameterBufferHEVC.seq_fields` start.
pub(crate) mod hevc_sequence {
    /// `chroma_format_idc` of 1, in bits 0 and 1.
    pub const CHROMA_420: u32 = 1;
    pub const LOW_DELAY: u32 = 16;
}

/// Where the members of `VAEncSequenceParameterBufferHEVC.vui_fields` start.
pub(crate) mod hevc_vui {
    pub const TIMING: u32 = 3;
}

/// Where the members of `VAEncPictureParameterBufferHEVC.pic_fields` start.
pub(crate) mod hevc_picture {
    pub const IDR: u32 = 0;
    /// 1 for an I picture, 2 for a P picture, in bits 1 to 3.
    pub const CODING_TYPE: u32 = 1;
    pub const REFERENCE: u32 = 4;
    pub const CU_QP_DELTA: u32 = 9;
    pub const FILTER_ACROSS_SLICES: u32 = 16;
}

/// Where the members of `VAEncSliceParameterBufferHEVC.slice_fields` start.
pub(crate) mod hevc_slice {
    pub const LAST: u32 = 0;
    pub const FILTER_ACROSS_SLICES: u32 = 12;
}

/// Where the members of `VAEncMiscParameterRateControl.rc_flags` start.
mod rate_flags {
    pub const NO_FRAME_SKIP: u32 = 1;
    pub const NO_STUFFING: u32 = 2;
}

/// `VAPictureH264`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureH264 {
    pub surface: u32,
    pub frame_idx: u32,
    pub flags: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    reserved: [u32; 4],
}

impl PictureH264 {
    /// An entry with no picture in it.
    pub(crate) const NONE: Self = Self::new(INVALID_ID, 0, H264_INVALID, 0);

    pub(crate) const fn new(surface: u32, frame_idx: u32, flags: u32, poc: i32) -> Self {
        Self {
            surface,
            frame_idx,
            flags,
            top_poc: poc,
            bottom_poc: poc,
            reserved: [0; 4],
        }
    }
}

/// `VAEncSequenceParameterBufferH264`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SequenceH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub width_in_mbs: u16,
    pub height_in_mbs: u16,
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    reserved: [u32; 4],
}

/// `VAEncPictureParameterBufferH264`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureParametersH264 {
    pub current: PictureH264,
    pub references: [PictureH264; 16],
    pub coded_buffer: u32,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub pic_fields: u32,
    reserved: [u32; 4],
}

/// `VAEncSliceParameterBufferH264`. Weighted prediction is never asked for.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SliceH264 {
    pub macroblock_address: u32,
    pub num_macroblocks: u32,
    pub macroblock_info: u32,
    /// 2 for I, 0 for P.
    pub slice_type: u8,
    pub pic_parameter_set_id: u8,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_active_override_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub list0: [PictureH264; 32],
    pub list1: [PictureH264; 32],
    luma_log2_weight_denom: u8,
    chroma_log2_weight_denom: u8,
    luma_weight_l0_flag: u8,
    luma_weight_l0: [i16; 32],
    luma_offset_l0: [i16; 32],
    chroma_weight_l0_flag: u8,
    chroma_weight_l0: [[i16; 2]; 32],
    chroma_offset_l0: [[i16; 2]; 32],
    luma_weight_l1_flag: u8,
    luma_weight_l1: [i16; 32],
    luma_offset_l1: [i16; 32],
    chroma_weight_l1_flag: u8,
    chroma_weight_l1: [[i16; 2]; 32],
    chroma_offset_l1: [[i16; 2]; 32],
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    reserved: [u32; 4],
}

/// `VAPictureHEVC`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureHevc {
    pub surface: u32,
    pub poc: i32,
    pub flags: u32,
    reserved: [u32; 4],
}

impl PictureHevc {
    /// An entry with no picture in it.
    pub(crate) const NONE: Self = Self::new(INVALID_ID, 0, HEVC_INVALID);

    pub(crate) const fn new(surface: u32, poc: i32, flags: u32) -> Self {
        Self {
            surface,
            poc,
            flags,
            reserved: [0; 4],
        }
    }
}

/// `VAEncSequenceParameterBufferHEVC`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SequenceHevc {
    pub general_profile_idc: u8,
    pub general_level_idc: u8,
    pub general_tier_flag: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub width: u16,
    pub height: u16,
    pub seq_fields: u32,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pcm_sample_bit_depth_luma_minus1: u32,
    pcm_sample_bit_depth_chroma_minus1: u32,
    log2_min_pcm_luma_coding_block_size_minus3: u32,
    log2_max_pcm_luma_coding_block_size_minus3: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub vui_num_units_in_tick: u32,
    pub vui_time_scale: u32,
    pub min_spatial_segmentation_idc: u16,
    pub max_bytes_per_pic_denom: u8,
    pub max_bits_per_min_cu_denom: u8,
    scc_fields: u32,
    reserved: [u32; 7],
}

/// `VAEncPictureParameterBufferHEVC`. Tiles are never asked for.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureParametersHevc {
    pub current: PictureHevc,
    pub references: [PictureHevc; 15],
    pub coded_buffer: u32,
    pub collocated_ref_pic_index: u8,
    pub last_picture: u8,
    pub pic_init_qp: u8,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    num_tile_columns_minus1: u8,
    num_tile_rows_minus1: u8,
    column_width_minus1: [u8; 19],
    row_height_minus1: [u8; 21],
    pub log2_parallel_merge_level_minus2: u8,
    pub ctu_max_bitsize_allowed: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub slice_pic_parameter_set_id: u8,
    pub nal_unit_type: u8,
    pub pic_fields: u32,
    hierarchical_level_plus1: u8,
    byte_reserved: u8,
    scc_fields: u16,
    reserved: [u32; 15],
}

/// `VAEncSliceParameterBufferHEVC`. Weighted prediction is never asked for.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SliceHevc {
    pub slice_segment_address: u32,
    pub num_ctu_in_slice: u32,
    /// 2 for I, 1 for P.
    pub slice_type: u8,
    pub slice_pic_parameter_set_id: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub list0: [PictureHevc; 15],
    pub list1: [PictureHevc; 15],
    luma_log2_weight_denom: u8,
    delta_chroma_log2_weight_denom: i8,
    delta_luma_weight_l0: [i8; 15],
    luma_offset_l0: [i8; 15],
    delta_chroma_weight_l0: [[i8; 2]; 15],
    chroma_offset_l0: [[i8; 2]; 15],
    delta_luma_weight_l1: [i8; 15],
    luma_offset_l1: [i8; 15],
    delta_chroma_weight_l1: [[i8; 2]; 15],
    chroma_offset_l1: [[i8; 2]; 15],
    pub max_num_merge_cand: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub slice_beta_offset_div2: i8,
    pub slice_tc_offset_div2: i8,
    pub slice_fields: u32,
    pred_weight_table_bit_offset: u32,
    pred_weight_table_bit_length: u32,
    reserved: [u32; 6],
}

/// `VAEncMiscParameterRateControl` behind the word that says what it is.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RateControl {
    kind: u32,
    bits_per_second: u32,
    /// The target as a percentage of `bits_per_second`; 100 is constant.
    target_percentage: u32,
    /// Milliseconds the rate is averaged over.
    window_size: u32,
    initial_qp: u32,
    min_qp: u32,
    basic_unit_size: u32,
    flags: u32,
    icq_quality_factor: u32,
    max_qp: u32,
    quality_factor: u32,
    target_frame_size: u32,
    reserved: [u32; 4],
}

/// `VAEncMiscParameterHRD` behind the word that says what it is.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hrd {
    kind: u32,
    /// Both in bits.
    initial_buffer_fullness: u32,
    buffer_size: u32,
    reserved: [u32; 4],
}

/// `VAEncMiscParameterFrameRate` behind the word that says what it is.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameRate {
    kind: u32,
    /// Frames a second, over a divisor in the top half if that is not zero.
    framerate: u32,
    flags: u32,
    reserved: [u32; 4],
}

/// Gives a structure the value C's `{0}` would, for the caller to fill in.
macro_rules! zeroed_default {
    ($($name:ty),*) => {$(
        impl Default for $name {
            fn default() -> Self {
                // SAFETY: the structure holds only integers and arrays of them.
                unsafe { std::mem::zeroed() }
            }
        }
    )*};
}
zeroed_default!(
    SequenceH264,
    PictureParametersH264,
    SliceH264,
    SequenceHevc,
    PictureParametersHevc,
    SliceHevc,
    Image
);

impl RateControl {
    /// A constant bitrate, with frames neither skipped nor padded.
    pub(crate) fn constant(bits_per_second: u32, window_size: u32, qp: [u32; 3]) -> Self {
        let [initial_qp, min_qp, max_qp] = qp;
        Self {
            kind: MISC_RATE_CONTROL,
            bits_per_second,
            target_percentage: 100,
            window_size,
            initial_qp,
            min_qp,
            basic_unit_size: 0,
            flags: 1 << rate_flags::NO_FRAME_SKIP | 1 << rate_flags::NO_STUFFING,
            icq_quality_factor: 0,
            max_qp,
            quality_factor: 0,
            target_frame_size: 0,
            reserved: [0; 4],
        }
    }
}

impl Hrd {
    /// A buffer of `buffer_size` bits that starts full.
    pub(crate) fn full(buffer_size: u32) -> Self {
        Self {
            kind: MISC_HRD,
            initial_buffer_fullness: buffer_size,
            buffer_size,
            reserved: [0; 4],
        }
    }
}

impl FrameRate {
    pub(crate) fn new(frames_per_second: u32) -> Self {
        Self {
            kind: MISC_FRAME_RATE,
            framerate: frames_per_second,
            flags: 0,
            reserved: [0; 4],
        }
    }
}

/// A structure libva takes whole as a parameter buffer.
///
/// # Safety
///
/// The type must be laid out as the header's structure of buffer type `KIND`,
/// and hold nothing but integers.
pub(crate) unsafe trait Buffer {
    const KIND: c_int;
}

macro_rules! buffers {
    ($($kind:ident: $($name:ty),*;)*) => {$($(
        // SAFETY: declared above from the header and compared with it by this
        // module's test.
        unsafe impl Buffer for $name {
            const KIND: c_int = $kind;
        }
    )*)*};
}
buffers! {
    SEQUENCE_BUFFER: SequenceH264, SequenceHevc;
    PICTURE_BUFFER: PictureParametersH264, PictureParametersHevc;
    SLICE_BUFFER: SliceH264, SliceHevc;
    MISC_BUFFER: RateControl, Hrd, FrameRate;
}

/// One parameter structure, to be handed to the driver with a picture.
#[derive(Clone, Copy)]
pub(crate) struct Parameter<'a> {
    kind: c_int,
    data: *const c_void,
    size: usize,
    borrowed: PhantomData<&'a ()>,
}

impl<'a> Parameter<'a> {
    pub(crate) fn new<T: Buffer>(value: &'a T) -> Self {
        Self {
            kind: T::KIND,
            data: (&raw const *value).cast(),
            size: size_of::<T>(),
            borrowed: PhantomData,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ConfigAttribute {
    kind: c_int,
    value: u32,
}

/// `VASurfaceAttrib`.
#[repr(C)]
#[derive(Clone, Copy)]
struct SurfaceAttribute {
    kind: c_int,
    flags: u32,
    value_kind: c_int,
    value: Value,
}

/// The union in `VAGenericValue`, of which only the integer is used.
#[repr(C)]
#[derive(Clone, Copy)]
union Value {
    integer: i32,
    _pointer: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    masks: [u32; 4],
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Image {
    id: u32,
    format: ImageFormat,
    buffer: u32,
    width: u16,
    height: u16,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    num_palette_entries: i32,
    entry_bytes: i32,
    component_order: [i8; 4],
    reserved: [u32; 4],
}

/// `VACodedBufferSegment`: one stretch of what the driver encoded.
#[repr(C)]
struct Segment {
    size: u32,
    bit_offset: u32,
    status: u32,
    reserved: u32,
    data: *mut c_void,
    next: *mut Segment,
    more_reserved: [u32; 4],
}

type Handle = *mut c_void;
type Status = c_int;
type Callback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

/// Declares the functions of a library and loads them all or none.
macro_rules! functions {
    ($api:ident { $($field:ident: $symbol:literal fn($($argument:ty),*) -> $result:ty;)* }) => {
        struct $api {
            $($field: unsafe extern "C" fn($($argument),*) -> $result,)*
        }

        impl $api {
            fn load(library: &Library) -> Option<Self> {
                // SAFETY: the types are those of the headers, and the library
                // outlives the pointers.
                unsafe {
                    Some(Self {
                        $($field: super::symbol(library, $symbol)?,)*
                    })
                }
            }
        }
    };
}

functions!(Api {
    set_info_callback: "vaSetInfoCallback" fn(Handle, Callback, *mut c_void) -> Callback;
    initialize: "vaInitialize" fn(Handle, *mut c_int, *mut c_int) -> Status;
    terminate: "vaTerminate" fn(Handle) -> Status;
    max_entrypoints: "vaMaxNumEntrypoints" fn(Handle) -> c_int;
    query_entrypoints: "vaQueryConfigEntrypoints" fn(Handle, c_int, *mut c_int, *mut c_int) -> Status;
    get_attributes: "vaGetConfigAttributes" fn(Handle, c_int, c_int, *mut ConfigAttribute, c_int) -> Status;
    create_config: "vaCreateConfig" fn(Handle, c_int, c_int, *mut ConfigAttribute, c_int, *mut u32) -> Status;
    destroy_config: "vaDestroyConfig" fn(Handle, u32) -> Status;
    query_surface_attributes: "vaQuerySurfaceAttributes" fn(Handle, u32, *mut SurfaceAttribute, *mut c_uint) -> Status;
    create_surfaces: "vaCreateSurfaces" fn(Handle, c_uint, c_uint, c_uint, *mut u32, c_uint, *mut SurfaceAttribute, c_uint) -> Status;
    destroy_surfaces: "vaDestroySurfaces" fn(Handle, *mut u32, c_int) -> Status;
    create_context: "vaCreateContext" fn(Handle, u32, c_int, c_int, c_int, *mut u32, c_int, *mut u32) -> Status;
    destroy_context: "vaDestroyContext" fn(Handle, u32) -> Status;
    create_buffer: "vaCreateBuffer" fn(Handle, u32, c_int, c_uint, c_uint, *mut c_void, *mut u32) -> Status;
    destroy_buffer: "vaDestroyBuffer" fn(Handle, u32) -> Status;
    begin_picture: "vaBeginPicture" fn(Handle, u32, u32) -> Status;
    render_picture: "vaRenderPicture" fn(Handle, u32, *mut u32, c_int) -> Status;
    end_picture: "vaEndPicture" fn(Handle, u32) -> Status;
    sync_surface: "vaSyncSurface" fn(Handle, u32) -> Status;
    derive_image: "vaDeriveImage" fn(Handle, u32, *mut Image) -> Status;
    destroy_image: "vaDestroyImage" fn(Handle, u32) -> Status;
    map_buffer: "vaMapBuffer" fn(Handle, u32, *mut *mut c_void) -> Status;
    unmap_buffer: "vaUnmapBuffer" fn(Handle, u32) -> Status;
});

functions!(DrmApi {
    get_display: "vaGetDisplayDRM" fn(c_int) -> Handle;
});

/// A libva call failed, with the status it gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failed {
    pub call: &'static str,
    pub status: i32,
}

fn check(status: Status, call: &'static str) -> Result<(), Failed> {
    (status == 0).then_some(()).ok_or(Failed { call, status })
}

/// The driver did something libva's rules do not allow.
fn broken(call: &'static str) -> Failed {
    Failed { call, status: -1 }
}

/// What a driver says about encoding one profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Abilities {
    /// `VA_RT_FORMAT_*` bits.
    pub formats: u32,
    /// `VA_RC_*` bits.
    pub rate_control: u32,
    /// The headers the driver takes ready made. None means it writes them all
    /// itself.
    pub packed_headers: u32,
    /// The largest picture, where the driver says.
    pub max_size: Option<(u32, u32)>,
}

/// The pictures a driver says it takes to encode. A side it says nothing of
/// is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub min_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

/// A GPU, opened through VA-API to see what it encodes.
pub(crate) struct Display {
    api: Api,
    handle: NonNull<c_void>,
    _node: File,
    _libraries: [Library; 2],
}

// SAFETY: libva allows a display to be used from any thread, and every call
// goes through `&self` or `&mut self` of the one owner.
unsafe impl Send for Display {}

impl Display {
    /// The first render node whose driver encodes one of `profiles`.
    pub(crate) fn open(profiles: &[c_int]) -> Option<Self> {
        (128..136).find_map(|number| {
            let display = Self::open_node(&format!("/dev/dri/renderD{number}"))?;
            profiles
                .iter()
                .any(|&profile| display.encodes(profile))
                .then_some(display)
        })
    }

    fn open_node(path: &str) -> Option<Self> {
        let node = File::options().read(true).write(true).open(path).ok()?;
        let libraries = [
            super::load(&["libva.so.2"])?,
            super::load(&["libva-drm.so.2"])?,
        ];
        let api = Api::load(&libraries[0])?;
        let drm = DrmApi::load(&libraries[1])?;
        // SAFETY: the descriptor is a render node, kept open with the display.
        let handle = NonNull::new(unsafe { (drm.get_display)(node.as_raw_fd()) })?;
        let (mut major, mut minor) = (0, 0);
        // SAFETY: a new display; no callback stops libva reporting progress.
        let status = unsafe {
            (api.set_info_callback)(handle.as_ptr(), None, std::ptr::null_mut());
            (api.initialize)(handle.as_ptr(), &mut major, &mut minor)
        };
        if status != 0 {
            // SAFETY: a display that would not start is still to be freed.
            unsafe { (api.terminate)(handle.as_ptr()) };
            return None;
        }
        Some(Self {
            api,
            handle,
            _node: node,
            _libraries: libraries,
        })
    }

    fn encodes(&self, profile: c_int) -> bool {
        // SAFETY: the display is initialized.
        let limit = unsafe { (self.api.max_entrypoints)(self.handle.as_ptr()) };
        let mut entrypoints = vec![0; usize::try_from(limit).unwrap_or(0)];
        let mut count = 0;
        // SAFETY: there is room for as many entries as libva asked for.
        let status = unsafe {
            (self.api.query_entrypoints)(
                self.handle.as_ptr(),
                profile,
                entrypoints.as_mut_ptr(),
                &mut count,
            )
        };
        let count = usize::try_from(count).unwrap_or(0).min(entrypoints.len());
        status == 0 && entrypoints[..count].contains(&ENTRYPOINT_ENCODE)
    }

    /// What the driver says about encoding `profile`, if it does at all.
    pub(crate) fn abilities(&self, profile: c_int) -> Option<Abilities> {
        if !self.encodes(profile) {
            return None;
        }
        let mut attributes = [
            ATTRIBUTE_RT_FORMAT,
            ATTRIBUTE_RATE_CONTROL,
            ATTRIBUTE_PACKED_HEADERS,
            ATTRIBUTE_MAX_WIDTH,
            ATTRIBUTE_MAX_HEIGHT,
        ]
        .map(|kind| ConfigAttribute {
            kind,
            value: NOT_SUPPORTED,
        });
        // SAFETY: the list holds that many attributes, which libva fills in.
        let status = unsafe {
            (self.api.get_attributes)(
                self.handle.as_ptr(),
                profile,
                ENTRYPOINT_ENCODE,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
            )
        };
        if status != 0 {
            return None;
        }
        let [formats, rate_control, packed_headers, width, height] =
            attributes.map(|attribute| Some(attribute.value).filter(|&v| v != NOT_SUPPORTED));
        Some(Abilities {
            formats: formats.unwrap_or(0),
            rate_control: rate_control.unwrap_or(0),
            packed_headers: packed_headers.unwrap_or(0),
            max_size: width.zip(height),
        })
    }

    /// The sizes of picture the driver takes to encode `profile`, as far as it
    /// says. Nothing is started to find out.
    pub(crate) fn sizes(&self, profile: c_int, rate_control: u32) -> Sizes {
        let handle = self.handle.as_ptr();
        let mut sizes = Sizes::default();
        let Ok(config) = self.config(profile, rate_control) else {
            return sizes;
        };
        let mut count: c_uint = 0;
        // SAFETY: without a list, libva only counts the attributes.
        let status = unsafe {
            (self.api.query_surface_attributes)(handle, config, std::ptr::null_mut(), &mut count)
        };
        let mut attributes = vec![
            SurfaceAttribute {
                kind: 0,
                flags: 0,
                value_kind: 0,
                value: Value { integer: 0 },
            };
            if status == 0 { count as usize } else { 0 }
        ];
        // SAFETY: the list has room for as many attributes as libva counted,
        // and `count` says so.
        let status = unsafe {
            (self.api.query_surface_attributes)(handle, config, attributes.as_mut_ptr(), &mut count)
        };
        // SAFETY: the config was made above and nothing else uses it.
        unsafe { (self.api.destroy_config)(handle, config) };
        if status != 0 {
            return sizes;
        }
        for attribute in attributes.iter().take(count as usize) {
            if attribute.value_kind != VALUE_INTEGER {
                continue;
            }
            // SAFETY: the driver said the value is the integer.
            let value = u32::try_from(unsafe { attribute.value.integer }).ok();
            match attribute.kind {
                SURFACE_MIN_WIDTH => sizes.min_width = value,
                SURFACE_MIN_HEIGHT => sizes.min_height = value,
                SURFACE_MAX_WIDTH => sizes.max_width = value,
                SURFACE_MAX_HEIGHT => sizes.max_height = value,
                _ => {}
            }
        }
        sizes
    }

    /// A configuration for encoding `profile`, for the caller to destroy.
    fn config(&self, profile: c_int, rate_control: u32) -> Result<u32, Failed> {
        let mut attributes = [
            ConfigAttribute {
                kind: ATTRIBUTE_RT_FORMAT,
                value: RT_FORMAT_YUV420,
            },
            ConfigAttribute {
                kind: ATTRIBUTE_RATE_CONTROL,
                value: rate_control,
            },
        ];
        let mut config = INVALID_ID;
        // SAFETY: the list holds that many attributes.
        check(
            unsafe {
                (self.api.create_config)(
                    self.handle.as_ptr(),
                    profile,
                    ENTRYPOINT_ENCODE,
                    attributes.as_mut_ptr(),
                    attributes.len() as c_int,
                    &mut config,
                )
            },
            "vaCreateConfig",
        )?;
        Ok(config)
    }

    /// Sets the driver up to encode pictures of `visible` size, which it codes
    /// as blocks covering `coded`. On failure everything is released.
    pub(crate) fn encoder(
        self,
        profile: c_int,
        rate_control: u32,
        visible: (u32, u32),
        coded: (u32, u32),
    ) -> Result<Encoder, Failed> {
        let mut encoder = Encoder {
            display: self,
            config: INVALID_ID,
            context: INVALID_ID,
            input: INVALID_ID,
            reconstructed: [INVALID_ID; 2],
            coded: INVALID_ID,
            coded_size: 0,
            visible,
        };
        // On error, dropping the encoder releases what was made.
        encoder.start(profile, rate_control, coded)?;
        Ok(encoder)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: the display is initialized and terminated once, before the
        // libraries unload.
        unsafe { (self.api.terminate)(self.handle.as_ptr()) };
    }
}

/// The picture being put into a surface: NV12, rows `pitch` bytes apart.
pub(crate) struct Nv12<'a> {
    pub data: &'a mut [u8],
    pub y_offset: usize,
    pub y_pitch: usize,
    pub uv_offset: usize,
    pub uv_pitch: usize,
    pub width: usize,
    pub height: usize,
}

/// A driver set up to encode pictures of one size.
pub(crate) struct Encoder {
    display: Display,
    config: u32,
    context: u32,
    /// Where each picture is put to be encoded.
    input: u32,
    /// Where the driver keeps what a decoder would see of the last two
    /// pictures, to predict the next from.
    reconstructed: [u32; 2],
    /// Where the driver leaves the encoded picture.
    coded: u32,
    coded_size: usize,
    visible: (u32, u32),
}

impl Encoder {
    fn start(
        &mut self,
        profile: c_int,
        rate_control: u32,
        coded: (u32, u32),
    ) -> Result<(), Failed> {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        self.config = self.display.config(profile, rate_control)?;
        let mut nv12 = [SurfaceAttribute {
            kind: SURFACE_PIXEL_FORMAT,
            flags: SURFACE_SETTABLE,
            value_kind: VALUE_INTEGER,
            value: Value {
                integer: FOURCC_NV12 as i32,
            },
        }];
        let mut input = INVALID_ID;
        // SAFETY: there is room for one surface, and one attribute is given.
        check(
            unsafe {
                (api.create_surfaces)(
                    handle,
                    RT_FORMAT_YUV420,
                    self.visible.0,
                    self.visible.1,
                    &mut input,
                    1,
                    nv12.as_mut_ptr(),
                    1,
                )
            },
            "vaCreateSurfaces",
        )?;
        self.input = input;
        let mut reconstructed = [INVALID_ID; 2];
        // SAFETY: there is room for two surfaces, and one attribute is given.
        check(
            unsafe {
                (api.create_surfaces)(
                    handle,
                    RT_FORMAT_YUV420,
                    coded.0,
                    coded.1,
                    reconstructed.as_mut_ptr(),
                    2,
                    nv12.as_mut_ptr(),
                    1,
                )
            },
            "vaCreateSurfaces",
        )?;
        self.reconstructed = reconstructed;
        let mut context = INVALID_ID;
        // SAFETY: the surfaces were just made.
        check(
            unsafe {
                (api.create_context)(
                    handle,
                    self.config,
                    coded.0 as c_int,
                    coded.1 as c_int,
                    PROGRESSIVE,
                    reconstructed.as_mut_ptr(),
                    2,
                    &mut context,
                )
            },
            "vaCreateContext",
        )?;
        self.context = context;
        // More than a picture that did not compress at all, as FFmpeg allows.
        let size = 3 * coded.0 as usize * coded.1 as usize + (1 << 16);
        let size_c = c_uint::try_from(size).map_err(|_| broken("vaCreateBuffer"))?;
        let mut buffer = INVALID_ID;
        // SAFETY: a coded buffer takes no data; the driver allocates it.
        check(
            unsafe {
                (api.create_buffer)(
                    handle,
                    context,
                    CODED_BUFFER,
                    size_c,
                    1,
                    std::ptr::null_mut(),
                    &mut buffer,
                )
            },
            "vaCreateBuffer",
        )?;
        self.coded = buffer;
        self.coded_size = size;
        Ok(())
    }

    /// What libva calls the surface that holds reconstruction `index`, 0 or 1.
    pub(crate) fn reconstructed(&self, index: usize) -> u32 {
        self.reconstructed[index]
    }

    /// What libva calls the buffer encoded pictures are left in, for the
    /// picture parameters to name.
    pub(crate) fn coded_buffer(&self) -> u32 {
        self.coded
    }

    /// Lets `fill` write the next picture to encode.
    pub(crate) fn upload(&mut self, fill: impl FnOnce(Nv12<'_>)) -> Result<(), Failed> {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        let mut image = Image::default();
        // SAFETY: the surface is this encoder's and the image is writable.
        check(
            unsafe { (api.derive_image)(handle, self.input, &mut image) },
            "vaDeriveImage",
        )?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the buffer is the image's.
        let map = check(
            unsafe { (api.map_buffer)(handle, image.buffer, &mut mapped) },
            "vaMapBuffer",
        );
        let filled = map.and_then(|()| {
            let (width, height) = (self.visible.0 as usize, self.visible.1 as usize);
            let size = image.data_size as usize;
            let [y_pitch, uv_pitch, _] = image.pitches.map(|pitch| pitch as usize);
            let [y_offset, uv_offset, _] = image.offsets.map(|offset| offset as usize);
            // The rows written below must lie inside what was mapped.
            let fits = |offset: usize, pitch: usize, rows: usize| {
                pitch >= width
                    && rows
                        .checked_sub(1)
                        .and_then(|above| above.checked_mul(pitch))
                        .and_then(|above| above.checked_add(offset)?.checked_add(width))
                        .is_some_and(|end| end <= size)
            };
            let usable = !mapped.is_null()
                && image.format.fourcc == FOURCC_NV12
                && image.num_planes == 2
                && usize::from(image.width) >= width
                && usize::from(image.height) >= height
                && fits(y_offset, y_pitch, height)
                && fits(uv_offset, uv_pitch, height / 2);
            if usable {
                // SAFETY: a mapped image buffer is `data_size` bytes, until it
                // is unmapped below, and nothing else refers to it meanwhile.
                let data = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), size) };
                fill(Nv12 {
                    data,
                    y_offset,
                    y_pitch,
                    uv_offset,
                    uv_pitch,
                    width,
                    height,
                });
            }
            // SAFETY: mapped above; the slice is not used again.
            let unmapped = check(
                unsafe { (api.unmap_buffer)(handle, image.buffer) },
                "vaUnmapBuffer",
            );
            if usable {
                unmapped
            } else {
                Err(broken("vaDeriveImage"))
            }
        });
        // SAFETY: derived above and destroyed once.
        unsafe { (api.destroy_image)(handle, image.id) };
        filled
    }

    /// Encodes the uploaded picture as `parameters` say and waits for it. What
    /// the driver made replaces `out`.
    pub(crate) fn encode(
        &mut self,
        parameters: &[Parameter<'_>],
        out: &mut Vec<u8>,
    ) -> Result<(), Failed> {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        let mut buffers = Vec::with_capacity(parameters.len());
        let rendered = self.render(parameters, &mut buffers);
        for buffer in buffers {
            // SAFETY: made by `render`, and the driver has finished with it.
            unsafe { (api.destroy_buffer)(handle, buffer) };
        }
        rendered?;
        // SAFETY: the surface is this encoder's.
        check(
            unsafe { (api.sync_surface)(handle, self.input) },
            "vaSyncSurface",
        )?;
        self.collect(out)
    }

    fn render(&self, parameters: &[Parameter<'_>], buffers: &mut Vec<u32>) -> Result<(), Failed> {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        for parameter in parameters {
            let size = c_uint::try_from(parameter.size).map_err(|_| broken("vaCreateBuffer"))?;
            let mut buffer = 0;
            // SAFETY: the parameter borrows a structure of `size` bytes, which
            // libva copies and does not write.
            let status = unsafe {
                (api.create_buffer)(
                    handle,
                    self.context,
                    parameter.kind,
                    size,
                    1,
                    parameter.data.cast_mut(),
                    &mut buffer,
                )
            };
            check(status, "vaCreateBuffer")?;
            buffers.push(buffer);
        }
        // SAFETY: the context and surface are this encoder's.
        check(
            unsafe { (api.begin_picture)(handle, self.context, self.input) },
            "vaBeginPicture",
        )?;
        // SAFETY: the list holds that many buffers.
        let rendered = check(
            unsafe {
                (api.render_picture)(
                    handle,
                    self.context,
                    buffers.as_mut_ptr(),
                    buffers.len() as c_int,
                )
            },
            "vaRenderPicture",
        );
        // SAFETY: a picture was begun, and is ended even after a failure.
        let ended = check(
            unsafe { (api.end_picture)(handle, self.context) },
            "vaEndPicture",
        );
        rendered.and(ended)
    }

    /// Copies the encoded picture out of the coded buffer.
    fn collect(&self, out: &mut Vec<u8>) -> Result<(), Failed> {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        out.clear();
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the buffer is this encoder's.
        check(
            unsafe { (api.map_buffer)(handle, self.coded, &mut mapped) },
            "vaMapBuffer",
        )?;
        let mut segment = mapped.cast::<Segment>().cast_const();
        let mut copied = Ok(());
        while !segment.is_null() {
            // SAFETY: a mapped coded buffer is a list of segments, each valid
            // until the buffer is unmapped below.
            let Segment {
                size,
                status,
                data,
                next,
                ..
            } = unsafe { segment.read() };
            let size = size as usize;
            // A list that outgrows the buffer is a driver gone wrong; stop
            // before following it any further.
            if status & SEGMENT_OVERFLOW != 0 || out.len() + size > self.coded_size {
                copied = Err(broken("vaMapBuffer"));
                break;
            }
            if size != 0 && !data.is_null() {
                // SAFETY: the segment says it holds `size` bytes, which fit in
                // the coded buffer.
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(data.cast::<u8>(), size)
                });
            }
            segment = next;
        }
        // SAFETY: mapped above; the segments are not used again.
        let unmapped = check(
            unsafe { (api.unmap_buffer)(handle, self.coded) },
            "vaUnmapBuffer",
        );
        copied.and(unmapped)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let api = &self.display.api;
        let handle = self.display.handle.as_ptr();
        // SAFETY: each was made for this display and is destroyed once, before
        // the display itself is dropped.
        unsafe {
            if self.coded != INVALID_ID {
                (api.destroy_buffer)(handle, self.coded);
            }
            if self.context != INVALID_ID {
                (api.destroy_context)(handle, self.context);
            }
            if self.reconstructed[0] != INVALID_ID {
                (api.destroy_surfaces)(handle, self.reconstructed.as_mut_ptr(), 2);
            }
            if self.input != INVALID_ID {
                (api.destroy_surfaces)(handle, &mut self.input, 1);
            }
            if self.config != INVALID_ID {
                (api.destroy_config)(handle, self.config);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::ffi::abi_check;

    /// The value of a bitfield word with one member set.
    macro_rules! bit {
        ($structure:literal, $union:literal, $member:literal) => {
            concat!(
                "({ ",
                $structure,
                " p = {0}; p.",
                $union,
                ".bits.",
                $member,
                " = 1; p.",
                $union,
                ".value; })"
            )
        };
    }

    /// The offset of a member of a miscellaneous parameter, counted from the
    /// word in front of it.
    macro_rules! misc {
        ($structure:literal, $member:literal) => {
            concat!(
                "sizeof(VAEncMiscParameterBuffer) + offsetof(",
                $structure,
                ", ",
                $member,
                ")"
            )
        };
    }

    #[test]
    fn declarations_match_the_headers() {
        let checks = [
            ("sizeof(VAPictureH264)", size_of::<PictureH264>()),
            (
                "offsetof(VAPictureH264, BottomFieldOrderCnt)",
                offset_of!(PictureH264, bottom_poc),
            ),
            (
                "sizeof(VAEncSequenceParameterBufferH264)",
                size_of::<SequenceH264>(),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, intra_period)",
                offset_of!(SequenceH264, intra_period),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, picture_width_in_mbs)",
                offset_of!(SequenceH264, width_in_mbs),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, seq_fields)",
                offset_of!(SequenceH264, seq_fields),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, offset_for_ref_frame)",
                offset_of!(SequenceH264, offset_for_ref_frame),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, frame_cropping_flag)",
                offset_of!(SequenceH264, frame_cropping_flag),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, frame_crop_bottom_offset)",
                offset_of!(SequenceH264, frame_crop_bottom_offset),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, vui_fields)",
                offset_of!(SequenceH264, vui_fields),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferH264, time_scale)",
                offset_of!(SequenceH264, time_scale),
            ),
            (
                "sizeof(VAEncPictureParameterBufferH264)",
                size_of::<PictureParametersH264>(),
            ),
            (
                "offsetof(VAEncPictureParameterBufferH264, coded_buf)",
                offset_of!(PictureParametersH264, coded_buffer),
            ),
            (
                "offsetof(VAEncPictureParameterBufferH264, frame_num)",
                offset_of!(PictureParametersH264, frame_num),
            ),
            (
                "offsetof(VAEncPictureParameterBufferH264, pic_init_qp)",
                offset_of!(PictureParametersH264, pic_init_qp),
            ),
            (
                "offsetof(VAEncPictureParameterBufferH264, pic_fields)",
                offset_of!(PictureParametersH264, pic_fields),
            ),
            (
                "sizeof(VAEncSliceParameterBufferH264)",
                size_of::<SliceH264>(),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, slice_type)",
                offset_of!(SliceH264, slice_type),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, idr_pic_id)",
                offset_of!(SliceH264, idr_pic_id),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, pic_order_cnt_lsb)",
                offset_of!(SliceH264, pic_order_cnt_lsb),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, RefPicList0)",
                offset_of!(SliceH264, list0),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, RefPicList1)",
                offset_of!(SliceH264, list1),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, cabac_init_idc)",
                offset_of!(SliceH264, cabac_init_idc),
            ),
            (
                "offsetof(VAEncSliceParameterBufferH264, slice_beta_offset_div2)",
                offset_of!(SliceH264, slice_beta_offset_div2),
            ),
            ("sizeof(VAPictureHEVC)", size_of::<PictureHevc>()),
            (
                "offsetof(VAPictureHEVC, flags)",
                offset_of!(PictureHevc, flags),
            ),
            (
                "sizeof(VAEncSequenceParameterBufferHEVC)",
                size_of::<SequenceHevc>(),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, intra_period)",
                offset_of!(SequenceHevc, intra_period),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, pic_width_in_luma_samples)",
                offset_of!(SequenceHevc, width),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, seq_fields)",
                offset_of!(SequenceHevc, seq_fields),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, max_transform_hierarchy_depth_intra)",
                offset_of!(SequenceHevc, max_transform_hierarchy_depth_intra),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, vui_parameters_present_flag)",
                offset_of!(SequenceHevc, vui_parameters_present_flag),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, vui_fields)",
                offset_of!(SequenceHevc, vui_fields),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, vui_time_scale)",
                offset_of!(SequenceHevc, vui_time_scale),
            ),
            (
                "offsetof(VAEncSequenceParameterBufferHEVC, max_bits_per_min_cu_denom)",
                offset_of!(SequenceHevc, max_bits_per_min_cu_denom),
            ),
            (
                "sizeof(VAEncPictureParameterBufferHEVC)",
                size_of::<PictureParametersHevc>(),
            ),
            (
                "offsetof(VAEncPictureParameterBufferHEVC, coded_buf)",
                offset_of!(PictureParametersHevc, coded_buffer),
            ),
            (
                "offsetof(VAEncPictureParameterBufferHEVC, pic_init_qp)",
                offset_of!(PictureParametersHevc, pic_init_qp),
            ),
            (
                "offsetof(VAEncPictureParameterBufferHEVC, log2_parallel_merge_level_minus2)",
                offset_of!(PictureParametersHevc, log2_parallel_merge_level_minus2),
            ),
            (
                "offsetof(VAEncPictureParameterBufferHEVC, nal_unit_type)",
                offset_of!(PictureParametersHevc, nal_unit_type),
            ),
            (
                "offsetof(VAEncPictureParameterBufferHEVC, pic_fields)",
                offset_of!(PictureParametersHevc, pic_fields),
            ),
            (
                "sizeof(VAEncSliceParameterBufferHEVC)",
                size_of::<SliceHevc>(),
            ),
            (
                "offsetof(VAEncSliceParameterBufferHEVC, slice_type)",
                offset_of!(SliceHevc, slice_type),
            ),
            (
                "offsetof(VAEncSliceParameterBufferHEVC, ref_pic_list0)",
                offset_of!(SliceHevc, list0),
            ),
            (
                "offsetof(VAEncSliceParameterBufferHEVC, ref_pic_list1)",
                offset_of!(SliceHevc, list1),
            ),
            (
                "offsetof(VAEncSliceParameterBufferHEVC, max_num_merge_cand)",
                offset_of!(SliceHevc, max_num_merge_cand),
            ),
            (
                "offsetof(VAEncSliceParameterBufferHEVC, slice_fields)",
                offset_of!(SliceHevc, slice_fields),
            ),
            (
                "sizeof(VAEncMiscParameterBuffer) + sizeof(VAEncMiscParameterRateControl)",
                size_of::<RateControl>(),
            ),
            (
                misc!("VAEncMiscParameterRateControl", "bits_per_second"),
                offset_of!(RateControl, bits_per_second),
            ),
            (
                misc!("VAEncMiscParameterRateControl", "window_size"),
                offset_of!(RateControl, window_size),
            ),
            (
                misc!("VAEncMiscParameterRateControl", "min_qp"),
                offset_of!(RateControl, min_qp),
            ),
            (
                misc!("VAEncMiscParameterRateControl", "rc_flags"),
                offset_of!(RateControl, flags),
            ),
            (
                misc!("VAEncMiscParameterRateControl", "max_qp"),
                offset_of!(RateControl, max_qp),
            ),
            (
                "sizeof(VAEncMiscParameterBuffer) + sizeof(VAEncMiscParameterHRD)",
                size_of::<Hrd>(),
            ),
            (
                misc!("VAEncMiscParameterHRD", "buffer_size"),
                offset_of!(Hrd, buffer_size),
            ),
            (
                "sizeof(VAEncMiscParameterBuffer) + sizeof(VAEncMiscParameterFrameRate)",
                size_of::<FrameRate>(),
            ),
            (
                misc!("VAEncMiscParameterFrameRate", "framerate"),
                offset_of!(FrameRate, framerate),
            ),
            ("sizeof(VAConfigAttrib)", size_of::<ConfigAttribute>()),
            (
                "offsetof(VAConfigAttrib, value)",
                offset_of!(ConfigAttribute, value),
            ),
            ("sizeof(VASurfaceAttrib)", size_of::<SurfaceAttribute>()),
            (
                "offsetof(VASurfaceAttrib, value.type)",
                offset_of!(SurfaceAttribute, value_kind),
            ),
            (
                "offsetof(VASurfaceAttrib, value.value.i)",
                offset_of!(SurfaceAttribute, value),
            ),
            ("sizeof(VACodedBufferSegment)", size_of::<Segment>()),
            (
                "offsetof(VACodedBufferSegment, status)",
                offset_of!(Segment, status),
            ),
            (
                "offsetof(VACodedBufferSegment, buf)",
                offset_of!(Segment, data),
            ),
            (
                "offsetof(VACodedBufferSegment, next)",
                offset_of!(Segment, next),
            ),
            ("sizeof(VAImage)", size_of::<Image>()),
            (
                "offsetof(VAImage, format.fourcc)",
                offset_of!(Image, format),
            ),
            ("offsetof(VAImage, buf)", offset_of!(Image, buffer)),
            ("offsetof(VAImage, width)", offset_of!(Image, width)),
            ("offsetof(VAImage, data_size)", offset_of!(Image, data_size)),
            (
                "offsetof(VAImage, num_planes)",
                offset_of!(Image, num_planes),
            ),
            ("offsetof(VAImage, pitches)", offset_of!(Image, pitches)),
            ("offsetof(VAImage, offsets)", offset_of!(Image, offsets)),
            ("VAProfileH264Main", PROFILE_H264_MAIN as usize),
            ("VAProfileH264High", PROFILE_H264_HIGH as usize),
            (
                "VAProfileH264ConstrainedBaseline",
                PROFILE_H264_CONSTRAINED_BASELINE as usize,
            ),
            ("VAProfileHEVCMain", PROFILE_HEVC_MAIN as usize),
            ("VAEntrypointEncSlice", ENTRYPOINT_ENCODE as usize),
            ("VA_RT_FORMAT_YUV420", RT_FORMAT_YUV420 as usize),
            ("VA_PROGRESSIVE", PROGRESSIVE as usize),
            ("VA_FOURCC_NV12", FOURCC_NV12 as usize),
            ("VAConfigAttribRTFormat", ATTRIBUTE_RT_FORMAT as usize),
            ("VAConfigAttribRateControl", ATTRIBUTE_RATE_CONTROL as usize),
            (
                "VAConfigAttribEncPackedHeaders",
                ATTRIBUTE_PACKED_HEADERS as usize,
            ),
            (
                "VAConfigAttribMaxPictureWidth",
                ATTRIBUTE_MAX_WIDTH as usize,
            ),
            (
                "VAConfigAttribMaxPictureHeight",
                ATTRIBUTE_MAX_HEIGHT as usize,
            ),
            ("VA_ATTRIB_NOT_SUPPORTED", NOT_SUPPORTED as usize),
            ("VA_ENC_PACKED_HEADER_NONE", 0),
            ("VA_RC_CBR", RATE_CONTROL_CBR as usize),
            ("VASurfaceAttribPixelFormat", SURFACE_PIXEL_FORMAT as usize),
            ("VASurfaceAttribMinWidth", SURFACE_MIN_WIDTH as usize),
            ("VASurfaceAttribMaxWidth", SURFACE_MAX_WIDTH as usize),
            ("VASurfaceAttribMinHeight", SURFACE_MIN_HEIGHT as usize),
            ("VASurfaceAttribMaxHeight", SURFACE_MAX_HEIGHT as usize),
            ("VA_SURFACE_ATTRIB_SETTABLE", SURFACE_SETTABLE as usize),
            ("VAGenericValueTypeInteger", VALUE_INTEGER as usize),
            ("VAEncCodedBufferType", CODED_BUFFER as usize),
            ("VAEncSequenceParameterBufferType", SEQUENCE_BUFFER as usize),
            ("VAEncPictureParameterBufferType", PICTURE_BUFFER as usize),
            ("VAEncSliceParameterBufferType", SLICE_BUFFER as usize),
            ("VAEncMiscParameterBufferType", MISC_BUFFER as usize),
            ("VAEncMiscParameterTypeFrameRate", MISC_FRAME_RATE as usize),
            (
                "VAEncMiscParameterTypeRateControl",
                MISC_RATE_CONTROL as usize,
            ),
            ("VAEncMiscParameterTypeHRD", MISC_HRD as usize),
            (
                "VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK",
                SEGMENT_OVERFLOW as usize,
            ),
            ("VA_INVALID_ID", INVALID_ID as usize),
            ("VA_INVALID_SURFACE", INVALID_ID as usize),
            ("VA_PICTURE_H264_INVALID", H264_INVALID as usize),
            (
                "VA_PICTURE_H264_SHORT_TERM_REFERENCE",
                H264_SHORT_TERM as usize,
            ),
            ("VA_PICTURE_HEVC_INVALID", HEVC_INVALID as usize),
            ("VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE", HEVC_BEFORE as usize),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "chroma_format_idc"
                ),
                h264_sequence::CHROMA_420 as usize,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "frame_mbs_only_flag"
                ),
                1 << h264_sequence::FRAMES_ONLY,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "direct_8x8_inference_flag"
                ),
                1 << h264_sequence::DIRECT_8X8,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "log2_max_frame_num_minus4"
                ),
                1 << h264_sequence::FRAME_NUM_BITS,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "pic_order_cnt_type"
                ),
                1 << h264_sequence::POC_TYPE,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "seq_fields",
                    "log2_max_pic_order_cnt_lsb_minus4"
                ),
                1 << h264_sequence::POC_LSB_BITS,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "timing_info_present_flag"
                ),
                1 << h264_vui::TIMING,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "bitstream_restriction_flag"
                ),
                1 << h264_vui::RESTRICTION,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "log2_max_mv_length_horizontal"
                ),
                1 << h264_vui::MV_LENGTH_HORIZONTAL,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "log2_max_mv_length_vertical"
                ),
                1 << h264_vui::MV_LENGTH_VERTICAL,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "fixed_frame_rate_flag"
                ),
                1 << h264_vui::FIXED_FRAME_RATE,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferH264",
                    "vui_fields",
                    "motion_vectors_over_pic_boundaries_flag"
                ),
                1 << h264_vui::MV_OVER_EDGES,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferH264",
                    "pic_fields",
                    "idr_pic_flag"
                ),
                1 << h264_picture::IDR,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferH264",
                    "pic_fields",
                    "reference_pic_flag"
                ),
                1 << h264_picture::REFERENCE,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferH264",
                    "pic_fields",
                    "entropy_coding_mode_flag"
                ),
                1 << h264_picture::CABAC,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferH264",
                    "pic_fields",
                    "transform_8x8_mode_flag"
                ),
                1 << h264_picture::TRANSFORM_8X8,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferH264",
                    "pic_fields",
                    "deblocking_filter_control_present_flag"
                ),
                1 << h264_picture::DEBLOCKING_CONTROL,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferHEVC",
                    "seq_fields",
                    "chroma_format_idc"
                ),
                hevc_sequence::CHROMA_420 as usize,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferHEVC",
                    "seq_fields",
                    "low_delay_seq"
                ),
                1 << hevc_sequence::LOW_DELAY,
            ),
            (
                bit!(
                    "VAEncSequenceParameterBufferHEVC",
                    "vui_fields",
                    "vui_timing_info_present_flag"
                ),
                1 << hevc_vui::TIMING,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferHEVC",
                    "pic_fields",
                    "idr_pic_flag"
                ),
                1 << hevc_picture::IDR,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferHEVC",
                    "pic_fields",
                    "coding_type"
                ),
                1 << hevc_picture::CODING_TYPE,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferHEVC",
                    "pic_fields",
                    "reference_pic_flag"
                ),
                1 << hevc_picture::REFERENCE,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferHEVC",
                    "pic_fields",
                    "cu_qp_delta_enabled_flag"
                ),
                1 << hevc_picture::CU_QP_DELTA,
            ),
            (
                bit!(
                    "VAEncPictureParameterBufferHEVC",
                    "pic_fields",
                    "pps_loop_filter_across_slices_enabled_flag"
                ),
                1 << hevc_picture::FILTER_ACROSS_SLICES,
            ),
            (
                bit!(
                    "VAEncSliceParameterBufferHEVC",
                    "slice_fields",
                    "last_slice_of_pic_flag"
                ),
                1 << hevc_slice::LAST,
            ),
            (
                bit!(
                    "VAEncSliceParameterBufferHEVC",
                    "slice_fields",
                    "slice_loop_filter_across_slices_enabled_flag"
                ),
                1 << hevc_slice::FILTER_ACROSS_SLICES,
            ),
            (
                bit!(
                    "VAEncMiscParameterRateControl",
                    "rc_flags",
                    "disable_frame_skip"
                ),
                1 << rate_flags::NO_FRAME_SKIP,
            ),
            (
                bit!(
                    "VAEncMiscParameterRateControl",
                    "rc_flags",
                    "disable_bit_stuffing"
                ),
                1 << rate_flags::NO_STUFFING,
            ),
        ];
        let expressions: Vec<&str> = checks.iter().map(|&(c, _)| c).collect();
        if let Some(actual) =
            abi_check::evaluate("va-encode", "#include <va/va.h>", None, &expressions)
        {
            abi_check::compare("VA-API encoding", &checks, &actual);
        }
    }
}
