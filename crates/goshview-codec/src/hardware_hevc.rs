//! H.265 decoding on the GPU with VA-API. As for H.264, the driver takes
//! slices one at a time and leaves the stream's bookkeeping to its caller.
//! There is no decoder for H.265 in software here: what this one cannot do,
//! the viewer asks for as H.264.

use crate::ffi::va::hevc::{
    self, NO_REFERENCE, PictureParameters, SliceParameters, parsing_bits, picture_bits, slice_bits,
};
use crate::ffi::va::{Display, Session};
use crate::h264;
use crate::h265::dpb::{Current, Dpb, Role};
use crate::h265::{self, Nal, Pps, SLICE_I, SliceHeader, Sps};
use crate::hardware::{Error, Frame};

/// The VA session and what it was made for.
struct Stream {
    session: Session,
    width: u32,
    height: u32,
    surfaces: usize,
}

pub(crate) struct Decoder {
    display: Display,
    stream: Option<Stream>,
    sequences: Vec<Option<Sps>>,
    pictures: Vec<Option<Pps>>,
    dpb: Dpb,
    /// The picture order of the last picture shown since the last keyframe.
    shown: Option<i32>,
    pub(crate) frame: Frame,
    /// Whole streams are tested with pictures in any order, sorted afterwards.
    #[cfg(test)]
    any_order: bool,
    /// The kind and picture order of the picture decoded last.
    #[cfg(test)]
    last: (u8, i32),
}

/// Whether a GPU here decodes H.265.
pub(crate) fn available() -> bool {
    Display::open().is_some_and(|display| display.decodes(hevc::PROFILE_MAIN))
}

impl Decoder {
    /// `None` without a GPU and driver that decode H.265.
    pub(crate) fn new() -> Option<Self> {
        let display = Display::open()?;
        display.decodes(hevc::PROFILE_MAIN).then(|| Self {
            display,
            stream: None,
            sequences: vec![None; 16],
            pictures: vec![None; 64],
            dpb: Dpb::default(),
            shown: None,
            frame: Frame::default(),
            #[cfg(test)]
            any_order: false,
            #[cfg(test)]
            last: (0, 0),
        })
    }

    /// Forgets the stream so far, to start again at a keyframe.
    pub(crate) fn reset(&mut self) {
        self.dpb = Dpb::default();
        self.shown = None;
    }

    /// Takes the next access unit. `true` means `frame` holds its picture.
    pub(crate) fn decode(&mut self, access_unit: &[u8]) -> Result<bool, Error> {
        let mut slices: Vec<(&[u8], Nal)> = Vec::new();
        let mut ends = false;
        for unit in h264::nal_units(access_unit) {
            let Some(nal) = Nal::parse(unit) else {
                return Err(Error::Damaged);
            };
            // Other layers are other pictures, which nothing here shows.
            if nal.layer != 0 {
                continue;
            }
            match nal.kind {
                h265::NAL_SPS => {
                    let sps = Sps::parse(&unit[2..])?;
                    let slot = sps.id as usize;
                    self.sequences[slot] = Some(sps);
                }
                h265::NAL_PPS => {
                    let pps = Pps::parse(&unit[2..])?;
                    let slot = pps.id as usize;
                    self.pictures[slot] = Some(pps);
                }
                h265::NAL_END_OF_SEQUENCE => ends = true,
                _ if nal.is_slice() => slices.push((unit, nal)),
                _ => {}
            }
        }
        let shown = self.picture(&slices);
        if ends {
            // What follows starts afresh, as after a keyframe that says so.
            self.dpb.end_sequence();
        }
        shown
    }

