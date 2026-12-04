// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Metal renderer of the GPU. `SMAC_METAL_GPU=1` turns it on; without
//! it the null GPU draws nothing.
//!
//! Each color target of the guest is a Metal texture, which a cache keeps
//! by its GPU address. Clears of the 3D engine clear the texture. A present
//! reads the texture of the presented image back as RGBA8 pixels.
//!
//! The textures do not live in guest memory: what the guest GPU writes
//! stays in the textures, and what the CPU writes to a target does not
//! reach them.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLClearColor, MTLColorWriteMask, MTLCommandBuffer, MTLCommandBufferStatus,
    MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary,
    MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLResourceOptions, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor,
    MTLTextureType, MTLTextureUsage, MTLVisibilityResultMode,
};

use crate::renderer::{RenderError, read_texture};

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type CommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;
pub(crate) type Encoder = Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>;

/// The number of draws after which a batch goes to the GPU without a
/// present, so that the GPU starts on long frames.
const FLUSH_DRAWS: u32 = 512;

/// The number of draws that count passed samples in one render pass: the
/// u64 slots of its visibility result buffer.
const VISIBILITY_SLOTS: usize = 256;

/// The render pass that is open: its color and depth targets, its
/// encoder, and its visibility result buffer with the next free slot, if
/// it has one.
struct Pass {
    targets: Vec<TargetDesc>,
    depth: Option<TargetDesc>,
    encoder: Encoder,
    visibility: Option<(Buffer, usize)>,
}

/// The commands that have not gone to the GPU: one command buffer, the
/// render pass that is open in it, and the buffers that the commands read.
#[derive(Default)]
struct Batch {
    buffer: Option<CommandBuffer>,
    pass: Option<Pass>,
    keep: Vec<Buffer>,
    draws: u32,
    /// Copies of guest memory that the draws of the batch read, by GPU
    /// address, size and kind (see `guest_copy`).
    memory: HashMap<(u64, u64, u64), Slice>,
    /// The upload arena that the draws fill, and its bytes in use.
    arena: Option<(Buffer, usize)>,
}

/// A part of an upload arena: its buffer and the offset of the part.
#[derive(Clone)]
pub(crate) struct Slice {
    pub buffer: Buffer,
    pub offset: usize,
}

impl Slice {
    /// The Metal GPU address of the part.
    pub fn gpu_address(&self) -> u64 {
        self.buffer.gpuAddress() + self.offset as u64
    }
}

/// The bytes of an upload arena, and the alignment of its parts (Metal
/// wants constant buffer offsets of 256 bytes on macOS).
const ARENA_BYTES: usize = 64 << 20;
const ARENA_ALIGN: usize = 256;

/// The renderer of the run, if `SMAC_METAL_GPU=1` turns it on and a Metal
/// device exists.
pub fn metal_gpu() -> Option<&'static Mutex<MetalGpu>> {
    static GPU: OnceLock<Option<Mutex<MetalGpu>>> = OnceLock::new();
    GPU.get_or_init(|| {
        if std::env::var_os("SMAC_METAL_GPU").is_none_or(|value| value != "1") {
            return None;
        }
        match MetalGpu::new() {
            Ok(gpu) => Some(Mutex::new(gpu)),
            Err(error) => {
                eprintln!("smac: the Metal GPU does not start: {error}");
                None
            }
        }
    })
    .as_ref()
}

