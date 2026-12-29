//! Encoding on the GPU through VA-API: H.264, and HEVC Main at eight bits.
//! Ported from `linux/src/encoder/tr_encoder_vaapi.c`, without the headers
//! that file writes.
//!
//! This is for drivers that write parameter sets and slice headers
//! themselves, which is what a driver means by taking no packed headers. One
//! that takes them is passed over, so that software encodes instead of the
//! GPU sending a stream with its headers missing.
//!
//! It has been tried on one chip only, the Apple M5, whose driver hands the
//! work to an encoder that keeps its own state: it chooses the reference
//! pictures and writes the headers, and most of the parameters below go
//! unread. They are filled in as the C fills them for drivers that do read
//! them, but no such driver has run this code.
//!
//! - Every picture is one access unit, made of the picture just given, with
//!   no B pictures and nothing held back.
//! - The driver's own keyframes are passed on as keyframes. Whether a picture
//!   is one is read from what the driver made, not from what it was asked.
//! - Parameter sets are put in front of every keyframe, kept from the last
//!   time the driver sent them if it does not repeat them.
//! - The driver's sequence parameter set says nothing of colours, so that is
//!   added: BT.709, limited range, as [`crate::convert`] makes. For H.264 it
//!   is also added that pictures come out in the order they go in, without
//!   which a decoder may hold several back, and that a stream asked to be
//!   constrained baseline is one.
//! - The M5's HEVC encoder writes a slice header no decoder accepts each time
//!   its picture count wraps, every 2048 pictures. A keyframe is made just
//!   before, which starts the count again.
//! - A picture is encoded when the encoder starts, and thrown away. The M5
//!   runs two encoders at a time and its driver agrees to a third all the
//!   same, then fails every picture; so do pictures its encoder finds too
//!   large. Starting is where a caller can still turn to software.
//! - Pictures are held to what level 5.2 allows, which is as far as the M5
//!   goes and as far as this has been tried.

mod sps;
mod stream;

use std::ffi::c_int;
use std::sync::OnceLock;

use goshview_media::{Codec, EncoderConfig, Frame};

use crate::convert::I420;
use crate::error::EncodeError;
use crate::ffi::va_encode::{
    self as va, Abilities, Failed, FrameRate, Hrd, Nv12, Parameter, PictureH264, PictureHevc,
    RateControl,
};
use crate::software::{Settings, clamp_bitrate, sized};
use crate::{BackendEncoder, Sizes};
use stream::Format;

/// Pictures from one keyframe to the next when none is asked for, as in the C.
const GOP_LENGTH: u32 = 36_000;
/// How many pictures short of the wrap of HEVC's picture count a keyframe is
/// made.
const WRAP_MARGIN: u32 = 8;
/// Keyframes asked for in a row without one coming out, after which the
/// driver is taken not to make them on request.
const KEYFRAMES_REFUSED: u32 = 3;
/// The side of an H.264 macroblock, which HEVC pictures are padded to as well.
const BLOCK: u32 = 16;
/// The largest HEVC coding block the parameters describe.
const CODING_TREE_BLOCK: u32 = 64;

/// What the stream is encoded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    ConstrainedBaseline,
    Main,
    High,
    HevcMain,
}

impl Profile {
    const ALL: [Self; 4] = [
        Self::ConstrainedBaseline,
        Self::Main,
        Self::High,
        Self::HevcMain,
    ];

    /// The profiles that will do for `config`, best first. A decoder of an
    /// H.264 profile decodes the ones below it.
    fn candidates(config: &EncoderConfig) -> &'static [Self] {
        match (config.codec, config.h264_profile_idc) {
            (Codec::H265, _) => &[Self::HevcMain],
            (Codec::H264, 66) => &[Self::ConstrainedBaseline],
            (Codec::H264, 77) => &[Self::Main, Self::ConstrainedBaseline],
            (Codec::H264, _) => &[Self::High, Self::Main, Self::ConstrainedBaseline],
        }
    }

    fn codec(self) -> Codec {
        match self {
            Self::HevcMain => Codec::H265,
            _ => Codec::H264,
        }
    }

    /// What libva calls it.
    fn id(self) -> c_int {
        match self {
            Self::ConstrainedBaseline => va::PROFILE_H264_CONSTRAINED_BASELINE,
            Self::Main => va::PROFILE_H264_MAIN,
            Self::High => va::PROFILE_H264_HIGH,
            Self::HevcMain => va::PROFILE_HEVC_MAIN,
        }
    }
}

