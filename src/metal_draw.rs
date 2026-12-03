// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Draws of the 3D engine with Metal (metal_gpu.rs): the state of a draw,
//! read from the registers of the null GPU, becomes a Metal render
//! pipeline (the programs translated by `crate::shader`), its buffers and
//! textures, and a draw into the color targets.
//!
//! This first version draws without depth, stencil and blending, with
//! one default sampler, and with textures of mipmap level 0 that it uploads
//! once from guest memory or takes from the color targets.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLColorWriteMask, MTLCompareFunction,
    MTLDataType, MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLFunction,
    MTLFunctionConstantValues, MTLIndexType, MTLLibrary, MTLPixelFormat, MTLPrimitiveType,
    MTLRenderCommandEncoder, MTLRenderPipelineColorAttachmentDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSamplerDescriptor,
    MTLSamplerMinMagFilter, MTLSamplerState, MTLScissorRect, MTLStencilDescriptor,
    MTLStencilOperation, MTLTexture, MTLTextureSwizzle, MTLTextureSwizzleChannels, MTLTextureType,
    MTLVertexDescriptor, MTLVertexFormat, MTLVertexStepFunction, MTLViewport,
};

use crate::metal_gpu::{MetalGpu, Slice, TargetDesc};
use crate::renderer::RenderError;
use crate::shader::{self, Input, Stage, TextureKind, Translation};
use crate::texture_header::{Layout, TextureHeader};

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

/// The kinds of the copies of guest memory of a batch (`guest_copy`): the
/// bytes as they are, and index buffers with 8-bit indices made 16-bit.
const PLAIN_COPY: u64 = 0;
const INDEX_COPY: u64 = 1;
/// Constant buffers, with the number of their last write in bits 8 and up.
const CONSTANT_COPY: u64 = 2;

/// The views that the cache keeps before it starts again.
const MAX_VIEWS: usize = 4096;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// Reads guest GPU memory: copies the bytes at a GPU address, and gives
/// false if they are not mapped.
pub type ReadGpu<'a> = dyn FnMut(u64, &mut [u8]) -> bool + 'a;

/// The bytes of a program that a draw reads at most.
const PROGRAM_BYTES: usize = 0x10000;
/// The bytes of a program that tell whether it is the one in the cache.
const PROGRAM_CHECK_BYTES: usize = 0x200;

/// A vertex stream: SET_VERTEX_STREAM_A_FORMAT (STRIDE 11:0, ENABLE 12),
/// _LOCATION_A/B, SET_VERTEX_STREAM_SIZE_A/B and
/// SET_VERTEX_STREAM_INSTANCE_A (clc797.h).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stream {
    pub address: u64,
    pub size: u64,
    pub stride: u32,
    pub enabled: bool,
    pub instanced: bool,
    /// The number of instances that use each element of an instanced
    /// stream.
    pub divisor: u32,
}

/// The index buffer of an indexed draw: SET_INDEX_BUFFER_A/B (address),
/// E (INDEX_SIZE 1:0: 0 one byte, 1 two, 2 four) and F (first).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexBuffer {
    pub address: u64,
    pub size_log2: u32,
    pub first: u32,
}

/// The blend state of a color target: SET_BLEND(i) ENABLE, the equation of
/// SET_BLEND_COLOR_OP and the methods after it (or of the
/// SET_BLEND_PER_TARGET methods), and SET_CT_WRITE (clc797.h). The ops and
/// coefficients have the OGL or the D3D values of clc797.h.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Blend {
    pub enabled: bool,
    pub color_op: u32,
    pub color_source: u32,
    pub color_dest: u32,
    pub alpha_op: u32,
    pub alpha_source: u32,
    pub alpha_dest: u32,
    /// R_ENABLE 0:0, G_ENABLE 4:4, B_ENABLE 8:8 and A_ENABLE 12:12.
    pub write: u32,
}

/// The stencil test of one face: SET_STENCIL_OP_FAIL, _OP_ZFAIL, _OP_ZPASS,
/// _FUNC, _FUNC_REF, _FUNC_MASK and SET_STENCIL_MASK (or their
/// SET_BACK_STENCIL methods), with the OGL or D3D values of clc797.h.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StencilFace {
    pub fail: u32,
    pub depth_fail: u32,
    pub pass: u32,
    pub func: u32,
    pub reference: u32,
    pub func_mask: u32,
    pub mask: u32,
}

/// The depth target of a draw and its tests: SET_DEPTH_TEST,
/// SET_DEPTH_WRITE and SET_DEPTH_FUNC, and the front and back stencil
/// tests if SET_STENCIL_TEST.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepthState {
    pub target: TargetDesc,
    pub test: bool,
    pub write: bool,
    pub func: u32,
    pub stencil: Option<[StencilFace; 2]>,
}

/// The state of a draw.
#[derive(Clone, Debug)]
pub struct DrawState {
    /// BEGIN OP (clc797.h): 0 points, 1 lines, 3 line strip, 4 triangles,
    /// 5 triangle strip, ...
    pub topology: u32,
    pub first: u32,
    pub count: u32,
    pub base_vertex: i32,
    /// The instance of the draw (one instance a draw).
    pub base_instance: u32,
    pub index_buffer: Option<IndexBuffer>,
    /// The color target of each attachment (SET_CT_SELECT order).
    pub targets: Vec<TargetDesc>,
    /// The blend state of each attachment.
    pub blends: Vec<Blend>,
    /// The depth target and its tests, if SET_ZT_SELECT selects one.
    pub depth: Option<DepthState>,
    /// The sample counter that counts the passed samples of the draw, if
    /// SET_ZPASS_PIXEL_COUNT enables counting (clc797.h).
    pub sample_counter: Option<u64>,
    /// Scissor 0, if it is enabled: XMIN, XMAX, YMIN and YMAX in pixels
    /// (XMAX and YMAX are not in the rectangle).
    pub scissor: Option<[u32; 4]>,
    /// SET_BLEND_CONST_RED, _GREEN, _BLUE and _ALPHA.
    pub blend_constant: [f32; 4],
    /// Viewport 0: SET_VIEWPORT_SCALE_X/Y/Z and _OFFSET_X/Y/Z.
    pub viewport: [f32; 6],
    /// SET_VIEWPORT_Z_CLIP RANGE: true for -w..w.
    pub depth_minus_one_to_one: bool,
    /// The program addresses of the vertex and pixel stages.
    pub vertex_program: u64,
    pub pixel_program: u64,
    /// The constant buffers of the vertex (bind group 0) and pixel (bind
    /// group 4) stages, by slot.
    pub vertex_constant_buffers: Vec<Option<(u64, u32)>>,
    pub pixel_constant_buffers: Vec<Option<(u64, u32)>>,
    /// For the vertex and pixel constant buffers by slot, the number of
    /// the last LOAD_CONSTANT_BUFFER write to them (0 for none).
    pub constant_buffer_writes: [Vec<u64>; 2],
    /// SET_VERTEX_ATTRIBUTE_A(0) to (31).
    pub attributes: [u32; 32],
    pub streams: [Stream; 16],
    /// SET_TEX_HEADER_POOL_A/B: the address of the texture headers.
    pub texture_headers: u64,
}

/// A translated and compiled program.
pub(crate) struct Program {
    translation: Translation,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
}

type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type ProgramResult = Result<std::rc::Rc<Program>, String>;

/// A pipeline to compile, or a compiled one, between the draw thread and
/// the compiler thread.
struct CompileJob {
    key: u64,
    descriptor: Retained<MTLRenderPipelineDescriptor>,
}

// SAFETY: Metal devices, pipeline descriptors and pipeline states can be
// used from any thread (Apple: Metal Programming Guide, "Thread Safety");
// the draw thread does not touch a descriptor after it sends it.
unsafe impl Send for CompileJob {}

struct Compiled(Result<Pipeline, String>);

// SAFETY: as for `CompileJob`.
unsafe impl Send for Compiled {}

/// Compiles render pipelines on a thread of its own, so that a draw with a
/// new pipeline does not wait for the Metal compiler.
#[derive(Default)]
struct PipelineCompiler {
    jobs: Option<std::sync::mpsc::Sender<CompileJob>>,
    done: std::sync::Arc<std::sync::Mutex<HashMap<u64, Compiled>>>,
    pending: std::collections::HashSet<u64>,
}

impl PipelineCompiler {
    fn compile(
        &mut self,
        device: &Retained<ProtocolObject<dyn MTLDevice>>,
        key: u64,
        descriptor: Retained<MTLRenderPipelineDescriptor>,
    ) {
        let jobs = self.jobs.get_or_insert_with(|| {
            let (sender, receiver) = std::sync::mpsc::channel::<CompileJob>();
            let done = self.done.clone();
            struct Device(Retained<ProtocolObject<dyn MTLDevice>>);
            // SAFETY: as for `CompileJob`.
            unsafe impl Send for Device {}
            let device = Device(device.clone());
            std::thread::spawn(move || {
                let device = device;
                for job in receiver {
                    let pipeline = device
                        .0
                        .newRenderPipelineStateWithDescriptor_error(&job.descriptor)
                        .map_err(|e| format!("the pipeline: {}", e.localizedDescription()));
                    done.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(job.key, Compiled(pipeline));
                }
            });
            sender
        });
        if jobs.send(CompileJob { key, descriptor }).is_ok() {
            self.pending.insert(key);
        }
    }

    fn is_pending(&self, key: u64) -> bool {
        self.pending.contains(&key)
    }

    /// For tests: waits until the compiler has finished the pipelines that
    /// wait for it, and gives false if none waited.
    #[cfg(test)]
    fn finish(&self) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let finished = || {
            let done = self
                .done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.pending.iter().all(|key| done.contains_key(key))
        };
        while !finished() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    /// The compiled pipeline of `key`, if the compiler has finished it.
    fn take(&mut self, key: u64) -> Option<Result<Pipeline, String>> {
        if !self.pending.contains(&key) {
            return None;
        }
        let done = self
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key)?;
        self.pending.remove(&key);
        Some(done.0)
    }
}

/// The caches of the draws, which `MetalGpu` keeps.
#[derive(Default)]
pub(crate) struct DrawCaches {
    /// The programs by address, with their first `PROGRAM_CHECK_BYTES`.
    programs: HashMap<u64, (Vec<u8>, ProgramResult)>,
    pipelines: HashMap<u64, Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    compiler: PipelineCompiler,
    depth_states: HashMap<DepthKey, Retained<ProtocolObject<dyn MTLDepthStencilState>>>,
    /// The libraries of vertex programs with integer attributes, by
    /// program and attribute types.
    variants: HashMap<(usize, String), Retained<ProtocolObject<dyn MTLLibrary>>>,
    /// The views of textures by texture, header swizzle and type (the view
    /// holds its texture, so the address stays its own).
    views: HashMap<(usize, [u32; 4], usize), Texture>,
    /// The addresses of the targets that the textures of the draw being
    /// made read.
    sampled_targets: Vec<u64>,
    /// The uploaded textures by header address and words, with the GPU
    /// addresses of the bytes they come from.
    textures: HashMap<(u64, [u32; 8]), (Texture, Range<u64>)>,
    sampler: Option<Retained<ProtocolObject<dyn MTLSamplerState>>>,
    /// The warnings of skipped draws, each once.
    warned: std::collections::HashSet<String>,
}

