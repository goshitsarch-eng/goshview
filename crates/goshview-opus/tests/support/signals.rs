//! Inputs of the golden vectors. Integer arithmetic only, so they are exactly
//! the same on every platform.

pub const SAMPLES: usize = 1920;

pub enum Pcm {
    I16(Vec<i16>),
    F32(Vec<f32>),
}

pub struct Frame {
    pub pcm: Pcm,
    /// Length of the output buffer offered to the encoder.
    pub max_len: usize,
}

pub struct Scenario {
    pub name: &'static str,
    pub bitrate: u32,
    pub frames: Vec<Frame>,
}

struct Noise(u32);

impl Noise {
    fn next(&mut self) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        i32::from((self.0 >> 16) as i16)
    }
}

/// Parabolic approximation of a full scale sine; `phase` wraps at 65536.
fn wave(phase: usize) -> i32 {
    let x = (phase & 0xFFFF) as i32 - 32768;
    ((x * (32768 - x.abs())) >> 13).clamp(-32767, 32767)
}

/// A wave with `step`/65536 cycles per sample, peaking at about `amp`.
fn tone(t: usize, step: usize, amp: i32) -> i32 {
    wave(t * step) * amp / 32768
}

/// Builds a frame from a function of (absolute sample index, index within the
/// frame) returning left and right on the 16-bit scale.
fn frame(number: usize, mut f: impl FnMut(usize, usize) -> (i32, i32)) -> Vec<i16> {
    let mut out = Vec::with_capacity(SAMPLES);
    for n in 0..SAMPLES / 2 {
        let (l, r) = f(number * SAMPLES / 2 + n, n);
        out.push(l.clamp(-32768, 32767) as i16);
        out.push(r.clamp(-32768, 32767) as i16);
    }
    out
}

fn int(pcm: Vec<i16>) -> Frame {
    Frame {
        pcm: Pcm::I16(pcm),
        max_len: 600,
    }
}

fn float(pcm: Vec<f32>) -> Frame {
    Frame {
        pcm: Pcm::F32(pcm),
        max_len: 600,
    }
}

