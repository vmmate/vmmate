//! Workaround for MoltenVK fragment shaders that elect one writer per subgroup using
//! `gl_HelperInvocation` and `subgroupBallotExclusiveBitCount`.
//!
//! Godot 4's light grid fragment shader (4x MSAA) groups invocations by tile offset and elects one
//! pixel per subgroup (`subgroupBallotExclusiveBitCount(mask) == 0`, guarded by
//! `!gl_HelperInvocation`) to write a light's bit with `atomicOr`. On Apple GPUs through MoltenVK,
//! `gl_HelperInvocation` is unreliable under multisampling: the elected pixel can actually be a
//! helper invocation, Metal drops its atomic write, and the light vanishes in a 32x32 square. Seen
//! in Godot 4.3, 4.4.1 and 4.7.2; hiding the fragment stage's subgroup support helps only up to
//! 4.4, whose shader still has a path without subgroups. Godot's own macOS build works around this
//! by letting every pixel write (<https://github.com/godotengine/godot/pull/121610>, MIT).
//!
//! Replacing the election index with `0` and loads of `HelperInvocation` with `false` lets every
//! invocation execute the guarded block; Vulkan/Metal still drop writes from true helper
//! invocations. Helper invocations may now join `subgroupOr` (`OpGroupNonUniformBitwiseOr`
//! `Reduce`), so a live pixel can write extra bits from helpers in its own subgroup (for Godot, at
//! most a lamp marked in an extra depth slice: time, not correctness).
//!
//! Accepted differences in what a shader outputs, all of which already depend on how the GPU groups
//! pixels: a ballot mask or `subgroupOr` result sent to an `Output` counts helpers; an atomic's old
//! value sent to an `Output` (Godot's `aux`) is a real one in pixels that were not elected; a value
//! set under `!gl_HelperInvocation` is now set in helpers, so derivatives of it can change.
//!
//! Limit: shader code passed inline through `VkPipelineShaderStageCreateInfo`'s `pNext`
//! (`VK_KHR_maintenance5`) is not intercepted or rewritten.
//!
//! We only rewrite when all of the following hold:
//! - The module has a single `OpEntryPoint` (`Fragment`), `bound < 0x3f_ffff`, and no type or
//!   constant instructions inside (or after) any function.
//! - At least one `OpLoad` of `BuiltIn HelperInvocation` exists; all such loads and every
//!   `OpGroupNonUniformBallotBitCount` (`ExclusiveScan`) live in the entry point's own function,
//!   which no `OpFunctionCall` calls. Every `HelperInvocation` load's uses flow only through
//!   `OpLogicalNot`, `OpLogicalOr`, `OpLogicalAnd`, `OpLogicalEqual`, `OpLogicalNotEqual`,
//!   `OpCopyObject`, `OpPhi`, and `OpStore`/`OpLoad` of `Function` variables, ending at
//!   `OpBranchConditional` conditions.
//! - Every election's value operand comes (directly, through a single-store uninitialised
//!   `Function` variable, or through `OpCopyObject`/`OpPhi` of such values) from
//!   `OpGroupNonUniformBallot` whose predicate is `OpIEqual` with
//!   `OpGroupNonUniformBroadcastFirst`'s result on exactly one side (directly or through a
//!   single-store uninitialised `Function` variable) and the same broadcast value (same ID or
//!   loads of the same variable; if the two loads are in different blocks, that variable must be
//!   a read-only `Input` or have a single `OpStore` and no initialiser in the module) on the other
//!   side.
//! - Every use of every election index (directly or through a single-store uninitialised
//!   `Function` variable) compares equal to zero and guards a structured, loop-free, pure
//!   selection region (with no non-empty else branch) whose sole side effects are idempotent
//!   atomics (`OpAtomicOr`, `OpAtomicAnd`, `OpAtomicSMin`, `OpAtomicUMin`, `OpAtomicSMax`,
//!   `OpAtomicUMax`) and `Function`-variable stores that either store the direct result of an
//!   idempotent atomic in the region or target a variable with no use outside the region. No
//!   non-atomic guarded value is used outside the region, and no reachable guard merge block
//!   contains an `OpPhi`.
//! - Whole-module side-effect audit: every instruction of every function is on the allow list of
//!   pure, control-flow, sampling, implicit/explicit derivative, and local-memory ops; every
//!   atomic in the module is one of the accepted region idempotent atomics; `OpStore`,
//!   `OpCopyMemory`, `OpCopyMemorySized`, and `GLSL.std.450` `Modf`/`Frexp` target only pointers
//!   whose base variable has storage class `Function`, `Private`, or `Output`; no `OpImageWrite`,
//!   barriers, primitive-emit ops, invocation interlocks, `OpKill`, `OpTerminateInvocation`,
//!   `OpDemoteToHelperInvocation`, or unknown opcodes appear anywhere.
//! - Whole-module subgroup audit: the only subgroup instructions anywhere are
//!   `OpGroupNonUniformBroadcastFirst`, `OpGroupNonUniformBallot`, the matched
//!   `OpGroupNonUniformBallotBitCount` (`ExclusiveScan`) elections, and
//!   `OpGroupNonUniformBitwiseOr` (`Reduce`).
//! - No load from writable memory anywhere: every `OpLoad`, `OpCopyMemory`/`OpCopyMemorySized`
//!   source, and `GLSL.std.450` `InterpolateAt*` source resolves to a base variable in `Input`,
//!   `Output`, `Function`, `Private`, `PushConstant`, `UniformConstant`, or `Uniform` whose
//!   pointee (peeling arrays) is a `Block`-decorated (and not `BufferBlock`-decorated) struct;
//!   `StorageBuffer`, `BufferBlock`, `Workgroup`, `PhysicalStorageBuffer`, `Image`, unknown bases,
//!   `OpImageRead`, `OpImageSparseRead`, and `OpImageTexelPointer` are rejected.
//! - Taint isolation: the forward closure of all region-atomic results through value operands and
//!   through `Function`/`Private`/`Output` variables (flow-insensitively) never reaches an
//!   `OpBranchConditional` condition, `OpSwitch` selector, any atomic operand, any access-chain
//!   index, any `OpGroupNonUniform*` operand, any function-call argument, or `OpReturnValue`;
//!   flowing into an `Output` variable is allowed.
//! - All region, trampoline, merge, whole-module, taint, and forward/backward traversals stay
//!   within a shared module-wide budget of 65,536 visited instructions.

use std::collections::{HashMap, HashSet};

use crate::spirv::{
    DEC_BLOCK, DEC_BUILT_IN, F_ATOMIC, F_RESULT, F_RESULT_TYPE, GLSL_FREXP, GLSL_MODF, MAGIC,
    MAX_WORDS, MODEL_FRAGMENT, OP_ACCESS_CHAIN, OP_BRANCH_CONDITIONAL, OP_CONSTANT, OP_COPY_MEMORY,
    OP_COPY_MEMORY_SIZED, OP_DECORATE, OP_ENTRY_POINT, OP_EXT_INST, OP_EXT_INST_IMPORT,
    OP_FUNCTION, OP_FUNCTION_PARAMETER, OP_IN_BOUNDS_ACCESS_CHAIN, OP_IN_BOUNDS_PTR_ACCESS_CHAIN,
    OP_LOAD, OP_MEMBER_DECORATE, OP_PHI, OP_PTR_ACCESS_CHAIN, OP_RETURN_VALUE, OP_STORE, OP_SWITCH,
    OP_TYPE_ARRAY, OP_TYPE_BOOL, OP_TYPE_INT, OP_TYPE_POINTER, OP_TYPE_STRUCT, OP_VARIABLE,
    SC_FUNCTION, SC_INPUT, SC_OUTPUT, SC_PUSH_CONSTANT, SC_UNIFORM, op_flags,
};

const HEADER_WORDS: usize = 5;
const MAX_OLD_BOUND: u32 = 0x3f_ffff;
const MAX_VISITED_INSNS: usize = 65_536;
const MAX_GUARD_BLOCKS: usize = 256;
const MAX_GUARD_INSNS: usize = 4096;
const MAX_PTR_STEPS: usize = 64;
const MAX_VALUE_CHAIN: usize = 64;

const OP_NOP: u16 = 0;
const OP_UNDEF: u16 = 1;
const OP_SOURCE_CONTINUED: u16 = 2;
const OP_SOURCE: u16 = 3;
const OP_SOURCE_EXTENSION: u16 = 4;
const OP_NAME: u16 = 5;
const OP_MEMBER_NAME: u16 = 6;
const OP_STRING: u16 = 7;
const OP_LINE: u16 = 8;
const OP_EXTENSION: u16 = 10;
const OP_MEMORY_MODEL: u16 = 14;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_VOID: u16 = 19;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_MATRIX: u16 = 24;
const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_RUNTIME_ARRAY: u16 = 29;
const OP_CONSTANT_FALSE: u16 = 42;
const OP_CONSTANT_NULL: u16 = 46;
const OP_SPEC_CONSTANT: u16 = 50;
const OP_FUNCTION_END: u16 = 56;
const OP_FUNCTION_CALL: u16 = 57;
const OP_ARRAY_LENGTH: u16 = 68;
const OP_DECORATION_GROUP: u16 = 73;
const OP_GROUP_DECORATE: u16 = 74;
const OP_GROUP_MEMBER_DECORATE: u16 = 75;
const OP_VECTOR_SHUFFLE: u16 = 79;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_COMPOSITE_INSERT: u16 = 82;
const OP_COPY_OBJECT: u16 = 83;
const OP_IMAGE_WRITE: u16 = 99;
const OP_LOGICAL_EQUAL: u16 = 164;
const OP_LOGICAL_NOT_EQUAL: u16 = 165;
const OP_LOGICAL_OR: u16 = 166;
const OP_LOGICAL_AND: u16 = 167;
const OP_LOGICAL_NOT: u16 = 168;
const OP_IEQUAL: u16 = 170;
const OP_EMIT_VERTEX: u16 = 218;
const OP_ATOMIC_SMIN: u16 = 236;
const OP_ATOMIC_UMIN: u16 = 237;
const OP_ATOMIC_SMAX: u16 = 238;
const OP_ATOMIC_UMAX: u16 = 239;
const OP_ATOMIC_AND: u16 = 240;
const OP_ATOMIC_OR: u16 = 241;
const OP_LOOP_MERGE: u16 = 246;
const OP_SELECTION_MERGE: u16 = 247;
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_KILL: u16 = 252;
const OP_RETURN: u16 = 253;
const OP_UNREACHABLE: u16 = 255;
const OP_LIFETIME_START: u16 = 256;
const OP_LIFETIME_STOP: u16 = 257;
const OP_NO_LINE: u16 = 317;
const OP_MODULE_PROCESSED: u16 = 330;
const OP_EXECUTION_MODE_ID: u16 = 331;
const OP_DECORATE_ID: u16 = 332;
const OP_GROUP_NON_UNIFORM_BROADCAST_FIRST: u16 = 338;
const OP_GROUP_NON_UNIFORM_BALLOT: u16 = 339;
const OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT: u16 = 342;
const OP_GROUP_NON_UNIFORM_BITWISE_OR: u16 = 360;
const OP_TERMINATE_INVOCATION: u16 = 4416;
const OP_DEMOTE_TO_HELPER_INVOCATION: u16 = 5380;
const OP_DECORATE_STRING: u16 = 5632;
const OP_MEMBER_DECORATE_STRING: u16 = 5633;

const DEC_BUFFER_BLOCK: u32 = 3;
const BI_HELPER_INVOCATION: u32 = 23;
const GROUP_OP_REDUCE: u32 = 0;
const GROUP_OP_EXCLUSIVE_SCAN: u32 = 2;
const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_PRIVATE: u32 = 6;
const GLSL_INTERPOLATE_AT_CENTROID: u32 = 76;
const GLSL_INTERPOLATE_AT_OFFSET: u32 = 78;
const GLSL_MAX_OP: u32 = 81;

fn insn_word(len: usize, op: u16) -> u32 {
    ((len as u32) << 16) | u32::from(op)
}

const NOP_WORD: u32 = (1 << 16) | OP_NOP as u32;

struct BudgetExhausted;

struct Budget {
    remaining: usize,
}

impl Budget {
    fn new() -> Self {
        Self {
            remaining: MAX_VISITED_INSNS,
        }
    }

    fn take(&mut self) -> Option<()> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        Some(())
    }

    fn take_res(&mut self) -> Result<(), BudgetExhausted> {
        self.take().ok_or(BudgetExhausted)
    }
}

struct Insn {
    op: u16,
    at: usize,
    len: usize,
    func: u32,
    block: u32,
    res_id: u32,
}

#[derive(Clone, Copy)]
struct VarInfo {
    storage: u32,
    ptr_type: u32,
    has_init: bool,
    func: u32,
}

#[derive(Clone, Copy)]
struct Block {
    func: u32,
    start: usize,
    end: usize,
}

struct Parsed<'a> {
    w: &'a [u32],
    old_bound: u32,
    first_func_at: usize,
    entry_func: u32,
    insns: Vec<Insn>,
    def_of: HashMap<u32, usize>,
    uses: HashMap<u32, Vec<usize>>,
    bool_types: HashSet<u32>,
    int_types: HashSet<u32>,
    ptr_types: HashMap<u32, (u32, u32)>,
    array_elems: HashMap<u32, u32>,
    struct_types: HashSet<u32>,
    block_decs: HashSet<u32>,
    buffer_block_decs: HashSet<u32>,
    const_false: HashMap<u32, u32>,
    zero_consts: HashMap<u32, u32>,
    vars: HashMap<u32, VarInfo>,
    glsl_ext_sets: HashSet<u32>,
    non_semantic_ext_sets: HashSet<u32>,
    func_has_body: HashSet<u32>,
    blocks: HashMap<u32, Block>,
    elections: Vec<usize>,
    helper_vars: HashSet<u32>,
    helper_loads: Vec<usize>,
}

/// Cheap first pass: validates instruction lengths and bound limit, checks for a single Fragment
/// entry point, a `BuiltIn HelperInvocation` variable, and at least one
/// `OpGroupNonUniformBallotBitCount` with `ExclusiveScan`.
fn quick_match(words: &[u32]) -> Option<usize> {
    if words.len() < HEADER_WORDS || words.len() > MAX_WORDS || words[0] != MAGIC {
        return None;
    }
    if words[3] == 0 || words[3] >= MAX_OLD_BOUND {
        return None;
    }
    let mut entry_count = 0usize;
    let mut helper_decs: HashSet<u32> = HashSet::new();
    let mut has_helper_var = false;
    let mut first_func_at: Option<usize> = None;
    let mut in_func = false;
    let mut has_exclusive_scan = false;

    let mut at = HEADER_WORDS;
    while at < words.len() {
        let len = (words[at] >> 16) as usize;
        let op = (words[at] & 0xffff) as u16;
        if len == 0 || at + len > words.len() {
            return None;
        }
        match op {
            OP_ENTRY_POINT => {
                if len < 4 || words[at + 1] != MODEL_FRAGMENT {
                    return None;
                }
                entry_count += 1;
                if entry_count > 1 {
                    return None;
                }
            }
            OP_DECORATE
                if len >= 4
                    && words[at + 2] == DEC_BUILT_IN
                    && words[at + 3] == BI_HELPER_INVOCATION =>
            {
                helper_decs.insert(words[at + 1]);
            }
            OP_VARIABLE
                if !in_func
                    && len >= 4
                    && words[at + 3] == SC_INPUT
                    && helper_decs.contains(&words[at + 2]) =>
            {
                has_helper_var = true;
            }
            OP_FUNCTION => {
                if first_func_at.is_none() {
                    if entry_count != 1 || !has_helper_var {
                        return None;
                    }
                    first_func_at = Some(at);
                }
                in_func = true;
            }
            OP_FUNCTION_END => {
                in_func = false;
            }
            OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT => {
                if len < 5 {
                    return None;
                }
                if words[at + 4] == GROUP_OP_EXCLUSIVE_SCAN {
                    if !in_func || len != 6 {
                        return None;
                    }
                    has_exclusive_scan = true;
                }
            }
            _ => {}
        }
        at += len;
    }
    if entry_count != 1 || !has_helper_var || !has_exclusive_scan {
        return None;
    }
    first_func_at
}

fn for_each_mem_access_use(tail: &[u32], mut f: impl FnMut(u32)) {
    let Some(&mask) = tail.first() else {
        return;
    };
    let mut k = 1;
    if mask & 0x0002 != 0 {
        k += 1;
    }
    if mask & 0x0008 != 0 {
        if let Some(&id) = tail.get(k) {
            f(id);
        }
        k += 1;
    }
    if mask & 0x0010 != 0 {
        if let Some(&id) = tail.get(k) {
            f(id);
        }
        k += 1;
    }
    if mask & 0x1_0000 != 0 {
        if let Some(&id) = tail.get(k) {
            f(id);
        }
        k += 1;
    }
    if mask & 0x2_0000 != 0
        && let Some(&id) = tail.get(k)
    {
        f(id);
    }
}

fn mem_access_uses_id(tail: &[u32], target: u32) -> bool {
    let mut found = false;
    for_each_mem_access_use(tail, |id| {
        if id == target {
            found = true;
        }
    });
    found
}

