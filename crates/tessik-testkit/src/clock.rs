//! Deterministic clock for tests.

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use tessik_protocol::Clock;

/// A clock that only moves when a test advances it.
#[derive(Debug)]
pub struct FixedClock {
    now: Mutex<SystemTime>,
}

impl FixedClock {
    /// Creates a clock fixed at `start`.
    pub fn new(start: SystemTime) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    /// Moves the clock forward by `duration`.
    pub fn advance(&self, duration: Duration) {
        let mut now = self.now.lock().expect("FixedClock mutex poisoned");
        *now += duration;
    }
}

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        *self.now.lock().expect("FixedClock mutex poisoned")
    }
}
