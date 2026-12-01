// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! hid, the input service: one Pro Controller as player 1.
//!
//! A program gets the shared memory of hid (libnx hid.c, hidInitialize:
//! CreateAppletResource, then GetSharedMemoryHandle of IAppletResource),
//! activates the npads and sets the styles and players that it supports
//! (libnx pad.c, padConfigureInput). Then it reads the controllers from
//! the shared memory only. A periodic task of the kernel writes the state
//! of the controller there every 4 ms, the update period of the console
//! (Eden resource_manager.cpp, npad_update_ns: "Correct npad_update_ns is
//! 4ms").
//!
//! The controller is connected while the npads are active. Smac emulates
//! only a Pro Controller as player 1, so a program that supports styles
//! without FullKey, or players without player 1, stops with an error that
//! says so. The state of the controller comes from `Input`.
//!
//! The offsets in the shared memory are those of libnx hid.h
//! (HidSharedMemory, HidNpadInternalState, HidNpadCommonLifo), as the
//! devkitA64 compiler gives them with offsetof. The values of a connected
//! Pro Controller are those of Ryujinx (HidDevices/NpadDevices.cs,
//! InitController and UpdateInput).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::{RESULT_SUCCESS, Task, TaskContext};
use crate::memory_map::Permission;
use crate::service::{Command, Context, Registry, Service};

/// The size of the shared memory of hid (libnx hid.c, hidInitialize).
pub const SHARED_MEMORY_SIZE: u64 = 0x4_0000;
/// The name of the shared memory among the shared memory of the services.
const SHARED_MEMORY_NAME: &str = "hid";

/// The update period of the npads.
pub const UPDATE_PERIOD: Duration = Duration::from_millis(4);

/// The npads in the shared memory: ten entries of 0x5000 bytes, the
/// first for player 1 (HidNpadIdType_No1 = 0).
const NPAD_OFFSET: u64 = 0x9a00;
const NPAD_ENTRY_SIZE: usize = 0x5000;

/// Offsets in HidNpadInternalState.
const STYLE_SET: usize = 0x0;
const JOY_ASSIGNMENT_MODE: usize = 0x4;
const FULL_KEY_COLOR: usize = 0x8;
const JOY_COLOR: usize = 0x14;
/// The seven LIFOs of HidNpadCommonState, one after the other: FullKey,
/// Handheld, JoyDual, JoyLeft, JoyRight, Palma and SystemExt.
const LIFOS: usize = 0x28;
const LIFO_SIZE: usize = 0x350;
const LIFO_COUNT: usize = 7;
const FULL_KEY_LIFO: usize = 0;
const SYSTEM_EXT_LIFO: usize = 6;
const DEVICE_TYPE: usize = 0x4188;
const SYSTEM_PROPERTIES: usize = 0x4190;
const BATTERY_LEVEL: usize = 0x419c;
const APPLET_FOOTER_UI_TYPE: usize = 0x41ac;

/// A LIFO (HidCommonLifoHeader, then 17 HidNpadCommonStateAtomicStorage):
/// the header has the buffer count at 8, the index of the newest entry at
/// 0x10 and the count at 0x18. Each entry has a sampling number, then the
/// state.
const LIFO_BUFFER_COUNT: usize = 0x8;
const LIFO_TAIL: usize = 0x10;
const LIFO_ENTRY_COUNT: usize = 0x18;
const LIFO_STORAGE: usize = 0x20;
const LIFO_ENTRY_SIZE: usize = 0x30;
const ENTRIES: u64 = 17;

