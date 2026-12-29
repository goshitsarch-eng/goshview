//! The parts of an H.265 stream a hardware decoder has to be told about: the
//! parameter sets and slice segment headers (ITU-T H.265 clause 7), and in
//! [`dpb`] the reference pictures (clause 8.3).
//!
//! This covers the Main profile as a remote desktop host sends it: 8-bit
//! 4:2:0 in one layer. Anything else is [`Fault::Unsupported`], and the viewer
//! then asks for H.264.

pub mod dpb;

use crate::h264::{Bits, Fault, require};

pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_END_OF_SEQUENCE: u8 = 36;

pub const SLICE_B: u32 = 0;
pub const SLICE_I: u32 = 2;

/// The most pictures a reference picture set or list may name.
pub const MAX_REFERENCES: usize = 15;

/// What the two bytes at the start of a NAL unit say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nal {
    pub kind: u8,
    pub layer: u8,
    pub temporal_id: u8,
}

impl Nal {
    pub fn parse(unit: &[u8]) -> Option<Self> {
        let &[first, second, ..] = unit else {
            return None;
        };
        let temporal_id = (second & 7).checked_sub(1)?;
        (first & 0x80 == 0).then_some(Self {
            kind: first >> 1 & 0x3f,
            layer: (first & 1) << 5 | second >> 3,
            temporal_id,
        })
    }

    /// A slice segment of a picture.
    pub fn is_slice(self) -> bool {
        self.kind <= 9 || self.is_irap()
    }

    /// A picture decoding can start at.
    pub fn is_irap(self) -> bool {
        (16..=21).contains(&self.kind)
    }

    pub fn is_idr(self) -> bool {
        matches!(self.kind, 19 | 20)
    }

    /// A picture that needs no earlier one, and ends what came before it.
    pub fn is_idr_or_bla(self) -> bool {
        (16..=20).contains(&self.kind)
    }

    /// A leading picture that is lost when decoding starts at its IRAP.
    pub fn is_rasl(self) -> bool {
        matches!(self.kind, 8 | 9)
    }

    fn is_radl(self) -> bool {
        matches!(self.kind, 6 | 7)
    }

    /// Whether later pictures count their order from this one.
    pub fn anchors_order(self) -> bool {
        let unreferenced = self.kind < 16 && self.kind.is_multiple_of(2);
        self.temporal_id == 0 && !self.is_rasl() && !self.is_radl() && !unreferenced
    }
}

/// How many bits it takes to tell `count` things apart.
fn bits_for(count: u32) -> u32 {
    count.max(1).next_power_of_two().trailing_zeros()
}

/// A set of short-term reference pictures, as distances in picture order from
/// the current one with whether it uses them. `negative` runs backwards from
/// the nearest and `positive` forwards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortTermSet {
    pub negative: Vec<(i32, bool)>,
    pub positive: Vec<(i32, bool)>,
}

impl ShortTermSet {
    /// Reads set number `sets.len()`. A slice header's own is `in_slice`.
    fn parse(bits: &mut Bits, sets: &[Self], in_slice: bool) -> Result<Self, Fault> {
        let predicted = !sets.is_empty() && bits.flag()?;
        if !predicted {
            let negative = bits.at_most(16)?;
            let positive = bits.at_most(16 - negative)?;
            let mut read = |count: u32, sign: i32| -> Result<Vec<(i32, bool)>, Fault> {
                let mut distance = 0i32;
                (0..count)
                    .map(|_| {
                        distance += sign * (bits.at_most(0x7fff)? as i32 + 1);
                        Ok((distance, bits.flag()?))
                    })
                    .collect()
            };
            return Ok(Self {
                negative: read(negative, -1)?,
                positive: read(positive, 1)?,
            });
        }

        let back = if in_slice {
            bits.at_most(sets.len() as u32 - 1)? as usize + 1
        } else {
            1
        };
        let from = &sets[sets.len() - back];
        let sign = if bits.flag()? { -1 } else { 1 };
        let shift = sign * (bits.at_most(0x7fff)? as i32 + 1);
        // One choice for each picture of the set built upon, and one for the
        // picture that set belonged to.
        let count = from.negative.len() + from.positive.len();
        let mut choices = Vec::with_capacity(count + 1);
        for _ in 0..=count {
            let used = bits.flag()?;
            let kept = used || bits.flag()?;
            choices.push((kept, used));
        }
        let (of_negative, rest) = choices.split_at(from.negative.len());
        let (of_positive, of_itself) = rest.split_at(from.positive.len());
        let moved = |pictures: &[(i32, bool)], choices: &[(bool, bool)]| -> Vec<(i32, bool)> {
            let shifted = pictures.iter().map(|&(distance, _)| distance + shift);
            shifted
                .zip(choices)
                .filter(|&(_, &(kept, _))| kept)
                .map(|(distance, &(_, used))| (distance, used))
                .collect()
        };
        let from_negative = moved(&from.negative, of_negative);
        let from_positive = moved(&from.positive, of_positive);
        let itself = of_itself[0].0.then_some((shift, of_itself[0].1));

        let mut negative: Vec<(i32, bool)> = Vec::new();
        negative.extend(from_positive.iter().rev().filter(|entry| entry.0 < 0));
        negative.extend(itself.filter(|entry| entry.0 < 0));
        negative.extend(from_negative.iter().filter(|entry| entry.0 < 0));
        let mut positive: Vec<(i32, bool)> = Vec::new();
        positive.extend(from_negative.iter().rev().filter(|entry| entry.0 > 0));
        positive.extend(itself.filter(|entry| entry.0 > 0));
        positive.extend(from_positive.iter().filter(|entry| entry.0 > 0));
        if negative.len() + positive.len() > 16 {
            return Err(Fault::Damaged);
        }
        Ok(Self { negative, positive })
    }

