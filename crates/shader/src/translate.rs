//! Maxwell vertex or fragment program -> SPIR-V 1.0 (Vulkan) translation.
//!
//! Translates a decoded [`Listing`] + [`Cfg`] with the same semantics as the
//! host reference executor ([`crate::exec`]); every instruction form the
//! executor rejects is rejected here too, and nothing is skipped.
//!
//! Control flow uses a dispatcher loop so any reducible or irreducible CFG
//! the [`Cfg`] builder accepts stays structured:
//!
//! ```text
//! loop { switch (pc) { case block_i: body; pc = next; } }
//! ```
//!
//! Fragment EXIT writes SPH outputs. Vertex AST writes Position (0x70) or
//! generic vec4 outputs (0x80 + 16n) directly. Vertex inputs use raw lanes. Registers are Function
//! variables (u32 bit patterns), predicates are bool variables.
//!
//! Host interface (contract with the renderer):
//! - constant bank `n`: uniform block `{ uvec4 data[4096]; }`, set 0 binding `n`;
//! - texture handle `h`: combined 2D float sampler, set 1 binding `h`;
//! - flat fragment indices 0x60 and 0x64 use PrimitiveId and Layer.
//!   Require device support for Geometry capability before pipeline creation.
//! - attribute 0x70..0x7c: `FragCoord.xyzw` (W is 1/w_clip in both APIs);
//! - generic attribute 0x80 + 16n + 4c: smooth vec4 input, Location `n`.
//!   The hardware interpolates attr/w linearly, so IPA PASS yields
//!   `input * FragCoord.w` and IPA MUL multiplies that by the register;
//!   perspective-correct shaders (`IPA.MUL attr, rcp(a[0x7c])`) thus give
//!   exactly the smooth Vulkan input. IPA.CONSTANT uses flat inputs.
//!   Centroid requires single-sample rasterization here. Mixing modes in
//!   one location is rejected. SPH noperspective is not implemented.
//! - colour target `t`: vec4 output Location `t`; disabled components are 0;
//! - depth output: `FragDepth` (DepthReplacing). Sample mask output fails.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::cfg::{Cfg, Terminator};
use crate::maxwell::{Instr, Listing, MufuOp, Pred, Source, XmadMode, PT, RZ};
use crate::sph::Header;

/// Largest module accepted (words).
pub const MAX_WORDS: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslateError {
    NotPixel,
    NotVertex,
    /// SPH output layout unreadable or uses a sample mask output.
    Outputs,
    Unsupported {
        at: usize,
        instr: Instr,
    },
    BadCompare {
        at: usize,
        cmp: u8,
    },
    BadBoolOp {
        at: usize,
        op: u8,
    },
    BadScale {
        at: usize,
        scale: u8,
    },
    /// Constant offset unaligned or past the 64 KiB bank.
    Constant {
        at: usize,
        bank: u8,
        offset: u32,
    },
    /// Attribute outside the supported stage interface.
    Attribute {
        at: usize,
        attr: u16,
    },
    TooLarge,
}

// Opcodes.
const OP_EXT_INST_IMPORT: u32 = 11;
const OP_EXT_INST: u32 = 12;
const OP_MEMORY_MODEL: u32 = 14;
const OP_ENTRY_POINT: u32 = 15;
const OP_EXECUTION_MODE: u32 = 16;
const OP_CAPABILITY: u32 = 17;
const OP_TYPE_VOID: u32 = 19;
const OP_TYPE_BOOL: u32 = 20;
const OP_TYPE_INT: u32 = 21;
const OP_TYPE_FLOAT: u32 = 22;
const OP_TYPE_VECTOR: u32 = 23;
const OP_TYPE_IMAGE: u32 = 25;
const OP_TYPE_SAMPLED_IMAGE: u32 = 27;
const OP_TYPE_ARRAY: u32 = 28;
const OP_TYPE_STRUCT: u32 = 30;
const OP_TYPE_POINTER: u32 = 32;
const OP_TYPE_FUNCTION: u32 = 33;
const OP_CONSTANT_TRUE: u32 = 41;
const OP_CONSTANT_FALSE: u32 = 42;
const OP_CONSTANT: u32 = 43;
const OP_FUNCTION: u32 = 54;
const OP_FUNCTION_END: u32 = 56;
const OP_VARIABLE: u32 = 59;
const OP_LOAD: u32 = 61;
const OP_STORE: u32 = 62;
const OP_ACCESS_CHAIN: u32 = 65;
const OP_DECORATE: u32 = 71;
const OP_MEMBER_DECORATE: u32 = 72;
const OP_COMPOSITE_CONSTRUCT: u32 = 80;
const OP_COMPOSITE_EXTRACT: u32 = 81;
const OP_IMAGE_SAMPLE_IMPLICIT_LOD: u32 = 87;
const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u32 = 88;
const OP_CONVERT_F_TO_U: u32 = 109;
const OP_CONVERT_F_TO_S: u32 = 110;
const OP_CONVERT_U_TO_F: u32 = 112;
const OP_IS_NAN: u32 = 156;
const OP_SHIFT_RIGHT_ARITHMETIC: u32 = 195;
const OP_BITWISE_XOR: u32 = 198;
const OP_NOT: u32 = 200;
const OP_I_EQUAL: u32 = 170;
const OP_I_NOT_EQUAL: u32 = 171;
const OP_U_GREATER_THAN_EQUAL: u32 = 174;
const OP_IMAGE_FETCH: u32 = 95;
const OP_IMAGE: u32 = 100;
const OP_IMAGE_QUERY_SIZE_LOD: u32 = 103;
const OP_CONVERT_S_TO_F: u32 = 111;
const OP_BITCAST: u32 = 124;
const OP_S_NEGATE: u32 = 126;
const OP_F_NEGATE: u32 = 127;
const OP_I_ADD: u32 = 128;
const OP_F_ADD: u32 = 129;
const OP_I_MUL: u32 = 132;
const OP_F_MUL: u32 = 133;
const OP_F_DIV: u32 = 136;
const OP_ORDERED: u32 = 162;
const OP_UNORDERED: u32 = 163;
const OP_LOGICAL_NOT_EQUAL: u32 = 165;
const OP_LOGICAL_OR: u32 = 166;
const OP_LOGICAL_AND: u32 = 167;
const OP_LOGICAL_NOT: u32 = 168;
const OP_SELECT: u32 = 169;
const OP_SHIFT_RIGHT_LOGICAL: u32 = 194;
const OP_SHIFT_LEFT_LOGICAL: u32 = 196;
const OP_BITWISE_OR: u32 = 197;
const OP_BITWISE_AND: u32 = 199;
const OP_BIT_FIELD_S_EXTRACT: u32 = 202;
const OP_BIT_FIELD_U_EXTRACT: u32 = 203;
const OP_BIT_REVERSE: u32 = 204;
const OP_I_SUB: u32 = 130;
const OP_LOOP_MERGE: u32 = 246;
const OP_SELECTION_MERGE: u32 = 247;
const OP_LABEL: u32 = 248;
const OP_BRANCH: u32 = 249;
const OP_BRANCH_CONDITIONAL: u32 = 250;
const OP_SWITCH: u32 = 251;
const OP_RETURN: u32 = 253;
const OP_UNREACHABLE: u32 = 255;

// GLSL.std.450.
const GLSL_ROUND_EVEN: u32 = 2;
const GLSL_TRUNC: u32 = 3;
const GLSL_FABS: u32 = 4;
const GLSL_SABS: u32 = 5;
const GLSL_FLOOR: u32 = 8;
const GLSL_CEIL: u32 = 9;
const GLSL_SIN: u32 = 13;
const GLSL_COS: u32 = 14;
const GLSL_EXP2: u32 = 29;
const GLSL_LOG2: u32 = 30;
const GLSL_SQRT: u32 = 31;
const GLSL_INVERSE_SQRT: u32 = 32;
const GLSL_FMA: u32 = 50;
const GLSL_NMIN: u32 = 79;
const GLSL_NMAX: u32 = 80;

const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_UNIFORM: u32 = 2;
const SC_OUTPUT: u32 = 3;
const SC_FUNCTION: u32 = 7;

const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_LOCATION: u32 = 30;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const DEC_OFFSET: u32 = 35;
const BUILTIN_FRAG_COORD: u32 = 15;
const BUILTIN_FRAG_DEPTH: u32 = 22;

/// uvec4 entries per constant bank (64 KiB).
const CBUF_VEC4S: u32 = 4096;

fn push(out: &mut Vec<u32>, op: u32, args: &[u32]) {
    out.push(((args.len() as u32 + 1) << 16) | op);
    out.extend_from_slice(args);
}

fn string_words(s: &str) -> Vec<u32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().expect("4 bytes")))
        .collect()
}

struct Types {
    void: u32,
    bool_: u32,
    uint: u32,
    int: u32,
    float: u32,
    v2f: u32,
    v2i: u32,
    v4f: u32,
    ptr_fn_uint: u32,
    ptr_fn_bool: u32,
}

