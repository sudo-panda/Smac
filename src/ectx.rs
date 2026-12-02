// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The error context service of applications, "ectx:aw"
//! (IWriterForApplication on the Switchbrew Error_Context_services page).

use crate::service::{Command, Service};

/// ectx:aw (IWriterForApplication).
#[derive(Default)]
pub struct WriterForApplication;

impl Service for WriterForApplication {
    const NAME: &'static str = "ectx:aw";
    const COMMANDS: &'static [Command<Self>] = &[];
}
