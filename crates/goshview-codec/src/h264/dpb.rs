//! The reference pictures of a stream of frames: which to keep, what order a
//! slice sees them in, and their picture order counts (H.264 clause 8.2).

use super::{Fault, Marking, Mmco, Reorder, SliceHeader, Sps};

/// A picture kept to predict others from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    /// Where the decoded picture is: an index of the owner's choosing.
    pub surface: usize,
    pub frame_num: u32,
    /// Its long-term index, if it is kept for the long term.
    pub long_term: Option<u32>,
    pub top_poc: i32,
    pub bottom_poc: i32,
}

/// A picture about to be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Current {
    pub frame_num: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    pub idr: bool,
    /// Whether later pictures may predict from it.
    pub reference: bool,
}

#[derive(Debug, Default)]
pub struct Dpb {
    references: Vec<Reference>,
    /// The highest long-term index allowed, if any is.
    max_long_term: Option<u32>,
    /// An IDR picture has been seen.
    started: bool,
    previous_reference_frame_num: u32,
    previous_frame_num: u32,
    frame_num_offset: i64,
    poc_msb: i32,
    poc_lsb: i32,
}

impl Dpb {
    /// The pictures held, in no particular order.
    pub fn references(&self) -> &[Reference] {
        &self.references
    }

    /// The first of `surfaces` that holds no reference.
    pub fn free_surface(&self, surfaces: usize) -> Option<usize> {
        (0..surfaces).find(|&index| self.references.iter().all(|r| r.surface != index))
    }

    /// Works out a picture from its first slice's header. `ref_idc` is that
    /// unit's `nal_ref_idc`.
    pub fn begin(
        &mut self,
        sps: &Sps,
        header: &SliceHeader,
        idr: bool,
        ref_idc: u8,
    ) -> Result<Current, Fault> {
        let max_frame_num = 1u32 << sps.log2_max_frame_num;
        if idr {
            *self = Self {
                started: true,
                ..Self::default()
            };
        } else if !self.started {
            return Err(Fault::Damaged);
        } else if header.frame_num != self.previous_reference_frame_num
            && header.frame_num != (self.previous_reference_frame_num + 1) % max_frame_num
        {
            // A reference picture went missing, unless the stream may skip.
            return Err(if sps.gaps_allowed {
                Fault::Unsupported("gaps in frame numbers")
            } else {
                Fault::Damaged
            });
        }

        let (top_poc, bottom_poc) = if sps.poc_type == 0 {
            let max_lsb = 1i32 << sps.log2_max_poc_lsb;
            let lsb = header.poc_lsb as i32;
            let msb = if lsb < self.poc_lsb && self.poc_lsb - lsb >= max_lsb / 2 {
                self.poc_msb.wrapping_add(max_lsb)
            } else if lsb > self.poc_lsb && lsb - self.poc_lsb > max_lsb / 2 {
                self.poc_msb.wrapping_sub(max_lsb)
            } else {
                self.poc_msb
            };
            if ref_idc != 0 {
                (self.poc_msb, self.poc_lsb) = (msb, lsb);
            }
            let top = msb.wrapping_add(lsb);
            (top, top.wrapping_add(header.delta_poc_bottom))
        } else {
            if !idr && header.frame_num < self.previous_frame_num {
                self.frame_num_offset += i64::from(max_frame_num);
            }
            let doubled = 2 * (self.frame_num_offset + i64::from(header.frame_num));
            let poc = match (idr, ref_idc) {
                (true, _) => 0,
                (false, 0) => doubled - 1,
                (false, _) => doubled,
            };
            (poc as i32, poc as i32)
        };
        self.previous_frame_num = header.frame_num;

        Ok(Current {
            frame_num: header.frame_num,
            top_poc,
            bottom_poc,
            idr,
            reference: ref_idc != 0,
        })
    }

    /// A short-term picture's number as seen from the current one, which counts
    /// ones from before `frame_num` wrapped as negative.
    fn pic_num(reference: &Reference, current: &Current, sps: &Sps) -> i64 {
        let number = i64::from(reference.frame_num);
        if reference.frame_num > current.frame_num {
            number - (1 << sps.log2_max_frame_num)
        } else {
            number
        }
    }

