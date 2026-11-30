// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Stage-1 translation tables for the guest EL1&0 regime, built by the
//! host: 4 KiB granule and 39-bit virtual addresses (TCR_EL1.T0SZ = 25), so
//! a walk starts at level 1 and uses levels 1, 2 and 3. Each mapping uses
//! 4 KiB page descriptors at level 3.
//!
//! The descriptor formats come from the Arm Architecture Reference Manual
//! for A-profile (DDI 0487, version M.d), sections D8.3 (VMSAv8-64
//! descriptor formats), D8.2.8 (the VA bits that index each level) and D8.4
//! (permissions).

use std::collections::BTreeSet;
use std::fmt;

/// The translation granule and the size of one table.
pub const GRANULE: u64 = 4096;

/// The guest virtual addresses that TTBR0_EL1 translates are 0 to
/// 2^VA_BITS - 1.
pub const VA_BITS: u32 = 39;

/// The IPAs that the tables can use (for the tables themselves and for the
/// pages) are below 2^IPA_BITS. A VM with the default configuration has
/// 36-bit IPAs (hv_vm_config_get_default_ipa_size on an Apple M4). An output
/// address above the IPA size that TCR_EL1.IPS gives is an address size
/// fault.
pub const IPA_BITS: u32 = 36;

const IPA_LIMIT: u64 = 1 << IPA_BITS;

/// The table that TTBR0_EL1 points to.
const LEVEL_1_TABLE: usize = 0;

const ENTRIES: usize = 512;

/// Bits [1:0] = 0b11: a table descriptor at levels 1 and 2, a page
/// descriptor at level 3.
const TABLE_OR_PAGE: u64 = 0b11;
/// Bits [47:12]: the next-level table address or the output address.
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;
/// AttrIndx = 0, bits [4:2]: MAIR_EL1.Attr0, Normal write-back memory.
const NORMAL_MEMORY: u64 = 0 << 2;
/// AP[2] = 1, bit 7: read-only.
const READ_ONLY: u64 = 1 << 7;
/// AP[1] = 1, bit 6: EL0 has the same data access as EL1. EL1 then cannot
/// execute the page if it is writable (D8.4.1).
const EL0_ACCESS: u64 = 1 << 6;
/// SH = 0b11, bits [9:8]: Inner Shareable.
const INNER_SHAREABLE: u64 = 0b11 << 8;
/// AF, bit 10: the access flag. The M4 does not set it in hardware
/// (ID_AA64MMFR1_EL1.HAFDBS = 0), so a page without it faults.
const ACCESS_FLAG: u64 = 1 << 10;
/// PXN, bit 53: EL1 cannot execute.
const PRIVILEGED_EXECUTE_NEVER: u64 = 1 << 53;
/// UXN, bit 54: EL0 cannot execute.
const UNPRIVILEGED_EXECUTE_NEVER: u64 = 1 << 54;
/// The bits that `Access::bits` sets.
const ACCESS_BITS: u64 =
    READ_ONLY | EL0_ACCESS | PRIVILEGED_EXECUTE_NEVER | UNPRIVILEGED_EXECUTE_NEVER;

/// MAIR_EL1: Attr0 = 0xff, Normal memory, Inner and Outer Write-Back
/// Non-transient, Read-Allocate and Write-Allocate. Every descriptor uses
/// AttrIndx 0.
pub const MAIR_EL1: u64 = 0xff;

/// TCR_EL1 for these tables. Walks through TTBR0_EL1 cover `VA_BITS` bits
/// with the 4 KiB granule and read the tables as Inner Shareable Write-Back
/// memory. TTBR1_EL1 is not used.
pub const TCR_EL1: u64 = T0SZ
    | IRGN0_WRITE_BACK
    | ORGN0_WRITE_BACK
    | SH0_INNER_SHAREABLE
    | TG0_4_KIB
    | EPD1
    | TG1_4_KIB
    | IPS;

