//! Original Maxwell 3D macro method expander (MME) model.
//!
//! The 3D class exposes a small macro processor: guests upload instruction
//! words (LOAD_MME_INSTRUCTION_RAM*), a start-address table
//! (LOAD_MME_START_ADDRESS_RAM*), then call macro `n` by writing its first
//! parameter to `0x3800 + 8n` and further parameters to `0x3804 + 8n`. A
//! macro reads parameters and 3D registers and emits method writes.
//!
//! This model expands macro calls into plain method writes before execution,
//! so the method executor never sees MME methods. It keeps a 3D register file
//! (last written values) for macro register reads. Behaviour follows the
//! publicly documented MME instruction format; no vendor or emulator code is
//! used. Unknown encodings, parameter underflow, runaway macros and replay
//! shadow mode fail explicitly.
use crate::{ExecutionError, MethodWrite};

const LOAD_INSTRUCTION_POINTER: u32 = 0x114;
const LOAD_INSTRUCTION: u32 = 0x118;
const LOAD_START_POINTER: u32 = 0x11c;
const LOAD_START: u32 = 0x120;
const SHADOW_RAM_CONTROL: u32 = 0x124;
const VIEWPORTS: usize = 16;
/// Of the first viewport, which the others follow at 32 and 16 bytes.
const VIEWPORT_SWIZZLE: u32 = 0xa18;
const VIEWPORT_FAR: u32 = 0xc0c;
const SHADOW_TRACK: u32 = 0;
const SHADOW_TRACK_WITH_FILTER: u32 = 1;
const SHADOW_PASSTHROUGH: u32 = 2;
const SHADOW_REPLAY: u32 = 3;
/// First macro call method (byte offset); 128 macros, two methods each.
pub const MACRO_BASE: u32 = 0x3800;
const MACRO_END: u32 = 0x4000;
/// Instruction RAM words and start-address table entries.
pub const INSTRUCTION_WORDS: usize = 0x2000;
pub const MACRO_COUNT: usize = 0x80;
/// 3D register file words visible to macro reads (below the macro range).
const REGISTER_WORDS: usize = (MACRO_BASE / 4) as usize;
/// Instructions one call may execute before it is treated as runaway.
pub const STEP_LIMIT: usize = 1 << 20;
/// Writes one submit may produce through macros.
const EMIT_LIMIT: usize = 1 << 21;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacroError {
    InstructionPointer(u32),
    StartPointer(u32),
    UnloadedMacro(u32),
    ProgramCounter(u32),
    ParameterUnderflow { macro_index: u32, pc: u32 },
    UnsupportedOperation { pc: u32, word: u32 },
    BranchInDelaySlot { pc: u32 },
    ReadOutOfRange { pc: u32, register: u32 },
    SendOutOfRange { pc: u32, method: u32 },
    StepLimit(u32),
    EmitLimit,
    ParameterWithoutCall(u32),
    ShadowMode(u32),
    UnsupportedFirmwareWrite,
}

