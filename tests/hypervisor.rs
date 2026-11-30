// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the Hypervisor.framework wrappers. Each test needs a VM, so the
//! tests are in the module `needs_vm`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod needs_vm {
    use std::sync::{Mutex, MutexGuard};

    use smac::hv::{
        Control, Error, Exit, GuestMemory, HostCallHandler, PAGE_SIZE, Permissions, Reg, Vcpu, Vm,
        run_until_stop,
    };
    use smac::syndrome::EC_HVC64;

    const IPA: u64 = 0x4000_0000;

    /// EL1h with D, A, I and F masked: the state that the guest programs in
    /// these tests run in.
    const CPSR_EL1H: u64 = 0x3c5;

    /// EL2h, which a guest cannot use: the VM has no EL2.
    const CPSR_EL2H: u64 = 0x3c9;

    /// HV_ILLEGAL_GUEST_STATE in arm64/hv/hv_kern_types.h.
    const HV_ILLEGAL_GUEST_STATE: u32 = 0xfae9_4004;

    // Guest instructions. Each word was checked with clang -c and otool -tv.
    const MOVZ_X0_1: u32 = 0xd280_0020; // movz x0, #1
    const MOVZ_X0_2: u32 = 0xd280_0040; // movz x0, #2
    const STR_X0_X1: u32 = 0xf900_0020; // str x0, [x1]
    const LDR_X2_X1_8: u32 = 0xf940_0422; // ldr x2, [x1, #8]
    const HVC_0: u32 = 0xd400_0002; // hvc #0
    const HVC_1: u32 = 0xd400_0022; // hvc #1
    const HVC_5: u32 = 0xd400_00a2; // hvc #5
    const MSR_CNTV_CVAL_EL0_XZR: u32 = 0xd51b_e35f; // msr cntv_cval_el0, xzr
    const MSR_CNTV_CTL_EL0_X0: u32 = 0xd51b_e320; // msr cntv_ctl_el0, x0
    const ISB: u32 = 0xd503_3fdf; // isb
    const B_SELF: u32 = 0x1400_0000; // b .

    /// The guest program of milestone 1.
    const COUNTING_LOOP: [u32; 6] = [
        0xd280_0020, // movz x0, #1
        0xd400_0022, // hvc #1      ; the host records x0
        0x8b00_0000, // add x0, x0, x0
        0xf104_001f, // cmp x0, #256
        0x54ff_ffa1, // b.ne        ; back to the hvc #1
        0xd400_0002, // hvc #0      ; the host stops
    ];

    fn read_write_execute() -> Permissions {
        Permissions::READ | Permissions::WRITE | Permissions::EXECUTE
    }

    /// Hypervisor.framework allows one VM for each process, and the tests in
    /// this file run in one process. A test holds this lock while it has a VM.
    static ONE_VM: Mutex<()> = Mutex::new(());

    fn bytes(program: &[u32]) -> Vec<u8> {
        program.iter().flat_map(|word| word.to_le_bytes()).collect()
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
    fn guest_runs_code_from_guest_memory() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let permissions = Permissions::READ | Permissions::EXECUTE;
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, permissions).unwrap();
        memory.write(IPA, &bytes(&[HVC_1])).unwrap();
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
        let program = bytes(&[STR_X0_X1, LDR_X2_X1_8, HVC_0]);
        let data = IPA + 0x100;
        let mut vcpu = Vcpu::new(&vm).unwrap();
        vcpu.set_reg(Reg::x(0), 0x1122_3344_5566_7788).unwrap();
        vcpu.set_reg(Reg::x(1), data).unwrap();

        // Without write permission, the store is a data abort (EC 0x24).
        let permissions = Permissions::READ | Permissions::EXECUTE;
        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, permissions).unwrap();
        memory.write(IPA, &program).unwrap();
        assert_eq!(exception(run_at_ipa(&mut vcpu)), (0x24, data));
        drop(memory);

        let mut memory = GuestMemory::new(&vm, IPA, PAGE_SIZE, read_write_execute()).unwrap();
        memory.write(IPA, &program).unwrap();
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
                ([MOVZ_X0_1, HVC_0], 1)
            } else {
                ([MOVZ_X0_2, HVC_0], 2)
            };
            memory.write(IPA, &bytes(&program)).unwrap();
            assert_eq!(exception(run_at_ipa(&mut vcpu)).0, EC_HVC64);
            assert_eq!(vcpu.reg(Reg::x(0)).unwrap(), expected, "run {run}");
        }
    }

    /// Records X0 at each `hvc #1` and stops at `hvc #0`.
    #[derive(Default)]
    struct Recorder {
        values: Vec<u64>,
    }

    impl HostCallHandler for Recorder {
        fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
            match immediate {
                0 => Ok(Control::Stop),
                1 => {
                    self.values.push(vcpu.reg(Reg::x(0))?);
                    Ok(Control::Continue)
                }
                _ => Err(Error::UnimplementedHostCall { immediate }),
            }
        }
    }

    /// Maps one read, write and execute page at IPA with the program in it,
    /// and makes a vCPU that starts at IPA in EL1h with the MMU off.
    fn boot<'vm>(vm: &'vm Vm, program: &[u32]) -> (GuestMemory<'vm>, Vcpu<'vm>) {
        let mut memory = GuestMemory::new(vm, IPA, PAGE_SIZE, read_write_execute()).unwrap();
        memory.write(IPA, &bytes(program)).unwrap();
        let mut vcpu = Vcpu::new(vm).unwrap();
        vcpu.set_reg(Reg::PC, IPA).unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H).unwrap();
        (memory, vcpu)
    }

    #[test]
    fn counting_loop_records_powers_of_two() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, &COUNTING_LOOP);
        let mut recorder = Recorder::default();
        run_until_stop(&mut vcpu, &mut recorder).unwrap();
        assert_eq!(recorder.values, [1, 2, 4, 8, 16, 32, 64, 128]);
        assert_eq!(vcpu.reg(Reg::x(0)).unwrap(), 256);
    }

    #[test]
    fn unknown_host_call_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, &[HVC_5]);
        let error = run_until_stop(&mut vcpu, &mut Recorder::default()).unwrap_err();
        assert_eq!(error, Error::UnimplementedHostCall { immediate: 5 });
    }

    #[test]
    fn other_exception_is_an_error_with_class_syndrome_and_pc() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let (_memory, mut vcpu) = boot(&vm, &COUNTING_LOOP);
        // Nothing is mapped here, so the instruction fetch faults.
        let unmapped = IPA + PAGE_SIZE as u64;
        vcpu.set_reg(Reg::PC, unmapped).unwrap();
        let error = run_until_stop(&mut vcpu, &mut Recorder::default()).unwrap_err();
        let Error::Exception {
            class,
            syndrome,
            pc,
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        // EC 0x20: instruction abort from a lower exception level.
        assert_eq!(class, 0x20, "{error}");
        assert_eq!((syndrome >> 26) & 0x3f, 0x20);
        assert_eq!(pc, unmapped);
    }

    #[test]
    fn timer_exit_is_an_error() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        // The compare value 0 is in the past, so the virtual timer fires as
        // soon as the guest enables it. Then the guest waits in a loop.
        let program = [
            MSR_CNTV_CVAL_EL0_XZR,
            MOVZ_X0_1,
            MSR_CNTV_CTL_EL0_X0,
            ISB,
            B_SELF,
        ];
        let (_memory, mut vcpu) = boot(&vm, &program);
        let error = run_until_stop(&mut vcpu, &mut Recorder::default()).unwrap_err();
        let Error::UnexpectedExit {
            exit: Exit::VtimerActivated,
            pc,
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        assert!((IPA..IPA + 20).contains(&pc), "{error}");
    }
}
