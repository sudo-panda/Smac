// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Loads a program from a path that the user gives: an NRO file, a loose
//! ExeFS folder, or a NUP file (`crate::nup`).
//!
//! An ExeFS folder holds `main.npdm` and the NSO modules `rtld`, `main`,
//! `subsdk0` to `subsdk9` and `sdk`. The loader loads the modules that the
//! folder has in that order (Ryujinx src/Ryujinx.HLE/Loaders/Processes/
//! ProcessConst.cs, ExeFsPrefixes), so the program starts at rtld. The
//! path can be the ExeFS folder, or a folder with the ExeFS folder as
//! `exefs/`.
//!
//! The RomFS of the program is a `romfs` folder next to the ExeFS folder,
//! as in Lichii and Eglantine (src/core/loader/
//! deconstructed_rom_directory.cpp, FindLooseRomFS), or in the ExeFS
//! folder next to `main`.
//!
//! A NUP holds packages, and the loader chooses them as Eglantine does
//! (src/core/loader/nup.cpp): the ExeFS of the update with the highest
//! version if it has one, else the ExeFS of the base program; and the RomFS
//! of the base program with the RomFS of that update over it.
//!
//! Smac loads only decrypted dumps: extracted ones, or NUP packages of
//! them. It does not decrypt anything, so a container file (NCA, NSP, XCI,
//! and their compressed forms NCZ, NSZ and XCZ) gives an error that says
//! so.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::loader::{self, Image};
use crate::npdm::{Npdm, NpdmError};
use crate::nro::{Nro, NroError};
use crate::nso::{Nso, NsoError};
use crate::nup::{self, Node, Nup, NupError, PackageKind};
use crate::romfs::Tree;
use crate::symbols::Modules;

/// The modules of an ExeFS, in their load order.
pub const MODULES: [&str; 13] = [
    "rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "subsdk4", "subsdk5", "subsdk6",
    "subsdk7", "subsdk8", "subsdk9", "sdk",
];

/// A program, ready to start.
#[derive(Clone, Debug)]
pub struct Program {
    pub image: Image,
    /// The modules of the image, for the reports when the program stops.
    pub modules: Modules,
    /// The files of the RomFS, if the program has one.
    pub romfs: Option<Tree>,
    /// The program ID of the NPDM (ACI0), if the program has one: NRO
    /// files have none.
    pub program_id: Option<u64>,
}

