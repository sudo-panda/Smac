// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The input mapping: host inputs (keys, mouse buttons, gamepad buttons
//! and axes) to the inputs of an emulated controller (its buttons and the
//! directions of its sticks).
//!
//! A `Mapping` binds each input of the controller to at most one host
//! input, as Ryujinx's input configurations do. A `Mapper` keeps the
//! values of the host inputs and gives the state of the controller. The
//! values follow Ryujinx (Ryujinx.Input/HLE/NpadController.cs,
//! GetHLEInputState):
//!
//! - a key or a button presses its binding; half of an axis presses it
//!   above the trigger threshold, as triggers do in Ryujinx
//!   (Ryujinx.Input.SDL3/SDL3Gamepad.cs, IsPressed);
//! - for a keyboard, a stick is the normalized vector of its directions, as
//!   in milestone 10 (`keyboard_stick`);
//! - for a gamepad, a stick gets the deadzone, then the range of its
//!   settings (ApplyDeadzone and ClampToCircle);
//! - a stick past half its range sets its direction bits (Ryujinx Hid.cs,
//!   UpdateStickButtons).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use crate::hid::PadState;

/// A button of the emulated controller, with its HidNpadButton bit (libnx
/// hid.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Button {
    A,
    B,
    X,
    Y,
    LeftStickButton,
    RightStickButton,
    L,
    R,
    Zl,
    Zr,
    Plus,
    Minus,
    DpadLeft,
    DpadUp,
    DpadRight,
    DpadDown,
    LeftSl,
    LeftSr,
    RightSl,
    RightSr,
}

/// The buttons, their names in profiles, and their HidNpadButton bits.
const BUTTONS: [(Button, &str, u32); 20] = [
    (Button::A, "a", 0),
    (Button::B, "b", 1),
    (Button::X, "x", 2),
    (Button::Y, "y", 3),
    (Button::LeftStickButton, "left_stick_button", 4),
    (Button::RightStickButton, "right_stick_button", 5),
    (Button::L, "l", 6),
    (Button::R, "r", 7),
    (Button::Zl, "zl", 8),
    (Button::Zr, "zr", 9),
    (Button::Plus, "plus", 10),
    (Button::Minus, "minus", 11),
    (Button::DpadLeft, "dpad_left", 12),
    (Button::DpadUp, "dpad_up", 13),
    (Button::DpadRight, "dpad_right", 14),
    (Button::DpadDown, "dpad_down", 15),
    (Button::LeftSl, "left_sl", 24),
    (Button::LeftSr, "left_sr", 25),
    (Button::RightSl, "right_sl", 26),
    (Button::RightSr, "right_sr", 27),
];

/// The HidNpadButton bit of the button named `name` in profiles, for
/// example "plus".
pub fn button_bit(name: &str) -> Option<u32> {
    BUTTONS
        .iter()
        .find(|(_, button, _)| *button == name)
        .map(|&(_, _, bit)| bit)
}

/// The inputs of the controller: the buttons, then the directions of the
/// left and the right stick.
pub fn targets() -> Vec<Target> {
    let buttons = BUTTONS.iter().map(|(button, _, _)| Target::Button(*button));
    let sticks = [Stick::Left, Stick::Right].into_iter().flat_map(|stick| {
        DIRECTIONS
            .iter()
            .map(move |(direction, _)| Target::Stick(stick, *direction))
    });
    buttons.chain(sticks).collect()
}

/// The direction bits of the left stick: StickLLeft, StickLUp,
/// StickLRight and StickLDown (bits 16 to 19); the right stick has the four
/// bits after them.
const STICK_L_LEFT: u64 = 1 << 16;
const STICK_L_UP: u64 = 1 << 17;
const STICK_L_RIGHT: u64 = 1 << 18;
const STICK_L_DOWN: u64 = 1 << 19;

/// A stick axis past half its range sets the direction bits of the stick:
/// short.MaxValue / 2 in Ryujinx (Hid.cs, UpdateStickButtons).
const STICK_BUTTON_THRESHOLD: i32 = i16::MAX as i32 / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stick {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

const DIRECTIONS: [(Direction, &str); 4] = [
    (Direction::Up, "up"),
    (Direction::Down, "down"),
    (Direction::Left, "left"),
    (Direction::Right, "right"),
];

/// An input of the emulated controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    Button(Button),
    Stick(Stick, Direction),
}

