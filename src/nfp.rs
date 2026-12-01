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
//! event. A found tag gives its tag info; a mounted one its model info,
//! and, with a mount of its RAM, its common info and the application area
//! of the program, which Flush writes back to the dump of the amiibo.
//! The states, commands and results are those of libnx (nfc.h, nfc.c) and
//! yuzu (nfc/common/device.cpp, nfp_result.h).
//!
//! A periodic task of the kernel gives the device the amiibo that the host
//! puts on the reader or takes away, while a program runs.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use std::path::PathBuf;

use crate::amiibo::{self, Amiibo, Keys};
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
const RESULT_INVALID_ARGUMENT: u32 = nfp_result(65);
const RESULT_WRONG_APPLICATION_AREA_SIZE: u32 = nfp_result(68);
const RESULT_WRONG_DEVICE_STATE: u32 = nfp_result(73);
const RESULT_WRITE_AMIIBO_FAILED: u32 = nfp_result(88);
const RESULT_TAG_REMOVED: u32 = nfp_result(97);
const RESULT_APPLICATION_AREA_IS_NOT_INITIALIZED: u32 = nfp_result(128);
const RESULT_WRONG_APPLICATION_AREA_ID: u32 = nfp_result(152);
const RESULT_APPLICATION_AREA_EXIST: u32 = nfp_result(168);

/// The size of an application area (libnx NfpCommonInfo
/// application_area_size).
const APPLICATION_AREA_SIZE: u32 = amiibo::APPLICATION_AREA_SIZE as u32;

/// The mount target that includes the RAM, the owner data (libnx
/// NfpMountTarget_Ram).
const MOUNT_RAM: u32 = 1 << 1;

// libnx NfcProtocol_TypeA and NfcTagType_Type2: an amiibo is an NTAG215.
const PROTOCOL_TYPE_A: u32 = 1 << 0;
const TAG_TYPE_2: u32 = 1 << 1;

const TAG_INFO_SIZE: usize = 0x58;
const MODEL_INFO_SIZE: usize = 0x40;
const COMMON_INFO_SIZE: usize = 0x40;

/// The file of an amiibo, where Flush writes it: its path, and the keys
/// that encrypt it again, if it is encrypted.
#[derive(Clone)]
pub struct AmiiboFile {
    pub path: PathBuf,
    pub keys: Option<Keys>,
}

