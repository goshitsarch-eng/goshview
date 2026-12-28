//! RFC 6716 section 4.3.3 bit allocation (LM=3, stereo, 21 bands).
//!
//! All quantities ending in bits are in 1/8 bit units. The decoder runs the
//! same computation, so the integer arithmetic has to match it exactly.

use crate::CHANNELS;
use crate::energy::MAX_FINE;
use crate::range::RangeEncoder;
use crate::tables::{ALLOC_VECTORS, E_BANDS, LOG_N, LOG2_FRAC, NB_BANDS};

const C: i32 = CHANNELS as i32;
const LM: i32 = 3;
const BITRES: i32 = 3;
const FINE_OFFSET: i32 = 21;
const ALLOC_STEPS: i32 = 6;

pub(crate) struct Allocation {
    /// Bands below this index have PVQ bits; the rest are skipped.
    pub(crate) coded_bands: usize,
    /// First band coded with intensity stereo.
    pub(crate) intensity: usize,
    pub(crate) dual_stereo: bool,
    /// Bits carried over into the shape quantization.
    pub(crate) balance: i32,
    /// PVQ bits per band.
    pub(crate) pulses: [i32; NB_BANDS],
    /// Fine energy bits per band and channel.
    pub(crate) fine_quant: [i32; NB_BANDS],
    /// Bands with `false` get the first of the leftover energy bits.
    pub(crate) fine_priority: [bool; NB_BANDS],
}

/// Width of band `i` in 2.5 ms bins.
fn width(i: usize) -> i32 {
    i32::from(E_BANDS[i + 1]) - i32::from(E_BANDS[i])
}