    /// How many of its pictures the current one uses.
    fn used(&self) -> usize {
        let all = self.negative.iter().chain(&self.positive);
        all.filter(|entry| entry.1).count()
    }
}

/// How coarsely each frequency of a block is kept, for blocks of every size.
/// Each list is in the order the stream gives it, along the diagonals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingLists {
    pub side_4: [[u8; 16]; 6],
    pub side_8: [[u8; 64]; 6],
    pub side_16: [[u8; 64]; 6],
    pub side_32: [[u8; 64]; 2],
    /// The lowest frequency, which the larger blocks give apart.
    pub dc_16: [u8; 6],
    pub dc_32: [u8; 2],
}

/// What a list is when the stream says to use the default: for blocks
/// predicted from their own picture, then for ones predicted from others.
const DEFAULT_LISTS: [[u8; 64]; 2] = [
    [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19,
        20, 21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35,
        35, 31, 29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
    ],
    [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20,
        20, 20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28,
        28, 28, 28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
    ],
];

impl Default for ScalingLists {
    fn default() -> Self {
        let [intra, inter] = DEFAULT_LISTS;
        let both = [intra, intra, intra, inter, inter, inter];
        Self {
            side_4: [[16; 16]; 6],
            side_8: both,
            side_16: both,
            side_32: [intra, inter],
            dc_16: [16; 6],
            dc_32: [16; 2],
        }
    }
}

impl ScalingLists {
    /// Reads `scaling_list_data()`.
    fn parse(bits: &mut Bits) -> Result<Self, Fault> {
        let mut lists = Self::default();
        for size in 0..4usize {
            // Of the largest blocks only luma has lists of its own.
            let step = if size == 3 { 3 } else { 1 };
            for matrix in (0..6usize).step_by(step) {
                let place = matrix / step;
                let (mut list, mut dc) = ([16u8; 64], 16u8);
                let length = if size == 0 { 16 } else { 64 };
                if bits.flag()? {
                    let mut next = 8i32;
                    if size > 1 {
                        next = bits.se()? + 8;
                        if !(1..=255).contains(&next) {
                            return Err(Fault::Damaged);
                        }
                        dc = next as u8;
                    }
                    for entry in &mut list[..length] {
                        next = (next + within(bits, 128)? + 256) % 256;
                        *entry = next as u8;
                    }
                } else {
                    let back = bits.at_most(place as u32)? as usize;
                    if back == 0 {
                        // The default, which is what `lists` starts as.
                        continue;
                    }
                    let from = place - back;
                    match size {
                        0 => list[..16].copy_from_slice(&lists.side_4[from]),
                        1 => list = lists.side_8[from],
                        2 => (list, dc) = (lists.side_16[from], lists.dc_16[from]),
                        _ => (list, dc) = (lists.side_32[from], lists.dc_32[from]),
                    }
                }
                match size {
                    0 => lists.side_4[place].copy_from_slice(&list[..16]),
                    1 => lists.side_8[place] = list,
                    2 => (lists.side_16[place], lists.dc_16[place]) = (list, dc),
                    _ => (lists.side_32[place], lists.dc_32[place]) = (list, dc),
                }
            }
        }
        Ok(lists)
    }
}

/// Samples coded as they are, without prediction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pcm {
    pub bit_depth_luma_minus1: u32,
    pub bit_depth_chroma_minus1: u32,
    pub log2_min_block_minus3: u32,
    pub log2_diff_max_min_block: u32,
    pub loop_filter_disabled: bool,
}

/// A sequence parameter set, as far as its usability information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub id: u32,
    /// In luma samples, as coded: a multiple of the smallest coding block.
    pub width: u32,
    pub height: u32,
    /// What to cut from the left, right, top and bottom, in luma samples.
    pub crop: [u32; 4],
    pub log2_max_poc_lsb: u32,
    /// Of the highest sub-layer.
    pub max_dec_pic_buffering_minus1: u32,
    pub log2_min_coding_block_minus3: u32,
    pub log2_diff_max_min_coding_block: u32,
    pub log2_min_transform_block_minus2: u32,
    pub log2_diff_max_min_transform_block: u32,
    pub max_transform_depth_inter: u32,
    pub max_transform_depth_intra: u32,
    /// The lists in use, unless a picture parameter set brings its own.
    pub scaling_lists: Option<ScalingLists>,
    pub amp: bool,
    pub sample_adaptive_offset: bool,
    pub pcm: Option<Pcm>,
    pub short_term_sets: Vec<ShortTermSet>,
    pub long_term_present: bool,
    /// The low bits of the picture order of each, and whether it is used.
    pub long_term: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
}

