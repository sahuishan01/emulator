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
//!   [`translate_fragment_bound`] numbers banks and handles from 0 instead
//!   and lists them; array views use the same scheme with an arrayed image;
//! - colour target `t`: vec4 output Location `t`; disabled components are 0;
//! - depth output: `FragDepth` (DepthReplacing). Sample mask output fails.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::cfg::{Cfg, Terminator};
use crate::maxwell::{
    lane, lanes_fit, HalfArg, HalfBits, HalfOp, Instr, Listing, MufuOp, Pred, Source, XmadMode, PT,
    RZ,
};
use crate::pixel_store::{
    pixel_stores, storage_stores, PixelStores, StorageStores, StoreHandle, StoreTarget,
};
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
    /// Something other than a fetch reads an integer channel of a texture.
    IntegerSample,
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
    /// One handle used as both a plain and an arrayed view.
    TextureView {
        at: usize,
        handle: u16,
    },
    /// An image store that is not an output of the fragment itself.
    Stores(&'static str),
    TooLarge,
}

/// What the image behind a texture handle has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImageKind {
    /// Two-dimensional.
    Plain,
    /// Layers of two dimensions.
    Array,
    /// Three-dimensional.
    Volume,
    /// The six faces of one cube.
    Cube,
}

/// What a translated fragment module expects to be bound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Interface {
    /// Constant banks; the position is the binding in set 0.
    pub banks: Vec<u8>,
    /// Banks also read at computed offsets.
    pub dynamic_banks: BTreeSet<u8>,
    /// Every word read at a fixed offset.
    pub constants: BTreeSet<(u8, u32)>,
    /// Offsets of the loads from global memory. The registers each one sets are
    /// 16 bytes of [`GLOBAL_BANK`], in this order.
    pub loads: Vec<usize>,
    /// Handle and what it has to show; the position is the binding in set 1.
    pub textures: Vec<(u16, ImageKind)>,
    /// Bitmask of RGBA channels read from each entry of `textures`.
    pub texture_masks: Vec<u8>,
    /// Offsets of the instructions that read each of `textures`.
    pub texture_reads: Vec<BTreeSet<usize>>,
    /// Input location, then whether it is flat.
    pub varyings: Vec<(u16, bool)>,
    /// Which of these locations holds 1 for a triangle seen from the front and
    /// 0 for one seen from behind. No guest varying uses it.
    pub front: Option<u16>,
    /// Which of these locations holds the primitive index, as an integer float.
    pub primitive: Option<u16>,
    /// Which of these locations holds the layer index, as an integer float.
    pub layer: Option<u16>,
    /// PrimitiveId or Layer is read.
    pub indices: bool,
    /// The guest's numbers of the colour outputs. Their locations are their
    /// positions here.
    pub targets: Vec<u8>,
    /// Layers of images that the program stores to, each of which is the
    /// colour output of the same number instead. Then there are no others.
    /// Alpha is one where the program stored and all is zero where it did not.
    pub stores: Vec<StoreTarget>,
    /// Alpha is always one.
    pub stores_complete: bool,
    /// Storage-image handles in set 2 (`0..storage_handles.len()`).
    pub storage_handles: Vec<StoreHandle>,
    /// Bitmask of `storage_handles` targeted by `SurfaceMax` (requires integer).
    pub storage_max_mask: u32,
    /// True if any storage-image operation is `SurfaceStore`, whose packed
    /// format depends on whether the bound surface is R32 or RGB11F.
    pub storage_has_store: bool,
    /// The buffer for marks has to be bound.
    pub marks: bool,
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
const OP_CONSTANT_COMPOSITE: u32 = 44;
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
const OP_F_SUB: u32 = 131;
const OP_U_LESS_THAN: u32 = 176;
const OP_I_EQUAL: u32 = 170;
const OP_I_NOT_EQUAL: u32 = 171;
const OP_U_GREATER_THAN_EQUAL: u32 = 174;
const OP_IMAGE_FETCH: u32 = 95;
const OP_IMAGE_GATHER: u32 = 96;
const OP_IMAGE_WRITE: u32 = 99;
const OP_KILL: u32 = 252;
const OP_IMAGE: u32 = 100;
const OP_IMAGE_QUERY_SIZE_LOD: u32 = 103;
const OP_IMAGE_QUERY_SIZE: u32 = 104;
const OP_ATOMIC_U_MAX: u32 = 239;
const OP_IMAGE_TEXEL_POINTER: u32 = 60;
const OP_GROUP_NON_UNIFORM_QUAD_SWAP: u32 = 366;
const OP_DPDX_FINE: u32 = 210;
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
const OP_F_UNORD_EQUAL: u32 = 181;
const OP_F_UNORD_LESS_THAN: u32 = 185;
const OP_LOGICAL_NOT: u32 = 168;
const OP_SELECT: u32 = 169;
const OP_F_ORD_GREATER_THAN: u32 = 186;
const OP_SHIFT_RIGHT_LOGICAL: u32 = 194;
const OP_SHIFT_LEFT_LOGICAL: u32 = 196;
const OP_BITWISE_OR: u32 = 197;
const OP_BITWISE_AND: u32 = 199;
const OP_BIT_FIELD_INSERT: u32 = 201;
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
const GLSL_EXP2: u32 = 29;
const GLSL_LOG2: u32 = 30;
const GLSL_SQRT: u32 = 31;
const GLSL_INVERSE_SQRT: u32 = 32;
const GLSL_FMA: u32 = 50;
const GLSL_PACK_HALF: u32 = 58;
const GLSL_UNPACK_HALF: u32 = 62;
const GLSL_FIND_UMSB: u32 = 75;
const GLSL_NMIN: u32 = 79;
const GLSL_NMAX: u32 = 80;

const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_UNIFORM: u32 = 2;
const SC_OUTPUT: u32 = 3;
const SC_FUNCTION: u32 = 7;
const SC_IMAGE: u32 = 11;

const DEC_BLOCK: u32 = 2;
const DEC_BUFFER_BLOCK: u32 = 3;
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
    /// Quad shuffles that derivatives can stand for.
    differences: BTreeSet<usize>,
    /// Reads of a double that was a 64-bit integer: zero, or from 1 to 2^64.
    whole: BTreeSet<usize>,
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
    bound: bool,
    vertex_outputs: BTreeMap<u16, u32>,
    vertex_ids: BTreeMap<u16, u32>,
    generics: BTreeMap<u16, (u32, bool, bool)>,
    /// The input that tells the sides of a triangle apart.
    front: Option<u32>,
    /// Flat integer-valued inputs when bound without Geometry capability.
    primitive: Option<u32>,
    layer: Option<u32>,
    fragment_indices: BTreeMap<u16, u32>,
    frag_coord: Option<u32>,
    ptr_input_v4f: Option<u32>,
    /// Variables of the condition codes: zero, sign, carry and overflow.
    flags: Option<[u32; 4]>,
    /// Descriptor variable for each `(handle, ImageKind)` pair.
    textures: BTreeMap<(u16, ImageKind), u32>,
    /// Bitmask of RGBA channels read per `(handle, ImageKind)` pair.
    texture_masks: BTreeMap<(u16, ImageKind), u8>,
    texture_reads: BTreeMap<(u16, ImageKind), BTreeSet<usize>>,
    variation: Variation,
    /// Pointer to the word that reads of a marked texture set.
    mark: Option<u32>,
    mark_code: Vec<u32>,
    /// One of them is also read by an instruction that does not fetch.
    integer_sample: bool,
    /// Unique `ImageKind` sampled for each handle, when unambiguous.
    texture_hints: BTreeMap<u16, ImageKind>,
    /// Image and sampled-image types of plain, arrayed, volume and cube views.
    sampled_images: [Option<(u32, u32)>; 4],
    dynamic_banks: BTreeSet<u8>,
    loads: Vec<usize>,
    windows: bool,
    constants: BTreeSet<(u8, u32)>,
    v3f: Option<u32>,
    v3i: Option<u32>,
    v4u: Option<u32>,
}

