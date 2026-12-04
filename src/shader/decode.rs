// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Decoding of Volta to Ampere (SM70 to SM86) instructions into typed
//! operations.
//!
//! The field positions come from Mesa NAK, `src/nouveau/compiler/nak/
//! sm70_encode.rs` (MIT): the generic helpers (`set_opcode`, `set_pred`,
//! `set_dst`, `encode_alu_base`, `set_src_cb`, lines 45 to 330 and 491 to
//! 760) and one `impl SM70Op for OpX` per operation, from line 845. A
//! comment at each decoder names its function. Four opcodes that NAK does
//! not emit are documented by Lichii (`src/shader_recompiler/frontend/
//! ampere/lower_to_maxwell.h`): I2FP, FSEL, BRX and DEPBAR.
//!
//! The decoder is strict: each decoder reads the fields that it knows, and
//! an instruction with any other operation bit set is an error that names
//! the opcode, the program offset and the bits. An instruction is never
//! translated with a modifier that the decoder does not understand.

use super::ShaderError;
use super::word::Word;

/// The zero register RZ (NAK `zero_reg`: GPR 255).
pub const RZ: u8 = 255;
/// The zero uniform register URZ (NAK `zero_reg`: UGPR 63 before SM100).
pub const URZ: u8 = 63;
/// The true predicate PT (NAK `true_reg`: predicate 7).
pub const PT: u8 = 7;

/// A register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reg {
    /// A general-purpose register; `RZ` reads as zero.
    Gpr(u8),
    /// A uniform register; `URZ` reads as zero.
    Ugpr(u8),
}

impl Reg {
    /// Whether the register is RZ or URZ.
    pub fn is_zero(self) -> bool {
        matches!(self, Reg::Gpr(RZ) | Reg::Ugpr(URZ))
    }

    /// The register `n` places after this one, for an operand of several
    /// registers. A zero register stays the zero register.
    pub fn plus(self, n: u8) -> Reg {
        match self {
            Reg::Gpr(RZ) | Reg::Ugpr(URZ) => self,
            Reg::Gpr(i) => Reg::Gpr(i.saturating_add(n)),
            Reg::Ugpr(i) => Reg::Ugpr(i.saturating_add(n).min(URZ)),
        }
    }
}

/// A constant buffer operand: the 32-bit word at byte `offset` of the
/// constant buffer `index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cbuf {
    pub index: u8,
    pub offset: u16,
}

/// The value of a source operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    Reg(Reg),
    Imm(u32),
    Cbuf(Cbuf),
}

/// A source operand with its modifiers. For a float operation `neg`
/// negates and `abs` takes the absolute value first; for an integer
/// operation `neg` is the two's complement (or the bitwise not, for
/// IADD3.X).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Src {
    pub operand: Operand,
    pub neg: bool,
    pub abs: bool,
}

impl Src {
    fn plain(operand: Operand) -> Src {
        Src {
            operand,
            neg: false,
            abs: false,
        }
    }

    /// A register source without modifiers.
    pub fn reg(reg: Reg) -> Src {
        Src::plain(Operand::Reg(reg))
    }
}

/// A predicate source or destination: predicate `index` (PT = 7 is true),
/// inverted if `not`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pred {
    pub index: u8,
    pub uniform: bool,
    pub not: bool,
}

impl Pred {
    /// The true predicate.
    pub const TRUE: Pred = Pred {
        index: PT,
        uniform: false,
        not: false,
    };

    /// Whether the predicate is always true.
    pub fn is_true(self) -> bool {
        self.index == PT && !self.not
    }

    /// Whether the predicate is always false.
    pub fn is_false(self) -> bool {
        self.index == PT && self.not
    }

    /// Whether the destination discards its value (PT).
    pub fn is_discard(self) -> bool {
        self.index == PT
    }
}

/// A float comparison (NAK `set_float_cmp_op`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatCmp {
    Lt,
    Eq,
    Le,
    Gt,
    Ne,
    Ge,
    Num,
    Nan,
    Ltu,
    Equ,
    Leu,
    Gtu,
    Neu,
    Geu,
}

/// An integer comparison (NAK `set_int_cmp_op`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntCmp {
    False,
    Lt,
    Eq,
    Le,
    Gt,
    Ne,
    Ge,
    True,
}

/// How a comparison combines with the accumulator predicate (NAK
/// `set_pred_set_op`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolOp {
    And,
    Or,
    Xor,
}

/// A multi-function unit operation (NAK `OpMuFu`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MufuOp {
    /// Cosine of an angle in turns (SM70+; Lichii lower_to_maxwell.h,
    /// MUFU: "SM70+ MUFU.COS/SIN take the angle in turns").
    Cos,
    /// Sine of an angle in turns.
    Sin,
    Exp2,
    Log2,
    Rcp,
    Rsq,
    Sqrt,
    Tanh,
}

/// A rounding to an integral value (NAK `set_rnd_mode`; for FRND and F2I
/// the modes are the integer roundings, nvdisasm `.trunc` for RZ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Round {
    NearestEven,
    Floor,
    Ceil,
    Trunc,
}

/// The size of a memory access (NAK `set_mem_type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemType {
    U8,
    I8,
    U16,
    I16,
    B32,
    B64,
    B128,
}

impl MemType {
    /// The number of 32-bit registers that the access fills.
    pub fn words(self) -> u8 {
        match self {
            MemType::B64 => 2,
            MemType::B128 => 4,
            _ => 1,
        }
    }
}

/// The data type of SHF (NAK `OpShf`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShfType {
    I64,
    U64,
    I32,
    U32,
}

/// A texture dimension (NAK `set_tex_dim`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexDim {
    D1,
    D1Array,
    D2,
    D2Array,
    D3,
    Cube,
    CubeArray,
}

impl TexDim {
    /// The number of coordinates, without the array index.
    pub fn coords(self) -> usize {
        match self {
            TexDim::D1 | TexDim::D1Array => 1,
            TexDim::D2 | TexDim::D2Array => 2,
            TexDim::D3 | TexDim::Cube | TexDim::CubeArray => 3,
        }
    }

    /// Whether the texture has layers.
    pub fn is_array(self) -> bool {
        matches!(self, TexDim::D1Array | TexDim::D2Array | TexDim::CubeArray)
    }
}

/// The operation of a half-precision `Op::Half`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfOp {
    Add,
    Mul,
    Fma,
}

/// The level of detail of a texture sample (NAK `set_tex_lod_mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LodMode {
    Auto,
    Zero,
    Bias,
    Lod,
}

/// The texture of a TEX or TXQ: the 32-bit handle in a constant buffer
/// (NAK `set_tex_cb_ref`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TexHandle {
    pub cbuf: u8,
    pub offset: u16,
}

/// The interpolation of an IPA (NAK `OpIpa`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpFreq {
    Pass,
    Constant,
}

