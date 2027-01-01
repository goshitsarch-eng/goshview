//! Decoding for the viewer. H.264 is decoded on the GPU where that works,
//! through VA-API, VideoToolbox or Media Foundation. Both codecs also have
//! bundled CPU decoders. H.264 uses OpenH264 first when installed.

use nc_common::{ChromaFormat, PlaneIndex, decode::DecodeError as PortableError};
use std::error::Error;
use std::fmt;

pub use goshview_media::Codec;

use yuv::{
    YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage, YuvRange, YuvStandardMatrix,
    yuv_nv12_to_bgra, yuv420_to_bgra,
};

use crate::ffi::openh264_decode::{self, Failure, Planes};
use crate::{hardware, hardware_hevc};

/// Why nothing could be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// libopenh264 is missing or will not start a decoder.
    Unavailable,
    /// The stream is damaged or incomplete, with the library's state bits.
    /// Decoding recovers at the next keyframe.
    Stream(i32),
    /// The library returned a picture that makes no sense.
    Picture,
    /// The next decoder or codec should be tried.
    Unsupported,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("libopenh264 is needed to show the video"),
            Self::Stream(state) => write!(f, "the video stream is damaged (state {state:#x})"),
            Self::Picture => f.write_str("the decoder returned an impossible picture"),
            Self::Unsupported => f.write_str("the selected decoder cannot show this video"),
        }
    }
}

impl Error for DecodeError {}

impl From<Failure> for DecodeError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::State(state) => Self::Stream(state),
            Failure::Picture => Self::Picture,
        }
    }
}

/// A decoded picture: BT.709 limited range 4:2:0, borrowed from the decoder.
#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    width: usize,
    height: usize,
    y: &'a [u8],
    y_stride: usize,
    chroma: Chroma<'a>,
}

/// The two chroma planes, as the decoder that made them lays them out.
#[derive(Debug, Clone, Copy)]
enum Chroma<'a> {
    /// I420: all of U, then all of V.
    Planar {
        u: &'a [u8],
        v: &'a [u8],
        stride: usize,
    },
    /// NV12: U and V taking turns. Unlike I420's, its rows and luma's are all
    /// whole, the last included: the converter passes over a short one.
    Interleaved { uv: &'a [u8], stride: usize },
}

