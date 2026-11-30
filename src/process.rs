// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A process in the VM: the guest memory of an image, its stage 1 page
//! tables, and the vCPU of its main thread.

use crate::hv::{Error, GuestMemory, PAGE_SIZE, Permissions, Reg, SysReg, Vcpu, Vm};
use crate::kernel::UserMemory;
use crate::layout::KERNEL_CODE;
use crate::loader::{Entry, Image, Mapping};
use crate::mmu::{self, Access, GRANULE, PageTables};
use crate::{boot, vectors};

/// The IPA of the first guest memory block. Each mapping gets its own
/// block at the next free IPA, and the page tables come after the last
/// block.
const IPA_START: u64 = 0x4000_0000;

/// The offset of the boot stub in the kernel code page, after the vector
/// table.
const BOOT_OFFSET: u64 = vectors::TABLE_SIZE as u64;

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
    _table_memory: GuestMemory<'vm>,
    entry: Entry,
}

impl<'vm> Process<'vm> {
    /// Maps the memory of `image`, and the kernel code page at
    /// `KERNEL_CODE`: the vector table, then the boot stub.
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
        let table_size = block_size(tables.size()) as usize;
        let mut table_memory = GuestMemory::new(vm, tables.root(), table_size, Permissions::READ)?;
        table_memory.write(tables.root(), &tables.bytes())?;
        Ok(Process {
            vm,
            memory: ProcessMemory::new(tables, blocks),
            _table_memory: table_memory,
            entry: image.entry,
        })
    }

    /// The memory of the process, as EL0 sees it.
    pub fn memory(&self) -> &ProcessMemory<'vm> {
        &self.memory
    }

    /// Creates the vCPU of the main thread on this thread. It starts at EL1
    /// on the boot stub, which enters EL0 with the entry state of the
    /// image.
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
    ///     let vcpu = process.main_thread().unwrap();
    ///     drop(process);
    ///     let _ = vcpu;
    /// }
    /// ```
    pub fn main_thread(&self) -> Result<Vcpu<'_>, Error> {
        let mut vcpu = Vcpu::new(self.vm)?;
        vcpu.set_sys_reg(SysReg::MAIR_EL1, mmu::MAIR_EL1)?;
        vcpu.set_sys_reg(SysReg::TCR_EL1, mmu::TCR_EL1)?;
        vcpu.set_sys_reg(SysReg::TTBR0_EL1, self.memory.tables.root())?;
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, mmu::SCTLR_EL1)?;
        vcpu.set_sys_reg(SysReg::VBAR_EL1, KERNEL_CODE)?;
        vcpu.set_sys_reg(SysReg::CPACR_EL1, CPACR_EL1_FP_ENABLED)?;
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H)?;
        vcpu.set_reg(Reg::PC, KERNEL_CODE + BOOT_OFFSET)?;
        vcpu.set_sys_reg(SysReg::ELR_EL1, self.entry.pc)?;
        vcpu.set_sys_reg(SysReg::SPSR_EL1, boot::SPSR_EL0T)?;
        vcpu.set_reg(Reg::x(0), self.entry.x0)?;
        vcpu.set_reg(Reg::x(1), self.entry.x1)?;
        vcpu.set_reg(Reg::x(30), self.entry.x30)?;
        vcpu.set_sys_reg(SysReg::SP_EL0, self.entry.sp)?;
        vcpu.set_sys_reg(SysReg::TPIDRRO_EL0, self.entry.tpidrro_el0)?;
        Ok(vcpu)
    }
}

/// The kernel code page: the vector table, then the boot stub. EL0 has no
/// access.
fn kernel_code() -> Mapping {
    let mut bytes = vectors::table().to_vec();
    bytes.extend_from_slice(&boot::stub());
    Mapping {
        va: KERNEL_CODE,
        size: GRANULE,
        access: Access::ReadExecute,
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
/// address, EL0 must be able to read the page, and the page must be in one
/// of the blocks.
pub struct ProcessMemory<'vm> {
    tables: PageTables,
    blocks: Vec<GuestMemory<'vm>>,
}

impl<'vm> ProcessMemory<'vm> {
    pub fn new(tables: PageTables, blocks: Vec<GuestMemory<'vm>>) -> ProcessMemory<'vm> {
        ProcessMemory { tables, blocks }
    }
}

impl UserMemory for ProcessMemory<'_> {
    fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let invalid = Error::InvalidUserAddress {
            va,
            len: bytes.len() as u64,
        };
        let mut done = 0;
        while done < bytes.len() {
            let address = va.checked_add(done as u64).ok_or(invalid.clone())?;
            let translation = self
                .tables
                .translate(address)
                .filter(|translation| translation.access.user_can_read())
                .ok_or(invalid.clone())?;
            let in_page = (GRANULE - address % GRANULE) as usize;
            let len = in_page.min(bytes.len() - done);
            let block = self
                .blocks
                .iter()
                .find(|block| {
                    translation.ipa >= block.ipa()
                        && translation.ipa - block.ipa() < block.size() as u64
                })
                .ok_or(invalid.clone())?;
            block
                .read(translation.ipa, &mut bytes[done..done + len])
                .map_err(|_| invalid.clone())?;
            done += len;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
