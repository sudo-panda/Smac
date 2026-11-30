// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The EL1 boot stub that enters EL0.
//!
//! The host starts the vCPU at EL1 at the stub, with the EL0 entry address
//! in X0 and the EL0 PSTATE in X1. The stub copies them to ELR_EL1 and
//! SPSR_EL1, and ERET goes to EL0. X0 and X1 keep these values at EL0.
//!
//! Source: Arm Architecture Reference Manual for A-profile (DDI 0487 M.d),
//! C6.2 for the MSR and ERET encodings, and C5.2 for SPSR_EL1. Clang
//! assembled the same words.

/// `msr elr_el1, x0`, `msr spsr_el1, x1`, `eret`.
const WORDS: [u32; 3] = [0xd518_4020, 0xd518_4001, 0xd69f_03e0];

/// The size of the stub in bytes.
pub const SIZE: usize = 4 * WORDS.len();

/// SPSR_EL1 for EL0 in AArch64 state (EL0t): M[4:0] = 0b00000, and the D,
/// A, I and F masks clear.
pub const SPSR_EL0T: u64 = 0;

/// The stub, ready to write to guest memory.
pub fn stub() -> [u8; SIZE] {
    let mut bytes = [0; SIZE];
    for (word, chunk) in WORDS.iter().zip(bytes.chunks_mut(4)) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_gives_the_assembled_words() {
        // From clang -c and otool -tv.
        assert_eq!(
            stub(),
            [
                0x20, 0x40, 0x18, 0xd5, // msr elr_el1, x0
                0x01, 0x40, 0x18, 0xd5, // msr spsr_el1, x1
                0xe0, 0x03, 0x9f, 0xd6, // eret
            ]
        );
    }
}
