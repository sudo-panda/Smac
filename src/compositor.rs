// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The compositor shows the frames of the program. At each vertical sync
//! of the console's display, it acquires the queued buffer of the layer
//! that the display shows, copies it, releases it, and gives the copy to
//! the frame sink of the screen, as Ryujinx (SurfaceFlinger.Compose and
//! PostFrameBuffer) does.
//!
//! The copy keeps the layout of the buffer, so the sink converts it to
//! RGBA pixels on its own thread, while the cores of the guest run.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::buffer_queue::{EventChange, GraphicBuffer, Item, Rect};
use crate::hv::Error;
use crate::kernel::{Task, TaskContext};
use crate::nvdrv::Nvmap;
use crate::vi::{Display, apply_event_changes};

/// The period of the vertical sync: the display of the console refreshes
/// at 60 Hz (Ryujinx TargetVSyncInterval; Eden nvnflinger.cpp, frame_ns).
pub const VSYNC_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 60);

/// The color format of RGBA 8888 buffers (libnx nvidia/types.h,
/// NvColorFormat_A8B8G8R8): 4 bytes for each pixel, red first in memory.
const COLOR_FORMAT_A8B8G8R8: u64 = 0x01_0053_2120;

/// Surface layouts (libnx nvidia/types.h, NvLayout).
const LAYOUT_PITCH: u32 = 1;
const LAYOUT_BLOCK_LINEAR: u32 = 3;

/// A GOB (group of bytes) of a block-linear surface: 64 bytes wide and 8
/// rows tall, 512 bytes in memory.
const GOB_WIDTH: usize = 64;
const GOB_HEIGHT: usize = 8;
const GOB_SIZE: usize = GOB_WIDTH * GOB_HEIGHT;

/// The layout of the bytes of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// Rows `pitch` bytes apart.
    Pitch { pitch: usize },
    /// Blocks of 2^`block_height_log2` GOBs on top of each other, in rows
    /// of `pitch` bytes (libnx display/framebuffer.c,
    /// _convertToBlocklinear).
    BlockLinear {
        pitch: usize,
        block_height_log2: u32,
    },
}

/// A frame: a copy of a buffer that the program queued.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    /// The frame number that the buffer queue gave it, from 1.
    pub number: u64,
    pub width: u32,
    pub height: u32,
    layout: Layout,
    bytes: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("number", &self.number)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

/// The offset of byte `x` of row `y` of a block-linear surface, in bytes
/// from the start. In a GOB, the 32 sectors of 16 bytes take bits from x
/// and y: sector bit 4 is x bit 5, bits 3 and 2 are y bits 2 and 1, bit 1
/// is x bit 4, and bit 0 is y bit 0 (libnx _convertGobTo16Bx2).
fn block_linear_offset(x: usize, y: usize, pitch: usize, block_height_log2: u32) -> usize {
    let block_height = GOB_HEIGHT << block_height_log2;
    let gobs_per_block = 1 << block_height_log2;
    let gob = ((y / block_height) * (pitch / GOB_WIDTH) + x / GOB_WIDTH) * gobs_per_block
        + (y / GOB_HEIGHT) % gobs_per_block;
    let sector = (x >> 5 & 1) << 4 | (y >> 1 & 3) << 2 | (x >> 4 & 1) << 1 | (y & 1);
    gob * GOB_SIZE + sector * 16 + x % 16
}

/// The size in bytes of a block-linear surface of `height` rows of `pitch`
/// bytes, in blocks of 2^`block_height_log2` GOBs, if it fits in a usize.
fn block_linear_size(pitch: usize, height: usize, block_height_log2: u32) -> Option<usize> {
    let block_height = 1_usize
        .checked_shl(block_height_log2)?
        .checked_mul(GOB_HEIGHT)?;
    height
        .checked_next_multiple_of(block_height)?
        .checked_mul(pitch)
}

impl Frame {
    /// A frame of `pixels`, RGBA rows of `width` by `height`.
    pub fn from_rgba(number: u64, width: u32, height: u32, pixels: Vec<u8>) -> Frame {
        Frame {
            number,
            width,
            height,
            layout: Layout::Pitch {
                pitch: width as usize * 4,
            },
            bytes: pixels,
        }
    }

    /// The pixels in RGBA order, row by row, 4 bytes each.
    /// The size of the frame is not 0 (`copy_frame` checks it).
    pub fn rgba(&self) -> Vec<u8> {
        let row = self.width as usize * 4;
        let mut pixels = vec![0; row * self.height as usize];
        for (y, out) in pixels.chunks_exact_mut(row).enumerate() {
            match self.layout {
                Layout::Pitch { pitch } => {
                    out.copy_from_slice(&self.bytes[y * pitch..y * pitch + row]);
                }
                Layout::BlockLinear {
                    pitch,
                    block_height_log2,
                } => {
                    // The 16 bytes of a sector are in order.
                    for (sector, out) in out.chunks_mut(16).enumerate() {
                        let start = block_linear_offset(sector * 16, y, pitch, block_height_log2);
                        out.copy_from_slice(&self.bytes[start..start + out.len()]);
                    }
                }
            }
        }
        pixels
    }
}

