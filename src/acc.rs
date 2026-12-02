// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The account service of applications, "acc:u0"
//! (IAccountServiceForApplication on the Switchbrew Account_services page).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// acc:u0 (IAccountServiceForApplication).
#[derive(Default)]
pub struct AccountServiceForApplication;

impl AccountServiceForApplication {
    /// IsUserAccountSwitchLocked (150, [6.0.0+]): a u8 bool. Eden reads it
    /// from the NACP of the application, and gives false without a NACP
    /// (acc.cpp). Smac loads no NACP, so it gives false.
    fn is_user_account_switch_locked(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![0],
            ..Reply::default()
        })
    }

    /// InitializeApplicationInfoV2 (160). Switchbrew lists it in the table
    /// of acc:e without its arguments; InitializeApplicationInfo (140)
    /// "takes a PID and an input u64 pid_placeholder, no output", and the
    /// process calls one of them when it starts. Eden gives success and no
    /// output, and does not read the input (acc.cpp,
    /// InitializeApplicationInfoV2). Smac has one application, so it has
    /// nothing to keep, and gives the same.
    fn initialize_application_info_v2(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for AccountServiceForApplication {
    const NAME: &'static str = "acc:u0";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 150,
            name: "IsUserAccountSwitchLocked",
            handler: AccountServiceForApplication::is_user_account_switch_locked,
        },
        Command {
            id: 160,
            name: "InitializeApplicationInfoV2",
            handler: AccountServiceForApplication::initialize_application_info_v2,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    fn request(command: u32) -> Request {
        Request {
            message_type: 4,
            command,
            ..Request::default()
        }
    }

    #[test]
    fn the_application_info_initializes() {
        let mut context = TestContext::default();
        let mut acc = AccountServiceForApplication;
        let reply = Session::invoke(&mut acc, &mut context, &request(160)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(Session::invoke(&mut acc, &mut context, &request(140)).is_err());
    }

    #[test]
    fn the_user_account_switch_is_not_locked() {
        let mut context = TestContext::default();
        let reply = Session::invoke(
            &mut AccountServiceForApplication,
            &mut context,
            &request(150),
        )
        .unwrap();
        assert_eq!(reply.data, [0]);
    }
}
