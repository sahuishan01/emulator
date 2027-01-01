//! What guest code and its stubs share with the emulator. The layout is part
//! of the generated code.
use emulator_a64::Cpu;

/// Registers of a guest thread that is not running.
#[repr(C, align(16))]
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Condition flags at their place in `NZCV`.
    pub nzcv: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub v: [u128; 32],
    /// Why guest code was left, see [`crate::patch::Exit`].
    pub exit: u64,
    /// Where the stub goes on after that, with the address of this in `x16`.
    /// Zero if only a signal return can continue at `pc`.
    pub resume: u64,
    /// Address of the access that failed.
    pub fault: u64,
    /// The emulator's stack pointer while guest code runs.
    pub host_sp: u64,
}
pub mod offset {
    use super::Context;
    use std::mem::offset_of;
    pub const PC: usize = offset_of!(Context, pc);
    pub const TPIDR_EL0: usize = offset_of!(Context, tpidr_el0);
    pub const TPIDRRO_EL0: usize = offset_of!(Context, tpidrro_el0);
    pub const EXIT: usize = offset_of!(Context, exit);
    pub const RESUME: usize = offset_of!(Context, resume);
    pub const SP: usize = offset_of!(Context, sp);
    pub const NZCV: usize = offset_of!(Context, nzcv);
    pub const FPCR: usize = offset_of!(Context, fpcr);
    pub const FPSR: usize = offset_of!(Context, fpsr);
    pub const V: usize = offset_of!(Context, v);
    pub const HOST_SP: usize = offset_of!(Context, host_sp);
    pub const X16: usize = offset_of!(Context, x) + 16 * 8;
}
impl Context {
    pub fn load(&mut self, cpu: &Cpu) {
        self.x = cpu.x;
        self.sp = cpu.sp;
        self.pc = cpu.pc;
        let flags = [
            cpu.nzcv.negative,
            cpu.nzcv.zero,
            cpu.nzcv.carry,
            cpu.nzcv.overflow,
        ];
        self.nzcv = flags
            .iter()
            .fold(0, |bits, &flag| bits << 1 | u64::from(flag))
            << 28;
        self.tpidr_el0 = cpu.tpidr_el0;
        self.tpidrro_el0 = cpu.tpidrro_el0;
        self.fpcr = cpu.fpcr.into();
        self.fpsr = cpu.fpsr.into();
        self.v = cpu.v;
    }
    /// The clock is left alone, and no reservation survives.
    pub fn store(&self, cpu: &mut Cpu) {
        cpu.x = self.x;
        cpu.sp = self.sp;
        cpu.pc = self.pc;
        let flag = |bit: u32| self.nzcv >> bit & 1 != 0;
        cpu.nzcv.negative = flag(31);
        cpu.nzcv.zero = flag(30);
        cpu.nzcv.carry = flag(29);
        cpu.nzcv.overflow = flag(28);
        cpu.tpidr_el0 = self.tpidr_el0;
        cpu.tpidrro_el0 = self.tpidrro_el0;
        cpu.fpcr = self.fpcr as u32;
        cpu.fpsr = self.fpsr as u32;
        cpu.v = self.v;
        cpu.clear_exclusive();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registers_survive_the_way_in_and_out() {
        let mut cpu = Cpu::new(0x1000, 0x2000);
        for (i, x) in cpu.x.iter_mut().enumerate() {
            *x = 1 << i;
        }
        for (i, v) in cpu.v.iter_mut().enumerate() {
            *v = 3 << (i * 3);
        }
        (cpu.fpcr, cpu.fpsr) = (1 << 22, 1 << 27);
        (cpu.tpidr_el0, cpu.tpidrro_el0) = (5, 6);
        for flags in 0..16_u32 {
            cpu.nzcv.negative = flags & 8 != 0;
            cpu.nzcv.zero = flags & 4 != 0;
            cpu.nzcv.carry = flags & 2 != 0;
            cpu.nzcv.overflow = flags & 1 != 0;
            let mut context = Context::default();
            context.load(&cpu);
            assert_eq!(context.nzcv, u64::from(flags) << 28);
            let mut back = Cpu::default();
            context.store(&mut back);
            assert_eq!(back, cpu);
        }
    }
}