/// Visits every ID operand referenced by instruction `w`, ignoring debug-name/annotation ops
/// (`OpName`, `OpMemberName`, `OpDecorate*`) and skipping literal-integer operands so literal
/// constants cannot be mistaken for ID uses.
fn for_each_use(op: u16, w: &[u32], ops_from: usize, mut f: impl FnMut(u32)) {
    match op {
        OP_NAME
        | OP_MEMBER_NAME
        | OP_DECORATE
        | OP_MEMBER_DECORATE
        | OP_DECORATE_STRING
        | OP_MEMBER_DECORATE_STRING
        | OP_NOP
        | OP_SOURCE_CONTINUED
        | OP_SOURCE
        | OP_SOURCE_EXTENSION
        | OP_STRING
        | OP_MODULE_PROCESSED
        | OP_CAPABILITY
        | OP_EXTENSION
        | OP_EXT_INST_IMPORT
        | OP_MEMORY_MODEL
        | OP_EXECUTION_MODE
        | OP_CONSTANT
        | OP_SPEC_CONSTANT
        | OP_TYPE_VOID
        | OP_TYPE_BOOL
        | OP_TYPE_INT
        | OP_TYPE_FLOAT
        | OP_LABEL
        | OP_FUNCTION_END
        | OP_NO_LINE
        | OP_KILL
        | OP_RETURN
        | OP_UNREACHABLE
        | OP_TERMINATE_INVOCATION
        | OP_DEMOTE_TO_HELPER_INVOCATION
        | OP_EMIT_VERTEX => {}
        OP_LINE => {
            if let Some(&id) = w.get(1) {
                f(id);
            }
        }
        OP_ENTRY_POINT => {
            if w.len() >= 4 {
                f(w[2]);
                let mut k = 3;
                'name: while k < w.len() {
                    for b in w[k].to_le_bytes() {
                        if b == 0 {
                            k += 1;
                            break 'name;
                        }
                    }
                    k += 1;
                }
                for &id in &w[k.min(w.len())..] {
                    f(id);
                }
            }
        }
        OP_FUNCTION => {
            if let Some(&id) = w.get(4) {
                f(id);
            }
        }
        OP_VARIABLE => {
            if let Some(&id) = w.get(4) {
                f(id);
            }
        }
        OP_TYPE_POINTER => {
            if let Some(&id) = w.get(3) {
                f(id);
            }
        }
        OP_TYPE_VECTOR | OP_TYPE_MATRIX | OP_TYPE_IMAGE => {
            if let Some(&id) = w.get(2) {
                f(id);
            }
        }
        OP_EXT_INST => {
            if w.len() >= 5 {
                f(w[3]);
                for &id in &w[5..] {
                    f(id);
                }
            }
        }
        OP_LOAD => {
            if w.len() >= 4 {
                f(w[3]);
                for_each_mem_access_use(&w[4..], f);
            }
        }
        OP_STORE => {
            if w.len() >= 3 {
                f(w[1]);
                f(w[2]);
                for_each_mem_access_use(&w[3..], f);
            }
        }
        OP_COPY_MEMORY => {
            if w.len() >= 3 {
                f(w[1]);
                f(w[2]);
                for_each_mem_access_use(&w[3..], f);
            }
        }
        OP_COPY_MEMORY_SIZED => {
            if w.len() >= 4 {
                f(w[1]);
                f(w[2]);
                f(w[3]);
                for_each_mem_access_use(&w[4..], f);
            }
        }
        OP_VECTOR_SHUFFLE | OP_COMPOSITE_INSERT => {
            if w.len() >= 5 {
                f(w[3]);
                f(w[4]);
            }
        }
        OP_COMPOSITE_EXTRACT | OP_ARRAY_LENGTH => {
            if w.len() >= 4 {
                f(w[3]);
            }
        }
        OP_LOOP_MERGE => {
            if w.len() >= 3 {
                f(w[1]);
                f(w[2]);
            }
        }
        OP_SELECTION_MERGE | OP_LIFETIME_START | OP_LIFETIME_STOP => {
            if w.len() >= 2 {
                f(w[1]);
            }
        }
        OP_BRANCH_CONDITIONAL => {
            if w.len() >= 4 {
                f(w[1]);
                f(w[2]);
                f(w[3]);
            }
        }
        OP_SWITCH => {
            if w.len() >= 3 {
                f(w[1]);
                f(w[2]);
            }
        }
        // Group and non-uniform group ops taking (Scope, GroupOperation literal, Value...).
        264..=271 | OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT | 349..=364 => {
            if w.len() >= 5 {
                f(w[3]);
                for &id in &w[5..] {
                    f(id);
                }
            }
        }
        // Image read/sample ops with 2 ID operands before optional ImageOperands mask.
        87 | 88 | 91 | 92 | 95 | 98 | 305 | 306 | 309 | 310 | 313 | 320 => {
            if w.len() >= 5 {
                f(w[3]);
                f(w[4]);
                for &id in &w[6.min(w.len())..] {
                    f(id);
                }
            }
        }
        // Image sample/gather ops with 3 ID operands before optional ImageOperands mask.
        89 | 90 | 93 | 94 | 96 | 97 | 307 | 308 | 311 | 312 | 314 | 315 => {
            if w.len() >= 6 {
                f(w[3]);
                f(w[4]);
                f(w[5]);
                for &id in &w[7.min(w.len())..] {
                    f(id);
                }
            }
        }
        OP_IMAGE_WRITE => {
            if w.len() >= 4 {
                f(w[1]);
                f(w[2]);
                f(w[3]);
                for &id in &w[5.min(w.len())..] {
                    f(id);
                }
            }
        }
        // Dot-product ops with optional PackedVectorFormat literal at the end.
        4450..=4452 => {
            if w.len() >= 5 {
                f(w[3]);
                f(w[4]);
            }
        }
        4453..=4455 => {
            if w.len() >= 6 {
                f(w[3]);
                f(w[4]);
                f(w[5]);
            }
        }
        _ => {
            for &id in &w[ops_from.min(w.len())..] {
                f(id);
            }
        }
    }
}

fn is_idempotent_atomic(op: u16) -> bool {
    matches!(
        op,
        OP_ATOMIC_SMIN
            | OP_ATOMIC_UMIN
            | OP_ATOMIC_SMAX
            | OP_ATOMIC_UMAX
            | OP_ATOMIC_AND
            | OP_ATOMIC_OR
    )
}

fn is_allowed_pure_op(op: u16) -> bool {
    matches!(
        op,
        OP_NOP
            | OP_UNDEF
            | OP_LINE
            | OP_NO_LINE
            | OP_LOAD
            | OP_ACCESS_CHAIN
            | OP_IN_BOUNDS_ACCESS_CHAIN
            | OP_PTR_ACCESS_CHAIN
            | OP_ARRAY_LENGTH
            | OP_IN_BOUNDS_PTR_ACCESS_CHAIN
            | 77..=84 // Composite (OpVectorExtractDynamic..OpTranspose, incl. OpCopyObject)
            | 109..=124 // Conversion (OpConvertFToU..OpBitcast)
            | 126..=152 // Arithmetic (OpSNegate..OpSMulExtended)
            | 154..=191 // Relational_and_Logical (OpAny..OpFUnordGreaterThanEqual, incl. OpSelect, OpIEqual)
            | 194..=205 // Bit (OpShiftRightLogical..OpBitCount)
            | OP_PHI
            | OP_SELECTION_MERGE
            | OP_LABEL
            | 400..=403 // OpCopyLogical, OpPtrEqual, OpPtrNotEqual, OpPtrDiff
            | 4427 // OpFmaKHR
            | 4450..=4455 // OpSDot..OpSUDotAccSat
    )
}

fn is_allowed_module_scope_op(op: u16) -> bool {
    matches!(
        op,
        OP_NOP
            | OP_UNDEF
            | OP_SOURCE_CONTINUED
            | OP_SOURCE
            | OP_SOURCE_EXTENSION
            | OP_NAME
            | OP_MEMBER_NAME
            | OP_STRING
            | OP_LINE
            | OP_EXTENSION
            | OP_EXT_INST_IMPORT
            | OP_MEMORY_MODEL
            | OP_ENTRY_POINT
            | OP_EXECUTION_MODE
            | OP_CAPABILITY
            | 19..=39 // Type declarations
            | 41..=46 // Constants
            | 48..=52 // Spec constants
            | OP_FUNCTION_END
            | OP_VARIABLE
            | OP_DECORATE
            | OP_MEMBER_DECORATE
            | OP_DECORATION_GROUP
            | OP_GROUP_DECORATE
            | OP_GROUP_MEMBER_DECORATE
            | OP_NO_LINE
            | OP_MODULE_PROCESSED
            | OP_EXECUTION_MODE_ID
            | OP_DECORATE_ID
            | OP_DECORATE_STRING
            | OP_MEMBER_DECORATE_STRING
    )
}

fn is_allowed_whole_module_pure_op(op: u16) -> bool {
    matches!(
        op,
        OP_NOP
            | OP_UNDEF
            | OP_LINE
            | OP_NO_LINE
            | OP_FUNCTION
            | OP_FUNCTION_PARAMETER
            | OP_ACCESS_CHAIN
            | OP_IN_BOUNDS_ACCESS_CHAIN
            | OP_PTR_ACCESS_CHAIN
            | OP_ARRAY_LENGTH
            | OP_IN_BOUNDS_PTR_ACCESS_CHAIN
            | 77..=84 // Composite (OpVectorExtractDynamic..OpTranspose, incl. OpCopyObject)
            | 86..=97 // Image sampling, fetch, gather (excludes OpImageRead=98, OpImageWrite=99)
            | 100..=107 // OpImage and OpImageQuery*
            | 109..=124 // Conversion (OpConvertFToU..OpBitcast)
            | 126..=152 // Arithmetic (OpSNegate..OpSMulExtended)
            | 154..=191 // Relational and Logical
            | 194..=205 // Bit
            | 207..=215 // Fragment derivatives (OpDPdx..OpFwidthCoarse)
            | OP_PHI
            | OP_LOOP_MERGE
            | OP_SELECTION_MERGE
            | OP_LABEL
            | OP_BRANCH
            | OP_BRANCH_CONDITIONAL
            | OP_SWITCH
            | OP_RETURN
            | OP_RETURN_VALUE
            | OP_UNREACHABLE
            | OP_LIFETIME_START
            | OP_LIFETIME_STOP
            | 305..=316 // Sparse image sampling, fetch, gather, texels resident (excludes OpImageSparseRead=320)
            | 400..=403 // OpCopyLogical, OpPtrEqual, OpPtrNotEqual, OpPtrDiff
            | 4427 // OpFmaKHR
            | 4450..=4455 // OpSDot..OpSUDotAccSat
    )
}

impl<'a> Parsed<'a> {
    fn parse(w: &'a [u32], first_func_at: usize) -> Option<Self> {
        let old_bound = w[3];
        if old_bound == 0 || old_bound >= MAX_OLD_BOUND {
            return None;
        }
        let mut p = Self {
            w,
            old_bound,
            first_func_at,
            entry_func: 0,
            insns: Vec::new(),
            def_of: HashMap::new(),
            uses: HashMap::new(),
            bool_types: HashSet::new(),
            int_types: HashSet::new(),
            ptr_types: HashMap::new(),
            array_elems: HashMap::new(),
            struct_types: HashSet::new(),
            block_decs: HashSet::new(),
            buffer_block_decs: HashSet::new(),
            const_false: HashMap::new(),
            zero_consts: HashMap::new(),
            vars: HashMap::new(),
            glsl_ext_sets: HashSet::new(),
            non_semantic_ext_sets: HashSet::new(),
            func_has_body: HashSet::new(),
            blocks: HashMap::new(),
            elections: Vec::new(),
            helper_vars: HashSet::new(),
            helper_loads: Vec::new(),
        };
        let mut helper_decs = HashSet::new();
        let mut group_dec_insns: Vec<usize> = Vec::new();
        let mut called_funcs = HashSet::new();
        let mut entry_func: Option<u32> = None;
        let mut cur_func = 0u32;
        let mut cur_block: Option<(u32, usize)> = None;

        let mut at = HEADER_WORDS;
        while at < w.len() {
            let len = (w[at] >> 16) as usize;
            let op = (w[at] & 0xffff) as u16;
            if len == 0 || at.checked_add(len).is_none_or(|end| end > w.len()) {
                return None;
            }
            let flags = op_flags(op)?;
            let has_res_type = flags & F_RESULT_TYPE != 0;
            let has_res_id = flags & F_RESULT != 0;
            let ops_from = 1 + usize::from(has_res_type) + usize::from(has_res_id);
            if len < ops_from {
                return None;
            }
            let idx = p.insns.len();
            let ins_w = &w[at..at + len];

            let res_id = if has_res_id {
                let id = ins_w[ops_from - 1];
                if id == 0 || id >= old_bound {
                    return None;
                }
                if p.def_of.insert(id, idx).is_some() {
                    return None;
                }
                id
            } else {
                0
            };

            match op {
                // Types and constants are only valid at module scope before the first function.
                19..=39 | 41..=46 | 48..=52 if cur_func != 0 || at >= first_func_at => {
                    return None;
                }
                OP_ENTRY_POINT => {
                    if len < 4
                        || ins_w[1] != MODEL_FRAGMENT
                        || cur_func != 0
                        || entry_func.is_some()
                    {
                        return None;
                    }
                    entry_func = Some(ins_w[2]);
                }
                OP_EXT_INST_IMPORT => {
                    if len < 3 || cur_func != 0 {
                        return None;
                    }
                    let name: Vec<u8> = ins_w[2..]
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .take_while(|&b| b != 0)
                        .collect();
                    if name == b"GLSL.std.450" {
                        p.glsl_ext_sets.insert(ins_w[1]);
                    } else if name.starts_with(b"NonSemantic.") {
                        p.non_semantic_ext_sets.insert(ins_w[1]);
                    }
                }
                OP_DECORATE if len >= 3 => match ins_w[2] {
                    DEC_BUILT_IN if len >= 4 && ins_w[3] == BI_HELPER_INVOCATION => {
                        helper_decs.insert(ins_w[1]);
                    }
                    DEC_BLOCK => {
                        p.block_decs.insert(ins_w[1]);
                    }
                    DEC_BUFFER_BLOCK => {
                        p.buffer_block_decs.insert(ins_w[1]);
                    }
                    _ => {}
                },
                OP_GROUP_DECORATE if len >= 2 => {
                    group_dec_insns.push(idx);
                }
                OP_TYPE_BOOL => {
                    if len != 2 {
                        return None;
                    }
                    p.bool_types.insert(ins_w[1]);
                }
                OP_TYPE_INT => {
                    if len != 4 {
                        return None;
                    }
                    p.int_types.insert(ins_w[1]);
                }
                OP_TYPE_ARRAY => {
                    if len != 4 {
                        return None;
                    }
                    p.array_elems.insert(ins_w[1], ins_w[2]);
                }
                OP_TYPE_RUNTIME_ARRAY => {
                    if len != 3 {
                        return None;
                    }
                    p.array_elems.insert(ins_w[1], ins_w[2]);
                }
                OP_TYPE_STRUCT => {
                    if len < 2 {
                        return None;
                    }
                    p.struct_types.insert(ins_w[1]);
                }
                OP_TYPE_POINTER => {
                    if len != 4 {
                        return None;
                    }
                    p.ptr_types.insert(ins_w[1], (ins_w[2], ins_w[3]));
                }
                OP_CONSTANT_FALSE => {
                    if len != 3 {
                        return None;
                    }
                    p.const_false.entry(ins_w[1]).or_insert(ins_w[2]);
                }
                OP_CONSTANT => {
                    if len < 4 {
                        return None;
                    }
                    if p.int_types.contains(&ins_w[1]) && ins_w[3..].iter().all(|&v| v == 0) {
                        p.zero_consts.insert(ins_w[2], ins_w[1]);
                    }
                }
                OP_CONSTANT_NULL => {
                    if len != 3 {
                        return None;
                    }
                    if p.int_types.contains(&ins_w[1]) {
                        p.zero_consts.insert(ins_w[2], ins_w[1]);
                    }
                }
                OP_VARIABLE => {
                    if !(4..=5).contains(&len) {
                        return None;
                    }
                    let sc = ins_w[3];
                    p.vars.insert(
                        ins_w[2],
                        VarInfo {
                            storage: sc,
                            ptr_type: ins_w[1],
                            has_init: len == 5,
                            func: cur_func,
                        },
                    );
                    if cur_func == 0 && sc == SC_INPUT && helper_decs.contains(&ins_w[2]) {
                        p.helper_vars.insert(ins_w[2]);
                    }
                }
                OP_FUNCTION => {
                    if len != 5 || cur_func != 0 {
                        return None;
                    }
                    cur_func = ins_w[2];
                }
                OP_FUNCTION_END => {
                    if len != 1 || cur_func == 0 {
                        return None;
                    }
                    if let Some((lbl, start)) = cur_block.take() {
                        p.blocks.insert(
                            lbl,
                            Block {
                                func: cur_func,
                                start,
                                end: idx,
                            },
                        );
                    }
                    cur_func = 0;
                }
                OP_FUNCTION_CALL => {
                    if len < 4 || cur_func == 0 {
                        return None;
                    }
                    called_funcs.insert(ins_w[3]);
                }
                OP_LABEL => {
                    if len != 2 || cur_func == 0 {
                        return None;
                    }
                    if let Some((lbl, start)) = cur_block.take() {
                        p.blocks.insert(
                            lbl,
                            Block {
                                func: cur_func,
                                start,
                                end: idx,
                            },
                        );
                    }
                    if p.blocks.contains_key(&ins_w[1]) {
                        return None;
                    }
                    p.func_has_body.insert(cur_func);
                    cur_block = Some((ins_w[1], idx));
                }
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT
                    if len >= 5 && ins_w[4] == GROUP_OP_EXCLUSIVE_SCAN =>
                {
                    if len != 6 || cur_func == 0 {
                        return None;
                    }
                    p.elections.push(idx);
                }
                OP_LOAD if len >= 4 && p.helper_vars.contains(&ins_w[3]) => {
                    if cur_func == 0 {
                        return None;
                    }
                    p.helper_loads.push(idx);
                }
                _ => {}
            }

            let func_for_insn = if op == OP_FUNCTION_END { 0 } else { cur_func };
            let block_for_insn = cur_block.map_or(0, |(lbl, _)| lbl);
            p.insns.push(Insn {
                op,
                at,
                len,
                func: func_for_insn,
                block: block_for_insn,
                res_id,
            });
            for_each_use(op, ins_w, ops_from, |id| {
                let list = p.uses.entry(id).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            });
            at += len;
        }
        for &gd_idx in &group_dec_insns {
            let gdw = p.insn_words(gd_idx);
            let grp = gdw[1];
            if p.block_decs.contains(&grp) {
                p.block_decs.extend(&gdw[2..]);
            }
            if p.buffer_block_decs.contains(&grp) {
                p.buffer_block_decs.extend(&gdw[2..]);
            }
        }
        let entry_func = entry_func?;
        if cur_func != 0
            || p.helper_vars.is_empty()
            || p.helper_loads.is_empty()
            || p.elections.is_empty()
            || called_funcs.contains(&entry_func)
        {
            return None;
        }
        p.entry_func = entry_func;

        for &e_idx in &p.elections {
            if p.insns[e_idx].func != entry_func {
                return None;
            }
        }
        for &hl_idx in &p.helper_loads {
            if p.insns[hl_idx].func != entry_func {
                return None;
            }
        }
        // Every in-function use of a HelperInvocation variable must be a plain OpLoad in entry_func.
        for &hv in &p.helper_vars {
            if let Some(u) = p.uses.get(&hv) {
                for &u_idx in u {
                    if p.insns[u_idx].func == 0 {
                        continue;
                    }
                    let uw = p.insn_words(u_idx);
                    if p.insns[u_idx].func != entry_func
                        || p.insns[u_idx].op != OP_LOAD
                        || uw.len() < 4
                        || uw[3] != hv
                        || mem_access_uses_id(&uw[4..], hv)
                    {
                        return None;
                    }
                }
            }
        }
        Some(p)
    }

