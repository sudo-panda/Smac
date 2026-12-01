// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! ExeFS processes: NSO modules and an NPDM. Each program is the text
//! segment of an NSO from `common::nso`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use common::guest_program;

// SVC numbers from libnx svc.s: svcSetHeapSize 0x01, svcQueryMemory 0x06,
// svcExitProcess 0x07, svcCreateThread 0x08, svcStartThread 0x09,
// svcExitThread 0x0a, svcSleepThread 0x0b, svcWaitSynchronization 0x18.

// A runtime linker that finds the next module as rtld does (Switchbrew
// Rtld page): it queries the memory from its own start, and takes the
// first region after itself with state Code (3) and permission R-X (5).
// MemoryInfo (Switchbrew SVC page) has the address at 0, the size at 8,
// the state at 0x10 and the permission at 0x18. It jumps there with its
// own X0 and X1.
guest_program!(
    find_main,
    "0:  mov  x19, x0",
    "    mov  x20, x1",
    "    adr  x21, 0b            // the start of this module",
    "    mov  x22, x21           // the address to query",
    "    sub  sp, sp, #0x30      // MemoryInfo",
    "1:  mov  x0, sp",
    "    mov  x2, x22",
    "    svc  #0x06",
    "    ldp  x22, x9, [sp]      // the address and the size",
    "    ldr  w10, [sp, #0x10]",
    "    ldr  w11, [sp, #0x18]",
    "    cmp  x22, x21",
    "    b.eq 2f",
    "    cmp  w10, #3",
    "    ccmp w11, #5, #0, eq",
    "    b.eq 3f",
    "2:  add  x22, x22, x9",
    "    b    1b",
    "3:  add  sp, sp, #0x30",
    "    mov  x0, x19",
    "    mov  x1, x20",
    "    br   x22",
);

// Records its entry state, then ends the process.
guest_program!(
    entry_state,
    "0:  mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x21, x30",
    "    mov  x22, sp",
    "    mrs  x23, tpidrro_el0",
    "    adr  x24, 0b",
    "    svc  #0x07",
);

// A thread created with processor ID -2 and priority 0x3f sets a flag in
// the data page of the module, with the BSS as its stack. It cannot run on
// the core of the main thread while the main thread spins there, and it
// runs while the main thread waits for it.
guest_program!(
    create_a_thread_on_the_default_core,
    "0:  adr  x19, 0b",
    "    add  x19, x19, #0x2, lsl #12 // the data page",
    "    str  xzr, [x19]",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x2, lsl #12",
    "    add  x3, x3, #0x800     // the end of the BSS",
    "    mov  w4, #0x3f",
    "    mov  w5, #-2",
    "    svc  #0x08",
    "    mov  x22, x1",
    "    mov  w0, w22",
    "    svc  #0x09",
    "    movz x9, #0x100, lsl #16 // 0x1000000 times: some ms",
    "1:  subs x9, x9, #1",
    "    b.ne 1b",
    "    ldr  x20, [x19]",
    "    str  w22, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    ldr  x21, [x19]",
    "    svc  #0x07",
    "2:  mov  x9, #1",
    "    str  x9, [x0]",
    "    svc  #0x0a",
);

// Reads CNTFRQ_EL0, and CNTPCT_EL0 around a 20 ms sleep.
guest_program!(
    counter,
    "    mrs  x19, cntfrq_el0",
    "    mrs  x20, cntpct_el0",
    "    movz x0, #0x2d00",
    "    movk x0, #0x131, lsl #16 // 20 ms in ns",
    "    svc  #0x0b",
    "    mrs  x21, cntpct_el0",
    "    svc  #0x07",
);

// Makes a 4 MiB heap and writes its first and last 8 bytes, then makes it
// 2 MiB and 4 MiB again, and reads them. Then it asks for sizes that
// svcSetHeapSize rejects.
guest_program!(
    heap,
    "    mov  x1, #0x400000",
    "    svc  #0x01",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x9, #0x5a",
    "    str  x9, [x20]",
    "    add  x10, x20, #0x400, lsl #12",
    "    sub  x10, x10, #8       // the last 8 bytes",
    "    str  x9, [x10]",
    "    ldr  x21, [x10]",
    "    mov  x1, #0x200000",
    "    svc  #0x01",
    "    mov  x22, x0",
    "    mov  x1, #0x400000",
    "    svc  #0x01",
    "    mov  x23, x0",
    "    ldr  x24, [x10]",
    "    ldr  x25, [x20]",
    "    mov  x1, #0x100000      // not a multiple of 2 MiB",
    "    svc  #0x01",
    "    mov  x26, x0",
    "    mov  x1, #0x200000000   // 8 GiB",
    "    svc  #0x01",
    "    mov  x27, x0",
    "    svc  #0x07",
);

// Makes a 4 MiB heap, makes it 2 MiB, and reads the first freed page.
guest_program!(
    read_freed_heap,
    "    mov  x1, #0x400000",
    "    svc  #0x01",
    "    mov  x20, x1",
    "    mov  x1, #0x200000",
    "    svc  #0x01",
    "    add  x10, x20, #0x200, lsl #12",
    "    ldr  x11, [x10]",
    "    svc  #0x07",
);