/// Whether this backend can drive an encoder with these abilities.
fn usable(abilities: &Abilities) -> bool {
    abilities.formats & va::RT_FORMAT_YUV420 != 0
        && abilities.rate_control & va::RATE_CONTROL_CBR != 0
        // The driver writes every header itself.
        && abilities.packed_headers == 0
}

/// The most macroblocks an H.264 picture has at level 5.2.
const H264_MAX_BLOCKS: u64 = 36_864;
/// The most luma samples an HEVC picture has at level 5.2.
const HEVC_MAX_SAMPLES: u64 = 8_912_896;

/// The pictures `profile` can be encoded at: what the driver says it takes,
/// within what the level allows.
fn sizes(profile: Profile, abilities: &Abilities, surfaces: &va::Sizes) -> Sizes {
    let (max_pixels, level_side) = match profile {
        // No side is longer than the square root of eight times the picture.
        Profile::HevcMain => (HEVC_MAX_SAMPLES, 8440),
        _ => (H264_MAX_BLOCKS * u64::from(BLOCK * BLOCK), 8688),
    };
    let max = |surface: Option<u32>, config: Option<u32>| {
        // Whole blocks, so that padding never takes a picture past it.
        let side = surface.or(config).unwrap_or(level_side).min(level_side);
        side / BLOCK * BLOCK
    };
    let min = |surface: Option<u32>| surface.unwrap_or(BLOCK).max(BLOCK).next_multiple_of(2);
    Sizes {
        min: (min(surfaces.min_width), min(surfaces.min_height)),
        max: (
            max(surfaces.max_width, abilities.max_size.map(|size| size.0)),
            max(surfaces.max_height, abilities.max_size.map(|size| size.1)),
        ),
        max_pixels,
    }
}

/// Whether a picture of `visible` size, coded as `coded`, is within `sizes`.
fn allowed(sizes: &Sizes, visible: (u32, u32), coded: (u32, u32)) -> Result<(), EncodeError> {
    if visible.0 < sizes.min.0 || visible.1 < sizes.min.1 {
        return Err(EncodeError::Unsupported(
            "the picture is too small for the GPU",
        ));
    }
    if coded.0 > sizes.max.0
        || coded.1 > sizes.max.1
        || u64::from(coded.0) * u64::from(coded.1) > sizes.max_pixels
    {
        return Err(EncodeError::Unsupported(
            "the picture is too large for the GPU",
        ));
    }
    Ok(())
}

/// What the first GPU with an encoder takes for each of [`Profile::ALL`], or
/// `None` where it cannot be used. Looked up once: it takes opening the GPU.
fn support() -> [Option<Sizes>; 4] {
    static SUPPORT: OnceLock<[Option<Sizes>; 4]> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        let display = va::Display::open(&Profile::ALL.map(Profile::id));
        Profile::ALL.map(|profile| {
            let display = display.as_ref()?;
            let abilities = display.abilities(profile.id()).filter(usable)?;
            let surfaces = display.sizes(profile.id(), va::RATE_CONTROL_CBR);
            Some(sizes(profile, &abilities, &surfaces))
        })
    })
}

/// The pictures a GPU here encodes as `codec` in a way this backend can use,
/// or `None` if none does. They are those of the highest profile.
pub(crate) fn encodes(codec: Codec) -> Option<Sizes> {
    Profile::ALL
        .iter()
        .zip(support())
        .rev()
        .find_map(|(profile, sizes)| sizes.filter(|_| profile.codec() == codec))
}

