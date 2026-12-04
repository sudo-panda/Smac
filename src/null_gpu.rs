// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The null GPU: it runs the GPFIFO entries of a channel for their
//! semaphores only, and draws nothing. The work completes when it is
//! submitted.
//!
//! The formats are those of the NVIDIA class headers in open-gpu-doc (MIT
//! licence): the GPFIFO entries, the method headers and the host
//! semaphores of AMPERE_CHANNEL_GPFIFO_A (classes/host/clc56f.h), the report
//! semaphores of AMPERE_B (classes/3d/clc797.h) and AMPERE_COMPUTE_B
//! (classes/compute/clc7c0.h), with their inline-to-memory semaphores, and
//! the semaphore of AMPERE_DMA_COPY_B (classes/dma-copy/clc7b5.h).
//!
//! The null GPU runs SET_OBJECT, the semaphore releases and the semaphore
//! acquires that hold already. A write to GPU addresses that are not mapped
//! goes nowhere, with a warning, as in Eden (video_core/memory_manager.cpp,
//! WriteBlockImpl moves on for pages that are not mapped). A release with a timestamp, a reduction, a
//! report and an acquire that does not hold give an error that names them.
//! It ignores all other methods: they set state, draw, compute or copy, and
//! the null GPU does none of that, so memory that they write keeps its old
//! bytes.
//!
//! It also runs the QMDs of AMPERE_COMPUTE_B (classes/compute/
//! clc7c0qmd.h, QMD V03_00) for their releases, with their reductions
//! (`Qmds`): a QMD completes without its shader when it is scheduled and its
//! dependence count is 0.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::gpu_vm::{GpuMappings, SMALL_PAGE_SIZE};
use crate::hv::Error;
use crate::mme::{self, DataRam, MacroHost, Mme};
use crate::syncpoint::SyncPoints;

/// The guest memory of the null GPU, at guest virtual addresses, and its
/// warnings.
pub trait GpuMemory {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error>;
    fn warn(&mut self, text: String);
    /// The time since the process started.
    fn uptime(&self) -> std::time::Duration;
}

/// The frequency of GPU timestamps: 614.4 MHz, the GPU tick of Eden and
/// Lichii (common/cpu_features.h, GPUTickFreq), which they keep for Switch
/// 2 programs.
const GPU_TICK_FREQUENCY: u64 = 614_400_000;

/// The GPU timestamp of now, in ticks of `GPU_TICK_FREQUENCY` since the
/// process started.
fn gpu_timestamp(memory: &dyn GpuMemory) -> u64 {
    crate::clock::ticks(memory.uptime(), GPU_TICK_FREQUENCY)
}

/// The method address of SET_OBJECT, in words.
const SET_OBJECT: u32 = 0;
/// The host methods are below this method address, in words, on every
/// subchannel.
const HOST_METHODS: u32 = 0x40;

/// Host methods, in words (clc56f.h).
const SEMAPHORE_A: u32 = 0x10 / 4;
const SEMAPHORE_B: u32 = 0x14 / 4;
const SEMAPHORE_C: u32 = 0x18 / 4;
const SEMAPHORE_D: u32 = 0x1c / 4;
const SEM_ADDR_LO: u32 = 0x5c / 4;
const SEM_ADDR_HI: u32 = 0x60 / 4;
const SEM_PAYLOAD_LO: u32 = 0x64 / 4;
const SEM_PAYLOAD_HI: u32 = 0x68 / 4;
const SEM_EXECUTE: u32 = 0x6c / 4;

/// The classes of the engines (clc797.h, clc7c0.h and clc7b5.h).
const AMPERE_B: u32 = 0xc797;
const AMPERE_COMPUTE_B: u32 = 0xc7c0;
const AMPERE_DMA_COPY_B: u32 = 0xc7b5;

/// SET_REPORT_SEMAPHORE_A to _D of AMPERE_B and AMPERE_COMPUTE_B, in words.
const REPORT_SEMAPHORE_A: u32 = 0x1b00 / 4;
const REPORT_SEMAPHORE_B: u32 = 0x1b04 / 4;
const REPORT_SEMAPHORE_C: u32 = 0x1b08 / 4;
const REPORT_SEMAPHORE_D: u32 = 0x1b0c / 4;

/// SET_REPORT_SEMAPHORE_PAYLOAD_LOWER and _UPPER, SET_REPORT_SEMAPHORE_
/// ADDRESS_LOWER and _UPPER, and REPORT_SEMAPHORE_EXECUTE of AMPERE_B and
/// AMPERE_COMPUTE_B, in words.
const REPORT_PAYLOAD_LOWER: u32 = 0x158 / 4;
const REPORT_PAYLOAD_UPPER: u32 = 0x15c / 4;
const REPORT_ADDRESS_LOWER: u32 = 0x160 / 4;
const REPORT_ADDRESS_UPPER: u32 = 0x164 / 4;
const REPORT_SEMAPHORE_EXECUTE: u32 = 0x168 / 4;

/// The inline-to-memory LAUNCH_DMA and SET_I2M_SEMAPHORE_A to _C of
/// AMPERE_B and AMPERE_COMPUTE_B, in words.
const I2M_LAUNCH_DMA: u32 = 0x1b0 / 4;
/// The inline-to-memory transfer methods of AMPERE_B and AMPERE_COMPUTE_B
/// (clc797.h and clc7c0.h): LINE_LENGTH_IN (bytes), LINE_COUNT,
/// OFFSET_OUT_UPPER (16:0), OFFSET_OUT, PITCH_OUT and LOAD_INLINE_DATA, in
/// words.
const I2M_LINE_LENGTH_IN: u32 = 0x180 / 4;
const I2M_LINE_COUNT: u32 = 0x184 / 4;
const I2M_OFFSET_OUT_UPPER: u32 = 0x188 / 4;
const I2M_OFFSET_OUT: u32 = 0x18c / 4;
const I2M_PITCH_OUT: u32 = 0x190 / 4;
const I2M_LOAD_INLINE_DATA: u32 = 0x1b4 / 4;
const I2M_SEMAPHORE_A: u32 = 0x1dc / 4;
const I2M_SEMAPHORE_B: u32 = 0x1e0 / 4;
const I2M_SEMAPHORE_C: u32 = 0x1e4 / 4;

/// The semaphore methods of AMPERE_DMA_COPY_B, in words.
const DMA_SEMAPHORE_A: u32 = 0x240 / 4;
const DMA_SEMAPHORE_B: u32 = 0x244 / 4;

/// The data transfer methods of AMPERE_DMA_COPY_B (clc7b5.h), in words:
/// OFFSET_IN_UPPER (OFFSET_IN_LOWER, OFFSET_OUT_UPPER, OFFSET_OUT_LOWER,
/// PITCH_IN, PITCH_OUT, LINE_LENGTH_IN and LINE_COUNT follow),
/// SET_REMAP_CONST_A (CONST_B and SET_REMAP_COMPONENTS follow),
/// SET_DST_BLOCK_SIZE and SET_SRC_BLOCK_SIZE (WIDTH, HEIGHT, DEPTH, LAYER
/// and the packed ORIGIN follow each), and SRC_ORIGIN_X (SRC_ORIGIN_Y,
/// DST_ORIGIN_X and DST_ORIGIN_Y follow), which Mesa nvk uses from Pascal
/// on.
const DMA_OFFSET_IN_UPPER: u32 = 0x400 / 4;
const DMA_REMAP_CONST_A: u32 = 0x700 / 4;
const DMA_DST_BLOCK_SIZE: u32 = 0x70c / 4;
const DMA_SRC_BLOCK_SIZE: u32 = 0x728 / 4;
const DMA_SRC_ORIGIN_X: u32 = 0x744 / 4;
const DMA_SEMAPHORE_PAYLOAD: u32 = 0x248 / 4;
const DMA_SEMAPHORE_PAYLOAD_UPPER: u32 = 0x24c / 4;
const DMA_LAUNCH: u32 = 0x300 / 4;

/// The QMD methods of AMPERE_COMPUTE_B, in words (clc7c0.h).
const SET_QMD_VIRTUALIZATION_CONTROL: u32 = 0x29c / 4;
const SEND_PCAS_A: u32 = 0x2b4 / 4;
const SEND_PCAS_B: u32 = 0x2b8 / 4;
const SEND_SIGNALING_PCAS_B: u32 = 0x2bc / 4;
const SEND_SIGNALING_PCAS2_B: u32 = 0x2c0 / 4;
const SET_INLINE_QMD_ADDRESS_A: u32 = 0x318 / 4;
const SET_INLINE_QMD_ADDRESS_B: u32 = 0x31c / 4;
/// LOAD_INLINE_QMD_DATA(0); LOAD_INLINE_QMD_DATA(i) is `i` words after it.
const LOAD_INLINE_QMD_DATA: u32 = 0x320 / 4;
/// LOAD_INLINE_QMD_DATA(63), the last word of an inline QMD.
const LOAD_INLINE_QMD_DATA_LAST: u32 = LOAD_INLINE_QMD_DATA + QMD_WORDS as u32 - 1;

/// The number of u32 words of a QMD V03_00: its last field is
/// DEBUG_ID_LOWER, MW(2047:2016) (clc7c0qmd.h).
const QMD_WORDS: usize = 64;
const QMD_SIZE: usize = QMD_WORDS * 4;

/// A field MW(hi:lo) of a QMD: bits `lo` to `hi` of the QMD as an array of
/// u32 words (clc7c0qmd.h).
#[derive(Clone, Copy, Debug)]
struct Field {
    hi: u32,
    lo: u32,
}

const fn mw(hi: u32, lo: u32) -> Field {
    Field { hi, lo }
}

/// Fields of QMD V03_00 (clc7c0qmd.h, NVC7C0_QMDV03_00_*).
const IS_QUEUE: Field = mw(136, 136);
const REQUIRE_SCHEDULING_PCAS: Field = mw(140, 140);
const DEPENDENCE_COUNTER: Field = mw(157, 142);
const DEPENDENT_QMD0_POINTER: Field = mw(511, 480);
const DEPENDENT_QMD0_ENABLE: Field = mw(512, 512);
const DEPENDENT_QMD0_ACTION: Field = mw(515, 513);
const DEPENDENT_QMD1_ENABLE: Field = mw(517, 517);
const QMD_VERSION: Field = mw(579, 576);
const QMD_MAJOR_VERSION: Field = mw(583, 580);

/// The values of DEPENDENT_QMD0_ACTION.
const QMD_SCHEDULE: u32 = 1;
const QMD_INVALIDATE_COPY_SCHEDULE: u32 = 3;
const QMD_DECREMENT_DEPENDENCE: u32 = 4;

/// The release slots of QMD V03_00, by name and first bit: RELEASE0 at
/// MW(799:768), RELEASE1 at MW(927:896) and RELEASE2 at MW(1695:1664).
/// Lichii says that NVN2 patches RELEASE2, in word 52, for the syncs from
/// one queue to another (native_qmd.h, NativeQmdScheduler::ReleaseSlots;
/// NX2_NOTES.md row 60).
const RELEASE_SLOTS: [(&str, u32); 3] = [("RELEASE0", 768), ("RELEASE1", 896), ("RELEASE2", 1664)];

/// The fields of a release slot, from the first bit of the slot: each slot
/// has the fields of RELEASE0 at the same offsets.
const RELEASE_ADDRESS_LOWER: Field = mw(31, 0);
const RELEASE_ADDRESS_UPPER: Field = mw(39, 32);
const RELEASE_MEMBAR_TYPE: Field = mw(51, 51);
const RELEASE_REDUCTION_OP: Field = mw(54, 52);
const RELEASE_ENABLE: Field = mw(55, 55);
const RELEASE_REDUCTION_FORMAT: Field = mw(57, 56);
const RELEASE_REDUCTION_ENABLE: Field = mw(58, 58);
const RELEASE_TRAP_TYPE: Field = mw(60, 59);
const RELEASE_PAYLOAD64B: Field = mw(61, 61);
const RELEASE_STRUCTURE_SIZE: Field = mw(63, 62);
const RELEASE_PAYLOAD_LOWER: Field = mw(95, 64);

/// STRUCTURE_SIZE SEMAPHORE_ONE_WORD of a release slot.
const SEMAPHORE_ONE_WORD: u32 = 1;

/// The values of REDUCTION_OP of a release slot.
const RED_ADD: u32 = 0;
const RED_MIN: u32 = 1;
const RED_MAX: u32 = 2;
const RED_INC: u32 = 3;
const RED_DEC: u32 = 4;
const RED_AND: u32 = 5;
const RED_OR: u32 = 6;

/// The most QMD actions that one signal runs, with the actions of the
/// dependent QMDs, as in Lichii (native_qmd.h, NativeQmdScheduler::Signal).
/// A QMD whose dependent QMD is itself would run without end.
const QMD_CHAIN_LIMIT: usize = 256;

/// The most QMDs that the scheduler keeps, as in Lichii (native_qmd.h,
/// NativeQmdScheduler::Signal).
const QMD_TABLE_LIMIT: usize = 4096;

/// Whether the words of a GPFIFO entry go on after a word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Segment {
    Goes,
    End,
}

/// How the arguments of a method header go to the methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Each argument to the next method.
    Increasing,
    /// All arguments to the same method.
    NonIncreasing,
    /// The first argument to the method, the others to the next one.
    IncreaseOnce,
}

/// A method header whose arguments have not all come.
#[derive(Clone, Copy, Debug)]
struct Pending {
    subchannel: usize,
    method: u32,
    count: u32,
    mode: Mode,
    /// The number of arguments that came.
    done: u32,
}

/// An acquire that does not hold: the channel waits at its word.
#[derive(Clone, Copy, Debug)]
struct Block {
    method: &'static str,
    address: u64,
    value: u64,
    payload: u64,
}

impl Block {
    fn describe(&self) -> String {
        format!(
            "GPU {} acquire at {:#x}, which holds {:#x}, for {:#x}",
            self.method, self.address, self.value, self.payload
        )
    }
}

/// Submitted work of a channel, in the order that it runs.
#[derive(Clone, Copy, Debug)]
enum Work {
    /// A GPFIFO entry: the GPU address and the length in words of its
    /// pushbuffer, and the number of its words that ran.
    Entry {
        address: u64,
        length: u32,
        done: u32,
    },
    /// A wait until the sync point `id` reaches `value`.
    Wait { id: u32, value: u32 },
    /// The increment of the sync point `id` by `amount`, when the work
    /// before it is done.
    Increment { id: u32, amount: u32 },
}

/// The time that a channel waits before Smac writes a warning about it.
const LONG_WAIT: Duration = Duration::from_secs(2);

/// The state of the null GPU for one channel: the method header that waits
/// for arguments, the class of each subchannel, the values of the methods,
/// and the work that waits to run.
///
/// Switch 2 programs gate their command buffers with acquires that the CPU
/// releases after it wrote them (Lichii NX2_NOTES.md row 50). So a channel
/// whose acquire does not hold stops at the word of the acquire, and runs
/// it again when it resumes; it reads the rest of the pushbuffer again
/// then, as the CPU may have changed it.
#[derive(Debug, Default)]
pub struct Channel {
    pending: Option<Pending>,
    classes: [u32; 8],
    /// The value of each host method.
    host: HashMap<u32, u32>,
    /// The value of each engine method, by subchannel and method.
    engine: HashMap<(usize, u32), u32>,
    queue: VecDeque<Work>,
    /// The acquire that the last word that ran waits for, if it does not
    /// hold.
    blocked: Option<Block>,
    /// When the channel began to wait, and whether it wrote its warning.
    waits_since: Option<(Instant, bool)>,
    /// The QMDs, which the channels of a GPU share.
    qmds: Qmds,
    /// The inline-to-memory transfer that waits for its data, if one does.
    i2m: Option<I2m>,
    /// The macro code and start addresses of the MME of this channel. Each
    /// NVN queue uploads its own macro set, and the sets of two queues put
    /// different macros at the same instructions, so each channel keeps its
    /// own, as the graphics context of each channel holds its macro RAM.
    /// (Lichii shares one macro RAM between the channels of a process,
    /// channel_state.cpp, Nx2MacroContext.)
    mme: Arc<Mutex<Mme>>,
    /// The data RAM of the MME of this channel.
    data_ram: DataRam,
    /// The macro call whose parameters come: its subchannel, its macro and
    /// the values of CALL_MME_MACRO and CALL_MME_DATA. It runs when the
    /// method header of its parameters ends.
    macro_call: Option<(usize, u32, Vec<u32>)>,
    /// The constant buffer that each slot of each shader stage group binds:
    /// its GPU address and size (BIND_GROUP_CONSTANT_BUFFER, clc797.h).
    pub constant_buffers: [[Option<(u64, u32)>; CONSTANT_BUFFER_SLOTS]; BIND_GROUPS],
    /// True while a macro runs: its methods come to `call`, and the MME did
    /// their MME DMA work.
    in_macro: bool,
    /// True after DRAW_INDEX_BUFFER: the draw at END is indexed (Eden
    /// DrawManager, draw_indexed).
    indexed: bool,
    /// The last LOAD_CONSTANT_BUFFER write to each constant buffer, by its
    /// GPU address: a number that no other write has.
    constant_buffer_writes: HashMap<u64, u64>,
    /// The ID of the ZPASS_PIXEL_CNT sample counter of the channel, made on
    /// first use.
    sample_counter: OnceLock<u64>,
    /// The instance of the draw at END: BEGIN INSTANCE_ID (27:26) FIRST
    /// sets it to 0, SUBSEQUENT adds 1, and UNCHANGED keeps it (clc797.h).
    instance: u32,
}

/// END, DRAW_INDEX_BUFFER (the index count) and the other methods of a
/// draw of AMPERE_B (clc797.h), in words.
const END: u32 = 0x1614 / 4;
const DRAW_INDEX_BUFFER: u32 = 0x17e0 / 4;
const INDEX_BUFFER_A: u32 = 0x17c8 / 4;
const INDEX_BUFFER_E: u32 = 0x17d8 / 4;
const INDEX_BUFFER_F: u32 = 0x17dc / 4;
const VERTEX_ARRAY_START: u32 = 0xd74 / 4;
const DRAW_VERTEX_ARRAY: u32 = 0xd78 / 4;
const GLOBAL_BASE_VERTEX_INDEX: u32 = 0x1434 / 4;
const GLOBAL_BASE_INSTANCE_INDEX: u32 = 0x1438 / 4;
const CT_SELECT: u32 = 0x121c / 4;
const VIEWPORT_SCALE_X: u32 = 0xa00 / 4;
const VIEWPORT_Z_CLIP: u32 = 0xd7c / 4;
/// The depth and stencil methods of AMPERE_B (clc797.h), in words:
/// SET_ZT_A (SET_ZT_B and SET_ZT_FORMAT follow), SET_ZT_SIZE_A (SET_ZT_SIZE_B
/// follows), SET_ZT_SELECT, SET_DEPTH_TEST, SET_DEPTH_WRITE, SET_DEPTH_FUNC,
/// SET_STENCIL_TEST, SET_STENCIL_OP_FAIL (OP_ZFAIL, OP_ZPASS, FUNC,
/// FUNC_REF, FUNC_MASK and MASK follow), SET_TWO_SIDED_STENCIL_TEST,
/// SET_BACK_STENCIL_OP_FAIL (OP_ZFAIL, OP_ZPASS and FUNC follow),
/// SET_BACK_STENCIL_FUNC_REF (MASK and FUNC_MASK follow),
/// SET_Z_CLEAR_VALUE and SET_STENCIL_CLEAR_VALUE.
const ZT_A: u32 = 0xfe0 / 4;
/// SET_SCISSOR_ENABLE(0) of AMPERE_B (clc797.h), in words:
/// SET_SCISSOR_HORIZONTAL(0) (XMIN 15:0, XMAX 31:16) and
/// SET_SCISSOR_VERTICAL(0) (YMIN 15:0, YMAX 31:16) follow.
const SCISSOR_ENABLE: u32 = 0xe00 / 4;
/// SET_ZPASS_PIXEL_COUNT (ENABLE 0:0) and CLEAR_REPORT_VALUE (TYPE 4:0, 1
/// ZPASS_PIXEL_CNT) of AMPERE_B (clc797.h), in words, and the REPORT
/// values of SET_REPORT_SEMAPHORE_D that give the passed samples.
const ZPASS_PIXEL_COUNT: u32 = 0x1514 / 4;
/// SET_GLOBAL_RENDER_ENABLE_A and SET_RENDER_ENABLE_A of AMPERE_B
/// (clc797.h), in words: methods B (OFFSET_LOWER) and C (MODE 2:0) follow
/// each.
const GLOBAL_RENDER_ENABLE_A: u32 = 0x130 / 4;
const RENDER_ENABLE_A: u32 = 0x1550 / 4;
const CLEAR_REPORT_VALUE: u32 = 0x1530 / 4;
const REPORT_ZPASS_PIXEL_CNT: u32 = 0x02;
const REPORT_ZPASS_PIXEL_CNT64: u32 = 0x15;
const ZT_SIZE_A: u32 = 0x1228 / 4;
const ZT_SELECT: u32 = 0x1538 / 4;
const DEPTH_TEST: u32 = 0x12cc / 4;
const DEPTH_WRITE: u32 = 0x12e8 / 4;
const DEPTH_FUNC: u32 = 0x130c / 4;
const STENCIL_TEST: u32 = 0x1380 / 4;
const STENCIL_OP_FAIL: u32 = 0x1384 / 4;
const TWO_SIDED_STENCIL_TEST: u32 = 0x1594 / 4;
const BACK_STENCIL_OP_FAIL: u32 = 0x1598 / 4;
const BACK_STENCIL_FUNC_REF: u32 = 0xf54 / 4;
const Z_CLEAR_VALUE: u32 = 0xd90 / 4;
const STENCIL_CLEAR_VALUE: u32 = 0xda0 / 4;
/// The blend methods of AMPERE_B (clc797.h), in words:
/// SET_BLEND_STATE_PER_TARGET, SET_BLEND_CONST_RED (GREEN, BLUE and ALPHA
/// follow), SET_BLEND_SEPARATE_FOR_ALPHA, the common equation
/// (SET_BLEND_COLOR_OP, _COLOR_SOURCE_COEFF, _COLOR_DEST_COEFF, _ALPHA_OP,
/// _ALPHA_SOURCE_COEFF and _ALPHA_DEST_COEFF), SET_BLEND(i),
/// SET_BLEND_PER_TARGET_SEPARATE_FOR_ALPHA(j) (the equation of target j
/// follows it in the same order, 8 words a target), SET_CT_WRITE(i) and
/// SET_SINGLE_CT_WRITE_CONTROL.
const BLEND_STATE_PER_TARGET: u32 = 0x12e4 / 4;
const BLEND_CONST_RED: u32 = 0x131c / 4;
const BLEND_SEPARATE_FOR_ALPHA: u32 = 0x133c / 4;
const BLEND_EQUATION: [u32; 6] = [
    0x1340 / 4,
    0x1344 / 4,
    0x1348 / 4,
    0x134c / 4,
    0x1350 / 4,
    0x1358 / 4,
];
const BLEND: u32 = 0x1360 / 4;
const BLEND_PER_TARGET: u32 = 0x1e00 / 4;
const CT_WRITE: u32 = 0x1a00 / 4;
const SINGLE_CT_WRITE_CONTROL: u32 = 0xf90 / 4;
const VERTEX_ATTRIBUTE_A: u32 = 0x1160 / 4;
const VERTEX_STREAM_SIZE_A: u32 = 0x600 / 4;
const VERTEX_STREAM_A_FORMAT: u32 = 0x1c00 / 4;
const VERTEX_STREAM_INSTANCE_A: u32 = 0x1880 / 4;
const TEX_HEADER_POOL_A: u32 = 0x1574 / 4;

