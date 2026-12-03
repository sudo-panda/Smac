// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Save data: the file systems that fsp-srv OpenSaveDataFileSystem gives
//! (nn::fssrv::sf::IFileSystem), with their files (IFile) and directories
//! (IDirectory). The command IDs and the layouts of the input come from the
//! client side in libnx (nx/source/services/fs.c, nx/include/switch/
//! services/fs.h).
//!
//! A folder of the host holds each save, in the folder `save` of the data
//! folder (smac::data_dir):
//!
//! ```text
//! save/<application ID>/account/<user ID>/   save data of a user
//! save/<application ID>/device/              device save data
//! save/<application ID>/bcat/                BCAT save data
//! save/<application ID>/cache/<index>/       cache storage
//! save/<application ID>/temporary/           temporary storage
//! ```
//!
//! The application ID is 16 hexadecimal digits. The user ID is 32
//! hexadecimal digits, as in `account.toml` (smac::account): the first u64
//! of the Uid, then the second. The index is a decimal number.
//!
//! An open creates a missing save of the program itself, of the types
//! Account, Device, Cache and Temporary. Eden does the same
//! (src/core/file_sys/savedata_factory.cpp,
//! ShouldSaveDataBeAutomaticallyCreated), but for Account and Device saves
//! only with the application ID 0; Smac also takes the program ID of the
//! program. A missing save of another program, and missing BCAT save
//! data, give TargetNotFound, as in Eden
//! (src/core/hle/service/filesystem/save_data_controller.cpp,
//! OpenSaveData).
//!
//! The commands change the host files at once. There is no journal:
//! Commit has no effect, as in Eden (fs_i_filesystem.cpp, Commit).
//!
//! A guest path stays in the folder of its save: Smac normalizes it itself
//! (`parse_path`), and a symbolic link in the folder of a save stops the
//! run with an error. The file system of the host (APFS) ignores case by
//! default, so two names that differ only in case name one entry.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fsp::RESULT_INVALID_SIZE;
use crate::hv::Error;
use crate::ipc::{Buffer, Reply, Request};
use crate::service::{Command, Context, Service};

/// The size of the SaveDataAttribute (libnx FsSaveDataAttribute).
pub const ATTRIBUTE_SIZE: usize = 0x40;

/// The size of an fsp path with its NUL (libnx fs.h, FS_MAX_PATH).
const PATH_SIZE: usize = 0x301;

/// The size of a directory entry (libnx FsDirectoryEntry), the offsets of
/// its type and its file size, and the most bytes of its name.
const ENTRY_SIZE: usize = 0x310;
const ENTRY_TYPE: usize = 0x304;
const ENTRY_FILE_SIZE: usize = 0x308;
const ENTRY_NAME_MAX: usize = 0x300;

/// SaveDataSpaceId values (libnx FsSaveDataSpaceId).
const SPACE_USER: u8 = 1;
const SPACE_TEMPORARY: u8 = 3;

/// SaveDataType values (libnx FsSaveDataType).
const TYPE_ACCOUNT: u8 = 1;
const TYPE_BCAT: u8 = 2;
const TYPE_DEVICE: u8 = 3;
const TYPE_TEMPORARY: u8 = 4;
const TYPE_CACHE: u8 = 5;

/// The OpenMode bits of OpenFile (libnx FsOpenMode).
const OPEN_READ: u32 = 1 << 0;
const OPEN_WRITE: u32 = 1 << 1;
const OPEN_APPEND: u32 = 1 << 2;

/// The OpenDirectoryMode bits of OpenDirectory (libnx FsDirOpenMode).
const DIRECTORY_DIRECTORIES: u32 = 1 << 0;
const DIRECTORY_FILES: u32 = 1 << 1;
const DIRECTORY_NO_FILE_SIZE: u32 = 1 << 31;

/// The total space and the free space of a save: the user NAND of Eden
/// (src/core/file_sys/bis_factory.cpp, NAND_USER_SIZE; its free space is
/// 1 MiB less).
const TOTAL_SPACE: u64 = 0x6_8000_0000;
const FREE_SPACE: u64 = TOTAL_SPACE - 0x10_0000;

/// The most bytes that a read or a write of a file copies at a time.
const CHUNK_SIZE: u64 = 0x10_0000;

/// File system Result codes (module 2), with the names of Eden
/// (src/core/file_sys/errors.h): PathNotFound (1), PathAlreadyExists (2),
/// TargetNotFound (1002) and OutOfRange (3005).
pub const RESULT_PATH_NOT_FOUND: u32 = 1 << 9 | 2;
pub const RESULT_PATH_ALREADY_EXISTS: u32 = 2 << 9 | 2;
pub const RESULT_TARGET_NOT_FOUND: u32 = 1002 << 9 | 2;
pub const RESULT_OUT_OF_RANGE: u32 = 3005 << 9 | 2;

/// The path Result codes of Eden (errors.h), which its path normalizer
/// gives (src/core/file_sys/fs_path_utility.h): TooLongPath (6003),
/// InvalidCharacter (6004), InvalidPathFormat (6005) and
/// DirectoryUnobtainable (6006).
pub const RESULT_TOO_LONG_PATH: u32 = 6003 << 9 | 2;
pub const RESULT_INVALID_CHARACTER: u32 = 6004 << 9 | 2;
pub const RESULT_INVALID_PATH_FORMAT: u32 = 6005 << 9 | 2;
pub const RESULT_DIRECTORY_UNOBTAINABLE: u32 = 6006 << 9 | 2;

/// The open mode Result codes of Eden (errors.h): InvalidOpenMode (6072),
/// for a bad mode of OpenFile and OpenDirectory
/// (src/core/file_sys/fsa/fs_i_filesystem.h), and the Result codes of the
/// checks of a read, a write and a resize (fsa/fs_i_file.h, DryRead,
/// DryWrite and DrySetSize): FileExtensionWithoutOpenModeAllowAppend
/// (6201), ReadNotPermitted (6202) and WriteNotPermitted (6203).
pub const RESULT_INVALID_OPEN_MODE: u32 = 6072 << 9 | 2;
pub const RESULT_FILE_EXTENSION_WITHOUT_OPEN_MODE_ALLOW_APPEND: u32 = 6201 << 9 | 2;
pub const RESULT_READ_NOT_PERMITTED: u32 = 6202 << 9 | 2;
pub const RESULT_WRITE_NOT_PERMITTED: u32 = 6203 << 9 | 2;

/// Result codes that Eden does not name, with the names of LibHac in
/// Ryujinx (src/Ryujinx.Horizon.Common/ResultNames.cs): DirectoryNotEmpty
/// (8), for DeleteDirectory of a directory with entries;
/// DirectoryUndeletable (6031), for a delete of the root directory; and
/// DirectoryUnrenamable (6032), for a rename of a directory into itself.
pub const RESULT_DIRECTORY_NOT_EMPTY: u32 = 8 << 9 | 2;
pub const RESULT_DIRECTORY_UNDELETABLE: u32 = 6031 << 9 | 2;
pub const RESULT_DIRECTORY_UNRENAMABLE: u32 = 6032 << 9 | 2;

/// A SaveDataAttribute (libnx FsSaveDataAttribute; Eden
/// src/core/file_sys/fs_save_data_types.h). Its last 0x1c bytes are
/// padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attribute {
    /// The program of the save, or 0 for the program itself.
    pub application_id: u64,
    /// The user of the save (AccountUid), or 0 for a save without a user.
    pub uid: [u8; 16],
    pub system_save_data_id: u64,
    /// The SaveDataType.
    pub save_data_type: u8,
    /// The SaveDataRank: 0 is Primary.
    pub rank: u8,
    /// The index of cache storage.
    pub index: u16,
}

impl Attribute {
    /// The attribute in the raw bytes `bytes`.
    pub fn parse(bytes: &[u8; ATTRIBUTE_SIZE]) -> Attribute {
        let u64_at = |offset: usize| {
            let mut value = [0; 8];
            value.copy_from_slice(&bytes[offset..offset + 8]);
            u64::from_le_bytes(value)
        };
        let mut uid = [0; 16];
        uid.copy_from_slice(&bytes[0x8..0x18]);
        Attribute {
            application_id: u64_at(0),
            uid,
            system_save_data_id: u64_at(0x18),
            save_data_type: bytes[0x20],
            rank: bytes[0x21],
            index: u16::from_le_bytes([bytes[0x22], bytes[0x23]]),
        }
    }
}

