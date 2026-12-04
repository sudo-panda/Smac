// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Input profiles and the controllers of the players, as TOML files in the
//! data folder (smac::data_dir):
//!
//! - `profiles/<name>.toml`: a profile: the type of the emulated
//!   controller, the kind of host device (keyboard or gamepad), and the
//!   mapping (smac::mapping);
//! - `input.toml`: docked or handheld mode, and the profile of each player,
//!   with the name of its gamepad for a gamepad profile (any gamepad
//!   without a name);
//! - `games/<program ID>.toml`: the same for one game, which selects its
//!   own profiles: it replaces `input.toml` for the program with that
//!   program ID, in 16 lowercase hexadecimal digits
//!   (`0100000000001234.toml`).
//!
//! Two profiles need no file: "keyboard", the default keyboard mapping,
//! and "gamepad", the default gamepad mapping. A file with the same name
//! replaces them. Both have a Pro Controller.
//!
//! A profile file looks like this:
//!
//! ```toml
//! controller = "pro_controller"
//! device = "gamepad"
//! trigger_threshold = 0.5
//!
//! [left_stick]
//! deadzone = 0.1
//! range = 1.0
//!
//! [bindings]
//! a = "button:east"
//! zl = "axis:left_trigger+"
//! left_stick_up = "axis:left_y-"
//! ```
//!
//! The deadzone and the range of the sticks apply to gamepads only, as in
//! Ryujinx.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use winit::keyboard::KeyCode;

use crate::dsu::{self, Source};
use crate::hid::{ControllerType, PLAYERS};
use crate::mapping::{DeviceKind, HostInput, Mapping, StickSettings, TRIGGER_THRESHOLD, Target};

/// The names of the controller types in profiles.
const CONTROLLERS: [(ControllerType, &str); 5] = [
    (ControllerType::ProController, "pro_controller"),
    (ControllerType::Handheld, "handheld"),
    (ControllerType::JoyConPair, "joy_con_pair"),
    (ControllerType::JoyConLeft, "joy_con_left"),
    (ControllerType::JoyConRight, "joy_con_right"),
];

const DEVICES: [(DeviceKind, &str); 2] = [
    (DeviceKind::Keyboard, "keyboard"),
    (DeviceKind::Gamepad, "gamepad"),
];

/// The names of the built-in profiles.
pub const BUILT_IN: [&str; 2] = ["keyboard", "gamepad"];

/// The longest name of a profile.
const NAME_LENGTH: usize = 64;

/// A profile: the controller of a player and its mapping.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub controller: ControllerType,
    pub mapping: Mapping,
}

