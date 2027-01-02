//! Conservative register liveness for fragment inputs. Only pure scalar
//! instructions with known register effects can eliminate a dependency.
use crate::{
    cfg::{Cfg, Terminator},
    maxwell::{Instr, Listing, Source, RZ},
    sph::FragmentOutputs,
};
use std::collections::{BTreeMap, BTreeSet};

/// Return instruction offsets of dead IPA reads, or None if the analysis
/// cannot prove safety within its budget. No changes to guest code or CFG.
pub fn dead_interpolants(
    listing: &Listing,
    cfg: &Cfg,
    outputs: &FragmentOutputs,
) -> Option<BTreeSet<usize>> {
    let mut exit = [false; 256];
    for r in outputs
        .colors
        .iter()
        .map(|c| c.register)
        .chain(outputs.depth)
        .chain(outputs.sample_mask)
    {
        exit[usize::from(r)] = true;
    }
    let mut entry = BTreeMap::<usize, [bool; 256]>::new();
    let mut budget = 1_000_000usize;
    loop {
        let mut dead = BTreeSet::new();
        let mut changed = false;
        for (&start, block) in cfg.blocks.iter().rev() {
            let mut live = match block.terminator {
                Terminator::Exit | Terminator::ExitIf { .. } => exit,
                _ => [false; 256],
            };
            for succ in cfg.successors(start) {
                if let Some(next) = entry.get(&succ) {
                    for (bit, &used) in live.iter_mut().zip(next) {
                        *bit |= used;
                    }
                }
            }
            for (at, op) in listing.instructions[block.instructions.clone()]
                .iter()
                .rev()
            {
                budget = budget.checked_sub(1)?;
                if let Instr::Tex { a, b, .. } | Instr::Texs { a, b, kind: 13, .. } = op.instr {
                    for r in [
                        a,
                        a.saturating_add(1),
                        a.saturating_add(2),
                        b,
                        b.saturating_add(1),
                        b.saturating_add(2),
                    ] {
                        live[r as usize] = true;
                    }
                    continue;
                }
                let (dst, reads) = effects(op.instr)?;
                // Elide only validated direct pixel coordinates.
                if matches!(
                    op.instr,
                    Instr::Ipa {
                        attr: 0x70 | 0x74 | 0x78 | 0x7c,
                        mode: 0..=1,
                        sample: 0,
                        ..
                    }
                ) && (dst == RZ || !live[dst as usize])
                {
                    dead.insert(*at);
                }
                if dst != RZ && op.guard.is_always() {
                    live[dst as usize] = false;
                }
                // Even an unused arithmetic result must still execute. Never
                // omit an input needed by an instruction left in the listing.
                for r in reads {
                    if r != RZ {
                        live[r as usize] = true;
                    }
                }
            }
            if entry.insert(start, live) != Some(live) {
                changed = true;
            }
        }
        if !changed {
            return Some(dead);
        }
    }
}

