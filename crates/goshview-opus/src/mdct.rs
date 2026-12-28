//! Forward MDCT of RFC 6716, with its window and a mixed-radix Stockham FFT.
//!
//! The order of every floating point operation matches the C encoder, which is
//! what keeps the output bit-exact. Do not "simplify" the arithmetic.

use std::f64::consts::PI;

/// Length of the window overlap between consecutive blocks.
pub(crate) const OVERLAP: usize = 120;

/// Largest transform: 960 output coefficients, folded into 480 complex points.
const MAX_FFT: usize = 480;

#[derive(Clone, Copy, Default)]
struct Cpx {
    r: f32,
    i: f32,
}

impl Cpx {
    fn mul(self, w: Cpx) -> Cpx {
        Cpx {
            r: self.r * w.r - self.i * w.i,
            i: self.r * w.i + self.i * w.r,
        }
    }
}

pub(crate) struct Mdct {
    window: [f32; OVERLAP],
    trig: [f32; MAX_FFT + 1],
    twiddles: [Cpx; MAX_FFT],
}

impl Mdct {
    pub(crate) fn new() -> Self {
        let window = std::array::from_fn(|i| {
            let s = (0.5 * PI * (i as f64 + 0.5) / OVERLAP as f64).sin();
            (0.5 * PI * s * s).sin() as f32
        });
        let trig = std::array::from_fn(|i| (2.0 * PI * i as f64 / 1920.0).cos() as f32);
        let twiddles = std::array::from_fn(|i| {
            let ang = -2.0 * PI * i as f64 / 480.0;
            Cpx {
                r: ang.cos() as f32,
                i: ang.sin() as f32,
            }
        });
        Self {
            window,
            trig,
            twiddles,
        }
    }

    /// Transforms `input` into `n2` coefficients written to `out[0]`,
    /// `out[stride]`, ...
    ///
    /// `shift` 0 is the long block (`n2 = 960`, 1080 input samples) and
    /// `shift` 3 the short block (`n2 = 120`, 240 input samples).
    pub(crate) fn forward(&self, input: &[f32], out: &mut [f32], shift: u32, stride: usize) {
        let n: usize = 1920 >> shift;
        let n2 = n >> 1;
        let n4 = n >> 2;
        let sine = (2.0 * PI * 0.125 / n as f64) as f32;
        let w = &self.window;
        let t = &self.trig;

        let x = &input[..n2 + OVERLAP];
        let mut f = [Cpx::default(); MAX_FFT];
        let mut fout = [Cpx::default(); MAX_FFT];

        // Window, shuffle and fold.
        let edge = OVERLAP >> 2;
        for (i, f) in f[..n4].iter_mut().enumerate() {
            let x1 = OVERLAP / 2 + 2 * i;
            let x2 = n2 - 1 + OVERLAP / 2 - 2 * i;
            if i < edge {
                let w1 = OVERLAP / 2 + 2 * i;
                let w2 = OVERLAP / 2 - 1 - 2 * i;
                f.r = w[w2] * x[x1 + n2] + w[w1] * x[x2];
                f.i = w[w1] * x[x1] - w[w2] * x[x2 - n2];
            } else if i < n4 - edge {
                f.r = x[x2];
                f.i = x[x1];
            } else {
                let w1 = 2 * (i - (n4 - edge));
                let w2 = OVERLAP - 1 - w1;
                f.r = -w[w1] * x[x1 - n2] + w[w2] * x[x2];
                f.i = w[w2] * x[x1] + w[w1] * x[x2 + n2];
            }
        }

        // Pre-rotation.
        for (i, f) in f[..n4].iter_mut().enumerate() {
            let Cpx { r: re, i: im } = *f;
            let t0 = t[i << shift];
            let t1 = t[(n4 - i) << shift];
            let yr = -re * t0 - im * t1;
            let yi = -im * t0 + re * t1;
            f.r = yr + yi * sine;
            f.i = yi - yr * sine;
        }

        self.fft(&f[..n4], &mut fout[..n4]);

        // Post-rotation.
        for (i, v) in fout[..n4].iter().enumerate() {
            let t0 = t[i << shift];
            let t1 = t[(n4 - i) << shift];
            let yr = v.i * t1 + v.r * t0;
            let yi = v.r * t1 - v.i * t0;
            out[2 * i * stride] = yr - yi * sine;
            out[(n2 - 1 - 2 * i) * stride] = yi + yr * sine;
        }
    }

    /// Forward FFT of 480 or 60 points, scaled by `1/N` like `opus_fft`.
    fn fft(&self, input: &[Cpx], out: &mut [Cpx]) {
        let n = input.len();
        let inv_n = 1.0 / n as f32;
        for (o, v) in out.iter_mut().zip(input) {
            o.r = v.r * inv_n;
            o.i = v.i * inv_n;
        }
        // 480 = 5*3*2*2*2*2*2, 60 = 5*3*2*2.
        let radices: &[usize] = if n == 480 {
            &[5, 3, 2, 2, 2, 2, 2]
        } else {
            &[5, 3, 2, 2]
        };

        let mut tmp = [Cpx::default(); MAX_FFT];
        let tmp = &mut tmp[..n];
        // The passes alternate between the two buffers; pick the starting one
        // so that the last pass lands in `out`.
        let (mut src, mut dst): (&mut [Cpx], &mut [Cpx]) = if radices.len() % 2 == 1 {
            tmp.copy_from_slice(out);
            (tmp, out)
        } else {
            (out, tmp)
        };
        let mut s = 1;
        for &p in radices {
            self.radix_pass(src, dst, s, p);
            s *= p;
            std::mem::swap(&mut src, &mut dst);
        }
    }