/// Values of libnx hid.h.
const STYLE_FULL_KEY: u32 = 1 << 0;
const DEVICE_TYPE_FULL_KEY: u32 = 1 << 0;
const ATTRIBUTE_IS_CONNECTED: u32 = 1 << 0;
const ATTRIBUTE_IS_WIRED: u32 = 1 << 1;
const APPLET_FOOTER_SWITCH_PRO_CONTROLLER: u8 = 12;
const NPAD_ID_NO1: u32 = 0;
/// The system properties of Ryujinx: IsPoweredJoyDual, IsPoweredJoyLeft
/// and IsPoweredJoyRight (bits 3 to 5) for each controller, and for a Pro
/// Controller IsAbxyButtonOriented (11), IsPlusAvailable (13) and
/// IsMinusAvailable (14).
const SYSTEM_PROPERTIES_PRO: u64 = 1 << 3 | 1 << 4 | 1 << 5 | 1 << 11 | 1 << 13 | 1 << 14;
/// NpadBatteryLevel.Percent100 of Ryujinx.
const BATTERY_FULL: u32 = 4;
/// The colors of Ryujinx (NpadColor.cs): BodyGray and ButtonGray for the
/// Pro Controller, BodyNeonBlue and BodyNeonRed for the Joy-Con.
const BODY_GRAY: u32 = 0x82_8282;
const BUTTON_GRAY: u32 = 0x0f_0f0f;
const BODY_NEON_BLUE: u32 = 0x0a_b9e6;
const BODY_NEON_RED: u32 = 0xff_3c28;

/// The state of the controller: the HidNpadButton bits, and the sticks
/// from -32767 to 32767 (libnx hid.h, JOYSTICK_MIN and JOYSTICK_MAX).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u64,
    pub stick_l: (i32, i32),
    pub stick_r: (i32, i32),
}

/// The state that the service and the update task share.
#[derive(Debug, Default)]
struct Shared {
    /// True after ActivateNpadWithRevision: the controller is connected.
    active: bool,
    input: PadState,
}

/// The controller input of hid: the state of the Pro Controller of player
/// 1. Clones share the state.
#[derive(Clone, Debug, Default)]
pub struct Input {
    shared: Arc<Mutex<Shared>>,
}

impl Input {
    /// Sets the state of the controller, which the next update writes.
    pub fn set(&self, state: PadState) {
        self.lock().input = state;
    }

    /// The state of the controller.
    pub fn get(&self) -> PadState {
        self.lock().input
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Adds hid to `registry`, and gives the task that updates its shared
/// memory, which the kernel runs each `UPDATE_PERIOD`. Both use `input`.
pub fn register(registry: &mut Registry, input: &Input) -> Task {
    let service = input.clone();
    registry.register_with(move || Hid {
        input: service.clone(),
    });
    let mut npad = Npad::default();
    let input = input.clone();
    Box::new(move |context: &mut TaskContext<'_>| {
        let shared = input.lock();
        if !shared.active {
            return Ok(());
        }
        let state = shared.input;
        drop(shared);
        npad.update(state);
        for words in npad.steps() {
            if !context.update_shared_memory(SHARED_MEMORY_NAME, NPAD_OFFSET, &words)? {
                return Ok(());
            }
        }
        npad.published = npad.words.clone();
        Ok(())
    })
}

/// The image of the npad of player 1, as 64-bit words.
struct Npad {
    words: Vec<u64>,
    /// The words in the shared memory: the image of the last update that
    /// the task wrote.
    published: Vec<u64>,
}

impl Default for Npad {
    /// A connected Pro Controller with empty LIFOs.
    fn default() -> Npad {
        let mut npad = Npad {
            words: vec![0; NPAD_ENTRY_SIZE / 8],
            published: vec![0; NPAD_ENTRY_SIZE / 8],
        };
        npad.put32(STYLE_SET, STYLE_FULL_KEY);
        // HidNpadJoyAssignmentMode_Dual.
        npad.put32(JOY_ASSIGNMENT_MODE, 0);
        // HidColorAttribute_Ok (0), then the main and the sub color.
        npad.put32(FULL_KEY_COLOR + 4, BODY_GRAY);
        npad.put32(FULL_KEY_COLOR + 8, BUTTON_GRAY);
        npad.put32(JOY_COLOR + 4, BODY_NEON_BLUE);
        npad.put32(JOY_COLOR + 8, BUTTON_GRAY);
        npad.put32(JOY_COLOR + 0xc, BODY_NEON_RED);
        npad.put32(JOY_COLOR + 0x10, BUTTON_GRAY);
        npad.put32(DEVICE_TYPE, DEVICE_TYPE_FULL_KEY);
        npad.put64(SYSTEM_PROPERTIES, SYSTEM_PROPERTIES_PRO);
        for i in 0..3 {
            npad.put32(BATTERY_LEVEL + 4 * i, BATTERY_FULL);
        }
        npad.put8(APPLET_FOOTER_UI_TYPE, APPLET_FOOTER_SWITCH_PRO_CONTROLLER);
        for lifo in 0..LIFO_COUNT {
            npad.put64(LIFOS + LIFO_SIZE * lifo + LIFO_BUFFER_COUNT, ENTRIES);
        }
        npad
    }
}

impl Npad {
    fn get64(&self, offset: usize) -> u64 {
        self.words[offset / 8]
    }