    /// The reference list a P slice sees, as long as the slice says. A `None`
    /// is an entry with no picture.
    pub fn list0(
        &self,
        sps: &Sps,
        current: &Current,
        header: &SliceHeader,
    ) -> Result<Vec<Option<Reference>>, Fault> {
        if !header.predicted {
            return Ok(Vec::new());
        }
        // Short-term pictures, newest first, then long-term by index.
        let mut list = self.references.clone();
        list.sort_by_key(|r| match r.long_term {
            None => (0, -Self::pic_num(r, current, sps)),
            Some(index) => (1, i64::from(index)),
        });
        let length = header.num_ref_idx_l0 as usize;
        let mut list: Vec<Option<Reference>> = list.into_iter().map(Some).collect();
        list.resize(length, None);

        let max = 1i64 << sps.log2_max_frame_num;
        let mut predicted = i64::from(current.frame_num);
        for (position, change) in header.reorder.iter().enumerate() {
            let wanted = match *change {
                Reorder::Short(step) => {
                    // Kept within 0..max, as the number before wrapping.
                    predicted = (predicted + i64::from(step)).rem_euclid(max);
                    let number = if predicted > i64::from(current.frame_num) {
                        predicted - max
                    } else {
                        predicted
                    };
                    self.references
                        .iter()
                        .find(|r| r.long_term.is_none() && Self::pic_num(r, current, sps) == number)
                }
                Reorder::Long(number) => {
                    self.references.iter().find(|r| r.long_term == Some(number))
                }
            };
            let wanted = *wanted.ok_or(Fault::Damaged)?;
            if position >= length {
                return Err(Fault::Damaged);
            }
            list.insert(position, Some(wanted));
            // Its old place, further on, closes up.
            if let Some(again) = list[position + 1..]
                .iter()
                .position(|entry| entry.is_some_and(|r| r.surface == wanted.surface))
            {
                list.remove(position + 1 + again);
            }
            list.truncate(length);
        }
        if list.iter().all(Option::is_none) {
            return Err(Fault::Damaged);
        }
        Ok(list)
    }

    fn forget(&mut self, unwanted: impl Fn(&Reference) -> bool) {
        self.references.retain(|r| !unwanted(r));
    }

    /// Takes in a decoded picture, held in `surface`, as its header's marking
    /// says.
    pub fn finish(
        &mut self,
        sps: &Sps,
        current: &Current,
        marking: &Marking,
        surface: usize,
    ) -> Result<(), Fault> {
        if !current.reference {
            return Ok(());
        }
        let mut kept = Reference {
            surface,
            frame_num: current.frame_num,
            long_term: None,
            top_poc: current.top_poc,
            bottom_poc: current.bottom_poc,
        };
        let room = sps.max_num_ref_frames.max(1) as usize;
        match marking {
            Marking::Idr { long_term } => {
                self.references.clear();
                self.max_long_term = long_term.then_some(0);
                kept.long_term = long_term.then_some(0);
            }
            Marking::SlidingWindow => {
                while self.references.len() >= room {
                    let oldest = self
                        .references
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.long_term.is_none())
                        .min_by_key(|(_, r)| Self::pic_num(r, current, sps))
                        .map(|(at, _)| at)
                        .ok_or(Fault::Damaged)?;
                    self.references.remove(oldest);
                }
            }
            Marking::Adaptive(operations) => {
                let now = i64::from(current.frame_num);
                for operation in operations {
                    match *operation {
                        Mmco::ForgetShort(before) => {
                            let number = now - i64::from(before);
                            let before = self.references.len();
                            self.forget(|r| {
                                r.long_term.is_none() && Self::pic_num(r, current, sps) == number
                            });
                            if before == self.references.len() {
                                return Err(Fault::Damaged);
                            }
                        }
                        Mmco::ForgetLong(number) => {
                            self.forget(|r| r.long_term == Some(number));
                        }
                        Mmco::MakeLong { before, index } => {
                            if self.max_long_term.is_none_or(|max| index > max) {
                                return Err(Fault::Damaged);
                            }
                            let number = now - i64::from(before);
                            let at = self
                                .references
                                .iter()
                                .position(|r| {
                                    r.long_term.is_none()
                                        && Self::pic_num(r, current, sps) == number
                                })
                                .ok_or(Fault::Damaged)?;
                            let mut moved = self.references.remove(at);
                            self.forget(|r| r.long_term == Some(index));
                            moved.long_term = Some(index);
                            self.references.push(moved);
                        }
                        Mmco::LimitLong(limit) => {
                            self.max_long_term = limit.checked_sub(1);
                            self.forget(|r| r.long_term.is_some_and(|index| index >= limit));
                        }
                        Mmco::CurrentLong(index) => {
                            if self.max_long_term.is_none_or(|max| index > max) {
                                return Err(Fault::Damaged);
                            }
                            self.forget(|r| r.long_term == Some(index));
                            kept.long_term = Some(index);
                        }
                    }
                }
                if self.references.len() >= room {
                    return Err(Fault::Damaged);
                }
            }
        }
        self.references.push(kept);
        self.previous_reference_frame_num = current.frame_num;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: Sps = Sps {
        id: 0,
        profile_idc: 66,
        level_idc: 40,
        log2_max_frame_num: 4,
        poc_type: 2,
        log2_max_poc_lsb: 0,
        max_num_ref_frames: 3,
        gaps_allowed: false,
        width_in_mbs: 4,
        height_in_mbs: 4,
        direct_8x8_inference: true,
        crop: [0; 4],
    };

