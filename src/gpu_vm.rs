// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The GPU address spaces of /dev/nvhost-as-gpu (Switchbrew NV_services):
//! ranges of GPU virtual addresses, with small pages of 4 KiB below a split
//! and big pages above it. The defaults and the checks are those of Eden
//! (nvhost_as_gpu.h, VM; nvhost_as_gpu.cpp, AllocAsEx).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

/// The size of a small page.
pub const SMALL_PAGE_SIZE: u64 = 0x1000;

/// The big page sizes that Eden accepts: 64 KiB and 128 KiB.
const SUPPORTED_BIG_PAGE_SIZES: u32 = 0x30000;
const DEFAULT_BIG_PAGE_SIZE: u32 = 0x20000;

/// The start of the range is the big page size shifted left by this.
const VA_START_SHIFT: u32 = 10;
const DEFAULT_VA_SPLIT: u64 = 1 << 34;
const DEFAULT_VA_END: u64 = 1 << 37;

/// The size of the big page range after the end, for a range without a
/// split: Lichii's (nvhost_as_gpu.cpp, AllocAsEx).
const BIG_PAGES_WITHOUT_SPLIT: u64 = 4 << 30;

/// A GPU address space: small pages from `start` to `split`, and big pages
/// of `big_page_size` bytes from `split` to `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressSpace {
    pub big_page_size: u32,
    pub start: u64,
    pub split: u64,
    pub end: u64,
}

impl AddressSpace {
    /// The address space of INITIALIZE_EX, with `big_page_size` (0 for the
    /// default), and `start`, `end` and `split` (a start of 0 for the
    /// default range). `None` for a big page size that Eden rejects with
    /// the NvResult BadValue: not a power of two, or not 64 KiB or 128 KiB;
    /// and for a range whose start is not below its end, whose split is not
    /// between them, or whose end with the big pages after it does not fit
    /// in 64 bits. Eden does not check the range, whose pages would then
    /// make no sense.
    ///
    /// A split of 0 gives small pages from the start to the end, and big
    /// pages in the 4 GiB after the end, as Lichii does: it says that Switch
    /// 2 programs give no split and ask for small pages over the whole
    /// range, and it keeps big pages after the end so that both page sizes
    /// have a range (nvhost_as_gpu.cpp, AllocAsEx).
    pub fn new(big_page_size: u32, start: u64, end: u64, split: u64) -> Option<AddressSpace> {
        let mut space = AddressSpace {
            big_page_size: DEFAULT_BIG_PAGE_SIZE,
            start: u64::from(DEFAULT_BIG_PAGE_SIZE) << VA_START_SHIFT,
            split: DEFAULT_VA_SPLIT,
            end: DEFAULT_VA_END,
        };
        if big_page_size != 0 {
            if !big_page_size.is_power_of_two() || big_page_size & SUPPORTED_BIG_PAGE_SIZES == 0 {
                return None;
            }
            space.big_page_size = big_page_size;
            space.start = u64::from(big_page_size) << VA_START_SHIFT;
        }
        if start != 0 {
            space.start = start;
            space.split = split;
            space.end = end;
            if split == 0 {
                space.split = end;
                space.end = end.checked_add(BIG_PAGES_WITHOUT_SPLIT)?;
            }
        }
        (space.start < space.split && space.split <= space.end).then_some(space)
    }
}

impl AddressSpace {
    /// The regions of GET_VA_REGIONS, each as its first address, its page
    /// size and its number of pages: the small pages from the start to the
    /// split, and the big pages from the split to the end. For a range
    /// without a split, these are the regions of Lichii. Eden ends the big
    /// pages of a range with a split at the end minus the split
    /// (nvhost_as_gpu.cpp, AllocAsEx); Smac takes the end as an address.
    pub fn regions(&self) -> [(u64, u32, u64); 2] {
        let big = u64::from(self.big_page_size);
        [
            (
                self.start,
                SMALL_PAGE_SIZE as u32,
                (self.split - self.start) / SMALL_PAGE_SIZE,
            ),
            (
                self.split,
                self.big_page_size,
                (self.end - self.split) / big,
            ),
        ]
    }
}

