//! Plays the host's sound, decoding on a thread of its own.

use std::io;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

/// Packets waiting to be decoded before more are dropped, a second of them.
const QUEUE: usize = 50;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Packet {
    opus: Vec<u8>,
    /// Packets before this one never arrived.
    after_loss: bool,
}

/// Where the session's thread puts the packets: empty while the sound is off,
/// so that it need not ask the interface.
#[derive(Clone, Default)]
pub struct Sound(Arc<Mutex<Option<SyncSender<Packet>>>>);

impl Sound {
    fn slot(&self) -> MutexGuard<'_, Option<SyncSender<Packet>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_on(&self) -> bool {
        self.slot().is_some()
    }

    /// Starts playing what is pushed from now on. `failed` is told, from the
    /// player's thread, why there will be no sound.
    pub fn turn_on(&self, failed: impl FnOnce(String) + Send + 'static) -> io::Result<()> {
        let (sender, packets) = mpsc::sync_channel(QUEUE);
        thread::Builder::new().name("sound".into()).spawn(move || {
            if let Err(why) = play(&packets) {
                failed(why);
            }
        })?;
        *self.slot() = Some(sender);
        Ok(())
    }

    /// Stops playing. The player's thread ends once it sees the sender gone.
    pub fn turn_off(&self) {
        *self.slot() = None;
    }

    /// Queues one packet, if the sound is on. Never blocks.
    pub fn push(&self, opus: Vec<u8>, after_loss: bool) {
        if let Some(sender) = self.slot().as_ref() {
            // A player that is behind, or gone, loses the packet.
            let _ = sender.try_send(Packet { opus, after_loss });
        }
    }
}

#[cfg(target_os = "linux")]
fn play(packets: &Receiver<Packet>) -> Result<(), String> {
    use goshview_audio::pipewire::PipeWirePlayback;
    use goshview_audio::{CHANNELS, SAMPLE_RATE};
    use opus_pure::OpusDecoder;

    /// Sample pairs in 20 ms, what a host sends in a packet.
    const FRAME: usize = SAMPLE_RATE as usize / 50;
    /// Sample pairs in the longest packet Opus allows.
    const LONGEST: usize = FRAME * 6;

    let mut decoder =
        OpusDecoder::new(SAMPLE_RATE as i32, CHANNELS).map_err(|error| error.to_string())?;
    // Opened when there is something to play: a host need not send any sound.
    let mut opened = None;
    let mut pcm = vec![0.0; LONGEST * CHANNELS];
    for packet in packets {
        let output = match &mut opened {
            Some(output) => output,
            None => opened.insert(PipeWirePlayback::start().map_err(|error| error.to_string())?),
        };
        if let Some(why) = output.failed() {
            return Err(why);
        }
        // The decoder fills a gap with a guess from what came before.
        if packet.after_loss
            && let Ok(pairs) = decoder.decode(&[], FRAME, &mut pcm)
        {
            output.play(&pcm[..pairs * CHANNELS]);
        }
        // A packet it cannot read is skipped; the next one may be fine.
        if let Ok(pairs) = decoder.decode(&packet.opus, LONGEST, &mut pcm) {
            output.play(&pcm[..pairs * CHANNELS]);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn play(_packets: &Receiver<Packet>) -> Result<(), String> {
    Err("sound is not played on this system yet".into())
}
