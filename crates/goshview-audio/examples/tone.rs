//! Plays a tone, or says what tone is being played, for the end to end test.
//! It refuses to run outside `tools/headless.sh`.
//!
//! `tone play HZ` plays until stopped. `tone listen SECONDS` prints the peak
//! level and the frequency of the left channel of what the default output plays.

#[cfg(target_os = "linux")]
#[path = "../tests/support/measure.rs"]
mod support;

#[cfg(target_os = "linux")]
fn main() -> Result<(), goshview_media::BoxError> {
    use std::f32::consts::TAU;
    use std::thread;
    use std::time::{Duration, Instant};

    use goshview_audio::pipewire::{PipeWireCapture, PipeWirePlayback};
    use goshview_audio::{AudioCapture, SAMPLE_RATE};
    use support::measure;

    if std::env::var_os("GOSHVIEW_HEADLESS").is_none() {
        return Err("run under tools/headless.sh: this makes noise".into());
    }
    let mut words = std::env::args().skip(1);
    let (Some(command), Some(value)) = (words.next(), words.next()) else {
        return Err("tone play HZ | tone listen SECONDS".into());
    };
    let value: f32 = value.parse()?;
    match command.as_str() {
        "play" => {
            let playback = PipeWirePlayback::start()?;
            let step = TAU * value / SAMPLE_RATE as f32;
            let mut phase = 0.0f32;
            let mut due = Instant::now();
            loop {
                let block: Vec<f32> = (0..SAMPLE_RATE / 50)
                    .flat_map(|_| {
                        phase = (phase + step) % TAU;
                        [phase.sin() * 0.5; 2]
                    })
                    .collect();
                playback.play(&block);
                if let Some(why) = playback.failed() {
                    return Err(why.into());
                }
                due += Duration::from_millis(20);
                thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        }
        "listen" => {
            let mut capture = PipeWireCapture::start()?;
            let mut samples = Vec::new();
            let end = Instant::now() + Duration::from_secs_f32(value);
            while Instant::now() < end {
                if let Some(chunk) = capture.next_chunk(Duration::from_millis(100))? {
                    samples.extend_from_slice(chunk.samples);
                }
            }
            let (peak, frequency) = measure(&samples);
            println!("{peak:.3} {frequency:.0}");
            Ok(())
        }
        other => Err(format!("unknown command {other}").into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("only for Linux");
}
