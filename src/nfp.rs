// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! nfp:user, the amiibo service: the NFC reader of the controller of
//! player 1, which finds the amiibo that the host puts on it (`Reader`).
//!
//! A program gets an IUser from nfp:user (CreateUserInterface, libnx
//! nfc.c), initializes it, lists the devices, and starts the detection.
//! When the reader has an amiibo, the device finds the tag and signals
//! its activate event; when the amiibo goes, it signals its deactivate
//! event. A found tag gives its tag info; a mounted one its model info.
//! The states, commands and results are those of libnx (nfc.h, nfc.c) and
//! yuzu (nfc/common/device.cpp, nfp_result.h).
//!
//! A periodic task of the kernel gives the device the amiibo that the host
//! puts on the reader or takes away, while a program runs.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::amiibo::Amiibo;
use crate::event::EventId;
use crate::hid;
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::{RESULT_SUCCESS, Task, TaskContext};
use crate::service::{Command, Context, Registry, Service};

/// How often the task looks for a change of the amiibo on the reader:
/// Smac's choice, short enough that a program sees the amiibo at once.
pub const READER_PERIOD: Duration = Duration::from_millis(10);

/// The results of nfp (module 115, yuzu nfp_result.h).
const fn nfp_result(description: u32) -> u32 {
    description << 9 | 115
}
const RESULT_DEVICE_NOT_FOUND: u32 = nfp_result(64);
const RESULT_WRONG_DEVICE_STATE: u32 = nfp_result(73);
const RESULT_TAG_REMOVED: u32 = nfp_result(97);

/// The size of an application area (yuzu nfp_types.h; libnx
/// NfpCommonInfo application_area_size).
const APPLICATION_AREA_SIZE: u32 = 0xd8;

// libnx NfcProtocol_TypeA and NfcTagType_Type2: an amiibo is an NTAG215.
const PROTOCOL_TYPE_A: u32 = 1 << 0;
const TAG_TYPE_2: u32 = 1 << 1;

const TAG_INFO_SIZE: usize = 0x58;
const MODEL_INFO_SIZE: usize = 0x40;

/// The states of a device (libnx NfpDeviceState).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DeviceState {
    Initialized = 0,
    SearchingForTag = 1,
    TagFound = 2,
    TagRemoved = 3,
    TagMounted = 4,
}

/// The state that the service, the task and the host share.
#[derive(Debug)]
struct Shared {
    /// The amiibo on the reader.
    amiibo: Option<Amiibo>,
    /// True if the host changed the amiibo since the task ran.
    changed: bool,
    /// True between Initialize and Finalize.
    initialized: bool,
    state: DeviceState,
    /// The activate and the deactivate event, once the program asks.
    activate: Option<EventId>,
    deactivate: Option<EventId>,
}

impl Default for Shared {
    fn default() -> Shared {
        Shared {
            amiibo: None,
            changed: false,
            initialized: false,
            state: DeviceState::Initialized,
            activate: None,
            deactivate: None,
        }
    }
}

/// The NFC reader, on which the host puts an amiibo. Clones share it.
#[derive(Clone, Debug, Default)]
pub struct Reader {
    shared: Arc<Mutex<Shared>>,
}

impl Reader {
    /// Puts `amiibo` on the reader, in place of the amiibo there.
    pub fn place(&self, amiibo: Amiibo) {
        let mut shared = self.lock();
        shared.amiibo = Some(amiibo);
        shared.changed = true;
    }

    /// Takes the amiibo away.
    pub fn remove(&self) {
        let mut shared = self.lock();
        shared.amiibo = None;
        shared.changed = true;
    }

