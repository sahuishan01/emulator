//! Runs up to [`LANES`] invocations of one decoded program together.
//!
//! Every lane follows its own path: lanes waiting at the same block run it as
//! one group, lowest block first, so lanes that part usually meet again. Common
//! arithmetic works on all lanes at once. Everything else goes, lane by lane,
//! through the scalar executor's instruction definitions. The scalar executor
//! stays the reference, and tests compare the two bit for bit.
use crate::cfg::{Cfg, Terminator, CC_ALWAYS};
use crate::exec::{
    branch_taken, compare, saturate, step, zero_product, CcFlags, Environment, ExecError, Registers,
};
use crate::maxwell::{
    lane, lanes_fit, Decoded, HalfArg, HalfBits, HalfOp, Instr, Listing, MufuOp, Pred, Source,
    XmadMode, PT, RZ,
};
use crate::packed;

pub const LANES: usize = 16;
/// One 32-bit value for each lane.
pub type Lanes = [u32; LANES];
/// One bit for each lane.
pub type Mask = u16;
const ALL: Mask = Mask::MAX;

/// Inputs of a batch. Constants are the same for every lane.
pub trait BatchEnvironment {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32>;
    /// Lanes that run only for their neighbours, if every four lanes are a
    /// quad: two by two pixels, left before right and upper before lower. A
    /// lane that discards its fragment then keeps running while its quad has
    /// other lanes. None if lanes have nothing to do with each other.
    fn helpers(&self) -> Option<Mask> {
        None
    }
    /// The environment of one lane, for everything without a batch form.
    fn lane(&self, lane: usize) -> &dyn Environment;
    /// Words of one bank at an offset for each lane in `mask`.
    fn constants(&self, bank: u8, offsets: &Lanes, mask: Mask) -> Option<Lanes> {
        let mut out = [0; LANES];
        for i in lanes(mask) {
            out[i] = self.constant(bank, offsets[i])?;
        }
        Some(out)
    }
    /// One input component of the vertices in `mask`.
    fn attribute(&self, attr: u16, mask: Mask) -> Option<Lanes> {
        let mut out = [0; LANES];
        for i in lanes(mask) {
            out[i] = self.lane(i).attribute(attr)?;
        }
        Some(out)
    }
    /// Interpolants of the lanes in `mask`; other lanes may hold anything.
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool, mask: Mask) -> Option<Lanes> {
        let mut out = [0; LANES];
        for i in lanes(mask) {
            out[i] = self.lane(i).interpolation(attr, flat, centroid)?;
        }
        Some(out)
    }
    /// RGBA samples of the lanes in `mask`, one array per component. `offset`
    /// holds packed texel offsets, see [`texel_offset`].
    fn texture_2d(
        &self,
        handle: u16,
        uv: [&Lanes; 2],
        detail: Detail,
        offset: Option<&Lanes>,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        gather(mask, |i| {
            let [x, y] = uv.map(|v| f32::from_bits(v[i]));
            let offset = offset.map_or([0; 2], |v| texel_offset(v[i]));
            match detail {
                Detail::Level(v) => {
                    let lod = f32::from_bits(v[i]);
                    self.lane(i).texture_2d(handle, x, y, lod, offset)
                }
                Detail::Bias(v) => {
                    let bias = f32::from_bits(v[i]);
                    self.lane(i).texture_2d_bias(handle, x, y, bias, offset)
                }
            }
        })
    }
    /// RGBA samples of a 3D texture, see [`Environment::texture_3d`].
    /// Unfiltered base-level texels at integer coordinates.
    fn texel_2d(&self, handle: u16, xy: [&Lanes; 2], mask: Mask) -> Option<[Lanes; 4]> {
        gather(mask, |i| {
            self.lane(i).texel_2d(handle, xy.map(|v| v[i] as i32))
        })
    }
    fn texture_3d(
        &self,
        handle: u16,
        uvw: [&Lanes; 3],
        bias: Option<&Lanes>,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        gather(mask, |i| {
            let uvw = uvw.map(|v| f32::from_bits(v[i]));
            let bias = bias.map(|v| f32::from_bits(v[i]));
            self.lane(i).texture_3d(handle, uvw, bias)
        })
    }
    /// RGBA samples of a 2D array texture.
    fn texture_array_2d(
        &self,
        handle: u16,
        layer: &Lanes,
        uv: [&Lanes; 2],
        detail: Detail,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        gather(mask, |i| {
            let uv = uv.map(|v| f32::from_bits(v[i]));
            match detail {
                Detail::Level(_) => self.lane(i).texture_array_2d(handle, layer[i], uv, false),
                Detail::Bias(v) => {
                    self.lane(i)
                        .texture_array_2d_bias(handle, layer[i], uv, f32::from_bits(v[i]))
                }
            }
        })
    }
    /// RGBA samples of a cube, see [`Environment::texture_cube`].
    fn texture_cube(
        &self,
        handle: u16,
        direction: [&Lanes; 3],
        lod: &Lanes,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        gather(mask, |i| {
            let direction = direction.map(|v| f32::from_bits(v[i]));
            self.lane(i)
                .texture_cube(handle, direction, f32::from_bits(lod[i]))
        })
    }
}

/// How a 2D sample chooses its level of detail.
#[derive(Clone, Copy)]
pub enum Detail<'a> {
    Level(&'a Lanes),
    /// Added to the implicit level.
    Bias(&'a Lanes),
}
/// Two signed four-bit texel offsets.
pub fn texel_offset(packed: u32) -> [i32; 2] {
    [0, 4].map(|at| (packed >> at << 28) as i32 >> 28)
}
/// Collect one RGBA value for each lane in `mask`.
pub fn gather(mask: Mask, mut sample: impl FnMut(usize) -> Option<[f32; 4]>) -> Option<[Lanes; 4]> {
    let mut out = [[0; LANES]; 4];
    for i in lanes(mask) {
        for (out, v) in out.iter_mut().zip(sample(i)?) {
            out[i] = v.to_bits();
        }
    }
    Some(out)
}

/// All lanes of the quads that are entirely in `mask`.
fn finished_quads(mask: Mask) -> Mask {
    (0..LANES / 4)
        .map(|quad| 0xf << (4 * quad))
        .filter(|quad| mask & quad == *quad)
        .fold(0, |all, quad| all | quad)
}
/// Indices of the lanes in `mask`, lowest first.
pub fn lanes(mut mask: Mask) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let lane = mask.trailing_zeros() as usize;
        mask &= mask.wrapping_sub(1);
        (lane < LANES).then_some(lane)
    })
}

