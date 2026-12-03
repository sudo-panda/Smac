// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The graphics supervisor of the Switch 2 ("gsv"): a TIPC session that
//! ISelfController GetGraphicsSupervisor (2000, [S2] on the Switchbrew
//! Applet_Manager_services page) gives an application. Its commands have
//! no public documentation; Lichii describes them (NX2_NOTES.md and
//! src/core/hle/service/nx2_gsv.h).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::event::EventId;
use crate::gpu_vm::{GpuMappings, SMALL_PAGE_SIZE};
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::{RESULT_OUT_OF_RESOURCE, Task, TaskContext};
use crate::nvdrv::{self, Nvmap};
use crate::service::{
    Command, Context, Deferral, STUB_REPLY_ZEROED_SIZE, Service, undocumented, undocumented_from,
};
use crate::syncpoint::{SYNCPOINT_COUNT, SyncPoints};

/// The parts of the kernel that the graphics sessions share: the nvmap
/// objects and the sync points of nvdrv, the events of the vertical sync,
/// the sync point server and the native objects of the graphics
/// supervisor, the mappings of GPU addresses, and the channels of the null
/// GPU.
#[derive(Clone, Default)]
pub struct Graphics {
    pub nvmap: Nvmap,
    pub syncpoints: SyncPoints,
    pub vsync: Vsync,
    pub syncpt_server: SyncptServer,
    pub gpu_mappings: GpuMappings,
    pub native: NativeObjects,
    pub channels: crate::null_gpu::Channels,
    pub slot_waits: SlotWaits,
    /// Where presents send their frames.
    pub screen: crate::compositor::Screen,
}

/// A request of SyncptSession 201: signal `event` once the sync point
/// `syncpoint` reaches `value`.
#[derive(Clone, Copy, Debug)]
struct SlotWait {
    event: EventId,
    syncpoint: u32,
    value: u32,
}

/// The requests of SyncptSession 201 that wait, which the GPU task checks.
#[derive(Clone, Default)]
pub struct SlotWaits(Arc<Mutex<Vec<SlotWait>>>);

impl SlotWaits {
    fn lock(&self) -> MutexGuard<'_, Vec<SlotWait>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Takes the requests whose sync points reached their values, and gives
    /// their events.
    fn take_reached(&self, syncpoints: &SyncPoints) -> Vec<EventId> {
        let mut reached = Vec::new();
        self.lock().retain(|wait| {
            let done = syncpoints.reached(wait.syncpoint, wait.value);
            if done {
                reached.push(wait.event);
            }
            !done
        });
        reached
    }
}

/// The period of the GPU task, which runs the work of the channels that
/// wait (null_gpu.rs, Channel): the period of the sync point server.
pub const GPU_PERIOD: Duration = SYNCPT_POLL_PERIOD;

impl Graphics {
    /// The task that runs the work of the channels that wait for acquires
    /// that the CPU releases.
    pub fn gpu_task(&self) -> Task {
        let graphics = self.clone();
        Box::new(move |context: &mut TaskContext<'_>| {
            graphics
                .channels
                .pump_all(&graphics.gpu_mappings, context, &graphics.syncpoints)?;
            for event in graphics.slot_waits.take_reached(&graphics.syncpoints) {
                context.signal_event(event);
            }
            Ok(())
        })
    }
}

/// The native objects of the graphics supervisor, which its vi2 sessions
/// also use, as in Lichii (nx2_gsv.h, Nx2NativeObjects): the native
/// memory of GraphicsSupervisor 111.
#[derive(Clone, Default)]
pub struct NativeObjects(Arc<Mutex<NativeState>>);

#[derive(Default)]
struct NativeState {
    /// Each native memory, by ID.
    memories: BTreeMap<u32, NativeMemory>,
    /// The last ID of a native memory.
    last_memory: u32,
    /// The ID of the next native image pool.
    next_image: u32,
    /// Each decoder image of command 911, by ID.
    decoder_images: BTreeMap<u32, DecoderImage>,
    /// Each native image pool of command 429, by its first image ID.
    pools: BTreeMap<u32, NativePool>,
}

/// A native image pool: its native memory, the size of each image, and
/// the number of images. Image `first + i` is at `i` times the size from the
/// address of the memory (Lichii nx2_gsv.h, Composite and CreateNativeImage).
#[derive(Clone, Copy, Debug)]
struct NativePool {
    memory: u32,
    size: u64,
    count: u32,
}

/// A decoder image: its layout and its offset in its native memory.
#[derive(Clone, Copy, Debug)]
struct DecoderImage {
    layout: DecoderLayout,
    offset: u64,
}

/// The layout of a decoder image, as Lichii and Eglantine compute it
/// (nx2_gsv.h, Nx2CalculateDecoderImageLayout): word 1 of the preference
/// is a code (1 and 4 NV12, 2 and 5 BGRA8, others RGBA8), word 2 the width
/// less 1 (bits 15:0) and the height less 1 (bits 31:16). Rows have a
/// 64-byte aligned pitch, in blocks of 128 rows, and the chroma plane of
/// NV12 follows the luma plane.
#[derive(Clone, Copy, Debug)]
struct DecoderLayout {
    nv12: bool,
    bgra: bool,
    pitch: u64,
    chroma_offset: u64,
    size: u64,
}

impl DecoderLayout {
    fn new(code: u32, extent: u32) -> DecoderLayout {
        const BLOCK_ROWS: u64 = 128;
        let width = u64::from(extent & 0xffff) + 1;
        let height = u64::from(extent >> 16) + 1;
        let nv12 = matches!(code, 1 | 4);
        let pitch = (width * if nv12 { 1 } else { 4 }).next_multiple_of(64);
        let chroma_offset = pitch * height.next_multiple_of(BLOCK_ROWS);
        let chroma = if nv12 {
            pitch * height.div_ceil(2).next_multiple_of(BLOCK_ROWS)
        } else {
            0
        };
        DecoderLayout {
            nv12,
            bgra: matches!(code, 2 | 5),
            pitch,
            chroma_offset,
            size: chroma_offset + chroma,
        }
    }

    /// The layout of the preference at the start of the input of `call`.
    fn of(call: &str, request: &Request) -> Result<DecoderLayout, Error> {
        Ok(DecoderLayout::new(
            tipc_word(call, request, 1)?,
            tipc_word(call, request, 2)?,
        ))
    }
}

/// A native memory: its size, and its address after a bind (command 423),
/// both a guest and a GPU address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NativeMemory {
    size: u64,
    address: Option<u64>,
}

impl NativeObjects {
    fn lock(&self) -> MutexGuard<'_, NativeState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// The address of the native image `id`, if its pool's memory is bound.
    pub fn image_address(&self, id: u32) -> Option<u64> {
        let native = self.lock();
        let (&first, pool) = native.pools.range(..=id).next_back()?;
        if id - first >= pool.count {
            return None;
        }
        let memory = native.memories.get(&pool.memory)?;
        Some(memory.address? + u64::from(id - first) * pool.size)
    }
}

/// The events that the kernel signals at each vertical sync of the
/// display: the native events of the vi2 sessions that fire on each
/// vertical sync (Lichii nx2_gsv.h, SetVsyncSlot).
#[derive(Clone, Default)]
pub struct Vsync(Arc<Mutex<Vec<EventId>>>);

impl Vsync {
    /// Adds `event`, if it is not in the list.
    pub fn add(&self, event: EventId) {
        let mut events = self.lock();
        if !events.contains(&event) {
            events.push(event);
        }
    }

    /// Removes `event` from the list.
    pub fn remove(&self, event: EventId) {
        self.lock().retain(|&listed| listed != event);
    }

    /// The task that signals the events, for each vertical sync.
    pub fn task(&self) -> Task {
        let vsync = self.clone();
        Box::new(move |context: &mut TaskContext<'_>| {
            for &event in vsync.lock().iter() {
                context.signal_event(event);
            }
            Ok(())
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<EventId>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// The GraphicsSupervisor session of the application.
#[derive(Default)]
pub struct GraphicsSupervisor {
    graphics: Graphics,
    /// True after command 11.
    client_handle_registered: bool,
}

/// The period of the sync point server: Lichii's SyncptPollInterval
/// (nx2_gsv.h).
pub const SYNCPT_POLL_PERIOD: Duration = Duration::from_micros(500);

/// The server of the sync point memory of GraphicsSupervisor 204, which a
/// periodic task of the kernel runs, as Lichii polls (nx2_gsv.h,
/// PollSyncpts).
#[derive(Clone, Default)]
pub struct SyncptServer(Arc<Mutex<Option<SyncptMemory>>>);

/// The memory of the sync points that the client gives with
/// GraphicsSupervisor 204, as two transfer memories: one that the client
/// writes, and one that the server writes and the client reads. The layout
/// is Lichii's (nx2_gsv.h, AttachSyncptMemory; NX2_NOTES.md, row 28).
struct SyncptMemory {
    read_write: u64,
    read_only: u64,
    /// The number of sync points of the memory.
    count: u32,
    /// The event that the server signals.
    notify: EventId,
    /// The value of each sync point at the last poll.
    polled: Vec<u32>,
}

/// Reads and writes guest memory for the sync point server.
trait SyncptAccess {
    fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), Error>;
    fn write(&self, address: u64, bytes: &[u8]) -> Result<(), Error>;
}

impl SyncptAccess for TaskContext<'_> {
    fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        TaskContext::read(self, address, bytes)
    }

    fn write(&self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        self.write_mapped(address, bytes)
    }
}

impl SyncptServer {
    /// Attaches the memory of GraphicsSupervisor 204: the read-write memory
    /// at `read_write`, the read-only memory at `read_only`, `count` sync
    /// points, and the event `notify`. False if a memory is attached.
    pub(crate) fn attach(
        &self,
        read_write: u64,
        read_only: u64,
        count: u32,
        notify: EventId,
    ) -> bool {
        let mut memory = self.lock();
        if memory.is_some() {
            return false;
        }
        *memory = Some(SyncptMemory {
            read_write,
            read_only,
            count,
            notify,
            polled: vec![0; (count as usize).min(SYNCPOINT_COUNT)],
        });
        true
    }

    /// The task that serves the attached memory, with the values of
    /// `syncpoints`, each `SYNCPT_POLL_PERIOD`.
    pub fn task(&self, syncpoints: &SyncPoints) -> Task {
        let (server, syncpoints) = (self.clone(), syncpoints.clone());
        Box::new(move |context: &mut TaskContext<'_>| {
            let mut memory = server.lock();
            let Some(memory) = memory.as_mut() else {
                return Ok(());
            };
            if memory.poll(context, &|id| syncpoints.value(id))? {
                context.signal_event(memory.notify);
            }
            Ok(())
        })
    }

    fn lock(&self) -> MutexGuard<'_, Option<SyncptMemory>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl SyncptMemory {
    /// One poll of the server, as Lichii does it (nx2_gsv.h, PollSyncpts
    /// and UpdateSyncptValues): writes the value of each sync point that
    /// changed into the read-only memory, copies the armed bits and the
    /// summary word of the client into the read-only memory, and gives
    /// true when the client must be notified: the armed bits changed, or a
    /// sync point with an armed bit changed its value.
    fn poll(
        &mut self,
        memory: &dyn SyncptAccess,
        value: &dyn Fn(u32) -> u32,
    ) -> Result<bool, Error> {
        let u64_at = |address: u64| -> Result<u64, Error> {
            let mut bytes = [0; 8];
            memory.read(address, &mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        };
        let mut changed = vec![0_u64; (self.count as usize).div_ceil(64)];
        for (id, polled) in self.polled.iter_mut().enumerate() {
            let now = value(id as u32);
            if now != *polled {
                let address = self.read_only + u64::from(SYNCPT_VALUES) + id as u64 * 8;
                memory.write(address, &u64::from(now).to_le_bytes())?;
                changed[id / 64] |= 1 << (id % 64);
                *polled = now;
            }
        }
        let mut notify = false;
        for (word, changed) in changed.iter().enumerate() {
            let offset = word as u64 * 8;
            let armed = u64_at(self.read_write + u64::from(SYNCPT_RW_BITS) + offset)?;
            let bits = self.read_only + u64::from(SYNCPT_RO_BITS) + offset;
            if u64_at(bits)? != armed {
                memory.write(bits, &armed.to_le_bytes())?;
                notify = true;
            }
            if armed & changed != 0 {
                notify = true;
            }
        }
        let summary = u64_at(self.read_write + u64::from(SYNCPT_RW_SUMMARY))?;
        memory.write(
            self.read_only + u64::from(SYNCPT_RO_SUMMARY),
            &summary.to_le_bytes(),
        )?;
        Ok(notify)
    }
}

/// The read-only memory of the sync points (Lichii nx2_gsv.h,
/// AttachSyncptMemory): a header of u32 words at the start, the value of
/// each sync point as a u64 at `SYNCPT_VALUES`, a summary word at
/// `SYNCPT_RO_SUMMARY` and bits at `SYNCPT_RO_BITS`. The read-write memory
/// has a summary word at `SYNCPT_RW_SUMMARY` and bits at `SYNCPT_RW_BITS`.
const SYNCPT_VERSION: u32 = 1;
const SYNCPT_VALUES: u32 = 0x40;
const SYNCPT_RO_SUMMARY: u32 = 0x1040;
const SYNCPT_RO_BITS: u32 = 0x1100;
const SYNCPT_RW_SUMMARY: u32 = 0;
const SYNCPT_RW_BITS: u32 = 0x100;
/// The size of the read-only memory that the layout needs, as Lichii checks.
const SYNCPT_RO_SIZE: u64 = 0x2000;
/// The most sync points that fit before the summary: Lichii's limit.
const SYNCPT_MAX: u32 = (0x1000 - SYNCPT_VALUES) / 8;

impl GraphicsSupervisor {
    pub fn new(graphics: Graphics) -> GraphicsSupervisor {
        GraphicsSupervisor {
            graphics,
            ..GraphicsSupervisor::default()
        }
    }