/// The frame sink of the screen.
pub type FrameSink = Box<dyn FnMut(Frame) + Send>;

/// Where the compositor sends the frames. Clones share the sink.
#[derive(Clone, Default)]
pub struct Screen {
    sink: Arc<Mutex<Option<FrameSink>>>,
}

impl fmt::Debug for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Screen").finish_non_exhaustive()
    }
}

impl Screen {
    /// Sends the next frames to `sink`. Without a sink, the compositor
    /// does not copy frames.
    pub fn set_sink(&self, sink: impl FnMut(Frame) + Send + 'static) {
        *self.sink.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(sink));
    }

    fn has_sink(&self) -> bool {
        self.sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub fn send(&self, frame: Frame) {
        if let Some(sink) = self
            .sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            sink(frame);
        }
    }
}

fn unsupported(what: String) -> Error {
    Error::Unsupported(format!("a frame {what}"))
}

/// Copies the buffer of `item` from the memory of the process. Only RGBA
/// 8888 buffers in pitch or block-linear layout, without a transform and
/// with the whole buffer or no crop, are supported.
fn copy_frame(
    context: &TaskContext<'_>,
    nvmap: &Nvmap,
    buffer: &GraphicBuffer,
    item: &Item,
) -> Result<Frame, Error> {
    let surface = buffer.surface;
    let whole = Rect {
        left: 0,
        top: 0,
        right: buffer.width as i32,
        bottom: buffer.height as i32,
    };
    if item.transform != 0 {
        return Err(unsupported(format!(
            "with the transform {:#x}",
            item.transform
        )));
    }
    if item.crop != Rect::default() && item.crop != whole {
        return Err(unsupported(format!("with the crop {:?}", item.crop)));
    }
    if surface.color_format != COLOR_FORMAT_A8B8G8R8 {
        return Err(unsupported(format!(
            "in the color format {:#x}",
            surface.color_format
        )));
    }
    let (width, height) = (surface.width as usize, surface.height as usize);
    let pitch = surface.pitch as usize;
    if width == 0 || height == 0 {
        return Err(unsupported(format!("of {width} by {height} pixels")));
    }
    if width * 4 > pitch {
        return Err(unsupported(format!(
            "{width} pixels wide in rows of {pitch} bytes"
        )));
    }
    let (layout, size) = match surface.layout {
        LAYOUT_PITCH => (Layout::Pitch { pitch }, pitch * height),
        LAYOUT_BLOCK_LINEAR if pitch.is_multiple_of(GOB_WIDTH) => {
            let block_height_log2 = surface.block_height_log2;
            let size = block_linear_size(pitch, height, block_height_log2)
                .ok_or_else(|| unsupported(format!("with blocks of 2^{block_height_log2} GOBs")))?;
            let layout = Layout::BlockLinear {
                pitch,
                block_height_log2,
            };
            (layout, size)
        }
        layout => {
            return Err(unsupported(format!(
                "in the layout {layout} with rows of {pitch} bytes"
            )));
        }
    };
    let id = buffer.nvmap_object();
    let object = nvmap
        .get(id)
        .filter(|object| object.allocated)
        .ok_or_else(|| unsupported(format!("in the nvmap object {id}, which has no memory")))?;
    let offset = u64::from(surface.offset);
    let address = object.address.checked_add(offset);
    let (Some(address), true) = (address, offset + size as u64 <= u64::from(object.size)) else {
        return Err(unsupported(format!(
            "of {size:#x} bytes at {offset:#x} in an nvmap object of {:#x} bytes at {:#x}",
            object.size, object.address
        )));
    };
    let mut bytes = vec![0; size];
    context.read(address, &mut bytes)?;
    Ok(Frame {
        number: item.frame_number,
        width: surface.width,
        height: surface.height,
        layout,
        bytes,
    })
}