impl Module {
    fn new(vertex: bool, bound: bool) -> Module {
        let mut m = Module {
            vertex,
            bound,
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
            differences: BTreeSet::new(),
            whole: BTreeSet::new(),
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
            front: None,
            primitive: None,
            layer: None,
            fragment_indices: BTreeMap::new(),
            frag_coord: None,
            flags: None,
            ptr_input_v4f: None,
            textures: BTreeMap::new(),
            texture_masks: BTreeMap::new(),
            texture_reads: BTreeMap::new(),
            variation: Variation::default(),
            mark: None,
            mark_code: vec![],
            integer_sample: false,
            texture_hints: BTreeMap::new(),
            sampled_images: [None; 4],
            dynamic_banks: BTreeSet::new(),
            constants: BTreeSet::new(),
            loads: vec![],
            windows: false,
            v3f: None,
            v3i: None,
            v4u: None,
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
        let head = if matches!(
            op,
            OP_CONSTANT_TRUE | OP_CONSTANT_FALSE | OP_CONSTANT | OP_CONSTANT_COMPOSITE
        ) {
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
        // The guest's compiler has fused what it wanted fused. A sum that the
        // host fuses as well has other last bits, which hashes are made of.
        if matches!(op, OP_F_ADD | OP_F_SUB | OP_F_MUL) {
            self.decorate(id, &[42]); // NoContraction
        }
        id
    }
    /// Sine of `x` plus `quarters` right angles. The host's own may be off by
    /// 2^-11, and by any amount beyond half a turn, which shows wherever a
    /// program makes noise from the last digits.
    fn sine(&mut self, x: u32, quarters: u32) -> u32 {
        let [float, uint, bool_] = [self.t.float, self.t.uint, self.t.bool_];
        let int = self.t.int;
        // The nearest multiple of a right angle, taken off in three parts of
        // which the first ones are short enough for exact products.
        let per_turn = self.fconst(std::f32::consts::FRAC_2_PI);
        let k = self.op(OP_F_MUL, float, &[x, per_turn]);
        let k = self.ext(float, GLSL_ROUND_EVEN, &[k]);
        let mut r = x;
        for part in [1.570_312_5, 4.837_513e-4, 7.549_79e-8] {
            let part = self.fconst(part);
            let part = self.op(OP_F_MUL, float, &[k, part]);
            r = self.op(OP_F_SUB, float, &[r, part]);
        }
        let z = self.op(OP_F_MUL, float, &[r, r]);
        let mut series = |terms: [f32; 3]| {
            let mut sum = self.fconst(terms[0]);
            for term in &terms[1..] {
                let term = self.fconst(*term);
                sum = self.op(OP_F_MUL, float, &[sum, z]);
                sum = self.op(OP_F_ADD, float, &[sum, term]);
            }
            sum
        };
        let odd = series([-1.951_529_6e-4, 8.332_161e-3, -1.666_665_5e-1]);
        let even = series([2.443_315_7e-5, -1.388_731_6e-3, 4.166_664_6e-2]);
        let odd = self.op(OP_F_MUL, float, &[odd, z]);
        let odd = self.op(OP_F_MUL, float, &[odd, r]);
        let odd = self.op(OP_F_ADD, float, &[odd, r]);
        let even = self.op(OP_F_MUL, float, &[even, z]);
        let even = self.op(OP_F_MUL, float, &[even, z]);
        let [half, one] = [0.5, 1.].map(|c| self.fconst(c));
        let half = self.op(OP_F_MUL, float, &[z, half]);
        let even = self.op(OP_F_SUB, float, &[even, half]);
        let even = self.op(OP_F_ADD, float, &[even, one]);
        let q = self.op(OP_CONVERT_F_TO_S, int, &[k]);
        let q = self.op(OP_BITCAST, uint, &[q]);
        let quarters = self.uconst(quarters);
        let q = self.op(OP_I_ADD, uint, &[q, quarters]);
        let zero = self.uconst(0);
        let [other, below] = [1, 2].map(|bit| {
            let bit = self.uconst(bit);
            let set = self.op(OP_BITWISE_AND, uint, &[q, bit]);
            self.op(OP_I_NOT_EQUAL, bool_, &[set, zero])
        });
        let v = self.op(OP_SELECT, float, &[other, even, odd]);
        let negative = self.op(OP_F_NEGATE, float, &[v]);
        self.op(OP_SELECT, float, &[below, negative, v])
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
        self.constants.insert((bank, offset));
        let vec = self.uconst(offset / 16);
        let comp = self.uconst((offset / 4) % 4);
        Ok(self.constant_word(bank, vec, comp))
    }
    fn vertex_special(&mut self, word: VertexSpecial) -> u32 {
        let (vec, comp) = (word as u32 / 4, word as u32 % 4);
        let (vec, comp) = (self.uconst(vec), self.uconst(comp));
        self.constant_word(VERTEX_SPECIALS_BANK, vec, comp)
    }
    /// What the guest wrote to the four words at `base`, which start as
    /// (0, 0, 0, 1). They stay in the function until the program ends.
    fn vertex_local(&mut self, base: u16) -> u32 {
        if let Some(&v) = self.vertex_outputs.get(&base) {
            return v;
        }
        let ptr = self.global(OP_TYPE_POINTER, &[SC_FUNCTION, self.t.v4f]);
        let (zero, one) = (self.fconst(0.), self.fconst(1.));
        let start = self.global(OP_CONSTANT_COMPOSITE, &[self.t.v4f, zero, zero, zero, one]);
        let v = self.id();
        push(&mut self.locals, OP_VARIABLE, &[ptr, v, SC_FUNCTION, start]);
        self.vertex_outputs.insert(base, v);
        v
    }
    /// The end of a vertex program with an interface.
    fn write_vertex(
        &mut self,
        varyings: &[(u16, u32)],
        flats: &[(u32, VertexSpecial)],
        position: u32,
    ) {
        let (float, v4f) = (self.t.float, self.t.v4f);
        for &(location, output) in varyings {
            let local = self.vertex_local(0x80 + 16 * location);
            let v = self.op(OP_LOAD, v4f, &[local]);
            self.stmt(OP_STORE, &[output, v]);
        }
        for &(output, special) in flats {
            let bits = self.vertex_special(special);
            let x = self.as_float(bits);
            let zero = self.fconst(0.);
            let v = self.op(OP_COMPOSITE_CONSTRUCT, v4f, &[x, zero, zero, zero]);
            self.stmt(OP_STORE, &[output, v]);
        }
        let local = self.vertex_local(0x70);
        let guest = self.op(OP_LOAD, v4f, &[local]);
        let w = self.op(OP_COMPOSITE_EXTRACT, float, &[guest, 3]);
        let axes = [
            (VertexSpecial::ScaleX, VertexSpecial::OffsetX),
            (VertexSpecial::ScaleY, VertexSpecial::OffsetY),
            (VertexSpecial::ScaleZ, VertexSpecial::OffsetZ),
        ];
        let mut host = [w; 4];
        for (axis, (scale, offset)) in axes.into_iter().enumerate() {
            let value = self.op(OP_COMPOSITE_EXTRACT, float, &[guest, axis as u32]);
            let [scale, offset] = [scale, offset].map(|s| {
                let bits = self.vertex_special(s);
                self.as_float(bits)
            });
            let scaled = self.op(OP_F_MUL, float, &[value, scale]);
            let moved = self.op(OP_F_MUL, float, &[w, offset]);
            host[axis] = self.op(OP_F_ADD, float, &[scaled, moved]);
        }
        let v = self.op(OP_COMPOSITE_CONSTRUCT, v4f, &host);
        self.stmt(OP_STORE, &[position, v]);
    }
    /// Input of four raw words of a vertex program with an interface.
    fn raw_input(&mut self) -> u32 {
        let v4u = self.v4u();
        let ptr = self.global(OP_TYPE_POINTER, &[SC_INPUT, v4u]);
        let v = self.global_var(ptr, SC_INPUT);
        // The caller gives it its number.
        self.decorate(v, &[DEC_LOCATION, 0]);
        self.interface.push(v);
        v
    }
    fn raw_lane(&mut self, var: u32, lane: u32) -> u32 {
        let v4u = self.v4u();
        let v = self.op(OP_LOAD, v4u, &[var]);
        self.op(OP_COMPOSITE_EXTRACT, self.t.uint, &[v, lane])
    }
    fn v4u(&mut self) -> u32 {
        let known = self.v4u;
        let v = known.unwrap_or_else(|| self.global(OP_TYPE_VECTOR, &[self.t.uint, 4]));
        self.v4u = Some(v);
        v
    }
    /// Word at a computed byte offset. As on the hardware, a read past the
    /// 64 KiB bank gives zero.
    fn dynamic_constant(&mut self, bank: u8, offset: u32) -> u32 {
        self.dynamic_banks.insert(bank);
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let limit = self.uconst(CBUF_VEC4S * 16);
        let zero = self.uconst(0);
        let outside = self.op(OP_U_GREATER_THAN_EQUAL, bool_, &[offset, limit]);
        let safe = self.op(OP_SELECT, uint, &[outside, zero, offset]);
        let (two, three, four) = (self.uconst(2), self.uconst(3), self.uconst(4));
        let vec = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[safe, four]);
        let word = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[safe, two]);
        let comp = self.op(OP_BITWISE_AND, uint, &[word, three]);
        let value = self.constant_word(bank, vec, comp);
        self.op(OP_SELECT, uint, &[outside, zero, value])
    }
    /// The byte or half at this address of its word: from 0 on unsigned and
    /// signed bytes, then such halves.
    fn part_of_word(&mut self, word: u32, address: u32, kind: u8) -> u32 {
        let uint = self.t.uint;
        let width = self.uconst(if kind < 2 { 8 } else { 16 });
        let lanes = self.uconst(if kind < 2 { 3 } else { 2 });
        let three = self.uconst(3);
        let lane = self.op(OP_BITWISE_AND, uint, &[address, lanes]);
        let shift = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[lane, three]);
        let op = if kind % 2 == 1 {
            OP_BIT_FIELD_S_EXTRACT
        } else {
            OP_BIT_FIELD_U_EXTRACT
        };
        self.op(op, uint, &[word, shift, width])
    }
    fn constant_word(&mut self, bank: u8, vec: u32, comp: u32) -> u32 {
        let var = match self.banks.get(&bank) {
            Some(&v) => v,
            None => {
                let ptr = match self.ptr_uniform_block {
                    Some(p) => p,
                    None => {
                        let v4u = self.v4u();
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
        let chain = self.op(OP_ACCESS_CHAIN, ptr, &[var, zero, vec, comp]);
        let ty = self.t.uint;
        self.op(OP_LOAD, ty, &[chain])
    }
    /// The two lanes of a packed binary16 operand.
    fn half_lanes(&mut self, bits: u32, mode: u8) -> [u32; 2] {
        if mode == 1 {
            return [self.as_float(bits); 2];
        }
        let (float, v2f) = (self.t.float, self.t.v2f);
        let pair = self.ext(v2f, GLSL_UNPACK_HALF, &[bits]);
        let mut lane = |i| self.op(OP_COMPOSITE_EXTRACT, float, &[pair, i]);
        match mode {
            0 => [lane(0), lane(1)],
            2 => [lane(0); 2],
            _ => [lane(1); 2],
        }
    }
    /// Store binary32 lanes the way the packed operations select them:
    /// 0 both halves, 1 low lane whole, 2 and 3 replace one half of `d`.
    fn set_half(&mut self, d: u8, out: u8, mut lane: impl FnMut(&mut Self, usize) -> u32) {
        if out == 1 {
            let v = lane(self, 0);
            return self.fset(d, v);
        }
        let zero = self.fconst(0.0);
        let lo = if out == 3 { zero } else { lane(self, 0) };
        let hi = if out == 2 { zero } else { lane(self, 1) };
        let (uint, v2f) = (self.t.uint, self.t.v2f);
        let pair = self.op(OP_COMPOSITE_CONSTRUCT, v2f, &[lo, hi]);
        let mut v = self.ext(uint, GLSL_PACK_HALF, &[pair]);
        if out != 0 {
            let keep = self.uconst(if out == 2 { 0xffff_0000 } else { 0xffff });
            let old = self.reg(d);
            let old = self.op(OP_BITWISE_AND, uint, &[old, keep]);
            v = self.op(OP_BITWISE_OR, uint, &[old, v]);
        }
        self.set(d, v)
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

    /// Whether this pixel is the second one of its quad along an axis.
    fn second_of_quad(&mut self, axis: u32) -> u32 {
        let pointer = self.input_pointer();
        self.frag_coord_w(pointer);
        let var = self.frag_coord.expect("created");
        let position = self.op(OP_LOAD, self.t.v4f, &[var]);
        let place = self.op(OP_COMPOSITE_EXTRACT, self.t.float, &[position, axis]);
        let place = self.op(OP_CONVERT_F_TO_U, self.t.uint, &[place]);
        let one = self.uconst(1);
        let place = self.op(OP_BITWISE_AND, self.t.uint, &[place, one]);
        self.op(OP_I_EQUAL, self.t.bool_, &[place, one])
    }
    /// Quantize binary32 `bits` into unsigned float (exponent 5, `precision`
    /// mantissa bits) identically to `surface::Target::encode` / `clear::ufloat`.
    fn emit_ufloat(&mut self, bits: u32, precision: u32) -> u32 {
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let (zero, u1, prec) = (self.uconst(0), self.uconst(1), self.uconst(precision));
        let (c31, c23, c255) = (self.uconst(31), self.uconst(23), self.uconst(255));
        let (min_b, max_b, c113) = (
            self.uconst(112 - precision),
            self.uconst(142),
            self.uconst(113),
        );
        let base_shift = self.uconst(23 - precision);
        let (frac_mask, hidden) = (self.uconst(0x7f_ffff), self.uconst(0x80_0000));
        let sat = self.uconst(31 << precision);

        let sign = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[bits, c31]);
        let neg = self.op(OP_I_NOT_EQUAL, bool_, &[sign, zero]);
        let shifted_exp = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[bits, c23]);
        let biased = self.op(OP_BITWISE_AND, uint, &[shifted_exp, c255]);
        let under = self.op(OP_U_LESS_THAN, bool_, &[biased, min_b]);
        let over = self.op(OP_U_LESS_THAN, bool_, &[max_b, biased]);
        let underflow = self.op(OP_LOGICAL_OR, bool_, &[neg, under]);
        let clamped_lo = self.op(OP_SELECT, uint, &[under, min_b, biased]);
        let clamped = self.op(OP_SELECT, uint, &[over, max_b, clamped_lo]);
        let is_sub = self.op(OP_U_LESS_THAN, bool_, &[clamped, c113]);
        let sub_diff = self.op(OP_I_SUB, uint, &[c113, clamped]);
        let sub = self.op(OP_SELECT, uint, &[is_sub, sub_diff, zero]);
        let shift = self.op(OP_I_ADD, uint, &[base_shift, sub]);
        let frac = self.op(OP_BITWISE_AND, uint, &[bits, frac_mask]);
        let mantissa = self.op(OP_BITWISE_OR, uint, &[frac, hidden]);
        let shift_m1 = self.op(OP_I_SUB, uint, &[shift, u1]);
        let pow2 = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[u1, shift_m1]);
        let half_lsb = self.op(OP_I_SUB, uint, &[pow2, u1]);
        let shifted_m = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[mantissa, shift]);
        let tie = self.op(OP_BITWISE_AND, uint, &[shifted_m, u1]);
        let sum = self.op(OP_I_ADD, uint, &[mantissa, half_lsb]);
        let sum = self.op(OP_I_ADD, uint, &[sum, tie]);
        let rounded = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[sum, shift]);
        let exp_diff = self.op(OP_I_SUB, uint, &[clamped, c113]);
        let e_out = self.op(OP_SELECT, uint, &[is_sub, zero, exp_diff]);
        let e_shifted = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[e_out, prec]);
        let normal = self.op(OP_I_ADD, uint, &[e_shifted, rounded]);
        // Finite numbers stay finite.
        let largest = self.uconst((31 << precision) - 1);
        let infinite = self.op(OP_I_EQUAL, bool_, &[biased, c255]);
        let past = self.op(OP_U_LESS_THAN, bool_, &[largest, normal]);
        let past = self.op(OP_LOGICAL_OR, bool_, &[over, past]);
        let normal = self.op(OP_SELECT, uint, &[past, largest, normal]);
        let non_under = self.op(OP_SELECT, uint, &[infinite, sat, normal]);
        self.op(OP_SELECT, uint, &[underflow, zero, non_under])
    }

    /// Low and high word of the double nearest to a 64-bit integer. Devices
    /// seldom have doubles, so this takes integers only.
    fn double_from_integer(&mut self, [low, high]: [u32; 2], signed: bool) -> [u32; 2] {
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let [zero, one, top] = [0, 1, 1 << 31].map(|v| self.uconst(v));
        let (mut low, mut high, mut sign) = (low, high, zero);
        if signed {
            sign = self.op(OP_BITWISE_AND, uint, &[high, top]);
            let negative = self.op(OP_I_NOT_EQUAL, bool_, &[sign, zero]);
            let least = self.op(OP_S_NEGATE, uint, &[low]);
            let carry = self.op(OP_I_EQUAL, bool_, &[low, zero]);
            let carry = self.op(OP_SELECT, uint, &[carry, one, zero]);
            let ones = self.uconst(u32::MAX);
            let most = self.op(OP_BITWISE_XOR, uint, &[high, ones]);
            let most = self.op(OP_I_ADD, uint, &[most, carry]);
            low = self.op(OP_SELECT, uint, &[negative, least, low]);
            high = self.op(OP_SELECT, uint, &[negative, most, high]);
        }
        let any = self.op(OP_BITWISE_OR, uint, &[low, high]);
        let none = self.op(OP_I_EQUAL, bool_, &[any, zero]);
        // Move the first set bit to the top. `power` is its exponent less one.
        let short = self.op(OP_I_EQUAL, bool_, &[high, zero]);
        let [far, near] = [1022 + 32, 1022].map(|v| self.uconst(v));
        let power = self.op(OP_SELECT, uint, &[short, near, far]);
        high = self.op(OP_SELECT, uint, &[short, low, high]);
        low = self.op(OP_SELECT, uint, &[short, zero, low]);
        let found = self.op(OP_BITWISE_OR, uint, &[high, one]);
        let bit = self.ext(uint, GLSL_FIND_UMSB, &[found]);
        let power = self.op(OP_I_ADD, uint, &[power, bit]);
        let last = self.uconst(31);
        let left = self.op(OP_I_SUB, uint, &[last, bit]);
        high = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[high, left]);
        // In two steps, as no step may be 32.
        let over = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[low, one]);
        let over = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[over, bit]);
        high = self.op(OP_BITWISE_OR, uint, &[high, over]);
        low = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[low, left]);
        // 53 bits stay, to the nearest and then to the even one. The first of
        // them adds one to the exponent.
        let [out, keep, place] = [11, 21, 20].map(|v| self.uconst(v));
        let rest = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[low, keep]);
        let upper = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[high, keep]);
        let lower = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[low, out]);
        let low = self.op(OP_BITWISE_OR, uint, &[upper, lower]);
        let up = self.rounds_up(low, rest);
        let rounded = self.op(OP_I_ADD, uint, &[low, up]);
        let carry = self.op(OP_U_LESS_THAN, bool_, &[rounded, low]);
        let carry = self.op(OP_SELECT, uint, &[carry, one, zero]);
        let high = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[high, out]);
        let power = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[power, place]);
        let high = self.op(OP_I_ADD, uint, &[high, power]);
        let high = self.op(OP_I_ADD, uint, &[high, carry]);
        let high = self.op(OP_BITWISE_OR, uint, &[high, sign]);
        // Zero has no sign here and no set bit.
        [rounded, high].map(|v| self.op(OP_SELECT, uint, &[none, zero, v]))
    }
    /// One if the bits cut off below `kept` are more than half of its last
    /// place, or half and it is odd. They are at the top of `rest`, whose
    /// last bit is free.
    fn rounds_up(&mut self, kept: u32, rest: u32) -> u32 {
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let [zero, one, half] = [0, 1, 1 << 31].map(|v| self.uconst(v));
        let odd = self.op(OP_BITWISE_AND, uint, &[kept, one]);
        let rest = self.op(OP_BITWISE_OR, uint, &[rest, odd]);
        let up = self.op(OP_U_LESS_THAN, bool_, &[half, rest]);
        self.op(OP_SELECT, uint, &[up, one, zero])
    }
    /// Bits of the float nearest to a double that is zero or from 1 to 2^64.
    fn float_from_whole_double(&mut self, [low, high]: [u32; 2]) -> u32 {
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let [zero, three, most, top, bias, apart] =
            [0, 3, 29, 1 << 31, (1023 - 127) << 20, !(1 << 31)].map(|v| self.uconst(v));
        let sign = self.op(OP_BITWISE_AND, uint, &[high, top]);
        let size = self.op(OP_BITWISE_AND, uint, &[high, apart]);
        let none = self.op(OP_I_EQUAL, bool_, &[size, zero]);
        let upper = self.op(OP_I_SUB, uint, &[size, bias]);
        let upper = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[upper, three]);
        let lower = self.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[low, most]);
        let kept = self.op(OP_BITWISE_OR, uint, &[upper, lower]);
        let rest = self.op(OP_SHIFT_LEFT_LOGICAL, uint, &[low, three]);
        let up = self.rounds_up(kept, rest);
        let value = self.op(OP_I_ADD, uint, &[kept, up]);
        let value = self.op(OP_SELECT, uint, &[none, zero, value]);
        self.op(OP_BITWISE_OR, uint, &[value, sign])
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
    /// FMZ: replace a product by zero when either factor is zero/subnormal.
    fn zero_product(&mut self, fmz: bool, x: u32, y: u32, product: u32) -> u32 {
        if !fmz {
            return product;
        }
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        let magnitude = self.uconst(0x7fff_ffff);
        let min_normal = self.uconst(0x0080_0000);
        let mut normal = |v| {
            let raw = self.as_bits(v);
            let abs = self.op(OP_BITWISE_AND, uint, &[raw, magnitude]);
            self.op(OP_U_GREATER_THAN_EQUAL, bool_, &[abs, min_normal])
        };
        let (nx, ny) = (normal(x), normal(y));
        let both = self.op(OP_LOGICAL_AND, bool_, &[nx, ny]);
        let zero = self.fconst(0.0);
        self.op(OP_SELECT, self.t.float, &[both, product, zero])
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
    /// Comparison of two words, as ISET, ISETP and ICMP make it.
    fn compare_integers(
        &mut self,
        at: usize,
        cmp: u8,
        signed: bool,
        mut x: u32,
        mut y: u32,
    ) -> Result<u32, TranslateError> {
        let (uint, bool_) = (self.t.uint, self.t.bool_);
        if signed {
            let sign = self.uconst(1 << 31);
            x = self.op(OP_BITWISE_XOR, uint, &[x, sign]);
            y = self.op(OP_BITWISE_XOR, uint, &[y, sign]);
        }
        Ok(match cmp {
            0 => self.false_,
            7 => self.true_,
            2 => self.op(OP_I_EQUAL, bool_, &[x, y]),
            5 => self.op(OP_I_NOT_EQUAL, bool_, &[x, y]),
            1 | 3 | 4 | 6 => {
                let pair = if matches!(cmp, 1 | 6) { [x, y] } else { [y, x] };
                let ge = self.op(OP_U_GREATER_THAN_EQUAL, bool_, &pair);
                if matches!(cmp, 1 | 4) {
                    self.op(OP_LOGICAL_NOT, bool_, &[ge])
                } else {
                    ge
                }
            }
            _ => return Err(TranslateError::BadCompare { at, cmp }),
        })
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
        let ptr_in = self.input_pointer();
        let ty = self.t.float;
        match attr {
            // Direct flat IPA of integer system attributes preserves their
            // raw bits. Bound draws supply them as integer-valued floats.
            0x60 | 0x64 if !self.vertex && flat && !centroid && self.bound => {
                let existing = if attr == 0x60 {
                    self.primitive
                } else {
                    self.layer
                };
                let var = match existing {
                    Some(v) => v,
                    None => {
                        let v = self.global_var(ptr_in, SC_INPUT);
                        self.interface.push(v);
                        self.decorate(v, &[14]); // Flat
                        if attr == 0x60 {
                            self.primitive = Some(v);
                        } else {
                            self.layer = Some(v);
                        }
                        v
                    }
                };
                let v = self.op(OP_LOAD, self.t.v4f, &[var]);
                let scalar = self.op(OP_COMPOSITE_EXTRACT, ty, &[v, 0]);
                let bits = self.op(OP_CONVERT_F_TO_U, self.t.uint, &[scalar]);
                Ok(self.as_float(bits))
            }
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
            // All bits are set on the front. The renderer knows the side.
            0x3fc if !self.vertex && flat && !centroid => {
                let var = match self.front {
                    Some(v) => v,
                    None => {
                        let v = self.global_var(ptr_in, SC_INPUT);
                        self.interface.push(v);
                        self.decorate(v, &[14]); // Flat
                        self.front = Some(v);
                        v
                    }
                };
                let v = self.op(OP_LOAD, self.t.v4f, &[var]);
                let side = self.op(OP_COMPOSITE_EXTRACT, ty, &[v, 0]);
                let middle = self.fconst(0.5);
                let front = self.op(OP_F_ORD_GREATER_THAN, self.t.bool_, &[side, middle]);
                let (all, none) = (self.uconst(u32::MAX), self.uconst(0));
                let bits = self.op(OP_SELECT, self.t.uint, &[front, all, none]);
                Ok(self.as_float(bits))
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
    fn set_flags(&mut self, values: [u32; 4]) {
        let variables = self.flag_variables();
        for (variable, v) in variables.into_iter().zip(values) {
            self.stmt(OP_STORE, &[variable, v]);
        }
    }
    /// d = x + y + more, where `more` is at most one, with the condition codes
    /// of that sum if `cc`.
    fn add(&mut self, d: u8, [x, y]: [u32; 2], more: Option<u32>, cc: bool) {
        let [uint, bool_] = [self.t.uint, self.t.bool_];
        let mut v = self.op(OP_I_ADD, uint, &[x, y]);
        let mut carry = self.op(OP_U_LESS_THAN, bool_, &[v, x]);
        if let Some(more) = more {
            v = self.op(OP_I_ADD, uint, &[v, more]);
            let wrapped = self.op(OP_U_LESS_THAN, bool_, &[v, more]);
            carry = self.op(OP_LOGICAL_OR, bool_, &[carry, wrapped]);
        }
        if cc {
            let zero = self.uconst(0);
            let sign = self.uconst(1 << 31);
            let zf = self.op(OP_I_EQUAL, bool_, &[v, zero]);
            let sf = self.op(OP_U_LESS_THAN, bool_, &[v, sign]);
            let sf = self.op(OP_LOGICAL_NOT, bool_, &[sf]);
            // Both have the sign that the result does not have.
            let [p, q] = [x, y].map(|n| self.op(OP_BITWISE_XOR, uint, &[n, v]));
            let both = self.op(OP_BITWISE_AND, uint, &[p, q]);
            let same = self.op(OP_U_LESS_THAN, bool_, &[both, sign]);
            let of = self.op(OP_LOGICAL_NOT, bool_, &[same]);
            self.set_flags([zf, sf, carry, of]);
        }
        self.set(d, v);
    }
    /// As [`crate::exec::CcFlags::of_float`].
    fn float_flags(&mut self, v: u32) {
        let ty = self.t.bool_;
        let zero = self.fconst(0.);
        let zf = self.op(OP_F_UNORD_EQUAL, ty, &[v, zero]);
        let sf = self.op(OP_F_UNORD_LESS_THAN, ty, &[v, zero]);
        self.set_flags([zf, sf, self.false_, self.false_]);
    }
    fn input_pointer(&mut self) -> u32 {
        let v4f = self.t.v4f;
        let known = self.ptr_input_v4f;
        let p = known.unwrap_or_else(|| self.global(OP_TYPE_POINTER, &[SC_INPUT, v4f]));
        self.ptr_input_v4f = Some(p);
        p
    }
    fn flag_variables(&mut self) -> [u32; 4] {
        if let Some(variables) = self.flags {
            return variables;
        }
        let ptr = self.t.ptr_fn_bool;
        let variables = std::array::from_fn(|_| {
            let v = self.id();
            push(&mut self.locals, OP_VARIABLE, &[ptr, v, SC_FUNCTION]);
            v
        });
        self.flags = Some(variables);
        variables
    }
    /// As [`crate::exec::condition`], where something has set the flags.
    fn condition(&mut self, test: u8) -> Option<u32> {
        let ty = self.t.bool_;
        let variables = self.flag_variables();
        let [zf, sf, cf, of] = variables.map(|v| self.op(OP_LOAD, ty, &[v]));
        // Less, as signed numbers. What is no number counts as less and as zero.
        let less = self.op(OP_LOGICAL_NOT_EQUAL, ty, &[sf, of]);
        let below = self.op(OP_LOGICAL_OR, ty, &[zf, less]);
        let both = self.op(OP_LOGICAL_AND, ty, &[zf, sf]);
        let number = self.op(OP_LOGICAL_NOT, ty, &[both]);
        let mut and_number = |v| self.op(OP_LOGICAL_AND, ty, &[v, number]);
        let (v, inverted) = match test {
            0 => (self.true_, true),
            1 => (and_number(less), false),
            2 => (and_number(zf), false),
            3 => (and_number(below), false),
            4 => (below, true),
            5 => (zf, true),
            6 => (less, true),
            7 => (number, false),
            8 => (number, true),
            9 => (less, false),
            10 => (zf, false),
            11 => (below, false),
            12 => (and_number(below), true),
            13 => (and_number(zf), true),
            14 => (and_number(less), true),
            15 => (self.true_, false),
            17 => (cf, false),
            22 => (cf, true),
            _ => return None,
        };
        Some(match inverted {
            true => self.op(OP_LOGICAL_NOT, ty, &[v]),
            false => v,
        })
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

    fn v3f(&mut self) -> u32 {
        match self.v3f {
            Some(t) => t,
            None => {
                let float = self.t.float;
                let id = self.next;
                self.next += 1;
                push(&mut self.globals, OP_TYPE_VECTOR, &[id, float, 3]);
                self.v3f = Some(id);
                id
            }
        }
    }
    fn v3i(&mut self) -> u32 {
        match self.v3i {
            Some(t) => t,
            None => {
                let int = self.t.int;
                let id = self.next;
                self.next += 1;
                push(&mut self.globals, OP_TYPE_VECTOR, &[id, int, 3]);
                self.v3i = Some(id);
                id
            }
        }
    }
    fn texture(&mut self, at: usize, handle: u16) -> Result<u32, TranslateError> {
        self.texture_view(at, handle, ImageKind::Plain)
    }
    /// Record which RGBA channels a shader reads from `(handle, kind)`.
    fn note_texture_mask(&mut self, handle: u16, kind: ImageKind, mask: u8) {
        // Parts of a depth are mixed as fractions, which no program does.
        let parts = self.integer_lanes(handle, kind) & u16::from(mask) * 0x110;
        self.integer_sample |= parts != 0;
        self.note_fetch_mask(handle, kind, mask);
    }
    /// Set a register to one channel of a texel, whose bits above say how an
    /// image holds integers, see [`Variation::integers`].
    fn set_channel(&mut self, target: u8, texel: u32, channel: u32, integers: u16) {
        let (float, uint) = (self.t.float, self.t.uint);
        let v = self.op(OP_COMPOSITE_EXTRACT, float, &[texel, channel]);
        if integers >> channel & 1 == 0 {
            self.fset(target, v);
            return;
        }
        let whole = match integers >> channel & 0x1110 {
            0 => None,
            0x10 => Some(16777215.),
            _ => Some(255.),
        };
        let v = if let Some(whole) = whole {
            // Exact for stencils. A depth of 24 bits can be one unit off, if
            // the device rounds more than once.
            let all = self.fconst(whole);
            let v = self.op(OP_F_MUL, float, &[v, all]);
            self.ext(float, GLSL_ROUND_EVEN, &[v])
        } else {
            v
        };
        let v = self.op(OP_CONVERT_F_TO_U, uint, &[v]);
        self.set(target, v);
    }
    fn integer_lanes(&self, handle: u16, kind: ImageKind) -> u16 {
        (self.variation.integers.get(&(handle, kind)))
            .copied()
            .unwrap_or(0)
    }
    /// The same for an instruction that reads single texels.
    fn note_fetch_mask(&mut self, handle: u16, kind: ImageKind, mask: u8) {
        *self.texture_masks.entry((handle, kind)).or_default() |= mask & 0xf;
    }
    /// Descriptor variable for `(handle, kind)`. Unbound callers reject mixed kinds
    /// after translation; bound callers assign separate bindings per kind.
    fn texture_view(
        &mut self,
        at: usize,
        handle: u16,
        kind: ImageKind,
    ) -> Result<u32, TranslateError> {
        let sampled = match self.sampled_images[kind as usize] {
            Some((_, s)) => s,
            None => {
                let float = self.t.float;
                // Not depth, single-sampled, sampled, Unknown format.
                let dimensions = match kind {
                    ImageKind::Plain | ImageKind::Array => 1,
                    ImageKind::Volume => 2,
                    ImageKind::Cube => 3,
                };
                let array = (kind == ImageKind::Array).into();
                let image = self.global(OP_TYPE_IMAGE, &[float, dimensions, 0, array, 0, 1, 0]);
                let s = self.global(OP_TYPE_SAMPLED_IMAGE, &[image]);
                self.sampled_images[kind as usize] = Some((image, s));
                s
            }
        };
        let var = match self.textures.get(&(handle, kind)) {
            Some(&v) => v,
            None => {
                let ptr = self.global(OP_TYPE_POINTER, &[SC_UNIFORM_CONSTANT, sampled]);
                let v = self.global_var(ptr, SC_UNIFORM_CONSTANT);
                self.decorate(v, &[DEC_DESCRIPTOR_SET, 1]);
                self.decorate(v, &[DEC_BINDING, u32::from(handle)]);
                self.textures.insert((handle, kind), v);
                v
            }
        };
        self.texture_masks.entry((handle, kind)).or_default();
        self.texture_reads
            .entry((handle, kind))
            .or_default()
            .insert(at);
        if self.variation.marked.contains(&(handle, kind)) {
            self.set_mark();
        }
        Ok(self.op(OP_LOAD, sampled, &[var]))
    }
    fn set_mark(&mut self) {
        let mark = self.mark_word();
        let one = self.uconst(1);
        self.stmt(OP_STORE, &[mark, one]);
    }
    /// The index of the word in a storage buffer of [`MARK_WORDS`] words.
    fn mark_word(&mut self) -> u32 {
        if let Some(word) = self.mark {
            return word;
        }
        let uint = self.t.uint;
        let len = self.uconst(MARK_WORDS);
        let array = self.global(OP_TYPE_ARRAY, &[uint, len]);
        self.decorate(array, &[DEC_ARRAY_STRIDE, 4]);
        let block = self.global(OP_TYPE_STRUCT, &[array]);
        self.decorate(block, &[DEC_BUFFER_BLOCK]);
        push(
            &mut self.decorations,
            OP_MEMBER_DECORATE,
            &[block, 0, DEC_OFFSET, 0],
        );
        let ptr = self.global(OP_TYPE_POINTER, &[SC_UNIFORM, block]);
        let var = self.global_var(ptr, SC_UNIFORM);
        self.decorate(var, &[DEC_DESCRIPTOR_SET, 2]);
        self.decorate(var, &[DEC_BINDING, MARK_BINDING]);
        // At the start of the function, so that every block can use it.
        let zero = self.uconst(0);
        let at = self.uconst(self.variation.word % MARK_WORDS);
        let ptr = self.global(OP_TYPE_POINTER, &[SC_UNIFORM, uint]);
        let word = self.id();
        push(
            &mut self.mark_code,
            OP_ACCESS_CHAIN,
            &[ptr, word, var, zero, at],
        );
        self.mark = Some(word);
        word
    }
    fn gather(
        &mut self,
        at: usize,
        handle: u16,
        coordinates: [u8; 2],
        component: u8,
    ) -> Result<u32, TranslateError> {
        let image = self.texture(at, handle)?;
        let read = 1 << (component & 3);
        self.note_texture_mask(handle, ImageKind::Plain, read);
        // Gathered integers have no use yet.
        self.integer_sample |= self.integer_lanes(handle, ImageKind::Plain) & u16::from(read) != 0;
        let xy = coordinates.map(|r| self.freg(r));
        let coord = self.op(OP_COMPOSITE_CONSTRUCT, self.t.v2f, &xy);
        let component = self.uconst(u32::from(component));
        let v4f = self.t.v4f;
        Ok(self.op(OP_IMAGE_GATHER, v4f, &[image, coord, component]))
    }
    /// RGBA sample at level 0; a dynamic texel offset is applied to the
    /// coordinates (Vulkan forbids a non-constant Offset outside gathers).
    fn sample_lz(
        &mut self,
        at: usize,
        handle: u16,
        x: u32,
        y: u32,
        offset: Option<u32>,
    ) -> Result<u32, TranslateError> {
        self.sample(at, handle, x, y, offset, None)
    }
    /// `bias` Some: implicit level of detail plus bias; None: level 0.
    fn sample(
        &mut self,
        at: usize,
        handle: u16,
        x: u32,
        y: u32,
        offset: Option<u32>,
        bias: Option<u32>,
    ) -> Result<u32, TranslateError> {
        let image = self.texture(at, handle)?;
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
        Ok(match bias {
            Some(b) => self.op(OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4f, &[image, coord, 0x1, b]),
            None => {
                let lod = self.fconst(0.0);
                self.op(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4f, &[image, coord, 0x2, lod])
            }
        })
    }
    /// Sample with the level that the neighbours of a pixel tell. A vertex has
    /// none, so it reads the first one.
    fn sample_nearby(&mut self, image: u32, coord: u32) -> u32 {
        let v4f = self.t.v4f;
        if self.vertex {
            let first = self.fconst(0.);
            return self.op(
                OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                v4f,
                &[image, coord, 0x2, first],
            );
        }
        self.op(OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4f, &[image, coord])
    }
    fn global_image_type(&mut self) -> u32 {
        self.sampled_images[0].expect("declared").0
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
    let (words, m) = translate(listing, cfg, Some(outputs), None, None, None, None)?;
    for w in m.textures.keys().collect::<Vec<_>>().windows(2) {
        if w[0].0 == w[1].0 {
            return Err(TranslateError::TextureView {
                at: 0,
                handle: w[0].0,
            });
        }
    }
    // The caller would not know that it has to supply this input.
    match m.front {
        Some(_) => Err(TranslateError::Attribute { at: 0, attr: 0x3fc }),
        None => Ok(words),
    }
}

/// Channels of textures, up to four bits each. See [`Variation::integers`].
pub type Integers = BTreeMap<(u16, ImageKind), u16>;
/// Words of the storage buffer for marks, and its binding in set 2.
pub const MARK_WORDS: u32 = 256;
pub const MARK_BINDING: u32 = 4;
/// A constant bank that no guest has, for [`Interface::loads`].
pub const GLOBAL_BANK: u8 = 255;
/// Another one with pieces of global memory, for [`VertexForm::windows`].
pub const WINDOW_BANK: u8 = 253;
/// What a program has to know about the textures of a draw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Variation {
    /// Channels of texels that hold whole numbers and become integers.
    /// With the bit four above too, the texel has the number as a fraction of
    /// 2^24 - 1, as images of depths do. With the bit eight above it is one of
    /// 255, as in images of stencils. The bit twelve above means the same for
    /// images of whole bytes, which any unfiltered read can take.
    pub integers: Integers,
    /// Colour outputs of these numbers, one bit each, are integers of eight
    /// bits. Their targets hold fractions of 255 instead.
    pub whole_outputs: u8,
    /// Textures without the right contents. A pixel that reads one of them
    /// sets the mark `word` to one.
    pub marked: BTreeSet<(u16, ImageKind)>,
    /// Interpolated attributes without a value, likewise.
    pub absent: BTreeSet<u16>,
    /// Textures with only the level that the program asks for, which is then
    /// the first one. See [`crate::reach::levels`].
    pub flat: BTreeSet<(u16, ImageKind)>,
    pub word: u32,
}
/// What a bound fragment program writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// See [`translate_fragment_bound`].
    Bound,
    /// See [`translate_fragment_outputs`].
    Outputs(u8),
    /// See [`translate_fragment_storage`].
    Storage { r32_mask: u32, clear_colors: bool },
    /// See [`translate_fragment_depth`].
    Depth,
}
/// Any form of a bound program for certain textures. For `integers` the host's
/// texel has the number, and the guest's register gets it as an integer. Fails
/// if anything other than a fetch reads such a channel.
pub fn translate_fragment_variation(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
    form: Form,
    variation: &Variation,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    let mut outputs = sph.fragment_outputs().ok_or(TranslateError::NotPixel)?;
    let mut force_storage = None;
    match form {
        Form::Bound => {}
        Form::Outputs(kept) => outputs.colors.retain(|c| kept >> c.target & 1 != 0),
        Form::Storage {
            r32_mask,
            clear_colors,
        } => {
            if clear_colors {
                outputs.colors.clear();
            }
            force_storage = Some(r32_mask);
        }
        Form::Depth => {
            if outputs.depth.is_none() {
                return Err(TranslateError::Outputs);
            }
            outputs.colors.clear();
        }
    }
    translate_bound(listing, cfg, outputs, force_storage, variation)
}

/// As [`translate_fragment`], but with consecutive bindings, and a
/// description of everything the renderer has to supply.
pub fn translate_fragment_bound(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    translate_fragment_variation(listing, cfg, sph, Form::Bound, &Variation::default())
}
/// [`translate_fragment_bound`] without the color outputs that are missing in
/// `kept`, one bit each. What it computes for them has no effect.
pub fn translate_fragment_outputs(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
    kept: u8,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    translate_fragment_variation(
        listing,
        cfg,
        sph,
        Form::Outputs(kept),
        &Variation::default(),
    )
}
/// As [`translate_fragment_bound`], forcing storage-image lowering with `r32_mask`
/// indicating which storage targets (`0..4`) hold raw 32-bit R32 values instead
/// of `RGB11_FLOAT`.
pub fn translate_fragment_storage(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
    r32_mask: u32,
    clear_colors: bool,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    let form = Form::Storage {
        r32_mask,
        clear_colors,
    };
    translate_fragment_variation(listing, cfg, sph, form, &Variation::default())
}
/// As [`translate_fragment_bound`] for a draw whose only attachment is one for
/// depths: the program's colours go nowhere. It has to export a depth.
pub fn translate_fragment_depth(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    translate_fragment_variation(listing, cfg, sph, Form::Depth, &Variation::default())
}
fn translate_bound(
    listing: &Listing,
    cfg: &Cfg,
    mut outputs: crate::sph::FragmentOutputs,
    force_storage: Option<u32>,
    variation: &Variation,
) -> Result<(Vec<u32>, Interface), TranslateError> {
    if outputs.sample_mask.is_some() {
        return Err(TranslateError::Outputs);
    }
    let (stores, storage, r32_mask) = match force_storage {
        Some(mask) => (
            None,
            storage_stores(listing, cfg).map_err(TranslateError::Stores)?,
            mask,
        ),
        None => match pixel_stores(listing, cfg) {
            Ok(ps) => {
                if !ps.targets.is_empty() {
                    // The renderer binds nothing else.
                    outputs.colors.clear();
                    if outputs.depth.is_some() {
                        return Err(TranslateError::Outputs);
                    }
                }
                (Some(ps), None, 0)
            }
            Err("store-form" | "store-coordinate" | "store-layer" | "store-discard") => (
                None,
                storage_stores(listing, cfg).map_err(TranslateError::Stores)?,
                0,
            ),
            Err(e) => return Err(TranslateError::Stores(e)),
        },
    };
    let targets: BTreeSet<u8> = outputs.colors.iter().map(|c| c.target).collect();
    let storage_handles = storage.as_ref().map_or(Vec::new(), |s| s.handles.clone());
    let storage_max_mask = storage.as_ref().map_or(0, |s| s.max_mask);
    let storage_has_store = storage.as_ref().is_some_and(|s| s.has_store);
    let (mut words, m) = translate(
        listing,
        cfg,
        Some(outputs),
        stores.as_ref(),
        storage.as_ref().map(|s| (s, r32_mask)),
        Some(variation),
        None,
    )?;
    if m.integer_sample {
        return Err(TranslateError::IntegerSample);
    }
    let bindings: HashMap<u32, u32> = m
        .banks
        .values()
        .copied()
        .zip(0..)
        .chain(m.textures.values().copied().zip(0..))
        .collect();
    let mut i = 5;
    while i < words.len() {
        let len = (words[i] >> 16) as usize;
        if words[i] == 4 << 16 | OP_DECORATE && words[i + 2] == DEC_BINDING {
            if let Some(&binding) = bindings.get(&words[i + 1]) {
                words[i + 3] = binding;
            }
        }
        i += len.max(1);
    }
    let mut assigned = BTreeSet::new();
    let mut assign_flat = |variable: Option<u32>| -> Option<u16> {
        let variable = variable?;
        let free = (0..).find(|l| !m.generics.contains_key(l) && !assigned.contains(l));
        let free = free.expect("a program cannot read every location");
        assigned.insert(free);
        let decoration = [
            4 << 16 | OP_DECORATE,
            variable,
            DEC_LOCATION,
            u32::from(free),
        ];
        // Decorations are ahead of the types; any of them marks the place.
        let mut at = 5;
        while words[at] & 0xffff != OP_DECORATE {
            at += (words[at] >> 16) as usize;
        }
        words.splice(at..at, decoration);
        Some(free)
    };
    let front = assign_flat(m.front);
    let primitive = assign_flat(m.primitive);
    let layer = assign_flat(m.layer);
    let interface = Interface {
        marks: m.mark.is_some(),
        front,
        primitive,
        layer,
        banks: m.banks.keys().copied().collect(),
        dynamic_banks: m.dynamic_banks,
        constants: m.constants,
        loads: m.loads,
        textures: m.textures.keys().copied().collect(),
        texture_masks: m.textures.keys().map(|k| m.texture_masks[k]).collect(),
        texture_reads: m
            .textures
            .keys()
            .map(|k| m.texture_reads[k].clone())
            .collect(),
        varyings: m
            .generics
            .iter()
            .map(|(&l, &(_, flat, _))| (l, flat))
            .collect(),
        indices: !m.fragment_indices.is_empty(),
        targets: targets.into_iter().collect(),
        stores_complete: stores.as_ref().is_some_and(|s| s.complete),
        stores: stores.map_or(Vec::new(), |s| s.targets),
        storage_handles,
        storage_max_mask,
        storage_has_store,
    };
    Ok((words, interface))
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
    Ok(translate(listing, cfg, None, None, None, None, None)?.0)
}

/// Bank of a [`translate_vertex_bound`] module that the renderer fills for each
/// draw; its words are [`VertexSpecial`]s.
pub const VERTEX_SPECIALS_BANK: u8 = 254;

/// Word of [`VERTEX_SPECIALS_BANK`]. The first six are floats that turn guest
/// clip coordinates into the host's: `x * ScaleX + w * OffsetX`, and so on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum VertexSpecial {
    ScaleX = 0,
    OffsetX = 1,
    ScaleY = 2,
    OffsetY = 3,
    ScaleZ = 4,
    OffsetZ = 5,
    /// Integer that the program reads as its instance.
    Instance = 6,
    /// Float: 1 if the draw shows fronts only, 0 if backs only.
    Front = 7,
    /// Integer-valued float.
    Layer = 8,
}

/// What the fragment program behind a vertex program reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VertexForm {
    /// Generic locations. One that the vertex program leaves unwritten, or
    /// parts of it, is (0, 0, 0, 1).
    pub varyings: BTreeSet<u16>,
    /// [`Interface::front`] and [`Interface::layer`].
    pub front: Option<u16>,
    pub layer: Option<u16>,
    /// Bindings in set 0 that the fragment program takes, from zero.
    pub first_binding: u32,
    /// Vertices may load from different addresses. Then the words of
    /// [`GLOBAL_BANK`] for a load are where its piece of memory starts, without
    /// the upper half, where that is in [`WINDOW_BANK`], and how many of its
    /// bytes a load may start at. Others read as zero.
    pub windows: bool,
    /// Bindings in set 1 that the fragment program takes, from zero.
    pub first_texture: u32,
}

/// What a module of [`translate_vertex_bound`] expects to be bound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VertexInterface {
    /// Constant banks; the binding in set 0 is the position plus
    /// [`VertexForm::first_binding`]. Always has [`VERTEX_SPECIALS_BANK`].
    pub banks: Vec<u8>,
    pub dynamic_banks: BTreeSet<u8>,
    pub constants: BTreeSet<(u8, u32)>,
    /// As [`Interface::loads`].
    pub loads: Vec<usize>,
    /// Guest attributes; the position is the host's input location. Each is
    /// four raw 32-bit words, whatever they mean.
    pub inputs: Vec<u16>,
    /// Location of an input whose first word is the guest's vertex number.
    pub vertex_id: Option<u32>,
    /// Generic locations that the program writes to, read or not.
    pub written: BTreeSet<u16>,
    /// As in [`Interface`]; the binding in set 1 is the position plus
    /// [`VertexForm::first_texture`].
    pub textures: Vec<(u16, ImageKind)>,
    pub texture_masks: Vec<u8>,
}

