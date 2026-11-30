// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the Hypervisor.framework wrappers. Each test needs a VM, so the
//! tests are in the module `needs_vm`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod needs_vm {
    use std::sync::{Mutex, MutexGuard};

    use smac::hv::{Error, Exit, Reg, Vcpu, Vm};

    const IPA: u64 = 0x4000_0000;

    /// EL1h with D, A, I and F masked: the state that the guest programs in
    /// these tests run in.
    const CPSR_EL1H: u64 = 0x3c5;

    /// EL2h, which a guest cannot use: the VM has no EL2.
    const CPSR_EL2H: u64 = 0x3c9;

    /// HV_ILLEGAL_GUEST_STATE in arm64/hv/hv_kern_types.h.
    const HV_ILLEGAL_GUEST_STATE: u32 = 0xfae9_4004;

    /// Hypervisor.framework allows one VM for each process, and the tests in
    /// this file run in one process. A test holds this lock while it has a VM.
    static ONE_VM: Mutex<()> = Mutex::new(());

    fn one_vm() -> MutexGuard<'static, ()> {
        ONE_VM
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn creates_and_destroys_vm() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        drop(vm);
        // The second VM can exist only if the first one was destroyed.
        let vm = Vm::new().unwrap();
        drop(vm);
    }

    #[test]
    fn second_vm_is_an_error() {
        let _lock = one_vm();
        let _vm = Vm::new().unwrap();
        assert_eq!(Vm::new().unwrap_err(), Error::VmExists);
    }

    #[test]
    fn vcpu_registers_read_back_writes() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        for n in 0..=30 {
            vcpu.set_reg(Reg::x(n), 0x1000 + u64::from(n)).unwrap();
        }
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        for n in 0..=30 {
            assert_eq!(vcpu.reg(Reg::x(n)).unwrap(), 0x1000 + u64::from(n));
        }
        assert_eq!(vcpu.reg(Reg::PC).unwrap(), IPA);
        assert_eq!(vcpu.reg(Reg::CPSR).unwrap(), CPSR_EL1H);
    }

    #[test]
    fn second_vcpu_on_a_thread_is_a_hypervisor_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let _first = Vcpu::new(&vm).unwrap();
        let error = Vcpu::new(&vm).unwrap_err();
        assert!(
            matches!(
                error,
                Error::Hv {
                    call: "hv_vcpu_create",
                    ..
                }
            ),
            "unexpected result: {error}"
        );
    }

    #[test]
    fn vcpu_can_be_created_again_after_drop() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        drop(Vcpu::new(&vm).unwrap());
        // This fails unless the drop destroyed the first vCPU of this thread.
        Vcpu::new(&vm).unwrap();
    }

    #[test]
    fn run_returns_exception_for_fetch_from_unmapped_ipa() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        // Nothing is mapped, so the first instruction fetch faults.
        let mut vcpu = Vcpu::new(&vm).unwrap();
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        let exit = vcpu.run().unwrap();
        let Exit::Exception {
            syndrome,
            physical_address,
            ..
        } = exit
        else {
            panic!("unexpected exit: {exit:?}");
        };
        // EC 0x20: instruction abort from a lower exception level.
        assert_eq!(syndrome.exception_class(), 0x20, "{exit:?}");
        assert_eq!(physical_address, IPA);
        assert_eq!(vcpu.reg(Reg::PC).unwrap(), IPA);
    }

    #[test]
    fn run_returns_hypervisor_error_for_illegal_state() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL2H).unwrap();
        let error = vcpu.run().unwrap_err();
        assert!(
            matches!(error, Error::Hv { call: "hv_vcpu_run", code } if code as u32 == HV_ILLEGAL_GUEST_STATE),
            "unexpected result: {error}"
        );
    }
}