/// The compositor, as a periodic task of `VSYNC_PERIOD`: it shows the
/// layers of `display`, with the memory of `nvmap`, on `screen`. A frame
/// stays on the screen for its swap interval in vertical syncs; an
/// interval of 0 also shows it for one.
pub fn task(display: &Display, nvmap: &Nvmap, screen: &Screen) -> Task {
    let (display, nvmap, screen) = (display.clone(), nvmap.clone(), screen.clone());
    let mut syncs_to_skip = 0;
    Box::new(move |context: &mut TaskContext<'_>| {
        if syncs_to_skip > 0 {
            syncs_to_skip -= 1;
            return Ok(());
        }
        let mut layers = display.lock();
        let Some(id) = layers.render_layer else {
            return Ok(());
        };
        let layer = layers.layers.get_mut(&id).unwrap();
        let Some(item) = layer.queue.acquire() else {
            return Ok(());
        };
        let frame = match layer.queue.buffer(item.slot) {
            Some(buffer) if screen.has_sink() => Some(copy_frame(context, &nvmap, buffer, &item)?),
            _ => None,
        };
        layer.queue.release(item.slot, item.frame_number);
        apply_event_changes(layer, |event, change| match change {
            EventChange::Signal => context.signal_event(event),
            EventChange::Clear => context.clear_event(event),
        });
        drop(layers);
        if let Some(frame) = frame {
            screen.send(frame);
        }
        syncs_to_skip = item.swap_interval.saturating_sub(1);
        Ok(())
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A frame of one black pixel with the number `number`.
    pub fn frame(number: u64) -> Frame {
        Frame {
            number,
            width: 1,
            height: 1,
            layout: Layout::Pitch { pitch: 4 },
            bytes: vec![0; 4],
        }
    }

    /// Converts linear rows of `pitch` bytes to the block-linear layout, as
    /// libnx does (display/framebuffer.c, _convertToBlocklinear and
    /// _convertGobTo16Bx2).
    fn libnx_block_linear(linear: &[u8], pitch: usize, height: usize, log2: u32) -> Vec<u8> {
        let block_height = GOB_HEIGHT << log2;
        let blocks_high = height.div_ceil(block_height);
        let mut out = Vec::new();
        for block_y in 0..blocks_high {
            for block_x in 0..pitch / GOB_WIDTH {
                for gob_y in 0..1 << log2 {
                    let (x, y) = (
                        block_x * GOB_WIDTH,
                        block_y * block_height + gob_y * GOB_HEIGHT,
                    );
                    for i in 0..32 {
                        let sy = (i >> 1 & 6) | (i & 1);
                        let sx = (i << 3 & 0x10) | (i << 1 & 0x20);
                        let start = (y + sy) * pitch + x + sx;
                        match linear.get(start..start + 16) {
                            Some(bytes) if y < height => out.extend_from_slice(bytes),
                            _ => out.extend_from_slice(&[0; 16]),
                        }
                    }
                }
            }
        }
        out
    }

    /// A linear image of `pitch` by `height` bytes with a different value
    /// in each 4-byte pixel.
    fn linear(pitch: usize, height: usize) -> Vec<u8> {
        (0..pitch * height / 4)
            .flat_map(|pixel| (pixel as u32).to_le_bytes())
            .collect()
    }

    #[test]
    fn block_linear_frames_become_rgba_rows() {
        // 40 pixels in rows of 192 bytes, 3 GOBs wide; 20 rows, in one
        // block of 4 GOBs.
        let (width, pitch, height) = (40, 192, 20);
        let source = linear(pitch, 32);
        let frame = Frame {
            number: 1,
            width: width as u32,
            height: height as u32,
            layout: Layout::BlockLinear {
                pitch,
                block_height_log2: 2,
            },
            bytes: libnx_block_linear(&source, pitch, height, 2),
        };
        let expected: Vec<u8> = source
            .chunks(pitch)
            .take(height)
            .flat_map(|row| row[..width * 4].to_vec())
            .collect();
        assert_eq!(frame.rgba(), expected);
    }

    #[test]
    fn block_linear_frames_with_more_blocks() {
        // Blocks of 16 GOBs (128 rows), as libnx framebuffers have them:
        // 2 blocks wide and 2 blocks high.
        let (width, pitch, height) = (30, 128, 200);
        let source = linear(pitch, 256);
        let frame = Frame {
            number: 1,
            width: width as u32,
            height: height as u32,
            layout: Layout::BlockLinear {
                pitch,
                block_height_log2: 4,
            },
            bytes: libnx_block_linear(&source, pitch, height, 4),
        };
        let pixels = frame.rgba();
        for (y, row) in pixels.chunks(width * 4).enumerate() {
            assert_eq!(row, &source[y * pitch..y * pitch + width * 4], "row {y}");
        }
    }

    #[test]
    fn block_linear_sizes_do_not_overflow() {
        // A libnx framebuffer: 720 rows in blocks of 128 rows.
        assert_eq!(block_linear_size(5120, 720, 4), Some(5120 * 768));
        assert_eq!(block_linear_size(64, 1, 0), Some(512));
        assert_eq!(block_linear_size(64, 1, 61), None);
        assert_eq!(block_linear_size(64, 1, 64), None);
        assert_eq!(block_linear_size(64, 1, u32::MAX), None);
    }

    #[test]
    fn pitch_frames_become_rgba_rows() {
        let source = linear(16, 3);
        let frame = Frame {
            number: 1,
            width: 3,
            height: 3,
            layout: Layout::Pitch { pitch: 16 },
            bytes: source.clone(),
        };
        let pixels = frame.rgba();
        assert_eq!(pixels.len(), 36);
        assert_eq!(pixels[12..24], source[16..28]);
    }
}
