// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// The instruction encoding, the instruction semantics and the MME DMA
// methods are ported from Mesa (https://gitlab.freedesktop.org/mesa/mesa:
// src/nouveau/mme/mme_tu104.h, mme_tu104.c and mme_tu104_sim.c), under its
// license:
//
// Copyright © 2022 Collabora Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! The macro engine (MME) of AMPERE_B and AMPERE_COMPUTE_B: an interpreter
//! of Turing MME64 macros. NVN2 sets 3D and compute state and draws
//! through these macros (Lichii NX2_NOTES.md row 53).
//!
//! The driver uploads the macro code with the LOAD_MME_* methods and calls
//! macro `j` with CALL_MME_MACRO(j) and CALL_MME_DATA(j) (open-gpu-doc, MIT
//! licence: classes/3d/clc797.h and classes/compute/clc7c0.h). A macro
//! takes its parameters from a load FIFO, computes with two ALUs in each
//! instruction, reads engine methods (STATE) and its data RAM, and emits
//! methods to the engine.
//!
//! The decoder is Mesa's mme_tu104_decode. The interpreter is Mesa's
//! mme_tu104_sim_core, and the MME DMA methods are those of Mesa's
//! mme_tu104_state_sim. Where Mesa's simulator does not decide, Smac
//! follows what Lichii found with Switch 2 programs (facts only, no code):
//!
//! - The instruction RAM pointer and the start addresses count
//!   instructions, not words (video_core/macro.h, AddCode and ClearCode).
//! - A LOOP with a count of 0 skips its body (video_core/macro_turing.h).
//!   Mesa's simulator runs the body once.
//! - A taken branch with bit 14 of its immediate cancels the END of its
//!   instruction (macro_turing.h).
//! - Both ALUs of an instruction read their operands before either writes
//!   its destination (macro_turing.h). Mesa's builder never puts an ALU
//!   that reads the destination of the first ALU into the same instruction
//!   (mme_tu104_alus_have_dependency).
//! - MME_DMA_READ_FIFOED reads the words at once and appends them to the
//!   load FIFO (video_core/macro.cpp; NX2_NOTES.md row 58). Then the load
//!   barrier has nothing to wait for.
//! - The channels of a process share the macro code (row 53), and each
//!   channel has its own data RAM (row 84): `Mme` and `DataRam`.
//!
//! Cases with no public behaviour give an error that names them: the
//! assertions of Mesa's simulator, a read of a register that the macro did
//! not write, an output of an ALU that the predicate turned off, an emit
//! before the macro sets a method, a parameter FIFO underflow, and the
//! MME DMA writes. A macro that runs `INSTRUCTION_LIMIT` instructions
//! gives an error, so a bad macro cannot hang Smac.

use std::collections::VecDeque;

use crate::hv::Error;

/// LOAD_MME_INSTRUCTION_RAM_POINTER, LOAD_MME_INSTRUCTION_RAM,
/// LOAD_MME_START_ADDRESS_RAM_POINTER and LOAD_MME_START_ADDRESS_RAM of
/// AMPERE_B and AMPERE_COMPUTE_B, in words (clc797.h, clc7c0.h).
pub const LOAD_MME_INSTRUCTION_RAM_POINTER: u32 = 0x114 / 4;
pub const LOAD_MME_INSTRUCTION_RAM: u32 = 0x118 / 4;
pub const LOAD_MME_START_ADDRESS_RAM_POINTER: u32 = 0x11c / 4;
pub const LOAD_MME_START_ADDRESS_RAM: u32 = 0x120 / 4;

/// CALL_MME_MACRO(0) in words. CALL_MME_MACRO(j) is at byte 0x3800 + j * 8
/// and CALL_MME_DATA(j) at byte 0x3804 + j * 8 (clc797.h, clc7c0.h).
pub const CALL_MME_MACRO: u32 = 0x3800 / 4;

/// The MME DMA methods of AMPERE_B and AMPERE_COMPUTE_B, in words
/// (clc797.h, clc7c0.h).
const SET_MME_MEM_ADDRESS_A: u32 = 0x550 / 4;
const SET_MME_MEM_ADDRESS_B: u32 = 0x554 / 4;
const SET_MME_DATA_RAM_ADDRESS: u32 = 0x558 / 4;
const MME_DMA_READ: u32 = 0x55c / 4;
const MME_DMA_READ_FIFOED: u32 = 0x560 / 4;
const MME_DMA_WRITE: u32 = 0x564 / 4;
const MME_DMA_REDUCTION: u32 = 0x568 / 4;
const MME_DMA_SYNC: u32 = 0x570 / 4;

/// The words of an instruction (Mesa mme_tu104_encode).
const INSTRUCTION_WORDS: usize = 3;
/// The words of the instruction RAM. The hardware size is not public;
/// Lichii keeps 0x8000 words (video_core/macro.h, native_code).
pub const INSTRUCTION_RAM_WORDS: usize = 0x8000;
/// The entries of the start address RAM. The hardware size is not public;
/// Lichii keeps 0x80 (video_core/engines/maxwell_3d.h, macro_positions).
pub const START_ADDRESSES: usize = 0x80;
/// The words of the data RAM (Mesa mme_tu104.h, MME_TU104_DRAM_COUNT).
pub const DATA_RAM_WORDS: usize = 0xc00;
/// The largest MME_DMA_READ_FIFOED, in words: 16 KiB, the largest
/// FIFO_SIZE of SET_MME_DATA_FIFO_CONFIG (clc797.h).
const FIFO_WORDS: u32 = 0x1000;
/// The instructions that a macro call may run. Lichii uses the same bound
/// (macro_turing.h, step_limit).
pub const INSTRUCTION_LIMIT: u32 = 1_000_000;

/// The general registers R0 to R23 and the other sources of an ALU (Mesa
/// mme_tu104_reg).
mod register {
    pub(super) const GENERAL: u32 = 24;
    pub(super) const ZERO: u32 = 24;
    /// The immediate of the ALU, signed.
    pub(super) const IMMEDIATE: u32 = 25;
    /// The immediate of the other ALU, signed.
    pub(super) const IMMEDIATE_PAIR: u32 = 26;
    /// The first immediate in bits 31:16 and the second in bits 15:0.
    pub(super) const IMMEDIATE_32: u32 = 27;
    pub(super) const LOAD0: u32 = 28;
    pub(super) const LOAD1: u32 = 29;
}

/// The ALU operations (Mesa mme_tu104_alu_op).
mod operation {
    pub(super) const ADD: u32 = 0;
    pub(super) const ADDC: u32 = 1;
    pub(super) const SUB: u32 = 2;
    pub(super) const SUBB: u32 = 3;
    pub(super) const MUL: u32 = 4;
    pub(super) const MULH: u32 = 5;
    pub(super) const MULU: u32 = 6;
    pub(super) const EXTENDED: u32 = 7;
    pub(super) const CLZ: u32 = 8;
    pub(super) const SLL: u32 = 9;
    pub(super) const SRL: u32 = 10;
    pub(super) const SRA: u32 = 11;
    pub(super) const AND: u32 = 12;
    pub(super) const NAND: u32 = 13;
    pub(super) const OR: u32 = 14;
    pub(super) const XOR: u32 = 15;
    pub(super) const MERGE: u32 = 16;
    pub(super) const SLT: u32 = 17;
    pub(super) const SLTU: u32 = 18;
    pub(super) const SLE: u32 = 19;
    pub(super) const SLEU: u32 = 20;
    pub(super) const SEQ: u32 = 21;
    pub(super) const STATE: u32 = 22;
    pub(super) const LOOP: u32 = 23;
    pub(super) const JAL: u32 = 24;
    pub(super) const BLT: u32 = 25;
    pub(super) const BLTU: u32 = 26;
    pub(super) const BLE: u32 = 27;
    pub(super) const BLEU: u32 = 28;
    pub(super) const BEQ: u32 = 29;
    pub(super) const DREAD: u32 = 30;
    pub(super) const DWRITE: u32 = 31;

    /// The names of the operations (Mesa alu_op_to_str).
    pub(super) const NAMES: [&str; 32] = [
        "ADD", "ADDC", "SUB", "SUBB", "MUL", "MULH", "MULU", "EXTENDED", "CLZ", "SLL", "SRL",
        "SRA", "AND", "NAND", "OR", "XOR", "MERGE", "SLT", "SLTU", "SLE", "SLEU", "SEQ", "STATE",
        "LOOP", "JAL", "BLT", "BLTU", "BLE", "BLEU", "BEQ", "DREAD", "DWRITE",
    ];
}