impl fmt::Display for Target {
    /// The name in profiles: the name of a button, or "left_stick_up" and
    /// the like.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Target::Button(button) => {
                let (_, name, _) = BUTTONS.iter().find(|(b, _, _)| *b == button).unwrap();
                f.write_str(name)
            }
            Target::Stick(stick, direction) => {
                let stick = match stick {
                    Stick::Left => "left",
                    Stick::Right => "right",
                };
                let (_, direction) = DIRECTIONS.iter().find(|(d, _)| *d == direction).unwrap();
                write!(f, "{stick}_stick_{direction}")
            }
        }
    }
}

impl FromStr for Target {
    type Err = String;

    fn from_str(name: &str) -> Result<Target, String> {
        if let Some((button, _, _)) = BUTTONS.iter().find(|(_, n, _)| *n == name) {
            return Ok(Target::Button(*button));
        }
        let stick = |rest: &str| {
            DIRECTIONS
                .iter()
                .find(|(_, n)| *n == rest)
                .map(|(direction, _)| *direction)
        };
        let target = match name.split_once("_stick_") {
            Some(("left", rest)) => stick(rest).map(|d| Target::Stick(Stick::Left, d)),
            Some(("right", rest)) => stick(rest).map(|d| Target::Stick(Stick::Right, d)),
            _ => None,
        };
        target.ok_or_else(|| format!("no controller input is named \"{name}\""))
    }
}

/// A button of a host gamepad, by its place, as SDL3 names them
/// (SDL_GamepadButton): "south" is the bottom face button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GamepadButton {
    South,
    East,
    West,
    North,
    Back,
    Guide,
    Start,
    LeftStick,
    RightStick,
    LeftShoulder,
    RightShoulder,
    DpadUp,
    DpadDown,
    DpadLeft,
    DpadRight,
    Misc1,
    RightPaddle1,
    LeftPaddle1,
    RightPaddle2,
    LeftPaddle2,
    Touchpad,
}

/// The gamepad buttons and their names in profiles, in the order of
/// SDL_GamepadButton.
pub const GAMEPAD_BUTTONS: [(GamepadButton, &str); 21] = [
    (GamepadButton::South, "south"),
    (GamepadButton::East, "east"),
    (GamepadButton::West, "west"),
    (GamepadButton::North, "north"),
    (GamepadButton::Back, "back"),
    (GamepadButton::Guide, "guide"),
    (GamepadButton::Start, "start"),
    (GamepadButton::LeftStick, "left_stick"),
    (GamepadButton::RightStick, "right_stick"),
    (GamepadButton::LeftShoulder, "left_shoulder"),
    (GamepadButton::RightShoulder, "right_shoulder"),
    (GamepadButton::DpadUp, "dpad_up"),
    (GamepadButton::DpadDown, "dpad_down"),
    (GamepadButton::DpadLeft, "dpad_left"),
    (GamepadButton::DpadRight, "dpad_right"),
    (GamepadButton::Misc1, "misc1"),
    (GamepadButton::RightPaddle1, "right_paddle1"),
    (GamepadButton::LeftPaddle1, "left_paddle1"),
    (GamepadButton::RightPaddle2, "right_paddle2"),
    (GamepadButton::LeftPaddle2, "left_paddle2"),
    (GamepadButton::Touchpad, "touchpad"),
];

/// An axis of a host gamepad (SDL_GamepadAxis). The y axes are positive
/// down, and the triggers from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GamepadAxis {
    LeftX,
    LeftY,
    RightX,
    RightY,
    LeftTrigger,
    RightTrigger,
}

