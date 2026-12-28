//! RFC 6716 section 4.3.4: band shape coding with PVQ, CWRS indexing,
//! spreading, and recursive stereo and split coding.
//!
//! `b` arguments and `remaining_bits` are in 1/8 bit units. `lm` is the log2
//! frame size of the (sub-)band being coded, from 3 down to -1.

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_2_PI, FRAC_PI_2};

use crate::analysis::Spread;
use crate::energy::BandValues;
use crate::range::{RangeEncoder, ilog};
use crate::tables::{CACHE_BITS, CACHE_INDEX, LOG_N, NB_BANDS};

/// Width of the widest band at 20 ms.
const MAX_BAND: usize = 176;
/// Largest pulse count in the pulse cache.
const MAX_PULSES: usize = 128;

const BITRES: i32 = 3;
const QTHETA_OFFSET: i32 = 4;
const EPS: f32 = 1e-27;

/// Codes the shapes of one band. `remaining_bits` is shared by all the
/// partitions of the band (and by both channels in dual stereo).
pub(crate) struct BandEncoder<'e, 'b> {
    pub(crate) enc: &'e mut RangeEncoder<'b>,
    pub(crate) band: usize,
    /// First band coded with intensity stereo.
    pub(crate) intensity: usize,
    pub(crate) spread: Spread,
    pub(crate) remaining_bits: i32,
}

/// The split angle once coded, and what it means for the two halves.
struct Theta {
    /// 0 puts all the energy in the first half, 16384 all in the second.
    itheta: i32,
    /// Bits given to the angle.
    qalloc: i32,
    /// How many bits to move from the second half to the first.
    delta: i32,
}

impl BandEncoder<'_, '_> {
    /// Jointly codes one band of the left (`x`) and right (`y`) spectrum.
    pub(crate) fn stereo(
        &mut self,
        x: &mut [f32],
        y: &mut [f32],
        mut b: i32,
        blocks: usize,
        band_e: &BandValues,
    ) {
        const LM: i32 = 3;
        let n = x.len();

        let pulse_cap = i32::from(LOG_N[self.band]) + LM * (1 << BITRES);
        let offset = (pulse_cap >> 1) - QTHETA_OFFSET;
        let mut qn = compute_qn(n, b, offset, pulse_cap, true);
        if self.band >= self.intensity {
            qn = 1;
        }

        let mut itheta = stereo_itheta(x, y, true);
        let tell = self.enc.tell_frac();
        let (left, right) = (band_e[self.band], band_e[self.band + NB_BANDS]);
        if qn != 1 {
            itheta = (itheta * qn + 8192) >> 14;
            if n > 2 {
                // Step distribution: angles up to the middle are likelier.
                const P0: i32 = 3;
                let x0 = qn / 2;
                let ft = P0 * (x0 + 1) + x0;
                let (fl, fh) = if itheta <= x0 {
                    (P0 * itheta, P0 * (itheta + 1))
                } else {
                    let base = (x0 + 1) * P0;
                    ((itheta - 1 - x0) + base, (itheta - x0) + base)
                };
                self.enc.encode(fl as u32, fh as u32, ft as u32);
            } else {
                self.enc.uint(itheta as u32, qn as u32 + 1);
            }
            itheta = itheta * 16384 / qn;
            if itheta == 0 {
                intensity_stereo(x, y, left, right);
            } else {
                stereo_split(x, y);
            }
        } else {
            let mut inv = false;
            if b > 2 << BITRES && self.remaining_bits > 2 << BITRES {
                inv = itheta > 8192;
                self.enc.bit_logp(inv, 2);
            }
            if inv {
                for v in y.iter_mut() {
                    *v = -*v;
                }
            }
            intensity_stereo(x, y, left, right);
            itheta = 0;
        }

        let theta = self.finish_theta(itheta, tell, n);
        b -= theta.qalloc;
        let mbits = 0.max(b.min((b - theta.delta) / 2));
        let sbits = b - mbits;
        self.remaining_bits -= theta.qalloc;

        self.split(x, y, mbits, sbits, theta.itheta, |me, half, bits| {
            me.mono(half, bits, blocks, LM, true);
        });
    }