/// A decoded operation. Destination registers are `Reg` values; a zero
/// register discards the result.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// NOP, DEPBAR, BSSY and BSYNC: no effect on the result of a thread.
    Nop,
    Fadd {
        dst: Reg,
        a: Src,
        b: Src,
        sat: bool,
        /// `.RZ`: round toward zero instead of to nearest even.
        rz: bool,
    },
    Fmul {
        dst: Reg,
        a: Src,
        b: Src,
        sat: bool,
        /// `.FMZ`: zero times anything is zero.
        fmz: bool,
        rz: bool,
        /// The result is multiplied by 2 to this power.
        scale_log2: i8,
    },
    Ffma {
        dst: Reg,
        a: Src,
        b: Src,
        c: Src,
        sat: bool,
        fmz: bool,
    },
    Fmnmx {
        dst: Reg,
        a: Src,
        b: Src,
        /// True picks the minimum, false the maximum.
        min: Pred,
    },
    Fsetp {
        dsts: [Pred; 2],
        a: Src,
        b: Src,
        cmp: FloatCmp,
        op: BoolOp,
        acc: Pred,
    },
    Fset {
        dst: Reg,
        a: Src,
        b: Src,
        cmp: FloatCmp,
        op: BoolOp,
        acc: Pred,
    },
    /// SEL and FSEL: `cond ? a : b`.
    Sel {
        dst: Reg,
        a: Src,
        b: Src,
        cond: Pred,
        float: bool,
    },
    Mufu {
        dst: Reg,
        src: Src,
        op: MufuOp,
    },
    Frnd {
        dst: Reg,
        src: Src,
        round: Round,
    },
    F2i {
        dst: Reg,
        src: Src,
        signed: bool,
        round: Round,
        /// The size of the integer: 8, 16 or 32 bits. A narrow unsigned
        /// result saturates to its range and fills the register with zeros
        /// above it.
        bits: u8,
    },
    /// I2F and I2FP, 32-bit integer to 32-bit float.
    I2f {
        dst: Reg,
        src: Src,
        signed: bool,
        /// Round toward zero instead of to nearest even.
        rz: bool,
        /// The bits of the source (8, 16 or 32) and which of them in the
        /// register.
        src_bits: u8,
        select: u8,
    },
    Mov {
        dst: Reg,
        src: Src,
    },
    Iadd3 {
        dst: Reg,
        srcs: [Src; 3],
        /// `.X`: add the carry inputs; `neg` is the bitwise not.
        x: bool,
        carry_in: [Pred; 2],
        carry_out: [Pred; 2],
    },
    Imad {
        dst: Reg,
        a: Src,
        b: Src,
        c: Src,
        signed: bool,
        /// IMAD.WIDE: a 64-bit result in `dst` and the next register.
        wide: bool,
        /// IMAD.X (bit 74): the carry predicate added, and `c.neg` a
        /// bitwise NOT of c (Lichii lower_to_maxwell.h, "IMAD.X").
        carry: Option<Pred>,
    },
    Imnmx {
        dst: Reg,
        a: Src,
        b: Src,
        min: Pred,
        signed: bool,
    },
    Iabs {
        dst: Reg,
        src: Src,
    },
    /// ISETP; with .EX (`low` set), operands that are equal give the
    /// `low` predicate instead of the comparison (NAK `OpISetP` fold).
    Isetp {
        dsts: [Pred; 2],
        a: Src,
        b: Src,
        cmp: IntCmp,
        signed: bool,
        op: BoolOp,
        acc: Pred,
        low: Option<Pred>,
    },
    /// HADD2, HMUL2 (two sources) and HFMA2 (three): operations on two
    /// halves packed in a register. Each source has its swizzle (0 both
    /// halves, 1 a 32-bit float to both, 2 H0 to both, 3 H1 to both);
    /// with `f32` the result is the low half as a 32-bit float.
    Half {
        op: HalfOp,
        dst: Reg,
        srcs: Vec<(Src, u8)>,
        sat: bool,
        f32: bool,
    },
    /// FSWZADD: for quad lane i, op i of `ops` (2 bits each, lane 0 in
    /// bits 7..6): 0 a + b, 1 a - b, 2 b - a, 3 b.
    Fswzadd {
        dst: Reg,
        a: Reg,
        b: Reg,
        ops: u8,
    },
    /// R2P: predicate i, for each bit i of `mask`, from bit i of byte
    /// `byte` of `src`.
    R2p {
        src: Reg,
        mask: u8,
        byte: u8,
    },
    /// SHFL: `src` from the lane that `mode` (0 IDX, 1 UP, 2 DOWN, 3 BFLY)
    /// picks with `lane` and the clamp and segment mask `c`;
    /// `in_bounds` is whether that lane is in the segment.
    Shfl {
        dst: Reg,
        src: Reg,
        lane: Src,
        c: Src,
        mode: u8,
        in_bounds: Pred,
    },
    /// S2R: the special register `index` (NAK `nak_private.h`, NAK_SV_*).
    S2r {
        dst: Reg,
        index: u8,
    },
    /// PLOP3: each destination is its lookup table of the three sources
    /// (bit index a * 4 + b * 2 + c, as LOP3).
    Plop3 {
        dsts: [Pred; 2],
        srcs: [Pred; 3],
        luts: [u8; 2],
    },
    /// SGXT: the low `bits` bits of `src`, sign-extended if `signed`, else
    /// zero-extended.
    Sgxt {
        dst: Reg,
        src: Reg,
        bits: u32,
        signed: bool,
    },
    Lop3 {
        dst: Reg,
        srcs: [Src; 3],
        lut: u8,
        /// Set to whether the result is not zero.
        pdst: Pred,
    },
    Shf {
        dst: Reg,
        lo: Src,
        shift: Src,
        hi: Src,
        right: bool,
        wrap: bool,
        ty: ShfType,
        high: bool,
    },
    /// LEA: `dst` = (a << shift, or with `high` the high word of
    /// (c:a) << shift) + b, with the carry `carry` (LEA.X) added and the
    /// carry out written to `overflow`. `neg` negates the shifted value
    /// (LEA) or inverts it (LEA.X), as NAK `OpLea` and `OpLeaX` fold.
    Lea {
        dst: Reg,
        a: Src,
        b: Src,
        c: Src,
        shift: u8,
        high: bool,
        neg: bool,
        carry: Option<Pred>,
        overflow: Pred,
    },
    Prmt {
        dst: Reg,
        a: Src,
        sel: Src,
        b: Src,
    },
    R2ur {
        dst: Reg,
        src: Reg,
    },
    /// CS2R of SRZ: zero in `dst` and, if `wide`, the next register.
    Cs2rZero {
        dst: Reg,
        wide: bool,
    },
    Ldc {
        dst: Reg,
        index: u8,
        offset: u16,
        base: Reg,
        ty: MemType,
    },
    Ldg {
        dst: Reg,
        base: Reg,
        base_64: bool,
        ubase: Reg,
        ubase_64: bool,
        offset: i32,
        ty: MemType,
    },
    Ald {
        dst: Reg,
        addr: u16,
        comps: u8,
        offset: Reg,
        vertex: Reg,
        output: bool,
    },
    Ast {
        src: Reg,
        addr: u16,
        comps: u8,
        offset: Reg,
        vertex: Reg,
    },
    Ipa {
        dst: Reg,
        addr: u16,
        freq: InterpFreq,
        centroid: bool,
        offset: Reg,
    },
    /// TEX, or TLD4 if `gather` is the component to gather, or TLD (a
    /// texel fetch with integer coordinates) if `fetch`. With `offset`, a
    /// register of the second vector holds texel offsets of 4 bits a
    /// coordinate (8 for TLD4; NAK `nak_nir_lower_tex.c`). With
    /// `handle_ureg`, a uniform register holds the handle, and `handle` is
    /// not used.
    Tex {
        dsts: [Reg; 2],
        srcs: [Reg; 2],
        handle: TexHandle,
        dim: TexDim,
        mask: u8,
        lod: LodMode,
        scalar: bool,
        dc: bool,
        offset: bool,
        gather: Option<u8>,
        fetch: bool,
        handle_ureg: Option<u8>,
    },
    Txq {
        dsts: [Reg; 2],
        src: Reg,
        handle: TexHandle,
        mask: u8,
    },
    Kill {
        cond: Pred,
    },
    /// A branch to the program offset `target`.
    Bra {
        target: u32,
        cond: Pred,
    },
    /// A branch to the program offset `base` plus the value of `reg`.
    Brx {
        reg: Reg,
        base: i64,
    },
    Exit {
        cond: Pred,
    },
}

/// A decoded instruction: its program offset (bytes from the start of the
/// program header), the guard predicate and the operation.
#[derive(Clone, Debug, PartialEq)]
pub struct Instr {
    pub offset: u32,
    pub opcode: u16,
    pub guard: Pred,
    pub op: Op,
}

/// The modifier bits that a source slot of an operation has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mods {
    None,
    Neg,
    NegAbs,
}

/// The source slots of an ALU operation. NAK `encode_alu_base` (lines 609
/// to 671) places the sources in three slots: A at bits 24..32 (neg 72,
/// abs 73), B at bits 32..64 (a register at 32..40 with abs 62 and neg 63,
/// a 32-bit immediate, a constant buffer, or a uniform register at 32..38
/// with bit 91), and C at bits 64..72 (abs 74, neg 75). The form in bits
/// 9..12 says what B holds and which of B and C is the second source:
/// 1 B = register; 2 B = immediate as third source; 3 B = constant buffer
/// as third source; 4 B = immediate; 5 B = constant buffer; 6 B = uniform
/// register; 7 B = uniform register as third source. In forms 2, 3 and 7
/// C holds the second source. A uniform operation (NAK `encode_ualu_base`,
/// lines 697 to 746) uses uniform registers in all slots and sets bit 91.
struct Alu {
    form: u8,
    uniform: bool,
}

impl Alu {
    fn gpr(&self, word: &mut Word, start: u32) -> Reg {
        if self.uniform {
            Reg::Ugpr(word.field(start, start + 6) as u8)
        } else {
            Reg::Gpr(word.field(start, start + 8) as u8)
        }
    }

    fn mods(word: &mut Word, src: &mut Src, mods: Mods, neg: u32, abs: u32) {
        if mods != Mods::None {
            src.neg = word.bit(neg);
        }
        if mods == Mods::NegAbs {
            src.abs = word.bit(abs);
        }
    }

    /// The destination (NAK `set_dst`, `set_udst`).
    fn dst(&self, word: &mut Word) -> Reg {
        self.gpr(word, 16)
    }

    /// Slot A (NAK `encode_alu_src0`).
    fn a(&self, word: &mut Word, mods: Mods) -> Src {
        let mut src = Src::reg(self.gpr(word, 24));
        Alu::mods(word, &mut src, mods, 72, 73);
        src
    }

    /// Slot C (NAK `encode_alu_src2`).
    fn c(&self, word: &mut Word, mods: Mods) -> Src {
        let mut src = Src::reg(self.gpr(word, 64));
        Alu::mods(word, &mut src, mods, 75, 74);
        src
    }

    /// Slot B (NAK `encode_alu_reg`, `encode_alu_ureg`, `encode_alu_imm`,
    /// `encode_alu_cb`).
    fn b(&self, word: &mut Word, mods: Mods) -> Result<Src, String> {
        let mut src = match self.form {
            1 if self.uniform => {
                if !word.bit(91) {
                    return Err("a uniform operation without bit 91".into());
                }
                Src::reg(Reg::Ugpr(word.field(32, 38) as u8))
            }
            1 => Src::reg(Reg::Gpr(word.field(32, 40) as u8)),
            2 | 4 => {
                if self.uniform && !word.bit(91) {
                    return Err("a uniform operation without bit 91".into());
                }
                return Ok(Src::plain(Operand::Imm(word.field(32, 64) as u32)));
            }
            3 | 5 if !self.uniform => {
                if word.bit(91) {
                    return Err("a bindless constant buffer operand".into());
                }
                Src::plain(Operand::Cbuf(Cbuf {
                    index: word.field(54, 59) as u8,
                    offset: word.field(38, 54) as u16,
                }))
            }
            6 | 7 if !self.uniform => {
                if !word.bit(91) {
                    return Err("a uniform register operand without bit 91".into());
                }
                Src::reg(Reg::Ugpr(word.field(32, 38) as u8))
            }
            form => return Err(format!("operand form {form}")),
        };
        Alu::mods(word, &mut src, mods, 63, 62);
        Ok(src)
    }

