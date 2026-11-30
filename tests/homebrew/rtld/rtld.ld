/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/* The three loadable segments that elf2nso takes, each page aligned:
 * text, read-only data and data. */

OUTPUT_ARCH(aarch64)
ENTRY(_start)

PHDRS
{
    code   PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data   PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = 0;
    .text : { *(.text) } :code
    . = ALIGN(0x1000);
    .rodata : { *(.rodata) } :rodata
    . = ALIGN(0x1000);
    .data : { *(.data) } :data
    .bss : { *(.bss) } :data
}
