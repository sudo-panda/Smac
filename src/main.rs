// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The command-line frontend: runs a program until it ends.
//!
//! ```text
//! smac [--seconds <n>] [--headless <folder>] <path>
//! ```
//!
//! `<path>` is an NRO file or a loose ExeFS folder (see `smac::program`).
//! A window shows the frames of the program, and the keyboard is the
//! controller of player 1 (see `smac::keyboard`). Closing the window ends
//! Smac. Each text that the program outputs with svcOutputDebugString goes
//! to standard output. `SMAC_TRACE_SVC=1` and `SMAC_TRACE_IPC=1` write
//! trace lines to standard error. `--seconds` stops the run after `<n>`
//! seconds, with an error.
//!
//! `--headless` opens no window. It writes each frame that the program
//! shows to `<folder>/frame-<number>.png`, with six digits, and prints a
//! line with its SHA-256 hash: `frame <number>: <width>x<height> sha256
//! <hash>`. The hash is of the RGBA pixels, row by row.
//!
//! The exit status is 0 if the program ended or the user closed the
//! window, 1 for an error, which goes to standard error, and 2 for a bad
//! command line.

use std::error::Error;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

type BoxError = Box<dyn Error + Send + Sync>;

const USAGE: &str = "usage: smac [--seconds <n>] [--headless <folder>] <path>";

/// The options of the command line.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    path: PathBuf,
    limit: Option<Duration>,
    headless: Option<PathBuf>,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> ExitCode {
    let options = match arguments(std::env::args_os().skip(1).collect()) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("smac: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("smac: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> ExitCode {
    eprintln!("smac: Smac runs only on macOS on Apple silicon");
    ExitCode::FAILURE
}

/// The options of the command line: the options with their values, then
/// the path.
fn arguments(mut arguments: Vec<OsString>) -> Result<Options, String> {
    let mut limit = None;
    let mut headless = None;
    loop {
        match arguments.first().and_then(|first| first.to_str()) {
            Some("--seconds") => {
                let seconds = arguments
                    .get(1)
                    .and_then(|seconds| seconds.to_str())
                    .and_then(|seconds| seconds.parse::<u64>().ok())
                    .ok_or("--seconds needs a whole number of seconds")?;
                limit = Some(Duration::from_secs(seconds));
            }
            Some("--headless") => {
                let folder = arguments.get(1).ok_or("--headless needs a folder")?;
                headless = Some(PathBuf::from(folder));
            }
            _ => break,
        }
        arguments.drain(..2);
    }
    match <[OsString; 1]>::try_from(arguments) {
        Ok([path]) => Ok(Options {
            path: PathBuf::from(path),
            limit,
            headless,
        }),
        Err(_) => Err("give one path".into()),
    }
}

/// The frames that wait for the frame writer, at most.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const WAITING_FRAMES: usize = 4;

/// The frame writer of the headless mode: a thread that writes the frames
/// that it receives to PNG files in `folder` and prints their hashes. It
/// ends when the senders close. When `WAITING_FRAMES` frames wait, a send
/// waits too: the program runs slower, and no frame is lost.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn frame_writer(
    folder: PathBuf,
) -> std::io::Result<(
    std::sync::mpsc::SyncSender<smac::compositor::Frame>,
    std::thread::JoinHandle<std::io::Result<()>>,
)> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    std::fs::create_dir_all(&folder)?;
    let (sender, frames) = std::sync::mpsc::sync_channel::<smac::compositor::Frame>(WAITING_FRAMES);
    let writer = std::thread::spawn(move || {
        for frame in frames {
            let pixels = frame.rgba();
            let hash = Sha256::digest(&pixels)
                .iter()
                .fold(String::new(), |mut hash, byte| {
                    let _ = write!(hash, "{byte:02x}");
                    hash
                });
            let png = smac::png::encode_rgba(frame.width, frame.height, &pixels);
            std::fs::write(folder.join(format!("frame-{:06}.png", frame.number)), png)?;
            println!(
                "frame {}: {}x{} sha256 {hash}",
                frame.number, frame.width, frame.height
            );
        }
        Ok(())
    });
    Ok((sender, writer))
}

/// Runs `program` until it ends, or until `limit`. `setup` can change the
/// kernel before the run; its error ends the run before it starts.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn emulate(
    program: smac::program::Program,
    limit: Option<Duration>,
    setup: impl FnOnce(
        &mut smac::kernel::Kernel<&smac::process::ProcessMemory<'_>>,
    ) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    use smac::hv::Vm;
    use smac::kernel::Kernel;
    use smac::process::Process;
    use smac::romfs::RomFs;
    use smac::{cores, fsp};

    let romfs = program.romfs.as_ref().map(RomFs::from_tree).transpose()?;
    let vm = Vm::new()?;
    let process = Process::new(&vm, &program.image)?;
    let mut kernel = Kernel::new(process.memory(), program.image.settings);
    fsp::register(kernel.registry_mut(), romfs);
    kernel.set_debug_sink(|text| println!("{text}"));
    setup(&mut kernel)?;
    let (kernel, result) = cores::run(&process, kernel, limit);
    // The kernel has the sink of the screen.
    drop(kernel);
    Ok(result?)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run(options: Options) -> Result<(), BoxError> {
    // A program that does not load, or a bad input config, opens no window.
    let program = smac::program::load(&options.path)?;
    let controllers = Controllers::load(program.program_id)?;
    match options.headless {
        Some(folder) => run_headless(program, options.limit, &controllers, folder),
        None => run_windowed(program, options.limit, controllers),
    }
}

