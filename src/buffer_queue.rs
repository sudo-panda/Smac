// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The buffer queue of a layer: Android's BufferQueue as vi has it. The
//! program is the producer (IGraphicBufferProducer): it dequeues a buffer,
//! draws into it and queues it. The compositor is the consumer: it
//! acquires the queued buffer, shows it and releases it.
//!
//! The rules are a port of Ryujinx (Services/SurfaceFlinger,
//! BufferQueueCore.cs, BufferQueueProducer.cs and BufferQueueConsumer.cs;
//! MIT License, Copyright (c) Ryujinx Team and Contributors), with three
//! changes to match Android and Eden (nvnflinger):
//!
//! - InvalidOperation is -38 (Eden status.h; Ryujinx has -37);
//! - a queued buffer that replaces a droppable one frees the slot of the
//!   droppable one (Eden buffer_queue_producer.cpp, QueueBuffer);
//! - an acquire clears the cleanup flag of its slot (Eden
//!   buffer_queue_consumer.cpp, AcquireBuffer; Ryujinx sets it).
//!
//! The queue has only the buffers that the program gives with
//! SetPreallocatedBuffer, as libnx does (display/native_window.c,
//! nwindowConfigureBuffer), and no minimum of undequeued buffers (Ryujinx
//! UseAsyncBuffer is false).

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use crate::hv::Error;

/// The number of slots (Ryujinx BufferSlotArray.NumBufferSlots).
pub const SLOT_COUNT: usize = 64;

/// Status values (Android status_t; Eden nvnflinger/status.h).
pub mod status {
    pub const OK: i32 = 0;
    pub const WOULD_BLOCK: i32 = -11;
    pub const NO_MEMORY: i32 = -12;
    pub const BUSY: i32 = -16;
    pub const NO_INIT: i32 = -19;
    pub const BAD_VALUE: i32 = -22;
    pub const INVALID_OPERATION: i32 = -38;
    /// A consumer status: the frame number of the slot changed.
    pub const STALE_BUFFER_SLOT: i32 = 1;
}

/// The APIs that can connect (Ryujinx NativeWindowApi): NVN (1), CPU (2),
/// Media (3) and Camera (4).
const APIS: RangeInclusive<i32> = 1..=4;

/// The scaling modes of a queued buffer (Ryujinx NativeWindowScalingMode):
/// Freeze (0) to NoScaleCrop (4).
const SCALING_MODES: RangeInclusive<u32> = 0..=4;

/// The default maximum of buffers, and the maximum of buffers that the
/// consumer acquires at the same time (Ryujinx BufferQueueCore).
const DEFAULT_MAX_BUFFER_COUNT: usize = 2;
const MAX_ACQUIRED_BUFFER_COUNT: usize = 1;

/// The transform hint bit that asks for the frame number in the queue
/// output (Ryujinx NativeWindowTransform.ReturnFrameNumber), and the sticky
/// transform bit that sets it (Ryujinx QueueBuffer).
const RETURN_FRAME_NUMBER: u32 = 0x20;
const STICKY_RETURN_FRAME_NUMBER: u32 = 8;

/// The default pixel format: RGBA 8888 (Ryujinx PixelFormat.Rgba8888).
const DEFAULT_FORMAT: u32 = 1;

/// The frame number of a slot that lost its buffer (Ryujinx
/// FreeBufferLocked, uint.MaxValue).
const FREED_FRAME_NUMBER: u64 = u32::MAX as u64;

/// The size of an NvMultiFence (libnx nvidia/fence.h): a count and four
/// fences. A fence of zeros has no fences (Ryujinx AndroidFence.NoFence).
pub const FENCE_SIZE: usize = 0x24;
pub type Fence = [u8; FENCE_SIZE];
const NO_FENCE: Fence = [0; FENCE_SIZE];

/// The magic value of a flattened graphic buffer ("GBFR"; libnx
/// buffer_producer.c, bqSetPreallocatedBuffer).
const GRAPHIC_BUFFER_MAGIC: u32 = 0x4742_4652;

/// The size of the flattened header before the NvGraphicBuffer integers.
const GRAPHIC_BUFFER_HEADER_SIZE: usize = 40;

