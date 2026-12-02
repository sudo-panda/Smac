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
//!
//! The modules of an ExeFS start at the runtime linker, rtld, the first
//! module: X0 is 0 and X1 is the handle of the main thread (Switchbrew
//! Rtld page).

use crate::console::Console;
use crate::layout::{CODE_START, HEAP_REGION, KERNEL_MAP_REGION, Region, STACK_REGION};
use crate::memory_map::MemoryState;
use crate::mmu::{Access, GRANULE};
use crate::npdm::Npdm;
use crate::nro::Nro;
use crate::nso::Nso;
use crate::scheduler::CORE_COUNT;
use crate::symbols::{self, Module, Modules};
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

/// The settings of a new process that are not in its memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessSettings {
    pub console: Console,
    pub main_thread_priority: u8,
    /// The core of the main thread, which is also the default core of the
    /// process.
    pub main_thread_core: usize,
    /// The size of the code and of the main thread stack, which count as
    /// used memory (m_code_size and m_main_thread_stack_size of KProcess in
    /// Eden src/core/hle/kernel/k_process.cpp).
    pub startup_memory: u64,
    /// The memory that the kernel takes from the process for its own data.
    pub system_resource_size: u64,
    /// The cores and the priorities that threads of the process can use, a
    /// bit for each (svcGetInfo CoreMask and PriorityMask).
    pub core_mask: u64,
    pub priority_mask: u64,
}

/// The settings of an NRO process before the loader adds its startup
/// memory: an NRO has no NPDM, and it is a Switch 1 program. Without an
/// NPDM to limit them, its threads can use every core, and every priority
/// but the kernel priorities 0 to 3, which no process has (Eden
/// k_capabilities.cpp, SetCorePriorityCapability).
pub const NRO_SETTINGS: ProcessSettings = ProcessSettings {
    console: Console::Switch1,
    main_thread_priority: MAIN_THREAD_PRIORITY,
    main_thread_core: 0,
    startup_memory: 0,
    system_resource_size: 0,
    core_mask: (1 << CORE_COUNT) - 1,
    priority_mask: !0xf,
};

