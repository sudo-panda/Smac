// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Guest test programs, written in assembly with `guest_program!`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use common::guest_program;

guest_program!(
    counting_loop,
    "    movz x0, #1",
    "1:  hvc  #1        // the host records x0",
    "    add  x0, x0, x0",
    "    cmp  x0, #256",
    "    b.ne 1b",
    "    hvc  #0        // the host stops",
);

guest_program!(
    add_through_host,
    "    movz x0, #20",
    "    movz x1, #22",
    "    hvc  #2        // the host sets x0 to x0 + x1",
    "    add  x0, x0, #1",
    "    hvc  #0",
);

guest_program!(
    sum_of_table,
    "    adr  x1, 2f            // the table",
    "    adr  x2, 3f            // a buffer in the same page",
    "    ldp  x3, x4, [x1]",
    "    ldp  x5, x6, [x1, #16]",
    "    stp  x3, x4, [x2]",
    "    stp  x5, x6, [x2, #16]",
    "    movz x0, #0",
    "    movz x7, #4",
    "1:  ldr  x8, [x2], #8      // load from the buffer, then x2 += 8",
    "    add  x0, x0, x8",
    "    subs x7, x7, #1",
    "    b.ne 1b",
    "    ldrb w9, [x1, #8]      // the low byte of the second word",
    "    hvc  #0",
    "    .p2align 3",
    "2:  .quad 1, 20, 300, 4000",
    "3:  .space 32",
);

guest_program!(
    el1_registers,
    "    mrs  x0, currentel",
    "    movz x1, #0x1234",
    "    msr  tpidr_el1, x1",
    "    mrs  x2, tpidr_el1",
    "    hvc  #0",
);

guest_program!(
    adrp_and_adr,
    "    adrp x0, 2f@PAGE",
    "    add  x0, x0, 2f@PAGEOFF",
    "    adr  x1, 2f",
    "    ldr  x2, [x0]",
    "    hvc  #0",
    "    .p2align 3",
    "2:  .quad 0x55",
);

// The harness maps 16 KiB at 0x4000_0000, so 0x4001_0000 has no guest
// memory.
guest_program!(
    load_from_unmapped_ipa,
    "    movz x1, #0x4001, lsl #16",
    "    ldr  x0, [x1, #8]",
    "    hvc  #0",
);

guest_program!(
    store_to_unmapped_ipa,
    "    movz x1, #0x4001, lsl #16",
    "    str  x0, [x1, #16]",
    "    hvc  #0",
);

guest_program!(breakpoint, "brk #3");

// Waits 10 seconds by the virtual counter, then stops: longer than the
// watchdog DEADLINE.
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

guest_program!(
    unaligned_load,
    "    adr  x1, 2f",
    "    add  x1, x1, #1",
    "    ldr  x0, [x1]       // the MMU is off, so this is Device memory",
    "    hvc  #0",
    "    .p2align 3",
    "2:  .quad 0",
);

// Programs for run_guest_with_mmu. See tests/common for the memory.

guest_program!(
    mmu_reads_and_writes,
    "    mrs  x9, sctlr_el1",
    "    movz x1, #0x4000, lsl #16",
    "    add  x1, x1, #0x1000      // the first data page",
    "    movz x2, #0x1234",
    "    str  x2, [x1]",
    "    ldr  x3, [x1]",
    "    stp  x2, x3, [x1, #16]",
    "    ldr  x4, [x1, #17]        // unaligned, which Normal memory allows",
    "    add  x5, x1, #0x1000      // the second data page",
    "    str  x2, [x5]",
    "    ldr  x6, [x5]",
    "    hvc  #0",
);

guest_program!(
    mmu_load_from_unmapped_va,
    "    movz x1, #0x4000, lsl #16",
    "    add  x1, x1, #0x3000      // no stage 1 mapping",
    "    ldr  x0, [x1, #8]",
    "    hvc  #0",
);

guest_program!(
    mmu_store_to_code,
    "    adr  x1, .",
    "    str  x0, [x1]             // the code page is read-only",
    "    hvc  #0",
);

guest_program!(
    mmu_jump_to_data,
    "    movz x1, #0x4000, lsl #16",
    "    add  x1, x1, #0x1000",
    "    br   x1                   // the data page is not executable",
);

guest_program!(
    mmu_store_without_memory,
    "    movz x1, #0x4800, lsl #16",
    "    str  x0, [x1, #16]",
    "    hvc  #0",
);

