//! HEVC Main for VideoToolbox and Media Foundation. Track references here
//! because a native decoder can conceal a lost picture without telling us.
use crate::ffi::system::{self, Session};
use crate::h265::{Nal, Pps, SliceHeader, Sps, dpb::Dpb};
use crate::hardware::{Error, Frame};
use goshview_media::Codec;

pub(crate) fn available() -> bool {
    system::available(Codec::H265)
}

#[derive(Default)]
pub(crate) struct Decoder {
    pub frame: Frame,
    session: Option<Session>,
    sets: [Vec<u8>; 3],
    dpb: Dpb,
    sample: Vec<u8>,
}

impl Decoder {
    pub(crate) fn new() -> Option<Self> {
        available().then(Self::default)
    }

    pub(crate) fn reset(&mut self) {
        self.session = None;
        self.dpb = Dpb::default();
    }

    pub(crate) fn decode(&mut self, data: &[u8]) -> Result<bool, Error> {
        self.sample.clear();
        let mut first = None;
        for unit in crate::h264::nal_units(data) {
            let nal = Nal::parse(unit).ok_or(Error::Damaged)?;
            if nal.layer != 0 {
                continue;
            }
            match nal.kind {
                32..=34 => {
                    let idx = usize::from(nal.kind - 32);
                    if self.sets[idx] != unit {
                        self.reset();
                        self.sets[idx] = unit.to_vec();
                    }
                }
                _ if nal.is_slice() => {
                    first.get_or_insert((unit, nal));
                    let length = u32::try_from(unit.len()).map_err(|_| Error::Damaged)?;
                    self.sample.extend_from_slice(&length.to_be_bytes());
                    self.sample.extend_from_slice(unit);
                }
                _ => {}
            }
        }
        let Some((unit, nal)) = first else {
            return Ok(false);
        };
        let [vps, sps, pps] = self.sets.each_ref().map(Vec::as_slice);
        if vps.is_empty() || sps.is_empty() || pps.is_empty() {
            return Err(Error::Damaged);
        }
        let syntax = |fault| match fault {
            crate::h264::Fault::Damaged => Error::Damaged,
            crate::h264::Fault::Unsupported(reason) => Error::Unable(reason),
        };
        let sequence = Sps::parse(&sps[2..]).map_err(syntax)?;
        let picture = Pps::parse(&pps[2..]).map_err(syntax)?;
        if picture.sps_id != sequence.id
            || SliceHeader::pps_id(unit, nal).map_err(syntax)? != picture.id
        {
            return Err(Error::Unable("multiple HEVC parameter sets"));
        }
        let header = SliceHeader::parse(unit, nal, &sequence, &picture, None).map_err(syntax)?;
        let Some(current) = self.dpb.begin(&sequence, nal, &header).map_err(syntax)? else {
            return Ok(false);
        };
        let session = match &mut self.session {
            Some(session) => session,
            None if !nal.is_irap() => return Err(Error::Damaged),
            None => self.session.insert(
                Session::new(Codec::H265, &[vps, sps, pps])
                    .ok_or(Error::Unable("hardware HEVC decoder would not start"))?,
            ),
        };
        let result = session.decode(&self.sample, &mut self.frame).map_err(|_| {
            if nal.is_irap() {
                Error::Unable("hardware refused HEVC keyframe")
            } else {
                Error::Damaged
            }
        })?;
        self.dpb.finish(nal, &current, 0);
        Ok(result)
    }
}
