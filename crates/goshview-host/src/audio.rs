//! One session's sound: captured, cut into 20 ms frames, encoded to Opus and
//! sent, on a thread of its own. A port of the frame assembly in
//! `tr_audio_pipewire.c`.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use goshview_audio::{AudioCapture, CHANNELS, SAMPLE_RATE};
use goshview_media::BoxError;
use goshview_opus::{Encoder, FRAME_SAMPLES, FRAME_SIZE, MAX_PACKET_LEN};
use goshview_rtc::rtp::media_clock::AudioClock;
use goshview_rtc::session::driver::Driver;
use goshview_rtc::session::{HostSession, media_time_ns};

const BITRATE_BPS: u32 = 128_000;
/// How long the thread can take to notice it should stop.
const CHUNK_WAIT: Duration = Duration::from_millis(50);

/// Makes a capture, on the thread that will read it.
pub type MakeAudio = Box<dyn FnMut() -> Result<Box<dyn AudioCapture>, BoxError> + Send>;

/// Cuts captured audio into Opus frames, and gives each the 48 kHz RTP
/// timestamp of its first sample on the media clock, which video shares.
struct Framer {
    clock: AudioClock,
    frame: [f32; FRAME_SAMPLES],
    /// Sample pairs held in `frame`.
    filled: usize,
    /// When the first of them was captured.
    frame_pts_us: i64,
    sent_pts_us: Option<i64>,
}

impl Framer {
    fn new() -> Self {
        Self {
            clock: AudioClock::default(),
            frame: [0.0; FRAME_SAMPLES],
            filled: 0,
            frame_pts_us: 0,
            sent_pts_us: None,
        }
    }

