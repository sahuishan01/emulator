use emulator_shader::census::SELF_BRANCH;
use emulator_shader::cfg::{build, CfgError, Terminator, Token};
use emulator_shader::maxwell::{list, Pred};

const EXIT: u64 = 0xe30000000007000f;
const SYNC: u64 = 0xf0f800000007000f;

fn ssy(offset: u32) -> u64 {
    0xe290_0000_0007_0000 | (offset as u64) << 20
}
fn bra(offset: i32, guard: u64) -> u64 {
    0xe240_0000_0000_000f | ((offset as u32 as u64) & 0xff_ffff) << 20 | guard << 16
}
/// Three instructions per 32-byte bundle; slot 0 is the (zero) control word.
fn code(words: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in words.chunks(3) {
        out.extend_from_slice(&0u64.to_le_bytes());
        for i in 0..3 {
            out.extend_from_slice(&chunk.get(i).copied().unwrap_or(0).to_le_bytes());
        }
    }
    out
}

#[test]
fn ssy_branch_sync_diamond() {
    // 8: SSY 48; 16: @P0 BRA 40; 24: SYNC; 40: SYNC; 48: EXIT; 56: self branch.
    let c = code(&[ssy(32), bra(16, 0), SYNC, SYNC, EXIT, SELF_BRANCH]);
    let cfg = build(&list(&c)).expect("cfg");
    assert_eq!(
        cfg.blocks.keys().copied().collect::<Vec<_>>(),
        [8, 24, 40, 48]
    );
    assert_eq!(
        cfg.blocks[&8].terminator,
        Terminator::Branch {
            guard: Pred {
                index: 0,
                negate: false
            },
            cc: 15,
            taken: 40,
            not_taken: 24
        }
    );
    assert_eq!(cfg.blocks[&24].terminator, Terminator::Jump(48));
    assert_eq!(cfg.blocks[&40].stack, vec![Token::Sync(48)]);
    assert_eq!(cfg.blocks[&48].terminator, Terminator::Exit);
    assert!(cfg.blocks[&48].stack.is_empty());
    assert_eq!(cfg.successors(8), vec![40, 24]);
}

#[test]
fn rejections() {
    assert_eq!(
        build(&list(&code(&[SYNC, EXIT]))),
        Err(CfgError::SyncWithoutSsy { at: 8 })
    );
    // Branch into a control-word slot.
    assert!(matches!(
        build(&list(&code(&[bra(0x10, 7), EXIT]))),
        Err(CfgError::BadTarget { at: 8, .. })
    ));
    // Guarded exit at the end with nothing after it.
    let guarded_exit = EXIT & !0xf_0000;
    assert_eq!(
        build(&list(&code(&[guarded_exit]))),
        Err(CfgError::FallsOffEnd { at: 8 })
    );
    // BRA -0x10 in slot 1 targets its own bundle start: a halt loop.
    let halt = build(&list(&code(&[bra(-16, 7)]))).expect("halt loop");
    assert_eq!(halt.blocks[&8].terminator, Terminator::Jump(8));
    // Unreached data after EXIT is ignored.
    assert!(build(&list(&code(&[EXIT, 0x1234]))).is_ok());
    assert!(matches!(
        build(&list(&code(&[0x1234, EXIT]))),
        Err(CfgError::Undecoded { offset: 8, .. })
    ));
    // A test of condition codes makes a branch conditional without a guard.
    let tested = build(&list(&code(&[bra(0, 7) & !0xf | 0x2, EXIT]))).expect("tested");
    assert!(matches!(
        tested.blocks[&8].terminator,
        Terminator::Branch { cc: 2, .. }
    ));
    // Tests of other state.
    assert_eq!(
        build(&list(&code(&[bra(0, 7) & !0xf | 0x12, EXIT]))),
        Err(CfgError::ConditionCode { at: 8, cc: 18 })
    );
    // The mask of FSET has no known sign, but is zero or not.
    let fset = 0x5881 << 48 | 1 << 47 | 7 << 39 | 7 << 20 | 7 << 16 | 6 << 8 | 5;
    for cc in 0..16u8 {
        let test = bra(0, 7) & !0xf | u64::from(cc);
        let known = matches!(cc, 0 | 2 | 5 | 10 | 13 | 15);
        let found = build(&list(&code(&[fset, test, EXIT])));
        assert_eq!(found.is_ok(), known, "{cc}");
        assert!(build(&list(&code(&[fset | 1 << 52, test, EXIT]))).is_ok());
    }
}