/// SET_CONSTANT_BUFFER_SELECTOR_B (ADDRESS_UPPER 7:0) and _C, and
/// LOAD_CONSTANT_BUFFER_OFFSET (15:0) and LOAD_CONSTANT_BUFFER(0) to (15)
/// of AMPERE_B (clc797.h), in words.
const CONSTANT_BUFFER_SELECTOR_B: u32 = 0x2384 / 4;
const CONSTANT_BUFFER_SELECTOR_C: u32 = 0x2388 / 4;
const LOAD_CONSTANT_BUFFER_OFFSET: u32 = 0x238c / 4;
const LOAD_CONSTANT_BUFFER: u32 = 0x2390 / 4;
const LOAD_CONSTANT_BUFFER_LAST: u32 = 0x23cc / 4;

/// SET_CONSTANT_BUFFER_SELECTOR_A (SIZE 16:0) and BIND_GROUP_CONSTANT_BUFFER(0)
/// (VALID 0:0, SHADER_SLOT 8:4) of AMPERE_B (clc797.h), in words, and the
/// distance between two bind groups. Groups 0 to 4 are the shader stages,
/// with 18 constant buffer slots each (SHADER_SLOT is 5 bits; NVIDIA GPUs
/// have 18 slots).
const CONSTANT_BUFFER_SELECTOR_A: u32 = 0x2380 / 4;
const BIND_GROUP_CONSTANT_BUFFER: u32 = 0x2410 / 4;
const BIND_GROUP_STRIDE: u32 = 0x20 / 4;
pub const BIND_GROUPS: usize = 5;
pub const CONSTANT_BUFFER_SLOTS: usize = 18;

/// BEGIN and SET_PIPELINE_SHADER(0) of AMPERE_B (clc797.h), in words, and
/// the distance between the methods of two pipeline stages. In each stage:
/// SET_PIPELINE_SHADER (ENABLE 0:0, TYPE 7:4), then
/// SET_PIPELINE_PROGRAM_ADDRESS_A (UPPER 7:0) at 0x14 and _B at 0x18.
const BEGIN: u32 = 0x1618 / 4;

/// CLEAR_SURFACE and SET_COLOR_CLEAR_VALUE(0) of AMPERE_B (clc797.h), in
/// words.
const CLEAR_SURFACE: u32 = 0x19d0 / 4;
const COLOR_CLEAR_VALUE: u32 = 0xd80 / 4;
const PIPELINE_SHADER: u32 = 0x2000 / 4;
const PIPELINE_STRIDE: u32 = 0x40 / 4;
const PIPELINES: u32 = 6;

/// SET_FALCON04 of AMPERE_B (clc797.h), in words, and
/// SET_MME_SHADOW_SCRATCH(0).
const SET_FALCON04: u32 = 0x2310 / 4;
const MME_SCRATCH_0: u32 = 0x3400 / 4;

/// The MME upload methods of AMPERE_B and AMPERE_COMPUTE_B, from
/// LOAD_MME_INSTRUCTION_RAM_POINTER to LOAD_MME_START_ADDRESS_RAM (clc797.h
/// and clc7c0.h), in words.
const MME_UPLOAD: std::ops::RangeInclusive<u32> = 0x114 / 4..=0x120 / 4;

/// The MME DMA methods, from SET_MME_MEM_ADDRESS_A to MME_DMA_SYNC
/// (clc797.h), in words.
const MME_DMA: std::ops::RangeInclusive<u32> = 0x550 / 4..=0x570 / 4;

/// The host of a macro of a channel: it runs the emitted methods on the
/// subchannel of the call.
struct MacroRunner<'a> {
    channel: &'a mut Channel,
    subchannel: usize,
    mappings: &'a GpuMappings,
    memory: &'a mut dyn GpuMemory,
}

impl MacroHost for MacroRunner<'_> {
    fn emit(&mut self, method: u32, value: u32) -> Result<(), Error> {
        self.channel
            .call(self.subchannel, method, value, self.mappings, self.memory)
    }

    fn state(&mut self, method: u32) -> Result<u32, Error> {
        Ok(self.channel.engine_value(self.subchannel, method))
    }

    fn read(&mut self, address: u64, words: &mut [u32]) -> Result<(), Error> {
        let bytes = read_gpu(self.mappings, self.memory, address, words.len() * 4)
            .map_err(|error| within(error, format!("an MME DMA read of {} words", words.len())))?;
        for (word, bytes) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        Ok(())
    }
}

/// An inline-to-memory transfer: LAUNCH_DMA starts it, LOAD_INLINE_DATA
/// gives its bytes, and when all have come the engine writes them, line by
/// line, then releases the semaphore of the launch (clc7c0.h, LAUNCH_DMA
/// and LOAD_INLINE_DATA).
#[derive(Clone, Debug)]
struct I2m {
    subchannel: usize,
    launch: u32,
    address: u64,
    line_length: u32,
    line_count: u32,
    pitch: u32,
    data: Vec<u8>,
}

impl I2m {
    /// The bytes of the transfer.
    fn size(&self) -> usize {
        self.line_length as usize * self.line_count as usize
    }
}

/// The channels of the null GPU, by the sync point of each channel, which
/// the nvdrv sessions and the GPU task share, and their QMDs.
#[derive(Clone, Debug, Default)]
pub struct Channels {
    channels: Arc<Mutex<BTreeMap<u32, Channel>>>,
    qmds: Qmds,
}

impl Channels {
    /// Runs `change` on the channel of the sync point `id`, a new channel
    /// if it has none.
    pub fn with<R>(&self, id: u32, change: impl FnOnce(&mut Channel) -> R) -> R {
        let qmds = &self.qmds;
        change(self.lock().entry(id).or_insert_with(|| Channel {
            qmds: qmds.clone(),
            ..Channel::default()
        }))
    }

    /// A line for each channel, for reports: its sync point, the number of
    /// pieces of work that wait, and the acquire or the wait that stops it.
    pub fn report(&self) -> Vec<String> {
        self.lock()
            .iter()
            .map(|(id, channel)| {
                let front = channel.queue.front().map(|work| format!("{work:x?}"));
                format!(
                    "GPU channel of sync point {id}: {} pieces of work wait{}{}",
                    channel.queue.len(),
                    front.map_or(String::new(), |front| format!(", first {front}")),
                    channel
                        .blocked
                        .map_or(String::new(), |block| format!(", {}", block.describe())),
                )
            })
            .collect()
    }

    /// A line for each QMD that waits or has count changes, for reports.
    pub fn qmd_report(&self) -> Vec<String> {
        let states = self
            .qmds
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut lines: Vec<String> = states
            .iter()
            .filter(|(_, state)| {
                !matches!(
                    state,
                    QmdState::Completed { deferred: 0 } | QmdState::Unscheduled { deferred: 0 }
                )
            })
            .map(|(address, state)| format!("QMD {address:#x}: {state:?}"))
            .collect();
        lines.sort();
        lines.push(format!("{} QMDs in the table", states.len()));
        lines
    }

    /// Removes the channel of the sync point `id`, with its work.
    pub fn remove(&self, id: u32) {
        self.lock().remove(&id);
    }