/// The gamepad axes and their names in profiles, in the order of
/// SDL_GamepadAxis.
pub const GAMEPAD_AXES: [(GamepadAxis, &str); 6] = [
    (GamepadAxis::LeftX, "left_x"),
    (GamepadAxis::LeftY, "left_y"),
    (GamepadAxis::RightX, "right_x"),
    (GamepadAxis::RightY, "right_y"),
    (GamepadAxis::LeftTrigger, "left_trigger"),
    (GamepadAxis::RightTrigger, "right_trigger"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

const MOUSE_BUTTONS: [(MouseButton, &str); 5] = [
    (MouseButton::Left, "left"),
    (MouseButton::Right, "right"),
    (MouseButton::Middle, "middle"),
    (MouseButton::Back, "back"),
    (MouseButton::Forward, "forward"),
];

/// An input of a host device.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostInput {
    /// A key, by the W3C name of its place on a US layout, for example
    /// "KeyW" or "ArrowUp" (UI Events KeyboardEvent code values).
    Key(String),
    Mouse(MouseButton),
    Button(GamepadButton),
    /// The positive (true) or the negative half of a gamepad axis.
    Axis(GamepadAxis, bool),
}

/// The name of `value` in the table `names`.
fn name_of<T: PartialEq>(names: &[(T, &'static str)], value: &T) -> &'static str {
    names.iter().find(|(v, _)| v == value).unwrap().1
}

/// The value of `name` in the table `names`, if it has one.
fn value_of<T: Copy>(names: &[(T, &str)], name: &str) -> Option<T> {
    names
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(value, _)| *value)
}

impl fmt::Display for HostInput {
    /// The name in profiles: "key:KeyW", "mouse:left", "button:south" or
    /// "axis:left_y-".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostInput::Key(code) => write!(f, "key:{code}"),
            HostInput::Mouse(button) => write!(f, "mouse:{}", name_of(&MOUSE_BUTTONS, button)),
            HostInput::Button(button) => {
                write!(f, "button:{}", name_of(&GAMEPAD_BUTTONS, button))
            }
            HostInput::Axis(axis, positive) => {
                let sign = if *positive { '+' } else { '-' };
                write!(f, "axis:{}{sign}", name_of(&GAMEPAD_AXES, axis))
            }
        }
    }
}

impl FromStr for HostInput {
    type Err = String;

    fn from_str(text: &str) -> Result<HostInput, String> {
        let bad = || format!("no host input is named \"{text}\"");
        let (kind, name) = text.split_once(':').ok_or_else(bad)?;
        let input = match kind {
            "key" if !name.is_empty() => Some(HostInput::Key(name.to_string())),
            "mouse" => value_of(&MOUSE_BUTTONS, name).map(HostInput::Mouse),
            "button" => value_of(&GAMEPAD_BUTTONS, name).map(HostInput::Button),
            "axis" => {
                let axis = |axis: &str, positive| {
                    value_of(&GAMEPAD_AXES, axis).map(|axis| HostInput::Axis(axis, positive))
                };
                match name.split_at_checked(name.len().saturating_sub(1)) {
                    Some((name, "+")) => axis(name, true),
                    Some((name, "-")) => axis(name, false),
                    _ => None,
                }
            }
            _ => None,
        };
        input.ok_or_else(bad)
    }
}

/// The kind of host device of a mapping: its sticks follow the keyboard
/// path or the gamepad path of Ryujinx.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Keyboard,
    Gamepad,
}

/// The settings of a stick of a gamepad mapping: values below the
/// deadzone are 0, and the range scales the stick. The defaults are those
/// of Ryujinx (InputConfigDefaults.cs): 0.1 and 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickSettings {
    pub deadzone: f32,
    pub range: f32,
}

impl Default for StickSettings {
    fn default() -> StickSettings {
        StickSettings {
            deadzone: 0.1,
            range: 1.0,
        }
    }
}

/// The trigger threshold of Ryujinx (InputConfigDefaults.cs).
pub const TRIGGER_THRESHOLD: f32 = 0.5;

/// The bindings of the inputs of a controller to host inputs.
#[derive(Clone, Debug, PartialEq)]
pub struct Mapping {
    pub kind: DeviceKind,
    pub bindings: BTreeMap<Target, HostInput>,
    pub left_stick: StickSettings,
    pub right_stick: StickSettings,
    /// A host input above it presses a button.
    pub trigger_threshold: f32,
}

impl Mapping {
    fn with_bindings(kind: DeviceKind, bindings: &[(Target, HostInput)]) -> Mapping {
        Mapping {
            kind,
            bindings: bindings.iter().cloned().collect(),
            left_stick: StickSettings::default(),
            right_stick: StickSettings::default(),
            trigger_threshold: TRIGGER_THRESHOLD,
        }
    }