// Tegra masked PGRAPH write mailbox. Protocol reference: devkitPro/deko3d
// source/maxwell/pgraph.mme. All addresses here index private emulated
// state. No guest word is ever treated as a host pointer or MMIO operation.
const MAILBOX: usize = 0x3400 / 4;
const WRITE_PGRAPH: u32 = 0x2310;
#[derive(Clone, Debug, Default)]
struct Pgraph {
    words: std::collections::BTreeMap<u32, u32>,
    args: u8,
}
impl Pgraph {
    fn send(&mut self, offset: u32, data: u32, regs: &mut [u32]) -> Result<(), MacroError> {
        if offset == 0x3400 {
            self.args = u8::from(data == 0);
        } else if matches!(offset, 0x3404 | 0x3408) {
            self.args |= 1 << ((offset - 0x3400) / 4);
        } else if offset == WRITE_PGRAPH {
            let value = regs[MAILBOX + 1];
            let mask = regs[MAILBOX + 2];
            // Only the initialization fields that have a materialized
            // software equivalent. Reject other registers and reserved bits.
            let allowed = match data {
                0x404468 => 0x3fff_ffff,
                0x418800 => 0x0180_0001,
                0x418e40 | 0x418e58 | 0x418e5c | 0x418e60 | 0x418e64 | 0x418e68 => u32::MAX,
                0x418e44 => 0xfff,
                0x418e6c => 0xffff,
                0x419a04 => 3,
                0x419a08 => 16,
                0x419f78 => 8,
                _ => 0,
            };
            if self.args != 7
                || regs[MAILBOX] != 0
                || mask == 0
                || mask & !allowed != 0
                || value & !mask != 0
            {
                return Err(MacroError::UnsupportedFirmwareWrite);
            }
            let word = self.words.entry(data).or_default();
            *word = (*word & !mask) | value;
            self.args = 0;
            regs[MAILBOX] = 1;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MacroState {
    /// Subchannels bound to the 3D class.
    threed: [bool; 8],
    code: Box<[u32]>,
    starts: Box<[Option<u32>]>,
    instruction_pointer: u32,
    start_pointer: u32,
    registers: Box<[u32]>,
    shadow_mode: u32,
    pgraph: Pgraph,
}
impl Default for MacroState {
    fn default() -> Self {
        Self {
            threed: [false; 8],
            code: vec![0; INSTRUCTION_WORDS].into(),
            starts: vec![None; MACRO_COUNT].into(),
            instruction_pointer: 0,
            start_pointer: 0,
            registers: reset_registers(),
            shadow_mode: SHADOW_TRACK,
            pgraph: Pgraph::default(),
        }
    }
}

/// What macros read, and what replay sends, for registers never written. Only
/// those whose value after a reset is not zero and matters to a draw.
fn reset_registers() -> Box<[u32]> {
    let mut all = vec![0; REGISTER_WORDS];
    for viewport in 0..VIEWPORTS {
        // X, Y, Z and W stay what they are, and depths end at one.
        all[(VIEWPORT_SWIZZLE / 4) as usize + 8 * viewport] = 0x6420;
        all[(VIEWPORT_FAR / 4) as usize + 4 * viewport] = 1f32.to_bits();
    }
    all.into()
}

struct PendingCall {
    subchannel: u8,
    index: u32,
    parameters: Vec<u32>,
}

impl MacroState {
    /// Expand MME uploads and macro calls on 3D subchannels. Everything else
    /// passes through in order. The state is updated in place; callers keep
    /// a copy for rollback.
    pub(crate) fn expand(
        &mut self,
        writes: &[MethodWrite],
    ) -> Result<Vec<MethodWrite>, ExecutionError> {
        let mut out = Vec::with_capacity(writes.len());
        let mut pending: Option<PendingCall> = None;
        for &write in writes {
            let sub = usize::from(write.subchannel);
            let offset = write.method_byte_offset();
            if offset == 0 {
                self.threed[sub] = write.data == crate::MAXWELL_B;
            }
            if !self.threed[sub] || offset == 0 {
                self.finish(&mut pending, &mut out)?;
                out.push(write);
                continue;
            }
            if (MACRO_BASE..MACRO_END).contains(&offset) {
                let index = (offset - MACRO_BASE) / 8;
                if offset % 8 == 0 {
                    self.finish(&mut pending, &mut out)?;
                    pending = Some(PendingCall {
                        subchannel: write.subchannel,
                        index,
                        parameters: vec![write.data],
                    });
                } else {
                    match pending.as_mut() {
                        Some(call) if call.subchannel == write.subchannel => {
                            call.parameters.push(write.data);
                        }
                        _ => return Err(macro_error(MacroError::ParameterWithoutCall(offset))),
                    }
                }
                continue;
            }
            self.finish(&mut pending, &mut out)?;
            self.write_register(write, &mut out)?;
        }
        self.finish(&mut pending, &mut out)?;
        Ok(out)
    }

    fn finish(
        &mut self,
        pending: &mut Option<PendingCall>,
        out: &mut Vec<MethodWrite>,
    ) -> Result<(), ExecutionError> {
        let Some(call) = pending.take() else {
            return Ok(());
        };
        // A macro can poll its own completion and emit several calls.
        // Replay the ordered sends from the original mailbox snapshot.
        let saved: [u32; 3] = self.registers[MAILBOX..MAILBOX + 3].try_into().unwrap();
        let emitted = self.run(&call).map_err(macro_error)?;
        self.registers[MAILBOX..MAILBOX + 3].copy_from_slice(&saved);
        for write in emitted {
            self.write_register(write, out)?;
        }
        Ok(())
    }

    /// Handle a plain (non-call) 3D write: MME upload methods are consumed,
    /// other writes update the register file and are forwarded.
    fn write_register(
        &mut self,
        write: MethodWrite,
        out: &mut Vec<MethodWrite>,
    ) -> Result<(), ExecutionError> {
        let offset = write.method_byte_offset();
        match offset {
            LOAD_INSTRUCTION_POINTER => self.instruction_pointer = write.data,
            LOAD_INSTRUCTION => {
                let slot =
                    self.code
                        .get_mut(self.instruction_pointer as usize)
                        .ok_or(macro_error(MacroError::InstructionPointer(
                            self.instruction_pointer,
                        )))?;
                *slot = write.data;
                self.instruction_pointer += 1;
            }
            LOAD_START_POINTER => self.start_pointer = write.data,
            LOAD_START => {
                let slot = self
                    .starts
                    .get_mut(self.start_pointer as usize)
                    .ok_or(macro_error(MacroError::StartPointer(self.start_pointer)))?;
                *slot = Some(write.data);
                self.start_pointer += 1;
            }
            SHADOW_RAM_CONTROL => {
                // 0 track: writes update the shadow; 2 passthrough: writes
                // bypass it; 3 replay: writes send the shadowed value instead
                // of their data. 1 track-with-filter is modelled as track:
                // its filter (which methods skip the shadow) is not known,
                // so a later READ of a filtered method could differ.
                self.shadow_mode = match write.data {
                    SHADOW_TRACK | SHADOW_TRACK_WITH_FILTER => SHADOW_TRACK,
                    SHADOW_PASSTHROUGH | SHADOW_REPLAY => write.data,
                    _ => return Err(macro_error(MacroError::ShadowMode(write.data))),
                };
            }
            _ => {
                let mut write = write;
                if let Some(slot) = self.registers.get_mut((offset / 4) as usize) {
                    match self.shadow_mode {
                        SHADOW_TRACK => *slot = write.data,
                        SHADOW_REPLAY => write.data = *slot,
                        _ => {}
                    }
                }
                if offset == VIEWPORT_SWIZZLE && write.data == 0 {
                    // Every component would be X. Where that comes from
                    // tells whether it is meant.
                    crate::layered::note(match self.shadow_mode {
                        SHADOW_REPLAY => "swizzle-zero-replayed",
                        _ => "swizzle-zero-sent",
                    });
                }
                if offset == WRITE_PGRAPH || (0x3400..=0x3408).contains(&offset) {
                    if self.shadow_mode != SHADOW_TRACK && offset == WRITE_PGRAPH {
                        return Err(macro_error(MacroError::UnsupportedFirmwareWrite));
                    }
                    if self.shadow_mode == SHADOW_TRACK {
                        self.pgraph
                            .send(offset, write.data, &mut self.registers)
                            .map_err(macro_error)?;
                    }
                    if offset == WRITE_PGRAPH {
                        return Ok(());
                    }
                }
                // SET_MME_SHADOW_SCRATCH belongs solely to the MME register
                // file. A scratch write has no raster or surface side effects.
                if (0x3400..0x3800).contains(&offset) {
                    return Ok(());
                }
                if out.len() >= EMIT_LIMIT {
                    return Err(macro_error(MacroError::EmitLimit));
                }
                out.push(write);
            }
        }
        Ok(())
    }

    /// Interpret one macro call. Register reads see every earlier write of
    /// the stream, including this macro's own sends (the shadow RAM tracks
    /// writes as they happen).
    fn run(&mut self, call: &PendingCall) -> Result<Vec<MethodWrite>, MacroError> {
        let start =
            self.starts[call.index as usize].ok_or(MacroError::UnloadedMacro(call.index))?;
        let code = &self.code;
        let track = self.shadow_mode == SHADOW_TRACK;
        let mut machine = Machine {
            track,
            pgraph: self.pgraph.clone(),
            registers: &mut self.registers,
            regs: [0; 8],
            carry: false,
            method: 0,
            parameters: &call.parameters,
            next_parameter: 1,
            index: call.index,
            subchannel: call.subchannel,
            emitted: Vec::new(),
        };
        machine.regs[1] = call.parameters[0];
        let mut pc = start;
        let mut delay: Option<u32> = None; // branch target after the delay slot
        let mut exiting = false;
        for _ in 0..STEP_LIMIT {
            let word = *code
                .get(pc as usize)
                .ok_or(MacroError::ProgramCounter(pc))?;
            let in_delay_slot = delay.is_some() || exiting;
            let mut next = pc.wrapping_add(1);
            let mut exit_bit = word & 0x80 != 0;
            match word & 7 {
                7 => {
                    if in_delay_slot {
                        return Err(MacroError::BranchInDelaySlot { pc });
                    }
                    let value = machine.regs[field(word, 11, 3) as usize];
                    let if_not_zero = word & 0x10 != 0;
                    let taken = (value != 0) == if_not_zero;
                    if taken {
                        let target = pc.wrapping_add(immediate(word) as u32);
                        exit_bit = false;
                        if word & 0x20 != 0 {
                            next = target; // no delay slot
                        } else {
                            // A taken branch does not exit; its exit bit
                            // only ends a loop that falls through (NVN uses
                            // "loop while rN != 0, else exit").
                            delay = Some(target);
                            pc = next;
                            continue;
                        }
                    }
                }
                op => {
                    let result = machine.operate(pc, word, op)?;
                    machine.assign(pc, word, result)?;
                }
            }
            if let Some(target) = delay.take() {
                next = target;
            }
            if exiting {
                return Ok(machine.emitted);
            }
            if exit_bit {
                exiting = true;
            }
            pc = next;
        }
        Err(MacroError::StepLimit(call.index))
    }
}

struct Machine<'a> {
    /// Whether sends update the shadow during the macro (track mode).
    track: bool,
    pgraph: Pgraph,
    registers: &'a mut [u32],
    regs: [u32; 8],
    carry: bool,
    /// Method address register: bits 0..12 method word, 12..18 increment.
    method: u32,
    parameters: &'a [u32],
    next_parameter: usize,
    index: u32,
    subchannel: u8,
    emitted: Vec<MethodWrite>,
}
impl Machine<'_> {
    fn operate(&mut self, pc: u32, word: u32, op: u32) -> Result<u32, MacroError> {
        let a = self.regs[field(word, 11, 3) as usize];
        let b = self.regs[field(word, 14, 3) as usize];
        let src_bit = field(word, 17, 5);
        let size = field(word, 22, 5);
        let dst_bit = field(word, 27, 5);
        let mask = if size == 0 {
            0
        } else {
            u32::MAX >> (32 - size)
        };
        Ok(match op {
            0 => {
                let (value, carry) = match field(word, 17, 5) {
                    0 => add(a, b, false),
                    1 => add(a, b, self.carry),
                    2 => add(a, !b, true),
                    3 => add(a, !b, self.carry),
                    8 => (a ^ b, self.carry),
                    9 => (a | b, self.carry),
                    10 => (a & b, self.carry),
                    11 => (a & !b, self.carry),
                    12 => (!(a & b), self.carry),
                    _ => return Err(MacroError::UnsupportedOperation { pc, word }),
                };
                self.carry = carry;
                value
            }
            1 => a.wrapping_add(immediate(word) as u32),
            2 => (a & !(mask << dst_bit)) | (((b >> src_bit) & mask) << dst_bit),
            3 => b
                .checked_shr(a)
                .map_or(0, |v| (v & mask).checked_shl(dst_bit).unwrap_or(0)),
            4 => (b.checked_shr(src_bit).unwrap_or(0) & mask)
                .checked_shl(a)
                .unwrap_or(0),
            5 => {
                let register = a.wrapping_add(immediate(word) as u32);
                *self
                    .registers
                    .get(register as usize)
                    .ok_or(MacroError::ReadOutOfRange { pc, register })?
            }
            _ => return Err(MacroError::UnsupportedOperation { pc, word }),
        })
    }

    fn fetch(&mut self, pc: u32) -> Result<u32, MacroError> {
        let value =
            *self
                .parameters
                .get(self.next_parameter)
                .ok_or(MacroError::ParameterUnderflow {
                    macro_index: self.index,
                    pc,
                })?;
        self.next_parameter += 1;
        Ok(value)
    }

    fn send(&mut self, pc: u32, value: u32) -> Result<(), MacroError> {
        let method = self.method & 0xfff;
        if method * 4 >= MACRO_BASE {
            return Err(MacroError::SendOutOfRange { pc, method });
        }
        if self.track {
            if let Some(slot) = self.registers.get_mut(method as usize) {
                *slot = value;
            }
        }
        if self.track {
            self.pgraph.send(method * 4, value, self.registers)?;
        }
        self.emitted.push(MethodWrite {
            subchannel: self.subchannel,
            method_word: method as u16,
            data: value,
        });
        if self.emitted.len() > EMIT_LIMIT {
            return Err(MacroError::EmitLimit);
        }
        let increment = (self.method >> 12) & 0x3f;
        self.method = (self.method & !0xfff) | ((method + increment) & 0xfff);
        Ok(())
    }

    fn assign(&mut self, pc: u32, word: u32, result: u32) -> Result<(), MacroError> {
        let dst = field(word, 8, 3) as usize;
        let value = match field(word, 4, 3) {
            0 => self.fetch(pc)?,
            1 => result,
            2 => {
                self.method = result;
                result
            }
            3 => {
                let fetched = self.fetch(pc)?;
                self.send(pc, result)?;
                fetched
            }
            4 => {
                self.send(pc, result)?;
                result
            }
            5 => {
                self.method = result;
                self.fetch(pc)?
            }
            // PARMSEND stores the computed method word in the destination
            // and emits the next parameter. Only MADDRSEND uses bits 12..17.
            6 => {
                self.method = result;
                let parameter = self.fetch(pc)?;
                self.send(pc, parameter)?;
                result
            }
            _ => {
                self.method = result;
                self.send(pc, (result >> 12) & 0x3f)?;
                result
            }
        };
        if dst != 0 {
            self.regs[dst] = value;
        }
        Ok(())
    }
}

fn field(word: u32, shift: u32, bits: u32) -> u32 {
    (word >> shift) & ((1 << bits) - 1)
}
/// Signed 18-bit immediate in bits 14..32.
fn immediate(word: u32) -> i32 {
    (word as i32) >> 14
}
fn add(a: u32, b: u32, carry_in: bool) -> (u32, bool) {
    let sum = u64::from(a) + u64::from(b) + u64::from(carry_in);
    (sum as u32, sum >> 32 != 0)
}
fn macro_error(error: MacroError) -> ExecutionError {
    ExecutionError::Macro(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDI: u32 = 1;
    const MOVE: u32 = 1;
    const SET_METHOD: u32 = 2;
    const SEND: u32 = 4;
    const FETCH: u32 = 0;
    const EXIT: u32 = 0x80;

    fn imm(assign: u32, dst: u32, a: u32, value: i32) -> u32 {
        ADDI | assign << 4 | dst << 8 | a << 11 | ((value as u32) << 14)
    }
    fn alu(assign: u32, dst: u32, a: u32, b: u32, op: u32) -> u32 {
        assign << 4 | dst << 8 | a << 11 | b << 14 | op << 17
    }
    fn branch(a: u32, not_zero: bool, offset: i32) -> u32 {
        7 | u32::from(not_zero) << 4 | 0x20 | a << 11 | ((offset as u32) << 14)
    }
    fn w(method: u32, data: u32) -> MethodWrite {
        MethodWrite {
            subchannel: 0,
            method_word: (method / 4) as u16,
            data,
        }
    }
    fn upload(index: u32, code: &[u32]) -> Vec<MethodWrite> {
        let mut writes = vec![w(0, crate::MAXWELL_B), w(0x114, 0x40 * index)];
        writes.extend(code.iter().map(|&c| w(0x118, c)));
        writes.extend([w(0x11c, index), w(0x120, 0x40 * index)]);
        writes
    }
    fn data(out: &[MethodWrite]) -> Vec<(u32, u32)> {
        out.iter()
            .skip(1)
            .map(|w| (w.method_byte_offset(), w.data))
            .collect()
    }
    /// ALU add r0 + r0, moved into r0: no effect.
    const NOP: u32 = MOVE << 4;

    #[test]
    fn parameter_send_consumes_one_argument_and_keeps_method_in_destination() {
        let mut state = MacroState::default();
        let mut m = upload(
            0,
            &[
                imm(6, 2, 0, 0x1810),
                alu(SEND, 0, 2, 0, 0),
                imm(7, 0, 0, 0x2814) | EXIT,
                NOP,
            ],
        );
        m.extend([w(MACRO_BASE, 0), w(MACRO_BASE + 4, 0x11)]);
        assert_eq!(
            data(&state.expand(&m).unwrap()),
            [(0x2040, 0x11), (0x2044, 0x1810), (0x2050, 2)]
        );
        m.pop();
        assert!(matches!(
            state.expand(&m),
            Err(ExecutionError::Macro(MacroError::ParameterUnderflow { .. }))
        ));
    }

    #[test]
    fn sends_parameters_with_method_increment() {
        let mut state = MacroState::default();
        let mut writes = upload(
            0,
            &[
                imm(SET_METHOD, 0, 0, 0x400 | 1 << 12),
                alu(SEND, 0, 1, 0, 0),
                imm(FETCH, 3, 0, 0),
                alu(SEND, 0, 3, 0, 0) | EXIT,
                NOP,
            ],
        );
        writes.extend([w(0x3800, 11), w(0x3804, 22), w(0x2000, 5)]);
        let out = state.expand(&writes).unwrap();
        assert_eq!(data(&out), [(0x1000, 11), (0x1004, 22), (0x2000, 5)]);
        assert_eq!(state.registers[0x401], 22);
    }

    #[test]
    fn firmware_masks_merge_and_invalid_calls_never_acknowledge() {
        let mut state = MacroState::default();
        let mut setup = vec![w(0, crate::MAXWELL_B)];
        for (v, m) in [(0x45, 0xff), (0xb0, 0xf0)] {
            setup.extend([
                w(0x3400, 0),
                w(0x3404, v),
                w(0x3408, m),
                w(WRITE_PGRAPH, 0x418e58),
            ]);
        }
        assert!(data(&state.expand(&setup).unwrap()).is_empty());
        assert_eq!(state.pgraph.words[&0x418e58], 0xb5);
        assert_eq!(state.registers[MAILBOX], 1);
        for (addr, value, mask) in [
            (0, 1, 1),
            (0x418e44, 0, 0x1000),
            (0x418e58, 1, 0),
            (0x418e58, 8, 1),
        ] {
            let mut copy = state.clone();
            assert!(copy
                .expand(&[
                    w(0x3400, 0),
                    w(0x3404, value),
                    w(0x3408, mask),
                    w(WRITE_PGRAPH, addr)
                ])
                .is_err());
            assert_eq!(copy.registers[MAILBOX], 0);
            assert_eq!(copy.pgraph.words, state.pgraph.words);
        }
        assert!(state.expand(&[w(WRITE_PGRAPH, 0x418e58)]).is_err());
    }

    #[test]
    fn macro_observes_mailbox_completion_before_next_read() {
        let mut state = MacroState::default();
        let mut m = upload(
            0,
            &[
                imm(SET_METHOD, 0, 0, 0x8c4),
                alu(SEND, 0, 1, 0, 0),
                imm(MOVE, 2, 0, 0xd00) | 5,
                imm(SET_METHOD, 0, 0, 0x500),
                alu(SEND, 0, 2, 0, 0) | EXIT,
                NOP,
            ],
        );
        m.extend([
            w(0x3400, 0),
            w(0x3404, 3),
            w(0x3408, 3),
            w(MACRO_BASE, 0x419a04),
        ]);
        assert_eq!(data(&state.expand(&m).unwrap()), [(0x1400, 1)]);
        assert_eq!(state.pgraph.words[&0x419a04], 3);
    }

    #[test]
    fn scratch_registers_are_readable_without_emitting_raster_state() {
        let mut state = MacroState::default();
        let mut writes = upload(
            0,
            &[
                imm(SET_METHOD, 0, 0, 0x500),
                imm(MOVE, 2, 0, 0x346c / 4) | 5,
                alu(SEND, 0, 2, 0, 0) | EXIT,
                NOP,
            ],
        );
        writes.extend([w(0x346c, 41), w(0x346c, 42)]);
        assert!(data(&state.expand(&writes).unwrap()).is_empty());
        let out = state.expand(&[w(0x3800, 0)]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].method_byte_offset(), out[0].data), (0x1400, 42));
    }