/// The mappings of GPU virtual addresses to guest virtual addresses, which
/// the GPU session makes and the GPU uses. A new mapping replaces the parts
/// of older mappings that it covers, and keeps their other parts. They also
/// hold the semaphore regions of the GPU (`SemaphoreRegions`).
#[derive(Clone, Debug, Default)]
pub struct GpuMappings {
    mappings: Arc<Mutex<BTreeMap<u64, (u64, u64)>>>,
    semaphores: Arc<Mutex<SemaphoreRegions>>,
}

/// The regions of two pages of GPU memory that hold the semaphores of the
/// queues of Switch 2 programs. Lichii says that the queues release their
/// progress into the second page and that GPU acquires read the same
/// offsets of the first page; something on the console copies the one into
/// the other, and until that is known Lichii mirrors the releases into the
/// second page (video_core/nx2.h, Nx2SemaphoreMirror; engines/puller.cpp).
/// A word of a first page that also gets releases of its own, such as the
/// fence of a queue at offset 0, keeps them in memory: the mirrored
/// releases into it go to a shadow that only GPU acquires read, while the
/// memory holds the value that it held then. A new value in the memory (a
/// release or a write of the CPU) ends the shadow (nx2.h, Nx2MirrorShadow,
/// which Lichii has from Eglantine). The words are keyed by their guest
/// virtual addresses, as Lichii keys them by device addresses.
#[derive(Debug, Default)]
struct SemaphoreRegions {
    /// The first GPU address of each region.
    starts: HashSet<u64>,
    /// The words of first pages that releases wrote directly.
    direct: HashSet<u64>,
    /// The mirrored release into each direct word that has one, and the
    /// value of the memory when it came.
    shadow: HashMap<u64, (u32, u32)>,
}

impl GpuMappings {
    /// Maps the `size` bytes at the GPU address `gpu` to the guest virtual
    /// address `guest`. A size of 0 changes nothing.
    pub fn map(&self, gpu: u64, size: u64, guest: u64) {
        if size == 0 {
            return;
        }
        let mut mappings = self.lock();
        cut(&mut mappings, gpu, gpu.saturating_add(size));
        mappings.insert(gpu, (size, guest));
    }

    /// Unmaps the `size` bytes at the GPU address `gpu`, and keeps the other
    /// parts of the mappings that held them.
    pub fn unmap(&self, gpu: u64, size: u64) {
        cut(&mut self.lock(), gpu, gpu.saturating_add(size));
    }

    /// Unmaps every GPU address that maps to the `size` bytes at the guest
    /// virtual address `guest`.
    pub fn unmap_guest(&self, guest: u64, size: u64) {
        let end = guest.saturating_add(size);
        let mut mappings = self.lock();
        let parts: Vec<(u64, u64)> = mappings
            .iter()
            .filter_map(|(&gpu, &(mapping_size, mapping_guest))| {
                let first = mapping_guest.max(guest);
                let last = mapping_guest.saturating_add(mapping_size).min(end);
                (first < last).then(|| (gpu + (first - mapping_guest), last - first))
            })
            .collect();
        for (gpu, size) in parts {
            cut(&mut mappings, gpu, gpu.saturating_add(size));
        }
    }

    /// The guest virtual address of the GPU address `gpu`, and the number
    /// of bytes of its mapping from there, if a mapping holds `gpu`.
    pub fn translate(&self, gpu: u64) -> Option<(u64, u64)> {
        let mappings = self.lock();
        let (&start, &(size, guest)) = mappings.range(..=gpu).next_back()?;
        let offset = gpu - start;
        (offset < size).then(|| (guest + offset, size - offset))
    }

    /// Makes the two pages at the GPU address `start` a region of
    /// semaphores.
    pub fn add_semaphore_region(&self, start: u64) {
        self.semaphores().starts.insert(start);
    }

    /// Ends the semaphore region at the GPU address `start`, which maps to
    /// the guest virtual address `guest`, and forgets the words of its
    /// first page.
    pub fn remove_semaphore_region(&self, start: u64, guest: u64) {
        let mut semaphores = self.semaphores();
        semaphores.starts.remove(&start);
        let first_page = guest..guest.saturating_add(SMALL_PAGE_SIZE);
        semaphores.direct.retain(|word| !first_page.contains(word));
        semaphores
            .shadow
            .retain(|word, _| !first_page.contains(word));
    }

