// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The memory map of a process: the state, the permission and the
//! attribute of each page, as the kernel sees them.
//!
//! Source: the Switchbrew SVC page (MemoryInfo, MemoryPermission,
//! MemoryAttribute, MemoryState and MemoryType).

use std::collections::BTreeMap;

use crate::layout::Region;
use crate::mmu::{Access, GRANULE};

/// A memory state: the memory type in bits [7:0], and flags that tell
/// what the kernel allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryState(pub u32);

impl MemoryState {
    pub const FREE: MemoryState = MemoryState(0x0000_0000);
    /// The code of the program: its text and read-only data.
    pub const CODE: MemoryState = MemoryState(0x00dc_7e03);
    /// The data and BSS of the program. The [4.0.0+] value.
    pub const CODE_DATA: MemoryState = MemoryState(0x03fe_bd04);
    /// The heap. The [4.0.0+] value.
    pub const NORMAL: MemoryState = MemoryState(0x037e_bd05);
    pub const STACK: MemoryState = MemoryState(0x005c_3c0b);
    pub const THREAD_LOCAL: MemoryState = MemoryState(0x0040_200c);
    pub const INACCESSIBLE: MemoryState = MemoryState(0x0000_0010);

    /// The MemoryType that svcQueryMemory gives: bits [7:0].
    pub fn memory_type(self) -> u32 {
        self.0 & 0xff
    }
}

/// A memory permission: Read is bit 0, Write bit 1 and Execute bit 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permission(pub u32);

impl Permission {
    pub const NONE: Permission = Permission(0);
    pub const READ: Permission = Permission(1);
    pub const READ_WRITE: Permission = Permission(3);
    pub const READ_EXECUTE: Permission = Permission(5);

    /// The permission of an EL0 page with `access`. EL0 has no access to
    /// an EL1-only page.
    pub fn of_access(access: Access) -> Permission {
        match access {
            Access::UserReadOnly => Permission::READ,
            Access::UserReadWrite => Permission::READ_WRITE,
            Access::UserReadExecute => Permission::READ_EXECUTE,
            Access::ReadOnly
            | Access::ReadWrite
            | Access::ReadExecute
            | Access::ReadWriteExecute => Permission::NONE,
        }
    }
}

/// What svcQueryMemory gives for an address: the largest range around it
/// that has one state, permission and attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryInfo {
    pub address: u64,
    pub size: u64,
    pub state: MemoryState,
    pub attribute: u32,
    pub permission: Permission,
}

impl MemoryInfo {
    /// The size of the MemoryInfo struct in guest memory.
    pub const SIZE: usize = 0x28;

    /// The struct in guest memory: BaseAddress, Size, MemoryType,
    /// MemoryAttribute, MemoryPermission, IpcRefCount, DeviceRefCount and
    /// padding. The kernel has no IPC or device mappings, so both reference
    /// counts are 0.
    pub fn bytes(&self) -> [u8; MemoryInfo::SIZE] {
        let mut bytes = [0; MemoryInfo::SIZE];
        bytes[0..8].copy_from_slice(&self.address.to_le_bytes());
        bytes[8..0x10].copy_from_slice(&self.size.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.state.memory_type().to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self.attribute.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&self.permission.0.to_le_bytes());
        bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    size: u64,
    state: MemoryState,
    permission: Permission,
    attribute: u32,
}

/// The memory map of the addresses in one address space. Addresses that
/// no mapping covers are free.
#[derive(Clone, Debug)]
pub struct MemoryMap {
    address_space: Region,
    /// Mapped blocks by start address. They do not overlap.
    blocks: BTreeMap<u64, Block>,
}

impl MemoryMap {
    pub fn new(address_space: Region) -> MemoryMap {
        MemoryMap {
            address_space,
            blocks: BTreeMap::new(),
        }
    }

    /// Adds `size` bytes at `address` with `state` and `permission`, and
    /// no attribute. Panics if the range is not 4 KiB aligned, is not in
    /// the address space, or overlaps a block: the loader gives only
    /// valid ranges.
    pub fn map(&mut self, address: u64, size: u64, state: MemoryState, permission: Permission) {
        assert!(
            address.is_multiple_of(GRANULE) && size.is_multiple_of(GRANULE) && size != 0,
            "unaligned mapping {address:#x}, size {size:#x}"
        );
        let end = address.checked_add(size).expect("mapping wraps");
        assert!(
            address >= self.address_space.start && end <= self.address_space.end(),
            "mapping {address:#x}..{end:#x} is outside the address space"
        );
        let before = self.blocks.range(..end).next_back();
        if let Some((&start, block)) = before {
            assert!(
                start + block.size <= address,
                "mapping {address:#x}..{end:#x} overlaps the block at {start:#x}"
            );
        }
        self.blocks.insert(
            address,
            Block {
                size,
                state,
                permission,
                attribute: 0,
            },
        );
    }

