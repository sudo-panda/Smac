// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The host keyboard as the Pro Controller of player 1, with a fixed
//! mapping: the default keyboard mapping of Ryujinx
//! (Systems/Configuration/ConfigurationState.cs, StandardKeyboardInputConfig).
//!
//! | Pro Controller | Key |
//! |---|---|
//! | Left stick | W, A, S, D; F to press it |
//! | Right stick | I, J, K, L; H to press it |
//! | A, B, X, Y | Z, X, C, V |
//! | L, ZL, R, ZR | E, Q, U, O |
//! | D-pad | the arrow keys |
//! | Minus, Plus | the - and = keys |
//!
//! A host input source, such as a window, gives key events; `Keyboard`
//! keeps the pressed keys and sets the state of the controller in
//! `hid::Input`.

use std::collections::BTreeSet;

use crate::hid::{Input, PadState};

/// A key of the host keyboard, by its place on a US layout (a physical
/// key, as window toolkits give it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    A,
    C,
    D,
    E,
    F,
    H,
    I,
    J,
    K,
    L,
    O,
    Q,
    S,
    U,
    V,
    W,
    X,
    Z,
    Up,
    Down,
    Left,
    Right,
    /// The "-" key: Minus.
    Minus,
    /// The "=" key, with "+" on it: Plus.
    Equal,
}

/// A key that went down or up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub pressed: bool,
}

/// The HidNpadButton bits of libnx hid.h.
mod button {
    pub const A: u64 = 1 << 0;
    pub const B: u64 = 1 << 1;
    pub const X: u64 = 1 << 2;
    pub const Y: u64 = 1 << 3;
    pub const STICK_L: u64 = 1 << 4;
    pub const STICK_R: u64 = 1 << 5;
    pub const L: u64 = 1 << 6;
    pub const R: u64 = 1 << 7;
    pub const ZL: u64 = 1 << 8;
    pub const ZR: u64 = 1 << 9;
    pub const PLUS: u64 = 1 << 10;
    pub const MINUS: u64 = 1 << 11;
    pub const LEFT: u64 = 1 << 12;
    pub const UP: u64 = 1 << 13;
    pub const RIGHT: u64 = 1 << 14;
    pub const DOWN: u64 = 1 << 15;
    /// StickLLeft, StickLUp, StickLRight and StickLDown; the right stick
    /// has the four bits after them.
    pub const STICK_L_LEFT: u64 = 1 << 16;
    pub const STICK_L_UP: u64 = 1 << 17;
    pub const STICK_L_RIGHT: u64 = 1 << 18;
    pub const STICK_L_DOWN: u64 = 1 << 19;
}

/// The player of the keyboard: player 1.
const PLAYER_1: usize = 0;

/// The key of each button.
const BUTTONS: [(Key, u64); 16] = [
    (Key::Z, button::A),
    (Key::X, button::B),
    (Key::C, button::X),
    (Key::V, button::Y),
    (Key::F, button::STICK_L),
    (Key::H, button::STICK_R),
    (Key::E, button::L),
    (Key::U, button::R),
    (Key::Q, button::ZL),
    (Key::O, button::ZR),
    (Key::Equal, button::PLUS),
    (Key::Minus, button::MINUS),
    (Key::Left, button::LEFT),
    (Key::Up, button::UP),
    (Key::Right, button::RIGHT),
    (Key::Down, button::DOWN),
];

/// The keys of each stick: up, down, left and right.
const STICK_L: [Key; 4] = [Key::W, Key::S, Key::A, Key::D];
const STICK_R: [Key; 4] = [Key::I, Key::K, Key::J, Key::L];

/// A stick axis past half its range sets the direction bits of the stick:
/// short.MaxValue / 2 in Ryujinx (Hid.cs, UpdateStickButtons).
const STICK_BUTTON_THRESHOLD: i32 = i16::MAX as i32 / 2;

/// The pressed keys, which give the state of the controller.
#[derive(Debug)]
pub struct Keyboard {
    pressed: BTreeSet<Key>,
    input: Input,
}

impl Keyboard {
    /// A keyboard with no key pressed, which sets the state in `input`.
    pub fn new(input: Input) -> Keyboard {
        Keyboard {
            pressed: BTreeSet::new(),
            input,
        }
    }

    /// Takes a key event, and sets the new state of the controller.
    pub fn handle(&mut self, event: KeyEvent) {
        if event.pressed {
            self.pressed.insert(event.key);
        } else {
            self.pressed.remove(&event.key);
        }
        self.input.set(PLAYER_1, self.state());
    }

    /// Releases all the keys, for example when the window loses the
    /// focus and gets no more key events.
    pub fn release_all(&mut self) {
        self.pressed.clear();
        self.input.set(PLAYER_1, self.state());
    }

    /// The state of the controller for the pressed keys.
    pub fn state(&self) -> PadState {
        let mut buttons = BUTTONS
            .iter()
            .filter(|(key, _)| self.pressed.contains(key))
            .fold(0, |buttons, (_, bit)| buttons | bit);
        let stick_l = self.stick(STICK_L);
        let stick_r = self.stick(STICK_R);
        buttons |= stick_buttons(stick_l, 0) | stick_buttons(stick_r, 4);
        PadState {
            buttons,
            stick_l,
            stick_r,
        }
    }

