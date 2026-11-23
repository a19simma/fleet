//! Wall clock for the login limit backoff (ADR-0116, ADR-0118).
//!
//! Production reads [`SystemTime`] through [`SystemClock`]; tests inject a [`ManualClock`].

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Source of `now` for limit state, injected as a parameter.
pub trait Clock: Send + Sync {
    /// The current wall-clock instant.
    fn now(&self) -> SystemTime;

    /// Milliseconds since the Unix epoch, 0 before it, `i64::MAX` past the range.
    fn now_ms(&self) -> i64 {
        unix_ms(self.now())
    }
}

/// Milliseconds since the Unix epoch, 0 before it, `i64::MAX` past the range.
pub fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// A clock that moves only when told to.
#[derive(Debug)]
pub struct ManualClock {
    now: Mutex<SystemTime>,
}

impl ManualClock {
    /// A clock that reads `start`.
    pub const fn new(start: SystemTime) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    /// A clock that reads `ms` milliseconds after the Unix epoch.
    pub fn at_ms(ms: u64) -> Self {
        Self::new(UNIX_EPOCH + Duration::from_millis(ms))
    }

    /// Sets the reading to `at`.
    pub fn set(&self, at: SystemTime) {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = at;
    }

    /// Moves the reading forward by `by`.
    pub fn advance(&self, by: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *now += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