/// Why a program cannot be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    Io {
        path: PathBuf,
        error: String,
    },
    /// A container file, which Smac does not load.
    Container {
        path: PathBuf,
        kind: &'static str,
    },
    /// A file that is not an NRO.
    UnknownFile {
        path: PathBuf,
    },
    /// A folder with no ExeFS: no `main`, and no `exefs/main`.
    NoExeFs {
        path: PathBuf,
    },
    Nro {
        path: PathBuf,
        error: NroError,
    },
    Nso {
        path: PathBuf,
        error: NsoError,
    },
    Npdm {
        path: PathBuf,
        error: NpdmError,
    },
    Nup(NupError),
    /// A file of a NUP that the program needs.
    MissingFile {
        path: PathBuf,
    },
    /// The RomFS folder cannot be read.
    RomFs {
        error: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            LoadError::Container { path, kind } => write!(
                f,
                "{} is an {kind} container. Smac does not decrypt anything, and it loads only \
                 extracted dumps: a loose ExeFS folder (main.npdm and the modules rtld, main, \
                 subsdk0 to subsdk9 and sdk) with its romfs folder, or an NRO file",
                path.display()
            ),
            LoadError::UnknownFile { path } => write!(
                f,
                "{} is not an NRO file. Give an NRO file or a loose ExeFS folder",
                path.display()
            ),
            LoadError::NoExeFs { path } => write!(
                f,
                "{} has no ExeFS: no main file, and no exefs folder with a main file",
                path.display()
            ),
            LoadError::Nro { path, error } => write!(f, "{}: {error}", path.display()),
            LoadError::Nso { path, error } => write!(f, "{}: {error}", path.display()),
            LoadError::Npdm { path, error } => write!(f, "{}: {error}", path.display()),
            LoadError::Nup(error) => write!(f, "{error}"),
            LoadError::MissingFile { path } => write!(f, "{} does not exist", path.display()),
            LoadError::RomFs { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// The containers by extension, without regard to case.
const CONTAINER_EXTENSIONS: [(&str, &str); 6] = [
    ("nca", "NCA"),
    ("ncz", "NCZ"),
    ("nsp", "NSP"),
    ("nsz", "NSZ"),
    ("xci", "XCI"),
    ("xcz", "XCZ"),
];

/// A kind of program that Smac loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A loose ExeFS folder, or a folder with an exefs folder.
    ExeFs,
    Nup,
    Nro,
}

/// The kind of the program at `path`, if `load` would load it as one: by
/// the checks of `load`, which read only the start of a file. A program of
/// a kind can still fail to load, for example with a damaged file.
pub fn kind(path: &Path) -> Option<Kind> {
    if fs::metadata(path).ok()?.is_dir() {
        let has_main = |folder: PathBuf| folder.join("main").is_file();
        return (has_main(path.join("exefs")) || has_main(path.to_path_buf()))
            .then_some(Kind::ExeFs);
    }
    let start = read_start(path, 0x14).ok()?;
    if nup::is_nup(&start) {
        return Some(Kind::Nup);
    }
    (start.get(0x10..0x14) == Some(b"NRO0")).then_some(Kind::Nro)
}

/// Loads the program at `path`.
pub fn load(path: &Path) -> Result<Program, LoadError> {
    let metadata = fs::metadata(path).map_err(|error| io_error(path, error))?;
    if metadata.is_dir() {
        return load_exefs(path);
    }
    // The start of the file tells its kind, so a large file that is not an
    // NRO is not read whole.
    let start = read_start(path, 0x1104)?;
    if nup::is_nup(&start) {
        return load_nup(path);
    }
    if let Some(kind) = container_kind(path, &start) {
        return Err(LoadError::Container {
            path: path.to_path_buf(),
            kind,
        });
    }
    if start.get(0x10..0x14) != Some(b"NRO0") {
        return Err(LoadError::UnknownFile {
            path: path.to_path_buf(),
        });
    }
    let bytes = read(path)?;
    let nro = Nro::parse(&bytes).map_err(|error| LoadError::Nro {
        path: path.to_path_buf(),
        error,
    })?;
    Ok(Program {
        image: loader::nro_image(&nro),
        modules: loader::nro_modules(&nro),
        romfs: None,
        program_id: None,
    })
}

/// The kind of container that the file at `path` is, by its extension or
/// by the magic in `start`, its first bytes. The header of an NCA is
/// encrypted, so only its extension
/// tells. An NSP is a partition file system (Ryujinx
/// src/Ryujinx.HLE/FileSystem/ContentManager.cs opens it as one), with
/// "PFS0" at 0 (Switchbrew NCA page, PFS0 section). The card header of an
/// XCI has "HEAD" at 0x100 (Switchbrew XCI page, CardHeader). A dump that
/// keeps the 0x1000-byte CardKeyArea before the card header has it at
/// 0x1100.
fn container_kind(path: &Path, start: &[u8]) -> Option<&'static str> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(&(_, kind)) = CONTAINER_EXTENSIONS
        .iter()
        .find(|(name, _)| extension.as_deref() == Some(*name))
    {
        return Some(kind);
    }
    if start.get(..4) == Some(b"PFS0") {
        return Some("NSP");
    }
    let head = |at: usize| start.get(at..at + 4) == Some(b"HEAD");
    if head(0x100) || head(0x1100) {
        return Some("XCI");
    }
    None
}

