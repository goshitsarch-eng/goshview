//! RFC 6716 section 4.3.2: coarse, fine and final band energy quantization.
//!
//! Band arrays are laid out as all left bands followed by all right bands.
//! `old` holds the quantized energies the decoder will reconstruct, which
//! predict the next frame.

use crate::CHANNELS;
use crate::range::RangeEncoder;
use crate::tables::{E_PROB_MODEL, NB_BANDS, SMALL_ENERGY_ICDF};

pub(crate) type BandValues = [f32; CHANNELS * NB_BANDS];

/// Maximum number of fine energy bits per band and channel.
pub(crate) const MAX_FINE: i32 = 8;

const LAPLACE_MINP: u32 = 1;
const LAPLACE_NMIN: u32 = 16;

/// Size of the scratch buffer for the trial intra encoding. Larger than any
/// packet the encoder produces.
const INTRA_BUF: usize = 512;

fn laplace_freq1(fs0: u32, decay: i32) -> u32 {
    let ft = 32768 - LAPLACE_MINP * (2 * LAPLACE_NMIN) - fs0;
    (ft * (16384 - decay) as u32) >> 15
}

/// Encodes `value` with a Laplace-like distribution, clamping it to what the
/// distribution can represent.
fn laplace_encode(enc: &mut RangeEncoder<'_>, value: &mut i32, mut fs: u32, decay: i32) {
    let mut fl = 0u32;
    let mut val = *value;
    if val != 0 {
        let s = -i32::from(val < 0);
        val = (val + s) ^ s;
        fl = fs;
        fs = laplace_freq1(fs, decay);
        let mut i = 1;
        while fs > 0 && i < val {
            fs *= 2;
            fl += fs + 2 * LAPLACE_MINP;
            fs = ((fs as i32 * decay) >> 15) as u32;
            i += 1;
        }
        if fs == 0 {
            let ndi_max = (32768u32.wrapping_sub(fl) + LAPLACE_MINP - 1) as i32;
            let ndi_max = (ndi_max - s) >> 1;
            let di = (val - i).min(ndi_max - 1);
            fl = fl.wrapping_add(((2 * di + 1 + s) as u32).wrapping_mul(LAPLACE_MINP));
            fs = (LAPLACE_MINP as i32).min(32768u32.wrapping_sub(fl) as i32) as u32;
            *value = (i + di + s) ^ s;
        } else {
            fs += LAPLACE_MINP;
            fl += fs & !s as u32;
        }
    }
    enc.encode_bin(fl, fl + fs, 15);
}

/// One coarse quantization pass. Returns how far the coded values had to be
/// clipped from the ideal ones.
#[allow(clippy::too_many_arguments)]
fn coarse_pass(
    band_log_e: &BandValues,
    old: &mut BandValues,
    budget: i32,
    tell: i32,
    error: &mut BandValues,
    enc: &mut RangeEncoder<'_>,
    intra: bool,
    max_decay: f32,
) -> i32 {
    let prob_model = &E_PROB_MODEL[usize::from(intra)];
    let coef: f32 = if intra { 0.0 } else { 16384.0 / 32768.0 };
    let beta: f32 = if intra {
        4915.0 / 32768.0
    } else {
        6554.0 / 32768.0
    };
    let mut prev = [0.0f32; CHANNELS];
    let mut badness = 0;

    if tell + 3 <= budget {
        enc.bit_logp(intra, 3);
    }

    for i in 0..NB_BANDS {
        for (c, prev) in prev.iter_mut().enumerate() {
            let idx = c * NB_BANDS + i;
            let x = band_log_e[idx];
            let old_e = if old[idx] > -9.0 { old[idx] } else { -9.0 };
            let f = x - coef * old_e - *prev;
            let mut qi = (0.5 + f).floor() as i32;
            let decay_bound = (if old[idx] > -28.0 { old[idx] } else { -28.0 }) - max_decay;
            if qi < 0 && x < decay_bound {
                qi += (decay_bound - x) as i32;
                if qi > 0 {
                    qi = 0;
                }
            }
            let qi0 = qi;
            let tell = enc.tell();
            let bits_left = budget - tell - (3 * CHANNELS * (NB_BANDS - i)) as i32;
            if i != 0 && bits_left < 30 {
                if bits_left < 24 {
                    qi = qi.min(1);
                }
                if bits_left < 16 {
                    qi = qi.max(-1);
                }
            }
            if budget - tell >= 15 {
                let pi = 2 * i;
                laplace_encode(
                    enc,
                    &mut qi,
                    u32::from(prob_model[pi]) << 7,
                    i32::from(prob_model[pi + 1]) << 6,
                );
            } else if budget - tell >= 2 {
                qi = qi.clamp(-1, 1);
                let sym = (2 * qi) ^ -i32::from(qi < 0);
                enc.icdf(sym as usize, &SMALL_ENERGY_ICDF, 2);
            } else if budget - tell >= 1 {
                qi = qi.clamp(-1, 0);
                enc.bit_logp(qi != 0, 1);
            } else {
                qi = -1;
            }
            error[idx] = f - qi as f32;
            badness += (qi0 - qi).abs();
            let q = qi as f32;
            old[idx] = coef * old_e + *prev + q;
            *prev = *prev + q - beta * q;
        }
    }
    badness
}

