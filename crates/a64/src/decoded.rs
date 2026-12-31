//! Pages of decoded instructions, so that running code does not fetch and
//! decode every instruction again.
//!
//! A page is checked against guest memory whenever execution enters it, at the
//! start of every [`Cpu::run`], and after ISB and IC IVAU. Code that modifies
//! itself without that synchronisation may see the old instructions for the
//! rest of the run, as the architecture allows.
use crate::{decode, ext, nan_trace, Cpu, ExecutionError, Instruction, StepEvent};
use emulator_memory::{AddressSpace, CodeStamp, CODE_PAGE};

const WORDS: usize = CODE_PAGE / 4;
/// Pages kept at once, at about 36 KiB each.
const PAGES: usize = 1024;

#[derive(Clone, Copy)]
enum Operation {
    /// Not decoded yet.
    Unknown,
    /// Handled by [`ext::execute`], which decodes the word itself.
    Extended,
    /// Reads the system counter, so it depends on how far the run has come.
    Clock,
    Decoded(Instruction),
}

struct Page {
    address: u64,
    stamp: CodeStamp,
    words: [u32; WORDS],
    operations: [Operation; WORDS],
}

pub struct DecodeCache(Vec<Option<Box<Page>>>);
impl Default for DecodeCache {
    fn default() -> Self {
        Self((0..PAGES).map(|_| None).collect())
    }
}
impl std::fmt::Debug for DecodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecodeCache")
    }
}

impl DecodeCache {
    /// The current page containing `pc`, or None if it must be fetched word by
    /// word (partly mapped, lent, or not executable).
    fn page(&mut self, memory: &AddressSpace, pc: u64) -> Option<&mut Page> {
        let address = pc & !(CODE_PAGE as u64 - 1);
        let stamp = memory.code_stamp(address)?;
        let slot = &mut self.0[(address / CODE_PAGE as u64) as usize % PAGES];
        let current = slot
            .as_ref()
            .is_some_and(|page| page.address == address && page.stamp == stamp);
        if !current {
            Self::refresh(slot, memory, address, stamp)?;
        }
        slot.as_deref_mut()
    }

    #[cold]
    #[inline(never)]
    fn refresh(
        slot: &mut Option<Box<Page>>,
        memory: &AddressSpace,
        address: u64,
        stamp: CodeStamp,
    ) -> Option<()> {
        let mut bytes = [0; CODE_PAGE];
        memory.code_page(address, &mut bytes)?;
        let page = slot.get_or_insert_with(|| {
            Box::new(Page {
                address,
                stamp,
                words: [0; WORDS],
                operations: [Operation::Unknown; WORDS],
            })
        });
        page.address = address;
        page.stamp = stamp;
        // Decoding depends on the word alone, so equal words stay decoded.
        for ((chunk, word), operation) in bytes
            .chunks_exact(4)
            .zip(&mut page.words)
            .zip(&mut page.operations)
        {
            let new = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if *word != new {
                *word = new;
                *operation = Operation::Unknown;
            }
        }
        Some(())
    }
}

/// ISB and IC IVAU: following instructions must be fetched again.
fn synchronises(word: u32) -> bool {
    word & 0xffff_f0ff == 0xd503_30df || word & 0xffff_ffe0 == 0xd50b_7520
}

impl Cpu {
    /// Execute up to `limit` instructions, stopping after a supervisor call and
    /// before a faulting instruction. Returns how many completed. The result is
    /// the same as calling [`Cpu::step`] that many times.
    pub fn run(
        &mut self,
        memory: &mut AddressSpace,
        cache: &mut DecodeCache,
        limit: u64,
    ) -> (u64, Result<StepEvent, ExecutionError>) {
        let mut done = 0;
        while done < limit {
            let result = match cache.page(memory, self.pc) {
                Some(page) => self.run_page(memory, page, limit, &mut done),
                None => self.at(done, |cpu| cpu.step(memory)).inspect(|_| done += 1),
            };
            match result {
                Ok(StepEvent::Continue) => {}
                other => return (done, other),
            }
        }
        (done, Ok(StepEvent::Continue))
    }

    /// Does `work` with the clock `done` instructions into the run.
    fn at<T>(&mut self, done: u64, work: impl FnOnce(&mut Self) -> T) -> T {
        let start = self.clock_ns;
        self.clock_ns = start.saturating_add(done);
        let result = work(self);
        self.clock_ns = start;
        result
    }

