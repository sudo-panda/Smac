// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The HLE service framework.
//!
//! A service is a Rust type with a name and a table of command handlers.
//! The same framework makes the interfaces that services give as output
//! objects, for example IStorage. A new session to a service gets its own
//! value of the service type (`crate::sessions`). A command that is not in
//! the table is an error that names the service and the command ID.

use std::collections::BTreeMap;

use std::time::{Duration, Instant};

use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::memory_map::Permission;

/// A command of a service of type `S`.
pub struct Command<S> {
    pub id: u32,
    pub name: &'static str,
    pub handler: fn(&mut S, &mut dyn Context, &Request) -> Result<Reply, Error>,
}

/// An HLE service.
pub trait Service: Sized + Send + 'static {
    /// The name that sm: knows the service by, for example "set:sys", or
    /// the name of an interface that services give as an output object,
    /// for example "IStorage".
    const NAME: &'static str;
    /// The commands that the service implements.
    const COMMANDS: &'static [Command<Self>];
    /// The size of the pointer buffer of the server, which the CMIF control
    /// command QueryPointerBufferSize gives. The default is the value of
    /// Ryujinx (src/Ryujinx.HLE/HOS/Services/ServerBase.cs,
    /// PointerBufferSize), which it gives for each service.
    const POINTER_BUFFER_SIZE: u16 = 0x8000;
    /// True if the service takes TIPC requests, with the IDs of
    /// `COMMANDS`. A TIPC request to another service is an error that
    /// names it: Ryujinx has a TIPC command table only for sm:
    /// (src/Ryujinx.HLE/HOS/Services/IpcService.cs and
    /// Sm/IUserInterface.cs).
    const TIPC: bool = false;
}

/// An open session to a service, as the kernel uses it. The cores of the
/// guest share the kernel, so a session can move between host threads.
pub trait Session: Send {
    fn service_name(&self) -> &'static str;

    /// The name of command `id`, if the service implements it.
    fn command_name(&self, id: u32) -> Option<&'static str>;

    /// The size of the pointer buffer of the server.
    fn pointer_buffer_size(&self) -> u16;

    /// Handles a request. A command that the service does not implement is
    /// `Error::UnimplementedCommand`.
    fn invoke(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error>;
}

impl<S: Service> Session for S {
    fn service_name(&self) -> &'static str {
        S::NAME
    }

    fn command_name(&self, id: u32) -> Option<&'static str> {
        S::COMMANDS
            .iter()
            .find(|command| command.id == id)
            .map(|command| command.name)
    }

    fn pointer_buffer_size(&self) -> u16 {
        S::POINTER_BUFFER_SIZE
    }

    fn invoke(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        if request.is_tipc() && !S::TIPC {
            return Err(Error::Unimplemented(format!(
                "{} TIPC command {}",
                S::NAME,
                request.command
            )));
        }
        let command = S::COMMANDS
            .iter()
            .find(|command| command.id == request.command)
            .ok_or(Error::UnimplementedCommand {
                service: S::NAME,
                command: request.command,
            })?;
        (command.handler)(self, context, request)
    }
}

/// The reply of a stub for `call`, which has no public documentation:
/// `data`, the value that Lichii and Eglantine give. Each call writes a
/// warning (the exception for undocumented Switch 2 calls in the rules of
/// Smac).
pub fn undocumented(context: &mut dyn Context, call: &str, data: Vec<u8>) -> Result<Reply, Error> {
    undocumented_from(context, call, data, "Lichii and Eglantine")
}

/// As `undocumented`, for a value that only `sources` give, for example
/// "Lichii".
pub fn undocumented_from(
    context: &mut dyn Context,
    call: &str,
    data: Vec<u8>,
    sources: &str,
) -> Result<Reply, Error> {
    let do_ = if sources.contains(" and ") {
        "do"
    } else {
        "does"
    };
    let value = if data.is_empty() {
        "no output".to_string()
    } else if data.iter().all(|&byte| byte == 0) {
        let unit = if data.len() == 1 { "byte" } else { "bytes" };
        format!("{} zero {unit}", data.len())
    } else {
        format!("{data:02x?}")
    };
    context.warn(format!(
        "{call} has no public documentation of its arguments and output; Smac gives {value}, \
         as {sources} {do_}"
    ));
    Ok(Reply {
        data,
        ..Reply::default()
    })
}

/// The output of StubReplyZeroed of Lichii and Eglantine, which they give
/// for some commands without public documentation: 32 zero words
/// (src/core/hle/service/service.cpp, StubZeroedWords).
pub const STUB_REPLY_ZEROED_SIZE: usize = 32 * 4;

/// What a service can ask the kernel to do.
/// A request that waits (`Context::defer`): until `until`, if it is set,
/// or until one of `events` is signaled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Deferral {
    pub until: Option<Instant>,
    pub events: Vec<EventId>,
}