/// The lowest H.264 level from 4.1 to 5.2 that allows the picture, as
/// `level_idc`, or `None` if it is larger than any of them allows. Level 4.1
/// is the first to allow the highest bitrate.
fn h264_level(width: u32, height: u32, fps: u32) -> Option<u8> {
    /// `level_idc`, macroblocks a frame, macroblocks a second.
    const LEVELS: [(u8, u64, u64); 5] = [
        (41, 8192, 245_760),
        (42, 8704, 522_240),
        (50, 22_080, 589_824),
        (51, H264_MAX_BLOCKS, 983_040),
        (52, H264_MAX_BLOCKS, 2_073_600),
    ];
    let blocks = u64::from(width.div_ceil(BLOCK)) * u64::from(height.div_ceil(BLOCK));
    let rate = blocks * u64::from(fps);
    let level = LEVELS
        .iter()
        .find(|&&(_, frame, second)| blocks <= frame && rate <= second);
    // Pictures faster than any level allows are a decoder's to refuse.
    level
        .map(|level| level.0)
        .or((blocks <= H264_MAX_BLOCKS).then_some(52))
}

/// The lowest HEVC level from 4.1 to 5.2 that allows the picture, as
/// `general_level_idc`, or `None` if it is larger than any of them allows.
fn hevc_level(width: u32, height: u32, fps: u32) -> Option<u8> {
    /// `general_level_idc`, luma samples a picture, luma samples a second.
    const LEVELS: [(u8, u64, u64); 4] = [
        (123, 2_228_224, 133_693_440),
        (150, HEVC_MAX_SAMPLES, 267_386_880),
        (153, HEVC_MAX_SAMPLES, 534_773_760),
        (156, HEVC_MAX_SAMPLES, 1_069_547_520),
    ];
    let samples = u64::from(width) * u64::from(height);
    let rate = samples * u64::from(fps);
    let level = LEVELS
        .iter()
        .find(|&&(_, picture, second)| samples <= picture && rate <= second);
    level
        .map(|level| level.0)
        .or((samples <= HEVC_MAX_SAMPLES).then_some(156))
}

fn failed(failed: Failed) -> EncodeError {
    EncodeError::Library {
        operation: failed.call,
        code: failed.status,
    }
}

/// Where a picture stands in the stream.
#[derive(Debug, Clone, Copy)]
struct Position {
    frame_num: u32,
    order_count: i32,
    /// Which of the two surfaces holds what a decoder would see of it.
    slot: usize,
}

pub(crate) struct Vaapi {
    encoder: va::Encoder,
    profile: Profile,
    /// The size of the picture, and of the whole blocks it is coded as.
    visible: (u32, u32),
    coded: (u32, u32),
    fps: u32,
    bitrate_bps: u32,
    level: u8,
    picture: I420,
    /// What the driver made of the last picture.
    raw: Vec<u8>,
    output: Vec<u8>,
    sets: stream::Sets,
    /// A keyframe was asked for and none has come out yet.
    keyframe_wanted: bool,
    /// Keyframes asked of the driver in a row without one coming out.
    refused: u32,
    /// The driver has yet to be told the bitrate.
    rate_changed: bool,
    /// Pictures from one keyframe to the next when none is asked for.
    gop: u32,
    /// Pictures since the last keyframe, counting it.
    since_keyframe: u32,
    /// The last picture, which the next is predicted from.
    reference: Option<Position>,
    idr_id: u16,
}

