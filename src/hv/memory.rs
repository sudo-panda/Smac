// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::marker::PhantomData;
use std::ops::BitOr;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::error::check;
use super::{Error, Vm, sys};

/// The host page size on Apple silicon. hv_vm_allocate and hv_vm_map need
/// sizes, host addresses and IPAs that are multiples of it.
pub const PAGE_SIZE: usize = 16 * 1024;

/// The permissions of a guest memory mapping. Combine them with `|`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions(sys::hv_memory_flags_t);

impl Permissions {
    pub const READ: Permissions = Permissions(sys::HV_MEMORY_READ);
    pub const WRITE: Permissions = Permissions(sys::HV_MEMORY_WRITE);
    pub const EXECUTE: Permissions = Permissions(sys::HV_MEMORY_EXEC);

    /// True if `self` has all the permissions of `other`.
    pub fn contains(self, other: Permissions) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Permissions {
    type Output = Permissions;

    fn bitor(self, other: Permissions) -> Permissions {
        Permissions(self.0 | other.0)
    }
}

/// Host memory that is mapped into the guest physical address space. New
/// memory is zero. Drop unmaps the memory, then frees it.
///
/// The memory comes from hv_vm_allocate, not from a Rust allocation, and
/// this type accesses it only with volatile reads and writes, and with
/// atomic 64-bit words in `update_words`. The guest can
/// change it at any time while a vCPU runs, so the bytes that `read` gives
/// are a snapshot that the caller must check.
///
/// A `GuestMemory` borrows the [`Vm`]. This use does not compile:
///
/// ```compile_fail,E0597
/// use smac::hv::{GuestMemory, PAGE_SIZE, Permissions, Vm};
/// let _memory = {
///     let vm = Vm::new().unwrap();
///     GuestMemory::new(&vm, 0x4000_0000, PAGE_SIZE, Permissions::READ).unwrap()
/// };
/// ```
#[derive(Debug)]
pub struct GuestMemory<'vm> {
    host: NonNull<u8>,
    ipa: u64,
    size: usize,
    _vm: PhantomData<&'vm Vm>,
}

