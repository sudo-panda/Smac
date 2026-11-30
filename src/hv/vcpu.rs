// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::marker::PhantomData;
use std::ptr::{self, NonNull};

use super::error::check;
use super::{Error, Vm, sys};
use crate::syndrome::Syndrome;

/// A register of a vCPU that `Vcpu::reg` and `Vcpu::set_reg` can access.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Reg(sys::hv_reg_t);

impl Reg {
    pub const PC: Reg = Reg(sys::HV_REG_PC);
    pub const FPCR: Reg = Reg(sys::HV_REG_FPCR);
    pub const FPSR: Reg = Reg(sys::HV_REG_FPSR);
    pub const CPSR: Reg = Reg(sys::HV_REG_CPSR);

    /// The general-purpose register X`n`, for `n` from 0 to 30.
    ///
    /// # Panics
    ///
    /// Panics if `n` is more than 30.
    pub const fn x(n: u8) -> Reg {
        assert!(n <= 30, "the general-purpose registers are X0 to X30");
        Reg(sys::HV_REG_X0 + n as sys::hv_reg_t)
    }
}

impl fmt::Debug for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            sys::HV_REG_PC => write!(f, "PC"),
            sys::HV_REG_FPCR => write!(f, "FPCR"),
            sys::HV_REG_FPSR => write!(f, "FPSR"),
            sys::HV_REG_CPSR => write!(f, "CPSR"),
            n => write!(f, "X{n}"),
        }
    }
}

/// A system register of a vCPU that `Vcpu::sys_reg` and
/// `Vcpu::set_sys_reg` can access.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SysReg(sys::hv_sys_reg_t);

impl SysReg {
    pub const SCTLR_EL1: SysReg = SysReg(sys::HV_SYS_REG_SCTLR_EL1);
    pub const CPACR_EL1: SysReg = SysReg(sys::HV_SYS_REG_CPACR_EL1);
    pub const TTBR0_EL1: SysReg = SysReg(sys::HV_SYS_REG_TTBR0_EL1);
    pub const TCR_EL1: SysReg = SysReg(sys::HV_SYS_REG_TCR_EL1);
    pub const SPSR_EL1: SysReg = SysReg(sys::HV_SYS_REG_SPSR_EL1);
    pub const ELR_EL1: SysReg = SysReg(sys::HV_SYS_REG_ELR_EL1);
    pub const SP_EL0: SysReg = SysReg(sys::HV_SYS_REG_SP_EL0);
    pub const ESR_EL1: SysReg = SysReg(sys::HV_SYS_REG_ESR_EL1);
    pub const FAR_EL1: SysReg = SysReg(sys::HV_SYS_REG_FAR_EL1);
    pub const MAIR_EL1: SysReg = SysReg(sys::HV_SYS_REG_MAIR_EL1);
    pub const VBAR_EL1: SysReg = SysReg(sys::HV_SYS_REG_VBAR_EL1);
    pub const TPIDR_EL0: SysReg = SysReg(sys::HV_SYS_REG_TPIDR_EL0);
    pub const TPIDRRO_EL0: SysReg = SysReg(sys::HV_SYS_REG_TPIDRRO_EL0);
}

impl fmt::Debug for SysReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0 {
            sys::HV_SYS_REG_SCTLR_EL1 => "SCTLR_EL1",
            sys::HV_SYS_REG_CPACR_EL1 => "CPACR_EL1",
            sys::HV_SYS_REG_TTBR0_EL1 => "TTBR0_EL1",
            sys::HV_SYS_REG_TCR_EL1 => "TCR_EL1",
            sys::HV_SYS_REG_SPSR_EL1 => "SPSR_EL1",
            sys::HV_SYS_REG_ELR_EL1 => "ELR_EL1",
            sys::HV_SYS_REG_SP_EL0 => "SP_EL0",
            sys::HV_SYS_REG_ESR_EL1 => "ESR_EL1",
            sys::HV_SYS_REG_FAR_EL1 => "FAR_EL1",
            sys::HV_SYS_REG_MAIR_EL1 => "MAIR_EL1",
            sys::HV_SYS_REG_VBAR_EL1 => "VBAR_EL1",
            sys::HV_SYS_REG_TPIDR_EL0 => "TPIDR_EL0",
            sys::HV_SYS_REG_TPIDRRO_EL0 => "TPIDRRO_EL0",
            other => return write!(f, "SysReg({other:#06x})"),
        };
        f.write_str(name)
    }
}

/// The reason why `Vcpu::run` returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// hv_vcpus_exit canceled the run.
    Canceled,
    /// The guest caused a synchronous exception to the hypervisor.
    Exception {
        syndrome: Syndrome,
        virtual_address: u64,
        physical_address: u64,
    },
    /// The virtual timer became pending. Hypervisor.framework masks it.
    VtimerActivated,
    /// Hypervisor.framework gave HV_EXIT_REASON_UNKNOWN, or a reason that
    /// this code does not know.
    Unknown { reason: u32 },
}

