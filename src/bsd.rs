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
//! They answer as Eden in its airplane mode, the mode whose values nifm.rs
//! gives: a socket that needs a connection fails with ENOTCONN, and other
//! sockets exist but send and receive nothing. The errno values are those
//! of Linux, as in Eden (sockets.h, Errno) and Ryujinx (LinuxError.cs).

use std::sync::{Arc, Mutex, PoisonError};

use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service, undocumented};

/// The names of the services: `Client<N>` is `NAMES[N]`.
pub const NAMES: [&str; 2] = ["bsd:s", "bsd:u"];

/// The Linux errno ENOTCONN (Eden sockets.h, Errno::NOTCONN).
const ENOTCONN: u32 = 107;

/// The Linux errno EBADF (Eden sockets.h, Errno::BADF).
const EBADF: u32 = 9;

/// The Linux errno EMFILE (Eden sockets.h, Errno::MFILE).
const EMFILE: u32 = 24;

/// The number of file descriptors of a process (Eden bsd.h, MAX_FD).
const MAX_FD: usize = 128;

/// The PollEvents POLLIN, POLLOUT and POLLNVAL (Eden sockets.h,
/// PollEvents).
const POLLIN: u16 = 1;
const POLLOUT: u16 = 4;
const POLLNVAL: u16 = 0x20;

/// The largest counter of an eventfd (Lichii sockets/bsd.cpp,
/// EventFdState::MAX_COUNTER).
const EVENT_FD_MAX: u64 = 0xffff_ffff_ffff_fffe;

/// The EventFdFlags: EFD_SEMAPHORE and EFD_NONBLOCK (Lichii
/// sockets/bsd.cpp, EventFdState).
const EFD_SEMAPHORE: u32 = 1;
const EFD_NONBLOCK: u32 = 4;

/// The domains AF_INET (Eden sockets.h, Domain::INET) and AF_INET6, the
/// value of FreeBSD (Lichii sockets.h, Domain::INET6).
const DOMAINS: [u32; 2] = [2, 28];

/// The socket types SOCK_STREAM and SOCK_DGRAM (Eden sockets.h, Type).
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;

/// A flag of the socket type that Eden removes and does not name
/// (bsd.cpp, SocketImpl). It is SOCK_NONBLOCK in FreeBSD sys/socket.h.
const SOCK_NONBLOCK: u32 = 0x2000_0000;

/// The protocols IP (the default of the type), TCP and UDP (Eden
/// sockets.h, Protocol).
const PROTOCOLS: [u32; 3] = [0, 6, 17];

/// What a file descriptor of the guest holds.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
enum Descriptor {
    /// A socket, with no host socket.
    Socket { kind: u32, protocol: u32 },
    /// An eventfd: its counter and its EventFdFlags (1 semaphore, 4
    /// nonblocking; Lichii sockets/bsd.cpp, EventFdState).
    EventFd { counter: u64, flags: u32 },
}

/// The file descriptors of the process, which all sessions share: slot
/// `n` is file descriptor `n`.
type Sockets = Arc<Mutex<Vec<Option<Descriptor>>>>;

/// Puts `descriptor` in the lowest free slot of `sockets`, as Eden does
/// (FindFreeFileDescriptorHandle), and gives the reply: the file
/// descriptor, or -1 and EMFILE.
fn open(sockets: &Sockets, descriptor: Descriptor) -> Reply {
    let mut sockets = sockets.lock().unwrap_or_else(PoisonError::into_inner);
    let fd = match sockets.iter().position(Option::is_none) {
        Some(fd) => fd,
        None if sockets.len() < MAX_FD => {
            sockets.push(None);
            sockets.len() - 1
        }
        None => return result(-1, EMFILE),
    };
    sockets[fd] = Some(descriptor);
    result(fd as i32, 0)
}

/// Adds the services of `NAMES`, which share their file descriptors.
pub fn register(registry: &mut crate::service::Registry) {
    let sockets = Sockets::default();
    let system = sockets.clone();
    registry.register_with(move || Client::<0> {
        sockets: system.clone(),
    });
    registry.register_with(move || Client::<1> {
        sockets: sockets.clone(),
    });
}

