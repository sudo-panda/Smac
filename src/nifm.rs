// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The network interface services, "nifm:a", "nifm:s" and "nifm:u"
//! (IStaticService on the Switchbrew Network_Interface_services page).
//! Eden and Ryujinx give the three services the same commands, and so does
//! Smac.
//!
//! Smac gives the guest no network. The services answer as a console that
//! is offline: no network interface and no access point. The values are
//! those of Eden with no network interface and with its default airplane
//! mode (src/core/hle/service/nifm/nifm.cpp; src/common/settings.h, where
//! airplane_mode is true). Lichii and Eglantine give the same values when
//! their online play is off.

use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{
    Command, Context, STUB_REPLY_ZEROED_SIZE, Service, undocumented, undocumented_from,
};

/// The names of the services: `StaticService<N>` is `NAMES[N]`.
pub const NAMES: [&str; 3] = ["nifm:a", "nifm:s", "nifm:u"];

/// The request waits for a connection: ResultPendingConnection of Eden
/// (nifm.cpp), which GetResult gives for a request on hold. Switchbrew
/// Error_codes does not list it.
pub const RESULT_PENDING_CONNECTION: u32 = 111 << 9 | 110;

/// "Request failed, WiFi turned off" (Switchbrew Error_codes, 2110-1111):
/// ResultNetworkCommunicationDisabled of Eden (nifm.cpp), which GetResult
/// gives for a request that is not on hold when the console has no
/// network.
pub const RESULT_NETWORK_COMMUNICATION_DISABLED: u32 = 1111 << 9 | 110;

/// The RequestState of a request that is not submitted, or that failed
/// (Switchbrew Network_Interface_services: 1, Free; Eden nifm.cpp:
/// NotSubmitted and Invalid).
const REQUEST_STATE_FREE: u32 = 1;

/// The RequestState of a submitted request that waits (Switchbrew
/// Network_Interface_services: 2, OnHold).
const REQUEST_STATE_ON_HOLD: u32 = 2;

/// The ClientId that GetClientId gives, a struct of 4 bytes (Switchbrew
/// Network_Interface_services). It is 1 in Eden (nifm.cpp, GetClientId),
/// because a client ID of 0 is not valid: the wrapper of the official
/// software gives 0 on an error (Switchbrew).
const CLIENT_ID: u32 = 1;

/// The size of an SfNetworkProfileData (libnx nifm.h,
/// NifmSfNetworkProfileData; Eden nifm.cpp).
const NETWORK_PROFILE_DATA_SIZE: usize = 0x17c;

/// The size of an IpAddressSetting and a DnsSetting, the output of
/// GetCurrentIpConfigInfo (libnx nifm.h, NifmIpAddressSetting and
/// NifmDnsSetting).
const IP_CONFIG_INFO_SIZE: usize = 0xd + 0x9;

/// The NetworkInterfaceType Wi-Fi (libnx nifm.h,
/// NifmInternetConnectionType_WiFi).
const NETWORK_INTERFACE_TYPE_WIFI: u8 = 1;

/// The status of an internet connection that is not connected (libnx
/// nifm.h, NifmInternetConnectionStatus_ConnectingUnknown1).
const CONNECTION_STATUS_CONNECTING_UNKNOWN_1: u8 = 0;

/// One of the services of `NAMES` (IStaticService).
#[derive(Default)]
pub struct StaticService<const N: usize>;

impl<const N: usize> StaticService<N> {
    /// CreateGeneralServiceOld (4, [1.0.0-2.3.0]), with no input, and
    /// CreateGeneralService (5, [3.0.0+]), which takes a PID and a u64
    /// reserved_pid (Switchbrew Network_Interface_services; libnx nifm.c,
    /// _nifmCreateGeneralService): give an IGeneralService. Eden does not
    /// read the input (nifm.cpp).
    fn create_general_service(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(GeneralService));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl<const N: usize> Service for StaticService<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 4,
            name: "CreateGeneralServiceOld",
            handler: Self::create_general_service,
        },
        Command {
            id: 5,
            name: "CreateGeneralService",
            handler: Self::create_general_service,
        },
    ];
}

