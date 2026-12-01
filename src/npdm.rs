// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The NPDM format: the process settings of the program in an ExeFS
//! (`main.npdm`).
//!
//! The layout comes from the Switchbrew NPDM page
//! (https://switchbrew.org/wiki/NPDM): the META header, then the ACID and
//! ACI0 blocks at the offsets that META gives. The ACID block starts with
//! an RSA signature and an RSA public key. Each is 0x100 bytes on the
//! Switch 1 and 0x180 bytes on the Switch 2, where the keys are 3072-bit
//! (Switchbrew NPDM page; Lichii and Eglantine find the "ACID" magic at
//! 0x300 for Switch 2 programs, src/core/file_sys/program_metadata.cpp).
//! The place of the magic tells the two consoles apart.

use std::fmt;

use crate::console::Console;
use crate::scheduler::{CORE_COUNT, LOWEST_PRIORITY};

const META_SIZE: usize = 0x80;

/// The size of the signature and public key before the ACID header, on
/// each console.
const ACID_KEYS_SWITCH_1: usize = 0x200;
const ACID_KEYS_SWITCH_2: usize = 0x300;

/// The ACI0 header is 0x40 bytes. The program ID is at 0x10.
const ACI0_SIZE: usize = 0x40;

/// Flags0 bit 0: Is64BitInstruction.
const FLAG_64_BIT: u8 = 1 << 0;

/// ProcessAddressSpace in Flags0 bits 1 to 3: AddressSpace64Bit39 (3),
/// the only one that Smac supports (`crate::layout`).
const ADDRESS_SPACE_64_BIT_39: u8 = 3;

/// The main thread stack size is a multiple of 0x1000 (Switchbrew NPDM
/// page, MainThreadStackSize).
const STACK_ALIGNMENT: u32 = 0x1000;

/// The process settings of a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Npdm {
    pub console: Console,
    pub main_thread_priority: u8,
    pub main_thread_core: usize,
    pub main_thread_stack_size: u32,
    /// The memory that the kernel takes from the process for its own data
    /// (SystemResourceSize).
    pub system_resource_size: u32,
    /// The program ID of ACI0.
    pub program_id: u64,
}

/// Why an NPDM cannot be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NpdmError {
    TooShort {
        len: usize,
    },
    BadMagic {
        magic: [u8; 4],
    },
    /// A block that META gives is not all in the file.
    OutOfFile {
        block: &'static str,
        offset: u32,
        size: u32,
        len: usize,
    },
    /// The ACID block has the "ACID" magic at neither place.
    NoAcidMagic,
    BadAci0Magic {
        magic: [u8; 4],
    },
    /// A 32-bit program.
    Not64Bit,
    /// An address space type other than AddressSpace64Bit39.
    AddressSpace(u8),
    BadPriority(u8),
    /// A main thread core that Smac does not have.
    BadCore(u8),
    /// A main thread stack size that is zero or not a multiple of 0x1000.
    BadStackSize(u32),
}

impl fmt::Display for NpdmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NpdmError::TooShort { len } => write!(
                f,
                "the NPDM is {len:#x} bytes, shorter than its {META_SIZE:#x}-byte META header"
            ),
            NpdmError::BadMagic { magic } => {
                write!(f, "the NPDM starts with {magic:02x?}, not \"META\"")
            }
            NpdmError::OutOfFile {
                block,
                offset,
                size,
                len,
            } => write!(
                f,
                "the NPDM {block} block ({size:#x} bytes at {offset:#x}) is not in the \
                 {len:#x}-byte file"
            ),
            NpdmError::NoAcidMagic => write!(
                f,
                "the NPDM ACID block has no \"ACID\" magic at 0x200 (Switch 1) or 0x300 \
                 (Switch 2)"
            ),
            NpdmError::BadAci0Magic { magic } => {
                write!(
                    f,
                    "the NPDM ACI0 block starts with {magic:02x?}, not \"ACI0\""
                )
            }
            NpdmError::Not64Bit => write!(f, "the NPDM is for a 32-bit program"),
            NpdmError::AddressSpace(space) => write!(
                f,
                "the NPDM asks for address space type {space}, and Smac supports only type 3 \
                 (AddressSpace64Bit39)"
            ),
            NpdmError::BadPriority(priority) => write!(
                f,
                "the NPDM main thread priority {priority:#x} is not in 0 to \
                 {LOWEST_PRIORITY:#x}"
            ),
            NpdmError::BadCore(core) => write!(
                f,
                "the NPDM main thread core {core} is not one of the {CORE_COUNT} cores"
            ),
            NpdmError::BadStackSize(size) => write!(
                f,
                "the NPDM main thread stack size {size:#x} is not a nonzero multiple of \
                 {STACK_ALIGNMENT:#x}"
            ),
        }
    }
}

impl std::error::Error for NpdmError {}

