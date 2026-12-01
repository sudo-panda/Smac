// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A RomFS image: the read-only file system of a program, which the
//! program reads through fsp-srv as one storage. Smac builds it from a
//! tree of files (`Tree`), for example the tree of a host folder.
//!
//! The format is that of the RomFS readers in libnx
//! (nx/include/switch/runtime/devices/romfs_dev.h and
//! nx/source/runtime/devices/romfs_dev.c): a 0x50-byte header with the
//! offset and size of each table, the directory and file hash tables, the
//! directory and file tables, and the file data. The layout is that of the
//! RomFS builder of switch-tools (src/romfs.c): the file data at 0x200,
//! each file aligned to 16 bytes, the tables after the file data, and the
//! number of hash buckets.
//!
//! The image is virtual: Smac builds the header and the tables when it
//! builds the image, and reads the bytes of a file from its source when the
//! program reads them.
//!
//! macOS writes Finder data in `.DS_Store` files, and AppleDouble files
//! whose names start with `._` on volumes without extended attributes. A
//! program never has them, so the image leaves them out.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::nup::{FolderId, Node, Nup, NupError};

/// The size of the header.
const HEADER_SIZE: u64 = 0x50;

/// Where the file data starts.
const FILE_DATA_OFFSET: u64 = 0x200;

/// The alignment of each file in the file data.
const FILE_ALIGNMENT: u64 = 0x10;

/// The size of a directory entry and of a file entry before the name.
const DIRECTORY_ENTRY_SIZE: usize = 0x18;
const FILE_ENTRY_SIZE: usize = 0x20;

/// The offset of no entry: the end of a list or an empty hash bucket.
const NONE: u32 = u32::MAX;

/// A RomFS image.
#[derive(Debug)]
pub struct RomFs {
    /// The header and the tables, at 0 and at `tables_offset`.
    header: Vec<u8>,
    tables_offset: u64,
    tables: Vec<u8>,
    /// The files in the order of their data: where each one starts in the
    /// image, its size, and its source.
    files: Vec<(u64, u64, Source)>,
}

/// Where the bytes of a file of an image come from.
#[derive(Clone, Debug)]
pub enum Source {
    /// A host file.
    Host(PathBuf),
    /// A member file of a NUP.
    Nup(Arc<Nup>, crate::nup::FileId),
}

/// The folders and the files of an image, by name, before Smac builds the
/// image. Each folder lists its folders and its files in the byte order of
/// their names.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub folders: BTreeMap<Vec<u8>, Tree>,
    /// Each file: its size, and the source of its bytes.
    pub files: BTreeMap<Vec<u8>, (u64, Source)>,
}

impl Tree {
    /// The tree of the host folder `path`.
    pub fn from_folder(path: &Path) -> Result<Tree, RomFsError> {
        let io_error = |path: &Path| {
            let path = path.to_path_buf();
            move |error| RomFsError::Io { path, error }
        };
        let mut tree = Tree::default();
        for entry in fs::read_dir(path).map_err(io_error(path))? {
            let entry = entry.map_err(io_error(path))?;
            let name = entry.file_name().as_bytes().to_vec();
            if name == b".DS_Store" || name.starts_with(b"._") {
                continue;
            }
            let entry_path = entry.path();
            let metadata = fs::symlink_metadata(&entry_path).map_err(io_error(&entry_path))?;
            if metadata.is_dir() {
                tree.folders.insert(name, Tree::from_folder(&entry_path)?);
            } else if metadata.is_file() {
                let source = Source::Host(entry_path);
                tree.files.insert(name, (metadata.len(), source));
            } else {
                return Err(RomFsError::NotAFileOrFolder(entry_path));
            }
        }
        Ok(tree)
    }

    /// The tree of `folder` of `nup`.
    pub fn from_nup(nup: &Arc<Nup>, folder: FolderId) -> Tree {
        let mut tree = Tree::default();
        for node in nup.entries(folder) {
            match node {
                Node::Folder(child) => {
                    let name = nup.folder_name(child).as_bytes().to_vec();
                    tree.folders.insert(name, Tree::from_nup(nup, child));
                }
                Node::File(file) => {
                    let name = nup.file_name(file).as_bytes().to_vec();
                    let source = Source::Nup(Arc::clone(nup), file);
                    tree.files.insert(name, (nup.file_size(file), source));
                }
            }
        }
        tree
    }