impl Vaapi {
    pub(crate) fn new(config: &EncoderConfig) -> Result<Self, EncodeError> {
        if config.hdr {
            return Err(EncodeError::Unsupported("VA-API does not encode HDR here"));
        }
        let Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = sized(config)?;
        let candidates = Profile::candidates(config);
        let ids: Vec<c_int> = candidates.iter().map(|profile| profile.id()).collect();
        let display = va::Display::open(&ids)
            .ok_or(EncodeError::Start("no GPU encodes this through VA-API"))?;
        let (profile, abilities) = candidates
            .iter()
            .find_map(|&profile| {
                let abilities = display.abilities(profile.id()).filter(usable)?;
                Some((profile, abilities))
            })
            .ok_or(EncodeError::Start(
                "the VA-API driver here is not one this backend can drive",
            ))?;
        let coded = (
            width.next_multiple_of(BLOCK),
            height.next_multiple_of(BLOCK),
        );
        let surfaces = display.sizes(profile.id(), va::RATE_CONTROL_CBR);
        allowed(
            &sizes(profile, &abilities, &surfaces),
            (width, height),
            coded,
        )?;
        let level = match profile {
            Profile::HevcMain => hevc_level(coded.0, coded.1, fps),
            _ => h264_level(coded.0, coded.1, fps),
        }
        .ok_or(EncodeError::Unsupported(
            "the picture is too large for the GPU",
        ))?;
        let encoder = display
            .encoder(profile.id(), va::RATE_CONTROL_CBR, (width, height), coded)
            .map_err(failed)?;
        let mut encoder = Self {
            encoder,
            profile,
            visible: (width, height),
            coded,
            fps,
            bitrate_bps,
            level,
            picture: I420::new(width, height),
            raw: Vec::with_capacity(256 * 1024),
            output: Vec::with_capacity(256 * 1024),
            sets: stream::Sets::default(),
            keyframe_wanted: false,
            refused: 0,
            rate_changed: false,
            gop: GOP_LENGTH,
            since_keyframe: 0,
            reference: None,
            idr_id: 0,
        };
        // A driver may agree to all of the above and then fail every picture:
        // the M5's does for a third encoder at once, and for a picture its
        // encoder finds too large. One picture, of nothing, finds out while
        // the caller can still choose another backend. It is not sent, so
        // the stream starts with the keyframe after it.
        if !encoder.encode_picture()? {
            return Err(EncodeError::Start(
                "the GPU's encoder did not start with a keyframe",
            ));
        }
        encoder.output.clear();
        encoder.keyframe_wanted = true;
        Ok(encoder)
    }

    /// The rate control, to be given with each keyframe and whenever the
    /// bitrate changes. The numbers are the C's.
    fn rate(&self) -> (RateControl, Hrd) {
        // Averaged over half a second, with quantizers from 16 to 48.
        let rate = RateControl::constant(self.bitrate_bps, 500, [26, 16, 48]);
        // A quarter of a second of video.
        let hrd = Hrd::full((self.bitrate_bps / 4).max(65_536));
        (rate, hrd)
    }

    /// Hands the uploaded picture to the driver as the picture at `current`,
    /// predicted from `reference` or, without one, a keyframe.
    fn submit(&mut self, current: Position, reference: Option<Position>) -> Result<(), Failed> {
        let (rate, hrd) = self.rate();
        let frame_rate = FrameRate::new(self.fps);
        let keyframe = reference.is_none();
        // A keyframe starts a sequence, which takes all the settings again.
        let settings = [
            Parameter::new(&rate),
            Parameter::new(&hrd),
            Parameter::new(&frame_rate),
        ];
        let settings: &[Parameter<'_>] = match (keyframe, self.rate_changed) {
            (true, _) => &settings[..],
            (false, true) => &settings[..2],
            (false, false) => &[],
        };
        match self.profile {
            Profile::HevcMain => {
                let sequence = self.hevc_sequence();
                let picture = self.hevc_picture(current, reference);
                let slice = self.hevc_slice(&picture, keyframe);
                let mut parameters = Vec::with_capacity(6);
                if keyframe {
                    parameters.push(Parameter::new(&sequence));
                }
                parameters.extend_from_slice(settings);
                parameters.push(Parameter::new(&picture));
                parameters.push(Parameter::new(&slice));
                self.encoder.encode(&parameters, &mut self.raw)
            }
            _ => {
                let sequence = self.h264_sequence();
                let picture = self.h264_picture(current, reference);
                let slice = self.h264_slice(&picture, current, keyframe);
                let mut parameters = Vec::with_capacity(6);
                if keyframe {
                    parameters.push(Parameter::new(&sequence));
                }
                parameters.extend_from_slice(settings);
                parameters.push(Parameter::new(&picture));
                parameters.push(Parameter::new(&slice));
                self.encoder.encode(&parameters, &mut self.raw)
            }
        }
    }