/// A new process: its memory, the entry state of its main thread, and its
/// settings.
#[derive(Clone, Debug)]
pub struct Image {
    pub mappings: Vec<Mapping>,
    /// The size of the heap at the start of the heap region, which the
    /// kernel makes as svcSetHeapSize does.
    pub heap_size: u64,
    pub entry: Entry,
    pub settings: ProcessSettings,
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

/// The offset in a thread-local region where the kernel writes the handle
/// of the thread (current_thread_handle of ThreadLocalRegion in Eden
/// src/core/hle/kernel/k_thread.cpp, which writes it in KProcess::Run and
/// svcCreateThread).
pub const TLS_THREAD_HANDLE_OFFSET: u64 = 0x110;

/// The thread-local region of the main thread: the first one after the
/// reserved one. TPIDRRO_EL0 points to it.
pub const MAIN_THREAD_TLS: u64 = THREAD_LOCAL_AREA.start + TLS_SIZE;

/// The priority of the main thread of an NRO: 0x2c, the priority of the
/// main thread of the Hydra homebrew loader (homebrew_loader.cpp,
/// HomebrewThread).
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
/// - the stack and the thread-local storage, with EL0 read and write
///   access, and a heap of `HEAP_SIZE` bytes.
pub fn nro_image(nro: &Nro) -> Image {
    let mut mappings = code_mappings(
        CODE_START,
        [
            (nro.text.offset, nro.bytes(nro.text)),
            (nro.ro.offset, nro.bytes(nro.ro)),
            (nro.data.offset, nro.bytes(nro.data)),
        ],
        nro.bss_size,
    );
    let loader_page =
        CODE_START + nro.data.offset + (nro.data.size + nro.bss_size).next_multiple_of(GRANULE);
    mappings.push(Mapping {
        va: loader_page,
        size: GRANULE,
        access: Access::UserReadExecute,
        state: MemoryState::CODE,
        bytes: loader_page_bytes(loader_page),
    });
    mappings.push(stack_mapping(STACK_SIZE));
    mappings.push(thread_local_mapping());
    let startup_memory = startup_memory(&mappings);
    Image {
        mappings,
        heap_size: HEAP_SIZE,
        entry: Entry {
            pc: CODE_START,
            x0: loader_page + CONFIG_OFFSET as u64,
            x1: u64::MAX,
            x30: loader_page + RETURN_OFFSET as u64,
            sp: STACK_REGION.start + STACK_SIZE,
            tpidrro_el0: MAIN_THREAD_TLS,
        },
        settings: ProcessSettings {
            startup_memory,
            ..NRO_SETTINGS
        },
    }
}

/// The image of a process that runs the `modules` of an ExeFS, in their
/// load order, with the settings of `npdm`:
///
/// - each module after the one before it, from `CODE_START`: its text,
///   read-only and data segments with EL0 read and execute, read, and
///   read and write access, and the BSS after the data;
/// - the main thread stack of `npdm.main_thread_stack_size` bytes at the
///   start of the stack region, and the thread-local storage, with EL0
///   read and write access.
///
/// The process has no heap. The main thread starts at the start of the
/// first module. The other registers are 0: rtld does not return.
pub fn exefs_image(modules: &[Nso], npdm: &Npdm) -> Image {
    let mut mappings = Vec::new();
    for (module, base) in modules.iter().zip(module_bases(modules)) {
        mappings.extend(code_mappings(
            base,
            [
                (module.text.offset, &module.text.bytes),
                (module.ro.offset, &module.ro.bytes),
                (module.data.offset, &module.data.bytes),
            ],
            module.bss_size,
        ));
    }
    let stack_size = u64::from(npdm.main_thread_stack_size);
    mappings.push(stack_mapping(stack_size));
    mappings.push(thread_local_mapping());
    let startup_memory = startup_memory(&mappings);
    Image {
        mappings,
        heap_size: 0,
        entry: Entry {
            pc: CODE_START,
            x0: 0,
            x1: MAIN_THREAD_HANDLE,
            x30: 0,
            sp: STACK_REGION.start + stack_size,
            tpidrro_el0: MAIN_THREAD_TLS,
        },
        settings: ProcessSettings {
            console: npdm.console,
            main_thread_priority: npdm.main_thread_priority,
            main_thread_core: npdm.main_thread_core,
            startup_memory,
            system_resource_size: u64::from(npdm.system_resource_size),
            core_mask: npdm.core_mask,
            priority_mask: npdm.priority_mask,
        },
    }
}

/// The bases of the modules of an ExeFS, in their load order: one after
/// another from `CODE_START`.
fn module_bases(modules: &[Nso]) -> impl Iterator<Item = u64> + '_ {
    modules.iter().scan(CODE_START, |base, module| {
        let this = *base;
        *base += module.size();
        Some(this)
    })
}

/// The modules of an ExeFS, which `exefs_image` maps, with the names
/// `names` and the functions of their dynamic symbol tables.
pub fn exefs_modules(names: &[&str], modules: &[Nso]) -> Modules {
    Modules(
        names
            .iter()
            .zip(modules)
            .zip(module_bases(modules))
            .map(|((name, module), base)| Module {
                name: name.to_string(),
                base,
                size: module.size(),
                symbols: symbols::function_symbols(
                    &module.ro.bytes,
                    module.dynamic_strings,
                    module.dynamic_symbols,
                ),
            })
            .collect(),
    )
}

/// The module of an NRO, which `nro_image` maps at `CODE_START`, with no
/// function names.
pub fn nro_modules(nro: &Nro) -> Modules {
    Modules(vec![Module {
        name: "nro".to_string(),
        base: CODE_START,
        size: (nro.data.offset + nro.data.size + nro.bss_size).next_multiple_of(GRANULE),
        symbols: Vec::new(),
    }])
}