    /// The default keyboard mapping of Ryujinx
    /// (Systems/Configuration/ConfigurationState.cs,
    /// StandardKeyboardInputConfig):
    ///
    /// | Controller | Key |
    /// |---|---|
    /// | Left stick | W, A, S, D; F to press it |
    /// | Right stick | I, J, K, L; H to press it |
    /// | A, B, X, Y | Z, X, C, V |
    /// | L, ZL, R, ZR | E, Q, U, O |
    /// | D-pad | the arrow keys |
    /// | Minus, Plus | the - and = keys |
    pub fn default_keyboard() -> Mapping {
        use Button::*;
        let key = |code: &str| HostInput::Key(code.to_string());
        let button = |button, code| (Target::Button(button), key(code));
        let stick = |stick, direction, code| (Target::Stick(stick, direction), key(code));
        Mapping::with_bindings(
            DeviceKind::Keyboard,
            &[
                button(A, "KeyZ"),
                button(B, "KeyX"),
                button(X, "KeyC"),
                button(Y, "KeyV"),
                button(LeftStickButton, "KeyF"),
                button(RightStickButton, "KeyH"),
                button(L, "KeyE"),
                button(R, "KeyU"),
                button(Zl, "KeyQ"),
                button(Zr, "KeyO"),
                button(Plus, "Equal"),
                button(Minus, "Minus"),
                button(DpadLeft, "ArrowLeft"),
                button(DpadUp, "ArrowUp"),
                button(DpadRight, "ArrowRight"),
                button(DpadDown, "ArrowDown"),
                stick(Stick::Left, Direction::Up, "KeyW"),
                stick(Stick::Left, Direction::Down, "KeyS"),
                stick(Stick::Left, Direction::Left, "KeyA"),
                stick(Stick::Left, Direction::Right, "KeyD"),
                stick(Stick::Right, Direction::Up, "KeyI"),
                stick(Stick::Right, Direction::Down, "KeyK"),
                stick(Stick::Right, Direction::Left, "KeyJ"),
                stick(Stick::Right, Direction::Right, "KeyL"),
            ],
        )
    }

    /// The default gamepad mapping of Ryujinx
    /// (InputConfigDefaults.CreateDefaultControllerConfiguration): A, B, X
    /// and Y at the places that they have on a controller of Nintendo, east,
    /// south, north and west. Ryujinx gets there by the labels of the
    /// buttons (SDL3Gamepad.cs): on a Nintendo layout its A is the button
    /// labeled A, and on others the button labeled B or circle, which are
    /// all east.
    pub fn default_gamepad() -> Mapping {
        use Button::*;
        use GamepadButton as G;
        let (a, b, x, y) = (G::East, G::South, G::North, G::West);
        let button = |target, input| (Target::Button(target), HostInput::Button(input));
        let axis = |stick, direction, axis, positive| {
            (
                Target::Stick(stick, direction),
                HostInput::Axis(axis, positive),
            )
        };
        use GamepadAxis::*;
        Mapping::with_bindings(
            DeviceKind::Gamepad,
            &[
                button(A, a),
                button(B, b),
                button(X, x),
                button(Y, y),
                button(LeftStickButton, G::LeftStick),
                button(RightStickButton, G::RightStick),
                button(L, G::LeftShoulder),
                button(R, G::RightShoulder),
                (Target::Button(Zl), HostInput::Axis(LeftTrigger, true)),
                (Target::Button(Zr), HostInput::Axis(RightTrigger, true)),
                button(Plus, G::Start),
                button(Minus, G::Back),
                button(DpadLeft, G::DpadLeft),
                button(DpadUp, G::DpadUp),
                button(DpadRight, G::DpadRight),
                button(DpadDown, G::DpadDown),
                axis(Stick::Left, Direction::Up, LeftY, false),
                axis(Stick::Left, Direction::Down, LeftY, true),
                axis(Stick::Left, Direction::Left, LeftX, false),
                axis(Stick::Left, Direction::Right, LeftX, true),
                axis(Stick::Right, Direction::Up, RightY, false),
                axis(Stick::Right, Direction::Down, RightY, true),
                axis(Stick::Right, Direction::Left, RightX, false),
                axis(Stick::Right, Direction::Right, RightX, true),
            ],
        )
    }
}

