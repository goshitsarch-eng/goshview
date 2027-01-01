//! H.264 decoding on the GPU with VA-API, which takes slices one at a time and
//! leaves the stream's bookkeeping to its caller.

use crate::ffi::va::{self, Display, Failed, PictureParameters, Session, SliceParameters};
use crate::h264::dpb::{Current, Dpb, Reference};
use crate::h264::{self, Fault, Pps, SliceHeader, Sps};

/// Where the members of `seq_fields` start.
pub(crate) mod sequence_bits {
    /// `chroma_format_idc` of 1, in bits 0 and 1.
    pub const CHROMA_420: u32 = 1;
    pub const GAPS_ALLOWED: u32 = 3;
    pub const FRAMES_ONLY: u32 = 4;
    pub const DIRECT_8X8: u32 = 6;
    pub const MIN_BIPRED_8X8: u32 = 7;
    pub const FRAME_NUM_BITS: u32 = 8;
    pub const POC_TYPE: u32 = 12;
    pub const POC_LSB_BITS: u32 = 14;
}

/// Where the members of `pic_fields` start.
pub(crate) mod picture_bits {
    pub const CABAC: u32 = 0;
    pub const WEIGHTED_PRED: u32 = 1;
    pub const WEIGHTED_BIPRED: u32 = 2;
    pub const TRANSFORM_8X8: u32 = 4;
    pub const CONSTRAINED_INTRA: u32 = 6;
    pub const BOTTOM_FIELD_POC: u32 = 7;
    pub const DEBLOCKING_CONTROL: u32 = 8;
    pub const REDUNDANT_COUNT: u32 = 9;
    pub const REFERENCE: u32 = 10;
}

/// Why the GPU could not decode something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// The stream is damaged; decoding can go on from a keyframe.
    Damaged,
    /// This stream, or this GPU, is not for this decoder.
    Unable(&'static str),
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Damaged => Self::Damaged,
            Fault::Unsupported(what) => Self::Unable(what),
        }
    }
}

impl From<Failed> for Error {
    fn from(failed: Failed) -> Self {
        Self::Unable(failed.0)
    }
}

/// The VA session and what it was made for.
struct Stream {
    session: Session,
    profile_idc: u8,
    width_in_mbs: u32,
    height_in_mbs: u32,
    surfaces: usize,
}

/// The planes of the last picture, NV12 with no padding.
#[derive(Debug, Default)]
pub(crate) struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

pub(crate) struct Decoder {
    display: Display,
    stream: Option<Stream>,
    sequences: Vec<Option<Sps>>,
    pictures: Vec<Option<Pps>>,
    dpb: Dpb,
    pub(crate) frame: Frame,
}

pub(crate) fn available() -> bool {
    Display::open().is_some_and(|display| {
        display.decodes(va::PROFILE_H264_CONSTRAINED_BASELINE)
            || display.decodes(va::PROFILE_H264_HIGH)
    })
}

impl Decoder {
    /// `None` without a GPU and driver that decode H.264.
    pub(crate) fn new() -> Option<Self> {
        Some(Self {
            display: Display::open()?,
            stream: None,
            sequences: vec![None; 32],
            pictures: vec![None; 256],
            dpb: Dpb::default(),
            frame: Frame::default(),
        })
    }

    /// Forgets the stream so far, to start again at a keyframe.
    pub(crate) fn reset(&mut self) {
        self.dpb = Dpb::default();
    }