impl Profile {
    /// The built-in profile `name`, if there is one.
    fn built_in(name: &str) -> Option<Profile> {
        let mapping = match name {
            "keyboard" => Mapping::default_keyboard(),
            "gamepad" => Mapping::default_gamepad(),
            _ => return None,
        };
        Some(Profile {
            controller: ControllerType::ProController,
            mapping,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StickFile {
    deadzone: f32,
    range: f32,
}

impl Default for StickFile {
    fn default() -> StickFile {
        let settings = StickSettings::default();
        StickFile {
            deadzone: settings.deadzone,
            range: settings.range,
        }
    }
}

fn default_threshold() -> f32 {
    TRIGGER_THRESHOLD
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile {
    controller: String,
    device: String,
    #[serde(default = "default_threshold")]
    trigger_threshold: f32,
    #[serde(default)]
    left_stick: StickFile,
    #[serde(default)]
    right_stick: StickFile,
    #[serde(default)]
    bindings: BTreeMap<String, String>,
}

/// The name of `value` in the table `names`.
fn name_of<T: PartialEq>(names: &[(T, &'static str)], value: &T) -> &'static str {
    names.iter().find(|(v, _)| v == value).unwrap().1
}

/// The value of `name` in the table `names`, or an error that names `what`.
fn value_of<T: Copy>(names: &[(T, &str)], name: &str, what: &str) -> Result<T, String> {
    names
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(value, _)| *value)
        .ok_or_else(|| format!("no {what} is named \"{name}\""))
}

fn stick(file: &StickFile, name: &str) -> Result<StickSettings, String> {
    if !(0.0..1.0).contains(&file.deadzone) {
        return Err(format!(
            "the deadzone of the {name} stick is not from 0 to below 1"
        ));
    }
    if !(file.range.is_finite() && file.range > 0.0) {
        return Err(format!("the range of the {name} stick is not above 0"));
    }
    Ok(StickSettings {
        deadzone: file.deadzone,
        range: file.range,
    })
}

impl ProfileFile {
    fn profile(&self) -> Result<Profile, String> {
        let kind = value_of(&DEVICES, &self.device, "device")?;
        let mut bindings = BTreeMap::new();
        for (target, input) in &self.bindings {
            let target: Target = target.parse()?;
            let input = match input.parse()? {
                // The name that winit gives the key in its events: an alias
                // such as "OSLeft" becomes "MetaLeft".
                HostInput::Key(code) => {
                    let key = code
                        .parse::<KeyCode>()
                        .map_err(|_| format!("no key is named \"{code}\""))?;
                    HostInput::Key(key.to_string())
                }
                input => input,
            };
            let fits = matches!(
                (&input, kind),
                (
                    HostInput::Key(_) | HostInput::Mouse(_),
                    DeviceKind::Keyboard
                ) | (
                    HostInput::Button(_) | HostInput::Axis(..),
                    DeviceKind::Gamepad
                )
            );
            if !fits {
                return Err(format!(
                    "a {} profile binds {target} to {input}",
                    self.device
                ));
            }
            bindings.insert(target, input);
        }
        if !(0.0..=1.0).contains(&self.trigger_threshold) {
            return Err("the trigger threshold is not from 0 to 1".into());
        }
        Ok(Profile {
            controller: value_of(&CONTROLLERS, &self.controller, "controller type")?,
            mapping: Mapping {
                kind,
                bindings,
                left_stick: stick(&self.left_stick, "left")?,
                right_stick: stick(&self.right_stick, "right")?,
                trigger_threshold: self.trigger_threshold,
            },
        })
    }

    fn of(profile: &Profile) -> ProfileFile {
        let mapping = &profile.mapping;
        let stick = |settings: StickSettings| StickFile {
            deadzone: settings.deadzone,
            range: settings.range,
        };
        ProfileFile {
            controller: name_of(&CONTROLLERS, &profile.controller).into(),
            device: name_of(&DEVICES, &mapping.kind).into(),
            trigger_threshold: mapping.trigger_threshold,
            left_stick: stick(mapping.left_stick),
            right_stick: stick(mapping.right_stick),
            bindings: mapping
                .bindings
                .iter()
                .map(|(target, input)| (target.to_string(), input.to_string()))
                .collect(),
        }
    }
}

/// Checks the name of a profile: 1 to 64 letters, digits, spaces, "-" and
/// "_", so it is a file name.
fn check_name(name: &str) -> Result<(), String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " -_".contains(c);
    if name.is_empty() || name.len() > NAME_LENGTH || !name.chars().all(allowed) {
        return Err(format!(
            "\"{name}\" is not a profile name: use 1 to {NAME_LENGTH} letters, digits, spaces, \
             \"-\" and \"_\""
        ));
    }
    Ok(())
}

/// The profiles in the data folder.
#[derive(Clone, Debug)]
pub struct Profiles {
    folder: PathBuf,
}

impl Profiles {
    /// The profiles of the data folder `data_dir`.
    pub fn new(data_dir: &Path) -> Profiles {
        Profiles {
            folder: data_dir.join("profiles"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(format!("{name}.toml"))
    }

    /// The profile `name`: its file, or the built-in profile.
    pub fn load(&self, name: &str) -> Result<Profile, String> {
        check_name(name)?;
        let path = self.path(name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Profile::built_in(name)
                    .ok_or_else(|| format!("there is no profile \"{name}\" ({})", path.display()));
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        toml::from_str::<ProfileFile>(&text)
            .map_err(|error| error.to_string())
            .and_then(|file| file.profile())
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Saves `profile` as `name`.
    pub fn save(&self, name: &str, profile: &Profile) -> Result<(), String> {
        check_name(name)?;
        let path = self.path(name);
        let text = toml::to_string(&ProfileFile::of(profile)).map_err(|error| error.to_string())?;
        fs::create_dir_all(&self.folder)
            .and_then(|()| fs::write(&path, text))
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The names of the profiles: the built-in profiles and the profile
    /// files, by name without regard to case.
    pub fn names(&self) -> Result<Vec<String>, String> {
        let mut names: Vec<String> = BUILT_IN.iter().map(|name| name.to_string()).collect();
        let bad = |error: std::io::Error| format!("{}: {error}", self.folder.display());
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries.collect::<Result<Vec<_>, _>>().map_err(bad)?,
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(bad(error)),
        };
        for entry in entries {
            let path = entry.path();
            let name = path.file_stem().and_then(|stem| stem.to_str());
            let is_toml = path
                .extension()
                .is_some_and(|extension| extension == "toml");
            // macOS file names are the same without regard to case, so
            // "Keyboard.toml" is the file of the profile "keyboard".
            if let Some(name) = name.filter(|name| is_toml && check_name(name).is_ok())
                && !names.iter().any(|known| known.eq_ignore_ascii_case(name))
            {
                names.push(name.to_string());
            }
        }
        names.sort_by_key(|name| (name.to_lowercase(), name.clone()));
        Ok(names)
    }

    /// Deletes the profile file `name`. A built-in profile that the file
    /// replaced is the profile `name` again.
    pub fn delete(&self, name: &str) -> Result<(), String> {
        check_name(name)?;
        let path = self.path(name);
        fs::remove_file(&path).map_err(|error| format!("{}: {error}", path.display()))
    }
}

/// The settings of a player.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerConfig {
    /// The name of the profile of the player.
    pub profile: String,
    /// The name of the gamepad of a player with a gamepad profile, or none
    /// for any gamepad.
    pub device: Option<String>,
    /// The DSU slot that gives the motion of the player's controller in
    /// place of the sensors of its gamepad.
    pub dsu: Option<Source>,
}

/// The controllers of the players.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputConfig {
    /// True in docked mode, false in handheld mode.
    pub docked: bool,
    /// True if the host mouse is the mouse of the programs. Off by default,
    /// as in Ryujinx (EnableMouse) and yuzu (mouse_enabled).
    pub mouse: bool,
    /// The file name of the amiibo on the NFC reader at the start, in the
    /// folder `amiibo` of the data folder.
    pub amiibo: Option<String>,
    /// The settings of players 1 to 8; a player without settings has no
    /// controller.
    pub players: [Option<PlayerConfig>; PLAYERS],
}

impl Default for InputConfig {
    /// Docked mode, as in Ryujinx, and the keyboard profile for player 1.
    fn default() -> InputConfig {
        let mut players = [const { None }; PLAYERS];
        players[0] = Some(PlayerConfig {
            profile: "keyboard".into(),
            device: None,
            dsu: None,
        });
        InputConfig {
            docked: true,
            mouse: false,
            amiibo: None,
            players,
        }
    }
}

/// The number of the player with the key `key` in the config: "1" to "8".
/// Other spellings, such as "01", would give one player two keys.
fn player_number(key: &str) -> Result<usize, String> {
    (1..=PLAYERS)
        .find(|number| number.to_string() == key)
        .ok_or_else(|| format!("there is no player \"{key}\": use 1 to {PLAYERS}"))
}

/// `name` if it is the name of a file, without a folder.
fn check_amiibo_name(name: String) -> Result<String, String> {
    let file = Path::new(&name).file_name().and_then(|file| file.to_str());
    match file == Some(name.as_str()) && !name.starts_with('.') {
        true => Ok(name),
        false => Err(format!(
            "the amiibo \"{name}\" is not the name of a file in the amiibo folder"
        )),
    }
}

fn docked_by_default() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayerFile {
    profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dsu: Option<DsuFile>,
}

/// A DSU slot: the server as an IP address and a port, and the slot.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DsuFile {
    server: String,
    slot: u8,
}

impl DsuFile {
    fn source(&self) -> Result<Source, String> {
        let server = self.server.parse().map_err(|_| {
            format!(
                "the DSU server \"{}\" is not an IP address and a port, such as 127.0.0.1:{}",
                self.server,
                dsu::DEFAULT_PORT
            )
        })?;
        if self.slot >= dsu::SLOTS {
            return Err(format!(
                "there is no DSU slot {}: use 0 to {}",
                self.slot,
                dsu::SLOTS - 1
            ));
        }
        Ok(Source {
            server,
            slot: self.slot,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputFile {
    #[serde(default = "docked_by_default")]
    docked: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mouse: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    amiibo: Option<String>,
    /// The players, by their numbers from 1 to 8.
    #[serde(default)]
    players: BTreeMap<String, PlayerFile>,
}

impl InputConfig {
    /// The path of the config in the data folder `data_dir`: the config of
    /// the game with the program ID `program_id`, or the config of all
    /// programs.
    fn path(data_dir: &Path, program_id: Option<u64>) -> PathBuf {
        match program_id {
            Some(id) => data_dir.join(format!("games/{id:016x}.toml")),
            None => data_dir.join("input.toml"),
        }
    }

    /// The config of the program with the program ID `program_id`, or of a
    /// program without one, in the data folder `data_dir`: the config of
    /// the game, if there is one, else the config of all programs, else the
    /// default config.
    pub fn load(data_dir: &Path, program_id: Option<u64>) -> Result<InputConfig, String> {
        let game = program_id.map(|id| InputConfig::path(data_dir, Some(id)));
        let paths = game.into_iter().chain([InputConfig::path(data_dir, None)]);
        let mut found = None;
        for path in paths {
            match fs::read_to_string(&path) {
                Ok(text) => {
                    found = Some((path, text));
                    break;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
        let Some((path, text)) = found else {
            return Ok(InputConfig::default());
        };
        let parse = || -> Result<InputConfig, String> {
            let file: InputFile = toml::from_str(&text).map_err(|error| error.to_string())?;
            let mut players = [const { None }; PLAYERS];
            for (number, player) in file.players {
                let index = player_number(&number)?;
                check_name(&player.profile)?;
                let dsu = player.dsu.as_ref().map(DsuFile::source).transpose()?;
                players[index - 1] = Some(PlayerConfig {
                    profile: player.profile,
                    device: player.device,
                    dsu,
                });
            }
            Ok(InputConfig {
                docked: file.docked,
                mouse: file.mouse,
                amiibo: file.amiibo.map(check_amiibo_name).transpose()?,
                players,
            })
        };
        parse().map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Saves the config in the data folder `data_dir`: for the game with
    /// the program ID `program_id`, or for all programs.
    pub fn save(&self, data_dir: &Path, program_id: Option<u64>) -> Result<(), String> {
        let file = InputFile {
            docked: self.docked,
            mouse: self.mouse,
            amiibo: self.amiibo.clone(),
            players: self
                .players
                .iter()
                .enumerate()
                .filter_map(|(index, player)| {
                    let player = player.as_ref()?;
                    let file = PlayerFile {
                        profile: player.profile.clone(),
                        device: player.device.clone(),
                        dsu: player.dsu.map(|source| DsuFile {
                            server: source.server.to_string(),
                            slot: source.slot,
                        }),
                    };
                    Some(((index + 1).to_string(), file))
                })
                .collect(),
        };
        let path = InputConfig::path(data_dir, program_id);
        let text = toml::to_string(&file).map_err(|error| error.to_string())?;
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|()| fs::write(&path, text))
            .map_err(|error| format!("{}: {error}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::{Button, Direction, GamepadAxis, GamepadButton, Stick};

    /// A new, empty data folder for a test, in the folder for temporary
    /// files.
    fn data_dir(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("smac-profile-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn players_have_one_number_each() {
        assert_eq!(player_number("1"), Ok(1));
        assert_eq!(player_number("8"), Ok(8));
        for bad in ["0", "9", "01", "+1", " 1", "one"] {
            assert!(player_number(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn profiles_can_be_listed_and_deleted() {
        let folder = data_dir("list");
        let profiles = Profiles::new(&folder);
        assert_eq!(profiles.names().unwrap(), ["gamepad", "keyboard"]);
        let keyboard = profiles.load("keyboard").unwrap();
        profiles.save("second pad", &keyboard).unwrap();
        profiles.save("Keyboard", &keyboard).unwrap();
        fs::write(folder.join("profiles/notes.txt"), "not a profile").unwrap();
        assert_eq!(
            profiles.names().unwrap(),
            ["gamepad", "keyboard", "second pad"]
        );
        profiles.delete("second pad").unwrap();
        profiles.delete("Keyboard").unwrap();
        assert_eq!(profiles.names().unwrap(), ["gamepad", "keyboard"]);
        assert!(profiles.load("keyboard").is_ok());
        assert!(profiles.delete("gamepad").is_err());
    }

    #[test]
    fn built_in_profiles_need_no_file() {
        let profiles = Profiles::new(&data_dir("built-in"));
        let keyboard = profiles.load("keyboard").unwrap();
        assert_eq!(keyboard.controller, ControllerType::ProController);
        assert_eq!(keyboard.mapping, Mapping::default_keyboard());
        assert_eq!(
            profiles.load("gamepad").unwrap().mapping,
            Mapping::default_gamepad()
        );
        assert!(profiles.load("gamepad-nintendo").is_err());
        let error = profiles.load("mine").unwrap_err();
        assert!(error.starts_with("there is no profile \"mine\""), "{error}");
        assert!(profiles.load("../input").is_err());
    }

    /// A saved profile loads the same, and replaces a built-in one.
    #[test]
    fn profiles_round_trip() {
        let profiles = Profiles::new(&data_dir("round-trip"));
        let mut mapping = Mapping::default_gamepad();
        mapping.bindings.insert(
            Target::Button(Button::B),
            HostInput::Button(GamepadButton::LeftPaddle1),
        );
        mapping.left_stick = StickSettings {
            deadzone: 0.25,
            range: 1.5,
        };
        let profile = Profile {
            controller: ControllerType::JoyConLeft,
            mapping,
        };
        profiles.save("gamepad", &profile).unwrap();
        assert_eq!(profiles.load("gamepad").unwrap(), profile);
        let text = fs::read_to_string(profiles.path("gamepad")).unwrap();
        assert!(text.contains("controller = \"joy_con_left\""), "{text}");
        assert!(text.contains("b = \"button:left_paddle1\""), "{text}");
    }

    #[test]
    fn a_profile_file_names_its_inputs() {
        let folder = data_dir("file");
        let profiles = Profiles::new(&folder);
        fs::create_dir_all(folder.join("profiles")).unwrap();
        let write = |text: &str| fs::write(folder.join("profiles/p.toml"), text).unwrap();
        write(
            "controller = \"joy_con_pair\"\ndevice = \"gamepad\"\n\n[right_stick]\ndeadzone = 0.2\nrange = 1.0\n\n\
             [bindings]\nzr = \"axis:right_trigger+\"\nright_stick_left = \"axis:right_x-\"\n",
        );
        let profile = profiles.load("p").unwrap();
        assert_eq!(profile.controller, ControllerType::JoyConPair);
        assert_eq!(profile.mapping.right_stick.deadzone, 0.2);
        assert_eq!(profile.mapping.left_stick, StickSettings::default());
        assert_eq!(
            profile.mapping.bindings,
            BTreeMap::from([
                (
                    Target::Button(Button::Zr),
                    HostInput::Axis(GamepadAxis::RightTrigger, true)
                ),
                (
                    Target::Stick(Stick::Right, Direction::Left),
                    HostInput::Axis(GamepadAxis::RightX, false)
                ),
            ])
        );
        // A key alias becomes the name that winit gives the key.
        write(
            "controller = \"pro_controller\"\ndevice = \"keyboard\"\n[bindings]\nzl = \"key:OSLeft\"\n",
        );
        let zl = profiles.load("p").unwrap().mapping.bindings[&Target::Button(Button::Zl)].clone();
        assert_eq!(zl, HostInput::Key("MetaLeft".into()));
        let bad = [
            (
                "controller = \"wii\"\ndevice = \"keyboard\"\n",
                "no controller type is named \"wii\"",
            ),
            (
                "controller = \"handheld\"\ndevice = \"keyboard\"\n[bindings]\na = \"button:south\"\n",
                "a keyboard profile binds a to button:south",
            ),
            (
                "controller = \"handheld\"\ndevice = \"keyboard\"\n[bindings]\na = \"key:Keyz\"\n",
                "no key is named \"Keyz\"",
            ),
            (
                "controller = \"handheld\"\ndevice = \"gamepad\"\n[left_stick]\ndeadzone = 1.0\nrange = 1.0\n",
                "the deadzone of the left stick",
            ),
            (
                "controller = \"handheld\"\ndevice = \"gamepad\"\ncolor = 1\n",
                "unknown field",
            ),
        ];
        for (text, error) in bad {
            write(text);
            let message = profiles.load("p").unwrap_err();
            assert!(message.contains(error), "{message}");
            assert!(message.contains("p.toml"), "{message}");
        }
    }

    /// A game selects its profiles with its own config.
    #[test]
    fn a_game_has_its_own_config() {
        let folder = data_dir("game");
        let id = 0x0100_0000_0000_1234;
        let mut game = InputConfig::default();
        game.players[0].as_mut().unwrap().profile = "gamepad".into();
        game.save(&folder, Some(id)).unwrap();
        assert!(folder.join("games/0100000000001234.toml").exists());
        InputConfig::default().save(&folder, None).unwrap();
        assert_eq!(InputConfig::load(&folder, Some(id)).unwrap(), game);
        let other = Some(id + 1);
        assert_eq!(
            InputConfig::load(&folder, other).unwrap(),
            InputConfig::default()
        );
        assert_eq!(
            InputConfig::load(&folder, None).unwrap(),
            InputConfig::default()
        );
    }

    #[test]
    fn the_input_config_has_the_players() {
        let folder = data_dir("input");
        assert_eq!(
            InputConfig::load(&folder, None).unwrap(),
            InputConfig::default()
        );
        let mut config = InputConfig {
            docked: false,
            mouse: true,
            amiibo: Some("Link.bin".into()),
            ..InputConfig::default()
        };
        config.players[3] = Some(PlayerConfig {
            profile: "gamepad".into(),
            device: Some("Pro Controller".into()),
            dsu: None,
        });
        config.players[4] = Some(PlayerConfig {
            profile: "keyboard".into(),
            device: None,
            dsu: Some(Source {
                server: "127.0.0.1:26760".parse().unwrap(),
                slot: 1,
            }),
        });
        config.save(&folder, None).unwrap();
        assert_eq!(InputConfig::load(&folder, None).unwrap(), config);
        // A game without its own config has the config of all programs.
        let id = Some(0x0100_0000_0000_1234);
        assert_eq!(InputConfig::load(&folder, id).unwrap(), config);
        fs::write(
            folder.join("input.toml"),
            "[players.9]\nprofile = \"keyboard\"\n",
        )
        .unwrap();
        let error = InputConfig::load(&folder, None).unwrap_err();
        assert!(error.contains("there is no player \"9\""), "{error}");
        let dsu = |server: &str, slot: u8| {
            let text = format!(
                "[players.1]\nprofile = \"keyboard\"\ndsu = {{ server = \"{server}\", slot = {slot} }}\n"
            );
            fs::write(folder.join("input.toml"), text).unwrap();
            InputConfig::load(&folder, None)
        };
        let source = dsu("[::1]:26760", 3).unwrap().players[0]
            .as_ref()
            .unwrap()
            .dsu;
        assert_eq!(source.unwrap().server, "[::1]:26760".parse().unwrap());
        let error = dsu("localhost", 0).unwrap_err();
        assert!(error.contains("the DSU server \"localhost\" is not an IP address and a port, such as 127.0.0.1:26760"), "{error}");
        fs::write(folder.join("input.toml"), "amiibo = \"../keys.bin\"\n").unwrap();
        let error = InputConfig::load(&folder, None).unwrap_err();
        assert!(
            error.contains(
                "the amiibo \"../keys.bin\" is not the name of a file in the amiibo folder"
            ),
            "{error}"
        );
        let error = dsu("127.0.0.1:26760", 4).unwrap_err();
        assert!(
            error.contains("there is no DSU slot 4: use 0 to 3"),
            "{error}"
        );
    }
}
