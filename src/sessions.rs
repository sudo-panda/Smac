// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The server ends of the IPC sessions of a process.
//!
//! A session holds one service object, or a domain of objects with IDs
//! (Switchbrew HIPC page, CmifDomain). svcConnectToNamedPort and sm:
//! GetServiceHandle give a new session with a client handle. The CMIF
//! control commands CloneCurrentObject and CloneCurrentObjectEx give a new
//! session that shares the object or the domain of the session, as in
//! Ryujinx (ServerBase.cs): a Close message or ConvertCurrentObjectToDomain
//! changes only the session that gets it. A session ends when its handle
//! closes. An object or a domain ends with the last session or domain that
//! holds it.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::clock::Clock;
use crate::event::{EventId, Events};
use crate::handle_table::{self, HandleTable, Object};
use crate::hv::Error;
use crate::ipc::{
    DOMAIN_RELEASE, MESSAGE_SIZE, Reply, Request, TYPE_CLOSE, TYPE_CONTROL,
    TYPE_CONTROL_WITH_CONTEXT, TYPE_TIPC_CLOSE, parse_request, reply_message, tipc_reply_message,
};
use crate::kernel::UserMemory;
use crate::memory_map::Permission;
use crate::service::{Context, Deferral, Registry, Session};
use crate::shared_memory::SharedMemories;

/// The ID of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SessionId(pub(crate) u64);

/// The ID of a service object, which sessions and domains share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ObjectId(u64);

/// The ID of a domain, which sessions share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DomainId(u64);

/// What the client gets for a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The reply message, for the thread-local region of the client.
    Reply(Box<[u8; MESSAGE_SIZE]>),
    /// The server closed the session: the client gets PortRemoteClosed.
    Closed,
}

/// The server end of a session.
struct ServerSession {
    /// The name of the service that the session opened, for errors and
    /// traces.
    name: &'static str,
    /// The pointer buffer size of that service.
    pointer_buffer_size: u16,
    holds: Holds,
}

/// What a session holds.
#[derive(Clone, Copy)]
enum Holds {
    Object(ObjectId),
    Domain(DomainId),
    /// Nothing: the client sent Close, so the server closed the session.
    Nothing,
}

/// A service object, and the number of sessions and domains that hold it.
struct SharedObject {
    holders: u32,
    /// `None` while a request uses the object.
    service: Option<Box<dyn Session>>,
}

/// A domain: its objects by ID, and the number of sessions that hold it.
struct Domain {
    sessions: u32,
    objects: BTreeMap<u32, ObjectId>,
}

/// The sessions of a process, and the objects and domains that they hold.
#[derive(Default)]
pub struct Sessions {
    sessions: BTreeMap<SessionId, ServerSession>,
    objects: BTreeMap<ObjectId, SharedObject>,
    domains: BTreeMap<DomainId, Domain>,
    /// The next ID of a session, an object or a domain.
    next: u64,
}

impl Sessions {
    fn next_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// A new session with `service`, for one client handle.
    pub fn open(&mut self, service: Box<dyn Session>) -> SessionId {
        let name = service.service_name();
        let pointer_buffer_size = service.pointer_buffer_size();
        let object = self.add_object(service);
        self.add_session(name, pointer_buffer_size, Holds::Object(object))
    }

    fn add_session(
        &mut self,
        name: &'static str,
        pointer_buffer_size: u16,
        holds: Holds,
    ) -> SessionId {
        let id = SessionId(self.next_id());
        let session = ServerSession {
            name,
            pointer_buffer_size,
            holds,
        };
        self.sessions.insert(id, session);
        id
    }

    fn add_object(&mut self, service: Box<dyn Session>) -> ObjectId {
        let id = ObjectId(self.next_id());
        let object = SharedObject {
            holders: 1,
            service: Some(service),
        };
        self.objects.insert(id, object);
        id
    }

    /// A new session with `service`, and a new handle in `handles` for it.
    pub fn open_handle(
        &mut self,
        service: Box<dyn Session>,
        handles: &mut HandleTable,
    ) -> Result<u32, Error> {
        let name = service.service_name();
        let id = self.open(service);
        handles.add(Object::Session(id)).ok_or_else(|| {
            self.close_handle(id);
            Error::Unsupported(format!(
                "a new session to {name} with a full handle table ({} handles)",
                handle_table::SIZE
            ))
        })
    }

    /// The client handle of session `id` closed, so the session ends.
    pub fn close_handle(&mut self, id: SessionId) {
        let session = self
            .sessions
            .remove(&id)
            .expect("a client handle names a session");
        self.release(session.holds);
    }

    /// A session or a domain no longer holds `holds`.
    fn release(&mut self, holds: Holds) {
        match holds {
            Holds::Object(object) => self.release_object(object),
            Holds::Domain(domain) => {
                let entry = self.domains.get_mut(&domain).unwrap();
                entry.sessions -= 1;
                if entry.sessions == 0 {
                    let entry = self.domains.remove(&domain).unwrap();
                    for object in entry.objects.into_values() {
                        self.release_object(object);
                    }
                }
            }
            Holds::Nothing => {}
        }
    }

