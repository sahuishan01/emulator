//! Which global memory the vertices of a draw can load from.
//!
//! The same walk as in [`crate::reach`], but a register that differs between
//! vertices has a lowest and a highest value instead of none. Both come from
//! the instruction definitions of [`crate::exec`]: an instruction whose result
//! only ever rises or falls with each operand has its extremes where the
//! operands have theirs. For any other instruction, and wherever a sum could
//! wrap, the result is unknown. So no address is ever left out.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use crate::cfg::{Cfg, Terminator};
use crate::exec::{branch_taken, step, CcFlags, Environment, Registers};
use crate::liveness::effects;
use crate::maxwell::{Instr, Listing, Pred, Source, XmadMode, PT, RZ};
use crate::pixel_store::written;
use crate::reach::only_registers;

/// Words of the attributes from 0x80 on, one bit each.
pub type Inputs = u128;
const FIRST_INPUT: u16 = 0x80;
fn input(attr: u16) -> Inputs {
    let word = attr.checked_sub(FIRST_INPUT).map(|v| v / 4);
    word.filter(|w| *w < 128).map_or(0, |w| 1 << w)
}
/// Attributes that [`needed`] found.
pub fn attributes(inputs: Inputs) -> impl Iterator<Item = u16> {
    (0..128)
        .filter(move |i| inputs >> i & 1 != 0)
        .map(|i| FIRST_INPUT + 4 * i)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Value {
    /// No path has written it.
    Unset,
    /// From the first to the last, both included.
    Range(u32, u32),
    /// What made it so, and the attributes it comes from.
    Any(&'static str, Inputs),
}
use Value::{Any, Range, Unset};
impl Value {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Unset, v) | (v, Unset) => v,
            (Range(a, b), Range(c, d)) => Range(a.min(c), b.max(d)),
            (Any(why, a), Any(_, b)) => Any(why, a | b),
            (any, _) | (_, any) if matches!(any, Any(..)) => any,
            (_, any) => any,
        }
    }
}
#[derive(Clone, PartialEq)]
struct Values {
    registers: [Value; 256],
    predicates: [Option<bool>; 8],
    /// Only what is the same for all vertices.
    carry: Option<bool>,
    cc: Option<CcFlags>,
}
impl Values {
    fn start() -> Self {
        let mut all = Self {
            registers: [Unset; 256],
            predicates: [None; 8],
            carry: None,
            cc: None,
        };
        all.registers[usize::from(RZ)] = Range(0, 0);
        all.predicates[usize::from(PT)] = Some(true);
        all
    }
    fn holds(&self, p: Pred) -> Option<bool> {
        self.predicates[usize::from(p.index)].map(|v| v != p.negate)
    }
    fn merge(&mut self, other: &Self) {
        for (a, b) in self.registers.iter_mut().zip(other.registers) {
            *a = b.merge(*a);
        }
        for (a, b) in self.predicates.iter_mut().zip(other.predicates) {
            *a = a.filter(|_| *a == b);
        }
        self.carry = self.carry.filter(|_| self.carry == other.carry);
        self.cc = self.cc.filter(|_| self.cc == other.cc);
    }
    fn range(&self, r: u8) -> Option<(u32, u32)> {
        match self.registers[usize::from(r)] {
            Range(a, b) => Some((a, b)),
            _ => None,
        }
    }
}

/// What the instructions read besides registers.
pub struct Sources<'a> {
    pub constant: &'a dyn Fn(u8, u32) -> Option<u32>,
    pub global: &'a dyn Fn(u64, usize) -> Option<[u8; 16]>,
    /// Lowest and highest bits of an attribute among the vertices.
    pub attribute: &'a dyn Fn(u16) -> Option<(u32, u32)>,
}
impl Environment for Sources<'_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.constant)(bank, offset)
    }
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        (self.global)(address, size)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
    }
}

