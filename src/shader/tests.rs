// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the translation of small programs that the tests build from
//! documented fields. Each builder names the NAK function
//! (`src/nouveau/compiler/nak/sm70_encode.rs`) that writes the fields.

use std::io::Write as _;
use std::process::{Command, Stdio};

use super::decode::{RZ, URZ};
use super::sph::tests::HeaderBuilder;
use super::word::tests::Builder;
use super::*;

/// An ALU word (`encode_alu_base`): opcode in 0..9, form in 9..12,
/// destination in 16..24, slot A in 24..32.
fn alu(op9: u16, form: u16, dst: u8, a: u8) -> Builder {
    Builder::new(op9 | (form << 9))
        .set(16, 24, u64::from(dst))
        .set(24, 32, u64::from(a))
}

/// MOV dst, imm (`OpMov`: form 4, lane mask 0xf in 72..76).
fn mov_imm(dst: u8, value: u32) -> Builder {
    alu(0x002, 4, dst, 0)
        .set(32, 64, u64::from(value))
        .set(72, 76, 0xf)
}

/// FMUL dst, a, b (`OpFMul`: scale 4 in 84..87, rounding in 78..80).
fn fmul(dst: u8, a: u8, b: u8, rz: bool) -> Builder {
    alu(0x020, 1, dst, a)
        .set(32, 40, u64::from(b))
        .set(78, 80, if rz { 3 } else { 0 })
        .set(84, 87, 4)
}

/// FFMA dst, a, c[index][offset], c (`OpFFma`, form 5: the constant buffer
/// in slot B as the second source, `set_src_cb`).
fn ffma_cbuf(dst: u8, a: u8, index: u8, offset: u16, c: u8) -> Builder {
    alu(0x023, 5, dst, a)
        .set(38, 54, u64::from(offset))
        .set(54, 59, u64::from(index))
        .set(64, 72, u64::from(c))
}

/// MUFU.RCP dst, src (`OpMuFu`: operation 4 in 74..80).
fn rcp(dst: u8, src: u8) -> Builder {
    alu(0x108, 1, dst, 0)
        .set(32, 40, u64::from(src))
        .set(74, 80, 4)
}

/// ISETP.GT.U32.AND p, PT, a, b, PT (`OpISetP`).
fn isetp_gt(p: u8, a: u8, b: u8) -> Builder {
    alu(0x00c, 1, 0, a)
        .set(32, 40, u64::from(b))
        .set(68, 71, 7)
        .set(76, 79, 4)
        .set(81, 84, u64::from(p))
        .set(84, 87, 7)
        .set(87, 90, 7)
}

/// IADD3 dst, a, b, RZ (`OpIAdd3`: carry inputs !PT).
fn iadd3(dst: u8, a: u8, b: u8) -> Builder {
    alu(0x010, 1, dst, a)
        .set(32, 40, u64::from(b))
        .set(64, 72, u64::from(RZ))
        .set(87, 91, 0xf)
        .set(77, 81, 0xf)
        .set(81, 87, 0x3f)
}

/// ALD dst, a[addr] with `comps` components (`OpALd`).
fn ald(dst: u8, addr: u16, comps: u8) -> Builder {
    Builder::new(0x321)
        .set(16, 24, u64::from(dst))
        .set(24, 32, u64::from(RZ))
        .set(32, 40, u64::from(RZ))
        .set(40, 50, u64::from(addr))
        .set(74, 76, u64::from(comps - 1))
}

/// AST a[addr], src with `comps` components (`OpASt`).
fn ast(src: u8, addr: u16, comps: u8) -> Builder {
    Builder::new(0x322)
        .set(24, 32, u64::from(RZ))
        .set(32, 40, u64::from(src))
        .set(40, 50, u64::from(addr))
        .set(64, 72, u64::from(RZ))
        .set(74, 76, u64::from(comps - 1))
}

/// IPA dst, a[addr] (`OpIpa`).
fn ipa(dst: u8, addr: u16) -> Builder {
    Builder::new(0x326)
        .set(16, 24, u64::from(dst))
        .set(32, 40, u64::from(RZ))
        .set(64, 72, u64::from(addr >> 2))
        .set(81, 84, 7)
}

/// TEX.SCR dst0, dst1, a, b, c[2][handle], 2D, mask (`OpTex`).
fn tex_2d(dsts: [u8; 2], srcs: [u8; 2], handle: u16, mask: u8) -> Builder {
    Builder::new(0xb60)
        .set(16, 24, u64::from(dsts[0]))
        .set(24, 32, u64::from(srcs[0]))
        .set(32, 40, u64::from(srcs[1]))
        .set(40, 54, u64::from(handle / 4))
        .set(54, 59, 2)
        .bit(60, true)
        .set(61, 64, 1)
        .set(64, 72, u64::from(dsts[1]))
        .set(72, 76, u64::from(mask))
        .set(81, 84, 7)
}

