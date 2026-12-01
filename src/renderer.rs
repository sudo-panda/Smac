// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Metal renderer of the window. It keeps the last frame in a texture,
//! and draws it into a target texture, such as the drawable of a
//! CAMetalLayer: scaled to fit with its aspect ratio, with linear
//! filtering, and black around it.

use std::fmt;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;

use crate::egui_painter::{EguiFrame, EguiPainter};
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

/// The pixel format of the targets: BGRA 8888, a format that a
/// CAMetalLayer supports (Apple: CAMetalLayer pixelFormat).
pub const TARGET_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;

/// The shaders: a triangle strip over the frame, scaled in clip space, and
/// a fragment shader that samples the frame.
const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Vertex {
    float4 position [[position]];
    float2 uv;
};

// Vertex `id` of the strip: (0, 0), (1, 0), (0, 1), (1, 1) in texture
// coordinates, with y down; clip space has y up.
vertex Vertex vertex_main(uint id [[vertex_id]], constant float2 &scale [[buffer(0)]]) {
    float2 uv = float2(id & 1, id >> 1);
    Vertex out;
    out.position = float4((uv * 2.0 - 1.0) * float2(1.0, -1.0) * scale, 0.0, 1.0);
    out.uv = uv;
    return out;
}

fragment float4 fragment_main(Vertex in [[stage_in]], texture2d<float> frame [[texture(0)]]) {
    constexpr sampler linear_sampler(filter::linear, address::clamp_to_edge);
    return frame.sample(linear_sampler, in.uv);
}
"#;

/// An error of Metal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError(String);

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Metal: {}", self.0)
    }
}

impl std::error::Error for RenderError {}

impl RenderError {
    pub fn new(what: impl Into<String>) -> RenderError {
        RenderError(what.into())
    }
}

fn error(what: impl Into<String>) -> RenderError {
    RenderError(what.into())
}

/// The scale in clip space that fits a `frame` of (width, height) into a
/// `target` with the aspect ratio of the frame: 1 on the axis that fills
/// the target, less on the other.
pub fn fit(frame: (u32, u32), target: (u32, u32)) -> [f32; 2] {
    let frame = f64::from(frame.0) / f64::from(frame.1);
    let target = f64::from(target.0) / f64::from(target.1);
    if target > frame {
        [(frame / target) as f32, 1.0]
    } else {
        [1.0, (target / frame) as f32]
    }
}

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type CommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;

/// The renderer.
pub struct Renderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// The last frame, as an RGBA 8888 texture.
    frame: Option<Texture>,
    /// The last command buffer that reads the frame texture.
    reading: Option<CommandBuffer>,
}

/// Attachment 0 of the color attachments of a render pass.
fn color_attachment_of_pass(
    pass: &MTLRenderPassDescriptor,
) -> Retained<objc2_metal::MTLRenderPassColorAttachmentDescriptor> {
    // SAFETY: Metal has at least 8 color attachments (Apple: Metal feature
    // set tables, maximum color render targets), so index 0 exists.
    unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) }
}

/// Attachment 0 of the color attachments of a pipeline.
fn color_attachment_of_pipeline(
    pipeline: &MTLRenderPipelineDescriptor,
) -> Retained<objc2_metal::MTLRenderPipelineColorAttachmentDescriptor> {
    // SAFETY: as for a render pass, index 0 exists.
    unsafe { pipeline.colorAttachments().objectAtIndexedSubscript(0) }
}

/// A descriptor of a 2D texture of `width` by `height` in `format`.
fn texture_descriptor(
    format: MTLPixelFormat,
    width: u32,
    height: u32,
) -> Retained<MTLTextureDescriptor> {
    // SAFETY: the width and height are in pixels, and a texture without
    // mipmaps needs no other value.
    unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format,
            width as usize,
            height as usize,
            /* mipmapped= */ false,
        )
    }
}

/// The region of a whole `width` by `height` texture.
fn whole(width: u32, height: u32) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    }
}