/// Steps over `profile_tier_level()` and returns the general profile.
fn profile_tier_level(bits: &mut Bits, sub_layers: u32) -> Result<u32, Fault> {
    bits.bits(3)?;
    let profile = bits.bits(5)?;
    let compatible = bits.bits(32)?;
    // Four flags, 43 reserved bits, one more flag and the level.
    bits.bits(32)?;
    bits.bits(24)?;
    let mut present = Vec::new();
    for _ in 0..sub_layers {
        present.push((bits.flag()?, bits.flag()?));
    }
    if sub_layers > 0 {
        bits.bits(2 * (8 - sub_layers))?;
    }
    for (profile_present, level_present) in present {
        if profile_present {
            bits.bits(32)?;
            bits.bits(32)?;
            bits.bits(24)?;
        }
        if level_present {
            bits.bits(8)?;
        }
    }
    // Main, or anything a Main decoder is promised to decode.
    let main = profile == 1 || profile == 2 || compatible >> 30 & 1 == 1;
    require(main, "the profile")?;
    Ok(profile)
}

impl Sps {
    /// Parses what follows the NAL unit header.
    pub fn parse(payload: &[u8]) -> Result<Self, Fault> {
        let mut bits = Bits::new(payload);
        bits.bits(4)?;
        let sub_layers = bits.bits(3)?;
        if sub_layers > 6 {
            return Err(Fault::Damaged);
        }
        bits.flag()?;
        profile_tier_level(&mut bits, sub_layers)?;
        let id = bits.at_most(15)?;
        let chroma_format_idc = bits.at_most(3)?;
        require(chroma_format_idc == 1, "chroma that is not 4:2:0")?;
        let width = bits.ue()?;
        let height = bits.ue()?;
        if !(8..=16384).contains(&width) || !(8..=16384).contains(&height) {
            return Err(Fault::Damaged);
        }
        let mut crop = [0; 4];
        if bits.flag()? {
            for side in &mut crop {
                *side = 2 * bits.at_most(8192)?;
            }
        }
        if crop[0] + crop[1] >= width || crop[2] + crop[3] >= height {
            return Err(Fault::Damaged);
        }
        let bit_depth_luma = bits.at_most(8)?;
        let bit_depth_chroma = bits.at_most(8)?;
        require(
            bit_depth_luma == 0 && bit_depth_chroma == 0,
            "more than 8 bits",
        )?;
        let log2_max_poc_lsb = bits.at_most(12)? + 4;
        let from = if bits.flag()? { 0 } else { sub_layers };
        let mut max_dec_pic_buffering_minus1 = 0;
        for _ in from..=sub_layers {
            max_dec_pic_buffering_minus1 = bits.at_most(15)?;
            bits.ue()?;
            bits.ue()?;
        }
        let log2_min_coding_block_minus3 = bits.at_most(3)?;
        let log2_diff_max_min_coding_block = bits.at_most(3)?;
        let log2_min_transform_block_minus2 = bits.at_most(3)?;
        let log2_diff_max_min_transform_block = bits.at_most(3)?;
        let smallest = 1 << (log2_min_coding_block_minus3 + 3);
        let log2_largest = log2_min_coding_block_minus3 + 3 + log2_diff_max_min_coding_block;
        if !(4..=6).contains(&log2_largest) || width % smallest != 0 || height % smallest != 0 {
            return Err(Fault::Damaged);
        }
        let max_transform_depth_inter = bits.at_most(4)?;
        let max_transform_depth_intra = bits.at_most(4)?;
        let scaling_lists = match (bits.flag()?, bits.clone().flag()?) {
            (false, _) => None,
            (true, false) => {
                bits.flag()?;
                Some(ScalingLists::default())
            }
            (true, true) => {
                bits.flag()?;
                Some(ScalingLists::parse(&mut bits)?)
            }
        };
        let amp = bits.flag()?;
        let sample_adaptive_offset = bits.flag()?;
        let pcm = if bits.flag()? {
            Some(Pcm {
                bit_depth_luma_minus1: bits.bits(4)?,
                bit_depth_chroma_minus1: bits.bits(4)?,
                log2_min_block_minus3: bits.at_most(2)?,
                log2_diff_max_min_block: bits.at_most(2)?,
                loop_filter_disabled: bits.flag()?,
            })
        } else {
            None
        };
        let mut short_term_sets = Vec::new();
        for _ in 0..bits.at_most(64)? {
            let set = ShortTermSet::parse(&mut bits, &short_term_sets, false)?;
            short_term_sets.push(set);
        }
        let long_term_present = bits.flag()?;
        let mut long_term = Vec::new();
        if long_term_present {
            for _ in 0..bits.at_most(32)? {
                long_term.push((bits.bits(log2_max_poc_lsb)?, bits.flag()?));
            }
        }
        Ok(Self {
            id,
            width,
            height,
            crop,
            log2_max_poc_lsb,
            max_dec_pic_buffering_minus1,
            log2_min_coding_block_minus3,
            log2_diff_max_min_coding_block,
            log2_min_transform_block_minus2,
            log2_diff_max_min_transform_block,
            max_transform_depth_inter,
            max_transform_depth_intra,
            scaling_lists,
            amp,
            sample_adaptive_offset,
            pcm,
            short_term_sets,
            long_term_present,
            long_term,
            temporal_mvp: bits.flag()?,
            strong_intra_smoothing: bits.flag()?,
        })
    }

