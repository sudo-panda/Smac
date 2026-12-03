// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Block-linear surfaces: GOBs (groups of bytes) of 64 bytes by 8 rows,
//! 512 bytes in memory, in blocks of 2^n GOBs on top of each other.
//!
//! In a GOB, the bytes of row `y` at byte `x` are at offset bits: x bits 3:0
//! at 3:0, y bit 0 at 4, x bit 4 at 5, y bits 2:1 at 7:6, and x bit 5 at 8
//! (libnx display/framebuffer.c, _convertGobTo16Bx2; Mesa nil/tiling.rs).
//! The Switch 2 swaps offset bits 5 and 6 (Lichii
//! video_core/textures/decoders.cpp, NativeGobOffset; NX2_NOTES.md row
//! 69), which moves 16-byte units inside the GOB.

pub const GOB_WIDTH: usize = 64;
pub const GOB_HEIGHT: usize = 8;
pub const GOB_SIZE: usize = GOB_WIDTH * GOB_HEIGHT;

/// The offset of byte `x` (below 64) of row `y` (below 8) in a GOB, with
/// the bit swap of the Switch 2 if `switch2`.
pub fn gob_offset(x: usize, y: usize, switch2: bool) -> usize {
    let offset =
        (x & 15) | (y & 1) << 4 | (x >> 4 & 1) << 5 | (y >> 1 & 3) << 6 | (x >> 5 & 1) << 8;
    if !switch2 {
        return offset;
    }
    let difference = (offset >> 5 ^ offset >> 6) & 1;
    offset ^ difference << 5 ^ difference << 6
}

/// The size in bytes of a block-linear surface of `height` rows of
/// `row_bytes` bytes, in blocks of 2^`block_height_log2` GOBs.
pub fn block_linear_size(row_bytes: usize, height: usize, block_height_log2: u32) -> usize {
    let block_height = GOB_HEIGHT << block_height_log2;
    row_bytes.next_multiple_of(GOB_WIDTH) * height.next_multiple_of(block_height)
}

/// The block height (log2 of the number of GOBs) of a mip level of `rows`
/// rows of a texture whose level 0 has blocks of 2^`block_height_log2`
/// GOBs: the block height is halved while half a block holds all the rows
/// (Mesa nil/tiling.rs, `Tiling::choose`, does the same for each level).
pub fn level_block_height_log2(rows: usize, block_height_log2: u32) -> u32 {
    let mut log2 = block_height_log2;
    while log2 > 0 && rows <= GOB_HEIGHT << (log2 - 1) {
        log2 -= 1;
    }
    log2
}

/// The bytes from one layer of a block-linear array texture to the next:
/// the sizes of its `levels` mip levels, aligned to a block of level 0. The
/// texture is `width` by `height` pixels in blocks of `block_width` by
/// `block_height` pixels of `block_bytes` bytes, in blocks of
/// 2^`block_height_log2` GOBs.
pub fn layer_stride(
    width: usize,
    height: usize,
    (block_bytes, block_width, block_height): (usize, usize, usize),
    levels: u32,
    block_height_log2: u32,
) -> usize {
    let mut size = 0;
    for level in 0..levels {
        let wide = (width >> level).max(1).div_ceil(block_width);
        let rows = (height >> level).max(1).div_ceil(block_height);
        let gobs_log2 = if level == 0 {
            block_height_log2
        } else {
            level_block_height_log2(rows, block_height_log2)
        };
        size += block_linear_size(wide * block_bytes, rows, gobs_log2);
    }
    let rows = height.div_ceil(block_height);
    size.next_multiple_of(GOB_SIZE << level_block_height_log2(rows, block_height_log2))
}

/// The size in bytes of a block-linear 3D surface of `depth` slices of
/// `height` rows of `row_bytes` bytes, in blocks of 2^`block_height_log2`
/// GOBs high and 2^`block_depth_log2` slices deep.
pub fn block_linear_size_3d(
    row_bytes: usize,
    height: usize,
    depth: usize,
    block_height_log2: u32,
    block_depth_log2: u32,
) -> usize {
    block_linear_size(row_bytes, height, block_height_log2)
        * depth.next_multiple_of(1 << block_depth_log2)
}

/// The linear slices of a block-linear 3D surface (as `block_linear_size_3d`
/// lays it out): in a block the GOBs go down Y, then on in Z; blocks go
/// along X, then down Y, then on in Z (Mesa nil/tiling.rs). Bytes past the
/// end of `tiled` read as 0.
pub fn deswizzle_3d(
    tiled: &[u8],
    row_bytes: usize,
    height: usize,
    depth: usize,
    (block_height_log2, block_depth_log2): (u32, u32),
    switch2: bool,
) -> Vec<Vec<u8>> {
    let gobs_in_row = row_bytes.div_ceil(GOB_WIDTH);
    let block_height = GOB_HEIGHT << block_height_log2;
    let block_bytes = GOB_SIZE << (block_height_log2 + block_depth_log2);
    let blocks_high = height.div_ceil(block_height);
    let slice_of_blocks = gobs_in_row * blocks_high * block_bytes;
    (0..depth)
        .map(|z| {
            let base = (z >> block_depth_log2) * slice_of_blocks
                + ((z & ((1 << block_depth_log2) - 1)) << block_height_log2) * GOB_SIZE;
            let mut linear = vec![0; row_bytes * height];
            for y in 0..height {
                let row_start = base
                    + y / block_height * gobs_in_row * block_bytes
                    + y % block_height / GOB_HEIGHT * GOB_SIZE;
                for x in (0..row_bytes).step_by(16) {
                    let start = row_start
                        + x / GOB_WIDTH * block_bytes
                        + gob_offset(x % GOB_WIDTH, y % GOB_HEIGHT, switch2);
                    let length = 16.min(row_bytes - x);
                    if let Some(source) = tiled.get(start..start + length) {
                        linear[y * row_bytes + x..y * row_bytes + x + length]
                            .copy_from_slice(source);
                    }
                }
            }
            linear
        })
        .collect()
}

