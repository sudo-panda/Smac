// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Decoding of the AArch64 exception syndrome (ESR_ELx).
//!
//! The field layout comes from the Arm Architecture Reference Manual for
//! A-profile, register ESR_EL2: EC is bits [31:26], IL is bit 25, and ISS is
//! bits [24:0]. Bits [63:32] hold other fields (ISS2) or are RES0. The
//! abort fields and fault status codes come from the ISS encodings for
//! instruction and data aborts in the same register description.

use std::fmt;

/// Exception class of an SVC instruction in AArch64 state.
pub const EC_SVC64: u8 = 0x15;
/// A trapped MSR, MRS or System instruction, in AArch64 state.
pub const EC_SYSTEM_REGISTER: u8 = 0x18;
/// Exception class of an HVC instruction in AArch64 state.
pub const EC_HVC64: u8 = 0x16;
/// Exception class of an instruction abort from a lower exception level.
pub const EC_INSTRUCTION_ABORT_LOWER: u8 = 0x20;
/// Exception class of an instruction abort at the same exception level.
pub const EC_INSTRUCTION_ABORT_SAME: u8 = 0x21;
/// Exception class of a data abort from a lower exception level.
pub const EC_DATA_ABORT_LOWER: u8 = 0x24;
/// Exception class of a data abort at the same exception level.
pub const EC_DATA_ABORT_SAME: u8 = 0x25;

/// The fault status code of an abort (IFSC or DFSC, ISS bits [5:0]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultStatus {
    AddressSize {
        level: u8,
    },
    Translation {
        level: u8,
    },
    AccessFlag {
        level: u8,
    },
    Permission {
        level: u8,
    },
    Alignment,
    /// A code that this decoder does not name.
    Other(u8),
}

impl fmt::Display for FaultStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FaultStatus::AddressSize { level } => write!(f, "address size fault, level {level}"),
            FaultStatus::Translation { level } => write!(f, "translation fault, level {level}"),
            FaultStatus::AccessFlag { level } => write!(f, "access flag fault, level {level}"),
            FaultStatus::Permission { level } => write!(f, "permission fault, level {level}"),
            FaultStatus::Alignment => write!(f, "alignment fault"),
            FaultStatus::Other(code) => write!(f, "fault status {code:#04x}"),
        }
    }
}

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

    /// The access of a trapped MSR or MRS (EC 0x18), or `None` for another
    /// exception class. The ISS fields: bit 0 the direction (1 for a read),
    /// bits [4:1] CRm, [9:5] Rt, [13:10] CRn, [16:14] Op1, [19:17] Op2 and
    /// [21:20] Op0. Source: the Arm Architecture Reference Manual for
    /// A-profile (DDI 0487 M.d), the ESR_EL1 ISS encoding for an exception
    /// from MSR, MRS, or System instruction execution in AArch64 state.
    pub fn system_register_access(self) -> Option<SystemRegisterAccess> {
        if self.exception_class() != EC_SYSTEM_REGISTER {
            return None;
        }
        let field = |shift: u32, bits: u32| ((self.0 >> shift) & ((1 << bits) - 1)) as u8;
        Some(SystemRegisterAccess {
            register: SystemRegister {
                op0: field(20, 2),
                op1: field(14, 3),
                crn: field(10, 4),
                crm: field(1, 4),
                op2: field(17, 3),
            },
            rt: field(5, 5),
            read: field(0, 1) == 1,
        })
    }

    /// The 16-bit immediate of an SVC instruction (ISS bits [15:0]), or
    /// `None` if the exception class is not [`EC_SVC64`].
    pub fn svc_immediate(self) -> Option<u16> {
        (self.exception_class() == EC_SVC64).then_some((self.0 & 0xffff) as u16)
    }

    /// True for an instruction abort or a data abort.
    pub fn is_abort(self) -> bool {
        self.is_instruction_abort() || self.is_data_abort()
    }

    fn is_instruction_abort(self) -> bool {
        matches!(
            self.exception_class(),
            EC_INSTRUCTION_ABORT_LOWER | EC_INSTRUCTION_ABORT_SAME
        )
    }

    fn is_data_abort(self) -> bool {
        matches!(
            self.exception_class(),
            EC_DATA_ABORT_LOWER | EC_DATA_ABORT_SAME
        )
    }

    /// The fault status of an abort, or `None` for other classes. Codes 0x08
    /// and 0x0c (level 0 access flag and permission faults) exist only with
    /// FEAT_LPA2, so they decode as `Other`.
    pub fn fault_status(self) -> Option<FaultStatus> {
        if !self.is_abort() {
            return None;
        }
        let code = (self.0 & 0x3f) as u8;
        Some(match code {
            0x00..=0x03 => FaultStatus::AddressSize { level: code },
            0x04..=0x07 => FaultStatus::Translation { level: code - 0x04 },
            0x09..=0x0b => FaultStatus::AccessFlag { level: code - 0x08 },
            0x0d..=0x0f => FaultStatus::Permission { level: code - 0x0c },
            0x21 if self.is_data_abort() => FaultStatus::Alignment,
            _ => FaultStatus::Other(code),
        })
    }

    /// True for a data abort that a write caused (WnR, ISS bit 6).
    pub fn is_write(self) -> bool {
        self.is_data_abort() && self.0 & (1 << 6) != 0
    }

    /// True for an abort on a stage 1 table walk (S1PTW, ISS bit 7): a
    /// stage 2 fault while the walk read a guest translation table. The IPA
    /// of the fault is then the address of that table.
    pub fn is_stage_1_walk(self) -> bool {
        self.is_abort() && self.0 & (1 << 7) != 0
    }

    /// False if the fault address register does not hold the faulting
    /// address (FnV, ISS bit 10, for an abort).
    pub fn address_is_valid(self) -> bool {
        !(self.is_abort() && self.0 & (1 << 10) != 0)
    }
}

