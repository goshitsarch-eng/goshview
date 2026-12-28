//! Encoder-side decisions: transients, spreading, allocation trim and stereo
//! mode.

use crate::tables::{E_BANDS, NB_BANDS};
use crate::{CHANNELS, FRAME_SIZE, PREEMPH_LEN};

/// Short blocks per frame, and the scale from [`E_BANDS`] to 20 ms bins.
const M: usize = 8;

/// PVQ spreading (rotation) strength, in bitstream order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spread {
    None = 0,
    Light = 1,
    Normal = 2,
    Aggressive = 3,
}

/// First and one-past-last spectrum bin of a band within one channel.
pub(crate) fn band_range(i: usize) -> std::ops::Range<usize> {
    usize::from(E_BANDS[i]) * M..usize::from(E_BANDS[i + 1]) * M
}

/// Looks for a sharp attack by comparing the peaks of 16 high-passed
/// sub-blocks across both channels.
pub(crate) fn detect_transient(input: &[[f32; PREEMPH_LEN]; CHANNELS]) -> bool {
    const BINS: usize = 16;
    const BIN_LEN: usize = PREEMPH_LEN / BINS;
    let mut bins = [0.0f32; BINS];

    for x in input {
        let mut m0 = x[0];
        let mut m1 = x[0];
        for (i, &v) in x[..BINS * BIN_LEN].iter().enumerate() {
            // Second order high-pass to isolate sharp attacks.
            let hp = v - 2.0 * m0 + m1;
            m1 = m0;
            m0 = v;
            let a = hp.abs();
            let bin = &mut bins[i / BIN_LEN];
            if a > *bin {
                *bin = a;
            }
        }
    }

    for i in 0..BINS {
        if bins[i] < 64.0 {
            continue; // Ignore near-silence.
        }
        let t1 = 0.15 * bins[i];
        let t2 = 0.40 * bins[i];
        let mut run = 0;
        for &b in &bins[..i] {
            if b < t1 {
                run += 1;
            }
            if b < t2 {
                run += 1;
            } else {
                run = 0;
            }
        }
        if run >= 3 {
            return true;
        }
        run = 0;
        for &b in &bins[i + 1..] {
            if b < t1 {
                run += 1;
            } else {
                run = 0;
            }
        }
        if run >= 7 {
            return true;
        }
    }
    false
}

/// Picks the spreading from how peaky the normalized spectrum is, smoothed
/// over time through `tonal_avg`.
pub(crate) fn analyze_spread(
    x: &[f32; CHANNELS * FRAME_SIZE],
    tonal_avg: &mut i32,
    last: Spread,
) -> Spread {
    let mut sum = 0i32;
    let mut count = 0i32;
    for channel in x.as_chunks::<FRAME_SIZE>().0 {
        for i in 0..NB_BANDS {
            let band = &channel[band_range(i)];
            let n = band.len();
            if n <= M {
                continue;
            }
            let (mut tc0, mut tc1, mut tc2) = (0, 0, 0);
            for &v in band {
                let x2n = v * v * n as f32;
                if x2n < 0.25 {
                    tc0 += 1;
                }
                if x2n < 0.0625 {
                    tc1 += 1;
                }
                if x2n < 0.015625 {
                    tc2 += 1;
                }
            }
            let score = i32::from(2 * tc2 >= n) + i32::from(2 * tc1 >= n) + i32::from(2 * tc0 >= n);
            sum += score * 256;
            count += 1;
        }
    }
    sum /= count;
    sum = (sum + *tonal_avg) >> 1;
    *tonal_avg = sum;
    sum = (3 * sum + (((3 - last as i32) << 7) + 64) + 2) >> 2;
    if sum < 80 {
        Spread::Aggressive
    } else if sum < 256 {
        Spread::Normal
    } else if sum < 384 {
        Spread::Light
    } else {
        Spread::None
    }
}

/// Per band boost counts for bands standing out above a smoothed follower of
/// their neighbours, taking the larger of the two channels.
pub(crate) fn analyze_dynalloc(band_log_e: &[f32; CHANNELS * NB_BANDS]) -> [i32; NB_BANDS] {
    let mut offsets = [0; NB_BANDS];
    let mut follower = [0.0f32; NB_BANDS];
    for e in band_log_e.as_chunks::<NB_BANDS>().0 {
        let mut max_e = e[0];
        for &v in &e[1..] {
            if v > max_e {
                max_e = v;
            }
        }
        let floor_e = max_e - 8.0;
        for (f, &v) in follower.iter_mut().zip(e) {
            *f = if v > floor_e { v } else { floor_e };
        }
        for i in 1..NB_BANDS {
            let up = follower[i - 1] + 1.5;
            if up < follower[i] {
                follower[i] = up;
            }
        }
        for i in (0..NB_BANDS - 1).rev() {
            let down = follower[i + 1] + 2.0;
            if down < follower[i] {
                follower[i] = down;
            }
        }
        for ((offset, &v), &f) in offsets.iter_mut().zip(e).zip(&follower) {
            let excess = v - f;
            let boost = i32::from(excess > 1.0)
                + i32::from(excess > 2.0)
                + i32::from(excess > 4.0)
                + i32::from(excess > 8.0);
            if boost > *offset {
                *offset = boost;
            }
        }
    }
    offsets
}

/// Allocation trim (0..=10) from inter-channel correlation and spectral tilt.
pub(crate) fn analyze_alloc_trim(
    x: &[f32; CHANNELS * FRAME_SIZE],
    band_log_e: &[f32; CHANNELS * NB_BANDS],
) -> i32 {
    let (left, right) = x.split_at(FRAME_SIZE);
    let mut trim = 5;
    let mut sum = 0.0f32;
    for i in 0..8 {
        let mut partial = 0.0f32;
        for j in band_range(i) {
            partial += left[j] * right[j];
        }
        partial = partial.abs();
        if partial > 1.0 {
            partial = 1.0;
        }
        sum += partial;
    }
    sum *= 1.0 / 8.0;
    if sum > 0.995 {
        trim -= 4;
    } else if sum > 0.92 {
        trim -= 3;
    } else if sum > 0.85 {
        trim -= 2;
    } else if sum > 0.80 {
        trim -= 1;
    }

    let mut diff = 0.0f32;
    for channel in band_log_e.as_chunks::<NB_BANDS>().0 {
        for (i, &e) in channel.iter().enumerate() {
            diff += e * (2 * i as i32 - (NB_BANDS as i32 - 1)) as f32;
        }
    }
    diff /= (2 * CHANNELS * NB_BANDS) as f32;
    if diff > 2.0 {
        trim -= 1;
    }
    if diff > 8.0 {
        trim -= 1;
    }
    if diff < -4.0 {
        trim += 1;
    }
    if diff < -10.0 {
        trim += 1;
    }
    trim.clamp(0, 10)
}

/// Whether coding left and right separately is cheaper than mid/side, judged
/// on the lower 13 bands.
pub(crate) fn analyze_dual_stereo(x: &[f32; CHANNELS * FRAME_SIZE]) -> bool {
    let (left, right) = x.split_at(FRAME_SIZE);
    let mut sum_lr = 0.0f32;
    let mut sum_ms = 0.0f32;
    for i in 0..13 {
        for j in band_range(i) {
            let l = left[j];
            let r = right[j];
            let m = l + r;
            let d = l - r;
            sum_lr += l.abs() + r.abs();
            sum_ms += m.abs() + d.abs();
        }
    }
    sum_ms > 1.35 * sum_lr
}