impl fmt::Display for Attribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "application ID {:016x}, user ID {}, system save data ID {:016x}, type {}, \
             rank {}, index {}",
            self.application_id,
            user_id_text(&self.uid),
            self.system_save_data_id,
            self.save_data_type,
            self.rank,
            self.index
        )
    }
}

/// The user ID `uid` as 32 hexadecimal digits, as `account.toml` has it:
/// the first u64, then the second, each with its most significant digit
/// first.
fn user_id_text(uid: &[u8; 16]) -> String {
    let halves = uid.as_chunks::<8>().0;
    format!(
        "{:016x}{:016x}",
        u64::from_le_bytes(halves[0]),
        u64::from_le_bytes(halves[1])
    )
}

/// The saves of a run: the folder `save` of the data folder, and the
/// program ID of the program.
pub struct Saves {
    /// The folder of the saves, or why Smac has no data folder.
    folder: Result<PathBuf, String>,
    program_id: Option<u64>,
}

impl Saves {
    /// The saves in the folder `save` of the data folder `data_dir`, for
    /// the program with the program ID `program_id`. An error of the data
    /// folder stops the run only when the program opens save data.
    pub fn new(data_dir: Result<PathBuf, String>, program_id: Option<u64>) -> Saves {
        Saves {
            folder: data_dir.map(|folder| folder.join("save")),
            program_id,
        }
    }

    /// Opens the save `attribute` in the save data space `space`, for
    /// OpenSaveDataFileSystem, or gives the Result code TargetNotFound for
    /// a missing save that Smac does not create. An attribute that Smac
    /// does not support is an error that names it.
    pub fn open(&self, space: u8, attribute: &Attribute) -> Result<Result<FileSystem, u32>, Error> {
        let unsupported = |why: String| {
            Error::Unsupported(format!(
                "OpenSaveDataFileSystem in save data space {space} with {attribute}: {why}"
            ))
        };
        let (name, expected_space) = match attribute.save_data_type {
            TYPE_ACCOUNT => ("account", SPACE_USER),
            TYPE_BCAT => ("bcat", SPACE_USER),
            TYPE_DEVICE => ("device", SPACE_USER),
            TYPE_TEMPORARY => ("temporary", SPACE_TEMPORARY),
            TYPE_CACHE => ("cache", SPACE_USER),
            _ => return Err(unsupported("Smac has no save data of this type".into())),
        };
        if space != expected_space {
            return Err(unsupported(format!(
                "Smac keeps this type of save data only in save data space {expected_space}"
            )));
        }
        if attribute.rank != 0 {
            return Err(unsupported(
                "Smac has only primary save data (rank 0)".into(),
            ));
        }
        if attribute.system_save_data_id != 0 {
            return Err(unsupported(
                "the save data of an application has no system save data ID".into(),
            ));
        }
        if attribute.save_data_type != TYPE_ACCOUNT && attribute.uid != [0; 16] {
            return Err(unsupported("only Account save data has a user".into()));
        }
        if attribute.save_data_type != TYPE_CACHE && attribute.index != 0 {
            return Err(unsupported("only cache storage has an index".into()));
        }
        let application_id = match attribute.application_id {
            0 => self.program_id.ok_or_else(|| {
                unsupported(
                    "application ID 0 names the program itself, and the program has no \
                     program ID (no NPDM)"
                        .into(),
                )
            })?,
            id => id,
        };
        let folder = self
            .folder
            .as_ref()
            .map_err(|error| unsupported(format!("no data folder: {error}")))?;
        let mut path = folder.join(format!("{application_id:016x}")).join(name);
        match attribute.save_data_type {
            TYPE_ACCOUNT => path.push(user_id_text(&attribute.uid)),
            TYPE_CACHE => path.push(attribute.index.to_string()),
            _ => {}
        }
        let create =
            self.program_id == Some(application_id) && attribute.save_data_type != TYPE_BCAT;
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::Unsupported(format!(
                    "{} is not a folder, so it cannot hold a save",
                    path.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound && create => {
                fs::create_dir_all(&path)
                    .map_err(|error| host_error("create the folder", &path, error))?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Err(RESULT_TARGET_NOT_FOUND));
            }
            Err(error) => return Err(host_error("read", &path, error)),
        }
        Ok(Ok(FileSystem { root: path }))
    }
}

/// The components of the fsp path in `bytes`, the bytes of a path buffer,
/// or the Result code for a bad path. The rules are those of the path
/// normalizer of Eden (src/core/file_sys/fs_path_utility.h): the path ends
/// at its NUL (TooLongPath without one), is UTF-8 (InvalidPathFormat
/// otherwise) and starts with '/' (InvalidPathFormat otherwise), and has
/// none of the characters `:*?<>|\` (InvalidCharacter). Empty components
/// and "." are skipped. ".." removes the component before it, and gives
/// DirectoryUnobtainable at the root. So no component is empty, ".", ".."
/// or has a '/', and the components stay in the folder of the save.
pub fn parse_path(bytes: &[u8]) -> Result<Vec<String>, u32> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(RESULT_TOO_LONG_PATH)?;
    let text = std::str::from_utf8(&bytes[..end]).map_err(|_| RESULT_INVALID_PATH_FORMAT)?;
    let rest = text.strip_prefix('/').ok_or(RESULT_INVALID_PATH_FORMAT)?;
    if rest.chars().any(|character| ":*?<>|\\".contains(character)) {
        return Err(RESULT_INVALID_CHARACTER);
    }
    let mut components = Vec::new();
    for name in rest.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                components.pop().ok_or(RESULT_DIRECTORY_UNOBTAINABLE)?;
            }
            name => components.push(name.to_string()),
        }
    }
    Ok(components)
}

/// Why an operation fails: a Result code for the program, or an error that
/// stops the run.
enum Failure {
    Result(u32),
    Host(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure::Host(error)
    }
}

/// A failure with the Result code `result`.
fn fail<T>(result: u32) -> Result<T, Failure> {
    Err(Failure::Result(result))
}

/// The reply of `operation`: a reply with its Result code if it fails with
/// one.
fn finish(operation: impl FnOnce() -> Result<Reply, Failure>) -> Result<Reply, Error> {
    match operation() {
        Ok(reply) => Ok(reply),
        Err(Failure::Result(result)) => Ok(Reply::with_result(result)),
        Err(Failure::Host(error)) => Err(error),
    }
}

/// A reply with `data` as its output.
fn output(data: &[u8]) -> Reply {
    Reply {
        data: data.to_vec(),
        ..Reply::default()
    }
}

/// An error of the host file system at `path`, which stops the run.
fn host_error(action: &str, path: &Path, error: io::Error) -> Error {
    Error::Unsupported(format!(
        "save data: cannot {action} {}: {error}",
        path.display()
    ))
}

/// The `N` bytes at `offset` in the input of `request`, a request of the
/// command `call`.
fn input<const N: usize>(request: &Request, offset: usize, call: &str) -> Result<[u8; N], Error> {
    request.bytes::<N>(offset).ok_or_else(|| {
        Error::Unsupported(format!("{call} with {} bytes of input", request.data.len()))
    })
}

/// The kind of an entry of a save, with its DirectoryEntryType value
/// (libnx FsDirEntryType).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Directory = 0,
    File = 1,
}