    /// The side of a coding tree block.
    fn log2_tree_block(&self) -> u32 {
        self.log2_min_coding_block_minus3 + 3 + self.log2_diff_max_min_coding_block
    }

    /// The picture in coding tree blocks.
    pub fn tree_blocks(&self) -> (u32, u32) {
        let side = 1 << self.log2_tree_block();
        (self.width.div_ceil(side), self.height.div_ceil(side))
    }

    /// The picture to show, after cropping.
    pub fn size(&self) -> (u32, u32) {
        (
            self.width - self.crop[0] - self.crop[1],
            self.height - self.crop[2] - self.crop[3],
        )
    }
}

/// How a picture is cut into tiles: the widths of all columns but the last and
/// the heights of all rows but the last, in coding tree blocks, when they are
/// not all alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiles {
    pub columns: u32,
    pub rows: u32,
    pub sizes: Option<(Vec<u32>, Vec<u32>)>,
    pub loop_filter_across: bool,
}

impl Tiles {
    /// The width of every column and the height of every row of `sps`'s
    /// picture, or `None` if they do not fit it.
    pub fn grid(&self, sps: &Sps) -> Option<(Vec<u32>, Vec<u32>)> {
        let (width, height) = sps.tree_blocks();
        let even = |count: u32, whole: u32| -> Vec<u32> {
            (0..count)
                .map(|i| (i + 1) * whole / count - i * whole / count)
                .collect()
        };
        let given = |sizes: &[u32], whole: u32| -> Option<Vec<u32>> {
            let last = whole.checked_sub(sizes.iter().sum())?;
            Some(sizes.iter().copied().chain([last]).collect())
        };
        let (columns, rows) = match &self.sizes {
            None => (even(self.columns, width), even(self.rows, height)),
            Some((columns, rows)) => (given(columns, width)?, given(rows, height)?),
        };
        let fits = columns.iter().chain(&rows).all(|&size| size > 0);
        fits.then_some((columns, rows))
    }
}

impl Pps {
    /// Where the coding tree block at `address`, counted along the rows of the
    /// picture, comes in the order blocks are coded, which is tile by tile:
    /// something that grows in that order. `None` for no block of the picture.
    pub fn coded_place(&self, sps: &Sps, address: u32) -> Option<(usize, usize, u32)> {
        let (width, height) = sps.tree_blocks();
        if address >= width * height {
            return None;
        }
        let Some(tiles) = &self.tiles else {
            return Some((0, 0, address));
        };
        let (columns, rows) = tiles.grid(sps)?;
        // The tile a block is in: the first whose far edge lies beyond it.
        let within = |sizes: &[u32], at: u32| {
            let mut edge = 0;
            sizes.iter().position(|size| {
                edge += size;
                at < edge
            })
        };
        let column = within(&columns, address % width)?;
        let row = within(&rows, address / width)?;
        Some((row, column, address))
    }
}

/// A picture parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments: bool,
    pub output_flag_present: bool,
    pub extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_default: [u32; 2],
    pub init_qp_minus26: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles: Option<Tiles>,
    pub entropy_coding_sync: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    /// Lists to use in place of the sequence's.
    pub scaling_lists: Option<ScalingLists>,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level_minus2: u32,
    pub slice_header_extension_present: bool,
}

/// A signed number that must be within `limit` of zero.
fn within(bits: &mut Bits, limit: i32) -> Result<i32, Fault> {
    let value = bits.se()?;
    (value.abs() <= limit)
        .then_some(value)
        .ok_or(Fault::Damaged)
}