    fn insn_words(&self, idx: usize) -> &'a [u32] {
        let i = &self.insns[idx];
        &self.w[i.at..i.at + i.len]
    }

    /// Traces pointer `id` through access chains and `OpCopyObject` and returns its base
    /// `OpVariable` accessible from `func`, if any.
    fn base_var(
        &self,
        mut id: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Result<Option<u32>, BudgetExhausted> {
        for _ in 0..MAX_PTR_STEPS {
            budget.take_res()?;
            if let Some(v) = self.vars.get(&id) {
                let in_scope = if v.storage == SC_FUNCTION {
                    v.func == func
                } else {
                    v.func == 0
                };
                return Ok(in_scope.then_some(id));
            }
            let Some(&idx) = self.def_of.get(&id) else {
                return Ok(None);
            };
            let ins = &self.insns[idx];
            if ins.func != func {
                return Ok(None);
            }
            let w = self.insn_words(idx);
            match ins.op {
                OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN | OP_COPY_OBJECT if w.len() >= 4 => {
                    id = w[3];
                }
                OP_PTR_ACCESS_CHAIN | OP_IN_BOUNDS_PTR_ACCESS_CHAIN if w.len() >= 5 => {
                    id = w[3];
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Traces pointer `id` through access chains and `OpCopyObject` and returns its base
    /// `Function`-storage `OpVariable` in `func`, if any.
    fn base_function_var(
        &self,
        id: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Result<Option<u32>, BudgetExhausted> {
        let Some(var_id) = self.base_var(id, func, budget)? else {
            return Ok(None);
        };
        Ok(self
            .vars
            .get(&var_id)
            .is_some_and(|v| v.storage == SC_FUNCTION && v.func == func)
            .then_some(var_id))
    }

    /// Whether stores/copies to `var_id` from `func` stay local to this invocation (`Function`,
    /// `Private`, or `Output`).
    fn is_allowed_store_base(&self, var_id: u32, func: u32) -> bool {
        self.vars.get(&var_id).is_some_and(|v| match v.storage {
            SC_FUNCTION => v.func == func,
            SC_PRIVATE | SC_OUTPUT => v.func == 0,
            _ => false,
        })
    }

    /// Whether loads/copies from `var_id` in `func` read only non-writable memory (not
    /// `StorageBuffer`, `BufferBlock` `Uniform`, `Workgroup`, `PhysicalStorageBuffer`, or
    /// `Image`).
    fn is_allowed_load_base(&self, var_id: u32, func: u32, budget: &mut Budget) -> Option<bool> {
        let Some(vi) = self.vars.get(&var_id) else {
            return Some(false);
        };
        match vi.storage {
            SC_FUNCTION => Some(vi.func == func),
            SC_INPUT | SC_OUTPUT | SC_PRIVATE | SC_PUSH_CONSTANT | SC_UNIFORM_CONSTANT => {
                Some(vi.func == 0)
            }
            SC_UNIFORM => {
                if vi.func != 0 {
                    return Some(false);
                }
                let Some(&(ptr_sc, mut ty)) = self.ptr_types.get(&vi.ptr_type) else {
                    return Some(false);
                };
                if ptr_sc != SC_UNIFORM {
                    return Some(false);
                }
                for _ in 0..MAX_PTR_STEPS {
                    budget.take()?;
                    if let Some(&elem) = self.array_elems.get(&ty) {
                        ty = elem;
                    } else {
                        break;
                    }
                }
                Some(
                    self.struct_types.contains(&ty)
                        && self.block_decs.contains(&ty)
                        && !self.buffer_block_decs.contains(&ty),
                )
            }
            _ => Some(false),
        }
    }

    /// If `var_id` is an uninitialised `Function` variable in `func` with exactly one `OpStore`
    /// and only `OpLoad` uses otherwise, returns `Ok(Some(stored_val))`.
    fn single_store_var_value(
        &self,
        var_id: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Result<Option<u32>, BudgetExhausted> {
        let Some(vi) = self.vars.get(&var_id) else {
            return Ok(None);
        };
        if vi.storage != SC_FUNCTION || vi.has_init || vi.func != func {
            return Ok(None);
        }
        let Some(uses) = self.uses.get(&var_id) else {
            return Ok(None);
        };
        let mut stored_val: Option<u32> = None;
        for &u_idx in uses {
            budget.take_res()?;
            let uins = &self.insns[u_idx];
            if uins.func != func {
                return Ok(None);
            }
            let uw = self.insn_words(u_idx);
            match uins.op {
                OP_STORE
                    if uw.len() >= 3
                        && uw[1] == var_id
                        && uw[2] != var_id
                        && !mem_access_uses_id(&uw[3..], var_id) =>
                {
                    if stored_val.is_some() {
                        return Ok(None);
                    }
                    stored_val = Some(uw[2]);
                }
                OP_LOAD
                    if uw.len() >= 4
                        && uw[3] == var_id
                        && !mem_access_uses_id(&uw[4..], var_id) => {}
                _ => return Ok(None),
            }
        }
        Ok(stored_val)
    }

    /// Follows `id` backward through `OpCopyObject` and loads of single-store uninitialised
    /// `Function` variables to check whether it comes from `OpGroupNonUniformBroadcastFirst`.
    fn trace_broadcast_first(
        &self,
        mut id: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Result<Option<u32>, BudgetExhausted> {
        let mut seen = HashSet::new();
        loop {
            budget.take_res()?;
            if !seen.insert(id) {
                return Ok(None);
            }
            let Some(&def_idx) = self.def_of.get(&id) else {
                return Ok(None);
            };
            let ins = &self.insns[def_idx];
            if ins.func != func {
                return Ok(None);
            }
            let w = self.insn_words(def_idx);
            match ins.op {
                OP_GROUP_NON_UNIFORM_BROADCAST_FIRST if w.len() == 5 => {
                    return Ok(Some(w[4]));
                }
                OP_COPY_OBJECT if w.len() == 4 => {
                    id = w[3];
                }
                OP_LOAD if w.len() >= 4 && !mem_access_uses_id(&w[4..], w[3]) => {
                    let Some(stored) = self.single_store_var_value(w[3], func, budget)? else {
                        return Ok(None);
                    };
                    id = stored;
                }
                _ => return Ok(None),
            }
        }
    }

    fn peel_copy_object(&self, mut id: u32, func: u32, budget: &mut Budget) -> Option<u32> {
        let mut seen = HashSet::new();
        loop {
            budget.take()?;
            if !seen.insert(id) {
                return None;
            }
            let Some(&def_idx) = self.def_of.get(&id) else {
                return Some(id);
            };
            let ins = &self.insns[def_idx];
            if ins.op == OP_COPY_OBJECT && ins.func == func {
                let w = self.insn_words(def_idx);
                if w.len() == 4 {
                    id = w[3];
                    continue;
                }
            }
            return Some(id);
        }
    }

    fn same_broadcast_value(&self, a: u32, b: u32, func: u32, budget: &mut Budget) -> Option<bool> {
        let a = self.peel_copy_object(a, func, budget)?;
        let b = self.peel_copy_object(b, func, budget)?;
        if a == b {
            return Some(true);
        }
        let (&a_idx, &b_idx) = match (self.def_of.get(&a), self.def_of.get(&b)) {
            (Some(ai), Some(bi)) => (ai, bi),
            _ => return Some(false),
        };
        let a_ins = &self.insns[a_idx];
        let b_ins = &self.insns[b_idx];
        if a_ins.func != func || b_ins.func != func || a_ins.op != OP_LOAD || b_ins.op != OP_LOAD {
            return Some(false);
        }
        let aw = self.insn_words(a_idx);
        let bw = self.insn_words(b_idx);
        if aw.len() < 4
            || bw.len() < 4
            || aw[3] != bw[3]
            || mem_access_uses_id(&aw[4..], aw[3])
            || mem_access_uses_id(&bw[4..], bw[3])
        {
            return Some(false);
        }
        let var_id = aw[3];
        let Some(vi) = self.vars.get(&var_id) else {
            return Some(false);
        };
        let valid_var = match vi.storage {
            SC_FUNCTION => vi.func == func,
            SC_INPUT | SC_PRIVATE => vi.func == 0,
            _ => false,
        };
        if !valid_var {
            return Some(false);
        }
        if a_ins.block == b_ins.block {
            let (lo, hi) = if a_idx < b_idx {
                (a_idx, b_idx)
            } else {
                (b_idx, a_idx)
            };
            for idx in (lo + 1)..hi {
                budget.take()?;
                let ins = &self.insns[idx];
                let w = self.insn_words(idx);
                match ins.op {
                    OP_STORE | OP_COPY_MEMORY | OP_COPY_MEMORY_SIZED if w.len() >= 3 => {
                        if w[1] == var_id || self.base_var(w[1], func, budget).ok()? == Some(var_id)
                        {
                            return Some(false);
                        }
                    }
                    OP_EXT_INST
                        if w.len() == 7
                            && self.glsl_ext_sets.contains(&w[3])
                            && matches!(w[4], GLSL_MODF | GLSL_FREXP) =>
                    {
                        if w[6] == var_id || self.base_var(w[6], func, budget).ok()? == Some(var_id)
                        {
                            return Some(false);
                        }
                    }
                    OP_FUNCTION_CALL
                        if w.len() >= 4
                            && (vi.storage == SC_PRIVATE || w[4..].contains(&var_id)) =>
                    {
                        return Some(false);
                    }
                    _ => {}
                }
            }
            Some(true)
        } else {
            // Across different blocks the variable may change unless it is read-only Input or
            // has no initialiser and a single OpStore (with only OpLoad uses otherwise) in the
            // entire module.
            let Some(uses) = self.uses.get(&var_id) else {
                return Some(false);
            };
            if vi.storage == SC_INPUT {
                for &u_idx in uses {
                    budget.take()?;
                    let uins = &self.insns[u_idx];
                    if uins.func == 0 {
                        continue;
                    }
                    let uw = self.insn_words(u_idx);
                    if uins.op != OP_LOAD
                        || uw.len() < 4
                        || uw[3] != var_id
                        || mem_access_uses_id(&uw[4..], var_id)
                    {
                        return Some(false);
                    }
                }
                return Some(true);
            }
            if vi.has_init {
                return Some(false);
            }
            let mut store_count = 0usize;
            for &u_idx in uses {
                budget.take()?;
                let uins = &self.insns[u_idx];
                if uins.func == 0 {
                    continue;
                }
                let uw = self.insn_words(u_idx);
                match uins.op {
                    OP_STORE
                        if uw.len() >= 3
                            && uw[1] == var_id
                            && uw[2] != var_id
                            && !mem_access_uses_id(&uw[3..], var_id) =>
                    {
                        store_count += 1;
                        if store_count > 1 {
                            return Some(false);
                        }
                    }
                    OP_LOAD
                        if uw.len() >= 4
                            && uw[3] == var_id
                            && !mem_access_uses_id(&uw[4..], var_id) => {}
                    _ => return Some(false),
                }
            }
            Some(store_count == 1)
        }
    }

    fn check_ballot_predicate(&self, pred_id: u32, func: u32, budget: &mut Budget) -> Option<()> {
        budget.take()?;
        let &def_idx = self.def_of.get(&pred_id)?;
        let ins = &self.insns[def_idx];
        if ins.op != OP_IEQUAL || ins.func != func {
            return None;
        }
        let w = self.insn_words(def_idx);
        if w.len() != 5 || !self.bool_types.contains(&w[1]) {
            return None;
        }
        let lhs = w[3];
        let rhs = w[4];
        let lhs_bf = self.trace_broadcast_first(lhs, func, budget).ok()?;
        let rhs_bf = self.trace_broadcast_first(rhs, func, budget).ok()?;
        let (broadcast_val, other_side) = match (lhs_bf, rhs_bf) {
            (Some(bv), None) => (bv, rhs),
            (None, Some(bv)) => (bv, lhs),
            _ => return None,
        };
        if !self.same_broadcast_value(broadcast_val, other_side, func, budget)? {
            return None;
        }
        Some(())
    }

    fn check_election_ballot(&self, ballot_val: u32, func: u32, budget: &mut Budget) -> Option<()> {
        let mut stack = vec![ballot_val];
        let mut seen = HashSet::new();
        let mut saw_ballot = false;

        while let Some(val_id) = stack.pop() {
            budget.take()?;
            if !seen.insert(val_id) {
                continue;
            }
            let &def_idx = self.def_of.get(&val_id)?;
            let ins = &self.insns[def_idx];
            if ins.func != func {
                return None;
            }
            let w = self.insn_words(def_idx);
            match ins.op {
                OP_GROUP_NON_UNIFORM_BALLOT => {
                    if w.len() != 5 {
                        return None;
                    }
                    self.check_ballot_predicate(w[4], func, budget)?;
                    saw_ballot = true;
                }
                OP_COPY_OBJECT => {
                    if w.len() != 4 {
                        return None;
                    }
                    stack.push(w[3]);
                }
                OP_PHI => {
                    if w.len() < 5 || !(w.len() - 3).is_multiple_of(2) {
                        return None;
                    }
                    for k in (3..w.len()).step_by(2) {
                        stack.push(w[k]);
                    }
                }
                OP_LOAD => {
                    if w.len() < 4 || mem_access_uses_id(&w[4..], w[3]) {
                        return None;
                    }
                    let stored = self.single_store_var_value(w[3], func, budget).ok()??;
                    stack.push(stored);
                }
                _ => return None,
            }
        }
        saw_ballot.then_some(())
    }

    /// Validates all `HelperInvocation` loads: their uses stay in `entry_func` and flow only
    /// through boolean logical ops, `OpCopyObject`, `OpPhi`, and `OpStore`/`OpLoad` of `Function`
    /// variables, terminating at `OpBranchConditional` conditions.
    fn check_helper_loads(&self, budget: &mut Budget) -> Option<u32> {
        let mut bool_ty: Option<u32> = None;
        let mut queue: Vec<u32> = Vec::with_capacity(self.helper_loads.len());
        let mut seen_vals: HashSet<u32> = HashSet::new();
        let mut seen_vars: HashSet<u32> = HashSet::new();

        for &hl_idx in &self.helper_loads {
            budget.take()?;
            if self.insns[hl_idx].func != self.entry_func {
                return None;
            }
            let hw = self.insn_words(hl_idx);
            let ty = hw[1];
            if !self.bool_types.contains(&ty) {
                return None;
            }
            if let Some(prev) = bool_ty {
                if prev != ty {
                    return None;
                }
            } else {
                bool_ty = Some(ty);
            }
            let res_id = hw[2];
            if seen_vals.insert(res_id) {
                queue.push(res_id);
            }
        }
        let bool_ty = bool_ty?;
        let mut saw_branch_cond = false;

        while let Some(val_id) = queue.pop() {
            budget.take()?;
            let Some(uses) = self.uses.get(&val_id) else {
                continue;
            };
            for &u_idx in uses {
                budget.take()?;
                let ins = &self.insns[u_idx];
                if ins.func != self.entry_func {
                    return None;
                }
                let uw = self.insn_words(u_idx);
                match ins.op {
                    OP_BRANCH_CONDITIONAL => {
                        if uw.len() < 4 || uw[1] != val_id || uw[2] == val_id || uw[3] == val_id {
                            return None;
                        }
                        saw_branch_cond = true;
                    }
                    OP_LOGICAL_NOT | OP_COPY_OBJECT => {
                        if uw.len() != 4 || !self.bool_types.contains(&uw[1]) || uw[3] != val_id {
                            return None;
                        }
                        if seen_vals.insert(uw[2]) {
                            queue.push(uw[2]);
                        }
                    }
                    OP_LOGICAL_OR | OP_LOGICAL_AND | OP_LOGICAL_EQUAL | OP_LOGICAL_NOT_EQUAL => {
                        if uw.len() != 5
                            || !self.bool_types.contains(&uw[1])
                            || (uw[3] != val_id && uw[4] != val_id)
                        {
                            return None;
                        }
                        if seen_vals.insert(uw[2]) {
                            queue.push(uw[2]);
                        }
                    }
                    OP_PHI => {
                        if uw.len() < 5
                            || !(uw.len() - 3).is_multiple_of(2)
                            || !self.bool_types.contains(&uw[1])
                        {
                            return None;
                        }
                        let mut in_val_slot = false;
                        for k in (3..uw.len()).step_by(2) {
                            if uw[k] == val_id {
                                in_val_slot = true;
                            }
                            if uw[k + 1] == val_id {
                                return None;
                            }
                        }
                        if !in_val_slot {
                            return None;
                        }
                        if seen_vals.insert(uw[2]) {
                            queue.push(uw[2]);
                        }
                    }
                    OP_STORE => {
                        if uw.len() < 3
                            || uw[2] != val_id
                            || uw[1] == val_id
                            || mem_access_uses_id(&uw[3..], val_id)
                        {
                            return None;
                        }
                        let v = uw[1];
                        let vi = self.vars.get(&v)?;
                        if vi.storage != SC_FUNCTION || vi.func != self.entry_func {
                            return None;
                        }
                        if seen_vars.insert(v)
                            && let Some(v_uses) = self.uses.get(&v)
                        {
                            for &vu_idx in v_uses {
                                budget.take()?;
                                let vins = &self.insns[vu_idx];
                                if vins.func != self.entry_func {
                                    return None;
                                }
                                let vw = self.insn_words(vu_idx);
                                match vins.op {
                                    OP_STORE
                                        if vw.len() >= 3
                                            && vw[1] == v
                                            && vw[2] != v
                                            && !mem_access_uses_id(&vw[3..], v) => {}
                                    OP_LOAD
                                        if vw.len() >= 4
                                            && vw[3] == v
                                            && self.bool_types.contains(&vw[1])
                                            && !mem_access_uses_id(&vw[4..], v) =>
                                    {
                                        if seen_vals.insert(vw[2]) {
                                            queue.push(vw[2]);
                                        }
                                    }
                                    _ => return None,
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
        }
        saw_branch_cond.then_some(bool_ty)
    }

    /// Finds the `OpSelectionMerge` immediately before `branch_idx` in the same block.
    fn selection_merge_before(&self, branch_idx: usize, budget: &mut Budget) -> Option<u32> {
        let func = self.insns[branch_idx].func;
        let mut idx = branch_idx;
        while idx > 0 {
            budget.take()?;
            idx -= 1;
            let ins = &self.insns[idx];
            if ins.func != func {
                return None;
            }
            match ins.op {
                OP_NOP | OP_LINE | OP_NO_LINE => continue,
                OP_SELECTION_MERGE => {
                    let w = self.insn_words(idx);
                    return (w.len() >= 3).then_some(w[1]);
                }
                _ => return None,
            }
        }
        None
    }

    fn is_empty_trampoline(
        &self,
        label: u32,
        merge_label: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Option<bool> {
        let Some(b) = self.blocks.get(&label) else {
            return Some(false);
        };
        if b.func != func {
            return Some(false);
        }
        let mut saw_branch = false;
        for idx in b.start..b.end {
            budget.take()?;
            if saw_branch {
                return Some(false);
            }
            let ins = &self.insns[idx];
            let w = self.insn_words(idx);
            match ins.op {
                OP_LABEL | OP_NOP | OP_LINE | OP_NO_LINE => {}
                OP_BRANCH if w.len() == 2 && w[1] == merge_label => saw_branch = true,
                _ => return Some(false),
            }
        }
        Some(saw_branch)
    }

    /// Checks all blocks reachable from `true_label` without entering `merge_label`, verifies no
    /// non-atomic values or `Function`-variable writes escape the region, and checks that no
    /// reachable merge block contains an `OpPhi`. Returns the instruction indexes of the accepted
    /// idempotent atomics found.
    fn check_guarded_region(
        &self,
        true_label: u32,
        false_label: u32,
        merge_label: u32,
        func: u32,
        budget: &mut Budget,
    ) -> Option<Vec<usize>> {
        let merge_block = self.blocks.get(&merge_label)?;
        if merge_block.func != func {
            return None;
        }
        if true_label == merge_label {
            if false_label != merge_label {
                for idx in merge_block.start..merge_block.end {
                    budget.take()?;
                    if self.insns[idx].op == OP_PHI {
                        return None;
                    }
                }
            }
            return Some(Vec::new());
        }
        enum Step {
            Enter(u32),
            Leave(u32),
        }
        let mut color: HashMap<u32, u8> = HashMap::new();
        let mut stack = vec![Step::Enter(true_label)];
        let mut blocks_visited = 0usize;
        let mut insns_visited = 0usize;
        let mut atomics: Vec<usize> = Vec::new();
        let mut reaches_merge = false;
        let mut region_blocks: HashSet<u32> = HashSet::new();
        let mut region_stores: Vec<(u32, u32)> = Vec::new();

        while let Some(step) = stack.pop() {
            match step {
                Step::Leave(lbl) => {
                    color.insert(lbl, 2);
                }
                Step::Enter(lbl) => match color.get(&lbl).copied() {
                    Some(1) => return None, // cycle
                    Some(_) => continue,
                    None => {
                        blocks_visited += 1;
                        if blocks_visited > MAX_GUARD_BLOCKS {
                            return None;
                        }
                        let b = self.blocks.get(&lbl)?;
                        if b.func != func {
                            return None;
                        }
                        color.insert(lbl, 1);
                        region_blocks.insert(lbl);
                        stack.push(Step::Leave(lbl));

                        let mut has_terminator = false;
                        for idx in b.start..b.end {
                            budget.take()?;
                            insns_visited += 1;
                            if insns_visited > MAX_GUARD_INSNS || has_terminator {
                                return None;
                            }
                            let ins = &self.insns[idx];
                            let w = self.insn_words(idx);
                            match ins.op {
                                op if is_idempotent_atomic(op) => {
                                    if w.len() != 7 {
                                        return None;
                                    }
                                    atomics.push(idx);
                                }
                                OP_STORE => {
                                    if w.len() < 3 {
                                        return None;
                                    }
                                    let base_var =
                                        self.base_function_var(w[1], func, budget).ok()??;
                                    region_stores.push((base_var, w[2]));
                                }
                                OP_EXT_INST => {
                                    if w.len() < 5
                                        || !self.glsl_ext_sets.contains(&w[3])
                                        || matches!(w[4], GLSL_MODF | GLSL_FREXP)
                                    {
                                        return None;
                                    }
                                }
                                OP_BRANCH => {
                                    if w.len() != 2 {
                                        return None;
                                    }
                                    has_terminator = true;
                                    if w[1] == merge_label {
                                        reaches_merge = true;
                                    } else {
                                        stack.push(Step::Enter(w[1]));
                                    }
                                }
                                OP_BRANCH_CONDITIONAL => {
                                    if w.len() < 4 {
                                        return None;
                                    }
                                    has_terminator = true;
                                    if w[3] == merge_label {
                                        reaches_merge = true;
                                    } else {
                                        stack.push(Step::Enter(w[3]));
                                    }
                                    if w[2] == merge_label {
                                        reaches_merge = true;
                                    } else {
                                        stack.push(Step::Enter(w[2]));
                                    }
                                }
                                op if is_allowed_pure_op(op) => {}
                                _ => return None,
                            }
                        }
                        if !has_terminator {
                            return None;
                        }
                    }
                },
            }
        }

        if reaches_merge {
            for idx in merge_block.start..merge_block.end {
                budget.take()?;
                if self.insns[idx].op == OP_PHI {
                    return None;
                }
            }
        }

        let mut checked_dead_vars: HashSet<u32> = HashSet::new();
        for (base_var, stored_val) in region_stores {
            let is_region_atomic = self.def_of.get(&stored_val).is_some_and(|&def_idx| {
                let def_ins = &self.insns[def_idx];
                is_idempotent_atomic(def_ins.op) && region_blocks.contains(&def_ins.block)
            });
            if is_region_atomic || !checked_dead_vars.insert(base_var) {
                continue;
            }
            if let Some(v_uses) = self.uses.get(&base_var) {
                for &u_idx in v_uses {
                    budget.take()?;
                    if !region_blocks.contains(&self.insns[u_idx].block) {
                        return None;
                    }
                }
            }
        }

        for &lbl in &region_blocks {
            let b = self.blocks.get(&lbl)?;
            for idx in b.start..b.end {
                budget.take()?;
                let ins = &self.insns[idx];
                if ins.res_id == 0 || ins.op == OP_LABEL || is_idempotent_atomic(ins.op) {
                    continue;
                }
                if let Some(val_uses) = self.uses.get(&ins.res_id) {
                    for &u_idx in val_uses {
                        budget.take()?;
                        if !region_blocks.contains(&self.insns[u_idx].block) {
                            return None;
                        }
                    }
                }
            }
        }

        Some(atomics)
    }

    /// Validates one `OpGroupNonUniformBallotBitCount ExclusiveScan` instruction and returns the
    /// integer zero constant ID (of `R`'s type) to replace it with and the instruction indexes of
    /// all accepted idempotent atomics in its guarded regions.
    fn match_election(&self, e_idx: usize, budget: &mut Budget) -> Option<(u32, Vec<usize>)> {
        budget.take()?;
        let ew = self.insn_words(e_idx);
        let r_type = ew[1];
        let r_id = ew[2];
        let r_func = self.insns[e_idx].func;
        let ballot_val = ew[5];
        if !self.int_types.contains(&r_type) {
            return None;
        }
        self.check_election_ballot(ballot_val, r_func, budget)?;

        let mut eq_ids: Vec<u32> = Vec::new();
        let mut zero_for_r: Option<u32> = None;
        let mut queue = vec![r_id];
        let mut seen_vals = HashSet::from([r_id]);
        let mut seen_vars = HashSet::new();

        while let Some(val_id) = queue.pop() {
            budget.take()?;
            if seen_vals.len() > MAX_VALUE_CHAIN {
                return None;
            }
            let Some(uses) = self.uses.get(&val_id) else {
                continue;
            };
            for &u_idx in uses {
                budget.take()?;
                let ins = &self.insns[u_idx];
                if ins.func != r_func {
                    return None;
                }
                let uw = self.insn_words(u_idx);
                match ins.op {
                    OP_IEQUAL => {
                        if uw.len() != 5 || !self.bool_types.contains(&uw[1]) {
                            return None;
                        }
                        let other = if uw[3] == val_id && uw[4] != val_id {
                            uw[4]
                        } else if uw[4] == val_id && uw[3] != val_id {
                            uw[3]
                        } else {
                            return None;
                        };
                        let &const_ty = self.zero_consts.get(&other)?;
                        if const_ty == r_type {
                            zero_for_r.get_or_insert(other);
                        }
                        eq_ids.push(uw[2]);
                    }
                    OP_STORE => {
                        if uw.len() < 3
                            || uw[2] != val_id
                            || uw[1] == val_id
                            || mem_access_uses_id(&uw[3..], val_id)
                        {
                            return None;
                        }
                        let v = uw[1];
                        let vi = self.vars.get(&v)?;
                        if vi.storage != SC_FUNCTION || vi.has_init || vi.func != r_func {
                            return None;
                        }
                        if !seen_vars.insert(v) {
                            return None;
                        }
                        let v_uses = self.uses.get(&v)?;
                        let mut store_count = 0usize;
                        for &vu_idx in v_uses {
                            budget.take()?;
                            let vins = &self.insns[vu_idx];
                            if vins.func != r_func {
                                return None;
                            }
                            let vw = self.insn_words(vu_idx);
                            if vu_idx == u_idx {
                                store_count += 1;
                                if mem_access_uses_id(&vw[3..], v) {
                                    return None;
                                }
                            } else if vins.op == OP_LOAD
                                && vw.len() >= 4
                                && vw[3] == v
                                && vw[1] == r_type
                                && !mem_access_uses_id(&vw[4..], v)
                            {
                                let load_id = vw[2];
                                if seen_vals.insert(load_id) {
                                    queue.push(load_id);
                                }
                            } else {
                                return None;
                            }
                        }
                        if store_count != 1 {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
        }

        let zero_id = zero_for_r?;
        let mut region_atomics: Vec<usize> = Vec::new();
        for &eq_id in &eq_ids {
            let Some(b_uses) = self.uses.get(&eq_id) else {
                continue;
            };
            for &bu_idx in b_uses {
                budget.take()?;
                let bins = &self.insns[bu_idx];
                let bw = self.insn_words(bu_idx);
                if bins.op != OP_BRANCH_CONDITIONAL
                    || bins.func != r_func
                    || bw.len() < 4
                    || bw[1] != eq_id
                    || bw[2] == eq_id
                    || bw[3] == eq_id
                {
                    return None;
                }
                let merge_label = self.selection_merge_before(bu_idx, budget)?;
                let true_label = bw[2];
                let false_label = bw[3];
                if false_label != merge_label
                    && !self.is_empty_trampoline(false_label, merge_label, r_func, budget)?
                {
                    return None;
                }
                region_atomics.extend(self.check_guarded_region(
                    true_label,
                    false_label,
                    merge_label,
                    r_func,
                    budget,
                )?);
            }
        }
        if region_atomics.is_empty() {
            return None;
        }
        Some((zero_id, region_atomics))
    }

    /// Whole-module audit run before any rewrite. Checks every instruction of every function
    /// against an allow list of side-effect-free ops, the accepted region atomics, allowed
    /// subgroup ops, and non-writable memory loads, then verifies that no region-atomic result
    /// taints control flow, atomics, access-chain indexes, subgroup ops, calls, or return values.
    fn check_whole_module(
        &self,
        accepted_atomics: &HashSet<usize>,
        budget: &mut Budget,
    ) -> Option<()> {
        let mut atomic_seeds: Vec<u32> = Vec::with_capacity(accepted_atomics.len());
        for (idx, ins) in self.insns.iter().enumerate() {
            budget.take()?;
            let w = self.insn_words(idx);
            if ins.func == 0 {
                match ins.op {
                    OP_VARIABLE => {
                        if w.len() < 4 || w[3] == SC_FUNCTION {
                            return None;
                        }
                    }
                    OP_EXT_INST => {
                        if w.len() < 5 || !self.non_semantic_ext_sets.contains(&w[3]) {
                            return None;
                        }
                    }
                    op if is_allowed_module_scope_op(op) => {}
                    _ => return None,
                }
                continue;
            }
            match ins.op {
                op if is_idempotent_atomic(op) => {
                    if w.len() != 7 || !accepted_atomics.contains(&idx) {
                        return None;
                    }
                    if ins.res_id != 0 {
                        atomic_seeds.push(ins.res_id);
                    }
                }
                OP_VARIABLE => {
                    if w.len() < 4 || w[3] != SC_FUNCTION {
                        return None;
                    }
                }
                OP_LOAD => {
                    if w.len() < 4 {
                        return None;
                    }
                    let base = self.base_var(w[3], ins.func, budget).ok()??;
                    if !self.is_allowed_load_base(base, ins.func, budget)? {
                        return None;
                    }
                }
                OP_STORE => {
                    if w.len() < 3 {
                        return None;
                    }
                    let base = self.base_var(w[1], ins.func, budget).ok()??;
                    if !self.is_allowed_store_base(base, ins.func) {
                        return None;
                    }
                }
                OP_COPY_MEMORY => {
                    if w.len() < 3 {
                        return None;
                    }
                    let dst = self.base_var(w[1], ins.func, budget).ok()??;
                    if !self.is_allowed_store_base(dst, ins.func) {
                        return None;
                    }
                    let src = self.base_var(w[2], ins.func, budget).ok()??;
                    if !self.is_allowed_load_base(src, ins.func, budget)? {
                        return None;
                    }
                }
                OP_COPY_MEMORY_SIZED => {
                    if w.len() < 4 {
                        return None;
                    }
                    let dst = self.base_var(w[1], ins.func, budget).ok()??;
                    if !self.is_allowed_store_base(dst, ins.func) {
                        return None;
                    }
                    let src = self.base_var(w[2], ins.func, budget).ok()??;
                    if !self.is_allowed_load_base(src, ins.func, budget)? {
                        return None;
                    }
                }
                OP_FUNCTION_CALL => {
                    if w.len() < 4 || !self.func_has_body.contains(&w[3]) {
                        return None;
                    }
                }
                OP_EXT_INST => {
                    if w.len() < 5 {
                        return None;
                    }
                    if self.non_semantic_ext_sets.contains(&w[3]) {
                        // NonSemantic.* instructions carry no runtime semantics.
                    } else if self.glsl_ext_sets.contains(&w[3]) {
                        match w[4] {
                            GLSL_MODF | GLSL_FREXP => {
                                if w.len() != 7 {
                                    return None;
                                }
                                let dst = self.base_var(w[6], ins.func, budget).ok()??;
                                if !self.is_allowed_store_base(dst, ins.func) {
                                    return None;
                                }
                            }
                            GLSL_INTERPOLATE_AT_CENTROID..=GLSL_INTERPOLATE_AT_OFFSET => {
                                if w.len() < 6 {
                                    return None;
                                }
                                let src = self.base_var(w[5], ins.func, budget).ok()??;
                                if !self.is_allowed_load_base(src, ins.func, budget)? {
                                    return None;
                                }
                            }
                            1..=GLSL_MAX_OP => {}
                            _ => return None,
                        }
                    } else {
                        return None;
                    }
                }
                OP_GROUP_NON_UNIFORM_BROADCAST_FIRST | OP_GROUP_NON_UNIFORM_BALLOT => {
                    if w.len() != 5 {
                        return None;
                    }
                }
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT => {
                    if w.len() != 6
                        || w[4] != GROUP_OP_EXCLUSIVE_SCAN
                        || self.elections.binary_search(&idx).is_err()
                    {
                        return None;
                    }
                }
                OP_GROUP_NON_UNIFORM_BITWISE_OR => {
                    if w.len() != 6 || w[4] != GROUP_OP_REDUCE {
                        return None;
                    }
                }
                op if is_allowed_whole_module_pure_op(op) => {}
                _ => return None,
            }
        }

        // Forward taint closure from all region-atomic results through values and local/output
        // variables (flow-insensitive). Output variables are tracked so a store followed by a
        // later load from the same Output variable cannot launder taint into a sink.
        enum TaintItem {
            Val(u32),
            Ptr(u32),
        }
        let mut tainted_vals: HashSet<u32> = HashSet::new();
        let mut tainted_ptrs: HashSet<u32> = HashSet::new();
        let mut worklist: Vec<TaintItem> = Vec::with_capacity(atomic_seeds.len());

        for seed in atomic_seeds {
            budget.take()?;
            if tainted_vals.insert(seed) {
                worklist.push(TaintItem::Val(seed));
            }
        }

        while let Some(item) = worklist.pop() {
            budget.take()?;
            match item {
                TaintItem::Val(val_id) => {
                    let Some(uses) = self.uses.get(&val_id) else {
                        continue;
                    };
                    for &u_idx in uses {
                        budget.take()?;
                        let uins = &self.insns[u_idx];
                        if uins.func == 0 {
                            continue;
                        }
                        let uw = self.insn_words(u_idx);
                        let uflags = op_flags(uins.op).unwrap_or(0);
                        if uflags & F_ATOMIC != 0 || is_idempotent_atomic(uins.op) {
                            return None;
                        }
                        match uins.op {
                            OP_BRANCH_CONDITIONAL => {
                                if uw.len() < 4 || uw[1] == val_id {
                                    return None;
                                }
                            }
                            OP_SWITCH => {
                                if uw.len() < 3 || uw[1] == val_id {
                                    return None;
                                }
                            }
                            OP_ACCESS_CHAIN
                            | OP_IN_BOUNDS_ACCESS_CHAIN
                            | OP_PTR_ACCESS_CHAIN
                            | OP_IN_BOUNDS_PTR_ACCESS_CHAIN => {
                                if uw.len() < 4 || uw[4..].contains(&val_id) {
                                    return None;
                                }
                                if uins.res_id != 0 && tainted_vals.insert(uins.res_id) {
                                    worklist.push(TaintItem::Val(uins.res_id));
                                }
                            }
                            333..=366 | OP_FUNCTION_CALL | OP_RETURN_VALUE => {
                                return None;
                            }
                            OP_STORE => {
                                if uw.len() < 3
                                    || uw[1] == val_id
                                    || mem_access_uses_id(&uw[3..], val_id)
                                {
                                    return None;
                                }
                                if uw[2] == val_id {
                                    let base = self.base_var(uw[1], uins.func, budget).ok()??;
                                    if tainted_ptrs.insert(base) {
                                        worklist.push(TaintItem::Ptr(base));
                                    }
                                }
                            }
                            OP_COPY_MEMORY | OP_COPY_MEMORY_SIZED => {
                                if uw.len() < 3 {
                                    return None;
                                }
                                let dst = self.base_var(uw[1], uins.func, budget).ok()??;
                                if tainted_ptrs.insert(dst) {
                                    worklist.push(TaintItem::Ptr(dst));
                                }
                            }
                            OP_EXT_INST
                                if uw.len() == 7
                                    && self.glsl_ext_sets.contains(&uw[3])
                                    && matches!(uw[4], GLSL_MODF | GLSL_FREXP) =>
                            {
                                if uw[6] == val_id {
                                    return None;
                                }
                                if uins.res_id != 0 && tainted_vals.insert(uins.res_id) {
                                    worklist.push(TaintItem::Val(uins.res_id));
                                }
                                let dst = self.base_var(uw[6], uins.func, budget).ok()??;
                                if tainted_ptrs.insert(dst) {
                                    worklist.push(TaintItem::Ptr(dst));
                                }
                            }
                            _ => {
                                if uins.res_id != 0 && tainted_vals.insert(uins.res_id) {
                                    worklist.push(TaintItem::Val(uins.res_id));
                                }
                            }
                        }
                    }
                }
                TaintItem::Ptr(ptr_id) => {
                    let Some(uses) = self.uses.get(&ptr_id) else {
                        continue;
                    };
                    for &u_idx in uses {
                        budget.take()?;
                        let uins = &self.insns[u_idx];
                        if uins.func == 0 {
                            continue;
                        }
                        let uw = self.insn_words(u_idx);
                        match uins.op {
                            OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN | OP_COPY_OBJECT
                                if uw.len() >= 4 && uw[3] == ptr_id =>
                            {
                                if tainted_ptrs.insert(uw[2]) {
                                    worklist.push(TaintItem::Ptr(uw[2]));
                                }
                            }
                            OP_PTR_ACCESS_CHAIN | OP_IN_BOUNDS_PTR_ACCESS_CHAIN
                                if uw.len() >= 5 && uw[3] == ptr_id =>
                            {
                                if tainted_ptrs.insert(uw[2]) {
                                    worklist.push(TaintItem::Ptr(uw[2]));
                                }
                            }
                            OP_LOAD
                                if uw.len() >= 4
                                    && uw[3] == ptr_id
                                    && !mem_access_uses_id(&uw[4..], ptr_id) =>
                            {
                                if tainted_vals.insert(uw[2]) {
                                    worklist.push(TaintItem::Val(uw[2]));
                                }
                            }
                            OP_COPY_MEMORY | OP_COPY_MEMORY_SIZED => {
                                let mem_from = if uins.op == OP_COPY_MEMORY { 3 } else { 4 };
                                if uw.len() < mem_from
                                    || mem_access_uses_id(&uw[mem_from..], ptr_id)
                                {
                                    return None;
                                }
                                if uw[2] == ptr_id {
                                    let dst = self.base_var(uw[1], uins.func, budget).ok()??;
                                    if tainted_ptrs.insert(dst) {
                                        worklist.push(TaintItem::Ptr(dst));
                                    }
                                } else if uw[1] != ptr_id {
                                    return None;
                                }
                            }
                            OP_STORE
                                if uw.len() >= 3
                                    && uw[1] == ptr_id
                                    && uw[2] != ptr_id
                                    && !mem_access_uses_id(&uw[3..], ptr_id) => {}
                            OP_EXT_INST
                                if uw.len() == 7
                                    && self.glsl_ext_sets.contains(&uw[3])
                                    && matches!(uw[4], GLSL_MODF | GLSL_FREXP)
                                    && uw[6] == ptr_id => {}
                            OP_EXT_INST
                                if uw.len() >= 5 && self.non_semantic_ext_sets.contains(&uw[3]) => {
                            }
                            OP_LIFETIME_START | OP_LIFETIME_STOP | OP_LINE | OP_NO_LINE => {}
                            _ => return None,
                        }
                    }
                }
            }
        }
        Some(())
    }
}

/// Rewrites a fragment shader that elects one writer per subgroup via
/// `OpGroupNonUniformBallotBitCount ExclusiveScan` and `BuiltIn HelperInvocation` so every
/// invocation runs the guarded idempotent atomic writes. Returns `None` to leave the module alone.
pub fn rewrite(words: &[u32]) -> Option<Vec<u32>> {
    let first_func_at = quick_match(words)?;
    let p = Parsed::parse(words, first_func_at)?;
    let mut budget = Budget::new();

    let bool_ty = p.check_helper_loads(&mut budget)?;

    let mut accepted_atomics: HashSet<usize> = HashSet::new();
    let mut election_rewrites: Vec<(usize, u32, u32, u32)> = Vec::with_capacity(p.elections.len());
    for &e_idx in &p.elections {
        let (zero_id, atomics) = p.match_election(e_idx, &mut budget)?;
        accepted_atomics.extend(atomics);
        let ew = p.insn_words(e_idx);
        election_rewrites.push((e_idx, ew[1], ew[2], zero_id));
    }

    p.check_whole_module(&accepted_atomics, &mut budget)?;

    let (false_id, insert_false) = match p.const_false.get(&bool_ty) {
        Some(&existing) => (existing, None),
        None => {
            let new_bound = p.old_bound.checked_add(1)?;
            if new_bound > MAX_OLD_BOUND {
                return None;
            }
            (p.old_bound, Some((bool_ty, p.old_bound, new_bound)))
        }
    };

    let mut out = words.to_vec();
    for (e_idx, r_type, r_id, zero_id) in election_rewrites {
        let at = p.insns[e_idx].at;
        out[at] = insn_word(4, OP_COPY_OBJECT);
        out[at + 1] = r_type;
        out[at + 2] = r_id;
        out[at + 3] = zero_id;
        out[at + 4] = NOP_WORD;
        out[at + 5] = NOP_WORD;
    }
    for &hl_idx in &p.helper_loads {
        let ins = &p.insns[hl_idx];
        let bt = out[ins.at + 1];
        let res = out[ins.at + 2];
        out[ins.at] = insn_word(4, OP_COPY_OBJECT);
        out[ins.at + 1] = bt;
        out[ins.at + 2] = res;
        out[ins.at + 3] = false_id;
        for slot in &mut out[ins.at + 4..ins.at + ins.len] {
            *slot = NOP_WORD;
        }
    }
    if let Some((bt, fid, new_bound)) = insert_false {
        out[3] = new_bound;
        out.splice(
            p.first_func_at..p.first_func_at,
            [insn_word(3, OP_CONSTANT_FALSE), bt, fid],
        );
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const OP_TYPE_FUNCTION: u16 = 33;
    const OP_CONSTANT_TRUE: u16 = 41;
    const OP_CONSTANT_COMPOSITE: u16 = 44;
    const OP_SPEC_CONSTANT_TRUE: u16 = 48;
    const OP_COMPOSITE_CONSTRUCT: u16 = 80;
    const OP_CONVERT_U_TO_F: u16 = 112;
    const OP_IADD: u16 = 128;
    const OP_SELECT: u16 = 169;
    const OP_INOT_EQUAL: u16 = 171;
    const OP_ATOMIC_IADD: u16 = 234;
    const OP_GROUP_NON_UNIFORM_ELECT: u16 = 333;
    const OP_GROUP_NON_UNIFORM_IADD: u16 = 349;

    const DEC_LOCATION: u32 = 30;
    const GROUP_OP_INCLUSIVE_SCAN: u32 = 1;
    const MODEL_GL_COMPUTE: u32 = 5;
    const SC_STORAGE_BUFFER: u32 = 12;

    struct Asm {
        next_id: u32,
        body: Vec<u32>,
    }

    impl Asm {
        fn new() -> Self {
            Self {
                next_id: 1,
                body: Vec::new(),
            }
        }

        fn id(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn pos(&self) -> usize {
            HEADER_WORDS + self.body.len()
        }

        fn op(&mut self, opcode: u16, operands: &[u32]) {
            self.body.push(insn_word(1 + operands.len(), opcode));
            self.body.extend_from_slice(operands);
        }

        fn str_words(s: &[u8]) -> Vec<u32> {
            let mut bytes = s.to_vec();
            bytes.push(0);
            while !bytes.len().is_multiple_of(4) {
                bytes.push(0);
            }
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect()
        }

        fn entry_point(&mut self, model: u32, func: u32, name: &[u8], iface: &[u32]) {
            let mut ops = vec![model, func];
            ops.extend(Self::str_words(name));
            ops.extend_from_slice(iface);
            self.op(OP_ENTRY_POINT, &ops);
        }

        fn ext_inst_import(&mut self, name: &[u8]) -> u32 {
            let id = self.id();
            let mut ops = vec![id];
            ops.extend(Self::str_words(name));
            self.op(OP_EXT_INST_IMPORT, &ops);
            id
        }

        fn name(&mut self, target: u32, s: &[u8]) {
            let mut ops = vec![target];
            ops.extend(Self::str_words(s));
            self.op(OP_NAME, &ops);
        }

        fn finish(self) -> Vec<u32> {
            let mut out = Vec::with_capacity(HEADER_WORDS + self.body.len());
            out.extend_from_slice(&[MAGIC, 0x0001_0300, 0, self.next_id, 0]);
            out.extend(self.body);
            out
        }
    }

    struct Built {
        words: Vec<u32>,
        bool_ty: u32,
        uint_ty: u32,
        zero_id: u32,
        r_id: u32,
        r_at: usize,
        helper_loads: Vec<(usize, usize, u32)>,
        first_func_at: usize,
    }

    #[derive(Clone, Copy)]
    enum BallotMode {
        /// Godot shape: `BroadcastFirst(key) == key` (via Function vars when `use_func_var`).
        Valid,
        /// `OpGroupNonUniformBallot` with `OpConstantTrue` predicate.
        ConstTruePred,
        /// `OpIEqual` with `BroadcastFirst` on both sides.
        BothBroadcastFirst,
        /// `OpIEqual` comparing `BroadcastFirst(key)` against a different value.
        WrongKey,
        /// `BroadcastFirst` stored into a `Function` variable with two stores.
        TwoStoresBroadcastVar,
        /// Ballot stored into a `Function` variable with two stores.
        TwoStoresBallotVar,
        /// Ballot stored into a `Function` variable with an initializer.
        InitBallotVar,
        /// Election value comes from `OpConstantComposite` instead of `OpGroupNonUniformBallot`.
        ConstCompositeBallot,
        /// Election value comes through `OpCopyObject` and `OpPhi` of two valid ballots.
        PhiAndCopy,
    }

    #[derive(Clone, Copy)]
    struct Opts {
        use_func_var: bool,
        godot_4_7_short_circuit: bool,
        model: u32,
        include_helper: bool,
        load_helper: bool,
        existing_false: bool,
        use_const_null: bool,
        reverse_eq: bool,
        compare_with_one: bool,
        two_stores_to_v: bool,
        v_has_init: bool,
        r_as_index: bool,
        r_in_phi: bool,
        guard_atomic: u16,
        guard_image_write: bool,
        guard_loop: bool,
        guard_no_merge: bool,
        guard_func_call: bool,
        guard_non_uniform: bool,
        guard_else_store: bool,
        second_bad_election: bool,
        ballot_mode: BallotMode,
        merge_phi: bool,
        empty_guard_with_merge_phi: bool,
        guard_var_load_outside: bool,
        guard_var_copymem_outside: bool,
        guard_val_used_outside: bool,
        guard_atomic_used_outside: bool,
        helper_in_select: bool,
        helper_var_copymem: bool,
        helper_all_logical_ops: bool,
        second_entry_point: bool,
        call_entry_func: bool,
        helper_load_in_other_func: bool,
        extra_guards: usize,
        guard_nops: usize,
        merge_before_nops: usize,
        trampoline_nops: usize,
        in_func_const_zero: bool,
        in_func_const_false: bool,
        in_func_type_int: bool,
        shape_a_extra_elect_add: bool,
        shape_b_old_sentinel_atomic_add: bool,
        shape_c_guard_loaded_operand: bool,
        shape_c_second_atomic_uses_old: bool,
        outside_image_write: bool,
        outside_ssbo_store: bool,
        outside_idempotent_atomic: bool,
        tainted_branch_cond: bool,
        outside_ssbo_load: bool,
        outside_buffer_block_load: bool,
        outside_undecorated_uniform_load: bool,
        bad_subgroup_or_scan: bool,
        cross_block_key: bool,
        cross_block_changed_key: bool,
        aux_to_output: bool,
        read_uniform_block: bool,
        read_uniform_block_array: bool,
    }

    impl Default for Opts {
        fn default() -> Self {
            Self {
                use_func_var: true,
                godot_4_7_short_circuit: false,
                model: MODEL_FRAGMENT,
                include_helper: true,
                load_helper: true,
                existing_false: false,
                use_const_null: false,
                reverse_eq: false,
                compare_with_one: false,
                two_stores_to_v: false,
                v_has_init: false,
                r_as_index: false,
                r_in_phi: false,
                guard_atomic: OP_ATOMIC_OR,
                guard_image_write: false,
                guard_loop: false,
                guard_no_merge: false,
                guard_func_call: false,
                guard_non_uniform: false,
                guard_else_store: false,
                second_bad_election: false,
                ballot_mode: BallotMode::Valid,
                merge_phi: false,
                empty_guard_with_merge_phi: false,
                guard_var_load_outside: false,
                guard_var_copymem_outside: false,
                guard_val_used_outside: false,
                guard_atomic_used_outside: false,
                helper_in_select: false,
                helper_var_copymem: false,
                helper_all_logical_ops: false,
                second_entry_point: false,
                call_entry_func: false,
                helper_load_in_other_func: false,
                extra_guards: 0,
                guard_nops: 0,
                merge_before_nops: 0,
                trampoline_nops: 0,
                in_func_const_zero: false,
                in_func_const_false: false,
                in_func_type_int: false,
                shape_a_extra_elect_add: false,
                shape_b_old_sentinel_atomic_add: false,
                shape_c_guard_loaded_operand: false,
                shape_c_second_atomic_uses_old: false,
                outside_image_write: false,
                outside_ssbo_store: false,
                outside_idempotent_atomic: false,
                tainted_branch_cond: false,
                outside_ssbo_load: false,
                outside_buffer_block_load: false,
                outside_undecorated_uniform_load: false,
                bad_subgroup_or_scan: false,
                cross_block_key: false,
                cross_block_changed_key: false,
                aux_to_output: false,
                read_uniform_block: false,
                read_uniform_block_array: false,
            }
        }
    }

    fn build(opts: Opts) -> Built {
        let mut a = Asm::new();
        a.op(OP_CAPABILITY, &[1]); // Shader
        a.op(OP_CAPABILITY, &[64]); // GroupNonUniformBallot
        let glsl = a.ext_inst_import(b"GLSL.std.450");
        a.op(OP_MEMORY_MODEL, &[0, 1]); // Logical, GLSL450

        let main_fn = a.id();
        let other_entry_fn = a.id();
        let helper_var = a.id();
        let frag_color_var = a.id();
        let mut iface = Vec::new();
        if opts.include_helper {
            iface.push(helper_var);
        }
        if opts.aux_to_output {
            iface.push(frag_color_var);
        }
        a.entry_point(opts.model, main_fn, b"main", &iface);
        if opts.second_entry_point {
            a.entry_point(MODEL_FRAGMENT, other_entry_fn, b"main2", &[]);
        }

        let r_id = a.id();
        let idx_var = a.id();
        let ubo_struct_ty = a.id();
        a.name(r_id, b"elected_idx");
        if opts.use_func_var {
            a.name(idx_var, b"idx");
        }
        if opts.include_helper {
            a.op(
                OP_DECORATE,
                &[helper_var, DEC_BUILT_IN, BI_HELPER_INVOCATION],
            );
        }
        if opts.aux_to_output {
            a.op(OP_DECORATE, &[frag_color_var, DEC_LOCATION, 0]);
        }
        let need_uniform = opts.read_uniform_block
            || opts.read_uniform_block_array
            || opts.outside_buffer_block_load
            || opts.outside_undecorated_uniform_load;
        if opts.read_uniform_block || opts.read_uniform_block_array {
            a.op(OP_DECORATE, &[ubo_struct_ty, DEC_BLOCK]);
        }
        if opts.outside_buffer_block_load {
            a.op(OP_DECORATE, &[ubo_struct_ty, DEC_BUFFER_BLOCK]);
        }
        a.op(OP_DECORATE, &[r_id, 0]); // RelaxedPrecision on R (ignored annotation)

        let void_ty = a.id();
        a.op(OP_TYPE_VOID, &[void_ty]);
        let fn_ty = a.id();
        a.op(OP_TYPE_FUNCTION, &[fn_ty, void_ty]);
        let bool_ty = a.id();
        a.op(OP_TYPE_BOOL, &[bool_ty]);
        let uint_ty = a.id();
        a.op(OP_TYPE_INT, &[uint_ty, 32, 0]);
        let uvec4_ty = a.id();
        a.op(OP_TYPE_VECTOR, &[uvec4_ty, uint_ty, 4]);
        let float_ty = a.id();
        let vec4_ty = a.id();
        let ptr_out_vec4 = a.id();
        if opts.aux_to_output {
            a.op(OP_TYPE_FLOAT, &[float_ty, 32]);
            a.op(OP_TYPE_VECTOR, &[vec4_ty, float_ty, 4]);
            a.op(OP_TYPE_POINTER, &[ptr_out_vec4, SC_OUTPUT, vec4_ty]);
        }
        let ptr_in_bool = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_in_bool, SC_INPUT, bool_ty]);
        let ptr_func_bool = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_func_bool, SC_FUNCTION, bool_ty]);
        let ptr_func_uint = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_func_uint, SC_FUNCTION, uint_ty]);
        let ptr_func_uvec4 = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_func_uvec4, SC_FUNCTION, uvec4_ty]);
        let rt_arr_ty = a.id();
        a.op(OP_TYPE_RUNTIME_ARRAY, &[rt_arr_ty, uint_ty]);
        let buf_struct_ty = a.id();
        a.op(OP_TYPE_STRUCT, &[buf_struct_ty, rt_arr_ty]);
        let ptr_sb_struct = a.id();
        a.op(
            OP_TYPE_POINTER,
            &[ptr_sb_struct, SC_STORAGE_BUFFER, buf_struct_ty],
        );
        let ptr_sb_uint = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_sb_uint, SC_STORAGE_BUFFER, uint_ty]);
        let img_ty = a.id();
        a.op(OP_TYPE_IMAGE, &[img_ty, uint_ty, 1, 0, 0, 0, 2, 0]);
        let ptr_img = a.id();
        a.op(OP_TYPE_POINTER, &[ptr_img, SC_UNIFORM_CONSTANT, img_ty]);

        let zero_id = a.id();
        if !opts.in_func_const_zero {
            if opts.use_const_null {
                a.op(OP_CONSTANT_NULL, &[uint_ty, zero_id]);
            } else {
                a.op(OP_CONSTANT, &[uint_ty, zero_id, 0]);
            }
        }
        let one_id = a.id();
        a.op(OP_CONSTANT, &[uint_ty, one_id, 1]);
        let two_id = a.id();
        a.op(OP_CONSTANT, &[uint_ty, two_id, 2]);
        let all_ones_id = a.id();
        if opts.shape_b_old_sentinel_atomic_add {
            a.op(OP_CONSTANT, &[uint_ty, all_ones_id, u32::MAX]);
        }
        let ptr_u_uint = a.id();
        let ubo_var = a.id();
        if need_uniform {
            a.op(OP_TYPE_STRUCT, &[ubo_struct_ty, uint_ty]);
            a.op(OP_TYPE_POINTER, &[ptr_u_uint, SC_UNIFORM, uint_ty]);
            let ptr_u_root = a.id();
            if opts.read_uniform_block_array {
                let ubo_arr_ty = a.id();
                a.op(OP_TYPE_ARRAY, &[ubo_arr_ty, ubo_struct_ty, two_id]);
                a.op(OP_TYPE_POINTER, &[ptr_u_root, SC_UNIFORM, ubo_arr_ty]);
            } else {
                a.op(OP_TYPE_POINTER, &[ptr_u_root, SC_UNIFORM, ubo_struct_ty]);
            }
            a.op(OP_VARIABLE, &[ptr_u_root, ubo_var, SC_UNIFORM]);
        }
        let scope_subgroup = a.id();
        a.op(OP_CONSTANT, &[uint_ty, scope_subgroup, 3]);
        let scope_device = a.id();
        a.op(OP_CONSTANT, &[uint_ty, scope_device, 1]);
        let sem_none = a.id();
        a.op(OP_CONSTANT, &[uint_ty, sem_none, 0]);
        let const_true = a.id();
        a.op(OP_CONSTANT_TRUE, &[bool_ty, const_true]);
        let sc_use_helper_check = a.id();
        if opts.godot_4_7_short_circuit {
            a.op(OP_SPEC_CONSTANT_TRUE, &[bool_ty, sc_use_helper_check]);
        }
        if opts.existing_false {
            let f_id = a.id();
            a.op(OP_CONSTANT_FALSE, &[bool_ty, f_id]);
        }
        let const_uvec4 = a.id();
        if matches!(
            opts.ballot_mode,
            BallotMode::InitBallotVar | BallotMode::ConstCompositeBallot
        ) {
            a.op(
                OP_CONSTANT_COMPOSITE,
                &[uvec4_ty, const_uvec4, one_id, one_id, one_id, one_id],
            );
        }

        if opts.include_helper {
            a.op(OP_VARIABLE, &[ptr_in_bool, helper_var, SC_INPUT]);
        }
        if opts.aux_to_output {
            a.op(OP_VARIABLE, &[ptr_out_vec4, frag_color_var, SC_OUTPUT]);
        }
        let buf_var = a.id();
        a.op(OP_VARIABLE, &[ptr_sb_struct, buf_var, SC_STORAGE_BUFFER]);
        let img_var = a.id();
        a.op(OP_VARIABLE, &[ptr_img, img_var, SC_UNIFORM_CONSTANT]);

        let first_func_at = a.pos();
        let mut helper_loads = Vec::new();

        // Optional callee for guard_func_call negative test or harmless outside call.
        let dummy_fn = a.id();
        if opts.guard_func_call || opts.helper_all_logical_ops {
            a.op(OP_FUNCTION, &[void_ty, dummy_fn, 0, fn_ty]);
            let l = a.id();
            a.op(OP_LABEL, &[l]);
            a.op(OP_RETURN, &[]);
            a.op(OP_FUNCTION_END, &[]);
        }

        if opts.second_entry_point {
            a.op(OP_FUNCTION, &[void_ty, other_entry_fn, 0, fn_ty]);
            let l = a.id();
            a.op(OP_LABEL, &[l]);
            a.op(OP_RETURN, &[]);
            a.op(OP_FUNCTION_END, &[]);
        }

        if opts.call_entry_func {
            let caller_fn = a.id();
            a.op(OP_FUNCTION, &[void_ty, caller_fn, 0, fn_ty]);
            let l = a.id();
            a.op(OP_LABEL, &[l]);
            let call_res = a.id();
            a.op(OP_FUNCTION_CALL, &[void_ty, call_res, main_fn]);
            a.op(OP_RETURN, &[]);
            a.op(OP_FUNCTION_END, &[]);
        }

        if opts.helper_load_in_other_func {
            let other_fn = a.id();
            a.op(OP_FUNCTION, &[void_ty, other_fn, 0, fn_ty]);
            let l = a.id();
            a.op(OP_LABEL, &[l]);
            let h_other = a.id();
            a.op(OP_LOAD, &[bool_ty, h_other, helper_var]);
            let m_other = a.id();
            a.op(OP_SELECTION_MERGE, &[m_other, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[h_other, m_other, m_other]);
            a.op(OP_LABEL, &[m_other]);
            a.op(OP_RETURN, &[]);
            a.op(OP_FUNCTION_END, &[]);
        }

        a.op(OP_FUNCTION, &[void_ty, main_fn, 0, fn_ty]);
        let entry_lbl = a.id();
        a.op(OP_LABEL, &[entry_lbl]);

        if opts.in_func_const_zero {
            a.op(OP_CONSTANT, &[uint_ty, zero_id, 0]);
        }
        if opts.in_func_const_false {
            let bad_false = a.id();
            a.op(OP_CONSTANT_FALSE, &[bool_ty, bad_false]);
        }
        if opts.in_func_type_int {
            let bad_int = a.id();
            a.op(OP_TYPE_INT, &[bad_int, 32, 0]);
        }

        if opts.use_func_var {
            if opts.v_has_init {
                a.op(OP_VARIABLE, &[ptr_func_uint, idx_var, SC_FUNCTION, zero_id]);
            } else {
                a.op(OP_VARIABLE, &[ptr_func_uint, idx_var, SC_FUNCTION]);
            }
        }
        let key_var = a.id();
        a.op(OP_VARIABLE, &[ptr_func_uint, key_var, SC_FUNCTION]);
        let bf_var = a.id();
        a.op(OP_VARIABLE, &[ptr_func_uint, bf_var, SC_FUNCTION]);
        let ballot_var = a.id();
        if matches!(opts.ballot_mode, BallotMode::InitBallotVar) {
            a.op(
                OP_VARIABLE,
                &[ptr_func_uvec4, ballot_var, SC_FUNCTION, const_uvec4],
            );
        } else {
            a.op(OP_VARIABLE, &[ptr_func_uvec4, ballot_var, SC_FUNCTION]);
        }
        let aux_var = a.id();
        a.op(OP_VARIABLE, &[ptr_func_uint, aux_var, SC_FUNCTION]);
        let scratch_var = a.id();
        a.op(OP_VARIABLE, &[ptr_func_uint, scratch_var, SC_FUNCTION]);
        let scratch_dst = a.id();
        if opts.guard_var_copymem_outside {
            a.op(OP_VARIABLE, &[ptr_func_uint, scratch_dst, SC_FUNCTION]);
        }
        let helper_bool_var = a.id();
        let helper_bool_dst = a.id();
        if opts.helper_all_logical_ops || opts.helper_var_copymem {
            a.op(OP_VARIABLE, &[ptr_func_bool, helper_bool_var, SC_FUNCTION]);
            if opts.helper_var_copymem {
                a.op(OP_VARIABLE, &[ptr_func_bool, helper_bool_dst, SC_FUNCTION]);
            }
        }

        if opts.helper_all_logical_ops {
            let fc = a.id();
            a.op(OP_FUNCTION_CALL, &[void_ty, fc, dummy_fn]);
        }

        let uniform_val = if need_uniform {
            let u_ptr = a.id();
            if opts.read_uniform_block_array {
                a.op(
                    OP_ACCESS_CHAIN,
                    &[ptr_u_uint, u_ptr, ubo_var, zero_id, zero_id],
                );
            } else {
                a.op(OP_ACCESS_CHAIN, &[ptr_u_uint, u_ptr, ubo_var, zero_id]);
            }
            let u_val = a.id();
            a.op(OP_LOAD, &[uint_ty, u_val, u_ptr]);
            u_val
        } else {
            one_id
        };

        if opts.shape_b_old_sentinel_atomic_add {
            a.op(OP_STORE, &[aux_var, all_ones_id]);
        }

        // First helper guard: if (!gl_HelperInvocation) or Godot 4.7 short-circuit
        // if (!sc_use_helper_check || !gl_HelperInvocation)
        let m_outer1 = a.id();
        let t_outer1 = a.id();
        let helper_active = opts.include_helper && opts.load_helper;
        if helper_active {
            let cond1 = if opts.godot_4_7_short_circuit {
                let not_sc = a.id();
                a.op(OP_LOGICAL_NOT, &[bool_ty, not_sc, sc_use_helper_check]);
                let sc_rhs = a.id();
                let sc_merge = a.id();
                a.op(OP_SELECTION_MERGE, &[sc_merge, 0]);
                a.op(OP_BRANCH_CONDITIONAL, &[not_sc, sc_merge, sc_rhs]);
                a.op(OP_LABEL, &[sc_rhs]);
                let h1 = a.id();
                let at = a.pos();
                a.op(OP_LOAD, &[bool_ty, h1, helper_var, 0]);
                helper_loads.push((at, 5, h1));
                let not_h1 = a.id();
                a.op(OP_LOGICAL_NOT, &[bool_ty, not_h1, h1]);
                a.op(OP_BRANCH, &[sc_merge]);
                a.op(OP_LABEL, &[sc_merge]);
                let phi_c = a.id();
                a.op(OP_PHI, &[bool_ty, phi_c, not_sc, entry_lbl, not_h1, sc_rhs]);
                phi_c
            } else {
                let h1 = a.id();
                let at = a.pos();
                // 5-word OpLoad with MemoryAccess None to test NOP padding on rewrite.
                a.op(OP_LOAD, &[bool_ty, h1, helper_var, 0]);
                helper_loads.push((at, 5, h1));
                if opts.helper_in_select {
                    let bad_sel = a.id();
                    a.op(OP_SELECT, &[uint_ty, bad_sel, h1, one_id, zero_id]);
                }
                if opts.helper_var_copymem {
                    a.op(OP_STORE, &[helper_bool_var, h1]);
                    a.op(OP_COPY_MEMORY, &[helper_bool_dst, helper_bool_var]);
                    let l_h = a.id();
                    a.op(OP_LOAD, &[bool_ty, l_h, helper_bool_var]);
                    l_h
                } else if opts.helper_all_logical_ops {
                    let n1 = a.id();
                    a.op(OP_LOGICAL_NOT, &[bool_ty, n1, h1]);
                    let o1 = a.id();
                    a.op(OP_LOGICAL_OR, &[bool_ty, o1, n1, const_true]);
                    let a1 = a.id();
                    a.op(OP_LOGICAL_AND, &[bool_ty, a1, o1, const_true]);
                    let eq_b = a.id();
                    a.op(OP_LOGICAL_EQUAL, &[bool_ty, eq_b, a1, const_true]);
                    let neq_b = a.id();
                    a.op(OP_LOGICAL_NOT_EQUAL, &[bool_ty, neq_b, eq_b, const_true]);
                    let cp_b = a.id();
                    a.op(OP_COPY_OBJECT, &[bool_ty, cp_b, neq_b]);
                    a.op(OP_STORE, &[helper_bool_var, const_true]);
                    a.op(OP_STORE, &[helper_bool_var, cp_b]);
                    let ld_b = a.id();
                    a.op(OP_LOAD, &[bool_ty, ld_b, helper_bool_var]);
                    let p_rhs = a.id();
                    let p_merge = a.id();
                    a.op(OP_SELECTION_MERGE, &[p_merge, 0]);
                    a.op(OP_BRANCH_CONDITIONAL, &[const_true, p_merge, p_rhs]);
                    a.op(OP_LABEL, &[p_rhs]);
                    a.op(OP_BRANCH, &[p_merge]);
                    a.op(OP_LABEL, &[p_merge]);
                    let phi_b = a.id();
                    a.op(
                        OP_PHI,
                        &[bool_ty, phi_b, ld_b, entry_lbl, const_true, p_rhs],
                    );
                    phi_b
                } else {
                    let not_h1 = a.id();
                    a.op(OP_LOGICAL_NOT, &[bool_ty, not_h1, h1]);
                    not_h1
                }
            };
            a.op(OP_SELECTION_MERGE, &[m_outer1, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[cond1, t_outer1, m_outer1]);
            a.op(OP_LABEL, &[t_outer1]);
        }

        // Build ballot according to `opts.ballot_mode`.
        let mut hdr_lbl = if helper_active { t_outer1 } else { entry_lbl };
        let ballot = match opts.ballot_mode {
            BallotMode::Valid => {
                if opts.use_func_var {
                    a.op(OP_STORE, &[key_var, one_id]);
                    let k1 = a.id();
                    a.op(OP_LOAD, &[uint_ty, k1, key_var]);
                    let bf = a.id();
                    a.op(
                        OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                        &[uint_ty, bf, scope_subgroup, k1],
                    );
                    a.op(OP_STORE, &[bf_var, bf]);
                    if opts.cross_block_key || opts.cross_block_changed_key {
                        let next_blk = a.id();
                        a.op(OP_BRANCH, &[next_blk]);
                        a.op(OP_LABEL, &[next_blk]);
                        hdr_lbl = next_blk;
                        if opts.cross_block_changed_key {
                            a.op(OP_STORE, &[key_var, two_id]);
                        }
                    }
                    let bf_load = a.id();
                    a.op(OP_LOAD, &[uint_ty, bf_load, bf_var]);
                    let k2 = a.id();
                    a.op(OP_LOAD, &[uint_ty, k2, key_var]);
                    let pred = a.id();
                    if opts.reverse_eq {
                        a.op(OP_IEQUAL, &[bool_ty, pred, k2, bf_load]);
                    } else {
                        a.op(OP_IEQUAL, &[bool_ty, pred, bf_load, k2]);
                    }
                    let b_raw = a.id();
                    a.op(
                        OP_GROUP_NON_UNIFORM_BALLOT,
                        &[uvec4_ty, b_raw, scope_subgroup, pred],
                    );
                    a.op(OP_STORE, &[ballot_var, b_raw]);
                    let b_load = a.id();
                    a.op(OP_LOAD, &[uvec4_ty, b_load, ballot_var]);
                    b_load
                } else {
                    let key = a.id();
                    a.op(OP_IADD, &[uint_ty, key, one_id, one_id]);
                    let bf = a.id();
                    a.op(
                        OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                        &[uint_ty, bf, scope_subgroup, key],
                    );
                    let pred = a.id();
                    if opts.reverse_eq {
                        a.op(OP_IEQUAL, &[bool_ty, pred, key, bf]);
                    } else {
                        a.op(OP_IEQUAL, &[bool_ty, pred, bf, key]);
                    }
                    let b_raw = a.id();
                    a.op(
                        OP_GROUP_NON_UNIFORM_BALLOT,
                        &[uvec4_ty, b_raw, scope_subgroup, pred],
                    );
                    b_raw
                }
            }
            BallotMode::ConstTruePred => {
                let b_raw = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, b_raw, scope_subgroup, const_true],
                );
                b_raw
            }
            BallotMode::BothBroadcastFirst => {
                let key = a.id();
                a.op(OP_IADD, &[uint_ty, key, one_id, one_id]);
                let bf = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf, scope_subgroup, key],
                );
                let pred = a.id();
                a.op(OP_IEQUAL, &[bool_ty, pred, bf, bf]);
                let b_raw = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, b_raw, scope_subgroup, pred],
                );
                b_raw
            }
            BallotMode::WrongKey => {
                let key = a.id();
                a.op(OP_IADD, &[uint_ty, key, one_id, one_id]);
                let bf = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf, scope_subgroup, key],
                );
                let pred = a.id();
                a.op(OP_IEQUAL, &[bool_ty, pred, bf, two_id]);
                let b_raw = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, b_raw, scope_subgroup, pred],
                );
                b_raw
            }
            BallotMode::TwoStoresBroadcastVar => {
                a.op(OP_STORE, &[key_var, one_id]);
                let k1 = a.id();
                a.op(OP_LOAD, &[uint_ty, k1, key_var]);
                let bf = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf, scope_subgroup, k1],
                );
                a.op(OP_STORE, &[bf_var, bf]);
                a.op(OP_STORE, &[bf_var, zero_id]);
                let bf_load = a.id();
                a.op(OP_LOAD, &[uint_ty, bf_load, bf_var]);
                let k2 = a.id();
                a.op(OP_LOAD, &[uint_ty, k2, key_var]);
                let pred = a.id();
                a.op(OP_IEQUAL, &[bool_ty, pred, bf_load, k2]);
                let b_raw = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, b_raw, scope_subgroup, pred],
                );
                b_raw
            }
            BallotMode::TwoStoresBallotVar | BallotMode::InitBallotVar => {
                let key = a.id();
                a.op(OP_IADD, &[uint_ty, key, one_id, one_id]);
                let bf = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf, scope_subgroup, key],
                );
                let pred = a.id();
                a.op(OP_IEQUAL, &[bool_ty, pred, bf, key]);
                let b_raw = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, b_raw, scope_subgroup, pred],
                );
                a.op(OP_STORE, &[ballot_var, b_raw]);
                if matches!(opts.ballot_mode, BallotMode::TwoStoresBallotVar) {
                    a.op(OP_STORE, &[ballot_var, b_raw]);
                }
                let b_load = a.id();
                a.op(OP_LOAD, &[uvec4_ty, b_load, ballot_var]);
                b_load
            }
            BallotMode::ConstCompositeBallot => const_uvec4,
            BallotMode::PhiAndCopy => {
                let b_left = a.id();
                let b_right = a.id();
                let b_merge = a.id();
                a.op(OP_SELECTION_MERGE, &[b_merge, 0]);
                a.op(OP_BRANCH_CONDITIONAL, &[const_true, b_left, b_right]);

                a.op(OP_LABEL, &[b_left]);
                a.op(OP_STORE, &[key_var, one_id]);
                let k1 = a.id();
                a.op(OP_LOAD, &[uint_ty, k1, key_var]);
                let bf1 = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf1, scope_subgroup, k1],
                );
                a.op(OP_STORE, &[bf_var, bf1]);
                let bf1_l = a.id();
                a.op(OP_LOAD, &[uint_ty, bf1_l, bf_var]);
                let k2 = a.id();
                a.op(OP_LOAD, &[uint_ty, k2, key_var]);
                let p1 = a.id();
                a.op(OP_IEQUAL, &[bool_ty, p1, bf1_l, k2]);
                let bal1 = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, bal1, scope_subgroup, p1],
                );
                a.op(OP_STORE, &[ballot_var, bal1]);
                let bal1_l = a.id();
                a.op(OP_LOAD, &[uvec4_ty, bal1_l, ballot_var]);
                a.op(OP_BRANCH, &[b_merge]);

                a.op(OP_LABEL, &[b_right]);
                let dk = a.id();
                a.op(OP_IADD, &[uint_ty, dk, one_id, two_id]);
                let bf2 = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BROADCAST_FIRST,
                    &[uint_ty, bf2, scope_subgroup, dk],
                );
                let p2 = a.id();
                a.op(OP_IEQUAL, &[bool_ty, p2, dk, bf2]);
                let bal2 = a.id();
                a.op(
                    OP_GROUP_NON_UNIFORM_BALLOT,
                    &[uvec4_ty, bal2, scope_subgroup, p2],
                );
                let bal2_cp = a.id();
                a.op(OP_COPY_OBJECT, &[uvec4_ty, bal2_cp, bal2]);
                a.op(OP_BRANCH, &[b_merge]);

                a.op(OP_LABEL, &[b_merge]);
                hdr_lbl = b_merge;
                let bal_phi = a.id();
                a.op(
                    OP_PHI,
                    &[uvec4_ty, bal_phi, bal1_l, b_left, bal2_cp, b_right],
                );
                bal_phi
            }
        };

        let r_at = a.pos();
        a.op(
            OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT,
            &[
                uint_ty,
                r_id,
                scope_subgroup,
                GROUP_OP_EXCLUSIVE_SCAN,
                ballot,
            ],
        );

        let cmp_val1 = if opts.use_func_var {
            a.op(OP_STORE, &[idx_var, r_id]);
            if opts.two_stores_to_v {
                a.op(OP_STORE, &[idx_var, zero_id]);
            }
            let l1 = a.id();
            a.op(OP_LOAD, &[uint_ty, l1, idx_var]);
            l1
        } else {
            r_id
        };

        if opts.r_as_index {
            let bad_ptr = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, bad_ptr, buf_var, zero_id, cmp_val1],
            );
        }
        if opts.r_in_phi {
            let p_next = a.id();
            a.op(OP_BRANCH, &[p_next]);
            a.op(OP_LABEL, &[p_next]);
            let phi_id = a.id();
            a.op(OP_PHI, &[uint_ty, phi_id, cmp_val1, hdr_lbl]);
            hdr_lbl = p_next;
        }

        let cmp_const = if opts.compare_with_one {
            one_id
        } else {
            zero_id
        };
        let eq1 = a.id();
        if opts.reverse_eq {
            a.op(OP_IEQUAL, &[bool_ty, eq1, cmp_const, cmp_val1]);
        } else {
            a.op(OP_IEQUAL, &[bool_ty, eq1, cmp_val1, cmp_const]);
        }

        let t_g1 = a.id();
        let m_g1 = a.id();
        let f_g1 = if opts.guard_else_store || opts.trampoline_nops > 0 {
            a.id()
        } else {
            m_g1
        };
        if !opts.guard_no_merge {
            a.op(OP_SELECTION_MERGE, &[m_g1, 0]);
        }
        for _ in 0..opts.merge_before_nops {
            a.op(OP_NOP, &[]);
        }
        a.op(OP_BRANCH_CONDITIONAL, &[eq1, t_g1, f_g1]);
        a.op(OP_LABEL, &[t_g1]);

        for _ in 0..opts.guard_nops {
            a.op(OP_NOP, &[]);
        }

        // Pure arithmetic + GLSL.std.450 + store to Function variable inside guard
        let sum = a.id();
        a.op(OP_IADD, &[uint_ty, sum, one_id, one_id]);
        let ext_res = a.id();
        a.op(OP_EXT_INST, &[uint_ty, ext_res, glsl, 42, sum, one_id]); // UMax
        let scratch_copy = a.id();
        a.op(OP_COPY_OBJECT, &[ptr_func_uint, scratch_copy, scratch_var]);
        a.op(OP_STORE, &[scratch_copy, ext_res]);

        if opts.guard_image_write {
            let img = a.id();
            a.op(OP_LOAD, &[img_ty, img, img_var]);
            a.op(OP_IMAGE_WRITE, &[img, zero_id, one_id]);
        }
        if opts.guard_func_call {
            let fc = a.id();
            a.op(OP_FUNCTION_CALL, &[void_ty, fc, dummy_fn]);
        }
        if opts.guard_non_uniform {
            let nu = a.id();
            a.op(
                OP_GROUP_NON_UNIFORM_BITWISE_OR,
                &[uint_ty, nu, scope_subgroup, 0, one_id],
            );
        }
        if opts.guard_loop {
            let lh = a.id();
            let lb = a.id();
            let lc = a.id();
            let lm = a.id();
            a.op(OP_BRANCH, &[lh]);
            a.op(OP_LABEL, &[lh]);
            a.op(OP_LOOP_MERGE, &[lm, lc, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[const_true, lb, lm]);
            a.op(OP_LABEL, &[lb]);
            a.op(OP_BRANCH, &[lc]);
            a.op(OP_LABEL, &[lc]);
            a.op(OP_BRANCH, &[lh]);
            a.op(OP_LABEL, &[lm]);
        }

        let elem_ptr1 = a.id();
        a.op(
            OP_ACCESS_CHAIN,
            &[ptr_sb_uint, elem_ptr1, buf_var, zero_id, zero_id],
        );
        let atom1_val = if opts.shape_c_guard_loaded_operand {
            let loaded_c = a.id();
            a.op(OP_LOAD, &[uint_ty, loaded_c, elem_ptr1]);
            let c_plus_1 = a.id();
            a.op(OP_IADD, &[uint_ty, c_plus_1, loaded_c, one_id]);
            c_plus_1
        } else {
            one_id
        };
        let atom1 = a.id();
        a.op(
            opts.guard_atomic,
            &[uint_ty, atom1, elem_ptr1, scope_device, sem_none, atom1_val],
        );
        // Godot stores the atomic's old value in `aux` (allowed even if loaded outside).
        a.op(OP_STORE, &[aux_var, atom1]);
        a.op(OP_BRANCH, &[m_g1]);

        if opts.guard_else_store {
            a.op(OP_LABEL, &[f_g1]);
            let ep = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep, buf_var, zero_id, one_id],
            );
            a.op(OP_STORE, &[ep, one_id]);
            a.op(OP_BRANCH, &[m_g1]);
        } else if opts.trampoline_nops > 0 {
            a.op(OP_LABEL, &[f_g1]);
            for _ in 0..opts.trampoline_nops {
                a.op(OP_NOP, &[]);
            }
            a.op(OP_BRANCH, &[m_g1]);
        }

        a.op(OP_LABEL, &[m_g1]);
        if opts.merge_phi {
            let bad_phi = a.id();
            a.op(OP_PHI, &[uint_ty, bad_phi, one_id, t_g1, zero_id, hdr_lbl]);
        }
        let aux_after = a.id();
        a.op(OP_LOAD, &[uint_ty, aux_after, aux_var]);
        if opts.tainted_branch_cond {
            let cmp_t = a.id();
            a.op(OP_IEQUAL, &[bool_ty, cmp_t, aux_after, zero_id]);
            let m_t = a.id();
            a.op(OP_SELECTION_MERGE, &[m_t, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[cmp_t, m_t, m_t]);
            a.op(OP_LABEL, &[m_t]);
        }
        if opts.shape_b_old_sentinel_atomic_add {
            let neq_b = a.id();
            a.op(OP_INOT_EQUAL, &[bool_ty, neq_b, aux_after, all_ones_id]);
            let t_b = a.id();
            let m_b = a.id();
            a.op(OP_SELECTION_MERGE, &[m_b, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[neq_b, t_b, m_b]);
            a.op(OP_LABEL, &[t_b]);
            let cnt_b = a.id();
            a.op(
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT,
                &[uint_ty, cnt_b, scope_subgroup, GROUP_OP_REDUCE, ballot],
            );
            let ep_b = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep_b, buf_var, zero_id, one_id],
            );
            let at_b = a.id();
            a.op(
                OP_ATOMIC_IADD,
                &[uint_ty, at_b, ep_b, scope_device, sem_none, cnt_b],
            );
            a.op(OP_BRANCH, &[m_b]);
            a.op(OP_LABEL, &[m_b]);
        }
        if opts.guard_atomic_used_outside {
            let after_atom = a.id();
            a.op(OP_IADD, &[uint_ty, after_atom, atom1, one_id]);
        }
        if opts.guard_var_load_outside {
            let bad_load = a.id();
            a.op(OP_LOAD, &[uint_ty, bad_load, scratch_var]);
        }
        if opts.guard_var_copymem_outside {
            a.op(OP_COPY_MEMORY, &[scratch_dst, scratch_var]);
        }
        if opts.guard_val_used_outside {
            let bad_use = a.id();
            a.op(OP_IADD, &[uint_ty, bad_use, sum, one_id]);
        }

        // Optional empty guard whose merge block has an OpPhi unreachable from the guarded region.
        if opts.empty_guard_with_merge_phi {
            let eq_empty = a.id();
            a.op(OP_IEQUAL, &[bool_ty, eq_empty, cmp_val1, zero_id]);
            let m_empty = a.id();
            a.op(OP_SELECTION_MERGE, &[m_empty, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[eq_empty, m_empty, m_empty]);
            a.op(OP_LABEL, &[m_empty]);
            let ok_phi = a.id();
            a.op(OP_PHI, &[uint_ty, ok_phi, zero_id, m_g1]);
        }

        // Optional extra guards sharing the same election index (for Rule 4 budget tests).
        for _ in 0..opts.extra_guards {
            let eq_x = a.id();
            a.op(OP_IEQUAL, &[bool_ty, eq_x, cmp_val1, zero_id]);
            let t_x = a.id();
            let m_x = a.id();
            a.op(OP_SELECTION_MERGE, &[m_x, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[eq_x, t_x, m_x]);
            a.op(OP_LABEL, &[t_x]);
            for _ in 0..opts.guard_nops {
                a.op(OP_NOP, &[]);
            }
            let ep_x = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep_x, buf_var, zero_id, zero_id],
            );
            let at_x = a.id();
            a.op(
                OP_ATOMIC_OR,
                &[uint_ty, at_x, ep_x, scope_device, sem_none, one_id],
            );
            a.op(OP_BRANCH, &[m_x]);
            a.op(OP_LABEL, &[m_x]);
        }

        if helper_active {
            a.op(OP_BRANCH, &[m_outer1]);
            a.op(OP_LABEL, &[m_outer1]);

            // Second helper guard (mirrors Godot's second atomicOr)
            let cond2 = if opts.godot_4_7_short_circuit {
                let not_sc2 = a.id();
                a.op(OP_LOGICAL_NOT, &[bool_ty, not_sc2, sc_use_helper_check]);
                let sc_rhs2 = a.id();
                let sc_merge2 = a.id();
                a.op(OP_SELECTION_MERGE, &[sc_merge2, 0]);
                a.op(OP_BRANCH_CONDITIONAL, &[not_sc2, sc_merge2, sc_rhs2]);
                a.op(OP_LABEL, &[sc_rhs2]);
                let h2 = a.id();
                let at2 = a.pos();
                a.op(OP_LOAD, &[bool_ty, h2, helper_var]);
                helper_loads.push((at2, 4, h2));
                let not_h2 = a.id();
                a.op(OP_LOGICAL_NOT, &[bool_ty, not_h2, h2]);
                a.op(OP_BRANCH, &[sc_merge2]);
                a.op(OP_LABEL, &[sc_merge2]);
                let phi_c2 = a.id();
                a.op(
                    OP_PHI,
                    &[bool_ty, phi_c2, not_sc2, m_outer1, not_h2, sc_rhs2],
                );
                phi_c2
            } else {
                let h2 = a.id();
                let at2 = a.pos();
                a.op(OP_LOAD, &[bool_ty, h2, helper_var]);
                helper_loads.push((at2, 4, h2));
                let not_h2 = a.id();
                a.op(OP_LOGICAL_NOT, &[bool_ty, not_h2, h2]);
                not_h2
            };
            let t_outer2 = a.id();
            let m_outer2 = a.id();
            a.op(OP_SELECTION_MERGE, &[m_outer2, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[cond2, t_outer2, m_outer2]);
            a.op(OP_LABEL, &[t_outer2]);

            let z_or_op = if opts.bad_subgroup_or_scan {
                GROUP_OP_INCLUSIVE_SCAN
            } else {
                GROUP_OP_REDUCE
            };
            let z_or = a.id();
            a.op(
                OP_GROUP_NON_UNIFORM_BITWISE_OR,
                &[uint_ty, z_or, scope_subgroup, z_or_op, uniform_val],
            );
            let cmp_val2 = if opts.use_func_var {
                let l2 = a.id();
                a.op(OP_LOAD, &[uint_ty, l2, idx_var]);
                l2
            } else {
                r_id
            };
            let eq2 = a.id();
            a.op(OP_IEQUAL, &[bool_ty, eq2, cmp_val2, zero_id]);
            let t_g2 = a.id();
            let m_g2 = a.id();
            a.op(OP_SELECTION_MERGE, &[m_g2, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[eq2, t_g2, m_g2]);
            a.op(OP_LABEL, &[t_g2]);
            let elem_ptr2 = a.id();
            a.op(
                OP_IN_BOUNDS_ACCESS_CHAIN,
                &[ptr_sb_uint, elem_ptr2, buf_var, zero_id, one_id],
            );
            let atom2_val = if opts.shape_c_second_atomic_uses_old {
                let old_val = a.id();
                a.op(OP_LOAD, &[uint_ty, old_val, aux_var]);
                old_val
            } else {
                z_or
            };
            let atom2 = a.id();
            a.op(
                OP_ATOMIC_OR,
                &[uint_ty, atom2, elem_ptr2, scope_device, sem_none, atom2_val],
            );
            a.op(OP_BRANCH, &[m_g2]);
            a.op(OP_LABEL, &[m_g2]);
            a.op(OP_BRANCH, &[m_outer2]);
            a.op(OP_LABEL, &[m_outer2]);
        }

        if opts.shape_a_extra_elect_add {
            let h_a = a.id();
            let at_a = a.pos();
            a.op(OP_LOAD, &[bool_ty, h_a, helper_var]);
            helper_loads.push((at_a, 4, h_a));
            let not_h_a = a.id();
            a.op(OP_LOGICAL_NOT, &[bool_ty, not_h_a, h_a]);
            let t_a = a.id();
            let m_a = a.id();
            a.op(OP_SELECTION_MERGE, &[m_a, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[not_h_a, t_a, m_a]);
            a.op(OP_LABEL, &[t_a]);
            let n_a = a.id();
            a.op(
                OP_GROUP_NON_UNIFORM_IADD,
                &[uint_ty, n_a, scope_subgroup, GROUP_OP_REDUCE, one_id],
            );
            let el_a = a.id();
            a.op(OP_GROUP_NON_UNIFORM_ELECT, &[bool_ty, el_a, scope_subgroup]);
            let t_el = a.id();
            let m_el = a.id();
            a.op(OP_SELECTION_MERGE, &[m_el, 0]);
            a.op(OP_BRANCH_CONDITIONAL, &[el_a, t_el, m_el]);
            a.op(OP_LABEL, &[t_el]);
            let ep_a = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep_a, buf_var, zero_id, zero_id],
            );
            let atomic_a = a.id();
            a.op(
                OP_ATOMIC_IADD,
                &[uint_ty, atomic_a, ep_a, scope_device, sem_none, n_a],
            );
            a.op(OP_BRANCH, &[m_el]);
            a.op(OP_LABEL, &[m_el]);
            a.op(OP_BRANCH, &[m_a]);
            a.op(OP_LABEL, &[m_a]);
        }

        if opts.outside_image_write {
            let img = a.id();
            a.op(OP_LOAD, &[img_ty, img, img_var]);
            a.op(OP_IMAGE_WRITE, &[img, zero_id, one_id]);
        }

        if opts.outside_ssbo_store {
            let ep = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep, buf_var, zero_id, zero_id],
            );
            a.op(OP_STORE, &[ep, one_id]);
        }

        if opts.outside_idempotent_atomic {
            let ep = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep, buf_var, zero_id, zero_id],
            );
            let at = a.id();
            a.op(
                OP_ATOMIC_OR,
                &[uint_ty, at, ep, scope_device, sem_none, one_id],
            );
        }

        if opts.outside_ssbo_load {
            let ep = a.id();
            a.op(
                OP_ACCESS_CHAIN,
                &[ptr_sb_uint, ep, buf_var, zero_id, zero_id],
            );
            let lv = a.id();
            a.op(OP_LOAD, &[uint_ty, lv, ep]);
        }

        if opts.aux_to_output {
            let aux_out = a.id();
            a.op(OP_LOAD, &[uint_ty, aux_out, aux_var]);
            let aux_f = a.id();
            a.op(OP_CONVERT_U_TO_F, &[float_ty, aux_f, aux_out]);
            let out_vec = a.id();
            a.op(
                OP_COMPOSITE_CONSTRUCT,
                &[vec4_ty, out_vec, aux_f, aux_f, aux_f, aux_f],
            );
            a.op(OP_STORE, &[frag_color_var, out_vec]);
        }

        if opts.second_bad_election {
            let r2 = a.id();
            a.op(
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT,
                &[uint_ty, r2, scope_subgroup, GROUP_OP_EXCLUSIVE_SCAN, ballot],
            );
            let bad = a.id();
            a.op(OP_IADD, &[uint_ty, bad, r2, one_id]);
        }

        a.op(OP_RETURN, &[]);
        a.op(OP_FUNCTION_END, &[]);

        Built {
            words: a.finish(),
            bool_ty,
            uint_ty,
            zero_id,
            r_id,
            r_at,
            helper_loads,
            first_func_at,
        }
    }

    /// Minimal Godot-shaped fragment shader for integration tests (`tests.rs`).
    pub fn godot_unopt() -> Vec<u32> {
        build(Opts::default()).words
    }

    fn assert_exact_rewrite(b: &Built, existing_false: bool) {
        let rw = rewrite(&b.words).expect("expected rewrite");
        let old_bound = b.words[3];
        let (false_id, shift) = if existing_false {
            assert_eq!(rw.len(), b.words.len());
            assert_eq!(rw[3], old_bound);
            // Locate the existing OpConstantFalse id.
            let mut fid = None;
            let mut at = HEADER_WORDS;
            while at < b.words.len() {
                let len = (b.words[at] >> 16) as usize;
                let op = (b.words[at] & 0xffff) as u16;
                if op == OP_CONSTANT_FALSE && b.words[at + 1] == b.bool_ty {
                    fid = Some(b.words[at + 2]);
                    break;
                }
                at += len;
            }
            (fid.unwrap(), 0usize)
        } else {
            assert_eq!(rw.len(), b.words.len() + 3);
            assert_eq!(rw[3], old_bound + 1);
            assert_eq!(
                &rw[b.first_func_at..b.first_func_at + 3],
                &[insn_word(3, OP_CONSTANT_FALSE), b.bool_ty, old_bound]
            );
            (old_bound, 3usize)
        };

        // Construct the exact expected module and compare word-for-word.
        let mut exp = b.words.clone();
        exp[b.r_at] = insn_word(4, OP_COPY_OBJECT);
        exp[b.r_at + 1] = b.uint_ty;
        exp[b.r_at + 2] = b.r_id;
        exp[b.r_at + 3] = b.zero_id;
        exp[b.r_at + 4] = NOP_WORD;
        exp[b.r_at + 5] = NOP_WORD;
        for &(at, len, res_id) in &b.helper_loads {
            exp[at] = insn_word(4, OP_COPY_OBJECT);
            exp[at + 1] = b.bool_ty;
            exp[at + 2] = res_id;
            exp[at + 3] = false_id;
            for slot in &mut exp[at + 4..at + len] {
                *slot = NOP_WORD;
            }
        }
        if !existing_false {
            exp[3] = old_bound + 1;
            exp.splice(
                b.first_func_at..b.first_func_at,
                [insn_word(3, OP_CONSTANT_FALSE), b.bool_ty, false_id],
            );
        }
        assert_eq!(rw, exp);
        assert_eq!(rw[b.r_at + shift], insn_word(4, OP_COPY_OBJECT));
        // Second rewrite is a no-op (None).
        assert_eq!(rewrite(&rw), None);
    }

    #[test]
    fn rewrites_godot_unoptimised_with_function_variables() {
        let b = build(Opts {
            use_func_var: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rewrites_godot_direct_ssa_ids() {
        let b = build(Opts {
            use_func_var: false,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rewrites_godot_4_7_spec_const_short_circuit_helper_check() {
        for use_func_var in [true, false] {
            let b = build(Opts {
                use_func_var,
                godot_4_7_short_circuit: true,
                ..Opts::default()
            });
            assert_exact_rewrite(&b, false);
        }
    }

    #[test]
    fn reuses_existing_constant_false_and_accepts_const_null_and_reversed_eq() {
        for atomic in [
            OP_ATOMIC_OR,
            OP_ATOMIC_AND,
            OP_ATOMIC_SMIN,
            OP_ATOMIC_UMIN,
            OP_ATOMIC_SMAX,
            OP_ATOMIC_UMAX,
        ] {
            let b = build(Opts {
                use_func_var: false,
                existing_false: true,
                use_const_null: true,
                reverse_eq: true,
                guard_atomic: atomic,
                ..Opts::default()
            });
            assert_exact_rewrite(&b, true);
        }
    }

    #[test]
    fn rule1_accepts_atomic_store_loaded_outside_and_dead_local_store() {
        let b = build(Opts {
            guard_atomic_used_outside: true,
            empty_guard_with_merge_phi: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rule1_rejects_values_leaving_guard() {
        assert_eq!(
            rewrite(
                &build(Opts {
                    merge_phi: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpPhi in reachable guard merge block"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_var_load_outside: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "non-atomic Function var store loaded outside guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_var_copymem_outside: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "non-atomic Function var store pointer-used outside guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_val_used_outside: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "non-atomic guarded value used outside guard"
        );
    }

    #[test]
    fn rule2_accepts_helper_through_logical_ops_phi_and_func_var() {
        let b = build(Opts {
            helper_all_logical_ops: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rule2_rejects_invalid_helper_invocation_and_entry_points() {
        assert_eq!(
            rewrite(
                &build(Opts {
                    load_helper: false,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "HelperInvocation declared but never loaded"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    helper_in_select: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "HelperInvocation load used in OpSelect"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    helper_var_copymem: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "HelperInvocation stored in Function var passed to OpCopyMemory"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    second_entry_point: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "more than one OpEntryPoint"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    call_entry_func: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpFunctionCall calling entry point function"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    helper_load_in_other_func: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "HelperInvocation load in another function"
        );
    }

    #[test]
    fn rule3_accepts_ballot_through_copy_phi_and_single_store_var() {
        let b = build(Opts {
            ballot_mode: BallotMode::PhiAndCopy,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rule3_rejects_invalid_ballot_shapes() {
        for (mode, label) in [
            (BallotMode::ConstTruePred, "ballot of OpConstantTrue"),
            (
                BallotMode::BothBroadcastFirst,
                "BroadcastFirst on both sides of OpIEqual",
            ),
            (BallotMode::WrongKey, "OpIEqual with wrong key"),
            (
                BallotMode::TwoStoresBroadcastVar,
                "BroadcastFirst in multi-store Function var",
            ),
            (
                BallotMode::TwoStoresBallotVar,
                "ballot in multi-store Function var",
            ),
            (
                BallotMode::InitBallotVar,
                "ballot in Function var with initializer",
            ),
            (
                BallotMode::ConstCompositeBallot,
                "election value not from OpGroupNonUniformBallot",
            ),
        ] {
            assert_eq!(
                rewrite(
                    &build(Opts {
                        ballot_mode: mode,
                        ..Opts::default()
                    })
                    .words
                ),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn rule4_accepts_within_shared_instruction_budget() {
        let b = build(Opts {
            use_func_var: false,
            extra_guards: 7,
            guard_nops: 1500,
            merge_before_nops: 100,
            trampoline_nops: 100,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn rule4_rejects_when_shared_instruction_budget_exhausted() {
        // 24 guards x 1500 NOPs each stays well below MAX_GUARD_INSNS (4096) per guard,
        // but exhausts the shared 65,536-instruction module budget.
        assert_eq!(
            rewrite(
                &build(Opts {
                    use_func_var: false,
                    extra_guards: 23,
                    guard_nops: 1500,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "module-wide budget exhausted across guards"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    use_func_var: false,
                    merge_before_nops: MAX_VISITED_INSNS + 4,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "module-wide budget exhausted in selection_merge_before"
        );
    }

    #[test]
    fn rule5_accepts_bound_just_below_limit_and_module_scope_types_consts() {
        let mut b = build(Opts::default());
        b.words[3] = MAX_OLD_BOUND - 1;
        let rw = rewrite(&b.words).expect("old_bound = 0x3f_fffe should be accepted");
        assert_eq!(rw[3], MAX_OLD_BOUND);
        assert_eq!(rewrite(&rw), None);
    }

    #[test]
    fn rule5_rejects_bound_at_limit_and_in_function_types_or_consts() {
        let mut at_limit = build(Opts::default()).words;
        at_limit[3] = MAX_OLD_BOUND;
        assert_eq!(rewrite(&at_limit), None, "old_bound == 0x3f_ffff");

        let mut at_limit_existing = build(Opts {
            existing_false: true,
            ..Opts::default()
        })
        .words;
        at_limit_existing[3] = MAX_OLD_BOUND;
        assert_eq!(
            rewrite(&at_limit_existing),
            None,
            "old_bound == 0x3f_ffff even with existing OpConstantFalse"
        );

        assert_eq!(
            rewrite(
                &build(Opts {
                    in_func_const_zero: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpConstant inside function"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    in_func_const_false: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpConstantFalse inside function"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    in_func_type_int: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpTypeInt inside function"
        );
    }

    #[test]
    fn rejects_non_matching_modules() {
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_atomic: OP_ATOMIC_IADD,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpAtomicIAdd in guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_image_write: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpImageWrite in guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    r_as_index: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "R used as array index"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    use_func_var: false,
                    r_as_index: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "direct R used as array index"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    compare_with_one: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "R compared with 1"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    two_stores_to_v: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "two stores to V"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    v_has_init: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "V has initializer"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    model: MODEL_GL_COMPUTE,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "compute module"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    include_helper: false,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "no HelperInvocation"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_loop: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "loop in guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    r_in_phi: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "R in OpPhi"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_no_merge: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "branch without OpSelectionMerge"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_func_call: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpFunctionCall in guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_non_uniform: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpGroupNonUniform* in guard"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_else_store: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "non-empty else branch"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    second_bad_election: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "all R must match"
        );

        // Bound overflow
        let mut overflow = build(Opts::default()).words;
        overflow[3] = u32::MAX;
        assert_eq!(rewrite(&overflow), None, "bound overflow");

        // Truncated words (every prefix) and malformed instruction lengths
        let good = build(Opts::default()).words;
        for cut in 0..good.len() {
            assert_eq!(rewrite(&good[..cut]), None, "truncated at {cut}");
        }
        let mut zero_len = good.clone();
        zero_len[HEADER_WORDS] = 0;
        assert_eq!(rewrite(&zero_len), None, "length 0");
        let mut past_end = good;
        let last = past_end.len() - 1;
        past_end[last] = (100 << 16) | u32::from(OP_NOP);
        assert_eq!(rewrite(&past_end), None, "length past end");
    }

    #[test]
    fn whole_module_rejects_shape_a_subgroup_add_elect_atomic_add() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    shape_a_extra_elect_add: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "shape (a): extra subgroupAdd + subgroupElect + atomicAdd"
        );
    }

    #[test]
    fn whole_module_rejects_shape_b_old_sentinel_atomic_add() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    shape_b_old_sentinel_atomic_add: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "shape (b): old != ~0 guarding atomicAdd(total, subgroupBallotBitCount(mask))"
        );
    }

    #[test]
    fn whole_module_rejects_shape_c_loaded_operand_and_earlier_atomic_result() {
        let base_umax = build(Opts {
            guard_atomic: OP_ATOMIC_UMAX,
            ..Opts::default()
        });
        assert_exact_rewrite(&base_umax, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    guard_atomic: OP_ATOMIC_UMAX,
                    shape_c_guard_loaded_operand: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "shape (c): atomicMax(c, c + 1) with c loaded from storage buffer"
        );

        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    shape_c_second_atomic_uses_old: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "shape (c): atomicOr(b2, old) with old from earlier region atomic"
        );
    }

    #[test]
    fn whole_module_rejects_outside_image_write_and_ssbo_store() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_image_write: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpImageWrite outside guarded region"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_ssbo_store: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "StorageBuffer OpStore outside guarded region"
        );
    }

    #[test]
    fn whole_module_rejects_atomic_outside_region() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_idempotent_atomic: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "idempotent OpAtomicOr outside any accepted region"
        );
    }

    #[test]
    fn whole_module_rejects_tainted_branch_condition() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    tainted_branch_cond: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "region-atomic result loaded from Function var into OpBranchConditional"
        );
    }

    #[test]
    fn whole_module_rejects_writable_buffer_loads() {
        let base = build(Opts::default());
        assert_exact_rewrite(&base, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_ssbo_load: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpLoad from StorageBuffer variable"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_buffer_block_load: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpLoad from BufferBlock-decorated Uniform variable"
        );
        assert_eq!(
            rewrite(
                &build(Opts {
                    outside_undecorated_uniform_load: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpLoad from Uniform struct without Block decoration"
        );
    }

    #[test]
    fn rejects_cross_block_changed_broadcast_key() {
        let single_store = build(Opts {
            cross_block_key: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&single_store, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    cross_block_changed_key: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "cross-block broadcast key modified by a second store"
        );
    }

    #[test]
    fn whole_module_accepts_aux_to_output() {
        let b = build(Opts {
            aux_to_output: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
    }

    #[test]
    fn whole_module_accepts_subgroup_or_reduce_feeding_second_atomic() {
        let b = build(Opts {
            read_uniform_block: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&b, false);
        assert_eq!(
            rewrite(
                &build(Opts {
                    read_uniform_block: true,
                    bad_subgroup_or_scan: true,
                    ..Opts::default()
                })
                .words
            ),
            None,
            "OpGroupNonUniformBitwiseOr with InclusiveScan instead of Reduce"
        );
    }

    #[test]
    fn whole_module_accepts_readonly_uniform_block_load() {
        let plain = build(Opts {
            read_uniform_block: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&plain, false);

        let arrayed = build(Opts {
            read_uniform_block_array: true,
            ..Opts::default()
        });
        assert_exact_rewrite(&arrayed, false);
    }

    #[test]
    fn random_mutations_never_panic() {
        let base = build(Opts::default()).words;
        let mut lfsr: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || -> u64 {
            let bit = (lfsr ^ (lfsr >> 1) ^ (lfsr >> 3) ^ (lfsr >> 4)) & 1;
            lfsr = (lfsr >> 1) | (bit << 63);
            lfsr
        };

        for _ in 0..4000 {
            let mut w = base.clone();
            let edits = 1 + (next() as usize % 5);
            for _ in 0..edits {
                match next() % 6 {
                    0 if !w.is_empty() => {
                        let i = next() as usize % w.len();
                        w[i] ^= 1u32 << (next() % 32);
                    }
                    1 if !w.is_empty() => {
                        let i = next() as usize % w.len();
                        w[i] = next() as u32;
                    }
                    2 if !w.is_empty() => {
                        let i = next() as usize % w.len();
                        w[i] = (w[i] & 0xffff) | (((next() as u32) & 0x1f) << 16);
                    }
                    3 if !w.is_empty() => {
                        let cut = next() as usize % w.len();
                        w.truncate(cut);
                    }
                    4 => {
                        let i = if w.is_empty() {
                            0
                        } else {
                            next() as usize % w.len()
                        };
                        w.insert(i, next() as u32);
                    }
                    _ if !w.is_empty() => {
                        let i = next() as usize % w.len();
                        w.remove(i);
                    }
                    _ => {}
                }
            }
            if let Some(rw) = rewrite(&w) {
                let _ = rewrite(&rw);
            }
        }
    }
}