    fn radix_pass(&self, input: &[Cpx], out: &mut [Cpx], s: usize, p: usize) {
        let m = input.len() / (p * s);
        let step = 480 / (p * s);
        let tw = |k: usize| self.twiddles[k % 480];

        match p {
            2 => {
                for j in 0..s {
                    let w1 = tw(j * step);
                    for k in 0..m {
                        let a0 = input[k * s + j];
                        let a1 = input[(k + m) * s + j].mul(w1);
                        out[(k * 2) * s + j] = Cpx {
                            r: a0.r + a1.r,
                            i: a0.i + a1.i,
                        };
                        out[(k * 2 + 1) * s + j] = Cpx {
                            r: a0.r - a1.r,
                            i: a0.i - a1.i,
                        };
                    }
                }
            }
            3 => {
                const C3: f32 = -0.5;
                #[allow(clippy::excessive_precision)]
                const S3: f32 = -0.8660254037844386; // -sqrt(3)/2
                for j in 0..s {
                    let w1 = tw(j * step);
                    let w2 = tw(2 * j * step);
                    for k in 0..m {
                        let a0 = input[k * s + j];
                        let a1 = input[(k + m) * s + j].mul(w1);
                        let a2 = input[(k + 2 * m) * s + j].mul(w2);
                        let (sr, si) = (a1.r + a2.r, a1.i + a2.i);
                        let (dr, di) = (a1.r - a2.r, a1.i - a2.i);
                        let (mr, mi) = (a0.r + C3 * sr, a0.i + C3 * si);
                        let (ir, ii) = (-S3 * di, S3 * dr);
                        out[(k * 3) * s + j] = Cpx {
                            r: a0.r + sr,
                            i: a0.i + si,
                        };
                        out[(k * 3 + 1) * s + j] = Cpx {
                            r: mr + ir,
                            i: mi + ii,
                        };
                        out[(k * 3 + 2) * s + j] = Cpx {
                            r: mr - ir,
                            i: mi - ii,
                        };
                    }
                }
            }
            _ => {
                debug_assert_eq!(p, 5);
                #[allow(clippy::excessive_precision)]
                const C51: f32 = 0.3090169943749474; // cos(2*pi/5)
                #[allow(clippy::excessive_precision)]
                const S51: f32 = -0.9510565162951536; // -sin(2*pi/5)
                #[allow(clippy::excessive_precision)]
                const C52: f32 = -0.8090169943749474; // cos(4*pi/5)
                #[allow(clippy::excessive_precision)]
                const S52: f32 = -0.5877852522924731; // -sin(4*pi/5)
                for j in 0..s {
                    let w1 = tw(j * step);
                    let w2 = tw(2 * j * step);
                    let w3 = tw(3 * j * step);
                    let w4 = tw(4 * j * step);
                    for k in 0..m {
                        let a0 = input[k * s + j];
                        let a1 = input[(k + m) * s + j].mul(w1);
                        let a2 = input[(k + 2 * m) * s + j].mul(w2);
                        let a3 = input[(k + 3 * m) * s + j].mul(w3);
                        let a4 = input[(k + 4 * m) * s + j].mul(w4);

                        let (s14r, s14i) = (a1.r + a4.r, a1.i + a4.i);
                        let (d14r, d14i) = (a1.r - a4.r, a1.i - a4.i);
                        let (s23r, s23i) = (a2.r + a3.r, a2.i + a3.i);
                        let (d23r, d23i) = (a2.r - a3.r, a2.i - a3.i);

                        out[(k * 5) * s + j] = Cpx {
                            r: a0.r + s14r + s23r,
                            i: a0.i + s14i + s23i,
                        };

                        let r1 = a0.r + C51 * s14r + C52 * s23r;
                        let i1 = a0.i + C51 * s14i + C52 * s23i;
                        let q1r = -(S51 * d14i + S52 * d23i);
                        let q1i = S51 * d14r + S52 * d23r;
                        out[(k * 5 + 1) * s + j] = Cpx {
                            r: r1 + q1r,
                            i: i1 + q1i,
                        };
                        out[(k * 5 + 4) * s + j] = Cpx {
                            r: r1 - q1r,
                            i: i1 - q1i,
                        };

                        let r2 = a0.r + C52 * s14r + C51 * s23r;
                        let i2 = a0.i + C52 * s14i + C51 * s23i;
                        let q2r = -(S52 * d14i - S51 * d23i);
                        let q2i = S52 * d14r - S51 * d23r;
                        out[(k * 5 + 2) * s + j] = Cpx {
                            r: r2 + q2r,
                            i: i2 + q2i,
                        };
                        out[(k * 5 + 3) * s + j] = Cpx {
                            r: r2 - q2r,
                            i: i2 - q2i,
                        };
                    }
                }
            }
        }
    }
}