/// Runs an instruction with one choice of extremes.
struct Corner<'a> {
    values: &'a Values,
    /// Registers that have a range, in the order of their first use.
    ranged: &'a RefCell<Vec<u8>>,
    /// One bit for each of them: take the highest.
    high: u32,
    unknown: Cell<Option<(&'static str, Inputs)>>,
    registers: Vec<(u8, u32)>,
    predicates: Vec<(u8, bool)>,
    flags: Option<(Option<bool>, CcFlags)>,
}
impl Corner<'_> {
    fn blame(&self, why: &'static str, inputs: Inputs) {
        let (first, others) = self.unknown.get().unwrap_or((why, 0));
        self.unknown.set(Some((first, others | inputs)));
    }
}
impl Registers for Corner<'_> {
    fn reg(&self, r: u8) -> u32 {
        // An instruction may read what it has just written.
        if let Some(&(_, v)) = self.registers.iter().rev().find(|w| w.0 == r) {
            return v;
        }
        match self.values.registers[usize::from(r)] {
            Range(a, b) if a == b => a,
            Range(a, b) => {
                let mut ranged = self.ranged.borrow_mut();
                let at = ranged.iter().position(|v| *v == r).unwrap_or_else(|| {
                    ranged.push(r);
                    ranged.len() - 1
                });
                match self.high >> at.min(31) & 1 {
                    0 => a,
                    _ => b,
                }
            }
            Any(why, inputs) => {
                self.blame(why, inputs);
                0
            }
            Unset => {
                self.blame("range-unset", 0);
                0
            }
        }
    }
    fn set(&mut self, r: u8, v: u32) {
        if r != RZ {
            self.registers.push((r, v));
        }
    }
    fn pred(&self, p: Pred) -> bool {
        self.values.holds(p).unwrap_or_else(|| {
            self.blame("range-predicate", 0);
            false
        })
    }
    fn set_pred(&mut self, index: u8, v: bool) {
        if index != PT {
            self.predicates.push((index, v));
        }
    }
    fn carry(&self) -> Option<bool> {
        if self.values.carry.is_none() {
            self.blame("range-carry", 0);
        }
        Some(self.values.carry.unwrap_or_default())
    }
    fn cc(&self) -> Option<CcFlags> {
        if self.values.cc.is_none() {
            self.blame("range-flags", 0);
        }
        Some(self.values.cc.unwrap_or_default())
    }
    fn set_flags(&mut self, carry: Option<bool>, cc: CcFlags) {
        self.flags = Some((carry, cc));
    }
    fn export(&mut self, _: u16, _: u32) {}
}

/// Most registers of one instruction that differ between vertices.
const MAX_RANGED: usize = 4;

fn reason(instr: Instr) -> &'static str {
    match instr {
        Instr::Xmad { .. } => "range-multiply",
        Instr::Iadd { .. } | Instr::Iadd3 { .. } | Instr::Iadd32i { .. } | Instr::Iscadd { .. } => {
            "range-add"
        }
        Instr::Shift { .. } => "range-shift",
        Instr::Bfe { .. } | Instr::Bfi { .. } | Instr::Extend { .. } => "range-field",
        Instr::Lop { .. } | Instr::Lop32i { .. } | Instr::Lop3 { .. } => "range-logic",
        Instr::F2i { .. } => "range-to-integer",
        Instr::I2f { .. } => "range-to-float",
        Instr::Fadd { .. } | Instr::Fmul { .. } | Instr::Ffma { .. } => "range-float",
        Instr::LoadGlobal { .. } => "range-loaded",
        Instr::LoadConstant { .. } => "range-constant",
        Instr::VertexAttribute { .. } => "range-input",
        Instr::Sel { .. } | Instr::Imnmx { .. } => "range-select",
        _ => "range-other",
    }
}

