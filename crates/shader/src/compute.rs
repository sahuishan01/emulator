//! Compute programs: the instructions only they use, and their execution.
//!
//! A thread group runs as warps of 32 lanes, because programs can see the
//! width: votes return one bit per lane, and shuffles name a lane. Lanes that
//! wait at the lowest block run first, which joins them again after branches.
//! Warps run one after the other, so every atomic operation is indivisible.
//! A program that needs warps to wait for each other fails explicitly.
//!
//! Graphics programs are never decoded with [`decode`], so nothing here can
//! reach executors that have no meaning for it.

use crate::cfg::{Cfg, CfgError, Terminator};
use crate::exec::{branch_taken, step, CcFlags, Environment, ExecError, Registers, State};
use crate::maxwell::{self, Decoded, Instr, Listing, Pred, Source, RZ};

/// Lanes of one warp.
pub const WARP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOp {
    Add,
    Min,
    Max,
    Increment,
    Decrement,
    And,
    Or,
    Xor,
    Exchange,
}

/// Part of a register that a video instruction reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Byte(u8),
    Half(u8),
    Word,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoteOp {
    All,
    Any,
    Equal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `d = (a << shift) + b`. With `cc` it also sets the condition codes.
    ScaledAdd {
        d: u8,
        a: u8,
        b: Source,
        shift: u8,
        neg_a: bool,
        neg_b: bool,
        cc: bool,
    },
    Add3 {
        d: u8,
        a: u8,
        b: Source,
        c: u8,
        neg: [bool; 3],
    },
    /// Position of the highest set bit, or of the highest bit that differs
    /// from the sign. All ones without such a bit.
    HighestBit {
        d: u8,
        b: Source,
        invert: bool,
        signed: bool,
        /// Count from the top instead.
        from_top: bool,
    },
    CountOnes {
        d: u8,
        b: Source,
        invert: bool,
    },
    /// The larger or smaller of `a` and `b`, and then of that and `c`.
    MinMax3 {
        d: u8,
        a: u8,
        part_a: Part,
        signed_a: bool,
        /// A register, or a constant that is already extended.
        b: Result<u8, i32>,
        part_b: Part,
        signed_b: bool,
        c: u8,
        first_max: bool,
        second_max: bool,
        signed: bool,
    },
    Vote {
        d: u8,
        p: u8,
        source: Pred,
        op: VoteOp,
    },
    StoreGlobal {
        value: u8,
        a: u8,
        displacement: i32,
        kind: u8,
    },
    /// Global memory. `d` receives what was there before.
    Atomic {
        d: u8,
        a: u8,
        displacement: i32,
        value: u8,
        op: AtomicOp,
        wide: bool,
        signed: bool,
    },
}

fn field(word: u64, at: u32, width: u32) -> u64 {
    word >> at & ((1 << width) - 1)
}
fn bit(word: u64, at: u32) -> bool {
    word >> at & 1 != 0
}
fn signed_field(word: u64, at: u32, width: u32) -> i32 {
    ((field(word, at, width) as u32) << (32 - width)) as i32 >> (32 - width)
}
/// Element type of an atomic operation as (64 bits, signed).
fn atomic_type(code: u64) -> Option<(bool, bool)> {
    Some(match code {
        0 => (false, false),
        1 => (false, true),
        2 => (true, false),
        5 => (true, true),
        _ => return None,
    })
}
fn atomic_op(code: u64) -> Option<AtomicOp> {
    use AtomicOp::*;
    [Add, Min, Max, Increment, Decrement, And, Or, Xor, Exchange]
        .get(code as usize)
        .copied()
}
fn part(code: u64) -> Option<Part> {
    Some(match code {
        0..=3 => Part::Byte(code as u8),
        4 | 5 => Part::Half(code as u8 - 4),
        6 => Part::Word,
        _ => return None,
    })
}