    /// The GPU address of the first page that mirrors a release at the GPU
    /// address `gpu`, if `gpu` is in the second page of a region.
    pub fn semaphore_mirror(&self, gpu: u64) -> Option<u64> {
        let page = gpu & !(SMALL_PAGE_SIZE - 1);
        let first = page.checked_sub(SMALL_PAGE_SIZE)?;
        self.semaphores()
            .starts
            .contains(&first)
            .then_some(gpu - SMALL_PAGE_SIZE)
    }

    /// Notes a release that is not a mirror at the GPU address `gpu`: a
    /// word of a first page becomes a direct word, and loses its shadow.
    pub fn note_release(&self, gpu: u64) {
        let Some(word) = self.word(gpu) else {
            return;
        };
        let mut semaphores = self.semaphores();
        if semaphores.starts.contains(&(gpu & !(SMALL_PAGE_SIZE - 1))) {
            semaphores.direct.insert(word);
            semaphores.shadow.remove(&word);
        }
    }

    /// True if a mirrored release at the GPU address `gpu` goes to the
    /// shadow, because the word is a direct word.
    pub fn diverts(&self, gpu: u64) -> bool {
        self.word(gpu)
            .is_some_and(|word| self.semaphores().direct.contains(&word))
    }

    /// Keeps the mirrored release of `value` at the GPU address `gpu` in the
    /// shadow, while the memory holds `memory`.
    pub fn set_shadow(&self, gpu: u64, value: u32, memory: u32) {
        if let Some(word) = self.word(gpu) {
            self.semaphores().shadow.insert(word, (value, memory));
        }
    }

    /// The value that a GPU acquire reads at the GPU address `gpu`, where
    /// the memory holds `memory`: the mirrored release of the shadow, if it
    /// has one and the memory still holds the value of that time, or else
    /// `memory`.
    pub fn acquire_value(&self, gpu: u64, memory: u32) -> u32 {
        let Some(word) = self.word(gpu) else {
            return memory;
        };
        let mut semaphores = self.semaphores();
        match semaphores.shadow.get(&word) {
            Some(&(value, then)) if then == memory => value,
            Some(_) => {
                semaphores.shadow.remove(&word);
                memory
            }
            None => memory,
        }
    }

