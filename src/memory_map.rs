// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The memory map of a process: the state, the permission and the
//! attribute of each page, as the kernel sees them.
//!
//! Sources: the Switchbrew SVC page (MemoryInfo, MemoryPermission,
//! MemoryAttribute, MemoryState and MemoryType). Where the page does not
//! describe a check, the check is that of Ryujinx
//! (src/Ryujinx.HLE/HOS/Kernel/Memory/KPageTableBase.cs, CheckRange and
//! its callers), which emulates Horizon.

use std::collections::BTreeMap;

use crate::layout::{ALIAS_REGION, ASLR_REGION, HEAP_REGION, Region, STACK_REGION};
use crate::mmu::{Access, GRANULE};

/// Horizon kernel Result codes that the memory SVCs give, from the
/// Switchbrew SVC page.
pub const RESULT_INVALID_SIZE: u32 = 0xca01;
pub const RESULT_INVALID_ADDRESS: u32 = 0xcc01;
pub const RESULT_INVALID_CURRENT_MEMORY: u32 = 0xd401;
pub const RESULT_INVALID_NEW_MEMORY_PERMISSION: u32 = 0xd801;
pub const RESULT_OUT_OF_MEMORY: u32 = 0xd001;
/// InvalidCombination (module 1, description 116), from Ryujinx
/// src/Ryujinx.Horizon.Common/KernelResult.cs.
pub const RESULT_INVALID_COMBINATION: u32 = 0xe801;
/// InvalidMemRange (module 1, description 110), from Ryujinx
/// src/Ryujinx.Horizon.Common/KernelResult.cs.
pub const RESULT_INVALID_MEMORY_REGION: u32 = 0xdc01;
/// LimitReached (module 1, description 132): the 0x10801 "Memory resource
/// limit reached" of svcSetHeapSize on the Switchbrew SVC page.
pub const RESULT_LIMIT_REACHED: u32 = 132 << 9 | 1;

/// MemoryAttribute bits. Bits 5 and 6 are [S2] GPU attributes.
pub const ATTRIBUTE_LOCKED: u32 = 1 << 0;
pub const ATTRIBUTE_IPC_LOCKED: u32 = 1 << 1;
pub const ATTRIBUTE_DEVICE_SHARED: u32 = 1 << 2;
pub const ATTRIBUTE_UNCACHED: u32 = 1 << 3;
pub const ATTRIBUTE_PERMISSION_LOCKED: u32 = 1 << 4;
/// Bit 5: the GPU can use the memory, in Lichii's name (svc_types.h,
/// MemoryAttribute::GpuAccessible). svcSetGpuMemoryAttribute sets it.
pub const ATTRIBUTE_GPU_ACCESSIBLE: u32 = 1 << 5;
const ATTRIBUTE_ALL: u32 = 0x7f;

/// The attributes that svcSetMemoryAttribute and svcSetGpuMemoryAttribute
/// set: Lichii's KMemoryAttribute::SetMask (k_memory_block.h).
const ATTRIBUTE_SET_MASK: u32 =
    ATTRIBUTE_UNCACHED | ATTRIBUTE_PERMISSION_LOCKED | ATTRIBUTE_GPU_ACCESSIBLE;

/// MemoryState bit 8: svcSetMemoryPermission can change the permission.
const FLAG_CAN_REPROTECT: u32 = 1 << 8;
/// MemoryState bit 15: svcMapMemory can map the memory to another place.
const FLAG_CAN_ALIAS: u32 = 1 << 15;
/// MemoryState bit 17: svcCreateTransferMemory can lock the memory (Eden
/// k_memory_block.h, FlagCanTransfer).
const FLAG_CAN_TRANSFER: u32 = 1 << 17;
/// MemoryState bit 24: svcSetMemoryAttribute can change Uncached.
const FLAG_CAN_CHANGE_ATTRIBUTE: u32 = 1 << 24;
/// MemoryState bit 27 ([17.0.0+]): svcSetMemoryAttribute can set
/// PermissionLocked.
const FLAG_CAN_PERMISSION_LOCK: u32 = 1 << 27;

/// A memory state: the memory type in bits [7:0], and flags that tell
/// what the kernel allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryState(pub u32);

/// The states are the values of the Switchbrew MemoryType table ([4.0.0+]
/// where it gives two), with the newer flags of the Switchbrew MemoryState
/// table: FlagLinearMapped (bit 26, [15.0.0+]) in each state, and
/// FlagCanPermissionLock (bit 27, [17.0.0+]) in CodeData. The flags that
/// each state has are those of Ryujinx
/// (src/Ryujinx.HLE/HOS/Kernel/Memory/MemoryState.cs).
impl MemoryState {
    pub const FREE: MemoryState = MemoryState(0x0000_0000);
    /// The code of the program: its text and read-only data.
    pub const CODE: MemoryState = MemoryState(0x04dc_7e03);
    /// The data and BSS of the program.
    pub const CODE_DATA: MemoryState = MemoryState(0x0ffe_bd04);
    /// The heap.
    pub const NORMAL: MemoryState = MemoryState(0x077e_bd05);
    pub const STACK: MemoryState = MemoryState(0x045c_3c0b);
    pub const THREAD_LOCAL: MemoryState = MemoryState(0x0440_200c);
    /// Memory of a shared memory object (svcMapSharedMemory).
    pub const SHARED: MemoryState = MemoryState(0x0440_2006);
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
    pub const WRITE: Permission = Permission(2);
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
    /// True for the first block of a mapping. Horizon does not join a
    /// mapping with the one before it (the DisableMergeAttribute of the
    /// memory blocks in Eden src/core/hle/kernel/k_memory_block.h), so a
    /// query and a merge stop at such a block.
    head: bool,
}

impl Block {
    fn info(&self, address: u64) -> MemoryInfo {
        MemoryInfo {
            address,
            size: self.size,
            state: self.state,
            attribute: self.attribute,
            permission: self.permission,
        }
    }
}

/// The regions of an address space that the memory SVCs check.
#[derive(Clone, Copy, Debug)]
pub struct Regions {
    /// The ASLR region: the alias code region of Horizon.
    pub aslr: Region,
    pub alias: Region,
    pub heap: Region,
    pub stack: Region,
}

impl Regions {
    /// The regions of a process (smac::layout).
    pub const PROCESS: Regions = Regions {
        aslr: ASLR_REGION,
        alias: ALIAS_REGION,
        heap: HEAP_REGION,
        stack: STACK_REGION,
    };

    /// True if shared memory can be at `address..end`: in the alias code
    /// region, and outside the heap and alias regions (Eden
    /// k_page_table_base.cpp, CanContain and GetRegionAddress, for
    /// KMemoryState::Shared). The caller checked that `address < end`.
    pub fn can_contain_shared(&self, address: u64, end: u64) -> bool {
        let outside = |region: Region| end <= region.start || address >= region.end();
        address >= self.aslr.start
            && end <= self.aslr.end()
            && outside(self.heap)
            && outside(self.alias)
    }
}

/// The memory map of the addresses in one address space. Addresses that
/// no mapping covers are free.
#[derive(Clone, Debug)]
pub struct MemoryMap {
    address_space: Region,
    regions: Regions,
    /// Mapped blocks by start address. They do not overlap.
    blocks: BTreeMap<u64, Block>,
    /// The size of the heap, at the start of the heap region.
    heap_size: u64,
    /// The size of the memory that svcMapPhysicalMemory mapped.
    physical_size: u64,
}

/// What a change of the heap size changes: the pages that the kernel must
/// map with read and write access, or unmap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeapChange {
    Map { address: u64, size: u64 },
    Unmap { address: u64, size: u64 },
    None,
}

impl MemoryMap {
    pub fn new(address_space: Region, regions: Regions) -> MemoryMap {
        MemoryMap {
            address_space,
            regions,
            blocks: BTreeMap::new(),
            heap_size: 0,
            physical_size: 0,
        }
    }

    /// The size of the memory that svcMapPhysicalMemory mapped.
    pub fn physical_size(&self) -> u64 {
        self.physical_size
    }