fn unit(pcm: &[i16]) -> Vec<f32> {
    pcm.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

/// A bit of everything, changing every few frames.
fn mixed(k: usize, noise: &mut Noise) -> Vec<i16> {
    let burst = 100 + (k * 137) % 700;
    frame(k, |t, n| match (k / 3) % 5 {
        0 => (tone(t, 601, 18000), tone(t, 1202, 12000)),
        1 => (noise.next() / 3, noise.next() / 5),
        2 if (burst..burst + 48).contains(&n) => (noise.next(), noise.next()),
        2 => (tone(t, 150, 200), tone(t, 150, 200)),
        3 => {
            let v = tone(t, 357, 9000) + tone(t, 4111, 3000) + noise.next() / 16;
            (v, v / 2 + tone(t, 12289, 2000))
        }
        _ => (tone(t, 30011, 15000), -tone(t, 601, 15000)),
    })
}

pub fn scenarios() -> Vec<Scenario> {
    let mut out = Vec::new();
    let mut add = |name, bitrate, frames| {
        out.push(Scenario {
            name,
            bitrate,
            frames,
        });
    };

    add(
        "tones",
        64_000,
        (0..40)
            .map(|k| int(frame(k, |t, _| (tone(t, 601, 20000), tone(t, 901, 20000)))))
            .collect(),
    );

    add(
        "chord_float",
        128_000,
        (0..40)
            .map(|k| {
                float(unit(&frame(k, |t, _| {
                    (
                        tone(t, 357, 10000) + tone(t, 450, 10000),
                        tone(t, 535, 10000) + tone(t, 714, 10000),
                    )
                })))
            })
            .collect(),
    );

    let mut noise = Noise(0x9E37_79B9);
    add(
        "noise",
        96_000,
        (0..40)
            .map(|k| {
                int(frame(k, |_, _| {
                    (noise.next() >> (k % 13), noise.next() >> (k % 13))
                }))
            })
            .collect(),
    );

    // Single attacks, then a run of them.
    let mut noise = Noise(0x0BAD_5EED);
    add(
        "transients",
        64_000,
        (0..40)
            .map(|k| {
                let attack = 40 + (k * 211) % 860;
                let on = k % 3 == 0 || k >= 24;
                int(frame(k, |t, n| {
                    let base = tone(t, 250, 300);
                    if on && (attack..attack + 40).contains(&n) {
                        let v = noise.next() >> ((n - attack) / 8);
                        (base + v, base + v / 2)
                    } else {
                        (base, base)
                    }
                }))
            })
            .collect(),
    );

    // Full scale, out of range and non-finite input.
    let mut noise = Noise(0x1234_5678);
    add(
        "clipping_float",
        192_000,
        (0..16)
            .map(|k| {
                let pcm = frame(k, |t, n| match k % 4 {
                    0 => {
                        let v = if n % 2 == 0 { 32767 } else { -32768 };
                        (v, -v)
                    }
                    1 => (32767, -32768),
                    2 => (noise.next(), noise.next()),
                    _ => (tone(t, 601, 32767), tone(t, 77, 32767)),
                });
                let gain = [1.0, 1.0, 3.5, 40.0][(k / 4) % 4];
                let mut pcm: Vec<f32> = unit(&pcm).iter().map(|v| v * gain).collect();
                if k % 5 == 2 {
                    pcm[10] = f32::NAN;
                    pcm[501] = f32::INFINITY;
                    pcm[1002] = f32::NEG_INFINITY;
                }
                float(pcm)
            })
            .collect(),
    );

    // Silence, levels either side of the silence threshold, and signal.
    let mut noise = Noise(0x7777_7777);
    add(
        "silence",
        32_000,
        (0..32)
            .map(|k| {
                let scale = match k % 8 {
                    2 => 1.0 / 2_147_483_648.0, // peak near 0.5 LSB
                    3 => 1.0 / 8_589_934_592.0, // below the threshold
                    5 => 1.0 / 32768.0,
                    _ => 0.0,
                };
                let pcm = frame(k, |_, _| (noise.next(), noise.next()));
                float(pcm.iter().map(|&s| f32::from(s) * scale).collect())
            })
            .collect(),
    );

    // Mono, anti-phase and one-sided images.
    let mut noise = Noise(0x0F0F_1234);
    add(
        "stereo_image",
        48_000,
        (0..40)
            .map(|k| {
                int(frame(k, |t, _| {
                    let v = tone(t, 803, 14000) + noise.next() / 8;
                    match (k / 4) % 5 {
                        0 => (v, v),
                        1 => (v, -v),
                        2 => (v, 0),
                        3 => (0, v),
                        _ => (v, tone(t, 2903, 14000) + noise.next() / 8),
                    }
                }))
            })
            .collect(),
    );

    let mut noise = Noise(0x600D_CAFE);
    add(
        "lowest_rate",
        16_000,
        (0..45).map(|k| int(mixed(k, &mut noise))).collect(),
    );

    let mut noise = Noise(0x5EED_0001);
    add(
        "odd_rate",
        37_999,
        (0..45).map(|k| int(mixed(k, &mut noise))).collect(),
    );

    // Output buffers from 4 to 64 bytes.
    let mut noise = Noise(0x5EED_0002);
    add(
        "tiny_buffers",
        128_000,
        (0..61)
            .map(|k| {
                let mut f = int(mixed(k, &mut noise));
                f.max_len = 4 + k;
                f
            })
            .collect(),
    );

    out
}

/// FNV-1a over each packet preceded by its length.
pub fn hash_packet(mut hash: u64, packet: &[u8]) -> u64 {
    let len = (packet.len() as u16).to_le_bytes();
    for &b in len.iter().chain(packet) {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
