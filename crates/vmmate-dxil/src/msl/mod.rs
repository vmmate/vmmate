//! DXIL -> Metal Shading Language.
//!
//! Model:
//! - Every SSA value is an MSL local declared at the top of the entry function (`vN` for
//!   value N), assigned where LLVM defines it; phis are assigned on their incoming edges.
//!   Control flow comes from [`crate::cfg`] as structured statements (Metal has no `goto`):
//!   loops are `while (true)`, labeled blocks are `do { } while (false)`, and jumps that cross
//!   more than one breakable construct go through a dispatch variable (`vmm_jmp`).
//! - LLVM integers are signless; i32 is `uint`, i16 `ushort`, i64 `ulong`, i1 `bool`. Signed
//!   operations cast to the signed type of the same width.
//! - Pointers (allocas, groupshared and static globals, GEPs) are not values: each is an
//!   lvalue expression, since DXIL forbids pointer phis and selects. GEP indices are copied
//!   into locals where the GEP is, and dynamic array indices are clamped to the array.
//! - Resource handles are not values either: each handle resolves at translation time to a
//!   declared resource (and an index expression for resource arrays). Bindings follow
//!   [`Binding`]; see `res.rs` for the binding contract per model.
//! - Shader I/O goes through stage-in / stage-out structs (`io.rs`): vertex inputs bind by
//!   input register (`[[attribute(n)]]`), stage-to-stage values link by semantic
//!   (`[[user(texcoord0)]]`), like vmmate-dxbc, so the executor's conventions carry over.
//!
//! Unsupported but valid DXIL (doubles, tessellation, geometry/mesh stages, ray tracing, ...)
//! returns `Error::Unsupported`, never wrong code.

mod cov;
mod dxop;
pub mod gs;
mod io;
mod res;
mod root;
pub mod tess;
mod typed;

pub use cov::Coverage;
pub use res::{
    Binding, HEAP_ARGS_BYTES, HEAP_ARGS_SLOT, HEAP_RECORD_BYTES, HEAP_TABLE, HEAP_TABLES,
    RootLayout, RootParam, RootRange, SamplerDesc, SlotRange, StaticSampler, UAV_COUNTER_SLOT_BASE,
    heap_of, slot_of,
};
pub use typed::{REC_ATOMIC64_TEXTURE, TYPED_ADDRESS_FORMATS};
pub use vmmate_dxbc::msl::MslOpt;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::Error;
use crate::Shader;
use crate::cfg::{self, Label, Stmt, Term};
use crate::container::ShaderKind;
use crate::ir::{
    BinOp, Body, CastOp, Const, Function, Inst, Module, Op, Pred, Type, TypeId, ValueId, ValueKind,
};

pub(crate) type Result<T> = std::result::Result<T, Error>;

static RASTER_ORDER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Puts pixel shaders' rasterizer-ordered views (`RasterizerOrdered*`) in raster order group
/// 0 (`[[raster_order_group(0)]]`), process-wide: vmmate-gpu sets it once from
/// `VMMATE_D3D12_RASTER=1` (docs/designs/d3d12-raster.md). Off (the default): ROVs are plain
/// UAVs, today's MSL byte for byte. Process-wide rather than an [`Options`] field: it never
/// changes while a process translates; a cache of translated MSL kept across processes must
/// key on it.
pub fn set_raster_order(on: bool) {
    RASTER_ORDER.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether ROVs join raster order group 0 ([`set_raster_order`]).
pub fn raster_order() -> bool {
    RASTER_ORDER.load(std::sync::atomic::Ordering::Relaxed)
}

/// A ROV Metal cannot put in a raster order group (`what`: `res::ROV_HEAP` or
/// `res::ROV_ARRAY`) runs unordered, as with the switch off; said once per process and kind
/// (caps contract gaps).
pub(crate) fn unordered_rov(what: &'static str) {
    static HEAP: std::sync::Once = std::sync::Once::new();
    static ARRAY: std::sync::Once = std::sync::Once::new();
    let once = if what == res::ROV_ARRAY {
        &ARRAY
    } else {
        &HEAP
    };
    once.call_once(|| eprintln!("vmmate-dxil: {what}: unordered (no raster order group)"));
}

pub(crate) fn unsupported<T>(m: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported(m.into()))
}

pub(crate) fn malformed<T>(m: impl Into<String>) -> Result<T> {
    Err(Error::Malformed(m.into()))
}

/// Argument `i` of a call (dx.op lowerings index their arguments; `Gen::dxop` checked the
/// count against the opcode, this keeps a missed case an error rather than a panic).
pub(crate) fn argv(args: &[ValueId], i: usize) -> Result<ValueId> {
    args.get(i)
        .copied()
        .ok_or_else(|| Error::Malformed("missing dx.op argument".into()))
}

/// Mesh functions: buffer slot of the constant depth bias (one float added to the NDC depth
/// of every vertex; the executor binds 0.0 when the draw has none). vmmate-dxbc's vertex
/// ZBIAS_SLOT: buffer(30) is the UAV sizes table elsewhere, and mesh shaders take no UAVs
/// (vmmate-gpu refuses them, d3d12-mesh.md D10).
pub const MESH_ZBIAS_SLOT: u32 = vmmate_dxbc::msl::bindidx::MESH_ZBIAS;

/// Translation options.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub binding: Binding,
    /// Slot models, pixel and compute shaders: single raw / structured SRVs are
    /// `device const uint *` at a free `[[buffer(S)]]` (S < 16, not a raw UAV's or a UAV
    /// counter's slot) with their byte size at index S of the sizes table
    /// (`[[buffer(UAV_SIZES_SLOT)]]`), read with one checked device load per word instead of
    /// a texture-buffer read. [`ResourceBinding::buffer`] marks them. Off: every raw /
    /// structured SRV is a `texture_buffer<uint>` (vmmate-dxbc's contract).
    pub srv_buffers: bool,
    /// Slot models, vertex and pixel functions (not object, mesh or tessellation ones):
    /// the SRV textures (texture buffers included) are members of one `VmmTexRec` at
    /// `[[buffer(TEXTURE_RECORD_SLOT)]]` in ascending register order, 8 bytes per element
    /// (an `MTLResourceID`), instead of `[[texture(n)]]` parameters (vmmate-gpu's
    /// `VMMATE_GPU_RECORDS`). Not applied when buffer(29) is taken (cb13 at slot 29, heap
    /// arguments); [`Translated::texture_records`] says whether it was.
    pub texture_records: bool,
    /// Pixel shaders: bit n set = the SV_Target output bound to colour attachment n also writes
    /// its alpha into red, at every return. The render target is an A8_UNORM view the executor
    /// stores as R8_UNORM (Metal cannot render to A8Unorm), so the attachment keeps only red;
    /// alpha stays in .w for SRC_ALPHA blend factors. vmmate-dxbc's option of the same name.
    /// DXIL has no dual-source variant (vmmate-gpu refuses one), so no second source exists
    /// to skip; the recorder refuses dual-source blending with an A8 target anyway.
    pub alpha_to_red: u8,
    /// Pixel shaders: omit `[[depth(...)]]` from `PsOut` and turn depth stores into a local
    /// variable (D3D12 ignores SV_Depth* when no depth-stencil view is bound, while classic
    /// Metal rejects a fragment function with `[[depth(...)]]` when
    /// `depthAttachmentPixelFormat` is Invalid). Colour, discard, coverage, stencil and UAV
    /// side effects still run.
    pub drop_depth: bool,
    /// Codegen optimisations (block CG1, docs/designs/msl-codegen.md; the executor's
    /// `VMMATE_MSL_OPT*`): DXIL takes `MslOpt::CB` (slot models) and `MslOpt::SPECLOAD` (reads
    /// of bound slot-model handles; heap and root-descriptor reads keep their branch). Empty:
    /// today's MSL.
    pub msl: MslOpt,
    /// DXIL classes past the base translation (G19): compute derivatives, quad votes, raw
    /// gathers, SV_ViewID, per-vertex attributes. A class whose bit is off is refused as before.
    pub coverage: Coverage,
}

/// One vertex shader input the input layout must feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexInput {
    pub semantic: String,
    pub semantic_index: u32,
    /// `[[attribute(n)]]`.
    pub attribute: u32,
    /// `meta::comp::*` of the element.
    pub comp: u32,
    pub cols: u32,
}

/// A constant buffer the shader reads (slot binding model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbBinding {
    pub register: u32,
    pub space: u32,
    pub slot: u32,
    /// Size the shader may read, in bytes (bind at least this much; statically indexed reads
    /// are not bounds-checked).
    pub bytes: u32,
}

/// Translation result.
#[derive(Debug, Clone)]
pub struct Translated {
    pub source: String,
    pub entry: String,
    pub stage: ShaderKind,
    /// Compute: threads per threadgroup.
    pub threads_per_group: [u32; 3],
    pub vertex_inputs: Vec<VertexInput>,
    pub constant_buffers: Vec<CbBinding>,
    /// The resources the shader declares, with their Metal binding (slot model) and usage.
    pub resources: Vec<res::ResourceBinding>,
    pub uses_discard: bool,
    /// Pixel shaders: writes SV_Depth / SV_DepthGreaterEqual / SV_DepthLessEqual (reflects
    /// the shader even when translated with [`Options::drop_depth`]). Classic Metal refuses
    /// a pipeline whose fragment function has `[[depth(...)]]` without a depth attachment.
    pub writes_depth: bool,
    /// The shader reads heap ranges through `VmmHeapArgs` at `[[buffer(res::HEAP_ARGS_SLOT)]]`
    /// (slot maps with heap ranges; the executor binds the stage's heaps there).
    pub heap_args: bool,
    /// The SRV textures are read through the texture record ([`Options::texture_records`]).
    pub texture_records: bool,
    /// Heap ranges include UAVs (the shader may write resources through records).
    pub heap_uavs: bool,
    /// A compute kernel of a slot model whose loops report a spent loop budget
    /// (`vmmate_dxbc::msl::loop_budget_head`): it reads the sizes table at
    /// `[[buffer(UAV_SIZES_SLOT)]]` (declared even without raw UAVs or SRV buffers), whose words
    /// `vmmate_dxbc::msl::LOOP_HITS_WORD` and the next hold the GPU address of the 4-byte word it
    /// adds 1 to for each thread whose budget ran out. Bind the table with that address (its
    /// buffer resident) whenever such a kernel runs.
    pub loop_hits: bool,
    /// SM 6.6 dynamic resources (`ResourceDescriptorHeap`): the producer sends the stage's
    /// heaps (`HeapTables`) whenever such a pipeline binds.
    pub dynamic_heap: bool,
    /// Amplification and mesh shaders: the payload size in bytes (the larger of the DXIL
    /// metadata's and the Metal payload struct's), at most [`MAX_PAYLOAD`]; the host sets
    /// the mesh pipeline's payload memory length from it and links stages with
    /// [`check_payload_link`]. 0 for other stages and for mesh shaders without a payload.
    pub payload_bytes: u32,
    /// Root model: unbounded shader arrays bound clamped at a non-contiguous root table range.
    pub root_clamped: u32,
}

/// Metal's limit on object-to-mesh payload memory (and D3D's amplification payload limit).
pub const MAX_PAYLOAD: u32 = 16 << 10;

/// Check that an amplification shader and a mesh shader can form one pipeline: the mesh
/// shader reads no more payload than the amplification shader writes (both within
/// [`MAX_PAYLOAD`]), and a mesh shader that reads a payload has an amplification stage.
pub fn check_payload_link(amp: Option<&Translated>, mesh: &Translated) -> Result<()> {
    if mesh.stage != ShaderKind::Mesh {
        return malformed("payload link: not a mesh shader");
    }
    match amp {
        Some(a) => {
            if a.stage != ShaderKind::Amplification {
                return malformed("payload link: not an amplification shader");
            }
            if a.payload_bytes > MAX_PAYLOAD || mesh.payload_bytes > MAX_PAYLOAD {
                return unsupported("payload larger than 16 KiB");
            }
            if mesh.payload_bytes > a.payload_bytes {
                return malformed(format!(
                    "mesh shader reads a {}-byte payload, amplification shader writes {}",
                    mesh.payload_bytes, a.payload_bytes
                ));
            }
            Ok(())
        }
        None if mesh.payload_bytes > 0 => {
            malformed("mesh shader reads a payload without an amplification shader")
        }
        None => Ok(()),
    }
}

/// Translate a DXIL container to MSL.
///
/// Runs on a dedicated worker thread with a large stack (the structurizer and the emitter
/// recurse once per nesting level, up to `cfg::MAX_NEST`), in the caller's process: a game's
/// shader is translated in that game's own process, never in a shared one. Errors name the
/// stage (`ps: unsupported: ...`).
pub fn translate(bytes: &[u8], opts: &Options) -> Result<Translated> {
    translate_with_output_limit(bytes, opts, MAX_OUTPUT)
}