    /// The memory map part of svcMapPhysicalMemory, after the argument
    /// checks of the kernel: `size` bytes at `address`, in the alias
    /// region (else InvalidMemoryRegion). The free pages of the range
    /// become Normal memory with read and write permission, and the other
    /// pages stay as they are, as in Eden (k_page_table_base.cpp,
    /// MapPhysicalMemory). New memory of more than `available` bytes gives
    /// LimitReached. Gives the free ranges, which need new memory.
    ///
    /// The new memory joins the memory before it, unless it starts at the
    /// start of the alias region, as the DisableMergeAttribute of Eden.
    pub fn map_physical_memory(
        &mut self,
        address: u64,
        size: u64,
        available: u64,
    ) -> Result<Vec<Region>, u32> {
        let end = address + size;
        let alias = self.regions.alias;
        if !self.contains(address, end) || address < alias.start || end > alias.end() {
            return Err(RESULT_INVALID_MEMORY_REGION);
        }
        let first = self
            .blocks
            .range(..=address)
            .next_back()
            .map_or(address, |(start, _)| *start);
        let mut free = Vec::new();
        let mut next = address;
        for (&start, block) in self.blocks.range(first..end) {
            if start > next {
                free.push(Region {
                    start: next,
                    size: start - next,
                });
            }
            next = next.max(start + block.size);
        }
        if next < end {
            free.push(Region {
                start: next,
                size: end - next,
            });
        }
        let new_size: u64 = free.iter().map(|region| region.size).sum();
        if new_size > available {
            return Err(RESULT_LIMIT_REACHED);
        }
        for region in &free {
            self.blocks.insert(
                region.start,
                Block {
                    size: region.size,
                    state: MemoryState::NORMAL,
                    permission: Permission::READ_WRITE,
                    attribute: 0,
                    head: region.start == alias.start,
                },
            );
            self.change(region.start, region.end(), |_| {});
        }
        self.physical_size += new_size;
        Ok(free)
    }

    /// The memory part of svcUnmapPhysicalMemory: frees the Normal memory of
    /// the `size` bytes at `address`, and gives its parts, or the Result
    /// code of the error. The caller checked that the range does not wrap.
    /// The checks are those of Eden (svc_physical_memory.cpp and
    /// k_page_table_base.cpp, UnmapPhysicalMemory): InvalidMemoryRegion
    /// outside the address space or the alias region, then
    /// InvalidCurrentMemory for a part that is neither Normal with no
    /// attribute nor Free. A range with no Normal memory changes nothing.
    pub fn unmap_physical_memory(&mut self, address: u64, size: u64) -> Result<Vec<Region>, u32> {
        let end = address + size;
        let alias = self.regions.alias;
        if !self.contains(address, end) || address < alias.start || end > alias.end() {
            return Err(RESULT_INVALID_MEMORY_REGION);
        }
        let first = self
            .blocks
            .range(..=address)
            .next_back()
            .map_or(address, |(start, _)| *start);
        let mut normal = Vec::new();
        for (&start, block) in self.blocks.range(first..end) {
            let (part_start, part_end) = (start.max(address), (start + block.size).min(end));
            if part_start >= part_end {
                continue;
            }
            if block.state != MemoryState::NORMAL || block.attribute != 0 {
                return Err(RESULT_INVALID_CURRENT_MEMORY);
            }
            normal.push(Region {
                start: part_start,
                size: part_end - part_start,
            });
        }
        for region in &normal {
            self.unmap(region.start, region.end());
            self.physical_size -= region.size;
        }
        Ok(normal)
    }

    /// The size of the heap.
    pub fn heap_size(&self) -> u64 {
        self.heap_size
    }

    /// The heap region, where the heap starts.
    pub fn heap_region(&self) -> Region {
        self.regions.heap
    }

