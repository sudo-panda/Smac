// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A process in the VM: the guest memory of an image, its stage 1 page
//! tables, and the setup of the vCPU of each core.

use std::ops::Range;
use std::sync::{Mutex, MutexGuard};

use crate::context::ThreadContext;
use crate::hv::{Error, GuestMemory, PAGE_SIZE, Permissions, Reg, SysReg, Vcpu, Vm};
use crate::kernel::{RESULT_SUCCESS, UserMemory};
use crate::layout::{ADDRESS_SPACE, KERNEL_CODE};
use crate::loader::{Entry, Image, Mapping};
use crate::memory_map::{HeapChange, MemoryInfo, MemoryMap, MemoryState, Permission, Regions};
use crate::mmu::{self, Access, GRANULE, PageTables};
use crate::shared_memory::SharedMemoryId;
use crate::{boot, vectors};

/// The IPA of the first guest memory block. Each mapping gets its own
/// block at the next free IPA, and the page tables come after the last
/// block. The heap window comes after the page tables, then the physical
/// memory window, then the shared memory window.
const IPA_START: u64 = 0x4000_0000;

/// The offset of the boot stub in the kernel code page, after the vector
/// table.
const BOOT_OFFSET: u64 = vectors::TABLE_SIZE as u64;

/// The offset of the TLB flush stub in the kernel code page, after the
/// boot stub.
const TLB_FLUSH_OFFSET: u64 = BOOT_OFFSET + 0x10;

/// The EL1 address of the TLB flush stub: `tlbi vmalle1is`, `dsb ish`,
/// `isb`, `eret`. After an SVC that changes the stage 1 tables, the kernel
/// returns to EL0 here instead of at the `eret` of the vector, so that the
/// TLB holds no old entries. A core also enters each thread here
/// (`Kernel::enter_next`). Clang assembled the same words.
pub const TLB_FLUSH_RETURN: u64 = KERNEL_CODE + TLB_FLUSH_OFFSET;

const TLB_FLUSH_WORDS: [u32; 4] = [0xd508_831f, 0xd503_3b9f, 0xd503_3fdf, 0xd69f_03e0];

/// The addresses of the TLB flush code that enters a thread. ELR_EL1 and
/// SPSR_EL1 hold the state of the thread there.
pub const TLB_FLUSH_CODE: Range<u64> = TLB_FLUSH_RETURN..TLB_FLUSH_RETURN + 16;

/// The address of the `eret` of the vector entry for a synchronous
/// exception from EL0, where the vCPU continues after the host handled the
/// exception. ELR_EL1 and SPSR_EL1 hold the state of the thread there.
pub const EXCEPTION_RETURN: u64 =
    KERNEL_CODE + vectors::LOWER_EL_AARCH64_SYNCHRONOUS as u64 * vectors::ENTRY_SIZE + 4;

/// The size of the guest memory for the page tables: room for 16384
/// tables, which map 32 GiB of 4 KiB pages. A full 8 GiB heap needs 16 MiB
/// of tables. New mappings, for example of svcMapMemory, can add tables.
/// The memory is read-only for the guest, so the host gets each page only
/// when it writes a table there.
const TABLE_MEMORY_SIZE: usize = 64 << 20;

/// EL1h with D, A, I and F masked: the state of the vCPU at the boot stub.
const CPSR_EL1H: u64 = 0x3c5;

/// CPACR_EL1 with FPEN (bits [21:20]) = 0b11: FP and SIMD instructions do
/// not trap at EL0 or EL1. Compiled code uses them, for example in
/// memset. Source: the CPACR_EL1 description in the Arm Architecture
/// Reference Manual for A-profile (DDI 0487 M.d).
const CPACR_EL1_FP_ENABLED: u64 = 0b11 << 20;

/// A process in the VM.
pub struct Process<'vm> {
    vm: &'vm Vm,
    memory: ProcessMemory<'vm>,
    entry: Entry,
}