/// The Metal pixel format of a color target format of the 3D engine
/// (clc797.h, SET_COLOR_TARGET_FORMAT_V), for the formats that Smac has.
pub fn color_format(format: u32) -> Option<MTLPixelFormat> {
    // The X formats write their unused channel as Metal writes alpha.
    Some(match format {
        0xc0 | 0xc3 => MTLPixelFormat::RGBA32Float,
        0xc6 => MTLPixelFormat::RGBA16Unorm,
        0xc7 => MTLPixelFormat::RGBA16Snorm,
        0xca | 0xce => MTLPixelFormat::RGBA16Float,
        0xcb => MTLPixelFormat::RG32Float,
        0xcf | 0xe6 => MTLPixelFormat::BGRA8Unorm,
        0xd0 | 0xe7 => MTLPixelFormat::BGRA8Unorm_sRGB,
        0xd1 => MTLPixelFormat::RGB10A2Unorm,
        0xd5 | 0xf9 => MTLPixelFormat::RGBA8Unorm,
        0xd6 | 0xfa => MTLPixelFormat::RGBA8Unorm_sRGB,
        0xd7 => MTLPixelFormat::RGBA8Snorm,
        0xda => MTLPixelFormat::RG16Unorm,
        0xdb => MTLPixelFormat::RG16Snorm,
        0xde => MTLPixelFormat::RG16Float,
        0xdf => MTLPixelFormat::BGR10A2Unorm,
        0xe0 => MTLPixelFormat::RG11B10Float,
        0xe5 => MTLPixelFormat::R32Float,
        0xea => MTLPixelFormat::RG8Unorm,
        0xeb => MTLPixelFormat::RG8Snorm,
        0xee => MTLPixelFormat::R16Unorm,
        0xef => MTLPixelFormat::R16Snorm,
        0xf2 => MTLPixelFormat::R16Float,
        0xf3 => MTLPixelFormat::R8Unorm,
        0xf4 => MTLPixelFormat::R8Snorm,
        0xc1 | 0xc4 => MTLPixelFormat::RGBA32Sint,
        0xc2 | 0xc5 => MTLPixelFormat::RGBA32Uint,
        0xc8 => MTLPixelFormat::RGBA16Sint,
        0xc9 => MTLPixelFormat::RGBA16Uint,
        0xcc => MTLPixelFormat::RG32Sint,
        0xcd => MTLPixelFormat::RG32Uint,
        0xd2 => MTLPixelFormat::RGB10A2Uint,
        0xd8 => MTLPixelFormat::RGBA8Sint,
        0xd9 => MTLPixelFormat::RGBA8Uint,
        0xdc => MTLPixelFormat::RG16Sint,
        0xdd => MTLPixelFormat::RG16Uint,
        0xe3 => MTLPixelFormat::R32Sint,
        0xe4 => MTLPixelFormat::R32Uint,
        0xec => MTLPixelFormat::RG8Sint,
        0xed => MTLPixelFormat::RG8Uint,
        0xf0 => MTLPixelFormat::R16Sint,
        0xf1 => MTLPixelFormat::R16Uint,
        0xf5 => MTLPixelFormat::R8Sint,
        0xf6 => MTLPixelFormat::R8Uint,
        _ => return None,
    })
}

/// The clear color of Metal for SET_COLOR_CLEAR_VALUE `color` of a color
/// target of `format`: the values hold floats, or integers for the integer
/// formats, which Metal takes as doubles.
fn clear_values(format: u32, color: [u32; 4]) -> [f64; 4] {
    color.map(|bits| match integer_signed(format) {
        Some(true) => f64::from(bits as i32),
        Some(false) => f64::from(bits),
        None => f64::from(f32::from_bits(bits)),
    })
}

/// For the integer color target formats of `color_format`, whether they
/// are signed; None for the others.
pub fn integer_signed(format: u32) -> Option<bool> {
    match format {
        0xc1 | 0xc4 | 0xc8 | 0xcc | 0xd8 | 0xdc | 0xe3 | 0xec | 0xf0 | 0xf5 => Some(true),
        0xc2 | 0xc5 | 0xc9 | 0xcd | 0xd2 | 0xd9 | 0xdd | 0xe4 | 0xed | 0xf1 | 0xf6 => Some(false),
        _ => None,
    }
}

/// The Metal pixel format of a depth target format of the 3D engine
/// (clc797.h, SET_ZT_FORMAT_V). Apple GPUs have no 24-bit depth, so the
/// 24-bit formats take 32-bit float depth, as Hydra and MoltenVK do.
pub fn depth_format(format: u32) -> Option<MTLPixelFormat> {
    Some(match format {
        0x0a => MTLPixelFormat::Depth32Float,
        0x13 => MTLPixelFormat::Depth16Unorm,
        0x14 | 0x15 | 0x16 | 0x18 | 0x19 | 0x1d | 0x1e | 0x1f => {
            MTLPixelFormat::Depth32Float_Stencil8
        }
        0x17 => MTLPixelFormat::Stencil8,
        _ => return None,
    })
}

/// Whether the Metal format `format` has a stencil part.
pub fn has_stencil(format: MTLPixelFormat) -> bool {
    matches!(
        format,
        MTLPixelFormat::Depth32Float_Stencil8 | MTLPixelFormat::Stencil8
    )
}

/// Whether the Metal format `format` has a depth part.
pub fn has_depth(format: MTLPixelFormat) -> bool {
    matches!(
        format,
        MTLPixelFormat::Depth32Float
            | MTLPixelFormat::Depth16Unorm
            | MTLPixelFormat::Depth32Float_Stencil8
    )
}

/// A color or depth target of the 3D engine: its GPU address, its size in
/// pixels and its format (SET_COLOR_TARGET_A to FORMAT, or SET_ZT_A to
/// SET_ZT_SIZE_B, clc797.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetDesc {
    pub address: u64,
    pub width: u32,
    pub height: u32,
    /// A SET_COLOR_TARGET_FORMAT value, or a SET_ZT_FORMAT value if
    /// `depth`.
    pub format: u32,
    pub depth: bool,
}