    fn h264_sequence(&self) -> va::SequenceH264 {
        use va::{h264_sequence as bits, h264_vui as vui};
        let mut sequence = va::SequenceH264::default();
        sequence.level_idc = self.level;
        sequence.intra_period = self.gop;
        sequence.intra_idr_period = self.gop;
        // No B pictures.
        sequence.ip_period = 1;
        sequence.bits_per_second = self.bitrate_bps;
        sequence.max_num_ref_frames = 1;
        sequence.width_in_mbs = (self.coded.0 / BLOCK) as u16;
        sequence.height_in_mbs = (self.coded.1 / BLOCK) as u16;
        // Frame numbers and picture order counts of eight bits.
        sequence.seq_fields = bits::CHROMA_420
            | 1 << bits::FRAMES_ONLY
            | 1 << bits::DIRECT_8X8
            | 4 << bits::FRAME_NUM_BITS
            | 0 << bits::POC_TYPE
            | 4 << bits::POC_LSB_BITS;
        if self.coded != self.visible {
            sequence.frame_cropping_flag = 1;
            sequence.frame_crop_right_offset = (self.coded.0 - self.visible.0) / 2;
            sequence.frame_crop_bottom_offset = (self.coded.1 - self.visible.1) / 2;
        }
        sequence.vui_parameters_present_flag = 1;
        sequence.vui_fields = 1 << vui::TIMING
            | 1 << vui::FIXED_FRAME_RATE
            | 1 << vui::RESTRICTION
            | 1 << vui::MV_OVER_EDGES
            | 15 << vui::MV_LENGTH_HORIZONTAL
            | 15 << vui::MV_LENGTH_VERTICAL;
        // Two ticks a frame.
        sequence.num_units_in_tick = 1;
        sequence.time_scale = self.fps * 2;
        sequence
    }

    fn h264_picture(
        &self,
        current: Position,
        reference: Option<Position>,
    ) -> va::PictureParametersH264 {
        use va::h264_picture as bits;
        let picture = |at: Position, flags| {
            let surface = self.encoder.reconstructed(at.slot);
            PictureH264::new(surface, at.frame_num, flags, at.order_count)
        };
        let mut parameters = va::PictureParametersH264::default();
        parameters.current = picture(current, 0);
        parameters.references = [PictureH264::NONE; 16];
        if let Some(reference) = reference {
            parameters.references[0] = picture(reference, va::H264_SHORT_TERM);
        }
        parameters.coded_buffer = self.encoder.coded_buffer();
        parameters.frame_num = current.frame_num as u16;
        parameters.pic_init_qp = 26;
        let cabac = u32::from(self.profile != Profile::ConstrainedBaseline);
        let transform_8x8 = u32::from(self.profile == Profile::High);
        parameters.pic_fields = u32::from(reference.is_none()) << bits::IDR
            | 1 << bits::REFERENCE
            | cabac << bits::CABAC
            | transform_8x8 << bits::TRANSFORM_8X8
            | 1 << bits::DEBLOCKING_CONTROL;
        parameters
    }

    /// One slice for the whole picture.
    fn h264_slice(
        &self,
        picture: &va::PictureParametersH264,
        current: Position,
        keyframe: bool,
    ) -> va::SliceH264 {
        let mut slice = va::SliceH264::default();
        slice.num_macroblocks = self.coded.0 / BLOCK * (self.coded.1 / BLOCK);
        slice.macroblock_info = va::INVALID_ID;
        slice.slice_type = if keyframe { 2 } else { 0 };
        slice.idr_pic_id = self.idr_id;
        slice.pic_order_cnt_lsb = (current.order_count & 0xff) as u16;
        slice.list0 = [PictureH264::NONE; 32];
        slice.list1 = [PictureH264::NONE; 32];
        if !keyframe {
            slice.list0[0] = picture.references[0];
        }
        slice
    }

