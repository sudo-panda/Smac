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
use crate::nvdrv::{self, Nvmap};
use crate::service::{Command, Context, Service, undocumented};

/// The parts of the kernel that the graphics sessions share: the nvmap
/// objects of nvdrv.
#[derive(Clone, Default)]
pub struct Graphics {
    pub nvmap: Nvmap,
}

/// The GraphicsSupervisor session of the application.
#[derive(Default)]
pub struct GraphicsSupervisor {
    graphics: Graphics,
    /// True after command 11.
    client_handle_registered: bool,
}

impl GraphicsSupervisor {
    pub fn new(graphics: Graphics) -> GraphicsSupervisor {
        GraphicsSupervisor {
            graphics,
            client_handle_registered: false,
        }
    }

    /// Command 202 (OpenSyncptSession in Lichii): a copy handle to a new
    /// TIPC session of the sync points of the GPU (nx2_gsv.h and
    /// NX2_NOTES.md, row 19).
    fn command_202(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.warn(
            "GraphicsSupervisor 202 has no public documentation of its arguments and output; \
             Smac gives a sync point session, as Lichii does"
                .to_string(),
        );
        let handle = context.open_session(Box::new(SyncptSession))?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }

    /// Command 1402 (OpenNvsrvSession in Lichii): a copy handle to a new
    /// session of nvsrv, the NVIDIA driver server, which takes the
    /// commands of nvdrv (INvDrvServices). Lichii serves it with its nvdrv,
    /// ready for the process with no Initialize command (nx2_gsv.h and
    /// NX2_NOTES.md, row 23). Smac gives an nvdrv session that shares the
    /// nvmap objects of nvdrv; its Open needs no Initialize.
    fn command_1402(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.warn(
            "GraphicsSupervisor 1402 has no public documentation of its arguments and output; \
             Smac gives an nvdrv session, as Lichii does"
                .to_string(),
        );
        let handle = context.open_session(Box::new(nvdrv::session(&self.graphics.nvmap)))?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }

    /// Commands 4 and 101: Lichii gives success and no output (nx2_gsv.h,
    /// INx2GraphicsSystemSession::Stub), and calls 4 Boot as a guess. The
    /// program calls 4 first, after svcGetInfo RemoteMemoryUsage and
    /// RemoteMemoryUsagePeak.
    fn no_output(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("GraphicsSupervisor {}", request.command);
        undocumented(context, &call, Vec::new())
    }

    /// The permission checks (201, 301, 401 to 403, 1101, 1102 and 1501 to
    /// 1503): Lichii says that each tests one bit of the permissions of the
    /// session and fails when the bit is clear, and that programs ask only
    /// for what they have. Lichii grants all of them: success and no output
    /// (nx2_gsv.h, CheckPermission).
    fn check_permission(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = format!("GraphicsSupervisor permission check {}", request.command);
        undocumented(context, &call, Vec::new())
    }

    /// Command 115 (QueryGrantedFeatures in Lichii): takes a u64 of feature
    /// bits and gives the bits that the session grants. Lichii grants all
    /// of them, so it gives the input back (nx2_gsv.h).
    fn command_115(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let features = request.bytes::<8>(0).ok_or_else(|| {
            Error::Unsupported(format!(
                "GraphicsSupervisor 115 with {} bytes of input, not 8",
                request.data.len()
            ))
        })?;
        undocumented(context, "GraphicsSupervisor 115", features.to_vec())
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
            id: 202,
            name: "OpenSyncptSession (Lichii's name)",
            handler: GraphicsSupervisor::command_202,
        },
        Command {
            id: 1402,
            name: "OpenNvsrvSession (Lichii's name)",
            handler: GraphicsSupervisor::command_1402,
        },
        Command {
            id: 115,
            name: "QueryGrantedFeatures (Lichii's name)",
            handler: GraphicsSupervisor::command_115,
        },
        Command {
            id: 126,
            name: "GetSessionFlag (Lichii's name)",
            handler: GraphicsSupervisor::command_126,
        },
        Command {
            id: 201,
            name: "CheckPermission201 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 301,
            name: "CheckPermission301 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 401,
            name: "CheckPermission401 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 402,
            name: "CheckPermission402 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 403,
            name: "CheckPermission403 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1101,
            name: "CheckPermission1101 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1102,
            name: "CheckPermission1102 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1501,
            name: "CheckPermission1501 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1502,
            name: "CheckPermission1502 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1503,
            name: "CheckPermission1503 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
    ];
    const TIPC: bool = true;
}