/// LDG.E.CONSTANT dst, [RZ.64+ur.64+offset] (`OpLd`).
fn ldg(dst: u8, ur: u8, offset: u32) -> Builder {
    Builder::new(0x981)
        .set(16, 24, u64::from(dst))
        .set(24, 32, u64::from(RZ))
        .bit(90, true)
        .set(32, 38, u64::from(ur))
        .bit(72, true)
        .set(40, 64, u64::from(offset))
        .set(73, 76, 4)
        .set(77, 81, 4)
        .set(81, 84, 7)
        .bit(91, true)
}

/// ULDC.64 udst, c[index][offset] (`OpLdc`, uniform).
fn uldc64(dst: u8, index: u8, offset: u16) -> Builder {
    Builder::new(0xab9)
        .set(16, 22, u64::from(dst))
        .set(38, 54, u64::from(offset))
        .set(54, 59, u64::from(index))
        .set(73, 76, 5)
}

/// BRA to the program offset `target` from the instruction at `offset`
/// (`OpBra`, `get_rel_offset`).
fn bra(offset: u32, target: u32) -> Builder {
    let words = (i64::from(target) - i64::from(offset) - 16) / 4;
    Builder::new(0x947)
        .set(34, 82, (words as u64) & ((1 << 48) - 1))
        .set(87, 90, 7)
}

fn exit() -> Builder {
    Builder::new(0x94d).set(87, 90, 7)
}

/// A program: the header, the instructions, EXIT and the branch to itself.
fn program(header: HeaderBuilder, instrs: &[Builder]) -> Vec<u8> {
    let mut bytes = header.bytes();
    for instr in instrs.iter().chain([&exit()]) {
        bytes.extend_from_slice(&instr.bytes());
    }
    let end = bytes.len() as u32;
    bytes.extend_from_slice(&bra(end, end).bytes());
    bytes
}

/// A vertex shader that copies attribute 0 to the position and attribute
/// 1 to varying 0.
pub(crate) fn vertex_passthrough() -> Vec<u8> {
    let header = HeaderBuilder::new(1)
        .field(192, 4, 0xf) // generic input 0
        .field(196, 4, 0xf) // generic input 1
        .field(428, 4, 0xf) // position
        .field(432, 4, 0xf); // generic output 0
    program(
        header,
        &[
            ald(0, 0x80, 4),
            ald(4, 0x90, 4),
            ast(0, 0x70, 4),
            ast(4, 0x80, 4),
        ],
    )
}

/// A pixel shader that writes the color `rgba`, four f32 bit patterns,
/// to color target 0 (R0 to R3 at EXIT), for the tests of the renderer.
pub(crate) fn pixel_constant(rgba: [u32; 4]) -> Vec<u8> {
    let header = HeaderBuilder::new(5).field(576, 4, 0xf); // color target 0
    let instrs: Vec<Builder> = (0..4).map(|i| mov_imm(i, rgba[usize::from(i)])).collect();
    program(header, &instrs)
}

/// A pixel shader that samples a texture at a perspective-interpolated
/// coordinate, as a compiler for SM70 and later does (Mesa NAK
/// `nak_nir_lower_fs_inputs.c`): IPA of the position w, MUFU.RCP, IPA of
/// the input, FMUL.RZ.
fn pixel_texture() -> Vec<u8> {
    let header = HeaderBuilder::new(5)
        .field(192, 4, 0b1010) // generic input 0: xy perspective
        .field(576, 4, 0xf); // color target 0
    program(
        header,
        &[
            ipa(6, 0x7c),
            ipa(1, 0x80),
            ipa(5, 0x84),
            rcp(6, 6),
            fmul(4, 6, 1, true),
            fmul(5, 6, 5, true),
            tex_2d([0, 2], [4, 5], 0x60, 0xf),
        ],
    )
}