    #[test]
    fn branches_loop_and_read_registers() {
        let mut state = MacroState::default();
        let mut writes = upload(
            1,
            &[
                imm(SET_METHOD, 0, 0, 0x500),
                imm(SEND, 1, 1, -1),
                branch(1, true, -1),
                imm(MOVE, 2, 0, 0x480) | 5, // READ register 0x480 into r2
                alu(SEND, 0, 2, 0, 0) | EXIT,
                NOP,
            ],
        );
        writes.extend([w(0x1200, 77), w(0x3808, 3)]);
        let out = state.expand(&writes).unwrap();
        assert_eq!(
            data(&out),
            [
                (0x1200, 77),
                (0x1400, 2),
                (0x1400, 1),
                (0x1400, 0),
                (0x1400, 77)
            ]
        );
    }

    #[test]
    fn branch_with_exit_loops_then_exits_when_not_taken() {
        let mut state = MacroState::default();
        // Z-A pattern: send, decrement, "if r1 != 0 goto -2 (delay slot) else exit".
        let delayed = |offset: i32| 7 | 1 << 4 | EXIT | 1 << 11 | ((offset as u32) << 14);
        let mut writes = upload(
            3,
            &[
                imm(SET_METHOD, 0, 0, 0x700),
                imm(SEND, 1, 1, -1),
                delayed(-1),
                imm(SEND, 0, 0, 9),    // delay slot: runs on every iteration
                imm(SEND, 0, 0, 0x55), // must not run
            ],
        );
        writes.push(w(0x3818, 2));
        let out = state.expand(&writes).unwrap();
        assert_eq!(
            data(&out),
            [(0x1c00, 1), (0x1c00, 9), (0x1c00, 0), (0x1c00, 9)]
        );
    }

