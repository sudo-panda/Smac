// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The account service of applications, "acc:u0"
//! (IAccountServiceForApplication on the Switchbrew Account_services page).

use crate::account::Account;
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Registry, Service};

/// acc:u0 (IAccountServiceForApplication), with the user of the console.
#[derive(Default)]
pub struct AccountServiceForApplication {
    account: Account,
}

/// Adds acc:u0 to `registry`, with the user of `account`.
pub fn register(registry: &mut Registry, account: &Account) {
    let account = account.clone();
    registry.register_with(move || AccountServiceForApplication {
        account: account.clone(),
    });
}

/// The user ID at the start of the input of `request`, a request of
/// `command`, if it is the user of `account`.
fn user_id(account: &Account, request: &Request, command: &str) -> Result<[u8; 16], Error> {
    let uid = request.bytes::<16>(0).ok_or_else(|| {
        Error::Unsupported(format!(
            "acc:u0 {command} with {} bytes of input, not 16",
            request.data.len()
        ))
    })?;
    if uid != account.user().uid {
        return Err(Error::Unsupported(format!(
            "acc:u0 {command} of the user {uid:02x?}, which is not the user of the console"
        )));
    }
    Ok(uid)
}

impl AccountServiceForApplication {
    /// GetBaasAccountManagerForApplication (101): takes a user ID and gives
    /// an IManagerForApplication (Switchbrew Account_services). Eden does not
    /// read the user ID (acc.cpp). Smac gives an error for a user ID that is
    /// not the user of the console, since no public source gives the Result
    /// of the console for it.
    fn get_baas_account_manager_for_application(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        user_id(
            &self.account,
            request,
            "GetBaasAccountManagerForApplication",
        )?;
        context.output_object(Box::new(ManagerForApplication));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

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
            id: 101,
            name: "GetBaasAccountManagerForApplication",
            handler: AccountServiceForApplication::get_baas_account_manager_for_application,
        },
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

/// IManagerForApplication (Switchbrew Account_services): the network
/// service account of a user.
pub struct ManagerForApplication;

impl Service for ManagerForApplication {
    const NAME: &'static str = "IManagerForApplication";
    const COMMANDS: &'static [Command<Self>] = &[];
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
        let mut acc = AccountServiceForApplication::default();
        let reply = Session::invoke(&mut acc, &mut context, &request(160)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(Session::invoke(&mut acc, &mut context, &request(140)).is_err());
    }

    /// The manager of the user of the console, and an error for another
    /// user.
    #[test]
    fn the_baas_manager_is_that_of_the_user() {
        let mut context = TestContext::default();
        let mut acc = AccountServiceForApplication::default();
        let manager = |uid: [u8; 16]| Request {
            data: uid.to_vec(),
            ..request(101)
        };
        let uid = crate::account::User::default().uid;
        let reply = Session::invoke(&mut acc, &mut context, &manager(uid)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.objects[0].service_name(), "IManagerForApplication");
        assert!(Session::invoke(&mut acc, &mut context, &manager([9; 16])).is_err());
    }

    #[test]
    fn the_user_account_switch_is_not_locked() {
        let mut context = TestContext::default();
        let reply = Session::invoke(
            &mut AccountServiceForApplication::default(),
            &mut context,
            &request(150),
        )
        .unwrap();
        assert_eq!(reply.data, [0]);
    }
}
