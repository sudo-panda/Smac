// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the parts of Smac that come from pinned open sources. A build
//! without the downloads needs the network once; then they stay in
//! Cargo's build folder.
//!
//! - The zstd decoders (`smac::zstd`): it downloads the zstd source of
//!   kinnay/zbic at the commit of the `[zbic]` table of pins.toml, checks
//!   the SHA-256 of each file, and compiles native/zstd.cpp twice, for
//!   standard zstd and for ZBIC.
//! - The time zone database (`smac::tzdata`): it downloads the IANA tzdata
//!   release of the `[tzdata]` table, checks its SHA-256, compiles it with
//!   the zic of macOS, and writes tzdata.rs, a table of the zone files.
//! - The shared fonts (`smac::shared_font`): it downloads the fonts of the
//!   `[fonts]` table and the fonttools wheel of the `[fonttools]` table,
//!   checks their SHA-256, runs scripts/shared_fonts.py with the Python of
//!   the Xcode command line tools, and writes shared_fonts.rs, a table of
//!   the six fonts.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The files of the zstd source, in the src folder of kinnay/zbic.
const FILES: [&str; 3] = ["zstd.c", "zstd.h", "zstd_errors.h"];

/// The source files of the zones that the tz Makefile compiles by default
/// (its PRIMARY_YDATA, etcetera and backward).
const TZDATA_FILES: [&str; 9] = [
    "africa",
    "antarctica",
    "asia",
    "australasia",
    "europe",
    "northamerica",
    "southamerica",
    "etcetera",
    "backward",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=pins.toml");
    println!("cargo:rerun-if-changed=native/zstd.cpp");
    println!("cargo:rerun-if-changed=scripts/shared_fonts.py");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    build_zstd(&out);
    build_tzdata(&out);
    build_shared_fonts(&out);
}

/// The shared fonts that scripts/shared_fonts.py writes, in the order of
/// their types.
const SHARED_FONTS: [&str; 6] = [
    "standard.ttf",
    "chinese_simplified.ttf",
    "extended_chinese_simplified.ttf",
    "chinese_traditional.ttf",
    "korean.ttf",
    "nintendo_extended.ttf",
];

/// Makes the shared fonts in `out`/fonts, unless the stamp there names the
/// same inputs, and writes `out`/shared_fonts.rs: `FONTS`, the bytes of
/// each font in the order of its type.
fn build_shared_fonts(out: &Path) {
    let folder = out.join("fonts");
    let downloads = folder.join("downloads");
    fs::create_dir_all(&downloads).unwrap();
    let script = Path::new("scripts/shared_fonts.py");
    let fonts = pins_table("fonts");
    let commit = pin("fonts", "commit");
    let stamp = folder.join("made");
    // The stamp names each input of the fonts, so that a change of one
    // makes them again.
    let inputs = format!(
        "{fonts:?} {} {} {}",
        pin("fonttools", "sha256"),
        sha256(script).unwrap(),
        tool_version("/usr/bin/python3")
    );
    if fs::read_to_string(&stamp).ok().as_deref() != Some(inputs.as_str()) {
        for (path, expected) in fonts.iter().filter(|(name, _)| name != "commit") {
            // The script finds a variable font as <name>-VF.ttf.
            let name = path.rsplit('/').next().unwrap().replace("[wght]", "-VF");
            let url = format!(
                "https://raw.githubusercontent.com/google/fonts/{commit}/{}",
                path.replace('[', "%5B").replace(']', "%5D")
            );
            download_pinned(&url, &downloads.join(name), expected);
        }
        let wheel = folder.join("fonttools.whl");
        download_pinned(
            &pin("fonttools", "url"),
            &wheel,
            &pin("fonttools", "sha256"),
        );
        run(Command::new("/usr/bin/python3")
            .arg("-I")
            .arg(script)
            .arg(&wheel)
            .arg(&downloads)
            .arg(&folder));
        fs::write(&stamp, &inputs).unwrap();
    }
    let mut table = String::from(
        "/// The bytes of each shared font, in the order of its type.\n\
         pub static FONTS: [&[u8]; 6] = [\n",
    );
    for name in SHARED_FONTS {
        table += &format!("    include_bytes!({:?}),\n", folder.join(name).display());
    }
    table += "];\n";
    fs::write(out.join("shared_fonts.rs"), table).unwrap();
}

/// The value of `key` in the table `[table]` of pins.toml.
fn pin(table: &str, key: &str) -> String {
    pins_table(table)
        .into_iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("pins.toml [{table}] has no {key}"))
}

/// Downloads `url` to `path`, unless `path` has the SHA-256 `expected`
/// already, and checks the SHA-256 of the download.
fn download_pinned(url: &str, path: &Path, expected: &str) {
    if sha256(path).as_deref() == Some(expected) {
        return;
    }
    download(url, path);
    assert_eq!(
        sha256(path).as_deref(),
        Some(expected),
        "{url} has another SHA-256 than pins.toml gives"
    );
}

