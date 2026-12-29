//! The one SPA object the capture sends: the audio format it wants. C builds it
//! with inline functions of the SPA headers, which cannot be called from here.

const TYPE_ID: u32 = 3;
const TYPE_INT: u32 = 4;
const TYPE_ARRAY: u32 = 13;
const TYPE_OBJECT: u32 = 15;

const OBJECT_FORMAT: u32 = 0x40003;
const PARAM_ENUM_FORMAT: u32 = 3;

const FORMAT_MEDIA_TYPE: u32 = 1;
const FORMAT_MEDIA_SUBTYPE: u32 = 2;
const FORMAT_AUDIO_FORMAT: u32 = 0x10001;
const FORMAT_AUDIO_RATE: u32 = 0x10003;
const FORMAT_AUDIO_CHANNELS: u32 = 0x10004;
const FORMAT_AUDIO_POSITION: u32 = 0x10005;

const MEDIA_TYPE_AUDIO: u32 = 1;
const MEDIA_SUBTYPE_RAW: u32 = 1;
/// 32-bit float in the machine's own byte order.
pub const AUDIO_FORMAT_F32: u32 = if cfg!(target_endian = "little") {
    0x11b
} else {
    0x11c
};
const CHANNEL_FL: u32 = 3;
const CHANNEL_FR: u32 = 4;

/// Words of the object, header included.
pub const FORMAT_WORDS: usize = 42;

/// A serialized pod, aligned as PipeWire requires.
#[repr(C, align(8))]
pub struct Format(pub [u32; FORMAT_WORDS]);

impl Format {
    /// Interleaved stereo float at `rate`, offered as the only choice.
    pub fn stereo_f32(rate: u32) -> Self {
        // A property is its key, its flags and a pod: size, type, and a body
        // padded to eight bytes.
        let one = |key, kind, value| [key, 0, 4, kind, value, 0];
        let properties = [
            one(FORMAT_MEDIA_TYPE, TYPE_ID, MEDIA_TYPE_AUDIO),
            one(FORMAT_MEDIA_SUBTYPE, TYPE_ID, MEDIA_SUBTYPE_RAW),
            one(FORMAT_AUDIO_FORMAT, TYPE_ID, AUDIO_FORMAT_F32),
            one(FORMAT_AUDIO_RATE, TYPE_INT, rate),
            one(FORMAT_AUDIO_CHANNELS, TYPE_INT, 2),
        ];
        // The array's body is the header of one element, then the elements.
        let position = [
            FORMAT_AUDIO_POSITION,
            0,
            16,
            TYPE_ARRAY,
            4,
            TYPE_ID,
            CHANNEL_FL,
            CHANNEL_FR,
        ];
        let body = (FORMAT_WORDS - 2) * 4;
        let head = [body as u32, TYPE_OBJECT, OBJECT_FORMAT, PARAM_ENUM_FORMAT];
        let mut words = [0; FORMAT_WORDS];
        let all = head
            .into_iter()
            .chain(properties.into_iter().flatten())
            .chain(position);
        for (to, from) in words.iter_mut().zip(all) {
            *to = from;
        }
        Self(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `spa_format_audio_raw_build` of PipeWire 1.6 writes on a
    /// little-endian machine for F32, 48 kHz, FL and FR.
    #[test]
    #[cfg(target_endian = "little")]
    fn the_format_is_what_the_c_headers_build() {
        const C: &str = "
            a0 00 00 00 0f 00 00 00 03 00 04 00 03 00 00 00 01 00 00 00 00 00 00 00
            04 00 00 00 03 00 00 00 01 00 00 00 00 00 00 00 02 00 00 00 00 00 00 00
            04 00 00 00 03 00 00 00 01 00 00 00 00 00 00 00 01 00 01 00 00 00 00 00
            04 00 00 00 03 00 00 00 1b 01 00 00 00 00 00 00 03 00 01 00 00 00 00 00
            04 00 00 00 04 00 00 00 80 bb 00 00 00 00 00 00 04 00 01 00 00 00 00 00
            04 00 00 00 04 00 00 00 02 00 00 00 00 00 00 00 05 00 01 00 00 00 00 00
            10 00 00 00 0d 00 00 00 04 00 00 00 03 00 00 00 03 00 00 00 04 00 00 00";
        let ours: Vec<String> = Format::stereo_f32(48_000)
            .0
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(ours, C.split_whitespace().collect::<Vec<_>>());
    }
}
