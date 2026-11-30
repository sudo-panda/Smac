// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the memory image of a new process from an executable.
//!
//! An NRO starts with the homebrew entry ABI (Switchbrew Homebrew_ABI
//! page, and libnx nx/source/runtime/switch_crt0.s and
//! nx/include/switch/runtime/env.h): X0 points to the loader config, X1 is
//! all ones, and X30 is the address that the program returns to when it
//! ends.

use crate::layout::{CODE_START, HEAP_REGION, KERNEL_MAP_REGION, Region, STACK_REGION};
use crate::memory_map::MemoryState;
use crate::mmu::{Access, GRANULE};
use crate::nro::Nro;
use crate::version::HORIZON_VERSION;

/// Memory that the loader maps: `size` bytes at `va`. The first bytes are
/// `bytes`, and the rest are zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub va: u64,
    pub size: u64,
    pub access: Access,
    /// The memory state that the kernel gives the pages.
    pub state: MemoryState,
    pub bytes: Vec<u8>,
}

/// The registers of the main thread when it starts at EL0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub pc: u64,
    pub x0: u64,
    pub x1: u64,
    pub x30: u64,
    pub sp: u64,
    pub tpidrro_el0: u64,
}

/// A new process: its memory, and the entry state of its main thread.
#[derive(Clone, Debug)]
pub struct Image {
    pub mappings: Vec<Mapping>,
    pub entry: Entry,
}

/// The size of the main thread stack, at the start of the stack region.
pub const STACK_SIZE: u64 = 1 << 20;

/// The size of the heap that the loader gives the program, at the start of
/// the heap region.
pub const HEAP_SIZE: u64 = 256 << 20;

/// The size of a thread-local region (Switchbrew Thread_Local_Region page).
pub const TLS_SIZE: u64 = 0x200;

/// The thread-local regions of the process, at the start of the kernel map
/// region: 256 regions of `TLS_SIZE` bytes. The first one is reserved for
/// user-mode exception handling (Switchbrew Thread_Local_Region page), so
/// 255 threads can have one.
pub const THREAD_LOCAL_AREA: Region = Region {
    start: KERNEL_MAP_REGION.start,
    size: 256 * TLS_SIZE,
};

/// The thread-local region of the main thread: the first one after the
/// reserved one. TPIDRRO_EL0 points to it.
pub const MAIN_THREAD_TLS: u64 = THREAD_LOCAL_AREA.start + TLS_SIZE;

/// The priority of the main thread: 0x2c, the priority of the main thread
/// of the Hydra homebrew loader (homebrew_loader.cpp, HomebrewThread).
pub const MAIN_THREAD_PRIORITY: u8 = 0x2c;

/// The handle that the loader gives for the main thread: the first handle
/// of the kernel handle table.
pub const MAIN_THREAD_HANDLE: u64 = 1;

// Loader config keys and flags, from the Switchbrew Homebrew_ABI page.
const KEY_END_OF_LIST: u32 = 0;
const KEY_MAIN_THREAD_HANDLE: u32 = 1;
const KEY_OVERRIDE_HEAP: u32 = 3;
const KEY_APPLET_TYPE: u32 = 7;
const KEY_HOS_VERSION: u32 = 16;
const FLAG_IS_MANDATORY: u32 = 1 << 0;
const APPLET_TYPE_APPLICATION: u64 = 0;

/// The loader information text in the EndOfList entry.
const LOADER_INFO: &[u8] = b"Smac";

/// Smac's SVC for the return to the loader, with the result code in W0.
/// The program returns to `svc #0x8000` in the loader page when it ends.
/// No Horizon SVC has this number: their numbers fit in 8 bits, and the
/// highest on the Switchbrew SVC page is 0x88.
pub const SVC_RETURN_TO_LOADER: u16 = 0x8000;

/// `svc #0x8000`. Clang assembled the same word.
const RETURN_TO_LOADER: u32 = 0xd410_0001;

// Offsets in the loader page.
const RETURN_OFFSET: usize = 0;
const INFO_OFFSET: usize = 0x10;
const CONFIG_OFFSET: usize = 0x100;

/// The size of a loader config entry: u32 key, u32 flags, u64 values[2].
const CONFIG_ENTRY_SIZE: usize = 24;

