// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Raw bindings for the Hypervisor.framework functions that Smac uses.
//!
//! The declarations, types and values come from the macOS SDK headers
//! `Hypervisor.framework/Headers/hv_vm.h`, `hv_vm_types.h`,
//! `hv_vm_allocate.h`, `hv_vcpu.h`, `hv_vcpu_types.h` and
//! `usr/include/arm64/hv/hv_kern_types.h`, and for `sys_icache_invalidate`
//! from `usr/include/libkern/OSCacheControl.h`. The
//! `OS_ENUM` types in these headers are integers of the named storage type,
//! and their values count up from 0.

#![allow(non_camel_case_types)]

use std::ffi::c_void;

/// `hv_return_t`, a `mach_error_t`.
pub type hv_return_t = i32;

/// `hv_vm_config_t`, a pointer to an OS object. NULL selects the default
/// configuration.
pub type hv_vm_config_t = *mut c_void;

/// `hv_ipa_t`, a guest physical address.
pub type hv_ipa_t = u64;

/// `hv_memory_flags_t`, the permissions of a guest memory mapping.
pub type hv_memory_flags_t = u64;

pub const HV_MEMORY_READ: hv_memory_flags_t = 1 << 0;
pub const HV_MEMORY_WRITE: hv_memory_flags_t = 1 << 1;
pub const HV_MEMORY_EXEC: hv_memory_flags_t = 1 << 2;

/// `hv_allocate_flags_t`.
pub type hv_allocate_flags_t = u64;

pub const HV_ALLOCATE_DEFAULT: hv_allocate_flags_t = 0;

/// `hv_vcpu_t`, the ID of a vCPU.
pub type hv_vcpu_t = u64;

/// `hv_vcpu_config_t`, a pointer to an OS object. NULL selects the default
/// configuration.
pub type hv_vcpu_config_t = *mut c_void;

/// `hv_reg_t`. X0 to X30 are 0 to 30.
pub type hv_reg_t = u32;

pub const HV_REG_X0: hv_reg_t = 0;
pub const HV_REG_PC: hv_reg_t = 31;
pub const HV_REG_FPCR: hv_reg_t = 32;
pub const HV_REG_FPSR: hv_reg_t = 33;
pub const HV_REG_CPSR: hv_reg_t = 34;

/// `hv_simd_fp_reg_t`: Q0 to Q31 are 0 to 31.
pub type hv_simd_fp_reg_t = u32;

/// `hv_simd_fp_uchar16_t`: 16 bytes, 16-byte aligned (an
/// `ext_vector_type(16)` of `uint8_t`).
#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
pub struct hv_simd_fp_uchar16_t(pub [u8; 16]);

/// `hv_sys_reg_t`. Each value is the MRS and MSR encoding of the register.
pub type hv_sys_reg_t = u16;

pub const HV_SYS_REG_SCTLR_EL1: hv_sys_reg_t = 0xc080;
pub const HV_SYS_REG_CPACR_EL1: hv_sys_reg_t = 0xc082;
pub const HV_SYS_REG_TTBR0_EL1: hv_sys_reg_t = 0xc100;
pub const HV_SYS_REG_TCR_EL1: hv_sys_reg_t = 0xc102;
pub const HV_SYS_REG_SPSR_EL1: hv_sys_reg_t = 0xc200;
pub const HV_SYS_REG_ELR_EL1: hv_sys_reg_t = 0xc201;
pub const HV_SYS_REG_SP_EL0: hv_sys_reg_t = 0xc208;
pub const HV_SYS_REG_ESR_EL1: hv_sys_reg_t = 0xc290;
pub const HV_SYS_REG_FAR_EL1: hv_sys_reg_t = 0xc300;
pub const HV_SYS_REG_MAIR_EL1: hv_sys_reg_t = 0xc510;
pub const HV_SYS_REG_VBAR_EL1: hv_sys_reg_t = 0xc600;
pub const HV_SYS_REG_TPIDR_EL0: hv_sys_reg_t = 0xde82;
pub const HV_SYS_REG_TPIDRRO_EL0: hv_sys_reg_t = 0xde83;

/// `hv_exit_reason_t`.
pub type hv_exit_reason_t = u32;

