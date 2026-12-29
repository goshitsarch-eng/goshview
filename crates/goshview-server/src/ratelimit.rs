//! Limits guessing of the direct network token.
//!
//! An address that fails five times in a minute waits out the minute. Because a
//! 30 bit token must not fall to a guesser with many addresses, a hundred
//! failures a minute from all of them together also stop every address that
//! never succeeded.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::lock;

const WINDOW: Duration = Duration::from_secs(60);
const PER_ADDRESS: u32 = 5;
const OVERALL: u32 = 100;
/// Addresses whose failures are remembered.
const TRACKED: usize = 64;

/// Seconds to wait, 1 to 60.
pub(crate) type RetryAfter = u64;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Attempt {
    Accepted,
    /// Wrong; `Some` if that was one attempt too many.
    Rejected(Option<RetryAfter>),
    /// Not looked at.
    Limited(RetryAfter),
}

#[derive(Clone, Copy)]
struct Failures {
    count: u32,
    since: Instant,
}

impl Failures {
    fn retry_after(&self, limit: u32, now: Instant) -> Option<RetryAfter> {
        let elapsed = now.saturating_duration_since(self.since);
        (self.count >= limit && elapsed < WINDOW)
            .then(|| (WINDOW - elapsed).as_millis().div_ceil(1000).max(1) as u64)
    }

    fn add(&mut self, now: Instant) {
        if now.saturating_duration_since(self.since) >= WINDOW {
            *self = Self {
                count: 0,
                since: now,
            };
        }
        self.count = self.count.saturating_add(1);
    }
}

#[derive(Default)]
struct State {
    addresses: Vec<(IpAddr, Failures)>,
    overall: Option<Failures>,
    /// Addresses that have succeeded, which the overall limit spares.
    trusted: VecDeque<IpAddr>,
}

impl State {
    fn retry_after(&self, address: IpAddr, now: Instant) -> Option<RetryAfter> {
        let own = self
            .addresses
            .iter()
            .find(|(tracked, _)| *tracked == address)
            .and_then(|(_, failures)| failures.retry_after(PER_ADDRESS, now));
        own.or_else(|| {
            if self.trusted.contains(&address) {
                None
            } else {
                self.overall?.retry_after(OVERALL, now)
            }
        })
    }

    fn fail(&mut self, address: IpAddr, now: Instant) {
        let empty = Failures {
            count: 0,
            since: now,
        };
        self.overall.get_or_insert(empty).add(now);
        if let Some((_, failures)) = self.addresses.iter_mut().find(|(a, _)| *a == address) {
            failures.add(now);
            return;
        }
        self.addresses
            .retain(|(_, failures)| now.saturating_duration_since(failures.since) < WINDOW);
        if self.addresses.len() >= TRACKED
            && let Some(oldest) =
                (0..self.addresses.len()).min_by_key(|&i| self.addresses[i].1.since)
        {
            self.addresses.swap_remove(oldest);
        }
        let mut failures = empty;
        failures.add(now);
        self.addresses.push((address, failures));
    }
}

#[derive(Default)]
pub(crate) struct RateLimiter(Mutex<State>);

impl RateLimiter {
    /// Seconds `address` has to wait before it may try.
    pub fn retry_after(&self, address: IpAddr, now: Instant) -> Option<RetryAfter> {
        lock(&self.0).retry_after(address, now)
    }

    /// Checks the limit, runs `verify` and counts a failure, all at once, so
    /// that simultaneous attempts cannot slip past the limit together.
    /// `forget` clears the address's failures on success.
    pub fn attempt(
        &self,
        address: IpAddr,
        now: Instant,
        forget: bool,
        verify: impl FnOnce() -> bool,
    ) -> Attempt {
        let mut state = lock(&self.0);
        if let Some(wait) = state.retry_after(address, now) {
            return Attempt::Limited(wait);
        }
        if verify() {
            if forget {
                state.addresses.retain(|(tracked, _)| *tracked != address);
            }
            if !state.trusted.contains(&address) {
                if state.trusted.len() >= TRACKED {
                    state.trusted.pop_front();
                }
                state.trusted.push_back(address);
            }
            return Attempt::Accepted;
        }
        state.fail(address, now);
        Attempt::Rejected(state.retry_after(address, now))
    }

    /// Forgets everything, for a new token.
    pub fn clear(&self) {
        *lock(&self.0) = State::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(n: u32) -> IpAddr {
        IpAddr::from((0x0a00_0000 + n).to_be_bytes())
    }

    #[test]
    fn five_failures_stop_an_address_for_the_rest_of_the_minute() {
        let limiter = RateLimiter::default();
        let start = Instant::now();
        for i in 0..4 {
            assert_eq!(
                limiter.attempt(address(1), start, true, || false),
                Attempt::Rejected(None),
                "{i}"
            );
        }
        assert_eq!(
            limiter.attempt(address(1), start, true, || false),
            Attempt::Rejected(Some(60))
        );
        // The right token is not even looked at.
        assert_eq!(
            limiter.attempt(address(1), start, true, || unreachable!()),
            Attempt::Limited(60)
        );
        let later = start + Duration::from_millis(59_500);
        assert_eq!(limiter.retry_after(address(1), later), Some(1));
        assert_eq!(limiter.retry_after(address(2), start), None);
        assert_eq!(
            limiter.attempt(address(1), start + WINDOW, true, || true),
            Attempt::Accepted
        );
    }

    #[test]
    fn success_forgets_failures_only_when_asked() {
        let limiter = RateLimiter::default();
        let now = Instant::now();
        for _ in 0..4 {
            limiter.attempt(address(1), now, true, || false);
        }
        limiter.attempt(address(1), now, false, || true);
        assert_eq!(
            limiter.attempt(address(1), now, true, || false),
            Attempt::Rejected(Some(60))
        );
        limiter.clear();
        for _ in 0..4 {
            limiter.attempt(address(1), now, true, || false);
        }
        limiter.attempt(address(1), now, true, || true);
        assert_eq!(
            limiter.attempt(address(1), now, true, || false),
            Attempt::Rejected(None)
        );
    }

    #[test]
    fn many_addresses_share_a_limit_that_spares_known_ones() {
        let limiter = RateLimiter::default();
        let now = Instant::now();
        assert_eq!(
            limiter.attempt(address(1000), now, true, || true),
            Attempt::Accepted
        );
        for n in 0..OVERALL - 1 {
            assert_eq!(
                limiter.attempt(address(n), now, true, || false),
                Attempt::Rejected(None),
                "{n}"
            );
        }
        assert_eq!(
            limiter.attempt(address(OVERALL), now, true, || false),
            Attempt::Rejected(Some(60))
        );
        assert_eq!(
            limiter.attempt(address(500), now, true, || unreachable!()),
            Attempt::Limited(60)
        );
        assert_eq!(
            limiter.attempt(address(1000), now, true, || true),
            Attempt::Accepted
        );
        assert_eq!(limiter.retry_after(address(500), now + WINDOW), None);
    }

    #[test]
    fn the_table_stays_small() {
        let limiter = RateLimiter::default();
        let now = Instant::now();
        for n in 0..OVERALL - 1 {
            limiter.attempt(address(n), now, true, || false);
        }
        assert_eq!(lock(&limiter.0).addresses.len(), TRACKED);
    }
}