/// Neighbours' registers that only take part in differences between lanes of
/// a quad. Those are floats, so derivatives of the value give them as well.
pub fn quad_differences(
    listing: &Listing,
    cfg: &Cfg,
    outputs: &FragmentOutputs,
) -> BTreeSet<usize> {
    let shown: BTreeSet<u8> = (outputs.colors.iter().map(|c| c.register))
        .chain(outputs.depth)
        .chain(outputs.sample_mask)
        .collect();
    // No read of `r` after instruction `from` of a block is of another kind.
    let only = |start: usize, from: usize, r: u8| {
        let mut seen = BTreeSet::new();
        let mut open = vec![(start, from)];
        while let Some((start, from)) = open.pop() {
            let block = &cfg.blocks[&start];
            let mut replaced = false;
            for (_, op) in &listing.instructions[from..block.instructions.end] {
                if let Instr::Tex { a, b, .. } | Instr::Texs { a, b, kind: 13, .. } = op.instr {
                    if [a, b]
                        .iter()
                        .any(|&first| (first..=first.saturating_add(2)).contains(&r))
                    {
                        return false;
                    }
                    continue;
                }
                let Some((dst, reads)) = effects(op.instr) else {
                    return false;
                };
                if !matches!(op.instr, Instr::Fswzadd { .. }) && reads.contains(&r) {
                    return false;
                }
                let full = match op.instr {
                    Instr::Mov { lanes, .. } | Instr::Mov32i { lanes, .. } => lanes == 15,
                    _ => true,
                };
                if dst == r && op.guard.is_always() && full {
                    replaced = true;
                    break;
                }
            }
            if replaced {
                continue;
            }
            match block.terminator {
                Terminator::Exit | Terminator::ExitIf { .. } if shown.contains(&r) => return false,
                Terminator::Indirect { .. } => return false,
                _ => {}
            }
            for next in cfg.successors(start) {
                if seen.insert(next) {
                    open.push((next, cfg.blocks[&next].instructions.start));
                }
            }
        }
        true
    };
    let mut found = BTreeSet::new();
    for (&start, block) in &cfg.blocks {
        for i in block.instructions.clone() {
            let (at, op) = &listing.instructions[i];
            if let Instr::Shfl { d, .. } = op.instr {
                if d != RZ && op.instr.quad_neighbour().is_some() && only(start, i + 1, d) {
                    found.insert(*at);
                }
            }
        }
    }
    found
}

/// Prove an IPA destination is overwritten within its basic block.
/// Unknown effects invalidate the proof only for reads preceding them.
pub fn overwritten_inputs(listing: &Listing, cfg: &Cfg) -> BTreeSet<usize> {
    let mut dead = BTreeSet::new();
    for block in cfg.blocks.values() {
        let mut overwritten = [false; 256];
        for (at, op) in listing.instructions[block.instructions.clone()]
            .iter()
            .rev()
        {
            let Some((dst, reads)) = effects(op.instr) else {
                overwritten.fill(false);
                continue;
            };
            if matches!(
                op.instr,
                Instr::Ipa {
                    attr: 0x80..=0x27c,
                    ..
                }
            ) && (dst == RZ || overwritten[dst as usize])
            {
                dead.insert(*at);
            }
            let full = match op.instr {
                Instr::Mov { lanes, .. } | Instr::Mov32i { lanes, .. } => lanes == 15,
                _ => true,
            };
            if dst != RZ && op.guard.is_always() && full {
                overwritten[dst as usize] = true;
            }
            for r in reads {
                overwritten[r as usize] = false;
            }
        }
    }
    dead
}