    /// Decodes the picture `slices` make up. `true` means `frame` holds it.
    fn picture(&mut self, slices: &[(&[u8], Nal)]) -> Result<bool, Error> {
        let Some(&(first_unit, nal)) = slices.first() else {
            return Ok(false);
        };
        let pps_id = SliceHeader::pps_id(first_unit, nal)?;
        let pps = self.pictures[pps_id as usize]
            .clone()
            .ok_or(Error::Damaged)?;
        let sps = self.sequences[pps.sps_id as usize]
            .clone()
            .ok_or(Error::Damaged)?;

        let mut headers: Vec<SliceHeader> = Vec::with_capacity(slices.len());
        // Slices come in the order their blocks are coded.
        let mut place = None;
        for &(unit, slice_nal) in slices {
            let header = SliceHeader::parse(unit, slice_nal, &sps, &pps, headers.last())?;
            let next = pps.coded_place(&sps, header.address);
            if slice_nal != nal || header.pps_id != pps_id || next.is_none() || next <= place {
                return Err(Error::Damaged);
            }
            place = next;
            headers.push(header);
        }
        if !headers[0].first_in_picture {
            return Err(Error::Damaged);
        }

        self.prepare(&sps, nal.is_irap())?;
        let Some(current) = self.dpb.begin(&sps, nal, &headers[0])? else {
            return Ok(false);
        };
        // Pictures are shown as they are decoded, with no wait: a stream that
        // sends them in another order is not one for a remote desktop.
        if current.references.is_empty() {
            self.shown = None;
        }
        #[cfg(test)]
        if self.any_order {
            self.shown = None;
        }
        if self.shown.is_some_and(|shown| current.poc < shown) {
            return Err(Error::Unable("pictures out of order"));
        }
        let stream = self.stream.as_ref().ok_or(Error::Damaged)?;
        let target = self
            .dpb
            .free_surface(stream.surfaces)
            .ok_or(Error::Damaged)?;

        let intra = headers.iter().all(|header| header.slice_type == SLICE_I);
        let parameters = picture_parameters(
            &stream.session,
            &sps,
            &pps,
            &headers[0],
            &current,
            (nal, intra),
            target,
        )?;
        let mut prepared = Vec::with_capacity(slices.len());
        for (index, (&(unit, _), header)) in slices.iter().zip(&headers).enumerate() {
            let last = index + 1 == slices.len();
            prepared.push((slice_parameters(unit, header, &current, last)?, unit));
        }
        // A picture parameter set's lists come before its sequence's.
        let scaling = sps.scaling_lists.as_ref();
        let scaling = scaling.map(|lists| pps.scaling_lists.as_ref().unwrap_or(lists));
        self.display
            .decode_hevc(&stream.session, target, &parameters, scaling, &prepared)?;

        let (width, height) = sps.size();
        let (width, height) = (width as usize, height as usize);
        if headers[0].output {
            self.display.read(
                &stream.session,
                target,
                (sps.crop[0] as usize, sps.crop[2] as usize),
                (width, height),
                &mut self.frame.y,
                &mut self.frame.uv,
            )?;
            (self.frame.width, self.frame.height) = (width, height);
            self.shown = Some(current.poc);
        }
        self.dpb.finish(nal, &current, target);
        #[cfg(test)]
        {
            self.last = (nal.kind, current.poc);
        }
        Ok(headers[0].output)
    }