/// The size of the code mappings and of the stack mapping of an image.
fn startup_memory(mappings: &[Mapping]) -> u64 {
    let counted = [
        MemoryState::CODE,
        MemoryState::CODE_DATA,
        MemoryState::STACK,
    ];
    mappings
        .iter()
        .filter(|mapping| counted.contains(&mapping.state))
        .map(|mapping| mapping.size)
        .sum()
}

/// The mappings of the text, read-only and data segments of a module at
/// `base`: each one at its offset, with its bytes, and the BSS of
/// `bss_size` bytes after the data. An empty segment has no mapping.
fn code_mappings(base: u64, segments: [(u64, &[u8]); 3], bss_size: u64) -> Vec<Mapping> {
    let [text, ro, data] = segments;
    let kinds = [
        (text, Access::UserReadExecute, MemoryState::CODE, 0),
        (ro, Access::UserReadOnly, MemoryState::CODE, 0),
        (
            data,
            Access::UserReadWrite,
            MemoryState::CODE_DATA,
            bss_size,
        ),
    ];
    let mut mappings = Vec::new();
    for ((offset, bytes), access, state, extra) in kinds {
        let size = (bytes.len() as u64 + extra).next_multiple_of(GRANULE);
        if size != 0 {
            mappings.push(Mapping {
                va: base + offset,
                size,
                access,
                state,
                bytes: bytes.to_vec(),
            });
        }
    }
    mappings
}

/// The main thread stack of `size` bytes at the start of the stack region.
fn stack_mapping(size: u64) -> Mapping {
    Mapping {
        va: STACK_REGION.start,
        size,
        access: Access::UserReadWrite,
        state: MemoryState::STACK,
        bytes: Vec::new(),
    }
}

