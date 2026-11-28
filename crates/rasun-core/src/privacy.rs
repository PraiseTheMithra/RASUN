//! Privacy-oriented runtime helpers.
//!
//! NIP-17 gift wrapping already hides message contents and tweaks the
//! outward timestamp, but transport timing can still reveal useful
//! correlation information. This module adds a configurable response
//! delay window so request-triggered network activity is less immediate
//! and less uniform.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_RESPONSE_DELAY_MIN_MS: u64 = 1_500;
pub const DEFAULT_RESPONSE_DELAY_MAX_MS: u64 = 4_500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponseJitter {
    min_delay: Duration,
    max_delay: Duration,
}

impl ResponseJitter {
    /// Validate user input consistently in CLI and embedding applications.
    pub fn try_new(
        min_delay_ms: u64,
        max_delay_ms: u64,
    ) -> Result<Self, crate::ConfigurationError> {
        if min_delay_ms > max_delay_ms || max_delay_ms > 60_000 {
            return Err(crate::ConfigurationError::ResponseDelays);
        }
        Ok(Self::new(min_delay_ms, max_delay_ms))
    }

    pub fn new(min_delay_ms: u64, max_delay_ms: u64) -> Self {
        let (min_delay_ms, max_delay_ms) = if min_delay_ms <= max_delay_ms {
            (min_delay_ms, max_delay_ms)
        } else {
            (max_delay_ms, min_delay_ms)
        };

        Self {
            min_delay: Duration::from_millis(min_delay_ms),
            max_delay: Duration::from_millis(max_delay_ms),
        }
    }

    pub fn min_delay_ms(self) -> u64 {
        self.min_delay.as_millis() as u64
    }

    pub fn max_delay_ms(self) -> u64 {
        self.max_delay.as_millis() as u64
    }

    pub fn delay_for_event(self, event_id: &nostr_sdk::EventId) -> Duration {
        self.delay_for_seed(entropy_seed(event_id))
    }

    pub async fn sleep_for_event(self, event_id: &nostr_sdk::EventId) {
        let delay = self.delay_for_event(event_id);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    fn delay_for_seed(self, seed: u64) -> Duration {
        let min_ms = self.min_delay_ms();
        let max_ms = self.max_delay_ms();
        if max_ms <= min_ms {
            return self.min_delay;
        }

        let width = max_ms - min_ms;
        let offset = if width == u64::MAX {
            seed
        } else {
            seed % (width + 1)
        };
        Duration::from_millis(min_ms + offset)
    }
}

fn entropy_seed(event_id: &nostr_sdk::EventId) -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    event_id.to_hex().hash(&mut hasher);
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::ResponseJitter;

    #[test]
    fn normalizes_reversed_delay_bounds() {
        let jitter = ResponseJitter::new(4_500, 1_500);

        assert_eq!(jitter.min_delay_ms(), 1_500);
        assert_eq!(jitter.max_delay_ms(), 4_500);
    }

    #[test]
    fn zero_window_disables_jitter() {
        let jitter = ResponseJitter::new(0, 0);

        assert_eq!(jitter.delay_for_seed(9).as_millis(), 0);
    }

    #[test]
    fn generated_delay_stays_inside_configured_window() {
        let jitter = ResponseJitter::new(100, 200);
        let delay_ms = jitter.delay_for_seed(1_234).as_millis() as u64;

        assert!((100..=200).contains(&delay_ms));
    }

    #[test]
    fn full_u64_library_delay_range_does_not_overflow() {
        let jitter = ResponseJitter::new(0, u64::MAX);
        assert_eq!(
            jitter.delay_for_seed(u64::MAX).as_millis(),
            u128::from(u64::MAX)
        );
        assert_eq!(jitter.delay_for_seed(0).as_millis(), 0);
    }
}
