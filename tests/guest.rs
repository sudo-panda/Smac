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
