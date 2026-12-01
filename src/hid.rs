// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! hid, the input service: the controllers of players 1 to 8.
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
//! `Input` has the controller of each player and its state; at the start,
//! player 1 has a Pro Controller. The controllers are connected while the
//! npads are active, as Ryujinx connects them (HidDevices/NpadDevices.cs,
//! Configure and Remap): a handheld controller of player 1 is the Handheld
//! npad, and only in handheld mode; a Joy-Con pair becomes a Pro
//! Controller, or the reverse, if the program supports only the other; a
//! controller whose style or player the program does not support is not
//! connected.
//!
//! Joy-Con 2 controllers have the styles of Joy-Con: the npads of libnx
//! have no styles of their own for them.
//!
//! The offsets in the shared memory are those of libnx hid.h
//! (HidSharedMemory, HidNpadInternalState, HidNpadCommonLifo), as the
//! devkitA64 compiler gives them with offsetof. The values of a connected
//! controller are those of Ryujinx (NpadDevices.cs, SetupNpad and
//! UpdateInput). Npads without a controller keep empty LIFOs, where
//! Ryujinx writes empty entries at each update.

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

/// The npads in the shared memory: ten entries of 0x5000 bytes, for
/// players 1 to 8 (HidNpadIdType_No1 to No8, 0 to 7), then Handheld and
/// Other (libnx hid.c, _hidGetNpadInternalState).
const NPAD_OFFSET: u64 = 0x9a00;
const NPAD_ENTRY_SIZE: usize = 0x5000;
const NPAD_COUNT: usize = 10;
const HANDHELD_ENTRY: usize = 8;
const NPAD_ID_HANDHELD: u32 = 0x20;

/// The players: 1 to 8.
pub const PLAYERS: usize = 8;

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

/// HidNpadStyleTag values of libnx hid.h; the five standard styles are
/// the styles that Ryujinx supports until the program sets them.
const STYLE_FULL_KEY: u32 = 1 << 0;
const STYLE_HANDHELD: u32 = 1 << 1;
const STYLE_JOY_DUAL: u32 = 1 << 2;
const STYLE_JOY_LEFT: u32 = 1 << 3;
const STYLE_JOY_RIGHT: u32 = 1 << 4;
const STYLES_STANDARD: u32 = 0x1f;
/// HidDeviceTypeBits values of libnx hid.h.
const DEVICE_FULL_KEY: u32 = 1 << 0;
const DEVICE_HANDHELD_LEFT: u32 = 1 << 2;
const DEVICE_HANDHELD_RIGHT: u32 = 1 << 3;
const DEVICE_JOY_LEFT: u32 = 1 << 4;
const DEVICE_JOY_RIGHT: u32 = 1 << 5;
/// HidNpadAttribute values of libnx hid.h.
const ATTRIBUTE_IS_CONNECTED: u32 = 1 << 0;
const ATTRIBUTE_IS_WIRED: u32 = 1 << 1;
const ATTRIBUTE_IS_LEFT_CONNECTED: u32 = 1 << 2;
const ATTRIBUTE_IS_RIGHT_CONNECTED: u32 = 1 << 4;
/// HidAppletFooterUiType values of libnx hid.h.
const FOOTER_HANDHELD_JOY_CON_LEFT_ONLY: u8 = 2;
const FOOTER_HANDHELD_JOY_CON_RIGHT_ONLY: u8 = 3;
const FOOTER_HANDHELD_JOY_CON_LEFT_JOY_CON_RIGHT: u8 = 4;
const FOOTER_JOY_DUAL: u8 = 5;
const FOOTER_JOY_DUAL_LEFT_ONLY: u8 = 6;
const FOOTER_JOY_DUAL_RIGHT_ONLY: u8 = 7;
const FOOTER_SWITCH_PRO_CONTROLLER: u8 = 12;
/// NpadSystemProperties values of Ryujinx (NpadSystemProperties.cs):
/// IsPoweredJoyDual, IsPoweredJoyLeft and IsPoweredJoyRight for each
/// controller, and the buttons of each type.
const PROPERTIES_POWERED: u64 = 1 << 3 | 1 << 4 | 1 << 5;
const PROPERTY_ABXY_ORIENTED: u64 = 1 << 11;
const PROPERTY_SL_SR_ORIENTED: u64 = 1 << 12;
const PROPERTY_PLUS: u64 = 1 << 13;
const PROPERTY_MINUS: u64 = 1 << 14;
/// NpadBatteryLevel.Percent100 of Ryujinx.
const BATTERY_FULL: u32 = 4;
/// The colors of Ryujinx (NpadColor.cs): BodyGray and ButtonGray for the
/// Pro Controller, BodyNeonBlue and BodyNeonRed for the Joy-Con.
const BODY_GRAY: u32 = 0x82_8282;
const BUTTON_GRAY: u32 = 0x0f_0f0f;
const BODY_NEON_BLUE: u32 = 0x0a_b9e6;
const BODY_NEON_RED: u32 = 0xff_3c28;

