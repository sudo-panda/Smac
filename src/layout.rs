// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The virtual address space of a process.
//!
//! A process has a 39-bit address space (CreateProcess AddressSpaceType 3,
//! AddressSpace64Bit, on the Switchbrew SVC page). The region sizes are
//! those of Horizon for that type, from the KAddressSpaceInfo table and
//! KPageTableBase::InitializeForProcess in Eden
//! (src/core/hle/kernel/k_address_space_info.cpp and
//! k_page_table_base.cpp).
//!
//! Horizon puts the regions at random addresses. Smac puts them at fixed
//! addresses, so that each run is the same: the program at the start of
//! the address space, then the alias, heap, stack and kernel map regions,
//! with no overlap.

/// A range of virtual addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub size: u64,
}

impl Region {
    pub const fn end(self) -> u64 {
        self.start + self.size
    }
}

const GIB: u64 = 1 << 30;

/// The address space: the 39-bit addresses, from 0 up to 512 GiB. This is
/// the range that the memory blocks of Horizon cover (Eden
/// k_page_table_base.cpp, InitializeForProcess: start 0, end
/// 1 << as_width).
pub const ADDRESS_SPACE: Region = Region {
    start: 0,
    size: 512 * GIB,
};

/// The ASLR region, where a program and its mappings go: 128 MiB up to
/// 512 GiB, the Map39Bit region of Eden.
pub const ASLR_REGION: Region = Region {
    start: 128 << 20,
    size: 512 * GIB - (128 << 20),
};

/// Where the loader puts the program.
pub const CODE_START: u64 = ASLR_REGION.start;

pub const ALIAS_REGION: Region = Region {
    start: 64 * GIB,
    size: 64 * GIB,
};

pub const HEAP_REGION: Region = Region {
    start: ALIAS_REGION.end(),
    size: 8 * GIB,
};

pub const STACK_REGION: Region = Region {
    start: HEAP_REGION.end(),
    size: 2 * GIB,
};

/// The region for thread-local storage and I/O mappings.
pub const KERNEL_MAP_REGION: Region = Region {
    start: 192 * GIB,
    size: 64 * GIB,
};

/// The EL1 page that holds the vector table and the boot stub. It is
/// below the address space, so a program cannot map memory there.
pub const KERNEL_CODE: u64 = 64 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_are_in_the_address_space_and_do_not_overlap() {
        let regions = [ALIAS_REGION, HEAP_REGION, STACK_REGION, KERNEL_MAP_REGION];
        for region in regions {
            assert!(region.start > CODE_START, "{region:x?}");
            assert!(region.end() <= ASLR_REGION.end(), "{region:x?}");
        }
        for (i, a) in regions.iter().enumerate() {
            for b in &regions[i + 1..] {
                assert!(a.end() <= b.start || b.end() <= a.start, "{a:x?} {b:x?}");
            }
        }
        assert_eq!(ADDRESS_SPACE.end(), 1 << 39);
        assert_eq!(ASLR_REGION.end(), 1 << 39);
        const { assert!(KERNEL_CODE + 0x1000 <= ASLR_REGION.start) };
    }
}