impl<'vm> GuestMemory<'vm> {
    /// Allocates `size` bytes and maps them at `ipa` with `permissions`.
    pub fn new(
        _vm: &'vm Vm,
        ipa: u64,
        size: usize,
        permissions: Permissions,
    ) -> Result<GuestMemory<'vm>, Error> {
        if !mapping_is_valid(ipa, size) {
            return Err(Error::BadMapping { ipa, size });
        }
        let host = allocate(size)?;
        if permissions.contains(Permissions::EXECUTE) {
            // The instruction cache can hold old lines for these host pages.
            // The invalidation touches each page, so the host then holds
            // all of them. Memory that the guest cannot execute skips it, and
            // the host gets each page only when it is first used.
            // SAFETY: host is an allocation of `size` bytes.
            unsafe { invalidate_instruction_cache(host.as_ptr(), size) };
        }
        // SAFETY: host is a page-aligned allocation of `size` bytes. It stays
        // allocated until Drop has unmapped it.
        let code = unsafe { sys::hv_vm_map(host.as_ptr().cast(), ipa, size, permissions.0) };
        if let Err(error) = check("hv_vm_map", code) {
            // SAFETY: the map failed, so the guest cannot reach the memory.
            unsafe { deallocate(host, size) };
            return Err(error);
        }
        Ok(GuestMemory {
            host,
            ipa,
            size,
            _vm: PhantomData,
        })
    }

    /// The guest physical address of the first byte.
    pub fn ipa(&self) -> u64 {
        self.ipa
    }

    /// The size in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Copies `bytes` into guest memory at `ipa`. The guest can then run the
    /// bytes as instructions.
    pub fn write(&mut self, ipa: u64, bytes: &[u8]) -> Result<(), Error> {
        let offset = self.offset(ipa, bytes.len())?;
        // SAFETY: offset() checked that the range is inside the allocation.
        unsafe {
            let start = self.host.as_ptr().add(offset);
            copy_to_guest(start, bytes);
            // The data cache is coherent with instruction fetch, but the
            // instruction cache is not. Without this, the guest can run the
            // old instructions.
            invalidate_instruction_cache(start, bytes.len());
        }
        Ok(())
    }

    /// Writes the 64-bit words `words` at `ipa`, in memory that other vCPUs
    /// read while the guest runs, such as page tables. It writes only the
    /// words that change, from the highest address to the lowest, each
    /// with one single-copy atomic 64-bit store: a reader sees each word
    /// old or new, never a mix. Gives the indices of the words that it
    /// wrote, in the order of the writes.
    pub fn update_words(&mut self, ipa: u64, words: &[u64]) -> Result<Vec<usize>, Error> {
        let len = std::mem::size_of_val(words);
        let offset = self.offset(ipa, len)?;
        if !ipa.is_multiple_of(8) {
            return Err(Error::Unsupported(format!(
                "64-bit words at the unaligned IPA {ipa:#x}"
            )));
        }
        // SAFETY: offset() checked that the range is inside the allocation.
        // The allocation is page aligned and `ipa` is 8-byte aligned, so the
        // words are aligned.
        let target = unsafe { self.atomic_words(offset, words.len()) };
        Ok(update_words(target, words))
    }

    /// Changes the 32-bit word at `ipa` to `change(old)` in one atomic step,
    /// and gives the old value. A guest core that changes the word with
    /// exclusive loads and stores at the same time sees the change as a
    /// store of another core, so one of the two changes runs again.
    pub fn update_u32(
        &mut self,
        ipa: u64,
        change: &mut dyn FnMut(u32) -> u32,
    ) -> Result<u32, Error> {
        let offset = self.offset(ipa, 4)?;
        if !ipa.is_multiple_of(4) {
            return Err(Error::Unsupported(format!(
                "a 32-bit word at the unaligned IPA {ipa:#x}"
            )));
        }
        // SAFETY: offset() checked that the word is inside the allocation.
        // The allocation is page aligned and `ipa` is 4-byte aligned, so the
        // word is aligned. AtomicU32 has the size and alignment of u32. The
        // guest uses the memory outside the Rust memory model.
        let word = unsafe { &*self.host.as_ptr().add(offset).cast::<AtomicU32>() };
        Ok(update_u32(word, change))
    }

    /// The 32-bit word at `ipa`, with one atomic load.
    pub fn load_u32(&self, ipa: u64) -> Result<u32, Error> {
        let offset = self.offset(ipa, 4)?;
        if !ipa.is_multiple_of(4) {
            return Err(Error::Unsupported(format!(
                "a 32-bit word at the unaligned IPA {ipa:#x}"
            )));
        }
        // SAFETY: as in update_u32: the word is inside the allocation and
        // aligned.
        let word = unsafe { &*self.host.as_ptr().add(offset).cast::<AtomicU32>() };
        Ok(word.load(Ordering::Acquire))
    }

    /// The `len` 64-bit words at `offset` in the memory, as atomics. The
    /// slice borrows `self` mutably, so the host accesses the words only
    /// through it while it lives.
    ///
    /// # Safety
    ///
    /// `offset..offset + len * 8` must be inside the memory, and `offset`
    /// must be a multiple of 8.
    unsafe fn atomic_words(&mut self, offset: usize, len: usize) -> &[AtomicU64] {
        // SAFETY: the caller guarantees that the words are in the
        // allocation and aligned. AtomicU64 has the size and alignment of
        // u64. The guest reads the memory outside the Rust memory model.
        unsafe { std::slice::from_raw_parts(self.host.as_ptr().add(offset).cast(), len) }
    }

    /// Copies guest memory at `ipa` into `bytes`.
    pub fn read(&self, ipa: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let offset = self.offset(ipa, bytes.len())?;
        // SAFETY: offset() checked that the range is inside the allocation.
        unsafe { copy_from_guest(self.host.as_ptr().add(offset), bytes) };
        Ok(())
    }

    fn offset(&self, ipa: u64, len: usize) -> Result<usize, Error> {
        range_offset(self.ipa, self.size, ipa, len).ok_or(Error::OutOfRange { ipa, len })
    }
}