guest_program!(
    mmu_store_to_remapped_va,
    "    movz x1, #0x4800, lsl #16",
    "    add  x1, x1, #0x1000",
    "    str  x0, [x1, #16]",
    "    hvc  #0",
);

// Programs for run_el0_guest.

guest_program!(el0_breakpoint, "brk #5");

guest_program!(el0_counter_read, "mrs x0, cntpct_el0");

// svcSleepThread (0xb) for 1 ns.
guest_program!(el0_sleep, "    mov  x0, #1", "    svc  #0x0b");

// Horizon has no SVC 0: the Switchbrew SVC table starts at 0x01.
guest_program!(el0_unknown_svc, "svc #0x00");

guest_program!(el0_wide_svc, "svc #0x1234");

guest_program!(
    el0_svc_arguments,
    "    movz x0, #0x10",
    "    movz x1, #0x11",
    "    movz x2, #0x12",
    "    movz x3, #0x13",
    "    movz x4, #0x14",
    "    movz x5, #0x15",
    "    movz x6, #0x16",
    "    movz x7, #0x17",
    "    svc  #0x00",
);

// An SVC at EL1 goes to the vector for the current EL, not to the handler.
guest_program!(el1_svc, "svc #0x27", "hvc #0");

// Programs for run_el0_process. SVC numbers from libnx svc.s:
// svcExitProcess 0x07, svcOutputDebugString 0x27.

guest_program!(
    el0_hello,
    "    adr  x0, 1f",
    "    movz x1, #14",
    "    svc  #0x27         // svcOutputDebugString(text, 14)",
    "    mov  x2, x0         // the Result",
    "    svc  #0x07         // svcExitProcess",
    "1:  .ascii \"Hello from EL0\"",
);

guest_program!(
    el0_text_across_pages,
    "    ldr  x3, =0x4847464544434241   // ABCDEFGH",
    "    movz x0, #0x4000, lsl #16",
    "    movk x0, #0x1ffc               // 4 bytes before the second data page",
    "    str  x3, [x0]",
    "    movz x1, #8",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    el0_text_in_el1_page,
    "    movz x0, #0x4000, lsl #16",
    "    movk x0, #0x4000               // KERNEL_DATA_VA: an EL1-only page in RAM",
    "    movz x1, #4",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    el0_long_text,
    "    movz x0, #0x4000, lsl #16",
    "    movk x0, #0x1000               // DATA_VA",
    "    mov  x3, x0",
    "    movz x4, #0x41                 // 4096 times A",
    "    movz x5, #4096",
    "1:  strb w4, [x3], #1",
    "    subs x5, x5, #1",
    "    b.ne 1b",
    "    movz x4, #0x42                 // then 904 times B",
    "    movz x5, #904",
    "2:  strb w4, [x3], #1",
    "    subs x5, x5, #1",
    "    b.ne 2b",
    "    movz x1, #5000",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    el0_invalid_utf8,
    "    adr  x0, 1f",
    "    movz x1, #3",
    "    svc  #0x27",
    "    svc  #0x07",
    "1:  .byte 0x41, 0xff, 0x42",
);

guest_program!(
    el0_huge_size,
    "    movz x0, #0x4000, lsl #16",
    "    movk x0, #0x1000               // DATA_VA",
    "    movn x1, #0                    // u64::MAX",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    el0_text_into_unmapped_page,
    "    movz x0, #0x4000, lsl #16",
    "    movk x0, #0x2ffc               // 4 bytes before UNMAPPED_VA",
    "    movz x1, #8",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    el0_svcs,
    "    movz x0, #1",
    "    svc  #1        // the host multiplies x0 by 10",
    "    add  x0, x0, #1",
    "    svc  #2        // the host stops",
);

guest_program!(
    el0_entry_state,
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x21, sp",
    "    mrs  x22, tpidrro_el0",
    "    svc  #2        // the host stops",
);

guest_program!(
    el0_store_to_el1_page,
    "    movz x1, #0x4002, lsl #16  // the vector table page",
    "    str  x0, [x1]",
    "    brk  #6",
);

guest_program!(
    named_label_loop,
    "    movz x0, #3",
    "again:",
    "    subs x0, x0, #1",
    "    b.ne again",
    "    hvc  #0",
);

guest_program!(literal_load, "ldr x0, =0x1122334455667788", "hvc #0");