/// A type of controller (Ryujinx ControllerType).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControllerType {
    ProController,
    /// Two Joy-Con on the console. Only player 1 can have it.
    Handheld,
    JoyConPair,
    JoyConLeft,
    JoyConRight,
}

/// The values of a connected controller of one type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TypeValues {
    style: u32,
    device_type: u32,
    properties: u64,
    footer: u8,
    /// The LIFO of the style.
    lifo: usize,
    attributes: u32,
    /// The Joy-Con assignment mode (Ryujinx NpadJoyAssignmentMode): Dual
    /// (0), or Single (1) for one Joy-Con.
    assignment: u32,
}

impl ControllerType {
    /// The values of the type (Ryujinx NpadDevices.cs, SetupNpad and
    /// UpdateInput), in docked mode if `docked`.
    fn values(self, docked: bool) -> TypeValues {
        let full = PROPERTY_ABXY_ORIENTED | PROPERTY_PLUS | PROPERTY_MINUS;
        let (style, device_type, properties, footer, lifo, attributes) = match self {
            ControllerType::ProController => (
                STYLE_FULL_KEY,
                DEVICE_FULL_KEY,
                full,
                FOOTER_SWITCH_PRO_CONTROLLER,
                0,
                ATTRIBUTE_IS_WIRED,
            ),
            ControllerType::Handheld => (
                STYLE_HANDHELD,
                DEVICE_HANDHELD_LEFT | DEVICE_HANDHELD_RIGHT,
                full,
                FOOTER_HANDHELD_JOY_CON_LEFT_JOY_CON_RIGHT,
                1,
                ATTRIBUTE_IS_WIRED,
            ),
            ControllerType::JoyConPair => (
                STYLE_JOY_DUAL,
                DEVICE_JOY_LEFT | DEVICE_JOY_RIGHT,
                full,
                match docked {
                    true => FOOTER_JOY_DUAL,
                    false => FOOTER_HANDHELD_JOY_CON_LEFT_JOY_CON_RIGHT,
                },
                2,
                ATTRIBUTE_IS_LEFT_CONNECTED | ATTRIBUTE_IS_RIGHT_CONNECTED,
            ),
            ControllerType::JoyConLeft => (
                STYLE_JOY_LEFT,
                DEVICE_JOY_LEFT,
                PROPERTY_SL_SR_ORIENTED | PROPERTY_MINUS,
                match docked {
                    true => FOOTER_JOY_DUAL_LEFT_ONLY,
                    false => FOOTER_HANDHELD_JOY_CON_LEFT_ONLY,
                },
                3,
                ATTRIBUTE_IS_LEFT_CONNECTED,
            ),
            ControllerType::JoyConRight => (
                STYLE_JOY_RIGHT,
                DEVICE_JOY_RIGHT,
                PROPERTY_SL_SR_ORIENTED | PROPERTY_PLUS,
                match docked {
                    true => FOOTER_JOY_DUAL_RIGHT_ONLY,
                    false => FOOTER_HANDHELD_JOY_CON_RIGHT_ONLY,
                },
                4,
                ATTRIBUTE_IS_RIGHT_CONNECTED,
            ),
        };
        let single = matches!(
            self,
            ControllerType::JoyConLeft | ControllerType::JoyConRight
        );
        TypeValues {
            style,
            device_type,
            properties: PROPERTIES_POWERED | properties,
            footer,
            lifo,
            attributes: ATTRIBUTE_IS_CONNECTED | attributes,
            assignment: u32::from(single),
        }
    }
}

