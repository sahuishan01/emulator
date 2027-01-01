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
const ROUNDS: u64 = 100_000;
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
fn prepare(
    memory: &mut AddressSpace,
    code_at: u64,
    data_at: u64,
    rounds: u64,
) -> Result<Cpu, String> {
    let mut code: Vec<u8> = LOOP.iter().flat_map(|w| w.to_le_bytes()).collect();
    code.resize(4096, 0);
    let data = (0..8192_u32).map(|n| n as u8).collect();
    memory
        .map(code_at, code, Permissions::READ_EXECUTE)
        .and_then(|()| memory.map(data_at, data, Permissions::READ_WRITE))
        .and_then(|()| memory.map(data_at + 8192, vec![0; 4096], Permissions::READ_WRITE))
        .map_err(|e| format!("{e:?}"))?;
    let mut cpu = Cpu::new(code_at, data_at + 12288);
    cpu.x[0] = data_at;
    cpu.x[1] = data_at + 4096;
    cpu.x[6] = rounds;
    cpu.write_v_f64(1, 1.);
    Ok(cpu)
}

/// Runs the loop and returns how many instructions that took.
fn interpret(rounds: u64) -> Result<(u64, Cpu, Vec<u8>), String> {
    let mut memory = AddressSpace::default();
    let mut cpu = prepare(&mut memory, CODE, DATA, rounds)?;
    for done in 1.. {
        match cpu.step(&mut memory).map_err(|e| format!("{e:?}"))? {
            StepEvent::Continue => {}
            StepEvent::SupervisorCall { immediate: 0 } => {
                let mut data = vec![0; 8192];
                memory.read(DATA, &mut data).map_err(|e| format!("{e:?}"))?;
                return Ok((done, cpu, data));
            }
            _ => return Err("wrong benchmark exit".into()),
        }
    }
    unreachable!()
}
/// Measure a known instruction count only. A real game does not expose this
/// count when it runs directly. The loop is built in and uses no guest input.
/// The caller must not already own a native window.
pub fn native_mips() -> Result<f64, String> {
    use crate::{Machine, NATIVE_TURN};
    use emulator_kernel::Kernel;
    const LIMIT: usize = 64 << 10;
    let mut machine = Machine::native(LIMIT as u64)?;
    let mut memory = machine.memory(LIMIT);
    let code = machine.layout.image;
    let data = code + (DATA - CODE);
    let initial = prepare(&mut memory, code, data, ROUNDS)?;
    let mut kernel = Kernel::new(machine.layout.clone());
    let mut decoded = Default::default();
    let (steps, mut expected, bytes) = interpret(ROUNDS)?;
    expected.x[0] = data;
    expected.x[1] = data + 4096;
    expected.sp = initial.sp;
    expected.pc = code + (expected.pc - CODE);
    if steps != ROUNDS * 9 + 1 {
        return Err("benchmark instruction count".into());
    }
    let mut actual = vec![0; bytes.len()];
    memory
        .read(data, &mut actual)
        .map_err(|e| format!("{e:?}"))?;
    let original = actual.clone();
    let mut fastest = f64::INFINITY;
    // Do not charge setup, checking or the first patching pass to execution.
    for iteration in 0..=5 {
        let mut cpu = initial.clone();
        memory
            .write(data, &original)
            .map_err(|e| format!("{e:?}"))?;
        let start = Instant::now();
        loop {
            let before = machine.native_ns;
            let (used, event) = machine.run(
                &mut cpu,
                &mut memory,
                &mut decoded,
                &mut kernel,
                u64::from(NATIVE_TURN),
                false,
            );
            if !machine.is_native() || machine.native_ns - before != used {
                return Err("benchmark left direct execution".into());
            }
            match event {
                Ok(StepEvent::SupervisorCall { immediate: 0 }) => break,
                Ok(StepEvent::Continue) if start.elapsed().as_secs() == 0 => {}
                _ => return Err("native benchmark did not finish normally".into()),
            }
        }
        let elapsed = start.elapsed().as_secs_f64();
        memory
            .read(data, &mut actual)
            .map_err(|e| format!("{e:?}"))?;
        if cpu != expected || bytes != actual {
            return Err("native benchmark disagreed with interpreter".into());
        }
        if iteration > 0 {
            fastest = fastest.min(elapsed);
        }
    }
    Ok(steps as f64 / 1e6 / fastest.max(1e-9))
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
        let (steps, cpu, _) = interpret(600).unwrap();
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
