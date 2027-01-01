//! The parts of an H.264 stream a hardware decoder has to be told about: the
//! parameter sets and slice headers (ITU-T H.264 clause 7), and in [`dpb`] the
//! reference pictures (clause 8.2).
//!
//! This covers what a remote desktop host sends: progressive 8-bit 4:2:0 with
//! I and P slices. Anything else is [`Fault::Unsupported`], for the software
//! decoder to take over.

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) mod continuity;
pub mod dpb;

/// Why a part of a stream could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// It is broken, or builds on something that never arrived.
    Damaged,
    /// It is sound, but uses something this code does not do.
    Unsupported(&'static str),
}

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

/// The NAL units of an Annex B access unit, without their start codes.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let start = |from: usize| {
        data.get(from..)?
            .windows(3)
            .position(|window| window == [0, 0, 1])
            .map(|at| from + at)
    };
    let mut next = start(0);
    std::iter::from_fn(move || {
        let begin = next? + 3;
        next = start(begin);
        let mut unit = &data[begin..next.unwrap_or(data.len())];
        // Zeros before a start code belong to it, not to the unit.
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        Some(unit)
    })
    .filter(|unit| !unit.is_empty())
}

/// Reads the bits of a NAL unit's payload, stepping over the bytes that keep
/// start codes out of it.
#[derive(Debug, Clone)]
pub struct Bits<'a> {
    data: &'a [u8],
    next: usize,
    zeros: u32,
    current: u8,
    left: u32,
    read: usize,
    skipped: u32,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: 0,
            zeros: 0,
            current: 0,
            left: 0,
            read: 0,
            skipped: 0,
        }
    }

    /// Bits read so far, not counting the ones stepped over.
    pub fn position(&self) -> usize {
        self.read
    }

    /// How many bytes were stepped over.
    pub fn skipped(&self) -> u32 {
        self.skipped
    }

    fn byte(&mut self) -> Result<u8, Fault> {
        let byte = *self.data.get(self.next).ok_or(Fault::Damaged)?;
        self.next += 1;
        Ok(byte)
    }

    fn bit(&mut self) -> Result<u32, Fault> {
        if self.left == 0 {
            let mut byte = self.byte()?;
            if self.zeros >= 2 && byte == 3 {
                byte = self.byte()?;
                self.zeros = 0;
                self.skipped += 1;
            }
            self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
            self.current = byte;
            self.left = 8;
        }
        self.left -= 1;
        self.read += 1;
        Ok(u32::from(self.current >> self.left) & 1)
    }

    pub fn flag(&mut self) -> Result<bool, Fault> {
        Ok(self.bit()? == 1)
    }

    pub fn bits(&mut self, count: u32) -> Result<u32, Fault> {
        (0..count).try_fold(0, |value, _| Ok(value << 1 | self.bit()?))
    }

    /// An unsigned Exp-Golomb number.
    pub fn ue(&mut self) -> Result<u32, Fault> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Fault::Damaged);
            }
        }
        Ok((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    /// A signed Exp-Golomb number.
    pub fn se(&mut self) -> Result<i32, Fault> {
        let code = self.ue()?;
        let size = i32::try_from(code.div_ceil(2)).map_err(|_| Fault::Damaged)?;
        Ok(if code % 2 == 1 { size } else { -size })
    }

    /// An unsigned number that must not be over `limit`.
    pub(crate) fn at_most(&mut self, limit: u32) -> Result<u32, Fault> {
        let value = self.ue()?;
        (value <= limit).then_some(value).ok_or(Fault::Damaged)
    }

    /// Whether anything but the closing one and its zeros is left.
    pub(crate) fn more_data(&self) -> bool {
        let mut rest = self.clone();
        match rest.bit() {
            Ok(0) => true,
            Ok(_) => std::iter::from_fn(|| rest.bit().ok()).any(|bit| bit == 1),
            Err(_) => false,
        }
    }
}

pub(crate) fn require(met: bool, what: &'static str) -> Result<(), Fault> {
    met.then_some(()).ok_or(Fault::Unsupported(what))
}

/// A sequence parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub id: u32,
    pub profile_idc: u8,
    pub level_idc: u8,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    /// Only for `poc_type` 0.
    pub log2_max_poc_lsb: u32,
    pub max_num_ref_frames: u32,
    pub gaps_allowed: bool,
    pub width_in_mbs: u32,
    pub height_in_mbs: u32,
    pub direct_8x8_inference: bool,
    /// Pixels cut from the left, right, top and bottom of the coded picture.
    pub crop: [u32; 4],
}