#[test]
fn invalid_targets_are_checked_on_reachable_paths_only() {
    for op in [bra(1024, 7), ssy(1024)] {
        let graph = build(&list(&code(&[EXIT, op, EXIT]))).unwrap();
        assert_eq!(graph.blocks.len(), 1);
        assert!(matches!(
            build(&list(&code(&[EXIT & !0xf_0000, op, EXIT]))),
            Err(CfgError::BadTarget { at: 16, .. })
        ));
    }
}

#[test]
fn gap_after_transfer_requires_a_live_fallthrough() {
    for transfer in [EXIT, bra(8, 7)] {
        let listing = list(&code(&[transfer, 1, EXIT]));
        assert!(listing.undecoded_offsets.contains(&16));
        assert!(build(&listing).is_ok());
        let guarded = list(&code(&[transfer & !(7 << 16), 1, EXIT]));
        assert!(matches!(
            build(&guarded),
            Err(CfgError::Undecoded { offset: 16, .. })
        ));
    }
}

const BRK: u64 = 0xe34000000007000f;
fn pbk(offset: u32) -> u64 {
    0xe2a0_0000_0007_0000 | (offset as u64) << 20
}

#[test]
fn break_leaves_the_loop_and_drops_inner_reconvergence() {
    // 8: PBK 72; 16: SSY 48; 24: @P0 BRK; 40: SYNC; 48: BRA 16; 72: EXIT.
    let c = code(&[
        pbk(56),
        ssy(24),
        BRK & !(7 << 16),
        SYNC,
        bra(-40, 7),
        EXIT,
        EXIT,
        SELF_BRANCH,
    ]);
    let cfg = build(&list(&c)).expect("cfg");
    assert_eq!(cfg.blocks[&16].stack, vec![Token::Break(72)]);
    assert_eq!(
        cfg.blocks[&16].terminator,
        Terminator::Branch {
            guard: Pred {
                index: 0,
                negate: false
            },
            cc: 15,
            taken: 72,
            not_taken: 40
        }
    );
    assert_eq!(
        cfg.blocks[&40].stack,
        vec![Token::Break(72), Token::Sync(48)]
    );
    assert_eq!(cfg.blocks[&48].terminator, Terminator::Jump(16));
    assert!(cfg.blocks[&72].stack.is_empty());
}

#[test]
fn break_rejections() {
    assert_eq!(
        build(&list(&code(&[BRK, EXIT]))),
        Err(CfgError::BreakWithoutPbk { at: 8 })
    );
    // Neither transfer may use the other kind of entry.
    assert_eq!(
        build(&list(&code(&[ssy(0), BRK, EXIT]))),
        Err(CfgError::BreakWithoutPbk { at: 16 })
    );
    assert_eq!(
        build(&list(&code(&[pbk(0), SYNC, EXIT]))),
        Err(CfgError::SyncWithoutSsy { at: 16 })
    );
    assert_eq!(
        build(&list(&code(&[pbk(0), BRK & !0xf | 2, EXIT]))),
        Err(CfgError::ConditionCode { at: 16, cc: 2 })
    );
    // The predicate slot of a push is unused and normally zero.
    let unset = pbk(8) & !(7 << 16);
    assert!(build(&list(&code(&[unset, BRK, EXIT]))).is_ok());
    // Other predicate-slot values and constant-buffer pushes stay undecoded.
    for word in [pbk(8) & !(5 << 16), pbk(8) | 1 << 5] {
        assert!(matches!(
            list(&code(&[word, EXIT])).instructions[0].1.instr,
            emulator_shader::maxwell::Instr::TexOther { top: 0xe2a0 }
        ));
    }
}

fn at(i: usize) -> usize {
    8 + i / 3 * 32 + i % 3 * 8
}
/// An index in register 5, less one and no more than three, chooses from a
/// table at byte 16 of bank 1. The branch is instruction 5.
fn table_program() -> Vec<u64> {
    let mov = |d: u64, v: u64| 0x010 << 52 | v << 20 | 0xf << 12 | 7 << 16 | d;
    vec![
        mov(5, 1),
        0x1c00 << 48 | 0xffff_ffff << 20 | 7 << 16 | 5 << 8 | 5,
        0x3820 << 48 | 7 << 39 | 3 << 20 | 7 << 16 | 5 << 8 | 5,
        0x3848 << 48 | 2 << 20 | 7 << 16 | 5 << 8 | 5,
        0xef94 << 48 | 1 << 36 | 16 << 20 | 7 << 16 | 5 << 8 | 6,
        0xe250 << 48 | 7 << 16 | 6 << 8 | 0xf,
        mov(0, 1),
        EXIT,
        mov(0, 2),
        EXIT,
    ]
}

