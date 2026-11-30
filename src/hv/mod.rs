// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Safe wrappers for Apple Hypervisor.framework on Apple silicon.

mod error;
mod sys;
mod vm;

pub use error::Error;
pub use vm::Vm;