/// The values of the host inputs of a mapping, which give the state of
/// the controller.
#[derive(Clone, Debug)]
pub struct Mapper {
    mapping: Mapping,
    values: HashMap<HostInput, f32>,
}

/// Ryujinx ClampAxis: -1 to 1 to a short, times 32768 if negative and
/// 32767 if positive, in 32-bit floats.
fn clamp_axis(value: f32) -> i16 {
    if value < 0.0 {
        (value * 32768.0).max(f32::from(i16::MIN)) as i16
    } else {
        (value * f32::from(i16::MAX)).min(f32::from(i16::MAX)) as i16
    }
}

/// A keyboard stick at (x, y), as Ryujinx gives it, in 32-bit floats:
///
/// 1. the vector is normalized and times 32767, cut to a short
///    (KeyboardInputMappingHelper.cs, GetStickValues);
/// 2. each value is divided by 32767.5 (AvaloniaKeyboard.cs,
///    ConvertRawStickValue);
/// 3. ClampAxis (NpadController.cs).
///
/// So one key gives 32766 or -32767, and two keys at a right angle give
/// 23168 or -23169 on each axis.
fn keyboard_stick(x: f32, y: f32) -> (i32, i32) {
    let length = (x * x + y * y).sqrt();
    if length == 0.0 {
        return (0, 0);
    }
    let raw = |value: f32| (value / length * f32::from(i16::MAX)) as i16;
    let convert = |raw: i16| f32::from(raw) * (1.0 / (f32::from(i16::MAX) + 0.5));
    let axis = |value| i32::from(clamp_axis(convert(raw(value))));
    (axis(x), axis(y))
}

/// A gamepad stick at (x, y): Ryujinx ApplyDeadzone, then ClampToCircle
/// with the range (NpadController.cs).
fn gamepad_stick(x: f32, y: f32, settings: StickSettings) -> (i32, i32) {
    let magnitude = (x * x + y * y).sqrt().min(1.0);
    if magnitude <= settings.deadzone {
        return (0, 0);
    }
    let scale = (magnitude - settings.deadzone) / (1.0 - settings.deadzone);
    let dx = f32::from(clamp_axis(x / magnitude * scale)) * settings.range;
    let dy = f32::from(clamp_axis(y / magnitude * scale)) * settings.range;
    let length = (dx * dx + dy * dy).sqrt();
    let max = f32::from(i16::MAX);
    let (dx, dy) = if length > max {
        (dx / length * max, dy / length * max)
    } else {
        (dx, dy)
    };
    (dx as i32, dy as i32)
}

/// The direction bits of a stick at `(x, y)`, `shift` bits after those of
/// the left stick (Ryujinx Hid.cs, UpdateStickButtons).
fn stick_buttons((x, y): (i32, i32), shift: u32) -> u64 {
    let bits = [
        (x < -STICK_BUTTON_THRESHOLD, STICK_L_LEFT),
        (x > STICK_BUTTON_THRESHOLD, STICK_L_RIGHT),
        (y < -STICK_BUTTON_THRESHOLD, STICK_L_DOWN),
        (y > STICK_BUTTON_THRESHOLD, STICK_L_UP),
    ];
    bits.iter()
        .filter(|(set, _)| *set)
        .fold(0, |buttons, (_, bit)| buttons | bit << shift)
}

impl Mapper {
    /// A mapper with all host inputs at 0.
    pub fn new(mapping: Mapping) -> Mapper {
        Mapper {
            mapping,
            values: HashMap::new(),
        }
    }

    pub fn mapping(&self) -> &Mapping {
        &self.mapping
    }

    /// Sets the value of `input`: 0 or 1 for a key or a button, 0 to 1 for
    /// a half of an axis.
    pub fn set(&mut self, input: HostInput, value: f32) {
        self.values.insert(input, value);
    }

    /// Sets all the host inputs to 0.
    pub fn release_all(&mut self) {
        self.values.clear();
    }

    fn value(&self, target: Target) -> f32 {
        self.mapping
            .bindings
            .get(&target)
            .and_then(|input| self.values.get(input))
            .copied()
            .unwrap_or(0.0)
    }

