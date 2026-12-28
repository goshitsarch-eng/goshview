//! TailOpus: a CELT-only Opus (RFC 6716) encoder, ported from
//! `shared/TailOpus.c` with bit-exact output.
//!
//! The format is fixed: 48 kHz stereo, 20 ms frames, fullband. Every packet
//! starts with TOC byte `0xFC` and can be decoded by any Opus decoder.
//!
//! ```
//! use goshview_opus::{Encoder, FRAME_SAMPLES, MAX_PACKET_LEN};
//!
//! let mut encoder = Encoder::new(128_000);
//! let pcm = [0.0f32; FRAME_SAMPLES]; // 960 interleaved L/R pairs
//! let mut packet = [0u8; MAX_PACKET_LEN];
//! let len = encoder.encode_f32(&pcm, &mut packet)?;
//! assert_eq!(packet[..len][0], 0xFC);
//! # Ok::<(), goshview_opus::EncodeError>(())
//! ```
//!
//! Encoding does not allocate.

// Incorporates RFC 6716 / Opus reference probability tables, range coder,
// bit allocation and PVQ/CWRS algorithms derived from libopus:
//
// Copyright 2001-2011 Xiph.Org, Skype Limited, Octasic,
//                     Jean-Marc Valin, Timothy B. Terriberry,
//                     CSIRO, Gregory Maxwell, Mark Borgerding,
//                     Erik de Castro Lopo
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions
// are met:
//
// - Redistributions of source code must retain the above copyright
// notice, this list of conditions and the following disclaimer.
//
// - Redistributions in binary form must reproduce the above copyright
// notice, this list of conditions and the following disclaimer in the
// documentation and/or other materials provided with the distribution.
//
// - Neither the name of Internet Society, IETF or IETF Trust, nor the
// names of specific contributors, may be used to endorse or promote
// products derived from this software without specific prior written
// permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
// ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
// LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
// A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
// OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
// EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
// PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
// PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
// LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
// NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
// SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

#![forbid(unsafe_code)]

mod alloc;
mod analysis;
mod bands;
mod energy;
mod mdct;
mod range;
mod tables;
#[cfg(test)]
mod tests;

use std::fmt;

use alloc::compute_allocation;
use analysis::{
    Spread, analyze_alloc_trim, analyze_dual_stereo, analyze_dynalloc, analyze_spread, band_range,
    detect_transient,
};
use bands::BandEncoder;
use energy::{quant_coarse_energy, quant_energy_finalise, quant_fine_energy};
use mdct::{Mdct, OVERLAP};
use range::RangeEncoder;
use tables::{CACHE_CAPS_LM3_STEREO, E_BANDS, E_MEANS_Q4, NB_BANDS, SPREAD_ICDF, TRIM_ICDF};

/// Sample rate of the PCM input, in Hz.
pub const SAMPLE_RATE: u32 = 48_000;
/// Number of interleaved channels (left, right).
pub const CHANNELS: usize = 2;
/// Samples per channel in one 20 ms frame.
pub const FRAME_SIZE: usize = 960;
/// Interleaved samples in one frame: the length [`Encoder`] expects.
pub const FRAME_SAMPLES: usize = FRAME_SIZE * CHANNELS;
/// Lowest bitrate; lower requests are raised to it.
pub const MIN_BITRATE: u32 = 16_000;
/// Highest bitrate; higher requests are lowered to it.
pub const MAX_BITRATE: u32 = 192_000;
/// Longest packet the encoder can produce, at [`MAX_BITRATE`].
pub const MAX_PACKET_LEN: usize = (MAX_BITRATE / 400) as usize + 1;
/// Smallest output buffer the encoder accepts.
pub const MIN_PACKET_BUFFER: usize = 4;

/// Config 31 (CELT fullband, 20 ms), stereo, one frame per packet.
const TOC: u8 = 0xFC;
/// A frame whose pre-emphasized peak (16-bit scale) is below this is silence.
const SILENCE_PEAK: f32 = 0.35;
const PREEMPH: f32 = 0.850_006_1;
const SIG_SCALE: f32 = 32768.0;
const EPS: f32 = 1e-27;
/// Short blocks in a transient frame.
const SHORT_BLOCKS: usize = 8;
/// One channel of pre-emphasized input, preceded by the previous frame's tail.
const PREEMPH_LEN: usize = OVERLAP + FRAME_SIZE;

