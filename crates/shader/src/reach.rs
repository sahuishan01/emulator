//! Which instructions a program can execute with given constants.
//!
//! A forward analysis over the control-flow graph. A register, a predicate or
//! the flags either have one value whatever the invocation, computed by the
//! instruction definitions of [`crate::exec`], or are unknown. Only a branch
//! whose condition is known leaves out a side. Everything an invocation may
//! differ in counts as unknown, and so does what a register holds at first, so
//! no instruction that can run is ever left out.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use crate::cfg::{Cfg, Terminator};
use crate::exec::{branch_taken, step, CcFlags, Environment, Registers};
use crate::maxwell::{Instr, Listing, Pred, PT, RZ};
use crate::pixel_store::written;

type Flags = (Option<bool>, Option<CcFlags>);

#[derive(Clone, PartialEq)]
struct Values {
    registers: [Option<u32>; 256],
    predicates: [Option<bool>; 8],
    flags: Option<Flags>,
}
impl Values {
    fn unknown() -> Self {
        let mut all = Self {
            registers: [None; 256],
            predicates: [None; 8],
            flags: None,
        };
        all.registers[usize::from(RZ)] = Some(0);
        all.predicates[usize::from(PT)] = Some(true);
        all
    }
    fn holds(&self, p: Pred) -> Option<bool> {
        self.predicates[usize::from(p.index)].map(|v| v != p.negate)
    }
    fn merge(&mut self, other: &Self) {
        for (a, b) in self.registers.iter_mut().zip(other.registers) {
            *a = a.filter(|_| *a == b);
        }
        for (a, b) in self.predicates.iter_mut().zip(other.predicates) {
            *a = a.filter(|_| *a == b);
        }
        self.flags = self.flags.filter(|_| self.flags == other.flags);
    }
}

/// Runs one instruction and records whether it read anything unknown.
struct Tracked {
    values: Values,
    guessed: Cell<bool>,
    registers: Vec<u8>,
    predicates: Vec<u8>,
    flags: bool,
}
impl Tracked {
    fn new(values: Values, guessed: bool) -> Self {
        Self {
            values,
            guessed: Cell::new(guessed),
            registers: vec![],
            predicates: vec![],
            flags: false,
        }
    }
    fn known<T: Default>(&self, value: Option<T>) -> T {
        value.unwrap_or_else(|| {
            self.guessed.set(true);
            T::default()
        })
    }
}
impl Registers for Tracked {
    fn reg(&self, r: u8) -> u32 {
        self.known(self.values.registers[usize::from(r)])
    }
    fn set(&mut self, r: u8, v: u32) {
        if r != RZ {
            self.values.registers[usize::from(r)] = Some(v);
            self.registers.push(r);
        }
    }
    fn pred(&self, p: Pred) -> bool {
        self.known(self.values.holds(p))
    }
    fn set_pred(&mut self, index: u8, v: bool) {
        if index != PT {
            self.values.predicates[usize::from(index)] = Some(v);
            self.predicates.push(index);
        }
    }
    fn carry(&self) -> Option<bool> {
        self.known(self.values.flags).0
    }
    fn cc(&self) -> Option<CcFlags> {
        self.known(self.values.flags).1
    }
    fn set_flags(&mut self, carry: Option<bool>, cc: CcFlags) {
        self.values.flags = Some((carry, Some(cc)));
        self.flags = true;
    }
    fn export(&mut self, _: u16, _: u32) {}
}

type Constant<'a> = &'a dyn Fn(u8, u32) -> Option<u32>;
type Global<'a> = &'a dyn Fn(u64, usize) -> Option<[u8; 16]>;
/// Has nothing but the constants and maybe global memory, so that all else
/// fails to execute.
struct Constants<'a>(Constant<'a>, Option<Global<'a>>);
impl Environment for Constants<'_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.0)(bank, offset)
    }
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        self.1?(address, size)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
    }
}

/// Never change a predicate or the flags, also where they cannot execute here.
pub(crate) fn only_registers(instr: Instr) -> bool {
    matches!(
        instr,
        Instr::Texs { .. }
            | Instr::Tex { .. }
            | Instr::Tlds2d { .. }
            | Instr::TldsArray { .. }
            | Instr::Tld4 { .. }
            | Instr::Tld4s { .. }
            | Instr::TextureSize { .. }
            | Instr::Ipa { .. }
            | Instr::Kill
            | Instr::SurfaceStore { .. }
            | Instr::LoadGlobal { .. }
            | Instr::LoadConstant { .. }
    )
}