/// As [`translate_vertex`] for the renderer: inputs are raw words, bindings
/// follow those of the fragment program, only what that reads is an output, and
/// the position is in host clip coordinates. A layer is refused, since the
/// renderer draws to one layer at a time.
///
/// More than [`VertexExports::is_plain`] is translated, and the caller decides
/// whether to draw with it: clip distances, the size of points and a layer
/// that is not declared go nowhere, and a position starts as (0, 0, 0, 1).
pub fn translate_vertex_bound(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
    form: &VertexForm,
) -> Result<(Vec<u32>, VertexInterface), TranslateError> {
    if !sph.is_vertex_program() {
        return Err(TranslateError::NotVertex);
    }
    match vertex_exports(listing, cfg, sph) {
        Ok(found) if found.position == 15 && !sph.exports_layer() => {}
        _ => return Err(TranslateError::Outputs),
    }
    let special = [form.front, form.layer];
    let taken = |l: u16| form.varyings.contains(&l);
    if special.into_iter().flatten().any(taken)
        || (form.front.is_some() && form.front == form.layer)
    {
        return Err(TranslateError::Outputs);
    }
    let (mut words, m) = translate(
        listing,
        cfg,
        None,
        None,
        None,
        Some(&Variation::default()),
        Some(form),
    )?;
    let bindings: HashMap<u32, u32> = (m.banks.values().copied())
        .zip(form.first_binding..)
        .chain(m.textures.values().copied().zip(form.first_texture..))
        .collect();
    let id = m.vertex_ids.get(&0x2fc).copied();
    let locations: HashMap<u32, u32> = (m.generics.values().map(|&(v, _, _)| v))
        .chain(id)
        .zip(0..)
        .collect();
    let mut i = 5;
    while i < words.len() {
        let len = (words[i] >> 16) as usize;
        if words[i] == 4 << 16 | OP_DECORATE {
            let numbers = match words[i + 2] {
                DEC_BINDING => Some(&bindings),
                DEC_LOCATION => Some(&locations),
                _ => None,
            };
            if let Some(&n) = numbers.and_then(|n| n.get(&words[i + 1])) {
                words[i + 3] = n;
            }
        }
        i += len.max(1);
    }
    let interface = VertexInterface {
        banks: m.banks.keys().copied().collect(),
        dynamic_banks: m.dynamic_banks,
        constants: m.constants,
        loads: m.loads,
        inputs: m.generics.keys().copied().collect(),
        vertex_id: id.map(|v| locations[&v]),
        textures: m.textures.keys().copied().collect(),
        texture_masks: m.textures.keys().map(|k| m.texture_masks[k]).collect(),
        // Not all that `m.vertex_outputs` has: pixels may read more.
        written: (listing.instructions.iter())
            .filter_map(|(_, d)| match d.instr {
                Instr::VertexAttribute {
                    store: true,
                    attr,
                    count,
                    ..
                } => Some((0..u16::from(count)).map(move |i| attr + 4 * i)),
                _ => None,
            })
            .flatten()
            .filter(|a| (0x80..0x280).contains(a))
            .map(|a| (a - 0x80) / 16)
            .collect(),
    };
    Ok((words, interface))
}

