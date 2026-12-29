//! What VA-API takes to decode H.265, declared by hand and checked against
//! `<va/va.h>` by this module's tests.

use std::ffi::c_int;

use super::{
    Display, Failed, IQ_MATRIX_BUFFER, PICTURE_PARAMETER_BUFFER, SLICE_DATA_BUFFER,
    SLICE_PARAMETER_BUFFER, Session, check,
};
use crate::h265::ScalingLists;

pub(crate) const PROFILE_MAIN: c_int = 17;

pub(crate) const PICTURE_INVALID: u32 = 0x01;
pub(crate) const PICTURE_LONG_TERM: u32 = 0x08;
pub(crate) const PICTURE_BEFORE: u32 = 0x10;
pub(crate) const PICTURE_AFTER: u32 = 0x20;
pub(crate) const PICTURE_LONG_TERM_USED: u32 = 0x40;

/// An entry of a reference list that names no picture.
pub(crate) const NO_REFERENCE: u8 = 0xff;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Picture {
    pub surface: u32,
    pub poc: i32,
    pub flags: u32,
    reserved: [u32; 4],
}

impl Picture {
    /// An entry with no picture in it.
    pub(crate) const NONE: Self = Self::new(u32::MAX, 0, PICTURE_INVALID);

    pub(crate) const fn new(surface: u32, poc: i32, flags: u32) -> Self {
        Self {
            surface,
            poc,
            flags,
            reserved: [0; 4],
        }
    }
}

/// Where the members of `pic_fields` start.
pub(crate) mod picture_bits {
    /// `chroma_format_idc` of 1, in bits 0 and 1.
    pub const CHROMA_420: u32 = 1;
    pub const PCM: u32 = 3;
    pub const SCALING_LISTS: u32 = 4;
    pub const TRANSFORM_SKIP: u32 = 5;
    pub const AMP: u32 = 6;
    pub const STRONG_INTRA_SMOOTHING: u32 = 7;
    pub const SIGN_DATA_HIDING: u32 = 8;
    pub const CONSTRAINED_INTRA: u32 = 9;
    pub const CU_QP_DELTA: u32 = 10;
    pub const WEIGHTED_PRED: u32 = 11;
    pub const WEIGHTED_BIPRED: u32 = 12;
    pub const TRANSQUANT_BYPASS: u32 = 13;
    pub const TILES: u32 = 14;
    pub const ENTROPY_CODING_SYNC: u32 = 15;
    pub const LOOP_FILTER_ACROSS_SLICES: u32 = 16;
    pub const LOOP_FILTER_ACROSS_TILES: u32 = 17;
    pub const PCM_LOOP_FILTER_DISABLED: u32 = 18;
}

/// Where the members of `slice_parsing_fields` start.
pub(crate) mod parsing_bits {
    pub const LISTS_MODIFICATION: u32 = 0;
    pub const LONG_TERM: u32 = 1;
    pub const TEMPORAL_MVP: u32 = 2;
    pub const CABAC_INIT: u32 = 3;
    pub const OUTPUT_FLAG: u32 = 4;
    pub const DEPENDENT_SLICES: u32 = 5;
    pub const SLICE_CHROMA_QP_OFFSETS: u32 = 6;
    pub const SAMPLE_ADAPTIVE_OFFSET: u32 = 7;
    pub const DEBLOCKING_OVERRIDE: u32 = 8;
    pub const DEBLOCKING_DISABLED: u32 = 9;
    pub const SLICE_HEADER_EXTENSION: u32 = 10;
    pub const IRAP: u32 = 11;
    pub const IDR: u32 = 12;
    pub const INTRA: u32 = 13;
}

