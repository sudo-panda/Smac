// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Metal Shading Language emitter.
//!
//! The state of a thread is a set of local variables: `r<n>` for the
//! general registers and `u<n>` for the uniform registers (as `uint`), and
//! `p<n>` and `up<n>` for the predicates (as `bool`). A float operation
//! reads and writes the registers through `as_type`. A program of one
//! basic block is straight code. Otherwise `main` runs a loop around a
//! `switch` on the program offset of the next block, with one `case` for
//! each block (the design of Hydra's Maxwell decompiler); this handles any
//! control flow.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::code::{Block, Code, is_end};
use super::decode::{
    BoolOp, Cbuf, FloatCmp, HalfOp, Instr, IntCmp, InterpFreq, LodMode, MemType, MufuOp, Op,
    Operand, Pred, Reg, Round, ShfType, Src, TexDim, TexHandle,
};
use super::sph::{Header, PixelImap};
use super::{
    Input, Interpolation, Output, ShaderError, Stage, TextureBinding, TextureKind, Translation,
};

/// The name of the entry function.
pub const ENTRY: &str = "smac_main";

/// The most texture and sampler pairs of a stage (the Metal limit of 16
/// samplers per stage).
const MAX_TEXTURES: usize = 16;

/// Attribute addresses (Mesa NAK `nak_private.h`, `enum nak_attr`).
const ATTR_POINT_SIZE: u16 = 0x06c;
/// The output attribute of a per-primitive hint (Lichii lower_to_maxwell.h).
const ATTR_PRIMITIVE_HINT: u16 = 0x05c;
const ATTR_FRONT_FACE: u16 = 0x3fc;
const ATTR_POSITION: u16 = 0x070;
const ATTR_GENERIC: u16 = 0x080;
const ATTR_GENERIC_END: u16 = 0x280;
const ATTR_INSTANCE_ID: u16 = 0x2f8;
const ATTR_VERTEX_ID: u16 = 0x2fc;

/// The helper functions that every translation starts with.
const PRELUDE: &str = r#"#include <metal_stdlib>
using namespace metal;

#pragma clang diagnostic ignored "-Wunused-function"

// Function constant 0: the vertex program produces clip-space depth in
// -w..w (OpenGL convention) and the translation maps it to Metal's 0..w.
constant bool smac_depth_minus_one_to_one [[function_constant(0)]];
constant bool smac_depth_fix = is_function_constant_defined(smac_depth_minus_one_to_one)
    && smac_depth_minus_one_to_one;

// Function constant 1: the vertex stage negates clip-space y, for a guest
// viewport whose y scale is positive (y down), which a Metal viewport
// cannot express.
constant bool smac_flip_y [[function_constant(1)]];
constant bool smac_y_fix = is_function_constant_defined(smac_flip_y) && smac_flip_y;

static inline float smac_f(uint x) { return as_type<float>(x); }
static inline uint smac_u(float x) { return as_type<uint>(x); }
// Integer vertex attributes reach the registers as their bits.
static inline uint smac_u(uint x) { return x; }
static inline uint smac_u(int x) { return as_type<uint>(x); }

// a * b rounded toward zero: the error of the product rounded to nearest
// is exact with fma; a result rounded away from zero moves one step back.
static inline float smac_fmul_rz(float a, float b) {
    float p = a * b;
    float e = fma(a, b, -p);
    if (isfinite(p) && e != 0.0f && (e < 0.0f) != (p < 0.0f)) {
        p = nextafter(p, 0.0f);
    }
    return p;
}

// a + b rounded toward zero, with the exact error of the sum (TwoSum).
static inline float smac_fadd_rz(float a, float b) {
    float s = a + b;
    float bp = s - a;
    float e = (a - (s - bp)) + (b - bp);
    if (isfinite(s) && e != 0.0f && (e < 0.0f) != (s < 0.0f)) {
        s = nextafter(s, 0.0f);
    }
    return s;
}

// Integer to float rounded toward zero: drop the bits below the 24 bits
// that a float holds, then convert exactly.
static inline float smac_u2f_rz(uint x) {
    if (x < 0x1000000u) {
        return float(x);
    }
    uint drop = 8u - clz(x);
    return float((x >> drop) << drop);
}

static inline float smac_i2f_rz(uint x) {
    bool negative = (x & 0x80000000u) != 0u;
    float f = smac_u2f_rz(negative ? 0u - x : x);
    return negative ? -f : f;
}

// Float to integer with saturation, NaN to 0 (PTX ISA, cvt: float to
// integer conversions saturate, and NaN converts to 0).
static inline uint smac_f2s(float x) {
    if (isnan(x)) {
        return 0u;
    }
    if (x >= 2147483648.0f) {
        return 0x7fffffffu;
    }
    if (x <= -2147483648.0f) {
        return 0x80000000u;
    }
    return uint(int(x));
}

static inline uint smac_f2u(float x) {
    if (isnan(x) || x <= 0.0f) {
        return 0u;
    }
    if (x >= 4294967296.0f) {
        return 0xffffffffu;
    }
    return uint(x);
}

// PRMT in the index mode: each selector nibble picks a byte of b:a (bits
// 0..3), and bit 3 replicates the sign of the byte (Mesa NAK ir.rs,
// PrmtSelByte).
static inline uint smac_prmt(uint a, uint sel, uint b) {
    uint r = 0u;
    for (uint i = 0u; i < 4u; i++) {
        uint nib = (sel >> (4u * i)) & 0xfu;
        uint index = nib & 7u;
        uint v = ((index < 4u ? a : b) >> (8u * (index & 3u))) & 0xffu;
        if ((nib & 8u) != 0u) {
            v = (v & 0x80u) != 0u ? 0xffu : 0u;
        }
        r |= v << (8u * i);
    }
    return r;
}

// SHF: a funnel shift of hi:lo. The shift wraps or clamps at the size of
// the data type; the result is the low or the high word.
static inline uint smac_shf(uint lo, uint shift, uint hi, bool right, bool is_signed,
                            bool wide, bool wrap, bool high) {
    uint limit = wide ? 64u : 32u;
    uint s = wrap ? (shift & (limit - 1u)) : min(shift, limit);
    ulong v = (ulong(hi) << 32) | ulong(lo);
    ulong r;
    if (s >= 64u) {
        r = (right && is_signed && (hi & 0x80000000u) != 0u) ? ~0ul : 0ul;
    } else if (right) {
        r = is_signed ? ulong(long(v) >> s) : (v >> s);
    } else {
        r = v << s;
    }
    return high ? uint(r >> 32) : uint(r);
}

// A 32-bit read of guest GPU memory. Entry 0 of the table holds the
// number of ranges in x; entry i (1 and up) is a range: x the GPU address,
// y the size in bytes, z the Metal GPU address of its first byte.
static inline uint smac_load_global(constant ulong4* table, ulong address) {
    uint count = uint(table[0].x);
    for (uint i = 1u; i <= count; i++) {
        ulong4 range = table[i];
        if (address - range.x < range.y) {
            return *reinterpret_cast<device const uint*>(range.z + (address - range.x));
        }
    }
    return 0u;
}
"#;

/// A texture of the program.
#[derive(Clone, Copy, Debug)]
struct Texture {
    slot: u32,
    dim: Option<TexDim>,
    depth: bool,
}

/// A pixel shader input vector.
#[derive(Clone, Copy, Debug)]
struct Varying {
    interpolation: Interpolation,
    centroid: bool,
}

/// The modes of a TEX or TLD4.
#[derive(Clone, Copy)]
struct TexMode {
    lod: LodMode,
    scalar: bool,
    dc: bool,
    offset: bool,
    gather: Option<u8>,
    fetch: bool,
}

struct Emitter<'a> {
    stage: Stage,
    header: &'a Header,
    gprs: BTreeSet<u8>,
    ugprs: BTreeSet<u8>,
    preds: BTreeSet<u8>,
    upreds: BTreeSet<u8>,
    cbufs: BTreeSet<u8>,
    textures: BTreeMap<TexHandle, Texture>,
    attributes: BTreeSet<u8>,
    vertex_id: bool,
    instance_id: bool,
    /// Whether the pixel function reads its lane in the SIMD group or in
    /// the quad.
    simd_lane: bool,
    quad_lane: bool,
    front_facing: bool,
    varyings_out: BTreeSet<u8>,
    point_size: bool,
    varyings_in: BTreeMap<u8, Varying>,
    inv_w: bool,
    global: bool,
    /// The end of the bytes that the program reads of each constant
    /// buffer, or None after a read at an offset from a register.
    cbuf_extents: BTreeMap<u8, Option<u32>>,
    /// The constant buffer words that 64-bit loads at a fixed offset read:
    /// the places of the pointers that global memory reads may use.
    pointers: BTreeSet<(u8, u16)>,
    /// The constant buffer words that the uniform registers hold, from
    /// ULDC at fixed offsets, for texture handles in uniform registers.
    ureg_handles: BTreeMap<u8, TexHandle>,
    /// The text of a `return` from `main`.
    ret: &'static str,
    body: String,
    indent: usize,
}