impl Npdm {
    pub fn parse(bytes: &[u8]) -> Result<Npdm, NpdmError> {
        if bytes.len() < META_SIZE {
            return Err(NpdmError::TooShort { len: bytes.len() });
        }
        let word =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let magic: [u8; 4] = bytes[..4].try_into().unwrap();
        if magic != *b"META" {
            return Err(NpdmError::BadMagic { magic });
        }
        let block = |name: &'static str, offset_field: usize| {
            let offset = word(offset_field);
            let size = word(offset_field + 4);
            let start = offset as usize;
            start
                .checked_add(size as usize)
                .and_then(|end| bytes.get(start..end))
                .ok_or(NpdmError::OutOfFile {
                    block: name,
                    offset,
                    size,
                    len: bytes.len(),
                })
        };
        let aci0 = block("ACI0", 0x70)?;
        let acid = block("ACID", 0x78)?;
        let has_magic = |at: usize| acid.get(at..at + 4) == Some(b"ACID");
        let console = if has_magic(ACID_KEYS_SWITCH_1) {
            Console::Switch1
        } else if has_magic(ACID_KEYS_SWITCH_2) {
            Console::Switch2
        } else {
            return Err(NpdmError::NoAcidMagic);
        };
        if aci0.len() < ACI0_SIZE {
            return Err(NpdmError::OutOfFile {
                block: "ACI0",
                offset: word(0x70),
                size: ACI0_SIZE as u32,
                len: bytes.len(),
            });
        }
        let aci0_magic: [u8; 4] = aci0[..4].try_into().unwrap();
        if aci0_magic != *b"ACI0" {
            return Err(NpdmError::BadAci0Magic { magic: aci0_magic });
        }
        let flags = bytes[0xc];
        if flags & FLAG_64_BIT == 0 {
            return Err(NpdmError::Not64Bit);
        }
        let address_space = (flags >> 1) & 0b111;
        if address_space != ADDRESS_SPACE_64_BIT_39 {
            return Err(NpdmError::AddressSpace(address_space));
        }
        let priority = bytes[0xe];
        if priority > LOWEST_PRIORITY {
            return Err(NpdmError::BadPriority(priority));
        }
        let core = bytes[0xf];
        if usize::from(core) >= CORE_COUNT {
            return Err(NpdmError::BadCore(core));
        }
        let stack_size = word(0x1c);
        if stack_size == 0 || !stack_size.is_multiple_of(STACK_ALIGNMENT) {
            return Err(NpdmError::BadStackSize(stack_size));
        }
        Ok(Npdm {
            console,
            main_thread_priority: priority,
            main_thread_core: usize::from(core),
            main_thread_stack_size: stack_size,
            system_resource_size: word(0x14),
            program_id: u64::from_le_bytes(aci0[0x10..0x18].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The settings of a test NPDM.
    pub struct Settings {
        pub console: Console,
        /// META Flags0.
        pub flags: u8,
        pub priority: u8,
        pub core: u8,
        pub stack_size: u32,
        pub system_resource_size: u32,
        pub program_id: u64,
    }

    impl Default for Settings {
        /// A 64-bit Switch 1 program with a 39-bit address space, priority
        /// 0x2c on core 0, a 0x10000-byte stack and program ID
        /// 0x0100_0000_0000_1234.
        fn default() -> Settings {
            Settings {
                console: Console::Switch1,
                flags: FLAG_64_BIT | ADDRESS_SPACE_64_BIT_39 << 1,
                priority: 0x2c,
                core: 0,
                stack_size: 0x10000,
                system_resource_size: 0,
                program_id: 0x0100_0000_0000_1234,
            }
        }
    }

    impl Settings {
        /// The NPDM file: META, then ACID with no access control data,
        /// then ACI0, as npdmtool (switch-tools) lays them out.
        pub fn bytes(&self) -> Vec<u8> {
            let keys = match self.console {
                Console::Switch1 => ACID_KEYS_SWITCH_1,
                Console::Switch2 => ACID_KEYS_SWITCH_2,
            };
            let acid_size = keys + 0x40;
            let aci0_offset = META_SIZE + acid_size;
            let mut file = vec![0; aci0_offset + ACI0_SIZE];
            let put = |file: &mut Vec<u8>, offset: usize, value: u32| {
                file[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
            };
            file[..4].copy_from_slice(b"META");
            file[0xc] = self.flags;
            file[0xe] = self.priority;
            file[0xf] = self.core;
            put(&mut file, 0x14, self.system_resource_size);
            put(&mut file, 0x1c, self.stack_size);
            put(&mut file, 0x70, aci0_offset as u32);
            put(&mut file, 0x74, ACI0_SIZE as u32);
            put(&mut file, 0x78, META_SIZE as u32);
            put(&mut file, 0x7c, acid_size as u32);
            file[META_SIZE + keys..META_SIZE + keys + 4].copy_from_slice(b"ACID");
            file[aci0_offset..aci0_offset + 4].copy_from_slice(b"ACI0");
            file[aci0_offset + 0x10..aci0_offset + 0x18]
                .copy_from_slice(&self.program_id.to_le_bytes());
            file
        }
    }

    #[test]
    fn meta_and_aci0_give_the_process_settings() {
        let settings = Settings {
            priority: 0x31,
            core: 3,
            stack_size: 0x4000,
            system_resource_size: 0x20_0000,
            ..Settings::default()
        };
        assert_eq!(
            Npdm::parse(&settings.bytes()).unwrap(),
            Npdm {
                console: Console::Switch1,
                main_thread_priority: 0x31,
                main_thread_core: 3,
                main_thread_stack_size: 0x4000,
                system_resource_size: 0x20_0000,
                program_id: 0x0100_0000_0000_1234,
            }
        );
    }

    #[test]
    fn the_place_of_the_acid_magic_gives_the_console() {
        let switch_2 = Settings {
            console: Console::Switch2,
            ..Settings::default()
        };
        assert_eq!(
            Npdm::parse(&switch_2.bytes()).unwrap().console,
            Console::Switch2
        );
        let mut bytes = Settings::default().bytes();
        bytes[META_SIZE + 0x200..META_SIZE + 0x204].copy_from_slice(b"ACIX");
        assert_eq!(Npdm::parse(&bytes), Err(NpdmError::NoAcidMagic));
    }

    #[test]
    fn the_headers_must_have_their_magic() {
        assert_eq!(
            Npdm::parse(&[0; 0x7f]),
            Err(NpdmError::TooShort { len: 0x7f })
        );
        let mut bytes = Settings::default().bytes();
        bytes[..4].copy_from_slice(b"ATEM");
        assert_eq!(
            Npdm::parse(&bytes),
            Err(NpdmError::BadMagic { magic: *b"ATEM" })
        );
        let mut bytes = Settings::default().bytes();
        let aci0 = META_SIZE + 0x240;
        bytes[aci0..aci0 + 4].copy_from_slice(b"ACI1");
        assert_eq!(
            Npdm::parse(&bytes),
            Err(NpdmError::BadAci0Magic { magic: *b"ACI1" })
        );
    }

    #[test]
    fn blocks_must_be_in_the_file() {
        let bytes = Settings::default().bytes();
        let short = &bytes[..bytes.len() - 1];
        assert_eq!(
            Npdm::parse(short),
            Err(NpdmError::OutOfFile {
                block: "ACI0",
                offset: 0x2c0,
                size: 0x40,
                len: 0x2ff,
            })
        );
        // An ACI0 block that is shorter than its header.
        let mut bytes = Settings::default().bytes();
        bytes[0x74..0x78].copy_from_slice(&0x20_u32.to_le_bytes());
        assert_eq!(
            Npdm::parse(&bytes),
            Err(NpdmError::OutOfFile {
                block: "ACI0",
                offset: 0x2c0,
                size: 0x40,
                len: 0x300,
            })
        );
        // An offset and a size past the end of the file.
        let mut bytes = Settings::default().bytes();
        bytes[0x78..0x80].copy_from_slice(&[0xff; 8]);
        assert_eq!(
            Npdm::parse(&bytes),
            Err(NpdmError::OutOfFile {
                block: "ACID",
                offset: u32::MAX,
                size: u32::MAX,
                len: 0x300,
            })
        );
    }

    #[test]
    fn smac_supports_64_bit_programs_with_a_39_bit_address_space() {
        let parse = |flags| {
            Npdm::parse(
                &Settings {
                    flags,
                    ..Settings::default()
                }
                .bytes(),
            )
        };
        // AddressSpace64Bit39, but 32-bit instructions.
        assert_eq!(parse(0b110), Err(NpdmError::Not64Bit));
        // 64-bit with AddressSpace64Bit36 (1) and AddressSpace64Bit42 (4).
        assert_eq!(parse(0b0011), Err(NpdmError::AddressSpace(1)));
        assert_eq!(parse(0b1001), Err(NpdmError::AddressSpace(4)));
        // The other flags do not matter.
        assert!(parse(0b1111_0111).is_ok());
    }

    #[test]
    fn the_main_thread_settings_must_be_valid() {
        let parse = |settings: Settings| Npdm::parse(&settings.bytes());
        assert_eq!(
            parse(Settings {
                priority: 0x40,
                ..Settings::default()
            }),
            Err(NpdmError::BadPriority(0x40))
        );
        assert_eq!(
            parse(Settings {
                core: 6,
                ..Settings::default()
            }),
            Err(NpdmError::BadCore(6))
        );
        for stack_size in [0, 0x1800] {
            assert_eq!(
                parse(Settings {
                    stack_size,
                    ..Settings::default()
                }),
                Err(NpdmError::BadStackSize(stack_size))
            );
        }
        assert!(
            parse(Settings {
                priority: 0x3f,
                core: 5,
                ..Settings::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn errors_name_what_is_unsupported() {
        assert_eq!(
            NpdmError::AddressSpace(4).to_string(),
            "the NPDM asks for address space type 4, and Smac supports only type 3 \
             (AddressSpace64Bit39)"
        );
        assert_eq!(
            NpdmError::BadCore(6).to_string(),
            "the NPDM main thread core 6 is not one of the 6 cores"
        );
    }
}