/// The second operand of an ALU word in one of its three usual forms, for a
/// family that has its register form at `base` (0x5cxx) and its constant
/// buffer and immediate forms at the given places.
fn second(word: u64, mask: u16, forms: [u16; 3]) -> Option<Source> {
    let top = (word >> 48) as u16;
    if top & mask == forms[0] {
        Some(Source::Reg(field(word, 20, 8) as u8))
    } else if top & mask == forms[1] {
        Some(Source::Cbuf {
            bank: field(word, 34, 5) as u8,
            offset: field(word, 20, 14) as u32 * 4,
        })
    } else if top & mask & 0xfeff == forms[2] {
        Some(Source::Imm20(
            field(word, 20, 19) as u32 | (field(word, 56, 1) as u32) << 19,
        ))
    } else {
        None
    }
}

fn operation(word: u64) -> Option<Op> {
    let top = (word >> 48) as u16;
    let (d, a) = (field(word, 0, 8) as u8, field(word, 8, 8) as u8);
    let cc = bit(word, 47);
    if let Some(b) = second(word, 0xfff8, [0x5c18, 0x4c18, 0x3818]) {
        let clean = field(word, 44, 3) == 0 && !bit(word, 50);
        let (neg_a, neg_b) = (bit(word, 49), bit(word, 48));
        return (cc && clean && !(neg_a && neg_b)).then_some(Op::ScaledAdd {
            d,
            a,
            b,
            shift: field(word, 39, 5) as u8,
            neg_a,
            neg_b,
            cc,
        });
    }
    // The predicate is a second result, which no known program takes.
    if let Some(b) = second(word, 0xfff8, [0x5bd0, 0x4bd0, 0x36d0]) {
        let plain = field(word, 48, 3) == 7 && !cc && !bit(word, 46) && !bit(word, 44);
        return plain.then_some(Op::ScaledAdd {
            d,
            a,
            b,
            shift: field(word, 39, 5) as u8,
            neg_a: bit(word, 45),
            neg_b: false,
            cc: false,
        });
    }
    if let Some(b) = second(word, 0xfff0, [0x5cc0, 0x4cc0, 0x38c0]) {
        // Halves and shifts exist for registers only, where they stay refused.
        let plain = !cc && !bit(word, 48) && (top >> 8 != 0x5c || field(word, 31, 8) == 0);
        return plain.then_some(Op::Add3 {
            d,
            a,
            b,
            c: field(word, 39, 8) as u8,
            neg: [bit(word, 51), bit(word, 50), bit(word, 49)],
        });
    }
    if let Some(b) = second(word, 0xfff8, [0x5c30, 0x4c30, 0x3830]) {
        return (!cc).then_some(Op::HighestBit {
            d,
            b,
            invert: bit(word, 40),
            signed: bit(word, 48),
            from_top: bit(word, 41),
        });
    }
    if let Some(b) = second(word, 0xfff8, [0x5c08, 0x4c08, 0x3808]) {
        return (!cc).then_some(Op::CountOnes {
            d,
            b,
            invert: bit(word, 40),
        });
    }
    if top & 0xfe00 == 0x3a00 {
        let second_max = match field(word, 51, 3) {
            5 => false,
            6 => true,
            _ => return None,
        };
        // Neither saturation nor condition codes.
        if cc || bit(word, 55) {
            return None;
        }
        let signed_b = bit(word, 49);
        let (b, part_b) = if bit(word, 50) {
            (Ok(field(word, 20, 8) as u8), part(field(word, 28, 3))?)
        } else {
            let raw = field(word, 20, 16) as u16;
            let value = if signed_b {
                i32::from(raw as i16)
            } else {
                i32::from(raw)
            };
            (Err(value), Part::Word)
        };
        return Some(Op::MinMax3 {
            d,
            a,
            part_a: part(field(word, 36, 3))?,
            signed_a: bit(word, 48),
            b,
            part_b,
            signed_b,
            c: field(word, 39, 8) as u8,
            first_max: bit(word, 56),
            second_max,
            signed: bit(word, 54),
        });
    }
    if top & 0xfff8 == 0x50d8 {
        let op = match field(word, 48, 2) {
            0 => VoteOp::All,
            1 => VoteOp::Any,
            2 => VoteOp::Equal,
            _ => return None,
        };
        return Some(Op::Vote {
            d,
            p: field(word, 45, 3) as u8,
            source: Pred {
                index: field(word, 39, 3) as u8,
                negate: bit(word, 42),
            },
            op,
        });
    }
    // Global memory with 64-bit addresses. The cache policy has no meaning.
    if top & 0xfff8 == 0xeed8 && bit(word, 45) && !bit(word, 44) && top & 7 != 7 {
        return Some(Op::StoreGlobal {
            value: d,
            a,
            displacement: signed_field(word, 20, 24),
            kind: (top & 7) as u8,
        });
    }
    if top & 0xfff8 == 0xebf8 && bit(word, 48) {
        let (wide, signed) = atomic_type(field(word, 20, 3))?;
        return Some(Op::Atomic {
            d: RZ,
            a,
            displacement: signed_field(word, 28, 20),
            value: d,
            op: atomic_op(field(word, 23, 3))?,
            wide,
            signed,
        });
    }
    if top & 0xff00 == 0xed00 && bit(word, 48) {
        let (wide, signed) = atomic_type(field(word, 49, 3))?;
        return Some(Op::Atomic {
            d,
            a,
            displacement: signed_field(word, 28, 20),
            value: field(word, 20, 8) as u8,
            op: atomic_op(field(word, 52, 4))?,
            wide,
            signed,
        });
    }
    None
}