    /// The second and third sources of a three-source operation: B and C,
    /// or C and B in forms 2, 3 and 7.
    fn b_and_c(&self, word: &mut Word, b_mods: Mods, c_mods: Mods) -> Result<(Src, Src), String> {
        let b = self.b(word, b_mods)?;
        let c = self.c(word, c_mods);
        Ok(match self.form {
            2 | 3 | 7 => (c, b),
            _ => (b, c),
        })
    }

    /// The second source of a two-source or one-source operation, which is
    /// in slot B. NAK places it there in forms 1, 4, 5 and 6 and leaves
    /// slot C as RZ or unset; slot C is not read.
    fn second(&self, word: &mut Word, mods: Mods) -> Result<Src, String> {
        if !matches!(self.form, 1 | 4 | 5 | 6) {
            return Err(format!("operand form {}", self.form));
        }
        word.ignore(64, 72);
        self.b(word, mods)
    }
}

/// Reads a predicate source (NAK `set_pred_src`).
fn pred_src(word: &mut Word, start: u32, not_bit: u32, uniform: bool) -> Pred {
    Pred {
        index: word.field(start, start + 3) as u8,
        uniform,
        not: word.bit(not_bit),
    }
}

/// Reads a predicate destination (NAK `set_pred_dst`).
fn pred_dst(word: &mut Word, start: u32, uniform: bool) -> Pred {
    Pred {
        index: word.field(start, start + 3) as u8,
        uniform,
        not: false,
    }
}

/// Requires a field to hold `value`.
fn expect(word: &mut Word, start: u32, end: u32, value: u64, what: &str) -> Result<(), String> {
    let actual = word.field(start, end);
    if actual == value {
        Ok(())
    } else {
        Err(format!("{what} {actual:#x}"))
    }
}

fn float_cmp(value: u64) -> Result<FloatCmp, String> {
    // NAK `set_float_cmp_op`, lines 999 to 1020.
    Ok(match value {
        0x1 => FloatCmp::Lt,
        0x2 => FloatCmp::Eq,
        0x3 => FloatCmp::Le,
        0x4 => FloatCmp::Gt,
        0x5 => FloatCmp::Ne,
        0x6 => FloatCmp::Ge,
        0x7 => FloatCmp::Num,
        0x8 => FloatCmp::Nan,
        0x9 => FloatCmp::Ltu,
        0xa => FloatCmp::Equ,
        0xb => FloatCmp::Leu,
        0xc => FloatCmp::Gtu,
        0xd => FloatCmp::Neu,
        0xe => FloatCmp::Geu,
        other => return Err(format!("float comparison {other:#x}")),
    })
}

fn bool_op(value: u64) -> Result<BoolOp, String> {
    // NAK `set_pred_set_op`, lines 1022 to 1032.
    Ok(match value {
        0 => BoolOp::And,
        1 => BoolOp::Or,
        2 => BoolOp::Xor,
        other => return Err(format!("predicate operation {other}")),
    })
}

fn int_cmp(value: u64) -> IntCmp {
    // NAK `set_int_cmp_op`, lines 1034 to 1049.
    match value {
        0 => IntCmp::False,
        1 => IntCmp::Lt,
        2 => IntCmp::Eq,
        3 => IntCmp::Le,
        4 => IntCmp::Gt,
        5 => IntCmp::Ne,
        6 => IntCmp::Ge,
        _ => IntCmp::True,
    }
}

fn round(value: u64) -> Round {
    // NAK `set_rnd_mode`, lines 761 to 772.
    match value {
        0 => Round::NearestEven,
        1 => Round::Floor,
        2 => Round::Ceil,
        _ => Round::Trunc,
    }
}

fn mem_type(value: u64) -> Result<MemType, String> {
    // NAK `set_mem_type`, lines 3302 to 3316.
    Ok(match value {
        0 => MemType::U8,
        1 => MemType::I8,
        2 => MemType::U16,
        3 => MemType::I16,
        4 => MemType::B32,
        5 => MemType::B64,
        6 => MemType::B128,
        other => return Err(format!("memory type {other}")),
    })
}

/// Reads a float rounding field (NAK `set_rnd_mode`, 78..80) that must be
/// to nearest even (false) or toward zero (true), and the flush-to-zero bit
/// (80), which changes only denormal results.
fn float_round(word: &mut Word) -> Result<bool, String> {
    word.ignore(80, 81);
    match word.field(78, 80) {
        0 => Ok(false),
        3 => Ok(true),
        other => Err(format!("rounding mode {other}")),
    }
}

/// Reads the predicate input of an operation that uses it only with .X
/// (IMAD, LEA). NAK leaves it 0 (`OpIMad`, `OpLea`); other compilers
/// write !PT (Lichii lower_to_maxwell.h checks `Bits(87, 4) != 15` for
/// LOP3, the same field).
fn unused_carry(word: &mut Word) -> Result<(), String> {
    match word.field(87, 91) {
        0 | 0xf => Ok(()),
        other => Err(format!("carry input {other:#x}")),
    }
}

/// Requires the size fields of a conversion to be 32 bits (NAK `OpF2I`,
/// `OpI2F`, `OpFRnd`: destination size log2(bytes) in 75..77, source size
/// in 84..86).
fn sizes_32(word: &mut Word) -> Result<(), String> {
    expect(word, 75, 77, 2, "destination size")?;
    expect(word, 84, 86, 2, "source size")
}

