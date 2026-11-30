// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the Hypervisor.framework wrappers. Each test needs a VM, so the
//! tests are in the module `needs_vm`.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod needs_vm {
    use std::sync::{Mutex, MutexGuard};

    use smac::hv::{Error, Vm};

    /// Hypervisor.framework allows one VM for each process, and the tests in
    /// this file run in one process. A test holds this lock while it has a VM.
    static ONE_VM: Mutex<()> = Mutex::new(());

    fn one_vm() -> MutexGuard<'static, ()> {
        ONE_VM
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn creates_and_destroys_vm() {
        let _lock = one_vm();
        let vm = Vm::new().unwrap();
        drop(vm);
        // The second VM can exist only if the first one was destroyed.
        let vm = Vm::new().unwrap();
        drop(vm);
    }

    #[test]
    fn second_vm_is_an_error() {
        let _lock = one_vm();
        let _vm = Vm::new().unwrap();
        assert_eq!(Vm::new().unwrap_err(), Error::VmExists);
    }
}
