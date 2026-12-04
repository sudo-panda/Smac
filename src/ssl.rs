// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The SSL services, "ssl" and "ssl:s" (ISslService on the Switchbrew
//! SSL_services page). Smac gives the guest no network (nifm.rs), so the
//! services make no connections.

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// The names of the services: `SslService<N>` is `NAMES[N]`.
pub const NAMES: [&str; 2] = ["ssl", "ssl:s"];

/// One of the services of `NAMES` (ISslService).
#[derive(Default)]
pub struct SslService<const N: usize>;

impl<const N: usize> SslService<N> {
    /// SetInterfaceVersion (5): takes a u32 version (Switchbrew
    /// SSL_services; libnx ssl.c, sslSetInterfaceVersion). Success without
    /// output, as Eden gives (src/core/hle/service/ssl/ssl.cpp).
    fn set_interface_version(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl<const N: usize> Service for SslService<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 5,
        name: "SetInterfaceVersion",
        handler: Self::set_interface_version,
    }];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    /// SetInterfaceVersion succeeds on both services.
    #[test]
    fn set_interface_version_succeeds() {
        let request = Request {
            message_type: 4,
            command: 5,
            data: 3u32.to_le_bytes().to_vec(),
            ..Request::default()
        };
        let mut context = TestContext::default();
        for service in [
            &mut SslService::<0> as &mut dyn Session,
            &mut SslService::<1> as &mut dyn Session,
        ] {
            let reply = service.invoke(&mut context, &request).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
    }
}