/// T0SZ, bits [5:0]: the TTBR0 region is 2^(64 - T0SZ) bytes.
const T0SZ: u64 = 64 - VA_BITS as u64;
/// IRGN0 = 0b01, bits [9:8], and ORGN0 = 0b01, bits [11:10]: Write-Back
/// Read-Allocate Write-Allocate walks.
const IRGN0_WRITE_BACK: u64 = 0b01 << 8;
const ORGN0_WRITE_BACK: u64 = 0b01 << 10;
/// SH0 = 0b11, bits [13:12]: Inner Shareable walks.
const SH0_INNER_SHAREABLE: u64 = 0b11 << 12;
/// TG0 = 0b00, bits [15:14]: 4 KiB granule.
const TG0_4_KIB: u64 = 0b00 << 14;
/// EPD1, bit 23: no walks through TTBR1_EL1.
const EPD1: u64 = 1 << 23;
/// TG1 = 0b10, bits [31:30]: 4 KiB granule. TG1 encodes 4 KiB with 0b10,
/// not 0b00, and a reserved value gives an IMPLEMENTATION DEFINED size.
const TG1_4_KIB: u64 = 0b10 << 30;
/// IPS, bits [34:32]: the IPA size, `IPA_BITS`.
const IPS: u64 = match IPA_BITS {
    32 => 0b000,
    36 => 0b001,
    40 => 0b010,
    _ => panic!("no IPS encoding for this IPA size"),
} << 32;

/// SCTLR_EL1 with the stage 1 MMU (M), the data cache (C) and the
/// instruction cache (I) on, and alignment checks off. Bits 11, 20, 22, 23,
/// 28 and 29 are RES1 in Armv8.0; later features name them (EOS, TSCXT,
/// EIS, SPAN, nTLSMD, LSMAOE), and 1 keeps the Armv8.0 behavior.
///
/// EL0 can read CTR_EL0 (UCT), and run DC ZVA (DZE) and the cache
/// maintenance instructions DC CVAU, DC CVAC, DC CIVAC and IC IVAU (UCI).
/// libnx uses them at EL0 in nx/source/arm/cache.s (armDCacheFlush,
/// armDCacheClean, armICacheInvalidate and armDCacheZero). Hydra and
/// Ryujinx, which emulate the Horizon value, set these bits too.
pub const SCTLR_EL1: u64 =
    SCTLR_RES1_ARMV8_0 | SCTLR_M | SCTLR_C | SCTLR_I | SCTLR_DZE | SCTLR_UCT | SCTLR_UCI;

const SCTLR_RES1_ARMV8_0: u64 = 0x30d0_0800;
const SCTLR_M: u64 = 1 << 0;
const SCTLR_C: u64 = 1 << 2;
const SCTLR_I: u64 = 1 << 12;
const SCTLR_DZE: u64 = 1 << 14;
const SCTLR_UCT: u64 = 1 << 15;
const SCTLR_UCI: u64 = 1 << 26;

/// What the guest can do with a page. EL1 can always read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// EL1 can read. EL0 has no access.
    ReadOnly,
    /// EL1 can read and write. EL0 has no access.
    ReadWrite,
    /// EL1 can read and execute. EL0 has no access.
    ReadExecute,
    /// EL1 can read, write and execute. EL0 has no access.
    ReadWriteExecute,
    /// EL0 and EL1 can read.
    UserReadOnly,
    /// EL0 and EL1 can read and write.
    UserReadWrite,
    /// EL0 and EL1 can read, and EL0 can execute.
    UserReadExecute,
}

impl Access {
    /// AP, PXN and UXN for the access. The table is D8.4.1, Table D8-63.
    fn bits(self) -> u64 {
        let (ap, el1_executes, el0_executes) = match self {
            Access::ReadOnly => (READ_ONLY, false, false),
            Access::ReadWrite => (0, false, false),
            Access::ReadExecute => (READ_ONLY, true, false),
            Access::ReadWriteExecute => (0, true, false),
            Access::UserReadOnly => (READ_ONLY | EL0_ACCESS, false, false),
            Access::UserReadWrite => (EL0_ACCESS, false, false),
            Access::UserReadExecute => (READ_ONLY | EL0_ACCESS, false, true),
        };
        let mut bits = ap;
        if !el1_executes {
            bits |= PRIVILEGED_EXECUTE_NEVER;
        }
        if !el0_executes {
            bits |= UNPRIVILEGED_EXECUTE_NEVER;
        }
        bits
    }

