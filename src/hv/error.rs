// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;

use super::{Exit, sys};
use crate::mmu::MapError;
use crate::syndrome::Syndrome;
use crate::vectors;

/// An error from the Hypervisor.framework wrappers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A Hypervisor.framework call returned an error code.
    Hv {
        call: &'static str,
        code: sys::hv_return_t,
    },
    /// The process already has a VM. Hypervisor.framework allows one VM for
    /// each process.
    VmExists,
    /// A guest memory mapping needs an IPA and a size that are multiples of
    /// the page size, a size that is not zero, and an end below 2^64.
    BadMapping { ipa: u64, size: usize },
    /// A guest memory access is outside the mapping.
    OutOfRange { ipa: u64, len: usize },
    /// The guest caused an exception that is not a host call. For an abort,
    /// the addresses are the faulting virtual address and IPA.
    Exception {
        class: u8,
        syndrome: u64,
        pc: u64,
        virtual_address: u64,
        physical_address: u64,
    },
    /// The guest took an exception at EL1, and the vector table entry
    /// `entry` (see `crate::vectors`) made a host call. The syndrome, the
    /// address and PC come from ESR_EL1, FAR_EL1 and ELR_EL1. `places`
    /// names PC and the calls of the thread, if the handler knows them
    /// (`HostCallHandler::exception_places`).
    GuestException {
        entry: u16,
        syndrome: u64,
        address: u64,
        pc: u64,
        places: Vec<String>,
    },
    /// The vCPU stopped for a reason other than an exception.
    UnexpectedExit { exit: Exit, pc: u64 },
    /// A host call handler does not know the HVC immediate.
    UnimplementedHostCall { immediate: u16 },
    /// The handler does not implement this SVC.
    UnimplementedSvc { number: u16 },
    /// EL0 cannot read `len` bytes at the guest virtual address `va`.
    InvalidUserAddress { va: u64, len: u64 },
    /// EL0 cannot write `len` bytes at the guest virtual address `va`.
    InvalidUserWrite { va: u64, len: u64 },
    /// A call that Smac does not support, with the reason.
    Unsupported(String),
    /// A part of a call that Smac does not implement yet, for example an
    /// info type of svcGetInfo.
    Unimplemented(String),
    /// A service does not implement this command.
    UnimplementedCommand { service: &'static str, command: u32 },
    /// The run took longer than its time limit.
    TimeLimit(std::time::Duration),
    /// A host thread of the run panicked, with this message. The run ends.
    Panicked(String),
    /// The host could not start the thread of a core, for this reason.
    HostThread { core: usize, reason: String },
    /// The stage 1 page tables cannot map process memory.
    Map(MapError),
    /// The program returned to the loader with a Result code that is not
    /// success.
    ProgramFailed { result: u32 },
    /// The program stopped itself with svcBreak, with its BreakReason, the
    /// first bytes of its data, and the places of the call: the svc, then
    /// the calls of the frame chain (`Kernel::stop_site`).
    Break {
        reason: u32,
        data: Vec<u8>,
        places: Vec<String>,
    },
}

/// The names of the BreakReason values of svcBreak (libnx
/// nx/include/switch/kernel/svc.h, BreakReason).
const BREAK_REASONS: [&str; 8] = [
    "Panic",
    "Assert",
    "User",
    "PreLoadDll",
    "PostLoadDll",
    "PreUnloadDll",
    "PostUnloadDll",
    "CppException",
];

/// Converts the return code of a Hypervisor.framework call.
pub(super) fn check(call: &'static str, code: sys::hv_return_t) -> Result<(), Error> {
    if code == sys::HV_SUCCESS {
        Ok(())
    } else {
        Err(Error::Hv { call, code })
    }
}