/// Splits `total` bits between the bands and codes the skip, intensity and
/// dual stereo decisions.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_allocation(
    offsets: &[i32; NB_BANDS],
    cap: &[i32; NB_BANDS],
    alloc_trim: i32,
    mut intensity: usize,
    mut dual_stereo: bool,
    total: i32,
    enc: &mut RangeEncoder<'_>,
    prev_coded_bands: usize,
) -> Allocation {
    let alloc_floor = C << BITRES;
    let mut bits = [0i32; NB_BANDS];
    let mut ebits = [0i32; NB_BANDS];
    let mut fine_priority = [false; NB_BANDS];
    let mut bits1 = [0i32; NB_BANDS];
    let mut bits2 = [0i32; NB_BANDS];
    let mut thresh = [0i32; NB_BANDS];
    let mut trim_offset = [0i32; NB_BANDS];

    let mut total = total.max(0);
    let mut skip_start = 0;
    let skip_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
    total -= skip_rsv;

    let mut intensity_rsv = i32::from(LOG2_FRAC[NB_BANDS]);
    let mut dual_stereo_rsv = 0;
    if intensity_rsv > total {
        intensity_rsv = 0;
    } else {
        total -= intensity_rsv;
        dual_stereo_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
        total -= dual_stereo_rsv;
    }

    for j in 0..NB_BANDS {
        let n0 = width(j);
        thresh[j] = alloc_floor.max(((3 * n0) << (LM + BITRES)) >> 4);
        trim_offset[j] =
            (C * n0 * (alloc_trim - 5 - LM) * (NB_BANDS - j - 1) as i32 * (1 << (LM + BITRES)))
                >> 6;
    }

    let vector = |q: usize, j: usize| ((C * width(j) * i32::from(ALLOC_VECTORS[q][j])) << LM) >> 2;

    // Total of an allocation after thresholds and caps.
    let sum_of = |band_bits: &dyn Fn(usize) -> i32| {
        let mut psum = 0;
        let mut done = false;
        for j in (0..NB_BANDS).rev() {
            let bj = band_bits(j);
            if bj >= thresh[j] || done {
                done = true;
                psum += bj.min(cap[j]);
            } else if bj >= alloc_floor {
                psum += alloc_floor;
            }
        }
        psum
    };

    // Coarse search over the static allocation vectors.
    let mut lo = 1;
    let mut hi = 10;
    while lo <= hi {
        let mid = (lo + hi) >> 1;
        let psum = sum_of(&|j| {
            let mut bj = vector(mid, j);
            if bj > 0 {
                bj = 0.max(bj + trim_offset[j]);
            }
            bj + offsets[j]
        });
        if psum > total {
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    let hi = lo;
    let lo = lo - 1;

    for j in 0..NB_BANDS {
        let mut b1 = vector(lo, j);
        let mut b2 = if hi >= ALLOC_VECTORS.len() {
            cap[j]
        } else {
            vector(hi, j)
        };
        if b1 > 0 {
            b1 = 0.max(b1 + trim_offset[j]);
        }
        if b2 > 0 {
            b2 = 0.max(b2 + trim_offset[j]);
        }
        if lo > 0 {
            b1 += offsets[j];
        }
        b2 += offsets[j];
        if offsets[j] > 0 {
            skip_start = j;
        }
        bits1[j] = b1;
        bits2[j] = 0.max(b2 - b1);
    }

    // Fine interpolation between the two vectors.
    let mut ilo = 0;
    let mut ihi = 1 << ALLOC_STEPS;
    for _ in 0..ALLOC_STEPS {
        let mid = (ilo + ihi) >> 1;
        let psum = sum_of(&|j| bits1[j] + ((mid * bits2[j]) >> ALLOC_STEPS));
        if psum > total {
            ihi = mid;
        } else {
            ilo = mid;
        }
    }

    let mut psum = 0;
    let mut done = false;
    for j in (0..NB_BANDS).rev() {
        let mut tmp = bits1[j] + ((ilo * bits2[j]) >> ALLOC_STEPS);
        if tmp < thresh[j] && !done {
            tmp = if tmp >= alloc_floor { alloc_floor } else { 0 };
        } else {
            done = true;
        }
        tmp = tmp.min(cap[j]);
        bits[j] = tmp;
        psum += tmp;
    }

    // Band skipping, from the top down.
    let mut coded_bands = NB_BANDS;
    loop {
        let j = coded_bands - 1;
        if j <= skip_start {
            total += skip_rsv;
            break;
        }
        let top = i32::from(E_BANDS[coded_bands]);
        let mut left = total - psum;
        let percoeff = left / top;
        left -= top * percoeff;
        let rem = (left - i32::from(E_BANDS[j])).max(0);
        let bw = top - i32::from(E_BANDS[j]);
        let mut band_bits = bits[j] + percoeff * bw + rem;
        if band_bits >= thresh[j].max(alloc_floor + (1 << BITRES)) {
            let depth = if j < prev_coded_bands { 7 } else { 9 };
            if coded_bands <= 2 || band_bits > ((depth * bw) << (LM + BITRES) >> 4) {
                enc.bit_logp(true, 1);
                break;
            }
            enc.bit_logp(false, 1);
            psum += 1 << BITRES;
            band_bits -= 1 << BITRES;
        }
        psum -= bits[j] + intensity_rsv;
        if intensity_rsv > 0 {
            intensity_rsv = i32::from(LOG2_FRAC[j]);
        }
        psum += intensity_rsv;
        if band_bits >= alloc_floor {
            psum += alloc_floor;
            bits[j] = alloc_floor;
        } else {
            bits[j] = 0;
        }
        coded_bands -= 1;
    }

    if intensity_rsv > 0 {
        intensity = intensity.min(coded_bands);
        enc.uint(intensity as u32, coded_bands as u32 + 1);
    } else {
        intensity = 0;
    }
    if intensity == 0 {
        total += dual_stereo_rsv;
        dual_stereo_rsv = 0;
    }
    if dual_stereo_rsv > 0 {
        enc.bit_logp(dual_stereo, 1);
    } else {
        dual_stereo = false;
    }

    // Hand out what is left, evenly per bin.
    let top = i32::from(E_BANDS[coded_bands]);
    let mut left = total - psum;
    let percoeff = left / top;
    left -= top * percoeff;
    for (j, b) in bits[..coded_bands].iter_mut().enumerate() {
        *b += percoeff * width(j);
    }
    for (j, b) in bits[..coded_bands].iter_mut().enumerate() {
        let tmp = left.min(width(j));
        *b += tmp;
        left -= tmp;
    }

    // Split each band's bits between fine energy and PVQ.
    let mut balance = 0;
    let log_m = LM << BITRES;
    for j in 0..coded_bands {
        let n = width(j) << LM;
        bits[j] += balance;
        let mut excess = (bits[j] - cap[j]).max(0);
        bits[j] -= excess;

        let den = C * n + i32::from(!dual_stereo && j < intensity);
        let nc_log_n = den * (i32::from(LOG_N[j]) + log_m);
        let mut offset = (nc_log_n >> 1) - den * FINE_OFFSET;
        if bits[j] + offset < (den * 2) << BITRES {
            offset += nc_log_n >> 2;
        } else if bits[j] + offset < (den * 3) << BITRES {
            offset += nc_log_n >> 3;
        }
        ebits[j] = 0.max((bits[j] + offset + (den << (BITRES - 1))) / (den << BITRES));
        if C * ebits[j] > (bits[j] >> BITRES) {
            ebits[j] = bits[j] >> (1 + BITRES);
        }
        ebits[j] = ebits[j].min(MAX_FINE);
        fine_priority[j] = ebits[j] * (den << BITRES) >= bits[j] + offset;
        bits[j] -= (C * ebits[j]) << BITRES;

        if excess > 0 {
            let extra_fine = (excess >> (1 + BITRES)).min(MAX_FINE - ebits[j]);
            ebits[j] += extra_fine;
            let extra_bits = (extra_fine * C) << BITRES;
            fine_priority[j] = extra_bits >= excess - balance;
            excess -= extra_bits;
        }
        balance = excess;
    }

    for j in coded_bands..NB_BANDS {
        ebits[j] = bits[j] >> (1 + BITRES);
        bits[j] = 0;
        fine_priority[j] = ebits[j] < 1;
    }

    Allocation {
        coded_bands,
        intensity,
        dual_stereo,
        balance,
        pulses: bits,
        fine_quant: ebits,
        fine_priority,
    }
}
