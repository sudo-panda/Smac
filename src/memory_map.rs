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

/// Horizon kernel Result codes that the memory SVCs give, from the
/// Switchbrew SVC page.
pub const RESULT_INVALID_SIZE: u32 = 0xca01;
pub const RESULT_INVALID_ADDRESS: u32 = 0xcc01;
pub const RESULT_INVALID_CURRENT_MEMORY: u32 = 0xd401;
pub const RESULT_INVALID_NEW_MEMORY_PERMISSION: u32 = 0xd801;

/// MemoryAttribute bits.
pub const ATTRIBUTE_LOCKED: u32 = 1 << 0;
pub const ATTRIBUTE_UNCACHED: u32 = 1 << 3;

/// MemoryState bit 8: svcSetMemoryPermission can change the permission.
const FLAG_CAN_REPROTECT: u32 = 1 << 8;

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

    /// The page access that gives EL0 this permission, or `None` if no
    /// access does. EL0 has no access to an EL1-only page.
    pub fn user_access(self) -> Option<Access> {
        match self {
            Permission::NONE => Some(Access::ReadOnly),
            Permission::READ => Some(Access::UserReadOnly),
            Permission::READ_WRITE => Some(Access::UserReadWrite),
            Permission::READ_EXECUTE => Some(Access::UserReadExecute),
            _ => None,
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

    /// svcSetMemoryPermission: gives `size` bytes at `address` the
    /// permission `permission`, or gives the Result code of the error.
    /// The checks and their Result codes are those of the Switchbrew SVC
    /// page, in its order.
    pub fn set_permission(
        &mut self,
        address: u64,
        size: u64,
        permission: Permission,
    ) -> Result<(), u32> {
        if !address.is_multiple_of(GRANULE) {
            return Err(RESULT_INVALID_ADDRESS);
        }
        if !size.is_multiple_of(GRANULE) || size == 0 {
            return Err(RESULT_INVALID_SIZE);
        }
        let end = address
            .checked_add(size)
            .filter(|&end| address >= self.address_space.start && end <= self.address_space.end())
            .ok_or(RESULT_INVALID_CURRENT_MEMORY)?;
        if ![Permission::NONE, Permission::READ, Permission::READ_WRITE].contains(&permission) {
            return Err(RESULT_INVALID_NEW_MEMORY_PERMISSION);
        }
        let allowed = self
            .ranges()
            .iter()
            .filter(|range| range.address < end && address < range.address + range.size)
            .all(|range| {
                range.state.0 & FLAG_CAN_REPROTECT != 0
                    && range.attribute & (ATTRIBUTE_LOCKED | ATTRIBUTE_UNCACHED) == 0
            });
        if !allowed {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.split_at(address);
        self.split_at(end);
        for (_, block) in self.blocks.range_mut(address..end) {
            block.permission = permission;
        }
        Ok(())
    }

    /// Splits the block that holds `address` in two at `address`, if
    /// `address` is inside it.
    fn split_at(&mut self, address: u64) {
        let Some((&start, block)) = self.blocks.range_mut(..address).next_back() else {
            return;
        };
        if start + block.size <= address {
            return;
        }
        let second = Block {
            size: start + block.size - address,
            ..*block
        };
        block.size = address - start;
        self.blocks.insert(address, second);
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
    fn set_permission_changes_part_of_a_block() {
        let mut map = map();
        map.set_permission(0x1000_4000, 0x1000, Permission::READ)
            .unwrap();
        let ranges: Vec<_> = [0x1000_3000, 0x1000_4000, 0x1000_5000]
            .into_iter()
            .map(|address| {
                let info = map.query(address).unwrap();
                (info.address, info.size, info.permission)
            })
            .collect();
        assert_eq!(
            ranges,
            [
                (0x1000_3000, 0x1000, Permission::READ_WRITE),
                (0x1000_4000, 0x1000, Permission::READ),
                (0x1000_5000, 0x1000, Permission::READ_WRITE),
            ]
        );
        // Back to read and write: the three parts look the same again.
        map.set_permission(0x1000_4000, 0x1000, Permission::READ_WRITE)
            .unwrap();
        let info = map.query(0x1000_4000).unwrap();
        assert_eq!((info.address, info.size), (0x1000_3000, 0x3000));
    }

    #[test]
    fn set_permission_errors_have_the_switchbrew_result_codes() {
        let mut map = map();
        let rw = Permission::READ_WRITE;
        // Unaligned address, then unaligned and zero size.
        assert_eq!(map.set_permission(0x1000_3001, 0x1000, rw), Err(0xcc01));
        assert_eq!(map.set_permission(0x1000_3000, 0x800, rw), Err(0xca01));
        assert_eq!(map.set_permission(0x1000_3000, 0, rw), Err(0xca01));
        // Outside the address space, and a range that wraps.
        assert_eq!(map.set_permission(0x0fff_f000, 0x2000, rw), Err(0xd401));
        assert_eq!(
            map.set_permission(0x1000_3000, u64::MAX - 0xfff, rw),
            Err(0xd401)
        );
        // Execute and write-only are not allowed.
        assert_eq!(
            map.set_permission(0x1000_3000, 0x1000, Permission(5)),
            Err(0xd801)
        );
        assert_eq!(
            map.set_permission(0x1000_3000, 0x1000, Permission(2)),
            Err(0xd801)
        );
        // Code has no FlagCanReprotect, and free memory has no flags.
        assert_eq!(map.set_permission(0x1000_0000, 0x1000, rw), Err(0xd401));
        assert_eq!(map.set_permission(0x1000_5000, 0x2000, rw), Err(0xd401));
        // Nothing changed.
        let info = map.query(0x1000_3000).unwrap();
        assert_eq!((info.size, info.permission), (0x3000, rw));
    }

    #[test]
    fn user_access_gives_the_page_access_of_a_permission() {
        assert_eq!(Permission::NONE.user_access(), Some(Access::ReadOnly));
        assert_eq!(Permission::READ.user_access(), Some(Access::UserReadOnly));
        assert_eq!(Permission(3).user_access(), Some(Access::UserReadWrite));
        assert_eq!(Permission(5).user_access(), Some(Access::UserReadExecute));
        assert_eq!(Permission(7).user_access(), None);
    }

    #[test]
    #[should_panic(expected = "overlaps")]
    fn overlapping_mappings_panic() {
        let mut map = map();
        map.map(0x1000_1000, 0x1000, MemoryState::CODE, Permission::READ);
    }
}