/// Decode one word of a compute program.
pub fn decode(word: u64) -> Option<Decoded> {
    match operation(word) {
        Some(op) => Some(Decoded {
            guard: Pred {
                index: field(word, 16, 3) as u8,
                negate: bit(word, 19),
            },
            instr: Instr::Compute(op),
        }),
        None => maxwell::decode_word(word),
    }
}

/// A decoded program. Targets of indirect branches are added as they are met.
#[derive(Clone, Debug)]
pub struct Program {
    listing: Listing,
    cfg: Cfg,
}
impl Program {
    pub fn new(code: &[u8]) -> Result<Self, CfgError> {
        let listing = maxwell::list_with(code, decode);
        let cfg = crate::cfg::build(&listing)?;
        Ok(Self { listing, cfg })
    }
    pub fn listing(&self) -> &Listing {
        &self.listing
    }
    /// Bytes from the start of the code to the end of the last instruction
    /// that any thread can reach. None if only running it can tell.
    pub fn reach(&self) -> Option<usize> {
        if self.cfg.branches_indirectly() {
            return None;
        }
        let last = self.cfg.blocks.values().map(|b| b.instructions.end).max()?;
        Some(self.listing.instructions.get(last.checked_sub(1)?)?.0 + 8)
    }
}

/// Where a thread group is in its grid, and how large it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub at: [u32; 3],
    pub size: [u32; 3],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Program(CfgError),
    Execution(ExecError),
}
impl From<ExecError> for Failure {
    fn from(error: ExecError) -> Self {
        Self::Execution(error)
    }
}

/// Run every thread of one group. Each instruction of a lane takes one from
/// `remaining`, whose end is an error.
pub fn run_group(
    program: &mut Program,
    env: &dyn Environment,
    group: Group,
    remaining: &mut usize,
) -> Result<(), Failure> {
    let [x, y, z] = group.size.map(u64::from);
    let threads = x * y * z;
    let mut first = 0;
    while first < threads {
        let count = (threads - first).min(WARP as u64) as usize;
        run_warp(program, env, group, first, count, remaining)?;
        first += count as u64;
    }
    Ok(())
}

struct Lane {
    state: State,
    /// Start of the block it waits at. None once it has ended.
    block: Option<usize>,
    thread: [u32; 3],
}