    /// The access of a page descriptor that `PageTables` wrote.
    fn of_descriptor(descriptor: u64) -> Option<Access> {
        let all = [
            Access::ReadOnly,
            Access::ReadWrite,
            Access::ReadExecute,
            Access::ReadWriteExecute,
            Access::UserReadOnly,
            Access::UserReadWrite,
            Access::UserReadExecute,
        ];
        let mask = READ_ONLY | EL0_ACCESS | PRIVILEGED_EXECUTE_NEVER | UNPRIVILEGED_EXECUTE_NEVER;
        all.into_iter()
            .find(|access| access.bits() == descriptor & mask)
    }

    /// True if EL0 can read the page.
    pub fn user_can_read(self) -> bool {
        matches!(
            self,
            Access::UserReadOnly | Access::UserReadWrite | Access::UserReadExecute
        )
    }

    /// True if EL0 can write the page.
    pub fn user_can_write(self) -> bool {
        self == Access::UserReadWrite
    }
}

/// Where a virtual address goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub ipa: u64,
    pub access: Access,
}

/// An error from `PageTables`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapError {
    /// The table base is not a multiple of 4 KiB.
    UnalignedBase { base: u64 },
    /// An address or the size of a mapping is not a multiple of 4 KiB, or
    /// the size is zero.
    Unaligned { va: u64, ipa: u64, size: u64 },
    /// The range is not below 2^VA_BITS (virtual) or 2^IPA_BITS (IPA).
    OutOfRange { va: u64, ipa: u64, size: u64 },
    /// The tables would need `size` bytes at `base`, which pass 2^IPA_BITS.
    TablesOutOfRange { base: u64, size: u64 },
    /// The page at this virtual address is already mapped.
    AlreadyMapped { va: u64 },
    /// The page at this virtual address is not mapped.
    NotMapped { va: u64 },
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MapError::UnalignedBase { base } => {
                write!(f, "the table base {base:#x} is not a multiple of 4 KiB")
            }
            MapError::Unaligned { va, ipa, size } => write!(
                f,
                "cannot map VA {va:#x} to IPA {ipa:#x} with size {size:#x}: the addresses and \
                 the size must be multiples of 4 KiB, and the size must not be zero"
            ),
            MapError::OutOfRange { va, ipa, size } => write!(
                f,
                "cannot map VA {va:#x} to IPA {ipa:#x} with size {size:#x}: virtual addresses \
                 must be below 2^{VA_BITS} and IPAs below 2^{IPA_BITS}"
            ),
            MapError::TablesOutOfRange { base, size } => write!(
                f,
                "the tables at IPA {base:#x} would need {size:#x} bytes, which pass the IPA \
                 limit 2^{IPA_BITS}"
            ),
            MapError::AlreadyMapped { va } => write!(f, "VA {va:#x} is already mapped"),
            MapError::NotMapped { va } => write!(f, "VA {va:#x} is not mapped"),
        }
    }
}

impl std::error::Error for MapError {}

/// Stage-1 translation tables. The level 1 table is at the base IPA, and
/// each table that a mapping needs comes next, 4 KiB after the one before.
/// Write `bytes()` to guest memory at the base IPA, and set TTBR0_EL1 to
/// `root()`.
#[derive(Clone, Debug)]
pub struct PageTables {
    base: u64,
    tables: Vec<[u64; ENTRIES]>,
}

impl PageTables {
    /// Tables at `base`, with no mappings.
    pub fn new(base: u64) -> Result<PageTables, MapError> {
        if !base.is_multiple_of(GRANULE) {
            return Err(MapError::UnalignedBase { base });
        }
        if base > IPA_LIMIT - GRANULE {
            return Err(MapError::TablesOutOfRange {
                base,
                size: GRANULE,
            });
        }
        Ok(PageTables {
            base,
            tables: vec![[0; ENTRIES]],
        })
    }

    /// The IPA of the level 1 table, for TTBR0_EL1.
    pub fn root(&self) -> u64 {
        self.base
    }

    /// The size of the tables in bytes.
    pub fn size(&self) -> u64 {
        self.tables.len() as u64 * GRANULE
    }