    fn hevc_sequence(&self) -> va::SequenceHevc {
        use va::{hevc_sequence as bits, hevc_vui as vui};
        let mut sequence = va::SequenceHevc::default();
        // Main.
        sequence.general_profile_idc = 1;
        sequence.general_level_idc = self.level;
        sequence.intra_period = self.gop;
        sequence.intra_idr_period = self.gop;
        // No B pictures.
        sequence.ip_period = 1;
        sequence.bits_per_second = self.bitrate_bps;
        sequence.width = self.coded.0 as u16;
        sequence.height = self.coded.1 as u16;
        sequence.seq_fields = bits::CHROMA_420 | 1 << bits::LOW_DELAY;
        // Coding blocks from 8 to 64 and transforms from 4 to 32.
        sequence.log2_min_luma_coding_block_size_minus3 = 0;
        sequence.log2_diff_max_min_luma_coding_block_size = 3;
        sequence.log2_min_transform_block_size_minus2 = 0;
        sequence.log2_diff_max_min_transform_block_size = 3;
        sequence.max_transform_hierarchy_depth_inter = 2;
        sequence.max_transform_hierarchy_depth_intra = 2;
        sequence.vui_parameters_present_flag = 1;
        sequence.vui_fields = 1 << vui::TIMING;
        sequence.vui_num_units_in_tick = 1;
        sequence.vui_time_scale = self.fps;
        sequence
    }

    fn hevc_picture(
        &self,
        current: Position,
        reference: Option<Position>,
    ) -> va::PictureParametersHevc {
        use va::hevc_picture as bits;
        let picture = |at: Position, flags| {
            PictureHevc::new(self.encoder.reconstructed(at.slot), at.order_count, flags)
        };
        let keyframe = reference.is_none();
        let mut parameters = va::PictureParametersHevc::default();
        parameters.current = picture(current, 0);
        parameters.references = [PictureHevc::NONE; 15];
        if let Some(reference) = reference {
            parameters.references[0] = picture(reference, va::HEVC_BEFORE);
        }
        parameters.coded_buffer = self.encoder.coded_buffer();
        // No picture to take motion vectors from.
        parameters.collocated_ref_pic_index = 0xff;
        parameters.pic_init_qp = 26;
        parameters.diff_cu_qp_delta_depth = 3;
        // IDR_W_RADL or TRAIL_R.
        parameters.nal_unit_type = if keyframe { 19 } else { 1 };
        let coding_type = if keyframe { 1 } else { 2 };
        parameters.pic_fields = u32::from(keyframe) << bits::IDR
            | coding_type << bits::CODING_TYPE
            | 1 << bits::REFERENCE
            | 1 << bits::CU_QP_DELTA
            | 1 << bits::FILTER_ACROSS_SLICES;
        parameters
    }

    /// One slice for the whole picture.
    fn hevc_slice(&self, picture: &va::PictureParametersHevc, keyframe: bool) -> va::SliceHevc {
        use va::hevc_slice as bits;
        let mut slice = va::SliceHevc::default();
        slice.num_ctu_in_slice =
            self.coded.0.div_ceil(CODING_TREE_BLOCK) * self.coded.1.div_ceil(CODING_TREE_BLOCK);
        slice.slice_type = if keyframe { 2 } else { 1 };
        slice.max_num_merge_cand = 5;
        slice.slice_fields = 1 << bits::LAST | 1 << bits::FILTER_ACROSS_SLICES;
        slice.list0 = [PictureHevc::NONE; 15];
        slice.list1 = [PictureHevc::NONE; 15];
        if !keyframe {
            slice.list0[0] = picture.references[0];
        }
        slice
    }
}

/// Copies a picture into a surface, weaving the two chroma planes into one.
fn fill(picture: &I420, surface: Nv12<'_>) {
    let Nv12 {
        data,
        y_offset,
        y_pitch,
        uv_offset,
        uv_pitch,
        width,
        height,
    } = surface;
    let rows = picture.y().chunks_exact(picture.y_stride());
    for (row, from) in rows.take(height).enumerate() {
        data[y_offset + row * y_pitch..][..width].copy_from_slice(&from[..width]);
    }
    let u = picture.u().chunks_exact(picture.uv_stride());
    let v = picture.v().chunks_exact(picture.uv_stride());
    for (row, (u, v)) in u.zip(v).take(height / 2).enumerate() {
        let to = &mut data[uv_offset + row * uv_pitch..][..width];
        for ((to, &u), &v) in to.as_chunks_mut::<2>().0.iter_mut().zip(u).zip(v) {
            *to = [u, v];
        }
    }
}