    fn put64(&mut self, offset: usize, value: u64) {
        self.words[offset / 8] = value;
    }

    /// Writes the bytes of `value` at `offset`, little-endian, in the
    /// words.
    fn put_bytes(&mut self, offset: usize, value: &[u8]) {
        for (i, &byte) in value.iter().enumerate() {
            let at = offset + i;
            let shift = 8 * (at % 8);
            let word = &mut self.words[at / 8];
            *word = *word & !(0xff << shift) | u64::from(byte) << shift;
        }
    }

    fn put32(&mut self, offset: usize, value: u32) {
        self.put_bytes(offset, &value.to_le_bytes());
    }

    fn put8(&mut self, offset: usize, value: u8) {
        self.put_bytes(offset, &[value]);
    }

    /// The images to write, in order, to change the shared memory from the
    /// published image to the new one. `update_shared_memory` writes the
    /// words of each image from the highest address to the lowest, so the
    /// steps give the order of Ryujinx:
    ///
    /// 1. the sampling number of each new entry, before its state
    ///    (AtomicStorage.SetObject), so that a program that reads the entry
    ///    while it changes sees a new sampling number and reads it again;
    /// 2. the states, then the index of each LIFO;
    /// 3. the count of each LIFO, after its index (RingLifo.Write).
    fn steps(&self) -> [Vec<u64>; 3] {
        let mut step = self.published.clone();
        let lifos = (0..LIFO_COUNT).map(|lifo| LIFOS + LIFO_SIZE * lifo);
        for lifo in lifos.clone() {
            let tail = self.get64(lifo + LIFO_TAIL) as usize;
            let sampling = (lifo + LIFO_STORAGE + LIFO_ENTRY_SIZE * tail) / 8;
            step[sampling] = self.words[sampling];
        }
        let first = step.clone();
        let counts: Vec<usize> = lifos.map(|lifo| (lifo + LIFO_ENTRY_COUNT) / 8).collect();
        for (i, word) in self.words.iter().enumerate() {
            if !counts.contains(&i) {
                step[i] = *word;
            }
        }
        [first, step, self.words.clone()]
    }

    /// Writes a new entry to each LIFO, as Ryujinx does at each update:
    /// `state` to the FullKey LIFO and to the SystemExt LIFO, and an empty
    /// state to the others. The FullKey and SystemExt entries have the
    /// attributes IsConnected and IsWired.
    fn update(&mut self, state: PadState) {
        for lifo in 0..LIFO_COUNT {
            let used = lifo == FULL_KEY_LIFO || lifo == SYSTEM_EXT_LIFO;
            let state = if used { state } else { PadState::default() };
            let attributes = if used {
                ATTRIBUTE_IS_CONNECTED | ATTRIBUTE_IS_WIRED
            } else {
                0
            };
            self.write_entry(LIFOS + LIFO_SIZE * lifo, state, attributes);
        }
    }