    /// Takes the next access unit. `true` means `frame` holds its picture.
    pub(crate) fn decode(&mut self, access_unit: &[u8]) -> Result<bool, Error> {
        let mut slices: Vec<(&[u8], SliceHeader)> = Vec::new();
        for unit in h264::nal_units(access_unit) {
            let kind = unit[0] & 0x1f;
            match kind {
                h264::NAL_SPS => {
                    let sps = Sps::parse(&unit[1..])?;
                    let slot = sps.id as usize;
                    self.sequences[slot] = Some(sps);
                }
                h264::NAL_PPS => {
                    let pps = Pps::parse(&unit[1..])?;
                    let slot = pps.id as usize;
                    self.pictures[slot] = Some(pps);
                }
                h264::NAL_SLICE | h264::NAL_IDR => {
                    let header = SliceHeader::parse(unit, |id| {
                        let pps = self.pictures.get(id as usize)?.as_ref()?;
                        let sps = self.sequences.get(pps.sps_id as usize)?.as_ref()?;
                        Some((pps, sps))
                    })?;
                    slices.push((unit, header));
                }
                // Data partitioning.
                2..=4 => return Err(Error::Unable("partitioned slices")),
                _ => {}
            }
        }
        let Some((first_unit, first)) = slices.first() else {
            return Ok(false);
        };
        let (idr, ref_idc) = (
            first_unit[0] & 0x1f == h264::NAL_IDR,
            first_unit[0] >> 5 & 3,
        );
        let pps = self.pictures[first.pps_id as usize]
            .clone()
            .ok_or(Error::Damaged)?;
        let sps = self.sequences[pps.sps_id as usize]
            .clone()
            .ok_or(Error::Damaged)?;
        if slices[0].1.first_mb != 0 {
            return Err(Error::Damaged);
        }

        self.prepare(&sps, idr)?;
        let current = self.dpb.begin(&sps, &slices[0].1, idr, ref_idc)?;
        let stream = self.stream.as_ref().ok_or(Error::Damaged)?;
        let target = self
            .dpb
            .free_surface(stream.surfaces)
            .ok_or(Error::Damaged)?;

        let parameters =
            picture_parameters(&stream.session, &self.dpb, &sps, &pps, &current, target);
        let mut prepared = Vec::with_capacity(slices.len());
        for (unit, header) in &slices {
            if header.pps_id != first.pps_id || header.frame_num != first.frame_num {
                return Err(Error::Damaged);
            }
            let list = self.dpb.list0(&sps, &current, header)?;
            prepared.push((
                slice_parameters(&stream.session, unit, header, &pps, &list)?,
                *unit,
            ));
        }
        self.display
            .decode(&stream.session, target, &parameters, &prepared)?;

        let (width, height) = sps.size();
        let (width, height) = (width as usize, height as usize);
        self.display.read(
            &stream.session,
            target,
            (sps.crop[0] as usize, sps.crop[2] as usize),
            (width, height),
            &mut self.frame.y,
            &mut self.frame.uv,
        )?;
        (self.frame.width, self.frame.height) = (width, height);

        self.dpb.finish(&sps, &current, &first.marking, target)?;
        Ok(true)
    }

    /// Makes the session fit the sequence, which may only change at an IDR
    /// picture.
    fn prepare(&mut self, sps: &Sps, idr: bool) -> Result<(), Error> {
        // The references, the picture being decoded and one to spare.
        let surfaces = sps.max_num_ref_frames.max(1) as usize + 2;
        let fits = self.stream.as_ref().is_some_and(|stream| {
            stream.profile_idc == sps.profile_idc
                && stream.width_in_mbs == sps.width_in_mbs
                && stream.height_in_mbs == sps.height_in_mbs
                && stream.surfaces == surfaces
        });
        if fits {
            return Ok(());
        }
        if !idr {
            return Err(Error::Damaged);
        }
        let profile = match sps.profile_idc {
            66 => va::PROFILE_H264_CONSTRAINED_BASELINE,
            77 => va::PROFILE_H264_MAIN,
            100 => va::PROFILE_H264_HIGH,
            _ => return Err(Error::Unable("the profile")),
        };
        if !self.display.decodes(profile) {
            return Err(Error::Unable("the profile"));
        }
        if let Some(old) = self.stream.take() {
            self.display.close(old.session);
        }
        self.dpb = Dpb::default();
        let session = self.display.session(
            profile,
            16 * sps.width_in_mbs,
            16 * sps.height_in_mbs,
            surfaces,
        )?;
        self.stream = Some(Stream {
            session,
            profile_idc: sps.profile_idc,
            width_in_mbs: sps.width_in_mbs,
            height_in_mbs: sps.height_in_mbs,
            surfaces,
        });
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.display.close(stream.session);
        }
    }
}

fn reference_picture(session: &Session, reference: &Reference) -> va::Picture {
    let (index, flags) = match reference.long_term {
        Some(index) => (index, va::PICTURE_LONG_TERM),
        None => (reference.frame_num, va::PICTURE_SHORT_TERM),
    };
    va::Picture::new(
        Display::surface(session, reference.surface),
        index,
        flags,
        reference.top_poc,
        reference.bottom_poc,
    )
}

