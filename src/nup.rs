// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! NUP files ("NX Package"): Eglantine's packages of the loose ExeFS and
//! RomFS trees of a program, its updates and its add-on content. A NUP is
//! not encrypted: each member file is raw, or one zstd frame.
//!
//! The format has no specification outside Eglantine. This reader follows
//! the layout that Eglantine reads (src/core/file_sys/nup_container.cpp,
//! NupContainer::Parse; GPL-3.0, read as documentation). All integers are
//! little-endian:
//!
//! - The superblock, 0x80 bytes at 0: the magic "NUP\x01", u16 header
//!   size, u16 version, u64 offset and size of the table of contents
//!   (TOC), the SHA-256 of the TOC, u64 offset of the blob region (16-byte
//!   aligned), u64 file size, u32 package count, u32 flags (0), a UUID and
//!   reserved bytes.
//! - The TOC: a 0x30-byte header (the magic "TOC\x01", u32 package count,
//!   u64 folder count, u64 file count, u64 offset and size of the string
//!   pool in the TOC), then the package records (0x40 bytes each), the
//!   folder records (0x18), the file records (0x50), the children (u32
//!   each) and the string pool.
//! - A package record: u64 title ID, u32 root, ExeFS and RomFS folders
//!   (0xffffffff for none), u32 version, u8 kind (0 base, 1 update, 2
//!   add-on) and u8 flags (bit 0: an update with the whole patched tree).
//! - A folder record: u32 offset and length of its name in the pool, u32
//!   first child and child count in the children.
//! - A file record: u32 offset and length of its name, u64 size, u64
//!   offset and size of its extent (16-byte aligned, in the blob region),
//!   the SHA-256 of its bytes at 0x20, u8 codec at 0x40 (0 raw, 1 zstd)
//!   and u8 codec flags (0).
//! - A child below the folder count names a folder. Another child names
//!   the file `child - folder count`.
//!
//! Debug builds check the SHA-256 of the TOC when they open a NUP, and of
//! each member file the first time that it is read. Release builds do not.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::zstd::{self, ZstdError};

const MAGIC: [u8; 4] = *b"NUP\x01";
const TOC_MAGIC: [u8; 4] = *b"TOC\x01";
const SUPERBLOCK_SIZE: u64 = 0x80;
const TOC_HEADER_SIZE: u64 = 0x30;
const PACKAGE_RECORD_SIZE: u64 = 0x40;
const FOLDER_RECORD_SIZE: u64 = 0x18;
const FILE_RECORD_SIZE: u64 = 0x50;
/// The folder index of no folder.
const NO_FOLDER: u32 = u32::MAX;
/// The version of the format that this reader knows.
const VERSION: u16 = 1;
/// The alignment of the blob region and of each extent.
const EXTENT_ALIGNMENT: u64 = 0x10;
/// The deepest folder tree, as in Eglantine (MaxDirDepth).
const MAX_DEPTH: usize = 128;
/// The most bytes of decompressed zstd members that a NUP keeps.
const CACHE_LIMIT: usize = 512 << 20;

/// The kind of a package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageKind {
    Base,
    Update,
    Addon,
}

/// A folder of a NUP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FolderId(u32);

/// A member file of a NUP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(u32);

/// An entry of a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Folder(FolderId),
    File(FileId),
}

/// A package: a program, an update or add-on content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub title_id: u64,
    pub version: u32,
    pub kind: PackageKind,
    /// An update with the whole patched tree, which needs no base.
    pub standalone_update: bool,
    pub exefs: Option<FolderId>,
    pub romfs: Option<FolderId>,
}

struct Folder {
    name: String,
    first: u32,
    count: u32,
}

struct Member {
    name: String,
    size: u64,
    extent_offset: u64,
    extent_size: u64,
    sha256: [u8; 32],
    zstd: bool,
}

/// The decompressed zstd members that a NUP keeps, oldest first.
#[derive(Default)]
struct Cache {
    members: VecDeque<(FileId, Arc<Vec<u8>>)>,
    bytes: usize,
}

/// An open NUP file.
pub struct Nup {
    path: PathBuf,
    file: File,
    packages: Vec<Package>,
    folders: Vec<Folder>,
    files: Vec<Member>,
    children: Vec<u32>,
    cache: Mutex<Cache>,
    /// The member files whose SHA-256 a debug build checked.
    checked: Vec<AtomicBool>,
}