/// The kind of the entry at the host path `path`, or `None` if it does not
/// exist. A symbolic link or another kind of entry is an error.
fn kind_of(path: &Path) -> Result<Option<Kind>, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(Kind::File)),
        Ok(metadata) if metadata.is_dir() => Ok(Some(Kind::Directory)),
        Ok(_) => Err(Error::Unsupported(format!(
            "{} is a symbolic link or another special entry: save data has only files and \
             folders",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(host_error("read", path, error)),
    }
}

/// A guest path in the folder of a save.
struct Located {
    /// The components of the normalized path.
    components: Vec<String>,
    /// The path of the host.
    host: PathBuf,
    /// What the path names, if it exists.
    kind: Option<Kind>,
    /// True if the directory of the path exists; true for the root.
    in_directory: bool,
}

/// An IFileSystem of save data: the folder `root` of the host.
pub struct FileSystem {
    root: PathBuf,
}

impl FileSystem {
    /// The path in pointer buffer `index` of `request` (libnx sends each
    /// path as a pointer buffer of FS_MAX_PATH bytes).
    fn path(
        &self,
        context: &mut dyn Context,
        request: &Request,
        index: usize,
    ) -> Result<Located, Failure> {
        let buffer = request.pointers.get(index).ok_or_else(|| {
            Error::Unsupported(format!(
                "IFileSystem command {} without path {index} in a pointer buffer",
                request.command
            ))
        })?;
        let mut bytes = vec![0; buffer.size.min(PATH_SIZE as u64) as usize];
        context.read(buffer.address, &mut bytes)?;
        let components = parse_path(&bytes).map_err(Failure::Result)?;
        Ok(self.locate(components)?)
    }

    /// The host path of `components`, and what it names. Each component is
    /// a file or a folder of the host; a symbolic link is an error.
    fn locate(&self, components: Vec<String>) -> Result<Located, Error> {
        let mut host = self.root.clone();
        let mut kind = Some(Kind::Directory);
        let mut in_directory = true;
        for name in &components {
            in_directory = kind == Some(Kind::Directory);
            host.push(name);
            kind = match in_directory {
                true => kind_of(&host)?,
                false => None,
            };
        }
        Ok(Located {
            components,
            host,
            kind,
            in_directory,
        })
    }

    /// CreateFile (0): takes a u32 CreateOption, 4 bytes of padding and an
    /// i64 size (Ryujinx IFileSystem.cs). A negative size is OutOfRange
    /// (Eden fsa/fs_i_filesystem.h). The BigFile option makes no
    /// difference: a host file can be large.
    fn create_file(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let size = i64::from_le_bytes(input(request, 8, "IFileSystem CreateFile")?);
            let path = self.path(context, request, 0)?;
            if size < 0 {
                return fail(RESULT_OUT_OF_RANGE);
            }
            if path.kind.is_some() {
                return fail(RESULT_PATH_ALREADY_EXISTS);
            }
            if !path.in_directory {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path.host)
                .map_err(|error| host_error("create", &path.host, error))?;
            file.set_len(size as u64)
                .map_err(|error| host_error("set the size of", &path.host, error))?;
            Ok(Reply::default())
        })
    }

    /// DeleteFile (1).
    fn delete_file(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.path(context, request, 0)?;
            if path.kind != Some(Kind::File) {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            fs::remove_file(&path.host).map_err(|error| host_error("delete", &path.host, error))?;
            Ok(Reply::default())
        })
    }

    /// CreateDirectory (2). It does not create the directories above the
    /// path: Eden notes that the console gives PathNotFound without them
    /// (filesystem.cpp, CreateDirectory).
    fn create_directory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.path(context, request, 0)?;
            if path.kind.is_some() {
                return fail(RESULT_PATH_ALREADY_EXISTS);
            }
            if !path.in_directory {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            fs::create_dir(&path.host).map_err(|error| host_error("create", &path.host, error))?;
            Ok(Reply::default())
        })
    }

    /// The directory of the path in pointer buffer 0 of `request`, for a
    /// delete: not the root.
    fn deletable_directory(
        &self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Located, Failure> {
        let path = self.path(context, request, 0)?;
        if path.components.is_empty() {
            return fail(RESULT_DIRECTORY_UNDELETABLE);
        }
        if path.kind != Some(Kind::Directory) {
            return fail(RESULT_PATH_NOT_FOUND);
        }
        Ok(path)
    }

    /// DeleteDirectory (3): deletes an empty directory.
    fn delete_directory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.deletable_directory(context, request)?;
            match fs::remove_dir(&path.host) {
                Ok(()) => Ok(Reply::default()),
                Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => {
                    fail(RESULT_DIRECTORY_NOT_EMPTY)
                }
                Err(error) => Err(host_error("delete", &path.host, error).into()),
            }
        })
    }

    /// DeleteDirectoryRecursively (4): deletes a directory and its
    /// entries.
    fn delete_directory_recursively(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.deletable_directory(context, request)?;
            fs::remove_dir_all(&path.host)
                .map_err(|error| host_error("delete", &path.host, error))?;
            Ok(Reply::default())
        })
    }

    /// The two paths of a rename, in pointer buffers 0 and 1, if the old
    /// path is a `kind` and the new path can be made.
    fn rename_paths(
        &self,
        context: &mut dyn Context,
        request: &Request,
        kind: Kind,
    ) -> Result<(Located, Located), Failure> {
        let old = self.path(context, request, 0)?;
        let new = self.path(context, request, 1)?;
        if old.kind != Some(kind) {
            return fail(RESULT_PATH_NOT_FOUND);
        }
        if new.kind.is_some() {
            return fail(RESULT_PATH_ALREADY_EXISTS);
        }
        if !new.in_directory {
            return fail(RESULT_PATH_NOT_FOUND);
        }
        Ok((old, new))
    }

    /// RenameFile (5): takes the old path and the new path.
    fn rename_file(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let (old, new) = self.rename_paths(context, request, Kind::File)?;
            fs::rename(&old.host, &new.host)
                .map_err(|error| host_error("rename", &old.host, error))?;
            Ok(Reply::default())
        })
    }

    /// RenameDirectory (6): takes the old path and the new path. A
    /// directory cannot move into itself; the host gives InvalidInput for
    /// a path that differs only in case.
    fn rename_directory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let (old, new) = self.rename_paths(context, request, Kind::Directory)?;
            if new.components.starts_with(&old.components) {
                return fail(RESULT_DIRECTORY_UNRENAMABLE);
            }
            match fs::rename(&old.host, &new.host) {
                Ok(()) => Ok(Reply::default()),
                Err(error) if error.kind() == ErrorKind::InvalidInput => {
                    fail(RESULT_DIRECTORY_UNRENAMABLE)
                }
                Err(error) => Err(host_error("rename", &old.host, error).into()),
            }
        })
    }

    /// GetEntryType (7): gives the u32 DirectoryEntryType of the path.
    fn get_entry_type(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.path(context, request, 0)?;
            let Some(kind) = path.kind else {
                return fail(RESULT_PATH_NOT_FOUND);
            };
            Ok(output(&(kind as u32).to_le_bytes()))
        })
    }

    /// OpenFile (8): takes the u32 OpenMode, and gives an IFile. The mode
    /// must have Read or Write, and no unknown bits (Eden
    /// fsa/fs_i_filesystem.h, OpenFile).
    fn open_file(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        finish(|| {
            let mode = u32::from_le_bytes(input(request, 0, "IFileSystem OpenFile")?);
            let path = self.path(context, request, 0)?;
            if mode & (OPEN_READ | OPEN_WRITE) == 0
                || mode & !(OPEN_READ | OPEN_WRITE | OPEN_APPEND) != 0
            {
                return fail(RESULT_INVALID_OPEN_MODE);
            }
            if path.kind != Some(Kind::File) {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            let file = OpenOptions::new()
                .read(true)
                .write(mode & OPEN_WRITE != 0)
                .open(&path.host)
                .map_err(|error| host_error("open", &path.host, error))?;
            context.output_object(Box::new(File {
                file,
                mode,
                path: path.host,
            }));
            Ok(Reply::default())
        })
    }

    /// OpenDirectory (9): takes the u32 OpenDirectoryMode, and gives an
    /// IDirectory. The mode must have directories or files, and no unknown
    /// bits (Eden fsa/fs_i_filesystem.h, OpenDirectory).
    fn open_directory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let mode = u32::from_le_bytes(input(request, 0, "IFileSystem OpenDirectory")?);
            let path = self.path(context, request, 0)?;
            let kinds = DIRECTORY_DIRECTORIES | DIRECTORY_FILES;
            if mode & kinds == 0 || mode & !(kinds | DIRECTORY_NO_FILE_SIZE) != 0 {
                return fail(RESULT_INVALID_OPEN_MODE);
            }
            if path.kind != Some(Kind::Directory) {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            let entries = entries(&path.host, mode)?;
            context.output_object(Box::new(Directory { entries, next: 0 }));
            Ok(Reply::default())
        })
    }

    /// Commit (10): the commands change the host files at once, so it has
    /// nothing to do, as in Eden (fs_i_filesystem.cpp).
    fn commit(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::default())
    }

    /// GetFreeSpaceSize (11): gives the free space as an i64. Eden does not
    /// read the path (fs_i_filesystem.cpp).
    fn get_free_space_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(output(&FREE_SPACE.to_le_bytes()))
    }

    /// GetTotalSpaceSize (12): gives the total space as an i64. Eden does
    /// not read the path (fs_i_filesystem.cpp).
    fn get_total_space_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(output(&TOTAL_SPACE.to_le_bytes()))
    }

    /// CleanDirectoryRecursively (13): deletes the entries of a directory,
    /// and keeps the directory. The root is allowed.
    fn clean_directory_recursively(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.path(context, request, 0)?;
            if path.kind != Some(Kind::Directory) {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            let read = |error| host_error("read", &path.host, error);
            for entry in fs::read_dir(&path.host).map_err(read)? {
                let entry = entry.map_err(read)?.path();
                // A symbolic link is deleted, not followed.
                let deleted = match fs::symlink_metadata(&entry).map_err(read)?.is_dir() {
                    true => fs::remove_dir_all(&entry),
                    false => fs::remove_file(&entry),
                };
                deleted.map_err(|error| host_error("delete", &entry, error))?;
            }
            Ok(Reply::default())
        })
    }

    /// GetFileTimeStampRaw (14): gives the FileTimeStampRaw of the path
    /// (libnx FsTimeStampRaw): the POSIX times of its creation, its last
    /// change and its last access, then 1 (valid) as a u64, as Ryujinx
    /// writes it (IFileSystem.cs).
    fn get_file_time_stamp_raw(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        finish(|| {
            let path = self.path(context, request, 0)?;
            if path.kind.is_none() {
                return fail(RESULT_PATH_NOT_FOUND);
            }
            let metadata =
                fs::metadata(&path.host).map_err(|error| host_error("read", &path.host, error))?;
            let seconds = |time: io::Result<SystemTime>| {
                time.ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |time| time.as_secs())
            };
            let mut data = Vec::new();
            for time in [metadata.created(), metadata.modified(), metadata.accessed()] {
                data.extend_from_slice(&seconds(time).to_le_bytes());
            }
            data.extend_from_slice(&1_u64.to_le_bytes());
            Ok(output(&data))
        })
    }
}