/// What a vertex program exports besides its generic attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexExports {
    /// Declared position components. None declared counts as all four.
    pub position: u8,
    /// Declared clip distances.
    pub clip: u8,
    /// Position components, and as bit 4 the layer, that are declared but
    /// that some way through the program leaves unwritten.
    pub missing: u8,
    /// It also writes position components or a layer it does not declare.
    pub undeclared: bool,
}
impl VertexExports {
    /// Nothing but a position and a layer, written on every path.
    pub fn is_plain(&self) -> bool {
        self.clip == 0 && self.missing == 0 && !self.undeclared
    }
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
    match vertex_exports(listing, cfg, sph) {
        Ok(found) if found.is_plain() => Ok(found.position),
        _ => Err(TranslateError::Outputs),
    }
}

/// As [`validate_vertex_exports`], but describes what that refuses. The error
/// is the fixed name of what leaves no usable description.
pub fn vertex_exports(
    listing: &Listing,
    cfg: &Cfg,
    sph: &Header,
) -> Result<VertexExports, &'static str> {
    let (Some(position), Some(clip)) = (sph.vertex_position_mask(), sph.vertex_clip_mask()) else {
        return Err("vertex-stage");
    };
    let position = match position {
        // Preserve the strict full-write requirement for unspecified masks.
        0 => 15,
        mask if mask & 3 == 3 => mask,
        _ => return Err("vertex-position-mask"),
    };
    let mut found = VertexExports {
        position,
        clip,
        missing: 0,
        undeclared: false,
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
                    found.undeclared |= (addr == 0x64 && !sph.exports_layer())
                        || ((0x70..0x80).contains(&addr)
                            && position & (1 << ((addr - 0x70) / 4)) == 0);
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
            found.missing |= mask;
        }
        work.extend(cfg.successors(start).into_iter().map(|next| (next, mask)));
    }
    if !has_exit {
        return Err("vertex-no-exit");
    }
    Ok(found)
}

