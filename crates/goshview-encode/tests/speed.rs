//! Timings, printed rather than asserted:
//!
//! `cargo test -p goshview-encode --release --test speed -- --ignored --nocapture`

#[path = "support/c_csc.rs"]
mod c_csc;
mod support;

use std::hint::black_box;
use std::time::Instant;

use c_csc::CConverter;
use goshview_encode::Encoder;
use goshview_encode::convert::I420;
use goshview_media::VideoEncoder;
use support::{Buffer, Image, backends, config};

/// Mean and 95th percentile milliseconds of `run` over its own index.
fn time(count: usize, mut run: impl FnMut(usize)) -> (f64, f64) {
    let mut took: Vec<f64> = (0..count)
        .map(|index| {
            let start = Instant::now();
            run(index);
            start.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    took.sort_by(f64::total_cmp);
    let mean = took.iter().sum::<f64>() / count as f64;
    (mean, took[count * 95 / 100])
}

#[test]
#[ignore = "a benchmark; run in release"]
fn conversion() {
    let c = CConverter::build("speed");
    for (from, to) in [
        ((1280, 720), (1280, 720)),
        ((1920, 1080), (1920, 1080)),
        ((1920, 1080), (1280, 720)),
    ] {
        let buffer = Image::slants(from.0, from.1).packed();
        let mut picture = I420::new(to.0, to.1);
        let (rust, _) = time(200, |_| {
            picture.load(black_box(&buffer.frame())).unwrap();
            black_box(picture.y());
        });
        print!("convert {from:?} to {to:?}: Rust {rust:.2} ms");
        if let Some(c) = &c {
            // The wrapper allocates its output, which costs page faults the
            // encoder's reused picture does not; time that and take it off.
            let pixels = (to.0 * to.1) as usize;
            let (allocate, _) = time(200, |_| {
                black_box((
                    vec![1u8; pixels],
                    vec![1u8; pixels / 4],
                    vec![1u8; pixels / 4],
                ));
            });
            let (with_c, _) = time(200, |_| {
                black_box(c.convert(black_box(&buffer), to.0, to.1));
            });
            print!(", C at -O2 about {:.2} ms", with_c - allocate);
        }
        println!();
    }
}

#[test]
#[ignore = "a benchmark; run in release"]
fn encoding() {
    for (width, height, bitrate) in [(1280, 720, 8_000_000), (1920, 1080, 12_000_000)] {
        let still = vec![Image::text(width, height, 0).packed()];
        let scrolling: Vec<Buffer> = (0..16)
            .map(|i| Image::text(width, height, i * 6).packed())
            .collect();
        let moving: Vec<Buffer> = (0..16)
            .map(|i| {
                Image::slants(width + 64, height)
                    .cropped_at(i * 4, width)
                    .packed()
            })
            .collect();
        let noise: Vec<Buffer> = (0..8)
            .map(|i| Image::noise(width, height, i).packed())
            .collect();
        for backend in backends() {
            for (name, frames) in [
                ("still text", &still),
                ("scrolling text", &scrolling),
                ("moving shapes", &moving),
                ("noise", &noise),
            ] {
                let mut config = config(width, height, bitrate);
                config.fps = 60;
                let mut encoder = Encoder::with_backends(config, &[backend]).unwrap();
                // The first frame is a keyframe; time it apart.
                let (first, _) = time(1, |_| {
                    encoder.encode(&frames[0].frame(), false).unwrap();
                });
                let mut bytes = 0;
                let (mean, high) = time(300, |index| {
                    let buffer = &frames[(index + 1) % frames.len()];
                    let frame = buffer.frame_at(index as u32);
                    bytes += encoder
                        .encode(&frame, false)
                        .unwrap()
                        .map_or(0, |p| p.data.len());
                });
                println!(
                    "{} {width}x{height} {name}: mean {mean:.2} ms, p95 {high:.2} ms, keyframe {first:.1} ms, {:.1} Mbit/s at 60 fps",
                    backend.name(),
                    bytes as f64 * 8.0 * 60.0 / 300.0 / 1e6,
                );
            }
        }
    }
}