    /// Runs the work of the channels until none of them can go on: work of
    /// one channel can release what another one waits for.
    pub fn pump_all(
        &self,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
        syncpoints: &SyncPoints,
    ) -> Result<(), Error> {
        // Between submissions the CPU can write the memory that the Metal
        // GPU copied for the draws of its batch.
        if let Some(gpu) = crate::metal_gpu::metal_gpu() {
            gpu.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget_copies();
        }
        let mut channels = self.lock();
        loop {
            let mut ran = false;
            for channel in channels.values_mut().filter(|channel| !channel.is_idle()) {
                ran |= channel.pump(mappings, memory, syncpoints)?;
            }
            if !ran {
                return Ok(());
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<u32, Channel>> {
        self.channels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Channel {
    /// Queues the GPFIFO `entries`, 8 bytes each. NOP control entries do
    /// nothing; other control entries give an error.
    pub fn queue_entries(&mut self, entries: &[u8]) -> Result<(), Error> {
        for entry in entries.as_chunks::<8>().0 {
            let entry0 = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let entry1 = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            // GP_ENTRY1_LENGTH 30:10; a length of 0 is a control entry
            // with GP_ENTRY1_OPCODE 7:0, of which NOP is 0.
            let length = (entry1 >> 10) & 0x1f_ffff;
            if length == 0 {
                if entry1 & 0xff != 0 {
                    return Err(Error::Unsupported(format!(
                        "GPU control entry with the opcode {:#x}",
                        entry1 & 0xff
                    )));
                }
                continue;
            }
            // GP_ENTRY0_GET 31:2 and GP_ENTRY1_GET_HI 7:0.
            let address = u64::from(entry0 & !3) | u64::from(entry1 & 0xff) << 32;
            self.queue.push_back(Work::Entry {
                address,
                length,
                done: 0,
            });
        }
        Ok(())
    }

    /// Queues a wait until the sync point `id` reaches `value`.
    pub fn queue_wait(&mut self, id: u32, value: u32) {
        self.queue.push_back(Work::Wait { id, value });
    }

    /// Queues the increment of the sync point `id` by `amount`.
    pub fn queue_increment(&mut self, id: u32, amount: u32) {
        self.queue.push_back(Work::Increment { id, amount });
    }

    /// True if the channel has no work that waits.
    pub fn is_idle(&self) -> bool {
        self.queue.is_empty()
    }

    /// Runs the queued work until it is done, or until an acquire or a
    /// wait does not hold, and gives true if some work ran. Pushbuffers are
    /// at GPU addresses of `mappings` in `memory`. A channel that waits
    /// longer than `LONG_WAIT` writes a warning once.
    pub fn pump(
        &mut self,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
        syncpoints: &SyncPoints,
    ) -> Result<bool, Error> {
        let mut ran = false;
        while let Some(&work) = self.queue.front() {
            match work {
                Work::Entry {
                    address,
                    length,
                    done,
                } => {
                    let start = address + u64::from(done) * 4;
                    let words = read_gpu(mappings, memory, start, (length - done) as usize * 4)
                        .map_err(|error| {
                            within(
                                error,
                                format!("a GPFIFO entry of {length} words at {address:#x}"),
                            )
                        })?;
                    for (index, word) in words.as_chunks::<4>().0.iter().enumerate() {
                        let pending = self.pending;
                        self.blocked = None;
                        let segment = self.push(u32::from_le_bytes(*word), mappings, memory)?;
                        if let Some(block) = self.blocked {
                            // The word runs again when the channel resumes.
                            self.pending = pending;
                            self.queue[0] = Work::Entry {
                                address,
                                length,
                                done: done + index as u32,
                            };
                            self.note_wait(memory, &block.describe());
                            return Ok(ran || index > 0);
                        }
                        if segment == Segment::End {
                            break;
                        }
                    }
                }
                Work::Wait { id, value } => {
                    if !syncpoints.reached(id, value) {
                        let what = format!("GPU wait for the sync point {id} to reach {value}");
                        self.note_wait(memory, &what);
                        return Ok(ran);
                    }
                }
                Work::Increment { id, amount } => syncpoints.complete(id, amount),
            }
            self.queue.pop_front();
            self.waits_since = None;
            ran = true;
        }
        Ok(ran)
    }

    /// Notes that the channel waits for `what`, with a warning once when
    /// it waited longer than `LONG_WAIT`.
    fn note_wait(&mut self, memory: &mut dyn GpuMemory, what: &str) {
        let now = Instant::now();
        let (since, warned) = self.waits_since.get_or_insert((now, false));
        if !*warned && now.duration_since(*since) >= LONG_WAIT {
            *warned = true;
            memory.warn(format!(
                "{what}: the channel waits for more than {} s",
                LONG_WAIT.as_secs()
            ));
        }
    }

    /// Notes the acquire of `method` at `address`, which reads `value`, for
    /// `payload`: if it does not hold, the channel waits at its word.
    fn acquire(
        &mut self,
        holds: bool,
        method: &'static str,
        address: u64,
        value: u64,
        payload: u64,
    ) {
        if !holds {
            self.blocked = Some(Block {
                method,
                address,
                value,
                payload,
            });
        }
    }

    /// Runs the GPFIFO `entries` at once, for the tests: an acquire that
    /// does not hold is an error, as no other work can change it there.
    #[cfg(test)]
    pub fn run(
        &mut self,
        entries: &[u8],
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        self.queue_entries(entries)?;
        let syncpoints = SyncPoints::default();
        self.pump(mappings, memory, &syncpoints)?;
        if !self.queue.is_empty() {
            let block = self.blocked.map(|block| block.describe());
            return Err(Error::Unsupported(format!(
                "{}: no work changes it",
                block.unwrap_or_else(|| "GPU wait".to_string())
            )));
        }
        Ok(())
    }

    /// Takes the next word of a pushbuffer: an argument of the pending
    /// method header, or a new method header (clc56f.h, NVC56F_DMA_*).
    /// Gives `Segment::End` for END_PB_SEGMENT, which ends the words of the
    /// entry.
    fn push(
        &mut self,
        word: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<Segment, Error> {
        if let Some(mut pending) = self.pending.take() {
            let method = match pending.mode {
                Mode::Increasing => pending.method + pending.done,
                Mode::NonIncreasing => pending.method,
                Mode::IncreaseOnce => pending.method + pending.done.min(1),
            };
            pending.done += 1;
            if pending.done < pending.count {
                self.pending = Some(pending);
            }
            self.call(pending.subchannel, method, word, mappings, memory)?;
            if self.pending.is_none() {
                self.run_macro(mappings, memory)?;
            }
            return Ok(Segment::Goes);
        }
        // SEC_OP 31:29, METHOD_ADDRESS 11:0, SUBCHANNEL 15:13 and
        // METHOD_COUNT or IMMD_DATA 28:16.
        let subchannel = ((word >> 13) & 7) as usize;
        let method = word & 0xfff;
        let count = (word >> 16) & 0x1fff;
        let mode = match word >> 29 {
            // GRP0_USE_TERT and GRP2_USE_TERT, with TERT_OP 17:16: 0 is the
            // old increasing or non-increasing header, with
            // METHOD_ADDRESS_OLD 12:2 and METHOD_COUNT_OLD 28:18. The other
            // TERT_OP values of GRP0 set the mask of the subdevices, and the
            // GPU is one device; clc56f.h defines no other value for GRP2.
            operation @ (0 | 2) => {
                if (word >> 16) & 3 != 0 {
                    if operation == 2 {
                        return Err(Error::Unsupported(format!(
                            "GPU method header {word:#010x}: GRP2_USE_TERT with an undefined \
                             TERT_OP"
                        )));
                    }
                    return Ok(Segment::Goes);
                }
                let mode = if operation == 0 {
                    Mode::Increasing
                } else {
                    Mode::NonIncreasing
                };
                let old = Pending {
                    subchannel,
                    method: (word >> 2) & 0x7ff,
                    count: (word >> 18) & 0x7ff,
                    mode,
                    done: 0,
                };
                self.pending = (old.count > 0).then_some(old);
                return Ok(Segment::Goes);
            }
            1 => Mode::Increasing,
            3 => Mode::NonIncreasing,
            // IMMD_DATA_METHOD: the data is in the header.
            4 => {
                self.call(subchannel, method, count, mappings, memory)?;
                self.run_macro(mappings, memory)?;
                return Ok(Segment::Goes);
            }
            5 => Mode::IncreaseOnce,
            7 => return Ok(Segment::End),
            _ => {
                return Err(Error::Unsupported(format!(
                    "GPU method header {word:#010x} with a reserved operation"
                )));
            }
        };
        self.pending = (count > 0).then_some(Pending {
            subchannel,
            method,
            count,
            mode,
            done: 0,
        });
        Ok(Segment::Goes)
    }

    /// The color target `target` of `subchannel` (SET_COLOR_TARGET_A to
    /// FORMAT, clc797.h).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn color_target(&self, subchannel: usize, target: u32) -> crate::metal_gpu::TargetDesc {
        let value = |method: u32| self.engine_value(subchannel, method);
        let base = (0x800 + target * 0x40) / 4;
        crate::metal_gpu::TargetDesc {
            address: u64::from(value(base) & 0xff) << 32 | u64::from(value(base + 1)),
            width: value(base + 2) & 0xfff_ffff,
            height: value(base + 3) & 0x1_ffff,
            format: value(base + 4) & 0xff,
            depth: false,
        }
    }

    /// Whether draws and clears on `subchannel` render: both
    /// SET_GLOBAL_RENDER_ENABLE_C and SET_RENDER_ENABLE_C MODE (2:0) must
    /// allow it (clc797.h). FALSE (0) and TRUE (1) decide alone;
    /// RENDER_IF_EQUAL (3) and RENDER_IF_NOT_EQUAL (4) compare the u64 at
    /// the address of methods A and B with the u64 16 bytes after it, as
    /// Mesa nvk lays them out (nvk_cmd_draw.c,
    /// nvk_cmd_begin_cond_render_copy_engine). A mode that the program never
    /// set is TRUE, the value that nvk sets at start.
    fn render_enabled(
        &self,
        subchannel: usize,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<bool, Error> {
        for a in [GLOBAL_RENDER_ENABLE_A, RENDER_ENABLE_A] {
            let Some(&mode) = self.engine.get(&(subchannel, a + 2)) else {
                continue;
            };
            let address = u64::from(self.engine_value(subchannel, a) & 0xff) << 32
                | u64::from(self.engine_value(subchannel, a + 1));
            let enabled = match mode & 7 {
                0 => false,
                1 => true,
                3 | 4 => {
                    let mut bytes = [0; 24];
                    read_gpu_into(mappings, memory, address, &mut bytes)?;
                    let first = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                    let second = u64::from_le_bytes(bytes[16..].try_into().unwrap());
                    (first == second) == (mode & 7 == 3)
                }
                mode => {
                    return Err(Error::Unsupported(format!(
                        "GPU render enable mode {mode} at {address:#x}"
                    )));
                }
            };
            if !enabled {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// END on `subchannel`: `draw` runs if render enable allows it, while
    /// the registers still hold the state of the draw. Then END ends the
    /// indexed draw of DRAW_INDEX_BUFFER, as Eden DrawManager::DrawEnd does
    /// after its draw.
    fn end(
        &mut self,
        subchannel: usize,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
        draw: impl FnOnce(&Self, &mut dyn GpuMemory),
    ) -> Result<(), Error> {
        let drawn = self
            .render_enabled(subchannel, mappings, memory)
            .map(|enabled| {
                if enabled {
                    draw(self, memory);
                }
            });
        self.indexed = false;
        drawn
    }

    /// The ID of the sample counter of the channel.
    fn sample_counter(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        *self
            .sample_counter
            .get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The samples that passed the tests since the counter was cleared:
    /// those that the Metal GPU counts, or 0 for the null GPU, which draws
    /// no pixels.
    fn passed_samples(&self) -> u64 {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(gpu) = crate::metal_gpu::metal_gpu() {
            return gpu
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .samples(self.sample_counter());
        }
        0
    }

    /// The depth target of `subchannel`, if SET_ZT_SELECT TARGET_COUNT is
    /// 1: SET_ZT_A/B (address), SET_ZT_FORMAT and SET_ZT_SIZE_A/B
    /// (clc797.h).
    fn depth_target(&self, subchannel: usize) -> Option<crate::metal_gpu::TargetDesc> {
        let value = |method: u32| self.engine_value(subchannel, method);
        (value(ZT_SELECT) & 1 == 1).then(|| crate::metal_gpu::TargetDesc {
            address: u64::from(value(ZT_A) & 0xff) << 32 | u64::from(value(ZT_A + 1)),
            width: value(ZT_SIZE_A) & 0xfff_ffff,
            height: value(ZT_SIZE_A + 1) & 0x3_ffff,
            format: value(ZT_A + 2) & 0xff,
            depth: true,
        })
    }

    /// The depth and stencil state of a draw on `subchannel` (clc797.h:
    /// SET_DEPTH_TEST, SET_DEPTH_WRITE, SET_DEPTH_FUNC, SET_STENCIL_TEST,
    /// the front stencil methods from SET_STENCIL_OP_FAIL, and the back
    /// ones if SET_TWO_SIDED_STENCIL_TEST).
    fn depth_state(&self, subchannel: usize) -> Option<crate::metal_draw::DepthState> {
        use crate::metal_draw::{DepthState, StencilFace};
        let value = |method: u32| self.engine_value(subchannel, method);
        let target = self.depth_target(subchannel)?;
        let front = StencilFace {
            fail: value(STENCIL_OP_FAIL),
            depth_fail: value(STENCIL_OP_FAIL + 1),
            pass: value(STENCIL_OP_FAIL + 2),
            func: value(STENCIL_OP_FAIL + 3),
            reference: value(STENCIL_OP_FAIL + 4) & 0xff,
            func_mask: value(STENCIL_OP_FAIL + 5) & 0xff,
            mask: value(STENCIL_OP_FAIL + 6) & 0xff,
        };
        let back = if value(TWO_SIDED_STENCIL_TEST) & 1 == 1 {
            StencilFace {
                fail: value(BACK_STENCIL_OP_FAIL),
                depth_fail: value(BACK_STENCIL_OP_FAIL + 1),
                pass: value(BACK_STENCIL_OP_FAIL + 2),
                func: value(BACK_STENCIL_OP_FAIL + 3),
                reference: value(BACK_STENCIL_FUNC_REF) & 0xff,
                mask: value(BACK_STENCIL_FUNC_REF + 1) & 0xff,
                func_mask: value(BACK_STENCIL_FUNC_REF + 2) & 0xff,
            }
        } else {
            front
        };
        Some(DepthState {
            target,
            test: value(DEPTH_TEST) & 1 == 1,
            write: value(DEPTH_WRITE) & 1 == 1,
            func: value(DEPTH_FUNC),
            stencil: (value(STENCIL_TEST) & 1 == 1).then_some([front, back]),
        })
    }

    /// END with the Metal GPU (metal_draw.rs): draws with the state of the
    /// registers of `subchannel`. A draw that the Metal GPU cannot do is
    /// skipped, with a warning for each reason once: the null GPU keeps
    /// the memory, semaphores and sync points right, so only its pixels
    /// are missing.
    fn metal_draw(&self, subchannel: usize, mappings: &GpuMappings, memory: &mut dyn GpuMemory) {
        let Some(gpu) = crate::metal_gpu::metal_gpu() else {
            return;
        };
        let state = self.draw_state(subchannel);
        let mut gpu = gpu.lock().unwrap_or_else(PoisonError::into_inner);
        let mut read = |at: u64, bytes: &mut [u8]| {
            is_mapped(mappings, at, bytes.len() as u64)
                && read_gpu_into(mappings, memory, at, bytes).is_ok()
        };
        let result = match state {
            Ok(state) => gpu
                .draw(&state, &mut read)
                .map_err(|error| error.to_string()),
            Err(why) => Err(why),
        };
        if let Err(why) = result
            && gpu.first_warning(&why)
        {
            memory.warn(format!("the Metal GPU skips a draw: {why}"));
        }
    }

    /// The state of the draw at END on `subchannel` (clc797.h; Eden
    /// DrawManager::DrawEnd).
    fn draw_state(&self, subchannel: usize) -> Result<crate::metal_draw::DrawState, String> {
        use crate::metal_draw::{Blend, DrawState, IndexBuffer, Stream};
        let value = |method: u32| self.engine_value(subchannel, method);
        let float = |method: u32| f32::from_bits(value(method));
        let select = value(CT_SELECT);
        let mut targets = Vec::new();
        for n in 0..(select & 0xf) {
            let target = self.color_target(subchannel, select >> (4 + 3 * n) & 7);
            if target.format == 0 {
                // Disabled targets at the end of the list take no
                // attachment; the outputs for them go nowhere.
                if (n + 1..(select & 0xf)).any(|later| {
                    self.color_target(subchannel, select >> (4 + 3 * later) & 7)
                        .format
                        != 0
                }) {
                    return Err(format!("color target {n} of {select:#x} is disabled"));
                }
                break;
            }
            targets.push(target);
        }
        let mut programs = [None; 2];
        for stage in 0..PIPELINES {
            let base = PIPELINE_SHADER + stage * PIPELINE_STRIDE;
            let shader = value(base);
            let address =
                u64::from(value(base + 0x14 / 4) & 0xff) << 32 | u64::from(value(base + 0x18 / 4));
            match (shader & 1, shader >> 4 & 0xf) {
                (1, 1) => programs[0] = Some(address),
                (1, 5) => programs[1] = Some(address),
                (1, kind) => return Err(format!("the shader stage type {kind}")),
                _ => {}
            }
        }
        let [Some(vertex_program), Some(pixel_program)] = programs else {
            return Err("a draw without a vertex or a pixel program".into());
        };
        let index_buffer = self.indexed.then(|| IndexBuffer {
            address: u64::from(value(INDEX_BUFFER_A) & 0xff) << 32
                | u64::from(value(INDEX_BUFFER_A + 1)),
            size_log2: value(INDEX_BUFFER_E) & 3,
            first: value(INDEX_BUFFER_F),
        });
        let (first, count) = if self.indexed {
            (0, value(DRAW_INDEX_BUFFER))
        } else {
            (value(VERTEX_ARRAY_START), value(DRAW_VERTEX_ARRAY))
        };
        let mut streams = [Stream::default(); 16];
        for (j, stream) in streams.iter_mut().enumerate() {
            let j = j as u32;
            let format = value(VERTEX_STREAM_A_FORMAT + 4 * j);
            *stream = Stream {
                address: u64::from(value(VERTEX_STREAM_A_FORMAT + 4 * j + 1) & 0xff) << 32
                    | u64::from(value(VERTEX_STREAM_A_FORMAT + 4 * j + 2)),
                size: u64::from(value(VERTEX_STREAM_SIZE_A + 2 * j) & 0xff) << 32
                    | u64::from(value(VERTEX_STREAM_SIZE_A + 2 * j + 1)),
                stride: format & 0xfff,
                enabled: format >> 12 & 1 == 1,
                instanced: value(VERTEX_STREAM_INSTANCE_A + j) & 1 == 1,
                // SET_VERTEX_STREAM_A_FREQUENCY.
                divisor: value(VERTEX_STREAM_A_FORMAT + 4 * j + 3),
            };
        }
        let per_target = value(BLEND_STATE_PER_TARGET) & 1 == 1;
        let single_write = value(SINGLE_CT_WRITE_CONTROL) & 1 == 1;
        let blends = (0..targets.len() as u32)
            .map(|n| {
                let (separate, equation) = if per_target {
                    let base = BLEND_PER_TARGET + 8 * n;
                    (value(base), [1, 2, 3, 4, 5, 6].map(|i| value(base + i)))
                } else {
                    (value(BLEND_SEPARATE_FOR_ALPHA), BLEND_EQUATION.map(&value))
                };
                let [
                    color_op,
                    color_source,
                    color_dest,
                    mut alpha_op,
                    mut alpha_source,
                    mut alpha_dest,
                ] = equation;
                // Without SEPARATE_FOR_ALPHA, alpha blends as the color does.
                if separate & 1 == 0 {
                    (alpha_op, alpha_source, alpha_dest) = (color_op, color_source, color_dest);
                }
                Blend {
                    enabled: value(BLEND + n) & 1 == 1,
                    color_op,
                    color_source,
                    color_dest,
                    alpha_op,
                    alpha_source,
                    alpha_dest,
                    write: value(CT_WRITE + if single_write { 0 } else { n }),
                }
            })
            .collect();
        let scissor = (value(SCISSOR_ENABLE) & 1 == 1).then(|| {
            let (horizontal, vertical) = (value(SCISSOR_ENABLE + 1), value(SCISSOR_ENABLE + 2));
            [
                horizontal & 0xffff,
                horizontal >> 16,
                vertical & 0xffff,
                vertical >> 16,
            ]
        });
        Ok(DrawState {
            depth: self.depth_state(subchannel),
            sample_counter: (value(ZPASS_PIXEL_COUNT) & 1 == 1).then(|| self.sample_counter()),
            scissor,
            topology: value(BEGIN) & 0xffff,
            blends,
            blend_constant: [0, 1, 2, 3].map(|i| float(BLEND_CONST_RED + i)),
            first,
            count,
            base_vertex: value(GLOBAL_BASE_VERTEX_INDEX) as i32,
            base_instance: self.instance + value(GLOBAL_BASE_INSTANCE_INDEX),
            index_buffer,
            targets,
            viewport: [0, 1, 2, 3, 4, 5].map(|i| float(VIEWPORT_SCALE_X + i)),
            depth_minus_one_to_one: value(VIEWPORT_Z_CLIP) & 1 == 0,
            vertex_program,
            pixel_program,
            vertex_constant_buffers: self.constant_buffers[0].to_vec(),
            pixel_constant_buffers: self.constant_buffers[4].to_vec(),
            constant_buffer_writes: [0, 4].map(|group| {
                self.constant_buffers[group]
                    .iter()
                    .map(|bound| {
                        bound
                            .and_then(|(address, _)| self.constant_buffer_writes.get(&address))
                            .copied()
                            .unwrap_or(0)
                    })
                    .collect()
            }),
            attributes: std::array::from_fn(|i| value(VERTEX_ATTRIBUTE_A + i as u32)),
            streams,
            texture_headers: u64::from(value(TEX_HEADER_POOL_A) & 0xff) << 32
                | u64::from(value(TEX_HEADER_POOL_A + 1)),
        })
    }

    /// CLEAR_SURFACE with the Metal GPU (metal_gpu.rs): R, G, B and A
    /// ENABLE at 5:2 and MRT_SELECT at 9:6 (clc797.h). Depth and stencil
    /// clears, and clears of some of the channels, give an error.
    /// CLEAR_SURFACE with the Metal GPU. A clear that the Metal GPU cannot
    /// do is skipped with a warning for each reason once, as draws are
    /// (`metal_draw`).
    fn metal_clear(
        &self,
        subchannel: usize,
        value: u32,
        color: [u32; 4],
        memory: &mut dyn GpuMemory,
    ) {
        let Some(gpu) = crate::metal_gpu::metal_gpu() else {
            return;
        };
        // R_ENABLE 2:2 to A_ENABLE 5:5, and MRT_SELECT 9:6.
        let channels = value >> 2 & 0xf;
        let mut gpu = gpu.lock().unwrap_or_else(PoisonError::into_inner);
        let desc = self.color_target(subchannel, value >> 6 & 0xf);
        let mut result = match channels {
            0 => Ok(()),
            0xf => gpu.clear(desc, color),
            _ => gpu.clear_masked(desc, color, channels),
        };
        // Z_ENABLE 0:0 and STENCIL_ENABLE 1:1.
        if value & 3 != 0
            && let Some(desc) = self.depth_target(subchannel)
        {
            let depth = (value & 1 == 1)
                .then(|| f32::from_bits(self.engine_value(subchannel, Z_CLEAR_VALUE)));
            let stencil =
                (value & 2 == 2).then(|| self.engine_value(subchannel, STENCIL_CLEAR_VALUE) & 0xff);
            result = result.and(gpu.clear_depth(desc, depth, stencil));
        }
        if let Err(error) = result {
            let why = error.to_string();
            if gpu.first_warning(&why) {
                memory.warn(format!("the Metal GPU skips a clear: {why}"));
            }
        }
    }

    /// A description of the color targets of `subchannel`, for the capture:
    /// SET_CT_SELECT (TARGET_COUNT 3:0) and, for each target,
    /// SET_COLOR_TARGET_A/B (address), WIDTH, HEIGHT and FORMAT (clc797.h).
    fn color_targets(&self, subchannel: usize, what: &str) -> String {
        let value = |method: u32| self.engine_value(subchannel, method);
        let count = value(0x121c / 4) & 0xf;
        let mut text = format!("{what}: {count} color targets");
        for target in 0..count.max(1) {
            let base = (0x800 + target * 0x40) / 4;
            let address = u64::from(value(base) & 0xff) << 32 | u64::from(value(base + 1));
            text += &format!(
                "; {address:#x} {}x{} format {:#x}",
                value(base + 2) & 0xfff_ffff,
                value(base + 3) & 0x1_ffff,
                value(base + 4) & 0xff
            );
        }
        text
    }

    /// For `SMAC_GPU_CAPTURE` (gpu_capture.rs): counts a draw and saves the
    /// programs of its enabled pipeline stages.
    fn capture_draw(&self, subchannel: usize, mappings: &GpuMappings, memory: &mut dyn GpuMemory) {
        let Some(capture) = crate::gpu_capture::capture() else {
            return;
        };
        capture.draw();
        capture.target(self.color_targets(subchannel, "draw"));
        for stage in 0..PIPELINES {
            let base = PIPELINE_SHADER + stage * PIPELINE_STRIDE;
            let shader = self.engine_value(subchannel, base);
            if shader & 1 == 0 {
                continue;
            }
            let address = u64::from(self.engine_value(subchannel, base + 0x14 / 4) & 0xff) << 32
                | u64::from(self.engine_value(subchannel, base + 0x18 / 4));
            capture.program(shader >> 4 & 0xf, address, |at, bytes| {
                is_mapped(mappings, at, bytes.len() as u64)
                    && read_gpu_into(mappings, memory, at, bytes).is_ok()
            });
        }
    }

    /// Writes `value` to the method `method` (in words) of `subchannel`.
    fn call(
        &mut self,
        subchannel: usize,
        method: u32,
        value: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        if method == SET_OBJECT {
            // SET_OBJECT_NVCLASS 15:0.
            self.classes[subchannel] = value & 0xffff;
            return Ok(());
        }
        if method < HOST_METHODS {
            self.host.insert(method, value);
            return match method {
                SEMAPHORE_D => self.host_semaphore(value, mappings, memory),
                SEM_EXECUTE => self.sem_execute(value, mappings, memory),
                _ => Ok(()),
            };
        }
        self.engine.insert((subchannel, method), value);
        if matches!(self.classes[subchannel], AMPERE_B | AMPERE_COMPUTE_B)
            && let Some(handled) = self.mme_method(subchannel, method, value, mappings, memory)?
        {
            return Ok(handled);
        }
        match (self.classes[subchannel], method) {
            (AMPERE_B | AMPERE_COMPUTE_B, REPORT_SEMAPHORE_D) => {
                self.report_semaphore(subchannel, value, mappings, memory)
            }
            (AMPERE_B | AMPERE_COMPUTE_B, REPORT_SEMAPHORE_EXECUTE) => {
                self.report_semaphore_execute(subchannel, value, mappings, memory)
            }
            // SET_FALCON04 asks the firmware of the GPU to write the
            // privileged register of its value with the value and the mask
            // of MME scratch registers 1 and 2, and the firmware sets
            // scratch register 0 to 1 when it is done; macros wait for that
            // (Mesa nvk_cmd_draw.c, mme_set_priv_reg). The null GPU has no
            // privileged registers: it only sets scratch register 0.
            (AMPERE_B, LOAD_CONSTANT_BUFFER..=LOAD_CONSTANT_BUFFER_LAST) => {
                self.load_constant_buffer(subchannel, value, mappings, memory)
            }
            (AMPERE_B, method)
                if (BIND_GROUP_CONSTANT_BUFFER
                    ..BIND_GROUP_CONSTANT_BUFFER + BIND_GROUP_STRIDE * BIND_GROUPS as u32)
                    .contains(&method)
                    && (method - BIND_GROUP_CONSTANT_BUFFER).is_multiple_of(BIND_GROUP_STRIDE) =>
            {
                self.bind_constant_buffer(
                    subchannel,
                    ((method - BIND_GROUP_CONSTANT_BUFFER) / BIND_GROUP_STRIDE) as usize,
                    value,
                )
            }
            (AMPERE_B, BEGIN) => {
                match value >> 26 & 3 {
                    0 => self.instance = 0,
                    1 => self.instance += 1,
                    _ => {}
                }
                self.capture_draw(subchannel, mappings, memory);
                Ok(())
            }
            (AMPERE_B, DRAW_INDEX_BUFFER) => {
                self.indexed = true;
                Ok(())
            }
            (AMPERE_B, END) => self.end(subchannel, mappings, memory, |channel, memory| {
                channel.metal_draw(subchannel, mappings, memory)
            }),
            (AMPERE_B, CLEAR_REPORT_VALUE) => {
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                if value & 0x1f == 1
                    && let Some(gpu) = crate::metal_gpu::metal_gpu()
                {
                    gpu.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .reset_samples(self.sample_counter());
                }
                Ok(())
            }
            (AMPERE_B, CLEAR_SURFACE) => {
                let color =
                    [0, 1, 2, 3].map(|i| self.engine_value(subchannel, COLOR_CLEAR_VALUE + i));
                if let Some(capture) = crate::gpu_capture::capture() {
                    capture.target(format!(
                        "{} with {value:#x} color {color:x?}",
                        self.color_targets(subchannel, "clear")
                    ));
                }
                if self.render_enabled(subchannel, mappings, memory)? {
                    self.metal_clear(subchannel, value, color, memory);
                }
                Ok(())
            }
            (AMPERE_B, SET_FALCON04) => {
                self.engine.insert((subchannel, MME_SCRATCH_0), 1);
                Ok(())
            }
            (AMPERE_B | AMPERE_COMPUTE_B, I2M_LAUNCH_DMA) => {
                self.i2m_launch(subchannel, value, mappings, memory)
            }
            (AMPERE_B | AMPERE_COMPUTE_B, I2M_LOAD_INLINE_DATA) => {
                self.i2m_data(subchannel, value, mappings, memory)
            }
            (AMPERE_DMA_COPY_B, DMA_LAUNCH) => {
                self.dma_copy(subchannel, value, mappings, memory)?;
                self.dma_semaphore(subchannel, value, mappings, memory)
            }
            // The packed SET_SRC_ORIGIN and SET_DST_ORIGIN (X 15:0, Y 31:16)
            // set the origins of SRC_ORIGIN_X and DST_ORIGIN_X.
            (AMPERE_DMA_COPY_B, method)
                if method == DMA_SRC_BLOCK_SIZE + 5 || method == DMA_DST_BLOCK_SIZE + 5 =>
            {
                let x = if method == DMA_SRC_BLOCK_SIZE + 5 {
                    DMA_SRC_ORIGIN_X
                } else {
                    DMA_SRC_ORIGIN_X + 2
                };
                self.engine.insert((subchannel, x), value & 0xffff);
                self.engine.insert((subchannel, x + 1), value >> 16);
                Ok(())
            }
            // SEND_PCAS_B: FROM 23:0 and DELTA 31:24. Lichii ignores it
            // (kepler_compute.cpp, KeplerCompute::ProcessNativeMethod), and
            // clc7c0.h does not say what it does.
            (AMPERE_COMPUTE_B, SEND_PCAS_B) => Err(Error::Unsupported(format!(
                "GPU SEND_PCAS_B {value:#x} for the QMD at {:#x}: Smac runs only \
                 SEND_SIGNALING_PCAS_B and SEND_SIGNALING_PCAS2_B",
                self.pcas_address(subchannel)
            ))),
            (AMPERE_COMPUTE_B, SEND_SIGNALING_PCAS_B) => {
                self.send_signaling_pcas(subchannel, value, mappings, memory)
            }
            (AMPERE_COMPUTE_B, SEND_SIGNALING_PCAS2_B) => {
                self.send_signaling_pcas2(subchannel, value, mappings, memory)
            }
            (AMPERE_COMPUTE_B, LOAD_INLINE_QMD_DATA_LAST) => {
                self.inline_qmd(subchannel, mappings, memory)
            }
            _ => Ok(()),
        }
    }

    /// The QMD address of SEND_PCAS_A: QMD_ADDRESS_SHIFTED8 31:0.
    fn pcas_address(&self, subchannel: usize) -> u64 {
        u64::from(self.engine_value(subchannel, SEND_PCAS_A)) << 8
    }

    /// SEND_SIGNALING_PCAS_B of AMPERE_COMPUTE_B: INVALIDATE 0:0 and
    /// SCHEDULE 1:1, for the QMD of SEND_PCAS_A. The two bits have the
    /// values of the PCAS actions NOP, INVALIDATE, SCHEDULE and
    /// INVALIDATE_COPY_SCHEDULE of SEND_SIGNALING_PCAS2_B, and Lichii runs
    /// them as those actions (kepler_compute.cpp,
    /// KeplerCompute::ProcessNativeMethod).
    fn send_signaling_pcas(
        &self,
        subchannel: usize,
        value: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let action = match value & 3 {
            0 => Pcas::Nop,
            1 => Pcas::Invalidate,
            2 => Pcas::Schedule,
            _ => Pcas::InvalidateCopySchedule,
        };
        let address = self.pcas_address(subchannel);
        self.qmds.signal(address, action, mappings, memory)
    }

    /// SEND_SIGNALING_PCAS2_B of AMPERE_COMPUTE_B: PCAS_ACTION 3:0 and
    /// OFFSET_MINUS_ONE 23:14, for the QMD of SEND_PCAS_A.
    /// INCREMENT_DEPENDENCE and DECREMENT_DEPENDENCE change the dependence
    /// count by OFFSET_MINUS_ONE plus 1, and SELECT 13:8 changes nothing, as
    /// in Lichii (native_qmd.h, NativeQmdScheduler::Signal).
    fn send_signaling_pcas2(
        &self,
        subchannel: usize,
        value: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = self.pcas_address(subchannel);
        let amount = (value >> 14 & 0x3ff) + 1;
        let action = match value & 0xf {
            0 => Pcas::Nop,
            1 => Pcas::Invalidate,
            2 => Pcas::Schedule,
            3 => Pcas::InvalidateCopySchedule,
            7 => Pcas::DecrementDependence(amount),
            0xc => Pcas::IncrementDependence(amount),
            action => {
                return Err(Error::Unsupported(format!(
                    "GPU SEND_SIGNALING_PCAS2_B {value:#x} for the QMD at {address:#x}: Smac \
                     does not run the PCAS action {}",
                    pcas_action_name(action)
                )));
            }
        };
        self.qmds.signal(address, action, mappings, memory)
    }

    /// LOAD_INLINE_QMD_DATA(63) of AMPERE_COMPUTE_B: the last word of the
    /// QMD of LOAD_INLINE_QMD_DATA(0) to (63), whose address is in
    /// SET_INLINE_QMD_ADDRESS_A (QMD_ADDRESS_SHIFTED8_UPPER 31:0) and _B
    /// (QMD_ADDRESS_SHIFTED8_LOWER 31:0). clc7c0.h does not say what the
    /// GPU does with an inline QMD. As in Lichii (kepler_compute.cpp,
    /// KeplerCompute::ProcessNativeMethod), the last word writes the QMD to
    /// its address, and runs INVALIDATE_COPY_SCHEDULE for it if
    /// SET_QMD_VIRTUALIZATION_CONTROL has SEND_PCAS_ENABLE 24:24 or the QMD
    /// does not have REQUIRE_SCHEDULING_PCAS.
    fn inline_qmd(
        &self,
        subchannel: usize,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let shifted = u64::from(self.engine_value(subchannel, SET_INLINE_QMD_ADDRESS_A)) << 32
            | u64::from(self.engine_value(subchannel, SET_INLINE_QMD_ADDRESS_B));
        if shifted >> 56 != 0 {
            return Err(Error::Unsupported(format!(
                "GPU inline QMD at the address {shifted:#x} shifted left by 8, which does not fit \
                 in 64 bits"
            )));
        }
        let address = shifted << 8;
        let mut qmd = Qmd([0; QMD_WORDS]);
        for (index, word) in qmd.0.iter_mut().enumerate() {
            *word = self.engine_value(subchannel, LOAD_INLINE_QMD_DATA + index as u32);
        }
        if !is_mapped(mappings, address, QMD_SIZE as u64) {
            return Err(Error::Unsupported(format!(
                "GPU inline QMD at {address:#x}, which is not mapped"
            )));
        }
        let bytes: Vec<u8> = qmd.0.iter().flat_map(|word| word.to_le_bytes()).collect();
        write_gpu(mappings, memory, address, &bytes)?;
        let control = self.engine_value(subchannel, SET_QMD_VIRTUALIZATION_CONTROL);
        if control >> 24 & 1 == 1 || qmd.get(REQUIRE_SCHEDULING_PCAS) == 0 {
            self.qmds
                .signal(address, Pcas::InvalidateCopySchedule, mappings, memory)?;
        }
        Ok(())
    }

    /// LOAD_CONSTANT_BUFFER: writes `value` at LOAD_CONSTANT_BUFFER_OFFSET
    /// bytes into the constant buffer of SET_CONSTANT_BUFFER_SELECTOR, and
    /// moves the offset on by 4 bytes, as Eden does
    /// (Maxwell3D::ProcessCBMultiData).
    fn load_constant_buffer(
        &mut self,
        subchannel: usize,
        value: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = u64::from(self.engine_value(subchannel, CONSTANT_BUFFER_SELECTOR_B) & 0xff)
            << 32
            | u64::from(self.engine_value(subchannel, CONSTANT_BUFFER_SELECTOR_C));
        let offset = self.engine_value(subchannel, LOAD_CONSTANT_BUFFER_OFFSET) & 0xffff;
        write_gpu(
            mappings,
            memory,
            address + u64::from(offset),
            &value.to_le_bytes(),
        )?;
        self.engine
            .insert((subchannel, LOAD_CONSTANT_BUFFER_OFFSET), offset + 4);
        static WRITES: AtomicU64 = AtomicU64::new(1);
        self.constant_buffer_writes
            .insert(address, WRITES.fetch_add(1, Ordering::Relaxed));
        Ok(())
    }

    /// BIND_GROUP_CONSTANT_BUFFER of bind group `group`: binds the constant
    /// buffer of SET_CONSTANT_BUFFER_SELECTOR to SHADER_SLOT if VALID, or
    /// unbinds the slot.
    fn bind_constant_buffer(
        &mut self,
        subchannel: usize,
        group: usize,
        value: u32,
    ) -> Result<(), Error> {
        let slot = (value >> 4 & 0x1f) as usize;
        if slot >= CONSTANT_BUFFER_SLOTS {
            return Err(Error::Unsupported(format!(
                "GPU BIND_GROUP_CONSTANT_BUFFER({group}) {value:#x}: slot {slot} of \
                 {CONSTANT_BUFFER_SLOTS}"
            )));
        }
        let address = u64::from(self.engine_value(subchannel, CONSTANT_BUFFER_SELECTOR_B) & 0xff)
            << 32
            | u64::from(self.engine_value(subchannel, CONSTANT_BUFFER_SELECTOR_C));
        let size = self.engine_value(subchannel, CONSTANT_BUFFER_SELECTOR_A) & 0x1_ffff;
        self.constant_buffers[group][slot] = (value & 1 == 1).then_some((address, size));
        Ok(())
    }

    /// The MME work of the engine method `method` with `value` of a 3D or
    /// compute subchannel: macro uploads, macro calls and MME DMA methods
    /// from a pushbuffer. Gives `Some(())` if the method was one of them.
    fn mme_method(
        &mut self,
        subchannel: usize,
        method: u32,
        value: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<Option<()>, Error> {
        if self.in_macro {
            // The MME rejects uploads and calls that macros emit, and does
            // the DMA work of their methods itself.
            return Ok(None);
        }
        if MME_UPLOAD.contains(&method) {
            let mme = self.mme.clone();
            let mut mme = mme.lock().unwrap_or_else(|poison| poison.into_inner());
            return Ok(mme.upload(method, value)?.then_some(()));
        }
        if let Some((index, data)) = mme::macro_call(method) {
            match (&mut self.macro_call, data) {
                (Some((call_subchannel, call_index, parameters)), true)
                    if *call_subchannel == subchannel && *call_index == index =>
                {
                    parameters.push(value);
                }
                (_, true) => {
                    return Err(Error::Unsupported(format!(
                        "GPU CALL_MME_DATA({index}) {value:#x} without its CALL_MME_MACRO"
                    )));
                }
                (_, false) => {
                    self.run_macro(mappings, memory)?;
                    self.macro_call = Some((subchannel, index, vec![value]));
                }
            }
            return Ok(Some(()));
        }
        if MME_DMA.contains(&method) {
            let mut ram = std::mem::take(&mut self.data_ram);
            let result = ram.method(
                method,
                value,
                &mut MacroRunner {
                    channel: self,
                    subchannel,
                    mappings,
                    memory,
                },
            );
            self.data_ram = ram;
            result?;
            return Ok(Some(()));
        }
        Ok(None)
    }

    /// Runs the macro call whose parameters came, if one did. Its methods
    /// run on the subchannel of the call. An acquire that does not hold in
    /// a macro gives an error: the channel cannot wait in the middle of a
    /// macro.
    fn run_macro(
        &mut self,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let Some((subchannel, index, parameters)) = self.macro_call.take() else {
            return Ok(());
        };
        let mme = self.mme.clone();
        let mme = mme.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut ram = std::mem::take(&mut self.data_ram);
        self.in_macro = true;
        let result = mme.run(
            index,
            &parameters,
            &mut ram,
            &mut MacroRunner {
                channel: self,
                subchannel,
                mappings,
                memory,
            },
        );
        self.in_macro = false;
        self.data_ram = ram;
        result?;
        if let Some(block) = self.blocked.take() {
            return Err(Error::Unsupported(format!(
                "{} in MME macro {index}: Smac cannot wait in a macro",
                block.describe()
            )));
        }
        Ok(())
    }

    fn host_value(&self, method: u32) -> u32 {
        self.host.get(&method).copied().unwrap_or(0)
    }

    fn engine_value(&self, subchannel: usize, method: u32) -> u32 {
        self.engine.get(&(subchannel, method)).copied().unwrap_or(0)
    }

    /// SEMAPHORED: OPERATION 4:0 (1 ACQUIRE, 2 RELEASE, 4 ACQ_GEQ, 8
    /// ACQ_AND, 0x10 REDUCTION) and RELEASE_SIZE 24:24 (0 16 bytes, 1 4
    /// bytes), with the address from SEMAPHOREA (OFFSET_UPPER 7:0) and
    /// SEMAPHOREB (OFFSET_LOWER 31:2), and the payload of SEMAPHOREC.
    fn host_semaphore(
        &mut self,
        operation: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = u64::from(self.host_value(SEMAPHORE_A) & 0xff) << 32
            | u64::from(self.host_value(SEMAPHORE_B) & !3);
        let payload = self.host_value(SEMAPHORE_C);
        match operation & 0x1f {
            2 => {
                // RELEASE_SIZE 0 is a release of 16 bytes: the payload as a
                // u64, then the timestamp (Lichii puller.cpp, NoteRelease
                // with four_words; Eden query cache, HasTimeout).
                let mut bytes = payload.to_le_bytes().to_vec();
                if operation >> 24 & 1 == 0 {
                    bytes.extend_from_slice(&0u32.to_le_bytes());
                    bytes.extend_from_slice(&gpu_timestamp(memory).to_le_bytes());
                }
                release(mappings, memory, address, &bytes)?;
                // The mirror of the semaphore regions, as Lichii mirrors
                // these releases (gpu_vm.rs, SemaphoreRegions; Lichii
                // video_core/engines/puller.cpp).
                if let Some(mirror) = mappings.semaphore_mirror(address) {
                    if mappings.diverts(mirror) {
                        let then = read_u32(mappings, memory, mirror)?;
                        mappings.set_shadow(mirror, payload, then);
                    } else {
                        write_gpu(mappings, memory, mirror, &bytes)?;
                    }
                }
                Ok(())
            }
            1 | 4 | 8 => {
                let value = read_semaphore(mappings, memory, address)?;
                let holds = match operation & 0x1f {
                    1 => value == payload,
                    4 => value >= payload,
                    _ => value & payload != 0,
                };
                self.acquire(holds, "SEMAPHORED", address, value.into(), payload.into());
                Ok(())
            }
            _ => Err(Error::Unsupported(format!(
                "GPU SEMAPHORED {operation:#x} at {address:#x}: only releases and acquires"
            ))),
        }
    }

    /// SEM_EXECUTE: OPERATION 2:0 (0 ACQUIRE, 1 RELEASE, 2 ACQ_STRICT_GEQ,
    /// 3 ACQ_CIRC_GEQ, 4 ACQ_AND, 5 ACQ_NOR, 6 REDUCTION), PAYLOAD_SIZE
    /// 24:24 (0 32 bits, 1 64 bits) and RELEASE_TIMESTAMP 25:25, with the
    /// address from SEM_ADDR_HI (7:0) and SEM_ADDR_LO (31:2), and the
    /// payload from SEM_PAYLOAD_LO and SEM_PAYLOAD_HI.
    fn sem_execute(
        &mut self,
        execute: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = u64::from(self.host_value(SEM_ADDR_HI) & 0xff) << 32
            | u64::from(self.host_value(SEM_ADDR_LO) & !3);
        let wide = execute >> 24 & 1 == 1;
        let payload = u64::from(self.host_value(SEM_PAYLOAD_LO))
            | if wide {
                u64::from(self.host_value(SEM_PAYLOAD_HI)) << 32
            } else {
                0
            };
        let size = if wide { 8 } else { 4 };
        match execute & 7 {
            1 if execute >> 25 & 1 == 0 => {
                release(mappings, memory, address, &payload.to_le_bytes()[..size])
            }
            operation @ (0 | 2 | 3 | 4 | 5) => {
                // A 4-byte acquire reads a semaphore as the other acquires
                // do, as Lichii reads it (puller.cpp,
                // ProcessSemaphoreExecute).
                let value = if wide {
                    let mut bytes = [0; 8];
                    read_gpu_into(mappings, memory, address, &mut bytes)
                        .map(|()| u64::from_le_bytes(bytes))
                } else {
                    read_semaphore(mappings, memory, address).map(u64::from)
                }
                .map_err(|error| {
                    within(
                        error,
                        format!("a semaphore acquire of the operation {operation}"),
                    )
                })?;
                let holds = match operation {
                    0 => value == payload,
                    2 => value >= payload,
                    // The difference as a signed number of the payload
                    // size is not negative.
                    3 if wide => value.wrapping_sub(payload) as i64 >= 0,
                    3 => (value as u32).wrapping_sub(payload as u32) as i32 >= 0,
                    4 => value & payload != 0,
                    // ACQ_NOR: the NOR of the value and the payload, in the
                    // size of the payload, is not 0.
                    _ => !(value | payload) & size_mask(size) != 0,
                };
                self.acquire(holds, "SEM_EXECUTE", address, value, payload);
                Ok(())
            }
            _ => Err(Error::Unsupported(format!(
                "GPU SEM_EXECUTE {execute:#x} at {address:#x}: only releases without a \
                 timestamp and acquires"
            ))),
        }
    }

    /// SET_REPORT_SEMAPHORE_D of AMPERE_B and AMPERE_COMPUTE_B: OPERATION
    /// 1:0 (0 RELEASE, 1 ACQUIRE of AMPERE_B), REDUCTION_ENABLE 3:3,
    /// COMPARISON 16:16 (0 EQ, 1 GE) and STRUCTURE_SIZE 28:28 (0 four words,
    /// 1 one word), with the address from _A (OFFSET_UPPER 7:0) and _B, and
    /// the payload of _C.
    fn report_semaphore(
        &mut self,
        subchannel: usize,
        operation: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = u64::from(self.engine_value(subchannel, REPORT_SEMAPHORE_A) & 0xff) << 32
            | u64::from(self.engine_value(subchannel, REPORT_SEMAPHORE_B));
        let payload = self.engine_value(subchannel, REPORT_SEMAPHORE_C);
        let one_word = operation >> 28 & 1 == 1;
        let reduction = operation >> 3 & 1 == 1;
        let class = self.classes[subchannel];
        // REPORT 27:23, where 0 is NONE: the report is the payload (Eden
        // maxwell_3d.cpp, ProcessQueryGet, with QueryType::Payload).
        let report = operation >> 23 & 0x1f;
        match operation & 3 {
            // RELEASE and REPORT_ONLY write the same report: one word, or
            // four words of the value as a u64 and the GPU timestamp (Eden
            // and Lichii, Maxwell3D::StampQueryResult). The value is the
            // payload, or the passed samples for ZPASS_PIXEL_CNT and
            // ZPASS_PIXEL_CNT64.
            0 | 2
                if !reduction
                    && matches!(
                        report,
                        0 | REPORT_ZPASS_PIXEL_CNT | REPORT_ZPASS_PIXEL_CNT64
                    ) =>
            {
                let value = if report == 0 {
                    u64::from(payload)
                } else {
                    self.passed_samples()
                };
                let mut bytes = if one_word {
                    (value as u32).to_le_bytes().to_vec()
                } else {
                    value.to_le_bytes().to_vec()
                };
                if !one_word {
                    bytes.extend_from_slice(&gpu_timestamp(memory).to_le_bytes());
                }
                release(mappings, memory, address, &bytes)
            }
            1 if class == AMPERE_B => {
                let value = read_semaphore(mappings, memory, address)?;
                let holds = if operation >> 16 & 1 == 1 {
                    value >= payload
                } else {
                    value == payload
                };
                self.acquire(
                    holds,
                    "SET_REPORT_SEMAPHORE_D",
                    address,
                    value.into(),
                    payload.into(),
                );
                Ok(())
            }
            _ => Err(Error::Unsupported(format!(
                "GPU SET_REPORT_SEMAPHORE_D {operation:#x} of class {class:#x} at \
                 {address:#x}: only releases and reports of the payload without reduction, and \
                 acquires"
            ))),
        }
    }

    /// REPORT_SEMAPHORE_EXECUTE of AMPERE_B and AMPERE_COMPUTE_B: OPERATION
    /// 1:0 (0 RELEASE), STRUCTURE_SIZE (0 four words, 1 one word, 2 two
    /// words), REDUCTION_ENABLE and PAYLOAD_SIZE64, at 14:13, 20:20 and
    /// 27:27 in AMPERE_B and 4:3, 6:6 and 12:12 in AMPERE_COMPUTE_B, with
    /// the address from SET_REPORT_SEMAPHORE_ADDRESS_UPPER (7:0) and _LOWER,
    /// and the payload from SET_REPORT_SEMAPHORE_PAYLOAD_LOWER and _UPPER.
    fn report_semaphore_execute(
        &self,
        subchannel: usize,
        execute: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let class = self.classes[subchannel];
        let (structure, reduction, wide) = if class == AMPERE_B {
            (execute >> 13 & 3, execute >> 20 & 1, execute >> 27 & 1)
        } else {
            (execute >> 3 & 3, execute >> 6 & 1, execute >> 12 & 1)
        };
        let address = u64::from(self.engine_value(subchannel, REPORT_ADDRESS_UPPER) & 0xff) << 32
            | u64::from(self.engine_value(subchannel, REPORT_ADDRESS_LOWER));
        let payload = u64::from(self.engine_value(subchannel, REPORT_PAYLOAD_LOWER))
            | u64::from(self.engine_value(subchannel, REPORT_PAYLOAD_UPPER)) << 32;
        match (execute & 3, structure, reduction, wide) {
            (0, 1, 0, 0) => release(mappings, memory, address, &payload.to_le_bytes()[..4]),
            (0, 2, 0, 1) => release(mappings, memory, address, &payload.to_le_bytes()),
            _ => Err(Error::Unsupported(format!(
                "GPU REPORT_SEMAPHORE_EXECUTE {execute:#x} of class {class:#x} at \
                 {address:#x}: only releases of one word, or two words of a 64-bit payload, \
                 without reduction"
            ))),
        }
    }

    /// LAUNCH_DMA of the inline-to-memory engine: starts a transfer of
    /// LINE_LENGTH_IN bytes times LINE_COUNT lines to OFFSET_OUT_UPPER and
    /// OFFSET_OUT, PITCH_OUT bytes apart, with DST_MEMORY_LAYOUT 0:0 (0 block
    /// linear, 1 pitch). A transfer of no bytes releases its semaphore at
    /// once.
    fn i2m_launch(
        &mut self,
        subchannel: usize,
        launch: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let value = |method| self.engine_value(subchannel, method);
        let transfer = I2m {
            subchannel,
            launch,
            address: u64::from(value(I2M_OFFSET_OUT_UPPER) & 0x1_ffff) << 32
                | u64::from(value(I2M_OFFSET_OUT)),
            line_length: value(I2M_LINE_LENGTH_IN),
            line_count: value(I2M_LINE_COUNT),
            pitch: value(I2M_PITCH_OUT),
            data: Vec::new(),
        };
        if transfer.size() == 0 {
            return self.i2m_semaphore(subchannel, launch, mappings, memory);
        }
        if launch & 1 == 0 {
            return Err(Error::Unsupported(format!(
                "GPU inline-to-memory LAUNCH_DMA {launch:#x} at {:#x}: block linear output",
                transfer.address
            )));
        }
        self.i2m = Some(transfer);
        Ok(())
    }

    /// LOAD_INLINE_DATA: a word of the transfer. When all its bytes came,
    /// the engine writes them and releases the semaphore of the launch.
    fn i2m_data(
        &mut self,
        subchannel: usize,
        word: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let Some(transfer) = self
            .i2m
            .as_mut()
            .filter(|transfer| transfer.subchannel == subchannel)
        else {
            return Err(Error::Unsupported(format!(
                "GPU LOAD_INLINE_DATA {word:#x} on subchannel {subchannel} with no transfer"
            )));
        };
        transfer.data.extend(word.to_le_bytes());
        if transfer.data.len() < transfer.size() {
            return Ok(());
        }
        let transfer = self.i2m.take().unwrap();
        let length = transfer.line_length as usize;
        for (line, bytes) in transfer.data[..transfer.size()].chunks(length).enumerate() {
            let address = transfer
                .address
                .wrapping_add(line as u64 * u64::from(transfer.pitch));
            write_gpu(mappings, memory, address, bytes)?;
            // The Metal GPU's textures and copies of these bytes are old.
            if let Some(gpu) = crate::metal_gpu::metal_gpu() {
                gpu.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .forget_textures(address..address + bytes.len() as u64);
            }
        }
        self.i2m_semaphore(subchannel, transfer.launch, mappings, memory)
    }

    /// The inline-to-memory LAUNCH_DMA of AMPERE_B and AMPERE_COMPUTE_B:
    /// COMPLETION_TYPE 5:4 (2 RELEASE_SEMAPHORE), REDUCTION_ENABLE 1:1 and
    /// SEMAPHORE_STRUCT_SIZE 12:12 (0 four words, 1 one word), with the
    /// address from SET_I2M_SEMAPHORE_A (OFFSET_UPPER 7:0) and _B, and the
    /// payload of _C, after the data of the transfer.
    fn i2m_semaphore(
        &self,
        subchannel: usize,
        launch: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        if launch >> 4 & 3 != 2 {
            return Ok(());
        }
        let address = u64::from(self.engine_value(subchannel, I2M_SEMAPHORE_A) & 0xff) << 32
            | u64::from(self.engine_value(subchannel, I2M_SEMAPHORE_B));
        let payload = self.engine_value(subchannel, I2M_SEMAPHORE_C);
        if launch >> 12 & 1 == 1 && launch >> 1 & 1 == 0 {
            release(mappings, memory, address, &payload.to_le_bytes())
        } else {
            Err(Error::Unsupported(format!(
                "GPU inline-to-memory LAUNCH_DMA {launch:#x} at {address:#x}: only semaphores \
                 of one word without reduction"
            )))
        }
    }

    /// The data transfer of LAUNCH_DMA of AMPERE_DMA_COPY_B (clc7b5.h):
    /// DATA_TRANSFER_TYPE 1:0 (0 none), SRC_MEMORY_LAYOUT 7:7 and
    /// DST_MEMORY_LAYOUT 8:8 (0 block linear, 1 pitch), MULTI_LINE_ENABLE
    /// 9:9 and REMAP_ENABLE 10:10, with the methods of `DMA_OFFSET_IN_UPPER`
    /// and after it (crate::copy_engine).
    fn dma_copy(
        &self,
        subchannel: usize,
        launch: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        use crate::copy_engine::{BlockLinear, Copy, Remap, Surface};
        if launch & 3 == 0 {
            return Ok(());
        }
        let value = |method: u32| self.engine_value(subchannel, method);
        let block_linear = |base: u32, origin: u32| BlockLinear {
            width: value(base + 1),
            height: value(base + 2),
            depth: value(base + 3),
            layer: value(base + 4),
            // HEIGHT 7:4 and DEPTH 11:8.
            block_height_log2: value(base) >> 4 & 0xf,
            block_depth_log2: value(base) >> 8 & 0xf,
            origin_x: value(origin),
            origin_y: value(origin + 1),
        };
        let offset_in = DMA_OFFSET_IN_UPPER;
        let src = Surface {
            address: u64::from(value(offset_in) & 0x1_ffff) << 32 | u64::from(value(offset_in + 1)),
            pitch: value(offset_in + 4),
            block_linear: (launch >> 7 & 1 == 0)
                .then(|| block_linear(DMA_SRC_BLOCK_SIZE, DMA_SRC_ORIGIN_X)),
        };
        let dst = Surface {
            address: u64::from(value(offset_in + 2) & 0x1_ffff) << 32
                | u64::from(value(offset_in + 3)),
            pitch: value(offset_in + 5),
            block_linear: (launch >> 8 & 1 == 0)
                .then(|| block_linear(DMA_DST_BLOCK_SIZE, DMA_SRC_ORIGIN_X + 2)),
        };
        let remap = (launch >> 10 & 1 == 1).then(|| {
            // DST_X 2:0 to DST_W 14:12, COMPONENT_SIZE 17:16 and the
            // component counts at 21:20 and 25:24, each the value plus 1.
            let components = value(DMA_REMAP_CONST_A + 2);
            Remap {
                dst: [0, 4, 8, 12].map(|shift| components >> shift & 7),
                component_size: (components >> 16 & 3) as usize + 1,
                src_components: (components >> 20 & 3) as usize + 1,
                dst_components: (components >> 24 & 3) as usize + 1,
                const_a: value(DMA_REMAP_CONST_A),
                const_b: value(DMA_REMAP_CONST_A + 1),
            }
        });
        let copy = Copy {
            src,
            dst,
            line_length: value(offset_in + 6),
            lines: if launch >> 9 & 1 == 1 {
                value(offset_in + 7)
            } else {
                1
            },
            remap,
        };
        struct Gpu<'a> {
            mappings: &'a GpuMappings,
            memory: &'a mut dyn GpuMemory,
        }
        impl crate::copy_engine::Memory for Gpu<'_> {
            fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), String> {
                read_gpu_into(self.mappings, self.memory, address, bytes).map_err(|e| e.to_string())
            }
            fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), String> {
                write_gpu(self.mappings, self.memory, address, bytes).map_err(|e| e.to_string())
            }
        }
        let written = crate::copy_engine::run(&copy, &mut Gpu { mappings, memory })
            .map_err(|error| Error::Unsupported(format!("GPU LAUNCH_DMA {launch:#x}: {error}")))?;
        // The textures that the Metal GPU made from the bytes it wrote are
        // old now.
        if let Some(gpu) = crate::metal_gpu::metal_gpu() {
            gpu.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget_textures(written);
        }
        Ok(())
    }

    /// LAUNCH_DMA of AMPERE_DMA_COPY_B: SEMAPHORE_TYPE 4:3 (0 none, 1 one
    /// word, 2 four words, 3 conditional interrupt), SEMAPHORE_REDUCTION_
    /// ENABLE 19:19 and SEMAPHORE_PAYLOAD_SIZE 27:27 (0 one word, 1 two
    /// words), with the address from SET_SEMAPHORE_A (UPPER 16:0) and _B,
    /// and the payload of SET_SEMAPHORE_PAYLOAD and _PAYLOAD_UPPER, after the
    /// data transfer (`dma_copy`).
    fn dma_semaphore(
        &self,
        subchannel: usize,
        launch: u32,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let address = u64::from(self.engine_value(subchannel, DMA_SEMAPHORE_A) & 0x1_ffff) << 32
            | u64::from(self.engine_value(subchannel, DMA_SEMAPHORE_B));
        let payload = u64::from(self.engine_value(subchannel, DMA_SEMAPHORE_PAYLOAD))
            | u64::from(self.engine_value(subchannel, DMA_SEMAPHORE_PAYLOAD_UPPER)) << 32;
        let size = if launch >> 27 & 1 == 1 { 8 } else { 4 };
        match launch >> 3 & 3 {
            0 => Ok(()),
            1 if launch >> 19 & 1 == 0 => {
                release(mappings, memory, address, &payload.to_le_bytes()[..size])
            }
            semaphore => Err(Error::Unsupported(format!(
                "GPU LAUNCH_DMA {launch:#x} with the semaphore type {semaphore} at \
                 {address:#x}: only none and one word without reduction"
            ))),
        }
    }
}

/// A PCAS action for a QMD (clc7c0.h, SEND_SIGNALING_PCAS2_B_PCAS_ACTION),
/// with the amount of the dependence actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pcas {
    Nop,
    Invalidate,
    Schedule,
    InvalidateCopySchedule,
    DecrementDependence(u32),
    IncrementDependence(u32),
}

/// The name of the PCAS action `action` of SEND_SIGNALING_PCAS2_B
/// (clc7c0.h), for errors.
fn pcas_action_name(action: u32) -> String {
    let name = match action {
        0 => "NOP",
        1 => "INVALIDATE",
        2 => "SCHEDULE",
        3 => "INVALIDATE_COPY_SCHEDULE",
        6 => "INCREMENT_PUT",
        7 => "DECREMENT_DEPENDENCE",
        8 => "PREFETCH",
        9 => "PREFETCH_SCHEDULE",
        0xa => "INVALIDATE_PREFETCH_COPY_SCHEDULE",
        0xb => "INVALIDATE_PREFETCH_COPY_FORCE_REQUIRE_SCHEDULING",
        0xc => "INCREMENT_DEPENDENCE",
        0xd => "INCREMENT_CWD_REF_COUNTER",
        _ => return format!("{action:#x}, which clc7c0.h does not define"),
    };
    format!("{name} ({action:#x})")
}

/// The words of a QMD.
struct Qmd([u32; QMD_WORDS]);

impl Qmd {
    /// The value of `field`, of at most 32 bits.
    fn get(&self, field: Field) -> u32 {
        let word = (field.lo / 32) as usize;
        let low = u64::from(self.0[word]);
        let high = self.0.get(word + 1).copied().map_or(0, u64::from);
        let width = field.hi - field.lo + 1;
        ((high << 32 | low) >> (field.lo % 32) & ((1 << width) - 1)) as u32
    }

    /// The value of the field `field` of the release slot whose first bit
    /// is `slot`.
    fn slot_field(&self, slot: u32, field: Field) -> u32 {
        self.get(mw(slot + field.hi, slot + field.lo))
    }
}

/// The scheduling state of a QMD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QmdState {
    /// Not scheduled yet, with the changes of its dependence count that
    /// came before.
    Unscheduled { deferred: i64 },
    /// Scheduled: it runs when its dependence count reaches 0.
    Waiting { count: i64 },
    /// Completed, with the changes of its dependence count that came after.
    Completed { deferred: i64 },
}

/// The QMDs of a GPU by GPU address, and their scheduling, which all its
/// channels share: a program may schedule a QMD on one channel and
/// decrement its dependence count on another (Lichii NX2_NOTES.md row 84;
/// native_qmd.h, NativeQmdScheduler::shared_states).
///
/// clc7c0.h names the PCAS actions, but does not say what they do, so the
/// scheduler follows Lichii (native_qmd.h, NativeQmdScheduler::Signal).
/// SCHEDULE loads the DEPENDENCE_COUNTER of a QMD that is not scheduled, and
/// INVALIDATE_COPY_SCHEDULE loads it in each state. The changes of the
/// count that came before the load add to it. A scheduled QMD runs when its
/// count is 0: its shader does not run, its releases land, and its
/// dependent QMD gets its action. A completed QMD keeps the changes of its
/// count until INVALIDATE_COPY_SCHEDULE loads it again; SCHEDULE does not
/// run it again. NOP and INVALIDATE change nothing.
#[derive(Clone, Debug, Default)]
struct Qmds(Arc<Mutex<HashMap<u64, QmdState>>>);

impl Qmds {
    /// Runs the PCAS action `action` for the QMD at the GPU address
    /// `address`, and the actions of the QMDs that it runs for their
    /// dependent QMDs.
    fn signal(
        &self,
        address: u64,
        action: Pcas,
        mappings: &GpuMappings,
        memory: &mut dyn GpuMemory,
    ) -> Result<(), Error> {
        let mut states = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut requests = VecDeque::from([(address, action)]);
        let mut actions = 0;
        while let Some((address, action)) = requests.pop_front() {
            actions += 1;
            if actions > QMD_CHAIN_LIMIT {
                return Err(Error::Unsupported(format!(
                    "GPU QMD at {address:#x}: a chain of more than {QMD_CHAIN_LIMIT} actions of \
                     dependent QMDs"
                )));
            }
            let delta = match action {
                Pcas::Nop | Pcas::Invalidate => continue,
                Pcas::Schedule | Pcas::InvalidateCopySchedule => 0,
                Pcas::DecrementDependence(amount) => -i64::from(amount),
                Pcas::IncrementDependence(amount) => i64::from(amount),
            };
            make_room(&mut states, address)?;
            let state = states
                .entry(address)
                .or_insert(QmdState::Unscheduled { deferred: 0 });
            let load = match (action, *state) {
                (Pcas::Schedule, QmdState::Unscheduled { deferred })
                | (
                    Pcas::InvalidateCopySchedule,
                    QmdState::Unscheduled { deferred } | QmdState::Completed { deferred },
                ) => Some(deferred),
                (Pcas::InvalidateCopySchedule, QmdState::Waiting { .. }) => Some(0),
                _ => None,
            };
            *state = match (load, *state) {
                (Some(deferred), _) => {
                    let qmd = read_qmd(mappings, memory, address)?;
                    let counter = i64::from(qmd.get(DEPENDENCE_COUNTER));
                    QmdState::Waiting {
                        count: counter.saturating_add(deferred),
                    }
                }
                (None, QmdState::Unscheduled { deferred }) => QmdState::Unscheduled {
                    deferred: deferred.saturating_add(delta),
                },
                (None, QmdState::Waiting { count }) => QmdState::Waiting {
                    count: count.saturating_add(delta),
                },
                (None, QmdState::Completed { deferred }) => QmdState::Completed {
                    deferred: deferred.saturating_add(delta),
                },
            };
            let QmdState::Waiting { count } = *state else {
                continue;
            };
            if count > 0 {
                continue;
            }
            if count < 0 {
                return Err(Error::Unsupported(format!(
                    "GPU QMD at {address:#x}: its dependence count went below 0, to {count}"
                )));
            }
            *state = QmdState::Completed { deferred: 0 };
            // The program may change the releases of a QMD while it waits,
            // so the QMD is read again when it runs, as in Lichii
            // (native_qmd.h, NativeQmdScheduler::Signal).
            let qmd = read_qmd(mappings, memory, address)?;
            qmd_releases(&qmd, address, mappings, memory)?;
            if let Some(dependent) = dependent_action(&qmd, address)? {
                requests.push_back(dependent);
            }
        }
        Ok(())
    }
}

/// Makes room for the QMD at `address` in `states`: when they hold
/// `QMD_TABLE_LIMIT` QMDs, it forgets the QMDs without changes of their
/// dependence counts that are not scheduled or that completed, as Lichii
/// does (native_qmd.h, NativeQmdScheduler::Signal). SCHEDULE runs a
/// forgotten QMD that completed again.
fn make_room(states: &mut HashMap<u64, QmdState>, address: u64) -> Result<(), Error> {
    if states.len() < QMD_TABLE_LIMIT || states.contains_key(&address) {
        return Ok(());
    }
    states.retain(|_, state| {
        !matches!(
            state,
            QmdState::Unscheduled { deferred: 0 } | QmdState::Completed { deferred: 0 }
        )
    });
    if states.len() < QMD_TABLE_LIMIT {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "GPU QMD at {address:#x}: {QMD_TABLE_LIMIT} other QMDs wait or have changes of their \
         dependence counts, the most that Smac keeps"
    )))
}

/// The QMD at the GPU address `address`: a QMD V03_00 (QMD_MAJOR_VERSION 3,
/// QMD_VERSION 0) that is not a queue (IS_QUEUE).
fn read_qmd(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
) -> Result<Qmd, Error> {
    if !is_mapped(mappings, address, QMD_SIZE as u64) {
        return Err(Error::Unsupported(format!(
            "GPU QMD at {address:#x}, which is not mapped"
        )));
    }
    let bytes = read_gpu(mappings, memory, address, QMD_SIZE)?;
    let mut qmd = Qmd([0; QMD_WORDS]);
    for (word, bytes) in qmd.0.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    let (major, minor) = (qmd.get(QMD_MAJOR_VERSION), qmd.get(QMD_VERSION));
    if (major, minor) != (3, 0) {
        return Err(Error::Unsupported(format!(
            "GPU QMD at {address:#x} has the version {major:02}_{minor:02}: Smac reads only QMD \
             V03_00"
        )));
    }
    if qmd.get(IS_QUEUE) == 1 {
        return Err(Error::Unsupported(format!(
            "GPU QMD at {address:#x} is a queue (IS_QUEUE): Smac does not run queues"
        )));
    }
    Ok(qmd)
}

/// The releases of the enabled release slots of the QMD `qmd` at
/// `address`: releases of one word, with or without reduction.
///
/// Bit 19 of the second word of a slot is MEMBAR_TYPE (FE_SYSMEMBAR) in
/// clc7c0qmd.h. Lichii says that NVN2 tracks the completion of QMDs with
/// releases that have this bit into words that other work also advances,
/// so it writes the larger of the old value and the payload for them
/// (kepler_compute.cpp, KeplerCompute::ProcessNativeMethod; NX2_NOTES.md
/// row 62); Smac does the same.
fn qmd_releases(
    qmd: &Qmd,
    address: u64,
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
) -> Result<(), Error> {
    for (name, slot) in RELEASE_SLOTS {
        let field = |field| qmd.slot_field(slot, field);
        if field(RELEASE_ENABLE) == 0 {
            continue;
        }
        let target =
            u64::from(field(RELEASE_ADDRESS_UPPER)) << 32 | u64::from(field(RELEASE_ADDRESS_LOWER));
        let payload = field(RELEASE_PAYLOAD_LOWER);
        let unsupported = |what: &str| {
            Error::Unsupported(format!(
                "GPU QMD at {address:#x}: {name} at {target:#x} {what}"
            ))
        };
        if field(RELEASE_STRUCTURE_SIZE) != SEMAPHORE_ONE_WORD || field(RELEASE_PAYLOAD64B) == 1 {
            return Err(unsupported(
                "is not of one word with a 32-bit payload: Smac writes no timestamps and no \
                 64-bit payloads",
            ));
        }
        if field(RELEASE_TRAP_TYPE) != 0 {
            return Err(unsupported("has a TRAP_TYPE: Smac makes no interrupts"));
        }
        if field(RELEASE_REDUCTION_ENABLE) == 1 {
            let operation = field(RELEASE_REDUCTION_OP);
            let signed = match field(RELEASE_REDUCTION_FORMAT) {
                0 => false,
                1 => true,
                format => {
                    return Err(unsupported(&format!(
                        "has the REDUCTION_FORMAT {format}, which clc7c0qmd.h does not define"
                    )));
                }
            };
            if signed && matches!(operation, RED_INC | RED_DEC) {
                return Err(unsupported(
                    "is a SIGNED RED_INC or RED_DEC, which only the UNSIGNED format defines",
                ));
            }
            combine_release(mappings, memory, target, |value| {
                reduce(operation, signed, value, payload)
            })?;
        } else if field(RELEASE_MEMBAR_TYPE) == 1 {
            combine_release(mappings, memory, target, |value| value.max(payload))?;
        } else {
            release(mappings, memory, target, &payload.to_le_bytes())?;
        }
    }
    Ok(())
}

/// The REDUCTION_OP `operation` of a release slot on the u32 `value` with
/// `payload`, SIGNED or UNSIGNED. RED_INC and RED_DEC wrap as atom.inc and
/// atom.dec of u32 do in the PTX ISA: RED_INC gives 0 from the payload or
/// more, and RED_DEC gives the payload from 0 or from more than the
/// payload.
fn reduce(operation: u32, signed: bool, value: u32, payload: u32) -> u32 {
    match operation {
        RED_ADD => value.wrapping_add(payload),
        RED_MIN if signed => (value as i32).min(payload as i32) as u32,
        RED_MIN => value.min(payload),
        RED_MAX if signed => (value as i32).max(payload as i32) as u32,
        RED_MAX => value.max(payload),
        RED_INC if value >= payload => 0,
        RED_INC => value + 1,
        RED_DEC if value == 0 || value > payload => payload,
        RED_DEC => value - 1,
        RED_AND => value & payload,
        RED_OR => value | payload,
        // RED_XOR, the last value of the 3 bits.
        _ => value ^ payload,
    }
}

/// A release of the value that `combine` gives from the u32 at the GPU
/// address `address`. A word that is not mapped takes nothing, with a
/// warning, as `write_gpu` drops releases there.
fn combine_release(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
    combine: impl FnOnce(u32) -> u32,
) -> Result<(), Error> {
    if !is_mapped(mappings, address, 4) {
        memory.warn(format!(
            "the GPU combines a release with the word at {address:#x}, which is not mapped; Smac \
             drops it, as Eden does"
        ));
        return Ok(());
    }
    let value = read_u32(mappings, memory, address)?;
    release(mappings, memory, address, &combine(value).to_le_bytes())
}

/// The action of the completed QMD `qmd` at `address` for its dependent
/// QMD, if it has one: DEPENDENT_QMD0_ACTION for the QMD at
/// DEPENDENT_QMD0_POINTER. The pointer is the address shifted right by 8,
/// as Lichii reads it (native_qmd.h, NativeQmdScheduler::Signal).
fn dependent_action(qmd: &Qmd, address: u64) -> Result<Option<(u64, Pcas)>, Error> {
    if qmd.get(DEPENDENT_QMD1_ENABLE) == 1 {
        return Err(Error::Unsupported(format!(
            "GPU QMD at {address:#x} has DEPENDENT_QMD1_ENABLE, and QMD V03_00 has no \
             DEPENDENT_QMD1_POINTER"
        )));
    }
    if qmd.get(DEPENDENT_QMD0_ENABLE) == 0 {
        return Ok(None);
    }
    let action = match qmd.get(DEPENDENT_QMD0_ACTION) {
        QMD_SCHEDULE => Pcas::Schedule,
        QMD_INVALIDATE_COPY_SCHEDULE => Pcas::InvalidateCopySchedule,
        QMD_DECREMENT_DEPENDENCE => Pcas::DecrementDependence(1),
        0 => {
            return Err(Error::Unsupported(format!(
                "GPU QMD at {address:#x}: Smac does not run the DEPENDENT_QMD0_ACTION \
                 QMD_INCREMENT_PUT"
            )));
        }
        action => {
            return Err(Error::Unsupported(format!(
                "GPU QMD at {address:#x}: the DEPENDENT_QMD0_ACTION {action}, which \
                 clc7c0qmd.h does not define"
            )));
        }
    };
    let pointer = u64::from(qmd.get(DEPENDENT_QMD0_POINTER)) << 8;
    Ok(Some((pointer, action)))
}

/// True if mappings hold each of the `size` bytes at the GPU address
/// `address`.
fn is_mapped(mappings: &GpuMappings, address: u64, size: u64) -> bool {
    let mut done = 0;
    while done < size {
        let Some((_, available)) = address
            .checked_add(done)
            .and_then(|gpu| mappings.translate(gpu))
        else {
            return false;
        };
        done = done.saturating_add(available);
    }
    true
}

/// The mask of the low `size` bytes of a u64.
fn size_mask(size: usize) -> u64 {
    if size == 8 {
        u64::MAX
    } else {
        (1 << (size * 8)) - 1
    }
}

fn read_u32(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
) -> Result<u32, Error> {
    let mut bytes = [0; 4];
    read_gpu_into(mappings, memory, address, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

/// The u32 of a semaphore at the GPU address `address`, as an acquire
/// reads it (gpu_vm.rs, SemaphoreRegions).
fn read_semaphore(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
) -> Result<u32, Error> {
    // An address that is not mapped reads 0, as in Eden and Lichii
    // (video_core/memory_manager.cpp, ReadBlockImpl).
    if !is_mapped(mappings, address, 4) {
        memory.warn(format!(
            "a GPU semaphore acquire reads {address:#x}, which is not mapped; Smac reads 0, as \
             Eden and Lichii do"
        ));
        return Ok(0);
    }
    let value = read_u32(mappings, memory, address)?;
    Ok(mappings.acquire_value(address, value))
}

/// A release of `bytes` at the GPU address `address`, which it notes for
/// the semaphore regions, as Lichii notes the word at the address
/// (video_core/nx2.h, NoteDirectRelease).
fn release(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    mappings.note_release(address);
    write_gpu(mappings, memory, address, bytes)
}

/// `size` bytes at the GPU address `address`.
fn read_gpu(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
    size: usize,
) -> Result<Vec<u8>, Error> {
    let mut bytes = vec![0; size];
    read_gpu_into(mappings, memory, address, &mut bytes)?;
    Ok(bytes)
}

/// Reads `bytes` at the GPU address `address`, through the mappings that
/// hold each part.
fn read_gpu_into(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
    bytes: &mut [u8],
) -> Result<(), Error> {
    let mut done = 0;
    while done < bytes.len() {
        let gpu = address + done as u64;
        let (guest, available) = translate(mappings, gpu)?;
        let piece = (bytes.len() - done).min(available as usize);
        memory.read(guest, &mut bytes[done..done + piece])?;
        done += piece;
    }
    Ok(())
}

/// Writes `bytes` at the GPU address `address`, through the mappings that
/// hold each part. The parts in pages that are not mapped go nowhere, with
/// a warning.
fn write_gpu(
    mappings: &GpuMappings,
    memory: &mut dyn GpuMemory,
    address: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    let mut done = 0;
    while done < bytes.len() {
        let gpu = address + done as u64;
        let Some((guest, available)) = mappings.translate(gpu) else {
            let to_page_end = SMALL_PAGE_SIZE - gpu % SMALL_PAGE_SIZE;
            let piece = (bytes.len() - done).min(to_page_end as usize);
            memory.warn(format!(
                "the GPU writes {piece:#x} bytes at {gpu:#x}, which is not mapped; Smac drops \
                 them, as Eden does"
            ));
            done += piece;
            continue;
        };
        let piece = (bytes.len() - done).min(available as usize);
        memory.write(guest, &bytes[done..done + piece])?;
        done += piece;
    }
    Ok(())
}

/// `error` with the place where it happened.
fn within(error: Error, place: String) -> Error {
    match error {
        Error::Unsupported(what) => Error::Unsupported(format!("{what}, in {place}")),
        error => error,
    }
}

fn translate(mappings: &GpuMappings, gpu: u64) -> Result<(u64, u64), Error> {
    mappings
        .translate(gpu)
        .ok_or_else(|| Error::Unsupported(format!("GPU access to {gpu:#x}, which is not mapped")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guest memory of plain bytes from address 0, and its warnings.
    struct Bytes(Vec<u8>, Vec<String>);

    impl GpuMemory for Bytes {
        fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
            let start = address as usize;
            bytes.copy_from_slice(&self.0[start..start + bytes.len()]);
            Ok(())
        }

        fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
            let start = address as usize;
            self.0[start..start + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn warn(&mut self, text: String) {
            self.1.push(text);
        }

        /// A fixed uptime of 1 s.
        fn uptime(&self) -> std::time::Duration {
            std::time::Duration::from_secs(1)
        }
    }

    /// A method header: SEC_OP `operation`, `count` and `method` in words.
    fn header(operation: u32, subchannel: u32, method: u32, count: u32) -> u32 {
        operation << 29 | count << 16 | subchannel << 13 | method
    }

    /// GPU memory at 0x1_0000_0000, mapped to guest 0, with the pushbuffer
    /// `words` at GPU 0x1_0000_0000, and the GPFIFO entry for it.
    fn setup(words: &[u32]) -> (GpuMappings, Bytes, [u8; 8]) {
        let mappings = GpuMappings::default();
        mappings.map(0x1_0000_0000, 0x2000, 0);
        let mut memory = Bytes(vec![0; 0x2000], Vec::new());
        for (index, word) in words.iter().enumerate() {
            memory.0[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        let entry0 = 0_u32;
        let entry1 = 1 | (words.len() as u32) << 10;
        let mut entry = [0; 8];
        entry[0..4].copy_from_slice(&entry0.to_le_bytes());
        entry[4..8].copy_from_slice(&entry1.to_le_bytes());
        (mappings, memory, entry)
    }

    fn u32_at(memory: &Bytes, address: usize) -> u32 {
        u32::from_le_bytes(memory.0[address..address + 4].try_into().unwrap())
    }

    #[test]
    fn a_host_semaphore_releases_its_payload() {
        // SEMAPHOREA to D: GPU 0x1_0000_1000, payload 3, a release of 4
        // bytes.
        let (mappings, mut memory, entry) =
            setup(&[header(1, 6, SEMAPHORE_A, 4), 1, 0x1000, 3, 0x0110_0002]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000), 3);
    }

    /// A release into the second page of a semaphore region also writes the
    /// first page; into a word of the first page that has releases of its
    /// own, it goes to the shadow that acquires read.
    #[test]
    fn a_host_semaphore_mirrors_into_a_semaphore_region() {
        // The region: two more pages at GPU 0x1_0000_2000, guest 0x2000.
        let release = |offset: u32, payload: u32| {
            [
                header(1, 6, SEMAPHORE_A, 4),
                1,
                0x2000 + offset,
                payload,
                0x0110_0002,
            ]
        };
        let mut words = Vec::new();
        words.extend(release(0x1010, 3));
        words.extend(release(0x0000, 5));
        words.extend(release(0x1000, 4));
        // ACQUIRE 4 at the direct word, which holds 5: only the shadow
        // holds 4.
        words.extend([header(1, 6, SEMAPHORE_A, 4), 1, 0x2000, 4, 0x0000_0001]);
        let run = |region: bool, words: &[u32]| {
            let (mappings, mut memory, entry) = setup(words);
            mappings.map(0x1_0000_2000, 0x2000, 0x2000);
            memory.0.resize(0x4000, 0);
            if region {
                mappings.add_semaphore_region(0x1_0000_2000);
            }
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .unwrap();
            memory
        };
        let memory = run(true, &words);
        assert_eq!(u32_at(&memory, 0x3010), 3);
        assert_eq!(u32_at(&memory, 0x2010), 3);
        assert_eq!(u32_at(&memory, 0x3000), 4);
        assert_eq!(u32_at(&memory, 0x2000), 5);
        // A SEM_EXECUTE ACQUIRE of 4 bytes reads the shadow too.
        let mut words = words[..15].to_vec();
        words.extend([header(1, 6, SEM_ADDR_LO, 5), 0x2000, 1, 4, 0, 0]);
        run(true, &words);
        // Without the region, nothing mirrors.
        let memory = run(false, &words[..5]);
        assert_eq!(u32_at(&memory, 0x2010), 0);
    }

    #[test]
    fn a_report_semaphore_releases_on_its_class() {
        let words = [
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, REPORT_SEMAPHORE_A, 4),
            1,
            0x1004,
            7,
            0x1000_f010,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1004), 7);
        // On a subchannel without the class, the method does nothing.
        let (mappings, mut memory, entry) = setup(&words[2..]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1004), 0);
    }

    /// REPORT_ONLY of the payload in four words writes the payload as a
    /// u64 and the GPU timestamp; a report of a counter gives an error.
    #[test]
    fn a_four_word_report_has_a_timestamp() {
        let report = |operation: u32| {
            let (mappings, mut memory, entry) = setup(&[
                header(1, 0, SET_OBJECT, 1),
                AMPERE_B,
                header(1, 0, REPORT_SEMAPHORE_A, 4),
                1,
                0x1000,
                7,
                operation,
            ]);
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .map(|()| memory)
        };
        let memory = report(0x0000_f012).unwrap();
        assert_eq!(memory.0[0x1000..0x1008], 7u64.to_le_bytes());
        assert_eq!(memory.0[0x1008..0x1010], 614_400_000u64.to_le_bytes());
        // REPORT 1 (a counter) in bits 27:23.
        assert!(report(0x0080_f012).is_err());
    }

    /// A report semaphore of ZPASS_PIXEL_CNT writes the passed samples,
    /// which the null GPU, drawing no pixels, counts as 0.
    #[test]
    fn a_sample_count_report_of_the_null_gpu_is_0() {
        let (mappings, mut memory, entry) = setup(&[
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, CLEAR_REPORT_VALUE, 1),
            1,
            header(1, 0, REPORT_SEMAPHORE_A, 4),
            1,
            0x1000,
            7,
            // RELEASE of REPORT ZPASS_PIXEL_CNT (27:23), one word.
            0x1000_0000 | REPORT_ZPASS_PIXEL_CNT << 23,
        ]);
        memory.0[0x1000..0x1004].copy_from_slice(&[0xff; 4]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000), 0);
    }

    /// Immediate data, non-increasing, increase-once and old headers give
    /// their arguments to the right methods, and a header continues in the
    /// next entry.
    #[test]
    fn headers_give_their_arguments_to_their_methods() {
        let words = [
            header(4, 6, SEMAPHORE_A, 1),
            header(5, 6, SEMAPHORE_B, 3),
            0x1008,
            9,
            9,
            header(3, 6, SEM_ADDR_LO, 2),
            0x100c,
            0x1010,
            // The old increasing header: METHOD_ADDRESS_OLD 12:2 and
            // METHOD_COUNT_OLD 28:18.
            2 << 18 | SEMAPHORE_C << 2,
            5,
            0x0110_0002,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.host_value(SEMAPHORE_A), 1);
        assert_eq!(channel.host_value(SEMAPHORE_C), 5);
        assert_eq!(channel.host_value(SEM_ADDR_LO), 0x1010);
        assert_eq!(u32_at(&memory, 0x1008), 5);
        // A header in one entry with its argument in the next one.
        let (mappings, mut memory, _) = setup(&[header(1, 6, SEMAPHORE_C, 1), 11]);
        let mut channel = Channel::default();
        let entry = |address: u32, words: u32| {
            let mut entry = [0; 8];
            entry[0..4].copy_from_slice(&address.to_le_bytes());
            entry[4..8].copy_from_slice(&(1 | words << 10).to_le_bytes());
            entry
        };
        channel.run(&entry(0, 1), &mappings, &mut memory).unwrap();
        channel.run(&entry(4, 1), &mappings, &mut memory).unwrap();
        assert_eq!(channel.host_value(SEMAPHORE_C), 11);
    }

    /// A channel waits at an acquire that does not hold, and resumes at
    /// the same word when the CPU releases it. It reads the words after it
    /// again, and its sync point grows when its work is done.
    /// An acquire at an address that is not mapped reads 0, with a
    /// warning: an acquire of 0 holds, and the release after it runs.
    #[test]
    fn an_acquire_of_unmapped_memory_reads_0() {
        let words = [
            header(1, 6, SEMAPHORE_A, 4),
            2,
            0,
            0,
            0x0000_0001,
            header(1, 6, SEMAPHORE_A, 4),
            1,
            0x1004,
            7,
            0x0110_0002,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1004), 7);
        assert_eq!(memory.1.len(), 1);
        assert!(memory.1[0].contains("0x200000000, which is not mapped"));
    }

    #[test]
    fn a_channel_waits_for_the_cpu() {
        // ACQUIRE 1 at GPU 0x1_0000_1000, then a release of 7 at
        // 0x1_0000_1004.
        let words = [
            header(1, 6, SEMAPHORE_A, 4),
            1,
            0x1000,
            1,
            0x0000_0001,
            header(1, 6, SEMAPHORE_A, 4),
            1,
            0x1004,
            7,
            0x0110_0002,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        let syncpoints = SyncPoints::default();
        let id = syncpoints.allocate().unwrap();
        let mut channel = Channel::default();
        channel.queue_entries(&entry).unwrap();
        channel.queue_increment(id, 2);
        syncpoints.submit(id, 2);
        assert!(channel.pump(&mappings, &mut memory, &syncpoints).unwrap());
        assert!(!channel.is_idle());
        assert_eq!((u32_at(&memory, 0x1004), syncpoints.value(id)), (0, 0));
        // Nothing changed: the channel still waits.
        assert!(!channel.pump(&mappings, &mut memory, &syncpoints).unwrap());
        // The CPU changes the payload of the release, and then releases the
        // acquire.
        memory.0[8 * 4..9 * 4].copy_from_slice(&9_u32.to_le_bytes());
        memory.0[0x1000..0x1004].copy_from_slice(&1_u32.to_le_bytes());
        assert!(channel.pump(&mappings, &mut memory, &syncpoints).unwrap());
        assert!(channel.is_idle());
        assert_eq!((u32_at(&memory, 0x1004), syncpoints.value(id)), (9, 2));
    }

    /// A fence wait of one channel ends when the work of the channel of the
    /// fence is done.
    #[test]
    fn a_fence_waits_for_another_channel() {
        let (mappings, mut memory, entry) = setup(&[0]);
        let syncpoints = SyncPoints::default();
        let (first, second) = (
            syncpoints.allocate().unwrap(),
            syncpoints.allocate().unwrap(),
        );
        let channels = Channels::default();
        let fence = syncpoints.submit(second, 1);
        channels.with(first, |channel| {
            channel.queue_wait(second, fence);
            channel.queue_increment(first, 1);
        });
        syncpoints.submit(first, 1);
        channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap();
        assert_eq!(syncpoints.value(first), 0);
        channels.with(second, |channel| {
            channel.queue_entries(&entry).unwrap();
            channel.queue_increment(second, 1);
        });
        channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap();
        assert_eq!((syncpoints.value(first), syncpoints.value(second)), (1, 1));
    }

    #[test]
    fn sem_execute_releases_and_acquires() {
        let release = [
            header(1, 6, SEM_ADDR_LO, 5),
            0x1000,
            1,
            0x1234,
            0x5678,
            1 << 24 | 1,
        ];
        let (mappings, mut memory, entry) = setup(&release);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000), 0x1234);
        assert_eq!(u32_at(&memory, 0x1004), 0x5678);
        // ACQ_STRICT_GEQ of 0x1000 holds; of 0x2000 it does not.
        let acquire = |payload: u32| {
            [
                header(1, 6, SEM_ADDR_LO, 3),
                0x1000,
                1,
                payload,
                header(1, 6, SEM_EXECUTE, 1),
                2,
            ]
        };
        let (mappings, mut memory, entry) = setup(&acquire(0x1000));
        memory.0[0x1000..0x1004].copy_from_slice(&0x1234_u32.to_le_bytes());
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        let (mappings, mut memory, entry) = setup(&acquire(0x2000));
        let error = Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GPU SEM_EXECUTE acquire at 0x100001000, which holds 0x0, for \
             0x2000: no work changes it"
        );
    }