fn sets_flags(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::Iadd { cc: true, .. }
            | Instr::Iscadd { cc: true, .. }
            | Instr::Extend { cc: true, .. }
            | Instr::Fadd { cc: true, .. }
            | Instr::Fmul { cc: true, .. }
            | Instr::Ffma { cc: true, .. }
            | Instr::Fset { cc: true, .. }
    )
}
/// Offsets of the instructions that nothing reaches without condition codes:
/// on every path something has set them, whatever the guards are.
fn flagged(listing: &Listing, cfg: &Cfg) -> BTreeSet<usize> {
    let code = |start: &usize| &listing.instructions[cfg.blocks[start].instructions.clone()];
    if !cfg
        .blocks
        .keys()
        .flat_map(code)
        .any(|(_, d)| sets_flags(&d.instr))
    {
        return BTreeSet::new();
    }
    let sets = |d: &crate::maxwell::Decoded| d.guard.is_always() && sets_flags(&d.instr);
    // Blocks that something reaches without flags.
    let mut without = BTreeSet::from([cfg.entry()]);
    let mut work = vec![cfg.entry()];
    while let Some(start) = work.pop() {
        if !code(&start).iter().any(|(_, d)| sets(d)) {
            for next in cfg.successors(start) {
                if without.insert(next) {
                    work.push(next);
                }
            }
        }
    }
    let mut out = BTreeSet::new();
    for start in cfg.blocks.keys() {
        let mut set = !without.contains(start);
        for (at, d) in code(start) {
            if set {
                out.insert(*at);
            }
            set |= sets(d);
        }
    }
    out
}
/// Offsets of the conversions whose double comes straight from an integer.
fn whole_doubles(listing: &Listing, cfg: &Cfg) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    for block in cfg.blocks.values() {
        // First registers of the pairs that hold such a double now.
        let mut pairs = BTreeSet::new();
        for (at, d) in &listing.instructions[block.instructions.clone()] {
            if matches!(d.instr, Instr::DoubleToFloat { src, .. } if pairs.contains(&src)) {
                out.insert(*at);
            }
            match crate::pixel_store::written(d.instr) {
                Some(all) => pairs.retain(|&p| !all.contains(&p) && !all.contains(&(p + 1))),
                None => pairs.clear(),
            }
            if let (Instr::Int64ToDouble { d, .. }, true) = (d.instr, d.guard.is_always()) {
                pairs.insert(d);
            }
        }
    }
    out
}