/// The thread-local regions of the process. The region of the main thread
/// holds its handle.
fn thread_local_mapping() -> Mapping {
    let handle_at = (MAIN_THREAD_TLS - THREAD_LOCAL_AREA.start + TLS_THREAD_HANDLE_OFFSET) as usize;
    let mut bytes = vec![0; handle_at + 4];
    bytes[handle_at..].copy_from_slice(&(MAIN_THREAD_HANDLE as u32).to_le_bytes());
    Mapping {
        va: THREAD_LOCAL_AREA.start,
        size: THREAD_LOCAL_AREA.size,
        access: Access::UserReadWrite,
        state: MemoryState::THREAD_LOCAL,
        bytes,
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
    use crate::{npdm, nro, nso};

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
    fn stack_and_thread_local_storage_are_el0_read_and_write_with_a_heap() {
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
        // Memory states: Stack and ThreadLocal (see MemoryState).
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
                    KERNEL_MAP_REGION.start,
                    0x2_0000,
                    Access::UserReadWrite,
                    0x0440_200c,
                    // Up to the handle of the main thread, in the region
                    // after the reserved one.
                    0x200 + 0x110 + 4
                ),
            ]
        );
        assert_eq!(image.heap_size, HEAP_SIZE);
        let tls = &image.mappings.last().unwrap().bytes;
        assert_eq!(tls[0x310..0x314], 1_u32.to_le_bytes());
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

    /// Two test modules (`nso::tests::Layout`), the second one with its
    /// data segment at 0x4000, and an NPDM with priority 0x31 on core 2
    /// and a 0x8000-byte stack.
    fn exefs() -> Image {
        let first = nso::tests::Layout::default();
        let second = nso::tests::Layout {
            data: (0x4000, vec![b'd'; 0x800]),
            ..nso::tests::Layout::default()
        };
        let modules = [first, second].map(|layout| Nso::parse(&layout.bytes()).unwrap());
        let settings = npdm::tests::Settings {
            priority: 0x31,
            core: 2,
            stack_size: 0x8000,
            system_resource_size: 0x20_0000,
            ..npdm::tests::Settings::default()
        };
        exefs_image(&modules, &Npdm::parse(&settings.bytes()).unwrap())
    }

    #[test]
    fn exefs_modules_are_next_to_each_other_in_load_order() {
        let image = exefs();
        let mappings: Vec<_> = image
            .mappings
            .iter()
            .map(|mapping| {
                (
                    mapping.va - CODE_START,
                    mapping.size,
                    mapping.access,
                    mapping.state,
                    mapping.bytes.first().copied(),
                )
            })
            .collect();
        let (code, code_data) = (MemoryState::CODE, MemoryState::CODE_DATA);
        assert_eq!(
            mappings[..6],
            [
                (0, 0x1000, Access::UserReadExecute, code, Some(b'T')),
                (0x1000, 0x1000, Access::UserReadOnly, code, Some(b'R')),
                // 0x800 bytes of data and 0x1000 bytes of BSS.
                (0x2000, 0x2000, Access::UserReadWrite, code_data, Some(b'D')),
                // The second module starts at the end of the first one.
                (0x4000, 0x1000, Access::UserReadExecute, code, Some(b'T')),
                (0x5000, 0x1000, Access::UserReadOnly, code, Some(b'R')),
                (0x8000, 0x2000, Access::UserReadWrite, code_data, Some(b'd')),
            ]
        );
    }

    #[test]
    fn exefs_main_thread_stack_has_the_npdm_size() {
        let image = exefs();
        let rest: Vec<_> = image.mappings[6..]
            .iter()
            .map(|mapping| (mapping.va, mapping.size, mapping.access, mapping.state))
            .collect();
        assert_eq!(
            rest,
            [
                (
                    STACK_REGION.start,
                    0x8000,
                    Access::UserReadWrite,
                    MemoryState::STACK
                ),
                (
                    KERNEL_MAP_REGION.start,
                    0x2_0000,
                    Access::UserReadWrite,
                    MemoryState::THREAD_LOCAL
                ),
            ]
        );
    }

    #[test]
    fn exefs_starts_at_the_first_module_with_the_main_thread_handle() {
        let exefs = exefs();
        assert_eq!(
            exefs.entry,
            Entry {
                pc: CODE_START,
                x0: 0,
                x1: MAIN_THREAD_HANDLE,
                x30: 0,
                sp: STACK_REGION.start + 0x8000,
                tpidrro_el0: KERNEL_MAP_REGION.start + 0x200,
            }
        );
        assert_eq!(exefs.heap_size, 0);
        assert_eq!(
            exefs.settings,
            ProcessSettings {
                console: Console::Switch1,
                main_thread_priority: 0x31,
                main_thread_core: 2,
                // Two modules with four mapped pages each, and the stack.
                startup_memory: 0x8000 + 0x8000,
                system_resource_size: 0x20_0000,
                core_mask: 0x3f,
                priority_mask: !0xf,
            }
        );
        let (_, nro_image) = image(0x1000, 0x1000, 0x1000, 0);
        assert_eq!(
            nro_image.settings,
            ProcessSettings {
                // Three segments, the loader page and the stack.
                startup_memory: 0x4000 + STACK_SIZE,
                ..NRO_SETTINGS
            }
        );
    }

    /// The modules of an ExeFS have the bases of `exefs_image`, one after
    /// another from `CODE_START`, and their names.
    #[test]
    fn exefs_modules_follow_the_image() {
        let module = Nso::parse(&nso::tests::Layout::default().bytes()).unwrap();
        let modules = exefs_modules(&["rtld", "main"], &[module.clone(), module.clone()]);
        let places: Vec<_> = modules
            .0
            .iter()
            .map(|module| (module.name.as_str(), module.base, module.size))
            .collect();
        assert_eq!(
            places,
            [
                ("rtld", CODE_START, 0x4000),
                ("main", CODE_START + 0x4000, 0x4000)
            ]
        );
    }
}