/// The decoder of one ALU operation.
fn decode_alu(word: &mut Word, op9: u16, alu: &Alu) -> Result<Op, String> {
    let n = Mods::None;
    let fp = Mods::NegAbs;
    Ok(match op9 {
        // HADD2, HFMA2, HMUL2: NAK `OpHAdd2`, `OpHFma2` and `OpHMul2`, lines
        // 1315 to 1395, with the F16v2 sources of `encode_alu_base`: A at
        // 24..32 (neg 72, abs 73, swizzle 74..76), B at 32..40 (abs 62, neg
        // 63, swizzle 60..62), C at 64..72 (abs 83, neg 84, swizzle 81..83);
        // .SAT at 77, .F32 at 78, .FTZ at 80.
        0x030..=0x032 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let a_swizzle = word.field(74, 76) as u8;
            let immediate = matches!(alu.form, 2 | 4);
            let b = alu.b(word, fp)?;
            let b_swizzle = if immediate {
                0
            } else {
                word.field(60, 62) as u8
            };
            let op = match op9 {
                0x030 => HalfOp::Add,
                0x031 => HalfOp::Fma,
                _ => HalfOp::Mul,
            };
            let srcs = if op == HalfOp::Fma {
                let c = Src {
                    operand: Operand::Reg(Reg::Gpr(word.field(64, 72) as u8)),
                    abs: word.bit(83),
                    neg: word.bit(84),
                };
                let c_swizzle = word.field(81, 83) as u8;
                if matches!(alu.form, 2 | 3 | 7) {
                    vec![(a, a_swizzle), (c, c_swizzle), (b, b_swizzle)]
                } else {
                    vec![(a, a_swizzle), (b, b_swizzle), (c, c_swizzle)]
                }
            } else {
                word.ignore(64, 72);
                vec![(a, a_swizzle), (b, b_swizzle)]
            };
            let sat = word.bit(77);
            let f32 = word.bit(78);
            word.ignore(76, 77);
            expect(word, 79, 80, 0, "half-precision .RELU")?;
            word.ignore(80, 81);
            expect(word, 85, 86, 0, "half-precision .BF16_V2")?;
            Op::Half {
                op,
                dst,
                srcs,
                sat,
                f32,
            }
        }
        // MOV: NAK `OpMov`, lines 2421 to 2450 (quad lanes in 72..76).
        0x002 => {
            let dst = alu.dst(word);
            let src = alu.second(word, n)?;
            expect(word, 72, 76, 0xf, "MOV lane mask")?;
            Op::Mov { dst, src }
        }
        // UMOV: NAK `OpMov` uniform, lines 2427 to 2444 (forms 4 and 6).
        0x082 => {
            if !matches!(alu.form, 4 | 6) {
                return Err(format!("operand form {}", alu.form));
            }
            let dst = alu.dst(word);
            let src = Alu {
                form: alu.form,
                uniform: false,
            }
            .b(word, n)?;
            Op::Mov { dst, src }
        }
        // SEL, USEL: NAK `OpSel`, lines 2495 to 2531.
        0x007 | 0x087 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let b = alu.second(word, n)?;
            let cond = pred_src(word, 87, 90, alu.uniform);
            Op::Sel {
                dst,
                a,
                b,
                cond,
                float: false,
            }
        }
        // FSEL: SEL with float modifiers on both sources and the condition
        // in 87..91 (Lichii lower_to_maxwell.h, "Bitwise SEL / FSEL").
        0x008 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let b = alu.second(word, fp)?;
            let cond = pred_src(word, 87, 90, false);
            Op::Sel {
                dst,
                a,
                b,
                cond,
                float: true,
            }
        }
        // FMNMX: NAK `OpFMnMx`, lines 921 to 961.
        0x009 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let b = alu.second(word, fp)?;
            let min = pred_src(word, 87, 90, false);
            word.ignore(80, 81);
            expect(word, 81, 83, 0, "FMNMX .NAN/.XORSIGN")?;
            Op::Fmnmx { dst, a, b, min }
        }
        // FSET: NAK `OpFSet`, lines 1052 to 1087; the combine operation in
        // 74..76 as in FSETP (Lichii lower_to_maxwell.h, FSET.BF).
        0x00a => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let b = alu.second(word, fp)?;
            let op = bool_op(word.field(74, 76))?;
            let cmp = float_cmp(word.field(76, 80))?;
            word.ignore(80, 81);
            let acc = pred_src(word, 87, 90, false);
            Op::Fset {
                dst,
                a,
                b,
                cmp,
                op,
                acc,
            }
        }
        // FSETP: NAK `OpFSetP`, lines 1089 to 1130.
        0x00b => {
            let a = alu.a(word, fp);
            let b = alu.second(word, fp)?;
            word.ignore(16, 24);
            let op = bool_op(word.field(74, 76))?;
            let cmp = float_cmp(word.field(76, 80))?;
            word.ignore(80, 81);
            let dsts = [pred_dst(word, 81, false), pred_dst(word, 84, false)];
            let acc = pred_src(word, 87, 90, false);
            Op::Fsetp {
                dsts,
                a,
                b,
                cmp,
                op,
                acc,
            }
        }
        // ISETP, UISETP: NAK `OpISetP`, lines 1870 to 1925.
        0x00c | 0x08c => {
            let a = alu.a(word, n);
            let b = alu.second(word, n)?;
            word.ignore(16, 24);
            let low = pred_src(word, 68, 71, alu.uniform);
            let low = if word.bit(72) {
                Some(low)
            } else if low.is_true() {
                None
            } else {
                return Err("ISETP low comparison predicate without .EX".into());
            };
            let signed = word.bit(73);
            let op = bool_op(word.field(74, 76))?;
            let cmp = int_cmp(word.field(76, 79));
            let dsts = [
                pred_dst(word, 81, alu.uniform),
                pred_dst(word, 84, alu.uniform),
            ];
            let acc = pred_src(word, 87, 90, alu.uniform);
            Op::Isetp {
                dsts,
                a,
                b,
                cmp,
                signed,
                op,
                acc,
                low,
            }
        }
        // IADD3, UIADD3: NAK `OpIAdd3` and `OpIAdd3X`, lines 1596 to 1709.
        // Bit 74 is .X, so slot C has only the negation bit.
        0x010 | 0x090 => {
            let dst = alu.dst(word);
            let a = alu.a(word, Mods::Neg);
            let (b, c) = alu.b_and_c(word, Mods::Neg, Mods::Neg)?;
            let x = word.bit(74);
            let carry_in = [
                pred_src(word, 87, 90, alu.uniform),
                pred_src(word, 77, 80, alu.uniform),
            ];
            if !x && !(carry_in[0].is_false() && carry_in[1].is_false()) {
                return Err("IADD3 carry input without .X".into());
            }
            let carry_out = [
                pred_dst(word, 81, alu.uniform),
                pred_dst(word, 84, alu.uniform),
            ];
            Op::Iadd3 {
                dst,
                srcs: [a, b, c],
                x,
                carry_in,
                carry_out,
            }
        }
        // LEA, ULEA: NAK `OpLea`, lines 1927 to 1981 (.X is bit 74).
        0x011 | 0x091 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let (b, c) = alu.b_and_c(word, n, n)?;
            let neg = word.bit(72);
            // .X (bit 74) adds the carry predicate of 87..90 (NAK
            // `OpLeaX`, lines 1983 to 2039).
            let carry = if word.bit(74) {
                Some(pred_src(word, 87, 90, alu.uniform))
            } else {
                unused_carry(word)?;
                None
            };
            let shift = word.field(75, 80) as u8;
            let high = word.bit(80);
            let overflow = pred_dst(word, 81, alu.uniform);
            Op::Lea {
                dst,
                a,
                b,
                c,
                shift,
                high,
                neg,
                carry,
                overflow,
            }
        }
        // LOP3, ULOP3: NAK `OpLop3`, lines 2068 to 2126. With .PAND clear
        // and the predicate input !PT, the predicate output is set to
        // whether the result is not zero (Lichii lower_to_maxwell.h,
        // "LOP3.LUT, any table, optional P = (result != 0)").
        0x012 | 0x092 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let (b, c) = alu.b_and_c(word, n, n)?;
            let lut = word.field(72, 80) as u8;
            expect(word, 80, 81, 0, "LOP3 .PAND")?;
            let pdst = pred_dst(word, 81, alu.uniform);
            expect(word, 87, 91, 0xf, "LOP3 predicate input")?;
            Op::Lop3 {
                dst,
                srcs: [a, b, c],
                lut,
                pdst,
            }
        }
        // IABS: NAK `OpIAbs`, lines 1581 to 1594.
        0x013 => {
            let dst = alu.dst(word);
            let src = alu.second(word, n)?;
            word.ignore(24, 32);
            Op::Iabs { dst, src }
        }
        // PRMT, UPRMT: NAK `OpPrmt`, lines 2452 to 2493 (only the index mode).
        0x016 | 0x096 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let (sel, b) = alu.b_and_c(word, n, n)?;
            expect(word, 72, 75, 0, "PRMT mode")?;
            Op::Prmt { dst, a, sel, b }
        }
        // IMNMX: NAK `OpIMnMx`, lines 1819 to 1868.
        0x017 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let b = alu.second(word, n)?;
            let min = pred_src(word, 87, 90, false);
            let signed = word.bit(73);
            Op::Imnmx {
                dst,
                a,
                b,
                min,
                signed,
            }
        }
        // SHF, USHF: NAK `OpShf`, lines 2145 to 2191.
        0x019 | 0x099 => {
            let dst = alu.dst(word);
            let lo = alu.a(word, n);
            let (shift, hi) = alu.b_and_c(word, n, n)?;
            let ty = match word.field(73, 75) {
                0 => ShfType::I64,
                1 => ShfType::U64,
                2 => ShfType::I32,
                _ => ShfType::U32,
            };
            let wrap = word.bit(75);
            let right = word.bit(76);
            let high = word.bit(80);
            Op::Shf {
                dst,
                lo,
                shift,
                hi,
                right,
                wrap,
                ty,
                high,
            }
        }
        // FMUL: NAK `OpFMul`, lines 963 to 996 (84..87 = 4: no scaling).
        0x020 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let b = alu.second(word, fp)?;
            let fmz = word.bit(76);
            let sat = word.bit(77);
            let rz = float_round(word)?;
            // The scale in 84..87: Lichii lower_to_maxwell.h ("FMUL") maps
            // 1, 2, 3 to the Maxwell divisions by 8, 4, 2, 4 to none and
            // 5, 6, 7 to the multiplications by 2, 4, 8.
            let scale_log2 = match word.field(84, 87) {
                0 => return Err("FMUL scale 0".into()),
                field => field as i8 - 4,
            };
            Op::Fmul {
                dst,
                a,
                b,
                sat,
                fmz,
                rz,
                scale_log2,
            }
        }
        // FADD: NAK `OpFAdd`, lines 845 to 884. NAK places the second source
        // in slot B in every form (as the second source in form 1, as the
        // third in forms 2, 3 and 7, with RZ in slot C).
        0x021 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let b = alu.b(word, fp)?;
            word.ignore(64, 72);
            let sat = word.bit(77);
            let rz = float_round(word)?;
            Op::Fadd { dst, a, b, sat, rz }
        }
        // FFMA: NAK `OpFFma`, lines 886 to 919.
        0x023 => {
            let dst = alu.dst(word);
            let a = alu.a(word, fp);
            let (b, c) = alu.b_and_c(word, fp, fp)?;
            let fmz = word.bit(76);
            let sat = word.bit(77);
            if float_round(word)? {
                return Err("FFMA .RZ".into());
            }
            Op::Ffma {
                dst,
                a,
                b,
                c,
                sat,
                fmz,
            }
        }
        // IMAD, UIMAD, IMAD.WIDE: NAK `OpIMad`, `OpIMad64`, lines 1752 to
        // 1817.
        0x024 | 0x0a4 | 0x025 | 0x0a5 => {
            let dst = alu.dst(word);
            let a = alu.a(word, n);
            let (b, c) = alu.b_and_c(word, Mods::Neg, Mods::Neg)?;
            let signed = word.bit(73);
            if !pred_dst(word, 81, alu.uniform).is_discard() {
                return Err("IMAD predicate output".into());
            }
            let wide = op9 & 0xff == 0x25;
            let carry = if word.bit(74) && !wide {
                Some(pred_src(word, 87, 90, alu.uniform))
            } else {
                unused_carry(word)?;
                None
            };
            Op::Imad {
                dst,
                a,
                b,
                c,
                signed,
                wide,
                carry,
            }
        }
        // I2FP.F32.S32/U32: the I2F fields, signed in bit 74 (Lichii
        // lower_to_maxwell.h, "I2FP.F32.U32").
        0x045 | 0x106 => {
            let dst = alu.dst(word);
            let src = alu.second(word, n)?;
            word.ignore(24, 32);
            // The source size, log2 of its bytes, in 84..86, and in form 1
            // the part of the register in 60..62, in units of the source
            // size (Lichii lower_to_maxwell.h, "I2F.U16/S16 Rd, Rs(.H1)").
            let src_bits = 8u8 << word.field(84, 86);
            let select = if alu.form == 1 {
                word.field(60, 62) as u8
            } else {
                0
            };
            if src_bits > 32 || u32::from(select) * u32::from(src_bits) >= 32 {
                return Err(format!("I2F of {src_bits} bits, part {select}"));
            }
            let signed = word.bit(74);
            expect(word, 75, 77, 2, "I2F destination size")?;
            let rz = match word.field(78, 80) {
                0 => false,
                3 => true,
                other => return Err(format!("rounding mode {other}")),
            };
            Op::I2f {
                dst,
                src,
                signed,
                rz,
                src_bits,
                select,
            }
        }
        // F2I: NAK `OpF2I`, lines 2286 to 2331.
        0x105 => {
            let dst = alu.dst(word);
            let src = alu.second(word, fp)?;
            word.ignore(24, 32);
            let signed = word.bit(72);
            // The destination size, log2 of its bytes, in 75..77; Lichii
            // lower_to_maxwell.h ("F2I NTZ") lowers the 8-bit and 16-bit
            // forms to Maxwell F2I.U8 and F2I.U16.
            let bits = match word.field(75, 77) {
                0 if !signed => 8,
                1 if !signed => 16,
                2 => 32,
                other => {
                    return Err(format!("F2I destination size {other} (signed: {signed})"));
                }
            };
            expect(word, 84, 86, 2, "source size")?;
            // NTZ (bit 77; NAK writes 0): Lichii lowers F2I with and without
            // it to the same Maxwell F2I ("F2I NTZ"); both give 0 for NaN
            // here.
            word.ignore(77, 78);
            let round = round(word.field(78, 80));
            word.ignore(80, 81);
            Op::F2i {
                dst,
                src,
                signed,
                round,
                bits,
            }
        }
        // FRND: NAK `OpFRnd`, lines 2375 to 2419.
        0x107 => {
            let dst = alu.dst(word);
            let src = alu.second(word, fp)?;
            word.ignore(24, 32);
            sizes_32(word)?;
            let round = round(word.field(78, 80));
            word.ignore(80, 81);
            Op::Frnd { dst, src, round }
        }
        // MUFU: NAK `OpMuFu`, lines 1168 to 1213.
        0x108 => {
            let dst = alu.dst(word);
            let src = alu.second(word, fp)?;
            word.ignore(24, 32);
            expect(word, 73, 74, 0, "MUFU .F16")?;
            let op = match word.field(74, 80) {
                0 => MufuOp::Cos,
                1 => MufuOp::Sin,
                2 => MufuOp::Exp2,
                3 => MufuOp::Log2,
                4 => MufuOp::Rcp,
                5 => MufuOp::Rsq,
                8 => MufuOp::Sqrt,
                9 => MufuOp::Tanh,
                other => return Err(format!("MUFU operation {other}")),
            };
            Op::Mufu { dst, src, op }
        }
        _ => return Err("unknown opcode".into()),
    })
}

