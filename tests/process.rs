// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! NRO processes: the loader, the process memory and the main thread.
//! Each program is in the second text page of an NRO from `common::nro`.
//! The addresses in the programs are the `NRO_*_VA` values and the layout
//! values; a test checks them.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use common::guest_program;

// SVC numbers from libnx svc.s: svcExitProcess 0x07,
// svcOutputDebugString 0x27.

guest_program!(
    entry_state,
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x21, x30",
    "    mov  x22, sp",
    "    mrs  x23, tpidrro_el0",
    "    ldr  w24, [x0]          // the key of the first config entry",
    "    svc  #0x07",
);

guest_program!(return_to_the_loader, "    mov  x0, #0", "    ret");

// The Result for an unknown mandatory loader config key 8, which libnx
// env.c gives: MAKERESULT(Module_HomebrewAbi (346), 100 + 8).
guest_program!(return_an_error, "    movz x0, #0xd95a", "    ret");

guest_program!(
    memory,
    "    movz x9, #0x800, lsl #16",
    "    movk x9, #0x2000        // NRO_RO_VA",
    "    ldrb w19, [x9]",
    "    movk x9, #0x3000        // NRO_DATA_VA",
    "    ldrb w20, [x9]",
    "    mov  w10, #0x77",
    "    strb w10, [x9, #1]",
    "    ldrb w21, [x9, #1]",
    "    movk x9, #0x57f8        // the last 8 bytes of the BSS",
    "    ldr  x22, [x9]",
    "    str  x9, [x9]",
    "    ldr  x23, [x9]",
    "    movz x9, #0x20, lsl #32 // the start of the heap",
    "    str  x9, [x9]",
    "    ldr  x24, [x9]",
    "    movk x9, #0x0fff, lsl #16",
    "    movk x9, #0xfff8        // the last 8 bytes of the heap",
    "    str  x9, [x9]",
    "    ldr  x25, [x9]",
    "    mov  x10, #0x5a",
    "    str  x10, [sp, #-16]!   // the stack",
    "    ldr  x26, [sp], #16",
    "    mrs  x9, tpidrro_el0",
    "    str  x9, [x9]",
    "    ldr  x27, [x9]",
    "    svc  #0x07",
);

guest_program!(
    simd,
    "    movi v0.16b, #1",
    "    umov w19, v0.b[0]",
    "    svc  #0x07",
);

guest_program!(
    cache_maintenance,
    "    mrs  x19, ctr_el0",
    "    mrs  x20, dczid_el0",
    "    movz x9, #0x20, lsl #32 // the start of the heap",
    "    dc   zva, x9",
    "    dc   cvac, x9",
    "    dc   civac, x9",
    "    dc   cvau, x9",
    "    ic   ivau, x9",
    "    svc  #0x07",
);

// svcQueryMemory (0x06): X0 is the MemoryInfo output, X2 the address.
guest_program!(
    query_memory,
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    mov  x2, sp              // the stack",
    "    svc  #0x06",
    "    mov  x24, x1             // PageInfo",
    "    ldp  x19, x20, [sp]      // BaseAddress, Size",
    "    ldp  w21, w22, [sp, #0x10] // MemoryType, MemoryAttribute",
    "    ldr  w23, [sp, #0x18]    // MemoryPermission",
    "    mov  x0, sp",
    "    movz x2, #0x800, lsl #16 // CODE_START: the text",
    "    svc  #0x06",
    "    ldp  x25, x26, [sp]",
    "    ldr  w27, [sp, #0x10]",
    "    ldr  w28, [sp, #0x18]",
    "    svc  #0x07",
);

guest_program!(
    query_outside_the_program_region,
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    movz x2, #0x1000",
    "    svc  #0x06",
    "    ldp  x19, x20, [sp]",
    "    ldr  w21, [sp, #0x10]",
    "    mov  x0, sp",
    "    movz x2, #0x80, lsl #32  // 1 << 39: the end of the address space",
    "    svc  #0x06",
    "    ldp  x22, x23, [sp]",
    "    ldr  w24, [sp, #0x10]",
    "    svc  #0x07",
);

guest_program!(
    query_into_the_text,
    "    adr  x0, .",
    "    mov  x2, sp",
    "    svc  #0x06",
);

// svcSetMemoryPermission (0x02): X0 is the address, X1 the size, W2 the
// permission (Perm_R = 1).
guest_program!(
    make_data_read_only,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    str  x19, [x19]          // the TLB now has the page as writable",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    mov  x20, x0             // the Result",
    "    ldr  x21, [x19]          // EL0 can still read the page",
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    mov  x2, x19",
    "    svc  #0x06",
    "    ldr  x22, [sp, #8]       // the size of the read-only range",
    "    ldr  w23, [sp, #0x18]    // its permission",
    "    svc  #0x07",
);

guest_program!(
    write_after_read_only,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    str  x19, [x19]",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    str  x19, [x19]          // a permission fault",
);

guest_program!(
    read_only_then_read_write_then_none,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    ldr  x9, [x19]           // the TLB now has the page as read-only",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #3",
    "    svc  #0x02",
    "    mov  x20, x0",
    "    str  x19, [x19]          // writable again",
    "    ldr  x21, [x19]",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0",
    "    svc  #0x02",
    "    ldr  x9, [x19]           // a permission fault: no access",
);

guest_program!(
    set_permission_errors,
    "    movz x9, #0x800, lsl #16 // CODE_START: the text",
    "    mov  x0, x9",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    mov  x19, x0             // Code cannot change its permission",
    "    movk x9, #0x3000         // NRO_DATA_VA",
    "    mov  x0, x9",
    "    mov  x1, #0x1000",
    "    mov  x2, #5",
    "    svc  #0x02",
    "    mov  x20, x0             // r-x is not allowed",
    "    add  x0, x9, #1",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    mov  x21, x0             // unaligned address",
    "    mov  x0, x9",
    "    mov  x1, #0",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    mov  x22, x0             // zero size",
    "    svc  #0x07",
);

// svcSetMemoryAttribute (0x03): X0 is the address, X1 the size, W2 the
// mask and W3 the value. PermissionLocked is 0x10, Uncached 0x8.
guest_program!(
    lock_permission,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x10",
    "    mov  x3, #0x10",
    "    svc  #0x03",
    "    mov  x20, x0             // the Result",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #1",
    "    svc  #0x02",
    "    mov  x21, x0             // svcSetMemoryPermission now fails",
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    mov  x2, x19",
    "    svc  #0x06",
    "    ldr  w22, [sp, #0x14]    // MemoryAttribute",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x10",
    "    mov  x3, #0",
    "    svc  #0x03",
    "    mov  x23, x0             // PermissionLocked cannot be cleared",
    "    svc  #0x07",
);

// svcSetGpuMemoryAttribute (0x80) on the first page of the data segment:
// X20 is the Result of the set, W21 the attribute from svcQueryMemory, X22
// the Result of the clear, and X23 the Result for the mask of Uncached.
guest_program!(
    set_gpu_attribute,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x20",
    "    mov  x3, #0x20",
    "    svc  #0x80",
    "    mov  x20, x0",
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    mov  x2, x19",
    "    svc  #0x06",
    "    ldr  w21, [sp, #0x14]    // MemoryAttribute",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x20",
    "    mov  x3, #0",
    "    svc  #0x80",
    "    mov  x22, x0",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x8",
    "    mov  x3, #0",
    "    svc  #0x80",
    "    mov  x23, x0",
    "    svc  #0x07",
);

// svcSetMemoryAttribute with Uncached on the first page of the data
// segment: X20 is the Result of the set, W21 the attribute from
// svcQueryMemory, X22 a value that the program wrote to the page and read
// back, and X23 the Result of the clear.
guest_program!(
    make_uncached,
    "    movz x19, #0x800, lsl #16",
    "    movk x19, #0x3000        // NRO_DATA_VA",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x8",
    "    mov  x3, #0x8",
    "    svc  #0x03",
    "    mov  x20, x0",
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    mov  x2, x19",
    "    svc  #0x06",
    "    ldr  w21, [sp, #0x14]    // MemoryAttribute",
    "    mov  x9, #0x1234",
    "    str  x9, [x19]",
    "    ldr  x22, [x19]",
    "    mov  x0, x19",
    "    mov  x1, #0x1000",
    "    mov  x2, #0x8",
    "    mov  x3, #0",
    "    svc  #0x03",
    "    mov  x23, x0",
    "    svc  #0x07",
);

// svcGetInfo (0x29): W1 is the info type, W2 the handle, X3 the
// sub-type. 0xffff8001 is the current process.
guest_program!(
    get_info,
    "    movz x9, #0xffff, lsl #16",
    "    movk x9, #0x8001         // CUR_PROCESS_HANDLE",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    mov  x1, #4              // HeapRegionAddress",
    "    svc  #0x29",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x1, #15             // StackRegionSize",
    "    mov  x2, x9",
    "    svc  #0x29",
    "    mov  x21, x1",
    "    mov  x1, #2              // AliasRegionAddress, with sub-type 1",
    "    mov  x2, x9",
    "    mov  x3, #1",
    "    svc  #0x29",
    "    mov  x22, x0",
    "    svc  #0x07",
);

// svcGetInfo UserExceptionContextAddress (20, [5.0.0+], Switchbrew SVC
// page, InfoType).
guest_program!(
    get_user_exception_context_address,
    "    movz x9, #0xffff, lsl #16",
    "    movk x9, #0x8001         // CUR_PROCESS_HANDLE",
    "    mov  x1, #20",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    svc  #0x07",
);

// svcGetInfo of the Switch 2 info types 29 to 33 (Switchbrew SVC page,
// [S2]): RemoteRegionAddress, RemoteRegionSize, RemoteMemoryUsage,
// RemoteMemoryUsagePeak and ProcessPageSize.
guest_program!(
    get_switch_2_info,
    "    movz x9, #0xffff, lsl #16",
    "    movk x9, #0x8001         // CUR_PROCESS_HANDLE",
    "    mov  x24, #0",
    "    mov  x1, #29",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    orr  x24, x24, x0        // the results",
    "    mov  x19, x1",
    "    mov  x1, #30",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    orr  x24, x24, x0        // the results",
    "    mov  x20, x1",
    "    mov  x1, #31",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    orr  x24, x24, x0        // the results",
    "    mov  x21, x1",
    "    mov  x1, #32",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    orr  x24, x24, x0        // the results",
    "    mov  x22, x1",
    "    mov  x1, #33",
    "    mov  x2, x9",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    orr  x24, x24, x0        // the results",
    "    mov  x23, x1",
    "    svc  #0x07",
);

// svcGetInfo CoreMask (0) and PriorityMask (1) of the current process.
guest_program!(
    get_core_and_priority_masks,
    "    mov  w2, #0xffff8001    // the current process",
    "    mov  x3, #0",
    "    mov  x1, #0",
    "    svc  #0x29",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    mov  x1, #1",
    "    svc  #0x29",
    "    mov  x21, x0",
    "    mov  x22, x1",
    "    svc  #0x07",
);

// svcMapPhysicalMemory of a page at the start of the alias region.
guest_program!(
    map_a_physical_page,
    "    movz x0, #0x10, lsl #32  // the alias region",
    "    mov  x1, #0x1000",
    "    svc  #0x2c",
    "    mov  x19, x0",
    "    svc  #0x07",
);

guest_program!(
    get_info_of_a_session,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mov  x2, x1              // the sm: session handle",
    "    mov  x1, #4              // HeapRegionAddress",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    mov  x19, x0",
    "    mov  x1, #4",
    "    mov  x2, #1              // the main thread handle",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    mov  x20, x0",
    "    svc  #0x07",
    "1:  .asciz \"sm:\"",
);

// svcGetInfo RandomEntropy (11) with handle 0: sub-types 0 and 3, then
// sub-type 0 again, then handle 1 and sub-type 4.
guest_program!(
    get_random_entropy,
    "    mov  x1, #11",
    "    mov  x2, #0",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    mov  x19, x1",
    "    mov  x1, #11",
    "    mov  x3, #3",
    "    svc  #0x29",
    "    mov  x20, x1",
    "    mov  x1, #11",
    "    mov  x3, #0",
    "    svc  #0x29",
    "    mov  x21, x1",
    "    mov  x1, #11",
    "    mov  x2, #1",
    "    svc  #0x29",
    "    mov  x22, x0",
    "    mov  x1, #11",
    "    mov  x2, #0",
    "    mov  x3, #4",
    "    svc  #0x29",
    "    mov  x23, x0",
    "    svc  #0x07",
);

guest_program!(
    get_unimplemented_info,
    "    mov  x1, #10             // IdleTickCount",
    "    movz x2, #0xffff, lsl #16",
    "    movk x2, #0x8001",
    "    mov  x3, #0",
    "    svc  #0x29",
);

// svcConnectToNamedPort (0x1f): X1 is the port name; W1 returns the
// handle. svcCloseHandle (0x16) and svcSendSyncRequest (0x21): W0 is the
// handle.
guest_program!(
    connect_and_close,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mov  x19, x0             // the Result",
    "    mov  x20, x1             // the handle",
    "    mov  x0, x20",
    "    svc  #0x16",
    "    mov  x21, x0",
    "    mov  x0, x20",
    "    svc  #0x16",
    "    mov  x22, x0             // the handle is gone",
    "    mov  x0, #1              // the main thread: not a session",
    "    svc  #0x21",
    "    mov  x23, x0",
    "    svc  #0x07",
    "1:  .asciz \"sm:\"",
);

guest_program!(
    close_session,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mov  x19, x1",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #2             // HIPC message type 2: Close",
    "    str  w10, [x9]",
    "    str  wzr, [x9, #4]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  x20, x0",
    "    mov  w10, #4             // then a CMIF request: type 4, 8 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #8",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #24]      // command 0",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  x21, x0             // the session stays closed",
    "    mov  x0, x19",
    "    svc  #0x16",
    "    mov  x22, x0             // the handle closes",
    "    svc  #0x07",
    "1:  .asciz \"sm:\"",
);