    /// svcSetHeapSize: makes the heap at the start of the heap region
    /// `size` bytes, or gives the Result code of the error. The caller
    /// checked that `size` is a multiple of 2 MiB. The checks are those of
    /// Eden (src/core/hle/kernel/k_page_table_base.cpp, SetHeapSize):
    ///
    /// - the heap fits in the heap region (OutOfMemory);
    /// - a larger heap takes free memory;
    /// - a smaller heap frees heap memory: Normal, with read and write
    ///   permission and no attribute.
    ///
    /// New heap memory is Normal with read and write permission. An empty
    /// heap that grows starts a mapping, and later growth joins it, as the
    /// DisableMergeAttribute of the update in Eden does.
    pub fn set_heap_size(&mut self, size: u64) -> Result<HeapChange, u32> {
        let heap = self.regions.heap;
        if size > heap.size {
            return Err(RESULT_OUT_OF_MEMORY);
        }
        let current_end = heap.start + self.heap_size;
        let new_end = heap.start + size;
        let change = if new_end > current_end {
            let free = RangeCheck {
                state_mask: u32::MAX,
                state: MemoryState::FREE.0,
                permission_mask: PERMISSION_ALL,
                permission: Permission::NONE.0,
                attribute_mask: ATTRIBUTE_ALL,
                attribute: 0,
                attribute_ignored: 0,
            };
            if !self.check_range(current_end, new_end, free) {
                return Err(RESULT_INVALID_CURRENT_MEMORY);
            }
            let head = self.heap_size == 0;
            self.blocks.insert(
                current_end,
                Block {
                    size: new_end - current_end,
                    state: MemoryState::NORMAL,
                    permission: Permission::READ_WRITE,
                    attribute: 0,
                    head,
                },
            );
            self.change(current_end, new_end, |_| {});
            HeapChange::Map {
                address: current_end,
                size: new_end - current_end,
            }
        } else if new_end < current_end {
            let heap_memory = RangeCheck {
                state_mask: u32::MAX,
                state: MemoryState::NORMAL.0,
                permission_mask: PERMISSION_ALL,
                permission: Permission::READ_WRITE.0,
                attribute_mask: ATTRIBUTE_ALL,
                attribute: 0,
                attribute_ignored: 0,
            };
            if !self.check_range(new_end, current_end, heap_memory) {
                return Err(RESULT_INVALID_CURRENT_MEMORY);
            }
            self.split_at(new_end);
            let starts: Vec<u64> = self
                .blocks
                .range(new_end..current_end)
                .map(|(start, _)| *start)
                .collect();
            for start in starts {
                self.blocks.remove(&start);
            }
            HeapChange::Unmap {
                address: new_end,
                size: current_end - new_end,
            }
        } else {
            HeapChange::None
        };
        self.heap_size = size;
        Ok(change)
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
            self.contains(address, end),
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
                head: true,
            },
        );
    }

    /// The memory info for `address`. Neighbor blocks of one mapping with
    /// the same state, permission and attribute are one range. For an
    /// address outside the address space, the info is the Inaccessible
    /// range from the end of the address space to the end of the 64-bit
    /// addresses, as in Eden (k_page_table_base.cpp, QueryInfo) and
    /// Ryujinx (KPageTableBase.cs, QueryMemory).
    pub fn query(&self, address: u64) -> MemoryInfo {
        let space = self.address_space;
        if address < space.start || address >= space.end() {
            return MemoryInfo {
                address: space.end(),
                size: space.end().wrapping_neg(),
                state: MemoryState::INACCESSIBLE,
                attribute: 0,
                permission: Permission::NONE,
            };
        }
        let before = self.blocks.range(..=address).next_back();
        let Some((&start, block)) = before.filter(|(start, block)| address < *start + block.size)
        else {
            // A free gap between two blocks.
            let gap_start = before.map_or(space.start, |(start, block)| start + block.size);
            let gap_end = self
                .blocks
                .range(address..)
                .next()
                .map_or(space.end(), |(start, _)| *start);
            return MemoryInfo {
                address: gap_start,
                size: gap_end - gap_start,
                state: MemoryState::FREE,
                attribute: 0,
                permission: Permission::NONE,
            };
        };
        let mut info = block.info(start);
        // Join the blocks after it, while they continue the same mapping.
        for (&next, next_block) in self.blocks.range(start + 1..) {
            if next != info.address + info.size
                || next_block.head
                || !same_kind(&info, &next_block.info(next))
            {
                break;
            }
            info.size += next_block.size;
        }
        // Join the blocks before it, while it is not the head of a mapping.
        let mut head = block.head;
        for (&previous, previous_block) in self.blocks.range(..start).rev() {
            if head
                || previous + previous_block.size != info.address
                || !same_kind(&info, &previous_block.info(previous))
            {
                break;
            }
            info.address = previous;
            info.size += previous_block.size;
            head = previous_block.head;
        }
        info
    }

    /// svcSetMemoryPermission: gives `size` bytes at `address` the
    /// permission `permission`, or gives the Result code of the error. The
    /// Result codes are those of the Switchbrew SVC page. The checks are in
    /// the order of Ryujinx (Syscall.cs, SetMemoryPermission) and Eden
    /// (svc_memory.cpp, SetMemoryPermission).
    pub fn set_permission(
        &mut self,
        address: u64,
        size: u64,
        permission: Permission,
    ) -> Result<(), u32> {
        let end = check_address_and_size(address, size)?;
        if ![Permission::NONE, Permission::READ, Permission::READ_WRITE].contains(&permission) {
            return Err(RESULT_INVALID_NEW_MEMORY_PERMISSION);
        }
        if !self.contains(address, end) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        // No attribute is allowed. IpcLocked and DeviceShared may differ
        // between the parts: the default ignore mask of Eden
        // (DefaultMemoryIgnoreAttr) and the mask of Ryujinx.
        let check = RangeCheck {
            state_mask: FLAG_CAN_REPROTECT,
            state: FLAG_CAN_REPROTECT,
            attribute_mask: ATTRIBUTE_ALL,
            attribute_ignored: ATTRIBUTE_IPC_LOCKED | ATTRIBUTE_DEVICE_SHARED,
            ..RangeCheck::ANY
        };
        if !self.check_range(address, end, check) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.change(address, end, |block| block.permission = permission);
        Ok(())
    }

    /// svcSetMemoryAttribute: sets the attributes in `mask` to their values
    /// in `value` for `size` bytes at `address`, or gives the Result code
    /// of the error. Uncached and PermissionLocked are the attributes that
    /// it can change, and it cannot clear PermissionLocked. The checks are
    /// those of Eden (k_page_table_base.cpp and svc_memory.cpp,
    /// SetMemoryAttribute), which follows the [17.0.0+] PermissionLocked
    /// rules.
    pub fn set_attribute(
        &mut self,
        address: u64,
        size: u64,
        mask: u32,
        value: u32,
    ) -> Result<(), u32> {
        let end = check_address_and_size(address, size)?;
        let changeable = ATTRIBUTE_UNCACHED | ATTRIBUTE_PERMISSION_LOCKED;
        if mask | value != mask || mask & !changeable != 0 {
            return Err(RESULT_INVALID_COMBINATION);
        }
        if mask & ATTRIBUTE_PERMISSION_LOCKED != value & ATTRIBUTE_PERMISSION_LOCKED {
            return Err(RESULT_INVALID_COMBINATION);
        }
        self.change_attribute(address, end, mask, value)
    }

    /// svcSetGpuMemoryAttribute ([S2]): sets GpuAccessible in `mask` to its
    /// value in `value` for `size` bytes at `address`, or gives the Result
    /// code of the error. The checks are those of Lichii (svc.cpp, svc
    /// 0x80; k_page_table_base.cpp, SetMemoryAttribute): the address and
    /// the size, a mask and a value with only GpuAccessible, then the range
    /// and its state, as for Uncached.
    pub fn set_gpu_attribute(
        &mut self,
        address: u64,
        size: u64,
        mask: u32,
        value: u32,
    ) -> Result<(), u32> {
        let end = check_address_and_size(address, size)?;
        if mask | value != mask || mask & !ATTRIBUTE_GPU_ACCESSIBLE != 0 {
            return Err(RESULT_INVALID_COMBINATION);
        }
        self.change_attribute(address, end, mask, value)
    }

    /// Sets the attributes in `mask` to their values in `value` from
    /// `address` to `end`, if the range is in the map, its state allows the
    /// change, and it has no attribute other than those that the calls set
    /// and DeviceShared (Lichii k_page_table_base.cpp, SetMemoryAttribute).
    fn change_attribute(
        &mut self,
        address: u64,
        end: u64,
        mask: u32,
        value: u32,
    ) -> Result<(), u32> {
        if !self.contains(address, end) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        let mut state = 0;
        if mask & (ATTRIBUTE_UNCACHED | ATTRIBUTE_GPU_ACCESSIBLE) != 0 {
            state |= FLAG_CAN_CHANGE_ATTRIBUTE;
        }
        if mask & ATTRIBUTE_PERMISSION_LOCKED != 0 {
            state |= FLAG_CAN_PERMISSION_LOCK;
        }
        // The attributes that the calls set, and DeviceShared, may be set
        // and may differ between the parts. No other attribute is allowed.
        let ignored = ATTRIBUTE_SET_MASK | ATTRIBUTE_DEVICE_SHARED;
        let check = RangeCheck {
            state_mask: state,
            state,
            attribute_mask: ATTRIBUTE_ALL & !ignored,
            attribute_ignored: ignored,
            ..RangeCheck::ANY
        };
        if !self.check_range(address, end, check) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.change(address, end, |block| {
            block.attribute = (block.attribute & !mask) | (mask & value);
        });
        Ok(())
    }

    /// svcMapMemory: maps the `size` bytes at `src` to `dst` in the stack
    /// region, or gives the Result code of the error. The source becomes
    /// `---` with the Locked attribute (Switchbrew SVC page: MapMemory), and
    /// the destination is Stack memory with read and write permission. The
    /// checks are those of Ryujinx (Syscall.cs and KPageTableBase.cs, Map).
    pub fn map_memory(&mut self, dst: u64, src: u64, size: u64) -> Result<(), u32> {
        let (dst_end, src_end) = self.check_map_arguments(dst, src, size)?;
        let source = RangeCheck {
            state_mask: FLAG_CAN_ALIAS,
            state: FLAG_CAN_ALIAS,
            permission_mask: PERMISSION_ALL,
            permission: Permission::READ_WRITE.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: 0,
            attribute_ignored: ATTRIBUTE_IPC_LOCKED | ATTRIBUTE_DEVICE_SHARED,
        };
        let free = RangeCheck {
            state_mask: u32::MAX,
            state: MemoryState::FREE.0,
            permission_mask: PERMISSION_ALL,
            permission: Permission::NONE.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: 0,
            attribute_ignored: ATTRIBUTE_IPC_LOCKED | ATTRIBUTE_DEVICE_SHARED,
        };
        if !self.check_range(src, src_end, source) || !self.check_range(dst, dst_end, free) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.change(src, src_end, |block| {
            block.permission = Permission::NONE;
            block.attribute |= ATTRIBUTE_LOCKED;
        });
        self.map(dst, size, MemoryState::STACK, Permission::READ_WRITE);
        Ok(())
    }

    /// svcUnmapMemory: undoes a svcMapMemory of `size` bytes from `src` to
    /// `dst`, or gives the Result code of the error. `same_pages` tells if
    /// the destination pages are the source pages; it runs after the
    /// state checks. The checks are those of Ryujinx (Syscall.cs, and
    /// KPageTableBase.cs and KPageTable.cs, Unmap and UnmapMemory).
    pub fn unmap_memory(
        &mut self,
        dst: u64,
        src: u64,
        size: u64,
        same_pages: impl FnOnce() -> bool,
    ) -> Result<(), u32> {
        let (dst_end, src_end) = self.check_map_arguments(dst, src, size)?;
        let source = RangeCheck {
            state_mask: FLAG_CAN_ALIAS,
            state: FLAG_CAN_ALIAS,
            permission_mask: PERMISSION_ALL,
            permission: Permission::NONE.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: ATTRIBUTE_LOCKED,
            attribute_ignored: ATTRIBUTE_IPC_LOCKED | ATTRIBUTE_DEVICE_SHARED,
        };
        let stack = RangeCheck {
            state_mask: u32::MAX,
            state: MemoryState::STACK.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute_ignored: ATTRIBUTE_IPC_LOCKED | ATTRIBUTE_DEVICE_SHARED,
            ..RangeCheck::ANY
        };
        if !self.check_range(src, src_end, source) || !self.check_range(dst, dst_end, stack) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        if !same_pages() {
            return Err(RESULT_INVALID_MEMORY_REGION);
        }
        self.change(src, src_end, |block| {
            block.permission = Permission::READ_WRITE;
            block.attribute &= !ATTRIBUTE_LOCKED;
        });
        self.unmap(dst, dst_end);
        Ok(())
    }

    /// svcMapSharedMemory: maps the `size` bytes at `address` as shared
    /// memory with `permission`, or gives the Result code of the error. The
    /// kernel checked the arguments. The range must be where shared memory
    /// can be, and free (Eden k_page_table_base.cpp, MapPageGroup).
    pub fn map_shared_memory(
        &mut self,
        address: u64,
        size: u64,
        permission: Permission,
    ) -> Result<(), u32> {
        let end = address
            .checked_add(size)
            .ok_or(RESULT_INVALID_CURRENT_MEMORY)?;
        let free = RangeCheck {
            state_mask: u32::MAX,
            state: MemoryState::FREE.0,
            permission_mask: PERMISSION_ALL,
            permission: Permission::NONE.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: 0,
            attribute_ignored: 0,
        };
        if !self.regions.can_contain_shared(address, end) || !self.check_range(address, end, free) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.map(address, size, MemoryState::SHARED, permission);
        Ok(())
    }

    /// svcUnmapSharedMemory: unmaps the `size` bytes of shared memory at
    /// `address`, or gives the Result code of the error. As in Eden
    /// (k_page_table_base.cpp, UnmapPageGroup), the range must be where
    /// shared memory can be, then shared memory with no attributes, then
    /// `same_pages` must tell that the pages there are those of the shared
    /// memory object. Each error is InvalidCurrentMemory.
    pub fn unmap_shared_memory(
        &mut self,
        address: u64,
        size: u64,
        same_pages: impl FnOnce() -> bool,
    ) -> Result<(), u32> {
        let end = address
            .checked_add(size)
            .ok_or(RESULT_INVALID_CURRENT_MEMORY)?;
        let shared = RangeCheck {
            state_mask: u32::MAX,
            state: MemoryState::SHARED.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: 0,
            ..RangeCheck::ANY
        };
        if !self.regions.can_contain_shared(address, end)
            || !self.check_range(address, end, shared)
            || !same_pages()
        {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.unmap(address, end);
        Ok(())
    }

    /// The memory part of svcCreateTransferMemory: locks the `size` bytes at
    /// `address` for a transfer memory, with `permission` for the process,
    /// or gives the Result code of the error. As in Eden
    /// (k_page_table_base.cpp, LockForTransferMemory and
    /// LockMemoryAndOpen): the range must be in the address space, with a
    /// state that can transfer, read and write permission and no
    /// attributes; then it gets `permission` and the Locked attribute.
    pub fn lock_for_transfer(
        &mut self,
        address: u64,
        size: u64,
        permission: Permission,
    ) -> Result<(), u32> {
        let end = address
            .checked_add(size)
            .ok_or(RESULT_INVALID_CURRENT_MEMORY)?;
        let transferable = RangeCheck {
            state_mask: FLAG_CAN_TRANSFER,
            state: FLAG_CAN_TRANSFER,
            permission_mask: PERMISSION_ALL,
            permission: Permission::READ_WRITE.0,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: 0,
            attribute_ignored: 0,
        };
        if !self.contains(address, end) || !self.check_range(address, end, transferable) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.change(address, end, |block| {
            block.permission = permission;
            block.attribute |= ATTRIBUTE_LOCKED;
        });
        Ok(())
    }

    /// Unlocks the `size` bytes at `address` of a transfer memory that
    /// closed: they get read and write permission again, without the
    /// Locked attribute (Eden, UnlockForTransferMemory). The range must have
    /// a state that can transfer and only the Locked attribute.
    pub fn unlock_for_transfer(&mut self, address: u64, size: u64) -> Result<(), u32> {
        let end = address
            .checked_add(size)
            .ok_or(RESULT_INVALID_CURRENT_MEMORY)?;
        let locked = RangeCheck {
            state_mask: FLAG_CAN_TRANSFER,
            state: FLAG_CAN_TRANSFER,
            attribute_mask: ATTRIBUTE_ALL,
            attribute: ATTRIBUTE_LOCKED,
            ..RangeCheck::ANY
        };
        if !self.contains(address, end) || !self.check_range(address, end, locked) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        self.change(address, end, |block| {
            block.permission = Permission::READ_WRITE;
            block.attribute &= !ATTRIBUTE_LOCKED;
        });
        Ok(())
    }

    /// Makes `address..end` free.
    fn unmap(&mut self, address: u64, end: u64) {
        self.split_at(address);
        self.split_at(end);
        let starts: Vec<u64> = self
            .blocks
            .range(address..end)
            .map(|(start, _)| *start)
            .collect();
        for start in starts {
            self.blocks.remove(&start);
        }
    }

    /// The argument checks of svcMapMemory and svcUnmapMemory, in the order
    /// of Ryujinx (Syscall.cs): aligned addresses, an aligned size that is
    /// not zero, ranges that do not wrap, a source in the address space,
    /// and a destination in the stack region and outside the heap and
    /// alias regions. Gives the ends of the ranges.
    fn check_map_arguments(&self, dst: u64, src: u64, size: u64) -> Result<(u64, u64), u32> {
        if !(dst | src).is_multiple_of(GRANULE) {
            return Err(RESULT_INVALID_ADDRESS);
        }
        if !size.is_multiple_of(GRANULE) || size == 0 {
            return Err(RESULT_INVALID_SIZE);
        }
        let (Some(dst_end), Some(src_end)) = (dst.checked_add(size), src.checked_add(size)) else {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        };
        if !self.contains(src, src_end) {
            return Err(RESULT_INVALID_CURRENT_MEMORY);
        }
        let Regions {
            alias, heap, stack, ..
        } = self.regions;
        let overlaps = |region: Region| dst < region.end() && region.start < dst_end;
        if dst < stack.start || dst_end > stack.end() || overlaps(heap) || overlaps(alias) {
            return Err(RESULT_INVALID_MEMORY_REGION);
        }
        Ok((dst_end, src_end))
    }

    /// True if `address..end` is in the address space.
    fn contains(&self, address: u64, end: u64) -> bool {
        address >= self.address_space.start && end <= self.address_space.end() && address < end
    }

    /// True if `address..end` has one state and one permission, and:
    /// - the state, masked with `check.state_mask`, is `check.state`;
    /// - the permission, masked with `check.permission_mask`, is
    ///   `check.permission`;
    /// - in each part, the attributes masked with `check.attribute_mask`
    ///   are `check.attribute`;
    /// - the parts have the same attributes, other than those in
    ///   `check.attribute_ignored`.
    ///
    /// These are the checks of Ryujinx CheckRange (KPageTableBase.cs). Free
    /// memory is a state with no flags.
    fn check_range(&self, address: u64, end: u64, check: RangeCheck) -> bool {
        let parts = self.parts(address, end);
        let first = parts[0];
        let same = |part: &MemoryInfo| {
            part.state == first.state
                && part.permission == first.permission
                && part.attribute & check.attribute_mask == check.attribute
                && part.attribute | check.attribute_ignored
                    == first.attribute | check.attribute_ignored
        };
        first.state.0 & check.state_mask == check.state
            && first.permission.0 & check.permission_mask == check.permission
            && parts.iter().all(same)
    }

    /// The blocks and free gaps that overlap `address..end`, in address
    /// order. `address..end` must be in the address space.
    fn parts(&self, address: u64, end: u64) -> Vec<MemoryInfo> {
        let mut parts = Vec::new();
        let mut next = address;
        while next < end {
            let info = self.query(next);
            parts.push(info);
            next = info.address + info.size;
        }
        parts
    }

    /// Calls `change` for each block in `address..end`, after it splits the
    /// blocks at `address` and `end`. Then it joins the neighbor blocks of
    /// one mapping that look the same again, so the number of blocks does
    /// not grow with each change.
    fn change(&mut self, address: u64, end: u64, change: impl Fn(&mut Block)) {
        self.split_at(address);
        self.split_at(end);
        for (_, block) in self.blocks.range_mut(address..end) {
            change(block);
        }
        let first = self
            .blocks
            .range(..address)
            .next_back()
            .map_or(address, |(start, _)| *start);
        let starts: Vec<u64> = self
            .blocks
            .range(first..=end)
            .map(|(start, _)| *start)
            .collect();
        for &next in starts.iter().skip(1) {
            let block = self.blocks[&next];
            // The block before `next` now, after the joins so far.
            let (&start, before) = self
                .blocks
                .range_mut(..next)
                .next_back()
                .expect("a block comes before `next`");
            if start + before.size == next
                && !block.head
                && same_kind(&before.info(start), &block.info(next))
            {
                before.size += block.size;
                self.blocks.remove(&next);
            }
        }
    }

    /// Splits the block that holds `address` in two at `address`, if
    /// `address` is inside it. The second part is not the head of a
    /// mapping.
    fn split_at(&mut self, address: u64) {
        let Some((&start, block)) = self.blocks.range_mut(..address).next_back() else {
            return;
        };
        if start + block.size <= address {
            return;
        }
        let second = Block {
            size: start + block.size - address,
            head: false,
            ..*block
        };
        block.size = address - start;
        self.blocks.insert(address, second);
    }

    #[cfg(test)]
    fn block_count(&self) -> usize {
        self.blocks.len()
    }
}