#[test]
fn a_clamped_table_gives_every_target_of_an_indirect_branch() {
    let base = at(5) as i64 + 8;
    let table = [at(6) as i64 - 8, at(8) as i64, at(6) as i64, at(9) as i64];
    let table = table.map(|t| (t - base) as u32);
    let resolve = |words: &[u64], table: [u32; 4]| {
        let listing = list(&code(words));
        let graph = build(&listing).unwrap();
        assert!(!graph.complete && graph.branches_indirectly());
        graph.resolved(&listing, &mut |bank, offset| {
            assert_eq!(bank, 1);
            table.get((offset as usize).checked_sub(16)? / 4).copied()
        })
    };
    let words = table_program();
    let graph = resolve(&words, table).unwrap();
    let found: Vec<_> = graph.indirect.iter().copied().collect();
    let to = |i| (at(5), at(i));
    assert_eq!(found, [to(6), to(8), to(9)]);
    assert!(graph.complete);
    assert_eq!(graph.successors(at(0)), [at(6), at(8), at(9)]);
    // An entry that leads nowhere, or into the middle of an instruction.
    for bad in [1 << 20, 4, (-4096i32) as u32] {
        let found = resolve(&words, [table[0], table[1], bad, table[3]]);
        assert!(matches!(
            found.unwrap_err().as_str(),
            "target" | "graph-badtarget"
        ));
    }
    // Anything less than a proof that the index is in the table.
    for (i, word) in [
        (1, words[2]),                        // something changes it after the clamp
        (2, words[2] | 1 << 48),              // signed
        (2, words[2] | 1 << 42),              // the larger one
        (2, words[2] & !(7 << 39)),           // by a predicate
        (2, words[2] & !(7 << 16)),           // sometimes
        (2, words[2] & !0xff | 7),            // of something else
        (2, words[2] & !(3 << 20) | 4 << 20), // more than there is to read
        (3, words[3] & !(3 << 20) | 3 << 20), // other steps
        (3, words[3] & !(7 << 16)),
        (4, words[4] & !(7 << 48) | 2 << 48), // half a word
        (4, words[4] & !(0xff << 8) | 7 << 8),
        (4, words[4] & !0xff | 7),
        (4, words[4] + (2 << 20)),
    ] {
        let mut words = words.clone();
        words[i] = word;
        if i == 1 {
            words[2] = table_program()[1];
        }
        let reason = resolve(&words, table).unwrap_err();
        // That one is a table all the same, but longer than what is there.
        let long = word == words[2] && reason == "read";
        assert!(
            long || reason.starts_with("shape-"),
            "{i} {word:#x}: {reason}"
        );
    }
    // Other work between the steps changes nothing, unless it writes one of
    // their registers, even if only sometimes.
    let base = at(7) as i64 + 8;
    let apart = [at(8), at(10), at(8), at(11)].map(|t| (t as i64 - base) as u32);
    let mut words = words;
    words.insert(4, words[6]);
    words.insert(3, words[7]);
    let listing = |words: &[u64]| {
        let listing = list(&code(words));
        let graph = build(&listing).unwrap();
        graph.resolved(&listing, &mut |_, offset| {
            apart.get((offset as usize).checked_sub(16)? / 4).copied()
        })
    };
    assert!(listing(&words).unwrap().complete);
    for i in [3, 5] {
        for guard in [7 << 16, 0] {
            let mut words = words.clone();
            words[i] = words[i] & !(7 << 16) & !0xff | guard | 5;
            assert!(listing(&words).unwrap_err().starts_with("shape-"));
        }
    }
    let words = table_program();
    let base = at(5) as i64 + 8;
    // A target between the clamp and the branch goes around the clamp.
    let into = (at(4) as i64 - base) as u32;
    assert!(resolve(&words, [table[0], table[1], into, table[3]]).is_err());
}