/// Why a NUP cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NupError {
    Io {
        path: PathBuf,
        error: String,
    },
    /// The file is not a NUP that this reader knows.
    Format {
        path: PathBuf,
        reason: String,
    },
    /// A debug build found another SHA-256 than the stored one.
    Hash {
        path: PathBuf,
        name: String,
    },
    Zstd {
        path: PathBuf,
        name: String,
        error: ZstdError,
    },
    /// A zstd member larger than the cache.
    TooLarge {
        path: PathBuf,
        name: String,
        size: u64,
    },
    /// A read past the end of a member file.
    PastEnd {
        path: PathBuf,
        name: String,
        offset: u64,
        len: usize,
    },
}

impl fmt::Display for NupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NupError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            NupError::Format { path, reason } => {
                write!(
                    f,
                    "{} is not a NUP that Smac reads: {reason}",
                    path.display()
                )
            }
            NupError::Hash { path, name } => write!(
                f,
                "{}: {name} does not have its SHA-256: the NUP is damaged",
                path.display()
            ),
            NupError::Zstd { path, name, error } => {
                write!(f, "{}: {name}: {error}", path.display())
            }
            NupError::TooLarge { path, name, size } => write!(
                f,
                "{}: {name} is a zstd member of {size:#x} bytes, more than the \
                 {CACHE_LIMIT:#x}-byte cache",
                path.display()
            ),
            NupError::PastEnd {
                path,
                name,
                offset,
                len,
            } => write!(
                f,
                "{}: a read of {len:#x} bytes at {offset:#x} passes the end of {name}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for NupError {}

/// True if `start` is the start of a NUP file.
pub fn is_nup(start: &[u8]) -> bool {
    start.get(..4) == Some(&MAGIC)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

impl Nup {
    /// Opens the NUP at `path` and reads its table of contents.
    pub fn open(path: &Path) -> Result<Nup, NupError> {
        let io = |error: std::io::Error| NupError::Io {
            path: path.to_path_buf(),
            error: error.to_string(),
        };
        let bad = |reason: String| NupError::Format {
            path: path.to_path_buf(),
            reason,
        };
        let file = File::open(path).map_err(io)?;
        let len = file.metadata().map_err(io)?.len();
        if len < SUPERBLOCK_SIZE {
            return Err(bad(format!("{len:#x} bytes, less than a superblock")));
        }
        let mut superblock = [0; SUPERBLOCK_SIZE as usize];
        file.read_exact_at(&mut superblock, 0).map_err(io)?;
        if superblock[..4] != MAGIC {
            return Err(bad(format!(
                "it starts with {:02x?}, not \"NUP\\x01\"",
                &superblock[..4]
            )));
        }
        let header_size = u16_at(&superblock, 4);
        let version = u16_at(&superblock, 6);
        let toc_offset = u64_at(&superblock, 8);
        let toc_size = u64_at(&superblock, 16);
        let toc_sha256: [u8; 32] = superblock[24..56].try_into().unwrap();
        let blob_offset = u64_at(&superblock, 56);
        let file_size = u64_at(&superblock, 64);
        let package_count = u32_at(&superblock, 72);
        let flags = u32_at(&superblock, 76);
        if u64::from(header_size) < SUPERBLOCK_SIZE || version != VERSION || flags != 0 {
            return Err(bad(format!(
                "header size {header_size:#x}, version {version} and flags {flags:#x}; Smac \
                 reads version {VERSION} with no flags"
            )));
        }
        if file_size != len {
            return Err(bad(format!(
                "the superblock gives {file_size:#x} bytes, and the file has {len:#x}"
            )));
        }
        if toc_offset < SUPERBLOCK_SIZE
            || blob_offset > len
            || toc_offset > blob_offset
            || toc_size > blob_offset - toc_offset
            || !blob_offset.is_multiple_of(EXTENT_ALIGNMENT)
        {
            return Err(bad(format!(
                "the TOC ({toc_size:#x} bytes at {toc_offset:#x}) or the blob region (at \
                 {blob_offset:#x}) is out of place"
            )));
        }
        let mut toc = vec![0; toc_size as usize];
        file.read_exact_at(&mut toc, toc_offset).map_err(io)?;
        if cfg!(debug_assertions) && sha256(&toc) != toc_sha256 {
            return Err(NupError::Hash {
                path: path.to_path_buf(),
                name: "the table of contents".into(),
            });
        }
        let toc = Toc::parse(&toc, package_count, blob_offset, len).map_err(bad)?;
        let checked = toc.files.iter().map(|_| AtomicBool::new(false)).collect();
        Ok(Nup {
            path: path.to_path_buf(),
            file,
            packages: toc.packages,
            folders: toc.folders,
            files: toc.files,
            children: toc.children,
            cache: Mutex::new(Cache::default()),
            checked,
        })
    }

    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// The name of `folder`.
    pub fn folder_name(&self, folder: FolderId) -> &str {
        &self.folders[folder.0 as usize].name
    }

    /// The name of `file`.
    pub fn file_name(&self, file: FileId) -> &str {
        &self.files[file.0 as usize].name
    }

    /// The size of `file`.
    pub fn file_size(&self, file: FileId) -> u64 {
        self.files[file.0 as usize].size
    }

    /// The entries of `folder`, in their order in the NUP.
    pub fn entries(&self, folder: FolderId) -> Vec<Node> {
        let folder = &self.folders[folder.0 as usize];
        let folder_count = self.folders.len() as u32;
        self.children[folder.first as usize..(folder.first + folder.count) as usize]
            .iter()
            .map(|&child| {
                if child < folder_count {
                    Node::Folder(FolderId(child))
                } else {
                    Node::File(FileId(child - folder_count))
                }
            })
            .collect()
    }

    /// The entry named `name` in `folder`.
    pub fn find(&self, folder: FolderId, name: &str) -> Option<Node> {
        self.entries(folder).into_iter().find(|&node| match node {
            Node::Folder(child) => self.folder_name(child) == name,
            Node::File(file) => self.file_name(file) == name,
        })
    }

    /// All the bytes of `file`.
    pub fn read(&self, file: FileId) -> Result<Vec<u8>, NupError> {
        let mut bytes = vec![0; self.file_size(file) as usize];
        self.read_at(file, 0, &mut bytes)?;
        Ok(bytes)
    }

    /// Reads the bytes of `file` at `offset` into `buffer`.
    pub fn read_at(&self, file: FileId, offset: u64, buffer: &mut [u8]) -> Result<(), NupError> {
        let member = &self.files[file.0 as usize];
        let end = offset.checked_add(buffer.len() as u64);
        if end.is_none_or(|end| end > member.size) {
            return Err(NupError::PastEnd {
                path: self.path.clone(),
                name: member.name.clone(),
                offset,
                len: buffer.len(),
            });
        }
        if cfg!(debug_assertions) {
            self.check_hash(file)?;
        }
        if member.zstd {
            let bytes = self.decompressed(file)?;
            buffer.copy_from_slice(&bytes[offset as usize..offset as usize + buffer.len()]);
            return Ok(());
        }
        self.file
            .read_exact_at(buffer, member.extent_offset + offset)
            .map_err(|error| self.io_error(error))
    }

    fn io_error(&self, error: std::io::Error) -> NupError {
        NupError::Io {
            path: self.path.clone(),
            error: error.to_string(),
        }
    }

    /// Checks the SHA-256 of `file` the first time that it is read.
    fn check_hash(&self, file: FileId) -> Result<(), NupError> {
        let checked = &self.checked[file.0 as usize];
        if checked.load(Ordering::Acquire) {
            return Ok(());
        }
        let member = &self.files[file.0 as usize];
        let hash = if member.zstd {
            sha256(&self.decompressed(file)?)
        } else {
            let mut hasher = Sha256::new();
            let mut chunk = vec![0; (1 << 20).min(member.size as usize)];
            let mut done = 0;
            while done < member.size {
                let len = (member.size - done).min(chunk.len() as u64) as usize;
                self.file
                    .read_exact_at(&mut chunk[..len], member.extent_offset + done)
                    .map_err(|error| self.io_error(error))?;
                hasher.update(&chunk[..len]);
                done += len as u64;
            }
            hasher.finalize().into()
        };
        if hash != member.sha256 {
            return Err(NupError::Hash {
                path: self.path.clone(),
                name: member.name.clone(),
            });
        }
        checked.store(true, Ordering::Release);
        Ok(())
    }

    /// The bytes of the zstd member `file`, from the cache or from its
    /// frame. The cache keeps the members that were read last, at most
    /// `CACHE_LIMIT` bytes.
    fn decompressed(&self, file: FileId) -> Result<Arc<Vec<u8>>, NupError> {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(position) = cache.members.iter().position(|(id, _)| *id == file) {
            let entry = cache.members.remove(position).unwrap();
            let bytes = Arc::clone(&entry.1);
            cache.members.push_back(entry);
            return Ok(bytes);
        }
        let member = &self.files[file.0 as usize];
        if member.size > CACHE_LIMIT as u64 {
            return Err(NupError::TooLarge {
                path: self.path.clone(),
                name: member.name.clone(),
                size: member.size,
            });
        }
        let mut frame = vec![0; member.extent_size as usize];
        self.file
            .read_exact_at(&mut frame, member.extent_offset)
            .map_err(|error| self.io_error(error))?;
        let bytes = zstd::decompress(zstd::Format::Zstd, &frame, member.size as usize).map_err(
            |error| NupError::Zstd {
                path: self.path.clone(),
                name: member.name.clone(),
                error,
            },
        )?;
        let bytes = Arc::new(bytes);
        while cache.bytes + bytes.len() > CACHE_LIMIT {
            let (_, old) = cache.members.pop_front().unwrap();
            cache.bytes -= old.len();
        }
        cache.bytes += bytes.len();
        cache.members.push_back((file, Arc::clone(&bytes)));
        Ok(bytes)
    }
}

/// The parts of the table of contents.
struct Toc {
    packages: Vec<Package>,
    folders: Vec<Folder>,
    files: Vec<Member>,
    children: Vec<u32>,
}

impl Toc {
    /// Parses `toc`, which the superblock gives with `package_count`
    /// packages, in a file of `len` bytes whose blob region starts at
    /// `blob_offset`. The checks are those of Eglantine (Parse and
    /// ValidateDirTree). Gives the reason of an error.
    fn parse(toc: &[u8], package_count: u32, blob_offset: u64, len: u64) -> Result<Toc, String> {
        if (toc.len() as u64) < TOC_HEADER_SIZE || toc[..4] != TOC_MAGIC {
            return Err("the TOC has no \"TOC\\x01\" header".into());
        }
        let size = toc.len() as u64;
        let packages_in_toc = u32_at(toc, 4);
        let folder_count = u64_at(toc, 8);
        let file_count = u64_at(toc, 16);
        let pool_offset = u64_at(toc, 24);
        let pool_size = u64_at(toc, 32);
        if packages_in_toc != package_count || package_count == 0 {
            return Err(format!(
                "the TOC has {packages_in_toc} packages, and the superblock {package_count}"
            ));
        }
        // The counts come from the file, so they are bounded by the TOC
        // size before they are multiplied.
        if folder_count > size / FOLDER_RECORD_SIZE || file_count > size / FILE_RECORD_SIZE {
            return Err("the TOC counts pass the TOC".into());
        }
        let records = TOC_HEADER_SIZE
            + u64::from(package_count) * PACKAGE_RECORD_SIZE
            + folder_count * FOLDER_RECORD_SIZE
            + file_count * FILE_RECORD_SIZE;
        if records > size
            || pool_offset < records
            || pool_offset > size
            || pool_size > size - pool_offset
            || !(pool_offset - records).is_multiple_of(4)
        {
            return Err("the records or the string pool pass the TOC".into());
        }
        let pool = &toc[pool_offset as usize..(pool_offset + pool_size) as usize];
        let name = |offset: u32, length: u32| -> Result<String, String> {
            let start = offset as usize;
            let text = start
                .checked_add(length as usize)
                .and_then(|end| pool.get(start..end))
                .ok_or("a name passes the string pool")?;
            String::from_utf8(text.to_vec()).map_err(|_| "a name is not UTF-8".to_string())
        };
        let folder_of = |index: u32| -> Result<Option<FolderId>, String> {
            match index {
                NO_FOLDER => Ok(None),
                index if u64::from(index) < folder_count => Ok(Some(FolderId(index))),
                _ => Err(format!(
                    "a package names folder {index}, which does not exist"
                )),
            }
        };
        let mut at = TOC_HEADER_SIZE as usize;
        let mut packages = Vec::new();
        for _ in 0..package_count {
            let record = &toc[at..at + PACKAGE_RECORD_SIZE as usize];
            at += PACKAGE_RECORD_SIZE as usize;
            let kind = match record[0x18] {
                0 => PackageKind::Base,
                1 => PackageKind::Update,
                2 => PackageKind::Addon,
                kind => return Err(format!("package kind {kind}")),
            };
            let flags = record[0x19];
            if flags & !1 != 0 {
                return Err(format!("package flags {flags:#x}"));
            }
            folder_of(u32_at(record, 8))?.ok_or("a package has no root folder")?;
            packages.push(Package {
                title_id: u64_at(record, 0),
                version: u32_at(record, 0x14),
                kind,
                standalone_update: flags & 1 != 0,
                exefs: folder_of(u32_at(record, 0xc))?,
                romfs: folder_of(u32_at(record, 0x10))?,
            });
        }
        let children_count = (pool_offset - records) / 4;
        let mut folders = Vec::new();
        for _ in 0..folder_count {
            let record = &toc[at..at + FOLDER_RECORD_SIZE as usize];
            at += FOLDER_RECORD_SIZE as usize;
            let first = u32_at(record, 8);
            let count = u32_at(record, 12);
            if u64::from(first) + u64::from(count) > children_count {
                return Err("the children of a folder pass the children".into());
            }
            folders.push(Folder {
                name: name(u32_at(record, 0), u32_at(record, 4))?,
                first,
                count,
            });
        }
        let mut files = Vec::new();
        for _ in 0..file_count {
            let record = &toc[at..at + FILE_RECORD_SIZE as usize];
            at += FILE_RECORD_SIZE as usize;
            let size = u64_at(record, 8);
            let extent_offset = u64_at(record, 0x10);
            let extent_size = u64_at(record, 0x18);
            let codec = record[0x40];
            let codec_flags = record[0x41];
            let name = name(u32_at(record, 0), u32_at(record, 4))?;
            if codec > 1 || codec_flags != 0 {
                return Err(format!(
                    "{name} has codec {codec} with flags {codec_flags:#x}"
                ));
            }
            let extent_ok = if size == 0 {
                extent_offset == 0 && extent_size == 0
            } else {
                extent_size != 0
                    && extent_offset >= blob_offset
                    && extent_offset.is_multiple_of(EXTENT_ALIGNMENT)
                    && extent_offset <= len
                    && extent_size <= len - extent_offset
                    && (codec == 1 || extent_size == size)
            };
            if !extent_ok {
                return Err(format!("the extent of {name} is out of place"));
            }
            files.push(Member {
                name,
                size,
                extent_offset,
                extent_size,
                sha256: record[0x20..0x40].try_into().unwrap(),
                zstd: codec == 1,
            });
        }
        let children: Vec<u32> = toc[at..pool_offset as usize]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        if children
            .iter()
            .any(|&child| u64::from(child) >= folder_count + file_count)
        {
            return Err("a child names no folder or file".into());
        }
        check_tree(&folders, &children)?;
        Ok(Toc {
            packages,
            folders,
            files,
            children,
        })
    }
}

/// Checks that no folder holds itself, directly or deeper, and that no
/// tree is deeper than `MAX_DEPTH`.
fn check_tree(folders: &[Folder], children: &[u32]) -> Result<(), String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Visit {
        New,
        Open,
        Done,
    }
    let mut visits = vec![Visit::New; folders.len()];
    for start in 0..folders.len() {
        if visits[start] != Visit::New {
            continue;
        }
        visits[start] = Visit::Open;
        // Each frame: a folder and the next of its children to visit.
        let mut stack = vec![(start, 0)];
        while let Some(&mut (folder, ref mut next)) = stack.last_mut() {
            let entry = &folders[folder];
            if *next == entry.count as usize {
                visits[folder] = Visit::Done;
                stack.pop();
                continue;
            }
            let child = children[entry.first as usize + *next] as usize;
            *next += 1;
            if child >= folders.len() {
                continue;
            }
            match visits[child] {
                Visit::Open => return Err("a folder holds itself".into()),
                Visit::Done => {}
                Visit::New => {
                    if stack.len() == MAX_DEPTH {
                        return Err(format!("the folders are deeper than {MAX_DEPTH}"));
                    }
                    visits[child] = Visit::Open;
                    stack.push((child, 0));
                }
            }
        }
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::romfs::tests::TestFolder;

    /// A file of a test package.
    pub struct TestFile {
        pub path: &'static str,
        pub bytes: Vec<u8>,
        pub zstd: bool,
    }

    /// A test package: its kind, version, and its files, with paths from
    /// its root folder such as "exefs/main".
    pub struct TestPackage {
        pub kind: u8,
        pub version: u32,
        pub files: Vec<TestFile>,
    }

    /// The bytes of a NUP with `packages`, as Eglantine lays it out.
    pub fn nup(packages: &[TestPackage]) -> Vec<u8> {
        // Folders and files, in records, with their children.
        struct TreeFolder {
            name: String,
            children: Vec<u32>,
        }
        let mut folders: Vec<TreeFolder> = Vec::new();
        let mut files: Vec<(String, &TestFile)> = Vec::new();
        let mut roots = Vec::new();
        // Children use folder indices, and file indices with the folder
        // count added at the end.
        let mut file_children: Vec<(usize, usize)> = Vec::new();
        for package in packages {
            let root = folders.len();
            folders.push(TreeFolder {
                name: String::new(),
                children: Vec::new(),
            });
            roots.push(root);
            for file in &package.files {
                let mut folder = root;
                let parts: Vec<&str> = file.path.split('/').collect();
                for part in &parts[..parts.len() - 1] {
                    let existing = folders[folder]
                        .children
                        .iter()
                        .map(|&child| child as usize)
                        .find(|&child| folders[child].name == *part);
                    folder = match existing {
                        Some(child) => child,
                        None => {
                            folders.push(TreeFolder {
                                name: part.to_string(),
                                children: Vec::new(),
                            });
                            let child = folders.len() - 1;
                            folders[folder].children.push(child as u32);
                            child
                        }
                    };
                }
                file_children.push((folder, files.len()));
                files.push((parts[parts.len() - 1].to_string(), file));
            }
        }
        let folder_count = folders.len() as u32;
        for (folder, file) in file_children {
            folders[folder].children.push(folder_count + file as u32);
        }
        let mut pool = Vec::new();
        let mut add_name = |name: &str| {
            let offset = pool.len() as u32;
            pool.extend_from_slice(name.as_bytes());
            (offset, name.len() as u32)
        };
        let folder_names: Vec<(u32, u32)> = folders
            .iter()
            .map(|folder| add_name(&folder.name))
            .collect();
        let file_names: Vec<(u32, u32)> = files.iter().map(|(name, _)| add_name(name)).collect();
        let mut children = Vec::new();
        let mut firsts = Vec::new();
        for folder in &folders {
            firsts.push(children.len() as u32);
            children.extend_from_slice(&folder.children);
        }
        let records = 0x30 + 0x40 * packages.len() + 0x18 * folders.len() + 0x50 * files.len();
        let pool_offset = records + 4 * children.len();
        let toc_size = pool_offset + pool.len();
        let blob_offset = (0x80 + toc_size).next_multiple_of(0x10);
        // The blob region: each extent 16-byte aligned.
        let mut blob = Vec::new();
        let mut extents = Vec::new();
        for (_, file) in &files {
            if file.bytes.is_empty() {
                extents.push((0, 0));
                continue;
            }
            let stored = if file.zstd {
                zstd::tests::compress(zstd::Format::Zstd, &file.bytes)
            } else {
                file.bytes.clone()
            };
            blob.resize(blob.len().next_multiple_of(0x10), 0);
            extents.push(((blob_offset + blob.len()) as u64, stored.len() as u64));
            blob.extend_from_slice(&stored);
        }
        let mut toc = vec![0; 0x30];
        toc[..4].copy_from_slice(b"TOC\x01");
        toc[4..8].copy_from_slice(&(packages.len() as u32).to_le_bytes());
        toc[8..16].copy_from_slice(&(folders.len() as u64).to_le_bytes());
        toc[16..24].copy_from_slice(&(files.len() as u64).to_le_bytes());
        toc[24..32].copy_from_slice(&(pool_offset as u64).to_le_bytes());
        toc[32..40].copy_from_slice(&(pool.len() as u64).to_le_bytes());
        for (package, &root) in packages.iter().zip(&roots) {
            let named = |name: &str| {
                folders[root]
                    .children
                    .iter()
                    .find(|&&child| {
                        (child as usize) < folders.len() && folders[child as usize].name == name
                    })
                    .copied()
                    .unwrap_or(u32::MAX)
            };
            let mut record = vec![0; 0x40];
            record[0..8].copy_from_slice(&0x0100_0000_0000_1234_u64.to_le_bytes());
            record[8..12].copy_from_slice(&(root as u32).to_le_bytes());
            record[12..16].copy_from_slice(&named("exefs").to_le_bytes());
            record[16..20].copy_from_slice(&named("romfs").to_le_bytes());
            record[0x14..0x18].copy_from_slice(&package.version.to_le_bytes());
            record[0x18] = package.kind;
            toc.extend_from_slice(&record);
        }
        for (i, &(offset, length)) in folder_names.iter().enumerate() {
            let mut record = vec![0; 0x18];
            record[0..4].copy_from_slice(&offset.to_le_bytes());
            record[4..8].copy_from_slice(&length.to_le_bytes());
            record[8..12].copy_from_slice(&firsts[i].to_le_bytes());
            record[12..16].copy_from_slice(&(folders[i].children.len() as u32).to_le_bytes());
            toc.extend_from_slice(&record);
        }
        for (i, (_, file)) in files.iter().enumerate() {
            let mut record = vec![0; 0x50];
            let (offset, length) = file_names[i];
            record[0..4].copy_from_slice(&offset.to_le_bytes());
            record[4..8].copy_from_slice(&length.to_le_bytes());
            record[8..16].copy_from_slice(&(file.bytes.len() as u64).to_le_bytes());
            record[0x10..0x18].copy_from_slice(&extents[i].0.to_le_bytes());
            record[0x18..0x20].copy_from_slice(&extents[i].1.to_le_bytes());
            record[0x20..0x40].copy_from_slice(&sha256(&file.bytes));
            record[0x40] = u8::from(file.zstd);
            toc.extend_from_slice(&record);
        }
        for child in &children {
            toc.extend_from_slice(&child.to_le_bytes());
        }
        toc.extend_from_slice(&pool);
        assert_eq!(toc.len(), toc_size);
        let mut bytes = vec![0; 0x80];
        bytes[..4].copy_from_slice(b"NUP\x01");
        bytes[4..6].copy_from_slice(&0x80_u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&1_u16.to_le_bytes());
        bytes[8..16].copy_from_slice(&0x80_u64.to_le_bytes());
        bytes[16..24].copy_from_slice(&(toc_size as u64).to_le_bytes());
        bytes[24..56].copy_from_slice(&sha256(&toc));
        bytes[56..64].copy_from_slice(&(blob_offset as u64).to_le_bytes());
        bytes[72..76].copy_from_slice(&(packages.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&toc);
        bytes.resize(blob_offset, 0);
        bytes.extend_from_slice(&blob);
        let file_size = bytes.len() as u64;
        bytes[64..72].copy_from_slice(&file_size.to_le_bytes());
        bytes
    }

    fn file(path: &'static str, bytes: &[u8], zstd: bool) -> TestFile {
        TestFile {
            path,
            bytes: bytes.to_vec(),
            zstd,
        }
    }

    /// A base package with an ExeFS and a RomFS, one file in zstd.
    fn base() -> TestPackage {
        TestPackage {
            kind: 0,
            version: 0,
            files: vec![
                file("exefs/main", b"main bytes", false),
                file("exefs/main.npdm", b"npdm bytes", false),
                file("romfs/data/text.txt", &zstd::tests::sample(), true),
                file("romfs/empty", b"", false),
            ],
        }
    }

    fn open(folder: &TestFolder, bytes: &[u8]) -> Nup {
        folder.write("test.nup", bytes);
        Nup::open(&folder.0.join("test.nup")).unwrap()
    }

    #[test]
    fn packages_have_their_trees() {
        let folder = TestFolder::new();
        let update = TestPackage {
            kind: 1,
            version: 0x10000,
            files: vec![file("exefs/main", b"new main", false)],
        };
        let nup = open(&folder, &nup(&[base(), update]));
        let packages = nup.packages();
        assert_eq!(packages.len(), 2);
        assert_eq!(
            (packages[0].kind, packages[1].kind, packages[1].version),
            (PackageKind::Base, PackageKind::Update, 0x10000)
        );
        assert!(packages[1].romfs.is_none());
        let exefs = packages[0].exefs.unwrap();
        assert_eq!(nup.folder_name(exefs), "exefs");
        let Some(Node::File(main)) = nup.find(exefs, "main") else {
            panic!("no main");
        };
        assert_eq!(nup.read(main).unwrap(), b"main bytes");
        let Some(Node::File(main)) = nup.find(packages[1].exefs.unwrap(), "main") else {
            panic!("no main");
        };
        assert_eq!(nup.read(main).unwrap(), b"new main");
    }

    #[test]
    fn zstd_members_decompress_and_reads_take_parts() {
        let folder = TestFolder::new();
        let nup = open(&folder, &nup(&[base()]));
        let romfs = nup.packages()[0].romfs.unwrap();
        let Some(Node::Folder(data)) = nup.find(romfs, "data") else {
            panic!("no data folder");
        };
        let Some(Node::File(text)) = nup.find(data, "text.txt") else {
            panic!("no text.txt");
        };
        let sample = zstd::tests::sample();
        assert_eq!(nup.file_size(text), sample.len() as u64);
        let mut part = [0; 16];
        nup.read_at(text, 100, &mut part).unwrap();
        assert_eq!(part, sample[100..116]);
        let error = nup
            .read_at(text, sample.len() as u64 - 8, &mut part)
            .unwrap_err();
        assert!(matches!(error, NupError::PastEnd { .. }), "{error}");
        let Some(Node::File(empty)) = nup.find(romfs, "empty") else {
            panic!("no empty file");
        };
        assert_eq!(nup.read(empty).unwrap(), b"");
    }

    /// Debug builds check the SHA-256 of each member when it is first
    /// read; release builds do not.
    #[test]
    fn a_damaged_member_has_another_sha256() {
        let folder = TestFolder::new();
        let mut bytes = nup(&[base()]);
        let main = bytes
            .windows(10)
            .position(|window| window == b"main bytes")
            .unwrap();
        bytes[main] = b'M';
        let nup = open(&folder, &bytes);
        let exefs = nup.packages()[0].exefs.unwrap();
        let Some(Node::File(main)) = nup.find(exefs, "main") else {
            panic!("no main");
        };
        let result = nup.read(main);
        if cfg!(debug_assertions) {
            assert!(matches!(result, Err(NupError::Hash { .. })), "{result:?}");
        } else {
            assert_eq!(result.unwrap(), b"Main bytes");
        }
    }

    #[test]
    fn the_superblock_and_the_toc_are_checked() {
        let folder = TestFolder::new();
        let good = nup(&[base()]);
        let reason = |bytes: &[u8]| {
            folder.write("bad.nup", bytes);
            match Nup::open(&folder.0.join("bad.nup")) {
                Err(NupError::Format { reason, .. }) => reason,
                Err(error) => panic!("{error}"),
                Ok(_) => panic!("the NUP opened"),
            }
        };
        let mut bytes = good.clone();
        bytes[3] = 2;
        assert!(reason(&bytes).contains("not \"NUP\\x01\""));
        let mut bytes = good.clone();
        bytes.push(0);
        assert!(reason(&bytes).starts_with("the superblock gives"));
        let mut bytes = good.clone();
        bytes[6] = 2;
        assert!(reason(&bytes).contains("Smac reads version 1"));
        // A folder that holds itself: the first child of the root folder
        // is the root folder. The children come after the records.
        let toc = &good[0x80..];
        let folder_count = u64_at(toc, 8) as usize;
        let file_count = u64_at(toc, 16) as usize;
        let children = 0x80 + 0x30 + 0x40 + 0x18 * folder_count + 0x50 * file_count;
        let mut bytes = good.clone();
        bytes[children..children + 4].copy_from_slice(&0_u32.to_le_bytes());
        if cfg!(debug_assertions) {
            // The TOC no longer has its SHA-256.
            folder.write("cycle.nup", &bytes);
            assert!(matches!(
                Nup::open(&folder.0.join("cycle.nup")),
                Err(NupError::Hash { .. })
            ));
            let toc_size = u64_at(&bytes, 16) as usize;
            let hash = sha256(&bytes[0x80..0x80 + toc_size]);
            bytes[24..56].copy_from_slice(&hash);
        }
        assert_eq!(reason(&bytes), "a folder holds itself");
    }

    #[test]
    fn the_start_of_a_nup_has_its_magic() {
        assert!(is_nup(b"NUP\x01 and more"));
        assert!(!is_nup(b"NRO0"));
        assert!(!is_nup(b"NU"));
    }
}
