// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The network service discovery services, "nsd:a" and "nsd:u" (IManager
//! on the Switchbrew NSD_services page). Smac gives the guest no network
//! (nifm.rs). The answers are those of Eden (src/core/hle/service/sockets/
//! nsd.cpp): the environment "lp1", and a name resolves to itself.

use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// The names of the services: `Manager<N>` is `NAMES[N]`.
pub const NAMES: [&str; 2] = ["nsd:a", "nsd:u"];

/// The size of an Fqdn, a NUL-terminated string (Switchbrew NSD_services;
/// Eden nsd.cpp).
const FQDN_SIZE: usize = 0x100;

/// The environment identifier of the retail consoles, a string of 8 bytes
/// (Switchbrew NSD_services, EnvironmentIdentifier; Eden nsd.cpp).
const ENVIRONMENT_IDENTIFIER: [u8; 8] = *b"lp1\0\0\0\0\0";

/// The name does not fit an Fqdn: ResultOverflow of Eden (nsd.cpp), module
/// 141, description 6.
const RESULT_OVERFLOW: u32 = 6 << 9 | 141;

/// One of the services of `NAMES` (IManager).
#[derive(Default)]
pub struct Manager<const N: usize>;

/// Writes `bytes` to the output buffer of `command`, an auto-select buffer
/// (type 0x16).
fn write_output(
    command: &str,
    context: &mut dyn Context,
    request: &Request,
    bytes: &[u8],
) -> Result<(), Error> {
    let buffer = auto_select(&request.receives, &request.receive_list, 0)
        .filter(|buffer| buffer.size >= bytes.len() as u64)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "nsd {command} without an output buffer of {:#x} bytes",
                bytes.len()
            ))
        })?;
    context.write(buffer.address, bytes)
}

/// The Fqdn that Resolve and ResolveEx give for the name in the input
/// buffer (type 0x15): the name, as Eden gives it (nsd.cpp, ResolveImpl).
/// `None` if it does not fit.
fn resolve(
    command: &str,
    context: &mut dyn Context,
    request: &Request,
) -> Result<Option<[u8; FQDN_SIZE]>, Error> {
    let buffer = auto_select(&request.sends, &request.pointers, 0)
        .ok_or_else(|| Error::Unsupported(format!("nsd {command} without an input buffer")))?;
    let mut name = vec![0; (buffer.size as usize).min(FQDN_SIZE)];
    context.read(buffer.address, &mut name)?;
    let length = name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len());
    if length >= FQDN_SIZE {
        return Ok(None);
    }
    let mut fqdn = [0; FQDN_SIZE];
    fqdn[..length].copy_from_slice(&name[..length]);
    Ok(Some(fqdn))
}

impl<const N: usize> Manager<N> {
    /// GetEnvironmentIdentifier (11): writes the EnvironmentIdentifier to an
    /// output buffer.
    fn environment_identifier(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        write_output(
            "GetEnvironmentIdentifier",
            context,
            request,
            &ENVIRONMENT_IDENTIFIER,
        )?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Resolve (20): takes a name in an input buffer and writes its Fqdn to
    /// an output buffer.
    fn resolve(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let Some(fqdn) = resolve("Resolve", context, request)? else {
            return Ok(Reply::with_result(RESULT_OVERFLOW));
        };
        write_output("Resolve", context, request, &fqdn)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// ResolveEx (21): as Resolve, and also gives the Result of the
    /// resolution in the output data (Switchbrew NSD_services; Eden
    /// nsd.cpp).
    fn resolve_ex(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let Some(fqdn) = resolve("ResolveEx", context, request)? else {
            return Ok(Reply::with_result(RESULT_OVERFLOW));
        };
        write_output("ResolveEx", context, request, &fqdn)?;
        Ok(Reply {
            data: RESULT_SUCCESS.to_le_bytes().to_vec(),
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }
}

impl<const N: usize> Service for Manager<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 11,
            name: "GetEnvironmentIdentifier",
            handler: Self::environment_identifier,
        },
        Command {
            id: 20,
            name: "Resolve",
            handler: Self::resolve,
        },
        Command {
            id: 21,
            name: "ResolveEx",
            handler: Self::resolve_ex,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    /// A request of `command` with an input buffer at 0x1000 and an output
    /// buffer at 0x8000, both of `FQDN_SIZE` bytes.
    fn request(command: u32) -> Request {
        Request {
            message_type: 4,
            command,
            sends: vec![Buffer {
                address: 0x1000,
                size: FQDN_SIZE as u64,
            }],
            receives: vec![Buffer {
                address: 0x8000,
                size: FQDN_SIZE as u64,
            }],
            ..Request::default()
        }
    }

    /// A context whose input buffer holds `name`.
    fn context(name: &[u8]) -> TestContext {
        let mut input = name.to_vec();
        input.resize(FQDN_SIZE, 0);
        TestContext {
            regions: vec![(0x1000, input), (0x8000, vec![0xaa; FQDN_SIZE])],
            ..TestContext::default()
        }
    }

    #[test]
    fn the_environment_is_lp1() {
        let mut context = context(b"");
        let reply = Manager::<1>.invoke(&mut context, &request(11)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.regions[1].1[..8], *b"lp1\0\0\0\0\0");
    }

    /// Resolve and ResolveEx give the name itself; ResolveEx also gives
    /// the Result of the resolution.
    #[test]
    fn a_name_resolves_to_itself() {
        for (command, data) in [
            (20, Vec::new()),
            (21, RESULT_SUCCESS.to_le_bytes().to_vec()),
        ] {
            let mut context = context(b"example.com\0");
            let reply = Manager::<0>
                .invoke(&mut context, &request(command))
                .unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            assert_eq!(reply.data, data);
            let output = &context.regions[1].1;
            assert_eq!(output[..12], *b"example.com\0");
            assert!(output[12..].iter().all(|&byte| byte == 0));
        }
    }

    /// A name with no NUL in the Fqdn size gives ResultOverflow.
    #[test]
    fn a_long_name_overflows() {
        let mut context = context(&[b'a'; FQDN_SIZE]);
        let reply = Manager::<1>.invoke(&mut context, &request(20)).unwrap();
        assert_eq!(reply.result, RESULT_OVERFLOW);
    }
}
