// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// The runtime linker of the test ExeFS programs.
//
// Horizon starts a process at the start of the text of rtld, with X0 = 0
// and X1 = the handle of the main thread (Switchbrew Rtld page). This rtld
// finds the next module as the rtld of the console does: it queries the
// memory from its own start with svcQueryMemory, and takes the first
// region after itself with state Code (3) and permission R-X (5). It does
// not relocate or link the module: a libnx program relocates itself
// (switch_crt0.s calls __nx_dynamic). It jumps to the start of the module
// with its own X0 and X1, which libnx takes as the NSO entry
// (switch_crt0.s). With no module, it ends the process.
//
// MemoryInfo (Switchbrew SVC page) has the address at 0, the size at 8,
// the state at 0x10 and the permission at 0x18. SVC numbers from libnx
// svc.s: svcQueryMemory 0x06, svcExitProcess 0x07.

    .section .text, "ax", %progbits
    .global _start
_start:
    mov  x19, x0
    mov  x20, x1
    adr  x21, _start
    mov  x22, x21
    sub  sp, sp, #0x30
1:  mov  x0, sp
    mov  x2, x22
    svc  #0x06
    cbnz w0, 3f
    ldp  x22, x9, [sp]
    ldr  w10, [sp, #0x10]
    ldr  w11, [sp, #0x18]
    cmp  x22, x21
    b.eq 2f
    cmp  w10, #3
    ccmp w11, #5, #0, eq
    b.eq 4f
    // The next region. The last region ends at 2^64, where the sum wraps.
2:  adds x22, x22, x9
    b.cc 1b
3:  svc  #0x07
4:  add  sp, sp, #0x30
    mov  x0, x19
    mov  x1, x20
    br   x22

    // elf2nso takes three loadable segments: text, read-only data and
    // data.
    .section .rodata, "a"
    .ascii "Smac test rtld"

    .section .data, "aw"
    .quad 0