fn code_name(code: sys::hv_return_t) -> &'static str {
    match code {
        sys::HV_ERROR => "HV_ERROR",
        sys::HV_BUSY => "HV_BUSY",
        sys::HV_BAD_ARGUMENT => "HV_BAD_ARGUMENT",
        sys::HV_ILLEGAL_GUEST_STATE => "HV_ILLEGAL_GUEST_STATE",
        sys::HV_NO_RESOURCES => "HV_NO_RESOURCES",
        sys::HV_NO_DEVICE => "HV_NO_DEVICE",
        sys::HV_DENIED => "HV_DENIED",
        sys::HV_EXISTS => "HV_EXISTS",
        sys::HV_UNSUPPORTED => "HV_UNSUPPORTED",
        _ => "unknown error",
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Hv { call, code } => {
                write!(
                    f,
                    "{call} failed: {} ({:#010x})",
                    code_name(*code),
                    *code as u32
                )?;
                match *code {
                    sys::HV_DENIED => write!(
                        f,
                        ". The binary does not have the com.apple.security.hypervisor \
                         entitlement. cargo run and cargo test sign it with this entitlement"
                    ),
                    sys::HV_UNSUPPORTED => write!(
                        f,
                        ". This Mac has no Hypervisor.framework support, for example \
                         because it is a VM without nested virtualization"
                    ),
                    _ => Ok(()),
                }
            }
            Error::VmExists => write!(f, "this process already has a VM"),
            Error::BadMapping { ipa, size } => write!(
                f,
                "cannot map guest memory at IPA {ipa:#x} with size {size:#x}: the IPA and \
                 the size must be multiples of 16 KiB, the size must not be zero, and the \
                 end must be below 2^64"
            ),
            Error::OutOfRange { ipa, len } => write!(
                f,
                "guest memory access at IPA {ipa:#x} with length {len:#x} is outside the mapping"
            ),
            Error::Exception {
                class,
                syndrome,
                pc,
                virtual_address,
                physical_address,
            } => {
                write!(
                    f,
                    "unexpected exception: EC {class:#04x}, syndrome {syndrome:#x}, PC {pc:#x}"
                )?;
                // An abort that exits to the host is a stage 2 abort. A
                // stage 1 fault goes to the guest's EL1.
                let syndrome = Syndrome(*syndrome);
                write_abort(f, "stage 2 ", syndrome, *virtual_address)?;
                if syndrome.is_abort() {
                    if syndrome.is_stage_1_walk() {
                        write!(
                            f,
                            " on a stage 1 table walk, table IPA {physical_address:#x}"
                        )?;
                    } else {
                        write!(f, ", IPA {physical_address:#x}")?;
                    }
                }
                Ok(())
            }
            Error::GuestException {
                entry,
                syndrome,
                address,
                pc,
                places,
            } => {
                let offset = u64::from(*entry) * vectors::ENTRY_SIZE;
                write!(
                    f,
                    "guest {} (vector offset {offset:#05x}): EC {:#04x}, syndrome {syndrome:#x}, \
                     PC {pc:#x}",
                    vectors::describe(*entry),
                    Syndrome(*syndrome).exception_class()
                )?;
                // A stage 1 fault: the guest took it at EL1.
                write_abort(f, "", Syndrome(*syndrome), *address)?;
                if !places.is_empty() {
                    write!(f, "; at {}", places.join(" <- "))?;
                }
                Ok(())
            }
            Error::UnexpectedExit { exit, pc } => {
                write!(f, "unexpected vCPU exit {exit:?} at PC {pc:#x}")
            }
            Error::UnimplementedHostCall { immediate } => {
                write!(f, "unimplemented host call hvc #{immediate:#x}")
            }
            Error::UnimplementedSvc { number } => write!(f, "unimplemented SVC {number:#04x}"),
            Error::InvalidUserAddress { va, len } => {
                write!(f, "EL0 cannot read {len:#x} bytes at VA {va:#x}")
            }
            Error::InvalidUserWrite { va, len } => {
                write!(f, "EL0 cannot write {len:#x} bytes at VA {va:#x}")
            }
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::Unimplemented(what) => write!(f, "unimplemented {what}"),
            Error::UnimplementedCommand { service, command } => {
                write!(f, "unimplemented {service} command {command}")
            }
            Error::TimeLimit(limit) => write!(f, "the run took longer than {limit:?}"),
            Error::Break {
                reason,
                data,
                places,
            } => {
                let name = BREAK_REASONS
                    .get(*reason as usize)
                    .map_or_else(|| format!("reason {reason:#x}"), |name| name.to_string());
                write!(f, "the program stopped with svcBreak ({name})")?;
                // Four bytes are a Result code, as Eden reads them
                // (svc_exception.cpp, Break).
                match data.as_slice() {
                    [] => {}
                    &[a, b, c, d] => write!(f, ": Result {:#x}", u32::from_le_bytes([a, b, c, d]))?,
                    bytes => write!(f, ": data {bytes:02x?}")?,
                }
                if !places.is_empty() {
                    write!(f, "; at {}", places.join(" <- "))?;
                }
                Ok(())
            }
            Error::Panicked(message) => {
                write!(f, "a host thread of the run panicked: {message}")
            }
            Error::HostThread { core, reason } => {
                write!(
                    f,
                    "the host could not start the thread of core {core}: {reason}"
                )
            }
            Error::Map(error) => write!(f, "cannot map process memory: {error}"),
            // Module bits [8:0] and description bits [21:9]: R_MODULE and
            // R_DESCRIPTION in libnx nx/include/switch/result.h.
            Error::ProgramFailed { result } => write!(
                f,
                "the program returned to the loader with result {result:#x} (module {}, \
                 description {})",
                result & 0x1ff,
                (result >> 9) & 0x1fff
            ),
        }
    }
}