/// Codes the coarse energies, trying both intra and inter prediction and
/// keeping the better one.
pub(crate) fn quant_coarse_energy(
    band_log_e: &BandValues,
    old: &mut BandValues,
    budget: i32,
    error: &mut BandValues,
    enc: &mut RangeEncoder<'_>,
    available_bytes: usize,
) {
    let tell = enc.tell();
    let mut max_decay = 0.125 * available_bytes as f32;
    if max_decay > 16.0 {
        max_decay = 16.0;
    }

    if tell + 3 > budget {
        coarse_pass(band_log_e, old, budget, tell, error, enc, false, max_decay);
        return;
    }

    let mut intra_buf = [0u8; INTRA_BUF];
    let len = enc.storage().min(INTRA_BUF);
    let mut enc_intra = enc.fork(&mut intra_buf[..len]);
    let mut old_intra = *old;
    let mut error_intra = [0.0f32; CHANNELS * NB_BANDS];

    let bad_intra = coarse_pass(
        band_log_e,
        &mut old_intra,
        budget,
        tell,
        &mut error_intra,
        &mut enc_intra,
        true,
        max_decay,
    );
    let tell_intra = enc_intra.tell();

    let bad_inter = coarse_pass(band_log_e, old, budget, tell, error, enc, false, max_decay);
    let tell_inter = enc.tell();

    // Choose intra if inter had worse clipping or used more bits.
    if !enc_intra.has_error()
        && (bad_intra < bad_inter || (bad_intra == bad_inter && tell_intra < tell_inter))
    {
        enc.adopt(&enc_intra);
        *old = old_intra;
        *error = error_intra;
    }
}

pub(crate) fn quant_fine_energy(
    old: &mut BandValues,
    error: &mut BandValues,
    fine_quant: &[i32; NB_BANDS],
    enc: &mut RangeEncoder<'_>,
) {
    for (i, &bits) in fine_quant.iter().enumerate() {
        if bits <= 0 {
            continue;
        }
        let frac = 1 << bits;
        for c in 0..CHANNELS {
            let idx = c * NB_BANDS + i;
            let mut q2 = ((error[idx] + 0.5) * frac as f32).floor() as i32;
            if q2 > frac - 1 {
                q2 = frac - 1;
            }
            if q2 < 0 {
                q2 = 0;
            }
            enc.bits(q2 as u32, bits as u32);
            let offset = (q2 as f32 + 0.5) / frac as f32 - 0.5;
            old[idx] += offset;
            error[idx] -= offset;
        }
    }
}

/// Spends the bits left at the end of the packet on one more energy bit per
/// band, in priority order.
pub(crate) fn quant_energy_finalise(
    old: &mut BandValues,
    error: &BandValues,
    fine_quant: &[i32; NB_BANDS],
    fine_priority: &[bool; NB_BANDS],
    mut bits_left: i32,
    enc: &mut RangeEncoder<'_>,
) {
    for prio in [false, true] {
        for i in 0..NB_BANDS {
            if bits_left < CHANNELS as i32 {
                break;
            }
            if fine_quant[i] >= MAX_FINE || fine_priority[i] != prio {
                continue;
            }
            for c in 0..CHANNELS {
                let idx = c * NB_BANDS + i;
                let q2 = u32::from(error[idx] >= 0.0);
                enc.bits(q2, 1);
                let offset = (q2 as f32 - 0.5) / (1 << (fine_quant[i] + 1)) as f32;
                old[idx] += offset;
                bits_left -= 1;
            }
        }
    }
}
