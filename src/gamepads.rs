// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Host gamepads. `Gamepads` gives the events of host gamepads to the
//! players with gamepad profiles, through their mappings, and sets their
//! controllers in `hid::Input`. A gamepad goes to the first player without
//! a gamepad whose input config names it, else to the first player without
//! a gamepad whose config names no gamepad. When a gamepad goes away, its
//! player gets a gamepad that has no player, if there is one.
//!
//! `spawn` reads the gamepads with SDL3 on a thread of its own: the sdl3
//! crate treats the first thread that starts SDL as its main thread, and
//! SDL handles gamepad events on the thread that pumps its events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::hid::Input;
use crate::mapping::{GamepadAxis, GamepadButton, HostInput, Mapper, Mapping};

/// An event of a host gamepad, by the ID of the gamepad.
#[derive(Clone, Debug, PartialEq)]
pub enum GamepadEvent {
    Added {
        id: u32,
        name: String,
    },
    Removed {
        id: u32,
    },
    Button {
        id: u32,
        button: GamepadButton,
        pressed: bool,
    },
    /// An axis from -32768 to 32767; the triggers from 0 to 32767.
    Axis {
        id: u32,
        axis: GamepadAxis,
        value: i16,
    },
}

/// A player with a gamepad profile.
#[derive(Debug)]
struct Player {
    player: usize,
    /// The name of the gamepad of the profile, or any gamepad.
    device: Option<String>,
    mapper: Mapper,
    /// The ID of its gamepad, if it has one.
    gamepad: Option<u32>,
}

/// The players with gamepad profiles, and their gamepads.
#[derive(Debug)]
pub struct Gamepads {
    input: Input,
    players: Vec<Player>,
    /// The gamepads, by ID and name, in the order in which they came.
    gamepads: Vec<(u32, String)>,
}

impl Gamepads {
    /// The players `players`: each with its number (0 for player 1), its
    /// mapping, and the name of its gamepad or none for any gamepad. They
    /// set their controllers in `input`.
    pub fn new(input: Input, players: Vec<(usize, Mapping, Option<String>)>) -> Gamepads {
        let mut gamepads = Gamepads {
            input,
            players: Vec::new(),
            gamepads: Vec::new(),
        };
        gamepads.set_players(gamepads.input.clone(), players);
        gamepads
    }

    /// Replaces the players with `players`, which set their controllers in
    /// `input`, for example for the next run of a program. The gamepads
    /// that are there go to them.
    pub fn set_players(&mut self, input: Input, players: Vec<(usize, Mapping, Option<String>)>) {
        self.input = input;
        self.players = players
            .into_iter()
            .map(|(player, mapping, device)| Player {
                player,
                device,
                mapper: Mapper::new(mapping),
                gamepad: None,
            })
            .collect();
        self.assign();
    }

    /// The names of the gamepads that are there, in the order in which
    /// they came.
    pub fn names(&self) -> Vec<String> {
        self.gamepads.iter().map(|(_, name)| name.clone()).collect()
    }

    /// Gives the gamepads without a player to the players without a
    /// gamepad: first to a player whose config names the gamepad, else to a
    /// player whose config names none.
    fn assign(&mut self) {
        for (id, name) in &self.gamepads {
            if self
                .players
                .iter()
                .any(|player| player.gamepad == Some(*id))
            {
                continue;
            }
            let free = |player: &Player, device: Option<&str>| {
                player.gamepad.is_none() && player.device.as_deref() == device
            };
            let named = self.players.iter().position(|p| free(p, Some(name)));
            let any = self.players.iter().position(|p| free(p, None));
            if let Some(index) = named.or(any) {
                self.players[index].gamepad = Some(*id);
            }
        }
    }

    /// Takes an event of a gamepad.
    pub fn handle(&mut self, event: GamepadEvent) {
        let (id, value) = match event {
            GamepadEvent::Added { id, name } => {
                self.gamepads.push((id, name));
                self.assign();
                return;
            }
            GamepadEvent::Removed { id } => {
                self.gamepads.retain(|(gamepad, _)| *gamepad != id);
                (id, None)
            }
            GamepadEvent::Button {
                id,
                button,
                pressed,
            } => {
                let value = if pressed { 1.0 } else { 0.0 };
                (id, Some(vec![(HostInput::Button(button), value)]))
            }
            GamepadEvent::Axis { id, axis, value } => {
                // The halves of the axis, from 0 to 1.
                let value = f32::from(value);
                let positive = value.max(0.0) / f32::from(i16::MAX);
                let negative = (-value).max(0.0) / -f32::from(i16::MIN);
                let halves = vec![
                    (HostInput::Axis(axis, true), positive),
                    (HostInput::Axis(axis, false), negative),
                ];
                (id, Some(halves))
            }
        };
        let Some(player) = self
            .players
            .iter_mut()
            .find(|player| player.gamepad == Some(id))
        else {
            return;
        };
        let removed = value.is_none();
        match value {
            // The gamepad was removed.
            None => {
                player.gamepad = None;
                player.mapper.release_all();
            }
            Some(values) => {
                for (input, value) in values {
                    player.mapper.set(input, value);
                }
            }
        }
        self.input.set(player.player, player.mapper.state());
        if removed {
            self.assign();
        }
    }
}

