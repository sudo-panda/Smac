// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests for the guards of the clean rule. Each test makes its own scratch
//! git repository in the Cargo target folder.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REPO: &str = env!("CARGO_MANIFEST_DIR");

/// A scratch git repository that does not read the user's git configuration.
/// Drop removes it.
struct ScratchRepo {
    dir: PathBuf,
}

impl ScratchRepo {
    fn new(name: &str) -> ScratchRepo {
        // The process ID keeps two test runs at the same time apart.
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("clean_rule")
            .join(format!("{}-{name}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        let repo = ScratchRepo { dir };
        repo.git(["init", "--quiet"]);
        repo
    }

    /// A scratch repository with a copy of the `.gitignore` of this repository.
    fn with_gitignore(name: &str) -> ScratchRepo {
        let repo = ScratchRepo::new(name);
        fs::copy(
            Path::new(REPO).join(".gitignore"),
            repo.dir.join(".gitignore"),
        )
        .unwrap();
        repo
    }

    /// A git command in the scratch repository.
    fn command(&self) -> Command {
        let mut command = Command::new("git");
        command.current_dir(&self.dir);
        // Variables such as GIT_DIR and GIT_INDEX_FILE are set when the tests
        // run inside a git hook. They would point git at the wrong repository.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Git reads a global ignore file from $XDG_CONFIG_HOME/git/ignore
            // even when no configuration names it.
            .env("XDG_CONFIG_HOME", self.dir.join(".git/no-config"))
            .env("GIT_AUTHOR_NAME", "Smac test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Smac test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
        command
    }

    fn run<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command().args(args).output().expect("run git")
    }

    /// Runs git and checks that it succeeds.
    fn git<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let output = self.run(&args);
        assert!(
            output.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn is_ignored(&self, path: &str) -> bool {
        let output = self.run(["check-ignore", "--no-index", "--quiet", path]);
        match output.status.code() {
            Some(0) => true,
            Some(1) => false,
            _ => panic!(
                "git check-ignore failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }
}

impl Drop for ScratchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn gitignore_excludes_keys_game_containers_and_game_folders() {
    let repo = ScratchRepo::with_gitignore("gitignore_excludes");
    for path in [
        "target/debug/smac",
        "prod.keys",
        "tests/homebrew/hello/title.keys",
        "dumps/game.nca",
        "dumps/game.nsp",
        "dumps/game.nsz",
        "dumps/game.xci",
        "dumps/game.xcz",
        "captures/frame.rdc",
        "exefs/main",
        "games/demo/exefs/main",
        "romfs/data.bin",
        "games/demo/romfs/data.bin",
        "tests/other/exefs/main",
        "tests/homebrew-old/exefs/main",
        "tests/homebrew-old/romfs/data.bin",
    ] {
        assert!(repo.is_ignored(path), "{path} is not ignored");
    }
}

#[test]
fn gitignore_keeps_test_homebrew_folders() {
    let repo = ScratchRepo::with_gitignore("gitignore_keeps");
    for path in [
        "src/lib.rs",
        "tests/homebrew/exefs/main",
        "tests/homebrew/hello/exefs/main",
        "tests/homebrew/hello/romfs/data.txt",
        "tests/homebrew/hello/source/main.c",
    ] {
        assert!(!repo.is_ignored(path), "{path} is ignored");
    }
}
