// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Safe wrappers for Apple Hypervisor.framework on Apple silicon.

mod error;
mod host_call;
mod memory;
mod sys;
mod vcpu;
mod vm;

pub use error::Error;
pub use host_call::{Control, HostCallHandler, run_until_stop};
pub use memory::{GuestMemory, PAGE_SIZE, Permissions};
pub use vcpu::{Canceler, Exit, Reg, SysReg, Vcpu};
pub use vm::Vm;