struct Module {
    next: u32,
    glsl: u32,
    decorations: Vec<u32>,
    globals: Vec<u32>,
    /// Function-scope OpVariables (spliced after the entry label).
    locals: Vec<u32>,
    body: Vec<u32>,
    interface: Vec<u32>,
    capabilities: BTreeSet<u32>,
    depth_replacing: bool,
    t: Types,
    uint_consts: HashMap<u32, u32>,
    float_consts: HashMap<u32, u32>,
    int_consts: HashMap<i32, u32>,
    true_: u32,
    false_: u32,
    registers: BTreeMap<u8, u32>,
    predicates: BTreeMap<u8, u32>,
    banks: BTreeMap<u8, u32>,
    ptr_uniform_uint: Option<u32>,
    ptr_uniform_block: Option<u32>,
    vertex: bool,
    vertex_outputs: BTreeMap<u16, u32>,
    vertex_ids: BTreeMap<u16, u32>,
    generics: BTreeMap<u16, (u32, bool, bool)>,
    fragment_indices: BTreeMap<u16, u32>,
    frag_coord: Option<u32>,
    ptr_input_v4f: Option<u32>,
    textures: BTreeMap<u16, u32>,
    sampled_image: Option<u32>,
}

impl Module {
    fn new(vertex: bool) -> Module {
        let mut m = Module {
            vertex,
            vertex_outputs: BTreeMap::new(),
            vertex_ids: BTreeMap::new(),
            next: 1,
            glsl: 0,
            decorations: vec![],
            globals: vec![],
            locals: vec![],
            body: vec![],
            interface: vec![],
            capabilities: BTreeSet::from([1]),
            depth_replacing: false,
            t: Types {
                void: 0,
                bool_: 0,
                uint: 0,
                int: 0,
                float: 0,
                v2f: 0,
                v2i: 0,
                v4f: 0,
                ptr_fn_uint: 0,
                ptr_fn_bool: 0,
            },
            uint_consts: HashMap::new(),
            float_consts: HashMap::new(),
            int_consts: HashMap::new(),
            true_: 0,
            false_: 0,
            registers: BTreeMap::new(),
            predicates: BTreeMap::new(),
            banks: BTreeMap::new(),
            ptr_uniform_uint: None,
            ptr_uniform_block: None,
            generics: BTreeMap::new(),
            fragment_indices: BTreeMap::new(),
            frag_coord: None,
            ptr_input_v4f: None,
            textures: BTreeMap::new(),
            sampled_image: None,
        };
        m.glsl = m.id();
        m.t.void = m.global(OP_TYPE_VOID, &[]);
        m.t.bool_ = m.global(OP_TYPE_BOOL, &[]);
        m.t.uint = m.global(OP_TYPE_INT, &[32, 0]);
        m.t.int = m.global(OP_TYPE_INT, &[32, 1]);
        m.t.float = m.global(OP_TYPE_FLOAT, &[32]);
        m.t.v2f = m.global(OP_TYPE_VECTOR, &[m.t.float, 2]);
        m.t.v2i = m.global(OP_TYPE_VECTOR, &[m.t.int, 2]);
        m.t.v4f = m.global(OP_TYPE_VECTOR, &[m.t.float, 4]);
        m.t.ptr_fn_uint = m.global(OP_TYPE_POINTER, &[SC_FUNCTION, m.t.uint]);
        m.t.ptr_fn_bool = m.global(OP_TYPE_POINTER, &[SC_FUNCTION, m.t.bool_]);
        m.true_ = m.global(OP_CONSTANT_TRUE, &[m.t.bool_]);
        m.false_ = m.global(OP_CONSTANT_FALSE, &[m.t.bool_]);
        m
    }
    fn id(&mut self) -> u32 {
        let id = self.next;
        self.next += 1;
        id
    }
    /// Global declaration whose result id is the first operand (types).
    fn global(&mut self, op: u32, args: &[u32]) -> u32 {
        let id = self.id();
        let head = if matches!(op, OP_CONSTANT_TRUE | OP_CONSTANT_FALSE | OP_CONSTANT) {
            // Constants: result type first, then id.
            let mut v = vec![args[0], id];
            v.extend_from_slice(&args[1..]);
            v
        } else {
            let mut v = vec![id];
            v.extend_from_slice(args);
            v
        };
        push(&mut self.globals, op, &head);
        id
    }
    fn global_var(&mut self, ptr: u32, class: u32) -> u32 {
        let id = self.id();
        push(&mut self.globals, OP_VARIABLE, &[ptr, id, class]);
        id
    }
    fn decorate(&mut self, target: u32, args: &[u32]) {
        let mut v = vec![target];
        v.extend_from_slice(args);
        push(&mut self.decorations, OP_DECORATE, &v);
    }
    fn uconst(&mut self, v: u32) -> u32 {
        if let Some(&id) = self.uint_consts.get(&v) {
            return id;
        }
        let id = self.global(OP_CONSTANT, &[self.t.uint, v]);
        self.uint_consts.insert(v, id);
        id
    }
    fn iconst(&mut self, v: i32) -> u32 {
        if let Some(&id) = self.int_consts.get(&v) {
            return id;
        }
        let id = self.global(OP_CONSTANT, &[self.t.int, v as u32]);
        self.int_consts.insert(v, id);
        id
    }
    fn fconst(&mut self, v: f32) -> u32 {
        let bits = v.to_bits();
        if let Some(&id) = self.float_consts.get(&bits) {
            return id;
        }
        let id = self.global(OP_CONSTANT, &[self.t.float, bits]);
        self.float_consts.insert(bits, id);
        id
    }
    /// Body instruction with a result.
    fn op(&mut self, op: u32, ty: u32, args: &[u32]) -> u32 {
        let id = self.id();
        let mut v = vec![ty, id];
        v.extend_from_slice(args);
        push(&mut self.body, op, &v);
        id
    }
    /// Body instruction without a result.
    fn stmt(&mut self, op: u32, args: &[u32]) {
        push(&mut self.body, op, args);
    }
    fn ext(&mut self, ty: u32, inst: u32, args: &[u32]) -> u32 {
        let mut v = vec![self.glsl, inst];
        v.extend_from_slice(args);
        self.op(OP_EXT_INST, ty, &v)
    }
    fn label(&mut self, id: u32) {
        self.stmt(OP_LABEL, &[id]);
    }

    fn reg_var(&mut self, r: u8) -> u32 {
        if let Some(&v) = self.registers.get(&r) {
            return v;
        }
        let id = self.id();
        let zero = self.uconst(0);
        push(
            &mut self.locals,
            OP_VARIABLE,
            &[self.t.ptr_fn_uint, id, SC_FUNCTION, zero],
        );
        self.registers.insert(r, id);
        id
    }
    fn pred_var(&mut self, p: u8) -> u32 {
        if let Some(&v) = self.predicates.get(&p) {
            return v;
        }
        let id = self.id();
        let f = self.false_;
        push(
            &mut self.locals,
            OP_VARIABLE,
            &[self.t.ptr_fn_bool, id, SC_FUNCTION, f],
        );
        self.predicates.insert(p, id);
        id
    }
    fn reg(&mut self, r: u8) -> u32 {
        if r == RZ {
            return self.uconst(0);
        }
        let var = self.reg_var(r);
        let ty = self.t.uint;
        self.op(OP_LOAD, ty, &[var])
    }
    fn set(&mut self, r: u8, value: u32) {
        if r != RZ {
            let var = self.reg_var(r);
            self.stmt(OP_STORE, &[var, value]);
        }
    }
    fn freg(&mut self, r: u8) -> u32 {
        let u = self.reg(r);
        self.as_float(u)
    }
    fn fset(&mut self, r: u8, value: u32) {
        let u = self.as_bits(value);
        self.set(r, u);
    }
    fn as_float(&mut self, u: u32) -> u32 {
        let ty = self.t.float;
        self.op(OP_BITCAST, ty, &[u])
    }
    fn as_bits(&mut self, f: u32) -> u32 {
        let ty = self.t.uint;
        self.op(OP_BITCAST, ty, &[f])
    }
    fn pred(&mut self, p: Pred) -> u32 {
        let v = if p.index == PT {
            self.true_
        } else {
            let var = self.pred_var(p.index);
            let ty = self.t.bool_;
            self.op(OP_LOAD, ty, &[var])
        };
        if p.negate {
            let ty = self.t.bool_;
            self.op(OP_LOGICAL_NOT, ty, &[v])
        } else {
            v
        }
    }
    fn set_pred(&mut self, p: u8, v: u32) {
        if p != PT {
            let var = self.pred_var(p);
            self.stmt(OP_STORE, &[var, v]);
        }
    }

