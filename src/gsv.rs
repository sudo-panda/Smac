// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The graphics supervisor of the Switch 2 ("gsv"): a TIPC session that
//! ISelfController GetGraphicsSupervisor (2000, [S2] on the Switchbrew
//! Applet_Manager_services page) gives an application. Its commands have
//! no public documentation; Lichii describes them (NX2_NOTES.md and
//! src/core/hle/service/nx2_gsv.h).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::service::{Command, Context, Service, undocumented};

/// The GraphicsSupervisor session of the application.
#[derive(Default)]
pub struct GraphicsSupervisor;

impl GraphicsSupervisor {
    /// Command 4: Lichii gives success and no output, and calls it Boot as
    /// a guess (nx2_gsv.h, INx2GraphicsSystemSession). The program calls it
    /// first, after svcGetInfo RemoteMemoryUsage and RemoteMemoryUsagePeak.
    fn command_4(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "GraphicsSupervisor 4", Vec::new())
    }
}

impl Service for GraphicsSupervisor {
    const NAME: &'static str = "GraphicsSupervisor";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 4,
        name: "Boot (Lichii's guess)",
        handler: GraphicsSupervisor::command_4,
    }];
    const TIPC: bool = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::RESULT_SUCCESS;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    fn tipc(command: u32) -> Request {
        Request {
            message_type: 16 + command as u16,
            command,
            ..Request::default()
        }
    }

    #[test]
    fn command_4_succeeds_with_a_warning() {
        let mut context = TestContext::default();
        let reply = Session::invoke(&mut GraphicsSupervisor, &mut context, &tipc(4)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 1);
    }
}
