// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The service manager, "sm:": it opens sessions to services by name.
//!
//! The commands are those of the Switchbrew Services_API page (sm:,
//! nn::sm::detail::IUserInterface). Their CMIF and TIPC IDs are the same
//! (libnx nx/source/services/sm.c), so a client can use either. The Result
//! codes and the checks are those of Ryujinx
//! (src/Ryujinx.HLE/HOS/Services/Sm/IUserInterface.cs and ResultCode.cs).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// NotInitialized and InvalidName: module 21, descriptions 2 and 6.
pub const RESULT_NOT_INITIALIZED: u32 = 2 << 9 | 21;
pub const RESULT_INVALID_NAME: u32 = 6 << 9 | 21;

/// A session to sm:.
#[derive(Default)]
pub struct Sm {
    /// True after RegisterClient.
    registered: bool,
}

impl Sm {
    /// RegisterClient: takes a process ID descriptor and a reserved u64.
    fn register_client(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        self.registered = true;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetServiceHandle: takes a ServiceName, a u64 from a zero-padded
    /// string, and moves a session handle to the client.
    fn get_service_handle(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if !self.registered {
            return Ok(Reply::with_result(RESULT_NOT_INITIALIZED));
        }
        let Some(name) = request.bytes::<8>(0).and_then(|bytes| service_name(&bytes)) else {
            return Ok(Reply::with_result(RESULT_INVALID_NAME));
        };
        let handle = context
            .open_service(&name)?
            .ok_or_else(|| Error::Unimplemented(format!("service {name}")))?;
        Ok(Reply {
            move_handles: vec![handle],
            ..Reply::default()
        })
    }
}

impl Service for Sm {
    const NAME: &'static str = "sm:";
    const TIPC: bool = true;
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "RegisterClient",
            handler: Sm::register_client,
        },
        Command {
            id: 1,
            name: "GetServiceHandle",
            handler: Sm::get_service_handle,
        },
    ];
}

/// The name in a ServiceName: printable ASCII, then zero bytes. `None` if
/// the name is empty or has other bytes.
fn service_name(bytes: &[u8; 8]) -> Option<String> {
    let len = bytes.iter().position(|&byte| byte == 0).unwrap_or(8);
    let (name, padding) = bytes.split_at(len);
    let valid = !name.is_empty()
        && name.iter().all(|byte| (0x20..0x7f).contains(byte))
        && padding.iter().all(|&byte| byte == 0);
    valid.then(|| String::from_utf8_lossy(name).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;

    /// A kernel with one service, "set:sys", whose sessions get handles
    /// from 0x100.
    #[derive(Default)]
    struct OneService {
        opened: u32,
    }

    impl Context for OneService {
        fn open_service(&mut self, name: &str) -> Result<Option<u32>, Error> {
            Ok((name == "set:sys").then(|| {
                self.opened += 1;
                0xff + self.opened
            }))
        }

        fn output_object(&mut self, _: Box<dyn Session>) {}

        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            Ok(())
        }

        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), Error> {
            unreachable!("sm: reads no memory")
        }

        fn uptime(&self) -> std::time::Duration {
            unreachable!("sm: reads no clock")
        }

        fn create_event(&mut self) -> crate::event::EventId {
            unreachable!("the service of the test has no events")
        }

        fn event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no events")
        }

        fn writable_event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no writable events")
        }

        fn transfer_memory(&self, _: u32) -> Option<(u64, u64)> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn write_mapped(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn keep_transfer_memory(&mut self, _: u32) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn signal_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn clear_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn shared_memory(
            &mut self,
            _: &'static str,
            _: u64,
            _: crate::memory_map::Permission,
            _: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            unreachable!("sm: has no shared memory")
        }

        fn debug_text(&mut self, _: String) {
            unreachable!("the service of the test writes no debug text")
        }

        fn warn(&mut self, _: String) {
            unreachable!("the service of the test writes no warning")
        }

        fn open_session(&mut self, _: Box<dyn Session>) -> Result<u32, Error> {
            unreachable!("the service of the test opens no session")
        }
    }

    fn request(command: u32, data: &[u8]) -> Request {
        Request {
            message_type: 4,
            pid: Some(0x51),
            command,
            data: data.to_vec(),
            ..Request::default()
        }
    }

    #[test]
    fn get_service_handle_moves_a_session_handle() {
        let mut sm = Sm::default();
        let mut kernel = OneService::default();
        let reply = sm.invoke(&mut kernel, &request(0, &[0; 8])).unwrap();
        assert_eq!(reply, Reply::with_result(0));
        let reply = sm.invoke(&mut kernel, &request(1, b"set:sys\0")).unwrap();
        assert_eq!(reply.result, 0);
        assert_eq!(reply.move_handles, [0x100]);
    }

    #[test]
    fn get_service_handle_needs_register_client() {
        let mut sm = Sm::default();
        let reply = sm
            .invoke(&mut OneService::default(), &request(1, b"set:sys\0"))
            .unwrap();
        assert_eq!(reply.result, 0x415);
        assert!(reply.move_handles.is_empty());
    }

    #[test]
    fn get_service_handle_checks_the_name() {
        let mut sm = Sm::default();
        let mut kernel = OneService::default();
        sm.invoke(&mut kernel, &request(0, &[0; 8])).unwrap();
        for name in [b"\0\0\0\0\0\0\0\0", b"set\0sys\0", b"set:\x01ys\0"] {
            let reply = sm.invoke(&mut kernel, &request(1, name)).unwrap();
            assert_eq!(reply.result, 0xc15, "{name:?}");
        }
        // The input parameters are too short for a ServiceName.
        let reply = sm.invoke(&mut kernel, &request(1, b"set")).unwrap();
        assert_eq!(reply.result, 0xc15);
    }

    #[test]
    fn get_service_handle_of_an_unknown_service_is_unimplemented() {
        let mut sm = Sm::default();
        let mut kernel = OneService::default();
        sm.invoke(&mut kernel, &request(0, &[0; 8])).unwrap();
        let error = sm
            .invoke(&mut kernel, &request(1, b"hid\0\0\0\0\0"))
            .unwrap_err();
        assert_eq!(error.to_string(), "unimplemented service hid");
    }

    #[test]
    fn other_commands_are_unimplemented() {
        let mut sm = Sm::default();
        let error = sm
            .invoke(&mut OneService::default(), &request(2, &[]))
            .unwrap_err();
        assert_eq!(error.to_string(), "unimplemented sm: command 2");
    }
}
