//! Reassembles H.264 (RFC 6184: single NAL, STAP-A, FU-A) and H.265 (RFC 7798:
//! single NAL, AP, FU) payloads into access units.
//!
//! Only complete, undamaged access units come out. After any loss the stream is
//! unusable until the next keyframe, so frames are withheld until then and
//! [`Depacketizer::needs_keyframe`] reports it.

use crate::VideoCodec;
use crate::wire::rd_be16;

/// Upper bound on a reassembled access unit.
const MAX_ACCESS_UNIT: usize = 16 << 20;
const START_CODE: [u8; 4] = [0, 0, 0, 1];

const VPS: u8 = 1;
const SPS: u8 = 2;
const PPS: u8 = 4;

/// A complete encoded video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    /// Annex B byte stream with 4-byte start codes.
    pub data: Vec<u8>,
    pub rtp_timestamp: u32,
    /// Contains an IDR (H.264) or IRAP (H.265) slice.
    pub keyframe: bool,
    pub codec: VideoCodec,
}

/// The access unit being assembled.
#[derive(Debug, Clone, Default)]
struct Assembly {
    data: Vec<u8>,
    timestamp: u32,
    damaged: bool,
    /// The packet before the first one was seen, so nothing can be missing.
    contiguous_start: bool,
    /// NAL type of the fragmented unit still open.
    fragment: Option<u8>,
    keyframe: bool,
    parameter_sets: u8,
}

impl Assembly {
    /// Appends a start code and `nal`, which may be just the header of a unit
    /// about to be reassembled from fragments.
    fn push_nal(&mut self, codec: VideoCodec, nal: &[u8]) {
        let flag = match codec {
            VideoCodec::H264 => match nal[0] & 0x1F {
                5 => {
                    self.keyframe = true;
                    0
                }
                7 => SPS,
                8 => PPS,
                _ => 0,
            },
            VideoCodec::H265 => match (nal[0] >> 1) & 0x3F {
                16..=23 => {
                    self.keyframe = true;
                    0
                }
                32 => VPS,
                33 => SPS,
                34 => PPS,
                _ => 0,
            },
        };
        self.parameter_sets |= flag;
        self.data.extend_from_slice(&START_CODE);
        self.data.extend_from_slice(nal);
    }

    /// Adds one payload. `None` means it is malformed or out of place.
    fn append(&mut self, codec: VideoCodec, payload: &[u8]) -> Option<()> {
        match codec {
            VideoCodec::H264 => self.append_h264(payload)?,
            VideoCodec::H265 => self.append_h265(payload)?,
        }
        (self.data.len() <= MAX_ACCESS_UNIT).then_some(())
    }

    fn append_h264(&mut self, payload: &[u8]) -> Option<()> {
        const CODEC: VideoCodec = VideoCodec::H264;
        let indicator = *payload.first()?;
        match indicator & 0x1F {
            1..=23 => {
                self.expect_no_fragment()?;
                self.push_nal(CODEC, payload);
            }
            24 => {
                self.expect_no_fragment()?;
                self.append_aggregate(CODEC, &payload[1..])?;
            }
            28 => {
                let (&header, data) = payload.get(1..)?.split_first()?;
                let nal_type = header & 0x1F;
                if !(1..=23).contains(&nal_type) {
                    return None;
                }
                if header & 0x80 != 0 {
                    self.expect_no_fragment()?;
                    self.push_nal(CODEC, &[(indicator & 0xE0) | nal_type]);
                    self.fragment = Some(nal_type);
                } else if self.fragment != Some(nal_type) {
                    return None;
                }
                self.data.extend_from_slice(data);
                if header & 0x40 != 0 {
                    self.fragment = None;
                }
            }
            // Unspecified types must be ignored.
            0 | 30 | 31 => {}
            // STAP-B, MTAP and FU-B belong to the interleaved mode.
            _ => return None,
        }
        Some(())
    }

