// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The system counter that programs read: CNTPCT_EL0 and CNTVCT_EL0.

use std::time::{Duration, Instant};

/// The frequency of the system counter of the Switch 2, which its SDK uses
/// to convert ticks to time: Switch2CNTFRQ in Lichii and Eglantine
/// (src/common/cpu_features.h).
pub const COUNTER_FREQUENCY: u64 = 31_250_000;

/// The counter of one process: the time since the process started, in
/// ticks of `COUNTER_FREQUENCY`.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: Instant,
}

impl Clock {
    pub fn new() -> Clock {
        Clock {
            start: Instant::now(),
        }
    }

    pub fn ticks(&self) -> u64 {
        ticks(self.start.elapsed())
    }
}

impl Default for Clock {
    fn default() -> Clock {
        Clock::new()
    }
}

/// The ticks of `COUNTER_FREQUENCY` in `elapsed`, rounded down.
pub fn ticks(elapsed: Duration) -> u64 {
    (elapsed.as_nanos() * u128::from(COUNTER_FREQUENCY) / 1_000_000_000) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tick_is_32_ns() {
        assert_eq!(ticks(Duration::from_nanos(31)), 0);
        assert_eq!(ticks(Duration::from_nanos(32)), 1);
        assert_eq!(ticks(Duration::from_secs(1)), 31_250_000);
        // No overflow after a year.
        let year = Duration::from_secs(365 * 24 * 3600);
        assert_eq!(ticks(year), 365 * 24 * 3600 * 31_250_000);
    }

    #[test]
    fn clock_ticks_grow() {
        let clock = Clock::new();
        let first = clock.ticks();
        std::thread::sleep(Duration::from_millis(2));
        assert!(clock.ticks() >= first + 2 * 31_250);
    }
}