fn picture_parameters(
    session: &Session,
    dpb: &Dpb,
    sps: &Sps,
    pps: &Pps,
    current: &Current,
    target: usize,
) -> PictureParameters {
    use picture_bits as picture;
    use sequence_bits as sequence;

    let mut parameters = PictureParameters {
        current: va::Picture::new(
            Display::surface(session, target),
            current.frame_num,
            0,
            current.top_poc,
            current.bottom_poc,
        ),
        references: [va::Picture::NONE; 16],
        width_in_mbs_minus1: (sps.width_in_mbs - 1) as u16,
        height_in_mbs_minus1: (sps.height_in_mbs - 1) as u16,
        num_ref_frames: sps.max_num_ref_frames as u8,
        pic_init_qp_minus26: pps.pic_init_qp_minus26 as i8,
        pic_init_qs_minus26: pps.pic_init_qs_minus26 as i8,
        chroma_qp_index_offset: pps.chroma_qp_index_offset as i8,
        second_chroma_qp_index_offset: pps.second_chroma_qp_index_offset as i8,
        frame_num: current.frame_num as u16,
        ..PictureParameters::default()
    };
    // An IDR picture leaves nothing from before it.
    if !current.idr {
        for (slot, reference) in parameters.references.iter_mut().zip(dpb.references()) {
            *slot = reference_picture(session, reference);
        }
    }
    parameters.sequence_fields = sequence::CHROMA_420
        | u32::from(sps.gaps_allowed) << sequence::GAPS_ALLOWED
        | 1 << sequence::FRAMES_ONLY
        | u32::from(sps.direct_8x8_inference) << sequence::DIRECT_8X8
        | u32::from(sps.level_idc >= 31) << sequence::MIN_BIPRED_8X8
        | (sps.log2_max_frame_num - 4) << sequence::FRAME_NUM_BITS
        | sps.poc_type << sequence::POC_TYPE
        | sps.log2_max_poc_lsb.saturating_sub(4) << sequence::POC_LSB_BITS;
    parameters.picture_fields = u32::from(pps.cabac) << picture::CABAC
        | u32::from(pps.weighted_pred) << picture::WEIGHTED_PRED
        | pps.weighted_bipred_idc << picture::WEIGHTED_BIPRED
        | u32::from(pps.transform_8x8) << picture::TRANSFORM_8X8
        | u32::from(pps.constrained_intra_pred) << picture::CONSTRAINED_INTRA
        | u32::from(pps.bottom_field_pic_order) << picture::BOTTOM_FIELD_POC
        | u32::from(pps.deblocking_filter_control) << picture::DEBLOCKING_CONTROL
        | u32::from(pps.redundant_pic_cnt) << picture::REDUNDANT_COUNT
        | u32::from(current.reference) << picture::REFERENCE;
    parameters
}