/// The offsets in the NvGraphicBuffer integers, which start after the
/// 12-byte native handle header (libnx nvidia/graphic_buffer.h; offsets
/// from the devkitA64 compiler with offsetof): the nvmap ID at 0x10 and the
/// first plane at 0x40, 0x58 bytes long.
const NVMAP_ID_OFFSET: usize = 0x10 - 0xc;
const PLANE_OFFSET: usize = 0x40 - 0xc;
const PLANE_SIZE: usize = 0x58;

/// The first plane of a graphic buffer (libnx NvSurface).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    pub color_format: u64,
    pub layout: u32,
    /// The bytes from one row to the next.
    pub pitch: u32,
    /// The nvmap handle of the memory, or 0 to use the nvmap ID of the
    /// buffer (Ryujinx SurfaceFlinger.PostFrameBuffer).
    pub nvmap_handle: u32,
    /// The offset of the surface in the nvmap object.
    pub offset: u32,
    pub kind: u32,
    pub block_height_log2: u32,
    pub size: u64,
}

/// A graphic buffer that the program gives with SetPreallocatedBuffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphicBuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub usage: u32,
    pub nvmap_id: u32,
    pub surface: Surface,
    /// The flattened buffer, which RequestBuffer gives back.
    pub flattened: Vec<u8>,
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

impl GraphicBuffer {
    /// Reads a flattened graphic buffer: the "GBFR" magic value, the width,
    /// height, stride, format, usage, PID, reference count, number of file
    /// descriptors (0) and number of integers, then the integers of an
    /// NvGraphicBuffer.
    pub fn parse(flattened: &[u8]) -> Result<GraphicBuffer, Error> {
        let bad = |what: String| Error::Unsupported(format!("a graphic buffer with {what}"));
        if flattened.len() < GRAPHIC_BUFFER_HEADER_SIZE {
            return Err(bad(format!("{} bytes", flattened.len())));
        }
        let magic = u32_at(flattened, 0);
        if magic != GRAPHIC_BUFFER_MAGIC {
            return Err(bad(format!("the magic value {magic:#x}")));
        }
        let fds = u32_at(flattened, 32);
        let ints = u32_at(flattened, 36) as usize;
        let handle = &flattened[GRAPHIC_BUFFER_HEADER_SIZE..];
        if fds != 0 || ints * 4 != handle.len() || handle.len() < PLANE_OFFSET + PLANE_SIZE {
            return Err(bad(format!(
                "{fds} file descriptors and {ints} integers in {} bytes",
                handle.len()
            )));
        }
        let plane = &handle[PLANE_OFFSET..PLANE_OFFSET + PLANE_SIZE];
        Ok(GraphicBuffer {
            width: u32_at(flattened, 4),
            height: u32_at(flattened, 8),
            format: u32_at(flattened, 16),
            usage: u32_at(flattened, 20),
            nvmap_id: u32_at(handle, NVMAP_ID_OFFSET),
            surface: Surface {
                width: u32_at(plane, 0),
                height: u32_at(plane, 4),
                color_format: u64_at(plane, 8),
                layout: u32_at(plane, 0x10),
                pitch: u32_at(plane, 0x14),
                nvmap_handle: u32_at(plane, 0x18),
                offset: u32_at(plane, 0x1c),
                kind: u32_at(plane, 0x20),
                block_height_log2: u32_at(plane, 0x24),
                size: u64_at(plane, 0x38),
            },
            flattened: flattened.to_vec(),
        })
    }

    /// The nvmap object of the surface (Ryujinx PostFrameBuffer).
    pub fn nvmap_object(&self) -> u32 {
        match self.surface.nvmap_handle {
            0 => self.nvmap_id,
            handle => handle,
        }
    }
}

/// A rectangle: left, top, right and bottom (libnx BqRect).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    /// The part of `self` in `other` (Ryujinx Rect.Intersect).
    fn intersect(self, other: Rect) -> Rect {
        Rect {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }
}

/// The input of QueueBuffer (libnx BqBufferInput, 0x54 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueInput {
    pub timestamp: i64,
    pub is_auto_timestamp: bool,
    pub crop: Rect,
    pub scaling_mode: u32,
    pub transform: u32,
    pub sticky_transform: u32,
    pub is_async: bool,
    pub swap_interval: u32,
    pub fence: Fence,
}

