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
//!
//! Each controller has six-axis sensors (motion): one, or two for a Joy-Con
//! pair. `Input` has the acceleration and angular velocity of each sensor,
//! and the update writes them to the six-axis LIFO of the style, with the
//! angle and direction that it integrates from the angular velocity
//! (`Orientation`). The program finds the LIFO from the handle that libnx
//! hidGetSixAxisSensorHandles makes, without IPC.
//!
//! The host mouse is the mouse of hid (`MouseState`), when the input
//! config connects it. After ActivateMouse, the update writes it to the
//! mouse LIFO of the shared memory.
//!
//! Each controller also has two vibration devices, left and right. The
//! program sends vibration values for them (SendVibrationValue and
//! SendVibrationValues), which `Input` keeps for the host
//! (smac::gamepads), and a `RumbleWaker` tells the host of each change.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::{RESULT_SUCCESS, Task, TaskContext};
use crate::memory_map::Permission;
use crate::service::{Command, Context, Registry, Service, undocumented};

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

// The six-axis LIFOs of an npad entry (HidNpadInternalState): FullKey,
// Handheld, JoyDual left, JoyDual right, JoyLeft and JoyRight, each a
// HidNpadSixAxisSensorLifo: the header of the LIFOs above, then 17
// HidSixAxisSensorStateAtomicStorage.
const SIX_AXIS_LIFOS: usize = 0x1758;
const SIX_AXIS_LIFO_SIZE: usize = 0x708;
const SIX_AXIS_LIFO_COUNT: usize = 6;
const SIX_AXIS_ENTRY_SIZE: usize = 0x68;
const SIX_AXIS_JOY_DUAL_RIGHT: usize = 3;

// HidSixAxisSensorState, after the sampling number of its atomic storage.
const SIX_AXIS_DELTA_TIME: usize = 0x0;
const SIX_AXIS_SAMPLING: usize = 0x8;
const SIX_AXIS_ACCELERATION: usize = 0x10;
const SIX_AXIS_ANGULAR_VELOCITY: usize = 0x1c;
const SIX_AXIS_ANGLE: usize = 0x28;
const SIX_AXIS_DIRECTION: usize = 0x34;
const SIX_AXIS_ATTRIBUTES: usize = 0x58;
const SIX_AXIS_IS_CONNECTED: u32 = 1 << 0;

/// The longest time between updates that turns the sensors: as yuzu
/// ignores longer times (motion_input.cpp, UpdateRotation and
/// UpdateOrientation), a pause of the host does not turn them.
const LONGEST_TURN: Duration = Duration::from_millis(100);

/// The six-axis sensors of a controller: the sensor of the controller, or
/// the left and the right Joy-Con of a pair.
pub const SENSORS: usize = 2;

// The mouse (libnx hid.h HidMouseSharedMemoryFormat), after the debug pad
// (0x400 bytes) and the touch screen (0x3000 bytes): a HidMouseLifo, whose
// HidMouseStateAtomicStorage entries have the size of those of the npads.
const MOUSE_OFFSET: u64 = 0x3400;
const MOUSE_SIZE: usize = 0x400;

// HidMouseState, after the sampling number of its atomic storage.
const MOUSE_SAMPLING: usize = 0x0;
const MOUSE_X: usize = 0x8;
const MOUSE_Y: usize = 0xc;
const MOUSE_DELTA_X: usize = 0x10;
const MOUSE_DELTA_Y: usize = 0x14;
const MOUSE_WHEEL_DELTA_X: usize = 0x18;
const MOUSE_WHEEL_DELTA_Y: usize = 0x1c;
const MOUSE_BUTTONS: usize = 0x20;
const MOUSE_ATTRIBUTES: usize = 0x24;
const MOUSE_IS_CONNECTED: u32 = 1 << 1;

// The keyboard (libnx hid.h HidKeyboardSharedMemoryFormat), after the mouse:
// a HidKeyboardLifo, whose HidKeyboardStateAtomicStorage entries are the
// sampling number and a HidKeyboardState of 0x30 bytes.
const KEYBOARD_OFFSET: u64 = 0x3800;
const KEYBOARD_SIZE: usize = 0x400;
const KEYBOARD_ENTRY_SIZE: usize = 0x38;

// HidKeyboardState, after the sampling number of its atomic storage.
const KEYBOARD_SAMPLING: usize = 0x0;

/// The vibration devices of a controller: left (0) and right (1), the
/// device index of libnx HidVibrationDeviceHandle.
pub const VIBRATION_DEVICES: usize = 2;

// libnx HidVibrationDeviceType and HidVibrationDevicePosition.
const VIBRATION_LINEAR_RESONANT_ACTUATOR: u32 = 1;
const VIBRATION_POSITION_LEFT: u32 = 1;
const VIBRATION_POSITION_RIGHT: u32 = 2;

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
    /// The six-axis LIFO of each sensor of the controller.
    six_axis: [Option<usize>; SENSORS],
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
        // The six-axis LIFOs in the order of the LIFOs of the styles, and
        // the right Joy-Con of a pair (libnx hidGetSixAxisSensorStates).
        let six_axis = match self {
            ControllerType::JoyConPair => [Some(2), Some(SIX_AXIS_JOY_DUAL_RIGHT)],
            _ => [Some([0, 1, 2, 4, 5][lifo]), None],
        };
        TypeValues {
            style,
            device_type,
            properties: PROPERTIES_POWERED | properties,
            footer,
            lifo,
            six_axis,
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

/// The motion of a six-axis sensor, in the axes of the controller:
/// the acceleration in g and the angular velocity in rotations per second
/// (libnx HidSixAxisSensorState; the units of Ryujinx NpadController,
/// GetHLEMotionState, and of yuzu).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Motion {
    pub acceleration: [f32; 3],
    pub angular_velocity: [f32; 3],
}

impl Default for Motion {
    /// A controller at rest, face up: 1 g along -z, and no rotation (yuzu
    /// six_axis.cpp, the state of a sensor without motion).
    fn default() -> Motion {
        Motion {
            acceleration: [0.0, 0.0, -1.0],
            angular_velocity: [0.0; 3],
        }
    }
}

/// The state of the mouse: the position on the screen of 1280 by 720
/// points, the buttons (libnx HidMouseButton bits), and the sums of the
/// moves of the wheel, from which the update gives the moves since the
/// last entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseState {
    pub x: i32,
    pub y: i32,
    pub buttons: u32,
    pub wheel: (i32, i32),
}

/// A vibration value (libnx HidVibrationValue): the amplitude, from 0 to
/// 1, and the frequency in Hz of the low and the high band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vibration {
    pub amp_low: f32,
    pub freq_low: f32,
    pub amp_high: f32,
    pub freq_high: f32,
}

impl Default for Vibration {
    /// No vibration, at the frequencies of yuzu's default value
    /// (hid_types.h, DEFAULT_VIBRATION_VALUE).
    fn default() -> Vibration {
        Vibration {
            amp_low: 0.0,
            freq_low: 160.0,
            amp_high: 0.0,
            freq_high: 320.0,
        }
    }
}

impl Vibration {
    /// The value in the 16 bytes `bytes`: four little-endian f32.
    fn from_bytes(bytes: &[u8; 16]) -> Vibration {
        let at = |i: usize| f32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap());
        Vibration {
            amp_low: at(0),
            freq_low: at(1),
            amp_high: at(2),
            freq_high: at(3),
        }
    }
}

