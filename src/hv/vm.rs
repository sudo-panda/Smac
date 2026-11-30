// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::error::check;
use super::{Error, sys};

/// True while the process has a VM.
static VM_EXISTS: AtomicBool = AtomicBool::new(false);

/// The VM of this process. Hypervisor.framework allows one VM for each
/// process. Drop destroys the VM.
#[derive(Debug)]
pub struct Vm {
    _private: (),
}

impl Vm {
    /// Creates the VM of this process, with the default configuration.
    pub fn new() -> Result<Vm, Error> {
        if VM_EXISTS.swap(true, Ordering::AcqRel) {
            return Err(Error::VmExists);
        }
        // SAFETY: NULL selects the default configuration (hv_vm.h). No other
        // VM exists in this process, because VM_EXISTS was false.
        let code = unsafe { sys::hv_vm_create(ptr::null_mut()) };
        if let Err(error) = check("hv_vm_create", code) {
            VM_EXISTS.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(Vm { _private: () })
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // SAFETY: hv_vm_destroy takes no pointers. It requires that all vCPUs
        // are destroyed (hv_vm.h). Each Vcpu borrows the Vm, so a normal drop
        // destroys them first. If safe code leaks a Vcpu (mem::forget), the
        // vCPU still exists: then hv_vm_destroy returns HV_BUSY and the VM
        // stays.
        let code = unsafe { sys::hv_vm_destroy() };
        match check("hv_vm_destroy", code) {
            Ok(()) => VM_EXISTS.store(false, Ordering::Release),
            // The VM still exists, so VM_EXISTS stays true and a later
            // Vm::new gives a clear error.
            Err(error) => eprintln!("smac: {error}"),
        }
    }
}
