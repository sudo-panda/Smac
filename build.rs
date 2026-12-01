// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the zstd decoders (`smac::zstd`): it downloads the zstd source of
//! kinnay/zbic at the commit of the `[zbic]` table of pins.toml, checks the
//! SHA-256 of each file against pins.toml, and compiles native/zstd.cpp
//! twice, for standard zstd and for ZBIC. A build without the files needs
//! the network once; then the files stay in Cargo's build folder.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The files of the zstd source, in the src folder of kinnay/zbic.
const FILES: [&str; 3] = ["zstd.c", "zstd.h", "zstd_errors.h"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=pins.toml");
    println!("cargo:rerun-if-changed=native/zstd.cpp");
    let pins = pins_table("zbic");
    let pin = |key: &str| -> &str {
        pins.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("pins.toml [zbic] has no {key}"))
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let source = out.join("zbic");
    fs::create_dir_all(&source).unwrap();
    for file in FILES {
        let path = source.join(file);
        let expected = pin(file);
        if sha256(&path).as_deref() == Some(expected) {
            continue;
        }
        let url = format!(
            "https://raw.githubusercontent.com/kinnay/zbic/{}/src/{file}",
            pin("commit")
        );
        download(&url, &path);
        let actual = sha256(&path);
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "{url} has another SHA-256 than pins.toml gives"
        );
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
        "cannot download {url}. A build without the zstd source needs the network once."
    );
}