    fn release_object(&mut self, object: ObjectId) {
        let entry = self.objects.get_mut(&object).unwrap();
        entry.holders -= 1;
        if entry.holders == 0 {
            self.objects.remove(&object);
        }
    }

    /// The number of sessions.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Handles the request in `message` to session `id`. `pid` is the
    /// process ID of the client. `trace` gets a line for each request.
    pub fn request(
        &mut self,
        id: SessionId,
        message: &[u8; MESSAGE_SIZE],
        pid: u64,
        server: Server<'_>,
        mut trace: Option<&mut dyn FnMut(&str)>,
    ) -> Result<Outcome, Error> {
        let session = self
            .sessions
            .get_mut(&id)
            .expect("a client handle names a session");
        let name = session.name;
        let holds = session.holds;
        let domain = match holds {
            Holds::Nothing => return Ok(Outcome::Closed),
            Holds::Object(_) => None,
            Holds::Domain(domain) => Some(domain),
        };
        let request = parse_request(message, pid, domain.is_some())
            .map_err(|error| Error::Unsupported(format!("{error} to {name}")))?;
        match request.message_type {
            TYPE_CLOSE | TYPE_TIPC_CLOSE => {
                if let Some(trace) = trace.as_mut() {
                    trace(&format!("ipc {name} close"));
                }
                session.holds = Holds::Nothing;
                self.release(holds);
                Ok(Outcome::Closed)
            }
            TYPE_CONTROL | TYPE_CONTROL_WITH_CONTEXT => {
                if let Some(trace) = trace.as_mut() {
                    trace(&format!("ipc {name} control command {}", request.command));
                }
                let reply = self.control(id, &request, server.handles)?;
                reply_outcome(&reply, /* domain_objects= */ None)
            }
            _ => match (domain, &request.domain) {
                (Some(domain), Some(header)) if header.kind == DOMAIN_RELEASE => {
                    if let Some(trace) = trace.as_mut() {
                        trace(&format!("ipc {name} release object {}", header.object));
                    }
                    let object = self.domain_object(name, domain, header.object)?;
                    self.domains
                        .get_mut(&domain)
                        .unwrap()
                        .objects
                        .remove(&header.object);
                    self.release_object(object);
                    // libnx does not read this reply (fs.c, _fsObjectClose).
                    reply_outcome(&Reply::default(), Some(&[]))
                }
                (Some(domain), Some(header)) => {
                    let object = self.domain_object(name, domain, header.object)?;
                    let target = Target::Domain(domain);
                    self.invoke(object, target, &request, server, trace)
                }
                (_, _) => {
                    let Holds::Object(object) = holds else {
                        unreachable!("a request to a domain has a domain header");
                    };
                    self.invoke(object, Target::Session, &request, server, trace)
                }
            },
        }
    }

