//! Why one invocation ends with a zero or a number that is none. Names the
//! operations such a value went through, back to where it came from: a
//! constant, a texture, an input, or a calculation with good numbers.
//! For diagnostics only. What it says is a hint, never a proof: of several
//! zeros in a sum it follows each, and it knows nothing about branches.
use crate::cfg::Cfg;
use crate::exec::{run_observed, Environment, ExecError, Observed, State};
use crate::maxwell::{Instr, Listing, RZ};
use std::fmt::Write;

/// Operations in one answer.
const NODES: usize = 40;
const DEPTH: usize = 14;

struct Event {
    instr: Instr,
    before: [u32; 255],
    writes: Vec<(u8, u32)>,
}
/// Zero, or not finite.
fn bad(bits: u32) -> bool {
    let v = f32::from_bits(bits);
    v == 0. || !v.is_finite()
}
fn value(bits: u32) -> String {
    let v = f32::from_bits(bits);
    match bits {
        1..=0xffff => format!("int{bits}"),
        _ if v.abs() >= 1e-3 && v.abs() < 1e5 => format!("{v:.3}"),
        _ => format!("{v:e}"),
    }
}
/// The number behind `key` in the description of an instruction.
fn field(text: &str, key: &str) -> Option<u32> {
    let rest = text.split_once(key)?.1;
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..digits].parse().ok()
}

/// Run one invocation and explain the values of `results` at its end.
pub fn explain(
    listing: &Listing,
    cfg: &Cfg,
    env: &dyn Environment,
    results: &[u8],
    max_steps: usize,
) -> Result<Vec<String>, ExecError> {
    let mut events: Vec<Event> = vec![];
    let mut before = [0; 255];
    let mut remaining = max_steps;
    let state = run_observed(
        listing,
        cfg,
        env,
        State::default(),
        max_steps,
        &mut remaining,
        |instr, when, state| {
            if when == Observed::Before {
                before = state.registers;
                return;
            }
            let mut writes: Vec<(u8, u32)> = (0u8..255)
                .filter(|&r| state.registers[usize::from(r)] != before[usize::from(r)])
                .map(|r| (r, state.registers[usize::from(r)]))
                .collect();
            // The same value again is a write too.
            let known = crate::pixel_store::written(instr).unwrap_or([RZ; 4]);
            let scalar = crate::liveness::effects(instr).map_or(RZ, |e| e.0);
            for r in known.into_iter().chain([scalar]) {
                if r != RZ && !writes.iter().any(|w| w.0 == r) {
                    writes.push((r, state.registers[usize::from(r)]));
                }
            }
            if !writes.is_empty() {
                events.push(Event {
                    instr,
                    before,
                    writes,
                });
            }
        },
    )?;
    let end = events.len();
    Ok(results
        .iter()
        .map(|&r| {
            let (mut out, mut nodes) = (String::new(), NODES);
            describe(
                &events[..end],
                env,
                r,
                state.registers.get(usize::from(r)).copied().unwrap_or(0),
                DEPTH,
                &mut nodes,
                &mut out,
            );
            out
        })
        .collect())
}

/// Describe the value of register `r` after all of `events`.
fn describe(
    events: &[Event],
    env: &dyn Environment,
    r: u8,
    bits: u32,
    depth: usize,
    nodes: &mut usize,
    out: &mut String,
) {
    out.push_str(&value(bits));
    if !bad(bits) || r == RZ {
        return;
    }
    let found = events
        .iter()
        .rposition(|e| e.writes.iter().any(|w| w.0 == r));
    let Some(at) = found else {
        out.push_str("=never-written");
        return;
    };
    let event = &events[at];
    let text = format!("{:?}", event.instr);
    out.push('=');
    out.push_str(text.split([' ', '(', '{']).next().unwrap_or("?"));
    // Writing to a string cannot fail.
    for key in ["handle: ", "attr: ", "op: "] {
        if let Some((_, rest)) = text.split_once(key) {
            let word = rest.split([',', ' ']).next().unwrap_or("?");
            let _ = write!(out, ".{}{word}", &key[..1]);
        }
    }
    if depth == 0 || *nodes == 0 {
        out.push_str("(..)");
        return;
    }
    *nodes -= 1;
    let reads = crate::liveness::effects(event.instr).map_or([RZ; 3], |e| e.1);
    let mut parts = vec![];
    for r in reads.into_iter().filter(|&r| r != RZ) {
        let mut part = String::new();
        let bits = event.before[usize::from(r)];
        describe(&events[..at], env, r, bits, depth - 1, nodes, &mut part);
        parts.push(part);
    }
    if let Some((bank, offset)) = field(&text, "bank: ").zip(field(&text, "offset: ")) {
        let word = u8::try_from(bank)
            .ok()
            .and_then(|b| env.constant(b, offset));
        let word = word.map_or("?".into(), value);
        parts.push(format!("c{bank}.{offset}:{word}"));
    }
    if !parts.is_empty() {
        let _ = write!(out, "({})", parts.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maxwell::{Decoded, MufuOp, Pred, Source, PT};

    struct Constants;
    impl Environment for Constants {
        fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
            (bank == 3).then_some(if offset == 8 { 0 } else { 2f32.to_bits() })
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            Some(1f32.to_bits())
        }
    }
    fn explained(code: &[Instr], result: u8) -> String {
        let guard = Pred {
            index: PT,
            negate: false,
        };
        let listing = Listing {
            instructions: (code.iter().chain([&Instr::Exit { cc: 15 }]).enumerate())
                .map(|(i, &instr)| (8 + i / 3 * 32 + i % 3 * 8, Decoded { guard, instr }))
                .collect(),
            ..Listing::default()
        };
        let cfg = crate::cfg::build(&listing).unwrap();
        explain(&listing, &cfg, &Constants, &[result], 100)
            .unwrap()
            .remove(0)
    }
    fn multiply(d: u8, a: u8, b: Source) -> Instr {
        Instr::Fmul {
            cc: false,
            d,
            a,
            b,
            neg_b: false,
            sat: false,
            scale: 0,
            fmz: false,
        }
    }
    const ONE: Instr = Instr::Mov32i {
        d: 1,
        imm: 0x3f80_0000,
        lanes: 15,
    };

    #[test]
    fn a_zero_is_followed_to_its_constant() {
        let zero = Source::Cbuf { bank: 3, offset: 8 };
        let code = [ONE, multiply(2, 1, zero), multiply(0, 2, Source::Reg(1))];
        assert_eq!(
            explained(&code, 0),
            "0e0=Fmul(0e0=Fmul(1.000 c3.8:0e0) 1.000)"
        );
        // Nothing to explain.
        assert_eq!(explained(&code, 1), "1.000");
        assert_eq!(explained(&code, 9), "0e0=never-written");
    }
    #[test]
    fn a_number_that_is_none_is_followed_too() {
        let invert = Instr::Mufu {
            d: 2,
            a: 3,
            op: MufuOp::Rcp,
            neg: false,
            abs: false,
            sat: false,
        };
        let code = [ONE, invert, multiply(0, 2, Source::Reg(1))];
        assert_eq!(
            explained(&code, 0),
            "inf=Fmul(inf=Mufu.oRcp(0e0=never-written) 1.000)"
        );
    }
}