fn error(what: impl Into<String>) -> RenderError {
    RenderError::new(what)
}

/// `size` bytes at `address`; pages that are not mapped read as 0.
fn read_bytes(read: &mut ReadGpu<'_>, address: u64, size: usize) -> Vec<u8> {
    const PAGE: u64 = 0x1000;
    let mut bytes = vec![0; size];
    let mut done = 0;
    while done < size {
        let at = address + done as u64;
        let piece = ((PAGE - at % PAGE) as usize).min(size - done);
        let _ = read(at, &mut bytes[done..done + piece]);
        done += piece;
    }
    bytes
}

/// Saves the bytes of a program that the translator refuses to `folder`,
/// as `<stage>-<address>.bin`, for SMAC_SHADER_DUMP. A file that cannot
/// be written is left out: the aid must not stop the run.
fn dump_refused(folder: &std::path::Path, stage: Stage, address: u64, bytes: &[u8]) {
    let _ = std::fs::create_dir_all(folder);
    let _ = std::fs::write(folder.join(format!("{stage:?}-{address:x}.bin")), bytes);
}

/// The Metal vertex format of SET_VERTEX_ATTRIBUTE_A COMPONENT_BIT_WIDTHS
/// (26:21) and NUMERICAL_TYPE (29:27) (clc797.h), for the float inputs of
/// the translated programs.
fn vertex_format(widths: u32, numerical: u32) -> Option<MTLVertexFormat> {
    use MTLVertexFormat as V;
    const FLOAT: u32 = 7;
    const UNORM: u32 = 2;
    const SNORM: u32 = 1;
    // SINT 3 and SSCALED 6, UINT 4 and USCALED 5: integer formats, which
    // the vertex function reads as integers (`attribute_kind`).
    let signed = matches!(numerical, 3 | 6);
    if matches!(numerical, 3..=6) {
        let pick = |unsigned, signed_format| if signed { signed_format } else { unsigned };
        return Some(match widths {
            0x01 => pick(V::UInt4, V::Int4),
            0x02 => pick(V::UInt3, V::Int3),
            0x04 => pick(V::UInt2, V::Int2),
            0x12 => pick(V::UInt, V::Int),
            0x03 => pick(V::UShort4, V::Short4),
            0x05 => pick(V::UShort3, V::Short3),
            0x0f => pick(V::UShort2, V::Short2),
            0x1b => pick(V::UShort, V::Short),
            0x0a => pick(V::UChar4, V::Char4),
            0x13 => pick(V::UChar3, V::Char3),
            0x18 => pick(V::UChar2, V::Char2),
            0x1d => pick(V::UChar, V::Char),
            _ => return None,
        });
    }
    Some(match (widths, numerical) {
        (0x01, FLOAT) => MTLVertexFormat::Float4,
        (0x02, FLOAT) => MTLVertexFormat::Float3,
        (0x04, FLOAT) => MTLVertexFormat::Float2,
        (0x12, FLOAT) => MTLVertexFormat::Float,
        (0x03, FLOAT) => MTLVertexFormat::Half4,
        (0x0f, FLOAT) => MTLVertexFormat::Half2,
        (0x1b, FLOAT) => MTLVertexFormat::Half,
        (0x0a | 0x2f, UNORM) => MTLVertexFormat::UChar4Normalized,
        (0x0a | 0x2f, SNORM) => MTLVertexFormat::Char4Normalized,
        (0x03, UNORM) => MTLVertexFormat::UShort4Normalized,
        (0x03, SNORM) => MTLVertexFormat::Short4Normalized,
        (0x0f, UNORM) => MTLVertexFormat::UShort2Normalized,
        (0x0f, SNORM) => MTLVertexFormat::Short2Normalized,
        (0x18, UNORM) => MTLVertexFormat::UChar2Normalized,
        (0x1d, UNORM) => MTLVertexFormat::UCharNormalized,
        (0x30, UNORM) => MTLVertexFormat::UInt1010102Normalized,
        (0x30, SNORM) => MTLVertexFormat::Int1010102Normalized,
        _ => return None,
    })
}

/// The Metal primitive type of a BEGIN OP, for the topologies that Metal
/// has.
fn primitive_type(topology: u32) -> Option<MTLPrimitiveType> {
    Some(match topology {
        0 => MTLPrimitiveType::Point,
        1 => MTLPrimitiveType::Line,
        3 => MTLPrimitiveType::LineStrip,
        4 => MTLPrimitiveType::Triangle,
        5 => MTLPrimitiveType::TriangleStrip,
        _ => return None,
    })
}

/// The Metal format and the bytes and texels of a block of a texture
/// header's format, for the formats that Smac uploads: (format, bytes per
/// block, block width, block height). COMPONENTS and DATA_TYPE values are
/// those of clb097tex.h.
fn texture_format(header: &TextureHeader) -> Option<(MTLPixelFormat, usize, usize, usize)> {
    const UNORM: u32 = 2;
    let unorm = header.data_types == [UNORM; 4];
    let srgb = header.srgb;
    let pick = |linear, srgb_format| if srgb { srgb_format } else { linear };
    Some(match header.components {
        0x08 if unorm => (
            pick(MTLPixelFormat::RGBA8Unorm, MTLPixelFormat::RGBA8Unorm_sRGB),
            4,
            1,
            1,
        ),
        0x1d if header.data_types[0] == UNORM => (MTLPixelFormat::R8Unorm, 1, 1, 1),
        0x18 if header.data_types[0] == UNORM => (MTLPixelFormat::RG8Unorm, 2, 1, 1),
        0x24 => (
            pick(MTLPixelFormat::BC1_RGBA, MTLPixelFormat::BC1_RGBA_sRGB),
            8,
            4,
            4,
        ),
        0x25 => (
            pick(MTLPixelFormat::BC2_RGBA, MTLPixelFormat::BC2_RGBA_sRGB),
            16,
            4,
            4,
        ),
        0x26 => (
            pick(MTLPixelFormat::BC3_RGBA, MTLPixelFormat::BC3_RGBA_sRGB),
            16,
            4,
            4,
        ),
        0x27 => (MTLPixelFormat::BC4_RUnorm, 8, 4, 4),
        0x28 => (MTLPixelFormat::BC5_RGUnorm, 16, 4, 4),
        0x17 => (
            pick(
                MTLPixelFormat::BC7_RGBAUnorm,
                MTLPixelFormat::BC7_RGBAUnorm_sRGB,
            ),
            16,
            4,
            4,
        ),
        0x40 => (
            pick(MTLPixelFormat::ASTC_4x4_LDR, MTLPixelFormat::ASTC_4x4_sRGB),
            16,
            4,
            4,
        ),
        0x42 => (
            pick(MTLPixelFormat::ASTC_6x6_LDR, MTLPixelFormat::ASTC_6x6_sRGB),
            16,
            6,
            6,
        ),
        0x44 => (
            pick(MTLPixelFormat::ASTC_8x8_LDR, MTLPixelFormat::ASTC_8x8_sRGB),
            16,
            8,
            8,
        ),
        _ => return other_texture_format(header),
    })
}

/// The formats of `texture_format` that one table holds: the uncompressed
/// formats by COMPONENTS and the DATA_TYPE of R (1 SNORM, 2 UNORM, 7
/// FLOAT), and the other BC and ASTC formats (clb097tex.h).
fn other_texture_format(header: &TextureHeader) -> Option<(MTLPixelFormat, usize, usize, usize)> {
    use MTLPixelFormat as F;
    const SNORM: u32 = 1;
    const UNORM: u32 = 2;
    const FLOAT: u32 = 7;
    let srgb = header.srgb;
    let pick = |linear, srgb_format| if srgb { srgb_format } else { linear };
    let uncompressed = |format, bytes| Some((format, bytes, 1, 1));
    let astc =
        |linear, srgb_format, width, height| Some((pick(linear, srgb_format), 16, width, height));
    match (header.components, header.data_types[0]) {
        (0x01, FLOAT) => uncompressed(F::RGBA32Float, 16),
        (0x03, FLOAT) => uncompressed(F::RGBA16Float, 8),
        (0x03, UNORM) => uncompressed(F::RGBA16Unorm, 8),
        (0x03, SNORM) => uncompressed(F::RGBA16Snorm, 8),
        (0x04, FLOAT) => uncompressed(F::RG32Float, 8),
        (0x07, UNORM) => uncompressed(pick(F::RGBA8Unorm, F::RGBA8Unorm_sRGB), 4),
        (0x08, SNORM) => uncompressed(F::RGBA8Snorm, 4),
        (0x09, UNORM) => uncompressed(F::RGB10A2Unorm, 4),
        (0x0c, FLOAT) => uncompressed(F::RG16Float, 4),
        (0x0c, UNORM) => uncompressed(F::RG16Unorm, 4),
        (0x0c, SNORM) => uncompressed(F::RG16Snorm, 4),
        (0x0f, FLOAT) => uncompressed(F::R32Float, 4),
        (0x18, SNORM) => uncompressed(F::RG8Snorm, 2),
        (0x1b, FLOAT) => uncompressed(F::R16Float, 2),
        (0x1b, UNORM) => uncompressed(F::R16Unorm, 2),
        (0x1b, SNORM) => uncompressed(F::R16Snorm, 2),
        (0x1d, SNORM) => uncompressed(F::R8Snorm, 1),
        (0x20, _) => uncompressed(F::RGB9E5Float, 4),
        (0x21, _) => uncompressed(F::RG11B10Float, 4),
        (0x10, _) => Some((F::BC6H_RGBFloat, 16, 4, 4)),
        (0x11, _) => Some((F::BC6H_RGBUfloat, 16, 4, 4)),
        (0x27, SNORM) => Some((F::BC4_RSnorm, 8, 4, 4)),
        (0x28, SNORM) => Some((F::BC5_RGSnorm, 16, 4, 4)),
        (0x41, _) => astc(F::ASTC_5x5_LDR, F::ASTC_5x5_sRGB, 5, 5),
        (0x45, _) => astc(F::ASTC_10x10_LDR, F::ASTC_10x10_sRGB, 10, 10),
        (0x46, _) => astc(F::ASTC_12x12_LDR, F::ASTC_12x12_sRGB, 12, 12),
        (0x50, _) => astc(F::ASTC_5x4_LDR, F::ASTC_5x4_sRGB, 5, 4),
        (0x51, _) => astc(F::ASTC_6x5_LDR, F::ASTC_6x5_sRGB, 6, 5),
        (0x52, _) => astc(F::ASTC_8x6_LDR, F::ASTC_8x6_sRGB, 8, 6),
        (0x53, _) => astc(F::ASTC_10x8_LDR, F::ASTC_10x8_sRGB, 10, 8),
        (0x54, _) => astc(F::ASTC_12x10_LDR, F::ASTC_12x10_sRGB, 12, 10),
        (0x55, _) => astc(F::ASTC_8x5_LDR, F::ASTC_8x5_sRGB, 8, 5),
        (0x56, _) => astc(F::ASTC_10x5_LDR, F::ASTC_10x5_sRGB, 10, 5),
        (0x57, _) => astc(F::ASTC_10x6_LDR, F::ASTC_10x6_sRGB, 10, 6),
        _ => None,
    }
}