    /// The object with ID `object` in `domain`, which a session to `name`
    /// holds.
    fn domain_object(&self, name: &str, domain: DomainId, object: u32) -> Result<ObjectId, Error> {
        self.domains[&domain]
            .objects
            .get(&object)
            .copied()
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "a request to object {object} of the domain of a session to {name}, which \
                     does not have it"
                ))
            })
    }

    /// Calls the service of `object` for `request`. Output objects become
    /// new sessions with handles at the start of the move handles (libnx
    /// service.h, _serviceParseResponse), or new objects of the domain of
    /// `target`. Smac does not pass input objects to a service, so a
    /// request with input objects is an error that names the command.
    fn invoke(
        &mut self,
        object: ObjectId,
        target: Target,
        request: &Request,
        server: Server<'_>,
        trace: Option<&mut dyn FnMut(&str)>,
    ) -> Result<Outcome, Error> {
        let Server {
            memory,
            handles,
            registry,
            shared_memories,
            clock,
            events,
            debug_texts,
            warnings,
            thread,
            deferral,
        } = server;
        let mut service = self
            .objects
            .get_mut(&object)
            .unwrap()
            .service
            .take()
            .unwrap();
        if let Some(trace) = trace {
            trace(&ipc_trace_line(service.as_ref(), request));
        }
        let inputs = request
            .domain
            .as_ref()
            .map_or(0, |domain| domain.objects.len());
        let result = if inputs == 0 {
            let mut context = ServiceContext {
                sessions: &mut *self,
                memory,
                handles: &mut *handles,
                registry,
                shared_memories,
                clock,
                events,
                debug_texts: &mut *debug_texts,
                warnings: &mut *warnings,
                thread,
                deferral: &mut *deferral,
                objects: Vec::new(),
                label: format!("{} {}", service.service_name(), request.command),
            };
            service
                .invoke(&mut context, request)
                .map(|reply| (reply, context.objects))
        } else {
            Err(Error::Unsupported(format!(
                "{} with {inputs} input objects",
                ipc_trace_line(service.as_ref(), request).trim_start_matches("ipc ")
            )))
        };
        self.objects.get_mut(&object).unwrap().service = Some(service);
        let (mut reply, outputs) = result?;
        match target {
            Target::Session => {
                let mut moved = Vec::new();
                for output in outputs {
                    moved.push(self.open_handle(output, handles)?);
                }
                moved.append(&mut reply.move_handles);
                reply.move_handles = moved;
                if request.is_tipc() {
                    tipc_reply_outcome(&reply, request.message_type)
                } else {
                    reply_outcome(&reply, /* domain_objects= */ None)
                }
            }
            Target::Domain(domain) => {
                let ids: Vec<u32> = outputs
                    .into_iter()
                    .map(|output| self.add_to_domain(domain, output))
                    .collect();
                reply_outcome(&reply, Some(&ids))
            }
        }
    }

    /// The CMIF control commands (InvokeManagerMethod on the Switchbrew
    /// HIPC page): 0 ConvertCurrentObjectToDomain, 2 CloneCurrentObject,
    /// 3 QueryPointerBufferSize and 4 CloneCurrentObjectEx.
    fn control(
        &mut self,
        id: SessionId,
        request: &Request,
        handles: &mut HandleTable,
    ) -> Result<Reply, Error> {
        let session = &self.sessions[&id];
        let (name, pointer_buffer_size, holds) =
            (session.name, session.pointer_buffer_size, session.holds);
        match request.command {
            0 => {
                let Holds::Object(object) = holds else {
                    return Err(Error::Unsupported(format!(
                        "ConvertCurrentObjectToDomain of a domain of {name}"
                    )));
                };
                // The object moves from the session to the domain.
                let domain = DomainId(self.next_id());
                let entry = Domain {
                    sessions: 1,
                    objects: BTreeMap::from([(FIRST_OBJECT, object)]),
                };
                self.domains.insert(domain, entry);
                self.sessions.get_mut(&id).unwrap().holds = Holds::Domain(domain);
                Ok(Reply {
                    data: FIRST_OBJECT.to_le_bytes().to_vec(),
                    ..Reply::default()
                })
            }
            // CloneCurrentObjectEx takes a u32 tag, which the clone does
            // not need.
            2 | 4 => {
                match holds {
                    Holds::Object(object) => self.objects.get_mut(&object).unwrap().holders += 1,
                    Holds::Domain(domain) => self.domains.get_mut(&domain).unwrap().sessions += 1,
                    Holds::Nothing => unreachable!("a closed session gets no request"),
                }
                let clone = self.add_session(name, pointer_buffer_size, holds);
                let handle = handles.add(Object::Session(clone)).ok_or_else(|| {
                    self.close_handle(clone);
                    Error::Unsupported(format!(
                        "a clone of a session to {name} with a full handle table ({} handles)",
                        handle_table::SIZE
                    ))
                })?;
                Ok(Reply {
                    move_handles: vec![handle],
                    ..Reply::default()
                })
            }
            3 => Ok(Reply {
                data: pointer_buffer_size.to_le_bytes().to_vec(),
                ..Reply::default()
            }),
            command => Err(Error::Unimplemented(format!(
                "{name} control command {command}"
            ))),
        }
    }

    /// Adds `service` to `domain`, with the lowest free ID from 1, as
    /// Ryujinx does (IpcService.cs and IdDictionary.cs).
    fn add_to_domain(&mut self, domain: DomainId, service: Box<dyn Session>) -> u32 {
        let object = self.add_object(service);
        let objects = &mut self.domains.get_mut(&domain).unwrap().objects;
        let id = (FIRST_OBJECT..)
            .find(|id| !objects.contains_key(id))
            .unwrap();
        objects.insert(id, object);
        id
    }

    /// The number of service objects.
    #[cfg(test)]
    fn object_count(&self) -> usize {
        self.objects.len()
    }
}

/// Where the output objects of a request go.
#[derive(Clone, Copy)]
enum Target {
    /// New sessions, for a session that is not a domain.
    Session,
    Domain(DomainId),
}

/// The ID of the first object of a domain.
const FIRST_OBJECT: u32 = 1;

fn reply_outcome(reply: &Reply, domain_objects: Option<&[u32]>) -> Result<Outcome, Error> {
    let message = reply_message(reply, domain_objects).ok_or_else(|| {
        Error::Unsupported(format!(
            "a reply that does not fit in an IPC message: {reply:?}"
        ))
    })?;
    Ok(Outcome::Reply(Box::new(message)))
}

fn tipc_reply_outcome(reply: &Reply, message_type: u16) -> Result<Outcome, Error> {
    let message = tipc_reply_message(reply, message_type).ok_or_else(|| {
        Error::Unsupported(format!(
            "a TIPC reply that does not fit in an IPC message: {reply:?}"
        ))
    })?;
    Ok(Outcome::Reply(Box::new(message)))
}

/// The trace line of a request to `service`.
fn ipc_trace_line(service: &dyn Session, request: &Request) -> String {
    let name = service.service_name();
    let command = service.command_name(request.command).unwrap_or("?");
    format!("ipc {name} {command} ({})", request.command)
}