/// The sources of the method and emit outputs (Mesa mme_tu104_out_op).
/// Value 7 is RESERVED, and the method output has 3 bits only.
mod output {
    pub(super) const NONE: u32 = 0;
    pub(super) const ALU0: u32 = 1;
    pub(super) const ALU1: u32 = 2;
    pub(super) const LOAD0: u32 = 3;
    pub(super) const LOAD1: u32 = 4;
    pub(super) const IMMEDIATE0: u32 = 5;
    pub(super) const IMMEDIATE1: u32 = 6;
    /// Bits 15:12 of an immediate.
    pub(super) const IMMEDIATE_HIGH0: u32 = 8;
    pub(super) const IMMEDIATE_HIGH1: u32 = 9;
    pub(super) const IMMEDIATE_32: u32 = 10;
}

/// The predicate modes (Mesa mme_tu104_pred), for ALU0, ALU1, output 0 and
/// output 1: U runs always, T if the predicate register is not 0, F if it
/// is 0.
const PREDICATE_MODES: [&[u8; 4]; 16] = [
    b"UUUU", b"TTTT", b"FFFF", b"TTUU", b"FFUU", b"TFUU", b"TUUU", b"FUUU", b"UUTT", b"UUTF",
    b"UUTU", b"UUFT", b"UUFF", b"UUFU", b"UUUT", b"UUUF",
];

/// What a macro reaches outside the MME: the engine that runs it, and GPU
/// memory. Methods are in words.
pub trait MacroHost {
    /// Runs the engine method `method` with `value`, which a macro emits.
    /// The engine keeps the value for STATE. The MME already did the MME
    /// DMA work of the method (see `DataRam::method`).
    fn emit(&mut self, method: u32, value: u32) -> Result<(), Error>;
    /// The value that the engine holds for the method `method`, for STATE
    /// and for the addresses of the MME DMA methods.
    fn state(&mut self, method: u32) -> Result<u32, Error>;
    /// Reads `words` from the GPU virtual address `address`, for the MME
    /// DMA reads.
    fn read(&mut self, address: u64, words: &mut [u32]) -> Result<(), Error>;
}

/// The macro code of the MME: the instruction RAM, the start address RAM
/// and their upload pointers. The channels of a process share it (Lichii
/// NX2_NOTES.md row 53).
#[derive(Debug)]
pub struct Mme {
    instructions: Box<[u32]>,
    /// The first instruction of each macro, if the driver set it.
    starts: Box<[Option<u32>]>,
    /// The word that the next LOAD_MME_INSTRUCTION_RAM writes.
    instruction_word: u64,
    /// The entry that the next LOAD_MME_START_ADDRESS_RAM writes.
    start_entry: u32,
}

impl Default for Mme {
    fn default() -> Self {
        Mme {
            instructions: vec![0; INSTRUCTION_RAM_WORDS].into_boxed_slice(),
            starts: vec![None; START_ADDRESSES].into_boxed_slice(),
            instruction_word: 0,
            start_entry: 0,
        }
    }
}

/// The macro that the engine method `method` (in words) calls, and true if
/// the method is CALL_MME_DATA. None below CALL_MME_MACRO(0).
pub fn macro_call(method: u32) -> Option<(u32, bool)> {
    let offset = method.checked_sub(CALL_MME_MACRO)?;
    Some((offset / 2, offset % 2 == 1))
}

impl Mme {
    /// Runs the upload method `method` (in words) with `value`, and gives
    /// false if `method` is not an upload method. The pointers count
    /// instructions and start address entries, and each write moves its
    /// pointer on by one word or entry. A write outside the RAM is an
    /// error.
    pub fn upload(&mut self, method: u32, value: u32) -> Result<bool, Error> {
        match method {
            LOAD_MME_INSTRUCTION_RAM_POINTER => {
                self.instruction_word = u64::from(value) * INSTRUCTION_WORDS as u64;
            }
            LOAD_MME_INSTRUCTION_RAM => {
                let word = self.instruction_word;
                let slot = usize::try_from(word)
                    .ok()
                    .and_then(|word| self.instructions.get_mut(word))
                    .ok_or_else(|| {
                        Error::Unsupported(format!(
                            "LOAD_MME_INSTRUCTION_RAM at word {word:#x}: the MME instruction RAM \
                             of Smac has {INSTRUCTION_RAM_WORDS:#x} words"
                        ))
                    })?;
                *slot = value;
                self.instruction_word += 1;
            }
            LOAD_MME_START_ADDRESS_RAM_POINTER => self.start_entry = value,
            LOAD_MME_START_ADDRESS_RAM => {
                let entry = self.start_entry;
                let slot = self.starts.get_mut(entry as usize).ok_or_else(|| {
                    Error::Unsupported(format!(
                        "LOAD_MME_START_ADDRESS_RAM at entry {entry:#x}: the MME start address \
                         RAM of Smac has {START_ADDRESSES:#x} entries"
                    ))
                })?;
                *slot = Some(value);
                self.start_entry += 1;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Runs macro `index` with `parameters`: the value of CALL_MME_MACRO
    /// and the values of CALL_MME_DATA, in order. The macro emits methods
    /// to `host`, reads engine methods and GPU memory through `host`, and
    /// uses the data RAM `ram` of the channel. Parameters that the macro
    /// does not read are dropped, as Lichii drops them.
    pub fn run(
        &self,
        index: u32,
        parameters: &[u32],
        ram: &mut DataRam,
        host: &mut dyn MacroHost,
    ) -> Result<(), Error> {
        let start = match self.starts.get(index as usize) {
            Some(Some(start)) => *start,
            Some(None) => {
                return Err(Error::Unsupported(format!(
                    "MME macro {index} has no start address"
                )));
            }
            None => {
                return Err(Error::Unsupported(format!(
                    "MME macro {index}: the MME start address RAM of Smac has \
                     {START_ADDRESSES:#x} entries"
                )));
            }
        };
        let mut machine = Machine {
            fifo: parameters.iter().copied().collect(),
            parameters: parameters.len(),
            registers: [0; register::GENERAL as usize],
            written: 0,
            carry: 0,
            method: None,
            increment: 0,
            loop_count: 0,
            loop_start: 0,
            loop_end: 0,
            ram,
            host,
        };
        let mut pc = start;
        let mut end_next = false;
        for _ in 0..INSTRUCTION_LIMIT {
            let instruction = self.fetch(pc).ok_or_else(|| {
                within(
                    index,
                    pc,
                    Error::Unsupported("the instruction is outside the instruction RAM".into()),
                )
            })?;
            let flow = machine
                .step(pc, &instruction)
                .map_err(|error| within(index, pc, error))?;
            // END ends the macro after the next instruction, and an exit
            // branch ends it at once (mme_tu104_sim_core).
            if end_next || flow.stop {
                return Ok(());
            }
            end_next = instruction.end_next && !flow.cancels_end;
            let mut next = flow.next;
            if machine.loop_count > 0 && pc == machine.loop_end {
                machine.loop_count -= 1;
                next = machine.loop_start + 1;
            }
            pc = next;
        }
        Err(Error::Unsupported(format!(
            "MME macro {index} ran {INSTRUCTION_LIMIT} instructions without an end"
        )))
    }

    /// The instruction `pc`, if it is in the instruction RAM.
    fn fetch(&self, pc: u32) -> Option<Instruction> {
        let first = (pc as usize).checked_mul(INSTRUCTION_WORDS)?;
        let words = self.instructions.get(first..first + INSTRUCTION_WORDS)?;
        Some(Instruction::decode([words[0], words[1], words[2]]))
    }
}

/// Adds the macro and the instruction to an error.
fn within(index: u32, pc: u32, error: Error) -> Error {
    match error {
        Error::Unsupported(what) => {
            Error::Unsupported(format!("MME macro {index} at instruction {pc:#x}: {what}"))
        }
        other => other,
    }
}

/// The data RAM of the MME for one channel (Lichii NX2_NOTES.md row 84),
/// which DREAD, DWRITE, MME_DMA_READ and MME_DMA_SYNC use.
#[derive(Debug)]
pub struct DataRam(Box<[u32]>);

impl Default for DataRam {
    fn default() -> Self {
        DataRam(vec![0; DATA_RAM_WORDS].into_boxed_slice())
    }
}

impl DataRam {
    /// Does the MME DMA work of the engine method `method` (in words) with
    /// `value` that a pushbuffer writes, after the engine kept its value.
    /// `Mme::run` does it for the methods that macros emit.
    /// MME_DMA_READ_FIFOED outside a macro is an error: no load FIFO takes
    /// the words.
    pub fn method(
        &mut self,
        method: u32,
        value: u32,
        host: &mut dyn MacroHost,
    ) -> Result<(), Error> {
        dma(self, method, value, None, host)
    }
}

/// The MME DMA work of the method `method` with `value` (Mesa
/// mme_tu104_state_sim_mthd): MME_DMA_READ copies `value` words from GPU
/// memory to the data RAM, MME_DMA_READ_FIFOED appends them to `fifo`, and
/// MME_DMA_SYNC writes `value` to the data RAM, as all reads are done. The
/// memory address is in SET_MME_MEM_ADDRESS_A and _B, and the data RAM
/// word in SET_MME_DATA_RAM_ADDRESS. The MME DMA writes are errors.
fn dma(
    ram: &mut DataRam,
    method: u32,
    value: u32,
    fifo: Option<&mut VecDeque<u32>>,
    host: &mut dyn MacroHost,
) -> Result<(), Error> {
    match method {
        MME_DMA_READ => {
            let start = host.state(SET_MME_DATA_RAM_ADDRESS)? as usize;
            let words = start
                .checked_add(value as usize)
                .and_then(|end| ram.0.get_mut(start..end))
                .ok_or_else(|| {
                    Error::Unsupported(format!(
                        "MME_DMA_READ of {value:#x} words to the data RAM word {start:#x}: the \
                         data RAM has {DATA_RAM_WORDS:#x} words"
                    ))
                })?;
            let address = memory_address(host)?;
            host.read(address, words)
        }
        MME_DMA_READ_FIFOED => {
            let Some(fifo) = fifo else {
                return Err(Error::Unsupported(
                    "MME_DMA_READ_FIFOED outside a macro".into(),
                ));
            };
            if value > FIFO_WORDS {
                return Err(Error::Unsupported(format!(
                    "MME_DMA_READ_FIFOED of {value:#x} words: the load FIFO has at most \
                     {FIFO_WORDS:#x}"
                )));
            }
            let mut words = vec![0; value as usize];
            let address = memory_address(host)?;
            host.read(address, &mut words)?;
            fifo.extend(words);
            Ok(())
        }
        MME_DMA_SYNC => {
            let word = host.state(SET_MME_DATA_RAM_ADDRESS)?;
            let slot = ram.0.get_mut(word as usize).ok_or_else(|| {
                Error::Unsupported(format!(
                    "MME_DMA_SYNC to the data RAM word {word:#x}: the data RAM has \
                     {DATA_RAM_WORDS:#x} words"
                ))
            })?;
            *slot = value;
            Ok(())
        }
        MME_DMA_WRITE | MME_DMA_REDUCTION => Err(Error::Unsupported(format!(
            "MME DMA write method {:#x} with {value:#x}",
            method * 4
        ))),
        _ => Ok(()),
    }
}

/// The GPU address of the MME DMA: SET_MME_MEM_ADDRESS_A UPPER 16:0 and
/// SET_MME_MEM_ADDRESS_B LOWER 31:0 (clc797.h).
fn memory_address(host: &mut dyn MacroHost) -> Result<u64, Error> {
    let upper = host.state(SET_MME_MEM_ADDRESS_A)? & 0x1_ffff;
    let lower = host.state(SET_MME_MEM_ADDRESS_B)?;
    Ok(u64::from(upper) << 32 | u64::from(lower))
}

/// One ALU of an instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Alu {
    operation: u32,
    destination: u32,
    sources: [u32; 2],
}

/// The method and emit outputs of an instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Output {
    method: u32,
    emit: u32,
}

/// A decoded instruction (Mesa struct mme_tu104_inst).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Instruction {
    /// The macro ends after the next instruction.
    end_next: bool,
    predicate_mode: u32,
    predicate: u32,
    /// Two 16-bit immediates, one for each ALU.
    immediates: [u32; 2],
    alus: [Alu; 2],
    outputs: [Output; 2],
}

