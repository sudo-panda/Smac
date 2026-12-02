// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The state of the settings GUI, which the GUI binary draws with egui. It
//! needs no window, so its tests run it directly.
//!
//! - One page for each of players 1 to 8: the profile of the player, its
//!   gamepad, and the profile on an editor: its controller type and a
//!   binding for each controller input. "Press a button to bind" waits for
//!   the next host input of the kind of the profile (`capture`).
//! - The profiles: select, save and delete.
//! - The games folder and its game list, in the Smac config.
//!
//! Each change of the input config or the Smac config is saved at once;
//! the editor saves its profile when the user saves it. Profile names are
//! the same without regard to case, as the file names of macOS are.
//!
//! The settings edit `input.toml`; the configs of games in `games/` stay
//! as files.

use std::path::{Path, PathBuf};

use crate::amiibo::Amiibo;
use crate::config::{self, Config, Game};
use crate::hid::{ControllerType, PLAYERS};
use crate::mapping::{DeviceKind, HostInput, Target};
use crate::nfp::{self, AmiiboFile};
use crate::profile::{BUILT_IN, InputConfig, PlayerConfig, Profile, Profiles};

/// A half of a gamepad axis binds when it moves past half its range.
const AXIS_CAPTURE_THRESHOLD: f32 = 0.5;

/// A page of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// The page of a player, 0 for player 1.
    Player(usize),
    Games,
}

/// The profile on the page of a player.
#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    /// The name that the profile has, or will have when saved.
    pub name: String,
    pub profile: Profile,
    /// True when the profile has changes that are not saved.
    pub changed: bool,
}

/// The state of the settings.
pub struct Settings {
    data_dir: PathBuf,
    profiles: Profiles,
    pub config: Config,
    pub input: InputConfig,
    /// The names of the profiles, by name.
    pub profile_names: Vec<String>,
    /// The games of the games folder.
    pub games: Vec<Game>,
    /// The file names of the amiibo dumps of the amiibo folder.
    pub amiibo_names: Vec<String>,
    pub page: Page,
    /// The profile of the player of the page.
    pub editor: Option<Editor>,
    /// The controller input that waits for a host input to bind.
    pub capture: Option<Target>,
    /// The player whose profile is on the editor.
    editor_player: Option<usize>,
    /// The error of the page of player 1 at the start, for example a
    /// profile that does not load, for the GUI to show.
    pub start_error: Option<String>,
}

impl Settings {
    /// The settings of the data folder `data_dir`. A games folder that
    /// cannot be read gives an empty game list.
    pub fn load(data_dir: &Path) -> Result<Settings, String> {
        let profiles = Profiles::new(data_dir);
        let config = Config::load(data_dir)?;
        let mut settings = Settings {
            data_dir: data_dir.to_path_buf(),
            profile_names: profiles.names()?,
            profiles,
            input: InputConfig::load(data_dir, None)?,
            games: Vec::new(),
            amiibo_names: Vec::new(),
            page: Page::Player(0),
            editor: None,
            config,
            capture: None,
            editor_player: None,
            start_error: None,
        };
        settings.games = settings.read_games().unwrap_or_default();
        settings.amiibo_names = nfp::names(data_dir).unwrap_or_default();
        // A bad profile of player 1 must not keep the user out of the
        // settings that can fix it.
        settings.start_error = settings.open_player(0).err();
        Ok(settings)
    }

    fn read_games(&self) -> Result<Vec<Game>, String> {
        match &self.config.games_folder {
            Some(folder) => config::games(folder),
            None => Ok(Vec::new()),
        }
    }

    /// Shows the page of `player`, with its profile, as saved, on the
    /// editor. If the profile does not load, the editor is empty.
    pub fn open_player(&mut self, player: usize) -> Result<(), String> {
        self.page = Page::Player(player);
        self.capture = None;
        self.editor = None;
        self.editor_player = Some(player);
        if let Some(settings) = &self.input.players[player] {
            self.editor = Some(Editor {
                name: settings.profile.clone(),
                profile: self.profiles.load(&settings.profile)?,
                changed: false,
            });
        }
        Ok(())
    }