/// Writes `bytes` to the fixed-size pointer buffer of the request of
/// `command`: the receive list buffer that libnx gives for a buffer of type
/// 0x1A (nifm.c, nifmGetClientId).
fn write_receive_list(
    command: &str,
    context: &mut dyn Context,
    request: &Request,
    bytes: &[u8],
) -> Result<Reply, Error> {
    let buffer = request
        .receive_list
        .first()
        .filter(|buffer| buffer.size >= bytes.len() as u64)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "nifm IGeneralService {command} without a receive list buffer of {:#x} bytes",
                bytes.len()
            ))
        })?;
    context.write(buffer.address, bytes)?;
    Ok(Reply::with_result(RESULT_SUCCESS))
}

/// IGeneralService (Switchbrew Network_Interface_services).
pub struct GeneralService;

impl GeneralService {
    /// Command 101: Switchbrew gives no name and no arguments. Lichii gives
    /// StubReplyZeroed, 128 zero bytes (nifm.cpp, Unknown101).
    fn unknown_101(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented_from(
            context,
            "IGeneralService 101",
            vec![0; STUB_REPLY_ZEROED_SIZE],
            "Lichii",
        )
    }

    /// GetClientId (1): writes the ClientId to an output buffer of type
    /// 0x1A (Switchbrew; libnx nifm.c, nifmGetClientId). Eden gives the
    /// value as raw output instead (nifm.cpp); Ryujinx writes it to the
    /// buffer (IGeneralService.cs).
    fn get_client_id(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        write_receive_list("GetClientId", context, request, &CLIENT_ID.to_le_bytes())
    }

    /// CreateRequest (4): takes an s32 RequirementPreset and gives an
    /// IRequest (Switchbrew; libnx nifm.c, _nifmCreateRequest). Eden does
    /// not read the input (nifm.cpp).
    fn create_request(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let state_changed = context.create_event();
        let other = context.create_event();
        context.output_object(Box::new(NetworkRequest {
            state: REQUEST_STATE_FREE,
            state_changed,
            other,
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetCurrentNetworkProfile (5): writes an SfNetworkProfileData to an
    /// output buffer of type 0x1A (Switchbrew; libnx nifm.c). With no
    /// network interface, Eden writes zeros and gives success (nifm.cpp);
    /// Ryujinx gives 2110-300 (IGeneralService.cs).
    fn get_current_network_profile(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        write_receive_list(
            "GetCurrentNetworkProfile",
            context,
            request,
            &[0; NETWORK_PROFILE_DATA_SIZE],
        )
    }

    /// GetCurrentIpAddress (12): an IpV4Address (Switchbrew; libnx nifm.c).
    /// With no network interface, Eden gives 0.0.0.0 and success
    /// (nifm.cpp); Ryujinx gives 2110-300 (IGeneralService.cs).
    fn get_current_ip_address(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![0; 4],
            ..Reply::default()
        })
    }

    /// GetCurrentIpConfigInfo (15): an IpAddressSetting and a DnsSetting
    /// (Switchbrew; libnx nifm.c). With no network interface, Eden gives
    /// zeros and success (nifm.cpp); Ryujinx gives 2110-300
    /// (IGeneralService.cs).
    fn get_current_ip_config_info(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![0; IP_CONFIG_INFO_SIZE],
            ..Reply::default()
        })
    }

