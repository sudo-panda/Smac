// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;

use super::{Exit, sys};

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
    /// The guest caused an exception that is not a host call.
    Exception { class: u8, syndrome: u64, pc: u64 },
    /// The vCPU stopped for a reason other than an exception.
    UnexpectedExit { exit: Exit, pc: u64 },
    /// A host call handler does not know the HVC immediate.
    UnimplementedHostCall { immediate: u16 },
}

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
            } => write!(
                f,
                "unexpected exception: EC {class:#04x}, syndrome {syndrome:#x}, PC {pc:#x}"
            ),
            Error::UnexpectedExit { exit, pc } => {
                write!(f, "unexpected vCPU exit {exit:?} at PC {pc:#x}")
            }
            Error::UnimplementedHostCall { immediate } => {
                write!(f, "unimplemented host call hvc #{immediate:#x}")
            }
        }
    }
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
            pc: 0x8000_0000,
        };
        assert_eq!(
            exception.to_string(),
            "unexpected exception: EC 0x20, syndrome 0x82000006, PC 0x80000000"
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
    }

    #[test]
    fn success_is_not_an_error() {
        assert_eq!(check("hv_vm_create", sys::HV_SUCCESS), Ok(()));
    }
}