/// The reply of a call that gives an s32 return value and a u32 errno.
fn result(value: i32, errno: u32) -> Reply {
    let mut data = value.to_le_bytes().to_vec();
    data.extend_from_slice(&errno.to_le_bytes());
    Reply {
        data,
        ..Reply::with_result(RESULT_SUCCESS)
    }
}

/// One of the services of `NAMES` (IClient).
pub struct Client<const N: usize> {
    sockets: Sockets,
}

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

    /// Socket (2): takes a u32 domain, type and protocol, and gives an s32
    /// file descriptor and a u32 errno (Switchbrew Sockets_services; libnx
    /// bsd.c, bsdSocket). The lowest free file descriptor, as in Eden
    /// (FindFreeFileDescriptorHandle). Eden in airplane mode gives -1 and
    /// ENOTCONN for a stream socket (bsd.cpp, SocketImpl).
    fn socket(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let word = |at| request.bytes::<4>(at).map(u32::from_le_bytes);
        let (Some(domain), Some(kind), Some(protocol)) = (word(0), word(4), word(8)) else {
            return Err(Error::Unsupported(format!(
                "bsd Socket with {} bytes of input",
                request.data.len()
            )));
        };
        let base = kind & !SOCK_NONBLOCK;
        if !DOMAINS.contains(&domain)
            || !matches!(base, SOCK_STREAM | SOCK_DGRAM)
            || !PROTOCOLS.contains(&protocol)
        {
            return Err(Error::Unsupported(format!(
                "bsd Socket of the domain {domain}, the type {kind:#x} and the protocol {protocol}"
            )));
        }
        if base == SOCK_STREAM {
            return Ok(result(-1, ENOTCONN));
        }
        Ok(open(&self.sockets, Descriptor::Socket { kind, protocol }))
    }

    /// EventFd (31, [7.0.0+]): takes the u32 EventFdFlags and then, at its
    /// 8-byte alignment, the u64 initial value, as Lichii reads them
    /// (sockets/bsd.cpp, EventFd), and gives an s32 file descriptor and a
    /// u32 errno. Switchbrew gives no layout, and the stub of Eden reads
    /// the u64 first; Lichii says that the flags come first in the
    /// request.
    /// Flags that are not known have no effect, with a warning, as Lichii
    /// ignores them (EventFdImpl).
    fn event_fd(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let (Some(flags), Some(counter)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<8>(8).map(u64::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "bsd EventFd with {} bytes of input",
                request.data.len()
            )));
        };
        let unknown = flags & !(EFD_SEMAPHORE | EFD_NONBLOCK);
        if unknown != 0 {
            context.warn(format!(
                "bsd EventFd with the unknown flags {unknown:#x}; Smac ignores them, as Lichii \
                 does"
            ));
        }
        Ok(open(&self.sockets, Descriptor::EventFd { counter, flags }))
    }

    /// Poll (6): takes an s32 count of PollFDs (an s32 fd, a u16 events
    /// and a u16 revents) and an s32 timeout in milliseconds, the PollFDs in
    /// an input buffer (type 0x21), and writes them with their revents to
    /// an output buffer (type 0x22). Gives the s32 count of PollFDs with
    /// revents, or -1 and errno 0 for a count that is not positive, and a
    /// u32 errno (Switchbrew Sockets_services; Eden bsd.cpp, PollImpl).
    /// Sockets of Smac can always send and never receive. An eventfd can be
    /// read while its counter is not 0, and written while it is below its
    /// largest value. A file descriptor that is not open gives POLLNVAL.
    /// Smac cannot keep a request waiting, so a poll that would wait
    /// gives 0 at once, as if its timeout passed.
    fn poll(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let Some(count) = request.bytes::<4>(0).map(i32::from_le_bytes) else {
            return Err(Error::Unsupported(format!(
                "bsd Poll with {} bytes of input",
                request.data.len()
            )));
        };
        if count <= 0 {
            return Ok(result(-1, 0));
        }
        let size = count as usize * 8;
        let input = auto_select(&request.sends, &request.pointers, 0);
        let output = auto_select(&request.receives, &request.receive_list, 0);
        let (Some(input), Some(output)) = (input, output) else {
            return Err(Error::Unsupported("bsd Poll without its buffers".into()));
        };
        if input.size < size as u64 || output.size < size as u64 {
            return Err(Error::Unsupported(format!(
                "bsd Poll of {count} PollFDs with buffers of {:#x} and {:#x} bytes",
                input.size, output.size
            )));
        }
        let mut fds = vec![0; size];
        context.read(input.address, &mut fds)?;
        let sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ready = 0;
        for fd in fds.as_chunks_mut::<8>().0 {
            let number = i32::from_le_bytes(fd[0..4].try_into().unwrap());
            let events = u16::from_le_bytes([fd[4], fd[5]]);
            let descriptor = usize::try_from(number)
                .ok()
                .and_then(|number| sockets.get(number).copied().flatten());
            let revents = match descriptor {
                None => POLLNVAL,
                Some(Descriptor::Socket { .. }) => events & POLLOUT,
                Some(Descriptor::EventFd { counter, .. }) => {
                    let readable = if counter > 0 { POLLIN } else { 0 };
                    let writable = if counter < EVENT_FD_MAX { POLLOUT } else { 0 };
                    events & (readable | writable)
                }
            };
            fd[6..8].copy_from_slice(&revents.to_le_bytes());
            ready += i32::from(revents != 0);
        }
        drop(sockets);
        context.write(output.address, &fds)?;
        Ok(result(ready, 0))
    }

    /// Close (26): takes an s32 file descriptor, and gives an s32 of 0 and
    /// errno 0, or -1 and EBADF for a file descriptor that is not open
    /// (Switchbrew Sockets_services; Eden bsd.cpp, CloseImpl).
    fn close(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let Some(fd) = request.bytes::<4>(0).map(i32::from_le_bytes) else {
            return Err(Error::Unsupported(format!(
                "bsd Close with {} bytes of input",
                request.data.len()
            )));
        };
        let mut sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = usize::try_from(fd)
            .ok()
            .and_then(|fd| sockets.get_mut(fd))
            .filter(|slot| slot.is_some());
        Ok(match slot {
            Some(slot) => {
                *slot = None;
                result(0, 0)
            }
            None => result(-1, EBADF),
        })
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
            id: 2,
            name: "Socket",
            handler: Self::socket,
        },
        Command {
            id: 6,
            name: "Poll",
            handler: Self::poll,
        },
        Command {
            id: 26,
            name: "Close",
            handler: Self::close,
        },
        Command {
            id: 31,
            name: "EventFd",
            handler: Self::event_fd,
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
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    fn client<const N: usize>() -> Client<N> {
        Client {
            sockets: Sockets::default(),
        }
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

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
        let reply = client::<1>()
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
            &mut client::<0>() as &mut dyn Session,
            &mut client::<1>() as &mut dyn Session,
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

    /// A datagram socket takes the lowest free file descriptor, for IPv4
    /// and IPv6, with SOCK_NONBLOCK or not. A stream socket gives -1 and
    /// ENOTCONN, as Eden in airplane mode. Both services share the file
    /// descriptors.
    #[test]
    fn sockets_take_the_lowest_free_file_descriptors() {
        let mut context = TestContext::default();
        let mut system = client::<0>();
        let mut user = Client::<1> {
            sockets: system.sockets.clone(),
        };
        let reply = system
            .invoke(&mut context, &request(2, words(&[2, 2, 17])))
            .unwrap();
        assert_eq!(reply.data, words(&[0, 0]));
        let reply = user
            .invoke(&mut context, &request(2, words(&[28, 0x2000_0002, 0])))
            .unwrap();
        assert_eq!(reply.data, words(&[1, 0]));
        let reply = user
            .invoke(&mut context, &request(2, words(&[2, 1, 6])))
            .unwrap();
        assert_eq!(reply.data, words(&[u32::MAX, ENOTCONN]));
    }

    /// A domain, type or protocol that Smac does not know gives an error
    /// that names it.
    #[test]
    fn an_unknown_socket_kind_is_unsupported() {
        let mut context = TestContext::default();
        for kind in [[1, 2, 17], [2, 3, 0], [2, 2, 255]] {
            let error = client::<1>()
                .invoke(&mut context, &request(2, words(&kind)))
                .unwrap_err();
            assert!(error.to_string().contains("bsd Socket of the domain"));
        }
    }

    /// Close frees a file descriptor, which the next socket takes again; a
    /// file descriptor that is not open gives -1 and EBADF.
    #[test]
    fn close_frees_a_file_descriptor() {
        let mut context = TestContext::default();
        let mut user = client::<1>();
        for _ in 0..2 {
            user.invoke(&mut context, &request(2, words(&[2, 2, 0])))
                .unwrap();
        }
        let reply = user
            .invoke(&mut context, &request(26, words(&[0])))
            .unwrap();
        assert_eq!(reply.data, words(&[0, 0]));
        for fd in [0, 2, u32::MAX] {
            let reply = user
                .invoke(&mut context, &request(26, words(&[fd])))
                .unwrap();
            assert_eq!(reply.data, words(&[u32::MAX, EBADF]));
        }
        let reply = user
            .invoke(&mut context, &request(2, words(&[2, 2, 0])))
            .unwrap();
        assert_eq!(reply.data, words(&[0, 0]));
    }

    /// EventFd takes the flags, then the initial value at offset 8, and
    /// gives the lowest free file descriptor; unknown flags give a warning.
    #[test]
    fn event_fd_opens_a_file_descriptor() {
        let mut context = TestContext::default();
        let mut user = client::<1>();
        for (flags, fd) in [(EFD_SEMAPHORE | EFD_NONBLOCK, 0), (0x80, 1)] {
            let mut data = words(&[flags, 0]);
            data.extend(5u64.to_le_bytes());
            let reply = user.invoke(&mut context, &request(31, data)).unwrap();
            assert_eq!(reply.data, words(&[fd, 0]));
        }
        assert_eq!(context.warnings.len(), 1);
        let sockets = user.sockets.lock().unwrap();
        assert!(matches!(
            sockets[0],
            Some(Descriptor::EventFd {
                counter: 5,
                flags: 5
            })
        ));
    }

    /// Poll gives each PollFD its revents: a socket can send and not
    /// receive, an eventfd can be read while its counter is not 0, and a
    /// file descriptor that is not open gives POLLNVAL. A count that is
    /// not positive gives -1.
    #[test]
    fn poll_gives_the_revents_of_each_file_descriptor() {
        let mut user = client::<1>();
        let mut context = TestContext::default();
        user.invoke(&mut context, &request(2, words(&[2, 2, 0])))
            .unwrap();
        for counter in [0u64, 3] {
            let mut data = words(&[0, 0]);
            data.extend(counter.to_le_bytes());
            user.invoke(&mut context, &request(31, data)).unwrap();
        }
        let both = u32::from(POLLIN | POLLOUT);
        let fds = words(&[0, both, 1, both, 2, u32::from(POLLIN), 7, u32::from(POLLIN)]);
        let mut context = TestContext {
            regions: vec![(0x1000, fds), (0x8000, vec![0xaa; 0x20])],
            ..TestContext::default()
        };
        let poll = Request {
            sends: vec![Buffer {
                address: 0x1000,
                size: 0x20,
            }],
            receives: vec![Buffer {
                address: 0x8000,
                size: 0x20,
            }],
            ..request(6, words(&[4, 0]))
        };
        let reply = user.invoke(&mut context, &poll).unwrap();
        assert_eq!(reply.data, words(&[4, 0]));
        let revents = |events: u16, revents: u16| u32::from(events) | u32::from(revents) << 16;
        assert_eq!(
            context.regions[1].1,
            words(&[
                0,
                revents(POLLIN | POLLOUT, POLLOUT),
                1,
                revents(POLLIN | POLLOUT, POLLOUT),
                2,
                revents(POLLIN, POLLIN),
                7,
                revents(POLLIN, POLLNVAL),
            ])
        );
        let reply = user
            .invoke(&mut context, &request(6, words(&[0, 0])))
            .unwrap();
        assert_eq!(reply.data, words(&[u32::MAX, 0]));
    }
}