    /// Codes one channel, or (with `top` false) one half of a split band.
    ///
    /// `blocks` is the number of interleaved short blocks in `x`.
    pub(crate) fn mono(&mut self, x: &mut [f32], mut b: i32, blocks: usize, lm: i32, top: bool) {
        let mut n = x.len();
        // For short blocks, reorder from frequency to time order.
        if top && blocks > 1 {
            deinterleave(x, n / blocks, blocks);
        }

        let cache = pulse_cache(self.band, lm);
        if lm != -1 && b > i32::from(cache[usize::from(cache[0])]) + 12 && n > 2 {
            n >>= 1;
            let (first, second) = x.split_at_mut(n);
            let second = &mut second[..n];
            let lm = lm - 1;
            let half_blocks = (blocks + 1) >> 1;

            let pulse_cap = i32::from(LOG_N[self.band]) + lm * (1 << BITRES);
            let offset = (pulse_cap >> 1) - QTHETA_OFFSET;
            let qn = compute_qn(n, b, offset, pulse_cap, false);

            let mut itheta = stereo_itheta(first, second, false);
            let tell = self.enc.tell_frac();
            if qn != 1 {
                itheta = (itheta * qn + 8192) >> 14;
                if blocks > 1 {
                    self.enc.uint(itheta as u32, qn as u32 + 1);
                } else {
                    // Triangular distribution.
                    let half = qn >> 1;
                    let ft = (half + 1) * (half + 1);
                    let (fl, fs) = if itheta <= half {
                        ((itheta * (itheta + 1)) >> 1, itheta + 1)
                    } else {
                        (
                            ft - (((qn + 1 - itheta) * (qn + 2 - itheta)) >> 1),
                            qn + 1 - itheta,
                        )
                    };
                    self.enc.encode(fl as u32, (fl + fs) as u32, ft as u32);
                }
                itheta = itheta * 16384 / qn;
            }

            let mut theta = self.finish_theta(itheta, tell, n);
            b -= theta.qalloc;
            // Forward masking: favour the earlier half of short blocks.
            if blocks > 1 && (theta.itheta & 0x3fff) != 0 {
                if theta.itheta > 8192 {
                    theta.delta -= theta.delta >> (4 - lm);
                } else {
                    theta.delta = 0.min(theta.delta + ((n as i32) << BITRES >> (5 - lm)));
                }
            }
            let mbits = 0.max(b.min((b - theta.delta) / 2));
            let sbits = b - mbits;
            self.remaining_bits -= theta.qalloc;

            self.split(
                first,
                second,
                mbits,
                sbits,
                theta.itheta,
                |me, half, bits| {
                    me.mono(half, bits, half_blocks, lm, false);
                },
            );
        } else {
            let mut q = bits2pulses(cache, b);
            let mut curr_bits = pulses2bits(cache, q);
            self.remaining_bits -= curr_bits;
            while self.remaining_bits < 0 && q > 0 {
                self.remaining_bits += curr_bits;
                q -= 1;
                curr_bits = pulses2bits(cache, q);
                self.remaining_bits -= curr_bits;
            }
            if q != 0 {
                alg_quant(x, get_pulses(q), self.spread, blocks, self.enc);
            }
        }
    }

    fn finish_theta(&mut self, itheta: i32, tell: i32, n: usize) -> Theta {
        let qalloc = self.enc.tell_frac() - tell;
        let delta = if itheta == 0 {
            -16384
        } else if itheta == 16384 {
            16384
        } else {
            let imid = bitexact_cos(itheta as i16);
            let iside = bitexact_cos((16384 - itheta) as i16);
            frac_mul16(
                (n as i32 - 1) << 7,
                bitexact_log2tan(i32::from(iside), i32::from(imid)),
            )
        };
        Theta {
            itheta,
            qalloc,
            delta,
        }
    }

