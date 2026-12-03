// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The add-on content service of applications, "aoc:u"
//! (IAddOnContentManager on the Switchbrew NS_services page).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// aoc:u (IAddOnContentManager).
#[derive(Default)]
pub struct AddOnContentManager;

impl AddOnContentManager {
    /// CountAddOnContent (2): takes the PID of the client and gives the u32
    /// number of the add-on contents of its application (Switchbrew
    /// NS_services; Eden addon_content_manager.cpp). Smac has no add-on
    /// content, so it gives 0.
    fn count_add_on_content(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: 0_u32.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// CheckAddOnContentMountStatus (50): fails if mounted add-on content
    /// is no longer there. Smac has no add-on content, so nothing mounted
    /// fails, and it gives success, as Eden does
    /// (addon_content_manager.cpp).
    fn check_add_on_content_mount_status(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for AddOnContentManager {
    const NAME: &'static str = "aoc:u";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 2,
            name: "CountAddOnContent",
            handler: AddOnContentManager::count_add_on_content,
        },
        Command {
            id: 50,
            name: "CheckAddOnContentMountStatus",
            handler: AddOnContentManager::check_add_on_content_mount_status,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    #[test]
    fn there_is_no_add_on_content() {
        let request = Request {
            message_type: 4,
            command: 2,
            pid: Some(0x51),
            ..Request::default()
        };
        let reply = Session::invoke(
            &mut AddOnContentManager,
            &mut TestContext::default(),
            &request,
        )
        .unwrap();
        assert_eq!(reply.data, 0_u32.to_le_bytes());
    }

    #[test]
    fn no_add_on_content_is_missing() {
        let request = Request {
            message_type: 4,
            command: 50,
            ..Request::default()
        };
        let reply = Session::invoke(
            &mut AddOnContentManager,
            &mut TestContext::default(),
            &request,
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
    }
}