/// Whether the 9-bit opcode `op9` is an ALU operation that this decoder
/// knows, and whether it is uniform.
fn alu_kind(op9: u16) -> Option<bool> {
    match op9 {
        0x002 | 0x007 | 0x008 | 0x009 | 0x00a | 0x00b | 0x00c | 0x010 | 0x011 | 0x012 | 0x013
        | 0x016 | 0x017 | 0x019 | 0x020 | 0x021 | 0x023 | 0x024 | 0x025 | 0x030 | 0x031 | 0x032
        | 0x045 | 0x105 | 0x106 | 0x107 | 0x108 => Some(false),
        0x082 | 0x087 | 0x08c | 0x090 | 0x091 | 0x092 | 0x096 | 0x099 | 0x0a4 | 0x0a5 => Some(true),
        _ => None,
    }
}

/// The branch target of a relative offset in word units in `start..end`,
/// from the next instruction (NAK `get_rel_offset`, lines 4090 to 4099:
/// the offset counts 32-bit words from the end of the instruction).
fn rel_target(word: &mut Word, offset: u32, start: u32, end: u32) -> Result<u32, String> {
    let words = word.signed_field(start, end);
    let target = i64::from(offset) + 16 + words * 4;
    u32::try_from(target).map_err(|_| format!("branch target {target:#x}"))
}

