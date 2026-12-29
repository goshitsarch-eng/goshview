//! Reads the sequence parameter sets a driver writes, and adds to those that
//! lack it what a viewer needs to be told: which colours the samples stand
//! for, and for H.264 that no picture is held back to be shown later.
//!
//! A driver that writes its own headers gives no way to ask for either. The
//! conversion in [`crate::convert`] makes BT.709 in limited range, which is
//! what is declared, as the software backends do.

use std::ops::Range;

/// BT.709 primaries, the sRGB transfer function and the BT.709 matrix.
const COLOURS: [u32; 3] = [1, 13, 1];
/// `video_format` for a source that is none of the television systems.
const UNSPECIFIED_FORMAT: u32 = 5;

/// The payload of a NAL unit without its emulation prevention bytes.
fn unescape(payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        bytes.push(byte);
    }
    bytes
}

/// Appends a payload with emulation prevention bytes put back.
fn escape(payload: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
}

/// Reads bits, most significant first. Every read is `None` past the end.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn bits(&mut self, count: u32) -> Option<u32> {
        debug_assert!(count <= 32);
        let end = self.at.checked_add(count as usize)?;
        if end > self.bytes.len() * 8 {
            return None;
        }
        let mut value = 0u64;
        for at in self.at..end {
            value = value << 1 | u64::from(self.bytes[at / 8] >> (7 - at % 8) & 1);
        }
        self.at = end;
        Some(value as u32)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bits(1)? == 1)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        let end = self.at.checked_add(count)?;
        (end <= self.bytes.len() * 8).then(|| self.at = end)
    }

    /// An unsigned Exp-Golomb code.
    fn unsigned(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)) as u32)
    }

    /// A signed Exp-Golomb code, of which only the length matters here.
    fn signed(&mut self) -> Option<()> {
        self.unsigned().map(drop)
    }
}

/// Writes bits, most significant first.
#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    /// Bits written.
    length: usize,
}

impl Writer {
    fn bits(&mut self, value: u32, count: u32) {
        for shift in (0..count).rev() {
            if self.length % 8 == 0 {
                self.bytes.push(0);
            }
            let bit = (value >> shift & 1) as u8;
            *self.bytes.last_mut().expect("pushed above") |= bit << (7 - self.length % 8);
            self.length += 1;
        }
    }

    fn flag(&mut self, flag: bool) {
        self.bits(flag.into(), 1);
    }

    /// An unsigned Exp-Golomb code.
    fn unsigned(&mut self, value: u32) {
        let coded = u64::from(value) + 1;
        let length = 64 - coded.leading_zeros();
        self.bits(0, length - 1);
        self.bits((coded >> 16) as u32, length.saturating_sub(16));
        self.bits(coded as u32 & 0xffff, length.min(16));
    }

    /// Copies a range of bits.
    fn copy(&mut self, from: &[u8], range: Range<usize>) {
        for at in range {
            self.bits(u32::from(from[at / 8] >> (7 - at % 8) & 1), 1);
        }
    }

    /// Ends the payload: a one, then zeros up to a whole byte.
    fn finish(mut self) -> Vec<u8> {
        self.flag(true);
        self.bytes
    }
}

/// Where the last one bit of a payload is. Whatever syntax is not read ends
/// just before it.
fn stop_bit(payload: &[u8]) -> Option<usize> {
    let last = payload.iter().rposition(|&byte| byte != 0)?;
    Some(last * 8 + 7 - payload[last].trailing_zeros() as usize)
}

/// The part of video usability information both codecs begin with, saying
/// only what the colours are.
fn colours(out: &mut Writer) {
    out.flag(false); // aspect_ratio_info_present_flag
    out.flag(false); // overscan_info_present_flag
    out.flag(true); // video_signal_type_present_flag
    out.bits(UNSPECIFIED_FORMAT, 3);
    out.flag(false); // video_full_range_flag
    out.flag(true); // colour_description_present_flag
    for value in COLOURS {
        out.bits(value, 8);
    }
    out.flag(false); // chroma_loc_info_present_flag
}

/// What was read of an H.264 sequence parameter set.
struct H264 {
    max_num_ref_frames: u32,
    /// Where `vui_parameters_present_flag` is, in bits of the payload.
    vui_flag: usize,
    has_vui: bool,
}

