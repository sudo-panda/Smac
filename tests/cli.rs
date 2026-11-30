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
    Command::new(env!("CARGO_BIN_EXE_smac"))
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
        "smac: give one path\nusage: smac [--seconds <n>] <path>\n"
    );
}

mod needs_vm {
    use super::*;

    /// The binary needs the hypervisor entitlement, so the test signs it
    /// with the Cargo runner script.
    #[test]
    fn smac_runs_an_nro_and_prints_its_debug_output() {
        let nro = folder("nro").join("hello.nro");
        std::fs::write(&nro, common::nro(hello())).unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-and-run.sh");
        let output = Command::new(script)
            .arg(env!("CARGO_BIN_EXE_smac"))
            .args(["--seconds", "10"])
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
