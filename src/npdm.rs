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

/// The ACI0 header is 0x40 bytes. The program ID is at 0x10, and the
/// offset and the size of the kernel capabilities, from the start of ACI0,
/// at 0x30 and 0x34.
const ACI0_SIZE: usize = 0x40;
const ACI0_KERNEL_CAPABILITIES: usize = 0x30;

/// The kernel capability ThreadInfo (Switchbrew NPDM page, Kernel Access
/// Control; CorePriority in Eden src/core/hle/kernel/k_capabilities.h):
/// 0b0111 in bits 0 to 3, the lowest priority (the largest value) in bits
/// 4 to 9, the highest priority in bits 10 to 15, the lowest core in bits
/// 16 to 23 and the highest core in bits 24 to 31.
const THREAD_INFO_ID_MASK: u32 = 0xf;
const THREAD_INFO_ID: u32 = 0b0111;

/// The priorities 0 to 3 are for the kernel: "Processes must not have
/// access to kernel thread priorities" (Eden k_capabilities.cpp,
/// SetCorePriorityCapability).
const KERNEL_PRIORITIES: u32 = 4;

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
    /// The cores that threads of the process can use, a bit for each core,
    /// from the ThreadInfo kernel capability of ACI0.
    pub core_mask: u64,
    /// The priorities that threads of the process can have, a bit for each
    /// priority, from the ThreadInfo kernel capability of ACI0.
    pub priority_mask: u64,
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
    /// The kernel capabilities that ACI0 gives are not all in ACI0.
    CapabilitiesOutOfAci0 {
        offset: u32,
        size: u32,
        aci0_size: usize,
    },
    /// ACI0 has no ThreadInfo kernel capability, or more than one.
    ThreadInfoCount(usize),
    /// A ThreadInfo kernel capability with a core range or a priority range
    /// that is empty, with a kernel priority, or with a core that Smac does
    /// not have.
    BadThreadInfo(u32),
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
            NpdmError::CapabilitiesOutOfAci0 {
                offset,
                size,
                aci0_size,
            } => write!(
                f,
                "the NPDM kernel capabilities ({size:#x} bytes at {offset:#x}) are not in the \
                 {aci0_size:#x}-byte ACI0 block"
            ),
            NpdmError::ThreadInfoCount(count) => write!(
                f,
                "the NPDM has {count} ThreadInfo kernel capabilities, not one"
            ),
            NpdmError::BadThreadInfo(value) => write!(
                f,
                "the NPDM ThreadInfo kernel capability {value:#010x} has an empty core or \
                 priority range, a kernel priority (0 to 3), or a core that is not one of the \
                 {CORE_COUNT} cores"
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
        let (core_mask, priority_mask) = thread_info(aci0)?;
        Ok(Npdm {
            console,
            main_thread_priority: priority,
            main_thread_core: usize::from(core),
            main_thread_stack_size: stack_size,
            system_resource_size: word(0x14),
            program_id: u64::from_le_bytes(aci0[0x10..0x18].try_into().unwrap()),
            core_mask,
            priority_mask,
        })
    }
}