impl<'vm> Process<'vm> {
    /// Maps the memory of `image` and its heap, and the kernel code page at
    /// `KERNEL_CODE`: the vector table, the boot stub and the TLB flush
    /// stub.
    pub fn new(vm: &'vm Vm, image: &Image) -> Result<Process<'vm>, Error> {
        let mut mappings: Vec<&Mapping> = image.mappings.iter().collect();
        let kernel_code = kernel_code();
        mappings.push(&kernel_code);
        let mut ipas = Vec::new();
        let mut next_ipa = IPA_START;
        for mapping in &mappings {
            ipas.push(next_ipa);
            next_ipa += block_size(mapping.size);
        }
        let mut tables = PageTables::new(next_ipa).map_err(Error::Map)?;
        let mut blocks = Vec::new();
        for (mapping, ipa) in mappings.into_iter().zip(ipas) {
            tables
                .map(mapping.va, ipa, mapping.size, mapping.access)
                .map_err(Error::Map)?;
            let size = block_size(mapping.size) as usize;
            let mut block = GuestMemory::new(vm, ipa, size, permissions(mapping.access))?;
            block.write(ipa, &mapping.bytes)?;
            blocks.push(block);
        }
        let mut table_memory =
            GuestMemory::new(vm, tables.root(), TABLE_MEMORY_SIZE, Permissions::READ)?;
        write_tables(&mut table_memory, &tables)?;
        let heap_ipa = tables.root() + TABLE_MEMORY_SIZE as u64;
        // The physical memory of a process fits in the application pool.
        let memory = ProcessMemory::new(
            vm,
            tables,
            table_memory,
            blocks,
            memory_map(image),
            heap_ipa,
            image.settings.console.application_pool_size(),
        );
        let result = memory.set_heap_size(image.heap_size)?;
        if result != RESULT_SUCCESS {
            return Err(Error::Unsupported(format!(
                "a heap of {:#x} bytes: svcSetHeapSize gives {result:#x}",
                image.heap_size
            )));
        }
        Ok(Process {
            vm,
            memory,
            entry: image.entry,
        })
    }

    /// The memory of the process, as EL0 sees it.
    pub fn memory(&self) -> &ProcessMemory<'vm> {
        &self.memory
    }

    /// Creates the vCPU of a core on this thread: the MMU registers, the
    /// vector table, FP and SIMD on, and the vCPU at EL1 at the boot stub.
    /// It runs no thread yet: `Kernel::enter_next` loads one.
    ///
    /// The vCPU borrows the process, because its page tables and vector
    /// table are in the memory of the process. This use does not compile:
    ///
    /// ```compile_fail,E0505
    /// use smac::hv::Vm;
    /// use smac::loader::nro_image;
    /// use smac::nro::Nro;
    /// use smac::process::Process;
    /// fn run(vm: &Vm, nro: &Nro) {
    ///     let process = Process::new(vm, &nro_image(nro)).unwrap();
    ///     let vcpu = process.core_vcpu().unwrap();
    ///     drop(process);
    ///     let _ = vcpu;
    /// }
    /// ```
    pub fn core_vcpu(&self) -> Result<Vcpu<'_>, Error> {
        let mut vcpu = Vcpu::new(self.vm)?;
        vcpu.set_sys_reg(SysReg::MAIR_EL1, mmu::MAIR_EL1)?;
        vcpu.set_sys_reg(SysReg::TCR_EL1, mmu::TCR_EL1)?;
        vcpu.set_sys_reg(SysReg::TTBR0_EL1, self.memory.table_root())?;
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, mmu::SCTLR_EL1)?;
        vcpu.set_sys_reg(SysReg::VBAR_EL1, KERNEL_CODE)?;
        vcpu.set_sys_reg(SysReg::CPACR_EL1, CPACR_EL1_FP_ENABLED)?;
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H)?;
        vcpu.set_reg(Reg::PC, KERNEL_CODE + BOOT_OFFSET)?;
        Ok(vcpu)
    }

    /// The context of the main thread when it starts: the entry state of
    /// the image.
    pub fn main_context(&self) -> ThreadContext {
        let entry = self.entry;
        let mut context = ThreadContext::new(entry.pc, entry.x0, entry.sp, entry.tpidrro_el0);
        context.x[1] = entry.x1;
        context.x[30] = entry.x30;
        context
    }
}