    fn constant(&mut self, at: usize, bank: u8, offset: u32) -> Result<u32, TranslateError> {
        if offset % 4 != 0 || offset >= CBUF_VEC4S * 16 {
            return Err(TranslateError::Constant { at, bank, offset });
        }
        let var = match self.banks.get(&bank) {
            Some(&v) => v,
            None => {
                let ptr = match self.ptr_uniform_block {
                    Some(p) => p,
                    None => {
                        let uint = self.t.uint;
                        let v4u = self.global(OP_TYPE_VECTOR, &[uint, 4]);
                        let len = self.uconst(CBUF_VEC4S);
                        let array = self.global(OP_TYPE_ARRAY, &[v4u, len]);
                        self.decorate(array, &[DEC_ARRAY_STRIDE, 16]);
                        let block = self.global(OP_TYPE_STRUCT, &[array]);
                        self.decorate(block, &[DEC_BLOCK]);
                        push(
                            &mut self.decorations,
                            OP_MEMBER_DECORATE,
                            &[block, 0, DEC_OFFSET, 0],
                        );
                        let p = self.global(OP_TYPE_POINTER, &[SC_UNIFORM, block]);
                        self.ptr_uniform_block = Some(p);
                        p
                    }
                };
                let var = self.global_var(ptr, SC_UNIFORM);
                self.decorate(var, &[DEC_DESCRIPTOR_SET, 0]);
                self.decorate(var, &[DEC_BINDING, u32::from(bank)]);
                self.banks.insert(bank, var);
                var
            }
        };
        let ptr = match self.ptr_uniform_uint {
            Some(p) => p,
            None => {
                let uint = self.t.uint;
                let p = self.global(OP_TYPE_POINTER, &[SC_UNIFORM, uint]);
                self.ptr_uniform_uint = Some(p);
                p
            }
        };
        let zero = self.uconst(0);
        let vec = self.uconst(offset / 16);
        let comp = self.uconst((offset / 4) % 4);
        let chain = self.op(OP_ACCESS_CHAIN, ptr, &[var, zero, vec, comp]);
        let ty = self.t.uint;
        Ok(self.op(OP_LOAD, ty, &[chain]))
    }

    fn operand(&mut self, at: usize, src: Source, float: bool) -> Result<u32, TranslateError> {
        Ok(match src {
            Source::Reg(r) => self.reg(r),
            Source::Cbuf { bank, offset } => self.constant(at, bank, offset)?,
            Source::Imm20(i) if float => self.uconst(Source::imm_f32_bits(i)),
            Source::Imm20(i) => self.uconst(Source::imm_i32(i) as u32),
        })
    }
    fn foperand(&mut self, at: usize, src: Source) -> Result<u32, TranslateError> {
        let u = self.operand(at, src, true)?;
        Ok(self.as_float(u))
    }

    fn flush_subnormal(&mut self, x: u32) -> u32 {
        let uint = self.t.uint;
        let raw = self.as_bits(x);
        let magnitude = self.uconst(0x7fff_ffff);
        let abs_bits = self.op(OP_BITWISE_AND, uint, &[raw, magnitude]);
        let min_normal = self.uconst(0x0080_0000);
        let keep = self.op(
            OP_U_GREATER_THAN_EQUAL,
            self.t.bool_,
            &[abs_bits, min_normal],
        );
        let sign = self.uconst(0x8000_0000);
        let zero = self.op(OP_BITWISE_AND, uint, &[raw, sign]);
        let flushed = self.op(OP_SELECT, uint, &[keep, raw, zero]);
        self.as_float(flushed)
    }
    fn modify(&mut self, x: u32, abs: bool, neg: bool) -> u32 {
        let ty = self.t.float;
        let x = if abs {
            self.ext(ty, GLSL_FABS, &[x])
        } else {
            x
        };
        if neg {
            self.op(OP_F_NEGATE, ty, &[x])
        } else {
            x
        }
    }
    /// NaN saturates to 0 (NMax drops the NaN).
    fn saturate(&mut self, x: u32, sat: bool) -> u32 {
        if !sat {
            return x;
        }
        let ty = self.t.float;
        let zero = self.fconst(0.0);
        let one = self.fconst(1.0);
        let lo = self.ext(ty, GLSL_NMAX, &[x, zero]);
        self.ext(ty, GLSL_NMIN, &[lo, one])
    }
    fn compare(&mut self, at: usize, cmp: u8, a: u32, b: u32) -> Result<u32, TranslateError> {
        let op = match cmp {
            0 => return Ok(self.false_),
            15 => return Ok(self.true_),
            1 => 184,
            2 => 180,
            3 => 188,
            4 => 186,
            5 => 182,
            6 => 190,
            7 => OP_ORDERED,
            8 => OP_UNORDERED,
            9 => 185,
            10 => 181,
            11 => 189,
            12 => 187,
            13 => 183,
            14 => 191,
            _ => return Err(TranslateError::BadCompare { at, cmp }),
        };
        let ty = self.t.bool_;
        Ok(self.op(op, ty, &[a, b]))
    }
    fn bool_op(&mut self, at: usize, op: u8, a: u32, b: u32) -> Result<u32, TranslateError> {
        let code = match op {
            0 => OP_LOGICAL_AND,
            1 => OP_LOGICAL_OR,
            2 => OP_LOGICAL_NOT_EQUAL,
            _ => return Err(TranslateError::BadBoolOp { at, op }),
        };
        let ty = self.t.bool_;
        Ok(self.op(code, ty, &[a, b]))
    }

    fn attribute(
        &mut self,
        at: usize,
        attr: u16,
        flat: bool,
        centroid: bool,
    ) -> Result<u32, TranslateError> {
        let ptr_in = match self.ptr_input_v4f {
            Some(p) => p,
            None => {
                let v4f = self.t.v4f;
                let p = self.global(OP_TYPE_POINTER, &[SC_INPUT, v4f]);
                self.ptr_input_v4f = Some(p);
                p
            }
        };

        let ty = self.t.float;
        match attr {
            // Direct flat IPA of integer system attributes preserves their
            // raw bits. Declare the capability needed by each Vulkan input.
            0x60 | 0x64 if !self.vertex && flat && !centroid => {
                let var = match self.fragment_indices.get(&attr) {
                    Some(&v) => v,
                    None => {
                        let builtin = if attr == 0x60 { 7 } else { 9 }; // PrimitiveId or Layer
                        self.capabilities.insert(2); // Geometry
                        let ptr = self.global(OP_TYPE_POINTER, &[SC_INPUT, self.t.int]);
                        let v = self.global_var(ptr, SC_INPUT);
                        self.decorate(v, &[DEC_BUILTIN, builtin]);
                        self.decorate(v, &[14]);
                        self.interface.push(v);
                        self.fragment_indices.insert(attr, v);
                        v
                    }
                };
                let value = self.op(OP_LOAD, self.t.int, &[var]);
                Ok(self.as_float(value))
            }
            0x70..=0x7c if !self.vertex && !flat && !centroid && attr % 4 == 0 => {
                self.frag_coord_w(ptr_in);
                let var = self.frag_coord.expect("created");
                let v = self.op(OP_LOAD, self.t.v4f, &[var]);
                Ok(self.op(OP_COMPOSITE_EXTRACT, ty, &[v, u32::from((attr - 0x70) / 4)]))
            }
            0x80..=0x27c if attr % 4 == 0 => {
                let location = (attr - 0x80) / 16;
                let var = match self.generics.get(&location) {
                    Some(&(v, f, c)) if f == flat && c == centroid => v,
                    Some(_) => return Err(TranslateError::Attribute { at, attr }),
                    None => {
                        let v = self.global_var(ptr_in, SC_INPUT);
                        self.decorate(v, &[DEC_LOCATION, u32::from(location)]);
                        self.interface.push(v);
                        if flat {
                            self.decorate(v, &[14]); // Flat
                        }
                        if centroid {
                            self.decorate(v, &[16]); // Centroid
                        }
                        self.generics.insert(location, (v, flat, centroid));
                        v
                    }
                };
                let v = self.op(OP_LOAD, self.t.v4f, &[var]);
                let c = self.op(OP_COMPOSITE_EXTRACT, ty, &[v, u32::from((attr % 16) / 4)]);
                if self.vertex || flat {
                    return Ok(c);
                }
                let fc = self.frag_coord_w(ptr_in);
                Ok(self.op(OP_F_MUL, ty, &[c, fc]))
            }
            _ => Err(TranslateError::Attribute { at, attr }),
        }
    }
    /// FragCoord.w (declares FragCoord on first use).
    fn frag_coord_w(&mut self, ptr_in: u32) -> u32 {
        let var = match self.frag_coord {
            Some(v) => v,
            None => {
                let v = self.global_var(ptr_in, SC_INPUT);
                self.decorate(v, &[DEC_BUILTIN, BUILTIN_FRAG_COORD]);
                self.interface.push(v);
                self.frag_coord = Some(v);
                v
            }
        };
        let v = self.op(OP_LOAD, self.t.v4f, &[var]);
        let ty = self.t.float;
        self.op(OP_COMPOSITE_EXTRACT, ty, &[v, 3])
    }

