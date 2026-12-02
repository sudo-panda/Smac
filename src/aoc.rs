// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The add-on content service of applications, "aoc:u"
//! (IAddOnContentManager on the Switchbrew NS_services page).

use crate::service::{Command, Service};

/// aoc:u (IAddOnContentManager).
#[derive(Default)]
pub struct AddOnContentManager;

impl Service for AddOnContentManager {
    const NAME: &'static str = "aoc:u";
    const COMMANDS: &'static [Command<Self>] = &[];
}
