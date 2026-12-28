//! Per-stream packet indexes: rollover estimation and replay protection.

use super::SrtpError;

/// SSRCs tracked per direction and packet type.
const MAX_STREAMS: usize = 16;
/// Indexes this far behind the highest one, or farther, are refused.
const WINDOW: u64 = 64;

/// The highest index seen on a stream and which of the 64 up to it were used.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReplayWindow {
    highest: u64,
    /// Bit `k` stands for index `highest - k`.
    used: u64,
}

impl ReplayWindow {
    pub(super) fn accepts(&self, index: u64) -> bool {
        match self.highest.checked_sub(index) {
            Some(age) => age < WINDOW && self.used & (1 << age) == 0,
            None => true,
        }
    }

    /// The state after using `index`, which `window` must have accepted.
    pub(super) fn advanced(window: Option<Self>, index: u64) -> Self {
        let Some(mut window) = window else {
            return Self {
                highest: index,
                used: 1,
            };
        };
        match window.highest.checked_sub(index) {
            Some(age) => window.used |= 1 << age,
            None => {
                let ahead = index - window.highest;
                window.used = if ahead < WINDOW {
                    window.used << ahead | 1
                } else {
                    1
                };
                window.highest = index;
            }
        }
        window
    }
}

/// The 48-bit index `ROC || SEQ` of an RTP packet on a stream, provided it was
/// not used before.
pub(super) fn packet_index(window: Option<ReplayWindow>, seq: u16) -> Result<u64, SrtpError> {
    // A stream starts with a rollover counter of zero.
    let Some(window) = window else {
        return Ok(seq.into());
    };
    let index = estimate_index(window.highest, seq).ok_or(SrtpError::Replay)?;
    if !window.accepts(index) {
        return Err(SrtpError::Replay);
    }
    Ok(index)
}

/// RFC 3711 Appendix A: picks the rollover counter that puts `seq` closest to
/// the highest index. `None` if that counter would leave its 32 bits.
fn estimate_index(highest: u64, seq: u16) -> Option<u64> {
    let roc = (highest >> 16) as u32;
    let s_l = i32::from(highest as u16);
    let seq_number = i32::from(seq);
    let roc = if s_l < 32768 {
        if seq_number - s_l > 32768 {
            roc.checked_sub(1)?
        } else {
            roc
        }
    } else if s_l - 32768 > seq_number {
        roc.checked_add(1)?
    } else {
        roc
    };
    Some(u64::from(roc) << 16 | u64::from(seq))
}

/// State by SSRC. Entries are never evicted, which bounds what a peer can make
/// us keep and means an old stream cannot be replayed after being forgotten.
pub(super) struct Streams<T>(Vec<(u32, T)>);

impl<T> Default for Streams<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Copy> Streams<T> {
    /// The state of `ssrc`, or `None` for a new stream that there is room for.
    pub(super) fn get(&self, ssrc: u32) -> Result<Option<T>, SrtpError> {
        match self.0.iter().find(|(known, _)| *known == ssrc) {
            Some((_, state)) => Ok(Some(*state)),
            None if self.0.len() < MAX_STREAMS => Ok(None),
            None => Err(SrtpError::TooManyStreams),
        }
    }

    /// Stores the state of a stream that [`Self::get`] accepted.
    pub(super) fn set(&mut self, ssrc: u32, state: T) {
        match self.0.iter_mut().find(|(known, _)| *known == ssrc) {
            Some(entry) => entry.1 = state,
            None => self.0.push((ssrc, state)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_the_rollover_counter() {
        let index = |roc: u64, seq: u64| roc << 16 | seq;
        assert_eq!(estimate_index(index(5, 100), 32868), Some(index(5, 32868)));
        assert_eq!(estimate_index(index(5, 100), 32869), Some(index(4, 32869)));
        assert_eq!(estimate_index(index(5, 40000), 7232), Some(index(5, 7232)));
        assert_eq!(estimate_index(index(5, 40000), 7231), Some(index(6, 7231)));
        // The counter does not leave its 32 bits.
        assert_eq!(estimate_index(index(0, 100), 40000), None);
        assert_eq!(estimate_index(index(0xFFFF_FFFF, 65535), 0), None);
    }

    #[test]
    fn a_long_jump_forgets_the_window() {
        let window = ReplayWindow::advanced(None, 10);
        let window = ReplayWindow::advanced(Some(window), 1000);
        assert!(window.accepts(999));
        assert!(!window.accepts(1000));
        assert!(!window.accepts(936));
        assert!(window.accepts(937));
    }
}