/// Loads the ExeFS in the folder `path`, or in its `exefs` folder.
fn load_exefs(path: &Path) -> Result<Program, LoadError> {
    let exefs = [path.join("exefs"), path.to_path_buf()]
        .into_iter()
        .find(|folder| folder.join("main").is_file())
        .ok_or_else(|| LoadError::NoExeFs {
            path: path.to_path_buf(),
        })?;
    let npdm_path = exefs.join("main.npdm");
    let npdm = Npdm::parse(&read(&npdm_path)?).map_err(|error| LoadError::Npdm {
        path: npdm_path,
        error,
    })?;
    let mut modules = Vec::new();
    let mut names = Vec::new();
    for name in MODULES {
        let module_path = exefs.join(name);
        if !module_path.is_file() {
            continue;
        }
        let nso = Nso::parse(&read(&module_path)?).map_err(|error| LoadError::Nso {
            path: module_path,
            error,
        })?;
        modules.push(nso);
        names.push(name);
    }
    let mut romfs_folders = vec![exefs.join("romfs")];
    if let Some(parent) = exefs.parent() {
        romfs_folders.push(parent.join("romfs"));
    }
    let romfs = match romfs_folders.into_iter().find(|folder| folder.is_dir()) {
        Some(folder) => Some(
            Tree::from_folder(&folder).map_err(|error| LoadError::RomFs {
                error: error.to_string(),
            })?,
        ),
        None => None,
    };
    Ok(Program {
        image: loader::exefs_image(&modules, &npdm),
        modules: loader::exefs_modules(&names, &modules),
        romfs,
        program_id: Some(npdm.program_id),
    })
}

/// Loads the program in the NUP at `path`.
fn load_nup(path: &Path) -> Result<Program, LoadError> {
    let nup = Arc::new(Nup::open(path).map_err(LoadError::Nup)?);
    let packages = nup.packages();
    let base = packages
        .iter()
        .find(|package| package.kind == PackageKind::Base);
    // The first update with the highest version (FindBestUpdatePackage in
    // src/core/file_sys/nup_container.cpp of Eglantine).
    let update = packages
        .iter()
        .filter(|package| package.kind == PackageKind::Update)
        .reduce(|best, package| {
            if package.version > best.version {
                package
            } else {
                best
            }
        });
    let exefs = update
        .and_then(|package| package.exefs)
        .or(base.and_then(|package| package.exefs))
        .ok_or_else(|| LoadError::NoExeFs {
            path: path.to_path_buf(),
        })?;
    let exefs_path = path.join(nup.folder_name(exefs));
    let file = |name: &str| match nup.find(exefs, name) {
        Some(Node::File(file)) => Some(file),
        _ => None,
    };
    let npdm_path = exefs_path.join("main.npdm");
    let npdm_file = file("main.npdm").ok_or_else(|| LoadError::MissingFile {
        path: npdm_path.clone(),
    })?;
    let npdm_bytes = nup.read(npdm_file).map_err(LoadError::Nup)?;
    let npdm = Npdm::parse(&npdm_bytes).map_err(|error| LoadError::Npdm {
        path: npdm_path,
        error,
    })?;
    let mut modules = Vec::new();
    let mut names = Vec::new();
    for name in MODULES {
        let Some(module) = file(name) else {
            continue;
        };
        let bytes = nup.read(module).map_err(LoadError::Nup)?;
        let nso = Nso::parse(&bytes).map_err(|error| LoadError::Nso {
            path: exefs_path.join(name),
            error,
        })?;
        modules.push(nso);
        names.push(name);
    }
    if file("main").is_none() {
        return Err(LoadError::MissingFile {
            path: exefs_path.join("main"),
        });
    }
    let romfs_of = |package: Option<&nup::Package>| {
        package
            .and_then(|package| package.romfs)
            .map(|folder| Tree::from_nup(&nup, folder))
    };
    let romfs = match (romfs_of(base), romfs_of(update)) {
        (Some(mut base), Some(update)) => {
            base.overlay(update);
            Some(base)
        }
        (base, update) => base.or(update),
    };
    Ok(Program {
        image: loader::exefs_image(&modules, &npdm),
        modules: loader::exefs_modules(&names, &modules),
        romfs,
        program_id: Some(npdm.program_id),
    })
}

fn read(path: &Path) -> Result<Vec<u8>, LoadError> {
    fs::read(path).map_err(|error| io_error(path, error))
}

/// The first `len` bytes of the file at `path`, or all its bytes if it is
/// shorter.
fn read_start(path: &Path, len: u64) -> Result<Vec<u8>, LoadError> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|error| io_error(path, error))?;
    let mut bytes = Vec::new();
    file.take(len)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(path, error))?;
    Ok(bytes)
}