/// Sets a vertex attribute: its format, its byte offset in the vertex and
/// its buffer slot.
fn set_attribute(
    attribute: &objc2_metal::MTLVertexAttributeDescriptor,
    format: MTLVertexFormat,
    offset: usize,
    buffer: usize,
) {
    attribute.setFormat(format);
    // SAFETY: the offset is below 2^14 (OFFSET 20:7) and the buffer slot
    // below 31; Metal checks both when it makes the pipeline.
    unsafe {
        attribute.setOffset(offset);
        attribute.setBufferIndex(buffer);
    }
}

/// Sets the layout of a vertex buffer: its stride, step function and step
/// rate.
fn set_layout(
    layout: &objc2_metal::MTLVertexBufferLayoutDescriptor,
    stride: usize,
    step: MTLVertexStepFunction,
    rate: usize,
) {
    layout.setStepFunction(step);
    // SAFETY: the stride is below 2^12 (STRIDE 11:0) and a multiple of 4
    // or more; Metal checks it when it makes the pipeline.
    unsafe {
        layout.setStride(stride);
        layout.setStepRate(rate);
    }
}

impl MetalGpu {
    /// Draws `state`, or gives why it cannot. `read` reads guest GPU memory.
    pub fn draw(&mut self, state: &DrawState, read: &mut ReadGpu<'_>) -> Result<(), RenderError> {
        if state.targets.is_empty() {
            return Ok(());
        }
        let primitive = primitive_type(state.topology)
            .ok_or_else(|| error(format!("the topology {}", state.topology)))?;
        let vertex = self.program(Stage::Vertex, state.vertex_program, read)?;
        let pixel = self.program(Stage::Pixel, state.pixel_program, read)?;
        let flip_y = state.viewport[1] > 0.0;
        // A pipeline that is still compiling skips the draw: the frame
        // misses it rather than wait (as the asynchronous shaders of Eden).
        let Some(pipeline) = self.pipeline(state, &vertex, &pixel, flip_y)? else {
            return Ok(());
        };
        let textures = [
            self.bound_textures(
                &vertex.translation,
                &state.vertex_constant_buffers,
                state,
                read,
            )?,
            self.bound_textures(
                &pixel.translation,
                &state.pixel_constant_buffers,
                state,
                read,
            )?,
        ];
        let sampler = self.sampler()?;
        let depth_state = match &state.depth {
            Some(depth) => Some(self.depth_stencil_state(depth)?),
            None => None,
        };
        // A draw that reads a target of the open pass needs a new pass:
        // Metal does not order a read of an attachment after the draws of
        // its own pass.
        let depth_target = state.depth.map(|depth| depth.target);
        let sampled = std::mem::take(&mut self.draw_caches.sampled_targets);
        if sampled.iter().any(|&address| {
            state
                .targets
                .iter()
                .chain(&depth_target)
                .any(|target| target.address == address)
        }) {
            self.end_pass();
        }
        let encoder = self.render_pass(&state.targets, depth_target, state.sample_counter)?;
        encoder.setRenderPipelineState(&pipeline);
        if let Some(depth_state) = &depth_state {
            encoder.setDepthStencilState(Some(depth_state));
            if let Some([front, back]) = state.depth.and_then(|depth| depth.stencil) {
                encoder.setStencilFrontReferenceValue_backReferenceValue(
                    front.reference,
                    back.reference,
                );
            }
        }
        let [scale_x, scale_y, scale_z, offset_x, offset_y, offset_z] = state.viewport;
        let height = 2.0 * scale_y.abs();
        encoder.setViewport(MTLViewport {
            originX: f64::from(offset_x - scale_x.abs()),
            originY: f64::from(offset_y - scale_y.abs()),
            width: f64::from(2.0 * scale_x.abs()),
            height: f64::from(height),
            // The near plane is at offset - scale for -1..1 depth and at
            // offset for 0..1 depth (clc797.h, SET_VIEWPORT_Z_CLIP).
            znear: f64::from(if state.depth_minus_one_to_one {
                offset_z - scale_z
            } else {
                offset_z
            }),
            zfar: f64::from(offset_z + scale_z),
        });
        let [red, green, blue, alpha] = state.blend_constant;
        encoder.setBlendColorRed_green_blue_alpha(red, green, blue, alpha);
        if let Some([x_min, x_max, y_min, y_max]) = state.scissor {
            // Metal needs the rectangle inside the targets.
            let (width, height) = state
                .targets
                .iter()
                .chain(state.depth.as_ref().map(|depth| &depth.target))
                .fold((u32::MAX, u32::MAX), |(w, h), target| {
                    (w.min(target.width), h.min(target.height))
                });
            let (x0, x1) = (x_min.min(width), x_max.min(width));
            let (y0, y1) = (y_min.min(height), y_max.min(height));
            if x1 <= x0 || y1 <= y0 {
                return Ok(());
            }
            encoder.setScissorRect(MTLScissorRect {
                x: x0 as usize,
                y: y0 as usize,
                width: (x1 - x0) as usize,
                height: (y1 - y0) as usize,
            });
        } else {
            // The pass keeps the rectangle of its last draw.
            let target = state.targets[0];
            encoder.setScissorRect(MTLScissorRect {
                x: 0,
                y: 0,
                width: target.width as usize,
                height: target.height as usize,
            });
        }
        let keep = Vec::new();
        for (stage, program, constant_buffers, writes) in [
            (
                Stage::Vertex,
                &vertex,
                &state.vertex_constant_buffers,
                &state.constant_buffer_writes[0],
            ),
            (
                Stage::Pixel,
                &pixel,
                &state.pixel_constant_buffers,
                &state.constant_buffer_writes[1],
            ),
        ] {
            for (index, &slot) in program.translation.constant_buffers.iter().enumerate() {
                let (address, size) = constant_buffers
                    .get(slot as usize)
                    .copied()
                    .flatten()
                    .unwrap_or((0, 0));
                // The bytes that the program reads, if it reads only at
                // fixed offsets (crate::shader, `constant_buffer_extents`).
                let extent = program
                    .translation
                    .constant_buffer_extents
                    .get(index)
                    .copied()
                    .flatten()
                    .map_or(size, |extent| extent.min(size));
                // The same bytes since the last write read once a batch.
                let write = writes.get(slot as usize).copied().unwrap_or(0);
                let tag = CONSTANT_COPY | write << 8;
                let length = u64::from(extent).max(16);
                let data = match self.guest_copy(address, length, tag) {
                    Some(data) => data,
                    None => {
                        let bytes = read_bytes(read, address, length as usize);
                        let data = self.upload_bytes(&bytes)?;
                        self.keep_guest_copy(address, length, tag, data.clone());
                        data
                    }
                };
                // SAFETY: the arena outlives the command buffer, and the
                // index is a buffer slot of the function.
                unsafe {
                    match stage {
                        Stage::Vertex => encoder.setVertexBuffer_offset_atIndex(
                            Some(&data.buffer),
                            data.offset,
                            index,
                        ),
                        Stage::Pixel => encoder.setFragmentBuffer_offset_atIndex(
                            Some(&data.buffer),
                            data.offset,
                            index,
                        ),
                    }
                }
            }
        }
        for (stage, program, constant_buffers) in [
            (Stage::Vertex, &vertex, &state.vertex_constant_buffers),
            (Stage::Pixel, &pixel, &state.pixel_constant_buffers),
        ] {
            let Some(slot) = program.translation.global_memory_buffer else {
                continue;
            };
            let (table, data) = self.global_memory(&program.translation, constant_buffers, read)?;
            // SAFETY: the table and the copies are in arenas that outlive
            // the command buffer; the shader reads the copies through the
            // GPU addresses of the table, so their arenas are made
            // resident.
            unsafe {
                let stages = match stage {
                    Stage::Vertex => {
                        encoder.setVertexBuffer_offset_atIndex(
                            Some(&table.buffer),
                            table.offset,
                            slot as usize,
                        );
                        objc2_metal::MTLRenderStages::Vertex
                    }
                    Stage::Pixel => {
                        encoder.setFragmentBuffer_offset_atIndex(
                            Some(&table.buffer),
                            table.offset,
                            slot as usize,
                        );
                        objc2_metal::MTLRenderStages::Fragment
                    }
                };
                let mut resident: Vec<&Buffer> = Vec::new();
                for slice in &data {
                    if !resident.iter().any(|b| std::ptr::eq(&***b, &*slice.buffer)) {
                        resident.push(&slice.buffer);
                    }
                }
                for buffer in resident {
                    encoder.useResource_usage_stages(
                        ProtocolObject::from_ref(&**buffer),
                        objc2_metal::MTLResourceUsage::Read,
                        stages,
                    );
                }
            }
        }
        for (stage, bound) in [Stage::Vertex, Stage::Pixel].into_iter().zip(&textures) {
            for (slot, texture) in bound {
                // SAFETY: the texture and sampler slots are those of the
                // function.
                unsafe {
                    match stage {
                        Stage::Vertex => {
                            encoder.setVertexTexture_atIndex(Some(texture), *slot as usize);
                            encoder.setVertexSamplerState_atIndex(Some(&sampler), *slot as usize);
                        }
                        Stage::Pixel => {
                            encoder.setFragmentTexture_atIndex(Some(texture), *slot as usize);
                            encoder.setFragmentSamplerState_atIndex(Some(&sampler), *slot as usize);
                        }
                    }
                }
            }
        }
        // The vertex streams of the attributes, at the buffer slots after
        // those of the vertex function.
        let first_stream = vertex.translation.buffer_slots as usize;
        for stream in self.used_streams(state, &vertex.translation) {
            let desc = state.streams[stream];
            let data = self.guest_buffer(desc.address, desc.size.max(16), read)?;
            // SAFETY: as for the constant buffers.
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(
                    Some(&data.buffer),
                    data.offset,
                    first_stream + stream,
                );
            }
        }
        if let Some(zeros) = self.zero_attribute_needed(state, &vertex.translation) {
            let data = self.upload_bytes(&[0; 16])?;
            // SAFETY: as for the constant buffers.
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(
                    Some(&data.buffer),
                    data.offset,
                    first_stream + zeros,
                );
            }
        }
        match state.index_buffer {
            None => {
                // SAFETY: the pipeline's vertex descriptor reads the bound
                // streams; Metal checks the counts.
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                        primitive,
                        state.first as usize,
                        state.count as usize,
                        1,
                        state.base_instance as usize,
                    );
                }
            }
            Some(index) => {
                let size = 1usize << index.size_log2;
                let start = index.address + u64::from(index.first) * size as u64;
                let length = state.count as u64 * size as u64;
                let index_type = if size == 4 {
                    MTLIndexType::UInt32
                } else {
                    MTLIndexType::UInt16
                };
                let data = match self.guest_copy(start, length, INDEX_COPY) {
                    Some(data) => data,
                    None => {
                        let mut bytes = read_bytes(read, start, length as usize);
                        if size == 1 {
                            bytes = bytes
                                .iter()
                                .flat_map(|&i| u16::from(i).to_le_bytes())
                                .collect();
                        }
                        bytes.extend_from_slice(&[0; 4]);
                        let data = self.upload_bytes(&bytes)?;
                        self.keep_guest_copy(start, length, INDEX_COPY, data.clone());
                        data
                    }
                };
                // SAFETY: the index buffer holds `count` indices.
                unsafe {
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        primitive,
                        state.count as usize,
                        index_type,
                        &data.buffer,
                        data.offset,
                        1,
                        state.base_vertex as isize,
                        state.base_instance as usize,
                    );
                }
            }
        }
        self.end_draw(keep);
        Ok(())
    }

    /// The global memory table of `translation` (crate::shader): entry 0
    /// holds the number of ranges, and each range the GPU address, the size
    /// and the Metal GPU address of a copy of the memory at a pointer of
    /// the constant buffers. Gives the table and the copies.
    fn global_memory(
        &mut self,
        translation: &Translation,
        constant_buffers: &[Option<(u64, u32)>],
        read: &mut ReadGpu<'_>,
    ) -> Result<(Slice, Vec<Slice>), RenderError> {
        /// The bytes of a range whose size is 0 or more than `MAX_RANGE`.
        const WINDOW: u64 = 0x1_0000;
        const MAX_RANGE: u64 = 0x100_0000;
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for &(cbuf, offset) in &translation.global_pointers {
            let Some((address, _)) = constant_buffers.get(cbuf as usize).copied().flatten() else {
                continue;
            };
            let entry = read_bytes(read, address + u64::from(offset), 12);
            let pointer = u64::from_le_bytes(entry[..8].try_into().unwrap());
            let size = u64::from(u32::from_le_bytes(entry[8..].try_into().unwrap()));
            let size = if size == 0 || size > MAX_RANGE {
                WINDOW
            } else {
                size
            };
            if pointer != 0 && !ranges.iter().any(|&(start, _)| start == pointer) {
                ranges.push((pointer, size));
            }
        }
        let mut table: Vec<u64> = vec![ranges.len() as u64, 0, 0, 0];
        let mut data = Vec::new();
        for (address, size) in ranges {
            let slice = self.guest_buffer(address, size, read)?;
            table.extend([address, size, slice.gpu_address(), 0]);
            data.push(slice);
        }
        let bytes: Vec<u8> = table.iter().flat_map(|word| word.to_le_bytes()).collect();
        Ok((self.upload_bytes(&bytes)?, data))
    }

    /// A shared buffer with the `size` bytes of guest memory at `address`,
    /// read once for the draws of a batch.
    fn guest_buffer(
        &mut self,
        address: u64,
        size: u64,
        read: &mut ReadGpu<'_>,
    ) -> Result<Slice, RenderError> {
        if let Some(slice) = self.guest_copy(address, size, PLAIN_COPY) {
            return Ok(slice);
        }
        let bytes = read_bytes(read, address, size as usize);
        let slice = self.upload_bytes(&bytes)?;
        self.keep_guest_copy(address, size, PLAIN_COPY, slice.clone());
        Ok(slice)
    }

    /// The translated and compiled program of `stage` at `address`.
    fn program(
        &mut self,
        stage: Stage,
        address: u64,
        read: &mut ReadGpu<'_>,
    ) -> Result<std::rc::Rc<Program>, RenderError> {
        // The program of a draw is usually the one at its address before:
        // its first bytes (the header and the first instructions) tell.
        let start = read_bytes(read, address, PROGRAM_CHECK_BYTES);
        if let Some((check, program)) = self.draw_caches.programs.get(&address)
            && *check == start
        {
            return program.clone().map_err(error);
        }
        let bytes = read_bytes(read, address, PROGRAM_BYTES);
        let translation = shader::translate(stage, &bytes);
        // SMAC_SHADER_DUMP, a development aid: the folder for the programs
        // that the translator refuses.
        if translation.is_err()
            && let Some(folder) = std::env::var_os("SMAC_SHADER_DUMP")
        {
            dump_refused(std::path::Path::new(&folder), stage, address, &bytes);
        }
        let program = translation
            .map_err(|e| format!("the {stage:?} program at {address:#x}: {e}"))
            .and_then(|translation| {
                let options = objc2_metal::MTLCompileOptions::new();
                options.setMathMode(objc2_metal::MTLMathMode::Safe);
                self.device
                    .newLibraryWithSource_options_error(
                        &NSString::from_str(&translation.msl),
                        Some(&options),
                    )
                    .map(|library| {
                        std::rc::Rc::new(Program {
                            translation,
                            library,
                        })
                    })
                    .map_err(|e| {
                        format!(
                            "the MSL of the {stage:?} program at {address:#x}: {}",
                            e.localizedDescription()
                        )
                    })
            });
        self.draw_caches
            .programs
            .insert(address, (start, program.clone()));
        program.map_err(error)
    }

    /// The function `smac_main` of `program`, with the function constants.
    fn function(
        library: &ProtocolObject<dyn MTLLibrary>,
        entry: &str,
        depth_minus_one_to_one: bool,
        flip_y: bool,
    ) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, RenderError> {
        let constants = MTLFunctionConstantValues::new();
        for (index, value) in [depth_minus_one_to_one, flip_y].into_iter().enumerate() {
            let value = objc2::runtime::Bool::new(value);
            // SAFETY: a bool for the bool function constant at `index`.
            unsafe {
                constants.setConstantValue_type_atIndex(
                    NonNull::from(&value).cast(),
                    MTLDataType::Bool,
                    index,
                );
            }
        }
        library
            .newFunctionWithName_constantValues_error(&NSString::from_str(entry), &constants)
            .map_err(|e| error(format!("the function: {}", e.localizedDescription())))
    }

    /// The library of the vertex program `vertex` for the attributes of
    /// `state`: the program's own, or, if attributes have integer formats,
    /// a copy whose MSL declares them as integer vectors (Metal reads an
    /// integer format only into an integer type) and converts the scaled
    /// ones to floats where the program reads them.
    fn vertex_library(
        &mut self,
        state: &DrawState,
        vertex: &Program,
    ) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, RenderError> {
        let mut changes = Vec::new();
        for input in &vertex.translation.inputs {
            let Input::Attribute(n) = *input else {
                continue;
            };
            let attribute = state.attributes[n as usize];
            // CONSTANT 6:6 reads zeros as floats; TYPE 29:27.
            if attribute >> 6 & 1 == 1 {
                continue;
            }
            let numerical = attribute >> 27 & 7;
            if (3..=6).contains(&numerical) {
                changes.push((n, numerical));
            }
        }
        if changes.is_empty() {
            return Ok(vertex.library.clone());
        }
        let key = (vertex as *const Program as usize, format!("{changes:?}"));
        if let Some(library) = self.draw_caches.variants.get(&key) {
            return Ok(library.clone());
        }
        let mut msl = vertex.translation.msl.clone();
        for &(n, numerical) in &changes {
            let declared = if matches!(numerical, 3 | 6) {
                "int4"
            } else {
                "uint4"
            };
            msl = msl.replace(
                &format!("float4 a{n} [[attribute({n})]];"),
                &format!("{declared} a{n} [[attribute({n})]];"),
            );
            // USCALED 5 and SSCALED 6 read as floats.
            if matches!(numerical, 5 | 6) {
                msl = msl.replace(&format!("in.a{n}["), &format!("float4(in.a{n})["));
            }
        }
        let options = objc2_metal::MTLCompileOptions::new();
        options.setMathMode(objc2_metal::MTLMathMode::Safe);
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(&msl), Some(&options))
            .map_err(|e| {
                error(format!(
                    "the MSL of the vertex program with integer attributes: {}",
                    e.localizedDescription()
                ))
            })?;
        self.draw_caches.variants.insert(key, library.clone());
        Ok(library)
    }

    /// The streams that the attributes of the vertex program read.
    fn used_streams(&self, state: &DrawState, vertex: &Translation) -> Vec<usize> {
        let mut streams: Vec<usize> = vertex
            .inputs
            .iter()
            .filter_map(|input| match input {
                Input::Attribute(n) => {
                    let attribute = state.attributes[*n as usize];
                    (attribute >> 6 & 1 == 0).then_some((attribute & 0x1f) as usize)
                }
                _ => None,
            })
            .filter(|&stream| stream < state.streams.len())
            .collect();
        streams.sort_unstable();
        streams.dedup();
        streams
    }

    /// The buffer slot (after the streams) of the zero buffer for inactive
    /// attributes, if one is read.
    fn zero_attribute_needed(&self, state: &DrawState, vertex: &Translation) -> Option<usize> {
        vertex
            .inputs
            .iter()
            .any(|input| {
                matches!(input, Input::Attribute(n) if state.attributes[*n as usize] >> 6 & 1 == 1)
            })
            .then_some(state.streams.len())
    }

    /// The render pipeline of a draw.
    fn pipeline(
        &mut self,
        state: &DrawState,
        vertex: &Program,
        pixel: &Program,
        flip_y: bool,
    ) -> Result<Option<Pipeline>, RenderError> {
        let mut hasher = DefaultHasher::new();
        // The programs live in the program cache, so their addresses name
        // them.
        (
            vertex as *const Program as usize,
            pixel as *const Program as usize,
            flip_y,
            state.depth_minus_one_to_one,
        )
            .hash(&mut hasher);
        for target in &state.targets {
            target.format.hash(&mut hasher);
        }
        state.blends.hash(&mut hasher);
        state
            .depth
            .map(|depth| depth.target.format)
            .hash(&mut hasher);
        for input in &vertex.translation.inputs {
            if let Input::Attribute(n) = input {
                let attribute = state.attributes[*n as usize];
                attribute.hash(&mut hasher);
                if let Some(stream) = state.streams.get((attribute & 0x1f) as usize) {
                    (stream.stride, stream.instanced, stream.divisor).hash(&mut hasher);
                }
            }
        }
        let key = hasher.finish();
        if let Some(pipeline) = self.draw_caches.pipelines.get(&key) {
            return Ok(Some(pipeline.clone()));
        }
        if let Some(done) = self.draw_caches.compiler.take(key) {
            let pipeline = done.map_err(error)?;
            self.draw_caches.pipelines.insert(key, pipeline.clone());
            return Ok(Some(pipeline));
        }
        if self.draw_caches.compiler.is_pending(key) {
            return Ok(None);
        }
        let descriptor = MTLRenderPipelineDescriptor::new();
        let vertex_library = self.vertex_library(state, vertex)?;
        let vertex_function = Self::function(
            &vertex_library,
            &vertex.translation.entry,
            state.depth_minus_one_to_one,
            flip_y,
        )?;
        let pixel_function = Self::function(
            &pixel.library,
            &pixel.translation.entry,
            state.depth_minus_one_to_one,
            flip_y,
        )?;
        descriptor.setVertexFunction(Some(&vertex_function));
        descriptor.setFragmentFunction(Some(&pixel_function));
        for (index, target) in state.targets.iter().enumerate() {
            let format = crate::metal_gpu::color_format(target.format)
                .ok_or_else(|| error(format!("the color target format {:#x}", target.format)))?;
            // SAFETY: index below 8, the color attachments of a pipeline.
            let attachment = unsafe {
                descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(index)
            };
            attachment.setPixelFormat(format);
            if let Some(blend) = state.blends.get(index) {
                set_blend(&attachment, blend)?;
            }
        }
        if let Some(depth) = &state.depth {
            let format = depth.target.pixel_format()?;
            if crate::metal_gpu::has_depth(format) {
                descriptor.setDepthAttachmentPixelFormat(format);
            }
            if crate::metal_gpu::has_stencil(format) {
                descriptor.setStencilAttachmentPixelFormat(format);
            }
        }
        let layout = MTLVertexDescriptor::new();
        let first_stream = vertex.translation.buffer_slots as usize;
        let zero_slot = first_stream + state.streams.len();
        for input in &vertex.translation.inputs {
            let Input::Attribute(n) = *input else {
                continue;
            };
            let attribute = state.attributes[n as usize];
            // SAFETY: n is below 32, the attributes of a descriptor.
            let out = unsafe { layout.attributes().objectAtIndexedSubscript(n as usize) };
            if attribute >> 6 & 1 == 1 {
                set_attribute(&out, MTLVertexFormat::Float4, 0, zero_slot);
                continue;
            }
            let format = vertex_format(attribute >> 21 & 0x3f, attribute >> 27 & 7)
                .ok_or_else(|| error(format!("the vertex attribute format {attribute:#x}")))?;
            set_attribute(
                &out,
                format,
                (attribute >> 7 & 0x3fff) as usize,
                first_stream + (attribute & 0x1f) as usize,
            );
        }
        for stream in self.used_streams(state, &vertex.translation) {
            let desc = state.streams[stream];
            // SAFETY: a buffer slot below 31.
            let out = unsafe {
                layout
                    .layouts()
                    .objectAtIndexedSubscript(first_stream + stream)
            };
            let (step, rate) = if desc.instanced {
                (MTLVertexStepFunction::PerInstance, desc.divisor.max(1))
            } else {
                (MTLVertexStepFunction::PerVertex, 1)
            };
            set_layout(&out, (desc.stride as usize).max(4), step, rate as usize);
        }
        if self
            .zero_attribute_needed(state, &vertex.translation)
            .is_some()
        {
            // SAFETY: a buffer slot below 31.
            let out = unsafe { layout.layouts().objectAtIndexedSubscript(zero_slot) };
            set_layout(&out, 16, MTLVertexStepFunction::Constant, 0);
        }
        descriptor.setVertexDescriptor(Some(&layout));
        self.draw_caches
            .compiler
            .compile(&self.device, key, descriptor);
        Ok(None)
    }

    /// The texture of each texture binding of `translation`: its slot and
    /// its texture.
    fn bound_textures(
        &mut self,
        translation: &Translation,
        constant_buffers: &[Option<(u64, u32)>],
        state: &DrawState,
        read: &mut ReadGpu<'_>,
    ) -> Result<Vec<(u32, Texture)>, RenderError> {
        let mut bound = Vec::new();
        for binding in &translation.textures {
            let kind = match binding.kind {
                TextureKind::D2 | TextureKind::Depth2D => MTLTextureType::Type2D,
                TextureKind::D2Array | TextureKind::Depth2DArray => MTLTextureType::Type2DArray,
                TextureKind::D3 => MTLTextureType::Type3D,
                TextureKind::Cube => MTLTextureType::TypeCube,
                TextureKind::CubeArray => MTLTextureType::TypeCubeArray,
                kind => return Err(error(format!("the texture kind {kind:?}"))),
            };
            let (address, _) = constant_buffers
                .get(binding.cbuf as usize)
                .copied()
                .flatten()
                .ok_or_else(|| error(format!("constant buffer {} is not bound", binding.cbuf)))?;
            let handle = u32::from_le_bytes(
                read_bytes(read, address + u64::from(binding.offset), 4)
                    .try_into()
                    .unwrap(),
            );
            // The texture header index in bits 19:0 (Eden texture_cache,
            // TexturePair: the sampler index is in bits 31:20).
            let index = u64::from(handle & 0xf_ffff);
            let words: [u32; 8] = read_bytes(read, state.texture_headers + index * 32, 32)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| u32::from_le_bytes(*bytes))
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let texture = self.texture(&words, kind, read)?;
            bound.push((binding.slot, texture));
        }
        Ok(bound)
    }

    /// The texture of the texture header `words`, as a texture of `kind`
    /// (the type that the function declares): a color target at its
    /// address, or a texture uploaded once from guest memory.
    fn texture(
        &mut self,
        words: &[u32; 8],
        kind: MTLTextureType,
        read: &mut ReadGpu<'_>,
    ) -> Result<Texture, RenderError> {
        let header = TextureHeader::decode(words).map_err(error)?;
        let texture = match self.target_at(header.address) {
            Some(texture) => {
                self.draw_caches.sampled_targets.push(header.address);
                texture
            }
            None => self.uploaded_texture(&header, words, read)?,
        };
        // Views are made once for each texture, swizzle and type.
        let key = (Retained::as_ptr(&texture) as usize, header.swizzle, kind.0);
        if let Some(view) = self.draw_caches.views.get(&key) {
            return Ok(view.clone());
        }
        let view = texture_view(&texture, &header, kind)?;
        if self.draw_caches.views.len() >= MAX_VIEWS {
            self.draw_caches.views.clear();
        }
        self.draw_caches.views.insert(key, view.clone());
        Ok(view)
    }

    /// The texture of `header` (from the header `words`), uploaded from
    /// guest memory the first time.
    fn uploaded_texture(
        &mut self,
        header: &TextureHeader,
        words: &[u32; 8],
        read: &mut ReadGpu<'_>,
    ) -> Result<Texture, RenderError> {
        if let Some((texture, _)) = self.draw_caches.textures.get(&(header.address, *words)) {
            return Ok(texture.clone());
        }
        let mut read_end = header.address;
        let mut read = |at: u64, bytes: &mut [u8]| {
            read_end = read_end.max(at + bytes.len() as u64);
            read(at, bytes)
        };
        let read: &mut ReadGpu<'_> = &mut read;
        let (format, block_bytes, block_width, block_height) =
            texture_format(header).ok_or_else(|| {
                error(format!(
                    "the texture format {:#x} {:?}",
                    header.components, header.data_types
                ))
            })?;
        let blocks_wide = (header.width as usize).div_ceil(block_width);
        let blocks_high = (header.height as usize).div_ceil(block_height);
        let row_bytes = blocks_wide * block_bytes;
        // TEXTURE_TYPE (clb097tex.h): 2 THREE_D, 3 CUBEMAP, 5 TWO_D_ARRAY,
        // 8 CUBEMAP_ARRAY; the others are 2D here.
        let (kind, layers) = match header.texture_type {
            2 => (MTLTextureType::Type3D, 1),
            3 => (MTLTextureType::TypeCube, 6),
            5 => (MTLTextureType::Type2DArray, header.depth as usize),
            8 => (MTLTextureType::TypeCubeArray, header.depth as usize * 6),
            _ => (MTLTextureType::Type2D, 1),
        };
        let linear: Vec<Vec<u8>> = match header.layout {
            Layout::BlockLinear { block_height_log2 } if kind == MTLTextureType::Type3D => {
                let depth = header.depth as usize;
                let size = crate::tiling::block_linear_size_3d(
                    row_bytes,
                    blocks_high,
                    depth,
                    block_height_log2,
                    header.block_depth_log2,
                );
                let tiled = read_bytes(read, header.address, size);
                crate::tiling::deswizzle_3d(
                    &tiled,
                    row_bytes,
                    blocks_high,
                    depth,
                    (block_height_log2, header.block_depth_log2),
                    true,
                )
            }
            Layout::BlockLinear { block_height_log2 } => {
                let size =
                    crate::tiling::block_linear_size(row_bytes, blocks_high, block_height_log2);
                let stride = crate::tiling::layer_stride(
                    header.width as usize,
                    header.height as usize,
                    (block_bytes, block_width, block_height),
                    header.max_mip_level + 1,
                    block_height_log2,
                );
                (0..layers)
                    .map(|layer| {
                        let tiled =
                            read_bytes(read, header.address + (layer * stride) as u64, size);
                        crate::tiling::deswizzle(
                            &tiled,
                            row_bytes,
                            blocks_high,
                            block_height_log2,
                            true,
                        )
                    })
                    .collect()
            }
            Layout::Pitch { pitch } => {
                if layers != 1 || kind != MTLTextureType::Type2D {
                    return Err(error(format!("a pitch texture of {layers} layers")));
                }
                let pitch = pitch as usize;
                let tiled = read_bytes(read, header.address, pitch * blocks_high);
                vec![
                    tiled
                        .chunks(pitch)
                        .flat_map(|row| row[..row_bytes.min(row.len())].to_vec())
                        .collect(),
                ]
            }
        };
        let texture = self.upload(
            format,
            kind,
            header.width,
            header.height,
            &linear,
            row_bytes,
        )?;
        self.draw_caches.textures.insert(
            (header.address, *words),
            (texture.clone(), header.address..read_end),
        );
        Ok(texture)
    }

    /// Forgets the uploaded textures and the copies of guest memory that
    /// come from bytes of `written`, which the GPU wrote since.
    pub fn forget_textures(&mut self, written: Range<u64>) {
        self.forget_memory(&written);
        self.draw_caches
            .textures
            .retain(|_, (_, source)| source.end <= written.start || written.end <= source.start);
    }

    /// The depth and stencil state of `depth`, made once.
    fn depth_stencil_state(
        &mut self,
        depth: &DepthState,
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, RenderError> {
        let key = DepthKey {
            test: depth.test,
            write: depth.write,
            func: depth.func,
            stencil: depth.stencil.map(|faces| {
                faces.map(|face| StencilFace {
                    reference: 0,
                    ..face
                })
            }),
        };
        if let Some(state) = self.draw_caches.depth_states.get(&key) {
            return Ok(state.clone());
        }
        let descriptor = MTLDepthStencilDescriptor::new();
        // Without the depth test the GPU neither tests nor writes depth.
        if depth.test {
            descriptor.setDepthCompareFunction(
                compare_function(depth.func)
                    .ok_or_else(|| error(format!("the depth function {:#x}", depth.func)))?,
            );
            descriptor.setDepthWriteEnabled(depth.write);
        }
        if let Some([front, back]) = depth.stencil {
            for (face, set_back) in [(front, false), (back, true)] {
                let stencil = MTLStencilDescriptor::new();
                let operation = |op| {
                    stencil_operation(op).ok_or_else(|| error(format!("the stencil op {op:#x}")))
                };
                stencil.setStencilFailureOperation(operation(face.fail)?);
                stencil.setDepthFailureOperation(operation(face.depth_fail)?);
                stencil.setDepthStencilPassOperation(operation(face.pass)?);
                stencil.setStencilCompareFunction(
                    compare_function(face.func)
                        .ok_or_else(|| error(format!("the stencil function {:#x}", face.func)))?,
                );
                stencil.setReadMask(face.func_mask);
                stencil.setWriteMask(face.mask);
                if set_back {
                    descriptor.setBackFaceStencil(Some(&stencil));
                } else {
                    descriptor.setFrontFaceStencil(Some(&stencil));
                }
            }
        }
        let state = self
            .device
            .newDepthStencilStateWithDescriptor(&descriptor)
            .ok_or_else(|| error("no depth and stencil state"))?;
        self.draw_caches.depth_states.insert(key, state.clone());
        Ok(state)
    }

    /// The default sampler: linear filtering, clamped to the edge.
    fn sampler(&mut self) -> Result<Retained<ProtocolObject<dyn MTLSamplerState>>, RenderError> {
        if let Some(sampler) = &self.draw_caches.sampler {
            return Ok(sampler.clone());
        }
        let descriptor = MTLSamplerDescriptor::new();
        descriptor.setMinFilter(MTLSamplerMinMagFilter::Linear);
        descriptor.setMagFilter(MTLSamplerMinMagFilter::Linear);
        let sampler = self
            .device
            .newSamplerStateWithDescriptor(&descriptor)
            .ok_or_else(|| error("no sampler"))?;
        self.draw_caches.sampler = Some(sampler.clone());
        Ok(sampler)
    }

    /// Notes that a draw was skipped for `why`, and gives true the first
    /// time.
    pub fn first_warning(&mut self, why: &str) -> bool {
        self.draw_caches.warned.insert(why.to_string())
    }
}

