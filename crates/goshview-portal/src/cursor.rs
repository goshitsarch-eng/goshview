//! The pointer, where the stream sends it beside the picture: reading the
//! `spa_meta_cursor` block and drawing the pointer into a frame.

use std::mem::{offset_of, size_of};
use std::sync::Arc;

use pipewire::spa::sys::{
    SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_RGBx,
    spa_meta_bitmap, spa_meta_cursor, spa_point, spa_rectangle,
};

/// The largest pointer picture accepted, on a side. Mutter reserves 384.
pub(crate) const MAX_CURSOR: u32 = 1024;

/// A pointer picture: tightly packed RGBA with premultiplied alpha, which is
/// what KWin and Mutter send.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// What is known of the pointer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    /// Over the captured screen, and shown there.
    visible: bool,
    /// The hot spot's place in the picture, in pixels.
    position: (i32, i32),
    hot: (i32, i32),
    bitmap: Option<Arc<Bitmap>>,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_ne_bytes(word.try_into().ok()?))
}

fn point(bytes: &[u8], at: usize) -> Option<(i32, i32)> {
    Some((
        word(bytes, at + offset_of!(spa_point, x))? as i32,
        word(bytes, at + offset_of!(spa_point, y))? as i32,
    ))
}

/// The bitmap starting `bytes`: `None` if it is not one that can be read, and
/// `Some(None)` if it says there is no picture to draw.
// SPA spells the padding byte in lower case.
#[allow(non_upper_case_globals)]
fn bitmap(bytes: &[u8]) -> Option<Option<Arc<Bitmap>>> {
    let format = word(bytes, offset_of!(spa_meta_bitmap, format))?;
    let size = offset_of!(spa_meta_bitmap, size);
    let width = word(bytes, size + offset_of!(spa_rectangle, width))?;
    let height = word(bytes, size + offset_of!(spa_rectangle, height))?;
    let stride = word(bytes, offset_of!(spa_meta_bitmap, stride))? as i32;
    let offset = word(bytes, offset_of!(spa_meta_bitmap, offset))? as usize;
    if width == 0 || height == 0 || offset == 0 {
        return Some(None);
    }
    let (bgr, alpha) = match format {
        SPA_VIDEO_FORMAT_RGBA => (false, true),
        SPA_VIDEO_FORMAT_RGBx => (false, false),
        SPA_VIDEO_FORMAT_BGRA => (true, true),
        SPA_VIDEO_FORMAT_BGRx => (true, false),
        _ => return None,
    };
    if width > MAX_CURSOR || height > MAX_CURSOR || offset < size_of::<spa_meta_bitmap>() {
        return None;
    }
    let row = width as usize * 4;
    let stride = usize::try_from(stride)
        .ok()
        .filter(|&s| s >= row && s <= 8 * row)?;
    let length = stride * (height as usize - 1) + row;
    let pixels = bytes.get(offset..offset.checked_add(length)?)?;
    let mut rgba = Vec::with_capacity(row * height as usize);
    for line in pixels.chunks(stride) {
        rgba.extend_from_slice(&line[..row]);
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        if bgr {
            pixel.swap(0, 2);
        }
        if !alpha {
            pixel[3] = 255;
        }
    }
    Some(Some(Arc::new(Bitmap {
        width,
        height,
        rgba,
    })))
}

impl Cursor {
    /// Takes in one buffer's cursor block. True if anything that would be
    /// drawn changed.
    pub fn update(&mut self, meta: &[u8]) -> bool {
        let Some(id) = word(meta, offset_of!(spa_meta_cursor, id)) else {
            return false;
        };
        let before = self.clone();
        // An id of 0 means there is no pointer to draw here: it left this
        // screen, or was hidden.
        if id == 0 {
            self.visible = false;
            return self.drawn() != before.drawn();
        }
        let (Some(position), Some(hot), Some(offset)) = (
            point(meta, offset_of!(spa_meta_cursor, position)),
            point(meta, offset_of!(spa_meta_cursor, hotspot)),
            word(meta, offset_of!(spa_meta_cursor, bitmap_offset)),
        ) else {
            return false;
        };
        self.visible = true;
        self.position = position;
        self.hot = hot;
        // An offset of 0 means the picture has not changed.
        let offset = offset as usize;
        if offset >= size_of::<spa_meta_cursor>()
            && let Some(picture) = meta.get(offset..).and_then(bitmap)
            // Keep the old allocation when the picture is the same, so that
            // comparing is cheap.
            && picture != self.bitmap
        {
            self.bitmap = picture;
        }
        self.drawn() != before.drawn()
    }