/// The parts of the kernel that a request to a session uses: the memory and
/// the handle table of the client, the services that sessions open, and
/// the shared memory of the services.
pub struct Server<'a> {
    pub memory: &'a dyn UserMemory,
    pub handles: &'a mut HandleTable,
    pub registry: &'a Registry,
    pub shared_memories: &'a mut SharedMemories,
    /// The system counter of the process.
    pub clock: Clock,
    pub events: &'a mut Events,
    /// The debug texts of the services, in order, which the kernel adds to
    /// the debug output of the process.
    pub debug_texts: &'a mut Vec<String>,
    /// The warnings of the services, in order.
    pub warnings: &'a mut Vec<String>,
    /// The thread that sent the request.
    pub thread: u64,
    /// Set if the service defers the request (`Context::defer`).
    pub deferral: &'a mut Option<Deferral>,
}

/// The kernel as services see it.
struct ServiceContext<'a> {
    sessions: &'a mut Sessions,
    memory: &'a dyn UserMemory,
    handles: &'a mut HandleTable,
    registry: &'a Registry,
    shared_memories: &'a mut SharedMemories,
    clock: Clock,
    events: &'a mut Events,
    debug_texts: &'a mut Vec<String>,
    warnings: &'a mut Vec<String>,
    thread: u64,
    deferral: &'a mut Option<Deferral>,
    /// The output objects of the request, in order.
    objects: Vec<Box<dyn Session>>,
    /// The service and the command of the request, the label of the
    /// events that it creates.
    label: String,
}