    fn append_h265(&mut self, payload: &[u8]) -> Option<()> {
        const CODEC: VideoCodec = VideoCodec::H265;
        if payload.len() < 2 {
            return None;
        }
        match (payload[0] >> 1) & 0x3F {
            0..=47 => {
                self.expect_no_fragment()?;
                self.push_nal(CODEC, payload);
            }
            48 => {
                self.expect_no_fragment()?;
                self.append_aggregate(CODEC, &payload[2..])?;
            }
            49 => {
                let (&header, data) = payload[2..].split_first()?;
                let nal_type = header & 0x3F;
                if nal_type >= 48 {
                    return None;
                }
                if header & 0x80 != 0 {
                    self.expect_no_fragment()?;
                    let nal_header = [(payload[0] & 0x81) | (nal_type << 1), payload[1]];
                    self.push_nal(CODEC, &nal_header);
                    self.fragment = Some(nal_type);
                } else if self.fragment != Some(nal_type) {
                    return None;
                }
                self.data.extend_from_slice(data);
                if header & 0x40 != 0 {
                    self.fragment = None;
                }
            }
            50 => return None, // PACI
            _ => {}
        }
        Some(())
    }

    fn append_aggregate(&mut self, codec: VideoCodec, mut rest: &[u8]) -> Option<()> {
        if rest.is_empty() {
            return None;
        }
        while !rest.is_empty() {
            let len = usize::from(rd_be16(rest.get(..2)?));
            let nal = rest.get(2..2 + len)?;
            let valid = match codec {
                VideoCodec::H264 => nal.first().is_some_and(|b| (1..=23).contains(&(b & 0x1F))),
                VideoCodec::H265 => nal.len() >= 2 && (nal[0] >> 1) & 0x3F < 48,
            };
            if !valid {
                return None;
            }
            self.push_nal(codec, nal);
            rest = &rest[2 + len..];
        }
        Some(())
    }

    fn expect_no_fragment(&self) -> Option<()> {
        self.fragment.is_none().then_some(())
    }
}

/// Whether a payload is necessarily the first one of its access unit: it opens
/// with a delimiter or parameter set, or with the first slice of a picture.
fn starts_access_unit(codec: VideoCodec, payload: &[u8]) -> bool {
    // The NAL type and what follows its header in the first unit carried.
    let first = match codec {
        VideoCodec::H264 => payload.first().and_then(|&b| match b & 0x1F {
            24 => {
                let nal = payload.get(3..)?;
                Some((nal.first()? & 0x1F, &nal[1..]))
            }
            28 => {
                let &header = payload.get(1)?;
                (header & 0x80 != 0).then(|| (header & 0x1F, &payload[2..]))
            }
            t => Some((t, &payload[1..])),
        }),
        VideoCodec::H265 => payload
            .get(..2)
            .and_then(|_| match (payload[0] >> 1) & 0x3F {
                48 => {
                    let nal = payload.get(4..)?;
                    Some(((nal.first()? >> 1) & 0x3F, nal.get(2..)?))
                }
                49 => {
                    let &header = payload.get(2)?;
                    (header & 0x80 != 0).then(|| (header & 0x3F, &payload[3..]))
                }
                t => Some((t, &payload[2..])),
            }),
    };
    let Some((nal_type, body)) = first else {
        return false;
    };
    // first_mb_in_slice == 0 / first_slice_segment_in_pic_flag: both show up as
    // the top bit of the slice header.
    let first_slice = body.first().is_some_and(|b| b & 0x80 != 0);
    match codec {
        VideoCodec::H264 => match nal_type {
            7 | 9 => true,
            1 | 5 => first_slice,
            _ => false,
        },
        VideoCodec::H265 => match nal_type {
            32 | 33 | 35 => true,
            0..=31 => first_slice,
            _ => false,
        },
    }
}

/// Turns RTP payloads, fed in sequence order, into access units.
#[derive(Debug, Clone)]
pub struct Depacketizer {
    codec: VideoCodec,
    assembly: Assembly,
    assembling: bool,
    last_seq: Option<u16>,
    /// No loss since the last payload, so the next new unit starts intact.
    boundary_known: bool,
    waiting_keyframe: bool,
    seen_parameter_sets: bool,
}