/// Copies the RGBA rows `pixels` into the whole of `texture`, a `width`
/// by `height` RGBA 8888 texture in shared memory that no command reads.
fn write_texture(texture: &ProtocolObject<dyn MTLTexture>, width: u32, height: u32, pixels: &[u8]) {
    assert_eq!(pixels.len(), width as usize * height as usize * 4);
    let bytes = NonNull::from(pixels).cast();
    // SAFETY: `pixels` has the 4 bytes of each pixel of the region, in rows
    // of `width * 4` bytes; Metal only reads it during the call.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            whole(width, height),
            0,
            bytes,
            width as usize * 4,
        );
    }
}

/// The bytes of the whole of `texture`, a `width` by `height` texture of 4
/// bytes for each pixel in shared memory, which no command writes.
pub fn read_texture(texture: &ProtocolObject<dyn MTLTexture>, width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0_u8; width as usize * height as usize * 4];
    let pointer = NonNull::from(bytes.as_mut_slice()).cast();
    // SAFETY: `bytes` has room for 4 bytes for each pixel of the region,
    // in rows of `width * 4` bytes.
    unsafe {
        texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            pointer,
            width as usize * 4,
            whole(width, height),
            0,
        );
    }
    bytes
}

impl Renderer {
    /// A renderer on the default Metal device.
    pub fn new() -> Result<Renderer, RenderError> {
        let device = MTLCreateSystemDefaultDevice().ok_or_else(|| error("no Metal device"))?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| error("no command queue"))?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(|e| error(format!("the shaders: {}", e.localizedDescription())))?;
        let function = |name: &str| {
            library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| error(format!("no shader {name}")))
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        let (vertex, fragment) = (function("vertex_main")?, function("fragment_main")?);
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        color_attachment_of_pipeline(&descriptor).setPixelFormat(TARGET_FORMAT);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|e| error(format!("the pipeline: {}", e.localizedDescription())))?;
        Ok(Renderer {
            device,
            queue,
            pipeline,
            frame: None,
            reading: None,
        })
    }

    pub fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    /// A texture of `width` by `height` in `format`, in shared memory, that
    /// shaders read and render into.
    pub fn new_texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
    ) -> Result<Texture, RenderError> {
        let descriptor = texture_descriptor(format, width, height);
        descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| error(format!("no {width} by {height} texture")))
    }

    /// Removes the frame: the renderer draws black under the user
    /// interface. A command buffer that reads the frame keeps its texture.
    pub fn clear_frame(&mut self) {
        self.frame = None;
    }

    /// Makes `pixels`, RGBA rows of a `width` by `height` frame, the frame
    /// that the renderer draws. It waits until the last draw of the frame
    /// before ends.
    pub fn set_frame(&mut self, width: u32, height: u32, pixels: &[u8]) -> Result<(), RenderError> {
        if let Some(reading) = self.reading.take() {
            reading.waitUntilCompleted();
        }
        let size = |texture: &Texture| (texture.width() as u32, texture.height() as u32);
        let texture = match self.frame.take() {
            Some(texture) if size(&texture) == (width, height) => texture,
            _ => self.new_texture(MTLPixelFormat::RGBA8Unorm, width, height)?,
        };
        write_texture(&texture, width, height, pixels);
        self.frame = Some(texture);
        Ok(())
    }

    /// Encodes a draw of the frame into `target`, a texture in
    /// `TARGET_FORMAT`, and of the frame of egui `ui` over it with
    /// `painter`, and gives the command buffer, which the caller commits.
    /// Without a frame, the target is black under the user interface.
    pub fn draw(
        &mut self,
        target: &ProtocolObject<dyn MTLTexture>,
        ui: Option<(&mut EguiPainter, &EguiFrame<'_>)>,
    ) -> Result<CommandBuffer, RenderError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = color_attachment_of_pass(&pass);
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        });
        attachment.setStoreAction(MTLStoreAction::Store);
        let buffer = self
            .queue
            .commandBuffer()
            .ok_or_else(|| error("no command buffer"))?;
        let encoder = buffer
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| error("no render command encoder"))?;
        if let Some(frame) = &self.frame {
            let scale = fit(
                (frame.width() as u32, frame.height() as u32),
                (target.width() as u32, target.height() as u32),
            );
            encoder.setRenderPipelineState(&self.pipeline);
            // SAFETY: the vertex shader reads a float2 from buffer 0: the 8
            // bytes of `scale`, which Metal copies during the call. Fragment
            // texture 0 is the frame, which the shader samples as a
            // texture2d<float>. The strip has the 4 vertices of the shader.
            unsafe {
                encoder.setVertexBytes_length_atIndex(
                    NonNull::from(&scale).cast(),
                    size_of_val(&scale),
                    0,
                );
                encoder.setFragmentTexture_atIndex(Some(frame), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                );
            }
        }
        if let Some((painter, frame)) = ui {
            let size = (target.width() as u32, target.height() as u32);
            let painted = painter.paint(&self.device, &encoder, frame, size);
            if painted.is_err() {
                encoder.endEncoding();
            }
            painted?;
        }
        encoder.endEncoding();
        // Only a buffer that the caller gets can be committed, and waited
        // for.
        if self.frame.is_some() {
            self.reading = Some(buffer.clone());
        }
        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_fit_with_their_aspect_ratio() {
        assert_eq!(fit((1280, 720), (1280, 720)), [1.0, 1.0]);
        assert_eq!(fit((1280, 720), (2560, 1440)), [1.0, 1.0]);
        // A wider target: bars on the left and the right.
        assert_eq!(fit((1280, 720), (1920, 720)), [2.0 / 3.0, 1.0]);
        // A taller target: bars at the top and the bottom.
        assert_eq!(fit((1280, 720), (1280, 1440)), [1.0, 0.5]);
    }

    /// Needs a Metal device: without one, the tests say so and pass.
    mod needs_metal {
        use super::*;

        fn renderer() -> Option<Renderer> {
            match Renderer::new() {
                Ok(renderer) => Some(renderer),
                Err(error) if error.0 == "no Metal device" => {
                    eprintln!("skipped: this machine has no Metal device");
                    None
                }
                Err(error) => panic!("{error}"),
            }
        }

        /// RGBA pixels with a different value in each byte of a row.
        fn pixels(width: u32, height: u32) -> Vec<u8> {
            (0..width * height)
                .flat_map(|pixel| {
                    let (x, y) = (pixel % width, pixel / width);
                    [x as u8, y as u8, (x * 7 + y * 3) as u8, 0xff]
                })
                .collect()
        }

        /// A frame drawn into a target of its size has its pixels, in BGRA
        /// order.
        #[test]
        fn draws_a_frame_unchanged_at_its_size() {
            let Some(mut renderer) = renderer() else {
                return;
            };
            let (width, height) = (64, 36);
            let pixels = pixels(width, height);
            renderer.set_frame(width, height, &pixels).unwrap();
            let target = renderer.new_texture(TARGET_FORMAT, width, height).unwrap();
            let buffer = renderer.draw(&target, None).unwrap();
            buffer.commit();
            buffer.waitUntilCompleted();
            let drawn = read_texture(&target, width, height);
            let expected: Vec<u8> = pixels
                .chunks(4)
                .flat_map(|rgba| [rgba[2], rgba[1], rgba[0], rgba[3]])
                .collect();
            assert!(drawn == expected);
        }

        /// In a wider target, the frame is in the middle, with black bars.
        #[test]
        fn draws_black_bars_around_a_frame() {
            let Some(mut renderer) = renderer() else {
                return;
            };
            renderer.set_frame(4, 4, &[0xff; 4 * 4 * 4]).unwrap();
            let target = renderer.new_texture(TARGET_FORMAT, 16, 4).unwrap();
            let buffer = renderer.draw(&target, None).unwrap();
            buffer.commit();
            buffer.waitUntilCompleted();
            let drawn = read_texture(&target, 16, 4);
            for (x, pixel) in drawn[..16 * 4].chunks(4).enumerate() {
                let expected = match x {
                    6..10 => [0xff; 4],
                    _ => [0, 0, 0, 0xff],
                };
                assert_eq!(pixel, expected, "pixel {x}");
            }
        }
    }
}