pub(crate) fn effects(instr: Instr) -> Option<(u8, [u8; 3])> {
    use Instr::*;
    let reg = |src| if let Source::Reg(r) = src { r } else { RZ };
    Some(match instr {
        Nop
        | Depbar
        | Exit { .. }
        | Bra { .. }
        | Ssy { .. }
        | Sync { .. }
        | Pbk { .. }
        | Brk { .. }
        | Psetp { .. } => (RZ, [RZ; 3]),
        Fswzadd { d, a, b, .. } => (d, [a, b, RZ]),
        S2r { d, .. } => (d, [RZ; 3]),
        Shfl {
            d,
            a,
            lane,
            limit,
            p: crate::maxwell::PT,
            ..
        } => (d, [a, reg(lane), reg(limit)]),
        Ipa {
            d,
            index: RZ,
            mode,
            multiplier,
            sample,
            ..
        } if (mode <= 1 && sample <= 1) || (mode == 2 && sample == 0) => {
            (d, [if mode == 1 { multiplier } else { RZ }, RZ, RZ])
        }
        Mov32i { d, .. } => (d, [RZ; 3]),
        Mov { d, b, .. }
        | NarrowU16 { d, b, .. }
        | Extend {
            d, b, cc: false, ..
        }
        | I2f { d, b, .. }
        | F2f { d, b, .. }
        | F2i { d, b, .. }
        | Rro { d, b, .. } => (d, [reg(b), RZ, RZ]),
        Mufu { d, a, .. }
        | Fmul32i { d, a, .. }
        | Fadd32i { d, a, .. }
        | Iadd32i { d, a, .. }
        | Lop32i { d, a, .. } => (d, [a, RZ, RZ]),
        Fmul { d, a, b, .. }
        | Fadd { d, a, b, .. }
        | Bfe { d, a, b, .. }
        | Imnmx { d, a, b, .. }
        | Fmnmx { d, a, b, .. }
        | Fset { d, a, b, .. }
        | Iset { d, a, b, .. }
        | Iscadd {
            d, a, b, cc: false, ..
        }
        | Iadd {
            d,
            a,
            b,
            cc: false,
            x: false,
            ..
        }
        | Shift { d, a, b, .. }
        | Lop { d, a, b, .. }
        | Sel { d, a, b, .. } => (d, [a, reg(b), RZ]),
        Lop3 { d, a, b, c, .. } | Iadd3 { d, a, b, c, .. } => (d, [a, reg(b), c]),
        Ffma { d, a, b, c, .. }
        | Bfi { d, a, b, c }
        | Fcmp { d, a, b, c, .. }
        | Icmp { d, a, b, c, .. } => (d, [a, reg(b), reg(c)]),
        Xmad {
            d,
            a,
            b,
            c,
            cc: false,
            x: false,
            ..
        } => (d, [a, reg(b), reg(c)]),
        R2p { a, b, .. } => (RZ, [a, reg(b), RZ]),
        // Predicate results and all texture inputs are observable.
        Isetp { a, b, .. } | Fsetp { a, b, .. } => (RZ, [a, reg(b), RZ]),
        // Four inputs exceed this analysis' three-register representation.
        Tlds2d {
            explicit: true,
            aoffi: true,
            ..
        }
        | Texs { kind: 13, .. } => return None,
        Tlds2d {
            aoffi: true, a, b, ..
        }
        | Tlds2d {
            explicit: true,
            a,
            b,
            ..
        }
        | Texs {
            kind: 3 | 7 | 8 | 10 | 11,
            a,
            b,
            ..
        } => (RZ, [a, a.saturating_add(1), b]),
        Tlds2d { a, b, .. } | Texs { a, b, .. } => (RZ, [a, b, RZ]),
        TextureSize { lod, .. } => (RZ, [lod, RZ, RZ]),
        _ => return None,
    })
}