/// The Metal operation of a blend op of clc797.h (SET_BLEND_COLOR_OP: OGL
/// FUNC_ADD 0x8006 to MAX 0x8008, FUNC_SUBTRACT 0x800a and
/// FUNC_REVERSE_SUBTRACT 0x800b, or D3D ADD 1 to MAX 5).
fn blend_operation(op: u32) -> Option<MTLBlendOperation> {
    Some(match op {
        0x8006 | 1 => MTLBlendOperation::Add,
        0x800a | 2 => MTLBlendOperation::Subtract,
        0x800b | 3 => MTLBlendOperation::ReverseSubtract,
        0x8007 | 4 => MTLBlendOperation::Min,
        0x8008 | 5 => MTLBlendOperation::Max,
        _ => return None,
    })
}

/// The Metal factor of a blend coefficient of clc797.h
/// (SET_BLEND_COLOR_SOURCE_COEFF: the OGL values and the D3D values).
fn blend_factor(factor: u32) -> Option<MTLBlendFactor> {
    Some(match factor {
        0x4000 | 0x1 => MTLBlendFactor::Zero,
        0x4001 | 0x2 => MTLBlendFactor::One,
        0x4300 | 0x3 => MTLBlendFactor::SourceColor,
        0x4301 | 0x4 => MTLBlendFactor::OneMinusSourceColor,
        0x4302 | 0x5 => MTLBlendFactor::SourceAlpha,
        0x4303 | 0x6 => MTLBlendFactor::OneMinusSourceAlpha,
        0x4304 | 0x7 => MTLBlendFactor::DestinationAlpha,
        0x4305 | 0x8 => MTLBlendFactor::OneMinusDestinationAlpha,
        0x4306 | 0x9 => MTLBlendFactor::DestinationColor,
        0x4307 | 0xa => MTLBlendFactor::OneMinusDestinationColor,
        0x4308 | 0xb => MTLBlendFactor::SourceAlphaSaturated,
        0xc001 | 0xe => MTLBlendFactor::BlendColor,
        0xc002 | 0xf => MTLBlendFactor::OneMinusBlendColor,
        0xc003 => MTLBlendFactor::BlendAlpha,
        0xc004 => MTLBlendFactor::OneMinusBlendAlpha,
        0xc900 | 0x10 => MTLBlendFactor::Source1Color,
        0xc901 | 0x11 => MTLBlendFactor::OneMinusSource1Color,
        0xc902 | 0x12 => MTLBlendFactor::Source1Alpha,
        0xc903 | 0x13 => MTLBlendFactor::OneMinusSource1Alpha,
        _ => return None,
    })
}

