// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The graphics supervisor of the Switch 2 ("gsv"): a TIPC session that
//! ISelfController GetGraphicsSupervisor (2000, [S2] on the Switchbrew
//! Applet_Manager_services page) gives an application. Its commands have
//! no public documentation; Lichii describes them (NX2_NOTES.md and
//! src/core/hle/service/nx2_gsv.h).

use crate::service::{Command, Service};

/// The GraphicsSupervisor session of the application.
#[derive(Default)]
pub struct GraphicsSupervisor;

impl Service for GraphicsSupervisor {
    const NAME: &'static str = "GraphicsSupervisor";
    const COMMANDS: &'static [Command<Self>] = &[];
    const TIPC: bool = true;
}