guest_program!(
    data_in_other_section,
    "    movz x0, #1",
    "    .data",
    "    .quad 7",
);

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect()
}

// The expected words in these tests come from clang -c and otool -tv.

#[test]
fn guest_program_gives_the_assembled_words() {
    assert_eq!(
        words(counting_loop()),
        [
            0xd280_0020,
            0xd400_0022,
            0x8b00_0000,
            0xf104_001f,
            0x54ff_ffa1,
            0xd400_0002,
        ]
    );
}

#[test]
fn guest_program_keeps_code_after_a_named_label() {
    assert_eq!(
        words(named_label_loop()),
        [0xd280_0060, 0xf100_0400, 0x54ff_ffe1, 0xd400_0002]
    );
}

#[test]
fn guest_program_contains_its_literal_pool() {
    // ldr x0, =... loads from the pool 8 bytes after the ldr.
    assert_eq!(words(&literal_load()[..8]), [0x5800_0040, 0xd400_0002]);
    assert_eq!(
        &literal_load()[8..],
        0x1122_3344_5566_7788_u64.to_le_bytes()
    );
}

#[test]
fn guest_program_ignores_bytes_in_other_sections() {
    assert_eq!(words(data_in_other_section()), [0xd280_0020]);
}

#[test]
fn guest_programs_start_on_a_4_kib_boundary() {
    for program in [counting_loop(), named_label_loop(), literal_load()] {
        assert_eq!(program.as_ptr() as usize % 4096, 0);
    }
}

mod needs_vm {
    use smac::hv::{Control, Error, Exit, HostCallHandler, Reg, Vcpu};
    use smac::kernel::SvcCall;
    use smac::syndrome::{
        EC_DATA_ABORT_LOWER, EC_DATA_ABORT_SAME, EC_INSTRUCTION_ABORT_SAME, FaultStatus, Syndrome,
    };

    use super::common::{
        CODE_VA, CPSR_EL1H, DATA_VA, DEADLINE, EL0_SP, EL0_TPIDRRO, EL0_X0, EL0_X1, KERNEL_DATA_VA,
        LOAD_IPA, NO_MEMORY_VA, NoHostCalls, REMAPPED_IPA, REMAPPED_VA, Registers, UNMAPPED_VA,
        VECTORS_IPA, run_el0_guest, run_el0_process, run_guest, run_guest_with_mmu,
    };
    use super::{
        add_through_host, adrp_and_adr, breakpoint, counting_loop, el0_breakpoint, el0_entry_state,
        el0_hello, el0_huge_size, el0_invalid_utf8, el0_long_text, el0_store_to_el1_page, el0_svcs,
        el0_text_across_pages, el0_text_in_el1_page, el0_text_into_unmapped_page, el0_unknown_svc,
        el0_wide_svc, el1_registers, el1_svc, load_from_unmapped_ipa, mmu_jump_to_data,
        mmu_load_from_unmapped_va, mmu_reads_and_writes, mmu_store_to_code,
        mmu_store_to_remapped_va, mmu_store_without_memory, store_to_unmapped_ipa, sum_of_table,
        unaligned_load, wait_10_seconds,
    };

    /// Records X0 at each `hvc #1`, at most 8 times.
    #[derive(Default)]
    struct Recorder {
        values: Vec<u64>,
    }