    /// The guest virtual address of the u32 that holds the GPU address
    /// `gpu`, if a mapping holds it.
    fn word(&self, gpu: u64) -> Option<u64> {
        self.translate(gpu & !3).map(|(guest, _)| guest)
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, (u64, u64)>> {
        self.mappings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn semaphores(&self) -> MutexGuard<'_, SemaphoreRegions> {
        self.semaphores
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Removes the GPU addresses from `gpu` to `end` from `mappings`, and keeps
/// the other parts of the mappings that held them.
fn cut(mappings: &mut BTreeMap<u64, (u64, u64)>, gpu: u64, end: u64) {
    let covered: Vec<(u64, (u64, u64))> = mappings
        .range(..end)
        .filter(|&(&start, &(size, _))| start.saturating_add(size) > gpu)
        .map(|(&start, &mapping)| (start, mapping))
        .collect();
    for (start, (old_size, old_guest)) in covered {
        mappings.remove(&start);
        if start < gpu {
            mappings.insert(start, (gpu - start, old_guest));
        }
        let old_end = start.saturating_add(old_size);
        if old_end > end {
            mappings.insert(end, (old_end - end, old_guest + (end - start)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_space_is_that_of_eden() {
        let space = AddressSpace::new(0, 0, 0, 0).unwrap();
        assert_eq!(
            space,
            AddressSpace {
                big_page_size: 0x20000,
                start: 0x800_0000,
                split: 1 << 34,
                end: 1 << 37,
            }
        );
        let space = AddressSpace::new(0x10000, 0, 0, 0).unwrap();
        assert_eq!((space.big_page_size, space.start), (0x10000, 0x400_0000));
    }

    #[test]
    fn a_range_holds_its_split() {
        assert!(AddressSpace::new(0, 0x10_0000, 0, 0).is_none());
        assert!(AddressSpace::new(0, 0x10_0000, 0x20_0000, 0x30_0000).is_none());
        assert!(AddressSpace::new(0, 0x10_0000, 0x20_0000, 0x8_0000).is_none());
        assert!(AddressSpace::new(0, 0x10_0000, u64::MAX, 0).is_none());
        assert!(AddressSpace::new(0, 0x10_0000, 0x20_0000, 0x20_0000).is_some());
    }

    #[test]
    fn big_pages_are_64_or_128_kib() {
        assert!(AddressSpace::new(0x30000, 0, 0, 0).is_none());
        assert!(AddressSpace::new(0x40000, 0, 0, 0).is_none());
        assert!(AddressSpace::new(0x1000, 0, 0, 0).is_none());
    }

    #[test]
    fn a_range_without_a_split_has_only_small_pages() {
        let space = AddressSpace::new(0, 0x10_0000, 0x80_0000_0000, 0).unwrap();
        assert_eq!(
            (space.start, space.split, space.end),
            (0x10_0000, 0x80_0000_0000, 0x81_0000_0000)
        );
        let space = AddressSpace::new(0, 0x10_0000, 0x80_0000_0000, 0x4_0000_0000).unwrap();
        assert_eq!(space.split, 0x4_0000_0000);
    }

    #[test]
    fn mappings_translate_the_addresses_that_they_hold() {
        let mappings = GpuMappings::default();
        mappings.map(0x8000_0000, 0x2000, 0x20_0000_1000);
        mappings.map(0x9000_0000, 0x1000, 0x20_0000_8000);
        assert_eq!(
            mappings.translate(0x8000_0000),
            Some((0x20_0000_1000, 0x2000))
        );
        assert_eq!(mappings.translate(0x8000_1ffc), Some((0x20_0000_2ffc, 4)));
        assert_eq!(mappings.translate(0x8000_2000), None);
        assert_eq!(mappings.translate(0x8000_3000), None);
        assert_eq!(mappings.translate(0x7fff_ffff), None);
        mappings.map(0x8000_0000, 0x1000, 0x30_0000_0000);
        assert_eq!(
            mappings.translate(0x8000_0010),
            Some((0x30_0000_0010, 0xff0))
        );
        assert_eq!(
            mappings.translate(0x8000_1000),
            Some((0x20_0000_2000, 0x1000))
        );
    }

    /// A mapping inside an older one splits it: the older parts before and
    /// after it stay.
    #[test]
    fn a_mapping_inside_another_keeps_its_other_parts() {
        let mappings = GpuMappings::default();
        mappings.map(0x2000_0000, 0x1000_0000, 0x2000_0000);
        mappings.map(0x2800_0000, 0x1000, 0x40_0000_0000);
        assert_eq!(mappings.translate(0x27ff_f000), Some((0x27ff_f000, 0x1000)));
        assert_eq!(
            mappings.translate(0x2800_0008),
            Some((0x40_0000_0008, 0xff8))
        );
        assert_eq!(
            mappings.translate(0x2800_1000),
            Some((0x2800_1000, 0x7ff_f000))
        );
        // A mapping over the end of one and the start of the next.
        mappings.map(0x27ff_f800, 0x1000, 0x50_0000_0000);
        assert_eq!(mappings.translate(0x27ff_f7fc), Some((0x27ff_f7fc, 4)));
        assert_eq!(mappings.translate(0x2800_07fc), Some((0x50_0000_0ffc, 4)));
        assert_eq!(
            mappings.translate(0x2800_0800),
            Some((0x40_0000_0800, 0x800))
        );
    }

    /// Releases into a second page mirror into the first page; a word of
    /// the first page with releases of its own gets them in its shadow,
    /// until its memory changes.
    #[test]
    fn semaphore_regions_mirror_their_second_page() {
        let mappings = GpuMappings::default();
        mappings.map(0x2000_0000, 0x2000, 0x5000);
        mappings.add_semaphore_region(0x2000_0000);
        assert_eq!(mappings.semaphore_mirror(0x2000_1010), Some(0x2000_0010));
        assert_eq!(mappings.semaphore_mirror(0x2000_0010), None);
        assert_eq!(mappings.semaphore_mirror(0x2000_2010), None);
        assert!(!mappings.diverts(0x2000_0010));
        mappings.note_release(0x2000_0000);
        mappings.note_release(0x2000_1004);
        assert!(mappings.diverts(0x2000_0000));
        assert!(!mappings.diverts(0x2000_0004));
        mappings.set_shadow(0x2000_0000, 3, 1);
        assert_eq!(mappings.acquire_value(0x2000_0000, 1), 3);
        assert_eq!(mappings.acquire_value(0x2000_0010, 1), 1);
        // A new value in the memory ends the shadow.
        assert_eq!(mappings.acquire_value(0x2000_0000, 2), 2);
        assert_eq!(mappings.acquire_value(0x2000_0000, 1), 1);
        // So does a release.
        mappings.set_shadow(0x2000_0000, 3, 1);
        mappings.note_release(0x2000_0000);
        assert_eq!(mappings.acquire_value(0x2000_0000, 1), 1);
    }

    /// A mapping of 0 bytes changes nothing.
    #[test]
    fn an_empty_mapping_changes_nothing() {
        let mappings = GpuMappings::default();
        mappings.map(0x1000_0000, 0x3000, 0x8000);
        mappings.map(0x1000_1000, 0, 0x2_0000);
        mappings.map(0x1000_0000, 0, 0x2_0000);
        assert_eq!(mappings.translate(0x1000_0000), Some((0x8000, 0x3000)));
        assert_eq!(mappings.translate(0x1000_1000), Some((0x9000, 0x2000)));
    }

    /// Unmapping guest memory unmaps each GPU address that maps to it, and
    /// keeps the other parts of the mappings.
    #[test]
    fn unmapping_guest_memory_unmaps_its_gpu_addresses() {
        let mappings = GpuMappings::default();
        mappings.map(0x1000_0000, 0x4000, 0x8000);
        mappings.map(0x2000_0000, 0x2000, 0x9000);
        mappings.map(0x3000_0000, 0x1000, 0x2_0000);
        mappings.unmap_guest(0x9000, 0x1000);
        assert_eq!(mappings.translate(0x1000_0000), Some((0x8000, 0x1000)));
        assert_eq!(mappings.translate(0x1000_1000), None);
        assert_eq!(mappings.translate(0x1000_2000), Some((0xa000, 0x2000)));
        assert_eq!(mappings.translate(0x2000_0000), None);
        assert_eq!(mappings.translate(0x2000_1000), Some((0xa000, 0x1000)));
        assert_eq!(mappings.translate(0x3000_0000), Some((0x2_0000, 0x1000)));
    }

    /// A mapping that ends at the top of the GPU addresses unmaps too.
    #[test]
    fn unmapping_guest_memory_at_the_top_of_the_gpu_addresses() {
        let mappings = GpuMappings::default();
        mappings.map(0xffff_ffff_ffff_f000, 0x1000, 0x8000);
        mappings.unmap_guest(0x8000, 0x1000);
        assert_eq!(mappings.translate(0xffff_ffff_ffff_f000), None);
    }

    /// A removed semaphore region mirrors nothing and forgets its words.
    #[test]
    fn a_removed_semaphore_region_forgets_its_words() {
        let mappings = GpuMappings::default();
        mappings.map(0x2000_0000, 0x2000, 0x5000);
        mappings.add_semaphore_region(0x2000_0000);
        mappings.note_release(0x2000_0000);
        mappings.set_shadow(0x2000_0000, 3, 1);
        mappings.remove_semaphore_region(0x2000_0000, 0x5000);
        assert_eq!(mappings.semaphore_mirror(0x2000_1000), None);
        assert!(!mappings.diverts(0x2000_0000));
        assert_eq!(mappings.acquire_value(0x2000_0000, 1), 1);
    }

    #[test]
    fn the_regions_are_the_small_and_the_big_pages() {
        let space = AddressSpace::new(0, 0x10_0000, 0x80_0000_0000, 0).unwrap();
        assert_eq!(
            space.regions(),
            [
                (0x10_0000, 0x1000, 0x7ff_ff00),
                (0x80_0000_0000, 0x20000, 0x8000)
            ]
        );
    }
}