impl Sps {
    /// Parses the unit's payload, which follows its header byte.
    pub fn parse(payload: &[u8]) -> Result<Self, Fault> {
        let mut bits = Bits::new(payload);
        let profile_idc = bits.bits(8)? as u8;
        bits.bits(8)?;
        let level_idc = bits.bits(8)? as u8;
        let id = bits.at_most(31)?;
        require(matches!(profile_idc, 66 | 77 | 88 | 100), "the profile")?;
        if profile_idc == 100 {
            require(bits.ue()? == 1, "chroma other than 4:2:0")?;
            require(bits.ue()? == 0 && bits.ue()? == 0, "more than 8 bits")?;
            require(!bits.flag()?, "lossless coding")?;
            require(!bits.flag()?, "scaling matrices")?;
        }
        let log2_max_frame_num = bits.at_most(12)? + 4;
        let poc_type = bits.at_most(2)?;
        require(poc_type != 1, "picture order count type 1")?;
        let log2_max_poc_lsb = if poc_type == 0 {
            bits.at_most(12)? + 4
        } else {
            0
        };
        let max_num_ref_frames = bits.at_most(16)?;
        let gaps_allowed = bits.flag()?;
        let width_in_mbs = bits.at_most(1023)? + 1;
        let height_in_mbs = bits.at_most(1023)? + 1;
        require(bits.flag()?, "interlacing")?;
        let direct_8x8_inference = bits.flag()?;
        let mut crop = [0; 4];
        if bits.flag()? {
            // In 4:2:0 frames each step is two pixels, either way.
            for side in &mut crop {
                *side = 2 * bits.at_most(8 * 1024)?;
            }
        }
        if crop[0] + crop[1] >= 16 * width_in_mbs || crop[2] + crop[3] >= 16 * height_in_mbs {
            return Err(Fault::Damaged);
        }
        Ok(Self {
            id,
            profile_idc,
            level_idc,
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb,
            max_num_ref_frames,
            gaps_allowed,
            width_in_mbs,
            height_in_mbs,
            direct_8x8_inference,
            crop,
        })
    }

    /// The size of the picture as shown.
    pub fn size(&self) -> (u32, u32) {
        let [left, right, top, bottom] = self.crop;
        (
            16 * self.width_in_mbs - left - right,
            16 * self.height_in_mbs - top - bottom,
        )
    }
}

/// A picture parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub bottom_field_pic_order: bool,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub second_chroma_qp_index_offset: i32,
    pub deblocking_filter_control: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt: bool,
    pub transform_8x8: bool,
}

impl Pps {
    pub fn parse(payload: &[u8]) -> Result<Self, Fault> {
        let mut bits = Bits::new(payload);
        let id = bits.at_most(255)?;
        let sps_id = bits.at_most(31)?;
        let cabac = bits.flag()?;
        let bottom_field_pic_order = bits.flag()?;
        require(bits.ue()? == 0, "slice groups")?;
        let num_ref_idx_l0_default = bits.at_most(31)? + 1;
        let num_ref_idx_l1_default = bits.at_most(31)? + 1;
        let weighted_pred = bits.flag()?;
        let weighted_bipred_idc = bits.bits(2)?;
        let pic_init_qp_minus26 = bits.se()?;
        let pic_init_qs_minus26 = bits.se()?;
        let chroma_qp_index_offset = bits.se()?;
        let deblocking_filter_control = bits.flag()?;
        let constrained_intra_pred = bits.flag()?;
        let redundant_pic_cnt = bits.flag()?;
        let mut transform_8x8 = false;
        let mut second_chroma_qp_index_offset = chroma_qp_index_offset;
        if bits.more_data() {
            transform_8x8 = bits.flag()?;
            require(!bits.flag()?, "scaling matrices")?;
            second_chroma_qp_index_offset = bits.se()?;
        }
        Ok(Self {
            id,
            sps_id,
            cabac,
            bottom_field_pic_order,
            num_ref_idx_l0_default,
            num_ref_idx_l1_default,
            weighted_pred,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            second_chroma_qp_index_offset,
            deblocking_filter_control,
            constrained_intra_pred,
            redundant_pic_cnt,
            transform_8x8,
        })
    }
}