pub const HV_EXIT_REASON_CANCELED: hv_exit_reason_t = 0;
pub const HV_EXIT_REASON_EXCEPTION: hv_exit_reason_t = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: hv_exit_reason_t = 2;
// HV_EXIT_REASON_UNKNOWN is 3. Exit::from treats it like any other value.

/// `hv_vcpu_exit_exception_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_exception_t {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: hv_ipa_t,
}

/// `hv_vcpu_exit_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_t {
    pub reason: hv_exit_reason_t,
    pub exception: hv_vcpu_exit_exception_t,
}

// The size and offsets that a C program compiled against the SDK printed.
const _: () = assert!(size_of::<hv_vcpu_exit_t>() == 32);
const _: () = assert!(align_of::<hv_vcpu_exit_t>() == 8);
const _: () = assert!(std::mem::offset_of!(hv_vcpu_exit_t, exception) == 8);
const _: () = assert!(size_of::<hv_vcpu_exit_exception_t>() == 24);
const _: () = assert!(size_of::<hv_simd_fp_uchar16_t>() == 16);
const _: () = assert!(align_of::<hv_simd_fp_uchar16_t>() == 16);
const _: () = assert!(std::mem::offset_of!(hv_vcpu_exit_exception_t, physical_address) == 16);

pub const HV_SUCCESS: hv_return_t = 0;
pub const HV_ERROR: hv_return_t = 0xfae9_4001_u32 as i32;
pub const HV_BUSY: hv_return_t = 0xfae9_4002_u32 as i32;
pub const HV_BAD_ARGUMENT: hv_return_t = 0xfae9_4003_u32 as i32;
pub const HV_ILLEGAL_GUEST_STATE: hv_return_t = 0xfae9_4004_u32 as i32;
pub const HV_NO_RESOURCES: hv_return_t = 0xfae9_4005_u32 as i32;
pub const HV_NO_DEVICE: hv_return_t = 0xfae9_4006_u32 as i32;
pub const HV_DENIED: hv_return_t = 0xfae9_4007_u32 as i32;
pub const HV_EXISTS: hv_return_t = 0xfae9_4008_u32 as i32;
pub const HV_UNSUPPORTED: hv_return_t = 0xfae9_400f_u32 as i32;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    pub fn hv_vm_create(config: hv_vm_config_t) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;
    pub fn hv_vm_allocate(
        uvap: *mut *mut c_void,
        size: usize,
        flags: hv_allocate_flags_t,
    ) -> hv_return_t;
    pub fn hv_vm_deallocate(uva: *mut c_void, size: usize) -> hv_return_t;
    pub fn hv_vm_map(
        addr: *mut c_void,
        ipa: hv_ipa_t,
        size: usize,
        flags: hv_memory_flags_t,
    ) -> hv_return_t;
    pub fn hv_vm_unmap(ipa: hv_ipa_t, size: usize) -> hv_return_t;
    pub fn hv_vcpu_create(
        vcpu: *mut hv_vcpu_t,
        exit: *mut *mut hv_vcpu_exit_t,
        config: hv_vcpu_config_t,
    ) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *mut hv_vcpu_t, vcpu_count: u32) -> hv_return_t;
    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_simd_fp_reg(
        vcpu: hv_vcpu_t,
        reg: hv_simd_fp_reg_t,
        value: *mut hv_simd_fp_uchar16_t,
    ) -> hv_return_t;
    /// `hv_vcpu_set_simd_fp_reg(hv_vcpu_t vcpu, hv_simd_fp_reg_t reg,
    /// hv_simd_fp_uchar16_t value)`. Its value argument is a vector in V0,
    /// which Rust cannot pass to a foreign function, so Smac calls it from
    /// inline assembly (`set_simd_fp_reg` in vcpu.rs). The declaration
    /// gives only the symbol.
    #[link_name = "hv_vcpu_set_simd_fp_reg"]
    pub fn hv_vcpu_set_simd_fp_reg_symbol();
    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: u64) -> hv_return_t;
}

// libSystem exports this function, so it needs no #[link].
unsafe extern "C" {
    pub fn sys_icache_invalidate(start: *mut c_void, len: usize);
}