    /// The position of a stick with the keys `[up, down, left, right]`,
    /// as Ryujinx gives it, in 32-bit floats:
    ///
    /// 1. each axis is -1, 0 or 1 from its keys; the vector is normalized
    ///    and times 32767, cut to a short (KeyboardInputMappingHelper.cs,
    ///    GetStickValues);
    /// 2. each value is divided by 32767.5 (AvaloniaKeyboard.cs,
    ///    ConvertRawStickValue);
    /// 3. a negative value is times 32768, a positive value times 32767,
    ///    cut to a short (NpadController.cs, ClampAxis).
    ///
    /// So one key gives 32766 or -32767, and two keys at a right angle give
    /// 23168 or -23169 on each axis.
    fn stick(&self, [up, down, left, right]: [Key; 4]) -> (i32, i32) {
        let axis = |minus: Key, plus: Key| {
            i16::from(self.pressed.contains(&plus)) - i16::from(self.pressed.contains(&minus))
        };
        let (x, y) = (axis(left, right), axis(down, up));
        if (x, y) == (0, 0) {
            return (0, 0);
        }
        let (x, y) = (f32::from(x), f32::from(y));
        let length = (x * x + y * y).sqrt();
        let raw = |value: f32| (value / length * f32::from(i16::MAX)) as i16;
        let convert = |raw: i16| f32::from(raw) * (1.0 / (f32::from(i16::MAX) + 0.5));
        let clamp = |value: f32| {
            let value = if value < 0.0 {
                (value * 32768.0).max(f32::from(i16::MIN))
            } else {
                (value * f32::from(i16::MAX)).min(f32::from(i16::MAX))
            };
            i32::from(value as i16)
        };
        (clamp(convert(raw(x))), clamp(convert(raw(y))))
    }
}

/// The direction bits of a stick at `(x, y)`, `shift` bits after those of
/// the left stick (Ryujinx Hid.cs, UpdateStickButtons).
fn stick_buttons((x, y): (i32, i32), shift: u32) -> u64 {
    let bits = [
        (x < -STICK_BUTTON_THRESHOLD, button::STICK_L_LEFT),
        (x > STICK_BUTTON_THRESHOLD, button::STICK_L_RIGHT),
        (y < -STICK_BUTTON_THRESHOLD, button::STICK_L_DOWN),
        (y > STICK_BUTTON_THRESHOLD, button::STICK_L_UP),
    ];
    bits.iter()
        .filter(|(set, _)| *set)
        .fold(0, |buttons, (_, bit)| buttons | bit << shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard() -> Keyboard {
        Keyboard::new(Input::default())
    }

    fn press(keyboard: &mut Keyboard, key: Key) {
        keyboard.handle(KeyEvent { key, pressed: true });
    }

    #[test]
    fn each_button_has_its_key() {
        let mut keyboard = keyboard();
        let keys = [
            Key::Z,
            Key::X,
            Key::C,
            Key::V,
            Key::F,
            Key::H,
            Key::E,
            Key::U,
            Key::Q,
            Key::O,
            Key::Equal,
            Key::Minus,
            Key::Left,
            Key::Up,
            Key::Right,
            Key::Down,
        ];
        for (bit, key) in keys.into_iter().enumerate() {
            press(&mut keyboard, key);
            assert_eq!(keyboard.state().buttons, (2 << bit) - 1, "{key:?}");
        }
        keyboard.handle(KeyEvent {
            key: Key::Z,
            pressed: false,
        });
        assert_eq!(keyboard.state().buttons, 0xfffe);
    }

    /// Stick keys move the stick as in Ryujinx, and set the direction bits.
    /// Opposite keys cancel.
    #[test]
    fn stick_keys_move_the_sticks() {
        let mut keyboard = keyboard();
        press(&mut keyboard, Key::W);
        press(&mut keyboard, Key::A);
        let state = keyboard.state();
        assert_eq!(state.stick_l, (-23169, 23168));
        assert_eq!(state.buttons, button::STICK_L_LEFT | button::STICK_L_UP);
        press(&mut keyboard, Key::D);
        press(&mut keyboard, Key::K);
        press(&mut keyboard, Key::L);
        let state = keyboard.state();
        assert_eq!(state.stick_l, (0, 32766));
        assert_eq!(state.stick_r, (23168, -23169));
        // StickLUp, StickRRight and StickRDown.
        assert_eq!(state.buttons, 1 << 17 | 1 << 22 | 1 << 23);
    }

    #[test]
    fn release_all_releases_the_buttons_and_sticks() {
        let input = Input::default();
        let mut keyboard = Keyboard::new(input.clone());
        press(&mut keyboard, Key::Z);
        press(&mut keyboard, Key::W);
        keyboard.release_all();
        assert_eq!(input.get(PLAYER_1), PadState::default());
    }

    #[test]
    fn events_set_the_input_of_hid() {
        let input = Input::default();
        let mut keyboard = Keyboard::new(input.clone());
        press(&mut keyboard, Key::Equal);
        assert_eq!(input.get(PLAYER_1).buttons, button::PLUS);
    }
}