/// Decodes a fixed-opcode (non-ALU) operation.
fn decode_other(word: &mut Word, opcode: u16, offset: u32) -> Result<Option<Op>, String> {
    let dst = |word: &mut Word| Reg::Gpr(word.field(16, 24) as u8);
    let gpr = |word: &mut Word, start: u32| Reg::Gpr(word.field(start, start + 8) as u8);
    Ok(Some(match opcode {
        // NOP: NAK `OpNop`, line 4381. DEPBAR waits for scoreboards (Lichii
        // lower_to_maxwell.h, "DEPBAR.LE SBn, count"); a thread sees its own
        // results in order, so both have no effect here.
        0x918 | 0x91a => {
            word.ignore(16, 105);
            Op::Nop
        }
        // SHFL: NAK `OpShfl`, lines 2562 to 2620: the lane at 53..58
        // (0x989, 0xf89) or a register at 32..40 (0x389, 0x589), the mask
        // at 40..53 (0x589, 0xf89) or a register at 64..72 (0x389, 0x989),
        // the mode at 58..60 and the in-bounds predicate at 81..84.
        0x389 | 0x589 | 0x989 | 0xf89 => {
            let dst = dst(word);
            let src = gpr(word, 24);
            let register = |word: &mut Word, start: u32| Src::plain(Operand::Reg(gpr(word, start)));
            let lane = if matches!(opcode, 0x989 | 0xf89) {
                Src::plain(Operand::Imm(word.field(53, 58) as u32))
            } else {
                register(word, 32)
            };
            let c = if matches!(opcode, 0x589 | 0xf89) {
                Src::plain(Operand::Imm(word.field(40, 53) as u32))
            } else {
                register(word, 64)
            };
            let mode = word.field(58, 60) as u8;
            let in_bounds = pred_dst(word, 81, false);
            Op::Shfl {
                dst,
                src,
                lane,
                c,
                mode,
                in_bounds,
            }
        }
        // FSWZADD: NAK `OpFSwzAdd`, lines 1132 to 1165 (A at 24..32, B at
        // 64..72, the lane ops at 32..40); .NDV at 77 and the rounding and
        // FTZ at 78..81 do not change the sum here.
        0x822 => {
            let dst = dst(word);
            let a = gpr(word, 24);
            let b = gpr(word, 64);
            let ops = word.field(32, 40) as u8;
            word.ignore(77, 81);
            Op::Fswzadd { dst, a, b, ops }
        }
        // R2P with an immediate mask: Lichii lower_to_maxwell.h ("R2P PR,
        // register, immediate mask, byte select (76-77)").
        0x804 => {
            let src = gpr(word, 24);
            let mask = word.field(32, 64);
            if mask > 0x7f {
                return Err(format!("R2P mask {mask:#x}"));
            }
            Op::R2p {
                src,
                mask: mask as u8,
                byte: word.field(76, 78) as u8,
            }
        }
        // S2R: NAK `OpS2R`, lines 4408 to 4423 (the register at 72..80).
        0x919 => Op::S2r {
            dst: dst(word),
            index: word.field(72, 80) as u8,
        },
        // PLOP3: NAK `OpPLop3`, lines 2640 to 2690: sources at 87..90,
        // 77..80 and 68..71 (a uniform predicate if bit 67), the tables at
        // 64..67 with 72..77 and at 16..24, destinations at 81 and 84.
        0x81c => {
            let third = if word.bit(67) {
                pred_src(word, 68, 71, true)
            } else {
                pred_src(word, 68, 71, false)
            };
            let srcs = [
                pred_src(word, 87, 90, false),
                pred_src(word, 77, 80, false),
                third,
            ];
            let low = word.field(64, 67) as u8;
            let high = word.field(72, 77) as u8;
            Op::Plop3 {
                dsts: [pred_dst(word, 81, false), pred_dst(word, 84, false)],
                srcs,
                luts: [low | high << 3, word.field(16, 24) as u8],
            }
        }
        // SGXT with an immediate bit count: Lichii lower_to_maxwell.h ("sign
        // extend", case 0x81a) makes it a Maxwell BFE from bit 0 with the
        // count of 32..64, signed if bit 73.
        0x81a => {
            let dst = dst(word);
            let src = gpr(word, 24);
            let bits = word.field(32, 64) as u32;
            let signed = word.bit(73);
            Op::Sgxt {
                dst,
                src,
                bits,
                signed,
            }
        }
        // BSSY: NAK `OpBSSy`, lines 4169 to 4181. BSYNC: NAK `OpBSync`,
        // lines 4183 to 4193. They manage warp reconvergence, which does not
        // change the result of a thread.
        0x945 => {
            word.ignore(16, 20);
            word.ignore(34, 64);
            word.ignore(87, 91);
            Op::Nop
        }
        0x941 => {
            word.ignore(16, 20);
            word.ignore(87, 91);
            Op::Nop
        }
        // BRA: NAK `OpBra`, lines 4195 to 4220 (bit 32 is .U).
        0x947 => {
            expect(word, 32, 33, 0, "BRA .U")?;
            let target = rel_target(word, offset, 34, 82)?;
            let cond = pred_src(word, 87, 90, false);
            Op::Bra { target, cond }
        }
        // BRX: the register in 24..32 plus a byte offset from the next
        // instruction in 32..82 (Lichii lower_to_maxwell.h, "Captured BRX /
        // BRXU"), with the condition in 87..91.
        0x949 => {
            let reg = gpr(word, 24);
            let rel = word.signed_field(32, 82);
            let cond = pred_src(word, 87, 90, false);
            if !cond.is_true() {
                return Err("BRX condition".into());
            }
            Op::Brx {
                reg,
                base: i64::from(offset) + 16 + rel,
            }
        }
        // CALL.REL.NOINC: the program keeps the return offset in a register
        // that RET reads, so the call is a branch to the byte offset in
        // 32..82 from the next instruction (Lichii lower_to_maxwell.h,
        // "CALL.REL.NOINC with R55 holding the return PC"); .NOINC at 86.
        0x944 => {
            let rel = word.signed_field(32, 82);
            word.ignore(86, 87);
            let cond = pred_src(word, 87, 90, false);
            let target = u32::try_from(i64::from(offset) + 16 + rel)
                .map_err(|_| format!("CALL target {rel:#x}"))?;
            Op::Bra { target, cond }
        }
        // RET.REL.NODEC: a branch to the register in 24..32 plus the byte
        // offset in 32..82 from the next instruction (Lichii, "RET.REL.NODEC
        // epilogue restoring the call link"); BRXU: as BRX, with the
        // uniform register in 24..30 ("Captured BRX / BRXU").
        0x950 | 0x958 => {
            let reg = if opcode == 0x958 {
                Reg::Ugpr(word.field(24, 30) as u8)
            } else {
                gpr(word, 24)
            };
            let rel = word.signed_field(32, 82);
            word.ignore(86, 87);
            let cond = pred_src(word, 87, 90, false);
            if !cond.is_true() {
                return Err("RET or BRXU condition".into());
            }
            Op::Brx {
                reg,
                base: i64::from(offset) + 16 + rel,
            }
        }
        // EXIT: NAK `OpExit`, lines 4222 to 4236.
        0x94d => {
            expect(word, 84, 86, 0, "EXIT mode")?;
            let cond = pred_src(word, 87, 90, false);
            Op::Exit { cond }
        }
        // KILL: NAK `OpKill`, lines 4364 to 4373.
        0x95b => Op::Kill {
            cond: pred_src(word, 87, 90, false),
        },
        // CS2R of SRZ (index 255, .64) writes zero to two registers (Lichii
        // lower_to_maxwell.h, "CS2R SRZ"); NAK `OpCS2R`, lines 4277 to 4288.
        0x805 => {
            let dst = dst(word);
            expect(word, 72, 80, 0xff, "CS2R system register")?;
            let wide = word.bit(80);
            Op::Cs2rZero { dst, wide }
        }
        // R2UR: NAK `OpR2UR`, lines 2692 to 2707.
        0x3c2 => {
            let dst = Reg::Ugpr(word.field(16, 22) as u8);
            let src = gpr(word, 24);
            if !pred_dst(word, 81, false).is_discard() {
                return Err("R2UR predicate output".into());
            }
            Op::R2ur { dst, src }
        }
        // LDC: NAK `OpLdc`, lines 3509 to 3597 (bound, mode in 78..80).
        0xb82 => {
            let dst = dst(word);
            let base = gpr(word, 24);
            let offset = word.field(38, 54) as u16;
            let index = word.field(54, 59) as u8;
            let ty = mem_type(word.field(73, 76))?;
            expect(word, 78, 80, 0, "LDC mode")?;
            expect(word, 91, 92, 0, "LDC bindless")?;
            Op::Ldc {
                dst,
                index,
                offset,
                base,
                ty,
            }
        }
        // ULDC: NAK `OpLdc` uniform before SM100, lines 3522 to 3533.
        0xab9 => {
            let dst = Reg::Ugpr(word.field(16, 22) as u8);
            let offset = word.field(38, 54) as u16;
            let index = word.field(54, 59) as u8;
            let ty = mem_type(word.field(73, 76))?;
            expect(word, 91, 92, 0, "ULDC bindless")?;
            Op::Ldc {
                dst,
                index,
                offset,
                base: Reg::Gpr(RZ),
                ty,
            }
        }
        // ULDC with a uniform index register (24..30): the fields of
        // Lichii lower_to_maxwell.h ("ULDC, direct or indexed"), with bit
        // 91 set.
        0xabb => {
            let dst = Reg::Ugpr(word.field(16, 22) as u8);
            let base = Reg::Ugpr(word.field(24, 30) as u8);
            let offset = word.field(38, 54) as u16;
            let index = word.field(54, 59) as u8;
            let ty = mem_type(word.field(73, 76))?;
            expect(word, 91, 92, 1, "indexed ULDC mode")?;
            Op::Ldc {
                dst,
                index,
                offset,
                base,
                ty,
            }
        }
        // LD of global memory with a register address only: NAK `OpLd`
        // before SM73, with .E (a 64-bit address) at bit 72.
        0x381 => {
            let dst = dst(word);
            let base = gpr(word, 24);
            let base_64 = word.bit(72);
            let offset = word.signed_field(40, 64) as i32;
            let ty = mem_type(word.field(73, 76))?;
            word.ignore(77, 81);
            if !pred_dst(word, 81, false).is_discard() {
                return Err("LD predicate output".into());
            }
            word.ignore(84, 87);
            Op::Ldg {
                dst,
                base,
                base_64,
                ubase: Reg::Ugpr(URZ),
                ubase_64: false,
                offset,
                ty,
            }
        }
        // LD of global memory: NAK `OpLd`, lines 3432 to 3507. The memory
        // order (77..81) and eviction priority (84..87) do not change what
        // a thread reads.
        0x981 => {
            let dst = dst(word);
            let base = gpr(word, 24);
            let base_64 = word.bit(90);
            let ubase = Reg::Ugpr(word.field(32, 38) as u8);
            let ubase_64 = word.bit(72);
            let offset = word.signed_field(40, 64) as i32;
            // The load predicate, encoded reversed (NAK
            // `set_rev_pred_src`): 0 is PT.
            expect(word, 64, 68, 0, "LD predicate")?;
            let ty = mem_type(word.field(73, 76))?;
            word.ignore(77, 81);
            if !pred_dst(word, 81, false).is_discard() {
                return Err("LD predicate output".into());
            }
            word.ignore(84, 87);
            expect(word, 91, 92, 1, "LD uniform address mode")?;
            Op::Ldg {
                dst,
                base,
                base_64,
                ubase,
                ubase_64,
                offset,
                ty,
            }
        }
        // ALD: NAK `OpALd`, lines 3936 to 3955.
        0x321 => {
            let dst = dst(word);
            let offset = gpr(word, 24);
            let vertex = gpr(word, 32);
            let addr = word.field(40, 50) as u16;
            let comps = word.field(74, 76) as u8 + 1;
            expect(word, 76, 78, 0, "ALD .PATCH/.PHYS")?;
            let output = word.bit(79);
            Op::Ald {
                dst,
                addr,
                comps,
                offset,
                vertex,
                output,
            }
        }
        // AST: NAK `OpASt`, lines 3957 to 3976.
        0x322 => {
            let offset = gpr(word, 24);
            let src = gpr(word, 32);
            let vertex = gpr(word, 64);
            let addr = word.field(40, 50) as u16;
            let comps = word.field(74, 76) as u8 + 1;
            expect(word, 76, 78, 0, "AST .PATCH/.PHYS")?;
            Op::Ast {
                src,
                addr,
                comps,
                offset,
                vertex,
            }
        }
        // IPA: NAK `OpIpa`, lines 3978 to 4017. NAK leaves 24..32 zero.
        0x326 => {
            let dst = dst(word);
            expect(word, 24, 32, 0, "IPA field 24..32")?;
            let offset = gpr(word, 32);
            let addr = (word.field(64, 72) << 2) as u16;
            let centroid = match word.field(76, 78) {
                0 => false,
                1 => true,
                other => return Err(format!("IPA location {other}")),
            };
            let freq = match word.field(78, 80) {
                0 => InterpFreq::Pass,
                1 => InterpFreq::Constant,
                other => return Err(format!("IPA frequency {other}")),
            };
            if !pred_dst(word, 81, false).is_discard() {
                return Err("IPA predicate output".into());
            }
            Op::Ipa {
                dst,
                addr,
                freq,
                centroid,
                offset,
            }
        }
        // TEX with a handle in a constant buffer: NAK `OpTex`, lines 2891 to
        // 2958, and the helpers `set_tex_cb_ref`, `set_tex_dim`,
        // `set_tex_lod_mode`, lines 2742 to 2782.
        // 0xf60: the handle in the uniform register of 40..46 (Lichii
        // lower_to_maxwell.h, "TEX; 0xf60: handle in a uniform register").
        0xb60 | 0xf60 => {
            let dst0 = dst(word);
            let srcs = [gpr(word, 24), gpr(word, 32)];
            let (handle, handle_ureg) = if opcode == 0xf60 {
                let ureg = word.field(40, 46) as u8;
                expect(word, 46, 59, 0, "TEX uniform handle mode")?;
                // Bit 91 marks the uniform register operand.
                word.ignore(91, 92);
                (TexHandle { offset: 0, cbuf: 0 }, Some(ureg))
            } else {
                let handle = TexHandle {
                    offset: (word.field(40, 54) * 4) as u16,
                    cbuf: word.field(54, 59) as u8,
                };
                (handle, None)
            };
            let scalar = word.bit(60);
            let dim = match word.field(61, 64) {
                0 => TexDim::D1,
                1 => TexDim::D2,
                2 => TexDim::D3,
                3 => TexDim::Cube,
                4 => TexDim::D1Array,
                5 => TexDim::D2Array,
                7 => TexDim::CubeArray,
                other => return Err(format!("texture dimension {other}")),
            };
            let dst1 = gpr(word, 64);
            let mask = word.field(72, 76) as u8;
            let offset = word.bit(76);
            word.ignore(77, 78);
            let dc = word.bit(78);
            if !pred_dst(word, 81, false).is_discard() {
                return Err("TEX sparse predicate".into());
            }
            word.ignore(84, 87);
            let lod = match word.field(87, 90) {
                0 => LodMode::Auto,
                1 => LodMode::Zero,
                2 => LodMode::Bias,
                3 => LodMode::Lod,
                other => return Err(format!("TEX level-of-detail mode {other}")),
            };
            word.ignore(90, 91);
            Op::Tex {
                dsts: [dst0, dst1],
                srcs,
                handle,
                dim,
                mask,
                lod,
                scalar,
                dc,
                offset,
                gather: None,
                fetch: false,
                handle_ureg,
            }
        }
        // TLD with a handle in a constant buffer: NAK `OpTld`, lines 2960
        // to 3035: the fields of TEX, with the level mode in 87..90 (1
        // zero, 3 explicit) and multisampling at bit 78.
        0xb66 => {
            let dst0 = dst(word);
            let srcs = [gpr(word, 24), gpr(word, 32)];
            let handle = TexHandle {
                offset: (word.field(40, 54) * 4) as u16,
                cbuf: word.field(54, 59) as u8,
            };
            let scalar = word.bit(60);
            let dim = match word.field(61, 64) {
                0 => TexDim::D1,
                1 => TexDim::D2,
                2 => TexDim::D3,
                4 => TexDim::D1Array,
                5 => TexDim::D2Array,
                other => return Err(format!("TLD texture dimension {other}")),
            };
            let dst1 = gpr(word, 64);
            let mask = word.field(72, 76) as u8;
            let offset = word.bit(76);
            word.ignore(77, 78);
            if word.bit(78) {
                return Err("TLD of a multisampled texture".into());
            }
            if !pred_dst(word, 81, false).is_discard() {
                return Err("TLD sparse predicate".into());
            }
            word.ignore(84, 87);
            let lod = match word.field(87, 90) {
                1 => LodMode::Zero,
                3 => LodMode::Lod,
                other => return Err(format!("TLD level mode {other}")),
            };
            word.ignore(90, 91);
            Op::Tex {
                dsts: [dst0, dst1],
                srcs,
                handle,
                dim,
                mask,
                lod,
                scalar,
                dc: false,
                offset,
                gather: None,
                fetch: true,
                handle_ureg: None,
            }
        }
        // TLD4 with a handle in a constant buffer: NAK `OpTld4`, lines 3037
        // to 3093: the fields of TEX, with the offset mode in 76..78 (1
        // AOFFI, 2 per pixel) and the component in 87..89.
        0xb63 => {
            let dst0 = dst(word);
            let srcs = [gpr(word, 24), gpr(word, 32)];
            let handle = TexHandle {
                offset: (word.field(40, 54) * 4) as u16,
                cbuf: word.field(54, 59) as u8,
            };
            let scalar = word.bit(60);
            let dim = match word.field(61, 64) {
                1 => TexDim::D2,
                3 => TexDim::Cube,
                5 => TexDim::D2Array,
                7 => TexDim::CubeArray,
                other => return Err(format!("TLD4 texture dimension {other}")),
            };
            let dst1 = gpr(word, 64);
            let mask = word.field(72, 76) as u8;
            let offset = match word.field(76, 78) {
                0 => false,
                1 => true,
                other => return Err(format!("TLD4 offset mode {other}")),
            };
            let dc = word.bit(78);
            if !pred_dst(word, 81, false).is_discard() {
                return Err("TLD4 sparse predicate".into());
            }
            word.ignore(84, 87);
            let component = word.field(87, 89) as u8;
            word.ignore(90, 91);
            Op::Tex {
                dsts: [dst0, dst1],
                srcs,
                handle,
                dim,
                mask,
                lod: LodMode::Zero,
                scalar,
                dc,
                offset,
                gather: Some(component),
                fetch: false,
                handle_ureg: None,
            }
        }
        // TXQ with a handle in a constant buffer: NAK `OpTxq`, lines 3202
        // to 3246 (only the dimension query).
        0xb6f => {
            let dst0 = dst(word);
            let src = gpr(word, 24);
            let handle = TexHandle {
                offset: (word.field(40, 54) * 4) as u16,
                cbuf: word.field(54, 59) as u8,
            };
            expect(word, 62, 64, 0, "TXQ query")?;
            let dst1 = gpr(word, 64);
            let mask = word.field(72, 76) as u8;
            word.ignore(90, 91);
            Op::Txq {
                dsts: [dst0, dst1],
                src,
                handle,
                mask,
            }
        }
        _ => return Ok(None),
    }))
}