/// A pixel shader with TLD4 of component 1 and TEX, both with offsets;
/// LDG without a uniform base (0x381), ULDC with a uniform index (0xabb)
/// and ISETP.EX.
fn pixel_gather() -> Vec<u8> {
    let header = HeaderBuilder::new(5)
        .field(192, 4, 0b1010) // generic input 0: xy perspective
        .field(576, 4, 0xf); // color target 0
    let r = |i: u8| u64::from(i);
    program(
        header,
        &[
            ipa(6, 0x7c),
            ipa(4, 0x80),
            ipa(5, 0x84),
            mov_imm(7, 0x0000_0201),
            // TLD4 R0, R2, R4, R7, c[2][0x60], 2D, component 1, AOFFI.
            tex_2d([0, 2], [4, 7], 0x60, 0xf)
                .set(0, 12, 0xb63)
                .bit(60, false)
                .set(76, 78, 1)
                .set(87, 89, 1),
            // TEX R8, R10, R4, R7, c[2][0x60], 2D, AOFFI.
            tex_2d([8, 10], [4, 7], 0x60, 0xf)
                .bit(60, false)
                .bit(76, true),
            // LDG.E R12, [R4.64+0x8].
            Builder::new(0x381)
                .set(16, 24, r(12))
                .set(24, 32, r(4))
                .set(40, 64, 8)
                .bit(72, true)
                .set(73, 76, 4)
                .set(81, 84, 7),
            // ULDC UR6, c[0x3][UR4+0x10].
            Builder::new(0xabb)
                .set(16, 22, 6)
                .set(24, 30, 4)
                .set(38, 54, 0x10)
                .set(54, 59, 3)
                .set(73, 76, 4)
                .bit(91, true),
            // TLD4 R14, R16, R4, RZ, c[2][0x60], 2D, component 0.
            tex_2d([14, 16], [4, RZ], 0x60, 0xf)
                .set(0, 12, 0xb63)
                .bit(60, false),
            // PLOP3.LUT P2, P3, P0, P1, !PT, 0x80 (a & b & c), 0x01.
            Builder::new(0x81c)
                .set(16, 24, 0x01)
                .set(64, 67, 0)
                .set(68, 71, 7)
                .bit(71, true)
                .set(72, 77, 0x10)
                .set(77, 80, 1)
                .set(81, 84, 2)
                .set(84, 87, 3)
                .set(87, 90, 0),
            // ULDC UR8, c[0x2][0x70]; TEX R20, R22, R4, RZ, UR8, 2D.
            Builder::new(0xab9)
                .set(16, 22, 8)
                .set(38, 54, 0x70)
                .set(54, 59, 2)
                .set(73, 76, 4),
            Builder::new(0xf60)
                .set(16, 24, r(20))
                .set(24, 32, r(4))
                .set(32, 40, r(RZ))
                .set(40, 46, 8)
                .set(61, 64, 1)
                .set(64, 72, r(22))
                .set(72, 76, 0xf)
                .set(81, 84, 7),
            // TLD.LZ R24, R26, R4, RZ, c[2][0x60], 2D.
            tex_2d([24, 26], [4, RZ], 0x60, 0xf)
                .set(0, 12, 0xb66)
                .bit(60, false)
                .set(87, 90, 1),
            // SHFL.BFLY PT, R30, R4, 0x1, 0x1c03 (a quad swap).
            Builder::new(0xf89)
                .set(16, 24, r(30))
                .set(24, 32, r(4))
                .set(40, 53, 0x1c03)
                .set(53, 58, 1)
                .set(58, 60, 3)
                .set(81, 84, 7),
            // HADD2 R32, R4.H0_H0, R5; HFMA2 R33, R4, R5, 1.0, 1.0.
            alu(0x030, 1, 32, 4).set(32, 40, r(5)).set(74, 76, 2),
            alu(0x031, 2, 33, 4)
                .set(32, 64, 0x3c00_3c00)
                .set(64, 72, r(5)),
            // R2P PR, R4.B1, 0x3; I2F.F32.U8 R34, R4.B1; IPA R35, a[0x3fc].
            Builder::new(0x804)
                .set(24, 32, r(4))
                .set(32, 64, 0x3)
                .set(76, 78, 1),
            alu(0x106, 1, 34, 0)
                .set(32, 40, r(4))
                .set(60, 62, 1)
                .set(75, 77, 2),
            ipa(35, 0x3fc),
            // FSWZADD R36, R4, R5, PPNN... (ops 0x1b: lane 0 a+b, 1 a-b,
            // 2 b-a, 3 b).
            Builder::new(0x822)
                .set(16, 24, r(36))
                .set(24, 32, r(4))
                .set(32, 40, 0x1b)
                .set(64, 72, r(5)),
            // IMAD.X R28, R4, R5, ~R6, P0.
            alu(0x024, 1, 28, 4)
                .set(32, 40, r(5))
                .set(64, 72, r(6))
                .bit(74, true)
                .bit(75, true)
                .set(81, 84, 7)
                .set(87, 90, 0),
            // SGXT R18, R4, 0x8 (signed).
            Builder::new(0x81a)
                .set(16, 24, r(18))
                .set(24, 32, r(4))
                .set(32, 64, 8)
                .bit(73, true),
            // ISETP.LT.U32.EX P1, PT, R4, R5, PT, P0.
            alu(0x00c, 1, 0, 4)
                .set(32, 40, r(5))
                .set(68, 71, 0)
                .bit(72, true)
                .set(76, 79, 1)
                .set(81, 84, 1)
                .set(84, 87, 7)
                .set(87, 90, 7),
        ],
    )
}

/// A vertex shader with a loop: R0 counts from 0 while 8 > R0.
fn vertex_loop() -> Vec<u8> {
    let header = HeaderBuilder::new(1).field(428, 4, 0xf);
    // 0x80 MOV R0, 0; 0x90 MOV R1, 1; 0xa0 MOV R2, 8; 0xb0 IADD3 R0, R0,
    // R1, RZ; 0xc0 ISETP.GT P0, R2, R0; 0xd0 @P0 BRA 0xb0; 0xe0 AST.
    program(
        header,
        &[
            mov_imm(0, 0),
            mov_imm(1, 1),
            mov_imm(2, 8),
            iadd3(0, 0, 1),
            isetp_gt(0, 2, 0),
            bra(0xd0, 0xb0).set(12, 15, 0),
            ast(0, 0x70, 4),
        ],
    )
}

