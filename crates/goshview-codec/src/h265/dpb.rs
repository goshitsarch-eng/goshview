//! Which decoded pictures an H.265 picture builds on: its place in the order
//! of pictures (ITU-T H.265 clause 8.3.1), the reference picture set its slice
//! header names (8.3.2) and the lists its slices choose from (8.3.4).

use super::{MAX_REFERENCES, Nal, SliceHeader, Sps};
use crate::h264::Fault;

/// A decoded picture kept for others to build on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    pub surface: usize,
    pub poc: i32,
    pub long_term: bool,
}

/// What a kept picture is to the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Used, and earlier in the order of pictures.
    Before,
    /// Used, and later in the order of pictures.
    After,
    /// Used, and long-term.
    Long,
    /// Only kept for pictures still to come.
    Later,
}

/// The picture being decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    pub poc: i32,
    pub references: Vec<(Reference, Role)>,
}

/// The decoded picture buffer.
#[derive(Debug, Default)]
pub struct Dpb {
    pictures: Vec<Reference>,
    /// The picture order later pictures count from.
    anchor: i32,
    started: bool,
    /// Decoding started at the last IRAP picture, so the pictures that lead it
    /// and build on what came before cannot be decoded.
    leading_lost: bool,
}

impl Dpb {
    /// Takes the mark that a sequence has ended: the next picture is a
    /// keyframe that builds on nothing, whatever kind it is.
    pub fn end_sequence(&mut self) {
        self.started = false;
    }

    /// Places the picture `header` starts and applies its reference picture
    /// set. `None` means the picture is to be skipped.
    pub fn begin(
        &mut self,
        sps: &Sps,
        nal: Nal,
        header: &SliceHeader,
    ) -> Result<Option<Current>, Fault> {
        if !self.started && !nal.is_irap() {
            return Err(Fault::Damaged);
        }
        // Nothing before such a picture is used again.
        let fresh = nal.is_idr_or_bla() || (nal.is_irap() && !self.started);
        if nal.is_irap() {
            self.leading_lost = fresh;
        }
        if nal.is_rasl() && self.leading_lost {
            return Ok(None);
        }

        let max = 1i32 << sps.log2_max_poc_lsb;
        let lsb = header.poc_lsb as i32;
        let poc = if fresh {
            lsb
        } else {
            let before = self.anchor & (max - 1);
            let msb = self.anchor - before;
            if lsb < before && before - lsb >= max / 2 {
                msb + max + lsb
            } else if lsb > before && lsb - before > max / 2 {
                msb - max + lsb
            } else {
                msb + lsb
            }
        };
        if fresh {
            self.pictures.clear();
            return Ok(Some(Current {
                poc,
                references: Vec::new(),
            }));
        }

        let mut kept: Vec<(Reference, Role)> = Vec::new();
        let mut take = |pictures: &mut Vec<Reference>,
                        found: Option<usize>,
                        used: bool,
                        role: Role|
         -> Result<(), Fault> {
            match found {
                Some(index) => {
                    let mut picture = pictures.swap_remove(index);
                    picture.long_term = role == Role::Long;
                    kept.push((picture, if used { role } else { Role::Later }));
                    Ok(())
                }
                // What is not used may be missing.
                None if used => Err(Fault::Damaged),
                None => Ok(()),
            }
        };
        for picture in &header.long_term {
            let lsb = picture.poc_lsb as i32;
            let found = match picture.msb_cycle {
                Some(cycle) => {
                    let back = i64::from(cycle) * i64::from(max);
                    let whole = i64::from(poc - (poc & (max - 1)) + lsb) - back;
                    let wanted = |kept: &Reference| i64::from(kept.poc) == whole;
                    self.pictures.iter().position(wanted)
                }
                None => {
                    let low = |kept: &Reference| kept.poc & (max - 1) == lsb;
                    self.pictures.iter().position(low)
                }
            };
            take(&mut self.pictures, found, picture.used, Role::Long)?;
        }
        let short = [
            (&header.short_term.negative, Role::Before),
            (&header.short_term.positive, Role::After),
        ];
        for (set, role) in short {
            for &(distance, used) in set {
                let wanted = |kept: &Reference| !kept.long_term && kept.poc == poc + distance;
                let found = self.pictures.iter().position(wanted);
                take(&mut self.pictures, found, used, role)?;
            }
        }
        if kept.len() > MAX_REFERENCES {
            return Err(Fault::Damaged);
        }
        // Whatever the set leaves out is no longer needed.
        self.pictures = kept.iter().map(|&(picture, _)| picture).collect();
        Ok(Some(Current {
            poc,
            references: kept,
        }))
    }

    /// The two lists of a slice, as places in `current.references`.
    pub fn lists(current: &Current, header: &SliceHeader) -> Result<[Vec<u8>; 2], Fault> {
        let of = |role: Role| {
            let all = current.references.iter().enumerate();
            all.filter(move |(_, entry)| entry.1 == role)
                .map(|(index, _)| index as u8)
        };
        let orders = [
            [Role::Before, Role::After, Role::Long],
            [Role::After, Role::Before, Role::Long],
        ];
        let mut lists = [Vec::new(), Vec::new()];
        for (list, order) in orders.into_iter().enumerate() {
            let length = header.num_ref_idx[list] as usize;
            if length == 0 {
                continue;
            }
            let candidates: Vec<u8> = order.into_iter().flat_map(of).collect();
            if candidates.is_empty() || length > MAX_REFERENCES {
                return Err(Fault::Damaged);
            }
            for entry in 0..length {
                let chosen = match &header.modification[list] {
                    Some(entries) => *entries.get(entry).ok_or(Fault::Damaged)? as usize,
                    // Round and round the candidates until the list is full.
                    None => entry % candidates.len(),
                };
                lists[list].push(*candidates.get(chosen).ok_or(Fault::Damaged)?);
            }
        }
        Ok(lists)
    }