fn read_h264(payload: &[u8]) -> Option<H264> {
    let mut bits = Reader {
        bytes: payload,
        at: 0,
    };
    let profile_idc = bits.bits(8)?;
    bits.skip(16)?; // constraint flags and level_idc
    bits.unsigned()?; // seq_parameter_set_id
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile_idc) {
        if bits.unsigned()? == 3 {
            bits.skip(1)?; // separate_colour_plane_flag
        }
        bits.unsigned()?; // bit_depth_luma_minus8
        bits.unsigned()?; // bit_depth_chroma_minus8
        bits.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        if bits.flag()? {
            // Scaling lists are not read.
            return None;
        }
    }
    bits.unsigned()?; // log2_max_frame_num_minus4
    match bits.unsigned()? {
        0 => {
            bits.unsigned()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            bits.skip(1)?; // delta_pic_order_always_zero_flag
            bits.signed()?; // offset_for_non_ref_pic
            bits.signed()?; // offset_for_top_to_bottom_field
            let cycle = bits.unsigned()?; // num_ref_frames_in_pic_order_cnt_cycle
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                bits.signed()?; // offset_for_ref_frame
            }
        }
        _ => {}
    }
    let max_num_ref_frames = bits.unsigned()?;
    bits.skip(1)?; // gaps_in_frame_num_value_allowed_flag
    bits.unsigned()?; // pic_width_in_mbs_minus1
    bits.unsigned()?; // pic_height_in_map_units_minus1
    if !bits.flag()? {
        bits.skip(1)?; // mb_adaptive_frame_field_flag
    }
    bits.skip(1)?; // direct_8x8_inference_flag
    if bits.flag()? {
        for _ in 0..4 {
            bits.unsigned()?; // frame_crop offsets
        }
    }
    let vui_flag = bits.at;
    Some(H264 {
        max_num_ref_frames,
        vui_flag,
        has_vui: bits.flag()?,
    })
}

/// An H.264 sequence parameter set with the colours and the absence of
/// reordering declared. `None` if `nal` says something of its own already, or
/// is not understood, in which case it is to be left as it is.
fn h264_with_vui(nal: &[u8]) -> Option<Vec<u8>> {
    let (header, payload) = nal.split_first()?;
    let payload = unescape(payload);
    let sps = read_h264(&payload).filter(|sps| !sps.has_vui)?;
    // Nothing but the end of the payload may follow the flag.
    if stop_bit(&payload)? != sps.vui_flag + 1 {
        return None;
    }

    let mut out = Writer::default();
    out.copy(&payload, 0..sps.vui_flag);
    out.flag(true); // vui_parameters_present_flag
    colours(&mut out);
    out.flag(false); // timing_info_present_flag
    out.flag(false); // nal_hrd_parameters_present_flag
    out.flag(false); // vcl_hrd_parameters_present_flag
    out.flag(false); // pic_struct_present_flag
    out.flag(true); // bitstream_restriction_flag
    out.flag(true); // motion_vectors_over_pic_boundaries_flag
    out.unsigned(0); // max_bytes_per_pic_denom: no limit
    out.unsigned(0); // max_bits_per_mb_denom: no limit
    out.unsigned(15); // log2_max_mv_length_horizontal, as when absent
    out.unsigned(15); // log2_max_mv_length_vertical
    out.unsigned(0); // max_num_reorder_frames
    out.unsigned(sps.max_num_ref_frames.max(1)); // max_dec_frame_buffering

    let mut rewritten = vec![*header];
    escape(&out.finish(), &mut rewritten);
    Some(rewritten)
}

/// An H.264 sequence parameter set made to say what the driver left out, or
/// `None` if nothing is to be changed.
///
/// - The colours, where the set has no usability information of its own and
///   is one this can read.
/// - With them, that no picture is held back to be shown after a later one.
///   That is right only for a stream without B pictures.
/// - For a stream that was asked to be `constrained` baseline and calls itself
///   baseline, that it keeps to what the main profile has too. Decoders of
///   constrained baseline, which is what browsers offer, need not take the
///   rest of baseline.
pub(super) fn h264_completed(nal: &[u8], constrained: bool) -> Option<Vec<u8>> {
    /// `constraint_set0_flag` and `constraint_set1_flag`.
    const SETS: u8 = 0xc0;
    let mut completed = nal.to_vec();
    let mut changed = false;
    if let [_, 66, flags, ..] = &mut completed[..]
        && constrained
        && *flags & SETS != SETS
    {
        *flags |= SETS;
        changed = true;
    }
    if let Some(with_vui) = h264_with_vui(&completed) {
        completed = with_vui;
        changed = true;
    }
    changed.then_some(completed)
}