/// The state of the controller: the HidNpadButton bits, and the sticks
/// from -32767 to 32767 (libnx hid.h, JOYSTICK_MIN and JOYSTICK_MAX).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u64,
    pub stick_l: (i32, i32),
    pub stick_r: (i32, i32),
}

/// The state that the service and the update task share.
#[derive(Debug)]
struct Shared {
    /// True after ActivateNpadWithRevision: the controllers are connected.
    active: bool,
    /// The styles that the program supports.
    supported_styles: u32,
    /// The npad IDs (HidNpadIdType) that the program supports, or all
    /// before it sets them.
    supported_players: Option<Vec<u32>>,
    /// True in docked mode, false in handheld mode.
    docked: bool,
    /// The controller of each player, and its state.
    players: [(Option<ControllerType>, PadState); PLAYERS],
}

impl Default for Shared {
    /// Player 1 has a Pro Controller, in docked mode. The program supports
    /// all standard styles and all players until it says (Ryujinx
    /// NpadDevices: SupportedStyleSets and _supportedPlayers).
    fn default() -> Shared {
        let mut players = [(None, PadState::default()); PLAYERS];
        players[0].0 = Some(ControllerType::ProController);
        Shared {
            active: false,
            supported_styles: STYLES_STANDARD,
            supported_players: None,
            docked: true,
            players,
        }
    }
}

impl Shared {
    /// The npad entry and the type of the controller of `player` while the
    /// npads are active, as Ryujinx connects it (Configure and Remap).
    fn npad(&self, player: usize) -> Option<(usize, ControllerType)> {
        let mut controller = self.players[player].0?;
        let supports = |style: u32| self.supported_styles & style != 0;
        match controller {
            ControllerType::Handheld if self.docked => return None,
            ControllerType::JoyConPair if !supports(STYLE_JOY_DUAL) && supports(STYLE_FULL_KEY) => {
                controller = ControllerType::ProController;
            }
            ControllerType::ProController
                if !supports(STYLE_FULL_KEY) && supports(STYLE_JOY_DUAL) =>
            {
                controller = ControllerType::JoyConPair;
            }
            _ => {}
        }
        let (entry, id) = match controller {
            ControllerType::Handheld => (HANDHELD_ENTRY, NPAD_ID_HANDHELD),
            _ => (player, player as u32),
        };
        let player_supported = self
            .supported_players
            .as_ref()
            .is_none_or(|players| players.contains(&id));
        (self.active && supports(controller.values(self.docked).style) && player_supported)
            .then_some((entry, controller))
    }

    /// The connected controller of each npad entry, and its state.
    fn npads(&self) -> [Option<(ControllerType, PadState)>; NPAD_COUNT] {
        let mut npads = [None; NPAD_COUNT];
        for player in 0..PLAYERS {
            if let Some((entry, controller)) = self.npad(player) {
                npads[entry] = Some((controller, self.players[player].1));
            }
        }
        npads
    }
}

/// The controller input of hid: the controller of each player and its
/// state. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct Input {
    shared: Arc<Mutex<Shared>>,
}

impl Input {
    /// Sets the state of the controller of `player` (0 for player 1),
    /// which the next update writes.
    pub fn set(&self, player: usize, state: PadState) {
        self.lock().players[player].1 = state;
    }

    /// The state of the controller of `player`.
    pub fn get(&self, player: usize) -> PadState {
        self.lock().players[player].1
    }

    /// Gives `player` (0 for player 1) the controller `controller`, or no
    /// controller. Only player 1 can have a handheld controller.
    pub fn connect(&self, player: usize, controller: Option<ControllerType>) -> Result<(), String> {
        if player >= PLAYERS {
            return Err(format!("there is no player {}", player + 1));
        }
        if controller == Some(ControllerType::Handheld) && player != 0 {
            return Err(format!(
                "player {} cannot have a handheld controller",
                player + 1
            ));
        }
        self.lock().players[player].0 = controller;
        Ok(())
    }

