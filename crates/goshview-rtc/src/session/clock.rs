//! The one monotonic clock every session shares.
//!
//! Sessions count microseconds from a process-wide epoch so that a captured
//! frame gets the same media timestamp whichever session sends it. The count
//! starts at one second so that 0 can keep meaning "never", as in TailRTC.

use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BASE_US: u64 = 1_000_000;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Unix time in microseconds at the epoch.
static UNIX_AT_EPOCH_US: LazyLock<u64> = LazyLock::new(|| {
    let since_epoch = EPOCH.elapsed();
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.saturating_sub(since_epoch).as_micros() as u64)
        .unwrap_or(0)
});

pub(crate) fn now_us(at: Instant) -> u64 {
    BASE_US + at.saturating_duration_since(*EPOCH).as_micros() as u64
}

pub(crate) fn now_ms(at: Instant) -> u64 {
    now_us(at) / 1000
}

pub(crate) fn unix_us(at: Instant) -> u64 {
    UNIX_AT_EPOCH_US.saturating_add(now_us(at) - BASE_US)
}

pub(crate) fn instant_at(us: u64) -> Instant {
    *EPOCH + Duration::from_micros(us.saturating_sub(BASE_US))
}

/// The media clock in nanoseconds at `at`. Callers derive RTP timestamps from
/// it (90 kHz for video, 48 kHz for audio) so sender reports line up.
pub fn media_time_ns(at: Instant) -> u64 {
    now_us(at) * 1000
}