/// What was read of an HEVC sequence parameter set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hevc {
    /// `log2_max_pic_order_cnt_lsb`: pictures are counted in this many bits.
    pub order_count_bits: u32,
    /// Where `vui_parameters_present_flag` is, in bits of the payload, if the
    /// set was read that far.
    vui_flag: Option<usize>,
}

/// `profile_tier_level` with the general profile present.
fn skip_profile_tier_level(bits: &mut Reader<'_>, sub_layers: u32) -> Option<()> {
    bits.skip(96)?;
    let mut present = Vec::new();
    for _ in 0..sub_layers {
        present.push((bits.flag()?, bits.flag()?));
    }
    if sub_layers > 0 {
        bits.skip(2 * (8 - sub_layers as usize))?;
    }
    for (profile, level) in present {
        bits.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 })?;
    }
    Some(())
}

/// Reads on from `log2_max_pic_order_cnt_lsb_minus4` to where
/// `vui_parameters_present_flag` is.
fn find_hevc_vui(bits: &mut Reader<'_>, sub_layers: u32, order_count_bits: u32) -> Option<usize> {
    let from = if bits.flag()? { 0 } else { sub_layers };
    for _ in from..=sub_layers {
        bits.unsigned()?; // sps_max_dec_pic_buffering_minus1
        bits.unsigned()?; // sps_max_num_reorder_pics
        bits.unsigned()?; // sps_max_latency_increase_plus1
    }
    for _ in 0..6 {
        bits.unsigned()?; // block sizes and transform depths
    }
    // scaling_list_enabled_flag, then sps_scaling_list_data_present_flag.
    if bits.flag()? && bits.flag()? {
        // Scaling lists are not read.
        return None;
    }
    bits.skip(2)?; // amp_enabled_flag, sample_adaptive_offset_enabled_flag
    if bits.flag()? {
        bits.skip(8)?; // the PCM bit depths
        bits.unsigned()?; // log2_min_pcm_luma_coding_block_size_minus3
        bits.unsigned()?; // log2_diff_max_min_pcm_luma_coding_block_size
        bits.skip(1)?; // pcm_loop_filter_disabled_flag
    }
    if bits.unsigned()? != 0 {
        // Short-term reference picture sets are not read.
        return None;
    }
    if bits.flag()? {
        let count = bits.unsigned()?; // num_long_term_ref_pics_sps
        if count > 32 {
            return None;
        }
        // Each is a picture order count and a flag.
        bits.skip(count as usize * (order_count_bits as usize + 1))?;
    }
    bits.skip(2)?; // sps_temporal_mvp_enabled_flag, strong_intra_smoothing_enabled_flag
    Some(bits.at)
}

fn read_hevc(payload: &[u8]) -> Option<Hevc> {
    let mut bits = Reader {
        bytes: payload,
        at: 0,
    };
    bits.skip(4)?; // sps_video_parameter_set_id
    let sub_layers = bits.bits(3)?; // sps_max_sub_layers_minus1
    bits.skip(1)?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(&mut bits, sub_layers)?;
    bits.unsigned()?; // sps_seq_parameter_set_id
    if bits.unsigned()? == 3 {
        bits.skip(1)?; // separate_colour_plane_flag
    }
    bits.unsigned()?; // pic_width_in_luma_samples
    bits.unsigned()?; // pic_height_in_luma_samples
    if bits.flag()? {
        for _ in 0..4 {
            bits.unsigned()?; // conformance window offsets
        }
    }
    bits.unsigned()?; // bit_depth_luma_minus8
    bits.unsigned()?; // bit_depth_chroma_minus8
    let order_count_bits = bits.unsigned()?.checked_add(4).filter(|&bits| bits <= 16)?;
    Some(Hevc {
        order_count_bits,
        vui_flag: find_hevc_vui(&mut bits, sub_layers, order_count_bits),
    })
}

/// Reads an HEVC sequence parameter set, NAL unit header included.
pub(super) fn hevc(nal: &[u8]) -> Option<Hevc> {
    read_hevc(&unescape(nal.get(2..)?))
}