impl Pps {
    /// Parses what follows the NAL unit header.
    pub fn parse(payload: &[u8]) -> Result<Self, Fault> {
        let mut bits = Bits::new(payload);
        let id = bits.at_most(63)?;
        let sps_id = bits.at_most(15)?;
        let dependent_slice_segments = bits.flag()?;
        let output_flag_present = bits.flag()?;
        let extra_slice_header_bits = bits.bits(3)?;
        let sign_data_hiding = bits.flag()?;
        let cabac_init_present = bits.flag()?;
        let num_ref_idx_default = [bits.at_most(14)? + 1, bits.at_most(14)? + 1];
        let init_qp_minus26 = within(&mut bits, 26)?;
        let constrained_intra_pred = bits.flag()?;
        let transform_skip = bits.flag()?;
        let cu_qp_delta = bits.flag()?;
        let diff_cu_qp_delta_depth = if cu_qp_delta { bits.at_most(3)? } else { 0 };
        let cb_qp_offset = within(&mut bits, 12)?;
        let cr_qp_offset = within(&mut bits, 12)?;
        let slice_chroma_qp_offsets_present = bits.flag()?;
        let weighted_pred = bits.flag()?;
        let weighted_bipred = bits.flag()?;
        let transquant_bypass = bits.flag()?;
        let tiles_enabled = bits.flag()?;
        let entropy_coding_sync = bits.flag()?;
        let tiles = if tiles_enabled {
            let columns = bits.at_most(19)? + 1;
            let rows = bits.at_most(21)? + 1;
            let sizes = if bits.flag()? {
                None
            } else {
                let mut read = |count: u32| -> Result<Vec<u32>, Fault> {
                    (1..count).map(|_| Ok(bits.at_most(2047)? + 1)).collect()
                };
                Some((read(columns)?, read(rows)?))
            };
            Some(Tiles {
                columns,
                rows,
                sizes,
                loop_filter_across: bits.flag()?,
            })
        } else {
            None
        };
        let loop_filter_across_slices = bits.flag()?;
        let (mut deblocking_override, mut deblocking_disabled) = (false, false);
        let (mut beta_offset_div2, mut tc_offset_div2) = (0, 0);
        if bits.flag()? {
            deblocking_override = bits.flag()?;
            deblocking_disabled = bits.flag()?;
            if !deblocking_disabled {
                beta_offset_div2 = within(&mut bits, 6)?;
                tc_offset_div2 = within(&mut bits, 6)?;
            }
        }
        let scaling_lists = if bits.flag()? {
            Some(ScalingLists::parse(&mut bits)?)
        } else {
            None
        };
        let lists_modification_present = bits.flag()?;
        let log2_parallel_merge_level_minus2 = bits.at_most(4)?;
        let slice_header_extension_present = bits.flag()?;
        // Range, multilayer, 3D and screen content extensions.
        if bits.flag()? {
            require(bits.bits(4)? == 0, "extensions of H.265")?;
        }
        Ok(Self {
            id,
            sps_id,
            dependent_slice_segments,
            output_flag_present,
            extra_slice_header_bits,
            sign_data_hiding,
            cabac_init_present,
            num_ref_idx_default,
            init_qp_minus26,
            constrained_intra_pred,
            transform_skip,
            cu_qp_delta,
            diff_cu_qp_delta_depth,
            cb_qp_offset,
            cr_qp_offset,
            slice_chroma_qp_offsets_present,
            weighted_pred,
            weighted_bipred,
            transquant_bypass,
            tiles,
            entropy_coding_sync,
            loop_filter_across_slices,
            deblocking_override,
            deblocking_disabled,
            beta_offset_div2,
            tc_offset_div2,
            scaling_lists,
            lists_modification_present,
            log2_parallel_merge_level_minus2,
            slice_header_extension_present,
        })
    }
}

/// A long-term reference picture a slice names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongTerm {
    /// The low bits of its picture order.
    pub poc_lsb: u32,
    /// How many times the low bits wrapped between it and the current
    /// picture, when the low bits alone could mean several pictures.
    pub msb_cycle: Option<u32>,
    pub used: bool,
}

/// How one reference picture is weighted: the change to the weight and the
/// offset for luma, and for each of the two chroma planes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Weight {
    pub luma: Option<(i32, i32)>,
    pub chroma: Option<[(i32, i32); 2]>,
}

/// Weighted prediction for the pictures of both lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Weights {
    pub luma_log2_denom: u32,
    pub delta_chroma_log2_denom: i32,
    pub lists: [Vec<Weight>; 2],
}

impl Weights {
    fn parse(bits: &mut Bits, counts: [u32; 2]) -> Result<Self, Fault> {
        let luma_log2_denom = bits.at_most(7)?;
        let delta_chroma_log2_denom = bits.se()?;
        let chroma_log2_denom = luma_log2_denom as i32 + delta_chroma_log2_denom;
        if !(0..=7).contains(&chroma_log2_denom) {
            return Err(Fault::Damaged);
        }
        let mut list = |count: u32| -> Result<Vec<Weight>, Fault> {
            let luma: Vec<bool> = (0..count).map(|_| bits.flag()).collect::<Result<_, _>>()?;
            let chroma: Vec<bool> = (0..count).map(|_| bits.flag()).collect::<Result<_, _>>()?;
            let mut weights = Vec::new();
            for (luma, chroma) in luma.into_iter().zip(chroma) {
                let mut weight = Weight::default();
                if luma {
                    weight.luma = Some((within(bits, 128)?, within(bits, 128)?));
                }
                if chroma {
                    let mut planes = [(0, 0); 2];
                    for plane in &mut planes {
                        let delta = within(bits, 128)?;
                        let offset = within(bits, 512)?;
                        let scaled =
                            (128 * ((1 << chroma_log2_denom) + delta)) >> chroma_log2_denom;
                        *plane = (delta, (128 + offset - scaled).clamp(-128, 127));
                    }
                    weight.chroma = Some(planes);
                }
                weights.push(weight);
            }
            Ok(weights)
        };
        Ok(Self {
            luma_log2_denom,
            delta_chroma_log2_denom,
            lists: [list(counts[0])?, list(counts[1])?],
        })
    }
}

/// The header of a slice segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_in_picture: bool,
    pub pps_id: u32,
    /// It takes all that follows, but for where its data starts, from the
    /// slice segment before it.
    pub dependent: bool,
    /// The coding tree block it starts at.
    pub address: u32,
    pub slice_type: u32,
    pub output: bool,
    pub colour_plane: u32,
    pub poc_lsb: u32,
    pub short_term: ShortTermSet,
    /// Bits the header spends on a set of its own.
    pub short_term_bits: u32,
    pub long_term: Vec<LongTerm>,
    pub temporal_mvp: bool,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    /// How many pictures each list holds.
    pub num_ref_idx: [u32; 2],
    /// For each list, which of the candidates each entry is.
    pub modification: [Option<Vec<u32>>; 2],
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub collocated_from_l0: bool,
    pub collocated_ref_idx: u32,
    pub weights: Option<Weights>,
    pub five_minus_max_merge_cand: u32,
    pub qp_delta: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub loop_filter_across_slices: bool,
    pub entry_points: u32,
    /// Where the slice data starts in the NAL unit, in bytes, not counting the
    /// ones that keep start codes out.
    pub data_offset: u32,
    /// How many such bytes the header holds.
    pub emulation_bytes: u32,
}

