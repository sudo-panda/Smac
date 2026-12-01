// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The shared fonts of pl:u: six TrueType fonts, one for each shared font
//! type, in 17 MiB of shared memory. Smac makes them at build time from
//! open fonts (scripts/shared_fonts.py):
//!
//! 0. Standard: BIZ UDGothic, a universal-design Japanese font with Latin.
//! 1. ChineseSimplified: Noto Sans SC, the characters of GB2312.
//! 2. ExtendedChineseSimplified: a font with only a space.
//! 3. ChineseTraditional: Noto Sans TC, the characters of Big5.
//! 4. Korean: Noto Sans KR, the characters of KS X 1001.
//! 5. NintendoExtended: a font with only a space. No open font has the
//!    Nintendo glyphs.
//!
//! In the shared memory, each font follows the other, each after an
//! 8-byte header: the u32 0x18029a7f, and the size of the font XOR
//! 0x49621806 as a big-endian u32 (Ryujinx SharedFontManager.cs,
//! WriteMagicAndSize). The offset of a font is that of its data, after
//! the header (Ryujinx GetSharedMemoryAddressOffset).

include!(concat!(env!("OUT_DIR"), "/shared_fonts.rs"));

/// The size of the shared memory of the fonts (libnx pl.c,
/// SHAREDMEMFONT_SIZE).
pub const SHARED_MEMORY_SIZE: u64 = 0x110_0000;

/// The first word of the header of a font.
const MAGIC: u32 = 0x1802_9a7f;
/// The key of the size in the header of a font.
const SIZE_KEY: u32 = 0x4962_1806;
const HEADER_SIZE: usize = 8;

/// Where a font is in the shared memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub size: u32,
}

/// The region of each font, by type.
pub fn regions() -> [Region; 6] {
    let mut offset = 0;
    FONTS.map(|font| {
        let region = Region {
            offset: (offset + HEADER_SIZE) as u32,
            size: font.len() as u32,
        };
        offset += HEADER_SIZE + font.len();
        region
    })
}

/// The bytes of the shared memory, up to the end of the last font.
pub fn shared_memory() -> Vec<u8> {
    let mut bytes = Vec::new();
    for font in FONTS {
        bytes.extend_from_slice(&MAGIC.to_le_bytes());
        bytes.extend_from_slice(&(font.len() as u32 ^ SIZE_KEY).to_be_bytes());
        bytes.extend_from_slice(font);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each font is a TrueType font with glyf outlines: sfnt version
    /// 0x00010000 (OpenType specification, "Organization of an OpenType
    /// Font").
    #[test]
    fn each_font_is_a_truetype_font() {
        for (index, font) in FONTS.iter().enumerate() {
            assert_eq!(font[..4], [0, 1, 0, 0], "font {index}");
            let tables = u16::from_be_bytes([font[4], font[5]]) as usize;
            let has = |tag: &[u8]| (0..tables).any(|i| &font[12 + 16 * i..16 + 16 * i] == tag);
            assert!(has(b"glyf") && has(b"cmap"), "font {index}");
        }
        // The CJK fonts have thousands of glyphs; the two others only a
        // space and .notdef.
        let sizes = FONTS.map(<[u8]>::len);
        assert!(sizes[0] > 4_000_000 && sizes[3] > 4_000_000, "{sizes:?}");
        assert!(sizes[1] > 2_000_000 && sizes[4] > 2_000_000, "{sizes:?}");
        assert!(sizes[2] < 4096 && sizes[5] < 4096, "{sizes:?}");
    }

    #[test]
    fn the_fonts_follow_their_headers_in_the_shared_memory() {
        let memory = shared_memory();
        assert!(memory.len() as u64 <= SHARED_MEMORY_SIZE);
        let regions = regions();
        assert_eq!(regions[0].offset, 8);
        for (font, region) in FONTS.iter().zip(regions) {
            let (offset, size) = (region.offset as usize, region.size as usize);
            assert_eq!(&memory[offset..offset + size], *font);
            assert_eq!(memory[offset - 8..offset - 4], [0x7f, 0x9a, 0x02, 0x18]);
            let encoded = u32::from_be_bytes(memory[offset - 4..offset].try_into().unwrap());
            assert_eq!(encoded ^ 0x4962_1806, region.size);
        }
        let last = regions[5];
        assert_eq!(memory.len(), (last.offset + last.size) as usize);
    }
}