/// The core mask and the priority mask of the ThreadInfo kernel capability
/// of `aci0`. The checks are those of Eden (k_capabilities.cpp,
/// SetCorePriorityCapability), with the cores of Smac. Eden also rejects a
/// second ThreadInfo.
fn thread_info(aci0: &[u8]) -> Result<(u64, u64), NpdmError> {
    let word = |offset: usize| u32::from_le_bytes(aci0[offset..offset + 4].try_into().unwrap());
    let offset = word(ACI0_KERNEL_CAPABILITIES);
    let size = word(ACI0_KERNEL_CAPABILITIES + 4);
    let capabilities = (offset as usize)
        .checked_add(size as usize)
        .and_then(|end| aci0.get(offset as usize..end))
        .ok_or(NpdmError::CapabilitiesOutOfAci0 {
            offset,
            size,
            aci0_size: aci0.len(),
        })?;
    let thread_infos: Vec<u32> = capabilities
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&bytes| u32::from_le_bytes(bytes))
        .filter(|value| value & THREAD_INFO_ID_MASK == THREAD_INFO_ID)
        .collect();
    let [value] = thread_infos[..] else {
        return Err(NpdmError::ThreadInfoCount(thread_infos.len()));
    };
    let lowest_priority = (value >> 4) & 0x3f;
    let highest_priority = (value >> 10) & 0x3f;
    let min_core = (value >> 16) & 0xff;
    let max_core = value >> 24;
    if min_core > max_core
        || highest_priority > lowest_priority
        || highest_priority < KERNEL_PRIORITIES
        || max_core as usize >= CORE_COUNT
    {
        return Err(NpdmError::BadThreadInfo(value));
    }
    let range = |low: u32, high: u32| (low..=high).fold(0, |mask, bit| mask | 1_u64 << bit);
    Ok((
        range(min_core, max_core),
        range(highest_priority, lowest_priority),
    ))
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
        /// The ThreadInfo kernel capability of ACI0, if any.
        pub thread_info: Option<u32>,
    }

    /// A ThreadInfo kernel capability for the cores 0 to 5 and the
    /// priorities 4 to 0x3f: all but the kernel priorities.
    pub const ALL_CORES_AND_PRIORITIES: u32 =
        5 << 24 | KERNEL_PRIORITIES << 10 | 0x3f << 4 | THREAD_INFO_ID;

    impl Default for Settings {
        /// A 64-bit Switch 1 program with a 39-bit address space, priority
        /// 0x2c on core 0, a 0x10000-byte stack, program ID
        /// 0x0100_0000_0000_1234, and all cores and priorities.
        fn default() -> Settings {
            Settings {
                console: Console::Switch1,
                flags: FLAG_64_BIT | ADDRESS_SPACE_64_BIT_39 << 1,
                priority: 0x2c,
                core: 0,
                stack_size: 0x10000,
                system_resource_size: 0,
                program_id: 0x0100_0000_0000_1234,
                thread_info: Some(ALL_CORES_AND_PRIORITIES),
            }
        }
    }

    impl Settings {
        /// The NPDM file: META, then ACID with no access control data,
        /// then ACI0 with the ThreadInfo kernel capability after its
        /// header, as npdmtool (switch-tools) lays them out.
        pub fn bytes(&self) -> Vec<u8> {
            let keys = match self.console {
                Console::Switch1 => ACID_KEYS_SWITCH_1,
                Console::Switch2 => ACID_KEYS_SWITCH_2,
            };
            let acid_size = keys + 0x40;
            let aci0_offset = META_SIZE + acid_size;
            let capabilities_size = 4 * usize::from(self.thread_info.is_some());
            let aci0_size = ACI0_SIZE + capabilities_size;
            let mut file = vec![0; aci0_offset + aci0_size];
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
            put(&mut file, 0x74, aci0_size as u32);
            put(&mut file, 0x78, META_SIZE as u32);
            put(&mut file, 0x7c, acid_size as u32);
            file[META_SIZE + keys..META_SIZE + keys + 4].copy_from_slice(b"ACID");
            file[aci0_offset..aci0_offset + 4].copy_from_slice(b"ACI0");
            file[aci0_offset + 0x10..aci0_offset + 0x18]
                .copy_from_slice(&self.program_id.to_le_bytes());
            let capabilities = aci0_offset + ACI0_KERNEL_CAPABILITIES;
            put(&mut file, capabilities, ACI0_SIZE as u32);
            put(&mut file, capabilities + 4, capabilities_size as u32);
            if let Some(value) = self.thread_info {
                put(&mut file, aci0_offset + ACI0_SIZE, value);
            }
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
                core_mask: 0x3f,
                priority_mask: !0xf,
            }
        );
    }

    #[test]
    fn thread_info_gives_the_core_and_priority_masks() {
        // The npdmtool kernel_flags of tests/homebrew/read_romfs/npdm.json:
        // cores 0 to 5, priorities 28 to 59.
        let value = 5 << 24 | 28 << 10 | 59 << 4 | THREAD_INFO_ID;
        let settings = Settings {
            thread_info: Some(value),
            ..Settings::default()
        };
        let npdm = Npdm::parse(&settings.bytes()).unwrap();
        assert_eq!(npdm.core_mask, 0x3f);
        assert_eq!(npdm.priority_mask, 0x0fff_ffff_f000_0000);
        // Cores 1 to 2 and priority 0x3f alone.
        let settings = Settings {
            thread_info: Some(2 << 24 | 1 << 16 | 0x3f << 10 | 0x3f << 4 | THREAD_INFO_ID),
            ..Settings::default()
        };
        let npdm = Npdm::parse(&settings.bytes()).unwrap();
        assert_eq!([npdm.core_mask, npdm.priority_mask], [0b110, 1 << 63]);
    }

    #[test]
    fn aci0_must_have_one_valid_thread_info() {
        let without = Settings {
            thread_info: None,
            ..Settings::default()
        };
        assert_eq!(
            Npdm::parse(&without.bytes()),
            Err(NpdmError::ThreadInfoCount(0))
        );
        // A second ThreadInfo after the first.
        let mut bytes = Settings::default().bytes();
        let aci0 = META_SIZE + 0x240;
        bytes[aci0 + 0x34..aci0 + 0x38].copy_from_slice(&8_u32.to_le_bytes());
        bytes[0x74..0x78].copy_from_slice(&0x48_u32.to_le_bytes());
        bytes.extend(ALL_CORES_AND_PRIORITIES.to_le_bytes());
        assert_eq!(Npdm::parse(&bytes), Err(NpdmError::ThreadInfoCount(2)));
        // Core 3 to core 2, priority 0x20 to 0x10, the kernel priority 3,
        // and core 6.
        for value in [
            2 << 24 | 3 << 16 | 4 << 10 | 0x3f << 4,
            0x20 << 10 | 0x10 << 4,
            3 << 10 | 0x3f << 4,
            6 << 24 | 4 << 10 | 0x3f << 4,
        ] {
            let settings = Settings {
                thread_info: Some(value | THREAD_INFO_ID),
                ..Settings::default()
            };
            assert_eq!(
                Npdm::parse(&settings.bytes()),
                Err(NpdmError::BadThreadInfo(value | THREAD_INFO_ID))
            );
        }
        // Capabilities past the end of ACI0.
        let mut bytes = Settings::default().bytes();
        bytes[aci0 + 0x34..aci0 + 0x38].copy_from_slice(&8_u32.to_le_bytes());
        assert_eq!(
            Npdm::parse(&bytes),
            Err(NpdmError::CapabilitiesOutOfAci0 {
                offset: 0x40,
                size: 8,
                aci0_size: 0x44,
            })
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
                size: 0x44,
                len: 0x303,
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
                len: 0x304,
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
                len: 0x304,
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
