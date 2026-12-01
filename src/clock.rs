// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The system counter that programs read: CNTPCT_EL0 and CNTVCT_EL0.

use std::time::{Duration, Instant};

/// The counter of one process: the time since the process started, in
/// ticks of its frequency.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: Instant,
    frequency: u64,
}

impl Clock {
    /// A clock that starts now, with `frequency` ticks each second.
    pub fn new(frequency: u64) -> Clock {
        Clock {
            start: Instant::now(),
            frequency,
        }
    }

    pub fn frequency(&self) -> u64 {
        self.frequency
    }

    pub fn ticks(&self) -> u64 {
        ticks(self.start.elapsed(), self.frequency)
    }

    /// The time since the process started.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

/// The ticks of `frequency` in `elapsed`, rounded down.
pub fn ticks(elapsed: Duration, frequency: u64) -> u64 {
    (elapsed.as_nanos() * u128::from(frequency) / 1_000_000_000) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tick_is_32_ns_at_31_25_mhz() {
        let frequency = 31_250_000;
        assert_eq!(ticks(Duration::from_nanos(31), frequency), 0);
        assert_eq!(ticks(Duration::from_nanos(32), frequency), 1);
        assert_eq!(ticks(Duration::from_secs(1), frequency), 31_250_000);
        // No overflow after a year.
        let year = Duration::from_secs(365 * 24 * 3600);
        assert_eq!(ticks(year, frequency), 365 * 24 * 3600 * 31_250_000);
    }

    #[test]
    fn one_tick_is_52_ns_at_19_2_mhz() {
        let frequency = 19_200_000;
        assert_eq!(ticks(Duration::from_nanos(52), frequency), 0);
        assert_eq!(ticks(Duration::from_nanos(53), frequency), 1);
        assert_eq!(ticks(Duration::from_secs(1), frequency), 19_200_000);
    }

    #[test]
    fn clock_ticks_grow() {
        let clock = Clock::new(31_250_000);
        assert_eq!(clock.frequency(), 31_250_000);
        let first = clock.ticks();
        std::thread::sleep(Duration::from_millis(2));
        assert!(clock.ticks() >= first + 2 * 31_250);
    }
}
