//! Slows file transfers while the network is too congested for video: a port of
//! `shared/transfer_pacer.h`. One budget is shared by every transfer.

use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::lock;

/// Bytes per second.
const FIRST_CAP: u64 = 2 * 1024 * 1024;
const LOWEST_CAP: u64 = 512 * 1024;
const HIGHEST_CAP: u64 = 32 * 1024 * 1024;
/// How often the cap may be halved.
const COOLDOWN: Duration = Duration::from_millis(500);
/// How long without congestion before the cap grows again, by half each step.
const RECOVERY_DELAY: Duration = Duration::from_secs(2);
const RECOVERY_STEP: Duration = Duration::from_secs(1);
const BURST: Duration = Duration::from_millis(20);
const MIN_WAIT: Duration = Duration::from_millis(1);
/// How often a waiting transfer looks whether the cap is gone.
const SLICE: Duration = Duration::from_millis(50);
/// The most one read moves, which bounds its wait.
const CHUNK: usize = 64 * 1024;

/// Times are since the pacer was made.
#[derive(Default)]
struct Clock {
    /// Bytes per second; zero is unlimited.
    cap: u64,
    congested: Duration,
    adjusted: Duration,
    /// When the bytes reserved so far are through.
    next: Duration,
}

impl Clock {
    fn congest(&mut self, now: Duration) {
        self.congested = now;
        if self.cap != 0 && now.saturating_sub(self.adjusted) < COOLDOWN {
            return;
        }
        self.adjusted = now;
        self.cap = match self.cap {
            0 => FIRST_CAP,
            cap => (cap / 2).max(LOWEST_CAP),
        };
    }

    fn recover(&mut self, now: Duration) {
        let start = self.congested + RECOVERY_DELAY;
        if now < start {
            return;
        }
        let base = (start - RECOVERY_STEP).max(self.adjusted);
        let steps = now.saturating_sub(base).as_nanos() / RECOVERY_STEP.as_nanos();
        if steps == 0 {
            return;
        }
        for _ in 0..steps {
            self.cap += self.cap / 2;
            if self.cap >= HIGHEST_CAP {
                self.cap = 0;
                return;
            }
        }
        self.adjusted = base + RECOVERY_STEP * steps as u32;
    }

    /// Takes room for `bytes`, and says until when to wait for it.
    fn reserve(&mut self, now: Duration, bytes: u64) -> Option<Duration> {
        if bytes == 0 || self.cap == 0 {
            return None;
        }
        self.recover(now);
        if self.cap == 0 {
            self.next = Duration::ZERO;
            return None;
        }
        let slot = Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / self.cap);
        self.next = self.next.max(now.saturating_sub(BURST)) + slot;
        (self.next > now).then_some(self.next)
    }
}

pub(crate) struct Pacer {
    made: Instant,
    clock: Mutex<Clock>,
}

impl Pacer {
    pub fn new() -> Self {
        Self {
            made: Instant::now(),
            clock: Mutex::default(),
        }
    }

    /// Starts or tightens the limit.
    pub fn congest(&self) {
        lock(&self.clock).congest(self.made.elapsed());
    }

    /// Lifts the limit.
    pub fn reset(&self) {
        *lock(&self.clock) = Clock::default();
    }

    fn pace(&self, bytes: usize) {
        let Some(until) = lock(&self.clock).reserve(self.made.elapsed(), bytes as u64) else {
            return;
        };
        loop {
            let left = until.saturating_sub(self.made.elapsed());
            if left < MIN_WAIT || lock(&self.clock).cap == 0 {
                return;
            }
            thread::sleep(left.min(SLICE));
        }
    }
}

/// A reader held to the pacer's rate.
pub(crate) struct Paced<R> {
    pub inner: R,
    pub pacer: Arc<Pacer>,
}

impl<R: Read> Read for Paced<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = buffer.len().min(CHUNK);
        let read = self.inner.read(&mut buffer[..most])?;
        self.pacer.pace(read);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn congestion_halves_the_rate_down_to_a_floor() {
        let mut clock = Clock::default();
        assert_eq!(clock.reserve(ms(0), MIB), None);
        clock.congest(ms(1000));
        assert_eq!(clock.cap, 2 * MIB);
        clock.congest(ms(1499));
        assert_eq!(clock.cap, 2 * MIB, "too soon");
        clock.congest(ms(2000));
        assert_eq!(clock.cap, MIB);
        for i in 0..5 {
            clock.congest(ms(3000 + i * 500));
        }
        assert_eq!(clock.cap, LOWEST_CAP);
    }

    #[test]
    fn the_rate_recovers_and_then_is_unlimited() {
        let mut clock = Clock::default();
        clock.congest(ms(1000));
        clock.recover(ms(2999));
        assert_eq!(clock.cap, 2 * MIB);
        clock.recover(ms(3000));
        assert_eq!(clock.cap, 3 * MIB);
        clock.recover(ms(3999));
        assert_eq!(clock.cap, 3 * MIB);
        clock.recover(ms(4000));
        assert_eq!(clock.cap, 9 * MIB / 2);
        clock.recover(ms(20_000));
        assert_eq!(clock.cap, 0);
    }

    #[test]
    fn transfers_queue_behind_each_other() {
        let mut clock = Clock::default();
        clock.congest(ms(1000));
        // The burst allowance covers the first 20 ms: this is 1/128 s of it.
        assert_eq!(clock.reserve(ms(1000), 2 * MIB / 128), None);
        let eighth = 2 * MIB / 8;
        let us = Duration::from_micros;
        assert_eq!(
            clock.reserve(ms(1000), eighth),
            Some(us(1_112_812) + Duration::from_nanos(500))
        );
        assert_eq!(
            clock.reserve(ms(1000), eighth),
            Some(us(1_237_812) + Duration::from_nanos(500))
        );
    }
}
