// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Draws the meshes of egui with Metal, as egui-wgpu draws them
//! (egui-wgpu src/egui.wgsl, fs_main_gamma_framebuffer, and renderer.rs):
//! into a target that is not sRGB, the color of each vertex times its
//! texture, both premultiplied sRGB values, blended with "one, one minus
//! source alpha" for the color and "one minus destination alpha, one" for
//! the alpha. Each mesh has the clip rectangle of its primitive.

use std::collections::HashMap;
use std::ptr::NonNull;

use egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Primitive, Vertex};
use egui::{TextureFilter, TextureId, TextureOptions, TextureWrapMode, TexturesDelta};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLDevice, MTLIndexType, MTLLibrary, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLSamplerAddressMode, MTLSamplerDescriptor,
    MTLSamplerMinMagFilter, MTLSamplerState, MTLScissorRect, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};

use crate::renderer::{RenderError, TARGET_FORMAT};

/// The shaders: each vertex in points, in the screen size in points; the
/// color times the texture.
const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

// epaint::Vertex: the position and the texture coordinates, then the
// premultiplied sRGBA color, 20 bytes.
struct EguiVertex {
    packed_float2 pos;
    packed_float2 uv;
    uchar4 color;
};

struct EguiOut {
    float4 position [[position]];
    float2 uv;
    float4 color;
};

vertex EguiOut egui_vertex(uint id [[vertex_id]], const device EguiVertex *vertices [[buffer(0)]],
                           constant float2 &screen [[buffer(1)]]) {
    EguiVertex v = vertices[id];
    EguiOut out;
    out.position = float4(2.0 * v.pos.x / screen.x - 1.0, 1.0 - 2.0 * v.pos.y / screen.y, 0.0, 1.0);
    out.uv = v.uv;
    out.color = float4(v.color) / 255.0;
    return out;
}

fragment float4 egui_fragment(EguiOut in [[stage_in]], texture2d<float> image [[texture(0)]],
                              sampler image_sampler [[sampler(0)]]) {
    return in.color * image.sample(image_sampler, in.uv);
}
"#;

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Sampler = Retained<ProtocolObject<dyn MTLSamplerState>>;

/// The meshes of a frame of egui, with the scale of its points.
pub struct EguiFrame<'a> {
    pub primitives: &'a [ClippedPrimitive],
    /// The pixels of one point.
    pub pixels_per_point: f32,
}

/// The painter: its pipeline, the textures of egui, and a sampler for each
/// set of texture options.
pub struct EguiPainter {
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    textures: HashMap<TextureId, (Texture, TextureOptions)>,
    samplers: HashMap<TextureOptions, Sampler>,
}

fn error(what: impl Into<String>) -> RenderError {
    RenderError::new(what)
}

/// A whole RGBA 8888 texture of `width` by `height` in shared memory, which
/// shaders read.
fn new_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    width: usize,
    height: usize,
) -> Result<Texture, RenderError> {
    // SAFETY: the width and height are in pixels, and a texture without
    // mipmaps needs no other value.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width,
            height,
            /* mipmapped= */ false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    descriptor.setStorageMode(MTLStorageMode::Shared);
    device
        .newTextureWithDescriptor(&descriptor)
        .ok_or_else(|| error(format!("no {width} by {height} texture for egui")))
}

/// Copies the RGBA pixels of `image` to `texture` at (`x`, `y`). The
/// region must be inside the texture, and no command may read it.
fn write_image(
    texture: &ProtocolObject<dyn MTLTexture>,
    x: usize,
    y: usize,
    image: &egui::ColorImage,
) {
    let [width, height] = image.resolution();
    let bytes: Vec<u8> = image
        .pixels()
        .iter()
        .flat_map(|pixel| pixel.to_array())
        .collect();
    let region = MTLRegion {
        origin: MTLOrigin { x, y, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    };
    // SAFETY: `bytes` has the 4 bytes of each pixel of the region, in rows
    // of `width * 4` bytes; Metal only reads it during the call.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            region,
            0,
            NonNull::from(bytes.as_slice()).cast(),
            width * 4,
        );
    }
}

fn filter(filter: TextureFilter) -> MTLSamplerMinMagFilter {
    match filter {
        TextureFilter::Nearest => MTLSamplerMinMagFilter::Nearest,
        TextureFilter::Linear => MTLSamplerMinMagFilter::Linear,
    }
}

fn address_mode(mode: TextureWrapMode) -> MTLSamplerAddressMode {
    match mode {
        TextureWrapMode::ClampToEdge => MTLSamplerAddressMode::ClampToEdge,
        TextureWrapMode::Repeat => MTLSamplerAddressMode::Repeat,
        TextureWrapMode::MirroredRepeat => MTLSamplerAddressMode::MirrorRepeat,
    }
}