// TIPC requests to sm: (libnx tipc.h: the type is the command ID plus 16,
// the raw data the input). GetServiceHandle (1) before RegisterClient (0),
// RegisterClient with the process ID, then GetServiceHandle of "smac:t".
// A CMIF AddOne request goes to the new session. Then a TIPC close
// message (type 15) to sm:.
guest_program!(
    tipc_requests_to_sm,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]          // the ServiceName \"smac:t\"",
    "    mov  w10, #17            // GetServiceHandle, 2 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #8]       // the Result",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w21, [x9, #8]       // the Result",
    "    mov  w10, #17            // GetServiceHandle again",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w22, [x9]           // the type",
    "    ldr  w23, [x9, #4]       // the raw words and the special header flag",
    "    ldr  w24, [x9, #8]       // the special header",
    "    ldr  w25, [x9, #12]      // the moved handle",
    "    ldr  w26, [x9, #16]      // the Result",
    "    mov  w10, #4             // CMIF AddOne(41): type 4, 9 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #9",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #24]      // command 0",
    "    mov  w10, #41",
    "    str  w10, [x9, #32]",
    "    mov  x0, x25",
    "    svc  #0x21",
    "    ldr  w27, [x9, #32]      // the output",
    "    mov  w10, #15            // TIPC close",
    "    str  w10, [x9]",
    "    str  wzr, [x9, #4]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  x0, x19             // the session is closed",
    "    svc  #0x21",
    "    mov  x28, x0",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// Gets a session to smac:t with TIPC requests to sm:, then sends it a
// CMIF Say(7) request, or Warn(7) for `service_warning`.
guest_program!(
    service_debug_text,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    mov  w10, #4             // CMIF Say(7): type 4, 9 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #9",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    mov  w10, #5",
    "    str  w10, [x9, #24]",
    "    mov  w10, #7",
    "    str  w10, [x9, #32]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// Gets a session to smac:t, then sends it a CMIF Wait(20) request, which
// waits 20 ms, and reads the counter before and after the request.
guest_program!(
    deferred_request,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    mov  w10, #4             // CMIF Wait(20): type 4, 9 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #9",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    mov  w10, #11",
    "    str  w10, [x9, #24]",
    "    mov  w10, #20",
    "    str  w10, [x9, #32]",
    "    mrs  x22, cntvct_el0",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    mov  x23, x0             // the Result of the SVC",
    "    mrs  x24, cntvct_el0",
    "    sub  x24, x24, x22       // the counter ticks of the request",
    "    ldr  w25, [x9, #24]      // the Result of the reply",
    "    ldr  w26, [x9, #32]      // the output: the count of calls",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

guest_program!(
    service_warning,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    mov  w10, #4             // CMIF Warn(7): type 4, 9 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #9",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    mov  w10, #6",
    "    str  w10, [x9, #24]",
    "    mov  w10, #7",
    "    str  w10, [x9, #32]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// Gets a session to smac:t, makes the first heap page a transfer memory
// that the process can only read, and sends a CMIF
// WriteTransferMemory(42) request with the handle to it. X22 is the Result
// of svcCreateTransferMemory, X23 the Result of the request, and X24 the
// first u32 of the page after the request.
// Gets a session to smac:t, makes the first heap page a transfer memory
// that the process can only read (X22, the Result), gives it to
// KeepTransferMemory (X23, the Result of the request), closes its handle
// (X24), and queries the page: X25 is its attribute and X26 its permission.
guest_program!(
    service_keeps_transfer_memory,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    movz x21, #0x20, lsl #32 // the heap",
    "    mov  x1, x21",
    "    mov  x2, #0x1000",
    "    mov  x3, #1              // read only",
    "    svc  #0x15               // svcCreateTransferMemory",
    "    mov  x22, x0",
    "    mov  w21, w1             // the transfer memory",
    "    mov  w10, #4             // CMIF KeepTransferMemory: type 4",
    "    str  w10, [x9]",
    "    movz w10, #8             // 8 raw words, a special header",
    "    movk w10, #0x8000, lsl #16",
    "    str  w10, [x9, #4]",
    "    mov  w10, #2             // one copy handle",
    "    str  w10, [x9, #8]",
    "    str  w21, [x9, #12]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #20]",
    "    mov  w10, #10",
    "    str  w10, [x9, #24]",
    "    str  wzr, [x9, #28]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    mov  x23, x0",
    "    mov  w0, w21",
    "    svc  #0x16               // svcCloseHandle",
    "    mov  x24, x0",
    "    sub  sp, sp, #0x30",
    "    mov  x0, sp",
    "    movz x2, #0x20, lsl #32  // the heap",
    "    svc  #0x06",
    "    ldr  w25, [sp, #0x14]    // MemoryAttribute",
    "    ldr  w26, [sp, #0x18]    // Permission",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

guest_program!(
    service_writes_transfer_memory,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    movz x21, #0x20, lsl #32 // the heap",
    "    mov  x1, x21",
    "    mov  x2, #0x1000",
    "    mov  x3, #1              // read only",
    "    svc  #0x15               // svcCreateTransferMemory",
    "    mov  x22, x0",
    "    mov  w10, #4             // CMIF WriteTransferMemory(42): type 4",
    "    str  w10, [x9]",
    "    movz w10, #9             // 9 raw words, a special header",
    "    movk w10, #0x8000, lsl #16",
    "    str  w10, [x9, #4]",
    "    mov  w10, #2             // one copy handle",
    "    str  w10, [x9, #8]",
    "    str  w1, [x9, #12]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #20]",
    "    mov  w10, #7",
    "    str  w10, [x9, #24]",
    "    str  wzr, [x9, #28]",
    "    mov  w10, #42",
    "    str  w10, [x9, #32]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    mov  x23, x0",
    "    ldr  w24, [x21]",
    "    svc  #0x07",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// Gets a session to smac:t, the writable side of its event (WritableEvent,
// 8) in X21 and the readable side (Event, 3) in X22, signals the writable
// side (X23, the Result), waits for the readable side with a timeout of 0
// (X24, the Result), and signals the readable side (X25, the Result). Then
// it clears the readable side (X26), waits again (X27), clears the
// writable side (X28) and clears the session handle (X29).
guest_program!(
    signal_an_event,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    mov  w12, #8             // WritableEvent",
    "    bl   7f",
    "    ldr  w21, [x9, #12]      // the copy handle",
    "    mov  w12, #3             // Event",
    "    bl   7f",
    "    ldr  w22, [x9, #12]",
    "    mov  w0, w21",
    "    svc  #0x11",
    "    mov  x23, x0",
    "    movz x19, #0x20, lsl #32 // the heap",
    "    str  w22, [x19]",
    "    mov  x1, x19",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x24, x0",
    "    mov  w0, w22",
    "    svc  #0x11",
    "    mov  x25, x0",
    "    mov  w0, w22",
    "    svc  #0x12",
    "    mov  x26, x0",
    "    mov  x1, x19",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x27, x0",
    "    mov  w0, w21",
    "    svc  #0x12",
    "    mov  x28, x0",
    "    mov  w0, w20",
    "    svc  #0x12",
    "    mov  x29, x0",
    "    svc  #0x07",
    // A CMIF request of command W12 with no input to the session X20.
    "7:  mov  w10, #4",
    "    str  w10, [x9]",
    "    mov  w10, #8",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #20]",
    "    str  w12, [x9, #24]",
    "    str  wzr, [x9, #28]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    ret",
    "    .p2align 3",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// Gets a session to smac:t and sends WriteMapped (9) with the address
// after label 7.
guest_program!(
    write_through_a_service,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    mov  w10, #17            // GetServiceHandle \"smac:t\"",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    adr  x11, 8f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w20, [x9, #12]      // the moved handle",
    "    mov  w10, #4             // CMIF WriteMapped: type 4, 10 raw words",
    "    str  w10, [x9]",
    "    mov  w10, #10",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16 // \"SFCI\"",
    "    str  w10, [x9, #16]",
    "    str  wzr, [x9, #20]",
    "    mov  w10, #9",
    "    str  w10, [x9, #24]",
    "    str  wzr, [x9, #28]",
    "    adr  x11, 7f",
    "    ldr  x11, [x11]",
    "    str  x11, [x9, #32]",
    "    mov  x0, x20",
    "    svc  #0x21",
    "    svc  #0x07",
    "    .p2align 3",
    "7:  .quad 0x4000000          // KERNEL_CODE",
    "8:  .ascii \"smac:t\"",
    "    .byte 0, 0",
    "9:  .asciz \"sm:\"",
);

// svcWaitForAddress (0x34) with WaitIfEqual (2) on the first heap word,
// which holds 1: X20 the Result for the value 2, X21 for a timeout of 0,
// X22 for a timeout of 1 ms, X23 for an address that is not aligned and X24
// for the ArbitrationType 5.
guest_program!(
    wait_for_address,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    mov  w9, #1",
    "    str  w9, [x19]",
    "    mov  x0, x19",
    "    mov  w1, #2",
    "    mov  w2, #2",
    "    mov  x3, #-1",
    "    svc  #0x34",
    "    mov  x20, x0",
    "    mov  x0, x19",
    "    mov  w1, #2",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x21, x0",
    "    mov  x0, x19",
    "    mov  w1, #2",
    "    mov  w2, #1",
    "    movz x3, #0x4240",
    "    movk x3, #0xf, lsl #16  // 1 ms",
    "    svc  #0x34",
    "    mov  x22, x0",
    "    add  x0, x19, #2",
    "    mov  w1, #2",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x23, x0",
    "    mov  x0, x19",
    "    mov  w1, #5",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x24, x0",
    "    svc  #0x07",
);

// svcSignalToAddress SignalAndModifyByWaitingCountIfEqual with no waiting
// thread, at the heap word at 0x300, which holds 7: the value 7 with count
// 1 (X22), the value 7 again (X23), then the value 8 with count 0 (X24).
// X25 is the word.
guest_program!(
    signal_and_modify_by_waiting_count,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    add  x21, x19, #0x300",
    "    mov  w9, #7",
    "    str  w9, [x21]",
    "    mov  x0, x21",
    "    mov  w1, #2",
    "    mov  w2, #7",
    "    mov  w3, #1",
    "    svc  #0x35",
    "    mov  x22, x0",
    "    mov  x0, x21",
    "    mov  w1, #2",
    "    mov  w2, #7",
    "    mov  w3, #1",
    "    svc  #0x35",
    "    mov  x23, x0",
    "    mov  x0, x21",
    "    mov  w1, #2",
    "    mov  w2, #8",
    "    mov  w3, #0",
    "    svc  #0x35",
    "    mov  x24, x0",
    "    ldr  w25, [x21]",
    "    svc  #0x07",
);

// Thread B waits for the address of the heap word at 0x200, which holds 0
// (WaitIfEqual), and stores the Result after the word. The main thread
// sleeps 1 ms, then signals the address: X22 is the Result of
// SignalAndIncrementIfEqual of the value 5, X23 of the SignalType 3, and
// X24 of SignalAndIncrementIfEqual of 0. It waits for thread B, then X25
// is the word and X26 the Result of thread B.
guest_program!(
    signal_to_address,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    add  x21, x19, #0x200",
    "    str  wzr, [x21]",
    "    mov  w9, #0x55",
    "    str  w9, [x21, #4]",
    "    adr  x1, 2f",
    "    mov  x2, x21",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x20, x1",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    movz x0, #0x4240",
    "    movk x0, #0xf, lsl #16  // 1 ms",
    "    svc  #0x0b",
    "    mov  x0, x21",
    "    mov  w1, #1",
    "    mov  w2, #5",
    "    mov  w3, #-1",
    "    svc  #0x35",
    "    mov  x22, x0",
    "    mov  x0, x21",
    "    mov  w1, #3",
    "    mov  w2, #0",
    "    mov  w3, #-1",
    "    svc  #0x35",
    "    mov  x23, x0",
    "    mov  x0, x21",
    "    mov  w1, #1",
    "    mov  w2, #0",
    "    mov  w3, #-1",
    "    svc  #0x35",
    "    mov  x24, x0",
    "    str  w20, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    ldr  w25, [x21]",
    "    ldr  w26, [x21, #4]",
    "    svc  #0x07",
    "2:  mov  x19, x0",
    "    mov  w1, #2",
    "    mov  w2, #0",
    "    mov  x3, #-1",
    "    svc  #0x34",
    "    str  w0, [x19, #4]",
    "    svc  #0x0a",
);

// RegisterClient with TIPC, then GetServiceHandle of each name after label
// 8, 8 bytes each, up to an empty name. X22 counts the names, and X23 is
// the OR of the Results.
guest_program!(
    open_the_application_services,
    "    adr  x1, 9f",
    "    svc  #0x1f",
    "    mov  x19, x1             // the sm: session",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #16            // RegisterClient, the process ID",
    "    str  w10, [x9]",
    "    mov  w10, #0x80000000",
    "    str  w10, [x9, #4]",
    "    mov  w10, #1",
    "    str  w10, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    adr  x20, 8f             // the next name",
    "    mov  x22, #0             // the count",
    "    mov  x23, #0             // the Results",
    "1:  ldr  x11, [x20], #8",
    "    cbz  x11, 2f",
    "    mov  w10, #17            // GetServiceHandle",
    "    str  w10, [x9]",
    "    mov  w10, #2",
    "    str  w10, [x9, #4]",
    "    str  x11, [x9, #8]",
    "    mov  x0, x19",
    "    svc  #0x21",
    "    ldr  w10, [x9, #4]       // the special header flag",
    "    tbz  w10, #31, 3f",
    "    ldr  w10, [x9, #16]      // the Result after the handle",
    "    b    4f",
    "3:  ldr  w10, [x9, #8]       // the Result",
    "4:  orr  x23, x23, x10",
    "    add  x22, x22, #1",
    "    b    1b",
    "2:  svc  #0x07",
    "    .p2align 3",
    "    .p2align 3",
    "8:  .ascii \"aoc:u\\0\\0\\0\"",
    "    .ascii \"acc:u0\\0\\0\"",
    "    .ascii \"ectx:aw\\0\"",
    "    .ascii \"pctl\\0\\0\\0\\0\"",
    "    .ascii \"pctl:a\\0\\0\"",
    "    .ascii \"pctl:r\\0\\0\"",
    "    .ascii \"pctl:s\\0\\0\"",
    "    .quad 0",
    "9:  .asciz \"sm:\"",
);

// svcBreak (0x26): W0 the reason, X1 the address and X2 the size of the
// data. A PostLoadDll break that only notifies (bit 31).
guest_program!(
    break_that_only_notifies,
    "    movz w0, #0x8000, lsl #16",
    "    orr  w0, w0, #4          // PostLoadDll, notification only",
    "    mov  x1, #0",
    "    mov  x2, #0",
    "    svc  #0x26",
    "    mov  x19, x0",
    "    svc  #0x07",
);

// svcCancelSynchronization of the current thread (X19), then
// svcWaitSynchronization for a thread that never starts, with a timeout of
// 1 ms, twice (X20 and X21), then svcCancelSynchronization of handle 0x1234
// (X22).
guest_program!(
    cancel_synchronization,
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    movz x3, #0x20, lsl #32  // the heap, as the stack",
    "    mov  w4, #0x2c",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    sub  sp, sp, #0x10",
    "    str  w1, [sp]",
    "    mov  w0, #0xffff8000     // the current thread",
    "    svc  #0x19",
    "    mov  x19, x0",
    "    mov  x1, sp",
    "    mov  w2, #1",
    "    movz x3, #0x4240",
    "    movk x3, #0xf, lsl #16   // 1 ms",
    "    svc  #0x18",
    "    mov  x20, x0",
    "    mov  x1, sp",
    "    mov  w2, #1",
    "    movz x3, #0x4240",
    "    movk x3, #0xf, lsl #16",
    "    svc  #0x18",
    "    mov  x21, x0",
    "    mov  w0, #0x1234",
    "    svc  #0x19",
    "    mov  x22, x0",
    "    svc  #0x07",
    "1:  brk  #0",
);

// svcCancelSynchronization of a thread that waits: thread B waits with no
// timeout for thread C, which never starts. The main thread sleeps 1 ms,
// cancels the wait of B (X19), and waits for B to exit (X20). B writes the
// result of its wait at heap + 0x100 (X21).
guest_program!(
    cancel_a_waiting_thread,
    "    adr  x1, 2f",
    "    mov  x2, #0",
    "    movz x3, #0x20, lsl #32  // the heap",
    "    mov  w4, #0x2c",
    "    mov  w5, #0",
    "    svc  #0x08               // C",
    "    mov  w2, w1              // the argument of B: the handle of C",
    "    adr  x1, 1f",
    "    movz x3, #0x20, lsl #32",
    "    add  x3, x3, #0x8, lsl #12 // the stack of B",
    "    mov  w4, #0x2c",
    "    mov  w5, #0",
    "    svc  #0x08               // B",
    "    mov  w23, w1",
    "    mov  w0, w23",
    "    svc  #0x09               // svcStartThread",
    "    movz x0, #0x4240",
    "    movk x0, #0xf, lsl #16   // 1 ms",
    "    svc  #0x0b               // svcSleepThread",
    "    mov  w0, w23",
    "    svc  #0x19",
    "    mov  x19, x0",
    "    sub  sp, sp, #0x10",
    "    str  w23, [sp]",
    "    mov  x1, sp",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    mov  x20, x0",
    "    movz x9, #0x20, lsl #32",
    "    ldr  w21, [x9, #0x100]",
    "    svc  #0x07",
    "1:  sub  sp, sp, #0x10",
    "    str  w0, [sp]",
    "    mov  x1, sp",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    movz x9, #0x20, lsl #32",
    "    str  w0, [x9, #0x100]",
    "    svc  #0x0a               // svcExitThread",
    "2:  brk  #0",
);

// svcWaitForAddress with the ArbitrationType 3, WaitIfEqual64, on the
// s64 0x1_0000_0002 at the start of the heap: with the low word only
// (InvalidState), with the whole value and no timeout (TimedOut), and at an
// address that is not 8-byte aligned (InvalidAddress).
guest_program!(
    wait_for_address_if_equal_64,
    "    movz x9, #0x20, lsl #32  // the heap",
    "    movz x10, #2",
    "    movk x10, #1, lsl #32",
    "    str  x10, [x9]",
    "    mov  x0, x9",
    "    mov  w1, #3",
    "    mov  x2, #2",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x19, x0",
    "    mov  x0, x9",
    "    mov  w1, #3",
    "    mov  x2, x10",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x20, x0",
    "    add  x0, x9, #4",
    "    mov  w1, #3",
    "    mov  x2, #0",
    "    mov  x3, #0",
    "    svc  #0x34",
    "    mov  x21, x0",
    "    svc  #0x07",
    "1:  brk  #0",
);

// svcBreak with Panic and a Result code of 4 bytes.
guest_program!(
    break_with_a_result,
    "    mov  w0, #0              // Panic",
    "    adr  x1, 1f",
    "    mov  x2, #4",
    "    svc  #0x26",
    "    svc  #0x07",
    "1:  .word 0xd401",
);

// svcBreak with a frame chain that the program makes: X29 points to a frame
// record whose return address is label 1, which points to a second record
// with label 2 and no next record. X30 is label 3. Labels 1, 2 and 3 follow
// the svc, 4 bytes apart.
guest_program!(
    break_in_a_frame_chain,
    "    sub  sp, sp, #0x40",
    "    adr  x10, 1f",
    "    adr  x11, 2f",
    "    add  x12, sp, #0x20",
    "    stp  x12, x10, [sp]",
    "    stp  xzr, x11, [sp, #0x20]",
    "    mov  x29, sp",
    "    adr  x30, 3f",
    "    mov  w0, #0              // Panic",
    "    mov  x1, #0",
    "    mov  x2, #0",
    "    svc  #0x26",
    "1:  nop",
    "2:  nop",
    "3:  nop",
);

// A read of address 0 in a frame chain: X29 points to a frame record whose
// return address is label 1, with no next record. X30 is label 2. Labels 1
// and 2 follow the read, 4 bytes apart.
guest_program!(
    fault_in_a_frame_chain,
    "    sub  sp, sp, #0x20",
    "    adr  x10, 1f",
    "    stp  xzr, x10, [sp]",
    "    mov  x29, sp",
    "    adr  x30, 2f",
    "    mov  x9, #0",
    "    ldr  x0, [x9]",
    "1:  nop",
    "2:  nop",
);

// svcBreak with X30 equal to the return address of the first frame
// record (label 1), as after a function saved X30 in its record.
guest_program!(
    break_with_x30_in_the_frame,
    "    sub  sp, sp, #0x40",
    "    adr  x10, 1f",
    "    stp  xzr, x10, [sp]",
    "    mov  x29, sp",
    "    mov  x30, x10",
    "    mov  w0, #0              // Panic",
    "    mov  x1, #0",
    "    mov  x2, #0",
    "    svc  #0x26",
    "1:  nop",
);

// svcBreak with Assert and 6 bytes of data.
guest_program!(
    break_with_data,
    "    mov  w0, #1              // Assert",
    "    adr  x1, 1f",
    "    mov  x2, #6",
    "    svc  #0x26",
    "    svc  #0x07",
    "1:  .byte 1, 2, 3, 4, 5, 6",
);

guest_program!(
    connect_to_an_unknown_port,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "1:  .asciz \"xyz\"",
);

guest_program!(
    connect_with_a_long_name,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mov  x19, x0",
    "    svc  #0x07",
    "1:  .ascii \"twelve_chars\"",
    "    .byte 0",
);

guest_program!(
    fill_the_handle_table,
    "    mov  x20, #0",
    "1:  adr  x1, 2f",
    "    svc  #0x1f",
    "    cbnz w0, 3f",
    "    add  x20, x20, #1",
    "    b    1b",
    "3:  mov  x19, x0",
    "    svc  #0x07",
    "2:  .asciz \"sm:\"",
);

// A CMIF control message to sm:: HIPC type 5, 8 raw words, and the CMIF
// header at offset 16 with the method ID in W11.
guest_program!(
    query_pointer_buffer_size,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mov  x19, x1",
    "    mov  w11, #3             // QueryPointerBufferSize",
    "    bl   2f",
    "    mov  x20, x0             // the Result of svcSendSyncRequest",
    "    ldr  w21, [x9, #16]      // \"SFCO\"",
    "    ldr  w22, [x9, #24]      // the CMIF Result",
    "    ldrh w23, [x9, #32]      // the u16 output",
    "    svc  #0x07",
    "2:  mrs  x9, tpidrro_el0",
    "    mov  w10, #5",
    "    str  w10, [x9]",
    "    mov  w10, #8",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16",
    "    str  w10, [x9, #16]",
    "    str  w11, [x9, #24]",
    "    mov  x0, x19",
    "    mov  x12, x30",
    "    svc  #0x21",
    "    ret  x12",
    "1:  .asciz \"sm:\"",
);

guest_program!(
    unimplemented_control_command,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "    mrs  x9, tpidrro_el0",
    "    mov  w10, #5",
    "    str  w10, [x9]",
    "    mov  w10, #8",
    "    str  w10, [x9, #4]",
    "    movz w10, #0x4653",
    "    movk w10, #0x4943, lsl #16",
    "    str  w10, [x9, #16]",
    "    mov  w10, #1",
    "    str  w10, [x9, #24]      // CopyFromCurrentDomain",
    "    mov  x0, x1",
    "    svc  #0x21",
    "1:  .asciz \"sm:\"",
);

guest_program!(
    connect_with_an_11_byte_name,
    "    adr  x1, 1f",
    "    svc  #0x1f",
    "1:  .asciz \"elevenchars\"",
);

// EL0 reads of the counter registers trap to EL1, and the kernel answers.
guest_program!(
    read_the_counter,
    "    mrs  x19, cntfrq_el0",
    "    mrs  x20, cntpct_el0",
    "    mrs  x21, cntvct_el0",
    "    mrs  xzr, cntpct_el0",
    "    mrs  x22, cntpct_el0",
    "    svc  #0x07",
);

// svcSleepThread (0xb): X0 is the time in nanoseconds.
guest_program!(
    read_the_counter_around_a_sleep,
    "    mrs  x19, cntpct_el0",
    "    movz x0, #0x2d00",
    "    movk x0, #0x131, lsl #16 // 20000000 ns: 20 ms",
    "    svc  #0x0b",
    "    mrs  x20, cntpct_el0",
    "    svc  #0x07",
);

guest_program!(
    yield_and_sleep_errors,
    "    movn x0, #0              // -1: yield with core migration",
    "    svc  #0x0b",
    "    movn x0, #2              // -3",
    "    svc  #0x0b",
);

guest_program!(read_a_timer_control_register, "    mrs  x0, cntp_ctl_el0");

// svcMapMemory (0x4) and svcUnmapMemory (0x5): X0 is the destination, X1
// the source, X2 the size. Heap pages A and B at 0x2000000000 and
// 0x2000001000 go to 0x2201000000 and 0x2201001000 in the stack region,
// after the main thread stack.
guest_program!(
    map_heap_to_the_stack_region,
    "    movz x19, #0x20, lsl #32 // heap page A",
    "    add  x25, x19, #0x1000   // heap page B",
    "    movz x20, #0x22, lsl #32",
    "    movk x20, #0x0100, lsl #16 // stack region + 16 MiB",
    "    add  x26, x20, #0x1000",
    "    mov  x0, x20",
    "    mov  x1, x19",
    "    mov  x2, #0x1000",
    "    svc  #0x04",
    "    mov  x21, x0",
    "    mov  x0, x26",
    "    mov  x1, x25",
    "    mov  x2, #0x1000",
    "    svc  #0x04",
    "    mov  x9, #0x5a",
    "    str  x9, [x20]           // through the new address",
    "    mov  x0, x20",
    "    mov  x1, x25             // page B is not the source of x20",
    "    mov  x2, #0x1000",
    "    svc  #0x05",
    "    mov  x22, x0",
    "    mov  x0, x20",
    "    mov  x1, x19",
    "    mov  x2, #0x1000",
    "    svc  #0x05",
    "    mov  x23, x0",
    "    ldr  x24, [x19]          // the source has the data",
    "    svc  #0x07",
);

guest_program!(
    read_a_mapped_source,
    "    movz x19, #0x20, lsl #32",
    "    ldr  x9, [x19]           // the TLB now has the source as readable",
    "    movz x0, #0x22, lsl #32",
    "    movk x0, #0x0100, lsl #16",
    "    mov  x1, x19",
    "    mov  x2, #0x1000",
    "    svc  #0x04",
    "    ldr  x9, [x19]           // a permission fault: the source is ---",
);

guest_program!(loop_forever, "1:  b    1b");

// svcCreateThread (0x8): X1 entry, X2 argument, X3 stack top, W4 priority,
// W5 processor ID; W1 returns the handle. svcStartThread (0x9): W0 handle.
// svcExitThread (0xa). The new thread runs on core 1. It writes its X0, its
// TPIDRRO_EL0 and its stack pointer to the heap after a flag, sets the flag,
// and exits after the main thread sets a second flag. The main thread
// starts it twice, waits for the first flag and sets the second one.
guest_program!(
    create_and_start_a_thread,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12 // stack top: heap + 0x10000",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  x20, x0",
    "    mov  x21, x1",
    "    mov  w0, w21",
    "    svc  #0x09",
    "    mov  x22, x0",
    "    mov  w0, w21",
    "    svc  #0x09",
    "    mov  x23, x0",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    ldp  x24, x25, [x19, #8]",
    "    ldr  x26, [x19, #24]",
    "    mov  x9, #1",
    "    str  x9, [x19, #32]",
    "    svc  #0x07",
    "2:  str  x0, [x0, #8]",
    "    mrs  x9, tpidrro_el0",
    "    str  x9, [x0, #16]",
    "    mov  x9, sp",
    "    str  x9, [x0, #24]",
    "    mov  x9, #1",
    "    stlr x9, [x0]",
    "    add  x10, x0, #32",
    "3:  ldar x9, [x10]",
    "    cbz  x9, 3b",
    "    svc  #0x0a",
    "    brk  #0",
);

// svcGetThreadPriority (0xc): W1 the thread handle; W1 returns the
// priority. The main thread asks for its own priority through the
// pseudo-handle, creates a thread of priority 0x30 and asks for its
// priority, then asks with a handle that is not in the table.
guest_program!(
    get_thread_priority,
    "    movz x1, #0xffff, lsl #16",
    "    movk x1, #0x8000         // CUR_THREAD_HANDLE",
    "    svc  #0x0c",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    movz x1, #0x40, lsl #32  // the entry: never started",
    "    mov  x2, #0",
    "    movz x3, #0x20, lsl #32  // the stack top: the heap",
    "    mov  w4, #0x30",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    svc  #0x0c",
    "    mov  x21, x0",
    "    mov  x22, x1",
    "    mov  x1, #0x1234",
    "    svc  #0x0c",
    "    mov  x23, x0",
    "    svc  #0x07",
);

// svcGetThreadId (0x25): W1 the thread handle; X1 returns the ID. The main
// thread asks for its own ID through the pseudo-handle, creates a thread
// and asks for its ID, then asks with a handle that is not in the table.
guest_program!(
    get_thread_id,
    "    movz x1, #0xffff, lsl #16",
    "    movk x1, #0x8000         // CUR_THREAD_HANDLE",
    "    svc  #0x25",
    "    mov  x19, x0",
    "    mov  x20, x1",
    "    movz x1, #0x40, lsl #32  // the entry: never started",
    "    mov  x2, #0",
    "    movz x3, #0x20, lsl #32  // the stack top: the heap",
    "    mov  w4, #0x30",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    svc  #0x25",
    "    mov  x21, x0",
    "    mov  x22, x1",
    "    mov  x1, #0x1234",
    "    svc  #0x25",
    "    mov  x23, x0",
    "    svc  #0x07",
);

// svcSetThreadCoreMask (0xf): W0 the thread, W1 the ideal core, X2 the
// affinity mask. The main thread runs on core 0 and spins until a flag is
// set. First it creates a thread of priority 0x3f on core 0 and moves it to
// core 1, where it can run and set the flag. Then the main thread moves
// itself to core 2, and starts a second thread of priority 0x3f on core 0,
// which can run only if the main thread left core 0.
guest_program!(
    set_thread_core_mask_moves_threads,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    stp  xzr, xzr, [x19]",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x20, x1",
    "    mov  w0, w20",
    "    mov  w1, #1",
    "    mov  x2, #0b10",
    "    svc  #0x0f",
    "    mov  x21, x0",
    "    mov  w0, w20",
    "    svc  #0x09",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000         // CUR_THREAD_HANDLE",
    "    mov  w1, #2",
    "    mov  x2, #0b100",
    "    svc  #0x0f",
    "    mov  x22, x0",
    "    adr  x1, 2f",
    "    add  x2, x19, #8",
    "    add  x3, x19, #0x20, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    add  x10, x19, #8",
    "3:  ldar x9, [x10]",
    "    cbz  x9, 3b",
    "    svc  #0x07",
    "2:  mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
);

// The main thread on core 0 moves a thread between cores 2 and 1, 3000
// times. The thread yields in a loop (svcSleepThread 0) and counts its
// yields. After each move, the main thread spins until the count goes up by
// two, so the thread must run on its new core after a yield.
guest_program!(
    move_a_thread_that_yields,
    "    movz x19, #0x20, lsl #32 // the heap: the count",
    "    str  xzr, [x19]",
    "    adr  x1, 3f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  x20, x1             // the thread",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    mov  x21, #3000          // the moves",
    "    mov  x22, #1             // the core of the thread",
    "1:  eor  x22, x22, #3        // 1 and 2 in turn",
    "    mov  w0, w20",
    "    mov  w1, w22",
    "    mov  x2, #1",
    "    lsl  x2, x2, x22",
    "    svc  #0x0f",
    "    ldar x9, [x19]",
    "    add  x9, x9, #2",
    "2:  ldar x10, [x19]",
    "    cmp  x10, x9",
    "    b.lo 2b",
    "    subs x21, x21, #1",
    "    b.ne 1b",
    "    svc  #0x07",
    "3:  mov  x19, x0",
    "4:  mov  x0, #0",
    "    svc  #0x0b",
    "    ldr  x9, [x19]",
    "    add  x9, x9, #1",
    "    stlr x9, [x19]",
    "    b    4b",
);

// The main thread moves itself between cores 1 and 0, 2000 times. Each
// move needs the core that the thread leaves to wake its new core.
guest_program!(
    move_the_current_thread_back_and_forth,
    "    mov  x21, #2000",
    "    mov  x22, #0             // the core of the thread",
    "1:  eor  x22, x22, #1",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000         // CUR_THREAD_HANDLE",
    "    mov  w1, w22",
    "    mov  x2, #1",
    "    lsl  x2, x2, x22",
    "    svc  #0x0f",
    "    subs x21, x21, #1",
    "    b.ne 1b",
    "    svc  #0x07",
);

// svcSetThreadCoreMask errors on a created thread: a mask with core 6,
// which the process does not have; an empty mask; ideal core 2 outside the
// mask; ideal core 64; a handle that is not in the table. Then -3 (keep the
// ideal core 1) with a mask without core 1, -3 with a mask with it, and -2
// (the default core of the process).
guest_program!(
    set_thread_core_mask_errors,
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    movz x3, #0x20, lsl #32",
    "    mov  w4, #0x30",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  x19, x1",
    "    mov  w0, w19",
    "    mov  w1, #1",
    "    mov  x2, #0x42",
    "    svc  #0x0f",
    "    mov  x20, x0",
    "    mov  w0, w19",
    "    mov  x2, #0",
    "    svc  #0x0f",
    "    mov  x21, x0",
    "    mov  w0, w19",
    "    mov  w1, #2",
    "    mov  x2, #0b10",
    "    svc  #0x0f",
    "    mov  x22, x0",
    "    mov  w0, w19",
    "    mov  w1, #64",
    "    svc  #0x0f",
    "    mov  x23, x0",
    "    mov  w0, #0x1234",
    "    mov  w1, #1",
    "    svc  #0x0f",
    "    mov  x24, x0",
    "    mov  w0, w19",
    "    mov  w1, #-3",
    "    mov  x2, #0b100",
    "    svc  #0x0f",
    "    mov  x25, x0",
    "    mov  w0, w19",
    "    mov  x2, #0b110",
    "    svc  #0x0f",
    "    mov  x26, x0",
    "    mov  w0, w19",
    "    mov  w1, #-2",
    "    mov  x2, #0",
    "    svc  #0x0f",
    "    mov  x27, x0",
    "    svc  #0x07",
    "1:  brk  #0",
);

// A thread S of priority 0x20 spins on core 1 until a flag at heap + 8 is
// set. Then svcSetThreadCoreMask of the main thread (core 0) with no ideal
// core (-1) and the cores 1 and 2: on core 1, S would never let it run.
// svcGetThreadCoreMask then gives the ideal core -1 and the mask.
// Then a thread of priority 0x3f on core 0 sets a flag, while the main
// thread spins until it sees the flag. Then it sets the flag of S.
guest_program!(
    set_thread_core_mask_without_an_ideal_core,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    stp  xzr, xzr, [x19]",
    "    adr  x1, 3f",
    "    add  x2, x19, #8",
    "    add  x3, x19, #0x20, lsl #12",
    "    mov  w4, #0x20",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000         // CUR_THREAD_HANDLE",
    "    mov  w1, #-1",
    "    mov  x2, #0b110",
    "    svc  #0x0f",
    "    mov  x20, x0",
    "    movz x2, #0xffff, lsl #16",
    "    movk x2, #0x8000         // CUR_THREAD_HANDLE",
    "    svc  #0x0e",
    "    mov  x21, x0",
    "    mov  x22, x1",
    "    mov  x23, x2",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    mov  x9, #1",
    "    add  x10, x19, #8",
    "    stlr x9, [x10]",
    "    svc  #0x07",
    "2:  mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
    "3:  ldar x9, [x0]",
    "    cbz  x9, 3b",
    "    svc  #0x0a",
);

// The main thread (core 0) disables its preemption (TLS + 0x100), and
// starts a thread H of a higher priority on core 0. Then it sets a marker
// at heap + 8, reads its interrupt flag (TLS + 0x102), enables its
// preemption and calls svcSynchronizePreemptionState (0x36). H keeps the
// marker that it sees at heap.
guest_program!(
    pinned_thread,
    "    movz x19, #0x20, lsl #32 // the heap",
    "    stp  xzr, xzr, [x19]",
    "    mrs  x20, tpidrro_el0",
    "    mov  w9, #1",
    "    strh w9, [x20, #0x100]   // preemption disabled",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x20",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    mov  x9, #1",
    "    str  x9, [x19, #8]       // the marker",
    "    ldrh w21, [x20, #0x102]  // the interrupt flag",
    "    strh wzr, [x20, #0x100]  // preemption enabled",
    "    svc  #0x36",
    "    ldrh w23, [x20, #0x102]  // the flag after the SVC",
    "    ldr  x22, [x19]          // the marker that H saw",
    "    svc  #0x07",
    "2:  ldr  x9, [x0, #8]",
    "    str  x9, [x0]",
    "    svc  #0x0a",
);

// The checks of svcArbitrateLock (0x1a), svcArbitrateUnlock (0x1b),
// svcWaitProcessWideKeyAtomic (0x1c) and svcSignalProcessWideKey (0x1d),
// with the lock at the heap and the key 8 bytes after it.
guest_program!(
    lock_and_condition_variable_checks,
    "    movz x9, #0x20, lsl #32  // the heap: the lock",
    "    str  xzr, [x9]",
    "    mov  w0, #0x1234",
    "    add  x1, x9, #1          // not aligned",
    "    mov  w2, #0x99",
    "    svc  #0x1a",
    "    mov  x19, x0",
    "    mov  w0, #0x1234",
    "    movz x1, #0xff80, lsl #32",
    "    movk x1, #0xffff, lsl #48 // a kernel address",
    "    svc  #0x1a",
    "    mov  x20, x0",
    "    mov  w0, #0x1234",
    "    mov  x1, x9              // the lock is free: it changed",
    "    svc  #0x1a",
    "    mov  x21, x0",
    "    movz w10, #0x1234",
    "    movk w10, #0x4000, lsl #16",
    "    str  w10, [x9]           // 0x1234 holds the lock, with waiters",
    "    mov  w0, #0x1234",
    "    mov  x1, x9",
    "    svc  #0x1a",
    "    mov  x22, x0             // 0x1234 is not a thread",
    "    add  x0, x9, #2",
    "    svc  #0x1b",
    "    mov  x23, x0",
    "    mov  x0, x9",
    "    svc  #0x1b               // no waiter: the lock becomes 0",
    "    mov  x24, x0",
    "    mov  w10, #0x99",
    "    str  w10, [x9]           // the thread holds the lock",
    "    mov  x0, x9",
    "    add  x1, x9, #9          // the key, aligned down to 8",
    "    mov  w2, #0x99",
    "    mov  x3, #0              // no wait",
    "    svc  #0x1c",
    "    mov  x25, x0",
    "    ldr  w26, [x9]           // the lock",
    "    ldr  w27, [x9, #8]       // the key",
    "    add  x0, x9, #8",
    "    mov  w1, #-1",
    "    svc  #0x1d",
    "    ldr  w28, [x9, #8]       // the key: no waiter",
    "    svc  #0x07",
);

// The main thread reads the word at 0x110 of its thread-local region,
// then starts a thread on core 1 that writes the same word of its own
// region to the heap and sets a flag.
guest_program!(
    read_the_thread_handles,
    "    mrs  x9, tpidrro_el0",
    "    ldr  w19, [x9, #0x110]",
    "    movz x20, #0x20, lsl #32 // the heap",
    "    stp  xzr, xzr, [x20]",
    "    adr  x1, 2f",
    "    mov  x2, x20",
    "    add  x3, x20, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  x21, x1             // the handle of the new thread",
    "    mov  w0, w21",
    "    svc  #0x09",
    "1:  ldar x9, [x20]",
    "    cbz  x9, 1b",
    "    ldr  w22, [x20, #8]",
    "    svc  #0x07",
    "2:  mrs  x9, tpidrro_el0",
    "    ldr  w10, [x9, #0x110]",
    "    str  w10, [x0, #8]",
    "    mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
);

// svcSetThreadPriority (0xd): W0 the thread, W1 the priority. The main
// thread (priority 0x2c, core 0) starts a thread of priority 0x2d on core
// 0, which sets a flag. Then it gives itself priority 0x2e: the other
// thread runs at once, so the main thread sees the flag after the svc,
// with no wait. Then GetThreadPriority, and the errors: priority 0x40, the
// kernel priority 3, and a handle that is not in the table.
guest_program!(
    set_thread_priority,
    "    movz x19, #0x20, lsl #32 // the heap: the flag",
    "    str  xzr, [x19]",
    "    adr  x1, 1f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2d",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000         // CUR_THREAD_HANDLE",
    "    mov  w1, #0x2e",
    "    svc  #0x0d",
    "    mov  x20, x0",
    "    ldr  x21, [x19]          // the flag, with no wait",
    "    movz x1, #0xffff, lsl #16",
    "    movk x1, #0x8000",
    "    svc  #0x0c",
    "    mov  x22, x1",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000",
    "    mov  w1, #0x40",
    "    svc  #0x0d",
    "    mov  x23, x0",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000",
    "    mov  w1, #3",
    "    svc  #0x0d",
    "    mov  x24, x0",
    "    mov  w0, #0x1234",
    "    mov  w1, #0x30",
    "    svc  #0x0d",
    "    mov  x25, x0",
    "    svc  #0x07",
    "1:  mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
);

// svcGetCurrentProcessorNumber (0x10) on core 0, then after a move of the
// main thread to core 2.
guest_program!(
    get_current_processor_number,
    "    svc  #0x10",
    "    mov  x19, x0",
    "    movz x0, #0xffff, lsl #16",
    "    movk x0, #0x8000         // CUR_THREAD_HANDLE",
    "    mov  w1, #2",
    "    mov  x2, #0b100",
    "    svc  #0x0f",
    "    svc  #0x10",
    "    mov  x20, x0",
    "    svc  #0x07",
);

// The main thread (core 0) raises a runnable thread of core 1 above the
// thread that core 1 runs. A (priority 0x2c, core 1) marks that it runs,
// then spins until a flag is set. B (priority 0x3f, core 1) sets the flag.
// The main thread waits until A runs, starts B, and gives B priority
// 0x20: core 1 must stop A for B, or A spins for ever.
guest_program!(
    raise_a_thread_of_another_core,
    "    movz x19, #0x20, lsl #32 // the heap: [0] A runs, [8] the flag",
    "    stp  xzr, xzr, [x19]",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    adr  x1, 4f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x20, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w20, w1             // B",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    mov  w0, w20",
    "    mov  w1, #0x20",
    "    svc  #0x0d",
    "    mov  x21, x0",
    "    add  x10, x19, #8",
    "5:  ldar x9, [x10]",
    "    cbz  x9, 5b",
    "    svc  #0x07",
    "2:  mov  x9, #1             // A",
    "    stlr x9, [x0]",
    "    add  x10, x0, #8",
    "3:  ldar x9, [x10]",
    "    cbz  x9, 3b",
    "    svc  #0x0a",
    "4:  mov  x9, #1             // B",
    "    add  x10, x0, #8",
    "    stlr x9, [x10]",
    "    svc  #0x0a",
);

// svcCreateThread with a priority above 0x3f, the cores 6 and -3, and the
// default core -2; svcStartThread with a handle that is not in the table,
// and with the main thread, which runs; then svcCreateThread with the
// kernel priority 3.
guest_program!(
    thread_errors,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    mov  x3, x19",
    "    mov  w4, #0x40",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x20, x0",
    "    adr  x1, 1f",
    "    mov  w4, #0x3f",
    "    mov  w5, #6",
    "    svc  #0x08",
    "    mov  x21, x0",
    "    adr  x1, 1f",
    "    mov  w5, #-3",
    "    svc  #0x08",
    "    mov  x22, x0",
    "    adr  x1, 1f",
    "    mov  w5, #-2",
    "    svc  #0x08",
    "    mov  x23, x0",
    "    mov  x24, x1",
    "    mov  w0, #0x99",
    "    svc  #0x09",
    "    mov  x25, x0",
    "    mov  w0, #1              // the main thread",
    "    svc  #0x09",
    "    mov  x26, x0",
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    mov  x3, x19",
    "    mov  w4, #3",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x27, x0",
    "    svc  #0x07",
    "1:  svc  #0x0a",
);

// Thread A writes into its thread-local region and exits. The main thread
// waits for it, closes its handle, then creates thread B, which reads the
// same place in its region, and waits for it too.
guest_program!(
    reuse_a_thread_local_region,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x20, x1",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    str  w20, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    mov  w0, w20",
    "    svc  #0x16",
    "    mov  x21, x0",
    "    adr  x1, 3f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x24, x1",
    "    mov  w0, w24",
    "    svc  #0x09",
    "    str  w24, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    ldp  x22, x23, [x19]",
    "    svc  #0x07",
    "2:  mrs  x9, tpidrro_el0",
    "    mov  x10, #0x55",
    "    str  x10, [x9, #0x100]",
    "    svc  #0x0a",
    "3:  mrs  x9, tpidrro_el0",
    "    ldr  x10, [x9, #0x100]",
    "    stp  x9, x10, [x0]",
    "    svc  #0x0a",
);

// svcWaitSynchronization (0x18): X1 the address of the handles, W2 their
// number, X3 the timeout; W1 returns the index. The thread runs on core 0
// with a lower priority than the main thread, so it runs only while the
// main thread waits. The main thread waits for it with a timeout of zero,
// with no limit, and again after it exited.
guest_program!(
    wait_for_a_thread,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x21, x1",
    "    mov  w9, #1              // the main thread",
    "    add  x10, x19, #0x100",
    "    stp  w9, w21, [x10]",
    "    mov  w0, w21",
    "    svc  #0x09",
    "    add  x1, x19, #0x104",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x20, x0",
    "    add  x1, x19, #0x100     // the main thread, then the thread",
    "    mov  w2, #2",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    mov  x22, x0",
    "    mov  x23, x1",
    "    ldr  x24, [x19]",
    "    add  x1, x19, #0x104",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x25, x0",
    "    mov  x26, x1",
    "    svc  #0x07",
    "2:  mov  x9, #1",
    "    str  x9, [x0]",
    "    svc  #0x0a",
);

// Waiters W1 and W2 (core 0, priority 0x30) wait for thread T (core 0,
// priority 0x3f), which exits. T runs only when both waiters wait. The
// main thread creates W1 first, but starts W2 first, so W2 begins to wait
// first. Each waiter adds its argument (1 or 2) to a list at heap + 0x200
// when it wakes, then exits.
guest_program!(
    wake_waiters_in_order,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 1f",
    "    mov  x2, #1",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x30",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x21, x1",
    "    adr  x1, 1f",
    "    mov  x2, #2",
    "    add  x3, x19, #0x20, lsl #12",
    "    mov  w4, #0x30",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x22, x1",
    "    adr  x1, 2f",
    "    mov  x2, #0",
    "    add  x3, x19, #0x30, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x23, x1",
    "    str  w23, [x19, #0x100]",
    "    mov  w0, w22",
    "    svc  #0x09",
    "    mov  w0, w21",
    "    svc  #0x09",
    "    mov  w0, w23",
    "    svc  #0x09",
    "    str  w21, [x19, #0x104]",
    "    add  x1, x19, #0x104",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    str  w22, [x19, #0x104]",
    "    add  x1, x19, #0x104",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    ldr  x20, [x19, #0x200]",
    "    add  x10, x19, #0x208",
    "    ldp  x24, x25, [x10]",
    "    svc  #0x07",
    "1:  mov  x20, x0            // W1 and W2",
    "    movz x19, #0x20, lsl #32",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    ldr  x9, [x19, #0x200]",
    "    add  x10, x19, #0x208",
    "    str  x20, [x10, x9, lsl #3]",
    "    add  x9, x9, #1",
    "    str  x9, [x19, #0x200]",
    "    svc  #0x0a",
    "2:  svc  #0x0a              // T",
);

// svcWaitSynchronization with 0x41 handles, an address that is not
// mapped, the pseudo-handle of the process, no handles for 1 ms, and the
// main thread itself for 1 ms.
guest_program!(
    wait_errors,
    "    movz x19, #0x20, lsl #32",
    "    mov  x1, x19",
    "    mov  w2, #0x41",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x20, x0",
    "    mov  x1, #0",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x21, x0",
    "    mov  w9, #0x8001",
    "    movk w9, #0xffff, lsl #16",
    "    str  w9, [x19]",
    "    mov  x1, x19",
    "    mov  w2, #1",
    "    mov  x3, #0",
    "    svc  #0x18",
    "    mov  x22, x0",
    "    mrs  x24, cntpct_el0",
    "    mov  x1, x19",
    "    mov  w2, #0",
    "    movz x3, #0x4240",
    "    movk x3, #0xf, lsl #16   // 1 ms",
    "    svc  #0x18",
    "    mov  x23, x0",
    "    mrs  x25, cntpct_el0",
    "    mov  w9, #1",
    "    str  w9, [x19]",
    "    mov  x1, x19",
    "    mov  w2, #1",
    "    movz x3, #0x4240",
    "    movk x3, #0xf, lsl #16",
    "    svc  #0x18",
    "    mov  x26, x0",
    "    svc  #0x07",
);

// The main thread starts a thread of a higher priority on its own core.
// The thread sets a flag and exits before svcStartThread returns.
guest_program!(
    start_a_thread_of_a_higher_priority,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 1f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x20",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    ldr  x20, [x19]",
    "    svc  #0x07",
    "1:  mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
);

// Thread L (core 1, priority 0x3f) counts its starts, sets the Z flag,
// marks that it runs, then spins at EL0 until thread H sets a flag. The
// main thread waits until L runs, then starts H (core 1, priority 0x20)
// and waits for L to exit. H runs only if it preempts L. L then writes the
// flag of H, its count of starts and its Z flag.
guest_program!(
    preempt_a_spinning_thread,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  x21, x1",
    "    mov  w0, w21",
    "    svc  #0x09",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    adr  x1, 4f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x20, lsl #12",
    "    mov  w4, #0x20",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    str  w21, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    mov  x20, x0",
    "    ldp  x22, x23, [x19, #16]",
    "    ldr  x24, [x19, #32]",
    "    svc  #0x07",
    "2:  ldr  x9, [x0, #24]       // L",
    "    add  x9, x9, #1",
    "    str  x9, [x0, #24]",
    "    cmp  x9, x9              // Z = 1",
    "    mov  x9, #1",
    "    stlr x9, [x0]",
    "    add  x10, x0, #8",
    "3:  ldar x9, [x10]",
    "    cbz  x9, 3b",
    "    cset x11, eq",
    "    str  x9, [x0, #16]",
    "    str  x11, [x0, #32]",
    "    svc  #0x0a",
    "4:  mov  x9, #2             // H",
    "    add  x10, x0, #8",
    "    stlr x9, [x10]",
    "    svc  #0x0a",
);

// Thread S (core 1, priority 0x20) sleeps for 20 ms, then sets a flag.
// Threads of priority 0x3f on cores 1 to 5 and the main thread on core 0
// spin until the flag is set, so no core waits when S wakes. The main
// thread starts them in much less than 20 ms.
guest_program!(
    wake_a_thread_on_a_busy_core,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 3f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x20",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    mov  x20, #1",
    "1:  adr  x1, 4f",
    "    mov  x2, x19",
    "    add  x9, x20, #1",
    "    add  x3, x19, x9, lsl #16 // stack top: heap + (core + 1) * 0x10000",
    "    mov  w4, #0x3f",
    "    mov  w5, w20",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "    add  x20, x20, #1",
    "    cmp  x20, #6",
    "    b.ne 1b",
    "2:  ldar x9, [x19]",
    "    cbz  x9, 2b",
    "    mov  x21, x9",
    "    svc  #0x07",
    "3:  mov  x20, x0            // S",
    "    movz x0, #0x2d00",
    "    movk x0, #0x131, lsl #16 // 20 ms",
    "    svc  #0x0b",
    "    mov  x9, #1",
    "    stlr x9, [x20]",
    "    svc  #0x0a",
    "4:  ldar x9, [x0]",
    "    cbz  x9, 4b",
    "    svc  #0x0a",
);

// The main thread creates a thread, does not start it, and exits with
// svcExitThread.
guest_program!(
    exit_the_last_thread,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    mov  x3, x19",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x19, #7",
    "    svc  #0x0a",
    "    brk  #0",
    "1:  svc  #0x0a",
);

// Thread A exits, and the main thread waits for it. Then svcStartThread on
// A, and on the pseudo-handle of the current thread.
guest_program!(
    start_an_exited_thread_and_the_current_thread,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 1f",
    "    mov  x2, #0",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    mov  x20, x1",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    str  w20, [x19, #0x100]",
    "    add  x1, x19, #0x100",
    "    mov  w2, #1",
    "    mov  x3, #-1",
    "    svc  #0x18",
    "    mov  w0, w20",
    "    svc  #0x09",
    "    mov  x21, x0",
    "    mov  w0, #0x8000",
    "    movk w0, #0xffff, lsl #16 // the current thread",
    "    svc  #0x09",
    "    mov  x22, x0",
    "    svc  #0x07",
    "1:  svc  #0x0a",
);

// A thread created with processor ID -2 and priority 0x3f sets a flag. It
// cannot run on core 0 while the main thread spins there, and it runs
// while the main thread waits for it.
guest_program!(
    create_a_thread_on_the_default_core,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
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

// svcCreateThread until it fails.
guest_program!(
    create_threads_until_an_error,
    "    movz x19, #0x20, lsl #32",
    "1:  adr  x1, 2f",
    "    mov  x2, #0",
    "    mov  x3, x19",
    "    mov  w4, #0x3f",
    "    mov  w5, #0",
    "    svc  #0x08",
    "    cbz  w0, 1b",
    "    svc  #0x07",
    "2:  svc  #0x0a",
);

// Thread A is created and its handle closed, without a start. Thread B
// (core 1) then writes its TPIDRRO_EL0 to the heap and sets a flag.
guest_program!(
    close_a_thread_that_did_not_start,
    "    movz x19, #0x20, lsl #32",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x16",
    "    mov  x20, x0",
    "    adr  x1, 2f",
    "    mov  x2, x19",
    "    add  x3, x19, #0x10, lsl #12",
    "    mov  w4, #0x2c",
    "    mov  w5, #1",
    "    svc  #0x08",
    "    mov  w0, w1",
    "    svc  #0x09",
    "1:  ldar x9, [x19]",
    "    cbz  x9, 1b",
    "    ldr  x21, [x19, #8]",
    "    svc  #0x07",
    "2:  mrs  x9, tpidrro_el0",
    "    str  x9, [x0, #8]",
    "    mov  x9, #1",
    "    stlr x9, [x0]",
    "    svc  #0x0a",
);

guest_program!(store_to_text, "    adr  x9, .", "    str  x9, [x9]");

guest_program!(
    store_to_read_only,
    "    movz x9, #0x800, lsl #16",
    "    movk x9, #0x2000        // NRO_RO_VA",
    "    str  x9, [x9]",
);

guest_program!(
    run_data,
    "    movz x9, #0x800, lsl #16",
    "    movk x9, #0x3000        // NRO_DATA_VA",
    "    br   x9",
);

guest_program!(
    read_kernel_code,
    "    movz x9, #0x400, lsl #16 // KERNEL_CODE",
    "    ldr  x10, [x9]",
);

guest_program!(
    print_read_only,
    "    movz x0, #0x800, lsl #16",
    "    movk x0, #0x2000        // NRO_RO_VA",
    "    mov  x1, #4",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    print_across_blocks,
    "    movz x0, #0x800, lsl #16",
    "    movk x0, #0x1ffc        // NRO_RO_VA - 4: the end of the text",
    "    mov  x1, #8",
    "    svc  #0x27",
    "    svc  #0x07",
);

guest_program!(
    print_kernel_code,
    "    movz x0, #0x400, lsl #16 // KERNEL_CODE",
    "    mov  x1, #4",
    "    svc  #0x27",
);

#[test]
fn program_addresses_match_the_layout() {
    use common::{NRO_BSS_SIZE, NRO_BSS_VA, NRO_DATA_VA, NRO_PROGRAM_VA, NRO_RO_VA};
    use smac::layout::{CODE_START, HEAP_REGION, KERNEL_CODE};
    use smac::loader::HEAP_SIZE;

    assert_eq!(NRO_PROGRAM_VA, CODE_START + 0x1000);
    assert_eq!(NRO_PROGRAM_VA + 0xffc, 0x800_1ffc);
    assert_eq!(NRO_RO_VA, 0x800_2000);
    assert_eq!(NRO_DATA_VA, 0x800_3000);
    assert_eq!(NRO_BSS_VA + NRO_BSS_SIZE - 8, 0x800_57f8);
    assert_eq!(HEAP_REGION.start, 0x20_0000_0000);
    assert_eq!(HEAP_REGION.start + HEAP_SIZE - 8, 0x20_0fff_fff8);
    assert_eq!(KERNEL_CODE, 0x400_0000);
}

mod needs_vm {
    use smac::hv::Error;
    use smac::hv::Vm;
    use smac::layout::{
        CODE_START, HEAP_REGION, KERNEL_CODE, KERNEL_MAP_REGION, REMOTE_REGION, STACK_REGION,
    };
    use smac::loader::{self, HEAP_SIZE, STACK_SIZE, THREAD_LOCAL_AREA};
    use smac::nro::Nro;
    use smac::process::Process;
    use smac::syndrome::{FaultStatus, Syndrome};
    use smac::vectors::LOWER_EL_AARCH64_SYNCHRONOUS;

    use super::common::{
        NRO_BSS_SIZE, NRO_BSS_VA, NRO_DATA_BYTE, NRO_DATA_VA, NRO_PROGRAM_VA, NRO_RO_BYTE,
        NRO_RO_VA, Run, nro, one_vm, resident_bytes, run_nro, run_nro_with, run_nro_with_setup,
        run_nro_with_trace,
    };
    use super::{
        entry_state, memory, print_kernel_code, print_read_only, read_kernel_code,
        return_to_the_loader, run_data, simd, store_to_read_only, store_to_text,
    };
    use smac::cores;
    use smac::kernel::{Kernel, Trace, UserMemory};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A smaller heap gives back the host memory of its freed pages: the
    /// heap is made of 2 MiB blocks, and the blocks past its end go. The
    /// test writes 128 MiB of the 256 MiB NRO heap, then makes the heap
    /// 2 MiB.
    #[test]
    fn a_smaller_heap_gives_back_its_host_memory() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let image = loader::nro_image(&Nro::parse(&nro(return_to_the_loader())).unwrap());
        let process = Process::new(&vm, &image).unwrap();
        let memory = process.memory();
        let chunk = vec![0x5a; 1 << 20];
        for offset in (0..128 << 20).step_by(1 << 20) {
            memory.write(HEAP_REGION.start + offset, &chunk).unwrap();
        }
        let before = resident_bytes();
        assert_eq!(memory.set_heap_size(2 << 20).unwrap(), 0);
        let after = resident_bytes();
        assert!(before > after + (100 << 20), "{before:#x} -> {after:#x}");
        // The first block stays, with its bytes.
        let mut first = [0; 4];
        memory.read(HEAP_REGION.start, &mut first).unwrap();
        assert_eq!(first, [0x5a; 4]);
    }

    /// The entry, syndrome and address of the guest exception that ends
    /// `run`.
    fn exception(run: Run) -> (u16, Syndrome, u64) {
        let error = run.result.unwrap_err();
        let Error::GuestException {
            entry,
            syndrome,
            address,
            ..
        } = error
        else {
            panic!("unexpected result: {error}");
        };
        (entry, Syndrome(syndrome), address)
    }

    #[test]
    fn nro_starts_with_the_homebrew_abi_registers() {
        let bytes = nro(entry_state());
        let entry = loader::nro_image(&Nro::parse(&bytes).unwrap()).entry;
        let run = run_nro(&bytes).unwrap();
        let registers = run.result.unwrap();
        assert!(run.exited);
        assert_eq!(
            registers.x[19..25],
            [
                entry.x0,
                u64::MAX,
                entry.x30,
                entry.sp,
                // The first thread-local region after the reserved one.
                KERNEL_MAP_REGION.start + 0x200,
                1
            ]
        );
    }

    #[test]
    fn nro_that_returns_ends_the_process() {
        let run = run_nro(&nro(return_to_the_loader())).unwrap();
        run.result.unwrap();
        assert!(run.exited);
        let numbers: Vec<u16> = run.svc_history.iter().map(|call| call.number).collect();
        assert_eq!(numbers, [0x8000]);
    }

    #[test]
    fn nro_that_returns_an_error_result_is_an_error() {
        let run = run_nro(&nro(super::return_an_error())).unwrap();
        assert!(run.exited);
        let error = run.result.unwrap_err();
        assert_eq!(error, Error::ProgramFailed { result: 0xd95a });
        assert_eq!(
            error.to_string(),
            "the program returned to the loader with result 0xd95a (module 346, description 108)"
        );
    }

    #[test]
    fn nro_memory_has_its_contents_and_el0_can_write_it() {
        let run = run_nro(&nro(memory())).unwrap();
        let registers = run.result.unwrap();
        let bss_end = NRO_BSS_VA + NRO_BSS_SIZE - 8;
        let heap_end = HEAP_REGION.start + HEAP_SIZE - 8;
        assert_eq!(
            registers.x[19..28],
            [
                NRO_RO_BYTE.into(),
                NRO_DATA_BYTE.into(),
                0x77,
                0, // the BSS is zero
                bss_end,
                HEAP_REGION.start,
                heap_end,
                0x5a,
                KERNEL_MAP_REGION.start + 0x200,
            ]
        );
    }

    #[test]
    fn el0_can_use_simd() {
        let run = run_nro(&nro(simd())).unwrap();
        assert_eq!(run.result.unwrap().x[19], 1);
    }

    #[test]
    fn el0_can_read_ctr_el0_and_maintain_caches() {
        let run = run_nro(&nro(super::cache_maintenance())).unwrap();
        let registers = run.result.unwrap();
        // CTR_EL0 has the cache line sizes, so it is not zero.
        assert_ne!(registers.x[19], 0);
        // DCZID_EL0.DZP (bit 4) is clear: EL0 can run DC ZVA.
        assert_eq!(registers.x[20] & 1 << 4, 0);
    }

    #[test]
    fn query_memory_gives_the_state_of_the_stack_and_the_text() {
        let run = run_nro(&nro(super::query_memory())).unwrap();
        let registers = run.result.unwrap();
        // MemoryType 0xb (Stack) and 3 (Code), permission 3 (rw-) and 5
        // (r-x), from the Switchbrew SVC page. The text is the header page
        // and the program page.
        assert_eq!(
            registers.x[19..29],
            [
                STACK_REGION.start,
                STACK_SIZE,
                0xb,
                0,
                3,
                0,
                CODE_START,
                0x2000,
                3,
                5
            ]
        );
    }

    /// Below the ASLR region the memory is free, and from 1 << 39 on it is
    /// Inaccessible (0x10), as in Eden and Ryujinx.
    #[test]
    fn query_memory_outside_the_program_region() {
        let run = run_nro(&nro(super::query_outside_the_program_region())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(
            registers.x[19..25],
            [0, CODE_START, 0, 1 << 39, 0u64.wrapping_sub(1 << 39), 0x10]
        );
    }

    #[test]
    fn query_memory_into_memory_that_el0_cannot_write_is_an_error() {
        let run = run_nro(&nro(super::query_into_the_text())).unwrap();
        assert_eq!(
            run.result.unwrap_err(),
            Error::InvalidUserWrite {
                va: NRO_PROGRAM_VA,
                len: 0x28
            }
        );
    }

    #[test]
    fn set_memory_permission_makes_data_read_only() {
        let run = run_nro(&nro(super::make_data_read_only())).unwrap();
        let registers = run.result.unwrap();
        // ResultSuccess, the data that EL0 wrote, then the memory info of
        // the read-only page: one page with permission r-- (1).
        assert_eq!(registers.x[20..24], [0, NRO_DATA_VA, 0x1000, 1]);
    }

    /// The first write puts the page in the TLB as writable. The second
    /// write faults, so the TLB entry is gone.
    #[test]
    fn el0_cannot_write_after_set_memory_permission() {
        let (entry, syndrome, address) =
            exception(run_nro(&nro(super::write_after_read_only())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(syndrome.is_write());
        assert_eq!(address, NRO_DATA_VA);
    }

    #[test]
    fn set_memory_permission_gives_the_switchbrew_error_results() {
        let run = run_nro(&nro(super::set_permission_errors())).unwrap();
        let registers = run.result.unwrap();
        // InvalidCurrentMemory, InvalidNewMemoryPermission,
        // InvalidAddress and InvalidSize, from the Switchbrew SVC page.
        assert_eq!(registers.x[19..23], [0xd401, 0xd801, 0xcc01, 0xca01]);
    }

    #[test]
    fn set_memory_attribute_locks_the_permission() {
        let run = run_nro(&nro(super::lock_permission())).unwrap();
        let registers = run.result.unwrap();
        // ResultSuccess, InvalidCurrentMemory, the PermissionLocked
        // attribute, then InvalidCombination.
        assert_eq!(registers.x[20..24], [0, 0xd401, 0x10, 0xe801]);
    }

    #[test]
    fn set_gpu_memory_attribute_sets_gpu_accessible() {
        let run = run_nro(&nro(super::set_gpu_attribute())).unwrap();
        let registers = run.result.unwrap();
        // ResultSuccess, GpuAccessible, ResultSuccess, then
        // InvalidCombination.
        assert_eq!(registers.x[20..24], [0, 0x20, 0, 0xe801]);
    }

    /// Uncached sets and clears, and the memory stays readable and
    /// writable.
    #[test]
    fn set_memory_attribute_sets_and_clears_uncached() {
        let run = run_nro(&nro(super::make_uncached())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[20..24], [0, 0x8, 0x1234, 0]);
    }

    #[test]
    fn get_info_gives_the_regions_of_the_process() {
        let run = run_nro(&nro(super::get_info())).unwrap();
        let registers = run.result.unwrap();
        // ResultSuccess and the heap region start, the stack region size,
        // then InvalidCombination for a sub-type that is not 0.
        assert_eq!(
            registers.x[19..23],
            [0, HEAP_REGION.start, STACK_REGION.size, 0xe801]
        );
    }

    /// An NRO has no NPDM: its threads can use the six cores and every
    /// priority but the kernel priorities 0 to 3.
    #[test]
    fn get_info_gives_all_cores_and_priorities_to_an_nro() {
        let run = run_nro(&nro(super::get_core_and_priority_masks())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..23], [0, 0x3f, 0, !0xf]);
    }

    /// An NRO has no system resource: svcMapPhysicalMemory gives
    /// InvalidState (0xfa01), as in Eden.
    #[test]
    fn map_physical_memory_needs_a_system_resource() {
        let run = run_nro(&nro(super::map_a_physical_page())).unwrap();
        assert_eq!(run.result.unwrap().x[19], 0xfa01);
    }

    /// UserExceptionContextAddress is the first thread-local region of
    /// the process, which it keeps for user exception handling (Eden
    /// svc_info.cpp, GetProcessLocalRegionAddress).
    #[test]
    fn get_info_gives_the_user_exception_context_address() {
        let run = run_nro(&nro(super::get_user_exception_context_address())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[19..21], [0, THREAD_LOCAL_AREA.start]);
    }

    #[test]
    fn get_info_gives_the_switch_2_info_types() {
        let run = run_nro(&nro(super::get_switch_2_info())).unwrap();
        let registers = run.result.unwrap();
        // The remote region, no remote memory, 4 KiB pages, and
        // ResultSuccess for all five.
        assert_eq!(
            registers.x[19..25],
            [REMOTE_REGION.start, REMOTE_REGION.size, 0, 0, 0x1000, 0]
        );
    }

    /// A session and a thread are not processes: InvalidHandle (0xe401,
    /// Ryujinx KernelResult.cs).
    #[test]
    fn get_info_of_a_handle_that_is_not_a_process_is_invalid_handle() {
        let run = run_nro(&nro(super::get_info_of_a_session())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[19..21], [0xe401, 0xe401]);
    }

    /// The same entropy for each request; InvalidHandle for another handle
    /// and InvalidCombination for sub-type 4 (Ryujinx).
    #[test]
    fn get_info_gives_random_entropy() {
        let run = run_nro(&nro(super::get_random_entropy())).unwrap();
        let registers = run.result.unwrap();
        let [first, fourth, again, handle, sub_type] = registers.x[19..24] else {
            unreachable!();
        };
        assert_eq!(first, again);
        // Random values: 0 or two equal values are very unlikely.
        assert_ne!(first, 0);
        assert_ne!(first, fourth);
        assert_eq!([handle, sub_type], [0xe401, 0xe801]);
    }

    #[test]
    fn get_info_names_an_unimplemented_info_type() {
        let run = run_nro(&nro(super::get_unimplemented_info())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unimplemented svcGetInfo info type 10"
        );
    }

    /// Kernel Result codes from Ryujinx KernelResult.cs: InvalidHandle
    /// 0xe401, MaximumExceeded 0xee01 and PortRemoteClosed 0xf601.
    #[test]
    fn connect_to_named_port_gives_a_session_that_close_handle_closes() {
        let run = run_nro(&nro(super::connect_and_close())).unwrap();
        let registers = run.result.unwrap();
        // Handle 2: the first handle after the main thread.
        assert_eq!(registers.x[19..24], [0, 2, 0, 0xe401, 0xe401]);
    }

    #[test]
    fn a_closed_session_gives_port_remote_closed() {
        let run = run_nro(&nro(super::close_session())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[20..23], [0xf601, 0xf601, 0]);
    }

    /// sm: takes TIPC requests: NotInitialized (0x415) before
    /// RegisterClient, then a reply of the type of the request, with one
    /// move handle (special header 1 << 5), and the Result after the
    /// handle. The handle names a working session. After a TIPC close
    /// message, the session gives PortRemoteClosed.
    #[test]
    fn sm_takes_tipc_requests() {
        let run = run_nro(&nro(super::tipc_requests_to_sm())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[20..25], [0x415, 0, 17, 1 | 1 << 31, 1 << 5]);
        assert_ne!(x[25], 0);
        assert_eq!(x[26..29], [0, 42, 0xf601]);
    }

    /// The debug text of a service goes to the debug output of the
    /// process.
    #[test]
    fn a_service_writes_to_the_debug_output() {
        let run = run_nro(&nro(super::service_debug_text())).unwrap();
        run.result.unwrap();
        assert_eq!(run.debug_output, ["smac:t says 7"]);
    }

    /// A service that defers a request makes the thread wait, and then the
    /// thread sends the request again: the reply comes after the wait, from
    /// the second call, and the registers of the thread stay.
    #[test]
    fn a_deferred_request_waits_and_is_sent_again() {
        let run = run_nro(&nro(super::deferred_request())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[23], 0);
        assert_eq!(registers.x[25..27], [0, 2]);
        // At least 20 ms of the 19.2 MHz counter, and less than 1 s.
        assert!(
            (384_000..19_200_000).contains(&registers.x[24]),
            "{} ticks",
            registers.x[24]
        );
    }

    /// The warning of a service goes to the warnings of the kernel, not to
    /// the debug output.
    #[test]
    fn a_service_writes_a_warning() {
        let run = run_nro(&nro(super::service_warning())).unwrap();
        run.result.unwrap();
        assert_eq!(run.warnings, ["smac:t warns 7"]);
        assert!(run.debug_output.is_empty());
    }

    /// Transfer memory that a service keeps stays locked after the process
    /// closes its handle.
    #[test]
    fn transfer_memory_that_a_service_keeps_stays_locked() {
        let run = run_nro(&nro(super::service_keeps_transfer_memory())).unwrap();
        let registers = run.result.unwrap();
        // ResultSuccess three times, the Locked attribute and read.
        assert_eq!(registers.x[22..27], [0, 0, 0, 1, 1]);
    }

    /// A service cannot write the page of the kernel code through its own
    /// mapping: the page is outside the address space of the process.
    #[test]
    fn a_service_cannot_write_the_kernel_page() {
        let run = run_nro(&nro(super::write_through_a_service())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            Error::InvalidUserWrite {
                va: smac::layout::KERNEL_CODE,
                len: 4
            }
            .to_string()
        );
    }

    /// svcWaitForAddress with WaitIfEqual checks the value, the timeout,
    /// the address and the type.
    #[test]
    fn wait_for_address_checks_its_arguments() {
        let run = run_nro(&nro(super::wait_for_address())).unwrap();
        let registers = run.result.unwrap();
        // InvalidState, TimedOut, TimedOut, InvalidAddress and
        // InvalidEnumValue.
        assert_eq!(
            registers.x[20..25],
            [0xfa01, 0xea01, 0xea01, 0xcc01, 0xf001]
        );
    }

    /// svcCancelSynchronization before a wait makes the next
    /// svcWaitSynchronization give Cancelled (0xec01) once; a bad handle
    /// gives InvalidHandle.
    #[test]
    fn cancel_synchronization_cancels_the_next_wait() {
        let run = run_nro(&nro(super::cancel_synchronization())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[19..23], [0, 0xec01, 0xea01, 0xe401]);
    }

    /// svcCancelSynchronization of a thread in svcWaitSynchronization ends
    /// its wait with Cancelled (0xec01).
    #[test]
    fn cancel_synchronization_ends_a_wait() {
        let run = run_nro(&nro(super::cancel_a_waiting_thread())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[19..22], [0, 0, 0xec01]);
    }

    /// The ArbitrationType WaitIfEqual64 compares the whole s64 at an
    /// 8-byte aligned address.
    #[test]
    fn wait_for_address_if_equal_64() {
        let run = run_nro(&nro(super::wait_for_address_if_equal_64())).unwrap();
        let registers = run.result.unwrap();
        // InvalidState, TimedOut and InvalidAddress.
        assert_eq!(registers.x[19..22], [0xfa01, 0xea01, 0xcc01]);
    }

    /// With no waiting thread, SignalAndModifyByWaitingCountIfEqual adds 1
    /// to the word if it is the value, and gives InvalidState if not.
    #[test]
    fn signal_and_modify_by_waiting_count_with_no_waiter() {
        let run = run_nro(&nro(super::signal_and_modify_by_waiting_count())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[22..26], [0, 0xfa01, 0, 9]);
    }

    /// svcSignalToAddress checks the value and the type, increments the
    /// word, and wakes the thread that waits for the address.
    #[test]
    fn signal_to_address_wakes_the_waiting_thread() {
        let run = run_nro(&nro(super::signal_to_address())).unwrap();
        let registers = run.result.unwrap();
        // InvalidState, InvalidEnumValue, ResultSuccess, the word 1 and the
        // ResultSuccess of thread B.
        assert_eq!(registers.x[22..27], [0xfa01, 0xf001, 0, 1, 0]);
    }

    /// svcSignalEvent signals the writable side of an event, and the
    /// readable side gives InvalidHandle. svcClearEvent clears either
    /// side, and another handle gives InvalidHandle.
    #[test]
    fn signal_event_and_clear_event_change_an_event() {
        let run = run_nro(&nro(super::signal_an_event())).unwrap();
        let registers = run.result.unwrap();
        assert_ne!(registers.x[21], registers.x[22]);
        // ResultSuccess, ResultSuccess, then InvalidHandle.
        assert_eq!(registers.x[23..26], [0, 0, 0xe401]);
        // ResultSuccess, TimedOut, ResultSuccess, then InvalidHandle.
        assert_eq!(registers.x[26..30], [0, 0xea01, 0, 0xe401]);
    }

    /// A service writes transfer memory through its own mapping, also
    /// where the process locked the memory read-only.
    #[test]
    fn a_service_writes_transfer_memory_that_the_process_locked() {
        let run = run_nro(&nro(super::service_writes_transfer_memory())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[22..25], [0, 0, 42]);
    }

    /// The kernel registers the services that Switch 2 programs open when
    /// they start: sm: gives a session to each of them.
    #[test]
    fn sm_opens_the_application_services() {
        let run = run_nro(&nro(super::open_the_application_services())).unwrap();
        assert_eq!(run.result.unwrap().x[22..24], [7, 0]);
    }

    /// A break that only notifies succeeds. Another break stops the run
    /// with its reason, and its data as a Result code when it has 4 bytes.
    #[test]
    fn break_stops_the_run_with_its_reason_and_data() {
        let run = run_nro(&nro(super::break_that_only_notifies())).unwrap();
        assert_eq!(run.result.unwrap().x[19], 0);
        let run = run_nro(&nro(super::break_with_a_result())).unwrap();
        let error = run.result.unwrap_err().to_string();
        assert!(
            error.starts_with("the program stopped with svcBreak (Panic): Result 0xd401; at "),
            "{error}"
        );
        let run = run_nro(&nro(super::break_with_data())).unwrap();
        let error = run.result.unwrap_err().to_string();
        assert!(
            error.starts_with(
                "the program stopped with svcBreak (Assert): data [01, 02, 03, 04, 05, 06]; at "
            ),
            "{error}"
        );
    }

    /// The error of svcBreak names the svc, then the call of X30 and of
    /// each frame record, as module + offset. A call is 4 bytes before its
    /// return address: with the svc at S, X30 gives S + 8, the first
    /// record S and the second S + 4.
    #[test]
    fn break_names_the_calls_of_the_frame_chain() {
        let bytes = nro(super::break_in_a_frame_chain());
        let modules = loader::nro_modules(&Nro::parse(&bytes).unwrap());
        let run = run_nro_with_setup(&bytes, |kernel| kernel.set_modules(modules)).unwrap();
        let error = run.result.unwrap_err().to_string();
        let places = error.split("; at ").nth(1).unwrap();
        let offsets: Vec<u64> = places
            .split(" <- ")
            .map(|place| {
                let offset = place.strip_prefix("nro+0x").expect(place);
                u64::from_str_radix(offset, 16).unwrap()
            })
            .collect();
        let svc = offsets[0];
        assert_eq!(offsets, [svc, svc + 8, svc, svc + 4]);
        // X30 that the first record holds comes once.
        let bytes = nro(super::break_with_x30_in_the_frame());
        let modules = loader::nro_modules(&Nro::parse(&bytes).unwrap());
        let run = run_nro_with_setup(&bytes, |kernel| kernel.set_modules(modules)).unwrap();
        let error = run.result.unwrap_err().to_string();
        let places = error.split("; at ").nth(1).unwrap();
        assert_eq!(places.split(" <- ").count(), 2, "{places}");
    }

    /// The error of a guest exception names the instruction that took it,
    /// then the calls of X30 and of the frame record: with the read at R,
    /// X30 gives R + 4 and the record R.
    #[test]
    fn an_exception_names_the_calls_of_the_frame_chain() {
        let bytes = nro(super::fault_in_a_frame_chain());
        let modules = loader::nro_modules(&Nro::parse(&bytes).unwrap());
        let run = run_nro_with_setup(&bytes, |kernel| kernel.set_modules(modules)).unwrap();
        let error = run.result.unwrap_err().to_string();
        let places = error.split("; at ").nth(1).expect(&error);
        let offsets: Vec<u64> = places
            .split(" <- ")
            .map(|place| {
                let offset = place.strip_prefix("nro+0x").expect(place);
                u64::from_str_radix(offset, 16).unwrap()
            })
            .collect();
        let read = offsets[0];
        assert_eq!(offsets, [read, read + 4, read]);
    }

    #[test]
    fn connect_to_an_unknown_port_names_it() {
        let run = run_nro(&nro(super::connect_to_an_unknown_port())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unimplemented named port xyz"
        );
    }

    #[test]
    fn port_name_longer_than_11_bytes_is_maximum_exceeded() {
        let run = run_nro(&nro(super::connect_with_a_long_name())).unwrap();
        assert_eq!(run.result.unwrap().x[19], 0xee01);
    }

    #[test]
    fn kernel_traces_svcs_and_ipc_messages() {
        let trace = Trace {
            svc: true,
            ipc: true,
        };
        let (run, lines) = run_nro_with_trace(&nro(super::close_session()), trace).unwrap();
        run.result.unwrap();
        assert_eq!(lines.len(), 6, "{lines:#?}");
        assert!(
            lines[0].starts_with("svc 0x1f ConnectToNamedPort x0="),
            "{}",
            lines[0]
        );
        // The thread that made the SVC comes last: the main thread is 1.
        assert_eq!(
            lines[1],
            "svc 0x21 SendSyncRequest x0=0x2 x1=0x2 x2=0x0 x3=0x0 thread 1"
        );
        assert_eq!(lines[2], "ipc sm: close");
        assert!(lines[3].starts_with("svc 0x21 SendSyncRequest x0=0x2"));
        assert!(lines[4].starts_with("svc 0x16 CloseHandle x0=0x2"));
        assert!(lines[5].starts_with("svc 0x07 ExitProcess"));
    }

    #[test]
    fn kernel_without_trace_writes_no_lines() {
        let (run, lines) =
            run_nro_with_trace(&nro(super::close_session()), Trace::default()).unwrap();
        run.result.unwrap();
        assert!(lines.is_empty());
    }

    /// The table holds 1024 objects, and the main thread is one of them.
    /// Then svcConnectToNamedPort gives HandleTableFull (0xd201, Ryujinx
    /// KernelResult.cs).
    #[test]
    fn connect_to_named_port_with_a_full_handle_table() {
        let run = run_nro(&nro(super::fill_the_handle_table())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[19..21], [0xd201, 1023]);
    }

    /// After read-only, the TLB has the page as read-only. Back to read and
    /// write, a write works. With no access, a read faults.
    #[test]
    fn set_memory_permission_back_to_read_write_and_to_none() {
        let (entry, syndrome, address) =
            exception(run_nro(&nro(super::read_only_then_read_write_then_none())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(!syndrome.is_write());
        assert_eq!(address, NRO_DATA_VA);
    }

    /// The reply: ResultSuccess, "SFCO", CMIF Result 0, and the u16 size,
    /// 0x8000 for sm: (the default of the service framework).
    #[test]
    fn query_pointer_buffer_size_gives_the_size_of_the_service() {
        let run = run_nro(&nro(super::query_pointer_buffer_size())).unwrap();
        let registers = run.result.unwrap();
        let sfco = u32::from_le_bytes(*b"SFCO").into();
        assert_eq!(registers.x[20..24], [0, sfco, 0, 0x8000]);
    }

    #[test]
    fn other_control_commands_are_unimplemented() {
        let run = run_nro(&nro(super::unimplemented_control_command())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unimplemented sm: control command 1"
        );
    }

    #[test]
    fn kernel_traces_only_ipc_messages() {
        let trace = Trace {
            svc: false,
            ipc: true,
        };
        let (run, lines) = run_nro_with_trace(&nro(super::close_session()), trace).unwrap();
        run.result.unwrap();
        assert_eq!(lines, ["ipc sm: close"]);
    }

    #[test]
    fn kernel_traces_only_svcs() {
        let trace = Trace {
            svc: true,
            ipc: false,
        };
        let (run, lines) = run_nro_with_trace(&nro(super::close_session()), trace).unwrap();
        run.result.unwrap();
        assert_eq!(lines.len(), 5);
        assert!(
            lines.iter().all(|line| line.starts_with("svc ")),
            "{lines:#?}"
        );
    }

    #[test]
    fn port_name_of_11_bytes_is_looked_up() {
        let run = run_nro(&nro(super::connect_with_an_11_byte_name())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unimplemented named port elevenchars"
        );
    }

    /// CNTFRQ_EL0 is 19.2 MHz for an NRO, a Switch 1 program, and the
    /// counters grow from the start of the process.
    #[test]
    fn el0_reads_the_counter() {
        let run = run_nro(&nro(super::read_the_counter())).unwrap();
        let registers = run.result.unwrap();
        let [frequency, physical, virtual_count, later] = registers.x[19..23] else {
            unreachable!();
        };
        assert_eq!(frequency, 19_200_000);
        // The kernel sets up the process for longer than one tick (52 ns)
        // before the program starts.
        assert!(physical > 0);
        assert!(physical <= virtual_count && virtual_count <= later);
        // Less than a minute since the process started.
        assert!(later < 60 * 19_200_000, "{later}");
    }

    /// The milestone 7 counter test: the difference of two reads around a
    /// 20 ms sleep is 20 ms at 19.2 MHz, with some time for the host.
    #[test]
    fn counter_difference_around_a_sleep_matches_the_frequency() {
        let run = run_nro(&nro(super::read_the_counter_around_a_sleep())).unwrap();
        let registers = run.result.unwrap();
        let ticks = registers.x[20] - registers.x[19];
        let twenty_ms = 19_200_000 / 50;
        assert!(ticks >= twenty_ms, "{ticks}");
        assert!(ticks < twenty_ms + 19_200_000 / 2, "{ticks}");
    }

    /// A yield returns: the program reaches its second svcSleepThread. -3
    /// is not a yield type of the Switchbrew SVC page, so it is
    /// unsupported.
    #[test]
    fn sleep_thread_yields_and_refuses_other_negative_times() {
        let run = run_nro(&nro(super::yield_and_sleep_errors())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unsupported: svcSleepThread with -3 ns"
        );
        assert_eq!(run.svc_history.len(), 2);
    }

    #[test]
    fn other_timer_registers_are_unimplemented() {
        let run = run_nro(&nro(super::read_a_timer_control_register())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unimplemented EL0 read of system register S3_3_C14_C2_1"
        );
    }

    /// Results: map 0 (twice), unmap with the wrong source InvalidMemRange
    /// (0xdc01, Ryujinx), unmap 0, and the data that went through the new
    /// address.
    #[test]
    fn map_memory_maps_heap_pages_into_the_stack_region() {
        let run = run_nro(&nro(super::map_heap_to_the_stack_region())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[21..25], [0, 0xdc01, 0, 0x5a]);
    }

    /// The first read puts the source in the TLB as readable. The read
    /// after svcMapMemory faults, so the TLB entry is gone.
    #[test]
    fn el0_cannot_read_the_source_of_a_mapping() {
        let (entry, syndrome, address) =
            exception(run_nro(&nro(super::read_a_mapped_source())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert_eq!(address, HEAP_REGION.start);
    }

    /// A new thread starts with its argument, a new thread-local region
    /// and its stack, and runs on its core while the main thread runs.
    #[test]
    fn a_thread_starts_on_another_core() {
        let run = run_nro(&nro(super::create_and_start_a_thread())).unwrap();
        let x = run.result.unwrap().x;
        let heap = HEAP_REGION.start;
        let second_tls = KERNEL_MAP_REGION.start + 2 * 0x200;
        assert_eq!(x[20..24], [0, 2, 0, 0xfa01]);
        assert_eq!(x[24..27], [heap, second_tls, heap + 0x10000]);
    }

    /// The main thread of an NRO has priority 0x2c, a new thread the
    /// priority it is created with, and a handle that is not in the table
    /// gives InvalidHandle.
    #[test]
    fn get_thread_priority_gives_the_priority_of_a_thread() {
        let run = run_nro(&nro(super::get_thread_priority())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..24], [0, 0x2c, 0, 0x30, 0xe401]);
    }

    /// The main thread has ID 1 and the next thread ID 2. A handle that is
    /// not in the table gives InvalidHandle.
    #[test]
    fn get_thread_id_gives_the_id_of_a_thread() {
        let run = run_nro(&nro(super::get_thread_id())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..24], [0, 1, 0, 2, 0xe401]);
    }

    /// A thread that moves runs on its new core, and the core that it left
    /// runs the other threads. Without the moves, the threads of priority
    /// 0x3f cannot run on core 0 while the main thread spins there.
    #[test]
    fn set_thread_core_mask_moves_threads_to_their_core() {
        let run = run_nro(&nro(super::set_thread_core_mask_moves_threads())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[21..23], [0, 0]);
    }

    /// A thread that a move takes off its core in the middle of a yield runs
    /// on its new core: the yield wakes the new core.
    #[test]
    fn a_thread_that_moves_while_it_yields_runs_on_its_new_core() {
        let run = run_nro(&nro(super::move_a_thread_that_yields())).unwrap();
        run.result.unwrap();
    }

    /// A thread that moves itself runs on its new core at once: the core
    /// that it leaves wakes the new core, which does not wait for the next
    /// task of the timer (4 ms). 2000 moves stay inside the time limit.
    #[test]
    fn a_thread_that_moves_itself_wakes_its_new_core() {
        let run = run_nro(&nro(super::move_the_current_thread_back_and_forth())).unwrap();
        run.result.unwrap();
    }

    /// The checks of Eden: InvalidCoreId (0xe201) for a core that the
    /// process does not have, InvalidCombination (0xe801) for an empty mask
    /// or an ideal core outside it, InvalidHandle (0xe401).
    #[test]
    fn set_thread_core_mask_checks_its_arguments() {
        let run = run_nro(&nro(super::set_thread_core_mask_errors())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(
            x[20..28],
            [0xe201, 0xe801, 0xe801, 0xe201, 0xe401, 0xe801, 0, 0]
        );
    }

    /// With no ideal core, a thread whose core is not in the mask moves to
    /// the highest core of the mask, as in Eden (core 2, not core 1, where
    /// a thread of a higher priority spins), and its old core runs other
    /// threads.
    #[test]
    fn a_thread_without_an_ideal_core_moves_into_its_mask() {
        let run = run_nro(&nro(super::set_thread_core_mask_without_an_ideal_core())).unwrap();
        let registers = run.result.unwrap();
        assert_eq!(registers.x[20..24], [0, 0, 0xffff_ffff, 0b110]);
    }

    /// A thread that disabled its preemption keeps its core when a thread of
    /// a higher priority becomes runnable: the kernel sets its interrupt
    /// flag instead, and svcSynchronizePreemptionState clears the flag and
    /// lets the other thread run (Eden KInterruptManager::HandleInterrupt
    /// and SynchronizePreemptionState).
    #[test]
    fn a_thread_that_disabled_its_preemption_keeps_its_core() {
        let run = run_nro(&nro(super::pinned_thread())).unwrap();
        let registers = run.result.unwrap();
        // The flag was set, H saw the marker, and the SVC cleared the flag.
        assert_eq!(registers.x[21..24], [1, 1, 0]);
    }

    /// The checks of Eden: InvalidAddress (0xcc01) for an unaligned lock,
    /// InvalidCurrentMemory (0xd401) for a kernel address, success when
    /// the lock changed, InvalidHandle (0xe401) for an owner that is not a
    /// thread. An unlock with no waiter frees the lock. A wait with no
    /// timeout frees the lock, marks the key and gives TimedOut (0xea01).
    /// A signal with no waiter clears the key.
    #[test]
    fn lock_and_condition_variable_svcs_check_their_arguments() {
        let run = run_nro(&nro(super::lock_and_condition_variable_checks())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19..23], [0xcc01, 0xd401, 0, 0xe401]);
        assert_eq!(x[23..29], [0xcc01, 0, 0xea01, 0, 1, 0]);
    }

    /// Each thread finds its handle at 0x110 of its thread-local region, as
    /// in Eden: 1 for the main thread, and the handle of svcCreateThread
    /// for a new thread.
    #[test]
    fn a_thread_finds_its_handle_in_its_thread_local_region() {
        let run = run_nro(&nro(super::read_the_thread_handles())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[19], 1);
        assert_eq!(x[22], x[21]);
        assert_ne!(x[21], 0);
    }

    /// A thread that lowers its priority below a runnable thread of its
    /// core lets that thread run at once. The errors of Eden:
    /// InvalidPriority (0xe001) and InvalidHandle (0xe401).
    #[test]
    fn set_thread_priority_lets_a_thread_of_a_higher_priority_run() {
        let run = run_nro(&nro(super::set_thread_priority())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[20..26], [0, 1, 0x2e, 0xe001, 0xe001, 0xe401]);
    }

    #[test]
    fn get_current_processor_number_gives_the_core_of_the_thread() {
        let run = run_nro(&nro(super::get_current_processor_number())).unwrap();
        assert_eq!(run.result.unwrap().x[19..21], [0, 2]);
    }

    /// A runnable thread that gets a higher priority than the running
    /// thread of its core, from another core, preempts it at once.
    #[test]
    fn a_raised_thread_preempts_the_thread_of_its_core() {
        let run = run_nro(&nro(super::raise_a_thread_of_another_core())).unwrap();
        assert_eq!(run.result.unwrap().x[21], 0);
    }

    /// The Result codes of Ryujinx KernelResult.cs: InvalidPriority
    /// 0xe001, InvalidCpuCore 0xe201, InvalidHandle 0xe401 and
    /// InvalidState 0xfa01. Processor ID -2 is the default core. An NRO
    /// does not have the kernel priorities.
    #[test]
    fn thread_svcs_check_their_arguments() {
        let run = run_nro(&nro(super::thread_errors())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(
            x[20..28],
            [0xe001, 0xe201, 0xe201, 0, 2, 0xe401, 0xfa01, 0xe001]
        );
    }

    /// svcCloseHandle frees an exited thread and its thread-local region,
    /// and the next thread gets the region zeroed.
    #[test]
    fn a_new_thread_gets_a_free_zeroed_thread_local_region() {
        let run = run_nro(&nro(super::reuse_a_thread_local_region())).unwrap();
        let x = run.result.unwrap().x;
        let second_tls = KERNEL_MAP_REGION.start + 2 * 0x200;
        assert_eq!(x[21..24], [0, second_tls, 0]);
    }

    /// svcWaitSynchronization on a thread: a timeout of zero gives
    /// TimedOut (0xea01) before the thread exits; a wait with no limit
    /// returns when the thread exits, with the index of its handle; an
    /// exited thread signals at once.
    #[test]
    fn a_thread_waits_for_another_thread_to_exit() {
        let run = run_nro(&nro(super::wait_for_a_thread())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[20..27], [0xea01, 2, 0, 1, 1, 0, 0]);
    }

    /// Threads that a thread wakes when it exits run in the order in which
    /// they began to wait, not in the order of their creation.
    #[test]
    fn waiters_wake_in_the_order_of_their_waits() {
        let run = run_nro(&nro(super::wake_waiters_in_order())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!([x[20], x[24], x[25]], [2, 2, 1]);
    }

    /// The Result codes of svcWaitSynchronization on the Switchbrew SVC
    /// page: too many handles 0xee01, an invalid address 0xe601, an
    /// invalid handle 0xe401, and a timeout 0xea01 after the timeout.
    #[test]
    fn wait_synchronization_checks_its_arguments_and_times_out() {
        let run = run_nro(&nro(super::wait_errors())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!(x[20..24], [0xee01, 0xe601, 0xe401, 0xea01]);
        // 1 ms is 19200 ticks at 19.2 MHz.
        assert!(x[25] - x[24] >= 19_200, "{} ticks", x[25] - x[24]);
        assert_eq!(x[26], 0xea01);
    }

    /// A thread that becomes runnable with a higher priority than the
    /// thread of its core runs at once: here at the svcStartThread of the
    /// main thread on that core.
    #[test]
    fn a_thread_of_a_higher_priority_preempts_at_once() {
        let run = run_nro(&nro(super::start_a_thread_of_a_higher_priority())).unwrap();
        assert_eq!(run.result.unwrap().x[20], 1);
    }

    /// Another core stops the vCPU of a thread that spins at EL0, for a
    /// thread of a higher priority. The thread continues later where it
    /// stopped, with its flags: it started once, and Z is still 1.
    #[test]
    fn a_thread_of_a_higher_priority_preempts_a_spinning_thread() {
        let run = run_nro(&nro(super::preempt_a_spinning_thread())).unwrap();
        let x = run.result.unwrap().x;
        assert_eq!([x[20], x[22], x[23], x[24]], [0, 2, 1, 1]);
    }

    /// The timer of the run wakes a sleeping thread while each core runs a
    /// thread, and the thread preempts the thread of its core.
    #[test]
    fn a_sleeping_thread_wakes_while_every_core_runs() {
        let run = run_nro(&nro(super::wake_a_thread_on_a_busy_core())).unwrap();
        assert_eq!(run.result.unwrap().x[21], 1);
    }

    /// The process ends when its last started thread exits. A thread
    /// that did not start does not keep it alive (yuzu counts the started
    /// threads).
    #[test]
    fn the_process_ends_with_its_last_started_thread() {
        let run = run_nro(&nro(super::exit_the_last_thread())).unwrap();
        assert!(run.exited);
        assert_eq!(run.result.unwrap().x[19], 7);
    }

    /// svcStartThread gives ThreadTerminating (0x7601) for an exited
    /// thread, and InvalidState (0xfa01) for the current thread, which
    /// the pseudo-handle 0xffff8000 names.
    #[test]
    fn start_thread_on_an_exited_thread_and_on_the_current_thread() {
        let program = super::start_an_exited_thread_and_the_current_thread();
        let x = run_nro(&nro(program)).unwrap().result.unwrap().x;
        assert_eq!(x[21..23], [0x7601, 0xfa01]);
    }

    /// Processor ID -2 is core 0, the core of the main thread.
    #[test]
    fn the_default_core_is_the_core_of_the_main_thread() {
        let run = run_nro(&nro(super::create_a_thread_on_the_default_core())).unwrap();
        assert_eq!(run.result.unwrap().x[20..22], [0, 1]);
    }

    /// The main thread has the first thread-local region after the
    /// reserved one, and 254 more threads get the others.
    #[test]
    fn more_than_255_threads_are_unsupported() {
        let run = run_nro(&nro(super::create_threads_until_an_error())).unwrap();
        assert_eq!(
            run.result.unwrap_err().to_string(),
            "unsupported: more than 255 threads"
        );
    }

    /// svcCloseHandle frees a thread that did not start, and the next
    /// thread gets its thread-local region.
    #[test]
    fn closing_a_thread_that_did_not_start_frees_it() {
        let run = run_nro(&nro(super::close_a_thread_that_did_not_start())).unwrap();
        let x = run.result.unwrap().x;
        let second_tls = KERNEL_MAP_REGION.start + 2 * 0x200;
        assert_eq!(x[20..22], [0, second_tls]);
    }

    /// The cores stop a thread that runs past the time limit.
    #[test]
    fn a_run_ends_at_its_time_limit() {
        let limit = Duration::from_millis(100);
        let (run, _) = run_nro_with(&nro(super::loop_forever()), Trace::default(), limit).unwrap();
        assert_eq!(run.result.unwrap_err(), Error::TimeLimit(limit));
        assert!(run.duration >= limit && run.duration < Duration::from_secs(1));
    }

    /// A panic on a host thread of the run ends the run with an error that
    /// gives the panic, and does not leave the other cores to run or wait.
    /// Here the trace sink panics at the first SVC, in the kernel, on core
    /// 0. The run has no time limit.
    #[test]
    fn a_panic_on_a_core_ends_the_run() {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _lock = one_vm();
            let vm = Vm::new().unwrap();
            let image = loader::nro_image(&Nro::parse(&nro(return_to_the_loader())).unwrap());
            let process = Process::new(&vm, &image).unwrap();
            let mut kernel = Kernel::new(process.memory(), image.settings);
            let trace = Trace {
                svc: true,
                ipc: false,
            };
            kernel.set_trace(trace, |_| panic!("the trace sink panics"));
            let (_, result) = cores::run(&process, kernel, None);
            sender.send(result).unwrap();
        });
        let result = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the run did not end in 10 s");
        assert_eq!(
            result.unwrap_err(),
            Error::Panicked("the trace sink panics".into())
        );
    }

    #[test]
    fn el0_cannot_write_the_text() {
        let (entry, syndrome, address) = exception(run_nro(&nro(store_to_text())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(syndrome.is_write());
        assert_eq!(address, NRO_PROGRAM_VA);
    }

    #[test]
    fn el0_cannot_write_the_read_only_segment() {
        let (entry, syndrome, address) = exception(run_nro(&nro(store_to_read_only())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert_eq!(address, NRO_RO_VA);
    }

    #[test]
    fn el0_cannot_run_the_data_segment() {
        let (entry, syndrome, address) = exception(run_nro(&nro(run_data())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert_eq!(address, NRO_DATA_VA);
    }

    #[test]
    fn el0_cannot_read_the_kernel_code() {
        let (entry, syndrome, address) = exception(run_nro(&nro(read_kernel_code())).unwrap());
        assert_eq!(entry, LOWER_EL_AARCH64_SYNCHRONOUS);
        assert_eq!(
            syndrome.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert_eq!(address, KERNEL_CODE);
    }

    #[test]
    fn kernel_reads_process_memory() {
        let run = run_nro(&nro(print_read_only())).unwrap();
        run.result.unwrap();
        assert_eq!(run.debug_output, ["RRRR"]);
    }

    /// The heap and the stack take host pages only when they are used.
    #[test]
    fn process_memory_takes_host_pages_only_when_used() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        let bytes = nro(super::return_to_the_loader());
        let image = loader::nro_image(&Nro::parse(&bytes).unwrap());
        let before = resident_bytes();
        let _process = Process::new(&vm, &image).unwrap();
        let more = resident_bytes().saturating_sub(before);
        assert!(more < 64 << 20, "{} MiB more resident memory", more >> 20);
    }

    /// The text and the read-only segment are next to each other at EL0,
    /// but in different guest memory blocks.
    #[test]
    fn kernel_reads_across_memory_blocks() {
        let run = run_nro(&nro(super::print_across_blocks())).unwrap();
        run.result.unwrap();
        assert_eq!(run.debug_output, ["\0\0\0\0RRRR"]);
    }

    #[test]
    fn kernel_does_not_read_memory_that_el0_cannot_read() {
        let run = run_nro(&nro(print_kernel_code())).unwrap();
        assert_eq!(
            run.result.unwrap_err(),
            Error::InvalidUserAddress {
                va: KERNEL_CODE,
                len: 4
            }
        );
    }
}
