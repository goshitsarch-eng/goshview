//! How large the encoded picture may be, given what the viewer's decoder
//! accepts. A port of TailRemote's `tr_capture_fit.h`.

/// What one codec level allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLimits {
    /// Side of the block that the other limits count: 16 for H.264
    /// macroblocks, 1 for HEVC, which counts luma samples.
    pub block_size: u32,
    pub max_blocks_per_frame: u64,
    pub max_blocks_per_second: u64,
    /// Longest side in pixels.
    pub max_dimension: u32,
}

const fn limits(
    block_size: u32,
    max_blocks_per_frame: u64,
    max_blocks_per_second: u64,
    max_dimension: u32,
) -> CaptureLimits {
    CaptureLimits {
        block_size,
        max_blocks_per_frame,
        max_blocks_per_second,
        max_dimension,
    }
}

/// By `level_idc`, ascending.
const H264_LEVELS: [(u32, CaptureLimits); 9] = [
    (0x1e, limits(16, 1620, 40_500, 1808)),
    (0x1f, limits(16, 3600, 108_000, 2704)),
    (0x20, limits(16, 5120, 216_000, 3232)),
    (0x28, limits(16, 8192, 245_760, 4096)),
    (0x29, limits(16, 8192, 245_760, 4096)),
    (0x2a, limits(16, 8704, 522_240, 4096)),
    (0x32, limits(16, 22_080, 589_824, 4096)),
    (0x33, limits(16, 36_864, 983_040, 4096)),
    (0x34, limits(16, 36_864, 2_073_600, 4096)),
];
const H264_DEFAULT: CaptureLimits = limits(16, 22_080, 589_824, 4096);

/// By `level_id`, ascending.
const HEVC_LEVELS: [(u32, CaptureLimits); 10] = [
    (90, limits(1, 552_960, 16_588_800, 2102)),
    (93, limits(1, 983_040, 33_177_600, 2804)),
    (120, limits(1, 2_228_224, 66_846_720, 4222)),
    (123, limits(1, 2_228_224, 133_693_440, 4222)),
    (150, limits(1, 8_912_896, 267_386_880, 8192)),
    (153, limits(1, 8_912_896, 534_773_760, 8192)),
    (156, limits(1, 8_912_896, 1_069_547_520, 8192)),
    (180, limits(1, 35_651_584, 1_069_547_520, 8192)),
    (183, limits(1, 35_651_584, 2_139_095_040, 8192)),
    (186, limits(1, 35_651_584, 4_278_190_080, 8192)),
];
const HEVC_DEFAULT: CaptureLimits = limits(1, 8_912_896, 534_773_760, 8192);

impl Default for CaptureLimits {
    fn default() -> Self {
        H264_DEFAULT
    }
}

fn level_at_or_below(table: &[(u32, CaptureLimits)], level: u32) -> CaptureLimits {
    table
        .iter()
        .rev()
        .find(|(id, _)| *id <= level)
        .unwrap_or(&table[0])
        .1
}

/// Whether `level` is an HEVC `level_idc` a viewer may claim.
pub fn is_valid_hevc_level(level: u32) -> bool {
    HEVC_LEVELS.iter().any(|(id, _)| *id == level)
}

/// Limits for a negotiated H.264 `profile-level-id`.
pub fn h264_limits(profile_level_id: &str) -> CaptureLimits {
    let level = (profile_level_id.len() == 6)
        .then(|| profile_level_id.get(4..6))
        .flatten()
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok());
    match level {
        Some(level) => level_at_or_below(&H264_LEVELS, level),
        None => H264_DEFAULT,
    }
}

fn parse_level(value: &str) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    let mut level = 0u32;
    for byte in value.bytes() {
        if !byte.is_ascii_digit() || level > 100_000 {
            return None;
        }
        level = level * 10 + u32::from(byte - b'0');
    }
    (level > 0).then_some(level)
}