/// Decodes the instruction `bytes` at the program offset `offset`.
pub fn decode(bytes: [u8; 16], offset: u32) -> Result<Instr, ShaderError> {
    let mut word = Word::new(bytes);
    let opcode = word.field(0, 12) as u16;
    let error = |what: String| ShaderError::Unsupported {
        offset,
        opcode,
        what,
    };
    // The guard predicate: NAK `set_pred`, lines 275 to 286.
    let guard = pred_src(&mut word, 12, 15, false);
    let op = match decode_other(&mut word, opcode, offset).map_err(error)? {
        Some(op) => op,
        None => {
            let op9 = opcode & 0x1ff;
            let form = (opcode >> 9) as u8;
            let Some(uniform) = alu_kind(op9) else {
                // The 128 bits help to find the instruction in a reference.
                return Err(error(format!(
                    "unknown opcode, instruction {:032x}",
                    u128::from_le_bytes(bytes)
                )));
            };
            decode_alu(&mut word, op9, &Alu { form, uniform }).map_err(error)?
        }
    };
    let unread = word.unread();
    if unread != 0 {
        return Err(error(format!("unknown bits {unread:#x}")));
    }
    Ok(Instr {
        offset,
        opcode,
        guard,
        op,
    })
}

#[cfg(test)]
mod tests {
    use super::super::word::tests::Builder;
    use super::*;

    fn decode_word(word: Builder) -> Result<Instr, ShaderError> {
        decode(word.bytes(), 0x80)
    }

    fn op(word: Builder) -> Op {
        decode_word(word).expect("decodes").op
    }

    /// An ALU word: 9-bit opcode in 0..9, form in 9..12, destination in
    /// 16..24 and slot A in 24..32 (NAK `encode_alu_base`).
    fn alu(op9: u16, form: u16, dst: u8, a: u8) -> Builder {
        Builder::new(op9 | (form << 9))
            .set(16, 24, u64::from(dst))
            .set(24, 32, u64::from(a))
    }

    fn reg(i: u8) -> Src {
        Src::reg(Reg::Gpr(i))
    }

    #[test]
    fn ffma_register_form() {
        // FFMA R1, -R2, |R3|, R4: neg A is bit 72, abs B bit 62, slot C at
        // 64..72 (NAK `encode_alu_src0`, `encode_alu_reg`,
        // `encode_alu_src2`).
        let word = alu(0x023, 1, 1, 2)
            .set(32, 40, 3)
            .set(64, 72, 4)
            .bit(72, true)
            .bit(62, true);
        let Op::Ffma { dst, a, b, c, .. } = op(word) else {
            panic!("not FFMA");
        };
        assert_eq!(dst, Reg::Gpr(1));
        assert_eq!(
            a,
            Src {
                neg: true,
                ..reg(2)
            }
        );
        assert_eq!(
            b,
            Src {
                abs: true,
                ..reg(3)
            }
        );
        assert_eq!(c, reg(4));
    }

    #[test]
    fn ffma_immediate_as_third_source() {
        // Form 2: the immediate in 32..64 is the third source and slot C
        // holds the second (NAK `encode_alu_base`, the `Imm32(imm2)` arm).
        let word = alu(0x023, 2, 1, 2).set(32, 64, 0x3f80_0000).set(64, 72, 5);
        let Op::Ffma { b, c, .. } = op(word) else {
            panic!("not FFMA");
        };
        assert_eq!(b, reg(5));
        assert_eq!(c.operand, Operand::Imm(0x3f80_0000));
    }

    #[test]
    fn fmul_constant_buffer_form() {
        // Form 5: c[0x3][0x104] with offset in 38..54 and index in 54..59
        // (NAK `set_src_cb` on 32..59); FMUL sets 84..87 to 4.
        let word = alu(0x020, 5, 0, 1)
            .set(38, 54, 0x104)
            .set(54, 59, 3)
            .set(84, 87, 4);
        let Op::Fmul { b, .. } = op(word) else {
            panic!("not FMUL");
        };
        assert_eq!(
            b.operand,
            Operand::Cbuf(Cbuf {
                index: 3,
                offset: 0x104
            })
        );
    }

    #[test]
    fn fadd_uniform_register_as_third_source() {
        // Form 7: UR5 in 32..38 with bit 91 set (NAK `encode_alu_ureg`).
        let word = alu(0x021, 7, 0, 1)
            .set(32, 38, 5)
            .bit(91, true)
            .set(64, 72, u64::from(RZ));
        let Op::Fadd { b, .. } = op(word) else {
            panic!("not FADD");
        };
        assert_eq!(b, Src::reg(Reg::Ugpr(5)));
    }