    /// The state of the device.
    pub fn state(&self) -> DeviceState {
        self.lock().state
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Adds nfp:user to `registry`, with the NFC reader `reader` and the
/// controllers of `input`, and gives the task that gives the device the
/// changes of the reader, which the kernel runs each `READER_PERIOD`.
pub fn register(registry: &mut Registry, reader: &Reader, input: &hid::Input) -> Task {
    let (service, input) = (reader.clone(), input.clone());
    registry.register_with(move || UserManager {
        reader: service.clone(),
        input: input.clone(),
    });
    let reader = reader.clone();
    Box::new(move |context: &mut TaskContext<'_>| {
        let mut shared = reader.lock();
        if !std::mem::take(&mut shared.changed) {
            return Ok(());
        }
        // A changed amiibo is a new tag: the old one goes first.
        if matches!(
            shared.state,
            DeviceState::TagFound | DeviceState::TagMounted
        ) {
            shared.state = DeviceState::TagRemoved;
            if let Some(event) = shared.deactivate {
                context.signal_event(event);
            }
        }
        if shared.state == DeviceState::SearchingForTag && shared.amiibo.is_some() {
            shared.state = DeviceState::TagFound;
            if let Some(event) = shared.activate {
                context.signal_event(event);
            }
        }
        Ok(())
    })
}

/// nfp:user.
pub struct UserManager {
    reader: Reader,
    input: hid::Input,
}

impl UserManager {
    /// CreateUserInterface: gives an IUser.
    fn create_user(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(User {
            reader: self.reader.clone(),
            input: self.input.clone(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for UserManager {
    const NAME: &'static str = "nfp:user";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "CreateUserInterface",
        handler: UserManager::create_user,
    }];
}

/// The IUser of nfp:user.
pub struct User {
    reader: Reader,
    input: hid::Input,
}

/// The reply of `result` with no output.
fn result(result: u32) -> Result<Reply, Error> {
    Ok(Reply::with_result(result))
}

impl User {
    /// The device handle of the reader: the npad ID of the controller of
    /// player 1 (libnx NfcDeviceHandle, 8 bytes; yuzu keeps the npad ID in
    /// it), if player 1 has a controller.
    fn device(&self) -> Option<u64> {
        self.input.npad_id(0).map(u64::from)
    }

    /// The shared state, for a command that takes a device handle: an
    /// error before Initialize, and the result DeviceNotFound for another
    /// handle.
    fn checked(
        &self,
        command: &str,
        request: &Request,
    ) -> Result<Result<MutexGuard<'_, Shared>, u32>, Error> {
        let handle = request
            .bytes::<8>(0)
            .map(u64::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "nfp {command} with {} bytes of input",
                    request.data.len()
                ))
            })?;
        let shared = self.reader.lock();
        if !shared.initialized {
            return Err(Error::Unsupported(format!(
                "nfp {command} before Initialize"
            )));
        }
        if self.device() != Some(handle) {
            return Ok(Err(RESULT_DEVICE_NOT_FOUND));
        }
        Ok(Ok(shared))
    }

    /// Initialize: takes the applet resource user ID, 0, and the MCU
    /// versions that the program needs in a send buffer (libnx
    /// _nfcInterfaceInitialize). The device starts in the state
    /// Initialized.
    fn initialize(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut shared = self.reader.lock();
        shared.initialized = true;
        shared.state = DeviceState::Initialized;
        result(RESULT_SUCCESS)
    }

    /// Finalize.
    fn finalize(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut shared = self.reader.lock();
        shared.initialized = false;
        shared.state = DeviceState::Initialized;
        result(RESULT_SUCCESS)
    }