impl TargetDesc {
    /// The Metal pixel format of the target.
    pub fn pixel_format(&self) -> Result<MTLPixelFormat, RenderError> {
        let (format, what) = if self.depth {
            (depth_format(self.format), "depth")
        } else {
            (color_format(self.format), "color")
        };
        format.ok_or_else(|| {
            error(format!(
                "the {what} target format {:#x} at {:#x}",
                self.format, self.address
            ))
        })
    }
}

struct Target {
    desc: TargetDesc,
    texture: Texture,
}

/// A copy of a texture into an RGBA8 texture, for reads: a triangle strip
/// over the target that samples the source.
const COPY_SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Vertex {
    float4 position [[position]];
    float2 uv;
};

vertex Vertex copy_vertex(uint id [[vertex_id]]) {
    float2 uv = float2(id & 1, id >> 1);
    return Vertex { float4(uv * float2(2, -2) + float2(-1, 1), 0, 1), uv };
}

fragment float4 copy_fragment(Vertex in [[stage_in]], texture2d<float> source [[texture(0)]]) {
    constexpr sampler nearest(filter::nearest);
    return source.sample(nearest, in.uv);
}

// A triangle over the whole target in one color, for clears of some
// channels.
vertex float4 clear_vertex(uint id [[vertex_id]]) {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * 2 - 1, 0, 1);
}

fragment float4 clear_fragment(constant float4& color [[buffer(0)]]) {
    return color;
}
"#;

pub struct MetalGpu {
    pub(crate) device: Retained<ProtocolObject<dyn MTLDevice>>,
    pub(crate) queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    copy: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    /// The pipelines of clears of some channels, by pixel format and
    /// channel mask.
    masked_clears: HashMap<(usize, u32), Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    targets: HashMap<u64, Target>,
    pub(crate) draw_caches: crate::metal_draw::DrawCaches,
    batch: Batch,
    /// The batches on the GPU, with the buffers that they read, until they
    /// complete.
    in_flight: Vec<(CommandBuffer, Vec<Buffer>)>,
    /// Upload arenas that no batch uses.
    free_arenas: Vec<Buffer>,
    /// The passed samples of each sample counter since its reset, without
    /// those of `pending_samples`.
    samples: HashMap<u64, u64>,
    /// The visibility result slots of draws whose samples are not in
    /// `samples` yet: the buffer, the slot and the counter.
    pending_samples: Vec<(Buffer, usize, u64, CommandBuffer)>,
}

// SAFETY: Metal devices, command queues, pipeline states and textures can
// be used from any thread (Apple: Metal Programming Guide, "Thread Safety";
// command buffers and encoders, which are not, never leave a call). The
// mutex of `metal_gpu` lets one thread at a time use the renderer.
unsafe impl Send for MetalGpu {}

fn error(what: impl Into<String>) -> RenderError {
    RenderError::new(what)
}