impl Context for ServiceContext<'_> {
    fn open_session(&mut self, object: Box<dyn Session>) -> Result<u32, Error> {
        self.sessions.open_handle(object, self.handles)
    }

    fn open_service(&mut self, name: &str) -> Result<Option<u32>, Error> {
        let Some(service) = self.registry.open(name) else {
            return Ok(None);
        };
        // Ryujinx (Sm/IUserInterface.cs) throws for a full handle table.
        // The Switchbrew page does not say what sm: gives.
        self.sessions.open_handle(service, self.handles).map(Some)
    }

    fn output_object(&mut self, object: Box<dyn Session>) {
        self.objects.push(object);
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.memory.write(address, bytes)
    }

    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        self.memory.read(address, bytes)
    }

    fn uptime(&self) -> Duration {
        self.clock.elapsed()
    }

    fn thread(&self) -> u64 {
        self.thread
    }

    fn defer(&mut self, deferral: Deferral) -> Result<(), Error> {
        *self.deferral = Some(deferral);
        Ok(())
    }

    fn create_event(&mut self) -> EventId {
        let id = self.events.create();
        self.events.set_label(id, self.label.clone());
        id
    }

    fn event_handle(&mut self, id: EventId) -> Result<u32, Error> {
        // As for a new session: Ryujinx throws for a full handle table.
        self.handles.add(Object::ReadableEvent(id)).ok_or_else(|| {
            Error::Unsupported(format!(
                "a handle to an event with a full handle table ({} handles)",
                handle_table::SIZE
            ))
        })
    }

    fn writable_event_handle(&mut self, id: EventId) -> Result<u32, Error> {
        self.handles.add(Object::WritableEvent(id)).ok_or_else(|| {
            Error::Unsupported(format!(
                "a handle to an event with a full handle table ({} handles)",
                handle_table::SIZE
            ))
        })
    }

    fn transfer_memory(&self, handle: u32) -> Option<(u64, u64)> {
        self.handles.transfer_memory(handle)
    }

    fn write_mapped(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.memory.write_mapped(address, bytes)
    }

    fn keep_transfer_memory(&mut self, handle: u32) -> Result<(), Error> {
        if self.handles.keep_transfer_memory(handle) {
            Ok(())
        } else {
            Err(Error::Unsupported(format!(
                "handle {handle:#x} is no transfer memory"
            )))
        }
    }

    fn signal_event(&mut self, id: EventId) {
        self.events.signal(id);
    }

    fn clear_event(&mut self, id: EventId) {
        self.events.reset(id);
    }

    fn shared_memory(
        &mut self,
        name: &'static str,
        size: u64,
        permission: Permission,
        contents: &dyn Fn() -> Vec<u8>,
    ) -> Result<u32, Error> {
        let shared =
            self.shared_memories
                .get_or_create(self.memory, name, size, permission, contents)?;
        // As for a new session: Ryujinx throws for a full handle table.
        self.handles
            .add(Object::SharedMemory(shared))
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "a handle to the shared memory {name} with a full handle table ({} handles)",
                    handle_table::SIZE
                ))
            })
    }

    fn debug_text(&mut self, text: String) {
        self.debug_texts.push(text);
    }

    fn warn(&mut self, text: String) {
        self.warnings.push(text);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::ipc::{DOMAIN_INVOKE, TYPE_REQUEST};
    use crate::memory_map::{MemoryInfo, Permission};
    use crate::scheduler::ThreadId;
    use crate::service::{Command, Service};
    use crate::shared_memory::SharedMemoryId;
    use crate::sm::Sm;

    /// A service whose command 0 gives its number and the value of its
    /// counter, and adds one to the counter. Command 1 gives a new object
    /// with the next number. Command 2 gives a copy handle to the shared
    /// memory "counter", 0x4000 bytes that start with 1, 2, 3.
    #[derive(Default)]
    struct Counter {
        number: u32,
        count: u32,
    }

    impl Counter {
        fn count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
            self.count += 1;
            let mut data = self.number.to_le_bytes().to_vec();
            data.extend_from_slice(&self.count.to_le_bytes());
            Ok(Reply {
                data,
                ..Reply::default()
            })
        }

        fn shared_memory(
            &mut self,
            context: &mut dyn Context,
            _: &Request,
        ) -> Result<Reply, Error> {
            let handle =
                context.shared_memory("counter", 0x4000, Permission::READ, &|| vec![1, 2, 3])?;
            Ok(Reply {
                copy_handles: vec![handle],
                ..Reply::default()
            })
        }

        fn split(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
            context.output_object(Box::new(Counter {
                number: self.number + 1,
                count: 0,
            }));
            Ok(Reply::default())
        }
    }

    impl Service for Counter {
        const NAME: &'static str = "count";
        const COMMANDS: &'static [Command<Self>] = &[
            Command {
                id: 0,
                name: "Count",
                handler: Counter::count,
            },
            Command {
                id: 1,
                name: "Split",
                handler: Counter::split,
            },
            Command {
                id: 2,
                name: "SharedMemory",
                handler: Counter::shared_memory,
            },
        ];
    }

    /// The memory of a client: it records the writes, and it has no bytes
    /// to read. It records the size of each shared memory object, and the
    /// writes to them.
    #[derive(Default)]
    struct TestMemory {
        writes: RefCell<Vec<(u64, Vec<u8>)>>,
        shared: RefCell<Vec<u64>>,
        shared_writes: RefCell<Vec<(SharedMemoryId, u64, Vec<u8>)>>,
    }

    impl UserMemory for TestMemory {
        fn read(&self, va: u64, bytes: &mut [u8]) -> Result<(), Error> {
            Err(Error::InvalidUserAddress {
                va,
                len: bytes.len() as u64,
            })
        }

        fn write(&self, va: u64, bytes: &[u8]) -> Result<(), Error> {
            self.writes.borrow_mut().push((va, bytes.to_vec()));
            Ok(())
        }

        fn write_mapped(&self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!("the services of the tests take no transfer memory")
        }

        fn query(&self, _: u64) -> MemoryInfo {
            unreachable!("the services of the tests do not query memory")
        }

        fn set_permission(&self, _: u64, _: u64, _: Permission) -> Result<u32, Error> {
            unreachable!()
        }

        fn set_heap_size(&self, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn heap_size(&self) -> u64 {
            unreachable!()
        }

        fn set_attribute(&self, _: u64, _: u64, _: u32, _: u32) -> Result<u32, Error> {
            unreachable!()
        }

        fn set_gpu_attribute(&self, _: u64, _: u64, _: u32, _: u32) -> Result<u32, Error> {
            unreachable!()
        }

        fn map_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn unmap_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn create_shared_memory(&self, size: u64) -> Result<SharedMemoryId, Error> {
            let mut shared = self.shared.borrow_mut();
            shared.push(size);
            Ok(SharedMemoryId(shared.len() - 1))
        }

        fn write_shared_memory(
            &self,
            id: SharedMemoryId,
            offset: u64,
            bytes: &[u8],
        ) -> Result<(), Error> {
            let write = (id, offset, bytes.to_vec());
            self.shared_writes.borrow_mut().push(write);
            Ok(())
        }

        fn map_shared_memory(
            &self,
            _: SharedMemoryId,
            _: u64,
            _: u64,
            _: Permission,
        ) -> Result<u32, Error> {
            unreachable!()
        }

        fn unmap_shared_memory(&self, _: SharedMemoryId, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn update_shared_memory(&self, _: SharedMemoryId, _: u64, _: &[u64]) -> Result<(), Error> {
            unreachable!()
        }

        fn lock_transfer_memory(&self, _: u64, _: u64, _: Permission) -> Result<u32, Error> {
            unreachable!()
        }

        fn unlock_transfer_memory(&self, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn map_physical_memory(&self, _: u64, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn unmap_physical_memory(&self, _: u64, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn physical_memory_size(&self) -> u64 {
            unreachable!()
        }

        fn load_u32(&self, _: u64) -> Result<u32, Error> {
            unreachable!()
        }

        fn update_u32(&self, _: u64, _: &mut dyn FnMut(u32) -> u32) -> Result<u32, Error> {
            unreachable!()
        }
    }

    /// Sessions, the memory and the handle table of a client, and a
    /// registry with `Counter`.
    struct TestKernel {
        sessions: Sessions,
        memory: TestMemory,
        handles: HandleTable,
        registry: Registry,
        shared_memories: SharedMemories,
        events: Events,
    }

    impl TestKernel {
        fn new() -> TestKernel {
            let mut registry = Registry::default();
            registry.register::<Counter>();
            TestKernel {
                sessions: Sessions::default(),
                memory: TestMemory::default(),
                handles: HandleTable::new(ThreadId(1)),
                registry,
                shared_memories: SharedMemories::default(),
                events: Events::default(),
            }
        }

        /// Sends `message` to session `id`.
        fn request(
            &mut self,
            id: SessionId,
            message: &[u8; MESSAGE_SIZE],
        ) -> Result<Outcome, Error> {
            let server = Server {
                memory: &self.memory,
                handles: &mut self.handles,
                registry: &self.registry,
                shared_memories: &mut self.shared_memories,
                clock: Clock::new(19_200_000),
                events: &mut self.events,
                debug_texts: &mut Vec::new(),
                warnings: &mut Vec::new(),
                thread: 1,
                deferral: &mut None,
            };
            self.sessions.request(id, message, 0x51, server, None)
        }

        /// A new session to `Counter` and its handle.
        fn counter(&mut self) -> (SessionId, u32) {
            let handle = self
                .sessions
                .open_handle(Box::new(Counter::default()), &mut self.handles)
                .unwrap();
            (self.session(handle), handle)
        }

        fn session(&mut self, handle: u32) -> SessionId {
            match self.handles.get_mut(handle) {
                Some(Object::Session(id)) => *id,
                _ => panic!("handle {handle:#x} is not a session"),
            }
        }

        fn send(&mut self, id: SessionId, message: &[u8; MESSAGE_SIZE]) -> Outcome {
            self.request(id, message).unwrap()
        }

        /// The words of the reply to `message`.
        fn reply(&mut self, id: SessionId, message: &[u8; MESSAGE_SIZE]) -> Vec<u32> {
            match self.send(id, message) {
                Outcome::Reply(reply) => reply
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|word| u32::from_le_bytes(*word))
                    .collect(),
                Outcome::Closed => panic!("the session closed"),
            }
        }
    }

    /// A CMIF message of `message_type` with `command`, as libnx
    /// cmifMakeRequest and cmifMakeControlRequest make it with no
    /// arguments: the raw data at 8 and the CMIF header at 16. For a
    /// domain request, the domain header for `object` is at 16 and the
    /// CMIF header at 32.
    fn message(message_type: u16, command: u32, object: Option<u32>) -> [u8; MESSAGE_SIZE] {
        let mut message = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            message[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(0, u32::from(message_type));
        let mut cmif = 16;
        if let Some(object) = object {
            put(16, u32::from(DOMAIN_INVOKE) | 16 << 16);
            put(20, object);
            cmif = 32;
        }
        put(4, ((cmif + 16 - 8) / 4) as u32);
        put(cmif, u32::from_le_bytes(*b"SFCI"));
        put(cmif + 8, command);
        message
    }

    /// The release of `object` of a domain, as libnx cmifMakeCloseRequest
    /// makes it: 8 words of raw data, with the domain header at 16.
    fn release(object: u32) -> [u8; MESSAGE_SIZE] {
        let mut message = [0; MESSAGE_SIZE];
        message[0] = TYPE_REQUEST as u8;
        message[4] = 8;
        message[16] = DOMAIN_RELEASE;
        message[20..24].copy_from_slice(&object.to_le_bytes());
        message
    }

    #[test]
    fn a_session_runs_the_commands_of_its_service() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, None));
        // The CMIF output header at 16: "SFCO", result 0, then the data.
        assert_eq!(reply[4], u32::from_le_bytes(*b"SFCO"));
        assert_eq!(reply[6..10], [0, 0, 0, 1]);
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, None));
        assert_eq!(reply[8..10], [0, 2]);
    }

    #[test]
    fn an_output_object_of_a_session_is_a_new_session_handle() {
        let mut server = TestKernel::new();
        let (id, handle) = server.counter();
        let reply = server.reply(id, &message(TYPE_REQUEST, 1, None));
        // One move handle in the special header at 8.
        assert_eq!(reply[2], 1 << 5);
        let new = reply[3];
        assert_eq!(new, handle + 1);
        let new_id = server.session(new);
        let reply = server.reply(new_id, &message(TYPE_REQUEST, 0, None));
        assert_eq!(reply[8..10], [1, 1]);
        assert_eq!(server.sessions.len(), 2);
    }

    /// Each request gives a new copy handle, and all handles name the one
    /// shared memory object that the first request created and filled.
    #[test]
    fn a_shared_memory_is_created_once_for_all_sessions() {
        let mut server = TestKernel::new();
        let (first, _) = server.counter();
        let (second, _) = server.counter();
        let mut handles = Vec::new();
        for id in [first, second, first] {
            let reply = server.reply(id, &message(TYPE_REQUEST, 2, None));
            // One copy handle in the special header at 8.
            assert_eq!(reply[2], 1 << 1);
            handles.push(reply[3]);
        }
        // After the main thread (1) and the two sessions (2, 3).
        assert_eq!(handles, [4, 5, 6]);
        let objects: Vec<_> = handles
            .iter()
            .map(|&handle| server.handles.shared_memory(handle).unwrap())
            .collect();
        assert!(objects.iter().all(|object| *object == objects[0]));
        assert_eq!(objects[0].size, 0x4000);
        assert_eq!(objects[0].permission, Permission::READ);
        assert_eq!(*server.memory.shared.borrow(), [0x4000]);
        let writes = server.memory.shared_writes.borrow();
        assert_eq!(*writes, [(objects[0].id, 0, vec![1, 2, 3])]);
    }

    /// ConvertCurrentObjectToDomain gives the object ID 1. Requests then go
    /// to objects by ID, output objects get the next free IDs, and a
    /// release frees an ID.
    #[test]
    fn a_domain_holds_objects_by_id() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        let reply = server.reply(id, &message(TYPE_CONTROL, 0, None));
        // The CMIF output header at 16 and the object ID.
        assert_eq!(reply[6..9], [0, 0, 1]);
        let reply = server.reply(id, &message(TYPE_REQUEST, 1, Some(1)));
        // The domain header at 16: one output object, with ID 2 after
        // the CMIF output header.
        assert_eq!((reply[4], reply[12]), (1, 2));
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, Some(2)));
        assert_eq!(reply[4], 0);
        assert_eq!(reply[8], u32::from_le_bytes(*b"SFCO"));
        assert_eq!(reply[12..14], [1, 1]);
        server.reply(id, &release(2));
        let error = server
            .request(id, &message(TYPE_REQUEST, 0, Some(2)))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: a request to object 2 of the domain of a session to count, which does \
             not have it"
        );
        // The next output object gets the freed ID 2.
        let reply = server.reply(id, &message(TYPE_REQUEST, 1, Some(1)));
        assert_eq!(reply[12], 2);
    }

    /// The words of a Close message.
    fn close() -> [u8; MESSAGE_SIZE] {
        let mut close = [0; MESSAGE_SIZE];
        close[0] = TYPE_CLOSE as u8;
        close
    }

    /// A clone of a domain session is a new session to the same domain.
    /// The domain and its objects end with the last session that holds it.
    #[test]
    fn a_clone_shares_the_domain_of_its_session() {
        let mut server = TestKernel::new();
        let (id, handle) = server.counter();
        server.reply(id, &message(TYPE_CONTROL, 0, None));
        let mut clones = Vec::new();
        for command in [2, 4] {
            let reply = server.reply(id, &message(TYPE_CONTROL, command, None));
            assert_eq!(reply[2], 1 << 5);
            let clone = server.session(reply[3]);
            assert_ne!(clone, id);
            clones.push((reply[3], clone));
        }
        // The counter of object 1 counts the requests of all three.
        for (n, session) in [id, clones[0].1, clones[1].1].into_iter().enumerate() {
            let reply = server.reply(session, &message(TYPE_REQUEST, 0, Some(1)));
            assert_eq!(reply[12..14], [0, n as u32 + 1]);
        }
        server.handles.close(handle);
        server.sessions.close_handle(id);
        server.handles.close(clones[0].0);
        server.sessions.close_handle(clones[0].1);
        assert_eq!(server.sessions.object_count(), 1);
        server.handles.close(clones[1].0);
        server.sessions.close_handle(clones[1].1);
        assert!(server.sessions.is_empty());
        assert_eq!(server.sessions.object_count(), 0);
    }

    /// A Close through a clone ends only the clone, as in Ryujinx, where a
    /// clone is another server session (ServerBase.cs).
    #[test]
    fn a_close_through_a_clone_ends_only_the_clone() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        let reply = server.reply(id, &message(TYPE_CONTROL, 2, None));
        let clone = server.session(reply[3]);
        assert_eq!(server.send(clone, &close()), Outcome::Closed);
        assert_eq!(
            server.send(clone, &message(TYPE_REQUEST, 0, None)),
            Outcome::Closed
        );
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, None));
        assert_eq!(reply[8..10], [0, 1]);
    }

    /// ConvertCurrentObjectToDomain on a clone makes only the clone a
    /// domain. Both still share the object.
    #[test]
    fn converting_a_clone_leaves_its_session_as_it_was() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        let reply = server.reply(id, &message(TYPE_CONTROL, 2, None));
        let clone = server.session(reply[3]);
        server.reply(clone, &message(TYPE_CONTROL, 0, None));
        let reply = server.reply(clone, &message(TYPE_REQUEST, 0, Some(1)));
        assert_eq!(reply[12..14], [0, 1]);
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, None));
        assert_eq!(reply[8..10], [0, 2]);
    }

    /// Smac does not pass input objects to services.
    #[test]
    fn a_request_with_input_objects_is_unsupported() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        server.reply(id, &message(TYPE_CONTROL, 0, None));
        let mut request = message(TYPE_REQUEST, 0, Some(1));
        // One input object, after the CMIF header: its ID is 1.
        request[17] = 1;
        request[48] = 1;
        request[4] = 11;
        let error = server.request(id, &request).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: count Count (0) with 1 input objects"
        );
        // The object is still in the domain.
        let reply = server.reply(id, &message(TYPE_REQUEST, 0, Some(1)));
        assert_eq!(reply[12..14], [0, 1]);
    }

    #[test]
    fn close_ends_the_session_for_the_client() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        assert_eq!(server.send(id, &close()), Outcome::Closed);
        assert_eq!(
            server.send(id, &message(TYPE_REQUEST, 0, None)),
            Outcome::Closed
        );
    }

    #[test]
    fn control_commands_errors() {
        let mut server = TestKernel::new();
        let (id, _) = server.counter();
        server.reply(id, &message(TYPE_CONTROL, 0, None));
        let mut send = |command| {
            server
                .request(id, &message(TYPE_CONTROL, command, None))
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            send(0),
            "unsupported: ConvertCurrentObjectToDomain of a domain of count"
        );
        assert_eq!(send(1), "unimplemented count control command 1");
        // QueryPointerBufferSize works on a domain.
        let reply = server.reply(id, &message(TYPE_CONTROL, 3, None));
        assert_eq!(reply[8] & 0xffff, 0x8000);
    }

    /// sm: opens sessions through the context.
    #[test]
    fn a_service_opens_sessions_with_handles() {
        let mut server = TestKernel::new();
        let handle = server
            .sessions
            .open_handle(Box::new(Sm::default()), &mut server.handles)
            .unwrap();
        let sm = server.session(handle);
        let mut register = message(TYPE_REQUEST, 0, None);
        // RegisterClient with a process ID: the special header.
        register[4..8].copy_from_slice(&(10_u32 | 1 << 31).to_le_bytes());
        register[8] = 1;
        register[32..36].copy_from_slice(b"SFCI");
        register[16..20].fill(0);
        server.reply(sm, &register);
        let mut get = [0; MESSAGE_SIZE];
        get[0] = TYPE_REQUEST as u8;
        get[4] = 8;
        get[16..20].copy_from_slice(b"SFCI");
        get[24] = 1;
        get[32..40].copy_from_slice(b"count\0\0\0");
        let reply = server.reply(sm, &get);
        let counter = server.session(reply[3]);
        let reply = server.reply(counter, &message(TYPE_REQUEST, 0, None));
        assert_eq!(reply[8..10], [0, 1]);
    }

    #[test]
    fn ipc_trace_line_names_the_command() {
        let request = |command| Request {
            message_type: 4,
            command,
            ..Request::default()
        };
        let sm = Sm::default();
        assert_eq!(
            ipc_trace_line(&sm, &request(1)),
            "ipc sm: GetServiceHandle (1)"
        );
        assert_eq!(ipc_trace_line(&sm, &request(9)), "ipc sm: ? (9)");
    }

    /// fsp-srv as libnx uses it, through a domain: OpenDataStorage gives
    /// object 2, and IStorage Read writes the RomFS to the receive buffer
    /// in the memory of the client.
    #[test]
    fn a_service_writes_to_the_memory_of_the_client() {
        let folder = crate::romfs::tests::TestFolder::new();
        folder.write("hello.txt", b"Hello, client.");
        let romfs = crate::romfs::RomFs::build(&folder.0).unwrap();
        let mut kernel = TestKernel::new();
        let saves = crate::save_data::Saves::new(Err("no data folder".into()), None);
        crate::fsp::register(&mut kernel.registry, Some(romfs), saves);
        let service = kernel.registry.open("fsp-srv").unwrap();
        let handle = kernel
            .sessions
            .open_handle(service, &mut kernel.handles)
            .unwrap();
        let id = kernel.session(handle);
        kernel.reply(id, &message(TYPE_CONTROL, 0, None));
        let reply = kernel.reply(id, &message(TYPE_REQUEST, 200, Some(1)));
        // One output object, ID 2.
        assert_eq!((reply[4], reply[12]), (1, 2));
        // IStorage Read of 14 bytes at 0x200, the first file, into a
        // receive buffer at 0x8000: one B descriptor, then the domain
        // header at 32, the CMIF header at 48 and the offset and size at
        // 64.
        let mut read = [0; MESSAGE_SIZE];
        let mut put = |offset: usize, value: u32| {
            read[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(0, u32::from(TYPE_REQUEST) | 1 << 24);
        put(4, 15);
        put(8, 0x100);
        put(12, 0x8000);
        put(32, u32::from(DOMAIN_INVOKE) | 32 << 16);
        put(36, 2);
        put(48, u32::from_le_bytes(*b"SFCI"));
        put(64, 0x200);
        put(72, 14);
        let reply = kernel.reply(id, &read);
        // The Result in the CMIF output header at 32.
        assert_eq!(reply[10], 0);
        assert_eq!(
            *kernel.memory.writes.borrow(),
            [(0x8000, b"Hello, client.".to_vec())]
        );
    }
}
