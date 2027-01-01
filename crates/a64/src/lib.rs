//! Original A64 interpreter subset. This is not a complete Arm or Switch implementation.

use emulator_memory::{AddressSpace, MemoryError};
use std::fmt;

mod crypto;
mod decoded;
mod ext;
mod nan_trace;

pub use decoded::DecodeCache;
pub use ext::{counter_ticks, COUNTER_FREQUENCY_HZ};
pub use nan_trace::{nan_sites, NanSite};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nzcv {
    pub negative: bool,
    pub zero: bool,
    pub carry: bool,
    pub overflow: bool,
}

impl Nzcv {
    fn holds(self, condition: u8) -> bool {
        let result = match condition >> 1 {
            0 => self.zero,
            1 => self.carry,
            2 => self.negative,
            3 => self.overflow,
            4 => self.carry && !self.zero,
            5 => self.negative == self.overflow,
            6 => !self.zero && self.negative == self.overflow,
            7 => true,
            _ => unreachable!("condition comes from a four-bit instruction field"),
        };
        if condition & 1 != 0 && condition != 15 {
            !result
        } else {
            result
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Width {
    W32,
    X64,
}

impl Width {
    fn mask(self) -> u64 {
        match self {
            Self::W32 => u32::MAX as u64,
            Self::X64 => u64::MAX,
        }
    }
    fn sign(self) -> u64 {
        match self {
            Self::W32 => 1 << 31,
            Self::X64 => 1 << 63,
        }
    }
    fn bytes(self) -> u64 {
        match self {
            Self::W32 => 4,
            Self::X64 => 8,
        }
    }
    fn bits(self) -> u8 {
        match self {
            Self::W32 => 32,
            Self::X64 => 64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Instruction {
    Nop,
    ClearExclusive,
    ReadThreadLocal {
        rd: u8,
    },
    Movz {
        width: Width,
        rd: u8,
        value: u64,
    },
    MoveWide {
        width: Width,
        rd: u8,
        value: u64,
        mask: u64,
        operation: u8,
    },
    PcRelative {
        rd: u8,
        displacement: i64,
        page: bool,
    },
    AddSub {
        width: Width,
        rd: u8,
        rn: u8,
        immediate: u64,
        subtract: bool,
        flags: bool,
    },
    AddSubRegister {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        shift: u8,
        amount: u8,
        subtract: bool,
        flags: bool,
    },
    AddSubExtended {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        option: u8,
        amount: u8,
        subtract: bool,
        flags: bool,
    },
    LogicalRegister {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        shift: u8,
        amount: u8,
        op: u8, // 0 = AND, 1 = BIC, 2 = ORR, 3 = ORN, 4 = EOR, 5 = EON, 6 = ANDS, 7 = BICS
    },
    Bitfield {
        width: Width,
        rd: u8,
        rn: u8,
        immr: u8,
        imms: u8,
        opc: u8,
    },
    Extract {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        lsb: u8,
    },
    AddSubCarry {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        subtract: bool,
        flags: bool,
    },
    ConditionalCompare {
        width: Width,
        rn: u8,
        rm_or_imm: u8,
        is_imm: bool,
        subtract: bool,
        cond: u8,
        def_nzcv: u8,
    },
    DataProcessing1 {
        width: Width,
        rd: u8,
        rn: u8,
        op: u8,
    },
    /// LDXP / LDAXP / STXP / STLXP: two 32- or 64-bit registers.
    ExclusivePair {
        wide: bool,
        rt: u8,
        rt2: u8,
        rn: u8,
        rs: u8,
        load: bool,
    },
    ExclusiveLoadStore {
        size: u8,
        rt: u8,
        rn: u8,
        rs: u8, // status register for STXR
        load: bool,
    },
    Branch {
        displacement: i64,
        link: bool,
    },
    BranchRegister {
        rn: u8,
        link: bool,
    },
    ConditionalBranch {
        displacement: i64,
        condition: u8,
    },
    CompareBranch {
        width: Width,
        rt: u8,
        displacement: i64,
        nonzero: bool,
    },
    TestBitBranch {
        rt: u8,
        bit_pos: u8,
        displacement: i64,
        nonzero: bool,
    },
    ConditionalSelect {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        cond: u8,
        op: u8,
    },
    Multiply {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        ra: u8,
        sub: bool,
    },
    MultiplyWide {
        rd: u8,
        rn: u8,
        rm: u8,
        ra: u8,
        sub: bool,
        signed: bool,
        high: bool,
    },
    DataProcessing2 {
        width: Width,
        rd: u8,
        rn: u8,
        rm: u8,
        op: u8,
    },
    LogicalImmediate {
        width: Width,
        rd: u8,
        rn: u8,
        imm: u64,
        op: u8,
    },
    Return {
        rn: u8,
    },
    LoadStore {
        size: u8,
        target_width: Width,
        rt: u8,
        rn: u8,
        offset: i64,
        load: bool,
        sign_extend: bool,
        pre_index: bool,
        post_index: bool,
    },
    LoadStoreRegister {
        size: u8,
        target_width: Width,
        rt: u8,
        rn: u8,
        rm: u8,
        option: u8,
        scale: bool,
        load: bool,
        sign_extend: bool,
    },
    LoadStorePair {
        width: Width,
        rt1: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        load: bool,
        sign_extend: bool,
        pre_index: bool,
        post_index: bool,
    },
    SupervisorCall {
        immediate: u16,
    },
    FpData2 {
        double: bool,
        rd: u8,
        rn: u8,
        rm: u8,
        op: u8,
    },
    FpData1 {
        double: bool,
        rd: u8,
        rn: u8,
        op: u8,
    },
    FpCompare {
        double: bool,
        rn: u8,
        rm: u8,
        compare_zero: bool,
    },
    FpMultiplyAdd {
        double: bool,
        rd: u8,
        rn: u8,
        rm: u8,
        ra: u8,
        negate: bool,
        subtract: bool,
    },
    FpLoadStore {
        size: u8,
        rt: u8,
        rn: u8,
        offset: i64,
        load: bool,
        pre_index: bool,
        post_index: bool,
    },
    FpLoadStoreRegister {
        size: u8,
        rt: u8,
        rn: u8,
        rm: u8,
        option: u8,
        scale: bool,
        shift_amount: u8,
        load: bool,
    },
    FpLoadStorePair {
        size: u8,
        rt1: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        load: bool,
        pre_index: bool,
        post_index: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionError {
    Memory(MemoryError),
    UnsupportedInstruction { pc: u64, word: u32 },
    ReservedEncoding { pc: u64, word: u32 },
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(error) => error.fmt(f),
            Self::UnsupportedInstruction { pc, word } => {
                write!(f, "unsupported A64 instruction {word:#010x} at {pc:#x}")
            }
            Self::ReservedEncoding { pc, word } => {
                write!(f, "reserved A64 encoding {word:#010x} at {pc:#x}")
            }
        }
    }
}

impl std::error::Error for ExecutionError {}

impl From<MemoryError> for ExecutionError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEvent {
    Continue,
    SupervisorCall { immediate: u16 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: Nzcv,
    pub tpidrro_el0: u64,
    /// Guest-writable thread pointer (`TPIDR_EL0`).
    pub tpidr_el0: u64,
    /// Time at the start of a [`Cpu::run`], in nanoseconds. The embedder sets it
    /// before every run; within one, each completed instruction adds one.
    /// `CNTPCT_EL0` and `CNTVCT_EL0` show it as [`counter_ticks`].
    pub clock_ns: u64,
    pub v: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    /// Local exclusive monitor: (address, access bytes, value observed by the
    /// load-exclusive). Cleared by CLREX, a store-exclusive and context switches.
    pub exclusive: Option<ExclusiveReservation>,
}

/// Reservation taken by LDXR/LDAXR/LDXP/LDAXP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExclusiveReservation {
    pub address: u64,
    pub bytes: u8,
    pub value: u128,
}

impl Cpu {
    /// Clears the local exclusive monitor (CLREX, exception return, thread switch).
    pub fn clear_exclusive(&mut self) {
        self.exclusive = None;
    }
}

impl Cpu {
    pub fn new(entry: u64, stack_pointer: u64) -> Self {
        Self {
            pc: entry,
            sp: stack_pointer,
            ..Self::default()
        }
    }

    pub fn read_v_u8(&self, index: u8) -> u8 {
        self.v[usize::from(index)] as u8
    }

    pub fn read_v_u16(&self, index: u8) -> u16 {
        self.v[usize::from(index)] as u16
    }

    pub fn read_v_u32(&self, index: u8) -> u32 {
        self.v[usize::from(index)] as u32
    }

    pub fn read_v_f32(&self, index: u8) -> f32 {
        f32::from_bits(self.read_v_u32(index))
    }

    pub fn read_v_u64(&self, index: u8) -> u64 {
        self.v[usize::from(index)] as u64
    }

    pub fn read_v_f64(&self, index: u8) -> f64 {
        f64::from_bits(self.read_v_u64(index))
    }

    pub fn read_v_u128(&self, index: u8) -> u128 {
        self.v[usize::from(index)]
    }

    pub fn write_v_u8(&mut self, index: u8, value: u8) {
        self.v[usize::from(index)] = u128::from(value);
    }

    pub fn write_v_u16(&mut self, index: u8, value: u16) {
        self.v[usize::from(index)] = u128::from(value);
    }

    pub fn write_v_u32(&mut self, index: u8, value: u32) {
        self.v[usize::from(index)] = u128::from(value);
    }

    pub fn write_v_f32(&mut self, index: u8, value: f32) {
        self.write_v_u32(index, value.to_bits());
    }

    pub fn write_v_u64(&mut self, index: u8, value: u64) {
        self.v[usize::from(index)] = u128::from(value);
    }

    pub fn write_v_f64(&mut self, index: u8, value: f64) {
        self.write_v_u64(index, value.to_bits());
    }

    pub fn write_v_u128(&mut self, index: u8, value: u128) {
        self.v[usize::from(index)] = value;
    }

    fn read_zero(&self, index: u8) -> u64 {
        if index == 31 {
            0
        } else {
            self.x[usize::from(index)]
        }
    }

    fn read_sp(&self, index: u8) -> u64 {
        if index == 31 {
            self.sp
        } else {
            self.x[usize::from(index)]
        }
    }

    fn write_zero(&mut self, index: u8, value: u64) {
        if index != 31 {
            self.x[usize::from(index)] = value;
        }
    }

    fn write_sp(&mut self, index: u8, value: u64) {
        if index == 31 {
            self.sp = value;
        } else {
            self.x[usize::from(index)] = value;
        }
    }

    /// Static fault labels only, never guest addresses, opcodes or register values.
    pub fn access_category(&self, memory: &AddressSpace) -> &'static str {
        let Ok(word) = memory.fetch_u32(self.pc) else {
            return "fetch";
        };
        match decode(self.pc, word) {
            Ok(
                Instruction::LoadStore { rn, load, .. }
                | Instruction::LoadStorePair { rn, load, .. }
                | Instruction::LoadStoreRegister { rn, load, .. },
            ) => match (load, self.read_sp(rn) == 0) {
                (true, true) => "null-load",
                (false, true) => "null-store",
                (true, false) => "load",
                (false, false) => "store",
            },
            _ => "other",
        }
    }

    pub fn step(&mut self, memory: &mut AddressSpace) -> Result<StepEvent, ExecutionError> {
        let word = memory.fetch_u32(self.pc)?;
        nan_trace::at(self.pc);
        if ext::execute(self, memory, word)? {
            self.pc = self.pc.wrapping_add(4);
            return Ok(StepEvent::Continue);
        }
        let instruction = decode(self.pc, word)?;
        self.perform(memory, instruction)
    }

    /// Execute one decoded instruction and advance the program counter.
    #[inline(always)]
    fn perform(
        &mut self,
        memory: &mut AddressSpace,
        instruction: Instruction,
    ) -> Result<StepEvent, ExecutionError> {
        let mut next_pc = self.pc.wrapping_add(4);
        let mut event = StepEvent::Continue;
        match instruction {
            Instruction::Nop => {}
            Instruction::ClearExclusive => self.exclusive = None,
            Instruction::ReadThreadLocal { rd } => self.write_zero(rd, self.tpidrro_el0),
            Instruction::Movz { width, rd, value } => self.write_zero(rd, value & width.mask()),
            Instruction::MoveWide {
                width,
                rd,
                value,
                mask,
                operation,
            } => {
                let result = match operation {
                    0 => !value,
                    3 => (self.read_zero(rd) & !mask) | value,
                    _ => unreachable!("decoder admits MOVN or MOVK"),
                } & width.mask();
                self.write_zero(rd, result);
            }
            Instruction::PcRelative {
                rd,
                displacement,
                page,
            } => {
                let base = if page { self.pc & !0xfff } else { self.pc };
                self.write_zero(rd, base.wrapping_add_signed(displacement));
            }
            Instruction::AddSub {
                width,
                rd,
                rn,
                immediate,
                subtract,
                flags,
            } => {
                let lhs = self.read_sp(rn) & width.mask();
                let rhs = immediate & width.mask();
                let result = if subtract {
                    lhs.wrapping_sub(rhs)
                } else {
                    lhs.wrapping_add(rhs)
                } & width.mask();
                if flags {
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: if subtract {
                            lhs >= rhs
                        } else {
                            (lhs as u128 + rhs as u128) > width.mask() as u128
                        },
                        overflow: if subtract {
                            ((lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        } else {
                            (!(lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        },
                    };
                    self.write_zero(rd, result);
                } else {
                    self.write_sp(rd, result);
                }
            }
            Instruction::AddSubRegister {
                width,
                rd,
                rn,
                rm,
                shift,
                amount,
                subtract,
                flags,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let operand = self.read_zero(rm) & width.mask();
                let rhs = match shift {
                    0 => operand << amount,
                    1 => operand >> amount,
                    2 if width == Width::W32 => ((operand as u32 as i32) >> amount) as u32 as u64,
                    2 => ((operand as i64) >> amount) as u64,
                    _ => unreachable!("validated shift"),
                } & width.mask();
                let result = if subtract {
                    lhs.wrapping_sub(rhs)
                } else {
                    lhs.wrapping_add(rhs)
                } & width.mask();
                if flags {
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: if subtract {
                            lhs >= rhs
                        } else {
                            (lhs as u128 + rhs as u128) > width.mask() as u128
                        },
                        overflow: if subtract {
                            ((lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        } else {
                            (!(lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        },
                    };
                    self.write_zero(rd, result);
                } else {
                    self.write_zero(rd, result);
                }
            }
            Instruction::AddSubExtended {
                width,
                rd,
                rn,
                rm,
                option,
                amount,
                subtract,
                flags,
            } => {
                let lhs = self.read_sp(rn) & width.mask();
                let rm_val = self.read_zero(rm);
                let ext = match option {
                    0 => (rm_val as u8) as u64,
                    1 => (rm_val as u16) as u64,
                    2 => (rm_val as u32) as u64,
                    3 => rm_val,
                    4 => (rm_val as u8 as i8 as i64) as u64,
                    5 => (rm_val as u16 as i16 as i64) as u64,
                    6 => (rm_val as u32 as i32 as i64) as u64,
                    7 => rm_val,
                    _ => unreachable!(),
                };
                let rhs = (ext << amount) & width.mask();
                let result = if subtract {
                    lhs.wrapping_sub(rhs)
                } else {
                    lhs.wrapping_add(rhs)
                } & width.mask();
                if flags {
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: if subtract {
                            lhs >= rhs
                        } else {
                            (lhs as u128 + rhs as u128) > width.mask() as u128
                        },
                        overflow: if subtract {
                            ((lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        } else {
                            (!(lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        },
                    };
                    self.write_zero(rd, result);
                } else {
                    self.write_sp(rd, result);
                }
            }
            Instruction::LogicalRegister {
                width,
                rd,
                rn,
                rm,
                shift,
                amount,
                op,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let operand = self.read_zero(rm) & width.mask();
                let mut rhs = match shift {
                    0 => operand << amount,
                    1 => operand >> amount,
                    2 if width == Width::W32 => ((operand as u32 as i32) >> amount) as u32 as u64,
                    2 => ((operand as i64) >> amount) as u64,
                    // ROR
                    3 => {
                        let bits = width.bits();
                        let a = amount % bits;
                        if a == 0 {
                            operand
                        } else {
                            (operand >> a) | (operand << (bits - a))
                        }
                    }
                    _ => unreachable!("validated shift"),
                } & width.mask();
                // Inverted operand for BIC, ORN, EON, BICS
                if op & 1 != 0 {
                    rhs = (!rhs) & width.mask();
                }
                let result = match op >> 1 {
                    0 | 3 => lhs & rhs, // AND / ANDS / BIC / BICS
                    1 => lhs | rhs,     // ORR / ORN
                    2 => lhs ^ rhs,     // EOR / EON
                    _ => unreachable!(),
                } & width.mask();
                if op >= 6 {
                    // ANDS / BICS set flags
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: false,
                        overflow: false,
                    };
                }
                self.write_zero(rd, result);
            }
            Instruction::Bitfield {
                width,
                rd,
                rn,
                immr,
                imms,
                opc,
            } => {
                let n = width.bits() as u32;
                let src = self.read_zero(rn) & width.mask();
                let dst = if opc == 1 {
                    self.read_zero(rd) & width.mask()
                } else {
                    0
                };
                let (pos, len, val) = if imms >= immr {
                    let len = (imms - immr + 1) as u32;
                    (0, len, src >> immr)
                } else {
                    let len = (imms + 1) as u32;
                    let pos = n - immr as u32;
                    (pos, len, src << pos)
                };
                let mask = if len >= 64 {
                    u64::MAX
                } else if pos + len >= 64 {
                    (!0u64) << pos
                } else {
                    ((1u64 << len) - 1) << pos
                } & width.mask();
                let mut result = (dst & !mask) | (val & mask);
                if opc == 0 {
                    // SBFM: sign extend from the top bit of the field where it lands.
                    let sign_bit = pos + len - 1;
                    if sign_bit < n && (result & (1u64 << sign_bit)) != 0 {
                        let top_mask = if sign_bit >= 63 {
                            0
                        } else {
                            (!0u64) << (sign_bit + 1)
                        };
                        result |= top_mask & width.mask();
                    }
                }
                self.write_zero(rd, result & width.mask());
            }
            Instruction::Extract {
                width,
                rd,
                rn,
                rm,
                lsb,
            } => {
                let vn = self.read_zero(rn) & width.mask();
                let vm = self.read_zero(rm) & width.mask();
                let result = match width {
                    Width::W32 => {
                        let concat = (u64::from(vn as u32) << 32) | u64::from(vm as u32);
                        (concat >> lsb) as u64 & width.mask()
                    }
                    Width::X64 => {
                        let concat = (u128::from(vn) << 64) | u128::from(vm);
                        (concat >> lsb) as u64
                    }
                };
                self.write_zero(rd, result);
            }
            Instruction::AddSubCarry {
                width,
                rd,
                rn,
                rm,
                subtract,
                flags,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let rhs = self.read_zero(rm) & width.mask();
                let c_in = self.nzcv.carry as u128;
                let (sum, carry_out, overflow) = if subtract {
                    let not_rhs = (!rhs) & width.mask();
                    let s = lhs as u128 + not_rhs as u128 + c_in;
                    let res = (s as u64) & width.mask();
                    let c = s > width.mask() as u128;
                    let v = ((lhs ^ rhs) & (lhs ^ res) & width.sign()) != 0;
                    (res, c, v)
                } else {
                    let s = lhs as u128 + rhs as u128 + c_in;
                    let res = (s as u64) & width.mask();
                    let c = s > width.mask() as u128;
                    let v = (!(lhs ^ rhs) & (lhs ^ res) & width.sign()) != 0;
                    (res, c, v)
                };
                if flags {
                    self.nzcv = Nzcv {
                        negative: sum & width.sign() != 0,
                        zero: sum == 0,
                        carry: carry_out,
                        overflow,
                    };
                }
                self.write_zero(rd, sum);
            }
            Instruction::ConditionalCompare {
                width,
                rn,
                rm_or_imm,
                is_imm,
                subtract,
                cond,
                def_nzcv,
            } => {
                if self.nzcv.holds(cond) {
                    let lhs = self.read_zero(rn) & width.mask();
                    let rhs = if is_imm {
                        rm_or_imm as u64
                    } else {
                        self.read_zero(rm_or_imm) & width.mask()
                    };
                    let result = if subtract {
                        lhs.wrapping_sub(rhs)
                    } else {
                        lhs.wrapping_add(rhs)
                    } & width.mask();
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: if subtract {
                            lhs >= rhs
                        } else {
                            (lhs as u128 + rhs as u128) > width.mask() as u128
                        },
                        overflow: if subtract {
                            ((lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        } else {
                            (!(lhs ^ rhs) & (lhs ^ result) & width.sign()) != 0
                        },
                    };
                } else {
                    self.nzcv = Nzcv {
                        negative: (def_nzcv & 8) != 0,
                        zero: (def_nzcv & 4) != 0,
                        carry: (def_nzcv & 2) != 0,
                        overflow: (def_nzcv & 1) != 0,
                    };
                }
            }
            Instruction::DataProcessing1 { width, rd, rn, op } => {
                let val = self.read_zero(rn);
                let result = match op {
                    0 => match width {
                        Width::W32 => (val as u32).reverse_bits() as u64,
                        Width::X64 => val.reverse_bits(),
                    },
                    1 => match width {
                        Width::W32 => {
                            let v = val as u32;
                            (((v & 0x00ff_00ff) << 8) | ((v & 0xff00_ff00) >> 8)) as u64
                        }
                        Width::X64 => {
                            ((val & 0x00ff_00ff_00ff_00ff) << 8)
                                | ((val & 0xff00_ff00_ff00_ff00) >> 8)
                        }
                    },
                    2 => match width {
                        Width::W32 => (val as u32).swap_bytes() as u64,
                        Width::X64 => {
                            let lo = (val as u32).swap_bytes() as u64;
                            let hi = ((val >> 32) as u32).swap_bytes() as u64;
                            (hi << 32) | lo
                        }
                    },
                    3 => val.swap_bytes(),
                    4 => match width {
                        Width::W32 => (val as u32).leading_zeros() as u64,
                        Width::X64 => val.leading_zeros() as u64,
                    },
                    5 => match width {
                        Width::W32 => {
                            let v = val as u32;
                            let temp = if (v & 0x8000_0000) != 0 { !v } else { v };
                            (temp.leading_zeros().saturating_sub(1)) as u64
                        }
                        Width::X64 => {
                            let temp = if (val & (1 << 63)) != 0 { !val } else { val };
                            (temp.leading_zeros().saturating_sub(1)) as u64
                        }
                    },
                    _ => unreachable!(),
                };
                self.write_zero(rd, result);
            }
            Instruction::ExclusiveLoadStore {
                size,
                rt,
                rn,
                rs,
                load,
            } => {
                let address = self.read_sp(rn);
                if load {
                    let value = match size {
                        0 => memory.read_u8(address)? as u64,
                        1 => memory.read_u16(address)? as u64,
                        2 => memory.read_u32(address)? as u64,
                        3 => memory.read_u64(address)?,
                        _ => unreachable!(),
                    };
                    self.write_zero(rt, value);
                    self.exclusive = Some(ExclusiveReservation {
                        address,
                        bytes: 1 << size,
                        value: u128::from(value),
                    });
                } else {
                    let value = self.read_zero(rt);
                    let current = match size {
                        0 => memory.read_u8(address)? as u64,
                        1 => memory.read_u16(address)? as u64,
                        2 => memory.read_u32(address)? as u64,
                        3 => memory.read_u64(address)?,
                        _ => unreachable!(),
                    };
                    // Succeeds only with a matching reservation whose value no
                    // other thread changed since the load-exclusive.
                    let held = self.exclusive.take().is_some_and(|r| {
                        r.address == address
                            && r.bytes == 1 << size
                            && r.value == u128::from(current)
                    });
                    if held {
                        match size {
                            0 => memory.write_u8(address, value as u8)?,
                            1 => memory.write_u16(address, value as u16)?,
                            2 => memory.write_u32(address, value as u32)?,
                            3 => memory.write_u64(address, value)?,
                            _ => unreachable!(),
                        }
                    }
                    self.write_zero(rs, u64::from(!held));
                }
            }
            Instruction::ExclusivePair {
                wide,
                rt,
                rt2,
                rn,
                rs,
                load,
            } => {
                let address = self.read_sp(rn);
                let step = if wide { 8 } else { 4 };
                if load {
                    let (first, second) = if wide {
                        (memory.read_u64(address)?, memory.read_u64(address + 8)?)
                    } else {
                        (
                            u64::from(memory.read_u32(address)?),
                            u64::from(memory.read_u32(address + 4)?),
                        )
                    };
                    self.write_zero(rt, first);
                    self.write_zero(rt2, second);
                    self.exclusive = Some(ExclusiveReservation {
                        address,
                        bytes: step as u8 * 2,
                        value: u128::from(first) | (u128::from(second) << 64),
                    });
                } else {
                    let (first, second) = (self.read_zero(rt), self.read_zero(rt2));
                    // Check both halves before writing so a fault leaves memory intact.
                    memory.read_u8(address)?;
                    memory.read_u8(address + step + step - 1)?;
                    let current = if wide {
                        u128::from(memory.read_u64(address)?)
                            | (u128::from(memory.read_u64(address + 8)?) << 64)
                    } else {
                        u128::from(memory.read_u32(address)?)
                            | (u128::from(memory.read_u32(address + 4)?) << 64)
                    };
                    let held = self.exclusive.take().is_some_and(|r| {
                        r.address == address && r.bytes == step as u8 * 2 && r.value == current
                    });
                    if held {
                        if wide {
                            memory.write_u64(address, first)?;
                            memory.write_u64(address + 8, second)?;
                        } else {
                            memory.write_u32(address, first as u32)?;
                            memory.write_u32(address + 4, second as u32)?;
                        }
                    }
                    self.write_zero(rs, u64::from(!held));
                }
            }
            Instruction::Branch { displacement, link } => {
                if link {
                    self.x[30] = next_pc;
                }
                next_pc = self.pc.wrapping_add_signed(displacement);
            }
            Instruction::BranchRegister { rn, link } => {
                // The target is read before the link is written: BLR X30.
                let target = self.read_zero(rn);
                if link {
                    self.x[30] = next_pc;
                }
                next_pc = target;
            }
            Instruction::ConditionalBranch {
                displacement,
                condition,
            } => {
                if self.nzcv.holds(condition) {
                    next_pc = self.pc.wrapping_add_signed(displacement);
                }
            }
            Instruction::CompareBranch {
                width,
                rt,
                displacement,
                nonzero,
            } => {
                if ((self.read_zero(rt) & width.mask()) != 0) == nonzero {
                    next_pc = self.pc.wrapping_add_signed(displacement);
                }
            }
            Instruction::TestBitBranch {
                rt,
                bit_pos,
                displacement,
                nonzero,
            } => {
                let val = self.read_zero(rt);
                if ((val >> bit_pos) & 1 != 0) == nonzero {
                    next_pc = self.pc.wrapping_add_signed(displacement);
                }
            }
            Instruction::ConditionalSelect {
                width,
                rd,
                rn,
                rm,
                cond,
                op,
            } => {
                let result = if self.nzcv.holds(cond) {
                    self.read_zero(rn) & width.mask()
                } else {
                    let rm_val = self.read_zero(rm) & width.mask();
                    match op {
                        0 => rm_val,
                        1 => rm_val.wrapping_add(1) & width.mask(),
                        2 => (!rm_val) & width.mask(),
                        3 => (0u64.wrapping_sub(rm_val)) & width.mask(),
                        _ => unreachable!(),
                    }
                };
                self.write_zero(rd, result);
            }
            Instruction::Multiply {
                width,
                rd,
                rn,
                rm,
                ra,
                sub,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let rhs = self.read_zero(rm) & width.mask();
                let acc = self.read_zero(ra) & width.mask();
                let prod = lhs.wrapping_mul(rhs) & width.mask();
                let result = if sub {
                    acc.wrapping_sub(prod)
                } else {
                    acc.wrapping_add(prod)
                } & width.mask();
                self.write_zero(rd, result);
            }
            Instruction::MultiplyWide {
                rd,
                rn,
                rm,
                ra,
                sub,
                signed,
                high,
            } => {
                let result = if high {
                    if signed {
                        let lhs = self.read_zero(rn) as i64 as i128;
                        let rhs = self.read_zero(rm) as i64 as i128;
                        ((lhs * rhs) >> 64) as u64
                    } else {
                        let lhs = self.read_zero(rn) as u128;
                        let rhs = self.read_zero(rm) as u128;
                        ((lhs * rhs) >> 64) as u64
                    }
                } else {
                    let acc = self.read_zero(ra);
                    if signed {
                        let lhs = (self.read_zero(rn) as u32 as i32) as i64;
                        let rhs = (self.read_zero(rm) as u32 as i32) as i64;
                        let prod = lhs.wrapping_mul(rhs) as u64;
                        if sub {
                            acc.wrapping_sub(prod)
                        } else {
                            acc.wrapping_add(prod)
                        }
                    } else {
                        let lhs = self.read_zero(rn) as u32 as u64;
                        let rhs = self.read_zero(rm) as u32 as u64;
                        let prod = lhs.wrapping_mul(rhs);
                        if sub {
                            acc.wrapping_sub(prod)
                        } else {
                            acc.wrapping_add(prod)
                        }
                    }
                };
                self.write_zero(rd, result);
            }
            Instruction::DataProcessing2 {
                width,
                rd,
                rn,
                rm,
                op,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let rhs = self.read_zero(rm) & width.mask();
                let result = match op {
                    2 => {
                        // UDIV
                        if rhs == 0 {
                            0
                        } else {
                            lhs / rhs
                        }
                    }
                    3 => {
                        // SDIV
                        match width {
                            Width::W32 => {
                                let d = lhs as u32 as i32;
                                let s = rhs as u32 as i32;
                                if s == 0 {
                                    0
                                } else if d == i32::MIN && s == -1 {
                                    d as u32 as u64
                                } else {
                                    (d / s) as u32 as u64
                                }
                            }
                            Width::X64 => {
                                let d = lhs as i64;
                                let s = rhs as i64;
                                if s == 0 {
                                    0
                                } else if d == i64::MIN && s == -1 {
                                    d as u64
                                } else {
                                    (d / s) as u64
                                }
                            }
                        }
                    }
                    8 => {
                        // LSLV
                        let shift = (rhs % (width.bits() as u64)) as u32;
                        (lhs << shift) & width.mask()
                    }
                    9 => {
                        // LSRV
                        let shift = (rhs % (width.bits() as u64)) as u32;
                        lhs >> shift
                    }
                    10 => {
                        // ASRV
                        let shift = (rhs % (width.bits() as u64)) as u32;
                        match width {
                            Width::W32 => ((lhs as u32 as i32) >> shift) as u32 as u64,
                            Width::X64 => ((lhs as i64) >> shift) as u64,
                        }
                    }
                    11 => {
                        // RORV
                        let shift = (rhs % (width.bits() as u64)) as u32;
                        let bits = width.bits() as u32;
                        if shift == 0 {
                            lhs
                        } else {
                            (lhs >> shift) | ((lhs << (bits - shift)) & width.mask())
                        }
                    }
                    _ => unreachable!(),
                };
                self.write_zero(rd, result);
            }
            Instruction::LogicalImmediate {
                width,
                rd,
                rn,
                imm,
                op,
            } => {
                let lhs = self.read_zero(rn) & width.mask();
                let result = match op {
                    0 => lhs & imm, // AND
                    1 => lhs | imm, // ORR
                    2 => lhs ^ imm, // EOR
                    3 => lhs & imm, // ANDS
                    _ => unreachable!(),
                } & width.mask();
                if op == 3 {
                    self.nzcv = Nzcv {
                        negative: result & width.sign() != 0,
                        zero: result == 0,
                        carry: false,
                        overflow: false,
                    };
                }
                // Register 31 is the stack pointer here, except for ANDS.
                if op == 3 {
                    self.write_zero(rd, result);
                } else {
                    self.write_sp(rd, result);
                }
            }
            Instruction::Return { rn } => next_pc = self.read_zero(rn),
            Instruction::LoadStore {
                size,
                target_width,
                rt,
                rn,
                offset,
                load,
                sign_extend,
                pre_index,
                post_index,
            } => {
                let base = self.read_sp(rn);
                let address = if pre_index {
                    base.wrapping_add_signed(offset)
                } else if post_index {
                    base
                } else {
                    base.wrapping_add_signed(offset)
                };
                if load {
                    let value: u64 = match size {
                        0 => {
                            let b = memory.read_u8(address)?;
                            if sign_extend {
                                (b as i8 as i64) as u64
                            } else {
                                b as u64
                            }
                        }
                        1 => {
                            let h = memory.read_u16(address)?;
                            if sign_extend {
                                (h as i16 as i64) as u64
                            } else {
                                h as u64
                            }
                        }
                        2 => {
                            let w = memory.read_u32(address)?;
                            if sign_extend {
                                (w as i32 as i64) as u64
                            } else {
                                w as u64
                            }
                        }
                        3 => memory.read_u64(address)?,
                        _ => unreachable!(),
                    };
                    self.write_zero(rt, value & target_width.mask());
                } else {
                    let value = self.read_zero(rt);
                    match size {
                        0 => memory.write_u8(address, value as u8)?,
                        1 => memory.write_u16(address, value as u16)?,
                        2 => memory.write_u32(address, value as u32)?,
                        3 => memory.write_u64(address, value)?,
                        _ => unreachable!(),
                    }
                }
                if pre_index {
                    self.write_sp(rn, address);
                } else if post_index {
                    self.write_sp(rn, base.wrapping_add_signed(offset));
                }
            }
            Instruction::LoadStoreRegister {
                size,
                target_width,
                rt,
                rn,
                rm,
                option,
                scale,
                load,
                sign_extend,
            } => {
                let rm_val = self.read_zero(rm);
                let ext = match option {
                    2 => (rm_val as u32) as u64,
                    3 => rm_val,
                    6 => (rm_val as u32 as i32 as i64) as u64,
                    7 => rm_val,
                    _ => rm_val,
                };
                let shift = if scale { size } else { 0 };
                let offset = ext << shift;
                let base = self.read_sp(rn);
                let address = base.wrapping_add(offset);
                if load {
                    let value: u64 = match size {
                        0 => {
                            let b = memory.read_u8(address)?;
                            if sign_extend {
                                (b as i8 as i64) as u64
                            } else {
                                b as u64
                            }
                        }
                        1 => {
                            let h = memory.read_u16(address)?;
                            if sign_extend {
                                (h as i16 as i64) as u64
                            } else {
                                h as u64
                            }
                        }
                        2 => {
                            let w = memory.read_u32(address)?;
                            if sign_extend {
                                (w as i32 as i64) as u64
                            } else {
                                w as u64
                            }
                        }
                        3 => memory.read_u64(address)?,
                        _ => unreachable!(),
                    };
                    self.write_zero(rt, value & target_width.mask());
                } else {
                    let value = self.read_zero(rt);
                    match size {
                        0 => memory.write_u8(address, value as u8)?,
                        1 => memory.write_u16(address, value as u16)?,
                        2 => memory.write_u32(address, value as u32)?,
                        3 => memory.write_u64(address, value)?,
                        _ => unreachable!(),
                    }
                }
            }
            Instruction::LoadStorePair {
                width,
                rt1,
                rt2,
                rn,
                offset,
                load,
                sign_extend,
                pre_index,
                post_index,
            } => {
                let base = self.read_sp(rn);
                let address = if post_index {
                    base
                } else {
                    base.wrapping_add_signed(offset)
                };
                let second_address =
                    address.wrapping_add(if sign_extend { 4 } else { width.bytes() });
                if load {
                    let (v1, v2) = if sign_extend {
                        (
                            (memory.read_u32(address)? as i32 as i64) as u64,
                            (memory.read_u32(second_address)? as i32 as i64) as u64,
                        )
                    } else {
                        match width {
                            Width::W32 => (
                                memory.read_u32(address)? as u64,
                                memory.read_u32(second_address)? as u64,
                            ),
                            Width::X64 => {
                                (memory.read_u64(address)?, memory.read_u64(second_address)?)
                            }
                        }
                    };
                    self.write_zero(rt1, v1);
                    self.write_zero(rt2, v2);
                } else {
                    let v1 = self.read_zero(rt1);
                    let v2 = self.read_zero(rt2);
                    match width {
                        Width::W32 => {
                            memory.write_u32(address, v1 as u32)?;
                            memory.write_u32(second_address, v2 as u32)?;
                        }
                        Width::X64 => {
                            memory.write_u64(address, v1)?;
                            memory.write_u64(second_address, v2)?;
                        }
                    }
                }
                if pre_index {
                    self.write_sp(rn, address);
                } else if post_index {
                    self.write_sp(rn, base.wrapping_add_signed(offset));
                }
            }
            Instruction::SupervisorCall { immediate } => {
                event = StepEvent::SupervisorCall { immediate }
            }
            Instruction::FpData2 {
                double,
                rd,
                rn,
                rm,
                op,
            } => {
                nan_trace::at(self.pc);
                const NAMES: [&str; 9] = [
                    "fmul", "fdiv", "fadd", "fsub", "fmax", "fmin", "fmaxnm", "fminnm", "fnmul",
                ];
                let name = NAMES.get(usize::from(op)).copied().unwrap_or("fp2");
                if double {
                    let a = self.read_v_f64(rn);
                    let b = self.read_v_f64(rm);
                    let res = match op {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => ext::Fp::arm_max(a, b),
                        5 => ext::Fp::arm_min(a, b),
                        6 => ext::Fp::arm_maxnm(a, b),
                        7 => ext::Fp::arm_minnm(a, b),
                        8 => -(a * b),
                        _ => 0.0,
                    };
                    nan_trace::check(name, res, [a, b, 1.0]);
                    self.write_v_f64(rd, res);
                } else {
                    let a = self.read_v_f32(rn);
                    let b = self.read_v_f32(rm);
                    let res = match op {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => ext::Fp::arm_max(a, b),
                        5 => ext::Fp::arm_min(a, b),
                        6 => ext::Fp::arm_maxnm(a, b),
                        7 => ext::Fp::arm_minnm(a, b),
                        8 => -(a * b),
                        _ => 0.0,
                    };
                    nan_trace::check(name, res.into(), [a.into(), b.into(), 1.0]);
                    self.write_v_f32(rd, res);
                }
            }
            Instruction::FpData1 { double, rd, rn, op } => {
                nan_trace::at(self.pc);
                if double {
                    let a = self.read_v_f64(rn);
                    match op {
                        0 => self.write_v_f64(rd, a),
                        1 => self.write_v_f64(rd, a.abs()),
                        2 => self.write_v_f64(rd, -a),
                        3 => {
                            nan_trace::check("fsqrt", a.sqrt(), [a, 1.0, 1.0]);
                            self.write_v_f64(rd, a.sqrt())
                        }
                        4 | 5 => self.write_v_f32(rd, a as f32),
                        _ => {}
                    }
                } else {
                    let a = self.read_v_f32(rn);
                    match op {
                        0 => self.write_v_f32(rd, a),
                        1 => self.write_v_f32(rd, a.abs()),
                        2 => self.write_v_f32(rd, -a),
                        3 => {
                            nan_trace::check("fsqrt", a.sqrt().into(), [a.into(), 1.0, 1.0]);
                            self.write_v_f32(rd, a.sqrt())
                        }
                        4 | 5 => self.write_v_f64(rd, f64::from(a)),
                        _ => {}
                    }
                }
            }
            Instruction::FpCompare {
                double,
                rn,
                rm,
                compare_zero,
            } => {
                if double {
                    let a = self.read_v_f64(rn);
                    let b = if compare_zero {
                        0.0
                    } else {
                        self.read_v_f64(rm)
                    };
                    if a.is_nan() || b.is_nan() {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: false,
                            carry: true,
                            overflow: true,
                        };
                    } else if a == b {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: true,
                            carry: true,
                            overflow: false,
                        };
                    } else if a < b {
                        self.nzcv = Nzcv {
                            negative: true,
                            zero: false,
                            carry: false,
                            overflow: false,
                        };
                    } else {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: false,
                            carry: true,
                            overflow: false,
                        };
                    }
                } else {
                    let a = self.read_v_f32(rn);
                    let b = if compare_zero {
                        0.0
                    } else {
                        self.read_v_f32(rm)
                    };
                    if a.is_nan() || b.is_nan() {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: false,
                            carry: true,
                            overflow: true,
                        };
                    } else if a == b {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: true,
                            carry: true,
                            overflow: false,
                        };
                    } else if a < b {
                        self.nzcv = Nzcv {
                            negative: true,
                            zero: false,
                            carry: false,
                            overflow: false,
                        };
                    } else {
                        self.nzcv = Nzcv {
                            negative: false,
                            zero: false,
                            carry: true,
                            overflow: false,
                        };
                    }
                }
            }
            Instruction::FpMultiplyAdd {
                double,
                rd,
                rn,
                rm,
                ra,
                negate,
                subtract,
            } => {
                nan_trace::at(self.pc);
                if double {
                    let a = self.read_v_f64(ra);
                    let n = self.read_v_f64(rn);
                    let m = self.read_v_f64(rm);
                    // Fused: the product is not rounded before the addition.
                    // Bit 21 negates the sum, bit 15 the product relative to it:
                    // FMADD, FMSUB, FNMADD, FNMSUB.
                    let res = match (negate, subtract) {
                        (false, false) => n.mul_add(m, a),
                        (false, true) => (-n).mul_add(m, a),
                        (true, false) => (-n).mul_add(m, -a),
                        (true, true) => n.mul_add(m, -a),
                    };
                    nan_trace::check("fmadd", res, [n, m, a]);
                    self.write_v_f64(rd, res);
                } else {
                    let a = self.read_v_f32(ra);
                    let n = self.read_v_f32(rn);
                    let m = self.read_v_f32(rm);
                    // Fused: the product is not rounded before the addition.
                    // Bit 21 negates the sum, bit 15 the product relative to it:
                    // FMADD, FMSUB, FNMADD, FNMSUB.
                    let res = match (negate, subtract) {
                        (false, false) => n.mul_add(m, a),
                        (false, true) => (-n).mul_add(m, a),
                        (true, false) => (-n).mul_add(m, -a),
                        (true, true) => n.mul_add(m, -a),
                    };
                    nan_trace::check("fmadd", res.into(), [n.into(), m.into(), a.into()]);
                    self.write_v_f32(rd, res);
                }
            }
            Instruction::FpLoadStore {
                size,
                rt,
                rn,
                offset,
                load,
                pre_index,
                post_index,
            } => {
                let base = self.read_sp(rn);
                let address = if pre_index {
                    base.wrapping_add_signed(offset)
                } else if post_index {
                    base
                } else {
                    base.wrapping_add_signed(offset)
                };
                if load {
                    match size {
                        0 => {
                            let val = memory.read_u8(address)?;
                            self.write_v_u8(rt, val);
                        }
                        1 => {
                            let val = memory.read_u16(address)?;
                            self.write_v_u16(rt, val);
                        }
                        2 => {
                            let val = memory.read_u32(address)?;
                            self.write_v_u32(rt, val);
                        }
                        3 => {
                            let val = memory.read_u64(address)?;
                            self.write_v_u64(rt, val);
                        }
                        4 => {
                            let low = memory.read_u64(address)?;
                            let high = memory.read_u64(address.wrapping_add(8))?;
                            self.write_v_u128(rt, (u128::from(high) << 64) | u128::from(low));
                        }
                        _ => {}
                    }
                } else {
                    match size {
                        0 => memory.write_u8(address, self.read_v_u8(rt))?,
                        1 => memory.write_u16(address, self.read_v_u16(rt))?,
                        2 => memory.write_u32(address, self.read_v_u32(rt))?,
                        3 => memory.write_u64(address, self.read_v_u64(rt))?,
                        4 => {
                            let val = self.read_v_u128(rt);
                            let low = val as u64;
                            let high = (val >> 64) as u64;
                            memory.write_u64(address, low)?;
                            memory.write_u64(address.wrapping_add(8), high)?;
                        }
                        _ => {}
                    }
                }
                if pre_index {
                    self.write_sp(rn, address);
                } else if post_index {
                    self.write_sp(rn, base.wrapping_add_signed(offset));
                }
            }
            Instruction::FpLoadStoreRegister {
                size,
                rt,
                rn,
                rm,
                option,
                scale,
                shift_amount,
                load,
            } => {
                let rm_val = self.read_zero(rm);
                let ext = match option {
                    2 => (rm_val as u32) as u64,
                    3 => rm_val,
                    6 => (rm_val as u32 as i32 as i64) as u64,
                    7 => rm_val,
                    _ => rm_val,
                };
                let shift = if scale { shift_amount } else { 0 };
                let offset = ext << shift;
                let base = self.read_sp(rn);
                let address = base.wrapping_add(offset);
                if load {
                    match size {
                        0 => {
                            let val = memory.read_u8(address)?;
                            self.write_v_u8(rt, val);
                        }
                        1 => {
                            let val = memory.read_u16(address)?;
                            self.write_v_u16(rt, val);
                        }
                        2 => {
                            let val = memory.read_u32(address)?;
                            self.write_v_u32(rt, val);
                        }
                        3 => {
                            let val = memory.read_u64(address)?;
                            self.write_v_u64(rt, val);
                        }
                        4 => {
                            let low = memory.read_u64(address)?;
                            let high = memory.read_u64(address.wrapping_add(8))?;
                            self.write_v_u128(rt, (u128::from(high) << 64) | u128::from(low));
                        }
                        _ => {}
                    }
                } else {
                    match size {
                        0 => memory.write_u8(address, self.read_v_u8(rt))?,
                        1 => memory.write_u16(address, self.read_v_u16(rt))?,
                        2 => memory.write_u32(address, self.read_v_u32(rt))?,
                        3 => memory.write_u64(address, self.read_v_u64(rt))?,
                        4 => {
                            let val = self.read_v_u128(rt);
                            let low = val as u64;
                            let high = (val >> 64) as u64;
                            memory.write_u64(address, low)?;
                            memory.write_u64(address.wrapping_add(8), high)?;
                        }
                        _ => {}
                    }
                }
            }
            Instruction::FpLoadStorePair {
                size,
                rt1,
                rt2,
                rn,
                offset,
                load,
                pre_index,
                post_index,
            } => {
                let base = self.read_sp(rn);
                let address = if post_index {
                    base
                } else {
                    base.wrapping_add_signed(offset)
                };
                let elem_bytes: u64 = match size {
                    2 => 4,
                    3 => 8,
                    4 => 16,
                    _ => 0,
                };
                let second_address = address.wrapping_add(elem_bytes);
                if load {
                    match size {
                        2 => {
                            let v1 = memory.read_u32(address)?;
                            let v2 = memory.read_u32(second_address)?;
                            self.write_v_u32(rt1, v1);
                            self.write_v_u32(rt2, v2);
                        }
                        3 => {
                            let v1 = memory.read_u64(address)?;
                            let v2 = memory.read_u64(second_address)?;
                            self.write_v_u64(rt1, v1);
                            self.write_v_u64(rt2, v2);
                        }
                        4 => {
                            let low1 = memory.read_u64(address)?;
                            let high1 = memory.read_u64(address.wrapping_add(8))?;
                            let low2 = memory.read_u64(second_address)?;
                            let high2 = memory.read_u64(second_address.wrapping_add(8))?;
                            self.write_v_u128(rt1, (u128::from(high1) << 64) | u128::from(low1));
                            self.write_v_u128(rt2, (u128::from(high2) << 64) | u128::from(low2));
                        }
                        _ => {}
                    }
                } else {
                    match size {
                        2 => {
                            memory.write_u32(address, self.read_v_u32(rt1))?;
                            memory.write_u32(second_address, self.read_v_u32(rt2))?;
                        }
                        3 => {
                            memory.write_u64(address, self.read_v_u64(rt1))?;
                            memory.write_u64(second_address, self.read_v_u64(rt2))?;
                        }
                        4 => {
                            let v1 = self.read_v_u128(rt1);
                            let v2 = self.read_v_u128(rt2);
                            memory.write_u64(address, v1 as u64)?;
                            memory.write_u64(address.wrapping_add(8), (v1 >> 64) as u64)?;
                            memory.write_u64(second_address, v2 as u64)?;
                            memory.write_u64(second_address.wrapping_add(8), (v2 >> 64) as u64)?;
                        }
                        _ => {}
                    }
                }
                if pre_index {
                    self.write_sp(rn, address);
                } else if post_index {
                    self.write_sp(rn, base.wrapping_add_signed(offset));
                }
            }
        }
        self.pc = next_pc;
        Ok(event)
    }
}

fn decode(pc: u64, word: u32) -> Result<Instruction, ExecutionError> {
    let width = if word & (1 << 31) == 0 {
        Width::W32
    } else {
        Width::X64
    };
    let rd = (word & 31) as u8;
    let rn = ((word >> 5) & 31) as u8;
    // CLREX (any CRm)
    if word & 0xffff_f0ff == 0xd503_305f {
        return Ok(Instruction::ClearExclusive);
    }
    // HINT (NOP, YIELD, WFE, WFI, SEV, BTI, PACIASP, AUTIASP, etc.) and barriers (DMB, DSB, ISB)
    if word & 0xffff_e01f == 0xd503_201f {
        return Ok(Instruction::Nop);
    }
    if word & 0xffff_ffe0 == 0xd53b_d060 {
        return Ok(Instruction::ReadThreadLocal { rd });
    }
    if word & 0x1f00_0000 == 0x1000_0000 {
        let is_adrp = word & (1 << 31) != 0;
        let immlo = (word >> 29) & 3;
        let immhi = (word >> 5) & 0x7_ffff;
        let imm21 = (immhi << 2) | immlo;
        let displacement = signed_field(imm21, 21) * if is_adrp { 4096 } else { 1 };
        return Ok(Instruction::PcRelative {
            rd,
            displacement,
            page: is_adrp,
        });
    }
    if word & 0x7f80_0000 == 0x1280_0000 || word & 0x7f80_0000 == 0x7280_0000 {
        let shift = ((word >> 21) & 3) * 16;
        if width == Width::W32 && shift >= 32 {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        return Ok(Instruction::MoveWide {
            width,
            rd,
            value: u64::from((word >> 5) & 0xffff) << shift,
            mask: 0xffff_u64 << shift,
            operation: ((word >> 29) & 3) as u8,
        });
    }
    if word & 0x7f80_0000 == 0x5280_0000 {
        let shift = ((word >> 21) & 3) * 16;
        if width == Width::W32 && shift >= 32 {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        return Ok(Instruction::Movz {
            width,
            rd,
            value: u64::from((word >> 5) & 0xffff) << shift,
        });
    }
    if word & 0x1f20_0000 == 0x0b00_0000 {
        let shift = ((word >> 22) & 3) as u8;
        let amount = ((word >> 10) & 63) as u8;
        if shift == 3 || (width == Width::W32 && amount >= 32) {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        return Ok(Instruction::AddSubRegister {
            width,
            rd,
            rn,
            rm: ((word >> 16) & 31) as u8,
            shift,
            amount,
            subtract: word & (1 << 30) != 0,
            flags: word & (1 << 29) != 0,
        });
    }
    // Add/subtract (extended register): ADD, ADDS, SUB, SUBS, CMP, CMN
    if word & 0x1fe0_0000 == 0x0b20_0000 {
        let amount = ((word >> 10) & 7) as u8;
        if amount > 4 {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        let option = ((word >> 13) & 7) as u8;
        if width == Width::W32 && (option == 3 || option == 7) {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        return Ok(Instruction::AddSubExtended {
            width,
            rd,
            rn,
            rm: ((word >> 16) & 31) as u8,
            option,
            amount,
            subtract: word & (1 << 30) != 0,
            flags: word & (1 << 29) != 0,
        });
    }
    // Logical (shifted register): AND, BIC, ORR, ORN, EOR, EON, ANDS, BICS
    // bits 28..24 must be 01010
    if word & 0x1f00_0000 == 0x0a00_0000 {
        let opc = ((word >> 29) & 3) as u8;
        let n = ((word >> 21) & 1) as u8;
        let shift = ((word >> 22) & 3) as u8;
        let amount = ((word >> 10) & 63) as u8;
        if width == Width::W32 && amount >= 32 {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        let op = (opc << 1) | n;
        return Ok(Instruction::LogicalRegister {
            width,
            rd,
            rn,
            rm: ((word >> 16) & 31) as u8,
            shift,
            amount,
            op,
        });
    }
    // Bitfield instructions: SBFM (opc=00), BFM (opc=01), UBFM (opc=10)
    // 31: sf, 30-29: opc, 28-23: 100110, 22: N, 21-16: immr, 15-10: imms, 9-5: Rn, 4-0: Rd
    if word & 0x1f80_0000 == 0x1300_0000 {
        let opc = (word >> 29) & 3;
        let n_bit = (word >> 22) & 1;
        // In ARMv8, for 32-bit (sf=0), N must be 0 and immr/imms < 32
        // For 64-bit (sf=1), N must be 1
        if (width == Width::W32 && n_bit != 0) || (width == Width::X64 && n_bit == 0) {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        let immr = ((word >> 16) & 63) as u8;
        let imms = ((word >> 10) & 63) as u8;
        if width == Width::W32 && (immr >= 32 || imms >= 32) {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        if opc <= 2 {
            // SBFM (0), BFM (1), or UBFM (2)
            return Ok(Instruction::Bitfield {
                width,
                rd,
                rn,
                immr,
                imms,
                opc: opc as u8,
            });
        }
    }
    // Extract register: EXTR
    // 31: sf, 30-29: 00, 28-23: 100111, 22: N, 21: 0, 20-16: Rm, 15-10: imms, 9-5: Rn, 4-0: Rd
    if word & 0x7fa0_0000 == 0x1380_0000 {
        let n_bit = (word >> 22) & 1;
        let lsb = ((word >> 10) & 63) as u8;
        if (width == Width::W32 && (n_bit != 0 || lsb >= 32)) || (width == Width::X64 && n_bit == 0)
        {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        let rm = ((word >> 16) & 31) as u8;
        return Ok(Instruction::Extract {
            width,
            rd,
            rn,
            rm,
            lsb,
        });
    }
    // Load / Store Exclusive: LDXR, STXR, LDAXR, STLXR (8-bit, 16-bit, 32-bit, 64-bit)
    // 31:30 size, 29:24 001000, 23: 0, 22: L, 21: 0, 20:16 Rs, 15: o0, 14:10 11111, 9:5 Rn, 4:0 Rt
    if word & 0x3fa0_7c00 == 0x0800_7c00 {
        let size = ((word >> 30) & 3) as u8;
        let is_load = (word & (1 << 22)) != 0;
        let rs = ((word >> 16) & 31) as u8;
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;
        return Ok(Instruction::ExclusiveLoadStore {
            size,
            rt,
            rn,
            rs,
            load: is_load,
        });
    }
    // Load / Store Exclusive Pair: 1 sz 001000 0 L 1 Rs o0 Rt2 Rn Rt
    if word & 0xbfa0_0000 == 0x8820_0000 {
        let load = word & (1 << 22) != 0;
        let rs = ((word >> 16) & 31) as u8;
        if load && rs != 31 {
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        return Ok(Instruction::ExclusivePair {
            wide: word & (1 << 30) != 0,
            rt: (word & 31) as u8,
            rt2: ((word >> 10) & 31) as u8,
            rn: ((word >> 5) & 31) as u8,
            rs,
            load,
        });
    }
    // Load-Acquire / Store-Release (non-exclusive): LDAR, STLR, LDARB, STLRB, LDARH, STLRH
    if word & 0x3fa0_fc00 == 0x0880_fc00 {
        let size = ((word >> 30) & 3) as u8;
        let is_load = (word & (1 << 22)) != 0;
        let target_width = if size == 3 { Width::X64 } else { Width::W32 };
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;
        return Ok(Instruction::LoadStore {
            size,
            target_width,
            rt,
            rn,
            offset: 0,
            load: is_load,
            sign_extend: false,
            pre_index: false,
            post_index: false,
        });
    }
    if word & 0x1f80_0000 == 0x1100_0000 {
        return Ok(Instruction::AddSub {
            width,
            rd,
            rn,
            immediate: u64::from((word >> 10) & 0xfff)
                << if word & (1 << 22) != 0 { 12 } else { 0 },
            subtract: word & (1 << 30) != 0,
            flags: word & (1 << 29) != 0,
        });
    }
    if word & 0x7c00_0000 == 0x1400_0000 {
        return Ok(Instruction::Branch {
            displacement: signed_field(word & 0x03ff_ffff, 26) * 4,
            link: word & (1 << 31) != 0,
        });
    }
    if word & 0xff00_0010 == 0x5400_0000 {
        return Ok(Instruction::ConditionalBranch {
            displacement: signed_field((word >> 5) & 0x7ffff, 19) * 4,
            condition: (word & 15) as u8,
        });
    }
    if word & 0x7e00_0000 == 0x3400_0000 {
        return Ok(Instruction::CompareBranch {
            width,
            rt: rd,
            displacement: signed_field((word >> 5) & 0x7ffff, 19) * 4,
            nonzero: word & (1 << 24) != 0,
        });
    }
    // Test bit and branch: TBZ (bit 24 = 0), TBNZ (bit 24 = 1)
    if word & 0x7e00_0000 == 0x3600_0000 {
        let nonzero = (word & (1 << 24)) != 0;
        let bit_pos = ((((word >> 31) & 1) << 5) | ((word >> 19) & 0x1f)) as u8;
        let rt = (word & 31) as u8;
        let displacement = signed_field((word >> 5) & 0x3fff, 14) * 4;
        return Ok(Instruction::TestBitBranch {
            rt,
            bit_pos,
            displacement,
            nonzero,
        });
    }
    // Unconditional branch (register): BR (opc=00), BLR (opc=01), RET (opc=10)
    if word & 0xfe1f_fc1f == 0xd61f_0000 {
        let opc = (word >> 21) & 0xf;
        let rn = ((word >> 5) & 31) as u8;
        if opc == 0 {
            return Ok(Instruction::BranchRegister { rn, link: false });
        } else if opc == 1 {
            return Ok(Instruction::BranchRegister { rn, link: true });
        } else if opc == 2 {
            return Ok(Instruction::Return { rn });
        }
    }
    // Add/subtract with carry: ADC, ADCS, SBC, SBCS
    if word & 0x1fe0_fc00 == 0x1a00_0000 {
        let rm = ((word >> 16) & 31) as u8;
        let subtract = word & (1 << 30) != 0;
        let flags = word & (1 << 29) != 0;
        return Ok(Instruction::AddSubCarry {
            width,
            rd,
            rn,
            rm,
            subtract,
            flags,
        });
    }
    // Conditional compare: CCMP, CCMN (register and immediate)
    if word & 0x3fe0_0410 == 0x3a40_0000 {
        let rm_or_imm = ((word >> 16) & 31) as u8;
        let cond = ((word >> 12) & 15) as u8;
        let is_imm = word & (1 << 11) != 0;
        let subtract = word & (1 << 30) != 0;
        let def_nzcv = (word & 15) as u8;
        return Ok(Instruction::ConditionalCompare {
            width,
            rn,
            rm_or_imm,
            is_imm,
            subtract,
            cond,
            def_nzcv,
        });
    }
    // Conditional select: CSEL (00), CSINC (01), CSINV (10), CSNEG (11)
    if word & 0x3fe0_0800 == 0x1a80_0000 {
        let rm = ((word >> 16) & 31) as u8;
        let cond = ((word >> 12) & 0xf) as u8;
        let op = ((((word >> 30) & 1) << 1) | ((word >> 10) & 1)) as u8;
        return Ok(Instruction::ConditionalSelect {
            width,
            rd,
            rn,
            rm,
            cond,
            op,
        });
    }
    // Data-processing (1 source): RBIT, REV16, REV/REV32, REV, CLZ, CLS
    if word & 0x7fff_0000 == 0x5ac0_0000 {
        let op = ((word >> 10) & 0x3f) as u8;
        if op <= 5 && !(width == Width::W32 && op == 3) {
            return Ok(Instruction::DataProcessing1 { width, rd, rn, op });
        }
    }
    // Multiply: MADD, MSUB, MUL, MNEG, SMADDL, SMSUBL, UMADDL, UMSUBL, SMULH, UMULH
    if word & 0x7f00_0000 == 0x1b00_0000 {
        let op31 = ((word >> 21) & 7) as u8;
        let rm = ((word >> 16) & 31) as u8;
        let ra = ((word >> 10) & 31) as u8;
        let sub = (word & (1 << 15)) != 0;
        if op31 == 0 {
            return Ok(Instruction::Multiply {
                width,
                rd,
                rn,
                rm,
                ra,
                sub,
            });
        } else if width == Width::X64 {
            match op31 {
                1 => {
                    return Ok(Instruction::MultiplyWide {
                        rd,
                        rn,
                        rm,
                        ra,
                        sub,
                        signed: true,
                        high: false,
                    })
                }
                2 if !sub && ra == 31 => {
                    return Ok(Instruction::MultiplyWide {
                        rd,
                        rn,
                        rm,
                        ra,
                        sub: false,
                        signed: true,
                        high: true,
                    })
                }
                5 => {
                    return Ok(Instruction::MultiplyWide {
                        rd,
                        rn,
                        rm,
                        ra,
                        sub,
                        signed: false,
                        high: false,
                    })
                }
                6 if !sub && ra == 31 => {
                    return Ok(Instruction::MultiplyWide {
                        rd,
                        rn,
                        rm,
                        ra,
                        sub: false,
                        signed: false,
                        high: true,
                    })
                }
                _ => {}
            }
        }
    }
    // Data-processing (2 source): UDIV, SDIV, LSLV, LSRV, ASRV, RORV
    if word & 0x7fe0_fc00 == 0x1ac0_0800
        || word & 0x7fe0_fc00 == 0x1ac0_0c00
        || word & 0x7fe0_fc00 == 0x1ac0_2000
        || word & 0x7fe0_fc00 == 0x1ac0_2400
        || word & 0x7fe0_fc00 == 0x1ac0_2800
        || word & 0x7fe0_fc00 == 0x1ac0_2c00
    {
        let rm = ((word >> 16) & 31) as u8;
        let op = ((word >> 10) & 0x3f) as u8;
        return Ok(Instruction::DataProcessing2 {
            width,
            rd,
            rn,
            rm,
            op,
        });
    }
    // Logical (immediate): AND, ORR, EOR, ANDS
    if word & 0x1f80_0000 == 0x1200_0000 {
        let is_64 = width == Width::X64;
        let n = (word & (1 << 22)) != 0;
        let immr = ((word >> 16) & 0x3f) as u8;
        let imms = ((word >> 10) & 0x3f) as u8;
        let opc = ((word >> 29) & 3) as u8;
        if let Some(imm) = decode_bit_masks(n, imms, immr, is_64) {
            return Ok(Instruction::LogicalImmediate {
                width,
                rd,
                rn,
                imm: imm & width.mask(),
                op: opc,
            });
        }
    }
    // Load / Store Single Register (Unsigned immediate)
    // 31:30 size, 29:27 111, 26 V=0, 25:24 01, 23:22 opc, 21:10 imm12, 9:5 Rn, 4:0 Rt
    if word & 0x3f00_0000 == 0x3900_0000 {
        let size = ((word >> 30) & 3) as u8;
        let opc = ((word >> 22) & 3) as u8;
        let imm12 = u64::from((word >> 10) & 0xfff);
        let offset = (imm12 << size) as i64;
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;

        let (load, sign_extend, target_width) = match (size, opc) {
            (0, 0) => (false, false, Width::W32),
            (0, 1) => (true, false, Width::W32),
            (0, 2) => (true, true, Width::X64),
            (0, 3) => (true, true, Width::W32),
            (1, 0) => (false, false, Width::W32),
            (1, 1) => (true, false, Width::W32),
            (1, 2) => (true, true, Width::X64),
            (1, 3) => (true, true, Width::W32),
            (2, 0) => (false, false, Width::W32),
            (2, 1) => (true, false, Width::W32),
            (2, 2) => (true, true, Width::X64),
            (3, 0) => (false, false, Width::X64),
            (3, 1) => (true, false, Width::X64),
            _ => (false, false, Width::W32),
        };

        // PRFM (immediate): a cache hint with no architectural effect.
        if size == 3 && opc == 2 {
            return Ok(Instruction::Nop);
        }
        if opc != 3 || size < 2 {
            return Ok(Instruction::LoadStore {
                size,
                target_width,
                rt,
                rn,
                offset,
                load,
                sign_extend,
                pre_index: false,
                post_index: false,
            });
        }
    }
    // Load / Store Single Register (Unscaled immediate / Pre-index / Post-index)
    // 31:30 size, 29:27 111, 26 V=0, 25:24 00, 23:22 opc, 21 0, 20:12 imm9, 11:10 mode, 9:5 Rn, 4:0 Rt
    if word & 0x3f20_0000 == 0x3800_0000 {
        let size = ((word >> 30) & 3) as u8;
        let opc = ((word >> 22) & 3) as u8;
        let mode = ((word >> 10) & 3) as u8;
        let imm9 = signed_field((word >> 12) & 0x1ff, 9);
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;

        let (load, sign_extend, target_width) = match (size, opc) {
            (0, 0) => (false, false, Width::W32),
            (0, 1) => (true, false, Width::W32),
            (0, 2) => (true, true, Width::X64),
            (0, 3) => (true, true, Width::W32),
            (1, 0) => (false, false, Width::W32),
            (1, 1) => (true, false, Width::W32),
            (1, 2) => (true, true, Width::X64),
            (1, 3) => (true, true, Width::W32),
            (2, 0) => (false, false, Width::W32),
            (2, 1) => (true, false, Width::W32),
            (2, 2) => (true, true, Width::X64),
            (3, 0) => (false, false, Width::X64),
            (3, 1) => (true, false, Width::X64),
            _ => (false, false, Width::W32),
        };

        // PRFUM (mode 0) is a hint; size=3/opc=2 with any other mode is unallocated.
        if size == 3 && opc == 2 {
            if mode == 0 {
                return Ok(Instruction::Nop);
            }
            return Err(ExecutionError::ReservedEncoding { pc, word });
        }
        if opc != 3 || size < 2 {
            return Ok(Instruction::LoadStore {
                size,
                target_width,
                rt,
                rn,
                offset: imm9,
                load,
                sign_extend,
                pre_index: mode == 3,
                post_index: mode == 1,
            });
        }
    }
    // Load / Store Single Register (Register offset)
    if word & 0x3f20_0c00 == 0x3820_0800 {
        let size = ((word >> 30) & 3) as u8;
        let opc = ((word >> 22) & 3) as u8;
        let rm = ((word >> 16) & 31) as u8;
        let option = ((word >> 13) & 7) as u8;
        let scale = (word & (1 << 12)) != 0;
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;

        let (load, sign_extend, target_width) = match (size, opc) {
            (0, 0) => (false, false, Width::W32),
            (0, 1) => (true, false, Width::W32),
            (0, 2) => (true, true, Width::X64),
            (0, 3) => (true, true, Width::W32),
            (1, 0) => (false, false, Width::W32),
            (1, 1) => (true, false, Width::W32),
            (1, 2) => (true, true, Width::X64),
            (1, 3) => (true, true, Width::W32),
            (2, 0) => (false, false, Width::W32),
            (2, 1) => (true, false, Width::W32),
            (2, 2) => (true, true, Width::X64),
            (3, 0) => (false, false, Width::X64),
            (3, 1) => (true, false, Width::X64),
            _ => (false, false, Width::W32),
        };

        // PRFM (register): a cache hint with no architectural effect.
        if size == 3 && opc == 2 {
            return Ok(Instruction::Nop);
        }
        if opc != 3 || size < 2 {
            return Ok(Instruction::LoadStoreRegister {
                size,
                target_width,
                rt,
                rn,
                rm,
                option,
                scale,
                load,
                sign_extend,
            });
        }
    }
    // LDP / STP / LDPSW (Load/Store Pair)
    // opc: bits [31:30] (00 = 32-bit, 01 = LDPSW 64-bit signed, 10 = 64-bit)
    // V: bit 26 (0 = general-purpose registers)
    // L: bit 22 (1 = load, 0 = store)
    // mode: bits [24:23] (01 = post-index, 10 = signed offset, 11 = pre-index)
    if word & 0x3a00_0000 == 0x2800_0000 && word & (1 << 26) == 0 {
        let opc = (word >> 30) & 3;
        let mode = (word >> 23) & 3;
        let is_load = (word & (1 << 22)) != 0;
        // mode 00 is LDNP / STNP: a signed-offset pair with a non-temporal hint.
        if opc == 0 || opc == 2 || (opc == 1 && is_load && mode != 0) {
            let width = if opc == 0 { Width::W32 } else { Width::X64 };
            let sign_extend = opc == 1;
            let scale: i64 = if opc == 2 { 8 } else { 4 };
            let imm7 = signed_field((word >> 15) & 0x7f, 7);
            let offset = imm7 * scale;
            let rt1 = (word & 31) as u8;
            let rt2 = ((word >> 10) & 31) as u8;
            return Ok(Instruction::LoadStorePair {
                width,
                rt1,
                rt2,
                rn,
                offset,
                load: is_load,
                sign_extend,
                pre_index: mode == 3,
                post_index: mode == 1,
            });
        }
    }
    // Floating-Point Data-Processing (2 source): FADD, FSUB, FMUL, FDIV, FMAX, FMIN, FMAXNM, FMINNM, FNMUL
    if word & 0xff20_0c00 == 0x1e20_0800 {
        let fptype = (word >> 22) & 3;
        if fptype <= 1 {
            let double = fptype == 1;
            let rm = ((word >> 16) & 31) as u8;
            let op = ((word >> 12) & 0xF) as u8;
            let rn = ((word >> 5) & 31) as u8;
            let rd = (word & 31) as u8;
            if op <= 8 {
                return Ok(Instruction::FpData2 {
                    double,
                    rd,
                    rn,
                    rm,
                    op,
                });
            }
        }
    }

    // Floating-Point Compare: FCMP / FCMPE
    if word & 0xff20_fc07 == 0x1e20_2000 {
        let fptype = (word >> 22) & 3;
        if fptype <= 1 {
            let double = fptype == 1;
            let compare_zero = (word & (1 << 3)) != 0;
            let rm = ((word >> 16) & 31) as u8;
            let rn = ((word >> 5) & 31) as u8;
            return Ok(Instruction::FpCompare {
                double,
                rn,
                rm,
                compare_zero,
            });
        }
    }

    // Floating-Point Data-Processing (1 source): FMOV, FABS, FNEG, FSQRT, FCVT
    if word & 0xff20_7c00 == 0x1e20_4000 {
        let fptype = (word >> 22) & 3;
        if fptype <= 1 {
            let double = fptype == 1;
            let op = ((word >> 15) & 0x3F) as u8;
            let rn = ((word >> 5) & 31) as u8;
            let rd = (word & 31) as u8;
            // A conversion to the format the operand already has is not defined.
            if op <= 3 || op == 4 + u8::from(!double) {
                return Ok(Instruction::FpData1 { double, rd, rn, op });
            }
        }
    }

    // Floating-Point Multiply-Add: FMADD, FMSUB, FNMADD, FNMSUB
    if word & 0xff00_0000 == 0x1f00_0000 {
        let fptype = (word >> 22) & 3;
        if fptype <= 1 {
            let double = fptype == 1;
            let negate = (word & (1 << 21)) != 0;
            let rm = ((word >> 16) & 31) as u8;
            let subtract = (word & (1 << 15)) != 0;
            let ra = ((word >> 10) & 31) as u8;
            let rn = ((word >> 5) & 31) as u8;
            let rd = (word & 31) as u8;
            return Ok(Instruction::FpMultiplyAdd {
                double,
                rd,
                rn,
                rm,
                ra,
                negate,
                subtract,
            });
        }
    }

    // SIMD & FP Load / Store (unsigned immediate offset)
    // S: size=2, D: size=3, Q: size=0 with opc=10/11
    if word & 0x3f00_0000 == 0x3d00_0000 {
        let size_bits = (word >> 30) & 3;
        let opc = (word >> 22) & 3;
        let layout = match (size_bits, opc) {
            (0, 2 | 3) => Some((4u8, 16u64)),
            (0, 0 | 1) => Some((0u8, 1u64)),
            (1, 0 | 1) => Some((1u8, 2u64)),
            (2, 0 | 1) => Some((2u8, 4u64)),
            (3, 0 | 1) => Some((3u8, 8u64)),
            _ => None,
        };
        if let Some((size, scale)) = layout {
            let imm12 = u64::from((word >> 10) & 0xfff);
            let offset = (imm12 * scale) as i64;
            let load = if size == 4 { opc == 3 } else { opc == 1 };
            return Ok(Instruction::FpLoadStore {
                size,
                rt: rd,
                rn,
                offset,
                load,
                pre_index: false,
                post_index: false,
            });
        }
    }

    // SIMD & FP Load / Store Single Register (Unscaled immediate / Pre-index / Post-index)
    // Format: size[31:30] 111 1 00 opc[23:22] 0 imm9[20:12] mode[11:10] Rn[9:5] Rt[4:0]
    if word & 0x3f20_0000 == 0x3c00_0000 {
        let size_bits = (word >> 30) & 3;
        let opc = (word >> 22) & 3;
        let mode = ((word >> 10) & 3) as u8;
        let imm9 = signed_field((word >> 12) & 0x1ff, 9);
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;

        let (size, load, valid) = if opc >= 2 {
            if size_bits == 0 {
                (4u8, opc == 3, true) // 128-bit Q register
            } else {
                (0u8, false, false)
            }
        } else {
            (size_bits as u8, opc == 1, true) // 0: B, 1: H, 2: S, 3: D
        };

        if valid {
            return Ok(Instruction::FpLoadStore {
                size,
                rt,
                rn,
                offset: imm9,
                load,
                pre_index: mode == 3,
                post_index: mode == 1,
            });
        }
    }

    // SIMD & FP Load / Store Single Register (Register offset)
    // Format: size[31:30] 111 1 00 opc[23:22] 1 Rm[20:16] option[15:13] S[12] 10 Rn[9:5] Rt[4:0]
    if word & 0x3f20_0c00 == 0x3c20_0800 {
        let size_bits = (word >> 30) & 3;
        let opc = (word >> 22) & 3;
        let rm = ((word >> 16) & 31) as u8;
        let option = ((word >> 13) & 7) as u8;
        let scale = (word & (1 << 12)) != 0;
        let rt = (word & 31) as u8;
        let rn = ((word >> 5) & 31) as u8;

        let (size, load, shift_amount, valid) = if opc >= 2 {
            if size_bits == 0 {
                (4u8, opc == 3, 4u8, true)
            } else {
                (0u8, false, 0u8, false)
            }
        } else {
            (size_bits as u8, opc == 1, size_bits as u8, true)
        };

        if valid {
            return Ok(Instruction::FpLoadStoreRegister {
                size,
                rt,
                rn,
                rm,
                option,
                scale,
                shift_amount,
                load,
            });
        }
    }

    // SIMD & FP Load / Store Pair (LDP / STP)
    if word & 0x3a00_0000 == 0x2800_0000 && word & (1 << 26) != 0 {
        let opc = (word >> 30) & 3;
        let mode = (word >> 23) & 3;
        let (size, scale) = match opc {
            0 => (2u8, 4i64),
            1 => (3u8, 8i64),
            2 => (4u8, 16i64),
            _ => (0u8, 0i64),
        };
        if size != 0 {
            let imm7 = signed_field((word >> 15) & 0x7f, 7);
            let offset = imm7 * scale;
            let rt1 = (word & 31) as u8;
            let rt2 = ((word >> 10) & 31) as u8;
            return Ok(Instruction::FpLoadStorePair {
                size,
                rt1,
                rt2,
                rn,
                offset,
                load: (word & (1 << 22)) != 0,
                pre_index: mode == 3,
                post_index: mode == 1,
            });
        }
    }

    if word & 0xffe0_001f == 0xd400_0001 {
        return Ok(Instruction::SupervisorCall {
            immediate: ((word >> 5) & 0xffff) as u16,
        });
    }
    Err(ExecutionError::UnsupportedInstruction { pc, word })
}

fn signed_field(value: u32, bits: u32) -> i64 {
    ((u64::from(value) << (64 - bits)) as i64) >> (64 - bits)
}

fn decode_bit_masks(n: bool, imms: u8, immr: u8, is_64: bool) -> Option<u64> {
    let not_imms = (!imms) & 0x3f;
    let val = ((n as u32) << 6) | (not_imms as u32);
    if val == 0 {
        return None;
    }
    let len_val = 31 - val.leading_zeros();
    if len_val < 1 {
        return None;
    }
    let esize = 1usize << len_val;
    if !is_64 && esize > 32 {
        return None;
    }
    let levels = (1u8 << len_val) - 1;
    let s = imms & levels;
    let r = immr & levels;
    if s == levels {
        return None;
    }
    let welem = (1u64 << (s + 1)) - 1;
    let welem_ror = if r == 0 {
        welem
    } else {
        let es = esize as u32;
        let r32 = r as u32;
        let mask = if esize == 64 {
            u64::MAX
        } else {
            (1u64 << es) - 1
        };
        ((welem >> r32) | (welem << (es - r32))) & mask
    };
    let mut mask = 0u64;
    for i in (0..64).step_by(esize) {
        mask |= welem_ror << i;
    }
    Some(mask)
}

fn cond_name(condition: u8) -> &'static str {
    match condition & 0xf {
        0 => "eq",
        1 => "ne",
        2 => "cs",
        3 => "cc",
        4 => "mi",
        5 => "pl",
        6 => "vs",
        7 => "vc",
        8 => "hi",
        9 => "ls",
        10 => "ge",
        11 => "lt",
        12 => "gt",
        13 => "le",
        14 => "al",
        _ => "nv",
    }
}

fn reg_prefix(width: Width) -> char {
    match width {
        Width::W32 => 'w',
        Width::X64 => 'x',
    }
}

/// Names instructions executed by the extended (`ext`) path that the core decoder rejects.
fn disassemble_extended(word: u32) -> String {
    let rt = word & 0x1f;
    let name = match word & 0xffff_ffe0 {
        0xd50b_7420 => Some("dc zva"),
        0xd50b_7a20 => Some("dc cvac"),
        0xd50b_7b20 => Some("dc cvau"),
        0xd50b_7e20 => Some("dc civac"),
        0xd50b_7520 => Some("ic ivau"),
        _ => None,
    };
    match name {
        Some(name) => format!("{name}, x{rt}"),
        None => format!("raw {word:#010x}"),
    }
}

/// Disassembles an encoded 32-bit ARM64 instruction word at `pc` into standard mnemonic text.
pub fn disassemble(pc: u64, word: u32) -> String {
    let inst = match decode(pc, word) {
        Ok(i) => i,
        Err(_) => return disassemble_extended(word),
    };
    match inst {
        Instruction::Nop => "nop".to_string(),
        Instruction::ClearExclusive => "clrex".to_string(),
        Instruction::ReadThreadLocal { rd } => format!("mrs x{rd}, tpidrro_el0"),
        Instruction::Movz { width, rd, value } => {
            format!("movz {}{rd}, {value:#x}", reg_prefix(width))
        }
        Instruction::MoveWide {
            width,
            rd,
            value,
            operation,
            ..
        } => {
            let name = match operation {
                0 => "movn",
                2 => "movz",
                3 => "movk",
                _ => "mov",
            };
            format!("{name} {}{rd}, {value:#x}", reg_prefix(width))
        }
        Instruction::PcRelative {
            rd,
            displacement,
            page,
        } => {
            if page {
                let target = (pc & !0xfff).wrapping_add_signed(displacement);
                format!("adrp x{rd}, {target:#x}")
            } else {
                let target = pc.wrapping_add_signed(displacement);
                format!("adr x{rd}, {target:#x}")
            }
        }
        Instruction::AddSub {
            width,
            rd,
            rn,
            immediate,
            subtract,
            flags,
        } => {
            let p = reg_prefix(width);
            if flags && rd == 31 {
                format!("cmp {p}{rn}, #{immediate}")
            } else {
                let op = if subtract {
                    if flags {
                        "subs"
                    } else {
                        "sub"
                    }
                } else {
                    if flags {
                        "adds"
                    } else {
                        "add"
                    }
                };
                format!("{op} {p}{rd}, {p}{rn}, #{immediate}")
            }
        }
        Instruction::AddSubRegister {
            width,
            rd,
            rn,
            rm,
            subtract,
            flags,
            ..
        } => {
            let p = reg_prefix(width);
            if flags && rd == 31 {
                format!("cmp {p}{rn}, {p}{rm}")
            } else {
                let op = if subtract {
                    if flags {
                        "subs"
                    } else {
                        "sub"
                    }
                } else {
                    if flags {
                        "adds"
                    } else {
                        "add"
                    }
                };
                format!("{op} {p}{rd}, {p}{rn}, {p}{rm}")
            }
        }
        Instruction::AddSubExtended {
            width,
            rd,
            rn,
            rm,
            subtract,
            flags,
            ..
        } => {
            let p = reg_prefix(width);
            if flags && rd == 31 {
                format!("cmp {p}{rn}, {p}{rm}")
            } else {
                let op = if subtract {
                    if flags {
                        "subs"
                    } else {
                        "sub"
                    }
                } else {
                    if flags {
                        "adds"
                    } else {
                        "add"
                    }
                };
                format!("{op} {p}{rd}, {p}{rn}, {p}{rm}")
            }
        }
        Instruction::LogicalRegister {
            width,
            rd,
            rn,
            rm,
            op,
            ..
        } => {
            let p = reg_prefix(width);
            let name = match op {
                0 => "and",
                1 => "bic",
                2 => "orr",
                3 => "orn",
                4 => "eor",
                5 => "eon",
                6 => "ands",
                7 => "bics",
                _ => "logic",
            };
            if op == 2 && rn == 31 {
                format!("mov {p}{rd}, {p}{rm}")
            } else {
                format!("{name} {p}{rd}, {p}{rn}, {p}{rm}")
            }
        }
        Instruction::Bitfield {
            width,
            rd,
            rn,
            immr,
            imms,
            opc,
        } => {
            let p = reg_prefix(width);
            let name = match opc {
                0 => "sbfm",
                1 => "bfm",
                2 => "ubfm",
                _ => "bfm",
            };
            format!("{name} {p}{rd}, {p}{rn}, #{immr}, #{imms}")
        }
        Instruction::Extract {
            width,
            rd,
            rn,
            rm,
            lsb,
        } => {
            let p = reg_prefix(width);
            format!("extr {p}{rd}, {p}{rn}, {p}{rm}, #{lsb}")
        }
        Instruction::AddSubCarry {
            width,
            rd,
            rn,
            rm,
            subtract,
            flags,
        } => {
            let p = reg_prefix(width);
            let name = if subtract {
                if flags {
                    "sbcs"
                } else {
                    "sbc"
                }
            } else {
                if flags {
                    "adcs"
                } else {
                    "adc"
                }
            };
            format!("{name} {p}{rd}, {p}{rn}, {p}{rm}")
        }
        Instruction::ConditionalCompare {
            width,
            rn,
            rm_or_imm,
            is_imm,
            cond,
            def_nzcv,
            subtract,
        } => {
            let p = reg_prefix(width);
            let name = if subtract { "ccmp" } else { "ccmn" };
            if is_imm {
                format!(
                    "{name} {p}{rn}, #{rm_or_imm}, #{def_nzcv}, {}",
                    cond_name(cond)
                )
            } else {
                format!(
                    "{name} {p}{rn}, {p}{rm_or_imm}, #{def_nzcv}, {}",
                    cond_name(cond)
                )
            }
        }
        Instruction::DataProcessing1 { width, rd, rn, op } => {
            let p = reg_prefix(width);
            let name = match op {
                0 => "rbit",
                1 => "rev16",
                2 if width == Width::X64 => "rev32",
                2 | 3 => "rev",
                4 => "clz",
                5 => "cls",
                _ => "dp1",
            };
            format!("{name} {p}{rd}, {p}{rn}")
        }
        Instruction::ExclusivePair {
            wide,
            rt,
            rt2,
            rn,
            rs,
            load,
        } => {
            let p = if wide { "x" } else { "w" };
            if load {
                format!("ldaxp {p}{rt}, {p}{rt2}, [x{rn}]")
            } else {
                format!("stlxp w{rs}, {p}{rt}, {p}{rt2}, [x{rn}]")
            }
        }
        Instruction::ExclusiveLoadStore { rt, rn, load, .. } => {
            format!("{} x{rt}, [x{rn}]", if load { "ldaxr" } else { "stlxr" })
        }
        Instruction::Branch { displacement, link } => {
            let target = pc.wrapping_add_signed(displacement);
            format!("{} {target:#x}", if link { "bl" } else { "b" })
        }
        Instruction::BranchRegister { rn, link } => {
            format!("{} x{rn}", if link { "blr" } else { "br" })
        }
        Instruction::ConditionalBranch {
            displacement,
            condition,
        } => {
            let target = pc.wrapping_add_signed(displacement);
            format!("b.{} {target:#x}", cond_name(condition))
        }
        Instruction::CompareBranch {
            width,
            rt,
            displacement,
            nonzero,
        } => {
            let target = pc.wrapping_add_signed(displacement);
            format!(
                "{} {}{rt}, {target:#x}",
                if nonzero { "cbnz" } else { "cbz" },
                reg_prefix(width)
            )
        }
        Instruction::TestBitBranch {
            rt,
            bit_pos,
            displacement,
            nonzero,
        } => {
            let target = pc.wrapping_add_signed(displacement);
            format!(
                "{} x{rt}, #{bit_pos}, {target:#x}",
                if nonzero { "tbnz" } else { "tbz" }
            )
        }
        Instruction::ConditionalSelect {
            width,
            rd,
            rn,
            rm,
            cond,
            op,
        } => {
            let p = reg_prefix(width);
            let name = match op {
                0 => "csel",
                1 => "csinc",
                2 => "csinv",
                3 => "csneg",
                _ => "csel",
            };
            format!("{name} {p}{rd}, {p}{rn}, {p}{rm}, {}", cond_name(cond))
        }
        Instruction::Multiply {
            width,
            rd,
            rn,
            rm,
            ra,
            sub,
        } => {
            let p = reg_prefix(width);
            if ra == 31 {
                format!(
                    "{} {p}{rd}, {p}{rn}, {p}{rm}",
                    if sub { "mneg" } else { "mul" }
                )
            } else {
                format!(
                    "{} {p}{rd}, {p}{rn}, {p}{rm}, {p}{ra}",
                    if sub { "msub" } else { "madd" }
                )
            }
        }
        Instruction::MultiplyWide { rd, rn, rm, .. } => {
            format!("smull x{rd}, w{rn}, w{rm}")
        }
        Instruction::DataProcessing2 {
            width,
            rd,
            rn,
            rm,
            op,
        } => {
            let p = reg_prefix(width);
            let name = match op {
                2 => "udiv",
                3 => "sdiv",
                8 => "lslv",
                9 => "lsrv",
                10 => "asrv",
                11 => "rorv",
                _ => "dp2",
            };
            format!("{name} {p}{rd}, {p}{rn}, {p}{rm}")
        }
        Instruction::LogicalImmediate {
            width,
            rd,
            rn,
            imm,
            op,
        } => {
            let p = reg_prefix(width);
            let name = match op {
                0 => "and",
                1 => "orr",
                2 => "eor",
                3 => "ands",
                _ => "logic_imm",
            };
            format!("{name} {p}{rd}, {p}{rn}, #{imm:#x}")
        }
        Instruction::Return { rn } => {
            if rn == 30 {
                "ret".to_string()
            } else {
                format!("ret x{rn}")
            }
        }
        Instruction::LoadStore {
            size,
            rt,
            rn,
            offset,
            load,
            pre_index,
            post_index,
            ..
        } => {
            let p = if size == 3 { 'x' } else { 'w' };
            let op = if load { "ldr" } else { "str" };
            if pre_index {
                format!("{op} {p}{rt}, [x{rn}, #{offset}]!")
            } else if post_index {
                format!("{op} {p}{rt}, [x{rn}], #{offset}")
            } else if offset == 0 {
                format!("{op} {p}{rt}, [x{rn}]")
            } else {
                format!("{op} {p}{rt}, [x{rn}, #{offset}]")
            }
        }
        Instruction::LoadStoreRegister {
            size,
            rt,
            rn,
            rm,
            load,
            ..
        } => {
            let p = if size == 3 { 'x' } else { 'w' };
            let op = if load { "ldr" } else { "str" };
            format!("{op} {p}{rt}, [x{rn}, x{rm}]")
        }
        Instruction::LoadStorePair {
            width,
            rt1,
            rt2,
            rn,
            offset,
            load,
            pre_index,
            post_index,
            ..
        } => {
            let p = reg_prefix(width);
            let op = if load { "ldp" } else { "stp" };
            if pre_index {
                format!("{op} {p}{rt1}, {p}{rt2}, [x{rn}, #{offset}]!")
            } else if post_index {
                format!("{op} {p}{rt1}, {p}{rt2}, [x{rn}], #{offset}")
            } else if offset == 0 {
                format!("{op} {p}{rt1}, {p}{rt2}, [x{rn}]")
            } else {
                format!("{op} {p}{rt1}, {p}{rt2}, [x{rn}, #{offset}]")
            }
        }
        Instruction::SupervisorCall { immediate } => format!("svc {immediate:#x}"),
        Instruction::FpData1 { rd, rn, .. } => format!("fmov d{rd}, d{rn}"),
        Instruction::FpData2 { rd, rn, rm, .. } => format!("fadd d{rd}, d{rn}, d{rm}"),
        Instruction::FpCompare { rn, rm, .. } => format!("fcmp d{rn}, d{rm}"),
        Instruction::FpMultiplyAdd { rd, rn, rm, ra, .. } => {
            format!("fmadd d{rd}, d{rn}, d{rm}, d{ra}")
        }
        Instruction::FpLoadStore {
            rt,
            rn,
            offset,
            load,
            ..
        } => {
            format!(
                "{} q{rt}, [x{rn}, #{offset}]",
                if load { "ldr" } else { "str" }
            )
        }
        Instruction::FpLoadStoreRegister {
            rt, rn, rm, load, ..
        } => {
            format!("{} q{rt}, [x{rn}, x{rm}]", if load { "ldr" } else { "str" })
        }
        Instruction::FpLoadStorePair {
            rt1,
            rt2,
            rn,
            offset,
            load,
            ..
        } => {
            format!(
                "{} d{rt1}, d{rt2}, [x{rn}, #{offset}]",
                if load { "ldp" } else { "stp" }
            )
        }
    }
}

/// Reports whether the interpreter has a decoder for `word`.
///
/// This is a coverage probe for offline corpus audits; it does not execute anything.
#[must_use]
pub fn is_decodable(word: u32) -> bool {
    if decode(0, word).is_ok() {
        return true;
    }
    // The extension module decodes and executes in one pass, so probe it against a
    // scratch CPU with nothing mapped: a memory fault still proves the encoding was
    // recognised, because validation precedes every guest memory access.
    let mut scratch = Cpu::default();
    let mut memory = AddressSpace::default();
    !matches!(ext::execute(&mut scratch, &mut memory, word), Ok(false))
}