/// The controllers of the players: docked or handheld mode, and the
/// profile of each player that has one, from the input config in the data
/// folder (smac::profile).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct Controllers {
    docked: bool,
    /// Each player with a profile, its profile, and the name of its
    /// gamepad.
    players: Vec<(usize, smac::profile::Profile, Option<String>)>,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Controllers {
    /// The controllers for the program with the program ID `program_id`.
    fn load(program_id: Option<u64>) -> Result<Controllers, BoxError> {
        use smac::hid::ControllerType;
        use smac::mapping::DeviceKind;
        use smac::profile::{InputConfig, Profiles};

        let data_dir = smac::data_dir::data_dir()?;
        let config = InputConfig::load(&data_dir, program_id)?;
        let profiles = Profiles::new(&data_dir);
        let mut players = Vec::new();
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
        }
        Ok(Controllers {
            docked: config.docked,
            players,
        })
    }

    /// Gives the players their controllers in `input`.
    fn connect(&self, input: &smac::hid::Input) {
        input.set_docked(self.docked);
        for player in 0..smac::hid::PLAYERS {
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
}

/// Runs the program, and writes its frames to PNG files in `folder`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run_headless(
    program: smac::program::Program,
    limit: Option<Duration>,
    controllers: &Controllers,
    folder: PathBuf,
) -> Result<(), BoxError> {
    let (sender, writer) = frame_writer(folder)?;
    let result = emulate(program, limit, |kernel| {
        controllers.connect(&kernel.hid_input());
        // The writer ends only after the run.
        kernel.screen().set_sink(move |frame| {
            let _ = sender.send(frame);
        });
        Ok(())
    });
    let written = writer.join().expect("the frame writer does not panic");
    result?;
    Ok(written?)
}

/// Runs the program on other threads, and shows its frames in a window on
/// this thread, the main thread. Closing the window ends Smac. The players
/// with keyboard profiles get the keys of the window, and the players with
/// gamepad profiles get the host gamepads (smac::gamepads).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run_windowed(
    program: smac::program::Program,
    limit: Option<Duration>,
    controllers: Controllers,
) -> Result<(), BoxError> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use smac::gamepads::Gamepads;
    use smac::mapping::DeviceKind;
    use smac::window::{self, Closed, Mailbox, Program};
    use winit::event_loop::EventLoop;

    let (mut keyboards, mut gamepads) = (Vec::new(), Vec::new());
    for (player, profile, device) in &controllers.players {
        let mapping = profile.mapping.clone();
        match mapping.kind {
            DeviceKind::Keyboard => keyboards.push((*player, mapping)),
            DeviceKind::Gamepad => gamepads.push((*player, mapping, device.clone())),
        }
    }

    let event_loop = EventLoop::new()?;
    let proxy = event_loop.create_proxy();
    let mailbox = Mailbox::default();
    let ended = Arc::new(AtomicBool::new(false));
    let (inputs_sender, inputs) = std::sync::mpsc::channel();
    let side = Program {
        mailbox: mailbox.clone(),
        inputs,
        keyboards,
        ended: Arc::clone(&ended),
    };
    let emulator = std::thread::spawn(move || {
        let waker = proxy.clone();
        // The thread of the gamepads reads them while the program runs.
        let mut gamepad_thread = None;
        let result = emulate(program, limit, |kernel| {
            controllers.connect(&kernel.hid_input());
            if !gamepads.is_empty() {
                let players = Gamepads::new(kernel.hid_input(), gamepads);
                gamepad_thread = Some(smac::gamepads::spawn(players)?);
            }
            // The window can end before the program.
            let _ = inputs_sender.send(kernel.hid_input());
            proxy.wake_up();
            kernel.screen().set_sink(move |frame| {
                mailbox.put(frame);
                proxy.wake_up();
            });
            Ok(())
        });
        drop(gamepad_thread);
        ended.store(true, Ordering::Release);
        waker.wake_up();
        result
    });
    match window::run(event_loop, side)? {
        // The threads of the program end with the process.
        Closed::ByUser => Ok(()),
        Closed::Ended => emulator.join().expect("the run does not panic"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Options, String> {
        super::arguments(arguments.iter().map(OsString::from).collect())
    }

    fn options(path: &str, limit: Option<u64>, headless: Option<&str>) -> Options {
        Options {
            path: PathBuf::from(path),
            limit: limit.map(Duration::from_secs),
            headless: headless.map(PathBuf::from),
        }
    }

    #[test]
    fn the_command_line_has_options_and_a_path() {
        assert_eq!(parse(&["game"]), Ok(options("game", None, None)));
        assert_eq!(
            parse(&["--seconds", "5", "game"]),
            Ok(options("game", Some(5), None))
        );
        assert_eq!(
            parse(&["--headless", "frames", "--seconds", "5", "game"]),
            Ok(options("game", Some(5), Some("frames")))
        );
        assert_eq!(parse(&[]), Err("give one path".into()));
        assert_eq!(parse(&["a", "b"]), Err("give one path".into()));
        assert_eq!(
            parse(&["--seconds", "x", "game"]),
            Err("--seconds needs a whole number of seconds".into())
        );
        assert_eq!(
            parse(&["--headless"]),
            Err("--headless needs a folder".into())
        );
    }
}