    /// The entries of the tables. A new table comes after the table that
    /// points to it.
    pub fn entries(&self) -> &[u64] {
        self.tables.as_flattened()
    }

    /// The tables, in little-endian byte order.
    pub fn bytes(&self) -> Vec<u8> {
        self.tables
            .iter()
            .flatten()
            .flat_map(|entry| entry.to_le_bytes())
            .collect()
    }

    /// Maps `size` bytes at virtual address `va` to the IPA `ipa`.
    pub fn map(&mut self, va: u64, ipa: u64, size: u64, access: Access) -> Result<(), MapError> {
        let aligned = va.is_multiple_of(GRANULE)
            && ipa.is_multiple_of(GRANULE)
            && size.is_multiple_of(GRANULE)
            && size != 0;
        if !aligned {
            return Err(MapError::Unaligned { va, ipa, size });
        }
        let in_range = va.checked_add(size).is_some_and(|end| end <= 1 << VA_BITS)
            && ipa.checked_add(size).is_some_and(|end| end <= IPA_LIMIT);
        if !in_range {
            return Err(MapError::OutOfRange { va, ipa, size });
        }
        // Check first, so that a failed map changes nothing.
        for offset in (0..size).step_by(GRANULE as usize) {
            if self.page_entry(va + offset).is_some_and(|entry| entry != 0) {
                return Err(MapError::AlreadyMapped { va: va + offset });
            }
        }
        let tables = self.tables.len() as u64 + self.new_tables(va, size);
        if self.base + tables * GRANULE > IPA_LIMIT {
            return Err(MapError::TablesOutOfRange {
                base: self.base,
                size: tables * GRANULE,
            });
        }
        for offset in (0..size).step_by(GRANULE as usize) {
            let table = self.level_3_table(va + offset);
            self.tables[table][index(va + offset, 3)] = (ipa + offset)
                | TABLE_OR_PAGE
                | NORMAL_MEMORY
                | INNER_SHAREABLE
                | ACCESS_FLAG
                | access.bits();
        }
        Ok(())
    }

    /// The IPA and the access of the page that holds `va`, or `None` if the
    /// tables do not map `va`.
    pub fn translate(&self, va: u64) -> Option<Translation> {
        if va >= 1 << VA_BITS {
            return None;
        }
        let descriptor = self.page_entry(va).filter(|&entry| entry != 0)?;
        Some(Translation {
            ipa: (descriptor & ADDRESS) | (va & (GRANULE - 1)),
            access: Access::of_descriptor(descriptor)?,
        })
    }

    /// Gives the mapped pages in `size` bytes at `va` the access `access`.
    /// Each page must be mapped.
    pub fn protect(&mut self, va: u64, size: u64, access: Access) -> Result<(), MapError> {
        let aligned = va.is_multiple_of(GRANULE) && size.is_multiple_of(GRANULE) && size != 0;
        if !aligned {
            return Err(MapError::Unaligned { va, ipa: 0, size });
        }
        let end = va.checked_add(size).filter(|&end| end <= 1 << VA_BITS);
        let Some(end) = end else {
            return Err(MapError::OutOfRange { va, ipa: 0, size });
        };
        // Check first, so that a failed protect changes nothing.
        for page in (va..end).step_by(GRANULE as usize) {
            if !self.page_entry(page).is_some_and(|entry| entry != 0) {
                return Err(MapError::NotMapped { va: page });
            }
        }
        for page in (va..end).step_by(GRANULE as usize) {
            let table = self.level_3_table(page);
            let entry = &mut self.tables[table][index(page, 3)];
            *entry = (*entry & !ACCESS_BITS) | access.bits();
        }
        Ok(())
    }

    /// Removes the mapped pages in `size` bytes at `va`. Each page must be
    /// mapped. The tables stay.
    pub fn unmap(&mut self, va: u64, size: u64) -> Result<(), MapError> {
        let aligned = va.is_multiple_of(GRANULE) && size.is_multiple_of(GRANULE) && size != 0;
        if !aligned {
            return Err(MapError::Unaligned { va, ipa: 0, size });
        }
        let end = va.checked_add(size).filter(|&end| end <= 1 << VA_BITS);
        let Some(end) = end else {
            return Err(MapError::OutOfRange { va, ipa: 0, size });
        };
        // Check first, so that a failed unmap changes nothing.
        for page in (va..end).step_by(GRANULE as usize) {
            if !self.page_entry(page).is_some_and(|entry| entry != 0) {
                return Err(MapError::NotMapped { va: page });
            }
        }
        for page in (va..end).step_by(GRANULE as usize) {
            let table = self.level_3_table(page);
            self.tables[table][index(page, 3)] = 0;
        }
        Ok(())
    }

