// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The BSD socket services, "bsd:s" and "bsd:u" (IClient on the Switchbrew
//! Sockets_services page). Eden gives both the same commands, and so does
//! Smac.
//!
//! Smac gives the guest no network (nifm.rs). The services take a client
//! and start its monitoring, as Eden does (src/core/hle/service/sockets/
//! bsd.cpp, RegisterClient and StartMonitoring, which do nothing more).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service, undocumented};

/// The names of the services: `Client<N>` is `NAMES[N]`.
pub const NAMES: [&str; 2] = ["bsd:s", "bsd:u"];

/// One of the services of `NAMES` (IClient).
#[derive(Default)]
pub struct Client<const N: usize>;

impl<const N: usize> Client<N> {
    /// RegisterClient (0): takes the LibraryConfigData, a u64 reserved
    /// PID, the u64 size of the transfer memory, a copy handle to the
    /// transfer memory and the PID (Switchbrew Sockets_services; libnx
    /// bsd.c, _bsdRegisterClient). Gives an s32 errno: 0, as Eden does.
    /// The services of Smac use no transfer memory.
    fn register_client(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: 0i32.to_le_bytes().to_vec(),
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }

    /// StartMonitoring (1): takes a u64 PID and the PID (libnx bsd.c,
    /// _bsdStartMonitoring). Success without output, as Eden gives.
    fn start_monitoring(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Command 36 ([18.0.0+]): Switchbrew gives no name and no arguments.
    /// Lichii and Eglantine call it RegisterClientSwitch2: 16 bytes of input
    /// and the PID, and an s32 errno of 0, as RegisterClient gives
    /// (sockets/bsd.cpp).
    fn unknown_36(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "bsd 36", 0i32.to_le_bytes().to_vec())
    }
}

impl<const N: usize> Service for Client<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "RegisterClient",
            handler: Self::register_client,
        },
        Command {
            id: 1,
            name: "StartMonitoring",
            handler: Self::start_monitoring,
        },
        Command {
            id: 36,
            name: "36",
            handler: Self::unknown_36,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    fn request(command: u32, data: Vec<u8>) -> Request {
        Request {
            message_type: 4,
            command,
            data,
            ..Request::default()
        }
    }

    /// Command 36 gives the errno 0 with a warning, as Lichii and
    /// Eglantine answer it.
    #[test]
    fn command_36_gives_errno_0_with_a_warning() {
        let mut context = TestContext::default();
        let reply = Client::<1>
            .invoke(&mut context, &request(36, vec![0; 0x10]))
            .unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, 0i32.to_le_bytes());
        assert_eq!(context.warnings.len(), 1);
    }

    /// RegisterClient gives the errno 0; StartMonitoring gives success;
    /// both services answer the same.
    #[test]
    fn a_client_registers_and_starts_monitoring() {
        let mut context = TestContext::default();
        for client in [
            &mut Client::<0> as &mut dyn Session,
            &mut Client::<1> as &mut dyn Session,
        ] {
            let reply = client
                .invoke(&mut context, &request(0, vec![0; 0x30]))
                .unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            assert_eq!(reply.data, 0i32.to_le_bytes());
            let reply = client
                .invoke(&mut context, &request(1, vec![0; 8]))
                .unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
    }
}