    /// Shows the page of `player`. The editor keeps the changes that are
    /// not saved if it has the profile of `player`, for example after the
    /// games page.
    pub fn show_player(&mut self, player: usize) -> Result<(), String> {
        if self.editor_player == Some(player) {
            self.page = Page::Player(player);
            return Ok(());
        }
        self.open_player(player)
    }

    fn player(&self) -> Result<usize, String> {
        match self.page {
            Page::Player(player) => Ok(player),
            Page::Games => Err("there is no player on the games page".into()),
        }
    }

    /// Gives the player of the page the profile `name`, or no controller,
    /// and saves the input config. The player keeps its gamepad and its
    /// DSU slot.
    pub fn set_profile(&mut self, name: Option<&str>) -> Result<(), String> {
        let player = self.player()?;
        let device = self.input.players[player]
            .as_ref()
            .and_then(|settings| settings.device.clone());
        let dsu = self.input.players[player]
            .as_ref()
            .and_then(|settings| settings.dsu);
        let profile = name.map(|name| self.profiles.load(name)).transpose()?;
        if let Some(profile) = &profile {
            check_player(player, profile, &self.input)?;
        }
        self.input.players[player] = name.map(|name| PlayerConfig {
            profile: name.to_string(),
            device: device.filter(|_| profile.as_ref().is_some_and(is_gamepad)),
            dsu,
        });
        self.input.save(&self.data_dir, None)?;
        self.open_player(player)
    }

    /// Gives the player of the page the gamepad `device`, by name, or any
    /// gamepad, and saves the input config.
    pub fn set_device(&mut self, device: Option<String>) -> Result<(), String> {
        let player = self.player()?;
        let is_gamepad = self
            .editor
            .as_ref()
            .is_some_and(|editor| is_gamepad(&editor.profile));
        let Some(settings) = &mut self.input.players[player] else {
            return Err(format!("player {} has no profile", player + 1));
        };
        if device.is_some() && !is_gamepad {
            return Err(format!(
                "the profile \"{}\" is not a gamepad profile",
                settings.profile
            ));
        }
        settings.device = device;
        self.input.save(&self.data_dir, None)
    }

    /// Connects the host mouse as the mouse of the programs, or not, and
    /// saves the input config.
    pub fn set_mouse(&mut self, mouse: bool) -> Result<(), String> {
        self.input.mouse = mouse;
        self.input.save(&self.data_dir, None)
    }

    /// Lists the amiibo dumps of the amiibo folder again.
    pub fn read_amiibo_names(&mut self) -> Result<(), String> {
        self.amiibo_names = nfp::names(&self.data_dir)?;
        Ok(())
    }

    /// Puts the amiibo with the file name `name` on the reader, or none,
    /// and saves the input config. It gives the amiibo and its file, for
    /// the reader of a run; a dump that does not load is an error, and the
    /// config stays.
    pub fn set_amiibo(
        &mut self,
        name: Option<&str>,
    ) -> Result<Option<(Amiibo, AmiiboFile)>, String> {
        let amiibo = name
            .map(|name| nfp::load(&self.data_dir, name))
            .transpose()?;
        self.input.amiibo = name.map(str::to_string);
        self.input.save(&self.data_dir, None)?;
        Ok(amiibo)
    }

    /// Sets docked mode or handheld mode, and saves the input config.
    pub fn set_docked(&mut self, docked: bool) -> Result<(), String> {
        let handheld = self.input.players[0]
            .as_ref()
            .map(|settings| self.profiles.load(&settings.profile));
        if docked
            && matches!(
                handheld,
                Some(Ok(Profile {
                    controller: ControllerType::Handheld,
                    ..
                }))
            )
        {
            return Err("player 1 has a handheld controller, which needs handheld mode".into());
        }
        self.input.docked = docked;
        self.input.save(&self.data_dir, None)
    }

    /// Sets the controller type of the profile on the editor.
    pub fn set_controller(&mut self, controller: ControllerType) -> Result<(), String> {
        let editor = self.editor.as_mut().ok_or("there is no profile to edit")?;
        editor.profile.controller = controller;
        editor.changed = true;
        Ok(())
    }