pub trait Context {
    /// Opens a new session to the registered service `name`, and gives its
    /// handle, or `None` if no service has the name. An error stops the
    /// run.
    fn open_service(&mut self, name: &str) -> Result<Option<u32>, Error>;

    /// Gives `object` to the client as the next output object of the
    /// reply: a new session, or a new object of the domain.
    fn output_object(&mut self, object: Box<dyn Session>);

    /// Opens a new session to `object` with a handle of the client, which
    /// the service puts in the handles of its reply: a session that is not
    /// an output object, for example a TIPC session that a CMIF command
    /// gives.
    fn open_session(&mut self, object: Box<dyn Session>) -> Result<u32, Error>;

    /// Copies `bytes` to the guest virtual address `address` of the
    /// client, for example into a receive buffer of the request.
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Copies the bytes at the guest virtual address `address` of the
    /// client into `bytes`, for example from a send buffer of the request.
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error>;

    /// The time since the process started: the time of its system
    /// counter (CNTPCT_EL0).
    fn uptime(&self) -> Duration;

    /// A new event of the services, not signaled.
    fn create_event(&mut self) -> EventId;

    /// Gives the client a new readable handle to the event `id`. The
    /// service puts it in the copy handles of its reply.
    fn event_handle(&mut self, id: EventId) -> Result<u32, Error>;

    /// Gives the client a new writable handle to the event `id`, which the
    /// client signals. The service puts it in the copy handles of its
    /// reply.
    fn writable_event_handle(&mut self, id: EventId) -> Result<u32, Error>;

    /// The address and the size of the transfer memory of the client
    /// handle `handle`, if `handle` names transfer memory: for example a
    /// copy handle of the request.
    fn transfer_memory(&self, handle: u32) -> Option<(u64, u64)>;

    /// Keeps the transfer memory of the client handle `handle` locked after
    /// the client closes the handle, for the life of the process, as the
    /// copy of the handle in a server keeps it on the console. An error if
    /// `handle` names no transfer memory.
    fn keep_transfer_memory(&mut self, handle: u32) -> Result<(), Error>;

    /// Copies `bytes` to the guest virtual address `address` through a
    /// mapping of the service, whatever the access of the client: for
    /// memory that the service maps itself.
    fn write_mapped(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Copies `bytes` to `offset` in the transfer memory of the client
    /// handle `handle`, through the mapping of the service: the permission
    /// that the client keeps while the memory is locked does not matter.
    fn write_transfer_memory(
        &mut self,
        handle: u32,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let (address, size) = self.transfer_memory(handle).ok_or_else(|| {
            Error::Unsupported(format!("handle {handle:#x} is no transfer memory"))
        })?;
        if offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > size)
        {
            return Err(Error::Unsupported(format!(
                "a write of {:#x} bytes at {offset:#x} in transfer memory of {size:#x} bytes",
                bytes.len()
            )));
        }
        self.write_mapped(address + offset, bytes)
    }

    /// Signals the event `id`: the threads that wait for it wake after the
    /// request.
    fn signal_event(&mut self, id: EventId);

    /// The ID of the thread that sent the request.
    fn thread(&self) -> u64 {
        0
    }

    /// Makes the request wait: the kernel drops the reply of the service,
    /// the thread that sent the request waits until `deferral.until` or
    /// until one of `deferral.events` is signaled, and then sends the same
    /// request again. A service that defers changes nothing else in the
    /// request. This is how Horizon services reply late (for example a
    /// present that waits for the vertical blank); the contexts of tests
    /// cannot wait.
    fn defer(&mut self, deferral: Deferral) -> Result<(), Error> {
        Err(Error::Unsupported(format!(
            "a request that waits ({deferral:?}) in a context that cannot wait"
        )))
    }

    /// Clears the event `id`.
    fn clear_event(&mut self, id: EventId);

    /// Gives a new handle of the client to the shared memory `name` of the
    /// services, which the client maps with `permission`
    /// (svcMapSharedMemory). The first call creates the memory: `size`
    /// bytes, a multiple of the 4 KiB page size, with the bytes of
    /// `contents` at the start and zeros after them. The service puts the
    /// handle in the copy handles of its reply.
    fn shared_memory(
        &mut self,
        name: &'static str,
        size: u64,
        permission: Permission,
        contents: &dyn Fn() -> Vec<u8>,
    ) -> Result<u32, Error>;

    /// Adds `text` to the debug output of the process, as
    /// svcOutputDebugString does.
    fn debug_text(&mut self, text: String);

    /// Writes a warning of Smac, for example for a call that a stub
    /// answers without public documentation.
    fn warn(&mut self, text: String);
}

