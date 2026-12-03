// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Runs a program: the kernel and the cores, with the controllers of the
//! players from the input config (smac::profile). The command-line binary
//! and the GUI binary share it.

use crate::account::User;
use std::any::Any;
use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::amiibo::Amiibo;
use crate::gamepads::GamepadPlayer;
use crate::hid::{self, ControllerType, PLAYERS};
use crate::hv::Vm;
use crate::kernel::Kernel;
use crate::mapping::{DeviceKind, Mapping};
use crate::process::{Process, ProcessMemory};
use crate::profile::{InputConfig, Profile, Profiles};
use crate::program::Program;
use crate::romfs::RomFs;
use crate::save_data::Saves;
use crate::window::Mailbox;
use crate::{cores, data_dir, dsu, fsp, nfp};

pub type BoxError = Box<dyn Error + Send + Sync>;

/// The controllers of the players: docked or handheld mode, and the
/// profile of each player that has one.
pub struct Controllers {
    docked: bool,
    /// True if the host mouse is the mouse of the program.
    mouse: bool,
    /// Each player with a profile, its profile, and the name of its
    /// gamepad.
    players: Vec<(usize, Profile, Option<String>)>,
    /// The players with DSU slots, and their slots.
    dsu: Vec<(usize, dsu::Source)>,
    /// The amiibo on the NFC reader at the start, and its file.
    amiibo: Option<(Amiibo, nfp::AmiiboFile)>,
    /// The user of the console, from `account.toml` in the data folder.
    user: User,
}

impl Controllers {
    /// The controllers for the program with the program ID `program_id`,
    /// from the input config and the profiles in the data folder
    /// `data_dir`, with the checks that the config does not make: only
    /// player 1 can have a handheld controller, only in handheld mode, and
    /// only a gamepad profile can name a gamepad.
    pub fn load(data_dir: &Path, program_id: Option<u64>) -> Result<Controllers, BoxError> {
        let config = InputConfig::load(data_dir, program_id)?;
        let profiles = Profiles::new(data_dir);
        let mut players = Vec::new();
        let mut dsu = Vec::new();
        for (player, settings) in config.players.iter().enumerate() {
            let Some(settings) = settings else {
                continue;
            };
            let profile = profiles.load(&settings.profile)?;
            if profile.controller == ControllerType::Handheld && player != 0 {
                return Err(format!(
                    "player {} has the profile \"{}\" of a handheld controller, which only \
                     player 1 can have",
                    player + 1,
                    settings.profile
                )
                .into());
            }
            if profile.controller == ControllerType::Handheld && config.docked {
                return Err(format!(
                    "player 1 has the profile \"{}\" of a handheld controller, which connects \
                     only in handheld mode: set docked = false in the input config",
                    settings.profile
                )
                .into());
            }
            if settings.device.is_some() && profile.mapping.kind != DeviceKind::Gamepad {
                return Err(format!(
                    "player {} has a device, but the profile \"{}\" is not a gamepad profile",
                    player + 1,
                    settings.profile
                )
                .into());
            }
            players.push((player, profile, settings.device.clone()));
            dsu.extend(settings.dsu.map(|source| (player, source)));
        }
        let amiibo = (config.amiibo.as_deref())
            .map(|name| nfp::load(data_dir, name))
            .transpose()?;
        Ok(Controllers {
            docked: config.docked,
            mouse: config.mouse,
            players,
            dsu,
            amiibo,
            user: User::load(data_dir)?,
        })
    }

    /// Puts the amiibo of the input config on `reader`, if it has one.
    pub fn place_amiibo(&self, reader: &nfp::Reader) {
        if let Some((amiibo, file)) = &self.amiibo {
            reader.place(amiibo.clone(), Some(file.clone()));
        }
    }

    /// Gives the players their controllers in `input`, puts hid and the
    /// applet in docked or handheld mode, and gives the applet the user.
    pub fn connect(&self, input: &hid::Input, applet: &crate::am::Applet) {
        input.set_docked(self.docked);
        applet.set_docked(self.docked);
        applet.account().set_user(self.user.clone());
        input.connect_mouse(self.mouse);
        for player in 0..PLAYERS {
            let controller = self
                .players
                .iter()
                .find(|(p, _, _)| *p == player)
                .map(|(_, profile, _)| profile.controller);
            input
                .connect(player, controller)
                .expect("load checks the players");
        }
    }

    /// The players with keyboard profiles, and their mappings.
    pub fn keyboards(&self) -> Vec<(usize, Mapping)> {
        self.players
            .iter()
            .filter(|(_, profile, _)| profile.mapping.kind == DeviceKind::Keyboard)
            .map(|(player, profile, _)| (*player, profile.mapping.clone()))
            .collect()
    }

    /// The players with gamepad profiles, with their mappings and the
    /// names of their gamepads.
    pub fn gamepads(&self) -> Vec<GamepadPlayer> {
        self.players
            .iter()
            .filter(|(_, profile, _)| profile.mapping.kind == DeviceKind::Gamepad)
            .map(|(player, profile, device)| GamepadPlayer {
                player: *player,
                mapping: profile.mapping.clone(),
                device: device.clone(),
                sensors: !self.dsu.iter().any(|(dsu, _)| dsu == player),
            })
            .collect()
    }