    /// Command 204 (AttachSyncptMemory in Lichii): takes a u32 version and
    /// a u32 count of sync points, and the read-write and the read-only
    /// memory of the sync points as copy handles to transfer memory. As
    /// Lichii (nx2_gsv.h; NX2_NOTES.md, rows 19 and 28), Smac writes the
    /// header into the read-only memory with version 1, a base ID of 0
    /// (Lichii's guess), the count up to `SYNCPT_MAX` and the offsets, and
    /// a value of 0 for each sync point. The reply has two copy handles: the
    /// writable side of an event that the client signals, and the readable
    /// side of an event that the server signals.
    fn command_204(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(_version), Some(count)) = (request.bytes::<4>(0), request.bytes::<4>(4)) else {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 204 with {} bytes of input, not 8",
                request.data.len()
            )));
        };
        let memory = |index: usize| {
            let handle = *request.copy_handles.get(index)?;
            context.transfer_memory(handle)
        };
        let (Some((read_write, _)), Some((read_only_address, size)), 2) =
            (memory(0), memory(1), request.copy_handles.len())
        else {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 204 with copy handles {:x?}, not two transfer memories",
                request.copy_handles
            )));
        };
        if size < SYNCPT_RO_SIZE {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 204 with {size:#x} bytes of read-only memory, \
                 less than {SYNCPT_RO_SIZE:#x}"
            )));
        }
        let count = u32::from_le_bytes(count).min(SYNCPT_MAX);
        let request_event = context.create_event();
        let notify = context.create_event();
        let server = &self.graphics.syncpt_server;
        if !server.attach(read_write, read_only_address, count, notify) {
            return Err(Error::Unsupported(
                "GraphicsSupervisor 204 (AttachSyncptMemory) a second time".to_string(),
            ));
        }
        let header = [
            SYNCPT_VERSION,
            0,
            count,
            SYNCPT_VALUES,
            SYNCPT_RW_SUMMARY,
            SYNCPT_RO_SUMMARY,
            SYNCPT_RW_BITS,
            SYNCPT_RO_BITS,
        ];
        let header: Vec<u8> = header.iter().flat_map(|word| word.to_le_bytes()).collect();
        // The server keeps both transfer memories, which stay locked.
        context.keep_transfer_memory(request.copy_handles[0])?;
        context.keep_transfer_memory(request.copy_handles[1])?;
        let read_only = request.copy_handles[1];
        context.write_transfer_memory(read_only, 0, &header)?;
        context.write_transfer_memory(
            read_only,
            u64::from(SYNCPT_VALUES),
            &vec![0; count as usize * 8],
        )?;
        context.warn(
            "GraphicsSupervisor 204 has no public documentation of its arguments and output; \
             Smac lays out the sync point memory and gives two events, as Lichii does"
                .to_string(),
        );
        // The client signals the request event after it changes its
        // memory; the server polls, as Lichii does, so it does not use it.
        let copy_handles = vec![
            context.writable_event_handle(request_event)?,
            context.event_handle(notify)?,
        ];
        Ok(Reply {
            copy_handles,
            ..Reply::default()
        })
    }

    /// Command 202 (OpenSyncptSession in Lichii): a copy handle to a new
    /// TIPC session of the sync points of the GPU (nx2_gsv.h and
    /// NX2_NOTES.md, row 19).
    fn command_202(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        give_session(
            context,
            "GraphicsSupervisor 202",
            "a sync point session",
            Box::new(SyncptSession {
                graphics: self.graphics.clone(),
                events: BTreeMap::new(),
            }),
        )
    }

    /// Command 991 (CalculateDecoderImagePoolBuffer in Lichii and
    /// Eglantine): takes an image preference of 16 u32s and a u32 count,
    /// and gives the u64 size and the u64 alignment of a pool of decoder
    /// images, as Lichii and Eglantine compute them (nx2_gsv.h,
    /// Nx2CalculateDecoderImageLayout): word 1 of the preference is a code
    /// (1 and 4 NV12, 2 and 5 BGRA8, others RGBA8), word 2 the width less 1
    /// (bits 15:0) and the height less 1 (bits 31:16); rows of 64-byte
    /// aligned pitch, in blocks of 128 rows, then the chroma plane of NV12;
    /// times the count (at least 1); 8 KiB alignment (NX2_NOTES.md row 96).
    fn command_991(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "GraphicsSupervisor 991";
        let layout = DecoderLayout::of(CALL, request)?;
        let count = u64::from(tipc_word(CALL, request, 16)?.max(1));
        let size = layout.size * count;
        const ALIGNMENT: u64 = 64 * 128;
        let mut data = size.to_le_bytes().to_vec();
        data.extend_from_slice(&ALIGNMENT.to_le_bytes());
        undocumented(context, CALL, data)
    }

    /// Command 901 (VideoInitialize in Lichii, a guess): the SDK sends it
    /// first when it starts the video decoder
    /// (nn::codec::video::detail::ipc::Initialize, NX2_NOTES.md row 105).
    /// Lichii and Eglantine (CreateVideoDecoderContext) give success
    /// without output (nx2_gsv.h, Stub).
    fn command_901(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "GraphicsSupervisor 901", Vec::new())
    }

    /// Command 903 (VideoFinalize in Lichii, a guess): the end of the video
    /// decoder that 901 started. Lichii gives success without output
    /// (nx2_gsv.h, Stub).
    fn command_903(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented_from(context, "GraphicsSupervisor 903", Vec::new(), "Lichii")
    }

    /// Command 1003 (DestroyVideoEncoderContext in Eglantine): the end of
    /// 1001. Lichii and Eglantine give StubReplyZeroed, 128 zero bytes.
    fn command_1003(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(
            context,
            "GraphicsSupervisor 1003",
            vec![0; STUB_REPLY_ZEROED_SIZE],
        )
    }

    /// Command 1001: the SDK sends it before 1002, as it sends 901 before
    /// 902 (NX2_NOTES.md row 105). Lichii and Eglantine
    /// (CreateVideoEncoderContext) give success without output (nx2_gsv.h,
    /// Stub).
    fn command_1001(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "GraphicsSupervisor 1001", Vec::new())
    }

    /// Command 1002: a copy handle to a new video session, the creator
    /// session of the video encoder in Lichii and Eglantine (nx2_gsv.h,
    /// OpenVideoSession).
    fn command_1002(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        give_session(
            context,
            "GraphicsSupervisor 1002",
            "a video session",
            Box::new(VideoSession::new(self.graphics.clone())),
        )
    }

    /// Commands 902, 905 and 906 (OpenVideoDecoderSession in Lichii): a
    /// copy handle to a new TIPC session of the video decoder. Lichii and
    /// Eglantine give the same session for the three (nx2_gsv.h,
    /// OpenVideoSession; NX2_NOTES.md row 105).
    fn open_video_session(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        give_session(
            context,
            "GraphicsSupervisor 902, 905 or 906",
            "a video decoder session",
            Box::new(VideoSession::new(self.graphics.clone())),
        )
    }

    /// Command 434 (AttachGpuAddressSpace in Lichii): takes the u32 ID of a
    /// GPU address space from GpuSession 33. Lichii says the session takes
    /// a reference on the address space; it records the ID and does not
    /// use it, and gives success and no output (nx2_gsv.h). Smac gives the
    /// same.
    fn command_434(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if request.bytes::<4>(0).is_none() {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 434 with {} bytes of input, not 4",
                request.data.len()
            )));
        }
        undocumented(context, "GraphicsSupervisor 434", Vec::new())
    }

    /// Command 1510 (CalculateRequirements in Lichii): takes the 0x40-byte
    /// preference of an image and a u32 count, and gives the u64 size and
    /// the u64 alignment of the image (nx2_gsv.h; nx2_image_layout.h,
    /// Nx2CalculateImageLayout and Nx2CalculateNativeImageRequirements). In
    /// the u32 words of the preference, Lichii reads: word 2, the width and
    /// the height, each minus 1, in its low and high 16 bits; word 4, the
    /// log2 of the block height in GOBs; word 5, the pitch in GOBs of 64
    /// bytes; word 6, the format: 1 RGBA8 and 4 RGB10A2 of 4 bytes, 5
    /// RGBA16F of 8 bytes. The size is the pitch times the height rounded up
    /// to the rows of a block, and the alignment is 64 bytes times the rows
    /// of a block, at least 0x1000; for the variant that Lichii has seen,
    /// with a count of 1, words 0 and 3 0, word 1 2 (block linear), word 6
    /// 1, word 7 1 or 2 and the other words 0, it is 0x1000. Smac gives the
    /// same, with a warning. A format outside the three, a block height
    /// above 8 GOBs (log2) and a pitch that is too small for the width or
    /// above 4096 GOBs give an error; Lichii guesses a layout for them.
    fn calculate_requirements(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (preference, count) = image_preference(request, 1510)?;
        let (size, rows) = image_layout(&preference, 1510)?;
        let block_height_log2 = preference[4];
        let seen = count == 1
            && preference[0] == 0
            && preference[1] == 2
            && preference[3] == 0
            && block_height_log2 >= 3
            && preference[6] == 1
            && matches!(preference[7], 1 | 2)
            && preference[8..].iter().all(|&value| value == 0);
        let alignment = if seen {
            IMAGE_ALIGNMENT
        } else {
            (64 * rows).max(IMAGE_ALIGNMENT)
        };
        let data = [size, alignment]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        undocumented(context, "GraphicsSupervisor 1510", data)
    }

    /// Command 111 (CreateNativeMemory in Lichii): takes a u8 mode, whose
    /// meaning Lichii does not know, and a u64 size at offset 4, and gives
    /// the u32 ID of a new native memory of the size. The IDs are 1, 2 and
    /// so on, as Lichii gives (nx2_gsv.h). Smac gives the same, with a
    /// warning.
    fn create_native_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(_mode), Some(size)) = (
            request.bytes::<1>(0),
            request.bytes::<8>(4).map(u64::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 111 with {} bytes of input, not 12",
                request.data.len()
            )));
        };
        let mut native = self.graphics.native.lock();
        native.last_memory += 1;
        let id = native.last_memory;
        native.memories.insert(
            id,
            NativeMemory {
                size,
                address: None,
            },
        );
        drop(native);
        undocumented(context, "GraphicsSupervisor 111", id.to_le_bytes().to_vec())
    }

    /// Command 423 (BindNativeGpuMemory in Lichii): takes the u32 ID of a
    /// native memory, a u64 address and a u64 size at offset 4, the u32
    /// handle of the GPU accessible memory (GpuSession 101) that holds them
    /// at offset 0x14, and a u64 offset in it at offset 0x18. It binds the
    /// native memory to the address; a memory of size 0 gets the size
    /// (nx2_gsv.h, BindNativeGpuMemory and BindMemory). Smac does the same,
    /// with a warning. Lichii makes a native memory for an unknown ID; Smac
    /// gives an error.
    fn bind_native_gpu_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if request.data.len() < 0x20 {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 423 with {} bytes of input, less than 0x20",
                request.data.len()
            )));
        }
        self.bind_native_memory("GraphicsSupervisor 423", context, request)
    }

    /// Command 112 (DestroyNativeMemory in Lichii and Eglantine): takes the
    /// u32 ID of a native memory (command 111) and forgets it (nx2_gsv.h,
    /// DestroyNativeMemory, which also unmaps the decoder images in it; the
    /// null GPU maps none).
    fn command_112(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "GraphicsSupervisor 112";
        let id = tipc_word(CALL, request, 0)?;
        if self.graphics.native.lock().memories.remove(&id).is_none() {
            return Err(Error::Unsupported(format!(
                "{CALL} with the unknown native memory {id}"
            )));
        }
        undocumented(context, CALL, Vec::new())
    }

    /// Command 114 (BindNativeMemory in Lichii, CreateNativeMemoryBlock in
    /// Eglantine): as command 423, without the GPU accessible memory
    /// (nx2_gsv.h, BindNativeMemory).
    fn command_114(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        self.bind_native_memory("GraphicsSupervisor 114", context, request)
    }

    /// Binds the native memory of the u32 ID at offset 0 to the u64 address
    /// at offset 4, with the u64 size at offset 12 if the memory has none
    /// (Lichii nx2_gsv.h, BindMemory).
    fn bind_native_memory(
        &mut self,
        call: &str,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(id), Some(address), Some(size)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<8>(4).map(u64::from_le_bytes),
            request.bytes::<8>(12).map(u64::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "{call} with {} bytes of input",
                request.data.len()
            )));
        };
        let mut native = self.graphics.native.lock();
        let memory = native.memories.get_mut(&id).ok_or_else(|| {
            Error::Unsupported(format!("{call} with the unknown native memory {id}"))
        })?;
        memory.address = Some(address);
        if memory.size == 0 {
            memory.size = size;
        }
        drop(native);
        undocumented(context, call, Vec::new())
    }

    /// Command 429 (CreateNativeImage in Lichii): takes the preference of an
    /// image and a u32 count, as command 1510, and the u32 ID of a native
    /// memory at offset 0x44, and gives the u32 ID of a pool of the count of
    /// images, with a count of 0 as 1. The next IDs stay free: the ID plus i
    /// names image i of the pool. The first ID is 1 (nx2_gsv.h). Smac gives
    /// the same, with a warning; an unknown native memory gives an error.
    fn create_native_image(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (preference, count) = image_preference(request, 429)?;
        let (size, _) = image_layout(&preference, 429)?;
        let memory = request
            .bytes::<4>(0x44)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "GraphicsSupervisor 429 with {} bytes of input, not 0x48",
                    request.data.len()
                ))
            })?;
        let mut native = self.graphics.native.lock();
        if !native.memories.contains_key(&memory) {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 429 with the unknown native memory {memory}"
            )));
        }
        let id = native.next_image.max(1);
        native.next_image = id.checked_add(count.max(1)).ok_or_else(|| {
            Error::Unsupported(format!(
                "GraphicsSupervisor 429 with {count} images, more than the IDs after {id}"
            ))
        })?;
        native.pools.insert(
            id,
            NativePool {
                memory,
                size,
                count: count.max(1),
            },
        );
        drop(native);
        undocumented(context, "GraphicsSupervisor 429", id.to_le_bytes().to_vec())
    }

    /// Command 911 (CreateDecoderImage in Lichii, InitializeDecoderImagePool
    /// in Eglantine): takes the preference of
    /// a decoder image (16 u32s, as command 991), a u32 count at 0x40 and
    /// the u32 ID of a native memory at 0x44, and gives the u32 ID of the
    /// first of `count` decoder images, whose IDs follow it (nx2_gsv.h).
    /// The null GPU draws nothing, so Smac keeps only the IDs, as for
    /// command 429.
    fn command_911(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "GraphicsSupervisor 911";
        let layout = DecoderLayout::of(CALL, request)?;
        let count = tipc_word(CALL, request, 16)?.max(1);
        let memory = tipc_word(CALL, request, 17)?;
        let mut native = self.graphics.native.lock();
        if !native.memories.contains_key(&memory) {
            return Err(Error::Unsupported(format!(
                "{CALL} with the unknown native memory {memory}"
            )));
        }
        let id = native.next_image.max(1);
        native.next_image = id.checked_add(count).ok_or_else(|| {
            Error::Unsupported(format!(
                "{CALL} with {count} images, more than the IDs after {id}"
            ))
        })?;
        for index in 0..count {
            let offset = layout.size * u64::from(index);
            native
                .decoder_images
                .insert(id + index, DecoderImage { layout, offset });
        }
        drop(native);
        undocumented(context, CALL, id.to_le_bytes().to_vec())
    }

    /// Command 912 (DestroyDecoderImage in Lichii, FinalizeDecoderImagePool
    /// in Eglantine): takes the u32 ID of a decoder image and forgets it
    /// (nx2_gsv.h, DestroyNativeImage).
    fn command_912(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "GraphicsSupervisor 912";
        let id = tipc_word(CALL, request, 0)?;
        if self
            .graphics
            .native
            .lock()
            .decoder_images
            .remove(&id)
            .is_none()
        {
            return Err(Error::Unsupported(format!(
                "{CALL} with the unknown decoder image {id}"
            )));
        }
        undocumented(context, CALL, Vec::new())
    }

    /// Command 961 (GetCpuUserImageDescriptor in Lichii and Eglantine): takes
    /// the u32 ID of a
    /// decoder image, and gives the 128-byte CpuUserImageDescriptor with
    /// which the SDK copies the image out (nx2_gsv.h): the kind at 0 (8
    /// RGBA, 9 BGRA, 10 NV12), the offset of the plane in the native memory
    /// at 8 and its pitch at 0x10, and for NV12 those of the chroma plane at
    /// 0x18 and 0x20. Lichii and Eglantine give zeros for an image that is
    /// not a decoder image; Smac gives an error.
    fn command_961(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "GraphicsSupervisor 961";
        let id = tipc_word(CALL, request, 0)?;
        let image = self
            .graphics
            .native
            .lock()
            .decoder_images
            .get(&id)
            .copied()
            .ok_or_else(|| {
                Error::Unsupported(format!("{CALL} with the unknown decoder image {id}"))
            })?;
        let layout = image.layout;
        let mut words = [0u32; 32];
        words[0] = if layout.nv12 {
            0xa
        } else if layout.bgra {
            0x9
        } else {
            0x8
        };
        words[2] = image.offset as u32;
        words[4] = layout.pitch as u32;
        if layout.nv12 {
            words[6] = (image.offset + layout.chroma_offset) as u32;
            words[8] = layout.pitch as u32;
        }
        let data = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        undocumented(context, CALL, data)
    }

    /// Command 315 (CreateNativeWindowAliasImagePool in Lichii): takes the
    /// u32 ID of a native image pool (command 429) and a u32 count, and
    /// marks the pool as a pool of window images; Lichii uses the mark to
    /// present the images (nx2_gsv.h, ConfigureWindowImagePool). The null
    /// GPU presents no picture, so Smac keeps no mark. It gives success and
    /// no output, with a warning, and an error for an ID that command 429
    /// did not give; Lichii ignores such an ID.
    fn create_window_image_pool(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(id), Some(_count)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<4>(4),
        ) else {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 315 with {} bytes of input, not 8",
                request.data.len()
            )));
        };
        if id == 0 || id >= self.graphics.native.lock().next_image {
            return Err(Error::Unsupported(format!(
                "GraphicsSupervisor 315 with the unknown native image {id}"
            )));
        }
        undocumented(context, "GraphicsSupervisor 315", Vec::new())
    }

    /// Command 435 (CalculateNativeImageSize in Lichii): takes the
    /// preference of an image and a u32 count, as command 1510, and gives
    /// the u64 size of the count of images, with a count of 0 as 1
    /// (nx2_gsv.h). Smac gives the same, with a warning.
    fn calculate_image_size(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (preference, count) = image_preference(request, 435)?;
        let (size, _) = image_layout(&preference, 435)?;
        let total = size.checked_mul(u64::from(count.max(1))).ok_or_else(|| {
            Error::Unsupported(format!(
                "GraphicsSupervisor 435 with {count} images of {size:#x} bytes, more than 64 bits"
            ))
        })?;
        undocumented(
            context,
            "GraphicsSupervisor 435",
            total.to_le_bytes().to_vec(),
        )
    }

    /// Command 497 (OpenGpuSession in Lichii): takes a u64 and gives a copy
    /// handle to a new TIPC session of the GPU (nx2_gsv.h,
    /// INx2GpuSession).
    fn command_497(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        u64_input(request, "GraphicsSupervisor 497")?;
        give_session(
            context,
            "GraphicsSupervisor 497",
            "a GPU session",
            Box::new(GpuSession::new(self.graphics.gpu_mappings.clone())),
        )
    }

    /// Command 305 (OpenViSession in Lichii): takes a u64 and gives a copy
    /// handle to a new TIPC session of vi2, the display service of the
    /// Switch 2 (nx2_gsv.h, INx2Vi2Session).
    fn command_305(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        u64_input(request, "GraphicsSupervisor 305")?;
        give_session(
            context,
            "GraphicsSupervisor 305",
            "a vi2 session",
            Box::new(Vi2Session::new(
                self.graphics.vsync.clone(),
                self.graphics.native.clone(),
                self.graphics.screen.clone(),
            )),
        )
    }

    /// Command 1402 (OpenNvsrvSession in Lichii): a copy handle to a new
    /// session of nvsrv, the NVIDIA driver server, which takes the
    /// commands of nvdrv (INvDrvServices). Lichii serves it with its nvdrv,
    /// ready for the process with no Initialize command (nx2_gsv.h and
    /// NX2_NOTES.md, row 23). Smac gives an nvdrv session that shares the
    /// nvmap objects of nvdrv; its Open needs no Initialize.
    fn command_1402(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        give_session(
            context,
            "GraphicsSupervisor 1402",
            "an nvdrv session",
            Box::new(nvdrv::session(&self.graphics)),
        )
    }

    /// Commands 4 and 101: Lichii gives success and no output (nx2_gsv.h,
    /// INx2GraphicsSystemSession::Stub), and calls 4 Boot as a guess.
    fn no_output(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("GraphicsSupervisor {}", request.command);
        undocumented(context, &call, Vec::new())
    }

    /// The permission checks (201, 301, 401 to 403, 1101, 1102 and 1501 to
    /// 1503): Lichii says that each tests one bit of the permissions of the
    /// session and fails when the bit is clear, and that programs ask only
    /// for what they have. Lichii grants all of them: success and no output
    /// (nx2_gsv.h, CheckPermission).
    fn check_permission(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let call = format!("GraphicsSupervisor permission check {}", request.command);
        undocumented(context, &call, Vec::new())
    }

    /// Command 115 (QueryGrantedFeatures in Lichii): takes a u64 of feature
    /// bits and gives the bits that the session grants. Lichii grants all
    /// of them, so it gives the input back (nx2_gsv.h).
    fn command_115(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let features = request.bytes::<8>(0).ok_or_else(|| {
            Error::Unsupported(format!(
                "GraphicsSupervisor 115 with {} bytes of input, not 8",
                request.data.len()
            ))
        })?;
        undocumented(context, "GraphicsSupervisor 115", features.to_vec())
    }

    /// Command 126 (GetSessionFlag in Lichii): Lichii gives a u32 of 0,
    /// "one bit of the session's state (meaning unknown); clear"
    /// (nx2_gsv.h).
    fn command_126(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "GraphicsSupervisor 126", vec![0; 4])
    }

    /// Command 11 (RegisterClientHandle in Lichii): a handle of the client
    /// in the request. Lichii gives success and no output once (nx2_gsv.h).
    /// It gives its generic ResultUnknown for a second call, which is no
    /// Horizon Result code, so a second call is an error that says so.
    fn command_11(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        if std::mem::replace(&mut self.client_handle_registered, true) {
            return Err(Error::Unsupported(
                "GraphicsSupervisor 11 (RegisterClientHandle) a second time".to_string(),
            ));
        }
        undocumented(context, "GraphicsSupervisor 11", Vec::new())
    }
}

impl Service for GraphicsSupervisor {
    const NAME: &'static str = "GraphicsSupervisor";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 4,
            name: "Boot (Lichii's guess)",
            handler: GraphicsSupervisor::no_output,
        },
        Command {
            id: 11,
            name: "RegisterClientHandle (Lichii's name)",
            handler: GraphicsSupervisor::command_11,
        },
        Command {
            id: 101,
            name: "Unknown101",
            handler: GraphicsSupervisor::no_output,
        },
        Command {
            id: 112,
            name: "DestroyNativeMemory (Lichii's name)",
            handler: GraphicsSupervisor::command_112,
        },
        Command {
            id: 114,
            name: "BindNativeMemory (Lichii's name)",
            handler: GraphicsSupervisor::command_114,
        },
        Command {
            id: 202,
            name: "OpenSyncptSession (Lichii's name)",
            handler: GraphicsSupervisor::command_202,
        },
        Command {
            id: 911,
            name: "CreateDecoderImage (Lichii's name)",
            handler: GraphicsSupervisor::command_911,
        },
        Command {
            id: 912,
            name: "DestroyDecoderImage (Lichii's name)",
            handler: GraphicsSupervisor::command_912,
        },
        Command {
            id: 961,
            name: "GetCpuImageDescriptor (Lichii's name)",
            handler: GraphicsSupervisor::command_961,
        },
        Command {
            id: 991,
            name: "CalculateDecoderImagePoolBuffer (Lichii's name)",
            handler: GraphicsSupervisor::command_991,
        },
        Command {
            id: 901,
            name: "VideoInitialize (Lichii's guess)",
            handler: GraphicsSupervisor::command_901,
        },
        Command {
            id: 902,
            name: "OpenVideoDecoderSession (Lichii's guess)",
            handler: GraphicsSupervisor::open_video_session,
        },
        Command {
            id: 903,
            name: "VideoFinalize (Lichii's guess)",
            handler: GraphicsSupervisor::command_903,
        },
        Command {
            id: 905,
            name: "OpenVideoDecoderSessionWithFlag (Lichii's name)",
            handler: GraphicsSupervisor::open_video_session,
        },
        Command {
            id: 906,
            name: "OpenVideoDecoderSessionWithVersion (Lichii's name)",
            handler: GraphicsSupervisor::open_video_session,
        },
        Command {
            id: 1001,
            name: "Unknown1001",
            handler: GraphicsSupervisor::command_1001,
        },
        Command {
            id: 1002,
            name: "Unknown1002",
            handler: GraphicsSupervisor::command_1002,
        },
        Command {
            id: 1003,
            name: "DestroyVideoEncoderContext (Eglantine's name)",
            handler: GraphicsSupervisor::command_1003,
        },
        Command {
            id: 204,
            name: "AttachSyncptMemory (Lichii's name)",
            handler: GraphicsSupervisor::command_204,
        },
        Command {
            id: 305,
            name: "OpenViSession (Lichii's name)",
            handler: GraphicsSupervisor::command_305,
        },
        Command {
            id: 434,
            name: "AttachGpuAddressSpace (Lichii's name)",
            handler: GraphicsSupervisor::command_434,
        },
        Command {
            id: 111,
            name: "CreateNativeMemory (Lichii's name)",
            handler: GraphicsSupervisor::create_native_memory,
        },
        Command {
            id: 423,
            name: "BindNativeGpuMemory (Lichii's name)",
            handler: GraphicsSupervisor::bind_native_gpu_memory,
        },
        Command {
            id: 315,
            name: "CreateNativeWindowAliasImagePool (Lichii's name)",
            handler: GraphicsSupervisor::create_window_image_pool,
        },
        Command {
            id: 429,
            name: "CreateNativeImage (Lichii's name)",
            handler: GraphicsSupervisor::create_native_image,
        },
        Command {
            id: 435,
            name: "CalculateNativeImageSize (Lichii's name)",
            handler: GraphicsSupervisor::calculate_image_size,
        },
        Command {
            id: 497,
            name: "OpenGpuSession (Lichii's name)",
            handler: GraphicsSupervisor::command_497,
        },
        Command {
            id: 1510,
            name: "CalculateRequirements (Lichii's name)",
            handler: GraphicsSupervisor::calculate_requirements,
        },
        Command {
            id: 1402,
            name: "OpenNvsrvSession (Lichii's name)",
            handler: GraphicsSupervisor::command_1402,
        },
        Command {
            id: 115,
            name: "QueryGrantedFeatures (Lichii's name)",
            handler: GraphicsSupervisor::command_115,
        },
        Command {
            id: 126,
            name: "GetSessionFlag (Lichii's name)",
            handler: GraphicsSupervisor::command_126,
        },
        Command {
            id: 201,
            name: "CheckPermission201 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 301,
            name: "CheckPermission301 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 401,
            name: "CheckPermission401 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 402,
            name: "CheckPermission402 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 403,
            name: "CheckPermission403 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1101,
            name: "CheckPermission1101 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1102,
            name: "CheckPermission1102 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1501,
            name: "CheckPermission1501 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1502,
            name: "CheckPermission1502 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
        Command {
            id: 1503,
            name: "CheckPermission1503 (Lichii's name)",
            handler: GraphicsSupervisor::check_permission,
        },
    ];
    const TIPC: bool = true;
}