/// Why a frame was not encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The input was not exactly [`FRAME_SAMPLES`] long. The encoder state is
    /// unchanged.
    FrameSize {
        /// Number of samples passed in.
        samples: usize,
    },
    /// The output buffer was shorter than [`MIN_PACKET_BUFFER`]. The encoder
    /// state is unchanged.
    BufferTooSmall {
        /// Length of the buffer passed in.
        len: usize,
    },
    /// The range coder ran out of space, so no packet was produced. The
    /// frame still counts as consumed.
    Overflow,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::FrameSize { samples } => {
                write!(f, "expected {FRAME_SAMPLES} samples, got {samples}")
            }
            Self::BufferTooSmall { len } => write!(
                f,
                "output buffer of {len} bytes is shorter than {MIN_PACKET_BUFFER}"
            ),
            Self::Overflow => f.write_str("range coder overflow"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Encoder for one continuous 48 kHz stereo stream.
///
/// Packets are constant bitrate (`bitrate / 400` payload bytes plus the TOC
/// byte), except that silent frames shrink to 3 bytes.
pub struct Encoder {
    bitrate: u32,
    target_bytes: usize,
    last_coded_bands: usize,
    spread: Spread,
    tonal_avg: i32,
    consec_transient: u32,
    preemph_mem: [f32; CHANNELS],
    overlap_mem: [[f32; OVERLAP]; CHANNELS],
    /// Band energies as the decoder has reconstructed them.
    old_band_e: [f32; CHANNELS * NB_BANDS],
    mdct: Mdct,
    /// Range coder state of the last packet, to compare with a decoder.
    #[cfg(test)]
    final_range: u32,
}

impl Encoder {
    /// Creates an encoder. `bitrate_bps` is clamped to
    /// [`MIN_BITRATE`]`..=`[`MAX_BITRATE`].
    pub fn new(bitrate_bps: u32) -> Self {
        let bitrate = bitrate_bps.clamp(MIN_BITRATE, MAX_BITRATE);
        Self {
            bitrate,
            // Bytes per 20 ms frame.
            target_bytes: (bitrate / 400) as usize,
            last_coded_bands: NB_BANDS,
            spread: Spread::Normal,
            tonal_avg: 256,
            consec_transient: 0,
            preemph_mem: [0.0; CHANNELS],
            overlap_mem: [[0.0; OVERLAP]; CHANNELS],
            old_band_e: [0.0; CHANNELS * NB_BANDS],
            mdct: Mdct::new(),
            #[cfg(test)]
            final_range: 0,
        }
    }

    /// The bitrate in use, after clamping.
    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate
    }

    /// Encodes one frame of interleaved float PCM with full scale at ±1.0.
    ///
    /// Non-finite samples are treated as 0 and the rest are clamped to ±4.0.
    /// `pcm` must hold [`FRAME_SAMPLES`] values. The packet is written to the
    /// start of `out` and its length returned. If `out` is shorter than the
    /// target packet size the frame is encoded at a lower bitrate to fit.
    pub fn encode_f32(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, EncodeError> {
        let pcm = check_args(pcm, out)?;
        let (input, peak) = self.preemphasize(|i| {
            let s = pcm[i];
            let s = if s.is_finite() { s } else { 0.0 };
            s.clamp(-4.0, 4.0) * SIG_SCALE
        });
        self.encode_frame(&input, peak, out)
    }

    /// Encodes one frame of interleaved 16-bit PCM.
    ///
    /// Equivalent to [`encode_f32`](Self::encode_f32) with every sample
    /// divided by 32768.
    pub fn encode_i16(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize, EncodeError> {
        let pcm = check_args(pcm, out)?;
        let (input, peak) = self.preemphasize(|i| f32::from(pcm[i]));
        self.encode_frame(&input, peak, out)
    }

    /// Applies pre-emphasis to the interleaved frame read through `sample`
    /// (16-bit scale), and returns it with its peak magnitude.
    fn preemphasize(
        &mut self,
        sample: impl Fn(usize) -> f32,
    ) -> ([[f32; PREEMPH_LEN]; CHANNELS], f32) {
        let mut input = [[0.0f32; PREEMPH_LEN]; CHANNELS];
        let mut peak = 0.0f32;
        for (c, buf) in input.iter_mut().enumerate() {
            let (head, body) = buf.split_at_mut(OVERLAP);
            head.copy_from_slice(&self.overlap_mem[c]);
            for v in head.iter() {
                peak = peak.max(v.abs());
            }
            let mut mem = self.preemph_mem[c];
            for (i, v) in body.iter_mut().enumerate() {
                let scaled = sample(i * CHANNELS + c);
                *v = scaled - PREEMPH * mem;
                mem = scaled;
                peak = peak.max(v.abs());
            }
            self.preemph_mem[c] = mem;
            self.overlap_mem[c].copy_from_slice(&buf[FRAME_SIZE..]);
        }
        (input, peak)
    }

    /// Writes the packet for one pre-emphasized frame. `out` holds at least
    /// [`MIN_PACKET_BUFFER`] bytes.
    fn encode_frame(
        &mut self,
        input: &[[f32; PREEMPH_LEN]; CHANNELS],
        peak: f32,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        out[0] = TOC;

        if peak < SILENCE_PEAK {
            let mut enc = RangeEncoder::new(&mut out[1..3]);
            enc.bit_logp(true, 15);
            enc.done();
            #[cfg(test)]
            {
                self.final_range = enc.range();
            }
            self.old_band_e = [-28.0; CHANNELS * NB_BANDS];
            self.consec_transient = 0;
            return finish(&enc, 3);
        }

        let payload_bytes = self.target_bytes.min(out.len() - 1);
        let mut enc = RangeEncoder::new(&mut out[1..=payload_bytes]);
        let total_bits = payload_bytes as i32 * 8;

        // Header flags (RFC 6716 table 56).
        if enc.tell() + 16 <= total_bits {
            enc.bit_logp(false, 15); // silence
        }
        if enc.tell() + 16 <= total_bits {
            enc.bit_logp(false, 1); // post-filter
        }
        let mut transient = false;
        if enc.tell() + 3 <= total_bits {
            transient = detect_transient(input);
            enc.bit_logp(transient, 3);
        }

        // MDCT, then normalize each band to unit energy.
        let mut x = [0.0f32; CHANNELS * FRAME_SIZE];
        for (input, x) in input.iter().zip(x.as_chunks_mut::<FRAME_SIZE>().0) {
            if transient {
                for b in 0..SHORT_BLOCKS {
                    self.mdct
                        .forward(&input[b * OVERLAP..], &mut x[b..], 3, SHORT_BLOCKS);
                }
            } else {
                self.mdct.forward(input, x, 0, 1);
            }
        }

        let mut band_e = [0.0f32; CHANNELS * NB_BANDS];
        let mut band_log_e = [0.0f32; CHANNELS * NB_BANDS];
        for (c, channel) in x.as_chunks_mut::<FRAME_SIZE>().0.iter_mut().enumerate() {
            for (i, &mean) in E_MEANS_Q4.iter().enumerate() {
                let band = &mut channel[band_range(i)];
                let mut sum = EPS;
                for &v in band.iter() {
                    sum += v * v;
                }
                let amp = sum.sqrt();
                band_e[c * NB_BANDS + i] = amp;
                band_log_e[c * NB_BANDS + i] = amp.log2() - f32::from(mean) * (1.0 / 16.0);
                let g = 1.0 / (EPS + amp);
                for v in band {
                    *v *= g;
                }
            }
        }

        let mut error = [0.0f32; CHANNELS * NB_BANDS];
        quant_coarse_energy(
            &band_log_e,
            &mut self.old_band_e,
            total_bits,
            &mut error,
            &mut enc,
            payload_bytes,
        );

        // Time/frequency resolution: tf_res is 1 in every band of a transient
        // frame, which together with tf_select 0 means no change.
        {
            let mut tell = enc.tell();
            let mut logp = if transient { 2 } else { 4 };
            let tf_select_rsv = tell + logp < total_bits;
            let budget = total_bits - i32::from(tf_select_rsv);
            let mut curr = false;
            for _ in 0..NB_BANDS {
                if tell + logp <= budget {
                    enc.bit_logp(transient ^ curr, logp as u32);
                    tell = enc.tell();
                    curr = transient;
                }
                logp = if transient { 4 } else { 5 };
            }
            // tf_select only makes a difference for transient frames.
            if tf_select_rsv && transient {
                enc.bit_logp(false, 1);
            }
        }

        // Spreading.
        if enc.tell() + 4 <= total_bits {
            self.spread = if transient || payload_bytes < 20 {
                Spread::Normal
            } else {
                analyze_spread(&x, &mut self.tonal_avg, self.spread)
            };
            enc.icdf(self.spread as usize, &SPREAD_ICDF, 5);
        } else {
            self.spread = Spread::Normal;
        }

        // Caps and dynamic allocation (band boosts).
        let cap: [i32; NB_BANDS] = std::array::from_fn(|i| {
            let bins = band_range(i).len() as i32;
            ((i32::from(CACHE_CAPS_LM3_STEREO[i]) + 64) * CHANNELS as i32 * bins) >> 2
        });
        let mut offsets = if payload_bytes >= 32 {
            analyze_dynalloc(&band_log_e)
        } else {
            [0; NB_BANDS]
        };

        let mut dynalloc_logp = 6;
        let total_bits_q3 = total_bits << 3;
        let mut total_boost = 0;
        let mut tell_q3 = enc.tell_frac();
        let max_boost = ((total_bits_q3 - tell_q3) >> 1).max(0);
        for (i, offset) in offsets.iter_mut().enumerate() {
            let width = CHANNELS as i32 * (i32::from(E_BANDS[i + 1] - E_BANDS[i]) << 3);
            let quanta = (width << 3).min((6 << 3).max(width));
            let mut loop_logp = dynalloc_logp;
            let mut boost = 0;
            let mut flags = 0;
            while tell_q3 + (loop_logp << 3) < total_bits_q3 - total_boost && boost < cap[i] {
                let flag = flags < *offset && total_boost + quanta <= max_boost;
                enc.bit_logp(flag, loop_logp as u32);
                tell_q3 = enc.tell_frac();
                if !flag {
                    break;
                }
                boost += quanta;
                total_boost += quanta;
                loop_logp = 1;
                flags += 1;
            }
            if flags > 0 {
                dynalloc_logp = 2.max(dynalloc_logp - 1);
            }
            *offset = boost;
        }

        // Allocation trim.
        let mut alloc_trim = 5;
        if tell_q3 + (6 << 3) <= total_bits_q3 - total_boost {
            alloc_trim = analyze_alloc_trim(&x, &band_log_e);
            enc.icdf(alloc_trim as usize, &TRIM_ICDF, 7);
        }

        // Stereo mode and bit allocation.
        let dual_stereo = analyze_dual_stereo(&x);
        let eff_rate = ((8 * payload_bytes as i32 - 80) >> 3) * 2 / 5;
        let intensity = match eff_rate {
            ..35 => 8,
            35..50 => 12,
            50..68 => 16,
            68..84 => 18,
            84..102 => 19,
            102..130 => 20,
            _ => NB_BANDS,
        };

        let mut bits_rem = total_bits_q3 - enc.tell_frac() - 1;
        let anti_collapse_rsv = if transient && bits_rem >= 5 << 3 {
            1 << 3
        } else {
            0
        };
        bits_rem -= anti_collapse_rsv;

        let alloc = compute_allocation(
            &offsets,
            &cap,
            alloc_trim,
            intensity,
            dual_stereo,
            bits_rem,
            &mut enc,
            self.last_coded_bands,
        );
        self.last_coded_bands = alloc.coded_bands;

        quant_fine_energy(
            &mut self.old_band_e,
            &mut error,
            &alloc.fine_quant,
            &mut enc,
        );

        // Band shapes.
        let blocks = if transient { SHORT_BLOCKS } else { 1 };
        let pvq_total_bits = total_bits_q3 - anti_collapse_rsv;
        let mut balance = alloc.balance;
        let mut dual_stereo = alloc.dual_stereo;
        let (left, right) = x.split_at_mut(FRAME_SIZE);
        for i in 0..NB_BANDS {
            let tell = enc.tell_frac();
            if i != 0 {
                balance -= tell;
            }
            let remaining_bits = pvq_total_bits - tell - 1;
            let mut b = 0;
            if i < alloc.coded_bands {
                let curr_balance = balance / 3.min((alloc.coded_bands - i) as i32);
                b = 0.max(16383.min((remaining_bits + 1).min(alloc.pulses[i] + curr_balance)));
            }
            if i == alloc.intensity {
                dual_stereo = false;
            }

            let x = &mut left[band_range(i)];
            let y = &mut right[band_range(i)];
            let mut band = BandEncoder {
                enc: &mut enc,
                band: i,
                intensity: alloc.intensity,
                spread: self.spread,
                remaining_bits,
            };
            if dual_stereo {
                band.mono(x, b / 2, blocks, 3, true);
                band.mono(y, b / 2, blocks, 3, true);
            } else {
                band.stereo(x, y, b, blocks, &band_e);
            }
            balance += alloc.pulses[i] + tell;
        }

        // Anti-collapse flag and the leftover energy bits.
        if anti_collapse_rsv > 0 {
            enc.bits(u32::from(self.consec_transient < 2), 1);
        }
        let bits_left = total_bits - enc.tell();
        quant_energy_finalise(
            &mut self.old_band_e,
            &error,
            &alloc.fine_quant,
            &alloc.fine_priority,
            bits_left,
            &mut enc,
        );

        self.consec_transient = if transient {
            self.consec_transient.saturating_add(1)
        } else {
            0
        };

        enc.done();
        #[cfg(test)]
        {
            self.final_range = enc.range();
        }
        finish(&enc, payload_bytes + 1)
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder")
            .field("bitrate_bps", &self.bitrate)
            .finish_non_exhaustive()
    }
}

/// Checks the arguments of an encode call before any state changes.
fn check_args<'a, T>(pcm: &'a [T], out: &[u8]) -> Result<&'a [T; FRAME_SAMPLES], EncodeError> {
    let pcm = pcm
        .try_into()
        .map_err(|_| EncodeError::FrameSize { samples: pcm.len() })?;
    if out.len() < MIN_PACKET_BUFFER {
        return Err(EncodeError::BufferTooSmall { len: out.len() });
    }
    Ok(pcm)
}

fn finish(enc: &RangeEncoder<'_>, len: usize) -> Result<usize, EncodeError> {
    if enc.has_error() {
        Err(EncodeError::Overflow)
    } else {
        Ok(len)
    }
}
