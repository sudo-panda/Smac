// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A writer of NUP files for tests, with the layout that Eglantine reads
//! (see `smac::nup`). The unit tests of `smac::nup` also use this file.

use sha2::{Digest, Sha256};

/// A file of a test package.
pub struct TestFile {
    /// The path from the root folder of the package, such as "exefs/main".
    pub path: String,
    pub bytes: Vec<u8>,
    /// Stores the file as a zstd frame.
    pub zstd: bool,
}

impl TestFile {
    pub fn new(path: &str, bytes: &[u8], zstd: bool) -> TestFile {
        TestFile {
            path: path.to_string(),
            bytes: bytes.to_vec(),
            zstd,
        }
    }
}

/// The kind of a test package, as the package record stores it.
pub const BASE: u8 = 0;
pub const UPDATE: u8 = 1;

/// A test package.
pub struct TestPackage {
    pub kind: u8,
    pub version: u32,
    pub files: Vec<TestFile>,
}

/// The title ID of each test package.
pub const TITLE_ID: u64 = 0x0100_0000_0000_1234;

/// A zstd frame of `bytes` in raw blocks: blocks that hold their bytes
/// as they are (RFC 8878, 3.1.1 to 3.1.1.2). The frame header gives the
/// content size in 8 bytes and sets Single_Segment_Flag, so it has no
/// window descriptor and blocks hold up to 128 KiB.
pub fn raw_block_frame(bytes: &[u8]) -> Vec<u8> {
    const BLOCK_SIZE_MAX: usize = 128 << 10;
    // Frame_Content_Size_Flag 3 (bits 7-6), Single_Segment_Flag (bit 5).
    const DESCRIPTOR: u8 = 0xe0;
    let mut frame = 0xfd2f_b528_u32.to_le_bytes().to_vec();
    frame.push(DESCRIPTOR);
    frame.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    let blocks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(BLOCK_SIZE_MAX).collect()
    };
    for (i, block) in blocks.iter().enumerate() {
        // Last_Block (bit 0), Block_Type 0 = Raw_Block (bits 2-1),
        // Block_Size (bits 23-3).
        let last = u32::from(i == blocks.len() - 1);
        let header = (block.len() as u32) << 3 | last;
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(block);
    }
    frame
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// A folder of the NUP while the writer collects it.
struct Folder {
    name: String,
    /// Folder indices, then the files with the folder count added.
    folders: Vec<u32>,
    files: Vec<u32>,
}

/// The bytes of a NUP with `packages`. A file with `zstd` is stored as the
/// frame that `compress` gives for it.
pub fn nup(packages: &[TestPackage], compress: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut folders: Vec<Folder> = Vec::new();
    let mut files: Vec<(String, &TestFile)> = Vec::new();
    let mut roots = Vec::new();
    for package in packages {
        let root = folders.len();
        folders.push(Folder {
            name: String::new(),
            folders: Vec::new(),
            files: Vec::new(),
        });
        roots.push(root);
        for file in &package.files {
            let mut folder = root;
            let parts: Vec<&str> = file.path.split('/').collect();
            let (name, path) = parts.split_last().unwrap();
            for part in path {
                let existing = folders[folder]
                    .folders
                    .iter()
                    .map(|&child| child as usize)
                    .find(|&child| folders[child].name == *part);
                folder = existing.unwrap_or_else(|| {
                    folders.push(Folder {
                        name: part.to_string(),
                        folders: Vec::new(),
                        files: Vec::new(),
                    });
                    let child = folders.len() - 1;
                    folders[folder].folders.push(child as u32);
                    child
                });
            }
            folders[folder].files.push(files.len() as u32);
            files.push((name.to_string(), file));
        }
    }
    let folder_count = folders.len() as u32;

    let mut pool = Vec::new();
    let mut add_name = |name: &str| {
        let offset = pool.len() as u32;
        pool.extend_from_slice(name.as_bytes());
        (offset, name.len() as u32)
    };
    let folder_names: Vec<(u32, u32)> = folders.iter().map(|f| add_name(&f.name)).collect();
    let file_names: Vec<(u32, u32)> = files.iter().map(|(name, _)| add_name(name)).collect();
    let mut children = Vec::new();
    let mut firsts = Vec::new();
    for folder in &folders {
        firsts.push(children.len() as u32);
        children.extend_from_slice(&folder.folders);
        children.extend(folder.files.iter().map(|file| folder_count + file));
    }

    let records = 0x30 + 0x40 * packages.len() + 0x18 * folders.len() + 0x50 * files.len();
    let pool_offset = records + 4 * children.len();
    let toc_size = pool_offset + pool.len();
    let blob_offset = (0x80 + toc_size).next_multiple_of(0x10);
    let mut blob = Vec::new();
    let mut extents = Vec::new();
    for (_, file) in &files {
        if file.bytes.is_empty() {
            extents.push((0_u64, 0_u64));
            continue;
        }
        let stored = if file.zstd {
            compress(&file.bytes)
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
    toc[8..16].copy_from_slice(&u64::from(folder_count).to_le_bytes());
    toc[16..24].copy_from_slice(&(files.len() as u64).to_le_bytes());
    toc[24..32].copy_from_slice(&(pool_offset as u64).to_le_bytes());
    toc[32..40].copy_from_slice(&(pool.len() as u64).to_le_bytes());
    for (package, &root) in packages.iter().zip(&roots) {
        let named = |name: &str| {
            folders[root]
                .folders
                .iter()
                .find(|&&child| folders[child as usize].name == name)
                .copied()
                .unwrap_or(u32::MAX)
        };
        let mut record = vec![0; 0x40];
        record[0..8].copy_from_slice(&TITLE_ID.to_le_bytes());
        record[8..12].copy_from_slice(&(root as u32).to_le_bytes());
        record[12..16].copy_from_slice(&named("exefs").to_le_bytes());
        record[16..20].copy_from_slice(&named("romfs").to_le_bytes());
        record[0x14..0x18].copy_from_slice(&package.version.to_le_bytes());
        record[0x18] = package.kind;
        toc.extend_from_slice(&record);
    }
    for (i, folder) in folders.iter().enumerate() {
        let mut record = vec![0; 0x18];
        let (offset, length) = folder_names[i];
        let count = folder.folders.len() + folder.files.len();
        record[0..4].copy_from_slice(&offset.to_le_bytes());
        record[4..8].copy_from_slice(&length.to_le_bytes());
        record[8..12].copy_from_slice(&firsts[i].to_le_bytes());
        record[12..16].copy_from_slice(&(count as u32).to_le_bytes());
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