impl SliceHeader {
    /// Which picture parameter set the slice segment in `unit` uses.
    pub fn pps_id(unit: &[u8], nal: Nal) -> Result<u32, Fault> {
        let mut bits = Bits::new(unit.get(2..).ok_or(Fault::Damaged)?);
        bits.flag()?;
        if nal.kind >= 16 {
            bits.flag()?;
        }
        bits.at_most(63)
    }

    /// Parses the slice segment `unit`, a whole NAL unit. `previous` is the
    /// header before it in the picture, for a dependent segment to take after.
    pub fn parse(
        unit: &[u8],
        nal: Nal,
        sps: &Sps,
        pps: &Pps,
        previous: Option<&Self>,
    ) -> Result<Self, Fault> {
        let mut bits = Bits::new(unit.get(2..).ok_or(Fault::Damaged)?);
        let first_in_picture = bits.flag()?;
        if nal.kind >= 16 {
            bits.flag()?;
        }
        let pps_id = bits.at_most(63)?;
        let (mut dependent, mut address) = (false, 0);
        if !first_in_picture {
            if pps.dependent_slice_segments {
                dependent = bits.flag()?;
            }
            let (width, height) = sps.tree_blocks();
            address = bits.bits(bits_for(width * height))?;
            if address == 0 || address >= width * height {
                return Err(Fault::Damaged);
            }
        }
        let mut header = if dependent {
            let mut header = previous.ok_or(Fault::Damaged)?.clone();
            header.first_in_picture = false;
            header.dependent = true;
            header.address = address;
            header
        } else {
            let mut header = Self::independent(&mut bits, nal, sps, pps)?;
            header.first_in_picture = first_in_picture;
            header.pps_id = pps_id;
            header.address = address;
            header
        };
        header.entry_points = 0;
        if pps.tiles.is_some() || pps.entropy_coding_sync {
            header.entry_points = bits.at_most(8192)?;
            if header.entry_points > 0 {
                let length = bits.at_most(31)? + 1;
                for _ in 0..header.entry_points {
                    bits.bits(length)?;
                }
            }
        }
        if pps.slice_header_extension_present {
            for _ in 0..bits.at_most(256)? {
                bits.bits(8)?;
            }
        }
        // A one, then zeros to the end of the byte.
        if !bits.flag()? {
            return Err(Fault::Damaged);
        }
        while !bits.position().is_multiple_of(8) {
            bits.flag()?;
        }
        header.data_offset = 2 + (bits.position() / 8) as u32;
        header.emulation_bytes = bits.skipped();
        Ok(header)
    }