impl Service for FileSystem {
    const NAME: &'static str = "IFileSystem";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "CreateFile",
            handler: FileSystem::create_file,
        },
        Command {
            id: 1,
            name: "DeleteFile",
            handler: FileSystem::delete_file,
        },
        Command {
            id: 2,
            name: "CreateDirectory",
            handler: FileSystem::create_directory,
        },
        Command {
            id: 3,
            name: "DeleteDirectory",
            handler: FileSystem::delete_directory,
        },
        Command {
            id: 4,
            name: "DeleteDirectoryRecursively",
            handler: FileSystem::delete_directory_recursively,
        },
        Command {
            id: 5,
            name: "RenameFile",
            handler: FileSystem::rename_file,
        },
        Command {
            id: 6,
            name: "RenameDirectory",
            handler: FileSystem::rename_directory,
        },
        Command {
            id: 7,
            name: "GetEntryType",
            handler: FileSystem::get_entry_type,
        },
        Command {
            id: 8,
            name: "OpenFile",
            handler: FileSystem::open_file,
        },
        Command {
            id: 9,
            name: "OpenDirectory",
            handler: FileSystem::open_directory,
        },
        Command {
            id: 10,
            name: "Commit",
            handler: FileSystem::commit,
        },
        Command {
            id: 11,
            name: "GetFreeSpaceSize",
            handler: FileSystem::get_free_space_size,
        },
        Command {
            id: 12,
            name: "GetTotalSpaceSize",
            handler: FileSystem::get_total_space_size,
        },
        Command {
            id: 13,
            name: "CleanDirectoryRecursively",
            handler: FileSystem::clean_directory_recursively,
        },
        Command {
            id: 14,
            name: "GetFileTimeStampRaw",
            handler: FileSystem::get_file_time_stamp_raw,
        },
    ];
}

/// The arguments of IFile Read and Write: a u32 option, 4 bytes of
/// padding, an i64 offset and an i64 size (libnx fsFileRead and
/// fsFileWrite). Smac does not use the option: ReadOption has no flags,
/// and the Flush flag of WriteOption has nothing to flush.
fn range(request: &Request, call: &str) -> Result<(i64, i64), Error> {
    Ok((
        i64::from_le_bytes(input(request, 8, call)?),
        i64::from_le_bytes(input(request, 16, call)?),
    ))
}

/// The map alias buffer of `buffers`, a send or receive buffer of the
/// command `call`, if its end fits in the address space.
fn map_buffer(buffers: &[Buffer], call: &str) -> Result<Buffer, Error> {
    let buffer = *buffers
        .first()
        .ok_or_else(|| Error::Unsupported(format!("{call} without a buffer")))?;
    if buffer.address.checked_add(buffer.size).is_none() {
        return Err(Error::Unsupported(format!(
            "{call} with a buffer of {:#x} bytes at {:#x}",
            buffer.size, buffer.address
        )));
    }
    Ok(buffer)
}

/// An IFile of save data: a host file, open with the OpenMode `mode`.
pub struct File {
    file: fs::File,
    mode: u32,
    /// The host path, for errors.
    path: PathBuf,
}

impl File {
    /// The size of the file.
    fn size(&self) -> Result<u64, Error> {
        Ok(self
            .file
            .metadata()
            .map_err(|error| host_error("read", &self.path, error))?
            .len())
    }

    /// Read (0): takes the option, the offset and the size, writes the
    /// bytes to the receive buffer, and gives the number of bytes as an
    /// i64. The checks are those of Eden (fsa/fs_i_file.h, Read and
    /// DryRead): a read of 0 bytes reads nothing, a negative offset or an
    /// offset past the end of the file is OutOfRange, and the mode must
    /// have Read. A negative size is InvalidSize, as in IStorage Read
    /// (crate::fsp). The read stops at the end of the file and at the end
    /// of the buffer.
    fn read(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        finish(|| {
            let (offset, size) = range(request, "IFile Read")?;
            let buffer = map_buffer(&request.receives, "IFile Read")?;
            if size < 0 {
                return fail(RESULT_INVALID_SIZE);
            }
            if size == 0 {
                return Ok(output(&0_i64.to_le_bytes()));
            }
            if offset < 0 || offset.checked_add(size).is_none() {
                return fail(RESULT_OUT_OF_RANGE);
            }
            if self.mode & OPEN_READ == 0 {
                return fail(RESULT_READ_NOT_PERMITTED);
            }
            let (offset, file_size) = (offset as u64, self.size()?);
            if offset > file_size {
                return fail(RESULT_OUT_OF_RANGE);
            }
            let count = (size as u64).min(file_size - offset).min(buffer.size);
            let mut done = 0;
            while done < count {
                let mut chunk = vec![0; (count - done).min(CHUNK_SIZE) as usize];
                self.file
                    .read_exact_at(&mut chunk, offset + done)
                    .map_err(|error| host_error("read", &self.path, error))?;
                context.write(buffer.address + done, &chunk)?;
                done += chunk.len() as u64;
            }
            Ok(output(&(count as i64).to_le_bytes()))
        })
    }

    /// Write (1): takes the option, the offset and the size, and writes
    /// the bytes of the send buffer. The checks are those of Eden
    /// (fsa/fs_i_file.h, Write and DryWrite): a write of 0 bytes writes
    /// nothing, a negative offset is OutOfRange, the mode must have Write,
    /// and a write past the end of the file needs AllowAppend. A negative
    /// size, or a size larger than the buffer, is InvalidSize.
    fn write(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        finish(|| {
            let (offset, size) = range(request, "IFile Write")?;
            let buffer = map_buffer(&request.sends, "IFile Write")?;
            if size < 0 || size as u64 > buffer.size {
                return fail(RESULT_INVALID_SIZE);
            }
            if size == 0 {
                return Ok(Reply::default());
            }
            if offset < 0 || offset.checked_add(size).is_none() {
                return fail(RESULT_OUT_OF_RANGE);
            }
            if self.mode & OPEN_WRITE == 0 {
                return fail(RESULT_WRITE_NOT_PERMITTED);
            }
            let (offset, count) = (offset as u64, size as u64);
            if offset + count > self.size()? && self.mode & OPEN_APPEND == 0 {
                return fail(RESULT_FILE_EXTENSION_WITHOUT_OPEN_MODE_ALLOW_APPEND);
            }
            let mut done = 0;
            while done < count {
                let mut chunk = vec![0; (count - done).min(CHUNK_SIZE) as usize];
                context.read(buffer.address + done, &mut chunk)?;
                self.file
                    .write_all_at(&chunk, offset + done)
                    .map_err(|error| host_error("write", &self.path, error))?;
                done += chunk.len() as u64;
            }
            Ok(Reply::default())
        })
    }

