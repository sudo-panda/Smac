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
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 50,
        name: "CheckAddOnContentMountStatus",
        handler: AddOnContentManager::check_add_on_content_mount_status,
    }];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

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