    /// Lays `overlay` over this tree: each file of `overlay` takes the place
    /// of the file with its path, and the folders with the same path merge.
    /// A file and a folder with the same name stay side by side, as files
    /// and folders have separate tables in an image. This is how an update
    /// changes the RomFS of its base program in Eglantine
    /// (src/core/loader/nup.cpp, ReadRomFS, and
    /// src/core/file_sys/nup_container.cpp, MergeShadowDirs).
    pub fn overlay(&mut self, overlay: Tree) {
        for (name, folder) in overlay.folders {
            self.folders.entry(name).or_default().overlay(folder);
        }
        self.files.extend(overlay.files);
    }
}

/// Why a RomFS image cannot be built or read.
#[derive(Debug)]
pub enum RomFsError {
    Io {
        path: PathBuf,
        error: io::Error,
    },
    /// An entry that is not a file or a folder, such as a symbolic link.
    NotAFileOrFolder(PathBuf),
    /// The tables are larger than 4 GiB, past the 32-bit entry offsets.
    TooManyEntries,
    /// A file is shorter than when the image was built.
    FileChanged(PathBuf),
    Nup(NupError),
}

impl fmt::Display for RomFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RomFsError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            RomFsError::NotAFileOrFolder(path) => write!(
                f,
                "{} is not a file or a folder, so it cannot be in a RomFS",
                path.display()
            ),
            RomFsError::TooManyEntries => write!(f, "the RomFS tables pass 4 GiB"),
            RomFsError::FileChanged(path) => write!(
                f,
                "{} is shorter than when Smac built the RomFS",
                path.display()
            ),
            RomFsError::Nup(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for RomFsError {}

/// A folder of the image while the builder collects it.
struct Folder {
    name: Vec<u8>,
    parent: usize,
    folders: Vec<usize>,
    files: Vec<usize>,
}

/// A file of the image while the builder collects it.
struct File {
    name: Vec<u8>,
    parent: usize,
    size: u64,
    source: Source,
}

impl RomFs {
    /// The image of the host folder `folder`.
    pub fn build(folder: &Path) -> Result<RomFs, RomFsError> {
        RomFs::from_tree(&Tree::from_folder(folder)?)
    }

    /// The image of `tree`.
    pub fn from_tree(tree: &Tree) -> Result<RomFs, RomFsError> {
        let mut folders = vec![Folder {
            name: Vec::new(),
            parent: 0,
            folders: Vec::new(),
            files: Vec::new(),
        }];
        let mut files = Vec::new();
        collect(tree, 0, &mut folders, &mut files);

        // The folders and the files in depth-first order: each folder, then
        // the folders in it.
        let mut order = Vec::new();
        let mut stack = vec![0];
        while let Some(index) = stack.pop() {
            order.push(index);
            stack.extend(folders[index].folders.iter().rev());
        }
        let file_order: Vec<usize> = order
            .iter()
            .flat_map(|&folder| folders[folder].files.iter().copied())
            .collect();

        let mut folder_offsets = vec![0; folders.len()];
        let mut offset = 0;
        for &index in &order {
            folder_offsets[index] = offset;
            offset += entry_size(DIRECTORY_ENTRY_SIZE, &folders[index].name);
        }
        let folder_table_size = offset;
        let mut file_offsets = vec![0; files.len()];
        let mut data_offsets = vec![0; files.len()];
        let mut offset = 0;
        let mut data_size: u64 = 0;
        for &index in &file_order {
            file_offsets[index] = offset;
            offset += entry_size(FILE_ENTRY_SIZE, &files[index].name);
            data_size = data_size.next_multiple_of(FILE_ALIGNMENT);
            data_offsets[index] = data_size;
            data_size += files[index].size;
        }
        let file_table_size = offset;

        let folder_buckets = bucket_count(folders.len());
        let file_buckets = bucket_count(files.len());
        let mut folder_hashes = vec![NONE; folder_buckets];
        let mut file_hashes = vec![NONE; file_buckets];
        let offset_of = |offsets: &[usize], index: usize| {
            u32::try_from(offsets[index]).map_err(|_| RomFsError::TooManyEntries)
        };
        let index_offset = |offsets: &[usize], list: &[usize]| match list.first() {
            Some(&first) => offset_of(offsets, first),
            None => Ok(NONE),
        };

        // The next folder and the next file in the same folder.
        let mut next_folder = vec![None; folders.len()];
        let mut next_file = vec![None; files.len()];
        for folder in &folders {
            for pair in folder.folders.windows(2) {
                next_folder[pair[0]] = Some(pair[1]);
            }
            for pair in folder.files.windows(2) {
                next_file[pair[0]] = Some(pair[1]);
            }
        }

        let mut folder_table = Vec::with_capacity(folder_table_size);
        for &index in &order {
            let folder = &folders[index];
            let offset = offset_of(&folder_offsets, index)?;
            let parent = offset_of(&folder_offsets, folder.parent)?;
            let sibling =
                next_folder[index].map_or(Ok(NONE), |next| offset_of(&folder_offsets, next))?;
            let bucket = hash(parent, &folder.name) as usize % folder_buckets;
            let next_hash = std::mem::replace(&mut folder_hashes[bucket], offset);
            for word in [
                parent,
                sibling,
                index_offset(&folder_offsets, &folder.folders)?,
                index_offset(&file_offsets, &folder.files)?,
                next_hash,
                folder.name.len() as u32,
            ] {
                folder_table.extend_from_slice(&word.to_le_bytes());
            }
            push_name(&mut folder_table, &folder.name);
        }

        let mut file_table = Vec::with_capacity(file_table_size);
        for &index in &file_order {
            let file = &files[index];
            let offset = offset_of(&file_offsets, index)?;
            let parent = offset_of(&folder_offsets, file.parent)?;
            let sibling =
                next_file[index].map_or(Ok(NONE), |next| offset_of(&file_offsets, next))?;
            let bucket = hash(parent, &file.name) as usize % file_buckets;
            let next_hash = std::mem::replace(&mut file_hashes[bucket], offset);
            file_table.extend_from_slice(&parent.to_le_bytes());
            file_table.extend_from_slice(&sibling.to_le_bytes());
            file_table.extend_from_slice(&data_offsets[index].to_le_bytes());
            file_table.extend_from_slice(&file.size.to_le_bytes());
            file_table.extend_from_slice(&next_hash.to_le_bytes());
            file_table.extend_from_slice(&(file.name.len() as u32).to_le_bytes());
            push_name(&mut file_table, &file.name);
        }

        // The tables after the file data: the folder hash table, the
        // folder table, the file hash table and the file table.
        let tables_offset = (FILE_DATA_OFFSET + data_size).next_multiple_of(4);
        let mut tables = Vec::new();
        let mut ranges = Vec::new();
        for table in [
            words(&folder_hashes),
            folder_table,
            words(&file_hashes),
            file_table,
        ] {
            ranges.push((tables_offset + tables.len() as u64, table.len() as u64));
            tables.extend_from_slice(&table);
        }
        let mut header = Vec::new();
        header.extend_from_slice(&HEADER_SIZE.to_le_bytes());
        for (offset, size) in ranges {
            header.extend_from_slice(&offset.to_le_bytes());
            header.extend_from_slice(&size.to_le_bytes());
        }
        header.extend_from_slice(&FILE_DATA_OFFSET.to_le_bytes());

        let mut image_files: Vec<(u64, u64, Source)> = file_order
            .iter()
            .map(|&index| {
                (
                    FILE_DATA_OFFSET + data_offsets[index],
                    files[index].size,
                    files[index].source.clone(),
                )
            })
            .collect();
        image_files.retain(|&(_, size, _)| size != 0);
        Ok(RomFs {
            header,
            tables_offset,
            tables,
            files: image_files,
        })
    }

    /// The size of the image.
    pub fn size(&self) -> u64 {
        self.tables_offset + self.tables.len() as u64
    }

    /// Reads the bytes of the image at `offset` into `buffer`. The bytes
    /// past the end of the image are zero.
    pub fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), RomFsError> {
        buffer.fill(0);
        let end = offset.saturating_add(buffer.len() as u64);
        copy_part(&self.header, 0, offset, buffer);
        copy_part(&self.tables, self.tables_offset, offset, buffer);
        let first = self
            .files
            .partition_point(|&(start, size, _)| start + size <= offset);
        for (start, size, source) in &self.files[first..] {
            if *start >= end {
                break;
            }
            let from = offset.max(*start);
            let to = end.min(start + size);
            let part = &mut buffer[(from - offset) as usize..(to - offset) as usize];
            match source {
                Source::Host(path) => read_file(path, from - start, part)?,
                Source::Nup(nup, file) => nup
                    .read_at(*file, from - start, part)
                    .map_err(RomFsError::Nup)?,
            }
        }
        Ok(())
    }
}

