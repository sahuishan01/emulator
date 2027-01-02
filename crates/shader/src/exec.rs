//! Host reference executor for decoded Maxwell programs.
//!
//! Runs one invocation over the [`Cfg`] with scalar f32 semantics so the
//! decoder and the later SPIR-V translation have an independent reference.
//! Forms whose semantics are not modelled (XMAD carry/CC, texture fetches, IADD with
//! carry or saturation, condition-code control flow) fail explicitly.

use crate::cfg::{Cfg, Terminator};
use crate::maxwell::{Instr, Listing, MufuOp, Pred, Source, XmadMode, PT, RZ};

/// Inputs an invocation reads from outside the register file.
pub trait Environment {
    fn global_load(&self, _address: u64, _size: usize) -> Option<[u8; 16]> {
        None
    }
    /// Write to global memory, visible to every later load. False if refused.
    fn global_store(&self, _address: u64, _bytes: &[u8]) -> bool {
        false
    }
    fn max_array_2d(&self, _handle: u32, _coords: [u32; 3], _v: u32) -> bool {
        false
    }
    /// Stage a typed surface store. Callers must discard staged writes on failure.
    fn store_array_2d(&self, _handle: u32, _coords: [u32; 3], _rgba: [u32; 4]) -> bool {
        false
    }
    fn texel_array_2d(&self, _handle: u16, _layer: u32, _xy: [i32; 2]) -> Option<[f32; 4]> {
        None
    }
    fn texel_lod_2d(&self, handle: u16, xy: [i32; 2], level: u32) -> Option<[f32; 4]> {
        if level == 0 {
            self.texel_2d(handle, xy)
        } else {
            None
        }
    }
    /// Unfiltered level-zero integer fetch. No wrapping or implicit LOD.
    fn texel_2d(&self, _handle: u16, _xy: [i32; 2]) -> Option<[f32; 4]> {
        None
    }
    /// Requested mip extent of a bound 2D texture.
    fn texture_size_2d(&self, _handle: u16, _lod: u32) -> Option<[u32; 2]> {
        None
    }
    /// Column and row of the pixel in its quad of two by two pixels, which
    /// starts at even coordinates. None outside of pixel programs.
    fn quad_place(&self) -> Option<[u32; 2]> {
        None
    }
    /// 1.0 if the window starts at its upper left corner, -1.0 if at the lower.
    fn y_direction(&self) -> Option<f32> {
        None
    }
    /// 32-bit word of c[bank][offset]; None when the buffer is unbound or short.
    fn constant(&self, bank: u8, offset: u32) -> Option<u32>;
    /// Raw vertex input (ALD) or interpolated fragment input (IPA) at byte address `attr`.
    fn attribute(&self, attr: u16) -> Option<u32>;
    /// Flat or centroid samples require an explicit source, since they can
    /// differ from the normal pixel-center interpolant.
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool) -> Option<u32> {
        if flat || centroid {
            None
        } else {
            self.attribute(attr)
        }
    }
    /// RGBA sample of texture `handle` at (x, y), explicit level of detail
    /// and integer texel offset (AOFFI; zero when absent).
    /// None when the texture is unbound or unsupported.
    fn texture_2d(
        &self,
        _handle: u16,
        _x: f32,
        _y: f32,
        _lod: f32,
        _offset: [i32; 2],
    ) -> Option<[f32; 4]> {
        None
    }
    /// RGBA sample with implicit level of detail plus `bias` (TEX.LB).
    /// One invocation has no derivatives, so environments define the level.
    fn texture_2d_bias(
        &self,
        _handle: u16,
        _x: f32,
        _y: f32,
        _bias: f32,
        _offset: [i32; 2],
    ) -> Option<[f32; 4]> {
        None
    }
    /// RGBA sample of one array layer. `implicit` marks an implicit level of
    /// detail, which only single-level images can satisfy.
    fn texture_array_2d(
        &self,
        _handle: u16,
        _layer: u32,
        _uv: [f32; 2],
        _implicit: bool,
    ) -> Option<[f32; 4]> {
        None
    }
    /// RGBA sample of one array layer with an implicit-level bias.
    fn texture_array_2d_bias(
        &self,
        _handle: u16,
        _layer: u32,
        _uv: [f32; 2],
        _bias: f32,
    ) -> Option<[f32; 4]> {
        None
    }
    /// One component of the four texels a linear 2D sample would blend, in
    /// the order lower left, lower right, upper right, upper left, where
    /// lower means the larger Y coordinate.
    fn gather_2d(&self, _handle: u16, _uv: [f32; 2], _component: u8) -> Option<[f32; 4]> {
        None
    }
    /// RGBA sample of a 3D texture. `bias` is None for level zero, otherwise
    /// it is added to the implicit level of detail.
    fn texture_3d(&self, _handle: u16, _uvw: [f32; 3], _bias: Option<f32>) -> Option<[f32; 4]> {
        None
    }
    /// RGBA sample of a cube in some direction, at some level of detail.
    fn texture_cube(&self, _handle: u16, _direction: [f32; 3], _lod: f32) -> Option<[f32; 4]> {
        None
    }
}

/// TEXS component selection from memory of the public encoding (unverified):
/// with d1 = RZ one or two components go to d0, d0+1; otherwise three or
/// four components go to d0, d0+1, d1, d1+1.
pub fn texs_components(mask: u8, two_registers: bool) -> Option<&'static [usize]> {
    Some(match (two_registers, mask) {
        (false, 0) => &[0],
        (false, 1) => &[1],
        (false, 2) => &[2],
        (false, 3) => &[3],
        (false, 4) => &[0, 1],
        (false, 5) => &[0, 3],
        (false, 6) => &[1, 3],
        (false, 7) => &[2, 3],
        (true, 0) => &[0, 1, 2],
        (true, 1) => &[0, 1, 3],
        (true, 2) => &[0, 2, 3],
        (true, 3) => &[1, 2, 3],
        (true, 4) => &[0, 1, 2, 3],
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// No register exports survive a discarded fragment.
    Discarded,
    Unsupported {
        at: usize,
        instr: Instr,
    },
    Constant {
        at: usize,
        bank: u8,
        offset: u32,
    },
    Attribute {
        at: usize,
        attr: u16,
    },
    BadCompare {
        at: usize,
        cmp: u8,
    },
    BadBoolOp {
        at: usize,
        op: u8,
    },
    BadScale {
        at: usize,
        scale: u8,
    },
    Texture {
        at: usize,
        handle: u16,
    },
    /// An indirect branch left the decodable program or broke its control stack.
    IndirectTarget {
        at: usize,
    },
    /// A branch tests condition codes that nothing has set. `at` is its block.
    Condition {
        at: usize,
        cc: u8,
    },
    /// The invocation did not exit within the step budget.
    StepBudget,
}

/// Condition-code flags produced by `.CC` operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CcFlags {
    pub zf: bool,
    pub sf: bool,
    pub cf: bool,
    pub of: bool,
}

impl CcFlags {
    /// Of a result as it was written, so after saturation.
    pub fn of_float(v: f32) -> Self {
        Self {
            zf: v == 0. || v.is_nan(),
            sf: v < 0. || v.is_nan(),
            cf: false,
            of: false,
        }
    }
}

