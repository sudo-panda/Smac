// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A 128-bit instruction word of the Volta to Ampere encoding (SM70 to
//! SM86), with a record of the bits that the decoder has read.
//!
//! Bits 105 to 126 hold scheduling control (stall, yield, barriers and
//! reuse: Mesa NAK `sm70_encode.rs`, `set_instr_deps`). They do not change
//! the result of an instruction, so the decoder never looks at them.

/// The bits that hold the operation; the bits from here up are scheduling
/// control.
pub const OPERATION_BITS: u32 = 105;

/// An instruction word and the bits of it that the decoder has read.
#[derive(Clone, Copy, Debug)]
pub struct Word {
    bits: u128,
    read: u128,
}

impl Word {
    /// The word of the 16 bytes `bytes` (little-endian).
    pub fn new(bytes: [u8; 16]) -> Word {
        Word {
            bits: u128::from_le_bytes(bytes),
            read: 0,
        }
    }

    /// The word with the value `bits`.
    pub fn from_bits(bits: u128) -> Word {
        Word { bits, read: 0 }
    }

    /// The raw value of the word.
    pub fn bits(&self) -> u128 {
        self.bits
    }

    /// Reads the field of bits `start..end` (at most 64 bits).
    pub fn field(&mut self, start: u32, end: u32) -> u64 {
        debug_assert!(start < end && end - start <= 64 && end <= 128);
        let width = end - start;
        let mask = if width == 128 {
            u128::MAX
        } else {
            (1u128 << width) - 1
        };
        self.read |= mask << start;
        ((self.bits >> start) & mask) as u64
    }

    /// Reads the bit `n`.
    pub fn bit(&mut self, n: u32) -> bool {
        self.field(n, n + 1) != 0
    }

    /// Reads the field of bits `start..end` as a two's complement number.
    pub fn signed_field(&mut self, start: u32, end: u32) -> i64 {
        let width = end - start;
        let value = self.field(start, end);
        let shift = 64 - width;
        ((value << shift) as i64) >> shift
    }

    /// Marks the field `start..end` as read without reading it: a field
    /// whose value does not change the result (for example a source slot
    /// that the operation ignores).
    pub fn ignore(&mut self, start: u32, end: u32) {
        debug_assert!(start < end && end <= 128);
        let width = end - start;
        let mask = if width == 128 {
            u128::MAX
        } else {
            (1u128 << width) - 1
        };
        self.read |= mask << start;
    }

    /// The operation bits that are set but that the decoder has not read.
    pub fn unread(&self) -> u128 {
        let operation = (1u128 << OPERATION_BITS) - 1;
        self.bits & !self.read & operation
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds instruction words from fields, for tests.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Builder(pub u128);

    impl Builder {
        /// A word with the 12-bit opcode `opcode` and the guard predicate PT
        /// (bits 12..15 = 7; NAK `sm70_encode.rs`, `set_pred`).
        pub fn new(opcode: u16) -> Builder {
            Builder(u128::from(opcode) | (7 << 12))
        }

        /// Sets the field `start..end` to `value`.
        pub fn set(mut self, start: u32, end: u32, value: u64) -> Builder {
            let mask = (1u128 << (end - start)) - 1;
            assert_eq!(u128::from(value) & !mask, 0, "value too wide");
            self.0 = (self.0 & !(mask << start)) | (u128::from(value) << start);
            self
        }

        /// Sets the bit `n`.
        pub fn bit(self, n: u32, value: bool) -> Builder {
            self.set(n, n + 1, u64::from(value))
        }

        /// The 16 bytes of the word.
        pub fn bytes(self) -> [u8; 16] {
            self.0.to_le_bytes()
        }
    }

    #[test]
    fn field_reads_bits_and_records_them() {
        let mut word = Word::from_bits(0xabc | (0x5 << 12) | (1 << 104));
        assert_eq!(word.field(0, 12), 0xabc);
        assert_eq!(word.field(12, 15), 5);
        assert_eq!(word.unread(), 1 << 104);
        assert!(word.bit(104));
        assert_eq!(word.unread(), 0);
    }

    #[test]
    fn scheduling_bits_are_never_unread() {
        let word = Word::from_bits(u128::MAX << OPERATION_BITS);
        assert_eq!(word.unread(), 0);
    }

    #[test]
    fn signed_field_extends_the_sign() {
        let mut word = Word::from_bits(0b110 << 4);
        assert_eq!(word.signed_field(4, 7), -2);
        let mut word = Word::from_bits(0b010 << 4);
        assert_eq!(word.signed_field(4, 7), 2);
    }

    #[test]
    fn builder_sets_fields() {
        let word = Builder::new(0x947).set(34, 82, 0x3).bit(90, true);
        let mut decoded = Word::new(word.bytes());
        assert_eq!(decoded.field(0, 12), 0x947);
        assert_eq!(decoded.field(12, 15), 7);
        assert_eq!(decoded.field(34, 82), 3);
        assert!(decoded.bit(90));
    }
}