    /// IsWirelessCommunicationEnabled (17), IsEthernetCommunicationEnabled
    /// (20), IsAnyInternetRequestAccepted (21, which takes a ClientId in a
    /// buffer of type 0x19) and IsAnyForegroundRequestAccepted (22): a u8
    /// bool (Switchbrew; libnx nifm.c). Eden gives false for all four in
    /// airplane mode or with no network interface (nifm.cpp).
    fn is_not_enabled(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![0],
            ..Reply::default()
        })
    }

    /// GetInternetConnectionStatus (18): a u8 NetworkInterfaceType, a u8
    /// Wi-Fi strength from 0 to 3 and a u8 connection status (Switchbrew;
    /// libnx nifm.c). With no network interface, Eden gives Wi-Fi, strength
    /// 0 and a status that is not connected, and success (nifm.cpp);
    /// Ryujinx gives 2110-300 (IGeneralService.cs).
    fn get_internet_connection_status(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![
                NETWORK_INTERFACE_TYPE_WIFI,
                0,
                CONNECTION_STATUS_CONNECTING_UNKNOWN_1,
            ],
            ..Reply::default()
        })
    }

    /// ConfirmSystemAvailability (33, [2.0.0+]). Switchbrew lists it
    /// without its arguments. Lichii and Eglantine give success and no
    /// output, and do not read the input
    /// (src/core/hle/service/nifm/nifm.cpp). Its meaning is unknown.
    fn confirm_system_availability(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(
            context,
            "nifm IGeneralService ConfirmSystemAvailability",
            Vec::new(),
        )
    }
}

impl Service for GeneralService {
    const NAME: &'static str = "IGeneralService";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 101,
            name: "101",
            handler: GeneralService::unknown_101,
        },
        Command {
            id: 1,
            name: "GetClientId",
            handler: GeneralService::get_client_id,
        },
        Command {
            id: 4,
            name: "CreateRequest",
            handler: GeneralService::create_request,
        },
        Command {
            id: 5,
            name: "GetCurrentNetworkProfile",
            handler: GeneralService::get_current_network_profile,
        },
        Command {
            id: 12,
            name: "GetCurrentIpAddress",
            handler: GeneralService::get_current_ip_address,
        },
        Command {
            id: 15,
            name: "GetCurrentIpConfigInfo",
            handler: GeneralService::get_current_ip_config_info,
        },
        Command {
            id: 17,
            name: "IsWirelessCommunicationEnabled",
            handler: GeneralService::is_not_enabled,
        },
        Command {
            id: 18,
            name: "GetInternetConnectionStatus",
            handler: GeneralService::get_internet_connection_status,
        },
        Command {
            id: 20,
            name: "IsEthernetCommunicationEnabled",
            handler: GeneralService::is_not_enabled,
        },
        Command {
            id: 21,
            name: "IsAnyInternetRequestAccepted",
            handler: GeneralService::is_not_enabled,
        },
        Command {
            id: 22,
            name: "IsAnyForegroundRequestAccepted",
            handler: GeneralService::is_not_enabled,
        },
        Command {
            id: 33,
            name: "ConfirmSystemAvailability",
            handler: GeneralService::confirm_system_availability,
        },
    ];
}

/// IRequest (Switchbrew Network_Interface_services): a request for a
/// network connection, which the console without network never accepts.
pub struct NetworkRequest {
    /// The RequestState.
    state: u32,
    /// The first event of GetSystemEventReadableHandles, which "signals
    /// when the RequestState changes" (Switchbrew).
    state_changed: EventId,
    /// The second event of GetSystemEventReadableHandles. Switchbrew does
    /// not give its meaning, and Eden never signals it offline.
    other: EventId,
}

impl NetworkRequest {
    /// Sets the RequestState to `state` and signals the change, as Eden
    /// does (nifm.cpp, UpdateState).
    fn set_state(&mut self, context: &mut dyn Context, state: u32) {
        self.state = state;
        context.signal_event(self.state_changed);
    }