    /// Run until the program counter leaves `page` or something needs `run`.
    fn run_page(
        &mut self,
        memory: &mut AddressSpace,
        page: &mut Page,
        limit: u64,
        done: &mut u64,
    ) -> Result<StepEvent, ExecutionError> {
        if self.pc % 4 != 0 {
            return self.step(memory); // Reports the misaligned address.
        }
        // Any other page and any misaligned address differ in these bits.
        while *done < limit && (self.pc ^ page.address) & !(CODE_PAGE as u64 - 4) == 0 {
            let index = self.pc as usize / 4 % WORDS;
            match page.operations[index] {
                Operation::Decoded(instruction) => {
                    let event = self.perform(memory, instruction)?;
                    *done += 1;
                    if event != StepEvent::Continue {
                        return Ok(event);
                    }
                }
                Operation::Extended => {
                    nan_trace::at(self.pc);
                    if !ext::execute(self, memory, page.words[index])? {
                        page.operations[index] = Operation::Unknown;
                        continue;
                    }
                    self.pc = self.pc.wrapping_add(4);
                    *done += 1;
                }
                Operation::Clock => {
                    self.at(*done, |cpu| cpu.step(memory))?;
                    *done += 1;
                }
                Operation::Unknown => {
                    let word = page.words[index];
                    if ext::reads_counter(word) {
                        page.operations[index] = Operation::Clock;
                        continue;
                    }
                    nan_trace::at(self.pc);
                    if ext::execute(self, memory, word)? {
                        self.pc = self.pc.wrapping_add(4);
                        *done += 1;
                        if synchronises(word) {
                            return Ok(StepEvent::Continue);
                        }
                        page.operations[index] = Operation::Extended;
                        continue;
                    }
                    let instruction = decode(self.pc, word)?;
                    if synchronises(word) {
                        let event = self.perform(memory, instruction)?;
                        *done += 1;
                        return Ok(event);
                    }
                    page.operations[index] = Operation::Decoded(instruction);
                }
            }
        }
        Ok(StepEvent::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emulator_memory::Permissions;

    const MOVZ_1: u32 = 0xd280_0020; // mov x0, #1
    const MOVZ_2: u32 = 0xd280_0040; // mov x0, #2
    const SVC: u32 = 0xd400_0001;

    fn memory(words: &[u32]) -> AddressSpace {
        let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        code.resize(CODE_PAGE, 0);
        let mut memory = AddressSpace::default();
        memory
            .map(0x1000, code, Permissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory
    }

    #[test]
    fn changed_and_remapped_code_is_decoded_again() {
        let mut memory = memory(&[MOVZ_1, SVC]);
        let mut cache = DecodeCache::default();
        let mut run = |memory: &mut AddressSpace| {
            let mut cpu = Cpu::new(0x1000, 0);
            let (done, event) = cpu.run(memory, &mut cache, 10);
            assert_eq!(event, Ok(StepEvent::SupervisorCall { immediate: 0 }));
            assert_eq!((done, cpu.pc), (2, 0x1008));
            cpu.x[0]
        };
        assert_eq!(run(&mut memory), 1);
        memory.write_u32(0x1000, MOVZ_2).unwrap();
        assert_eq!(run(&mut memory), 2);
        // Through another mapping of the same bytes.
        let view = memory.pin(0x1000, 0x1000, Permissions::READ_WRITE).unwrap();
        view.write(0, &MOVZ_1.to_le_bytes()).unwrap();
        assert_eq!(run(&mut memory), 1);
        memory.unmap(0x1000, 0x1000).unwrap();
        let mut code = [MOVZ_2, SVC].map(u32::to_le_bytes).concat();
        code.resize(CODE_PAGE, 0);
        memory.map(0x1000, code, Permissions::READ_EXECUTE).unwrap();
        assert_eq!(run(&mut memory), 2);
    }

    #[test]
    fn the_system_counter_follows_the_clock_within_a_run() {
        // mrs x0, cntpct_el0; 192 x nop; mrs x1, cntvct_el0; svc
        let mut words = vec![0xd53b_e020];
        words.extend([0xd503_201f; 192]);
        words.extend([0xd53b_e041, SVC]);
        let mut cache = DecodeCache::default();
        let mut memory = memory(&words);
        // The second time from the decoded page.
        for start in [0, 1_000_000_000, 5_000_000_000] {
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.clock_ns = start;
            assert_eq!(cpu.run(&mut memory, &mut cache, 1000).0, 195);
            assert_eq!(cpu.x[0], start / 1_000_000_000 * 19_200_000);
            assert_eq!(cpu.x[1], cpu.x[0] + 193 * 192 / 10_000);
            assert_eq!(cpu.clock_ns, start);
        }
        // Code that is only partly mapped runs word by word.
        let mut bare = AddressSpace::default();
        let code = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        bare.map(0x1000, code, Permissions::READ_EXECUTE).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run(&mut bare, &mut cache, 1000).1.unwrap();
        assert_eq!((cpu.x[0], cpu.x[1]), (0, 3));
    }

    #[test]
    fn a_store_is_visible_after_instruction_synchronisation() {
        // str w1, [x2]; isb; <replaced>; svc
        let mut memory = memory(&[0xb900_0041, 0xd503_3fdf, MOVZ_1, SVC]);
        let mut cache = DecodeCache::default();
        for (value, expected) in [(MOVZ_1, 1), (MOVZ_2, 2)] {
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.x[1] = u64::from(value);
            cpu.x[2] = 0x1008;
            assert_eq!(cpu.run(&mut memory, &mut cache, 10).0, 4);
            assert_eq!(cpu.x[0], expected);
        }
    }

    #[test]
    fn faults_and_limits_stop_where_single_steps_do() {
        // add x0, x0, #1; b -> next page; ...; ldr x1, [x3] faults there.
        let mut words = vec![0x9100_0400; WORDS + 2];
        words[1] = 0x1400_0000 | (WORDS as u32 - 1);
        words[WORDS + 1] = 0xf940_0061;
        let code = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut memory = AddressSpace::default();
        memory.map(0x1000, code, Permissions::READ_EXECUTE).unwrap();
        let mut cache = DecodeCache::default();
        for limit in 0..6 {
            let (mut stepped, mut ran) = (Cpu::new(0x1000, 0), Cpu::new(0x1000, 0));
            let mut expected = (0, Ok(StepEvent::Continue));
            while expected.0 < limit && expected.1.is_ok() {
                expected.1 = stepped.step(&mut memory);
                expected.0 += u64::from(expected.1.is_ok());
            }
            assert_eq!(ran.run(&mut memory, &mut cache, limit), expected);
            assert_eq!(ran, stepped);
        }
        let mut cpu = Cpu::new(0x1002, 0);
        assert!(cpu.run(&mut memory, &mut cache, 1).1.is_err());
    }
}
