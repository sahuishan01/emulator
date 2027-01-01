//! Control-flow graph of a decoded Maxwell program.
//!
//! Splits a [`Listing`] into basic blocks and resolves every terminator,
//! including SYNC and BRK, whose targets come from the control stack that SSY
//! and PBK push to. SYNC and BRK each leave through the innermost entry of
//! their own kind and drop everything pushed after it. The
//! stack depth and contents are tracked per block; a block reached with two
//! different stacks, a SYNC with an empty stack, or a branch outside the code
//! is an explicit error. Nothing here assigns semantics to ALU instructions.

use std::collections::{BTreeMap, BTreeSet};

use crate::maxwell::{Decoded, Instr, Listing, Pred, Source, RZ};

/// Maximum combined SSY / PBK nesting accepted.
pub const MAX_SSY_DEPTH: usize = 16;
/// Condition code "always" in branch / exit / sync encodings.
pub const CC_ALWAYS: u8 = 0xf;

/// A pushed control-stack entry with its resolved target offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    Sync(usize),
    Break(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// Falls into the next block (the next block starts at a leader).
    Fallthrough(usize),
    Jump(usize),
    /// Guarded branch: taken when `guard` holds and the condition codes pass
    /// test `cc`, which is [`CC_ALWAYS`] for most.
    Branch {
        guard: Pred,
        cc: u8,
        taken: usize,
        not_taken: usize,
    },
    Exit,
    /// Guarded EXIT: exits when `guard` holds, else continues.
    ExitIf {
        guard: Pred,
        not_taken: usize,
    },
    /// Taken when `guard` holds, to `base` plus the signed value of `register`.
    /// Its targets are only known while running; see [`Cfg::with_target`].
    Indirect {
        guard: Pred,
        register: u8,
        at: usize,
        base: i64,
        not_taken: Option<usize>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Byte offset of the first instruction.
    pub start: usize,
    /// Indices into `Listing::instructions` (terminator included).
    pub instructions: std::ops::Range<usize>,
    pub terminator: Terminator,
    /// Control stack on entry (innermost last).
    pub stack: Vec<Token>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CfgError {
    /// Execution reaches an undecodable word (unreached ones are ignored:
    /// the scan may run past the program into neighbouring data).
    Undecoded {
        offset: usize,
        word: u64,
    },
    EmptyProgram,
    /// Branch / SSY target not at a decoded instruction.
    BadTarget {
        at: usize,
        target: usize,
    },
    SyncWithoutSsy {
        at: usize,
    },
    BreakWithoutPbk {
        at: usize,
    },
    SsyTooDeep {
        at: usize,
    },
    /// Block reached with two different control stacks.
    StackMismatch {
        block: usize,
    },
    /// Condition-code-tested control flow is not modelled.
    ConditionCode {
        at: usize,
        cc: u8,
    },
    /// Execution runs past the last decoded instruction.
    FallsOffEnd {
        at: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cfg {
    /// Reachable blocks keyed by start offset (entry is the first key).
    pub blocks: BTreeMap<usize, Block>,
    /// Indirect transfers seen so far, as (branch, target) offsets.
    pub indirect: BTreeSet<(usize, usize)>,
    /// Those are all there can be; see [`Cfg::resolved`].
    pub complete: bool,
}

impl Cfg {
    pub fn entry(&self) -> usize {
        *self.blocks.keys().next().expect("non-empty")
    }
    /// The same program with one more observed indirect transfer. The target
    /// must satisfy every rule that applies to a direct branch.
    pub fn with_target(&self, listing: &Listing, at: usize, to: usize) -> Result<Self, CfgError> {
        let mut indirect = self.indirect.clone();
        indirect.insert((at, to));
        build_with(listing, indirect)
    }
    /// Known successors. Indirect branches list only observed targets.
    pub fn successors(&self, start: usize) -> Vec<usize> {
        match self.blocks[&start].terminator {
            Terminator::Fallthrough(n) | Terminator::Jump(n) => vec![n],
            Terminator::Branch {
                taken, not_taken, ..
            } => vec![taken, not_taken],
            Terminator::Exit => vec![],
            Terminator::ExitIf { not_taken, .. } => vec![not_taken],
            Terminator::Indirect { at, not_taken, .. } => self
                .indirect
                .iter()
                .filter(|(from, _)| *from == at)
                .map(|&(_, to)| to)
                .chain(not_taken)
                .collect(),
        }
    }
}

/// What last wrote a register, and the code before it. None unless that is
/// certain and it always happens.
fn writer(code: &[(usize, Decoded)], register: u8) -> Option<(&[(usize, Decoded)], Instr)> {
    if register == RZ {
        return None;
    }
    for (i, (_, d)) in code.iter().enumerate().rev() {
        if crate::pixel_store::written(d.instr)?.contains(&register) {
            return d.guard.is_always().then_some((&code[..i], d.instr));
        }
    }
    None
}

/// Offsets in a constant bank that an indirect branch chooses from.
struct JumpTable {
    /// Byte offset of the branch.
    at: usize,
    bank: u8,
    /// Of the first entry, in bytes.
    offset: u32,
    entries: u32,
    base: i64,
}
impl JumpTable {
    const MAX_ENTRIES: u32 = 256;
    /// The table of the indirect branch that ends this code.
    fn before(code: &[(usize, Decoded)], at: usize, base: i64) -> Option<Self> {
        let (branch, code) = code.split_last()?;
        let Instr::Brx { a: loaded, .. } = branch.1.instr else {
            return None;
        };
        let (code, load) = writer(code, loaded)?;
        let Instr::LoadConstant {
            d,
            a: scaled,
            bank,
            offset,
            size: 4,
        } = load
        else {
            return None;
        };
        let offset = u32::try_from(offset).ok().filter(|o| o % 4 == 0)?;
        let (code, scale) = writer(code, scaled)?;
        let Instr::Shift {
            d: shifted,
            a: index,
            b: Source::Imm20(2),
            left: true,
            ..
        } = scale
        else {
            return None;
        };
        let (_, clamp) = writer(code, index)?;
        let Instr::Imnmx {
            d: clamped,
            b: Source::Imm20(last),
            signed: false,
            pred,
            ..
        } = clamp
        else {
            return None;
        };
        let last = Source::imm_i32(last) as u32;
        let matches = (d, shifted, clamped) == (loaded, scaled, index)
            && ![d, shifted, clamped].contains(&RZ)
            // The smaller one, whatever the program did before.
            && pred.is_always()
            && last < JumpTable::MAX_ENTRIES;
        if !matches {
            return None;
        }
        Some(Self {
            at,
            bank,
            offset,
            entries: last + 1,
            base,
        })
    }
    /// Where the branch goes for an entry of the table.
    fn target(&self, entry: u32) -> Option<usize> {
        let address = self.base + i64::from(entry as i32);
        landing(address).filter(|_| address % 8 == 0)
    }
}
impl Cfg {
    /// The table of every indirect branch reached so far, from what wrote its
    /// register in the same block: an index no larger than some constant, scaled to words
    /// and loaded. None if any branch gets its target in another way.
    fn jump_tables(&self, listing: &Listing) -> Result<Vec<JumpTable>, String> {
        let mut tables = vec![];
        for block in self.blocks.values() {
            let Terminator::Indirect { at, base, .. } = block.terminator else {
                continue;
            };
            let code = listing.instructions.get(block.instructions.clone());
            let code = code.ok_or("block")?;
            let Some(table) = JumpTable::before(code, at, base) else {
                let last = &code[code.len().saturating_sub(5)..];
                let kinds: Vec<_> = last.iter().map(|(_, d)| kind(&d.instr)).collect();
                return Err(format!("shape-{}", kinds.join("-")));
            };
            tables.push(table);
        }
        Ok(tables)
    }
    /// The same program with every target its indirect branches can have, as
    /// long as `read` finds the same words in the constant banks. Otherwise
    /// what is in the way: they are not known to come from tables, or a table
    /// cannot be read or has an entry the program may not go to.
    pub fn resolved(
        &self,
        listing: &Listing,
        read: &mut dyn FnMut(u8, u32) -> Option<u32>,
    ) -> Result<Self, String> {
        let mut graph = self.clone();
        // Blocks behind one table can lead to the next.
        loop {
            let mut indirect = graph.indirect.clone();
            for table in graph.jump_tables(listing)? {
                for i in 0..table.entries {
                    let offset = table.offset.checked_add(4 * i).ok_or("offset")?;
                    let entry = read(table.bank, offset).ok_or("read")?;
                    let target = table.target(entry).ok_or("target")?;
                    indirect.insert((table.at, target));
                }
            }
            if indirect == graph.indirect {
                graph.complete = true;
                return Ok(graph);
            }
            graph = build_with(listing, indirect).map_err(|e| format!("graph-{}", kind(&e)))?;
        }
    }
    /// Whether it has indirect branches that can be reached.
    pub fn branches_indirectly(&self) -> bool {
        (self.blocks.values()).any(|b| matches!(b.terminator, Terminator::Indirect { .. }))
    }
}

/// The name of a variant, without what it holds.
fn kind(value: &impl std::fmt::Debug) -> String {
    let text = format!("{value:?}");
    let word = text.chars().take_while(|c| c.is_alphanumeric());
    word.collect::<String>().to_lowercase()
}

/// Branch target: relative to the next instruction. A target at a bundle
/// start (the control word) executes the bundle's first instruction.
fn target(at: usize, offset: i32) -> Option<usize> {
    landing(at as i64 + 8 + i64::from(offset))
}
pub(crate) fn landing(address: i64) -> Option<usize> {
    let t: usize = address.try_into().ok()?;
    Some(if t % 32 == 0 { t + 8 } else { t })
}

/// Build the graph of blocks reachable from the first instruction.
pub fn build(listing: &Listing) -> Result<Cfg, CfgError> {
    build_with(listing, BTreeSet::new())
}

/// Whether a mask is zero is certain, but not which sign it counts as. No
/// program that sets condition codes by one may test for signs.
fn signless(listing: &Listing, blocks: &BTreeMap<usize, Block>) -> Result<(), CfgError> {
    let code = || {
        blocks
            .values()
            .flat_map(|b| &listing.instructions[b.instructions.clone()])
    };
    let mask = |i: &Instr| {
        matches!(
            i,
            Instr::Fset {
                cc: true,
                float_result: false,
                ..
            }
        )
    };
    if !code().any(|(_, d)| mask(&d.instr)) {
        return Ok(());
    }
    for (at, d) in code() {
        if let Instr::Csetp { test: cc, .. } | Instr::Bra { cc, .. } = d.instr {
            // Never, equal, not equal, the same or not a number, and always.
            if !matches!(cc, 0 | 2 | 5 | 10 | 13 | CC_ALWAYS) {
                return Err(CfgError::ConditionCode { at: *at, cc });
            }
        }
    }
    Ok(())
}

fn build_with(listing: &Listing, indirect: BTreeSet<(usize, usize)>) -> Result<Cfg, CfgError> {
    let code = &listing.instructions;
    if code.is_empty() {
        return Err(CfgError::EmptyProgram);
    }
    let index: BTreeMap<usize, usize> =
        code.iter().enumerate().map(|(i, (o, _))| (*o, i)).collect();
    let resolve = |at: usize, offset: i32| -> Result<usize, CfgError> {
        let t = target(at, offset).ok_or(CfgError::BadTarget { at, target: 0 })?;
        index
            .get(&t)
            .copied()
            .ok_or(CfgError::BadTarget { at, target: t })
    };
    // Leaders: entry, targets, and the instruction after any control transfer.
    let mut leaders = BTreeSet::from([0usize]);
    for &(at, target) in &indirect {
        let found = index.get(&target);
        leaders.insert(*found.ok_or(CfgError::BadTarget { at, target })?);
    }
    for (i, (at, d)) in code.iter().enumerate() {
        let transfer = match d.instr {
            Instr::Bra { offset, .. } => {
                // Unreachable padding may contain a spurious branch. A
                // reachable transfer still resolves strictly during traversal.
                if let Ok(i) = resolve(*at, offset) {
                    leaders.insert(i);
                }
                true
            }
            Instr::Ssy { offset } | Instr::Pbk { offset } => {
                // Unreachable padding may contain a spurious branch. A
                // reachable transfer still resolves strictly during traversal.
                if let Ok(i) = resolve(*at, offset) {
                    leaders.insert(i);
                }
                false
            }
            Instr::Exit { .. } | Instr::Sync { .. } | Instr::Brk { .. } | Instr::Brx { .. } => true,
            _ => false,
        };
        if transfer && i + 1 < code.len() {
            leaders.insert(i + 1);
        }
    }
    let leader_list: Vec<usize> = leaders.iter().copied().collect();
    let block_end = |first: usize| -> usize {
        leader_list
            .iter()
            .copied()
            .find(|&l| l > first)
            .unwrap_or(code.len())
    };

    let mut blocks = BTreeMap::new();
    let mut work: Vec<(usize, Vec<Token>)> = vec![(0, Vec::new())];
    while let Some((first, stack)) = work.pop() {
        let start = code[first].0;
        if let Some(existing) = blocks.get(&start) {
            let existing: &Block = existing;
            if existing.stack != stack {
                return Err(CfgError::StackMismatch { block: start });
            }
            continue;
        }
        let end = block_end(first);
        let mut inner = stack.clone();
        // Pushes take effect inside the block.
        for (at, d) in &code[first..end] {
            let (offset, token): (i32, fn(usize) -> Token) = match d.instr {
                Instr::Ssy { offset } => (offset, Token::Sync),
                Instr::Pbk { offset } => (offset, Token::Break),
                _ => continue,
            };
            if inner.len() >= MAX_SSY_DEPTH {
                return Err(CfgError::SsyTooDeep { at: *at });
            }
            inner.push(token(code[resolve(*at, offset)?].0));
        }
        // Undecodable words inside the block or in the gap it falls into.
        // A gap after a transfer belongs only to its fallthrough path.
        // An unconditional jump or exit never executes that padding.
        let last = code[end - 1].1;
        let terminates = last.guard.is_always()
            && matches!(
                last.instr,
                Instr::Bra { .. }
                    | Instr::Brx { .. }
                    | Instr::Exit { .. }
                    | Instr::Sync { .. }
                    | Instr::Brk { .. }
            );
        let reach_end = if end < code.len() && !terminates {
            code[end].0
        } else {
            code[end - 1].0 + 8
        };
        if let Some(&offset) = listing
            .undecoded_offsets
            .iter()
            .find(|&&o| (first == 0 || o >= start) && o < reach_end)
        {
            let word = listing
                .undecoded_examples
                .iter()
                .find(|(o, _)| *o == offset)
                .map_or(0, |(_, w)| *w);
            return Err(CfgError::Undecoded { offset, word });
        }
        let (at, last): (usize, Decoded) = code[end - 1];
        let next = |inner: &Vec<Token>| -> Result<(usize, Vec<Token>), CfgError> {
            if end < code.len() {
                Ok((end, inner.clone()))
            } else {
                Err(CfgError::FallsOffEnd { at })
            }
        };
        let off = |i: usize| code[i].0;
        let mut successors: Vec<(usize, Vec<Token>)> = Vec::new();
        if let Instr::Brx { cc, .. } | Instr::Exit { cc } | Instr::Sync { cc } | Instr::Brk { cc } =
            last.instr
        {
            if cc != CC_ALWAYS {
                return Err(CfgError::ConditionCode { at, cc });
            }
        }
        let terminator = match last.instr {
            Instr::Bra { offset, cc } => {
                if cc > CC_ALWAYS {
                    return Err(CfgError::ConditionCode { at, cc });
                }
                let t = resolve(at, offset)?;
                if last.guard.is_always() && cc == CC_ALWAYS {
                    successors.push((t, inner.clone()));
                    Terminator::Jump(off(t))
                } else {
                    let n = next(&inner)?;
                    let not_taken = off(n.0);
                    successors.push((t, inner.clone()));
                    successors.push(n);
                    Terminator::Branch {
                        guard: last.guard,
                        cc,
                        taken: off(t),
                        not_taken,
                    }
                }
            }
            Instr::Brx { a, offset, .. } => {
                for (_, to) in indirect.iter().filter(|(from, _)| *from == at) {
                    successors.push((index[to], inner.clone()));
                }
                let not_taken = if last.guard.is_always() {
                    None
                } else {
                    let n = next(&inner)?;
                    let start = off(n.0);
                    successors.push(n);
                    Some(start)
                };
                Terminator::Indirect {
                    guard: last.guard,
                    register: a,
                    at,
                    base: at as i64 + 8 + i64::from(offset),
                    not_taken,
                }
            }
            Instr::Exit { .. } => {
                if last.guard.is_always() {
                    Terminator::Exit
                } else {
                    let n = next(&inner)?;
                    let not_taken = off(n.0);
                    successors.push(n);
                    Terminator::ExitIf {
                        guard: last.guard,
                        not_taken,
                    }
                }
            }
            Instr::Sync { .. } | Instr::Brk { .. } => {
                let brk = matches!(last.instr, Instr::Brk { .. });
                let (depth, t) = inner
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(i, token)| match *token {
                        Token::Sync(t) if !brk => Some((i, t)),
                        Token::Break(t) if brk => Some((i, t)),
                        _ => None,
                    })
                    .ok_or(if brk {
                        CfgError::BreakWithoutPbk { at }
                    } else {
                        CfgError::SyncWithoutSsy { at }
                    })?;
                let popped = inner[..depth].to_vec();
                let t_index = index[&t];
                if last.guard.is_always() {
                    successors.push((t_index, popped));
                    Terminator::Jump(t)
                } else {
                    let n = next(&inner)?;
                    let not_taken = off(n.0);
                    successors.push((t_index, popped));
                    successors.push(n);
                    Terminator::Branch {
                        guard: last.guard,
                        cc: CC_ALWAYS,
                        taken: t,
                        not_taken,
                    }
                }
            }
            _ => {
                let n = next(&inner)?;
                let t = off(n.0);
                successors.push(n);
                Terminator::Fallthrough(t)
            }
        };
        blocks.insert(
            start,
            Block {
                start,
                instructions: first..end,
                terminator,
                stack,
            },
        );
        work.extend(successors);
    }
    signless(listing, &blocks)?;
    let complete = !(blocks.values()).any(|b| matches!(b.terminator, Terminator::Indirect { .. }));
    Ok(Cfg {
        blocks,
        indirect,
        complete,
    })
}