    /// The players with DSU slots, and their slots.
    pub fn dsu(&self) -> &[(usize, dsu::Source)] {
        &self.dsu
    }
}

/// Runs `program` until it ends, or until `limit`. `setup` can change the
/// kernel before the run; its error ends the run before it starts.
pub fn emulate(
    program: Program,
    limit: Option<Duration>,
    setup: impl FnOnce(&mut Kernel<&ProcessMemory<'_>>) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let romfs = program.romfs.as_ref().map(RomFs::from_tree).transpose()?;
    let vm = Vm::new()?;
    let process = Process::new(&vm, &program.image)?;
    let mut kernel = Kernel::new(process.memory(), program.image.settings);
    kernel.set_modules(program.modules.clone());
    let saves = Saves::new(data_dir::data_dir(), program.program_id);
    fsp::register(kernel.registry_mut(), romfs, saves);
    // The application areas of amiibo keep the program ID.
    kernel.nfc_reader().set_program_id(program.program_id);
    kernel.set_debug_sink(|text| println!("{text}"));
    kernel.set_warning_sink(|text| eprintln!("smac: warning: {text}"));
    setup(&mut kernel)?;
    if let Some(script) = std::env::var_os("SMAC_INPUT_SCRIPT") {
        let steps = input_script(&script.to_string_lossy())?;
        let input = kernel.hid_input();
        std::thread::spawn(move || play_input_script(&input, &steps));
    }
    let (kernel, result) = cores::run(&process, kernel, limit);
    // SMAC_THREAD_REPORT=1 writes a report of the threads at the end.
    if std::env::var_os("SMAC_THREAD_REPORT").is_some_and(|value| value == "1") {
        for line in kernel.thread_report() {
            eprintln!("smac: {line}");
        }
    }
    // The kernel has the sink of the screen.
    drop(kernel);
    Ok(result?)
}

/// The steps of an input script for development (`SMAC_INPUT_SCRIPT`):
/// steps apart by commas, each a time in seconds after the start, a colon,
/// and the buttons of player 1 from then, by their names in profiles,
/// apart by `+`, or nothing to release them. For example
/// `5:plus,5.2:,9:a+b,9.2:`.
fn input_script(script: &str) -> Result<Vec<(Duration, u64)>, BoxError> {
    script
        .split(',')
        .map(|step| {
            let (time, buttons) = step
                .split_once(':')
                .ok_or_else(|| format!("SMAC_INPUT_SCRIPT step {step:?} has no colon"))?;
            let time = Duration::try_from_secs_f64(time.trim().parse::<f64>()?)?;
            let mut bits = 0;
            for name in buttons.split('+').filter(|name| !name.is_empty()) {
                let bit = crate::mapping::button_bit(name.trim())
                    .ok_or_else(|| format!("SMAC_INPUT_SCRIPT has the unknown button {name:?}"))?;
                bits |= 1 << bit;
            }
            Ok((time, bits))
        })
        .collect()
}

/// Sets the buttons of player 1 at the times of `steps`.
fn play_input_script(input: &hid::Input, steps: &[(Duration, u64)]) {
    let start = std::time::Instant::now();
    for &(time, buttons) in steps {
        if let Some(wait) = time.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
        let mut state = input.get(0);
        state.buttons = buttons;
        input.set(0, state);
    }
}

/// A run of a program on a thread of its own, for a window.
pub struct BackgroundRun {
    /// The last frame of the program.
    pub mailbox: Mailbox,
    /// The input of the controllers, once the kernel exists.
    pub inputs: mpsc::Receiver<hid::Input>,
    /// The NFC reader, once the kernel exists.
    pub readers: mpsc::Receiver<nfp::Reader>,
    /// True when the run ended.
    pub ended: Arc<AtomicBool>,
    pub thread: JoinHandle<Result<(), BoxError>>,
}

/// Starts `program` on a new thread, until it ends or until `limit`, with
/// `controllers` and their DSU clients. Its frames go to the mailbox.
/// `wake` runs after each frame, when the input of the controllers is
/// ready, and when the run ends. `setup` gets the input of the controllers
/// before the run, and gives a value that the thread keeps until the run
/// ends, such as a thread that reads host gamepads.
pub fn start(
    program: Program,
    limit: Option<Duration>,
    controllers: Controllers,
    wake: Arc<dyn Fn() + Send + Sync>,
    setup: impl FnOnce(&hid::Input) -> Result<Box<dyn Any + Send>, BoxError> + Send + 'static,
) -> BackgroundRun {
    let mailbox = Mailbox::default();
    let ended = Arc::new(AtomicBool::new(false));
    let (inputs_sender, inputs) = mpsc::channel();
    let (readers_sender, readers) = mpsc::channel();
    let (frames, ending) = (mailbox.clone(), Arc::clone(&ended));
    let thread = thread::spawn(move || {
        let mut kept = None;
        let sink_wake = Arc::clone(&wake);
        let result = emulate(program, limit, |kernel| {
            let input = kernel.hid_input();
            controllers.connect(&input, &kernel.applet());
            controllers.place_amiibo(&kernel.nfc_reader());
            let client = dsu::spawn(&input, controllers.dsu())?;
            kept = Some((client, setup(&input)?));
            // The window can end before the program.
            let _ = inputs_sender.send(input);
            let _ = readers_sender.send(kernel.nfc_reader());
            wake();
            kernel.screen().set_sink(move |frame| {
                frames.put(frame);
                sink_wake();
            });
            Ok(())
        });
        drop(kept);
        ending.store(true, Ordering::Release);
        wake();
        result
    });
    BackgroundRun {
        mailbox,
        inputs,
        readers,
        ended,
        thread,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An input script gives the buttons of each step at its time; an
    /// empty step releases them. A step without a colon or with an unknown
    /// button is an error that names it.
    #[test]
    fn an_input_script_gives_buttons_at_times() {
        let bit = |name| 1_u64 << crate::mapping::button_bit(name).unwrap();
        let steps = input_script("5:plus, 5.2:,9:a+b").unwrap();
        assert_eq!(
            steps,
            [
                (Duration::from_secs(5), bit("plus")),
                (Duration::from_millis(5200), 0),
                (Duration::from_secs(9), bit("a") | bit("b")),
            ]
        );
        let error = input_script("5:plus,6").unwrap_err().to_string();
        assert!(error.contains("\"6\" has no colon"), "{error}");
        let error = input_script("5:jump").unwrap_err().to_string();
        assert!(error.contains("unknown button \"jump\""), "{error}");
    }

    /// The amiibo of the input config loads from the amiibo folder, with
    /// the keys of the data folder if it has them; a missing dump or bad
    /// keys are errors that name the file.
    #[test]
    fn the_input_config_puts_an_amiibo_on_the_reader() {
        let folder = std::env::temp_dir().join(format!("smac-run-amiibo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("amiibo")).unwrap();
        std::fs::write(folder.join("input.toml"), "amiibo = \"figure.bin\"\n").unwrap();
        let error = Controllers::load(&folder, None).err().unwrap().to_string();
        assert!(error.contains("figure.bin"), "{error}");
        let mut dump = vec![0_u8; 540];
        dump[0x02..0x08].copy_from_slice(&[0x0f, 0xe0, 0xf1, 0x10, 0xff, 0xee]);
        std::fs::write(folder.join("amiibo/figure.bin"), &dump).unwrap();
        std::fs::write(folder.join("amiibo/notes.txt"), "no").unwrap();
        std::fs::write(folder.join("amiibo/.figure.bin.smac-new"), &dump).unwrap();
        assert_eq!(nfp::names(&folder).unwrap(), ["figure.bin"]);
        let controllers = Controllers::load(&folder, None).unwrap();
        let reader = nfp::Reader::default();
        controllers.place_amiibo(&reader);
        assert_eq!(reader.amiibo().unwrap(), Amiibo::load(&dump, None).unwrap());
        std::fs::write(folder.join("key_retail.bin"), [0; 10]).unwrap();
        let error = Controllers::load(&folder, None).err().unwrap().to_string();
        assert!(
            error.contains("key_retail.bin: amiibo keys have 160 bytes, not 10"),
            "{error}"
        );
    }

    /// The docked setting of the input config and the user of the account
    /// file reach the applet.
    #[test]
    fn the_docked_setting_and_the_user_reach_the_applet() {
        let folder = std::env::temp_dir().join(format!("smac-run-docked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("input.toml"), "docked = false\n").unwrap();
        std::fs::write(
            folder.join("account.toml"),
            "[user]\nuid = \"11111111111111111111111111111111\"\nnickname = \"P\"\n",
        )
        .unwrap();
        let controllers = Controllers::load(&folder, None).unwrap();
        let applet = crate::am::Applet::default();
        assert!(applet.docked());
        assert_eq!(applet.account().user(), User::default());
        controllers.connect(&hid::Input::default(), &applet);
        assert!(!applet.docked());
        assert_eq!(applet.account().user().nickname, "P");
    }

    /// A player with a DSU slot gets the slot, and the sensors of its
    /// gamepad do not give its motion.
    #[test]
    fn dsu_slots_replace_the_sensors_of_gamepads() {
        let folder = std::env::temp_dir().join(format!("smac-run-dsu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("input.toml"),
            "[players.1]\nprofile = \"gamepad\"\ndsu = { server = \"127.0.0.1:26760\", slot = 2 }\n\n\
             [players.2]\nprofile = \"gamepad\"\n",
        )
        .unwrap();
        let controllers = Controllers::load(&folder, None).unwrap();
        let source = dsu::Source {
            server: "127.0.0.1:26760".parse().unwrap(),
            slot: 2,
        };
        assert_eq!(controllers.dsu(), [(0, source)]);
        let sensors: Vec<(usize, bool)> = controllers
            .gamepads()
            .iter()
            .map(|player| (player.player, player.sensors))
            .collect();
        assert_eq!(sensors, [(0, false), (1, true)]);
    }
}