fn run_warp(
    program: &mut Program,
    env: &dyn Environment,
    group: Group,
    first: u64,
    count: usize,
    remaining: &mut usize,
) -> Result<(), Failure> {
    let [x, y, _] = group.size.map(u64::from);
    let entry = program.cfg.entry();
    let mut lanes: Vec<Lane> = (first..first + count as u64)
        .map(|n| Lane {
            state: State::default(),
            block: Some(entry),
            thread: [n % x, n / x % y, n / (x * y)].map(|v| v as u32),
        })
        .collect();
    while let Some(start) = lanes.iter().filter_map(|l| l.block).min() {
        let active: Vec<usize> = (0..count)
            .filter(|&i| lanes[i].block == Some(start))
            .collect();
        let block = &program.cfg.blocks[&start];
        for &(at, decoded) in &program.listing.instructions[block.instructions.clone()] {
            *remaining = remaining
                .checked_sub(active.len())
                .ok_or(ExecError::StepBudget)?;
            let mask = active
                .iter()
                .filter(|&&i| Registers::pred(&lanes[i].state, decoded.guard))
                .fold(0u32, |mask, i| mask | 1 << i);
            let mut running = (0..count).filter(|i| mask >> i & 1 != 0);
            match decoded.instr {
                Instr::Compute(Op::Vote { d, p, source, op }) => {
                    let running: Vec<usize> = running.collect();
                    let ballot = running
                        .iter()
                        .filter(|&&i| Registers::pred(&lanes[i].state, source))
                        .fold(0u32, |bits, i| bits | 1 << i);
                    let votes = ballot.count_ones() as usize;
                    let result = match op {
                        VoteOp::All => votes == running.len(),
                        VoteOp::Any => votes != 0,
                        VoteOp::Equal => votes == 0 || votes == running.len(),
                    };
                    for i in running {
                        lanes[i].state.set(d, ballot);
                        lanes[i].state.set_pred(p, result);
                    }
                }
                instr @ Instr::Shfl {
                    d,
                    a,
                    lane,
                    limit: Source::Imm20(limit @ 0..=31),
                    mode: 0,
                    p,
                } => {
                    let fail = ExecError::Unsupported { at, instr };
                    // All lanes read before any of them writes.
                    let mut results = Vec::with_capacity(count);
                    for i in running {
                        let from = match lane {
                            Source::Imm20(n) => n,
                            Source::Reg(r) => Registers::reg(&lanes[i].state, r),
                            Source::Cbuf { .. } => return Err(fail.into()),
                        } & 31;
                        let valid = from <= limit;
                        let from = if valid { from as usize } else { i };
                        let from = lanes.get(from).ok_or_else(|| fail.clone())?;
                        results.push((i, Registers::reg(&from.state, a), valid));
                    }
                    for (i, value, valid) in results {
                        lanes[i].state.set(d, value);
                        lanes[i].state.set_pred(p, valid);
                    }
                }
                instr @ Instr::S2r { d, register } => {
                    for i in running {
                        let below = (1u32 << i) - 1;
                        let value = match register {
                            0 => i as u32,
                            0x21..=0x23 => lanes[i].thread[usize::from(register - 0x21)],
                            0x25..=0x27 => group.at[usize::from(register - 0x25)],
                            0x38 => 1 << i,
                            0x39 => below,
                            0x3a => below | 1 << i,
                            0x3b => !(below | 1 << i),
                            0x3c => !below,
                            _ => return Err(ExecError::Unsupported { at, instr }.into()),
                        };
                        lanes[i].state.set(d, value);
                    }
                }
                Instr::Compute(op) => {
                    running.try_for_each(|i| lane_step(at, op, env, &mut lanes[i].state))?
                }
                instr => running.try_for_each(|i| step(at, instr, env, &mut lanes[i].state))?,
            }
        }
        let terminator = block.terminator;
        for i in active {
            let state = &lanes[i].state;
            let holds = |guard: Pred| Registers::pred(state, guard);
            lanes[i].block = match terminator {
                Terminator::Fallthrough(n) | Terminator::Jump(n) => Some(n),
                Terminator::Branch {
                    guard,
                    cc,
                    taken,
                    not_taken,
                } => Some(
                    if holds(guard) && branch_taken(start, cc, Registers::cc(state))? {
                        taken
                    } else {
                        not_taken
                    },
                ),
                Terminator::Exit => None,
                Terminator::ExitIf { guard, not_taken } => (!holds(guard)).then_some(not_taken),
                Terminator::Indirect {
                    guard,
                    register,
                    at,
                    base,
                    not_taken,
                } => match not_taken {
                    Some(next) if !holds(guard) => Some(next),
                    _ => {
                        let fail = ExecError::IndirectTarget { at };
                        let address = base + i64::from(Registers::reg(state, register) as i32);
                        if address % 8 != 0 {
                            return Err(fail.into());
                        }
                        let target = crate::cfg::landing(address).ok_or(fail)?;
                        if !program.cfg.indirect.contains(&(at, target)) {
                            program.cfg = program
                                .cfg
                                .with_target(&program.listing, at, target)
                                .map_err(Failure::Program)?;
                        }
                        Some(target)
                    }
                },
            };
        }
    }
    Ok(())
}