impl Vaapi {
    /// Encodes what [`Self::picture`] holds into [`Self::output`], and says
    /// whether it came out as a keyframe.
    fn encode_picture(&mut self) -> Result<bool, EncodeError> {
        self.output.clear();
        let picture = &self.picture;
        self.encoder
            .upload(|surface| fill(picture, surface))
            .map_err(failed)?;

        let h264 = self.profile.codec() == Codec::H264;
        let reference = self
            .reference
            .filter(|_| !self.keyframe_wanted && self.since_keyframe < self.gop);
        let current = match reference {
            Some(reference) => Position {
                frame_num: (reference.frame_num + 1) & 0xff,
                // H.264 counts fields, of which a frame is two.
                order_count: reference.order_count + if h264 { 2 } else { 1 },
                slot: reference.slot ^ 1,
            },
            None => Position {
                frame_num: 0,
                order_count: 0,
                slot: 0,
            },
        };
        if reference.is_none() {
            self.idr_id = self.idr_id.wrapping_add(1);
        }
        // Whatever goes wrong from here on, the driver may have moved on, so
        // the next picture starts afresh.
        let predicted_from = self.reference.take();
        self.submit(current, reference).map_err(failed)?;
        let format = match self.profile {
            Profile::HevcMain => Format::Hevc,
            profile => Format::H264 {
                constrained: profile == Profile::ConstrainedBaseline,
            },
        };
        let unit = stream::assemble(format, &mut self.raw, &mut self.sets, &mut self.output)
            .map_err(EncodeError::Output)?;
        self.rate_changed = false;

        if unit.keyframe {
            self.keyframe_wanted = false;
            self.refused = 0;
            self.since_keyframe = 1;
            // Asked for or not, the counts start again here.
            self.reference = Some(Position {
                frame_num: 0,
                order_count: 0,
                slot: current.slot,
            });
            if let Some(bits) = unit.order_count_bits {
                self.gop =
                    GOP_LENGTH.min((1u32 << bits.min(31)).saturating_sub(WRAP_MARGIN).max(1));
            }
        } else {
            if reference.is_none() {
                // The driver went on from the picture before instead.
                if predicted_from.is_none() {
                    return Err(EncodeError::Output(
                        "the driver did not start with a keyframe",
                    ));
                }
                self.refused += 1;
            }
            self.since_keyframe += 1;
            self.reference = Some(current);
            if self.refused >= KEYFRAMES_REFUSED {
                return Err(EncodeError::Output(
                    "the driver does not make keyframes when asked",
                ));
            }
        }
        Ok(unit.keyframe)
    }
}

impl BackendEncoder for Vaapi {
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError> {
        // Held until it is met, so a frame that fails does not lose it.
        self.keyframe_wanted |= force_keyframe;
        self.output.clear();
        self.picture.load(frame).map_err(EncodeError::Frame)?;
        self.encode_picture().map(Some)
    }