/// Sets the blending and the write mask of `attachment` from `blend`.
fn set_blend(
    attachment: &MTLRenderPipelineColorAttachmentDescriptor,
    blend: &Blend,
) -> Result<(), RenderError> {
    let mut mask = MTLColorWriteMask::None;
    for (bit, channel) in [
        (0, MTLColorWriteMask::Red),
        (4, MTLColorWriteMask::Green),
        (8, MTLColorWriteMask::Blue),
        (12, MTLColorWriteMask::Alpha),
    ] {
        if blend.write >> bit & 1 == 1 {
            mask |= channel;
        }
    }
    attachment.setWriteMask(mask);
    if !blend.enabled {
        return Ok(());
    }
    let operation = |op| blend_operation(op).ok_or_else(|| error(format!("the blend op {op:#x}")));
    let factor = |factor| {
        blend_factor(factor).ok_or_else(|| error(format!("the blend coefficient {factor:#x}")))
    };
    attachment.setBlendingEnabled(true);
    attachment.setRgbBlendOperation(operation(blend.color_op)?);
    attachment.setSourceRGBBlendFactor(factor(blend.color_source)?);
    attachment.setDestinationRGBBlendFactor(factor(blend.color_dest)?);
    attachment.setAlphaBlendOperation(operation(blend.alpha_op)?);
    attachment.setSourceAlphaBlendFactor(factor(blend.alpha_source)?);
    attachment.setDestinationAlphaBlendFactor(factor(blend.alpha_dest)?);
    Ok(())
}