/// How an instruction depends on the registers that have a range.
enum Shape {
    /// A sum: the results span this much if nothing wraps.
    Sum(u64),
    /// Rises or falls with each operand by itself.
    Monotone,
    Unknown,
}
fn shape(instr: Instr, v: &Values, env: &Sources<'_>) -> Shape {
    use Shape::{Monotone, Sum, Unknown};
    let bounds = |s: Source| match s {
        Source::Reg(r) => v.range(r),
        Source::Cbuf { bank, offset } => (env.constant)(bank, offset).map(|v| (v, v)),
        Source::Imm20(i) => Some(Source::imm_i32(i) as u32).map(|v| (v, v)),
    };
    let width = |s: Source| bounds(s).map(|(a, b)| u64::from(b - a));
    let single = |s: Source| bounds(s).filter(|(a, b)| a == b).map(|(a, _)| a);
    // The bits from this one on are the same in all values.
    let settled = |r: u8, bit: u32| {
        v.range(r)
            .is_some_and(|(a, b)| bit >= 32 || a >> bit == b >> bit)
    };
    // As floats these are neither negative nor infinite, and in order.
    let finite = |all: &[Source]| {
        all.iter().all(|&s| match s {
            // Only registers have a range, and a float immediate is above.
            Source::Imm20(i) => Source::imm_f32_bits(i) < 0x7f80_0000,
            s => bounds(s).is_some_and(|(_, b)| b < 0x7f80_0000),
        })
    };
    let when = |yes: bool| if yes { Monotone } else { Unknown };
    let sum = |parts: &[Option<u64>]| match parts.iter().copied().sum::<Option<u64>>() {
        Some(all) => Sum(all),
        None => Unknown,
    };
    match instr {
        Instr::Mov { lanes: 15, .. } | Instr::Sel { .. } => Monotone,
        Instr::Iadd {
            a, b, sat: false, ..
        } => sum(&[width(Source::Reg(a)), width(b)]),
        Instr::Iadd3 { a, b, c, form, .. } if form.whole() => {
            sum(&[width(Source::Reg(a)), width(b), width(Source::Reg(c))])
        }
        Instr::Iadd32i { a, .. } => sum(&[width(Source::Reg(a))]),
        Instr::Iscadd { a, b, shift, .. } if shift < 32 => {
            sum(&[width(Source::Reg(a)).map(|w| w << shift), width(b)])
        }
        Instr::Shift { a, b, left, .. } => match single(b) {
            Some(n) if left && n < 32 => sum(&[width(Source::Reg(a)).map(|w| w << n)]),
            Some(_) if !left => when(settled(a, 31)),
            _ => Unknown,
        },
        Instr::Bfe {
            a,
            b,
            reverse: false,
            ..
        } => match single(b) {
            // The field and its sign, which has to be the same everywhere.
            Some(control) => {
                let (from, count) = (control & 255, control >> 8 & 255);
                when(count != 0 && settled(a, from.saturating_add(count) - 1))
            }
            None => Unknown,
        },
        Instr::Extend {
            b: Source::Reg(b),
            width,
            shift,
            abs: false,
            neg: false,
            ..
        } if width != 0 => when(settled(b, u32::from(shift) + u32::from(width) - 1)),
        Instr::Imnmx { a, b, .. } => match (v.range(a), bounds(b)) {
            (Some(a), Some(b)) => when(a.1 < 1 << 31 && b.1 < 1 << 31),
            _ => Unknown,
        },
        Instr::Xmad {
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
            ..
        } => {
            // Halves that rise with the whole, without a sign.
            let half = |(lo, hi): (u32, u32), high: bool, signed: bool| {
                let parts = match high {
                    true => (lo >> 16, hi >> 16),
                    false if lo >> 16 == hi >> 16 => (lo & 0xffff, hi & 0xffff),
                    false => return None,
                };
                (!signed || parts.1 < 0x8000).then_some((u64::from(parts.0), u64::from(parts.1)))
            };
            let whole = match b {
                Source::Imm20(i) => Some((i & 0xffff, i & 0xffff)),
                b => bounds(b),
            };
            let parts = (|| {
                let x = half(v.range(a)?, high_a, sign_a)?;
                let y = half(whole?, high_b, sign_b)?;
                let product = (x.1 * y.1 - x.0 * y.0) << if psl { 16 } else { 0 };
                let fixed = whole.is_some_and(|(a, b)| a == b);
                let (lo, hi) = bounds(c)?;
                // Nothing but the whole addend keeps its width.
                let plain = match mode {
                    XmadMode::Full => true,
                    XmadMode::Bcc => fixed,
                    _ => lo == hi,
                };
                let all = product + u64::from(hi - lo);
                // The upper half is replaced, so the sum has to stay below.
                let below = || {
                    let addend = match mode {
                        XmadMode::Lo => hi & 0xffff,
                        XmadMode::Hi => hi >> 16,
                        _ => hi,
                    };
                    fixed && !psl && x.1 * y.1 + u64::from(addend) <= 0xffff
                };
                (plain && (!mrg || below())).then_some(all)
            })();
            sum(&[parts])
        }
        // Rounding keeps the order.
        Instr::F2i {
            b: b @ Source::Reg(_),
            neg: false,
            abs: false,
            narrow: false,
            ..
        } => when(finite(&[b])),
        Instr::I2f {
            b: Source::Reg(b),
            width,
            shift,
            neg: false,
            abs: false,
            ..
        } if width != 0 => when(settled(b, u32::from(shift) + u32::from(width) - 1)),
        Instr::Fadd {
            a,
            b,
            neg_a: false,
            neg_b: false,
            ..
        } => when(finite(&[Source::Reg(a), b])),
        Instr::Fmul { a, b, .. } => when(finite(&[Source::Reg(a), b])),
        _ => Unknown,
    }
}

/// `x & mask` is at most either of them, also for an unknown `x`.
fn masked(instr: Instr, v: &Values, env: &Sources<'_>) -> Option<(u8, Value)> {
    let (d, a, mask) = match instr {
        Instr::Lop32i {
            d,
            a,
            imm,
            op: 0,
            inv_a: false,
        } => (d, a, imm),
        Instr::Lop {
            predicate: None,
            d,
            a,
            b,
            op: 0,
            inv_a: false,
            inv_b: false,
        } => {
            let mask = match b {
                Source::Reg(r) => v.range(r).filter(|(a, b)| a == b)?.0,
                Source::Cbuf { bank, offset } => (env.constant)(bank, offset)?,
                Source::Imm20(i) => Source::imm_i32(i) as u32,
            };
            (d, a, mask)
        }
        _ => return None,
    };
    let (lo, hi) = v.range(a)?;
    let above = mask.trailing_ones();
    let value = match above == 32 || lo >> above == hi >> above {
        // All of it that changes is kept.
        true => Range(lo & mask, hi & mask),
        false => Range(0, hi.min(mask)),
    };
    (lo != hi).then_some((d, value))
}

/// Most words that a computed constant may be one of.
const MAX_WORDS: u32 = 1024;
/// A word of a bank whose place has a range: any of those it may be.
fn indexed(instr: Instr, v: &Values, env: &Sources<'_>) -> Option<(u8, Value)> {
    let Instr::LoadConstant {
        d,
        a,
        bank,
        offset,
        size: 4,
    } = instr
    else {
        return None;
    };
    let (lo, hi) = v.range(a).filter(|(a, b)| a != b)?;
    let place = |v: u32| v.checked_add_signed(offset.into());
    let (first, last) = (place(lo)?.next_multiple_of(4), place(hi)?);
    if last > 65532 || first > last || (last - first) / 4 >= MAX_WORDS {
        return None;
    }
    let mut all = Unset;
    for at in (first..=last).step_by(4) {
        let word = (env.constant)(bank, at)?;
        all = all.merge(Range(word, word));
    }
    Some((d, all))
}

