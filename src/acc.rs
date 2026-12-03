// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The account service of applications, "acc:u0"
//! (IAccountServiceForApplication on the Switchbrew Account_services page).

use crate::account::Account;
use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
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
    /// GetProfile (5): takes a user ID and gives an IProfile (Switchbrew
    /// Account_services; libnx acc.c, accountGetProfile).
    fn get_profile(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        user_id(&self.account, request, "GetProfile")?;
        context.output_object(Box::new(Profile {
            account: self.account.clone(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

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
            id: 5,
            name: "GetProfile",
            handler: AccountServiceForApplication::get_profile,
        },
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

/// The size of AccountUserData (libnx acc.h).
const USER_DATA_SIZE: usize = 0x80;

/// IProfile (Switchbrew Account_services): the profile of the user of the
/// console.
pub struct Profile {
    account: Account,
}

impl Profile {
    /// The AccountProfileBase (libnx acc.h): the user ID, the u64 time of
    /// the last edit, and the nickname of 0x20 bytes. Smac keeps no time of
    /// edit, and gives 0.
    fn base(&self) -> Vec<u8> {
        let user = self.account.user();
        let mut base = user.uid.to_vec();
        base.extend(0_u64.to_le_bytes());
        let mut nickname = [0; 0x20];
        nickname[..user.nickname.len()].copy_from_slice(user.nickname.as_bytes());
        base.extend(nickname);
        base
    }

    /// Get (0): the AccountProfileBase, and the AccountUserData in the
    /// output buffer (libnx accountProfileGet): zeros, an icon of the Mii
    /// kind with no Mii.
    fn get(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        if let Some(buffer) = auto_select(&request.receives, &request.receive_list, 0) {
            let size = (buffer.size as usize).min(USER_DATA_SIZE);
            context.write(buffer.address, &vec![0; size])?;
        }
        Ok(Reply {
            data: self.base(),
            ..Reply::default()
        })
    }

    /// GetBase (1): the AccountProfileBase.
    fn get_base(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: self.base(),
            ..Reply::default()
        })
    }

    /// GetImageSize (10): the u32 size of the JPEG image of the user.
    fn get_image_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: (user_image().len() as u32).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// LoadImage (11): the JPEG image of the user in the output buffer, as
    /// much as fits, and its u32 size.
    fn load_image(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let image = user_image();
        if let Some(buffer) = auto_select(&request.receives, &request.receive_list, 0) {
            let size = (buffer.size as usize).min(image.len());
            context.write(buffer.address, &image[..size])?;
        }
        Ok(Reply {
            data: (image.len() as u32).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

impl Service for Profile {
    const NAME: &'static str = "IProfile";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Get",
            handler: Profile::get,
        },
        Command {
            id: 1,
            name: "GetBase",
            handler: Profile::get_base,
        },
        Command {
            id: 10,
            name: "GetImageSize",
            handler: Profile::get_image_size,
        },
        Command {
            id: 11,
            name: "LoadImage",
            handler: Profile::load_image,
        },
    ];
}

/// The image of the user: a baseline JPEG (ITU-T T.81) of 8 by 8 gray
/// pixels that Smac makes, since it uses no firmware data. One component,
/// a quantization table of ones, and Huffman tables with one code each:
/// the DC difference category 0 and the AC end of block, both the code
/// "0". The entropy data is those two codes, padded with ones.
fn user_image() -> Vec<u8> {
    let mut jpeg = vec![0xff, 0xd8];
    // DQT: table 0, 8-bit values.
    jpeg.extend([0xff, 0xdb, 0x00, 0x43, 0x00]);
    jpeg.extend([1; 64]);
    // SOF0: 8-bit samples, 8 by 8, one component with table 0.
    jpeg.extend([0xff, 0xc0, 0x00, 0x0b, 8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
    // DHT: the DC table 0, then the AC table 0, each with one code of
    // length 1 for the symbol 0.
    for class in [0x00, 0x10] {
        jpeg.extend([0xff, 0xc4, 0x00, 0x14, class, 1]);
        jpeg.extend([0; 15]);
        jpeg.push(0);
    }
    // SOS: one component with tables 0 and 0, the spectrum 0 to 63.
    jpeg.extend([0xff, 0xda, 0x00, 0x08, 1, 1, 0x00, 0, 63, 0]);
    jpeg.push(0b0011_1111);
    jpeg.extend([0xff, 0xd9]);
    jpeg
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
    /// The profile of the user gives the nickname and a JPEG image.
    #[test]
    fn the_profile_is_that_of_the_user() {
        let mut context = TestContext::default();
        let mut acc = AccountServiceForApplication::default();
        let uid = crate::account::User::default().uid;
        let get = Request {
            data: uid.to_vec(),
            ..request(5)
        };
        Session::invoke(&mut acc, &mut context, &get).unwrap();
        let mut profile = context.objects.remove(0);
        let base = profile.invoke(&mut context, &request(1)).unwrap().data;
        assert_eq!(base.len(), 0x38);
        assert_eq!(base[..16], uid);
        assert_eq!(&base[0x18..0x1c], b"Smac");
        let size = profile.invoke(&mut context, &request(10)).unwrap().data;
        let image = user_image();
        assert_eq!(size, (image.len() as u32).to_le_bytes());
        assert_eq!(image[..2], [0xff, 0xd8]);
        assert_eq!(image[image.len() - 2..], [0xff, 0xd9]);
        assert!(
            Session::invoke(
                &mut acc,
                &mut context,
                &Request {
                    data: vec![9; 16],
                    ..request(5)
                }
            )
            .is_err()
        );
    }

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