fn slice_parameters(
    session: &Session,
    unit: &[u8],
    header: &SliceHeader,
    pps: &Pps,
    list: &[Option<Reference>],
) -> Result<SliceParameters, Error> {
    let mut parameters = SliceParameters {
        data_size: u32::try_from(unit.len()).map_err(|_| Error::Damaged)?,
        data_bit_offset: u16::try_from(header.data_bit_offset).map_err(|_| Error::Damaged)?,
        first_mb: u16::try_from(header.first_mb).map_err(|_| Error::Unable("a huge picture"))?,
        slice_type: if header.predicted { 0 } else { 2 },
        num_ref_idx_l0_minus1: header.num_ref_idx_l0.saturating_sub(1) as u8,
        num_ref_idx_l1_minus1: (pps.num_ref_idx_l1_default - 1) as u8,
        cabac_init_idc: header.cabac_init_idc as u8,
        qp_delta: header.qp_delta as i8,
        deblocking_idc: header.deblocking_idc as u8,
        alpha_offset_div2: header.alpha_offset_div2 as i8,
        beta_offset_div2: header.beta_offset_div2 as i8,
        list0: [va::Picture::NONE; 32],
        list1: [va::Picture::NONE; 32],
        ..SliceParameters::default()
    };
    for (slot, entry) in parameters.list0.iter_mut().zip(list) {
        if let Some(reference) = entry {
            *slot = reference_picture(session, reference);
        }
    }
    Ok(parameters)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Instant;

    use goshview_media::{Codec, EncoderConfig, Frame, PixelFormat, Pixels, VideoEncoder};

    use super::*;
    use crate::h264::Marking;

    /// Streams with several references, some long-term, and several slices to
    /// a picture still give OpenH264's very pictures.
    #[test]
    fn demanding_streams_are_identical() {
        let Some(mut gpu) = Decoder::new() else {
            assert!(
                std::env::var_os("GOSHVIEW_REQUIRE_VAAPI").is_none(),
                "no VA-API"
            );
            eprintln!("skipping: VA-API cannot decode H.264 here");
            return;
        };
        crate::ffi::openh264::demanding::ENCODERS.set(true);
        let (width, height) = (640u32, 368u32);
        let config = EncoderConfig {
            codec: Codec::H264,
            width,
            height,
            fps: 30,
            bitrate_bps: 4_000_000,
            h264_profile_idc: 66,
            h264_profile_iop: 0xe0,
            hdr: false,
        };
        let mut encoder =
            crate::Encoder::with_backends(config, &[crate::Backend::OpenH264]).unwrap();
        let mut software = crate::decode::Decoder::software().unwrap();
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let mut seen = BTreeSet::new();
        let (mut sequences, mut pictures) = (vec![None; 32], vec![None; 256]);
        for n in 0..240u32 {
            for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i as u32 % width, i as u32 / width);
                // Scenes that come back, so that old pictures are worth keeping.
                let scene = n / 16 % 3;
                let value = ((x + n * 5) / 40 + y / 40 * (scene + 1)) as u8;
                pixel.copy_from_slice(&[
                    value.wrapping_mul(53),
                    value.wrapping_mul(97),
                    scene as u8 * 90,
                    0,
                ]);
            }
            let frame = Frame {
                width,
                height,
                pixels: Pixels::Memory {
                    data: &pixels,
                    stride: width * 4,
                    format: PixelFormat::Xrgb8888,
                },
                captured: Instant::now(),
                y_invert: false,
                settle: false,
                cursor_shape: None,
            };
            let Some(encoded) = encoder.encode(&frame, n % 100 == 0).unwrap() else {
                continue;
            };
            let unit = encoded.data.to_vec();

            // What this unit asks of the decoder.
            let mut slices = 0;
            for nal in h264::nal_units(&unit) {
                match nal[0] & 0x1f {
                    h264::NAL_SPS => {
                        let sps = Sps::parse(&nal[1..]).unwrap();
                        if sps.max_num_ref_frames > 1 {
                            seen.insert("several reference frames");
                        }
                        let slot = sps.id as usize;
                        sequences[slot] = Some(sps);
                    }
                    h264::NAL_PPS => {
                        let pps = Pps::parse(&nal[1..]).unwrap();
                        let slot = pps.id as usize;
                        pictures[slot] = Some(pps);
                    }
                    h264::NAL_SLICE | h264::NAL_IDR => {
                        let header = SliceHeader::parse(nal, |id| {
                            let pps = pictures[id as usize].as_ref()?;
                            Some((pps, sequences[pps.sps_id as usize].as_ref()?))
                        })
                        .unwrap();
                        slices += 1;
                        if !header.reorder.is_empty() {
                            seen.insert("a reordered list");
                        }
                        if matches!(header.marking, Marking::Adaptive(_)) {
                            seen.insert("marking operations");
                        }
                        if nal[0] >> 5 == 0 {
                            seen.insert("pictures nothing builds on");
                        }
                    }
                    _ => {}
                }
            }
            if slices > 1 {
                seen.insert("several slices");
            }

            let expected = software.decode(&unit).unwrap().expect("no delay");
            assert_eq!(gpu.decode(&unit), Ok(true), "picture {n}");
            if gpu.dpb.references().iter().any(|r| r.long_term.is_some()) {
                seen.insert("long-term references");
            }
            let luma: Vec<u8> = expected.y_rows().flatten().copied().collect();
            assert!(gpu.frame.y == luma, "luma of picture {n}");
            let (mut u, mut v) = (Vec::new(), Vec::new());
            expected.chroma(&mut u, &mut v);
            let chroma: Vec<u8> = u.iter().zip(&v).flat_map(|(&u, &v)| [u, v]).collect();
            assert!(gpu.frame.uv == chroma, "chroma of picture {n}");
        }
        println!("the streams had: {seen:?}");
        for wanted in [
            "several reference frames",
            "several slices",
            "long-term references",
            "marking operations",
        ] {
            assert!(seen.contains(wanted), "nothing tested {wanted}");
        }
    }
}
