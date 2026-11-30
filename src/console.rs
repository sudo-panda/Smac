// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The console that a program is made for.

use crate::layout::{ALIAS_REGION, HEAP_REGION};

const MIB: u64 = 1 << 20;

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

    /// The size of the memory pool of applications. Lichii and Eglantine
    /// give Switch 2 programs the 12 GiB memory arrangement (src/core/
    /// core.cpp), and src/core/hle/kernel/board/nintendo/nx/
    /// k_system_control.cpp (GetApplicationPoolSize) gives the pool of each
    /// arrangement: 3285 MiB for the 4 GiB arrangement of the Switch 1, and
    /// 9809 MiB for the 12 GiB arrangement.
    pub const fn application_pool_size(self) -> u64 {
        match self {
            Console::Switch1 => 3285 * MIB,
            Console::Switch2 => 9809 * MIB,
        }
    }

    /// The most memory that a process can use. For a 64-bit address space
    /// it is the heap region (Eden src/core/hle/kernel/k_process.cpp,
    /// Initialize). Lichii adds the alias region for Switch 2 programs,
    /// whose SDK sizes its heaps from more memory than the heap region
    /// holds (src/core/hle/kernel/k_process.cpp, and NX2_NOTES.md row 37).
    pub const fn max_process_memory(self) -> u64 {
        match self {
            Console::Switch1 => HEAP_REGION.size,
            Console::Switch2 => HEAP_REGION.size + ALIAS_REGION.size,
        }
    }

    /// The total memory of a process (svcGetInfo TotalMemorySize): the
    /// application pool, at most the memory that a process can use, as in
    /// Eden (k_process.cpp, GetTotalUserPhysicalMemorySize) for a process
    /// that is alone in the pool.
    pub const fn total_memory(self) -> u64 {
        let pool = self.application_pool_size();
        let max = self.max_process_memory();
        if pool < max { pool } else { max }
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

    #[test]
    fn total_memory_is_the_application_pool() {
        assert_eq!(Console::Switch1.total_memory(), 0xcd50_0000);
        assert_eq!(Console::Switch2.total_memory(), 0x2_6510_0000);
        // The Switch 2 pool is larger than the heap region.
        assert!(Console::Switch2.total_memory() > HEAP_REGION.size);
        assert_eq!(Console::Switch1.max_process_memory(), 8 << 30);
        assert_eq!(Console::Switch2.max_process_memory(), 72 << 30);
    }
}