fn build_zstd(out: &Path) {
    let pin = |key: &str| pin("zbic", key);
    let source = out.join("zbic");
    fs::create_dir_all(&source).unwrap();
    for file in FILES {
        let url = format!(
            "https://raw.githubusercontent.com/kinnay/zbic/{}/src/{file}",
            pin("commit")
        );
        download_pinned(&url, &source.join(file), &pin(file));
    }
    for (library, zbic) in [("smac_zstd", "0"), ("smac_zbic", "1")] {
        cc::Build::new()
            .cpp(true)
            .file("native/zstd.cpp")
            .include(&source)
            .define("SMAC_ZBIC", zbic)
            .std("c++17")
            .opt_level(2)
            .warnings(false)
            .flag("-w")
            .out_dir(out.join(library))
            .compile(library);
    }
}

/// Compiles the tzdata release of pins.toml into `out`/tzdata/zoneinfo
/// with `zic -b fat`, and writes `out`/tzdata.rs: `VERSION`, the release,
/// and `ZONES`, each zone name with the bytes of its file, in the byte
/// order of the names.
fn build_tzdata(out: &Path) {
    let version = pin("tzdata", "version");
    let folder = out.join("tzdata");
    let zoneinfo = folder.join("zoneinfo");
    let stamp = folder.join("compiled");
    // The stamp names each input of the zone files, so that a change of one
    // compiles them again.
    let inputs = format!(
        "{version} {} {TZDATA_FILES:?} -b fat, {}",
        pin("tzdata", "sha256"),
        tool_version("/usr/sbin/zic")
    );
    if fs::read_to_string(&stamp).ok().as_deref() != Some(inputs.as_str()) {
        let source = folder.join("source");
        for old in [&source, &zoneinfo] {
            if old.exists() {
                fs::remove_dir_all(old).unwrap();
            }
        }
        fs::create_dir_all(&source).unwrap();
        let archive = folder.join("tzdata.tar.gz");
        let url = format!("https://data.iana.org/time-zones/releases/tzdata{version}.tar.gz");
        download_pinned(&url, &archive, &pin("tzdata", "sha256"));
        run(Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&source));
        run(Command::new("/usr/sbin/zic")
            .args(["-b", "fat", "-d"])
            .arg(&zoneinfo)
            .args(TZDATA_FILES)
            .current_dir(&source));
        fs::write(&stamp, &inputs).unwrap();
    }
    let mut zones = Vec::new();
    list_files(&zoneinfo, &zoneinfo, &mut zones);
    zones.sort();
    let mut table = format!(
        "/// The IANA tzdata release.\npub const VERSION: &str = {version:?};\n\n\
         /// Each zone name with its zone file, in the byte order of the names.\n\
         pub static ZONES: &[(&str, &[u8])] = &[\n"
    );
    for (name, path) in zones {
        table += &format!("    ({name:?}, include_bytes!({:?})),\n", path.display());
    }
    table += "];\n";
    fs::write(out.join("tzdata.rs"), table).unwrap();
}

/// Adds each file under `folder` to `files`, with its path from `root`.
fn list_files(root: &Path, folder: &Path, files: &mut Vec<(String, PathBuf)>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if fs::metadata(&path).unwrap().is_dir() {
            list_files(root, &path, files);
        } else {
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            files.push((name.to_string(), path.clone()));
        }
    }
}

/// The output of `tool --version`.
fn tool_version(tool: &str) -> String {
    let output = Command::new(tool)
        .arg("--version")
        .output()
        .unwrap_or_else(|error| panic!("cannot run {tool}: {error}"));
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    text.trim().to_string()
}

/// Runs `command`, and panics if it fails.
fn run(command: &mut Command) {
    let status = command.status().expect("cannot run a build tool");
    assert!(status.success(), "{command:?} failed");
}

/// The `name = "value"` lines of the table `[table]` of pins.toml. Names
/// can be quoted.
fn pins_table(table: &str) -> Vec<(String, String)> {
    let text = fs::read_to_string("pins.toml").unwrap();
    let header = format!("[{table}]");
    let mut inside = false;
    let mut pins = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap().trim();
        if line.starts_with('[') {
            inside = line == header;
            continue;
        }
        if !inside || line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("pins.toml {header}: expected name = \"value\""));
        let unquote = |text: &str| text.trim().trim_matches('"').to_string();
        pins.push((unquote(name), unquote(value)));
    }
    pins
}

/// The SHA-256 of the file at `path`, from shasum, or `None` if the file
/// does not exist.
fn sha256(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .expect("cannot run shasum");
    assert!(
        output.status.success(),
        "shasum failed for {}",
        path.display()
    );
    let text = String::from_utf8(output.stdout).unwrap();
    text.split_whitespace().next().map(str::to_string)
}

/// Downloads `url` to `path` with curl.
fn download(url: &str, path: &Path) {
    let status = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--location",
            "--retry",
            "3",
        ])
        .arg("--output")
        .arg(path)
        .arg(url)
        .status()
        .expect("cannot run curl");
    assert!(
        status.success(),
        "cannot download {url}. A build without the downloads needs the network once."
    );
}
