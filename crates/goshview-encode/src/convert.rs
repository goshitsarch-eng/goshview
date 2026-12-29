//! Packed RGB frames to the I420 that software encoders take, ported from
//! `linux/src/encoder/tr_sw_csc.c`.
//!
//! The output is BT.709, limited range. Scaling is nearest neighbour, and
//! chroma is the average of each 2x2 block of output pixels.

use std::error::Error;
use std::fmt;

use goshview_media::{Frame, PixelFormat, Pixels};

/// Why a frame could not be converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The pixels are on the GPU, which software cannot read.
    DmaBuf,
    /// The frame has no width or no height.
    Empty,
    /// The stride is shorter than a row of pixels.
    ShortStride,
    /// The buffer holds fewer than `stride * height` bytes.
    ShortData,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DmaBuf => "DMA-BUF frames cannot be read by a software encoder",
            Self::Empty => "the frame has no pixels",
            Self::ShortStride => "the stride is shorter than a row",
            Self::ShortData => "the buffer is smaller than stride times height",
        })
    }
}

impl Error for FrameError {}

/// A planar 4:2:0 picture whose rows are padded to 16 bytes.
#[derive(Debug)]
pub struct I420 {
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    /// Y, then U, then V.
    data: Vec<u8>,
    /// When scaling, the byte offsets of the two source pixels behind each
    /// pair of output columns.
    columns: Vec<[usize; 2]>,
    /// The source width `columns` was built for.
    columns_for: usize,
}

impl I420 {
    /// A picture of the given size.
    ///
    /// # Panics
    ///
    /// If either side is zero or odd.
    pub fn new(width: u32, height: u32) -> Self {
        assert!(
            width != 0 && height != 0 && width % 2 == 0 && height % 2 == 0,
            "an I420 picture needs even, non-zero sides, not {width}x{height}"
        );
        let (width, height) = (width as usize, height as usize);
        let y_stride = width.next_multiple_of(16);
        let uv_stride = (width / 2).next_multiple_of(16);
        Self {
            width,
            height,
            y_stride,
            uv_stride,
            data: vec![0; y_stride * height + 2 * uv_stride * (height / 2)],
            columns: Vec::new(),
            columns_for: 0,
        }
    }

    pub fn width(&self) -> u32 {
        self.width as u32
    }

    pub fn height(&self) -> u32 {
        self.height as u32
    }

    /// Bytes from one luma row to the next.
    pub fn y_stride(&self) -> usize {
        self.y_stride
    }

    /// Bytes from one chroma row to the next.
    pub fn uv_stride(&self) -> usize {
        self.uv_stride
    }

    pub fn y(&self) -> &[u8] {
        &self.data[..self.y_stride * self.height]
    }

    pub fn u(&self) -> &[u8] {
        let start = self.y_stride * self.height;
        &self.data[start..start + self.uv_stride * (self.height / 2)]
    }

    pub fn v(&self) -> &[u8] {
        let chroma = self.uv_stride * (self.height / 2);
        &self.data[self.y_stride * self.height + chroma..]
    }

    /// The three planes, for handing to an encoder.
    pub(crate) fn planes_mut(&mut self) -> [&mut [u8]; 3] {
        let (y, chroma) = self.data.split_at_mut(self.y_stride * self.height);
        let (u, v) = chroma.split_at_mut(self.uv_stride * (self.height / 2));
        [y, u, v]
    }

    /// Fills the picture from a frame, turning it upright and scaling it to
    /// this size. The picture is left unchanged on error.
    pub fn load(&mut self, frame: &Frame<'_>) -> Result<(), FrameError> {
        let (data, stride, format) = match frame.pixels {
            Pixels::Memory {
                data,
                stride,
                format,
            } => (data, stride, format),
            #[cfg(target_os = "linux")]
            Pixels::DmaBuf { .. } => return Err(FrameError::DmaBuf),
        };
        if frame.width == 0 || frame.height == 0 {
            return Err(FrameError::Empty);
        }
        let row = (frame.width as usize)
            .checked_mul(4)
            .ok_or(FrameError::ShortStride)?;
        // As in the C, a stride of zero means the rows are packed.
        let stride = if stride == 0 { row } else { stride as usize };
        if stride < row {
            return Err(FrameError::ShortStride);
        }
        let needed = stride
            .checked_mul(frame.height as usize)
            .ok_or(FrameError::ShortData)?;
        if data.len() < needed {
            return Err(FrameError::ShortData);
        }

        let source = Source {
            data,
            stride,
            width: frame.width as usize,
            height: frame.height as usize,
            bottom_up: frame.y_invert,
        };
        use PixelFormat as F;
        match format {
            F::Xrgb8888 | F::Argb8888 => self.convert::<Bytes<2, 1, 0>>(source),
            F::Xbgr8888 | F::Abgr8888 => self.convert::<Bytes<0, 1, 2>>(source),
            F::Bgrx8888 | F::Bgra8888 => self.convert::<Bytes<1, 2, 3>>(source),
            F::Rgbx8888 | F::Rgba8888 => self.convert::<Bytes<3, 2, 1>>(source),
            F::Xbgr2101010 | F::Abgr2101010 => self.convert::<Xbgr2101010>(source),
        }
        Ok(())
    }

