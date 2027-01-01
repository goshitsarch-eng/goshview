//! VideoToolbox may conceal missing reference pictures instead of reporting
//! them. Check frame_num for the progressive streams we understand, leaving
//! other streams to the system decoder.

use super::{Bits, Fault, NAL_IDR, Sps};

#[derive(Default)]
pub(crate) struct Continuity {
    previous: Option<u32>,
}

impl Continuity {
    /// Only the first slice of each picture advances the reference number.
    pub(crate) fn check(
        &mut self,
        slice: &[u8],
        sequences: &[Vec<u8>],
        pictures: &[Vec<u8>],
    ) -> Result<(), Fault> {
        let Some((number, sps)) = frame_number(slice, sequences, pictures) else {
            self.previous = None;
            return Ok(());
        };
        if slice[0] & 0x1f != NAL_IDR
            && !sps.gaps_allowed
            && let Some(previous) = self.previous
            && number != previous
            && number != (previous + 1) % (1 << sps.log2_max_frame_num)
        {
            return Err(Fault::Damaged);
        }
        if slice[0] & 0x60 != 0 {
            self.previous = Some(number);
        }
        Ok(())
    }
}

fn frame_number(slice: &[u8], sequences: &[Vec<u8>], pictures: &[Vec<u8>]) -> Option<(u32, Sps)> {
    let mut bits = Bits::new(slice.get(1..)?);
    bits.ue().ok()?; // first_mb_in_slice
    bits.at_most(9).ok()?; // slice_type
    let pps = bits.at_most(255).ok()?;
    let id = pictures.iter().find_map(|unit| {
        let mut bits = Bits::new(unit.get(1..)?);
        (bits.ue().ok()? == pps)
            .then(|| bits.at_most(31).ok())
            .flatten()
    })?;
    let sps = sequences.iter().find_map(|unit| {
        let sps = Sps::parse(unit.get(1..)?).ok()?;
        (sps.id == id).then_some(sps)
    })?;
    Some((bits.bits(sps.log2_max_frame_num).ok()?, sps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::{NAL_PPS, NAL_SLICE, NAL_SPS, nal_units};

    #[test]
    fn system_decoder_reports_a_lost_reference_and_resumes_at_idr() {
        let mut rest = include_bytes!("../../tests/data/pictures.units").as_slice();
        let mut units = Vec::new();
        while let Some((len, data)) = rest.split_first_chunk::<4>() {
            let (unit, next) = data.split_at(u32::from_be_bytes(*len) as usize);
            units.push(unit);
            rest = next;
        }
        let sets = |kind| {
            nal_units(units[0])
                .filter(|u| u[0] & 31 == kind)
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>()
        };
        let sequences = sets(NAL_SPS);
        let pictures = sets(NAL_PPS);
        let slice = |i: usize| {
            nal_units(units[i])
                .find(|u| matches!(u[0] & 31, NAL_SLICE | NAL_IDR))
                .unwrap()
        };
        let mut tracker = Continuity::default();
        for i in 0..units.len() {
            tracker.check(slice(i), &sequences, &pictures).unwrap();
        }
        tracker.check(slice(0), &sequences, &pictures).unwrap();
        assert_eq!(
            tracker.check(slice(2), &sequences, &pictures),
            Err(Fault::Damaged)
        );
        tracker.check(slice(4), &sequences, &pictures).unwrap();
    }
}