/// The parts of a `DepthState` that a Metal depth and stencil state holds:
/// all but the target and the stencil reference values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DepthKey {
    test: bool,
    write: bool,
    func: u32,
    stencil: Option<[StencilFace; 2]>,
}

/// The Metal function of a depth or stencil function of clc797.h
/// (SET_DEPTH_FUNC: OGL NEVER 0x200 to ALWAYS 0x207, or D3D NEVER 1 to
/// ALWAYS 8, in the order of MTLCompareFunction).
fn compare_function(func: u32) -> Option<MTLCompareFunction> {
    let index = match func {
        0x200..=0x207 => func - 0x200,
        1..=8 => func - 1,
        _ => return None,
    };
    Some(MTLCompareFunction(index as usize))
}

/// The Metal operation of a stencil op of clc797.h (SET_STENCIL_OP_FAIL:
/// the OGL values and the D3D values KEEP 1 to DECR 8).
fn stencil_operation(op: u32) -> Option<MTLStencilOperation> {
    Some(match op {
        0x1e00 | 1 => MTLStencilOperation::Keep,
        0 | 2 => MTLStencilOperation::Zero,
        0x1e01 | 3 => MTLStencilOperation::Replace,
        0x1e02 | 4 => MTLStencilOperation::IncrementClamp,
        0x1e03 | 5 => MTLStencilOperation::DecrementClamp,
        0x150a | 6 => MTLStencilOperation::Invert,
        0x8507 | 7 => MTLStencilOperation::IncrementWrap,
        0x8508 | 8 => MTLStencilOperation::DecrementWrap,
        _ => return None,
    })
}

/// The Metal swizzle of an X, Y, Z or W SOURCE of a texture header
/// (clb097tex.h: IN_ZERO 0, IN_R to IN_A 2 to 5, IN_ONE_INT 6 and
/// IN_ONE_FLOAT 7).
fn swizzle(source: u32) -> Result<MTLTextureSwizzle, RenderError> {
    Ok(match source {
        0 => MTLTextureSwizzle::Zero,
        2 => MTLTextureSwizzle::Red,
        3 => MTLTextureSwizzle::Green,
        4 => MTLTextureSwizzle::Blue,
        5 => MTLTextureSwizzle::Alpha,
        6 | 7 => MTLTextureSwizzle::One,
        source => return Err(error(format!("the texture swizzle source {source}"))),
    })
}