/// [`translate`] with a smaller output budget (bytes of MSL), for tests of the budget: past
/// it the translation fails, it never returns truncated text.
#[doc(hidden)]
pub fn translate_with_output_limit(
    bytes: &[u8],
    opts: &Options,
    limit: usize,
) -> Result<Translated> {
    let limit = limit.min(MAX_OUTPUT);
    on_worker(|| {
        let shader = crate::parse(bytes)?;
        translate_inner(&shader, opts, limit).map_err(|e| e.in_stage(shader.kind))
    })
}

/// Translate an already parsed shader (on the worker thread, like [`translate`]).
pub fn translate_shader(shader: &Shader, opts: &Options) -> Result<Translated> {
    on_worker(|| translate_inner(shader, opts, MAX_OUTPUT).map_err(|e| e.in_stage(shader.kind)))
}

/// The refusal text (the D3D12 caps contract lists it as an SM 6.6 gap).
const WAVE_SIZE: &str = "WaveSize other than 32";

/// Metal SIMD groups on Apple GPUs have 32 lanes: a shader that requires another wave size
/// (`[WaveSize(N)]`, or a WaveSize range without 32) would compute wrong wave results.
pub(crate) fn check_wave_size(info: &crate::meta::ShaderInfo) -> Result<()> {
    if let Some(n) = info.wave_size
        && n != 32
    {
        return unsupported(format!("{WAVE_SIZE} ({n})"));
    }
    if let Some((lo, hi)) = info.wave_size_range
        && !(lo..=hi).contains(&32)
    {
        return unsupported(format!("{WAVE_SIZE} ({lo}-{hi})"));
    }
    Ok(())
}

/// The translator worker's stack.
const WORKER_STACK: usize = 64 << 20;
/// Per-translation budgets: generated text and emitted instructions.
const MAX_OUTPUT: usize = 64 << 20;
const MAX_STEPS: usize = 1 << 22;
/// Indentation levels written out (deeper lines keep this indentation).
const MAX_INDENT: usize = 32;

fn on_worker<T: Send>(f: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        let h = std::thread::Builder::new()
            .name("vmmate-dxil".into())
            .stack_size(WORKER_STACK)
            .spawn_scoped(scope, f)
            .map_err(|e| Error::Unsupported(format!("translator thread: {e}")))?;
        h.join()
            .map_err(|_| Error::Malformed("translator thread failed".into()))?
    })
}

/// A tessellated draw's stage (`tess.rs`): function `func` of `shader` (the hull shader's
/// patch-constant function, or the entry point) in tessellation mode `t`.
pub(crate) fn translate_tess(
    shader: &Shader,
    opts: &Options,
    max_output: usize,
    t: tess::TessGen,
    func: usize,
) -> Result<Translated> {
    if shader.info.flags & crate::meta::flags::DOUBLES != 0 {
        return unsupported("double precision (Metal has no doubles)");
    }
    let m = &shader.module;
    let f = m
        .functions
        .get(func)
        .ok_or_else(|| Error::Malformed("tessellation function".into()))?;
    let body = f
        .body
        .as_ref()
        .ok_or_else(|| Error::Malformed("tessellation function has no body".into()))?;
    // a hull shader holds two functions (control points, patch constants): each is
    // translated alone; any other defined function is a call
    let pcf = shader.info.patch_constant_function;
    for (i, g) in m.functions.iter().enumerate().filter(|(_, g)| !g.is_proto) {
        if g.value != f.value && i != shader.info.function && Some(i) != pcf {
            return unsupported(format!("function calls ({})", g.name));
        }
    }
    let mut g = Gen::new(shader, f, body, opts)?;
    g.max_output = max_output;
    g.tsm = Some(t);
    g.run()
}

fn translate_inner(shader: &Shader, opts: &Options, max_output: usize) -> Result<Translated> {
    translate_mode(shader, opts, max_output, None)
}

/// [`translate_inner`] with a geometry-shader-draw mode (`gs.rs`): geometry shaders
/// translate only as mesh functions.
pub(crate) fn translate_mode(
    shader: &Shader,
    opts: &Options,
    max_output: usize,
    gsm: Option<gs::GsGen>,
) -> Result<Translated> {
    check_wave_size(&shader.info)?;
    match (shader.kind, &gsm) {
        (ShaderKind::Geometry, Some(g)) if g.object.is_none() => {}
        (ShaderKind::Vertex, Some(g)) if g.object.is_some() => {}
        (_, Some(_)) => return malformed("geometry shader draw mode on the wrong stage"),
        (
            ShaderKind::Vertex
            | ShaderKind::Pixel
            | ShaderKind::Compute
            | ShaderKind::Mesh
            | ShaderKind::Amplification,
            None,
        ) => {}
        (k, None) => return unsupported(format!("{k:?} shaders")),
    }
    if shader.info.flags & crate::meta::flags::DOUBLES != 0 {
        return unsupported("double precision (Metal has no doubles)");
    }
    let m = &shader.module;
    let f = m
        .functions
        .get(shader.info.function)
        .ok_or_else(|| Error::Malformed("entry function".into()))?;
    let body = f
        .body
        .as_ref()
        .ok_or_else(|| Error::Malformed("entry function has no body".into()))?;
    for g in m.functions.iter().filter(|g| !g.is_proto) {
        if g.value != f.value {
            return unsupported(format!("function calls ({})", g.name));
        }
    }
    let mut g = Gen::new(shader, f, body, opts)?;
    g.max_output = max_output;
    g.gsm = gsm;
    g.run()
}

/// How a pointer value is accessed.
#[derive(Debug, Clone)]
pub(crate) struct Ptr {
    /// The lvalue.
    pub lv: String,
    /// The pointee type.
    pub ty: TypeId,
    /// LLVM address space (0 thread / static, 3 groupshared).
    pub space: u32,
    /// The access is through an atomic declaration (groupshared used by atomics).
    pub atomic: bool,
    /// The type the memory is declared with when a pointer bitcast reinterprets it.
    pub decl_ty: Option<TypeId>,
}

pub(crate) struct Gen<'a> {
    pub sh: &'a Shader,
    pub m: &'a Module,
    pub body: &'a Body,
    pub opts: &'a Options,
    pub kind: ShaderKind,
    /// Statement text of the entry body.
    pub out: String,
    pub indent: usize,
    /// Local declarations (at the top of the body).
    pub locals: Locals,
    /// Program-scope text (helper functions, constant arrays).
    pub globals: String,
    /// Struct types emitted, by LLVM type id.
    pub structs: Vec<(TypeId, String)>,
    pub struct_text: String,
    pub ptrs: HashMap<ValueId, Ptr>,
    pub handles: HashMap<ValueId, res::Handle>,
    /// Entry function parameters.
    pub params: Vec<String>,
    pub helpers: Vec<&'static str>,
    pub io: io::Io,
    pub res: res::Res,
    pub uses_discard: bool,
    /// Breakable constructs being emitted (innermost last).
    stack: Vec<Breakable>,
    jmp_ids: HashMap<Label, u32>,
    uses_jmp: bool,
    /// A loop spends the loop budget (`vmmate_dxbc::msl::loop_budget`): `vmm_spin` is declared.
    uses_spin: bool,
    /// ... and a loop whose body holds a group barrier spends the group-uniform one
    /// (`vmmate_dxbc::msl::loop_budget_group_head`): `vmm_spin_g` is declared too.
    uses_spin_g: bool,
    /// Blocks that call a thread group barrier (dx.op.barrier with the sync-group bit), found by
    /// `scan`.
    barrier_blocks: std::collections::HashSet<u32>,
    /// ... and reports a spent budget ([`Translated::loop_hits`]).
    loop_hits: bool,
    /// The output budget was exceeded (the text is incomplete: the translation fails).
    overflow: bool,
    /// The output budget in bytes (all generated text).
    max_output: usize,
    const_depth: u32,
    ty_depth: u32,
    steps: usize,
    /// Aggregate constants already declared.
    const_names: HashMap<ValueId, String>,
    /// Root model: argument-buffer struct declarations.
    pub root_types: String,
    /// Root model: createHandleFromHeap results awaiting their annotation (index local, sampler).
    pub heap_pending: HashMap<ValueId, (String, bool)>,
    /// Root model: unbounded arrays bound clamped at a non-contiguous root table range.
    pub root_clamped: u32,
    /// Size of the Metal payload struct (amplification / mesh), once seen.
    payload_msl: Option<u32>,
    /// Phis per block (see `phis_of`).
    phi_cache: std::cell::RefCell<HashMap<u32, std::rc::Rc<Vec<PhiIn>>>>,
    /// Constant tables (see [`Gen::find_const_tables`]): the alloca's element constants by index.
    const_tables: HashMap<ValueId, Vec<Option<ValueId>>>,
    /// GEPs into a constant table, and the table's stores (emitted as nothing).
    const_table_geps: HashSet<ValueId>,
    /// Geometry shader draws: the vertex shader as an object function or the geometry
    /// shader as a mesh function (`gs.rs`).
    pub gsm: Option<gs::GsGen>,
    /// Tessellated draws: a stage as a kernel or the domain shader (`tess.rs`).
    pub tsm: Option<tess::TessGen>,
    /// Values some instruction reads ([`Gen::is_used`]).
    used: std::cell::OnceCell<HashSet<ValueId>>,
    /// What the pre-pass found for the optional classes (`cov.rs`).
    pub cov: cov::CovScan,
}

/// A phi: its result and incoming value per predecessor block.
type PhiIn = (ValueId, HashMap<u32, ValueId>);

/// Local declarations, with their total size (counted against the output budget).
#[derive(Debug, Default)]
pub(crate) struct Locals {
    v: Vec<String>,
    bytes: usize,
}

impl Locals {
    pub fn push(&mut self, s: String) {
        self.bytes = self.bytes.saturating_add(s.len()).saturating_add(5);
        self.v.push(s);
    }

    /// Declare first (before every other local).
    pub fn push_front(&mut self, s: String) {
        self.bytes = self.bytes.saturating_add(s.len()).saturating_add(5);
        self.v.insert(0, s);
    }
}

#[derive(Debug, Clone)]
struct Breakable {
    label: Label,
    /// The construct's end is the parent breakable's end (it is in tail position there).
    tail_in_parent: bool,
    /// `break`s emitted whose innermost breakable is this one.
    breaks: usize,
    /// Dispatch targets that propagate out of this construct.
    pending: Vec<Label>,
}

impl<'a> Gen<'a> {
    fn new(sh: &'a Shader, f: &'a Function, body: &'a Body, opts: &'a Options) -> Result<Self> {
        let _ = f;
        Ok(Gen {
            sh,
            m: &sh.module,
            body,
            opts,
            kind: sh.kind,
            out: String::new(),
            indent: 1,
            locals: Locals::default(),
            globals: String::new(),
            structs: Vec::new(),
            struct_text: String::new(),
            ptrs: HashMap::new(),
            handles: HashMap::new(),
            params: Vec::new(),
            helpers: Vec::new(),
            io: io::Io::default(),
            res: res::Res::default(),
            uses_discard: false,
            stack: Vec::new(),
            jmp_ids: HashMap::new(),
            uses_jmp: false,
            uses_spin: false,
            uses_spin_g: false,
            barrier_blocks: std::collections::HashSet::new(),
            loop_hits: false,
            overflow: false,
            max_output: MAX_OUTPUT,
            const_depth: 0,
            ty_depth: 0,
            steps: 0,
            const_names: HashMap::new(),
            root_types: String::new(),
            heap_pending: HashMap::new(),
            root_clamped: 0,
            payload_msl: None,
            phi_cache: Default::default(),
            const_tables: HashMap::new(),
            const_table_geps: HashSet::new(),
            gsm: None,
            tsm: None,
            used: std::cell::OnceCell::new(),
            cov: cov::CovScan::default(),
        })
    }

    /// Append one statement line to the body. Past the output budget nothing is appended and
    /// the translation fails at the next [`Gen::checkpoint`] (or in `assemble`), never
    /// returning truncated text.
    pub fn line(&mut self, s: &str) {
        let pad = self.indent_width();
        let need = pad.saturating_add(s.len()).saturating_add(1);
        if self.overflow || self.total_bytes().saturating_add(need) > self.max_output {
            self.overflow = true;
            return;
        }
        for _ in 0..pad {
            self.out.push(' ');
        }
        self.out.push_str(s);
        self.out.push('\n');
    }

    /// Indentation of the current line in bytes (capped: deep nesting must not multiply
    /// the output size; it is cosmetic only).
    fn indent_width(&self) -> usize {
        self.indent.min(MAX_INDENT).saturating_mul(4)
    }

    /// All the text generated so far: body, locals, program-scope declarations.
    fn total_bytes(&self) -> usize {
        self.out
            .len()
            .saturating_add(self.locals.bytes)
            .saturating_add(self.globals.len())
            .saturating_add(self.struct_text.len())
            .saturating_add(self.root_types.len())
            .saturating_add(self.io.struct_text.len())
    }