    /// What would be drawn, and where: its top left corner and picture.
    fn drawn(&self) -> Option<(i32, i32, &Bitmap)> {
        let bitmap = self.bitmap.as_deref().filter(|_| self.visible)?;
        Some((
            self.position.0.saturating_sub(self.hot.0),
            self.position.1.saturating_sub(self.hot.1),
            bitmap,
        ))
    }

    /// Whether drawing it would touch a picture of this size.
    pub fn covers(&self, width: u32, height: u32) -> bool {
        self.drawn().is_some_and(|(x, y, bitmap)| {
            x < width as i32
                && y < height as i32
                && x.saturating_add(bitmap.width as i32) > 0
                && y.saturating_add(bitmap.height as i32) > 0
        })
    }

    /// Draws it over a picture of 32-bit pixels, `stride` bytes a row, whose
    /// first byte of each pixel is blue if `bgr`.
    pub fn draw(&self, frame: &mut [u8], width: u32, height: u32, stride: usize, bgr: bool) {
        let Some((left, top, bitmap)) = self.drawn() else {
            return;
        };
        if !self.covers(width, height) {
            return;
        }
        let (red, blue) = if bgr { (2, 0) } else { (0, 2) };
        for row in 0..bitmap.height as i32 {
            let Ok(y) = usize::try_from(top + row) else {
                continue;
            };
            if y >= height as usize {
                break;
            }
            for column in 0..bitmap.width as i32 {
                let Ok(x) = usize::try_from(left + column) else {
                    continue;
                };
                if x >= width as usize {
                    break;
                }
                let from = (row as usize * bitmap.width as usize + column as usize) * 4;
                let &[r, g, b, a] = &bitmap.rgba[from..from + 4] else {
                    continue;
                };
                let at = y * stride + x * 4;
                let Some(to) = frame.get_mut(at..at + 4) else {
                    return;
                };
                let rest = 255 - u32::from(a);
                for (channel, value) in [(red, r), (1, g), (blue, b)] {
                    let under = (u32::from(to[channel]) * rest + 127) / 255;
                    to[channel] = (u32::from(value) + under).min(255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn put(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_ne_bytes());
    }

    /// A cursor block as a producer writes it, with `picture` as
    /// `(width, height, format, pixels)`.
    pub(crate) fn block(
        id: u32,
        position: (i32, i32),
        hot: (i32, i32),
        picture: Option<(u32, u32, u32, &[u8])>,
    ) -> Vec<u8> {
        let header = size_of::<spa_meta_cursor>();
        let mut bytes = vec![0; header];
        put(&mut bytes, offset_of!(spa_meta_cursor, id), id);
        for (base, (x, y)) in [
            (offset_of!(spa_meta_cursor, position), position),
            (offset_of!(spa_meta_cursor, hotspot), hot),
        ] {
            put(&mut bytes, base + offset_of!(spa_point, x), x as u32);
            put(&mut bytes, base + offset_of!(spa_point, y), y as u32);
        }
        if let Some((width, height, format, pixels)) = picture {
            put(
                &mut bytes,
                offset_of!(spa_meta_cursor, bitmap_offset),
                header as u32,
            );
            let start = bytes.len();
            let size = size_of::<spa_meta_bitmap>();
            bytes.resize(start + size, 0);
            let at = |field: usize| start + field;
            put(&mut bytes, at(offset_of!(spa_meta_bitmap, format)), format);
            let rectangle = offset_of!(spa_meta_bitmap, size);
            put(
                &mut bytes,
                at(rectangle + offset_of!(spa_rectangle, width)),
                width,
            );
            put(
                &mut bytes,
                at(rectangle + offset_of!(spa_rectangle, height)),
                height,
            );
            put(
                &mut bytes,
                at(offset_of!(spa_meta_bitmap, stride)),
                width.wrapping_mul(4),
            );
            put(
                &mut bytes,
                at(offset_of!(spa_meta_bitmap, offset)),
                size as u32,
            );
            bytes.extend_from_slice(pixels);
        }
        bytes
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const HALF_WHITE: [u8; 4] = [128, 128, 128, 128];

    fn grey(width: usize, height: usize) -> Vec<u8> {
        [100, 100, 100, 255].repeat(width * height)
    }

    fn at(frame: &[u8], width: usize, x: usize, y: usize) -> &[u8] {
        &frame[(y * width + x) * 4..][..4]
    }

    #[test]
    fn draws_at_the_hot_spot_in_the_frames_channel_order() {
        let mut cursor = Cursor::default();
        let pixels = [RED, HALF_WHITE].concat();
        assert!(cursor.update(&block(
            1,
            (2, 1),
            (1, 0),
            Some((2, 1, SPA_VIDEO_FORMAT_RGBA, &pixels))
        )));
        assert!(cursor.covers(4, 4));
        let mut frame = grey(4, 4);
        cursor.draw(&mut frame, 4, 4, 16, true);
        // BGR: red is the third byte.
        assert_eq!(at(&frame, 4, 1, 1), [0, 0, 255, 255]);
        // Premultiplied: 128 + 100 * 127 / 255.
        assert_eq!(at(&frame, 4, 2, 1), [178, 178, 178, 255]);
        assert_eq!(at(&frame, 4, 0, 1), [100, 100, 100, 255]);
        assert_eq!(at(&frame, 4, 1, 0), [100, 100, 100, 255]);

        let mut frame = grey(4, 4);
        cursor.draw(&mut frame, 4, 4, 16, false);
        assert_eq!(at(&frame, 4, 1, 1), [255, 0, 0, 255]);
    }

    #[test]
    fn keeps_the_picture_when_only_the_pointer_moves() {
        let mut cursor = Cursor::default();
        let first = block(
            1,
            (0, 0),
            (0, 0),
            Some((1, 1, SPA_VIDEO_FORMAT_BGRA, &[0, 0, 255, 255])),
        );
        assert!(cursor.update(&first));
        // The same again changes nothing.
        assert!(!cursor.update(&first));
        assert!(cursor.update(&block(1, (1, 1), (0, 0), None)));
        let mut frame = grey(2, 2);
        cursor.draw(&mut frame, 2, 2, 8, true);
        assert_eq!(at(&frame, 2, 1, 1), [0, 0, 255, 255]);
        assert_eq!(at(&frame, 2, 0, 0), [100, 100, 100, 255]);
    }

    #[test]
    fn hides_on_id_zero_and_on_an_empty_picture() {
        let mut cursor = Cursor::default();
        let shown = block(1, (0, 0), (0, 0), Some((1, 1, SPA_VIDEO_FORMAT_RGBA, &RED)));
        cursor.update(&shown);
        assert!(cursor.update(&block(0, (0, 0), (0, 0), None)));
        assert!(!cursor.covers(8, 8));
        // Coming back shows the same picture.
        assert!(cursor.update(&block(1, (0, 0), (0, 0), None)));
        assert!(cursor.covers(8, 8));
        assert!(cursor.update(&block(1, (0, 0), (0, 0), Some((0, 0, 0, &[])))));
        assert!(!cursor.covers(8, 8));
    }

    #[test]
    fn clips_at_every_edge() {
        let mut cursor = Cursor::default();
        let pixels = RED.repeat(9);
        for (x, y) in [(-1, -1), (3, 3), (-1, 3), (3, -1)] {
            cursor.update(&block(
                1,
                (x, y),
                (0, 0),
                Some((3, 3, SPA_VIDEO_FORMAT_RGBA, &pixels)),
            ));
            let mut frame = grey(4, 4);
            cursor.draw(&mut frame, 4, 4, 16, false);
            assert!(cursor.covers(4, 4), "{x},{y}");
            assert!(frame.chunks(4).any(|p| p == RED), "{x},{y}");
        }
        for (x, y) in [(-3, 0), (4, 0), (0, -3), (0, 4), (i32::MIN, i32::MAX)] {
            cursor.update(&block(1, (x, y), (0, 0), None));
            let mut frame = grey(4, 4);
            cursor.draw(&mut frame, 4, 4, 16, false);
            assert!(!cursor.covers(4, 4), "{x},{y}");
            assert_eq!(frame, grey(4, 4), "{x},{y}");
        }
    }

    #[test]
    fn ignores_what_does_not_fit_in_the_block() {
        let mut cursor = Cursor::default();
        let good = block(
            1,
            (0, 0),
            (0, 0),
            Some((2, 2, SPA_VIDEO_FORMAT_RGBA, &RED.repeat(4))),
        );
        // Every truncation is safe, and shows no half picture.
        for length in 0..good.len() {
            cursor = Cursor::default();
            cursor.update(&good[..length]);
            assert!(!cursor.covers(8, 8), "{length}");
        }
        for (width, height) in [(MAX_CURSOR + 1, 1), (u32::MAX, u32::MAX), (1, 1 << 30)] {
            cursor = Cursor::default();
            cursor.update(&block(
                1,
                (0, 0),
                (0, 0),
                Some((width, height, SPA_VIDEO_FORMAT_RGBA, &RED)),
            ));
            assert!(!cursor.covers(8, 8), "{width}x{height}");
        }
        cursor.update(&block(1, (0, 0), (0, 0), Some((1, 1, 9999, &RED))));
        assert!(!cursor.covers(8, 8));
    }
}