/// The checks of the address and the size that svcSetMemoryPermission and
/// svcSetMemoryAttribute make first, with their Result codes: an aligned
/// address, an aligned size that is not zero, and a range that does not
/// wrap. Gives the end of the range.
fn check_address_and_size(address: u64, size: u64) -> Result<u64, u32> {
    if !address.is_multiple_of(GRANULE) {
        return Err(RESULT_INVALID_ADDRESS);
    }
    if !size.is_multiple_of(GRANULE) || size == 0 {
        return Err(RESULT_INVALID_SIZE);
    }
    address
        .checked_add(size)
        .ok_or(RESULT_INVALID_CURRENT_MEMORY)
}

/// What `MemoryMap::check_range` checks.
#[derive(Clone, Copy)]
struct RangeCheck {
    state_mask: u32,
    state: u32,
    permission_mask: u32,
    permission: u32,
    attribute_mask: u32,
    attribute: u32,
    /// Attributes that may differ between the parts.
    attribute_ignored: u32,
}

impl RangeCheck {
    /// A check that each range passes, if it has one state and one
    /// permission.
    const ANY: RangeCheck = RangeCheck {
        state_mask: 0,
        state: 0,
        permission_mask: 0,
        permission: 0,
        attribute_mask: 0,
        attribute: 0,
        attribute_ignored: 0,
    };
}