/// Result of a test of the condition codes. None for tests of anything else.
pub(crate) fn condition(test: u8, flags: CcFlags) -> Option<bool> {
    // Results that are not numbers are both zero and negative.
    let nan = flags.zf && flags.sf;
    let less = flags.sf != flags.of;
    Some(match test {
        0 => false,
        1 => less && !nan,
        2 => flags.zf && !nan,
        3 => (flags.zf || less) && !nan,
        4 => !flags.zf && !less,
        5 => !flags.zf,
        6 => !less,
        7 => !nan,
        8 => nan,
        9 => less,
        10 => flags.zf,
        11 => flags.zf || less,
        12 => !(flags.zf || less) || nan,
        13 => !flags.zf || nan,
        14 => !less || nan,
        15 => true,
        17 => flags.cf,
        22 => !flags.cf,
        _ => return None,
    })
}
/// Whether a branch whose guard holds is taken. Flags that nothing has set
/// have no value to test.
pub(crate) fn branch_taken(at: usize, cc: u8, flags: Option<CcFlags>) -> Result<bool, ExecError> {
    if cc == crate::cfg::CC_ALWAYS {
        return Ok(true);
    }
    (flags.and_then(|flags| condition(cc, flags))).ok_or(ExecError::Condition { at, cc })
}

/// Register and predicate state after EXIT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub carry: Option<bool>,
    pub cc: Option<CcFlags>,
    pub registers: [u32; 255],
    /// Direct vertex stores by byte offset. Missing outputs stay absent.
    pub vertex_outputs: std::collections::BTreeMap<u16, u32>,
    /// P0..P6 (PT is implicit).
    pub predicates: [bool; 7],
}

impl Default for State {
    fn default() -> Self {
        State {
            carry: None,
            cc: None,
            registers: [0; 255],
            vertex_outputs: Default::default(),
            predicates: [false; 7],
        }
    }
}

impl State {
    fn reg(&self, r: u8) -> u32 {
        if r == RZ {
            0
        } else {
            self.registers[r as usize]
        }
    }
    fn set(&mut self, r: u8, v: u32) {
        if r != RZ {
            self.registers[r as usize] = v;
        }
    }
    fn pred(&self, p: Pred) -> bool {
        let v = if p.index == PT {
            true
        } else {
            self.predicates[p.index as usize]
        };
        v != p.negate
    }
    fn set_pred(&mut self, index: u8, v: bool) {
        if index != PT {
            self.predicates[index as usize] = v;
        }
    }
}

/// Maxwell float compare codes (ordered 1-6, unordered 9-14).
#[inline(always)]
pub fn compare(cmp: u8, a: f32, b: f32) -> Option<bool> {
    let unordered = a.is_nan() || b.is_nan();
    let base = |c: u8| match c {
        1 => a < b,
        2 => a == b,
        3 => a <= b,
        4 => a > b,
        5 => a != b && !unordered,
        6 => a >= b,
        _ => unreachable!(),
    };
    Some(match cmp {
        0 => false,
        1..=6 => base(cmp),
        7 => !unordered,
        8 => unordered,
        9..=14 => unordered || base(cmp - 8),
        15 => true,
        _ => return None,
    })
}

fn bool_op(op: u8, a: bool, b: bool) -> Option<bool> {
    match op {
        0 => Some(a && b),
        1 => Some(a || b),
        2 => Some(a != b),
        _ => None,
    }
}

pub(crate) fn modify(x: f32, abs: bool, neg: bool) -> f32 {
    let x = if abs { x.abs() } else { x };
    if neg {
        -x
    } else {
        x
    }
}

/// FMZ: a zero or subnormal factor forces the product to zero.
#[inline(always)]
pub(crate) fn zero_product(fmz: bool, x: f32, y: f32) -> bool {
    let zero = |v: f32| v == 0.0 || v.is_subnormal();
    fmz && (zero(x) || zero(y))
}
/// Field of a BFE: start in the low byte of `control`, width in the next one.
#[inline(always)]
pub(crate) fn extract_field(x: u32, control: u32, signed: bool, reverse: bool) -> u32 {
    let (start, width) = (control & 255, control >> 8 & 255);
    let x = if reverse { x.reverse_bits() } else { x };
    let sign = if signed { ((x as i32) >> 31) as u32 } else { 0 };
    // The shifts stay below 32 whatever the control word holds.
    let shift = 32 - width.clamp(1, 32).min(32 - start.min(31));
    let left = x >> start.min(31) << shift;
    let field = if signed {
        ((left as i32) >> shift) as u32
    } else {
        left >> shift
    };
    match (width, start) {
        (0, _) => 0,
        (_, 32..) => sign,
        _ => field,
    }
}
/// Bits a BFI writes. A field that starts past the end writes nothing, and one
/// that crosses the end is cut short.
pub(crate) fn insert_mask(field: u32) -> u32 {
    let (start, width) = (field & 255, (field >> 8) & 255);
    let ones = 1u32.checked_shl(width).unwrap_or(0).wrapping_sub(1);
    ones.checked_shl(start).unwrap_or(0)
}

