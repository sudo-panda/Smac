// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Cargo runner (`scripts/sign-and-run.sh`) signs each binary with
//! `entitlements.plist` before it runs. These tests check the signatures
//! that it makes, and what Hypervisor.framework does without them.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::path::{Path, PathBuf};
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

/// Copies this test binary into a folder for this process and `name`, and
/// returns the path of the copy.
fn copy_of_this_binary(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("hypervisor_entitlement")
        .join(format!("{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("copy");
    fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
    binary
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

    // With --list, the copy prints its test names and stops.
    let binary = copy_of_this_binary("parallel_runs");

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
    fs::remove_dir_all(binary.parent().unwrap()).unwrap();
}

mod needs_vm {
    use std::fs;
    use std::process::Command;

    use smac::hv::{Error, Vm};

    use super::{copy_of_this_binary, has_hypervisor_entitlement};

    /// HV_DENIED in arm64/hv/hv_kern_types.h.
    const HV_DENIED: u32 = 0xfae9_4007;

    #[test]
    fn binary_without_entitlement_gets_hv_denied() {
        let binary = copy_of_this_binary("without_entitlement");
        // A new ad-hoc signature without --entitlements removes the
        // entitlement.
        let status = Command::new("codesign")
            .args(["--sign", "-", "--force"])
            .arg(&binary)
            .output()
            .expect("run codesign")
            .status;
        assert!(status.success());
        assert!(!has_hypervisor_entitlement(&binary));

        // The copy runs directly, not through the runner, so it keeps this
        // signature.
        let output = Command::new(&binary)
            .args([
                "--ignored",
                "--exact",
                "needs_vm::vm_new_fails_without_entitlement",
            ])
            .output()
            .expect("run the copy");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the copy failed:\n{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::remove_dir_all(binary.parent().unwrap()).unwrap();
    }

    #[test]
    #[ignore = "binary_without_entitlement_gets_hv_denied runs this test in a copy without the entitlement"]
    fn vm_new_fails_without_entitlement() {
        // The second call shows that a failed Vm::new leaves no VM behind.
        for _ in 0..2 {
            let error = Vm::new().unwrap_err();
            assert!(
                matches!(error, Error::Hv { call: "hv_vm_create", code } if code as u32 == HV_DENIED),
                "unexpected error: {error}"
            );
        }
    }
}
