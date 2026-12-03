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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::gpu_vm::{GpuMappings, SMALL_PAGE_SIZE};
use crate::hv::Error;
use crate::syncpoint::SyncPoints;

/// The guest memory of the null GPU, at guest virtual addresses, and its
/// warnings.
pub trait GpuMemory {
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error>;
    fn warn(&mut self, text: String);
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
const I2M_SEMAPHORE_A: u32 = 0x1dc / 4;
const I2M_SEMAPHORE_B: u32 = 0x1e0 / 4;
const I2M_SEMAPHORE_C: u32 = 0x1e4 / 4;

/// The semaphore methods of AMPERE_DMA_COPY_B, in words.
const DMA_SEMAPHORE_A: u32 = 0x240 / 4;
const DMA_SEMAPHORE_B: u32 = 0x244 / 4;
const DMA_SEMAPHORE_PAYLOAD: u32 = 0x248 / 4;
const DMA_SEMAPHORE_PAYLOAD_UPPER: u32 = 0x24c / 4;
const DMA_LAUNCH: u32 = 0x300 / 4;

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
}

/// The channels of the null GPU, by the sync point of each channel, which
/// the nvdrv sessions and the GPU task share.
#[derive(Clone, Debug, Default)]
pub struct Channels(Arc<Mutex<BTreeMap<u32, Channel>>>);

impl Channels {
    /// Runs `change` on the channel of the sync point `id`, a new channel
    /// if it has none.
    pub fn with<R>(&self, id: u32, change: impl FnOnce(&mut Channel) -> R) -> R {
        change(self.lock().entry(id).or_default())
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
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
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
                    let words = read_gpu(mappings, memory, start, (length - done) as usize * 4)?;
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
        match (self.classes[subchannel], method) {
            (AMPERE_B | AMPERE_COMPUTE_B, REPORT_SEMAPHORE_D) => {
                self.report_semaphore(subchannel, value, mappings, memory)
            }
            (AMPERE_B | AMPERE_COMPUTE_B, REPORT_SEMAPHORE_EXECUTE) => {
                self.report_semaphore_execute(subchannel, value, mappings, memory)
            }
            (AMPERE_B | AMPERE_COMPUTE_B, I2M_LAUNCH_DMA) => {
                self.i2m_semaphore(subchannel, value, mappings, memory)
            }
            (AMPERE_DMA_COPY_B, DMA_LAUNCH) => {
                self.dma_semaphore(subchannel, value, mappings, memory)
            }
            _ => Ok(()),
        }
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
            2 if operation >> 24 & 1 == 1 => {
                release(mappings, memory, address, &payload.to_le_bytes())?;
                // The mirror of the semaphore regions, as Lichii mirrors
                // these releases (gpu_vm.rs, SemaphoreRegions; Lichii
                // video_core/engines/puller.cpp).
                if let Some(mirror) = mappings.semaphore_mirror(address) {
                    if mappings.diverts(mirror) {
                        let then = read_u32(mappings, memory, mirror)?;
                        mappings.set_shadow(mirror, payload, then);
                    } else {
                        write_gpu(mappings, memory, mirror, &payload.to_le_bytes())?;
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
                "GPU SEMAPHORED {operation:#x} at {address:#x}: only releases of 4 bytes and \
                 acquires"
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
                    read_gpu_into(mappings, memory, address, &mut bytes)?;
                    u64::from_le_bytes(bytes)
                } else {
                    u64::from(read_semaphore(mappings, memory, address)?)
                };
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
        match operation & 3 {
            0 if one_word && !reduction => {
                release(mappings, memory, address, &payload.to_le_bytes())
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
                 {address:#x}: only releases of one word without reduction and acquires"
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

    /// The inline-to-memory LAUNCH_DMA of AMPERE_B and AMPERE_COMPUTE_B:
    /// COMPLETION_TYPE 5:4 (2 RELEASE_SEMAPHORE), REDUCTION_ENABLE 1:1 and
    /// SEMAPHORE_STRUCT_SIZE 12:12 (0 four words, 1 one word), with the
    /// address from SET_I2M_SEMAPHORE_A (OFFSET_UPPER 7:0) and _B, and the
    /// payload of _C. The null GPU does not write the data.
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

    /// LAUNCH_DMA of AMPERE_DMA_COPY_B: SEMAPHORE_TYPE 4:3 (0 none, 1 one
    /// word, 2 four words, 3 conditional interrupt), SEMAPHORE_REDUCTION_
    /// ENABLE 19:19 and SEMAPHORE_PAYLOAD_SIZE 27:27 (0 one word, 1 two
    /// words), with the address from SET_SEMAPHORE_A (UPPER 16:0) and _B,
    /// and the payload of SET_SEMAPHORE_PAYLOAD and _PAYLOAD_UPPER. The null
    /// GPU does not copy.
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
        // A release of 16 bytes, with a timestamp.
        let (mappings, mut memory, entry) = setup(&[header(1, 6, SEMAPHORE_A, 4), 1, 0x1000, 3, 2]);
        assert!(
            Channel::default()
                .run(&entry, &mappings, &mut memory)
                .is_err()
        );
        let (mappings, mut memory, mut entry) = setup(&[header(4, 6, SEMAPHORE_A, 0)]);
        entry[4] = 2;
        let error = Channel::default()
            .run(&entry, &mappings, &mut memory)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: GPU access to 0x200000000, which is not mapped"
        );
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
}