/// A vertex shader that reads a constant buffer and global memory.
pub(crate) fn vertex_memory() -> Vec<u8> {
    let header = HeaderBuilder::new(1).field(428, 4, 0xf);
    program(
        header,
        &[
            uldc64(4, 0, 0x40),
            ldg(0, 4, 0x10),
            ffma_cbuf(1, 0, 3, 0x20, 0),
            mov_imm(2, 0),
            mov_imm(3, 0x3f80_0000),
            ast(0, 0x70, 4),
        ],
    )
}

/// A pixel shader with one instruction of most supported operations, in
/// two blocks, for the Metal compiler test. Field positions as in the
/// builders above (NAK `OpFSetP`, `OpFSet`, `OpFMnMx`, `OpShf`, `OpPrmt`,
/// `OpLop3`, `OpIMad64`, `OpI2F`, `OpF2I`, `OpFRnd`, `OpIAbs`, `OpIMnMx`,
/// `OpSel`, `OpLea`, `OpR2UR`, `OpCS2R`, `OpLdc`, `OpTxq`, `OpKill`).
fn pixel_many_operations() -> Vec<u8> {
    let header = HeaderBuilder::new(5)
        .field(192, 8, 0b01_01_01_01) // generic input 0: constant
        .field(576, 4, 0xf) // color target 0
        .bit(609); // depth
    let r = |i: u8| u64::from(i);
    let ops = [
        ipa(1, 0x80),
        ipa(2, 0x84),
        // FSETP.LT.AND P1, PT, R1, R2, PT.
        alu(0x00b, 1, 0, 1)
            .set(32, 40, r(2))
            .set(76, 80, 1)
            .set(81, 84, 1)
            .set(84, 87, 7)
            .set(87, 90, 7),
        // FSET.BF.NEU.AND R3, R1, R2, PT.
        alu(0x00a, 1, 3, 1)
            .set(32, 40, r(2))
            .set(76, 80, 0xd)
            .set(87, 90, 7),
        // FMNMX R4, R1, R2, PT (minimum).
        alu(0x009, 1, 4, 1).set(32, 40, r(2)).set(87, 90, 7),
        // FSEL R5, R1, -R2, P1.
        alu(0x008, 1, 5, 1)
            .set(32, 40, r(2))
            .bit(63, true)
            .set(87, 90, 1),
        // SHF.R.U32 R6, R1, 0x3, R2.
        alu(0x019, 4, 6, 1)
            .set(32, 64, 3)
            .set(64, 72, r(2))
            .set(73, 75, 3)
            .bit(76, true),
        // PRMT R7, R1, 0x3210, R2.
        alu(0x016, 4, 7, 1).set(32, 64, 0x3210).set(64, 72, r(2)),
        // LOP3.LUT P2, R8, R1, 0x8, RZ, 0xc0, !PT.
        alu(0x012, 4, 8, 1)
            .set(32, 64, 8)
            .set(64, 72, r(RZ))
            .set(72, 80, 0xc0)
            .set(81, 84, 2)
            .set(87, 91, 0xf),
        // IMAD.WIDE.U32 R10, R1, R2, R12.
        alu(0x025, 1, 10, 1)
            .set(32, 40, r(2))
            .set(64, 72, r(12))
            .set(81, 84, 7),
        // I2F.S32 R13, R1; F2I.S32.FLOOR R14, R1; FRND.CEIL R15, R1.
        alu(0x106, 1, 13, 0)
            .set(32, 40, r(1))
            .bit(74, true)
            .set(75, 77, 2)
            .set(84, 86, 2),
        alu(0x105, 1, 14, 0)
            .set(32, 40, r(1))
            .bit(72, true)
            .set(75, 77, 2)
            .set(78, 80, 1)
            .set(84, 86, 2),
        alu(0x107, 1, 15, 0)
            .set(32, 40, r(1))
            .set(75, 77, 2)
            .set(78, 80, 2)
            .set(84, 86, 2),
        // IABS R16, R1; IMNMX R17, R1, R2, PT (signed minimum).
        alu(0x013, 1, 16, 0).set(32, 40, r(1)),
        alu(0x017, 1, 17, 1)
            .set(32, 40, r(2))
            .set(87, 90, 7)
            .bit(73, true),
        // SEL R18, R1, R2, !P2; LEA R19, R1, R2, 0x2.
        alu(0x007, 1, 18, 1)
            .set(32, 40, r(2))
            .set(87, 90, 2)
            .bit(90, true),
        alu(0x011, 1, 19, 1)
            .set(32, 40, r(2))
            .set(64, 72, r(RZ))
            .set(75, 80, 2)
            .set(81, 84, 7),
        // LEA R40, P3, R1, R2, 0x4; LEA.X R41, PT, R1, R2, RZ, 0x0, P3.
        alu(0x011, 1, 40, 1)
            .set(32, 40, r(2))
            .set(64, 72, r(RZ))
            .set(75, 80, 4)
            .set(81, 84, 3),
        alu(0x011, 1, 41, 1)
            .set(32, 40, r(2))
            .set(64, 72, r(RZ))
            .bit(74, true)
            .set(81, 84, 7)
            .set(87, 90, 3),
        // R2UR UR6, R1; FADD R20, R1, UR6 (form 6); CS2R R22, SRZ.
        Builder::new(0x3c2)
            .set(16, 22, 6)
            .set(24, 32, r(1))
            .set(81, 84, 7),
        alu(0x021, 6, 20, 1).set(32, 38, 6).bit(91, true),
        Builder::new(0x805)
            .set(16, 24, r(22))
            .set(72, 80, 0xff)
            .bit(80, true),
        // LDC.64 R24, c[0x1][R1+0x10]; MUFU.SIN R26, R1.
        Builder::new(0xb82)
            .set(16, 24, r(24))
            .set(24, 32, r(1))
            .set(38, 54, 0x10)
            .set(54, 59, 1)
            .set(73, 76, 5),
        alu(0x108, 1, 26, 0).set(32, 40, r(1)).set(74, 80, 1),
        // TXQ R27, R28, R1, c[0x2][0x60], mask 0x3.
        Builder::new(0xb6f)
            .set(16, 24, r(27))
            .set(24, 32, r(RZ))
            .set(40, 54, 0x60 / 4)
            .set(54, 59, 2)
            .set(64, 72, r(RZ))
            .set(72, 76, 3),
        // @P1 KILL; @P2 EXIT (the first block ends at each).
        Builder::new(0x95b).set(12, 15, 1).set(87, 90, 7),
        exit().set(12, 15, 2),
        tex_2d([0, RZ], [1, 2], 0x60, 0x1),
    ];
    program(header, &ops)
}

