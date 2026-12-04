// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The code of a program: its instructions in order and its basic blocks.
//!
//! The code runs from the end of the header to the first unconditional
//! branch to itself, which ends every program (Mesa NAK ends its programs
//! the same way). Every instruction before it is decoded, so an unsupported
//! instruction anywhere in the code is an error.

use std::collections::BTreeSet;

use super::ShaderError;
use super::decode::{Instr, Op, decode};
use super::sph::HEADER_BYTES;

/// A basic block: instructions that run in order from `start`.
#[derive(Clone, Debug)]
pub struct Block {
    pub start: u32,
    pub instrs: Vec<Instr>,
}

/// The code of a program.
#[derive(Clone, Debug)]
pub struct Code {
    pub blocks: Vec<Block>,
    /// The offset after the last instruction.
    pub end: u32,
    /// Whether the code has an indirect branch (BRX). Its targets are
    /// values in registers, so every instruction starts a block.
    pub indirect: bool,
}

/// Whether `instr` is the branch to itself that ends the program.
pub fn is_end(instr: &Instr) -> bool {
    matches!(instr.op, Op::Bra { target, cond } if target == instr.offset && cond.is_true())
        && instr.guard.is_true()
}

/// Decodes the code of `program` and splits it into basic blocks.
pub fn read(program: &[u8]) -> Result<Code, ShaderError> {
    let mut instrs = Vec::new();
    let mut offset = HEADER_BYTES;
    loop {
        let Some(bytes) = program.get(offset..offset + 16) else {
            return Err(ShaderError::RunsPastEnd {
                offset: offset as u32,
            });
        };
        let instr = decode(bytes.try_into().expect("16 bytes"), offset as u32)?;
        let end = is_end(&instr);
        instrs.push(instr);
        offset += 16;
        if end {
            break;
        }
    }
    let end = offset as u32;
    let indirect = instrs.iter().any(|i| matches!(i.op, Op::Brx { .. }));
    let mut leaders = BTreeSet::from([HEADER_BYTES as u32]);
    for instr in &instrs {
        let next = instr.offset + 16;
        match instr.op {
            Op::Bra { target, .. } => {
                if target < HEADER_BYTES as u32 || target >= end || target % 16 != 0 {
                    return Err(ShaderError::Unsupported {
                        offset: instr.offset,
                        opcode: instr.opcode,
                        what: format!("branch target {target:#x} outside the code"),
                    });
                }
                leaders.insert(target);
                leaders.insert(next);
            }
            Op::Brx { .. } | Op::Exit { .. } | Op::Kill { .. } => {
                leaders.insert(next);
            }
            _ => {}
        }
        if indirect {
            leaders.insert(instr.offset);
        }
    }
    let targets: BTreeSet<u32> = instrs
        .iter()
        .filter(|i| !is_end(i))
        .filter_map(|i| match i.op {
            Op::Bra { target, .. } => Some(target),
            _ => None,
        })
        .collect();
    let mut blocks: Vec<Block> = Vec::new();
    for instr in instrs {
        if leaders.contains(&instr.offset) || blocks.is_empty() {
            blocks.push(Block {
                start: instr.offset,
                instrs: Vec::new(),
            });
        }
        blocks.last_mut().expect("a block").instrs.push(instr);
    }
    // The branch to itself at the end is a block of its own. When nothing
    // reaches it (no branch to it, and the block before it ends with an
    // unconditional EXIT or branch), it is dropped, so that straight code
    // stays one block.
    if !indirect && blocks.len() > 1 {
        let end_block = &blocks[blocks.len() - 1];
        let before = &blocks[blocks.len() - 2];
        let last = before.instrs.last().expect("a block has instructions");
        let unconditional = last.guard.is_true()
            && matches!(last.op, Op::Exit { cond } | Op::Bra { cond, .. } if cond.is_true());
        if end_block.instrs.len() == 1 && !targets.contains(&end_block.start) && unconditional {
            blocks.pop();
        }
    }
    Ok(Code {
        blocks,
        end,
        indirect,
    })
}

#[cfg(test)]
mod tests {
    use super::super::sph::tests::HeaderBuilder;
    use super::super::word::tests::Builder;
    use super::*;

    fn program(words: &[Builder]) -> Vec<u8> {
        let mut bytes = HeaderBuilder::new(1).bytes();
        for word in words {
            bytes.extend_from_slice(&word.bytes());
        }
        bytes
    }

    /// BRA with a target `words` 32-bit words from the next instruction.
    fn bra(words: i64, pred: u64) -> Builder {
        Builder::new(0x947)
            .set(34, 82, (words as u64) & ((1 << 48) - 1))
            .set(87, 90, 7)
            .set(12, 15, pred)
    }

    fn exit() -> Builder {
        Builder::new(0x94d).set(87, 90, 7)
    }

    fn nop() -> Builder {
        Builder::new(0x918)
    }

    #[test]
    fn straight_code_is_one_block() {
        let code = read(&program(&[nop(), exit(), bra(-4, 7)])).unwrap();
        assert_eq!(code.blocks.len(), 1);
        assert_eq!(code.blocks[0].instrs.len(), 2);
        assert_eq!(code.end, 0xb0);
        assert!(!code.indirect);
    }

    #[test]
    fn branches_split_blocks() {
        // 0x80 @P0 BRA 0xb0; 0x90 NOP; 0xa0 EXIT; 0xb0 EXIT; 0xc0 BRA self.
        let code = read(&program(&[bra(8, 0), nop(), exit(), exit(), bra(-4, 7)])).unwrap();
        let starts: Vec<u32> = code.blocks.iter().map(|b| b.start).collect();
        assert_eq!(starts, [0x80, 0x90, 0xb0]);
    }

    #[test]
    fn code_without_end_is_an_error() {
        assert_eq!(
            read(&program(&[nop(), exit()])).unwrap_err(),
            ShaderError::RunsPastEnd { offset: 0xa0 }
        );
    }

    #[test]
    fn branch_outside_the_code_is_an_error() {
        assert!(read(&program(&[bra(400, 0), exit(), bra(-4, 7)])).is_err());
    }
}