    /// What a slice segment that is not dependent says for itself.
    fn independent(bits: &mut Bits, nal: Nal, sps: &Sps, pps: &Pps) -> Result<Self, Fault> {
        bits.bits(pps.extra_slice_header_bits)?;
        let slice_type = bits.at_most(2)?;
        let output = !pps.output_flag_present || bits.flag()?;
        let mut header = Self {
            first_in_picture: false,
            pps_id: 0,
            dependent: false,
            address: 0,
            slice_type,
            output,
            colour_plane: 0,
            poc_lsb: 0,
            short_term: ShortTermSet::default(),
            short_term_bits: 0,
            long_term: Vec::new(),
            temporal_mvp: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx: [0; 2],
            modification: [None, None],
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            weights: None,
            five_minus_max_merge_cand: 0,
            qp_delta: 0,
            cb_qp_offset: 0,
            cr_qp_offset: 0,
            deblocking_disabled: pps.deblocking_disabled,
            beta_offset_div2: pps.beta_offset_div2,
            tc_offset_div2: pps.tc_offset_div2,
            loop_filter_across_slices: pps.loop_filter_across_slices,
            entry_points: 0,
            data_offset: 0,
            emulation_bytes: 0,
        };
        if !nal.is_idr() {
            header.poc_lsb = bits.bits(sps.log2_max_poc_lsb)?;
            if bits.flag()? {
                let sets = &sps.short_term_sets;
                let index = match sets.len() {
                    0 => return Err(Fault::Damaged),
                    count => bits.bits(bits_for(count as u32))? as usize,
                };
                header.short_term = sets.get(index).ok_or(Fault::Damaged)?.clone();
            } else {
                let before = bits.position();
                header.short_term = ShortTermSet::parse(bits, &sps.short_term_sets, true)?;
                header.short_term_bits = (bits.position() - before) as u32;
            }
            if sps.long_term_present {
                header.long_term = Self::long_term(bits, sps)?;
            }
            if sps.temporal_mvp {
                header.temporal_mvp = bits.flag()?;
            }
        }
        if sps.sample_adaptive_offset {
            header.sao_luma = bits.flag()?;
            header.sao_chroma = bits.flag()?;
        }
        if slice_type != SLICE_I {
            let both = slice_type == SLICE_B;
            header.num_ref_idx = [pps.num_ref_idx_default[0], 0];
            if both {
                header.num_ref_idx[1] = pps.num_ref_idx_default[1];
            }
            if bits.flag()? {
                header.num_ref_idx[0] = bits.at_most(14)? + 1;
                if both {
                    header.num_ref_idx[1] = bits.at_most(14)? + 1;
                }
            }
            let long = header.long_term.iter().filter(|picture| picture.used);
            let candidates = (header.short_term.used() + long.count()) as u32;
            if candidates == 0 {
                return Err(Fault::Damaged);
            }
            if pps.lists_modification_present && candidates > 1 {
                for list in 0..=usize::from(both) {
                    if bits.flag()? {
                        let entries = (0..header.num_ref_idx[list])
                            .map(|_| bits.bits(bits_for(candidates)))
                            .collect::<Result<Vec<u32>, Fault>>()?;
                        if entries.iter().any(|&entry| entry >= candidates) {
                            return Err(Fault::Damaged);
                        }
                        header.modification[list] = Some(entries);
                    }
                }
            }
            if both {
                header.mvd_l1_zero = bits.flag()?;
            }
            if pps.cabac_init_present {
                header.cabac_init = bits.flag()?;
            }
            if header.temporal_mvp {
                if both {
                    header.collocated_from_l0 = bits.flag()?;
                }
                let list = usize::from(!header.collocated_from_l0);
                if header.num_ref_idx[list] > 1 {
                    header.collocated_ref_idx = bits.at_most(header.num_ref_idx[list] - 1)?;
                }
            }
            if (pps.weighted_pred && !both) || (pps.weighted_bipred && both) {
                header.weights = Some(Weights::parse(bits, header.num_ref_idx)?);
            }
            header.five_minus_max_merge_cand = bits.at_most(4)?;
        }
        header.qp_delta = within(bits, 51)?;
        if pps.slice_chroma_qp_offsets_present {
            header.cb_qp_offset = within(bits, 12)?;
            header.cr_qp_offset = within(bits, 12)?;
        }
        if pps.deblocking_override && bits.flag()? {
            header.deblocking_disabled = bits.flag()?;
            if !header.deblocking_disabled {
                header.beta_offset_div2 = within(bits, 6)?;
                header.tc_offset_div2 = within(bits, 6)?;
            }
        }
        if pps.loop_filter_across_slices
            && (header.sao_luma || header.sao_chroma || !header.deblocking_disabled)
        {
            header.loop_filter_across_slices = bits.flag()?;
        }
        Ok(header)
    }

