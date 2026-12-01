// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The host keyboard and mouse as a controller. A host input source, such
//! as a window, gives key events and mouse buttons; `Keyboard` gives them to
//! a mapper (smac::mapping) and sets the state of the controller of its
//! player in `hid::Input`. At the start, the mapping is the default
//! keyboard mapping of Ryujinx (`Mapping::default_keyboard`) for player 1.

use crate::hid::{Input, PadState};
use crate::mapping::{HostInput, Mapper, Mapping, MouseButton};

/// A key that went down or up, by the W3C name of its place on a US
/// layout, for example "KeyW" (UI Events KeyboardEvent code values), as
/// window toolkits give it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: String,
    pub pressed: bool,
}

impl KeyEvent {
    pub fn new(code: &str, pressed: bool) -> KeyEvent {
        KeyEvent {
            code: code.to_string(),
            pressed,
        }
    }
}

/// The keys that are down, through a mapping, as the controller of a
/// player.
#[derive(Debug)]
pub struct Keyboard {
    mapper: Mapper,
    input: Input,
    player: usize,
}

impl Keyboard {
    /// A keyboard with no key down and the default keyboard mapping, which
    /// sets the state of player 1 in `input`.
    pub fn new(input: Input) -> Keyboard {
        Keyboard::with_mapping(input, 0, Mapping::default_keyboard())
    }

    /// A keyboard with no key down and `mapping`, which sets the state of
    /// `player` (0 for player 1) in `input`.
    pub fn with_mapping(input: Input, player: usize, mapping: Mapping) -> Keyboard {
        Keyboard {
            mapper: Mapper::new(mapping),
            input,
            player,
        }
    }

    /// Takes a key event, and sets the new state of the controller.
    pub fn handle(&mut self, event: &KeyEvent) {
        self.set(HostInput::Key(event.code.clone()), event.pressed);
    }

    /// Takes a mouse button that went down or up, and sets the new state of
    /// the controller.
    pub fn mouse(&mut self, button: MouseButton, pressed: bool) {
        self.set(HostInput::Mouse(button), pressed);
    }

    fn set(&mut self, input: HostInput, pressed: bool) {
        self.mapper.set(input, if pressed { 1.0 } else { 0.0 });
        self.input.set(self.player, self.state());
    }

    /// Releases all the keys, for example when the window loses the
    /// focus and gets no more key events.
    pub fn release_all(&mut self) {
        self.mapper.release_all();
        self.input.set(self.player, self.state());
    }

    /// The state of the controller for the keys that are down.
    pub fn state(&self) -> PadState {
        self.mapper.state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_set_the_input_of_player_1() {
        let input = Input::default();
        let mut keyboard = Keyboard::new(input.clone());
        keyboard.handle(&KeyEvent::new("Equal", true));
        // Plus.
        assert_eq!(input.get(0).buttons, 1 << 10);
        keyboard.handle(&KeyEvent::new("Equal", false));
        assert_eq!(input.get(0).buttons, 0);
    }

    #[test]
    fn mouse_buttons_press_their_bindings() {
        use crate::mapping::{Button, Target};
        let input = Input::default();
        let mut mapping = Mapping::default_keyboard();
        let zr = Target::Button(Button::Zr);
        mapping
            .bindings
            .insert(zr, HostInput::Mouse(MouseButton::Right));
        let mut keyboard = Keyboard::with_mapping(input.clone(), 0, mapping);
        keyboard.mouse(MouseButton::Right, true);
        assert_eq!(input.get(0).buttons, 1 << 9);
        keyboard.mouse(MouseButton::Right, false);
        assert_eq!(input.get(0).buttons, 0);
    }

    #[test]
    fn release_all_releases_the_buttons_and_sticks() {
        let input = Input::default();
        let mut keyboard = Keyboard::with_mapping(input.clone(), 2, Mapping::default_keyboard());
        keyboard.handle(&KeyEvent::new("KeyZ", true));
        keyboard.handle(&KeyEvent::new("KeyW", true));
        assert_ne!(input.get(2), PadState::default());
        keyboard.release_all();
        assert_eq!(input.get(2), PadState::default());
        assert_eq!(input.get(0), PadState::default());
    }
}
