// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The command-line frontend: runs a program until it ends.
//!
//! ```text
//! smac [--seconds <n>] <path>
//! ```
//!
//! `<path>` is an NRO file or a loose ExeFS folder (see `smac::program`).
//! Each text that the program outputs with svcOutputDebugString goes to
//! standard output. `SMAC_TRACE_SVC=1` and `SMAC_TRACE_IPC=1` write trace
//! lines to standard error. `--seconds` stops the run after `<n>` seconds,
//! with an error. The exit status is 0 if the program ended, 1 for an
//! error, which goes to standard error, and 2 for a bad command line.

use std::error::Error;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: smac [--seconds <n>] <path>";

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> ExitCode {
    let (path, limit) = match arguments(std::env::args_os().skip(1).collect()) {
        Ok(arguments) => arguments,
        Err(message) => {
            eprintln!("smac: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(path, limit) {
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

/// The path and the time limit of the command line.
fn arguments(mut arguments: Vec<OsString>) -> Result<(PathBuf, Option<Duration>), String> {
    let mut limit = None;
    if arguments.first().is_some_and(|first| first == "--seconds") {
        let seconds = arguments
            .get(1)
            .and_then(|seconds| seconds.to_str())
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .ok_or("--seconds needs a whole number of seconds")?;
        limit = Some(Duration::from_secs(seconds));
        arguments.drain(..2);
    }
    match <[OsString; 1]>::try_from(arguments) {
        Ok([path]) => Ok((PathBuf::from(path), limit)),
        Err(_) => Err("give one path".into()),
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run(path: PathBuf, limit: Option<Duration>) -> Result<(), Box<dyn Error>> {
    use smac::hv::Vm;
    use smac::kernel::Kernel;
    use smac::process::Process;
    use smac::romfs::RomFs;
    use smac::{cores, fsp, program};

    let program = program::load(&path)?;
    let romfs = program.romfs.as_ref().map(RomFs::from_tree).transpose()?;
    let vm = Vm::new()?;
    let process = Process::new(&vm, &program.image)?;
    let mut kernel = Kernel::new(process.memory(), program.image.settings);
    fsp::register(kernel.registry_mut(), romfs);
    kernel.set_debug_sink(|text| println!("{text}"));
    let (_, result) = cores::run(&process, kernel, limit);
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<(PathBuf, Option<Duration>), String> {
        super::arguments(arguments.iter().map(OsString::from).collect())
    }

    #[test]
    fn the_command_line_has_a_path_and_maybe_a_time_limit() {
        assert_eq!(parse(&["game"]), Ok((PathBuf::from("game"), None)));
        assert_eq!(
            parse(&["--seconds", "5", "game"]),
            Ok((PathBuf::from("game"), Some(Duration::from_secs(5))))
        );
        assert_eq!(parse(&[]), Err("give one path".into()));
        assert_eq!(parse(&["a", "b"]), Err("give one path".into()));
        assert_eq!(
            parse(&["--seconds", "x", "game"]),
            Err("--seconds needs a whole number of seconds".into())
        );
    }
}
