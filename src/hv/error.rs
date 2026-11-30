// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;

use super::sys;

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
    fn success_is_not_an_error() {
        assert_eq!(check("hv_vm_create", sys::HV_SUCCESS), Ok(()));
    }
}