    impl HostCallHandler for Recorder {
        fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
            match immediate {
                1 => {
                    // The counting loop makes 8 calls. A broken loop fails
                    // here instead of running for ever.
                    assert!(
                        self.values.len() < 8,
                        "more than 8 calls: {:?}",
                        self.values
                    );
                    self.values.push(vcpu.reg(Reg::x(0))?);
                    Ok(Control::Continue)
                }
                _ => Err(Error::UnimplementedHostCall { immediate }),
            }
        }
    }

    /// Adds X1 to X0 at each `hvc #2`.
    #[derive(Default)]
    struct Adder {
        calls: u32,
    }

    impl HostCallHandler for Adder {
        fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
            match immediate {
                2 => {
                    let sum = vcpu.reg(Reg::x(0))? + vcpu.reg(Reg::x(1))?;
                    vcpu.set_reg(Reg::x(0), sum)?;
                    self.calls += 1;
                    Ok(Control::Continue)
                }
                _ => Err(Error::UnimplementedHostCall { immediate }),
            }
        }
    }

    #[test]
    fn counting_loop_records_powers_of_two() {
        let mut recorder = Recorder::default();
        let registers = run_guest(counting_loop(), &mut recorder).unwrap();
        assert_eq!(recorder.values, [1, 2, 4, 8, 16, 32, 64, 128]);
        assert_eq!(registers.x[0], 256);
        // The hvc #0 is the last instruction, and PC is the address after it.
        assert_eq!(registers.pc, LOAD_IPA + counting_loop().len() as u64);
        assert_eq!(
            registers.cpsr & 0xf,
            CPSR_EL1H & 0xf,
            "the guest is not in EL1h"
        );
    }

    #[test]
    fn host_call_reads_arguments_and_writes_a_result() {
        let mut adder = Adder::default();
        let registers = run_guest(add_through_host(), &mut adder).unwrap();
        assert_eq!(adder.calls, 1);
        // 20 + 22 from the host, then + 1 in the guest.
        assert_eq!(registers.x[0], 43);
        assert_eq!(registers.x[1], 22);
    }

    #[test]
    fn guest_loads_and_stores_memory() {
        let registers = run_guest(sum_of_table(), &mut NoHostCalls).unwrap();
        assert_eq!(registers.x[0], 1 + 20 + 300 + 4000);
        assert_eq!(registers.x[9], 20);
        // The loop read the four words of the buffer that the guest wrote.
        assert_eq!(registers.x[2], registers.x[1] + 32 + 32);
        assert_eq!(registers.x[1] % 8, 0, "the table is not aligned");
    }

    #[test]
    fn guest_runs_at_el1() {
        let registers = run_guest(el1_registers(), &mut NoHostCalls).unwrap();
        // CurrentEL holds the exception level in bits [3:2].
        assert_eq!(registers.x[0], 1 << 2);
        assert_eq!(registers.x[2], 0x1234);
    }

    #[test]
    fn adrp_gives_the_same_address_as_adr() {
        let registers = run_guest(adrp_and_adr(), &mut NoHostCalls).unwrap();
        assert_eq!(registers.x[0], registers.x[1]);
        assert_eq!(registers.x[2], 0x55);
    }

    /// Runs a program that must stop with a data abort exit, and returns the
    /// syndrome, PC, virtual address and IPA.
    fn data_abort(program: &[u8]) -> (Syndrome, u64, u64, u64) {
        let error = run_guest(program, &mut NoHostCalls).unwrap_err();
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
        assert_eq!(class, EC_DATA_ABORT_LOWER, "{error}");
        (Syndrome(syndrome), pc, virtual_address, physical_address)
    }

    #[test]
    fn load_from_unmapped_ipa_reports_the_address() {
        let (syndrome, pc, address, ipa) = data_abort(load_from_unmapped_ipa());
        assert!(matches!(
            syndrome.fault_status(),
            Some(FaultStatus::Translation { .. })
        ));
        assert!(!syndrome.is_write());
        // PC is the load, the second instruction.
        assert_eq!(pc, LOAD_IPA + 4);
        assert_eq!((address, ipa), (0x4001_0008, 0x4001_0008));
    }

    #[test]
    fn store_to_unmapped_ipa_reports_the_address() {
        let (syndrome, _, address, ipa) = data_abort(store_to_unmapped_ipa());
        assert!(syndrome.is_write());
        assert_eq!((address, ipa), (0x4001_0010, 0x4001_0010));
    }

    /// Runs a program that must end with a guest exception, and returns the
    /// vector entry, the syndrome, the address and PC.
    fn guest_exception(program: &[u8]) -> (u16, Syndrome, u64, u64) {
        exception_from(run_guest(program, &mut NoHostCalls))
    }

    /// Like `guest_exception`, with the MMU on.
    fn guest_exception_with_mmu(program: &[u8]) -> (u16, Syndrome, u64, u64) {
        exception_from(run_guest_with_mmu(program, &mut NoHostCalls))
    }

    fn exception_from(result: Result<Registers, Error>) -> (u16, Syndrome, u64, u64) {
        let error = result.unwrap_err();
        let Error::GuestException {
            entry,
            syndrome,
            address,
            pc,
            ..
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        (entry, Syndrome(syndrome), address, pc)
    }

    /// The vector entry for a synchronous exception at the current EL with
    /// SP_ELx (offset 0x200): the guests run in EL1h.
    const EL1H_SYNCHRONOUS: u16 = 4;

    /// The vector entry for a synchronous exception from EL0 in AArch64
    /// (offset 0x400).
    const EL0_SYNCHRONOUS: u16 = 8;

    #[test]
    fn breakpoint_is_a_guest_exception() {
        let (entry, syndrome, _, pc) = guest_exception(breakpoint());
        assert_eq!(entry, EL1H_SYNCHRONOUS);
        // EC 0x3c: BRK. ISS bits [15:0] hold the immediate.
        assert_eq!(syndrome.exception_class(), 0x3c);
        assert_eq!(syndrome.0 & 0xffff, 3);
        assert_eq!(pc, LOAD_IPA);
    }

    #[test]
    fn unaligned_load_with_the_mmu_off_is_an_alignment_fault() {
        let (entry, syndrome, address, pc) = guest_exception(unaligned_load());
        assert_eq!(entry, EL1H_SYNCHRONOUS);
        assert_eq!(syndrome.exception_class(), EC_DATA_ABORT_SAME);
        assert_eq!(syndrome.fault_status(), Some(FaultStatus::Alignment));
        // The quad is at offset 16; the load is the third instruction.
        assert_eq!(address, LOAD_IPA + 16 + 1);
        assert_eq!(pc, LOAD_IPA + 8);
    }

    #[test]
    fn guest_that_runs_too_long_is_stopped() {
        let start = std::time::Instant::now();
        let error = run_guest(wait_10_seconds(), &mut NoHostCalls).unwrap_err();
        let elapsed = start.elapsed();
        let Error::UnexpectedExit {
            exit: Exit::Canceled,
            pc,
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        let end = LOAD_IPA + wait_10_seconds().len() as u64;
        assert!((LOAD_IPA..end).contains(&pc), "{error}");
        // The time also includes the wait for the one-VM lock, so it has no
        // upper limit.
        assert!(elapsed >= DEADLINE, "{elapsed:?}");
    }

    #[test]
    fn guest_reads_and_writes_memory_through_the_mmu() {
        let registers = run_guest_with_mmu(mmu_reads_and_writes(), &mut NoHostCalls).unwrap();
        assert_eq!(registers.x[9] & 1, 1, "SCTLR_EL1.M is 0");
        assert_eq!(registers.x[1], DATA_VA);
        assert_eq!(registers.x[3], 0x1234);
        // Bytes 17 to 24: the second byte of x2, six zeros, the first byte
        // of x3.
        assert_eq!(registers.x[4], 0x3400_0000_0000_0012);
        assert_eq!(registers.x[6], 0x1234);
    }

    #[test]
    fn load_from_unmapped_va_is_a_data_abort_with_the_address() {
        let (entry, syndrome, address, pc) = guest_exception_with_mmu(mmu_load_from_unmapped_va());
        assert_eq!(entry, EL1H_SYNCHRONOUS);
        assert_eq!(syndrome.exception_class(), EC_DATA_ABORT_SAME);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Translation { level: 3 })
        );
        assert!(!syndrome.is_write());
        assert_eq!(address, UNMAPPED_VA + 8);
        assert_eq!(pc, CODE_VA + 8);
    }

    #[test]
    fn store_to_read_only_page_is_a_permission_fault() {
        let (_, syndrome, address, pc) = guest_exception_with_mmu(mmu_store_to_code());
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(syndrome.is_write());
        assert_eq!((address, pc), (CODE_VA, CODE_VA + 4));
    }

    #[test]
    fn fetch_from_data_page_is_a_permission_fault() {
        let (_, syndrome, address, pc) = guest_exception_with_mmu(mmu_jump_to_data());
        assert_eq!(syndrome.exception_class(), EC_INSTRUCTION_ABORT_SAME);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert_eq!((address, pc), (DATA_VA, DATA_VA));
    }

    #[test]
    fn mapped_va_without_guest_memory_is_a_stage_2_data_abort() {
        let error = run_guest_with_mmu(mmu_store_without_memory(), &mut NoHostCalls).unwrap_err();
        let Error::Exception {
            class,
            syndrome,
            virtual_address,
            physical_address,
            ..
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        assert_eq!(class, EC_DATA_ABORT_LOWER, "{error}");
        assert!(Syndrome(syndrome).is_write());
        assert_eq!(virtual_address, NO_MEMORY_VA + 16);
        assert_eq!(physical_address, NO_MEMORY_VA + 16);
    }

    #[test]
    fn stage_2_data_abort_gives_the_virtual_address_and_the_ipa() {
        let error = run_guest_with_mmu(mmu_store_to_remapped_va(), &mut NoHostCalls).unwrap_err();
        let Error::Exception {
            virtual_address,
            physical_address,
            ..
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        assert_eq!(
            (virtual_address, physical_address),
            (REMAPPED_VA + 16, REMAPPED_IPA + 16)
        );
        assert!(
            error
                .to_string()
                .contains("write at address 0x48001010, IPA 0x49000010"),
            "{error}"
        );
    }

    #[test]
    fn el0_breakpoint_goes_to_the_lower_el_vector() {
        let (entry, syndrome, _, pc) =
            exception_from(run_el0_guest(el0_breakpoint(), &mut NoHostCalls));
        assert_eq!(entry, EL0_SYNCHRONOUS);
        assert_eq!(syndrome.exception_class(), 0x3c);
        assert_eq!(syndrome.0 & 0xffff, 5);
        assert_eq!(pc, CODE_VA);
    }

    /// A trapped MRS goes to the handler, and the default handler does not
    /// handle it.
    #[test]
    fn el0_counter_read_without_a_handler_is_a_guest_exception() {
        let (entry, syndrome, _, pc) =
            exception_from(run_el0_guest(super::el0_counter_read(), &mut NoHostCalls));
        assert_eq!(entry, EL0_SYNCHRONOUS);
        assert_eq!(syndrome.exception_class(), 0x18);
        assert_eq!(pc, CODE_VA);
    }

    #[test]
    fn el0_cannot_write_an_el1_page() {
        let (entry, syndrome, address, pc) =
            exception_from(run_el0_guest(el0_store_to_el1_page(), &mut NoHostCalls));
        assert_eq!(entry, EL0_SYNCHRONOUS);
        assert_eq!(syndrome.exception_class(), EC_DATA_ABORT_LOWER);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(syndrome.is_write());
        assert_eq!((address, pc), (VECTORS_IPA, CODE_VA + 4));
    }

    /// Multiplies X0 by 10 at `svc #1` and stops at `svc #2`.
    #[derive(Default)]
    struct SvcRecorder {
        numbers: Vec<u16>,
    }

    impl HostCallHandler for SvcRecorder {
        fn host_call(&mut self, _vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error> {
            Err(Error::UnimplementedHostCall { immediate })
        }

        fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
            assert!(self.numbers.len() < 2, "more than 2 SVCs");
            self.numbers.push(number);
            match number {
                1 => {
                    let x0 = vcpu.reg(Reg::x(0))?;
                    vcpu.set_reg(Reg::x(0), x0 * 10)?;
                    Ok(Control::Continue)
                }
                2 => Ok(Control::Stop),
                _ => Err(Error::UnimplementedSvc { number }),
            }
        }
    }

    #[test]
    fn svc_from_el0_goes_to_the_handler_and_returns() {
        let mut recorder = SvcRecorder::default();
        let registers = run_el0_guest(el0_svcs(), &mut recorder).unwrap();
        assert_eq!(recorder.numbers, [1, 2]);
        // 1 * 10 from the host, then + 1 at EL0 after the return.
        assert_eq!(registers.x[0], 11);
    }

    #[test]
    fn el0_starts_with_the_registers_that_the_host_set() {
        let mut recorder = SvcRecorder::default();
        let registers = run_el0_guest(el0_entry_state(), &mut recorder).unwrap();
        assert_eq!(recorder.numbers, [2]);
        assert_eq!(registers.x[19..23], [EL0_X0, EL0_X1, EL0_SP, EL0_TPIDRRO]);
    }

    #[test]
    fn unknown_svc_is_an_error_with_its_number() {
        let error = run_el0_guest(el0_unknown_svc(), &mut NoHostCalls).unwrap_err();
        assert_eq!(error, Error::UnimplementedSvc { number: 0x00 });
        assert_eq!(error.to_string(), "unimplemented SVC 0x00");
    }

    #[test]
    fn svc_number_has_all_16_bits() {
        let error = run_el0_guest(el0_wide_svc(), &mut NoHostCalls).unwrap_err();
        assert_eq!(error, Error::UnimplementedSvc { number: 0x1234 });
    }

    #[test]
    fn svc_at_el1_is_a_guest_exception() {
        let (entry, syndrome, _, pc) = guest_exception_with_mmu(el1_svc());
        assert_eq!(entry, EL1H_SYNCHRONOUS);
        assert_eq!(syndrome.svc_immediate(), Some(0x27));
        // ELR_EL1 points after the svc.
        assert_eq!(pc, CODE_VA + 4);
    }

    #[test]
    fn el0_program_prints_and_exits() {
        let process = run_el0_process(el0_hello()).unwrap();
        let registers = process.result.unwrap();
        assert_eq!(process.debug_output, ["Hello from EL0"]);
        assert!(process.exited);
        // svcOutputDebugString returned ResultSuccess.
        assert_eq!(registers.x[2], 0);
        let text = CODE_VA + 0x14;
        assert_eq!(
            process.svc_history,
            [
                SvcCall {
                    number: 0x27,
                    args: [text, 14, 0, 0, 0, 0, 0, 0]
                },
                SvcCall {
                    number: 0x07,
                    args: [0, 14, 0, 0, 0, 0, 0, 0]
                },
            ]
        );
    }

    #[test]
    fn debug_text_can_cross_a_page_boundary() {
        let process = run_el0_process(el0_text_across_pages()).unwrap();
        process.result.unwrap();
        assert_eq!(process.debug_output, ["ABCDEFGH"]);
    }

    #[test]
    fn debug_text_in_an_el1_page_is_an_error() {
        let process = run_el0_process(el0_text_in_el1_page()).unwrap();
        assert_eq!(
            process.result.unwrap_err(),
            Error::InvalidUserAddress {
                va: KERNEL_DATA_VA,
                len: 4
            }
        );
        assert!(process.debug_output.is_empty());
        assert!(!process.exited);
    }

    /// The kernel on one vCPU, without the cores of smac::cores, cannot
    /// switch threads.
    #[test]
    fn kernel_on_one_vcpu_cannot_switch_threads() {
        let process = run_el0_process(super::el0_sleep()).unwrap();
        assert_eq!(
            process.result.unwrap_err().to_string(),
            "unsupported: SVC 0x0b switches threads, which needs smac::cores::run"
        );
    }

    #[test]
    fn kernel_reports_an_unknown_svc() {
        let process = run_el0_process(el0_unknown_svc()).unwrap();
        let error = process.result.unwrap_err();
        assert_eq!(error.to_string(), "unimplemented SVC 0x00");
        let numbers: Vec<u16> = process.svc_history.iter().map(|call| call.number).collect();
        assert_eq!(numbers, [0x00]);
    }

    #[test]
    fn kernel_records_the_svc_arguments() {
        let process = run_el0_process(super::el0_svc_arguments()).unwrap();
        process.result.unwrap_err();
        assert_eq!(
            process.svc_history,
            [SvcCall {
                number: 0x00,
                args: [0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17]
            }]
        );
    }

    #[test]
    fn kernel_reads_a_text_in_4_kib_pieces() {
        let process = run_el0_process(el0_long_text()).unwrap();
        process.result.unwrap();
        let expected = "A".repeat(4096) + &"B".repeat(904);
        assert_eq!(process.debug_output, [expected]);
    }

    #[test]
    fn debug_text_that_is_not_utf8_keeps_the_other_bytes() {
        let process = run_el0_process(el0_invalid_utf8()).unwrap();
        process.result.unwrap();
        assert_eq!(process.debug_output, ["A\u{fffd}B"]);
    }

    #[test]
    fn huge_size_stops_at_the_first_page_el0_cannot_read() {
        let process = run_el0_process(el0_huge_size()).unwrap();
        assert_eq!(
            process.result.unwrap_err(),
            Error::InvalidUserAddress {
                va: UNMAPPED_VA,
                len: 0x1000
            }
        );
    }

    #[test]
    fn debug_text_into_an_unmapped_page_is_an_error() {
        let process = run_el0_process(el0_text_into_unmapped_page()).unwrap();
        assert_eq!(
            process.result.unwrap_err(),
            Error::InvalidUserAddress {
                va: UNMAPPED_VA - 4,
                len: 8
            }
        );
        assert!(process.debug_output.is_empty());
    }

    #[test]
    fn kernel_reports_an_unknown_svc_with_all_16_bits() {
        let process = run_el0_process(el0_wide_svc()).unwrap();
        let error = process.result.unwrap_err();
        assert_eq!(error.to_string(), "unimplemented SVC 0x1234");
    }
}