/// Locks `mutex`. A panic of another thread with the lock is a panic here
/// too.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .expect("another thread panicked with the process memory locked")
}

/// Writes the changes of `tables` to their guest memory. Other cores walk
/// the tables while the guest runs, so each descriptor changes with one
/// 64-bit store, from the highest address to the lowest: a new table comes
/// after the table that points to it, so it gets its entries before the
/// descriptor that points to it.
fn write_tables(memory: &mut GuestMemory<'_>, tables: &PageTables) -> Result<(), Error> {
    if tables.size() > memory.size() as u64 {
        return Err(Error::Unsupported(format!(
            "page tables of {:#x} bytes, more than the {:#x} bytes of their memory",
            tables.size(),
            memory.size()
        )));
    }
    memory.update_words(tables.root(), tables.entries())?;
    Ok(())
}

/// The memory map of the image, with the state of each mapping and the
/// permission that its access gives EL0.
fn memory_map(image: &Image) -> MemoryMap {
    let mut map = MemoryMap::new(ADDRESS_SPACE, Regions::PROCESS);
    for mapping in &image.mappings {
        let permission = Permission::of_access(mapping.access);
        map.map(mapping.va, mapping.size, mapping.state, permission);
    }
    map
}

/// The kernel code page: the vector table, the boot stub and the TLB flush
/// stub. EL0 has no access.
fn kernel_code() -> Mapping {
    let mut bytes = vectors::table().to_vec();
    bytes.extend_from_slice(&boot::stub());
    bytes.resize(TLB_FLUSH_OFFSET as usize, 0);
    for word in TLB_FLUSH_WORDS {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    Mapping {
        va: KERNEL_CODE,
        size: GRANULE,
        access: Access::ReadExecute,
        // It is outside the address space, so it is not in the memory map.
        state: MemoryState::INACCESSIBLE,
        bytes,
    }
}

/// The size of the guest memory block for `size` bytes: a multiple of the
/// host page size.
fn block_size(size: u64) -> u64 {
    size.next_multiple_of(PAGE_SIZE as u64)
}

/// The stage 2 permissions for a page with `access`: what any EL can do.
fn permissions(access: Access) -> Permissions {
    match access {
        Access::ReadOnly | Access::UserReadOnly => Permissions::READ,
        Access::ReadWrite | Access::UserReadWrite => Permissions::READ | Permissions::WRITE,
        Access::ReadExecute | Access::UserReadExecute => Permissions::READ | Permissions::EXECUTE,
        Access::ReadWriteExecute => Permissions::READ | Permissions::WRITE | Permissions::EXECUTE,
    }
}

/// Guest memory as EL0 sees it: the stage 1 tables translate each
/// address, EL0 must have the access to the page, and the page must be in
/// one of the blocks. The memory map has the state of each page for the
/// kernel.
///
/// The kernel and the vCPUs share the process, so the parts that SVCs
/// change are in `Mutex`es. The locks are taken in one order: the map,
/// then the tables, then the blocks or the table memory.
pub struct ProcessMemory<'vm> {
    vm: &'vm Vm,
    tables: Mutex<PageTables>,
    /// The guest memory that holds the tables, at `tables.root()`.
    table_memory: Mutex<GuestMemory<'vm>>,
    blocks: Mutex<Blocks<'vm>>,
    map: Mutex<MemoryMap>,
}

/// The size of each guest memory block of the heap: the unit of the sizes
/// of svcSetHeapSize (Switchbrew SVC page), so a smaller heap frees whole
/// blocks.
const HEAP_BLOCK_SIZE: u64 = 2 << 20;