    #[test]
    fn alu_carry_and_bitfields() {
        let mut state = MacroState::default();
        let mut writes = upload(
            2,
            &[
                imm(SET_METHOD, 0, 0, 0x600 | 1 << 12),
                imm(FETCH, 2, 0, 0),   // r2 = 0xffff_ffff
                alu(MOVE, 3, 2, 1, 0), // r3 = r2 + r1 (carry)
                alu(SEND, 0, 0, 0, 1), // 0 + 0 + carry = 1
                // r4 = bitfield insert: r1 bits [4..8) into r0 at bit 8
                2 | MOVE << 4 | 4 << 8 | 0 << 11 | 1 << 14 | 4 << 17 | 4 << 22 | 8 << 27,
                alu(SEND, 0, 4, 0, 0),
                alu(SEND, 0, 2, 1, 2) | EXIT, // r2 - r1
                NOP,
            ],
        );
        writes.extend([w(0x3810, 0x35), w(0x3814, 0xffff_ffff)]);
        let out = state.expand(&writes).unwrap();
        assert_eq!(
            data(&out),
            [(0x1800, 1), (0x1804, 0x300), (0x1808, 0xffff_ffca)]
        );
    }

    #[test]
    fn failures_are_explicit() {
        let run = |code: &[u32], call: &[MethodWrite]| {
            let mut state = MacroState::default();
            let mut writes = upload(0, code);
            writes.extend_from_slice(call);
            state.expand(&writes).unwrap_err()
        };
        let exit = [imm(FETCH, 2, 0, 0) | EXIT, NOP];
        assert_eq!(
            run(&exit, &[w(0x3800, 1)]),
            ExecutionError::Macro(MacroError::ParameterUnderflow {
                macro_index: 0,
                pc: 0
            })
        );
        assert_eq!(
            run(&exit, &[w(0x3808, 1)]),
            ExecutionError::Macro(MacroError::UnloadedMacro(1))
        );
        assert_eq!(
            run(&[branch(0, false, 0)], &[w(0x3800, 1)]),
            ExecutionError::Macro(MacroError::StepLimit(0))
        );
        assert_eq!(
            run(&exit, &[w(0x3804, 1)]),
            ExecutionError::Macro(MacroError::ParameterWithoutCall(0x3804))
        );
        assert_eq!(
            run(&exit, &[w(0x124, 4)]),
            ExecutionError::Macro(MacroError::ShadowMode(4))
        );
        assert_eq!(
            run(&[imm(MOVE, 0, 0, 0xe00) | 5 | EXIT, NOP], &[w(0x3800, 1)]),
            ExecutionError::Macro(MacroError::ReadOutOfRange {
                pc: 0,
                register: 0xe00
            })
        );
    }