/// One change a slice header makes to the order of the reference list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reorder {
    /// The short-term picture this many picture numbers before the last one
    /// named (negative) or after it.
    Short(i32),
    /// The long-term picture of this number.
    Long(u32),
}

/// One memory management control operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mmco {
    /// Forget a short-term picture, this much before the current one.
    ForgetShort(u32),
    ForgetLong(u32),
    /// Keep a short-term picture for the long term, under an index.
    MakeLong {
        before: u32,
        index: u32,
    },
    /// Forget long-term pictures from this index on.
    LimitLong(u32),
    /// Keep the current picture for the long term.
    CurrentLong(u32),
}

/// What a slice header says to do with the references once its picture is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marking {
    /// Drop the oldest short-term picture to make room.
    SlidingWindow,
    /// What an IDR picture says: whether it is itself for the long term.
    Idr {
        long_term: bool,
    },
    Adaptive(Vec<Mmco>),
}

/// A slice header of a coded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_mb: u32,
    /// Predicted from earlier pictures, or else standing alone.
    pub predicted: bool,
    pub pps_id: u32,
    pub frame_num: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    /// Entries in the reference list; none for an I slice.
    pub num_ref_idx_l0: u32,
    pub reorder: Vec<Reorder>,
    pub marking: Marking,
    pub cabac_init_idc: u32,
    pub qp_delta: i32,
    pub deblocking_idc: u32,
    pub alpha_offset_div2: i32,
    pub beta_offset_div2: i32,
    /// Where the slice's data starts, counted from the unit's header byte and
    /// not counting the bytes stepped over.
    pub data_bit_offset: u32,
}

