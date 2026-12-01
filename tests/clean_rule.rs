// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests for the guards of the clean rule: `.gitignore` and the pre-commit
//! hook in `.githooks/`. Each test makes its own scratch git repository in
//! the Cargo target folder.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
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

    /// A scratch repository that uses the pre-commit hook of this repository.
    fn with_hook(name: &str) -> ScratchRepo {
        let repo = ScratchRepo::new(name);
        let hooks = Path::new(REPO).join(".githooks");
        repo.git([
            OsStr::new("config"),
            OsStr::new("core.hooksPath"),
            hooks.as_os_str(),
        ]);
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

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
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

    /// Stages the paths, also paths that a `.gitignore` excludes.
    fn stage(&self, paths: &[&str]) {
        let mut add = vec!["add", "--force", "--"];
        add.extend_from_slice(paths);
        self.git(add);
    }

    /// Stages a submodule commit (a gitlink) at the path. The commit is HEAD,
    /// but any commit hash would do.
    fn stage_gitlink(&self, path: &str) {
        let head = self.git(["rev-parse", "HEAD"]);
        let head = String::from_utf8(head.stdout).unwrap();
        let cacheinfo = format!("160000,{},{path}", head.trim());
        self.git(["update-index", "--add", "--cacheinfo", &cacheinfo]);
    }

    /// Tries to commit the index.
    fn try_commit(&self) -> Output {
        self.run(["commit", "--quiet", "--message", "test"])
    }

    /// Stages the paths and tries to commit them.
    fn commit(&self, paths: &[&str]) -> Output {
        self.stage(paths);
        self.try_commit()
    }
}