pub const QUEUE_INPUT_SIZE: usize = 0x54;

impl QueueInput {
    /// Reads the input; its offsets are those of libnx display/buffer_producer.h
    /// from the devkitA64 compiler.
    pub fn parse(bytes: &[u8]) -> Result<QueueInput, Error> {
        if bytes.len() != QUEUE_INPUT_SIZE {
            return Err(Error::Unsupported(format!(
                "a QueueBuffer input of {:#x} bytes",
                bytes.len()
            )));
        }
        let i32_at = |offset| u32_at(bytes, offset) as i32;
        Ok(QueueInput {
            timestamp: u64_at(bytes, 0) as i64,
            is_auto_timestamp: u32_at(bytes, 8) != 0,
            crop: Rect {
                left: i32_at(0xc),
                top: i32_at(0x10),
                right: i32_at(0x14),
                bottom: i32_at(0x18),
            },
            scaling_mode: u32_at(bytes, 0x1c),
            transform: u32_at(bytes, 0x20),
            sticky_transform: u32_at(bytes, 0x24),
            is_async: u32_at(bytes, 0x28) != 0,
            swap_interval: u32_at(bytes, 0x2c),
            fence: bytes[0x30..].try_into().unwrap(),
        })
    }
}

/// The output of Connect and QueueBuffer (libnx BqBufferOutput), with the
/// frame number if the sticky transform asked for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueOutput {
    pub width: u32,
    pub height: u32,
    pub transform_hint: u32,
    pub pending_buffers: u32,
    pub frame_number: Option<u64>,
}

impl QueueOutput {
    pub fn to_bytes(self) -> Vec<u8> {
        let mut bytes: Vec<u8> = [
            self.width,
            self.height,
            self.transform_hint,
            self.pending_buffers,
        ]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
        if let Some(frame_number) = self.frame_number {
            bytes.extend_from_slice(&frame_number.to_le_bytes());
        }
        bytes
    }
}

/// A queued buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub slot: usize,
    pub frame_number: u64,
    pub crop: Rect,
    pub transform: u32,
    pub scaling_mode: u32,
    pub swap_interval: u32,
    pub fence: Fence,
    droppable: bool,
    /// The nvmap object of the buffer when it was queued.
    nvmap_object: u32,
}

/// A change of the buffer free event, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventChange {
    Signal,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    Dequeued,
    Queued,
    Acquired,
}

#[derive(Clone, Debug)]
struct Slot {
    state: State,
    buffer: Option<GraphicBuffer>,
    preallocated: bool,
    request_buffer_called: bool,
    acquire_called: bool,
    needs_cleanup_on_release: bool,
    frame_number: u64,
    fence: Fence,
}

impl Default for Slot {
    fn default() -> Slot {
        Slot {
            state: State::Free,
            buffer: None,
            preallocated: false,
            request_buffer_called: false,
            acquire_called: false,
            needs_cleanup_on_release: false,
            frame_number: 0,
            fence: NO_FENCE,
        }
    }
}

/// The result of DequeueBuffer: the status, the slot (-1 for none) and the
/// fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dequeued {
    pub status: i32,
    pub slot: i32,
    pub fence: Fence,
}

impl Dequeued {
    fn failed(status: i32) -> Dequeued {
        Dequeued {
            status,
            slot: -1,
            fence: NO_FENCE,
        }
    }
}

/// The buffer queue of a layer.
#[derive(Debug)]
pub struct BufferQueue {
    slots: Vec<Slot>,
    queue: VecDeque<Item>,
    connected_api: Option<i32>,
    override_max_buffer_count: usize,
    default_width: u32,
    default_height: u32,
    default_format: u32,
    frame_counter: u64,
    buffer_has_been_queued: bool,
    max_buffer_count_cached: usize,
    event_changes: Vec<EventChange>,
}