/// Adds the folders and the files of `tree` to `folders` and `files`, in
/// folder `parent`.
fn collect(tree: &Tree, parent: usize, folders: &mut Vec<Folder>, files: &mut Vec<File>) {
    for (name, folder) in &tree.folders {
        let index = folders.len();
        folders.push(Folder {
            name: name.clone(),
            parent,
            folders: Vec::new(),
            files: Vec::new(),
        });
        folders[parent].folders.push(index);
        collect(folder, index, folders, files);
    }
    for (name, (size, source)) in &tree.files {
        folders[parent].files.push(files.len());
        files.push(File {
            name: name.clone(),
            parent,
            size: *size,
            source: source.clone(),
        });
    }
}

/// The size of an entry with `name`: the fixed part, then the name padded
/// to 4 bytes.
fn entry_size(fixed: usize, name: &[u8]) -> usize {
    fixed + name.len().next_multiple_of(4)
}

fn push_name(table: &mut Vec<u8>, name: &[u8]) {
    table.extend_from_slice(name);
    table.resize(table.len() + name.len().next_multiple_of(4) - name.len(), 0);
}

/// The hash of an entry with `name` in the folder at `parent`: calcHash in
/// libnx romfs_dev.c, before the modulo.
fn hash(parent: u32, name: &[u8]) -> u32 {
    name.iter().fold(parent ^ 123_456_789, |hash, &byte| {
        hash.rotate_right(5) ^ u32::from(byte)
    })
}