    /// Writes an entry to the LIFO at `lifo`, as Ryujinx RingLifo.Write
    /// does: at the index after the newest entry, with the sampling number
    /// of the newest entry plus one; then the index of the new entry, and
    /// the count plus one if the count is below 16.
    fn write_entry(&mut self, lifo: usize, state: PadState, attributes: u32) {
        let tail = self.get64(lifo + LIFO_TAIL);
        let newest = lifo + LIFO_STORAGE + LIFO_ENTRY_SIZE * tail as usize;
        let sampling = self.get64(newest) + 1;
        let index = (tail + 1) % ENTRIES;
        let entry = lifo + LIFO_STORAGE + LIFO_ENTRY_SIZE * index as usize;
        // HidNpadCommonStateAtomicStorage: the sampling number, then
        // HidNpadCommonState: the sampling number, the buttons, the left
        // and the right stick, and the attributes.
        self.put64(entry, sampling);
        self.put64(entry + 8, sampling);
        self.put64(entry + 0x10, state.buttons);
        let stick = |(x, y): (i32, i32)| u64::from(x as u32) | u64::from(y as u32) << 32;
        self.put64(entry + 0x18, stick(state.stick_l));
        self.put64(entry + 0x20, stick(state.stick_r));
        self.put64(entry + 0x28, u64::from(attributes));
        self.put64(lifo + LIFO_TAIL, index);
        let count = self.get64(lifo + LIFO_ENTRY_COUNT);
        if count < ENTRIES - 1 {
            self.put64(lifo + LIFO_ENTRY_COUNT, count + 1);
        }
    }
}

/// A session to hid.
pub struct Hid {
    input: Input,
}

impl Hid {
    /// CreateAppletResource: takes the applet resource user ID, and gives
    /// an IAppletResource.
    fn create_applet_resource(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(AppletResource));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetSupportedNpadStyleSet: takes the style set and the applet
    /// resource user ID.
    fn set_supported_styles(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let styles = input_u32("SetSupportedNpadStyleSet", request)?;
        if styles & STYLE_FULL_KEY == 0 {
            return Err(Error::Unsupported(format!(
                "hid SetSupportedNpadStyleSet {styles:#x}, without the FullKey style: Smac \
                 emulates only a Pro Controller"
            )));
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetSupportedNpadIdType: takes the applet resource user ID, and the
    /// players (u32 HidNpadIdType values) in a pointer buffer.
    fn set_supported_players(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let buffer = request.pointers.first().ok_or_else(|| {
            Error::Unsupported("hid SetSupportedNpadIdType without a pointer buffer".into())
        })?;
        let mut bytes = vec![0; buffer.size as usize];
        context.read(buffer.address, &mut bytes)?;
        let players: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|id| u32::from_le_bytes(*id))
            .collect();
        if !players.contains(&NPAD_ID_NO1) {
            return Err(Error::Unsupported(format!(
                "hid SetSupportedNpadIdType {players:#x?}, without player 1 (No1): Smac \
                 emulates only player 1"
            )));
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// ActivateNpadWithRevision: takes the revision and the applet resource
    /// user ID, and activates the npads.
    fn activate_npad(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        input_u32("ActivateNpadWithRevision", request)?;
        self.input.lock().active = true;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for Hid {
    const NAME: &'static str = "hid";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "CreateAppletResource",
            handler: Hid::create_applet_resource,
        },
        Command {
            id: 100,
            name: "SetSupportedNpadStyleSet",
            handler: Hid::set_supported_styles,
        },
        Command {
            id: 102,
            name: "SetSupportedNpadIdType",
            handler: Hid::set_supported_players,
        },
        Command {
            id: 109,
            name: "ActivateNpadWithRevision",
            handler: Hid::activate_npad,
        },
    ];
}

/// The u32 at the start of the input of `command`.
fn input_u32(command: &str, request: &Request) -> Result<u32, Error> {
    request
        .bytes::<4>(0)
        .map(u32::from_le_bytes)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "hid {command} with {} bytes of input",
                request.data.len()
            ))
        })
}