fn execute(at: usize, instr: Instr, guard: Option<bool>, env: &Constants<'_>, v: &mut Values) {
    if guard == Some(false) {
        return;
    }
    let mut s = Tracked::new(v.clone(), guard.is_none());
    let done = step(at, instr, env, &mut s).is_ok();
    if done && !s.guessed.get() {
        *v = s.values;
        return;
    }
    if !done {
        // It may have stopped before it wrote anything.
        match written(instr) {
            Some(all) => s.registers.extend(all),
            None => s.registers.extend(0..RZ),
        }
        if !only_registers(instr) {
            s.predicates.extend(0..PT);
            s.flags = true;
        }
    }
    for r in s.registers.into_iter().filter(|&r| r != RZ) {
        v.registers[usize::from(r)] = None;
    }
    for p in s.predicates {
        v.predicates[usize::from(p)] = None;
    }
    if s.flags {
        v.flags = None;
    }
}

/// Offsets of all instructions that an invocation may execute. None if a
/// computed jump could go anywhere.
pub fn reachable(
    listing: &Listing,
    cfg: &Cfg,
    constant: &dyn Fn(u8, u32) -> Option<u32>,
) -> Option<BTreeSet<usize>> {
    explore(listing, cfg, &Constants(constant, None), &BTreeSet::new()).map(|found| found.reached)
}
/// Whether an invocation may finish without any of the instructions at these
/// offsets. False if a computed jump could go anywhere.
pub fn avoidable(
    listing: &Listing,
    cfg: &Cfg,
    constant: &dyn Fn(u8, u32) -> Option<u32>,
    instructions: &BTreeSet<usize>,
) -> bool {
    explore(listing, cfg, &Constants(constant, None), instructions).is_some_and(|found| found.ends)
}
/// What every load from global memory that an invocation may execute puts into
/// its registers. Fails unless that is the same for all invocations.
pub fn loads(
    listing: &Listing,
    cfg: &Cfg,
    constant: &dyn Fn(u8, u32) -> Option<u32>,
    global: &dyn Fn(u64, usize) -> Option<[u8; 16]>,
) -> Result<BTreeMap<usize, [u32; 4]>, &'static str> {
    let env = Constants(constant, Some(global));
    let found = explore(listing, cfg, &env, &BTreeSet::new()).ok_or("load-jump")?;
    let mut all = BTreeMap::new();
    for (start, mut v) in found.entry {
        let block = &cfg.blocks[&start];
        for &(at, d) in &listing.instructions[block.instructions.clone()] {
            let guard = v.holds(d.guard);
            if matches!(d.instr, Instr::LoadGlobal { .. }) && guard != Some(false) {
                // Whether it runs may be unknown, but not what it would do.
                let mut s = Tracked::new(v.clone(), false);
                let done = step(at, d.instr, &env, &mut s).is_ok();
                if s.guessed.get() {
                    return Err("load-address");
                }
                if !done {
                    return Err("load-memory");
                }
                let mut words = [0; 4];
                // Nothing is recorded for a register that stays zero.
                for (word, r) in words.iter_mut().zip(written(d.instr).ok_or("load-form")?) {
                    *word = s.values.registers[usize::from(r)].ok_or("load-form")?;
                }
                all.insert(at, words);
            }
            execute(at, d.instr, guard, &env, &mut v);
        }
    }
    Ok(all)
}
/// Which level of its texture an instruction reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    Fetched(u32),
    /// Before the limits of the sampler.
    Sampled(f32),
}
/// The level that every one of these instructions reads if an invocation may
/// execute it. None if one of them takes another for some invocations, or
/// chooses it in another way.
pub fn levels(
    listing: &Listing,
    cfg: &Cfg,
    constant: &dyn Fn(u8, u32) -> Option<u32>,
    reads: &BTreeSet<usize>,
) -> Option<Vec<Level>> {
    let env = Constants(constant, None);
    let found = explore(listing, cfg, &env, &BTreeSet::new())?;
    let mut all = vec![];
    for (start, mut v) in found.entry {
        for &(at, d) in &listing.instructions[cfg.blocks[&start].instructions.clone()] {
            let guard = v.holds(d.guard);
            if reads.contains(&at) && guard != Some(false) {
                let register = |r: u8| v.registers[usize::from(r)];
                all.push(match d.instr {
                    Instr::Tlds2d {
                        explicit: false, ..
                    } => Level::Fetched(0),
                    Instr::Tlds2d { b, .. } => Level::Fetched(register(b)?),
                    Instr::Texs { kind: 2, .. } => Level::Sampled(0.),
                    Instr::Texs { kind: 3, b, .. } => Level::Sampled(f32::from_bits(register(b)?)),
                    _ => return None,
                });
            }
            execute(at, d.instr, guard, &env, &mut v);
        }
    }
    Some(all)
}
struct Explored {
    reached: BTreeSet<usize>,
    /// Whether one of the paths ends.
    ends: bool,
    /// What is known at the start of every block on these paths.
    entry: BTreeMap<usize, Values>,
}
/// Everything on paths that do not certainly execute one of `avoided`.
fn explore(
    listing: &Listing,
    cfg: &Cfg,
    env: &Constants<'_>,
    avoided: &BTreeSet<usize>,
) -> Option<Explored> {
    let mut ends = false;
    let mut entry = BTreeMap::from([(cfg.entry(), Values::unknown())]);
    let mut work = vec![cfg.entry()];
    let mut reached = BTreeSet::new();
    // Values are only ever lost, so this ends.
    'paths: while let Some(start) = work.pop() {
        let block = &cfg.blocks[&start];
        let mut v = entry[&start].clone();
        for &(at, d) in &listing.instructions[block.instructions.clone()] {
            let guard = v.holds(d.guard);
            if guard == Some(true) && avoided.contains(&at) {
                continue 'paths;
            }
            if guard != Some(false) {
                reached.insert(at);
            }
            execute(at, d.instr, guard, env, &mut v);
        }
        ends |= match block.terminator {
            Terminator::Exit => true,
            Terminator::ExitIf { guard, .. } => v.holds(guard) != Some(false),
            _ => false,
        };
        let next = match block.terminator {
            Terminator::Branch {
                guard,
                cc,
                taken,
                not_taken,
            } => {
                let passes = match v.flags {
                    _ if cc == crate::cfg::CC_ALWAYS => Some(true),
                    Some((_, flags)) => branch_taken(start, cc, flags).ok(),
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
            let mut merged = v.clone();
            let old = entry.get(&next);
            if let Some(old) = old {
                merged.merge(old);
            }
            if old != Some(&merged) {
                entry.insert(next, merged);
                work.push(next);
            }
        }
    }
    Some(Explored {
        reached,
        ends,
        entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg::build;
    use crate::maxwell::{Decoded, Source};

    const ALWAYS: Pred = Pred {
        index: PT,
        negate: false,
    };
    const P0: Pred = Pred {
        index: 0,
        negate: false,
    };
    const EXIT: Instr = Instr::Exit { cc: 15 };
    const SETTING: Source = Source::Cbuf { bank: 1, offset: 8 };
    fn mov(d: u8, b: Source) -> Instr {
        Instr::Mov { d, b, lanes: 15 }
    }
    /// P0 = register `a` is not zero.
    fn nonzero(a: u8) -> Instr {
        Instr::Isetp {
            p: 0,
            q: PT,
            a,
            b: Source::Reg(RZ),
            signed: false,
            cmp: 5,
            bop: 0,
            c: ALWAYS,
        }
    }
    /// Instructions as (guard, instruction), and where a branch goes to.
    fn reached(code: &[(Pred, Instr)], setting: Option<u32>) -> Vec<usize> {
        explored(code, setting, &[]).0
    }
    fn explored(
        code: &[(Pred, Instr)],
        setting: Option<u32>,
        avoided: &[usize],
    ) -> (Vec<usize>, bool) {
        let place = |i: usize| 8 + i / 3 * 32 + i % 3 * 8;
        let instructions = (code.iter().enumerate())
            .map(|(i, &(guard, instr))| {
                let instr = match instr {
                    Instr::Bra { cc, offset } => Instr::Bra {
                        cc,
                        offset: place(offset as usize) as i32 - place(i) as i32 - 8,
                    },
                    other => other,
                };
                (place(i), Decoded { guard, instr })
            })
            .collect();
        let listing = Listing {
            instructions,
            ..Listing::default()
        };
        let cfg = build(&listing).unwrap();
        let constant = |bank, offset| setting.filter(|_| (bank, offset) == (1, 8));
        let found = reachable(&listing, &cfg, &constant).unwrap();
        let avoided = avoided.iter().map(|&i| place(i)).collect();
        (
            (0..code.len())
                .filter(|&i| found.contains(&place(i)))
                .collect(),
            avoidable(&listing, &cfg, &constant, &avoided),
        )
    }
    #[test]
    fn loads_follow_pointers_that_only_constants_decide() {
        let load = |d, a, kind| Instr::LoadGlobal {
            d,
            a,
            displacement: 16,
            kind,
        };
        let run = |code: &[(Pred, Instr)], setting: Option<u32>| {
            let place = |i: usize| 8 + i / 3 * 32 + i % 3 * 8;
            let instructions = (code.iter().enumerate())
                .map(|(i, &(guard, instr))| (place(i), Decoded { guard, instr }))
                .collect();
            let listing = Listing {
                instructions,
                ..Listing::default()
            };
            let cfg = build(&listing).unwrap();
            let constant = |_, _| setting;
            // A pointer at 0x110, and bytes at 0x210.
            let global = |address, size| match (address, size) {
                (0x110, 8) => {
                    let mut out = [0; 16];
                    out[1] = 2;
                    Some(out)
                }
                (0x210, 1) => Some([0x85; 16]),
                _ => None,
            };
            let found = loads(&listing, &cfg, &constant, &global)?;
            Ok::<_, &str>(
                (0..code.len())
                    .filter_map(|i| Some((i, *found.get(&place(i))?)))
                    .collect::<Vec<_>>(),
            )
        };
        let mut code = [
            (ALWAYS, mov(2, SETTING)),
            (ALWAYS, mov(3, Source::Reg(RZ))),
            (ALWAYS, load(4, 2, 5)),
            (P0, load(6, 4, 1)),
            (ALWAYS, EXIT),
        ];
        let expected = vec![(2, [0x200, 0, 0, 0]), (3, [0xffff_ff85, 0, 0, 0])];
        assert_eq!(run(&code, Some(0x100)), Ok(expected));
        assert_eq!(run(&code, None), Err("load-address"));
        assert_eq!(run(&code, Some(0x108)), Err("load-memory"));
        // The pointer may have been replaced.
        code[2].0 = P0;
        assert_eq!(run(&code, Some(0x100)), Err("load-address"));
        // Not executed, whatever its address is.
        code[2].0 = ALWAYS;
        code[3].0 = Pred {
            index: PT,
            negate: true,
        };
        let run = run(&code, Some(0x100)).unwrap();
        assert_eq!(run, [(2, [0x200, 0, 0, 0])]);
    }
    fn to(target: i32) -> Instr {
        Instr::Bra {
            cc: 15,
            offset: target,
        }
    }

    #[test]
    fn a_constant_decides_a_branch_only_if_it_is_known() {
        let code = [
            (ALWAYS, mov(0, SETTING)),
            (ALWAYS, nonzero(0)),
            (P0, to(5)),
            (ALWAYS, mov(1, Source::Imm20(1))),
            (ALWAYS, EXIT),
            (ALWAYS, mov(1, Source::Imm20(2))),
            (ALWAYS, EXIT),
        ];
        assert_eq!(reached(&code, Some(0)), [0, 1, 3, 4]);
        assert_eq!(reached(&code, Some(7)), [0, 1, 2, 5, 6]);
        assert_eq!(reached(&code, None), [0, 1, 2, 3, 4, 5, 6]);
    }
    #[test]
    fn a_path_can_avoid_what_only_one_side_of_a_branch_does() {
        let code = [
            (ALWAYS, mov(0, SETTING)),
            (ALWAYS, nonzero(0)),
            (P0, to(5)),
            (ALWAYS, mov(1, Source::Imm20(1))),
            (ALWAYS, EXIT),
            (P0, mov(1, Source::Imm20(2))),
            (ALWAYS, EXIT),
        ];
        let avoidable = |setting, avoided: &[usize]| explored(&code, setting, avoided).1;
        assert!(avoidable(None, &[3]) && avoidable(None, &[5]));
        assert!(!avoidable(None, &[1]) && !avoidable(None, &[3, 6]));
        // A constant can leave only the other side.
        assert!(!avoidable(Some(0), &[3]) && avoidable(Some(7), &[3]));
        assert!(avoidable(Some(0), &[5]));
        // Under a guard nobody knows it may not happen.
        assert!(avoidable(None, &[3, 5]));
    }
    #[test]
    fn a_guard_that_fails_leaves_out_one_instruction() {
        let code = [
            (ALWAYS, mov(0, SETTING)),
            (ALWAYS, nonzero(0)),
            (P0, mov(1, Source::Imm20(1))),
            (ALWAYS, EXIT),
        ];
        assert_eq!(reached(&code, Some(0)), [0, 1, 3]);
        assert_eq!(reached(&code, Some(1)), [0, 1, 2, 3]);
        assert_eq!(reached(&code, None), [0, 1, 2, 3]);
    }
    #[test]
    fn nothing_follows_an_exit_that_is_certain() {
        let code = [
            (ALWAYS, mov(0, SETTING)),
            (ALWAYS, nonzero(0)),
            (P0, EXIT),
            (ALWAYS, mov(1, Source::Imm20(1))),
            (ALWAYS, EXIT),
        ];
        assert_eq!(reached(&code, Some(1)), [0, 1, 2]);
        assert_eq!(reached(&code, Some(0)), [0, 1, 3, 4]);
        assert_eq!(reached(&code, None), [0, 1, 2, 3, 4]);
    }
    #[test]
    fn a_level_is_known_if_constants_decide_it() {
        let fetch = |explicit, b| Instr::Tlds2d {
            explicit,
            aoffi: false,
            d0: 0,
            d1: 2,
            a: 4,
            b,
            handle: 8,
            mask: 4,
        };
        let read = |code: &[(Pred, Instr)], setting: Option<u32>, reads: &[usize]| {
            let place = |i: usize| 8 + i / 3 * 32 + i % 3 * 8;
            let listing = Listing {
                instructions: (code.iter().enumerate())
                    .map(|(i, &(guard, instr))| (place(i), Decoded { guard, instr }))
                    .collect(),
                ..Listing::default()
            };
            let cfg = build(&listing).unwrap();
            let reads = reads.iter().map(|&i| place(i)).collect();
            levels(&listing, &cfg, &|_, _| setting, &reads)
        };
        let code = [
            (ALWAYS, mov(8, SETTING)),
            (ALWAYS, fetch(true, 8)),
            (ALWAYS, fetch(false, 9)),
            (ALWAYS, fetch(true, 9)),
            (ALWAYS, EXIT),
        ];
        assert_eq!(read(&code, Some(3), &[1]), Some(vec![Level::Fetched(3)]));
        let both = vec![Level::Fetched(3), Level::Fetched(0)];
        assert_eq!(read(&code, Some(3), &[1, 2]), Some(both));
        assert_eq!(read(&code, None, &[1]), None);
        // From a register nobody set, also if only some invocations do it.
        assert_eq!(read(&code, Some(3), &[1, 3]), None);
        let mut code = code;
        code[3].0 = P0;
        assert_eq!(read(&code, Some(3), &[1, 3]), None);
        // Nobody executes it.
        code[3].0 = Pred {
            index: PT,
            negate: true,
        };
        assert_eq!(read(&code, Some(3), &[1, 3]), Some(vec![Level::Fetched(3)]));
    }
    /// The first pass alone would skip what the second one runs.
    #[test]
    fn a_loop_forgets_what_its_passes_change() {
        let code = [
            (ALWAYS, mov(0, Source::Reg(RZ))),
            (ALWAYS, nonzero(0)),
            (P0, mov(1, Source::Imm20(1))),
            (ALWAYS, mov(0, Source::Imm20(1))),
            // From a register nobody set.
            (ALWAYS, nonzero(9)),
            (P0, to(1)),
            (ALWAYS, EXIT),
        ];
        assert_eq!(reached(&code, None), [0, 1, 2, 3, 4, 5, 6]);
    }
    /// A write that may not happen makes the register unknown.
    #[test]
    fn unknown_guards_make_results_unknown() {
        let code = [
            (ALWAYS, mov(0, Source::Reg(RZ))),
            (ALWAYS, nonzero(9)),
            (P0, mov(0, Source::Imm20(1))),
            (ALWAYS, nonzero(0)),
            (P0, mov(1, Source::Imm20(1))),
            (ALWAYS, EXIT),
        ];
        assert_eq!(reached(&code, None), [0, 1, 2, 3, 4, 5]);
    }
}
