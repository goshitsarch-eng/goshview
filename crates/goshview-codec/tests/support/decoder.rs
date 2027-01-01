//! The crate's decoder, so tests can look at what the encoders produced.

use goshview_codec::decode;

/// A decoded picture, its planes packed without padding.
#[derive(Debug, Clone)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

pub struct Decoder(decode::Decoder);

fn copy(picture: decode::Picture<'_>) -> Picture {
    let y = picture.y_rows().flatten().copied().collect();
    let (mut u, mut v) = (Vec::new(), Vec::new());
    picture.chroma(&mut u, &mut v);
    Picture {
        width: picture.width(),
        height: picture.height(),
        y,
        u,
        v,
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self(
            decode::Decoder::software_for(goshview_media::Codec::H264)
                .expect("a software H.264 decoder is needed"),
        )
    }

    /// Takes the next access unit and returns a picture if one is ready. For
    /// Main and High streams that is the previous one: the decoder holds each
    /// back in case a later one is to be shown first.
    pub fn push(&mut self, access_unit: &[u8]) -> Option<Picture> {
        self.0.decode(access_unit).unwrap().map(copy)
    }

    /// The pictures still held, once the stream has ended.
    pub fn finish(mut self) -> Vec<Picture> {
        std::iter::from_fn(|| self.0.flush().unwrap().map(copy)).collect()
    }
}

/// Decodes a stream from its first keyframe: one picture for each access unit,
/// in order.
pub fn decode<U: AsRef<[u8]>>(access_units: &[U]) -> Vec<Picture> {
    let mut decoder = Decoder::new();
    let mut pictures: Vec<Picture> = access_units
        .iter()
        .filter_map(|unit| decoder.push(unit.as_ref()))
        .collect();
    pictures.extend(decoder.finish());
    assert_eq!(pictures.len(), access_units.len(), "pictures went missing");
    pictures
}
