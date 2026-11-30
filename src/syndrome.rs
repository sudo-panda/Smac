// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Decoding of the AArch64 exception syndrome (ESR_ELx).
//!
//! The field layout comes from the Arm Architecture Reference Manual for
//! A-profile, register ESR_EL2: EC is bits [31:26], IL is bit 25, and ISS is
//! bits [24:0]. Bits [63:32] hold other fields (ISS2) or are RES0.

/// Exception class of an HVC instruction in AArch64 state.
pub const EC_HVC64: u8 = 0x16;

/// An exception syndrome, as in ESR_EL1 or ESR_EL2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Syndrome(pub u64);

impl Syndrome {
    /// The exception class (EC), bits [31:26].
    pub fn exception_class(self) -> u8 {
        ((self.0 >> 26) & 0x3f) as u8
    }

    /// The 16-bit immediate of an HVC instruction (ISS bits [15:0]), or
    /// `None` if the exception class is not [`EC_HVC64`].
    pub fn hvc_immediate(self) -> Option<u16> {
        (self.exception_class() == EC_HVC64).then_some((self.0 & 0xffff) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_hvc_class_and_immediate() {
        // EC 0x16, IL 1, immediate 1.
        let syndrome = Syndrome(0x5a00_0001);
        assert_eq!(syndrome.exception_class(), EC_HVC64);
        assert_eq!(syndrome.hvc_immediate(), Some(1));
        assert_eq!(Syndrome(0x5a00_ffff).hvc_immediate(), Some(0xffff));
    }

    #[test]
    fn ignores_bits_above_bit_31() {
        assert_eq!(Syndrome(0x1f_5a00_0002).exception_class(), EC_HVC64);
        assert_eq!(Syndrome(0x1f_5a00_0002).hvc_immediate(), Some(2));
    }

    #[test]
    fn other_classes_have_no_hvc_immediate() {
        // EC 0x24: data abort from a lower exception level.
        let syndrome = Syndrome(0x9200_0046);
        assert_eq!(syndrome.exception_class(), 0x24);
        assert_eq!(syndrome.hvc_immediate(), None);
    }
}