    /// Codes the two halves, the larger budget first so that whatever it
    /// leaves unused can go to the other.
    fn split(
        &mut self,
        first: &mut [f32],
        second: &mut [f32],
        mut mbits: i32,
        mut sbits: i32,
        itheta: i32,
        mut code: impl FnMut(&mut Self, &mut [f32], i32),
    ) {
        let before = self.remaining_bits;
        if mbits >= sbits {
            code(self, first, mbits);
            let rebalance = mbits - (before - self.remaining_bits);
            if rebalance > 3 << BITRES && itheta != 0 {
                sbits += rebalance - (3 << BITRES);
            }
            code(self, second, sbits);
        } else {
            code(self, second, sbits);
            let rebalance = sbits - (before - self.remaining_bits);
            if rebalance > 3 << BITRES && itheta != 16384 {
                mbits += rebalance - (3 << BITRES);
            }
            code(self, first, mbits);
        }
    }
}

fn frac_mul16(a: i32, b: i32) -> i32 {
    (16384 + i32::from(a as i16) * i32::from(b as i16)) >> 15
}

fn bitexact_cos(x: i16) -> i16 {
    let tmp = (4096 + i32::from(x) * i32::from(x)) >> 13;
    let x2 = i32::from(tmp as i16);
    let x2 = (32767 - x2) + frac_mul16(x2, -7651 + frac_mul16(x2, 8277 + frac_mul16(-626, x2)));
    (1 + i32::from(x2 as i16)) as i16
}

/// Both arguments are positive 16-bit values: the quantized angles keep them
/// well away from zero.
fn bitexact_log2tan(isin: i32, icos: i32) -> i32 {
    let lc = ilog(icos as u32);
    let ls = ilog(isin as u32);
    let icos = icos.wrapping_shl((15 - lc) as u32);
    let isin = isin.wrapping_shl((15 - ls) as u32);
    (ls - lc) * (1 << 11) + frac_mul16(isin, frac_mul16(isin, -2597) + 7932)
        - frac_mul16(icos, frac_mul16(icos, -2597) + 7932)
}

/// The pulse cache of a band: a length followed by the cost of each entry.
fn pulse_cache(band: usize, lm: i32) -> &'static [u8] {
    // The table has -1 for combinations that the partitioning never reaches.
    let start = CACHE_INDEX[(lm + 1) as usize * NB_BANDS + band];
    &CACHE_BITS[usize::try_from(start).unwrap_or(0)..]
}

fn get_pulses(i: usize) -> usize {
    if i < 8 {
        i
    } else {
        (8 + (i & 7)) << ((i >> 3) - 1)
    }
}