/// Writes the fault status, the access and the address of an abort.
/// `stage` comes before the fault status, for example "stage 2 ".
fn write_abort(
    f: &mut fmt::Formatter<'_>,
    stage: &str,
    syndrome: Syndrome,
    address: u64,
) -> fmt::Result {
    if let Some(status) = syndrome.fault_status() {
        let access = if syndrome.is_write() { ", write" } else { "" };
        write!(f, ": {stage}{status}{access}")?;
        if syndrome.address_is_valid() {
            write!(f, " at address {address:#x}")?;
        }
    }
    Ok(())
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_names_the_call_and_the_code() {
        let error = check("hv_vm_create", sys::HV_BUSY).unwrap_err();
        assert_eq!(
            error.to_string(),
            "hv_vm_create failed: HV_BUSY (0xfae94002)"
        );
    }

    #[test]
    fn message_explains_denied_and_unsupported() {
        let denied = check("hv_vm_create", sys::HV_DENIED).unwrap_err();
        assert!(denied.to_string().contains("HV_DENIED (0xfae94007)"));
        assert!(
            denied
                .to_string()
                .contains("com.apple.security.hypervisor entitlement")
        );
        let unsupported = check("hv_vm_create", sys::HV_UNSUPPORTED).unwrap_err();
        assert!(unsupported.to_string().contains("nested virtualization"));
    }

    #[test]
    fn message_shows_an_unknown_code() {
        let error = check("hv_vm_destroy", 0x1234).unwrap_err();
        assert_eq!(
            error.to_string(),
            "hv_vm_destroy failed: unknown error (0x00001234)"
        );
    }

    #[test]
    fn message_for_a_second_vm() {
        assert_eq!(Error::VmExists.to_string(), "this process already has a VM");
    }

    #[test]
    fn messages_for_guest_memory() {
        let mapping = Error::BadMapping {
            ipa: 0x4000_1000,
            size: 0x4000,
        };
        assert_eq!(
            mapping.to_string(),
            "cannot map guest memory at IPA 0x40001000 with size 0x4000: the IPA and the size \
             must be multiples of 16 KiB, the size must not be zero, and the end must be below 2^64"
        );
        let range = Error::OutOfRange {
            ipa: 0x4000_3fff,
            len: 2,
        };
        assert_eq!(
            range.to_string(),
            "guest memory access at IPA 0x40003fff with length 0x2 is outside the mapping"
        );
    }

    #[test]
    fn messages_for_guest_errors() {
        let exception = Error::Exception {
            class: 0x20,
            syndrome: 0x8200_0006,
            pc: 0x1000_0000,
            virtual_address: 0x1000_0000,
            physical_address: 0x8000_0000,
        };
        assert_eq!(
            exception.to_string(),
            "unexpected exception: EC 0x20, syndrome 0x82000006, PC 0x10000000: stage 2 \
             translation fault, level 2 at address 0x10000000, IPA 0x80000000"
        );
        let store = Error::Exception {
            class: 0x24,
            syndrome: 0x93c2_8046,
            pc: 0x4000_0004,
            virtual_address: 0x4800_1010,
            physical_address: 0x4900_0010,
        };
        assert_eq!(
            store.to_string(),
            "unexpected exception: EC 0x24, syndrome 0x93c28046, PC 0x40000004: stage 2 \
             translation fault, level 2, write at address 0x48001010, IPA 0x49000010"
        );
        let walk = Error::Exception {
            class: 0x24,
            syndrome: 0x9200_0087,
            pc: 0x4000_0000,
            virtual_address: 0x8000_0000,
            physical_address: 0x4003_4000,
        };
        assert_eq!(
            walk.to_string(),
            "unexpected exception: EC 0x24, syndrome 0x92000087, PC 0x40000000: stage 2 \
             translation fault, level 3 at address 0x80000000 on a stage 1 table walk, table \
             IPA 0x40034000"
        );
        let breakpoint = Error::Exception {
            class: 0x3c,
            syndrome: 0xf200_0000,
            pc: 0x4000_0000,
            virtual_address: 0,
            physical_address: 0,
        };
        assert_eq!(
            breakpoint.to_string(),
            "unexpected exception: EC 0x3c, syndrome 0xf2000000, PC 0x40000000"
        );
        let exit = Error::UnexpectedExit {
            exit: Exit::VtimerActivated,
            pc: 0x4000_0010,
        };
        assert_eq!(
            exit.to_string(),
            "unexpected vCPU exit VtimerActivated at PC 0x40000010"
        );
        let call = Error::UnimplementedHostCall { immediate: 5 };
        assert_eq!(call.to_string(), "unimplemented host call hvc #0x5");
        let svc = Error::UnimplementedSvc { number: 0x29 };
        assert_eq!(svc.to_string(), "unimplemented SVC 0x29");
        let small = Error::UnimplementedSvc { number: 7 };
        assert_eq!(small.to_string(), "unimplemented SVC 0x07");
        let address = Error::InvalidUserAddress {
            va: 0x4002_0000,
            len: 4,
        };
        assert_eq!(
            address.to_string(),
            "EL0 cannot read 0x4 bytes at VA 0x40020000"
        );
    }

    #[test]
    fn messages_for_guest_exceptions() {
        let load = Error::GuestException {
            entry: 4,
            syndrome: 0x9600_0007,
            address: 0x4000_3008,
            pc: 0x4000_0008,
            places: Vec::new(),
        };
        assert_eq!(
            load.to_string(),
            "guest synchronous exception at the current EL with SP_ELx (vector offset 0x200): \
             EC 0x25, syndrome 0x96000007, PC 0x40000008: translation fault, level 3 at \
             address 0x40003008"
        );
        // A synchronous external abort with FnV set: FAR_EL1 is not valid,
        // so the message has no address.
        let external = Error::GuestException {
            entry: 4,
            syndrome: 0x9600_0410,
            address: 0x1234,
            pc: 0x4000_0004,
            places: Vec::new(),
        };
        assert_eq!(
            external.to_string(),
            "guest synchronous exception at the current EL with SP_ELx (vector offset 0x200): \
             EC 0x25, syndrome 0x96000410, PC 0x40000004: fault status 0x10"
        );
        let breakpoint = Error::GuestException {
            entry: 4,
            syndrome: 0xf200_0003,
            address: 0,
            pc: 0x4000_0000,
            places: vec!["main+0x10".to_string(), "main+0x4".to_string()],
        };
        assert_eq!(
            breakpoint.to_string(),
            "guest synchronous exception at the current EL with SP_ELx (vector offset 0x200): \
             EC 0x3c, syndrome 0xf2000003, PC 0x40000000; at main+0x10 <- main+0x4"
        );
    }

    #[test]
    fn success_is_not_an_error() {
        assert_eq!(check("hv_vm_create", sys::HV_SUCCESS), Ok(()));
    }
}
