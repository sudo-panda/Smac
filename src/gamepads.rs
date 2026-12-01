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
//! The gyroscope and accelerometer of a gamepad give the motion of the
//! sensors of its player's controller (hid::Motion): the left and the
//! right sensor of a combined Joy-Con pair, else the one sensor of the
//! gamepad.
//!
//! The vibration values of a player's controller make its gamepad rumble
//! (`motors`). A change of a value wakes the SDL thread, which applies the
//! changes that `Gamepads::rumble` gives.
//!
//! `spawn` reads the gamepads with SDL3 on a thread of its own: the sdl3
//! crate treats the first thread that starts SDL as its main thread, and
//! SDL handles gamepad events on the thread that pumps its events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::hid::{Input, Motion, RumbleWaker, SENSORS, VIBRATION_DEVICES, Vibration};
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
    /// The data of a six-axis sensor (below hid::SENSORS) of the gamepad,
    /// in the units and axes of SDL3 (SDL_sensor.h): m/s² for the
    /// accelerometer and rad/s for the gyroscope, with x to the right, y up
    /// and z toward the player.
    Sensor {
        id: u32,
        sensor: usize,
        kind: SensorKind,
        data: [f32; 3],
    },
}

/// A kind of six-axis sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorKind {
    Accelerometer,
    Gyroscope,
}

/// How long a rumble lasts: until the next change, as Ryujinx asks SDL for
/// SDL_HAPTIC_INFINITY (SDL3Gamepad.cs, Rumble), which SDL limits to
/// SDL_MAX_RUMBLE_DURATION_MS, 0xffff (SDL_sysjoystick.h).
pub const RUMBLE_DURATION_MS: u32 = 0xffff;

/// The strengths of the low- and the high-frequency motor of a gamepad,
/// from 0 to 0xffff, for the vibration values of the left and the right
/// device, as Ryujinx computes them with rumble strengths of 1
/// (NpadController.cs, ApplyRumble; SDL3Gamepad.cs, Rumble): the low motor
/// from the right device, mostly its low band, and the high motor from the
/// left device, mostly its high band.
pub fn motors([left, right]: [Vibration; VIBRATION_DEVICES]) -> (u16, u16) {
    let low = (right.amp_low * 0.85 + right.amp_high * 0.15).min(1.0);
    let high = (left.amp_low * 0.15 + left.amp_high * 0.85).min(1.0);
    // Truncated, as Ryujinx casts them to ushort.
    let raw = |strength: f32| (strength * f32::from(u16::MAX)) as u16;
    (raw(low), raw(high))
}

/// The standard gravity in m/s² (SDL_STANDARD_GRAVITY).
const STANDARD_GRAVITY: f32 = 9.80665;

/// The acceleration of SDL `data` in the units and axes of hid, as Eden
/// converts it (sdl_driver.cpp, UpdateMotion): g, with x and z negated
/// and y and z swapped.
fn acceleration([x, y, z]: [f32; 3]) -> [f32; 3] {
    [-x, z, -y].map(|value| value / STANDARD_GRAVITY)
}

/// The angular velocity of SDL `data` in the units and axes of hid, as
/// Eden converts it (sdl_driver.cpp, UpdateMotion): rotations per second,
/// with y and z swapped and the new y negated.
fn angular_velocity([x, y, z]: [f32; 3]) -> [f32; 3] {
    [x, -z, y].map(|value| value / std::f32::consts::TAU)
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
    /// The motion of the sensors of its controller.
    motion: [Motion; SENSORS],
    /// True if the sensors of the gamepad give the motion.
    sensors: bool,
    /// The strengths of the motors of its gamepad.
    rumble: (u16, u16),
}

/// A player with a gamepad profile, for `Gamepads`.
#[derive(Clone, Debug)]
pub struct GamepadPlayer {
    /// The number of the player, 0 for player 1.
    pub player: usize,
    pub mapping: Mapping,
    /// The name of the gamepad of the player, or none for any gamepad.
    pub device: Option<String>,
    /// True if the sensors of the gamepad give the motion of the player's
    /// controller; false if another source gives it, such as DSU.
    pub sensors: bool,
}