fn hex(value: u32) -> String {
    format!("{value:#x}u")
}

impl<'a> Emitter<'a> {
    fn new(stage: Stage, header: &'a Header) -> Emitter<'a> {
        let pixel_outputs =
            header.targets.iter().any(|&t| t != 0) || header.depth_out || header.sample_mask_out;
        Emitter {
            stage,
            header,
            gprs: BTreeSet::new(),
            ugprs: BTreeSet::new(),
            preds: BTreeSet::new(),
            upreds: BTreeSet::new(),
            cbufs: BTreeSet::new(),
            textures: BTreeMap::new(),
            attributes: BTreeSet::new(),
            vertex_id: false,
            instance_id: false,
            simd_lane: false,
            quad_lane: false,
            front_facing: false,
            varyings_out: BTreeSet::new(),
            point_size: header.point_size_out,
            varyings_in: BTreeMap::new(),
            inv_w: false,
            global: false,
            pointers: BTreeSet::new(),
            cbuf_extents: BTreeMap::new(),
            ureg_handles: BTreeMap::new(),
            ret: if stage == Stage::Pixel && !pixel_outputs {
                "return;"
            } else {
                "return out;"
            },
            body: String::new(),
            indent: 1,
        }
    }

    fn line(&mut self, text: &str) {
        for _ in 0..self.indent {
            self.body.push_str("    ");
        }
        self.body.push_str(text);
        self.body.push('\n');
    }

    /// The name of a register for reading: `0u` for a zero register.
    fn reg(&mut self, reg: Reg) -> String {
        match reg {
            r if r.is_zero() => "0u".into(),
            Reg::Gpr(i) => {
                self.gprs.insert(i);
                format!("r{i}")
            }
            Reg::Ugpr(i) => {
                self.ugprs.insert(i);
                format!("u{i}")
            }
        }
    }

    /// The name of a register for writing, or `None` for a zero register.
    fn dst(&mut self, reg: Reg) -> Option<String> {
        (!reg.is_zero()).then(|| self.reg(reg))
    }

    /// Writes `value` (a `uint` expression) to `reg`.
    fn assign(&mut self, out: &mut Vec<String>, reg: Reg, value: String) {
        if let Reg::Ugpr(index) = reg {
            self.ureg_handles.remove(&index);
        }
        if let Some(name) = self.dst(reg) {
            out.push(format!("{name} = {value};"));
        }
    }

    fn pred(&mut self, pred: Pred) -> String {
        if pred.index == super::decode::PT {
            return if pred.not { "false" } else { "true" }.into();
        }
        let name = if pred.uniform {
            self.upreds.insert(pred.index);
            format!("up{}", pred.index)
        } else {
            self.preds.insert(pred.index);
            format!("p{}", pred.index)
        };
        if pred.not { format!("!{name}") } else { name }
    }

    fn pred_dst(&mut self, pred: Pred) -> Option<String> {
        (!pred.is_discard()).then(|| self.pred(Pred { not: false, ..pred }))
    }

    fn cbuf(&mut self, cbuf: Cbuf) -> Result<String, String> {
        if !cbuf.offset.is_multiple_of(4) {
            return Err(format!(
                "unaligned constant buffer operand c[{:#x}][{:#x}]",
                cbuf.index, cbuf.offset
            ));
        }
        self.cbufs.insert(cbuf.index);
        self.read_cbuf(cbuf.index, Some(u32::from(cbuf.offset) + 4));
        Ok(format!("cb{}[{}]", cbuf.index, cbuf.offset / 4))
    }

    /// The 32 bits of an operand.
    fn bits(&mut self, operand: Operand) -> Result<String, String> {
        Ok(match operand {
            Operand::Reg(reg) => self.reg(reg),
            Operand::Imm(value) => hex(value),
            Operand::Cbuf(cbuf) => self.cbuf(cbuf)?,
        })
    }

    /// A source as an unsigned integer; `neg` is the two's complement.
    fn int(&mut self, src: &Src) -> Result<String, String> {
        if src.abs {
            return Err("an absolute value modifier on an integer source".into());
        }
        let bits = self.bits(src.operand)?;
        Ok(if src.neg {
            format!("(0u - {bits})")
        } else {
            bits
        })
    }

    /// Notes a read of constant buffer `index` up to byte `end`, or at an
    /// offset from a register (None).
    fn read_cbuf(&mut self, index: u8, end: Option<u32>) {
        let extent = self.cbuf_extents.entry(index).or_insert(Some(0));
        *extent = match (*extent, end) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
    }

    /// A source as two halves with the swizzle of an `Op::Half` and its
    /// modifiers.
    fn half2(&mut self, src: &Src, swizzle: u8) -> Result<String, String> {
        let bits = self.bits(src.operand)?;
        let mut value = match swizzle {
            0 => format!("as_type<half2>({bits})"),
            1 => format!("half2(half(as_type<float>({bits})))"),
            2 => format!("half2(as_type<half2>({bits}).x)"),
            _ => format!("half2(as_type<half2>({bits}).y)"),
        };
        if src.abs {
            value = format!("abs({value})");
        }
        if src.neg {
            value = format!("(-{value})");
        }
        Ok(value)
    }

    /// A source as a float, with its modifiers.
    fn float(&mut self, src: &Src) -> Result<String, String> {
        let bits = self.bits(src.operand)?;
        let mut value = format!("smac_f({bits})");
        if src.abs {
            value = format!("fabs({value})");
        }
        if src.neg {
            value = format!("(-{value})");
        }
        Ok(value)
    }

    fn texture(
        &mut self,
        handle: TexHandle,
        dim: Option<TexDim>,
        depth: bool,
    ) -> Result<u32, String> {
        let next = self.textures.len() as u32;
        let texture = self.textures.entry(handle).or_insert(Texture {
            slot: next,
            dim: None,
            depth,
        });
        if let Some(dim) = dim {
            if texture.dim.is_some_and(|d| d != dim) || texture.depth != depth {
                return Err(format!(
                    "the texture c[{:#x}][{:#x}] is used with two types",
                    handle.cbuf, handle.offset
                ));
            }
            texture.dim = Some(dim);
        }
        if self.textures.len() > MAX_TEXTURES {
            return Err("more than 16 textures".into());
        }
        Ok(self.textures[&handle].slot)
    }

    /// Emits the statements of a non-branch instruction.
    fn instr(&mut self, instr: &Instr) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        match &instr.op {
            Op::Nop => {}
            Op::Fadd { dst, a, b, sat, rz } => {
                let (a, b) = (self.float(a)?, self.float(b)?);
                let mut v = if *rz {
                    format!("smac_fadd_rz({a}, {b})")
                } else {
                    format!("({a} + {b})")
                };
                if *sat {
                    v = format!("saturate({v})");
                }
                self.assign(&mut out, *dst, format!("smac_u({v})"));
            }
            Op::Fmul {
                dst,
                a,
                b,
                sat,
                fmz,
                rz,
                scale_log2,
            } => {
                let (a, b) = (self.float(a)?, self.float(b)?);
                out.push(format!("float a = {a};"));
                out.push(format!("float b = {b};"));
                let mut v = if *rz {
                    "smac_fmul_rz(a, b)".to_string()
                } else {
                    "(a * b)".to_string()
                };
                if *scale_log2 != 0 {
                    v = format!("ldexp({v}, {scale_log2})");
                }
                if *fmz {
                    v = format!("((a == 0.0f || b == 0.0f) ? 0.0f : {v})");
                }
                if *sat {
                    v = format!("saturate({v})");
                }
                self.assign(&mut out, *dst, format!("smac_u({v})"));
            }
            Op::Ffma {
                dst,
                a,
                b,
                c,
                sat,
                fmz,
            } => {
                let (a, b, c) = (self.float(a)?, self.float(b)?, self.float(c)?);
                out.push(format!("float a = {a};"));
                out.push(format!("float b = {b};"));
                out.push(format!("float c = {c};"));
                let mut v = "fma(a, b, c)".to_string();
                if *fmz {
                    v = format!("((a == 0.0f || b == 0.0f) ? (0.0f + c) : {v})");
                }
                if *sat {
                    v = format!("saturate({v})");
                }
                self.assign(&mut out, *dst, format!("smac_u({v})"));
            }
            Op::Fmnmx { dst, a, b, min } => {
                let (a, b, min) = (self.float(a)?, self.float(b)?, self.pred(*min));
                let v = format!("smac_u({min} ? fmin({a}, {b}) : fmax({a}, {b}))");
                self.assign(&mut out, *dst, v);
            }
            Op::Fsetp {
                dsts,
                a,
                b,
                cmp,
                op,
                acc,
            } => {
                let (a, b) = (self.float(a)?, self.float(b)?);
                out.push(format!("bool c = {};", float_cmp(*cmp, &a, &b)));
                out.push(format!("bool acc = {};", self.pred(*acc)));
                if let Some(d) = self.pred_dst(dsts[0]) {
                    out.push(format!("{d} = {};", bool_op(*op, "c", "acc")));
                }
                if let Some(d) = self.pred_dst(dsts[1]) {
                    out.push(format!("{d} = {};", bool_op(*op, "!c", "acc")));
                }
            }
            Op::Fset {
                dst,
                a,
                b,
                cmp,
                op,
                acc,
            } => {
                let (a, b) = (self.float(a)?, self.float(b)?);
                let acc = self.pred(*acc);
                let c = format!("({})", float_cmp(*cmp, &a, &b));
                let v = format!("({} ? 0x3f800000u : 0u)", bool_op(*op, &c, &acc));
                self.assign(&mut out, *dst, v);
            }
            Op::Sel {
                dst,
                a,
                b,
                cond,
                float,
            } => {
                let cond = self.pred(*cond);
                let v = if *float {
                    let (a, b) = (self.float(a)?, self.float(b)?);
                    format!("smac_u({cond} ? {a} : {b})")
                } else {
                    let (a, b) = (self.int(a)?, self.int(b)?);
                    format!("({cond} ? {a} : {b})")
                };
                self.assign(&mut out, *dst, v);
            }
            Op::Mufu { dst, src, op } => {
                let x = self.float(src)?;
                let v = match op {
                    MufuOp::Cos => format!("cospi(2.0f * {x})"),
                    MufuOp::Sin => format!("sinpi(2.0f * {x})"),
                    MufuOp::Exp2 => format!("exp2({x})"),
                    MufuOp::Log2 => format!("log2({x})"),
                    MufuOp::Rcp => format!("(1.0f / {x})"),
                    MufuOp::Rsq => format!("rsqrt({x})"),
                    MufuOp::Sqrt => format!("sqrt({x})"),
                    MufuOp::Tanh => format!("tanh({x})"),
                };
                self.assign(&mut out, *dst, format!("smac_u({v})"));
            }
            Op::Frnd { dst, src, round } => {
                let x = self.float(src)?;
                let v = format!("smac_u({}({x}))", round_fn(*round));
                self.assign(&mut out, *dst, v);
            }
            Op::F2i {
                dst,
                src,
                signed,
                round,
                bits,
            } => {
                let x = self.float(src)?;
                let f = if *signed { "smac_f2s" } else { "smac_f2u" };
                let mut v = format!("{f}({}({x}))", round_fn(*round));
                if *bits < 32 {
                    v = format!("min({v}, {})", hex((1u32 << bits) - 1));
                }
                self.assign(&mut out, *dst, v);
            }
            Op::I2f {
                dst,
                src,
                signed,
                rz,
                src_bits,
                select,
            } => {
                let mut x = self.int(src)?;
                if *src_bits < 32 {
                    // The part of the register, sign-extended or not.
                    let shift = 32 - u32::from(*src_bits) * (u32::from(*select) + 1);
                    let down = 32 - u32::from(*src_bits);
                    x = if *signed {
                        format!("uint(int({x} << {shift}u) >> {down}u)")
                    } else {
                        format!("(({x} << {shift}u) >> {down}u)")
                    };
                }
                let v = match (signed, rz) {
                    (false, false) => format!("smac_u(float({x}))"),
                    (true, false) => format!("smac_u(float(int({x})))"),
                    (false, true) => format!("smac_u(smac_u2f_rz({x}))"),
                    (true, true) => format!("smac_u(smac_i2f_rz({x}))"),
                };
                self.assign(&mut out, *dst, v);
            }
            Op::Mov { dst, src } => {
                let v = self.int(src)?;
                self.assign(&mut out, *dst, v);
            }
            Op::Iadd3 {
                dst,
                srcs,
                x,
                carry_in,
                carry_out,
            } => self.iadd3(&mut out, *dst, srcs, *x, carry_in, carry_out)?,
            Op::Imad {
                dst,
                a,
                b,
                c,
                signed,
                wide,
                carry,
            } => {
                let a = self.int(a)?;
                let b = self.int(b)?;
                if let Some(carry) = carry {
                    let plain = self.int(&Src { neg: false, ..*c })?;
                    let addend = if c.neg { format!("~{plain}") } else { plain };
                    let carry = self.pred(*carry);
                    self.assign(
                        &mut out,
                        *dst,
                        format!("({a} * {b} + {addend} + ({carry} ? 1u : 0u))"),
                    );
                    return Ok(out);
                }
                if *wide {
                    let Operand::Reg(c_reg) = c.operand else {
                        return Err("IMAD.WIDE with a non-register addend".into());
                    };
                    if c.neg {
                        return Err("IMAD.WIDE with a negated addend".into());
                    }
                    let (lo, hi) = (self.reg(c_reg), self.reg(c_reg.plus(1)));
                    let c = format!("((ulong({hi}) << 32) | ulong({lo}))");
                    let product = if *signed {
                        format!("ulong(long(int({a})) * long(int({b})))")
                    } else {
                        format!("(ulong({a}) * ulong({b}))")
                    };
                    out.push(format!("ulong v = {product} + {c};"));
                    self.assign(&mut out, *dst, "uint(v)".into());
                    self.assign(&mut out, dst.plus(1), "uint(v >> 32)".into());
                } else {
                    let c = self.int(c)?;
                    self.assign(&mut out, *dst, format!("({a} * {b} + {c})"));
                }
            }
            Op::Imnmx {
                dst,
                a,
                b,
                min,
                signed,
            } => {
                let (a, b, min) = (self.int(a)?, self.int(b)?, self.pred(*min));
                let v = if *signed {
                    format!("uint({min} ? min(int({a}), int({b})) : max(int({a}), int({b})))")
                } else {
                    format!("({min} ? min({a}, {b}) : max({a}, {b}))")
                };
                self.assign(&mut out, *dst, v);
            }
            Op::Iabs { dst, src } => {
                let x = self.int(src)?;
                let v = format!("(int({x}) < 0 ? 0u - {x} : {x})");
                self.assign(&mut out, *dst, v);
            }
            Op::Isetp {
                dsts,
                a,
                b,
                cmp,
                signed,
                op,
                acc,
                low,
            } => {
                let (a, b) = (self.int(a)?, self.int(b)?);
                let (a, b) = if *signed {
                    (format!("int({a})"), format!("int({b})"))
                } else {
                    (a, b)
                };
                let compare = int_cmp(*cmp, &a, &b);
                let compare = match low {
                    Some(low) if !matches!(cmp, IntCmp::False | IntCmp::True) => {
                        format!("(({a}) == ({b}) ? {} : {compare})", self.pred(*low))
                    }
                    _ => compare,
                };
                out.push(format!("bool c = {compare};"));
                out.push(format!("bool acc = {};", self.pred(*acc)));
                if let Some(d) = self.pred_dst(dsts[0]) {
                    out.push(format!("{d} = {};", bool_op(*op, "c", "acc")));
                }
                if let Some(d) = self.pred_dst(dsts[1]) {
                    out.push(format!("{d} = {};", bool_op(*op, "!c", "acc")));
                }
            }
            Op::Shfl {
                dst,
                src,
                lane,
                c,
                mode,
                in_bounds,
            } => {
                if self.stage != Stage::Pixel {
                    return Err("SHFL outside the pixel stage".into());
                }
                // A segment of at most a quad (segment mask 28..31 with all
                // of bits 2..4) reads the quad, where Metal keeps the
                // helper lanes; others read the SIMD group.
                let quad = matches!(c.operand, Operand::Imm(c) if (c >> 8) & 0x1c == 0x1c);
                let (id, shuffle) = if quad {
                    self.quad_lane = true;
                    ("smac_quad_lane", "quad_shuffle")
                } else {
                    self.simd_lane = true;
                    ("smac_simd_lane", "simd_shuffle")
                };
                let (b, c) = (self.int(lane)?, self.int(c)?);
                let src = self.reg(*src);
                out.push(format!("uint lane = {id};"));
                out.push(format!(
                    "uint clamp = {c} & 0x1fu, segment = ({c} >> 8) & 0x1fu;"
                ));
                out.push("uint low = lane & segment, high = low | (clamp & ~segment);".into());
                // The source lane and its bounds, as PTX shfl defines them.
                let (j, ok) = match mode {
                    0 => (format!("low | ({b} & ~segment)"), "j <= high"),
                    1 => (format!("lane - {b}"), "int(j) >= int(high)"),
                    2 => (format!("lane + {b}"), "j <= high"),
                    _ => (format!("lane ^ {b}"), "j <= high"),
                };
                out.push(format!("uint j = {j};"));
                out.push(format!("bool ok = {ok};"));
                out.push(format!("uint v = {shuffle}({src}, ushort(ok ? j : lane));"));
                self.assign(&mut out, *dst, "v".into());
                if let Some(p) = self.pred_dst(*in_bounds) {
                    out.push(format!("{p} = ok;"));
                }
            }
            Op::S2r { dst, index } => {
                // NAK_SV_LANE_ID 0: the lane in the SIMD group, which only
                // pixel functions have in Metal.
                let v = match index {
                    0 if self.stage == Stage::Pixel => {
                        self.simd_lane = true;
                        "smac_simd_lane".to_string()
                    }
                    other => return Err(format!("S2R of special register {other:#x}")),
                };
                self.assign(&mut out, *dst, v);
            }
            Op::Half {
                op,
                dst,
                srcs,
                sat,
                f32,
            } => {
                let mut values = Vec::new();
                for (src, swizzle) in srcs {
                    values.push(self.half2(src, *swizzle)?);
                }
                let v = match op {
                    HalfOp::Add => format!("({} + {})", values[0], values[1]),
                    HalfOp::Mul => format!("({} * {})", values[0], values[1]),
                    HalfOp::Fma => format!("fma({}, {}, {})", values[0], values[1], values[2]),
                };
                out.push(format!("half2 h = {v};"));
                if *sat {
                    out.push("h = clamp(h, half2(0.0h), half2(1.0h));".into());
                }
                let v = if *f32 {
                    "smac_u(float(h.x))"
                } else {
                    "as_type<uint>(h)"
                };
                self.assign(&mut out, *dst, v.into());
            }
            Op::Fswzadd { dst, a, b, ops } => {
                if self.stage != Stage::Pixel {
                    return Err("FSWZADD outside the pixel stage".into());
                }
                self.quad_lane = true;
                let (a, b) = (self.reg(*a), self.reg(*b));
                out.push(format!("float a = smac_f({a}), b = smac_f({b});"));
                out.push(format!(
                    "uint op = ({ops}u >> ((3u - smac_quad_lane) * 2u)) & 3u;"
                ));
                out.push(
                    "float v = op == 0u ? a + b : op == 1u ? a - b : op == 2u ? b - a : b;".into(),
                );
                self.assign(&mut out, *dst, "smac_u(v)".into());
            }
            Op::R2p { src, mask, byte } => {
                let src = self.reg(*src);
                for i in 0..7u8 {
                    if mask >> i & 1 == 0 {
                        continue;
                    }
                    let p = self.pred(Pred {
                        index: i,
                        uniform: false,
                        not: false,
                    });
                    out.push(format!(
                        "{p} = (({src} >> {}u) & 1u) != 0u;",
                        u32::from(*byte) * 8 + u32::from(i)
                    ));
                }
            }
            Op::Plop3 { dsts, srcs, luts } => {
                let [a, b, c] = srcs.map(|p| self.pred(p));
                out.push(format!(
                    "uint i = ({a} ? 4u : 0u) | ({b} ? 2u : 0u) | ({c} ? 1u : 0u);"
                ));
                for (dst, lut) in dsts.iter().zip(luts) {
                    if let Some(d) = self.pred_dst(*dst) {
                        out.push(format!("{d} = (({}u >> i) & 1u) != 0u;", lut));
                    }
                }
            }
            Op::Sgxt {
                dst,
                src,
                bits,
                signed,
            } => {
                let src = self.reg(*src);
                let v = match (*bits, *signed) {
                    (0, _) => "0u".to_string(),
                    (32.., _) => src,
                    (n, true) => format!("uint(int({src} << {}u) >> {}u)", 32 - n, 32 - n),
                    (n, false) => format!("({src} & {}u)", (1u32 << n) - 1),
                };
                self.assign(&mut out, *dst, v);
            }
            Op::Lop3 {
                dst,
                srcs,
                lut,
                pdst,
            } => {
                let a = self.int(&srcs[0])?;
                let b = self.int(&srcs[1])?;
                let c = self.int(&srcs[2])?;
                out.push(format!("uint a = {a};"));
                out.push(format!("uint b = {b};"));
                out.push(format!("uint c = {c};"));
                out.push(format!("uint v = {};", lop3(*lut)));
                self.assign(&mut out, *dst, "v".into());
                if let Some(p) = self.pred_dst(*pdst) {
                    out.push(format!("{p} = v != 0u;"));
                }
            }
            Op::Shf {
                dst,
                lo,
                shift,
                hi,
                right,
                wrap,
                ty,
                high,
            } => {
                let (lo, shift, hi) = (self.int(lo)?, self.int(shift)?, self.int(hi)?);
                let signed = matches!(ty, ShfType::I32 | ShfType::I64);
                let wide = matches!(ty, ShfType::I64 | ShfType::U64);
                let v = format!(
                    "smac_shf({lo}, {shift}, {hi}, /* right= */ {right}, \
                     /* is_signed= */ {signed}, /* wide= */ {wide}, /* wrap= */ {wrap}, \
                     /* high= */ {high})"
                );
                self.assign(&mut out, *dst, v);
            }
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
            } => {
                let (a, b) = (self.int(a)?, self.int(b)?);
                let shifted = if *high {
                    let c = self.int(c)?;
                    format!("uint((((ulong({c}) << 32) | ulong({a})) << {shift}) >> 32)")
                } else {
                    format!("({a} << {shift})")
                };
                // The carry out is that of the 64-bit sum: the negation of
                // LEA adds !x + 1, whose carry counts too (NAK `OpLea`).
                let term = match (neg, carry.is_some()) {
                    (false, _) => format!("ulong({shifted})"),
                    (true, false) => format!("(ulong(~{shifted}) + 1ul)"),
                    (true, true) => format!("ulong(~{shifted})"),
                };
                let carry_in = match carry {
                    Some(pred) => format!(" + ulong({} ? 1u : 0u)", self.pred(*pred)),
                    None => String::new(),
                };
                out.push(format!("ulong v = {term} + ulong({b}){carry_in};"));
                self.assign(&mut out, *dst, "uint(v)".into());
                if let Some(p) = self.pred_dst(*overflow) {
                    out.push(format!("{p} = (v >> 32) != 0ul;"));
                }
            }
            Op::Prmt { dst, a, sel, b } => {
                let (a, sel, b) = (self.int(a)?, self.int(sel)?, self.int(b)?);
                self.assign(&mut out, *dst, format!("smac_prmt({a}, {sel}, {b})"));
            }
            Op::R2ur { dst, src } => {
                let v = self.reg(*src);
                self.assign(&mut out, *dst, v);
            }
            Op::Cs2rZero { dst, wide } => {
                self.assign(&mut out, *dst, "0u".into());
                if *wide {
                    self.assign(&mut out, dst.plus(1), "0u".into());
                }
            }
            Op::Ldc {
                dst,
                index,
                offset,
                base,
                ty,
            } => {
                self.cbufs.insert(*index);
                let end = u32::from(*offset) + 4 * u32::from(ty.words());
                self.read_cbuf(*index, base.is_zero().then_some(end));
                if base.is_zero() && ty.words() == 2 {
                    self.pointers.insert((*index, *offset));
                }
                let address = if base.is_zero() {
                    hex(u32::from(*offset))
                } else {
                    format!("({} + {})", self.reg(*base), hex(u32::from(*offset)))
                };
                out.push(format!("uint address = {address};"));
                let words: Vec<String> = (0..ty.words())
                    .map(|i| format!("cb{index}[(address >> 2) + {i}u]"))
                    .collect();
                self.load(&mut out, *dst, *ty, &words);
                // A uniform register that a ULDC at a fixed offset loads can
                // hold a texture handle (TEX 0xf60): the texture pass of
                // Eden tracks handles back to their constant buffer words.
                if let Reg::Ugpr(first) = dst
                    && base.is_zero()
                {
                    for i in 0..ty.words() {
                        self.ureg_handles.insert(
                            first.saturating_add(i),
                            TexHandle {
                                cbuf: *index,
                                offset: *offset + u16::from(i) * 4,
                            },
                        );
                    }
                }
            }
            Op::Ldg {
                dst,
                base,
                base_64,
                ubase,
                ubase_64,
                offset,
                ty,
            } => {
                self.global = true;
                let part = |e: &mut Self, reg: Reg, wide: bool| {
                    let lo = e.reg(reg);
                    if wide {
                        let hi = e.reg(reg.plus(1));
                        format!("((ulong({hi}) << 32) | ulong({lo}))")
                    } else {
                        format!("ulong({lo})")
                    }
                };
                let base = part(self, *base, *base_64);
                let ubase = part(self, *ubase, *ubase_64);
                out.push(format!(
                    "ulong address = {base} + {ubase} + ulong(long({offset}));"
                ));
                let words: Vec<String> = (0..ty.words())
                    .map(|i| format!("smac_load_global(smac_global, address + {}ul)", i * 4))
                    .collect();
                self.load(&mut out, *dst, *ty, &words);
            }
            Op::Ald {
                dst,
                addr,
                comps,
                offset,
                vertex,
                output,
            } => {
                if !offset.is_zero() || !vertex.is_zero() {
                    return Err("ALD with an index register".into());
                }
                for i in 0..*comps {
                    let addr = addr + u16::from(i) * 4;
                    let v = if *output {
                        format!("smac_u({})", self.output_attr(addr)?)
                    } else {
                        self.input_attr(addr)?
                    };
                    self.assign(&mut out, dst.plus(i), v);
                }
            }
            Op::Ast {
                src,
                addr,
                comps,
                offset,
                vertex,
            } => {
                if !offset.is_zero() || !vertex.is_zero() {
                    return Err("AST with an index register".into());
                }
                for i in 0..*comps {
                    let addr = addr + u16::from(i) * 4;
                    // a[0x5c] holds a per-primitive hint such as the shading
                    // rate, which nothing reads back; Lichii drops a store
                    // to it (lower_to_maxwell.h), and so does Smac.
                    if addr == ATTR_PRIMITIVE_HINT {
                        continue;
                    }
                    let target = self.output_attr(addr)?;
                    let v = self.reg(src.plus(i));
                    out.push(format!("{target} = smac_f({v});"));
                }
            }
            Op::Ipa {
                dst,
                addr,
                freq,
                centroid,
                offset,
            } => {
                if !offset.is_zero() {
                    return Err("IPA at an offset".into());
                }
                let v = self.interpolate(*addr, *freq, *centroid)?;
                self.assign(&mut out, *dst, v);
            }
            Op::Tex {
                dsts,
                srcs,
                handle,
                dim,
                mask,
                lod,
                scalar,
                dc,
                offset,
                gather,
                fetch,
                handle_ureg,
            } => {
                let handle = match handle_ureg {
                    Some(ureg) => self.ureg_handles.get(ureg).copied().ok_or_else(|| {
                        format!("a texture handle in UR{ureg} that no ULDC loads")
                    })?,
                    None => *handle,
                };
                self.tex(
                    &mut out,
                    *dsts,
                    *srcs,
                    handle,
                    *dim,
                    *mask,
                    TexMode {
                        lod: *lod,
                        scalar: *scalar,
                        dc: *dc,
                        offset: *offset,
                        gather: *gather,
                        fetch: *fetch,
                    },
                )?
            }
            Op::Txq {
                dsts,
                src,
                handle,
                mask,
            } => {
                let slot = self.texture(*handle, None, false)?;
                let lod = self.reg(*src);
                let dim = self.textures[handle].dim.unwrap_or(TexDim::D2);
                let mut values = Vec::new();
                for c in 0..4 {
                    if mask & (1 << c) == 0 {
                        continue;
                    }
                    values.push(match (c, dim) {
                        (0, _) => format!("t{slot}.get_width({lod})"),
                        (1, TexDim::D1 | TexDim::D1Array) => {
                            return Err("TXQ height of a 1D texture".into());
                        }
                        (1, _) => format!("t{slot}.get_height({lod})"),
                        (2, TexDim::D3) => format!("t{slot}.get_depth({lod})"),
                        (2, d) if d.is_array() => format!("t{slot}.get_array_size()"),
                        (2, _) => return Err("TXQ depth of a texture without depth".into()),
                        _ => format!("t{slot}.get_num_mip_levels()"),
                    });
                }
                let regs = [dsts[0], dsts[0].plus(1), dsts[1], dsts[1].plus(1)];
                for (i, v) in values.iter().enumerate() {
                    out.push(format!("uint q{i} = {v};"));
                }
                for (i, reg) in regs.into_iter().enumerate().take(values.len()) {
                    self.assign(&mut out, reg, format!("q{i}"));
                }
            }
            Op::Kill { .. } | Op::Bra { .. } | Op::Brx { .. } | Op::Exit { .. } => {
                unreachable!("branches end blocks")
            }
        }
        Ok(out)
    }

    /// Writes a load of `ty` from the 32-bit words `words` (expressions of
    /// the words at the address and after it; the address is in `address`).
    fn load(&mut self, out: &mut Vec<String>, dst: Reg, ty: MemType, words: &[String]) {
        match ty {
            MemType::B32 | MemType::B64 | MemType::B128 => {
                for (i, word) in words.iter().enumerate() {
                    out.push(format!("uint w{i} = {word};"));
                }
                for i in 0..words.len() {
                    self.assign(out, dst.plus(i as u8), format!("w{i}"));
                }
            }
            MemType::U8 | MemType::I8 | MemType::U16 | MemType::I16 => {
                let bits = if matches!(ty, MemType::U8 | MemType::I8) {
                    8
                } else {
                    16
                };
                let signed = matches!(ty, MemType::I8 | MemType::I16);
                let word = &words[0];
                let shift = "(uint(address & 3u) * 8u)";
                let v = if signed {
                    format!(
                        "uint(int({word} << ({} - {shift})) >> {})",
                        32 - bits,
                        32 - bits
                    )
                } else {
                    format!("(({word} >> {shift}) & {})", hex((1u32 << bits) - 1))
                };
                self.assign(out, dst, v);
            }
        }
    }

    fn iadd3(
        &mut self,
        out: &mut Vec<String>,
        dst: Reg,
        srcs: &[Src; 3],
        x: bool,
        carry_in: &[Pred; 2],
        carry_out: &[Pred; 2],
    ) -> Result<(), String> {
        // Each source adds its value; a negated source adds its bitwise
        // not, plus one without .X (two's complement). With .X the carry
        // predicates add one each.
        let mut terms = Vec::new();
        let mut plain = Vec::new();
        for src in srcs {
            let value = self.bits(src.operand)?;
            if src.abs {
                return Err("an absolute value modifier on an integer source".into());
            }
            plain.push(!src.neg && matches!(src.operand, Operand::Reg(r) if r.is_zero()));
            terms.push(match (src.neg, x) {
                (false, _) => format!("ulong({value})"),
                (true, true) => format!("ulong(~{value})"),
                (true, false) => format!("(ulong(~{value}) + 1ul)"),
            });
        }
        if x {
            for pred in carry_in {
                let p = self.pred(*pred);
                terms.push(format!("({p} ? 1ul : 0ul)"));
            }
        }
        let wants_carry = carry_out.iter().any(|p| !p.is_discard());
        if !wants_carry {
            let sum = terms.join(" + ");
            self.assign(out, dst, format!("uint({sum})"));
            return Ok(());
        }
        // The carry is unambiguous when it is 0 or 1: when one source is
        // zero, at most one other source is negated without .X, and at
        // most one carry predicate is added.
        let negated = srcs.iter().filter(|s| s.neg).count();
        if !carry_out[1].is_discard()
            || !plain.iter().any(|&p| p)
            || (!x && negated > 1)
            || (x && !carry_in[1].is_false())
        {
            return Err("IADD3 carry output of three operands".into());
        }
        out.push(format!("ulong v = {};", terms.join(" + ")));
        self.assign(out, dst, "uint(v)".into());
        if let Some(p) = self.pred_dst(carry_out[0]) {
            out.push(format!("{p} = (v >> 32) != 0ul;"));
        }
        Ok(())
    }

    /// The expression of an input attribute of the vertex stage.
    fn input_attr(&mut self, addr: u16) -> Result<String, String> {
        if self.stage != Stage::Vertex {
            return Err(format!("ALD of input {addr:#x} outside the vertex stage"));
        }
        match addr {
            ATTR_GENERIC..ATTR_GENERIC_END => {
                let n = ((addr - ATTR_GENERIC) / 16) as u8;
                self.attributes.insert(n);
                Ok(format!("smac_u(in.a{n}[{}])", (addr / 4) % 4))
            }
            ATTR_VERTEX_ID => {
                self.vertex_id = true;
                Ok("smac_vertex_id".into())
            }
            ATTR_INSTANCE_ID => {
                self.instance_id = true;
                Ok("smac_instance_id".into())
            }
            _ => Err(format!("input attribute {addr:#x}")),
        }
    }

    /// The lvalue of an output attribute of the vertex stage.
    fn output_attr(&mut self, addr: u16) -> Result<String, String> {
        if self.stage != Stage::Vertex {
            return Err(format!(
                "output attribute {addr:#x} outside the vertex stage"
            ));
        }
        match addr {
            ATTR_POINT_SIZE => {
                self.point_size = true;
                Ok("out.point_size".into())
            }
            ATTR_POSITION..ATTR_GENERIC => Ok(format!("out.position[{}]", (addr / 4) % 4)),
            ATTR_GENERIC..ATTR_GENERIC_END => {
                let n = ((addr - ATTR_GENERIC) / 16) as u8;
                self.varyings_out.insert(n);
                Ok(format!("out.v{n}[{}]", (addr / 4) % 4))
            }
            _ => Err(format!("output attribute {addr:#x}")),
        }
    }

    /// The expression of an IPA. On SM70 and later IPA does not divide by
    /// w: a perspective input reads its value divided by the clip w,
    /// interpolated in screen space, and the program multiplies by the
    /// reciprocal of the interpolated 1/w that the position w reads (Mesa
    /// NAK `nak_nir_lower_fs_inputs.c`, `interp_fs_input` and
    /// `load_frag_w`). Metal interpolates the input with perspective, so
    /// the translation multiplies it by the interpolated 1/w.
    fn interpolate(
        &mut self,
        addr: u16,
        freq: InterpFreq,
        centroid: bool,
    ) -> Result<String, String> {
        if self.stage != Stage::Pixel {
            return Err("IPA outside the pixel stage".into());
        }
        // Smac renders without multisampling, so the centroid of a pixel
        // is its center.
        let _ = centroid;
        match addr {
            0x70..0x7c => Ok(format!("smac_u(in.position[{}])", (addr / 4) % 4)),
            0x7c => {
                self.inv_w = true;
                Ok("smac_u(in.smac_inv_w)".into())
            }
            ATTR_GENERIC..ATTR_GENERIC_END => {
                let n = ((addr - ATTR_GENERIC) / 16) as u8;
                let c = usize::from((addr / 4) % 4);
                let interpolation = match self.header.pixel_inputs[usize::from(n)][c] {
                    PixelImap::Unused => {
                        return Err(format!(
                            "IPA of input {addr:#x}, which the header does not map"
                        ));
                    }
                    PixelImap::Constant => Interpolation::Flat,
                    PixelImap::Perspective => Interpolation::Perspective,
                    PixelImap::ScreenLinear => Interpolation::Linear,
                };
                if freq == InterpFreq::Constant && interpolation != Interpolation::Flat {
                    return Err(format!("IPA.CONSTANT of the interpolated input {addr:#x}"));
                }
                let varying = self.varyings_in.entry(n).or_insert(Varying {
                    interpolation,
                    centroid,
                });
                if varying.interpolation != interpolation || varying.centroid != centroid {
                    return Err(format!("input vector {n} is read with two interpolations"));
                }
                Ok(if interpolation == Interpolation::Perspective {
                    self.inv_w = true;
                    format!("smac_u(in.v{n}[{c}] * in.smac_inv_w)")
                } else {
                    format!("smac_u(in.v{n}[{c}])")
                })
            }
            // NAK_ATTR_FRONT_FACE (nak_private.h): all ones for a front
            // face.
            ATTR_FRONT_FACE => {
                self.front_facing = true;
                Ok("(smac_front_facing ? 0xffffffffu : 0u)".into())
            }
            _ => Err(format!("IPA of attribute {addr:#x}")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tex(
        &mut self,
        out: &mut Vec<String>,
        dsts: [Reg; 2],
        srcs: [Reg; 2],
        handle: TexHandle,
        dim: TexDim,
        mask: u8,
        mode: TexMode,
    ) -> Result<(), String> {
        let TexMode {
            lod,
            scalar,
            dc,
            offset,
            gather,
            fetch,
        } = mode;
        // The operands (Mesa NAK `nak_nir_lower_tex.c`, `lower_tex`): the
        // first register vector holds the array index and the coordinates,
        // the second the level of detail or bias and the depth reference.
        // In the scalar form (`try_scalarize_tex`) the whole list is split:
        // the first half, rounded up, in the first vector.
        let first_count = usize::from(dim.is_array()) + dim.coords();
        let second_count = usize::from(matches!(lod, LodMode::Bias | LodMode::Lod))
            + usize::from(offset)
            + usize::from(dc);
        let total = first_count + second_count;
        let (in_first, in_second) = if scalar {
            if total > 4 {
                return Err("TEX.SCR with more than four operands".into());
            }
            (total.div_ceil(2), total / 2)
        } else {
            (first_count, second_count)
        };
        let mut regs = Vec::new();
        for i in 0..in_first {
            regs.push(srcs[0].plus(i as u8));
        }
        for i in 0..in_second {
            regs.push(srcs[1].plus(i as u8));
        }
        let mut names: Vec<String> = regs.into_iter().map(|r| self.reg(r)).collect();
        let array = dim.is_array().then(|| names.remove(0));
        // A fetch (TLD) takes integer coordinates and level.
        let coords: Vec<String> = names
            .drain(..dim.coords())
            .map(|n| if fetch { n } else { format!("smac_f({n})") })
            .collect();
        let level = match lod {
            LodMode::Bias | LodMode::Lod if fetch => Some(names.remove(0)),
            LodMode::Bias | LodMode::Lod => Some(format!("smac_f({})", names.remove(0))),
            _ => None,
        };
        // The packed offsets: 4 signed bits a coordinate, or 8 for TLD4.
        let offset = if offset {
            if matches!(dim, TexDim::Cube | TexDim::CubeArray) {
                return Err("TEX offsets of a cube texture".into());
            }
            let packed = names.remove(0);
            let bits = if gather.is_some() { 8 } else { 4 };
            let parts: Vec<String> = (0..dim.coords())
                .map(|i| {
                    format!(
                        "(int({packed} << {}) >> {})",
                        32 - bits * (i + 1),
                        32 - bits
                    )
                })
                .collect();
            Some(match parts.len() {
                1 => parts[0].clone(),
                n => format!("int{n}({})", parts.join(", ")),
            })
        } else {
            None
        };
        let reference = dc.then(|| format!("smac_f({})", names.remove(0)));
        let slot = self.texture(handle, Some(dim), dc)?;
        if fetch {
            let n = coords.len();
            let vector = if n == 1 {
                "uint".to_string()
            } else {
                format!("uint{n}")
            };
            let signed = if n == 1 {
                "int".to_string()
            } else {
                format!("int{n}")
            };
            let joined = coords.join(", ");
            let coord = match &offset {
                Some(offset) => format!("{vector}({signed}({joined}) + {offset})"),
                None => format!("{vector}({joined})"),
            };
            let mut args = vec![coord];
            args.extend(array);
            if !matches!(dim, TexDim::D1 | TexDim::D1Array) {
                args.push(level.unwrap_or_else(|| "0u".into()));
            }
            out.push(format!("float4 t = t{slot}.read({});", args.join(", ")));
            self.write_tex(out, dsts, mask);
            return Ok(());
        }
        let coord = match coords.len() {
            1 => coords[0].clone(),
            n => format!("float{n}({})", coords.join(", ")),
        };
        let mut args = vec![format!("s{slot}"), coord];
        if let Some(array) = array {
            args.push(array);
        }
        if let Some(reference) = reference {
            args.push(reference);
        }
        if let Some(component) = gather {
            // Metal gather: the offset, then the component (not for the
            // depth compare form); 2D forms need an offset before the
            // component.
            let cube = matches!(dim, TexDim::Cube | TexDim::CubeArray);
            match offset {
                Some(offset) => args.push(offset),
                None if !cube && !dc => args.push("int2(0)".into()),
                None => {}
            }
            let call = if dc {
                format!("t{slot}.gather_compare({})", args.join(", "))
            } else {
                let component = ["x", "y", "z", "w"][usize::from(component)];
                format!(
                    "t{slot}.gather({}, component::{component})",
                    args.join(", ")
                )
            };
            out.push(format!("float4 t = {call};"));
            self.write_tex(out, dsts, mask);
            return Ok(());
        }
        let vertex = self.stage == Stage::Vertex;
        let one_d = matches!(dim, TexDim::D1 | TexDim::D1Array);
        match (lod, level) {
            (LodMode::Auto, _) if vertex && !one_d => args.push("level(0.0f)".into()),
            (LodMode::Auto, _) => {}
            (LodMode::Zero, _) if one_d => {}
            (LodMode::Zero, _) => args.push("level(0.0f)".into()),
            (_, _) if one_d => return Err("TEX of a 1D texture with a level of detail".into()),
            (LodMode::Lod, Some(l)) => args.push(format!("level({l})")),
            (LodMode::Bias, Some(_)) if vertex => {
                return Err("TEX with a bias in the vertex stage".into());
            }
            (LodMode::Bias, Some(b)) => args.push(format!("bias({b})")),
            _ => unreachable!("levels come with their modes"),
        }
        // Metal takes the offset after the level options.
        args.extend(offset);
        let call = if dc {
            if mask != 1 {
                return Err(format!("TEX.DC with the component mask {mask:#x}"));
            }
            format!(
                "float4(t{slot}.sample_compare({}), 0.0f, 0.0f, 0.0f)",
                args.join(", ")
            )
        } else {
            format!("t{slot}.sample({})", args.join(", "))
        };
        out.push(format!("float4 t = {call};"));
        self.write_tex(out, dsts, mask);
        Ok(())
    }

    /// Writes the components of the texture result `t` of `mask`.
    fn write_tex(&mut self, out: &mut Vec<String>, dsts: [Reg; 2], mask: u8) {
        // The components in the mask go, packed, to the first destination
        // pair and then to the second (Mesa NAK `from_nir.rs`, texture
        // destinations: "On Volta and later, the destination is split in
        // two").
        let targets = [dsts[0], dsts[0].plus(1), dsts[1], dsts[1].plus(1)];
        let mut next = 0;
        for c in 0..4 {
            if mask & (1 << c) != 0 {
                let component = ["x", "y", "z", "w"][c];
                self.assign(out, targets[next], format!("smac_u(t.{component})"));
                next += 1;
            }
        }
    }

    /// Writes the statements of `lines` under the guard `guard`.
    fn guarded(&mut self, guard: Pred, lines: &[String]) {
        if lines.is_empty() || guard.is_false() {
            return;
        }
        if guard.is_true() && lines.len() == 1 {
            self.line(&lines[0]);
            return;
        }
        if guard.is_true() {
            self.line("{");
        } else {
            let g = self.pred(guard);
            self.line(&format!("if ({g}) {{"));
        }
        self.indent += 1;
        for line in lines {
            self.line(line);
        }
        self.indent -= 1;
        self.line("}");
    }

    /// The statements that end the program.
    fn exit(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.stage == Stage::Pixel {
            // Outputs are in registers at the exit: four for each color
            // target with a component in the header, then the sample mask
            // and the depth (Mesa NAK `from_nir.rs`,
            // `nir_intrinsic_copy_fs_outputs_nv`, and `assign_regs.rs`,
            // `Op::RegOut`, which places source i in register i).
            let mut reg = 0u8;
            for (i, &target) in self.header.targets.iter().enumerate() {
                if target == 0 {
                    continue;
                }
                let names: Vec<String> = (0..4).map(|c| self.reg(Reg::Gpr(reg + c))).collect();
                let floats: Vec<String> = names.iter().map(|n| format!("smac_f({n})")).collect();
                out.push(format!("out.c{i} = float4({});", floats.join(", ")));
                reg += 4;
            }
            if self.header.sample_mask_out {
                let mask = self.reg(Reg::Gpr(reg));
                out.push(format!("out.sample_mask = {mask};"));
            }
            if self.header.depth_out {
                let depth = self.reg(Reg::Gpr(reg + 1));
                out.push(format!("out.depth = smac_f({depth});"));
            }
            out.push(self.ret.into());
        } else {
            out.push("return smac_vertex_end(out);".into());
        }
        out
    }

    /// Emits a block. `next` is the offset of the block after it.
    fn block(
        &mut self,
        block: &Block,
        next: Option<u32>,
        dispatch: bool,
    ) -> Result<(), ShaderError> {
        let mut ended = false;
        for instr in &block.instrs {
            let error = |what: String| ShaderError::Unsupported {
                offset: instr.offset,
                opcode: instr.opcode,
                what,
            };
            match &instr.op {
                Op::Bra { target, cond } => {
                    if is_end(instr) {
                        // The branch to itself that ends the program: a
                        // thread that reaches it returns.
                        let lines = self.exit();
                        self.guarded(Pred::TRUE, &lines);
                        ended = true;
                        continue;
                    }
                    let lines = vec![format!("smac_pc = {}; continue;", hex(*target))];
                    let cond = self.pred(*cond);
                    if cond == "true" {
                        self.guarded(instr.guard, &lines);
                        ended = instr.guard.is_true();
                    } else if cond != "false" {
                        let g = self.pred(instr.guard);
                        self.line(&format!("if ({g} && {cond}) {{"));
                        self.indent += 1;
                        self.line(&lines[0]);
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Op::Brx { reg, base } => {
                    let r = self.reg(*reg);
                    let line = format!("smac_pc = uint(int({r}) + {base}); continue;");
                    self.guarded(instr.guard, &[line]);
                    ended = instr.guard.is_true();
                }
                Op::Exit { cond } | Op::Kill { cond } => {
                    let mut lines = Vec::new();
                    if matches!(instr.op, Op::Kill { .. }) {
                        if self.stage != Stage::Pixel {
                            return Err(error("KILL outside the pixel stage".into()));
                        }
                        lines.push("discard_fragment();".to_string());
                        lines.push(self.ret.into());
                    } else {
                        lines = self.exit();
                    }
                    let c = self.pred(*cond);
                    let g = self.pred(instr.guard);
                    let always = c == "true" && g == "true";
                    if always {
                        self.guarded(Pred::TRUE, &lines);
                        ended = true;
                    } else if c != "false" && g != "false" {
                        self.line(&format!("if ({g} && {c}) {{"));
                        self.indent += 1;
                        for line in &lines {
                            self.line(line);
                        }
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                _ => {
                    let lines = self.instr(instr).map_err(error)?;
                    self.guarded(instr.guard, &lines);
                }
            }
            if ended {
                break;
            }
        }
        if !ended {
            let last = block.instrs.last().expect("a block has instructions");
            let Some(next) = next else {
                return Err(ShaderError::Unsupported {
                    offset: last.offset,
                    opcode: last.opcode,
                    what: "the code runs past its end".into(),
                });
            };
            if dispatch {
                self.line(&format!("smac_pc = {}; continue;", hex(next)));
            }
        }
        Ok(())
    }
}

fn round_fn(round: Round) -> &'static str {
    match round {
        Round::NearestEven => "rint",
        Round::Floor => "floor",
        Round::Ceil => "ceil",
        Round::Trunc => "trunc",
    }
}

fn bool_op(op: BoolOp, a: &str, b: &str) -> String {
    match op {
        BoolOp::And => format!("({a} && {b})"),
        BoolOp::Or => format!("({a} || {b})"),
        BoolOp::Xor => format!("({a} != {b})"),
    }
}

fn float_cmp(cmp: FloatCmp, a: &str, b: &str) -> String {
    // Ordered comparisons are false with a NaN; unordered ones true.
    let ordered = |op: &str| format!("({a} {op} {b})");
    let unordered = |op: &str| format!("!({a} {op} {b})");
    match cmp {
        FloatCmp::Lt => ordered("<"),
        FloatCmp::Eq => ordered("=="),
        FloatCmp::Le => ordered("<="),
        FloatCmp::Gt => ordered(">"),
        FloatCmp::Ne => format!("({a} != {b} && !isunordered({a}, {b}))"),
        FloatCmp::Ge => ordered(">="),
        FloatCmp::Num => format!("!isunordered({a}, {b})"),
        FloatCmp::Nan => format!("isunordered({a}, {b})"),
        FloatCmp::Ltu => unordered(">="),
        FloatCmp::Equ => format!("({a} == {b} || isunordered({a}, {b}))"),
        FloatCmp::Leu => unordered(">"),
        FloatCmp::Gtu => unordered("<="),
        FloatCmp::Neu => format!("({a} != {b})"),
        FloatCmp::Geu => unordered("<"),
    }
}

fn int_cmp(cmp: IntCmp, a: &str, b: &str) -> String {
    match cmp {
        IntCmp::False => "false".into(),
        IntCmp::Lt => format!("({a} < {b})"),
        IntCmp::Eq => format!("({a} == {b})"),
        IntCmp::Le => format!("({a} <= {b})"),
        IntCmp::Gt => format!("({a} > {b})"),
        IntCmp::Ne => format!("({a} != {b})"),
        IntCmp::Ge => format!("({a} >= {b})"),
        IntCmp::True => "true".into(),
    }
}

/// The expression of a LOP3 lookup table over `a`, `b` and `c`. Bit
/// `a << 2 | b << 1 | c` of the table is the result for those input bits
/// (Mesa NAK ir.rs, `LogicOp3::SRC_MASKS` = 0xf0, 0xcc, 0xaa).
fn lop3(lut: u8) -> String {
    match lut {
        0x00 => return "0u".into(),
        0xff => return "0xffffffffu".into(),
        0xf0 => return "a".into(),
        0xcc => return "b".into(),
        0xaa => return "c".into(),
        0xc0 => return "(a & b)".into(),
        0xa0 => return "(a & c)".into(),
        0x88 => return "(b & c)".into(),
        0xfc => return "(a | b)".into(),
        0xfa => return "(a | c)".into(),
        0xee => return "(b | c)".into(),
        0x3c => return "(a ^ b)".into(),
        0x5a => return "(a ^ c)".into(),
        0x66 => return "(b ^ c)".into(),
        0x96 => return "(a ^ b ^ c)".into(),
        0x80 => return "(a & b & c)".into(),
        0xfe => return "(a | b | c)".into(),
        _ => {}
    }
    let terms: Vec<String> = (0..8)
        .filter(|i| lut & (1 << i) != 0)
        .map(|i| {
            let a = if i & 4 != 0 { "a" } else { "~a" };
            let b = if i & 2 != 0 { "b" } else { "~b" };
            let c = if i & 1 != 0 { "c" } else { "~c" };
            format!("({a} & {b} & {c})")
        })
        .collect();
    format!("({})", terms.join(" | "))
}

fn texture_type(dim: TexDim, depth: bool) -> (&'static str, TextureKind) {
    match (dim, depth) {
        (TexDim::D1, _) => ("texture1d<float>", TextureKind::D1),
        (TexDim::D1Array, _) => ("texture1d_array<float>", TextureKind::D1Array),
        (TexDim::D2, false) => ("texture2d<float>", TextureKind::D2),
        (TexDim::D2, true) => ("depth2d<float>", TextureKind::Depth2D),
        (TexDim::D2Array, false) => ("texture2d_array<float>", TextureKind::D2Array),
        (TexDim::D2Array, true) => ("depth2d_array<float>", TextureKind::Depth2DArray),
        (TexDim::D3, _) => ("texture3d<float>", TextureKind::D3),
        (TexDim::Cube, false) => ("texturecube<float>", TextureKind::Cube),
        (TexDim::Cube, true) => ("depthcube<float>", TextureKind::DepthCube),
        (TexDim::CubeArray, false) => ("texturecube_array<float>", TextureKind::CubeArray),
        (TexDim::CubeArray, true) => ("depthcube_array<float>", TextureKind::DepthCubeArray),
    }
}

/// Translates the code of a program with the header `header`.
pub fn emit(stage: Stage, header: &Header, code: &Code) -> Result<Translation, ShaderError> {
    let mut e = Emitter::new(stage, header);
    let dispatch = code.blocks.len() > 1;
    if dispatch {
        e.indent = 3;
    }
    for (i, block) in code.blocks.iter().enumerate() {
        let next = code.blocks.get(i + 1).map(|b| b.start);
        if dispatch {
            e.indent = 2;
            e.line(&format!("case {}: {{", hex(block.start)));
            e.indent = 3;
        }
        e.block(block, next, dispatch)?;
        if dispatch {
            e.indent = 2;
            e.line("}");
        }
    }
    let body = std::mem::take(&mut e.body);
    Ok(finish(e, body, dispatch, code))
}

fn finish(mut e: Emitter<'_>, body: String, dispatch: bool, code: &Code) -> Translation {
    let mut msl = String::from(PRELUDE);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let vertex = e.stage == Stage::Vertex;
    // The vertex outputs: the position, the generic vectors of the header
    // and of the program, the point size, and the interpolated 1/w for the
    // pixel stage.
    if vertex {
        for (n, &mask) in e.header.vtg_outputs.iter().enumerate() {
            if mask != 0 {
                e.varyings_out.insert(n as u8);
            }
        }
        for (n, &mask) in e.header.vtg_inputs.iter().enumerate() {
            if mask != 0 {
                e.attributes.insert(n as u8);
            }
        }
        e.vertex_id |= e.header.reads_vertex_id;
        e.instance_id |= e.header.reads_instance_id;
        if !e.attributes.is_empty() {
            msl.push_str("\nstruct SmacVertexIn {\n");
            for n in &e.attributes {
                let _ = writeln!(msl, "    float4 a{n} [[attribute({n})]];");
                inputs.push(Input::Attribute(u32::from(*n)));
            }
            msl.push_str("};\n");
        }
        if e.vertex_id {
            inputs.push(Input::VertexId);
        }
        if e.instance_id {
            inputs.push(Input::InstanceId);
        }
        msl.push_str("\nstruct SmacVertexOut {\n    float4 position [[position]];\n");
        outputs.push(Output::Position);
        for n in &e.varyings_out {
            let _ = writeln!(msl, "    float4 v{n} [[user(locn{n})]];");
            outputs.push(Output::Varying(u32::from(*n)));
        }
        if e.point_size {
            msl.push_str("    float point_size [[point_size]];\n");
            outputs.push(Output::PointSize);
        }
        msl.push_str("    float smac_inv_w [[user(smac_inv_w)]];\n};\n");
        msl.push_str(
            "\nstatic SmacVertexOut smac_vertex_end(SmacVertexOut out) {\n    \
             if (smac_depth_fix) {\n        \
             out.position.z = (out.position.z + out.position.w) * 0.5f;\n    \
             }\n    if (smac_y_fix) {\n        out.position.y = -out.position.y;\n    }\n    \
             out.smac_inv_w = 1.0f / out.position.w;\n    return out;\n}\n",
        );
    } else {
        msl.push_str("\nstruct SmacFragmentIn {\n    float4 position [[position]];\n");
        for (n, varying) in &e.varyings_in {
            let qualifier = match (varying.interpolation, varying.centroid) {
                (Interpolation::Flat, _) => "flat",
                (Interpolation::Perspective, false) => "center_perspective",
                (Interpolation::Perspective, true) => "centroid_perspective",
                (Interpolation::Linear, false) => "center_no_perspective",
                (Interpolation::Linear, true) => "centroid_no_perspective",
            };
            let _ = writeln!(msl, "    float4 v{n} [[user(locn{n}), {qualifier}]];");
            inputs.push(Input::Varying {
                location: u32::from(*n),
                interpolation: varying.interpolation,
                centroid: varying.centroid,
            });
        }
        if e.inv_w {
            msl.push_str("    float smac_inv_w [[user(smac_inv_w), center_no_perspective]];\n");
        }
        msl.push_str("};\n");
        if e.ret == "return out;" {
            msl.push_str("\nstruct SmacFragmentOut {\n");
            for (i, &target) in e.header.targets.iter().enumerate() {
                if target != 0 {
                    let _ = writeln!(msl, "    float4 c{i} [[color({i})]];");
                    outputs.push(Output::Color(i as u32));
                }
            }
            if e.header.sample_mask_out {
                msl.push_str("    uint sample_mask [[sample_mask]];\n");
                outputs.push(Output::SampleMask);
            }
            if e.header.depth_out {
                msl.push_str("    float depth [[depth(any)]];\n");
                outputs.push(Output::Depth);
            }
            msl.push_str("};\n");
        }
    }
    // The parameters: inputs, constant buffers, the global memory table and
    // the textures.
    let mut params = Vec::new();
    if vertex {
        if !e.attributes.is_empty() {
            params.push("SmacVertexIn in [[stage_in]]".to_string());
        }
        if e.vertex_id {
            params.push("uint smac_vertex_id [[vertex_id]]".into());
        }
        if e.instance_id {
            params.push("uint smac_instance_id [[instance_id]]".into());
        }
    } else {
        params.push("SmacFragmentIn in [[stage_in]]".into());
        if e.simd_lane {
            params.push("uint smac_simd_lane [[thread_index_in_simdgroup]]".into());
        }
        if e.quad_lane {
            params.push("uint smac_quad_lane [[thread_index_in_quadgroup]]".into());
        }
        if e.front_facing {
            params.push("bool smac_front_facing [[front_facing]]".into());
        }
    }
    let constant_buffers: Vec<u32> = e.cbufs.iter().map(|&i| u32::from(i)).collect();
    for (slot, index) in e.cbufs.iter().enumerate() {
        params.push(format!("constant uint* cb{index} [[buffer({slot})]]"));
    }
    let mut buffer_slots = constant_buffers.len() as u32;
    let global_memory_buffer = e.global.then(|| {
        params.push(format!(
            "constant ulong4* smac_global [[buffer({buffer_slots})]]"
        ));
        buffer_slots += 1;
        buffer_slots - 1
    });
    let mut textures: Vec<(TexHandle, Texture)> =
        e.textures.iter().map(|(h, t)| (*h, *t)).collect();
    textures.sort_by_key(|(_, t)| t.slot);
    let mut texture_bindings = Vec::new();
    for (handle, texture) in &textures {
        let (ty, kind) = texture_type(texture.dim.unwrap_or(TexDim::D2), texture.depth);
        let slot = texture.slot;
        params.push(format!("{ty} t{slot} [[texture({slot})]]"));
        params.push(format!("sampler s{slot} [[sampler({slot})]]"));
        texture_bindings.push(TextureBinding {
            slot,
            cbuf: u32::from(handle.cbuf),
            offset: u32::from(handle.offset),
            kind,
        });
    }
    let (qualifier, ret_type) = match (vertex, e.ret) {
        (true, _) => ("vertex", "SmacVertexOut"),
        (false, "return;") => ("fragment", "void"),
        (false, _) => ("fragment", "SmacFragmentOut"),
    };
    let _ = write!(msl, "\n{qualifier} {ret_type} {ENTRY}(");
    msl.push_str(&params.join(",\n        "));
    msl.push_str(") {\n");
    if ret_type != "void" {
        let _ = writeln!(msl, "    {ret_type} out = {{}};");
    }
    let names = |prefix: &str, set: &BTreeSet<u8>, ty: &str, init: &str| -> String {
        if set.is_empty() {
            return String::new();
        }
        let list: Vec<String> = set
            .iter()
            .map(|i| format!("{prefix}{i} = {init}"))
            .collect();
        format!("    {ty} {};\n", list.join(", "))
    };
    msl.push_str(&names("r", &e.gprs, "uint", "0u"));
    msl.push_str(&names("u", &e.ugprs, "uint", "0u"));
    msl.push_str(&names("p", &e.preds, "bool", "false"));
    msl.push_str(&names("up", &e.upreds, "bool", "false"));
    if dispatch {
        let start = code.blocks[0].start;
        let _ = writeln!(msl, "    uint smac_pc = {};", hex(start));
        msl.push_str("    while (true) {\n        switch (smac_pc) {\n");
        msl.push_str(&body);
        let _ = writeln!(msl, "        default:\n            {}", e.ret);
        msl.push_str("        }\n    }\n");
    } else {
        msl.push_str(&body);
    }
    msl.push_str("}\n");
    Translation {
        msl,
        entry: ENTRY.into(),
        inputs,
        outputs,
        constant_buffers,
        global_memory_buffer,
        constant_buffer_extents: e
            .cbufs
            .iter()
            .map(|index| e.cbuf_extents.get(index).copied().flatten())
            .collect(),
        global_pointers: e
            .pointers
            .iter()
            .map(|&(index, offset)| (u32::from(index), u32::from(offset)))
            .collect(),
        buffer_slots,
        textures: texture_bindings,
    }
}