/// The scissor rectangle of the clip rectangle `clip`, in points, in a
/// target of `size` pixels, or none if nothing of the target is inside.
fn scissor(
    clip: egui::Rect,
    pixels_per_point: f32,
    (width, height): (u32, u32),
) -> Option<MTLScissorRect> {
    let x0 = (clip.min.x * pixels_per_point)
        .round()
        .clamp(0.0, width as f32) as usize;
    let y0 = (clip.min.y * pixels_per_point)
        .round()
        .clamp(0.0, height as f32) as usize;
    let x1 = (clip.max.x * pixels_per_point)
        .round()
        .clamp(0.0, width as f32) as usize;
    let y1 = (clip.max.y * pixels_per_point)
        .round()
        .clamp(0.0, height as f32) as usize;
    (x1 > x0 && y1 > y0).then_some(MTLScissorRect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

impl EguiPainter {
    /// A painter for targets in `TARGET_FORMAT` on `device`.
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Result<EguiPainter, RenderError> {
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(|e| error(format!("the egui shaders: {}", e.localizedDescription())))?;
        let function = |name: &str| {
            library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| error(format!("no shader {name}")))
        };
        let (vertex, fragment) = (function("egui_vertex")?, function("egui_fragment")?);
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        // SAFETY: Metal has at least 8 color attachments (Apple: Metal
        // feature set tables, maximum color render targets), so index 0
        // exists.
        let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(TARGET_FORMAT);
        attachment.setBlendingEnabled(true);
        attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
        attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        attachment.setSourceAlphaBlendFactor(MTLBlendFactor::OneMinusDestinationAlpha);
        attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::One);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|e| error(format!("the egui pipeline: {}", e.localizedDescription())))?;
        Ok(EguiPainter {
            pipeline,
            textures: HashMap::new(),
            samplers: HashMap::new(),
        })
    }

    /// Sets the textures that egui sets in `delta`, before a draw, and
    /// takes them out of `delta`, as egui requires before it drops
    /// (TexturesDelta's Drop). The caller must make sure that no command
    /// reads them.
    pub fn set_textures(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        delta: &mut TexturesDelta,
    ) -> Result<(), RenderError> {
        let deltas: Vec<_> = delta.set.drain().collect();
        let deltas = deltas
            .iter()
            .flat_map(|(id, deltas)| deltas.iter().map(move |delta| (id, delta)));
        for (
            id,
            ImageDelta {
                image,
                options,
                pos,
            },
        ) in deltas
        {
            let ImageData::Color(image) = image;
            let [width, height] = image.resolution();
            match pos {
                None => {
                    let texture = new_texture(device, width, height)?;
                    write_image(&texture, 0, 0, image);
                    self.textures.insert(*id, (texture, *options));
                }
                Some([x, y]) => {
                    let (texture, texture_options) =
                        self.textures.get_mut(id).ok_or_else(|| {
                            error(format!(
                                "egui updates the texture {id:?}, which it never set"
                            ))
                        })?;
                    if x + width > texture.width() || y + height > texture.height() {
                        return Err(error(format!(
                            "egui updates {width} by {height} pixels at ({x}, {y}) of a {} by {} \
                             texture",
                            texture.width(),
                            texture.height()
                        )));
                    }
                    write_image(texture, *x, *y, image);
                    // A patch also sets the options, as in egui-wgpu
                    // (Renderer::update_texture).
                    *texture_options = *options;
                }
            }
        }
        Ok(())
    }

    /// Frees the textures that egui frees in `delta`, after a draw, and
    /// takes them out of `delta`.
    pub fn free_textures(&mut self, delta: &mut TexturesDelta) {
        for id in delta.free.drain() {
            self.textures.remove(&id);
        }
    }

    fn sampler(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        options: TextureOptions,
    ) -> Result<Sampler, RenderError> {
        if let Some(sampler) = self.samplers.get(&options) {
            return Ok(sampler.clone());
        }
        let descriptor = MTLSamplerDescriptor::new();
        descriptor.setMagFilter(filter(options.magnification));
        descriptor.setMinFilter(filter(options.minification));
        descriptor.setSAddressMode(address_mode(options.wrap_mode));
        descriptor.setTAddressMode(address_mode(options.wrap_mode));
        let sampler = device
            .newSamplerStateWithDescriptor(&descriptor)
            .ok_or_else(|| error("no sampler for egui"))?;
        self.samplers.insert(options, sampler.clone());
        Ok(sampler)
    }

    /// Encodes the draw of `frame` with `encoder`, into a target of `size`
    /// pixels. Meshes of textures that egui did not set are an error;
    /// callbacks of egui are not supported.
    pub fn paint(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        frame: &EguiFrame<'_>,
        size: (u32, u32),
    ) -> Result<(), RenderError> {
        let screen = [
            size.0 as f32 / frame.pixels_per_point,
            size.1 as f32 / frame.pixels_per_point,
        ];
        encoder.setRenderPipelineState(&self.pipeline);
        for primitive in frame.primitives {
            let mesh = match &primitive.primitive {
                Primitive::Mesh(mesh) => mesh,
                Primitive::Callback(_) => {
                    return Err(error("egui paint callbacks are not supported"));
                }
                Primitive::Clear(_) => {
                    return Err(error("egui clear primitives are not supported"));
                }
            };
            // The vertex shader reads the vertex of each index.
            if !mesh.is_valid() {
                return Err(error(format!(
                    "an egui mesh with an index past its {} vertices",
                    mesh.vertices.len()
                )));
            }
            if mesh.indices.is_empty() {
                continue;
            }
            let Some(scissor) = scissor(primitive.clip_rect, frame.pixels_per_point, size) else {
                continue;
            };
            let (texture, options) = self.textures.get(&mesh.texture_id).ok_or_else(|| {
                error(format!(
                    "an egui mesh with the texture {:?}, which egui did not set",
                    mesh.texture_id
                ))
            })?;
            let texture = texture.clone();
            let sampler = self.sampler(device, *options)?;
            let vertices = buffer(device, &mesh.vertices)?;
            let indices = buffer(device, &mesh.indices)?;
            encoder.setScissorRect(scissor);
            // SAFETY: buffer 0 has the vertices of the mesh, which the
            // shader reads as EguiVertex, the layout of epaint::Vertex
            // (repr(C): two Pos2 and a Color32); buffer 1 has the float2 of
            // `screen`, which Metal copies during the call. Every index of
            // the mesh names one of its vertices (Mesh::is_valid, checked
            // above), and the index buffer has `indices.len()` u32 values.
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(Some(&vertices), 0, 0);
                encoder.setVertexBytes_length_atIndex(
                    NonNull::from(&screen).cast(),
                    size_of_val(&screen),
                    1,
                );
                encoder.setFragmentTexture_atIndex(Some(&texture), 0);
                encoder.setFragmentSamplerState_atIndex(Some(&sampler), 0);
                encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                    MTLPrimitiveType::Triangle,
                    mesh.indices.len(),
                    MTLIndexType::UInt32,
                    &indices,
                    0,
                );
            }
        }
        Ok(())
    }
}

