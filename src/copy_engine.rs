// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The data transfer of the copy engine (AMPERE_DMA_COPY_B, clc7b5.h):
//! lines of bytes, or of elements through the component remap, from a
//! pitch or block-linear surface to another.
//!
//! Without the remap, the X sizes (LINE_LENGTH_IN, SET_*_WIDTH and the X
//! origins) are in bytes; with it, they are in elements of COMPONENT_SIZE
//! times the number of components (Mesa nvk_cmd_copy.c,
//! nouveau_copy_rect). Block-linear surfaces use the GOBs of the Switch 2
//! (crate::tiling).

use crate::tiling::{GOB_HEIGHT, GOB_SIZE, GOB_WIDTH, gob_offset};

/// The memory that a copy reads and writes, by GPU address.
pub trait Memory {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), String>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), String>;
}

/// The block-linear layout of a surface: SET_*_BLOCK_SIZE, SET_*_WIDTH,
/// SET_*_HEIGHT, SET_*_DEPTH, SET_*_LAYER and the origin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockLinear {
    /// The width in bytes, or in elements with the remap.
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub layer: u32,
    /// BLOCK_SIZE HEIGHT: log2 of the GOBs in a block.
    pub block_height_log2: u32,
    /// BLOCK_SIZE DEPTH: log2 of the slices of GOBs in a block.
    pub block_depth_log2: u32,
    /// The origin: X in bytes, or in elements with the remap, and Y in rows.
    pub origin_x: u32,
    pub origin_y: u32,
}

/// A source or destination surface: its address (OFFSET_IN or OFFSET_OUT),
/// its row pitch (PITCH_IN or PITCH_OUT) for the pitch layout, and its
/// block-linear layout if it has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Surface {
    pub address: u64,
    pub pitch: u32,
    pub block_linear: Option<BlockLinear>,
}

/// SET_REMAP_COMPONENTS with SET_REMAP_CONST_A and _B.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Remap {
    /// DST_X to DST_W: 0 to 3 a source component, 4 CONST_A, 5 CONST_B and
    /// 6 NO_WRITE.
    pub dst: [u32; 4],
    /// COMPONENT_SIZE in bytes (1 to 4).
    pub component_size: usize,
    pub src_components: usize,
    pub dst_components: usize,
    pub const_a: u32,
    pub const_b: u32,
}

/// One LAUNCH_DMA data transfer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Copy {
    pub src: Surface,
    pub dst: Surface,
    /// LINE_LENGTH_IN: bytes, or elements with the remap.
    pub line_length: u32,
    /// LINE_COUNT, or 1 without MULTI_LINE_ENABLE.
    pub lines: u32,
    pub remap: Option<Remap>,
}

const NO_WRITE: u32 = 6;

impl Remap {
    fn reads_source(&self) -> bool {
        self.dst[..self.dst_components].iter().any(|&sel| sel < 4)
    }

    fn keeps_destination(&self) -> bool {
        self.dst[..self.dst_components].contains(&NO_WRITE)
    }

    /// Writes the destination elements of `dst` from the source elements
    /// of `src`.
    fn apply(&self, src: &[u8], dst: &mut [u8]) {
        let size = self.component_size;
        let (src_element, dst_element) = (size * self.src_components, size * self.dst_components);
        for (element, out) in dst.chunks_exact_mut(dst_element).enumerate() {
            let input = src.get(element * src_element..(element + 1) * src_element);
            for (component, part) in out.chunks_exact_mut(size).enumerate() {
                let value = match self.dst[component] {
                    sel @ 0..=3 => {
                        let sel = sel as usize;
                        match input {
                            Some(input) if sel < self.src_components => {
                                part.copy_from_slice(&input[sel * size..(sel + 1) * size]);
                                continue;
                            }
                            _ => 0,
                        }
                    }
                    4 => self.const_a,
                    5 => self.const_b,
                    _ => continue,
                };
                part.copy_from_slice(&value.to_le_bytes()[..size]);
            }
        }
    }
}