    /// Fail once the output or step budget is spent.
    pub(crate) fn checkpoint(&mut self) -> Result<()> {
        if self.overflow || self.steps > MAX_STEPS || self.total_bytes() > self.max_output {
            self.overflow = true;
            return unsupported("shader too large to translate (output budget)");
        }
        Ok(())
    }

    /// Compute, mesh and amplification shaders: thread IDs, groupshared memory.
    pub fn compute_like(&self) -> bool {
        matches!(
            self.kind,
            ShaderKind::Compute | ShaderKind::Mesh | ShaderKind::Amplification
        )
    }

    pub fn helper(&mut self, h: &'static str) {
        if !self.helpers.contains(&h) {
            self.helpers.push(h);
        }
    }

    pub fn ty(&self, t: TypeId) -> &Type {
        self.m.ty(t)
    }

    pub fn value(&self, v: ValueId) -> Result<&'a crate::ir::Value> {
        self.m
            .value(Some(self.body), v)
            .ok_or_else(|| Error::Malformed(format!("value {v}")))
    }

    pub fn type_of(&self, v: ValueId) -> Result<TypeId> {
        Ok(self.value(v)?.ty)
    }

    /// The constant integer value of `v`.
    pub fn const_int(&self, v: ValueId) -> Option<i64> {
        crate::ir::const_int(self.m, Some(self.body), v)
    }

    /// [`Self::const_int`] through integer arithmetic on constants ([`crate::ir::fold_int`]).
    pub fn fold_int(&self, v: ValueId) -> Option<i64> {
        crate::ir::fold_int(self.m, Some(self.body), v)
    }

    /// Whether any instruction of the body reads `v` (computed once per body).
    pub fn is_used(&self, v: ValueId) -> bool {
        self.used
            .get_or_init(|| {
                let mut u = HashSet::new();
                for bb in &self.body.blocks {
                    for i in &bb.insts {
                        u.extend(crate::ir::operands(&i.op));
                    }
                }
                u
            })
            .contains(&v)
    }

    pub fn is_undef(&self, v: ValueId) -> bool {
        matches!(
            self.value(v).map(|x| &x.kind),
            Ok(ValueKind::Const(Const::Undef))
        )
    }

    /// The MSL type of an LLVM value type.
    pub fn msl_ty(&mut self, t: TypeId) -> Result<String> {
        self.ty_depth = self.ty_depth.saturating_add(1);
        let r = if self.ty_depth > 32 {
            unsupported("type nesting too deep")
        } else {
            self.msl_ty_inner(t)
        };
        self.ty_depth = self.ty_depth.saturating_sub(1);
        r
    }

    fn msl_ty_inner(&mut self, t: TypeId) -> Result<String> {
        Ok(match self.ty(t).clone() {
            Type::Half => "half".into(),
            Type::Float => "float".into(),
            Type::Double => return unsupported("double"),
            Type::Int(1) => "bool".into(),
            Type::Int(8) => "uchar".into(),
            Type::Int(16) => "ushort".into(),
            Type::Int(32) => "uint".into(),
            Type::Int(64) => "ulong".into(),
            Type::Int(w) => return unsupported(format!("i{w}")),
            Type::Vector { len, elem } => {
                if !(2..=4).contains(&len) {
                    return unsupported(format!("{len}-element vectors"));
                }
                format!("{}{len}", self.msl_ty(elem)?)
            }
            Type::Struct { .. } => self.struct_name(t)?,
            Type::Array { len, elem } => {
                if len == 0 || len > 1 << 20 {
                    return unsupported("array length");
                }
                format!("array<{}, {len}>", self.msl_ty(elem)?)
            }
            other => return unsupported(format!("value type {other:?}")),
        })
    }

    /// The signed MSL scalar/vector type of an integer type.
    pub fn signed_ty(&mut self, t: TypeId) -> Result<String> {
        Ok(match self.msl_ty(t)?.as_str() {
            "uint" => "int".into(),
            "ushort" => "short".into(),
            "ulong" => "long".into(),
            "uchar" => "char".into(),
            s if s.starts_with("uint") => format!("int{}", &s[4..]),
            s if s.starts_with("ushort") => format!("short{}", &s[6..]),
            s if s.starts_with("ulong") => format!("long{}", &s[5..]),
            s => s.to_string(),
        })
    }

    pub fn int_width(&self, t: TypeId) -> u32 {
        match self.ty(self.m.scalar(t)) {
            Type::Int(w) => *w,
            _ => 0,
        }
    }

    fn struct_name(&mut self, t: TypeId) -> Result<String> {
        if let Some((_, n)) = self.structs.iter().find(|(id, _)| *id == t) {
            return Ok(n.clone());
        }
        let Type::Struct { elems, .. } = self.ty(t).clone() else {
            return malformed("not a struct");
        };
        if elems.len() > 4096 || self.structs.len() > 4096 {
            return unsupported("struct size");
        }
        let name = format!("S{t}");
        // reserve the name first (recursive structs cannot occur in DXIL values)
        self.structs.push((t, name.clone()));
        let mut fields = String::new();
        for (i, e) in elems.iter().enumerate() {
            let d = self.declarator(*e, &format!("f{i}"))?;
            let _ = writeln!(fields, "    {d};");
        }
        let _ = writeln!(self.struct_text, "struct {name} {{\n{fields}}};");
        Ok(name)
    }

    /// `T name` / `T name[N]` for memory declarations (arrays as C arrays).
    pub fn declarator(&mut self, t: TypeId, name: &str) -> Result<String> {
        let mut dims = String::new();
        let mut cur = t;
        let mut depth = 0u32;
        while let Type::Array { len, elem } = self.ty(cur).clone() {
            if len == 0 || len > 1 << 24 {
                return unsupported("array length");
            }
            let _ = write!(dims, "[{len}]");
            cur = elem;
            depth = depth.saturating_add(1);
            if depth > 8 {
                return unsupported("array nesting");
            }
        }
        Ok(format!("{} {name}{dims}", self.msl_ty(cur)?))
    }

    /// Zero of a type.
    pub fn zero(&mut self, t: TypeId) -> Result<String> {
        Ok(match self.ty(t).clone() {
            Type::Int(1) => "false".into(),
            Type::Int(_) | Type::Half | Type::Float | Type::Vector { .. } => {
                format!("{}(0)", self.msl_ty(t)?)
            }
            Type::Struct { .. } | Type::Array { .. } => format!("{}{{}}", self.msl_ty(t)?),
            _ => return unsupported("zero of a non-value type"),
        })
    }

    /// The expression of a value.
    pub fn val(&mut self, v: ValueId) -> Result<String> {
        let val = self.value(v)?;
        let ty = val.ty;
        match &val.kind {
            ValueKind::Inst(..) | ValueKind::Arg(_) => {
                if self.ptrs.contains_key(&v) || self.handles.contains_key(&v) {
                    return malformed(format!("value {v} is a pointer or handle"));
                }
                Ok(format!("v{v}"))
            }
            ValueKind::Const(c @ (Const::Aggregate(_) | Const::Data(_))) => {
                // aggregate constants are declared once (`cN`) and named at every use
                if let Some(n) = self.const_names.get(&v) {
                    return Ok(n.clone());
                }
                self.const_depth = self.const_depth.saturating_add(1);
                if self.const_depth > 16 {
                    self.const_depth = self.const_depth.saturating_sub(1);
                    return unsupported("constant nesting too deep");
                }
                let r = self.constant(ty, c);
                self.const_depth = self.const_depth.saturating_sub(1);
                let r = r?;
                if r.len() > 1 << 20 {
                    return unsupported("constant too large");
                }
                let t = self.msl_ty(ty)?;
                let name = format!("c{v}");
                self.locals.push(format!("const {t} {name} = {r};"));
                self.const_names.insert(v, name.clone());
                Ok(name)
            }
            ValueKind::Const(c) => {
                // constants nest (aggregates of aggregates): bound depth and size
                self.const_depth = self.const_depth.saturating_add(1);
                if self.const_depth > 16 {
                    self.const_depth = self.const_depth.saturating_sub(1);
                    return unsupported("constant nesting too deep");
                }
                let r = self.constant(ty, c);
                self.const_depth = self.const_depth.saturating_sub(1);
                let r = r?;
                if r.len() > 1 << 20 {
                    return unsupported("constant too large");
                }
                Ok(r)
            }
            ValueKind::Global(_) | ValueKind::Function(_) => {
                malformed(format!("value {v} is a global"))
            }
        }
    }

    fn constant(&mut self, ty: TypeId, c: &Const) -> Result<String> {
        Ok(match c {
            Const::Undef | Const::Null => self.zero(ty)?,
            Const::Int(x) => match self.ty(ty) {
                Type::Int(1) => if *x & 1 != 0 { "true" } else { "false" }.into(),
                Type::Int(8) => format!("uchar({})", *x as u8),
                Type::Int(16) => format!("ushort({})", *x as u16),
                Type::Int(32) => format!("{}u", *x as u32),
                Type::Int(64) => format!("{}ul", *x as u64),
                _ => return malformed("integer constant of a non-integer type"),
            },
            Const::Float(bits) => match self.ty(ty) {
                Type::Float => float_lit(*bits as u32),
                Type::Half => format!("as_type<half>(ushort(0x{:04x}))", *bits as u16),
                Type::Double => return unsupported("double constants"),
                _ => return malformed("float constant of a non-float type"),
            },
            Const::Aggregate(elems) => {
                let t = self.msl_ty(ty)?;
                let mut parts = Vec::with_capacity(elems.len().min(4096));
                let mut total = 0usize;
                for &e in elems {
                    let p = self.val(e)?;
                    total = total.saturating_add(p.len());
                    if total > 1 << 20 {
                        return unsupported("constant too large");
                    }
                    parts.push(p);
                }
                if matches!(self.ty(ty), Type::Vector { .. }) {
                    format!("{t}({})", parts.join(", "))
                } else {
                    format!("{t}{{{}}}", parts.join(", "))
                }
            }
            Const::Data(d) => {
                let t = self.msl_ty(ty)?;
                let et = match self.ty(ty) {
                    Type::Vector { elem, .. } | Type::Array { elem, .. } => *elem,
                    _ => return malformed("data constant of a scalar"),
                };
                let parts: Vec<String> = d
                    .iter()
                    .map(|&b| self.scalar_bits(et, b))
                    .collect::<Result<_>>()?;
                if matches!(self.ty(ty), Type::Vector { .. }) {
                    format!("{t}({})", parts.join(", "))
                } else {
                    format!("{t}{{{}}}", parts.join(", "))
                }
            }
            other => return unsupported(format!("constant expression {other:?}")),
        })
    }

    fn scalar_bits(&mut self, t: TypeId, b: u64) -> Result<String> {
        Ok(match self.ty(t) {
            Type::Float => float_lit(b as u32),
            Type::Half => format!("as_type<half>(ushort(0x{:04x}))", b as u16),
            Type::Int(1) => if b & 1 != 0 { "true" } else { "false" }.into(),
            Type::Int(8) => format!("uchar({})", b as u8),
            Type::Int(16) => format!("ushort({})", b as u16),
            Type::Int(32) => format!("{}u", b as u32),
            Type::Int(64) => format!("{b}ul"),
            _ => return unsupported("data constant element type"),
        })
    }

    /// Declare value `v`'s local (if it needs one) and return its name.
    pub fn def(&mut self, v: ValueId, ty: TypeId) -> Result<String> {
        let t = self.msl_ty(ty)?;
        self.locals.push(format!("{t} v{v};"));
        Ok(format!("v{v}"))
    }

    fn run(&mut self) -> Result<Translated> {
        // terminators -> structured tree
        let terms: Vec<Term> = self
            .body
            .blocks
            .iter()
            .map(|bb| match bb.insts.last().map(|i| &i.op) {
                Some(Op::Br(t)) => Ok(Term::Br(*t)),
                Some(Op::CondBr { t, f, .. }) => Ok(Term::CondBr(*t, *f)),
                Some(Op::Switch { default, cases, .. }) => {
                    Ok(Term::Switch(*default, cases.clone()))
                }
                Some(Op::Ret(_)) => Ok(Term::Return),
                Some(Op::Unreachable) => Ok(Term::Unreachable),
                _ => malformed("block without a terminator"),
            })
            .collect::<Result<_>>()?;
        let (cfgr, tree) = cfg::structurize(&terms)?;
        if self.kind == ShaderKind::Amplification {
            self.check_dispatch_mesh(&cfgr, &tree)?;
        }
        // pre-pass: globals, handles, resource usage, I/O usage
        self.declare_globals()?;
        self.scan(&cfgr)?;
        self.find_const_tables(&cfgr);
        self.io_setup()?;
        self.declare_resources()?;
        // the body
        let mut ctx_tail = Vec::new();
        // mesh shaders end in a copy-out every thread must reach: returns jump to its block
        let tree = if self.ends_in_epilogue() {
            vec![Stmt::Block {
                follower: MESH_END,
                body: tree,
            }]
        } else {
            tree
        };
        self.emit_list(&tree, &mut ctx_tail, true)?;
        self.assemble()
    }

    /// Record the payload struct type of DispatchMesh / GetMeshPayload (its Metal size).
    pub(crate) fn note_payload(&mut self, t: TypeId) -> Result<()> {
        let (size, _) = self.msl_layout(t, 0)?;
        if size > MAX_PAYLOAD {
            return unsupported(format!("{size}-byte payload (Metal allows 16 KiB)"));
        }
        if self.payload_msl.is_some_and(|p| p != size) {
            return malformed("payload types differ");
        }
        self.payload_msl = Some(size);
        Ok(())
    }

    /// The payload size to report (see [`Translated::payload_bytes`]).
    fn payload_bytes(&self) -> Result<u32> {
        let meta = match self.kind {
            ShaderKind::Amplification => self.sh.info.amp_payload_bytes.unwrap_or(0),
            ShaderKind::Mesh => {
                // a mesh shader that never reads its payload needs none
                if self.payload_msl.is_none() {
                    return Ok(0);
                }
                self.sh.info.mesh.map_or(0, |m| m.payload_bytes)
            }
            _ => return Ok(0),
        };
        if meta > MAX_PAYLOAD {
            return unsupported(format!("{meta}-byte payload (Metal allows 16 KiB)"));
        }
        Ok(meta.max(self.payload_msl.unwrap_or(0)))
    }

    /// (size, alignment) of a value type in Metal's layout (vectors of 3 take 4 slots).
    fn msl_layout(&self, t: TypeId, depth: u32) -> Result<(u32, u32)> {
        if depth > 16 {
            return unsupported("type nesting too deep");
        }
        let too_big = || Error::Unsupported("payload type too large".into());
        let d = depth.saturating_add(1);
        Ok(match self.ty(t) {
            Type::Int(1) | Type::Int(8) => (1, 1),
            Type::Int(16) | Type::Half => (2, 2),
            Type::Int(32) | Type::Float => (4, 4),
            Type::Int(64) | Type::Double => (8, 8),
            Type::Vector { len, elem } => {
                let (e, _) = self.msl_layout(*elem, d)?;
                let n = if *len == 3 { 4 } else { *len };
                let s = n.checked_mul(e).ok_or_else(too_big)?;
                (s, s.max(1))
            }
            Type::Array { len, elem } => {
                let (e, a) = self.msl_layout(*elem, d)?;
                let stride = round_up(e, a).ok_or_else(too_big)?;
                let n = u32::try_from(*len).map_err(|_| too_big())?;
                (n.checked_mul(stride).ok_or_else(too_big)?, a)
            }
            Type::Struct { elems, .. } => {
                let (mut at, mut align) = (0u32, 1u32);
                for e in elems {
                    let (s, a) = self.msl_layout(*e, d)?;
                    at = round_up(at, a)
                        .and_then(|x| x.checked_add(s))
                        .ok_or_else(too_big)?;
                    align = align.max(a);
                    if at > MAX_PAYLOAD {
                        return Err(too_big());
                    }
                }
                (round_up(at, align).ok_or_else(too_big)?, align)
            }
            other => return unsupported(format!("payload member type {other:?}")),
        })
    }

    /// DispatchMesh (amplification shaders) must run once, in code every thread of the group
    /// reaches: its lowering has a threadgroup barrier. Accepted: the call in a block at the
    /// top level of the structured body (not inside an if, loop or breakable block), with no
    /// return before it.
    fn check_dispatch_mesh(&self, cfgr: &cfg::Cfg, tree: &[Stmt]) -> Result<()> {
        let mut calls = Vec::new();
        for (bi, bb) in self.body.blocks.iter().enumerate() {
            if !cfgr.reachable(bi as u32) {
                continue;
            }
            for inst in &bb.insts {
                if let Op::Call { callee, args } = &inst.op
                    && self.dxop(*callee, args)? == Some(crate::ops::DISPATCH_MESH)
                {
                    calls.push(bi as u32);
                }
            }
        }
        let [block] = calls[..] else {
            if calls.is_empty() {
                return Ok(());
            }
            return unsupported("DispatchMesh called more than once");
        };
        for s in tree {
            match s {
                Stmt::Code(b) if *b == block => return Ok(()),
                s if has_return(s) => break,
                _ => {}
            }
        }
        unsupported("DispatchMesh in divergent control flow")
    }

    /// Walk every reachable instruction once before emission: pointer and handle sources,
    /// resource usage (comparison sampling, UAV reads/writes/atomics), atomics on
    /// groupshared memory.
    fn scan(&mut self, cfgr: &cfg::Cfg) -> Result<()> {
        for (bi, bb) in self.body.blocks.iter().enumerate() {
            if !cfgr.reachable(bi as u32) {
                continue;
            }
            for inst in &bb.insts {
                match &inst.op {
                    Op::Call { callee, args } => {
                        if let Some(op) = self.dxop(*callee, args)? {
                            // a mode that is not a constant counts as a group barrier
                            if op == crate::ops::BARRIER
                                && !matches!(args.get(1).and_then(|v| self.const_int(*v)), Some(m) if m & 1 == 0)
                            {
                                self.barrier_blocks.insert(bi as u32);
                            }
                            self.scan_dxop(inst, op, args)?;
                        }
                    }
                    Op::AtomicRmw { ptr, .. } | Op::CmpXchg { ptr, .. } => {
                        self.mark_atomic(*ptr)?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Local arrays used as constant tables (DXC lowers `static const float k[] = {...}` read
    /// at a dynamic index to an alloca filled by stores): a one-dimensional alloca of scalars
    /// whose every reachable store writes a scalar constant at a constant index, the same
    /// constant wherever an index is stored, and whose other uses are only GEPs (first index
    /// 0) loaded from. Such an array becomes a program-scope `constant` array and its stores
    /// vanish: a thread array read at a dynamic index lives in stack memory, a `constant`
    /// one is read through the constant cache. Exact: before its store an element is undef
    /// in LLVM, so reading the constant early is a valid refinement.
    fn find_const_tables(&mut self, cfgr: &cfg::Cfg) {
        use std::collections::hash_map::Entry;
        let reachable = |bi: usize| cfgr.reachable(bi as u32);
        // candidates: allocas of [N x scalar], N <= 4096
        let mut tables: HashMap<ValueId, Vec<Option<ValueId>>> = HashMap::new();
        for (bi, bb) in self.body.blocks.iter().enumerate() {
            if !reachable(bi) {
                continue;
            }
            for inst in &bb.insts {
                if let (Op::Alloca { elem_ty, size, .. }, Some(r)) = (&inst.op, inst.result) {
                    if self.const_int(*size) != Some(1) {
                        continue;
                    }
                    if let Type::Array { len, elem } = self.ty(*elem_ty) {
                        let scalar =
                            matches!(self.ty(*elem), Type::Float | Type::Half | Type::Int(1..=32));
                        if scalar && (1..=4096).contains(len) {
                            tables.insert(r, vec![None; *len as usize]);
                        }
                    }
                }
            }
        }
        if tables.is_empty() {
            return;
        }
        // GEPs into a candidate: gep -> (table, constant index if any)
        let mut geps: HashMap<ValueId, (ValueId, Option<u64>)> = HashMap::new();
        for (bi, bb) in self.body.blocks.iter().enumerate() {
            if !reachable(bi) {
                continue;
            }
            for inst in &bb.insts {
                if let (Op::Gep { ptr, indices, .. }, Some(r)) = (&inst.op, inst.result)
                    && let Some(t) = tables.get(ptr)
                {
                    let len = t.len() as u64;
                    if let [i0, i1] = indices[..]
                        && self.const_int(i0) == Some(0)
                    {
                        let c = self.const_int(i1).and_then(|c| u64::try_from(c).ok());
                        geps.insert(r, (*ptr, c.filter(|&c| c < len)));
                    } else {
                        tables.remove(ptr);
                    }
                }
            }
        }
        let is_scalar_const = |g: &Self, v: ValueId| {
            g.value(v).is_ok_and(|x| {
                matches!(
                    x.kind,
                    ValueKind::Const(Const::Int(_) | Const::Float(_) | Const::Null | Const::Undef)
                )
            })
        };
        let mut bad: HashSet<ValueId> = HashSet::new();
        for (bi, bb) in self.body.blocks.iter().enumerate() {
            if !reachable(bi) {
                continue;
            }
            for inst in &bb.insts {
                match &inst.op {
                    Op::Gep { ptr, indices, .. } if tables.contains_key(ptr) => {
                        // the table itself only as the base; indices are plain values
                        for i in indices {
                            if tables.contains_key(i) || geps.contains_key(i) {
                                bad.insert(*ptr);
                            }
                        }
                    }
                    Op::Load { ptr, .. } if geps.contains_key(ptr) => {}
                    Op::Store { ptr, val, .. } if geps.contains_key(ptr) => {
                        let Some(&(t, ix)) = geps.get(ptr) else {
                            continue;
                        };
                        match ix {
                            Some(ix) if is_scalar_const(self, *val) => {
                                let slot = usize::try_from(ix)
                                    .ok()
                                    .and_then(|i| tables.get_mut(&t)?.get_mut(i));
                                match slot {
                                    Some(Some(prev)) if !self.same_const(*prev, *val) => {
                                        bad.insert(t);
                                    }
                                    Some(Some(_)) => {}
                                    Some(e @ None) => *e = Some(*val),
                                    None => {}
                                }
                            }
                            _ => {
                                bad.insert(t);
                            }
                        }
                        if let Some((vt, _)) = geps.get(val) {
                            bad.insert(*vt);
                        }
                        if tables.contains_key(val) {
                            bad.insert(*val);
                        }
                    }
                    op => {
                        for v in crate::ir::operands(op) {
                            if tables.contains_key(&v) {
                                if !matches!(op, Op::Alloca { .. }) {
                                    bad.insert(v);
                                }
                            } else if let Some((t, _)) = geps.get(&v) {
                                bad.insert(*t);
                            }
                        }
                    }
                }
            }
        }
        for t in &bad {
            tables.remove(t);
        }
        // a table nothing stores to is left alone (reads of undef)
        tables.retain(|_, slots| slots.iter().any(Option::is_some));
        for (g, (t, _)) in geps {
            if tables.contains_key(&t) {
                self.const_table_geps.insert(g);
            }
        }
        for (t, slots) in tables {
            if let Entry::Vacant(e) = self.const_tables.entry(t) {
                e.insert(slots);
            }
        }
    }

    /// Two scalar constants with the same bits.
    fn same_const(&self, a: ValueId, b: ValueId) -> bool {
        if a == b {
            return true;
        }
        match (self.value(a), self.value(b)) {
            (Ok(x), Ok(y)) => x.ty == y.ty && x.kind == y.kind,
            _ => false,
        }
    }

    /// The dx.op opcode of a call, or None for other calls (an error at emission).
    pub fn dxop(&self, callee: ValueId, args: &[ValueId]) -> Result<Option<u32>> {
        let fi = match &self.value(callee)?.kind {
            ValueKind::Function(fi) => *fi,
            _ => return unsupported("indirect call"),
        };
        let name = &self
            .m
            .functions
            .get(fi)
            .ok_or_else(|| Error::Malformed("function index".into()))?
            .name;
        if !name.starts_with("dx.op.") {
            return Ok(None);
        }
        let op = args
            .first()
            .and_then(|a| self.const_int(*a))
            .ok_or_else(|| Error::Malformed(format!("{name} without a constant opcode")))?;
        let op = u32::try_from(op).map_err(|_| Error::Malformed("dx.op opcode".into()))?;
        // every lowering indexes its arguments: the declaration must have them all
        match crate::ops::arg_count(op) {
            Some(n) if args.len() < n => {
                return Err(Error::Malformed(format!(
                    "{name}: {} arguments, {n} expected",
                    args.len()
                )));
            }
            None => return Err(Error::Unsupported(format!("unknown dx.op opcode {op}"))),
            _ => {}
        }
        Ok(Some(op))
    }

    /// The base global of a pointer chain (through GEPs and bitcasts).
    fn ptr_root(&self, mut p: ValueId) -> Result<ValueId> {
        for _ in 0..64 {
            match &self.value(p)?.kind {
                ValueKind::Global(_) => return Ok(p),
                ValueKind::Inst(b, i) => {
                    let inst = self.inst_at(*b, *i)?;
                    match &inst.op {
                        Op::Gep { ptr, .. } => p = *ptr,
                        Op::Cast { val, .. } => p = *val,
                        Op::Alloca { .. } => return Ok(p),
                        _ => return unsupported("pointer from an unsupported instruction"),
                    }
                }
                ValueKind::Const(Const::Gep { ops, .. }) => {
                    p = *ops
                        .first()
                        .ok_or_else(|| Error::Malformed("empty GEP".into()))?
                }
                ValueKind::Const(Const::Cast { val, .. }) => p = *val,
                _ => return unsupported("pointer kind"),
            }
        }
        unsupported("pointer chain too long")
    }

    fn mark_atomic(&mut self, ptr: ValueId) -> Result<()> {
        let root = self.ptr_root(ptr)?;
        if !self.res.atomic_globals.contains(&root) {
            self.res.atomic_globals.push(root);
        }
        Ok(())
    }

    /// Program-scope and function-scope declarations of LLVM globals.
    fn declare_globals(&mut self) -> Result<()> {
        // atomics on groupshared memory need the atomic declaration: scan first
        for bb in &self.body.blocks {
            for inst in &bb.insts {
                if let Op::AtomicRmw { ptr, .. } | Op::CmpXchg { ptr, .. } = &inst.op {
                    self.mark_atomic(*ptr)?;
                }
            }
        }
        let mut used = vec![false; self.m.values.len()];
        // which globals the body uses (directly or through constant GEPs and casts); each
        // constant is walked once (`seen`), so shared operands cost nothing extra. Constant
        // GEPs may sit in the function's own constant block (ids past the module's values:
        // Wicked Engine's surfel GI shader), so `seen` covers those ids too.
        let mut seen = vec![false; self.m.values.len().saturating_add(self.body.values.len())];
        for bb in &self.body.blocks {
            for inst in &bb.insts {
                for v in crate::ir::operands(&inst.op) {
                    self.mark_global_use(v, &mut used, &mut seen);
                }
            }
        }
        for (i, v) in self.m.values.iter().enumerate() {
            let ValueKind::Global(g) = &v.kind else {
                continue;
            };
            if !used.get(i).copied().unwrap_or(false) {
                continue;
            }
            // initializers count against the one output budget
            self.checkpoint()?;
            let name = format!("g{i}");
            let atomic = self.res.atomic_globals.contains(&(i as ValueId));
            match g.addrspace {
                3 => {
                    // groupshared: a threadgroup array declared in the kernel
                    if !self.compute_like() {
                        return unsupported("groupshared memory outside compute");
                    }
                    let d = if atomic {
                        self.atomic_declarator(g.value_ty, &name)?
                    } else {
                        self.declarator(g.value_ty, &name)?
                    };
                    self.locals.push_front(format!("threadgroup {d};"));
                }
                0 => {
                    if atomic {
                        return unsupported("atomics on static memory");
                    }
                    let d = self.declarator(g.value_ty, &name)?;
                    match g.init {
                        Some(init) if g.is_const => {
                            let c = self.init_value(init)?;
                            let _ = writeln!(self.globals, "constant {d} = {c};");
                        }
                        Some(init) => {
                            let c = self.init_value(init)?;
                            self.locals.push(format!("{d} = {c};"));
                        }
                        None => self.locals.push(format!("{d} = {{}};")),
                    }
                }
                s => return unsupported(format!("global in address space {s}")),
            }
            self.ptrs.insert(
                i as ValueId,
                Ptr {
                    lv: name,
                    ty: g.value_ty,
                    space: g.addrspace,
                    atomic,
                    decl_ty: None,
                },
            );
        }
        Ok(())
    }

    /// Mark the globals `v` refers to through constant expressions. Iterative, and each
    /// module value is expanded at most once: a GEP DAG whose operands repeat (k uses of the
    /// previous GEP, 17 levels deep) costs its size, not k^17.
    fn mark_global_use(&self, v: ValueId, used: &mut [bool], seen: &mut [bool]) {
        let mut work = vec![v];
        while let Some(v) = work.pop() {
            let i = v as usize;
            match seen.get_mut(i) {
                Some(s) if !*s => *s = true,
                _ => continue,
            }
            let Ok(val) = self.value(v) else {
                continue;
            };
            match &val.kind {
                ValueKind::Global(_) => {
                    if let Some(u) = used.get_mut(i) {
                        *u = true;
                    }
                }
                ValueKind::Const(Const::Gep { ops, .. }) => work.extend(ops.iter().copied()),
                ValueKind::Const(Const::Cast { val, .. }) => work.push(*val),
                _ => {}
            }
        }
    }

    fn atomic_declarator(&mut self, t: TypeId, name: &str) -> Result<String> {
        let mut dims = String::new();
        let mut cur = t;
        while let Type::Array { len, elem } = self.ty(cur).clone() {
            let _ = write!(dims, "[{len}]");
            cur = elem;
        }
        let base = match self.ty(cur) {
            Type::Int(32) => "atomic_uint",
            Type::Int(64) => return unsupported("64-bit groupshared atomics"),
            _ => return unsupported("atomics on a non-integer groupshared type"),
        };
        Ok(format!("{base} {name}{dims}"))
    }

    /// A global initializer (a constant, rendered as an MSL initializer list for arrays).
    fn init_value(&mut self, v: ValueId) -> Result<String> {
        self.const_depth = self.const_depth.saturating_add(1);
        let r = if self.const_depth > 16 {
            unsupported("initializer nesting too deep")
        } else {
            self.init_value_inner(v)
        };
        self.const_depth = self.const_depth.saturating_sub(1);
        let r = r?;
        if r.len() > 1 << 22 {
            return unsupported("initializer too large");
        }
        Ok(r)
    }

    fn init_value_inner(&mut self, v: ValueId) -> Result<String> {
        let val = self
            .m
            .values
            .get(v as usize)
            .ok_or_else(|| Error::Malformed("init".into()))?;
        let ty = val.ty;
        match (&val.kind, self.ty(ty).clone()) {
            (ValueKind::Const(Const::Aggregate(e)), Type::Array { .. } | Type::Struct { .. }) => {
                let mut parts = Vec::with_capacity(e.len().min(4096));
                let mut total = 0usize;
                for &x in e {
                    let p = self.init_value(x)?;
                    total = total.saturating_add(p.len());
                    if total > 1 << 22 {
                        return unsupported("initializer too large");
                    }
                    parts.push(p);
                }
                Ok(format!("{{{}}}", parts.join(", ")))
            }
            (ValueKind::Const(Const::Data(d)), Type::Array { elem, .. }) => {
                let parts: Vec<String> = d
                    .iter()
                    .map(|&b| self.scalar_bits(elem, b))
                    .collect::<Result<_>>()?;
                Ok(format!("{{{}}}", parts.join(", ")))
            }
            (
                ValueKind::Const(Const::Null | Const::Undef),
                Type::Array { .. } | Type::Struct { .. },
            ) => Ok("{}".into()),
            (ValueKind::Const(c), _) => {
                let c = c.clone();
                self.constant(ty, &c)
            }
            _ => unsupported("global initializer"),
        }
    }

    // ---- statements ----

    fn emit_list(&mut self, list: &[Stmt], _ctx: &mut Vec<()>, tail: bool) -> Result<()> {
        for (i, s) in list.iter().enumerate() {
            let is_tail = tail && i.saturating_add(1) == list.len();
            self.emit_stmt(s, is_tail)?;
        }
        Ok(())
    }

    fn emit_stmt(&mut self, s: &Stmt, tail: bool) -> Result<()> {
        self.checkpoint()?;
        match s {
            Stmt::Code(b) => self.emit_block(*b)?,
            Stmt::Copies(from, to) => self.emit_copies(*from, *to)?,
            Stmt::If { block, then, els } => {
                let cond = self.branch_cond(*block)?;
                self.line(&format!("if ({cond}) {{"));
                self.indent = self.indent.saturating_add(1);
                self.emit_list(then, &mut Vec::new(), tail)?;
                self.indent = self.indent.saturating_sub(1);
                if self.needs_arm(els) {
                    self.line("} else {");
                    self.indent = self.indent.saturating_add(1);
                    self.emit_list(els, &mut Vec::new(), tail)?;
                    self.indent = self.indent.saturating_sub(1);
                }
                self.line("}");
            }
            Stmt::Switch {
                block,
                arms,
                default,
            } => {
                // one flat `if / else if` chain: the arms are siblings, not nested levels
                let (c, t, w) = self.switch_value(*block)?;
                for (i, (vals, body)) in arms.iter().enumerate() {
                    self.checkpoint()?;
                    let mut cond = String::new();
                    for (k, v) in vals.iter().enumerate() {
                        if k > 0 {
                            cond.push_str(" || ");
                        }
                        let _ = write!(cond, "{c} == {t}({})", trunc_to(*v, w));
                    }
                    if i == 0 {
                        self.line(&format!("if ({cond}) {{"));
                    } else {
                        self.line(&format!("}} else if ({cond}) {{"));
                    }
                    self.indent = self.indent.saturating_add(1);
                    self.emit_list(body, &mut Vec::new(), tail)?;
                    self.indent = self.indent.saturating_sub(1);
                }
                if self.needs_arm(default) {
                    self.line("} else {");
                    self.indent = self.indent.saturating_add(1);
                    self.emit_list(default, &mut Vec::new(), tail)?;
                    self.indent = self.indent.saturating_sub(1);
                }
                self.line("}");
            }
            Stmt::Loop { header, body } => {
                self.open(Label::Loop(*header), tail);
                self.line("while (true) {");
                self.indent = self.indent.saturating_add(1);
                // compute kernels of the slot models report a spent budget (the executor
                // binds no sizes table in the root model)
                let report = self.kind == ShaderKind::Compute
                    && !matches!(self.opts.binding, Binding::Root(_));
                // a loop holding a group barrier leaves on the group-uniform counter, so all
                // threads of the group leave at the same head
                let group = !self.barrier_blocks.is_empty() && self.has_group_barrier(body);
                let budget = vmmate_dxbc::msl::loop_budget();
                let head = if group {
                    vmmate_dxbc::msl::loop_budget_group_head(budget, report)
                } else {
                    vmmate_dxbc::msl::loop_budget_head(budget, report)
                };
                if let Some(h) = head {
                    self.uses_spin = true;
                    self.uses_spin_g |= group;
                    self.loop_hits |= report;
                    self.line(h);
                }
                self.emit_list(body, &mut Vec::new(), true)?;
                self.indent = self.indent.saturating_sub(1);
                self.line("}");
                self.close()?;
            }
            Stmt::Block { follower, body } => {
                // The body goes straight into the one output buffer (no nested copy). Whether
                // it needs its `do { } while (false)` wrapper is known only afterwards (a
                // `break` out of it): the opening line is written as `do {` and blanked to
                // spaces of the same length when nothing breaks out.
                self.open(Label::Block(*follower), tail);
                let open_at = self.out.len().saturating_add(self.indent_width());
                self.line("do {");
                self.indent = self.indent.saturating_add(1);
                let r = self.emit_list(body, &mut Vec::new(), true);
                self.indent = self.indent.saturating_sub(1);
                r?;
                let breaks = self.stack.last().map_or(0, |b| b.breaks);
                if breaks == 0 {
                    // nothing leaves the block early: no wrapper needed
                    let end = open_at.saturating_add(4);
                    if self.out.get(open_at..end) == Some("do {") {
                        self.out.replace_range(open_at..end, "    ");
                    }
                } else {
                    self.line("} while (false);");
                }
                self.close()?;
            }
            Stmt::Jump(label) => self.emit_jump(*label, tail)?,
            Stmt::Return(_) | Stmt::Unreachable if self.ends_in_epilogue() => {
                self.emit_jump(Label::Block(MESH_END), tail)?
            }
            Stmt::Return(_) => self.emit_return()?,
            Stmt::Unreachable => self.emit_return()?,
        }
        Ok(())
    }

    /// Whether a loop body calls a thread group barrier anywhere inside, nested loops included.
    fn has_group_barrier(&self, body: &[Stmt]) -> bool {
        // iterative: the tree may be MAX_NEST deep
        let mut work: Vec<&Stmt> = body.iter().collect();
        while let Some(s) = work.pop() {
            match s {
                Stmt::Code(b) if self.barrier_blocks.contains(b) => return true,
                Stmt::If { then, els, .. } => work.extend(then.iter().chain(els)),
                Stmt::Switch { arms, default, .. } => {
                    work.extend(arms.iter().flat_map(|a| a.1.iter()).chain(default));
                }
                Stmt::Loop { body, .. } | Stmt::Block { body, .. } => work.extend(body),
                _ => {}
            }
        }
        false
    }

    /// Whether an else arm has anything to emit (phi copies count only when there are phis).
    fn needs_arm(&self, list: &[Stmt]) -> bool {
        list.iter()
            .any(|x| !matches!(x, Stmt::Copies(..)) || self.has_copies(x))
    }

    fn has_copies(&self, s: &Stmt) -> bool {
        match s {
            Stmt::Copies(from, to) => self.phis_of(*to).iter().any(|p| p.1.contains_key(from)),
            _ => true,
        }
    }

    fn open(&mut self, label: Label, tail: bool) {
        self.stack.push(Breakable {
            label,
            tail_in_parent: tail,
            breaks: 0,
            pending: Vec::new(),
        });
    }

    /// Close a construct: dispatch jumps that pass through it.
    fn close(&mut self) -> Result<()> {
        let b = self
            .stack
            .pop()
            .ok_or_else(|| Error::Malformed("construct stack".into()))?;
        if b.pending.is_empty() {
            return Ok(());
        }
        self.line("if (vmm_jmp != 0u) {");
        self.indent = self.indent.saturating_add(1);
        let parent = self.stack.last().map(|p| p.label);
        let mut propagate = false;
        for t in &b.pending {
            if Some(*t) == parent {
                let id = self.jmp_id(*t);
                let stmt = match t {
                    Label::Block(_) => "break;",
                    Label::Loop(_) => "continue;",
                };
                self.line(&format!("if (vmm_jmp == {id}u) {{ vmm_jmp = 0u; {stmt} }}"));
                if let Some(p) = self.stack.last_mut() {
                    p.breaks = p.breaks.saturating_add(1);
                }
            } else {
                propagate = true;
                if let Some(p) = self.stack.last_mut()
                    && !p.pending.contains(t)
                {
                    p.pending.push(*t);
                }
            }
        }
        if propagate {
            self.line("break;");
            if let Some(p) = self.stack.last_mut() {
                p.breaks = p.breaks.saturating_add(1);
            }
        }
        self.indent = self.indent.saturating_sub(1);
        self.line("}");
        Ok(())
    }

    fn jmp_id(&mut self, l: Label) -> u32 {
        let n = (self.jmp_ids.len() as u32).saturating_add(1);
        *self.jmp_ids.entry(l).or_insert(n)
    }

    fn emit_jump(&mut self, target: Label, tail: bool) -> Result<()> {
        let k = self
            .stack
            .iter()
            .rposition(|b| b.label == target)
            .ok_or_else(|| Error::Malformed(format!("jump to {target:?} outside it")))?;
        let top = self.stack.len().saturating_sub(1);
        // a jump in tail position of its own target is a no-op (falls to the end)
        if k == top && tail {
            return Ok(());
        }
        if k == top {
            match target {
                Label::Block(_) => {
                    self.line("break;");
                    self.count_break();
                }
                Label::Loop(_) => self.line("continue;"),
            }
            return Ok(());
        }
        // break out of the innermost construct lands at the target's end if every construct
        // in between is a block in tail position of its parent
        let inner = self.stack.get(k.saturating_add(1)..).unwrap_or(&[]);
        let n = inner.len();
        let chain_ok = inner.iter().enumerate().all(|(i, b)| {
            b.tail_in_parent && (i.saturating_add(1) == n || matches!(b.label, Label::Block(_)))
        });
        if chain_ok {
            if tail && inner.iter().all(|b| matches!(b.label, Label::Block(_))) {
                // falls through every enclosing block to the target's end anyway
                return Ok(());
            }
            self.line("break;");
            self.count_break();
            return Ok(());
        }
        let id = self.jmp_id(target);
        self.uses_jmp = true;
        self.line(&format!("vmm_jmp = {id}u; break;"));
        self.count_break();
        if let Some(t) = self.stack.last_mut()
            && !t.pending.contains(&target)
        {
            t.pending.push(target);
        }
        Ok(())
    }

    /// A `break` out of the innermost construct.
    fn count_break(&mut self) {
        if let Some(t) = self.stack.last_mut() {
            t.breaks = t.breaks.saturating_add(1);
        }
    }

    /// Instruction `i` of block `b`.
    pub(crate) fn inst_at(&self, b: u32, i: u32) -> Result<&'a Inst> {
        self.body
            .blocks
            .get(b as usize)
            .and_then(|bb| bb.insts.get(i as usize))
            .ok_or_else(|| Error::Malformed(format!("instruction {b}:{i}")))
    }

    /// The terminator of block `block`.
    fn terminator(&self, block: u32) -> Result<&'a Op> {
        self.body
            .blocks
            .get(block as usize)
            .and_then(|b| b.insts.last())
            .map(|i| &i.op)
            .ok_or_else(|| Error::Malformed("empty block".into()))
    }

    fn branch_cond(&mut self, block: u32) -> Result<String> {
        match self.terminator(block)? {
            Op::CondBr { cond, .. } => self.val(*cond),
            _ => malformed("branch condition"),
        }
    }

    /// A switch's value expression, its MSL type and its integer width.
    fn switch_value(&mut self, block: u32) -> Result<(String, String, u32)> {
        match self.terminator(block)? {
            Op::Switch { cond, .. } => {
                let c = self.val(*cond)?;
                let ty = self.type_of(*cond)?;
                let t = self.msl_ty(ty)?;
                Ok((c, t, self.int_width(ty)))
            }
            _ => malformed("switch condition"),
        }
    }

    /// The phis of block `b`, each with its incoming value per predecessor (hashed and
    /// cached: a merge block may have 65k predecessors, each edge looks its values up).
    fn phis_of(&self, b: u32) -> std::rc::Rc<Vec<PhiIn>> {
        if let Some(p) = self.phi_cache.borrow().get(&b) {
            return p.clone();
        }
        let phis: Vec<PhiIn> = self
            .body
            .blocks
            .get(b as usize)
            .map(|bb| {
                bb.insts
                    .iter()
                    .filter_map(|i| match (&i.op, i.result) {
                        (Op::Phi { incoming }, Some(r)) => {
                            let mut m = HashMap::with_capacity(incoming.len());
                            for &(v, from) in incoming {
                                // LLVM lists a predecessor once per edge: the first wins
                                m.entry(from).or_insert(v);
                            }
                            Some((r, m))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let phis = std::rc::Rc::new(phis);
        self.phi_cache.borrow_mut().insert(b, phis.clone());
        phis
    }

    fn emit_copies(&mut self, from: u32, to: u32) -> Result<()> {
        let phis = self.phis_of(to);
        let mut copies: Vec<(ValueId, ValueId)> = Vec::new();
        for (r, inc) in phis.iter() {
            if self.ptrs.contains_key(r) || self.handles.contains_key(r) {
                return unsupported("phi of pointers or handles");
            }
            if let Some(v) = inc.get(&from) {
                copies.push((*r, *v));
            }
        }
        if copies.is_empty() {
            return Ok(());
        }
        let dests: HashSet<ValueId> = copies.iter().map(|c| c.0).collect();
        let needs_temps =
            copies.len() > 1 && copies.iter().any(|(d, s)| dests.contains(s) && s != d);
        if needs_temps {
            let mut temps = Vec::new();
            for (k, (d, s)) in copies.iter().enumerate() {
                let ty = self.type_of(*d)?;
                let t = self.msl_ty(ty)?;
                let e = self.val(*s)?;
                let name = format!("vmm_p{d}_{k}");
                self.line(&format!("{t} {name} = {e};"));
                temps.push((*d, name));
            }
            for (d, name) in temps {
                self.line(&format!("v{d} = {name};"));
            }
        } else {
            for (d, s) in copies {
                if d == s {
                    continue;
                }
                let e = self.val(s)?;
                self.line(&format!("v{d} = {e};"));
            }
        }
        Ok(())
    }

    /// Returns jump to the end of the body, where an epilogue every thread must reach runs
    /// (mesh shaders' copy-out, geometry shader draws' payload and mesh writes).
    fn ends_in_epilogue(&self) -> bool {
        self.kind == ShaderKind::Mesh || self.gsm.is_some() || self.tsm.is_some()
    }

    fn emit_return(&mut self) -> Result<()> {
        let r = self.io.return_stmt.clone();
        self.line(&r);
        Ok(())
    }

    // ---- instructions ----

    fn emit_block(&mut self, b: u32) -> Result<()> {
        let insts = self
            .body
            .blocks
            .get(b as usize)
            .map_or(&[][..], |bb| &bb.insts);
        // all but the terminator
        if let Some((_, rest)) = insts.split_last() {
            for inst in rest {
                self.emit_inst(inst)?;
            }
        }
        Ok(())
    }

    fn emit_inst(&mut self, inst: &Inst) -> Result<()> {
        self.steps = self.steps.saturating_add(1);
        self.checkpoint()?;
        let r = inst.result;
        let ty = inst.ty;
        match &inst.op {
            Op::Phi { .. } => {
                if let Some(r) = r {
                    self.def(r, ty)?;
                }
            }
            Op::Binop { op, l, r: rr, .. } => {
                let e = self.binop(*op, *l, *rr, ty)?;
                self.assign(r, ty, &e)?;
            }
            Op::Cast { op, val } => {
                if matches!(self.ty(ty), Type::Pointer { .. }) {
                    return self.ptr_cast(r, *val, ty);
                }
                let e = self.cast(*op, *val, ty)?;
                self.assign(r, ty, &e)?;
            }
            Op::Cmp { pred, l, r: rr } => {
                let e = self.cmp(*pred, *l, *rr)?;
                self.assign(r, ty, &e)?;
            }
            Op::Select { cond, t, f } => {
                if self.ptrs.contains_key(t) || self.handles.contains_key(t) {
                    return unsupported("select of pointers or handles");
                }
                let c = self.val(*cond)?;
                let a = self.val(*t)?;
                let b = self.val(*f)?;
                let e = if matches!(self.ty(self.type_of(*cond)?), Type::Vector { .. }) {
                    format!("select({b}, {a}, {c})")
                } else {
                    format!("({c} ? {a} : {b})")
                };
                self.assign(r, ty, &e)?;
            }
            Op::ExtractElt { vec, idx } => {
                let v = self.val(*vec)?;
                let i = self.val(*idx)?;
                self.assign(r, ty, &format!("{v}[{i}]"))?;
            }
            Op::InsertElt { vec, elt, idx } => {
                let v = self.val(*vec)?;
                let e = self.val(*elt)?;
                let i = self.val(*idx)?;
                let name = self.def(
                    r.ok_or_else(|| Error::Malformed("insertelement".into()))?,
                    ty,
                )?;
                self.line(&format!("{name} = {v}; {name}[{i}] = {e};"));
            }
            Op::ShuffleVec { a, b, mask } => {
                let e = self.shuffle(*a, *b, *mask, ty)?;
                self.assign(r, ty, &e)?;
            }
            Op::ExtractVal { agg, idx } => {
                let mut e = self.val(*agg)?;
                let mut t = self.type_of(*agg)?;
                for &i in idx {
                    match self.ty(t).clone() {
                        Type::Struct { elems, .. } => {
                            let _ = write!(e, ".f{i}");
                            t = *elems
                                .get(i as usize)
                                .ok_or_else(|| Error::Malformed("extractvalue index".into()))?;
                        }
                        Type::Array { elem, .. } => {
                            let _ = write!(e, "[{i}]");
                            t = elem;
                        }
                        _ => return malformed("extractvalue"),
                    }
                }
                self.assign(r, ty, &e)?;
            }
            Op::InsertVal { agg, val, idx } => {
                let a = self.val(*agg)?;
                let v = self.val(*val)?;
                let name =
                    self.def(r.ok_or_else(|| Error::Malformed("insertvalue".into()))?, ty)?;
                let mut path = String::new();
                let mut t = ty;
                for &i in idx {
                    match self.ty(t).clone() {
                        Type::Struct { elems, .. } => {
                            let _ = write!(path, ".f{i}");
                            t = *elems
                                .get(i as usize)
                                .ok_or_else(|| Error::Malformed("insertvalue index".into()))?;
                        }
                        Type::Array { elem, .. } => {
                            let _ = write!(path, "[{i}]");
                            t = elem;
                        }
                        _ => return malformed("insertvalue"),
                    }
                }
                self.line(&format!("{name} = {a}; {name}{path} = {v};"));
            }
            Op::Alloca { elem_ty, size, .. } => {
                if self.const_int(*size) != Some(1) {
                    return unsupported("dynamic alloca");
                }
                let r = r.ok_or_else(|| Error::Malformed("alloca".into()))?;
                let name = format!("a{r}");
                if let Some(slots) = self.const_tables.get(&r).cloned() {
                    // a constant table: program scope, its stores dropped
                    let Type::Array { elem, .. } = self.ty(*elem_ty).clone() else {
                        return malformed("constant table type");
                    };
                    let mut items = Vec::with_capacity(slots.len());
                    for v in slots {
                        items.push(match v {
                            Some(v)
                                if !matches!(
                                    self.value(v)?.kind,
                                    ValueKind::Const(Const::Undef)
                                ) =>
                            {
                                self.val(v)?
                            }
                            _ => self.zero(elem)?,
                        });
                    }
                    let d = self.declarator(*elem_ty, &name)?;
                    let _ = writeln!(self.globals, "constant {d} = {{{}}};", items.join(", "));
                } else {
                    let d = self.declarator(*elem_ty, &name)?;
                    self.locals.push(format!("{d};"));
                }
                self.ptrs.insert(
                    r,
                    Ptr {
                        lv: name,
                        ty: *elem_ty,
                        space: 0,
                        atomic: false,
                        decl_ty: None,
                    },
                );
            }
            Op::Gep { ptr, indices, .. } => {
                let r = r.ok_or_else(|| Error::Malformed("gep".into()))?;
                let p = self.gep(r, *ptr, indices)?;
                self.ptrs.insert(r, p);
            }
            Op::Load { ptr, .. } => {
                let p = self.ptr(*ptr)?;
                let e = self.load_expr(&p, ty)?;
                self.assign(r, ty, &e)?;
            }
            Op::Store { ptr, .. } if self.const_table_geps.contains(ptr) => {}
            Op::Store { ptr, val, .. } => {
                let p = self.ptr(*ptr)?;
                let v = self.val(*val)?;
                let vt = self.type_of(*val)?;
                self.store(&p, &v, vt)?;
            }
            Op::AtomicRmw { op, ptr, val } => {
                let p = self.ptr(*ptr)?;
                let v = self.val(*val)?;
                let e = self.atomic_rmw(&p, *op, &v, ty)?;
                self.assign(r, ty, &e)?;
            }
            Op::CmpXchg {
                ptr,
                cmp,
                new,
                pair,
            } => {
                let p = self.ptr(*ptr)?;
                if !p.atomic {
                    return malformed("cmpxchg on non-atomic memory");
                }
                let c = self.val(*cmp)?;
                let n = self.val(*new)?;
                let rr = r.ok_or_else(|| Error::Malformed("cmpxchg".into()))?;
                let name = self.def(rr, ty)?;
                let tmp = format!("vmm_cx{rr}");
                self.line(&format!(
                    "uint {tmp} = {c}; bool {tmp}_ok = atomic_compare_exchange_weak_explicit(&{lv}, &{tmp}, {n}, memory_order_relaxed, memory_order_relaxed);",
                    lv = p.lv
                ));
                // a weak exchange may fail spuriously: retry while the value still matches
                self.line(&format!(
                    "while (!{tmp}_ok && {tmp} == {c}) {{ {tmp}_ok = atomic_compare_exchange_weak_explicit(&{lv}, &{tmp}, {n}, memory_order_relaxed, memory_order_relaxed); }}",
                    lv = p.lv
                ));
                if *pair {
                    self.line(&format!("{name}.f0 = {tmp}; {name}.f1 = {tmp}_ok;"));
                } else {
                    self.line(&format!("{name} = {tmp};"));
                }
            }
            Op::Call { callee, args } => match self.dxop(*callee, args)? {
                Some(op) => self.emit_dxop(inst, op, args)?,
                None => {
                    let fi = match &self.value(*callee)?.kind {
                        ValueKind::Function(fi) => *fi,
                        _ => return unsupported("indirect call"),
                    };
                    let name = self
                        .m
                        .functions
                        .get(fi)
                        .map(|f| f.name.clone())
                        .unwrap_or_default();
                    if name.starts_with("llvm.dbg.") || name.starts_with("llvm.lifetime.") {
                        return Ok(());
                    }
                    return unsupported(format!("call to {name}"));
                }
            },
            Op::Fence => {}
            Op::Ret(_) | Op::Br(_) | Op::CondBr { .. } | Op::Switch { .. } | Op::Unreachable => {}
        }
        Ok(())
    }

    /// `vN = expr;` (declaring vN).
    pub fn assign(&mut self, r: Option<ValueId>, ty: TypeId, e: &str) -> Result<()> {
        match r {
            Some(r) => {
                let name = self.def(r, ty)?;
                self.line(&format!("{name} = {e};"));
            }
            None => self.line(&format!("{e};")),
        }
        Ok(())
    }

    fn binop(&mut self, op: BinOp, l: ValueId, r: ValueId, ty: TypeId) -> Result<String> {
        let a = self.val(l)?;
        let b = self.val(r)?;
        let t = self.msl_ty(ty)?;
        let w = self.int_width(ty);
        let is_bool = w == 1;
        Ok(match op {
            BinOp::FAdd => format!("{a} + {b}"),
            BinOp::FSub => format!("{a} - {b}"),
            BinOp::FMul => format!("{a} * {b}"),
            BinOp::FDiv => format!("{a} / {b}"),
            BinOp::FRem => format!("fmod({a}, {b})"),
            BinOp::Add if is_bool => format!("{a} != {b}"),
            BinOp::Sub if is_bool => format!("{a} != {b}"),
            BinOp::Mul if is_bool => format!("{a} && {b}"),
            BinOp::And if is_bool => format!("{a} && {b}"),
            BinOp::Or if is_bool => format!("{a} || {b}"),
            BinOp::Xor if is_bool => format!("{a} != {b}"),
            BinOp::Add => format!("{t}({a} + {b})"),
            BinOp::Sub => format!("{t}({a} - {b})"),
            BinOp::Mul => format!("{t}({a} * {b})"),
            BinOp::And => format!("{t}({a} & {b})"),
            BinOp::Or => format!("{t}({a} | {b})"),
            BinOp::Xor => format!("{t}({a} ^ {b})"),
            BinOp::Shl => format!("{t}({a} << ({b} & {t}({})))", w.saturating_sub(1)),
            BinOp::LShr => format!("{t}({a} >> ({b} & {t}({})))", w.saturating_sub(1)),
            BinOp::AShr => {
                let s = self.signed_ty(ty)?;
                format!("{t}({s}({a}) >> ({b} & {t}({})))", w.saturating_sub(1))
            }
            // D3D: unsigned division by zero gives all ones (quotient and remainder)
            BinOp::UDiv => format!("({b} != {t}(0) ? {t}({a} / {b}) : {t}(~{t}(0)))"),
            BinOp::URem => format!("({b} != {t}(0) ? {t}({a} % {b}) : {t}(~{t}(0)))"),
            BinOp::SDiv => {
                let s = self.signed_ty(ty)?;
                format!("({b} != {t}(0) ? {t}({s}({a}) / {s}({b})) : {t}(~{t}(0)))")
            }
            BinOp::SRem => {
                let s = self.signed_ty(ty)?;
                format!("({b} != {t}(0) ? {t}({s}({a}) % {s}({b})) : {t}(~{t}(0)))")
            }
        })
    }

    fn cast(&mut self, op: CastOp, v: ValueId, to: TypeId) -> Result<String> {
        let from = self.type_of(v)?;
        let e = self.val(v)?;
        let tt = self.msl_ty(to)?;
        let fw = self.int_width(from);
        Ok(match op {
            CastOp::Trunc => {
                if self.int_width(to) == 1 {
                    format!("(({e} & 1) != 0)")
                } else {
                    format!("{tt}({e})")
                }
            }
            CastOp::ZExt => format!("{tt}({e})"),
            CastOp::SExt => {
                if fw == 1 {
                    format!("({e} ? {tt}(~{tt}(0)) : {tt}(0))")
                } else {
                    let sf = self.signed_ty(from)?;
                    let st = self.signed_ty(to)?;
                    format!("{tt}({st}({sf}({e})))")
                }
            }
            CastOp::FpToUi => format!("{tt}({e})"),
            CastOp::FpToSi => {
                let st = self.signed_ty(to)?;
                format!("{tt}({st}({e}))")
            }
            CastOp::UiToFp => {
                if fw == 1 {
                    format!("({e} ? {tt}(1) : {tt}(0))")
                } else {
                    format!("{tt}({e})")
                }
            }
            CastOp::SiToFp => {
                if fw == 1 {
                    format!("({e} ? {tt}(-1) : {tt}(0))")
                } else {
                    let sf = self.signed_ty(from)?;
                    format!("{tt}({sf}({e}))")
                }
            }
            CastOp::FpTrunc | CastOp::FpExt => format!("{tt}({e})"),
            CastOp::Bitcast => {
                if from == to {
                    e
                } else {
                    format!("as_type<{tt}>({e})")
                }
            }
            CastOp::PtrToInt | CastOp::IntToPtr | CastOp::AddrSpaceCast => {
                return unsupported(format!("{op:?}"));
            }
        })
    }

    fn cmp(&mut self, p: Pred, l: ValueId, r: ValueId) -> Result<String> {
        let a = self.val(l)?;
        let b = self.val(r)?;
        let lt = self.type_of(l)?;
        let vector = matches!(self.ty(lt), Type::Vector { .. });
        if p.is_float() {
            let (any, all) = if vector { ("any", "") } else { ("", "") };
            let _ = all;
            let s = match p.0 {
                Pred::FCMP_FALSE => "false".to_string(),
                Pred::FCMP_TRUE => "true".to_string(),
                Pred::FCMP_OEQ => format!("({a} == {b})"),
                Pred::FCMP_OGT => format!("({a} > {b})"),
                Pred::FCMP_OGE => format!("({a} >= {b})"),
                Pred::FCMP_OLT => format!("({a} < {b})"),
                Pred::FCMP_OLE => format!("({a} <= {b})"),
                Pred::FCMP_ONE => format!("(({a} < {b}) || ({a} > {b}))"),
                Pred::FCMP_ORD => format!("(!isnan({a}) && !isnan({b}))"),
                Pred::FCMP_UNO => format!("(isnan({a}) || isnan({b}))"),
                Pred::FCMP_UEQ => format!("!(({a} < {b}) || ({a} > {b}))"),
                Pred::FCMP_UGT => format!("!({a} <= {b})"),
                Pred::FCMP_UGE => format!("!({a} < {b})"),
                Pred::FCMP_ULT => format!("!({a} >= {b})"),
                Pred::FCMP_ULE => format!("!({a} > {b})"),
                Pred::FCMP_UNE => format!("({a} != {b})"),
                _ => return malformed("float predicate"),
            };
            let _ = any;
            return Ok(s);
        }
        let signed = matches!(
            p.0,
            Pred::ICMP_SGT | Pred::ICMP_SGE | Pred::ICMP_SLT | Pred::ICMP_SLE
        );
        let (a, b) = if signed && self.int_width(lt) > 1 {
            let s = self.signed_ty(lt)?;
            (format!("{s}({a})"), format!("{s}({b})"))
        } else {
            (a, b)
        };
        let op = match p.0 {
            Pred::ICMP_EQ => "==",
            Pred::ICMP_NE => "!=",
            Pred::ICMP_UGT | Pred::ICMP_SGT => ">",
            Pred::ICMP_UGE | Pred::ICMP_SGE => ">=",
            Pred::ICMP_ULT | Pred::ICMP_SLT => "<",
            Pred::ICMP_ULE | Pred::ICMP_SLE => "<=",
            _ => return malformed("integer predicate"),
        };
        Ok(format!("({a} {op} {b})"))
    }

    fn shuffle(&mut self, a: ValueId, b: ValueId, mask: ValueId, ty: TypeId) -> Result<String> {
        let at = self.type_of(a)?;
        let n = match self.ty(at) {
            Type::Vector { len, .. } => *len as i64,
            _ => return malformed("shufflevector operand"),
        };
        let ea = self.val(a)?;
        let eb = self.val(b)?;
        let mval = self.value(mask)?.clone();
        let idx: Vec<Option<i64>> = match &mval.kind {
            ValueKind::Const(Const::Data(d)) => d.iter().map(|&x| Some(x as i64)).collect(),
            ValueKind::Const(Const::Aggregate(e)) => e.iter().map(|&x| self.const_int(x)).collect(),
            ValueKind::Const(Const::Null) => vec![
                Some(0);
                match self.ty(mval.ty) {
                    Type::Vector { len, .. } => *len as usize,
                    _ => 0,
                }
            ],
            _ => return unsupported("shufflevector mask"),
        };
        let t = self.msl_ty(ty)?;
        let et = self.m.scalar(ty);
        let mut parts = Vec::new();
        for i in idx {
            parts.push(match i {
                Some(i) if i < n => format!("{ea}[{i}]"),
                Some(i) if i < n.saturating_mul(2) => format!("{eb}[{}]", i.saturating_sub(n)),
                _ => self.zero(et)?,
            });
        }
        Ok(format!("{t}({})", parts.join(", ")))
    }

    // ---- memory ----

    pub fn ptr(&self, v: ValueId) -> Result<Ptr> {
        self.ptr_d(v, 0)
    }

    fn ptr_d(&self, v: ValueId, depth: u32) -> Result<Ptr> {
        if depth > 16 {
            return unsupported("pointer expression nesting");
        }
        if let Some(p) = self.ptrs.get(&v) {
            return Ok(p.clone());
        }
        // constant GEP expressions on globals
        if let Ok(val) = self.value(v)
            && let ValueKind::Const(Const::Gep { ops, .. }) = &val.kind
        {
            let base = *ops.first().ok_or_else(|| Error::Malformed("GEP".into()))?;
            let bp = self.ptr_d(base, depth.saturating_add(1))?;
            let mut lv = bp.lv.clone();
            let mut t = bp.ty;
            if ops.get(1).and_then(|&o| self.const_int(o)) != Some(0) {
                return unsupported("constant GEP with a nonzero first index");
            }
            for &ix in ops.get(2..).unwrap_or(&[]) {
                let k = self
                    .const_int(ix)
                    .ok_or_else(|| Error::Malformed("constant GEP index".into()))?;
                match self.ty(t).clone() {
                    Type::Array { elem, len } => {
                        if k < 0 || k as u64 >= len {
                            return malformed("constant GEP index out of range");
                        }
                        let _ = write!(lv, "[{k}]");
                        t = elem;
                    }
                    Type::Struct { elems, .. } => {
                        let _ = write!(lv, ".f{k}");
                        t = *elems
                            .get(k as usize)
                            .ok_or_else(|| Error::Malformed("struct GEP".into()))?;
                    }
                    _ => return unsupported("constant GEP into a non-aggregate"),
                }
            }
            return Ok(Ptr {
                lv,
                ty: t,
                space: bp.space,
                atomic: bp.atomic,
                decl_ty: None,
            });
        }
        if let Ok(val) = self.value(v)
            && let ValueKind::Const(Const::Cast { val: inner, .. }) = &val.kind
        {
            let mut p = self.ptr_d(*inner, depth.saturating_add(1))?;
            let pointee = self
                .m
                .pointee(val.ty)
                .ok_or_else(|| Error::Malformed("cast".into()))?;
            if pointee != p.ty {
                p.decl_ty = Some(p.ty);
                p.ty = pointee;
            }
            return Ok(p);
        }
        malformed(format!("value {v} is not a known pointer"))
    }

    fn ptr_cast(&mut self, r: Option<ValueId>, v: ValueId, to: TypeId) -> Result<()> {
        let r = r.ok_or_else(|| Error::Malformed("pointer cast".into()))?;
        let mut p = self.ptr(v)?;
        let pointee = self
            .m
            .pointee(to)
            .ok_or_else(|| Error::Malformed("cast".into()))?;
        if pointee != p.ty {
            p.decl_ty = Some(p.decl_ty.unwrap_or(p.ty));
            p.ty = pointee;
        }
        self.ptrs.insert(r, p);
        Ok(())
    }

    fn gep(&mut self, r: ValueId, ptr: ValueId, indices: &[ValueId]) -> Result<Ptr> {
        let base = self.ptr(ptr)?;
        if base.decl_ty.is_some() {
            return unsupported("GEP through a reinterpreted pointer");
        }
        if indices.first().and_then(|&i| self.const_int(i)) != Some(0) {
            return unsupported("GEP with a nonzero first index");
        }
        let mut lv = base.lv.clone();
        let mut t = base.ty;
        for (k, &ix) in indices.iter().enumerate().skip(1) {
            match self.ty(t).clone() {
                Type::Array { elem, len } => {
                    match self.const_int(ix) {
                        Some(c) if c >= 0 && (c as u64) < len => {
                            let _ = write!(lv, "[{c}]");
                        }
                        _ => {
                            // copy the index where the GEP is; clamp to the array
                            let it = self.type_of(ix)?;
                            let e = self.val(ix)?;
                            let name = format!("vmm_i{r}_{k}");
                            let tt = self.msl_ty(it)?;
                            self.locals.push(format!("uint {name};"));
                            let _ = tt;
                            self.line(&format!(
                                "{name} = min(uint({e}), {}u);",
                                len.saturating_sub(1)
                            ));
                            let _ = write!(lv, "[{name}]");
                        }
                    }
                    t = elem;
                }
                Type::Struct { elems, .. } => {
                    let c = self
                        .const_int(ix)
                        .ok_or_else(|| Error::Malformed("struct GEP index".into()))?;
                    let _ = write!(lv, ".f{c}");
                    t = *elems
                        .get(c as usize)
                        .ok_or_else(|| Error::Malformed("struct GEP index".into()))?;
                }
                Type::Vector { elem, len } => {
                    let e = self.val(ix)?;
                    let _ = write!(lv, "[min(uint({e}), {}u)]", len.saturating_sub(1));
                    t = elem;
                }
                _ => return malformed("GEP into a non-aggregate"),
            }
        }
        Ok(Ptr {
            lv,
            ty: t,
            space: base.space,
            atomic: base.atomic,
            decl_ty: None,
        })
    }

    fn load_expr(&mut self, p: &Ptr, ty: TypeId) -> Result<String> {
        let base = if p.atomic {
            format!("atomic_load_explicit(&{}, memory_order_relaxed)", p.lv)
        } else {
            p.lv.clone()
        };
        match p.decl_ty {
            Some(d) if d != ty => {
                let t = self.msl_ty(ty)?;
                let _ = self.msl_ty(d)?;
                Ok(format!("as_type<{t}>({base})"))
            }
            _ => Ok(base),
        }
    }

    fn store(&mut self, p: &Ptr, v: &str, vt: TypeId) -> Result<()> {
        let v = match p.decl_ty {
            Some(d) if d != vt => format!("as_type<{}>({v})", self.msl_ty(d)?),
            _ => v.to_string(),
        };
        if p.atomic {
            self.line(&format!(
                "atomic_store_explicit(&{}, {v}, memory_order_relaxed);",
                p.lv
            ));
        } else {
            self.line(&format!("{} = {v};", p.lv));
        }
        Ok(())
    }

    fn atomic_rmw(&mut self, p: &Ptr, op: crate::ir::RmwOp, v: &str, ty: TypeId) -> Result<String> {
        use crate::ir::RmwOp as R;
        if !p.atomic {
            return malformed("atomicrmw on non-atomic memory");
        }
        if self.int_width(ty) != 32 {
            return unsupported("non-32-bit atomics on groupshared memory");
        }
        let lv = &p.lv;
        let f = |name: &str| format!("atomic_{name}_explicit(&{lv}, {v}, memory_order_relaxed)");
        Ok(match op {
            R::Xchg => f("exchange"),
            R::Add => f("fetch_add"),
            R::Sub => f("fetch_sub"),
            R::And => f("fetch_and"),
            R::Or => f("fetch_or"),
            R::Xor => f("fetch_xor"),
            R::UMax => f("fetch_max"),
            R::UMin => f("fetch_min"),
            R::Max => format!(
                "uint(atomic_fetch_max_explicit((threadgroup atomic_int*)&{lv}, int({v}), memory_order_relaxed))"
            ),
            R::Min => format!(
                "uint(atomic_fetch_min_explicit((threadgroup atomic_int*)&{lv}, int({v}), memory_order_relaxed))"
            ),
            R::Nand => return unsupported("atomic nand"),
        })
    }

    fn assemble(&mut self) -> Result<Translated> {
        self.checkpoint()?;
        let mut s = String::with_capacity(self.total_bytes().saturating_add(4096));
        s.push_str("#include <metal_stdlib>\n#include <simd/simd.h>\nusing namespace metal;\n\n");
        s.push_str(&self.struct_text);
        if !self.struct_text.is_empty() {
            s.push('\n');
        }
        for h in &self.helpers {
            s.push_str(h);
            s.push('\n');
        }
        s.push_str(&self.root_types);
        if self.loop_hits {
            s.push_str(vmmate_dxbc::msl::LOOP_HITS_TYPE);
        }
        s.push_str(&self.res.cb_structs);
        s.push_str(&self.io.struct_text);
        s.push_str(&self.globals);
        let tess = self.tess_entry();
        let entry = match self.kind {
            _ if tess.is_some() => tess.as_ref().map_or("", |t| t.0),
            _ if self.gsm.as_ref().is_some_and(|g| g.object.is_some()) => "vs_object",
            ShaderKind::Geometry => "gs_mesh",
            ShaderKind::Vertex => "vs_main",
            ShaderKind::Pixel => "ps_main",
            ShaderKind::Mesh => "ms_main",
            ShaderKind::Amplification => "as_main",
            _ => "cs_main",
        };
        let qual = match self.kind {
            _ if tess.is_some() => tess.as_ref().map_or(String::new(), |t| t.1.clone()),
            _ if self.gsm.as_ref().is_some_and(|g| g.object.is_some()) => {
                "[[object]] void".to_string()
            }
            ShaderKind::Geometry => "[[mesh]] void".to_string(),
            ShaderKind::Vertex => format!("vertex {}", self.io.ret_type),
            ShaderKind::Pixel if self.io.early_tests => {
                format!("[[early_fragment_tests]] fragment {}", self.io.ret_type)
            }
            ShaderKind::Pixel => format!("fragment {}", self.io.ret_type),
            ShaderKind::Mesh => "[[mesh]] void".to_string(),
            ShaderKind::Amplification => "[[object]] void".to_string(),
            _ => "kernel void".to_string(),
        };
        let mut params = self.io.params.clone();
        params.extend(self.params.iter().cloned());
        if self.loop_hits && !self.res.uav_sizes {
            params.push(format!(
                "constant uint *vmm_uav_sizes [[buffer({})]]",
                vmmate_dxbc::msl::UAV_SIZES_SLOT
            ));
        }
        let _ = writeln!(s, "{qual} {entry}({}) {{", params.join(", "));
        for l in &self.io.prologue {
            let _ = writeln!(s, "    {l}");
        }
        if self.uses_jmp {
            s.push_str("    uint vmm_jmp = 0u;\n");
        }
        if self.uses_spin {
            let b = vmmate_dxbc::msl::loop_budget();
            let table = self.loop_hits.then_some("vmm_uav_sizes");
            let _ = writeln!(s, "    {}", vmmate_dxbc::msl::loop_budget_decl(b, table));
            if self.uses_spin_g {
                let _ = writeln!(s, "    {}", vmmate_dxbc::msl::loop_budget_group_decl(b));
            }
        }
        for l in &self.locals.v {
            let _ = writeln!(s, "    {l}");
        }
        s.push_str(&self.out);
        for l in &self.io.epilogue {
            let _ = writeln!(s, "    {l}");
        }
        s.push_str("}\n");
        if s.len() > self.max_output {
            return unsupported("shader too large to translate (output budget)");
        }
        Ok(Translated {
            source: s,
            entry: entry.to_string(),
            stage: self.kind,
            threads_per_group: match &self.gsm {
                _ if self.tsm.is_some() => [tess::KERNEL_THREADS, 1, 1],
                Some(g) if g.object.is_some() => [g.shape.object_threads(), 1, 1],
                Some(_) => [1, 1, 1],
                None => self.sh.info.num_threads,
            },
            vertex_inputs: self.io.vertex_inputs.clone(),
            constant_buffers: self.res.cb_bindings.clone(),
            resources: self.res.bindings.clone(),
            heap_args: self.res.heap_args,
            texture_records: self.res.texture_records,
            heap_uavs: self.res.heap_uavs,
            dynamic_heap: self.res.dynamic_heap,
            loop_hits: self.loop_hits,
            uses_discard: self.uses_discard,
            writes_depth: self.io.writes_depth,
            payload_bytes: match &self.gsm {
                Some(g) => g.shape.bytes(),
                None => self.payload_bytes()?,
            },
            root_clamped: self.root_clamped,
        })
    }
}

/// The label of a mesh shader's whole body (returns jump to its end).
const MESH_END: u32 = u32::MAX;

/// `x` rounded up to a multiple of `a` (a power of two or 1).
fn round_up(x: u32, a: u32) -> Option<u32> {
    let m = a.max(1).checked_sub(1)?;
    Some(x.checked_add(m)? & !m)
}

/// Whether a statement may return (or end the shader) somewhere inside.
fn has_return(s: &Stmt) -> bool {
    // iterative: the tree may be MAX_NEST deep
    let mut work = vec![s];
    while let Some(s) = work.pop() {
        match s {
            Stmt::Return(_) | Stmt::Unreachable => return true,
            Stmt::If { then, els, .. } => work.extend(then.iter().chain(els)),
            Stmt::Switch { arms, default, .. } => {
                work.extend(arms.iter().flat_map(|a| a.1.iter()).chain(default));
            }
            Stmt::Loop { body, .. } | Stmt::Block { body, .. } => work.extend(body),
            Stmt::Code(_) | Stmt::Copies(..) | Stmt::Jump(_) => {}
        }
    }
    false
}

fn trunc_to(v: i64, w: u32) -> u64 {
    if w >= 64 {
        v as u64
    } else {
        (v as u64) & (1u64 << w).wrapping_sub(1)
    }
}

/// An exact MSL float literal.
pub(crate) fn float_lit(bits: u32) -> String {
    let f = f32::from_bits(bits);
    if f.is_finite() {
        let s = format!("{f:?}");
        // `{:?}` round-trips; MSL parses the decimal with correct rounding
        if s.contains('e') || s.contains('E') {
            format!("as_type<float>(0x{bits:08x}u)")
        } else {
            format!("{s}f")
        }
    } else {
        format!("as_type<float>(0x{bits:08x}u)")
    }
}