mod needs_vm {
    use super::*;
    use common::{npdm, nso, run_exefs};
    use smac::hv::Error;
    use smac::layout::{CODE_START, HEAP_REGION, STACK_REGION};
    use smac::loader::{MAIN_THREAD_HANDLE, MAIN_THREAD_TLS};
    use smac::syndrome::{FaultStatus, Syndrome};

    /// The size of a module from `common::nso` in memory: three pages and
    /// 0x1800 bytes of BSS, rounded up to a page.
    const MODULE_SIZE: u64 = 0x5000;

    /// The first module starts with X0 = 0 and X1 = the main thread
    /// handle, and the stack of the NPDM size.
    #[test]
    fn the_first_module_starts_with_the_main_thread_handle() {
        let npdm = npdm(
            /* switch_2= */ false, /* priority= */ 0x2c, /* core= */ 2,
            /* stack_size= */ 0x8000,
        );
        let run = run_exefs(&[nso(entry_state())], &npdm).unwrap();
        assert!(run.exited);
        let x = run.result.unwrap().x;
        assert_eq!(
            x[19..25],
            [
                0,
                MAIN_THREAD_HANDLE,
                0,
                STACK_REGION.start + 0x8000,
                MAIN_THREAD_TLS,
                CODE_START,
            ]
        );
    }

    /// The loader puts the modules next to each other in their order, and
    /// a runtime linker in the first one finds the second one.
    #[test]
    fn a_runtime_linker_finds_the_next_module() {
        let npdm = npdm(
            /* switch_2= */ false, /* priority= */ 0x2c, /* core= */ 0,
            /* stack_size= */ 0x4000,
        );
        let modules = [nso(find_main()), nso(entry_state())];
        let run = run_exefs(&modules, &npdm).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..21], [0, MAIN_THREAD_HANDLE]);
        assert_eq!(x[24], CODE_START + MODULE_SIZE);
    }

    /// Processor ID -2 is the core of the main thread of the NPDM, core 2
    /// here.
    #[test]
    fn the_default_core_is_the_core_of_the_npdm() {
        let npdm = npdm(
            /* switch_2= */ false, /* priority= */ 0x2c, /* core= */ 2,
            /* stack_size= */ 0x4000,
        );
        let run = run_exefs(&[nso(create_a_thread_on_the_default_core())], &npdm).unwrap();
        assert_eq!(run.result.unwrap().x[20..22], [0, 1]);
    }

    /// The counter of a process has the frequency of the console of its
    /// NPDM: 31.25 MHz for the Switch 2, and 19.2 MHz for the Switch 1.
    #[test]
    fn the_counter_has_the_frequency_of_the_console() {
        for (switch_2, frequency) in [(true, 31_250_000), (false, 19_200_000)] {
            let npdm = npdm(
                switch_2, /* priority= */ 0x2c, /* core= */ 0,
                /* stack_size= */ 0x4000,
            );
            let run = run_exefs(&[nso(counter())], &npdm).unwrap();
            let x = run.result.unwrap().x;
            assert_eq!(x[19], frequency);
            let ticks = x[21] - x[20];
            let twenty_ms = frequency / 50;
            assert!(ticks >= twenty_ms, "{ticks}");
            assert!(ticks < twenty_ms + frequency / 2, "{ticks}");
        }
    }

    /// svcSetHeapSize makes the heap at the start of the heap region. New
    /// heap memory is zero, and a smaller heap keeps its first bytes. A
    /// size that is not a multiple of 2 MiB is InvalidSize (0xca01,
    /// Switchbrew SVC page), and so is 8 GiB, the limit of Eden.
    #[test]
    fn set_heap_size_grows_and_shrinks_the_heap() {
        let npdm = npdm(
            /* switch_2= */ false, /* priority= */ 0x2c, /* core= */ 0,
            /* stack_size= */ 0x4000,
        );
        let run = run_exefs(&[nso(heap())], &npdm).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..21], [0, HEAP_REGION.start]);
        assert_eq!(x[21], 0x5a);
        assert_eq!(x[22..24], [0, 0]);
        assert_eq!(x[24..26], [0, 0x5a]);
        assert_eq!(x[26..28], [0xca01, 0xca01]);
    }

    /// The pages that a smaller heap frees are not mapped.
    #[test]
    fn freed_heap_memory_is_not_mapped() {
        let npdm = npdm(
            /* switch_2= */ false, /* priority= */ 0x2c, /* core= */ 0,
            /* stack_size= */ 0x4000,
        );
        let run = run_exefs(&[nso(read_freed_heap())], &npdm).unwrap();
        let Error::GuestException {
            syndrome, address, ..
        } = run.result.unwrap_err()
        else {
            panic!("no guest exception");
        };
        assert!(matches!(
            Syndrome(syndrome).fault_status(),
            Some(FaultStatus::Translation { .. })
        ));
        assert_eq!(address, HEAP_REGION.start + 0x20_0000);
    }
}