/// A system register: its Op0, Op1, CRn, CRm and Op2 encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRegister {
    pub op0: u8,
    pub op1: u8,
    pub crn: u8,
    pub crm: u8,
    pub op2: u8,
}

impl SystemRegister {
    pub const CNTFRQ_EL0: SystemRegister = SystemRegister::new(3, 3, 14, 0, 0);
    pub const CNTPCT_EL0: SystemRegister = SystemRegister::new(3, 3, 14, 0, 1);
    pub const CNTVCT_EL0: SystemRegister = SystemRegister::new(3, 3, 14, 0, 2);

    const fn new(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> SystemRegister {
        SystemRegister {
            op0,
            op1,
            crn,
            crm,
            op2,
        }
    }
}

/// The generic name, for example S3_3_C14_C0_1 for CNTPCT_EL0.
impl fmt::Display for SystemRegister {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let SystemRegister {
            op0,
            op1,
            crn,
            crm,
            op2,
        } = self;
        write!(f, "S{op0}_{op1}_C{crn}_C{crm}_{op2}")
    }
}

/// A trapped MSR or MRS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRegisterAccess {
    pub register: SystemRegister,
    /// The general register Rt. 31 is XZR.
    pub rt: u8,
    /// True for MRS, a read. False for MSR.
    pub read: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ESR_EL1 values of EL0 reads that the guest trapped: mrs x19,
    /// cntpct_el0 and mrs x19, cntvct_el0 (the words from clang -c and
    /// otool -t encode the same fields).
    #[test]
    fn decodes_a_trapped_mrs() {
        let access = Syndrome(0x6232_fa61).system_register_access().unwrap();
        assert_eq!(access.register, SystemRegister::CNTPCT_EL0);
        assert_eq!((access.rt, access.read), (19, true));
        assert_eq!(access.register.to_string(), "S3_3_C14_C0_1");
        let access = Syndrome(0x6234_fa61).system_register_access().unwrap();
        assert_eq!(access.register, SystemRegister::CNTVCT_EL0);
        // An MSR: the direction bit is 0.
        let access = Syndrome(0x6234_fa60).system_register_access().unwrap();
        assert!(!access.read);
        // Another exception class.
        assert_eq!(Syndrome(0x5600_0000).system_register_access(), None);
    }

    #[test]
    fn decodes_hvc_class_and_immediate() {
        // EC 0x16, IL 1, immediate 1.
        let syndrome = Syndrome(0x5a00_0001);
        assert_eq!(syndrome.exception_class(), EC_HVC64);
        assert_eq!(syndrome.hvc_immediate(), Some(1));
        assert_eq!(Syndrome(0x5a00_ffff).hvc_immediate(), Some(0xffff));
    }

    #[test]
    fn decodes_svc_class_and_immediate() {
        // EC 0x15, IL 1, immediate 0x27.
        let syndrome = Syndrome(0x5600_0027);
        assert_eq!(syndrome.exception_class(), EC_SVC64);
        assert_eq!(syndrome.svc_immediate(), Some(0x27));
        assert_eq!(syndrome.hvc_immediate(), None);
        assert_eq!(Syndrome(0x5a00_0027).svc_immediate(), None);
        // All 16 bits of the immediate.
        assert_eq!(Syndrome(0x5600_ffff).svc_immediate(), Some(0xffff));
        assert_eq!(Syndrome(0x5600_1234).svc_immediate(), Some(0x1234));
    }

    #[test]
    fn ignores_bits_above_bit_31() {
        assert_eq!(Syndrome(0x1f_5a00_0002).exception_class(), EC_HVC64);
        assert_eq!(Syndrome(0x1f_5a00_0002).hvc_immediate(), Some(2));
    }

    // 0x96000007, 0x9600004f, 0x9600000b, 0x96000003, 0x86000007,
    // 0x93c28006 and 0x92000087 are values that a probe saw on an Apple M4.
    // The others change single fields of them.

    #[test]
    fn decodes_data_aborts() {
        // A load from a virtual address that the guest tables do not map.
        let load = Syndrome(0x9600_0007);
        assert_eq!(load.exception_class(), EC_DATA_ABORT_SAME);
        assert_eq!(
            load.fault_status(),
            Some(FaultStatus::Translation { level: 3 })
        );
        assert!(!load.is_write());
        assert!(load.address_is_valid());
        // A store to a read-only page.
        let store = Syndrome(0x9600_004f);
        assert_eq!(
            store.fault_status(),
            Some(FaultStatus::Permission { level: 3 })
        );
        assert!(store.is_write());
        assert_eq!(
            Syndrome(0x9600_000b).fault_status(),
            Some(FaultStatus::AccessFlag { level: 3 })
        );
        assert_eq!(
            Syndrome(0x9600_0021).fault_status(),
            Some(FaultStatus::Alignment)
        );
        // A store to an IPA that the VM does not map: a stage 2 fault.
        let stage_2 = Syndrome(0x93c2_8046);
        assert_eq!(stage_2.exception_class(), EC_DATA_ABORT_LOWER);
        assert_eq!(
            stage_2.fault_status(),
            Some(FaultStatus::Translation { level: 2 })
        );
        assert!(stage_2.is_write());
    }

    #[test]
    fn decodes_instruction_aborts() {
        let fetch = Syndrome(0x8600_0007);
        assert_eq!(fetch.exception_class(), EC_INSTRUCTION_ABORT_SAME);
        assert_eq!(
            fetch.fault_status(),
            Some(FaultStatus::Translation { level: 3 })
        );
        // WnR has no meaning for an instruction abort.
        assert!(!Syndrome(0x8600_0047).is_write());
        // 0x21 is an alignment fault only for data aborts.
        assert_eq!(
            Syndrome(0x8600_0021).fault_status(),
            Some(FaultStatus::Other(0x21))
        );
    }

    #[test]
    fn decodes_address_size_faults_and_names_each_status() {
        // An output address above the IPS size, at level 3.
        assert_eq!(
            Syndrome(0x9600_0003).fault_status(),
            Some(FaultStatus::AddressSize { level: 3 })
        );
        let names = [
            (
                FaultStatus::AddressSize { level: 1 },
                "address size fault, level 1",
            ),
            (
                FaultStatus::Translation { level: 2 },
                "translation fault, level 2",
            ),
            (
                FaultStatus::AccessFlag { level: 3 },
                "access flag fault, level 3",
            ),
            (
                FaultStatus::Permission { level: 1 },
                "permission fault, level 1",
            ),
            (FaultStatus::Alignment, "alignment fault"),
        ];
        for (status, name) in names {
            assert_eq!(status.to_string(), name);
        }
    }

    #[test]
    fn finds_faults_on_a_stage_1_table_walk() {
        // A load whose level 3 table has no guest memory behind it.
        assert!(Syndrome(0x9200_0087).is_stage_1_walk());
        assert!(!Syndrome(0x93c2_8006).is_stage_1_walk());
        assert!(!Syndrome(0x5a00_0080).is_stage_1_walk());
    }

    #[test]
    fn unknown_fault_codes_and_invalid_addresses() {
        // A synchronous external abort, with FnV set.
        let external = Syndrome(0x9600_0410);
        assert_eq!(external.fault_status(), Some(FaultStatus::Other(0x10)));
        assert!(!external.address_is_valid());
        assert_eq!(FaultStatus::Other(0x10).to_string(), "fault status 0x10");
        assert_eq!(
            FaultStatus::Translation { level: 3 }.to_string(),
            "translation fault, level 3"
        );
    }

    #[test]
    fn other_classes_have_no_hvc_immediate() {
        // EC 0x24: data abort from a lower exception level.
        let syndrome = Syndrome(0x9200_0046);
        assert_eq!(syndrome.exception_class(), 0x24);
        assert_eq!(syndrome.hvc_immediate(), None);
        // An HVC is not an abort.
        assert_eq!(Syndrome(0x5a00_0001).fault_status(), None);
        assert!(!Syndrome(0x5a00_0041).is_write());
    }
}