/// The u64 at the start of the input of `request`, a request of `call`.
fn u64_input(request: &Request, call: &str) -> Result<u64, Error> {
    request
        .bytes::<8>(0)
        .map(u64::from_le_bytes)
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "{call} with {} bytes of input, not 8",
                request.data.len()
            ))
        })
}

/// A reply with a copy handle to a new session to `object`, for `call`,
/// which has no public documentation, with a warning that Smac gives
/// `what`, as Lichii does.
fn give_session(
    context: &mut dyn Context,
    call: &str,
    what: &str,
    object: Box<dyn crate::service::Session>,
) -> Result<Reply, Error> {
    context.warn(format!(
        "{call} has no public documentation of its arguments and output; \
         Smac gives {what}, as Lichii does"
    ));
    let handle = context.open_session(object)?;
    Ok(Reply {
        copy_handles: vec![handle],
        ..Reply::default()
    })
}

/// Input word `index` of a TIPC request of `call` without buffers: TIPC
/// word `index + 2` in Lichii's numbering.
fn tipc_word(call: &str, request: &Request, index: usize) -> Result<u32, Error> {
    request
        .bytes::<4>(index * 4)
        .map(u32::from_le_bytes)
        .ok_or_else(|| {
            Error::Unsupported(format!("{call} with {} bytes of input", request.data.len()))
        })
}

/// The handshake of the TIPC sessions of the Switch 2 graphics (command 0):
/// a u64 token, which the reply gives back. Lichii says that newer SDKs
/// send it first and stop unless the reply has the token (nx2_gsv.h,
/// TipcHandshake; NX2_NOTES.md, row 43).
fn handshake(context: &mut dyn Context, request: &Request, session: &str) -> Result<Reply, Error> {
    let token = request.bytes::<8>(0).ok_or_else(|| {
        Error::Unsupported(format!(
            "{session} handshake with {} bytes of input, not 8",
            request.data.len()
        ))
    })?;
    undocumented(context, &format!("{session} 0 (handshake)"), token.to_vec())
}

/// The TIPC session of the sync points of the GPU, from GraphicsSupervisor
/// 202. Its commands have no public documentation; Lichii describes them
/// (nx2_gsv.h, INx2SyncptSession).
pub struct SyncptSession {
    graphics: Graphics,
    /// The event of each slot, which its first use creates.
    events: BTreeMap<u32, EventId>,
}

/// The number of sync points that Lichii gives (GetCount, "returning 32").
const SYNCPT_COUNT: u32 = 32;

impl SyncptSession {
    fn handshake(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        handshake(context, request, "SyncptSession")
    }

    /// Command 1 (GetCount in Lichii, a guess): a u32 count. NX2_NOTES.md
    /// (row 19) says the SDK needs it below 0x400; Lichii gives 32.
    fn get_count(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(
            context,
            "SyncptSession 1",
            SYNCPT_COUNT.to_le_bytes().to_vec(),
        )
    }

    /// The event of `slot`.
    fn slot_event(&mut self, context: &mut dyn Context, slot: u32) -> EventId {
        *self
            .events
            .entry(slot)
            .or_insert_with(|| context.create_event())
    }

    /// Command 22 (GetSlotEvent in Lichii, a guess): takes a u32 slot, and
    /// gives a copy handle to the event of the slot, which NVN waits for
    /// (nx2_gsv.h, INx2SyncptSession; Eglantine gives the same).
    fn command_22(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let slot = tipc_word("SyncptSession 22", request, 0)?;
        let event = self.slot_event(context, slot);
        context.warn(
            "SyncptSession 22 has no public documentation of its arguments and output; Smac \
             gives the event of the slot, as Lichii and Eglantine do"
                .to_string(),
        );
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// Command 201 (RequestSlotEvent in Lichii, a guess): takes a u32
    /// slot, a u32 counter (the bitwise NOT of a sync point), a u64 value
    /// and a u32 mode. It clears the event of the slot, and the GPU task
    /// signals it once the sync point reaches the low 32 bits of the value,
    /// as Lichii and Eglantine do for both modes (nx2_gsv.h,
    /// RequestSlotEvent). A sync point that Smac does not have signals it
    /// at once, as in both.
    fn command_201(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "SyncptSession 201";
        let slot = tipc_word(CALL, request, 0)?;
        let syncpoint = !tipc_word(CALL, request, 1)?;
        let value = tipc_word(CALL, request, 2)?;
        let event = self.slot_event(context, slot);
        context.warn(format!(
            "{CALL} has no public documentation of its arguments and output; Smac signals the \
             event of the slot when the sync point reaches the value, as Lichii and Eglantine do"
        ));
        let mut waits = self.graphics.slot_waits.lock();
        waits.retain(|wait| wait.event != event);
        context.clear_event(event);
        if syncpoint as usize >= SYNCPOINT_COUNT
            || self.graphics.syncpoints.reached(syncpoint, value)
        {
            context.signal_event(event);
        } else {
            waits.push(SlotWait {
                event,
                syncpoint,
                value,
            });
        }
        Ok(Reply::default())
    }

    /// Command 202 (CancelSlotEvent in Lichii, a guess): takes a u32 slot,
    /// ends its request, and signals its event, as Lichii and Eglantine do:
    /// the SDK waits for the event after a cancel (nx2_gsv.h,
    /// CancelSlotEvent).
    fn command_202(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "SyncptSession 202";
        let slot = tipc_word(CALL, request, 0)?;
        let event = self.slot_event(context, slot);
        context.warn(format!(
            "{CALL} has no public documentation of its arguments and output; Smac ends the \
             request of the slot and signals its event, as Lichii and Eglantine do"
        ));
        self.graphics
            .slot_waits
            .lock()
            .retain(|wait| wait.event != event);
        context.signal_event(event);
        Ok(Reply::default())
    }

    /// Command 21: Lichii gives its zeroed reply, for "firmware commands
    /// without a known meaning" (nx2_gsv.h, INx2SyncptSession).
    fn command_21(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "SyncptSession 21", vec![0; STUB_REPLY_ZEROED_SIZE])
    }
}

impl Service for SyncptSession {
    const NAME: &'static str = "SyncptSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Handshake (Lichii's name)",
            handler: SyncptSession::handshake,
        },
        Command {
            id: 1,
            name: "GetCount (Lichii's guess)",
            handler: SyncptSession::get_count,
        },
        Command {
            id: 21,
            name: "Unknown21",
            handler: SyncptSession::command_21,
        },
        Command {
            id: 22,
            name: "GetSlotEvent (Lichii's guess)",
            handler: SyncptSession::command_22,
        },
        Command {
            id: 201,
            name: "RequestSlotEvent (Lichii's guess)",
            handler: SyncptSession::command_201,
        },
        Command {
            id: 202,
            name: "CancelSlotEvent (Lichii's guess)",
            handler: SyncptSession::command_202,
        },
    ];
    const TIPC: bool = true;
}

/// A TIPC session of the video decoder, from GraphicsSupervisor 902, 905,
/// 906 or 1002, or from command 1 of another video session. Its commands
/// have no public documentation; Lichii and Eglantine describe them
/// (nx2_gsv.h, INx2VideoSession), and Smac follows the word layouts of
/// Eglantine. Smac decodes no video: each input gives at once a frame with
/// no picture, which goes to the next output image that the client hands
/// out, and the image keeps its contents. One sync point counts the frames:
/// each image that the client hands out gets the next fence value, which
/// completes when a frame goes into the image, as in Lichii and Eglantine
/// (HandOut).
pub struct VideoSession {
    graphics: Graphics,
    /// The event that tells the client that the decoder takes input.
    event: Option<EventId>,
    /// The size of the frames, from Configure.
    width: u32,
    height: u32,
    /// The sync point of the frames, which the first image allocates.
    syncpoint: Option<u32>,
    /// The output images that the client handed out, which wait for frames.
    free: VecDeque<u32>,
    /// The frames that wait for an image: their presentation times in
    /// microseconds, and true for the end of the stream.
    decoded: VecDeque<(u64, bool)>,
    /// The finished outputs, which command 213 gives in order.
    outputs: VecDeque<[u32; 16]>,
    /// The number of inputs.
    submitted: u64,
}

impl VideoSession {
    fn new(graphics: Graphics) -> VideoSession {
        VideoSession {
            graphics,
            event: None,
            width: 0,
            height: 0,
            syncpoint: None,
            free: VecDeque::new(),
            decoded: VecDeque::new(),
            outputs: VecDeque::new(),
            submitted: 0,
        }
    }

    /// Command 1 (CreateVideoDecoderService in Lichii): a copy handle to a
    /// new video session.
    fn command_1(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        give_session(
            context,
            "VideoSession 1",
            "a video decoder service session",
            Box::new(VideoSession::new(self.graphics.clone())),
        )
    }

    /// Puts the frames that wait into the images that wait, in order, and
    /// completes the fence of each image.
    fn fill(&mut self) {
        let Some(syncpoint) = self.syncpoint else {
            return;
        };
        while !self.free.is_empty() && !self.decoded.is_empty() {
            let image = self.free.pop_front().unwrap();
            let (pts, end) = self.decoded.pop_front().unwrap();
            // Eglantine GetOutputInfo: the image, the width and the height
            // twice, 0, the time in nanoseconds, the end flag, then zeros.
            let pts = pts.wrapping_mul(1000);
            let mut words = [0; 16];
            words[..9].copy_from_slice(&[
                image,
                self.width,
                self.height,
                self.width,
                self.height,
                0,
                pts as u32,
                (pts >> 32) as u32,
                u32::from(end),
            ]);
            self.outputs.push_back(words);
            self.graphics.syncpoints.complete(syncpoint, 1);
        }
    }

    /// Completes the fences of all images that wait, with no frames
    /// (Eglantine CompleteHandedFences).
    fn complete_handed_fences(&mut self) {
        if let Some(syncpoint) = self.syncpoint {
            let waiting = self.free.len() as u32;
            self.free.clear();
            self.graphics.syncpoints.complete(syncpoint, waiting);
        }
    }

