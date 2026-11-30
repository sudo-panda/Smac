// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Cargo runner (`scripts/sign-and-run.sh`) signs each binary with
//! `entitlements.plist` before it runs. These tests check the signatures
//! that it makes.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

fn has_hypervisor_entitlement(binary: &Path) -> bool {
    let output = Command::new("codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(binary)
        .output()
        .expect("run codesign");
    assert!(
        output.status.success(),
        "codesign --display failed for {}:\n{}",
        binary.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let entitlements = String::from_utf8_lossy(&output.stdout);
    entitlements.contains("<key>com.apple.security.hypervisor</key><true/>")
}

#[test]
fn runner_signs_binary_with_hypervisor_entitlement() {
    let exe = std::env::current_exe().unwrap();
    assert!(
        has_hypervisor_entitlement(&exe),
        "{} does not have the hypervisor entitlement",
        exe.display()
    );
}

#[test]
fn runner_signs_same_binary_in_parallel_runs() {
    const RUNS: usize = 32;

    // A copy of this test binary. With --list it prints its test names and
    // stops.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("hypervisor_entitlement")
        .join(std::process::id().to_string());
    fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("copy");
    fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();

    let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-and-run.sh");
    let runs: Vec<_> = (0..RUNS)
        .map(|_| {
            Command::new(&runner)
                .arg(&binary)
                .arg("--list")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start the runner")
        })
        .collect();
    for run in runs {
        let output = run.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "a parallel run failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(has_hypervisor_entitlement(&binary));
    fs::remove_dir_all(&dir).unwrap();
}