    fn texture(&mut self, handle: u16) -> u32 {
        let sampled = match self.sampled_image {
            Some(s) => s,
            None => {
                let float = self.t.float;
                // 2D, not depth, not arrayed, single-sampled, sampled, Unknown format.
                let image = self.global(OP_TYPE_IMAGE, &[float, 1, 0, 0, 0, 1, 0]);
                let s = self.global(OP_TYPE_SAMPLED_IMAGE, &[image]);
                self.sampled_image = Some(s);
                s
            }
        };
        let var = match self.textures.get(&handle) {
            Some(&v) => v,
            None => {
                let ptr = self.global(OP_TYPE_POINTER, &[SC_UNIFORM_CONSTANT, sampled]);
                let v = self.global_var(ptr, SC_UNIFORM_CONSTANT);
                self.decorate(v, &[DEC_DESCRIPTOR_SET, 1]);
                self.decorate(v, &[DEC_BINDING, u32::from(handle)]);
                self.textures.insert(handle, v);
                v
            }
        };
        self.op(OP_LOAD, sampled, &[var])
    }
    /// RGBA sample at level 0; a dynamic texel offset is applied to the
    /// coordinates (Vulkan forbids a non-constant Offset outside gathers).
    fn sample_lz(&mut self, handle: u16, x: u32, y: u32, offset: Option<u32>) -> u32 {
        self.sample(handle, x, y, offset, None)
    }
    /// `bias` Some: implicit level of detail plus bias; None: level 0.
    fn sample(
        &mut self,
        handle: u16,
        x: u32,
        y: u32,
        offset: Option<u32>,
        bias: Option<u32>,
    ) -> u32 {
        let image = self.texture(handle);
        let v2f = self.t.v2f;
        let mut coord = self.op(OP_COMPOSITE_CONSTRUCT, v2f, &[x, y]);
        if let Some(packed) = offset {
            self.capabilities.insert(50); // ImageQuery
            let uint = self.t.uint;
            let int = self.t.int;
            let four = self.uconst(4);
            let zero = self.uconst(0);
            let ox = self.op(OP_BIT_FIELD_S_EXTRACT, uint, &[packed, zero, four]);
            let oy = self.op(OP_BIT_FIELD_S_EXTRACT, uint, &[packed, four, four]);
            let ox = self.op(OP_BITCAST, int, &[ox]);
            let oy = self.op(OP_BITCAST, int, &[oy]);
            let v2i = self.t.v2i;
            let off = self.op(OP_COMPOSITE_CONSTRUCT, v2i, &[ox, oy]);
            let off = self.op(OP_CONVERT_S_TO_F, v2f, &[off]);
            let ty = self.global_image_type();
            let raw = self.op(OP_IMAGE, ty, &[image]);
            let lod = self.iconst(0);
            let size = self.op(OP_IMAGE_QUERY_SIZE_LOD, v2i, &[raw, lod]);
            let size = self.op(OP_CONVERT_S_TO_F, v2f, &[size]);
            let shift = self.op(OP_F_DIV, v2f, &[off, size]);
            coord = self.op(OP_F_ADD, v2f, &[coord, shift]);
        }
        let v4f = self.t.v4f;
        match bias {
            Some(b) => self.op(OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4f, &[image, coord, 0x1, b]),
            None => {
                let lod = self.fconst(0.0);
                self.op(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4f, &[image, coord, 0x2, lod])
            }
        }
    }
    fn global_image_type(&mut self) -> u32 {
        // The image type is the operand of the sampled image type.
        let sampled = self.sampled_image.expect("declared");
        // Find it: OpTypeSampledImage result `sampled` takes the image id.
        let mut i = 0;
        while i < self.globals.len() {
            let words = (self.globals[i] >> 16) as usize;
            if self.globals[i] & 0xffff == OP_TYPE_SAMPLED_IMAGE && self.globals[i + 1] == sampled {
                return self.globals[i + 2];
            }
            i += words.max(1);
        }
        unreachable!("sampled image type declared")
    }
}

