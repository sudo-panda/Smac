// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The shader translator: Ampere (SM86, the Volta+ 128-bit encoding)
//! graphics programs to Metal Shading Language.
//!
//! `translate` takes the bytes from the program address (the 0x80-byte
//! shader program header, then the code) and gives MSL source with one
//! entry function, `smac_main`, and the resources that it uses.
//!
//! Bindings of the generated function:
//!
//! - Constant buffer `constant_buffers[i]` at `[[buffer(i)]]`, as
//!   `constant uint*`.
//! - The global memory table, if `global_memory_buffer` is set, at that
//!   buffer slot: `ulong4` entries, entry 0 holds the number of ranges in
//!   x, and each entry after it is a range of guest GPU memory (x the GPU
//!   address, y the size in bytes, z the Metal GPU address of its first
//!   byte, from `MTLBuffer.gpuAddress`).
//! - Buffer slots from `buffer_slots` up are free for the vertex buffers
//!   of the vertex descriptor.
//! - Texture binding i at `[[texture(slot)]]` and `[[sampler(slot)]]`; its
//!   32-bit handle is in constant buffer `cbuf` at byte `offset`.
//! - Vertex inputs are `float4` at `[[attribute(n)]]` for generic
//!   attribute n. Vertex outputs are `[[position]]`, `float4` varyings
//!   `[[user(locn<n>)]]`, `[[point_size]]`, and `float smac_inv_w
//!   [[user(smac_inv_w)]]` (1 / clip w, which the pixel stage reads to
//!   emulate the IPA of the hardware). Pixel outputs are `float4` at
//!   `[[color(n)]]`, `[[depth(any)]]` and `[[sample_mask]]`.
//! - Function constant 0, `bool smac_depth_minus_one_to_one`: set it when
//!   the guest uses clip-space depth -w..w (the OpenGL convention); the
//!   vertex stage then maps z to Metal's 0..w with z' = (z + w) / 2. The
//!   viewport transform (including the direction of y) is the renderer's.
//!
//! The renderer compiles the source without fast math
//! (`MTLMathMode.safe`): the emulation of rounding toward zero and NaN
//! comparisons depends on exact IEEE arithmetic.
//!
//! Limits of this version: vertex attributes and textures are float
//! (integer formats need other Metal types); constant buffer reads are not
//! bounds-checked (the hardware reads zero past the end, Metal reads are
//! undefined there, so the renderer binds the full buffer); an indirect
//! branch (BRX) makes every instruction a `case`, and a target outside the
//! code ends the thread; a sample with implicit derivatives in divergent
//! control flow follows Metal's rules, not the hardware's.

pub mod code;
pub mod decode;
pub mod msl;
pub mod sph;
pub mod word;

use std::fmt;

/// A shader stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
}

/// The interpolation of a pixel stage input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interpolation {
    /// The value of the provoking vertex.
    Flat,
    /// Interpolated with perspective correction.
    Perspective,
    /// Interpolated linearly in screen space.
    Linear,
}

/// An input of the generated function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// Vertex stage: generic attribute n, a `float4` at `[[attribute(n)]]`.
    Attribute(u32),
    /// Vertex stage: the vertex index (`[[vertex_id]]`).
    VertexId,
    /// Vertex stage: the instance index (`[[instance_id]]`).
    InstanceId,
    /// Pixel stage: the varying `[[user(locn<location>)]]`.
    Varying {
        location: u32,
        interpolation: Interpolation,
        centroid: bool,
    },
}

/// An output of the generated function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Position,
    PointSize,
    /// Vertex stage: the varying `[[user(locn<n>)]]`.
    Varying(u32),
    /// Pixel stage: color target n.
    Color(u32),
    Depth,
    SampleMask,
}

/// The Metal type of a texture binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureKind {
    D1,
    D1Array,
    D2,
    D2Array,
    D3,
    Cube,
    CubeArray,
    Depth2D,
    Depth2DArray,
    DepthCube,
    DepthCubeArray,
}

/// A texture and sampler pair of the generated function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBinding {
    /// The `[[texture(slot)]]` and `[[sampler(slot)]]` index.
    pub slot: u32,
    /// The constant buffer and byte offset of the 32-bit handle.
    pub cbuf: u32,
    pub offset: u32,
    pub kind: TextureKind,
}

/// A translated program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Translation {
    pub msl: String,
    /// The name of the entry function.
    pub entry: String,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
    /// The constant buffer indices that the program reads; index i of the
    /// list is bound at `[[buffer(i)]]`.
    pub constant_buffers: Vec<u32>,
    /// The buffer slot of the global memory table, if the program reads
    /// global memory.
    pub global_memory_buffer: Option<u32>,
    /// For each constant buffer of `constant_buffers`, the bytes that the
    /// program reads, if it reads them only at fixed offsets: the end of
    /// the last word it reads. None if it reads at offsets from registers.
    pub constant_buffer_extents: Vec<Option<u32>>,
    /// The constant buffer index and byte offset of each 64-bit constant
    /// buffer load at a fixed offset: the places of the pointers that the
    /// global memory reads may use. As Eden finds the storage buffers of
    /// global memory (shader_recompiler, global_memory_to_storage_buffer
    /// pass), the renderer reads a GPU address there and a size 8 bytes
    /// after it, and puts that memory in the global memory table.
    pub global_pointers: Vec<(u32, u32)>,
    /// The number of buffer slots that the function uses, from 0.
    pub buffer_slots: u32,
    pub textures: Vec<TextureBinding>,
}

/// Translates the program `program` of the stage `stage`.
pub fn translate(stage: Stage, program: &[u8]) -> Result<Translation, ShaderError> {
    let header = sph::parse(program)?;
    let expected = match stage {
        Stage::Vertex => 1,
        Stage::Pixel => 5,
    };
    if header.shader_type != expected {
        return Err(ShaderError::Header(format!(
            "shader type {} for the {stage:?} stage",
            header.shader_type
        )));
    }
    let code = code::read(program)?;
    msl::emit(stage, &header, &code)
}

/// Why a program does not translate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderError {
    /// The shader program header is missing or not supported.
    Header(String),
    /// An instruction, or a form of it, is not supported. `offset` is the
    /// byte offset from the start of the program (the header is at 0).
    Unsupported {
        offset: u32,
        opcode: u16,
        what: String,
    },
    /// The code runs past the end of the program data.
    RunsPastEnd { offset: u32 },
}

impl fmt::Display for ShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShaderError::Header(what) => write!(f, "shader program header: {what}"),
            ShaderError::Unsupported {
                offset,
                opcode,
                what,
            } => write!(
                f,
                "unsupported shader instruction {opcode:#05x} at program offset {offset:#x}: \
                 {what}"
            ),
            ShaderError::RunsPastEnd { offset } => write!(
                f,
                "the shader code runs past the end of the program data at offset {offset:#x}"
            ),
        }
    }
}

impl std::error::Error for ShaderError {}

#[cfg(test)]
pub(crate) mod tests;