    /// Flush (2): writes go to the host file at once, so it has nothing to
    /// do, as in Eden (fsa/fs_i_file.h, DoFlush).
    fn flush(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::default())
    }

    /// SetSize (3): takes the new size as an i64. A negative size is
    /// OutOfRange, and the mode must have Write (Eden fsa/fs_i_file.h,
    /// SetSize and DrySetSize).
    fn set_size(&mut self, _: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        finish(|| {
            let size = i64::from_le_bytes(input(request, 0, "IFile SetSize")?);
            if size < 0 {
                return fail(RESULT_OUT_OF_RANGE);
            }
            if self.mode & OPEN_WRITE == 0 {
                return fail(RESULT_WRITE_NOT_PERMITTED);
            }
            self.file
                .set_len(size as u64)
                .map_err(|error| host_error("set the size of", &self.path, error))?;
            Ok(Reply::default())
        })
    }

    /// GetSize (4): gives the size of the file as an i64.
    fn get_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(output(&self.size()?.to_le_bytes()))
    }
}

impl Service for File {
    const NAME: &'static str = "IFile";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Read",
            handler: File::read,
        },
        Command {
            id: 1,
            name: "Write",
            handler: File::write,
        },
        Command {
            id: 2,
            name: "Flush",
            handler: File::flush,
        },
        Command {
            id: 3,
            name: "SetSize",
            handler: File::set_size,
        },
        Command {
            id: 4,
            name: "GetSize",
            handler: File::get_size,
        },
    ];
}

/// An entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    kind: Kind,
    name: Vec<u8>,
    size: u64,
}

impl Entry {
    /// The DirectoryEntry of the entry (libnx FsDirectoryEntry): the name
    /// with a NUL, the type at 0x304 and the size at 0x308. A longer name
    /// is cut to 0x300 bytes, as in Eden (src/core/file_sys/
    /// fs_directory.h).
    fn encode(&self) -> [u8; ENTRY_SIZE] {
        let mut bytes = [0; ENTRY_SIZE];
        let name = &self.name[..self.name.len().min(ENTRY_NAME_MAX)];
        bytes[..name.len()].copy_from_slice(name);
        bytes[ENTRY_TYPE] = self.kind as u8;
        bytes[ENTRY_FILE_SIZE..].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }
}

/// The entries of the host folder `folder` for the OpenDirectoryMode
/// `mode`: the directories, then the files, as Eden lists them
/// (fsa/fs_i_directory.h), each in the order of their names. The size of a
/// directory is 0, and the size of a file is 0 with NoFileSize (libnx
/// FsDirOpenMode_NoFileSize).
fn entries(folder: &Path, mode: u32) -> Result<Vec<Entry>, Error> {
    let read = |error| host_error("read", folder, error);
    let mut entries = Vec::new();
    for entry in fs::read_dir(folder).map_err(read)? {
        let entry = entry.map_err(read)?;
        let path = entry.path();
        let name = entry.file_name().as_bytes().to_vec();
        match kind_of(&path)? {
            Some(Kind::Directory) if mode & DIRECTORY_DIRECTORIES != 0 => entries.push(Entry {
                kind: Kind::Directory,
                name,
                size: 0,
            }),
            Some(Kind::File) if mode & DIRECTORY_FILES != 0 => {
                let size = match mode & DIRECTORY_NO_FILE_SIZE {
                    0 => fs::metadata(&path)
                        .map_err(|error| host_error("read", &path, error))?
                        .len(),
                    _ => 0,
                };
                entries.push(Entry {
                    kind: Kind::File,
                    name,
                    size,
                });
            }
            _ => {}
        }
    }
    entries.sort();
    Ok(entries)
}

/// An IDirectory of save data: the entries at the open, and the next entry
/// to read.
pub struct Directory {
    entries: Vec<Entry>,
    next: usize,
}

impl Directory {
    /// Read (0): writes the next entries to the receive buffer, as many as
    /// fit, and gives their number as an i64.
    fn read(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let buffer = map_buffer(&request.receives, "IDirectory Read")?;
        let room = usize::try_from(buffer.size / ENTRY_SIZE as u64).unwrap_or(usize::MAX);
        let count = room.min(self.entries.len() - self.next);
        let entries = &self.entries[self.next..self.next + count];
        let bytes: Vec<u8> = entries.iter().flat_map(Entry::encode).collect();
        context.write(buffer.address, &bytes)?;
        self.next += count;
        Ok(output(&(count as i64).to_le_bytes()))
    }

    /// GetEntryCount (1): gives the number of entries that are not read
    /// yet as an i64, as Eden does (fsa/fs_i_directory.h).
    fn get_entry_count(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let count = (self.entries.len() - self.next) as i64;
        Ok(output(&count.to_le_bytes()))
    }
}