/// Translate a fragment program. The SPH supplies the output layout.
pub fn translate_fragment(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<Vec<u32>, TranslateError> {
    let outputs = sph.fragment_outputs().ok_or(TranslateError::NotPixel)?;
    if outputs.sample_mask.is_some() {
        return Err(TranslateError::Outputs);
    }
    translate(listing, cfg, Some(outputs))
}

/// Translate a direct-attribute vertex program. Require a complete
/// Position and any declared Layer on every reachable exit. Layer output
/// requires SPV_EXT_shader_viewport_index_layer support on the device.
pub fn translate_vertex(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<Vec<u32>, TranslateError> {
    if validate_vertex_exports(listing, cfg, sph)? != 15 {
        return Err(TranslateError::Outputs);
    }
    translate(listing, cfg, None)
}

/// Validate declared position components and layer independently of the
/// raster backend. A partial mask supplies no implicit Z or W.
pub fn validate_vertex_exports(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<u8, TranslateError> {
    if !sph.is_vertex_program() {
        return Err(TranslateError::NotVertex);
    }
    if sph.vertex_clip_mask() != Some(0) {
        return Err(TranslateError::Outputs);
    }
    let position = match sph.vertex_position_mask() {
        // Preserve the strict full-write requirement for unspecified masks.
        Some(0) => 15,
        Some(mask) if mask & 3 == 3 => mask,
        _ => return Err(TranslateError::Outputs),
    };
    // Propagate lanes that may still be missing. A join takes the union,
    // so no single path can supply a missing component for another path.
    let mut missing = BTreeMap::<usize, u8>::new();
    let mut work = vec![(cfg.entry(), position | (u8::from(sph.exports_layer()) << 4))];
    let mut has_exit = false;
    while let Some((start, mut mask)) = work.pop() {
        if let Some(&seen) = missing.get(&start) {
            if mask & !seen == 0 {
                continue;
            }
            mask |= seen;
        }
        missing.insert(start, mask);
        let block = &cfg.blocks[&start];
        for (_, d) in &listing.instructions[block.instructions.clone()] {
            if let Instr::VertexAttribute {
                store: true,
                attr,
                count,
                ..
            } = d.instr
            {
                for lane in 0..count {
                    let addr = u32::from(attr) + 4 * u32::from(lane);
                    if (addr == 0x64 && !sph.exports_layer())
                        || ((0x70..0x80).contains(&addr)
                            && position & (1 << ((addr - 0x70) / 4)) == 0)
                    {
                        return Err(TranslateError::Outputs);
                    }
                    if !d.guard.is_always() {
                        continue;
                    }
                    if addr == 0x64 {
                        mask &= !16;
                    }
                    if (0x70..0x80).contains(&addr) {
                        mask &= !(1 << ((addr - 0x70) / 4));
                    }
                }
            }
        }
        if matches!(
            block.terminator,
            Terminator::Exit | Terminator::ExitIf { .. }
        ) {
            has_exit = true;
            if mask != 0 {
                return Err(TranslateError::Outputs);
            }
        }
        work.extend(cfg.successors(start).into_iter().map(|next| (next, mask)));
    }
    if !has_exit {
        return Err(TranslateError::Outputs);
    }
    Ok(position)
}

fn translate(
    listing: &Listing,
    cfg: &Cfg,
    fragment: Option<crate::sph::FragmentOutputs>,
) -> Result<Vec<u32>, TranslateError> {
    let dead_inputs = fragment
        .as_ref()
        .and_then(|out| crate::liveness::dead_interpolants(listing, cfg, out))
        .unwrap_or_default();
    let vertex = fragment.is_none();
    let outputs = fragment.unwrap_or(crate::sph::FragmentOutputs {
        colors: vec![],
        depth: None,
        sample_mask: None,
    });
    let mut m = Module::new(vertex);
    let code = &listing.instructions;

    let blocks: Vec<usize> = cfg.blocks.keys().copied().collect();
    let index: BTreeMap<usize, u32> = blocks
        .iter()
        .enumerate()
        .map(|(i, s)| (*s, i as u32))
        .collect();

    // Output variables.
    let ptr_out_v4f = m.global(OP_TYPE_POINTER, &[SC_OUTPUT, m.t.v4f]);
    let mut targets: BTreeMap<u8, u32> = BTreeMap::new();
    for c in &outputs.colors {
        if let std::collections::btree_map::Entry::Vacant(e) = targets.entry(c.target) {
            let v = m.global_var(ptr_out_v4f, SC_OUTPUT);
            m.decorate(v, &[DEC_LOCATION, u32::from(c.target)]);
            m.interface.push(v);
            e.insert(v);
        }
    }
    let depth = match outputs.depth {
        Some(r) => {
            let float = m.t.float;
            let ptr = m.global(OP_TYPE_POINTER, &[SC_OUTPUT, float]);
            let v = m.global_var(ptr, SC_OUTPUT);
            m.decorate(v, &[DEC_BUILTIN, BUILTIN_FRAG_DEPTH]);
            m.interface.push(v);
            m.depth_replacing = true;
            Some((v, r))
        }
        None => None,
    };

    let fn_type = m.global(OP_TYPE_FUNCTION, &[m.t.void]);
    let main = m.id();
    let entry = m.id();
    let header = m.id();
    let dispatch = m.id();
    let sw_merge = m.id();
    let cont = m.id();
    let merge = m.id();
    let labels: Vec<u32> = blocks.iter().map(|_| m.id()).collect();
    let pc = m.id();

    // Entry block body (locals are spliced in front later).
    let entry_value = m.uconst(index[&cfg.entry()]);
    let mut entry_tail = Vec::new();
    push(&mut entry_tail, OP_STORE, &[pc, entry_value]);
    push(&mut entry_tail, OP_BRANCH, &[header]);

    // Loop header and dispatcher.
    m.label(header);
    m.stmt(OP_LOOP_MERGE, &[merge, cont, 0]);
    m.stmt(OP_BRANCH, &[dispatch]);
    m.label(dispatch);
    let pc_value = m.op(OP_LOAD, m.t.uint, &[pc]);
    m.stmt(OP_SELECTION_MERGE, &[sw_merge, 0]);
    let mut switch = vec![pc_value, sw_merge];
    for (i, l) in labels.iter().enumerate() {
        switch.push(i as u32);
        switch.push(*l);
    }
    m.stmt(OP_SWITCH, &switch);

    let write_outputs = |m: &mut Module| {
        for (&target, &var) in &targets {
            let mut comps = [0u32; 4];
            for (i, slot) in comps.iter_mut().enumerate() {
                *slot = match outputs
                    .colors
                    .iter()
                    .find(|c| c.target == target && c.component as usize == i)
                {
                    Some(c) => m.freg(c.register),
                    None => m.fconst(0.0),
                };
            }
            let v4f = m.t.v4f;
            let v = m.op(OP_COMPOSITE_CONSTRUCT, v4f, &comps);
            m.stmt(OP_STORE, &[var, v]);
        }
        if let Some((var, r)) = depth {
            let v = m.freg(r);
            m.stmt(OP_STORE, &[var, v]);
        }
        m.stmt(OP_RETURN, &[]);
    };

    for (i, start) in blocks.iter().enumerate() {
        let block = &cfg.blocks[start];
        m.label(labels[i]);
        for &(at, decoded) in &code[block.instructions.clone()] {
            if is_control(&decoded.instr) || dead_inputs.contains(&at) {
                continue;
            }
            if decoded.guard.is_always() {
                instruction(&mut m, at, decoded.instr)?;
            } else {
                let cond = m.pred(decoded.guard);
                let then = m.id();
                let after = m.id();
                m.stmt(OP_SELECTION_MERGE, &[after, 0]);
                m.stmt(OP_BRANCH_CONDITIONAL, &[cond, then, after]);
                m.label(then);
                instruction(&mut m, at, decoded.instr)?;
                m.stmt(OP_BRANCH, &[after]);
                m.label(after);
            }
        }
        match block.terminator {
            Terminator::Fallthrough(n) | Terminator::Jump(n) => {
                let v = m.uconst(index[&n]);
                m.stmt(OP_STORE, &[pc, v]);
                m.stmt(OP_BRANCH, &[sw_merge]);
            }
            Terminator::Branch {
                guard,
                taken,
                not_taken,
            } => {
                let cond = m.pred(guard);
                let t = m.uconst(index[&taken]);
                let n = m.uconst(index[&not_taken]);
                let uint = m.t.uint;
                let v = m.op(OP_SELECT, uint, &[cond, t, n]);
                m.stmt(OP_STORE, &[pc, v]);
                m.stmt(OP_BRANCH, &[sw_merge]);
            }
            Terminator::Exit => write_outputs(&mut m),
            Terminator::ExitIf { guard, not_taken } => {
                let cond = m.pred(guard);
                let exit = m.id();
                let stay = m.id();
                m.stmt(OP_SELECTION_MERGE, &[stay, 0]);
                m.stmt(OP_BRANCH_CONDITIONAL, &[cond, exit, stay]);
                m.label(exit);
                write_outputs(&mut m);
                m.label(stay);
                let v = m.uconst(index[&not_taken]);
                m.stmt(OP_STORE, &[pc, v]);
                m.stmt(OP_BRANCH, &[sw_merge]);
            }
        }
    }
    m.label(sw_merge);
    m.stmt(OP_BRANCH, &[cont]);
    m.label(cont);
    m.stmt(OP_BRANCH, &[header]);
    m.label(merge);
    m.stmt(OP_UNREACHABLE, &[]);

    // pc variable.
    let ptr_fn_uint = m.t.ptr_fn_uint;
    push(&mut m.locals, OP_VARIABLE, &[ptr_fn_uint, pc, SC_FUNCTION]);

    // Assemble.
    let mut out = vec![0x0723_0203, 0x0001_0000, 0, m.next, 0];
    for cap in &m.capabilities {
        push(&mut out, OP_CAPABILITY, &[*cap]);
    }
    if m.capabilities.contains(&5254) {
        push(
            &mut out,
            10,
            &string_words("SPV_EXT_shader_viewport_index_layer"),
        );
    }
    let mut import = vec![m.glsl];
    import.extend(string_words("GLSL.std.450"));
    push(&mut out, OP_EXT_INST_IMPORT, &import);
    push(&mut out, OP_MEMORY_MODEL, &[0, 1]);
    let mut ep = vec![if vertex { 0 } else { 4 }, main];
    ep.extend(string_words("main"));
    ep.extend(&m.interface);
    push(&mut out, OP_ENTRY_POINT, &ep);
    if !vertex {
        push(&mut out, OP_EXECUTION_MODE, &[main, 7]);
    } // OriginUpperLeft
    if m.depth_replacing {
        push(&mut out, OP_EXECUTION_MODE, &[main, 12]);
    }
    out.extend(&m.decorations);
    out.extend(&m.globals);
    push(&mut out, OP_FUNCTION, &[m.t.void, main, 0, fn_type]);
    push(&mut out, OP_LABEL, &[entry]);
    out.extend(&m.locals);
    out.extend(&entry_tail);
    out.extend(&m.body);
    push(&mut out, OP_FUNCTION_END, &[]);
    out[3] = m.next;
    if out.len() > MAX_WORDS {
        return Err(TranslateError::TooLarge);
    }
    Ok(out)
}

fn is_control(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::Nop
            | Instr::Exit { .. }
            | Instr::Bra { .. }
            | Instr::Ssy { .. }
            | Instr::Sync { .. }
    )
}

/// One non-control instruction; mirrors `exec::step`.
fn instruction(m: &mut Module, at: usize, instr: Instr) -> Result<(), TranslateError> {
    let float = m.t.float;
    let uint = m.t.uint;
    let unsupported = TranslateError::Unsupported { at, instr };
    match instr {
        // SSA dependencies enforce availability of earlier register results.
        Instr::Depbar => {}
        Instr::TextureSize {
            d,
            handle,
            mask,
            lod,
        } if (1..=3).contains(&mask) && u32::from(d) + mask.count_ones() <= 255 => {
            m.capabilities.insert(50);
            let sampled = m.texture(handle);
            let ty = m.global_image_type();
            let raw = m.op(OP_IMAGE, ty, &[sampled]);
            let level = m.reg(lod);
            let lod = m.op(OP_BITCAST, m.t.int, &[level]);
            let size = m.op(OP_IMAGE_QUERY_SIZE_LOD, m.t.v2i, &[raw, lod]);
            let mut dst = d;
            for axis in 0..2 {
                if mask & (1 << axis) != 0 {
                    let value = m.op(OP_COMPOSITE_EXTRACT, m.t.int, &[size, axis]);
                    let bits = m.op(OP_BITCAST, uint, &[value]);
                    m.set(dst, bits);
                    dst += 1;
                }
            }
        }
        Instr::Ipa { .. } | Instr::Tlds2d { .. } | Instr::Texs { .. } | Instr::Tex { .. }
            if m.vertex =>
        {
            return Err(unsupported)
        }
        Instr::VertexAttribute {
            store,
            first,
            attr,
            count,
        } if m.vertex => {
            if !(1..=4).contains(&count)
                || attr % 4 != 0
                || u16::from(first) + u16::from(count) > 255
                || attr > 0x3fc
            {
                return Err(unsupported);
            }
            for i in 0..count {
                let address = attr + 4 * u16::from(i);
                if !store {
                    // System values follow the Nouveau NVC0 attribute layout.
                    // The draw must supply matching Vulkan base indices.
                    if matches!(address, 0x2f8 | 0x2fc) {
                        let var = match m.vertex_ids.get(&address) {
                            Some(&v) => v,
                            None => {
                                let ptr = m.global(OP_TYPE_POINTER, &[SC_INPUT, m.t.int]);
                                let v = m.global_var(ptr, SC_INPUT);
                                let builtin = if address == 0x2fc { 42 } else { 43 }; // VertexIndex / InstanceIndex
                                m.decorate(v, &[DEC_BUILTIN, builtin]);
                                m.interface.push(v);
                                m.vertex_ids.insert(address, v);
                                v
                            }
                        };
                        let value = m.op(OP_LOAD, m.t.int, &[var]);
                        let bits = m.op(OP_BITCAST, uint, &[value]);
                        m.set(first + i, bits);
                        continue;
                    }
                    let value = m.attribute(at, address, false, false)?;
                    m.fset(first + i, value);
                    continue;
                }
                if address == 0x64 {
                    let var = match m.vertex_outputs.get(&address) {
                        Some(&v) => v,
                        None => {
                            m.capabilities.insert(5254); // ShaderViewportIndexLayerEXT
                            let ptr = m.global(OP_TYPE_POINTER, &[SC_OUTPUT, m.t.int]);
                            let v = m.global_var(ptr, SC_OUTPUT);
                            m.decorate(v, &[DEC_BUILTIN, 9]);
                            m.interface.push(v);
                            m.vertex_outputs.insert(address, v);
                            v
                        }
                    };
                    let bits = m.reg(first + i);
                    let value = m.op(OP_BITCAST, m.t.int, &[bits]);
                    m.stmt(OP_STORE, &[var, value]);
                    continue;
                }
                if !(0x70..=0x27c).contains(&address) {
                    return Err(TranslateError::Attribute { at, attr: address });
                }
                let base = address & !15;
                let var = match m.vertex_outputs.get(&base) {
                    Some(&v) => v,
                    None => {
                        let ptr = m.global(OP_TYPE_POINTER, &[SC_OUTPUT, m.t.v4f]);
                        let v = m.global_var(ptr, SC_OUTPUT);
                        if base == 0x70 {
                            m.decorate(v, &[DEC_BUILTIN, 0]);
                        } else {
                            m.decorate(v, &[DEC_LOCATION, u32::from((base - 0x80) / 16)]);
                        }
                        m.interface.push(v);
                        m.vertex_outputs.insert(base, v);
                        v
                    }
                };
                let ptr = m.global(OP_TYPE_POINTER, &[SC_OUTPUT, float]);
                let index = m.uconst(u32::from(address % 16 / 4));
                let dst = m.op(OP_ACCESS_CHAIN, ptr, &[var, index]);
                let value = m.freg(first + i);
                m.stmt(OP_STORE, &[dst, value]);
            }
        }
        Instr::Mov { d, b, .. } => {
            let v = m.operand(at, b, false)?;
            m.set(d, v)
        }
        Instr::Mov32i { d, imm, .. } => {
            let v = m.uconst(imm);
            m.set(d, v)
        }
        Instr::Fadd {
            d,
            a,
            b,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            sat,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs_a, neg_a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, abs_b, neg_b);
            let v = m.op(OP_F_ADD, float, &[x, y]);
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Fmul {
            d,
            a,
            b,
            neg_b,
            sat,
            scale,
        } => {
            let k = match scale {
                0 => 1.0,
                1 => 0.5,
                2 => 0.25,
                3 => 0.125,
                4 => 8.0,
                5 => 4.0,
                6 => 2.0,
                _ => return Err(TranslateError::BadScale { at, scale }),
            };
            let x = m.freg(a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, false, neg_b);
            let mut v = m.op(OP_F_MUL, float, &[x, y]);
            if scale != 0 {
                let kc = m.fconst(k);
                v = m.op(OP_F_MUL, float, &[v, kc]);
            }
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Fmul32i { d, a, imm, sat } => {
            let x = m.freg(a);
            let y = m.fconst(f32::from_bits(imm));
            let v = m.op(OP_F_MUL, float, &[x, y]);
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Ffma {
            d,
            a,
            b,
            c,
            neg_b,
            neg_c,
            sat,
        } => {
            let x = m.freg(a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, false, neg_b);
            let z = m.foperand(at, c)?;
            let z = m.modify(z, false, neg_c);
            let v = m.ext(float, GLSL_FMA, &[x, y, z]);
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Fmnmx {
            d,
            a,
            b,
            pred,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs_a, neg_a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, abs_b, neg_b);
            let lo = m.ext(float, GLSL_NMIN, &[x, y]);
            let hi = m.ext(float, GLSL_NMAX, &[x, y]);
            let p = m.pred(pred);
            let v = m.op(OP_SELECT, float, &[p, lo, hi]);
            m.fset(d, v)
        }
        Instr::Isetp {
            p,
            q,
            a,
            b,
            signed,
            cmp,
            bop,
            c,
        } => {
            let mut x = m.reg(a);
            let mut y = m.operand(at, b, false)?;
            if signed {
                let sign = m.uconst(1 << 31);
                x = m.op(OP_BITWISE_XOR, uint, &[x, sign]);
                y = m.op(OP_BITWISE_XOR, uint, &[y, sign]);
            }
            let bool_ = m.t.bool_;
            let r = match cmp {
                0 | 7 => m.op(
                    if cmp == 0 { OP_I_NOT_EQUAL } else { OP_I_EQUAL },
                    bool_,
                    &[x, x],
                ),
                2 | 5 => m.op(
                    if cmp == 2 { OP_I_EQUAL } else { OP_I_NOT_EQUAL },
                    bool_,
                    &[x, y],
                ),
                1 | 3 | 4 | 6 => {
                    let pair = if matches!(cmp, 1 | 6) { [x, y] } else { [y, x] };
                    let ge = m.op(OP_U_GREATER_THAN_EQUAL, bool_, &pair);
                    if matches!(cmp, 1 | 4) {
                        m.op(OP_LOGICAL_NOT, bool_, &[ge])
                    } else {
                        ge
                    }
                }
                _ => return Err(unsupported),
            };
            let cv = m.pred(c);
            let pv = m.bool_op(at, bop, r, cv)?;
            let nr = m.op(OP_LOGICAL_NOT, bool_, &[r]);
            let qv = m.bool_op(at, bop, nr, cv)?;
            m.set_pred(p, pv);
            m.set_pred(q, qv);
        }
        Instr::Bfe {
            d,
            a,
            b,
            signed,
            reverse,
        } => {
            let ctrl = m.operand(at, b, false)?;
            let mut x = m.reg(a);
            if reverse {
                x = m.op(OP_BIT_REVERSE, uint, &[x]);
            }
            let zero = m.uconst(0);
            let eight = m.uconst(8);
            let bits = m.uconst(32);
            let last = m.uconst(31);
            let start = m.op(OP_BIT_FIELD_U_EXTRACT, uint, &[ctrl, zero, eight]);
            let width = m.op(OP_BIT_FIELD_U_EXTRACT, uint, &[ctrl, eight, eight]);
            // Keep both arguments legal even in the unselected path.
            let outside = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[start, bits]);
            let pos = m.op(OP_SELECT, uint, &[outside, last, start]);
            let available = m.op(OP_I_SUB, uint, &[bits, pos]);
            let wide = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[width, available]);
            let n = m.op(OP_SELECT, uint, &[wide, available, width]);
            let mut v = m.op(
                if signed {
                    OP_BIT_FIELD_S_EXTRACT
                } else {
                    OP_BIT_FIELD_U_EXTRACT
                },
                uint,
                &[x, pos, n],
            );
            if !signed {
                v = m.op(OP_SELECT, uint, &[outside, zero, v]);
            }
            m.set(d, v);
        }
        Instr::Imnmx {
            d,
            a,
            b,
            signed,
            pred,
        } => {
            let x = m.reg(a);
            let y = m.operand(at, b, false)?;
            let sign = m.uconst(if signed { 1 << 31 } else { 0 });
            let u = m.op(OP_BITWISE_XOR, uint, &[x, sign]);
            let v = m.op(OP_BITWISE_XOR, uint, &[y, sign]);
            let ge = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[u, v]);
            let lo = m.op(OP_SELECT, uint, &[ge, y, x]);
            let hi = m.op(OP_SELECT, uint, &[ge, x, y]);
            let min = m.pred(pred);
            let val = m.op(OP_SELECT, uint, &[min, lo, hi]);
            m.set(d, val);
        }
        Instr::Fsetp {
            p,
            q,
            a,
            b,
            cmp,
            bop,
            c,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs_a, neg_a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, abs_b, neg_b);
            let r = m.compare(at, cmp, x, y)?;
            let cv = m.pred(c);
            let pv = m.bool_op(at, bop, r, cv)?;
            let bool_ = m.t.bool_;
            let nr = m.op(OP_LOGICAL_NOT, bool_, &[r]);
            let qv = m.bool_op(at, bop, nr, cv)?;
            m.set_pred(p, pv);
            m.set_pred(q, qv);
        }
        Instr::Psetp {
            p,
            q,
            a,
            b,
            c,
            bop1,
            bop2,
        } => {
            let av = m.pred(a);
            let bv = m.pred(b);
            let r = m.bool_op(at, bop1, av, bv)?;
            let cv = m.pred(c);
            let pv = m.bool_op(at, bop2, r, cv)?;
            let bool_ = m.t.bool_;
            let nr = m.op(OP_LOGICAL_NOT, bool_, &[r]);
            let qv = m.bool_op(at, bop2, nr, cv)?;
            m.set_pred(p, pv);
            m.set_pred(q, qv);
        }
        Instr::Mufu {
            d,
            a,
            op,
            neg,
            abs,
            sat,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs, neg);
            let v = match op {
                MufuOp::Cos => m.ext(float, GLSL_COS, &[x]),
                MufuOp::Sin => m.ext(float, GLSL_SIN, &[x]),
                MufuOp::Ex2 => m.ext(float, GLSL_EXP2, &[x]),
                MufuOp::Lg2 => m.ext(float, GLSL_LOG2, &[x]),
                MufuOp::Rcp => {
                    let one = m.fconst(1.0);
                    m.op(OP_F_DIV, float, &[one, x])
                }
                MufuOp::Rsq => m.ext(float, GLSL_INVERSE_SQRT, &[x]),
                MufuOp::Sqrt => m.ext(float, GLSL_SQRT, &[x]),
                MufuOp::Rcp64h | MufuOp::Rsq64h => return Err(unsupported),
            };
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Iscadd {
            d,
            a,
            b,
            shift,
            neg_a,
            neg_b,
        } if shift < 32 => {
            let x = m.reg(a);
            let amount = m.uconst(u32::from(shift));
            let mut scaled = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[x, amount]);
            let mut addend = m.operand(at, b, false)?;
            if neg_a {
                scaled = m.op(OP_S_NEGATE, uint, &[scaled]);
            }
            if neg_b {
                addend = m.op(OP_S_NEGATE, uint, &[addend]);
            }
            let result = m.op(OP_I_ADD, uint, &[scaled, addend]);
            m.set(d, result)
        }
        Instr::Iadd {
            cc: false,
            d,
            a,
            b,
            neg_a,
            neg_b,
            sat: false,
            x: false,
        } => {
            let mut x = m.reg(a);
            let mut y = m.operand(at, b, false)?;
            if neg_a {
                x = m.op(OP_S_NEGATE, uint, &[x]);
            }
            if neg_b {
                y = m.op(OP_S_NEGATE, uint, &[y]);
            }
            let v = m.op(OP_I_ADD, uint, &[x, y]);
            m.set(d, v)
        }
        Instr::Fcmp { d, a, b, c, cmp } => {
            let z = m.foperand(at, c)?;
            let zero = m.fconst(0.0);
            let r = m.compare(at, cmp, z, zero)?;
            let av = m.reg(a);
            let bv = m.operand(at, b, true)?;
            let v = m.op(OP_SELECT, uint, &[r, av, bv]);
            m.set(d, v)
        }
        Instr::Fset {
            d,
            a,
            b,
            cmp,
            bop,
            c,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            float_result,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs_a, neg_a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, abs_b, neg_b);
            let r = m.compare(at, cmp, x, y)?;
            let cv = m.pred(c);
            let v = m.bool_op(at, bop, r, cv)?;
            let on = m.uconst(if float_result {
                1.0f32.to_bits()
            } else {
                u32::MAX
            });
            let off = m.uconst(0);
            let out = m.op(OP_SELECT, uint, &[v, on, off]);
            m.set(d, out)
        }
        Instr::Ipa {
            d,
            attr,
            index,
            multiplier,
            mode,
            sample,
            sat,
        } if index == RZ && ((mode <= 1 && sample <= 1) || (mode == 2 && sample == 0)) => {
            let mut v = m.attribute(at, attr, mode == 2, sample == 1)?;
            if mode == 1 {
                let k = m.freg(multiplier);
                v = m.op(OP_F_MUL, float, &[v, k]);
            }
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Xmad {
            d,
            a,
            b,
            c,
            sign_a,
            sign_b,
            high_a,
            high_b,
            psl,
            mrg,
            x: false,
            cc: false,
            mode,
        } => {
            let half = |m: &mut Module, v: u32, high: bool, signed: bool| -> u32 {
                let at = m.uconst(if high { 16 } else { 0 });
                let w = m.uconst(16);
                let op = if signed {
                    OP_BIT_FIELD_S_EXTRACT
                } else {
                    OP_BIT_FIELD_U_EXTRACT
                };
                m.op(op, uint, &[v, at, w])
            };
            let bv = match b {
                Source::Imm20(i) => m.uconst(i & 0xffff),
                _ => m.operand(at, b, false)?,
            };
            let av = m.reg(a);
            let ha = half(m, av, high_a, sign_a);
            let hb = half(m, bv, high_b, sign_b);
            let mut product = m.op(OP_I_MUL, uint, &[ha, hb]);
            let sixteen = m.uconst(16);
            if psl {
                product = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[product, sixteen]);
            }
            let cv = m.reg(c);
            let addend = match mode {
                XmadMode::Full => cv,
                XmadMode::Lo => {
                    let mask = m.uconst(0xffff);
                    m.op(OP_BITWISE_AND, uint, &[cv, mask])
                }
                XmadMode::Hi => m.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[cv, sixteen]),
                XmadMode::Bcc => {
                    let s = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[bv, sixteen]);
                    m.op(OP_I_ADD, uint, &[cv, s])
                }
                XmadMode::Csfu => {
                    let zero = m.uconst(0);
                    let shift = m.uconst(31);
                    let mut corrected = cv;
                    for (value, other) in [(ha, hb), (hb, ha)] {
                        let sign = m.op(OP_SHIFT_RIGHT_ARITHMETIC, uint, &[value, shift]);
                        let delta = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[sign, sixteen]);
                        let skip = m.op(OP_I_EQUAL, m.t.bool_, &[other, zero]);
                        let delta = m.op(OP_SELECT, uint, &[skip, zero, delta]);
                        corrected = m.op(OP_I_ADD, uint, &[corrected, delta]);
                    }
                    corrected
                }
            };
            let mut v = m.op(OP_I_ADD, uint, &[product, addend]);
            if mrg {
                let mask = m.uconst(0xffff);
                let lo = m.op(OP_BITWISE_AND, uint, &[v, mask]);
                let hi = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[bv, sixteen]);
                v = m.op(OP_BITWISE_OR, uint, &[lo, hi]);
            }
            m.set(d, v)
        }
        Instr::Tlds2d {
            explicit: _,
            aoffi: _,
            d0,
            d1,
            a,
            b,
            handle,
            mask,
        }
        | Instr::Texs {
            d0,
            d1,
            a,
            b,
            handle,
            kind: 1..=3,
            mask,
        } => {
            let comps = crate::exec::texs_components(mask, d1 != RZ).ok_or(unsupported.clone())?;
            if d0 == RZ {
                return Err(unsupported);
            }
            let texel = match instr {
                Instr::Tlds2d {
                    explicit, aoffi, ..
                } => {
                    if ((explicit || aoffi) && a >= 254) || (explicit && aoffi && b >= 254) {
                        return Err(unsupported);
                    }
                    let sampled = m.texture(handle);
                    let ty = m.global_image_type();
                    let image = m.op(OP_IMAGE, ty, &[sampled]);
                    let mut xy = [a, if explicit || aoffi { a + 1 } else { b }].map(|r| m.reg(r));
                    if aoffi {
                        let packed = m.reg(b + u8::from(explicit));
                        let four = m.uconst(4);
                        for (i, v) in xy.iter_mut().enumerate() {
                            let pos = m.uconst(i as u32 * 4);
                            let delta = m.op(OP_BIT_FIELD_S_EXTRACT, uint, &[packed, pos, four]);
                            *v = m.op(OP_I_ADD, uint, &[*v, delta]);
                        }
                    }
                    let xy = xy.map(|v| m.op(OP_BITCAST, m.t.int, &[v]));
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v2i, &xy);
                    let lod = if explicit { m.reg(b) } else { m.uconst(0) };
                    m.op(OP_IMAGE_FETCH, m.t.v4f, &[image, coord, 2, lod])
                }
                Instr::Texs { kind: 3, .. } => {
                    let image = m.texture(handle);
                    let xy = [a, a.saturating_add(1)].map(|r| m.freg(r));
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v2f, &xy);
                    let lod = m.freg(b);
                    m.op(
                        OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                        m.t.v4f,
                        &[image, coord, 2, lod],
                    )
                }
                Instr::Texs { kind: 1, .. } => {
                    let image = m.texture(handle);
                    let xy = [a, b].map(|r| m.freg(r));
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v2f, &xy);
                    m.op(OP_IMAGE_SAMPLE_IMPLICIT_LOD, m.t.v4f, &[image, coord])
                }
                _ => {
                    let x = m.freg(a);
                    let y = m.freg(b);
                    m.sample_lz(handle, x, y, None)
                }
            };
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            for (i, c) in comps.iter().enumerate() {
                let v = m.op(OP_COMPOSITE_EXTRACT, float, &[texel, *c as u32]);
                m.fset(targets[i], v);
            }
        }
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 2,
            mask,
            dc: false,
            aoffi,
            blod: 1,
            ndv: false,
            ..
        } if d != RZ && a != RZ && (!aoffi || b != RZ) => {
            let offset = if aoffi { Some(m.reg(b)) } else { None };
            let x = m.freg(a);
            let y = m.freg(a.saturating_add(1));
            let texel = m.sample_lz(handle, x, y, offset);
            let mut target = d;
            for c in 0..4u32 {
                if mask & (1 << c) != 0 {
                    let v = m.op(OP_COMPOSITE_EXTRACT, float, &[texel, c]);
                    m.fset(target, v);
                    target = target.saturating_add(1);
                }
            }
        }
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 2,
            mask,
            dc: false,
            aoffi,
            blod: 2,
            ndv: false,
            ..
        } if d != RZ && a != RZ && b != RZ => {
            let bias = m.freg(b);
            let offset = if aoffi {
                Some(m.reg(b.saturating_add(1)))
            } else {
                None
            };
            let x = m.freg(a);
            let y = m.freg(a.saturating_add(1));
            let texel = m.sample(handle, x, y, offset, Some(bias));
            let mut target = d;
            for c in 0..4u32 {
                if mask & (1 << c) != 0 {
                    let v = m.op(OP_COMPOSITE_EXTRACT, float, &[texel, c]);
                    m.fset(target, v);
                    target = target.saturating_add(1);
                }
            }
        }
        Instr::Extend {
            d,
            b,
            width,
            shift,
            signed,
        }
        | Instr::I2f {
            d,
            b,
            width,
            shift,
            signed,
            ..
        } => {
            if !matches!(width, 8 | 16 | 32) || shift >= 32 || shift % width != 0 {
                return Err(TranslateError::Unsupported { at, instr });
            }
            let mut v = m.operand(at, b, false)?;
            if width != 32 {
                let left = m.uconst((32 - width - shift) as u32);
                let right = m.uconst((32 - width) as u32);
                v = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[v, left]);
                v = m.op(
                    if signed {
                        OP_SHIFT_RIGHT_ARITHMETIC
                    } else {
                        OP_SHIFT_RIGHT_LOGICAL
                    },
                    uint,
                    &[v, right],
                );
            }
            let Instr::I2f { abs, neg, .. } = instr else {
                m.set(d, v);
                return Ok(());
            };
            if abs && signed {
                v = m.ext(uint, GLSL_SABS, &[v]);
            }
            if neg {
                v = m.op(OP_S_NEGATE, uint, &[v]);
            }
            let op = if signed {
                let int = m.t.int;
                v = m.op(OP_BITCAST, int, &[v]);
                OP_CONVERT_S_TO_F
            } else {
                OP_CONVERT_U_TO_F
            };
            let x = m.op(op, float, &[v]);
            m.fset(d, x)
        }
        Instr::F2f {
            d,
            b,
            round,
            ftz,
            neg,
            abs,
            sat,
        } => {
            let mut x = m.foperand(at, b)?;
            if ftz {
                x = m.flush_subnormal(x);
            }
            let x = m.modify(x, abs, neg);
            let result = match round {
                None => x,
                Some(0) => m.ext(float, GLSL_ROUND_EVEN, &[x]),
                Some(1) => m.ext(float, GLSL_FLOOR, &[x]),
                Some(2) => m.ext(float, GLSL_CEIL, &[x]),
                Some(3) => m.ext(float, GLSL_TRUNC, &[x]),
                _ => return Err(unsupported),
            };
            let value = m.saturate(result, sat);
            m.fset(d, value)
        }
        Instr::NarrowU16 { d, b, sat } => {
            let x = m.operand(at, b, false)?;
            let mask = m.uconst(65535);
            let v = if sat {
                let over = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[x, mask]);
                m.op(OP_SELECT, uint, &[over, mask, x])
            } else {
                m.op(OP_BITWISE_AND, uint, &[x, mask])
            };
            m.set(d, v)
        }
        Instr::F2i {
            narrow,
            ftz,
            d,
            b,
            signed,
            round,
            neg,
            abs,
        } => {
            let mut x = m.foperand(at, b)?;
            if ftz {
                x = m.flush_subnormal(x);
            }
            let x = m.modify(x, abs, neg);
            let r = match round {
                0 => m.ext(float, GLSL_ROUND_EVEN, &[x]),
                1 => m.ext(float, GLSL_FLOOR, &[x]),
                2 => m.ext(float, GLSL_CEIL, &[x]),
                _ => m.ext(float, GLSL_TRUNC, &[x]),
            };
            // Clamp into the convertible range, then patch the saturated
            // high end and NaN (both selects see defined values).
            let (lo, hi_in, limit, top) = if narrow {
                (0.0, 65535.0, 65536.0, 65535u32)
            } else if signed {
                (
                    -2147483648.0f32,
                    2147483520.0f32,
                    2147483648.0f32,
                    0x7fff_ffffu32,
                )
            } else {
                (0.0, 4294967040.0, 4294967296.0, u32::MAX)
            };
            let lo_c = m.fconst(lo);
            let hi_c = m.fconst(hi_in);
            let clamped = m.ext(float, GLSL_NMAX, &[r, lo_c]);
            let clamped = m.ext(float, GLSL_NMIN, &[clamped, hi_c]);
            let converted = if signed {
                let int = m.t.int;
                let i = m.op(OP_CONVERT_F_TO_S, int, &[clamped]);
                m.op(OP_BITCAST, uint, &[i])
            } else {
                m.op(OP_CONVERT_F_TO_U, uint, &[clamped])
            };
            let bool_ = m.t.bool_;
            let limit_c = m.fconst(limit);
            let over = m.op(190, bool_, &[r, limit_c]);
            let top_c = m.uconst(top);
            let v = m.op(OP_SELECT, uint, &[over, top_c, converted]);
            let nan = m.op(OP_IS_NAN, bool_, &[r]);
            let zero = m.uconst(0);
            let v = m.op(OP_SELECT, uint, &[nan, zero, v]);
            m.set(d, v)
        }
        Instr::Iadd32i { d, a, imm, neg_a } => {
            let x = m.reg(a);
            let x = if neg_a {
                m.op(OP_S_NEGATE, uint, &[x])
            } else {
                x
            };
            let y = m.uconst(imm);
            let v = m.op(OP_I_ADD, uint, &[x, y]);
            m.set(d, v)
        }
        Instr::Fadd32i {
            d,
            a,
            imm,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
        } => {
            let x = m.freg(a);
            let x = m.modify(x, abs_a, neg_a);
            let y = m.fconst(f32::from_bits(imm));
            let y = m.modify(y, abs_b, neg_b);
            let v = m.op(OP_F_ADD, float, &[x, y]);
            m.fset(d, v)
        }
        Instr::Shift {
            d,
            a,
            b,
            left,
            signed,
            wrap,
        } => {
            let x = m.reg(a);
            let mut n = m.operand(at, b, false)?;
            if wrap {
                let mask = m.uconst(31);
                n = m.op(OP_BITWISE_AND, uint, &[n, mask]);
            }
            // Shifts by >= 32 are undefined in SPIR-V: shift by n & 31 and
            // select the saturated value.
            let mask = m.uconst(31);
            let safe = m.op(OP_BITWISE_AND, uint, &[n, mask]);
            let op = match (left, signed) {
                (true, _) => OP_SHIFT_LEFT_LOGICAL,
                (false, false) => OP_SHIFT_RIGHT_LOGICAL,
                (false, true) => OP_SHIFT_RIGHT_ARITHMETIC,
            };
            let shifted = m.op(op, uint, &[x, safe]);
            let v = if wrap {
                shifted
            } else {
                let saturated = if signed {
                    m.op(OP_SHIFT_RIGHT_ARITHMETIC, uint, &[x, mask])
                } else {
                    m.uconst(0)
                };
                let bool_ = m.t.bool_;
                let thirty_two = m.uconst(32);
                let big = m.op(OP_U_GREATER_THAN_EQUAL, bool_, &[n, thirty_two]);
                m.op(OP_SELECT, uint, &[big, saturated, shifted])
            };
            m.set(d, v)
        }
        Instr::Lop3 { d, a, b, c, lut } => {
            let mut values = [0; 8];
            for (i, id) in values.iter_mut().enumerate() {
                *id = m.uconst(if lut & (1 << i) == 0 { 0 } else { u32::MAX });
            }
            // Fold adjacent rows with a bitwise multiplexer.
            for (j, x) in [m.reg(c), m.operand(at, b, false)?, m.reg(a)]
                .into_iter()
                .enumerate()
            {
                for i in 0..(4 >> j) {
                    let lo = values[i * 2];
                    let hi = values[i * 2 + 1];
                    values[i] = if lo == hi {
                        lo
                    } else {
                        let diff = m.op(OP_BITWISE_XOR, uint, &[lo, hi]);
                        let flip = m.op(OP_BITWISE_AND, uint, &[x, diff]);
                        m.op(OP_BITWISE_XOR, uint, &[lo, flip])
                    };
                }
            }
            m.set(d, values[0])
        }
        Instr::Lop {
            predicate,
            d,
            a,
            b,
            op,
            inv_a,
            inv_b,
        } => {
            let y = m.operand(at, b, false)?;
            let y = if inv_b { m.op(OP_NOT, uint, &[y]) } else { y };
            let mut x = m.reg(a);
            if inv_a {
                x = m.op(OP_NOT, uint, &[x]);
            }
            let v = match op {
                0 => m.op(OP_BITWISE_AND, uint, &[x, y]),
                1 => m.op(OP_BITWISE_OR, uint, &[x, y]),
                2 => m.op(OP_BITWISE_XOR, uint, &[x, y]),
                _ => y,
            };
            if let Some((index, nonzero)) = predicate {
                let zero = m.uconst(0);
                let result = m.op(
                    if nonzero { OP_I_NOT_EQUAL } else { OP_I_EQUAL },
                    m.t.bool_,
                    &[v, zero],
                );
                m.set_pred(index, result);
            }
            m.set(d, v)
        }
        Instr::Lop32i {
            d,
            a,
            imm,
            op,
            inv_a,
        } => {
            let mut x = m.reg(a);
            if inv_a {
                x = m.op(OP_NOT, uint, &[x]);
            }
            let y = m.uconst(imm);
            let v = match op {
                0 => m.op(OP_BITWISE_AND, uint, &[x, y]),
                1 => m.op(OP_BITWISE_OR, uint, &[x, y]),
                2 => m.op(OP_BITWISE_XOR, uint, &[x, y]),
                _ => y,
            };
            m.set(d, v)
        }
        Instr::Sel { d, a, b, pred } => {
            let p = m.pred(pred);
            let x = m.reg(a);
            let y = m.operand(at, b, false)?;
            let v = m.op(OP_SELECT, uint, &[p, x, y]);
            m.set(d, v)
        }
        Instr::Rro { d, b, neg, abs } => {
            let x = m.foperand(at, b)?;
            let v = m.modify(x, abs, neg);
            m.fset(d, v)
        }
        _ => return Err(unsupported),
    }
    Ok(())
}