    #[test]
    fn non_threed_subchannels_pass_through() {
        let mut state = MacroState::default();
        let writes = [w(0, crate::MAXWELL_COMPUTE_B), w(0x3800, 1), w(0x118, 2)];
        assert_eq!(state.expand(&writes).unwrap(), writes);
    }

    #[test]
    fn shadow_ram_track_passthrough_and_replay() {
        let mut state = MacroState::default();
        let writes = [
            w(0, crate::MAXWELL_B),
            w(0x1000, 5),  // track: shadow 5
            w(0x124, 2),   // passthrough
            w(0x1000, 9),  // forwarded, shadow stays 5
            w(0x124, 3),   // replay
            w(0x1000, 77), // sends the shadowed 5
            w(0x124, 0),
            w(0x1000, 6),
        ];
        let out = state.expand(&writes).unwrap();
        assert_eq!(
            data(&out),
            [(0x1000, 5), (0x1000, 9), (0x1000, 5), (0x1000, 6)]
        );
        assert_eq!(state.registers[0x400], 6);
    }

    #[test]
    fn replay_sends_reset_values_for_what_was_never_written() {
        let mut state = MacroState::default();
        let writes = [
            w(0, crate::MAXWELL_B),
            w(0x124, 3),
            w(0xa18, 0),
            w(0xbf8, 0),
            w(0xc0c, 0),
            w(0xcfc, 0),
            w(0xc08, 7),
            w(0x124, 0),
            w(0xa18, 0), // meant, so kept
        ];
        let one = 1f32.to_bits();
        assert_eq!(
            data(&state.expand(&writes).unwrap()),
            [
                (0xa18, 0x6420),
                (0xbf8, 0x6420),
                (0xc0c, one),
                (0xcfc, one),
                (0xc08, 0),
                (0xa18, 0)
            ]
        );
    }
}