impl Surface {
    /// The runs of contiguous bytes of `length` bytes at byte `x` of row
    /// `y` of the copy: each as (offset in the line, GPU address, length).
    fn runs(&self, element: usize, x: usize, y: u32, length: usize) -> Vec<(usize, u64, usize)> {
        let Some(layout) = self.block_linear else {
            let start = self.address + u64::from(y) * u64::from(self.pitch) + x as u64;
            return vec![(0, start, length)];
        };
        // A block is 1 GOB wide, 2^height GOBs high and 2^depth slices of
        // GOBs deep; in it the GOBs go down Y, then on in Z. Blocks go
        // along X, then down Y, then on in Z (Mesa nil/tiling.rs).
        let width = layout.width as usize * element;
        let gobs_in_row = width.div_ceil(GOB_WIDTH);
        let (height_log2, depth_log2) = (layout.block_height_log2, layout.block_depth_log2);
        let block_bytes = GOB_SIZE << (height_log2 + depth_log2);
        let block_height = GOB_HEIGHT << height_log2;
        let blocks_high = (layout.height as usize).div_ceil(block_height);
        let z = layout.layer as usize;
        let slice = (z >> depth_log2) * gobs_in_row * blocks_high * block_bytes
            + ((z & ((1 << depth_log2) - 1)) << height_log2) * GOB_SIZE;
        let row = (layout.origin_y + y) as usize;
        let (block_row, gob_in_block) = (row / block_height, row % block_height / GOB_HEIGHT);
        let row_start = slice + block_row * gobs_in_row * block_bytes + gob_in_block * GOB_SIZE;
        let mut runs = Vec::new();
        let mut done = 0;
        while done < length {
            let column = layout.origin_x as usize * element + x + done;
            let piece = (16 - column % 16).min(length - done);
            let offset = row_start
                + column / GOB_WIDTH * block_bytes
                + gob_offset(column % GOB_WIDTH, row % GOB_HEIGHT, true);
            runs.push((done, self.address + offset as u64, piece));
            done += piece;
        }
        runs
    }

    fn read_line(
        &self,
        memory: &mut dyn Memory,
        element: usize,
        y: u32,
        line: &mut [u8],
    ) -> Result<(), String> {
        for (at, address, length) in self.runs(element, 0, y, line.len()) {
            memory.read(address, &mut line[at..at + length])?;
        }
        Ok(())
    }

    fn write_line(
        &self,
        memory: &mut dyn Memory,
        element: usize,
        y: u32,
        line: &[u8],
    ) -> Result<(), String> {
        for (at, address, length) in self.runs(element, 0, y, line.len()) {
            memory.write(address, &line[at..at + length])?;
        }
        Ok(())
    }
}