    /// Makes the session fit the sequence, which may only change at a
    /// keyframe.
    fn prepare(&mut self, sps: &Sps, irap: bool) -> Result<(), Error> {
        // The references, the picture being decoded and one to spare.
        let surfaces = sps.max_dec_pic_buffering_minus1 as usize + 3;
        let fits = self.stream.as_ref().is_some_and(|stream| {
            stream.width == sps.width && stream.height == sps.height && stream.surfaces == surfaces
        });
        if fits {
            return Ok(());
        }
        if !irap {
            return Err(Error::Damaged);
        }
        if let Some(old) = self.stream.take() {
            self.display.close(old.session);
        }
        self.dpb = Dpb::default();
        let session = self
            .display
            .session(hevc::PROFILE_MAIN, sps.width, sps.height, surfaces)?;
        self.stream = Some(Stream {
            session,
            width: sps.width,
            height: sps.height,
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

/// A number the stream's rules keep small enough for the driver's field.
fn narrow<T: TryFrom<i64>>(value: impl Into<i64>) -> Result<T, Error> {
    T::try_from(value.into()).map_err(|_| Error::Damaged)
}

fn picture_parameters(
    session: &Session,
    sps: &Sps,
    pps: &Pps,
    header: &SliceHeader,
    current: &Current,
    (nal, intra): (Nal, bool),
    target: usize,
) -> Result<PictureParameters, Error> {
    use {parsing_bits as parsing, picture_bits as picture};

    let surface = |index: usize| Display::surface(session, index);
    let mut parameters = PictureParameters {
        current: hevc::Picture::new(surface(target), current.poc, 0),
        references: [hevc::Picture::NONE; 15],
        width: narrow(sps.width)?,
        height: narrow(sps.height)?,
        max_dec_pic_buffering_minus1: narrow(sps.max_dec_pic_buffering_minus1)?,
        log2_min_coding_block_minus3: narrow(sps.log2_min_coding_block_minus3)?,
        log2_diff_max_min_coding_block: narrow(sps.log2_diff_max_min_coding_block)?,
        log2_min_transform_block_minus2: narrow(sps.log2_min_transform_block_minus2)?,
        log2_diff_max_min_transform_block: narrow(sps.log2_diff_max_min_transform_block)?,
        max_transform_depth_intra: narrow(sps.max_transform_depth_intra)?,
        max_transform_depth_inter: narrow(sps.max_transform_depth_inter)?,
        init_qp_minus26: narrow(pps.init_qp_minus26)?,
        diff_cu_qp_delta_depth: narrow(pps.diff_cu_qp_delta_depth)?,
        cb_qp_offset: narrow(pps.cb_qp_offset)?,
        cr_qp_offset: narrow(pps.cr_qp_offset)?,
        log2_parallel_merge_level_minus2: narrow(pps.log2_parallel_merge_level_minus2)?,
        log2_max_poc_lsb_minus4: narrow(sps.log2_max_poc_lsb - 4)?,
        short_term_sets: narrow(sps.short_term_sets.len() as i64)?,
        long_term_pictures: narrow(sps.long_term.len() as i64)?,
        num_ref_idx_l0_default_minus1: narrow(pps.num_ref_idx_default[0] - 1)?,
        num_ref_idx_l1_default_minus1: narrow(pps.num_ref_idx_default[1] - 1)?,
        beta_offset_div2: narrow(pps.beta_offset_div2)?,
        tc_offset_div2: narrow(pps.tc_offset_div2)?,
        extra_slice_header_bits: narrow(pps.extra_slice_header_bits)?,
        short_term_bits: header.short_term_bits,
        ..PictureParameters::default()
    };
    for (slot, (reference, role)) in parameters.references.iter_mut().zip(&current.references) {
        let role = match role {
            Role::Before => hevc::PICTURE_BEFORE,
            Role::After => hevc::PICTURE_AFTER,
            Role::Long => hevc::PICTURE_LONG_TERM_USED,
            Role::Later => 0,
        };
        let kind = u32::from(reference.long_term) * hevc::PICTURE_LONG_TERM;
        *slot = hevc::Picture::new(surface(reference.surface), reference.poc, role | kind);
    }

    let mut fields = picture::CHROMA_420
        | u32::from(sps.scaling_lists.is_some()) << picture::SCALING_LISTS
        | u32::from(sps.amp) << picture::AMP
        | u32::from(sps.strong_intra_smoothing) << picture::STRONG_INTRA_SMOOTHING
        | u32::from(pps.transform_skip) << picture::TRANSFORM_SKIP
        | u32::from(pps.sign_data_hiding) << picture::SIGN_DATA_HIDING
        | u32::from(pps.constrained_intra_pred) << picture::CONSTRAINED_INTRA
        | u32::from(pps.cu_qp_delta) << picture::CU_QP_DELTA
        | u32::from(pps.weighted_pred) << picture::WEIGHTED_PRED
        | u32::from(pps.weighted_bipred) << picture::WEIGHTED_BIPRED
        | u32::from(pps.transquant_bypass) << picture::TRANSQUANT_BYPASS
        | u32::from(pps.entropy_coding_sync) << picture::ENTROPY_CODING_SYNC
        | u32::from(pps.loop_filter_across_slices) << picture::LOOP_FILTER_ACROSS_SLICES
        // Without tiles there is nothing for the filter to cross.
        | 1 << picture::LOOP_FILTER_ACROSS_TILES;
    if let Some(pcm) = sps.pcm {
        fields |= 1 << picture::PCM
            | u32::from(pcm.loop_filter_disabled) << picture::PCM_LOOP_FILTER_DISABLED;
        parameters.pcm_bit_depth_luma_minus1 = narrow(pcm.bit_depth_luma_minus1)?;
        parameters.pcm_bit_depth_chroma_minus1 = narrow(pcm.bit_depth_chroma_minus1)?;
        parameters.log2_min_pcm_block_minus3 = narrow(pcm.log2_min_block_minus3)?;
        parameters.log2_diff_max_min_pcm_block = narrow(pcm.log2_diff_max_min_block)?;
    }
    if let Some(tiles) = &pps.tiles {
        let (columns, rows) = tiles.grid(sps).ok_or(Error::Damaged)?;
        fields |= 1 << picture::TILES;
        if !tiles.loop_filter_across {
            fields &= !(1 << picture::LOOP_FILTER_ACROSS_TILES);
        }
        parameters.tile_columns_minus1 = narrow(tiles.columns - 1)?;
        parameters.tile_rows_minus1 = narrow(tiles.rows - 1)?;
        // The last of each is what the others leave, and has no place of its
        // own when there are as many as there may be.
        for (slot, width) in parameters.column_width_minus1.iter_mut().zip(columns) {
            *slot = narrow(width - 1)?;
        }
        for (slot, height) in parameters.row_height_minus1.iter_mut().zip(rows) {
            *slot = narrow(height - 1)?;
        }
    }
    parameters.picture_fields = fields;
    parameters.parsing_fields = u32::from(pps.lists_modification_present)
        << parsing::LISTS_MODIFICATION
        | u32::from(sps.long_term_present) << parsing::LONG_TERM
        | u32::from(sps.temporal_mvp) << parsing::TEMPORAL_MVP
        | u32::from(pps.cabac_init_present) << parsing::CABAC_INIT
        | u32::from(pps.output_flag_present) << parsing::OUTPUT_FLAG
        | u32::from(pps.dependent_slice_segments) << parsing::DEPENDENT_SLICES
        | u32::from(pps.slice_chroma_qp_offsets_present) << parsing::SLICE_CHROMA_QP_OFFSETS
        | u32::from(sps.sample_adaptive_offset) << parsing::SAMPLE_ADAPTIVE_OFFSET
        | u32::from(pps.deblocking_override) << parsing::DEBLOCKING_OVERRIDE
        | u32::from(pps.deblocking_disabled) << parsing::DEBLOCKING_DISABLED
        | u32::from(pps.slice_header_extension_present) << parsing::SLICE_HEADER_EXTENSION
        | u32::from(nal.is_irap()) << parsing::IRAP
        | u32::from(nal.is_idr()) << parsing::IDR
        | u32::from(intra) << parsing::INTRA;
    Ok(parameters)
}

fn slice_parameters(
    unit: &[u8],
    header: &SliceHeader,
    current: &Current,
    last: bool,
) -> Result<SliceParameters, Error> {
    use slice_bits as slice;

    let intra = header.slice_type == SLICE_I;
    let mut parameters = SliceParameters {
        data_size: u32::try_from(unit.len()).map_err(|_| Error::Damaged)?,
        data_byte_offset: header.data_offset,
        segment_address: header.address,
        lists: [[NO_REFERENCE; 15]; 2],
        flags: u32::from(last) << slice::LAST_OF_PICTURE
            | u32::from(header.dependent) << slice::DEPENDENT
            | header.slice_type << slice::SLICE_TYPE
            | header.colour_plane << slice::COLOUR_PLANE
            | u32::from(header.sao_luma) << slice::SAO_LUMA
            | u32::from(header.sao_chroma) << slice::SAO_CHROMA
            | u32::from(header.mvd_l1_zero) << slice::MVD_L1_ZERO
            | u32::from(header.cabac_init) << slice::CABAC_INIT
            | u32::from(header.temporal_mvp) << slice::TEMPORAL_MVP
            | u32::from(header.deblocking_disabled) << slice::DEBLOCKING_DISABLED
            | u32::from(header.collocated_from_l0) << slice::COLLOCATED_FROM_L0
            | u32::from(header.loop_filter_across_slices) << slice::LOOP_FILTER_ACROSS_SLICES,
        collocated_ref_idx: if header.temporal_mvp && !intra {
            narrow(header.collocated_ref_idx)?
        } else {
            NO_REFERENCE
        },
        num_ref_idx_l0_minus1: narrow(header.num_ref_idx[0].saturating_sub(1))?,
        num_ref_idx_l1_minus1: narrow(header.num_ref_idx[1].saturating_sub(1))?,
        qp_delta: narrow(header.qp_delta)?,
        cb_qp_offset: narrow(header.cb_qp_offset)?,
        cr_qp_offset: narrow(header.cr_qp_offset)?,
        beta_offset_div2: narrow(header.beta_offset_div2)?,
        tc_offset_div2: narrow(header.tc_offset_div2)?,
        five_minus_max_merge_cand: narrow(header.five_minus_max_merge_cand)?,
        entry_points: narrow(header.entry_points)?,
        emulation_bytes: narrow(header.emulation_bytes)?,
        ..SliceParameters::default()
    };
    if !intra {
        let lists = Dpb::lists(current, header)?;
        for (slots, list) in parameters.lists.iter_mut().zip(&lists) {
            slots[..list.len()].copy_from_slice(list);
        }
    }
    if let Some(weights) = &header.weights {
        parameters.luma_log2_weight_denom = narrow(weights.luma_log2_denom)?;
        parameters.delta_chroma_log2_weight_denom = narrow(weights.delta_chroma_log2_denom)?;
        // The fields hold a byte each; a weight or offset at the very edge of
        // what the stream may say is pulled in.
        let byte = |value: i32| value.clamp(-128, 127) as i8;
        for (slots, list) in parameters.weights.iter_mut().zip(&weights.lists) {
            for (index, weight) in list.iter().enumerate() {
                if let Some((delta, offset)) = weight.luma {
                    slots.delta_luma_weight[index] = byte(delta);
                    slots.luma_offset[index] = byte(offset);
                }
                if let Some(planes) = weight.chroma {
                    for (plane, (delta, offset)) in planes.into_iter().enumerate() {
                        slots.delta_chroma_weight[index][plane] = byte(delta);
                        slots.chroma_offset[index][plane] = byte(offset);
                    }
                }
            }
        }
    }
    Ok(parameters)
}

#[cfg(test)]
mod conformance;