/// The size of each guest memory block of the physical memory window.
const PHYSICAL_BLOCK_SIZE: u64 = 2 << 20;

/// The guest memory blocks of a process.
struct Blocks<'vm> {
    /// The blocks of the mappings of the image.
    image: Vec<GuestMemory<'vm>>,
    /// The IPA of the heap window: the byte at offset N in the heap region
    /// is at IPA `heap_ipa + N`.
    heap_ipa: u64,
    /// A block for each `HEAP_BLOCK_SIZE` bytes of the heap, in address
    /// order. Each new block is zero. A smaller heap frees the blocks past
    /// its end, so it gives back their host memory, and the heap needs no
    /// more IPAs than its window.
    heap: Vec<GuestMemory<'vm>>,
    /// The IPA of the physical memory window, after the heap window: the
    /// pages of svcMapPhysicalMemory, one after another.
    physical_ipa: u64,
    /// The size of the physical memory window.
    physical_window: u64,
    /// A block for each `PHYSICAL_BLOCK_SIZE` bytes of the window that
    /// pages use, in IPA order. Each new block is zero.
    physical: Vec<GuestMemory<'vm>>,
    /// The size of the pages of the window that are mapped.
    physical_used: u64,
    /// The IPAs of the pages of the window that svcUnmapPhysicalMemory
    /// freed, which new pages take first.
    free_physical: Vec<u64>,
    /// The IPA of the shared memory window, after the physical memory
    /// window.
    shared_ipa: u64,
    /// The block of each shared memory object, by `SharedMemoryId`, one
    /// after another from `shared_ipa`.
    shared: Vec<GuestMemory<'vm>>,
}

impl<'vm> Blocks<'vm> {
    /// The block that holds `ipa`.
    fn find(&mut self, ipa: u64) -> Option<&mut GuestMemory<'vm>> {
        let contains = |block: &&mut GuestMemory<'vm>| {
            ipa >= block.ipa() && ipa - block.ipa() < block.size() as u64
        };
        if ipa >= self.shared_ipa {
            return self.shared.iter_mut().find(contains);
        }
        if ipa >= self.physical_ipa {
            let index = (ipa - self.physical_ipa) / PHYSICAL_BLOCK_SIZE;
            return self.physical.get_mut(index as usize).filter(contains);
        }
        if ipa >= self.heap_ipa {
            let index = (ipa - self.heap_ipa) / HEAP_BLOCK_SIZE;
            return self.heap.get_mut(index as usize).filter(contains);
        }
        self.image.iter_mut().find(contains)
    }

    /// The IPA of a new zero page of the physical memory window, with a
    /// new block when the page is the first of its block.
    fn physical_page(&mut self, vm: &'vm Vm) -> Result<u64, Error> {
        if let Some(ipa) = self.free_physical.pop() {
            let block = self.find(ipa).expect("a freed page is in a block");
            block.write(ipa, &[0; GRANULE as usize])?;
            return Ok(ipa);
        }
        let offset = self.physical_used;
        if offset >= self.physical_window {
            return Err(Error::Unsupported(format!(
                "more than {:#x} bytes of physical memory",
                self.physical_window
            )));
        }
        let ipa = self.physical_ipa + offset;
        if offset.is_multiple_of(PHYSICAL_BLOCK_SIZE) {
            let block = GuestMemory::new(
                vm,
                ipa,
                PHYSICAL_BLOCK_SIZE as usize,
                Permissions::READ | Permissions::WRITE,
            )?;
            self.physical.push(block);
        }
        self.physical_used += GRANULE;
        Ok(ipa)
    }
}