struct Written {
    registers: Vec<(u8, Value)>,
    predicates: Vec<(u8, Option<bool>)>,
    flags: Option<(Option<bool>, Option<CcFlags>)>,
}
/// Registers that an instruction may write. None if it is not certain.
fn outputs(instr: Instr) -> Option<Vec<u8>> {
    let all = match instr {
        Instr::VertexAttribute { store: true, .. } => vec![],
        Instr::VertexAttribute { first, count, .. } => {
            (0..count.min(4)).map(|i| first.saturating_add(i)).collect()
        }
        _ => written(instr)?.to_vec(),
    };
    Some(all.into_iter().filter(|r| *r != RZ).collect())
}

/// Finds out what an instruction reads and writes.
#[derive(Default)]
struct Recorder {
    reads: RefCell<Vec<u8>>,
    /// A predicate or flags.
    decides: bool,
}
impl Registers for Recorder {
    fn reg(&self, r: u8) -> u32 {
        self.reads.borrow_mut().push(r);
        0
    }
    fn set(&mut self, _: u8, _: u32) {}
    fn pred(&self, _: Pred) -> bool {
        false
    }
    fn set_pred(&mut self, _: u8, _: bool) {
        self.decides = true;
    }
    fn carry(&self) -> Option<bool> {
        Some(false)
    }
    fn cc(&self) -> Option<CcFlags> {
        Some(CcFlags::default())
    }
    fn set_flags(&mut self, _: Option<bool>, _: CcFlags) {
        self.decides = true;
    }
    fn export(&mut self, _: u16, _: u32) {}
}

/// Which instructions of a program addresses come from. The others count as
/// having unknown results, so a mistake here can only make a range unknown.
/// Then the registers that each of them may write.
#[derive(Debug)]
pub struct Plan(Vec<bool>, Vec<Vec<u8>>);
impl Plan {
    pub fn new(listing: &Listing, cfg: &Cfg) -> Self {
        struct Facts {
            reads: Vec<u8>,
            writes: Vec<u8>,
            always: bool,
            certain: bool,
        }
        let env = Sources {
            constant: &|_, _| Some(0),
            global: &|_, _| Some([0; 16]),
            attribute: &|_| Some((0, 0)),
        };
        let facts: Vec<_> = (listing.instructions.iter())
            .map(|&(at, d)| {
                let mut s = Recorder::default();
                let done = step(at, d.instr, &env, &mut s).is_ok();
                let mut reads = s.reads.into_inner();
                // It may have read only the one that it chose.
                reads.extend(effects(d.instr).into_iter().flat_map(|e| e.1));
                if let Instr::LoadGlobal { a, .. } = d.instr {
                    reads.extend([a, a.saturating_add(1)]);
                }
                let writes = outputs(d.instr);
                let inert = matches!(d.instr, Instr::VertexAttribute { .. });
                Facts {
                    reads,
                    always: s.decides
                        || writes.is_none()
                        || !done && !inert && !only_registers(d.instr)
                        || matches!(d.instr, Instr::LoadGlobal { .. }),
                    writes: writes.unwrap_or_default(),
                    certain: d.guard.index == PT && !d.guard.negate,
                }
            })
            .collect();
        let mut keep = vec![false; facts.len()];
        let mut live = BTreeMap::<usize, [bool; 256]>::new();
        // Registers are only ever added, so this ends.
        loop {
            let mut changed = false;
            for (&start, block) in cfg.blocks.iter().rev() {
                let mut now = [false; 256];
                for next in cfg.successors(start) {
                    for (a, b) in now.iter_mut().zip(live.get(&next).unwrap_or(&[false; 256])) {
                        *a |= b;
                    }
                }
                for i in block.instructions.clone().rev() {
                    let f = &facts[i];
                    let wanted = f.writes.iter().any(|r| now[usize::from(*r)]);
                    if !(wanted || f.always) {
                        continue;
                    }
                    keep[i] = true;
                    if f.certain {
                        f.writes.iter().for_each(|r| now[usize::from(*r)] = false);
                    }
                    f.reads.iter().for_each(|r| now[usize::from(*r)] = true);
                }
                if live.get(&start) != Some(&now) {
                    live.insert(start, now);
                    changed = true;
                }
            }
            if !changed {
                let writes = facts.into_iter().map(|f| f.writes).collect();
                return Self(keep, writes);
            }
        }
    }
}

