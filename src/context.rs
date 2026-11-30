// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The EL0 state of a guest thread. The kernel saves it from a vCPU and
//! loads it into a vCPU when it switches threads. After an exception from
//! EL0, the vCPU is at EL1: ELR_EL1 holds the address where the thread
//! continues, and SPSR_EL1 its PSTATE (`save`). A core that stops a thread
//! at EL0 for a preemption finds them in PC and CPSR (`save_at_el0`).
//! `load` writes them to ELR_EL1 and SPSR_EL1, for the `eret` that enters
//! the thread.

use crate::boot::SPSR_EL0T;
use crate::hv::{Error, Reg, SysReg, Vcpu};

/// The registers of a thread at EL0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadContext {
    pub x: [u64; 31],
    /// SP_EL0.
    pub sp: u64,
    /// Where the thread continues at EL0.
    pub pc: u64,
    /// The PSTATE of the thread at EL0.
    pub pstate: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    /// Q0 to Q31.
    pub q: [u128; 32],
}

impl ThreadContext {
    /// The context of a new thread: it starts at `entry` with `argument` in
    /// X0, the stack pointer `stack_top`, TPIDRRO_EL0 `tls`, and zero in the
    /// other registers.
    pub fn new(entry: u64, argument: u64, stack_top: u64, tls: u64) -> ThreadContext {
        let mut x = [0; 31];
        x[0] = argument;
        ThreadContext {
            x,
            sp: stack_top,
            pc: entry,
            pstate: SPSR_EL0T,
            tpidr_el0: 0,
            tpidrro_el0: tls,
            fpcr: 0,
            fpsr: 0,
            q: [0; 32],
        }
    }

    /// Reads the context of the thread that `vcpu` holds.
    pub fn save(vcpu: &Vcpu<'_>) -> Result<ThreadContext, Error> {
        let mut x = [0; 31];
        for (n, value) in (0..).zip(x.iter_mut()) {
            *value = vcpu.reg(Reg::x(n))?;
        }
        let mut q = [0; 32];
        for (n, value) in (0..).zip(q.iter_mut()) {
            *value = vcpu.simd_fp_reg(n)?;
        }
        Ok(ThreadContext {
            x,
            sp: vcpu.sys_reg(SysReg::SP_EL0)?,
            pc: vcpu.sys_reg(SysReg::ELR_EL1)?,
            pstate: vcpu.sys_reg(SysReg::SPSR_EL1)?,
            tpidr_el0: vcpu.sys_reg(SysReg::TPIDR_EL0)?,
            tpidrro_el0: vcpu.sys_reg(SysReg::TPIDRRO_EL0)?,
            fpcr: vcpu.reg(Reg::FPCR)?,
            fpsr: vcpu.reg(Reg::FPSR)?,
            q,
        })
    }

    /// Reads the context of a thread that `vcpu` runs at EL0: PC and CPSR
    /// hold its address and PSTATE, not ELR_EL1 and SPSR_EL1.
    pub fn save_at_el0(vcpu: &Vcpu<'_>) -> Result<ThreadContext, Error> {
        let mut context = ThreadContext::save(vcpu)?;
        context.pc = vcpu.reg(Reg::PC)?;
        context.pstate = vcpu.reg(Reg::CPSR)?;
        Ok(context)
    }

    /// Writes the context into `vcpu`. The next `eret` at EL1 enters the
    /// thread.
    pub fn load(&self, vcpu: &mut Vcpu<'_>) -> Result<(), Error> {
        for (n, value) in (0..).zip(self.x) {
            vcpu.set_reg(Reg::x(n), value)?;
        }
        for (n, value) in (0..).zip(self.q) {
            vcpu.set_simd_fp_reg(n, value)?;
        }
        vcpu.set_sys_reg(SysReg::SP_EL0, self.sp)?;
        vcpu.set_sys_reg(SysReg::ELR_EL1, self.pc)?;
        vcpu.set_sys_reg(SysReg::SPSR_EL1, self.pstate)?;
        vcpu.set_sys_reg(SysReg::TPIDR_EL0, self.tpidr_el0)?;
        vcpu.set_sys_reg(SysReg::TPIDRRO_EL0, self.tpidrro_el0)?;
        vcpu.set_reg(Reg::FPCR, self.fpcr)?;
        vcpu.set_reg(Reg::FPSR, self.fpsr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_thread_starts_at_its_entry_with_its_argument() {
        let context = ThreadContext::new(
            /* entry= */ 0x1000, /* argument= */ 0x2000, /* stack_top= */ 0x3000,
            /* tls= */ 0x4000,
        );
        assert_eq!(
            (context.pc, context.sp, context.tpidrro_el0),
            (0x1000, 0x3000, 0x4000)
        );
        assert_eq!(context.x[0], 0x2000);
        assert!(context.x[1..].iter().all(|&x| x == 0));
        assert_eq!(context.pstate, 0);
    }
}