// SAFETY: GuestMemory owns host memory that the VM maps. `read` and `write`
// copy with volatile accesses, which can run at the same time as guest
// accesses from any vCPU. The only Rust references to its bytes are the
// atomic words of `update_words`, which live inside a `&mut self` call. A
// host access from another thread is the same kind of access, so the value
// can move to and be shared with other threads. `write` and `update_words`
// take `&mut self`, so two host writes through one GuestMemory do not run
// at the same time.
unsafe impl Send for GuestMemory<'_> {}
// SAFETY: see Send. `read` through a shared reference from several threads
// makes only volatile reads.
unsafe impl Sync for GuestMemory<'_> {}

impl Drop for GuestMemory<'_> {
    fn drop(&mut self) {
        // SAFETY: new() mapped this IPA range.
        let code = unsafe { sys::hv_vm_unmap(self.ipa, self.size) };
        if let Err(error) = check("hv_vm_unmap", code) {
            // The guest can still reach the memory, so it stays allocated.
            eprintln!(
                "smac: {error}. The memory at IPA {:#x} is not freed",
                self.ipa
            );
            return;
        }
        // SAFETY: the unmap succeeded, so the guest cannot reach the memory.
        unsafe { deallocate(self.host, self.size) };
    }
}

/// True if the IPA and the size are multiples of the page size, the size is
/// not zero, and the range does not overflow.
fn mapping_is_valid(ipa: u64, size: usize) -> bool {
    let page = PAGE_SIZE as u64;
    ipa.is_multiple_of(page)
        && size.is_multiple_of(PAGE_SIZE)
        && size != 0
        && ipa.checked_add(size as u64).is_some()
}

/// The offset of `ipa..ipa + len` in a mapping of `size` bytes at `base`, or
/// `None` if the range is not inside the mapping.
fn range_offset(base: u64, size: usize, ipa: u64, len: usize) -> Option<usize> {
    let offset = usize::try_from(ipa.checked_sub(base)?).ok()?;
    let end = offset.checked_add(len)?;
    (end <= size).then_some(offset)
}

/// Allocates `size` bytes of zeroed host memory for guest memory. `size` is a
/// non-zero multiple of the page size.
fn allocate(size: usize) -> Result<NonNull<u8>, Error> {
    let mut host = ptr::null_mut();
    // SAFETY: `host` is valid for writes. The caller checked `size`, as
    // hv_vm_allocate.h requires.
    let code = unsafe { sys::hv_vm_allocate(&mut host, size, sys::HV_ALLOCATE_DEFAULT) };
    check("hv_vm_allocate", code)?;
    Ok(NonNull::new(host.cast()).expect("hv_vm_allocate gave a null address"))
}

/// Frees memory from `allocate`.
///
/// # Safety
///
/// `host` and `size` must come from `allocate`, and no VM may map the memory.
unsafe fn deallocate(host: NonNull<u8>, size: usize) {
    // SAFETY: the caller guarantees that hv_vm_allocate gave this memory.
    let code = unsafe { sys::hv_vm_deallocate(host.as_ptr().cast(), size) };
    if let Err(error) = check("hv_vm_deallocate", code) {
        eprintln!("smac: {error}");
    }
}

/// Copies `bytes` to guest memory at `dst`.
///
/// # Safety
///
/// `dst..dst + bytes.len()` must be inside one allocation from `allocate`.
unsafe fn copy_to_guest(dst: *mut u8, bytes: &[u8]) {
    for (i, &byte) in bytes.iter().enumerate() {
        // SAFETY: the caller guarantees that the address is inside the
        // allocation. A volatile access to memory outside any Rust allocation
        // can happen at the same time as a guest access.
        unsafe { dst.add(i).write_volatile(byte) };
    }
}

/// Copies guest memory at `src` to `bytes`.
///
/// # Safety
///
/// `src..src + bytes.len()` must be inside one allocation from `allocate`.
unsafe fn copy_from_guest(src: *const u8, bytes: &mut [u8]) {
    for (i, byte) in bytes.iter_mut().enumerate() {
        // SAFETY: the caller guarantees that the address is inside the
        // allocation. A volatile access to memory outside any Rust allocation
        // can happen at the same time as a guest access.
        *byte = unsafe { src.add(i).read_volatile() };
    }
}

