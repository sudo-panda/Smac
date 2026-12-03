// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The shader program header (SPH) version 4: 32 words in front of the
//! code of a graphics program.
//!
//! The field positions come from the NVIDIA class header `clc797sph.h`
//! (MIT, in Mesa `src/nouveau/headers/nvidia/classes`): type 1 for the
//! vertex, tessellation and geometry stages (`NVC797_SPHV4T1_*`), type 2
//! for the pixel stage (`NVC797_SPHV4T2_*`). Mesa NAK `sph.rs` writes the
//! same fields.

use super::ShaderError;

/// The size of the header in bytes (NAK `sph.rs`,
/// `SPHV4_SHADER_HEADER_SIZE` words).
pub const HEADER_BYTES: usize = 0x80;

/// The number of generic attribute vectors.
pub const GENERIC_ATTRIBUTES: usize = 32;

/// The interpolation of a pixel shader input component
/// (`NVC797_SPHV4T2_GENERIC_IMAP_X_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelImap {
    Unused,
    Constant,
    Perspective,
    ScreenLinear,
}

/// The fields of a header that the translator uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// `SHADER_TYPE`: 1 vertex, 2 tessellation init, 3 tessellation,
    /// 4 geometry, 5 pixel.
    pub shader_type: u8,
    /// Vertex stage: the components of each generic input vector that the
    /// program reads (`GENERIC_IMAP_X(i)` and following, bit c of entry i).
    pub vtg_inputs: [u8; GENERIC_ATTRIBUTES],
    /// Vertex stage: whether the program reads the vertex index and the
    /// instance index (`IMAP_VERTEX_ID`, `IMAP_INSTANCE_ID`).
    pub reads_vertex_id: bool,
    pub reads_instance_id: bool,
    /// Vertex stage: the position components written (`OMAP_POSITION_*`).
    pub position_out: u8,
    /// Vertex stage: whether the program writes the point size.
    pub point_size_out: bool,
    /// Vertex stage: the components of each generic output vector.
    pub vtg_outputs: [u8; GENERIC_ATTRIBUTES],
    /// Pixel stage: the interpolation of each component of each generic
    /// input vector.
    pub pixel_inputs: [[PixelImap; 4]; GENERIC_ATTRIBUTES],
    /// Pixel stage: the position components read (`IMAP_POSITION_*`).
    pub position_in: u8,
    /// Pixel stage: the components written of each color target
    /// (`OMAP_RED(i)` and following).
    pub targets: [u8; 8],
    /// Pixel stage: whether the program writes the sample mask and the
    /// depth (`OMAP_SAMPLE_MASK`, `OMAP_DEPTH`).
    pub sample_mask_out: bool,
    pub depth_out: bool,
}

fn bit(words: &[u32; 32], n: usize) -> bool {
    words[n / 32] >> (n % 32) & 1 != 0
}

fn field(words: &[u32; 32], start: usize, end: usize) -> u32 {
    (start..end)
        .rev()
        .fold(0, |v, n| (v << 1) | u32::from(bit(words, n)))
}

fn nibble(words: &[u32; 32], start: usize) -> u8 {
    field(words, start, start + 4) as u8
}