/// The image of a process that runs `nro`:
///
/// - the text, read-only and data segments at `CODE_START`, with EL0
///   read and execute, read, and read and write access, and the BSS after
///   the data;
/// - the loader page after the BSS: the return address, the loader
///   information text and the loader config, with EL0 read and execute
///   access;
/// - the stack, the heap and the thread-local storage, with EL0 read and
///   write access.
pub fn nro_image(nro: &Nro) -> Image {
    let mut mappings = Vec::new();
    let segments = [
        (
            nro.text,
            Access::UserReadExecute,
            MemoryState::CODE,
            nro.text.size,
        ),
        (nro.ro, Access::UserReadOnly, MemoryState::CODE, nro.ro.size),
        (
            nro.data,
            Access::UserReadWrite,
            MemoryState::CODE_DATA,
            (nro.data.size + nro.bss_size).next_multiple_of(GRANULE),
        ),
    ];
    for (segment, access, state, size) in segments {
        if size != 0 {
            mappings.push(Mapping {
                va: CODE_START + segment.offset,
                size,
                access,
                state,
                bytes: nro.bytes(segment).to_vec(),
            });
        }
    }
    let loader_page = CODE_START + nro.data.offset + segments[2].3;
    mappings.push(Mapping {
        va: loader_page,
        size: GRANULE,
        access: Access::UserReadExecute,
        state: MemoryState::CODE,
        bytes: loader_page_bytes(loader_page),
    });
    for (va, size, state) in [
        (STACK_REGION.start, STACK_SIZE, MemoryState::STACK),
        (HEAP_REGION.start, HEAP_SIZE, MemoryState::NORMAL),
        (
            THREAD_LOCAL_AREA.start,
            THREAD_LOCAL_AREA.size,
            MemoryState::THREAD_LOCAL,
        ),
    ] {
        mappings.push(Mapping {
            va,
            size,
            access: Access::UserReadWrite,
            state,
            bytes: Vec::new(),
        });
    }
    Image {
        mappings,
        entry: Entry {
            pc: CODE_START,
            x0: loader_page + CONFIG_OFFSET as u64,
            x1: u64::MAX,
            x30: loader_page + RETURN_OFFSET as u64,
            sp: STACK_REGION.start + STACK_SIZE,
            tpidrro_el0: MAIN_THREAD_TLS,
        },
    }
}