    /// True if the button `button` is pressed: by a key or a button that is
    /// down, or by half of an axis above the trigger threshold.
    fn pressed(&self, button: Button) -> bool {
        let Some(input) = self.mapping.bindings.get(&Target::Button(button)) else {
            return false;
        };
        let value = self.values.get(input).copied().unwrap_or(0.0);
        match input {
            HostInput::Axis(..) => value > self.mapping.trigger_threshold,
            _ => value > 0.0,
        }
    }

    fn stick(&self, stick: Stick) -> (i32, i32) {
        let value = |direction| self.value(Target::Stick(stick, direction));
        let x = value(Direction::Right) - value(Direction::Left);
        let y = value(Direction::Up) - value(Direction::Down);
        match self.mapping.kind {
            DeviceKind::Keyboard => keyboard_stick(x, y),
            DeviceKind::Gamepad => {
                let settings = match stick {
                    Stick::Left => self.mapping.left_stick,
                    Stick::Right => self.mapping.right_stick,
                };
                gamepad_stick(x, y, settings)
            }
        }
    }

    /// The state of the controller.
    pub fn state(&self) -> PadState {
        let mut buttons = BUTTONS
            .iter()
            .filter(|(button, _, _)| self.pressed(*button))
            .fold(0, |buttons, (_, _, bit)| buttons | 1 << bit);
        let stick_l = self.stick(Stick::Left);
        let stick_r = self.stick(Stick::Right);
        buttons |= stick_buttons(stick_l, 0) | stick_buttons(stick_r, 4);
        PadState {
            buttons,
            stick_l,
            stick_r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: &str) -> HostInput {
        HostInput::Key(code.to_string())
    }

    #[test]
    fn targets_are_the_buttons_and_the_stick_directions() {
        let targets = targets();
        assert_eq!(targets.len(), 20 + 8);
        assert_eq!(targets[0], Target::Button(Button::A));
        assert_eq!(targets[27], Target::Stick(Stick::Right, Direction::Right));
    }

    #[test]
    fn names_round_trip() {
        for (button, name, _) in BUTTONS {
            assert_eq!(Target::Button(button).to_string(), name);
            assert_eq!(name.parse::<Target>(), Ok(Target::Button(button)));
        }
        let target = Target::Stick(Stick::Right, Direction::Down);
        assert_eq!(target.to_string(), "right_stick_down");
        assert_eq!("right_stick_down".parse::<Target>(), Ok(target));
        assert!("middle_stick_up".parse::<Target>().is_err());
        assert!("left_stick_sideways".parse::<Target>().is_err());
        let inputs = [
            key("KeyW"),
            HostInput::Mouse(MouseButton::Forward),
            HostInput::Button(GamepadButton::RightPaddle2),
            HostInput::Axis(GamepadAxis::LeftY, false),
            HostInput::Axis(GamepadAxis::RightTrigger, true),
        ];
        let names = [
            "key:KeyW",
            "mouse:forward",
            "button:right_paddle2",
            "axis:left_y-",
            "axis:right_trigger+",
        ];
        for (input, name) in inputs.into_iter().zip(names) {
            assert_eq!(input.to_string(), name);
            assert_eq!(name.parse::<HostInput>(), Ok(input));
        }
        for bad in [
            "key:",
            "KeyW",
            "mouse:wheel",
            "axis:left_y",
            "axis:left_z+",
            "pedal:1",
        ] {
            assert!(bad.parse::<HostInput>().is_err(), "{bad}");
        }
    }

    /// The default keyboard mapping gives the buttons and the sticks of
    /// milestone 10: one stick key gives 32766, two keys at a right angle
    /// 23168 or -23169, and the direction bits. Opposite keys cancel.
    #[test]
    fn the_default_keyboard_mapping_has_the_values_of_ryujinx() {
        let mut mapper = Mapper::new(Mapping::default_keyboard());
        mapper.set(key("KeyZ"), 1.0);
        mapper.set(key("Equal"), 1.0);
        assert_eq!(mapper.state().buttons, 1 | 1 << 10);
        mapper.release_all();
        mapper.set(key("KeyW"), 1.0);
        mapper.set(key("KeyA"), 1.0);
        let state = mapper.state();
        assert_eq!(state.stick_l, (-23169, 23168));
        assert_eq!(state.buttons, STICK_L_LEFT | STICK_L_UP);
        mapper.set(key("KeyD"), 1.0);
        mapper.set(key("KeyK"), 1.0);
        mapper.set(key("KeyL"), 1.0);
        let state = mapper.state();
        assert_eq!(state.stick_l, (0, 32766));
        assert_eq!(state.stick_r, (23168, -23169));
        // StickLUp, StickRRight and StickRDown.
        assert_eq!(state.buttons, 1 << 17 | 1 << 22 | 1 << 23);
    }

    /// A binding moves a button to another host input.
    #[test]
    fn a_remapped_button_follows_its_new_input() {
        let mut mapping = Mapping::default_keyboard();
        mapping
            .bindings
            .insert(Target::Button(Button::B), key("KeyZ"));
        mapping.bindings.remove(&Target::Button(Button::A));
        let mut mapper = Mapper::new(mapping);
        mapper.set(key("KeyZ"), 1.0);
        assert_eq!(mapper.state().buttons, 1 << 1);
    }

    /// Gamepad sticks: the deadzone of Ryujinx, then the range.
    #[test]
    fn gamepad_sticks_have_a_deadzone_and_a_range() {
        let mut mapper = Mapper::new(Mapping::default_gamepad());
        let mut tilt = |x: f32, y: f32| {
            let half = |axis, value: f32| {
                (
                    HostInput::Axis(axis, true),
                    value.max(0.0),
                    HostInput::Axis(axis, false),
                    (-value).max(0.0),
                )
            };
            for (axis, value) in [(GamepadAxis::LeftX, x), (GamepadAxis::LeftY, y)] {
                let (plus, p, minus, m) = half(axis, value);
                mapper.set(plus, p);
                mapper.set(minus, m);
            }
            mapper.state().stick_l
        };
        // Within the deadzone of 0.1.
        assert_eq!(tilt(0.05, 0.05), (0, 0));
        // Right, and up (the host y axis is positive down).
        assert_eq!(tilt(1.0, 0.0), (32767, 0));
        assert_eq!(tilt(0.0, -1.0), (0, 32767));
        // Half of the way past the deadzone: (0.55 - 0.1) / 0.9.
        assert_eq!(tilt(0.55, 0.0), (16383, 0));
        let mut mapping = Mapping::default_gamepad();
        mapping.left_stick = StickSettings {
            deadzone: 0.0,
            range: 0.5,
        };
        let mut mapper = Mapper::new(mapping);
        mapper.set(HostInput::Axis(GamepadAxis::LeftX, false), 1.0);
        assert_eq!(mapper.state().stick_l, (-16384, 0));
        // The range can also push a stick to its edge, but not past it.
        assert_eq!(
            gamepad_stick(
                0.8,
                0.8,
                StickSettings {
                    deadzone: 0.0,
                    range: 2.0
                }
            ),
            (23169, 23169)
        );
    }

    /// Triggers press ZL and ZR above the threshold, and A, B, X and Y are
    /// east, south, north and west.
    #[test]
    fn gamepad_buttons_and_triggers() {
        let mut mapper = Mapper::new(Mapping::default_gamepad());
        mapper.set(HostInput::Axis(GamepadAxis::LeftTrigger, true), 0.4);
        mapper.set(HostInput::Button(GamepadButton::East), 1.0);
        assert_eq!(mapper.state().buttons, 1);
        mapper.set(HostInput::Axis(GamepadAxis::LeftTrigger, true), 0.6);
        assert_eq!(mapper.state().buttons, 1 | 1 << 8);
        let mut faces = Mapper::new(Mapping::default_gamepad());
        let buttons = [
            GamepadButton::South,
            GamepadButton::North,
            GamepadButton::West,
        ];
        for button in buttons {
            faces.set(HostInput::Button(button), 1.0);
        }
        // B, X and Y.
        assert_eq!(faces.state().buttons, 0b1110);
    }

    /// The trigger threshold applies to axes only: with a threshold of 1,
    /// keys and buttons still press their bindings.
    #[test]
    fn the_threshold_is_for_axes() {
        let mut mapping = Mapping::default_gamepad();
        mapping.trigger_threshold = 1.0;
        let mut mapper = Mapper::new(mapping);
        mapper.set(HostInput::Button(GamepadButton::East), 1.0);
        mapper.set(HostInput::Axis(GamepadAxis::LeftTrigger, true), 1.0);
        assert_eq!(mapper.state().buttons, 1);
    }
}