/// Parses the header at the start of `program`.
pub fn parse(program: &[u8]) -> Result<Header, ShaderError> {
    let Some(bytes) = program.get(..HEADER_BYTES) else {
        return Err(ShaderError::Header(format!(
            "the program has {:#x} bytes, less than a header",
            program.len()
        )));
    };
    let mut words = [0u32; 32];
    for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*chunk);
    }
    // SPH_TYPE MW(4:0), VERSION MW(9:5), SHADER_TYPE MW(13:10).
    let sph_type = field(&words, 0, 5);
    let version = field(&words, 5, 10);
    let shader_type = field(&words, 10, 14) as u8;
    if version != 4 {
        return Err(ShaderError::Header(format!(
            "header version {version}, not 4"
        )));
    }
    let expected_type = if shader_type == 5 { 2 } else { 1 };
    if sph_type != expected_type || !(1..=5).contains(&shader_type) {
        return Err(ShaderError::Header(format!(
            "header type {sph_type} with shader type {shader_type}"
        )));
    }
    let mut header = Header {
        shader_type,
        vtg_inputs: [0; GENERIC_ATTRIBUTES],
        reads_vertex_id: false,
        reads_instance_id: false,
        position_out: 0,
        point_size_out: false,
        vtg_outputs: [0; GENERIC_ATTRIBUTES],
        pixel_inputs: [[PixelImap::Unused; 4]; GENERIC_ATTRIBUTES],
        position_in: 0,
        targets: [0; 8],
        sample_mask_out: false,
        depth_out: false,
    };
    if shader_type == 5 {
        // IMAP_POSITION_X..W MW(188..191).
        header.position_in = nibble(&words, 188);
        // GENERIC_IMAP_X(i) MW((193+i*8):(192+i*8)), two bits per
        // component.
        for (i, vector) in header.pixel_inputs.iter_mut().enumerate() {
            for (c, imap) in vector.iter_mut().enumerate() {
                let start = 192 + i * 8 + c * 2;
                *imap = match field(&words, start, start + 2) {
                    0 => PixelImap::Unused,
                    1 => PixelImap::Constant,
                    2 => PixelImap::Perspective,
                    _ => PixelImap::ScreenLinear,
                };
            }
        }
        // OMAP_RED(i) MW(576+i*4) and following.
        for (i, target) in header.targets.iter_mut().enumerate() {
            *target = nibble(&words, 576 + i * 4);
        }
        // OMAP_SAMPLE_MASK MW(608), OMAP_DEPTH MW(609).
        header.sample_mask_out = bit(&words, 608);
        header.depth_out = bit(&words, 609);
    } else {
        // GENERIC_IMAP_X(i) MW(192+i*4) and following.
        for (i, vector) in header.vtg_inputs.iter_mut().enumerate() {
            *vector = nibble(&words, 192 + i * 4);
        }
        // IMAP_INSTANCE_ID MW(350), IMAP_VERTEX_ID MW(351).
        header.reads_instance_id = bit(&words, 350);
        header.reads_vertex_id = bit(&words, 351);
        // OMAP_POINT_SIZE MW(427), OMAP_POSITION_X..W MW(428..431).
        header.point_size_out = bit(&words, 427);
        header.position_out = nibble(&words, 428);
        // GENERIC_OMAP_X(i) MW(432+i*4) and following.
        for (i, vector) in header.vtg_outputs.iter_mut().enumerate() {
            *vector = nibble(&words, 432 + i * 4);
        }
    }
    Ok(header)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds a header for tests, from bit positions of `clc797sph.h`.
    pub struct HeaderBuilder(pub [u32; 32]);

    impl HeaderBuilder {
        /// A version 4 header of the shader type `shader_type`.
        pub fn new(shader_type: u32) -> HeaderBuilder {
            let sph_type = if shader_type == 5 { 2 } else { 1 };
            let mut words = [0; 32];
            words[0] = sph_type | (4 << 5) | (shader_type << 10);
            HeaderBuilder(words)
        }

        /// Sets bit `n`.
        pub fn bit(mut self, n: usize) -> HeaderBuilder {
            self.0[n / 32] |= 1 << (n % 32);
            self
        }

        /// Sets the field of `width` bits at `start` to `value`.
        pub fn field(mut self, start: usize, width: usize, value: u32) -> HeaderBuilder {
            for i in 0..width {
                if value >> i & 1 != 0 {
                    self = self.bit(start + i);
                }
            }
            self
        }

        /// The 0x80 bytes of the header.
        pub fn bytes(&self) -> Vec<u8> {
            self.0.iter().flat_map(|w| w.to_le_bytes()).collect()
        }
    }

    #[test]
    fn vertex_header() {
        let header = HeaderBuilder::new(1)
            .field(192 + 4, 4, 0x7) // generic input 1: xyz
            .bit(351) // vertex index
            .field(428, 4, 0xf) // position
            .field(432 + 3 * 4, 4, 0x3) // generic output 3: xy
            .bytes();
        let header = parse(&header).unwrap();
        assert_eq!(header.shader_type, 1);
        assert_eq!(header.vtg_inputs[1], 0x7);
        assert!(header.reads_vertex_id);
        assert!(!header.reads_instance_id);
        assert_eq!(header.position_out, 0xf);
        assert_eq!(header.vtg_outputs[3], 0x3);
        assert_eq!(header.vtg_outputs[0], 0);
    }

    #[test]
    fn pixel_header() {
        let header = HeaderBuilder::new(5)
            .field(192 + 2 * 8, 8, 0b01_01_10_10) // generic 2: zw constant, xy perspective
            .field(576 + 4, 4, 0xf) // color target 1
            .bit(609)
            .bytes();
        let header = parse(&header).unwrap();
        assert_eq!(header.shader_type, 5);
        assert_eq!(
            header.pixel_inputs[2],
            [
                PixelImap::Perspective,
                PixelImap::Perspective,
                PixelImap::Constant,
                PixelImap::Constant
            ]
        );
        assert_eq!(header.targets, [0, 0xf, 0, 0, 0, 0, 0, 0]);
        assert!(header.depth_out);
    }

    #[test]
    fn wrong_version_is_an_error() {
        let mut header = HeaderBuilder::new(1);
        header.0[0] = 1 | (3 << 5) | (1 << 10);
        assert!(parse(&header.bytes()).is_err());
        assert!(parse(&[0; 0x40]).is_err());
    }
}