/// Address from a register pair, if the access is aligned.
fn address(s: &State, a: u8, displacement: i32, size: usize) -> Option<u64> {
    if a >= 254 || a % 2 != 0 {
        return None;
    }
    let base = u64::from(Registers::reg(s, a)) | u64::from(Registers::reg(s, a + 1)) << 32;
    base.checked_add_signed(displacement.into())
        .filter(|address| address % size as u64 == 0)
}
/// Whether `words` registers from `r` on are a valid group. RZ stands for zeros.
fn aligned(r: u8, words: u8) -> bool {
    r == RZ || (r % words == 0 && r <= RZ - words)
}
fn read_part(value: u32, part: Part, signed: bool) -> i64 {
    let (value, width) = match part {
        Part::Byte(n) => (value >> (8 * n), 8),
        Part::Half(n) => (value >> (16 * n), 16),
        Part::Word => (value, 32),
    };
    let top = value << (32 - width);
    if signed {
        i64::from(top as i32 >> (32 - width))
    } else {
        i64::from(top >> (32 - width))
    }
}
fn combine(op: AtomicOp, old: u64, new: u64, wide: bool, signed: bool) -> u64 {
    // Signed values order like unsigned ones with the sign bit flipped.
    let flip = match (signed, wide) {
        (false, _) => 0,
        (true, false) => 1 << 31,
        (true, true) => 1 << 63,
    };
    let result = match op {
        AtomicOp::Add => old.wrapping_add(new),
        AtomicOp::Min if (new ^ flip) < (old ^ flip) => new,
        AtomicOp::Max if (new ^ flip) > (old ^ flip) => new,
        AtomicOp::Min | AtomicOp::Max => old,
        AtomicOp::Increment if old >= new => 0,
        AtomicOp::Increment => old + 1,
        AtomicOp::Decrement if old == 0 || old > new => new,
        AtomicOp::Decrement => old - 1,
        AtomicOp::And => old & new,
        AtomicOp::Or => old | new,
        AtomicOp::Xor => old ^ new,
        AtomicOp::Exchange => new,
    };
    if wide {
        result
    } else {
        u64::from(result as u32)
    }
}