/// The linear rows of `height` rows of `row_bytes` bytes of the
/// block-linear surface `tiled`, in blocks of 2^`block_height_log2` GOBs.
/// Bytes past the end of `tiled` read as 0.
pub fn deswizzle(
    tiled: &[u8],
    row_bytes: usize,
    height: usize,
    block_height_log2: u32,
    switch2: bool,
) -> Vec<u8> {
    let gobs_in_row = row_bytes.div_ceil(GOB_WIDTH);
    let gobs_per_block = 1 << block_height_log2;
    let block_height = GOB_HEIGHT * gobs_per_block;
    let mut linear = vec![0; row_bytes * height];
    for y in 0..height {
        let block_row = y / block_height;
        let gob_in_block = (y % block_height) / GOB_HEIGHT;
        for x in (0..row_bytes).step_by(16) {
            let gob = (block_row * gobs_in_row + x / GOB_WIDTH) * gobs_per_block + gob_in_block;
            let start = gob * GOB_SIZE + gob_offset(x % GOB_WIDTH, y % GOB_HEIGHT, switch2);
            let length = 16.min(row_bytes - x);
            let out = &mut linear[y * row_bytes + x..y * row_bytes + x + length];
            if let Some(source) = tiled.get(start..start + length) {
                out.copy_from_slice(source);
            }
        }
    }
    linear
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_2_swaps_offset_bits_5_and_6() {
        // x bit 4 is offset bit 5, and y bit 1 is offset bit 6.
        assert_eq!(gob_offset(16, 0, false), 0x20);
        assert_eq!(gob_offset(0, 2, false), 0x40);
        assert_eq!(gob_offset(16, 0, true), 0x40);
        assert_eq!(gob_offset(0, 2, true), 0x20);
        assert_eq!(gob_offset(16, 2, true), 0x60);
        assert_eq!(gob_offset(63, 7, true), gob_offset(63, 7, false));
        // Each offset of a GOB once.
        for switch2 in [false, true] {
            let mut seen = [false; GOB_SIZE];
            for y in 0..GOB_HEIGHT {
                for x in 0..GOB_WIDTH {
                    let offset = gob_offset(x, y, switch2);
                    assert!(!seen[offset]);
                    seen[offset] = true;
                }
            }
        }
    }

    #[test]
    fn array_layers_hold_their_mip_levels() {
        // 64 by 64 RGBA8 in blocks of 8 GOBs: level 0 is 256 bytes by 64
        // rows; level 1 is 128 bytes by 32 rows in blocks of 4 GOBs.
        assert_eq!(layer_stride(64, 64, (4, 1, 1), 1, 3), 256 * 64);
        assert_eq!(layer_stride(64, 64, (4, 1, 1), 2, 3), 256 * 64 + 128 * 32);
        // 16 rows in blocks of 16 GOBs: level 0 takes a whole block of 128
        // rows of 64 bytes.
        assert_eq!(layer_stride(16, 16, (4, 1, 1), 1, 4), 64 * 128);
        assert_eq!(level_block_height_log2(16, 4), 1);
    }

    #[test]
    fn a_3d_surface_has_its_slices_in_blocks() {
        // 64 bytes by 8 rows by 2 slices in blocks of 2 slices: slice 1 is
        // the second GOB.
        let tiled: Vec<u8> = (0..2 * GOB_SIZE).map(|i| (i / GOB_SIZE) as u8).collect();
        assert_eq!(block_linear_size_3d(64, 8, 2, 0, 1), 2 * GOB_SIZE);
        let slices = deswizzle_3d(&tiled, 64, 8, 2, (0, 1), true);
        assert!(slices[0].iter().all(|&byte| byte == 0));
        assert!(slices[1].iter().all(|&byte| byte == 1));
    }

    #[test]
    fn deswizzles_blocks_of_gobs() {
        // Two GOBs wide, blocks of 2 GOBs, 16 rows: the GOB order is (0,
        // 0), (0, 1), (1, 0), (1, 1) by (column, row).
        let (row_bytes, height) = (128, 16);
        let size = block_linear_size(row_bytes, height, 1);
        assert_eq!(size, 4 * GOB_SIZE);
        let tiled: Vec<u8> = (0..size).map(|i| (i / GOB_SIZE) as u8).collect();
        let linear = deswizzle(&tiled, row_bytes, height, 1, true);
        assert_eq!(linear[0], 0);
        assert_eq!(linear[8 * row_bytes], 1);
        assert_eq!(linear[64], 2);
        assert_eq!(linear[8 * row_bytes + 64], 3);
    }
}