/// The services that sessions can open, by name.
#[derive(Default)]
pub struct Registry {
    services: BTreeMap<&'static str, NewSession>,
}

/// Makes the service object of a new session.
type NewSession = Box<dyn Fn() -> Box<dyn Session> + Send>;

impl Registry {
    /// Adds the service `S`. Each new session gets `S::default()`.
    pub fn register<S: Service + Default>(&mut self) {
        self.register_with(S::default);
    }

    /// Adds the service `S`. Each new session gets the value of `new`.
    pub fn register_with<S: Service>(&mut self, new: impl Fn() -> S + Send + 'static) {
        self.services.insert(
            S::NAME,
            Box::new(move || Box::new(new()) as Box<dyn Session>),
        );
    }

    /// A new session to the service `name`, or `None` if no service has
    /// the name.
    pub fn open(&self, name: &str) -> Option<Box<dyn Session>> {
        self.services.get(name).map(|new| new())
    }
}

/// A context for unit tests of services.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A context with guest memory in regions and events, which keeps the
    /// output objects and the debug texts. Its clock stands at `uptime`. It
    /// has no services and no shared memory.
    #[derive(Default)]
    pub struct TestContext {
        /// The guest memory: each region is its address and its bytes.
        pub regions: Vec<(u64, Vec<u8>)>,
        pub objects: Vec<Box<dyn Session>>,
        pub texts: Vec<String>,
        pub warnings: Vec<String>,
        /// The events, by `EventId`: true if signaled.
        pub events: Vec<bool>,
        /// The transfer memories of the client, by handle: their address
        /// and size.
        pub transfer_memories: BTreeMap<u32, (u64, u64)>,
        /// The handles of the transfer memories that the service keeps.
        pub kept_transfer_memories: Vec<u32>,
        /// The deferrals of the requests that waited, in order.
        pub deferrals: Vec<super::Deferral>,
        /// The time since the process started.
        pub uptime: Duration,
    }

    /// The handle that `TestContext` gives for event `id`.
    pub fn event_handle(id: crate::event::EventId) -> u32 {
        0x100 + id.0
    }

    /// The writable handle that `TestContext` gives for event `id`.
    pub fn writable_event_handle(id: crate::event::EventId) -> u32 {
        0x300 + id.0
    }

    /// The handle that `TestContext::open_session` gives for the object at
    /// `index` of `objects`.
    pub fn session_handle(index: usize) -> u32 {
        0x200 + index as u32
    }

    impl TestContext {
        /// A context with `bytes` at `address`.
        pub fn with_region(address: u64, bytes: Vec<u8>) -> TestContext {
            TestContext {
                regions: vec![(address, bytes)],
                ..TestContext::default()
            }
        }

        /// The `len` bytes at `address`, which must be in one region.
        fn bytes(&mut self, address: u64, len: usize) -> Result<&mut [u8], Error> {
            self.regions
                .iter_mut()
                .find_map(|(start, bytes)| {
                    let offset = usize::try_from(address.checked_sub(*start)?).ok()?;
                    bytes.get_mut(offset..offset.checked_add(len)?)
                })
                .ok_or_else(|| {
                    Error::Unsupported(format!("no test memory: {len:#x} bytes at {address:#x}"))
                })
        }
    }

    impl Context for TestContext {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            Ok(None)
        }

        fn defer(&mut self, deferral: super::Deferral) -> Result<(), Error> {
            self.deferrals.push(deferral);
            Ok(())
        }

        fn output_object(&mut self, object: Box<dyn Session>) {
            self.objects.push(object);
        }

        fn open_session(&mut self, object: Box<dyn Session>) -> Result<u32, Error> {
            self.objects.push(object);
            Ok(session_handle(self.objects.len() - 1))
        }

        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            self.bytes(address, bytes.len())?.copy_from_slice(bytes);
            Ok(())
        }

        fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
            bytes.copy_from_slice(self.bytes(address, bytes.len())?);
            Ok(())
        }

        fn uptime(&self) -> Duration {
            self.uptime
        }

        fn create_event(&mut self) -> crate::event::EventId {
            self.events.push(false);
            crate::event::EventId(self.events.len() as u32 - 1)
        }

        fn event_handle(&mut self, id: crate::event::EventId) -> Result<u32, Error> {
            Ok(event_handle(id))
        }

        fn writable_event_handle(&mut self, id: crate::event::EventId) -> Result<u32, Error> {
            Ok(writable_event_handle(id))
        }

        fn transfer_memory(&self, handle: u32) -> Option<(u64, u64)> {
            self.transfer_memories.get(&handle).copied()
        }

        fn write_mapped(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            self.write(address, bytes)
        }

        fn keep_transfer_memory(&mut self, handle: u32) -> Result<(), Error> {
            if !self.transfer_memories.contains_key(&handle) {
                return Err(Error::Unsupported(format!(
                    "handle {handle:#x} is no transfer memory"
                )));
            }
            self.kept_transfer_memories.push(handle);
            Ok(())
        }

        fn signal_event(&mut self, id: crate::event::EventId) {
            self.events[id.0 as usize] = true;
        }

        fn clear_event(&mut self, id: crate::event::EventId) {
            self.events[id.0 as usize] = false;
        }

        fn shared_memory(
            &mut self,
            _: &'static str,
            _: u64,
            _: Permission,
            _: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            unreachable!("the test context has no shared memory")
        }

        fn debug_text(&mut self, text: String) {
            self.texts.push(text);
        }

        fn warn(&mut self, text: String) {
            self.warnings.push(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service that counts its calls.
    #[derive(Default)]
    struct Counter {
        calls: u32,
    }

    impl Counter {
        fn count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
            self.calls += 1;
            Ok(Reply {
                data: self.calls.to_le_bytes().to_vec(),
                ..Reply::default()
            })
        }
    }

    impl Service for Counter {
        const NAME: &'static str = "count";
        const COMMANDS: &'static [Command<Self>] = &[Command {
            id: 7,
            name: "Count",
            handler: Counter::count,
        }];
    }

    struct NoServices;

    impl Context for NoServices {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            Ok(None)
        }

        fn output_object(&mut self, _: Box<dyn Session>) {}

        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            Ok(())
        }

        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), Error> {
            unreachable!("the services of the tests read no memory")
        }

        fn uptime(&self) -> Duration {
            unreachable!("the services of the tests read no clock")
        }

        fn create_event(&mut self) -> crate::event::EventId {
            unreachable!("the service of the test has no events")
        }

        fn event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no events")
        }

        fn writable_event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no events")
        }

        fn transfer_memory(&self, _: u32) -> Option<(u64, u64)> {
            unreachable!("the service of the test has no transfer memory")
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
            _: Permission,
            _: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            unreachable!("the services of the tests have no shared memory")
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

    fn request(command: u32) -> Request {
        Request {
            message_type: 4,
            pid: None,
            command,
            data: vec![],
            ..Request::default()
        }
    }

    #[test]
    fn invoke_calls_the_handler_of_the_command() {
        let mut registry = Registry::default();
        registry.register::<Counter>();
        let mut session = registry.open("count").unwrap();
        assert_eq!(session.service_name(), "count");
        assert_eq!(session.command_name(7), Some("Count"));
        assert_eq!(session.pointer_buffer_size(), 0x8000);
        session.invoke(&mut NoServices, &request(7)).unwrap();
        let reply = session.invoke(&mut NoServices, &request(7)).unwrap();
        assert_eq!(reply.data, 2_u32.to_le_bytes());
        // Each session has its own service value.
        let mut other = registry.open("count").unwrap();
        let reply = other.invoke(&mut NoServices, &request(7)).unwrap();
        assert_eq!(reply.data, 1_u32.to_le_bytes());
    }

    #[test]
    fn unimplemented_command_names_the_service_and_the_command() {
        let mut session = Counter::default();
        let error = session.invoke(&mut NoServices, &request(8)).unwrap_err();
        assert_eq!(error.to_string(), "unimplemented count command 8");
        assert_eq!(session.command_name(8), None);
    }

    #[test]
    fn a_tipc_request_to_a_cmif_service_names_the_command() {
        let tipc = Request {
            message_type: 16 + 7,
            command: 7,
            ..Request::default()
        };
        let error = Counter::default()
            .invoke(&mut NoServices, &tipc)
            .unwrap_err();
        assert_eq!(error.to_string(), "unimplemented count TIPC command 7");
    }

    #[test]
    fn writes_stay_in_their_transfer_memory() {
        let mut context = testing::TestContext::with_region(0x1000, vec![0; 0x20]);
        context.transfer_memories.insert(0x50, (0x1000, 0x10));
        context
            .write_transfer_memory(0x50, 0xc, &[1, 2, 3, 4])
            .unwrap();
        assert_eq!(context.regions[0].1[0xc..0x10], [1, 2, 3, 4]);
        let error = context.write_transfer_memory(0x50, 0xd, &[1, 2, 3, 4]);
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: a write of 0x4 bytes at 0xd in transfer memory of 0x10 bytes"
        );
        let error = context.write_transfer_memory(0x50, u64::MAX, &[1]);
        assert!(error.is_err());
        let error = context.write_transfer_memory(0x51, 0, &[1]);
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: handle 0x51 is no transfer memory"
        );
        assert_eq!(context.regions[0].1[0x10], 0);
    }

    #[test]
    fn open_of_an_unknown_name_is_none() {
        let registry = Registry::default();
        assert!(registry.open("count").is_none());
    }
}
