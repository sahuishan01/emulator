//! Structured Maxwell instruction decoder (fields only, no semantics).
//!
//! Turns 64-bit instruction words into typed operands so the translator can
//! work on fields instead of raw bit masks. Field positions are written from
//! memory of the public instruction-encoding descriptions and are unverified
//! until real programs translate and render correctly. Anything outside the
//! listed forms is `Unsupported`; nothing is guessed or skipped.

/// Predicate register 7 is PT (always true).
pub const PT: u8 = 7;
/// Register 255 is RZ (reads zero, writes discarded).
pub const RZ: u8 = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pred {
    pub index: u8,
    pub negate: bool,
}
impl Pred {
    fn at(word: u64, bit: u32) -> Self {
        Pred {
            index: field(word, bit, 3) as u8,
            negate: field(word, bit + 3, 1) != 0,
        }
    }
    pub fn is_always(self) -> bool {
        self.index == PT && !self.negate
    }
}

/// Second ALU source (operand B), selected by the encoding form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Reg(u8),
    /// c[bank][offset], offset in bytes.
    Cbuf {
        bank: u8,
        offset: u32,
    },
    /// 20-bit immediate: bits 0..18 from the word, bit 19 is the sign bit
    /// (word bit 56). Float forms use it as the top 20 bits of an f32.
    Imm20(u32),
}
impl Source {
    /// The f32 bit pattern of a float-form immediate.
    pub fn imm_f32_bits(imm: u32) -> u32 {
        imm << 12
    }
    /// Sign-extended integer immediate.
    pub fn imm_i32(imm: u32) -> i32 {
        ((imm << 12) as i32) >> 12
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MufuOp {
    Cos,
    Sin,
    Ex2,
    Lg2,
    Rcp,
    Rsq,
    Rcp64h,
    Rsq64h,
    Sqrt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XmadMode {
    /// c used as is.
    Full,
    /// c & 0xffff.
    Lo,
    /// c >> 16.
    Hi,
    /// CSFU corrects the addend for negative nonzero factors (envytools Maxwell integer reference).
    Csfu,
    /// c + (b << 16).
    Bcc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfOp {
    Add {
        out: u8,
        sat: bool,
    },
    Compare {
        cmp: u8,
        bop: u8,
        c: Pred,
        both: bool,
    },
}

/// One operand of packed binary16 arithmetic. `mode` picks its two lanes:
/// 0 both halves, 1 one binary32 value, 2 low half twice, 3 high half twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HalfArg {
    pub bits: HalfBits,
    pub mode: u8,
    pub neg: bool,
    pub abs: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfBits {
    Source(Source),
    /// Both lanes of an immediate, already packed.
    Word(u32),
}

/// How three words are added.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sum3 {
    /// Of what is added, after taking the half.
    pub neg: [bool; 3],
    /// The whole word, its low half or its high half.
    pub half: [u8; 3],
    /// The sum of the first two as it is, 16 bits to the right with the carry
    /// of that sum, or 16 bits to the left.
    pub shift: u8,
}
impl Sum3 {
    /// Of a negated operand it is not known what carry goes to the right.
    pub fn known(self) -> bool {
        self.half.iter().all(|&h| h < 3)
            && (self.shift < 3)
            && !(self.shift == 1 && (self.neg[0] || self.neg[1]))
    }
    /// Whether it only adds and subtracts whole words.
    pub fn whole(self) -> bool {
        self.half == [0; 3] && self.shift == 0
    }
    pub fn add(self, parts: [u32; 3]) -> u32 {
        let part = |i: usize| {
            let v = match self.half[i] {
                0 => parts[i],
                1 => parts[i] & 0xffff,
                _ => parts[i] >> 16,
            };
            if self.neg[i] {
                v.wrapping_neg()
            } else {
                v
            }
        };
        let (a, b) = (part(0), part(1));
        let first = match self.shift {
            0 => a.wrapping_add(b),
            1 => ((u64::from(a) + u64::from(b)) >> 16) as u32,
            _ => a.wrapping_add(b) << 16,
        };
        first.wrapping_add(part(2))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    /// Only compute programs decode to these; see [`crate::compute`].
    Compute(crate::compute::Op),
    /// Packed `a * b + c`, `a * b` without `c`, or `a + c` without `b`.
    /// `out`: 0 both lanes, 1 low lane as binary32, 2 and 3 merge one half.
    HalfMad {
        d: u8,
        a: HalfArg,
        b: Option<HalfArg>,
        c: Option<HalfArg>,
        out: u8,
        sat: bool,
        flush: bool,
        fmz: bool,
    },
    /// Direct per-vertex attribute transfer. No relative indexing.
    VertexAttribute {
        store: bool,
        first: u8,
        attr: u16,
        count: u8,
    },
    /// Wait on the per-invocation dependency scoreboard.
    Depbar,
    /// Size of a bound 2D texture at the selected mip level, packed XY results.
    TextureSize {
        lod: u8,
        d: u8,
        handle: u16,
        mask: u8,
    },
    LoadConstant {
        d: u8,
        a: u8,
        bank: u8,
        offset: i16,
        size: u8,
    },
    HalfPair {
        d: u8,
        a: u8,
        b: Source,
        mode_a: u8,
        mode_b: u8,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
        flush: bool,
        op: HalfOp,
    },
    SurfaceMax {
        value: u8,
        coord: u8,
        handle_reg: u8,
    },
    SurfaceStore {
        value: u8,
        coord: u8,
        dimension: u8,
        raw: bool,
        mask: u8,
        bounds: u8,
        handle: Option<u16>,
        handle_reg: u8,
    },
    /// Predicated fragment discard without a condition-code test.
    Kill,
    Nop,
    /// Condition code test in bits 0..4 (0xf = always).
    Exit {
        cc: u8,
    },
    /// Target is a byte offset relative to the next instruction.
    Bra {
        cc: u8,
        offset: i32,
    },
    /// Indirect branch: like `Bra`, plus the signed byte offset in register `a`.
    Brx {
        cc: u8,
        a: u8,
        offset: i32,
    },
    Ssy {
        offset: i32,
    },
    Sync {
        cc: u8,
    },
    /// Push a loop-break target.
    Pbk {
        offset: i32,
    },
    /// Leave to the innermost break target, dropping SSY entries above it.
    Brk {
        cc: u8,
    },
    Mov {
        d: u8,
        b: Source,
        lanes: u8,
    },
    Mov32i {
        d: u8,
        imm: u32,
        lanes: u8,
    },
    Fadd {
        /// Whether the result sets the condition codes.
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
        sat: bool,
    },
    Fmul {
        /// Whether the result sets the condition codes.
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        neg_b: bool,
        sat: bool,
        scale: u8,
        /// A zero or subnormal factor makes the product zero, even against
        /// infinity or NaN.
        fmz: bool,
    },
    /// d = a * b + c.
    Ffma {
        /// Whether the result sets the condition codes.
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        c: Source,
        neg_b: bool,
        neg_c: bool,
        sat: bool,
        fmz: bool,
    },
    /// min when `pred` is true, max otherwise.
    Fmnmx {
        d: u8,
        a: u8,
        b: Source,
        pred: Pred,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
    },
    Isetp {
        p: u8,
        q: u8,
        a: u8,
        b: Source,
        signed: bool,
        cmp: u8,
        bop: u8,
        c: Pred,
    },
    Bfe {
        d: u8,
        a: u8,
        b: Source,
        signed: bool,
        reverse: bool,
    },
    /// Insert the low bits of A into C. B holds the position in bits 0..8 and
    /// the width in bits 8..16.
    Bfi {
        d: u8,
        a: u8,
        b: Source,
        c: Source,
    },
    Imnmx {
        d: u8,
        a: u8,
        b: Source,
        signed: bool,
        pred: Pred,
    },
    /// p = (a cmp b) bop c; q = !(a cmp b) bop c.
    Fsetp {
        p: u8,
        q: u8,
        a: u8,
        b: Source,
        cmp: u8,
        bop: u8,
        c: Pred,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
    },
    /// p = (a bop1 b) bop2 c; q = (!(a bop1 b)) bop2 c.
    Psetp {
        p: u8,
        q: u8,
        a: Pred,
        b: Pred,
        c: Pred,
        bop1: u8,
        bop2: u8,
    },
    /// Predicate i = bit i of the selected byte of `a`, for each i set in the mask `b`. The other
    /// predicates keep their value.
    R2p {
        a: u8,
        /// Right shift that selects the source byte: 0, 8, 16 or 24.
        shift: u8,
        b: Source,
    },
    /// Each pixel of a quad adds or subtracts its own two values, depending on
    /// its place in the quad. See [`Environment::quad_place`](crate::exec::Environment::quad_place).
    Fswzadd {
        d: u8,
        a: u8,
        b: u8,
        /// Rows decide instead of columns.
        rows: bool,
    },
    /// Read a register of the system, not of the program.
    S2r {
        d: u8,
        register: u8,
    },
    /// Take the register of another lane. `lane` and `limit` choose which.
    Shfl {
        d: u8,
        a: u8,
        lane: Source,
        limit: Source,
        /// 0 by number, 1 up, 2 down, 3 exclusive or.
        mode: u8,
        /// Predicate that tells whether there is such a lane.
        p: u8,
    },
    Csetp {
        p: u8,
        q: u8,
        test: u8,
        bop: u8,
        c: Pred,
    },
    Mufu {
        d: u8,
        a: u8,
        op: MufuOp,
        neg: bool,
        abs: bool,
        sat: bool,
    },
    /// Interpolated attribute read; mode 0 pass, 1 multiply, 2 constant, 3 sc.
    Ipa {
        d: u8,
        attr: u16,
        index: u8,
        multiplier: u8,
        mode: u8,
        sample: u8,
        sat: bool,
    },
    /// 16x16 multiply-add: d = (a.half * b.half) [<< 16] + mode(c) [merged].
    Xmad {
        d: u8,
        a: u8,
        /// Immediate forms carry a plain 16-bit value.
        b: Source,
        c: Source,
        sign_a: bool,
        sign_b: bool,
        high_a: bool,
        high_b: bool,
        /// Product shifted left by 16.
        psl: bool,
        /// Result low half merged with operand B's low half in the high half.
        mrg: bool,
        /// Extended (carry-in) add.
        x: bool,
        /// Writes the condition code.
        cc: bool,
        mode: XmadMode,
    },
    /// TLDS.LZ 2D array. A selects the layer, B and B+1 hold X and Y.
    TldsArray {
        d0: u8,
        d1: u8,
        a: u8,
        b: u8,
        handle: u16,
        mask: u8,
    },
    /// TLDS 2D. Explicit LOD uses consecutive XY registers and a separate level.
    Tlds2d {
        aoffi: bool,
        explicit: bool,
        d0: u8,
        d1: u8,
        a: u8,
        b: u8,
        handle: u16,
        mask: u8,
    },
    /// Texture fetch with scalar register layout; all fields raw.
    Texs {
        d0: u8,
        d1: u8,
        a: u8,
        b: u8,
        handle: u16,
        kind: u8,
        mask: u8,
    },
    /// d = a * imm (full 32-bit float immediate).
    Fmul32i {
        d: u8,
        a: u8,
        imm: u32,
        sat: bool,
        fmz: bool,
    },
    /// Wrapping shift and add with independently negated operands. The
    /// condition codes are those of the addition.
    Iscadd {
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        shift: u8,
        neg_a: bool,
        neg_b: bool,
    },
    /// Integer add with optional carry input.
    Iadd {
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        neg_a: bool,
        neg_b: bool,
        sat: bool,
        x: bool,
    },
    /// The sum of three words. Carries in and flags stay refused.
    Iadd3 {
        d: u8,
        a: u8,
        b: Source,
        c: u8,
        form: Sum3,
    },
    /// d = (c cmp 0.0) ? a : b.
    Fcmp {
        d: u8,
        a: u8,
        b: Source,
        c: Source,
        cmp: u8,
    },
    /// d = (c cmp 0) ? a : b, comparing integers.
    Icmp {
        d: u8,
        a: u8,
        b: Source,
        c: Source,
        signed: bool,
        cmp: u8,
    },
    /// d = ((a cmp b) bop c) ? (float_result ? 1.0 : !0) : 0. The sign
    /// that !0 leaves in the condition codes is unknown; see `cfg::build`.
    Fset {
        cc: bool,
        d: u8,
        a: u8,
        b: Source,
        cmp: u8,
        bop: u8,
        c: Pred,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
        float_result: bool,
    },
    /// Non-bindless TEX (top pattern `110000----111---`). Field layout from
    /// memory of the public encoding: type 28..30, mask 31..34, handle
    /// 36..48, dc 50, aoffi 54, blod 55..57 (0 none, 1 LZ, 2 LB, 3 LL,
    /// 6 LBA, 7 LLA). Coordinates start at `a`; `b` holds, in order, the
    /// lod/bias, the packed AOFFI offset and the depth reference.
    Tex {
        d: u8,
        a: u8,
        b: u8,
        handle: u16,
        tex_type: u8,
        mask: u8,
        dc: bool,
        aoffi: bool,
        blod: u8,
        ndv: bool,
        nodep: bool,
    },
    /// Scalar gather: four texels into the pairs d0 and d1.
    Tld4s {
        d0: u8,
        d1: u8,
        a: u8,
        b: u8,
        handle: u16,
        component: u8,
        aoffi: bool,
        dc: bool,
        half: bool,
    },
    /// Gather one component of a 2x2 footprint. `form` holds the offset bits:
    /// 0 none, 1 one packed offset, 2 four offsets.
    Tld4 {
        d: u8,
        a: u8,
        b: u8,
        handle: u16,
        tex_type: u8,
        mask: u8,
        component: u8,
        form: u8,
        dc: bool,
        ndv: bool,
    },
    NarrowU16 {
        d: u8,
        b: Source,
        sat: bool,
    },
    /// Extend a selected byte or halfword to a full register.
    Extend {
        d: u8,
        b: Source,
        signed: bool,
        width: u8,
        shift: u8,
        abs: bool,
        neg: bool,
        cc: bool,
    },
    Iset {
        d: u8,
        a: u8,
        b: Source,
        signed: bool,
        cmp: u8,
        bop: u8,
        c: Pred,
        /// `.BF`: 1.0 instead of all ones.
        float_result: bool,
    },
    /// Scalar reference path, aligned low/high register pairs, nearest-even.
    Int64ToDouble {
        d: u8,
        src: u8,
        signed: bool,
    },
    DoubleToFloat {
        d: u8,
        src: u8,
    },
    /// Integer -> f32; round 0 nearest-even, 1 floor, 2 ceil, 3 trunc.
    I2f {
        width: u8,
        shift: u8,
        d: u8,
        b: Source,
        signed: bool,
        neg: bool,
        abs: bool,
        round: u8,
    },
    /// Single precision move or integral rounding, preserving float type.
    F2f {
        d: u8,
        b: Source,
        round: Option<u8>,
        ftz: bool,
        neg: bool,
        abs: bool,
        sat: bool,
    },
    /// f32 -> 32-bit integer; round 0 nearest-even, 1 floor, 2 ceil, 3 trunc.
    F2i {
        narrow: bool,
        ftz: bool,
        d: u8,
        b: Source,
        signed: bool,
        round: u8,
        neg: bool,
        abs: bool,
    },
    Iadd32i {
        neg_a: bool,
        d: u8,
        a: u8,
        imm: u32,
    },
    Fadd32i {
        d: u8,
        a: u8,
        imm: u32,
        neg_a: bool,
        abs_a: bool,
        neg_b: bool,
        abs_b: bool,
    },
    /// SHL / SHR; `wrap` masks the amount to 5 bits, else >= 32 saturates.
    Shift {
        d: u8,
        a: u8,
        b: Source,
        left: bool,
        signed: bool,
        wrap: bool,
    },
    /// Per-bit truth table, indexed by A:B:C with A most significant.
    Lop3 {
        d: u8,
        a: u8,
        b: Source,
        c: u8,
        lut: u8,
    },
    /// Boolean operation with optional (predicate index, test nonzero).
    Lop {
        predicate: Option<(u8, bool)>,
        d: u8,
        a: u8,
        b: Source,
        op: u8,
        inv_a: bool,
        inv_b: bool,
    },
    /// op 0 AND, 1 OR, 2 XOR, 3 PASS_B; `imm` already inverted when requested.
    Lop32i {
        d: u8,
        a: u8,
        imm: u32,
        op: u8,
        inv_a: bool,
    },
    /// d = pred ? a : b.
    Sel {
        d: u8,
        a: u8,
        b: Source,
        pred: Pred,
    },
    /// Range reduction before MUFU; modelled as a float move with modifiers.
    Rro {
        d: u8,
        b: Source,
        neg: bool,
        abs: bool,
    },
    LoadGlobal {
        d: u8,
        a: u8,
        displacement: i32,
        /// 6 and 7 both name 128 bits. The published tables give no other
        /// difference.
        kind: u8,
    },
    /// Other texture forms: decoded only as "a texture instruction".
    TexOther {
        top: u16,
    },
}

impl Instr {
    /// The lane of the same quad whose register this takes: which bits of the
    /// lane's place in the quad differ. The other bits of a lane's number are
    /// kept by the limit, so it never leaves the quad.
    pub fn quad_neighbour(self) -> Option<usize> {
        match self {
            Instr::Shfl {
                lane: Source::Imm20(lane @ 1..=3),
                limit: Source::Imm20(0x1c03),
                mode: 3,
                p: PT,
                ..
            } => Some(lane as usize),
            _ => None,
        }
    }
}
/// Which way window rows go, 1.0 from the upper left corner down.
pub const Y_DIRECTION: u8 = 0x12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub guard: Pred,
    pub instr: Instr,
}

fn field(word: u64, bit: u32, width: u32) -> u64 {
    (word >> bit) & ((1u64 << width) - 1)
}
fn bit(word: u64, at: u32) -> bool {
    field(word, at, 1) != 0
}
fn reg(word: u64, at: u32) -> u8 {
    field(word, at, 8) as u8
}
fn imm20(word: u64) -> u32 {
    field(word, 20, 19) as u32 | (field(word, 56, 1) as u32) << 19
}
fn cbuf(word: u64) -> Source {
    Source::Cbuf {
        bank: field(word, 34, 5) as u8,
        offset: (field(word, 20, 14) as u32) * 4,
    }
}
/// HMUL2 and HFMA2 in all forms, and HADD2 with a 32-bit immediate.
fn half_mad(word: u64) -> Option<Instr> {
    let top = (word >> 48) as u16;
    let arg = |bits, mode: u64, neg, abs| HalfArg {
        bits,
        mode: mode as u8,
        neg,
        abs,
    };
    let register = |lsb| HalfBits::Source(Source::Reg(reg(word, lsb)));
    let constant = HalfBits::Source(cbuf(word));
    // Two sign-and-9-bit values, each the top of a binary16.
    let pair = HalfBits::Word(
        (field(word, 20, 9) << 6
            | field(word, 29, 1) << 15
            | field(word, 30, 9) << 22
            | field(word, 56, 1) << 31) as u32,
    );
    let plain = arg(register(8), field(word, 47, 2), false, false);
    let none = false;
    let (a, b, c, out, sat, zero_mode) = if matches!(top & 0xfe00, 0x2800 | 0x2a00 | 0x2c00) {
        let wide = arg(HalfBits::Word(field(word, 20, 32) as u32), 0, none, none);
        let a = arg(register(8), field(word, 53, 2), none, none);
        match top & 0xfe00 {
            0x2800 => {
                let c = arg(register(0), 0, bit(word, 52), none);
                (a, Some(wide), Some(c), 0, none, field(word, 55, 2))
            }
            0x2a00 => (a, Some(wide), None, 0, bit(word, 52), field(word, 55, 2)),
            _ => {
                let a = HalfArg {
                    neg: bit(word, 56),
                    ..a
                };
                let flush = field(word, 55, 1);
                (a, None, Some(wide), 0, bit(word, 52), flush)
            }
        }
    } else {
        let out = field(word, 49, 2) as u8;
        let long = top >> 12 != 5;
        let sat = bit(word, if long { 52 } else { 32 });
        let b_register = |neg, abs| arg(register(20), field(word, 28, 2), neg, abs);
        if top & 0xfff8 == 0x5d08 || top & 0xfe00 == 0x7800 {
            // The register form has no negate for A, the constant form none
            // for B. Their bits are not listed, so a set bit is refused.
            let a = arg(
                register(8),
                field(word, 47, 2),
                long && bit(word, 43),
                bit(word, 44),
            );
            let b = if !long {
                if bit(word, 43) {
                    return None;
                }
                b_register(bit(word, 31), bit(word, 30))
            } else if bit(word, 55) {
                if bit(word, 56) {
                    return None;
                }
                arg(constant, 1, none, bit(word, 54))
            } else {
                arg(pair, 0, none, none)
            };
            (a, Some(b), None, out, sat, field(word, 39, 2))
        } else if !long {
            let c = arg(register(39), field(word, 35, 2), bit(word, 30), none);
            let b = b_register(bit(word, 31), none);
            (plain, Some(b), Some(c), out, sat, field(word, 37, 2))
        } else {
            let (mode, neg_c) = (field(word, 53, 2), bit(word, 51));
            let (b, c) = if top & 0xf800 == 0x6000 {
                let b = arg(register(39), mode, bit(word, 56), none);
                (b, arg(constant, 1, neg_c, none))
            } else {
                let b = if bit(word, 55) {
                    arg(constant, 1, bit(word, 56), none)
                } else {
                    arg(pair, 0, none, none)
                };
                (b, arg(register(39), mode, neg_c, none))
            };
            (plain, Some(b), Some(c), out, sat, field(word, 57, 2))
        }
    };
    if zero_mode == 3 {
        return None;
    }
    Some(Instr::HalfMad {
        d: reg(word, 0),
        a,
        b,
        c,
        out,
        sat,
        flush: zero_mode != 0,
        fmz: zero_mode == 2,
    })
}
fn branch_offset(word: u64) -> i32 {
    ((field(word, 20, 24) as u32) << 8) as i32 >> 8
}

/// ALU source B for the 0x5c / 0x4c / 0x38 family (register, cbuf, immediate).
fn alu_b(word: u64) -> Option<(u16, Source)> {
    let top = (word >> 48) as u16;
    match top >> 8 {
        0x5c => Some((top & 0xfff8, Source::Reg(reg(word, 20)))),
        0x4c => Some((top & 0xfff8 | 0x1000, cbuf(word))),
        0x38 | 0x39 => Some(((top & 0xfef8) + 0x2400, Source::Imm20(imm20(word)))),
        _ => None,
    }
}

/// Register of one lane of an attribute transfer. All lanes of the zero
/// register are the zero register.
pub fn lane(first: u8, i: u8) -> u8 {
    if first == RZ {
        RZ
    } else {
        first + i
    }
}

/// Whether the lanes of an attribute transfer stay below the zero register.
pub fn lanes_fit(first: u8, count: u8) -> bool {
    first == RZ || u16::from(first) + u16::from(count) <= 255
}

/// Names the fields of an attribute transfer that is not decoded.
pub fn attribute_form(word: u64) -> [Option<&'static str>; 5] {
    let attr = field(word, 20, 10);
    let count = field(word, 47, 2) as u8 + 1;
    [
        (reg(word, 8) != RZ).then_some("attribute-indexed"),
        (reg(word, 39) != RZ).then_some("attribute-of-vertex"),
        (field(word, 30, 9) != 0).then_some("attribute-patch-or-output"),
        (attr % 4 != 0 || attr + 4 * u64::from(count) > 1024).then_some("attribute-address"),
        (!lanes_fit(reg(word, 0), count)).then_some("attribute-registers"),
    ]
}

/// Decode one instruction; None when the form is not listed.
pub fn decode_word(word: u64) -> Option<Decoded> {
    let guard = Pred::at(word, 16);
    let top = (word >> 48) as u16;
    let d = reg(word, 0);
    let a = reg(word, 8);
    let cc = field(word, 0, 5) as u8;
    let instr = if matches!(
        word & !0x0001_8000_3fff_00ff,
        0xefd8_7f80_0000_ff00 | 0xeff0_7f80_0000_ff00
    ) {
        let attr = field(word, 20, 10) as u16;
        let count = field(word, 47, 2) as u8 + 1;
        if attr % 4 != 0 || attr + 4 * u16::from(count) > 1024 || !lanes_fit(d, count) {
            return None;
        }
        Instr::VertexAttribute {
            store: word >> 52 == 0xeff,
            first: d,
            attr,
            count,
        }
    } else if matches!(top & 0xfffe, 0xefd8 | 0xeff0) {
        // Indirect vertex accesses must not fall into the texture census.
        return None;
    } else if word & !0x3fff_003fu64 == 0xf0f0_0000_0000_0000 && field(word, 26, 3) < 6 {
        Instr::Depbar
    } else if top & 0xfffc == 0xdf48 && field(word, 20, 11) == 4 && !bit(word, 35) {
        let mask = field(word, 31, 4) as u8;
        if !(1..=3).contains(&mask) || u32::from(d) + mask.count_ones() > 255 {
            return None;
        }
        Instr::TextureSize {
            lod: a,
            d,
            handle: field(word, 36, 13) as u16,
            mask,
        }
    } else if top & 0xfff8 == 0xef90 && field(word, 44, 2) == 0 && field(word, 48, 3) <= 5 {
        Instr::LoadConstant {
            d,
            a,
            bank: field(word, 36, 5) as u8,
            offset: field(word, 20, 16) as i16,
            size: field(word, 48, 3) as u8,
        }
    } else if matches!(top & 0xfff8, 0x5d00 | 0x5d08)
        || matches!(top & 0xfe00, 0x2800 | 0x2a00 | 0x2c00 | 0x7800)
        || top & 0xf800 == 0x7000
        || top & 0xf880 == 0x6080
    {
        half_mad(word)?
    } else if matches!(top & 0xfff8, 0x5d10 | 0x5d20) || matches!(top & 0xfe00, 0x7a00 | 0x7e00) {
        let register = top >> 12 == 5;
        let cmp = top & 0xfff8 == 0x5d20 || top & 0xfe00 == 0x7e00;
        let constant = !register && bit(word, 55);
        let b = if register {
            Source::Reg(reg(word, 20))
        } else if constant {
            cbuf(word)
        } else {
            Source::Imm20(imm20(word))
        };
        let op = if cmp {
            HalfOp::Compare {
                cmp: field(word, if register { 35 } else { 49 }, 4) as u8,
                bop: field(word, 45, 2) as u8,
                c: Pred::at(word, 39),
                both: bit(word, if register { 49 } else { 53 }),
            }
        } else {
            HalfOp::Add {
                out: field(word, 49, 2) as u8,
                sat: bit(word, if register { 32 } else { 52 }),
            }
        };
        Instr::HalfPair {
            d,
            a,
            b,
            op,
            mode_a: field(word, 47, 2) as u8,
            mode_b: if register {
                field(word, 28, 2) as u8
            } else {
                u8::from(constant)
            },
            neg_a: bit(word, 43),
            abs_a: bit(word, 44),
            neg_b: if register {
                bit(word, 31)
            } else {
                constant && bit(word, 56)
            },
            abs_b: if register {
                bit(word, 30)
            } else {
                constant && bit(word, 54)
            },
            flush: bit(word, if cmp { 6 } else { 39 }),
        }
    } else if word & !(0xfffff | (0xff << 39)) == 0xeb50_0000_0000_0000 | (4 << 33) | (2 << 24) {
        Instr::SurfaceMax {
            value: d,
            coord: a,
            handle_reg: reg(word, 39),
        }
    } else if top & 0xffe0 == 0xeb20
        && field(word, 26, 7) == 0
        && (bit(word, 51) || (field(word, 36, 3) == 0 && field(word, 47, 2) == 0))
    {
        Instr::SurfaceStore {
            value: d,
            coord: a,
            dimension: field(word, 33, 3) as u8,
            raw: bit(word, 52),
            mask: field(word, 20, 4) as u8,
            bounds: field(word, 49, 2) as u8,
            handle: bit(word, 51).then(|| field(word, 36, 13) as u16),
            handle_reg: reg(word, 39),
        }
    } else if top & 0xfff8 == 0x50b0 {
        Instr::Nop
    } else if word & !(15 << 16) == 0xe330_0000_0000_000f {
        Instr::Kill
    } else if top & 0xfff0 == 0xe300 {
        Instr::Exit { cc }
    } else if top & 0xfff0 == 0xe240 {
        Instr::Bra {
            cc,
            offset: branch_offset(word),
        }
    } else if top & 0xfff0 == 0xe250 && word & 0x60 == 0 {
        // Register form without the limit flag.
        Instr::Brx {
            cc,
            a: reg(word, 8),
            offset: branch_offset(word),
        }
    } else if top & 0xfff0 == 0xe290 {
        Instr::Ssy {
            offset: branch_offset(word),
        }
    } else if top & 0xfff8 == 0xf0f8 {
        Instr::Sync { cc }
    } else if top & 0xfff0 == 0xe2a0 && !bit(word, 5) && matches!(field(word, 16, 4), 0 | 7) {
        // Like SSY, a push has no predicate: the slot is encoded as zero (or
        // PT) and must not be read as a P0 guard. Immediate targets only.
        Instr::Pbk {
            offset: branch_offset(word),
        }
    } else if top & 0xfff0 == 0xe340 {
        Instr::Brk { cc }
    } else if top & 0xfff8 == 0x5be0 || top & 0xfc00 == 0x3c00 || top & 0xfe00 == 0x0200 {
        if bit(word, 47) {
            return None;
        }
        let (b, lut) = if top & 0xfff8 == 0x5be0 {
            // No carry input or observable predicate output.
            if bit(word, 38) || field(word, 48, 3) != 7 {
                return None;
            }
            (Source::Reg(reg(word, 20)), reg(word, 28))
        } else if top & 0xfc00 == 0x3c00 {
            (Source::Imm20(imm20(word)), reg(word, 48))
        } else {
            if bit(word, 56) {
                return None;
            }
            (cbuf(word), reg(word, 48))
        };
        Instr::Lop3 {
            d,
            a,
            b,
            c: reg(word, 39),
            lut,
        }
    } else if top & 0xfe00 == 0x1e00 {
        if field(word, 53, 2) == 3 || bit(word, 52) {
            return None;
        }
        Instr::Fmul32i {
            d,
            a,
            imm: field(word, 20, 32) as u32,
            sat: bit(word, 55),
            fmz: field(word, 53, 2) == 2,
        }
    } else if matches!(
        top & 0xfff0,
        0x5ba0 | 0x4ba0 | 0x53a0 | 0x5b40 | 0x4b40 | 0x5340
    ) || matches!(top & 0xfef0, 0x36a0 | 0x3640)
    {
        let rc = Source::Reg(reg(word, 39));
        let (b, c) = match top >> 8 {
            0x5b => (Source::Reg(reg(word, 20)), rc),
            0x4b => (cbuf(word), rc),
            0x53 => (Source::Reg(reg(word, 39)), cbuf(word)),
            _ => (Source::Imm20(imm20(word)), rc),
        };
        if top & 0xf0 == 0x40 {
            Instr::Icmp {
                d,
                a,
                b,
                c,
                signed: bit(word, 48),
                cmp: field(word, 49, 3) as u8,
            }
        } else {
            Instr::Fcmp {
                d,
                a,
                b,
                c,
                cmp: field(word, 48, 4) as u8,
            }
        }
    } else if matches!(top & 0xff00, 0x5800 | 0x4800) || top & 0xfe00 == 0x3000 {
        let b = match top >> 8 {
            0x58 => Source::Reg(reg(word, 20)),
            0x48 => cbuf(word),
            _ => Source::Imm20(imm20(word)),
        };
        Instr::Fset {
            cc: bit(word, 47),
            d,
            a,
            b,
            c: Pred::at(word, 39),
            neg_a: bit(word, 43),
            abs_b: bit(word, 44),
            bop: field(word, 45, 2) as u8,
            cmp: field(word, 48, 4) as u8,
            float_result: bit(word, 52),
            neg_b: bit(word, 53),
            abs_a: bit(word, 54),
        }
    } else if top & 0xfff0 == 0x0100 {
        Instr::Mov32i {
            d,
            imm: field(word, 20, 32) as u32,
            lanes: field(word, 12, 4) as u8,
        }
    } else if let Some((base, b)) = alu_b(word) {
        match base {
            0x5c98 => Instr::Mov {
                d,
                b,
                lanes: field(word, 39, 4) as u8,
            },
            0x5c58 => Instr::Fadd {
                cc: bit(word, 47),
                d,
                a,
                b,
                neg_b: bit(word, 45),
                abs_a: bit(word, 46),
                neg_a: bit(word, 48),
                abs_b: bit(word, 49),
                sat: bit(word, 50),
            },
            0x5c68 if field(word, 44, 2) != 3 => Instr::Fmul {
                cc: bit(word, 47),
                d,
                a,
                b,
                scale: field(word, 41, 3) as u8,
                neg_b: bit(word, 48),
                sat: bit(word, 50),
                fmz: field(word, 44, 2) == 2,
            },
            // Maxwell ISCADD with a five-bit scale. Reserved modifiers fail,
            // and so do condition codes of negated operands.
            0x5c18
                if field(word, 44, 3) == 0
                    && !bit(word, 50)
                    && (!bit(word, 47) || field(word, 48, 2) == 0) =>
            {
                Instr::Iscadd {
                    cc: bit(word, 47),
                    d,
                    a,
                    b,
                    shift: field(word, 39, 5) as u8,
                    neg_a: bit(word, 49),
                    neg_b: bit(word, 48),
                }
            }
            0x5cc0 | 0x5cc8 if !bit(word, 47) && !bit(word, 48) => {
                let plain = Sum3 {
                    neg: [bit(word, 51), bit(word, 50), bit(word, 49)],
                    ..Sum3::default()
                };
                // Only registers have halves and a shift, in these bits.
                let form = match top >> 8 {
                    0x5c => Sum3 {
                        half: [35, 33, 31].map(|at| field(word, at, 2) as u8),
                        shift: field(word, 37, 2) as u8,
                        ..plain
                    },
                    _ => plain,
                };
                if !form.known() {
                    return None;
                }
                Instr::Iadd3 {
                    d,
                    a,
                    b,
                    c: reg(word, 39),
                    form,
                }
            }
            0x5c10 => Instr::Iadd {
                cc: bit(word, 47),
                d,
                a,
                b,
                x: bit(word, 43),
                neg_b: bit(word, 48),
                neg_a: bit(word, 49),
                sat: bit(word, 50),
            },
            0x5c40 if field(word, 43, 8) == 0xe0 || (field(word, 43, 5) & !2 == 4) => Instr::Lop {
                predicate: bit(word, 45).then(|| (field(word, 48, 3) as u8, bit(word, 44))),
                d,
                a,
                b,
                op: field(word, 41, 2) as u8,
                inv_a: bit(word, 39),
                inv_b: bit(word, 40),
            },
            0x5c00 if !bit(word, 47) => Instr::Bfe {
                d,
                a,
                b,
                signed: bit(word, 48),
                reverse: bit(word, 40),
            },
            0x5c20 if field(word, 43, 2) == 0 && !bit(word, 47) => Instr::Imnmx {
                d,
                a,
                b,
                signed: bit(word, 48),
                pred: Pred::at(word, 39),
            },
            0x5c60 if !bit(word, 47) => Instr::Fmnmx {
                d,
                a,
                b,
                pred: Pred::at(word, 39),
                neg_b: bit(word, 45),
                abs_a: bit(word, 46),
                neg_a: bit(word, 48),
                abs_b: bit(word, 49),
            },
            0x5cb8 | 0x5ca8 if matches!(a, 0x0e | 0x0f | 0x2f) && field(word, 28, 23) == 0 => {
                let Source::Reg(src) = b else {
                    return None;
                };
                if src >= 254 || src % 2 != 0 {
                    return None;
                }
                match (base, a) {
                    (0x5cb8, 0x0f | 0x2f) if d < 254 && d % 2 == 0 => Instr::Int64ToDouble {
                        d,
                        src,
                        signed: bit(word, 13),
                    },
                    (0x5ca8, 0x0e) => Instr::DoubleToFloat { d, src },
                    _ => return None,
                }
            }
            0x5ca8
                if a == 0x0a
                    && !bit(word, 47)
                    && !bit(word, 41)
                    && !bit(word, 43)
                    && !bit(word, 46) =>
            {
                let mode = field(word, 39, 2) as u8;
                if !bit(word, 42) && !matches!(mode, 0 | 3) {
                    return None;
                }
                Instr::F2f {
                    d,
                    b,
                    round: bit(word, 42).then_some(mode),
                    ftz: bit(word, 44),
                    neg: bit(word, 45),
                    abs: bit(word, 49),
                    sat: bit(word, 50),
                }
            }
            0x5ce0 if field(word, 8, 6) == 9 && field(word, 39, 9) == 0 && !bit(word, 49) => {
                Instr::NarrowU16 {
                    d,
                    b,
                    sat: bit(word, 50),
                }
            }
            // Only 32-bit destinations. Source selector is a byte
            // offset, so halfwords must begin at lane zero or two.
            0x5ce0 | 0x5cb8
                if field(word, 8, 2) == 2
                    && !bit(word, 50)
                    && (base == 0x5ce0 || field(word, 39, 2) == 0 || field(word, 10, 2) == 2)
                    && (base != 0x5ce0 || field(word, 39, 2) == 0) =>
            {
                let width = 8u8 << field(word, 10, 2);
                let shift = 8 * field(word, 41, 2) as u8;
                if width > 32 || shift % width != 0 {
                    return None;
                }
                let signed = bit(word, 13);
                if base == 0x5ce0 {
                    if width < 32 && (bit(word, 45) || bit(word, 47) || bit(word, 49)) {
                        return None;
                    }
                    Instr::Extend {
                        d,
                        b,
                        signed,
                        width,
                        shift,
                        abs: bit(word, 49),
                        neg: bit(word, 45),
                        cc: bit(word, 47),
                    }
                } else {
                    if bit(word, 47)
                        || bit(word, 12)
                        || (width < 32 && (bit(word, 45) || bit(word, 49)))
                    {
                        return None;
                    }
                    Instr::I2f {
                        d,
                        b,
                        width,
                        shift,
                        signed,
                        neg: bit(word, 45),
                        abs: bit(word, 49),
                        round: field(word, 39, 2) as u8,
                    }
                }
            }
            0x5cb0
                if (field(word, 8, 4) == 0b1010 || field(word, 8, 5) == 9)
                    && field(word, 41, 2) == 0
                    && !bit(word, 47) =>
            {
                Instr::F2i {
                    narrow: bit(word, 8),
                    ftz: bit(word, 44),
                    d,
                    b,
                    signed: bit(word, 12),
                    round: field(word, 39, 2) as u8,
                    neg: bit(word, 45),
                    abs: bit(word, 49),
                }
            }
            0x5c48 | 0x5c28 if !bit(word, 43) && !bit(word, 47) => Instr::Shift {
                d,
                a,
                b,
                left: base == 0x5c48,
                signed: base == 0x5c28 && bit(word, 48),
                wrap: bit(word, 39),
            },
            0x5ca0 => Instr::Sel {
                d,
                a,
                b,
                pred: Pred::at(word, 39),
            },
            // The condition-code form (bit 40) stays undecoded. Bits 41 and 42
            // are the source byte selector that I2F also has.
            0x5cf0 if field(word, 39, 9) & !0xc == 0 => Instr::R2p {
                a,
                shift: field(word, 41, 2) as u8 * 8,
                b,
            },
            0x5c90 => Instr::Rro {
                d,
                b,
                neg: bit(word, 45),
                abs: bit(word, 49),
            },
            _ => return None,
        }
    } else if top & 0xfe80 == 0x1c00 && field(word, 52, 3) == 0 {
        Instr::Iadd32i {
            neg_a: bit(word, 56),
            d,
            a,
            imm: field(word, 20, 32) as u32,
        }
    } else if top & 0xfc00 == 0x0800 && !bit(word, 52) {
        Instr::Fadd32i {
            d,
            a,
            imm: field(word, 20, 32) as u32,
            neg_b: bit(word, 53),
            abs_a: bit(word, 54),
            neg_a: bit(word, 56),
            abs_b: bit(word, 57),
        }
    } else if top & 0xfc00 == 0x0400 && !bit(word, 52) && !bit(word, 57) {
        let imm = field(word, 20, 32) as u32;
        Instr::Lop32i {
            d,
            a,
            imm: if bit(word, 56) { !imm } else { imm },
            op: field(word, 53, 2) as u8,
            inv_a: bit(word, 55),
        }
    } else if matches!(top & 0xff80, 0x5980 | 0x4980 | 0x5180) || top & 0xfe80 == 0x3280 {
        let rc = Source::Reg(reg(word, 39));
        let (b, c) = match top >> 8 {
            0x59 => (Source::Reg(reg(word, 20)), rc),
            0x49 => (cbuf(word), rc),
            0x51 => (Source::Reg(reg(word, 39)), cbuf(word)),
            _ => (Source::Imm20(imm20(word)), rc),
        };
        if field(word, 53, 2) == 3 {
            return None;
        }
        Instr::Ffma {
            cc: bit(word, 47),
            d,
            a,
            b,
            c,
            neg_b: bit(word, 48),
            neg_c: bit(word, 49),
            sat: bit(word, 50),
            fmz: field(word, 53, 2) == 2,
        }
    } else if matches!(top & 0xfff0, 0x5b50 | 0x4b50) || top & 0xfef0 == 0x3650 {
        if bit(word, 43) || bit(word, 47) || field(word, 45, 2) == 3 {
            return None;
        }
        let b = match top >> 8 {
            0x5b => Source::Reg(reg(word, 20)),
            0x4b => cbuf(word),
            _ => Source::Imm20(imm20(word)),
        };
        Instr::Iset {
            d,
            a,
            b,
            signed: bit(word, 48),
            cmp: field(word, 49, 3) as u8,
            bop: field(word, 45, 2) as u8,
            c: Pred::at(word, 39),
            float_result: bit(word, 44),
        }
    } else if matches!(top & 0xfff0, 0x5b60 | 0x4b60) || top & 0xfef0 == 0x3660 {
        if bit(word, 43) || field(word, 45, 2) == 3 {
            return None;
        }
        let b = match top >> 8 {
            0x5b => Source::Reg(reg(word, 20)),
            0x4b => cbuf(word),
            _ => Source::Imm20(imm20(word)),
        };
        Instr::Isetp {
            p: field(word, 3, 3) as u8,
            q: field(word, 0, 3) as u8,
            a,
            b,
            signed: bit(word, 48),
            cmp: field(word, 49, 3) as u8,
            bop: field(word, 45, 2) as u8,
            c: Pred::at(word, 39),
        }
    } else if matches!(top & 0xfff0, 0x5bb0 | 0x4bb0) || top & 0xfef0 == 0x36b0 {
        let b = match top >> 8 {
            0x5b => Source::Reg(reg(word, 20)),
            0x4b => cbuf(word),
            _ => Source::Imm20(imm20(word)),
        };
        Instr::Fsetp {
            p: field(word, 3, 3) as u8,
            q: field(word, 0, 3) as u8,
            a,
            b,
            neg_b: bit(word, 6),
            abs_a: bit(word, 7),
            c: Pred::at(word, 39),
            neg_a: bit(word, 43),
            abs_b: bit(word, 44),
            bop: field(word, 45, 2) as u8,
            cmp: field(word, 48, 4) as u8,
        }
    } else if top & 0xfff8 == 0x50a0
        && field(word, 20, 19) == 0
        && field(word, 43, 2) == 0
        && !bit(word, 47)
        && field(word, 45, 2) != 3
        && field(word, 13, 3) == 0
    {
        Instr::Csetp {
            p: field(word, 3, 3) as u8,
            q: field(word, 0, 3) as u8,
            test: field(word, 8, 5) as u8,
            bop: field(word, 45, 2) as u8,
            c: Pred::at(word, 39),
        }
    } else if top & 0xfff8 == 0x50f8 && word >> 36 & 0xfff == 0 {
        // Two bits for each pixel of the quad: 1 is a - b and 2 is b - a. Only
        // the forms of derivatives, which are the same from either end. No
        // rounding modes, flags or non-divergent quads.
        let rows = match field(word, 28, 8) {
            0x99 => false,
            0xa5 => true,
            _ => return None,
        };
        Instr::Fswzadd {
            d,
            a,
            b: field(word, 20, 8) as u8,
            rows,
        }
    } else if top & 0xfff8 == 0x5090 {
        Instr::Psetp {
            p: field(word, 3, 3) as u8,
            q: field(word, 0, 3) as u8,
            a: Pred::at(word, 12),
            bop1: field(word, 24, 2) as u8,
            b: Pred::at(word, 29),
            c: Pred::at(word, 39),
            bop2: field(word, 45, 2) as u8,
        }
    } else if top & 0xfff8 == 0x5080 {
        let op = match field(word, 20, 4) {
            0 => MufuOp::Cos,
            1 => MufuOp::Sin,
            2 => MufuOp::Ex2,
            3 => MufuOp::Lg2,
            4 => MufuOp::Rcp,
            5 => MufuOp::Rsq,
            6 => MufuOp::Rcp64h,
            7 => MufuOp::Rsq64h,
            8 => MufuOp::Sqrt,
            _ => return None,
        };
        Instr::Mufu {
            d,
            a,
            op,
            abs: bit(word, 46),
            neg: bit(word, 48),
            sat: bit(word, 50),
        }
    } else if top & 0xff00 == 0xe000 {
        // Only the observed form: Rc = RZ and bits 47..50 = 0b0111 (meaning
        // unknown); anything else stays undecoded.
        if reg(word, 39) != RZ || field(word, 47, 4) != 0b0111 {
            return None;
        }
        Instr::Ipa {
            d,
            index: a,
            multiplier: reg(word, 20),
            attr: field(word, 28, 10) as u16,
            sat: bit(word, 51),
            sample: field(word, 52, 2) as u8,
            mode: field(word, 54, 2) as u8,
        }
    } else if top & 0xffc0 == 0x5b00
        || top & 0xfe00 == 0x4e00
        || top & 0xff80 == 0x5100
        || top & 0xfec0 == 0x3600
    {
        // Register form: 3-bit mode; cbuf and immediate forms: 2-bit mode.
        let (b, high_b, psl, mrg, x, mode) = match top >> 8 {
            0x5b => (
                Source::Reg(reg(word, 20)),
                bit(word, 35),
                bit(word, 36),
                bit(word, 37),
                bit(word, 38),
                field(word, 50, 3),
            ),
            0x4e | 0x4f => (
                cbuf(word),
                bit(word, 52),
                bit(word, 55),
                bit(word, 56),
                bit(word, 54),
                field(word, 50, 2),
            ),
            // The constant is the addend here. There is no shift or merge.
            0x51 => (
                Source::Reg(reg(word, 39)),
                bit(word, 52),
                false,
                false,
                bit(word, 54),
                field(word, 50, 2),
            ),
            _ => (
                Source::Imm20(field(word, 20, 16) as u32),
                false,
                bit(word, 36),
                bit(word, 37),
                bit(word, 38),
                field(word, 50, 2),
            ),
        };
        let mode = match mode {
            0 => XmadMode::Full,
            1 => XmadMode::Lo,
            2 => XmadMode::Hi,
            3 => XmadMode::Csfu,
            4 => XmadMode::Bcc,
            _ => return None,
        };
        Instr::Xmad {
            d,
            a,
            b,
            c: if top >> 8 == 0x51 {
                cbuf(word)
            } else {
                Source::Reg(reg(word, 39))
            },
            sign_a: bit(word, 48),
            sign_b: bit(word, 49),
            high_a: bit(word, 53),
            high_b,
            psl,
            mrg,
            x,
            cc: bit(word, 47),
            mode,
        }
    } else if matches!(top & 0xfff8, 0x5bf0 | 0x4bf0 | 0x53f0) || top & 0xfef8 == 0x36f0 {
        // The condition-code form stays undecoded.
        if bit(word, 47) {
            return None;
        }
        let r39 = Source::Reg(reg(word, 39));
        let (b, c) = match top >> 8 {
            0x5b => (Source::Reg(reg(word, 20)), r39),
            0x4b => (cbuf(word), r39),
            0x53 => (r39, cbuf(word)),
            _ => (Source::Imm20(imm20(word)), r39),
        };
        Instr::Bfi { d, a, b, c }
    } else if top & 0xffe0 == 0xdb00 {
        Instr::TldsArray {
            d0: d,
            d1: reg(word, 28),
            a,
            b: reg(word, 20),
            handle: field(word, 36, 13) as u16,
            mask: field(word, 50, 3) as u8,
        }
    } else if top & 0xfe00 == 0xda00 && matches!(field(word, 53, 4), 2 | 4 | 5 | 12) {
        Instr::Tlds2d {
            explicit: matches!(field(word, 53, 4), 5 | 12),
            aoffi: matches!(field(word, 53, 4), 4 | 12),
            d0: d,
            d1: reg(word, 28),
            a,
            b: reg(word, 20),
            handle: field(word, 36, 13) as u16,
            mask: field(word, 50, 3) as u8,
        }
    } else if top & 0xfe00 == 0xd800 {
        Instr::Texs {
            d0: d,
            a,
            b: reg(word, 20),
            d1: reg(word, 28),
            handle: field(word, 36, 13) as u16,
            mask: field(word, 50, 3) as u8,
            kind: field(word, 53, 4) as u8,
        }
    } else if top & 0xff40 == 0xdf00 {
        Instr::Tld4s {
            d0: d,
            d1: reg(word, 28),
            a,
            b: reg(word, 20),
            handle: field(word, 36, 13) as u16,
            component: field(word, 52, 2) as u8,
            aoffi: bit(word, 51),
            dc: bit(word, 50),
            half: bit(word, 55),
        }
    } else if top & 0xfc38 == 0xc838 {
        Instr::Tld4 {
            d,
            a,
            b: reg(word, 20),
            handle: field(word, 36, 13) as u16,
            tex_type: field(word, 28, 3) as u8,
            mask: field(word, 31, 4) as u8,
            component: field(word, 56, 2) as u8,
            form: field(word, 54, 2) as u8,
            dc: bit(word, 50),
            ndv: bit(word, 35),
        }
    } else if top & 0xfc38 == 0xc038 {
        Instr::Tex {
            d,
            a,
            b: reg(word, 20),
            handle: field(word, 36, 13) as u16,
            tex_type: field(word, 28, 3) as u8,
            mask: field(word, 31, 4) as u8,
            dc: bit(word, 50),
            aoffi: bit(word, 54),
            blod: field(word, 55, 3) as u8,
            ndv: bit(word, 35),
            nodep: bit(word, 49),
        }
    } else if top & 0xfff8 == 0xeed0 && bit(word, 45) && !bit(word, 44) {
        Instr::LoadGlobal {
            d,
            a,
            displacement: (field(word, 20, 24) as i32) << 8 >> 8,
            kind: (top & 7) as u8,
        }
    } else if word & !(0xff << 20 | 0xf_ffff) == 0xf0c8 << 48 {
        Instr::S2r {
            d,
            register: field(word, 20, 8) as u8,
        }
    } else if top & 0xfff8 == 0xef10 {
        let source = |immediate, at, width| {
            let value = field(word, at, width) as u32;
            if immediate {
                Source::Imm20(value)
            } else {
                Source::Reg(value as u8)
            }
        };
        let limit = if bit(word, 29) {
            source(true, 34, 13)
        } else {
            source(false, 39, 8)
        };
        Instr::Shfl {
            d,
            a,
            lane: source(bit(word, 28), 20, if bit(word, 28) { 5 } else { 8 }),
            limit,
            mode: field(word, 30, 2) as u8,
            p: (top & 7) as u8,
        }
    } else if top & 0xc000 == 0xc000 {
        Instr::TexOther { top }
    } else {
        return None;
    };
    Some(Decoded { guard, instr })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// (byte offset into code, decoded instruction).
    pub instructions: Vec<(usize, Decoded)>,
    /// First undecodable word and its byte offset.
    pub unsupported: Option<(usize, u64)>,
    /// Undecodable words in total (the scan continues past the first).
    pub unsupported_count: usize,
    /// Byte offsets of every undecodable word.
    pub undecoded_offsets: Vec<usize>,
    /// Up to 12 undecodable words with distinct top 16 bits (offset, word).
    pub undecoded_examples: Vec<(usize, u64)>,
    /// All-zero words (not an instruction; counted separately).
    pub zero_words: usize,
}

/// Decode every instruction slot of whole 32-byte bundles up to and including
/// the end-of-program self branch.
pub fn list(code: &[u8]) -> Listing {
    list_with(code, decode_word)
}
/// [`list`] with another decoder.
pub(crate) fn list_with(code: &[u8], decode: fn(u64) -> Option<Decoded>) -> Listing {
    let mut listing = Listing::default();
    'outer: for (n, bundle) in code.chunks_exact(32).enumerate() {
        for (slot, bytes) in bundle[8..].chunks_exact(8).enumerate() {
            let offset = n * 32 + 8 + slot * 8;
            let word = u64::from_le_bytes(bytes.try_into().expect("word"));
            if word == 0 {
                listing.zero_words += 1;
            } else if let Some(decoded) = decode(word) {
                listing.instructions.push((offset, decoded));
            } else {
                listing.unsupported_count += 1;
                listing.unsupported.get_or_insert((offset, word));
                listing.undecoded_offsets.push(offset);
                if listing.undecoded_examples.len() < 12
                    && !listing
                        .undecoded_examples
                        .iter()
                        .any(|(_, w)| w >> 48 == word >> 48 && (w >> 48 != 0 || *w == word))
                {
                    listing.undecoded_examples.push((offset, word));
                }
            }
            if word == crate::census::SELF_BRANCH {
                break 'outer;
            }
        }
    }
    listing
}