/// The thread that reads the gamepads with SDL. It stops when it drops.
pub struct GamepadThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for GamepadThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long the thread waits for an event before it checks whether to
/// stop.
const WAIT: Duration = Duration::from_millis(100);

fn button(button: sdl3::gamepad::Button) -> Option<GamepadButton> {
    use GamepadButton as G;
    use sdl3::gamepad::Button as B;
    Some(match button {
        B::South => G::South,
        B::East => G::East,
        B::West => G::West,
        B::North => G::North,
        B::Back => G::Back,
        B::Guide => G::Guide,
        B::Start => G::Start,
        B::LeftStick => G::LeftStick,
        B::RightStick => G::RightStick,
        B::LeftShoulder => G::LeftShoulder,
        B::RightShoulder => G::RightShoulder,
        B::DPadUp => G::DpadUp,
        B::DPadDown => G::DpadDown,
        B::DPadLeft => G::DpadLeft,
        B::DPadRight => G::DpadRight,
        B::Misc1 => G::Misc1,
        B::RightPaddle1 => G::RightPaddle1,
        B::LeftPaddle1 => G::LeftPaddle1,
        B::RightPaddle2 => G::RightPaddle2,
        B::LeftPaddle2 => G::LeftPaddle2,
        B::Touchpad => G::Touchpad,
        _ => return None,
    })
}

fn axis(axis: sdl3::gamepad::Axis) -> GamepadAxis {
    use sdl3::gamepad::Axis as A;
    match axis {
        A::LeftX => GamepadAxis::LeftX,
        A::LeftY => GamepadAxis::LeftY,
        A::RightX => GamepadAxis::RightX,
        A::RightY => GamepadAxis::RightY,
        A::TriggerLeft => GamepadAxis::LeftTrigger,
        A::TriggerRight => GamepadAxis::RightTrigger,
    }
}