impl<'vm> ProcessMemory<'vm> {
    /// The memory of a process in `vm`. The heap window starts at
    /// `heap_ipa`, after the IPAs of `blocks` and of the table memory, and
    /// is as large as the heap region. The physical memory window of
    /// `physical_window` bytes comes after it, then the shared memory
    /// window.
    pub fn new(
        vm: &'vm Vm,
        tables: PageTables,
        table_memory: GuestMemory<'vm>,
        blocks: Vec<GuestMemory<'vm>>,
        map: MemoryMap,
        heap_ipa: u64,
        physical_window: u64,
    ) -> ProcessMemory<'vm> {
        let physical_ipa = heap_ipa + map.heap_region().size;
        let physical_window = physical_window.next_multiple_of(PHYSICAL_BLOCK_SIZE);
        let shared_ipa = physical_ipa + physical_window;
        ProcessMemory {
            vm,
            tables: Mutex::new(tables),
            table_memory: Mutex::new(table_memory),
            blocks: Mutex::new(Blocks {
                image: blocks,
                heap_ipa,
                heap: Vec::new(),
                physical_ipa,
                physical_window,
                physical: Vec::new(),
                physical_used: 0,
                free_physical: Vec::new(),
                shared_ipa,
                shared: Vec::new(),
            }),
            map: Mutex::new(map),
        }
    }

    /// The IPA of the level 1 table, for TTBR0_EL1.
    pub fn table_root(&self) -> u64 {
        lock(&self.tables).root()
    }

    /// Gives the pages of `size` bytes at `va` the access of `permission`
    /// for EL0, and writes the tables. The memory map has the permission
    /// already.
    fn protect(&self, va: u64, size: u64, permission: Permission) -> Result<u32, Error> {
        let access = permission
            .user_access()
            .expect("the memory map accepts only permissions with an access");
        let mut tables = lock(&self.tables);
        tables.protect(va, size, access).map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    /// Calls `copy` with the IPA, the block and the range in the buffer for
    /// each piece of `len` bytes at `va`, a piece for each page. Gives
    /// `invalid` if a page is not mapped, if `allowed` is false for its
    /// access, or if it is not in a block.
    fn each_page(
        &self,
        va: u64,
        len: usize,
        allowed: fn(Access) -> bool,
        invalid: Error,
        mut copy: impl FnMut(u64, &mut GuestMemory<'vm>, Range<usize>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let tables = lock(&self.tables);
        let mut blocks = lock(&self.blocks);
        let mut done = 0;
        while done < len {
            let address = va.checked_add(done as u64).ok_or(invalid.clone())?;
            let translation = tables
                .translate(address)
                .filter(|translation| allowed(translation.access))
                .ok_or(invalid.clone())?;
            let in_page = (GRANULE - address % GRANULE) as usize;
            let piece = in_page.min(len - done);
            let block = blocks.find(translation.ipa).ok_or(invalid.clone())?;
            copy(translation.ipa, block, done..done + piece).map_err(|_| invalid.clone())?;
            done += piece;
        }
        Ok(())
    }
}

impl UserMemory for ProcessMemory<'_> {
    fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let invalid = Error::InvalidUserAddress {
            va,
            len: bytes.len() as u64,
        };
        let len = bytes.len();
        self.each_page(
            va,
            len,
            Access::user_can_read,
            invalid,
            |ipa, block, range| block.read(ipa, &mut bytes[range]),
        )
    }

    fn write(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
        let invalid = Error::InvalidUserWrite {
            va,
            len: bytes.len() as u64,
        };
        self.each_page(
            va,
            bytes.len(),
            Access::user_can_write,
            invalid,
            |ipa, block, range| block.write(ipa, &bytes[range]),
        )
    }

    /// The pages must be memory of the process in the memory map, not free
    /// or outside the address space, as the page of the kernel code is.
    fn write_mapped(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
        let invalid = Error::InvalidUserWrite {
            va,
            len: bytes.len() as u64,
        };
        let end = va.checked_add(bytes.len() as u64).ok_or(invalid.clone())?;
        let map = lock(&self.map);
        let mut address = va;
        while address < end {
            let info = map.query(address);
            if matches!(info.state, MemoryState::FREE | MemoryState::INACCESSIBLE) {
                return Err(invalid);
            }
            address = info.address.saturating_add(info.size);
        }
        drop(map);
        self.each_page(
            va,
            bytes.len(),
            |_| true,
            invalid,
            |ipa, block, range| block.write(ipa, &bytes[range]),
        )
    }

    fn query(&self, va: u64) -> MemoryInfo {
        lock(&self.map).query(va)
    }

    fn set_permission(&self, va: u64, size: u64, permission: Permission) -> Result<u32, Error> {
        if let Err(result) = lock(&self.map).set_permission(va, size, permission) {
            return Ok(result);
        }
        let access = permission
            .user_access()
            .expect("the memory map accepts only permissions with an access");
        let mut tables = lock(&self.tables);
        tables.protect(va, size, access).map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn heap_size(&self) -> u64 {
        lock(&self.map).heap_size()
    }

    /// A larger heap gets new blocks for its new pages. A smaller heap
    /// unmaps its freed pages, writes the tables, then frees the blocks
    /// past its end.
    fn set_heap_size(&self, size: u64) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        let heap_start = map.heap_region().start;
        let change = match map.set_heap_size(size) {
            Ok(change) => change,
            Err(result) => return Ok(result),
        };
        let mut tables = lock(&self.tables);
        let mut blocks_left = None;
        match change {
            HeapChange::None => return Ok(RESULT_SUCCESS),
            HeapChange::Map { address, size } => {
                let offset = address - heap_start;
                let mut blocks = lock(&self.blocks);
                for block_offset in (offset..offset + size).step_by(HEAP_BLOCK_SIZE as usize) {
                    let block = GuestMemory::new(
                        self.vm,
                        blocks.heap_ipa + block_offset,
                        HEAP_BLOCK_SIZE as usize,
                        Permissions::READ | Permissions::WRITE,
                    )?;
                    blocks.heap.push(block);
                }
                tables
                    .map(
                        address,
                        blocks.heap_ipa + offset,
                        size,
                        Access::UserReadWrite,
                    )
                    .map_err(Error::Map)?;
            }
            HeapChange::Unmap { address, size } => {
                tables.unmap(address, size).map_err(Error::Map)?;
                blocks_left = Some(((address - heap_start) / HEAP_BLOCK_SIZE) as usize);
            }
        }
        write_tables(&mut lock(&self.table_memory), &tables)?;
        // The tables no longer point to the freed blocks.
        if let Some(left) = blocks_left {
            lock(&self.blocks).heap.truncate(left);
        }
        Ok(RESULT_SUCCESS)
    }

    fn map_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error> {
        if let Err(result) = lock(&self.map).map_memory(dst, src, size) {
            return Ok(result);
        }
        // The destination pages are the source pages, at another address.
        let mut tables = lock(&self.tables);
        for offset in (0..size).step_by(GRANULE as usize) {
            let source = tables
                .translate(src + offset)
                .expect("the memory map has the source pages");
            tables
                .map(dst + offset, source.ipa, GRANULE, Access::UserReadWrite)
                .map_err(Error::Map)?;
        }
        let none = Permission::NONE.user_access().expect("--- has an access");
        tables.protect(src, size, none).map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn unmap_memory(&self, dst: u64, src: u64, size: u64) -> Result<u32, Error> {
        let same_pages = || {
            let tables = lock(&self.tables);
            let ipa = |va| tables.translate(va).map(|translation| translation.ipa);
            (0..size)
                .step_by(GRANULE as usize)
                .all(|offset| ipa(dst + offset) == ipa(src + offset))
        };
        if let Err(result) = lock(&self.map).unmap_memory(dst, src, size, same_pages) {
            return Ok(result);
        }
        let mut tables = lock(&self.tables);
        tables.unmap(dst, size).map_err(Error::Map)?;
        tables
            .protect(src, size, Access::UserReadWrite)
            .map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    /// The block of the new object comes after the last shared memory
    /// block, so each object has its own IPAs for the life of the process.
    fn create_shared_memory(&self, size: u64) -> Result<SharedMemoryId, Error> {
        let mut blocks = lock(&self.blocks);
        let ipa = blocks
            .shared
            .last()
            .map_or(blocks.shared_ipa, |block| block.ipa() + block.size() as u64);
        let block = GuestMemory::new(
            self.vm,
            ipa,
            block_size(size) as usize,
            Permissions::READ | Permissions::WRITE,
        )?;
        blocks.shared.push(block);
        Ok(SharedMemoryId(blocks.shared.len() - 1))
    }

    fn write_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let mut blocks = lock(&self.blocks);
        let block = &mut blocks.shared[id.0];
        let ipa = block.ipa() + offset;
        block.write(ipa, bytes)
    }

    fn map_shared_memory(
        &self,
        id: SharedMemoryId,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        if let Err(result) = map.map_shared_memory(va, size, permission) {
            return Ok(result);
        }
        let access = permission
            .user_access()
            .expect("the kernel accepts only permissions with an access");
        let mut tables = lock(&self.tables);
        let ipa = lock(&self.blocks).shared[id.0].ipa();
        tables.map(va, ipa, size, access).map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn unmap_shared_memory(&self, id: SharedMemoryId, va: u64, size: u64) -> Result<u32, Error> {
        let same_pages = || {
            let tables = lock(&self.tables);
            let ipa = lock(&self.blocks).shared[id.0].ipa();
            (0..size).step_by(GRANULE as usize).all(|offset| {
                tables
                    .translate(va + offset)
                    .map(|translation| translation.ipa)
                    == Some(ipa + offset)
            })
        };
        if let Err(result) = lock(&self.map).unmap_shared_memory(va, size, same_pages) {
            return Ok(result);
        }
        let mut tables = lock(&self.tables);
        tables.unmap(va, size).map_err(Error::Map)?;
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn update_shared_memory(
        &self,
        id: SharedMemoryId,
        offset: u64,
        words: &[u64],
    ) -> Result<(), Error> {
        let mut blocks = lock(&self.blocks);
        let block = &mut blocks.shared[id.0];
        let ipa = block.ipa() + offset;
        block.update_words(ipa, words).map(|_| ())
    }

    fn lock_transfer_memory(
        &self,
        va: u64,
        size: u64,
        permission: Permission,
    ) -> Result<u32, Error> {
        if let Err(result) = lock(&self.map).lock_for_transfer(va, size, permission) {
            return Ok(result);
        }
        self.protect(va, size, permission)
    }

    fn unlock_transfer_memory(&self, va: u64, size: u64) -> Result<u32, Error> {
        if let Err(result) = lock(&self.map).unlock_for_transfer(va, size) {
            return Ok(result);
        }
        self.protect(va, size, Permission::READ_WRITE)
    }

    fn map_physical_memory(&self, va: u64, size: u64, available: u64) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        let free = match map.map_physical_memory(va, size, available) {
            Ok(free) => free,
            Err(result) => return Ok(result),
        };
        let mut tables = lock(&self.tables);
        let mut blocks = lock(&self.blocks);
        for region in free {
            for offset in (0..region.size).step_by(GRANULE as usize) {
                let ipa = blocks.physical_page(self.vm)?;
                tables
                    .map(region.start + offset, ipa, GRANULE, Access::UserReadWrite)
                    .map_err(Error::Map)?;
            }
        }
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn unmap_physical_memory(&self, va: u64, size: u64) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        let normal = match map.unmap_physical_memory(va, size) {
            Ok(normal) => normal,
            Err(result) => return Ok(result),
        };
        let mut tables = lock(&self.tables);
        let mut blocks = lock(&self.blocks);
        for region in normal {
            for page in (region.start..region.end()).step_by(GRANULE as usize) {
                let translation = tables.translate(page).ok_or_else(|| {
                    Error::Unsupported(format!("physical memory page {page:#x} is not mapped"))
                })?;
                tables.unmap(page, GRANULE).map_err(Error::Map)?;
                blocks.free_physical.push(translation.ipa);
            }
        }
        write_tables(&mut lock(&self.table_memory), &tables)?;
        Ok(RESULT_SUCCESS)
    }

    fn physical_memory_size(&self) -> u64 {
        lock(&self.map).physical_size()
    }

    fn load_u32(&self, va: u64) -> Result<u32, Error> {
        let invalid = Error::InvalidUserAddress { va, len: 4 };
        if !va.is_multiple_of(4) {
            return Err(invalid);
        }
        let mut value = 0;
        self.each_page(va, 4, Access::user_can_read, invalid, |ipa, block, _| {
            value = block.load_u32(ipa)?;
            Ok(())
        })?;
        Ok(value)
    }

    fn update_u32(&self, va: u64, change: &mut dyn FnMut(u32) -> u32) -> Result<u32, Error> {
        let invalid = Error::InvalidUserWrite { va, len: 4 };
        if !va.is_multiple_of(4) {
            return Err(invalid);
        }
        let mut old = 0;
        self.each_page(va, 4, Access::user_can_write, invalid, |ipa, block, _| {
            old = block.update_u32(ipa, change)?;
            Ok(())
        })?;
        Ok(old)
    }

    fn set_gpu_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        Ok(match map.set_gpu_attribute(va, size, mask, value) {
            Ok(()) => RESULT_SUCCESS,
            Err(result) => result,
        })
    }

    /// Uncached changes only the memory map: the pages stay cacheable, as
    /// in Eden, whose host memory has one kind (k_page_table_base.cpp,
    /// Operate with ChangePermissionsAndRefreshAndFlush protects the pages
    /// again with the same permission). The services and the GPU of Smac
    /// run on the host CPU, coherent with the caches of the guest.
    fn set_attribute(&self, va: u64, size: u64, mask: u32, value: u32) -> Result<u32, Error> {
        let mut map = lock(&self.map);
        Ok(match map.set_attribute(va, size, mask, value) {
            Ok(()) => RESULT_SUCCESS,
            Err(result) => result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel and the vCPUs of other host threads share the process.
    #[test]
    fn process_memory_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<ProcessMemory<'_>>();
        shared::<GuestMemory<'_>>();
        shared::<Process<'_>>();
    }

    #[test]
    fn exception_return_is_the_eret_of_the_el0_vector_entry() {
        let bytes = kernel_code().bytes;
        assert_eq!(EXCEPTION_RETURN, KERNEL_CODE + 0x404);
        // eret, from clang -c and otool -t.
        assert_eq!(bytes[0x404..0x408], 0xd69f_03e0_u32.to_le_bytes());
    }

    #[test]
    fn kernel_code_page_has_the_tlb_flush_stub() {
        let bytes = kernel_code().bytes;
        assert_eq!(TLB_FLUSH_RETURN, KERNEL_CODE + 0x810);
        // From clang -c and otool -t: tlbi vmalle1is, dsb ish, isb, eret.
        assert_eq!(
            bytes[0x810..0x820],
            [
                0x1f, 0x83, 0x08, 0xd5, 0x9f, 0x3b, 0x03, 0xd5, 0xdf, 0x3f, 0x03, 0xd5, 0xe0, 0x03,
                0x9f, 0xd6
            ]
        );
        // The boot stub is still right after the vector table.
        assert_eq!(bytes[0x800..0x804], boot::stub());
    }

    #[test]
    fn stage_2_permissions_allow_what_some_el_can_do() {
        let read = Permissions::READ;
        let write = Permissions::WRITE;
        let execute = Permissions::EXECUTE;
        let expected = [
            (Access::ReadOnly, read),
            (Access::UserReadOnly, read),
            (Access::ReadWrite, read | write),
            (Access::UserReadWrite, read | write),
            (Access::ReadExecute, read | execute),
            (Access::UserReadExecute, read | execute),
            (Access::ReadWriteExecute, read | write | execute),
        ];
        for (access, permissions_of_access) in expected {
            assert_eq!(permissions(access), permissions_of_access, "{access:?}");
        }
    }
}