    /// The memory info for `address`, or `None` if the address is outside
    /// the address space. Neighbor blocks with the same state, permission
    /// and attribute are one range.
    pub fn query(&self, address: u64) -> Option<MemoryInfo> {
        let space = self.address_space;
        if address < space.start || address >= space.end() {
            return None;
        }
        let ranges = self.ranges();
        let index = ranges
            .iter()
            .position(|range| address < range.address + range.size)?;
        let mut info = ranges[index];
        // Join the neighbors that look the same.
        for next in &ranges[index + 1..] {
            if !same_kind(&info, next) {
                break;
            }
            info.size += next.size;
        }
        for previous in ranges[..index].iter().rev() {
            if !same_kind(&info, previous) {
                break;
            }
            info.address = previous.address;
            info.size += previous.size;
        }
        Some(info)
    }

    /// The blocks and the free gaps between them, in address order, from
    /// the start to the end of the address space.
    fn ranges(&self) -> Vec<MemoryInfo> {
        let mut ranges = Vec::new();
        let mut next = self.address_space.start;
        let free = |address, size| MemoryInfo {
            address,
            size,
            state: MemoryState::FREE,
            attribute: 0,
            permission: Permission::NONE,
        };
        for (&start, block) in &self.blocks {
            if start > next {
                ranges.push(free(next, start - next));
            }
            ranges.push(MemoryInfo {
                address: start,
                size: block.size,
                state: block.state,
                attribute: block.attribute,
                permission: block.permission,
            });
            next = start + block.size;
        }
        if next < self.address_space.end() {
            ranges.push(free(next, self.address_space.end() - next));
        }
        ranges
    }
}

fn same_kind(a: &MemoryInfo, b: &MemoryInfo) -> bool {
    (a.state, a.permission, a.attribute) == (b.state, b.permission, b.attribute)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACE: Region = Region {
        start: 0x1000_0000,
        size: 0x1000_0000,
    };

    fn map() -> MemoryMap {
        let mut map = MemoryMap::new(SPACE);
        map.map(
            0x1000_0000,
            0x2000,
            MemoryState::CODE,
            Permission::READ_EXECUTE,
        );
        map.map(0x1000_2000, 0x1000, MemoryState::CODE, Permission::READ);
        map.map(
            0x1000_3000,
            0x3000,
            MemoryState::CODE_DATA,
            Permission::READ_WRITE,
        );
        map.map(
            0x1800_0000,
            0x1000,
            MemoryState::STACK,
            Permission::READ_WRITE,
        );
        map.map(
            0x1800_1000,
            0x1000,
            MemoryState::STACK,
            Permission::READ_WRITE,
        );
        map
    }

    #[test]
    fn query_gives_the_block_that_holds_the_address() {
        let map = map();
        assert_eq!(
            map.query(0x1000_2abc),
            Some(MemoryInfo {
                address: 0x1000_2000,
                size: 0x1000,
                state: MemoryState::CODE,
                attribute: 0,
                permission: Permission::READ,
            })
        );
    }

    #[test]
    fn query_gives_the_free_range_between_blocks() {
        let map = map();
        let info = map.query(0x1200_0000).unwrap();
        assert_eq!(
            (info.address, info.size),
            (0x1000_6000, 0x0800_0000 - 0x6000)
        );
        assert_eq!(
            (info.state, info.permission),
            (MemoryState::FREE, Permission::NONE)
        );
        let last = map.query(0x1fff_ffff).unwrap();
        assert_eq!(
            (last.address, last.size),
            (0x1800_2000, 0x0800_0000 - 0x2000)
        );
    }

    #[test]
    fn query_joins_neighbor_blocks_that_look_the_same() {
        let map = map();
        let info = map.query(0x1800_1800).unwrap();
        assert_eq!((info.address, info.size), (0x1800_0000, 0x2000));
    }

    #[test]
    fn query_outside_the_address_space_gives_none() {
        let map = map();
        assert_eq!(map.query(0x0fff_ffff), None);
        assert_eq!(map.query(0x2000_0000), None);
    }

    #[test]
    fn memory_info_bytes_follow_the_switchbrew_layout() {
        let info = MemoryInfo {
            address: 0x1122_3344_5566_7788,
            size: 0x10_0000,
            state: MemoryState::NORMAL,
            attribute: 0x10,
            permission: Permission::READ_WRITE,
        };
        let bytes = info.bytes();
        assert_eq!(bytes[0..8], 0x1122_3344_5566_7788_u64.to_le_bytes());
        assert_eq!(bytes[8..0x10], 0x10_0000_u64.to_le_bytes());
        // MemoryType 5 (Normal, the heap): bits [7:0] of 0x037ebd05.
        assert_eq!(bytes[0x10..0x14], [5, 0, 0, 0]);
        assert_eq!(bytes[0x14..0x18], [0x10, 0, 0, 0]);
        assert_eq!(bytes[0x18..0x1c], [3, 0, 0, 0]);
        assert_eq!(bytes[0x1c..0x28], [0; 12]);
    }

    #[test]
    fn el1_only_pages_have_no_permission() {
        assert_eq!(Permission::of_access(Access::ReadExecute), Permission::NONE);
        assert_eq!(
            Permission::of_access(Access::UserReadExecute),
            Permission(5)
        );
        assert_eq!(Permission::of_access(Access::UserReadWrite), Permission(3));
        assert_eq!(Permission::of_access(Access::UserReadOnly), Permission(1));
    }

    #[test]
    #[should_panic(expected = "overlaps")]
    fn overlapping_mappings_panic() {
        let mut map = map();
        map.map(0x1000_1000, 0x1000, MemoryState::CODE, Permission::READ);
    }
}