/// Where the members of `LongSliceFlags` start.
pub(crate) mod slice_bits {
    pub const LAST_OF_PICTURE: u32 = 0;
    pub const DEPENDENT: u32 = 1;
    pub const SLICE_TYPE: u32 = 2;
    pub const COLOUR_PLANE: u32 = 4;
    pub const SAO_LUMA: u32 = 6;
    pub const SAO_CHROMA: u32 = 7;
    pub const MVD_L1_ZERO: u32 = 8;
    pub const CABAC_INIT: u32 = 9;
    pub const TEMPORAL_MVP: u32 = 10;
    pub const DEBLOCKING_DISABLED: u32 = 11;
    pub const COLLOCATED_FROM_L0: u32 = 12;
    pub const LOOP_FILTER_ACROSS_SLICES: u32 = 13;
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureParameters {
    pub current: Picture,
    pub references: [Picture; 15],
    pub width: u16,
    pub height: u16,
    pub picture_fields: u32,
    pub max_dec_pic_buffering_minus1: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub pcm_bit_depth_luma_minus1: u8,
    pub pcm_bit_depth_chroma_minus1: u8,
    pub log2_min_coding_block_minus3: u8,
    pub log2_diff_max_min_coding_block: u8,
    pub log2_min_transform_block_minus2: u8,
    pub log2_diff_max_min_transform_block: u8,
    pub log2_min_pcm_block_minus3: u8,
    pub log2_diff_max_min_pcm_block: u8,
    pub max_transform_depth_intra: u8,
    pub max_transform_depth_inter: u8,
    pub init_qp_minus26: i8,
    pub diff_cu_qp_delta_depth: u8,
    pub cb_qp_offset: i8,
    pub cr_qp_offset: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub tile_columns_minus1: u8,
    pub tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub parsing_fields: u32,
    pub log2_max_poc_lsb_minus4: u8,
    pub short_term_sets: u8,
    pub long_term_pictures: u8,
    pub num_ref_idx_l0_default_minus1: u8,
    pub num_ref_idx_l1_default_minus1: u8,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub extra_slice_header_bits: u8,
    pub short_term_bits: u32,
    pub reserved: [u32; 8],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SliceParameters {
    pub data_size: u32,
    pub data_offset: u32,
    pub data_flag: u32,
    pub data_byte_offset: u32,
    pub segment_address: u32,
    /// Places in the picture's references, or [`NO_REFERENCE`].
    pub lists: [[u8; 15]; 2],
    pub flags: u32,
    pub collocated_ref_idx: u8,
    pub num_ref_idx_l0_minus1: u8,
    pub num_ref_idx_l1_minus1: u8,
    pub qp_delta: i8,
    pub cb_qp_offset: i8,
    pub cr_qp_offset: i8,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub luma_log2_weight_denom: u8,
    pub delta_chroma_log2_weight_denom: i8,
    pub weights: [Weights; 2],
    pub five_minus_max_merge_cand: u8,
    pub entry_points: u16,
    pub entry_offset_to_subset_array: u16,
    pub emulation_bytes: u16,
    pub reserved: [u32; 2],
}

/// Weighted prediction for the pictures of one list.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Weights {
    pub delta_luma_weight: [i8; 15],
    pub luma_offset: [i8; 15],
    pub delta_chroma_weight: [[i8; 2]; 15],
    pub chroma_offset: [[i8; 2]; 15],
}

/// Scaling lists, row by row.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct IqMatrix {
    side_4: [[u8; 16]; 6],
    side_8: [[u8; 64]; 6],
    side_16: [[u8; 64]; 6],
    side_32: [[u8; 64]; 2],
    dc_16: [u8; 6],
    dc_32: [u8; 2],
    reserved: [u32; 4],
}

/// Puts a square list that runs along the diagonals, each from its lower
/// left to its upper right, in rows.
fn in_rows<const N: usize>(diagonal: [u8; N]) -> [u8; N] {
    let side = N.isqrt();
    let mut rows = [0; N];
    let mut values = diagonal.into_iter();
    for sum in 0..2 * side - 1 {
        for x in 0..=sum {
            let y = sum - x;
            if x < side && y < side {
                rows[y * side + x] = values.next().unwrap_or(0);
            }
        }
    }
    rows
}

impl Default for PictureParameters {
    fn default() -> Self {
        // SAFETY: the structure holds only integers and arrays of them.
        unsafe { std::mem::zeroed() }
    }
}

impl Default for SliceParameters {
    fn default() -> Self {
        // SAFETY: the structure holds only integers and arrays of them.
        unsafe { std::mem::zeroed() }
    }
}