    /// ListDevices: writes the device handles to a receive list buffer and
    /// gives their count, or DeviceNotFound if player 1 has no controller
    /// (yuzu nfp_interface ListDevices).
    fn list_devices(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = request
            .receive_list
            .first()
            .filter(|buffer| buffer.size >= 8)
            .ok_or_else(|| {
                Error::Unsupported("nfp ListDevices without a receive list buffer".into())
            })?;
        let Some(device) = self.device() else {
            return result(RESULT_DEVICE_NOT_FOUND);
        };
        context.write(buffer.address, &device.to_le_bytes())?;
        Ok(Reply {
            data: 1_i32.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// StartDetection: from Initialized or TagRemoved, the device searches
    /// for a tag, and finds the amiibo on the reader at once (yuzu
    /// NfcDevice::StartDetection).
    fn start_detection(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let mut shared = match self.checked("StartDetection", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        if !matches!(
            shared.state,
            DeviceState::Initialized | DeviceState::TagRemoved
        ) {
            return result(RESULT_WRONG_DEVICE_STATE);
        }
        shared.state = DeviceState::SearchingForTag;
        if shared.amiibo.is_some() {
            shared.state = DeviceState::TagFound;
            shared.changed = false;
            if let Some(event) = shared.activate {
                context.signal_event(event);
            }
        }
        result(RESULT_SUCCESS)
    }

    /// StopDetection: the device stops, and a found tag goes, with the
    /// deactivate event (yuzu NfcDevice::StopDetection and CloseNfcTag).
    fn stop_detection(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let mut shared = match self.checked("StopDetection", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        if matches!(
            shared.state,
            DeviceState::TagFound | DeviceState::TagMounted
        ) && let Some(event) = shared.deactivate
        {
            context.signal_event(event);
        }
        shared.state = DeviceState::Initialized;
        result(RESULT_SUCCESS)
    }

    /// Mount: takes a device handle, the device type (0, an amiibo) and the
    /// mount target (ROM, RAM or both) (libnx nfpMount). A found tag is
    /// mounted.
    fn mount(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let device_type = request.bytes::<4>(8).map(u32::from_le_bytes);
        if device_type != Some(0) {
            return Err(Error::Unsupported(format!(
                "nfp Mount of the device type {device_type:?}"
            )));
        }
        let mut shared = match self.checked("Mount", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        match shared.state {
            DeviceState::TagFound => {
                shared.state = DeviceState::TagMounted;
                result(RESULT_SUCCESS)
            }
            state => result(wrong_state(state)),
        }
    }

    /// Unmount: a mounted tag is found again.
    fn unmount(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let mut shared = match self.checked("Unmount", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        match shared.state {
            DeviceState::TagMounted => {
                shared.state = DeviceState::TagFound;
                result(RESULT_SUCCESS)
            }
            state => result(wrong_state(state)),
        }
    }

    /// GetTagInfo: writes the tag info (libnx NfpTagInfo) of a found tag
    /// to a receive list buffer: the 7 bytes of the UID of the NTAG215,
    /// without its check byte (ISO/IEC 14443-3), the protocol Type A and
    /// the tag type 2. yuzu copies the first 7 bytes of the tag, with the
    /// check byte, and Ryujinx gives 9 bytes, with both check bytes.
    fn tag_info(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let shared = match self.checked("GetTagInfo", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        let amiibo = match (shared.state, &shared.amiibo) {
            (DeviceState::TagFound | DeviceState::TagMounted, Some(amiibo)) => amiibo,
            (state, _) => return result(wrong_state(state)),
        };
        let mut info = [0; TAG_INFO_SIZE];
        let uid = amiibo.uid();
        info[..uid.len()].copy_from_slice(&uid);
        info[0xa] = uid.len() as u8;
        info[0x20..0x24].copy_from_slice(&PROTOCOL_TYPE_A.to_le_bytes());
        info[0x24..0x28].copy_from_slice(&TAG_TYPE_2.to_le_bytes());
        write_info("GetTagInfo", context, request, &info)
    }

    /// GetModelInfo: writes the model info (libnx NfpModelInfo) of a
    /// mounted tag to a receive list buffer, from the amiibo ID (the
    /// character ID, variant, figure type, model number and series): the
    /// character ID in the order of the tag, the variant, the series at
    /// 0x3, the model number as a value at 0x4, and the figure type at 0x6,
    /// as libnx and Ryujinx (INfp.cs, GetModelInfo) have them. yuzu puts
    /// the figure type at 0x3 and the series at 0x6 (nfp_types.h).
    fn model_info(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let shared = match self.checked("GetModelInfo", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        let amiibo = match (shared.state, &shared.amiibo) {
            (DeviceState::TagMounted, Some(amiibo)) => amiibo,
            (state, _) => return result(wrong_state(state)),
        };
        let id = amiibo.amiibo_id();
        let mut info = [0; MODEL_INFO_SIZE];
        info[..3].copy_from_slice(&id[..3]);
        info[3] = id[6];
        let model = u16::from_be_bytes([id[4], id[5]]);
        info[4..6].copy_from_slice(&model.to_le_bytes());
        info[6] = id[3];
        write_info("GetModelInfo", context, request, &info)
    }

    /// AttachActivateEvent and AttachDeactivateEvent: take a device
    /// handle, and give a copy handle to the event, which the program loads
    /// without autoclear (libnx _nfcCmdInDevhandleOutEvent).
    fn activate_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        self.event(context, request, "AttachActivateEvent", true)
    }

    fn deactivate_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        self.event(context, request, "AttachDeactivateEvent", false)
    }

    fn event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
        command: &str,
        activate: bool,
    ) -> Result<Reply, Error> {
        let mut shared = match self.checked(command, request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        let slot = if activate {
            &mut shared.activate
        } else {
            &mut shared.deactivate
        };
        let event = *slot.get_or_insert_with(|| context.create_event());
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// GetState: 1 after Initialize, else 0 (libnx NfcState).
    fn state(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let initialized = self.reader.lock().initialized;
        Ok(Reply {
            data: u32::from(initialized).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetDeviceState: the state of the device (libnx NfpDeviceState).
    fn device_state(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let shared = match self.checked("GetDeviceState", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        Ok(Reply {
            data: (shared.state as u32).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetNpadId: the npad ID of the controller of the device.
    fn npad_id(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        if let Err(code) = self.checked("GetNpadId", request)? {
            return result(code);
        }
        let npad = self.device().expect("checked gives a device") as u32;
        Ok(Reply {
            data: npad.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetApplicationAreaSize: the size of an application area.
    fn application_area_size(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if let Err(code) = self.checked("GetApplicationAreaSize", request)? {
            return result(code);
        }
        Ok(Reply {
            data: APPLICATION_AREA_SIZE.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

/// The result of a command that needs a found or mounted tag in `state`:
/// TagRemoved after the tag went, else WrongDeviceState (yuzu
/// NfcDevice::GetTagInfo).
fn wrong_state(state: DeviceState) -> u32 {
    match state {
        DeviceState::TagRemoved => RESULT_TAG_REMOVED,
        _ => RESULT_WRONG_DEVICE_STATE,
    }
}

/// Writes `info` to the receive list buffer of `command`.
fn write_info(
    command: &str,
    context: &mut dyn Context,
    request: &Request,
    info: &[u8],
) -> Result<Reply, Error> {
    let buffer = request
        .receive_list
        .first()
        .filter(|buffer| buffer.size >= info.len() as u64)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "nfp {command} without a receive list buffer of {:#x} bytes",
                info.len()
            ))
        })?;
    context.write(buffer.address, info)?;
    result(RESULT_SUCCESS)
}

impl Service for User {
    const NAME: &'static str = "IUser";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Initialize",
            handler: User::initialize,
        },
        Command {
            id: 1,
            name: "Finalize",
            handler: User::finalize,
        },
        Command {
            id: 2,
            name: "ListDevices",
            handler: User::list_devices,
        },
        Command {
            id: 3,
            name: "StartDetection",
            handler: User::start_detection,
        },
        Command {
            id: 4,
            name: "StopDetection",
            handler: User::stop_detection,
        },
        Command {
            id: 5,
            name: "Mount",
            handler: User::mount,
        },
        Command {
            id: 6,
            name: "Unmount",
            handler: User::unmount,
        },
        Command {
            id: 13,
            name: "GetTagInfo",
            handler: User::tag_info,
        },
        Command {
            id: 16,
            name: "GetModelInfo",
            handler: User::model_info,
        },
        Command {
            id: 17,
            name: "AttachActivateEvent",
            handler: User::activate_event,
        },
        Command {
            id: 18,
            name: "AttachDeactivateEvent",
            handler: User::deactivate_event,
        },
        Command {
            id: 19,
            name: "GetState",
            handler: User::state,
        },
        Command {
            id: 20,
            name: "GetDeviceState",
            handler: User::device_state,
        },
        Command {
            id: 21,
            name: "GetNpadId",
            handler: User::npad_id,
        },
        Command {
            id: 22,
            name: "GetApplicationAreaSize",
            handler: User::application_area_size,
        },
    ];
}