impl Default for BufferQueue {
    /// An empty queue with the defaults of Ryujinx (BufferQueueCore): a
    /// 1 by 1 RGBA 8888 buffer size.
    fn default() -> BufferQueue {
        BufferQueue {
            slots: vec![Slot::default(); SLOT_COUNT],
            queue: VecDeque::new(),
            connected_api: None,
            override_max_buffer_count: 0,
            default_width: 1,
            default_height: 1,
            default_format: DEFAULT_FORMAT,
            frame_counter: 0,
            buffer_has_been_queued: false,
            max_buffer_count_cached: 0,
            event_changes: Vec::new(),
        }
    }
}

impl BufferQueue {
    /// The changes of the buffer free event since the last call, in order.
    pub fn take_event_changes(&mut self) -> Vec<EventChange> {
        std::mem::take(&mut self.event_changes)
    }

    fn signal_buffer_free(&mut self) {
        self.event_changes.push(EventChange::Signal);
    }

    /// The slot `slot`, if it is a slot number.
    fn slot_index(slot: i32) -> Option<usize> {
        usize::try_from(slot).ok().filter(|&slot| slot < SLOT_COUNT)
    }

    fn owned_by_producer(&self, slot: i32) -> Option<usize> {
        Self::slot_index(slot).filter(|&slot| self.slots[slot].state == State::Dequeued)
    }

    /// The maximum of buffers: the number of preallocated buffers once the
    /// program gave one, and else the default, raised to keep the slots
    /// of queued and dequeued buffers (GetMaxBufferCountLocked). There is no
    /// minimum of undequeued buffers, so `is_async` does not change it.
    fn max_buffer_count(&self) -> usize {
        if self.override_max_buffer_count != 0 {
            return self.override_max_buffer_count;
        }
        let in_use = |slot: &&Slot| matches!(slot.state, State::Queued | State::Dequeued);
        let highest = self.slots.iter().rposition(|slot| in_use(&slot));
        DEFAULT_MAX_BUFFER_COUNT.max(highest.map_or(0, |slot| slot + 1))
    }

    /// Signals the buffer free event if a slot is free, and clears it if
    /// not (CheckSystemEventsLocked).
    fn check_events(&mut self, max_buffer_count: usize) {
        let free = max_buffer_count > 1
            && self.slots[..max_buffer_count]
                .iter()
                .any(|slot| slot.state == State::Free);
        self.event_changes.push(match free {
            true => EventChange::Signal,
            false => EventChange::Clear,
        });
    }

    fn free_buffer(&mut self, slot: usize) {
        let slot = &mut self.slots[slot];
        slot.buffer = None;
        if slot.state == State::Acquired {
            slot.needs_cleanup_on_release = true;
        }
        slot.state = State::Free;
        slot.frame_number = FREED_FRAME_NUMBER;
        slot.acquire_called = false;
        slot.fence = NO_FENCE;
    }

    fn free_all_buffers(&mut self) {
        self.buffer_has_been_queued = false;
        for slot in 0..SLOT_COUNT {
            self.free_buffer(slot);
        }
    }

    fn output(&self) -> QueueOutput {
        QueueOutput {
            width: self.default_width,
            height: self.default_height,
            transform_hint: 0,
            pending_buffers: self.queue.len() as u32,
            frame_number: None,
        }
    }

    /// Connect: the producer connects with `api`.
    pub fn connect(&mut self, api: i32) -> (i32, QueueOutput) {
        if self.connected_api.is_some() {
            return (status::BAD_VALUE, QueueOutput::default());
        }
        self.buffer_has_been_queued = false;
        if !APIS.contains(&api) {
            return (status::BAD_VALUE, QueueOutput::default());
        }
        self.connected_api = Some(api);
        (status::OK, self.output())
    }

    /// Disconnect: frees all the buffers if `api` is connected.
    pub fn disconnect(&mut self, api: i32) -> i32 {
        if !APIS.contains(&api) || self.connected_api != Some(api) {
            return status::BAD_VALUE;
        }
        self.queue.clear();
        self.free_all_buffers();
        self.connected_api = None;
        self.signal_buffer_free();
        status::OK
    }

