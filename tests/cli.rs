// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The command-line frontend, the `smac` binary.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::guest_program;

// Outputs a text with svcOutputDebugString (0x27), then ends the process
// with svcExitProcess (0x07). SVC numbers from libnx svc.s.
guest_program!(
    hello,
    "    adr  x0, 1f",
    "    mov  x1, #9",
    "    svc  #0x27",
    "    svc  #0x07",
    "1:  .ascii \"hello cli\"",
);

/// A new folder for a test, in Cargo's test folder.
fn folder(name: &str) -> std::path::PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cli")
        .join(name);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn smac(arguments: &[&Path]) -> Output {
    // A data folder that does not exist: the default input config.
    let data = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli/no-data");
    Command::new(env!("CARGO_BIN_EXE_smac"))
        .env("SMAC_DATA_DIR", data)
        .args(arguments)
        .output()
        .unwrap()
}

#[test]
fn a_container_gives_the_error_and_status_1() {
    let nca = folder("container").join("program.nca");
    std::fs::write(&nca, [0; 0x400]).unwrap();
    let output = smac(&[&nca]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with(&format!("smac: {} is an NCA container.", nca.display())),
        "{stderr}"
    );
}

#[test]
fn a_bad_command_line_gives_the_usage_and_status_2() {
    let output = Command::new(env!("CARGO_BIN_EXE_smac")).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "smac: give one path\nusage: smac [--seconds <n>] [--headless <folder>] <path>\n"
    );
}

/// A handheld profile in docked mode would connect no controller: Smac
/// says so before the run, so the test needs no VM.
#[test]
fn a_handheld_profile_in_docked_mode_is_an_error() {
    let folder = folder("handheld-docked");
    let data = folder.join("data");
    std::fs::create_dir_all(data.join("profiles")).unwrap();
    std::fs::write(data.join("input.toml"), "[players.1]\nprofile = \"hh\"\n").unwrap();
    std::fs::write(
        data.join("profiles/hh.toml"),
        "controller = \"handheld\"\ndevice = \"keyboard\"\n",
    )
    .unwrap();
    let nro = folder.join("hello.nro");
    std::fs::write(&nro, common::nro(hello())).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_smac"))
        .env("SMAC_DATA_DIR", &data)
        .args(["--headless"])
        .args([&folder.join("frames"), &nro])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("connects only in handheld mode"),
        "{stderr}"
    );
}

mod needs_vm {
    use super::*;

    /// The binary needs the hypervisor entitlement, so the test signs it
    /// with the Cargo runner script. In headless mode, it opens no window.
    #[test]
    fn smac_runs_an_nro_and_prints_its_debug_output() {
        let folder = folder("nro");
        let nro = folder.join("hello.nro");
        std::fs::write(&nro, common::nro(hello())).unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-and-run.sh");
        let output = Command::new(script)
            .arg(env!("CARGO_BIN_EXE_smac"))
            .env("SMAC_DATA_DIR", folder.join("data"))
            .args(["--seconds", "10", "--headless"])
            .arg(folder.join("frames"))
            .arg(&nro)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "hello cli\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(0));
    }
}

mod needs_devkitpro {
    mod needs_vm {
        use std::fmt::Write;
        use std::path::Path;
        use std::process::Command;

        use sha2::{Digest, Sha256};

        use super::super::common::homebrew;
        use super::super::folder;

        /// The RGBA pixels of the first frame of the test homebrew display:
        /// red is the low byte of x, green the low byte of y, and blue has
        /// the high bits of x and y (the frame bits are 0).
        fn display_frame() -> Vec<u8> {
            (0..720_u32)
                .flat_map(|y| (0..1280_u32).map(move |x| (x, y)))
                .flat_map(|(x, y)| [x as u8, y as u8, (x >> 8 | (y >> 8) << 3) as u8, 0xff])
                .collect()
        }

        /// The input config of the data folder gives player 1 the
        /// controller of its profile: a left Joy-Con (style JoyLeft 0x8,
        /// device type 0x10, footer JoyDualLeftOnly 6 in docked mode), which
        /// the test homebrew players finds.
        #[test]
        fn the_input_config_gives_players_their_controllers() {
            let folder = folder("input-config");
            let data = folder.join("data");
            std::fs::create_dir_all(data.join("profiles")).unwrap();
            std::fs::write(data.join("input.toml"), "[players.1]\nprofile = \"left\"\n").unwrap();
            std::fs::write(
                data.join("profiles/left.toml"),
                "controller = \"joy_con_left\"\ndevice = \"keyboard\"\n",
            )
            .unwrap();
            let nro = folder.join("players.nro");
            std::fs::write(&nro, homebrew::nro("players")).unwrap();
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-and-run.sh");
            let output = Command::new(script)
                .arg(env!("CARGO_BIN_EXE_smac"))
                .env("SMAC_DATA_DIR", &data)
                .args(["--seconds", "20", "--headless"])
                .args([&folder.join("frames"), &nro])
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                output.status.code(),
                Some(0),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let line = "player 1: style 0x8, device type 0x10, footer 6, buttons 0x0";
            assert!(stdout.lines().any(|output| output == line), "{stdout}");
        }

        /// The milestone 11 test: the test homebrew display draws a fixed
        /// pattern into its framebuffer. In headless mode, smac writes each
        /// frame that the compositor shows to a PNG file and prints its
        /// hash. The first frame has the hash of the pattern, and its PNG
        /// file has the pixels of the pattern.
        #[test]
        fn headless_mode_writes_frames_and_their_hashes() {
            let folder = folder("headless");
            let nro = folder.join("display.nro");
            std::fs::write(&nro, homebrew::nro("display")).unwrap();
            let frames = folder.join("frames");
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-and-run.sh");
            let output = Command::new(script)
                .arg(env!("CARGO_BIN_EXE_smac"))
                .env("SMAC_DATA_DIR", folder.join("data"))
                .args(["--seconds", "20", "--headless"])
                .args([&frames, &nro])
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                output.status.code(),
                Some(0),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let pixels = display_frame();
            let hash = Sha256::digest(&pixels)
                .iter()
                .fold(String::new(), |mut hash, byte| {
                    let _ = write!(hash, "{byte:02x}");
                    hash
                });
            let line = format!("frame 1: 1280x720 sha256 {hash}");
            assert!(stdout.lines().any(|output| output == line), "{stdout}");
            assert!(stdout.lines().any(|output| output == "closed"), "{stdout}");
            let png = std::fs::read(frames.join("frame-000001.png")).unwrap();
            assert!(png == smac::png::encode_rgba(1280, 720, &pixels));
        }
    }
}
