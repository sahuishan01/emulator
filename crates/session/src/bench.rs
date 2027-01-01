//! The same short measurements on every machine, so that a time from one can be
//! turned into a time for another.
use emulator_a64::{Cpu, StepEvent};
use emulator_memory::{AddressSpace, Permissions};
use std::{hint::black_box, time::Instant};

/// Work per second. Larger is faster.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Results {
    /// Million interpreted guest instructions.
    pub interpreter: f64,
    /// MB copied between buffers that no cache holds.
    pub copy: f64,
    /// MB of game data decrypted.
    pub decrypt: f64,
}
impl std::fmt::Display for Results {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "interpreter_mips={:.1} copy_mb_s={:.0} aes_mb_s={:.1}",
            self.interpreter, self.copy, self.decrypt
        )
    }
}
const CODE: u64 = 0x10_0000;
const DATA: u64 = 0x20_0000;
/// Loads, adds, mixes and stores the words of two arrays, `x6` times.
const LOOP: [u32; 10] = [
    0xf862_7803, // ldr x3, [x0, x2, lsl #3]
    0x8b03_0084, // add x4, x4, x3
    0xca04_00a5, // eor x5, x5, x4
    0xf822_7825, // str x5, [x1, x2, lsl #3]
    0x9100_0442, // add x2, x2, #1
    0x9240_2042, // and x2, x2, #0x1ff
    0x1e61_2800, // fadd d0, d0, d1
    0xf100_04c6, // subs x6, x6, #1
    0x54ff_ff01, // b.ne .-32
    0xd400_0001, // svc #0
];
/// Runs the loop and returns how many instructions that took.
fn interpret(rounds: u64) -> Result<(u64, Cpu), String> {
    let mut memory = AddressSpace::default();
    let code = LOOP.iter().flat_map(|w| w.to_le_bytes()).collect();
    let data = (0..8192_u32).map(|n| n as u8).collect();
    memory
        .map(CODE, code, Permissions::READ_EXECUTE)
        .and_then(|()| memory.map(DATA, data, Permissions::READ_WRITE))
        .map_err(|e| format!("{e:?}"))?;
    let mut cpu = Cpu::new(CODE, DATA + 8192);
    cpu.x[0] = DATA;
    cpu.x[1] = DATA + 4096;
    cpu.x[6] = rounds;
    cpu.write_v_f64(1, 1.);
    for done in 1.. {
        match cpu.step(&mut memory).map_err(|e| format!("{e:?}"))? {
            StepEvent::Continue => {}
            StepEvent::SupervisorCall { .. } => return Ok((done, cpu)),
        }
    }
    unreachable!()
}
/// The best of a few runs of `work`, in units per second. Others only differ
/// by what else the machine did.
fn best(units: f64, mut work: impl FnMut() -> Result<(), String>) -> Result<f64, String> {
    let mut best = f64::INFINITY;
    for _ in 0..5 {
        let start = Instant::now();
        work()?;
        best = best.min(start.elapsed().as_secs_f64());
    }
    Ok(units / best.max(1e-9))
}
/// Takes well under a second.
pub fn run() -> Result<Results, String> {
    const ROUNDS: u64 = 100_000;
    const COPY: usize = 32 << 20;
    const DECRYPT: usize = 1 << 20;
    let interpreter = best((ROUNDS * 9 + 1) as f64 / 1e6, || {
        black_box(interpret(black_box(ROUNDS))?);
        Ok(())
    })?;
    let from = vec![1_u8; COPY];
    let mut to = vec![2_u8; COPY];
    let copy = best(COPY as f64 / 1e6, || {
        to.copy_from_slice(black_box(&from));
        black_box(&mut to);
        Ok(())
    })?;
    let mut data = vec![3_u8; DECRYPT];
    let decrypt = best(DECRYPT as f64 / 1e6, || {
        emulator_crypto::aes128::aes128_ctr_xor(&[4; 16], [0; 16], black_box(&mut data))
            .map_err(|e| format!("{e:?}"))
    })?;
    Ok(Results {
        interpreter,
        copy,
        decrypt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_loop_does_what_it_says() {
        let (steps, cpu) = interpret(600).unwrap();
        assert_eq!(steps, 600 * 9 + 1);
        assert_eq!((cpu.x[6], cpu.x[2]), (0, 600 % 512));
        assert_eq!(cpu.read_v_f64(0), 600.);
        // The words of the first array, which the loop does not change.
        let word = |i: u64| u64::from_le_bytes(std::array::from_fn(|b| (i * 8) as u8 + b as u8));
        let sums = (0..600).scan(0_u64, |sum, i| {
            *sum = sum.wrapping_add(word(i % 512));
            Some(*sum)
        });
        assert_eq!(cpu.x[5], sums.fold(0, |mixed, sum| mixed ^ sum));
    }
}