    /// Maps `size` bytes at `ipa` to the same virtual address.
    pub fn map_identity(&mut self, ipa: u64, size: u64, access: Access) -> Result<(), MapError> {
        self.map(ipa, ipa, size, access)
    }

    /// The number of tables that a map of `size` bytes at `va` would add.
    fn new_tables(&self, va: u64, size: u64) -> u64 {
        let mut level_2 = BTreeSet::new();
        let mut level_3 = BTreeSet::new();
        for offset in (0..size).step_by(GRANULE as usize) {
            let (index_1, index_2) = (index(va + offset, 1), index(va + offset, 2));
            match self.next_table(LEVEL_1_TABLE, index_1) {
                None => {
                    level_2.insert(index_1);
                    level_3.insert((index_1, index_2));
                }
                Some(table) if self.next_table(table, index_2).is_none() => {
                    level_3.insert((index_1, index_2));
                }
                Some(_) => {}
            }
        }
        (level_2.len() + level_3.len()) as u64
    }

    /// The level 3 entry for `va`, or `None` if its level 3 table does not
    /// exist.
    fn page_entry(&self, va: u64) -> Option<u64> {
        let level_2 = self.next_table(LEVEL_1_TABLE, index(va, 1))?;
        let level_3 = self.next_table(level_2, index(va, 2))?;
        Some(self.tables[level_3][index(va, 3)])
    }

    /// The table that entry `entry` of table `table` points to.
    fn next_table(&self, table: usize, entry: usize) -> Option<usize> {
        let descriptor = self.tables[table][entry];
        (descriptor != 0).then(|| ((descriptor & ADDRESS) - self.base) as usize / GRANULE as usize)
    }

    /// The level 3 table for `va`. Makes the level 2 and level 3 tables if
    /// they do not exist.
    fn level_3_table(&mut self, va: u64) -> usize {
        let level_2 = self.next_table_or_new(LEVEL_1_TABLE, index(va, 1));
        self.next_table_or_new(level_2, index(va, 2))
    }

    fn next_table_or_new(&mut self, table: usize, entry: usize) -> usize {
        if let Some(next) = self.next_table(table, entry) {
            return next;
        }
        let next = self.tables.len();
        self.tables.push([0; ENTRIES]);
        self.tables[table][entry] = (self.base + next as u64 * GRANULE) | TABLE_OR_PAGE;
        next
    }
}