impl From<sys::hv_vcpu_exit_t> for Exit {
    fn from(exit: sys::hv_vcpu_exit_t) -> Exit {
        match exit.reason {
            sys::HV_EXIT_REASON_CANCELED => Exit::Canceled,
            sys::HV_EXIT_REASON_EXCEPTION => Exit::Exception {
                syndrome: Syndrome(exit.exception.syndrome),
                virtual_address: exit.exception.virtual_address,
                physical_address: exit.exception.physical_address,
            },
            sys::HV_EXIT_REASON_VTIMER_ACTIVATED => Exit::VtimerActivated,
            reason => Exit::Unknown { reason },
        }
    }
}

/// Stops a vCPU from any thread: `Canceler` is `Send` and `Sync`.
#[derive(Clone, Copy, Debug)]
pub struct Canceler {
    id: sys::hv_vcpu_t,
}

impl Canceler {
    /// Makes the vCPU exit with [`Exit::Canceled`]. If the vCPU is not
    /// running, its next [`Vcpu::run`] returns at once (hv_vcpu.h). After
    /// the vCPU is destroyed, Hypervisor.framework can give its ID to a new
    /// vCPU, and then this call stops the new vCPU.
    pub fn cancel(&self) -> Result<(), Error> {
        let mut id = self.id;
        // SAFETY: `id` is valid for reads, and the count is 1. hv_vcpus_exit
        // takes vCPU IDs, not pointers to vCPU state, and it has no rule
        // about the calling thread (hv_vcpu.h).
        let code = unsafe { sys::hv_vcpus_exit(&mut id, 1) };
        check("hv_vcpus_exit", code)
    }
}

/// A vCPU of the VM. Only the thread that created a vCPU can use it, so
/// `Vcpu` is not `Send` or `Sync`. A thread can have one vCPU at a time. A
/// `Vcpu` borrows the [`Vm`]. Drop destroys the vCPU.
///
/// These uses do not compile:
///
/// ```compile_fail,E0277
/// fn send<T: Send>() {}
/// send::<smac::hv::Vcpu<'static>>();
/// ```
///
/// ```compile_fail,E0277
/// fn sync<T: Sync>() {}
/// sync::<smac::hv::Vcpu<'static>>();
/// ```
///
/// ```compile_fail,E0597
/// use smac::hv::{Vcpu, Vm};
/// let _vcpu = {
///     let vm = Vm::new().unwrap();
///     Vcpu::new(&vm).unwrap()
/// };
/// ```
#[derive(Debug)]
pub struct Vcpu<'vm> {
    id: sys::hv_vcpu_t,
    exit: NonNull<sys::hv_vcpu_exit_t>,
    _vm: PhantomData<&'vm Vm>,
}

impl<'vm> Vcpu<'vm> {
    /// Creates a vCPU for the current thread, with the default configuration.
    pub fn new(_vm: &'vm Vm) -> Result<Vcpu<'vm>, Error> {
        let mut id = 0;
        let mut exit = ptr::null_mut();
        // SAFETY: both output pointers are valid for writes. NULL selects the
        // default configuration (hv_vcpu.h).
        let code = unsafe { sys::hv_vcpu_create(&mut id, &mut exit, ptr::null_mut()) };
        check("hv_vcpu_create", code)?;
        let exit = NonNull::new(exit).expect("hv_vcpu_create gave no exit information");
        Ok(Vcpu {
            id,
            exit,
            _vm: PhantomData,
        })
    }

    /// A handle that stops this vCPU from another thread.
    pub fn canceler(&self) -> Canceler {
        Canceler { id: self.id }
    }

    /// Reads a register.
    pub fn reg(&self, reg: Reg) -> Result<u64, Error> {
        let mut value = 0;
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        // `value` is valid for writes.
        let code = unsafe { sys::hv_vcpu_get_reg(self.id, reg.0, &mut value) };
        check("hv_vcpu_get_reg", code)?;
        Ok(value)
    }

    /// Writes a register.
    pub fn set_reg(&mut self, reg: Reg, value: u64) -> Result<(), Error> {
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        let code = unsafe { sys::hv_vcpu_set_reg(self.id, reg.0, value) };
        check("hv_vcpu_set_reg", code)
    }

    /// The SIMD and FP register Q`n`, for `n` from 0 to 31, as a
    /// little-endian 128-bit value.
    ///
    /// # Panics
    ///
    /// Panics if `n` is more than 31.
    pub fn simd_fp_reg(&self, n: u8) -> Result<u128, Error> {
        assert!(n <= 31, "the SIMD and FP registers are Q0 to Q31");
        let mut value = sys::hv_simd_fp_uchar16_t::default();
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send,
        // and `value` is a 16-byte aligned buffer of 16 bytes.
        let code = unsafe { sys::hv_vcpu_get_simd_fp_reg(self.id, n.into(), &mut value) };
        check("hv_vcpu_get_simd_fp_reg", code)?;
        Ok(u128::from_le_bytes(value.0))
    }

    /// Sets the SIMD and FP register Q`n`, for `n` from 0 to 31.
    ///
    /// # Panics
    ///
    /// Panics if `n` is more than 31.
    pub fn set_simd_fp_reg(&mut self, n: u8, value: u128) -> Result<(), Error> {
        assert!(n <= 31, "the SIMD and FP registers are Q0 to Q31");
        let bytes = sys::hv_simd_fp_uchar16_t(value.to_le_bytes());
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        let code = unsafe { set_simd_fp_reg(self.id, n.into(), &bytes) };
        check("hv_vcpu_set_simd_fp_reg", code)
    }

    /// Reads a system register.
    pub fn sys_reg(&self, reg: SysReg) -> Result<u64, Error> {
        let mut value = 0;
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        // `value` is valid for writes.
        let code = unsafe { sys::hv_vcpu_get_sys_reg(self.id, reg.0, &mut value) };
        check("hv_vcpu_get_sys_reg", code)?;
        Ok(value)
    }

    /// Writes a system register.
    pub fn set_sys_reg(&mut self, reg: SysReg, value: u64) -> Result<(), Error> {
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        let code = unsafe { sys::hv_vcpu_set_sys_reg(self.id, reg.0, value) };
        check("hv_vcpu_set_sys_reg", code)
    }

    /// Runs the guest until the next exit to the host.
    pub fn run(&mut self) -> Result<Exit, Error> {
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send.
        let code = unsafe { sys::hv_vcpu_run(self.id) };
        check("hv_vcpu_run", code)?;
        // SAFETY: hv_vcpu_create gave this pointer. The exit information
        // stays valid while the vCPU exists, and hv_vcpu_run wrote it on this
        // thread before it returned.
        let exit = unsafe { ptr::read(self.exit.as_ptr()) };
        Ok(Exit::from(exit))
    }
}

impl Drop for Vcpu<'_> {
    fn drop(&mut self) {
        // SAFETY: the vCPU belongs to this thread, because Vcpu is not Send,
        // as hv_vcpu_destroy requires.
        let code = unsafe { sys::hv_vcpu_destroy(self.id) };
        if let Err(error) = check("hv_vcpu_destroy", code) {
            eprintln!("smac: {error}");
        }
    }
}