impl Service for Directory {
    const NAME: &'static str = "IDirectory";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Read",
            handler: Directory::read,
        },
        Command {
            id: 1,
            name: "GetEntryCount",
            handler: Directory::get_entry_count,
        },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    /// The program ID of the program of the tests.
    const PROGRAM_ID: u64 = 0x0100_0000_0000_1000;

    /// A user ID: the u64 0x11 and the u64 0x22.
    const UID: [u8; 16] = [0x11, 0, 0, 0, 0, 0, 0, 0, 0x22, 0, 0, 0, 0, 0, 0, 0];

    /// The addresses of the two path buffers and of the data buffer in the
    /// memory of the test context, and the size of the data buffer.
    const PATHS: [u64; 2] = [0x1_0000, 0x2_0000];
    const DATA: u64 = 0x10_0000;
    const DATA_SIZE: usize = 0x4000;

    /// A new empty folder for a test, which the test removes at its end.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let path =
                std::env::temp_dir().join(format!("smac-save-data-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Folder(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The Account save data of `UID` for the program itself.
    fn account() -> Attribute {
        Attribute {
            uid: UID,
            save_data_type: TYPE_ACCOUNT,
            ..Attribute::default()
        }
    }

    /// A test: a save in a test folder, and a context with the path and
    /// data buffers.
    struct Test {
        folder: Folder,
        context: TestContext,
        fs: FileSystem,
    }

    impl Test {
        fn new(name: &str) -> Test {
            let folder = Folder::new(name);
            let saves = Saves::new(Ok(folder.0.clone()), Some(PROGRAM_ID));
            let fs = saves.open(SPACE_USER, &account()).unwrap().unwrap();
            let context = TestContext {
                regions: vec![
                    (PATHS[0], vec![0; PATH_SIZE]),
                    (PATHS[1], vec![0; PATH_SIZE]),
                    (DATA, vec![0; DATA_SIZE]),
                ],
                ..TestContext::default()
            };
            Test {
                folder,
                context,
                fs,
            }
        }

        /// A request of `command` with the input `data` and the raw paths
        /// `paths` in pointer buffers.
        fn request(&mut self, command: u32, data: Vec<u8>, paths: &[&[u8]]) -> Request {
            let mut pointers = Vec::new();
            for (path, address) in paths.iter().zip(PATHS) {
                let mut bytes = vec![0; PATH_SIZE];
                bytes[..path.len()].copy_from_slice(path);
                self.context.write(address, &bytes).unwrap();
                pointers.push(Buffer {
                    address,
                    size: PATH_SIZE as u64,
                });
            }
            Request {
                message_type: 4,
                command,
                data,
                pointers,
                ..Request::default()
            }
        }

        /// The reply of the file system to `command` with `data` and
        /// `paths`.
        fn call(&mut self, command: u32, data: Vec<u8>, paths: &[&str]) -> Reply {
            let paths: Vec<&[u8]> = paths.iter().map(|path| path.as_bytes()).collect();
            let request = self.request(command, data, &paths);
            Session::invoke(&mut self.fs, &mut self.context, &request).unwrap()
        }

        /// The Result code of `command` with `data` and `paths`.
        fn result(&mut self, command: u32, data: Vec<u8>, paths: &[&str]) -> u32 {
            self.call(command, data, paths).result
        }

        /// The Result code of CreateFile of `path` with `size` bytes.
        fn create_file(&mut self, path: &str, size: i64) -> u32 {
            let mut data = vec![0; 8];
            data.extend_from_slice(&size.to_le_bytes());
            self.result(0, data, &[path])
        }

        /// The object that the last command gave.
        fn object(&mut self) -> Box<dyn Session> {
            self.context.objects.pop().unwrap()
        }

        /// The file at `path`, open with `mode`.
        fn open_file(&mut self, path: &str, mode: u32) -> Box<dyn Session> {
            assert_eq!(self.result(8, mode.to_le_bytes().to_vec(), &[path]), 0);
            self.object()
        }

        /// The directory at `path`, open with `mode`.
        fn open_directory(&mut self, path: &str, mode: u32) -> Box<dyn Session> {
            assert_eq!(self.result(9, mode.to_le_bytes().to_vec(), &[path]), 0);
            self.object()
        }

        /// The reply of `object` to `command` with `data` and the data
        /// buffer of `size` bytes as its send and receive buffer.
        fn invoke(
            &mut self,
            object: &mut Box<dyn Session>,
            command: u32,
            data: Vec<u8>,
            size: u64,
        ) -> Reply {
            let buffer = Buffer {
                address: DATA,
                size,
            };
            let request = Request {
                message_type: 4,
                command,
                data,
                sends: vec![buffer],
                receives: vec![buffer],
                ..Request::default()
            };
            object.invoke(&mut self.context, &request).unwrap()
        }

        /// IFile Write of `bytes` at `offset`: its Result code.
        fn write(&mut self, file: &mut Box<dyn Session>, offset: i64, bytes: &[u8]) -> u32 {
            self.context.write(DATA, bytes).unwrap();
            let reply = self.invoke(file, 1, range(offset, bytes.len() as i64), DATA_SIZE as u64);
            reply.result
        }

        /// IFile Read of `size` bytes at `offset`: the bytes, or the
        /// Result code.
        fn read(
            &mut self,
            file: &mut Box<dyn Session>,
            offset: i64,
            size: i64,
        ) -> Result<Vec<u8>, u32> {
            let reply = self.invoke(file, 0, range(offset, size), DATA_SIZE as u64);
            if reply.result != 0 {
                return Err(reply.result);
            }
            let count = i64::from_le_bytes(reply.data.try_into().unwrap()) as usize;
            Ok(self.context.regions[2].1[..count].to_vec())
        }

        /// The folder of the save on the host.
        fn root(&self) -> PathBuf {
            self.folder
                .0
                .join("save/0100000000001000/account/00000000000000110000000000000022")
        }
    }

    /// The input of IFile Read and Write: option 0, padding, `offset` and
    /// `size`.
    fn range(offset: i64, size: i64) -> Vec<u8> {
        let mut data = vec![0; 8];
        data.extend_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data
    }

    /// The i64 output of `reply`.
    fn i64_output(reply: &Reply) -> i64 {
        assert_eq!(reply.result, 0);
        i64::from_le_bytes(reply.data.clone().try_into().unwrap())
    }

    #[test]
    fn the_attribute_has_the_layout_of_libnx() {
        let mut bytes = [0; ATTRIBUTE_SIZE];
        bytes[..8].copy_from_slice(&PROGRAM_ID.to_le_bytes());
        bytes[0x8..0x18].copy_from_slice(&UID);
        bytes[0x18] = 7;
        bytes[0x20] = TYPE_CACHE;
        bytes[0x21] = 1;
        bytes[0x22..0x24].copy_from_slice(&0x0302_u16.to_le_bytes());
        bytes[0x30] = 0xff;
        let attribute = Attribute::parse(&bytes);
        assert_eq!(
            attribute,
            Attribute {
                application_id: PROGRAM_ID,
                uid: UID,
                system_save_data_id: 7,
                save_data_type: TYPE_CACHE,
                rank: 1,
                index: 0x302,
            }
        );
        assert_eq!(
            attribute.to_string(),
            "application ID 0100000000001000, user ID 00000000000000110000000000000022, \
             system save data ID 0000000000000007, type 5, rank 1, index 770"
        );
    }

    /// A save opens a second time with the files of the first time, in the
    /// folder of the layout.
    #[test]
    fn a_save_opens_twice_with_the_same_files() {
        let mut test = Test::new("twice");
        assert_eq!(test.create_file("/save.bin", 4), 0);
        assert_eq!(fs::metadata(test.root().join("save.bin")).unwrap().len(), 4);
        let saves = Saves::new(Ok(test.folder.0.clone()), Some(PROGRAM_ID));
        // The program ID of the program is the same save as 0.
        let explicit = Attribute {
            application_id: PROGRAM_ID,
            ..account()
        };
        test.fs = saves.open(SPACE_USER, &explicit).unwrap().unwrap();
        let reply = test.call(7, vec![], &["/save.bin"]);
        assert_eq!(reply.data, 1_u32.to_le_bytes());
    }

    #[test]
    fn saves_of_the_program_are_created_and_others_must_exist() {
        let folder = Folder::new("create");
        let saves = Saves::new(Ok(folder.0.clone()), Some(PROGRAM_ID));
        let open = |space, attribute: Attribute| {
            saves.open(space, &attribute).map(|fs| fs.map(|fs| fs.root))
        };
        let save = |path: &str| Ok(Ok(folder.0.join("save").join(path)));
        let device = Attribute {
            save_data_type: TYPE_DEVICE,
            ..Attribute::default()
        };
        assert_eq!(open(SPACE_USER, device), save("0100000000001000/device"));
        let cache = Attribute {
            save_data_type: TYPE_CACHE,
            index: 3,
            ..Attribute::default()
        };
        assert_eq!(open(SPACE_USER, cache), save("0100000000001000/cache/3"));
        let temporary = Attribute {
            save_data_type: TYPE_TEMPORARY,
            ..Attribute::default()
        };
        assert_eq!(
            open(SPACE_TEMPORARY, temporary),
            save("0100000000001000/temporary")
        );
        assert!(folder.0.join("save/0100000000001000/cache/3").is_dir());
        // BCAT save data and the saves of other programs must exist.
        let bcat = Attribute {
            save_data_type: TYPE_BCAT,
            ..Attribute::default()
        };
        assert_eq!(open(SPACE_USER, bcat), Ok(Err(0x7d402)));
        let other = Attribute {
            application_id: 0x0100_0000_0000_2000,
            ..account()
        };
        assert_eq!(open(SPACE_USER, other), Ok(Err(RESULT_TARGET_NOT_FOUND)));
        let path = "0100000000002000/account/00000000000000110000000000000022";
        fs::create_dir_all(folder.0.join("save").join(path)).unwrap();
        assert_eq!(open(SPACE_USER, other), save(path));
    }

    #[test]
    fn unsupported_attributes_give_errors_that_name_them() {
        let folder = Folder::new("unsupported");
        let saves = Saves::new(Ok(folder.0.clone()), Some(PROGRAM_ID));
        let error = |space, attribute: Attribute| {
            let error = saves.open(space, &attribute).err().unwrap().to_string();
            assert!(error.contains(&attribute.to_string()), "{error}");
            error
        };
        let system = Attribute {
            system_save_data_id: 0x8000_0000_0000_0001,
            save_data_type: 0,
            ..Attribute::default()
        };
        assert!(error(SPACE_USER, system).contains("no save data of this type"));
        assert!(error(SPACE_TEMPORARY, account()).contains("only in save data space 1"));
        let secondary = Attribute {
            rank: 1,
            ..account()
        };
        assert!(error(SPACE_USER, secondary).contains("rank 0"));
        let device = Attribute {
            uid: UID,
            save_data_type: TYPE_DEVICE,
            ..Attribute::default()
        };
        assert!(error(SPACE_USER, device).contains("only Account save data has a user"));
        let index = Attribute {
            index: 1,
            ..account()
        };
        assert!(error(SPACE_USER, index).contains("only cache storage has an index"));
        let without_id = Saves::new(Ok(folder.0.clone()), None);
        let error = without_id.open(SPACE_USER, &account()).err().unwrap();
        assert!(error.to_string().contains("no program ID"), "{error}");
        let without_folder = Saves::new(Err("HOME is not set".into()), Some(PROGRAM_ID));
        let error = without_folder.open(SPACE_USER, &account()).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("no data folder: HOME is not set"),
            "{error}"
        );
        assert!(!folder.0.join("save").exists());
    }

    #[test]
    fn files_are_created_written_read_resized_renamed_and_deleted() {
        let mut test = Test::new("files");
        assert_eq!(test.create_file("/a.bin", 0), 0);
        let mut file = test.open_file("/a.bin", OPEN_READ | OPEN_WRITE | OPEN_APPEND);
        assert_eq!(test.write(&mut file, 0, b"Hello, save."), 0);
        assert_eq!(test.read(&mut file, 0, 12), Ok(b"Hello, save.".to_vec()));
        assert_eq!(test.read(&mut file, 7, 100), Ok(b"save.".to_vec()));
        assert_eq!(test.read(&mut file, 12, 1), Ok(vec![]));
        assert_eq!(test.read(&mut file, 13, 1), Err(RESULT_OUT_OF_RANGE));
        assert_eq!(test.read(&mut file, -1, 1), Err(RESULT_OUT_OF_RANGE));
        assert_eq!(test.read(&mut file, 0, -1), Err(RESULT_INVALID_SIZE));
        // SetSize cuts and extends with zeros.
        assert_eq!(
            test.invoke(&mut file, 3, 5_i64.to_le_bytes().to_vec(), 0)
                .result,
            0
        );
        assert_eq!(i64_output(&test.invoke(&mut file, 4, vec![], 0)), 5);
        assert_eq!(
            test.invoke(&mut file, 3, 8_i64.to_le_bytes().to_vec(), 0)
                .result,
            0
        );
        assert_eq!(test.read(&mut file, 0, 8), Ok(b"Hello\0\0\0".to_vec()));
        let negative = (-1_i64).to_le_bytes().to_vec();
        assert_eq!(
            test.invoke(&mut file, 3, negative, 0).result,
            RESULT_OUT_OF_RANGE
        );
        assert_eq!(test.invoke(&mut file, 2, vec![], 0).result, 0);
        assert_eq!(fs::read(test.root().join("a.bin")).unwrap(), b"Hello\0\0\0");
        // Rename and delete.
        assert_eq!(test.result(5, vec![], &["/a.bin", "/b.bin"]), 0);
        assert_eq!(test.result(7, vec![], &["/a.bin"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(1, vec![], &["/b.bin"]), 0);
        assert!(fs::read_dir(test.root()).unwrap().next().is_none());
        // CreateFile gives the file its size.
        assert_eq!(test.create_file("/c.bin", 0x20), 0);
        let mut file = test.open_file("/c.bin", OPEN_READ);
        assert_eq!(i64_output(&test.invoke(&mut file, 4, vec![], 0)), 0x20);
        assert_eq!(test.read(&mut file, 0, 0x40), Ok(vec![0; 0x20]));
        assert_eq!(test.result(10, vec![], &[]), 0);
    }

    #[test]
    fn the_open_mode_limits_reads_writes_and_appends() {
        let mut test = Test::new("modes");
        assert_eq!(test.create_file("/a.bin", 4), 0);
        let mut read_only = test.open_file("/a.bin", OPEN_READ);
        assert_eq!(
            test.write(&mut read_only, 0, b"x"),
            RESULT_WRITE_NOT_PERMITTED
        );
        let size = 1_i64.to_le_bytes().to_vec();
        let reply = test.invoke(&mut read_only, 3, size, 0);
        assert_eq!(reply.result, RESULT_WRITE_NOT_PERMITTED);
        let mut write_only = test.open_file("/a.bin", OPEN_WRITE);
        assert_eq!(
            test.read(&mut write_only, 0, 1),
            Err(RESULT_READ_NOT_PERMITTED)
        );
        assert_eq!(test.write(&mut write_only, 0, b"abcd"), 0);
        assert_eq!(
            test.write(&mut write_only, 2, b"cde"),
            RESULT_FILE_EXTENSION_WITHOUT_OPEN_MODE_ALLOW_APPEND
        );
        assert_eq!(test.write(&mut write_only, -1, b"a"), RESULT_OUT_OF_RANGE);
        // A size larger than the buffer.
        test.context.write(DATA, b"a").unwrap();
        let reply = test.invoke(&mut write_only, 1, range(0, 2), 1);
        assert_eq!(reply.result, RESULT_INVALID_SIZE);
        let mut append = test.open_file("/a.bin", OPEN_WRITE | OPEN_APPEND);
        assert_eq!(test.write(&mut append, 6, b"gh"), 0);
        assert_eq!(fs::read(test.root().join("a.bin")).unwrap(), b"abcd\0\0gh");
        // A mode needs Read or Write, and no other bits.
        for mode in [0, OPEN_APPEND, OPEN_READ | 8] {
            let result = test.result(8, mode.to_le_bytes().to_vec(), &["/a.bin"]);
            assert_eq!(result, RESULT_INVALID_OPEN_MODE);
        }
        assert!(test.context.objects.is_empty());
    }

    #[test]
    fn directories_give_their_entries() {
        let mut test = Test::new("entries");
        assert_eq!(test.result(2, vec![], &["/dir"]), 0);
        assert_eq!(test.result(2, vec![], &["/dir/sub"]), 0);
        assert_eq!(test.create_file("/dir/b.bin", 2), 0);
        assert_eq!(test.create_file("/dir/a.bin", 3), 0);
        let mode = DIRECTORY_DIRECTORIES | DIRECTORY_FILES;
        let mut directory = test.open_directory("/dir", mode);
        assert_eq!(i64_output(&test.invoke(&mut directory, 1, vec![], 0)), 3);
        // Room for two entries.
        let reply = test.invoke(&mut directory, 0, vec![], 2 * ENTRY_SIZE as u64 + 1);
        assert_eq!(i64_output(&reply), 2);
        let bytes = test.context.regions[2].1[..2 * ENTRY_SIZE].to_vec();
        let expected = [
            Entry {
                kind: Kind::Directory,
                name: b"sub".to_vec(),
                size: 0,
            },
            Entry {
                kind: Kind::File,
                name: b"a.bin".to_vec(),
                size: 3,
            },
        ];
        assert_eq!(
            bytes,
            expected.iter().flat_map(Entry::encode).collect::<Vec<u8>>()
        );
        assert_eq!(&bytes[..4], b"sub\0");
        assert_eq!((bytes[ENTRY_TYPE], bytes[ENTRY_SIZE + ENTRY_TYPE]), (0, 1));
        assert_eq!(bytes[ENTRY_SIZE + ENTRY_FILE_SIZE], 3);
        assert_eq!(i64_output(&test.invoke(&mut directory, 1, vec![], 0)), 1);
        let reply = test.invoke(&mut directory, 0, vec![], DATA_SIZE as u64);
        assert_eq!(i64_output(&reply), 1);
        assert_eq!(&test.context.regions[2].1[..6], b"b.bin\0");
        let reply = test.invoke(&mut directory, 0, vec![], DATA_SIZE as u64);
        assert_eq!(i64_output(&reply), 0);
        // Only files, without sizes.
        let mut files = test.open_directory("/dir", DIRECTORY_FILES | DIRECTORY_NO_FILE_SIZE);
        let reply = test.invoke(&mut files, 0, vec![], DATA_SIZE as u64);
        assert_eq!(i64_output(&reply), 2);
        let bytes = &test.context.regions[2].1;
        assert_eq!(&bytes[..6], b"a.bin\0");
        assert_eq!(bytes[ENTRY_FILE_SIZE], 0);
        // A mode needs directories or files, and no other bits.
        for mode in [0, DIRECTORY_NO_FILE_SIZE, DIRECTORY_FILES | 4] {
            let result = test.result(9, mode.to_le_bytes().to_vec(), &["/dir"]);
            assert_eq!(result, RESULT_INVALID_OPEN_MODE);
        }
    }

    #[test]
    fn directories_are_created_renamed_cleaned_and_deleted() {
        let mut test = Test::new("directories");
        assert_eq!(test.result(2, vec![], &["/a/b"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(2, vec![], &["/a"]), 0);
        assert_eq!(test.result(2, vec![], &["/a"]), RESULT_PATH_ALREADY_EXISTS);
        assert_eq!(test.result(2, vec![], &["/a/b"]), 0);
        assert_eq!(test.create_file("/a/b/c.bin", 1), 0);
        assert_eq!(test.result(3, vec![], &["/a"]), RESULT_DIRECTORY_NOT_EMPTY);
        assert_eq!(test.result(3, vec![], &["/"]), RESULT_DIRECTORY_UNDELETABLE);
        assert_eq!(test.result(4, vec![], &["/"]), RESULT_DIRECTORY_UNDELETABLE);
        assert_eq!(
            test.result(3, vec![], &["/a/b/c.bin"]),
            RESULT_PATH_NOT_FOUND
        );
        // A directory cannot move into itself.
        let result = test.result(6, vec![], &["/a", "/a/b/d"]);
        assert_eq!(result, RESULT_DIRECTORY_UNRENAMABLE);
        assert_eq!(
            test.result(6, vec![], &["/", "/x"]),
            RESULT_DIRECTORY_UNRENAMABLE
        );
        assert_eq!(test.result(6, vec![], &["/a", "/z"]), 0);
        assert!(test.root().join("z/b/c.bin").is_file());
        assert_eq!(test.result(6, vec![], &["/z/b", "/b"]), 0);
        assert_eq!(
            test.result(6, vec![], &["/b/c.bin", "/c"]),
            RESULT_PATH_NOT_FOUND
        );
        assert_eq!(test.result(3, vec![], &["/z"]), 0);
        assert_eq!(test.result(4, vec![], &["/b"]), 0);
        assert!(fs::read_dir(test.root()).unwrap().next().is_none());
        // CleanDirectoryRecursively keeps the directory.
        assert_eq!(test.result(2, vec![], &["/d"]), 0);
        assert_eq!(test.result(2, vec![], &["/d/e"]), 0);
        assert_eq!(test.create_file("/d/e/f.bin", 1), 0);
        assert_eq!(test.create_file("/g.bin", 1), 0);
        assert_eq!(test.result(13, vec![], &["/"]), 0);
        assert!(test.root().is_dir());
        assert!(fs::read_dir(test.root()).unwrap().next().is_none());
        assert_eq!(test.result(13, vec![], &["/d"]), RESULT_PATH_NOT_FOUND);
    }

    #[test]
    fn get_entry_type_names_files_and_directories() {
        let mut test = Test::new("entry-type");
        assert_eq!(test.result(2, vec![], &["/dir"]), 0);
        assert_eq!(test.create_file("/dir/file", 0), 0);
        let mut entry_type = |path: &str| {
            let reply = test.call(7, vec![], &[path]);
            match reply.result {
                0 => Ok(u32::from_le_bytes(reply.data.try_into().unwrap())),
                result => Err(result),
            }
        };
        assert_eq!(entry_type("/"), Ok(0));
        assert_eq!(entry_type("/dir"), Ok(0));
        assert_eq!(entry_type("/dir/file"), Ok(1));
        assert_eq!(entry_type("//dir/./file/"), Ok(1));
        assert_eq!(entry_type("/missing"), Err(RESULT_PATH_NOT_FOUND));
        assert_eq!(entry_type("/dir/file/x"), Err(RESULT_PATH_NOT_FOUND));
    }

    #[test]
    fn paths_are_normalized_and_stay_in_the_save() {
        let path = |text: &str| parse_path(format!("{text}\0").as_bytes());
        assert_eq!(path("/"), Ok(vec![]));
        assert_eq!(path("/a//./b/"), Ok(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(path("/a/../b"), Ok(vec!["b".to_string()]));
        assert_eq!(path("/.../x"), Ok(vec!["...".to_string(), "x".to_string()]));
        assert_eq!(path("/../x"), Err(RESULT_DIRECTORY_UNOBTAINABLE));
        assert_eq!(path("/a/../../x"), Err(RESULT_DIRECTORY_UNOBTAINABLE));
        assert_eq!(path("/.."), Err(RESULT_DIRECTORY_UNOBTAINABLE));
        assert_eq!(path("x"), Err(RESULT_INVALID_PATH_FORMAT));
        assert_eq!(path(""), Err(RESULT_INVALID_PATH_FORMAT));
        assert_eq!(path("../x"), Err(RESULT_INVALID_PATH_FORMAT));
        assert_eq!(path("/a:b"), Err(RESULT_INVALID_CHARACTER));
        assert_eq!(path("/a\\..\\..\\x"), Err(RESULT_INVALID_CHARACTER));
        assert_eq!(parse_path(b"/a"), Err(RESULT_TOO_LONG_PATH));
        assert_eq!(parse_path(b"/\xff\0"), Err(RESULT_INVALID_PATH_FORMAT));
        assert_eq!(parse_path(b"/a\0/../../x"), Ok(vec!["a".to_string()]));
        // Through the file system, nothing reaches the folders above the
        // save.
        let mut test = Test::new("paths");
        assert_eq!(test.create_file("/../x", 0), 0x2eec02);
        assert_eq!(
            test.create_file("/a/../../x", 0),
            RESULT_DIRECTORY_UNOBTAINABLE
        );
        assert_eq!(test.create_file("x", 0), 0x2eea02);
        assert_eq!(test.create_file("/a/../y", 0), 0);
        assert!(test.root().join("y").is_file());
        let long = [b'a'; PATH_SIZE];
        let request = test.request(0, vec![0; 16], &[&long]);
        let reply = Session::invoke(&mut test.fs, &mut test.context, &request).unwrap();
        assert_eq!(reply.result, RESULT_TOO_LONG_PATH);
        let parent = test.root().parent().unwrap().to_path_buf();
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        assert!(!parent.join("x").exists());
    }

    #[test]
    fn missing_and_existing_paths_give_their_result_codes() {
        assert_eq!(
            [
                RESULT_PATH_NOT_FOUND,
                RESULT_PATH_ALREADY_EXISTS,
                RESULT_DIRECTORY_NOT_EMPTY
            ],
            [0x202, 0x402, 0x1002]
        );
        let mut test = Test::new("results");
        assert_eq!(test.result(1, vec![], &["/missing"]), RESULT_PATH_NOT_FOUND);
        let mode = OPEN_READ.to_le_bytes().to_vec();
        assert_eq!(
            test.result(8, mode.clone(), &["/missing"]),
            RESULT_PATH_NOT_FOUND
        );
        assert_eq!(
            test.result(14, vec![], &["/missing"]),
            RESULT_PATH_NOT_FOUND
        );
        assert_eq!(test.create_file("/missing/a", 0), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.create_file("/a", -1), RESULT_OUT_OF_RANGE);
        assert_eq!(test.create_file("/a", 1), 0);
        assert_eq!(test.create_file("/a", 1), RESULT_PATH_ALREADY_EXISTS);
        assert_eq!(test.create_file("/", 1), RESULT_PATH_ALREADY_EXISTS);
        assert_eq!(test.result(2, vec![], &["/a"]), RESULT_PATH_ALREADY_EXISTS);
        assert_eq!(test.result(2, vec![], &["/d"]), 0);
        // A directory is not a file, and a file is not a directory.
        assert_eq!(test.result(8, mode, &["/d"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(1, vec![], &["/d"]), RESULT_PATH_NOT_FOUND);
        let mode = DIRECTORY_FILES.to_le_bytes().to_vec();
        assert_eq!(test.result(9, mode, &["/a"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(4, vec![], &["/a"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(5, vec![], &["/d", "/e"]), RESULT_PATH_NOT_FOUND);
        assert_eq!(test.result(6, vec![], &["/a", "/e"]), RESULT_PATH_NOT_FOUND);
        // Renames do not replace an entry.
        assert_eq!(test.create_file("/b", 1), 0);
        assert_eq!(
            test.result(5, vec![], &["/a", "/b"]),
            RESULT_PATH_ALREADY_EXISTS
        );
        assert_eq!(
            test.result(5, vec![], &["/a", "/d"]),
            RESULT_PATH_ALREADY_EXISTS
        );
        assert_eq!(
            test.result(5, vec![], &["/a", "/x/a"]),
            RESULT_PATH_NOT_FOUND
        );
        assert_eq!(
            test.result(6, vec![], &["/d", "/a"]),
            RESULT_PATH_ALREADY_EXISTS
        );
    }

    #[test]
    fn a_symbolic_link_in_a_save_stops_the_run() {
        let mut test = Test::new("link");
        let outside = test.folder.0.join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, test.root().join("link")).unwrap();
        for path in ["/link", "/link/x"] {
            let request = test.request(0, vec![0; 16], &[path.as_bytes()]);
            let error = Session::invoke(&mut test.fs, &mut test.context, &request).unwrap_err();
            assert!(error.to_string().contains("symbolic link"), "{error}");
        }
        let request = test.request(9, DIRECTORY_FILES.to_le_bytes().to_vec(), &[b"/"]);
        assert!(Session::invoke(&mut test.fs, &mut test.context, &request).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        // CleanDirectoryRecursively deletes the link, not its target.
        assert_eq!(
            test.create_file("/../outside/kept", 0),
            RESULT_DIRECTORY_UNOBTAINABLE
        );
        fs::write(outside.join("kept"), b"").unwrap();
        assert_eq!(test.result(13, vec![], &["/"]), 0);
        assert!(outside.join("kept").is_file());
        assert!(!test.root().join("link").exists());
    }

    #[test]
    fn space_sizes_and_time_stamps() {
        let mut test = Test::new("sizes");
        let reply = test.call(11, vec![], &["/"]);
        assert_eq!(i64_output(&reply), 0x6_7ff0_0000);
        let reply = test.call(12, vec![], &["/"]);
        assert_eq!(i64_output(&reply), 0x6_8000_0000);
        assert_eq!(test.create_file("/a", 0), 0);
        let reply = test.call(14, vec![], &["/a"]);
        assert_eq!(reply.result, 0);
        assert_eq!(reply.data.len(), 0x20);
        let modified = u64::from_le_bytes(reply.data[8..16].try_into().unwrap());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(modified <= now && modified + 60 > now, "{modified} {now}");
        assert_eq!(reply.data[0x18..], [1, 0, 0, 0, 0, 0, 0, 0]);
    }
}