/// The cache entry whose cost is closest to `bits`.
fn bits2pulses(cache: &[u8], bits: i32) -> usize {
    let mut lo = 0;
    let mut hi = usize::from(cache[0]);
    let bits = bits - 1;
    for _ in 0..6 {
        let mid = (lo + hi + 1) >> 1;
        if i32::from(cache[mid]) >= bits {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let low = if lo == 0 { -1 } else { i32::from(cache[lo]) };
    if bits - low <= i32::from(cache[hi]) - bits {
        lo
    } else {
        hi
    }
}

fn pulses2bits(cache: &[u8], pulses: usize) -> i32 {
    if pulses == 0 {
        0
    } else {
        i32::from(cache[pulses]) + 1
    }
}

/// Range codes the index of pulse vector `y`, which holds `pulses` pulses in
/// total, among all such vectors.
fn cwrs_encode(y: &[i32], pulses: usize, enc: &mut RangeEncoder<'_>) {
    let n = y.len();
    // One row of U(n, k), advanced in place from n = 2 upwards.
    let mut u = [0u32; MAX_PULSES + 2];
    for (k, v) in u.iter_mut().enumerate().take(pulses + 2).skip(1) {
        *v = ((k << 1) - 1) as u32;
    }

    let mut k = y[n - 1].unsigned_abs() as usize;
    let mut idx = u32::from(y[n - 1] < 0);
    let mut j = n - 2;
    idx = idx.wrapping_add(u[k]);
    k += y[j].unsigned_abs() as usize;
    if y[j] < 0 {
        idx = idx.wrapping_add(u[k + 1]);
    }

    while j > 0 {
        j -= 1;
        let mut ui0 = 0u32;
        for t in 1..pulses + 2 {
            let ui1 = u[t].wrapping_add(u[t - 1]).wrapping_add(ui0);
            u[t - 1] = ui0;
            ui0 = ui1;
        }
        u[pulses + 1] = ui0;
        idx = idx.wrapping_add(u[k]);
        k += y[j].unsigned_abs() as usize;
        if y[j] < 0 {
            idx = idx.wrapping_add(u[k + 1]);
        }
    }
    let count = u[k].wrapping_add(u[k + 1]);
    enc.uint(idx, count);
}

fn exp_rotation1(x: &mut [f32], stride: usize, c: f32, s: f32) {
    let rotate = |x: &mut [f32], i: usize| {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 - s * x2;
    };
    for i in 0..x.len().saturating_sub(stride) {
        rotate(x, i);
    }
    for i in (0..x.len().saturating_sub(2 * stride)).rev() {
        rotate(x, i);
    }
}

/// Spreads energy between neighbouring coefficients before the pulse search,
/// to avoid tonal artifacts when there are few pulses.
fn exp_rotation(x: &mut [f32], stride: usize, pulses: usize, spread: Spread) {
    let len = x.len();
    if 2 * pulses >= len || spread == Spread::None {
        return;
    }
    let factor = [15, 10, 5][spread as usize - 1];
    let gain = len as f32 / (len + factor * pulses) as f32;
    let theta = 0.5 * gain * gain;
    let c = (FRAC_PI_2 * theta).cos();
    let s = (FRAC_PI_2 * theta).sin();

    let mut stride2 = 0;
    if len >= 8 * stride {
        stride2 = 1;
        while (stride2 * stride2 + stride2) * stride + (stride >> 2) < len {
            stride2 += 1;
        }
    }
    let block = len / stride;
    for chunk in x.chunks_exact_mut(block).take(stride) {
        exp_rotation1(chunk, 1, c, -s);
        if stride2 > 0 {
            exp_rotation1(chunk, stride2, s, -c);
        }
    }
}

/// Greedy search for the `pulses`-pulse vector closest in angle to `x`, which
/// is then coded. `x` is used as scratch space.
fn alg_quant(
    x: &mut [f32],
    pulses: usize,
    spread: Spread,
    blocks: usize,
    enc: &mut RangeEncoder<'_>,
) {
    let n = x.len();
    let mut y = [0.0f32; MAX_BAND];
    let mut iy = [0i32; MAX_BAND];
    let mut negative = [false; MAX_BAND];
    let y = &mut y[..n];
    let iy = &mut iy[..n];
    let negative = &mut negative[..n];

    exp_rotation(x, blocks, pulses, spread);

    for (v, neg) in x.iter_mut().zip(negative.iter_mut()) {
        if *v <= 0.0 {
            *neg = true;
            *v = -*v;
        }
    }

    let mut xy = 0.0f32;
    let mut yy = 0.0f32;
    let mut left = pulses as i32;

    // With many pulses, start from a projection onto the pyramid.
    if pulses > n >> 1 {
        let mut sum = 0.0f32;
        for &v in x.iter() {
            sum += v;
        }
        if !(sum > EPS && sum < 64.0) {
            x.fill(0.0);
            x[0] = 1.0;
            sum = 1.0;
        }
        let rcp = (pulses as i32 - 1) as f32 / sum;
        for j in 0..n {
            iy[j] = (rcp * x[j]).floor() as i32;
            y[j] = iy[j] as f32;
            yy += y[j] * y[j];
            xy += x[j] * y[j];
            y[j] *= 2.0;
            left -= iy[j];
        }
    }

    if left > n as i32 + 3 {
        iy[0] += left;
        left = 0;
    }

    for _ in 0..left {
        let mut best = 0;
        let mut best_num = -1e15f32;
        let mut best_den = 0.0f32;
        yy += 1.0;
        for j in 0..n {
            let rxy = xy + x[j];
            let ryy = yy + y[j];
            let rxy = rxy * rxy;
            if best_den * rxy > ryy * best_num {
                best_den = ryy;
                best_num = rxy;
                best = j;
            }
        }
        xy += x[best];
        yy += y[best];
        y[best] += 2.0;
        iy[best] += 1;
    }

    for (v, &neg) in iy.iter_mut().zip(negative.iter()) {
        if neg {
            *v = -*v;
        }
    }
    cwrs_encode(iy, pulses, enc);
}

/// Number of quantization steps for the split angle.
fn compute_qn(n: usize, b: i32, offset: i32, pulse_cap: i32, stereo: bool) -> i32 {
    const EXP2_TABLE8: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let mut n2 = 2 * n as i32 - 1;
    if stereo && n == 2 {
        n2 -= 1;
    }
    let qb = (b - pulse_cap - (4 << BITRES)).min((b + n2 * offset) / n2);
    let qb = qb.min(8 << BITRES);
    if qb < 1 << (BITRES - 1) {
        return 1;
    }
    let qn = EXP2_TABLE8[(qb & 7) as usize] >> (14 - (qb >> BITRES));
    ((qn + 1) >> 1) << 1
}

/// The angle between the energies of mid and side (`stereo`), or of the two
/// halves of a split band, scaled to 0..=16384.
fn stereo_itheta(x: &[f32], y: &[f32], stereo: bool) -> i32 {
    let mut mid = EPS;
    let mut side = EPS;
    if stereo {
        for (&l, &r) in x.iter().zip(y) {
            let m = 0.5 * (l + r);
            let s = 0.5 * (l - r);
            mid += m * m;
            side += s * s;
        }
    } else {
        for (&a, &b) in x.iter().zip(y) {
            mid += a * a;
            side += b * b;
        }
    }
    let it = (0.5 + 16384.0 * FRAC_2_PI * side.sqrt().atan2(mid.sqrt())).floor();
    (it as i32).clamp(0, 16384)
}

/// Downmixes into `x`, weighting each channel by its band energy.
fn intensity_stereo(x: &mut [f32], y: &[f32], left: f32, right: f32) {
    let norm = EPS + (EPS + left * left + right * right).sqrt();
    let a1 = left / norm;
    let a2 = right / norm;
    for (x, &y) in x.iter_mut().zip(y) {
        *x = a1 * *x + a2 * y;
    }
}

/// Rotates left/right into mid/side.
fn stereo_split(x: &mut [f32], y: &mut [f32]) {
    for (x, y) in x.iter_mut().zip(y) {
        let l = FRAC_1_SQRT_2 * *x;
        let r = FRAC_1_SQRT_2 * *y;
        *x = l + r;
        *y = r - l;
    }
}

/// Turns `stride` interleaved blocks of `n0` into `stride` consecutive ones.
fn deinterleave(x: &mut [f32], n0: usize, stride: usize) {
    let mut tmp = [0.0f32; MAX_BAND];
    for i in 0..stride {
        for j in 0..n0 {
            tmp[i * n0 + j] = x[j * stride + i];
        }
    }
    x[..n0 * stride].copy_from_slice(&tmp[..n0 * stride]);
}