    /// Hands out the output image of `call` for the next frame, and gives
    /// the NativeSyncHandle words of its fence: the bitwise NOT of the sync
    /// point, 0, the value and 0 (Eglantine HandOut).
    fn hand_out(&mut self, call: &str, request: &Request) -> Result<Reply, Error> {
        let image = tipc_word(call, request, 0)?;
        let syncpoint = match self.syncpoint {
            Some(syncpoint) => syncpoint,
            None => {
                let syncpoint = self.graphics.syncpoints.allocate().ok_or_else(|| {
                    Error::Unsupported(format!("{call} with all sync points in use"))
                })?;
                self.syncpoint = Some(syncpoint);
                syncpoint
            }
        };
        let value = self.graphics.syncpoints.submit(syncpoint, 1);
        self.free.retain(|&free| free != image);
        self.free.push_back(image);
        self.fill();
        let mut data = Vec::new();
        for word in [!syncpoint, 0, value, 0] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// Warns that `call` has no public documentation, and that Smac does
    /// `what`.
    fn warn(context: &mut dyn Context, call: &str, what: &str) {
        context.warn(format!(
            "{call} has no public documentation of its arguments and output; Smac {what}, as \
             Lichii and Eglantine do"
        ));
    }

    /// Command 3 (GetEvent in Lichii): a copy handle to the event that
    /// tells the client that the decoder takes input. The decoder of Smac
    /// always takes input, so the event is signaled now and after each
    /// input (Eglantine signals it every 4 ms while there is room).
    fn command_3(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Self::warn(context, "VideoSession 3", "gives the input event, signaled");
        let event = *self.event.get_or_insert_with(|| context.create_event());
        context.signal_event(event);
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// Commands 6 (Start), 8 (Flush) and 207 (Stop). Flush and Stop drop the
    /// frames that wait for images; Stop also completes the fences of the
    /// images that wait, as Eglantine does (Flush).
    fn control(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("VideoSession {}", request.command);
        Self::warn(context, &call, "starts, flushes or stops the decoder");
        if request.command != 6 {
            self.decoded.clear();
        }
        if request.command == 207 {
            self.complete_handed_fences();
        }
        if let Some(event) = self.event {
            context.signal_event(event);
        }
        Ok(Reply::default())
    }

    /// Command 101 (Configure in Lichii): takes the name of the codec in a
    /// buffer, then the u32 width, height and frame rate. Smac keeps the
    /// size.
    fn command_101(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "VideoSession 101";
        Self::warn(context, CALL, "keeps the size of the frames");
        self.width = tipc_word(CALL, request, 0)?;
        self.height = tipc_word(CALL, request, 1)?;
        Ok(Reply::default())
    }

    /// Commands 109 and 400 (SubmitInputBuffer in Lichii): take the
    /// compressed frame in a buffer, then the u64 presentation time in
    /// microseconds and an end flag in the low byte of the next word
    /// (Eglantine SubmitInput), and give the u64 count of inputs. Each
    /// input gives a frame with no picture.
    fn submit(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("VideoSession {}", request.command);
        Self::warn(
            context,
            &call,
            "takes the input and gives a frame with no picture",
        );
        let pts = u64::from(tipc_word(&call, request, 0)?)
            | u64::from(tipc_word(&call, request, 1)?) << 32;
        let end = tipc_word(&call, request, 2)? & 0xff != 0;
        self.decoded.push_back((pts, end));
        self.fill();
        self.submitted += 1;
        if let Some(event) = self.event {
            context.signal_event(event);
        }
        Ok(Reply {
            data: self.submitted.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// Command 115 (Finalize in Lichii): completes the fences of the images
    /// that wait (Eglantine Finalize).
    fn command_115(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Self::warn(
            context,
            "VideoSession 115",
            "completes the fences of the images",
        );
        self.complete_handed_fences();
        Ok(Reply::default())
    }

    /// Command 212 (UnregisterBuffer in Lichii): takes a u32 image, which no
    /// longer waits for a frame.
    fn command_212(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        const CALL: &str = "VideoSession 212";
        Self::warn(context, CALL, "forgets the image");
        let image = tipc_word(CALL, request, 0)?;
        self.free.retain(|&free| free != image);
        Ok(Reply::default())
    }

    /// Command 213 (GetOutputInfo in Lichii): the next finished output, 16
    /// words, or the Result 0x1c286f that the client's acquire uses for an
    /// empty ring, as Eglantine gives it.
    fn command_213(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Self::warn(context, "VideoSession 213", "gives the next frame");
        const RESULT_NO_OUTPUT: u32 = 0x1c286f;
        let Some(words) = self.outputs.pop_front() else {
            return Ok(Reply::with_result(RESULT_NO_OUTPUT));
        };
        let mut data = Vec::new();
        for word in words {
            data.extend_from_slice(&word.to_le_bytes());
        }
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// Commands 311 (RegisterBuffer in Lichii) and 314 (ReleaseBuffer):
    /// take a u32 image (314 also the fence of the client's last use, which
    /// the null GPU has completed), and hand it out for the next frame.
    fn image(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("VideoSession {}", request.command);
        Self::warn(context, &call, "hands out the image for the next frame");
        self.hand_out(&call, request)
    }
}

impl VideoSession {
    /// Commands 200, 201, 202 and 210 (initializations in Lichii and
    /// Eglantine): success without output (nx2_gsv.h, Succeed).
    fn initialize(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        undocumented(
            context,
            &format!("VideoSession {}", request.command),
            Vec::new(),
        )
    }
}

/// An initialization command of the video session, `id` and `name`.
const fn video_initialize(id: u32, name: &'static str) -> Command<VideoSession> {
    Command {
        id,
        name,
        handler: VideoSession::initialize,
    }
}

impl Service for VideoSession {
    const NAME: &'static str = "VideoSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "CreateVideoDecoderService (Lichii's name)",
            handler: VideoSession::command_1,
        },
        video_initialize(200, "Initialize (Lichii's name)"),
        video_initialize(201, "InitializeWithFlag (Lichii's name)"),
        video_initialize(202, "InitializeWithFlagAndValue (Lichii's name)"),
        video_initialize(210, "Unknown210"),
        Command {
            id: 3,
            name: "GetEvent (Lichii's name)",
            handler: VideoSession::command_3,
        },
        Command {
            id: 6,
            name: "Start (Lichii's name)",
            handler: VideoSession::control,
        },
        Command {
            id: 8,
            name: "Flush (Lichii's name)",
            handler: VideoSession::control,
        },
        Command {
            id: 101,
            name: "Configure (Lichii's name)",
            handler: VideoSession::command_101,
        },
        Command {
            id: 109,
            name: "SubmitInputBuffer (Lichii's name)",
            handler: VideoSession::submit,
        },
        Command {
            id: 115,
            name: "Finalize (Lichii's name)",
            handler: VideoSession::command_115,
        },
        Command {
            id: 207,
            name: "Stop (Lichii's name)",
            handler: VideoSession::control,
        },
        Command {
            id: 212,
            name: "UnregisterBuffer (Lichii's name)",
            handler: VideoSession::command_212,
        },
        Command {
            id: 213,
            name: "GetOutputInfo (Lichii's name)",
            handler: VideoSession::command_213,
        },
        Command {
            id: 311,
            name: "RegisterBuffer (Lichii's name)",
            handler: VideoSession::image,
        },
        Command {
            id: 314,
            name: "ReleaseBuffer (Lichii's name)",
            handler: VideoSession::image,
        },
        Command {
            id: 400,
            name: "SubmitInputBufferWithInfo (Lichii's name)",
            handler: VideoSession::submit,
        },
    ];
    const TIPC: bool = true;
}

/// The size of a request of GpuSession 216 (Lichii nx2_gsv.h,
/// SparseMapRequest).
const SPARSE_MAP_REQUEST_SIZE: usize = 0x28;

/// The size of the GPU accessible memory that holds the semaphores of a
/// queue: two pages (Lichii nx2_gsv.h, SubRegisterMemory).
const SEMAPHORE_REGION_SIZE: u64 = 0x2000;

/// The TIPC session of the GPU, from GraphicsSupervisor 497. Its commands
/// have no public documentation; Lichii describes them (nx2_gsv.h,
/// INx2GpuSession).
#[derive(Clone, Default)]
pub struct GpuSession {
    /// The state that the session shares with its second session (command
    /// 22).
    state: Arc<Mutex<GpuState>>,
    /// The mappings of GPU addresses, which the GPU uses.
    mappings: GpuMappings,
}

#[derive(Default)]
struct GpuState {
    /// The event of each ID, which the first use creates.
    events: [Option<EventId>; GPU_IDS as usize],
    /// The IDs of the graphics devices of command 41.
    devices: BTreeSet<u32>,
    /// The GPU accessible memory of command 101, by handle: its address
    /// and size.
    memory: BTreeMap<u32, (u64, u64)>,
    /// The number of handles that command 101 gave.
    memory_handles: u32,
}

/// The GPU virtual addresses that Lichii gives to programs for their
/// allocations (video_core/nx2.h, Nx2GpuVaStart and Nx2GpuVaEnd).
const GPU_VA_START: u64 = 0x800_0000;
const GPU_VA_END: u64 = 0xc0_0000_0000;

/// The kind of the GPU virtual address range that Lichii gives with
/// command 203 (nx2_gsv.h, GetVaRange; it says a kind is below 5, and 0 is
/// none).
const GPU_VA_KIND: u64 = 1;

/// The 16 u32 words of the preference of an image and the u32 count of a
/// request of GraphicsSupervisor `command`.
fn image_preference(request: &Request, command: u32) -> Result<(Vec<u32>, u32), Error> {
    let word = |index: usize| request.bytes::<4>(index * 4).map(u32::from_le_bytes);
    let Some(count) = word(16) else {
        return Err(Error::Unsupported(format!(
            "GraphicsSupervisor {command} with {} bytes of input, not 0x44",
            request.data.len()
        )));
    };
    Ok(((0..16).map(|index| word(index).unwrap()).collect(), count))
}

/// The size of the image of `preference` and the rows of its blocks, as
/// Lichii computes them (nx2_image_layout.h, Nx2CalculateImageLayout); see
/// `GraphicsSupervisor::calculate_requirements`. A layout that Lichii
/// guesses gives an error, for `command`.
fn image_layout(preference: &[u32], command: u32) -> Result<(u64, u64), Error> {
    let width = u64::from(preference[2] & 0xffff) + 1;
    let height = u64::from(preference[2] >> 16) + 1;
    let block_height_log2 = preference[4];
    let pitch = u64::from(preference[5]) * 64;
    let bytes_per_pixel = match preference[6] {
        1 | 4 => 4,
        5 => 8,
        _ => 0,
    };
    if bytes_per_pixel == 0
        || block_height_log2 > 8
        || pitch < width * bytes_per_pixel
        || preference[5] > 4096
    {
        return Err(Error::Unsupported(format!(
            "GraphicsSupervisor {command} with the image preference {preference:x?}, whose \
             layout Lichii guesses"
        )));
    }
    let rows = 1 << block_height_log2;
    Ok((pitch * height.next_multiple_of(rows), rows))
}

/// The alignment of the images of GraphicsSupervisor 1510 that Lichii has
/// seen (nx2_image_layout.h).
const IMAGE_ALIGNMENT: u64 = 0x1000;

/// The graphics device IDs of command 41: 1 to 63, as Lichii gives (its
/// table of 64 IDs, without 0, which is not a valid ID).
const GRAPHICS_DEVICE_IDS: std::ops::RangeInclusive<u32> = 1..=63;

/// The number of IDs of the GPU session, each with an event: Lichii's
/// `NumIds` (nx2_gsv.h, INx2GpuSession).
const GPU_IDS: u32 = 32;

impl GpuSession {
    /// A session whose memory the GPU reads through `mappings`.
    pub fn new(mappings: GpuMappings) -> GpuSession {
        GpuSession {
            mappings,
            ..GpuSession::default()
        }
    }

    fn handshake(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        handshake(context, request, "GpuSession")
    }

    /// Command 11 (GetIdRange in Lichii, a guess): two u32, the first and
    /// the last ID. Lichii gives 0 and 31.
    fn get_id_range(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let data = [0, GPU_IDS - 1]
            .iter()
            .flat_map(|id: &u32| id.to_le_bytes());
        undocumented(context, "GpuSession 11", data.collect())
    }

    /// Command 12 (GetIdEvent in Lichii, a guess): takes a u32 ID and gives
    /// a copy handle to the event of the ID (nx2_gsv.h). Lichii takes the
    /// ID modulo 32; Smac rejects an ID outside the range of command 11.
    fn get_id_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let event = self.event_of(context, request, 12)?;
        context.warn(
            "GpuSession 12 has no public documentation of its arguments and output; \
             Smac gives the event of the ID, as Lichii does"
                .to_string(),
        );
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// Command 21 (Start in Lichii, a guess): takes a u32 ID, and signals
    /// the event of the ID, as Lichii does: the work of the ID is done at
    /// once (nx2_gsv.h). Smac has no GPU that runs the work.
    fn start(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let event = self.event_of(context, request, 21)?;
        context.signal_event(event);
        undocumented(context, "GpuSession 21", Vec::new())
    }

    /// Command 33: takes a u32 and gives a u32. Lichii gives 1 and calls it
    /// a count (nx2_gsv.h, GetCount33); its GraphicsSupervisor 434 takes
    /// the output as the ID of a GPU address space.
    fn command_33(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        if request.bytes::<4>(0).is_none() {
            return Err(Error::Unsupported(format!(
                "GpuSession 33 with {} bytes of input, not 4",
                request.data.len()
            )));
        }
        undocumented(context, "GpuSession 33", 1_u32.to_le_bytes().to_vec())
    }

    /// Command 203 (GetVaRange in Lichii, a guess): takes a u32 and gives
    /// three u64: a kind, and the start and the size of the GPU virtual
    /// addresses of the program. Lichii gives kind 1 and the range
    /// 0x800_0000 to 0xc0_0000_0000 (nx2_gsv.h; video_core/nx2.h).
    fn get_va_range(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if request.bytes::<4>(0).is_none() {
            return Err(Error::Unsupported(format!(
                "GpuSession 203 with {} bytes of input, not 4",
                request.data.len()
            )));
        }
        let range = [GPU_VA_KIND, GPU_VA_START, GPU_VA_END - GPU_VA_START];
        let data = range.iter().flat_map(|value| value.to_le_bytes()).collect();
        undocumented(context, "GpuSession 203", data)
    }

    /// Command 202 (GetGsvPartition in Lichii): takes a u32 and gives the
    /// GPU address partition of the graphics supervisor as two u64. Lichii
    /// gives an empty partition, a start of !0 and an end of 0, and says
    /// that a program takes (0, 0) as one byte at address 0 and stops
    /// (nx2_gsv.h).
    fn get_gsv_partition(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        if request.bytes::<4>(0).is_none() {
            return Err(Error::Unsupported(format!(
                "GpuSession 202 with {} bytes of input, not 4",
                request.data.len()
            )));
        }
        let data = [u64::MAX, 0].iter().flat_map(|value| value.to_le_bytes());
        undocumented(context, "GpuSession 202", data.collect())
    }

    /// Command 101 (CreateGpuAccessibleMemory in Lichii): takes the u64
    /// first and last addresses of memory that the program made GPU
    /// accessible with svcSetGpuMemoryAttribute, and more words that Lichii
    /// does not use, and gives a u32 handle of the memory, which later
    /// commands name (nx2_gsv.h, SubRegisterMemory). The handles are 1, 2
    /// and so on, as Lichii gives, and a handle that command 102 destroyed
    /// does not come again. Smac keeps the address and the size of
    /// the memory, and maps the memory at the GPU addresses equal to its
    /// own, as Lichii does (nvdrv/devices/nx2_stub_device.h,
    /// Nx2GpuMemoryRegistry::Register). It rejects a last address before
    /// the first. Memory of two pages becomes a semaphore region of the
    /// GPU (gpu_vm.rs, SemaphoreRegions), as in Lichii (nx2_gsv.h,
    /// SubRegisterMemory), with a second warning.
    fn create_gpu_accessible_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(first), Some(last)) = (
            request.bytes::<8>(0).map(u64::from_le_bytes),
            request.bytes::<8>(8).map(u64::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 101 with {} bytes of input, less than 16",
                request.data.len()
            )));
        };
        let Some(size) = last.checked_sub(first).and_then(|size| size.checked_add(1)) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 101 with the first address {first:#x} and the last {last:#x}"
            )));
        };
        let mut state = self.lock();
        let Some(handle) = state.memory_handles.checked_add(1) else {
            return Err(Error::Unsupported(
                "GpuSession 101 after 0xffffffff handles".to_string(),
            ));
        };
        state.memory_handles = handle;
        state.memory.insert(handle, (first, size));
        self.mappings.map(first, size, first);
        drop(state);
        if size == SEMAPHORE_REGION_SIZE {
            self.mappings.add_semaphore_region(first);
            context.warn(format!(
                "GpuSession 101 gave memory of two pages at {first:#x}: the GPU mirrors its \
                 releases into the second page to the first page, as Lichii does \
                 (video_core/nx2.h, Nx2SemaphoreMirror); the console does it in a way that has \
                 no public documentation"
            ));
        }
        undocumented(context, "GpuSession 101", handle.to_le_bytes().to_vec())
    }

    /// Command 102 (DestroyGpuAccessibleMemory, Lichii's guess): takes the
    /// u32 handle of GPU accessible memory (command 101) and the u32 slot of
    /// a job. Lichii says that the program uses the memory as heap again
    /// right after, so it unmaps every GPU address that maps to the memory,
    /// ends the semaphore region of memory of two pages, forgets the handle
    /// and signals the event of the slot when the GPU is done (nx2_gsv.h,
    /// SubDestroyMemory). Smac does the same; the null GPU is done at once.
    /// An unknown handle gives an error; Lichii writes a warning.
    fn destroy_gpu_accessible_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(handle), Some(slot)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<4>(4).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 102 with {} bytes of input, less than 8",
                request.data.len()
            )));
        };
        let (address, size) = self.lock().memory.remove(&handle).ok_or_else(|| {
            Error::Unsupported(format!(
                "GpuSession 102 with the unknown memory handle {handle}"
            ))
        })?;
        self.mappings.unmap_guest(address, size);
        if size == SEMAPHORE_REGION_SIZE {
            self.mappings.remove_semaphore_region(address, address);
        }
        let event = self.event_of_id(context, slot, 102)?;
        context.signal_event(event);
        undocumented(context, "GpuSession 102", Vec::new())
    }

    /// Command 211 (NormalMapGpuMemory4K in Lichii): maps GPU addresses to
    /// GPU accessible memory, as a job of a slot. Lichii reads the words
    /// of the input as a u32, the u64 first and last GPU addresses, the u32
    /// handle of the memory (command 101) and a u64 offset in it, and the
    /// u32 slot at offset 0x3c; it maps the addresses and signals the event
    /// of the slot at once (nx2_gsv.h, SubSubmitJob). Smac does the same:
    /// it keeps the mapping, for the GPU. An unknown handle or a last
    /// address before the first gives an error; Lichii writes a warning.
    fn map_gpu_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(first), Some(last), Some(handle), Some(offset), Some(slot)) = (
            request.bytes::<8>(4).map(u64::from_le_bytes),
            request.bytes::<8>(12).map(u64::from_le_bytes),
            request.bytes::<4>(20).map(u32::from_le_bytes),
            request.bytes::<8>(24).map(u64::from_le_bytes),
            request.bytes::<4>(0x3c).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 211 with {} bytes of input, less than 0x40",
                request.data.len()
            )));
        };
        let state = self.lock();
        let &(address, memory_size) = state.memory.get(&handle).ok_or_else(|| {
            Error::Unsupported(format!(
                "GpuSession 211 with the unknown memory handle {handle}"
            ))
        })?;
        let size = last.checked_sub(first).and_then(|size| size.checked_add(1));
        let Some(size) = size.filter(|&size| {
            offset
                .checked_add(size)
                .is_some_and(|end| end <= memory_size)
        }) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 211 of {first:#x} to {last:#x} at the offset {offset:#x} of memory \
                 {handle}, which has {memory_size:#x} bytes"
            )));
        };
        self.mappings.map(first, size, address + offset);
        drop(state);
        let event = self.event_of_id(context, slot, 211)?;
        context.signal_event(event);
        undocumented(context, "GpuSession 211", Vec::new())
    }

    /// Command 212 (NormalModifyMemoryKind4K in Lichii): changes the kind
    /// of GPU addresses, as a job of a slot. Lichii reads the u32 address
    /// space, the u64 first and last GPU addresses at the offsets 4 and 12,
    /// the u8 wanted kind at offset 20, the fallback kind at 24, a sync
    /// flag at 28 and the u32 slot at offset 32; kinds do not matter to its
    /// GPU, so it keeps the mapping, signals the event of the slot and
    /// gives the wanted kind as the applied one (nx2_gsv.h, SubModifyKind).
    /// Eglantine does the same, and so does Smac.
    fn modify_memory_kind(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(kind), Some(slot)) = (
            request.bytes::<4>(20).map(u32::from_le_bytes),
            request.bytes::<4>(32).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 212 with {} bytes of input, less than 0x24",
                request.data.len()
            )));
        };
        let event = self.event_of_id(context, slot, 212)?;
        context.signal_event(event);
        undocumented(
            context,
            "GpuSession 212",
            (kind & 0xff).to_le_bytes().to_vec(),
        )
    }

    /// Command 213 (NormalUnmapGpuMemory4K in Lichii): unmaps GPU addresses,
    /// as a job of a slot. Lichii reads the u64 first and last GPU addresses
    /// at the offsets 4 and 12 of the input and the u32 slot at offset 0x18;
    /// it unmaps the addresses and signals the event of the slot when the
    /// GPU is done (nx2_gsv.h, SubUnmapJob). Smac does the same; the null
    /// GPU is done at once. A range that is not whole 4 KiB pages gives an
    /// error; Lichii unmaps nothing for a last address that is not after
    /// the first, and unmaps other ranges as they are.
    fn unmap_gpu_memory(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(first), Some(last), Some(slot)) = (
            request.bytes::<8>(4).map(u64::from_le_bytes),
            request.bytes::<8>(12).map(u64::from_le_bytes),
            request.bytes::<4>(0x18).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 213 with {} bytes of input, less than 0x1c",
                request.data.len()
            )));
        };
        let size = last.checked_sub(first).and_then(|size| size.checked_add(1));
        let Some(size) = size.filter(|size| size.is_multiple_of(SMALL_PAGE_SIZE)) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 213 of {first:#x} to {last:#x}, which is not whole 4 KiB pages"
            )));
        };
        self.mappings.unmap(first, size);
        let event = self.event_of_id(context, slot, 213)?;
        context.signal_event(event);
        undocumented(context, "GpuSession 213", Vec::new())
    }

    /// Command 214 (CreateSparseRegion in Lichii): makes GPU-only memory,
    /// at GPU addresses that the program does not map, as a job of a slot.
    /// Lichii reads the u64 first and last GPU addresses at the offsets 4
    /// and 12 of the input, u32 flags at offset 20 (0x200 a sparse region)
    /// and the u32 slot at offset 0x24; it backs the region with memory of
    /// its own and signals the event of the slot at once (nx2_gsv.h,
    /// SubCreateGpuOnlyRegion). The null GPU writes only semaphores, so
    /// Smac backs nothing: the GPU writes there are dropped with the
    /// warning of unmapped GPU addresses. It signals the event of the slot.
    /// A last address before the first, or a size that is not a multiple of
    /// 4 KiB, gives an error; Lichii writes a warning.
    fn create_sparse_region(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(first), Some(last), Some(slot)) = (
            request.bytes::<8>(4).map(u64::from_le_bytes),
            request.bytes::<8>(12).map(u64::from_le_bytes),
            request.bytes::<4>(0x24).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 214 with {} bytes of input, less than 0x28",
                request.data.len()
            )));
        };
        let size = last.checked_sub(first).and_then(|size| size.checked_add(1));
        if !size.is_some_and(|size| size.is_multiple_of(SMALL_PAGE_SIZE)) {
            return Err(Error::Unsupported(format!(
                "GpuSession 214 of {first:#x} to {last:#x}, which is not whole 4 KiB pages"
            )));
        }
        let event = self.event_of_id(context, slot, 214)?;
        context.signal_event(event);
        undocumented(context, "GpuSession 214", Vec::new())
    }

    /// Command 216 (ExecuteSparseMapRequests in Lichii): maps and unmaps
    /// GPU addresses, as a job of a slot. The send buffer holds requests of
    /// 0x28 bytes (Lichii nx2_gsv.h, SparseMapRequest): the u64 GPU address
    /// and the u64 size, the u8 kind at offset 0x13, the u32 handle of GPU
    /// accessible memory (command 101) at offset 0x18, or 0 to unmap, and
    /// the u64 offset in the memory at offset 0x20. The input has the u64
    /// size of a request at offset 0xc and the u32 slot at offset 0x18
    /// (Lichii's words 11 and 14 of the message, after the header and the
    /// two buffer descriptors).
    /// Lichii applies the requests, writes the kind of each as a u8 to the
    /// receive buffer, signals the event of the slot when the GPU is done,
    /// and gives the u64 number of requests (SubSparseMap). Smac does the
    /// same; the null GPU is done at once. A request with an unknown
    /// handle, a range outside its memory, or a range that wraps gives an
    /// error before Smac applies any request; Lichii writes a warning and
    /// skips the request. A request of size 0 changes nothing, as in
    /// Lichii.
    fn execute_sparse_map_requests(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(request_size), Some(slot)) = (
            request.bytes::<8>(0xc).map(u64::from_le_bytes),
            request.bytes::<4>(0x18).map(u32::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 216 with {} bytes of input, less than 0x1c",
                request.data.len()
            )));
        };
        if request_size != SPARSE_MAP_REQUEST_SIZE as u64 {
            return Err(Error::Unsupported(format!(
                "GpuSession 216 with requests of {request_size:#x} bytes; Lichii reads 0x28"
            )));
        }
        let buffer = request.sends.first().copied().unwrap_or_default();
        let mut bytes = vec![0; buffer.size as usize];
        context.read(buffer.address, &mut bytes)?;
        let state = self.lock();
        let mut maps = Vec::new();
        let mut kinds = Vec::new();
        for entry in bytes.as_chunks::<SPARSE_MAP_REQUEST_SIZE>().0 {
            let u64_at =
                |offset: usize| u64::from_le_bytes(entry[offset..offset + 8].try_into().unwrap());
            let (gpu, size, offset) = (u64_at(0), u64_at(8), u64_at(0x20));
            let handle = u32::from_le_bytes(entry[0x18..0x1c].try_into().unwrap());
            kinds.push(entry[0x13]);
            // Lichii skips a request of size 0 (ApplySparseMapRequest).
            if size == 0 {
                continue;
            }
            if gpu.checked_add(size).is_none() {
                return Err(Error::Unsupported(format!(
                    "GpuSession 216 of {size:#x} bytes at {gpu:#x}, which wraps"
                )));
            }
            if handle == 0 {
                maps.push((gpu, size, None));
                continue;
            }
            let fits = |&(_, memory_size): &(u64, u64)| {
                offset
                    .checked_add(size)
                    .is_some_and(|end| end <= memory_size)
            };
            let Some(&(address, _)) = state.memory.get(&handle).filter(|memory| fits(memory))
            else {
                return Err(Error::Unsupported(format!(
                    "GpuSession 216 of {size:#x} bytes at {gpu:#x} to the offset {offset:#x} of \
                     memory {handle}, which is unknown or smaller"
                )));
            };
            maps.push((gpu, size, Some(address + offset)));
        }
        drop(state);
        for (gpu, size, guest) in maps {
            match guest {
                Some(guest) => self.mappings.map(gpu, size, guest),
                None => self.mappings.unmap(gpu, size),
            }
        }
        if let Some(receive) = request.receives.first().filter(|_| !kinds.is_empty()) {
            let length = kinds.len().min(receive.size as usize);
            context.write(receive.address, &kinds[..length])?;
        }
        let event = self.event_of_id(context, slot, 216)?;
        context.signal_event(event);
        undocumented(
            context,
            "GpuSession 216",
            (kinds.len() as u64).to_le_bytes().to_vec(),
        )
    }

    /// Command 41 (CreateGraphicsDevice in Lichii): takes a u64 name, u64
    /// flags and a u64 debug label, and gives a u32 ID of a new graphics
    /// device, which later calls name (nx2_gsv.h). Lichii gives the first
    /// free ID from 1 to 63, or the kernel Result OutOfResource if none is
    /// free, and says that it has seen only flags 0. Smac does the same,
    /// with a warning, and gives an error for other flags.
    fn create_graphics_device(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(_name), Some(flags), Some(_label)) = (
            request.bytes::<8>(0),
            request.bytes::<8>(8).map(u64::from_le_bytes),
            request.bytes::<8>(16),
        ) else {
            return Err(Error::Unsupported(format!(
                "GpuSession 41 with {} bytes of input, not 24",
                request.data.len()
            )));
        };
        if flags != 0 {
            return Err(Error::Unsupported(format!(
                "GpuSession 41 with flags {flags:#x}; Lichii has seen only 0"
            )));
        }
        let mut state = self.lock();
        let Some(id) = GRAPHICS_DEVICE_IDS
            .clone()
            .find(|id| !state.devices.contains(id))
        else {
            drop(state);
            context.warn(
                "GpuSession 41 has no public documentation; Smac gives OutOfResource when all \
                 the IDs are used, as Lichii does"
                    .to_string(),
            );
            return Ok(Reply::with_result(RESULT_OUT_OF_RESOURCE));
        };
        state.devices.insert(id);
        drop(state);
        undocumented(context, "GpuSession 41", id.to_le_bytes().to_vec())
    }

    /// Command 22 (OpenSubSession in Lichii, a guess): a copy handle to a
    /// second session of the same GPU object, which takes the same
    /// commands (nx2_gsv.h).
    fn open_sub_session(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        give_session(
            context,
            "GpuSession 22",
            "a second session to the same GPU object",
            Box::new(self.clone()),
        )
    }

    fn lock(&self) -> MutexGuard<'_, GpuState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The event of the u32 ID of `request`, a request of `command`.
    fn event_of(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
        command: u32,
    ) -> Result<EventId, Error> {
        let id = request
            .bytes::<4>(0)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "GpuSession {command} with {} bytes of input, not 4",
                    request.data.len()
                ))
            })?;
        self.event_of_id(context, id, command)
    }

    /// The event of the ID `id`, for `command`.
    fn event_of_id(
        &mut self,
        context: &mut dyn Context,
        id: u32,
        command: u32,
    ) -> Result<EventId, Error> {
        let mut state = self.lock();
        let slot = state.events.get_mut(id as usize).ok_or_else(|| {
            Error::Unsupported(format!(
                "GpuSession {command} with ID {id}, outside 0 to {}",
                GPU_IDS - 1
            ))
        })?;
        Ok(*slot.get_or_insert_with(|| context.create_event()))
    }
}