/// The bytes of the loader page at `base`.
fn loader_page_bytes(base: u64) -> Vec<u8> {
    let entries = [
        (KEY_MAIN_THREAD_HANDLE, 0, [MAIN_THREAD_HANDLE, 0]),
        (KEY_APPLET_TYPE, 0, [APPLET_TYPE_APPLICATION, 0]),
        (
            KEY_OVERRIDE_HEAP,
            FLAG_IS_MANDATORY,
            [HEAP_REGION.start, HEAP_SIZE],
        ),
        // The Horizon version, in the libnx MAKEHOSVERSION form. Value[1] is
        // 0: the implementation is not Atmosphere.
        (
            KEY_HOS_VERSION,
            0,
            [HORIZON_VERSION.libnx_value().into(), 0],
        ),
        (
            KEY_END_OF_LIST,
            0,
            [base + INFO_OFFSET as u64, LOADER_INFO.len() as u64],
        ),
    ];
    let mut page = vec![0; CONFIG_OFFSET + entries.len() * CONFIG_ENTRY_SIZE];
    page[RETURN_OFFSET..RETURN_OFFSET + 4].copy_from_slice(&RETURN_TO_LOADER.to_le_bytes());
    page[INFO_OFFSET..INFO_OFFSET + LOADER_INFO.len()].copy_from_slice(LOADER_INFO);
    for (i, (key, flags, values)) in entries.into_iter().enumerate() {
        let entry = CONFIG_OFFSET + i * CONFIG_ENTRY_SIZE;
        page[entry..entry + 4].copy_from_slice(&key.to_le_bytes());
        page[entry + 4..entry + 8].copy_from_slice(&flags.to_le_bytes());
        page[entry + 8..entry + 16].copy_from_slice(&values[0].to_le_bytes());
        page[entry + 16..entry + 24].copy_from_slice(&values[1].to_le_bytes());
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nro;

    fn image(text: u64, ro: u64, data: u64, bss: u64) -> (Vec<u8>, Image) {
        let bytes = nro::tests::nro(text, ro, data, bss);
        let image = nro_image(&Nro::parse(&bytes).unwrap());
        (bytes, image)
    }

    /// The loader config entries at `entry.x0`: key, flags and values.
    fn config(image: &Image) -> Vec<(u32, u32, [u64; 2])> {
        let page = loader_page(image);
        let mut offset = (image.entry.x0 - page.va) as usize;
        let mut entries = Vec::new();
        loop {
            let field = |at: usize, size: usize| {
                let mut value = [0; 8];
                value[..size].copy_from_slice(&page.bytes[offset + at..offset + at + size]);
                u64::from_le_bytes(value)
            };
            let key = field(0, 4) as u32;
            entries.push((key, field(4, 4) as u32, [field(8, 8), field(16, 8)]));
            // EndOfList.
            if key == 0 {
                return entries;
            }
            offset += CONFIG_ENTRY_SIZE;
        }
    }

    fn loader_page(image: &Image) -> &Mapping {
        let va = image.entry.x30;
        image
            .mappings
            .iter()
            .find(|mapping| mapping.va == va)
            .unwrap()
    }

    #[test]
    fn segments_are_next_to_each_other_with_their_access() {
        let (bytes, image) = image(0x2000, 0x1000, 0x1000, 0x1800);
        let segments: Vec<_> = image.mappings[..3]
            .iter()
            .map(|mapping| {
                let offset = mapping.va - CODE_START;
                (offset, mapping.size, mapping.access, mapping.state.0)
            })
            .collect();
        // Memory states: Code, and CodeData (see MemoryState).
        assert_eq!(
            segments,
            [
                (0, 0x2000, Access::UserReadExecute, 0x04dc_7e03),
                (0x2000, 0x1000, Access::UserReadOnly, 0x04dc_7e03),
                // 0x1000 bytes of data and 0x1800 bytes of BSS.
                (0x3000, 0x3000, Access::UserReadWrite, 0x0ffe_bd04),
            ]
        );
        assert_eq!(image.mappings[0].bytes, bytes[..0x2000]);
        assert_eq!(image.mappings[1].bytes, bytes[0x2000..0x3000]);
        assert_eq!(image.mappings[2].bytes, bytes[0x3000..0x4000]);
    }

    #[test]
    fn loader_page_follows_the_bss() {
        let (_, image) = image(0x2000, 0x1000, 0x1000, 0x1800);
        let page = loader_page(&image);
        assert_eq!(page.va, CODE_START + 0x6000);
        assert_eq!((page.size, page.access), (0x1000, Access::UserReadExecute));
        assert_eq!(page.state, MemoryState::CODE);
        // The return address is `svc #0x8000`.
        assert_eq!(page.bytes[..4], [0x01, 0x00, 0x10, 0xd4]);
    }

    #[test]
    fn config_has_the_homebrew_abi_entries() {
        let (_, image) = image(0x1000, 0x1000, 0x1000, 0);
        let page = loader_page(&image);
        let info = page.va + 0x10;
        // Keys, flags and the applet type from the Switchbrew Homebrew_ABI
        // page.
        let is_mandatory = 1;
        assert_eq!(
            config(&image),
            [
                // MainThreadHandle.
                (1, 0, [MAIN_THREAD_HANDLE, 0]),
                // AppletType: Application.
                (7, 0, [0, 0]),
                // OverrideHeap.
                (3, is_mandatory, [HEAP_REGION.start, HEAP_SIZE]),
                // HosVersion: 20.0.0.
                (16, 0, [0x14_0000, 0]),
                // EndOfList: the loader information text.
                (0, 0, [info, 4]),
            ]
        );
        assert_eq!(page.bytes[0x10..0x14], *b"Smac");
    }

    #[test]
    fn entry_follows_the_homebrew_abi() {
        let (_, image) = image(0x1000, 0x1000, 0x1000, 0);
        let page = loader_page(&image).va;
        assert_eq!(
            image.entry,
            Entry {
                pc: CODE_START,
                x0: page + 0x100,
                x1: u64::MAX,
                x30: page,
                sp: STACK_REGION.start + STACK_SIZE,
                tpidrro_el0: KERNEL_MAP_REGION.start + 0x200,
            }
        );
    }

    #[test]
    fn stack_heap_and_thread_local_storage_are_el0_read_and_write() {
        let (_, image) = image(0x1000, 0x1000, 0x1000, 0);
        let rest: Vec<_> = image.mappings[4..]
            .iter()
            .map(|mapping| {
                (
                    mapping.va,
                    mapping.size,
                    mapping.access,
                    mapping.state.0,
                    mapping.bytes.len(),
                )
            })
            .collect();
        // Memory states: Stack, Normal (the heap) and ThreadLocal (see
        // MemoryState).
        assert_eq!(
            rest,
            [
                (
                    STACK_REGION.start,
                    STACK_SIZE,
                    Access::UserReadWrite,
                    0x045c_3c0b,
                    0
                ),
                (
                    HEAP_REGION.start,
                    HEAP_SIZE,
                    Access::UserReadWrite,
                    0x077e_bd05,
                    0
                ),
                (
                    KERNEL_MAP_REGION.start,
                    0x2_0000,
                    Access::UserReadWrite,
                    0x0440_200c,
                    0
                ),
            ]
        );
    }

    #[test]
    fn empty_segments_are_not_mapped() {
        let (_, image) = image(0x1000, 0, 0, 0);
        let vas: Vec<u64> = image.mappings.iter().map(|mapping| mapping.va).collect();
        assert_eq!(
            vas,
            [
                CODE_START,
                CODE_START + 0x1000,
                STACK_REGION.start,
                HEAP_REGION.start,
                KERNEL_MAP_REGION.start,
            ]
        );
    }

    #[test]
    fn mappings_are_aligned_and_do_not_overlap() {
        let (_, image) = image(0x3000, 0x2000, 0x1000, 0x123);
        let mut mappings = image.mappings.clone();
        mappings.sort_by_key(|mapping| mapping.va);
        for mapping in &mappings {
            assert!(mapping.va.is_multiple_of(GRANULE), "{mapping:x?}");
            assert!(mapping.size.is_multiple_of(GRANULE), "{mapping:x?}");
            assert!(mapping.bytes.len() as u64 <= mapping.size, "{mapping:x?}");
        }
        for pair in mappings.windows(2) {
            assert!(pair[0].va + pair[0].size <= pair[1].va, "{pair:x?}");
        }
    }
}