/// An HEVC sequence parameter set with the colours declared. `None` if `nal`
/// says something of its own already, or is not understood, in which case it
/// is to be left as it is.
pub(super) fn hevc_completed(nal: &[u8]) -> Option<Vec<u8>> {
    let payload = unescape(nal.get(2..)?);
    let vui_flag = read_hevc(&payload)?.vui_flag?;
    let stop = stop_bit(&payload)?;
    let mut bits = Reader {
        bytes: &payload,
        at: vui_flag,
    };
    if bits.flag()? || stop <= vui_flag {
        return None;
    }

    let mut out = Writer::default();
    out.copy(&payload, 0..vui_flag);
    out.flag(true); // vui_parameters_present_flag
    colours(&mut out);
    out.flag(false); // neutral_chroma_indication_flag
    out.flag(false); // field_seq_flag
    out.flag(false); // frame_field_info_present_flag
    out.flag(false); // default_display_window_flag
    out.flag(false); // vui_timing_info_present_flag
    out.flag(false); // bitstream_restriction_flag
    // What followed the flag, extensions included, up to the end.
    out.copy(&payload, vui_flag + 1..stop);

    let mut rewritten = nal[..2].to_vec();
    escape(&out.finish(), &mut rewritten);
    Some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the encoder of an Apple M5 wrote for 642 by 362 in the high
    /// profile: cropped, one reference, and no usability information.
    const H264: [u8; 12] = [
        0x27, 0x64, 0x00, 0x1e, 0xac, 0x56, 0x80, 0xa4, 0x2f, 0xe2, 0x24, 0x40,
    ];

    /// The same encoder's HEVC, for the same size: pictures counted in eleven
    /// bits, default scaling lists, and no usability information.
    const HEVC: [u8; 31] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x3f, 0xa0, 0x05, 0x22, 0x01, 0x71, 0xc4, 0x49, 0x88, 0x17, 0xb9, 0x16, 0x54,
        0x40,
    ];

    /// Reads what [`colours`] wrote.
    fn read_colours(bits: &mut Reader<'_>) {
        assert_eq!(bits.bits(2), Some(0), "aspect ratio and overscan");
        assert_eq!(bits.flag(), Some(true), "video_signal_type_present_flag");
        assert_eq!(bits.bits(3), Some(5), "video_format");
        assert_eq!(bits.flag(), Some(false), "video_full_range_flag");
        assert_eq!(bits.flag(), Some(true), "colour_description_present_flag");
        assert_eq!(
            [bits.bits(8), bits.bits(8), bits.bits(8)],
            [Some(1), Some(13), Some(1)]
        );
        assert_eq!(bits.flag(), Some(false), "chroma_loc_info_present_flag");
    }

    /// A baseline set as the M5 writes it, for 640 by 360.
    fn baseline(vui: bool) -> Vec<u8> {
        let mut out = Writer::default();
        out.bits(66, 8);
        out.bits(0, 8);
        out.bits(41, 8);
        for value in [0, 1, 0, 2, 1] {
            out.unsigned(value);
        }
        out.flag(false);
        out.unsigned(39);
        out.unsigned(22);
        out.flag(true);
        out.flag(true);
        out.flag(true);
        for crop in [0, 0, 0, 4] {
            out.unsigned(crop);
        }
        out.flag(vui);
        if vui {
            // Nothing in it.
            out.bits(0, 9);
        }
        let mut nal = vec![0x27];
        escape(&out.finish(), &mut nal);
        nal
    }

    #[test]
    fn exp_golomb_codes_survive_a_round_trip() {
        let values = [
            0,
            1,
            2,
            3,
            14,
            15,
            16,
            255,
            65_534,
            65_535,
            1 << 20,
            u32::MAX - 1,
        ];
        let mut out = Writer::default();
        for value in values {
            out.unsigned(value);
        }
        let bytes = out.finish();
        let mut bits = Reader {
            bytes: &bytes,
            at: 0,
        };
        for value in values {
            assert_eq!(bits.unsigned(), Some(value));
        }
        assert_eq!(Some(bits.at), stop_bit(&bytes));
    }

    #[test]
    fn emulation_prevention_is_put_back() {
        for payload in [
            &[0u8, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4][..],
            &[0, 0],
            &[1, 0, 0],
            &[],
        ] {
            let mut escaped = Vec::new();
            escape(payload, &mut escaped);
            assert!(
                !escaped
                    .windows(3)
                    .any(|w| w[0] == 0 && w[1] == 0 && w[2] < 3),
                "{escaped:?}"
            );
            assert_eq!(unescape(&escaped), payload);
        }
    }

    #[test]
    fn h264_gains_colours_and_no_reordering() {
        let payload = unescape(&H264[1..]);
        let before = read_h264(&payload).unwrap();
        assert!(!before.has_vui);
        assert_eq!(before.max_num_ref_frames, 1);

        let completed = h264_completed(&H264, false).unwrap();
        assert_eq!(completed[..4], H264[..4], "profile and level");
        let payload = unescape(&completed[1..]);
        let after = read_h264(&payload).unwrap();
        assert!(after.has_vui);
        assert_eq!(after.vui_flag, before.vui_flag);

        let mut bits = Reader {
            bytes: &payload,
            at: after.vui_flag + 1,
        };
        read_colours(&mut bits);
        assert_eq!(bits.bits(4), Some(0), "timing, HRD and picture structure");
        assert_eq!(bits.flag(), Some(true), "bitstream_restriction_flag");
        assert_eq!(bits.flag(), Some(true), "motion vectors over the edges");
        let rest: Vec<u32> = (0..6).map(|_| bits.unsigned().unwrap()).collect();
        // No limits on size, vectors as long as they come, no picture held
        // back, and one picture kept.
        assert_eq!(rest, [0, 0, 15, 15, 0, 1]);
        assert_eq!(stop_bit(&payload), Some(bits.at));

        // Done once, there is nothing more to do.
        assert_eq!(h264_completed(&completed, false), None);
    }

    #[test]
    fn baseline_is_declared_constrained_only_when_asked_to_be() {
        let nal = baseline(false);
        assert!(!read_h264(&unescape(&nal[1..])).unwrap().has_vui);

        let plain = h264_completed(&nal, false).unwrap();
        assert_eq!(plain[..4], [0x27, 66, 0, 41]);
        let constrained = h264_completed(&nal, true).unwrap();
        assert_eq!(constrained[..4], [0x27, 66, 0xc0, 41]);
        assert_eq!(constrained[4..], plain[4..]);

        // With usability information of its own, only the flags change.
        let nal = baseline(true);
        assert_eq!(h264_completed(&nal, false), None);
        let constrained = h264_completed(&nal, true).unwrap();
        assert_eq!(constrained[2], 0xc0);
        assert_eq!(
            (&constrained[..2], &constrained[3..]),
            (&nal[..2], &nal[3..])
        );
        // Other profiles are left alone.
        assert_eq!(
            h264_completed(&h264_completed(&H264, true).unwrap(), true),
            None
        );
    }

    #[test]
    fn hevc_gains_colours() {
        let before = hevc(&HEVC).unwrap();
        assert_eq!(before.order_count_bits, 11);
        let flag = before.vui_flag.unwrap();

        let completed = hevc_completed(&HEVC).unwrap();
        assert_eq!(hevc(&completed), Some(before));
        let payload = unescape(&completed[2..]);
        let mut bits = Reader {
            bytes: &payload,
            at: flag,
        };
        assert_eq!(bits.flag(), Some(true), "vui_parameters_present_flag");
        read_colours(&mut bits);
        assert_eq!(bits.bits(6), Some(0), "the rest of it");
        assert_eq!(bits.flag(), Some(false), "sps_extension_present_flag");
        assert_eq!(stop_bit(&payload), Some(bits.at));

        // Up to the flag, nothing changed.
        let original = unescape(&HEVC[2..]);
        let same = |bytes: &[u8]| {
            let mut bits = Reader { bytes, at: 0 };
            (0..flag).map(|_| bits.flag().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(same(&payload), same(&original));
        assert_eq!(hevc_completed(&completed), None);
    }

    #[test]
    fn what_is_not_understood_is_left_alone() {
        for length in 0..H264.len() - 1 {
            assert_eq!(h264_completed(&H264[..length], false), None, "{length}");
        }
        for length in 0..HEVC.len() - 2 {
            assert_eq!(hevc_completed(&HEVC[..length]), None, "{length}");
        }
        assert_eq!(hevc(&[0x42, 0x01]), None);
        // A set with scaling lists.
        let mut scaled = H264;
        scaled[4] |= 0x01;
        assert_eq!(h264_completed(&scaled, false), None);
    }
}