impl<'a> Picture<'a> {
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// The rows of luma, `width` long.
    pub fn y_rows(&self) -> impl Iterator<Item = &'a [u8]> {
        let width = self.width;
        self.y
            .chunks(self.y_stride)
            .take(self.height)
            .map(move |row| &row[..width])
    }

    /// Writes the chroma to `u` and `v`, each half as wide and half as high as
    /// the picture, rounded up, with no padding.
    pub fn chroma(&self, u: &mut Vec<u8>, v: &mut Vec<u8>) {
        let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
        u.clear();
        v.clear();
        match self.chroma {
            Chroma::Planar {
                u: from_u,
                v: from_v,
                stride,
            } => {
                for (from, to) in [(from_u, u), (from_v, v)] {
                    for row in from.chunks(stride).take(height) {
                        to.extend_from_slice(&row[..width]);
                    }
                }
            }
            Chroma::Interleaved { uv, stride } => {
                for row in uv.chunks(stride).take(height) {
                    for pair in row[..2 * width].as_chunks::<2>().0 {
                        u.push(pair[0]);
                        v.push(pair[1]);
                    }
                }
            }
        }
    }

    /// Whether the picture differs from the one `last` was last filled from,
    /// which it then replaces. A still screen is often sent over and over, and
    /// looking costs far less than converting and drawing it again.
    pub fn differs_from(&self, last: &mut Vec<u8>) -> bool {
        let chroma_width = self.width.div_ceil(2);
        let (first, second, stride, length) = match self.chroma {
            Chroma::Planar { u, v, stride } => (u, Some(v), stride, chroma_width),
            Chroma::Interleaved { uv, stride } => (uv, None, stride, 2 * chroma_width),
        };
        let chroma = move |plane: &'a [u8]| {
            let rows = plane.chunks(stride).take(self.height.div_ceil(2));
            rows.map(move |row| &row[..length])
        };
        let size = [self.width as u32, self.height as u32].map(u32::to_le_bytes);
        let all = || {
            std::iter::once(size.as_flattened())
                .chain(self.y_rows())
                .chain(chroma(first))
                .chain(second.into_iter().flat_map(chroma))
        };
        let mut rest = last.as_slice();
        let same = all().all(|row| rest.strip_prefix(row).map(|after| rest = after).is_some())
            && rest.is_empty();
        if !same {
            last.clear();
            all().for_each(|row| last.extend_from_slice(row));
        }
        !same
    }

    /// Writes the picture to `out` as packed blue, green, red and opaque
    /// alpha, `width * height * 4` bytes.
    pub fn to_bgra(&self, out: &mut Vec<u8>) {
        let (width, height) = (self.width as u32, self.height as u32);
        out.resize(self.width * self.height * 4, 0);
        let (stride, range, matrix) = (width * 4, YuvRange::Limited, YuvStandardMatrix::Bt709);
        let converted = match self.chroma {
            Chroma::Planar {
                u,
                v,
                stride: chroma_stride,
            } => yuv420_to_bgra(
                &YuvPlanarImage {
                    y_plane: self.y,
                    y_stride: self.y_stride as u32,
                    u_plane: u,
                    u_stride: chroma_stride as u32,
                    v_plane: v,
                    v_stride: chroma_stride as u32,
                    width,
                    height,
                },
                out,
                stride,
                range,
                matrix,
            ),
            Chroma::Interleaved {
                uv,
                stride: chroma_stride,
            } => yuv_nv12_to_bgra(
                &YuvBiPlanarImage {
                    y_plane: self.y,
                    y_stride: self.y_stride as u32,
                    uv_plane: uv,
                    uv_stride: chroma_stride as u32,
                    width,
                    height,
                },
                out,
                stride,
                range,
                matrix,
                YuvConversionMode::Balanced,
            ),
        };
        // The decoders check their planes before they hand a picture out.
        converted.expect("the planes match the picture's size");
    }
}

impl<'a> From<Planes<'a>> for Picture<'a> {
    fn from(planes: Planes<'a>) -> Self {
        Self {
            width: planes.width,
            height: planes.height,
            y: planes.y,
            y_stride: planes.y_stride,
            chroma: Chroma::Planar {
                u: planes.u,
                v: planes.v,
                stride: planes.uv_stride,
            },
        }
    }
}

/// A decoder for one stream.
///
/// It decodes on the GPU where the system offers to. A stream the GPU turns out not
/// to manage is handed to OpenH264 for good.
///
/// Pictures of Constrained Baseline streams come out as their access units go
/// in. Under OpenH264, Main and High streams come out one behind, so a viewer
/// that cares about delay should offer Constrained Baseline.
pub struct Decoder(Backend);

enum Backend {
    Hardware(Box<hardware::Decoder>, bool),
    SoftwareHevc(nc_hevc::Decoder),
    SoftwareAvc(Box<nc_h264::Decoder>),
    Software(openh264_decode::Decoder),
    Hevc(Box<hardware_hevc::Decoder>),
}

fn portable_error(error: PortableError) -> DecodeError {
    match error {
        PortableError::Unsupported(_)
        | PortableError::LimitExceeded(_)
        | PortableError::InvalidData(_) => DecodeError::Unsupported,
        _ => DecodeError::Stream(0),
    }
}

fn portable_picture(
    frame: Option<nc_common::ShownPicture<'_>>,
) -> Result<Option<Picture<'_>>, DecodeError> {
    let Some(frame) = frame else {
        return Ok(None);
    };
    let [y, u, v] = PlaneIndex::ALL.map(|plane| frame.plane(plane));
    if frame.chroma_format() != ChromaFormat::Yuv420 || u.stride() != v.stride() {
        return Err(DecodeError::Unsupported);
    }
    Ok(Some(Picture {
        width: frame.width(),
        height: frame.height(),
        y: y.data(),
        y_stride: y.stride(),
        chroma: Chroma::Planar {
            u: u.data(),
            v: v.data(),
            stride: u.stride(),
        },
    }))
}