/// Starts SDL on a new thread, which gives the events of the gamepads to
/// `gamepads` until it drops, and also to `observer` if there is one, for
/// example for "press a button to bind". An error of SDL at the start is an
/// error. SDL can start on one thread for each process (the sdl3 crate), so
/// a program that runs several programs keeps one thread and gives it new
/// players (Gamepads::set_players).
pub fn spawn(
    gamepads: Arc<Mutex<Gamepads>>,
    observer: Option<mpsc::Sender<GamepadEvent>>,
) -> Result<GamepadThread, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (started, start) = mpsc::channel();
    let stopping = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("gamepads".into())
        .spawn(move || {
            let sdl = sdl3::init().and_then(|sdl| {
                let subsystem = sdl.gamepad()?;
                let pump = sdl.event_pump()?;
                Ok((sdl, subsystem, pump))
            });
            let (_sdl, subsystem, mut pump) = match sdl {
                Ok(sdl) => {
                    let _ = started.send(Ok(()));
                    sdl
                }
                Err(error) => {
                    let _ = started.send(Err(format!("SDL: {error}")));
                    return;
                }
            };
            // The open gamepads, which SDL reads while they are open.
            let mut open = HashMap::new();
            while !stopping.load(Ordering::Relaxed) {
                let Some(event) = pump.wait_event_timeout(WAIT) else {
                    continue;
                };
                use sdl3::event::Event;
                let event = match event {
                    Event::GamepadAdded { which, .. } => {
                        let Ok(gamepad) = subsystem.open(which) else {
                            continue;
                        };
                        let name = gamepad.name().unwrap_or_default();
                        let id = u32::from(which);
                        open.insert(id, gamepad);
                        GamepadEvent::Added { id, name }
                    }
                    Event::GamepadRemoved { which, .. } => {
                        let id = u32::from(which);
                        open.remove(&id);
                        GamepadEvent::Removed { id }
                    }
                    Event::GamepadButtonDown { which, button, .. }
                    | Event::GamepadButtonUp { which, button, .. } => {
                        let pressed = matches!(event, Event::GamepadButtonDown { .. });
                        let Some(button) = self::button(button) else {
                            continue;
                        };
                        GamepadEvent::Button {
                            id: u32::from(which),
                            button,
                            pressed,
                        }
                    }
                    Event::GamepadAxisMotion {
                        which, axis, value, ..
                    } => GamepadEvent::Axis {
                        id: u32::from(which),
                        axis: self::axis(axis),
                        value,
                    },
                    _ => continue,
                };
                // The observer gets the event after the gamepads, so it sees
                // a new gamepad in their names.
                gamepads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .handle(event.clone());
                if let Some(observer) = &observer {
                    // The observer can end before the thread.
                    let _ = observer.send(event);
                }
            }
        })
        .map_err(|error| format!("no thread for the gamepads: {error}"))?;
    let thread = GamepadThread {
        stop,
        thread: Some(thread),
    };
    start
        .recv()
        .map_err(|_| "the thread of the gamepads ended at its start".to_string())??;
    Ok(thread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::PadState;
    use crate::mapping::{Button, Target};

    fn remapped() -> Mapping {
        let mut mapping = Mapping::default_gamepad();
        mapping.bindings.insert(
            Target::Button(Button::B),
            HostInput::Button(GamepadButton::East),
        );
        mapping.bindings.insert(
            Target::Button(Button::A),
            HostInput::Button(GamepadButton::South),
        );
        mapping
    }

    /// Gamepads go to the players in order, or to the player whose
    /// profile names them; a removed gamepad leaves its player with no
    /// buttons pressed.
    #[test]
    fn gamepads_drive_their_players() {
        let input = Input::default();
        let players = vec![
            (0, remapped(), Some("Pad A".to_string())),
            (3, Mapping::default_gamepad(), None),
        ];
        let mut gamepads = Gamepads::new(input.clone(), players);
        let button = |id, button, pressed| GamepadEvent::Button {
            id,
            button,
            pressed,
        };
        // Pad B goes to player 4, the first player for any gamepad.
        gamepads.handle(GamepadEvent::Added {
            id: 2,
            name: "Pad B".into(),
        });
        gamepads.handle(GamepadEvent::Added {
            id: 5,
            name: "Pad A".into(),
        });
        gamepads.handle(button(5, GamepadButton::East, true));
        gamepads.handle(button(2, GamepadButton::East, true));
        // The remapped east button is B for player 1, A for player 4.
        assert_eq!(input.get(0).buttons, 1 << 1);
        assert_eq!(input.get(3).buttons, 1);
        gamepads.handle(GamepadEvent::Axis {
            id: 2,
            axis: GamepadAxis::LeftY,
            value: i16::MIN,
        });
        assert_eq!(input.get(3).stick_l, (0, 32767));
        gamepads.handle(GamepadEvent::Removed { id: 2 });
        assert_eq!(input.get(3), PadState::default());
        // Events of a gamepad that no player has do nothing.
        gamepads.handle(button(9, GamepadButton::South, true));
        assert_eq!(input.get(1), PadState::default());
    }

    /// A player whose config names a gamepad gets it before a player for
    /// any gamepad, and a gamepad without a player goes to a player whose
    /// gamepad went away.
    #[test]
    fn named_players_come_first() {
        let input = Input::default();
        let players = vec![
            (0, Mapping::default_gamepad(), None),
            (
                1,
                Mapping::default_gamepad(),
                Some("Pro Controller".to_string()),
            ),
            (2, Mapping::default_gamepad(), None),
        ];
        let mut gamepads = Gamepads::new(input.clone(), players);
        let add = |id, name: &str| GamepadEvent::Added {
            id,
            name: name.into(),
        };
        let of = |gamepads: &Gamepads| -> Vec<Option<u32>> {
            gamepads
                .players
                .iter()
                .map(|player| player.gamepad)
                .collect()
        };
        gamepads.handle(add(7, "Pro Controller"));
        gamepads.handle(add(8, "Xbox"));
        assert_eq!(of(&gamepads), [Some(8), Some(7), None]);
        gamepads.handle(add(9, "Xbox"));
        gamepads.handle(add(10, "Xbox"));
        assert_eq!(of(&gamepads), [Some(8), Some(7), Some(9)]);
        // Gamepad 10 has no player until gamepad 8 goes away.
        gamepads.handle(GamepadEvent::Removed { id: 8 });
        assert_eq!(of(&gamepads), [Some(10), Some(7), Some(9)]);
        gamepads.handle(GamepadEvent::Removed { id: 7 });
        assert_eq!(of(&gamepads), [Some(10), None, Some(9)]);
    }

    /// SDL starts on its thread, and the thread stops when it drops.
    #[test]
    fn sdl_starts_on_its_own_thread() {
        let gamepads = Gamepads::new(Input::default(), Vec::new());
        let (observer, _events) = mpsc::channel();
        let thread = spawn(Arc::new(Mutex::new(gamepads)), Some(observer)).unwrap();
        drop(thread);
    }

    /// New players get the gamepads that are there.
    #[test]
    fn new_players_get_the_gamepads() {
        let mut gamepads = Gamepads::new(Input::default(), Vec::new());
        gamepads.handle(GamepadEvent::Added {
            id: 4,
            name: "Pad".into(),
        });
        assert_eq!(gamepads.names(), ["Pad"]);
        let input = Input::default();
        gamepads.set_players(input.clone(), vec![(1, Mapping::default_gamepad(), None)]);
        gamepads.handle(GamepadEvent::Button {
            id: 4,
            button: GamepadButton::East,
            pressed: true,
        });
        assert_eq!(input.get(1).buttons, 1);
    }
}