/// Writes the words of `words` that differ from `target`, from the last to
/// the first. Release ordering keeps the order of the stores. Gives the
/// indices of the words that it wrote.
fn update_words(target: &[AtomicU64], words: &[u64]) -> Vec<usize> {
    let mut written = Vec::new();
    for (index, (word, &new)) in target.iter().zip(words).enumerate().rev() {
        if word.load(Ordering::Relaxed) != new {
            word.store(new, Ordering::Release);
            written.push(index);
        }
    }
    written
}

/// Changes `word` to `change(old)` with a compare and exchange, again
/// until no other store comes between the load and the store. Gives the
/// old value.
fn update_u32(word: &AtomicU32, change: &mut dyn FnMut(u32) -> u32) -> u32 {
    let mut old = word.load(Ordering::Acquire);
    loop {
        match word.compare_exchange_weak(old, change(old), Ordering::AcqRel, Ordering::Acquire) {
            Ok(old) => return old,
            Err(now) => old = now,
        }
    }
}

/// Invalidates the instruction cache for host memory.
///
/// # Safety
///
/// `start..start + len` must be inside one allocation from `allocate`.
unsafe fn invalidate_instruction_cache(start: *mut u8, len: usize) {
    // SAFETY: the caller guarantees that the range is mapped host memory.
    // The call only changes cache state.
    unsafe { sys::sys_icache_invalidate(start.cast(), len) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_u32_gives_the_old_value() {
        let word = AtomicU32::new(5);
        assert_eq!(update_u32(&word, &mut |old| old | 0x40), 5);
        assert_eq!(word.load(Ordering::Relaxed), 0x45);
    }

    #[test]
    fn update_u32_from_two_threads_loses_no_change() {
        let word = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..10_000 {
                        update_u32(&word, &mut |old| old + 1);
                    }
                });
            }
        });
        assert_eq!(word.load(Ordering::Relaxed), 20_000);
    }

    #[test]
    fn update_words_writes_the_changed_words_from_the_last() {
        let target: Vec<AtomicU64> = [1, 2, 3, 4].into_iter().map(AtomicU64::new).collect();
        assert_eq!(update_words(&target, &[1, 9, 3, 8]), [3, 1]);
        let values: Vec<u64> = target
            .iter()
            .map(|word| word.load(Ordering::Relaxed))
            .collect();
        assert_eq!(values, [1, 9, 3, 8]);
        assert!(update_words(&target, &[1, 9, 3, 8]).is_empty());
    }

    #[test]
    fn permissions_contain_their_parts() {
        let read_write = Permissions::READ | Permissions::WRITE;
        assert!(read_write.contains(Permissions::WRITE));
        assert!(read_write.contains(read_write));
        assert!(!read_write.contains(Permissions::EXECUTE));
        assert!(!Permissions::READ.contains(read_write));
    }

    #[test]
    fn mapping_needs_page_multiples() {
        assert!(mapping_is_valid(0x4000_0000, PAGE_SIZE));
        assert!(mapping_is_valid(0, 3 * PAGE_SIZE));
        assert!(!mapping_is_valid(0x4000_1000, PAGE_SIZE));
        assert!(!mapping_is_valid(0x4000_0000, 0x1000));
        assert!(!mapping_is_valid(0x4000_0000, 0));
        assert!(!mapping_is_valid(
            u64::MAX - PAGE_SIZE as u64 + 1,
            PAGE_SIZE
        ));
    }

    #[test]
    fn range_must_be_inside_the_mapping() {
        let base = 0x4000_0000;
        assert_eq!(range_offset(base, PAGE_SIZE, base, PAGE_SIZE), Some(0));
        assert_eq!(range_offset(base, PAGE_SIZE, base + 0x10, 4), Some(0x10));
        assert_eq!(
            range_offset(base, PAGE_SIZE, base + 0x3ffc, 4),
            Some(0x3ffc)
        );
        assert_eq!(range_offset(base, PAGE_SIZE, base + 0x3ffd, 4), None);
        assert_eq!(range_offset(base, PAGE_SIZE, base - 1, 1), None);
        assert_eq!(range_offset(base, PAGE_SIZE, u64::MAX, usize::MAX), None);
    }
}