fn limits() -> nc_common::DecodeLimits {
    nc_common::DecodeLimits {
        memory: Some(512 * 1024 * 1024),
        ..Default::default()
    }
}

pub fn hardware_available(codec: Codec) -> bool {
    std::env::var_os(SOFTWARE_ONLY).is_none()
        && match codec {
            Codec::H265 => hardware_hevc::available(),
            Codec::H264 => hardware::available(),
        }
}

/// Whether the system offers hardware HEVC decoding.
pub fn decodes_h265() -> bool {
    hardware_available(Codec::H265)
}

/// Set to anything, it keeps [`Decoder::new`] off the GPU.
pub const SOFTWARE_ONLY: &str = "GOSHVIEW_SOFTWARE_DECODE";

impl Decoder {
    pub fn new() -> Result<Self, DecodeError> {
        if std::env::var_os(SOFTWARE_ONLY).is_none()
            && let Some(decoder) = hardware::Decoder::new()
        {
            return Ok(Self(Backend::Hardware(Box::new(decoder), true)));
        }
        Self::software_for(Codec::H264)
    }

    /// A decoder for streams of `codec`.
    pub fn for_codec(codec: Codec) -> Result<Self, DecodeError> {
        match codec {
            Codec::H264 => Self::new(),
            Codec::H265 => Self::hardware_only(codec).or_else(|_| Self::software_for(codec)),
        }
    }

    /// Never silently cross from GPU to CPU during a negotiated call.
    pub fn hardware_only(codec: Codec) -> Result<Self, DecodeError> {
        if std::env::var_os(SOFTWARE_ONLY).is_some() {
            return Err(DecodeError::Unsupported);
        }
        match codec {
            Codec::H264 => hardware::Decoder::new().map(|d| Backend::Hardware(Box::new(d), false)),
            Codec::H265 => hardware_hevc::Decoder::new().map(|d| Backend::Hevc(Box::new(d))),
        }
        .map(Self)
        .ok_or(DecodeError::Unsupported)
    }

    pub fn software_for(codec: Codec) -> Result<Self, DecodeError> {
        match codec {
            Codec::H264 => Ok(Self::software().unwrap_or_else(|_| Self::portable_avc())),
            Codec::H265 => {
                let mut decoder = nc_hevc::Decoder::new();
                decoder.set_limits(limits());
                Ok(Self(Backend::SoftwareHevc(decoder)))
            }
        }
    }

    fn portable_avc() -> Self {
        let mut decoder = Box::new(nc_h264::Decoder::new());
        decoder.set_limits(limits());
        Self(Backend::SoftwareAvc(decoder))
    }

    /// A decoder that does not touch the GPU.
    pub fn software() -> Result<Self, DecodeError> {
        openh264_decode::Decoder::new()
            .map(|decoder| Self(Backend::Software(decoder)))
            .ok_or(DecodeError::Unavailable)
    }

    /// Whether pictures are being decoded on the GPU.
    pub fn is_hardware(&self) -> bool {
        matches!(self.0, Backend::Hardware(..) | Backend::Hevc(_))
    }

    /// Forgets a damaged stream, to start again at a keyframe.
    pub fn reset(&mut self) -> Result<(), DecodeError> {
        match &mut self.0 {
            Backend::Hardware(decoder, _) => decoder.reset(),
            Backend::SoftwareHevc(decoder) => decoder.restart(),
            Backend::SoftwareAvc(decoder) => decoder.restart(),
            Backend::Hevc(decoder) => decoder.reset(),
            // A decoder that failed is not trusted to carry on.
            Backend::Software(_) => *self = Self::software_for(Codec::H264)?,
        }
        Ok(())
    }