fn translated(stage: Stage, program: &[u8]) -> Translation {
    translate(stage, program).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn vertex_passthrough_reads_attributes_and_writes_outputs() {
    let t = translated(Stage::Vertex, &vertex_passthrough());
    assert_eq!(t.entry, "smac_main");
    assert_eq!(t.inputs, [Input::Attribute(0), Input::Attribute(1)]);
    assert_eq!(t.outputs, [Output::Position, Output::Varying(0)]);
    assert!(t.constant_buffers.is_empty());
    assert!(t.textures.is_empty());
    for text in [
        "float4 a0 [[attribute(0)]];",
        "float4 a1 [[attribute(1)]];",
        "float4 v0 [[user(locn0)]];",
        "vertex SmacVertexOut smac_main(SmacVertexIn in [[stage_in]]",
        "r0 = smac_u(in.a0[0]);",
        "r7 = smac_u(in.a1[3]);",
        "out.position[0] = smac_f(r0);",
        "out.v0[3] = smac_f(r7);",
        "return smac_vertex_end(out);",
        "out.position.z = (out.position.z + out.position.w) * 0.5f;",
        "out.smac_inv_w = 1.0f / out.position.w;",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
    // Straight code has no dispatcher.
    assert!(!t.msl.contains("switch"), "{}", t.msl);
}

#[test]
fn pixel_texture_interpolates_and_samples() {
    let t = translated(Stage::Pixel, &pixel_texture());
    assert_eq!(
        t.inputs,
        [Input::Varying {
            location: 0,
            interpolation: Interpolation::Perspective,
            centroid: false
        }]
    );
    assert_eq!(t.outputs, [Output::Color(0)]);
    assert_eq!(
        t.textures,
        [TextureBinding {
            slot: 0,
            cbuf: 2,
            offset: 0x60,
            kind: TextureKind::D2
        }]
    );
    for text in [
        "float4 v0 [[user(locn0), center_perspective]];",
        "float smac_inv_w [[user(smac_inv_w), center_no_perspective]];",
        "r6 = smac_u(in.smac_inv_w);",
        "r1 = smac_u(in.v0[0] * in.smac_inv_w);",
        "r6 = smac_u((1.0f / smac_f(r6)));",
        "r4 = smac_u(smac_fmul_rz(a, b));",
        "texture2d<float> t0 [[texture(0)]]",
        "sampler s0 [[sampler(0)]]",
        "float4 t = t0.sample(s0, float2(smac_f(r4), smac_f(r5)));",
        "r3 = smac_u(t.w);",
        "out.c0 = float4(smac_f(r0), smac_f(r1), smac_f(r2), smac_f(r3));",
        "float4 c0 [[color(0)]];",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
}

#[test]
fn loop_uses_the_dispatcher() {
    let t = translated(Stage::Vertex, &vertex_loop());
    for text in [
        "uint smac_pc = 0x80u;",
        "switch (smac_pc)",
        "case 0xb0u: {",
        "r0 = uint(ulong(r0) + ulong(r1) + ulong(0u));",
        "bool c = (r2 > r0);",
        "p0 = (c && acc);",
        "if (p0) {",
        "smac_pc = 0xb0u; continue;",
        "smac_pc = 0xe0u; continue;",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
}

#[test]
fn memory_bindings() {
    let t = translated(Stage::Vertex, &vertex_memory());
    assert_eq!(t.constant_buffers, [0, 3]);
    // The 64-bit load of cb0 at 0x40 may hold a global memory pointer.
    assert_eq!(t.global_pointers, [(0, 0x40)]);
    assert_eq!(t.global_memory_buffer, Some(2));
    assert_eq!(t.buffer_slots, 3);
    for text in [
        "constant uint* cb0 [[buffer(0)]]",
        "constant uint* cb3 [[buffer(1)]]",
        "constant ulong4* smac_global [[buffer(2)]]",
        "uint w0 = cb0[(address >> 2) + 0u];",
        "smac_load_global(smac_global, address + 0ul)",
        "float b = smac_f(cb3[8]);",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
}

#[test]
fn many_operations() {
    let t = translated(Stage::Pixel, &pixel_many_operations());
    assert_eq!(t.outputs, [Output::Color(0), Output::Depth]);
    assert_eq!(t.constant_buffers, [1]);
    for text in [
        "float4 v0 [[user(locn0), flat]];",
        "r1 = smac_u(in.v0[0]);",
        "bool c = (smac_f(r1) < smac_f(r2));",
        "r3 = ((((smac_f(r1) != smac_f(r2))) && true) ? 0x3f800000u : 0u);",
        "r4 = smac_u(true ? fmin(smac_f(r1), smac_f(r2)) : fmax(smac_f(r1), smac_f(r2)));",
        "r5 = smac_u(p1 ? smac_f(r1) : (-smac_f(r2)));",
        "smac_shf(r1, 0x3u, r2, /* right= */ true, /* is_signed= */ false",
        "r7 = smac_prmt(r1, 0x3210u, r2);",
        "uint v = (a & b);",
        "p2 = v != 0u;",
        "ulong v = (ulong(r1) * ulong(r2)) + ((ulong(r13) << 32) | ulong(r12));",
        "r13 = smac_u(float(int(r1)));",
        "r14 = smac_f2s(floor(smac_f(r1)));",
        "r15 = smac_u(ceil(smac_f(r1)));",
        "r17 = uint(true ? min(int(r1), int(r2)) : max(int(r1), int(r2)));",
        "r18 = (!p2 ? r1 : r2);",
        "ulong v = ulong((r1 << 2)) + ulong(r2);",
        "p3 = (v >> 32) != 0ul;",
        "ulong v = ulong((r1 << 0)) + ulong(r2) + ulong(p3 ? 1u : 0u);",
        "u6 = r1;",
        "r20 = smac_u((smac_f(r1) + smac_f(u6)));",
        "r22 = 0u;",
        "r23 = 0u;",
        "uint address = (r1 + 0x10u);",
        "uint w1 = cb1[(address >> 2) + 1u];",
        "r26 = smac_u(sinpi(2.0f * smac_f(r1)));",
        "uint q0 = t0.get_width(0u);",
        "discard_fragment();",
        "out.depth = smac_f(r5);",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
}

#[test]
fn unsupported_instruction_names_opcode_and_offset() {
    let header = HeaderBuilder::new(1).field(428, 4, 0xf);
    // 0x80 MOV, 0x90 an opcode that the decoder does not know.
    let bytes = program(header, &[mov_imm(0, 0), Builder::new(0x3e0)]);
    let error = translate(Stage::Vertex, &bytes).unwrap_err();
    let ShaderError::Unsupported {
        offset,
        opcode,
        what,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!((offset, opcode), (0x90, 0x3e0));
    // The low bits of the instruction hold the opcode.
    assert!(what.starts_with("unknown opcode, instruction "), "{what}");
    assert!(what.ends_with("3e0"), "{what}");
}

#[test]
fn stage_must_match_the_header() {
    let error = translate(Stage::Pixel, &vertex_passthrough()).unwrap_err();
    assert!(matches!(error, ShaderError::Header(_)), "{error}");
}

#[test]
fn ipa_of_an_unmapped_input_is_an_error() {
    let header = HeaderBuilder::new(5).field(576, 4, 0xf);
    let error = translate(Stage::Pixel, &program(header, &[ipa(0, 0x90)])).unwrap_err();
    assert!(error.to_string().contains("does not map"), "{error}");
}

#[test]
fn gathers_offsets_and_the_new_memory_forms() {
    let t = translated(Stage::Pixel, &pixel_gather());
    for text in [
        "t0.gather(s0, float2(smac_f(r4), smac_f(r5)), int2((int(r7 << 24) >> 24), (int(r7 << 16) >> 24)), component::y)",
        "t0.sample(s0, float2(smac_f(r4), smac_f(r5)), int2((int(r7 << 28) >> 28), (int(r7 << 24) >> 28)))",
        "smac_load_global(smac_global, address + 0ul)",
        "cb3[(address >> 2) + 0u]",
        "bool c = ((r4) == (r5) ? p0 : (r4 < r5));",
        "t0.gather(s0, float2(smac_f(r4), smac_f(r5)), int2(0), component::x)",
        "uint i = (p0 ? 4u : 0u) | (p1 ? 2u : 0u) | (false ? 1u : 0u);",
        "p2 = ((128u >> i) & 1u) != 0u;",
        "r18 = uint(int(r4 << 24u) >> 24u);",
        "float4 t = t1.sample(s1, float2(smac_f(r4), smac_f(r5)));",
        "float4 t = t0.read(uint2(r4, r5), 0u);",
        "r28 = (r4 * r5 + ~r6 + (p0 ? 1u : 0u));",
        "uint v = quad_shuffle(r4, ushort(ok ? j : lane));",
        "half2 h = (half2(as_type<half2>(r4).x) + as_type<half2>(r5));",
        "r32 = as_type<uint>(h);",
        "half2 h = fma(as_type<half2>(r4), as_type<half2>(r5), as_type<half2>(0x3c003c00u));",
        "p0 = ((r4 >> 8u) & 1u) != 0u;",
        "p1 = ((r4 >> 9u) & 1u) != 0u;",
        "r34 = smac_u(float(((r4 << 16u) >> 24u)));",
        "(smac_front_facing ? 0xffffffffu : 0u)",
        "uint op = (27u >> ((3u - smac_quad_lane) * 2u)) & 3u;",
        "uint smac_quad_lane [[thread_index_in_quadgroup]]",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
}

#[test]
fn constant_buffer_extents_end_at_the_last_word_read() {
    // ULDC.64 of c[0][0x40] and an FFMA operand c[3][0x20].
    let t = translated(Stage::Vertex, &vertex_memory());
    assert_eq!(t.constant_buffers, [0, 3]);
    assert_eq!(t.constant_buffer_extents, [Some(0x48), Some(0x24)]);
}

#[test]
fn uniform_registers_are_declared() {
    let t = translated(Stage::Vertex, &vertex_memory());
    assert!(t.msl.contains("uint u4 = 0u, u5 = 0u;"), "{}", t.msl);
    // URZ reads as zero and is never declared.
    assert!(!t.msl.contains(&format!("u{URZ} ")), "{}", t.msl);
}

/// Whether the Metal compiler runs on this machine.
fn metal_compiler() -> bool {
    Command::new("xcrun")
        .args(["-sdk", "macosx", "metal", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Compiles MSL source with the Metal compiler; gives its error output on
/// failure.
fn compile_msl(source: &str) -> Result<(), String> {
    let mut child = Command::new("xcrun")
        .args([
            "-sdk",
            "macosx",
            "metal",
            "-c",
            "-x",
            "metal",
            "-fno-fast-math",
            "-o",
            "/dev/null",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(source.as_bytes())
        .map_err(|e| e.to_string())?;
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// The vertex stage negates clip-space y when function constant 1 says
/// so, for a guest viewport with y down; the pixel stage does not.
#[test]
fn the_vertex_stage_can_flip_y() {
    let vertex = translated(Stage::Vertex, &vertex_passthrough());
    assert!(
        vertex
            .msl
            .contains("constant bool smac_flip_y [[function_constant(1)]];")
    );
    assert!(
        vertex
            .msl
            .contains("if (smac_y_fix) {\n        out.position.y = -out.position.y;\n    }")
    );
    let pixel = translated(Stage::Pixel, &pixel_texture());
    assert!(!pixel.msl.contains("out.position.y = -out.position.y"));
}

#[test]
fn generated_msl_compiles_with_the_metal_compiler() {
    if !metal_compiler() {
        eprintln!("skipped: `xcrun -sdk macosx metal` is not available");
        return;
    }
    for (stage, program) in [
        (Stage::Vertex, vertex_passthrough()),
        (Stage::Pixel, pixel_texture()),
        (Stage::Vertex, vertex_loop()),
        (Stage::Vertex, vertex_memory()),
        (Stage::Pixel, pixel_many_operations()),
        (Stage::Pixel, pixel_gather()),
    ] {
        let t = translated(stage, &program);
        if let Err(error) = compile_msl(&t.msl) {
            panic!("{error}\n{}", t.msl);
        }
    }
}

/// A vertex program with a subroutine: 0x80 MOV R10, 0x30 (the return
/// point 0xb0, from the code start at 0x80); 0x90 CALL 0xc0; 0xa0 MOV R1,
/// 1 (not reached); 0xb0 AST R0..R3; 0xc0 MOV R0, 0; 0xd0 MOV R2, 0; 0xe0
/// MOV R3, 1.0; 0xf0 RET R10; 0x100 EXIT.
fn vertex_call() -> Vec<u8> {
    let header = HeaderBuilder::new(1).field(428, 4, 0xf);
    let call = |offset: i64, target: i64| {
        Builder::new(0x944)
            .set(32, 82, ((target - offset - 16) as u64) & ((1 << 50) - 1))
            .bit(86, true)
            .set(87, 90, 7)
    };
    let ret = |offset: i64, reg: u8| {
        Builder::new(0x950)
            .set(24, 32, u64::from(reg))
            .set(32, 82, ((0x80 - offset - 16) as u64) & ((1 << 50) - 1))
            .bit(86, true)
            .set(87, 90, 7)
    };
    program(
        header,
        &[
            mov_imm(10, 0x30),
            call(0x90, 0xc0),
            mov_imm(1, 1),
            ast(0, 0x70, 4),
            mov_imm(0, 0),
            mov_imm(2, 0),
            mov_imm(3, 0x3f80_0000),
            ret(0xf0, 10),
        ],
    )
}

#[test]
fn calls_and_returns_branch_through_the_program_counter() {
    let t = translated(Stage::Vertex, &vertex_call());
    for text in [
        "smac_pc = 0xc0u; continue;",
        "smac_pc = uint(int(r10) + 128); continue;",
    ] {
        assert!(t.msl.contains(text), "missing {text:?} in\n{}", t.msl);
    }
    if metal_compiler()
        && let Err(error) = compile_msl(&t.msl)
    {
        panic!("{error}\n{}", t.msl);
    }
}

/// A renderer may declare integer attributes as integer vectors, and
/// read scaled ones as floats: the MSL still compiles, because `smac_u`
/// takes integer vectors as their bits.
#[test]
fn integer_attribute_declarations_compile() {
    if !metal_compiler() {
        eprintln!("skipped: `xcrun -sdk macosx metal` is not available");
        return;
    }
    let t = translated(Stage::Vertex, &vertex_passthrough());
    let msl = t
        .msl
        .replace("float4 a0 [[attribute(0)]];", "uint4 a0 [[attribute(0)]];")
        .replace("float4 a1 [[attribute(1)]];", "int4 a1 [[attribute(1)]];")
        .replace("in.a1[", "float4(in.a1)[");
    assert_ne!(msl, t.msl);
    if let Err(error) = compile_msl(&msl) {
        panic!("{error}\n{msl}");
    }
}

/// A development aid: translates every program in the folder that
/// `SMAC_SHADER_DIR` names (files `stage1-*.bin` are vertex programs,
/// `stage5-*.bin` pixel programs, as `SMAC_GPU_CAPTURE` saves them) and
/// prints the result. With `SMAC_SHADER_OUT`, it writes the MSL of each
/// program there and compiles it with the Metal compiler. Run it with
/// `cargo test --lib translate_folder -- --ignored --nocapture`.
#[test]
#[ignore = "needs SMAC_SHADER_DIR"]
fn translate_folder() {
    let folder = std::env::var("SMAC_SHADER_DIR").expect("SMAC_SHADER_DIR");
    let out = std::env::var("SMAC_SHADER_OUT").ok();
    let mut paths: Vec<_> = std::fs::read_dir(folder)
        .expect("a folder")
        .map(|e| e.expect("an entry").path())
        .collect();
    paths.sort();
    let (mut programs, mut translated, mut compiled) = (0, 0, 0);
    for path in &paths {
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let stage = if name.starts_with("stage1-") {
            Stage::Vertex
        } else if name.starts_with("stage5-") {
            Stage::Pixel
        } else {
            continue;
        };
        programs += 1;
        let bytes = std::fs::read(path).expect("a program");
        match translate(stage, &bytes) {
            Ok(t) => {
                translated += 1;
                if let Some(out) = &out {
                    let file = std::path::Path::new(out).join(format!("{name}.metal"));
                    std::fs::write(&file, &t.msl).expect("written");
                    match compile_msl(&t.msl) {
                        Ok(()) => compiled += 1,
                        Err(error) => println!("{name}: the Metal compiler fails:\n{error}"),
                    }
                }
            }
            Err(error) => println!("{name}: {error}"),
        }
    }
    println!("{translated} of {programs} programs translate; {compiled} compile");
}

/// A development aid: prints the decoded instructions of the program in the
/// file that `SMAC_SHADER_FILE` names, up to the first that the decoder
/// refuses. Run it with `cargo test --lib decode_file -- --ignored
/// --nocapture`.
#[test]
#[ignore = "needs SMAC_SHADER_FILE"]
fn decode_file() {
    let path = std::env::var("SMAC_SHADER_FILE").expect("SMAC_SHADER_FILE");
    let bytes = std::fs::read(path).expect("a program");
    let mut offset = 0x80;
    while let Some(instr) = bytes.get(offset..offset + 16) {
        match super::decode::decode(instr.try_into().expect("16 bytes"), offset as u32) {
            Ok(instr) => println!("{offset:#06x} {:?} {:?}", instr.guard, instr.op),
            Err(error) => {
                println!("{offset:#06x} {error}");
                break;
            }
        }
        offset += 16;
    }
}