fn effect(at: usize, instr: Instr, env: &Sources<'_>, v: &Values, learn: bool) -> Written {
    let mut out = Written {
        registers: vec![],
        predicates: vec![],
        flags: None,
    };
    if let Instr::VertexAttribute {
        store,
        first,
        attr,
        count,
    } = instr
    {
        for i in 0..if store { 0 } else { u16::from(count.min(4)) } {
            let attr = attr.saturating_add(4 * i);
            let value = match (env.attribute)(attr).filter(|_| !learn || attr >= 0x280) {
                Some((a, b)) => Range(a, b),
                None => Any("range-input", input(attr)),
            };
            out.registers.push((first.saturating_add(i as u8), value));
        }
        return out;
    }
    if let Some(known) = masked(instr, v, env).or_else(|| indexed(instr, v, env)) {
        out.registers.push(known);
        return out;
    }
    let ranged = RefCell::default();
    let corner = |high| {
        let mut s = Corner {
            values: v,
            ranged: &ranged,
            high,
            unknown: Cell::new(None),
            registers: vec![],
            predicates: vec![],
            flags: None,
        };
        let done = step(at, instr, env, &mut s).is_ok();
        (done, s)
    };
    let (done, first) = corner(0);
    let used = ranged.borrow().len();
    let why = match (done, first.unknown.get()) {
        (_, Some(why)) => Some(why),
        (false, None) => Some((reason(instr), 0)),
        (true, None) => None,
    };
    if let Some((why, inputs)) = why {
        // It may have stopped before it wrote anything.
        let all = outputs(instr).unwrap_or_else(|| (0..RZ).collect());
        let all = all.into_iter().map(|r| (r, Any(why, inputs)));
        out.registers.extend(all);
        if !only_registers(instr) {
            out.predicates.extend((0..PT).map(|p| (p, None)));
            out.flags = Some((None, None));
        }
        return out;
    }
    if used == 0 {
        // Later ones win.
        let all = first.registers.iter().map(|&(r, v)| (r, Range(v, v)));
        out.registers.extend(all);
        let all = first.predicates.iter().map(|&(p, v)| (p, Some(v)));
        out.predicates.extend(all);
        out.flags = first.flags.map(|(carry, cc)| (carry, Some(cc)));
        return out;
    }
    let shape = match used <= MAX_RANGED {
        true => shape(instr, v, env),
        false => Shape::Unknown,
    };
    let mut ends: BTreeMap<u8, (u32, u32)> = BTreeMap::new();
    for &(r, v) in &first.registers {
        ends.insert(r, (v, v));
    }
    let mut same = !matches!(shape, Shape::Unknown);
    let mut carry = first.flags.and_then(|f| f.0);
    if same {
        for high in 1..1 << used {
            let (done, s) = corner(high);
            same &= done && s.unknown.get().is_none() && ranged.borrow().len() == used;
            for (r, v) in s.registers {
                let (a, b) = ends.entry(r).or_insert((v, v));
                (*a, *b) = ((*a).min(v), (*b).max(v));
            }
            carry = carry.filter(|c| s.flags.is_some_and(|f| f.0 == Some(*c)));
        }
    }
    if let Shape::Sum(width) = shape {
        // Half of all values or more could also be a sum that wrapped.
        let fits = |(a, b): &(u32, u32)| u64::from(b - a) == width;
        same &= width < 1 << 31 && !ends.is_empty() && ends.values().all(fits);
    }
    // A predicate may hold for some vertices only.
    out.predicates
        .extend(first.predicates.iter().map(|&(p, _)| (p, None)));
    out.flags = first.flags.map(|_| (carry.filter(|_| same), None));
    out.registers.extend(ends.into_iter().map(|(r, (a, b))| {
        let value = match same {
            true => Range(a, b),
            false => Any(reason(instr), 0),
        };
        (r, value)
    }));
    out
}
fn execute(
    at: usize,
    instr: Instr,
    guard: Option<bool>,
    env: &Sources<'_>,
    v: &mut Values,
    learn: bool,
) {
    if guard == Some(false) {
        return;
    }
    let out = effect(at, instr, env, v, learn);
    let old = guard.is_none().then(|| v.clone());
    for (r, value) in out.registers {
        if r != RZ {
            v.registers[usize::from(r)] = value;
        }
    }
    for (p, value) in out.predicates {
        if p != PT {
            v.predicates[usize::from(p)] = value;
        }
    }
    if let Some((carry, cc)) = out.flags {
        (v.carry, v.cc) = (carry, cc);
    }
    if let Some(old) = old {
        v.merge(&old);
    }
}

/// A program and what is known about a draw with it.
struct Walk<'a> {
    listing: &'a Listing,
    cfg: &'a Cfg,
    plan: &'a Plan,
    env: &'a Sources<'a>,
    learn: bool,
}
impl Walk<'_> {
    /// Goes through a block, with what is known before each instruction.
    fn block(&self, start: usize, v: &mut Values, mut each: impl FnMut(usize, Instr, &Values)) {
        for i in self.cfg.blocks[&start].instructions.clone() {
            let (at, d) = self.listing.instructions[i];
            let guard = v.holds(d.guard);
            if guard == Some(false) {
                continue;
            }
            if !self.plan.0[i] {
                for &r in &self.plan.1[i] {
                    v.registers[usize::from(r)] = Any("range-skipped", 0);
                }
                continue;
            }
            each(at, d.instr, v);
            execute(at, d.instr, guard, self.env, v, self.learn);
        }
    }
}