    /// Sets docked mode (true) or handheld mode (false). A handheld
    /// controller connects only in handheld mode.
    pub fn set_docked(&self, docked: bool) {
        self.lock().docked = docked;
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
    // The image of each npad entry, and its controller.
    let mut npads: Vec<(Option<ControllerType>, Npad)> =
        (0..NPAD_COUNT).map(|_| (None, Npad::empty())).collect();
    let input = input.clone();
    Box::new(move |context: &mut TaskContext<'_>| {
        let shared = input.lock();
        let (connected, docked) = (shared.npads(), shared.docked);
        drop(shared);
        for (entry, ((controller, npad), now)) in npads.iter_mut().zip(connected).enumerate() {
            let type_now = now.map(|(controller, _)| controller);
            if *controller != type_now {
                // As Ryujinx SetupNpad, a new controller starts from a new
                // npad, and a disconnected one leaves an empty npad.
                *controller = type_now;
                npad.words = match type_now {
                    Some(controller) => Npad::new(controller, docked).words,
                    None => Npad::empty().words,
                };
            } else if type_now.is_none() {
                continue;
            }
            if let Some((controller, state)) = now {
                npad.update(state, controller.values(docked));
            }
            let offset = NPAD_OFFSET + (entry * NPAD_ENTRY_SIZE) as u64;
            for words in npad.steps() {
                if !context.update_shared_memory(SHARED_MEMORY_NAME, offset, &words)? {
                    return Ok(());
                }
            }
            npad.published = npad.words.clone();
        }
        Ok(())
    })
}

/// The image of an npad entry, as 64-bit words.
struct Npad {
    words: Vec<u64>,
    /// The words in the shared memory: the image of the last update that
    /// the task wrote.
    published: Vec<u64>,
}

impl Npad {
    /// An npad without a controller: all zeros.
    fn empty() -> Npad {
        Npad {
            words: vec![0; NPAD_ENTRY_SIZE / 8],
            published: vec![0; NPAD_ENTRY_SIZE / 8],
        }
    }