    /// GetRequestState (0): the u32 RequestState (Switchbrew; libnx
    /// nifm.c).
    fn get_request_state(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: self.state.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetResult (1): no input or output; the Result says why the request
    /// is not accepted (Switchbrew). With no network, Eden gives
    /// `RESULT_PENDING_CONNECTION` for a request on hold and makes it free
    /// again, and gives `RESULT_NETWORK_COMMUNICATION_DISABLED` for a free
    /// request (nifm.cpp). Ryujinx gives success (IRequest.cs).
    fn get_result(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        if self.state == REQUEST_STATE_ON_HOLD {
            self.set_state(context, REQUEST_STATE_FREE);
            return Ok(Reply::with_result(RESULT_PENDING_CONNECTION));
        }
        Ok(Reply::with_result(RESULT_NETWORK_COMMUNICATION_DISABLED))
    }

    /// GetSystemEventReadableHandles (2): two event handles (Switchbrew;
    /// libnx nifm.c, _nifmRequestGetSystemEventReadableHandles).
    fn get_system_event_readable_handles(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            copy_handles: vec![
                context.event_handle(self.state_changed)?,
                context.event_handle(self.other)?,
            ],
            ..Reply::default()
        })
    }

    /// Cancel (3): no input or output (Switchbrew). Eden gives success and
    /// does not change the RequestState (nifm.cpp).
    fn cancel(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Submit (4): no input or output (Switchbrew). Eden puts a free
    /// request on hold and signals the change; GetResult then gives why the
    /// request fails (nifm.cpp).
    fn submit(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        if self.state == REQUEST_STATE_FREE {
            self.set_state(context, REQUEST_STATE_ON_HOLD);
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetRequirementPreset (6). Switchbrew lists it without its
    /// arguments. Lichii and Eglantine read a u32 and give success and no
    /// output (src/core/hle/service/nifm/nifm.cpp). Its meaning is unknown.
    fn set_requirement_preset(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(context, "nifm IRequest SetRequirementPreset", Vec::new())
    }

    /// SetConnectionConfirmationOption (11): takes a
    /// ConnectionConfirmationOption, no output (Switchbrew). Eden gives
    /// success (nifm.cpp).
    fn set_connection_confirmation_option(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetAppletInfo (21): takes a u32 and an output buffer of type 0x6,
    /// and gives three u32 (Switchbrew): the applet ID, the library applet
    /// mode and the output size (libnx nifm.c, nifmRequestGetAppletInfo).
    /// Eden fills the buffer with zeros and gives three zeros (nifm.cpp).
    /// Ryujinx gives the error applet, 0xE (IRequest.cs).
    fn get_applet_info(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = request.receives.first().ok_or_else(|| {
            Error::Unsupported("nifm IRequest GetAppletInfo without an output buffer".into())
        })?;
        context.write(buffer.address, &vec![0; buffer.size as usize])?;
        Ok(Reply {
            data: vec![0; 3 * 4],
            ..Reply::default()
        })
    }
}

impl Service for NetworkRequest {
    const NAME: &'static str = "IRequest";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetRequestState",
            handler: NetworkRequest::get_request_state,
        },
        Command {
            id: 1,
            name: "GetResult",
            handler: NetworkRequest::get_result,
        },
        Command {
            id: 2,
            name: "GetSystemEventReadableHandles",
            handler: NetworkRequest::get_system_event_readable_handles,
        },
        Command {
            id: 3,
            name: "Cancel",
            handler: NetworkRequest::cancel,
        },
        Command {
            id: 4,
            name: "Submit",
            handler: NetworkRequest::submit,
        },
        Command {
            id: 6,
            name: "SetRequirementPreset",
            handler: NetworkRequest::set_requirement_preset,
        },
        Command {
            id: 11,
            name: "SetConnectionConfirmationOption",
            handler: NetworkRequest::set_connection_confirmation_option,
        },
        Command {
            id: 21,
            name: "GetAppletInfo",
            handler: NetworkRequest::get_applet_info,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Buffer;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

    fn request(command: u32) -> Request {
        Request {
            message_type: 4,
            command,
            ..Request::default()
        }
    }

    /// The general service and a request of it, made through nifm:u.
    fn network_request(context: &mut TestContext) -> Box<dyn Session> {
        Session::invoke(&mut StaticService::<2>, context, &request(5)).unwrap();
        let mut general = context.objects.remove(0);
        let reply = general.invoke(context, &request(4)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        context.objects.remove(0)
    }

    #[test]
    fn the_static_services_give_a_general_service() {
        for command in [4, 5] {
            let mut context = TestContext::default();
            let mut user = StaticService::<2>;
            let reply = Session::invoke(&mut user, &mut context, &request(command)).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
            Session::invoke(&mut StaticService::<0>, &mut context, &request(command)).unwrap();
            for object in &context.objects {
                assert_eq!(object.service_name(), "IGeneralService");
            }
            assert_eq!(user.service_name(), "nifm:u");
            assert_eq!(StaticService::<0>.service_name(), "nifm:a");
            assert_eq!(StaticService::<1>.service_name(), "nifm:s");
        }
    }

    /// Command 101 gives the zeros of Lichii, and a warning that names
    /// Lichii alone.
    #[test]
    fn command_101_gives_zeros_with_a_warning() {
        let mut context = TestContext::default();
        let reply = Session::invoke(&mut GeneralService, &mut context, &request(101)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, vec![0; STUB_REPLY_ZEROED_SIZE]);
        assert_eq!(context.warnings.len(), 1);
        assert!(
            context.warnings[0].ends_with("as Lichii does"),
            "{}",
            context.warnings[0]
        );
    }

    #[test]
    fn the_client_id_is_in_the_receive_list_buffer() {
        let mut context = TestContext::with_region(0x1000, vec![0xff; 8]);
        let get = Request {
            receive_list: vec![Buffer {
                address: 0x1000,
                size: 4,
            }],
            ..request(1)
        };
        let reply = Session::invoke(&mut GeneralService, &mut context, &get).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.regions[0].1, [1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        let error = Session::invoke(&mut GeneralService, &mut context, &request(1));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: nifm IGeneralService GetClientId without a receive list buffer of 0x4 \
             bytes"
        );
    }

    #[test]
    fn the_current_network_profile_is_empty() {
        let mut context = TestContext::with_region(0x1000, vec![0xff; 0x180]);
        let get = Request {
            receive_list: vec![Buffer {
                address: 0x1000,
                size: 0x17c,
            }],
            ..request(5)
        };
        let reply = Session::invoke(&mut GeneralService, &mut context, &get).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(context.regions[0].1[..0x17c].iter().all(|&byte| byte == 0));
        assert_eq!(context.regions[0].1[0x17c..], [0xff; 4]);
    }

    #[test]
    fn the_console_has_no_connection() {
        let mut context = TestContext::default();
        let mut output = |command| {
            let reply = Session::invoke(&mut GeneralService, &mut context, &request(command));
            let reply = reply.unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            reply.data
        };
        // Wireless, Ethernet, any internet request, any foreground request.
        for command in [17, 20, 21, 22] {
            assert_eq!(output(command), [0], "command {command}");
        }
        // Wi-Fi, no strength, not connected.
        assert_eq!(output(18), [1, 0, 0]);
        // 0.0.0.0.
        assert_eq!(output(12), [0; 4]);
        assert_eq!(output(15), [0; 0xd + 0x9]);
    }

    #[test]
    fn confirm_system_availability_warns() {
        let mut context = TestContext::default();
        let reply = Session::invoke(&mut GeneralService, &mut context, &request(33)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 1);
        assert!(context.warnings[0].starts_with("nifm IGeneralService ConfirmSystemAvailability"));
    }

    #[test]
    fn the_request_gives_its_two_events() {
        let mut context = TestContext::default();
        let mut request_object = network_request(&mut context);
        assert_eq!(request_object.service_name(), "IRequest");
        let reply = request_object.invoke(&mut context, &request(2)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(
            reply.copy_handles,
            [
                testing::event_handle(EventId(0)),
                testing::event_handle(EventId(1))
            ]
        );
    }

    /// A submitted request goes on hold, then fails: first with
    /// RESULT_PENDING_CONNECTION, then with
    /// RESULT_NETWORK_COMMUNICATION_DISABLED.
    #[test]
    fn a_submitted_request_fails_offline() {
        let mut context = TestContext::default();
        let mut network = network_request(&mut context);
        let mut call = |context: &mut TestContext, command| {
            network.invoke(context, &request(command)).unwrap()
        };
        let state = |reply: Reply| u32::from_le_bytes(reply.data.try_into().unwrap());
        assert_eq!(state(call(&mut context, 0)), REQUEST_STATE_FREE);
        assert_eq!(
            call(&mut context, 1).result,
            RESULT_NETWORK_COMMUNICATION_DISABLED
        );
        assert_eq!(context.events, [false, false]);

        assert_eq!(call(&mut context, 4).result, RESULT_SUCCESS);
        assert_eq!(context.events, [true, false]);
        assert_eq!(state(call(&mut context, 0)), REQUEST_STATE_ON_HOLD);
        // A second Submit and Cancel do not change the state.
        context.events[0] = false;
        assert_eq!(call(&mut context, 4).result, RESULT_SUCCESS);
        assert_eq!(call(&mut context, 3).result, RESULT_SUCCESS);
        assert_eq!(context.events, [false, false]);
        assert_eq!(state(call(&mut context, 0)), REQUEST_STATE_ON_HOLD);

        assert_eq!(call(&mut context, 1).result, RESULT_PENDING_CONNECTION);
        assert_eq!(context.events, [true, false]);
        assert_eq!(state(call(&mut context, 0)), REQUEST_STATE_FREE);
        assert_eq!(
            call(&mut context, 1).result,
            RESULT_NETWORK_COMMUNICATION_DISABLED
        );
        assert_eq!(RESULT_PENDING_CONNECTION, 0xde6e);
        assert_eq!(RESULT_NETWORK_COMMUNICATION_DISABLED, 0x8ae6e);
    }

    #[test]
    fn the_setters_of_the_request_succeed() {
        let mut context = TestContext::default();
        let mut network = network_request(&mut context);
        let option = Request {
            data: vec![1],
            ..request(11)
        };
        let reply = network.invoke(&mut context, &option).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(context.warnings.is_empty());
        let preset = Request {
            data: 2_u32.to_le_bytes().to_vec(),
            ..request(6)
        };
        let reply = network.invoke(&mut context, &preset).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 1);
        assert!(context.warnings[0].starts_with("nifm IRequest SetRequirementPreset"));
    }

    #[test]
    fn the_applet_info_is_zeros() {
        let mut context = TestContext::default();
        let mut network = network_request(&mut context);
        context.regions.push((0x2000, vec![0xff; 0x20]));
        let get = Request {
            data: 0_u32.to_le_bytes().to_vec(),
            receives: vec![Buffer {
                address: 0x2000,
                size: 0x10,
            }],
            ..request(21)
        };
        let reply = network.invoke(&mut context, &get).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, [0; 12]);
        assert_eq!(context.regions[0].1[..0x10], [0; 0x10]);
        assert_eq!(context.regions[0].1[0x10..], [0xff; 0x10]);
        assert!(network.invoke(&mut context, &request(21)).is_err());
    }

    #[test]
    fn unimplemented_commands_name_the_interface() {
        let mut context = TestContext::default();
        let error = Session::invoke(&mut StaticService::<2>, &mut context, &request(0));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented nifm:u command 0"
        );
        let error = Session::invoke(&mut GeneralService, &mut context, &request(2));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented IGeneralService command 2"
        );
        let mut network = network_request(&mut context);
        let error = network.invoke(&mut context, &request(5));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unimplemented IRequest command 5"
        );
    }
}