fn translate(
    listing: &Listing,
    cfg: &Cfg,
    fragment: Option<crate::sph::FragmentOutputs>,
    stores: Option<&PixelStores>,
    storage: Option<(&StorageStores, u32)>,
    // Only for a program with an interface.
    bound: Option<&Variation>,
    // Only for a vertex program with an interface.
    form: Option<&VertexForm>,
) -> Result<(Vec<u32>, Module), TranslateError> {
    let dead_inputs = fragment
        .as_ref()
        .and_then(|out| crate::liveness::dead_interpolants(listing, cfg, out))
        .unwrap_or_default();
    let differences = fragment
        .as_ref()
        .map(|out| crate::liveness::quad_differences(listing, cfg, out))
        .unwrap_or_default();
    let flagged = flagged(listing, cfg);
    // Others leave condition codes without a carry that can be added.
    let mut setters = (listing.instructions.iter()).filter(|(_, d)| sets_flags(&d.instr));
    let only_carries =
        setters.all(|(_, d)| matches!(d.instr, Instr::Iadd { .. } | Instr::Iscadd { .. }));
    let vertex = fragment.is_none();
    let outputs = fragment.unwrap_or(crate::sph::FragmentOutputs {
        colors: vec![],
        depth: None,
        sample_mask: None,
    });
    let mut m = Module::new(vertex, bound.is_some());
    m.variation = bound.cloned().unwrap_or_default();
    m.windows = form.is_some_and(|f| f.windows);
    m.differences = differences;
    m.whole = whole_doubles(listing, cfg);
    // When TXQ queries a texture whose view kind is fixed by sampling in the
    // same shader, match that view kind so the descriptor type agrees.
    let mut seen_kinds: BTreeMap<u16, Option<ImageKind>> = BTreeMap::new();
    for start in cfg.blocks.keys() {
        for (_, d) in &listing.instructions[cfg.blocks[start].instructions.clone()] {
            let (handle, kind) = match d.instr {
                Instr::Tlds2d { handle, .. } | Instr::Tld4s { handle, .. } => {
                    (handle, ImageKind::Plain)
                }
                Instr::TldsArray { handle, .. } => (handle, ImageKind::Array),
                Instr::Texs { handle, kind, .. } => (
                    handle,
                    match kind {
                        7 | 8 => ImageKind::Array,
                        10 | 11 => ImageKind::Volume,
                        13 => ImageKind::Cube,
                        _ => ImageKind::Plain,
                    },
                ),
                Instr::Tex {
                    handle, tex_type, ..
                }
                | Instr::Tld4 {
                    handle, tex_type, ..
                } => (
                    handle,
                    match tex_type {
                        3 => ImageKind::Array,
                        4 => ImageKind::Volume,
                        6 => ImageKind::Cube,
                        _ => ImageKind::Plain,
                    },
                ),
                _ => continue,
            };
            seen_kinds
                .entry(handle)
                .and_modify(|k| {
                    if *k != Some(kind) {
                        *k = None;
                    }
                })
                .or_insert(Some(kind));
        }
    }
    m.texture_hints = seen_kinds
        .into_iter()
        .filter_map(|(h, k)| Some((h, k?)))
        .collect();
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
    let written: BTreeSet<u8> = outputs.colors.iter().map(|c| c.target).collect();
    for (target, location) in written.into_iter().zip(0..) {
        let v = m.global_var(ptr_out_v4f, SC_OUTPUT);
        m.decorate(v, &[DEC_LOCATION, location]);
        m.interface.push(v);
        targets.insert(target, v);
    }
    let store_outputs: Vec<u32> = (0..stores.map_or(0, |s| s.targets.len() as u32))
        .map(|i| {
            let v = m.global_var(ptr_out_v4f, SC_OUTPUT);
            m.decorate(v, &[DEC_LOCATION, i]);
            m.interface.push(v);
            v
        })
        .collect();
    let storage_setup = storage.map(|(st, r32_mask)| {
        m.capabilities.insert(50); // ImageQuery
        let img_ty = m.global(OP_TYPE_IMAGE, &[m.t.uint, 1, 0, 1, 0, 2, 33]);
        let ptr_uc = m.global(OP_TYPE_POINTER, &[SC_UNIFORM_CONSTANT, img_ty]);
        let ptr_img = m.global(OP_TYPE_POINTER, &[SC_IMAGE, m.t.uint]);
        let v4u = m.v4u();
        let vars: Vec<u32> = (0..st.handles.len() as u32)
            .map(|i| {
                let v = m.global_var(ptr_uc, SC_UNIFORM_CONSTANT);
                m.decorate(v, &[DEC_DESCRIPTOR_SET, 2]);
                m.decorate(v, &[DEC_BINDING, i]);
                v
            })
            .collect();
        (st, r32_mask, img_ty, ptr_img, v4u, vars)
    });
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
    if !store_outputs.is_empty() {
        let zero = m.fconst(0.);
        let zero = m.global(OP_CONSTANT_COMPOSITE, &[m.t.v4f, zero, zero, zero, zero]);
        for &v in &store_outputs {
            push(&mut entry_tail, OP_STORE, &[v, zero]);
        }
    }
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

    let host_outputs = form.map(|form| {
        let output = |m: &mut Module, location: u16| {
            let v = m.global_var(ptr_out_v4f, SC_OUTPUT);
            m.decorate(v, &[DEC_LOCATION, u32::from(location)]);
            m.interface.push(v);
            v
        };
        let varyings: Vec<(u16, u32)> = (form.varyings.iter())
            .map(|&l| (l, output(&mut m, l)))
            .collect();
        let flats: Vec<(u32, VertexSpecial)> = [
            (form.front, VertexSpecial::Front),
            (form.layer, VertexSpecial::Layer),
        ]
        .into_iter()
        .filter_map(|(l, special)| Some((output(&mut m, l?), special)))
        .collect();
        for (v, _) in &flats {
            m.decorate(*v, &[14]); // Flat
        }
        let position = m.global_var(ptr_out_v4f, SC_OUTPUT);
        m.decorate(position, &[DEC_BUILTIN, 0]);
        // Passes over the same vertices have to find the same depths.
        m.decorate(position, &[18]); // Invariant
        m.interface.push(position);
        (varyings, flats, position)
    });

    let write_outputs = |m: &mut Module| {
        if let Some((varyings, flats, position)) = &host_outputs {
            m.write_vertex(varyings, flats, *position);
        }
        for (&target, &var) in &targets {
            let mut comps = [0u32; 4];
            let whole = m.variation.whole_outputs >> target & 1 != 0;
            for (i, slot) in comps.iter_mut().enumerate() {
                *slot = match outputs
                    .colors
                    .iter()
                    .find(|c| c.target == target && c.component as usize == i)
                {
                    Some(c) if whole => {
                        let (float, uint) = (m.t.float, m.t.uint);
                        let (v, low) = (m.reg(c.register), m.uconst(255));
                        let v = m.op(OP_BITWISE_AND, uint, &[v, low]);
                        let v = m.op(OP_CONVERT_U_TO_F, float, &[v]);
                        let all = m.fconst(255.);
                        m.op(OP_F_DIV, float, &[v, all])
                    }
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

    let instruction = |m: &mut Module, at: usize, instr: Instr| match instr {
        Instr::SurfaceStore { value, .. } if !store_outputs.is_empty() => {
            // A store in a block that nothing reaches has no output.
            if let Some(&target) = stores.and_then(|s| s.stores.get(&at)) {
                let mut texel = [m.fconst(1.); 4];
                for (lane, v) in texel[..3].iter_mut().enumerate() {
                    *v = m.freg(value + lane as u8);
                }
                let v = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v4f, &texel);
                m.stmt(OP_STORE, &[store_outputs[target], v]);
            }
            Ok(())
        }
        Instr::SurfaceStore { value, coord, .. } | Instr::SurfaceMax { value, coord, .. }
            if storage_setup.is_some() =>
        {
            if let Some((st, r32_mask, img_ty, ptr_img, v4u, vars)) = &storage_setup {
                if let Some(&slot) = st.targets.get(&at) {
                    let var = vars[slot];
                    let loaded = m.op(OP_LOAD, *img_ty, &[var]);
                    let v3i = m.v3i();
                    let size = m.op(OP_IMAGE_QUERY_SIZE, v3i, &[loaded]);
                    let xyz_u = [coord, coord + 1, coord + 2].map(|r| m.reg(r));
                    let mut in_bounds = m.true_;
                    for (axis, &c) in xyz_u.iter().enumerate() {
                        let s_i = m.op(OP_COMPOSITE_EXTRACT, m.t.int, &[size, axis as u32]);
                        let s_u = m.op(OP_BITCAST, m.t.uint, &[s_i]);
                        let ok = m.op(OP_U_LESS_THAN, m.t.bool_, &[c, s_u]);
                        in_bounds = m.op(OP_LOGICAL_AND, m.t.bool_, &[in_bounds, ok]);
                    }
                    let xyz_i = xyz_u.map(|v| m.op(OP_BITCAST, m.t.int, &[v]));
                    let coord_v3i = m.op(OP_COMPOSITE_CONSTRUCT, v3i, &xyz_i);
                    let then = m.id();
                    let after = m.id();
                    m.stmt(OP_SELECTION_MERGE, &[after, 0]);
                    m.stmt(OP_BRANCH_CONDITIONAL, &[in_bounds, then, after]);
                    m.label(then);
                    let u0 = m.uconst(0);
                    match instr {
                        Instr::SurfaceStore { .. } => {
                            let packed = if (*r32_mask >> slot) & 1 != 0 {
                                m.reg(value)
                            } else {
                                let (v0, v1, v2) =
                                    (m.reg(value), m.reg(value + 1), m.reg(value + 2));
                                let r = m.emit_ufloat(v0, 6);
                                let g = m.emit_ufloat(v1, 6);
                                let b = m.emit_ufloat(v2, 5);
                                let (c11, c22) = (m.uconst(11), m.uconst(22));
                                let g_s = m.op(OP_SHIFT_LEFT_LOGICAL, m.t.uint, &[g, c11]);
                                let b_s = m.op(OP_SHIFT_LEFT_LOGICAL, m.t.uint, &[b, c22]);
                                let rg = m.op(OP_BITWISE_OR, m.t.uint, &[r, g_s]);
                                m.op(OP_BITWISE_OR, m.t.uint, &[rg, b_s])
                            };
                            let texel = m.op(OP_COMPOSITE_CONSTRUCT, *v4u, &[packed, u0, u0, u0]);
                            m.stmt(OP_IMAGE_WRITE, &[loaded, coord_v3i, texel]);
                        }
                        Instr::SurfaceMax { .. } => {
                            let texptr =
                                m.op(OP_IMAGE_TEXEL_POINTER, *ptr_img, &[var, coord_v3i, u0]);
                            let val = m.reg(value);
                            let scope = m.uconst(1);
                            let _ = m.op(OP_ATOMIC_U_MAX, m.t.uint, &[texptr, scope, u0, val]);
                        }
                        _ => unreachable!(),
                    }
                    m.stmt(OP_BRANCH, &[after]);
                    m.label(after);
                }
            }
            Ok(())
        }
        _ => instruction(m, at, instr),
    };
    for (i, start) in blocks.iter().enumerate() {
        let block = &cfg.blocks[start];
        m.label(labels[i]);
        for &(at, decoded) in &code[block.instructions.clone()] {
            if is_control(&decoded.instr) || dead_inputs.contains(&at) {
                continue;
            }
            let known = match decoded.instr {
                Instr::Csetp { .. } => flagged.contains(&at),
                Instr::Iadd { x: true, .. } => only_carries && flagged.contains(&at),
                _ => true,
            };
            if !known {
                return Err(TranslateError::Unsupported {
                    at,
                    instr: decoded.instr,
                });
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
                cc,
                taken,
                not_taken,
            } => {
                let mut cond = m.pred(guard);
                if cc != crate::cfg::CC_ALWAYS {
                    let end = block.instructions.end;
                    let (at, last) = code[end - 1];
                    let test = flagged.contains(&at).then(|| m.condition(cc)).flatten();
                    let test = test.ok_or(TranslateError::Unsupported {
                        at,
                        instr: last.instr,
                    })?;
                    cond = m.op(OP_LOGICAL_AND, m.t.bool_, &[cond, test]);
                }
                let t = m.uconst(index[&taken]);
                let n = m.uconst(index[&not_taken]);
                let uint = m.t.uint;
                let v = m.op(OP_SELECT, uint, &[cond, t, n]);
                m.stmt(OP_STORE, &[pc, v]);
                m.stmt(OP_BRANCH, &[sw_merge]);
            }
            Terminator::Indirect {
                guard,
                register,
                at,
                base,
                not_taken,
            } => {
                let mut targets = (cfg.indirect.iter())
                    .filter(|(from, _)| *from == at)
                    .map(|&(_, to)| to);
                // Without all of them there is nothing right to do otherwise.
                let Some(first) = targets.next().filter(|_| cfg.complete) else {
                    let (_, last) = listing.instructions[block.instructions.end - 1];
                    return Err(TranslateError::Unsupported {
                        at,
                        instr: last.instr,
                    });
                };
                let (uint, bool_) = (m.t.uint, m.t.bool_);
                let value = m.reg(register);
                // The one that remains if it is none of the others.
                let mut next = m.uconst(index[&first]);
                for to in targets {
                    let case = m.uconst(index[&to]);
                    // The start of a group stands for its first instruction.
                    let group = (to % 32 == 8).then(|| to - 8);
                    for address in [Some(to), group].into_iter().flatten() {
                        let offset = m.uconst((address as i64 - base) as u32);
                        let same = m.op(OP_I_EQUAL, bool_, &[value, offset]);
                        next = m.op(OP_SELECT, uint, &[same, case, next]);
                    }
                }
                if let Some(n) = not_taken {
                    let cond = m.pred(guard);
                    let n = m.uconst(index[&n]);
                    next = m.op(OP_SELECT, uint, &[cond, next, n]);
                }
                m.stmt(OP_STORE, &[pc, next]);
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
    let version = if m.capabilities.contains(&68) {
        0x0001_0300
    } else {
        0x0001_0000
    };
    let mut out = vec![0x0723_0203, version, 0, m.next, 0];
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
    let kills = || (listing.instructions.iter()).any(|(_, d)| matches!(d.instr, Instr::Kill));
    if m.mark.is_some() && !m.depth_replacing && storage.is_none() && !kills() {
        // EarlyFragmentTests: pixels that stay hidden set no mark. Without
        // other effects of the program that makes no difference.
        push(&mut out, OP_EXECUTION_MODE, &[main, 9]);
    }
    out.extend(&m.decorations);
    out.extend(&m.globals);
    push(&mut out, OP_FUNCTION, &[m.t.void, main, 0, fn_type]);
    push(&mut out, OP_LABEL, &[entry]);
    out.extend(&m.locals);
    out.extend(&m.mark_code);
    out.extend(&entry_tail);
    out.extend(&m.body);
    push(&mut out, OP_FUNCTION_END, &[]);
    out[3] = m.next;
    if out.len() > MAX_WORDS {
        return Err(TranslateError::TooLarge);
    }
    Ok((out, m))
}

fn is_control(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::Nop
            | Instr::Exit { .. }
            | Instr::Bra { .. }
            | Instr::Ssy { .. }
            | Instr::Sync { .. }
            | Instr::Pbk { .. }
            | Instr::Brk { .. }
            | Instr::Brx { .. }
    )
}

/// One non-control instruction; mirrors `exec::step`.
fn instruction(m: &mut Module, at: usize, instr: Instr) -> Result<(), TranslateError> {
    let float = m.t.float;
    let uint = m.t.uint;
    let unsupported = TranslateError::Unsupported { at, instr };
    // The interpreter has no answer to these without neighbours either.
    let nearby = matches!(
        instr,
        Instr::Tld4 { .. }
            | Instr::Tld4s { .. }
            | Instr::Tex {
                tex_type: 2 | 3,
                blod: 2,
                ..
            }
    );
    if m.vertex && nearby {
        return Err(unsupported);
    }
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
            let kind = m
                .texture_hints
                .get(&handle)
                .copied()
                .unwrap_or(ImageKind::Plain);
            let sampled = m.texture_view(at, handle, kind)?;
            let ty = m.sampled_images[kind as usize].expect("declared").0;
            let raw = m.op(OP_IMAGE, ty, &[sampled]);
            let level = m.reg(lod);
            let lod = m.op(OP_BITCAST, m.t.int, &[level]);
            let vec = match kind {
                ImageKind::Plain | ImageKind::Cube => m.t.v2i,
                ImageKind::Array | ImageKind::Volume => m.v3i(),
            };
            let size = m.op(OP_IMAGE_QUERY_SIZE_LOD, vec, &[raw, lod]);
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
        Instr::Ipa { .. } | Instr::Kill if m.vertex => return Err(unsupported),
        // Only the bound form says where their textures are.
        Instr::Tlds2d { .. } | Instr::TldsArray { .. } | Instr::Texs { .. } | Instr::Tex { .. }
            if m.vertex && !m.bound =>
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
                || !lanes_fit(first, count)
                || attr > 0x3fc
            {
                return Err(unsupported);
            }
            for i in 0..count {
                let address = attr + 4 * u16::from(i);
                if !store {
                    // System values follow the Nouveau NVC0 attribute layout.
                    // The draw must supply matching Vulkan base indices.
                    // With an interface, the renderer supplies them itself.
                    if m.bound && address == 0x2f8 {
                        let bits = m.vertex_special(VertexSpecial::Instance);
                        m.set(lane(first, i), bits);
                        continue;
                    }
                    if m.bound && address == 0x2fc {
                        let known = m.vertex_ids.get(&address).copied();
                        let var = known.unwrap_or_else(|| m.raw_input());
                        m.vertex_ids.insert(address, var);
                        let bits = m.raw_lane(var, 0);
                        m.set(lane(first, i), bits);
                        continue;
                    }
                    if m.bound && (0x80..=0x27c).contains(&address) {
                        let location = (address - 0x80) / 16;
                        let known = m.generics.get(&location).map(|g| g.0);
                        let var = known.unwrap_or_else(|| m.raw_input());
                        m.generics.insert(location, (var, false, false));
                        let bits = m.raw_lane(var, u32::from(address % 16 / 4));
                        m.set(lane(first, i), bits);
                        continue;
                    }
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
                        m.set(lane(first, i), bits);
                        continue;
                    }
                    let value = m.attribute(at, address, false, false)?;
                    m.fset(lane(first, i), value);
                    continue;
                }
                if m.bound && matches!(address, 0x64 | 0x6c | 0x2c0..=0x2dc) {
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
                    let bits = m.reg(lane(first, i));
                    let value = m.op(OP_BITCAST, m.t.int, &[bits]);
                    m.stmt(OP_STORE, &[var, value]);
                    continue;
                }
                if !(0x70..=0x27c).contains(&address) {
                    return Err(TranslateError::Attribute { at, attr: address });
                }
                let base = address & !15;
                if m.bound {
                    let var = m.vertex_local(base);
                    let ptr = m.global(OP_TYPE_POINTER, &[SC_FUNCTION, float]);
                    let index = m.uconst(u32::from(address % 16 / 4));
                    let dst = m.op(OP_ACCESS_CHAIN, ptr, &[var, index]);
                    let value = m.freg(lane(first, i));
                    m.stmt(OP_STORE, &[dst, value]);
                    continue;
                }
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
                let value = m.freg(lane(first, i));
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
            cc,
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
            m.fset(d, v);
            if cc {
                m.float_flags(v);
            }
        }
        Instr::Fmul {
            cc,
            d,
            a,
            b,
            neg_b,
            sat,
            scale,
            fmz,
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
            let v = m.zero_product(fmz, x, y, v);
            let v = m.saturate(v, sat);
            m.fset(d, v);
            if cc {
                m.float_flags(v);
            }
        }
        Instr::Fmul32i {
            d,
            a,
            imm,
            sat,
            fmz,
        } => {
            let x = m.freg(a);
            let y = m.fconst(f32::from_bits(imm));
            let v = m.op(OP_F_MUL, float, &[x, y]);
            let v = m.zero_product(fmz, x, y, v);
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        Instr::Ffma {
            cc,
            d,
            a,
            b,
            c,
            neg_b,
            neg_c,
            sat,
            fmz,
        } => {
            let x = m.freg(a);
            let y = m.foperand(at, b)?;
            let y = m.modify(y, false, neg_b);
            let z = m.foperand(at, c)?;
            let z = m.modify(z, false, neg_c);
            // With a zero product only the addend remains.
            let v = m.ext(float, GLSL_FMA, &[x, y, z]);
            let v = if fmz {
                let one = m.fconst(1.0);
                let kept = m.zero_product(true, x, y, one);
                let bool_ = m.t.bool_;
                let kept = m.as_bits(kept);
                let none = m.uconst(0);
                let live = m.op(OP_I_NOT_EQUAL, bool_, &[kept, none]);
                m.op(OP_SELECT, float, &[live, v, z])
            } else {
                v
            };
            let v = m.saturate(v, sat);
            m.fset(d, v);
            if cc {
                m.float_flags(v);
            }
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
            let y = m.operand(at, b, false)?;
            let x = m.reg(a);
            let r = m.compare_integers(at, cmp, signed, x, y)?;
            let bool_ = m.t.bool_;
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
        Instr::Bfi { d, a, b, c } => {
            let field = m.operand(at, b, false)?;
            let base = m.operand(at, c, false)?;
            let value = m.reg(a);
            let zero = m.uconst(0);
            let eight = m.uconst(8);
            let bits = m.uconst(32);
            let last = m.uconst(31);
            let start = m.op(OP_BIT_FIELD_U_EXTRACT, uint, &[field, zero, eight]);
            let width = m.op(OP_BIT_FIELD_U_EXTRACT, uint, &[field, eight, eight]);
            // Keep the insert legal even when its result is not used.
            let outside = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[start, bits]);
            let pos = m.op(OP_SELECT, uint, &[outside, last, start]);
            let available = m.op(OP_I_SUB, uint, &[bits, pos]);
            let wide = m.op(OP_U_GREATER_THAN_EQUAL, m.t.bool_, &[width, available]);
            let n = m.op(OP_SELECT, uint, &[wide, available, width]);
            let v = m.op(OP_BIT_FIELD_INSERT, uint, &[base, value, pos, n]);
            let v = m.op(OP_SELECT, uint, &[outside, base, v]);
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
                MufuOp::Cos => m.sine(x, 1),
                MufuOp::Sin => m.sine(x, 0),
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
            cc: true,
            d,
            a,
            b,
            shift,
            neg_a: false,
            neg_b: false,
        } if shift < 32 => {
            let x = m.reg(a);
            let amount = m.uconst(u32::from(shift));
            let x = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[x, amount]);
            let y = m.operand(at, b, false)?;
            m.add(d, [x, y], None, true);
        }
        Instr::Iscadd {
            cc: false,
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
        // Draws whose window starts elsewhere never get here.
        Instr::S2r {
            d,
            register: crate::maxwell::Y_DIRECTION,
        } => {
            let one = m.fconst(1.);
            m.fset(d, one)
        }
        Instr::Shfl { d, a, .. } if !m.vertex && instr.quad_neighbour().is_some() => {
            let other = instr.quad_neighbour().expect("checked") as u32;
            // Not every device has the quad operations for fragments, but all
            // have the difference to a neighbour. Adding it to this lane's
            // value is exact wherever the difference itself was.
            if m.differences.contains(&at) {
                m.capabilities.insert(51); // DerivativeControl
                let mut v = m.freg(a);
                for axis in (0..2).filter(|axis| other >> axis & 1 != 0) {
                    let second = m.second_of_quad(axis);
                    let step = m.op(OP_DPDX_FINE + axis, float, &[v]);
                    let ahead = m.op(OP_F_ADD, float, &[v, step]);
                    let behind = m.op(OP_F_SUB, float, &[v, step]);
                    v = m.op(OP_SELECT, float, &[second, behind, ahead]);
                }
                m.fset(d, v);
                return Ok(());
            }
            m.capabilities.insert(61); // GroupNonUniform
            m.capabilities.insert(68); // GroupNonUniformQuad
            let scope = m.uconst(3); // Subgroup
            let direction = m.uconst(other - 1);
            let v = m.reg(a);
            let swapped = m.op(OP_GROUP_NON_UNIFORM_QUAD_SWAP, uint, &[scope, v, direction]);
            m.set(d, swapped)
        }
        Instr::Fswzadd { d, a, b, rows } if !m.vertex => {
            let [x, y] = [a, b].map(|r| m.freg(r));
            let second = m.second_of_quad(rows.into());
            let ahead = m.op(OP_F_SUB, float, &[y, x]);
            let behind = m.op(OP_F_SUB, float, &[x, y]);
            let v = m.op(OP_SELECT, float, &[second, ahead, behind]);
            m.fset(d, v)
        }
        // The complement plus one, as the reference has it.
        Instr::Iadd {
            cc,
            d,
            a,
            b,
            neg_a,
            neg_b,
            sat: false,
            x: extended,
        } if (cc || extended) && !(neg_a && neg_b) => {
            let bool_ = m.t.bool_;
            let mut x = m.reg(a);
            let mut y = m.operand(at, b, false)?;
            if neg_a {
                x = m.op(OP_NOT, uint, &[x]);
            }
            if neg_b {
                y = m.op(OP_NOT, uint, &[y]);
            }
            // The one that completes a negation, or what the lower word left.
            let more = if extended {
                let [_, _, cf, _] = m.flag_variables();
                let [zero, one] = [0, 1].map(|n| m.uconst(n));
                let cf = m.op(OP_LOAD, bool_, &[cf]);
                Some(m.op(OP_SELECT, uint, &[cf, one, zero]))
            } else {
                (neg_a || neg_b).then(|| m.uconst(1))
            };
            m.add(d, [x, y], more, cc);
        }
        Instr::Csetp { p, q, test, bop, c } => {
            let r = m.condition(test).ok_or(unsupported)?;
            let cv = m.pred(c);
            let pv = m.bool_op(at, bop, r, cv)?;
            let ty = m.t.bool_;
            let inverted = m.op(OP_LOGICAL_NOT, ty, &[r]);
            let qv = m.bool_op(at, bop, inverted, cv)?;
            m.set_pred(p, pv);
            m.set_pred(q, qv);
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
        Instr::Iadd3 { d, a, b, c, form } => {
            let mut parts = [m.reg(a), m.operand(at, b, false)?, m.reg(c)];
            let low = m.uconst(0xffff);
            let sixteen = m.uconst(16);
            for (i, part) in parts.iter_mut().enumerate() {
                match form.half[i] {
                    0 => {}
                    1 => *part = m.op(OP_BITWISE_AND, uint, &[*part, low]),
                    _ => *part = m.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[*part, sixteen]),
                }
                if form.neg[i] {
                    *part = m.op(OP_S_NEGATE, uint, &[*part]);
                }
            }
            let mut v = m.op(OP_I_ADD, uint, &parts[..2]);
            match form.shift {
                0 => {}
                1 => {
                    // It wrapped if it is less than what was added to.
                    let wrapped = m.op(OP_U_LESS_THAN, m.t.bool_, &[v, parts[0]]);
                    let (carry, none) = (m.uconst(1 << 16), m.uconst(0));
                    let carry = m.op(OP_SELECT, uint, &[wrapped, carry, none]);
                    let high = m.op(OP_SHIFT_RIGHT_LOGICAL, uint, &[v, sixteen]);
                    v = m.op(OP_BITWISE_OR, uint, &[high, carry]);
                }
                _ => v = m.op(OP_SHIFT_LEFT_LOGICAL, uint, &[v, sixteen]),
            }
            let v = m.op(OP_I_ADD, uint, &[v, parts[2]]);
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
        Instr::Icmp {
            d,
            a,
            b,
            c,
            signed,
            cmp,
        } => {
            let z = m.operand(at, c, false)?;
            let zero = m.uconst(0);
            let r = m.compare_integers(at, cmp, signed, z, zero)?;
            let av = m.reg(a);
            let bv = m.operand(at, b, false)?;
            let v = m.op(OP_SELECT, uint, &[r, av, bv]);
            m.set(d, v)
        }
        Instr::Iset {
            d,
            a,
            b,
            signed,
            cmp,
            bop,
            c,
            float_result,
        } => {
            let y = m.operand(at, b, false)?;
            let x = m.reg(a);
            let r = m.compare_integers(at, cmp, signed, x, y)?;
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
        Instr::Fset {
            cc,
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
            m.set(d, out);
            if cc {
                let zf = m.op(OP_LOGICAL_NOT, m.t.bool_, &[v]);
                m.set_flags([zf, m.false_, m.false_, m.false_]);
            }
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
            if m.variation.absent.contains(&attr) {
                m.set_mark();
            }
            if mode == 1 {
                let k = m.freg(multiplier);
                v = m.op(OP_F_MUL, float, &[v, k]);
            }
            let v = m.saturate(v, sat);
            m.fset(d, v)
        }
        // The draw supplies what it loads, see [`crate::reach::loads`].
        Instr::LoadGlobal {
            d,
            a,
            displacement,
            kind,
        } if m.bound && kind <= 7 => {
            let words = match kind {
                0..=4 => 1,
                5 => 2,
                _ => 4,
            };
            if a >= 254 || a % 2 != 0 || d % words != 0 || d > 255 - words {
                return Err(unsupported);
            }
            let index = m.loads.len() as u32;
            if index >= CBUF_VEC4S {
                return Err(unsupported);
            }
            m.loads.push(at);
            let vec = m.uconst(index);
            if m.windows {
                let [start, place, count] = [0, 1, 2].map(|i| {
                    let comp = m.uconst(i);
                    m.constant_word(GLOBAL_BANK, vec, comp)
                });
                let base = m.reg(a);
                let delta = m.uconst(displacement as u32);
                let address = m.op(OP_I_ADD, uint, &[base, delta]);
                let into = m.op(OP_I_SUB, uint, &[address, start]);
                let inside = m.op(OP_U_LESS_THAN, m.t.bool_, &[into, count]);
                let zero = m.uconst(0);
                let into = m.op(OP_SELECT, uint, &[inside, into, zero]);
                let from = m.op(OP_I_ADD, uint, &[place, into]);
                // All of them before the first register changes.
                let values: Vec<u32> = (0..words)
                    .map(|i| {
                        let delta = m.uconst(4 * u32::from(i));
                        let at = m.op(OP_I_ADD, uint, &[from, delta]);
                        let word = m.dynamic_constant(WINDOW_BANK, at);
                        let v = match kind {
                            0..=3 => m.part_of_word(word, at, kind),
                            _ => word,
                        };
                        m.op(OP_SELECT, uint, &[inside, v, zero])
                    })
                    .collect();
                for (v, i) in values.into_iter().zip(0..) {
                    m.set(d + i, v);
                }
                return Ok(());
            }
            for i in 0..words {
                let comp = m.uconst(i.into());
                let v = m.constant_word(GLOBAL_BANK, vec, comp);
                m.set(d + i, v);
            }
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
            let cv = m.operand(at, c, false)?;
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
        Instr::TldsArray {
            d0,
            d1,
            a,
            b,
            handle,
            mask,
        }
        | Instr::Tlds2d {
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
            kind: 1..=3 | 10 | 11 | 13,
            mask,
        } => {
            let comps = crate::exec::texs_components(mask, d1 != RZ).ok_or(unsupported.clone())?;
            if d0 == RZ {
                return Err(unsupported);
            }
            let read_mask = comps.iter().fold(0u8, |acc, &c| acc | (1 << c));
            let integers = match instr {
                Instr::TldsArray { .. } => m.integer_lanes(handle, ImageKind::Array),
                Instr::Texs { kind: 10 | 11, .. } => m.integer_lanes(handle, ImageKind::Volume),
                Instr::Texs { kind: 13, .. } => m.integer_lanes(handle, ImageKind::Cube),
                _ => m.integer_lanes(handle, ImageKind::Plain),
            };
            let texel = match instr {
                Instr::TldsArray { .. } => {
                    if b >= 254 || (comps.len() > 1 && d0 >= 254) || (comps.len() == 4 && d1 >= 254)
                    {
                        return Err(unsupported);
                    }
                    let sampled = m.texture_view(at, handle, ImageKind::Array)?;
                    m.note_fetch_mask(handle, ImageKind::Array, read_mask);
                    let ty = m.sampled_images[ImageKind::Array as usize]
                        .expect("declared")
                        .0;
                    let image = m.op(OP_IMAGE, ty, &[sampled]);
                    let xyz =
                        [m.reg(b), m.reg(b + 1), m.reg(a)].map(|v| m.op(OP_BITCAST, m.t.int, &[v]));
                    let v3i = m.v3i();
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, v3i, &xyz);
                    let lod = m.uconst(0);
                    m.op(OP_IMAGE_FETCH, m.t.v4f, &[image, coord, 2, lod])
                }
                Instr::Tlds2d {
                    explicit, aoffi, ..
                } => {
                    if ((explicit || aoffi) && a >= 254) || (explicit && aoffi && b >= 254) {
                        return Err(unsupported);
                    }
                    let sampled = m.texture(at, handle)?;
                    m.note_fetch_mask(handle, ImageKind::Plain, read_mask);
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
                    let flat = m.variation.flat.contains(&(handle, ImageKind::Plain));
                    let lod = if explicit && !flat {
                        m.reg(b)
                    } else {
                        m.uconst(0)
                    };
                    m.op(OP_IMAGE_FETCH, m.t.v4f, &[image, coord, 2, lod])
                }
                Instr::Texs { kind: 3, .. } => {
                    let image = m.texture(at, handle)?;
                    m.note_texture_mask(handle, ImageKind::Plain, read_mask);
                    let xy = [a, a.saturating_add(1)].map(|r| m.freg(r));
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v2f, &xy);
                    let lod = if m.variation.flat.contains(&(handle, ImageKind::Plain)) {
                        m.fconst(0.)
                    } else {
                        m.freg(b)
                    };
                    m.op(
                        OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                        m.t.v4f,
                        &[image, coord, 2, lod],
                    )
                }
                // Like TEX, only for volumes with a single level.
                Instr::Texs { kind: 10 | 11, .. } => {
                    if a >= 254 {
                        return Err(unsupported);
                    }
                    let image = m.texture_view(at, handle, ImageKind::Volume)?;
                    m.note_texture_mask(handle, ImageKind::Volume, read_mask);
                    let xyz = [a, a + 1, b].map(|r| m.freg(r));
                    let v3f = m.v3f();
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, v3f, &xyz);
                    let level = m.fconst(0.);
                    let arguments = [image, coord, 2, level];
                    m.op(OP_IMAGE_SAMPLE_EXPLICIT_LOD, m.t.v4f, &arguments)
                }
                Instr::Texs { kind: 13, .. } => {
                    if a >= 254 || b >= 254 {
                        return Err(unsupported);
                    }
                    let image = m.texture_view(at, handle, ImageKind::Cube)?;
                    m.note_texture_mask(handle, ImageKind::Cube, read_mask);
                    let xyz = [a, a + 1, b].map(|r| m.freg(r));
                    let v3f = m.v3f();
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, v3f, &xyz);
                    let lod = m.freg(b + 1);
                    m.op(
                        OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                        m.t.v4f,
                        &[image, coord, 2, lod],
                    )
                }
                Instr::Texs { kind: 1, .. } => {
                    let image = m.texture(at, handle)?;
                    m.note_texture_mask(handle, ImageKind::Plain, read_mask);
                    let xy = [a, b].map(|r| m.freg(r));
                    let coord = m.op(OP_COMPOSITE_CONSTRUCT, m.t.v2f, &xy);
                    m.sample_nearby(image, coord)
                }
                _ => {
                    let x = m.freg(a);
                    let y = m.freg(b);
                    m.note_texture_mask(handle, ImageKind::Plain, read_mask);
                    m.sample_lz(at, handle, x, y, None)?
                }
            };
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            for (i, c) in comps.iter().enumerate() {
                m.set_channel(targets[i], texel, *c as u32, integers);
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
            m.note_texture_mask(handle, ImageKind::Plain, mask);
            let integers = m.integer_lanes(handle, ImageKind::Plain);
            let texel = m.sample_lz(at, handle, x, y, offset)?;
            let mut target = d;
            for c in 0..4u32 {
                if mask & (1 << c) != 0 {
                    m.set_channel(target, texel, c, integers);
                    target = target.saturating_add(1);
                }
            }
        }
        // Volumes have a single level, so a bias cannot select another.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: tex_type @ (4 | 6),
            mask,
            dc: false,
            aoffi: false,
            blod: blod @ 1..=2,
            ndv: false,
            ..
        } if d != RZ && a != RZ && (blod == 1 || (b != RZ && tex_type == 4)) => {
            let kind = match tex_type {
                4 => ImageKind::Volume,
                _ => ImageKind::Cube,
            };
            let image = m.texture_view(at, handle, kind)?;
            m.note_texture_mask(handle, kind, mask);
            let integers = m.integer_lanes(handle, kind);
            let xyz = [0, 1, 2].map(|i| m.freg(a.saturating_add(i)));
            let v3f = m.v3f();
            let coordinates = m.op(OP_COMPOSITE_CONSTRUCT, v3f, &xyz);
            let level = m.fconst(0.);
            let arguments = [image, coordinates, 0x2, level];
            let texel = m.op(OP_IMAGE_SAMPLE_EXPLICIT_LOD, m.t.v4f, &arguments);
            let mut target = d;
            for c in (0..4u32).filter(|c| mask & 1 << c != 0) {
                m.set_channel(target, texel, c, integers);
                target = target.saturating_add(1);
            }
        }
        // 2D array: layer in a, UV in a + 1..a + 3, optional bias in b.
        Instr::Tex {
            d,
            a,
            b,
            handle,
            tex_type: 3,
            mask,
            dc: false,
            aoffi: false,
            blod: blod @ 1..=2,
            ndv: false,
            ..
        } if d != RZ && a < 253 && (blod == 1 || b != RZ) => {
            let image = m.texture_view(at, handle, ImageKind::Array)?;
            m.note_texture_mask(handle, ImageKind::Array, mask);
            let integers = m.integer_lanes(handle, ImageKind::Array);
            let layer = m.reg(a);
            let layer = m.op(OP_CONVERT_U_TO_F, float, &[layer]);
            let [u, v] = [a + 1, a + 2].map(|r| m.freg(r));
            let v3f = m.v3f();
            let coord = m.op(OP_COMPOSITE_CONSTRUCT, v3f, &[u, v, layer]);
            let v4f = m.t.v4f;
            let texel = if blod == 1 {
                let zero = m.fconst(0.);
                m.op(
                    OP_IMAGE_SAMPLE_EXPLICIT_LOD,
                    v4f,
                    &[image, coord, 0x2, zero],
                )
            } else {
                let bias = m.freg(b);
                m.op(
                    OP_IMAGE_SAMPLE_IMPLICIT_LOD,
                    v4f,
                    &[image, coord, 0x1, bias],
                )
            };
            let mut target = d;
            for c in (0..4u32).filter(|c| mask & 1 << c != 0) {
                m.set_channel(target, texel, c, integers);
                target = target.saturating_add(1);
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
            m.note_texture_mask(handle, ImageKind::Plain, mask);
            let integers = m.integer_lanes(handle, ImageKind::Plain);
            let texel = m.sample(at, handle, x, y, offset, Some(bias))?;
            let mut target = d;
            for c in 0..4u32 {
                if mask & (1 << c) != 0 {
                    m.set_channel(target, texel, c, integers);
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
            abs: false,
            neg: false,
            cc: _,
        }
        | Instr::I2f {
            d,
            b,
            width,
            shift,
            signed,
            round: 0,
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
                if let Instr::Extend { cc: true, .. } = instr {
                    let (bool_, zero, sign) = (m.t.bool_, m.uconst(0), m.uconst(1 << 31));
                    let zf = m.op(OP_I_EQUAL, bool_, &[v, zero]);
                    let sf = m.op(OP_U_LESS_THAN, bool_, &[v, sign]);
                    let sf = m.op(OP_LOGICAL_NOT, bool_, &[sf]);
                    m.set_flags([zf, sf, m.false_, m.false_]);
                }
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
        Instr::Int64ToDouble { d, src, signed } if src < 254 && d < 254 => {
            let words = [src, src + 1].map(|r| m.reg(r));
            let [low, high] = m.double_from_integer(words, signed);
            m.set(d, low);
            m.set(d + 1, high)
        }
        // The reference refuses a NaN, which an integer never becomes.
        Instr::DoubleToFloat { d, src } if m.whole.contains(&at) => {
            let words = [src, src + 1].map(|r| m.reg(r));
            let value = m.float_from_whole_double(words);
            m.set(d, value)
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
        // Whatever follows in this block is unreachable, but the module
        // still needs a block to hold it.
        Instr::Kill => {
            m.stmt(OP_KILL, &[]);
            let rest = m.id();
            m.label(rest);
        }
        // An unaligned offset stops the executor. Here its low bits are
        // ignored, because a shader has no way to report it.
        Instr::LoadConstant {
            d,
            a,
            bank,
            offset,
            size,
        } if size <= 5 && d != RZ && (size != 5 || d < 254) => {
            let base = m.reg(a);
            let delta = m.uconst(i32::from(offset) as u32);
            let address = m.op(OP_I_ADD, uint, &[base, delta]);
            let word = m.dynamic_constant(bank, address);
            if size >= 4 {
                if size == 5 {
                    let four = m.uconst(4);
                    let next = m.op(OP_I_ADD, uint, &[address, four]);
                    let hi = m.dynamic_constant(bank, next);
                    m.set(d + 1, hi);
                }
                m.set(d, word);
                return Ok(());
            }
            let v = m.part_of_word(word, address, size);
            m.set(d, v)
        }
        // Binary16 rounding is that of the host's packHalf2x16. A result can
        // differ from the executor in its last bit.
        Instr::HalfPair {
            d,
            a,
            b,
            mode_a,
            mode_b,
            neg_a,
            abs_a,
            neg_b,
            abs_b,
            flush: _,
            op,
        } => {
            let bits = match b {
                Source::Imm20(i) => m.uconst(((i & 1023) << 6) | ((i >> 10) << 22)),
                _ => m.operand(at, b, false)?,
            };
            let x = m.reg(a);
            let x = m.half_lanes(x, mode_a).map(|v| m.modify(v, abs_a, neg_a));
            let y = m
                .half_lanes(bits, mode_b)
                .map(|v| m.modify(v, abs_b, neg_b));
            match op {
                HalfOp::Add { out, sat } => m.set_half(d, out, |m, i| {
                    let v = m.op(OP_F_ADD, float, &[x[i], y[i]]);
                    m.saturate(v, sat)
                }),
                HalfOp::Compare { cmp, bop, c, both } => {
                    let bool_ = m.t.bool_;
                    let mut p = m.compare(at, cmp, x[0], y[0])?;
                    let mut q = m.compare(at, cmp, x[1], y[1])?;
                    if both {
                        p = m.op(OP_LOGICAL_AND, bool_, &[p, q]);
                        q = m.op(OP_LOGICAL_NOT, bool_, &[p]);
                    }
                    let other = m.pred(c);
                    let p = m.bool_op(at, bop, p, other)?;
                    let q = m.bool_op(at, bop, q, other)?;
                    m.set_pred((d >> 3) & 7, p);
                    m.set_pred(d & 7, q);
                }
            }
        }
        Instr::HalfMad {
            d,
            a,
            b,
            c,
            out,
            sat,
            flush: _,
            fmz,
        } => {
            let mut load = |arg: HalfArg| -> Result<[u32; 2], TranslateError> {
                let bits = match arg.bits {
                    HalfBits::Source(b) => m.operand(at, b, false)?,
                    HalfBits::Word(w) => m.uconst(w),
                };
                Ok(m.half_lanes(bits, arg.mode)
                    .map(|v| m.modify(v, arg.abs, arg.neg)))
            };
            let x = load(a)?;
            let y = b.map(&mut load).transpose()?;
            let z = c.map(&mut load).transpose()?;
            m.set_half(d, out, |m, i| {
                let v = match (y, z) {
                    (Some(y), z) => {
                        let product = m.op(OP_F_MUL, float, &[x[i], y[i]]);
                        let product = m.zero_product(fmz, x[i], y[i], product);
                        match z {
                            Some(z) => m.op(OP_F_ADD, float, &[product, z[i]]),
                            None => product,
                        }
                    }
                    (None, Some(z)) => m.op(OP_F_ADD, float, &[x[i], z[i]]),
                    (None, None) => x[i],
                };
                m.saturate(v, sat)
            })
        }
        // The hardware and Vulkan return the footprint in the same order.
        Instr::Tld4s {
            d0,
            d1,
            a,
            b,
            handle,
            component,
            aoffi: false,
            dc: false,
            half: false,
        } if d0 != 254 && d1 != 254 => {
            let texels = m.gather(at, handle, [a, b], component)?;
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            for (i, target) in targets.into_iter().enumerate() {
                let v = m.op(OP_COMPOSITE_EXTRACT, float, &[texels, i as u32]);
                m.fset(target, v);
            }
        }
        Instr::Tld4 {
            d,
            a,
            handle,
            tex_type: 2,
            mask,
            component,
            form: 0,
            dc: false,
            ndv: false,
            ..
        } if a < 254 && u32::from(d) + mask.count_ones() <= 255 => {
            let texels = m.gather(at, handle, [a, a + 1], component)?;
            let enabled = (0..4u32).filter(|i| mask & (1 << i) != 0);
            for (target, i) in (d..).zip(enabled) {
                let v = m.op(OP_COMPOSITE_EXTRACT, float, &[texels, i]);
                m.fset(target, v);
            }
        }
        // Array layer in a, coordinates in a + 1 and b.
        Instr::Texs {
            d0,
            d1,
            a,
            b,
            handle,
            kind: 7 | 8,
            mask,
        } if a < 254 && d0 != RZ => {
            let comps = crate::exec::texs_components(mask, d1 != RZ).ok_or(unsupported)?;
            let image = m.texture_view(at, handle, ImageKind::Array)?;
            let read_mask = comps.iter().fold(0u8, |acc, &c| acc | (1 << c));
            m.note_texture_mask(handle, ImageKind::Array, read_mask);
            let integers = m.integer_lanes(handle, ImageKind::Array);
            let layer = m.reg(a);
            let layer = m.op(OP_CONVERT_U_TO_F, float, &[layer]);
            let xy = [a + 1, b].map(|r| m.freg(r));
            let v3f = m.v3f();
            let coord = m.op(OP_COMPOSITE_CONSTRUCT, v3f, &[xy[0], xy[1], layer]);
            let v4f = m.t.v4f;
            // The second of them is the one that always uses level zero.
            let texel = if matches!(instr, Instr::Texs { kind: 8, .. }) {
                let zero = m.fconst(0.0);
                m.op(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4f, &[image, coord, 2, zero])
            } else {
                m.sample_nearby(image, coord)
            };
            let targets = [d0, d0.saturating_add(1), d1, d1.saturating_add(1)];
            for (&target, c) in targets.iter().zip(comps) {
                m.set_channel(target, texel, *c as u32, integers);
            }
        }
        _ => return Err(unsupported),
    }
    Ok(())
}