    fn output(&self) -> &[u8] {
        &self.output
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), EncodeError> {
        let bitrate_bps = clamp_bitrate(bitrate_bps);
        self.rate_changed |= bitrate_bps != self.bitrate_bps;
        self.bitrate_bps = bitrate_bps;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_allow_the_picture() {
        assert_eq!(h264_level(1280, 720, 60), Some(41));
        assert_eq!(h264_level(1920, 1088, 30), Some(41));
        assert_eq!(h264_level(1920, 1088, 60), Some(42));
        assert_eq!(h264_level(2560, 1440, 60), Some(51));
        assert_eq!(h264_level(3840, 2160, 60), Some(52));
        assert_eq!(h264_level(4096, 2304, 60), Some(52));
        // Faster than the level allows, but no larger.
        assert_eq!(h264_level(4096, 2304, 240), Some(52));
        assert_eq!(h264_level(4096, 2320, 30), None);

        assert_eq!(hevc_level(1920, 1088, 60), Some(123));
        assert_eq!(hevc_level(2560, 1440, 60), Some(150));
        assert_eq!(hevc_level(3840, 2160, 60), Some(153));
        assert_eq!(hevc_level(3840, 2160, 120), Some(156));
        assert_eq!(hevc_level(4096, 2176, 240), Some(156));
        assert_eq!(hevc_level(4096, 2192, 30), None);
    }

    #[test]
    fn sizes_are_the_drivers_within_the_levels() {
        let abilities = Abilities {
            formats: va::RT_FORMAT_YUV420,
            rate_control: va::RATE_CONTROL_CBR,
            packed_headers: 0,
            max_size: Some((4096, 4096)),
        };
        // What the M5 says.
        let surfaces = va::Sizes {
            min_width: Some(320),
            min_height: Some(240),
            max_width: Some(4096),
            max_height: Some(4096),
        };
        let h264 = sizes(Profile::High, &abilities, &surfaces);
        assert_eq!((h264.min, h264.max), ((320, 240), (4096, 4096)));
        let hevc = sizes(Profile::HevcMain, &abilities, &surfaces);
        assert_eq!(hevc.max_pixels, 8_912_896);

        let allowed = |sizes, width: u32, height: u32| {
            let coded = (width.next_multiple_of(16), height.next_multiple_of(16));
            allowed(sizes, (width, height), coded).is_ok()
        };
        // As the M5 was found to behave.
        for (width, height, in_h264, in_hevc) in [
            (320, 240, true, true),
            (318, 240, false, false),
            (320, 238, false, false),
            (3840, 2160, true, true),
            (4096, 2176, true, true),
            (4096, 2192, true, false),
            (4090, 2178, true, false),
            (4096, 2304, true, false),
            (4096, 2320, false, false),
            (4098, 1080, false, false),
            (1080, 4098, false, false),
        ] {
            assert_eq!(allowed(&h264, width, height), in_h264, "{width}x{height}");
            assert_eq!(allowed(&hevc, width, height), in_hevc, "{width}x{height}");
        }

        // A driver that says nothing is held to the level alone.
        let silent = sizes(
            Profile::HevcMain,
            &Abilities {
                max_size: None,
                ..abilities
            },
            &va::Sizes::default(),
        );
        assert_eq!((silent.min, silent.max), ((16, 16), (8432, 8432)));
    }

    #[test]
    fn a_lower_profile_stands_in_for_a_higher_one() {
        let mut config = EncoderConfig {
            codec: Codec::H264,
            width: 64,
            height: 64,
            fps: 30,
            bitrate_bps: 1_000_000,
            h264_profile_idc: 66,
            h264_profile_iop: 0,
            hdr: false,
        };
        assert_eq!(Profile::candidates(&config), [Profile::ConstrainedBaseline]);
        config.h264_profile_idc = 77;
        assert_eq!(Profile::candidates(&config)[0], Profile::Main);
        config.h264_profile_idc = 0;
        assert_eq!(Profile::candidates(&config)[0], Profile::High);
        config.codec = Codec::H265;
        assert_eq!(Profile::candidates(&config), [Profile::HevcMain]);
    }

    #[test]
    fn a_picture_is_woven_into_a_padded_surface() {
        let mut picture = I420::new(4, 2);
        let [y, u, v] = picture.planes_mut();
        y[..4].copy_from_slice(&[1, 2, 3, 4]);
        y[16..20].copy_from_slice(&[5, 6, 7, 8]);
        u[..2].copy_from_slice(&[10, 11]);
        v[..2].copy_from_slice(&[20, 21]);

        let mut data = [0xee; 24];
        fill(
            &picture,
            Nv12 {
                data: &mut data,
                y_offset: 1,
                y_pitch: 6,
                uv_offset: 14,
                uv_pitch: 8,
                width: 4,
                height: 2,
            },
        );
        let e = 0xee;
        assert_eq!(
            data,
            [
                e, 1, 2, 3, 4, e, e, 5, 6, 7, 8, e, e, e, 10, 20, 11, 21, e, e, e, e, e, e
            ]
        );
    }
}