/// A function that runs after a vibration value of a player changes, for
/// example to wake the thread of the host gamepads.
#[derive(Clone)]
pub struct RumbleWaker(pub Arc<dyn Fn() + Send + Sync>);

impl fmt::Debug for RumbleWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RumbleWaker")
    }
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
    /// The motion of the sensors of each player.
    motion: [[Motion; SENSORS]; PLAYERS],
    /// True for a player whose source of motion gave its second sensor.
    second_sensor: [bool; PLAYERS],
    /// The vibration value of each vibration device of each player.
    vibration: [[Vibration; VIBRATION_DEVICES]; PLAYERS],
    rumble_waker: Option<RumbleWaker>,
    /// The mouse, if the input config connects it.
    mouse: Option<MouseState>,
    /// True after ActivateMouse: the update writes the mouse.
    mouse_active: bool,
    /// True after ActivateKeyboard: the update writes the keyboard.
    keyboard_active: bool,
    /// The NpadJoyHoldType: 0 vertical, 1 horizontal (Eden
    /// npad_types.h). It is vertical until the program sets it (Eden
    /// npad_data.cpp).
    hold_type: u64,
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
            motion: [[Motion::default(); SENSORS]; PLAYERS],
            second_sensor: [false; PLAYERS],
            vibration: [[Vibration::default(); VIBRATION_DEVICES]; PLAYERS],
            rumble_waker: None,
            hold_type: 0,
            mouse: None,
            mouse_active: false,
            keyboard_active: false,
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

    /// The motion of the sensors of `player`. A source with one sensor
    /// gives it to both sensors, so both Joy-Con of a pair move, as
    /// Ryujinx gives the left motion to the right Joy-Con of a gamepad that
    /// is not a pair, and of a DSU slot with MirrorInput
    /// (NpadController.cs).
    fn motions(&self, player: usize) -> [Motion; SENSORS] {
        let [first, second] = self.motion[player];
        [
            first,
            if self.second_sensor[player] {
                second
            } else {
                first
            },
        ]
    }

    /// The connected controller of each npad entry, its state and its
    /// motion.
    fn npads(&self) -> [Option<(ControllerType, PadState, [Motion; SENSORS])>; NPAD_COUNT] {
        let mut npads = [None; NPAD_COUNT];
        for player in 0..PLAYERS {
            if let Some((entry, controller)) = self.npad(player) {
                npads[entry] = Some((controller, self.players[player].1, self.motions(player)));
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

    /// Sets the motion of the sensor `sensor` (below `SENSORS`) of the
    /// controller of `player`, which the next update writes. Until a
    /// source sets the second sensor, it has the motion of the first.
    pub fn set_motion(&self, player: usize, sensor: usize, motion: Motion) {
        let mut shared = self.lock();
        shared.motion[player][sensor] = motion;
        shared.second_sensor[player] |= sensor == 1;
    }

    /// Puts the sensors of the controller of `player` at rest, for
    /// example when its source of motion goes away. The second sensor
    /// then has the motion of the first again.
    pub fn reset_motion(&self, player: usize) {
        let mut shared = self.lock();
        shared.motion[player] = [Motion::default(); SENSORS];
        shared.second_sensor[player] = false;
    }

    /// The motion of the sensor `sensor` of the controller of `player`.
    pub fn motion(&self, player: usize, sensor: usize) -> Motion {
        self.lock().motion[player][sensor]
    }

    /// Connects the mouse, at the top left with no buttons, or takes it
    /// away.
    pub fn connect_mouse(&self, connected: bool) {
        self.lock().mouse = connected.then(MouseState::default);
    }

    /// Changes the state of the mouse with `change`, if it is connected.
    pub fn update_mouse(&self, change: impl FnOnce(&mut MouseState)) {
        if let Some(mouse) = &mut self.lock().mouse {
            change(mouse);
        }
    }

    /// The state of the mouse, if it is connected.
    pub fn mouse(&self) -> Option<MouseState> {
        self.lock().mouse
    }

    /// The vibration values of the left and the right vibration device of
    /// the controller of `player`.
    pub fn vibration(&self, player: usize) -> [Vibration; VIBRATION_DEVICES] {
        self.lock().vibration[player]
    }

    /// Sets the function that runs after each change of a vibration value,
    /// or none.
    pub fn set_rumble_waker(&self, waker: Option<RumbleWaker>) {
        self.lock().rumble_waker = waker;
    }

    /// Sets the vibration value of the device `device` (below
    /// `VIBRATION_DEVICES`) of the controller of `player`, as a program
    /// does, and runs the rumble waker if the value changes.
    pub fn set_vibration(&self, player: usize, device: usize, value: Vibration) {
        let mut shared = self.lock();
        if shared.vibration[player][device] == value {
            return;
        }
        shared.vibration[player][device] = value;
        let waker = shared.rumble_waker.clone();
        drop(shared);
        if let Some(RumbleWaker(wake)) = waker {
            wake();
        }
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

    /// The npad ID (HidNpadIdType) of the controller of `player`, if it has
    /// one that connects: Handheld for a handheld controller in handheld
    /// mode, else the number of the player, 0 for player 1.
    pub fn npad_id(&self, player: usize) -> Option<u32> {
        let shared = self.lock();
        match shared.players[player].0? {
            ControllerType::Handheld if shared.docked => None,
            ControllerType::Handheld => Some(NPAD_ID_HANDHELD),
            _ => Some(player as u32),
        }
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
    // The image of the mouse, and the state of its last entry.
    let mut mouse = (
        Image::new(MOUSE_SIZE, vec![Lifo::mouse()]),
        MouseState::default(),
    );
    // The image of the keyboard.
    let mut keyboard = Image::new(KEYBOARD_SIZE, vec![Lifo::keyboard()]);
    // The time of the last update.
    let mut last: Option<Instant> = None;
    let input = input.clone();
    Box::new(move |context: &mut TaskContext<'_>| {
        // The kernel can run the task late: the sensors turn for the time
        // since the last update, as Ryujinx (MotionInput) and Eden
        // (sdl_driver.cpp, UpdateMotion) use measured times.
        let now = Instant::now();
        let elapsed = last.map_or(UPDATE_PERIOD, |last| now - last);
        last = Some(now);
        let shared = input.lock();
        let (connected, docked) = (shared.npads(), shared.docked);
        let (mouse_now, mouse_active) = (shared.mouse, shared.mouse_active);
        let keyboard_active = shared.keyboard_active;
        drop(shared);
        if keyboard_active {
            update_keyboard(&mut keyboard);
            for words in keyboard.steps() {
                if !context.update_shared_memory(SHARED_MEMORY_NAME, KEYBOARD_OFFSET, &words)? {
                    return Ok(());
                }
            }
            keyboard.published = keyboard.words.clone();
        }
        if mouse_active {
            let (image, last) = &mut mouse;
            update_mouse(image, last, mouse_now);
            for words in image.steps() {
                if !context.update_shared_memory(SHARED_MEMORY_NAME, MOUSE_OFFSET, &words)? {
                    return Ok(());
                }
            }
            image.published = image.words.clone();
        }
        for (entry, ((controller, npad), now)) in npads.iter_mut().zip(connected).enumerate() {
            let type_now = now.map(|(controller, _, _)| controller);
            if *controller != type_now {
                // As Ryujinx SetupNpad, a new controller starts from a new
                // npad, and a disconnected one leaves an empty npad.
                *controller = type_now;
                let new = match type_now {
                    Some(controller) => Npad::new(controller, docked),
                    None => Npad::empty(),
                };
                // The shared memory keeps the words of the old npad.
                let published = std::mem::take(&mut npad.published);
                *npad = new;
                npad.published = published;
            } else if type_now.is_none() && npad.published == npad.words {
                continue;
            }
            if let Some((controller, state, motion)) = now {
                npad.update(state, motion, controller.values(docked), elapsed);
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

/// A LIFO of an npad entry: its offset and the size of its entries.
#[derive(Clone, Copy, Debug)]
struct Lifo {
    offset: usize,
    entry_size: usize,
}

impl Lifo {
    /// The LIFO of the style with index `lifo` (HidNpadCommonLifo).
    fn common(lifo: usize) -> Lifo {
        Lifo {
            offset: LIFOS + LIFO_SIZE * lifo,
            entry_size: LIFO_ENTRY_SIZE,
        }
    }

    /// The six-axis LIFO with index `lifo` (HidNpadSixAxisSensorLifo).
    fn six_axis(lifo: usize) -> Lifo {
        Lifo {
            offset: SIX_AXIS_LIFOS + SIX_AXIS_LIFO_SIZE * lifo,
            entry_size: SIX_AXIS_ENTRY_SIZE,
        }
    }

    /// The mouse LIFO, at the start of its region.
    fn mouse() -> Lifo {
        Lifo {
            offset: 0,
            entry_size: LIFO_ENTRY_SIZE,
        }
    }

    /// The keyboard LIFO, at the start of its region.
    fn keyboard() -> Lifo {
        Lifo {
            offset: 0,
            entry_size: KEYBOARD_ENTRY_SIZE,
        }
    }

    /// All LIFOs of an npad entry.
    fn all() -> impl Iterator<Item = Lifo> + Clone {
        let common = (0..LIFO_COUNT).map(Lifo::common);
        common.chain((0..SIX_AXIS_LIFO_COUNT).map(Lifo::six_axis))
    }

    /// The offset of the entry with index `index`.
    fn entry(self, index: u64) -> usize {
        self.offset + LIFO_STORAGE + self.entry_size * index as usize
    }
}

/// The orientation of a sensor, which the update integrates from its
/// angular velocity.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Orientation {
    /// The rotation from the axes of the controller to its start, as a
    /// unit quaternion: w, x, y, z.
    rotation: [f32; 4],
    /// The angle about each axis in rotations (HidSixAxisSensorState
    /// angle): the sum of the angular velocity over time, as Ryujinx
    /// MotionInput and yuzu MotionInput (UpdateRotation) give it.
    angle: [f32; 3],
}

impl Default for Orientation {
    fn default() -> Orientation {
        Orientation {
            rotation: [1.0, 0.0, 0.0, 0.0],
            angle: [0.0; 3],
        }
    }
}

impl Orientation {
    /// Turns the sensor with `angular_velocity` (rotations per second) for
    /// `seconds`: the rotation about its axis in the axes of the
    /// controller, which is exact for a constant angular velocity.
    fn turn(&mut self, angular_velocity: [f32; 3], seconds: f32) {
        for (angle, velocity) in self.angle.iter_mut().zip(angular_velocity) {
            *angle += velocity * seconds;
        }
        let [x, y, z] = angular_velocity.map(|velocity| velocity * std::f32::consts::TAU);
        let speed = (x * x + y * y + z * z).sqrt();
        if speed == 0.0 {
            return;
        }
        let half = speed * seconds / 2.0;
        let (sin, cos) = half.sin_cos();
        let step = [cos, x / speed * sin, y / speed * sin, z / speed * sin];
        let [w, x, y, z] = multiply(self.rotation, step);
        let norm = (w * w + x * x + y * y + z * z).sqrt();
        self.rotation = [w / norm, x / norm, y / norm, z / norm];
    }

    /// The direction (HidSixAxisSensorState direction): row i is axis i of
    /// the controller in the axes of its start, as Ryujinx writes the rows
    /// of Matrix4x4.CreateFromQuaternion (NpadController.cs,
    /// GetHLEMotionState).
    fn direction(&self) -> [[f32; 3]; 3] {
        let [w, x, y, z] = self.rotation;
        [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y + w * z),
                2.0 * (x * z - w * y),
            ],
            [
                2.0 * (x * y - w * z),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z + w * x),
            ],
            [
                2.0 * (x * z + w * y),
                2.0 * (y * z - w * x),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ]
    }
}

/// The Hamilton product of the quaternions `a` and `b` (w, x, y, z).
fn multiply(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [aw, ax, ay, az] = a;
    let [bw, bx, by, bz] = b;
    [
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    ]
}

/// Writes a new entry to the mouse LIFO of `image`, as Ryujinx does
/// (MouseDevice.cs, Update): the state of a connected mouse `now`, with the
/// moves since `last`, the state of the last entry, and IsConnected; or an
/// empty state. The first update fills the other 16 entries with empty
/// states first, as Ryujinx ActivateMouse does "to avoid issues with some
/// games" (IHidServer.cs).
fn update_mouse(image: &mut Image, last: &mut MouseState, now: Option<MouseState>) {
    if image.get64(LIFO_BUFFER_COUNT) == 0 {
        image.set_buffer_counts();
        for _ in 1..ENTRIES {
            image.push(Lifo::mouse(), |image, at, sampling| {
                image.put64(at + MOUSE_SAMPLING, sampling);
            });
        }
    }
    let previous = *last;
    *last = now.unwrap_or_default();
    image.push(Lifo::mouse(), |image, at, sampling| {
        image.put64(at + MOUSE_SAMPLING, sampling);
        let Some(now) = now else {
            return;
        };
        let put = |image: &mut Image, offset, value: i32| image.put32(at + offset, value as u32);
        put(image, MOUSE_X, now.x);
        put(image, MOUSE_Y, now.y);
        put(image, MOUSE_DELTA_X, now.x - previous.x);
        put(image, MOUSE_DELTA_Y, now.y - previous.y);
        put(image, MOUSE_WHEEL_DELTA_X, now.wheel.0 - previous.wheel.0);
        put(image, MOUSE_WHEEL_DELTA_Y, now.wheel.1 - previous.wheel.1);
        image.put32(at + MOUSE_BUTTONS, now.buttons);
        image.put32(at + MOUSE_ATTRIBUTES, MOUSE_IS_CONNECTED);
    });
}

/// Writes the next entry of the keyboard: the sampling number only, with
/// no keys and not connected, as Eden writes it while its keyboard is not
/// enabled (keyboard.cpp, Keyboard::OnUpdate). The keyboard of the host
/// goes to the controllers of the input config, not to a keyboard of the
/// program. The first update also fills the LIFO, as the mouse does.
fn update_keyboard(image: &mut Image) {
    if image.get64(LIFO_BUFFER_COUNT) == 0 {
        image.set_buffer_counts();
        for _ in 1..ENTRIES {
            image.push(Lifo::keyboard(), |image, at, sampling| {
                image.put64(at + KEYBOARD_SAMPLING, sampling);
            });
        }
    }
    image.push(Lifo::keyboard(), |image, at, sampling| {
        image.put64(at + KEYBOARD_SAMPLING, sampling);
    });
}

/// The image of a region of the shared memory with LIFOs, as 64-bit
/// words.
struct Image {
    words: Vec<u64>,
    /// The words in the shared memory: the image of the last update that
    /// the task wrote.
    published: Vec<u64>,
    lifos: Vec<Lifo>,
}

/// The image of an npad entry, and the orientations of its sensors.
struct Npad {
    image: Image,
    /// The orientation of each sensor.
    orientations: [Orientation; SENSORS],
}

impl Deref for Npad {
    type Target = Image;

    fn deref(&self) -> &Image {
        &self.image
    }
}

impl DerefMut for Npad {
    fn deref_mut(&mut self) -> &mut Image {
        &mut self.image
    }
}

impl Npad {
    /// An npad without a controller: zeros, but for the total entries of
    /// each LIFO, which the shared memory of Eden has for every npad (its
    /// Lifo type starts with total_buffer_count = the entries; the SDK of
    /// Switch 2 programs reads the LIFOs of npads with no controller too).
    fn empty() -> Npad {
        let mut image = Image::new(NPAD_ENTRY_SIZE, Lifo::all().collect());
        image.set_buffer_counts();
        Npad {
            image,
            orientations: [Orientation::default(); SENSORS],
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
        npad.set_buffer_counts();
        npad
    }

    /// Writes a new entry to each LIFO, as Ryujinx does at each update:
    /// `state` with the attributes of the controller to the LIFO of its
    /// style and to the SystemExt LIFO, and an empty state to the others;
    /// the `motion` of each sensor to its six-axis LIFO, and an empty state
    /// to the others (NpadDevices.cs, UpdateSixAxis). Each sensor turns for
    /// `elapsed`, the time since the last update, first, unless it is
    /// longer than `LONGEST_TURN`.
    fn update(
        &mut self,
        state: PadState,
        motion: [Motion; SENSORS],
        values: TypeValues,
        elapsed: Duration,
    ) {
        for lifo in 0..LIFO_COUNT {
            let used = lifo == values.lifo || lifo == SYSTEM_EXT_LIFO;
            let state = if used { state } else { PadState::default() };
            let attributes = if used { values.attributes } else { 0 };
            self.push(Lifo::common(lifo), |npad, at, sampling| {
                // HidNpadCommonState: the sampling number, the buttons, the
                // left and the right stick, and the attributes.
                npad.put64(at, sampling);
                npad.put64(at + 0x8, state.buttons);
                let stick = |(x, y): (i32, i32)| u64::from(x as u32) | u64::from(y as u32) << 32;
                npad.put64(at + 0x10, stick(state.stick_l));
                npad.put64(at + 0x18, stick(state.stick_r));
                npad.put64(at + 0x20, u64::from(attributes));
            });
        }
        if elapsed <= LONGEST_TURN {
            for (orientation, motion) in self.orientations.iter_mut().zip(motion) {
                orientation.turn(motion.angular_velocity, elapsed.as_secs_f32());
            }
        }
        for lifo in 0..SIX_AXIS_LIFO_COUNT {
            let sensor = values.six_axis.iter().position(|&used| used == Some(lifo));
            let sensor = sensor.map(|sensor| (motion[sensor], self.orientations[sensor]));
            self.push(Lifo::six_axis(lifo), |npad, at, sampling| {
                npad.put64(at + SIX_AXIS_SAMPLING, sampling);
                let Some((motion, orientation)) = sensor else {
                    return;
                };
                // The time since the last update, as yuzu writes the time
                // between its updates (six_axis.cpp, OnUpdate).
                npad.put64(at + SIX_AXIS_DELTA_TIME, elapsed.as_nanos() as u64);
                npad.put_floats(at + SIX_AXIS_ACCELERATION, &motion.acceleration);
                npad.put_floats(at + SIX_AXIS_ANGULAR_VELOCITY, &motion.angular_velocity);
                npad.put_floats(at + SIX_AXIS_ANGLE, &orientation.angle);
                npad.put_floats(
                    at + SIX_AXIS_DIRECTION,
                    orientation.direction().as_flattened(),
                );
                npad.put32(at + SIX_AXIS_ATTRIBUTES, SIX_AXIS_IS_CONNECTED);
            });
        }
    }
}

impl Image {
    /// A region of `size` bytes of zeros, with `lifos`.
    fn new(size: usize, lifos: Vec<Lifo>) -> Image {
        Image {
            words: vec![0; size / 8],
            published: vec![0; size / 8],
            lifos,
        }
    }

    /// Sets the buffer count of each LIFO: 17 entries.
    fn set_buffer_counts(&mut self) {
        for lifo in self.lifos.clone() {
            self.put64(lifo.offset + LIFO_BUFFER_COUNT, ENTRIES);
        }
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

    fn put_floats(&mut self, offset: usize, values: &[f32]) {
        for (i, value) in values.iter().enumerate() {
            self.put_bytes(offset + 4 * i, &value.to_le_bytes());
        }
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
        for &lifo in &self.lifos {
            let tail = self.get64(lifo.offset + LIFO_TAIL);
            let sampling = lifo.entry(tail) / 8;
            step[sampling] = self.words[sampling];
        }
        let first = step.clone();
        let counts: Vec<usize> = self
            .lifos
            .iter()
            .map(|lifo| (lifo.offset + LIFO_ENTRY_COUNT) / 8)
            .collect();
        for (i, word) in self.words.iter().enumerate() {
            if !counts.contains(&i) {
                step[i] = *word;
            }
        }
        [first, step, self.words.clone()]
    }

    /// Writes an entry to `lifo`, as Ryujinx RingLifo.Write does: at the
    /// index after the newest entry, an empty entry with the sampling
    /// number of the newest entry plus one, then `state` writes the state
    /// at the offset that it gets, with that sampling number; then the
    /// index of the new entry, and the count plus one if the count is
    /// below 16.
    fn push(&mut self, lifo: Lifo, state: impl FnOnce(&mut Image, usize, u64)) {
        let tail = self.get64(lifo.offset + LIFO_TAIL);
        let sampling = (self.get64(lifo.entry(tail)) >> 1) + 1;
        let index = (tail + 1) % ENTRIES;
        let entry = lifo.entry(index);
        self.words[entry / 8..(entry + lifo.entry_size) / 8].fill(0);
        // The atomic storage: the sampling number times 2, then the state.
        // The storage number is a sequence lock: the SDK reads it, and
        // reads the entry again while its bit 0 is set (a write in
        // progress); Eden and Lichii write the sampling number shifted left
        // by 1 (hid_core/resources/ring_lifo.h, WriteNextEntry). libnx only
        // compares it before and after its copy.
        self.put64(entry, sampling << 1);
        state(self, entry + 8, sampling);
        self.put64(lifo.offset + LIFO_TAIL, index);
        let count = self.get64(lifo.offset + LIFO_ENTRY_COUNT);
        if count < ENTRIES - 1 {
            self.put64(lifo.offset + LIFO_ENTRY_COUNT, count + 1);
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

    /// StartSixAxisSensor and StopSixAxisSensor: take a six-axis sensor
    /// handle and the applet resource user ID (libnx hid.c,
    /// hidStartSixAxisSensor). The update writes the sensors of each
    /// controller at all times, so they only check the handle, as Ryujinx
    /// gives success without an effect (IHidServer.cs, StartSixAxisSensor
    /// and StopSixAxisSensor).
    fn start_six_axis(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        six_axis_handle("StartSixAxisSensor", request)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    fn stop_six_axis(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        six_axis_handle("StopSixAxisSensor", request)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// DisconnectNpad (107): takes a u32 npad ID and the applet resource
    /// user ID (libnx hid.c, hidDisconnectNpad), and disconnects the
    /// controller of the npad, as Eden does (npad.cpp, DisconnectNpad): a
    /// player loses its controller, and Handheld loses the handheld
    /// controller of player 1.
    fn disconnect_npad(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let npad = input_u32("DisconnectNpad", request)?;
        let mut shared = self.input.lock();
        let player = match npad {
            NPAD_ID_HANDHELD => {
                (shared.players[0].0 == Some(ControllerType::Handheld)).then_some(0)
            }
            npad if (npad as usize) < PLAYERS => Some(npad as usize),
            npad => {
                return Err(Error::Unsupported(format!(
                    "hid DisconnectNpad of the npad ID {npad:#x}"
                )));
            }
        };
        if let Some(player) = player {
            shared.players[player].0 = None;
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetNpadJoyHoldType (120): takes the applet resource user ID and the
    /// u64 NpadJoyHoldType (libnx hid.c, _hidCmdInU64AruidNoOut). Smac
    /// keeps it for GetNpadJoyHoldType; the controllers of Smac do not
    /// depend on it.
    fn set_hold_type(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let hold_type = request.bytes::<8>(8).map(u64::from_le_bytes);
        let Some(hold_type @ 0..=1) = hold_type else {
            return Err(Error::Unsupported(format!(
                "hid SetNpadJoyHoldType with the hold type {hold_type:?}"
            )));
        };
        self.input.lock().hold_type = hold_type;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetNpadJoyHoldType (121): takes the applet resource user ID, and
    /// gives the u64 NpadJoyHoldType.
    fn hold_type(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: self.input.lock().hold_type.to_le_bytes().to_vec(),
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }

    /// SetGyroscopeZeroDriftMode: takes a six-axis sensor handle, a drift
    /// mode (0 loose, 1 standard, 2 tight: Eden hid_types.h,
    /// GyroscopeZeroDriftMode) and the applet resource user ID. Smac gives
    /// host motion without drift correction, so the mode has no effect.
    fn set_zero_drift_mode(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const COMMAND: &str = "SetGyroscopeZeroDriftMode";
        six_axis_handle(COMMAND, request)?;
        let mode = request.bytes::<4>(4).map(u32::from_le_bytes);
        if !matches!(mode, Some(0..=2)) {
            return Err(Error::Unsupported(format!(
                "hid {COMMAND} with the drift mode {mode:?}"
            )));
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Command 214: Switchbrew gives no arguments. Lichii and Eglantine
    /// call it SendVibrationValuesInMode, know its layout only from
    /// captures, and give success without output in all cases
    /// (hid_server.cpp: Lichii SendNx2VibrationValues, Eglantine
    /// SendVibrationValuesInMode). Smac does the same and sends no rumble.
    fn unknown_214(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "hid 214", Vec::new())
    }

    /// GetVibrationDeviceInfo: takes a vibration device handle, and gives
    /// the type and the position of the device (libnx
    /// hidGetVibrationDeviceInfo, HidVibrationDeviceInfo): a linear
    /// resonant actuator, left or right by its device index, as Ryujinx
    /// gives them (IHidServer.cs).
    fn vibration_device_info(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let handle = input_u32("GetVibrationDeviceInfo", request)?;
        let (_, device) = vibration_handle("GetVibrationDeviceInfo", handle)?;
        let position = [VIBRATION_POSITION_LEFT, VIBRATION_POSITION_RIGHT][device];
        let mut data = VIBRATION_LINEAR_RESONANT_ACTUATOR.to_le_bytes().to_vec();
        data.extend_from_slice(&position.to_le_bytes());
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// SendVibrationValue: takes a vibration device handle, a vibration
    /// value, padding and the applet resource user ID (libnx
    /// hidSendVibrationValue).
    fn send_vibration(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let command = "SendVibrationValue";
        let handle = input_u32(command, request)?;
        let (player, device) = vibration_handle(command, handle)?;
        let value = request.bytes::<16>(4).ok_or_else(|| {
            Error::Unsupported(format!(
                "hid {command} with {} bytes of input",
                request.data.len()
            ))
        })?;
        self.input
            .set_vibration(player, device, Vibration::from_bytes(&value));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// CreateActiveVibrationDeviceList: gives an IActiveVibrationDeviceList.
    fn create_vibration_list(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(ActiveVibrationDeviceList));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SendVibrationValues: takes the applet resource user ID, and the
    /// vibration device handles and their values in two pointer buffers
    /// (libnx hidSendVibrationValues).
    fn send_vibrations(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let command = "SendVibrationValues";
        let [handles, values, ..] = request.pointers.as_slice() else {
            return Err(Error::Unsupported(format!(
                "hid {command} without two pointer buffers"
            )));
        };
        let mut handle_bytes = vec![0; handles.size as usize];
        context.read(handles.address, &mut handle_bytes)?;
        let mut value_bytes = vec![0; values.size as usize];
        context.read(values.address, &mut value_bytes)?;
        let handles = handle_bytes.as_chunks::<4>();
        let values = value_bytes.as_chunks::<16>();
        // All handles are right before any value changes.
        if !handles.1.is_empty() || !values.1.is_empty() || handles.0.len() != values.0.len() {
            return Err(Error::Unsupported(format!(
                "hid {command} with {} bytes of handles and {} bytes of values",
                handle_bytes.len(),
                value_bytes.len()
            )));
        }
        let devices = (handles.0.iter())
            .map(|handle| vibration_handle(command, u32::from_le_bytes(*handle)))
            .collect::<Result<Vec<_>, _>>()?;
        for ((player, device), value) in devices.into_iter().zip(values.0) {
            self.input
                .set_vibration(player, device, Vibration::from_bytes(value));
        }
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// ActivateMouse: takes the applet resource user ID (libnx
    /// hidInitializeMouse); the update then writes the mouse, as Ryujinx
    /// activates it (IHidServer.cs).
    fn activate_mouse(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        input_u32("ActivateMouse", request)?;
        self.input.lock().mouse_active = true;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// ActivateKeyboard: takes the applet resource user ID (libnx
    /// hidInitializeKeyboard); the update then writes the keyboard, as Eden
    /// activates it (hid_server.cpp, ActivateKeyboard).
    fn activate_keyboard(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input_u32("ActivateKeyboard", request)?;
        self.input.lock().keyboard_active = true;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetMouseLibraryVersion ([21.0.0+] on Switchbrew HID_services, with no
    /// description of its arguments): Eden takes the applet resource user
    /// ID and gives success (hid_server.cpp, SetMouseLibraryVersion). The
    /// mouse of Smac has no version to set, so Smac does the same.
    fn set_mouse_library_version(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input_u32("SetMouseLibraryVersion", request)?;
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
            id: 21,
            name: "ActivateMouse",
            handler: Hid::activate_mouse,
        },
        Command {
            id: 66,
            name: "StartSixAxisSensor",
            handler: Hid::start_six_axis,
        },
        Command {
            id: 67,
            name: "StopSixAxisSensor",
            handler: Hid::stop_six_axis,
        },
        Command {
            id: 79,
            name: "SetGyroscopeZeroDriftMode",
            handler: Hid::set_zero_drift_mode,
        },
        Command {
            id: 107,
            name: "DisconnectNpad",
            handler: Hid::disconnect_npad,
        },
        Command {
            id: 120,
            name: "SetNpadJoyHoldType",
            handler: Hid::set_hold_type,
        },
        Command {
            id: 121,
            name: "GetNpadJoyHoldType",
            handler: Hid::hold_type,
        },
        Command {
            id: 214,
            name: "214",
            handler: Hid::unknown_214,
        },
        Command {
            id: 31,
            name: "ActivateKeyboard",
            handler: Hid::activate_keyboard,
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
        Command {
            id: 200,
            name: "GetVibrationDeviceInfo",
            handler: Hid::vibration_device_info,
        },
        Command {
            id: 201,
            name: "SendVibrationValue",
            handler: Hid::send_vibration,
        },
        Command {
            id: 203,
            name: "CreateActiveVibrationDeviceList",
            handler: Hid::create_vibration_list,
        },
        Command {
            id: 206,
            name: "SendVibrationValues",
            handler: Hid::send_vibrations,
        },
        Command {
            id: 3150,
            name: "SetMouseLibraryVersion",
            handler: Hid::set_mouse_library_version,
        },
    ];
}

/// The IActiveVibrationDeviceList of hid.
pub struct ActiveVibrationDeviceList;

impl ActiveVibrationDeviceList {
    /// ActivateVibrationDevice: takes a vibration device handle (libnx
    /// hidInitializeVibrationDevices). The devices of each controller take
    /// values at all times, so it checks the handle, as Ryujinx gives
    /// success without an effect (IActiveVibrationDeviceList.cs).
    fn activate(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let handle = input_u32("ActivateVibrationDevice", request)?;
        vibration_handle("ActivateVibrationDevice", handle)?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for ActiveVibrationDeviceList {
    const NAME: &'static str = "IActiveVibrationDeviceList";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "ActivateVibrationDevice",
        handler: ActiveVibrationDeviceList::activate,
    }];
}

/// The player (0 for player 1) and the device index of the vibration
/// device handle `handle` of `command`, if libnx
/// hidInitializeVibrationDevices makes it for a style that Smac has: a u8
/// style index from 3 (FullKey) to 7 (JoyRight), a u8 npad ID of players 1
/// to 8 or Handheld, which is player 1, and a u8 device index 0 (left) or
/// 1 (right).
fn vibration_handle(command: &str, handle: u32) -> Result<(usize, usize), Error> {
    let [style, npad, device, _] = handle.to_le_bytes();
    let player = match u32::from(npad) {
        NPAD_ID_HANDHELD => Some(0),
        npad => Some(npad as usize).filter(|&player| player < PLAYERS),
    };
    match player {
        Some(player) if (3..=7).contains(&style) && usize::from(device) < VIBRATION_DEVICES => {
            Ok((player, usize::from(device)))
        }
        _ => Err(Error::Unsupported(format!(
            "hid {command} with the vibration device handle {handle:#x}"
        ))),
    }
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

/// The six-axis sensor handle at the start of the input of `command`, if
/// libnx hidGetSixAxisSensorHandles can make it: a u8 style index from 3
/// (FullKey) to 7 (JoyRight), a u8 npad ID of players 1 to 8 or Handheld,
/// and a u8 device index up to 2.
fn six_axis_handle(command: &str, request: &Request) -> Result<u32, Error> {
    let handle = input_u32(command, request)?;
    let [style, npad, device, _] = handle.to_le_bytes();
    let npad_known = usize::from(npad) < PLAYERS || u32::from(npad) == NPAD_ID_HANDHELD;
    if !(3..=7).contains(&style) || !npad_known || device > 2 {
        return Err(Error::Unsupported(format!(
            "hid {command} with the six-axis sensor handle {handle:#x}"
        )));
    }
    Ok(handle)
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

    /// An npad without a controller has the total entries (17) in each of
    /// its 13 LIFOs, the 7 of the styles and the 6 six-axis LIFOs, and
    /// zeros in all other words.
    #[test]
    fn an_empty_npad_has_the_buffer_counts() {
        let npad = Npad::empty();
        let counts: Vec<usize> = (0..7)
            .map(|lifo| 0x28 + 0x350 * lifo + 8)
            .chain((0..6).map(|lifo| 0x1758 + 0x708 * lifo + 8))
            .collect();
        for (index, &word) in npad.words.iter().enumerate() {
            let expected = if counts.contains(&(8 * index)) { 17 } else { 0 };
            assert_eq!(word, expected, "word at {:#x}", 8 * index);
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
            npad.update(state, REST, pro.values(true), UPDATE_PERIOD);
        }
        let full_key = 0x28;
        assert_eq!(npad.get64(full_key + 0x10), 20 % 17);
        assert_eq!(npad.get64(full_key + 0x18), 16);
        let newest = full_key + 0x20 + 0x30 * (20 % 17);
        // The storage number is the sampling number times 2.
        assert_eq!(npad.get64(newest), 40);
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
        assert_eq!(npad.get64(handheld), 40);
        assert!(
            npad.words[handheld / 8 + 2..handheld / 8 + 6]
                .iter()
                .all(|&word| word == 0)
        );
    }

    /// A source with one sensor gives its motion to both sensors of a
    /// Joy-Con pair; a source with two gives each its own, until a reset.
    #[test]
    fn one_sensor_moves_both_joy_con() {
        let input = Input::default();
        input.connect(0, Some(ControllerType::JoyConPair)).unwrap();
        input.lock().active = true;
        let turning = Motion {
            angular_velocity: [0.5, 0.0, 0.0],
            ..Motion::default()
        };
        input.set_motion(0, 0, turning);
        let motion = |input: &Input| input.lock().npads()[0].unwrap().2;
        assert_eq!(motion(&input), [turning, turning]);
        input.set_motion(0, 1, Motion::default());
        assert_eq!(motion(&input), [turning, Motion::default()]);
        input.reset_motion(0);
        input.set_motion(0, 0, turning);
        assert_eq!(motion(&input), [turning, turning]);
    }

    /// Vibration device handles have a style index from 3 to 7, an npad
    /// ID of players 1 to 8 or Handheld (player 1), and a device index 0
    /// or 1.
    #[test]
    fn vibration_handles_name_a_player_and_a_device() {
        let handle = |style: u8, npad: u8, device: u8| u32::from_le_bytes([style, npad, device, 0]);
        assert_eq!(vibration_handle("x", handle(3, 0, 1)).unwrap(), (0, 1));
        assert_eq!(vibration_handle("x", handle(7, 7, 0)).unwrap(), (7, 0));
        assert_eq!(vibration_handle("x", handle(4, 0x20, 1)).unwrap(), (0, 1));
        for bad in [handle(8, 0, 0), handle(3, 8, 0), handle(3, 0, 2)] {
            let error = vibration_handle("SendVibrationValue", bad).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "unsupported: hid SendVibrationValue with the vibration device handle {bad:#x}"
                )
            );
        }
    }

    /// The rumble waker runs when a vibration value changes, not when it
    /// stays the same.
    #[test]
    fn the_rumble_waker_runs_on_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let input = Input::default();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        input.set_rumble_waker(Some(RumbleWaker(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }))));
        let value = Vibration {
            amp_high: 0.5,
            ..Vibration::default()
        };
        input.set_vibration(2, 1, value);
        input.set_vibration(2, 1, value);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(input.vibration(2), [Vibration::default(), value]);
        let bytes: Vec<u8> = [0.5_f32, 100.0, 0.25, 200.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let value = Vibration::from_bytes(bytes.as_slice().try_into().unwrap());
        assert_eq!(
            (
                value.amp_low,
                value.freq_low,
                value.amp_high,
                value.freq_high
            ),
            (0.5, 100.0, 0.25, 200.0)
        );
    }

    /// The first update of the mouse fills its LIFO with 16 empty entries
    /// and the state; the next gives the moves since the last entry. A
    /// mouse that is not connected gives empty entries.
    #[test]
    fn updates_write_the_mouse() {
        let mut image = Image::new(MOUSE_SIZE, vec![Lifo::mouse()]);
        let mut last = MouseState::default();
        let mut now = MouseState {
            x: 100,
            y: 50,
            buttons: 1,
            wheel: (0, 2),
        };
        update_mouse(&mut image, &mut last, Some(now));
        let i32_at = |image: &Image, offset: usize| {
            (image.words[offset / 8] >> (8 * (offset % 8))) as u32 as i32
        };
        assert_eq!(image.get64(LIFO_BUFFER_COUNT), 17);
        assert_eq!(image.get64(LIFO_TAIL), 0);
        assert_eq!(image.get64(LIFO_ENTRY_COUNT), 16);
        let entry = |index: usize| 0x20 + 0x30 * index + 8;
        assert_eq!(image.get64(entry(0)), 17);
        // x, y, the moves, the wheel, the buttons and IsConnected.
        let fields = |image: &Image, at: usize| {
            (0..8)
                .map(|i| i32_at(image, at + 8 + 4 * i))
                .collect::<Vec<_>>()
        };
        assert_eq!(fields(&image, entry(0)), [100, 50, 100, 50, 0, 2, 1, 2]);
        assert_eq!(fields(&image, entry(16)), [0; 8]);
        now.x = 90;
        now.wheel = (-1, 2);
        update_mouse(&mut image, &mut last, Some(now));
        assert_eq!(image.get64(entry(1)), 18);
        assert_eq!(fields(&image, entry(1)), [90, 50, -10, 0, -1, 0, 1, 2]);
        update_mouse(&mut image, &mut last, None);
        assert_eq!(fields(&image, entry(2)), [0; 8]);
    }

    /// The keyboard entries have the sampling number only; ActivateKeyboard
    /// starts them.
    #[test]
    fn updates_write_the_keyboard() {
        let mut image = Image::new(KEYBOARD_SIZE, vec![Lifo::keyboard()]);
        update_keyboard(&mut image);
        update_keyboard(&mut image);
        assert_eq!(image.get64(LIFO_BUFFER_COUNT), 17);
        assert_eq!(image.get64(LIFO_TAIL), 1);
        let entry = |index: usize| 0x20 + 0x38 * index + 8;
        assert_eq!(image.get64(entry(1)), 18);
        assert_eq!(image.get64(entry(1) + KEYBOARD_SAMPLING), 18);
        // No modifiers, not connected, and no keys.
        for offset in (8..0x30).step_by(8) {
            assert_eq!(image.get64(entry(1) + offset), 0, "{offset:#x}");
        }
        let input = Input::default();
        let mut hid = Hid {
            input: input.clone(),
        };
        hid.invoke(&mut Client(Vec::new()), &request(31, &[0; 8], None))
            .unwrap();
        assert!(input.lock().keyboard_active);
    }

    /// The motion of a controller at rest.
    const REST: [Motion; SENSORS] = [Motion {
        acceleration: [0.0, 0.0, -1.0],
        angular_velocity: [0.0; 3],
    }; SENSORS];

    fn floats_at(npad: &Npad, offset: usize, count: usize) -> Vec<f32> {
        (0..count)
            .map(|i| f32::from_bits(u32_at(npad, offset + 4 * i)))
            .collect()
    }

    /// Each update writes the motion of each sensor to its six-axis LIFO:
    /// a Joy-Con pair has the left and the right one, and the other
    /// six-axis LIFOs get empty states.
    #[test]
    fn updates_write_the_six_axis_lifos() {
        let pair = ControllerType::JoyConPair;
        let mut npad = Npad::new(pair, true);
        let left = Motion {
            acceleration: [0.5, 0.0, -1.0],
            angular_velocity: [0.25, 0.0, 0.0],
        };
        let right = Motion {
            acceleration: [0.0, 1.0, 0.0],
            angular_velocity: [0.0, 0.0, -0.5],
        };
        let values = pair.values(true);
        npad.update(PadState::default(), [left, right], values, UPDATE_PERIOD);
        npad.update(PadState::default(), [left, right], values, UPDATE_PERIOD);
        let entry = |lifo: usize| 0x1758 + 0x708 * lifo + 0x20 + 0x68 * 2;
        for (lifo, motion) in [(2, left), (3, right)] {
            let at = entry(lifo);
            assert_eq!(npad.get64(at), 4, "LIFO {lifo}");
            // The delta time in nanoseconds and the sampling number.
            assert_eq!(npad.get64(at + 8), 4_000_000);
            assert_eq!(npad.get64(at + 0x10), 2);
            assert_eq!(floats_at(&npad, at + 0x18, 3), motion.acceleration);
            assert_eq!(floats_at(&npad, at + 0x24, 3), motion.angular_velocity);
            let angle = motion.angular_velocity.map(|velocity| velocity * 0.008);
            assert_eq!(floats_at(&npad, at + 0x30, 3), angle);
            assert_eq!(u32_at(&npad, at + 0x60), 1);
        }
        for lifo in [0, 1, 4, 5] {
            let at = entry(lifo);
            assert_eq!(npad.get64(at), 4, "LIFO {lifo}");
            assert_eq!(npad.get64(at + 0x10), 2);
            let state = &npad.words[at / 8 + 1..(at + 0x68) / 8];
            assert_eq!(state.iter().filter(|&&word| word != 0).count(), 1);
        }
        // The sensors turn for the time since the last update, and the
        // delta time is that time; a pause longer than 100 ms does not turn
        // them.
        for elapsed in [8, 200] {
            let elapsed = Duration::from_millis(elapsed);
            npad.update(PadState::default(), [left, right], values, elapsed);
        }
        let at = entry(2) + 2 * 0x68;
        assert_eq!(npad.get64(at + 8), 200_000_000);
        let angle = left.angular_velocity.map(|velocity| velocity * 0.016);
        assert_eq!(floats_at(&npad, at + 0x30, 3), angle);
        // A right Joy-Con has its one sensor in the JoyRight LIFO.
        let right_joy_con = ControllerType::JoyConRight.values(true);
        assert_eq!(right_joy_con.six_axis, [Some(5), None]);
    }

    fn assert_near(actual: [[f32; 3]; 3], expected: [[f32; 3]; 3]) {
        let near = actual
            .as_flattened()
            .iter()
            .zip(expected.as_flattened())
            .all(|(a, e)| (a - e).abs() < 1e-4);
        assert!(near, "{actual:?} is not {expected:?}");
    }

    /// A quarter rotation about z turns the x axis of the controller to y,
    /// and its y axis to -x; one about x turns y to z, and z to -y. The
    /// angle is the sum of the angular velocity over time.
    #[test]
    fn the_orientation_follows_the_angular_velocity() {
        let mut orientation = Orientation::default();
        assert_near(
            orientation.direction(),
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        );
        // One second of 4 ms updates at a quarter rotation per second.
        for _ in 0..250 {
            orientation.turn([0.0, 0.0, 0.25], 0.004);
        }
        assert!((orientation.angle[2] - 0.25).abs() < 1e-4);
        assert_near(
            orientation.direction(),
            [[0.0, 1.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
        );
        let mut orientation = Orientation::default();
        for _ in 0..250 {
            orientation.turn([0.25, 0.0, 0.0], 0.004);
        }
        assert_near(
            orientation.direction(),
            [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]],
        );
    }

    /// The first step writes only the sampling numbers of the new entries,
    /// the second everything but the counts, the third the counts.
    #[test]
    fn steps_write_sampling_numbers_then_states_then_counts() {
        let values = ControllerType::ProController.values(true);
        let mut npad = Npad::new(ControllerType::ProController, true);
        npad.update(PadState::default(), REST, values, UPDATE_PERIOD);
        npad.published = npad.words.clone();
        let state = PadState {
            buttons: 1,
            ..PadState::default()
        };
        npad.update(state, REST, values, UPDATE_PERIOD);
        let [first, second, third] = npad.steps();
        let changed = |a: &[u64], b: &[u64]| -> Vec<usize> {
            (0..a.len())
                .filter(|&i| a[i] != b[i])
                .map(|i| 8 * i)
                .collect()
        };
        // The second update writes entry 2 of each LIFO: the 7 LIFOs of
        // the styles, then the 6 six-axis LIFOs.
        let lifos: Vec<(usize, usize)> = (0..7)
            .map(|lifo| (0x28 + 0x350 * lifo, 0x30))
            .chain((0..6).map(|lifo| (0x1758 + 0x708 * lifo, 0x68)))
            .collect();
        let samplings: Vec<usize> = lifos
            .iter()
            .map(|(lifo, size)| lifo + 0x20 + size * 2)
            .collect();
        assert_eq!(changed(&npad.published, &first), samplings);
        let counts: Vec<usize> = lifos.iter().map(|(lifo, _)| lifo + 0x18).collect();
        assert_eq!(changed(&second, &third), counts);
        assert_eq!(third, npad.words);
    }

    /// A client whose memory has the bytes of its pointer buffers from
    /// address 0x1000.
    struct Client(Vec<u8>);

    impl Context for Client {
        fn open_service(&mut self, _: &str) -> Result<Option<u32>, Error> {
            unreachable!()
        }

        fn output_object(&mut self, _: Box<dyn crate::service::Session>) {}

        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!()
        }

        fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
            let at = (address - 0x1000) as usize;
            bytes.copy_from_slice(&self.0[at..at + bytes.len()]);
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

        fn writable_event_handle(&mut self, _: crate::event::EventId) -> Result<u32, Error> {
            unreachable!("the service of the test has no writable events")
        }

        fn transfer_memory(&self, _: u32) -> Option<(u64, u64)> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn write_mapped(&mut self, _: u64, _: &[u8]) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
        }

        fn keep_transfer_memory(&mut self, _: u32) -> Result<(), Error> {
            unreachable!("the service of the test takes no transfer memory")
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

        fn debug_text(&mut self, _: String) {
            unreachable!("the service of the test writes no debug text")
        }

        fn warn(&mut self, _: String) {
            unreachable!("the service of the test writes no warning")
        }

        fn open_session(&mut self, _: Box<dyn Session>) -> Result<u32, Error> {
            unreachable!("the service of the test opens no session")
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
            Some((ControllerType::Handheld, PadState::default(), REST))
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

    /// SetMouseLibraryVersion succeeds with the applet resource user ID.
    #[test]
    fn set_mouse_library_version_succeeds() {
        let mut hid = Hid {
            input: Input::default(),
        };
        let reply = hid
            .invoke(&mut Client(Vec::new()), &request(3150, &[0; 8], None))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(
            hid.invoke(&mut Client(Vec::new()), &request(3150, &[], None))
                .is_err()
        );
    }

    /// DisconnectNpad takes the controller of a player away; the Handheld
    /// npad takes the handheld controller of player 1 away.
    #[test]
    fn disconnect_npad_takes_the_controller_away() {
        let mut hid = Hid {
            input: Input::default(),
        };
        hid.input.lock().players[1].0 = Some(ControllerType::ProController);
        hid.input.lock().players[0].0 = Some(ControllerType::Handheld);
        let disconnect = |hid: &mut Hid, npad: u32| {
            let mut data = npad.to_le_bytes().to_vec();
            data.extend([0; 12]);
            hid.invoke(&mut Client(Vec::new()), &request(107, &data, None))
        };
        let success = Reply::with_result(RESULT_SUCCESS);
        assert_eq!(disconnect(&mut hid, 1).unwrap(), success);
        assert_eq!(hid.input.lock().players[1].0, None);
        assert_eq!(disconnect(&mut hid, NPAD_ID_HANDHELD).unwrap(), success);
        assert_eq!(hid.input.lock().players[0].0, None);
        assert!(disconnect(&mut hid, 0x30).is_err());
    }

    /// The hold type is vertical until the program sets it; Set takes
    /// the applet resource user ID first, then the hold type.
    #[test]
    fn the_hold_type_is_kept() {
        let mut hid = Hid {
            input: Input::default(),
        };
        let get = |hid: &mut Hid| {
            hid.invoke(&mut Client(Vec::new()), &request(121, &[0; 8], None))
                .unwrap()
                .data
        };
        assert_eq!(get(&mut hid), 0u64.to_le_bytes());
        let mut data = 0x55u64.to_le_bytes().to_vec();
        data.extend(1u64.to_le_bytes());
        let reply = hid
            .invoke(&mut Client(Vec::new()), &request(120, &data, None))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(get(&mut hid), 1u64.to_le_bytes());
        data[8] = 2;
        assert!(
            hid.invoke(&mut Client(Vec::new()), &request(120, &data, None))
                .is_err()
        );
    }

    /// SetGyroscopeZeroDriftMode (79) takes the modes 0 to 2 for a
    /// six-axis sensor handle, and has no effect.
    #[test]
    fn set_gyroscope_zero_drift_mode_takes_the_three_modes() {
        let mut hid = Hid {
            input: Input::default(),
        };
        let handle: u32 = 3;
        for mode in [0u32, 1, 2, 3] {
            let mut data = handle.to_le_bytes().to_vec();
            data.extend(mode.to_le_bytes());
            data.extend([0; 8]);
            let reply = hid.invoke(&mut Client(Vec::new()), &request(79, &data, None));
            if mode < 3 {
                assert_eq!(reply.unwrap(), Reply::with_result(RESULT_SUCCESS));
            } else {
                assert!(reply.is_err());
            }
        }
    }

    /// Command 214 gives success with no output and a warning, as Lichii
    /// and Eglantine answer it.
    #[test]
    fn command_214_succeeds_with_a_warning() {
        let mut hid = Hid {
            input: Input::default(),
        };
        let mut context = crate::service::testing::TestContext::default();
        let reply = hid
            .invoke(&mut context, &request(214, &[0; 16], None))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 1);
    }

    /// SendVibrationValues changes no value if one of its handles is
    /// wrong.
    #[test]
    fn send_vibration_values_checks_all_handles_first() {
        let input = Input::default();
        let mut hid = Hid {
            input: input.clone(),
        };
        let handles = [
            u32::from_le_bytes([3, 0, 0, 0]),
            u32::from_le_bytes([8, 0, 0, 0]),
        ];
        let mut memory: Vec<u8> = handles
            .iter()
            .flat_map(|handle| handle.to_le_bytes())
            .collect();
        let value: Vec<u8> = [1.0_f32, 160.0, 0.0, 320.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        memory.extend(value.repeat(2));
        let buffer = |address, size| crate::ipc::Buffer { address, size };
        let request = Request {
            pointers: vec![buffer(0x1000, 8), buffer(0x1008, 32)],
            ..request(206, &[0; 8], None)
        };
        let error = hid.invoke(&mut Client(memory), &request).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SendVibrationValues with the vibration device handle 0x8")
        );
        assert_eq!(input.vibration(0), [Vibration::default(); 2]);
    }
}
