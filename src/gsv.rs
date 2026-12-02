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
pub struct GraphicsSupervisor {
    /// True after command 11.
    client_handle_registered: bool,
}

impl GraphicsSupervisor {
    /// Commands 4 and 101: Lichii gives success and no output (nx2_gsv.h,
    /// INx2GraphicsSystemSession::Stub), and calls 4 Boot as a guess. The
    /// program calls 4 first, after svcGetInfo RemoteMemoryUsage and
    /// RemoteMemoryUsagePeak.
    fn no_output(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("GraphicsSupervisor {}", request.command);
        undocumented(context, &call, Vec::new())
    }

    /// Command 126 (GetSessionFlag in Lichii): Lichii gives a u32 of 0,
    /// "one bit of the session's state (meaning unknown); clear"
    /// (nx2_gsv.h).
    fn command_126(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "GraphicsSupervisor 126", vec![0; 4])
    }

    /// Command 11 (RegisterClientHandle in Lichii): a handle of the client
    /// in the request. Lichii gives success and no output once (nx2_gsv.h).
    /// It gives its generic ResultUnknown for a second call, which is no
    /// Horizon Result code, so a second call is an error that says so.
    fn command_11(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        if std::mem::replace(&mut self.client_handle_registered, true) {
            return Err(Error::Unsupported(
                "GraphicsSupervisor 11 (RegisterClientHandle) a second time".to_string(),
            ));
        }
        undocumented(context, "GraphicsSupervisor 11", Vec::new())
    }
}

impl Service for GraphicsSupervisor {
    const NAME: &'static str = "GraphicsSupervisor";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 4,
            name: "Boot (Lichii's guess)",
            handler: GraphicsSupervisor::no_output,
        },
        Command {
            id: 11,
            name: "RegisterClientHandle (Lichii's name)",
            handler: GraphicsSupervisor::command_11,
        },
        Command {
            id: 101,
            name: "Unknown101",
            handler: GraphicsSupervisor::no_output,
        },
        Command {
            id: 126,
            name: "GetSessionFlag (Lichii's name)",
            handler: GraphicsSupervisor::command_126,
        },
    ];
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
    fn commands_4_and_101_succeed_with_a_warning() {
        let mut context = TestContext::default();
        for command in [4, 101] {
            let mut supervisor = GraphicsSupervisor::default();
            let reply = Session::invoke(&mut supervisor, &mut context, &tipc(command)).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
        assert_eq!(context.warnings.len(), 2);
        assert!(context.warnings[1].starts_with("GraphicsSupervisor 101 "));
    }

    #[test]
    fn the_session_flag_is_clear() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(126)).unwrap();
        assert_eq!(reply.data, [0; 4]);
        assert_eq!(context.warnings.len(), 1);
    }

    #[test]
    fn the_client_handle_registers_once() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(11)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let error = Session::invoke(&mut supervisor, &mut context, &tipc(11)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 11 (RegisterClientHandle) a second time"
        );
    }
}