impl Depacketizer {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            assembly: Assembly::default(),
            assembling: false,
            last_seq: None,
            boundary_known: false,
            waiting_keyframe: true,
            seen_parameter_sets: false,
        }
    }

    /// True until a keyframe has been produced, and again after any loss.
    pub fn needs_keyframe(&self) -> bool {
        self.waiting_keyframe
    }

    /// Withholds frames until the next keyframe, for example after the decoder
    /// reported an error.
    pub fn request_keyframe(&mut self) {
        self.waiting_keyframe = true;
    }

    /// Records that packets were lost after the last one pushed.
    pub fn notify_loss(&mut self) {
        self.last_seq = None;
        self.boundary_known = false;
        self.waiting_keyframe = true;
        if self.assembling {
            self.assembly.damaged = true;
        }
    }

    /// An access unit has been started but its last packet is still missing.
    pub fn is_assembling(&self) -> bool {
        self.assembling
    }

    /// The unit being assembled would end the wait for a keyframe.
    pub(super) fn may_complete_keyframe(&self) -> bool {
        let a = &self.assembly;
        self.assembling
            && !a.damaged
            && (a.parameter_sets & (VPS | SPS) != 0
                || (a.keyframe && a.contiguous_start && self.seen_parameter_sets))
    }

    /// Feeds one media packet (RTX already unwrapped). Sequence gaps are taken
    /// as loss; duplicate and older packets are ignored.
    pub fn push(
        &mut self,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
    ) -> Option<AccessUnit> {
        if let Some(last) = self.last_seq {
            let delta = seq.wrapping_sub(last) as i16;
            if delta <= 0 {
                return None;
            }
            if delta != 1 {
                self.notify_loss();
            }
        }
        self.last_seq = Some(seq);
        if payload.is_empty() {
            return None; // padding only
        }

        if self.assembling && self.assembly.timestamp != timestamp {
            // Its marker packet never came: the sender cut the frame short.
            self.assembling = false;
            self.waiting_keyframe = true;
        }
        if !self.assembling {
            self.assembling = true;
            let a = &mut self.assembly;
            a.data.clear();
            a.timestamp = timestamp;
            a.contiguous_start = self.boundary_known;
            a.damaged = !self.boundary_known && !starts_access_unit(self.codec, payload);
            a.fragment = None;
            a.keyframe = false;
            a.parameter_sets = 0;
        }
        self.boundary_known = true;
        if !self.assembly.damaged && self.assembly.append(self.codec, payload).is_none() {
            self.assembly.damaged = true;
        }
        if marker { self.finish() } else { None }
    }

    fn finish(&mut self) -> Option<AccessUnit> {
        self.assembling = false;
        let a = &mut self.assembly;
        if a.damaged || a.fragment.is_some() {
            self.waiting_keyframe = true;
            return None;
        }
        if a.data.is_empty() {
            return None;
        }
        let needed = match self.codec {
            VideoCodec::H264 => SPS | PPS,
            VideoCodec::H265 => VPS | SPS | PPS,
        };
        let complete_sets = a.parameter_sets & needed == needed;
        if self.waiting_keyframe {
            // Parameter sets are needed to start decoding. A sender that only
            // sends them once can still recover, but not across the very loss
            // that may have swallowed new ones.
            let decodable = complete_sets || (self.seen_parameter_sets && a.contiguous_start);
            if !(a.keyframe && decodable) {
                return None;
            }
            self.waiting_keyframe = false;
        }
        self.seen_parameter_sets |= complete_sets;
        let size = a.data.len();
        Some(AccessUnit {
            data: std::mem::replace(&mut a.data, Vec::with_capacity(size)),
            rtp_timestamp: a.timestamp,
            keyframe: a.keyframe,
            codec: self.codec,
        })
    }
}