    /// A release to GPU addresses that are not mapped goes nowhere, with a
    /// warning.
    #[test]
    fn a_release_to_unmapped_addresses_goes_nowhere() {
        let (mappings, mut memory, entry) =
            setup(&[header(1, 6, SEMAPHORE_A, 4), 0, 0, 3, 0x0110_0002]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(
            memory.1,
            ["the GPU writes 0x4 bytes at 0x0, which is not mapped; Smac drops them, as Eden does"]
        );
    }

    #[test]
    fn timestamps_and_unmapped_pushbuffers_give_errors() {
        // A release of 16 bytes: the payload as a u64 and the timestamp of
        // 1 s.
        let (mappings, mut memory, entry) = setup(&[header(1, 6, SEMAPHORE_A, 4), 1, 0x1000, 3, 2]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(memory.0[0x1000..0x1008], 3u64.to_le_bytes());
        assert_eq!(memory.0[0x1008..0x1010], 614_400_000u64.to_le_bytes());
        let (mappings, mut memory, mut entry) = setup(&[header(4, 6, SEMAPHORE_A, 0)]);
        entry[4] = 2;
        let error = Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GPU access to 0x200000000, which is not mapped, in a GPFIFO entry of 1 \
             words at 0x200000000"
        );
    }

    /// LAUNCH_DMA copies lines from pitch memory to pitch memory, with the
    /// pitches of its methods, before it releases its semaphore.
    #[test]
    fn a_dma_launch_copies_pitch_lines() {
        let mut words = vec![
            header(1, 4, SET_OBJECT, 1),
            AMPERE_DMA_COPY_B,
            // From GPU 0x1_0000_1100 to 0x1_0000_1200, pitches 0x10 and
            // 0x20, lines of 6 bytes, 2 lines.
            header(1, 4, DMA_OFFSET_IN_UPPER, 8),
            1,
            0x1100,
            1,
            0x1200,
            0x10,
            0x20,
            6,
            2,
            // A copy (type 2, non-pipelined), both layouts pitch,
            // MULTI_LINE_ENABLE.
            header(1, 4, DMA_LAUNCH, 1),
            2 | 1 << 7 | 1 << 8 | 1 << 9,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        memory.0[0x1100..0x1106].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        memory.0[0x1110..0x1116].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(memory.0[0x1200..0x1208], [1, 2, 3, 4, 5, 6, 0, 0]);
        assert_eq!(memory.0[0x1220..0x1226], [7, 8, 9, 10, 11, 12]);
        // A launch with no data transfer copies nothing.
        words.pop();
        words.push(1 << 7 | 1 << 8 | 1 << 9);
        let (mappings, mut memory, entry) = setup(&words);
        memory.0[0x1100] = 1;
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(memory.0[0x1200], 0);
    }

    #[test]
    fn a_dma_launch_releases_its_semaphore() {
        let (mappings, mut memory, entry) = setup(&[
            header(1, 4, SET_OBJECT, 1),
            AMPERE_DMA_COPY_B,
            header(1, 4, DMA_SEMAPHORE_A, 3),
            1,
            0x1010,
            8,
            header(1, 4, DMA_LAUNCH, 1),
            1 << 3,
        ]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1010), 8);
        // Two words, from SET_SEMAPHORE_PAYLOAD_UPPER; a reduction gives an
        // error.
        let two_words = |launch: u32| {
            [
                header(1, 4, SET_OBJECT, 1),
                AMPERE_DMA_COPY_B,
                header(1, 4, DMA_SEMAPHORE_A, 4),
                1,
                0x1010,
                8,
                9,
                header(1, 4, DMA_LAUNCH, 1),
                launch,
            ]
        };
        let (mappings, mut memory, entry) = setup(&two_words(1 << 3 | 1 << 27));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1014), 9);
        let (mappings, mut memory, entry) = setup(&two_words(1 << 3 | 1 << 19));
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// ACQ_NOR holds when the NOR of the value and the payload is not 0.
    #[test]
    fn acq_nor_holds_for_a_nor_that_is_not_0() {
        let acquire = |payload: u32| {
            [
                header(1, 6, SEM_ADDR_LO, 3),
                0x1000,
                1,
                payload,
                header(1, 6, SEM_EXECUTE, 1),
                5,
            ]
        };
        // Value 1: the NOR with 1 is !1, not 0.
        let (mappings, mut memory, entry) = setup(&acquire(1));
        memory.0[0x1000] = 1;
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        // Value 0xffff_ffff: the NOR with 0 is 0 in 32 bits.
        let (mappings, mut memory, entry) = setup(&acquire(0));
        memory.0[0x1000..0x1004].copy_from_slice(&[0xff; 4]);
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// END_PB_SEGMENT ends the words of the entry.
    #[test]
    fn end_pb_segment_ends_the_entry() {
        let (mappings, mut memory, entry) = setup(&[
            header(7, 0, 0, 0),
            header(1, 6, SEMAPHORE_A, 4),
            1,
            0x1000,
            3,
            0x0110_0002,
        ]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000), 0);
        // GRP2_USE_TERT with TERT_OP 1 is not defined.
        let (mappings, mut memory, entry) = setup(&[2 << 29 | 1 << 16]);
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// REPORT_SEMAPHORE_EXECUTE releases one word or 64 bits, with the
    /// fields of each class.
    #[test]
    fn report_semaphore_execute_releases_its_payload() {
        let execute = |class: u32, operation: u32| {
            [
                header(1, 0, SET_OBJECT, 1),
                class,
                header(1, 0, REPORT_PAYLOAD_LOWER, 5),
                0x1234,
                0x5678,
                0x1000,
                1,
                operation,
            ]
        };
        // AMPERE_B: STRUCTURE_SIZE one word at 14:13.
        let (mappings, mut memory, entry) = setup(&execute(AMPERE_B, 1 << 13));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000), 0x1234);
        assert_eq!(u32_at(&memory, 0x1004), 0);
        // AMPERE_COMPUTE_B: two words (4:3) of a 64-bit payload (12:12).
        let (mappings, mut memory, entry) = setup(&execute(AMPERE_COMPUTE_B, 2 << 3 | 1 << 12));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1004), 0x5678);
        // Four words, with a timestamp.
        let (mappings, mut memory, entry) = setup(&execute(AMPERE_B, 0));
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// The inline-to-memory LAUNCH_DMA releases its semaphore.
    #[test]
    fn an_inline_to_memory_launch_releases_its_semaphore() {
        let launch = |value: u32| {
            [
                header(1, 2, SET_OBJECT, 1),
                AMPERE_COMPUTE_B,
                header(1, 2, I2M_SEMAPHORE_A, 3),
                1,
                0x1008,
                6,
                header(1, 2, I2M_LAUNCH_DMA, 1),
                value,
            ]
        };
        // COMPLETION_TYPE FLUSH_ONLY: no release.
        let (mappings, mut memory, entry) = setup(&launch(1 << 4 | 1 << 12));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1008), 0);
        let (mappings, mut memory, entry) = setup(&launch(2 << 4 | 1 << 12));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1008), 6);
        // With REDUCTION_ENABLE.
        let (mappings, mut memory, entry) = setup(&launch(2 << 4 | 1 << 12 | 2));
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// An inline-to-memory transfer writes its lines at their pitch, and
    /// releases its semaphore after the last word of data.
    #[test]
    fn an_inline_to_memory_transfer_writes_its_data() {
        let words = [
            header(1, 2, SET_OBJECT, 1),
            AMPERE_COMPUTE_B,
            header(1, 2, I2M_SEMAPHORE_A, 3),
            1,
            0x1008,
            6,
            // Two lines of 6 bytes, 0x20 bytes apart, at GPU 0x1_0000_1100.
            header(1, 2, I2M_LINE_LENGTH_IN, 5),
            6,
            2,
            1,
            0x1100,
            0x20,
            // PITCH layout, RELEASE_SEMAPHORE of one word.
            header(1, 2, I2M_LAUNCH_DMA, 1),
            1 | 2 << 4 | 1 << 12,
            header(3, 2, I2M_LOAD_INLINE_DATA, 3),
            0x4433_2211,
            0x2211_6655,
            0x6655_4433,
        ];
        let (mappings, mut memory, entry) = setup(&words[..words.len() - 1]);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        // The last word has not come: no data and no release yet.
        assert_eq!(u32_at(&memory, 0x1008), 0);
        assert_eq!(u32_at(&memory, 0x1100), 0);
        let (mappings, mut memory, entry) = setup(&words);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(
            memory.0[0x1100..0x1106],
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
        );
        assert_eq!(memory.0[0x1106..0x1108], [0, 0]);
        assert_eq!(
            memory.0[0x1120..0x1126],
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
        );
        assert_eq!(u32_at(&memory, 0x1008), 6);
    }

    /// Each channel keeps its own macros: a channel that did not upload
    /// macro 0 cannot call it.
    #[test]
    fn each_channel_has_its_own_macros() {
        let code = crate::mme::tests::emit_parameter_macro(I2M_LINE_LENGTH_IN);
        let mut words = upload_macro(&code);
        words.extend([header(1, 2, mme::CALL_MME_MACRO, 1), 0x77]);
        let first = words.len();
        words.extend([
            header(1, 2, SET_OBJECT, 1),
            AMPERE_COMPUTE_B,
            header(1, 2, mme::CALL_MME_MACRO, 1),
            0x88,
        ]);
        let (mappings, mut memory, _) = setup(&words);
        let syncpoints = SyncPoints::default();
        let channels = Channels::default();
        channels.with(1, |channel| {
            channel.queue_entries(&gpfifo_entry(0, first)).unwrap()
        });
        channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap();
        channels.with(2, |channel| {
            channel.queue_entries(&gpfifo_entry(first, 4)).unwrap()
        });
        let error = channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("MME macro 0 has no start address"),
            "{error}"
        );
    }

    #[test]
    fn constant_buffer_loads_write_memory() {
        // AMPERE_B on subchannel 0; the constant buffer at GPU 0x1_0000_1000
        // from offset 8; two words, through LOAD_CONSTANT_BUFFER(0) and (1).
        let (mappings, mut memory, entry) = setup(&[
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, CONSTANT_BUFFER_SELECTOR_B, 3),
            1,
            0x1000,
            8,
            header(1, 0, LOAD_CONSTANT_BUFFER, 2),
            0xaa,
            0xbb,
        ]);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1008), 0xaa);
        assert_eq!(u32_at(&memory, 0x100c), 0xbb);
    }

    /// BIND_GROUP_CONSTANT_BUFFER binds the constant buffer of the
    /// selector to a slot of a stage group, and unbinds the slot without
    /// VALID; a slot past 17 gives an error.
    #[test]
    fn constant_buffers_bind_to_stage_groups() {
        let bind = |group: u32, value: u32| {
            [
                header(
                    1,
                    0,
                    BIND_GROUP_CONSTANT_BUFFER + group * BIND_GROUP_STRIDE,
                    1,
                ),
                value,
            ]
        };
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, CONSTANT_BUFFER_SELECTOR_A, 3),
            0x100,
            1,
            0x1000,
        ];
        words.extend(bind(4, 3 << 4 | 1));
        words.extend(bind(1, 2 << 4 | 1));
        words.extend(bind(1, 2 << 4));
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.constant_buffers[4][3], Some((0x1_0000_1000, 0x100)));
        assert_eq!(channel.constant_buffers[1][2], None);
        let (mappings, mut memory, entry) = setup(&[
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, BIND_GROUP_CONSTANT_BUFFER, 1),
            18 << 4 | 1,
        ]);
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
    }

    /// The capture describes each color target of SET_CT_SELECT: its
    /// address, size and format.
    #[test]
    fn the_capture_describes_the_color_targets() {
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, 0x121c / 4, 1),
            2,
        ];
        for (target, address) in [(0, 0x1_0000_2000_u64), (1, 0x2_0000_0000)] {
            words.extend([
                header(1, 0, (0x800 + target * 0x40) / 4, 5),
                (address >> 32) as u32,
                address as u32,
                1280,
                720,
                0xd5,
            ]);
        }
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(
            channel.color_targets(0, "draw"),
            "draw: 2 color targets; 0x100002000 1280x720 format 0xd5; 0x200000000 1280x720 \
             format 0xd5"
        );
    }

    /// The state of a draw comes from the methods: its topology and
    /// vertices, color targets, viewport, programs and vertex streams. A
    /// draw without a pixel program gives an error.
    #[test]
    fn a_draw_takes_its_state_from_the_methods() {
        let program = |stage: u32, kind: u32, address: u32| {
            [
                header(1, 0, PIPELINE_SHADER + stage * PIPELINE_STRIDE, 1),
                1 | kind << 4,
                header(
                    1,
                    0,
                    PIPELINE_SHADER + stage * PIPELINE_STRIDE + 0x14 / 4,
                    2,
                ),
                1,
                address,
            ]
        };
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            // One color target: target 2.
            header(1, 0, CT_SELECT, 1),
            1 | 2 << 4,
            header(1, 0, (0x800 + 2 * 0x40) / 4, 5),
            1,
            0x8000,
            8,
            4,
            0xd5,
            header(1, 0, VIEWPORT_SCALE_X, 6),
            4.0_f32.to_bits(),
            2.0_f32.to_bits(),
            0.5_f32.to_bits(),
            4.0_f32.to_bits(),
            2.0_f32.to_bits(),
            0.5_f32.to_bits(),
            // Stream 0: stride 32, enabled, at GPU 0x1_0000_3000.
            header(1, 0, VERTEX_STREAM_A_FORMAT, 3),
            32 | 1 << 12,
            1,
            0x3000,
            header(1, 0, VERTEX_ATTRIBUTE_A, 1),
            0x01 << 21 | 7 << 27,
            header(1, 0, VERTEX_ARRAY_START, 2),
            0,
            3,
            // Blending of target 0 with the common equation: ADD, ONE,
            // ONE_MINUS_SRC_ALPHA, and alpha as the color (not separate).
            header(1, 0, BLEND_EQUATION[0], 3),
            0x8006,
            0x4001,
            0x4303,
            header(1, 0, BLEND, 1),
            1,
            header(1, 0, CT_WRITE, 1),
            0x1111,
            header(1, 0, BLEND_CONST_RED, 1),
            0.5_f32.to_bits(),
            header(1, 0, BEGIN, 1),
            4,
        ];
        words.extend(program(1, 1, 0x1000));
        let without_pixel = words.len();
        words.extend(program(5, 5, 0x2000));
        let mut channel = Channel::default();
        let (mappings, mut memory, entry) = setup(&words[..without_pixel]);
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(
            channel.draw_state(0).err().as_deref(),
            Some("a draw without a vertex or a pixel program")
        );
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        let state = channel.draw_state(0).unwrap();
        assert_eq!((state.topology, state.first, state.count), (4, 0, 3));
        assert!(state.index_buffer.is_none());
        assert_eq!(state.targets.len(), 1);
        assert_eq!(state.targets[0].address, 0x1_0000_8000);
        assert_eq!(state.viewport, [4.0, 2.0, 0.5, 4.0, 2.0, 0.5]);
        assert!(state.depth_minus_one_to_one);
        assert_eq!(
            (state.vertex_program, state.pixel_program),
            (0x1_0000_1000, 0x1_0000_2000)
        );
        assert_eq!(state.attributes[0], 0x01 << 21 | 7 << 27);
        assert_eq!(state.base_instance, 0);
        assert_eq!(
            state.blends,
            [crate::metal_draw::Blend {
                enabled: true,
                color_op: 0x8006,
                color_source: 0x4001,
                color_dest: 0x4303,
                alpha_op: 0x8006,
                alpha_source: 0x4001,
                alpha_dest: 0x4303,
                write: 0x1111,
            }]
        );
        assert_eq!(state.blend_constant, [0.5, 0.0, 0.0, 0.0]);
        let stream = state.streams[0];
        assert_eq!(
            (stream.address, stream.stride, stream.enabled),
            (0x1_0000_3000, 32, true)
        );
    }

    /// BEGIN INSTANCE_ID counts the instance of a draw: FIRST (0) sets it
    /// to 0, SUBSEQUENT (1) adds 1, UNCHANGED (2) keeps it; the global base
    /// instance adds to it. SET_VERTEX_STREAM_A_FREQUENCY is the divisor.
    #[test]
    fn begin_counts_the_instances() {
        let begin = |instance_id: u32| [header(1, 0, BEGIN, 1), 4 | instance_id << 26];
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, GLOBAL_BASE_INSTANCE_INDEX, 1),
            10,
            header(1, 0, VERTEX_STREAM_A_FORMAT + 4 + 3, 1),
            3,
        ];
        for instance_id in [0, 1, 1, 2] {
            words.extend(begin(instance_id));
        }
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.instance, 2);
        words.extend(begin(0));
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.instance, 0);
        assert_eq!(channel.engine_value(0, GLOBAL_BASE_INSTANCE_INDEX), 10);
        assert_eq!(channel.engine_value(0, VERTEX_STREAM_A_FORMAT + 4 + 3), 3);
    }

    /// The depth target comes from SET_ZT_* when SET_ZT_SELECT selects
    /// one, and the depth state from the depth methods.
    #[test]
    fn the_depth_target_comes_from_its_methods() {
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, ZT_A, 3),
            1,
            0x4000,
            0x0a,
            header(1, 0, ZT_SIZE_A, 2),
            640,
            480,
            header(1, 0, DEPTH_TEST, 1),
            1,
            header(1, 0, DEPTH_FUNC, 1),
            0x201,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert!(channel.depth_target(0).is_none());
        words.extend([header(1, 0, ZT_SELECT, 1), 1]);
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        let state = channel.depth_state(0).unwrap();
        let target = state.target;
        assert_eq!(
            (target.address, target.width, target.height, target.format),
            (0x1_0000_4000, 640, 480, 0x0a)
        );
        assert!(target.depth && state.test && !state.write);
        assert_eq!(state.func, 0x201);
        assert!(state.stencil.is_none());
    }

    /// Render enable: FALSE and TRUE decide alone; RENDER_IF_EQUAL and
    /// RENDER_IF_NOT_EQUAL compare the u64 at the address with the u64 16
    /// bytes after it; a mode never set renders; both the global and the
    /// regular mode must allow it.
    #[test]
    fn render_enable_follows_its_modes() {
        let enabled = |methods: &[(u32, u32)], second: u64| {
            let mut words = vec![header(1, 0, SET_OBJECT, 1), AMPERE_B];
            for &(a, mode) in methods {
                words.extend([header(1, 0, a, 3), 1, 0x1000, mode]);
            }
            let (mappings, mut memory, entry) = setup(&words);
            memory.0[0x1000..0x1008].copy_from_slice(&5_u64.to_le_bytes());
            memory.0[0x1010..0x1018].copy_from_slice(&second.to_le_bytes());
            let mut channel = Channel::default();
            channel.run(&entry, &mappings, &mut memory).unwrap();
            channel.render_enabled(0, &mappings, &mut memory)
        };
        assert!(enabled(&[], 0).unwrap());
        assert!(!enabled(&[(RENDER_ENABLE_A, 0)], 0).unwrap());
        assert!(enabled(&[(GLOBAL_RENDER_ENABLE_A, 1)], 0).unwrap());
        assert!(enabled(&[(RENDER_ENABLE_A, 3)], 5).unwrap());
        assert!(!enabled(&[(RENDER_ENABLE_A, 3)], 6).unwrap());
        assert!(enabled(&[(RENDER_ENABLE_A, 4)], 6).unwrap());
        assert!(!enabled(&[(GLOBAL_RENDER_ENABLE_A, 0), (RENDER_ENABLE_A, 1)], 0).unwrap());
        assert!(enabled(&[(RENDER_ENABLE_A, 2)], 0).is_err());
    }

    /// The draw at END is indexed after DRAW_INDEX_BUFFER; END then ends
    /// the indexed draw, so the next END draws the vertex array.
    #[test]
    fn end_draws_with_the_index_buffer_and_then_forgets_it() {
        let words = [
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, DRAW_INDEX_BUFFER, 1),
            6,
        ];
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        let mut indexed = Vec::new();
        for _ in 0..2 {
            channel
                .end(0, &mappings, &mut memory, |channel, _| {
                    indexed.push(channel.indexed)
                })
                .unwrap();
        }
        assert_eq!(indexed, [true, false]);
    }

    /// Each LOAD_CONSTANT_BUFFER write gives the constant buffer a new
    /// number, which the draw state carries for its bound slots, so that a
    /// renderer copies a buffer again only after a write; a slot without a
    /// write has 0.
    #[test]
    fn constant_buffer_writes_are_numbered() {
        let mut words = vec![
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, CT_SELECT, 1),
            1,
            header(1, 0, 0x800 / 4, 5),
            1,
            0x8000,
            8,
            4,
            0xd5,
            header(1, 0, CONSTANT_BUFFER_SELECTOR_A, 3),
            0x100,
            1,
            0x1000,
            // Slot 0 of the vertex group, slot 1 of the pixel group.
            header(1, 0, BIND_GROUP_CONSTANT_BUFFER, 1),
            1,
            header(1, 0, BIND_GROUP_CONSTANT_BUFFER + 4 * BIND_GROUP_STRIDE, 1),
            1 << 4 | 1,
        ];
        for (stage, kind, address) in [(1, 1, 0x1000), (5, 5, 0x2000)] {
            let base = PIPELINE_SHADER + stage * PIPELINE_STRIDE;
            words.extend([header(1, 0, base, 1), 1 | kind << 4]);
            words.extend([header(1, 0, base + 0x14 / 4, 2), 1, address]);
        }
        let writes = |words: &[u32]| {
            let (mappings, mut memory, entry) = setup(words);
            let mut channel = Channel::default();
            channel.run(&entry, &mappings, &mut memory).unwrap();
            channel.draw_state(0).unwrap().constant_buffer_writes
        };
        assert_eq!(writes(&words), [vec![0; 18], vec![0; 18]]);
        words.extend([header(1, 0, LOAD_CONSTANT_BUFFER, 1), 7]);
        let first = writes(&words);
        assert_ne!(first[0][0], 0);
        assert_eq!(first[1][1], first[0][0]);
        assert_eq!(first[1][0], 0);
        words.extend([header(1, 0, LOAD_CONSTANT_BUFFER, 1), 8]);
        let second = writes(&words);
        assert_ne!(second[0][0], first[0][0]);
    }

    /// Disabled color targets at the end of SET_CT_SELECT take no
    /// attachment; a disabled target before an enabled one is an error.
    #[test]
    fn trailing_disabled_color_targets_are_dropped() {
        let targets = |select: u32| {
            let mut words = vec![
                header(1, 0, SET_OBJECT, 1),
                AMPERE_B,
                header(1, 0, CT_SELECT, 1),
                select,
                // Target 0 is enabled; target 1 has format 0 (disabled).
                header(1, 0, 0x800 / 4, 5),
                1,
                0x8000,
                8,
                4,
                0xd5,
            ];
            for (stage, kind, address) in [(1, 1, 0x1000), (5, 5, 0x2000)] {
                let base = PIPELINE_SHADER + stage * PIPELINE_STRIDE;
                words.extend([header(1, 0, base, 1), 1 | kind << 4]);
                words.extend([header(1, 0, base + 0x14 / 4, 2), 1, address]);
            }
            let (mappings, mut memory, entry) = setup(&words);
            let mut channel = Channel::default();
            channel.run(&entry, &mappings, &mut memory).unwrap();
            channel.draw_state(0).map(|state| state.targets.len())
        };
        // Two targets, 0 then 1: target 1 is dropped.
        assert_eq!(targets(2 | 1 << 7), Ok(1));
        // Two targets, 1 then 0: the disabled one comes first.
        assert!(targets(2 | 1 << 4).is_err());
    }

    /// A clear draws into the color target of MRT_SELECT: its address,
    /// width, height and format from SET_COLOR_TARGET_*.
    #[test]
    fn a_color_target_comes_from_its_methods() {
        let (mappings, mut memory, entry) = setup(&[
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, (0x800 + 0x40) / 4, 5),
            1,
            0x2000,
            640,
            480,
            0xd5,
        ]);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        let desc = channel.color_target(0, 1);
        assert_eq!(
            (desc.address, desc.width, desc.height, desc.format),
            (0x1_0000_2000, 640, 480, 0xd5)
        );
    }

    /// SET_FALCON04 sets MME scratch register 0 to 1 at once, as the
    /// firmware does when it wrote the privileged register.
    #[test]
    fn set_falcon04_completes_at_once() {
        let (mappings, mut memory, entry) = setup(&[
            header(1, 0, SET_OBJECT, 1),
            AMPERE_B,
            header(1, 0, SET_FALCON04, 1),
            0x1234,
        ]);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.engine_value(0, MME_SCRATCH_0), 1);
    }

    /// The words that set AMPERE_COMPUTE_B on subchannel 2 and upload
    /// `code` as macro 0 at instruction 0.
    fn upload_macro(code: &[u32]) -> Vec<u32> {
        let mut words = vec![
            header(1, 2, SET_OBJECT, 1),
            AMPERE_COMPUTE_B,
            header(1, 2, mme::LOAD_MME_START_ADDRESS_RAM_POINTER, 2),
            0,
            0,
            header(1, 2, mme::LOAD_MME_INSTRUCTION_RAM_POINTER, 1),
            0,
            header(3, 2, mme::LOAD_MME_INSTRUCTION_RAM, code.len() as u32),
        ];
        words.extend(code);
        words
    }

    /// A pushbuffer uploads a macro and calls it: the macro emits its
    /// parameter to the engine. A CALL_MME_DATA without its CALL_MME_MACRO
    /// gives an error.
    #[test]
    fn a_called_macro_emits_methods() {
        let code = crate::mme::tests::emit_parameter_macro(I2M_LINE_LENGTH_IN);
        let mut words = upload_macro(&code);
        words.extend([header(1, 2, mme::CALL_MME_MACRO, 1), 0x77]);
        let (mappings, mut memory, entry) = setup(&words);
        let mut channel = Channel::default();
        channel.run(&entry, &mappings, &mut memory).unwrap();
        assert_eq!(channel.engine_value(2, I2M_LINE_LENGTH_IN), 0x77);
        let (mappings, mut memory, entry) = setup(&[
            header(1, 2, SET_OBJECT, 1),
            AMPERE_COMPUTE_B,
            header(1, 2, mme::CALL_MME_MACRO + 1, 1),
            0x77,
        ]);
        let error = Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap_err();
        assert!(
            error.to_string().contains("without its CALL_MME_MACRO"),
            "{error}"
        );
    }

    /// The GPU address of guest 0 in `setup`.
    const GPU: u64 = 0x1_0000_0000;

    /// The second word of a release slot (bits 31:0 of it): ENABLE (23) and
    /// STRUCTURE_SIZE SEMAPHORE_ONE_WORD (31:30), and REDUCTION_ENABLE (26),
    /// REDUCTION_OP (22:20), REDUCTION_FORMAT SIGNED (25:24) and
    /// MEMBAR_TYPE (19), from the fields of RELEASE0 in clc7c0qmd.h.
    const ONE_WORD: u32 = 1 << 23 | 1 << 30;
    const REDUCTION: u32 = 1 << 26;
    const SIGNED: u32 = 1 << 24;
    const MEMBAR: u32 = 1 << 19;

    /// A QMD V03_00 with the dependence count `count`: word 18 holds
    /// QMD_VERSION (579:576) 0 and QMD_MAJOR_VERSION (583:580) 3, and word 4
    /// holds DEPENDENCE_COUNTER (157:142) at its bits 29:14.
    fn qmd(count: u32) -> [u32; QMD_WORDS] {
        let mut words = [0; QMD_WORDS];
        words[18] = 0x30;
        words[4] = count << 14;
        words
    }

    /// Sets the release slot at `word` (24, 28 or 52) of `qmd` to a release
    /// of `payload` at the GPU address `address`, with `flags` in the
    /// second word.
    fn set_release(
        qmd: &mut [u32; QMD_WORDS],
        word: usize,
        address: u64,
        flags: u32,
        payload: u32,
    ) {
        qmd[word] = address as u32;
        qmd[word + 1] = flags | (address >> 32) as u32;
        qmd[word + 2] = payload;
    }

    /// Makes `dependent` the dependent QMD of `qmd`, with
    /// DEPENDENT_QMD0_ACTION `action`: DEPENDENT_QMD0_POINTER is word 15,
    /// and ENABLE (512) and ACTION (515:513) are bits 0 and 3:1 of word 16.
    fn set_dependent(qmd: &mut [u32; QMD_WORDS], dependent: u64, action: u32) {
        qmd[15] = (dependent >> 8) as u32;
        qmd[16] = 1 | action << 1;
    }

    fn put_qmd(memory: &mut Bytes, address: usize, qmd: &[u32; QMD_WORDS]) {
        for (index, word) in qmd.iter().enumerate() {
            let start = address + index * 4;
            memory.0[start..start + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    fn put_u32(memory: &mut Bytes, address: usize, value: u32) {
        memory.0[address..address + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// The words that send `value` to the PCAS method `method` of
    /// AMPERE_COMPUTE_B on subchannel 1, for the QMD at the GPU address
    /// `qmd`.
    fn pcas(method: u32, qmd: u64, value: u32) -> [u32; 6] {
        [
            header(1, 1, SET_OBJECT, 1),
            AMPERE_COMPUTE_B,
            header(1, 1, SEND_PCAS_A, 1),
            (qmd >> 8) as u32,
            header(1, 1, method, 1),
            value,
        ]
    }

    /// SEND_SIGNALING_PCAS2_B with `value`, for the QMD at `qmd`.
    fn pcas2(qmd: u64, value: u32) -> [u32; 6] {
        pcas(SEND_SIGNALING_PCAS2_B, qmd, value)
    }

    /// The GPFIFO entry of the `words` words of the pushbuffer of `setup`
    /// from its word `start`.
    fn gpfifo_entry(start: usize, words: usize) -> [u8; 8] {
        let mut entry = [0; 8];
        entry[0..4].copy_from_slice(&(start as u32 * 4).to_le_bytes());
        entry[4..8].copy_from_slice(&(1 | (words as u32) << 10).to_le_bytes());
        entry
    }

    /// Runs `words` with `qmd` at guest 0x1000, and gives the result and
    /// the memory.
    fn run_qmd(words: &[u32], qmd: &[u32; QMD_WORDS]) -> (Result<(), Error>, Bytes) {
        let (mappings, mut memory, entry) = setup(words);
        put_qmd(&mut memory, 0x1000, qmd);
        let result = Channel::default().run(&entry, &mappings, &mut memory);
        (result, memory)
    }

    #[test]
    fn a_qmd_field_may_span_two_words() {
        let mut words = [0; QMD_WORDS];
        words[0] = 0xab00_0000;
        words[1] = 0x1cd;
        let qmd = Qmd(words);
        assert_eq!(qmd.get(mw(39, 24)), 0xcdab);
        assert_eq!(qmd.get(mw(31, 0)), 0xab00_0000);
        assert_eq!(qmd.get(mw(40, 40)), 1);
        assert_eq!(qmd.slot_field(32, mw(7, 0)), 0xcd);
    }

    /// SEND_SIGNALING_PCAS2_B SCHEDULE and SEND_SIGNALING_PCAS_B SCHEDULE
    /// run a QMD, whose RELEASE0 releases its payload.
    #[test]
    fn a_scheduled_qmd_releases_its_payload() {
        let mut qmd = qmd(0);
        set_release(&mut qmd, 24, GPU + 0x1800, ONE_WORD, 5);
        let (result, memory) = run_qmd(&pcas2(GPU + 0x1000, 2), &qmd);
        result.unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 5);
        let (result, memory) = run_qmd(&pcas(SEND_SIGNALING_PCAS_B, GPU + 0x1000, 2), &qmd);
        result.unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 5);
        // NOP and INVALIDATE do not run it.
        for value in [0, 1] {
            let (result, memory) = run_qmd(&pcas2(GPU + 0x1000, value), &qmd);
            result.unwrap();
            assert_eq!(u32_at(&memory, 0x1800), 0);
        }
    }

    /// RELEASE1 and RELEASE2 (word 52) release too; a slot without ENABLE
    /// does not.
    #[test]
    fn release1_and_release2_release_their_payloads() {
        let mut qmd = qmd(0);
        set_release(&mut qmd, 24, GPU + 0x1800, ONE_WORD & !(1 << 23), 9);
        set_release(&mut qmd, 28, GPU + 0x1804, ONE_WORD, 6);
        set_release(&mut qmd, 52, GPU + 0x1808, ONE_WORD, 7);
        let (result, memory) = run_qmd(&pcas2(GPU + 0x1000, 3), &qmd);
        result.unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 0);
        assert_eq!(u32_at(&memory, 0x1804), 6);
        assert_eq!(u32_at(&memory, 0x1808), 7);
    }

    /// Releases with REDUCTION_ENABLE combine their payloads with the
    /// memory, and releases with MEMBAR_TYPE (bit 19) write the larger of
    /// the two, as in Lichii.
    #[test]
    fn qmd_releases_reduce() {
        let mut first = qmd(0);
        set_release(
            &mut first,
            24,
            GPU + 0x1800,
            ONE_WORD | REDUCTION | RED_ADD << 20,
            3,
        );
        let signed_max = ONE_WORD | REDUCTION | SIGNED | RED_MAX << 20;
        set_release(&mut first, 28, GPU + 0x1804, signed_max, 2);
        set_release(&mut first, 52, GPU + 0x1808, ONE_WORD | MEMBAR, 4);
        let mut second = qmd(0);
        set_release(&mut second, 24, GPU + 0x1810, ONE_WORD | MEMBAR, 12);
        let unsigned_max = ONE_WORD | REDUCTION | RED_MAX << 20;
        set_release(&mut second, 28, GPU + 0x180c, unsigned_max, 2);
        let mut words = pcas2(GPU + 0x1000, 2).to_vec();
        words.extend(pcas2(GPU + 0x1100, 2));
        let (mappings, mut memory, entry) = setup(&words);
        put_qmd(&mut memory, 0x1000, &first);
        put_qmd(&mut memory, 0x1100, &second);
        put_u32(&mut memory, 0x1800, 10);
        put_u32(&mut memory, 0x1804, 0xffff_fff0);
        put_u32(&mut memory, 0x1808, 9);
        put_u32(&mut memory, 0x180c, 0xffff_fff0);
        put_u32(&mut memory, 0x1810, 5);
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 13);
        // The signed maximum of -16 and 2.
        assert_eq!(u32_at(&memory, 0x1804), 2);
        // MEMBAR_TYPE: the larger of 9 and 4, and of 5 and 12.
        assert_eq!(u32_at(&memory, 0x1808), 9);
        assert_eq!(u32_at(&memory, 0x1810), 12);
        assert_eq!(u32_at(&memory, 0x180c), 0xffff_fff0);
    }

    #[test]
    fn reductions_follow_their_operations() {
        assert_eq!(reduce(RED_ADD, false, u32::MAX, 2), 1);
        assert_eq!(reduce(RED_MIN, true, u32::MAX, 1), u32::MAX);
        assert_eq!(reduce(RED_MIN, false, u32::MAX, 1), 1);
        assert_eq!(reduce(RED_MAX, true, u32::MAX, 1), 1);
        assert_eq!(reduce(RED_INC, false, 2, 3), 3);
        assert_eq!(reduce(RED_INC, false, 3, 3), 0);
        assert_eq!(reduce(RED_DEC, false, 4, 5), 3);
        assert_eq!(reduce(RED_DEC, false, 0, 5), 5);
        assert_eq!(reduce(RED_DEC, false, 6, 5), 5);
        assert_eq!(reduce(RED_AND, false, 0b1100, 0b1010), 0b1000);
        assert_eq!(reduce(RED_OR, false, 0b1100, 0b1010), 0b1110);
        assert_eq!(reduce(7, false, 0b1100, 0b1010), 0b0110);
    }

    /// A QMD runs when its dependence count reaches 0: a completed QMD
    /// decrements the count of its dependent QMD, DECREMENT_DEPENDENCE
    /// decrements it by OFFSET_MINUS_ONE plus 1, and decrements before the
    /// QMD is scheduled count when it is.
    #[test]
    fn a_dependent_qmd_runs_when_its_count_reaches_0() {
        let mut first = qmd(0);
        set_release(&mut first, 24, GPU + 0x1800, ONE_WORD, 1);
        set_dependent(&mut first, GPU + 0x1100, QMD_DECREMENT_DEPENDENCE);
        let mut second = qmd(2);
        set_release(&mut second, 24, GPU + 0x1810, ONE_WORD, 1);
        let mut third = qmd(2);
        set_release(&mut third, 24, GPU + 0x1820, ONE_WORD, 1);
        let mut words = pcas2(GPU + 0x1100, 3).to_vec();
        words.extend(pcas2(GPU + 0x1000, 3));
        words.extend(pcas2(GPU + 0x1100, 7));
        // DECREMENT_DEPENDENCE by 2, then SCHEDULE.
        words.extend(pcas2(GPU + 0x1200, 7 | 1 << 14));
        words.extend(pcas2(GPU + 0x1200, 2));
        let (mappings, mut memory, _) = setup(&words);
        put_qmd(&mut memory, 0x1000, &first);
        put_qmd(&mut memory, 0x1100, &second);
        put_qmd(&mut memory, 0x1200, &third);
        let mut channel = Channel::default();
        channel
            .run(&gpfifo_entry(0, 12), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 1);
        assert_eq!(u32_at(&memory, 0x1810), 0);
        channel
            .run(&gpfifo_entry(12, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1810), 1);
        channel
            .run(&gpfifo_entry(18, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1820), 0);
        channel
            .run(&gpfifo_entry(24, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1820), 1);
    }

    /// A QMD scheduled on one channel runs when another channel decrements
    /// its dependence count.
    #[test]
    fn the_channels_share_their_qmds() {
        let mut qmd = qmd(1);
        set_release(&mut qmd, 24, GPU + 0x1800, ONE_WORD, 1);
        let mut words = pcas2(GPU + 0x1000, 3).to_vec();
        words.extend(pcas2(GPU + 0x1000, 7));
        let (mappings, mut memory, _) = setup(&words);
        put_qmd(&mut memory, 0x1000, &qmd);
        let syncpoints = SyncPoints::default();
        let channels = Channels::default();
        channels.with(1, |channel| {
            channel.queue_entries(&gpfifo_entry(0, 6)).unwrap()
        });
        channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 0);
        channels.with(2, |channel| {
            channel.queue_entries(&gpfifo_entry(6, 6)).unwrap()
        });
        channels
            .pump_all(&mappings, &mut memory, &syncpoints)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 1);
    }

    /// The report names each channel with its waiting work, and the
    /// count of QMDs in the table.
    #[test]
    fn the_reports_name_the_waiting_work_and_the_qmds() {
        let channels = Channels::default();
        channels.with(3, |channel| {
            channel.queue_entries(&gpfifo_entry(0, 6)).unwrap()
        });
        let report = channels.report();
        assert_eq!(report.len(), 1);
        assert!(
            report[0].starts_with("GPU channel of sync point 3: 1 pieces of work wait, first "),
            "{}",
            report[0]
        );
        assert_eq!(channels.qmd_report(), ["0 QMDs in the table"]);
    }

    /// INCREMENT_DEPENDENCE adds to the count, NOP and INVALIDATE change
    /// nothing, SCHEDULE does not run a completed QMD again, and
    /// INVALIDATE_COPY_SCHEDULE loads its count again with the changes that
    /// came after it completed.
    #[test]
    fn pcas_actions_change_the_count_as_in_lichii() {
        // RELEASE0 adds 1 to the word at 0x1800 each time that the QMD runs.
        let mut qmd = qmd(1);
        set_release(&mut qmd, 24, GPU + 0x1800, ONE_WORD | REDUCTION, 1);
        let mut words = Vec::new();
        for value in [3, 0xc, 1, 0, 7, 7, 2, 7, 3] {
            words.extend(pcas2(GPU + 0x1000, value));
        }
        let (mappings, mut memory, _) = setup(&words);
        put_qmd(&mut memory, 0x1000, &qmd);
        let mut channel = Channel::default();
        channel
            .run(&gpfifo_entry(0, 30), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 0);
        channel
            .run(&gpfifo_entry(30, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 1);
        channel
            .run(&gpfifo_entry(36, 12), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 1);
        // The count of 1 with the decrement after the completion is 0.
        channel
            .run(&gpfifo_entry(48, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 2);
    }

    /// The last word of an inline QMD writes the QMD to its address, and
    /// runs it unless it has REQUIRE_SCHEDULING_PCAS without
    /// SEND_PCAS_ENABLE.
    #[test]
    fn an_inline_qmd_runs_unless_it_waits_for_a_pcas() {
        let inline = |qmd: &[u32; QMD_WORDS], control: u32| {
            let mut words = vec![
                header(1, 1, SET_OBJECT, 1),
                AMPERE_COMPUTE_B,
                header(1, 1, SET_QMD_VIRTUALIZATION_CONTROL, 1),
                control,
                header(1, 1, SET_INLINE_QMD_ADDRESS_A, 2 + QMD_WORDS as u32),
                0,
                ((GPU + 0x1000) >> 8) as u32,
            ];
            words.extend(qmd);
            words
        };
        let mut plain = qmd(0);
        set_release(&mut plain, 24, GPU + 0x1800, ONE_WORD, 3);
        let (mappings, mut memory, entry) = setup(&inline(&plain, 0));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000 + 18 * 4), 0x30);
        assert_eq!(u32_at(&memory, 0x1800), 3);
        // REQUIRE_SCHEDULING_PCAS (140) is bit 12 of word 4.
        let mut waiting = plain;
        waiting[4] |= 1 << 12;
        let mut words = inline(&waiting, 0);
        let length = words.len();
        words.extend(pcas2(GPU + 0x1000, 2));
        let (mappings, mut memory, _) = setup(&words);
        let mut channel = Channel::default();
        channel
            .run(&gpfifo_entry(0, length), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1000 + 18 * 4), 0x30);
        assert_eq!(u32_at(&memory, 0x1800), 0);
        channel
            .run(&gpfifo_entry(length, 6), &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 3);
        // SEND_PCAS_ENABLE (24) runs it at once.
        let (mappings, mut memory, entry) = setup(&inline(&waiting, 1 << 24));
        Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap();
        assert_eq!(u32_at(&memory, 0x1800), 3);
    }

    /// What the null GPU cannot do for a QMD gives an error that names it.
    #[test]
    fn qmds_that_smac_cannot_run_give_errors() {
        let error =
            |words: &[u32], qmd: &[u32; QMD_WORDS]| run_qmd(words, qmd).0.unwrap_err().to_string();
        let plain = qmd(0);
        assert_eq!(
            error(&pcas2(GPU + 0x1000, 6), &plain),
            "unsupported: GPU SEND_SIGNALING_PCAS2_B 0x6 for the QMD at 0x100001000: Smac does \
             not run the PCAS action INCREMENT_PUT (0x6)"
        );
        assert!(
            error(&pcas2(GPU + 0x1000, 0xf), &plain).ends_with("which clc7c0.h does not define")
        );
        assert!(error(&pcas(SEND_PCAS_B, GPU + 0x1000, 0), &plain).contains("SEND_PCAS_B"));
        assert_eq!(
            error(&pcas2(0x2_0000_0000, 2), &plain),
            "unsupported: GPU QMD at 0x200000000, which is not mapped"
        );
        let mut old = plain;
        old[18] = 0x23;
        assert!(error(&pcas2(GPU + 0x1000, 2), &old).contains("version 02_03"));
        // IS_QUEUE (136) is bit 8 of word 4.
        let mut queue = plain;
        queue[4] |= 1 << 8;
        assert!(error(&pcas2(GPU + 0x1000, 2), &queue).contains("IS_QUEUE"));
        // A release of four words, with a timestamp, and one with a trap.
        let mut four_words = plain;
        set_release(&mut four_words, 28, GPU + 0x1800, 1 << 23, 1);
        assert!(error(&pcas2(GPU + 0x1000, 2), &four_words).contains("RELEASE1"));
        let mut trap = plain;
        set_release(&mut trap, 52, GPU + 0x1800, ONE_WORD | 1 << 27, 1);
        assert!(error(&pcas2(GPU + 0x1000, 2), &trap).contains("RELEASE2"));
        // A count of 1, decremented by 2 after the load.
        let mut words = pcas2(GPU + 0x1000, 3).to_vec();
        words.extend(pcas2(GPU + 0x1000, 7 | 1 << 14));
        assert_eq!(
            error(&words, &qmd(1)),
            "unsupported: GPU QMD at 0x100001000: its dependence count went below 0, to -1"
        );
        let mut increment_put = plain;
        set_dependent(&mut increment_put, GPU + 0x1100, 0);
        assert!(error(&pcas2(GPU + 0x1000, 2), &increment_put).contains("QMD_INCREMENT_PUT"));
        // DEPENDENT_QMD1_ENABLE (517) is bit 5 of word 16.
        let mut second = plain;
        second[16] = 1 << 5;
        assert!(error(&pcas2(GPU + 0x1000, 2), &second).contains("DEPENDENT_QMD1_POINTER"));
        // A QMD that loads itself again when it completes.
        let mut endless = plain;
        set_dependent(&mut endless, GPU + 0x1000, QMD_INVALIDATE_COPY_SCHEDULE);
        assert!(error(&pcas2(GPU + 0x1000, 2), &endless).contains("a chain of more than 256"));
    }
}