impl Service for GpuSession {
    const NAME: &'static str = "GpuSession";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Handshake (Lichii's name)",
            handler: GpuSession::handshake,
        },
        Command {
            id: 11,
            name: "GetIdRange (Lichii's guess)",
            handler: GpuSession::get_id_range,
        },
        Command {
            id: 12,
            name: "GetIdEvent (Lichii's guess)",
            handler: GpuSession::get_id_event,
        },
        Command {
            id: 21,
            name: "Start (Lichii's guess)",
            handler: GpuSession::start,
        },
        Command {
            id: 22,
            name: "OpenSubSession (Lichii's guess)",
            handler: GpuSession::open_sub_session,
        },
        Command {
            id: 33,
            name: "Unknown33",
            handler: GpuSession::command_33,
        },
        Command {
            id: 41,
            name: "CreateGraphicsDevice (Lichii's name)",
            handler: GpuSession::create_graphics_device,
        },
        Command {
            id: 101,
            name: "CreateGpuAccessibleMemory (Lichii's name)",
            handler: GpuSession::create_gpu_accessible_memory,
        },
        Command {
            id: 102,
            name: "DestroyGpuAccessibleMemory (Lichii's guess)",
            handler: GpuSession::destroy_gpu_accessible_memory,
        },
        Command {
            id: 211,
            name: "NormalMapGpuMemory4K (Lichii's name)",
            handler: GpuSession::map_gpu_memory,
        },
        Command {
            id: 212,
            name: "NormalModifyMemoryKind4K (Lichii's name)",
            handler: GpuSession::modify_memory_kind,
        },
        Command {
            id: 213,
            name: "NormalUnmapGpuMemory4K (Lichii's name)",
            handler: GpuSession::unmap_gpu_memory,
        },
        Command {
            id: 214,
            name: "CreateSparseRegion (Lichii's name)",
            handler: GpuSession::create_sparse_region,
        },
        Command {
            id: 216,
            name: "ExecuteSparseMapRequests (Lichii's name)",
            handler: GpuSession::execute_sparse_map_requests,
        },
        Command {
            id: 202,
            name: "GetGsvPartition (Lichii's name)",
            handler: GpuSession::get_gsv_partition,
        },
        Command {
            id: 203,
            name: "GetVaRange (Lichii's guess)",
            handler: GpuSession::get_va_range,
        },
    ];
    const TIPC: bool = true;
}

/// The TIPC session of vi2, the display service of the Switch 2, from
/// GraphicsSupervisor 305. Its commands have no public documentation;
/// Lichii describes them (nx2_gsv.h, INx2Vi2Session).
#[derive(Default)]
pub struct Vi2Session {
    vsync: Vsync,
    /// The native event of each slot, which the first use creates.
    native_events: [Option<EventId>; NATIVE_EVENTS],
    /// The counter ticks of the last present of each timestamp recorder,
    /// by the recorder number of the present minus 1.
    recorded_ticks: [Option<u64>; 15],
    /// The deadline of the last present (Lichii nx2_present_pacer.h,
    /// Nx2PresentPacer).
    last_deadline: Option<Instant>,
    /// The deadline of the present that waits for it.
    pending: Option<Instant>,
    /// The native objects, for the images that presents show.
    native: NativeObjects,
    /// Where presents send their frames, and their number.
    screen: crate::compositor::Screen,
    frames: u64,
}

/// The deadline of the next present, after the present whose deadline was
/// `last`, with `interval` between presents: the last deadline plus the
/// interval, or now for the first present and for a present more than one
/// interval late (Lichii nx2_present_pacer.h, Nx2PresentPacer::Advance).
fn present_deadline(last: Option<Instant>, now: Instant, interval: Duration) -> Instant {
    match last {
        Some(last) if now <= last + interval + interval => last + interval,
        _ => now,
    }
}

/// The time between presents for the timing word of a present (word 12):
/// the swap interval in bits 31:16, from 1 to 4 vertical blanks, at the
/// refresh rate in bits 15:0, from 30 to 240 Hz, else 60 Hz (Lichii
/// nx2_gsv.h, PresentInterval).
fn present_interval(timing: u32) -> Duration {
    let swap_interval = (timing >> 16).clamp(1, 4);
    let refresh_rate = match timing & 0xffff {
        rate @ 30..=240 => rate,
        _ => 60,
    };
    Duration::from_nanos(1_000_000_000 * u64::from(swap_interval) / u64::from(refresh_rate))
}

/// The bytes of the u32 `values`, in order.
fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// The buffer slots that Lichii gives back after a present or a cancel:
/// slots 0 to 14 (nx2_gsv.h, PresentClientBuffer and CancelClientBuffer).
const AVAILABLE_SLOTS: u64 = 0x7fff;

/// The refresh rate of the display in Hz (Lichii nx2_gsv.h,
/// QueryDisplayRefreshRate).
const REFRESH_RATE: u32 = 60;

/// The SDR output of Lichii without a monitor with HDR: the peak luminance
/// of 300 nits, "the Switch 2 HDR calibration's starting value", and the
/// paper white of (300 * 2 + 2) / 3 = 200 nits (common/display_hdr.cpp,
/// ResolveHdrOutput).
const SDR_OUTPUT_FORMAT: u32 = 1;
const PEAK_LUMINANCE: u32 = 300;
const PAPER_WHITE: u32 = 200;

/// The buffer resolution mode of the default display when the console is
/// docked (Lichii nx2_gsv.h, GetBufferMaxResolution: 4 docked, 2 handheld).
/// Smac's console is docked, as Eden's is by default.
const DOCKED_MAX_RESOLUTION_MODE: u64 = 4;

/// The u64 name of the default display: "default" (Lichii nx2_gsv.h,
/// GetBufferMaxResolution).
const DEFAULT_DISPLAY: u64 = 0x0074_6c75_6166_6564;

/// The result of GetBufferMaxResolution for another display: module VI
/// (114), description 7 (Lichii nx2_gsv.h).
const RESULT_VI_7: u32 = 7 << 9 | 114;

/// The number of native event slots of a vi2 session (Lichii nx2_gsv.h,
/// m_native_events).
const NATIVE_EVENTS: usize = 8;

/// The number of timestamp recorders that Lichii gives (nx2_gsv.h,
/// GetTimestampRecorderCount).
const TIMESTAMP_RECORDERS: u32 = 7;

/// The buffer slots of a layer that Lichii gives as ready: slots 0 to 14
/// (nx2_gsv.h, GetLayerBufferBits).
const LAYER_BUFFER_SLOTS: u64 = 0x7fff;

impl Vi2Session {
    /// A session whose native events fire with `vsync`.
    pub fn new(
        vsync: Vsync,
        native: NativeObjects,
        screen: crate::compositor::Screen,
    ) -> Vi2Session {
        Vi2Session {
            vsync,
            native,
            screen,
            ..Vi2Session::default()
        }
    }

    /// With the Metal GPU (metal_gpu.rs), sends the image of a present to
    /// the screen as a frame: the color target at the address of native
    /// image `image`. `SMAC_FRAME_EVERY=<n>` sends only every n-th frame.
    fn show(&mut self, image: u32) -> Result<(), Error> {
        let Some(gpu) = crate::metal_gpu::metal_gpu() else {
            return Ok(());
        };
        // The draws of the frame go to the GPU at its present.
        gpu.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .flush();
        self.frames += 1;
        let every = std::env::var("SMAC_FRAME_EVERY")
            .ok()
            .and_then(|every| every.parse::<u64>().ok())
            .unwrap_or(1)
            .max(1);
        if !self.frames.is_multiple_of(every) {
            return Ok(());
        }
        let Some(address) = self.native.image_address(image) else {
            return Ok(());
        };
        let read = gpu
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .read_rgba(address)
            .map_err(|error| Error::Unsupported(format!("Vi2Session 229: {error}")))?;
        if let Some((width, height, pixels)) = read {
            self.screen.send(crate::compositor::Frame::from_rgba(
                self.frames,
                width,
                height,
                pixels,
            ));
        }
        Ok(())
    }

    /// Command 31 (AcquireNativeEvent in Lichii): takes a u32 slot below 8
    /// and gives a copy handle to the event of the slot. Lichii says that
    /// commands 261 to 272 bind a slot to a source of display events, and
    /// that a slot that is not bound fires on each vertical sync
    /// (nx2_gsv.h). Smac signals the event at each vertical sync of the
    /// kernel.
    fn acquire_native_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let slot = request
            .bytes::<4>(0)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session 31 with {} bytes of input, not 4",
                    request.data.len()
                ))
            })?;
        let event = self.native_events.get_mut(slot as usize).ok_or_else(|| {
            Error::Unsupported(format!(
                "Vi2Session 31 with slot {slot}, not below {NATIVE_EVENTS}"
            ))
        })?;
        let event = *event.get_or_insert_with(|| {
            let event = context.create_event();
            self.vsync.add(event);
            event
        });
        context.warn(
            "Vi2Session 31 has no public documentation of its arguments and output; \
             Smac gives an event that fires at each vertical sync, as Lichii does"
                .to_string(),
        );
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    fn handshake(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        handshake(context, request, "Vi2Session")
    }

    /// Command 32 (DuplicateNativeEvent in Lichii): takes a copy handle to
    /// the event of a slot and the u32 slot, and gives a new copy handle to
    /// the event of the slot (nx2_gsv.h). Lichii does not use the handle
    /// of the request. Smac rejects a slot without an event.
    fn duplicate_native_event(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let slot = request
            .bytes::<4>(0)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session 32 with {} bytes of input, not 4",
                    request.data.len()
                ))
            })?;
        let event = self.native_event(32, slot)?;
        context.warn(
            "Vi2Session 32 has no public documentation of its arguments and output; \
             Smac gives the event of the slot again, as Lichii does"
                .to_string(),
        );
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }

    /// The event of `slot`, for `command`: an error if the slot has none.
    fn native_event(&self, command: u32, slot: u32) -> Result<EventId, Error> {
        self.native_events
            .get(slot as usize)
            .copied()
            .flatten()
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session {command} with slot {slot}, which has no event (command 31)"
                ))
            })
    }

    /// Command 261 (BindDisplayVsyncEvent in Lichii): takes a u64 display
    /// name and a u32 slot, and makes the event of the slot fire on each
    /// vertical sync (nx2_gsv.h, BindVsync). Lichii ignores a slot without
    /// an event; Smac rejects it.
    fn bind_vsync(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let slot = request
            .bytes::<4>(8)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session 261 with {} bytes of input, not 12",
                    request.data.len()
                ))
            })?;
        let event = self.native_event(261, slot)?;
        self.vsync.add(event);
        undocumented(context, "Vi2Session 261", Vec::new())
    }

    /// Commands 263, 265, 267, 269 and 271 (Bind...Event in Lichii: display
    /// refresh rate, HDR status, HDR paper white, buffer max resolution and
    /// mode capability): take a u64 display name and a u32 slot. Lichii
    /// takes the slot off the vertical sync and fires it once, so the game
    /// reads the current state (nx2_gsv.h, BindChange). The display of Smac
    /// does not change, so the slot fires only that once.
    fn bind_change(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let event = self.slot_event(request)?;
        self.vsync.remove(event);
        context.signal_event(event);
        undocumented(
            context,
            &format!("Vi2Session {}", request.command),
            Vec::new(),
        )
    }

    /// Commands 262 to 272, even (Unbind...Event in Lichii): take a u64
    /// display name and a u32 slot, and take the slot off its source
    /// (nx2_gsv.h, UnbindNativeEvent).
    fn unbind(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let event = self.slot_event(request)?;
        self.vsync.remove(event);
        undocumented(
            context,
            &format!("Vi2Session {}", request.command),
            Vec::new(),
        )
    }

    /// The event of the slot at offset 8 of the input of the bind commands.
    fn slot_event(&self, request: &Request) -> Result<EventId, Error> {
        let slot = request
            .bytes::<4>(8)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session {} with {} bytes of input, not 12",
                    request.command,
                    request.data.len()
                ))
            })?;
        self.native_event(request.command, slot)
    }

    /// Command 103 (QueryDisplayRefreshRate in Lichii): a u32 refresh rate
    /// and a u32 of 0 (nx2_gsv.h).
    fn query_refresh_rate(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(context, "Vi2Session 103", words(&[REFRESH_RATE, 0]))
    }

    /// Command 104 (QueryDisplayHdrStatus in Lichii): a u64 output format
    /// (1 SDR) and the u16 peak luminance in a u32 (nx2_gsv.h). Eglantine
    /// gives a peak luminance of 400.
    fn query_hdr_status(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented_from(
            context,
            "Vi2Session 104",
            words(&[SDR_OUTPUT_FORMAT, 0, PEAK_LUMINANCE]),
            "Lichii",
        )
    }

    /// Command 105 (QueryDisplayHdrPaperWhite in Lichii): the u32 paper
    /// white in nits (nx2_gsv.h). Eglantine gives 203.
    fn query_hdr_paper_white(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented_from(
            context,
            "Vi2Session 105",
            PAPER_WHITE.to_le_bytes().to_vec(),
            "Lichii",
        )
    }

    /// Command 106 (GetBufferMaxResolution in Lichii): takes a u64 display
    /// name and gives the u64 resolution mode of the default display, or
    /// the result VI 7 for another name (nx2_gsv.h).
    fn get_buffer_max_resolution(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let name = u64_input(request, "Vi2Session 106")?;
        if name != DEFAULT_DISPLAY {
            context.warn(format!(
                "Vi2Session 106 of the display {name:#x}: Smac gives the result {RESULT_VI_7:#x}, as \
                 Lichii does"
            ));
            return Ok(Reply::with_result(RESULT_VI_7));
        }
        undocumented(
            context,
            "Vi2Session 106",
            DOCKED_MAX_RESOLUTION_MODE.to_le_bytes().to_vec(),
        )
    }

    /// Command 53 (GetRecordedTimestamps in Lichii): takes a u32 recorder,
    /// a u64 mask of checkpoints and a u64 count, and writes the counter
    /// ticks of the last present of the recorder once for each checkpoint,
    /// at most the count, to the receive buffer; it gives the u32 size that
    /// it wrote and two u32 of 0, or 0, 0 and 1 for a recorder without a
    /// present (nx2_gsv.h).
    fn get_recorded_timestamps(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let (Some(recorder), Some(checkpoints), Some(count)) = (
            request.bytes::<4>(0).map(u32::from_le_bytes),
            request.bytes::<8>(4).map(u64::from_le_bytes),
            request.bytes::<8>(12).map(u64::from_le_bytes),
        ) else {
            return Err(Error::Unsupported(format!(
                "Vi2Session 53 with {} bytes of input, less than 20",
                request.data.len()
            )));
        };
        let ticks = self
            .recorded_ticks
            .get(recorder as usize)
            .copied()
            .flatten();
        let Some(ticks) = ticks else {
            let data = [0_u32, 0, 1].iter().flat_map(|word| word.to_le_bytes());
            return undocumented_from(context, "Vi2Session 53", data.collect(), "Lichii");
        };
        let copies = u64::from((checkpoints & 0x1f).count_ones()).min(count) as usize;
        let mut bytes: Vec<u8> = std::iter::repeat_n(ticks.to_le_bytes(), copies)
            .flatten()
            .collect();
        let buffer = request.receives.first().copied();
        let size = bytes
            .len()
            .min(buffer.map_or(0, |buffer| buffer.size as usize));
        bytes.truncate(size);
        if let Some(buffer) = buffer.filter(|_| size > 0) {
            context.write(buffer.address, &bytes)?;
        }
        undocumented_from(
            context,
            "Vi2Session 53",
            words(&[size as u32, 0, 0]),
            "Lichii",
        )
    }

    /// Command 228 (CancelClientBuffer in Lichii): the u64 available slots
    /// and four u32 of 0 (nx2_gsv.h).
    fn cancel_client_buffer(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let mut data = AVAILABLE_SLOTS.to_le_bytes().to_vec();
        data.extend([0; 16]);
        undocumented(context, "Vi2Session 228", data)
    }

    /// Command 229 (PresentClientBuffer in Lichii): presents an image. Lichii
    /// reads the image at offset 12 of the input, the present interval at
    /// offset 40, the timestamp recorder number in the low 4 bits of
    /// offset 64, and the fence (the sync point ID inverted at offset 80,
    /// the value at offset 88); it waits for the fence, draws the image,
    /// waits for the vertical sync, notes the counter ticks for the
    /// recorder, and gives the u64 available slots, a release fence (or 0)
    /// and zeros (nx2_gsv.h, PresentClientBuffer). The null GPU draws
    /// nothing: Smac notes the ticks and gives the slots with no release
    /// fence at once.
    fn present_client_buffer(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let recorder = request
            .bytes::<4>(64)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Vi2Session 229 with {} bytes of input, less than 0x5c",
                    request.data.len()
                ))
            })?
            & 0xf;
        // The present waits for its vertical blank, as Lichii paces it
        // (PaceToVblank): the null GPU completes the frame at once.
        let now = Instant::now();
        let deadline = match self.pending.take() {
            Some(deadline) => deadline,
            None => {
                let timing = tipc_word("Vi2Session 229", request, 10)?;
                let deadline = present_deadline(self.last_deadline, now, present_interval(timing));
                self.last_deadline = Some(deadline);
                deadline
            }
        };
        if now < deadline {
            self.pending = Some(deadline);
            context.defer(Deferral {
                until: Some(deadline),
                events: Vec::new(),
            })?;
            return Ok(Reply::default());
        }
        self.show(tipc_word("Vi2Session 229", request, 3)?)?;
        if recorder != 0 {
            let frequency = crate::console::Console::Switch2.counter_frequency() as u128;
            let ticks = context.uptime().as_nanos() * frequency / 1_000_000_000;
            self.recorded_ticks[recorder as usize - 1] = Some(ticks as u64);
        }
        let mut data = AVAILABLE_SLOTS.to_le_bytes().to_vec();
        data.extend([0; 16]);
        undocumented_from(context, "Vi2Session 229", data, "Lichii")
    }

    /// Commands 1 and 3 (GetDisplayCount in Lichii, a guess): a u32 of 1,
    /// as Lichii gives (nx2_gsv.h, ReturnOne).
    fn return_one(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("Vi2Session {}", request.command);
        undocumented(context, &call, 1_u32.to_le_bytes().to_vec())
    }

    /// Commands 13, 51, 101, 102, 107, 108, 111 to 113, 201, 202, 230 to
    /// 232, 251, 252, 301, 302, 351 to 356, 358 and 359: Lichii gives its
    /// zeroed reply, for "firmware commands without a known meaning"
    /// (nx2_gsv.h, INx2Vi2Session).
    fn zeroed(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let call = format!("Vi2Session {}", request.command);
        undocumented(context, &call, vec![0; STUB_REPLY_ZEROED_SIZE])
    }

    /// Command 5 (GetTimestampRecorderCount in Lichii, a guess): a u32 of
    /// 7, as Lichii gives (nx2_gsv.h).
    fn get_timestamp_recorder_count(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(
            context,
            "Vi2Session 5",
            TIMESTAMP_RECORDERS.to_le_bytes().to_vec(),
        )
    }

    /// Command 212 (GetLayerBufferBits in Lichii): takes a u64 layer and
    /// gives a u64 with a bit for each buffer slot of the layer that is
    /// ready. Lichii says the client asks again each second until a bit is
    /// set, and gives slots 0 to 14 (nx2_gsv.h).
    fn get_layer_buffer_bits(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        u64_input(request, "Vi2Session 212")?;
        undocumented(
            context,
            "Vi2Session 212",
            LAYER_BUFFER_SLOTS.to_le_bytes().to_vec(),
        )
    }

    /// Command 11: Lichii gives a copy handle to a new event on each call,
    /// which it does not signal (nx2_gsv.h, ReturnEvent).
    fn command_11(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.warn(
            "Vi2Session 11 has no public documentation of its arguments and output; \
             Smac gives a new event that stays clear, as Lichii does"
                .to_string(),
        );
        let event = context.create_event();
        Ok(Reply {
            copy_handles: vec![context.event_handle(event)?],
            ..Reply::default()
        })
    }
}