    /// A surface out of `count` that holds no kept picture.
    pub fn free_surface(&self, count: usize) -> Option<usize> {
        (0..count).find(|&surface| self.pictures.iter().all(|kept| kept.surface != surface))
    }

    /// Keeps the decoded picture, which is in `surface`.
    pub fn finish(&mut self, nal: Nal, current: &Current, surface: usize) {
        self.pictures.push(Reference {
            surface,
            poc: current.poc,
            long_term: false,
        });
        if nal.anchors_order() {
            self.anchor = current.poc;
        }
        self.started = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h265::{LongTerm, ShortTermSet};

    fn sps() -> Sps {
        Sps {
            id: 0,
            width: 64,
            height: 64,
            crop: [0; 4],
            log2_max_poc_lsb: 4,
            max_dec_pic_buffering_minus1: 4,
            log2_min_coding_block_minus3: 0,
            log2_diff_max_min_coding_block: 2,
            log2_min_transform_block_minus2: 0,
            log2_diff_max_min_transform_block: 3,
            max_transform_depth_inter: 0,
            max_transform_depth_intra: 0,
            scaling_lists: None,
            amp: false,
            sample_adaptive_offset: false,
            pcm: None,
            short_term_sets: Vec::new(),
            long_term_present: true,
            long_term: Vec::new(),
            temporal_mvp: false,
            strong_intra_smoothing: false,
        }
    }

    fn nal(kind: u8) -> Nal {
        Nal {
            kind,
            layer: 0,
            temporal_id: 0,
        }
    }

    /// The header of a P slice that uses each picture it is said to.
    fn header(poc_lsb: u32, negative: &[(i32, bool)], long_term: &[LongTerm]) -> SliceHeader {
        let used = negative.iter().filter(|entry| entry.1).count()
            + long_term.iter().filter(|entry| entry.used).count();
        SliceHeader {
            poc_lsb,
            short_term: ShortTermSet {
                negative: negative.to_vec(),
                positive: Vec::new(),
            },
            long_term: long_term.to_vec(),
            num_ref_idx: [used as u32, 0],
            ..blank()
        }
    }

    /// The header of an IDR picture's only slice.
    fn blank() -> SliceHeader {
        SliceHeader {
            first_in_picture: true,
            pps_id: 0,
            dependent: false,
            address: 0,
            slice_type: 2,
            output: true,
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
            deblocking_disabled: false,
            beta_offset_div2: 0,
            tc_offset_div2: 0,
            loop_filter_across_slices: false,
            entry_points: 0,
            data_offset: 0,
            emulation_bytes: 0,
        }
    }

    /// Decodes a picture into the first free surface.
    fn decode(dpb: &mut Dpb, kind: u8, header: &SliceHeader) -> Result<Current, Fault> {
        let current = dpb.begin(&sps(), nal(kind), header)?.expect("a picture");
        let surface = dpb.free_surface(8).expect("a surface");
        dpb.finish(nal(kind), &current, surface);
        Ok(current)
    }

    #[test]
    fn pictures_are_placed_and_their_references_found() {
        let mut dpb = Dpb::default();
        // Nothing can start before a keyframe.
        assert_eq!(
            dpb.begin(&sps(), nal(1), &header(1, &[(-1, true)], &[])),
            Err(Fault::Damaged)
        );
        assert_eq!(decode(&mut dpb, 19, &blank()).unwrap().poc, 0);
        // Each builds on the one before; the low bits wrap at 16.
        for n in 1..40 {
            let current = decode(&mut dpb, 1, &header(n % 16, &[(-1, true)], &[])).unwrap();
            assert_eq!(current.poc, n as i32);
            let [(reference, role)] = current.references[..] else {
                panic!("one reference at {n}");
            };
            assert_eq!((reference.poc, role), (n as i32 - 1, Role::Before));
            let lists = Dpb::lists(&current, &header(n % 16, &[(-1, true)], &[])).unwrap();
            assert_eq!(lists, [vec![0], vec![]]);
        }
        // A picture that was dropped is missed.
        let gap = header(41 % 16, &[(-1, true)], &[]);
        assert_eq!(dpb.begin(&sps(), nal(1), &gap), Err(Fault::Damaged));
    }

    #[test]
    fn long_term_pictures_are_kept_and_listed_last() {
        let mut dpb = Dpb::default();
        decode(&mut dpb, 19, &blank()).unwrap();
        let keep = |used| LongTerm {
            poc_lsb: 0,
            msb_cycle: None,
            used,
        };
        // Picture 0 is kept as long-term while 1 to 20 go by.
        for n in 1..=20 {
            let header = header(n % 16, &[(-1, n > 1)], &[keep(false)]);
            let header = if n == 1 {
                // The first has only the long-term picture to use.
                self::header(1, &[], &[keep(true)])
            } else {
                header
            };
            decode(&mut dpb, 1, &header).unwrap();
        }
        // Its low bits are those of picture 16 too, which is not kept.
        let whole = LongTerm {
            poc_lsb: 0,
            msb_cycle: Some(1),
            used: true,
        };
        let header = header(21 % 16, &[(-1, true)], &[whole]);
        let current = decode(&mut dpb, 1, &header).unwrap();
        let pocs: Vec<(i32, Role)> = current
            .references
            .iter()
            .map(|(picture, role)| (picture.poc, *role))
            .collect();
        assert_eq!(pocs, [(0, Role::Long), (20, Role::Before)]);
        // Short-term first in the list, whatever the order they are kept in.
        assert_eq!(Dpb::lists(&current, &header).unwrap(), [vec![1, 0], vec![]]);
    }
}
