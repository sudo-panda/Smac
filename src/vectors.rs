// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest EL1 exception vector table.
//!
//! The table has 16 entries, 0x80 bytes apart, and VBAR_EL1 holds its
//! address. VBAR_EL1 bits [10:0] are RES0, so the table is 2 KiB aligned.
//! Entry `n` runs `hvc #(HVC_BASE + n)`. `hv::run_until_stop` sees the hvc
//! and reads ESR_EL1, FAR_EL1 and ELR_EL1. The entry for a synchronous
//! exception from EL0 in AArch64 then runs `eret`: after the host handles
//! an SVC, the vCPU runs again and returns to EL0. The other entries branch
//! back to the hvc, so a vCPU that runs again gives the same exit again.
//!
//! Source: Arm Architecture Reference Manual for A-profile (DDI 0487 M.d),
//! D1.4.1.6 Exception vectors (rule RYXCL) for the vector offsets, and C6.2
//! for the HVC and B instruction encodings. Clang assembled the same words.

/// The HVC immediate of entry 0. Entry `n` uses `HVC_BASE + n`, so guest
/// programs must not use these immediates.
pub const HVC_BASE: u16 = 0xff00;

/// The number of entries.
pub const ENTRY_COUNT: u16 = 16;

/// The distance between two entries in bytes.
pub const ENTRY_SIZE: u64 = 0x80;

/// The size of the table in bytes.
pub const TABLE_SIZE: usize = 0x800;

/// The entry for a synchronous exception from EL0 in AArch64 (offset
/// 0x400).
pub const LOWER_EL_AARCH64_SYNCHRONOUS: u16 = 8;

/// `b . - 4`: B with imm26 = -1.
const BRANCH_TO_PREVIOUS: u32 = 0x17ff_ffff;

/// `eret`.
const ERET: u32 = 0xd69f_03e0;

/// `hvc #immediate`: 0xd400_0002 with imm16 in bits [20:5].
fn hvc(immediate: u16) -> u32 {
    0xd400_0002 | (u32::from(immediate) << 5)
}

/// The vector table, ready to write to guest memory.
pub fn table() -> [u8; TABLE_SIZE] {
    let mut table = [0; TABLE_SIZE];
    for entry in 0..ENTRY_COUNT {
        let offset = usize::from(entry) * ENTRY_SIZE as usize;
        let next = if entry == LOWER_EL_AARCH64_SYNCHRONOUS {
            ERET
        } else {
            BRANCH_TO_PREVIOUS
        };
        table[offset..offset + 4].copy_from_slice(&hvc(HVC_BASE + entry).to_le_bytes());
        table[offset + 4..offset + 8].copy_from_slice(&next.to_le_bytes());
    }
    table
}

/// The entry that runs `hvc #immediate`, or `None` if no entry does.
pub fn entry(immediate: u16) -> Option<u16> {
    immediate
        .checked_sub(HVC_BASE)
        .filter(|&entry| entry < ENTRY_COUNT)
}

/// What takes the exception to an entry: for example "synchronous
/// exception at the current EL with SP_ELx".
pub fn describe(entry: u16) -> String {
    let kind = match entry % 4 {
        0 => "synchronous exception",
        1 => "IRQ",
        2 => "FIQ",
        _ => "SError",
    };
    let source = match entry / 4 {
        0 => "at the current EL with SP_EL0",
        1 => "at the current EL with SP_ELx",
        2 => "from a lower EL in AArch64",
        _ => "from a lower EL in AArch32",
    };
    format!("{kind} {source}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_gives_the_assembled_words() {
        let table = table();
        let words: Vec<u32> = table
            .chunks(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect();
        // From clang -c and otool -tv: hvc #0xff00 to #0xff0f, b . - 4 and
        // eret.
        let hvcs = [
            0xd41f_e002,
            0xd41f_e022,
            0xd41f_e042,
            0xd41f_e062,
            0xd41f_e082,
            0xd41f_e0a2,
            0xd41f_e0c2,
            0xd41f_e0e2,
            0xd41f_e102,
            0xd41f_e122,
            0xd41f_e142,
            0xd41f_e162,
            0xd41f_e182,
            0xd41f_e1a2,
            0xd41f_e1c2,
            0xd41f_e1e2,
        ];
        for (entry, hvc) in hvcs.into_iter().enumerate() {
            let entry_words = &words[entry * 32..(entry + 1) * 32];
            assert_eq!(entry_words[0], hvc, "entry {entry}");
            let next = if entry == 8 { 0xd69f_03e0 } else { 0x17ff_ffff };
            assert_eq!(entry_words[1], next, "entry {entry}");
            assert!(entry_words[2..].iter().all(|&word| word == 0));
        }
    }

    #[test]
    fn finds_the_entry_of_an_immediate() {
        assert_eq!(entry(0xff00), Some(0));
        assert_eq!(entry(0xff04), Some(4));
        assert_eq!(entry(0xff0f), Some(15));
        assert_eq!(entry(0xff10), None);
        assert_eq!(entry(0xfeff), None);
        assert_eq!(entry(0), None);
    }

    #[test]
    fn describes_entries() {
        assert_eq!(
            describe(4),
            "synchronous exception at the current EL with SP_ELx"
        );
        assert_eq!(
            describe(8),
            "synchronous exception from a lower EL in AArch64"
        );
        assert_eq!(describe(1), "IRQ at the current EL with SP_EL0");
        assert_eq!(describe(15), "SError from a lower EL in AArch32");
    }
}