impl std::fmt::Debug for AmiiboFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmiiboFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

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
    /// The amiibo on the reader, and its file.
    amiibo: Option<Amiibo>,
    file: Option<AmiiboFile>,
    /// The program ID of the program, for the application areas that it
    /// makes.
    program_id: Option<u64>,
    /// The mount target of a mounted tag.
    mount_target: u32,
    /// True after OpenApplicationArea.
    area_open: bool,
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
            file: None,
            program_id: None,
            mount_target: 0,
            area_open: false,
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
    /// Puts `amiibo` on the reader, in place of the amiibo there, with its
    /// file, or none to keep its writes in memory.
    pub fn place(&self, amiibo: Amiibo, file: Option<AmiiboFile>) {
        let mut shared = self.lock();
        shared.amiibo = Some(amiibo);
        shared.file = file;
        shared.changed = true;
    }

    /// Takes the amiibo away.
    pub fn remove(&self) {
        let mut shared = self.lock();
        shared.amiibo = None;
        shared.file = None;
        shared.changed = true;
    }

    /// Sets the program ID of the program that runs, or none for an NRO.
    pub fn set_program_id(&self, program_id: Option<u64>) {
        self.lock().program_id = program_id;
    }

    /// The amiibo on the reader.
    pub fn amiibo(&self) -> Option<Amiibo> {
        self.lock().amiibo.clone()
    }

    /// The state of the device.
    pub fn state(&self) -> DeviceState {
        self.lock().state
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The name of the folder of amiibo dumps in the data folder.
pub const AMIIBO_FOLDER: &str = "amiibo";

/// The name of the file of the user's amiibo keys in the data folder.
pub const KEYS_FILE: &str = "key_retail.bin";

/// The amiibo with the file name `name` in the amiibo folder of the data
/// folder `data_dir`, and its file, with the user's amiibo keys if the
/// data folder has them. A dump or keys that do not load are errors that
/// name the file.
pub fn load(data_dir: &std::path::Path, name: &str) -> Result<(Amiibo, AmiiboFile), String> {
    let keys_path = data_dir.join(KEYS_FILE);
    let keys = match std::fs::read(&keys_path) {
        Ok(bytes) => {
            Some(Keys::parse(&bytes).map_err(|error| format!("{}: {error}", keys_path.display()))?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", keys_path.display())),
    };
    let path = data_dir.join(AMIIBO_FOLDER).join(name);
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let amiibo = Amiibo::load(&bytes, keys.as_ref())
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok((amiibo, AmiiboFile { path, keys }))
}

/// The file names of the amiibo dumps in the amiibo folder of the data
/// folder `data_dir`, in order: the files of 520 to 540 bytes. A missing
/// folder has none.
pub fn names(data_dir: &std::path::Path) -> Result<Vec<String>, String> {
    let folder = data_dir.join(AMIIBO_FOLDER);
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", folder.display()))?;
        let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        let sized = (amiibo::DATA_SIZE as u64..=amiibo::TAG_SIZE as u64).contains(&size);
        if let (true, Ok(name)) = (sized, entry.file_name().into_string()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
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
    /// mounted; another device type gives InvalidArgument (yuzu
    /// NfcDevice::Mount).
    fn mount(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let (Some(device_type), Some(target)) = (request.bytes::<4>(8), request.bytes::<4>(12))
        else {
            return Err(Error::Unsupported(format!(
                "nfp Mount with {} bytes of input",
                request.data.len()
            )));
        };
        let mut shared = match self.checked("Mount", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        if u32::from_le_bytes(device_type) != 0 {
            return result(RESULT_INVALID_ARGUMENT);
        }
        match shared.state {
            DeviceState::TagFound => {
                shared.state = DeviceState::TagMounted;
                shared.mount_target = u32::from_le_bytes(target);
                shared.area_open = false;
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

    /// The owner data of a tag that is mounted with its RAM, for `command`
    /// (yuzu NfcDevice::GetCommonInfo and the commands of the application
    /// area): TagRemoved or WrongDeviceState in another state or without
    /// the RAM. An encrypted dump without the amiibo keys is an error.
    fn owner_data<'a>(
        &'a self,
        command: &str,
        request: &Request,
    ) -> Result<Result<MutexGuard<'a, Shared>, u32>, Error> {
        let shared = match self.checked(command, request)? {
            Ok(shared) => shared,
            Err(code) => return Ok(Err(code)),
        };
        if shared.state != DeviceState::TagMounted || shared.mount_target & MOUNT_RAM == 0 {
            return Ok(Err(wrong_state(shared.state)));
        }
        if !shared.amiibo.as_ref().is_some_and(Amiibo::readable) {
            return Err(Error::Unsupported(format!(
                "nfp {command}: the amiibo dump is encrypted, and the data folder has no \
                 amiibo keys (key_retail.bin)"
            )));
        }
        Ok(Ok(shared))
    }

    /// GetCommonInfo: writes the common info (libnx NfpCommonInfo) to a
    /// receive list buffer, as yuzu gives it (NfcDevice::GetCommonInfo):
    /// the date of the last write, the write counter of the application
    /// area, the version, and the size of an application area.
    fn common_info(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let shared = match self.owner_data("GetCommonInfo", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        let amiibo = shared.amiibo.as_ref().expect("owner_data gives an amiibo");
        let mut info = [0; COMMON_INFO_SIZE];
        let (year, month, day) = amiibo.write_date();
        info[..2].copy_from_slice(&year.to_le_bytes());
        info[2] = month;
        info[3] = day;
        info[4..6].copy_from_slice(&amiibo.application_write_counter().to_le_bytes());
        info[6] = amiibo.version();
        info[8..12].copy_from_slice(&APPLICATION_AREA_SIZE.to_le_bytes());
        write_info("GetCommonInfo", context, request, &info)
    }

    /// OpenApplicationArea: takes a device handle and an access ID (libnx
    /// nfpOpenApplicationArea), and opens the application area with that
    /// ID: ApplicationAreaIsNotInitialized without an area, and
    /// WrongApplicationAreaId for another ID (yuzu).
    fn open_area(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let access_id = request.bytes::<4>(8).map(u32::from_le_bytes);
        let mut shared = match self.owner_data("OpenApplicationArea", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        match shared.amiibo.as_ref().and_then(Amiibo::application_area_id) {
            None => result(RESULT_APPLICATION_AREA_IS_NOT_INITIALIZED),
            Some(id) if Some(id) != access_id => result(RESULT_WRONG_APPLICATION_AREA_ID),
            Some(_) => {
                shared.area_open = true;
                result(RESULT_SUCCESS)
            }
        }
    }

    /// GetApplicationArea: writes the open application area to a receive
    /// buffer, at most its size, and gives the size (yuzu).
    fn get_area(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let shared = match self.owner_data("GetApplicationArea", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        if !shared.area_open {
            return result(RESULT_WRONG_DEVICE_STATE);
        }
        let buffer = request.receives.first().ok_or_else(|| {
            Error::Unsupported("nfp GetApplicationArea without a receive buffer".into())
        })?;
        let area = shared
            .amiibo
            .as_ref()
            .expect("owner_data gives an amiibo")
            .application_area();
        let size = area.len().min(buffer.size as usize);
        context.write(buffer.address, &area[..size])?;
        Ok(Reply {
            data: (size as u32).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// The bytes of the send buffer of `command`.
    fn sent(command: &str, context: &mut dyn Context, request: &Request) -> Result<Vec<u8>, Error> {
        let buffer = request
            .sends
            .first()
            .ok_or_else(|| Error::Unsupported(format!("nfp {command} without a send buffer")))?;
        let mut bytes = vec![0; buffer.size as usize];
        context.read(buffer.address, &mut bytes)?;
        Ok(bytes)
    }

    /// SetApplicationArea: writes the bytes of a send buffer to the open
    /// application area (yuzu). More bytes than the area has are an error.
    fn set_area(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let bytes = User::sent("SetApplicationArea", context, request)?;
        let mut shared = match self.owner_data("SetApplicationArea", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        if !shared.area_open {
            return result(RESULT_WRONG_DEVICE_STATE);
        }
        if bytes.len() > amiibo::APPLICATION_AREA_SIZE {
            return Err(Error::Unsupported(format!(
                "nfp SetApplicationArea with {:#x} bytes, more than an application area",
                bytes.len()
            )));
        }
        let amiibo = shared.amiibo.as_mut().expect("owner_data gives an amiibo");
        amiibo.set_application_area(&bytes);
        result(RESULT_SUCCESS)
    }

    /// CreateApplicationArea: takes a device handle, an access ID and the
    /// bytes of the area in a send buffer (libnx nfpCreateApplicationArea),
    /// makes the application area of the program, and flushes the amiibo
    /// (yuzu CreateApplicationArea and RecreateApplicationArea):
    /// ApplicationAreaExist if it has one, WrongDeviceState while one is
    /// open, and WrongApplicationAreaSize for too many bytes.
    fn create_area(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let command = "CreateApplicationArea";
        let access_id = request
            .bytes::<4>(8)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "nfp {command} with {} bytes of input",
                    request.data.len()
                ))
            })?;
        let bytes = User::sent(command, context, request)?;
        let mut shared = match self.owner_data(command, request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        let program_id = shared.program_id.ok_or_else(|| {
            Error::Unsupported(format!("nfp {command} for a program without a program ID"))
        })?;
        let amiibo = shared.amiibo.as_mut().expect("owner_data gives an amiibo");
        if amiibo.application_area_id().is_some() {
            return result(RESULT_APPLICATION_AREA_EXIST);
        }
        if shared.area_open {
            return result(RESULT_WRONG_DEVICE_STATE);
        }
        if bytes.len() > amiibo::APPLICATION_AREA_SIZE {
            return result(RESULT_WRONG_APPLICATION_AREA_SIZE);
        }
        let amiibo = shared.amiibo.as_mut().expect("owner_data gives an amiibo");
        amiibo.create_application_area(access_id, &bytes, program_id);
        result(flush(&mut shared))
    }

    /// Flush: writes the amiibo to its file, with one more write.
    fn flush(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let mut shared = match self.owner_data("Flush", request)? {
            Ok(shared) => shared,
            Err(code) => return result(code),
        };
        result(flush(&mut shared))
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

/// Counts a write of the mounted amiibo of `shared` and writes it to its
/// file, as yuzu Flush does: WriteAmiiboFailed if the file cannot take it.
/// An amiibo without a file keeps its writes in memory.
fn flush(shared: &mut Shared) -> u32 {
    let amiibo = shared.amiibo.as_mut().expect("a mounted tag has an amiibo");
    amiibo.count_write();
    let Some(file) = &shared.file else {
        return RESULT_SUCCESS;
    };
    let written = amiibo
        .save(file.keys.as_ref())
        .and_then(|bytes| std::fs::write(&file.path, bytes).map_err(|error| error.to_string()));
    match written {
        Ok(()) => RESULT_SUCCESS,
        Err(error) => {
            eprintln!(
                "smac: the amiibo {} was not written: {error}",
                file.path.display()
            );
            RESULT_WRITE_AMIIBO_FAILED
        }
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
            id: 7,
            name: "OpenApplicationArea",
            handler: User::open_area,
        },
        Command {
            id: 8,
            name: "GetApplicationArea",
            handler: User::get_area,
        },
        Command {
            id: 9,
            name: "SetApplicationArea",
            handler: User::set_area,
        },
        Command {
            id: 10,
            name: "Flush",
            handler: User::flush,
        },
        Command {
            id: 12,
            name: "CreateApplicationArea",
            handler: User::create_area,
        },
        Command {
            id: 13,
            name: "GetTagInfo",
            handler: User::tag_info,
        },
        Command {
            id: 15,
            name: "GetCommonInfo",
            handler: User::common_info,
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