    /// Waits for a host input to bind to `target` on the editor.
    pub fn start_capture(&mut self, target: Target) -> Result<(), String> {
        if self.editor.is_none() {
            return Err("there is no profile to edit".into());
        }
        self.capture = Some(target);
        Ok(())
    }

    pub fn cancel_capture(&mut self) {
        self.capture = None;
    }

    /// Takes a host input that went down, or an axis half at `value`, from
    /// 0 to 1. While a capture waits, an input of the kind of the profile
    /// (keys and mouse buttons for a keyboard, buttons and axes past half
    /// their range for a gamepad) binds to its target and ends it. Gives
    /// true if the input bound.
    pub fn host_input(&mut self, input: HostInput, value: f32) -> bool {
        let (Some(target), Some(editor)) = (self.capture, &mut self.editor) else {
            return false;
        };
        let fits = match (&input, editor.profile.mapping.kind) {
            (HostInput::Key(_) | HostInput::Mouse(_), DeviceKind::Keyboard) => value > 0.0,
            (HostInput::Button(_), DeviceKind::Gamepad) => value > 0.0,
            (HostInput::Axis(..), DeviceKind::Gamepad) => value > AXIS_CAPTURE_THRESHOLD,
            _ => false,
        };
        if !fits {
            return false;
        }
        editor.profile.mapping.bindings.insert(target, input);
        editor.changed = true;
        self.capture = None;
        true
    }

    /// Removes the binding of `target` on the editor.
    pub fn unbind(&mut self, target: Target) -> Result<(), String> {
        let editor = self.editor.as_mut().ok_or("there is no profile to edit")?;
        editor.profile.mapping.bindings.remove(&target);
        editor.changed = true;
        Ok(())
    }

    /// Saves the profile on the editor as `name`, and gives it to the
    /// player of the page.
    pub fn save_profile(&mut self, name: &str) -> Result<(), String> {
        let player = self.player()?;
        let editor = self.editor.as_ref().ok_or("there is no profile to save")?;
        // Each player that will have the profile must be able to.
        check_player(player, &editor.profile, &self.input)?;
        for user in self.users(name) {
            check_player(user, &editor.profile, &self.input)?;
            let device = self.input.players[user]
                .as_ref()
                .and_then(|s| s.device.as_ref());
            if device.is_some() && !is_gamepad(&editor.profile) {
                return Err(format!(
                    "player {} has the profile \"{name}\" with a gamepad, so it must stay a \
                     gamepad profile",
                    user + 1
                ));
            }
        }
        self.profiles.save(name, &editor.profile)?;
        self.profile_names = self.profiles.names()?;
        self.set_profile(Some(name))
    }

    /// Deletes the profile file `name`. A profile of a player, or a
    /// built-in profile without a file, cannot be deleted.
    pub fn delete_profile(&mut self, name: &str) -> Result<(), String> {
        if let Some(player) = self.users(name).first() {
            return Err(format!("player {} has the profile \"{name}\"", player + 1));
        }
        let built_in = BUILT_IN.iter().any(|b| b.eq_ignore_ascii_case(name));
        self.profiles.delete(name).map_err(|error| match built_in {
            true => format!("\"{name}\" is a built-in profile"),
            false => error,
        })?;
        self.profile_names = self.profiles.names()?;
        Ok(())
    }

    /// Sets the games folder, or none, saves the Smac config, and lists the
    /// games of the folder.
    pub fn set_games_folder(&mut self, folder: Option<PathBuf>) -> Result<(), String> {
        let config = Config {
            games_folder: folder,
        };
        let games = match &config.games_folder {
            Some(folder) => config::games(folder)?,
            None => Vec::new(),
        };
        config.save(&self.data_dir)?;
        self.config = config;
        self.games = games;
        Ok(())
    }
}

impl Settings {
    /// The players with the profile `name`, without regard to case.
    fn users(&self, name: &str) -> Vec<usize> {
        (0..PLAYERS)
            .filter(|&player| {
                self.input.players[player]
                    .as_ref()
                    .is_some_and(|settings| settings.profile.eq_ignore_ascii_case(name))
            })
            .collect()
    }
}