fn io_error(path: &Path, error: std::io::Error) -> LoadError {
    LoadError::Io {
        path: path.to_path_buf(),
        error: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::layout::CODE_START;
    use crate::nup::writer::{BASE, TestFile, TestPackage, UPDATE};
    use crate::romfs::tests::files as romfs_files;
    use crate::{npdm, nro, nso};

    /// A new empty folder for a test, in the temporary folder of the host.
    /// The test removes it at its end.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Folder {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "smac-program-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Folder(path)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A test NSO whose text starts with `byte`.
    fn module(byte: u8) -> Vec<u8> {
        nso::tests::Layout {
            text: (0, vec![byte; 0x1000]),
            ..nso::tests::Layout::default()
        }
        .bytes()
    }

    fn npdm() -> Vec<u8> {
        npdm::tests::Settings::default().bytes()
    }

    /// The first byte of each text mapping of `image`, in address order.
    fn text_bytes(image: &Image) -> Vec<u8> {
        image
            .mappings
            .iter()
            .filter(|mapping| mapping.access == crate::mmu::Access::UserReadExecute)
            .map(|mapping| mapping.bytes[0])
            .collect()
    }

    #[test]
    fn exefs_modules_load_in_their_order() {
        let folder = Folder::new();
        folder.write("main.npdm", &npdm());
        // Written in another order than the load order.
        for (name, byte) in [
            ("sdk", b'k'),
            ("subsdk1", b'1'),
            ("main", b'm'),
            ("rtld", b'r'),
        ] {
            folder.write(name, &module(byte));
        }
        folder.write("subsdk10", &module(b'x'));
        let program = load(&folder.0).unwrap();
        assert_eq!(text_bytes(&program.image), b"rm1k");
        assert_eq!(program.image.entry.pc, CODE_START);
        let program_id = npdm::tests::Settings::default().program_id;
        assert_eq!(program.program_id, Some(program_id));
    }

    #[test]
    fn the_exefs_can_be_in_an_exefs_folder() {
        let folder = Folder::new();
        folder.write("exefs/main.npdm", &npdm());
        folder.write("exefs/rtld", &module(b'r'));
        folder.write("exefs/main", &module(b'm'));
        let program = load(&folder.0).unwrap();
        assert_eq!(text_bytes(&program.image), b"rm");
        assert!(program.romfs.is_none());
    }

    #[test]
    fn the_romfs_is_next_to_the_exefs_or_in_it() {
        let folder = Folder::new();
        folder.write("exefs/main.npdm", &npdm());
        folder.write("exefs/main", &module(b'm'));
        folder.write("romfs/file", b"next to the ExeFS");
        let files = |path: &Path| romfs_files(&load(path).unwrap().romfs.unwrap());
        let next_to = BTreeMap::from([("file".to_string(), b"next to the ExeFS".to_vec())]);
        assert_eq!(files(&folder.0), next_to);
        assert_eq!(files(&folder.0.join("exefs")), next_to);
        folder.write("exefs/romfs/file", b"in the ExeFS");
        let inner = BTreeMap::from([("file".to_string(), b"in the ExeFS".to_vec())]);
        assert_eq!(files(&folder.0.join("exefs")), inner);
    }

    /// A NUP package with an ExeFS of `rtld` and `main` with text bytes
    /// `rtld` and `main`, and with `romfs` files.
    fn package(
        kind: u8,
        version: u32,
        exefs: Option<(u8, u8)>,
        romfs: &[(&str, &str)],
    ) -> TestPackage {
        let mut files = Vec::new();
        if let Some((rtld, main)) = exefs {
            files.push(TestFile::new("exefs/main.npdm", &npdm(), false));
            files.push(TestFile::new("exefs/rtld", &module(rtld), false));
            // The main module in zstd, as dumps can store it.
            files.push(TestFile::new("exefs/main", &module(main), true));
        }
        for (path, text) in romfs {
            files.push(TestFile::new(
                &format!("romfs/{path}"),
                text.as_bytes(),
                false,
            ));
        }
        TestPackage {
            kind,
            version,
            files,
        }
    }

    fn text(files: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(path, bytes)| (path.to_string(), bytes.as_bytes().to_vec()))
            .collect()
    }

    fn load_nup(folder: &Folder, packages: &[TestPackage]) -> Result<Program, LoadError> {
        let path = folder.write("game.nup", &nup::tests::nup(packages));
        load(&path)
    }

    /// The ExeFS of the update with the highest version, and the RomFS of
    /// the base program with the RomFS of that update over it.
    #[test]
    fn a_nup_runs_its_update_over_its_base() {
        let folder = Folder::new();
        let base = package(
            BASE,
            0,
            Some((b'r', b'm')),
            &[("a", "base a"), ("b", "base b")],
        );
        let old = package(UPDATE, 0x10000, Some((b'o', b'o')), &[("a", "old a")]);
        let new = package(
            UPDATE,
            0x20000,
            Some((b'R', b'M')),
            &[("b", "new b"), ("c", "new c")],
        );
        let program = load_nup(&folder, &[base, new, old]).unwrap();
        assert_eq!(text_bytes(&program.image), b"RM");
        let program_id = npdm::tests::Settings::default().program_id;
        assert_eq!(program.program_id, Some(program_id));
        assert_eq!(
            romfs_files(&program.romfs.unwrap()),
            text(&[("a", "base a"), ("b", "new b"), ("c", "new c")])
        );
    }

    /// An update without an ExeFS keeps the ExeFS of the base program, and
    /// a standalone update with an ExeFS needs no base.
    #[test]
    fn a_nup_takes_the_exefs_that_it_has() {
        let folder = Folder::new();
        let base = package(BASE, 0, Some((b'r', b'm')), &[]);
        let update = package(UPDATE, 0x10000, None, &[("a", "update a")]);
        let program = load_nup(&folder, &[base, update]).unwrap();
        assert_eq!(text_bytes(&program.image), b"rm");
        assert_eq!(
            romfs_files(&program.romfs.unwrap()),
            text(&[("a", "update a")])
        );

        let standalone = package(UPDATE, 0x10000, Some((b'R', b'M')), &[]);
        let program = load_nup(&folder, &[standalone]).unwrap();
        assert_eq!(text_bytes(&program.image), b"RM");
        assert!(program.romfs.is_none());
    }

    #[test]
    fn a_nup_needs_an_exefs_with_main_and_an_npdm() {
        let folder = Folder::new();
        let path = folder.0.join("game.nup");
        let romfs_only = package(BASE, 0, None, &[("a", "a")]);
        assert_eq!(
            load_nup(&folder, &[romfs_only]).unwrap_err(),
            LoadError::NoExeFs { path: path.clone() }
        );
        let mut no_npdm = package(BASE, 0, Some((b'r', b'm')), &[]);
        no_npdm.files.remove(0);
        assert_eq!(
            load_nup(&folder, &[no_npdm]).unwrap_err(),
            LoadError::MissingFile {
                path: path.join("exefs/main.npdm")
            }
        );
        let mut no_main = package(BASE, 0, Some((b'r', b'm')), &[]);
        no_main.files.remove(2);
        assert_eq!(
            load_nup(&folder, &[no_main]).unwrap_err(),
            LoadError::MissingFile {
                path: path.join("exefs/main")
            }
        );
        let mut bad_rtld = package(BASE, 0, Some((b'r', b'm')), &[]);
        bad_rtld.files[1].bytes = b"NSO1".to_vec();
        let error = load_nup(&folder, &[bad_rtld]).unwrap_err();
        assert!(
            matches!(&error, LoadError::Nso { path: rtld, .. } if *rtld == path.join("exefs/rtld")),
            "{error:?}"
        );
    }

    #[test]
    fn a_folder_needs_an_exefs_with_an_npdm() {
        let folder = Folder::new();
        folder.write("rtld", &module(b'r'));
        assert_eq!(
            load(&folder.0).unwrap_err(),
            LoadError::NoExeFs {
                path: folder.0.clone()
            }
        );
        let main = folder.write("main", &module(b'm'));
        let error = load(&folder.0).unwrap_err();
        assert!(
            matches!(&error, LoadError::Io { path, .. } if *path == folder.0.join("main.npdm")),
            "{error:?}"
        );
        folder.write("main.npdm", &[0; 4]);
        assert_eq!(
            load(&folder.0).unwrap_err(),
            LoadError::Npdm {
                path: folder.0.join("main.npdm"),
                error: NpdmError::TooShort { len: 4 },
            }
        );
        folder.write("main.npdm", &npdm());
        fs::write(&main, b"NSO1").unwrap();
        assert_eq!(
            load(&folder.0).unwrap_err(),
            LoadError::Nso {
                path: main,
                error: NsoError::TooShort { len: 4 },
            }
        );
    }

    #[test]
    fn kinds_follow_the_checks_of_load() {
        let folder = Folder::new();
        folder.write("game/exefs/main", &module(b'm'));
        folder.write("loose/main", &module(b'm'));
        folder.write("empty/readme", b"no program");
        let nro = folder.write("a.nro", &nro::tests::nro(0x1000, 0x1000, 0x1000, 0));
        let other = folder.write("a.nsp", &[0; 0x20]);
        assert_eq!(kind(&folder.0.join("game")), Some(Kind::ExeFs));
        assert_eq!(kind(&folder.0.join("loose")), Some(Kind::ExeFs));
        assert_eq!(kind(&folder.0.join("empty")), None);
        assert_eq!(kind(&nro), Some(Kind::Nro));
        assert_eq!(kind(&other), None);
        assert_eq!(kind(&folder.0.join("missing")), None);
    }

    #[test]
    fn an_nro_file_loads() {
        let folder = Folder::new();
        let bytes = nro::tests::nro(0x1000, 0x1000, 0x1000, 0);
        let path = folder.write("hello.nro", &bytes);
        let program = load(&path).unwrap();
        let image = loader::nro_image(&Nro::parse(&bytes).unwrap());
        assert_eq!(program.image.settings, image.settings);
        assert_eq!(program.program_id, None);
        // The loader page follows the BSS.
        assert_eq!(program.image.entry.x30, CODE_START + 0x3000);
    }

    #[test]
    fn a_container_gives_an_error_that_says_smac_loads_only_extracted_dumps() {
        let folder = Folder::new();
        let nca = folder.write("program.NCA", &[0; 0x400]);
        let error = load(&nca).unwrap_err();
        assert_eq!(
            error,
            LoadError::Container {
                path: nca.clone(),
                kind: "NCA"
            }
        );
        assert_eq!(
            error.to_string(),
            format!(
                "{} is an NCA container. Smac does not decrypt anything, and it loads only \
                 extracted dumps: a loose ExeFS folder (main.npdm and the modules rtld, main, \
                 subsdk0 to subsdk9 and sdk) with its romfs folder, or an NRO file",
                nca.display()
            )
        );
        for (name, kind) in [
            ("a.nsz", "NSZ"),
            ("b.xci", "XCI"),
            ("c.Xcz", "XCZ"),
            ("d.ncz", "NCZ"),
        ] {
            let path = folder.write(name, &[0; 4]);
            assert_eq!(
                load(&path).unwrap_err(),
                LoadError::Container { path, kind }
            );
        }
        // An NSP and an XCI with another extension.
        let mut nsp = vec![0; 0x200];
        nsp[..4].copy_from_slice(b"PFS0");
        let path = folder.write("e.bin", &nsp);
        assert_eq!(
            load(&path).unwrap_err(),
            LoadError::Container { path, kind: "NSP" }
        );
        for (name, at) in [("f.bin", 0x100), ("g.bin", 0x1100)] {
            let mut xci = vec![0; 0x1200];
            xci[at..at + 4].copy_from_slice(b"HEAD");
            let path = folder.write(name, &xci);
            assert_eq!(
                load(&path).unwrap_err(),
                LoadError::Container { path, kind: "XCI" }
            );
        }
    }

    /// Smac reads only the start of a file that is not an NRO. A read of
    /// all of this sparse 1 PiB file fails at once, because its buffer is
    /// larger than the address space of a process, so the test uses no
    /// memory either way. APFS, the file system of macOS, allows sparse
    /// files of this size.
    #[test]
    fn a_large_file_is_not_read_whole() {
        let folder = Folder::new();
        let path = folder.0.join("large.bin");
        fs::File::create(&path).unwrap().set_len(1 << 50).unwrap();
        assert_eq!(load(&path).unwrap_err(), LoadError::UnknownFile { path });
    }

    #[test]
    fn other_files_and_missing_paths_give_errors() {
        let folder = Folder::new();
        let path = folder.write("short", b"NRO0");
        assert_eq!(load(&path).unwrap_err(), LoadError::UnknownFile { path });
        let missing = folder.0.join("missing");
        let error = load(&missing).unwrap_err();
        assert!(
            matches!(&error, LoadError::Io { path, .. } if *path == missing),
            "{error:?}"
        );
    }
}
