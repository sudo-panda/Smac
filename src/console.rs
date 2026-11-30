// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The console that a program is made for.

/// The console that a program is made for. The NPDM of a program tells
/// them apart (`crate::npdm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    Switch1,
    Switch2,
}