    fn header(frame_num: u32, reorder: &[Reorder], marking: Marking) -> SliceHeader {
        SliceHeader {
            first_mb: 0,
            predicted: true,
            pps_id: 0,
            frame_num,
            poc_lsb: 0,
            delta_poc_bottom: 0,
            num_ref_idx_l0: 3,
            reorder: reorder.to_vec(),
            marking,
            cabac_init_idc: 0,
            qp_delta: 0,
            deblocking_idc: 0,
            alpha_offset_div2: 0,
            beta_offset_div2: 0,
            data_bit_offset: 0,
        }
    }

    /// Decodes a picture and returns the frame numbers of its list.
    fn picture(dpb: &mut Dpb, header: &SliceHeader, idr: bool) -> Result<Vec<u32>, Fault> {
        let current = dpb.begin(&SPS, header, idr, 1)?;
        let surface = dpb.free_surface(5).expect("a surface");
        let list = if idr {
            Vec::new()
        } else {
            dpb.list0(&SPS, &current, header)?
        };
        dpb.finish(&SPS, &current, &header.marking, surface)?;
        Ok(list.iter().flatten().map(|r| r.frame_num).collect())
    }

    fn plain(dpb: &mut Dpb, frame_num: u32) -> Vec<u32> {
        picture(dpb, &header(frame_num, &[], Marking::SlidingWindow), false).unwrap()
    }

    fn start() -> Dpb {
        let mut dpb = Dpb::default();
        let idr = header(0, &[], Marking::Idr { long_term: false });
        picture(&mut dpb, &idr, true).unwrap();
        dpb
    }

    #[test]
    fn the_window_slides_and_frame_numbers_wrap() {
        let mut dpb = start();
        assert_eq!(plain(&mut dpb, 1), [0]);
        assert_eq!(plain(&mut dpb, 2), [1, 0]);
        assert_eq!(plain(&mut dpb, 3), [2, 1, 0]);
        assert_eq!(plain(&mut dpb, 4), [3, 2, 1]);
        for number in 5..16 {
            plain(&mut dpb, number);
        }
        assert_eq!(plain(&mut dpb, 0), [15, 14, 13]);
        assert_eq!(plain(&mut dpb, 1), [0, 15, 14]);
    }

    #[test]
    fn a_slice_may_reorder_its_list() {
        let mut dpb = start();
        for number in 1..4 {
            plain(&mut dpb, number);
        }
        // From 4: two back to 2, then one further to 1.
        let changes = [Reorder::Short(-2), Reorder::Short(-1)];
        let changed = header(4, &changes, Marking::SlidingWindow);
        assert_eq!(picture(&mut dpb, &changed, false).unwrap(), [2, 1, 3]);

        let missing = header(5, &[Reorder::Short(-9)], Marking::SlidingWindow);
        assert_eq!(picture(&mut dpb, &missing, false), Err(Fault::Damaged));
    }

    #[test]
    fn pictures_kept_for_the_long_term_stay_at_the_end() {
        let mut dpb = start();
        plain(&mut dpb, 1);
        // Keep picture 0, two back from 2, and allow indices 0 and 1.
        let keep = header(
            2,
            &[],
            Marking::Adaptive(vec![
                Mmco::LimitLong(2),
                Mmco::MakeLong {
                    before: 2,
                    index: 1,
                },
            ]),
        );
        picture(&mut dpb, &keep, false).unwrap();
        for number in 3..8 {
            assert_eq!(plain(&mut dpb, number).last(), Some(&0));
        }
        let first = header(8, &[Reorder::Long(1)], Marking::SlidingWindow);
        assert_eq!(picture(&mut dpb, &first, false).unwrap(), [0, 7, 6]);

        let drop = header(9, &[], Marking::Adaptive(vec![Mmco::ForgetLong(1)]));
        picture(&mut dpb, &drop, false).unwrap();
        assert!(dpb.references().iter().all(|r| r.long_term.is_none()));
    }

    #[test]
    fn a_missing_picture_and_a_missing_start_are_damage() {
        let mut dpb = Dpb::default();
        let delta = header(1, &[], Marking::SlidingWindow);
        assert_eq!(picture(&mut dpb, &delta, false), Err(Fault::Damaged));
        let mut dpb = start();
        let skipped = header(2, &[], Marking::SlidingWindow);
        assert_eq!(picture(&mut dpb, &skipped, false), Err(Fault::Damaged));
    }
}