/// The bits of a user memory permission: read, write and execute.
const PERMISSION_ALL: u32 = 0b111;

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

    /// The stack region holds the stack mappings of `map()`.
    /// The ASLR region ends 16 MiB before the address space.
    const REGIONS: Regions = Regions {
        aslr: Region {
            start: 0x1000_0000,
            size: 0xf00_0000,
        },
        alias: Region {
            start: 0x1c00_0000,
            size: 0x100_0000,
        },
        heap: Region {
            start: 0x1d00_0000,
            size: 0x100_0000,
        },
        stack: Region {
            start: 0x1800_0000,
            size: 0x100_0000,
        },
    };

    /// Code r-x and r--, CodeData rw-, then two stack mappings, one after
    /// the other.
    fn map() -> MemoryMap {
        let mut map = MemoryMap::new(SPACE, REGIONS);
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

    fn range(map: &MemoryMap, address: u64) -> (u64, u64) {
        let info = map.query(address);
        (info.address, info.size)
    }

    #[test]
    fn query_gives_the_block_that_holds_the_address() {
        let map = map();
        assert_eq!(
            map.query(0x1000_2abc),
            MemoryInfo {
                address: 0x1000_2000,
                size: 0x1000,
                state: MemoryState::CODE,
                attribute: 0,
                permission: Permission::READ,
            }
        );
    }

    #[test]
    fn query_gives_the_free_range_between_blocks() {
        let map = map();
        let info = map.query(0x1200_0000);
        assert_eq!(
            (info.address, info.size),
            (0x1000_6000, 0x0800_0000 - 0x6000)
        );
        assert_eq!(
            (info.state, info.permission),
            (MemoryState::FREE, Permission::NONE)
        );
        assert_eq!(
            range(&map, 0x1fff_ffff),
            (0x1800_2000, 0x0800_0000 - 0x2000)
        );
    }

    /// Horizon does not join two mappings, even if they look the same.
    #[test]
    fn query_does_not_join_two_mappings() {
        let map = map();
        assert_eq!(range(&map, 0x1800_0800), (0x1800_0000, 0x1000));
        assert_eq!(range(&map, 0x1800_1800), (0x1800_1000, 0x1000));
    }

    /// Eden QueryInfo and Ryujinx QueryMemory give this range for an
    /// address outside the address space.
    #[test]
    fn query_outside_the_address_space_gives_the_inaccessible_rest() {
        let map = map();
        for address in [0x0fff_ffff, 0x2000_0000, u64::MAX] {
            let info = map.query(address);
            assert_eq!(info.address, 0x2000_0000, "{address:#x}");
            assert_eq!(info.size, 0u64.wrapping_sub(0x2000_0000));
            assert_eq!(info.state.memory_type(), 0x10);
            assert_eq!(info.permission, Permission::NONE);
        }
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
        // MemoryType 5 (Normal, the heap): bits [7:0] of 0x077ebd05.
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
    fn set_permission_changes_part_of_a_block_and_joins_it_again() {
        let mut map = map();
        map.set_permission(0x1000_4000, 0x1000, Permission::READ)
            .unwrap();
        let ranges: Vec<_> = [0x1000_3000, 0x1000_4000, 0x1000_5000]
            .into_iter()
            .map(|address| {
                let info = map.query(address);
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
        assert_eq!(map.block_count(), 7);
        // Back to read and write: the three parts are one block again.
        map.set_permission(0x1000_4000, 0x1000, Permission::READ_WRITE)
            .unwrap();
        assert_eq!(range(&map, 0x1000_4000), (0x1000_3000, 0x3000));
        assert_eq!(map.block_count(), 5);
    }

    #[test]
    fn many_changes_do_not_add_blocks() {
        let mut map = map();
        for _ in 0..100 {
            for page in [0x1000_3000, 0x1000_5000] {
                map.set_permission(page, 0x1000, Permission::READ).unwrap();
                map.set_permission(page, 0x1000, Permission::READ_WRITE)
                    .unwrap();
            }
        }
        assert_eq!(map.block_count(), 5);
    }

    /// The Result codes are those of the Switchbrew SVC page.
    #[test]
    fn set_permission_errors() {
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
        assert_eq!(range(&map, 0x1000_3000), (0x1000_3000, 0x3000));
    }

    /// The order of Ryujinx and Eden: the address, the size, a wrap, the
    /// permission, then the address space.
    #[test]
    fn set_permission_checks_in_order() {
        let mut map = map();
        assert_eq!(
            map.set_permission(0x1000_3001, 0, Permission(7)),
            Err(0xcc01)
        );
        assert_eq!(
            map.set_permission(0x1000_3000, 0, Permission(7)),
            Err(0xca01)
        );
        assert_eq!(
            map.set_permission(u64::MAX - 0xfff, 0x2000, Permission(7)),
            Err(0xd401)
        );
        assert_eq!(
            map.set_permission(0x2000_0000, 0x1000, Permission(7)),
            Err(0xd801)
        );
    }

    #[test]
    fn set_permission_needs_one_state_and_permission_in_the_range() {
        let mut map = map();
        map.set_permission(0x1000_3000, 0x1000, Permission::READ)
            .unwrap();
        let rw = Permission::READ_WRITE;
        assert_eq!(map.set_permission(0x1000_3000, 0x2000, rw), Err(0xd401));
        map.set_permission(0x1000_4000, 0x2000, Permission::READ)
            .unwrap();
        // CodeData next to a Normal block with the same permission: two
        // states.
        let mut two_states = MemoryMap::new(SPACE, REGIONS);
        two_states.map(0x1000_0000, 0x1000, MemoryState::CODE_DATA, rw);
        two_states.map(0x1000_1000, 0x1000, MemoryState::NORMAL, rw);
        assert_eq!(
            two_states.set_permission(0x1000_0000, 0x2000, Permission::READ),
            Err(0xd401)
        );
    }

    #[test]
    fn set_permission_refuses_each_attribute() {
        for attribute in [
            ATTRIBUTE_LOCKED,
            ATTRIBUTE_IPC_LOCKED,
            ATTRIBUTE_DEVICE_SHARED,
            ATTRIBUTE_UNCACHED,
            ATTRIBUTE_PERMISSION_LOCKED,
        ] {
            let mut map = map();
            let block = map.blocks.get_mut(&0x1000_3000).unwrap();
            block.attribute = attribute;
            assert_eq!(
                map.set_permission(0x1000_3000, 0x1000, Permission::READ),
                Err(0xd401),
                "{attribute:#x}"
            );
        }
    }

    #[test]
    fn check_range_compares_the_attributes_that_it_does_not_ignore() {
        let mut map = map();
        map.blocks.get_mut(&0x1000_3000).unwrap().size = 0x1000;
        let mut second = *map.blocks.get(&0x1000_3000).unwrap();
        second.size = 0x2000;
        second.attribute = ATTRIBUTE_UNCACHED;
        second.head = false;
        map.blocks.insert(0x1000_4000, second);
        let check = |ignored| RangeCheck {
            attribute_ignored: ignored,
            ..RangeCheck::ANY
        };
        assert!(!map.check_range(0x1000_3000, 0x1000_6000, check(0)));
        assert!(map.check_range(0x1000_3000, 0x1000_6000, check(ATTRIBUTE_UNCACHED)));
    }

    #[test]
    fn permission_locked_memory_keeps_its_permission() {
        let mut map = map();
        let locked = ATTRIBUTE_PERMISSION_LOCKED;
        map.set_attribute(0x1000_3000, 0x1000, locked, locked)
            .unwrap();
        let info = map.query(0x1000_3000);
        assert_eq!((info.size, info.attribute), (0x1000, 0x10));
        assert_eq!(
            map.set_permission(0x1000_3000, 0x1000, Permission::READ),
            Err(0xd401)
        );
        // The rest of the data has no attribute.
        map.set_permission(0x1000_4000, 0x1000, Permission::READ)
            .unwrap();
    }

    #[test]
    fn set_attribute_errors() {
        let mut map = map();
        let locked = ATTRIBUTE_PERMISSION_LOCKED;
        assert_eq!(
            map.set_attribute(0x1000_3001, 0x1000, locked, locked),
            Err(0xcc01)
        );
        assert_eq!(
            map.set_attribute(0x1000_3000, 0, locked, locked),
            Err(0xca01)
        );
        // A value bit that is not in the mask, an attribute that cannot
        // change, and a clear of PermissionLocked.
        assert_eq!(
            map.set_attribute(0x1000_3000, 0x1000, 0, locked),
            Err(0xe801)
        );
        assert_eq!(map.set_attribute(0x1000_3000, 0x1000, 1, 1), Err(0xe801));
        assert_eq!(
            map.set_attribute(0x1000_3000, 0x1000, locked, 0),
            Err(0xe801)
        );
        assert_eq!(
            map.set_attribute(0x0fff_f000, 0x1000, locked, locked),
            Err(0xd401)
        );
        // Code has no FlagCanPermissionLock, and the heap no flag for it.
        assert_eq!(
            map.set_attribute(0x1000_0000, 0x1000, locked, locked),
            Err(0xd401)
        );
        let mut heap = MemoryMap::new(SPACE, REGIONS);
        heap.map(
            0x1000_0000,
            0x1000,
            MemoryState::NORMAL,
            Permission::READ_WRITE,
        );
        assert_eq!(
            heap.set_attribute(0x1000_0000, 0x1000, locked, locked),
            Err(0xd401)
        );
    }

    /// The order of Eden: the address, the size, a wrap, the combination,
    /// then the address space.
    #[test]
    fn set_attribute_checks_in_order() {
        let mut map = map();
        assert_eq!(
            map.set_attribute(u64::MAX - 0xfff, 0x2000, 0, 1),
            Err(0xd401)
        );
        assert_eq!(map.set_attribute(0x2000_0000, 0x1000, 0, 1), Err(0xe801));
    }

    #[test]
    fn set_attribute_sets_and_clears_uncached() {
        let mut heap = MemoryMap::new(SPACE, REGIONS);
        heap.map(
            0x1000_0000,
            0x2000,
            MemoryState::NORMAL,
            Permission::READ_WRITE,
        );
        let uncached = ATTRIBUTE_UNCACHED;
        heap.set_attribute(0x1000_0000, 0x1000, uncached, uncached)
            .unwrap();
        assert_eq!(heap.query(0x1000_0000).attribute, 0x8);
        heap.set_attribute(0x1000_0000, 0x1000, uncached, 0)
            .unwrap();
        assert_eq!(heap.query(0x1000_0000).attribute, 0);
        assert_eq!(range(&heap, 0x1000_0000), (0x1000_0000, 0x2000));
    }

    /// GpuAccessible sets and clears on memory that can change its
    /// attributes, and only it.
    #[test]
    fn set_gpu_attribute_sets_and_clears_gpu_accessible() {
        let mut heap = MemoryMap::new(SPACE, REGIONS);
        heap.map(
            0x1000_0000,
            0x2000,
            MemoryState::NORMAL,
            Permission::READ_WRITE,
        );
        let gpu = ATTRIBUTE_GPU_ACCESSIBLE;
        heap.set_gpu_attribute(0x1000_0000, 0x1000, gpu, gpu)
            .unwrap();
        assert_eq!(heap.query(0x1000_0000).attribute, 0x20);
        // svcSetMemoryAttribute ignores GpuAccessible in the range.
        heap.set_attribute(0x1000_0000, 0x2000, ATTRIBUTE_UNCACHED, 0)
            .unwrap();
        heap.set_gpu_attribute(0x1000_0000, 0x1000, gpu, 0).unwrap();
        assert_eq!(heap.query(0x1000_0000).attribute, 0);
        assert_eq!(
            heap.set_gpu_attribute(0x1000_0000, 0x1000, ATTRIBUTE_UNCACHED, 0),
            Err(RESULT_INVALID_COMBINATION)
        );
        assert_eq!(
            heap.set_gpu_attribute(0x1000_0000, 0x1000, 0, gpu),
            Err(RESULT_INVALID_COMBINATION)
        );
        assert_eq!(
            heap.set_gpu_attribute(0x1000_0001, 0x1000, gpu, gpu),
            Err(RESULT_INVALID_ADDRESS)
        );
        assert_eq!(
            heap.set_gpu_attribute(0x1000_2000, 0x1000, gpu, gpu),
            Err(RESULT_INVALID_CURRENT_MEMORY)
        );
    }

    /// Eden ignores PermissionLocked when it compares the parts, so a lock
    /// can cover memory that is half locked.
    #[test]
    fn set_attribute_locks_memory_that_is_half_locked() {
        let mut map = map();
        let locked = ATTRIBUTE_PERMISSION_LOCKED;
        map.set_attribute(0x1000_3000, 0x1000, locked, locked)
            .unwrap();
        map.set_attribute(0x1000_3000, 0x2000, locked, locked)
            .unwrap();
        assert_eq!(range(&map, 0x1000_3000), (0x1000_3000, 0x2000));
        assert_eq!(map.query(0x1000_3000).attribute, 0x10);
    }

    /// A map with heap pages to map into the stack region.
    fn heap_map() -> MemoryMap {
        let mut map = map();
        let heap = REGIONS.heap.start;
        map.map(heap, 0x4000, MemoryState::NORMAL, Permission::READ_WRITE);
        map
    }

    /// Shared memory can be in the ASLR region outside the heap and alias
    /// regions, where the pages are free. Unmapped, the pages are free
    /// again.
    #[test]
    fn shared_memory_maps_into_free_pages_where_it_can_be() {
        let mut map = map();
        let address = 0x1100_0000;
        map.map_shared_memory(address, 0x3000, Permission::READ)
            .unwrap();
        let info = map.query(address + 0x1000);
        assert_eq!((info.address, info.size), (address, 0x3000));
        assert_eq!(info.state, MemoryState::SHARED);
        assert_eq!(info.state.memory_type(), 6);
        assert_eq!(info.permission, Permission::READ);
        // Mapped pages, the heap and alias regions, and the end of the ASLR
        // region.
        let error = Err(0xd401);
        let map_at = |map: &mut MemoryMap, address: u64| {
            map.map_shared_memory(address, 0x2000, Permission::READ)
        };
        assert_eq!(map_at(&mut map, address + 0x2000), error);
        assert_eq!(map_at(&mut map, 0x1000_0000), error);
        assert_eq!(map_at(&mut map, REGIONS.heap.start - 0x1000), error);
        assert_eq!(map_at(&mut map, REGIONS.alias.end() - 0x1000), error);
        assert_eq!(map_at(&mut map, REGIONS.aslr.end() - 0x1000), error);
        map.unmap_shared_memory(address, 0x3000, /* same_pages= */ || true)
            .unwrap();
        assert_eq!(map.query(address).state, MemoryState::FREE);
    }

    #[test]
    fn shared_memory_can_be_in_the_aslr_region_outside_heap_and_alias() {
        let regions = REGIONS;
        let can = |address: u64, size: u64| regions.can_contain_shared(address, address + size);
        assert!(can(regions.aslr.start, 0x1000));
        assert!(can(regions.aslr.end() - 0x1000, 0x1000));
        assert!(!can(regions.aslr.start - 0x1000, 0x2000));
        assert!(!can(regions.aslr.end() - 0x1000, 0x2000));
        assert!(!can(regions.heap.start, 0x1000));
        assert!(!can(regions.alias.end() - 0x1000, 0x1000));
        // The stack region is in the ASLR region.
        assert!(can(regions.stack.start, 0x1000));
        // The kernel code page of a process is below its ASLR region.
        let process = Regions::PROCESS;
        assert!(!process.can_contain_shared(
            crate::layout::KERNEL_CODE,
            crate::layout::KERNEL_CODE + 0x1000
        ));
    }

    /// Each error of an unmap is InvalidCurrentMemory, in the order of
    /// Eden: the region, the state, then the pages.
    #[test]
    fn unmap_shared_memory_errors() {
        let mut map = map();
        let address = 0x1100_0000;
        let error = Err(0xd401);
        // Free pages, code pages, and pages past the ASLR region: the pages
        // are not checked.
        let unexpected = || -> bool { panic!("the pages are checked") };
        assert_eq!(map.unmap_shared_memory(address, 0x1000, unexpected), error);
        assert_eq!(
            map.unmap_shared_memory(0x1000_0000, 0x1000, unexpected),
            error
        );
        let past = REGIONS.aslr.end();
        assert_eq!(map.unmap_shared_memory(past, 0x1000, unexpected), error);
        map.map_shared_memory(address, 0x2000, Permission::READ)
            .unwrap();
        // More pages than the shared memory.
        assert_eq!(map.unmap_shared_memory(address, 0x3000, unexpected), error);
        // Pages of other memory.
        assert_eq!(
            map.unmap_shared_memory(address, 0x2000, /* same_pages= */ || false),
            error
        );
        // With an attribute.
        map.change(address, address + 0x1000, |block| {
            block.attribute = ATTRIBUTE_LOCKED;
        });
        assert_eq!(map.unmap_shared_memory(address, 0x2000, unexpected), error);
        assert_eq!(map.query(address).state, MemoryState::SHARED);
    }

    /// Transfer memory locks heap pages with the new permission, and the
    /// unlock gives read and write back.
    #[test]
    fn transfer_memory_locks_and_unlocks_heap_pages() {
        let mut map = heap_map();
        let heap = REGIONS.heap.start;
        map.lock_for_transfer(heap, 0x2000, Permission::NONE)
            .unwrap();
        let info = map.query(heap);
        assert_eq!((info.address, info.size), (heap, 0x2000));
        assert_eq!(
            (info.permission, info.attribute),
            (Permission::NONE, ATTRIBUTE_LOCKED)
        );
        assert_eq!(info.state, MemoryState::NORMAL);
        // Locked pages, code pages and free pages cannot be locked again.
        let error = Err(0xd401);
        assert_eq!(map.lock_for_transfer(heap, 0x1000, Permission::READ), error);
        assert_eq!(
            map.lock_for_transfer(0x1000_0000, 0x1000, Permission::READ),
            error
        );
        assert_eq!(
            map.lock_for_transfer(heap + 0x4000, 0x1000, Permission::READ),
            error
        );
        map.unlock_for_transfer(heap, 0x2000).unwrap();
        assert_eq!(range(&map, heap), (heap, 0x4000));
        assert_eq!(map.query(heap).permission, Permission::READ_WRITE);
        assert_eq!(map.unlock_for_transfer(heap, 0x2000), error);
    }

    #[test]
    fn map_memory_locks_the_source_and_maps_stack_memory() {
        let mut map = heap_map();
        let (heap, stack) = (REGIONS.heap.start, REGIONS.stack.start + 0x10_0000);
        map.map_memory(stack, heap, 0x2000).unwrap();
        let source = map.query(heap);
        assert_eq!((source.address, source.size), (heap, 0x2000));
        assert_eq!((source.permission, source.attribute), (Permission::NONE, 1));
        let destination = map.query(stack);
        assert_eq!((destination.address, destination.size), (stack, 0x2000));
        assert_eq!(destination.state, MemoryState::STACK);
        assert_eq!(destination.permission, Permission::READ_WRITE);
        // Back.
        map.unmap_memory(stack, heap, 0x2000, /* same_pages= */ || true)
            .unwrap();
        assert_eq!(range(&map, heap), (heap, 0x4000));
        assert_eq!(map.query(heap).attribute, 0);
        assert_eq!(map.query(stack).state, MemoryState::FREE);
    }

    /// The checks of Ryujinx, with its Result codes.
    #[test]
    fn map_memory_errors() {
        let mut map = heap_map();
        let heap = REGIONS.heap.start;
        let stack = REGIONS.stack.start + 0x10_0000;
        assert_eq!(map.map_memory(stack + 1, heap, 0x1000), Err(0xcc01));
        assert_eq!(map.map_memory(stack, heap, 0), Err(0xca01));
        assert_eq!(map.map_memory(stack, u64::MAX - 0xfff, 0x2000), Err(0xd401));
        assert_eq!(map.map_memory(stack, 0x0fff_f000, 0x1000), Err(0xd401));
        // The destination is not all in the stack region, or is in the
        // heap or alias region.
        let stack_end = REGIONS.stack.end();
        assert_eq!(
            map.map_memory(stack_end - 0x1000, heap, 0x2000),
            Err(0xdc01)
        );
        assert_eq!(map.map_memory(heap + 0x8000, heap, 0x1000), Err(0xdc01));
        assert_eq!(
            map.map_memory(REGIONS.alias.start, heap, 0x1000),
            Err(0xdc01)
        );
        // Code cannot be mapped (no FlagCanAlias), and the destination must
        // be free: the stack mappings of `map()` are there.
        assert_eq!(map.map_memory(stack, 0x1000_0000, 0x1000), Err(0xd401));
        assert_eq!(
            map.map_memory(REGIONS.stack.start, heap, 0x1000),
            Err(0xd401)
        );
        // The source must be read and write.
        map.map_memory(stack, heap, 0x1000).unwrap();
        assert_eq!(map.map_memory(stack + 0x1000, heap, 0x1000), Err(0xd401));
    }

    #[test]
    fn unmap_memory_errors() {
        let mut map = heap_map();
        let heap = REGIONS.heap.start;
        let stack = REGIONS.stack.start + 0x10_0000;
        // Nothing is mapped yet.
        assert_eq!(
            map.unmap_memory(stack, heap, 0x1000, /* same_pages= */ || true),
            Err(0xd401)
        );
        map.map_memory(stack, heap, 0x1000).unwrap();
        // Other pages: InvalidMemRange, and nothing changes.
        assert_eq!(
            map.unmap_memory(stack, heap, 0x1000, /* same_pages= */ || false),
            Err(0xdc01)
        );
        assert_eq!(map.query(stack).state, MemoryState::STACK);
        assert_eq!(map.query(heap).attribute, 1);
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

    /// A heap of `size` bytes in a map with the test regions.
    fn heap_of_size(size: u64) -> MemoryMap {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        map.set_heap_size(size).unwrap();
        map
    }

    #[test]
    fn a_heap_grows_into_one_range_of_normal_memory() {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        assert_eq!(
            map.set_heap_size(0x20_0000),
            Ok(HeapChange::Map {
                address: 0x1d00_0000,
                size: 0x20_0000
            })
        );
        assert_eq!(
            map.set_heap_size(0x60_0000),
            Ok(HeapChange::Map {
                address: 0x1d20_0000,
                size: 0x40_0000
            })
        );
        assert_eq!(map.heap_size(), 0x60_0000);
        let info = map.query(0x1d50_0000);
        assert_eq!((info.address, info.size), (0x1d00_0000, 0x60_0000));
        assert_eq!(info.state, MemoryState::NORMAL);
        assert_eq!(info.permission, Permission::READ_WRITE);
        assert_eq!(map.block_count(), 1);
        assert_eq!(map.set_heap_size(0x60_0000), Ok(HeapChange::None));
    }

    #[test]
    fn a_heap_shrinks_and_frees_its_end() {
        let mut map = heap_of_size(0x60_0000);
        assert_eq!(
            map.set_heap_size(0x20_0000),
            Ok(HeapChange::Unmap {
                address: 0x1d20_0000,
                size: 0x40_0000
            })
        );
        assert_eq!(range(&map, 0x1d00_0000), (0x1d00_0000, 0x20_0000));
        assert_eq!(map.query(0x1d20_0000).state, MemoryState::FREE);
        assert_eq!(
            map.set_heap_size(0),
            Ok(HeapChange::Unmap {
                address: 0x1d00_0000,
                size: 0x20_0000
            })
        );
        assert_eq!(map.block_count(), 0);
    }

    /// OutOfMemory for a heap larger than the heap region, and
    /// InvalidCurrentMemory for a larger heap over a mapping, or a smaller
    /// heap that frees memory that is not plain heap memory.
    #[test]
    fn set_heap_size_errors() {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        assert_eq!(map.set_heap_size(0x120_0000), Err(0xd001));
        map.map(
            0x1d40_0000,
            0x1000,
            MemoryState::STACK,
            Permission::READ_WRITE,
        );
        assert_eq!(map.set_heap_size(0x60_0000), Err(0xd401));
        assert_eq!(map.heap_size(), 0);
        let mut map = heap_of_size(0x40_0000);
        let locked = ATTRIBUTE_LOCKED;
        map.change(0x1d30_0000, 0x1d30_1000, |block| block.attribute = locked);
        assert_eq!(map.set_heap_size(0x20_0000), Err(0xd401));
        let mut map = heap_of_size(0x40_0000);
        map.set_permission(0x1d30_0000, 0x1000, Permission::READ)
            .unwrap();
        assert_eq!(map.set_heap_size(0x20_0000), Err(0xd401));
        assert_eq!(map.heap_size(), 0x40_0000);
    }

    /// The free pages become Normal read-write memory, and the mapped
    /// pages stay. The new memory joins the physical memory before it.
    #[test]
    fn map_physical_memory_maps_the_free_pages() {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        let alias = REGIONS.alias.start;
        let first = map.map_physical_memory(alias, 0x1000, u64::MAX).unwrap();
        assert_eq!(
            first,
            [Region {
                start: alias,
                size: 0x1000
            }]
        );
        map.map(alias + 0x2000, 0x1000, MemoryState::STACK, Permission::READ);
        let free = map.map_physical_memory(alias, 0x4000, u64::MAX).unwrap();
        let region = |offset, size| Region {
            start: alias + offset,
            size,
        };
        assert_eq!(free, [region(0x1000, 0x1000), region(0x3000, 0x1000)]);
        assert_eq!(map.physical_size(), 0x3000);
        let normal = map.query(alias);
        assert_eq!(
            (normal.size, normal.state, normal.permission),
            (0x2000, MemoryState::NORMAL, Permission::READ_WRITE)
        );
        assert_eq!(map.query(alias + 0x2000).state, MemoryState::STACK);
        assert_eq!(map.query(alias + 0x3000).size, 0x1000);
        // A range that is all mapped needs no new memory.
        assert_eq!(map.map_physical_memory(alias, 0x4000, 0), Ok(vec![]));
    }

    /// Unmapping frees the Normal parts and skips the free ones; other
    /// memory and ranges outside the alias region give errors.
    #[test]
    fn unmap_physical_memory_frees_the_normal_pages() {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        let alias = REGIONS.alias.start;
        map.map_physical_memory(alias, 0x2000, u64::MAX).unwrap();
        map.map_physical_memory(alias + 0x3000, 0x1000, u64::MAX)
            .unwrap();
        let region = |offset, size| Region {
            start: alias + offset,
            size,
        };
        let freed = map.unmap_physical_memory(alias + 0x1000, 0x3000).unwrap();
        assert_eq!(freed, [region(0x1000, 0x1000), region(0x3000, 0x1000)]);
        assert_eq!(map.physical_size(), 0x1000);
        assert_eq!(map.query(alias + 0x1000).state, MemoryState::FREE);
        assert_eq!(map.query(alias).size, 0x1000);
        assert_eq!(
            map.unmap_physical_memory(alias + 0x1000, 0x3000),
            Ok(vec![])
        );
        map.map(alias + 0x2000, 0x1000, MemoryState::STACK, Permission::READ);
        assert_eq!(map.unmap_physical_memory(alias, 0x3000), Err(0xd401));
        assert_eq!(map.physical_size(), 0x1000);
        assert_eq!(
            map.unmap_physical_memory(REGIONS.heap.start, 0x1000),
            Err(0xdc01)
        );
    }

    /// InvalidMemoryRegion for a range outside the alias region, and
    /// LimitReached for more new memory than is available.
    #[test]
    fn map_physical_memory_errors() {
        let mut map = MemoryMap::new(SPACE, REGIONS);
        let alias = REGIONS.alias;
        for (address, size) in [
            (alias.start - 0x1000, 0x2000),
            (alias.end() - 0x1000, 0x2000),
            (REGIONS.heap.start, 0x1000),
        ] {
            assert_eq!(
                map.map_physical_memory(address, size, u64::MAX),
                Err(0xdc01)
            );
        }
        assert_eq!(
            map.map_physical_memory(alias.start, 0x2000, 0x1000),
            Err(0x10801)
        );
        assert_eq!(map.physical_size(), 0);
        assert_eq!(map.block_count(), 0);
    }
}