impl GamepadPlayer {
    /// `player` with `mapping`, any gamepad, and the sensors of the
    /// gamepad.
    pub fn new(player: usize, mapping: Mapping) -> GamepadPlayer {
        GamepadPlayer {
            player,
            mapping,
            device: None,
            sensors: true,
        }
    }
}

/// The players with gamepad profiles, and their gamepads.
#[derive(Debug)]
pub struct Gamepads {
    input: Input,
    players: Vec<Player>,
    /// The gamepads, by ID and name, in the order in which they came.
    gamepads: Vec<(u32, String)>,
    /// The gamepads that must stop their rumble.
    stops: Vec<u32>,
    /// The rumble waker of the input of the players.
    waker: Option<RumbleWaker>,
}

impl Gamepads {
    /// The players `players`, which set their controllers in `input`.
    pub fn new(input: Input, players: Vec<GamepadPlayer>) -> Gamepads {
        let mut gamepads = Gamepads {
            input,
            players: Vec::new(),
            gamepads: Vec::new(),
            stops: Vec::new(),
            waker: None,
        };
        gamepads.set_players(gamepads.input.clone(), players);
        gamepads
    }

    /// Replaces the players with `players`, which set their controllers in
    /// `input`, for example for the next run of a program. The gamepads
    /// that are there go to them.
    pub fn set_players(&mut self, input: Input, players: Vec<GamepadPlayer>) {
        // The gamepads of the old players stop their rumble.
        for player in &self.players {
            if let Some(id) = player.gamepad.filter(|_| player.rumble != (0, 0)) {
                self.stops.push(id);
            }
        }
        self.input.set_rumble_waker(None);
        input.set_rumble_waker(self.waker.clone());
        self.input = input;
        self.players = players
            .into_iter()
            .map(|player| Player {
                player: player.player,
                device: player.device,
                mapper: Mapper::new(player.mapping),
                gamepad: None,
                motion: [Motion::default(); SENSORS],
                sensors: player.sensors,
                rumble: (0, 0),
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

    /// Sets the function that runs after each change of a vibration value
    /// of the players, or none.
    pub fn set_rumble_waker(&mut self, waker: Option<RumbleWaker>) {
        self.input.set_rumble_waker(waker.clone());
        self.waker = waker;
    }

    /// The changes of rumble since the last call: each gamepad and the
    /// strengths of its low- and high-frequency motors.
    pub fn rumble(&mut self) -> Vec<(u32, u16, u16)> {
        let mut changes: Vec<(u32, u16, u16)> = self.stops.drain(..).map(|id| (id, 0, 0)).collect();
        for player in &mut self.players {
            let Some(id) = player.gamepad else {
                continue;
            };
            let motors = motors(self.input.vibration(player.player));
            if motors != player.rumble {
                player.rumble = motors;
                changes.push((id, motors.0, motors.1));
            }
        }
        changes
    }

    /// The player of the gamepad `id`.
    fn player_of(&mut self, id: u32) -> Option<&mut Player> {
        self.players
            .iter_mut()
            .find(|player| player.gamepad == Some(id))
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
            GamepadEvent::Sensor {
                id,
                sensor,
                kind,
                data,
            } => {
                // One NaN would stay in the orientation of hid.
                if !data.iter().all(|value| value.is_finite()) {
                    return;
                }
                let Some(player) = self.player_of(id).filter(|player| player.sensors) else {
                    return;
                };
                let motion = &mut player.motion[sensor];
                match kind {
                    SensorKind::Accelerometer => motion.acceleration = acceleration(data),
                    SensorKind::Gyroscope => motion.angular_velocity = angular_velocity(data),
                }
                let (number, motion) = (player.player, *motion);
                self.input.set_motion(number, sensor, motion);
                return;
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
            // The gamepad was removed: the controller stops, and is at rest
            // if the gamepad gave its motion.
            None => {
                player.gamepad = None;
                player.mapper.release_all();
                player.rumble = (0, 0);
                player.motion = [Motion::default(); SENSORS];
                if player.sensors {
                    self.input.reset_motion(player.player);
                }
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

/// The sensor (below hid::SENSORS) and the kind of the SDL sensor
/// `sensor` of a gamepad with left and right sensors if `pair`, or none if
/// the sensor is not one of its own. SDL gives a combined Joy-Con pair
/// left and right sensors, and also the right ones as its gyroscope and
/// accelerometer (SDL_hidapi_switch.c and SDL_hidapi_switch2.c, "Use the
/// right sensor in the combined Joy-Con pair"). Another gamepad has its
/// own gyroscope and accelerometer; a left one is that of an extension,
/// such as the Nunchuk of a Wii remote (SDL_hidapi_wii.c).
fn sensor(sensor: sdl3::sensor::SensorType, pair: bool) -> Option<(usize, SensorKind)> {
    use SensorKind::{Accelerometer, Gyroscope};
    use sdl3::sensor::SensorType as S;
    Some(match (sensor, pair) {
        (S::Accelerometer, false) => (0, Accelerometer),
        (S::Gyroscope, false) => (0, Gyroscope),
        (S::AccelerometerLeft, true) => (0, Accelerometer),
        (S::GyroscopeLeft, true) => (0, Gyroscope),
        (S::AccelerometerRight, true) => (1, Accelerometer),
        (S::GyroscopeRight, true) => (1, Gyroscope),
        _ => return None,
    })
}

/// Turns on the sensors that `gamepad` has, and tells whether it has left
/// and right ones, as a combined Joy-Con pair has.
fn enable_sensors(gamepad: &sdl3::gamepad::Gamepad) -> bool {
    use sdl3::sensor::SensorType as S;
    // SDL gives an error for a sensor that the gamepad does not have.
    let enable = |sensor| gamepad.sensor_set_enabled(sensor, true).is_ok();
    enable(S::Accelerometer);
    enable(S::Gyroscope);
    let left = enable(S::AccelerometerLeft) | enable(S::GyroscopeLeft);
    let right = enable(S::AccelerometerRight) | enable(S::GyroscopeRight);
    left && right
}

/// Starts SDL on a new thread, which gives the events of the gamepads to
/// `gamepads` until it drops, and also to `observer` if there is one, for
/// example for "press a button to bind": all events but those of the
/// sensors, which come hundreds of times a second. An error of SDL at the
/// start is an error. SDL can start on one thread for each process (the
/// sdl3 crate), so a program that runs several programs keeps one thread
/// and gives it new players (Gamepads::set_players).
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
            let (sdl, subsystem, mut pump) = match sdl {
                Ok(sdl) => {
                    let _ = started.send(Ok(()));
                    sdl
                }
                Err(error) => {
                    let _ = started.send(Err(format!("SDL: {error}")));
                    return;
                }
            };
            // A change of a vibration value wakes the thread with a user
            // event, which an SDL event queue takes from any thread.
            if let Ok(events) = sdl.event() {
                let sender = events.event_sender();
                let wake = move || {
                    // The queue can be full; the next event applies the
                    // change.
                    let _ = sender.push_event(sdl3::event::Event::User {
                        timestamp: 0,
                        window_id: 0,
                        type_: sdl3::sys::events::SDL_EVENT_USER.0,
                        code: 0,
                        data1: std::ptr::null_mut(),
                        data2: std::ptr::null_mut(),
                    });
                };
                let mut gamepads = gamepads.lock().unwrap_or_else(PoisonError::into_inner);
                gamepads.set_rumble_waker(Some(RumbleWaker(Arc::new(wake))));
            }
            // The open gamepads, which SDL reads while they are open, and
            // whether each has left and right sensors.
            let mut open: HashMap<u32, (sdl3::gamepad::Gamepad, bool)> = HashMap::new();
            while !stopping.load(Ordering::Relaxed) {
                let event = pump.wait_event_timeout(WAIT);
                // After each event or wait: a gamepad without rumble, or that
                // went away, gives an error, which changes nothing.
                let changes = gamepads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .rumble();
                for (id, low, high) in changes {
                    if let Some((gamepad, _)) = open.get_mut(&id) {
                        let _ = gamepad.set_rumble(low, high, RUMBLE_DURATION_MS);
                    }
                }
                let Some(event) = event else {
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
                        let pair = enable_sensors(&gamepad);
                        open.insert(id, (gamepad, pair));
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
                    Event::GamepadSensorUpdated {
                        which,
                        sensor,
                        data,
                        ..
                    } => {
                        let id = u32::from(which);
                        let pair = open.get(&id).is_some_and(|(_, pair)| *pair);
                        let Some((sensor, kind)) = self::sensor(sensor, pair) else {
                            continue;
                        };
                        GamepadEvent::Sensor {
                            id,
                            sensor,
                            kind,
                            data,
                        }
                    }
                    _ => continue,
                };
                let observed = !matches!(event, GamepadEvent::Sensor { .. });
                // The observer gets the event after the gamepads, so it sees
                // a new gamepad in their names.
                gamepads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .handle(event.clone());
                if let Some(observer) = observer.as_ref().filter(|_| observed) {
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
            GamepadPlayer {
                device: Some("Pad A".into()),
                ..GamepadPlayer::new(0, remapped())
            },
            GamepadPlayer::new(3, Mapping::default_gamepad()),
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
            GamepadPlayer::new(0, Mapping::default_gamepad()),
            GamepadPlayer {
                device: Some("Pro Controller".into()),
                ..GamepadPlayer::new(1, Mapping::default_gamepad())
            },
            GamepadPlayer::new(2, Mapping::default_gamepad()),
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

    /// The sensors of a gamepad give the motion of its player's
    /// controller, in g and rotations per second in the axes of hid; when
    /// the gamepad goes away, the controller is at rest.
    #[test]
    fn sensors_give_the_motion_of_the_controller() {
        use std::f32::consts::TAU;
        let input = Input::default();
        let mut gamepads = Gamepads::new(
            input.clone(),
            vec![GamepadPlayer::new(0, Mapping::default_gamepad())],
        );
        gamepads.handle(GamepadEvent::Added {
            id: 3,
            name: "Pad".into(),
        });
        let sensor = |sensor, kind, data| GamepadEvent::Sensor {
            id: 3,
            sensor,
            kind,
            data,
        };
        // At rest, SDL gives 1 g up along y.
        gamepads.handle(sensor(
            0,
            SensorKind::Accelerometer,
            [0.0, STANDARD_GRAVITY, 0.0],
        ));
        gamepads.handle(sensor(
            0,
            SensorKind::Gyroscope,
            [TAU, TAU / 2.0, -TAU / 4.0],
        ));
        let motion = input.motion(0, 0);
        assert_eq!(motion.acceleration, [0.0, 0.0, -1.0]);
        assert_eq!(motion.angular_velocity, [1.0, 0.25, 0.5]);
        gamepads.handle(sensor(
            1,
            SensorKind::Accelerometer,
            [-STANDARD_GRAVITY, 0.0, 0.0],
        ));
        assert_eq!(input.motion(0, 1).acceleration, [1.0, 0.0, 0.0]);
        assert_eq!(input.motion(0, 0), motion);
        // Data that is not finite does not change the motion.
        gamepads.handle(sensor(0, SensorKind::Gyroscope, [f32::NAN, 0.0, 0.0]));
        assert_eq!(input.motion(0, 0), motion);
        gamepads.handle(GamepadEvent::Removed { id: 3 });
        assert_eq!(input.motion(0, 0), Motion::default());
        assert_eq!(input.motion(0, 1), Motion::default());
        // The gamepad of a player whose motion comes from DSU does not
        // change it.
        let player = GamepadPlayer {
            sensors: false,
            ..GamepadPlayer::new(0, Mapping::default_gamepad())
        };
        gamepads.set_players(input.clone(), vec![player]);
        gamepads.handle(GamepadEvent::Added {
            id: 3,
            name: "Pad".into(),
        });
        let dsu = Motion {
            acceleration: [1.0, 0.0, 0.0],
            angular_velocity: [0.5; 3],
        };
        input.set_motion(0, 0, dsu);
        gamepads.handle(sensor(0, SensorKind::Gyroscope, [TAU, 0.0, 0.0]));
        gamepads.handle(GamepadEvent::Removed { id: 3 });
        assert_eq!(input.motion(0, 0), dsu);
    }

    /// A combined Joy-Con pair has left and right sensors: its own
    /// gyroscope and accelerometer repeat the right ones, so they are not
    /// used. Another gamepad has one sensor.
    #[test]
    fn sdl_sensors_map_to_the_sensors_of_the_controller() {
        use sdl3::sensor::SensorType as S;
        assert_eq!(
            sensor(S::Gyroscope, false),
            Some((0, SensorKind::Gyroscope))
        );
        assert_eq!(
            sensor(S::Accelerometer, false),
            Some((0, SensorKind::Accelerometer))
        );
        assert_eq!(sensor(S::Gyroscope, true), None);
        // A Wii remote has the left accelerometer of its Nunchuk.
        assert_eq!(sensor(S::AccelerometerLeft, false), None);
        assert_eq!(
            sensor(S::GyroscopeLeft, true),
            Some((0, SensorKind::Gyroscope))
        );
        assert_eq!(
            sensor(S::AccelerometerRight, true),
            Some((1, SensorKind::Accelerometer))
        );
        assert_eq!(sensor(S::Unknown, false), None);
    }

    /// The motors follow Ryujinx: the low-frequency motor from the right
    /// device, 0.85 of its low band and 0.15 of its high band, and the
    /// high-frequency motor from the left device, 0.15 of its low band and
    /// 0.85 of its high band, at most 1, truncated to 0 to 0xffff.
    #[test]
    fn vibration_values_give_motor_strengths() {
        let value = |amp_low, amp_high| Vibration {
            amp_low,
            amp_high,
            ..Vibration::default()
        };
        assert_eq!(motors([Vibration::default(); 2]), (0, 0));
        assert_eq!(motors([value(0.0, 1.0), value(1.0, 0.0)]), (55704, 55704));
        assert_eq!(motors([value(1.0, 0.0), value(0.0, 1.0)]), (9830, 9830));
        assert_eq!(motors([value(1.0, 1.0), value(2.0, 2.0)]), (65535, 65535));
    }

    /// Rumble gives each change of the motors of a gamepad once; a gamepad
    /// of the old players stops when new players come.
    #[test]
    fn rumble_gives_the_changes_of_the_motors() {
        let input = Input::default();
        let mut gamepads = Gamepads::new(
            input.clone(),
            vec![GamepadPlayer::new(0, Mapping::default_gamepad())],
        );
        gamepads.handle(GamepadEvent::Added {
            id: 5,
            name: "Pad".into(),
        });
        assert_eq!(gamepads.rumble(), []);
        input.set_vibration(
            0,
            1,
            Vibration {
                amp_low: 1.0,
                ..Vibration::default()
            },
        );
        assert_eq!(gamepads.rumble(), [(5, 55704, 0)]);
        assert_eq!(gamepads.rumble(), []);
        // A gamepad that comes back rumbles again.
        gamepads.handle(GamepadEvent::Removed { id: 5 });
        gamepads.handle(GamepadEvent::Added {
            id: 5,
            name: "Pad".into(),
        });
        assert_eq!(gamepads.rumble(), [(5, 55704, 0)]);
        gamepads.set_players(
            Input::default(),
            vec![GamepadPlayer::new(1, Mapping::default_gamepad())],
        );
        assert_eq!(gamepads.rumble(), [(5, 0, 0)]);
        assert_eq!(gamepads.rumble(), []);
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
        gamepads.set_players(
            input.clone(),
            vec![GamepadPlayer::new(1, Mapping::default_gamepad())],
        );
        gamepads.handle(GamepadEvent::Button {
            id: 4,
            button: GamepadButton::East,
            pressed: true,
        });
        assert_eq!(input.get(1).buttons, 1);
    }
}