/// Runs `copy` on `memory`.
pub fn run(copy: &Copy, memory: &mut dyn Memory) -> Result<(), String> {
    let (src_element, dst_element) = match copy.remap {
        Some(remap) => (
            remap.component_size * remap.src_components,
            remap.component_size * remap.dst_components,
        ),
        None => (1, 1),
    };
    let elements = copy.line_length as usize;
    let mut src_line = vec![0; elements * src_element];
    let mut dst_line = vec![0; elements * dst_element];
    for y in 0..copy.lines {
        match copy.remap {
            None => {
                copy.src.read_line(memory, 1, y, &mut dst_line)?;
            }
            Some(remap) => {
                if remap.reads_source() {
                    copy.src.read_line(memory, src_element, y, &mut src_line)?;
                }
                if remap.keeps_destination() {
                    copy.dst.read_line(memory, dst_element, y, &mut dst_line)?;
                }
                remap.apply(&src_line, &mut dst_line);
            }
        }
        copy.dst.write_line(memory, dst_element, y, &dst_line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiling::deswizzle;

    /// Memory of 64 KiB at GPU address 0x10000.
    struct Flat(Vec<u8>);

    impl Memory for Flat {
        fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), String> {
            let at = (address - 0x10000) as usize;
            bytes.copy_from_slice(&self.0[at..at + bytes.len()]);
            Ok(())
        }

        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), String> {
            let at = (address - 0x10000) as usize;
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn copies_pitch_lines() {
        let mut memory = Flat((0..0x10000).map(|i| i as u8).collect());
        let copy = Copy {
            src: Surface {
                address: 0x10000,
                pitch: 16,
                block_linear: None,
            },
            dst: Surface {
                address: 0x18000,
                pitch: 8,
                block_linear: None,
            },
            line_length: 4,
            lines: 2,
            remap: None,
        };
        run(&copy, &mut memory).unwrap();
        assert_eq!(memory.0[0x8000..0x8004], [0, 1, 2, 3]);
        assert_eq!(memory.0[0x8008..0x800c], [16, 17, 18, 19]);
        // The bytes between the lines stay.
        assert_eq!(memory.0[0x8004], 4);
    }

    #[test]
    fn a_pitch_to_block_linear_copy_reads_back_with_the_deswizzle() {
        // 128 bytes by 16 rows in blocks of 2 GOBs.
        let mut memory = Flat(vec![0; 0x10000]);
        let pitch: Vec<u8> = (0..128 * 16).map(|i| (i * 7 + i / 128) as u8).collect();
        memory.0[..pitch.len()].copy_from_slice(&pitch);
        let layout = BlockLinear {
            width: 128,
            height: 16,
            depth: 1,
            layer: 0,
            block_height_log2: 1,
            block_depth_log2: 0,
            origin_x: 0,
            origin_y: 0,
        };
        let copy = Copy {
            src: Surface {
                address: 0x10000,
                pitch: 128,
                block_linear: None,
            },
            dst: Surface {
                address: 0x18000,
                pitch: 0,
                block_linear: Some(layout),
            },
            line_length: 128,
            lines: 16,
            remap: None,
        };
        run(&copy, &mut memory).unwrap();
        let tiled = memory.0[0x8000..0x8000 + 4 * GOB_SIZE].to_vec();
        assert_eq!(deswizzle(&tiled, 128, 16, 1, true), pitch);
        // And back, from an origin of (16, 8): 32 bytes of 2 rows.
        let back = Copy {
            src: Surface {
                address: 0x18000,
                pitch: 0,
                block_linear: Some(BlockLinear {
                    origin_x: 16,
                    origin_y: 8,
                    ..layout
                }),
            },
            dst: Surface {
                address: 0x1c000,
                pitch: 32,
                block_linear: None,
            },
            line_length: 32,
            lines: 2,
            remap: None,
        };
        run(&back, &mut memory).unwrap();
        assert_eq!(memory.0[0xc000..0xc020], pitch[8 * 128 + 16..8 * 128 + 48]);
        assert_eq!(memory.0[0xc020..0xc040], pitch[9 * 128 + 16..9 * 128 + 48]);
    }

    #[test]
    fn slices_of_a_3d_surface_go_to_their_gobs() {
        // 64 bytes by 8 rows by 4 slices, in blocks of 1 GOB high and 2
        // slices deep: slice 1 is the second GOB of the first block, and
        // slice 2 the first GOB of the next block slice.
        let mut memory = Flat(vec![0; 0x10000]);
        for z in 0..4u32 {
            memory.0[..512].fill(z as u8 + 1);
            let copy = Copy {
                src: Surface {
                    address: 0x10000,
                    pitch: 64,
                    block_linear: None,
                },
                dst: Surface {
                    address: 0x18000,
                    pitch: 0,
                    block_linear: Some(BlockLinear {
                        width: 64,
                        height: 8,
                        depth: 4,
                        layer: z,
                        block_height_log2: 0,
                        block_depth_log2: 1,
                        origin_x: 0,
                        origin_y: 0,
                    }),
                },
                line_length: 64,
                lines: 8,
                remap: None,
            };
            run(&copy, &mut memory).unwrap();
        }
        for (gob, z) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            assert!(
                memory.0[0x8000 + gob * GOB_SIZE..0x8000 + (gob + 1) * GOB_SIZE]
                    .iter()
                    .all(|&byte| byte == z),
                "GOB {gob}"
            );
        }
    }

    #[test]
    fn the_remap_fills_with_a_constant_and_keeps_no_write_components() {
        let mut memory = Flat(vec![0xee; 0x10000]);
        // Fill 3 elements of 4 bytes with CONST_A.
        let fill = Copy {
            dst: Surface {
                address: 0x10000,
                pitch: 0,
                block_linear: None,
            },
            line_length: 3,
            lines: 1,
            remap: Some(Remap {
                dst: [4, NO_WRITE, NO_WRITE, NO_WRITE],
                component_size: 4,
                src_components: 1,
                dst_components: 1,
                const_a: 0x1234_5678,
                const_b: 0,
            }),
            ..Copy::default()
        };
        run(&fill, &mut memory).unwrap();
        assert_eq!(memory.0[..12], 0x1234_5678u32.to_le_bytes().repeat(3));
        assert_eq!(memory.0[12], 0xee);
        // Two-component elements of 2 bytes: swap the components and keep
        // nothing else.
        memory.0[0x100..0x108].copy_from_slice(&[1, 0, 2, 0, 3, 0, 4, 0]);
        let swap = Copy {
            src: Surface {
                address: 0x10100,
                pitch: 0,
                block_linear: None,
            },
            dst: Surface {
                address: 0x10200,
                pitch: 0,
                block_linear: None,
            },
            line_length: 2,
            lines: 1,
            remap: Some(Remap {
                dst: [1, 0, NO_WRITE, NO_WRITE],
                component_size: 2,
                src_components: 2,
                dst_components: 2,
                const_a: 0,
                const_b: 0,
            }),
        };
        run(&swap, &mut memory).unwrap();
        assert_eq!(memory.0[0x200..0x208], [2, 0, 1, 0, 4, 0, 3, 0]);
    }
}