    fn long_term(bits: &mut Bits, sps: &Sps) -> Result<Vec<LongTerm>, Fault> {
        let listed = sps.long_term.len() as u32;
        let from_sps = if listed > 0 { bits.at_most(listed)? } else { 0 };
        let own = bits.at_most(32 - from_sps)?;
        let mut pictures: Vec<LongTerm> = Vec::new();
        let mut cycle = 0;
        for index in 0..from_sps + own {
            let (poc_lsb, used) = if index < from_sps {
                let which = if listed > 1 {
                    bits.bits(bits_for(listed))?
                } else {
                    0
                };
                *sps.long_term.get(which as usize).ok_or(Fault::Damaged)?
            } else {
                (bits.bits(sps.log2_max_poc_lsb)?, bits.flag()?)
            };
            // Each counts on from the one before it of its kind.
            if index == 0 || index == from_sps {
                cycle = 0;
            }
            let msb_cycle = if bits.flag()? {
                cycle += bits.at_most(0xffff)?;
                Some(cycle)
            } else {
                None
            };
            pictures.push(LongTerm {
                poc_lsb,
                msb_cycle,
                used,
            });
        }
        Ok(pictures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::nal_units;

    /// Six access units from a hardware encoder, 324 by 242, each behind its
    /// length. The first and fifth are keyframes.
    const UNITS: &[u8] = include_bytes!("../../tests/data/pictures-h265.units");

    fn access_units() -> Vec<&'static [u8]> {
        let mut rest = UNITS;
        let mut units = Vec::new();
        while let Some((length, after)) = rest.split_first_chunk::<4>() {
            let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
            units.push(unit);
            rest = after;
        }
        units
    }

    /// The parameter sets and the first slice segment of an access unit.
    fn parts(access_unit: &[u8]) -> (Option<Sps>, Option<Pps>, &[u8], Nal) {
        let (mut sps, mut pps, mut slice) = (None, None, None);
        for unit in nal_units(access_unit) {
            let nal = Nal::parse(unit).expect("a NAL unit header");
            match nal.kind {
                NAL_SPS => sps = Some(Sps::parse(&unit[2..]).expect("a sequence")),
                NAL_PPS => pps = Some(Pps::parse(&unit[2..]).expect("a picture set")),
                _ if nal.is_slice() => slice = slice.or(Some((unit, nal))),
                _ => {}
            }
        }
        let (slice, nal) = slice.expect("a slice");
        (sps, pps, slice, nal)
    }

    #[test]
    fn a_real_stream_is_read() {
        let units = access_units();
        assert_eq!(units.len(), 6);
        let (sps, pps, slice, nal) = parts(units[0]);
        let (sps, pps) = (sps.unwrap(), pps.unwrap());
        // Coded in whole blocks of 16, and cropped to what was asked for.
        assert_eq!((sps.width, sps.height), (336, 256));
        assert_eq!(sps.crop, [0, 12, 0, 14]);
        assert_eq!(sps.size(), (324, 242));
        assert_eq!(sps.scaling_lists, Some(ScalingLists::default()));
        assert_eq!(pps.sps_id, sps.id);
        assert!(nal.is_idr() && nal.is_irap());
        let key = SliceHeader::parse(slice, nal, &sps, &pps, None).unwrap();
        assert!(key.first_in_picture && key.output && !key.dependent);
        assert_eq!((key.slice_type, key.num_ref_idx), (SLICE_I, [0, 0]));
        assert!((3..slice.len() as u32).contains(&key.data_offset));

        for (n, unit) in units.iter().enumerate().take(4).skip(1) {
            let (_, _, slice, nal) = parts(unit);
            assert!(!nal.is_irap() && nal.anchors_order());
            let header = SliceHeader::parse(slice, nal, &sps, &pps, None).unwrap();
            assert_eq!(header.poc_lsb, n as u32);
            // Each builds on the picture before it alone.
            assert_eq!(header.short_term.negative, [(-1, true)]);
            assert!(header.short_term.positive.is_empty() && header.long_term.is_empty());
            assert_eq!(header.num_ref_idx, [1, 0]);
            assert_eq!(SliceHeader::pps_id(slice, nal), Ok(pps.id));
        }
        // The second keyframe starts the count again.
        assert!(parts(units[4]).3.is_idr());
        let (_, _, slice, nal) = parts(units[5]);
        let header = SliceHeader::parse(slice, nal, &sps, &pps, None).unwrap();
        assert_eq!(header.poc_lsb, 1);
    }

    #[test]
    fn sets_built_on_others_follow_the_standard() {
        // Set 0: the two pictures before. Set 1 is set 0 one picture on, with
        // the picture set 0 was for added and its farthest dropped.
        let mut first = Bits::new(&[0b0111_1111, 0b1000_0000]);
        let zero = ShortTermSet::parse(&mut first, &[], false).unwrap();
        assert_eq!(zero.negative, [(-1, true), (-2, true)]);
        // Predicted; one back by default; sign minus; one apart; then for
        // each of -1, -2 and the picture itself: used, or else kept.
        let mut second = Bits::new(&[0b1111_0110, 0b1000_0000]);
        let one = ShortTermSet::parse(&mut second, &[zero], false).unwrap();
        assert_eq!(one.negative, [(-1, true), (-2, true), (-3, false)]);
        assert!(one.positive.is_empty());
        assert_eq!(one.used(), 2);
    }

    #[test]
    fn scaling_lists_run_in_the_order_given() {
        // Every list predicted from the default but the first 4 by 4, which
        // counts down from 8 by ones.
        let mut data = Vec::new();
        let mut bits = String::from("1");
        bits += &"011".repeat(16);
        bits += &"01".repeat(5 + 6 + 6 + 2);
        bits += "1";
        for chunk in bits.as_bytes().chunks(8) {
            let text = format!("{:0<8}", std::str::from_utf8(chunk).unwrap());
            data.push(u8::from_str_radix(&text, 2).unwrap());
        }
        let lists = ScalingLists::parse(&mut Bits::new(&data)).unwrap();
        let counted: Vec<u8> = (0..16)
            .map(|i| 7 - i)
            .map(|v: i32| v.rem_euclid(256) as u8)
            .collect();
        assert_eq!(lists.side_4[0][..], counted[..]);
        let rest = ScalingLists::default();
        assert_eq!(lists.side_4[1..], rest.side_4[1..]);
        assert_eq!((lists.side_8, lists.side_32), (rest.side_8, rest.side_32));
    }

    #[test]
    fn noise_and_truncation_do_no_harm() {
        let units = access_units();
        let (sps, pps, _, nal) = parts(units[0]);
        let (sps, pps) = (sps.unwrap(), pps.unwrap());
        let mut seed = 7u32;
        let mut noise = |length: usize| -> Vec<u8> {
            (0..length)
                .map(|_| {
                    seed = seed.wrapping_mul(48271) % 0x7fff_ffff;
                    (seed >> 8) as u8
                })
                .collect()
        };
        for length in 0..600 {
            let bytes = noise(length);
            let _ = Sps::parse(&bytes);
            let _ = Pps::parse(&bytes);
            let _ = ScalingLists::parse(&mut Bits::new(&bytes));
            for kind in [1u8, 19, 21] {
                let mut unit = vec![kind << 1, 1];
                unit.extend(&bytes);
                let nal = Nal::parse(&unit).unwrap();
                let first = SliceHeader::parse(&unit, nal, &sps, &pps, None).ok();
                let _ = SliceHeader::parse(&unit, nal, &sps, &pps, first.as_ref());
            }
        }
        for access_unit in &units {
            for unit in nal_units(access_unit) {
                for cut in 0..unit.len().min(200) {
                    let _ = Sps::parse(&unit[..cut]);
                    let _ = Pps::parse(&unit[..cut]);
                    let _ = SliceHeader::parse(&unit[..cut], nal, &sps, &pps, None);
                }
            }
        }
    }
}
