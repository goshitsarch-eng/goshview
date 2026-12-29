//! H.264 decoding for the viewer, with OpenH264.

use std::error::Error;
use std::fmt;

use crate::ffi::openh264_decode::{self, Failure, Planes};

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
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("libopenh264 is needed to show the video"),
            Self::Stream(state) => write!(f, "the video stream is damaged (state {state:#x})"),
            Self::Picture => f.write_str("the decoder returned an impossible picture"),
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
pub struct Picture<'a>(Planes<'a>);

impl<'a> Picture<'a> {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    /// The rows of luma, `width` long.
    pub fn y_rows(&self) -> impl Iterator<Item = &'a [u8]> {
        let width = self.0.width;
        self.0
            .y
            .chunks(self.0.y_stride)
            .map(move |row| &row[..width])
    }

    /// The rows of each chroma plane, half as wide and half as many.
    pub fn uv_rows(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> {
        let width = self.0.width.div_ceil(2);
        let rows = move |plane: &'a [u8], stride: usize| {
            plane.chunks(stride).map(move |row| &row[..width])
        };
        rows(self.0.u, self.0.uv_stride).zip(rows(self.0.v, self.0.uv_stride))
    }

    /// Writes the picture to `out` as packed blue, green, red and opaque
    /// alpha, `width * height * 4` bytes.
    pub fn to_bgra(&self, out: &mut Vec<u8>) {
        let width = self.0.width;
        out.resize(width * self.0.height * 4, 0);
        let mut chroma = self.uv_rows();
        let mut current: (&[u8], &[u8]) = (&[], &[]);
        for (row, (luma, pixels)) in self
            .y_rows()
            .zip(out.chunks_exact_mut(width * 4))
            .enumerate()
        {
            if row % 2 == 0
                && let Some(next) = chroma.next()
            {
                current = next;
            }
            for ((luma, pixels), (u, v)) in luma
                .chunks(2)
                .zip(pixels.chunks_mut(8))
                .zip(current.0.iter().zip(current.1))
            {
                let (d, e) = (i32::from(*u) - 128, i32::from(*v) - 128);
                let (red, green, blue) = (459 * e, -55 * d - 136 * e, 541 * d);
                for (y, pixel) in luma.iter().zip(pixels.as_chunks_mut::<4>().0) {
                    let c = 298 * (i32::from(*y) - 16) + 128;
                    let channel = |part: i32| ((c + part) >> 8).clamp(0, 255) as u8;
                    *pixel = [channel(blue), channel(green), channel(red), 255];
                }
            }
        }
    }
}

/// An H.264 decoder for one stream.
///
/// Pictures of Constrained Baseline streams come out as their access units go
/// in. Main and High streams come out one behind, so a viewer that cares about
/// delay should offer Constrained Baseline.
pub struct Decoder(openh264_decode::Decoder);

impl Decoder {
    pub fn new() -> Result<Self, DecodeError> {
        openh264_decode::Decoder::new()
            .map(Self)
            .ok_or(DecodeError::Unavailable)
    }

    /// Takes the next access unit, in Annex B form, and returns a picture if
    /// one is ready.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Picture<'_>>, DecodeError> {
        Ok(self.0.decode(access_unit)?.map(Picture))
    }

    /// A picture still held back, once the stream has ended.
    pub fn flush(&mut self) -> Result<Option<Picture<'_>>, DecodeError> {
        Ok(self.0.flush()?.map(Picture))
    }
}
