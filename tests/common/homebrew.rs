// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the test homebrew in `tests/homebrew/` with devkitA64 and libnx.
//! Tests that use it have `needs_devkitpro` in their names.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The NRO of the test homebrew program in `tests/homebrew/<name>/`.
///
/// The first call checks that the devkitPro packages in `pins.toml` are
/// installed with those versions, and builds all the programs into
/// Cargo's test folder. It panics with the reason if a check or the build
/// fails.
pub fn nro(name: &str) -> Vec<u8> {
    let path = built().join(format!("{name}.nro"));
    fs::read(&path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

/// The folder of the test ExeFS `name` (`tests/homebrew/<name>/` with an
/// `npdm.json`): `exefs/` and `romfs/`. It builds the homebrew as `nro`
/// does.
pub fn exefs(name: &str) -> PathBuf {
    built().join(name)
}

fn built() -> &'static Path {
    static OUT: OnceLock<PathBuf> = OnceLock::new();
    OUT.get_or_init(|| {
        let devkitpro = std::env::var_os("DEVKITPRO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/opt/devkitpro"));
        let installed = check_pins(&devkitpro);
        let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("homebrew");
        // pacman gives installed files the build date of their package, so
        // make cannot see a devkitPro update. The stamp holds the installed
        // versions of the last build, and a change rebuilds everything.
        let stamp = out.join("packages.txt");
        let versions: String = installed
            .iter()
            .map(|(name, version)| format!("{name} {version}\n"))
            .collect();
        let same_packages = fs::read_to_string(&stamp).is_ok_and(|old| old == versions);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/homebrew");
        let mut make = Command::new("make");
        make.arg("-C")
            .arg(&source)
            .arg(format!("DEVKITPRO={}", devkitpro.display()))
            .arg(format!("OUT={}", out.display()));
        if !same_packages {
            make.arg(/* always_make= */ "-B");
        }
        let output = make.output().expect("cannot run make");
        assert!(
            output.status.success(),
            "the test homebrew build failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        fs::write(&stamp, versions).unwrap();
        out
    })
}

/// Checks that each package in the `[devkitpro]` table of `pins.toml` is
/// installed in `devkitpro` with the pinned version, and panics if not.
/// Returns all the installed packages: name to version.
fn check_pins(devkitpro: &Path) -> BTreeMap<String, String> {
    let help = "See tests/homebrew/README.md.";
    let pins = pinned_packages();
    assert!(!pins.is_empty(), "pins.toml has no [devkitpro] packages");
    let database = devkitpro.join("pacman/var/lib/pacman/local");
    let installed = installed_packages(&database).unwrap_or_else(|error| {
        panic!(
            "devkitPro pacman is not installed in {}: {error}. {help}",
            devkitpro.display()
        )
    });
    for (name, version) in pins {
        match installed.get(&name) {
            Some(installed) if *installed == version => {}
            Some(installed) => panic!(
                "devkitPro package {name} {installed} is installed, but pins.toml pins \
                 {version}. {help}"
            ),
            None => panic!("devkitPro package {name} is not installed. {help}"),
        }
    }
    installed
}

/// The `name = "version"` lines of the `[devkitpro]` table of `pins.toml`.
/// A `#` starts a comment. Panics at a line in the table that has another
/// form.
fn pinned_packages() -> Vec<(String, String)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("pins.toml");
    let text = fs::read_to_string(&path).unwrap();
    let mut table = "";
    let mut pins = Vec::new();
    for (number, line) in (1..).zip(text.lines()) {
        let line = line.split('#').next().unwrap().trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            table = line;
            continue;
        }
        if table != "[devkitpro]" {
            continue;
        }
        let pin = line.split_once('=').and_then(|(name, value)| {
            let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
            let name = name.trim();
            let simple = |text: &str| {
                !text.is_empty()
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
            };
            (simple(name) && simple(value)).then(|| (name.to_string(), value.to_string()))
        });
        let Some(pin) = pin else {
            panic!("pins.toml line {number}: expected name = \"version\" in [devkitpro]");
        };
        pins.push(pin);
    }
    pins
}

/// Name to version, from the `desc` file of each package in the pacman
/// database: the line after `%NAME%` and the line after `%VERSION%`.
fn installed_packages(database: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut packages = BTreeMap::new();
    for entry in fs::read_dir(database)? {
        let Ok(desc) = fs::read_to_string(entry?.path().join("desc")) else {
            continue;
        };
        let lines: Vec<&str> = desc.lines().collect();
        let after = |key: &str| {
            let at = lines.iter().position(|line| *line == key)?;
            lines.get(at + 1).map(|line| line.to_string())
        };
        if let (Some(name), Some(version)) = (after("%NAME%"), after("%VERSION%")) {
            packages.insert(name, version);
        }
    }
    Ok(packages)
}
