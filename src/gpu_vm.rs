// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The GPU address spaces of /dev/nvhost-as-gpu (Switchbrew NV_services):
//! ranges of GPU virtual addresses, with small pages of 4 KiB below a split
//! and big pages above it. The defaults and the checks are those of Eden
//! (nvhost_as_gpu.h, VM; nvhost_as_gpu.cpp, AllocAsEx).

use std::collections::BTreeMap;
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
/// of older mappings that it covers, and keeps their other parts.
#[derive(Clone, Debug, Default)]
pub struct GpuMappings(Arc<Mutex<BTreeMap<u64, (u64, u64)>>>);

impl GpuMappings {
    /// Maps the `size` bytes at the GPU address `gpu` to the guest virtual
    /// address `guest`.
    pub fn map(&self, gpu: u64, size: u64, guest: u64) {
        let end = gpu.saturating_add(size);
        let mut mappings = self.lock();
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
        mappings.insert(gpu, (size, guest));
    }

    /// The guest virtual address of the GPU address `gpu`, and the number
    /// of bytes of its mapping from there, if a mapping holds `gpu`.
    pub fn translate(&self, gpu: u64) -> Option<(u64, u64)> {
        let mappings = self.lock();
        let (&start, &(size, guest)) = mappings.range(..=gpu).next_back()?;
        let offset = gpu - start;
        (offset < size).then(|| (guest + offset, size - offset))
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, (u64, u64)>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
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