    /// SetPreallocatedBuffer: puts `buffer` in `slot`, or removes the
    /// buffer of `slot` for `None`.
    pub fn set_preallocated_buffer(&mut self, slot: i32, buffer: Option<GraphicBuffer>) -> i32 {
        let Some(index) = Self::slot_index(slot) else {
            return status::BAD_VALUE;
        };
        if let Some(buffer) = &buffer {
            self.default_width = buffer.width;
            self.default_height = buffer.height;
            self.default_format = buffer.format;
        }
        self.slots[index] = Slot {
            preallocated: buffer.is_some(),
            buffer,
            ..Slot::default()
        };
        self.override_max_buffer_count = self.slots.iter().filter(|slot| slot.preallocated).count();
        if self.slots.iter().all(|slot| slot.buffer.is_none()) {
            self.queue.clear();
            self.free_all_buffers();
        }
        self.signal_buffer_free();
        status::OK
    }

    /// DequeueBuffer. A dequeue that must wait for a free buffer gives
    /// WouldBlock if `is_async`; Smac does not support the wait in the
    /// service that the other case needs (Ryujinx WaitDequeueEvent).
    pub fn dequeue_buffer(
        &mut self,
        is_async: bool,
        width: u32,
        height: u32,
        format: u32,
        usage: u32,
    ) -> Result<Dequeued, Error> {
        if (width == 0) != (height == 0) {
            return Ok(Dequeued::failed(status::BAD_VALUE));
        }
        let format = match format {
            0 => self.default_format,
            format => format,
        };
        let max_buffer_count = self.max_buffer_count();
        let mut free = None;
        let mut dequeued = 0;
        for (index, slot) in self.slots[..max_buffer_count].iter().enumerate() {
            match slot.state {
                State::Dequeued => dequeued += 1,
                State::Free => {
                    if free
                        .is_none_or(|free: usize| slot.frame_number < self.slots[free].frame_number)
                    {
                        free = Some(index);
                    }
                }
                State::Queued | State::Acquired => {}
            }
        }
        if self.override_max_buffer_count == 0 && dequeued > 0 {
            return Ok(Dequeued::failed(status::INVALID_OPERATION));
        }
        if self.buffer_has_been_queued && max_buffer_count < dequeued + 1 {
            return Ok(Dequeued::failed(status::INVALID_OPERATION));
        }
        let free = match free {
            Some(free) if self.queue.len() <= max_buffer_count => free,
            _ if is_async => {
                self.check_events(max_buffer_count);
                return Ok(Dequeued::failed(status::WOULD_BLOCK));
            }
            _ => {
                return Err(Error::Unsupported(
                    "a DequeueBuffer that waits for a free buffer (async false)".into(),
                ));
            }
        };
        let (width, height) = match (width, height) {
            (0, 0) => (self.default_width, self.default_height),
            size => size,
        };
        let slot = &self.slots[free];
        let matches = slot.buffer.as_ref().is_some_and(|buffer| {
            (buffer.width, buffer.height, buffer.format) == (width, height, format)
                && buffer.usage & usage == usage
        });
        if !matches {
            let status = match slot.preallocated {
                false => status::NO_MEMORY,
                true => status::NO_INIT,
            };
            return Ok(Dequeued::failed(status));
        }
        let slot = &mut self.slots[free];
        slot.state = State::Dequeued;
        let fence = std::mem::replace(&mut slot.fence, NO_FENCE);
        self.max_buffer_count_cached = self.max_buffer_count_cached.max(free + 1);
        self.check_events(self.max_buffer_count());
        Ok(Dequeued {
            status: status::OK,
            slot: free as i32,
            fence,
        })
    }

    /// RequestBuffer: the buffer of a dequeued slot.
    pub fn request_buffer(&mut self, slot: i32) -> (i32, Option<&GraphicBuffer>) {
        let Some(index) = self.owned_by_producer(slot) else {
            return (status::BAD_VALUE, None);
        };
        let slot = &mut self.slots[index];
        slot.request_buffer_called = true;
        (status::OK, slot.buffer.as_ref())
    }