/// Recognize an unmodified FragCoord.w -> RCP -> IPA.MUL chain in one
/// basic block. Other consumers, predicate guards or writes break proof.
/// This is diagnostic only. Never cancel floating-point operations.
pub fn perspective_inputs(
    listing: &Listing,
    cfg: &Cfg,
    outputs: &FragmentOutputs,
) -> Option<BTreeSet<u16>> {
    use crate::maxwell::MufuOp;
    let mut inputs = BTreeSet::new();
    for block in cfg.blocks.values() {
        let mut w = [false; 256];
        let mut rcp = [false; 256];
        for (_, op) in &listing.instructions[block.instructions.clone()] {
            // Multi-register texture writes cannot safely propagate
            // provenance through this scalar analysis.
            if matches!(
                op.instr,
                Instr::Tlds2d { .. }
                    | Instr::Texs { .. }
                    | Instr::TextureSize { .. }
                    | Instr::Tex { .. }
            ) {
                return None;
            }
            let (dst, reads) = effects(op.instr)?;
            let mut new_w = false;
            let mut new_rcp = false;
            match op.instr {
                Instr::Ipa {
                    attr: 0x7c,
                    mode: 0,
                    sample: 0,
                    sat: false,
                    ..
                } if op.guard.is_always() => new_w = true,
                Instr::Mufu {
                    op: MufuOp::Rcp,
                    a,
                    abs: false,
                    neg: false,
                    sat: false,
                    ..
                } if op.guard.is_always() && w[a as usize] => new_rcp = true,
                Instr::Ipa {
                    attr: addr @ 0x80..=0x27c,
                    mode: 1,
                    multiplier,
                    sample: 0,
                    ..
                } if op.guard.is_always() && rcp[multiplier as usize] && addr % 4 == 0 => {
                    inputs.insert(addr);
                }
                _ if reads.iter().any(|&r| w[r as usize] || rcp[r as usize]) => return None,
                _ => {}
            }
            if dst != RZ {
                if !op.guard.is_always() && (w[dst as usize] || rcp[dst as usize]) {
                    return None;
                }
                w[dst as usize] = new_w;
                rcp[dst as usize] = new_rcp;
            }
        }
        if matches!(block.terminator, Terminator::Exit) {
            if outputs
                .colors
                .iter()
                .map(|c| c.register)
                .chain(outputs.depth)
                .chain(outputs.sample_mask)
                .any(|r| w[r as usize] || rcp[r as usize])
            {
                return None;
            }
        } else if w.contains(&true) || rcp.contains(&true) {
            return None;
        }
    }
    (!inputs.is_empty()).then_some(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cfg::Block,
        maxwell::{Decoded, Pred, PT},
        sph::Header,
    };
    const ALWAYS: Pred = Pred {
        index: PT,
        negate: false,
    };
    const MAYBE: Pred = Pred {
        index: 0,
        negate: false,
    };

    fn analyze(ops: &[(Instr, Pred)], ends: &[(usize, Terminator)]) -> Option<BTreeSet<usize>> {
        let mut listing = Listing::default();
        for (i, &(instr, guard)) in ops.iter().enumerate() {
            listing.instructions.push((i, Decoded { instr, guard }));
        }
        let mut cfg = Cfg {
            blocks: BTreeMap::new(),
            indirect: BTreeSet::new(),
            complete: true,
        };
        let mut start = 0;
        for &(end, terminator) in ends {
            cfg.blocks.insert(
                start,
                Block {
                    start,
                    instructions: start..end,
                    terminator,
                    stack: vec![],
                },
            );
            start = end;
        }
        let mut h = Header { words: [0; 20] };
        h.words[0] = 0x62;
        h.words[18] = 1;
        dead_interpolants(&listing, &cfg, &h.fragment_outputs().unwrap())
    }

    const READ: Instr = Instr::Ipa {
        d: 0,
        attr: 0x7c,
        index: RZ,
        multiplier: RZ,
        mode: 0,
        sample: 0,
        sat: false,
    };
    const WRITE: Instr = Instr::Mov32i {
        d: 0,
        imm: 0,
        lanes: 15,
    };

    #[test]
    fn local_input_elision_needs_a_full_unconditional_overwrite_before_any_read() {
        let ipa = Instr::Ipa {
            d: 0,
            attr: 0x80,
            index: RZ,
            multiplier: RZ,
            mode: 0,
            sample: 0,
            sat: false,
        };
        let read = Instr::Mov {
            d: 2,
            b: Source::Reg(0),
            lanes: 15,
        };
        let partial = Instr::Mov32i {
            d: 0,
            imm: 42,
            lanes: 1,
        };
        for (middle, write, guard, dead) in [
            (Instr::Nop, WRITE, ALWAYS, true),
            (read, WRITE, ALWAYS, false),
            (Instr::Nop, WRITE, MAYBE, false),
            (Instr::TexOther { top: 0 }, WRITE, ALWAYS, false),
            (Instr::Nop, partial, ALWAYS, false),
            (
                Instr::Nop,
                Instr::Iadd32i {
                    d: 0,
                    a: 0,
                    imm: 1,
                    neg_a: false,
                },
                ALWAYS,
                false,
            ),
        ] {
            let mut listing = Listing::default();
            for (i, (instr, guard)) in [
                (ipa, ALWAYS),
                (middle, ALWAYS),
                (write, guard),
                (Instr::Exit { cc: 15 }, ALWAYS),
            ]
            .into_iter()
            .enumerate()
            {
                listing
                    .instructions
                    .push((i * 8 + 8, Decoded { instr, guard }));
            }
            let cfg = crate::cfg::build(&listing).unwrap();
            assert_eq!(overwritten_inputs(&listing, &cfg).contains(&8), dead);
        }
    }
    #[test]
    fn reciprocal_chain_requires_exact_operands_and_no_other_consumer() {
        let mut listing = Listing::default();
        let rcp = Instr::Mufu {
            d: 0,
            a: 0,
            op: crate::maxwell::MufuOp::Rcp,
            neg: false,
            abs: false,
            sat: false,
        };
        let mul = Instr::Ipa {
            d: 0,
            attr: 0x80,
            mode: 1,
            multiplier: 0,
            index: RZ,
            sample: 0,
            sat: false,
        };
        for (i, instr) in [READ, rcp, Instr::Nop, mul, Instr::Exit { cc: 15 }]
            .into_iter()
            .enumerate()
        {
            listing.instructions.push((
                8 * i + 8,
                Decoded {
                    instr,
                    guard: ALWAYS,
                },
            ));
        }
        let mut cfg = Cfg {
            blocks: BTreeMap::new(),
            indirect: BTreeSet::new(),
            complete: true,
        };
        cfg.blocks.insert(
            8,
            Block {
                start: 8,
                instructions: 0..5,
                terminator: Terminator::Exit,
                stack: vec![],
            },
        );
        let mut h = Header { words: [0; 20] };
        h.words[0] = 0x62;
        h.words[18] = 1;
        let outputs = h.fragment_outputs().unwrap();
        assert_eq!(
            perspective_inputs(&listing, &cfg, &outputs),
            Some(BTreeSet::from([0x80]))
        );
        listing.instructions[1].1.guard = MAYBE;
        assert!(perspective_inputs(&listing, &cfg, &outputs).is_none());
        listing.instructions[1].1.guard = ALWAYS;
        for instr in [
            WRITE,
            Instr::Mov {
                d: 1,
                b: Source::Reg(0),
                lanes: 15,
            },
        ] {
            listing.instructions[2].1.instr = instr;
            assert!(perspective_inputs(&listing, &cfg, &outputs).is_none());
        }
    }

    #[test]
    fn unconditional_overwrite_only() {
        for (guard, dead) in [(ALWAYS, true), (MAYBE, false)] {
            let result =
                analyze(&[(READ, ALWAYS), (WRITE, guard)], &[(2, Terminator::Exit)]).unwrap();
            assert_eq!(result.contains(&0), dead);
        }
        assert_eq!(
            analyze(
                &[(READ, ALWAYS), (Instr::TexOther { top: 0 }, ALWAYS)],
                &[(2, Terminator::Exit)]
            ),
            None
        );
    }

    #[test]
    fn union_of_exits_and_loop_back_edges() {
        let branch = Terminator::Branch {
            guard: MAYBE,
            cc: crate::cfg::CC_ALWAYS,
            taken: 2,
            not_taken: 1,
        };
        let ends = [(1, branch), (2, Terminator::Exit), (3, Terminator::Exit)];
        let mut ops = [(READ, ALWAYS), (WRITE, ALWAYS), (Instr::Nop, ALWAYS)];
        assert!(analyze(&ops, &ends).unwrap().is_empty());
        ops[2].0 = WRITE;
        assert!(analyze(&ops, &ends).unwrap().contains(&0));
        // The back edge reads the prior iteration's IPA before overwriting it.
        let loop_ops = [
            (
                Instr::Mov {
                    d: 1,
                    b: Source::Reg(0),
                    lanes: 15,
                },
                ALWAYS,
            ),
            (READ, ALWAYS),
            (WRITE, ALWAYS),
        ];
        let back = Terminator::Branch {
            guard: MAYBE,
            cc: crate::cfg::CC_ALWAYS,
            taken: 0,
            not_taken: 2,
        };
        assert!(analyze(&loop_ops, &[(2, back), (3, Terminator::Exit)])
            .unwrap()
            .is_empty());
        assert!(analyze(
            &ops,
            &[
                (
                    1,
                    Terminator::ExitIf {
                        guard: MAYBE,
                        not_taken: 1
                    }
                ),
                (3, Terminator::Exit)
            ]
        )
        .unwrap()
        .is_empty());
    }
}