/// `texture` as the function reads it: with the swizzle of `header`, and
/// of the type `kind` (a 2D texture is an array of one layer, and an array
/// read as 2D gives its first layer).
fn texture_view(
    texture: &Texture,
    header: &TextureHeader,
    kind: MTLTextureType,
) -> Result<Texture, RenderError> {
    let channels = MTLTextureSwizzleChannels {
        red: swizzle(header.swizzle[0])?,
        green: swizzle(header.swizzle[1])?,
        blue: swizzle(header.swizzle[2])?,
        alpha: swizzle(header.swizzle[3])?,
    };
    let identity = MTLTextureSwizzleChannels {
        red: MTLTextureSwizzle::Red,
        green: MTLTextureSwizzle::Green,
        blue: MTLTextureSwizzle::Blue,
        alpha: MTLTextureSwizzle::Alpha,
    };
    // Depth and stencil textures read without a swizzle.
    let format = texture.pixelFormat();
    let channels = if crate::metal_gpu::has_depth(format) || crate::metal_gpu::has_stencil(format) {
        identity
    } else {
        channels
    };
    let have = texture.textureType();
    if have == kind && channels == identity {
        return Ok(texture.clone());
    }
    let slices = match (have, kind) {
        (_, MTLTextureType::Type2D) | (MTLTextureType::Type2D, MTLTextureType::Type2DArray) => 1,
        (MTLTextureType::Type2DArray, MTLTextureType::Type2DArray) => texture.arrayLength(),
        (MTLTextureType::Type3D, MTLTextureType::Type3D) => 1,
        (MTLTextureType::TypeCube, MTLTextureType::TypeCube) => 6,
        (MTLTextureType::TypeCubeArray, MTLTextureType::TypeCubeArray) => texture.arrayLength() * 6,
        (have, kind) => {
            return Err(error(format!(
                "a texture of type {} read as type {}",
                have.0, kind.0
            )));
        }
    };
    // SAFETY: the levels and slices are those of `texture`, whose usage
    // has PixelFormatView.
    unsafe {
        texture.newTextureViewWithPixelFormat_textureType_levels_slices_swizzle(
            texture.pixelFormat(),
            kind,
            NSRange::new(0, texture.mipmapLevelCount()),
            NSRange::new(0, slices),
            channels,
        )
    }
    .ok_or_else(|| error("no texture view"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal_gpu::MetalGpu;
    use crate::shader::tests::{pixel_constant, vertex_memory, vertex_passthrough};

    #[test]
    fn vertex_formats_and_topologies_map_to_metal() {
        assert_eq!(vertex_format(0x01, 7), Some(MTLVertexFormat::Float4));
        assert_eq!(
            vertex_format(0x0a, 2),
            Some(MTLVertexFormat::UChar4Normalized)
        );
        assert_eq!(vertex_format(0x3e, 7), None);
        assert_eq!(
            vertex_format(0x30, 1),
            Some(MTLVertexFormat::Int1010102Normalized)
        );
        assert_eq!(primitive_type(4), Some(MTLPrimitiveType::Triangle));
        assert_eq!(primitive_type(5), Some(MTLPrimitiveType::TriangleStrip));
        assert_eq!(primitive_type(7), None);
    }

    /// The swizzle sources of a texture header: 0 zero, 2 to 5 the
    /// components, 6 and 7 one.
    #[test]
    fn header_swizzles_map_to_metal() {
        let sources = [0, 2, 3, 4, 5, 6, 7].map(|source| swizzle(source).unwrap());
        assert_eq!(
            sources,
            [
                MTLTextureSwizzle::Zero,
                MTLTextureSwizzle::Red,
                MTLTextureSwizzle::Green,
                MTLTextureSwizzle::Blue,
                MTLTextureSwizzle::Alpha,
                MTLTextureSwizzle::One,
                MTLTextureSwizzle::One,
            ]
        );
        assert!(swizzle(1).is_err());
    }

    /// The bytes of an upload arena from the start of `slice`.
    fn contents(slice: &Slice) -> Vec<u8> {
        let buffer = &slice.buffer;
        // SAFETY: a shared buffer has `length` bytes at `contents`, and no
        // command buffer writes it.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.contents().as_ptr().cast::<u8>(), buffer.length())
        };
        bytes[slice.offset..].to_vec()
    }

    /// The global memory table has the count of ranges, then the GPU
    /// address, size and Metal address of a copy of each range at a
    /// pointer of the constant buffers; a size of 0 reads a window of 64
    /// KiB.
    #[test]
    fn global_memory_comes_from_the_pointers_in_constant_buffers() {
        let mut gpu = match MetalGpu::new() {
            Ok(gpu) => gpu,
            Err(error) if error.to_string().contains("no Metal device") => {
                eprintln!("skipped: this machine has no Metal device");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        let translation = crate::shader::translate(Stage::Vertex, &vertex_memory()).unwrap();
        assert_eq!(translation.global_pointers, [(0, 0x40)]);
        for (size, read_size) in [(0x20_u32, 0x20_usize), (0, 0x1_0000)] {
            // Constant buffer 0 at 0x1000 holds the pointer 0x2000 and the
            // size at 0x40; the memory at 0x2000 counts up.
            let mut memory: Vec<u8> = (0..0x1_4000).map(|i| (i % 251) as u8).collect();
            memory[0x1040..0x1048].copy_from_slice(&0x2000_u64.to_le_bytes());
            memory[0x1048..0x104c].copy_from_slice(&size.to_le_bytes());
            let mut read = |address: u64, bytes: &mut [u8]| {
                let at = address as usize;
                bytes.copy_from_slice(&memory[at..at + bytes.len()]);
                true
            };
            let (table, data) = gpu
                .global_memory(&translation, &[Some((0x1000, 0x100))], &mut read)
                .unwrap();
            let table = contents(&table);
            let word = |i: usize| u64::from_le_bytes(table[8 * i..8 * i + 8].try_into().unwrap());
            assert_eq!(word(0), 1);
            assert_eq!((word(4), word(5)), (0x2000, read_size as u64));
            assert_eq!(word(6), data[0].gpu_address());
            let expected: Vec<u8> = (0x2000..0x2000 + read_size)
                .map(|i| (i % 251) as u8)
                .collect();
            assert_eq!(contents(&data[0])[..read_size], expected);
        }
    }

    /// The target of `draw_color`: 8 by 4 pixels of A8B8G8R8 UNORM.
    const TARGET: TargetDesc = TargetDesc {
        address: 0x10_0000,
        width: 8,
        height: 4,
        format: 0xd5,
        depth: false,
    };

    /// A Z32_FLOAT depth target of the size of `TARGET`.
    const DEPTH: TargetDesc = TargetDesc {
        address: 0x20_0000,
        width: 8,
        height: 4,
        format: 0x0a,
        depth: true,
    };

    /// A Metal GPU, or None on a machine without a Metal device.
    fn metal() -> Option<MetalGpu> {
        match MetalGpu::new() {
            Ok(gpu) => Some(gpu),
            Err(error) if error.to_string().contains("no Metal device") => {
                eprintln!("skipped: this machine has no Metal device");
                None
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Draws a triangle that covers `TARGET` at depth 0.5, with a
    /// passthrough vertex program and a pixel program of the color `rgba`,
    /// with `blend` and `depth`, and gives the pixels of the target.
    fn draw_color(
        gpu: &mut MetalGpu,
        rgba: [f32; 4],
        blend: Blend,
        depth: Option<DepthState>,
    ) -> Vec<u8> {
        draw(gpu, rgba, |state| {
            state.blends = vec![blend];
            state.depth = depth;
        })
    }

    /// Draws as `draw_color` does, with opaque writes, no depth target, and
    /// the state that `edit` changes.
    fn draw(gpu: &mut MetalGpu, rgba: [f32; 4], edit: impl FnOnce(&mut DrawState)) -> Vec<u8> {
        draw_waiting(gpu, rgba, edit, true)
    }

    /// Draws as `draw` does; with `wait`, a draw that a compiling pipeline
    /// skipped draws again once the pipeline is ready.
    fn draw_waiting(
        gpu: &mut MetalGpu,
        rgba: [f32; 4],
        edit: impl FnOnce(&mut DrawState),
        wait: bool,
    ) -> Vec<u8> {
        // The vertex program at 0x1000, the pixel program at 0x2000, and
        // three vertices of a position and an attribute at 0x3000.
        let mut memory = vec![0_u8; 0x4000];
        let vertex = vertex_passthrough();
        memory[0x1000..0x1000 + vertex.len()].copy_from_slice(&vertex);
        let pixel = pixel_constant(rgba.map(f32::to_bits));
        memory[0x2000..0x2000 + pixel.len()].copy_from_slice(&pixel);
        let positions = [[-1.0_f32, -1.0], [3.0, -1.0], [-1.0, 3.0]];
        for (i, [x, y]) in positions.iter().enumerate() {
            let words = [*x, *y, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
            for (j, word) in words.iter().enumerate() {
                let at = 0x3000 + i * 32 + j * 4;
                memory[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        // R32_G32_B32_A32 (0x01 in 26:21) FLOAT (7 in 29:27) from stream 0,
        // at offsets 0 and 16 (20:7).
        let float4 = 0x01 << 21 | 7 << 27;
        let mut attributes = [1 << 6; 32];
        attributes[0] = float4;
        attributes[1] = float4 | 16 << 7;
        let mut streams = [Stream::default(); 16];
        streams[0] = Stream {
            address: 0x3000,
            size: 96,
            stride: 32,
            enabled: true,
            instanced: false,
            divisor: 0,
        };
        let target = TARGET;
        let state = DrawState {
            topology: 4,
            first: 0,
            count: 3,
            base_vertex: 0,
            base_instance: 0,
            index_buffer: None,
            targets: vec![target],
            viewport: [4.0, 2.0, 0.5, 4.0, 2.0, 0.5],
            depth_minus_one_to_one: false,
            vertex_program: 0x1000,
            pixel_program: 0x2000,
            vertex_constant_buffers: Vec::new(),
            pixel_constant_buffers: Vec::new(),
            constant_buffer_writes: [Vec::new(), Vec::new()],
            attributes,
            streams,
            texture_headers: 0,
            blends: vec![OPAQUE],
            depth: None,
            scissor: None,
            sample_counter: None,
            blend_constant: [0.0; 4],
        };
        let mut read = |address: u64, bytes: &mut [u8]| {
            let at = address as usize;
            match memory.get(at..at + bytes.len()) {
                Some(source) => {
                    bytes.copy_from_slice(source);
                    true
                }
                None => false,
            }
        };
        let mut state = state;
        edit(&mut state);
        // A draw with a pipeline that is still compiling is skipped: wait
        // for the compiler and draw again.
        gpu.draw(&state, &mut read).unwrap();
        if wait && gpu.draw_caches.compiler.finish() {
            gpu.draw(&state, &mut read).unwrap();
        }
        let (width, height, pixels) = gpu.read_rgba(target.address).unwrap().unwrap();
        assert_eq!((width, height), (8, 4));
        pixels
    }

    /// The color of each pixel of `pixels`, which must all be the same.
    fn one_color(pixels: &[u8]) -> [u8; 4] {
        let first: [u8; 4] = pixels[..4].try_into().unwrap();
        assert!(pixels.chunks(4).all(|pixel| pixel == first), "{pixels:?}");
        first
    }

    /// Writes R, G, B and A, without blending.
    const OPAQUE: Blend = Blend {
        enabled: false,
        color_op: 0,
        color_source: 0,
        color_dest: 0,
        alpha_op: 0,
        alpha_source: 0,
        alpha_dest: 0,
        write: 0x1111,
    };

    /// A triangle that covers an 8 by 4 target, with a passthrough vertex
    /// program and a pixel program of one color, fills the target with
    /// that color.
    #[test]
    fn a_draw_fills_its_target_with_the_color_of_its_pixel_program() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let pixels = draw_color(&mut gpu, [0.0, 1.0, 0.0, 1.0], OPAQUE, None);
        assert_eq!(one_color(&pixels), [0, 0xff, 0, 0xff]);
    }

    /// On a red target, green blended with ADD and coefficients ONE and
    /// ONE gives yellow; green with only the B and A write enables keeps
    /// red.
    #[test]
    fn draws_blend_and_mask_their_writes() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let red = [1.0_f32, 0.0, 0.0, 1.0].map(f32::to_bits);
        let add = Blend {
            enabled: true,
            color_op: 0x8006,
            color_source: 0x4001,
            color_dest: 0x4001,
            alpha_op: 0x8006,
            alpha_source: 0x4001,
            alpha_dest: 0x4000,
            write: 0x1111,
        };
        gpu.clear(TARGET, red).unwrap();
        let pixels = draw_color(&mut gpu, [0.0, 1.0, 0.0, 1.0], add, None);
        assert_eq!(one_color(&pixels), [0xff, 0xff, 0, 0xff]);
        gpu.clear(TARGET, red).unwrap();
        let masked = Blend {
            write: 0x1100,
            ..OPAQUE
        };
        let pixels = draw_color(&mut gpu, [0.0, 1.0, 0.0, 1.0], masked, None);
        assert_eq!(one_color(&pixels), [0xff, 0, 0, 0xff]);
    }

    /// A draw at depth 0.5 with the depth test LESS does not pass a depth
    /// of 0.25, and passes 0.75.
    #[test]
    fn draws_test_their_depth() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let red = [1.0_f32, 0.0, 0.0, 1.0].map(f32::to_bits);
        let less = DepthState {
            target: DEPTH,
            test: true,
            write: false,
            func: 0x201,
            stencil: None,
        };
        for (clear, expected) in [(0.25, [0xff, 0, 0, 0xff]), (0.75, [0, 0xff, 0, 0xff])] {
            gpu.clear(TARGET, red).unwrap();
            gpu.clear_depth(DEPTH, Some(clear), None).unwrap();
            let pixels = draw_color(&mut gpu, [0.0, 1.0, 0.0, 1.0], OPAQUE, Some(less));
            assert_eq!(one_color(&pixels), expected, "depth {clear}");
        }
    }

    /// A scissor of the left half keeps the right half red; a masked clear
    /// of green on red gives yellow; a draw with a sample counter counts
    /// the samples that passed, and a reset sets the count to 0.
    #[test]
    fn scissors_masked_clears_and_sample_counts() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let red = [1.0_f32, 0.0, 0.0, 1.0].map(f32::to_bits);
        gpu.clear(TARGET, red).unwrap();
        let pixels = draw(&mut gpu, [0.0, 1.0, 0.0, 1.0], |state| {
            state.scissor = Some([0, 4, 0, 4]);
            state.sample_counter = Some(7);
        });
        for (i, pixel) in pixels.chunks(4).enumerate() {
            let expected = if i % 8 < 4 {
                [0, 0xff, 0, 0xff]
            } else {
                [0xff, 0, 0, 0xff]
            };
            assert_eq!(pixel, expected, "pixel {i}");
        }
        assert_eq!(gpu.samples(7), 16);
        gpu.reset_samples(7);
        assert_eq!(gpu.samples(7), 0);
        let green = [0.0_f32, 1.0, 0.0, 1.0].map(f32::to_bits);
        gpu.clear(TARGET, red).unwrap();
        gpu.clear_masked(TARGET, green, 0b0010).unwrap();
        let (_, _, pixels) = gpu.read_rgba(TARGET.address).unwrap().unwrap();
        assert_eq!(one_color(&pixels), [0xff, 0xff, 0, 0xff]);
    }

    /// A texture header of `components` with the R type `data_type`.
    fn header(components: u32, data_type: u32, srgb: bool) -> TextureHeader {
        TextureHeader {
            address: 0,
            width: 16,
            height: 16,
            depth: 1,
            layout: crate::texture_header::Layout::Pitch { pitch: 64 },
            components,
            data_types: [data_type; 4],
            swizzle: [2, 3, 4, 5],
            texture_type: 1,
            srgb,
            max_mip_level: 0,
            block_depth_log2: 0,
        }
    }

    /// Texture formats: the Metal format, the bytes of a block, and the
    /// width and height of a block.
    #[test]
    fn texture_formats_map_to_metal() {
        use MTLPixelFormat as F;
        assert_eq!(
            texture_format(&header(0x03, 7, false)),
            Some((F::RGBA16Float, 8, 1, 1))
        );
        assert_eq!(
            texture_format(&header(0x0c, 1, false)),
            Some((F::RG16Snorm, 4, 1, 1))
        );
        assert_eq!(
            texture_format(&header(0x41, 2, true)),
            Some((F::ASTC_5x5_sRGB, 16, 5, 5))
        );
        assert_eq!(
            texture_format(&header(0x11, 7, false)),
            Some((F::BC6H_RGBUfloat, 16, 4, 4))
        );
        assert_eq!(texture_format(&header(0x7f, 2, false)), None);
        let color_format = crate::metal_gpu::color_format;
        assert_eq!(color_format(0xc6), Some(F::RGBA16Unorm));
        assert_eq!(color_format(0xf9), Some(F::RGBA8Unorm));
        assert_eq!(color_format(0xe7), Some(F::BGRA8Unorm_sRGB));
    }

    /// An attribute of the type UINT goes to the vertex function as an
    /// integer vector, and its bits reach the registers: the position
    /// floats given as R32G32B32A32 UINT draw as they do as FLOAT. USCALED
    /// reads the integers as floats.
    #[test]
    fn integer_attributes_reach_the_program() {
        assert_eq!(vertex_format(0x01, 4), Some(MTLVertexFormat::UInt4));
        assert_eq!(vertex_format(0x01, 3), Some(MTLVertexFormat::Int4));
        let Some(mut gpu) = metal() else {
            return;
        };
        let pixels = draw(&mut gpu, [0.0, 1.0, 0.0, 1.0], |state| {
            // R32_G32_B32_A32 UINT (4 in 29:27) from stream 0.
            state.attributes[0] = 0x01 << 21 | 4 << 27;
        });
        assert_eq!(one_color(&pixels), [0, 0xff, 0, 0xff]);
    }

    /// A depth texture reads without the swizzle of its header; a color
    /// texture takes it.
    #[test]
    fn depth_textures_read_without_a_swizzle() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let mut swizzled = header(0x08, 2, false);
        swizzled.swizzle = [5, 4, 3, 2];
        for (desc, identity) in [(DEPTH, true), (TARGET, false)] {
            let texture = gpu.target(desc).unwrap();
            let view = texture_view(&texture, &swizzled, MTLTextureType::Type2D).unwrap();
            let red = view.swizzle().red;
            assert_eq!(red == MTLTextureSwizzle::Red, identity, "{desc:?}");
        }
    }

    /// A write forgets the uploaded textures whose bytes it overlaps, and
    /// keeps the others.
    #[test]
    fn writes_forget_the_textures_of_their_bytes() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let texture = gpu.target(TARGET).unwrap();
        for (address, source) in [(0x1000, 0x1000..0x2000), (0x3000, 0x3000..0x3800)] {
            gpu.draw_caches
                .textures
                .insert((address, [0; 8]), (texture.clone(), source));
        }
        gpu.forget_textures(0x1800..0x3000);
        let kept: Vec<u64> = gpu.draw_caches.textures.keys().map(|key| key.0).collect();
        assert_eq!(kept, [0x3000]);
    }

    /// A refused program goes to `<stage>-<address>.bin` in the folder.
    #[test]
    fn refused_programs_are_dumped() {
        let folder = std::env::temp_dir().join(format!("smac-shader-dump-{}", std::process::id()));
        dump_refused(&folder, Stage::Pixel, 0x1_2340, &[1, 2, 3]);
        let bytes = std::fs::read(folder.join("Pixel-12340.bin")).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(bytes, [1, 2, 3]);
    }

    /// The draws of a batch read the same guest memory once; a write to
    /// those bytes, or the end of the batch, makes the next draw read it
    /// again.
    #[test]
    fn a_batch_reads_guest_memory_once() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let mut reads = 0;
        let mut read = |_: u64, bytes: &mut [u8]| {
            reads += 1;
            bytes.fill(7);
            true
        };
        for _ in 0..2 {
            gpu.guest_buffer(0x1000, 16, &mut read).unwrap();
        }
        gpu.forget_textures(0x1008..0x1010);
        gpu.guest_buffer(0x1000, 16, &mut read).unwrap();
        gpu.forget_textures(0x2000..0x2010);
        gpu.guest_buffer(0x1000, 16, &mut read).unwrap();
        gpu.flush();
        gpu.guest_buffer(0x1000, 16, &mut read).unwrap();
        assert_eq!(reads, 3);
    }

    /// A draw whose pipeline is new is skipped while the pipeline
    /// compiles; a new program at the address of an old one, with other
    /// first bytes, is translated again.
    #[test]
    fn new_pipelines_compile_in_the_background() {
        let Some(mut gpu) = metal() else {
            return;
        };
        let red = [1.0_f32, 0.0, 0.0, 1.0].map(f32::to_bits);
        gpu.clear(TARGET, red).unwrap();
        let pixels = draw(&mut gpu, [0.0, 1.0, 0.0, 1.0], |_| {});
        assert_eq!(one_color(&pixels), [0, 0xff, 0, 0xff]);
        // A blue program at the same address: its first instructions
        // differ, so it is not the cached green one.
        let pixels = draw(&mut gpu, [0.0, 0.0, 1.0, 1.0], |_| {});
        assert_eq!(one_color(&pixels), [0, 0, 0xff, 0xff]);
        // The first draw of a new pipeline (a new write mask) leaves the
        // target as it was; once the pipeline is ready, it draws.
        gpu.clear(TARGET, red).unwrap();
        let green_only = |state: &mut DrawState| {
            state.blends = vec![Blend {
                write: 0x0010,
                ..OPAQUE
            }];
        };
        let pixels = draw_waiting(&mut gpu, [0.0, 1.0, 0.0, 1.0], green_only, false);
        assert_eq!(one_color(&pixels), [0xff, 0, 0, 0xff]);
        let pixels = draw(&mut gpu, [0.0, 1.0, 0.0, 1.0], green_only);
        assert_eq!(one_color(&pixels), [0xff, 0xff, 0, 0xff]);
    }

    /// The depth and stencil functions and stencil ops have their OGL and
    /// D3D values, and the depth formats their Metal formats.
    #[test]
    fn depth_values_map_to_metal() {
        assert_eq!(compare_function(0x201), Some(MTLCompareFunction::Less));
        assert_eq!(compare_function(8), Some(MTLCompareFunction::Always));
        assert_eq!(compare_function(0x208), None);
        assert_eq!(
            stencil_operation(0x1e01),
            Some(MTLStencilOperation::Replace)
        );
        assert_eq!(
            stencil_operation(8),
            Some(MTLStencilOperation::DecrementWrap)
        );
        assert_eq!(stencil_operation(0x1e04), None);
        let depth_format = crate::metal_gpu::depth_format;
        assert_eq!(depth_format(0x0a), Some(MTLPixelFormat::Depth32Float));
        assert_eq!(
            depth_format(0x14),
            Some(MTLPixelFormat::Depth32Float_Stencil8)
        );
        assert_eq!(depth_format(0x99), None);
    }

    /// The blend ops and coefficients have their OGL and D3D values.
    #[test]
    fn blend_values_map_to_metal() {
        assert_eq!(blend_operation(0x8006), Some(MTLBlendOperation::Add));
        assert_eq!(blend_operation(3), Some(MTLBlendOperation::ReverseSubtract));
        assert_eq!(blend_operation(0x8009), None);
        assert_eq!(
            blend_factor(0x4303),
            Some(MTLBlendFactor::OneMinusSourceAlpha)
        );
        assert_eq!(blend_factor(0x6), Some(MTLBlendFactor::OneMinusSourceAlpha));
        assert_eq!(blend_factor(0xc001), Some(MTLBlendFactor::BlendColor));
        assert_eq!(blend_factor(0x4400), None);
    }
}