impl MetalGpu {
    pub fn new() -> Result<MetalGpu, RenderError> {
        let device = MTLCreateSystemDefaultDevice().ok_or_else(|| error("no Metal device"))?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| error("no command queue"))?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(COPY_SHADERS), None)
            .map_err(|e| error(format!("the copy shaders: {}", e.localizedDescription())))?;
        let function = |name: &str| {
            library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| error(format!("no shader {name}")))
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (function("copy_vertex")?, function("copy_fragment")?);
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        // SAFETY: index 0 is within the 8 color attachments of a pipeline.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        let copy = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|e| error(format!("the copy pipeline: {}", e.localizedDescription())))?;
        Ok(MetalGpu {
            device,
            queue,
            copy,
            library,
            masked_clears: HashMap::new(),
            targets: HashMap::new(),
            draw_caches: Default::default(),
            batch: Batch::default(),
            in_flight: Vec::new(),
            free_arenas: Vec::new(),
            samples: HashMap::new(),
            pending_samples: Vec::new(),
        })
    }

    fn new_texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
        storage: MTLStorageMode,
    ) -> Result<Texture, RenderError> {
        // SAFETY: a 2D texture descriptor of a valid size and format.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                width as usize,
                height as usize,
                /* mipmapped= */ false,
            )
        };
        // PixelFormatView: the draws read textures through views with the
        // swizzle and the type of the texture header.
        descriptor.setUsage(
            MTLTextureUsage::ShaderRead
                | MTLTextureUsage::RenderTarget
                | MTLTextureUsage::PixelFormatView,
        );
        descriptor.setStorageMode(storage);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| error(format!("no {width} by {height} texture")))
    }

    /// The texture of the color target at `address`, if one is there.
    pub(crate) fn target_at(&self, address: u64) -> Option<Texture> {
        self.targets
            .get(&address)
            .map(|target| target.texture.clone())
    }

    /// A texture of `kind` of `width` by `height` in `format`, from the
    /// rows of each of `slices` (`row_bytes` apart): the layers of a 2D,
    /// array or cube texture, or the depth slices of a 3D texture.
    pub(crate) fn upload(
        &self,
        format: MTLPixelFormat,
        kind: MTLTextureType,
        width: u32,
        height: u32,
        slices: &[Vec<u8>],
        row_bytes: usize,
    ) -> Result<Texture, RenderError> {
        let texture = if kind == MTLTextureType::Type2D {
            self.new_texture(format, width, height, MTLStorageMode::Shared)?
        } else {
            // SAFETY: as in `new_texture`.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format,
                    width as usize,
                    height as usize,
                    /* mipmapped= */ false,
                )
            };
            descriptor.setTextureType(kind);
            // SAFETY: counts from the texture header (at most 2^14).
            unsafe {
                match kind {
                    MTLTextureType::Type3D => descriptor.setDepth(slices.len()),
                    MTLTextureType::TypeCube => {}
                    MTLTextureType::TypeCubeArray => descriptor.setArrayLength(slices.len() / 6),
                    _ => descriptor.setArrayLength(slices.len()),
                }
            }
            descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView);
            descriptor.setStorageMode(MTLStorageMode::Shared);
            self.device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    error(format!(
                        "no {width} by {height} texture of {} slices",
                        slices.len()
                    ))
                })?
        };
        for (slice, bytes) in slices.iter().enumerate() {
            let (z, slice) = if kind == MTLTextureType::Type3D {
                (slice, 0)
            } else {
                (0, slice)
            };
            let region = objc2_metal::MTLRegion {
                origin: objc2_metal::MTLOrigin { x: 0, y: 0, z },
                size: objc2_metal::MTLSize {
                    width: width as usize,
                    height: height as usize,
                    depth: 1,
                },
            };
            // SAFETY: `bytes` holds the rows of the whole region,
            // `row_bytes` apart, and `slice` and `z` are in the texture.
            unsafe {
                texture.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                    region,
                    0,
                    slice,
                    std::ptr::NonNull::from(bytes.as_slice()).cast(),
                    row_bytes,
                    bytes.len(),
                );
            }
        }
        Ok(texture)
    }

    /// The texture of the color target `desc`: the texture at its address,
    /// or a new one if the address has none, or one of another size or
    /// format.
    pub(crate) fn target(&mut self, desc: TargetDesc) -> Result<Texture, RenderError> {
        if let Some(target) = self.targets.get(&desc.address)
            && target.desc == desc
        {
            return Ok(target.texture.clone());
        }
        let format = desc.pixel_format()?;
        let texture = self.new_texture(format, desc.width, desc.height, MTLStorageMode::Private)?;
        self.targets.insert(
            desc.address,
            Target {
                desc,
                texture: texture.clone(),
            },
        );
        Ok(texture)
    }

    /// The command buffer of the batch.
    fn command_buffer(&mut self) -> Result<CommandBuffer, RenderError> {
        if let Some(buffer) = &self.batch.buffer {
            return Ok(buffer.clone());
        }
        let buffer = self
            .queue
            .commandBuffer()
            .ok_or_else(|| error("no command buffer"))?;
        self.batch.buffer = Some(buffer.clone());
        Ok(buffer)
    }

    /// Ends the render pass of the batch, if one is open.
    pub(crate) fn end_pass(&mut self) {
        if let Some(pass) = self.batch.pass.take() {
            pass.encoder.endEncoding();
        }
    }

    /// The render encoder of a pass with the color targets `targets` and
    /// the depth target `depth`: the open pass if it has these targets, or
    /// a new one that loads and stores them. If `counter` is given, the
    /// next draw counts its passed samples for that sample counter.
    pub(crate) fn render_pass(
        &mut self,
        targets: &[TargetDesc],
        depth: Option<TargetDesc>,
        counter: Option<u64>,
    ) -> Result<Encoder, RenderError> {
        let reuse = self.batch.pass.as_ref().is_some_and(|pass| {
            pass.targets == targets
                && pass.depth == depth
                && (counter.is_none()
                    || pass
                        .visibility
                        .as_ref()
                        .is_some_and(|(_, next)| *next < VISIBILITY_SLOTS))
        });
        if !reuse {
            self.open_pass(targets, depth, counter.is_some())?;
        }
        let pass = self.batch.pass.as_mut().expect("a pass is open");
        if let Some(counter) = counter {
            let (buffer, next) = pass.visibility.as_mut().expect("the pass counts");
            pass.encoder
                .setVisibilityResultMode_offset(MTLVisibilityResultMode::Counting, *next * 8);
            let commands = self
                .batch
                .buffer
                .clone()
                .expect("an open pass has commands");
            self.pending_samples
                .push((buffer.clone(), *next, counter, commands));
            *next += 1;
        } else if pass.visibility.is_some() {
            pass.encoder
                .setVisibilityResultMode_offset(MTLVisibilityResultMode::Disabled, 0);
        }
        Ok(pass.encoder.clone())
    }

    /// Opens a pass with the color targets `targets` and the depth target
    /// `depth`, which load and store, and with a visibility result buffer
    /// if `counts`.
    fn open_pass(
        &mut self,
        targets: &[TargetDesc],
        depth: Option<TargetDesc>,
        counts: bool,
    ) -> Result<(), RenderError> {
        self.end_pass();
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        for (index, &desc) in targets.iter().enumerate() {
            let texture = self.target(desc)?;
            // SAFETY: Metal has 8 color attachments; SET_CT_SELECT has 8.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(index) };
            attachment.setTexture(Some(&texture));
            attachment.setLoadAction(MTLLoadAction::Load);
            attachment.setStoreAction(MTLStoreAction::Store);
        }
        if let Some(desc) = depth {
            let texture = self.target(desc)?;
            let format = desc.pixel_format()?;
            if has_depth(format) {
                let attachment = pass.depthAttachment();
                attachment.setTexture(Some(&texture));
                attachment.setLoadAction(MTLLoadAction::Load);
                attachment.setStoreAction(MTLStoreAction::Store);
            }
            if has_stencil(format) {
                let attachment = pass.stencilAttachment();
                attachment.setTexture(Some(&texture));
                attachment.setLoadAction(MTLLoadAction::Load);
                attachment.setStoreAction(MTLStoreAction::Store);
            }
        }
        let visibility = if counts {
            let buffer = self
                .device
                .newBufferWithLength_options(
                    VISIBILITY_SLOTS * 8,
                    MTLResourceOptions::StorageModeShared,
                )
                .ok_or_else(|| error("no visibility result buffer"))?;
            pass.setVisibilityResultBuffer(Some(&buffer));
            Some((buffer, 0))
        } else {
            None
        };
        let encoder = self
            .command_buffer()?
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| error("no render command encoder"))?;
        self.batch.pass = Some(Pass {
            targets: targets.to_vec(),
            depth,
            encoder,
            visibility,
        });
        Ok(())
    }

    /// The samples that passed the tests in the draws of sample counter
    /// `counter` since its reset (the ZPASS_PIXEL_CNT reports of clc797.h).
    /// The draws of commands that the GPU has not completed are not in it
    /// yet.
    pub fn samples(&mut self, counter: u64) -> u64 {
        // The draws whose commands the GPU has not completed count in a
        // later report: the report does not wait for the GPU, as the
        // asynchronous queries of Eden do not.
        let mut total = self.samples.get(&counter).copied().unwrap_or(0);
        self.pending_samples
            .retain(|(buffer, slot, owner, commands)| {
                if *owner != counter || commands.status() != MTLCommandBufferStatus::Completed {
                    return true;
                }
                // SAFETY: the GPU has completed the pass of the shared buffer,
                // which has VISIBILITY_SLOTS u64s.
                let value = unsafe { *buffer.contents().cast::<u64>().as_ptr().add(*slot) };
                total += value;
                false
            });
        self.samples.insert(counter, total);
        total
    }

    /// Sets sample counter `counter` to 0 (CLEAR_REPORT_VALUE with TYPE
    /// ZPASS_PIXEL_CNT): the draws before it no longer count.
    pub fn reset_samples(&mut self, counter: u64) {
        self.pending_samples
            .retain(|(_, _, owner, _)| *owner != counter);
        self.samples.insert(counter, 0);
    }

    /// Ends a draw of the batch: keeps `buffers` until the GPU has run
    /// the batch, and sends the batch after `FLUSH_DRAWS` draws.
    pub(crate) fn end_draw(&mut self, buffers: Vec<Buffer>) {
        self.batch.keep.extend(buffers);
        self.batch.draws += 1;
        if self.batch.draws >= FLUSH_DRAWS {
            self.flush();
        }
    }

    /// Sends the batch to the GPU.
    pub fn flush(&mut self) {
        self.end_pass();
        self.batch.memory.clear();
        if let Some((arena, _)) = self.batch.arena.take() {
            self.batch.keep.push(arena);
        }
        if let Some(buffer) = self.batch.buffer.take() {
            buffer.commit();
            self.in_flight
                .push((buffer, std::mem::take(&mut self.batch.keep)));
        } else {
            let kept = std::mem::take(&mut self.batch.keep);
            self.recycle(kept);
        }
        self.batch.draws = 0;
        let (done, running): (Vec<_>, Vec<_>) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|(buffer, _)| {
                matches!(
                    buffer.status(),
                    MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
                )
            });
        self.in_flight = running;
        for (_, kept) in done {
            self.recycle(kept);
        }
    }

    /// Keeps the upload arenas of `kept`, which no command reads any more.
    fn recycle(&mut self, kept: Vec<Buffer>) {
        for buffer in kept {
            if buffer.length() == ARENA_BYTES && self.free_arenas.len() < 4 {
                self.free_arenas.push(buffer);
            }
        }
    }

    /// A part of the batch's upload arena with a copy of `bytes`.
    pub(crate) fn upload_bytes(&mut self, bytes: &[u8]) -> Result<Slice, RenderError> {
        let size = bytes.len().max(16);
        let fits = |(buffer, used): &(Buffer, usize)| {
            used.next_multiple_of(ARENA_ALIGN) + size <= buffer.length()
        };
        if !self.batch.arena.as_ref().is_some_and(fits) {
            if let Some((full, _)) = self.batch.arena.take() {
                self.batch.keep.push(full);
            }
            let arena = if size <= ARENA_BYTES
                && let Some(free) = self.free_arenas.pop()
            {
                free
            } else {
                self.device
                    .newBufferWithLength_options(
                        size.max(ARENA_BYTES),
                        MTLResourceOptions::StorageModeShared,
                    )
                    .ok_or_else(|| error(format!("no upload arena of {size} bytes")))?
            };
            self.batch.arena = Some((arena, 0));
        }
        let (buffer, used) = self.batch.arena.as_mut().expect("an arena");
        let offset = used.next_multiple_of(ARENA_ALIGN);
        // SAFETY: the shared arena has `size` bytes from `offset`, and no
        // command of a batch that is not done reads this part yet.
        unsafe {
            let at = buffer.contents().as_ptr().cast::<u8>().add(offset);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
            std::ptr::write_bytes(at.add(bytes.len()), 0, size - bytes.len());
        }
        *used = offset + size;
        Ok(Slice {
            buffer: buffer.clone(),
            offset,
        })
    }

    /// The copy of guest memory at `address` of `size` bytes and `kind`
    /// that a draw of the batch made, if one did.
    pub(crate) fn guest_copy(&self, address: u64, size: u64, kind: u64) -> Option<Slice> {
        self.batch.memory.get(&(address, size, kind)).cloned()
    }

    /// Keeps `buffer`, a copy of guest memory, for the other draws of the
    /// batch: the frame reads the same memory again (vertex streams,
    /// global memory). The copy engine's writes forget it (`forget_memory`).
    pub(crate) fn keep_guest_copy(&mut self, address: u64, size: u64, kind: u64, buffer: Slice) {
        self.batch.memory.insert((address, size, kind), buffer);
    }

    /// Forgets all copies of guest memory of the batch.
    pub fn forget_copies(&mut self) {
        self.batch.memory.clear();
    }

    /// Forgets the copies of guest memory of the batch that overlap
    /// `written`.
    pub(crate) fn forget_memory(&mut self, written: &std::ops::Range<u64>) {
        self.batch.memory.retain(|&(address, size, _), _| {
            address + size <= written.start || written.end <= address
        });
    }

    /// Runs a pass that only loads or clears the attachments of `pass`, in
    /// the batch.
    fn run_clear_pass(&mut self, pass: &MTLRenderPassDescriptor) -> Result<(), RenderError> {
        self.end_pass();
        let encoder = self
            .command_buffer()?
            .renderCommandEncoderWithDescriptor(pass)
            .ok_or_else(|| error("no render command encoder"))?;
        encoder.endEncoding();
        Ok(())
    }

    /// Clears the color target `desc` to `color`, the four u32s of
    /// SET_COLOR_CLEAR_VALUE, which hold floats for the float and
    /// normalized formats that Smac has.
    pub fn clear(&mut self, desc: TargetDesc, color: [u32; 4]) -> Result<(), RenderError> {
        let texture = self.target(desc)?;
        let [red, green, blue, alpha] = clear_values(desc.format, color);
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: index 0 is within the 8 color attachments of a pass.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&texture));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor {
            red,
            green,
            blue,
            alpha,
        });
        attachment.setStoreAction(MTLStoreAction::Store);
        self.run_clear_pass(&pass)
    }

    /// Clears the channels of `mask` (CLEAR_SURFACE R_ENABLE to A_ENABLE in
    /// bits 0 to 3) of the color target `desc` to `color`, as `clear`
    /// does, with a draw whose write mask keeps the other channels.
    pub fn clear_masked(
        &mut self,
        desc: TargetDesc,
        color: [u32; 4],
        mask: u32,
    ) -> Result<(), RenderError> {
        let texture = self.target(desc)?;
        let format = desc.pixel_format()?;
        let pipeline = match self.masked_clears.get(&(format.0, mask)) {
            Some(pipeline) => pipeline.clone(),
            None => {
                let function = |name: &str| {
                    self.library
                        .newFunctionWithName(&NSString::from_str(name))
                        .ok_or_else(|| error(format!("no shader {name}")))
                };
                let descriptor = MTLRenderPipelineDescriptor::new();
                let (vertex, fragment) = (function("clear_vertex")?, function("clear_fragment")?);
                descriptor.setVertexFunction(Some(&vertex));
                descriptor.setFragmentFunction(Some(&fragment));
                // SAFETY: index 0 is within the 8 color attachments.
                let attachment =
                    unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
                attachment.setPixelFormat(format);
                let mut write = MTLColorWriteMask::None;
                for (bit, channel) in [
                    MTLColorWriteMask::Red,
                    MTLColorWriteMask::Green,
                    MTLColorWriteMask::Blue,
                    MTLColorWriteMask::Alpha,
                ]
                .into_iter()
                .enumerate()
                {
                    if mask >> bit & 1 == 1 {
                        write |= channel;
                    }
                }
                attachment.setWriteMask(write);
                let pipeline = self
                    .device
                    .newRenderPipelineStateWithDescriptor_error(&descriptor)
                    .map_err(|e| {
                        error(format!("the clear pipeline: {}", e.localizedDescription()))
                    })?;
                self.masked_clears
                    .insert((format.0, mask), pipeline.clone());
                pipeline
            }
        };
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: index 0 is within the 8 color attachments of a pass.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&texture));
        attachment.setLoadAction(MTLLoadAction::Load);
        attachment.setStoreAction(MTLStoreAction::Store);
        self.end_pass();
        let encoder = self
            .command_buffer()?
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| error("no render command encoder"))?;
        encoder.setRenderPipelineState(&pipeline);
        let color = color.map(f32::from_bits);
        // SAFETY: 16 bytes, the float4 of `clear_fragment`.
        unsafe {
            encoder.setFragmentBytes_length_atIndex(
                std::ptr::NonNull::from(&color).cast(),
                std::mem::size_of_val(&color),
                0,
            );
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        encoder.endEncoding();
        Ok(())
    }

    /// Clears the depth target `desc` to `depth` and its stencil to
    /// `stencil`, each if it is given (CLEAR_SURFACE Z_ENABLE and
    /// STENCIL_ENABLE, with SET_Z_CLEAR_VALUE and SET_STENCIL_CLEAR_VALUE).
    pub fn clear_depth(
        &mut self,
        desc: TargetDesc,
        depth: Option<f32>,
        stencil: Option<u32>,
    ) -> Result<(), RenderError> {
        let texture = self.target(desc)?;
        let format = desc.pixel_format()?;
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        if has_depth(format) {
            let attachment = pass.depthAttachment();
            attachment.setTexture(Some(&texture));
            attachment.setLoadAction(if depth.is_some() {
                MTLLoadAction::Clear
            } else {
                MTLLoadAction::Load
            });
            attachment.setClearDepth(f64::from(depth.unwrap_or(0.0)));
            attachment.setStoreAction(MTLStoreAction::Store);
        }
        if has_stencil(format) {
            let attachment = pass.stencilAttachment();
            attachment.setTexture(Some(&texture));
            attachment.setLoadAction(if stencil.is_some() {
                MTLLoadAction::Clear
            } else {
                MTLLoadAction::Load
            });
            attachment.setClearStencil(stencil.unwrap_or(0));
            attachment.setStoreAction(MTLStoreAction::Store);
        }
        self.run_clear_pass(&pass)
    }

    /// The pixels of the color target at `address` as RGBA8 rows, with its
    /// size, if a target is there. It waits for the commands before it.
    pub fn read_rgba(&mut self, address: u64) -> Result<Option<(u32, u32, Vec<u8>)>, RenderError> {
        let Some(target) = self.targets.get(&address) else {
            return Ok(None);
        };
        if target.desc.depth {
            return Err(error(format!("a read of the depth target at {address:#x}")));
        }
        let target_texture = target.texture.clone();
        let target_desc = target.desc;
        self.flush();
        let (width, height) = (target_desc.width, target_desc.height);
        let source = target_texture;
        let copy = self.new_texture(
            MTLPixelFormat::RGBA8Unorm,
            width,
            height,
            MTLStorageMode::Shared,
        )?;
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: index 0 is within the 8 color attachments of a pass.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&copy));
        attachment.setLoadAction(MTLLoadAction::DontCare);
        attachment.setStoreAction(MTLStoreAction::Store);
        let buffer = self
            .queue
            .commandBuffer()
            .ok_or_else(|| error("no command buffer"))?;
        let encoder = buffer
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| error("no render command encoder"))?;
        encoder.setRenderPipelineState(&self.copy);
        // SAFETY: fragment texture 0 is the source, which the copy shader
        // samples; the strip has the 4 vertices of the vertex shader.
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(&source), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
        }
        encoder.endEncoding();
        buffer.commit();
        buffer.waitUntilCompleted();
        Ok(Some((width, height, read_texture(&copy, width, height))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a Metal device: without one, the test says so and passes.
    /// A clear takes SET_COLOR_CLEAR_VALUE as floats, or as signed or
    /// unsigned integers for the integer formats.
    #[test]
    fn clear_values_follow_the_format() {
        assert_eq!(integer_signed(0xd9), Some(false));
        assert_eq!(integer_signed(0xd8), Some(true));
        assert_eq!(integer_signed(0xd5), None);
        let color = [1, u32::MAX, 0.5_f32.to_bits(), 200];
        assert_eq!(
            clear_values(0xd9, color),
            [1.0, 4_294_967_295.0, f64::from(0.5_f32.to_bits()), 200.0]
        );
        assert_eq!(clear_values(0xd8, color)[1], -1.0);
        assert_eq!(clear_values(0xd5, color)[2], 0.5);
    }

    /// An integer target is an integer Metal texture, and clears.
    #[test]
    fn an_integer_target_clears() {
        let mut gpu = match MetalGpu::new() {
            Ok(gpu) => gpu,
            Err(error) if error.to_string().contains("no Metal device") => {
                eprintln!("skipped: this machine has no Metal device");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        let desc = TargetDesc {
            address: 0x1_0000_0000,
            width: 4,
            height: 2,
            format: 0xd9,
            depth: false,
        };
        gpu.clear(desc, [1, 2, 3, 200]).unwrap();
        gpu.flush();
        let texture = gpu.targets[&desc.address].texture.clone();
        assert_eq!(texture.pixelFormat(), MTLPixelFormat::RGBA8Uint);
    }

    /// The parts of the upload arena start at 256-byte boundaries, one
    /// after the other in one buffer, and hold their bytes; a part larger
    /// than an arena gets a buffer of its own.
    #[test]
    fn uploads_go_to_aligned_parts_of_an_arena() {
        let mut gpu = match MetalGpu::new() {
            Ok(gpu) => gpu,
            Err(error) if error.to_string().contains("no Metal device") => {
                eprintln!("skipped: this machine has no Metal device");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        let first = gpu.upload_bytes(&[1; 100]).unwrap();
        let second = gpu.upload_bytes(&[2; 8]).unwrap();
        assert_eq!((first.offset, second.offset), (0, 256));
        assert_eq!(first.buffer.gpuAddress(), second.buffer.gpuAddress());
        let bytes = |slice: &Slice, len: usize| {
            // SAFETY: the shared arena has `len` bytes from the offset of
            // the part, and no command reads or writes it.
            unsafe {
                std::slice::from_raw_parts(
                    slice
                        .buffer
                        .contents()
                        .as_ptr()
                        .cast::<u8>()
                        .add(slice.offset),
                    len,
                )
            }
            .to_vec()
        };
        assert_eq!(bytes(&first, 100), [1; 100]);
        assert_eq!(bytes(&second, 8), [2; 8]);
        let large = gpu.upload_bytes(&vec![3; ARENA_BYTES + 1]).unwrap();
        assert_eq!(large.offset, 0);
        assert!(large.buffer.length() > ARENA_BYTES);
    }

    #[test]
    fn a_cleared_target_reads_back_its_color() {
        let mut gpu = match MetalGpu::new() {
            Ok(gpu) => gpu,
            Err(error) if error.to_string().contains("no Metal device") => {
                eprintln!("skipped: this machine has no Metal device");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        let desc = TargetDesc {
            address: 0x1_0000_0000,
            width: 8,
            height: 4,
            format: 0xd5,
            depth: false,
        };
        let color = [1.0f32, 0.5, 0.0, 1.0].map(f32::to_bits);
        gpu.clear(desc, color).unwrap();
        let (width, height, pixels) = gpu.read_rgba(desc.address).unwrap().unwrap();
        assert_eq!((width, height), (8, 4));
        for pixel in pixels.chunks(4) {
            assert_eq!(pixel[0], 0xff);
            assert!(pixel[1].abs_diff(0x80) <= 1, "{pixel:?}");
            assert_eq!(pixel[2..], [0, 0xff]);
        }
        assert!(gpu.read_rgba(0x2_0000_0000).unwrap().is_none());
        // A clear of green and alpha keeps red and blue.
        let color = [0.0f32, 1.0, 1.0, 0.0].map(f32::to_bits);
        gpu.clear_masked(desc, color, /* mask= */ 0b1010).unwrap();
        let (_, _, pixels) = gpu.read_rgba(desc.address).unwrap().unwrap();
        for pixel in pixels.chunks(4) {
            assert_eq!(pixel, [0xff, 0xff, 0, 0]);
        }
    }
}
