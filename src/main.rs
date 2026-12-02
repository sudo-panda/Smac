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

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use smac::run::BoxError;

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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run(options: Options) -> Result<(), BoxError> {
    use smac::run::Controllers;

    // A program that does not load, or a bad input config, opens no window.
    let program = smac::program::load(&options.path)?;
    let controllers = Controllers::load(&smac::data_dir::data_dir()?, program.program_id)?;
    match options.headless {
        Some(folder) => run_headless(program, options.limit, &controllers, folder),
        None => run_windowed(program, options.limit, controllers),
    }
}

/// Runs the program, and writes its frames to PNG files in `folder`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run_headless(
    program: smac::program::Program,
    limit: Option<Duration>,
    controllers: &smac::run::Controllers,
    folder: PathBuf,
) -> Result<(), BoxError> {
    let (sender, writer) = frame_writer(folder)?;
    let result = smac::run::emulate(program, limit, |kernel| {
        controllers.connect(&kernel.hid_input(), &kernel.applet());
        controllers.place_amiibo(&kernel.nfc_reader());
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
    controllers: smac::run::Controllers,
) -> Result<(), BoxError> {
    use std::any::Any;
    use std::sync::{Arc, Mutex};

    use smac::gamepads::Gamepads;
    use smac::window::{self, Closed, Program};
    use winit::event_loop::EventLoop;

    let event_loop = EventLoop::new()?;
    let proxy = event_loop.create_proxy();
    let keyboards = controllers.keyboards();
    let gamepads = controllers.gamepads();
    let run = smac::run::start(
        program,
        limit,
        controllers,
        Arc::new(move || proxy.wake_up()),
        move |input| {
            // The thread of the gamepads reads them while the program runs.
            let thread: Box<dyn Any + Send> = match gamepads.is_empty() {
                true => Box::new(()),
                false => {
                    let players = Gamepads::new(input.clone(), gamepads);
                    Box::new(smac::gamepads::spawn(Arc::new(Mutex::new(players)), None)?)
                }
            };
            Ok(thread)
        },
    );
    let side = Program {
        mailbox: run.mailbox,
        inputs: run.inputs,
        keyboards,
        ended: run.ended,
    };
    match window::run(event_loop, side)? {
        // The threads of the program end with the process.
        Closed::ByUser => Ok(()),
        Closed::Ended => run.thread.join().expect("the run does not panic"),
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