/// The index of `va` in a table at `level`: VA[38:30] at level 1, VA[29:21]
/// at level 2, VA[20:12] at level 3.
fn index(va: u64, level: u32) -> usize {
    let shift = 12 + 9 * (3 - level);
    ((va >> shift) & 0x1ff) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4001_0000;

    fn entry(tables: &PageTables, table: usize, index: usize) -> u64 {
        tables.tables[table][index]
    }

    #[test]
    fn one_page_makes_three_tables() {
        let mut tables = PageTables::new(BASE).unwrap();
        tables
            .map_identity(0x4000_1000, GRANULE, Access::ReadWrite)
            .unwrap();
        assert_eq!(tables.root(), BASE);
        assert_eq!(tables.size(), 3 * GRANULE);
        // VA 0x4000_1000: level 1 index 1, level 2 index 0, level 3 index 1.
        assert_eq!(entry(&tables, 0, 1), (BASE + 0x1000) | 0b11);
        assert_eq!(entry(&tables, 1, 0), (BASE + 0x2000) | 0b11);
        // UXN, PXN, AF, Inner Shareable, AP = 00 (EL1 read and write).
        assert_eq!(entry(&tables, 2, 1), 0x0060_0000_4000_1703);
        let bytes = tables.bytes();
        assert_eq!(bytes.len(), 3 * 4096);
        assert_eq!(bytes[8..16], ((BASE + 0x1000) | 0b11).to_le_bytes());
    }

    #[test]
    fn access_sets_ap_and_execute_never() {
        let mut tables = PageTables::new(BASE).unwrap();
        let accesses = [
            Access::ReadOnly,
            Access::ReadWrite,
            Access::ReadExecute,
            Access::ReadWriteExecute,
        ];
        for (n, access) in (0..).zip(accesses) {
            tables
                .map_identity(0x4000_0000 + n * GRANULE, GRANULE, access)
                .unwrap();
        }
        let attributes: Vec<u64> = (0..4).map(|n| entry(&tables, 2, n) & !ADDRESS).collect();
        assert_eq!(
            attributes,
            [
                0x0060_0000_0000_0783, // UXN, PXN, AP = 10 (EL1 read-only)
                0x0060_0000_0000_0703, // UXN, PXN, AP = 00
                0x0040_0000_0000_0783, // UXN, AP = 10
                0x0040_0000_0000_0703, // UXN, AP = 00
            ]
        );
    }

    #[test]
    fn user_access_sets_ap_and_execute_never() {
        let mut tables = PageTables::new(BASE).unwrap();
        let accesses = [
            Access::UserReadOnly,
            Access::UserReadWrite,
            Access::UserReadExecute,
        ];
        for (n, access) in (0..).zip(accesses) {
            tables
                .map_identity(0x4000_0000 + n * GRANULE, GRANULE, access)
                .unwrap();
        }
        let attributes: Vec<u64> = (0..3).map(|n| entry(&tables, 2, n) & !ADDRESS).collect();
        assert_eq!(
            attributes,
            [
                0x0060_0000_0000_07c3, // UXN, PXN, AP = 11 (EL0 and EL1 read-only)
                0x0060_0000_0000_0743, // UXN, PXN, AP = 01 (EL0 and EL1 read and write)
                0x0020_0000_0000_07c3, // PXN, AP = 11: only EL0 executes
            ]
        );
        assert!(Access::UserReadOnly.user_can_read());
        assert!(!Access::ReadWriteExecute.user_can_read());
    }

    #[test]
    fn translates_mapped_addresses() {
        let mut tables = PageTables::new(BASE).unwrap();
        tables
            .map(0x1000, 0x4000_2000, 2 * GRANULE, Access::UserReadWrite)
            .unwrap();
        tables
            .map_identity(0x4000_0000, GRANULE, Access::ReadExecute)
            .unwrap();
        assert_eq!(
            tables.translate(0x1234),
            Some(Translation {
                ipa: 0x4000_2234,
                access: Access::UserReadWrite
            })
        );
        assert_eq!(tables.translate(0x2fff).map(|t| t.ipa), Some(0x4000_3fff));
        assert_eq!(
            tables.translate(0x4000_0010).map(|t| t.access),
            Some(Access::ReadExecute)
        );
        assert_eq!(tables.translate(0x3000), None);
        assert_eq!(tables.translate(0x8000_0000), None);
        assert_eq!(tables.translate(1 << VA_BITS), None);
    }

    #[test]
    fn mappings_share_tables_where_they_can() {
        let mut tables = PageTables::new(BASE).unwrap();
        tables
            .map_identity(0x4000_0000, 4 * GRANULE, Access::ReadWrite)
            .unwrap();
        // The same level 3 table.
        tables
            .map_identity(0x4010_0000, GRANULE, Access::ReadOnly)
            .unwrap();
        assert_eq!(tables.size(), 3 * GRANULE);
        // Another 2 MiB region: a new level 3 table.
        tables
            .map_identity(0x4020_0000, GRANULE, Access::ReadOnly)
            .unwrap();
        assert_eq!(tables.size(), 4 * GRANULE);
        // Another 1 GiB region: new level 2 and level 3 tables.
        tables
            .map_identity(0x8000_0000, GRANULE, Access::ReadOnly)
            .unwrap();
        assert_eq!(tables.size(), 6 * GRANULE);
    }

    #[test]
    fn maps_a_virtual_address_to_another_ipa() {
        let mut tables = PageTables::new(BASE).unwrap();
        tables
            .map(0x1000, 0x4000_2000, GRANULE, Access::ReadOnly)
            .unwrap();
        assert_eq!(entry(&tables, 2, 1) & ADDRESS, 0x4000_2000);
    }

    #[test]
    fn rejects_bad_mappings() {
        assert_eq!(
            PageTables::new(BASE + 8).unwrap_err(),
            MapError::UnalignedBase { base: BASE + 8 }
        );
        assert_eq!(
            PageTables::new(IPA_LIMIT).unwrap_err(),
            MapError::TablesOutOfRange {
                base: IPA_LIMIT,
                size: GRANULE
            }
        );
        let mut tables = PageTables::new(BASE).unwrap();
        assert_eq!(
            tables.map(0x10, 0x10, GRANULE, Access::ReadOnly),
            Err(MapError::Unaligned {
                va: 0x10,
                ipa: 0x10,
                size: GRANULE
            })
        );
        assert!(tables.map(0, 0, 0, Access::ReadOnly).is_err());
        let top = (1 << VA_BITS) - GRANULE;
        tables.map(top, 0, GRANULE, Access::ReadOnly).unwrap();
        assert_eq!(
            tables.map(top, 0, 2 * GRANULE, Access::ReadOnly),
            Err(MapError::OutOfRange {
                va: top,
                ipa: 0,
                size: 2 * GRANULE
            })
        );
        assert_eq!(
            tables.map(0x1000, IPA_LIMIT, GRANULE, Access::ReadOnly),
            Err(MapError::OutOfRange {
                va: 0x1000,
                ipa: IPA_LIMIT,
                size: GRANULE
            })
        );
        tables
            .map(0x2000, IPA_LIMIT - GRANULE, GRANULE, Access::ReadOnly)
            .unwrap();
    }

    #[test]
    fn rejects_a_page_that_is_mapped() {
        let mut tables = PageTables::new(BASE).unwrap();
        tables
            .map_identity(0x4000_1000, GRANULE, Access::ReadOnly)
            .unwrap();
        let before = tables.bytes();
        assert_eq!(
            tables.map_identity(0x4000_0000, 2 * GRANULE, Access::ReadWrite),
            Err(MapError::AlreadyMapped { va: 0x4000_1000 })
        );
        // The failed map wrote nothing.
        assert_eq!(tables.bytes(), before);
    }

    #[test]
    fn tables_must_fit_below_the_ipa_limit() {
        // Room for the level 1 table and one more table.
        let base = IPA_LIMIT - 2 * GRANULE;
        let mut tables = PageTables::new(base).unwrap();
        let before = tables.bytes();
        // A map needs a level 2 and a level 3 table.
        assert_eq!(
            tables.map_identity(0x4000_0000, GRANULE, Access::ReadOnly),
            Err(MapError::TablesOutOfRange {
                base,
                size: 3 * GRANULE
            })
        );
        assert_eq!(tables.bytes(), before);
    }

    #[test]
    fn error_messages() {
        let messages = [
            (
                MapError::UnalignedBase { base: 0x10 },
                "the table base 0x10 is not a multiple of 4 KiB",
            ),
            (
                MapError::Unaligned {
                    va: 0x10,
                    ipa: 0x20,
                    size: 0x1000,
                },
                "cannot map VA 0x10 to IPA 0x20 with size 0x1000: the addresses and the size \
                 must be multiples of 4 KiB, and the size must not be zero",
            ),
            (
                MapError::OutOfRange {
                    va: 0,
                    ipa: 1 << 36,
                    size: 0x1000,
                },
                "cannot map VA 0x0 to IPA 0x1000000000 with size 0x1000: virtual addresses must \
                 be below 2^39 and IPAs below 2^36",
            ),
            (
                MapError::TablesOutOfRange {
                    base: 0xf_ffff_e000,
                    size: 0x3000,
                },
                "the tables at IPA 0xfffffe000 would need 0x3000 bytes, which pass the IPA limit \
                 2^36",
            ),
            (
                MapError::AlreadyMapped { va: 0x4000_1000 },
                "VA 0x40001000 is already mapped",
            ),
        ];
        for (error, message) in messages {
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn register_values() {
        assert_eq!(MAIR_EL1 & 0xff, 0xff);
        assert_eq!(TCR_EL1 & 0x3f, 25, "T0SZ");
        assert_eq!((TCR_EL1 >> 14) & 0b11, 0b00, "TG0");
        assert_eq!((TCR_EL1 >> 23) & 1, 1, "EPD1");
        assert_eq!((TCR_EL1 >> 30) & 0b11, 0b10, "TG1");
        assert_eq!((TCR_EL1 >> 32) & 0b111, 0b001, "IPS");
        assert_eq!(TCR_EL1, 0x1_8080_3519);
        assert_eq!(SCTLR_EL1, 0x34d0_d805);
        assert_eq!(SCTLR_EL1 & 0b10, 0, "A");
    }

    #[test]
    fn protect_changes_only_the_access() {
        let mut tables = PageTables::new(0x4000_0000).unwrap();
        tables
            .map(0x10_0000, 0x50_0000, 0x2000, Access::UserReadWrite)
            .unwrap();
        tables
            .protect(0x10_1000, 0x1000, Access::UserReadOnly)
            .unwrap();
        let access = |va| tables.translate(va).unwrap().access;
        assert_eq!(access(0x10_0000), Access::UserReadWrite);
        assert_eq!(access(0x10_1000), Access::UserReadOnly);
        assert_eq!(tables.translate(0x10_1234).unwrap().ipa, 0x50_1234);
    }

    #[test]
    fn protect_back_to_read_and_write_and_to_no_access() {
        let mut tables = PageTables::new(0x4000_0000).unwrap();
        tables
            .map(0x10_0000, 0x50_0000, 0x1000, Access::UserReadWrite)
            .unwrap();
        let access = |tables: &PageTables| tables.translate(0x10_0000).unwrap().access;
        tables
            .protect(0x10_0000, 0x1000, Access::UserReadOnly)
            .unwrap();
        tables
            .protect(0x10_0000, 0x1000, Access::UserReadWrite)
            .unwrap();
        assert_eq!(access(&tables), Access::UserReadWrite);
        tables.protect(0x10_0000, 0x1000, Access::ReadOnly).unwrap();
        assert_eq!(access(&tables), Access::ReadOnly);
        assert!(!access(&tables).user_can_read());
    }

    #[test]
    fn unmap_removes_the_pages_and_a_new_map_can_use_them() {
        let mut tables = PageTables::new(0x4000_0000).unwrap();
        tables
            .map(0x10_0000, 0x50_0000, 0x2000, Access::UserReadWrite)
            .unwrap();
        tables.unmap(0x10_1000, 0x1000).unwrap();
        assert!(tables.translate(0x10_0000).is_some());
        assert!(tables.translate(0x10_1000).is_none());
        assert_eq!(
            tables.unmap(0x10_0000, 0x2000),
            Err(MapError::NotMapped { va: 0x10_1000 })
        );
        // The failed unmap changed nothing.
        assert!(tables.translate(0x10_0000).is_some());
        tables
            .map(0x10_1000, 0x60_0000, 0x1000, Access::UserReadOnly)
            .unwrap();
        assert_eq!(tables.translate(0x10_1000).unwrap().ipa, 0x60_0000);
    }

    #[test]
    fn protect_of_an_unmapped_page_changes_nothing() {
        let mut tables = PageTables::new(0x4000_0000).unwrap();
        tables
            .map(0x10_0000, 0x50_0000, 0x1000, Access::UserReadWrite)
            .unwrap();
        let error = tables
            .protect(0x10_0000, 0x2000, Access::UserReadOnly)
            .unwrap_err();
        assert_eq!(error, MapError::NotMapped { va: 0x10_1000 });
        assert_eq!(
            tables.translate(0x10_0000).unwrap().access,
            Access::UserReadWrite
        );
    }

    #[test]
    fn index_uses_nine_bits_for_each_level() {
        let va = (0x1ab << 30) | (0x0cd << 21) | (0x0ef << 12) | 0x123;
        assert_eq!(index(va, 1), 0x1ab);
        assert_eq!(index(va, 2), 0x0cd);
        assert_eq!(index(va, 3), 0x0ef);
    }
}