    /// QueueBuffer: queues a dequeued slot for the consumer.
    pub fn queue_buffer(&mut self, slot: i32, input: &QueueInput) -> (i32, QueueOutput) {
        let failed = |status| (status, QueueOutput::default());
        if !SCALING_MODES.contains(&input.scaling_mode) {
            return failed(status::BAD_VALUE);
        }
        let max_buffer_count = self.max_buffer_count();
        let Some(index) = self.owned_by_producer(slot) else {
            return failed(status::BAD_VALUE);
        };
        let Some(buffer) = self.slots[index]
            .buffer
            .as_ref()
            .filter(|_| self.slots[index].request_buffer_called)
        else {
            return failed(status::BAD_VALUE);
        };
        let bounds = Rect {
            left: 0,
            top: 0,
            right: buffer.width as i32,
            bottom: buffer.height as i32,
        };
        if input.crop.intersect(bounds) != input.crop {
            return failed(status::BAD_VALUE);
        }
        let nvmap_object = buffer.nvmap_object();
        self.frame_counter += 1;
        let slot = &mut self.slots[index];
        slot.fence = input.fence;
        slot.state = State::Queued;
        slot.frame_number = self.frame_counter;
        let item = Item {
            slot: index,
            frame_number: self.frame_counter,
            crop: input.crop,
            transform: input.transform,
            scaling_mode: input.scaling_mode,
            swap_interval: input.swap_interval,
            fence: input.fence,
            droppable: input.is_async,
            nvmap_object,
        };
        match self.queue.front().copied() {
            Some(front) if front.droppable => {
                if self.still_tracking(&front) {
                    let slot = &mut self.slots[front.slot];
                    slot.state = State::Free;
                    slot.frame_number = 0;
                }
                self.queue[0] = item;
            }
            _ => self.queue.push_back(item),
        }
        self.buffer_has_been_queued = true;
        self.check_events(max_buffer_count);
        let mut output = self.output();
        if input.sticky_transform & STICKY_RETURN_FRAME_NUMBER != 0 {
            output.transform_hint |= RETURN_FRAME_NUMBER;
            output.frame_number = Some(self.frame_counter);
        }
        (status::OK, output)
    }

    /// CancelBuffer: gives a dequeued slot back. It does nothing for
    /// another slot.
    pub fn cancel_buffer(&mut self, slot: i32, fence: Fence) {
        let Some(index) = self.owned_by_producer(slot) else {
            return;
        };
        let slot = &mut self.slots[index];
        slot.state = State::Free;
        slot.frame_number = 0;
        slot.fence = fence;
        self.signal_buffer_free();
    }

