// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Texture headers (TIC entries) of the 3D engine: 32 bytes that describe
//! a texture. The fields are those of NVIDIA's TEXHEAD_BL (block linear)
//! and TEXHEAD_PITCH headers (open-gpu-doc and Mesa, clb097tex.h), which
//! Ampere still uses (Mesa nil/descriptor.rs writes them for every class
//! from Maxwell to Ampere).

/// The memory layout of a texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Block linear, in blocks of 2^`block_height_log2` GOBs
    /// (GOBS_PER_BLOCK_HEIGHT).
    BlockLinear { block_height_log2: u32 },
    /// Rows `pitch` bytes apart (PITCH_BITS20TO5).
    Pitch { pitch: u32 },
}

/// A decoded texture header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureHeader {
    /// The GPU address of the texture.
    pub address: u64,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub layout: Layout,
    /// GOBS_PER_BLOCK_DEPTH of a block-linear texture: log2 of the slices
    /// of GOBs in a block (0 for pitch textures).
    pub block_depth_log2: u32,
    /// COMPONENTS: the sizes of the components, or a compressed format.
    pub components: u32,
    /// R, G, B and A DATA_TYPE (1 SNORM, 2 UNORM, 3 SINT, 4 UINT, 7 FLOAT).
    pub data_types: [u32; 4],
    /// X, Y, Z and W SOURCE (0 zero, 2 R, 3 G, 4 B, 5 A, 6 and 7 one).
    pub swizzle: [u32; 4],
    /// TEXTURE_TYPE (1 2D, 5 2D array, 7 2D without mipmaps, ...).
    pub texture_type: u32,
    /// S_R_G_B_CONVERSION.
    pub srgb: bool,
    /// MAX_MIP_LEVEL.
    pub max_mip_level: u32,
}

/// The HEADER_VERSION values of the two layouts (clb097tex.h).
const HEADER_VERSION_PITCH: u32 = 2;
const HEADER_VERSION_BLOCKLINEAR: u32 = 3;

/// The bits `high:low` (inclusive, as MW(high:low) in clb097tex.h) of the
/// 256-bit header `words`. A field lies in one word, or in two at most.
fn field(words: &[u32; 8], high: u32, low: u32) -> u32 {
    let width = high - low + 1;
    let (word, shift) = ((low / 32) as usize, low % 32);
    let mut value = u64::from(words[word]) >> shift;
    if shift + width > 32 {
        value |= u64::from(words[word + 1]) << (32 - shift);
    }
    (value & ((1 << width) - 1)) as u32
}

impl TextureHeader {
    /// Decodes the header `words`, or gives what it cannot decode: the
    /// one-dimensional buffer and color key headers.
    pub fn decode(words: &[u32; 8]) -> Result<TextureHeader, String> {
        let version = field(words, 87, 85);
        let (address, layout) = match version {
            HEADER_VERSION_BLOCKLINEAR => (
                u64::from(field(words, 63, 41)) << 9 | u64::from(field(words, 79, 64)) << 32,
                Layout::BlockLinear {
                    block_height_log2: field(words, 101, 99),
                },
            ),
            HEADER_VERSION_PITCH => (
                u64::from(field(words, 63, 37)) << 5 | u64::from(field(words, 79, 64)) << 32,
                Layout::Pitch {
                    pitch: field(words, 111, 96) << 5,
                },
            ),
            version => return Err(format!("the texture header version {version}")),
        };
        Ok(TextureHeader {
            address,
            width: field(words, 143, 128) + 1,
            height: field(words, 175, 160) + 1,
            depth: field(words, 189, 176) + 1,
            layout,
            block_depth_log2: if version == HEADER_VERSION_BLOCKLINEAR {
                field(words, 104, 102)
            } else {
                0
            },
            components: field(words, 6, 0),
            data_types: [
                field(words, 9, 7),
                field(words, 12, 10),
                field(words, 15, 13),
                field(words, 18, 16),
            ],
            swizzle: [
                field(words, 21, 19),
                field(words, 24, 22),
                field(words, 27, 25),
                field(words, 30, 28),
            ],
            texture_type: field(words, 154, 151),
            srgb: field(words, 150, 150) == 1,
            max_mip_level: field(words, 127, 124),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets the bits `high:low` of `words` to `value`.
    fn set(words: &mut [u32; 8], high: u32, low: u32, value: u64) {
        for bit in low..=high {
            let (word, shift) = ((bit / 32) as usize, bit % 32);
            words[word] &= !(1 << shift);
            words[word] |= (((value >> (bit - low)) & 1) as u32) << shift;
        }
    }

    #[test]
    fn decodes_a_block_linear_header() {
        let mut words = [0; 8];
        // A8B8G8R8 UNORM, sources R, G, B, A, at 0x12_3456_7a00, 2560 by
        // 1440, blocks of 16 GOBs, 2D, sRGB.
        set(&mut words, 6, 0, 0x08);
        for (i, low) in [7, 10, 13, 16].into_iter().enumerate() {
            set(&mut words, low + 2, low, 2);
            set(
                &mut words,
                21 + 3 * i as u32,
                19 + 3 * i as u32,
                2 + i as u64,
            );
        }
        set(&mut words, 63, 41, 0x3456_7a00 >> 9);
        set(&mut words, 79, 64, 0x12);
        set(&mut words, 87, 85, 3);
        set(&mut words, 101, 99, 4);
        set(&mut words, 143, 128, 2559);
        set(&mut words, 150, 150, 1);
        set(&mut words, 154, 151, 1);
        set(&mut words, 175, 160, 1439);
        let header = TextureHeader::decode(&words).unwrap();
        assert_eq!(header.address, 0x12_3456_7a00);
        assert_eq!((header.width, header.height, header.depth), (2560, 1440, 1));
        assert_eq!(
            header.layout,
            Layout::BlockLinear {
                block_height_log2: 4
            }
        );
        assert_eq!(header.components, 0x08);
        assert_eq!(header.data_types, [2; 4]);
        assert_eq!(header.swizzle, [2, 3, 4, 5]);
        assert_eq!(header.texture_type, 1);
        assert!(header.srgb);
    }

    #[test]
    fn decodes_a_pitch_header_and_refuses_others() {
        let mut words = [0; 8];
        set(&mut words, 63, 37, 0x1000 >> 5);
        set(&mut words, 87, 85, 2);
        set(&mut words, 111, 96, 0x400 >> 5);
        let header = TextureHeader::decode(&words).unwrap();
        assert_eq!(header.address, 0x1000);
        assert_eq!(header.layout, Layout::Pitch { pitch: 0x400 });
        set(&mut words, 87, 85, 0);
        assert_eq!(
            TextureHeader::decode(&words),
            Err("the texture header version 0".into())
        );
    }
}