/// The handshake of the TIPC sessions of the Switch 2 graphics (command 0):
/// a u64 token, which the reply gives back. Lichii says that newer SDKs
/// send it first and stop unless the reply has the token (nx2_gsv.h,
/// TipcHandshake; NX2_NOTES.md, row 43).
fn handshake(context: &mut dyn Context, request: &Request, session: &str) -> Result<Reply, Error> {
    let token = request.bytes::<8>(0).ok_or_else(|| {
        Error::Unsupported(format!(
            "{session} handshake with {} bytes of input, not 8",
            request.data.len()
        ))
    })?;
    undocumented(context, &format!("{session} 0 (handshake)"), token.to_vec())
}

/// The TIPC session of the sync points of the GPU, from GraphicsSupervisor
/// 202. Its commands have no public documentation; Lichii describes them
/// (nx2_gsv.h, INx2SyncptSession).
pub struct SyncptSession;

/// The number of sync points that Lichii gives (GetCount, "returning 32").
const SYNCPT_COUNT: u32 = 32;

impl SyncptSession {
    fn handshake(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        handshake(context, request, "SyncptSession")
    }

    /// Command 1 (GetCount in Lichii, a guess): a u32 count. NX2_NOTES.md
    /// (row 19) says the SDK needs it below 0x400; Lichii gives 32.
    fn get_count(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(
            context,
            "SyncptSession 1",
            SYNCPT_COUNT.to_le_bytes().to_vec(),
        )
    }
}

impl Service for SyncptSession {
    const NAME: &'static str = "SyncptSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Handshake (Lichii's name)",
            handler: SyncptSession::handshake,
        },
        Command {
            id: 1,
            name: "GetCount (Lichii's guess)",
            handler: SyncptSession::get_count,
        },
    ];
    const TIPC: bool = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::RESULT_SUCCESS;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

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

    /// Every permission check succeeds, and the granted features are the
    /// requested ones.
    #[test]
    fn permissions_and_features_are_granted() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        for command in [201, 301, 401, 402, 403, 1101, 1102, 1501, 1502, 1503] {
            let reply = Session::invoke(&mut supervisor, &mut context, &tipc(command)).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
        let features = Request {
            data: 0x1234_5678_9abc_u64.to_le_bytes().to_vec(),
            ..tipc(115)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &features).unwrap();
        assert_eq!(reply.data, 0x1234_5678_9abc_u64.to_le_bytes());
        assert_eq!(context.warnings.len(), 11);
    }

    #[test]
    fn command_1402_gives_an_nvdrv_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(1402)).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        assert_eq!(context.objects[0].service_name(), "nvdrv");
        assert_eq!(context.warnings.len(), 1);
    }

    #[test]
    fn command_202_gives_a_sync_point_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(202)).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        let mut syncpt = context.objects.pop().unwrap();
        assert_eq!(syncpt.service_name(), "SyncptSession");
        let token = Request {
            data: 0x1122_3344_5566_7788_u64.to_le_bytes().to_vec(),
            ..tipc(0)
        };
        let reply = syncpt.invoke(&mut context, &token).unwrap();
        assert_eq!(reply.data, 0x1122_3344_5566_7788_u64.to_le_bytes());
        let reply = syncpt.invoke(&mut context, &tipc(1)).unwrap();
        assert_eq!(reply.data, 32_u32.to_le_bytes());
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