impl Drop for ScratchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_accepted(output: &Output) {
    assert!(
        output.status.success(),
        "commit was rejected:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Checks that the commit failed and that the hook named each path.
fn assert_rejected(output: &Output, paths: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "commit was accepted");
    for path in paths {
        assert!(
            stderr.contains(&format!("pre-commit: {path}: ")),
            "hook did not name {path}:\n{stderr}"
        );
    }
}

/// A line in the format of a key file. The test builds it at run time so
/// that this source file does not contain such a line.
fn key_entry_line(hex_digits: usize) -> String {
    format!("header_key = {}\n", "0".repeat(hex_digits))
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
        "dumps/game.nup",
        "captures/frame.rdc",
        "key_retail.bin",
        "data/key_retail.bin",
        "data/unfixed-info.bin",
        "locked-secret.bin",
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

#[test]
fn hook_accepts_source_files_and_test_homebrew() {
    let repo = ScratchRepo::with_hook("hook_accepts");
    repo.write("README.md", "Smac\n");
    // A quoted hash, as in Cargo.lock, is not a key entry. 31 hex digits are
    // fewer than a key has.
    repo.write(
        "notes.toml",
        format!(
            "checksum = \"{}\"\n{}",
            "a".repeat(64),
            key_entry_line(/* hex_digits= */ 31)
        ),
    );
    repo.write("tests/homebrew/hello/exefs/main", "test program\n");
    repo.write("tests/homebrew/hello/romfs/data.txt", "test data\n");
    let output = repo.commit(&[
        "README.md",
        "notes.toml",
        "tests/homebrew/hello/exefs/main",
        "tests/homebrew/hello/romfs/data.txt",
    ]);
    assert_accepted(&output);
}

#[test]
fn hook_rejects_keys_file() {
    let repo = ScratchRepo::with_hook("hook_keys");
    repo.write("prod.keys", "keys\n");
    let output = repo.commit(&["prod.keys"]);
    assert_rejected(&output, &["prod.keys"]);
}

#[test]
fn hook_rejects_amiibo_keys() {
    let repo = ScratchRepo::with_hook("hook_amiibo_keys");
    let paths = [
        "key_retail.bin",
        "data/Key_Retail.bin",
        "unfixed-info.bin",
        "data/locked-secret.bin",
    ];
    for path in paths {
        repo.write(path, "keys\n");
    }
    let output = repo.commit(&paths);
    assert_rejected(&output, &paths);
}

#[test]
fn hook_rejects_game_containers_and_gpu_captures() {
    let repo = ScratchRepo::with_hook("hook_containers");
    // Git quotes a non-ASCII path unless it gets the path with -z.
    let paths = [
        "game.nca",
        "game.nsp",
        "game.nsz",
        "game.xci",
        "game.xcz",
        "game.nup",
        "frame.rdc",
        "DUMP.NSP",
        "d\u{e9}mo.nsp",
    ];
    for path in paths {
        repo.write(path, "data\n");
    }
    let output = repo.commit(&paths);
    assert_rejected(&output, &paths);
}

#[test]
fn hook_rejects_exefs_outside_tests_homebrew() {
    let repo = ScratchRepo::with_hook("hook_exefs");
    let paths = [
        "exefs/main",
        "exefs/d\u{e9}mo",
        "games/demo/exefs/main.npdm",
        "tests/other/ExeFS/main",
        "tests/homebrew-old/exefs/main",
    ];
    for path in paths {
        repo.write(path, "data\n");
    }
    let output = repo.commit(&paths);
    assert_rejected(&output, &paths);
}

#[test]
fn hook_rejects_romfs_outside_tests_homebrew() {
    let repo = ScratchRepo::with_hook("hook_romfs");
    let paths = ["romfs/data.bin", "games/demo/RomFS/data.bin"];
    for path in paths {
        repo.write(path, "data\n");
    }
    let output = repo.commit(&paths);
    assert_rejected(&output, &paths);
}

#[test]
fn hook_rejects_submodule_or_symbolic_link_named_exefs_or_romfs() {
    let repo = ScratchRepo::with_hook("hook_link_names");
    repo.write("README.md", "Smac\n");
    assert_accepted(&repo.commit(&["README.md"]));
    repo.stage_gitlink("games/exefs");
    fs::create_dir_all(repo.dir.join("dumps")).unwrap();
    symlink("../outside/romfs", repo.dir.join("dumps/romfs")).unwrap();
    repo.stage(&["dumps/romfs"]);
    let output = repo.try_commit();
    assert_rejected(&output, &["games/exefs", "dumps/romfs"]);
}

#[test]
fn hook_rejects_submodule_that_gitmodules_ignores() {
    let repo = ScratchRepo::with_hook("hook_ignored_submodule");
    repo.write("README.md", "Smac\n");
    assert_accepted(&repo.commit(&["README.md"]));
    // "ignore = all" hides the submodule from git diff-index by default.
    repo.write(
        ".gitmodules",
        "[submodule \"game\"]\n\
         \tpath = games/exefs/main\n\
         \turl = https://example.invalid/game.git\n\
         \tignore = all\n",
    );
    repo.stage(&[".gitmodules"]);
    repo.stage_gitlink("games/exefs/main");
    let output = repo.try_commit();
    assert_rejected(&output, &["games/exefs/main"]);
}

#[test]
fn hook_accepts_submodule() {
    let repo = ScratchRepo::with_hook("hook_submodule");
    repo.write("README.md", "Smac\n");
    assert_accepted(&repo.commit(&["README.md"]));
    repo.stage_gitlink("vendor/library");
    assert_accepted(&repo.try_commit());
}

#[test]
fn hook_rejects_file_larger_than_5_mib() {
    const LIMIT: usize = 5 * 1024 * 1024;

    let repo = ScratchRepo::with_hook("hook_large");
    repo.write("large.bin", vec![0u8; LIMIT + 1]);
    let output = repo.commit(&["large.bin"]);
    assert_rejected(&output, &["large.bin"]);

    let repo = ScratchRepo::with_hook("hook_at_limit");
    repo.write("at-limit.bin", vec![0u8; LIMIT]);
    let output = repo.commit(&["at-limit.bin"]);
    assert_accepted(&output);
}

#[test]
fn hook_rejects_key_entry_line() {
    let repo = ScratchRepo::with_hook("hook_key_line");
    repo.write(
        "notes.txt",
        format!("first line\n{}", key_entry_line(/* hex_digits= */ 32)),
    );
    let output = repo.commit(&["notes.txt"]);
    assert_rejected(&output, &["notes.txt"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("line 2 "),
        "hook did not give line 2:\n{stderr}"
    );
    assert!(
        !stderr.contains(&"0".repeat(32)),
        "hook printed the key:\n{stderr}"
    );
}

#[test]
fn hook_rejects_key_entry_after_nul_byte() {
    let repo = ScratchRepo::with_hook("hook_key_after_nul");
    let line = key_entry_line(/* hex_digits= */ 32);
    repo.write(
        "backup.bin",
        [b"abc\0".as_slice(), line.as_bytes()].concat(),
    );
    let output = repo.commit(&["backup.bin"]);
    assert_rejected(&output, &["backup.bin"]);
}

#[test]
fn hook_rejects_key_entry_added_to_committed_file() {
    let repo = ScratchRepo::with_hook("hook_key_in_modified_file");
    repo.write("notes.txt", "first line\n");
    assert_accepted(&repo.commit(&["notes.txt"]));
    repo.write(
        "notes.txt",
        format!("first line\n{}", key_entry_line(/* hex_digits= */ 32)),
    );
    let output = repo.commit(&["notes.txt"]);
    assert_rejected(&output, &["notes.txt"]);
}

#[test]
fn hook_checks_index_not_work_tree() {
    let repo = ScratchRepo::with_hook("hook_index");
    repo.write(
        "notes.txt",
        format!("first line\n{}", key_entry_line(/* hex_digits= */ 32)),
    );
    repo.stage(&["notes.txt"]);
    // The commit contains the staged file, not this one.
    repo.write("notes.txt", "first line\nsecond line\n");
    let output = repo.try_commit();
    assert_rejected(&output, &["notes.txt"]);
}

#[test]
fn hook_checks_commits_after_the_first() {
    let repo = ScratchRepo::with_hook("hook_second_commit");
    repo.write("README.md", "Smac\n");
    assert_accepted(&repo.commit(&["README.md"]));
    repo.write("prod.keys", "keys\n");
    let output = repo.commit(&["prod.keys"]);
    assert_rejected(&output, &["prod.keys"]);
}

#[test]
fn hook_rejects_rename_to_blocked_name() {
    let repo = ScratchRepo::with_hook("hook_rename");
    repo.write("notes.txt", "data\n");
    assert_accepted(&repo.commit(&["notes.txt"]));
    repo.git(["mv", "notes.txt", "dump.nsp"]);
    let output = repo.try_commit();
    assert_rejected(&output, &["dump.nsp"]);
}

#[test]
fn hook_accepts_deletion() {
    let repo = ScratchRepo::with_hook("hook_deletion");
    repo.write("README.md", "Smac\n");
    assert_accepted(&repo.commit(&["README.md"]));
    repo.git(["rm", "--quiet", "README.md"]);
    assert_accepted(&repo.try_commit());
}

#[test]
fn hook_accepts_path_that_is_not_utf8() {
    let repo = ScratchRepo::with_hook("hook_not_utf8");
    repo.write("notes.txt", "data\n");
    let blob = repo.git(["hash-object", "-w", "notes.txt"]);
    let blob = String::from_utf8(blob.stdout).unwrap();
    // A Latin-1 file name. APFS cannot store it, so the test puts it only in
    // the index.
    let mut cacheinfo = format!("100644,{},", blob.trim()).into_bytes();
    cacheinfo.extend_from_slice(b"docs/caf\xe9.txt");
    repo.git([
        OsStr::new("update-index"),
        OsStr::new("--add"),
        OsStr::new("--cacheinfo"),
        OsStr::from_bytes(&cacheinfo),
    ]);
    // In a UTF-8 locale, tr fails on this name unless the hook sets LC_ALL=C.
    let output = repo
        .command()
        .args(["commit", "--quiet", "--message", "test"])
        .env("LC_ALL", "en_US.UTF-8")
        .output()
        .expect("run git");
    assert_accepted(&output);
}