    /// Takes the next access unit, in Annex B form, and returns a picture if
    /// one is ready.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture<'_>>, DecodeError> {
        if let Backend::Hardware(decoder, automatic) = &mut self.0 {
            match decoder.decode(access_unit) {
                Ok(false) => return Ok(None),
                Ok(true) => {}
                Err(hardware::Error::Damaged) => return Err(DecodeError::Stream(0)),
                Err(hardware::Error::Unable(why)) => {
                    if !*automatic {
                        return Err(DecodeError::Unsupported);
                    }
                    eprintln!("goshview: decoding in software from here on: {why}");
                    // A keyframe decodes at once; anything else is an error
                    // here, which has the viewer ask for a keyframe.
                    *self = Self::software_for(Codec::H264)?;
                }
            }
        }
        if let Backend::Hevc(decoder) = &mut self.0 {
            match decoder.decode(access_unit) {
                Ok(false) => return Ok(None),
                Ok(true) => {}
                Err(hardware::Error::Damaged) => return Err(DecodeError::Stream(0)),
                Err(hardware::Error::Unable(why)) => {
                    eprintln!("goshview: H.265 cannot be decoded here: {why}");
                    return Err(DecodeError::Unsupported);
                }
            }
        }
        let frame = match &mut self.0 {
            Backend::Hardware(decoder, _) => &decoder.frame,
            Backend::SoftwareHevc(decoder) => {
                decoder.decode_shown(access_unit).map_err(portable_error)?;
                return portable_picture(decoder.shown());
            }
            Backend::SoftwareAvc(decoder) => {
                decoder.decode_shown(access_unit).map_err(portable_error)?;
                return portable_picture(decoder.shown());
            }
            Backend::Hevc(decoder) => &decoder.frame,
            Backend::Software(decoder) => {
                return Ok(decoder.decode(access_unit)?.map(Picture::from));
            }
        };
        Ok(Some(Picture {
            width: frame.width,
            height: frame.height,
            y: &frame.y,
            y_stride: frame.width,
            chroma: Chroma::Interleaved {
                uv: &frame.uv,
                stride: frame.width,
            },
        }))
    }

    /// A picture still held back, once the stream has ended.
    pub fn flush(&mut self) -> Result<Option<Picture<'_>>, DecodeError> {
        match &mut self.0 {
            Backend::Hardware(..) | Backend::Hevc(_) => Ok(None),
            Backend::SoftwareAvc(decoder) => {
                decoder.flush();
                decoder.next_shown();
                portable_picture(decoder.shown())
            }
            Backend::SoftwareHevc(decoder) => {
                decoder.flush().map_err(portable_error)?;
                decoder.next_shown();
                portable_picture(decoder.shown())
            }
            Backend::Software(decoder) => Ok(decoder.flush()?.map(Picture::from)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_avc_decodes_without_a_system_codec() {
        let mut decoder = Decoder::portable_avc();
        let mut data = include_bytes!("../tests/data/pictures.units").as_slice();
        let mut count = 0;
        while let Some((length, rest)) = data.split_first_chunk::<4>() {
            let (unit, tail) = rest.split_at(u32::from_be_bytes(*length) as usize);
            if let Some(frame) = decoder.decode(unit).unwrap() {
                assert_eq!((frame.width(), frame.height()), (130, 98));
                count += 1;
            }
            data = tail;
        }
        count += usize::from(decoder.flush().unwrap().is_some());
        assert_eq!(count, 5);
    }

    /// BT.709 limited range in fixed point. Luma below black counts as black.
    fn reference(y: u8, u: u8, v: u8) -> [u8; 4] {
        let c = i32::from(y.saturating_sub(16));
        let (d, e) = (i32::from(u) - 128, i32::from(v) - 128);
        let channel = |part: i32| ((298 * c + part + 128) >> 8).clamp(0, 255) as u8;
        [
            channel(541 * d),
            channel(-55 * d - 136 * e),
            channel(459 * e),
            255,
        ]
    }

    /// Bytes that cover the range without any order to them.
    fn noise(length: usize, seed: &mut u32) -> Vec<u8> {
        (0..length)
            .map(|_| {
                *seed = seed.wrapping_mul(48271) % 0x7fff_ffff;
                (*seed >> 8) as u8
            })
            .collect()
    }

    #[test]
    fn a_picture_differs_only_when_something_seen_does() {
        // 4 by 2 pixels in rows of 6, padding included, with NV12 chroma.
        let mut y = [1u8; 12];
        let mut uv = [2u8; 6];
        let mut last = Vec::new();
        let differs = |y: &[u8], uv: &[u8], last: &mut Vec<u8>| {
            Picture {
                width: 4,
                height: 2,
                y,
                y_stride: 6,
                chroma: Chroma::Interleaved { uv, stride: 6 },
            }
            .differs_from(last)
        };
        assert!(differs(&y, &uv, &mut last));
        assert!(!differs(&y, &uv, &mut last));
        // Padding is not seen.
        (y[4], y[11], uv[5]) = (9, 9, 9);
        assert!(!differs(&y, &uv, &mut last));
        // The last pixel and the last chroma sample are.
        y[9] = 3;
        assert!(differs(&y, &uv, &mut last));
        assert!(!differs(&y, &uv, &mut last));
        uv[3] = 3;
        assert!(differs(&y, &uv, &mut last));
        assert!(!differs(&y, &uv, &mut last));
    }

    /// Both layouts, odd sizes, padded rows and planes that stop right after
    /// their last pixel all give the colours of the plain formula.
    #[test]
    fn conversion_matches_the_formula() {
        let mut seed = 7;
        for (width, height) in [(2, 2), (17, 9), (64, 36), (127, 71), (1918, 1078)] {
            let (cw, ch) = (usize::div_ceil(width, 2), usize::div_ceil(height, 2));
            let (ys, cs) = (width + 5, cw + 3);
            let y = noise(ys * (height - 1) + width, &mut seed);
            let u = noise(cs * (ch - 1) + cw, &mut seed);
            let v = noise(cs * (ch - 1) + cw, &mut seed);
            // NV12 comes in whole rows.
            let mut whole_y = y.clone();
            whole_y.resize(ys * height, 0);
            let mut uv = vec![0; 2 * cs * ch];
            for row in 0..ch {
                for column in 0..cw {
                    uv[2 * (cs * row + column)] = u[cs * row + column];
                    uv[2 * (cs * row + column) + 1] = v[cs * row + column];
                }
            }
            for chroma in [
                Chroma::Planar {
                    u: &u,
                    v: &v,
                    stride: cs,
                },
                Chroma::Interleaved {
                    uv: &uv,
                    stride: 2 * cs,
                },
            ] {
                let picture = Picture {
                    width,
                    height,
                    y: match chroma {
                        Chroma::Planar { .. } => &y,
                        Chroma::Interleaved { .. } => &whole_y,
                    },
                    y_stride: ys,
                    chroma,
                };
                let mut bgra = Vec::new();
                picture.to_bgra(&mut bgra);
                assert_eq!(bgra.len(), width * height * 4);
                let mut worst = 0;
                for row in 0..height {
                    for column in 0..width {
                        let at = cs * (row / 2) + column / 2;
                        let wanted = reference(y[ys * row + column], u[at], v[at]);
                        let got = &bgra[4 * (width * row + column)..][..4];
                        for (got, wanted) in got.iter().zip(wanted) {
                            worst = worst.max(got.abs_diff(wanted));
                        }
                    }
                }
                assert!(worst <= 2, "off by {worst} at {width}x{height}, {chroma:?}");

                let (mut got_u, mut got_v) = (Vec::new(), Vec::new());
                picture.chroma(&mut got_u, &mut got_v);
                let packed = |plane: &[u8]| -> Vec<u8> {
                    plane
                        .chunks(cs)
                        .flat_map(|row| &row[..cw])
                        .copied()
                        .collect()
                };
                assert_eq!((got_u, got_v), (packed(&u), packed(&v)));
            }
        }
    }
}
