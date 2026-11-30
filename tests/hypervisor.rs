// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the Hypervisor.framework wrappers. Each test needs a VM, so the
//! tests are in the module `needs_vm`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

mod needs_vm {
    use smac::context::ThreadContext;
    use smac::cores::preemption_context;
    use smac::hv::{
        Control, Error, Exit, GuestMemory, HostCallHandler, PAGE_SIZE, Permissions, Reg, SysReg,
        Vcpu, Vm, run_until_stop,
    };
    use smac::process::{EXCEPTION_RETURN, TLB_FLUSH_RETURN};
    use smac::syndrome::EC_HVC64;

    use super::common::{guest_program, one_vm, resident_bytes};

    const IPA: u64 = 0x4000_0000;

    /// EL1h with D, A, I and F masked: the state that the guest programs in
    /// these tests run in.
    const CPSR_EL1H: u64 = 0x3c5;

    /// EL2h, which a guest cannot use: the VM has no EL2.
    const CPSR_EL2H: u64 = 0x3c9;

    /// HV_ILLEGAL_GUEST_STATE in arm64/hv/hv_kern_types.h.
    const HV_ILLEGAL_GUEST_STATE: u32 = 0xfae9_4004;

    guest_program!(
        system_registers,
        "    mrs x0, mair_el1",
        "    mrs x1, vbar_el1",
        "    mrs x2, ttbr0_el1",
        "    mrs x3, tcr_el1",
        "    mrs x4, sctlr_el1",
        "    msr far_el1, x5",
        "    msr esr_el1, x6",
        "    msr elr_el1, x7",
        "    hvc #0",
    );
    // Waits 10 seconds by the virtual counter, then stops. A test that
    // cancels this guest fails, and does not hang, if the cancel does not
    // work.
    guest_program!(
        wait_10_seconds,
        "    mrs  x1, cntfrq_el0",
        "    movz x2, #10",
        "    mul  x1, x1, x2",
        "    mrs  x2, cntvct_el0",
        "    add  x1, x1, x2",
        "1:  mrs  x2, cntvct_el0",
        "    cmp  x2, x1",
        "    b.lo 1b",
        "    hvc  #0",
    );
    // Copies Q5 to X0 and X1, sets Q6 from X2 and X3, and stops.
    guest_program!(
        simd_registers,
        "    fmov x0, d5",
        "    mov  x1, v5.d[1]",
        "    fmov d6, x2",
        "    mov  v6.d[1], x3",
        "    hvc  #1",
    );

    guest_program!(hvc_1, "hvc #1");
    guest_program!(hvc_5, "hvc #5");
    guest_program!(hvc_0, "hvc #0");
    guest_program!(set_x0_to_1, "movz x0, #1", "hvc #0");
    guest_program!(set_x0_to_2, "movz x0, #2", "hvc #0");
    guest_program!(
        store_then_load,
        "str x0, [x1]",
        "ldr x2, [x1, #8]",
        "hvc #0"
    );
    // The compare value 0 is in the past, so the virtual timer fires as soon
    // as the guest enables it. Then the guest waits in a loop.
    guest_program!(
        enable_timer_then_wait,
        "    msr cntv_cval_el0, xzr",
        "    movz x0, #1",
        "    msr cntv_ctl_el0, x0",
        "    isb",
        "1:  b 1b",
    );

    fn read_write_execute() -> Permissions {
        Permissions::READ | Permissions::WRITE | Permissions::EXECUTE
    }

    /// Runs the vCPU from IPA in EL1h until the next exit.
    fn run_at_ipa(vcpu: &mut Vcpu<'_>) -> Exit {
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        vcpu.run().unwrap()
    }