/// Execute an operation that concerns one lane only.
fn lane_step(at: usize, op: Op, env: &dyn Environment, s: &mut State) -> Result<(), ExecError> {
    let fail = ExecError::Unsupported {
        at,
        instr: Instr::Compute(op),
    };
    let reg = |s: &State, r: u8| Registers::reg(s, r);
    let operand = |s: &State, source: Source| match source {
        Source::Reg(r) => Ok(reg(s, r)),
        Source::Imm20(i) => Ok(Source::imm_i32(i) as u32),
        Source::Cbuf { bank, offset } => {
            env.constant(bank, offset)
                .ok_or(ExecError::Constant { at, bank, offset })
        }
    };
    match op {
        Op::ScaledAdd {
            d,
            a,
            b,
            shift,
            neg_a,
            neg_b,
            cc,
        } => {
            let (x, y) = (reg(s, a) << shift, operand(s, b)?);
            let x = if neg_a { !x } else { x };
            let y = if neg_b { !y } else { y };
            let sum = u64::from(x) + u64::from(y) + u64::from(neg_a) + u64::from(neg_b);
            let v = sum as u32;
            s.set(d, v);
            if cc {
                let flags = CcFlags {
                    zf: v == 0,
                    sf: (v as i32) < 0,
                    cf: sum >> 32 != 0,
                    of: (!(x ^ y) & (x ^ v)) >> 31 != 0,
                };
                s.set_flags(Some(flags.cf), flags);
            }
        }
        Op::Add3 { d, a, b, c, neg } => {
            let terms = [reg(s, a), operand(s, b)?, reg(s, c)];
            let sum = terms.iter().zip(neg).fold(0u32, |sum, (&v, neg)| {
                sum.wrapping_add(if neg { v.wrapping_neg() } else { v })
            });
            s.set(d, sum);
        }
        Op::HighestBit {
            d,
            b,
            invert,
            signed,
            from_top,
        } => {
            let v = operand(s, b)?;
            let v = if invert { !v } else { v };
            let v = if signed && (v as i32) < 0 { !v } else { v };
            let zeros = v.leading_zeros();
            let found = match (zeros, from_top) {
                (32, _) => u32::MAX,
                (zeros, true) => zeros,
                (zeros, false) => 31 - zeros,
            };
            s.set(d, found);
        }
        Op::CountOnes { d, b, invert } => {
            let v = operand(s, b)?;
            s.set(d, if invert { !v } else { v }.count_ones());
        }
        Op::MinMax3 {
            d,
            a,
            part_a,
            signed_a,
            b,
            part_b,
            signed_b,
            c,
            first_max,
            second_max,
            signed,
        } => {
            let x = read_part(reg(s, a), part_a, signed_a);
            let y = match b {
                Ok(r) => read_part(reg(s, r), part_b, signed_b),
                Err(value) => value.into(),
            };
            let first = if first_max { x.max(y) } else { x.min(y) } as u32;
            let first = read_part(first, Part::Word, signed);
            let z = read_part(reg(s, c), Part::Word, signed);
            let v = if second_max {
                first.max(z)
            } else {
                first.min(z)
            };
            s.set(d, v as u32);
        }
        Op::StoreGlobal {
            value,
            a,
            displacement,
            kind,
        } => {
            let size = [1, 1, 2, 2, 4, 8, 16][usize::from(kind)];
            let words = (size as u8 / 4).max(1);
            let address = address(s, a, displacement, size).ok_or(fail.clone())?;
            if !aligned(value, words) {
                return Err(fail);
            }
            let mut bytes = [0; 16];
            for i in (0..words).filter(|_| value != RZ) {
                let at = usize::from(i) * 4;
                bytes[at..at + 4].copy_from_slice(&reg(s, value + i).to_le_bytes());
            }
            if !env.global_store(address, &bytes[..size]) {
                return Err(fail);
            }
        }
        Op::Atomic {
            d,
            a,
            displacement,
            value,
            op,
            wide,
            signed,
        } => {
            let (size, words) = if wide { (8, 2) } else { (4, 1) };
            let address = address(s, a, displacement, size).ok_or(fail.clone())?;
            if !aligned(value, words) || !aligned(d, words) {
                return Err(fail);
            }
            let high = |s: &State| if value == RZ { 0 } else { reg(s, value + 1) };
            let mut new = u64::from(reg(s, value));
            if wide {
                new |= u64::from(high(s)) << 32;
            }
            let bytes = env.global_load(address, size).ok_or(fail.clone())?;
            let mut old = u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
            if !wide {
                old = u64::from(old as u32);
            }
            let result = combine(op, old, new, wide, signed).to_le_bytes();
            if !env.global_store(address, &result[..size]) {
                return Err(fail);
            }
            s.set(d, old as u32);
            if wide && d != RZ {
                s.set(d + 1, (old >> 32) as u32);
            }
        }
        Op::Vote { .. } => return Err(fail),
    }
    Ok(())
}