#[inline(always)]
pub(crate) fn saturate(x: f32, sat: bool) -> f32 {
    if sat {
        // NaN saturates to 0.
        if x.is_nan() {
            0.0
        } else {
            x.clamp(0.0, 1.0)
        }
    } else {
        x
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    Before,
    After,
}

/// Execute one invocation from the entry block, starting from `state`.
pub fn run(
    listing: &Listing,
    cfg: &Cfg,
    env: &dyn Environment,
    state: State,
    max_steps: usize,
) -> Result<State, ExecError> {
    let mut remaining = max_steps;
    run_metered(listing, cfg, env, state, max_steps, &mut remaining)
}

/// Charge each visited instruction, including predicated-off and failed
/// operations, to a shared budget across fragment invocations.
pub fn run_metered(
    listing: &Listing,
    cfg: &Cfg,
    env: &dyn Environment,
    state: State,
    max_steps: usize,
    remaining: &mut usize,
) -> Result<State, ExecError> {
    run_observed(listing, cfg, env, state, max_steps, remaining, |_, _, _| {})
}

/// [`run_metered`], calling `observe` with the state before and after every
/// executed instruction. For diagnostics only: it cannot alter execution.
pub fn run_observed(
    listing: &Listing,
    cfg: &Cfg,
    env: &dyn Environment,
    mut state: State,
    max_steps: usize,
    remaining: &mut usize,
    mut observe: impl FnMut(Instr, Observed, &State),
) -> Result<State, ExecError> {
    let code = &listing.instructions;
    let mut cfg = std::borrow::Cow::Borrowed(cfg);
    let mut block = cfg.entry();
    let mut steps = 0usize;
    loop {
        let b = &cfg.blocks[&block];
        for &(at, decoded) in &code[b.instructions.clone()] {
            steps += 1;
            if steps > max_steps {
                return Err(ExecError::StepBudget);
            }
            *remaining = remaining.checked_sub(1).ok_or(ExecError::StepBudget)?;
            if !state.pred(decoded.guard) {
                continue;
            }
            observe(decoded.instr, Observed::Before, &state);
            step(at, decoded.instr, env, &mut state)?;
            observe(decoded.instr, Observed::After, &state);
        }
        let guard_holds = |g: Pred| state.pred(g);
        block = match b.terminator {
            Terminator::Fallthrough(n) | Terminator::Jump(n) => n,
            Terminator::Branch {
                guard,
                cc,
                taken,
                not_taken,
            } => {
                if guard_holds(guard) && branch_taken(b.start, cc, state.cc)? {
                    taken
                } else {
                    not_taken
                }
            }
            Terminator::Exit => return Ok(state),
            Terminator::ExitIf { guard, not_taken } => {
                if guard_holds(guard) {
                    return Ok(state);
                }
                not_taken
            }
            Terminator::Indirect {
                guard,
                register,
                at,
                base,
                not_taken,
            } => match not_taken {
                Some(next) if !guard_holds(guard) => next,
                _ => {
                    let fail = ExecError::IndirectTarget { at };
                    let address = base + i64::from(state.reg(register) as i32);
                    if address % 8 != 0 {
                        return Err(fail);
                    }
                    let target = crate::cfg::landing(address).ok_or(fail.clone())?;
                    if !cfg.indirect.contains(&(at, target)) {
                        let wider = cfg.with_target(listing, at, target).map_err(|_| fail)?;
                        cfg = std::borrow::Cow::Owned(wider);
                    }
                    target
                }
            },
        };
    }
}

/// d = a + b + carry, with the condition codes of that sum if `cc`.
fn add<S: Registers>(s: &mut S, d: u8, [a, b]: [u32; 2], carry: bool, cc: bool) {
    let wide = u64::from(a) + u64::from(b) + u64::from(carry);
    let v = wide as u32;
    s.set(d, v);
    if cc {
        let flags = CcFlags {
            zf: v == 0,
            sf: (v as i32) < 0,
            cf: wide >> 32 != 0,
            of: (!(a ^ b) & (a ^ v)) >> 31 != 0,
        };
        s.set_flags(Some(flags.cf), flags);
    }
}

/// The registers one invocation works on: a whole [`State`], or one lane of
/// a batch. Both execute the same instruction definitions.
pub(crate) trait Registers {
    fn reg(&self, r: u8) -> u32;
    fn set(&mut self, r: u8, v: u32);
    fn pred(&self, p: Pred) -> bool;
    fn set_pred(&mut self, index: u8, v: bool);
    fn carry(&self) -> Option<bool>;
    fn cc(&self) -> Option<CcFlags>;
    fn set_flags(&mut self, carry: Option<bool>, cc: CcFlags);
    fn export(&mut self, address: u16, v: u32);
}
impl Registers for State {
    fn reg(&self, r: u8) -> u32 {
        State::reg(self, r)
    }
    fn set(&mut self, r: u8, v: u32) {
        State::set(self, r, v)
    }
    fn pred(&self, p: Pred) -> bool {
        State::pred(self, p)
    }
    fn set_pred(&mut self, index: u8, v: bool) {
        State::set_pred(self, index, v)
    }
    fn carry(&self) -> Option<bool> {
        self.carry
    }
    fn cc(&self) -> Option<CcFlags> {
        self.cc
    }
    fn set_flags(&mut self, carry: Option<bool>, cc: CcFlags) {
        self.carry = carry;
        self.cc = Some(cc);
    }
    fn export(&mut self, address: u16, v: u32) {
        self.vertex_outputs.insert(address, v);
    }
}

pub(crate) fn step<S: Registers>(
    at: usize,
    instr: Instr,
    env: &dyn Environment,
    s: &mut S,
) -> Result<(), ExecError> {
    let operand = |s: &S, src: Source, float: bool| -> Result<u32, ExecError> {
        Ok(match src {
            Source::Reg(r) => s.reg(r),
            Source::Cbuf { bank, offset } => env
                .constant(bank, offset)
                .ok_or(ExecError::Constant { at, bank, offset })?,
            Source::Imm20(i) if float => Source::imm_f32_bits(i),
            Source::Imm20(i) => Source::imm_i32(i) as u32,
        })
    };
    let f = |x: u32| f32::from_bits(x);
    match instr {
        // Control flow is handled by the CFG terminators.
        // All issued operations retire synchronously in the scalar executor.
        Instr::HalfPair {
            d,
            a,
            b,
            mode_a,
            mode_b,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            flush,
            op,
        } => {
            use crate::maxwell::HalfOp;
            use crate::packed::{lanes, narrow};
            let bits = match b {
                Source::Imm20(i) => ((i & 1023) << 6) | ((i >> 10) << 22),
                _ => operand(s, b, false)?,
            };
            let x = lanes(s.reg(a), mode_a, flush).map(|v| modify(v, abs_a, neg_a));
            let y = lanes(bits, mode_b, flush).map(|v| modify(v, abs_b, neg_b));
            match op {
                HalfOp::Add { out, sat } => {
                    let add = |i: usize| saturate(x[i] + y[i], sat);
                    let result = match out {
                        0 => narrow(add(0), flush) | narrow(add(1), flush) << 16,
                        1 => add(0).to_bits(),
                        2 => s.reg(d) & 0xffff0000 | narrow(add(0), flush),
                        _ => s.reg(d) & 0xffff | narrow(add(1), flush) << 16,
                    };
                    s.set(d, result);
                }
                HalfOp::Compare { cmp, bop, c, both } => {
                    let lo = compare(cmp, x[0], y[0]).ok_or(ExecError::BadCompare { at, cmp })?;
                    let hi = compare(cmp, x[1], y[1]).ok_or(ExecError::BadCompare { at, cmp })?;
                    let (p, q) = if both {
                        (lo && hi, !(lo && hi))
                    } else {
                        (lo, hi)
                    };
                    let cv = s.pred(c);
                    let combine =
                        |v| bool_op(bop, v, cv).ok_or(ExecError::BadBoolOp { at, op: bop });
                    s.set_pred((d >> 3) & 7, combine(p)?);
                    s.set_pred(d & 7, combine(q)?);
                }
            }
        }
        Instr::HalfMad {
            d,
            a,
            b,
            c,
            out,
            sat,
            flush,
            fmz,
        } => {
            use crate::maxwell::{HalfArg, HalfBits};
            use crate::packed::{lanes, mul_add_odd, narrow};
            let load = |arg: HalfArg| -> Result<[f32; 2], ExecError> {
                let bits = match arg.bits {
                    HalfBits::Source(b) => operand(s, b, false)?,
                    HalfBits::Word(w) => w,
                };
                Ok(lanes(bits, arg.mode, flush).map(|v| modify(v, arg.abs, arg.neg)))
            };
            let x = load(a)?;
            let y = b.map(load).transpose()?;
            let z = c.map(load).transpose()?;
            let lane = |i: usize, wide: bool| {
                let v = match (y, z) {
                    (Some(y), z) if zero_product(fmz, x[i], y[i]) => z.map_or(0., |z| 0. + z[i]),
                    (Some(y), Some(z)) if wide => x[i].mul_add(y[i], z[i]),
                    (Some(y), Some(z)) => mul_add_odd(x[i], y[i], z[i]),
                    (Some(y), None) if wide => x[i] * y[i],
                    (Some(y), None) => mul_add_odd(x[i], y[i], -0.),
                    (None, z) => x[i] + z.map_or(-0., |z| z[i]),
                };
                saturate(v, sat)
            };
            let half = |i| narrow(lane(i, false), flush);
            let result = match out {
                0 => half(0) | half(1) << 16,
                1 => lane(0, true).to_bits(),
                2 => s.reg(d) & 0xffff_0000 | half(0),
                _ => s.reg(d) & 0xffff | half(1) << 16,
            };
            s.set(d, result);
        }
        Instr::SurfaceMax {
            value,
            coord,
            handle_reg,
        } if coord <= 252 && handle_reg != RZ => {
            if !env.max_array_2d(
                s.reg(handle_reg),
                std::array::from_fn(|i| s.reg(coord + i as u8)),
                s.reg(value),
            ) {
                return Err(ExecError::Unsupported { at, instr });
            }
        }
        Instr::SurfaceStore {
            value,
            coord,
            dimension: 4,
            raw: false,
            mask: 15,
            bounds: 0,
            handle: None,
            handle_reg,
        } if value <= 251 && coord <= 252 && handle_reg != RZ => {
            if !env.store_array_2d(
                s.reg(handle_reg),
                std::array::from_fn(|i| s.reg(coord + i as u8)),
                std::array::from_fn(|i| s.reg(value + i as u8)),
            ) {
                return Err(ExecError::Unsupported { at, instr });
            }
        }
        Instr::Kill => return Err(ExecError::Discarded),
        Instr::Depbar => {}
        Instr::LoadConstant {
            d,
            a,
            bank,
            offset,
            size,
        } if size <= 5 => {
            let offset = s.reg(a).wrapping_add_signed(i32::from(offset));
            let bytes = 1u32 << (size / 2);
            let bytes = if size == 5 { 8 } else { bytes };
            let bad = ExecError::Constant { at, bank, offset };
            if offset % bytes != 0 || offset > 65536 - bytes || d == RZ || (size == 5 && d >= 254) {
                return Err(bad);
            }
            let word =
                env.constant(bank, offset & !3)
                    .ok_or(ExecError::Constant { at, bank, offset })?;
            let bits = word >> ((offset & 3) * 8);
            let v = match size {
                0 => bits & 255,
                1 => bits as i8 as i32 as u32,
                2 => bits & 65535,
                3 => bits as i16 as i32 as u32,
                5 => {
                    let hi = env.constant(bank, offset + 4).ok_or(ExecError::Constant {
                        at,
                        bank,
                        offset: offset + 4,
                    })?;
                    s.set(d + 1, hi);
                    bits
                }
                _ => bits,
            };
            s.set(d, v)
        }
        Instr::TextureSize {
            d,
            handle,
            mask,
            lod,
        } if (1..=3).contains(&mask) && u32::from(d) + mask.count_ones() <= 255 => {
            let extent = env
                .texture_size_2d(handle, s.reg(lod))
                .ok_or(ExecError::Texture { at, handle })?;
            let mut dst = d;
            for (axis, size) in extent.into_iter().enumerate() {
                if mask & (1 << axis) != 0 {
                    s.set(dst, size);
                    dst += 1;
                }
            }
        }
        Instr::Nop
        | Instr::Exit { .. }
        | Instr::Bra { .. }
        | Instr::Brx { .. }
        | Instr::Ssy { .. }
        | Instr::Sync { .. }
        | Instr::Pbk { .. }
        | Instr::Brk { .. } => {}
        Instr::VertexAttribute {
            store,
            first,
            attr,
            count,
        } => {
            if !(1..=4).contains(&count)
                || attr % 4 != 0
                || u32::from(attr) + 4 * u32::from(count) > 1024
                || u16::from(first) + u16::from(count) > 255
            {
                return Err(ExecError::Unsupported { at, instr });
            }
            for i in 0..count {
                let address = attr + 4 * u16::from(i);
                if store {
                    s.export(address, s.reg(first + i));
                } else {
                    let value = env
                        .attribute(address)
                        .ok_or(ExecError::Attribute { at, attr: address })?;
                    s.set(first + i, value);
                }
            }
        }
        Instr::Mov { d, b, .. } => {
            let v = operand(s, b, false)?;
            s.set(d, v)
        }
        Instr::Mov32i { d, imm, .. } => s.set(d, imm),
        Instr::Fadd {
            cc,
            d,
            a,
            b,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            sat,
        } => {
            let x = modify(f(s.reg(a)), abs_a, neg_a);
            let y = modify(f(operand(s, b, true)?), abs_b, neg_b);
            let v = saturate(x + y, sat);
            s.set(d, v.to_bits());
            if cc {
                s.set_flags(None, CcFlags::of_float(v));
            }
        }
        Instr::Fmul {
            cc,
            d,
            a,
            b,
            neg_b,
            sat,
            scale,
            fmz,
        } => {
            let k = match scale {
                0 => 1.0,
                1 => 0.5,
                2 => 0.25,
                3 => 0.125,
                4 => 8.0,
                5 => 4.0,
                6 => 2.0,
                _ => return Err(ExecError::BadScale { at, scale }),
            };
            let y = modify(f(operand(s, b, true)?), false, neg_b);
            let x = f(s.reg(a));
            let v = if zero_product(fmz, x, y) {
                0.0
            } else {
                x * y * k
            };
            let v = saturate(v, sat);
            s.set(d, v.to_bits());
            if cc {
                s.set_flags(None, CcFlags::of_float(v));
            }
        }
        Instr::Fmul32i {
            d,
            a,
            imm,
            sat,
            fmz,
        } => {
            let (x, y) = (f(s.reg(a)), f(imm));
            let v = if zero_product(fmz, x, y) { 0.0 } else { x * y };
            s.set(d, saturate(v, sat).to_bits())
        }
        Instr::Ffma {
            cc,
            d,
            a,
            b,
            c,
            neg_b,
            neg_c,
            sat,
            fmz,
        } => {
            let y = modify(f(operand(s, b, true)?), false, neg_b);
            let z = modify(f(operand(s, c, true)?), false, neg_c);
            let x = f(s.reg(a));
            let v = if zero_product(fmz, x, y) {
                0.0 + z
            } else {
                x.mul_add(y, z)
            };
            let v = saturate(v, sat);
            s.set(d, v.to_bits());
            if cc {
                s.set_flags(None, CcFlags::of_float(v));
            }
        }
        Instr::Fmnmx {
            d,
            a,
            b,
            pred,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = modify(f(s.reg(a)), abs_a, neg_a);
            let y = modify(f(operand(s, b, true)?), abs_b, neg_b);
            let v = if s.pred(pred) { x.min(y) } else { x.max(y) };
            s.set(d, v.to_bits())
        }
        Instr::Iset {
            d,
            a,
            b,
            signed,
            cmp,
            bop,
            c,
            float_result,
        } => {
            let sign = if signed { 1 << 31 } else { 0 };
            let x = s.reg(a) ^ sign;
            let y = operand(s, b, false)? ^ sign;
            let r = match cmp {
                0 => false,
                1 => x < y,
                2 => x == y,
                3 => x <= y,
                4 => x > y,
                5 => x != y,
                6 => x >= y,
                7 => true,
                _ => return Err(ExecError::BadCompare { at, cmp }),
            };
            let pv = bool_op(bop, r, s.pred(c)).ok_or(ExecError::BadBoolOp { at, op: bop })?;
            let on = if float_result { 1f32.to_bits() } else { !0 };
            s.set(d, if pv { on } else { 0 });
        }
        Instr::Isetp {
            p,
            q,
            a,
            b,
            signed,
            cmp,
            bop,
            c,
        } => {
            let sign = if signed { 1 << 31 } else { 0 };
            let x = s.reg(a) ^ sign;
            let y = operand(s, b, false)? ^ sign;
            let r = match cmp {
                0 => false,
                1 => x < y,
                2 => x == y,
                3 => x <= y,
                4 => x > y,
                5 => x != y,
                6 => x >= y,
                7 => true,
                _ => return Err(ExecError::BadCompare { at, cmp }),
            };
            let cv = s.pred(c);
            let pv = bool_op(bop, r, cv).ok_or(ExecError::BadBoolOp { at, op: bop })?;
            let qv = bool_op(bop, !r, cv).expect("checked");
            s.set_pred(p, pv);
            s.set_pred(q, qv);
        }
        Instr::Bfe {
            d,
            a,
            b,
            signed,
            reverse,
        } => {
            let control = operand(s, b, false)?;
            let v = extract_field(s.reg(a), control, signed, reverse);
            s.set(d, v);
        }
        Instr::Bfi { d, a, b, c } => {
            let (field, base) = (operand(s, b, false)?, operand(s, c, false)?);
            let mask = insert_mask(field);
            s.set(d, base & !mask | s.reg(a).wrapping_shl(field) & mask)
        }
        Instr::Imnmx {
            d,
            a,
            b,
            signed,
            pred,
        } => {
            let sign = if signed { 1 << 31 } else { 0 };
            let x = s.reg(a);
            let y = operand(s, b, false)?;
            s.set(
                d,
                if ((x ^ sign) < (y ^ sign)) == s.pred(pred) {
                    x
                } else {
                    y
                },
            );
        }
        Instr::Fsetp {
            p,
            q,
            a,
            b,
            cmp,
            bop,
            c,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = modify(f(s.reg(a)), abs_a, neg_a);
            let y = modify(f(operand(s, b, true)?), abs_b, neg_b);
            let r = compare(cmp, x, y).ok_or(ExecError::BadCompare { at, cmp })?;
            let cv = s.pred(c);
            let pv = bool_op(bop, r, cv).ok_or(ExecError::BadBoolOp { at, op: bop })?;
            let qv = bool_op(bop, !r, cv).expect("checked");
            s.set_pred(p, pv);
            s.set_pred(q, qv);
        }
        Instr::R2p { a, shift, b } => {
            let value = s.reg(a) >> shift;
            let mask = operand(s, b, false)?;
            for p in (0..PT).filter(|p| mask >> p & 1 != 0) {
                s.set_pred(p, value >> p & 1 != 0);
            }
        }
        Instr::S2r {
            d,
            register: crate::maxwell::Y_DIRECTION,
        } => {
            let direction = env.y_direction();
            let direction = direction.ok_or(ExecError::Unsupported { at, instr })?;
            s.set(d, direction.to_bits());
        }
        Instr::Fswzadd { d, a, b, rows } => {
            let place = env
                .quad_place()
                .ok_or(ExecError::Unsupported { at, instr })?;
            let [x, y] = [s.reg(a), s.reg(b)].map(f);
            let second = place[usize::from(rows)] != 0;
            s.set(d, if second { y - x } else { x - y }.to_bits());
        }
        Instr::Csetp { p, q, test, bop, c } => {
            let flags = s.cc().ok_or(ExecError::Unsupported { at, instr })?;
            let r = condition(test, flags).ok_or(ExecError::Unsupported { at, instr })?;
            let cv = s.pred(c);
            let pv = bool_op(bop, r, cv).ok_or(ExecError::BadBoolOp { at, op: bop })?;
            let qv = bool_op(bop, !r, cv).expect("checked");
            s.set_pred(p, pv);
            s.set_pred(q, qv);
        }
        Instr::Psetp {
            p,
            q,
            a,
            b,
            c,
            bop1,
            bop2,
        } => {
            let r =
                bool_op(bop1, s.pred(a), s.pred(b)).ok_or(ExecError::BadBoolOp { at, op: bop1 })?;
            let cv = s.pred(c);
            let pv = bool_op(bop2, r, cv).ok_or(ExecError::BadBoolOp { at, op: bop2 })?;
            let qv = bool_op(bop2, !r, cv).expect("checked");
            s.set_pred(p, pv);
            s.set_pred(q, qv);
        }
        Instr::Mufu {
            d,
            a,
            op,
            neg,
            abs,
            sat,
        } => {
            let x = modify(f(s.reg(a)), abs, neg);
            let v = match op {
                MufuOp::Cos => x.cos(),
                MufuOp::Sin => x.sin(),
                MufuOp::Ex2 => x.exp2(),
                MufuOp::Lg2 => x.log2(),
                MufuOp::Rcp => 1.0 / x,
                MufuOp::Rsq => 1.0 / x.sqrt(),
                MufuOp::Sqrt => x.sqrt(),
                MufuOp::Rcp64h | MufuOp::Rsq64h => {
                    return Err(ExecError::Unsupported { at, instr })
                }
            };
            s.set(d, saturate(v, sat).to_bits())
        }
        Instr::Iscadd {
            cc,
            d,
            a,
            b,
            shift,
            neg_a,
            neg_b,
        } if shift < 32 && !(cc && (neg_a || neg_b)) => {
            let x = s.reg(a) << shift;
            let y = operand(s, b, false)?;
            if cc {
                add(s, d, [x, y], false, true);
                return Ok(());
            }
            let scaled = if neg_a { x.wrapping_neg() } else { x };
            s.set(
                d,
                if neg_b {
                    scaled.wrapping_sub(y)
                } else {
                    scaled.wrapping_add(y)
                },
            );
        }
        Instr::Iadd {
            d,
            a,
            b,
            neg_a,
            neg_b,
            sat: false,
            x,
            cc,
        } => {
            if neg_a && neg_b && (x || cc) {
                return Err(ExecError::Unsupported { at, instr });
            }
            let lhs = s.reg(a);
            let rhs = operand(s, b, false)?;
            if neg_a && neg_b {
                s.set(d, lhs.wrapping_add(rhs).wrapping_neg());
            } else {
                // A subtraction uses complement plus one. Its extended
                // high word consumes the low word's no-borrow bit instead.
                let carry = if x {
                    s.carry().ok_or(ExecError::Unsupported { at, instr })?
                } else {
                    neg_a || neg_b
                };
                let lhs_eff = if neg_a { !lhs } else { lhs };
                let rhs_eff = if neg_b { !rhs } else { rhs };
                add(s, d, [lhs_eff, rhs_eff], carry, cc);
            }
        }
        Instr::Iadd3 { d, a, b, c, neg } => {
            let parts = [s.reg(a), operand(s, b, false)?, s.reg(c)];
            let sum = parts.into_iter().zip(neg).fold(0u32, |sum, (v, neg)| {
                if neg {
                    sum.wrapping_sub(v)
                } else {
                    sum.wrapping_add(v)
                }
            });
            s.set(d, sum);
        }
        Instr::Fcmp { d, a, b, c, cmp } => {
            let z = f(operand(s, c, true)?);
            let r = compare(cmp, z, 0.0).ok_or(ExecError::BadCompare { at, cmp })?;
            let v = if r { s.reg(a) } else { operand(s, b, true)? };
            s.set(d, v)
        }
        Instr::Fset {
            cc,
            d,
            a,
            b,
            cmp,
            bop,
            c,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            float_result,
        } => {
            let x = modify(f(s.reg(a)), abs_a, neg_a);
            let y = modify(f(operand(s, b, true)?), abs_b, neg_b);
            let r = compare(cmp, x, y).ok_or(ExecError::BadCompare { at, cmp })?;
            let v = bool_op(bop, r, s.pred(c)).ok_or(ExecError::BadBoolOp { at, op: bop })?;
            let out = match (v, float_result) {
                (false, _) => 0,
                (true, true) => 1.0f32.to_bits(),
                (true, false) => u32::MAX,
            };
            s.set(d, out);
            if cc {
                s.set_flags(None, CcFlags::of_float(if v { 1. } else { 0. }));
            }
        }
        Instr::Ipa {
            d,
            attr,
            index,
            multiplier,
            mode,
            sample,
            sat,
        } if index == RZ && ((mode <= 1 && sample <= 1) || (mode == 2 && sample == 0)) => {
            let v = f(env
                .interpolation(attr, mode == 2, sample == 1)
                .ok_or(ExecError::Attribute { at, attr })?);
            let v = if mode == 1 {
                v * f(s.reg(multiplier))
            } else {
                v
            };
            s.set(d, saturate(v, sat).to_bits())
        }
        Instr::Xmad {
            d,
            a,
            b,
            c,
            sign_a,
            sign_b,
            high_a,
            high_b,
            psl,
            mrg,
            x: false,
            cc: false,
            mode,
        } => {
            let half = |v: u32, high: bool, signed: bool| -> u32 {
                let h = if high { v >> 16 } else { v & 0xffff };
                if signed {
                    h as u16 as i16 as i32 as u32
                } else {
                    h
                }
            };
            let bv = match b {
                // Immediate forms hold an unsigned 16-bit value.
                Source::Imm20(i) => i & 0xffff,
                _ => operand(s, b, false)?,
            };
            let ha = half(s.reg(a), high_a, sign_a);
            let hb = half(bv, high_b, sign_b);
            let mut product = ha.wrapping_mul(hb);
            if psl {
                product <<= 16;
            }
            let cv = operand(s, c, false)?;
            let addend = match mode {
                XmadMode::Full => cv,
                XmadMode::Lo => cv & 0xffff,
                XmadMode::Hi => cv >> 16,
                XmadMode::Bcc => cv.wrapping_add(bv << 16),
                XmadMode::Csfu if ha == 0 || hb == 0 => cv,
                XmadMode::Csfu => cv.wrapping_sub(((ha >> 31) + (hb >> 31)) << 16),
            };
            let mut v = product.wrapping_add(addend);
            if mrg {
                v = (v & 0xffff) | (bv << 16);
            }
            s.set(d, v)
        }
        // Scalar 2D operations use A and B for XY without a separate LOD.
        // With explicit LOD the XY pair begins at A and B holds the level.
        Instr::TldsArray {
            d0,
            d1,
            a,
            b,
            handle,
            mask,
        }
        | Instr::Tlds2d {
            explicit: _,
            aoffi: _,
            d0,
            d1,
            a,
            b,
            handle,
            mask,
        }
        | Instr::Texs {
            d0,
            d1,
            a,
            b,
            handle,
            kind: 1..=3 | 7 | 8 | 10 | 11 | 13,
            mask,
        } => {
            let comps =
                texs_components(mask, d1 != RZ).ok_or(ExecError::Unsupported { at, instr })?;
            let texel = match instr {
                Instr::TldsArray { .. } => {
                    if b >= 254 || (comps.len() > 1 && d0 >= 254) || (comps.len() == 4 && d1 >= 254)
                    {
                        return Err(ExecError::Unsupported { at, instr });
                    }
                    env.texel_array_2d(handle, s.reg(a), [s.reg(b) as i32, s.reg(b + 1) as i32])
                }
                Instr::Tlds2d {
                    explicit, aoffi, ..
                } if explicit || aoffi => {
                    if a >= 254 || (explicit && aoffi && b >= 254) {
                        return Err(ExecError::Unsupported { at, instr });
                    }
                    let mut xy = [s.reg(a) as i32, s.reg(a + 1) as i32];
                    if aoffi {
                        let packed = s.reg(b + u8::from(explicit));
                        for (i, v) in xy.iter_mut().enumerate() {
                            let delta = ((packed >> (4 * i)) as i32) << 28 >> 28;
                            *v = v.wrapping_add(delta);
                        }
                    }
                    env.texel_lod_2d(handle, xy, if explicit { s.reg(b) } else { 0 })
                }
                Instr::Texs { kind: 3, .. } => env.texture_2d(
                    handle,
                    f(s.reg(a)),
                    f(s.reg(a.saturating_add(1))),
                    f(s.reg(b)),
                    [0, 0],
                ),
                Instr::Tlds2d { .. } => env.texel_2d(handle, [s.reg(a) as i32, s.reg(b) as i32]),
                // Array forms: integer layer and X from a pair, then Y.
                Instr::Texs {
                    kind: kind @ (7 | 8),
                    ..
                } => {
                    if a >= 254 {
                        return Err(ExecError::Unsupported { at, instr });
                    }
                    let uv = [f(s.reg(a + 1)), f(s.reg(b))];
                    env.texture_array_2d(handle, s.reg(a), uv, kind == 7)
                }
                // 3D: the first two coordinates from a pair, then the last.
                Instr::Texs {
                    kind: kind @ (10 | 11),
                    ..
                } => {
                    if a >= 254 {
                        return Err(ExecError::Unsupported { at, instr });
                    }
                    let uvw = [a, a + 1, b].map(|r| f(s.reg(r)));
                    env.texture_3d(handle, uvw, (kind == 10).then_some(0.))
                }
                // A cube at a level: the direction from a on into b, then that.
                Instr::Texs { kind: 13, .. } => {
                    if a >= 254 || b >= 254 {
                        return Err(ExecError::Unsupported { at, instr });
                    }
                    let direction = [a, a + 1, b].map(|r| f(s.reg(r)));
                    env.texture_cube(handle, direction, f(s.reg(b + 1)))
                }
                Instr::Texs { kind: 1, .. } => {
                    env.texture_2d_bias(handle, f(s.reg(a)), f(s.reg(b)), 0., [0, 0])
                }
                _ => env.texture_2d(handle, f(s.reg(a)), f(s.reg(b)), 0.0, [0, 0]),
            }
            .ok_or(ExecError::Texture { at, handle })?;
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            if d0 == RZ {
                return Err(ExecError::Unsupported { at, instr });
            }
            for (i, c) in comps.iter().enumerate() {
                s.set(targets[i], texel[*c].to_bits());
            }
        }
        // 2D, LZ, optional AOFFI; no depth compare, derivatives or array.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 2,
            mask,
            dc: false,
            aoffi,
            blod: 1,
            ndv: false,
            ..
        } if d != RZ && a != RZ && (!aoffi || b != RZ) => {
            let offset = if aoffi {
                let packed = s.reg(b);
                let nibble = |v: u32| ((v & 0xf) as i32) << 28 >> 28;
                [nibble(packed), nibble(packed >> 4)]
            } else {
                [0, 0]
            };
            let texel = env
                .texture_2d(
                    handle,
                    f(s.reg(a)),
                    f(s.reg(a.saturating_add(1))),
                    0.0,
                    offset,
                )
                .ok_or(ExecError::Texture { at, handle })?;
            // Enabled components are written to consecutive registers from d.
            let mut target = d;
            for (c, value) in texel.iter().enumerate() {
                if mask & (1 << c) != 0 {
                    s.set(target, value.to_bits());
                    target = target.saturating_add(1);
                }
            }
        }
        // Scalar gather without offset, depth compare or half results.
        Instr::Tld4s {
            d0,
            d1,
            a,
            b,
            handle,
            component,
            aoffi: false,
            dc: false,
            half: false,
        } if d0 != 254 && d1 != 254 => {
            let texels = env
                .gather_2d(handle, [f(s.reg(a)), f(s.reg(b))], component)
                .ok_or(ExecError::Texture { at, handle })?;
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            for (target, v) in targets.into_iter().zip(texels) {
                s.set(target, v.to_bits());
            }
        }
        // 2D gather without array, depth compare, offsets or derivatives.
        Instr::Tld4 {
            d,
            a,
            handle,
            tex_type: 2,
            mask,
            component,
            form: 0,
            dc: false,
            ndv: false,
            ..
        } if a < 254 && u32::from(d) + mask.count_ones() <= 255 => {
            let uv = [f(s.reg(a)), f(s.reg(a + 1))];
            let texels = env
                .gather_2d(handle, uv, component)
                .ok_or(ExecError::Texture { at, handle })?;
            let enabled = (0..4).filter(|i| mask & (1 << i) != 0);
            for (target, i) in (d..).zip(enabled) {
                s.set(target, texels[i].to_bits());
            }
        }
        // 2D with LOD bias (implicit level); bias in b, then AOFFI.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 2,
            mask,
            dc: false,
            aoffi,
            blod: 2,
            ndv: false,
            ..
        } if d != RZ && a != RZ && b != RZ => {
            let bias = f(s.reg(b));
            let offset = if aoffi {
                let packed = s.reg(b.saturating_add(1));
                let nibble = |v: u32| ((v & 0xf) as i32) << 28 >> 28;
                [nibble(packed), nibble(packed >> 4)]
            } else {
                [0, 0]
            };
            let texel = env
                .texture_2d_bias(
                    handle,
                    f(s.reg(a)),
                    f(s.reg(a.saturating_add(1))),
                    bias,
                    offset,
                )
                .ok_or(ExecError::Texture { at, handle })?;
            let mut target = d;
            for (c, value) in texel.iter().enumerate() {
                if mask & (1 << c) != 0 {
                    s.set(target, value.to_bits());
                    target = target.saturating_add(1);
                }
            }
        }
        // 3D at level zero or with LOD bias. Offsets stay unsupported.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 4,
            mask,
            dc: false,
            aoffi: false,
            blod: blod @ 1..=2,
            ndv: false,
            ..
        } if d != RZ && a != RZ && (blod == 1 || b != RZ) => {
            let uvw = [0, 1, 2].map(|i| f(s.reg(a.saturating_add(i))));
            let bias = (blod == 2).then(|| f(s.reg(b)));
            let texel = env
                .texture_3d(handle, uvw, bias)
                .ok_or(ExecError::Texture { at, handle })?;
            let mut target = d;
            for (c, value) in texel.iter().enumerate() {
                if mask & (1 << c) != 0 {
                    s.set(target, value.to_bits());
                    target = target.saturating_add(1);
                }
            }
        }
        // 2D array at level zero or with LOD bias.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 3,
            mask,
            dc: false,
            aoffi: false,
            blod: blod @ 1..=2,
            ndv: false,
            ..
        } if d != RZ && a < 253 && (blod == 1 || b != RZ) => {
            let layer = s.reg(a);
            let uv = [f(s.reg(a + 1)), f(s.reg(a + 2))];
            let texel = match blod {
                1 => env.texture_array_2d(handle, layer, uv, false),
                _ => env.texture_array_2d_bias(handle, layer, uv, f(s.reg(b))),
            }
            .ok_or(ExecError::Texture { at, handle })?;
            let mut target = d;
            for (c, value) in texel.iter().enumerate() {
                if mask & (1 << c) != 0 {
                    s.set(target, value.to_bits());
                    target = target.saturating_add(1);
                }
            }
        }
        // A cube at level zero.
        Instr::Tex {
            d,
            a,
            handle,
            tex_type: 6,
            mask,
            dc: false,
            aoffi: false,
            blod: 1,
            ndv: false,
            ..
        } if d != RZ && a != RZ => {
            let direction = [0, 1, 2].map(|i| f(s.reg(a.saturating_add(i))));
            let texel = env
                .texture_cube(handle, direction, 0.)
                .ok_or(ExecError::Texture { at, handle })?;
            let mut target = d;
            for (c, value) in texel.iter().enumerate() {
                if mask & (1 << c) != 0 {
                    s.set(target, value.to_bits());
                    target = target.saturating_add(1);
                }
            }
        }
        Instr::LoadGlobal {
            d,
            a,
            displacement,
            kind,
        } => {
            let fail = ExecError::Unsupported { at, instr };
            let size = match kind {
                0 | 1 => 1,
                2 | 3 => 2,
                4 => 4,
                5 => 8,
                6 | 7 => 16,
                _ => return Err(fail),
            };
            let words = (size / 4).max(1) as u8;
            if a >= 254 || a % 2 != 0 || d % words != 0 || d > 255 - words {
                return Err(fail);
            }
            let base = u64::from(s.reg(a)) | (u64::from(s.reg(a + 1)) << 32);
            let Some(addr) = base.checked_add_signed(i64::from(displacement)) else {
                return Err(fail);
            };
            if addr % size as u64 != 0 {
                return Err(fail);
            }
            let bytes = env.global_load(addr, size).ok_or(fail)?;
            for i in 0..words {
                let offset = usize::from(i) * 4;
                let raw = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
                s.set(
                    d + i,
                    match kind {
                        0 => raw & 255,
                        1 => raw as i8 as u32,
                        2 => raw & 65535,
                        3 => raw as i16 as u32,
                        _ => raw,
                    },
                );
            }
        }
        Instr::Int64ToDouble { d, src, .. } | Instr::DoubleToFloat { d, src } => {
            if src >= 254 || src % 2 != 0 {
                return Err(ExecError::Unsupported { at, instr });
            }
            // Snapshot both words before writing overlapping destinations.
            let bits = u64::from(s.reg(src)) | (u64::from(s.reg(src + 1)) << 32);
            if let Instr::Int64ToDouble { signed, .. } = instr {
                if d >= 254 || d % 2 != 0 {
                    return Err(ExecError::Unsupported { at, instr });
                }
                let value = if signed {
                    bits as i64 as f64
                } else {
                    bits as f64
                };
                s.set(d, value.to_bits() as u32);
                s.set(d + 1, (value.to_bits() >> 32) as u32);
            } else {
                let value = f64::from_bits(bits);
                if value.is_nan() {
                    return Err(ExecError::Unsupported { at, instr });
                }
                s.set(d, (value as f32).to_bits());
            }
        }
        Instr::Extend {
            d,
            b,
            width,
            shift,
            signed,
            ..
        }
        | Instr::I2f {
            d,
            b,
            width,
            shift,
            signed,
            ..
        } => {
            if !matches!(width, 8 | 16 | 32) || shift >= 32 || shift % width != 0 {
                return Err(ExecError::Unsupported { at, instr });
            }
            let v = operand(s, b, false)? << (32 - width - shift);
            let mut v = if signed {
                ((v as i32) >> (32 - width)) as u32
            } else {
                v >> (32 - width)
            };
            match instr {
                Instr::Extend { abs, neg, cc, .. } => {
                    let orig = v;
                    if abs && signed {
                        v = (v as i32).unsigned_abs();
                    }
                    if neg {
                        v = v.wrapping_neg();
                    }
                    s.set(d, v);
                    if cc {
                        let flags = CcFlags {
                            zf: v == 0,
                            sf: (v as i32) < 0,
                            cf: false,
                            of: (abs || neg) && signed && orig == i32::MIN as u32,
                        };
                        s.set_flags(None, flags);
                    }
                }
                Instr::I2f {
                    abs, neg, round, ..
                } => {
                    if abs && signed {
                        v = (v as i32).unsigned_abs();
                    }
                    if neg {
                        v = v.wrapping_neg();
                    }
                    let negative = signed && (v as i32) < 0;
                    let mag = if negative {
                        (v as i32).unsigned_abs()
                    } else {
                        v
                    };
                    let rn = mag as f32;
                    let mag_u = u64::from(mag);
                    let rn_u = rn as u64;
                    let rounded = match round {
                        0 => {
                            if negative {
                                -rn
                            } else {
                                rn
                            }
                        }
                        3 => {
                            let trunc = if rn_u > mag_u {
                                f32::from_bits(rn.to_bits() - 1)
                            } else {
                                rn
                            };
                            if negative {
                                -trunc
                            } else {
                                trunc
                            }
                        }
                        1 => {
                            let floored = if !negative && rn_u > mag_u {
                                f32::from_bits(rn.to_bits() - 1)
                            } else if negative && rn_u < mag_u {
                                f32::from_bits(rn.to_bits() + 1)
                            } else {
                                rn
                            };
                            if negative {
                                -floored
                            } else {
                                floored
                            }
                        }
                        2 => {
                            let ceiled = if !negative && rn_u < mag_u {
                                f32::from_bits(rn.to_bits() + 1)
                            } else if negative && rn_u > mag_u {
                                f32::from_bits(rn.to_bits() - 1)
                            } else {
                                rn
                            };
                            if negative {
                                -ceiled
                            } else {
                                ceiled
                            }
                        }
                        _ => return Err(ExecError::Unsupported { at, instr }),
                    };
                    s.set(d, rounded.to_bits());
                }
                _ => unreachable!(),
            }
        }
        Instr::F2f {
            d,
            b,
            round,
            ftz,
            neg,
            abs,
            sat,
        } => {
            let mut x = modify(f(operand(s, b, true)?), abs, neg);
            if ftz && x.is_subnormal() {
                x = 0.0f32.copysign(x);
            }
            let value = match round {
                None => x,
                Some(0) => x.round_ties_even(),
                Some(1) => x.floor(),
                Some(2) => x.ceil(),
                Some(3) => x.trunc(),
                _ => return Err(ExecError::Unsupported { at, instr }),
            };
            s.set(d, saturate(value, sat).to_bits())
        }
        Instr::NarrowU16 { d, b, sat } => {
            let x = operand(s, b, false)?;
            s.set(d, if sat { x.min(65535) } else { x & 65535 })
        }
        Instr::F2i {
            narrow,
            ftz,
            d,
            b,
            signed,
            round,
            neg,
            abs,
        } => {
            let x = modify(f(operand(s, b, true)?), abs, neg);
            let x = if ftz && x.is_subnormal() { 0.0 } else { x };
            let r = match round {
                0 => x.round_ties_even(),
                1 => x.floor(),
                2 => x.ceil(),
                _ => x.trunc(),
            };
            // Saturating, NaN -> 0 (Rust `as` semantics).
            let v = if narrow {
                r as u16 as u32
            } else if signed {
                r as i32 as u32
            } else {
                r as u32
            };
            s.set(d, v)
        }
        Instr::Iadd32i { d, a, imm, neg_a } => s.set(
            d,
            if neg_a {
                imm.wrapping_sub(s.reg(a))
            } else {
                s.reg(a).wrapping_add(imm)
            },
        ),
        Instr::Fadd32i {
            d,
            a,
            imm,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = modify(f(s.reg(a)), abs_a, neg_a);
            let y = modify(f(imm), abs_b, neg_b);
            s.set(d, (x + y).to_bits())
        }
        Instr::Shift {
            d,
            a,
            b,
            left,
            signed,
            wrap,
        } => {
            let x = s.reg(a);
            let n = operand(s, b, false)?;
            let n = if wrap { n & 31 } else { n };
            let v = match (left, signed, n >= 32) {
                (true, _, false) => x << n,
                (true, _, true) => 0,
                (false, false, false) => x >> n,
                (false, false, true) => 0,
                (false, true, false) => ((x as i32) >> n) as u32,
                (false, true, true) => ((x as i32) >> 31) as u32,
            };
            s.set(d, v)
        }
        Instr::Lop3 { d, a, b, c, lut } => {
            let mut v = 0;
            let inputs = [s.reg(c), operand(s, b, false)?, s.reg(a)];
            for i in 0..8 {
                if lut & (1 << i) == 0 {
                    continue;
                }
                let mut mask = u32::MAX;
                for (j, x) in inputs.iter().enumerate() {
                    mask &= if i & (1 << j) == 0 { !x } else { *x };
                }
                v |= mask;
            }
            s.set(d, v)
        }
        Instr::Lop {
            predicate,
            d,
            a,
            b,
            op,
            inv_a,
            inv_b,
        } => {
            let y = operand(s, b, false)?;
            let imm = if inv_b { !y } else { y };
            let x = if inv_a { !s.reg(a) } else { s.reg(a) };
            let v = match op {
                0 => x & imm,
                1 => x | imm,
                2 => x ^ imm,
                _ => imm,
            };
            if let Some((index, nonzero)) = predicate {
                s.set_pred(index, (v != 0) == nonzero);
            }
            s.set(d, v)
        }
        Instr::Lop32i {
            d,
            a,
            imm,
            op,
            inv_a,
        } => {
            let x = if inv_a { !s.reg(a) } else { s.reg(a) };
            let v = match op {
                0 => x & imm,
                1 => x | imm,
                2 => x ^ imm,
                _ => imm,
            };
            s.set(d, v)
        }
        Instr::Sel { d, a, b, pred } => {
            let v = if s.pred(pred) {
                s.reg(a)
            } else {
                operand(s, b, false)?
            };
            s.set(d, v)
        }
        Instr::Rro { d, b, neg, abs } => {
            let x = modify(f(operand(s, b, true)?), abs, neg);
            s.set(d, x.to_bits())
        }
        _ => return Err(ExecError::Unsupported { at, instr }),
    }
    Ok(())
}