    /// Takes interleaved samples whose first pair was captured at `captured_us`
    /// and hands each frame they complete to `send`.
    ///
    /// Timestamps step by exactly one frame while capture keeps pace, and jump
    /// forward when it has fallen 50 ms behind, but never go back.
    fn push(
        &mut self,
        mut samples: &[f32],
        captured_us: i64,
        discontinuity: bool,
        mut send: impl FnMut(&[f32; FRAME_SAMPLES], u32),
    ) {
        let restarted = self.clock.sync(
            captured_us,
            true,
            self.sent_pts_us,
            SAMPLE_RATE,
            FRAME_SIZE as u32,
            discontinuity,
        );
        if restarted {
            self.filled = 0;
        }
        while samples.len() >= CHANNELS {
            let pairs = (FRAME_SIZE - self.filled).min(samples.len() / CHANNELS);
            let pts = self.clock.take(pairs as u64, SAMPLE_RATE);
            if self.filled == 0 {
                self.frame_pts_us = pts;
            }
            let (taken, rest) = samples.split_at(pairs * CHANNELS);
            self.frame[self.filled * CHANNELS..][..taken.len()].copy_from_slice(taken);
            self.filled += pairs;
            samples = rest;
            if self.filled == FRAME_SIZE {
                self.sent_pts_us = Some(self.frame_pts_us);
                let timestamp = self.frame_pts_us as u64 * u64::from(SAMPLE_RATE) / 1_000_000;
                send(&self.frame, timestamp as u32);
                self.filled = 0;
            }
        }
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Sends the sound of one session while asked to. Dropping it stops and waits.
pub(crate) struct AudioSender {
    make: Arc<Mutex<MakeAudio>>,
    running: Mutex<Option<Running>>,
}

impl AudioSender {
    pub(crate) fn new(make: MakeAudio) -> Self {
        Self {
            make: Arc::new(Mutex::new(make)),
            running: Mutex::default(),
        }
    }

    /// Starts sending, unless it already is. A capture that had stopped is
    /// started afresh.
    pub(crate) fn start(&self, driver: &Arc<Driver<HostSession>>) -> io::Result<()> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if running.as_ref().is_some_and(|r| !r.thread.is_finished()) {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (make, driver, stopped) = (self.make.clone(), driver.clone(), stop.clone());
        let thread = thread::Builder::new().name("audio".into()).spawn(move || {
            // Sound is not worth ending a session over.
            if let Err(error) = send(&make, &driver, &stopped) {
                eprintln!("goshview-host: audio stopped: {error}");
            }
        })?;
        *running = Some(Running { stop, thread });
        Ok(())
    }

    pub(crate) fn stop(&self) {
        let running = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(running) = running {
            running.stop.store(true, Ordering::Release);
            let _ = running.thread.join();
        }
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.stop();
    }
}

fn send(
    make: &Mutex<MakeAudio>,
    driver: &Driver<HostSession>,
    stop: &AtomicBool,
) -> Result<(), BoxError> {
    let mut capture = (make.lock().unwrap_or_else(PoisonError::into_inner))()?;
    let mut encoder = Encoder::new(BITRATE_BPS);
    let mut framer = Framer::new();
    let mut packet = [0; MAX_PACKET_LEN];
    while !stop.load(Ordering::Acquire) {
        let Some(chunk) = capture.next_chunk(CHUNK_WAIT)? else {
            continue;
        };
        let captured_us = (media_time_ns(chunk.captured) / 1000) as i64;
        framer.push(
            chunk.samples,
            captured_us,
            chunk.discontinuity,
            |frame, timestamp| match encoder.encode_f32(frame, &mut packet) {
                Ok(length) => {
                    let opus = packet[..length].to_vec();
                    driver.send(move |session, _, _| {
                        // A full queue loses this packet, which the viewer conceals.
                        let _ = session.send_audio(&opus, timestamp);
                    });
                }
                Err(error) => eprintln!("goshview-host: cannot encode audio: {error}"),
            },
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `chunks` of (sample pairs, capture time, discontinuity) and
    /// returns each frame's first sample and timestamp.
    fn frames(framer: &mut Framer, chunks: &[(usize, i64, bool)]) -> Vec<(f32, u32)> {
        let mut sent = Vec::new();
        let mut next = 0.0;
        for &(pairs, captured_us, discontinuity) in chunks {
            let samples: Vec<f32> = (0..pairs)
                .flat_map(|i| [next + i as f32, -(next + i as f32)])
                .collect();
            next += pairs as f32;
            framer.push(&samples, captured_us, discontinuity, |frame, timestamp| {
                // Both channels of the frame's first and last pairs.
                assert_eq!(frame[1], -frame[0]);
                assert_eq!(frame[FRAME_SAMPLES - 2] - frame[0], 959.0);
                sent.push((frame[0], timestamp));
            });
        }
        sent
    }

    /// Chunks of 512 pairs as a capture delivers them, from `start_us`.
    fn steady(start_us: i64, count: i64) -> impl Iterator<Item = (usize, i64, bool)> {
        (0..count).map(move |i| (512, start_us + i * 512 * 1_000_000 / 48_000, false))
    }

    #[test]
    fn chunks_become_frames_a_frame_apart() {
        let chunks: Vec<_> = steady(5_000_000, 15).collect();
        let sent = frames(&mut Framer::new(), &chunks);
        let expected: Vec<_> = (0..8)
            .map(|i| (i as f32 * 960.0, 240_000 + i * 960))
            .collect();
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_chunk_of_many_frames_is_cut_up() {
        let sent = frames(&mut Framer::new(), &[(4000, 1_000_000, false)]);
        let timestamps: Vec<_> = sent.iter().map(|s| s.1).collect();
        assert_eq!(timestamps, [48_000, 48_960, 49_920, 50_880]);
    }

    #[test]
    fn jitter_in_capture_times_does_not_reach_the_timestamps() {
        let chunks: Vec<_> = steady(5_000_000, 40)
            .enumerate()
            .map(|(i, (pairs, at, lost))| (pairs, at + (i as i64 % 3) * 15_000, lost))
            .collect();
        let sent = frames(&mut Framer::new(), &chunks);
        assert!(sent.windows(2).all(|w| w[1].1 - w[0].1 == 960), "{sent:?}");
    }

    #[test]
    fn a_gap_in_capture_is_a_gap_in_the_timestamps() {
        // 1024 pairs, then nothing for a second.
        let mut chunks: Vec<_> = steady(5_000_000, 2).collect();
        chunks.extend(steady(6_000_000, 2));
        let sent = frames(&mut Framer::new(), &chunks);
        // The 64 pairs left over are dropped with the old timeline.
        assert_eq!(sent, [(0.0, 240_000), (1024.0, 288_000)]);
    }

    #[test]
    fn timestamps_never_go_back() {
        let mut framer = Framer::new();
        let first = frames(&mut framer, &[(960, 5_000_000, false)]);
        // Lost audio, and a capture time before what was already sent.
        let second = frames(&mut framer, &[(960, 4_000_000, true)]);
        assert_eq!(first[0].1, 240_000);
        assert_eq!(second[0].1, 240_960);
    }
}