impl Instruction {
    /// Decodes the words of an instruction (Mesa mme_tu104_decode). The
    /// words are in reverse order: the first one holds bits 95:64.
    fn decode(words: [u32; 3]) -> Self {
        let bits = u128::from(words[0]) << 64 | u128::from(words[1]) << 32 | u128::from(words[2]);
        let field = |low: u32, high: u32| (bits >> low) as u32 & ((1 << (high - low + 1)) - 1);
        Instruction {
            end_next: field(0, 0) == 1,
            predicate_mode: field(1, 4),
            predicate: field(5, 9),
            immediates: [field(30, 45), field(66, 81)],
            alus: [
                Alu {
                    operation: field(10, 14),
                    destination: field(15, 19),
                    sources: [field(20, 24), field(25, 29)],
                },
                Alu {
                    operation: field(46, 50),
                    destination: field(51, 55),
                    sources: [field(56, 60), field(61, 65)],
                },
            ],
            outputs: [
                Output {
                    method: field(82, 84),
                    emit: field(85, 88),
                },
                Output {
                    method: field(89, 91),
                    emit: field(92, 95),
                },
            ],
        }
    }

    /// True if the instruction reads the load `register` or the load
    /// output `selector` anywhere (Mesa inst_loads_reg, inst_loads_out).
    fn loads(&self, register: u32, selector: u32) -> bool {
        self.predicate == register
            || self.alus.iter().any(|alu| alu.sources.contains(&register))
            || self
                .outputs
                .iter()
                .any(|output| output.method == selector || output.emit == selector)
    }
}

/// Where a macro goes after an instruction.
struct Flow {
    next: u32,
    /// An exit branch ends the macro.
    stop: bool,
    /// A taken branch with bit 14 cancels the END of its instruction.
    cancels_end: bool,
}

/// The state of a macro call (Mesa struct mme_tu104_sim).
struct Machine<'a> {
    /// The load FIFO: the parameters, then the words of
    /// MME_DMA_READ_FIFOED.
    fifo: VecDeque<u32>,
    /// The number of parameters, for the underflow error.
    parameters: usize,
    registers: [u32; register::GENERAL as usize],
    /// A bit for each register that the macro wrote.
    written: u32,
    carry: u32,
    /// The method of the next emit, in words, once the macro sets one.
    method: Option<u32>,
    increment: u32,
    loop_count: u32,
    loop_start: u32,
    loop_end: u32,
    ram: &'a mut DataRam,
    host: &'a mut dyn MacroHost,
}

/// An error for a case that Smac does not run.
fn unsupported(what: impl Into<String>) -> Error {
    Error::Unsupported(what.into())
}

/// True if the comparison `operation` holds for `x` and `y` (Mesa
/// eval_cond).
fn condition(operation: u32, x: u32, y: u32) -> bool {
    match operation {
        operation::SLT | operation::BLT => (x as i32) < (y as i32),
        operation::SLTU | operation::BLTU => x < y,
        operation::SLE | operation::BLE => (x as i32) <= (y as i32),
        operation::SLEU | operation::BLEU => x <= y,
        _ => x == y,
    }
}