    /// The exception class and the IPA of an exception exit.
    fn exception(exit: Exit) -> (u8, u64) {
        match exit {
            Exit::Exception {
                syndrome,
                physical_address,
                ..
            } => (syndrome.exception_class(), physical_address),
            _ => panic!("unexpected exit: {exit:?}"),
        }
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

    #[test]
    fn guest_memory_reads_back_writes() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, Permissions::READ).unwrap();
        assert_eq!((memory.ipa(), memory.size()), (IPA, PAGE_SIZE));
        memory.write(IPA + 0x10, &[1, 2, 3, 4]).unwrap();
        let mut bytes = [0xff; 6];
        memory.read(IPA + 0xf, &mut bytes).unwrap();
        // New memory is zero.
        assert_eq!(bytes, [0, 1, 2, 3, 4, 0]);
    }

    #[test]
    fn guest_memory_access_outside_the_mapping_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, Permissions::READ).unwrap();
        let end = IPA + PAGE_SIZE as u64;
        assert_eq!(
            memory.write(end - 1, &[0, 0]),
            Err(Error::OutOfRange {
                ipa: end - 1,
                len: 2
            })
        );
        assert_eq!(
            memory.read(IPA - 4, &mut [0; 4]),
            Err(Error::OutOfRange {
                ipa: IPA - 4,
                len: 4
            })
        );
    }

    #[test]
    fn memory_that_the_guest_cannot_execute_takes_host_pages_only_when_used() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let size = 256 << 20;
        let before = resident_bytes();
        let read_write = Permissions::READ | Permissions::WRITE;
        let mut memory = GuestMemory::new(&vm, IPA, size, read_write).unwrap();
        memory.write(IPA + size as u64 - 4, &[1, 2, 3, 4]).unwrap();
        let more = resident_bytes().saturating_sub(before);
        assert!(more < 64 << 20, "{} MiB more resident memory", more >> 20);
    }

    #[test]
    fn unaligned_mapping_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let error = GuestMemory::new(&vm, IPA + 0x1000, PAGE_SIZE, Permissions::READ).unwrap_err();
        assert_eq!(
            error,
            Error::BadMapping {
                ipa: IPA + 0x1000,
                size: PAGE_SIZE
            }
        );
    }

    #[test]
    fn overlapping_mapping_is_a_hypervisor_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let _first = GuestMemory::new(&vm, IPA, 2 * PAGE_SIZE, Permissions::READ).unwrap();
        let second = GuestMemory::new(&vm, IPA + PAGE_SIZE as u64, PAGE_SIZE, Permissions::READ);
        let error = second.unwrap_err();
        assert!(
            matches!(
                error,
                Error::Hv {
                    call: "hv_vm_map",
                    ..
                }
            ),
            "unexpected result: {error}"
        );
    }

    #[test]
    fn dropped_memory_can_be_mapped_again() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        drop(GuestMemory::new(&vm, IPA, 2 * PAGE_SIZE, Permissions::READ).unwrap());
        // These maps fail unless the drop unmapped both pages.
        let second_page = IPA + PAGE_SIZE as u64;
        let _first = GuestMemory::new(&vm, IPA, PAGE_SIZE, Permissions::READ).unwrap();
        let _second = GuestMemory::new(&vm, second_page, PAGE_SIZE, Permissions::READ).unwrap();
    }

    #[test]
    fn simd_fp_registers_and_tpidr_el0_read_back_writes() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        let value = |n: u8| {
            u128::from(n) << 120 | 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00 | u128::from(n)
        };
        for n in 0..=31 {
            vcpu.set_simd_fp_reg(n, value(n)).unwrap();
        }
        for n in 0..=31 {
            assert_eq!(vcpu.simd_fp_reg(n).unwrap(), value(n), "Q{n}");
        }
        // FPCR: the FZ bit (24). FPSR: the IOC bit (0).
        vcpu.set_reg(Reg::FPCR, 1 << 24).unwrap();
        vcpu.set_reg(Reg::FPSR, 1).unwrap();
        vcpu.set_sys_reg(SysReg::TPIDR_EL0, 0x1234_5678).unwrap();
        assert_eq!(vcpu.reg(Reg::FPCR).unwrap(), 1 << 24);
        assert_eq!(vcpu.reg(Reg::FPSR).unwrap(), 1);
        assert_eq!(vcpu.sys_reg(SysReg::TPIDR_EL0).unwrap(), 0x1234_5678);
    }

    /// The guest sees the Q register that the host set, and the host sees
    /// the one that the guest set.
    #[test]
    fn guest_and_host_see_the_same_simd_registers() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let permissions = Permissions::READ | Permissions::EXECUTE;
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, permissions).unwrap();
        memory.write(IPA, simd_registers()).unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        // CPACR_EL1.FPEN = 0b11: FP and SIMD do not trap at EL1.
        vcpu.set_sys_reg(SysReg::CPACR_EL1, 0b11 << 20).unwrap();
        vcpu.set_simd_fp_reg(5, 0xaaaa_bbbb_cccc_dddd_1111_2222_3333_4444)
            .unwrap();
        vcpu.set_reg(Reg::x(2), 0x5555_6666_7777_8888).unwrap();
        vcpu.set_reg(Reg::x(3), 0x9999_0000_eeee_ffff).unwrap();
        let exit = run_at_ipa(&mut vcpu);
        assert!(matches!(exit, Exit::Exception { .. }), "{exit:?}");
        assert_eq!(vcpu.reg(Reg::x(0)).unwrap(), 0x1111_2222_3333_4444);
        assert_eq!(vcpu.reg(Reg::x(1)).unwrap(), 0xaaaa_bbbb_cccc_dddd);
        assert_eq!(
            vcpu.simd_fp_reg(6).unwrap(),
            0x9999_0000_eeee_ffff_5555_6666_7777_8888
        );
    }

    /// Each field of a thread context goes to its own register: a saved
    /// context is the loaded one.
    #[test]
    fn thread_context_save_gives_what_load_wrote() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        let mut context = ThreadContext::new(
            /* entry= */ 0x1000_0000,
            /* argument= */ 1,
            /* stack_top= */ 0x2000_0000,
            /* tls= */ 0x3000_0000,
        );
        for (n, x) in (0..).zip(context.x.iter_mut()) {
            *x = 0x100 + n;
        }
        for (n, q) in (0..).zip(context.q.iter_mut()) {
            *q = u128::MAX - n;
        }
        context.tpidr_el0 = 0x4000_0000;
        // EL0t with the N flag; FPCR with FZ; FPSR with IOC.
        context.pstate = 1 << 31;
        context.fpcr = 1 << 24;
        context.fpsr = 1;
        context.load(&mut vcpu).unwrap();
        assert_eq!(ThreadContext::save(&vcpu).unwrap(), context);
    }

    /// Where a core can take a thread off its vCPU for a preemption: at
    /// EL0 with PC and CPSR, and at EL1 with ELR_EL1 and SPSR_EL1 at the
    /// `eret` after an exception from EL0 or in the TLB flush code. At the
    /// `hvc` of the vector entry, before the host handled the exception,
    /// it cannot.
    #[test]
    fn preemption_context_depends_on_where_the_vcpu_is() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        // EL0t with the Z and C flags.
        let el0_flags = 0x6000_0000;
        vcpu.set_sys_reg(SysReg::ELR_EL1, 0x2000).unwrap();
        vcpu.set_sys_reg(SysReg::SPSR_EL1, 1 << 31).unwrap();
        vcpu.set_reg(Reg::PC, 0x1000).unwrap();
        vcpu.set_reg(Reg::CPSR, el0_flags).unwrap();
        let context = preemption_context(&vcpu).unwrap().unwrap();
        assert_eq!((context.pc, context.pstate), (0x1000, el0_flags));
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        for pc in [EXCEPTION_RETURN, TLB_FLUSH_RETURN, TLB_FLUSH_RETURN + 12] {
            vcpu.set_reg(Reg::PC, pc).unwrap();
            let context = preemption_context(&vcpu).unwrap().unwrap();
            assert_eq!((context.pc, context.pstate), (0x2000, 1 << 31), "{pc:#x}");
        }
        vcpu.set_reg(Reg::PC, EXCEPTION_RETURN - 4).unwrap();
        assert_eq!(preemption_context(&vcpu).unwrap(), None);
    }

    #[test]
    fn guest_runs_code_from_guest_memory() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let permissions = Permissions::READ | Permissions::EXECUTE;
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, permissions).unwrap();
        memory.write(IPA, hvc_1()).unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        let exit = run_at_ipa(&mut vcpu);
        let Exit::Exception { syndrome, .. } = exit else {
            panic!("unexpected exit: {exit:?}");
        };
        assert_eq!(syndrome.exception_class(), EC_HVC64);
        assert_eq!(syndrome.hvc_immediate(), Some(1));
        // After an HVC exit, PC already points to the next instruction.
        assert_eq!(vcpu.reg(Reg::PC).unwrap(), IPA + 4);
    }

    #[test]
    fn guest_store_needs_write_permission() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let program = store_then_load();
        let data = IPA + 0x100;
        let mut vcpu = Vcpu::new(&vm).unwrap();
        vcpu.set_reg(Reg::x(0), 0x1122_3344_5566_7788).unwrap();
        vcpu.set_reg(Reg::x(1), data).unwrap();

        // Without write permission, the store is a data abort (EC 0x24).
        let permissions = Permissions::READ | Permissions::EXECUTE;
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, permissions).unwrap();
        memory.write(IPA, program).unwrap();
        assert_eq!(exception(run_at_ipa(&mut vcpu)), (0x24, data));
        drop(memory);

        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, read_write_execute()).unwrap();
        memory.write(IPA, program).unwrap();
        memory
            .write(data + 8, &0xa5a5_0000_0000_5a5a_u64.to_le_bytes())
            .unwrap();
        assert_eq!(exception(run_at_ipa(&mut vcpu)).0, EC_HVC64);
        let mut stored = [0; 8];
        memory.read(data, &mut stored).unwrap();
        assert_eq!(u64::from_le_bytes(stored), 0x1122_3344_5566_7788);
        assert_eq!(vcpu.reg(Reg::x(2)).unwrap(), 0xa5a5_0000_0000_5a5a);
    }

    #[test]
    fn guest_runs_code_that_the_host_rewrote() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, read_write_execute()).unwrap();
        let mut vcpu = Vcpu::new(&vm).unwrap();
        // Without an instruction cache invalidation, almost every rewrite
        // runs the old code.
        for run in 0..16 {
            let (program, expected) = if run % 2 == 0 {
                (set_x0_to_1(), 1)
            } else {
                (set_x0_to_2(), 2)
            };
            memory.write(IPA, program).unwrap();
            assert_eq!(exception(run_at_ipa(&mut vcpu)).0, EC_HVC64);
            assert_eq!(vcpu.reg(Reg::x(0)).unwrap(), expected, "run {run}");
        }
    }

    /// Stops at `hvc #0`. Other host calls are not implemented.
    struct StopAtHvc0Only;

    impl HostCallHandler for StopAtHvc0Only {
        fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
            match immediate {
                0 => Ok(Control::Stop),
                _ => Err(Error::UnimplementedHostCall { immediate }),
            }
        }
    }

    /// Maps one read, write and execute page at IPA with the program in it,
    /// and makes a vCPU that starts at IPA in EL1h with the MMU off.
    fn boot<'vm>(vm: &'vm Vm, program: &[u8]) -> (GuestMemory<'vm>, Vcpu<'vm>) {
        let mut memory = GuestMemory::new(vm, IPA, PAGE_SIZE, read_write_execute()).unwrap();
        memory.write(IPA, program).unwrap();
        let mut vcpu = Vcpu::new(vm).unwrap();
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        (memory, vcpu)
    }

    #[test]
    fn unknown_host_call_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, hvc_5());
        let error = run_until_stop(&mut vcpu, &mut StopAtHvc0Only).unwrap_err();
        assert_eq!(error, Error::UnimplementedHostCall { immediate: 5 });
    }

    #[test]
    fn other_exception_is_an_error_with_class_syndrome_and_pc() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, hvc_0());
        // Nothing is mapped here, so the instruction fetch faults.
        let unmapped = IPA + PAGE_SIZE as u64;
        vcpu.set_reg(Reg::PC, unmapped).unwrap();
        let error = run_until_stop(&mut vcpu, &mut StopAtHvc0Only).unwrap_err();
        let Error::Exception {
            class,
            syndrome,
            pc,
            virtual_address,
            physical_address,
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        // EC 0x20: instruction abort from a lower exception level.
        assert_eq!(class, 0x20, "{error}");
        assert_eq!((syndrome >> 26) & 0x3f, 0x20);
        assert_eq!(pc, unmapped);
        assert_eq!((virtual_address, physical_address), (unmapped, unmapped));
    }

    #[test]
    fn timer_exit_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, enable_timer_then_wait());
        let error = run_until_stop(&mut vcpu, &mut StopAtHvc0Only).unwrap_err();
        let Error::UnexpectedExit {
            exit: Exit::VtimerActivated,
            pc,
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        let end = IPA + enable_timer_then_wait().len() as u64;
        assert!((IPA..end).contains(&pc), "{error}");
    }

    #[test]
    fn host_and_guest_see_the_same_system_registers() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, system_registers());
        // The MMU stays off, so these values change nothing for this guest.
        let written = [
            (SysReg::MAIR_EL1, 0x0044_00ff),
            (SysReg::VBAR_EL1, 0x4000_0800),
            (SysReg::TTBR0_EL1, 0x4001_0000),
            (SysReg::TCR_EL1, 0x1_8080_3519),
        ];
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, 0x30d0_0800).unwrap();
        for (reg, value) in written {
            vcpu.set_sys_reg(reg, value).unwrap();
            assert_eq!(vcpu.sys_reg(reg).unwrap(), value, "{reg:?}");
        }
        for (n, value) in [(5, 0x4000_1234), (6, 0x9600_0007), (7, 0x4000_0008)] {
            vcpu.set_reg(Reg::x(n), value).unwrap();
        }
        run_until_stop(&mut vcpu, &mut StopAtHvc0Only).unwrap();
        for (n, (reg, value)) in (0..).zip(written) {
            assert_eq!(vcpu.reg(Reg::x(n)).unwrap(), value, "guest {reg:?}");
        }
        // The Armv8.0 RES1 bits with the MMU off. Hypervisor.framework also
        // sets bits 7 and 8 (RES1 without AArch32 at EL0), so compare with
        // a mask.
        assert_eq!(vcpu.reg(Reg::x(4)).unwrap() & 0x30d0_0801, 0x30d0_0800);
        assert_eq!(vcpu.sys_reg(SysReg::FAR_EL1).unwrap(), 0x4000_1234);
        assert_eq!(vcpu.sys_reg(SysReg::ESR_EL1).unwrap(), 0x9600_0007);
        assert_eq!(vcpu.sys_reg(SysReg::ELR_EL1).unwrap(), 0x4000_0008);
    }

    #[test]
    fn canceler_stops_a_running_vcpu_from_another_thread() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, wait_10_seconds());
        let canceler = vcpu.canceler();
        let exit = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                canceler.cancel().unwrap();
            });
            vcpu.run().unwrap()
        });
        assert_eq!(exit, Exit::Canceled);
        let end = IPA + wait_10_seconds().len() as u64;
        assert!((IPA..end).contains(&vcpu.reg(Reg::PC).unwrap()));
    }

    #[test]
    fn cancel_before_run_makes_the_next_run_return() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, wait_10_seconds());
        vcpu.canceler().cancel().unwrap();
        assert_eq!(vcpu.run().unwrap(), Exit::Canceled);
    }
}