fn is_gamepad(profile: &Profile) -> bool {
    profile.mapping.kind == DeviceKind::Gamepad
}

/// Checks that `player` can have `profile`: only player 1 can have a
/// handheld controller, and only in handheld mode.
fn check_player(player: usize, profile: &Profile, input: &InputConfig) -> Result<(), String> {
    if profile.controller != ControllerType::Handheld {
        return Ok(());
    }
    if player != 0 {
        return Err(format!(
            "player {} cannot have a handheld controller",
            player + 1
        ));
    }
    if input.docked {
        return Err("a handheld controller needs handheld mode".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::mapping::{Button, GamepadAxis, GamepadButton, MouseButton};

    /// A new, empty data folder for a test, in the folder for temporary
    /// files.
    fn data_dir(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("smac-gui-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn key(code: &str) -> HostInput {
        HostInput::Key(code.into())
    }

    /// At the start, player 1 has the keyboard profile on its page.
    #[test]
    fn the_settings_start_on_player_1() {
        let settings = Settings::load(&data_dir("start")).unwrap();
        assert_eq!(settings.page, Page::Player(0));
        let editor = settings.editor.unwrap();
        assert_eq!(editor.name, "keyboard");
        assert!(!editor.changed);
        assert_eq!(settings.profile_names, ["gamepad", "keyboard"]);
    }

    /// "Press a button to bind" takes the next host input of the kind of
    /// the profile.
    #[test]
    fn a_capture_binds_the_next_input_of_its_kind() {
        let mut settings = Settings::load(&data_dir("capture")).unwrap();
        let a = Target::Button(Button::A);
        assert!(!settings.host_input(key("KeyP"), 1.0));
        settings.start_capture(a).unwrap();
        // A gamepad button, or a key that goes up, does not bind to a
        // keyboard profile.
        assert!(!settings.host_input(HostInput::Button(GamepadButton::South), 1.0));
        assert!(!settings.host_input(key("KeyP"), 0.0));
        assert!(settings.host_input(key("KeyP"), 1.0));
        assert_eq!(settings.capture, None);
        let editor = settings.editor.as_ref().unwrap();
        assert_eq!(editor.profile.mapping.bindings[&a], key("KeyP"));
        assert!(editor.changed);
        settings.start_capture(a).unwrap();
        assert!(settings.host_input(HostInput::Mouse(MouseButton::Left), 1.0));
        settings.start_capture(a).unwrap();
        settings.cancel_capture();
        assert!(!settings.host_input(key("KeyQ"), 1.0));
        settings.unbind(a).unwrap();
        assert!(
            !settings
                .editor
                .unwrap()
                .profile
                .mapping
                .bindings
                .contains_key(&a)
        );
    }

    /// An axis of a gamepad binds past half its range.
    #[test]
    fn gamepad_axes_bind_past_half_their_range() {
        let mut settings = Settings::load(&data_dir("axes")).unwrap();
        settings.set_profile(Some("gamepad")).unwrap();
        let zl = Target::Button(Button::Zl);
        settings.start_capture(zl).unwrap();
        let trigger = HostInput::Axis(GamepadAxis::RightTrigger, true);
        assert!(!settings.host_input(key("KeyP"), 1.0));
        assert!(!settings.host_input(trigger.clone(), 0.3));
        assert!(settings.host_input(trigger.clone(), 0.8));
        assert_eq!(
            settings.editor.unwrap().profile.mapping.bindings[&zl],
            trigger
        );
    }

    /// Profiles are saved, selected and deleted; a profile of a player and
    /// a built-in profile cannot be deleted.
    #[test]
    fn profiles_change_with_their_players() {
        let folder = data_dir("profiles");
        let mut settings = Settings::load(&folder).unwrap();
        settings.set_controller(ControllerType::JoyConLeft).unwrap();
        settings
            .start_capture(Target::Button(Button::LeftSl))
            .unwrap();
        settings.host_input(key("KeyN"), 1.0);
        settings.save_profile("left").unwrap();
        assert_eq!(settings.profile_names, ["gamepad", "keyboard", "left"]);
        let editor = settings.editor.as_ref().unwrap();
        assert_eq!((editor.name.as_str(), editor.changed), ("left", false));
        assert_eq!(
            InputConfig::load(&folder, None).unwrap().players[0]
                .as_ref()
                .unwrap()
                .profile,
            "left"
        );
        let error = settings.delete_profile("left").unwrap_err();
        assert_eq!(error, "player 1 has the profile \"left\"");
        settings.set_profile(Some("keyboard")).unwrap();
        settings.delete_profile("left").unwrap();
        assert_eq!(settings.profile_names, ["gamepad", "keyboard"]);
        assert_eq!(
            settings.delete_profile("gamepad").unwrap_err(),
            "\"gamepad\" is a built-in profile"
        );
        // Player 2 has no profile until it gets one.
        settings.open_player(1).unwrap();
        assert!(settings.editor.is_none());
        settings.set_profile(Some("gamepad")).unwrap();
        settings.set_device(Some("Pro Controller".into())).unwrap();
        let config = InputConfig::load(&folder, None).unwrap();
        assert_eq!(
            config.players[1].as_ref().unwrap().device.as_deref(),
            Some("Pro Controller")
        );
        settings.set_profile(None).unwrap();
        assert_eq!(InputConfig::load(&folder, None).unwrap().players[1], None);
    }

    /// A handheld profile needs player 1 and handheld mode.
    #[test]
    fn handheld_profiles_need_player_1_in_handheld_mode() {
        let mut settings = Settings::load(&data_dir("handheld")).unwrap();
        settings.set_controller(ControllerType::Handheld).unwrap();
        let error = settings.save_profile("hh").unwrap_err();
        assert_eq!(error, "a handheld controller needs handheld mode");
        settings.set_docked(false).unwrap();
        settings.save_profile("hh").unwrap();
        assert!(settings.set_docked(true).is_err());
        settings.open_player(2).unwrap();
        assert_eq!(
            settings.set_profile(Some("hh")).unwrap_err(),
            "player 3 cannot have a handheld controller"
        );
    }

    /// A profile that does not load leaves the page empty, and does not
    /// stop the settings at the start.
    #[test]
    fn a_bad_profile_leaves_the_editor_empty() {
        let folder = data_dir("bad");
        fs::write(
            folder.join("input.toml"),
            "[players.1]\nprofile = \"gone\"\n",
        )
        .unwrap();
        let mut settings = Settings::load(&folder).unwrap();
        assert!(
            settings
                .start_error
                .as_ref()
                .unwrap()
                .contains("there is no profile \"gone\"")
        );
        assert!(settings.editor.is_none());
        settings.open_player(1).unwrap();
        settings.set_profile(Some("keyboard")).unwrap();
        // Player 1's bad profile does not leave player 2's editor.
        assert!(settings.open_player(0).is_err());
        assert!(settings.editor.is_none());
        assert!(settings.save_profile("x").is_err());
    }

    /// The amiibo setting lists the dumps of the amiibo folder, and puts
    /// one on the reader; a missing dump is an error, and the config stays.
    #[test]
    fn the_amiibo_setting_is_saved() {
        let folder = data_dir("amiibo");
        fs::create_dir_all(folder.join("amiibo")).unwrap();
        let mut dump = vec![0_u8; 540];
        dump[0x02..0x08].copy_from_slice(&[0x0f, 0xe0, 0xf1, 0x10, 0xff, 0xee]);
        fs::write(folder.join("amiibo/figure.bin"), &dump).unwrap();
        let mut settings = Settings::load(&folder).unwrap();
        assert_eq!(settings.amiibo_names, ["figure.bin"]);
        let (amiibo, file) = settings.set_amiibo(Some("figure.bin")).unwrap().unwrap();
        assert_eq!(amiibo, Amiibo::load(&dump, None).unwrap());
        assert_eq!(file.path, folder.join("amiibo/figure.bin"));
        assert_eq!(
            InputConfig::load(&folder, None).unwrap().amiibo.as_deref(),
            Some("figure.bin")
        );
        assert!(settings.set_amiibo(Some("gone.bin")).is_err());
        assert_eq!(settings.input.amiibo.as_deref(), Some("figure.bin"));
        assert!(settings.set_amiibo(None).unwrap().is_none());
        assert_eq!(InputConfig::load(&folder, None).unwrap().amiibo, None);
    }

    /// The mouse setting goes to the input config.
    #[test]
    fn the_mouse_setting_is_saved() {
        let folder = data_dir("mouse");
        let mut settings = Settings::load(&folder).unwrap();
        assert!(!settings.input.mouse);
        settings.set_mouse(true).unwrap();
        assert!(InputConfig::load(&folder, None).unwrap().mouse);
    }

    /// Unsaved changes stay after the games page, and go with a reload.
    #[test]
    fn edits_stay_on_the_page_of_their_player() {
        let mut settings = Settings::load(&data_dir("edits")).unwrap();
        settings.set_controller(ControllerType::JoyConPair).unwrap();
        settings.page = Page::Games;
        settings.show_player(0).unwrap();
        assert!(settings.editor.as_ref().unwrap().changed);
        settings.show_player(1).unwrap();
        settings.show_player(0).unwrap();
        assert!(!settings.editor.unwrap().changed);
    }

    /// Saving a profile checks each player that has it, and names are the
    /// same without regard to case.
    #[test]
    fn saved_profiles_fit_all_their_players() {
        let folder = data_dir("shared");
        let mut settings = Settings::load(&folder).unwrap();
        settings.save_profile("Shared").unwrap();
        settings.open_player(1).unwrap();
        settings.set_profile(Some("Shared")).unwrap();
        settings.set_docked(false).unwrap();
        settings.open_player(0).unwrap();
        settings.set_controller(ControllerType::Handheld).unwrap();
        let error = settings.save_profile("Shared").unwrap_err();
        assert_eq!(error, "player 2 cannot have a handheld controller");
        // "shared" is the profile of players 1 and 2.
        let error = settings.delete_profile("shared").unwrap_err();
        assert_eq!(error, "player 1 has the profile \"shared\"");
        assert_eq!(
            settings.delete_profile("Keyboard").unwrap_err(),
            "\"Keyboard\" is a built-in profile"
        );
    }

    /// A new profile keeps the DSU slot of the player.
    #[test]
    fn players_keep_their_dsu_slots() {
        let folder = data_dir("dsu");
        fs::write(
            folder.join("input.toml"),
            "[players.1]\nprofile = \"keyboard\"\ndsu = { server = \"127.0.0.1:26760\", slot = 1 }\n",
        )
        .unwrap();
        let mut settings = Settings::load(&folder).unwrap();
        settings.set_profile(Some("gamepad")).unwrap();
        let config = InputConfig::load(&folder, None).unwrap();
        let player = config.players[0].as_ref().unwrap();
        assert_eq!(player.profile, "gamepad");
        assert_eq!(player.dsu.unwrap().slot, 1);
    }

    #[test]
    fn the_games_folder_gives_the_game_list() {
        let folder = data_dir("games");
        let games = folder.join("Games");
        fs::create_dir_all(games.join("kiwi")).unwrap();
        fs::write(games.join("kiwi/main"), b"module").unwrap();
        let mut settings = Settings::load(&folder.join("data")).unwrap();
        assert!(settings.games.is_empty());
        settings.set_games_folder(Some(games.clone())).unwrap();
        assert_eq!(settings.games.len(), 1);
        assert_eq!(settings.games[0].name, "kiwi");
        let reloaded = Settings::load(&folder.join("data")).unwrap();
        assert_eq!(reloaded.config.games_folder, Some(games));
        assert_eq!(reloaded.games, settings.games);
        assert!(
            settings
                .set_games_folder(Some(folder.join("missing")))
                .is_err()
        );
        settings.set_games_folder(None).unwrap();
        assert!(settings.games.is_empty());
    }
}