/// Calls `hv_vcpu_set_simd_fp_reg(vcpu, reg, *value)`. The value argument
/// is a vector, which the AArch64 procedure call standard passes in V0, and
/// Rust cannot pass a vector to a foreign function, so this loads Q0 and
/// calls the function in inline assembly.
///
/// # Safety
///
/// `vcpu` must be a vCPU of this thread.
unsafe fn set_simd_fp_reg(
    vcpu: sys::hv_vcpu_t,
    reg: sys::hv_simd_fp_reg_t,
    value: &sys::hv_simd_fp_uchar16_t,
) -> sys::hv_return_t {
    let code: u64;
    // SAFETY: the call follows the C calling convention: X0 is the vCPU,
    // W1 the register and V0 the value; clobber_abi("C") gives the
    // compiler the registers that the call can change, X30 with them; SP
    // stays 16-byte aligned, because the assembly does not change it. The
    // caller guarantees that the vCPU belongs to this thread.
    unsafe {
        std::arch::asm!(
            "ldr q0, [{value}]",
            "bl {function}",
            value = in(reg) value,
            function = sym sys::hv_vcpu_set_simd_fp_reg_symbol,
            inout("x0") vcpu => code,
            in("x1") u64::from(reg),
            clobber_abi("C"),
        );
    }
    code as sys::hv_return_t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit(reason: u32, syndrome: u64) -> sys::hv_vcpu_exit_t {
        sys::hv_vcpu_exit_t {
            reason,
            exception: sys::hv_vcpu_exit_exception_t {
                syndrome,
                virtual_address: 0x10,
                physical_address: 0x20,
            },
        }
    }

    #[test]
    fn converts_exit_reasons() {
        assert_eq!(Exit::from(exit(0, 0)), Exit::Canceled);
        assert_eq!(
            Exit::from(exit(1, 0x5a00_0001)),
            Exit::Exception {
                syndrome: Syndrome(0x5a00_0001),
                virtual_address: 0x10,
                physical_address: 0x20,
            }
        );
        assert_eq!(Exit::from(exit(2, 0)), Exit::VtimerActivated);
        // HV_EXIT_REASON_UNKNOWN
        assert_eq!(Exit::from(exit(3, 0)), Exit::Unknown { reason: 3 });
        assert_eq!(Exit::from(exit(9, 0)), Exit::Unknown { reason: 9 });
    }

    #[test]
    fn register_names() {
        assert_eq!(format!("{:?}", Reg::x(0)), "X0");
        assert_eq!(format!("{:?}", Reg::x(30)), "X30");
        assert_eq!(format!("{:?}", Reg::PC), "PC");
        assert_eq!(format!("{:?}", Reg::CPSR), "CPSR");
    }

    #[test]
    fn system_register_names() {
        assert_eq!(format!("{:?}", SysReg::SCTLR_EL1), "SCTLR_EL1");
        assert_eq!(format!("{:?}", SysReg::VBAR_EL1), "VBAR_EL1");
        assert_eq!(format!("{:?}", SysReg(0xc684)), "SysReg(0xc684)");
    }

    #[test]
    #[should_panic(expected = "X0 to X30")]
    fn x31_is_not_a_register() {
        Reg::x(31);
    }
}