/// Limits for negotiated HEVC format parameters, raised to `client_level` if
/// the viewer reports it can decode more than it offered.
pub fn hevc_limits(fmtp: &str, client_level: u32) -> CaptureLimits {
    // What C's isspace accepts.
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r');
    let mut level_id = 0;
    let mut max_receive = 0;
    for parameter in fmtp.split(';') {
        let Some((key, value)) = parameter.split_once('=') else {
            continue;
        };
        let Some(level) = parse_level(value.trim_matches(space)) else {
            continue;
        };
        let key = key.trim_matches(space);
        if key.eq_ignore_ascii_case("max-recv-level-id") {
            max_receive = level;
        } else if key.eq_ignore_ascii_case("level-id") {
            level_id = level;
        }
    }
    let offered = if max_receive > 0 {
        max_receive
    } else {
        level_id
    };
    let verified = if is_valid_hevc_level(client_level) {
        client_level
    } else {
        0
    };
    match offered.max(verified) {
        0 => HEVC_DEFAULT,
        level => level_at_or_below(&HEVC_LEVELS, level),
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

const fn even(value: u32) -> u32 {
    let value = value / 2 * 2;
    if value < 2 { 2 } else { value }
}

/// The size to encode a `width` by `height` screen at: even, within `limits` at
/// `fps` and within the viewer's `max` (0 for no bound), and keeping the shape
/// of the screen as nearly as it can.
pub fn fit_size(
    width: u32,
    height: u32,
    fps: u32,
    limits: &CaptureLimits,
    max: (u32, u32),
) -> (u32, u32) {
    let (source_w, source_h) = (even(width), even(height));
    let bound = |requested: u32| {
        let level = if limits.max_dimension > 0 {
            limits.max_dimension
        } else {
            u32::MAX
        };
        if requested > 0 {
            level.min(even(requested))
        } else {
            level
        }
    };
    let (max_w, max_h) = (bound(max.0), bound(max.1));
    let budget = limits
        .max_blocks_per_frame
        .min(limits.max_blocks_per_second / u64::from(fps.max(1)))
        .max(1);
    let block = u64::from(limits.block_size.max(1));
    let fits = |w: u32, h: u32| {
        w <= max_w
            && h <= max_h
            && u64::from(w).div_ceil(block) * u64::from(h).div_ceil(block) <= budget
    };
    if fits(source_w, source_h) {
        return (source_w, source_h);
    }

    let scaled = |scale: f64| {
        (
            even((f64::from(source_w) * scale) as u32),
            even((f64::from(source_h) * scale) as u32),
        )
    };
    let (mut low, mut high) = (0.0f64, 1.0f64);
    for _ in 0..50 {
        let scale = (low + high) * 0.5;
        let (w, h) = scaled(scale);
        if fits(w, h) {
            low = scale;
        } else {
            high = scale;
        }
    }
    let (w, h) = scaled(low);

    // Prefer the exact shape of the screen if it costs under 5%.
    let divisor = gcd(source_w, source_h);
    let (unit_w, unit_h) = (source_w / divisor * 2, source_h / divisor * 2);
    let units = (w / unit_w).min(h / unit_h);
    if units > 0
        && u64::from(unit_w) * u64::from(units) * 20 >= u64::from(w) * 19
        && fits(unit_w * units, unit_h * units)
    {
        return (unit_w * units, unit_h * units);
    }
    (w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_resolve_to_the_nearest_below() {
        assert_eq!(h264_limits("640034").max_blocks_per_second, 2_073_600);
        assert_eq!(h264_limits("42e01f").max_blocks_per_frame, 3600);
        assert_eq!(h264_limits("640035").max_blocks_per_second, 2_073_600);
        assert_eq!(h264_limits("640001").max_blocks_per_frame, 1620);
        for bad in ["", "64003", "6400zz", "6400+f", "64003é"] {
            assert_eq!(h264_limits(bad), H264_DEFAULT, "{bad:?}");
        }
        assert_eq!(hevc_limits("", 0), HEVC_DEFAULT);
        assert_eq!(hevc_limits("level-id=93", 0).max_dimension, 2804);
        assert_eq!(
            hevc_limits("level-id=93; max-recv-level-id = 150", 0).max_dimension,
            8192
        );
        assert_eq!(hevc_limits("level-id=93", 123).max_dimension, 4222);
        assert_eq!(hevc_limits("level-id=93", 124).max_dimension, 2804);
    }

    #[test]
    fn sizes_fit_the_level_and_keep_the_shape() {
        let level_3_1 = h264_limits("42e01f");
        // 1080p60 exceeds level 3.1.
        let (w, h) = fit_size(1920, 1080, 60, &level_3_1, (0, 0));
        assert!(w.div_ceil(16) * h.div_ceil(16) <= 1800, "{w}x{h}");
        assert_eq!((w % 2, h % 2), (0, 0));
        assert!((f64::from(w) / f64::from(h) - 16.0 / 9.0).abs() < 0.03);

        let level_5_2 = h264_limits("640034");
        assert_eq!(fit_size(1920, 1080, 60, &level_5_2, (0, 0)), (1920, 1080));
        assert_eq!(fit_size(1919, 1081, 60, &level_5_2, (0, 0)), (1918, 1080));
        assert_eq!(
            fit_size(1920, 1080, 60, &level_5_2, (1280, 1280)),
            (1280, 720)
        );
        assert_eq!(fit_size(1, 1, 0, &level_5_2, (0, 0)), (2, 2));
    }
}