/// The number of hash buckets for `count` entries, as switch-tools
/// (romfs_get_hash_table_count) gives it: 3 for fewer than 3, the count
/// made odd for fewer than 19, else the first count from it that 2, 3, 5,
/// 7, 11, 13 and 17 do not divide.
fn bucket_count(count: usize) -> usize {
    if count < 3 {
        return 3;
    }
    if count < 19 {
        return count | 1;
    }
    (count..)
        .find(|n| [2, 3, 5, 7, 11, 13, 17].iter().all(|p| n % p != 0))
        .unwrap()
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// Copies the part of `bytes`, which is at `start` in the image, that
/// overlaps the `buffer` at `offset`.
fn copy_part(bytes: &[u8], start: u64, offset: u64, buffer: &mut [u8]) {
    let end = offset.saturating_add(buffer.len() as u64);
    let from = offset.max(start);
    let to = end.min(start + bytes.len() as u64);
    if from < to {
        buffer[(from - offset) as usize..(to - offset) as usize]
            .copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
    }
}

/// Reads the bytes of the host file at `path` from `offset` into `buffer`.
fn read_file(path: &Path, offset: u64, buffer: &mut [u8]) -> Result<(), RomFsError> {
    let io_error = |error| RomFsError::Io {
        path: path.to_path_buf(),
        error,
    };
    let mut file = fs::File::open(path).map_err(io_error)?;
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    file.read_exact(buffer).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            RomFsError::FileChanged(path.to_path_buf())
        } else {
            io_error(error)
        }
    })
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A new empty folder for a test, in the temporary folder of the host.
    /// The test removes it at its end.
    pub struct TestFolder(pub PathBuf);

    impl TestFolder {
        pub fn new() -> TestFolder {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "smac-romfs-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            TestFolder(path)
        }

        pub fn write(&self, name: &str, bytes: &[u8]) {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
    }

    impl Default for TestFolder {
        fn default() -> TestFolder {
            TestFolder::new()
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A reader of RomFS images that looks up paths as libnx romfs_dev.c
    /// does: through the hash tables, from the root folder at offset 0.
    pub struct Reader {
        image: Vec<u8>,
    }

    impl Reader {
        pub fn new(image: Vec<u8>) -> Reader {
            Reader { image }
        }

        fn u32_at(&self, offset: u64) -> u32 {
            let offset = offset as usize;
            u32::from_le_bytes(self.image[offset..offset + 4].try_into().unwrap())
        }

        fn u64_at(&self, offset: u64) -> u64 {
            let offset = offset as usize;
            u64::from_le_bytes(self.image[offset..offset + 8].try_into().unwrap())
        }

        /// The offset and size of header table `n`: 0 and 1 for the folder
        /// hash table and table, 2 and 3 for the file hash table and table.
        fn table(&self, n: u64) -> (u64, u64) {
            (self.u64_at(8 + 16 * n), self.u64_at(16 + 16 * n))
        }

        fn name(&self, entry: u64, fixed: u64) -> Vec<u8> {
            let size = self.u32_at(entry + fixed - 4) as usize;
            let start = (entry + fixed) as usize;
            self.image[start..start + size].to_vec()
        }

        /// The entry offset of `name` in the folder at `parent`, from
        /// table `table` (0 for folders, 2 for files).
        fn find(&self, table: u64, parent: u32, name: &[u8]) -> Option<u32> {
            let (hashes, hashes_size) = self.table(table);
            let (entries, _) = self.table(table + 1);
            let fixed = if table == 0 { 0x18 } else { 0x20 };
            let next_hash = fixed - 8;
            let buckets = (hashes_size / 4) as u32;
            let mut offset = self.u32_at(hashes + 4 * u64::from(hash(parent, name) % buckets));
            while offset != NONE {
                let entry = entries + u64::from(offset);
                if self.u32_at(entry) == parent && self.name(entry, fixed) == name {
                    return Some(offset);
                }
                offset = self.u32_at(entry + next_hash);
            }
            None
        }

        /// The bytes of the file at `path`, such as "a/b.txt".
        pub fn file(&self, path: &str) -> Option<Vec<u8>> {
            let mut parent = 0;
            let mut parts: Vec<&str> = path.split('/').collect();
            let name = parts.pop().unwrap();
            for folder in parts {
                parent = self.find(0, parent, folder.as_bytes())?;
            }
            let entry = self.table(3).0 + u64::from(self.find(2, parent, name.as_bytes())?);
            let data = self.u64_at(72) + self.u64_at(entry + 8);
            let size = self.u64_at(entry + 16);
            Some(self.image[data as usize..(data + size) as usize].to_vec())
        }

        /// All the files, by path, with the folders and files lists of
        /// the folder table: depth first from the root.
        pub fn tree(&self) -> BTreeMap<String, Vec<u8>> {
            let mut files = BTreeMap::new();
            self.visit(0, String::new(), &mut files);
            files
        }

        fn visit(&self, folder: u32, prefix: String, files: &mut BTreeMap<String, Vec<u8>>) {
            let (folders, _) = self.table(1);
            let (file_table, _) = self.table(3);
            let entry = folders + u64::from(folder);
            let mut file = self.u32_at(entry + 12);
            while file != NONE {
                let file_entry = file_table + u64::from(file);
                let name = String::from_utf8(self.name(file_entry, 0x20)).unwrap();
                let path = format!("{prefix}{name}");
                files.insert(path.clone(), self.file(&path).unwrap());
                file = self.u32_at(file_entry + 4);
            }
            let mut child = self.u32_at(entry + 8);
            while child != NONE {
                let child_entry = folders + u64::from(child);
                let name = String::from_utf8(self.name(child_entry, 0x18)).unwrap();
                self.visit(child, format!("{prefix}{name}/"), files);
                child = self.u32_at(child_entry + 4);
            }
        }
    }

    fn image(romfs: &RomFs) -> Vec<u8> {
        let mut image = vec![0; romfs.size() as usize];
        romfs.read(0, &mut image).unwrap();
        image
    }

    /// All the files of the image of `tree`, by path.
    pub fn files(tree: &Tree) -> BTreeMap<String, Vec<u8>> {
        Reader::new(image(&RomFs::from_tree(tree).unwrap())).tree()
    }

    /// Three files in three folders, with names of other lengths.
    fn folder() -> TestFolder {
        let folder = TestFolder::new();
        folder.write("hello.txt", b"Hello, RomFS.\n");
        folder.write("a/one", b"1");
        folder.write("a/b/twenty.bin", &[20; 20]);
        folder.write("a/empty", b"");
        folder
    }

    #[test]
    fn the_header_gives_the_tables_after_the_file_data() {
        let folder = folder();
        let romfs = RomFs::build(&folder.0).unwrap();
        let image = image(&romfs);
        let word =
            |offset: usize| u64::from_le_bytes(image[offset..offset + 8].try_into().unwrap());
        assert_eq!(word(0), 0x50);
        assert_eq!(word(72), 0x200);
        // The tables are next to each other, from the 4-byte aligned end
        // of the file data, to the end of the image.
        let mut end = word(8);
        assert!(end >= 0x200 + 1 + 20 + 14);
        assert!(end.is_multiple_of(4));
        for table in 0..4 {
            assert_eq!(word(8 + 16 * table), end);
            end += word(16 + 16 * table);
        }
        assert_eq!(end, romfs.size());
        // 3 folders and 4 files: 3 and 5 buckets.
        assert_eq!((word(16), word(48)), (12, 20));
    }

    #[test]
    fn a_reader_finds_each_file_through_the_hash_tables() {
        let folder = folder();
        let reader = Reader::new(image(&RomFs::build(&folder.0).unwrap()));
        assert_eq!(reader.file("hello.txt").unwrap(), b"Hello, RomFS.\n");
        assert_eq!(reader.file("a/one").unwrap(), b"1");
        assert_eq!(reader.file("a/b/twenty.bin").unwrap(), [20; 20]);
        assert_eq!(reader.file("a/empty").unwrap(), b"");
        assert_eq!(reader.file("a/two"), None);
        assert_eq!(reader.file("b/one"), None);
        let paths: Vec<String> = reader.tree().into_keys().collect();
        assert_eq!(paths, ["a/b/twenty.bin", "a/empty", "a/one", "hello.txt"]);
    }

    #[test]
    fn file_data_is_aligned_to_16_bytes() {
        let folder = folder();
        let romfs = RomFs::build(&folder.0).unwrap();
        let starts: Vec<u64> = romfs.files.iter().map(|&(start, ..)| start).collect();
        // The files of each folder before the folders in it: hello.txt,
        // a/one (a/empty has no data), then a/b/twenty.bin.
        assert_eq!(starts, [0x200, 0x210, 0x220]);
    }

    #[test]
    fn reads_can_start_and_end_anywhere() {
        let folder = folder();
        let romfs = RomFs::build(&folder.0).unwrap();
        let image = image(&romfs);
        for (offset, len) in [(0, 0x60), (0x1fe, 0x30), (0x225, 0x20), (0x230, 3)] {
            let mut buffer = vec![0xff; len];
            romfs.read(offset, &mut buffer).unwrap();
            assert_eq!(
                buffer,
                image[offset as usize..offset as usize + len],
                "{offset:#x}"
            );
        }
        // Past the end, the bytes are zero.
        let mut buffer = [0xff; 8];
        romfs.read(romfs.size() - 4, &mut buffer).unwrap();
        assert_eq!(buffer[4..], [0; 4]);
    }

    #[test]
    fn an_empty_folder_has_a_root_folder() {
        let folder = TestFolder::new();
        let romfs = RomFs::build(&folder.0).unwrap();
        let reader = Reader::new(image(&romfs));
        assert!(reader.tree().is_empty());
        // The root folder entry: no parent, sibling, folder or file.
        let image = image(&romfs);
        let root = u64::from_le_bytes(image[24..32].try_into().unwrap()) as usize;
        let words: Vec<u32> = image[root..root + 0x18]
            .chunks(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect();
        assert_eq!(words[..4], [0, NONE, NONE, NONE]);
        assert_eq!(words[5], 0);
    }

    #[test]
    fn macos_finder_files_are_left_out() {
        let folder = TestFolder::new();
        folder.write(".DS_Store", b"finder");
        folder.write("._hello.txt", b"appledouble");
        folder.write("hello.txt", b"hello");
        let reader = Reader::new(image(&RomFs::build(&folder.0).unwrap()));
        let paths: Vec<String> = reader.tree().into_keys().collect();
        assert_eq!(paths, ["hello.txt"]);
    }

    #[test]
    fn errors_name_the_path() {
        let folder = TestFolder::new();
        std::os::unix::fs::symlink("hello.txt", folder.0.join("link")).unwrap();
        let error = RomFs::build(&folder.0).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "{} is not a file or a folder, so it cannot be in a RomFS",
                folder.0.join("link").display()
            )
        );
        folder.write("hello.txt", b"hello");
        fs::remove_file(folder.0.join("link")).unwrap();
        let romfs = RomFs::build(&folder.0).unwrap();
        fs::write(folder.0.join("hello.txt"), b"hi").unwrap();
        let mut buffer = [0; 5];
        let error = romfs.read(0x200, &mut buffer).unwrap_err();
        assert!(matches!(error, RomFsError::FileChanged(_)), "{error}");
        assert!(matches!(
            RomFs::build(&folder.0.join("missing")),
            Err(RomFsError::Io { .. })
        ));
    }

    #[test]
    fn bucket_counts_follow_switch_tools() {
        let counts: Vec<usize> = [0, 2, 3, 4, 18, 19, 20, 100]
            .into_iter()
            .map(bucket_count)
            .collect();
        // 19 is prime; 20 to 22 have a small factor, 23 does not; 101 is
        // prime.
        assert_eq!(counts, [3, 3, 3, 5, 19, 19, 23, 101]);
    }

    /// The RomFS builder of switch-tools makes an image of the same folder
    /// in which the reader finds the same files. A unit test cannot use
    /// the test helpers in tests/common, so this test runs the installed
    /// build_romfs without their check of the versions in pins.toml.
    #[test]
    fn needs_devkitpro_build_romfs_gives_the_same_files() {
        let folder = folder();
        let devkitpro = std::env::var_os("DEVKITPRO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/opt/devkitpro"));
        let output = TestFolder::new();
        let image_path = output.0.join("image.romfs");
        let status = std::process::Command::new(devkitpro.join("tools/bin/build_romfs"))
            .arg(&folder.0)
            .arg(&image_path)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("cannot run build_romfs");
        assert!(status.success());
        let theirs = Reader::new(fs::read(&image_path).unwrap()).tree();
        let ours = Reader::new(image(&RomFs::build(&folder.0).unwrap())).tree();
        assert_eq!(theirs.len(), 4);
        assert_eq!(theirs, ours);
    }

    fn text(files: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(path, bytes)| (path.to_string(), bytes.as_bytes().to_vec()))
            .collect()
    }

    /// The files of a NUP folder are read from their members, raw or zstd.
    #[test]
    fn a_tree_of_a_nup_reads_its_members() {
        use crate::nup::writer::{BASE, TestFile, TestPackage};
        let folder = TestFolder::new();
        let package = TestPackage {
            kind: BASE,
            version: 0,
            files: vec![
                TestFile::new("romfs/raw.txt", b"raw member", false),
                TestFile::new("romfs/a/zstd.txt", b"zstd member", true),
                TestFile::new("romfs/a/empty", b"", false),
                TestFile::new("exefs/main", b"not in the RomFS", false),
            ],
        };
        folder.write("test.nup", &crate::nup::tests::nup(&[package]));
        let nup = Arc::new(Nup::open(&folder.0.join("test.nup")).unwrap());
        let tree = Tree::from_nup(&nup, nup.packages()[0].romfs.unwrap());
        let expected = text(&[
            ("a/empty", ""),
            ("a/zstd.txt", "zstd member"),
            ("raw.txt", "raw member"),
        ]);
        assert_eq!(files(&tree), expected);
    }

    /// The files of the overlay take the place of those with their paths,
    /// and folders merge. A file and a folder with the same name stay.
    #[test]
    fn an_overlay_replaces_files_and_merges_folders() {
        let base = TestFolder::new();
        base.write("same", b"base same");
        base.write("changed", b"base changed");
        base.write("a/kept", b"base kept");
        base.write("a/b/changed", b"base deep");
        base.write("both", b"base file");
        let update = TestFolder::new();
        update.write("changed", b"update changed");
        update.write("added", b"update added");
        update.write("a/b/changed", b"update deep");
        update.write("a/c/added", b"update new folder");
        update.write("both/file", b"update folder");
        let mut tree = Tree::from_folder(&base.0).unwrap();
        tree.overlay(Tree::from_folder(&update.0).unwrap());
        let expected = text(&[
            ("a/b/changed", "update deep"),
            ("a/c/added", "update new folder"),
            ("a/kept", "base kept"),
            ("added", "update added"),
            ("both", "base file"),
            ("both/file", "update folder"),
            ("changed", "update changed"),
            ("same", "base same"),
        ]);
        assert_eq!(files(&tree), expected);
    }

    #[test]
    fn the_hash_is_that_of_libnx() {
        // calcHash(0, "a") before the modulo: 123456789 rotated right by
        // 5, then XOR 'a'.
        assert_eq!(hash(0, b"a"), 123_456_789_u32.rotate_right(5) ^ 0x61);
        assert_eq!(hash(0x18, b""), 0x18 ^ 123_456_789);
    }
}