/// The IAppletResource of hid.
pub struct AppletResource;

impl AppletResource {
    /// GetSharedMemoryHandle: a copy handle to the shared memory of hid,
    /// which the program maps read-only.
    fn shared_memory(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let handle = context.shared_memory(
            SHARED_MEMORY_NAME,
            SHARED_MEMORY_SIZE,
            Permission::READ,
            &Vec::new,
        )?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }
}

impl Service for AppletResource {
    const NAME: &'static str = "IAppletResource";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "GetSharedMemoryHandle",
        handler: AppletResource::shared_memory,
    }];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;

    fn u32_at(npad: &Npad, offset: usize) -> u32 {
        (npad.words[offset / 8] >> (8 * (offset % 8))) as u32
    }

    #[test]
    fn a_connected_npad_is_a_pro_controller() {
        let npad = Npad::default();
        assert_eq!(u32_at(&npad, 0), 1);
        assert_eq!(u32_at(&npad, 4), 0);
        assert_eq!(
            [0x8, 0xc, 0x10].map(|offset| u32_at(&npad, offset)),
            [0, 0x82_8282, 0x0f_0f0f]
        );
        assert_eq!(u32_at(&npad, 0x4188), 1);
        assert_eq!(npad.get64(0x4190), 0x6838);
        assert_eq!(
            [0x419c, 0x41a0, 0x41a4].map(|offset| u32_at(&npad, offset)),
            [4; 3]
        );
        assert_eq!(u32_at(&npad, 0x41ac) & 0xff, 12);
        for lifo in 0..7 {
            let header = 0x28 + 0x350 * lifo;
            assert_eq!(npad.get64(header + 8), 17, "LIFO {lifo}");
            assert_eq!(npad.get64(header + 0x10), 0);
            assert_eq!(npad.get64(header + 0x18), 0);
        }
    }

    /// Each update writes the next entry of each LIFO. The count stops at
    /// 16, and the index wraps after the 17 entries.
    #[test]
    fn updates_write_the_lifos() {
        let mut npad = Npad::default();
        let state = PadState {
            buttons: 1 << 10,
            stick_l: (-32768, 32767),
            stick_r: (0, -1),
        };
        for _ in 0..20 {
            npad.update(state);
        }
        let full_key = 0x28;
        assert_eq!(npad.get64(full_key + 0x10), 20 % 17);
        assert_eq!(npad.get64(full_key + 0x18), 16);
        let newest = full_key + 0x20 + 0x30 * (20 % 17);
        assert_eq!(npad.get64(newest), 20);
        assert_eq!(npad.get64(newest + 8), 20);
        assert_eq!(npad.get64(newest + 0x10), 1 << 10);
        // x in the low word, y in the high word.
        assert_eq!(npad.get64(newest + 0x18), 0x0000_7fff_ffff_8000);
        assert_eq!(npad.get64(newest + 0x20), 0xffff_ffff_0000_0000);
        // IsConnected and IsWired.
        assert_eq!(npad.get64(newest + 0x28), 3);
        // SystemExt has the same state; Handheld an empty one.
        let system_ext = 0x28 + 0x350 * 6 + 0x20 + 0x30 * 3;
        assert_eq!(
            npad.words[system_ext / 8..system_ext / 8 + 6],
            npad.words[newest / 8..newest / 8 + 6]
        );
        let handheld = 0x28 + 0x350 + 0x20 + 0x30 * 3;
        assert_eq!(npad.get64(handheld), 20);
        assert!(
            npad.words[handheld / 8 + 2..handheld / 8 + 6]
                .iter()
                .all(|&word| word == 0)
        );
    }

    /// The first step writes only the sampling numbers of the new entries,
    /// the second everything but the counts, the third the counts.
    #[test]
    fn steps_write_sampling_numbers_then_states_then_counts() {
        let mut npad = Npad::default();
        npad.update(PadState::default());
        npad.published = npad.words.clone();
        npad.update(PadState {
            buttons: 1,
            ..PadState::default()
        });
        let [first, second, third] = npad.steps();
        let changed = |a: &[u64], b: &[u64]| -> Vec<usize> {
            (0..a.len())
                .filter(|&i| a[i] != b[i])
                .map(|i| 8 * i)
                .collect()
        };
        // The second update writes entry 2 of each LIFO.
        let lifos: Vec<usize> = (0..7).map(|lifo| 0x28 + 0x350 * lifo).collect();
        let samplings: Vec<usize> = lifos.iter().map(|lifo| lifo + 0x20 + 0x30 * 2).collect();
        assert_eq!(changed(&npad.published, &first), samplings);
        let counts: Vec<usize> = lifos.iter().map(|lifo| lifo + 0x18).collect();
        assert_eq!(changed(&second, &third), counts);
        assert_eq!(third, npad.words);
    }

    /// A client whose memory has the players of SetSupportedNpadIdType.
    struct Client(Vec<u8>);

    impl Context for Client {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            unreachable!()
        }

        fn output_object(&mut self, _: Box<dyn crate::service::Session>) {}

        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!()
        }

        fn read(&mut self, _: u64, bytes: &mut [u8]) -> Result<(), Error> {
            bytes.copy_from_slice(&self.0);
            Ok(())
        }

        fn uptime(&self) -> Duration {
            unreachable!()
        }

        fn create_event(&mut self) -> crate::event::EventId {
            unreachable!("the service of the test has no events")
        }

        fn event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no events")
        }

        fn signal_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn clear_event(&mut self, _: crate::event::EventId) {
            unreachable!("the service of the test has no events")
        }

        fn shared_memory(
            &mut self,
            _: &'static str,
            _: u64,
            _: Permission,
            _: &dyn Fn() -> Vec<u8>,
        ) -> Result<u32, Error> {
            unreachable!()
        }
    }

    fn request(command: u32, data: &[u8], players: Option<usize>) -> Request {
        Request {
            message_type: 4,
            command,
            data: data.to_vec(),
            pointers: players
                .map(|count| crate::ipc::Buffer {
                    address: 0x1000,
                    size: 4 * count as u64,
                })
                .into_iter()
                .collect(),
            ..Request::default()
        }
    }

    /// The standard styles and players of libnx padConfigureInput are
    /// supported; styles without FullKey and players without player 1 stop
    /// the run with an error.
    #[test]
    fn only_a_pro_controller_as_player_1_is_supported() {
        let input = Input::default();
        let mut hid = Hid {
            input: input.clone(),
        };
        let mut invoke = |command: u32, data: &[u8], players: &[u32]| {
            let bytes = players.iter().flat_map(|id| id.to_le_bytes()).collect();
            let pointer = (command == 102).then_some(players.len());
            hid.invoke(&mut Client(bytes), &request(command, data, pointer))
        };
        // HidNpadStyleSet_NpadStandard, then players No1 and Handheld.
        assert!(invoke(100, &[0x1f, 0, 0, 0], &[]).is_ok());
        assert!(invoke(102, &[0; 8], &[0, 0x20]).is_ok());
        let error = invoke(100, &[0x2, 0, 0, 0], &[]).unwrap_err();
        assert!(
            error.to_string().contains("SetSupportedNpadStyleSet 0x2"),
            "{error}"
        );
        let error = invoke(102, &[0; 8], &[1, 0x20]).unwrap_err();
        assert!(error.to_string().contains("without player 1"), "{error}");
        assert!(!input.lock().active);
        assert!(invoke(109, &[5, 0, 0, 0], &[]).is_ok());
        assert!(input.lock().active);
    }
}
