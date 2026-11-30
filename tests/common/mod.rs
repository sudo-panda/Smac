// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Code that the integration tests share. Each test binary uses a part of it.

#![allow(dead_code, unused_macros, unused_imports)]

/// Defines `fn $name() -> &'static [u8]`, which returns the machine code of
/// a guest program.
///
/// The program is AArch64 assembly, one line for each string. In this
/// syntax, `;` starts a comment. The Rust compiler assembles it with
/// `global_asm!` (LLVM's integrated assembler, which clang also uses) into
/// the section `__TEXT,__smac_guest` of the test binary. Rules:
///
/// - The guest runs a copy of the bytes at another address. The program
///   starts on a 4 KiB boundary and is loaded at a 4 KiB boundary, so `adr`,
///   `adrp` with `@PAGE` and `@PAGEOFF`, branches and literal loads give the
///   right address for labels in the program. A reference to anything
///   outside the program does not.
/// - Data that `.p2align 12` or less aligns in the program has the same
///   alignment in the guest. With the MMU off, all data accesses are Device
///   memory accesses, and an unaligned one is an alignment fault.
/// - `ldr xN, =value` works: the literal pool is at the end of the program.
/// - Bytes that a line puts in another section are not part of the program.
/// - Use numeric labels (`1:`, `1b`). A named label is a symbol of the test
///   binary, so its name must be unique there. All programs of a test binary
///   share the numeric labels, so a program must define each label it uses.
/// - Write `{{` and `}}` for `{` and `}`.
macro_rules! guest_program {
    ($name:ident, $($line:literal),* $(,)?) => {
        core::arch::global_asm!(concat!(
            // no_dead_strip keeps the code after a named label, which starts
            // a new linker atom that nothing else refers to.
            ".pushsection __TEXT,__smac_guest,regular,no_dead_strip\n",
            ".p2align 12\n",
            ".private_extern _smac_guest_", stringify!($name), "_start\n",
            ".private_extern _smac_guest_", stringify!($name), "_end\n",
            "_smac_guest_", stringify!($name), "_start:\n",
            $($line, "\n",)*
            // Back to the program section, if a line changed the section.
            ".section __TEXT,__smac_guest,regular,no_dead_strip\n",
            ".ltorg\n",
            "_smac_guest_", stringify!($name), "_end:\n",
            ".popsection\n",
        ));

        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!("smac_guest_", stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!("smac_guest_", stringify!($name), "_end")]
                static END: u8;
            }
            let start = &raw const START;
            let len = &raw const END as usize - start as usize;
            // SAFETY: the macro puts START and then END in __TEXT,__smac_guest,
            // around the bytes of the program. The section is read-only for
            // the life of the process.
            unsafe { std::slice::from_raw_parts(start, len) }
        }
    };
}

pub(crate) use guest_program;