    fn convert<L: Layout>(&mut self, source: Source<'_>) {
        let (width, height) = (self.width, self.height);
        let (y_stride, uv_stride) = (self.y_stride, self.uv_stride);
        let direct = source.width == width && source.height == height;
        if !direct && self.columns_for != source.width {
            let column = |x: usize| nearest(x, source.width, width) * 4;
            self.columns.clear();
            self.columns
                .extend((0..width).step_by(2).map(|x| [column(x), column(x + 1)]));
            self.columns_for = source.width;
        }

        let row = |y: usize| {
            let mut from = if direct {
                y
            } else {
                nearest(y, source.height, height)
            };
            if source.bottom_up {
                from = source.height - 1 - from;
            }
            &source.data[from * source.stride..][..source.width * 4]
        };

        let (y_plane, chroma) = self.data.split_at_mut(y_stride * height);
        let (u_plane, v_plane) = chroma.split_at_mut(uv_stride * (height / 2));
        let rows = y_plane
            .chunks_exact_mut(2 * y_stride)
            .zip(u_plane.chunks_exact_mut(uv_stride))
            .zip(v_plane.chunks_exact_mut(uv_stride));
        for (index, ((luma, u), v)) in rows.enumerate() {
            let top = row(2 * index);
            let bottom = row(2 * index + 1);
            let (luma_top, luma_bottom) = luma.split_at_mut(y_stride);
            let out = luma_top[..width]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(luma_bottom[..width].as_chunks_mut::<2>().0)
                .zip(&mut u[..width / 2])
                .zip(&mut v[..width / 2]);
            if direct {
                let pairs = top.as_chunks::<8>().0.iter().zip(bottom.as_chunks::<8>().0);
                for ((((y0, y1), u), v), (top, bottom)) in out.zip(pairs) {
                    let pixels = [
                        pixel(top, 0),
                        pixel(top, 4),
                        pixel(bottom, 0),
                        pixel(bottom, 4),
                    ];
                    block::<L>(pixels, y0, y1, u, v);
                }
            } else {
                for ((((y0, y1), u), v), &[left, right]) in out.zip(&self.columns) {
                    let pixels = [
                        pixel(top, left),
                        pixel(top, right),
                        pixel(bottom, left),
                        pixel(bottom, right),
                    ];
                    block::<L>(pixels, y0, y1, u, v);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Source<'a> {
    data: &'a [u8],
    stride: usize,
    width: usize,
    height: usize,
    bottom_up: bool,
}

/// The source index that output index `at` of `to` takes from `from`.
fn nearest(at: usize, from: usize, to: usize) -> usize {
    ((at as u64 * from as u64 / to as u64) as usize).min(from - 1)
}

#[inline(always)]
fn pixel(row: &[u8], at: usize) -> [u8; 4] {
    row[at..at + 4].try_into().expect("four bytes")
}

/// Where red, green and blue are in a four byte pixel.
trait Layout {
    fn rgb(pixel: [u8; 4]) -> [i32; 3];
}

struct Bytes<const R: usize, const G: usize, const B: usize>;

impl<const R: usize, const G: usize, const B: usize> Layout for Bytes<R, G, B> {
    #[inline(always)]
    fn rgb(pixel: [u8; 4]) -> [i32; 3] {
        [pixel[R].into(), pixel[G].into(), pixel[B].into()]
    }
}

/// Ten bits a channel, red lowest; the top eight of each are kept.
struct Xbgr2101010;

impl Layout for Xbgr2101010 {
    #[inline(always)]
    fn rgb(pixel: [u8; 4]) -> [i32; 3] {
        let word = u32::from_le_bytes(pixel);
        [2, 12, 22].map(|shift| i32::from((word >> shift) as u8))
    }
}

/// Converts a 2x2 block: top left, top right, bottom left, bottom right.
#[inline(always)]
fn block<L: Layout>(
    pixels: [[u8; 4]; 4],
    top: &mut [u8; 2],
    bottom: &mut [u8; 2],
    u: &mut u8,
    v: &mut u8,
) {
    let rgb = pixels.map(L::rgb);
    let luma = |[r, g, b]: [i32; 3]| (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
    *top = [luma(rgb[0]), luma(rgb[1])];
    *bottom = [luma(rgb[2]), luma(rgb[3])];

    let [r, g, b] = [0, 1, 2].map(|c| (rgb[0][c] + rgb[1][c] + rgb[2][c] + rgb[3][c] + 2) >> 2);
    // The C clamps both to 16..=240; no 8-bit input reaches past it.
    *u = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
    *v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
}

#[cfg(test)]
mod tests {
    /// The C clamps luma and chroma. Dropping the clamps is only right if no
    /// input can leave those ranges; the formulas are linear, so the corners
    /// of the colour cube are enough to show it.
    #[test]
    fn unclamped_values_stay_in_limited_range() {
        for corner in 0..8 {
            let [r, g, b] = [0, 1, 2].map(|c| if corner >> c & 1 == 1 { 255 } else { 0 });
            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            assert!((16..=235).contains(&y), "y {y}");
            assert!((16..=240).contains(&u), "u {u}");
            assert!((16..=240).contains(&v), "v {v}");
        }
    }
}
