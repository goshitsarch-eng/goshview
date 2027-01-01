//! Native GPU decoding through VideoToolbox or Media Foundation. It
//! keeps the reference pictures itself, so all there is to do is hand it the
//! parameter sets and the slices, the slices behind lengths in place of Annex
//! B's start codes.

use crate::ffi::system::Session;
use crate::h264;
use goshview_media::Codec;
pub(crate) fn available() -> bool {
    crate::ffi::system::available(Codec::H264)
}

pub(crate) use crate::ffi::system::Frame;

pub(crate) enum Error {
    /// The stream is damaged; decoding can go on from a keyframe.
    Damaged,
    /// This stream is not for this decoder.
    Unable(&'static str),
}

#[derive(Default)]
pub(crate) struct Decoder {
    pub frame: Frame,
    /// Made at a keyframe, and again when the parameter sets change.
    session: Option<Session>,
    continuity: h264::continuity::Continuity,
    sequence_sets: Vec<Vec<u8>>,
    picture_sets: Vec<Vec<u8>>,
    /// The access unit as VideoToolbox takes it.
    sample: Vec<u8>,
}

impl Decoder {
    pub(crate) fn new() -> Option<Self> {
        available().then(Self::default)
    }

    /// Forgets the stream so far, to start again at a keyframe.
    pub(crate) fn reset(&mut self) {
        self.session = None;
        self.continuity = Default::default();
    }

    /// Takes the next access unit. `true` means `frame` holds its picture.
    pub(crate) fn decode(&mut self, access_unit: &[u8]) -> Result<bool, Error> {
        let (mut sequence_sets, mut picture_sets) = (Vec::new(), Vec::new());
        let mut keyframe = false;
        let mut first = None;
        self.sample.clear();
        for unit in h264::nal_units(access_unit) {
            match unit[0] & 0x1f {
                h264::NAL_SPS => sequence_sets.push(unit.to_vec()),
                h264::NAL_PPS => picture_sets.push(unit.to_vec()),
                kind @ (h264::NAL_SLICE | h264::NAL_IDR) => {
                    first.get_or_insert(unit);
                    keyframe |= kind == h264::NAL_IDR;
                    let length = u32::try_from(unit.len()).map_err(|_| Error::Damaged)?;
                    self.sample.extend_from_slice(&length.to_be_bytes());
                    self.sample.extend_from_slice(unit);
                }
                // Data partitioning.
                2..=4 => return Err(Error::Unable("partitioned slices")),
                _ => {}
            }
        }
        for (new, kept) in [
            (sequence_sets, &mut self.sequence_sets),
            (picture_sets, &mut self.picture_sets),
        ] {
            if !new.is_empty() && new != *kept {
                *kept = new;
                self.session = None;
            }
        }
        let Some(first) = first else {
            return Ok(false);
        };
        if self
            .continuity
            .check(first, &self.sequence_sets, &self.picture_sets)
            .is_err()
        {
            self.reset();
            return Err(Error::Damaged);
        }

        let session = match &mut self.session {
            Some(session) => session,
            // A new session knows no earlier pictures.
            None if !keyframe || self.sequence_sets.is_empty() || self.picture_sets.is_empty() => {
                return Err(Error::Damaged);
            }
            None => {
                let sets: Vec<&[u8]> = self
                    .sequence_sets
                    .iter()
                    .chain(&self.picture_sets)
                    .map(Vec::as_slice)
                    .collect();
                let new = Session::new(Codec::H264, &sets)
                    .ok_or(Error::Unable("hardware decoder would not start"))?;
                self.session.insert(new)
            }
        };
        let decoded = session.decode(&self.sample, &mut self.frame);
        decoded.map_err(|_status| {
            self.reset();
            if keyframe {
                Error::Unable("hardware refused the keyframe")
            } else {
                Error::Damaged
            }
        })
    }
}
