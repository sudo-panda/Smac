// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A development aid: `SMAC_GPU_CAPTURE=<folder>` saves each shader
//! program that a draw of the null GPU uses, once, to
//! `<folder>/stage<type>-<address>.bin`, and writes a line to standard error
//! every 10000 draws. A program file holds the bytes from the program
//! address (its header, then its code) up to `PROGRAM_BYTES` or to the first
//! page that is not mapped. The folder is the user's: programs of a game
//! stay with the game's data.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

/// The bytes that a program file holds at most.
pub const PROGRAM_BYTES: usize = 0x10000;

/// The capture of a run.
pub struct Capture {
    folder: PathBuf,
    seen: Mutex<HashSet<(u32, u64)>>,
    /// The render targets of draws and clears so far.
    targets: Mutex<HashSet<String>>,
    draws: AtomicU64,
}

/// The capture of the run, if `SMAC_GPU_CAPTURE` names a folder.
pub fn capture() -> Option<&'static Capture> {
    static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();
    CAPTURE
        .get_or_init(|| {
            let folder = PathBuf::from(std::env::var_os("SMAC_GPU_CAPTURE")?);
            std::fs::create_dir_all(&folder).ok()?;
            Some(Capture {
                folder,
                seen: Mutex::new(HashSet::new()),
                targets: Mutex::new(HashSet::new()),
                draws: AtomicU64::new(0),
            })
        })
        .as_ref()
}

impl Capture {
    /// Counts a draw.
    pub fn draw(&self) {
        let draws = self.draws.fetch_add(1, Ordering::Relaxed) + 1;
        if draws.is_multiple_of(10000) {
            eprintln!("smac: capture: {draws} draws");
        }
    }

    /// Writes a line for a render target (or a clear) that is new: `what`
    /// describes it.
    pub fn target(&self, what: String) {
        let mut targets = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        if targets.len() < 256 && !targets.contains(&what) {
            eprintln!("smac: capture: {what}");
            targets.insert(what);
        }
    }

    /// Saves the program of the stage `stage` at the GPU address `address`
    /// if it is new. `read` copies the bytes at a GPU address and gives
    /// false if they are not mapped.
    pub fn program(&self, stage: u32, address: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) {
        if !self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((stage, address))
        {
            return;
        }
        const PAGE: usize = 0x1000;
        let mut bytes = Vec::new();
        while bytes.len() < PROGRAM_BYTES {
            let mut page = [0; PAGE];
            if !read(address + bytes.len() as u64, &mut page) {
                break;
            }
            bytes.extend_from_slice(&page);
        }
        let path = self.folder.join(format!("stage{stage}-{address:x}.bin"));
        if let Err(error) = std::fs::write(&path, &bytes) {
            eprintln!("smac: capture: {}: {error}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program is saved once, from its address up to the first page that
    /// is not mapped.
    #[test]
    fn a_program_is_saved_once_up_to_the_unmapped_page() {
        let folder = std::env::temp_dir().join(format!("smac-capture-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let capture = Capture {
            folder: folder.clone(),
            seen: Mutex::new(HashSet::new()),
            draws: AtomicU64::new(0),
            targets: Mutex::new(HashSet::new()),
        };
        let mapped = |at: u64, bytes: &mut [u8]| {
            bytes.fill((at >> 12) as u8);
            at < 0x3000
        };
        capture.program(5, 0x1000, mapped);
        capture.program(5, 0x1000, |_, _| panic!("read again"));
        let bytes = std::fs::read(folder.join("stage5-1000.bin")).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(bytes.len(), 0x2000);
        assert_eq!((bytes[0], bytes[0x1fff]), (1, 2));
    }

    /// A target description gives one line, however often it comes.
    #[test]
    fn a_target_is_noted_once() {
        let capture = Capture {
            folder: PathBuf::new(),
            seen: Mutex::new(HashSet::new()),
            draws: AtomicU64::new(0),
            targets: Mutex::new(HashSet::new()),
        };
        for _ in 0..2 {
            capture.target("draw: 1 color targets".to_string());
        }
        capture.target("clear: 1 color targets".to_string());
        assert_eq!(capture.targets.lock().unwrap().len(), 2);
    }
}