impl Display {
    /// Decodes one H.265 picture, made of `slices`, each a whole NAL unit
    /// without its start code, into surface number `target`.
    pub(crate) fn decode_hevc(
        &mut self,
        session: &Session,
        target: usize,
        picture: &PictureParameters,
        scaling: Option<&ScalingLists>,
        slices: &[(SliceParameters, &[u8])],
    ) -> Result<(), Failed> {
        let mut buffers = Vec::with_capacity(2 + 2 * slices.len());
        let result = self.render_hevc(session, target, (picture, scaling), slices, &mut buffers);
        for buffer in buffers {
            // SAFETY: made by `render_hevc`, and the driver has finished with
            // it.
            unsafe { (self.api.destroy_buffer)(self.handle.as_ptr(), buffer) };
        }
        result?;
        // SAFETY: the surface is one of this session's.
        check(
            unsafe { (self.api.sync_surface)(self.handle.as_ptr(), session.surfaces[target]) },
            "vaSyncSurface",
        )
    }

    fn render_hevc(
        &self,
        session: &Session,
        target: usize,
        (picture, scaling): (&PictureParameters, Option<&ScalingLists>),
        slices: &[(SliceParameters, &[u8])],
        buffers: &mut Vec<u32>,
    ) -> Result<(), Failed> {
        self.buffer(
            session,
            PICTURE_PARAMETER_BUFFER,
            (&raw const *picture).cast(),
            size_of::<PictureParameters>(),
            buffers,
        )?;
        if let Some(lists) = scaling {
            let matrix = IqMatrix {
                side_4: lists.side_4.map(in_rows),
                side_8: lists.side_8.map(in_rows),
                side_16: lists.side_16.map(in_rows),
                side_32: lists.side_32.map(in_rows),
                dc_16: lists.dc_16,
                dc_32: lists.dc_32,
                reserved: [0; 4],
            };
            self.buffer(
                session,
                IQ_MATRIX_BUFFER,
                (&raw const matrix).cast(),
                size_of::<IqMatrix>(),
                buffers,
            )?;
        }
        for (parameters, data) in slices {
            self.buffer(
                session,
                SLICE_PARAMETER_BUFFER,
                (&raw const *parameters).cast(),
                size_of::<SliceParameters>(),
                buffers,
            )?;
            self.buffer(
                session,
                SLICE_DATA_BUFFER,
                data.as_ptr(),
                data.len(),
                buffers,
            )?;
        }
        self.submit(session, target, buffers)
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::ffi::abi_check;

    /// The value of a bitfield word of `kind` with one member set.
    fn bit(kind: &str, path: &str, member: &str) -> String {
        format!("({{ {kind} p = {{0}}; p.{path}.{member} = 1; p.{path}.value; }})")
    }

    #[test]
    fn declarations_match_the_headers() {
        use {parsing_bits as parsing, picture_bits as picture, slice_bits as slice};
        let picture_bit = |member, at: u32| {
            let kind = "VAPictureParameterBufferHEVC";
            (
                bit(kind, "pic_fields", &format!("bits.{member}")),
                1usize << at,
            )
        };
        let parsing_bit = |member, at: u32| {
            let kind = "VAPictureParameterBufferHEVC";
            let path = "slice_parsing_fields";
            (bit(kind, path, &format!("bits.{member}")), 1usize << at)
        };
        let slice_bit = |member, at: u32| {
            let kind = "VASliceParameterBufferHEVC";
            let path = "LongSliceFlags";
            (bit(kind, path, &format!("fields.{member}")), 1usize << at)
        };
        let fixed = |expression: &str, value: usize| (expression.to_owned(), value);
        let checks = [
            fixed("sizeof(VAPictureHEVC)", size_of::<Picture>()),
            fixed("offsetof(VAPictureHEVC, flags)", offset_of!(Picture, flags)),
            fixed(
                "sizeof(VAPictureParameterBufferHEVC)",
                size_of::<PictureParameters>(),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, pic_width_in_luma_samples)",
                offset_of!(PictureParameters, width),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, pic_fields)",
                offset_of!(PictureParameters, picture_fields),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, max_transform_hierarchy_depth_intra)",
                offset_of!(PictureParameters, max_transform_depth_intra),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, init_qp_minus26)",
                offset_of!(PictureParameters, init_qp_minus26),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, column_width_minus1)",
                offset_of!(PictureParameters, column_width_minus1),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, row_height_minus1)",
                offset_of!(PictureParameters, row_height_minus1),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, slice_parsing_fields)",
                offset_of!(PictureParameters, parsing_fields),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, pps_beta_offset_div2)",
                offset_of!(PictureParameters, beta_offset_div2),
            ),
            fixed(
                "offsetof(VAPictureParameterBufferHEVC, st_rps_bits)",
                offset_of!(PictureParameters, short_term_bits),
            ),
            fixed(
                "sizeof(VASliceParameterBufferHEVC)",
                size_of::<SliceParameters>(),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, slice_data_byte_offset)",
                offset_of!(SliceParameters, data_byte_offset),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, RefPicList)",
                offset_of!(SliceParameters, lists),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, LongSliceFlags)",
                offset_of!(SliceParameters, flags),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, collocated_ref_idx)",
                offset_of!(SliceParameters, collocated_ref_idx),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, slice_tc_offset_div2)",
                offset_of!(SliceParameters, tc_offset_div2),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, delta_luma_weight_l0)",
                offset_of!(SliceParameters, weights),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, delta_luma_weight_l1)",
                offset_of!(SliceParameters, weights) + size_of::<Weights>(),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, ChromaOffsetL1)",
                offset_of!(SliceParameters, weights)
                    + size_of::<Weights>()
                    + offset_of!(Weights, chroma_offset),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, five_minus_max_num_merge_cand)",
                offset_of!(SliceParameters, five_minus_max_merge_cand),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, num_entry_point_offsets)",
                offset_of!(SliceParameters, entry_points),
            ),
            fixed(
                "offsetof(VASliceParameterBufferHEVC, slice_data_num_emu_prevn_bytes)",
                offset_of!(SliceParameters, emulation_bytes),
            ),
            fixed("sizeof(VAIQMatrixBufferHEVC)", size_of::<IqMatrix>()),
            fixed(
                "offsetof(VAIQMatrixBufferHEVC, ScalingList32x32)",
                offset_of!(IqMatrix, side_32),
            ),
            fixed(
                "offsetof(VAIQMatrixBufferHEVC, ScalingListDC32x32)",
                offset_of!(IqMatrix, dc_32),
            ),
            fixed("VAProfileHEVCMain", PROFILE_MAIN as usize),
            fixed("VA_PICTURE_HEVC_INVALID", PICTURE_INVALID as usize),
            fixed(
                "VA_PICTURE_HEVC_LONG_TERM_REFERENCE",
                PICTURE_LONG_TERM as usize,
            ),
            fixed(
                "VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE",
                PICTURE_BEFORE as usize,
            ),
            fixed("VA_PICTURE_HEVC_RPS_ST_CURR_AFTER", PICTURE_AFTER as usize),
            fixed(
                "VA_PICTURE_HEVC_RPS_LT_CURR",
                PICTURE_LONG_TERM_USED as usize,
            ),
            fixed("VA_INVALID_SURFACE", Picture::NONE.surface as usize),
            picture_bit("chroma_format_idc", 0),
            picture_bit("pcm_enabled_flag", picture::PCM),
            picture_bit("scaling_list_enabled_flag", picture::SCALING_LISTS),
            picture_bit("transform_skip_enabled_flag", picture::TRANSFORM_SKIP),
            picture_bit("amp_enabled_flag", picture::AMP),
            picture_bit(
                "strong_intra_smoothing_enabled_flag",
                picture::STRONG_INTRA_SMOOTHING,
            ),
            picture_bit("sign_data_hiding_enabled_flag", picture::SIGN_DATA_HIDING),
            picture_bit("constrained_intra_pred_flag", picture::CONSTRAINED_INTRA),
            picture_bit("cu_qp_delta_enabled_flag", picture::CU_QP_DELTA),
            picture_bit("weighted_pred_flag", picture::WEIGHTED_PRED),
            picture_bit("weighted_bipred_flag", picture::WEIGHTED_BIPRED),
            picture_bit("transquant_bypass_enabled_flag", picture::TRANSQUANT_BYPASS),
            picture_bit("tiles_enabled_flag", picture::TILES),
            picture_bit(
                "entropy_coding_sync_enabled_flag",
                picture::ENTROPY_CODING_SYNC,
            ),
            picture_bit(
                "pps_loop_filter_across_slices_enabled_flag",
                picture::LOOP_FILTER_ACROSS_SLICES,
            ),
            picture_bit(
                "loop_filter_across_tiles_enabled_flag",
                picture::LOOP_FILTER_ACROSS_TILES,
            ),
            picture_bit(
                "pcm_loop_filter_disabled_flag",
                picture::PCM_LOOP_FILTER_DISABLED,
            ),
            parsing_bit(
                "lists_modification_present_flag",
                parsing::LISTS_MODIFICATION,
            ),
            parsing_bit("long_term_ref_pics_present_flag", parsing::LONG_TERM),
            parsing_bit("sps_temporal_mvp_enabled_flag", parsing::TEMPORAL_MVP),
            parsing_bit("cabac_init_present_flag", parsing::CABAC_INIT),
            parsing_bit("output_flag_present_flag", parsing::OUTPUT_FLAG),
            parsing_bit(
                "dependent_slice_segments_enabled_flag",
                parsing::DEPENDENT_SLICES,
            ),
            parsing_bit(
                "pps_slice_chroma_qp_offsets_present_flag",
                parsing::SLICE_CHROMA_QP_OFFSETS,
            ),
            parsing_bit(
                "sample_adaptive_offset_enabled_flag",
                parsing::SAMPLE_ADAPTIVE_OFFSET,
            ),
            parsing_bit(
                "deblocking_filter_override_enabled_flag",
                parsing::DEBLOCKING_OVERRIDE,
            ),
            parsing_bit(
                "pps_disable_deblocking_filter_flag",
                parsing::DEBLOCKING_DISABLED,
            ),
            parsing_bit(
                "slice_segment_header_extension_present_flag",
                parsing::SLICE_HEADER_EXTENSION,
            ),
            parsing_bit("RapPicFlag", parsing::IRAP),
            parsing_bit("IdrPicFlag", parsing::IDR),
            parsing_bit("IntraPicFlag", parsing::INTRA),
            slice_bit("LastSliceOfPic", slice::LAST_OF_PICTURE),
            slice_bit("dependent_slice_segment_flag", slice::DEPENDENT),
            slice_bit("slice_type", slice::SLICE_TYPE),
            slice_bit("color_plane_id", slice::COLOUR_PLANE),
            slice_bit("slice_sao_luma_flag", slice::SAO_LUMA),
            slice_bit("slice_sao_chroma_flag", slice::SAO_CHROMA),
            slice_bit("mvd_l1_zero_flag", slice::MVD_L1_ZERO),
            slice_bit("cabac_init_flag", slice::CABAC_INIT),
            slice_bit("slice_temporal_mvp_enabled_flag", slice::TEMPORAL_MVP),
            slice_bit(
                "slice_deblocking_filter_disabled_flag",
                slice::DEBLOCKING_DISABLED,
            ),
            slice_bit("collocated_from_l0_flag", slice::COLLOCATED_FROM_L0),
            slice_bit(
                "slice_loop_filter_across_slices_enabled_flag",
                slice::LOOP_FILTER_ACROSS_SLICES,
            ),
        ];
        assert_eq!(picture::CHROMA_420, 1);
        let expressions: Vec<&str> = checks.iter().map(|(c, _)| c.as_str()).collect();
        if let Some(actual) =
            abi_check::evaluate("va-hevc", "#include <va/va.h>", None, &expressions)
        {
            let checks: Vec<(&str, usize)> = checks
                .iter()
                .map(|(c, value)| (c.as_str(), *value))
                .collect();
            abi_check::compare("VA-API for H.265", &checks, &actual);
        }
    }
}