    #[test]
    fn mov_needs_the_full_lane_mask() {
        let word = alu(0x002, 4, 7, 0).set(32, 64, 0x1234);
        assert!(decode_word(word).is_err());
        let Op::Mov { dst, src } = op(word.set(72, 76, 0xf)) else {
            panic!("not MOV");
        };
        assert_eq!(dst, Reg::Gpr(7));
        assert_eq!(src.operand, Operand::Imm(0x1234));
    }

    #[test]
    fn fsetp_predicates() {
        // FSETP.GT.AND P2, PT, R1, R3, !P1: comparison 76..80, combine
        // 74..76, destinations 81..84 and 84..87, accumulator 87..91
        // (NAK `OpFSetP`).
        let word = alu(0x00b, 1, 0, 1)
            .set(32, 40, 3)
            .set(76, 80, 4)
            .set(81, 84, 2)
            .set(84, 87, 7)
            .set(87, 90, 1)
            .bit(90, true);
        let Op::Fsetp {
            dsts, cmp, op, acc, ..
        } = op(word)
        else {
            panic!("not FSETP");
        };
        assert_eq!(cmp, FloatCmp::Gt);
        assert_eq!(op, BoolOp::And);
        assert_eq!(dsts[0].index, 2);
        assert!(dsts[1].is_discard());
        assert_eq!(acc.index, 1);
        assert!(acc.not);
    }

    #[test]
    fn iadd3_without_x_needs_false_carry_inputs() {
        // NAK `OpIAdd3` sets both carry inputs to !PT (87..91, 77..81).
        let word = alu(0x010, 1, 0, 1)
            .set(32, 40, 2)
            .set(64, 72, u64::from(RZ));
        assert!(decode_word(word.set(81, 87, 0x3f)).is_err());
        let word = word
            .set(87, 90, 7)
            .bit(90, true)
            .set(77, 80, 7)
            .bit(80, true)
            .set(81, 87, 0x3f);
        let Op::Iadd3 { srcs, x, .. } = op(word) else {
            panic!("not IADD3");
        };
        assert!(!x);
        assert_eq!(srcs[2], Src::reg(Reg::Gpr(RZ)));
    }

    #[test]
    fn uniform_iadd3_reads_uniform_registers() {
        // UIADD3 UR4, UR5, 0x10, URZ: form 4, bit 91 (NAK
        // `encode_ualu_base`).
        let word = Builder::new(0x090 | (4 << 9))
            .set(16, 22, 4)
            .set(24, 30, 5)
            .set(32, 64, 0x10)
            .set(64, 70, u64::from(URZ))
            .bit(91, true)
            .set(87, 91, 0xf)
            .set(77, 81, 0xf)
            .set(81, 87, 0x3f);
        let Op::Iadd3 { dst, srcs, .. } = op(word) else {
            panic!("not UIADD3");
        };
        assert_eq!(dst, Reg::Ugpr(4));
        assert_eq!(srcs[0], Src::reg(Reg::Ugpr(5)));
        assert_eq!(srcs[1].operand, Operand::Imm(0x10));
        assert_eq!(srcs[2], Src::reg(Reg::Ugpr(URZ)));
    }

    #[test]
    fn mufu_operation() {
        // MUFU.RSQ R2, R3: the source in slot B, operation in 74..80.
        let word = alu(0x108, 1, 2, 0).set(32, 40, 3).set(74, 80, 5);
        assert_eq!(
            op(word),
            Op::Mufu {
                dst: Reg::Gpr(2),
                src: reg(3),
                op: MufuOp::Rsq
            }
        );
    }

    #[test]
    fn bra_target_counts_words_from_the_next_instruction() {
        // NAK `OpBra` writes (target - next) / 4 to 34..82.
        let word = Builder::new(0x947).set(34, 82, 8).set(87, 90, 7);
        let instr = decode(word.bytes(), 0x100).unwrap();
        assert_eq!(
            instr.op,
            Op::Bra {
                target: 0x100 + 16 + 32,
                cond: Pred::TRUE
            }
        );
        // Backwards: -2 words in 48 bits.
        let word = Builder::new(0x947)
            .set(34, 82, (1u64 << 48) - 8)
            .set(87, 90, 7);
        let instr = decode(word.bytes(), 0x100).unwrap();
        assert_eq!(
            instr.op,
            Op::Bra {
                target: 0x100 - 16,
                cond: Pred::TRUE
            }
        );
    }

    #[test]
    fn guard_predicate() {
        let word = Builder::new(0x94d)
            .set(12, 15, 3)
            .bit(15, true)
            .set(87, 90, 7);
        let instr = decode_word(word).unwrap();
        assert_eq!(
            instr.guard,
            Pred {
                index: 3,
                uniform: false,
                not: true
            }
        );
        assert_eq!(instr.op, Op::Exit { cond: Pred::TRUE });
    }

    #[test]
    fn ldg_with_uniform_address() {
        // LDG.E.128.CONSTANT R4, [RZ.64+UR4.64+0x20]: NAK `OpLd` (address
        // 24..32 with .64 in 90, UGPR 32..38 with .64 in 72, offset 40..64,
        // type 73..76, order 77..81, bit 91).
        let word = Builder::new(0x981)
            .set(16, 24, 4)
            .set(24, 32, u64::from(RZ))
            .bit(90, true)
            .set(32, 38, 4)
            .bit(72, true)
            .set(40, 64, 0x20)
            .set(73, 76, 6)
            .set(77, 81, 4)
            .set(81, 84, 7)
            .set(84, 87, 1)
            .bit(91, true);
        assert_eq!(
            op(word),
            Op::Ldg {
                dst: Reg::Gpr(4),
                base: Reg::Gpr(RZ),
                base_64: true,
                ubase: Reg::Ugpr(4),
                ubase_64: true,
                offset: 0x20,
                ty: MemType::B128
            }
        );
    }

    #[test]
    fn tex_with_handle_in_constant_buffer() {
        // TEX.SCR R0, R2, c[0x2][0x60], 2D, mask 0xf: NAK `OpTex` and
        // `set_tex_cb_ref` (offset / 4 in 40..54, index in 54..59).
        let word = Builder::new(0xb60)
            .set(16, 24, 0)
            .set(24, 32, 8)
            .set(32, 40, 9)
            .set(40, 54, 0x60 / 4)
            .set(54, 59, 2)
            .bit(60, true)
            .set(61, 64, 1)
            .set(64, 72, 2)
            .set(72, 76, 0xf)
            .set(81, 84, 7);
        assert_eq!(
            op(word),
            Op::Tex {
                dsts: [Reg::Gpr(0), Reg::Gpr(2)],
                srcs: [Reg::Gpr(8), Reg::Gpr(9)],
                handle: TexHandle {
                    cbuf: 2,
                    offset: 0x60
                },
                dim: TexDim::D2,
                mask: 0xf,
                lod: LodMode::Auto,
                scalar: true,
                dc: false,
                offset: false,
                gather: None,
                fetch: false,
                handle_ureg: None
            }
        );
    }

    #[test]
    fn ipa_generic_attribute() {
        // IPA R3, a[0x84]: address / 4 in 64..72 (NAK `OpIpa`).
        let word = Builder::new(0x326)
            .set(16, 24, 3)
            .set(32, 40, u64::from(RZ))
            .set(64, 72, 0x84 / 4)
            .set(81, 84, 7);
        let Op::Ipa {
            dst, addr, freq, ..
        } = op(word)
        else {
            panic!("not IPA");
        };
        assert_eq!(dst, Reg::Gpr(3));
        assert_eq!(addr, 0x84);
        assert_eq!(freq, InterpFreq::Pass);
    }

    #[test]
    fn unknown_opcode_names_opcode_and_offset() {
        let error = decode(Builder::new(0x3e0).bytes(), 0x1230).unwrap_err();
        let ShaderError::Unsupported {
            offset,
            opcode,
            ref what,
        } = error
        else {
            panic!("{error:?}");
        };
        assert_eq!((offset, opcode), (0x1230, 0x3e0));
        assert!(what.starts_with("unknown opcode, instruction "), "{what}");
        let text = error.to_string();
        assert!(text.contains("0x3e0"), "{text}");
        assert!(text.contains("0x1230"), "{text}");
        // UMOV (0x082) exists only in forms 4 and 6.
        let error = decode(Builder::new(0x482).bytes(), 0x80).unwrap_err();
        assert!(error.to_string().contains("0x482"), "{error}");
    }

    #[test]
    fn f2i_narrow_unsigned_destination() {
        // F2I.U16.NTZ R12, R9: destination size 1 in 75..77, NTZ 77, source
        // size 2 in 84..86 (NAK `OpF2I`).
        let word = alu(0x105, 1, 12, 0)
            .set(32, 40, 9)
            .set(75, 77, 1)
            .bit(77, true)
            .set(84, 86, 2);
        let Op::F2i { bits, signed, .. } = op(word) else {
            panic!("not F2I");
        };
        assert_eq!((bits, signed), (16, false));
        // A narrow signed destination is not supported.
        assert!(decode_word(word.bit(72, true)).is_err());
    }

    #[test]
    fn unknown_modifier_bits_are_an_error() {
        // FADD with bit 76 set, which FADD does not define.
        let word = alu(0x021, 1, 1, 2).set(32, 40, 3).bit(76, true);
        let error = decode_word(word).unwrap_err();
        let bits = format!("unknown bits {:#x}", 1u128 << 76);
        assert!(error.to_string().contains(&bits), "{error}");
    }
}