/// A buffer in shared memory with a copy of `values`.
fn buffer<T: Copy>(
    device: &ProtocolObject<dyn MTLDevice>,
    values: &[T],
) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, RenderError> {
    let length = size_of_val(values);
    // SAFETY: Metal copies the `length` bytes of `values` into the new
    // buffer during the call.
    unsafe {
        device.newBufferWithBytes_length_options(
            NonNull::from(values).cast(),
            length,
            MTLResourceOptions::StorageModeShared,
        )
    }
    .ok_or_else(|| error(format!("no buffer of {length} bytes for egui")))
}

/// The size of a `Vertex` in the shader.
const _: () = assert!(size_of::<Vertex>() == 20);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_rectangles_become_scissor_rectangles() {
        let rect =
            |x0, y0, x1, y1| egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
        let s = scissor(rect(1.0, 2.0, 3.0, 4.0), 2.0, (100, 100)).unwrap();
        assert_eq!((s.x, s.y, s.width, s.height), (2, 4, 4, 4));
        // Clamped to the target.
        let s = scissor(rect(-10.0, -10.0, 1000.0, 1000.0), 1.0, (64, 32)).unwrap();
        assert_eq!((s.x, s.y, s.width, s.height), (0, 0, 64, 32));
        assert!(scissor(rect(70.0, 0.0, 80.0, 10.0), 1.0, (64, 32)).is_none());
    }

    /// Needs a Metal device: without one, the tests say so and pass.
    mod needs_metal {
        use egui::epaint::{Color32, ColorImage, Mesh};
        use egui::{Rect, pos2};
        use objc2_metal::MTLCommandBuffer;

        use super::*;
        use crate::renderer::{Renderer, read_texture};

        fn renderer() -> Option<Renderer> {
            match Renderer::new() {
                Ok(renderer) => Some(renderer),
                Err(error) if error.to_string() == "Metal: no Metal device" => {
                    eprintln!("skipped: this machine has no Metal device");
                    None
                }
                Err(error) => panic!("{error}"),
            }
        }

        /// A mesh with an index past its vertices gives an error, so the
        /// shader reads no vertex past the buffer.
        #[test]
        fn meshes_with_bad_indices_are_errors() {
            let Some(renderer) = renderer() else {
                return;
            };
            let mut painter = EguiPainter::new(renderer.device()).unwrap();
            let mut mesh = egui::epaint::Mesh::default();
            mesh.vertices.push(Vertex::default());
            mesh.indices.extend([0, 0, 1]);
            let primitives = [ClippedPrimitive {
                clip_rect: egui::Rect::EVERYTHING,
                primitive: Primitive::Mesh(mesh),
            }];
            let frame = EguiFrame {
                primitives: &primitives,
                pixels_per_point: 1.0,
            };
            let target = renderer
                .new_texture(crate::renderer::TARGET_FORMAT, 4, 4)
                .unwrap();
            let mut renderer = renderer;
            let error = renderer
                .draw(&target, Some((&mut painter, &frame)))
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                "Metal: an egui mesh with an index past its 1 vertices"
            );
        }

        /// Draws `frame` with `delta` over black into a `size` target, and
        /// gives the BGRA pixels.
        fn draw(
            renderer: &mut Renderer,
            mut delta: TexturesDelta,
            frame: &EguiFrame<'_>,
            size: u32,
        ) -> Vec<u8> {
            let mut painter = EguiPainter::new(renderer.device()).unwrap();
            painter.set_textures(renderer.device(), &mut delta).unwrap();
            painter.free_textures(&mut delta);
            let target = renderer
                .new_texture(crate::renderer::TARGET_FORMAT, size, size)
                .unwrap();
            let buffer = renderer.draw(&target, Some((&mut painter, frame))).unwrap();
            buffer.commit();
            buffer.waitUntilCompleted();
            read_texture(&target, size, size)
        }

        fn pixel(pixels: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
            let at = ((y * size + x) * 4) as usize;
            pixels[at..at + 4].try_into().unwrap()
        }

        /// Meshes have their colors, blend with "one, one minus source
        /// alpha", and stay in their clip rectangles.
        #[test]
        fn meshes_blend_in_their_clip_rectangles() {
            let Some(mut renderer) = renderer() else {
                return;
            };
            let white = TextureId::User(1);
            let mut delta = TexturesDelta::default();
            let image = ImageDelta::full(
                ColorImage::filled([1, 1], Color32::WHITE),
                TextureOptions::NEAREST,
            );
            delta.set.insert(white, std::iter::once(image).collect());
            let rect = |x0, y0, x1, y1| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
            let mesh = |area, color| {
                let mut mesh = Mesh::with_texture(white);
                mesh.add_rect_with_uv(area, rect(0.0, 0.0, 1.0, 1.0), color);
                Primitive::Mesh(mesh)
            };
            let primitives = [
                // Red at the top left, in points of 2 pixels.
                ClippedPrimitive {
                    clip_rect: rect(0.0, 0.0, 16.0, 16.0),
                    primitive: mesh(rect(0.0, 0.0, 4.0, 4.0), Color32::from_rgb(255, 0, 0)),
                },
                // Half-transparent blue over all, clipped to the left half.
                ClippedPrimitive {
                    clip_rect: rect(0.0, 0.0, 8.0, 16.0),
                    primitive: mesh(
                        rect(0.0, 0.0, 16.0, 16.0),
                        Color32::from_rgba_premultiplied(0, 0, 128, 128),
                    ),
                },
            ];
            let frame = EguiFrame {
                primitives: &primitives,
                pixels_per_point: 2.0,
            };
            let pixels = draw(&mut renderer, delta, &frame, 32);
            // BGRA: red under half blue, then half blue over black, then
            // black outside the clip rectangle.
            assert_eq!(pixel(&pixels, 32, 2, 2), [128, 0, 127, 255]);
            assert_eq!(pixel(&pixels, 32, 12, 20), [128, 0, 0, 255]);
            assert_eq!(pixel(&pixels, 32, 20, 20), [0, 0, 0, 255]);
        }

        /// A label of egui, with its font texture, draws white text.
        #[test]
        fn egui_draws_a_label() {
            let Some(mut renderer) = renderer() else {
                return;
            };
            let context = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(64.0, 64.0),
                )),
                ..egui::RawInput::default()
            };
            let output = context.run_ui(input, |ui| {
                ui.visuals_mut().override_text_color = Some(Color32::WHITE);
                ui.label("Smac");
            });
            let primitives = context.tessellate(output.shapes, output.pixels_per_point);
            let frame = EguiFrame {
                primitives: &primitives,
                pixels_per_point: output.pixels_per_point,
            };
            let pixels = draw(&mut renderer, output.textures_delta, &frame, 64);
            let bright = pixels
                .chunks(4)
                .filter(|p| p[0] > 200 && p[1] > 200 && p[2] > 200)
                .count();
            assert!(bright > 10, "{bright} white pixels");
        }
    }
}