impl Service for Vi2Session {
    const NAME: &'static str = "Vi2Session";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "Handshake (Lichii's name)",
            handler: Vi2Session::handshake,
        },
        Command {
            id: 1,
            name: "Unknown1",
            handler: Vi2Session::return_one,
        },
        Command {
            id: 3,
            name: "GetDisplayCount (Lichii's guess)",
            handler: Vi2Session::return_one,
        },
        Command {
            id: 5,
            name: "GetTimestampRecorderCount (Lichii's guess)",
            handler: Vi2Session::get_timestamp_recorder_count,
        },
        Command {
            id: 11,
            name: "Unknown11",
            handler: Vi2Session::command_11,
        },
        Command {
            id: 31,
            name: "AcquireNativeEvent (Lichii's name)",
            handler: Vi2Session::acquire_native_event,
        },
        Command {
            id: 32,
            name: "DuplicateNativeEvent (Lichii's name)",
            handler: Vi2Session::duplicate_native_event,
        },
        Command {
            id: 51,
            name: "Unknown51",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 101,
            name: "Unknown101",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 111,
            name: "Unknown111",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 201,
            name: "Unknown201",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 212,
            name: "GetLayerBufferBits (Lichii's name)",
            handler: Vi2Session::get_layer_buffer_bits,
        },
        Command {
            id: 251,
            name: "Unknown251",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 261,
            name: "BindDisplayVsyncEvent (Lichii's name)",
            handler: Vi2Session::bind_vsync,
        },
        Command {
            id: 53,
            name: "GetRecordedTimestamps (Lichii's name)",
            handler: Vi2Session::get_recorded_timestamps,
        },
        Command {
            id: 103,
            name: "QueryDisplayRefreshRate (Lichii's name)",
            handler: Vi2Session::query_refresh_rate,
        },
        Command {
            id: 104,
            name: "QueryDisplayHdrStatus (Lichii's name)",
            handler: Vi2Session::query_hdr_status,
        },
        Command {
            id: 105,
            name: "QueryDisplayHdrPaperWhite (Lichii's name)",
            handler: Vi2Session::query_hdr_paper_white,
        },
        Command {
            id: 106,
            name: "GetBufferMaxResolution (Lichii's name)",
            handler: Vi2Session::get_buffer_max_resolution,
        },
        Command {
            id: 228,
            name: "CancelClientBuffer (Lichii's name)",
            handler: Vi2Session::cancel_client_buffer,
        },
        Command {
            id: 229,
            name: "PresentClientBuffer (Lichii's name)",
            handler: Vi2Session::present_client_buffer,
        },
        Command {
            id: 263,
            name: "BindDisplayRefreshRateEvent (Lichii's name)",
            handler: Vi2Session::bind_change,
        },
        Command {
            id: 265,
            name: "BindDisplayHdrStatusEvent (Lichii's name)",
            handler: Vi2Session::bind_change,
        },
        Command {
            id: 267,
            name: "BindDisplayHdrPaperWhiteEvent (Lichii's name)",
            handler: Vi2Session::bind_change,
        },
        Command {
            id: 269,
            name: "BindDisplayBufferMaxResolutionEvent (Lichii's name)",
            handler: Vi2Session::bind_change,
        },
        Command {
            id: 271,
            name: "BindDisplayModeCapabilityEvent (Lichii's name)",
            handler: Vi2Session::bind_change,
        },
        Command {
            id: 262,
            name: "UnbindDisplayVsyncEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 264,
            name: "UnbindDisplayRefreshRateEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 266,
            name: "UnbindDisplayHdrStatusEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 268,
            name: "UnbindDisplayHdrPaperWhiteEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 270,
            name: "UnbindDisplayBufferMaxResolutionEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 272,
            name: "UnbindDisplayModeCapabilityEvent (Lichii's name)",
            handler: Vi2Session::unbind,
        },
        Command {
            id: 13,
            name: "Unknown13",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 102,
            name: "Unknown102",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 107,
            name: "Unknown107",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 108,
            name: "Unknown108",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 112,
            name: "Unknown112",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 113,
            name: "Unknown113",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 202,
            name: "Unknown202",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 230,
            name: "Unknown230",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 231,
            name: "Unknown231",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 232,
            name: "Unknown232",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 252,
            name: "Unknown252",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 302,
            name: "Unknown302",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 351,
            name: "Unknown351",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 352,
            name: "Unknown352",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 353,
            name: "Unknown353",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 354,
            name: "Unknown354",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 355,
            name: "Unknown355",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 356,
            name: "Unknown356",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 358,
            name: "Unknown358",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 359,
            name: "Unknown359",
            handler: Vi2Session::zeroed,
        },
        Command {
            id: 301,
            name: "Unknown301",
            handler: Vi2Session::zeroed,
        },
    ];
    const TIPC: bool = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presents_wait_for_their_vertical_blank() {
        // 60 Hz with a swap interval of 1, 30 Hz with 2, and 60 Hz for a
        // rate out of range; a swap interval of 0 counts as 1.
        assert_eq!(
            present_interval(0x0001_003c),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            present_interval(0x0002_003c),
            Duration::from_nanos(33_333_333)
        );
        assert_eq!(
            present_interval(0x0001_0000),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            present_interval(0x0000_0078),
            Duration::from_nanos(8_333_333)
        );
        let now = Instant::now();
        let interval = Duration::from_millis(16);
        assert_eq!(present_deadline(None, now, interval), now);
        assert_eq!(present_deadline(Some(now), now, interval), now + interval);
        // A present more than one interval late starts again from now.
        let late = now + 3 * interval;
        assert_eq!(present_deadline(Some(now), late, interval), late);
    }
    use crate::kernel::RESULT_SUCCESS;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

    fn tipc(command: u32) -> Request {
        Request {
            message_type: 16 + command as u16,
            command,
            ..Request::default()
        }
    }

    #[test]
    fn commands_4_and_101_succeed_with_a_warning() {
        let mut context = TestContext::default();
        for command in [4, 101] {
            let mut supervisor = GraphicsSupervisor::default();
            let reply = Session::invoke(&mut supervisor, &mut context, &tipc(command)).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
        assert_eq!(context.warnings.len(), 2);
        assert!(context.warnings[1].starts_with("GraphicsSupervisor 101 "));
    }

    /// Every permission check succeeds, and the granted features are the
    /// requested ones.
    #[test]
    fn permissions_and_features_are_granted() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        for command in [201, 301, 401, 402, 403, 1101, 1102, 1501, 1502, 1503] {
            let reply = Session::invoke(&mut supervisor, &mut context, &tipc(command)).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        }
        let features = Request {
            data: 0x1234_5678_9abc_u64.to_le_bytes().to_vec(),
            ..tipc(115)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &features).unwrap();
        assert_eq!(reply.data, 0x1234_5678_9abc_u64.to_le_bytes());
        assert_eq!(context.warnings.len(), 11);
    }

    #[test]
    fn command_1402_gives_an_nvdrv_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(1402)).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        assert_eq!(context.objects[0].service_name(), "nvdrv");
        assert_eq!(context.warnings.len(), 1);
    }

    #[test]
    fn command_202_gives_a_sync_point_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(202)).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        let mut syncpt = context.objects.pop().unwrap();
        assert_eq!(syncpt.service_name(), "SyncptSession");
        let token = Request {
            data: 0x1122_3344_5566_7788_u64.to_le_bytes().to_vec(),
            ..tipc(0)
        };
        let reply = syncpt.invoke(&mut context, &token).unwrap();
        assert_eq!(reply.data, 0x1122_3344_5566_7788_u64.to_le_bytes());
        let reply = syncpt.invoke(&mut context, &tipc(1)).unwrap();
        assert_eq!(reply.data, 32_u32.to_le_bytes());
        let reply = syncpt.invoke(&mut context, &tipc(21)).unwrap();
        assert_eq!(reply.data, [0; 128]);
    }

    /// A context with the read-write memory of the sync points at
    /// 0x1000_0000 (handle 0x50) and the read-only memory at 0x2000_0000
    /// (handle 0x51), whose bytes are 0xff.
    fn syncpt_context() -> TestContext {
        let mut context = TestContext::with_region(0x1000_0000, vec![0; 0x1000]);
        context.regions.push((0x2000_0000, vec![0xff; 0x2000]));
        context
            .transfer_memories
            .insert(0x50, (0x1000_0000, 0x1000));
        context
            .transfer_memories
            .insert(0x51, (0x2000_0000, 0x2000));
        context
    }

    fn attach(count: u32) -> Request {
        Request {
            data: [1, count]
                .iter()
                .flat_map(|word: &u32| word.to_le_bytes())
                .collect(),
            copy_handles: vec![0x50, 0x51],
            ..tipc(204)
        }
    }

    #[test]
    fn command_204_lays_out_the_sync_point_memory() {
        let mut context = syncpt_context();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &attach(0x40)).unwrap();
        assert_eq!(
            reply.copy_handles,
            [
                testing::writable_event_handle(EventId(0)),
                testing::event_handle(EventId(1))
            ]
        );
        let read_only = &context.regions[1].1;
        let header: Vec<u32> = read_only[..0x20]
            .chunks(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect();
        assert_eq!(header, [1, 0, 0x40, 0x40, 0, 0x1040, 0x100, 0x1100]);
        assert!(read_only[0x40..0x240].iter().all(|&byte| byte == 0));
        assert_eq!(read_only[0x240], 0xff);
        assert_eq!(context.kept_transfer_memories, [0x50, 0x51]);
        assert_eq!(context.warnings.len(), 1);
        let error = Session::invoke(&mut supervisor, &mut context, &attach(0x40)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 204 (AttachSyncptMemory) a second time"
        );
    }

    /// Memory of plain bytes from address 0, for the sync point server.
    struct Bytes(std::cell::RefCell<Vec<u8>>);

    impl SyncptAccess for Bytes {
        fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
            let start = address as usize;
            bytes.copy_from_slice(&self.0.borrow()[start..start + bytes.len()]);
            Ok(())
        }

        fn write(&self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            let start = address as usize;
            self.0.borrow_mut()[start..start + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
    }

    /// The server copies the armed bits and the summary, writes the values
    /// that change, and notifies for new bits and for armed sync points
    /// that change.
    #[test]
    fn the_sync_point_server_answers_armed_waits() {
        // The read-write memory at 0, the read-only memory at 0x1000.
        let memory = Bytes(std::cell::RefCell::new(vec![0; 0x3000]));
        let server = SyncptServer::default();
        assert!(server.attach(0, 0x1000, 70, EventId(1)));
        assert!(!server.attach(0, 0x1000, 70, EventId(1)));
        let mut guard = server.lock();
        let syncpt = guard.as_mut().unwrap();
        let u64_at = |address: usize| {
            u64::from_le_bytes(memory.0.borrow()[address..address + 8].try_into().unwrap())
        };
        let values = std::cell::Cell::new([0_u32; 70]);
        let value = |id: u32| values.get()[id as usize];
        assert!(!syncpt.poll(&memory, &value).unwrap());
        // The client arms sync point 65 and writes its summary.
        memory.write(0x108, &2_u64.to_le_bytes()).unwrap();
        memory.write(0, &7_u64.to_le_bytes()).unwrap();
        assert!(syncpt.poll(&memory, &value).unwrap());
        assert_eq!(u64_at(0x2108), 2);
        assert_eq!(u64_at(0x2040), 7);
        assert!(!syncpt.poll(&memory, &value).unwrap());
        // Sync point 3 changes: no armed bit. Then sync point 65 changes.
        let mut now = values.get();
        now[3] = 4;
        values.set(now);
        assert!(!syncpt.poll(&memory, &value).unwrap());
        assert_eq!(u64_at(0x1040 + 3 * 8), 4);
        now[65] = 9;
        values.set(now);
        assert!(syncpt.poll(&memory, &value).unwrap());
        assert_eq!(u64_at(0x1040 + 65 * 8), 9);
    }

    #[test]
    fn command_204_limits_the_count_and_checks_its_memory() {
        let mut context = syncpt_context();
        Session::invoke(
            &mut GraphicsSupervisor::default(),
            &mut context,
            &attach(0x1000),
        )
        .unwrap();
        assert_eq!(context.regions[1].1[8..12], 0x1f8_u32.to_le_bytes());
        let swapped = Request {
            copy_handles: vec![0x51, 0x50],
            ..attach(1)
        };
        let error = Session::invoke(&mut GraphicsSupervisor::default(), &mut context, &swapped)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 204 with 0x1000 bytes of read-only memory, \
             less than 0x2000"
        );
        let missing = Request {
            copy_handles: vec![0x50, 0x52],
            ..attach(1)
        };
        let error = Session::invoke(&mut GraphicsSupervisor::default(), &mut context, &missing)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 204 with copy handles [50, 52], \
             not two transfer memories"
        );
    }

    #[test]
    fn command_497_gives_a_gpu_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let open = Request {
            data: 5_u64.to_le_bytes().to_vec(),
            ..tipc(497)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &open).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        let mut gpu = context.objects.pop().unwrap();
        assert_eq!(gpu.service_name(), "GpuSession");
        let token = Request {
            data: 0x77_u64.to_le_bytes().to_vec(),
            ..tipc(0)
        };
        assert_eq!(
            gpu.invoke(&mut context, &token).unwrap().data,
            0x77_u64.to_le_bytes()
        );
        assert!(Session::invoke(&mut supervisor, &mut context, &tipc(497)).is_err());
    }

    #[test]
    fn command_305_gives_a_vi2_session() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let open = Request {
            data: 1_u64.to_le_bytes().to_vec(),
            ..tipc(305)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &open).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        let mut vi2 = context.objects.pop().unwrap();
        assert_eq!(vi2.service_name(), "Vi2Session");
        let token = Request {
            data: 0x99_u64.to_le_bytes().to_vec(),
            ..tipc(0)
        };
        assert_eq!(
            vi2.invoke(&mut context, &token).unwrap().data,
            0x99_u64.to_le_bytes()
        );
        for command in [1, 3] {
            let reply = vi2.invoke(&mut context, &tipc(command)).unwrap();
            assert_eq!(reply.data, 1_u32.to_le_bytes());
        }
        let reply = vi2.invoke(&mut context, &tipc(5)).unwrap();
        assert_eq!(reply.data, 7_u32.to_le_bytes());
        let error = Session::invoke(&mut supervisor, &mut context, &tipc(305)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 305 with 0 bytes of input, not 8"
        );
    }

    /// Each call of vi2 command 11 gives a new event.
    #[test]
    fn vi2_command_11_gives_new_events() {
        let mut context = TestContext::default();
        for event in [0, 1] {
            let reply =
                Session::invoke(&mut Vi2Session::default(), &mut context, &tipc(11)).unwrap();
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(event))]);
        }
        assert_eq!(context.events, [false, false]);
        for command in [51, 101, 111, 201, 251, 301] {
            let reply =
                Session::invoke(&mut Vi2Session::default(), &mut context, &tipc(command)).unwrap();
            assert_eq!(reply.data, [0; 128]);
        }
    }

    /// A native event slot has one event, which fires with the vertical
    /// sync.
    #[test]
    fn native_events_fire_at_each_vertical_sync() {
        let mut context = TestContext::default();
        let vsync = Vsync::default();
        let mut vi2 = Vi2Session::new(
            vsync.clone(),
            NativeObjects::default(),
            crate::compositor::Screen::default(),
        );
        for (slot, event) in [(0, 0), (7, 1), (0, 0)] {
            let request = Request {
                data: u32::to_le_bytes(slot).to_vec(),
                ..tipc(31)
            };
            let reply = Session::invoke(&mut vi2, &mut context, &request).unwrap();
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(event))]);
        }
        assert_eq!(*vsync.lock(), [EventId(0), EventId(1)]);
        let slot_8 = Request {
            data: 8_u32.to_le_bytes().to_vec(),
            ..tipc(31)
        };
        let error = Session::invoke(&mut vi2, &mut context, &slot_8).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: Vi2Session 31 with slot 8, not below 8"
        );
    }

    fn bind(slot: u32) -> Request {
        let mut data = 0x0074_6c75_6166_6564_u64.to_le_bytes().to_vec();
        data.extend(slot.to_le_bytes());
        Request { data, ..tipc(261) }
    }

    /// A vi2 session whose native event of `slot` exists.
    fn vi2_with_slot(slot: u32, context: &mut TestContext) -> (Vi2Session, Vsync) {
        let vsync = Vsync::default();
        let mut vi2 = Vi2Session::new(
            vsync.clone(),
            NativeObjects::default(),
            crate::compositor::Screen::default(),
        );
        let acquire = Request {
            data: slot.to_le_bytes().to_vec(),
            ..tipc(31)
        };
        Session::invoke(&mut vi2, context, &acquire).unwrap();
        (vi2, vsync)
    }

    fn with_display_slot(command: u32, slot: u32) -> Request {
        Request {
            data: bind(slot).data,
            ..tipc(command)
        }
    }

    /// A bind of a display change takes the slot off the vertical sync and
    /// fires it once; an unbind takes it off and does not fire it.
    #[test]
    fn display_changes_fire_once_and_unbinds_take_the_slot_off() {
        for (command, fires) in [(263, true), (271, true), (262, false), (272, false)] {
            let mut context = TestContext::default();
            let (mut vi2, vsync) = vi2_with_slot(3, &mut context);
            let request = with_display_slot(command, 3);
            let reply = Session::invoke(&mut vi2, &mut context, &request).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
            assert!(vsync.lock().is_empty(), "{command}");
            assert_eq!(context.events, [fires], "{command}");
            // Command 31 and the bind or unbind.
            assert_eq!(context.warnings.len(), 2);
        }
    }

    /// The display queries give the values of Lichii; another display
    /// than "default" gives the result VI 7.
    #[test]
    fn the_display_queries_give_the_values_of_lichii() {
        let mut context = TestContext::default();
        let mut vi2 = Vi2Session::default();
        let mut query = |command: u32, data: Vec<u8>| {
            let request = Request {
                data,
                ..tipc(command)
            };
            Session::invoke(&mut vi2, &mut context, &request).unwrap()
        };
        assert_eq!(query(103, Vec::new()).data, words(&[60, 0]));
        assert_eq!(query(104, Vec::new()).data, words(&[1, 0, 300]));
        assert_eq!(query(105, Vec::new()).data, words(&[200]));
        let default = DEFAULT_DISPLAY.to_le_bytes().to_vec();
        assert_eq!(query(106, default).data, 4_u64.to_le_bytes());
        let other = query(106, 0x99_u64.to_le_bytes().to_vec());
        assert_eq!(other, Reply::with_result(RESULT_VI_7));
        let mut slots = 0x7fff_u64.to_le_bytes().to_vec();
        slots.extend([0; 16]);
        assert_eq!(query(228, Vec::new()).data, slots);
        assert_eq!(query(13, Vec::new()).data, [0; STUB_REPLY_ZEROED_SIZE]);
        assert_eq!(context.warnings.len(), 7);
        for (warning, source) in context.warnings.iter().zip([
            "Lichii and Eglantine do",
            "Lichii does",
            "Lichii does",
            "Lichii and Eglantine do",
            "Lichii does",
        ]) {
            assert!(warning.ends_with(source), "{warning}");
        }
    }

    /// A present notes the counter ticks for its timestamp recorder, and
    /// gives the available slots. GetRecordedTimestamps (53) then writes
    /// the ticks once for each checkpoint, at most the count; a recorder
    /// without a present gives 0, 0 and 1.
    #[test]
    fn presents_record_their_timestamps() {
        let mut context = TestContext {
            regions: vec![(0x1000, vec![0xaa; 0x20])],
            uptime: Duration::from_secs(2),
            ..TestContext::default()
        };
        let mut vi2 = Vi2Session::default();
        let timestamps = |recorder: u32| {
            let mut data = recorder.to_le_bytes().to_vec();
            data.extend(0b111_u64.to_le_bytes());
            data.extend(2_u64.to_le_bytes());
            Request {
                data,
                receives: vec![crate::ipc::Buffer {
                    address: 0x1000,
                    size: 0x20,
                }],
                ..tipc(53)
            }
        };
        let reply = Session::invoke(&mut vi2, &mut context, &timestamps(1)).unwrap();
        assert_eq!(reply.data, words(&[0, 0, 1]));
        let mut present = vec![0; 0x60];
        present[64] = 2;
        let request = Request {
            data: present,
            ..tipc(229)
        };
        let reply = Session::invoke(&mut vi2, &mut context, &request).unwrap();
        assert_eq!(reply.data[..8], 0x7fff_u64.to_le_bytes());
        let reply = Session::invoke(&mut vi2, &mut context, &timestamps(1)).unwrap();
        assert_eq!(reply.data, words(&[16, 0, 0]));
        let ticks = 62_500_000_u64.to_le_bytes();
        assert_eq!(context.regions[0].1[..16], [ticks, ticks].concat());
        assert_eq!(context.regions[0].1[16..], [0xaa; 16]);
    }

    /// A slot with an event binds to the vertical sync.
    #[test]
    fn a_native_event_binds_to_the_vertical_sync() {
        let mut context = TestContext::default();
        let vsync = Vsync::default();
        let mut vi2 = Vi2Session::new(
            vsync.clone(),
            NativeObjects::default(),
            crate::compositor::Screen::default(),
        );
        let error = Session::invoke(&mut vi2, &mut context, &bind(2)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: Vi2Session 261 with slot 2, which has no event (command 31)"
        );
        let acquire = Request {
            data: 2_u32.to_le_bytes().to_vec(),
            ..tipc(31)
        };
        Session::invoke(&mut vi2, &mut context, &acquire).unwrap();
        vsync.lock().clear();
        let reply = Session::invoke(&mut vi2, &mut context, &bind(2)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(*vsync.lock(), [EventId(0)]);
    }

    /// Command 32 gives the event of the slot again.
    #[test]
    fn a_native_event_duplicates() {
        let mut context = TestContext::default();
        let mut vi2 = Vi2Session::default();
        let with_slot = |command, slot: u32| Request {
            data: slot.to_le_bytes().to_vec(),
            copy_handles: vec![0x100],
            ..tipc(command)
        };
        let error = Session::invoke(&mut vi2, &mut context, &with_slot(32, 1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: Vi2Session 32 with slot 1, which has no event (command 31)"
        );
        Session::invoke(&mut vi2, &mut context, &with_slot(31, 0)).unwrap();
        Session::invoke(&mut vi2, &mut context, &with_slot(31, 1)).unwrap();
        let reply = Session::invoke(&mut vi2, &mut context, &with_slot(32, 1)).unwrap();
        assert_eq!(reply.copy_handles, [testing::event_handle(EventId(1))]);
    }

    #[test]
    fn the_buffer_slots_0_to_14_are_ready() {
        let mut context = TestContext::default();
        let layer = Request {
            data: 7_u64.to_le_bytes().to_vec(),
            ..tipc(212)
        };
        let reply = Session::invoke(&mut Vi2Session::default(), &mut context, &layer).unwrap();
        assert_eq!(reply.data, 0x7fff_u64.to_le_bytes());
        assert!(Session::invoke(&mut Vi2Session::default(), &mut context, &tipc(212)).is_err());
    }

    #[test]
    fn the_gpu_ids_are_0_to_31() {
        let mut context = TestContext::default();
        let reply = Session::invoke(&mut GpuSession::default(), &mut context, &tipc(11)).unwrap();
        assert_eq!(reply.data, [0, 0, 0, 0, 31, 0, 0, 0]);
    }

    fn with_id(command: u32, id: u32) -> Request {
        Request {
            data: id.to_le_bytes().to_vec(),
            ..tipc(command)
        }
    }

    /// Each ID has one event.
    #[test]
    fn each_gpu_id_has_an_event() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        for (id, event) in [(3, 0), (31, 1), (3, 0)] {
            let reply = Session::invoke(&mut gpu, &mut context, &with_id(12, id)).unwrap();
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(event))]);
        }
        let error = Session::invoke(&mut gpu, &mut context, &with_id(12, 32)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 12 with ID 32, outside 0 to 31"
        );
    }

    /// A kind change job signals the event of its slot and gives the
    /// wanted kind as the applied one.
    #[test]
    fn a_kind_change_job_completes() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let mut data = vec![0; 0x24];
        data[20..24].copy_from_slice(&0x1fe_u32.to_le_bytes());
        data[32..36].copy_from_slice(&5_u32.to_le_bytes());
        let request = Request { data, ..tipc(212) };
        let reply = Session::invoke(&mut gpu, &mut context, &request).unwrap();
        assert_eq!(reply.data, 0xfe_u32.to_le_bytes());
        assert_eq!(context.events, [true]);
        assert_eq!(context.warnings.len(), 1);
        let short = Request {
            data: vec![0; 0x20],
            ..tipc(212)
        };
        assert!(Session::invoke(&mut gpu, &mut context, &short).is_err());
    }

    /// Command 901 succeeds, and 902, 905 and 906 give video sessions,
    /// whose command 1 gives another video session.
    #[test]
    fn the_supervisor_gives_video_sessions() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(901)).unwrap();
        assert_eq!(reply, Reply::default());
        for command in [902, 905, 906] {
            let reply = Session::invoke(&mut supervisor, &mut context, &tipc(command)).unwrap();
            assert_eq!(reply.copy_handles.len(), 1);
            let video = context.objects.pop().unwrap();
            assert_eq!(video.service_name(), "VideoSession");
        }
        let reply = Session::invoke(
            &mut VideoSession::new(Graphics::default()),
            &mut context,
            &tipc(1),
        )
        .unwrap();
        assert_eq!(reply.copy_handles.len(), 1);
        assert_eq!(
            context.objects.pop().unwrap().service_name(),
            "VideoSession"
        );
        // The video encoder: 1001 before 1002, as 901 before 902.
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(1001)).unwrap();
        assert_eq!(reply, Reply::default());
        Session::invoke(&mut supervisor, &mut context, &tipc(1002)).unwrap();
        assert_eq!(
            context.objects.pop().unwrap().service_name(),
            "VideoSession"
        );
        assert_eq!(context.warnings.len(), 7);
    }

    /// A slot has one event. A request clears it, and the GPU task
    /// signals it once the sync point reaches the value; a sync point that
    /// Smac does not have signals it at once. A cancel ends the request and
    /// signals the event.
    #[test]
    fn slot_events_follow_their_sync_points() {
        let mut context = TestContext::default();
        let graphics = Graphics::default();
        let mut session = SyncptSession {
            graphics: graphics.clone(),
            events: BTreeMap::new(),
        };
        let call =
            |session: &mut SyncptSession, context: &mut TestContext, words: &[u32], command| {
                let request = Request {
                    data: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
                    ..tipc(command)
                };
                Session::invoke(session, context, &request).unwrap()
            };
        for _ in 0..2 {
            let reply = call(&mut session, &mut context, &[4], 22);
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(0))]);
        }
        context.events[0] = true;
        graphics.syncpoints.submit(5, 3);
        call(&mut session, &mut context, &[4, !5, 3, 0, 0], 201);
        assert_eq!(context.events, [false]);
        graphics.syncpoints.complete(5, 2);
        assert!(
            graphics
                .slot_waits
                .take_reached(&graphics.syncpoints)
                .is_empty()
        );
        graphics.syncpoints.complete(5, 1);
        assert_eq!(
            graphics.slot_waits.take_reached(&graphics.syncpoints),
            [EventId(0)]
        );
        call(&mut session, &mut context, &[4, !0xffff, 3, 0, 0], 201);
        assert_eq!(context.events, [true]);
        graphics.syncpoints.submit(6, 3);
        call(&mut session, &mut context, &[4, !6, 3, 0, 0], 201);
        assert_eq!(context.events, [false]);
        call(&mut session, &mut context, &[4], 202);
        assert_eq!(context.events, [true]);
        assert!(graphics.slot_waits.lock().is_empty());
        assert_eq!(context.warnings.len(), 6);
    }

    /// The size of a pool of decoder images: NV12 has a chroma plane of
    /// half the rows, RGBA8 has 4 bytes a pixel; pitches are 64-byte
    /// aligned, rows come in blocks of 128, and a count of 0 is 1.
    #[test]
    fn decoder_image_pools_have_the_size_of_lichii() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let mut pool = |code: u32, width: u32, height: u32, count: u32| {
            let mut words = [0_u32; 17];
            words[1] = code;
            words[2] = (width - 1) | (height - 1) << 16;
            words[16] = count;
            let request = Request {
                data: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
                ..tipc(991)
            };
            let reply = Session::invoke(&mut supervisor, &mut context, &request).unwrap();
            let size = u64::from_le_bytes(reply.data[0..8].try_into().unwrap());
            let alignment = u64::from_le_bytes(reply.data[8..16].try_into().unwrap());
            assert_eq!(alignment, 0x2000);
            size
        };
        assert_eq!(pool(1, 1920, 1080, 2), 1920 * (1152 + 640) * 2);
        assert_eq!(pool(3, 100, 100, 0), 448 * 128);
    }

    /// The initializations of a video session succeed, each with a
    /// warning.
    #[test]
    fn video_sessions_initialize() {
        let mut context = TestContext::default();
        for command in [200, 201, 202, 210] {
            let reply = Session::invoke(
                &mut VideoSession::new(Graphics::default()),
                &mut context,
                &tipc(command),
            )
            .unwrap();
            assert_eq!(reply, Reply::default());
        }
        assert_eq!(context.warnings.len(), 4);
    }

    /// The null video decoder: each input gives a frame with no picture,
    /// which goes into the next image that the client handed out and
    /// completes the fence of the image. Stop completes the fences of the
    /// images that still wait.
    #[test]
    fn the_null_video_decoder_gives_empty_frames() {
        let mut context = TestContext::default();
        let graphics = Graphics::default();
        let mut video = VideoSession::new(graphics.clone());
        let mut call = |command: u32, words: &[u32]| {
            let request = Request {
                data: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
                ..tipc(command)
            };
            Session::invoke(&mut video, &mut context, &request).unwrap()
        };
        let u32s = |reply: &Reply| -> Vec<u32> {
            reply
                .data
                .chunks(4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
                .collect()
        };
        call(101, &[1920, 1080, 30]);
        assert_eq!(call(3, &[]).copy_handles.len(), 1);
        assert_eq!(call(213, &[]).result, 0x1c286f);
        let fence = u32s(&call(311, &[7]));
        let syncpoint = !fence[0];
        assert_eq!(fence[1..], [0, 1, 0]);
        assert!(!graphics.syncpoints.reached(syncpoint, 1));
        assert_eq!(call(109, &[1000, 0, 0]).data, 1_u64.to_le_bytes());
        assert!(graphics.syncpoints.reached(syncpoint, 1));
        let output = u32s(&call(213, &[]));
        assert_eq!(output[..9], [7, 1920, 1080, 1920, 1080, 0, 1_000_000, 0, 0]);
        // A frame waits for an image; the release of image 7 takes it.
        call(400, &[2000, 0, 1]);
        assert_eq!(call(213, &[]).result, 0x1c286f);
        assert_eq!(u32s(&call(314, &[7]))[2], 2);
        let output = u32s(&call(213, &[]));
        assert_eq!((output[0], output[6], output[8]), (7, 2_000_000, 1));
        // An image that waits, then Stop.
        assert_eq!(u32s(&call(311, &[8]))[2], 3);
        assert!(!graphics.syncpoints.reached(syncpoint, 3));
        call(207, &[]);
        assert!(graphics.syncpoints.reached(syncpoint, 3));
    }

    /// The second session shares the events of the IDs.
    #[test]
    fn the_sub_session_shares_the_gpu_object() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        Session::invoke(&mut gpu, &mut context, &with_id(12, 3)).unwrap();
        let reply = Session::invoke(&mut gpu, &mut context, &tipc(22)).unwrap();
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        let mut sub = context.objects.pop().unwrap();
        assert_eq!(sub.service_name(), "GpuSession");
        let reply = sub.invoke(&mut context, &with_id(12, 3)).unwrap();
        assert_eq!(reply.copy_handles, [testing::event_handle(EventId(0))]);
        sub.invoke(&mut context, &with_id(21, 3)).unwrap();
        assert_eq!(context.events, [true]);
    }

    #[test]
    fn the_gpu_va_range_is_that_of_lichii() {
        let mut context = TestContext::default();
        let request = Request {
            data: 0_u32.to_le_bytes().to_vec(),
            ..tipc(203)
        };
        let mut gpu = GpuSession::default();
        let reply = Session::invoke(&mut gpu, &mut context, &request).unwrap();
        let expected: Vec<u8> = [1_u64, 0x800_0000, 0xbf_f800_0000]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        assert_eq!(reply.data, expected);
        assert!(Session::invoke(&mut gpu, &mut context, &tipc(203)).is_err());
    }

    #[test]
    fn the_gsv_partition_is_empty() {
        let mut context = TestContext::default();
        let request = Request {
            data: 0_u32.to_le_bytes().to_vec(),
            ..tipc(202)
        };
        let mut gpu = GpuSession::default();
        let reply = Session::invoke(&mut gpu, &mut context, &request).unwrap();
        assert_eq!(reply.data[..8], [0xff; 8]);
        assert_eq!(reply.data[8..], [0; 8]);
        assert!(Session::invoke(&mut gpu, &mut context, &tipc(202)).is_err());
    }

    #[test]
    fn gpu_command_33_gives_1() {
        let mut context = TestContext::default();
        let request = Request {
            data: 5_u32.to_le_bytes().to_vec(),
            ..tipc(33)
        };
        let mut gpu = GpuSession::default();
        let reply = Session::invoke(&mut gpu, &mut context, &request).unwrap();
        assert_eq!(reply.data, 1_u32.to_le_bytes());
        assert!(Session::invoke(&mut gpu, &mut context, &tipc(33)).is_err());
    }

    /// GPU accessible memory gets the handles 1, 2 and so on.
    #[test]
    fn gpu_accessible_memory_gets_handles() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = |first: u64, last: u64| Request {
            data: [first, last, 0]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        for (handle, first) in [(1_u32, 0x2000_0000), (2, 0x3000_0000)] {
            let reply =
                Session::invoke(&mut gpu, &mut context, &create(first, first + 0x1fff)).unwrap();
            assert_eq!(reply.data, handle.to_le_bytes());
        }
        assert_eq!(gpu.lock().memory[&2], (0x3000_0000, 0x2000));
        assert_eq!(
            gpu.mappings.translate(0x3000_0000),
            Some((0x3000_0000, 0x2000))
        );
        let error = Session::invoke(&mut gpu, &mut context, &create(0x2000, 0x1000)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 101 with the first address 0x2000 and the last 0x1000"
        );
    }

    /// GPU accessible memory of two pages becomes a semaphore region, with
    /// a second warning; other sizes do not.
    #[test]
    fn two_pages_of_gpu_accessible_memory_hold_semaphores() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = |first: u64, last: u64| Request {
            data: [first, last, 0]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        Session::invoke(&mut gpu, &mut context, &create(0x2000_0000, 0x2000_1fff)).unwrap();
        assert_eq!(context.warnings.len(), 2);
        assert_eq!(
            gpu.mappings.semaphore_mirror(0x2000_1008),
            Some(0x2000_0008)
        );
        Session::invoke(&mut gpu, &mut context, &create(0x3000_0000, 0x3000_2fff)).unwrap();
        assert_eq!(context.warnings.len(), 3);
        assert_eq!(gpu.mappings.semaphore_mirror(0x3000_1008), None);
    }

    /// Destroyed memory leaves the GPU addresses, its semaphore region and
    /// its handle.
    #[test]
    fn destroyed_gpu_accessible_memory_is_unmapped() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = Request {
            data: [0x2000_0000_u64, 0x2000_1fff]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        Session::invoke(&mut gpu, &mut context, &create).unwrap();
        gpu.mappings.map(0x9000_0000, 0x1000, 0x2000_1000);
        let destroy = |handle: u32| Request {
            data: [handle, 6]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(102)
        };
        let reply = Session::invoke(&mut gpu, &mut context, &destroy(1)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(gpu.mappings.translate(0x2000_0000), None);
        assert_eq!(gpu.mappings.translate(0x9000_0000), None);
        assert_eq!(gpu.mappings.semaphore_mirror(0x2000_1000), None);
        assert!(gpu.lock().memory.is_empty());
        assert_eq!(context.events, [true]);
        let error = Session::invoke(&mut gpu, &mut context, &destroy(1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 102 with the unknown memory handle 1"
        );
        // New memory gets a new handle.
        let reply = Session::invoke(&mut gpu, &mut context, &create).unwrap();
        assert_eq!(reply.data, 2_u32.to_le_bytes());
    }

    /// A map job keeps the mapping and completes at once.
    #[test]
    fn a_map_job_maps_and_completes() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = Request {
            data: [0x2000_0000_u64, 0x2000_3fff]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        Session::invoke(&mut gpu, &mut context, &create).unwrap();
        let map = |handle: u32, first: u64, last: u64| {
            let mut data = vec![0; 0x48];
            data[4..12].copy_from_slice(&first.to_le_bytes());
            data[12..20].copy_from_slice(&last.to_le_bytes());
            data[20..24].copy_from_slice(&handle.to_le_bytes());
            data[24..32].copy_from_slice(&0x1000_u64.to_le_bytes());
            data[0x3c..0x40].copy_from_slice(&5_u32.to_le_bytes());
            Request { data, ..tipc(211) }
        };
        let reply =
            Session::invoke(&mut gpu, &mut context, &map(1, 0x8000_0000, 0x8000_1fff)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(
            gpu.mappings.translate(0x8000_0000),
            Some((0x2000_1000, 0x2000))
        );
        assert_eq!(context.events, [true]);
        let error = Session::invoke(&mut gpu, &mut context, &map(2, 0, 0)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 211 with the unknown memory handle 2"
        );
    }

    /// An unmap job unmaps the range only, and completes at once.
    #[test]
    fn an_unmap_job_unmaps_and_completes() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        gpu.mappings.map(0x9000_0000, 0x3000, 0x2000_0000);
        let unmap = |first: u64, last: u64| {
            let mut data = vec![0; 0x1c];
            data[4..12].copy_from_slice(&first.to_le_bytes());
            data[12..20].copy_from_slice(&last.to_le_bytes());
            data[0x18..0x1c].copy_from_slice(&2_u32.to_le_bytes());
            Request { data, ..tipc(213) }
        };
        let reply =
            Session::invoke(&mut gpu, &mut context, &unmap(0x9000_1000, 0x9000_1fff)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(
            gpu.mappings.translate(0x9000_0000),
            Some((0x2000_0000, 0x1000))
        );
        assert_eq!(gpu.mappings.translate(0x9000_1000), None);
        assert_eq!(
            gpu.mappings.translate(0x9000_2000),
            Some((0x2000_2000, 0x1000))
        );
        assert_eq!(context.events, [true]);
        assert!(Session::invoke(&mut gpu, &mut context, &unmap(0x2000, 0x1000)).is_err());
        let error =
            Session::invoke(&mut gpu, &mut context, &unmap(0x9000_0000, 0x9000_0000)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 213 of 0x90000000 to 0x90000000, which is not whole 4 KiB \
             pages"
        );
        assert_eq!(
            gpu.mappings.translate(0x9000_0000),
            Some((0x2000_0000, 0x1000))
        );
    }

    /// A sparse region job completes at once; a range that is not whole
    /// pages gives an error.
    #[test]
    fn a_sparse_region_job_completes() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = |first: u64, last: u64| {
            let mut data = vec![0; 0x30];
            data[4..12].copy_from_slice(&first.to_le_bytes());
            data[12..20].copy_from_slice(&last.to_le_bytes());
            data[0x24..0x28].copy_from_slice(&3_u32.to_le_bytes());
            Request { data, ..tipc(214) }
        };
        let reply = Session::invoke(
            &mut gpu,
            &mut context,
            &create(0x81_0000_0000, 0x81_0000_ffff),
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.events, [true]);
        assert_eq!(context.warnings.len(), 1);
        let error = Session::invoke(&mut gpu, &mut context, &create(0x1000, 0x1800)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 214 of 0x1000 to 0x1800, which is not whole 4 KiB pages"
        );
        assert!(Session::invoke(&mut gpu, &mut context, &create(0x2000, 0x0fff)).is_err());
    }

    /// Sparse map requests map GPU addresses to GPU accessible memory and
    /// unmap them, and give their kinds.
    #[test]
    fn sparse_map_requests_map_and_unmap() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = Request {
            data: [0x2000_0000_u64, 0x2000_3fff]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        Session::invoke(&mut gpu, &mut context, &create).unwrap();
        let entry = |gpu: u64, size: u64, kind: u8, handle: u32, offset: u64| {
            let mut entry = vec![0; 0x28];
            entry[0..8].copy_from_slice(&gpu.to_le_bytes());
            entry[8..16].copy_from_slice(&size.to_le_bytes());
            entry[0x13] = kind;
            entry[0x18..0x1c].copy_from_slice(&handle.to_le_bytes());
            entry[0x20..0x28].copy_from_slice(&offset.to_le_bytes());
            entry
        };
        let mut requests = entry(0x9000_0000, 0x3000, 0xdb, 1, 0x1000);
        requests.extend(entry(0x9000_1000, 0x1000, 0xfe, 0, 0));
        context.regions.push((0x5000, requests.clone()));
        context.regions.push((0x6000, vec![0; 2]));
        let mut data = vec![0; 0x1c];
        data[0xc..0x14].copy_from_slice(&0x28_u64.to_le_bytes());
        data[0x18..0x1c].copy_from_slice(&4_u32.to_le_bytes());
        let execute = Request {
            data,
            sends: vec![crate::ipc::Buffer {
                address: 0x5000,
                size: 0x50,
            }],
            receives: vec![crate::ipc::Buffer {
                address: 0x6000,
                size: 2,
            }],
            ..tipc(216)
        };
        let reply = Session::invoke(&mut gpu, &mut context, &execute).unwrap();
        assert_eq!(reply.data, 2_u64.to_le_bytes());
        assert_eq!(context.regions[1].1, [0xdb, 0xfe]);
        assert_eq!(
            gpu.mappings.translate(0x9000_0000),
            Some((0x2000_1000, 0x1000))
        );
        assert_eq!(gpu.mappings.translate(0x9000_1000), None);
        assert_eq!(
            gpu.mappings.translate(0x9000_2000),
            Some((0x2000_3000, 0x1000))
        );
        assert_eq!(context.events, [true]);
        // A request of size 0 changes nothing, whatever its handle.
        context.regions[0].1 = entry(0x9000_2000, 0, 0, 1, 0);
        context.regions[0].1.extend(entry(0x9000_0000, 0, 0, 9, 0));
        Session::invoke(&mut gpu, &mut context, &execute).unwrap();
        assert_eq!(
            gpu.mappings.translate(0x9000_2000),
            Some((0x2000_3000, 0x1000))
        );
        assert_eq!(
            gpu.mappings.translate(0x9000_0000),
            Some((0x2000_1000, 0x1000))
        );
        // A range past the end of the memory gives an error, and the
        // request before it maps nothing.
        context.regions[0].1 = entry(0xb000_0000, 0x1000, 0, 1, 0);
        context.regions[0]
            .1
            .extend(entry(0xa000_0000, 0x1000, 0, 1, 0x4000));
        let error = Session::invoke(&mut gpu, &mut context, &execute).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("GpuSession 216 of 0x1000 bytes at 0xa0000000")
        );
        assert_eq!(gpu.mappings.translate(0xb000_0000), None);
        assert_eq!(gpu.mappings.translate(0xa000_0000), None);
    }

    /// Ranges of GPU memory that do not fit give errors.
    #[test]
    fn gpu_memory_ranges_that_do_not_fit_give_errors() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = |first: u64, last: u64| Request {
            data: [first, last]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(101)
        };
        assert!(Session::invoke(&mut gpu, &mut context, &create(0, u64::MAX)).is_err());
        Session::invoke(&mut gpu, &mut context, &create(0x2000_0000, 0x2000_3fff)).unwrap();
        let map = |offset: u64, last: u64| {
            let mut data = vec![0; 0x48];
            data[4..12].copy_from_slice(&0x8000_0000_u64.to_le_bytes());
            data[12..20].copy_from_slice(&last.to_le_bytes());
            data[20..24].copy_from_slice(&1_u32.to_le_bytes());
            data[24..32].copy_from_slice(&offset.to_le_bytes());
            Request { data, ..tipc(211) }
        };
        // 0x4000 bytes from the offset 0 fit; from the offset 0x1000 not.
        Session::invoke(&mut gpu, &mut context, &map(0, 0x8000_3fff)).unwrap();
        let error = Session::invoke(&mut gpu, &mut context, &map(0x1000, 0x8000_3fff));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: GpuSession 211 of 0x80000000 to 0x80003fff at the offset 0x1000 of \
             memory 1, which has 0x4000 bytes"
        );
        assert!(Session::invoke(&mut gpu, &mut context, &map(u64::MAX, 0x8000_0000)).is_err());
    }

    /// Graphics devices get the IDs 1 to 63, then OutOfResource.
    #[test]
    fn graphics_devices_get_ids_1_to_63() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        let create = |flags: u64| Request {
            data: [7, flags, 9]
                .iter()
                .flat_map(|word: &u64| word.to_le_bytes())
                .collect(),
            ..tipc(41)
        };
        for id in 1..=63_u32 {
            let reply = Session::invoke(&mut gpu, &mut context, &create(0)).unwrap();
            assert_eq!(reply.data, id.to_le_bytes());
        }
        let reply = Session::invoke(&mut gpu, &mut context, &create(0)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_OUT_OF_RESOURCE));
        assert_eq!(context.warnings.len(), 64);
        let error = Session::invoke(&mut gpu, &mut context, &create(1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GpuSession 41 with flags 0x1; Lichii has seen only 0"
        );
    }

    /// Start signals the event of its ID.
    #[test]
    fn start_completes_at_once() {
        let mut context = TestContext::default();
        let mut gpu = GpuSession::default();
        Session::invoke(&mut gpu, &mut context, &with_id(12, 3)).unwrap();
        Session::invoke(&mut gpu, &mut context, &with_id(12, 4)).unwrap();
        let reply = Session::invoke(&mut gpu, &mut context, &with_id(21, 4)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.events, [false, true]);
    }

    #[test]
    fn a_gpu_address_space_attaches() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let request = Request {
            data: 1_u32.to_le_bytes().to_vec(),
            ..tipc(434)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &request).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(Session::invoke(&mut supervisor, &mut context, &tipc(434)).is_err());
    }

    /// The image of 1280 by 720 pixels, with blocks of 16 GOBs (log2 4) and
    /// a pitch of 80 GOBs, needs 0x384000 bytes, aligned to 0x1000.
    #[test]
    fn the_requirements_of_an_image_are_those_of_lichii() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let mut preference = [0_u32; 17];
        preference[1] = 2;
        preference[2] = 1279 | 719 << 16;
        preference[4] = 4;
        preference[5] = 80;
        preference[6] = 1;
        preference[7] = 2;
        preference[16] = 1;
        let request = |preference: &[u32; 17]| Request {
            data: preference
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            ..tipc(1510)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &request(&preference)).unwrap();
        let expected: Vec<u8> = [80 * 64 * 720_u64, 0x1000]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        assert_eq!(reply.data, expected);
        // A height of 721 rounds up to 736, 46 blocks of 16 rows.
        preference[2] = 1279 | 720 << 16;
        let reply = Session::invoke(&mut supervisor, &mut context, &request(&preference)).unwrap();
        assert_eq!(reply.data[..8], (80 * 64 * 736_u64).to_le_bytes());
        // RGB10A2 with blocks of 128 GOBs (log2 7): aligned to 0x2000.
        preference[4] = 7;
        preference[6] = 4;
        let reply = Session::invoke(&mut supervisor, &mut context, &request(&preference)).unwrap();
        assert_eq!(reply.data[..8], (80 * 64 * 768_u64).to_le_bytes());
        assert_eq!(reply.data[8..], 0x2000_u64.to_le_bytes());
        // RGBA16F needs 8 bytes a pixel: the pitch is too small.
        preference[6] = 5;
        assert!(Session::invoke(&mut supervisor, &mut context, &request(&preference)).is_err());
        preference[5] = 160;
        Session::invoke(&mut supervisor, &mut context, &request(&preference)).unwrap();
        // A format outside the three.
        preference[6] = 2;
        assert!(Session::invoke(&mut supervisor, &mut context, &request(&preference)).is_err());
        // Command 435: the size of the count of images, with 0 as 1.
        preference[6] = 1;
        preference[4] = 4;
        preference[5] = 80;
        preference[2] = 1279 | 719 << 16;
        for (count, images) in [(0, 1), (1, 1), (3, 3)] {
            preference[16] = count;
            let size = Request {
                message_type: 16 + 435,
                command: 435,
                ..request(&preference)
            };
            let reply = Session::invoke(&mut supervisor, &mut context, &size).unwrap();
            assert_eq!(reply.data, (images * 80 * 64 * 720_u64).to_le_bytes());
        }
        // Images whose total size does not fit in 64 bits: the largest image
        // times 0xffff_ffff images.
        preference[2] = u32::MAX;
        preference[4] = 8;
        preference[5] = 4096;
        preference[6] = 5;
        preference[16] = u32::MAX;
        let size = Request {
            message_type: 16 + 435,
            command: 435,
            ..request(&preference)
        };
        assert!(Session::invoke(&mut supervisor, &mut context, &size).is_err());
    }

    /// A supervisor with native memory 1.
    fn supervisor_with_memory(context: &mut TestContext) -> GraphicsSupervisor {
        let mut supervisor = GraphicsSupervisor::default();
        let mut data = vec![1, 0, 0, 0];
        data.extend(0x10_0000_u64.to_le_bytes());
        let request = Request { data, ..tipc(111) };
        Session::invoke(&mut supervisor, context, &request).unwrap();
        supervisor
    }

    /// A decoder image request of `count` images in native memory
    /// `memory`.
    fn decoder_images(command: u32, count: u32, memory: u32) -> Request {
        let mut words = [0_u32; 18];
        words[1] = 1;
        words[2] = 1919 | 1079 << 16;
        words[16] = count;
        words[17] = memory;
        Request {
            data: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
            ..tipc(command)
        }
    }

    /// Decoder images get the IDs of their pool: pools of 3 and 1 images
    /// get the IDs 1 and 4. Unknown native memory gives an error.
    #[test]
    fn decoder_images_get_ids() {
        let mut context = TestContext::default();
        let mut supervisor = supervisor_with_memory(&mut context);
        for (count, id) in [(3, 1_u32), (1, 4)] {
            let request = decoder_images(911, count, 1);
            let reply = Session::invoke(&mut supervisor, &mut context, &request).unwrap();
            assert_eq!(reply.data, id.to_le_bytes());
        }
        let unknown = decoder_images(911, 1, 2);
        assert!(Session::invoke(&mut supervisor, &mut context, &unknown).is_err());
    }

    /// The CPU descriptor of a decoder image gives its kind, and the
    /// offsets and pitches of its planes in the native memory; a destroyed
    /// image has none.
    #[test]
    fn decoder_images_have_cpu_descriptors() {
        let mut context = TestContext::default();
        let mut supervisor = supervisor_with_memory(&mut context);
        let request = decoder_images(911, 2, 1);
        Session::invoke(&mut supervisor, &mut context, &request).unwrap();
        let with_id = |command: u32, id: u32| Request {
            data: id.to_le_bytes().to_vec(),
            ..tipc(command)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &with_id(961, 2)).unwrap();
        let words: Vec<u32> = reply
            .data
            .chunks(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        let size = 1920 * (1152 + 640);
        assert_eq!(words.len(), 32);
        assert_eq!(
            words[..10],
            [0xa, 0, size, 0, 1920, 0, size + 1920 * 1152, 0, 1920, 0]
        );
        Session::invoke(&mut supervisor, &mut context, &with_id(912, 2)).unwrap();
        for command in [961, 912] {
            let error = Session::invoke(&mut supervisor, &mut context, &with_id(command, 2));
            assert!(error.is_err(), "{command}");
        }
    }

    /// The ends of the video decoder (903, Lichii alone) and encoder (1003,
    /// Lichii and Eglantine) succeed with a warning that names their
    /// sources.
    #[test]
    fn the_video_contexts_end() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(903)).unwrap();
        assert_eq!(reply, Reply::default());
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(1003)).unwrap();
        assert_eq!(reply.data, [0; STUB_REPLY_ZEROED_SIZE]);
        assert!(context.warnings[0].ends_with("as Lichii does"));
        assert!(context.warnings[1].ends_with("as Lichii and Eglantine do"));
    }

    /// Native memory gets the IDs 1, 2 and so on.
    #[test]
    fn native_memory_gets_ids() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        for (id, size) in [(1_u32, 0xf0_0000_u64), (2, 0x1000)] {
            let mut data = vec![1, 0, 0, 0];
            data.extend(size.to_le_bytes());
            let request = Request { data, ..tipc(111) };
            let reply = Session::invoke(&mut supervisor, &mut context, &request).unwrap();
            assert_eq!(reply.data, id.to_le_bytes());
        }
        assert_eq!(
            supervisor.graphics.native.lock().memories[&1].size,
            0xf0_0000
        );
        assert!(Session::invoke(&mut supervisor, &mut context, &tipc(111)).is_err());
        // Command 423 binds memory 2 to an address.
        let bind = |id: u32| {
            let mut data = id.to_le_bytes().to_vec();
            data.extend(0x20_0400_0000_u64.to_le_bytes());
            data.extend(0x2000_u64.to_le_bytes());
            data.extend([0; 12]);
            Request { data, ..tipc(423) }
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &bind(2)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(
            supervisor.graphics.native.lock().memories[&2],
            NativeMemory {
                size: 0x1000,
                address: Some(0x20_0400_0000)
            }
        );
        let error = Session::invoke(&mut supervisor, &mut context, &bind(3)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 423 with the unknown native memory 3"
        );
        // Command 112 destroys memory 2, once.
        let destroy = Request {
            data: 2_u32.to_le_bytes().to_vec(),
            ..tipc(112)
        };
        Session::invoke(&mut supervisor, &mut context, &destroy).unwrap();
        assert!(!supervisor.graphics.native.lock().memories.contains_key(&2));
        assert!(Session::invoke(&mut supervisor, &mut context, &destroy).is_err());
        // Command 114 binds memory 1 with the input of 423 without its last
        // 12 bytes.
        let mut bind_114 = bind(1);
        bind_114.data.truncate(0x14);
        bind_114.command = 114;
        bind_114.message_type = 16 + 114;
        let reply = Session::invoke(&mut supervisor, &mut context, &bind_114).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(
            supervisor.graphics.native.lock().memories[&1].address,
            Some(0x20_0400_0000)
        );
        // Command 429: pools of 3 and 1 images get the IDs 1 and 4.
        let image = |count: u32, memory: u32| {
            let mut words = [0_u32; 18];
            words[1] = 2;
            words[2] = 1279 | 719 << 16;
            words[4] = 4;
            words[5] = 80;
            words[6] = 1;
            words[7] = 2;
            words[16] = count;
            words[17] = memory;
            Request {
                data: words.iter().flat_map(|word| word.to_le_bytes()).collect(),
                ..tipc(429)
            }
        };
        for (count, id) in [(3, 1_u32), (0, 4), (1, 5)] {
            let reply = Session::invoke(&mut supervisor, &mut context, &image(count, 1)).unwrap();
            assert_eq!(reply.data, id.to_le_bytes());
        }
        // The images of a pool follow each other from the address of its
        // memory; an ID of no pool has no address.
        let native = &supervisor.graphics.native;
        let base = 0x20_0400_0000;
        let size = native.image_address(2).unwrap() - base;
        assert!(size > 0);
        assert_eq!(native.image_address(1), Some(base));
        assert_eq!(native.image_address(3), Some(base + 2 * size));
        assert_eq!(native.image_address(4), Some(base));
        assert_eq!(native.image_address(7), None);
        assert!(Session::invoke(&mut supervisor, &mut context, &image(1, 9)).is_err());
        let error = Session::invoke(&mut supervisor, &mut context, &image(u32::MAX, 1));
        assert_eq!(
            error.unwrap_err().to_string(),
            "unsupported: GraphicsSupervisor 429 with 4294967295 images, more than the IDs \
             after 6"
        );
        // Command 315 takes the images of command 429.
        let pool = |id: u32| Request {
            data: [id, 3].iter().flat_map(|word| word.to_le_bytes()).collect(),
            ..tipc(315)
        };
        let reply = Session::invoke(&mut supervisor, &mut context, &pool(1)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert!(Session::invoke(&mut supervisor, &mut context, &pool(6)).is_err());
        assert!(Session::invoke(&mut supervisor, &mut context, &pool(0)).is_err());
    }

    #[test]
    fn the_session_flag_is_clear() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(126)).unwrap();
        assert_eq!(reply.data, [0; 4]);
        assert_eq!(context.warnings.len(), 1);
    }

    #[test]
    fn the_client_handle_registers_once() {
        let mut context = TestContext::default();
        let mut supervisor = GraphicsSupervisor::default();
        let reply = Session::invoke(&mut supervisor, &mut context, &tipc(11)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let error = Session::invoke(&mut supervisor, &mut context, &tipc(11)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GraphicsSupervisor 11 (RegisterClientHandle) a second time"
        );
    }
}