/// How often a block may find new values before they count as unknown.
const MAX_VISITS: u32 = 8;

/// A load and the registers of its address.
type Load = (usize, Instr, [Value; 2]);
/// Every load that a vertex may get to, by block.
fn explore(walk: &Walk<'_>) -> Option<BTreeMap<usize, Vec<Load>>> {
    let cfg = walk.cfg;
    let mut entry = BTreeMap::from([(cfg.entry(), Values::start())]);
    let mut visits = BTreeMap::<usize, u32>::new();
    let mut loads = BTreeMap::new();
    let mut work = vec![cfg.entry()];
    while let Some(start) = work.pop() {
        let block = &cfg.blocks[&start];
        let mut v = entry[&start].clone();
        let mut here = vec![];
        walk.block(start, &mut v, |at, instr, v| {
            if let Instr::LoadGlobal { a, .. } = instr {
                let pair = [a, a.saturating_add(1)];
                here.push((at, instr, pair.map(|r| v.registers[usize::from(r)])));
            }
        });
        // The last visit counts, as it knows of every way to get here.
        loads.insert(start, here);
        let next = match block.terminator {
            Terminator::Branch {
                guard,
                cc,
                taken,
                not_taken,
            } => {
                let passes = match v.cc {
                    _ if cc == crate::cfg::CC_ALWAYS => Some(true),
                    Some(flags) => branch_taken(start, cc, Some(flags)).ok(),
                    None => None,
                };
                match (v.holds(guard), passes) {
                    (Some(false), _) | (_, Some(false)) => vec![not_taken],
                    (Some(true), Some(true)) => vec![taken],
                    _ => vec![taken, not_taken],
                }
            }
            Terminator::ExitIf { guard, .. } if v.holds(guard) == Some(true) => vec![],
            Terminator::Indirect { .. } if !cfg.complete => return None,
            _ => cfg.successors(start),
        };
        for next in next {
            let Some(old) = entry.get(&next) else {
                entry.insert(next, v.clone());
                work.push(next);
                continue;
            };
            let mut merged = v.clone();
            merged.merge(old);
            if *old == merged {
                continue;
            }
            let visits = visits.entry(next).or_default();
            *visits += 1;
            if *visits > MAX_VISITS {
                for (new, old) in merged.registers.iter_mut().zip(old.registers) {
                    if let (true, Range(..)) = (*new != old, *new) {
                        *new = Any("range-loop", 0);
                    }
                }
            }
            entry.insert(next, merged);
            work.push(next);
        }
    }
    Some(loads)
}
/// Calls `found` with every load that may run and the registers of its address.
fn each_load(
    walk: &Walk<'_>,
    mut found: impl FnMut(usize, Instr, [Value; 2]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let all = explore(walk).ok_or("load-jump")?;
    (all.into_values().flatten()).try_for_each(|(at, instr, pair)| found(at, instr, pair))
}
/// The attributes that addresses of loads are made from.
pub fn needed(
    listing: &Listing,
    cfg: &Cfg,
    plan: &Plan,
    env: &Sources<'_>,
) -> Result<Inputs, &'static str> {
    let mut all = 0;
    let walk = Walk {
        listing,
        cfg,
        plan,
        env,
        learn: true,
    };
    each_load(&walk, |_, _, pair| {
        for v in pair {
            if let Any(_, inputs) = v {
                all |= inputs;
            }
        }
        Ok(())
    })?;
    Ok(all)
}
/// Bytes that a load from global memory reads.
pub fn load_size(kind: u8) -> Option<u64> {
    Some(match kind {
        0 | 1 => 1,
        2 | 3 => 2,
        4 => 4,
        5 => 8,
        6 | 7 => 16,
        _ => return None,
    })
}
/// For every load that a vertex may execute, the first address it can read and
/// the one behind the last. Fails with the reason if one has no limits.
pub fn windows(
    listing: &Listing,
    cfg: &Cfg,
    plan: &Plan,
    env: &Sources<'_>,
) -> Result<BTreeMap<usize, (u64, u64)>, &'static str> {
    let mut all = BTreeMap::new();
    let walk = Walk {
        listing,
        cfg,
        plan,
        env,
        learn: false,
    };
    each_load(&walk, |at, instr, pair| {
        let Instr::LoadGlobal {
            displacement, kind, ..
        } = instr
        else {
            return Ok(());
        };
        let size = load_size(kind).ok_or("range-kind")?;
        let [low, high] = pair.map(|v| match v {
            Range(a, b) => Ok((a, b)),
            Any(why, _) => Err(why),
            Unset => Err("range-unset"),
        });
        let (low, high) = (low?, high?);
        if high.0 != high.1 {
            return Err("range-high");
        }
        let place = |low: u32| {
            let base = u64::from(high.0) << 32 | u64::from(low);
            base.checked_add_signed(displacement.into())
        };
        // All are at a multiple of the size, or the program fails.
        let (start, end) = (place(low.0), place(low.1).and_then(|v| v.checked_add(size)));
        let found = (start.ok_or("range-edge")?, end.ok_or("range-edge")?);
        let known: &mut (u64, u64) = all.entry(at).or_insert(found);
        *known = (known.0.min(found.0), known.1.max(found.1));
        Ok(())
    })?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::tests::{One, Rng};
    use crate::cfg::build;
    use crate::exec::State;
    use crate::maxwell::Decoded;

    const ALWAYS: Pred = Pred {
        index: PT,
        negate: false,
    };
    const UNLESS_0: Pred = Pred {
        index: 0,
        negate: true,
    };

    /// A value between two others.
    fn between(rng: &mut Rng, (a, b): (u32, u32)) -> u32 {
        match rng.below(4) {
            0 => a,
            1 => b,
            _ => a + (u64::from(rng.next()) % (u64::from(b - a) + 1)) as u32,
        }
    }

    #[test]
    fn no_result_is_outside_its_range() {
        let env = One(3);
        let sources = Sources {
            constant: &|b, o| env.constant(b, o),
            global: &|a, n| env.global_load(a, n),
            attribute: &|_| None,
        };
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let (mut ranges, mut wide) = (0, BTreeMap::<&str, usize>::new());
        for _ in 0..120_000 {
            let instr = rng.instruction();
            let mut v = Values::start();
            v.carry = [None, Some(false), Some(true)][rng.below(3) as usize];
            for p in 0..7 {
                v.predicates[p] = [None, Some(false), Some(true)][rng.below(3) as usize];
            }
            for r in 0..8 {
                let a = match rng.below(3) {
                    0 => rng.below(70_000),
                    _ => rng.word(),
                };
                let width = [0, 1, 40, 5000, 1 << 20, u32::MAX][rng.below(6) as usize];
                v.registers[r] = Range(a, a.saturating_add(width));
            }
            let before = v.clone();
            execute(8, instr, Some(true), &sources, &mut v, false);
            for _ in 0..12 {
                let mut s = State::default();
                for r in 0..8 {
                    s.registers[r] = between(&mut rng, before.range(r as u8).unwrap());
                }
                for p in 0..7 {
                    s.predicates[p] = before.predicates[p].unwrap_or_else(|| rng.flag());
                }
                s.carry = before.carry.or_else(|| Some(rng.flag()));
                let inputs = s.clone();
                if step(8, instr, &env, &mut s).is_err() {
                    continue;
                }
                for r in 0..8 {
                    let got = s.registers[r];
                    if let Range(a, b) = v.registers[r] {
                        assert!(
                            (a..=b).contains(&got),
                            "{instr:?} r{r} {got:#x} {a:#x}..={b:#x} {:x?}",
                            &inputs.registers[..8]
                        );
                        ranges += 1;
                        if a != b && v.registers[r] != before.registers[r] {
                            *wide.entry(reason(instr)).or_default() += 1;
                        }
                    }
                }
                for p in 0..7 {
                    if let Some(known) = v.predicates[p] {
                        assert_eq!(s.predicates[p], known, "{instr:?} p{p}");
                    }
                }
                if let (Some(known), Some(got)) = (v.carry, s.carry) {
                    assert_eq!(got, known, "{instr:?} carry");
                }
            }
        }
        assert!(ranges > 100_000, "{ranges}");
        for name in [
            "range-add",
            "range-multiply",
            "range-shift",
            "range-field",
            "range-logic",
            "range-float",
            "range-to-integer",
            "range-to-float",
            "range-select",
        ] {
            assert!(wide.get(name).is_some_and(|n| *n > 20), "{name} {wide:?}");
        }
    }

    fn place(i: usize) -> usize {
        8 + i / 3 * 32 + i % 3 * 8
    }
    fn program(code: &[(Pred, Instr)]) -> (Listing, Cfg) {
        let listing = Listing {
            instructions: (code.iter().enumerate())
                .map(|(i, &(guard, instr))| (place(i), Decoded { guard, instr }))
                .collect(),
            ..Listing::default()
        };
        let cfg = build(&listing).unwrap();
        (listing, cfg)
    }
    fn input(first: u8, attr: u16) -> Instr {
        Instr::VertexAttribute {
            store: false,
            first,
            attr,
            count: 1,
        }
    }
    fn scaled(d: u8, a: u8, shift: u8) -> Instr {
        Instr::Shift {
            d,
            a,
            b: Source::Imm20(shift.into()),
            left: true,
            signed: false,
            wrap: false,
        }
    }
    fn load(d: u8, a: u8, kind: u8) -> Instr {
        Instr::LoadGlobal {
            d,
            a,
            displacement: 16,
            kind,
        }
    }
    fn constant(d: u8, offset: u32) -> (Pred, Instr) {
        let b = Source::Cbuf { bank: 0, offset };
        (ALWAYS, Instr::Mov { d, b, lanes: 15 })
    }
    fn plus(d: u8, a: u8, b: u8) -> (Pred, Instr) {
        (
            ALWAYS,
            Instr::Iscadd {
                d,
                a,
                b: Source::Reg(b),
                shift: 0,
                neg_a: false,
                neg_b: false,
                cc: false,
            },
        )
    }

    #[test]
    fn vertices_bound_the_memory_they_load() {
        let exit = (ALWAYS, Instr::Exit { cc: 15 });
        let code = [
            (ALWAYS, input(0, 0x2fc)),
            (ALWAYS, input(9, 0x90)),
            (ALWAYS, scaled(0, 0, 4)),
            constant(2, 0),
            constant(3, 4),
            plus(2, 0, 2),
            (ALWAYS, load(4, 2, 7)),
            (UNLESS_0, load(8, 2, 0)),
            exit,
        ];
        let (listing, cfg) = program(&code);
        let plan = Plan::new(&listing, &cfg);
        assert!(!plan.0[1] && plan.0[0] && plan.0[2]);
        let base = Cell::new(0x1000u32);
        let constant = |_, offset| Some(if offset == 0 { base.get() } else { 5 });
        let attribute = |attr| (attr == 0x2fc).then_some((3, 10));
        let sources = Sources {
            constant: &constant,
            global: &|_, _| None,
            attribute: &attribute,
        };
        let found = || windows(&listing, &cfg, &plan, &sources);
        let start = 0x5_0000_1040;
        let expected = BTreeMap::from([
            (place(6), (start, start + 128)),
            (place(7), (start, start + 113)),
        ]);
        assert_eq!(found(), Ok(expected));
        assert_eq!(needed(&listing, &cfg, &plan, &sources), Ok(0));
        // The sum wraps for some of them.
        base.set(0xffff_ff80);
        assert_eq!(found(), Err("range-add"));
    }

    #[test]
    fn only_inputs_of_addresses_are_needed() {
        let exit = (ALWAYS, Instr::Exit { cc: 15 });
        let code = [
            (ALWAYS, input(0, 0x94)),
            (ALWAYS, input(1, 0xa0)),
            constant(2, 0),
            constant(3, 4),
            plus(2, 1, 2),
            (ALWAYS, load(4, 2, 4)),
            plus(4, 4, 2),
            (
                ALWAYS,
                Instr::Mov {
                    d: 5,
                    b: Source::Reg(3),
                    lanes: 15,
                },
            ),
            (ALWAYS, load(6, 4, 4)),
            exit,
        ];
        let (listing, cfg) = program(&code);
        let plan = Plan::new(&listing, &cfg);
        let sources = Sources {
            constant: &|_, _| Some(0x100),
            global: &|_, _| Some([0; 16]),
            attribute: &|attr| (attr == 0xa0).then_some((0, 8)),
        };
        let all = needed(&listing, &cfg, &plan, &sources).unwrap();
        assert_eq!(attributes(all).collect::<Vec<_>>(), [0xa0]);
        // What is loaded from a place that differs could be anything.
        assert!(windows(&listing, &cfg, &plan, &sources).is_err());
    }

    #[test]
    fn a_loop_without_a_known_end_has_no_range() {
        let exit = (ALWAYS, Instr::Exit { cc: 15 });
        let code = [
            constant(2, 0),
            constant(3, 4),
            (
                ALWAYS,
                Instr::Iadd32i {
                    d: 2,
                    a: 2,
                    imm: 16,
                    neg_a: false,
                },
            ),
            (ALWAYS, load(4, 2, 4)),
            (
                UNLESS_0,
                Instr::Bra {
                    cc: 15,
                    offset: place(2) as i32 - place(4) as i32 - 8,
                },
            ),
            exit,
        ];
        let (listing, cfg) = program(&code);
        let plan = Plan::new(&listing, &cfg);
        let sources = Sources {
            constant: &|_, _| Some(0x100),
            global: &|_, _| Some([0; 16]),
            attribute: &|_| None,
        };
        assert_eq!(windows(&listing, &cfg, &plan, &sources), Err("range-loop"));
    }
    #[test]
    fn a_load_behind_two_ways_covers_both() {
        // The first way is over when the second changes what is known.
        let code = [
            constant(2, 0),
            constant(3, 4),
            (
                UNLESS_0,
                Instr::Bra {
                    cc: 15,
                    offset: place(4) as i32 - place(2) as i32 - 8,
                },
            ),
            constant(2, 8),
            (ALWAYS, load(4, 2, 4)),
            (ALWAYS, Instr::Exit { cc: 15 }),
        ];
        let (listing, cfg) = program(&code);
        let plan = Plan::new(&listing, &cfg);
        let sources = Sources {
            constant: &|_, offset| Some([0x100, 0, 0x900][offset as usize / 4]),
            global: &|_, _| None,
            attribute: &|_| None,
        };
        let expected = BTreeMap::from([(place(4), (0x110, 0x914))]);
        assert_eq!(windows(&listing, &cfg, &plan, &sources), Ok(expected));
    }
}