impl Machine<'_> {
    /// Runs the instruction `pc` (Mesa mme_tu104_sim_core): its FIFO
    /// loads, its predicate, its ALUs and its outputs, in that order.
    fn step(&mut self, pc: u32, instruction: &Instruction) -> Result<Flow, Error> {
        // The loads come before the predicate, so a load runs although the
        // predicate turns off what reads it (Mesa load_params).
        let load0 = instruction.loads(register::LOAD0, output::LOAD0);
        let load1 = instruction.loads(register::LOAD1, output::LOAD1);
        if load1 && !load0 {
            return Err(unsupported("LOAD1 without LOAD0"));
        }
        let mut loads = [0; 2];
        for (load, used) in loads.iter_mut().zip([load0, load1]) {
            if used {
                *load = self.fifo.pop_front().ok_or_else(|| {
                    unsupported(format!(
                        "the load FIFO is empty: the macro got {} parameters and read them all",
                        self.parameters
                    ))
                })?;
            }
        }
        let enabled = self.enabled(instruction, &loads)?;
        if instruction.alus[0].operation == operation::STATE
            && instruction.alus[1].operation == operation::STATE
        {
            // Mesa's simulator asserts that the hardware does not run
            // this.
            return Err(unsupported("two STATE operations in one instruction"));
        }
        let mut operands = [[0; 2]; 2];
        for lane in 0..2 {
            if enabled & 1 << lane != 0 {
                for (operand, source) in operands[lane]
                    .iter_mut()
                    .zip(instruction.alus[lane].sources)
                {
                    *operand = self.source(instruction, lane, source, &loads)?;
                }
            }
        }
        let mut flow = Flow {
            next: pc + 1,
            stop: false,
            cancels_end: false,
        };
        let mut results = [None; 2];
        for lane in 0..2 {
            if enabled & 1 << lane != 0 {
                let [x, y] = operands[lane];
                let result = self.alu(pc, instruction, lane, x, y, &mut flow)?;
                self.write(instruction.alus[lane].destination, result)?;
                results[lane] = Some(result);
            }
        }
        for lane in 0..2 {
            if enabled & 4 << lane != 0 {
                self.output(instruction, lane, results, &loads)?;
            }
        }
        Ok(flow)
    }

    /// The parts of the instruction that its predicate turns on: bit 0 for
    /// ALU0, 1 for ALU1, 2 for output 0 and 3 for output 1. As in Mesa
    /// (mme_tu104_sim.c, load_pred), a part runs unless its letter is the
    /// truth of the predicate register: 'U' always runs, 'T' runs when the
    /// register is 0 and 'F' when it is not.
    fn enabled(&self, instruction: &Instruction, loads: &[u32; 2]) -> Result<u32, Error> {
        let mode = PREDICATE_MODES[instruction.predicate_mode as usize];
        if mode == b"UUUU" {
            return Ok(0xf);
        }
        if matches!(
            instruction.predicate,
            register::IMMEDIATE | register::IMMEDIATE_PAIR
        ) {
            return Err(unsupported(format!(
                "the predicate register {}, an immediate of no ALU",
                instruction.predicate
            )));
        }
        let value = self.source(instruction, 0, instruction.predicate, loads)?;
        let truth = if value != 0 { b'T' } else { b'F' };
        Ok(mode
            .iter()
            .enumerate()
            .filter(|(_, part)| **part != truth)
            .fold(0, |mask, (bit, _)| mask | 1 << bit))
    }

    /// The value of the source `register` of the ALU `lane` (Mesa
    /// load_reg).
    fn source(
        &self,
        instruction: &Instruction,
        lane: usize,
        register: u32,
        loads: &[u32; 2],
    ) -> Result<u32, Error> {
        let signed = |immediate: u32| immediate as u16 as i16 as u32;
        Ok(match register {
            0..register::GENERAL => {
                if self.written & 1 << register == 0 {
                    return Err(unsupported(format!(
                        "reads R{register} before the macro writes it"
                    )));
                }
                self.registers[register as usize]
            }
            register::ZERO => 0,
            register::IMMEDIATE => signed(instruction.immediates[lane]),
            register::IMMEDIATE_PAIR => signed(instruction.immediates[1 - lane]),
            register::IMMEDIATE_32 => instruction.immediates[0] << 16 | instruction.immediates[1],
            register::LOAD0 => loads[0],
            register::LOAD1 => loads[1],
            _ => return Err(unsupported(format!("the source register {register}"))),
        })
    }

    /// Writes `value` to the destination `register` (Mesa store_reg).
    fn write(&mut self, register: u32, value: u32) -> Result<(), Error> {
        match register {
            0..register::GENERAL => {
                self.registers[register as usize] = value;
                self.written |= 1 << register;
            }
            register::ZERO => {}
            _ => return Err(unsupported(format!("the destination register {register}"))),
        }
        Ok(())
    }

    /// Runs the ALU `lane` with the operands `x` and `y`, and gives its
    /// result (Mesa eval_alu). Control flow goes to `flow`.
    fn alu(
        &mut self,
        pc: u32,
        instruction: &Instruction,
        lane: usize,
        x: u32,
        y: u32,
        flow: &mut Flow,
    ) -> Result<u32, Error> {
        let alu = instruction.alus[lane];
        let immediate = instruction.immediates[lane];
        let name = operation::NAMES[alu.operation as usize];
        // These operations have no result (0), and Mesa's simulator
        // asserts that they have no destination register.
        let no_result = matches!(
            alu.operation,
            operation::LOOP | operation::JAL | operation::BLT..=operation::BEQ | operation::DWRITE
        );
        if no_result && alu.destination != register::ZERO {
            return Err(unsupported(format!(
                "{name} with the destination register {}",
                alu.destination
            )));
        }
        Ok(match alu.operation {
            operation::ADD => {
                let result = x.wrapping_add(y);
                self.carry = u32::from(result < x);
                result
            }
            operation::ADDC => x.wrapping_add(y).wrapping_add(self.carry),
            operation::SUB => {
                let result = x.wrapping_sub(y);
                self.carry = u32::from(result > x);
                result
            }
            operation::SUBB => x.wrapping_sub(y).wrapping_sub(self.carry),
            operation::MUL => {
                let product = i64::from(x as i32) * i64::from(y as i32);
                self.carry = (product >> 32) as u32;
                product as u32
            }
            operation::MULH => self.carry,
            operation::MULU => {
                let product = u64::from(x) * u64::from(y);
                self.carry = (product >> 32) as u32;
                product as u32
            }
            operation::EXTENDED => {
                // The only known extended operation is the load barrier
                // (Mesa eval_extended, mme_tu104_load_barrier). The DMA
                // reads of Smac are done when it runs.
                if (x, y) != (0x1000, 1) {
                    return Err(unsupported(format!(
                        "EXTENDED with {x:#x} and {y:#x}, which is not the load barrier"
                    )));
                }
                0
            }
            // Mesa's simulator leaves 0 undefined; Lichii gives 32.
            operation::CLZ => x.leading_zeros(),
            operation::SLL => x << (y & 31),
            operation::SRL => x >> (y & 31),
            operation::SRA => ((x as i32) >> (y & 31)) as u32,
            operation::AND => x & y,
            operation::NAND => !(x & y),
            operation::OR => x | y,
            operation::XOR => x ^ y,
            operation::MERGE => {
                // The immediate has the destination position in 15:10,
                // the bit count in 9:5 and the source position in 4:0.
                let destination = immediate >> 10 & 0x3f;
                let bits = immediate >> 5 & 0x1f;
                let source = immediate & 0x1f;
                if destination >= 32 {
                    return Err(unsupported(format!(
                        "MERGE to the bit position {destination}"
                    )));
                }
                let mask = (1 << bits) - 1;
                x & !(mask << destination) | (y >> source & mask) << destination
            }
            operation::SLT..=operation::SEQ => {
                if condition(alu.operation, x, y) {
                    !0
                } else {
                    0
                }
            }
            // Mesa takes the byte address of the method in 16 bits.
            operation::STATE => self.host.state(x.wrapping_add(y) & 0x3fff)?,
            operation::LOOP => {
                if alu.sources[1] != register::ZERO {
                    return Err(unsupported("LOOP with a second source"));
                }
                if self.loop_count != 0 {
                    return Err(unsupported("LOOP inside a LOOP"));
                }
                // The loop ends with the instruction pc + immediate - 1,
                // after the LOOP.
                if immediate < 2 {
                    return Err(unsupported(format!("LOOP of {immediate} instructions")));
                }
                if x == 0 {
                    flow.next = pc + immediate;
                } else {
                    self.loop_count = x - 1;
                    self.loop_start = pc;
                    self.loop_end = pc + immediate - 1;
                }
                0
            }
            operation::JAL => {
                // The NVIDIA driver always sets bit 15, whose meaning is
                // not known (Mesa).
                if immediate & 0x8000 == 0 {
                    return Err(unsupported(format!(
                        "JAL with the immediate {immediate:#x}, without bit 15"
                    )));
                }
                flow.next = pc + (immediate & 0x7fff);
                0
            }
            operation::BLT..=operation::BEQ => {
                // The branch is taken when the comparison equals bit 15. Its
                // offset is in bits 12:0, signed, and -0x1000 ends the
                // macro.
                if condition(alu.operation, x, y) == (immediate & 0x8000 != 0) {
                    let offset = ((immediate << 19) as i32) >> 19;
                    if offset == -0x1000 {
                        flow.stop = true;
                    } else {
                        flow.next = pc.checked_add_signed(offset).ok_or_else(|| {
                            unsupported(format!("{name} to before instruction 0"))
                        })?;
                        flow.cancels_end = immediate & 0x4000 != 0;
                    }
                }
                0
            }
            operation::DREAD => {
                if alu.sources[1] != register::ZERO {
                    return Err(unsupported("DREAD with a second source"));
                }
                *self.ram.0.get(x as usize).ok_or_else(|| {
                    unsupported(format!(
                        "DREAD of the data RAM word {x:#x}: the data RAM has \
                         {DATA_RAM_WORDS:#x} words"
                    ))
                })?
            }
            operation::DWRITE => {
                let slot = self.ram.0.get_mut(x as usize).ok_or_else(|| {
                    unsupported(format!(
                        "DWRITE of the data RAM word {x:#x}: the data RAM has \
                         {DATA_RAM_WORDS:#x} words"
                    ))
                })?;
                *slot = y;
                0
            }
            other => return Err(unsupported(format!("the ALU operation {other}"))),
        })
    }

    /// Runs the output `lane`: it sets the method, then emits (Mesa
    /// eval_out).
    fn output(
        &mut self,
        instruction: &Instruction,
        lane: usize,
        results: [Option<u32>; 2],
        loads: &[u32; 2],
    ) -> Result<(), Error> {
        let output = instruction.outputs[lane];
        if output.method != output::NONE {
            let value = Self::output_value(instruction, output.method, results, loads)?;
            // The method in words in 11:0 and its increment in 15:12.
            self.method = Some(value & 0xfff);
            self.increment = value >> 12 & 0xf;
        }
        if output.emit != output::NONE {
            let value = Self::output_value(instruction, output.emit, results, loads)?;
            let method = self
                .method
                .ok_or_else(|| unsupported("an emit before the macro sets a method"))?;
            self.emit(method, value)?;
            // Mesa keeps the byte address of the method in 16 bits.
            self.method = Some((method + self.increment) & 0x3fff);
        }
        Ok(())
    }

    /// The value of the output source `selector` (Mesa load_out).
    fn output_value(
        instruction: &Instruction,
        selector: u32,
        results: [Option<u32>; 2],
        loads: &[u32; 2],
    ) -> Result<u32, Error> {
        let immediates = instruction.immediates;
        Ok(match selector {
            output::ALU0 | output::ALU1 => {
                let lane = (selector - output::ALU0) as usize;
                results[lane].ok_or_else(|| {
                    unsupported(format!(
                        "an output of ALU{lane}, which the predicate turned off"
                    ))
                })?
            }
            output::LOAD0 => loads[0],
            output::LOAD1 => loads[1],
            output::IMMEDIATE0 => immediates[0],
            output::IMMEDIATE1 => immediates[1],
            output::IMMEDIATE_HIGH0 => immediates[0] >> 12,
            output::IMMEDIATE_HIGH1 => immediates[1] >> 12,
            output::IMMEDIATE_32 => immediates[0] << 16 | immediates[1],
            _ => return Err(unsupported(format!("the output source {selector}"))),
        })
    }

    /// Emits `value` to the engine method `method`, then does its MME DMA
    /// work. A macro that calls a macro or uploads macro code is an error.
    fn emit(&mut self, method: u32, value: u32) -> Result<(), Error> {
        if method >= CALL_MME_MACRO {
            return Err(unsupported(format!(
                "an emit to the macro call method {:#x}",
                method * 4
            )));
        }
        if (LOAD_MME_INSTRUCTION_RAM_POINTER..=LOAD_MME_START_ADDRESS_RAM).contains(&method) {
            return Err(unsupported(format!(
                "an emit to the macro upload method {:#x}",
                method * 4
            )));
        }
        self.host.emit(method, value)?;
        dma(
            &mut *self.ram,
            method,
            value,
            Some(&mut self.fifo),
            &mut *self.host,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;
    use operation::*;
    use register::{IMMEDIATE, IMMEDIATE_32, IMMEDIATE_PAIR, LOAD0, LOAD1, ZERO};

    const R0: u32 = 0;
    const R1: u32 = 1;
    const R2: u32 = 2;
    const R3: u32 = 3;

    /// The engine and GPU memory of the tests: it records the emitted
    /// methods and keeps their values for STATE.
    #[derive(Default)]
    struct Host {
        emitted: Vec<(u32, u32)>,
        state: HashMap<u32, u32>,
        /// Words of GPU memory by address.
        memory: HashMap<u64, u32>,
    }

    impl MacroHost for Host {
        fn emit(&mut self, method: u32, value: u32) -> Result<(), Error> {
            self.emitted.push((method, value));
            self.state.insert(method, value);
            Ok(())
        }

        fn state(&mut self, method: u32) -> Result<u32, Error> {
            Ok(self.state.get(&method).copied().unwrap_or(0))
        }

        fn read(&mut self, address: u64, words: &mut [u32]) -> Result<(), Error> {
            for (index, word) in words.iter_mut().enumerate() {
                let at = address + 4 * index as u64;
                *word = *self
                    .memory
                    .get(&at)
                    .ok_or_else(|| Error::Unsupported(format!("no test memory at {at:#x}")))?;
            }
            Ok(())
        }
    }

    /// An instruction that does nothing: both ALUs add zero to zero into
    /// zero (Mesa MME_TU104_ALU_DEFAULTS).
    fn nop() -> Instruction {
        let alu = Alu {
            operation: ADD,
            destination: ZERO,
            sources: [ZERO, ZERO],
        };
        Instruction {
            alus: [alu; 2],
            ..Instruction::default()
        }
    }

    impl Instruction {
        fn alu0(mut self, operation: u32, destination: u32, x: u32, y: u32) -> Self {
            self.alus[0] = Alu {
                operation,
                destination,
                sources: [x, y],
            };
            self
        }

        fn alu1(mut self, operation: u32, destination: u32, x: u32, y: u32) -> Self {
            self.alus[1] = Alu {
                operation,
                destination,
                sources: [x, y],
            };
            self
        }

        fn immediates(mut self, first: u32, second: u32) -> Self {
            self.immediates = [first, second];
            self
        }

        fn out0(mut self, method: u32, emit: u32) -> Self {
            self.outputs[0] = Output { method, emit };
            self
        }

        fn out1(mut self, method: u32, emit: u32) -> Self {
            self.outputs[1] = Output { method, emit };
            self
        }

        fn predicate(mut self, mode: &[u8; 4], register: u32) -> Self {
            self.predicate_mode = PREDICATE_MODES.iter().position(|m| *m == mode).unwrap() as u32;
            self.predicate = register;
            self
        }

        fn ending(mut self) -> Self {
            self.end_next = true;
            self
        }
    }

    /// Encodes an instruction as Mesa's mme_tu104_encode.
    fn encode(instruction: &Instruction) -> [u32; 3] {
        let mut bits = 0_u128;
        let mut pack = |low: u32, high: u32, value: u32| {
            assert!(
                u64::from(value) < 1 << (high - low + 1),
                "{value:#x} in {high}:{low}"
            );
            bits |= u128::from(value) << low;
        };
        let [alu0, alu1] = instruction.alus;
        let [out0, out1] = instruction.outputs;
        pack(0, 0, u32::from(instruction.end_next));
        pack(1, 4, instruction.predicate_mode);
        pack(5, 9, instruction.predicate);
        pack(10, 14, alu0.operation);
        pack(15, 19, alu0.destination);
        pack(20, 24, alu0.sources[0]);
        pack(25, 29, alu0.sources[1]);
        pack(30, 45, instruction.immediates[0]);
        pack(46, 50, alu1.operation);
        pack(51, 55, alu1.destination);
        pack(56, 60, alu1.sources[0]);
        pack(61, 65, alu1.sources[1]);
        pack(66, 81, instruction.immediates[1]);
        pack(82, 84, out0.method);
        pack(85, 88, out0.emit);
        pack(89, 91, out1.method);
        pack(92, 95, out1.emit);
        [(bits >> 64) as u32, (bits >> 32) as u32, bits as u32]
    }

    /// Appends the two instructions that end a macro, as Mesa's
    /// mme_tu104_builder_finish.
    fn finish(mut code: Vec<Instruction>) -> Vec<Instruction> {
        code.push(nop().ending());
        code.push(nop());
        code
    }

    /// The code words of a macro that emits its first parameter to the
    /// method `method` (in words), for the tests of the engines that call
    /// macros.
    pub(crate) fn emit_parameter_macro(method: u32) -> Vec<u32> {
        let code = finish(vec![
            nop()
                .immediates(0, 1 << 12 | method)
                .out0(output::IMMEDIATE1, output::LOAD0),
        ]);
        code.iter().flat_map(encode).collect()
    }

    /// Uploads `code` at the instruction `at` as macro `index`, through the
    /// upload methods.
    fn upload(mme: &mut Mme, index: u32, at: u32, code: &[Instruction]) {
        assert!(
            mme.upload(LOAD_MME_START_ADDRESS_RAM_POINTER, index)
                .unwrap()
        );
        assert!(mme.upload(LOAD_MME_START_ADDRESS_RAM, at).unwrap());
        assert!(mme.upload(LOAD_MME_INSTRUCTION_RAM_POINTER, at).unwrap());
        for word in code.iter().flat_map(encode) {
            assert!(mme.upload(LOAD_MME_INSTRUCTION_RAM, word).unwrap());
        }
    }

    /// Runs `code` with `parameters`, and gives the emitted methods.
    fn run(code: &[Instruction], parameters: &[u32]) -> Result<Vec<(u32, u32)>, Error> {
        let mut host = Host::default();
        run_with(code, parameters, &mut host, &mut DataRam::default())?;
        Ok(host.emitted)
    }

    fn run_with(
        code: &[Instruction],
        parameters: &[u32],
        host: &mut Host,
        ram: &mut DataRam,
    ) -> Result<(), Error> {
        let mut mme = Mme::default();
        upload(&mut mme, 0, 0, code);
        mme.run(0, parameters, ram, host)
    }

    /// The message of an error that a macro gives.
    fn message(result: Result<impl std::fmt::Debug, Error>) -> String {
        match result.unwrap_err() {
            Error::Unsupported(what) => what,
            other => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn encoding_matches_mesa() {
        // The words are those that Mesa's mme_tu104_encode gives for the
        // same instructions.
        let first = nop()
            .alu0(ADD, R1, IMMEDIATE, ZERO)
            .immediates(0x1234, 0)
            .ending();
        assert_eq!(encode(&first), [0x0000_0003, 0x18c0_048d, 0x3190_8001]);
        let second = Instruction {
            end_next: false,
            predicate_mode: 9,
            predicate: 5,
            immediates: [0xabcd, 0x8ffe],
            alus: [
                Alu {
                    operation: MERGE,
                    destination: R3,
                    sources: [4, LOAD0],
                },
                Alu {
                    operation: BEQ,
                    destination: ZERO,
                    sources: [6, IMMEDIATE_PAIR],
                },
            ],
            outputs: [
                Output {
                    method: output::IMMEDIATE0,
                    emit: output::ALU1,
                },
                Output {
                    method: output::LOAD1,
                    emit: output::IMMEDIATE_32,
                },
            ],
        };
        assert_eq!(encode(&second), [0xa856_3ffb, 0x46c7_6af3, 0x7841_c0b2]);
        for instruction in [first, second] {
            assert_eq!(Instruction::decode(encode(&instruction)), instruction);
        }
        let ones = Instruction::decode([!0; 3]);
        assert!(ones.end_next);
        assert_eq!((ones.predicate_mode, ones.predicate), (15, 31));
        assert_eq!(ones.immediates, [0xffff; 2]);
        assert_eq!(ones.alus[1].sources, [31; 2]);
        assert_eq!(
            ones.outputs[1],
            Output {
                method: 7,
                emit: 15
            }
        );
    }

    #[test]
    fn emits_methods_with_their_increment() {
        let code = finish(vec![
            // Method 0x100 with the increment 1.
            nop()
                .immediates(0x1100, 0xaa)
                .out0(output::IMMEDIATE0, output::IMMEDIATE1)
                .out1(output::NONE, output::IMMEDIATE1),
            nop()
                .alu0(ADD, R0, IMMEDIATE_32, ZERO)
                .immediates(0x1234, 0x5678)
                .out0(output::NONE, output::ALU0),
            // Method 0x200 with the increment 0.
            nop()
                .immediates(0x0200, 0xf000)
                .out0(output::IMMEDIATE0, output::IMMEDIATE_HIGH1)
                .out1(output::NONE, output::IMMEDIATE1),
        ]);
        assert_eq!(
            run(&code, &[]).unwrap(),
            [
                (0x100, 0xaa),
                (0x101, 0xaa),
                (0x102, 0x1234_5678),
                (0x200, 0xf),
                (0x200, 0xf000),
            ]
        );
    }

    #[test]
    fn takes_parameters_from_the_load_fifo() {
        let code = finish(vec![
            // Two loads: LOAD0 to R0 (plus 5), LOAD1 to an emit.
            nop()
                .alu0(ADD, R0, LOAD0, IMMEDIATE)
                .immediates(5, 0x1300)
                .out0(output::IMMEDIATE1, output::LOAD1),
            nop()
                .alu0(ADD, ZERO, R0, ZERO)
                .out0(output::NONE, output::ALU0)
                .out1(output::NONE, output::LOAD0),
        ]);
        assert_eq!(
            run(&code, &[10, 20, 30]).unwrap(),
            [(0x300, 20), (0x301, 15), (0x302, 30)]
        );
        // Parameters that the macro does not read are dropped.
        assert_eq!(run(&code, &[10, 20, 30, 40]).unwrap().len(), 3);
        let error = message(run(&code, &[10, 20]));
        assert!(error.contains("load FIFO is empty"), "{error}");
        assert!(error.contains("at instruction 0x1"), "{error}");
    }

    /// The result of `operation` on `x` and `y` in ALU0.
    fn alu_result(operation: u32, x: u32, y: u32) -> u32 {
        let code = finish(vec![
            nop().alu0(ADD, R0, LOAD0, ZERO).alu1(ADD, R1, LOAD1, ZERO),
            nop()
                .alu0(operation, ZERO, R0, R1)
                .immediates(0x1400, 0)
                .out0(output::IMMEDIATE0, output::ALU0),
        ]);
        run(&code, &[x, y]).unwrap()[0].1
    }

    #[test]
    fn alu_operations() {
        assert_eq!(alu_result(ADD, 0xffff_fff0, 0x20), 0x10);
        assert_eq!(alu_result(SUB, 5, 7), 0xffff_fffe);
        assert_eq!(alu_result(MUL, -3_i32 as u32, 7), -21_i32 as u32);
        assert_eq!(alu_result(MULU, 0x1_0000, 0x1_0003), 0x3_0000);
        assert_eq!(alu_result(CLZ, 0x8000, 0), 16);
        assert_eq!(alu_result(CLZ, 0, 0), 32);
        assert_eq!(alu_result(SLL, 1, 33), 2);
        assert_eq!(alu_result(SRL, 0x8000_0000, 4), 0x0800_0000);
        assert_eq!(alu_result(SRA, 0x8000_0000, 4), 0xf800_0000);
        assert_eq!(alu_result(AND, 0b1100, 0b1010), 0b1000);
        assert_eq!(alu_result(NAND, 0b1100, 0b1010), !0b1000);
        assert_eq!(alu_result(OR, 0b1100, 0b1010), 0b1110);
        assert_eq!(alu_result(XOR, 0b1100, 0b1010), 0b0110);
        assert_eq!(alu_result(SLT, !0, 1), !0);
        assert_eq!(alu_result(SLTU, !0, 1), 0);
        assert_eq!(alu_result(SLE, 4, 4), !0);
        assert_eq!(alu_result(SLEU, 5, 4), 0);
        assert_eq!(alu_result(SEQ, 9, 9), !0);
    }

    /// The results of the ALU pair `low` and `high` on the 64-bit values
    /// `x` and `y`, as Mesa's mme_tu104_alu64_to pairs them.
    fn alu64_result(low: u32, high: u32, x: u64, y: u64) -> (u32, u32) {
        let code = finish(vec![
            nop().alu0(ADD, R0, LOAD0, ZERO).alu1(ADD, R1, LOAD1, ZERO),
            nop().alu0(ADD, R2, LOAD0, ZERO).alu1(ADD, R3, LOAD1, ZERO),
            nop()
                .alu0(low, ZERO, R0, R2)
                .alu1(high, ZERO, R1, R3)
                .immediates(0x1400, 0)
                .out0(output::IMMEDIATE0, output::ALU0)
                .out1(output::NONE, output::ALU1),
        ]);
        let parameters = [x as u32, (x >> 32) as u32, y as u32, (y >> 32) as u32];
        let emitted = run(&code, &parameters).unwrap();
        (emitted[0].1, emitted[1].1)
    }

    #[test]
    fn carry_operations() {
        assert_eq!(alu64_result(ADD, ADDC, 0x1_ffff_ffff, 1), (0, 2));
        assert_eq!(alu64_result(SUB, SUBB, 0x1_0000_0000, 1), (0xffff_ffff, 0));
        // MULH gives the high word of the product of ALU0.
        assert_eq!(
            alu64_result(MUL, MULH, -2_i32 as u32 as u64, 0x4000_0000),
            (0x8000_0000, 0xffff_ffff)
        );
        assert_eq!(alu64_result(MULU, MULH, 0xffff_ffff, 2), (0xffff_fffe, 1));
    }

    #[test]
    fn merge_inserts_and_extracts_bits() {
        // MERGE x, y with the destination position, the bit count and the
        // source position, as mme_tu104_merge_to.
        let control =
            |destination: u32, bits: u32, source: u32| destination << 10 | bits << 5 | source;
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .alu1(ADD, R1, LOAD1, ZERO)
                .immediates(0x0500, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop()
                .alu0(MERGE, ZERO, R0, R1)
                .immediates(control(16, 8, 4), 0)
                .out0(output::NONE, output::ALU0),
            // Mesa's set_field merges at the source position 0; an extract
            // merges into zero.
            nop()
                .alu0(MERGE, ZERO, ZERO, R1)
                .immediates(control(0, 8, 12), 0)
                .out0(output::NONE, output::ALU0),
        ]);
        assert_eq!(
            run(&code, &[0xffff_ffff, 0x1234_5ab0]).unwrap(),
            [(0x500, 0xffab_ffff), (0x500, 0x45)]
        );
        let code = finish(vec![
            nop().alu0(ADD, R0, LOAD0, ZERO),
            nop()
                .alu0(MERGE, ZERO, R0, R0)
                .immediates(control(32, 1, 0), 0),
        ]);
        let error = message(run(&code, &[1]));
        assert!(error.contains("MERGE to the bit position 32"), "{error}");
    }

    #[test]
    fn operands_are_read_before_the_writes() {
        // One instruction swaps R0 and R1.
        let code = finish(vec![
            nop().alu0(ADD, R0, LOAD0, ZERO).alu1(ADD, R1, LOAD1, ZERO),
            nop().alu0(ADD, R0, R1, ZERO).alu1(ADD, R1, R0, ZERO),
            nop()
                .alu0(ADD, ZERO, R0, ZERO)
                .alu1(ADD, ZERO, R1, ZERO)
                .immediates(0x1b00, 0)
                .out0(output::IMMEDIATE0, output::ALU0)
                .out1(output::NONE, output::ALU1),
        ]);
        assert_eq!(run(&code, &[1, 2]).unwrap(), [(0xb00, 2), (0xb01, 1)]);
    }

    #[test]
    fn predicates_turn_alus_and_outputs_on_and_off() {
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1500, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            // ALU0 ('T') if R0 is 0, ALU1 ('F') if it is not.
            nop()
                .predicate(b"TFUU", R0)
                .alu0(ADD, R1, IMMEDIATE, ZERO)
                .alu1(ADD, R1, IMMEDIATE, ZERO)
                .immediates(1, 2),
            nop()
                .alu0(ADD, ZERO, R1, ZERO)
                .out0(output::NONE, output::ALU0),
            // Output 0 ('T') if R0 is 0, output 1 ('F') if it is not.
            nop()
                .predicate(b"UUTF", R0)
                .immediates(0xa, 0xb)
                .out0(output::NONE, output::IMMEDIATE0)
                .out1(output::NONE, output::IMMEDIATE1),
        ]);
        assert_eq!(run(&code, &[0]).unwrap(), [(0x500, 1), (0x501, 0xa)]);
        assert_eq!(run(&code, &[7]).unwrap(), [(0x500, 2), (0x501, 0xb)]);

        // An output of an ALU that the predicate turned off.
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1500, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop()
                .predicate(b"TTUU", R0)
                .alu0(ADD, ZERO, IMMEDIATE, ZERO)
                .immediates(1, 0)
                .out0(output::NONE, output::ALU0),
        ]);
        assert_eq!(run(&code, &[0]).unwrap(), [(0x500, 1)]);
        let error = message(run(&code, &[1]));
        assert!(
            error.contains("ALU0, which the predicate turned off"),
            "{error}"
        );
    }

    /// A branch immediate: `offset` in 12:0, `cancel_end` in 14 and
    /// `when` in 15.
    fn branch(offset: i32, cancel_end: bool, when: bool) -> u32 {
        offset as u32 & 0x1fff | u32::from(cancel_end) << 14 | u32::from(when) << 15
    }

    #[test]
    fn forward_branches_have_no_delay_slot() {
        // if (R0 == 3) { emit 0xa }, as Mesa's start_if: the branch skips
        // the body when the comparison is false.
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1600, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop()
                .alu0(BEQ, ZERO, R0, IMMEDIATE_PAIR)
                .immediates(branch(2, false, false), 3),
            nop()
                .immediates(0xa, 0)
                .out0(output::NONE, output::IMMEDIATE0),
            nop()
                .immediates(0xb, 0)
                .out0(output::NONE, output::IMMEDIATE0),
        ]);
        assert_eq!(run(&code, &[3]).unwrap(), [(0x600, 0xa), (0x601, 0xb)]);
        assert_eq!(run(&code, &[4]).unwrap(), [(0x600, 0xb)]);
    }

    #[test]
    fn while_loops_jump_and_branch_back() {
        // while (0 < R0) { R0 -= 1; emit R0 }, as Mesa's start_while and
        // end_while: JAL to the condition, which branches back to the body.
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1700, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop().alu0(JAL, ZERO, ZERO, ZERO).immediates(0x8000 | 2, 0),
            nop()
                .alu0(SUB, R0, R0, IMMEDIATE)
                .immediates(1, 0)
                .out0(output::NONE, output::ALU0),
            nop()
                .alu0(BLT, ZERO, ZERO, R0)
                .immediates(branch(-1, false, true), 0),
        ]);
        assert_eq!(
            run(&code, &[3]).unwrap(),
            [(0x700, 2), (0x701, 1), (0x702, 0)]
        );
        assert!(run(&code, &[0]).unwrap().is_empty());
    }

    #[test]
    fn end_and_exit() {
        // END runs one more instruction.
        let code = [
            nop()
                .immediates(0x1800, 1)
                .out0(output::IMMEDIATE0, output::IMMEDIATE1)
                .ending(),
            nop()
                .immediates(2, 0)
                .out0(output::NONE, output::IMMEDIATE0),
            nop()
                .immediates(3, 0)
                .out0(output::NONE, output::IMMEDIATE0),
        ];
        assert_eq!(run(&code, &[]).unwrap(), [(0x800, 1), (0x801, 2)]);

        // A branch with the offset -0x1000 ends the macro at once.
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1800, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop()
                .alu0(BEQ, ZERO, R0, IMMEDIATE_PAIR)
                .immediates(branch(-0x1000, false, true), 5),
            nop()
                .immediates(0xa, 0)
                .out0(output::NONE, output::IMMEDIATE0),
        ]);
        assert!(run(&code, &[5]).unwrap().is_empty());
        assert_eq!(run(&code, &[6]).unwrap(), [(0x800, 0xa)]);
    }

    #[test]
    fn taken_branch_with_bit_14_cancels_end() {
        // do { R0 -= 1; emit R0 } while (0 < R0), with END on the back
        // edge.
        let code = [
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x1900, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            nop()
                .alu0(SUB, R0, R0, IMMEDIATE)
                .immediates(1, 0)
                .out0(output::NONE, output::ALU0),
            nop()
                .alu0(BLT, ZERO, ZERO, R0)
                .immediates(branch(-1, true, true), 0)
                .ending(),
            nop()
                .immediates(0xee, 0)
                .out0(output::NONE, output::IMMEDIATE0),
            nop()
                .immediates(0xff, 0)
                .out0(output::NONE, output::IMMEDIATE0),
        ];
        assert_eq!(
            run(&code, &[3]).unwrap(),
            [(0x900, 2), (0x901, 1), (0x902, 0), (0x903, 0xee)]
        );
    }

    #[test]
    fn loops_run_their_body_count_times() {
        let code = finish(vec![
            nop()
                .alu0(ADD, R0, LOAD0, ZERO)
                .immediates(0x0a00, 0)
                .out0(output::IMMEDIATE0, output::NONE),
            // The body is the two instructions after the LOOP.
            nop().alu0(LOOP, ZERO, R0, ZERO).immediates(3, 0),
            nop()
                .immediates(0xa, 0)
                .out0(output::NONE, output::IMMEDIATE0),
            nop()
                .immediates(0xb, 0)
                .out0(output::NONE, output::IMMEDIATE0),
            nop()
                .immediates(0xc, 0)
                .out0(output::NONE, output::IMMEDIATE0),
        ]);
        let values = |count: u32| -> Vec<u32> {
            run(&code, &[count])
                .unwrap()
                .into_iter()
                .map(|(_, value)| value)
                .collect()
        };
        assert_eq!(values(2), [0xa, 0xb, 0xa, 0xb, 0xc]);
        assert_eq!(values(1), [0xa, 0xb, 0xc]);
        // A count of 0 skips the body, as Lichii found.
        assert_eq!(values(0), [0xc]);
    }

    #[test]
    fn state_reads_engine_methods_through_the_host() {
        let code = finish(vec![
            nop()
                .alu0(STATE, R0, IMMEDIATE, LOAD0)
                .immediates(0x1230, 0),
            nop()
                .alu0(ADD, ZERO, R0, ZERO)
                .immediates(0x1c00, 0)
                .out0(output::IMMEDIATE0, output::ALU0),
        ]);
        let mut host = Host::default();
        host.state.insert(0x1234, 0x55);
        run_with(&code, &[4], &mut host, &mut DataRam::default()).unwrap();
        assert_eq!(host.emitted, [(0xc00, 0x55)]);

        let code = finish(vec![
            nop()
                .alu0(STATE, R0, ZERO, ZERO)
                .alu1(STATE, R1, ZERO, ZERO),
        ]);
        let error = message(run(&code, &[]));
        assert!(error.contains("two STATE operations"), "{error}");
    }

    #[test]
    fn data_ram_reads_and_writes() {
        let code = finish(vec![
            nop()
                .alu0(DWRITE, ZERO, IMMEDIATE, LOAD0)
                .immediates(0x10, 0),
            nop()
                .alu0(DREAD, R0, IMMEDIATE, ZERO)
                .immediates(0x10, 0x1d00)
                .out0(output::IMMEDIATE1, output::ALU0),
        ]);
        let mut host = Host::default();
        let mut ram = DataRam::default();
        run_with(&code, &[0x77], &mut host, &mut ram).unwrap();
        assert_eq!(ram.0[0x10], 0x77);
        assert_eq!(host.emitted, [(0xd00, 0x77)]);

        let code = finish(vec![
            nop()
                .alu0(DREAD, R0, IMMEDIATE_32, ZERO)
                .immediates(0, 0xc00),
        ]);
        let error = message(run(&code, &[]));
        assert!(
            error.contains("DREAD of the data RAM word 0xc00"),
            "{error}"
        );
    }

    /// Instructions that emit the GPU address 0x1_2345_6780 to
    /// SET_MME_MEM_ADDRESS_A and _B.
    fn set_memory_address() -> [Instruction; 2] {
        [
            nop()
                .immediates(0x1000 | SET_MME_MEM_ADDRESS_A, 1)
                .out0(output::IMMEDIATE0, output::IMMEDIATE1),
            nop()
                .immediates(0x2345, 0x6780)
                .out0(output::NONE, output::IMMEDIATE_32),
        ]
    }

    fn memory_host() -> Host {
        let mut host = Host::default();
        host.memory.insert(0x1_2345_6780, 0x11);
        host.memory.insert(0x1_2345_6784, 0x22);
        host
    }

    #[test]
    fn dma_read_fifoed_appends_to_the_load_fifo() {
        let mut code = set_memory_address().to_vec();
        code.extend([
            nop()
                .immediates(0x1000 | MME_DMA_READ_FIFOED, 2)
                .out0(output::IMMEDIATE0, output::IMMEDIATE1),
            // The load barrier, as Mesa's mme_tu104_read_fifoed.
            nop()
                .alu0(EXTENDED, ZERO, IMMEDIATE, IMMEDIATE_PAIR)
                .immediates(0x1000, 1),
            nop()
                .immediates(0x1a00, 0)
                .out0(output::IMMEDIATE0, output::LOAD0)
                .out1(output::NONE, output::LOAD1),
            nop().out0(output::NONE, output::LOAD0),
        ]);
        let code = finish(code);
        let mut host = memory_host();
        run_with(&code, &[7], &mut host, &mut DataRam::default()).unwrap();
        // The parameter comes first, then the words from memory.
        assert_eq!(
            host.emitted[3..],
            [(0xa00, 7), (0xa01, 0x11), (0xa02, 0x22)]
        );
    }

    #[test]
    fn dma_read_and_sync_write_the_data_ram() {
        let mut code = set_memory_address().to_vec();
        code.extend([
            // SET_MME_DATA_RAM_ADDRESS follows SET_MME_MEM_ADDRESS_B, then
            // MME_DMA_READ.
            nop()
                .immediates(0x20, 2)
                .out0(output::NONE, output::IMMEDIATE0)
                .out1(output::NONE, output::IMMEDIATE1),
            nop()
                .alu0(DREAD, R0, IMMEDIATE, ZERO)
                .immediates(0x21, 0x1b00)
                .out0(output::IMMEDIATE1, output::ALU0),
        ]);
        let code = finish(code);
        let mut host = memory_host();
        let mut ram = DataRam::default();
        run_with(&code, &[], &mut host, &mut ram).unwrap();
        assert_eq!(ram.0[0x20..0x22], [0x11, 0x22]);
        assert_eq!(host.emitted.last(), Some(&(0xb00, 0x22)));

        // The same methods in a pushbuffer.
        let mut ram = DataRam::default();
        host.state.insert(SET_MME_DATA_RAM_ADDRESS, 0x30);
        ram.method(MME_DMA_READ, 1, &mut host).unwrap();
        assert_eq!(ram.0[0x30], 0x11);
        ram.method(MME_DMA_SYNC, 0x99, &mut host).unwrap();
        assert_eq!(ram.0[0x30], 0x99);
        let error = message(ram.method(MME_DMA_READ_FIFOED, 1, &mut host));
        assert!(error.contains("outside a macro"), "{error}");
        let error = message(ram.method(MME_DMA_WRITE, 1, &mut host));
        assert!(error.contains("MME DMA write method 0x564"), "{error}");
        host.state.insert(SET_MME_DATA_RAM_ADDRESS, 0xbff);
        let error = message(ram.method(MME_DMA_READ, 2, &mut host));
        assert!(error.contains("MME_DMA_READ of 0x2 words"), "{error}");
    }

    #[test]
    fn instruction_limit() {
        // A branch to itself.
        let code = finish(vec![
            nop()
                .alu0(BEQ, ZERO, ZERO, ZERO)
                .immediates(branch(0, false, true), 0),
        ]);
        let error = message(run(&code, &[]));
        assert!(
            error.contains("ran 1000000 instructions without an end"),
            "{error}"
        );
    }

    #[test]
    fn undefined_cases_are_errors() {
        let cases = [
            (
                nop()
                    .alu0(EXTENDED, ZERO, IMMEDIATE, ZERO)
                    .immediates(0x2000, 0),
                "EXTENDED with 0x2000 and 0x0",
            ),
            (
                nop().immediates(0x1000, 0).out0(output::IMMEDIATE0, 11),
                "the output source 11",
            ),
            (nop().out0(7, output::NONE), "the output source 7"),
            (nop().alu0(ADD, R0, 30, ZERO), "the source register 30"),
            (
                nop().alu0(ADD, 25, ZERO, ZERO),
                "the destination register 25",
            ),
            (
                nop().alu0(ADD, ZERO, R2, ZERO),
                "reads R2 before the macro writes it",
            ),
            (
                nop().out0(output::NONE, output::IMMEDIATE0),
                "an emit before the macro sets a method",
            ),
            (
                nop().alu0(JAL, ZERO, ZERO, ZERO).immediates(2, 0),
                "JAL with the immediate 0x2, without bit 15",
            ),
            (
                nop().alu0(BEQ, R0, ZERO, ZERO).immediates(0x8001, 0),
                "BEQ with the destination register 0",
            ),
            (
                nop()
                    .immediates(0x1000 | CALL_MME_MACRO, 1)
                    .out0(output::IMMEDIATE0, output::IMMEDIATE1),
                "the macro call method 0x3800",
            ),
            (
                nop()
                    .immediates(0x1000 | LOAD_MME_INSTRUCTION_RAM, 1)
                    .out0(output::IMMEDIATE0, output::IMMEDIATE1),
                "the macro upload method 0x118",
            ),
        ];
        for (instruction, expected) in cases {
            let error = message(run(&finish(vec![instruction]), &[]));
            assert!(error.contains(expected), "{error}: expected {expected}");
        }
    }

    #[test]
    fn uploads_through_the_ram_pointers() {
        let mut mme = Mme::default();
        let emit = |value: u32| {
            finish(vec![
                nop()
                    .immediates(0x1100, value)
                    .out0(output::IMMEDIATE0, output::IMMEDIATE1),
            ])
        };
        // Macro 0 at instruction 0, macro 1 after it at instruction 7, as
        // NVK places its macros.
        upload(&mut mme, 0, 0, &emit(0xa));
        upload(&mut mme, 1, 7, &emit(0xb));
        let mut host = Host::default();
        let mut ram = DataRam::default();
        mme.run(1, &[], &mut ram, &mut host).unwrap();
        mme.run(0, &[], &mut ram, &mut host).unwrap();
        assert_eq!(host.emitted, [(0x100, 0xb), (0x100, 0xa)]);
        assert_eq!(
            mme.instructions[7 * 3..10 * 3],
            *emit(0xb).iter().flat_map(encode).collect::<Vec<_>>()
        );

        assert!(!mme.upload(LOAD_MME_INSTRUCTION_RAM_POINTER - 1, 0).unwrap());
        let error = message(mme.run(2, &[], &mut ram, &mut host));
        assert!(
            error.contains("MME macro 2 has no start address"),
            "{error}"
        );
        let error = message(mme.run(0x80, &[], &mut ram, &mut host));
        assert!(error.contains("0x80 entries"), "{error}");

        // The last whole instruction, then the two words after it.
        let last = (INSTRUCTION_RAM_WORDS / 3 - 1) as u32;
        mme.upload(LOAD_MME_INSTRUCTION_RAM_POINTER, last + 1)
            .unwrap();
        mme.upload(LOAD_MME_INSTRUCTION_RAM, 0).unwrap();
        mme.upload(LOAD_MME_INSTRUCTION_RAM, 0).unwrap();
        let error = message(mme.upload(LOAD_MME_INSTRUCTION_RAM, 0));
        assert!(error.contains("at word 0x8000"), "{error}");
        mme.upload(LOAD_MME_START_ADDRESS_RAM_POINTER, 0x80)
            .unwrap();
        let error = message(mme.upload(LOAD_MME_START_ADDRESS_RAM, 0));
        assert!(error.contains("at entry 0x80"), "{error}");

        // A macro that runs past the end of the instruction RAM.
        upload(&mut mme, 3, last, &[nop()]);
        let error = message(mme.run(3, &[], &mut ram, &mut host));
        assert!(error.contains("outside the instruction RAM"), "{error}");
    }

    #[test]
    fn macro_calls() {
        assert_eq!(macro_call(0xdff), None);
        assert_eq!(macro_call(0xe00), Some((0, false)));
        assert_eq!(macro_call(0xe03), Some((1, true)));
        assert_eq!(macro_call(0xfff), Some((0xff, true)));
    }
}