#[derive(Clone)]
enum Next {
    Jump(usize),
    Branch {
        guard: Pred,
        cc: u8,
        taken: usize,
        not_taken: usize,
    },
    Exit,
    ExitIf {
        guard: Pred,
        not_taken: usize,
    },
    Indirect {
        guard: Pred,
        register: u8,
        at: usize,
        base: i64,
        /// Offset and block, by offset.
        targets: Vec<(usize, usize)>,
        /// None if every lane goes, whatever the guard.
        not_taken: Option<usize>,
    },
}
struct Block {
    start: usize,
    code: Vec<(usize, Decoded)>,
    next: Next,
}
/// A program prepared for batches.
pub struct Program {
    blocks: Vec<Block>,
    implicit: Vec<u16>,
    shuffles: bool,
}
impl Program {
    /// None for programs with indirect branches of which no target is known.
    /// Lanes that go to one that is not known fail.
    pub fn new(listing: &Listing, cfg: &Cfg) -> Option<Self> {
        let index: Vec<usize> = cfg.blocks.keys().copied().collect();
        let find = |start: usize| index.binary_search(&start).ok();
        let blocks = cfg
            .blocks
            .values()
            .map(|b| {
                let next = match b.terminator {
                    Terminator::Fallthrough(n) | Terminator::Jump(n) => Next::Jump(find(n)?),
                    Terminator::Branch {
                        guard,
                        cc,
                        taken,
                        not_taken,
                    } => Next::Branch {
                        guard,
                        cc,
                        taken: find(taken)?,
                        not_taken: find(not_taken)?,
                    },
                    Terminator::Exit => Next::Exit,
                    Terminator::ExitIf { guard, not_taken } => Next::ExitIf {
                        guard,
                        not_taken: find(not_taken)?,
                    },
                    Terminator::Indirect {
                        guard,
                        register,
                        at,
                        base,
                        not_taken,
                    } => {
                        let targets = (cfg.indirect.iter())
                            .filter(|(from, _)| *from == at)
                            .map(|&(_, to)| Some((to, find(to)?)))
                            .collect::<Option<Vec<_>>>()?;
                        if targets.is_empty() {
                            return None;
                        }
                        let not_taken = match not_taken {
                            Some(n) => Some(find(n)?),
                            None => None,
                        };
                        Next::Indirect {
                            guard,
                            register,
                            at,
                            base,
                            targets,
                            not_taken,
                        }
                    }
                };
                Some(Block {
                    start: b.start,
                    code: listing.instructions[b.instructions.clone()].to_vec(),
                    next,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let mut implicit: Vec<u16> = blocks
            .iter()
            .flat_map(|b| &b.code)
            .filter_map(|(_, decoded)| match decoded.instr {
                Instr::Texs {
                    kind: 1, handle, ..
                }
                | Instr::Tex {
                    tex_type: 2 | 3,
                    blod: 2,
                    handle,
                    ..
                } => Some(handle),
                _ => None,
            })
            .collect();
        implicit.sort_unstable();
        implicit.dedup();
        let shuffles = blocks
            .iter()
            .flat_map(|b| &b.code)
            .any(|(_, decoded)| matches!(decoded.instr, Instr::Shfl { .. }));
        (!blocks.is_empty()).then_some(Self {
            blocks,
            implicit,
            shuffles,
        })
    }
    /// Lanes read registers of their neighbours.
    pub fn shuffles(&self) -> bool {
        self.shuffles
    }
    /// Handles of 2D textures whose level depends on neighbouring pixels.
    pub fn implicit(&self) -> &[u16] {
        &self.implicit
    }
}

/// Registers of every lane. Reused between batches to avoid allocation.
pub struct Batch {
    registers: Vec<Lanes>, // 256 entries; RZ stays zero.
    predicates: [Mask; 8], // PT stays set.
    carry: [Option<bool>; LANES],
    cc: [Option<CcFlags>; LANES],
    exports: Vec<(u16, Lanes, Mask)>,
    waiting: Vec<Mask>,
}
impl Default for Batch {
    fn default() -> Self {
        Self {
            registers: vec![[0; LANES]; 256],
            predicates: [0; 8],
            carry: [None; LANES],
            cc: [None; LANES],
            exports: vec![],
            waiting: vec![],
        }
    }
}

struct Lane<'a>(&'a mut Batch, usize);
impl Registers for Lane<'_> {
    fn reg(&self, r: u8) -> u32 {
        self.0.registers[usize::from(r)][self.1]
    }
    fn set(&mut self, r: u8, v: u32) {
        if r != RZ {
            self.0.registers[usize::from(r)][self.1] = v;
        }
    }
    fn pred(&self, p: Pred) -> bool {
        self.0.pred(p) >> self.1 & 1 != 0
    }
    fn set_pred(&mut self, index: u8, v: bool) {
        self.0.set_pred(index, Mask::from(v) << self.1, 1 << self.1);
    }
    fn carry(&self) -> Option<bool> {
        self.0.carry[self.1]
    }
    fn cc(&self) -> Option<CcFlags> {
        self.0.cc[self.1]
    }
    fn set_flags(&mut self, carry: Option<bool>, cc: CcFlags) {
        self.0.carry[self.1] = carry;
        self.0.cc[self.1] = Some(cc);
    }
    fn export(&mut self, address: u16, v: u32) {
        let at = match self.0.exports.iter().position(|e| e.0 == address) {
            Some(at) => at,
            None => {
                self.0.exports.push((address, [0; LANES], 0));
                self.0.exports.len() - 1
            }
        };
        self.0.exports[at].1[self.1] = v;
        self.0.exports[at].2 |= 1 << self.1;
    }
}

#[inline(always)]
fn map1(a: &Lanes, f: impl Fn(u32) -> u32) -> Lanes {
    let mut out = [0; LANES];
    for i in 0..LANES {
        out[i] = f(a[i]);
    }
    out
}
#[inline(always)]
fn map2(a: &Lanes, b: &Lanes, f: impl Fn(u32, u32) -> u32) -> Lanes {
    let mut out = [0; LANES];
    for i in 0..LANES {
        out[i] = f(a[i], b[i]);
    }
    out
}
#[inline(always)]
fn float1(a: &Lanes, f: impl Fn(f32) -> f32) -> Lanes {
    map1(a, |x| f(f32::from_bits(x)).to_bits())
}
#[inline(always)]
fn float2(a: &Lanes, b: &Lanes, f: impl Fn(f32, f32) -> f32) -> Lanes {
    map2(a, b, |x, y| {
        f(f32::from_bits(x), f32::from_bits(y)).to_bits()
    })
}
#[inline(always)]
fn test2(a: &Lanes, b: &Lanes, f: impl Fn(u32, u32) -> bool) -> Mask {
    let mut out = 0;
    for i in 0..LANES {
        out |= Mask::from(f(a[i], b[i])) << i;
    }
    out
}
/// Per-lane choice between two values.
#[inline(always)]
fn select(mask: Mask, yes: &Lanes, no: &Lanes) -> Lanes {
    let mut out = [0; LANES];
    for i in 0..LANES {
        let keep = 0u32.wrapping_sub(u32::from(mask) >> i & 1);
        out[i] = yes[i] & keep | no[i] & !keep;
    }
    out
}
/// Sign operations on the bits, as scalar `abs` and negation do.
#[inline(always)]
fn modified(a: Lanes, abs: bool, neg: bool) -> Lanes {
    if !abs && !neg {
        return a;
    }
    let and = if abs { i32::MAX as u32 } else { u32::MAX };
    let xor = u32::from(neg) << 31;
    map1(&a, |x| x & and ^ xor)
}
/// One of the two values a packed operand selects, for every lane.
#[inline(always)]
fn half_value(bits: &Lanes, mode: u8, second: bool, flush: bool) -> Lanes {
    match (mode, second) {
        (1, _) => *bits,
        (0, false) | (2, _) => map1(bits, |v| packed::expand(v as u16, flush).to_bits()),
        _ => map1(bits, |v| packed::expand((v >> 16) as u16, flush).to_bits()),
    }
}
#[inline(always)]
fn narrow(v: &Lanes, flush: bool) -> Lanes {
    map1(v, |x| packed::narrow(f32::from_bits(x), flush))
}
/// Place packed results as the output mode of the instruction asks. `value`
/// computes either result; its first flag selects the second one, its second
/// flag asks for binary32 precision.
#[inline(always)]
fn merge_halves(out: u8, old: &Lanes, flush: bool, value: impl Fn(bool, bool) -> Lanes) -> Lanes {
    match out {
        0 => {
            let (lo, hi) = (value(false, false), value(true, false));
            map2(&narrow(&lo, flush), &narrow(&hi, flush), |a, b| a | b << 16)
        }
        1 => value(false, true),
        2 => map2(old, &narrow(&value(false, false), flush), |d, v| {
            d & 0xffff_0000 | v
        }),
        _ => map2(old, &narrow(&value(true, false), flush), |d, v| {
            d & 0xffff | v << 16
        }),
    }
}
fn bool_op(op: u8, a: Mask, b: Mask) -> Option<Mask> {
    match op {
        0 => Some(a & b),
        1 => Some(a | b),
        2 => Some(a ^ b),
        _ => None,
    }
}
fn compare_floats(cmp: u8, x: &Lanes, y: &Lanes) -> Option<Mask> {
    macro_rules! ordered {
        ($op:tt) => {
            test2(x, y, |a, b| f32::from_bits(a) $op f32::from_bits(b))
        };
    }
    let unordered = || {
        test2(x, y, |a, b| {
            f32::from_bits(a).is_nan() | f32::from_bits(b).is_nan()
        })
    };
    Some(match cmp {
        1 => ordered!(<),
        2 => ordered!(==),
        3 => ordered!(<=),
        4 => ordered!(>),
        5 => ordered!(!=) & !unordered(),
        6 => ordered!(>=),
        0 | 7..=15 => test2(x, y, |a, b| {
            compare(cmp, f32::from_bits(a), f32::from_bits(b)) == Some(true)
        }),
        _ => return None,
    })
}
fn compare_integers(cmp: u8, signed: bool, x: &Lanes, y: &Lanes) -> Option<Mask> {
    let sign = u32::from(signed) << 31;
    Some(match cmp {
        0 => 0,
        1 => test2(x, y, |a, b| a ^ sign < b ^ sign),
        2 => test2(x, y, |a, b| a == b),
        3 => test2(x, y, |a, b| a ^ sign <= b ^ sign),
        4 => test2(x, y, |a, b| a ^ sign > b ^ sign),
        5 => test2(x, y, |a, b| a != b),
        6 => test2(x, y, |a, b| a ^ sign >= b ^ sign),
        7 => ALL,
        _ => return None,
    })
}

impl Batch {
    /// Value of a register for every lane.
    pub fn register(&self, r: u8) -> &Lanes {
        &self.registers[usize::from(r)]
    }
    /// A vertex output that every lane in `mask` stored.
    pub fn output(&self, address: u16, mask: Mask) -> Option<&Lanes> {
        let (_, values, stored) = self.exports.iter().find(|e| e.0 == address)?;
        (stored & mask == mask).then_some(values)
    }
    /// All vertex outputs one lane stored.
    pub fn outputs(&self, lane: usize) -> impl Iterator<Item = (u16, u32)> + '_ {
        let stored = move |e: &&(u16, Lanes, Mask)| e.2 >> lane & 1 != 0;
        self.exports
            .iter()
            .filter(stored)
            .map(move |e| (e.0, e.1[lane]))
    }
    /// Makes [`Self::outputs`] go by address.
    pub fn sort_outputs(&mut self) {
        self.exports.sort_unstable_by_key(|e| e.0);
    }
    fn export(&mut self, address: u16, v: &Lanes, mask: Mask) {
        match self.exports.iter_mut().find(|e| e.0 == address) {
            Some((_, old, stored)) => {
                *old = select(mask, v, old);
                *stored |= mask;
            }
            None => self.exports.push((address, *v, mask)),
        }
    }
    fn reset(&mut self, blocks: usize) {
        self.registers.fill([0; LANES]);
        self.predicates = [0; 8];
        self.predicates[usize::from(PT)] = ALL;
        self.carry = [None; LANES];
        self.cc = [None; LANES];
        self.exports.clear();
        self.waiting.clear();
        self.waiting.resize(blocks, 0);
    }
    fn pred(&self, p: Pred) -> Mask {
        self.predicates[usize::from(p.index)] ^ if p.negate { ALL } else { 0 }
    }
    fn set_pred(&mut self, index: u8, v: Mask, mask: Mask) {
        if index != PT {
            let p = &mut self.predicates[usize::from(index)];
            *p = *p & !mask | v & mask;
        }
    }
    fn set_pair(
        &mut self,
        [p, q]: [u8; 2],
        op: u8,
        r: Mask,
        c: Pred,
        mask: Mask,
        at: usize,
    ) -> Result<(), ExecError> {
        let c = self.pred(c);
        let pv = bool_op(op, r, c).ok_or(ExecError::BadBoolOp { at, op })?;
        let qv = bool_op(op, !r, c).expect("checked");
        self.set_pred(p, pv, mask);
        self.set_pred(q, qv, mask);
        Ok(())
    }
    #[inline(always)]
    fn set(&mut self, d: u8, v: &Lanes, mask: Mask) {
        if d == RZ {
            return;
        }
        let out = &mut self.registers[usize::from(d)];
        *out = if mask == ALL {
            *v
        } else {
            select(mask, v, out)
        };
    }
    #[inline(always)]
    fn set_float(&mut self, d: u8, v: Lanes, sat: bool, mask: Mask) {
        let v = if sat {
            float1(&v, |x| saturate(x, true))
        } else {
            v
        };
        self.set(d, &v, mask);
    }
    /// Enabled components go to consecutive registers from `d`.
    fn set_components(&mut self, d: u8, enabled: u8, texel: &[Lanes; 4], mask: Mask) {
        let enabled = (0..4).filter(|c| enabled & (1 << c) != 0);
        for (i, c) in enabled.enumerate() {
            self.set(d.saturating_add(i as u8), &texel[c], mask);
        }
    }
    #[inline(always)]
    fn operand(
        &self,
        at: usize,
        src: Source,
        float: bool,
        env: &dyn BatchEnvironment,
    ) -> Result<Lanes, ExecError> {
        Ok(match src {
            Source::Reg(r) => self.registers[usize::from(r)],
            Source::Cbuf { bank, offset } => {
                [env.constant(bank, offset)
                    .ok_or(ExecError::Constant { at, bank, offset })?; LANES]
            }
            Source::Imm20(i) if float => [Source::imm_f32_bits(i); LANES],
            Source::Imm20(i) => [Source::imm_i32(i) as u32; LANES],
        })
    }

    /// Execute the lanes in `start` from cleared registers. Returns the lanes
    /// that discarded their fragment. Any other failure of any lane fails the
    /// batch; its registers are then meaningless. `max_steps` limits each lane,
    /// and every visited instruction of every lane is charged to `remaining`.
    pub fn run(
        &mut self,
        program: &Program,
        env: &dyn BatchEnvironment,
        start: Mask,
        max_steps: usize,
        remaining: &mut usize,
    ) -> Result<Mask, ExecError> {
        self.reset(program.blocks.len());
        let mut discarded = 0;
        let helpers = env.helpers();
        let mut steps = [0usize; LANES];
        let (mut at, mut active) = (0, start);
        while active != 0 {
            let block = &program.blocks[at];
            for i in lanes(active) {
                steps[i] += block.code.len();
                if steps[i] > max_steps {
                    return Err(ExecError::StepBudget);
                }
            }
            for &(offset, decoded) in &block.code {
                *remaining = remaining
                    .checked_sub(active.count_ones() as usize)
                    .ok_or(ExecError::StepBudget)?;
                let mask = active & self.pred(decoded.guard);
                if mask == 0 {
                    continue;
                }
                if matches!(decoded.instr, Instr::Kill) {
                    discarded |= mask;
                    active &= match helpers {
                        Some(helpers) => !finished_quads(discarded | helpers),
                        None => !mask,
                    };
                    if active == 0 {
                        break;
                    }
                    continue;
                }
                self.step(offset, decoded.instr, env, mask)?;
            }
            // Where each remaining lane goes. Lanes that exit are done.
            let (first, second) = match block.next {
                Next::Indirect {
                    guard,
                    register,
                    at,
                    base,
                    ref targets,
                    not_taken,
                } => {
                    let g = not_taken.map_or(!0, |_| self.pred(guard));
                    for i in lanes(active & g) {
                        let fail = ExecError::IndirectTarget { at };
                        let value = self.registers[usize::from(register)][i];
                        let address = base + i64::from(value as i32);
                        let to = crate::cfg::landing(address)
                            .filter(|_| address % 8 == 0)
                            .and_then(|to| targets.binary_search_by_key(&to, |t| t.0).ok())
                            .ok_or(fail)?;
                        self.waiting[targets[to].1] |= 1 << i;
                    }
                    ((not_taken.unwrap_or(0), active & !g), None)
                }
                Next::Jump(n) => ((n, active), None),
                Next::Branch {
                    guard,
                    cc,
                    taken,
                    not_taken,
                } => {
                    let mut g = self.pred(guard);
                    if cc != CC_ALWAYS {
                        for i in lanes(active & g) {
                            let taken = branch_taken(block.start, cc, self.cc[i])?;
                            g &= !(Mask::from(!taken) << i);
                        }
                    }
                    ((taken, active & g), Some((not_taken, active & !g)))
                }
                Next::Exit => ((0, 0), None),
                Next::ExitIf { guard, not_taken } => {
                    ((not_taken, active & !self.pred(guard)), None)
                }
            };
            self.waiting[first.0] |= first.1;
            if let Some((to, mask)) = second {
                self.waiting[to] |= mask;
            }
            let Some(next) = self.waiting.iter().position(|&m| m != 0) else {
                break;
            };
            at = next;
            active = std::mem::take(&mut self.waiting[next]);
        }
        Ok(discarded)
    }

    /// One instruction for the lanes in `mask`, which is not empty.
    fn step(
        &mut self,
        at: usize,
        instr: Instr,
        env: &dyn BatchEnvironment,
        mask: Mask,
    ) -> Result<(), ExecError> {
        let reg = |s: &Self, r: u8| s.registers[usize::from(r)];
        match instr {
            Instr::Nop
            | Instr::Depbar
            | Instr::Exit { .. }
            | Instr::Bra { .. }
            | Instr::Ssy { .. }
            | Instr::Sync { .. }
            | Instr::Pbk { .. }
            | Instr::Brk { .. } => {}
            Instr::Mov { d, b, .. } => {
                let v = self.operand(at, b, false, env)?;
                self.set(d, &v, mask);
            }
            Instr::Mov32i { d, imm, .. } => self.set(d, &[imm; LANES], mask),
            Instr::Sel { d, a, b, pred } => {
                let choose = self.pred(pred);
                // The operand is only read by lanes that select it.
                let y = if mask & !choose == 0 {
                    [0; LANES]
                } else {
                    self.operand(at, b, false, env)?
                };
                let v = select(choose, &reg(self, a), &y);
                self.set(d, &v, mask);
            }
            Instr::Fadd {
                cc: false,
                d,
                a,
                b,
                neg_a,
                abs_a,
                neg_b,
                abs_b,
                sat,
            } => {
                let x = modified(reg(self, a), abs_a, neg_a);
                let y = modified(self.operand(at, b, true, env)?, abs_b, neg_b);
                self.set_float(d, float2(&x, &y, |x, y| x + y), sat, mask);
            }
            Instr::Fadd32i {
                d,
                a,
                imm,
                neg_a,
                abs_a,
                neg_b,
                abs_b,
            } => {
                let x = modified(reg(self, a), abs_a, neg_a);
                let y = modified([imm; LANES], abs_b, neg_b);
                self.set_float(d, float2(&x, &y, |x, y| x + y), false, mask);
            }
            Instr::Fmul {
                cc: false,
                d,
                a,
                b,
                neg_b,
                sat,
                scale,
                fmz,
            } => {
                let k = match scale {
                    0 => 1.0f32,
                    1 => 0.5,
                    2 => 0.25,
                    3 => 0.125,
                    4 => 8.0,
                    5 => 4.0,
                    6 => 2.0,
                    _ => return Err(ExecError::BadScale { at, scale }),
                };
                let x = reg(self, a);
                let y = modified(self.operand(at, b, true, env)?, false, neg_b);
                let v = match (fmz, scale) {
                    (true, _) => float2(&x, &y, |x, y| {
                        let product = x * y * k;
                        if zero_product(true, x, y) {
                            0.0
                        } else {
                            product
                        }
                    }),
                    (false, 0) => float2(&x, &y, |x, y| x * y),
                    _ => float2(&x, &y, |x, y| x * y * k),
                };
                self.set_float(d, v, sat, mask);
            }
            Instr::Fmul32i {
                d,
                a,
                imm,
                sat,
                fmz,
            } => {
                let (x, y) = (reg(self, a), [imm; LANES]);
                let v = float2(&x, &y, |x, y| {
                    let product = x * y;
                    if zero_product(fmz, x, y) {
                        0.0
                    } else {
                        product
                    }
                });
                self.set_float(d, v, sat, mask);
            }
            Instr::Ffma {
                cc: false,
                d,
                a,
                b,
                c,
                neg_b,
                neg_c,
                sat,
                fmz,
            } => {
                let x = reg(self, a);
                let y = modified(self.operand(at, b, true, env)?, false, neg_b);
                let z = modified(self.operand(at, c, true, env)?, false, neg_c);
                let mut v = [0; LANES];
                for i in 0..LANES {
                    let [x, y, z] = [x[i], y[i], z[i]].map(f32::from_bits);
                    v[i] = x.mul_add(y, z).to_bits();
                }
                if fmz {
                    for i in 0..LANES {
                        let [x, y, z] = [x[i], y[i], z[i]].map(f32::from_bits);
                        let zero = (0.0 + z).to_bits();
                        v[i] = if zero_product(true, x, y) { zero } else { v[i] };
                    }
                }
                self.set_float(d, v, sat, mask);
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
                let x = modified(reg(self, a), abs_a, neg_a);
                let y = modified(self.operand(at, b, true, env)?, abs_b, neg_b);
                let least = self.pred(pred);
                let v = if mask & !least == 0 {
                    float2(&x, &y, f32::min)
                } else if mask & least == 0 {
                    float2(&x, &y, f32::max)
                } else {
                    let (lo, hi) = (float2(&x, &y, f32::min), float2(&x, &y, f32::max));
                    select(least, &lo, &hi)
                };
                self.set(d, &v, mask);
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
                let x = modified(reg(self, a), abs_a, neg_a);
                let y = modified(self.operand(at, b, true, env)?, abs_b, neg_b);
                let r = compare_floats(cmp, &x, &y).ok_or(ExecError::BadCompare { at, cmp })?;
                self.set_pair([p, q], bop, r, c, mask, at)?;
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
                let y = self.operand(at, b, false, env)?;
                let r = compare_integers(cmp, signed, &reg(self, a), &y)
                    .ok_or(ExecError::BadCompare { at, cmp })?;
                self.set_pair([p, q], bop, r, c, mask, at)?;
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
                let r = bool_op(bop1, self.pred(a), self.pred(b))
                    .ok_or(ExecError::BadBoolOp { at, op: bop1 })?;
                self.set_pair([p, q], bop2, r, c, mask, at)?;
            }
            Instr::Fset {
                cc: false,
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
                let x = modified(reg(self, a), abs_a, neg_a);
                let y = modified(self.operand(at, b, true, env)?, abs_b, neg_b);
                let r = compare_floats(cmp, &x, &y).ok_or(ExecError::BadCompare { at, cmp })?;
                let v =
                    bool_op(bop, r, self.pred(c)).ok_or(ExecError::BadBoolOp { at, op: bop })?;
                let yes = if float_result {
                    1f32.to_bits()
                } else {
                    u32::MAX
                };
                self.set(d, &select(v, &[yes; LANES], &[0; LANES]), mask);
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
                let y = self.operand(at, b, false, env)?;
                let r = compare_integers(cmp, signed, &reg(self, a), &y)
                    .ok_or(ExecError::BadCompare { at, cmp })?;
                let v =
                    bool_op(bop, r, self.pred(c)).ok_or(ExecError::BadBoolOp { at, op: bop })?;
                let yes = if float_result {
                    1f32.to_bits()
                } else {
                    u32::MAX
                };
                self.set(d, &select(v, &[yes; LANES], &[0; LANES]), mask);
            }
            Instr::Fcmp { d, a, b, c, cmp } => {
                let z = self.operand(at, c, true, env)?;
                let r = compare_floats(cmp, &z, &[0; LANES])
                    .ok_or(ExecError::BadCompare { at, cmp })?;
                let y = if mask & !r == 0 {
                    [0; LANES]
                } else {
                    self.operand(at, b, true, env)?
                };
                let v = select(r, &reg(self, a), &y);
                self.set(d, &v, mask);
            }
            Instr::Icmp {
                d,
                a,
                b,
                c,
                signed,
                cmp,
            } => {
                let z = self.operand(at, c, false, env)?;
                let r = compare_integers(cmp, signed, &z, &[0; LANES])
                    .ok_or(ExecError::BadCompare { at, cmp })?;
                let y = if mask & !r == 0 {
                    [0; LANES]
                } else {
                    self.operand(at, b, false, env)?
                };
                let v = select(r, &reg(self, a), &y);
                self.set(d, &v, mask);
            }
            Instr::Imnmx {
                d,
                a,
                b,
                signed,
                pred,
            } => {
                let sign = u32::from(signed) << 31;
                let x = reg(self, a);
                let y = self.operand(at, b, false, env)?;
                let less = test2(&x, &y, |x, y| x ^ sign < y ^ sign);
                let v = select(!(less ^ self.pred(pred)), &x, &y);
                self.set(d, &v, mask);
            }
            Instr::Mufu {
                d,
                a,
                op,
                neg,
                abs,
                sat,
            } => {
                let x = modified(reg(self, a), abs, neg);
                let call = |f: fn(f32) -> f32| {
                    let mut out = [0; LANES];
                    for i in lanes(mask) {
                        out[i] = f(f32::from_bits(x[i])).to_bits();
                    }
                    out
                };
                let v = match op {
                    MufuOp::Cos => call(f32::cos),
                    MufuOp::Sin => call(f32::sin),
                    MufuOp::Ex2 => call(f32::exp2),
                    MufuOp::Lg2 => call(f32::log2),
                    MufuOp::Rcp => float1(&x, |x| 1.0 / x),
                    MufuOp::Rsq => float1(&x, |x| 1.0 / x.sqrt()),
                    MufuOp::Sqrt => float1(&x, f32::sqrt),
                    MufuOp::Rcp64h | MufuOp::Rsq64h => {
                        return Err(ExecError::Unsupported { at, instr })
                    }
                };
                self.set_float(d, v, sat, mask);
            }
            Instr::Rro { d, b, neg, abs } => {
                let v = modified(self.operand(at, b, true, env)?, abs, neg);
                self.set(d, &v, mask);
            }
            Instr::F2f {
                d,
                b,
                round,
                ftz,
                neg,
                abs,
                sat,
            } if matches!(round, None | Some(0..=3)) => {
                let mut x = modified(self.operand(at, b, true, env)?, abs, neg);
                if ftz {
                    x = map1(&x, |x| {
                        // A zero exponent keeps only the sign.
                        if x & 0x7f80_0000 == 0 {
                            x & 1 << 31
                        } else {
                            x
                        }
                    });
                }
                let v = match round {
                    Some(0) => float1(&x, f32::round_ties_even),
                    Some(1) => float1(&x, f32::floor),
                    Some(2) => float1(&x, f32::ceil),
                    Some(3) => float1(&x, f32::trunc),
                    _ => x,
                };
                self.set_float(d, v, sat, mask);
            }
            Instr::Iadd32i { d, a, imm, neg_a } => {
                let flip = if neg_a { u32::MAX } else { 0 };
                let add = imm.wrapping_add(u32::from(neg_a));
                let v = map1(&reg(self, a), |x| (x ^ flip).wrapping_add(add));
                self.set(d, &v, mask);
            }
            Instr::Iadd {
                d,
                a,
                b,
                neg_a,
                neg_b,
                sat: false,
                x: false,
                cc: false,
            } => {
                let sign = |v: u32, neg: bool| if neg { v.wrapping_neg() } else { v };
                let y = self.operand(at, b, false, env)?;
                let v = map2(&reg(self, a), &y, |x, y| {
                    sign(x, neg_a).wrapping_add(sign(y, neg_b))
                });
                self.set(d, &v, mask);
            }
            Instr::Iadd3 { d, a, b, c, form } => {
                let (x, y, z) = (reg(self, a), self.operand(at, b, false, env)?, reg(self, c));
                let v = std::array::from_fn(|i| form.add([x[i], y[i], z[i]]));
                self.set(d, &v, mask);
            }
            Instr::Iscadd {
                cc: false,
                d,
                a,
                b,
                shift,
                neg_a,
                neg_b,
            } if shift < 32 => {
                let sign = |v: u32, neg: bool| if neg { v.wrapping_neg() } else { v };
                let y = self.operand(at, b, false, env)?;
                let v = map2(&reg(self, a), &y, |x, y| {
                    sign(x << shift, neg_a).wrapping_add(sign(y, neg_b))
                });
                self.set(d, &v, mask);
            }
            Instr::Shift {
                d,
                a,
                b,
                left,
                signed,
                wrap,
            } => {
                let x = reg(self, a);
                let mut n = self.operand(at, b, false, env)?;
                if wrap {
                    n = map1(&n, |n| n & 31);
                }
                let v = match (left, signed) {
                    (true, _) => map2(&x, &n, |x, n| if n < 32 { x << (n & 31) } else { 0 }),
                    (false, false) => map2(&x, &n, |x, n| if n < 32 { x >> (n & 31) } else { 0 }),
                    (false, true) => map2(&x, &n, |x, n| ((x as i32) >> n.min(31)) as u32),
                };
                self.set(d, &v, mask);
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
                let invert = |inv: bool| if inv { u32::MAX } else { 0 };
                let (ia, ib) = (invert(inv_a), invert(inv_b));
                let y = self.operand(at, b, false, env)?;
                let x = reg(self, a);
                let v = match op {
                    0 => map2(&x, &y, |x, y| (x ^ ia) & (y ^ ib)),
                    1 => map2(&x, &y, |x, y| (x ^ ia) | (y ^ ib)),
                    2 => map2(&x, &y, |x, y| x ^ ia ^ y ^ ib),
                    _ => map1(&y, |y| y ^ ib),
                };
                if let Some((index, nonzero)) = predicate {
                    let r = test2(&v, &v, |v, _| (v != 0) == nonzero);
                    self.set_pred(index, r, mask);
                }
                self.set(d, &v, mask);
            }
            Instr::Lop32i {
                d,
                a,
                imm,
                op,
                inv_a,
            } => {
                let ia = if inv_a { u32::MAX } else { 0 };
                let x = reg(self, a);
                let v = match op {
                    0 => map1(&x, |x| (x ^ ia) & imm),
                    1 => map1(&x, |x| (x ^ ia) | imm),
                    2 => map1(&x, |x| x ^ ia ^ imm),
                    _ => [imm; LANES],
                };
                self.set(d, &v, mask);
            }
            Instr::Bfi { d, a, b, c } => {
                let field = self.operand(at, b, false, env)?;
                let base = self.operand(at, c, false, env)?;
                let insert = map2(&reg(self, a), &field, |a, field| {
                    a.wrapping_shl(field) & crate::exec::insert_mask(field)
                });
                let keep = map2(&base, &field, |c, field| {
                    c & !crate::exec::insert_mask(field)
                });
                self.set(d, &map2(&keep, &insert, |x, y| x | y), mask);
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
                mode: mode @ (XmadMode::Full | XmadMode::Lo | XmadMode::Hi | XmadMode::Bcc),
            } => {
                let bv = match b {
                    Source::Imm20(i) => [i & 0xffff; LANES],
                    _ => self.operand(at, b, false, env)?,
                };
                let half = |v: u32, high: bool, signed: bool| {
                    let up = if high { v } else { v << 16 };
                    if signed {
                        ((up as i32) >> 16) as u32
                    } else {
                        up >> 16
                    }
                };
                let shift = if psl { 16 } else { 0 };
                let product = map2(&reg(self, a), &bv, |x, y| {
                    half(x, high_a, sign_a).wrapping_mul(half(y, high_b, sign_b)) << shift
                });
                let cv = self.operand(at, c, false, env)?;
                let addend = match mode {
                    XmadMode::Lo => map1(&cv, |c| c & 0xffff),
                    XmadMode::Hi => map1(&cv, |c| c >> 16),
                    XmadMode::Bcc => map2(&cv, &bv, |c, b| c.wrapping_add(b << 16)),
                    _ => cv,
                };
                let mut v = map2(&product, &addend, u32::wrapping_add);
                if mrg {
                    v = map2(&v, &bv, |v, b| v & 0xffff | b << 16);
                }
                self.set(d, &v, mask);
            }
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
                let bits = match b {
                    Source::Imm20(i) => [((i & 1023) << 6) | ((i >> 10) << 22); LANES],
                    _ => self.operand(at, b, false, env)?,
                };
                let a = reg(self, a);
                let x = |second| modified(half_value(&a, mode_a, second, flush), abs_a, neg_a);
                let y = |second| modified(half_value(&bits, mode_b, second, flush), abs_b, neg_b);
                match op {
                    HalfOp::Add { out, sat } => {
                        let v = merge_halves(out, &reg(self, d), flush, |second, _| {
                            float2(&x(second), &y(second), |x, y| saturate(x + y, sat))
                        });
                        self.set(d, &v, mask);
                    }
                    HalfOp::Compare { cmp, bop, c, both } => {
                        let test = |second| {
                            compare_floats(cmp, &x(second), &y(second))
                                .ok_or(ExecError::BadCompare { at, cmp })
                        };
                        let (lo, hi) = (test(false)?, test(true)?);
                        let (p, q) = if both {
                            (lo & hi, !(lo & hi))
                        } else {
                            (lo, hi)
                        };
                        let c = self.pred(c);
                        let combine =
                            |v| bool_op(bop, v, c).ok_or(ExecError::BadBoolOp { at, op: bop });
                        let (p, q) = (combine(p)?, combine(q)?);
                        self.set_pred((d >> 3) & 7, p, mask);
                        self.set_pred(d & 7, q, mask);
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
                let load = |arg: HalfArg| -> Result<_, ExecError> {
                    let bits = match arg.bits {
                        HalfBits::Source(b) => self.operand(at, b, false, env)?,
                        HalfBits::Word(w) => [w; LANES],
                    };
                    Ok((bits, arg))
                };
                let value = |(bits, arg): &(Lanes, HalfArg), second| {
                    modified(half_value(bits, arg.mode, second, flush), arg.abs, arg.neg)
                };
                let (a, b, c) = (load(a)?, b.map(load).transpose()?, c.map(load).transpose()?);
                // Two binary16 factors have an exact binary32 product.
                let exact = a.1.mode != 1 && b.as_ref().is_some_and(|b| b.1.mode != 1);
                let v = merge_halves(out, &reg(self, d), flush, |second, wide| {
                    let x = value(&a, second);
                    let z = c.as_ref().map(|c| value(c, second));
                    let v = if let Some(b) = &b {
                        let y = value(b, second);
                        let sum = match &z {
                            None if wide || exact => float2(&x, &y, |x, y| x * y),
                            None => float2(&x, &y, |x, y| packed::mul_add_odd(x, y, -0.)),
                            Some(z) if exact && !wide => {
                                let product = float2(&x, &y, |x, y| x * y);
                                float2(&product, z, packed::add_odd)
                            }
                            Some(z) => {
                                let mut out = [0; LANES];
                                for i in 0..LANES {
                                    let [x, y, z] = [x[i], y[i], z[i]].map(f32::from_bits);
                                    let v = if wide {
                                        x.mul_add(y, z)
                                    } else {
                                        packed::mul_add_odd(x, y, z)
                                    };
                                    out[i] = v.to_bits();
                                }
                                out
                            }
                        };
                        if fmz {
                            let zero = test2(&x, &y, |x, y| {
                                zero_product(true, f32::from_bits(x), f32::from_bits(y))
                            });
                            let other = z.map_or([0; LANES], |z| float1(&z, |z| 0. + z));
                            select(zero, &other, &sum)
                        } else {
                            sum
                        }
                    } else {
                        float2(&x, &z.unwrap_or([1 << 31; LANES]), |x, z| x + z)
                    };
                    float1(&v, |v| saturate(v, sat))
                });
                self.set(d, &v, mask);
            }
            Instr::Bfe {
                d,
                a,
                b,
                signed,
                reverse,
            } => {
                let control = self.operand(at, b, false, env)?;
                let v = map2(&reg(self, a), &control, |x, control| {
                    crate::exec::extract_field(x, control, signed, reverse)
                });
                self.set(d, &v, mask);
            }
            Instr::Tlds2d {
                explicit: false,
                aoffi: false,
                d0,
                d1,
                a,
                b,
                handle,
                mask: select,
            } if d0 != RZ => {
                let components = crate::exec::texs_components(select, d1 != RZ)
                    .ok_or(ExecError::Unsupported { at, instr })?;
                let texel = env
                    .texel_2d(handle, [self.register(a), self.register(b)], mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
                for (d, &c) in targets.into_iter().zip(components) {
                    self.set(d, &texel[c], mask);
                }
            }
            // A constant whose address is the same word in every lane.
            Instr::LoadConstant {
                d,
                a,
                bank,
                offset,
                size: size @ 0..=4,
            } if d != RZ && {
                let x = reg(self, a);
                let first = x[mask.trailing_zeros() as usize];
                lanes(mask).all(|i| x[i] == first)
            } =>
            {
                let base = reg(self, a)[mask.trailing_zeros() as usize];
                let offset = base.wrapping_add_signed(i32::from(offset));
                let bad = ExecError::Constant { at, bank, offset };
                let bytes = 1u32 << (size / 2);
                if offset % bytes != 0 || offset > 65536 - bytes {
                    return Err(bad);
                }
                let bits = env.constant(bank, offset & !3).ok_or(bad)? >> ((offset & 3) * 8);
                let v = match size {
                    0 => bits & 255,
                    1 => bits as i8 as i32 as u32,
                    2 => bits & 65535,
                    3 => bits as i16 as i32 as u32,
                    _ => bits,
                };
                self.set(d, &[v; LANES], mask);
            }
            // Each lane has its own address, as in a palette of bones.
            Instr::LoadConstant {
                d,
                a,
                bank,
                offset,
                size: size @ (4 | 5),
            } if d != RZ && (size == 4 || d < 254) => {
                let displacement = i32::from(offset);
                let offsets = map1(&reg(self, a), |x| x.wrapping_add_signed(displacement));
                let bytes = if size == 5 { 8 } else { 4 };
                let fits = |x: u32| x % bytes == 0 && x <= 65536 - bytes;
                let fail = |i: usize| ExecError::Constant {
                    at,
                    bank,
                    offset: offsets[i],
                };
                if let Some(i) = lanes(mask).find(|&i| !fits(offsets[i])) {
                    return Err(fail(i));
                }
                let first = mask.trailing_zeros() as usize;
                let v = env
                    .constants(bank, &offsets, mask)
                    .ok_or_else(|| fail(first))?;
                if size == 5 {
                    let offsets = map1(&offsets, |x| x.wrapping_add(4));
                    let high = env
                        .constants(bank, &offsets, mask)
                        .ok_or_else(|| fail(first))?;
                    self.set(d + 1, &high, mask);
                }
                self.set(d, &v, mask);
            }
            Instr::VertexAttribute {
                store,
                first,
                attr,
                count: count @ 1..=4,
            } if attr % 4 == 0
                && u32::from(attr) + 4 * u32::from(count) <= 1024
                && lanes_fit(first, count) =>
            {
                for i in 0..count {
                    let attr = attr + 4 * u16::from(i);
                    if store {
                        let v = self.registers[usize::from(lane(first, i))];
                        self.export(attr, &v, mask);
                    } else {
                        let v = env
                            .attribute(attr, mask)
                            .ok_or(ExecError::Attribute { at, attr })?;
                        self.set(lane(first, i), &v, mask);
                    }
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
                let mut v = env
                    .interpolation(attr, mode == 2, sample == 1, mask)
                    .ok_or(ExecError::Attribute { at, attr })?;
                if mode == 1 {
                    v = float2(&v, &reg(self, multiplier), |v, m| v * m);
                }
                self.set_float(d, v, sat, mask);
            }
            Instr::Texs {
                d0,
                d1,
                a,
                b,
                handle,
                kind: kind @ 1..=3,
                mask: select,
            } if d0 != RZ => {
                let components = crate::exec::texs_components(select, d1 != RZ)
                    .ok_or(ExecError::Unsupported { at, instr })?;
                let (y, detail) = match kind {
                    1 => (b, Detail::Bias(&[0; LANES])),
                    2 => (b, Detail::Level(&[0; LANES])),
                    _ => (a.saturating_add(1), Detail::Level(self.register(b))),
                };
                let uv = [self.register(a), self.register(y)];
                let texel = env
                    .texture_2d(handle, uv, detail, None, mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
                for (d, &c) in targets.into_iter().zip(components) {
                    self.set(d, &texel[c], mask);
                }
            }
            Instr::Texs {
                d0,
                d1,
                a,
                b,
                handle,
                kind: 13,
                mask: select,
            } if d0 != RZ && a < 254 && b < 254 => {
                let components = crate::exec::texs_components(select, d1 != RZ)
                    .ok_or(ExecError::Unsupported { at, instr })?;
                let direction = [a, a + 1, b].map(|r| self.register(r));
                let texel = env
                    .texture_cube(handle, direction, self.register(b + 1), mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
                for (d, &c) in targets.into_iter().zip(components) {
                    self.set(d, &texel[c], mask);
                }
            }
            Instr::Tex {
                d,
                a,
                b,
                handle,
                tex_type: 2,
                mask: select,
                dc: false,
                aoffi,
                blod: blod @ 1..=2,
                ndv: false,
                ..
            } if d != RZ && a != RZ && (b != RZ || (blod == 1 && !aoffi)) => {
                let uv = [self.register(a), self.register(a.saturating_add(1))];
                let (detail, offset) = if blod == 1 {
                    (Detail::Level(&[0; LANES]), b)
                } else {
                    (Detail::Bias(self.register(b)), b.saturating_add(1))
                };
                let offset = aoffi.then(|| self.register(offset));
                let texel = env
                    .texture_2d(handle, uv, detail, offset, mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                self.set_components(d, select, &texel, mask);
            }
            Instr::Tex {
                d,
                a,
                b,
                handle,
                tex_type: 4,
                mask: select,
                dc: false,
                aoffi: false,
                blod: blod @ 1..=2,
                ndv: false,
                ..
            } if d != RZ && a != RZ && (blod == 1 || b != RZ) => {
                let uvw = [0, 1, 2].map(|i| self.register(a.saturating_add(i)));
                let bias = (blod == 2).then(|| self.register(b));
                let texel = env
                    .texture_3d(handle, uvw, bias, mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                self.set_components(d, select, &texel, mask);
            }
            Instr::Tex {
                d,
                a,
                b,
                handle,
                tex_type: 3,
                mask: select,
                dc: false,
                aoffi: false,
                blod: blod @ 1..=2,
                ndv: false,
                ..
            } if d != RZ && a < 253 && (blod == 1 || b != RZ) => {
                let layer = self.register(a);
                let uv = [self.register(a + 1), self.register(a + 2)];
                let detail = if blod == 1 {
                    Detail::Level(&[0; LANES])
                } else {
                    Detail::Bias(self.register(b))
                };
                let texel = env
                    .texture_array_2d(handle, layer, uv, detail, mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                self.set_components(d, select, &texel, mask);
            }
            Instr::Tex {
                d,
                a,
                handle,
                tex_type: 6,
                mask: select,
                dc: false,
                aoffi: false,
                blod: 1,
                ndv: false,
                ..
            } if d != RZ && a != RZ => {
                let direction = [0, 1, 2].map(|i| self.register(a.saturating_add(i)));
                let texel = env
                    .texture_cube(handle, direction, &[0; LANES], mask)
                    .ok_or(ExecError::Texture { at, handle })?;
                self.set_components(d, select, &texel, mask);
            }
            Instr::I2f {
                d,
                b,
                width: width @ (8 | 16 | 32),
                shift,
                signed,
                abs: false,
                neg: false,
                round: 0,
                ..
            } if shift < 32 && shift % width == 0 => {
                let (up, down) = (32 - width - shift, 32 - width);
                let y = self.operand(at, b, false, env)?;
                let v = if signed {
                    map1(&y, |v| (((v << up) as i32 >> down) as f32).to_bits())
                } else {
                    map1(&y, |v| ((v << up >> down) as f32).to_bits())
                };
                self.set(d, &v, mask);
            }
            Instr::F2i {
                narrow: false,
                ftz,
                d,
                b,
                signed,
                round,
                neg,
                abs,
            } => {
                let mut x = modified(self.operand(at, b, true, env)?, abs, neg);
                if ftz {
                    x = float1(&x, |x| if x.is_subnormal() { 0.0 } else { x });
                }
                let x = match round {
                    0 => float1(&x, f32::round_ties_even),
                    1 => float1(&x, f32::floor),
                    2 => float1(&x, f32::ceil),
                    _ => float1(&x, f32::trunc),
                };
                let v = if signed {
                    map1(&x, |x| f32::from_bits(x) as i32 as u32)
                } else {
                    map1(&x, |x| f32::from_bits(x) as u32)
                };
                self.set(d, &v, mask);
            }
            Instr::Shfl { d, a, .. }
                if instr.quad_neighbour().is_some() && env.helpers().is_some() =>
            {
                let other = instr.quad_neighbour().expect("checked");
                // What a lane that took another way last had is not certain.
                if lanes(mask).any(|i| mask >> (i ^ other) & 1 == 0) {
                    return Err(ExecError::Unsupported { at, instr });
                }
                let from = self.register(a);
                let v = std::array::from_fn(|i| from[i ^ other]);
                self.set(d, &v, mask);
            }
            // One address for every lane needs only one load.
            Instr::LoadGlobal { d, a, kind, .. }
                if a < 254 && {
                    let first = mask.trailing_zeros() as usize;
                    [a, a + 1].iter().all(|&r| {
                        let x = self.register(r);
                        lanes(mask).all(|i| x[i] == x[first])
                    })
                } =>
            {
                let first = mask.trailing_zeros() as usize;
                step(at, instr, env.lane(first), &mut Lane(self, first))?;
                for i in 0..[1, 1, 1, 1, 1, 2, 4, 4][usize::from(kind)] {
                    let v = self.register(d + i)[first];
                    self.set(d + i, &[v; LANES], mask);
                }
            }
            // A size depends only on the binding and the level.
            Instr::TextureSize {
                d, mask: axes, lod, ..
            } if (1..=3).contains(&axes) && d < 253 && {
                let first = mask.trailing_zeros() as usize;
                let lod = self.register(lod);
                lanes(mask).all(|i| lod[i] == lod[first])
            } =>
            {
                let first = mask.trailing_zeros() as usize;
                step(at, instr, env.lane(first), &mut Lane(self, first))?;
                for i in 0..axes.count_ones() as u8 {
                    let v = self.register(d + i)[first];
                    self.set(d + i, &[v; LANES], mask);
                }
            }
            _ => {
                for i in lanes(mask) {
                    step(at, instr, env.lane(i), &mut Lane(self, i))?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::exec::{run_metered, State};

    pub(crate) struct Rng(pub(crate) u64);
    impl Rng {
        pub(crate) fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 20) as u32
        }
        pub(crate) fn below(&mut self, n: u32) -> u32 {
            self.next() % n
        }
        pub(crate) fn flag(&mut self) -> bool {
            self.next() & 1 != 0
        }
        /// Ordinary, special and arbitrary bit patterns.
        pub(crate) fn word(&mut self) -> u32 {
            const SPECIAL: [f32; 12] = [
                0.,
                -0.,
                1.,
                -1.,
                0.5,
                2.5,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NAN,
                1e-40,
                -1e-40,
                3e38,
            ];
            match self.below(4) {
                0 => SPECIAL[self.below(12) as usize].to_bits(),
                1 => self.below(40),
                2 => ((self.next() as i32 as f32) / 1e8).to_bits(),
                _ => self.next(),
            }
        }
        /// Few registers, so that sources and destinations often overlap.
        fn reg(&mut self) -> u8 {
            [0, 1, 2, 3, 4, 5, 6, RZ][self.below(8) as usize]
        }
        fn pred(&mut self) -> Pred {
            Pred {
                index: self.below(8) as u8,
                negate: self.flag(),
            }
        }
        fn source(&mut self) -> Source {
            match self.below(4) {
                0 => Source::Imm20(self.next() & 0xf_ffff),
                1 => Source::Cbuf {
                    bank: 1,
                    offset: self.below(9) * 4,
                },
                _ => Source::Reg(self.reg()),
            }
        }
        fn half_arg(&mut self) -> HalfArg {
            HalfArg {
                bits: match self.flag() {
                    true => HalfBits::Source(self.source()),
                    false => HalfBits::Word(self.word()),
                },
                mode: self.below(4) as u8,
                neg: self.flag(),
                abs: self.flag(),
            }
        }
        pub(crate) fn instruction(&mut self) -> Instr {
            let (d, a) = (self.reg(), self.reg());
            let (b, c, pred) = (self.source(), self.source(), self.pred());
            let [neg_a, abs_a, neg_b, abs_b, sat, fmz, signed] = [(); 7].map(|_| self.flag());
            let (p, q) = (self.below(8) as u8, self.below(8) as u8);
            let (bop, cmp) = (self.below(4) as u8, self.below(17) as u8);
            match self.below(49) {
                0 => Instr::Mov { d, b, lanes: 15 },
                1 => Instr::Mov32i {
                    d,
                    imm: self.word(),
                    lanes: 15,
                },
                2 => Instr::Sel { d, a, b, pred },
                3 => Instr::Fadd {
                    cc: self.below(4) == 0,
                    d,
                    a,
                    b,
                    neg_a,
                    abs_a,
                    neg_b,
                    abs_b,
                    sat,
                },
                4 => Instr::Fadd32i {
                    d,
                    a,
                    imm: self.word(),
                    neg_a,
                    abs_a,
                    neg_b,
                    abs_b,
                },
                5 | 6 => Instr::Fmul {
                    cc: self.below(4) == 0,
                    d,
                    a,
                    b,
                    neg_b,
                    sat,
                    scale: self.below(8) as u8,
                    fmz,
                },
                7 => Instr::Fmul32i {
                    d,
                    a,
                    imm: self.word(),
                    sat,
                    fmz,
                },
                8 | 9 => Instr::Ffma {
                    cc: self.below(4) == 0,
                    d,
                    a,
                    b,
                    c,
                    neg_b,
                    neg_c: neg_a,
                    sat,
                    fmz,
                },
                10 => Instr::Fmnmx {
                    d,
                    a,
                    b,
                    pred,
                    neg_a,
                    abs_a,
                    neg_b,
                    abs_b,
                },
                11 | 12 => Instr::Fsetp {
                    p,
                    q,
                    a,
                    b,
                    cmp,
                    bop,
                    c: pred,
                    neg_a,
                    abs_a,
                    neg_b,
                    abs_b,
                },
                13 => Instr::Isetp {
                    p,
                    q,
                    a,
                    b,
                    signed,
                    cmp: self.below(9) as u8,
                    bop,
                    c: pred,
                },
                14 if sat => Instr::Fswzadd {
                    d,
                    a,
                    b: self.below(4) as u8,
                    rows: fmz,
                },
                14 => Instr::Psetp {
                    p,
                    q,
                    a: self.pred(),
                    b: self.pred(),
                    c: pred,
                    bop1: self.below(4) as u8,
                    bop2: bop,
                },
                15 => Instr::Fset {
                    cc: sat && self.below(4) == 0,
                    d,
                    a,
                    b,
                    cmp,
                    bop,
                    c: pred,
                    neg_a,
                    abs_a,
                    neg_b,
                    abs_b,
                    float_result: sat,
                },
                16 => Instr::Iset {
                    d,
                    a,
                    b,
                    signed,
                    cmp: self.below(9) as u8,
                    bop,
                    c: pred,
                    float_result: sat,
                },
                17 if sat => Instr::Icmp {
                    d,
                    a,
                    b,
                    c,
                    signed,
                    cmp: self.below(9) as u8,
                },
                17 => Instr::Fcmp { d, a, b, c, cmp },
                18 => Instr::Imnmx {
                    d,
                    a,
                    b,
                    signed,
                    pred,
                },
                19 => Instr::Mufu {
                    d,
                    a,
                    op: [
                        MufuOp::Cos,
                        MufuOp::Sin,
                        MufuOp::Ex2,
                        MufuOp::Lg2,
                        MufuOp::Rcp,
                        MufuOp::Rsq,
                        MufuOp::Sqrt,
                        MufuOp::Rcp64h,
                    ][self.below(8) as usize],
                    neg: neg_a,
                    abs: abs_a,
                    sat,
                },
                20 => Instr::Rro {
                    d,
                    b,
                    neg: neg_b,
                    abs: abs_b,
                },
                21 => Instr::F2f {
                    d,
                    b,
                    round: self.flag().then(|| self.below(5) as u8),
                    ftz: fmz,
                    neg: neg_b,
                    abs: abs_b,
                    sat,
                },
                22 if fmz => Instr::Iadd3 {
                    d,
                    a,
                    b,
                    c: self.below(12) as u8,
                    form: {
                        let form = crate::maxwell::Sum3 {
                            neg: [neg_a, neg_b, sat],
                            half: [(); 3].map(|()| self.below(3) as u8),
                            shift: self.below(3) as u8,
                        };
                        match form.known() {
                            true => form,
                            false => crate::maxwell::Sum3 { shift: 2, ..form },
                        }
                    },
                },
                22 => Instr::Iadd32i {
                    d,
                    a,
                    imm: self.word(),
                    neg_a,
                },
                23 => Instr::Iadd {
                    cc: self.below(4) == 0,
                    d,
                    a,
                    b,
                    neg_a,
                    neg_b,
                    sat: self.below(8) == 0,
                    x: self.below(4) == 0,
                },
                24 => Instr::Iscadd {
                    cc: self.below(4) == 0,
                    d,
                    a,
                    b,
                    shift: self.below(33) as u8,
                    neg_a,
                    neg_b,
                },
                25 => Instr::Shift {
                    d,
                    a,
                    b,
                    left: sat,
                    signed,
                    wrap: fmz,
                },
                26 => Instr::Lop {
                    predicate: self.flag().then_some((p, fmz)),
                    d,
                    a,
                    b,
                    op: self.below(4) as u8,
                    inv_a: neg_a,
                    inv_b: neg_b,
                },
                27 => Instr::Lop32i {
                    d,
                    a,
                    imm: self.word(),
                    op: self.below(4) as u8,
                    inv_a: neg_a,
                },
                28 => Instr::Xmad {
                    d,
                    a,
                    b,
                    c: self.source(),
                    sign_a: neg_a,
                    sign_b: neg_b,
                    high_a: abs_a,
                    high_b: abs_b,
                    psl: sat,
                    mrg: fmz,
                    x: self.below(8) == 0,
                    cc: false,
                    mode: [
                        XmadMode::Full,
                        XmadMode::Lo,
                        XmadMode::Hi,
                        XmadMode::Csfu,
                        XmadMode::Bcc,
                    ][self.below(5) as usize],
                },
                29 => Instr::LoadConstant {
                    d,
                    a,
                    bank: 1,
                    offset: self.below(40) as i16,
                    size: self.below(7) as u8,
                },
                30 => Instr::I2f {
                    d,
                    b,
                    width: [8, 16, 32, 5][self.below(4) as usize],
                    shift: self.below(5) as u8 * 8,
                    signed,
                    abs: abs_a && fmz,
                    neg: neg_a && fmz,
                    round: if sat { self.below(5) as u8 } else { 0 },
                },
                31 => Instr::F2i {
                    narrow: self.below(4) == 0,
                    ftz: fmz,
                    d,
                    b,
                    signed,
                    round: self.below(4) as u8,
                    neg: neg_b,
                    abs: abs_b,
                },
                32 => Instr::LoadGlobal {
                    d,
                    a,
                    displacement: self.below(4) as i32 * 4,
                    kind: self.below(8) as u8,
                },
                36 => Instr::TextureSize {
                    d,
                    handle: 3,
                    mask: self.below(5) as u8,
                    lod: self.reg(),
                },
                39 | 40 => Instr::HalfMad {
                    d,
                    a: self.half_arg(),
                    b: self.flag().then(|| self.half_arg()),
                    c: self.flag().then(|| self.half_arg()),
                    out: self.below(4) as u8,
                    sat,
                    flush: neg_a,
                    fmz,
                },
                41 | 42 => {
                    let compare = HalfOp::Compare {
                        cmp,
                        bop,
                        c: pred,
                        both: fmz,
                    };
                    let add = HalfOp::Add {
                        out: self.below(4) as u8,
                        sat,
                    };
                    // A comparison names two predicates in its destination.
                    let is_add = signed;
                    Instr::HalfPair {
                        d: if is_add { d } else { p << 3 | q },
                        a,
                        b,
                        mode_a: self.below(4) as u8,
                        mode_b: self.below(4) as u8,
                        neg_a,
                        abs_a,
                        neg_b,
                        abs_b,
                        flush: self.flag(),
                        op: if is_add { add } else { compare },
                    }
                }
                43 => Instr::Bfe {
                    d,
                    a,
                    b: if fmz {
                        b
                    } else {
                        Source::Imm20(self.below(40) | self.below(40) << 8)
                    },
                    signed,
                    reverse: sat,
                },
                44 => Instr::Tlds2d {
                    explicit: neg_a && abs_a,
                    aoffi: neg_b && abs_b,
                    d0: d,
                    d1: self.reg(),
                    a,
                    b: self.reg(),
                    handle: 8,
                    mask: self.below(8) as u8,
                },
                45 => Instr::LoadConstant {
                    d,
                    a: RZ,
                    bank: 1,
                    offset: self.below(40) as _,
                    size: self.below(6) as u8,
                },
                46 => Instr::VertexAttribute {
                    store: sat,
                    first: [0, 2, 5, 251, 253, RZ][self.below(6) as usize],
                    attr: 0x7c + self.below(5) as u16 * 4 + u16::from(self.below(9) == 0),
                    count: self.below(6) as u8,
                },
                // The offsets of each lane are made small by the test.
                47 | 48 => Instr::LoadConstant {
                    d: [0, 3, 254, RZ][self.below(4) as usize],
                    a: 7,
                    bank: 1,
                    offset: [0, 4, 8, -4][self.below(4) as usize],
                    size: self.below(7) as u8,
                },
                38 => Instr::Bfi {
                    d,
                    a,
                    b,
                    c: self.source(),
                },
                33 | 34 => Instr::Tex {
                    d,
                    a,
                    b: self.reg(),
                    handle: 3,
                    tex_type: [2, 2, 4, 6, 1][self.below(5) as usize],
                    mask: self.below(16) as u8,
                    dc: false,
                    aoffi: sat,
                    blod: self.below(3) as u8 + u8::from(self.flag()),
                    ndv: self.below(8) == 0,
                    nodep: false,
                },
                35 => Instr::Texs {
                    d0: d,
                    d1: self.reg(),
                    a,
                    b: self.reg(),
                    handle: 3,
                    kind: [0, 1, 2, 3, 10, 11, 13][self.below(7) as usize],
                    mask: self.below(8) as u8,
                },
                _ => Instr::Ipa {
                    d,
                    attr: 0x80 + 4 * self.below(3) as u16,
                    index: RZ,
                    multiplier: a,
                    mode: self.below(4) as u8,
                    sample: self.below(2) as u8,
                    sat,
                },
            }
        }
    }

    pub(crate) struct One(pub(crate) usize);
    impl Environment for One {
        fn y_direction(&self) -> Option<f32> {
            Some(1.)
        }
        fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
            // The last word is unbound.
            (bank == 1 && offset < 32).then(|| {
                [
                    2.5f32.to_bits(),
                    7,
                    u32::MAX,
                    0x7fc0_0000,
                    0,
                    0x3f80_0000,
                    3,
                    1 << 31,
                ][offset as usize / 4]
            })
        }
        fn attribute(&self, attr: u16) -> Option<u32> {
            (attr != 0x88).then(|| (self.0 as f32 * 0.5 - f32::from(attr) / 64.).to_bits())
        }
        fn quad_place(&self) -> Option<[u32; 2]> {
            Some([self.0 as u32 & 1, self.0 as u32 >> 1 & 1])
        }
        fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
            let mut bytes = [0; 16];
            for (i, b) in bytes[..size].iter_mut().enumerate() {
                *b = (address as u8)
                    .wrapping_mul(29)
                    .wrapping_add((i as u8).wrapping_mul(57));
            }
            Some(bytes)
        }
        // Distinct arguments give distinct results.
        fn texture_2d(&self, h: u16, x: f32, y: f32, l: f32, o: [i32; 2]) -> Option<[f32; 4]> {
            Some([
                x + self.0 as f32,
                y * 3.,
                l + f32::from(h),
                (o[0] * 32 + o[1]) as f32,
            ])
        }
        fn texture_2d_bias(&self, h: u16, x: f32, y: f32, b: f32, o: [i32; 2]) -> Option<[f32; 4]> {
            Some([
                (o[0] * 32 + o[1]) as f32,
                b + f32::from(h),
                y * 5.,
                x - self.0 as f32,
            ])
        }
        fn texel_2d(&self, h: u16, [x, y]: [i32; 2]) -> Option<[f32; 4]> {
            let v = [x, y, i32::from(h), self.0 as i32];
            Some(v.map(|v| f32::from_bits(v as u32)))
        }
        fn texel_lod_2d(&self, _: u16, [x, y]: [i32; 2], lod: u32) -> Option<[f32; 4]> {
            let v = [y as u32, lod, x as u32, 5];
            Some(v.map(f32::from_bits))
        }
        fn texture_size_2d(&self, h: u16, lod: u32) -> Option<[u32; 2]> {
            Some([lod ^ u32::from(h), lod.wrapping_mul(3)])
        }
        fn texture_3d(&self, _: u16, [x, y, z]: [f32; 3], bias: Option<f32>) -> Option<[f32; 4]> {
            Some([y, z + self.0 as f32, x, bias.unwrap_or(77.)])
        }
        fn texture_cube(&self, h: u16, [x, y, z]: [f32; 3], lod: f32) -> Option<[f32; 4]> {
            Some([z, x + lod, y + self.0 as f32, f32::from(h)])
        }
    }
    struct Many([One; LANES]);
    impl BatchEnvironment for Many {
        fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
            self.0[0].constant(bank, offset)
        }
        fn lane(&self, lane: usize) -> &dyn Environment {
            &self.0[lane]
        }
    }
    /// NaN payloads are unspecified in host arithmetic.
    fn same(a: u32, b: u32) -> bool {
        a == b || (f32::from_bits(a).is_nan() && f32::from_bits(b).is_nan())
    }

    #[test]
    fn every_batched_instruction_matches_the_scalar_definition() {
        let env = Many(std::array::from_fn(One));
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut batch = Batch::default();
        let (mut passed, mut refused) = (0, 0);
        let mut seen = [0; 4];
        for _ in 0..60_000 {
            let instr = rng.instruction();
            let mask = match rng.below(3) {
                0 => ALL,
                1 => 1 << rng.below(16),
                _ => (rng.next() as Mask).max(1),
            };
            batch.reset(1);
            let mut states: Vec<State> = (0..LANES).map(|_| State::default()).collect();
            let shared = rng.flag();
            for r in 0..8 {
                let common = rng.word();
                for (i, s) in states.iter_mut().enumerate() {
                    let v = if shared { common } else { rng.word() };
                    s.registers[r] = v;
                    batch.registers[r][i] = v;
                    if r < 7 {
                        s.predicates[r] = rng.flag();
                        Lane(&mut batch, i).set_pred(r as u8, s.predicates[r]);
                    }
                }
            }
            if matches!(instr, Instr::LoadConstant { a: 7, .. }) {
                // Bound in most lanes, and seldom outside or misaligned.
                for (i, s) in states.iter_mut().enumerate() {
                    let v = match rng.below(40) {
                        0 => rng.below(48),
                        _ => rng.below(3) * 8 + 4 * u32::from(shared),
                    };
                    s.registers[7] = v;
                    batch.registers[7][i] = v;
                }
            }
            // Something for a store to replace in some lanes.
            for i in lanes(rng.next() as Mask) {
                Lane(&mut batch, i).export(0x80, i as u32);
                states[i].vertex_outputs.insert(0x80, i as u32);
            }
            let before = states.clone();
            let scalar: Result<(), ExecError> =
                lanes(mask).try_for_each(|i| step(8, instr, &env.0[i], &mut states[i]));
            let together = batch.step(8, instr, &env, mask);
            assert_eq!(scalar.is_ok(), together.is_ok(), "{instr:?}");
            if scalar.is_err() {
                refused += 1;
                continue;
            }
            passed += 1;
            for (i, s) in states.iter().enumerate() {
                let s = if mask >> i & 1 != 0 { s } else { &before[i] };
                for (r, &v) in s.registers.iter().enumerate() {
                    let got = batch.registers[r][i];
                    assert!(same(v, got), "{instr:?} lane {i} r{r}: {v:#x} {got:#x}");
                }
                for (p, &v) in s.predicates.iter().enumerate() {
                    assert_eq!(batch.predicates[p] >> i & 1 != 0, v, "{instr:?} p{p}");
                }
                assert_eq!((batch.carry[i], batch.cc[i]), (s.carry, s.cc));
                let stored: Vec<_> = s.vertex_outputs.iter().map(|(&a, &v)| (a, v)).collect();
                batch.sort_outputs();
                assert_eq!(batch.outputs(i).collect::<Vec<_>>(), stored, "{instr:?}");
            }
            match instr {
                Instr::VertexAttribute { store, .. } => seen[usize::from(store)] += 1,
                Instr::LoadConstant { a: 7, size, .. } if size >= 4 => {
                    seen[usize::from(size) - 2] += 1
                }
                _ => {}
            }
            assert_eq!(batch.registers[usize::from(RZ)], [0; LANES]);
            assert_eq!(batch.predicates[usize::from(PT)], ALL);
        }
        assert!(passed > 30_000 && refused > 200, "{passed} {refused}");
        assert!(seen.iter().all(|&n| n > 30), "{seen:?}");
    }

    struct Quads(Many, Mask);
    impl BatchEnvironment for Quads {
        fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
            self.0.constant(bank, offset)
        }
        fn lane(&self, lane: usize) -> &dyn Environment {
            self.0.lane(lane)
        }
        fn helpers(&self) -> Option<Mask> {
            Some(self.1)
        }
    }

    #[test]
    fn lanes_read_registers_of_their_quad() {
        const ANY: u64 = 7 << 16;
        let run = |code: &[u64], env: &dyn BatchEnvironment, start| {
            let code: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
            let listing = crate::maxwell::list(&code);
            let graph = crate::cfg::build(&listing).unwrap();
            let program = Program::new(&listing, &graph).unwrap();
            assert!(program.shuffles());
            let mut batch = Batch::default();
            let ran = batch.run(&program, env, start, 64, &mut 1000);
            ran.map(|_| [1, 2, 3].map(|r| *batch.register(r)))
        };
        let env = Quads(Many(std::array::from_fn(One)), 0);
        for lane in 1..=3u64 {
            // R0 is the interpolant, R1 that of a neighbour, R2 the window's
            // direction and R3 the difference of the first two.
            let shfl = 0xef17 << 48 | 0x1c03 << 34 | 15 << 28 | lane << 20 | ANY | 1;
            let code = [
                0,
                0xe003_ff80_0ff7_ff00 | 0x80 << 28,
                shfl,
                0xf0c8 << 48 | 0x12 << 20 | ANY | 2,
                0,
                0x50f8 << 48 | 0x99 << 28 | ANY | 1 << 8 | 3,
                0xe300_0000_0007_000f,
                0,
            ];
            let [taken, direction, step] = run(&code, &env, ALL).unwrap();
            let own = |i| env.0.lane(i).attribute(0x80).unwrap();
            for i in 0..LANES {
                assert_eq!(taken[i], own(i ^ lane as usize), "{lane} {i}");
                assert_eq!(direction[i], 1f32.to_bits());
                let place = env.0.lane(i).quad_place().unwrap();
                let [a, b] = [taken[i], own(i)].map(f32::from_bits);
                let expected = if place[0] != 0 { b - a } else { a - b };
                assert_eq!(f32::from_bits(step[i]), expected);
            }
            // Lanes without a neighbour, and pixels that are no quads.
            assert!(run(&code, &env, 0x7fff).is_err());
            assert!(run(&code, &env, 0x0ff0).is_ok());
            assert!(run(&code, &env.0, ALL).is_err());
            // Other limits, modes, predicates and lanes by register.
            for other in [
                shfl ^ 1 << 34,
                shfl ^ 1 << 30,
                shfl ^ 1 << 48,
                shfl ^ 1 << 28,
                shfl & !(3 << 20),
                shfl | 4 << 20,
            ] {
                let mut code = code;
                code[2] = other;
                assert!(run(&code, &env, ALL).is_err(), "{other:x}");
            }
        }
    }

    #[test]
    fn a_discarded_lane_runs_on_only_for_its_quad() {
        // Lanes with an interpolant below zero discard, then r1 becomes one.
        let code: Vec<u8> = [
            0u64,
            0xe003_ff80_0ff7_ff00 | 0x80 << 28,
            // FSETP.LT P0, PT, R0, 0 and P0 KIL.
            0x36b1_0380_0007_0007,
            0xe330_0000_0000_000f,
            0,
            0x0103_f800_0007_f001,
            0xe300_0000_0007_000f,
            0,
        ]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
        let listing = crate::maxwell::list(&code);
        let graph = crate::cfg::build(&listing).unwrap();
        let program = Program::new(&listing, &graph).unwrap();
        let mut batch = Batch::default();
        // The first four lanes discard: lane i has the value i / 2 - 2.
        let env = Quads(Many(std::array::from_fn(One)), 0x0001);
        let one = 1f32.to_bits();
        let ran = |batch: &Batch| lanes(ALL).filter(|&i| batch.register(1)[i] == one).count();
        let mut left = 1000;
        let discarded = batch.run(&program, &env, ALL, 64, &mut left).unwrap();
        assert_eq!(discarded, 0x000f, "{:?}", listing.instructions);
        assert_eq!(ran(&batch), 12);
        assert_eq!(finished_quads(0xf7f0), 0xf0f0);
        // Shifted by one lane, the discarding lanes belong to two quads.
        let shifted = Many(std::array::from_fn(|i| One((i + 14) % 16)));
        let env = Quads(shifted, 0);
        let discarded = batch.run(&program, &env, ALL, 64, &mut left).unwrap();
        assert_eq!(discarded, 0x003c);
        assert_eq!(ran(&batch), 16);
        assert_eq!(
            batch.run(&program, &env.0, ALL, 64, &mut left).unwrap(),
            0x003c
        );
        assert_eq!(ran(&batch), 12);
    }

    #[test]
    fn lanes_that_part_loop_and_discard_match_separate_runs() {
        use crate::cfg::Block as Part;
        let always = Pred {
            index: PT,
            negate: false,
        };
        let p0 = Pred {
            index: 0,
            negate: false,
        };
        let plain = |instr| Decoded {
            guard: always,
            instr,
        };
        let add = |d, a, imm: f32| Instr::Fadd32i {
            d,
            a,
            imm: imm.to_bits(),
            neg_a: false,
            abs_a: false,
            neg_b: false,
            abs_b: false,
        };
        let test = |a, limit: f32| Instr::Fsetp {
            p: 0,
            q: PT,
            a,
            b: Source::Imm20(limit.to_bits() >> 12),
            cmp: 1,
            bop: 0,
            c: always,
            neg_a: false,
            abs_a: false,
            neg_b: false,
            abs_b: false,
        };
        let ipa = Instr::Ipa {
            d: 0,
            attr: 0x80,
            index: RZ,
            multiplier: RZ,
            mode: 0,
            sample: 0,
            sat: false,
        };
        // r0 counts up to 3 in a loop, r1 counts rounds. Lanes that started
        // below -1 discard after it, the others add once more.
        let code = [
            plain(ipa),           // 0: entry
            plain(add(2, 0, 0.)), // 1
            plain(add(0, 0, 1.)), // 2: loop
            plain(add(1, 1, 1.)), // 3
            plain(test(0, 3.)),   // 4
            plain(test(2, -1.)),  // 5: after the loop
            Decoded {
                guard: p0,
                instr: Instr::Kill,
            }, // 6
            plain(test(1, 2.)),   // 7
            plain(add(1, 1, 100.)), // 8: only when r1 >= 2
            plain(Instr::Exit { cc: 15 }), // 9
        ];
        let listing = Listing {
            instructions: code.iter().enumerate().map(|(i, d)| (i * 8, *d)).collect(),
            ..Default::default()
        };
        let block = |range: std::ops::Range<usize>, terminator| {
            let start = range.start * 8;
            let part = Part {
                start,
                instructions: range,
                terminator,
                stack: vec![],
            };
            (start, part)
        };
        let graph = Cfg {
            blocks: [
                block(0..2, Terminator::Fallthrough(16)),
                block(
                    2..5,
                    Terminator::Branch {
                        guard: p0,
                        cc: CC_ALWAYS,
                        taken: 16,
                        not_taken: 40,
                    },
                ),
                block(
                    5..8,
                    Terminator::ExitIf {
                        guard: p0,
                        not_taken: 64,
                    },
                ),
                block(8..10, Terminator::Exit),
            ]
            .into_iter()
            .collect(),
            indirect: Default::default(),
            complete: true,
        };
        let program = Program::new(&listing, &graph).unwrap();
        let env = Many(std::array::from_fn(One));
        let mut batch = Batch::default();
        let mut spent = std::collections::BTreeSet::new();
        for mask in [ALL, 0x00f0, 0x8001, 1 << 7] {
            let mut left = 10_000;
            let discarded = batch.run(&program, &env, mask, 64, &mut left).unwrap();
            let mut alone = 10_000;
            for i in lanes(mask) {
                let before = alone;
                let state = State::default();
                match run_metered(&listing, &graph, &env.0[i], state, 64, &mut alone) {
                    Err(ExecError::Discarded) => assert!(discarded >> i & 1 != 0),
                    other => {
                        let state = other.unwrap();
                        assert!(discarded >> i & 1 == 0);
                        for r in 0..4 {
                            assert_eq!(state.registers[r as usize], batch.register(r)[i]);
                        }
                    }
                }
                spent.insert(before - alone);
            }
            assert_eq!(left, alone);
        }
        assert!(spent.len() > 3, "{spent:?}");
        // Both limits stop the batch.
        let mut left = 10_000;
        assert_eq!(
            batch.run(&program, &env, ALL, 8, &mut left),
            Err(ExecError::StepBudget)
        );
        assert_eq!(
            batch.run(&program, &env, ALL, 64, &mut 40),
            Err(ExecError::StepBudget)
        );
    }
}