    /// A connected `controller` with empty LIFOs (Ryujinx SetupNpad).
    fn new(controller: ControllerType, docked: bool) -> Npad {
        let values = controller.values(docked);
        let mut npad = Npad::empty();
        npad.put32(STYLE_SET, values.style);
        npad.put32(JOY_ASSIGNMENT_MODE, values.assignment);
        // HidColorAttribute_Ok (0), then the main and the sub color.
        npad.put32(FULL_KEY_COLOR + 4, BODY_GRAY);
        npad.put32(FULL_KEY_COLOR + 8, BUTTON_GRAY);
        npad.put32(JOY_COLOR + 4, BODY_NEON_BLUE);
        npad.put32(JOY_COLOR + 8, BUTTON_GRAY);
        npad.put32(JOY_COLOR + 0xc, BODY_NEON_RED);
        npad.put32(JOY_COLOR + 0x10, BUTTON_GRAY);
        npad.put32(DEVICE_TYPE, values.device_type);
        npad.put64(SYSTEM_PROPERTIES, values.properties);
        for i in 0..3 {
            npad.put32(BATTERY_LEVEL + 4 * i, BATTERY_FULL);
        }
        npad.put8(APPLET_FOOTER_UI_TYPE, values.footer);
        for lifo in 0..LIFO_COUNT {
            npad.put64(LIFOS + LIFO_SIZE * lifo + LIFO_BUFFER_COUNT, ENTRIES);
        }
        npad
    }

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
    /// `state` with the attributes of the controller to the LIFO of its
    /// style and to the SystemExt LIFO, and an empty state to the others.
    fn update(&mut self, state: PadState, values: TypeValues) {
        for lifo in 0..LIFO_COUNT {
            let used = lifo == values.lifo || lifo == SYSTEM_EXT_LIFO;
            let state = if used { state } else { PadState::default() };
            let attributes = if used { values.attributes } else { 0 };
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
        self.input.lock().supported_styles = styles;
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
        self.input.lock().supported_players = Some(players);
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
        let npad = Npad::new(ControllerType::ProController, true);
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
        let pro = ControllerType::ProController;
        let mut npad = Npad::new(pro, true);
        let state = PadState {
            buttons: 1 << 10,
            stick_l: (-32768, 32767),
            stick_r: (0, -1),
        };
        for _ in 0..20 {
            npad.update(state, pro.values(true));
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
        let values = ControllerType::ProController.values(true);
        let mut npad = Npad::new(ControllerType::ProController, true);
        npad.update(PadState::default(), values);
        npad.published = npad.words.clone();
        let state = PadState {
            buttons: 1,
            ..PadState::default()
        };
        npad.update(state, values);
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

    /// The values of each type, as Ryujinx SetupNpad gives them: style,
    /// device type, system properties, footer (docked and handheld mode),
    /// LIFO and attributes.
    #[test]
    fn each_type_has_its_values() {
        use ControllerType::*;
        let table = [
            (ProController, 0x1, 0x1, 0x6838, (12, 12), 0, 0x3, 0),
            (Handheld, 0x2, 0xc, 0x6838, (4, 4), 1, 0x3, 0),
            (JoyConPair, 0x4, 0x30, 0x6838, (5, 4), 2, 0x15, 0),
            (JoyConLeft, 0x8, 0x10, 0x5038, (6, 2), 3, 0x5, 1),
            (JoyConRight, 0x10, 0x20, 0x3038, (7, 3), 4, 0x11, 1),
        ];
        for (controller, style, device, properties, footers, lifo, attributes, assignment) in table
        {
            let docked = controller.values(true);
            assert_eq!(
                (docked.style, docked.device_type, docked.properties),
                (style, device, properties),
                "{controller:?}"
            );
            assert_eq!((docked.lifo, docked.attributes), (lifo, attributes));
            assert_eq!((docked.footer, controller.values(false).footer), footers);
            assert_eq!(docked.assignment, assignment);
            let npad = Npad::new(controller, true);
            assert_eq!(u32_at(&npad, JOY_ASSIGNMENT_MODE), assignment);
        }
    }

    /// Controllers connect as Ryujinx Remap connects them.
    #[test]
    fn controllers_connect_as_ryujinx_connects_them() {
        let mut shared = Shared::default();
        let pro = ControllerType::ProController;
        // Not before the npads are active.
        assert_eq!(shared.npad(0), None);
        shared.active = true;
        assert_eq!(shared.npad(0), Some((0, pro)));
        // A Pro Controller becomes a Joy-Con pair if the program supports
        // only the pair, and the reverse.
        shared.supported_styles = STYLE_JOY_DUAL;
        assert_eq!(shared.npad(0), Some((0, ControllerType::JoyConPair)));
        shared.supported_styles = STYLE_FULL_KEY;
        shared.players[2].0 = Some(ControllerType::JoyConPair);
        assert_eq!(shared.npad(2), Some((2, pro)));
        // A style that the program does not support.
        shared.players[3].0 = Some(ControllerType::JoyConLeft);
        assert_eq!(shared.npad(3), None);
        // A player that the program does not support.
        shared.supported_styles = STYLES_STANDARD;
        shared.supported_players = Some(vec![0, 1, NPAD_ID_HANDHELD]);
        assert_eq!(shared.npad(2), None);
        // A handheld controller is the Handheld npad, in handheld mode.
        shared.players[0].0 = Some(ControllerType::Handheld);
        assert_eq!(shared.npad(0), None);
        shared.docked = false;
        assert_eq!(
            shared.npad(0),
            Some((HANDHELD_ENTRY, ControllerType::Handheld))
        );
        let npads = shared.npads();
        assert_eq!(npads.iter().filter(|npad| npad.is_some()).count(), 1);
        assert_eq!(
            npads[HANDHELD_ENTRY],
            Some((ControllerType::Handheld, PadState::default()))
        );
    }

    #[test]
    fn only_player_1_can_have_a_handheld_controller() {
        let input = Input::default();
        assert!(input.connect(0, Some(ControllerType::Handheld)).is_ok());
        let error = input
            .connect(1, Some(ControllerType::Handheld))
            .unwrap_err();
        assert_eq!(error, "player 2 cannot have a handheld controller");
        assert_eq!(input.connect(8, None).unwrap_err(), "there is no player 9");
    }

    /// The program sets the styles and players that it supports, and then
    /// activates the npads.
    #[test]
    fn the_program_sets_what_it_supports() {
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
        assert!(invoke(100, &[0x2, 0, 0, 0], &[]).is_ok());
        assert!(invoke(102, &[0; 8], &[0, 0x20]).is_ok());
        assert_eq!(input.lock().supported_styles, 0x2);
        assert_eq!(input.lock().supported_players, Some(vec![0, 0x20]));
        assert!(!input.lock().active);
        assert!(invoke(109, &[5, 0, 0, 0], &[]).is_ok());
        assert!(input.lock().active);
    }
}
