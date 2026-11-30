// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The console that a program is made for.

/// The console that a program is made for. The NPDM of a program tells
/// them apart (`crate::npdm`). An NRO is a Switch 1 program: libnx, which
/// builds them, is for the Switch 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    Switch1,
    Switch2,
}

impl Console {
    /// The frequency of the system counter (CNTFRQ_EL0), which the SDK of
    /// the console uses to convert ticks to time.
    pub const fn counter_frequency(self) -> u64 {
        match self {
            // 19.2 MHz: libnx converts ticks to nanoseconds as
            // tick * 625 / 12 (nx/include/switch/arm/counter.h,
            // armTicksToNs).
            Console::Switch1 => 19_200_000,
            // Switch2CNTFRQ in Lichii and Eglantine
            // (src/common/cpu_features.h).
            Console::Switch2 => 31_250_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_frequencies_match_the_tick_lengths_of_the_sdks() {
        // libnx: 1 tick is 625 / 12 ns.
        assert_eq!(
            Console::Switch1.counter_frequency() * 625 / 12,
            1_000_000_000
        );
        // 1 tick is 32 ns.
        assert_eq!(Console::Switch2.counter_frequency() * 32, 1_000_000_000);
    }
}