    /// True if the slot of `item` still has the buffer of the item.
    fn still_tracking(&self, item: &Item) -> bool {
        self.slots[item.slot]
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.nvmap_object() == item.nvmap_object)
    }

    /// The consumer acquires the first queued buffer, if there is one and
    /// it may acquire one more.
    pub fn acquire(&mut self) -> Option<Item> {
        let acquired = self.slots[..self.max_buffer_count_cached]
            .iter()
            .filter(|slot| slot.state == State::Acquired)
            .count();
        if acquired > MAX_ACQUIRED_BUFFER_COUNT {
            return None;
        }
        let item = self.queue.pop_front()?;
        if self.still_tracking(&item) {
            let slot = &mut self.slots[item.slot];
            slot.acquire_called = true;
            slot.needs_cleanup_on_release = false;
            slot.state = State::Acquired;
            slot.fence = NO_FENCE;
        }
        self.check_events(self.max_buffer_count());
        Some(item)
    }

    /// The buffer of `slot`.
    pub fn buffer(&self, slot: usize) -> Option<&GraphicBuffer> {
        self.slots[slot].buffer.as_ref()
    }

    /// The consumer releases the buffer of `slot`, which it acquired as
    /// frame `frame_number`.
    pub fn release(&mut self, slot: usize, frame_number: u64) -> i32 {
        if slot >= SLOT_COUNT {
            return status::BAD_VALUE;
        }
        if self.slots[slot].frame_number != frame_number {
            return status::STALE_BUFFER_SLOT;
        }
        if self.queue.iter().any(|item| item.slot == slot) {
            return status::BAD_VALUE;
        }
        let slot = &mut self.slots[slot];
        match slot.state {
            State::Acquired => {
                slot.state = State::Free;
                slot.fence = NO_FENCE;
            }
            _ if slot.needs_cleanup_on_release => {
                slot.needs_cleanup_on_release = false;
                return status::STALE_BUFFER_SLOT;
            }
            _ => return status::BAD_VALUE,
        }
        self.check_events(self.max_buffer_count());
        status::OK
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A flattened graphic buffer as libnx framebufferCreate makes it: a
    /// `width` by `height` RGBA 8888 buffer in the nvmap object `nvmap_id`
    /// at `offset`.
    pub fn flattened_buffer(width: u32, height: u32, nvmap_id: u32, offset: u32) -> Vec<u8> {
        let ints = (0x150 - 0xc) / 4;
        let mut bytes = Vec::new();
        for value in [
            GRAPHIC_BUFFER_MAGIC,
            width,
            height,
            width,
            1,
            0xb00,
            42,
            0,
            0,
            ints,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut handle = vec![0; ints as usize * 4];
        handle[NVMAP_ID_OFFSET..NVMAP_ID_OFFSET + 4].copy_from_slice(&nvmap_id.to_le_bytes());
        let plane = &mut handle[PLANE_OFFSET..PLANE_OFFSET + PLANE_SIZE];
        plane[0..4].copy_from_slice(&width.to_le_bytes());
        plane[4..8].copy_from_slice(&height.to_le_bytes());
        plane[0x14..0x18].copy_from_slice(&(width * 4).to_le_bytes());
        plane[0x1c..0x20].copy_from_slice(&offset.to_le_bytes());
        plane[0x24..0x28].copy_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(&handle);
        bytes
    }

    fn input() -> QueueInput {
        QueueInput {
            timestamp: 0,
            is_auto_timestamp: false,
            crop: Rect::default(),
            scaling_mode: 0,
            transform: 0,
            sticky_transform: 0,
            is_async: false,
            swap_interval: 1,
            fence: NO_FENCE,
        }
    }

    /// A connected queue with two 64 by 32 buffers, as libnx configures
    /// them.
    fn queue() -> BufferQueue {
        let mut queue = BufferQueue::default();
        assert_eq!(queue.connect(2).0, status::OK);
        for slot in 0..2 {
            let buffer = GraphicBuffer::parse(&flattened_buffer(64, 32, 1, slot * 0x2000)).unwrap();
            assert_eq!(
                queue.set_preallocated_buffer(slot as i32, Some(buffer)),
                status::OK
            );
        }
        queue.take_event_changes();
        queue
    }

    fn dequeue(queue: &mut BufferQueue) -> Dequeued {
        queue.dequeue_buffer(true, 64, 32, 1, 0xb00).unwrap()
    }

    #[test]
    fn parses_a_graphic_buffer() {
        let buffer = GraphicBuffer::parse(&flattened_buffer(1280, 720, 3, 0x384000)).unwrap();
        assert_eq!((buffer.width, buffer.height, buffer.format), (1280, 720, 1));
        assert_eq!(buffer.nvmap_object(), 3);
        assert_eq!(buffer.surface.offset, 0x384000);
        assert_eq!(buffer.surface.pitch, 1280 * 4);
        assert_eq!(buffer.surface.block_height_log2, 4);
        let mut bad = flattened_buffer(1, 1, 1, 0);
        bad[0] = 0;
        assert!(GraphicBuffer::parse(&bad).is_err());
    }

    #[test]
    fn a_frame_goes_from_the_producer_to_the_consumer() {
        let mut queue = queue();
        let dequeued = dequeue(&mut queue);
        assert_eq!((dequeued.status, dequeued.slot), (status::OK, 0));
        assert_eq!(queue.request_buffer(0).0, status::OK);
        // One buffer is free.
        assert_eq!(queue.take_event_changes(), [EventChange::Signal]);
        let (result, output) = queue.queue_buffer(0, &input());
        assert_eq!(result, status::OK);
        assert_eq!(
            (output.width, output.height, output.pending_buffers),
            (64, 32, 1)
        );
        assert_eq!(output.to_bytes().len(), 16);
        let item = queue.acquire().unwrap();
        assert_eq!((item.slot, item.frame_number), (0, 1));
        assert_eq!(queue.buffer(0).unwrap().surface.offset, 0);
        assert!(queue.acquire().is_none());
        assert_eq!(queue.release(0, 1), status::OK);
        assert_eq!(queue.release(0, 1), status::BAD_VALUE);
    }

    /// With both buffers out, an async dequeue would block, and the buffer
    /// free event clears. A release signals it again.
    #[test]
    fn a_dequeue_without_a_free_buffer_would_block() {
        let mut queue = queue();
        for slot in 0..2 {
            assert_eq!(dequeue(&mut queue).slot, slot);
            queue.request_buffer(slot);
            assert_eq!(queue.queue_buffer(slot, &input()).0, status::OK);
        }
        queue.take_event_changes();
        assert_eq!(dequeue(&mut queue).status, status::WOULD_BLOCK);
        assert_eq!(queue.take_event_changes(), [EventChange::Clear]);
        assert!(queue.dequeue_buffer(false, 64, 32, 1, 0).is_err());
        let item = queue.acquire().unwrap();
        assert_eq!(queue.take_event_changes(), [EventChange::Clear]);
        queue.release(item.slot, item.frame_number);
        assert_eq!(queue.take_event_changes(), [EventChange::Signal]);
        // The released slot is free again.
        assert_eq!(dequeue(&mut queue).slot, 0);
    }

    #[test]
    fn rejects_bad_producer_calls() {
        let mut queue = queue();
        assert_eq!(queue.connect(2).0, status::BAD_VALUE);
        // A slot that is not dequeued.
        assert_eq!(queue.request_buffer(0).0, status::BAD_VALUE);
        assert_eq!(queue.queue_buffer(0, &input()).0, status::BAD_VALUE);
        // A size that does not match the buffers.
        assert_eq!(
            queue.dequeue_buffer(true, 32, 32, 1, 0).unwrap().status,
            status::NO_INIT
        );
        assert_eq!(
            queue.dequeue_buffer(true, 32, 0, 1, 0).unwrap().status,
            status::BAD_VALUE
        );
        dequeue(&mut queue);
        // Queue before RequestBuffer.
        assert_eq!(queue.queue_buffer(0, &input()).0, status::BAD_VALUE);
        queue.request_buffer(0);
        let crop = Rect {
            left: 0,
            top: 0,
            right: 65,
            bottom: 32,
        };
        assert_eq!(
            queue.queue_buffer(0, &QueueInput { crop, ..input() }).0,
            status::BAD_VALUE
        );
        assert_eq!(
            queue
                .queue_buffer(
                    0,
                    &QueueInput {
                        scaling_mode: 5,
                        ..input()
                    }
                )
                .0,
            status::BAD_VALUE
        );
        queue.cancel_buffer(0, NO_FENCE);
        assert_eq!(
            queue.take_event_changes().last(),
            Some(&EventChange::Signal)
        );
        assert_eq!(dequeue(&mut queue).slot, 0);
    }

    /// An async queue replaces a droppable frame that the consumer did not
    /// acquire, and frees its slot.
    #[test]
    fn a_droppable_frame_is_replaced() {
        let mut queue = queue();
        let is_async = QueueInput {
            is_async: true,
            ..input()
        };
        for slot in 0..2 {
            dequeue(&mut queue);
            queue.request_buffer(slot);
            let (result, output) = queue.queue_buffer(slot, &is_async);
            assert_eq!((result, output.pending_buffers), (status::OK, 1));
        }
        let item = queue.acquire().unwrap();
        assert_eq!((item.slot, item.frame_number), (1, 2));
        assert_eq!(dequeue(&mut queue).slot, 0);
    }

    #[test]
    fn disconnect_frees_the_buffers() {
        let mut queue = queue();
        assert_eq!(queue.disconnect(1), status::BAD_VALUE);
        assert_eq!(queue.disconnect(2), status::OK);
        assert_eq!(queue.take_event_changes(), [EventChange::Signal]);
        assert!(queue.buffer(0).is_none());
        assert_eq!(queue.connect(2).0, status::OK);
    }

    #[test]
    fn the_sticky_transform_asks_for_the_frame_number() {
        let mut queue = queue();
        dequeue(&mut queue);
        queue.request_buffer(0);
        let input = QueueInput {
            sticky_transform: 8,
            ..input()
        };
        let (_, output) = queue.queue_buffer(0, &input);
        assert_eq!(output.transform_hint, 0x20);
        assert_eq!(output.to_bytes()[16..], 1_u64.to_le_bytes());
    }
}