impl SliceHeader {
    /// Parses the header of a slice unit, given whole. `sets` finds a picture
    /// parameter set and the sequence parameter set it names.
    pub fn parse<'a>(
        unit: &[u8],
        sets: impl Fn(u32) -> Option<(&'a Pps, &'a Sps)>,
    ) -> Result<Self, Fault> {
        let &[header, ref payload @ ..] = unit else {
            return Err(Fault::Damaged);
        };
        let (ref_idc, idr) = (header >> 5 & 3, header & 0x1f == NAL_IDR);
        let mut bits = Bits::new(payload);
        let first_mb = bits.ue()?;
        let slice_type = bits.at_most(9)? % 5;
        require(matches!(slice_type, 0 | 2), "B, SP and SI slices")?;
        let predicted = slice_type == 0;
        let pps_id = bits.at_most(255)?;
        let (pps, sps) = sets(pps_id).ok_or(Fault::Damaged)?;
        require(!(predicted && pps.weighted_pred), "weighted prediction")?;
        let frame_num = bits.bits(sps.log2_max_frame_num)?;
        if idr {
            bits.ue()?;
        }
        let (mut poc_lsb, mut delta_poc_bottom) = (0, 0);
        if sps.poc_type == 0 {
            poc_lsb = bits.bits(sps.log2_max_poc_lsb)?;
            if pps.bottom_field_pic_order {
                delta_poc_bottom = bits.se()?;
            }
        }
        if pps.redundant_pic_cnt {
            require(bits.ue()? == 0, "redundant pictures")?;
        }
        let mut num_ref_idx_l0 = 0;
        let mut reorder = Vec::new();
        if predicted {
            num_ref_idx_l0 = if bits.flag()? {
                bits.at_most(31)? + 1
            } else {
                pps.num_ref_idx_l0_default
            };
            require(num_ref_idx_l0 <= 16, "field reference lists")?;
            if bits.flag()? {
                loop {
                    let change = match bits.ue()? {
                        0 => Reorder::Short(-step(&mut bits)?),
                        1 => Reorder::Short(step(&mut bits)?),
                        2 => Reorder::Long(bits.at_most(32)?),
                        3 => break,
                        _ => return Err(Fault::Damaged),
                    };
                    if reorder.len() > 32 {
                        return Err(Fault::Damaged);
                    }
                    reorder.push(change);
                }
            }
        }
        let mut marking = Marking::SlidingWindow;
        if ref_idc != 0 {
            if idr {
                bits.flag()?;
                marking = Marking::Idr {
                    long_term: bits.flag()?,
                };
            } else if bits.flag()? {
                let mut operations = Vec::new();
                loop {
                    let operation = match bits.ue()? {
                        0 => break,
                        1 => Mmco::ForgetShort(bits.at_most(1 << 17)? + 1),
                        2 => Mmco::ForgetLong(bits.at_most(32)?),
                        3 => Mmco::MakeLong {
                            before: bits.at_most(1 << 17)? + 1,
                            index: bits.at_most(16)?,
                        },
                        4 => Mmco::LimitLong(bits.at_most(17)?),
                        5 => return Err(Fault::Unsupported("a reference reset")),
                        6 => Mmco::CurrentLong(bits.at_most(16)?),
                        _ => return Err(Fault::Damaged),
                    };
                    if operations.len() > 64 {
                        return Err(Fault::Damaged);
                    }
                    operations.push(operation);
                }
                marking = Marking::Adaptive(operations);
            }
        }
        let cabac_init_idc = if pps.cabac && predicted {
            bits.at_most(2)?
        } else {
            0
        };
        let qp_delta = bits.se()?;
        let (mut deblocking_idc, mut alpha_offset_div2, mut beta_offset_div2) = (0, 0, 0);
        if pps.deblocking_filter_control {
            deblocking_idc = bits.at_most(2)?;
            if deblocking_idc != 1 {
                alpha_offset_div2 = bits.se()?;
                beta_offset_div2 = bits.se()?;
            }
        }
        Ok(Self {
            first_mb,
            predicted,
            pps_id,
            frame_num,
            poc_lsb,
            delta_poc_bottom,
            num_ref_idx_l0,
            reorder,
            marking,
            cabac_init_idc,
            qp_delta,
            deblocking_idc,
            alpha_offset_div2,
            beta_offset_div2,
            data_bit_offset: 8 + bits.position() as u32,
        })
    }
}

/// `abs_diff_pic_num_minus1`, as the step it stands for.
fn step(bits: &mut Bits<'_>) -> Result<i32, Fault> {
    Ok(bits.at_most(1 << 17)? as i32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_split_at_either_start_code() {
        let data = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        let units: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(units, [&[0x67, 1][..], &[0x68, 2], &[0x65, 3]]);
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn exp_golomb_numbers_and_stepped_over_bytes() {
        // 1, 010, 011, 00100, then a one and zeros.
        let mut bits = Bits::new(&[0b1010_0110, 0b0100_1000]);
        assert_eq!((bits.ue(), bits.ue()), (Ok(0), Ok(1)));
        assert_eq!((bits.se(), bits.se()), (Ok(-1), Ok(2)));
        assert_eq!(bits.position(), 12);
        assert!(!bits.more_data());

        let mut bits = Bits::new(&[0, 0, 3, 1]);
        assert_eq!(bits.bits(24), Ok(1));
        assert_eq!(bits.position(), 24);
        assert_eq!(bits.bits(1), Err(Fault::Damaged));
        assert_eq!(Bits::new(&[0; 8]).ue(), Err(Fault::Damaged));
    }
}
