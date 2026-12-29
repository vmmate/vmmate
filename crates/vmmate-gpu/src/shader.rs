//! Shader cache: DXBC -> MSL (vmmate-dxbc) -> Metal function, keyed by the full DXBC
//! bytes, so identical shaders created under different ids translate and compile once.
//! Failures are cached too (a hostile stream cannot make us recompile a bad shader).
//!
//! What a shader binds comes from the translator (`Translated::resources` / `inputs`),
//! never from scanning MSL text.
//!
//! Compilation is lazy. Translation (fast: ~0.1-0.5 ms) happens at CreateShader, so its
//! metadata and errors are immediate; the Metal compile (newLibraryWithSource:, ~50 ms
//! uncached natively, ~150 ms under Rosetta in Wine) happens when a pipeline first needs
//! the function. Apps create far more shaders than they draw with: OBS creates 143 at
//! startup and builds one pipeline, so compiling at creation cost it 18.7 s of its app
//! thread (window 33 s -> 7 s with lazy compiles; compile threads got 14.6 s, as they
//! competed with the app for the CPU).

use crate::ExecError;
use crate::bind::{RAW_UAV_SLOTS, UAV_SLOTS, UavSlotKind};
use crate::prewarm::BuildSlot;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::msl::gs::{GsInfo, InputTopology, ObjectConfig};
use vmmate_dxbc::msl::{
    CBUFFER_SLOT_BASE, ComponentType, MAX_THREADS_PER_GROUP, TextureKind, UAV_BUFFER_SLOT_BASE,
    UAV_SIZES_SLOT, UAV_TEXTURE_SLOT_BASE, VertexInput,
};
use vmmate_gpucmd::cmd::ShaderStage;
use vmmate_gpucmd::coldcompile;
use vmmate_gpucmd::libbatch;
use vmmate_metal::{ComputePipeline, Device, Function, Library, TextureType};

/// `VMMATE_GPU_PROFILE` set: log each shader compile's timings to stderr.
pub(crate) fn profiling() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var_os("VMMATE_GPU_PROFILE").is_some())
}

/// `VMMATE_DXBC_NEXT`: translate the DXBC classes that used to be refused
/// (default on; `=0` is the kill switch, `=1` on, any other value
/// is ignored as the controller drops it; docs/designs/dxbc-refusals.md): append/consume counters
/// (`vmmate_dxbc::msl::Options::append_consume`) and isoline hull / domain shaders
/// (`vmmate_dxbc::msl::tess::describe_with`; their draws take tess.rs's isoline path over
/// `vmmate_dxbc::msl::tess::translate_isoline`). D3D11 counters: compute.rs module docs.
pub(crate) fn dxbc_next() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| next_on(vmmate_brand::var("VMMATE_DXBC_NEXT").ok().as_deref()))
}

/// [`dxbc_next`] when unset or set to an ignored value.
const DXBC_NEXT_DEFAULT: bool = true;

/// `0` off, `1` on, anything else (unset included) [`DXBC_NEXT_DEFAULT`]: the same reading as
/// through the controller, which forwards digits only.
fn next_on(v: Option<&str>) -> bool {
    match v {
        Some("0") => false,
        Some("1") => true,
        _ => DXBC_NEXT_DEFAULT,
    }
}

#[cfg(test)]
mod next_tests {
    use super::{DXBC_NEXT_DEFAULT, next_on};

    /// The flip: unset is on, `=0` is the kill switch, and values the controller would not
    /// forward (or other digits) leave the default.
    #[test]
    fn unset_is_on_and_zero_kills_it() {
        const { assert!(DXBC_NEXT_DEFAULT) };
        assert!(next_on(None));
        assert!(next_on(Some("1")));
        assert!(!next_on(Some("0")));
        for v in ["", "off", "false", "00", "2"] {
            assert_eq!(next_on(Some(v)), DXBC_NEXT_DEFAULT, "{v:?} is ignored");
        }
    }
}

/// The process's `dxbc-next:` route line counts (vmmate-gpucmd `dxbcnext`): DXBC shaders made
/// under [`dxbc_next`] by stage ([`counted`]), isoline draws (tess.rs); printed at the last
/// executor's release (`Executor`'s drop).
pub(crate) static DXBC_NEXT_ROUTE: vmmate_gpucmd::dxbcnext::Route =
    vmmate_gpucmd::dxbcnext::Route::new();

/// `VMMATE_MSL_OPT` and its per-optimisation switches (docs/designs/msl-codegen.md): the
/// codegen optimisations both translators apply, read once per process. `MslOpt::HWLD` stays
/// in only once the HWLD self-test has passed (`selftest::hwld`, run by `Executor::new` before
/// any shader is translated); before it or after a failure the guarded forms are used.
pub fn msl_opt() -> vmmate_dxbc::msl::MslOpt {
    use vmmate_dxbc::msl::MslOpt;
    let mut o = msl_switches();
    if o.has(MslOpt::HWLD) && crate::selftest::hwld_known() != Some(true) {
        o.0 &= !MslOpt::HWLD;
    }
    o
}

/// The switches' set as the environment selects it (HWLD before the self-test's say).
pub(crate) fn msl_switches() -> vmmate_dxbc::msl::MslOpt {
    static OPT: OnceLock<vmmate_dxbc::msl::MslOpt> = OnceLock::new();
    *OPT.get_or_init(|| vmmate_dxbc::msl::MslOpt::from_vars(|k| std::env::var(k).ok()))
}

/// Constant buffer slots per stage.
pub const CB_SLOTS: usize = 14;

pub type Built = Result<(Library, Function), String>;

/// A shader's compiled variants by what selects them: pixel functions by (sample mask,
/// dual-source blending), mesh functions by (vertex shader index, draw topology), and so on.
/// Each compiles once, outside the list's lock, so a draw needing one variant never waits for a
/// worker compiling another, and one waiting for the same variant raises the workers' QoS.
pub(crate) struct Variants<K> {
    list: Mutex<Vec<(K, VariantSlot)>>,
}

/// One variant's build, shared by the threads that need it.
type VariantSlot = Arc<BuildSlot<Arc<Built>>>;

impl<K> Default for Variants<K> {
    fn default() -> Self {
        Variants {
            list: Mutex::new(Vec::new()),
        }
    }
}

impl<K: PartialEq + Clone> Variants<K> {
    /// The variant for `key`, compiled by `f` if no thread has claimed it.
    fn get_or_build(&self, key: &K, f: impl FnOnce() -> Built) -> Result<Arc<Built>, String> {
        let slot = {
            let mut v = self.list.lock().map_err(|_| "poisoned".to_string())?;
            match v.iter().find(|(k, _)| k == key) {
                Some((_, s)) => s.clone(),
                None => {
                    let s = Arc::new(BuildSlot::new());
                    v.push((key.clone(), s.clone()));
                    s
                }
            }
        };
        let _wait = slot.get().is_none().then(LibWait::start);
        Ok(slot.get_or_build(|| Arc::new(f())).clone())
    }
}

std::thread_local! {
    /// This thread's library compiles and waits: (nesting depth, microseconds of the outermost).
    static LIB_WAIT: std::cell::Cell<(u32, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Microseconds this thread spent compiling or waiting for Metal libraries (a function or one of
/// its variants), nested ones counted once (startup-pipelines.md: the `startup-pipes:` line's
/// `lib_wait_ms` is the executor's share inside pipeline builds).
pub(crate) fn lib_wait_us() -> u64 {
    LIB_WAIT.with(|c| c.get().1)
}

/// Times one library compile or wait on this thread (`lib_wait_us`).
struct LibWait(std::time::Instant);

impl LibWait {
    fn start() -> LibWait {
        LIB_WAIT.with(|c| {
            let (d, t) = c.get();
            c.set((d.saturating_add(1), t));
        });
        LibWait(std::time::Instant::now())
    }
}

impl Drop for LibWait {
    fn drop(&mut self) {
        let us = self.0.elapsed().as_micros() as u64;
        LIB_WAIT.with(|c| {
            let (d, t) = c.get();
            let d = d.saturating_sub(1);
            c.set((d, if d == 0 { t.saturating_add(us) } else { t }));
        });
    }
}

/// Compile time accounting (shared by the cache's shaders and the translation workers).
#[derive(Default)]
struct Timing {
    msl_compile_us: AtomicU64,
    /// Distinct shaders translated (or read from the disk cache), and the translation time.
    translated: AtomicU64,
    translate_us: AtomicU64,
    /// Library compiles on prewarm workers and on other threads (the executor, mostly), their
    /// time in microseconds, and those under [`FAST_COMPILE_US`] (startup-compile.md).
    worker_libs: AtomicU64,
    worker_us: AtomicU64,
    exec_libs: AtomicU64,
    exec_us: AtomicU64,
    fast_libs: AtomicU64,
    /// Distinct bytecodes whose translation failed: DXBC, DXIL, and of both the ones refused
    /// for append/consume counters (the completeness stats line, OBS1).
    failed_dxbc: AtomicU64,
    failed_dxil: AtomicU64,
    failed_append: AtomicU64,
    /// The executor's first need of each shader's library (the `cold-compile:` line,
    /// docs/designs/cold-compile.md): found built, being compiled by another thread (and the
    /// time those calls waited), or unclaimed (the executor compiled it); and the time from the
    /// shader's creation to that need by `vmmate_gpucmd::coldcompile::lead_bucket`.
    need_built: AtomicU64,
    need_wait: AtomicU64,
    need_self: AtomicU64,
    wait_us: AtomicU64,
    lead: [AtomicU64; coldcompile::LEAD_BUCKETS],
    /// Library compiles in flight in this cache (one executor's), on any thread (a leaf lock, two
    /// takes per compile).
    inflight: Mutex<coldcompile::Inflight>,
}

/// Microseconds since this process first asked (the in-flight tracker's and the cold phase's
/// clock).
pub(crate) fn now_us() -> u64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// A library compile shorter than this was served from Metal's compiler cache (a cold one takes
/// 10-200 ms).
pub(crate) const FAST_COMPILE_US: u64 = 2000;

impl Timing {
    fn add_translate(&self, start: std::time::Instant) {
        let us = start.elapsed().as_micros() as u64;
        self.translate_us.fetch_add(us, Ordering::Relaxed);
    }

    /// The executor's first need of a library created at `born`, as its `get_or_build` ended:
    /// found built, compiled on this thread, or waited for (`wait`, counted into `wait_us`).
    fn need(&self, found: Need, born: std::time::Instant) {
        let n = match found {
            Need::Built => &self.need_built,
            Need::Compiled => &self.need_self,
            Need::Waited(us) => {
                self.wait_us.fetch_add(us, Ordering::Relaxed);
                &self.need_wait
            }
        };
        n.fetch_add(1, Ordering::Relaxed);
        let lead = born.elapsed().as_micros() as u64;
        self.lead[coldcompile::lead_bucket(lead)].fetch_add(1, Ordering::Relaxed);
    }

    fn inflight(&self, f: impl FnOnce(&mut coldcompile::Inflight, u64)) {
        if let Ok(mut g) = self.inflight.lock() {
            f(&mut g, now_us());
        }
    }
}

/// What the executor's first need of a library found (`Timing::need`).
enum Need {
    Built,
    Compiled,
    Waited(u64),
}

std::thread_local! {
    /// This thread compiled a library since the flag was last cleared (`Shader::compile_now`).
    static COMPILED_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One library compile in flight (`Timing::inflight`), left on every way out.
struct InFlight<'a>(&'a Timing);

impl<'a> InFlight<'a> {
    fn enter(t: &'a Timing) -> InFlight<'a> {
        t.inflight(|f, now| f.enter(now));
        InFlight(t)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.inflight(|f, now| f.exit(now));
    }
}

/// [`Shader::unsupported`]'s one value so far (a cached record keeps it as a flag).
const MS_TEXTURE_ARRAYS: &str = "multisampled texture arrays";

/// A translated shader (shared by every id created from the same DXBC); its Metal
/// function is compiled on first use (see the module docs).
pub struct Shader {
    /// Unique per distinct DXBC (pipeline cache key part; never reused).
    pub index: u32,
    /// The bytecode's hash and length: how pipeline manifests name it (`prewarm`).
    pub sref: vmmate_gpucmd::manifest::ShaderRef,
    /// Compute shaders: already put in the process's pipeline manifest.
    pub(crate) recorded: std::sync::atomic::AtomicBool,
    /// Its translation (or disk cache read) time, microseconds (FC1: 0 while
    /// `vmmate_metal::timing` is off).
    pub(crate) translate_us: u64,
    pub stage: ShaderStage,
    /// Vertex shaders: the inputs the input layout must feed (bound at
    /// `[[attribute(input.attribute)]]`).
    pub inputs: Vec<VertexInput>,
    /// Constant buffer slots the shader reads (bit n = cb n at buffer(16 + n)).
    pub cbuffers: u16,
    /// Bytes each read constant buffer must provide (declared float4s * 16).
    pub cb_bytes: [u32; CB_SLOTS],
    /// Texture slots it samples/loads (bit n = texture(n)).
    pub textures: u128,
    /// (register, Metal texture type) of every texture the shader declares.
    pub texture_types: Vec<(u8, TextureType)>,
    /// Declared textures whose view returns uint / sint (the rest return float): the
    /// type of the zero texture bound to such a slot when the app leaves it empty.
    pub uint_textures: u128,
    pub sint_textures: u128,
    /// Textures sampled with comparison (must be bound to depth-format textures).
    pub depth_textures: u128,
    /// Sampler slots it uses (bit n = sampler(n)).
    pub samplers: u16,
    /// Samplers declared in comparison mode (need comparison sampler states).
    pub comparison_samplers: u16,
    /// (texture register, sampler register) of every sample, gather and lod (DXBC only; empty
    /// for DXIL): which textures each sampler slot reads (the A8 border remap, `a8border`).
    pub sample_pairs: Vec<(u8, u8)>,
    /// Vertex shaders: writes SV_RenderTargetArrayIndex (layered rendering).
    pub writes_layer: bool,
    /// Vertex shaders: writes SV_ViewportArrayIndex (only then are several viewports sent).
    pub writes_viewport: bool,
    /// Pixel shaders: bit n = SV_Target n is written.
    pub color_outputs: u8,
    /// Pixel shaders: writes SV_Depth / SV_DepthGreaterEqual / SV_DepthLessEqual.
    pub writes_depth: bool,
    /// UAV slots it declares (register, how it accesses them); any stage may declare them.
    pub uavs: Vec<(u8, UavSlotKind)>,
    /// UAV slots of `uavs` that may stay unbound: typed array elements past the first (the
    /// shader indexes them, D3D leaves unbound descriptors undefined; Metal only needs the
    /// elements it reads).
    pub optional_uavs: u32,
    /// It reads the raw/structured UAV size array (`UAV_SIZES_SLOT`).
    pub uav_sizes: bool,
    /// Compute shaders whose loops report a spent loop budget (`loophits`): the sizes
    /// table (`uav_sizes` is set too) carries the GPU address of the shader's hit word at
    /// `vmmate_dxbc::msl::LOOP_HITS_WORD`.
    pub loop_hits: bool,
    /// Raw / structured UAVs whose append / consume counter it updates (bit n = u n's, a
    /// `device atomic_uint *` at `[[buffer(UAV_COUNTER_SLOT_BASE + n)]]`, n < 8; DXIL only:
    /// the DXBC translator rejects counters).
    pub uav_counters: u8,
    /// DXIL raw / structured SRVs read through buffers (vmmate-dxil `Options::srv_buffers`):
    /// (SRV slot t#, buffer slot). The view's bytes bind at the buffer slot and their size at
    /// that index of the sizes table (`UAV_SIZES_SLOT`, sent whenever this is non-empty);
    /// these slots are not in `textures` / `texture_types`.
    pub srv_buffers: Vec<(u8, u8)>,
    /// Compute shaders: threads per thread group (dcl_thread_group); mesh and amplification
    /// shaders: their numthreads (at most 128 threads, D3D12's limit).
    pub threads: [u32; 3],
    /// Mesh and amplification shaders: the translation without its MSL, for the payload link
    /// of the pipelines they form ([`link_mesh`]).
    pub(crate) mesh_link: Option<Box<vmmate_dxil::Translated>>,
    /// A resource kind the executor cannot bind yet (reported at draw time, like D3D).
    pub unsupported: Option<&'static str>,
    /// DXIL with heap ranges (protocol 1.19): reads `VmmHeapArgs` at buffer(29) (`dheap`);
    /// `heap_uavs`: it may write through UAV records.
    pub heap_args: bool,
    pub heap_uavs: bool,
    /// Its render functions (the base function and the vertex / pixel variants) read the
    /// SRV textures through a texture record at buffer(`TEXTURE_RECORD_SLOT`), one
    /// `MTLResourceID` per entry of `texture_types` in order (`VMMATE_GPU_RECORDS`,
    /// metal4-encoding.md section 10); object, mesh and tessellation variants never do.
    pub tex_record: bool,
    entry: std::borrow::Cow<'static, str>,
    /// A DXIL (Shader Model 6) shader, translated by vmmate-dxil with the slot binding model:
    /// its only variant is the pixel function writing alpha into red (A8-as-R8 targets); no
    /// point size, sample mask, dual source or reinterpreted inputs yet.
    pub dxil: bool,
    /// Compute shaders: the pipeline, built with the function on first dispatch.
    compute: BuildSlot<Result<ComputePipeline, String>>,
    /// DXBC compute shaders: the options their MSL was translated with, which the AIR
    /// translation must use too (`air`; None for DXIL and the other stages).
    air_opts: Option<vmmate_dxbc::msl::Options>,
    /// The MSL until the first use compiles it.
    pending: Mutex<Option<String>>,
    built: BuildSlot<Built>,
    /// When the executor created its bytecode (in order or run ahead; before any translation), and
    /// whether a thread that is not a prewarm worker needed its library yet (`Timing::need`).
    born: std::time::Instant,
    needed: AtomicBool,
    /// A library batch it was in was refused, or did not serve it: it compiles alone from now on.
    batch_failed: AtomicBool,
    timing: Arc<Timing>,
    /// The bytecode, for variants (compiled on first use): the point-list vertex function,
    /// pixel functions with a sample mask.
    dxbc: Box<[u8]>,
    /// Vertex variants by options (point size, input types the layout reinterprets).
    vertex_variants: Variants<vmmate_dxbc::msl::Options>,
    masked: Variants<(u32, bool, u8, bool)>,
    /// Geometry shaders: their declarations (input primitive, output, instances).
    pub gs: Option<GsInfo>,
    /// Vertex shaders: object functions for geometry shader draws, by configuration.
    object_variants: Variants<ObjectConfig>,
    /// Geometry shaders: mesh functions by (vertex shader, draw topology).
    mesh_variants: Variants<(u32, InputTopology)>,
    /// DXIL shaders: the translation options (slot map), for the geometry shader draw
    /// variants (object and mesh functions) translated later.
    dxil_opts: Option<vmmate_dxil::Options>,
    /// Lazily analyzed G-COVER metadata (boxed to keep inline size at 16 B when
    /// `VMMATE_TBDR_COVER` is off; computed once on first G-COVER query; RP2 L3).
    cover: std::sync::OnceLock<Box<vmmate_dxbc::cover::ShaderCover>>,
}

// The disk cache record's codes (vmmate-xlate record.rs): stages, component classes, Metal
// texture types.
const _: () = assert!(CB_SLOTS == vmmate_xlate::record::CB_SLOTS);
const STAGES: [ShaderStage; 6] = [
    ShaderStage::Vertex,
    ShaderStage::Pixel,
    ShaderStage::Compute,
    ShaderStage::Geometry,
    ShaderStage::Hull,
    ShaderStage::Domain,
];
const COMPONENTS: [ComponentType; 3] = [
    ComponentType::Float,
    ComponentType::Uint,
    ComponentType::Sint,
];
const TEXTURE_TYPES: [TextureType; 7] = [
    TextureType::D2,
    TextureType::D2Array,
    TextureType::D2Multisample,
    TextureType::Cube,
    TextureType::CubeArray,
    TextureType::D3,
    TextureType::TextureBuffer,
];
const TEXTURE_TYPES_U8: [u8; 7] = {
    let mut v = [0u8; 7];
    let mut i = 0;
    while i < 7 {
        v[i] = TEXTURE_TYPES[i] as u8;
        i += 1;
    }
    v
};

fn stage_code(s: ShaderStage) -> u8 {
    STAGES
        .iter()
        .position(|&x| x == s)
        .unwrap_or(u8::MAX as usize) as u8
}

fn stage_of(c: u8) -> Option<ShaderStage> {
    STAGES.get(c as usize).copied()
}

fn component_code(c: ComponentType) -> u8 {
    COMPONENTS.iter().position(|&x| x == c).unwrap_or(0) as u8
}

fn component_of(c: u8) -> Option<ComponentType> {
    COMPONENTS.get(c as usize).copied()
}

fn texture_type_of(c: u8) -> Option<TextureType> {
    TEXTURE_TYPES.into_iter().find(|&t| t as u8 == c)
}

pub(crate) fn build(dev: &Device, source: &str, entry: &str) -> Built {
    let library = dev.compile(source).map_err(|e| format!("msl: {e}"))?;
    let function = library.function(entry)?;
    Ok((library, function))
}

/// Whether Metal's cache is cold for this process (`libbatch::Gate`, fed by every single base
/// library compile): library batches form only while it is open.
static BATCH_GATE: libbatch::Gate = libbatch::Gate::new();

/// Whether a library-lane job leads a batch (`libbatch::Gate::lead`: the gate is open, and this
/// is not a probe that compiles alone).
pub(crate) fn batch_lead() -> bool {
    BATCH_GATE.lead()
}

/// The `lib-batch:` line's counters (`libbatch::Totals`), for the whole process.
pub(crate) struct BatchCounters {
    pub(crate) batches: AtomicU64,
    pub(crate) members: AtomicU64,
    pub(crate) fallbacks: AtomicU64,
    pub(crate) batch_us: AtomicU64,
    pub(crate) backfill_queued: AtomicU64,
    pub(crate) backfilled: AtomicU64,
    /// Backfill compiles queued and not run yet: the line prints again each time it drains to 0.
    pub(crate) backfill_left: AtomicU64,
}

pub(crate) static BATCH: BatchCounters = BatchCounters {
    batches: AtomicU64::new(0),
    members: AtomicU64::new(0),
    fallbacks: AtomicU64::new(0),
    batch_us: AtomicU64::new(0),
    backfill_queued: AtomicU64::new(0),
    backfilled: AtomicU64::new(0),
    backfill_left: AtomicU64::new(0),
};

impl BatchCounters {
    /// `n` backfill compiles were queued.
    pub(crate) fn queued(&self, n: usize) {
        self.backfill_queued.fetch_add(n as u64, Ordering::Relaxed);
        self.backfill_left.fetch_add(n as u64, Ordering::AcqRel);
    }

    /// One ran; true when it was the last one queued.
    pub(crate) fn ran_backfill(&self) -> bool {
        self.backfilled.fetch_add(1, Ordering::Relaxed);
        self.backfill_left.fetch_sub(1, Ordering::AcqRel) == 1
    }
}

/// The `lib-batch:` line now.
pub(crate) fn batch_line() -> String {
    let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let t = libbatch::Totals {
        batches: ld(&BATCH.batches),
        members: ld(&BATCH.members),
        fallbacks: ld(&BATCH.fallbacks),
        batch_us: ld(&BATCH.batch_us),
        backfill_queued: ld(&BATCH.backfill_queued),
        backfilled: ld(&BATCH.backfilled),
    };
    libbatch::line(BATCH_GATE.state(), &t)
}

/// A shader's base-function compile held for a library batch ([`Shader::batch_claim`]): its slot is
/// claimed and its MSL taken out. Dropped unfilled, it puts the MSL back and gives the claim up, so
/// the shader compiles on its own as before (a draw waiting on the slot then builds it).
pub(crate) struct BatchMember {
    shader: Arc<Shader>,
    source: Option<String>,
    /// [`vmmate_metal::compile_class`] of its MSL: a batch holds one class.
    pub(crate) class: u8,
}

impl BatchMember {
    /// Bytes of its MSL (what [`libbatch::fit`] counts).
    pub(crate) fn source_len(&self) -> usize {
        self.source.as_ref().map_or(0, String::len)
    }

    fn fill(mut self, built: Built) {
        self.source = None;
        self.shader.built.fill_claimed(|| built);
    }

    /// Compiles it as its own library, as without batching.
    fn compile_alone(mut self, dev: &Device) {
        if let Some(s) = self.source.take()
            && let Ok(mut p) = self.shader.pending.lock()
        {
            *p = Some(s);
        }
        let shader = self.shader.clone();
        shader.built.fill_claimed(|| shader.compile_library(dev));
    }
}

impl Drop for BatchMember {
    fn drop(&mut self) {
        let Some(s) = self.source.take() else {
            return;
        };
        if let Ok(mut p) = self.shader.pending.lock() {
            *p = Some(s);
        }
        self.shader.built.release_claim();
    }
}

/// Compiles `members` (one class, from [`Shader::batch_claim`], that [`libbatch::fit`]) as one
/// library and gives each its function. Returns the MSL of the members the batch served (what the
/// backfill recompiles one by one after the cold phase, so that Metal's cache holds each shader
/// under its own source for the next launch) and, per member, whether it is built. A member that
/// is not was given back unbuilt and never batches again: its batch was refused, or its function
/// is missing or named otherwise. The caller queues its job again, so those compile alone and in
/// parallel on the workers, each shader's error its own. A lone member compiles alone here.
pub(crate) fn compile_batch(dev: &Device, members: Vec<BatchMember>) -> (Vec<String>, Vec<bool>) {
    if members.len() < 2 {
        let n = members.len();
        for m in members {
            m.compile_alone(dev);
        }
        return (Vec::new(), vec![true; n]);
    }
    let give_back = |members: Vec<BatchMember>| {
        let n = members.len();
        for m in members {
            m.shader.batch_failed.store(true, Ordering::Relaxed);
        }
        (Vec::new(), vec![false; n])
    };
    let merged = {
        let parts: Vec<(&str, &str)> = members
            .iter()
            .map(|m| (m.source.as_deref().unwrap_or(""), &*m.shader.entry))
            .collect();
        libbatch::merge(&parts)
    };
    let Some(merged) = merged else {
        BATCH.fallbacks.fetch_add(1, Ordering::Relaxed);
        return give_back(members);
    };
    let timing = members[0].shader.timing.clone();
    let _pool = vmmate_metal::Pool::new();
    let start = std::time::Instant::now();
    let lib = {
        let _in = InFlight::enter(&timing);
        dev.compile(&merged)
    };
    let us = start.elapsed().as_micros() as u64;
    timing.msl_compile_us.fetch_add(us, Ordering::Relaxed);
    timing.worker_libs.fetch_add(1, Ordering::Relaxed);
    timing.worker_us.fetch_add(us, Ordering::Relaxed);
    BATCH.batch_us.fetch_add(us, Ordering::Relaxed);
    if profiling() {
        eprintln!(
            "vmmate-gpu: library batch of {} shaders ({} bytes MSL) compiled in {us} us: {}",
            members.len(),
            merged.len(),
            lib.as_ref().map_or_else(|e| e.as_str(), |_| "ok"),
        );
    }
    let Ok(lib) = lib else {
        BATCH.fallbacks.fetch_add(1, Ordering::Relaxed);
        return give_back(members);
    };
    BATCH.batches.fetch_add(1, Ordering::Relaxed);
    let mut backfill = Vec::with_capacity(members.len());
    let mut built = Vec::with_capacity(members.len());
    for (i, m) in members.into_iter().enumerate() {
        let name = libbatch::member_name(i, &m.shader.entry);
        match lib.function(&name) {
            Ok(f) if f.name() == name => {
                BATCH.members.fetch_add(1, Ordering::Relaxed);
                backfill.extend(m.source.clone());
                m.fill(Ok((lib.clone(), f)));
                built.push(true);
            }
            _ => {
                m.shader.batch_failed.store(true, Ordering::Relaxed);
                built.push(false);
            }
        }
    }
    (backfill, built)
}

impl Shader {
    /// Lazily analyzed G-COVER metadata (computed once on first G-COVER query; zero cost
    /// when `VMMATE_TBDR_COVER` is off). DXIL shaders conservatively return `Unprovable`
    /// / `PsCover::CONSERVATIVE` until SM6 coverage analysis is added.
    pub fn cover(&self) -> &vmmate_dxbc::cover::ShaderCover {
        self.cover
            .get_or_init(|| {
                Box::new(if self.dxil {
                    match self.stage {
                        ShaderStage::Pixel => vmmate_dxbc::cover::ShaderCover::Pixel(
                            vmmate_dxbc::cover::PsCover::CONSERVATIVE,
                        ),
                        ShaderStage::Vertex => vmmate_dxbc::cover::ShaderCover::Vertex(
                            vmmate_dxbc::cover::VsCover::Unprovable(
                                vmmate_dxbc::cover::VsReject::Malformed,
                            ),
                        ),
                        _ => vmmate_dxbc::cover::ShaderCover::Other,
                    }
                } else {
                    vmmate_dxbc::cover::analyze(&self.dxbc)
                })
            })
            .as_ref()
    }

    /// Compiles on first call; returns the function or why it failed.
    fn compile_now(&self, dev: &Device) -> &Built {
        let first = !crate::prewarm::on_worker()
            && !self.needed.load(Ordering::Relaxed)
            && !self.needed.swap(true, Ordering::Relaxed);
        let built = self.built.get().is_some();
        let since = (first && !built).then(|| {
            COMPILED_HERE.set(false);
            std::time::Instant::now()
        });
        let _wait = (!built).then(LibWait::start);
        let r = self.built.get_or_build(|| self.compile_library(dev));
        if first {
            let found = match since {
                None => Need::Built,
                Some(_) if COMPILED_HERE.get() => Need::Compiled,
                Some(t) => Need::Waited(t.elapsed().as_micros() as u64),
            };
            self.timing.need(found, self.born);
        }
        r
    }

    /// A library-lane job (`VMMATE_COLD_COMPILE=1`, docs/designs/cold-compile.md): compiles the
    /// base function unless another thread has claimed it (false). Never waits.
    pub(crate) fn compile_on_worker(&self, dev: &Device) -> bool {
        self.built
            .build_on_worker(|| self.compile_library(dev))
            .is_some()
    }

    /// The base function's compile, once per shader (the `built` slot's holder).
    fn compile_library(&self, dev: &Device) -> Built {
        let source = self.pending.lock().ok().and_then(|mut p| p.take());
        let Some(source) = source else {
            return Err("shader source lost".into());
        };
        let _pool = vmmate_metal::Pool::new();
        let start = std::time::Instant::now();
        let r = {
            let _in = InFlight::enter(&self.timing);
            build(dev, &source, &self.entry)
        };
        COMPILED_HERE.set(true);
        let us = start.elapsed().as_micros() as u64;
        self.timing.msl_compile_us.fetch_add(us, Ordering::Relaxed);
        let (n, total) = if crate::prewarm::on_worker() {
            (&self.timing.worker_libs, &self.timing.worker_us)
        } else {
            (&self.timing.exec_libs, &self.timing.exec_us)
        };
        n.fetch_add(1, Ordering::Relaxed);
        total.fetch_add(us, Ordering::Relaxed);
        if us < FAST_COMPILE_US {
            self.timing.fast_libs.fetch_add(1, Ordering::Relaxed);
        }
        BATCH_GATE.observe(us, FAST_COMPILE_US);
        if profiling() {
            eprintln!(
                "vmmate-gpu: shader {} ({:?}, {} bytes MSL) compiled in {us} us",
                self.index,
                self.stage,
                source.len(),
            );
        }
        r
    }

    /// A library-lane member of a library batch (`VMMATE_LIB_BATCH=1`, [`compile_batch`]): a
    /// vertex or pixel shader whose MSL [`libbatch::eligible`] allows, its base function claimed
    /// on this worker and its MSL taken out. None: not batchable, of another compile class than
    /// `class` (when given), or another thread has it.
    pub(crate) fn batch_claim(self: &Arc<Self>, class: Option<u8>) -> Option<BatchMember> {
        if !matches!(self.stage, ShaderStage::Vertex | ShaderStage::Pixel)
            || self.batch_failed.load(Ordering::Relaxed)
            || self.built.claimed()
        {
            return None;
        }
        let class = {
            let p = self.pending.lock().ok()?;
            let source = p.as_deref()?;
            let own = vmmate_metal::compile_class(source);
            if class.is_some_and(|c| c != own) || !libbatch::eligible(source, &self.entry) {
                return None;
            }
            own
        };
        if !self.built.claim_on_worker() {
            return None;
        }
        let Some(source) = self.pending.lock().ok().and_then(|mut p| p.take()) else {
            self.built.release_claim();
            return None;
        };
        Some(BatchMember {
            shader: self.clone(),
            source: Some(source),
            class,
        })
    }

    /// Compute shaders: whether the pipeline is built (or a failure cached).
    pub(crate) fn compute_started(&self) -> bool {
        self.compute.get().is_some()
    }

    /// Compute shaders: the pipeline (compiled and built on the first call).
    pub fn compute_pipeline(&self, dev: &Device) -> Result<&ComputePipeline, String> {
        if self.stage != ShaderStage::Compute {
            return Err("not a compute shader".into());
        }
        self.compute
            .get_or_build(|| {
                let start = std::time::Instant::now();
                let p = self.build_compute(dev);
                crate::pipeline::count_build(start);
                p
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// A prewarm job: builds the pipeline unless another thread has claimed it (false). Never
    /// waits: only this slot's holder compiles a compute shader's function, so it has no other
    /// build to block on either.
    pub(crate) fn compute_on_worker(&self, dev: &Device) -> bool {
        self.stage != ShaderStage::Compute
            || self
                .compute
                .build_on_worker(|| self.build_compute(dev))
                .is_some()
    }

    fn build_compute(&self, dev: &Device) -> Result<ComputePipeline, String> {
        if let Some(p) = self.air_compute(dev) {
            p.set_label_name(format!("cs_{:016x}_air", self.bytecode_hash()));
            return Ok(p);
        }
        let start = std::time::Instant::now();
        let f = self.function(dev)?;
        let _pool = vmmate_metal::Pool::new();
        let p = dev.new_compute_pipeline(f)?;
        crate::air::msl_built(start.elapsed().as_micros() as u64);
        // GPU trace labels: the shader's hash (the VMMATE_GPU_DUMP_MSL file name)
        p.set_label_name(format!("cs_{:016x}", self.bytecode_hash()));
        Ok(p)
    }

    /// The pipeline built from AIR (`VMMATE_AIR`, crate::air), or None: build it from the MSL.
    /// The MSL leaves `pending` for the attempt and goes back on any failure; after a success
    /// it is dropped (a compute shader's only function is its pipeline's).
    fn air_compute(&self, dev: &Device) -> Option<ComputePipeline> {
        let opts = self.air_opts?;
        if !crate::air::enabled() {
            return None;
        }
        let source = self.pending.lock().ok()?.take()?;
        let _pool = vmmate_metal::Pool::new();
        let p = crate::air::compute_pipeline(dev, &self.dxbc, opts, &source, &self.entry);
        if p.is_none()
            && let Ok(mut g) = self.pending.lock()
        {
            *g = Some(source);
        }
        p
    }

    /// The compiled function (compiled on the first call).
    pub fn function(&self, dev: &Device) -> Result<&Function, String> {
        self.compile_now(dev)
            .as_ref()
            .map(|(_, f)| f)
            .map_err(Clone::clone)
    }

    /// The base function with its library (a Metal 4 pipeline names functions by library and
    /// name: pipeline.rs `Mtl4Pipes`).
    pub fn built(&self, dev: &Device) -> Result<&(Library, Function), String> {
        self.compile_now(dev).as_ref().map_err(Clone::clone)
    }

    /// FNV-1a 64 of the bytecode: the name vmmate-d3d's `VMMATE_D3D_DUMP` gives the
    /// shader's file (`<kind>-<hash>.dxbc`), for debugging.
    pub fn bytecode_hash(&self) -> u64 {
        self.sref.hash
    }

    /// The vertex function variant for `opts` (`point_size` for point lists, input
    /// types an input layout reinterprets), compiled on first use per distinct options;
    /// None when the default function serves (no option set).
    pub fn vertex_variant(
        &self,
        dev: &Device,
        opts: vmmate_dxbc::msl::Options,
    ) -> Result<Option<Arc<Built>>, String> {
        // the base function is translated with the process's codegen optimisations too: with
        // `VMMATE_MSL_OPT` on, every draw compiled a variant equal to it
        let base = vmmate_dxbc::msl::Options {
            msl: msl_opt(),
            ..Default::default()
        };
        if opts == base || opts == vmmate_dxbc::msl::Options::default() {
            return Ok(None);
        }
        if self.dxil {
            // vmmate-dxil has no vertex variants yet: the default function serves (points
            // draw without an explicit size, inputs keep the shader's declared types)
            return Ok(None);
        }
        if self.stage != ShaderStage::Vertex {
            return Err("not a vertex shader".into());
        }
        self.vertex_variants
            .get_or_build(&opts, || self.variant(dev, opts))
            .map(Some)
    }

    /// The pixel function whose coverage is ANDed with `mask` (D3D11's SampleMask; see
    /// `vmmate_dxbc::msl::Options::sample_mask`; `u32::MAX` = no mask) and, with
    /// `dual_source`, whose SV_Target1 is attachment 0's second blend source, whose
    /// SV_Target n writes its alpha into red for each bit n of `alpha_to_red` (A8-as-R8
    /// targets), and, with `drop_depth`, whose `[[depth(...)]]` output is omitted (when
    /// drawn with no DSV bound); compiled on first use per combination.
    pub fn masked_function(
        &self,
        dev: &Device,
        mask: u32,
        dual_source: bool,
        alpha_to_red: u8,
        drop_depth: bool,
    ) -> Result<Arc<Built>, String> {
        if self.stage != ShaderStage::Pixel {
            return Err("not a pixel shader".into());
        }
        self.masked
            .get_or_build(&(mask, dual_source, alpha_to_red, drop_depth), || {
                let opts = vmmate_dxbc::msl::Options {
                    sample_mask: (mask != u32::MAX).then_some(mask),
                    dual_source,
                    alpha_to_red,
                    drop_depth,
                    ..Default::default()
                };
                self.variant(dev, opts)
            })
    }

    /// Vertex shaders: the object function of a geometry shader draw (vmmate-dxbc
    /// gs.rs), compiled on first use per configuration.
    pub fn object_function(&self, dev: &Device, cfg: &ObjectConfig) -> Result<Arc<Built>, String> {
        if self.stage != ShaderStage::Vertex {
            return Err("not a vertex shader".into());
        }
        self.object_variants
            .get_or_build(cfg, || match &self.dxil_opts {
                Some(opts) => vmmate_dxil::parse(&self.dxbc)
                    .and_then(|sh| vmmate_dxil::msl::gs::translate_vs_object(&sh, opts, cfg))
                    .map_err(|e| format!("translate (object): {e}"))
                    .and_then(|t| build(dev, &t.source, &t.entry)),
                None => vmmate_dxbc::msl::gs::translate_vs_object(&self.dxbc, cfg)
                    .map_err(|e| format!("translate (object): {e}"))
                    .and_then(|t| build(dev, &t.source, t.entry)),
            })
    }

    /// Geometry shaders: the mesh function for draws with vertex shader `vs` and
    /// `topology`, compiled on first use per pair.
    pub fn mesh_function(
        &self,
        dev: &Device,
        vs: &Shader,
        topology: InputTopology,
    ) -> Result<Arc<Built>, String> {
        if self.stage != ShaderStage::Geometry {
            return Err("not a geometry shader".into());
        }
        self.mesh_variants.get_or_build(&(vs.index, topology), || {
            let source = match (&self.dxil_opts, vs.dxil) {
                (Some(opts), true) => vmmate_dxil::parse(&self.dxbc)
                    .and_then(|gs| {
                        let vsh = vmmate_dxil::parse(&vs.dxbc)?;
                        vmmate_dxil::msl::gs::translate_gs_mesh(
                            &gs,
                            Some(&vsh),
                            opts,
                            Some(topology),
                        )
                    })
                    .map(|t| (t.source, t.entry))
                    .map_err(|e| format!("translate (mesh): {e}")),
                (None, false) => {
                    vmmate_dxbc::msl::gs::translate_gs_mesh(&self.dxbc, &vs.dxbc, topology)
                        .map(|t| (t.source, t.entry.to_string()))
                        .map_err(|e| format!("translate (mesh): {e}"))
                }
                _ => Err("a geometry shader draw mixing DXBC and DXIL shaders".to_string()),
            };
            source.and_then(|(source, entry)| {
                if profiling() {
                    eprintln!(
                        "vmmate-gpu: geometry shader {} mesh MSL:\n{source}",
                        self.index
                    );
                }
                build(dev, &source, &entry)
            })
        })
    }

    /// DXIL shaders: the translation options (slot map) their draw variants use.
    pub(crate) fn dxil_options(&self) -> Option<&vmmate_dxil::Options> {
        self.dxil_opts.as_ref()
    }

    /// Its Metal library was compiled (the base function; compute shaders: the pipeline).
    pub(crate) fn library_built(&self) -> bool {
        if self.stage == ShaderStage::Compute {
            self.compute.get().is_some()
        } else {
            self.built.get().is_some()
        }
    }

    /// The vertex shader's bytecode (payload geometry of geometry shader draws).
    pub fn dxbc(&self) -> &[u8] {
        &self.dxbc
    }

    /// What the disk cache keeps of it (docs/designs/shader-xlate.md): the MSL and every field the
    /// translation produced.
    fn record(&self) -> vmmate_xlate::ShaderRecord {
        use vmmate_xlate::record::{Gs, Input, Uav};
        let source = self
            .pending
            .lock()
            .ok()
            .and_then(|p| p.clone())
            .unwrap_or_default();
        vmmate_xlate::ShaderRecord {
            stage: stage_code(self.stage),
            dxil: self.dxil,
            inputs: self
                .inputs
                .iter()
                .map(|i| Input {
                    semantic: i.semantic.clone(),
                    semantic_index: i.semantic_index,
                    register: i.register,
                    attribute: i.attribute,
                    mask: i.mask,
                    used: i.used,
                    component: component_code(i.component),
                })
                .collect(),
            cbuffers: self.cbuffers,
            cb_bytes: self.cb_bytes,
            textures: self.textures,
            texture_types: self
                .texture_types
                .iter()
                .map(|&(r, t)| (r, t as u8))
                .collect(),
            uint_textures: self.uint_textures,
            sint_textures: self.sint_textures,
            depth_textures: self.depth_textures,
            samplers: self.samplers,
            comparison_samplers: self.comparison_samplers,
            sample_pairs: self.sample_pairs.clone(),
            writes_layer: self.writes_layer,
            color_outputs: self.color_outputs,
            uavs: self
                .uavs
                .iter()
                .map(|&(register, k)| match k {
                    UavSlotKind::Words => Uav {
                        register,
                        ..Uav::default()
                    },
                    UavSlotKind::Typed(t, c) => Uav {
                        register,
                        kind: 1,
                        texture_type: t as u8,
                        component: component_code(c),
                    },
                })
                .collect(),
            optional_uavs: self.optional_uavs,
            uav_sizes: self.uav_sizes,
            uav_counters: self.uav_counters,
            srv_buffers: self.srv_buffers.clone(),
            threads: self.threads,
            unsupported: self.unsupported.is_some(),
            heap_args: self.heap_args,
            heap_uavs: self.heap_uavs,
            tex_record: self.tex_record,
            entry: self.entry.to_string(),
            source,
            gs: self.gs.as_ref().map(|g| Gs {
                input_vertices: g.input_vertices,
                output_class: g.output_class,
                max_vertices: g.max_vertices,
                instances: g.instances,
                outputs: g.outputs,
            }),
            dxil_srv_buffers: self.dxil_opts.as_ref().is_some_and(|o| o.srv_buffers),
        }
    }

    /// The shader a cached record describes, for bytecode `whole` (as sent, slot map included):
    /// None when the record is out of range ([`vmmate_xlate::ShaderRecord::validate`]) or does
    /// not fit the bytecode. What the record does not hold is rebuilt as a translation builds it.
    fn from_record(
        r: &vmmate_xlate::ShaderRecord,
        ctx: &Ctx,
        whole: &[u8],
        index: u32,
    ) -> Option<Shader> {
        use vmmate_xlate::record::Limits;
        const LIMITS: Limits = Limits {
            uavs: UAV_SLOTS as u8,
            raw_uavs: RAW_UAV_SLOTS as u8,
            max_vertex_attributes: vmmate_dxbc::msl::MAX_VERTEX_ATTRIBUTES,
            max_threads_per_group: MAX_THREADS_PER_GROUP,
            max_gs_vertices: vmmate_dxbc::msl::gs::MAX_MESH_VERTICES,
            texture_types: &TEXTURE_TYPES_U8,
        };
        if !r.validate(&LIMITS) {
            return None;
        }
        let (body, map) = vmmate_gpucmd::slotmap::split(whole).ok()?;
        if map.is_some() && !r.dxil {
            return None;
        }
        let (dxbc, dxil_opts) = if r.dxil {
            // VMMATE_GPU_DUMP_MSL keeps cache-served shaders too
            dump_msl(whole, body, &r.source);
            (body, Some(dxil_slot_options(map, r.dxil_srv_buffers).1))
        } else {
            dump_dxbc(whole, &r.source);
            (whole, None)
        };
        let inputs = r
            .inputs
            .iter()
            .map(|i| {
                Some(VertexInput {
                    semantic: i.semantic.clone(),
                    semantic_index: i.semantic_index,
                    register: i.register,
                    attribute: i.attribute,
                    mask: i.mask,
                    used: i.used,
                    component: component_of(i.component)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let texture_types = r
            .texture_types
            .iter()
            .map(|&(n, t)| Some((n, texture_type_of(t)?)))
            .collect::<Option<Vec<_>>>()?;
        let uavs = r
            .uavs
            .iter()
            .map(|u| {
                Some((
                    u.register,
                    match u.kind {
                        0 => UavSlotKind::Words,
                        _ => UavSlotKind::Typed(
                            texture_type_of(u.texture_type)?,
                            component_of(u.component)?,
                        ),
                    },
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Shader {
            index,
            sref: vmmate_gpucmd::manifest::ShaderRef::of(whole),
            recorded: std::sync::atomic::AtomicBool::new(false),
            translate_us: 0,
            stage: stage_of(r.stage)?,
            cbuffers: r.cbuffers,
            cb_bytes: r.cb_bytes,
            textures: r.textures,
            depth_textures: r.depth_textures,
            uint_textures: r.uint_textures,
            sint_textures: r.sint_textures,
            texture_types,
            samplers: r.samplers,
            comparison_samplers: r.comparison_samplers,
            sample_pairs: r.sample_pairs.clone(),
            unsupported: r.unsupported.then_some(MS_TEXTURE_ARRAYS),
            heap_args: r.heap_args,
            tex_record: r.tex_record,
            heap_uavs: r.heap_uavs,
            writes_layer: r.writes_layer,
            writes_viewport: stage_of(r.stage)? == ShaderStage::Vertex
                && r.source.contains("[[viewport_array_index]]"),
            color_outputs: r.color_outputs,
            writes_depth: stage_of(r.stage)? == ShaderStage::Pixel && r.source.contains("[[depth("),
            uavs,
            optional_uavs: r.optional_uavs,
            uav_sizes: r.uav_sizes,
            loop_hits: stage_of(r.stage)? == ShaderStage::Compute
                && r.source.contains(vmmate_dxbc::msl::LOOP_HITS_TYPE),
            uav_counters: r.uav_counters,
            srv_buffers: r.srv_buffers.clone(),
            threads: r.threads,
            mesh_link: None,
            compute: BuildSlot::new(),
            air_opts: (stage_of(r.stage)? == ShaderStage::Compute && !r.dxil)
                .then(|| ctx.msl_options()),
            inputs,
            entry: r.entry.clone().into(),
            dxil: r.dxil,
            pending: Mutex::new(Some(r.source.clone())),
            built: BuildSlot::new(),
            born: ctx.created,
            needed: AtomicBool::new(false),
            batch_failed: AtomicBool::new(false),
            timing: ctx.timing.clone(),
            dxbc: dxbc.into(),
            vertex_variants: Variants::default(),
            masked: Variants::default(),
            gs: r.gs.map(|g| GsInfo {
                input_vertices: g.input_vertices,
                output_class: g.output_class,
                max_vertices: g.max_vertices,
                instances: g.instances,
                outputs: g.outputs,
            }),
            object_variants: Variants::default(),
            mesh_variants: Variants::default(),
            dxil_opts,
            cover: std::sync::OnceLock::new(),
        })
    }

    /// Vertex shaders: the payload geometry of geometry shader draws with `topology` (DXBC
    /// or DXIL, the same layout).
    pub fn payload_shape(
        &self,
        topology: InputTopology,
    ) -> Result<vmmate_dxbc::msl::gs::PayloadShape, String> {
        if self.dxil {
            vmmate_dxil::parse(&self.dxbc)
                .and_then(|sh| vmmate_dxil::msl::gs::payload_shape(&sh, topology))
                .map_err(|e| format!("payload: {e}"))
        } else {
            vmmate_dxbc::msl::gs::PayloadShape::for_draw(&self.dxbc, topology)
                .map_err(|e| format!("payload: {e}"))
        }
    }

    fn variant(&self, dev: &Device, mut opts: vmmate_dxbc::msl::Options) -> Built {
        if self.dxil {
            return self.dxil_pixel_variant(dev, &opts);
        }
        // every render function of the shader binds its textures the same way
        opts.texture_records = self.tex_record;
        opts.append_consume = dxbc_next();
        opts.msl = msl_opt();
        let t = vmmate_dxbc::msl::translate_with(&self.dxbc, opts)
            .map_err(|e| format!("translate: {e}"))?;
        build(dev, &t.source, t.entry)
    }

    /// DXIL pixel function variants: `alpha_to_red` (SV_Target n writes its alpha into red for
    /// A8-as-R8 targets, vmmate-dxil `Options::alpha_to_red`) and `drop_depth` (omits
    /// `[[depth(...)]]` when drawn with no DSV bound, vmmate-dxil `Options::drop_depth`), with
    /// the base function's slot layout and texture record. Sample-mask and dual-source variants
    /// stay unsupported.
    fn dxil_pixel_variant(&self, dev: &Device, opts: &vmmate_dxbc::msl::Options) -> Built {
        let base = match &self.dxil_opts {
            Some(b) if opts.sample_mask.is_none() && !opts.dual_source => b,
            _ => return Err("DXIL shaders have no sample-mask or dual-source variants yet".into()),
        };
        let o = vmmate_dxil::Options {
            texture_records: self.tex_record,
            alpha_to_red: opts.alpha_to_red,
            drop_depth: opts.drop_depth,
            ..base.clone()
        };
        let mut parsed = vmmate_dxil::parse(&self.dxbc).map_err(|e| format!("dxil: {e}"))?;
        if crate::selftest::atomic64_known() != Some(true) {
            vmmate_dxil::meta::narrow_atomic64(&mut parsed.info.resources);
        }
        let t = vmmate_dxil::msl::translate_shader(&parsed, &o)
            .map_err(|e| format!("dxil translate: {e}"))?;
        build(dev, &t.source, &t.entry)
    }
}

/// A refused shader's reason as a class: the stage (`ps:`) and the reason's first seven words
/// after the translator's `dxil translate: unsupported:` prefix, digits as `#` (register
/// numbers, sizes and opcode numbers vary per shader; the census counts the kind).
pub fn refusal_class(msg: &str) -> String {
    // the prefixes in either order (`ps: unsupported: ...`, `unsupported: ps: ...`)
    let mut m = msg.trim();
    let mut stage = None;
    loop {
        let w = m.split_whitespace().next().unwrap_or("");
        let rest = if let Some(r) = m.strip_prefix("dxil translate:") {
            r
        } else if let Some(r) = m.strip_prefix("unsupported:") {
            r
        } else if stage.is_none() && w.len() == 3 && w.ends_with(':') {
            stage = Some(w);
            m.strip_prefix(w).unwrap_or_default()
        } else {
            break;
        };
        m = rest.trim_start();
    }
    stage
        .into_iter()
        .chain(m.split_whitespace().take(7))
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .take(160)
        .collect()
}

/// Distinct refused shaders per reason class in this process (the refusal census,
/// docs/designs/b3-dx12-ue5.md §3.2.6). At most this many classes are kept.
const REFUSAL_CLASSES: usize = 256;
static REFUSALS: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());

/// Counts one refused shader; logs `vmmate-gpu: refusal n=<count> <class>` at counts 1, 10,
/// 100, ... (the d3d12 gate keeps the largest n per class).
fn count_refusal(msg: &str) {
    let class = refusal_class(msg);
    let Ok(mut v) = REFUSALS.lock() else { return };
    let n = if let Some(e) = v.iter_mut().find(|(c, _)| *c == class) {
        e.1 = e.1.saturating_add(1);
        e.1
    } else if v.len() < REFUSAL_CLASSES {
        v.push((class.clone(), 1));
        1
    } else {
        return;
    };
    drop(v);
    let mut p = 1;
    while p < n {
        p = p.saturating_mul(10);
    }
    if p == n {
        eprintln!("vmmate-gpu: refusal n={n} {class}");
    }
}

/// The refusal census so far: (reason class, distinct refused shaders), most frequent first.
pub fn refusals() -> Vec<(String, u64)> {
    let mut v = REFUSALS.lock().map(|v| v.clone()).unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// How long a consumer waits for a worker's translation before translating it itself (the longest
/// DXIL translation measured is about 7 ms; a timeout costs a second translation, never a result).
const WAIT_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);

/// What a translation produced: the shader, or why it failed.
type Outcome = Result<Arc<Shader>, Arc<str>>;

/// One distinct bytecode's translation: done at CreateShader (`VMMATE_XLATE_POOL` off, a full
/// pool) or on a vmmate-xlate worker (docs/designs/shader-xlate.md).
pub struct ShaderHandle {
    task: Arc<vmmate_xlate::Task<Outcome>>,
    /// The shader's pipeline index (`Shader::index`).
    pub(crate) index: u32,
    /// Its bytecode's manifest identity (`Shader::sref`), known before it is translated, so
    /// prewarm hears of it at CreateShader.
    pub(crate) sref: vmmate_gpucmd::manifest::ShaderRef,
}

impl ShaderHandle {
    fn new(
        task: Arc<vmmate_xlate::Task<Outcome>>,
        index: u32,
        sref: vmmate_gpucmd::manifest::ShaderRef,
    ) -> Arc<ShaderHandle> {
        Arc::new(ShaderHandle { task, index, sref })
    }

    /// Its translation is done (or failed).
    pub(crate) fn done(&self) -> bool {
        self.task.try_get().is_some()
    }
}

/// A shader object: one id's view of a translation, with the stage it was created as.
pub struct Created {
    handle: Arc<ShaderHandle>,
    stage: ShaderStage,
    id: u32,
    /// Held only by the create's own value, which the executor's object entry keeps: clones
    /// (jobs, bindings, prewarm's records) leave it out, so a library-lane job's `Weak` to it
    /// dies when the app destroys the shader (`Created::owner`).
    live: Option<Arc<()>>,
}

impl Clone for Created {
    fn clone(&self) -> Self {
        Created {
            handle: self.handle.clone(),
            stage: self.stage,
            id: self.id,
            live: None,
        }
    }
}

impl Created {
    /// The stage it was created as.
    pub fn stage(&self) -> ShaderStage {
        self.stage
    }

    pub(crate) fn handle(&self) -> &Arc<ShaderHandle> {
        &self.handle
    }

    /// This create's liveness: dead once the executor's object entry is gone (the app destroyed
    /// the shader); None for a clone.
    pub(crate) fn owner(&self) -> Option<std::sync::Weak<()>> {
        self.live.as_ref().map(Arc::downgrade)
    }

    /// The shader, waiting for its translation if a worker is still on it (counted, QoS-boosted,
    /// bounded by `WAIT_BUDGET`); a failed translation or a stage its bytecode does not have is
    /// the error CreateShader used to report.
    pub fn get(&self) -> Result<Arc<Shader>, ExecError> {
        let (r, got, waited) = self.handle.task.get(WAIT_BUDGET);
        vmmate_xlate::COUNTERS.record(got, waited);
        self.check(r)
    }

    /// The shader for a prewarm worker: translated here when nobody started it, else waited for at
    /// most `budget`, never translated a second time (None: the wait ran out). Not counted as an
    /// executor wait.
    pub(crate) fn wait_off_executor(
        &self,
        budget: std::time::Duration,
    ) -> Option<Result<Arc<Shader>, ExecError>> {
        Some(self.check(self.handle.task.get_or_wait(budget)?))
    }

    /// Another thread is translating it now.
    pub(crate) fn translating_elsewhere(&self) -> bool {
        self.handle.task.running()
    }

    /// The shader if it is translated (never waits).
    pub fn try_get(&self) -> Option<Arc<Shader>> {
        self.handle.task.try_get().and_then(|r| self.check(r).ok())
    }

    fn check(&self, r: &Outcome) -> Result<Arc<Shader>, ExecError> {
        let fail = |msg: &str| ExecError::Shader {
            id: self.id,
            msg: msg.into(),
        };
        let s = r.as_ref().map_err(|m| fail(m))?;
        if s.stage != self.stage {
            return Err(fail("shader stage does not match its bytecode"));
        }
        Ok(s.clone())
    }
}

/// The stage a container's program header names (None: unreadable, or a kind the executor refuses;
/// the translation then says why).
fn header_stage(code: &[u8]) -> Option<ShaderStage> {
    let (body, _) = vmmate_gpucmd::slotmap::split(code).ok()?;
    if vmmate_dxil::is_dxil(body) {
        use vmmate_dxil::container::ShaderKind as K;
        let c = vmmate_dxil::container::Container::parse(body).ok()?;
        return Some(match c.program().ok()?.kind {
            K::Vertex => ShaderStage::Vertex,
            K::Pixel => ShaderStage::Pixel,
            K::Compute => ShaderStage::Compute,
            K::Geometry => ShaderStage::Geometry,
            K::Hull => ShaderStage::Hull,
            K::Domain => ShaderStage::Domain,
            _ => return None,
        });
    }
    let c = vmmate_dxbc::Container::parse(body).ok()?;
    Some(match vmmate_dxbc::program_header(c.program()?)?.kind {
        ShaderKind::Vertex => ShaderStage::Vertex,
        ShaderKind::Pixel => ShaderStage::Pixel,
        ShaderKind::Compute => ShaderStage::Compute,
        ShaderKind::Geometry => ShaderStage::Geometry,
        ShaderKind::Hull => ShaderStage::Hull,
        ShaderKind::Domain => ShaderStage::Domain,
        _ => return None,
    })
}

/// What a translation reads besides the bytecode, captured on the executor at CreateShader, so a
/// worker translates exactly as the executor would have then.
struct Ctx {
    texture_records: bool,
    dxbc_next: bool,
    /// `selftest::atomic64_known` (the self-test runs in `gpu_hello`, before any shader).
    atomic64: Option<bool>,
    /// [`msl_opt`].
    msl: vmmate_dxbc::msl::MslOpt,
    timing: Arc<Timing>,
    /// When the executor created the bytecode's first shader (`Shader::born`, the lead's start).
    created: std::time::Instant,
}

impl Ctx {
    /// The options a DXBC shader's base function translates with (its MSL, and its AIR).
    fn msl_options(&self) -> vmmate_dxbc::msl::Options {
        vmmate_dxbc::msl::Options {
            texture_records: self.texture_records,
            append_consume: self.dxbc_next,
            msl: self.msl,
            ..Default::default()
        }
    }

    /// The disk cache key's options: every input above, the SRV-buffer mode
    /// (`VMMATE_GPU_SRV_BUFFERS`, read once per process), the record format, the loop budget
    /// (`VMMATE_SHADER_LOOP_BUDGET`), globallycoherent UAVs (`VMMATE_SHADER_COHERENT`) and
    /// the version of its MSL (1: compute kernels report a spent budget through their hit word;
    /// 2: loops holding a group barrier spend the group-uniform counter).
    fn options(&self) -> [u8; 16] {
        use vmmate_dxil::container::ShaderKind as K;
        let f = vmmate_xlate::record::FORMAT.to_le_bytes();
        let b = vmmate_dxbc::msl::loop_budget().to_le_bytes();
        [
            f[0],
            f[1],
            f[2],
            f[3],
            u8::from(self.texture_records),
            u8::from(self.dxbc_next),
            self.atomic64.map_or(2, u8::from),
            u8::from(srv_buffers_enabled(K::Pixel)),
            u8::from(srv_buffers_enabled(K::Compute)),
            self.msl.0,
            b[0],
            b[1],
            b[2],
            b[3],
            u8::from(vmmate_dxbc::msl::coherent()),
            2,
        ]
    }
}

/// The process's translated-shader cache (`VMMATE_XLATE_CACHE` on, the default), opened on first use: under
/// `$WINEPREFIX/.vmmate-xlate`, keyed by this image's build, authenticated under a key derived
/// from the environment's secret (`VMMATE_X86_TC_KEY`, the controller's per-environment secret).
/// None when off or without the secret (silently: processes outside a controller environment), or
/// when the build identity or the prefix is missing (said once).
fn disk_cache() -> Option<&'static (vmmate_xlate::DiskCache, [u8; 16])> {
    static CACHE: OnceLock<Option<(vmmate_xlate::DiskCache, [u8; 16])>> = OnceLock::new();
    static ANCHOR: u8 = 0;
    CACHE
        .get_or_init(|| {
            if !vmmate_xlate::cache_enabled() || std::env::var_os("VMMATE_X86_TC_KEY").is_none() {
                return None;
            }
            let opened = (|| -> Result<_, String> {
                let secret = std::env::var("VMMATE_X86_TC_KEY")
                    .ok()
                    .and_then(|k| vmmate_xlate::cache::derive_secret(&k))
                    .ok_or("no environment secret (VMMATE_X86_TC_KEY)")?;
                let build = vmmate_xlate::cache::image_build_id(&ANCHOR as *const u8 as usize)
                    .ok_or("no build identity (LC_UUID)")?;
                let prefix = std::env::var_os("WINEPREFIX")
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or("no WINEPREFIX")?;
                // the controller's policy::XLATE_DIR (bases never carry it)
                let root = prefix.join(".vmmate-xlate");
                let mut c =
                    vmmate_xlate::DiskCache::open(&root, &build, secret, &vmmate_xlate::COUNTERS)
                        .map_err(|e| format!("{}: {e}", root.display()))?;
                if vmmate_xlate::pack_enabled()
                    && let Err(e) = c.enable_pack()
                {
                    eprintln!(
                        "vmmate-gpu: translated-shader pack off (a file per shader): {}: {e}",
                        root.display()
                    );
                }
                Ok((c, build))
            })();
            opened
                .map_err(|e| eprintln!("vmmate-gpu: translated-shader cache off: {e}"))
                .ok()
        })
        .as_ref()
        .inspect(|(c, _)| {
            static SWEEP: std::sync::Once = std::sync::Once::new();
            SWEEP.call_once(|| c.sweep_in_background());
        })
}

/// Counts a translation's outcome once (by the thread whose result won, `Task`'s hook, or the
/// inline path): a shader made, or a refusal in the census. A timed-out wait's second translation
/// is never counted.
/// `dxil` tells a failed bytecode's kind (asked on a failure only).
fn counted(timing: &Timing, r: &Outcome, dxil: impl FnOnce() -> bool) {
    match r {
        Ok(s) => {
            timing.translated.fetch_add(1, Ordering::Relaxed);
            if dxbc_next() && !s.dxil {
                use vmmate_gpucmd::dxbcnext as k;
                DXBC_NEXT_ROUTE.bump(match s.stage {
                    ShaderStage::Vertex => k::VS,
                    ShaderStage::Pixel => k::PS,
                    ShaderStage::Geometry => k::GS,
                    ShaderStage::Hull => k::HS,
                    ShaderStage::Domain => k::DS,
                    ShaderStage::Compute => k::CS,
                    _ => usize::MAX,
                });
                if s.uav_counters != 0 {
                    DXBC_NEXT_ROUTE.bump(k::APPEND_CONSUME);
                }
            }
        }
        Err(m) => {
            count_refusal(m);
            let failed = if dxil() {
                &timing.failed_dxil
            } else {
                &timing.failed_dxbc
            };
            failed.fetch_add(1, Ordering::Relaxed);
            if is_append_consume(m) {
                timing.failed_append.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// A translation refused for append/consume counters (vmmate-dxbc's hidden counter buffer,
/// or one on a UAV kind that has none).
fn is_append_consume(msg: &str) -> bool {
    msg.contains("append/consume")
}

/// Whether bytecode as sent (a container, maybe with a slot map after it) is DXIL.
pub(crate) fn is_dxil_code(code: &[u8]) -> bool {
    vmmate_gpucmd::slotmap::split(code).is_ok_and(|(body, _)| vmmate_dxil::is_dxil(body))
}

/// One translation run inline on the executor thread since `t0` (None: counting off), in the
/// boundary counters' `xlate_inline` and `xlate_inline_ns` (CEN1).
fn count_inline(t0: Option<u64>) {
    if let Some(t0) = t0 {
        let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
        vmmate_bstats::unix::add(vmmate_bstats::col::XLATE_INLINE, 1);
        vmmate_bstats::unix::add(vmmate_bstats::col::XLATE_INLINE_NS, ns);
    }
}

/// One translation as a worker (or the executor) runs it: from the disk cache when it holds this
/// shader, else translated, and stored when the cache is on. Counted by the caller ([`counted`]).
fn translate_job(ctx: &Ctx, bytes: &[u8], index: u32) -> Outcome {
    let t0 = vmmate_metal::timing::start();
    let stamp = |s: &mut Shader| {
        if let Some(t0) = t0 {
            s.translate_us = t0.elapsed().as_micros() as u64;
        }
    };
    let cache = disk_cache();
    let key = cache.map(|(_, build)| vmmate_xlate::cache::entry_key(build, &ctx.options(), bytes));
    if let (Some((c, _)), Some(k)) = (cache, &key)
        && let Some(mut s) = c.get(k, |p| {
            vmmate_xlate::ShaderRecord::decode(p)
                .and_then(|r| Shader::from_record(&r, ctx, bytes, index))
        })
    {
        stamp(&mut s);
        return Ok(Arc::new(s));
    }
    match ShaderCache::translate(ctx, bytes, index) {
        Ok(mut s) => {
            stamp(&mut s);
            if let (Some((c, _)), Some(k)) = (cache, key) {
                let record = s.record().encode();
                if vmmate_xlate::put_async_enabled() {
                    c.put_async(k, record);
                } else {
                    c.put(&k, &record);
                }
            }
            Ok(Arc::new(s))
        }
        Err(m) => Err(Arc::from(m.as_str())),
    }
}

/// Pool translations finished since the counters were last read into the plain fields.
#[derive(Default)]
struct Done {
    any: AtomicBool,
}

#[derive(Default)]
pub struct ShaderCache {
    map: HashMap<Arc<[u8]>, Arc<ShaderHandle>>,
    next_index: u32,
    /// Distinct shaders translated (their Metal compile follows at first use).
    pub compiled: u64,
    pub hits: u64,
    /// Time spent translating DXBC -> MSL (microseconds, on any thread).
    pub translate_us: u64,
    timing: Arc<Timing>,
    /// Translate vertex and pixel shaders with texture records (`VMMATE_GPU_RECORDS`):
    /// applies to shaders translated after it is set ([`Shader::tex_record`] says which).
    pub texture_records: bool,
    done: Arc<Done>,
    /// Translate on the xlate pool: None follows `VMMATE_XLATE_POOL` (`Executor::set_xlate_pool`).
    pub(crate) pool: Option<bool>,
    /// Test knob: a pool translation first sleeps this long (`Executor::set_xlate_pool_delay`).
    pub(crate) pool_delay: Option<std::time::Duration>,
}

impl ShaderCache {
    /// An empty cache translating with texture records or not ([`ShaderCache::texture_records`]).
    pub fn with_texture_records(texture_records: bool) -> ShaderCache {
        ShaderCache {
            texture_records,
            ..ShaderCache::default()
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Time spent in newLibraryWithSource so far, on any thread (microseconds).
    pub fn msl_compile_us(&self) -> u64 {
        self.timing.msl_compile_us.load(Ordering::Relaxed)
    }

    /// Library compiles so far: on the executor and other threads, their microseconds, on
    /// prewarm workers, their microseconds, and those under [`FAST_COMPILE_US`].
    pub(crate) fn lib_counts(&self) -> [u64; 5] {
        let t = &self.timing;
        [
            &t.exec_libs,
            &t.exec_us,
            &t.worker_libs,
            &t.worker_us,
            &t.fast_libs,
        ]
        .map(|a| a.load(Ordering::Relaxed))
    }

    /// The `cold-compile:` line's library counts (its lib-lane fields are the prewarm's).
    pub(crate) fn cold_totals(&self) -> coldcompile::Totals {
        let t = &self.timing;
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let (exec_libs, worker_libs) = (ld(&t.exec_libs), ld(&t.worker_libs));
        let (inflight_max, overlap_us) = t
            .inflight
            .lock()
            .map(|f| (u64::from(f.max()), f.overlap_us()))
            .unwrap_or_default();
        coldcompile::Totals {
            libs: exec_libs.saturating_add(worker_libs),
            exec_libs,
            exec_lib_us: ld(&t.exec_us),
            worker_libs,
            worker_lib_us: ld(&t.worker_us),
            need_built: ld(&t.need_built),
            need_wait: ld(&t.need_wait),
            need_self: ld(&t.need_self),
            wait_us: ld(&t.wait_us),
            lead: t.lead.each_ref().map(ld),
            inflight_max,
            overlap_us,
            ..Default::default()
        }
    }

    /// A fresh pipeline-key index (stream-output objects: [`StreamOutput`]).
    pub fn alloc_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    /// The translated shader for `dxbc` (waiting for it when a worker translates it).
    pub fn get_or_compile(
        &mut self,
        id: u32,
        stage: ShaderStage,
        dxbc: &[u8],
    ) -> Result<Arc<Shader>, ExecError> {
        self.create(id, stage, dxbc)?.get()
    }

    /// The shader object for CreateShader `id`: translated now, or (`VMMATE_XLATE_POOL=1`) pushed
    /// to the pool and translated by a worker, its first user waiting only if it is unfinished.
    /// Errors known now (a finished translation's, or a stage the header contradicts) are
    /// returned, and the id stays unknown, as before.
    pub fn create(
        &mut self,
        id: u32,
        stage: ShaderStage,
        dxbc: &[u8],
    ) -> Result<Created, ExecError> {
        let handle = match self.map.get(dxbc) {
            Some(h) => {
                self.hits += 1;
                h.clone()
            }
            None => self.submit(dxbc),
        };
        let c = Created {
            handle,
            stage,
            id,
            live: Some(Arc::new(())),
        };
        if c.handle.done() {
            c.get()?;
        } else if header_stage(dxbc).is_some_and(|s| s != stage) {
            return Err(ExecError::Shader {
                id,
                msg: "shader stage does not match its bytecode".into(),
            });
        }
        Ok(c)
    }

    /// Starts translating new bytecode (inline with the pool off or full).
    fn submit(&mut self, dxbc: &[u8]) -> Arc<ShaderHandle> {
        let bytes: Arc<[u8]> = dxbc.into();
        let index = self.alloc_index();
        let sref = vmmate_gpucmd::manifest::ShaderRef::of(dxbc);
        let ctx = Ctx {
            texture_records: self.texture_records,
            dxbc_next: dxbc_next(),
            atomic64: crate::selftest::atomic64_known(),
            msl: msl_opt(),
            timing: self.timing.clone(),
            created: std::time::Instant::now(),
        };
        // bytecode whose header does not read translates (and fails) now: its error is
        // CreateShader's, as with the pool off
        let pooled =
            self.pool.unwrap_or_else(vmmate_xlate::pool_enabled) && header_stage(dxbc).is_some();
        let handle = if pooled {
            let (b, done, timing) = (bytes.clone(), self.done.clone(), self.timing.clone());
            let code = bytes.clone();
            let delay = self.pool_delay;
            let task = Arc::new(vmmate_xlate::Task::new(
                Box::new(move || {
                    if let Some(d) = delay {
                        std::thread::sleep(d);
                    }
                    translate_job(&ctx, &b, index)
                }),
                Some(Box::new(move |r: &Outcome| {
                    counted(&timing, r, || is_dxil_code(&code));
                    done.any.store(true, Ordering::Release);
                })),
            ));
            let h = ShaderHandle::new(task.clone(), index, sref);
            let job = Arc::downgrade(&task) as std::sync::Weak<dyn vmmate_xlate::Job>;
            if vmmate_xlate::Pool::global().submit(job, bytes.len()) {
                vmmate_xlate::COUNTERS.jobs.fetch_add(1, Ordering::Relaxed);
            } else {
                vmmate_xlate::COUNTERS
                    .inline
                    .fetch_add(1, Ordering::Relaxed);
                let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
                if task.run_if_queued() {
                    count_inline(t0);
                }
            }
            h
        } else {
            let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
            let r = translate_job(&ctx, &bytes, index);
            count_inline(t0);
            counted(&self.timing, &r, || is_dxil_code(&bytes));
            ShaderHandle::new(Arc::new(vmmate_xlate::Task::ready(r)), index, sref)
        };
        self.map.insert(bytes, handle.clone());
        self.sync();
        handle
    }

    /// The counters workers update, into the plain fields the stats read.
    fn sync(&mut self) {
        self.compiled = self.timing.translated.load(Ordering::Relaxed);
        self.translate_us = self.timing.translate_us.load(Ordering::Relaxed);
    }

    /// Distinct shaders translated and the time spent translating (microseconds), as counted
    /// now: pool translations count when their worker finishes, not at the next drain.
    pub(crate) fn translated_now(&self) -> (u64, u64) {
        (
            self.timing.translated.load(Ordering::Relaxed),
            self.timing.translate_us.load(Ordering::Relaxed),
        )
    }

    /// Distinct bytecodes whose translation failed so far: (DXBC, DXIL, append/consume class of
    /// both), counted when the translation finished.
    pub(crate) fn failed_now(&self) -> (u64, u64, u64) {
        let t = &self.timing;
        (
            t.failed_dxbc.load(Ordering::Relaxed),
            t.failed_dxil.load(Ordering::Relaxed),
            t.failed_append.load(Ordering::Relaxed),
        )
    }

    /// Whether pool translations finished since [`ShaderCache::take_done`] last ran (one load).
    pub(crate) fn has_done(&self) -> bool {
        self.done.any.load(Ordering::Acquire)
    }

    /// Reads the counters of the pool translations that finished since the last call.
    pub(crate) fn take_done(&mut self) {
        if self.done.any.swap(false, Ordering::AcqRel) {
            self.sync();
        }
    }

    fn translate(ctx: &Ctx, dxbc: &[u8], index: u32) -> Result<Shader, String> {
        // a Direct3D 12 pipeline's shader may carry a register-to-slot map after its container
        let (body, map) =
            vmmate_gpucmd::slotmap::split(dxbc).map_err(|e| format!("shader: {e}"))?;
        if vmmate_dxil::is_dxil(body) {
            let start = std::time::Instant::now();
            let r = Self::translate_dxil(ctx, body, map, dxbc, index);
            ctx.timing.add_translate(start);
            return r;
        }
        if map.is_some() {
            return Err("a slot map on a DXBC shader (DXIL only)".into());
        }
        let start = std::time::Instant::now();
        let kind = vmmate_dxbc::Container::parse(dxbc)
            .ok()
            .and_then(|c| c.program().and_then(vmmate_dxbc::program_header))
            .map(|h| h.kind);
        let geometry = kind == Some(ShaderKind::Geometry);
        let tess_stage = matches!(kind, Some(ShaderKind::Hull | ShaderKind::Domain));
        // Geometry shaders: validated and described here; their mesh functions are
        // translated per (vertex shader, topology) when a draw needs them.
        // Hull / domain shaders: validated and described alone; their kernels and function
        // are translated per (vertex, hull, domain shader) when a draw needs them (tess.rs)
        let (t, gs) = if tess_stage {
            (
                vmmate_dxbc::msl::tess::describe_with(dxbc, ctx.dxbc_next)
                    .map(|mut t| {
                        t.source = String::new();
                        t
                    })
                    .map_err(|e| format!("translate: {e}")),
                None,
            )
        } else if geometry {
            match vmmate_dxbc::msl::gs::describe(dxbc) {
                Ok((t, info)) => (Ok(t), Some(info)),
                Err(e) => (Err(format!("translate: {e}")), None),
            }
        } else {
            (
                vmmate_dxbc::msl::translate_with(dxbc, ctx.msl_options())
                    .map_err(|e| format!("translate: {e}")),
                None,
            )
        };
        ctx.timing.add_translate(start);
        let t = t?;
        dump_dxbc(dxbc, &t.source);
        let stage = match t.kind {
            ShaderKind::Vertex => ShaderStage::Vertex,
            ShaderKind::Pixel => ShaderStage::Pixel,
            ShaderKind::Compute => ShaderStage::Compute,
            ShaderKind::Geometry => ShaderStage::Geometry,
            ShaderKind::Hull => ShaderStage::Hull,
            ShaderKind::Domain => ShaderStage::Domain,
            k => return Err(format!("{k:?} shaders are not supported yet")),
        };
        let threads = match (stage, t.threads_per_group) {
            (ShaderStage::Compute, Some(g)) => {
                let n = g.iter().try_fold(1u32, |a, &v| a.checked_mul(v));
                if g.contains(&0) || n.is_none_or(|n| n > MAX_THREADS_PER_GROUP) {
                    return Err(format!("thread group {g:?}"));
                }
                g
            }
            (ShaderStage::Compute, None) => {
                return Err("compute shader without a thread group".into());
            }
            _ => [0; 3],
        };
        let r = &t.resources;
        let tex_record = ctx.texture_records && vmmate_dxbc::msl::texture_records_apply(t.kind, r);
        let mut cb_bytes = [0u32; CB_SLOTS];
        for b in &r.constant_buffers {
            let n = b.register as usize;
            if n >= CB_SLOTS || b.slot != CBUFFER_SLOT_BASE + b.register {
                return Err(format!(
                    "constant buffer cb{} at slot {}",
                    b.register, b.slot
                ));
            }
            cb_bytes[n] = b.vec4s.saturating_mul(16);
        }
        let mut unsupported = None;
        let mut depth_textures = 0u128;
        let (mut uint_textures, mut sint_textures) = (0u128, 0u128);
        let mut texture_types = Vec::new();
        for b in &r.textures {
            if b.register >= 128 || b.slot != b.register {
                return Err(format!("texture t{} at slot {}", b.register, b.slot));
            }
            // The Metal texture type the shader declares (1D is a 2D texture of height 1).
            let ty = match b.kind {
                TextureKind::Texture2D | TextureKind::Texture1D => Some(TextureType::D2),
                TextureKind::Texture2DArray | TextureKind::Texture1DArray => {
                    Some(TextureType::D2Array)
                }
                TextureKind::TextureCube => Some(TextureType::Cube),
                TextureKind::TextureCubeArray => Some(TextureType::CubeArray),
                TextureKind::Texture3D => Some(TextureType::D3),
                TextureKind::Texture2DMS => Some(TextureType::D2Multisample),
                // Buffer views: texture buffers (raw/structured as R32Uint words).
                TextureKind::RawBuffer
                | TextureKind::StructuredBuffer { .. }
                | TextureKind::Buffer => Some(TextureType::TextureBuffer),
                _ => {
                    unsupported = Some(MS_TEXTURE_ARRAYS);
                    None
                }
            };
            texture_types.extend(ty.map(|t| (b.register as u8, t)));
            match b.component {
                ComponentType::Uint => uint_textures |= 1 << b.register,
                ComponentType::Sint => sint_textures |= 1 << b.register,
                ComponentType::Float => {}
            }
            if b.depth {
                depth_textures |= 1 << b.register;
            }
        }
        let mut comparison_samplers = 0u16;
        for b in &r.samplers {
            if b.register >= 16 || b.slot != b.register {
                return Err(format!("sampler s{} at slot {}", b.register, b.slot));
            }
            if b.comparison {
                comparison_samplers |= 1 << b.register;
            }
        }
        let mut sample_pairs = Vec::with_capacity(r.sample_pairs.len());
        for &(t, s) in &r.sample_pairs {
            if t >= 128 || s >= 16 {
                return Err(format!("t{t} sampled with s{s}"));
            }
            sample_pairs.push((t as u8, s as u8));
        }
        let mut uavs = Vec::with_capacity(r.uavs.len());
        // DXBC declares no typed UAV arrays: every slot is required
        let optional_uavs = 0u32;
        for u in &r.uavs {
            let n = u.register;
            let (slot, kind) = match u.kind {
                TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. } => {
                    (UAV_BUFFER_SLOT_BASE + n, UavSlotKind::Words)
                }
                k => {
                    let ty = match k {
                        TextureKind::Buffer => TextureType::TextureBuffer,
                        TextureKind::Texture1D | TextureKind::Texture2D => TextureType::D2,
                        TextureKind::Texture1DArray | TextureKind::Texture2DArray => {
                            TextureType::D2Array
                        }
                        TextureKind::Texture3D => TextureType::D3,
                        _ => return Err(format!("UAV u{n} of kind {k:?}")),
                    };
                    (
                        UAV_TEXTURE_SLOT_BASE + n,
                        UavSlotKind::Typed(ty, u.component),
                    )
                }
            };
            // DXBC: registers u0-u15 only
            if n as usize >= RAW_UAV_SLOTS || u.slot != slot || stage == ShaderStage::Vertex {
                return Err(format!("UAV u{n} at slot {}", u.slot));
            }
            uavs.push((n as u8, kind));
        }
        // DXBC raw / structured SRVs are texture buffers unless MslOpt::SRVBUF put them in
        // buffers (pixel and compute shaders, slots below the constant buffers)
        let mut srv_buffers = Vec::with_capacity(r.srv_buffers.len());
        for b in &r.srv_buffers {
            if b.register >= 128 || b.slot >= CBUFFER_SLOT_BASE || stage == ShaderStage::Vertex {
                return Err(format!("SRV buffer t{} at slot {}", b.register, b.slot));
            }
            srv_buffers.push((b.register as u8, b.slot as u8));
        }
        let uav_sizes = match r.uav_sizes_slot {
            None => false,
            Some(UAV_SIZES_SLOT) => true,
            Some(s) => return Err(format!("UAV sizes at slot {s}")),
        };
        Ok(Shader {
            index,
            sref: vmmate_gpucmd::manifest::ShaderRef::of(dxbc),
            recorded: std::sync::atomic::AtomicBool::new(false),
            translate_us: 0,
            stage,
            cbuffers: r.cbuffer_mask(),
            cb_bytes,
            textures: r.texture_mask(),
            depth_textures,
            uint_textures,
            sint_textures,
            texture_types,
            samplers: r.sampler_mask(),
            comparison_samplers,
            sample_pairs,
            unsupported,
            heap_args: false,
            tex_record,
            heap_uavs: false,
            writes_layer: t.writes_layer,
            writes_viewport: stage == ShaderStage::Vertex
                && t.source.contains("[[viewport_array_index]]"),
            color_outputs: t.color_outputs,
            writes_depth: t.writes_depth,
            uavs,
            optional_uavs,
            uav_sizes,
            loop_hits: r.loop_hits,
            uav_counters: r.uav_counters,
            srv_buffers,
            threads,
            mesh_link: None,
            compute: BuildSlot::new(),
            air_opts: (stage == ShaderStage::Compute).then(|| ctx.msl_options()),
            inputs: t.inputs,
            entry: t.entry.into(),
            dxil: false,
            pending: Mutex::new(Some(t.source)),
            built: BuildSlot::new(),
            born: ctx.created,
            needed: AtomicBool::new(false),
            batch_failed: AtomicBool::new(false),
            timing: ctx.timing.clone(),
            dxbc: dxbc.into(),
            vertex_variants: Variants::default(),
            masked: Variants::default(),
            gs,
            object_variants: Variants::default(),
            mesh_variants: Variants::default(),
            dxil_opts: None,
            cover: std::sync::OnceLock::new(),
        })
    }
}

/// The D3D component class of a DXIL element type (`vmmate_dxil::meta::comp`).
fn dxil_class(comp: u32) -> ComponentType {
    use vmmate_dxil::meta::comp;
    match comp {
        comp::U16 | comp::U32 | comp::U64 | comp::PACKED_U8X32 => ComponentType::Uint,
        comp::I1 | comp::I16 | comp::I32 | comp::I64 | comp::PACKED_S8X32 => ComponentType::Sint,
        _ => ComponentType::Float,
    }
}

/// The bits `register..register + count` of a slot mask of `width` bits, or None past it.
fn slot_bits(register: u32, count: u32, width: u32) -> Option<u128> {
    let end = register.checked_add(count.max(1))?;
    if end > width {
        return None;
    }
    let n = end - register;
    let ones = if n >= 128 {
        u128::MAX
    } else {
        (1u128 << n) - 1
    };
    Some(ones << register)
}

/// Slots an SRV or sampler binding takes in the stage's masks and `texture_types`: `slots` (the
/// MSL array's length) for ordinary resources, and `count` (its first slot for an unbounded array)
/// for depth SRVs and comparison samplers, whose draws fail when a tail slot holds a non-depth
/// texture or an unbound or non-comparison sampler.
fn bound_slots(count: u32, slots: u32, depth: bool, comparison: bool) -> u32 {
    if depth || comparison { count } else { slots }
}

/// A D3D12 slot map in vmmate-dxil's terms, and the translation options of a DXIL shader with it
/// (`srv_buffers`: [`srv_buffers_enabled`] for its kind; variants translate with the same options).
fn dxil_slot_options(
    map: Option<Vec<vmmate_gpucmd::slotmap::Entry>>,
    srv_buffers: bool,
) -> (
    Option<Vec<vmmate_dxil::msl::SlotRange>>,
    vmmate_dxil::Options,
) {
    use vmmate_dxil::meta::ResClass;
    let class_of = |c: u32| match c {
        0 => ResClass::Srv,
        1 => ResClass::Uav,
        2 => ResClass::Cbv,
        _ => ResClass::Sampler,
    };
    let map: Option<Vec<vmmate_dxil::msl::SlotRange>> = map.map(|m| {
        m.iter()
            .map(|e| vmmate_dxil::msl::SlotRange {
                class: class_of(e.class),
                space: e.space,
                lower: e.lower,
                count: e.count,
                slot: e.slot,
            })
            .collect()
    });
    let opts = vmmate_dxil::Options {
        binding: match &map {
            Some(m) => vmmate_dxil::msl::Binding::SlotMap(m.clone()),
            None => vmmate_dxil::msl::Binding::Slots,
        },
        srv_buffers,
        texture_records: false,
        alpha_to_red: 0,
        drop_depth: false,
        msl: msl_opt(),
        coverage: vmmate_dxil::Coverage::default(),
    };
    (map, opts)
}

impl ShaderCache {
    /// A DXIL (Shader Model 6) container, translated by vmmate-dxil with the slot binding
    /// model (`Binding::Slots`, vmmate-dxbc's contract: CBVs at buffer(16 + n), SRVs at
    /// texture(n), samplers at sampler(n), typed UAVs at texture(112 + n), raw UAVs at
    /// buffer(UAV_BUFFER_SLOT_BASE + n)); register space 0 only (docs/designs/d3d12.md 12.3).
    /// `code`: the container; `map`: its slot map (registers placed by a D3D12 root
    /// signature); `whole`: the bytes as sent (the shader's identity).
    fn translate_dxil(
        ctx: &Ctx,
        code: &[u8],
        map: Option<Vec<vmmate_gpucmd::slotmap::Entry>>,
        whole: &[u8],
        index: u32,
    ) -> Result<Shader, String> {
        use vmmate_dxil::container::ShaderKind as K;
        use vmmate_dxil::meta::{ResClass, ResKind, sem};
        let mut parsed = vmmate_dxil::parse(code).map_err(|e| format!("dxil: {e}"))?;
        // `ulong` 64-bit typed UAV textures only where ulong atomics run (next caps mode and
        // a passed self-test, which `Executor::gpu_hello` runs before any shader; review b3b)
        if ctx.atomic64 != Some(true) {
            vmmate_dxil::meta::narrow_atomic64(&mut parsed.info.resources);
        }
        let (map, opts) = dxil_slot_options(map, srv_buffers_enabled(parsed.kind));
        // Geometry shaders: validated (translated once with unlinked inputs) and described;
        // their mesh functions are translated per (vertex shader, topology) at draw time
        let tess_stage = matches!(parsed.kind, K::Hull | K::Domain);
        let (mut t, gs) = if tess_stage {
            // validated and described alone; their kernels / functions are translated per
            // (vertex, hull, domain shader) when a tessellated draw needs them (tess.rs)
            let t = vmmate_dxil::msl::tess::describe(&parsed, &opts).map_err(|e| {
                let msg = format!("dxil translate: {e}");
                dump_failed(whole, code, &msg);
                msg
            })?;
            (t, None)
        } else if parsed.kind == K::Geometry {
            let info = vmmate_dxil::msl::gs::gs_info(&parsed)
                .map_err(|e| format!("dxil geometry shader: {e}"))?;
            let t = vmmate_dxil::msl::gs::translate_gs_mesh(&parsed, None, &opts, None).map_err(
                |e| {
                    let msg = format!("dxil translate: {e}");
                    dump_failed(whole, code, &msg);
                    msg
                },
            )?;
            (t, Some(info))
        } else {
            let fail = |e: vmmate_dxil::Error| {
                let msg = format!("dxil translate: {e}");
                dump_failed(whole, code, &msg);
                msg
            };
            // the base vertex / pixel function only: object, mesh and tessellation
            // variants (translated later with `opts`) keep the slot layout
            let mut t = if ctx.texture_records && matches!(parsed.kind, K::Vertex | K::Pixel) {
                let ro = vmmate_dxil::Options {
                    texture_records: true,
                    ..opts.clone()
                };
                vmmate_dxil::msl::translate_shader(&parsed, &ro).map_err(fail)?
            } else {
                vmmate_dxil::msl::translate_shader(&parsed, &opts).map_err(fail)?
            };
            // a record holds one id per texture_types entry, in register order: an array
            // the MSL sized differently from its D3D count (an unbounded range) or ranges
            // on overlapping registers (the translator falls back itself) keep the slot layout
            if t.texture_records && !records_layout_matches(&t) {
                t = vmmate_dxil::msl::translate_shader(&parsed, &opts).map_err(fail)?;
            }
            (t, None)
        };
        dump_msl(whole, code, &t.source);
        if gs.is_some() || tess_stage {
            // never compiled on its own
            t.source = String::new();
        }
        let info = &parsed.info;
        let stage = match t.stage {
            K::Vertex => ShaderStage::Vertex,
            K::Pixel => ShaderStage::Pixel,
            K::Compute => ShaderStage::Compute,
            K::Geometry => ShaderStage::Geometry,
            K::Hull => ShaderStage::Hull,
            K::Domain => ShaderStage::Domain,
            K::Mesh => ShaderStage::Mesh,
            K::Amplification => ShaderStage::Amplification,
            k => return Err(format!("DXIL {k:?} shaders are not supported yet")),
        };
        let mesh_stage = matches!(stage, ShaderStage::Mesh | ShaderStage::Amplification);
        let threads = if stage == ShaderStage::Compute || mesh_stage {
            let g = t.threads_per_group;
            let n = g.iter().try_fold(1u32, |a, &v| a.checked_mul(v));
            // D3D12: at most 128 threads per mesh or amplification thread group
            let max = if mesh_stage {
                128
            } else {
                MAX_THREADS_PER_GROUP
            };
            if g.contains(&0) || n.is_none_or(|n| n > max) {
                return Err(format!("thread group {g:?}"));
            }
            g
        } else {
            [0; 3]
        };
        let mesh_link = mesh_stage.then(|| {
            Box::new(vmmate_dxil::Translated {
                source: String::new(),
                ..t.clone()
            })
        });
        let mut inputs = Vec::with_capacity(t.vertex_inputs.len());
        for v in &t.vertex_inputs {
            if v.attribute >= vmmate_dxbc::msl::MAX_VERTEX_ATTRIBUTES || v.cols == 0 || v.cols > 4 {
                return Err(format!("vertex input {}{}", v.semantic, v.semantic_index));
            }
            let mask = ((1u16 << v.cols) - 1) as u8;
            inputs.push(VertexInput {
                semantic: v.semantic.clone(),
                semantic_index: v.semantic_index,
                register: v.attribute,
                attribute: v.attribute,
                mask,
                used: mask,
                component: dxil_class(v.comp),
            });
        }
        let mut cbuffers = 0u16;
        let mut cb_bytes = [0u32; CB_SLOTS];
        for b in &t.constant_buffers {
            let n = b.register as usize;
            if n >= CB_SLOTS || b.space != 0 || b.slot != CBUFFER_SLOT_BASE + b.register {
                return Err(format!(
                    "constant buffer b{} space {} at slot {}",
                    b.register, b.space, b.slot
                ));
            }
            cbuffers |= 1 << n;
            // dynamically indexed buffers ask for 64 KiB (the executor pads a smaller one)
            cb_bytes[n] = b.bytes.min(65536);
        }
        // component types and comparison samplers come from the container's resource table
        // by slot: the resource the slot model placed there
        let typed = |class: ResClass, reg: u32| {
            info.resources.list(class).iter().find(|r| {
                vmmate_dxil::msl::slot_of(map.as_deref(), class, r.space, r.lower, r.size)
                    .is_some_and(|(slot, _)| slot == reg)
            })
        };
        let (mut textures, mut uint_textures, mut sint_textures) = (0u128, 0u128, 0u128);
        let (mut depth_textures, mut samplers, mut comparison_samplers) = (0u128, 0u16, 0u16);
        let mut texture_types = Vec::new();
        let mut uavs = Vec::new();
        let mut optional_uavs = 0u32;
        let mut uav_sizes = false;
        let mut uav_counters = 0u8;
        let mut srv_buffers: Vec<(u8, u8)> = Vec::new();
        let mut unsupported = None;
        for r in &t.resources {
            if r.space != 0 {
                return Err(format!(
                    "register space {} (slot binding is space 0 only)",
                    r.space
                ));
            }
            let ty = match r.kind {
                ResKind::Texture1D | ResKind::Texture2D => Some(TextureType::D2),
                ResKind::Texture1DArray | ResKind::Texture2DArray => Some(TextureType::D2Array),
                ResKind::TextureCube => Some(TextureType::Cube),
                ResKind::TextureCubeArray => Some(TextureType::CubeArray),
                ResKind::Texture3D => Some(TextureType::D3),
                ResKind::Texture2DMS => Some(TextureType::D2Multisample),
                ResKind::TypedBuffer | ResKind::RawBuffer | ResKind::StructuredBuffer => {
                    Some(TextureType::TextureBuffer)
                }
                _ => None,
            };
            match r.class {
                ResClass::Srv if r.buffer => {
                    // a buffer slot below the constant buffers, one register
                    if r.slot as usize >= RAW_UAV_SLOTS
                        || r.register >= 128
                        || r.slots != 1
                        || !matches!(stage, ShaderStage::Pixel | ShaderStage::Compute)
                        || srv_buffers.iter().any(|&(_, s)| u32::from(s) == r.slot)
                    {
                        return Err(format!(
                            "SRV t{} as a buffer at slot {}",
                            r.register, r.slot
                        ));
                    }
                    uav_sizes = true;
                    srv_buffers.push((r.register as u8, r.slot as u8));
                }
                ResClass::Srv => {
                    let count = bound_slots(r.count, r.slots, r.depth, false);
                    let bits = slot_bits(r.register, count, 128)
                        .filter(|_| r.slot == r.register)
                        .ok_or_else(|| {
                            format!("texture t{} x{} at slot {}", r.register, count, r.slot)
                        })?;
                    textures |= bits;
                    let Some(ty) = ty else {
                        unsupported = Some(MS_TEXTURE_ARRAYS);
                        continue;
                    };
                    for k in 0..count.max(1) {
                        texture_types.push(((r.register + k) as u8, ty));
                    }
                    if r.depth {
                        depth_textures |= bits;
                    }
                    if matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer) {
                        uint_textures |= bits;
                    } else if let Some(d) = typed(ResClass::Srv, r.register) {
                        match dxil_class(d.comp) {
                            ComponentType::Uint => uint_textures |= bits,
                            ComponentType::Sint => sint_textures |= bits,
                            ComponentType::Float => {}
                        }
                    }
                }
                ResClass::Sampler => {
                    let comparison =
                        typed(ResClass::Sampler, r.register).is_some_and(|s| s.sampler_kind == 1);
                    let count = bound_slots(r.count, r.slots, false, comparison);
                    let bits = slot_bits(r.register, count, 16)
                        .filter(|_| r.slot == r.register)
                        .ok_or_else(|| format!("sampler s{} at slot {}", r.register, r.slot))?
                        as u16;
                    samplers |= bits;
                    if comparison {
                        comparison_samplers |= bits;
                    }
                }
                ResClass::Uav => {
                    let n = r.register;
                    if n as usize >= UAV_SLOTS || stage == ShaderStage::Vertex {
                        return Err(format!("UAV u{n} x{}", r.count));
                    }
                    if r.counter {
                        // the translator places counters of u0-u7 only
                        if n >= 8 {
                            return Err(format!("UAV counter of u{n}"));
                        }
                        uav_counters |= 1 << n;
                    }
                    let raw = matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer);
                    // raw/structured: u0-u15; typed also 16-31 (numbered apart)
                    if (r.count > 1 || n as usize >= RAW_UAV_SLOTS) && raw {
                        return Err(format!("UAV u{n} x{}", r.count));
                    }
                    let (slot, kind) = match r.kind {
                        ResKind::RawBuffer | ResKind::StructuredBuffer => {
                            uav_sizes = true;
                            (UAV_BUFFER_SLOT_BASE + n, UavSlotKind::Words)
                        }
                        k => {
                            let ty = match k {
                                ResKind::TypedBuffer => TextureType::TextureBuffer,
                                ResKind::Texture1D | ResKind::Texture2D => TextureType::D2,
                                ResKind::Texture1DArray | ResKind::Texture2DArray => {
                                    TextureType::D2Array
                                }
                                ResKind::Texture3D => TextureType::D3,
                                _ => return Err(format!("UAV u{n} of kind {k:?}")),
                            };
                            let c = typed(ResClass::Uav, n)
                                .map_or(ComponentType::Float, |d| dxil_class(d.comp));
                            (
                                crate::bind::uav_texture_slot(n as u8),
                                UavSlotKind::Typed(ty, c),
                            )
                        }
                    };
                    if r.slot != slot {
                        return Err(format!("UAV u{n} at slot {}", r.slot));
                    }
                    // a typed array takes the consecutive slots the MSL declares (the
                    // translator cuts it at the slot model's room); elements past the first
                    // may stay unbound
                    let room = RAW_UAV_SLOTS as u32 - n % RAW_UAV_SLOTS as u32;
                    let count = r.slots.clamp(1, room);
                    for i in 0..count {
                        uavs.push(((n + i) as u8, kind));
                        if i > 0 {
                            optional_uavs |= 1 << (n + i);
                        }
                    }
                }
                // constant buffers: from `constant_buffers` above
                ResClass::Cbv => {}
            }
        }
        // SRV buffers take slots no raw UAV (buffer(#)) uses (the translator picks free
        // ones, also past UAV counters; checked, as a collision would read the wrong buffer)
        for &(reg, slot) in &srv_buffers {
            if uavs.iter().any(|&(n, k)| {
                k == UavSlotKind::Words && UAV_BUFFER_SLOT_BASE + u32::from(n) == u32::from(slot)
            }) {
                return Err(format!("SRV t{reg} as a buffer at raw UAV slot {slot}"));
            }
        }
        let writes_layer = stage == ShaderStage::Vertex
            && info.outputs.iter().any(|e| e.kind == sem::RT_ARRAY_INDEX);
        let writes_viewport = stage == ShaderStage::Vertex
            && info
                .outputs
                .iter()
                .any(|e| e.kind == sem::VIEWPORT_ARRAY_INDEX);
        let mut color_outputs = 0u8;
        if stage == ShaderStage::Pixel {
            for e in info.outputs.iter().filter(|e| e.kind == sem::TARGET) {
                for r in 0..e.rows {
                    let n = e.indices.get(r as usize).copied().unwrap_or(r);
                    if n < 8 {
                        color_outputs |= 1 << n;
                    }
                }
            }
        }
        // a texture record lists the textures in register order (its MSL members are)
        texture_types.sort_by_key(|&(n, _)| n);
        Ok(Shader {
            index,
            sref: vmmate_gpucmd::manifest::ShaderRef::of(whole),
            recorded: std::sync::atomic::AtomicBool::new(false),
            translate_us: 0,
            stage,
            cbuffers,
            cb_bytes,
            textures,
            depth_textures,
            uint_textures,
            sint_textures,
            texture_types,
            samplers,
            comparison_samplers,
            sample_pairs: Vec::new(),
            unsupported,
            heap_args: t.heap_args,
            tex_record: t.texture_records,
            heap_uavs: t.heap_uavs,
            writes_layer,
            writes_viewport,
            color_outputs,
            writes_depth: t.writes_depth,
            uavs,
            optional_uavs,
            uav_sizes: uav_sizes || t.loop_hits,
            loop_hits: t.loop_hits,
            uav_counters,
            srv_buffers,
            threads,
            mesh_link,
            compute: BuildSlot::new(),
            air_opts: None,
            inputs,
            entry: t.entry.into(),
            dxil: true,
            pending: Mutex::new(Some(t.source)),
            built: BuildSlot::new(),
            born: ctx.created,
            needed: AtomicBool::new(false),
            batch_failed: AtomicBool::new(false),
            timing: ctx.timing.clone(),
            dxbc: code.into(),
            vertex_variants: Variants::default(),
            masked: Variants::default(),
            gs,
            object_variants: Variants::default(),
            mesh_variants: Variants::default(),
            dxil_opts: Some(opts),
            cover: std::sync::OnceLock::new(),
        })
    }
}

/// The object-to-mesh payload length of an amplification + mesh pipeline (DXIL). The only
/// source of that length: vmmate-dxil's link check, which refuses a mesh shader that reads
/// more payload than the amplification shader writes (on the GPU it would read past the
/// payload), a payload-reading mesh shader without an amplification stage, and payloads over
/// 16 KiB. Never take one shader's `payload_bytes` alone (dxil-v2 review, 2026-10-28).
pub fn link_mesh(
    amp: Option<&vmmate_dxil::Translated>,
    mesh: &vmmate_dxil::Translated,
) -> Result<u32, String> {
    vmmate_dxil::msl::check_payload_link(amp, mesh).map_err(|e| format!("mesh pipeline: {e}"))?;
    // what the amplification stage writes covers what the mesh stage reads (checked above)
    Ok(amp.map_or(0, |a| a.payload_bytes))
}

/// A stream-output object (protocol 1.7 `CreateStreamOutput`): a geometry shader (or a
/// vertex shader passed through) and where its stream-0 vertices go. Bound like a
/// geometry shader; draws with it run as mesh draws whose mesh function also writes the
/// targets (vmmate-dxbc `gs::translate_so_mesh`).
pub struct StreamOutput {
    /// Pipeline key part (unique, from the shader cache's indices).
    pub index: u32,
    /// The pipeline key part of draws into D3D12 targets (origin variants, `so12.rs`).
    pub index12: u32,
    /// The geometry shader, or the vertex shader (`passthrough`).
    pub shader: Arc<Shader>,
    pub passthrough: bool,
    pub layout: vmmate_dxbc::msl::gs::SoLayout,
    /// Primitives each geometry shader invocation outputs, when that is fixed: the draw
    /// then places every primitive itself, in order; else invocations append.
    pub fixed: Option<u32>,
    /// Vertices per output primitive (geometry shaders).
    vpp: u32,
    /// Geometry shader instances (1 without).
    pub instances: u32,
    mesh_variants: Variants<(u32, InputTopology, bool)>,
}

impl StreamOutput {
    pub fn new(
        (index, index12): (u32, u32),
        shader: Arc<Shader>,
        layout: vmmate_dxbc::msl::gs::SoLayout,
    ) -> Result<StreamOutput, String> {
        let (passthrough, fixed, vpp, instances) = match (shader.stage, shader.gs) {
            // DXIL geometry shaders: fixed placement when every invocation outputs the same
            // primitives, else (or when that cannot be told) append (vmmate-dxil
            // `gs::fixed_primitives`)
            (ShaderStage::Geometry, Some(info)) if shader.dxil => (
                false,
                vmmate_dxil::parse(&shader.dxbc)
                    .and_then(|g| vmmate_dxil::msl::gs::fixed_primitives(&g))
                    .ok()
                    .flatten(),
                info.output_class,
                info.instances.max(1),
            ),
            (ShaderStage::Geometry, Some(info)) => (
                false,
                vmmate_dxbc::msl::gs::fixed_primitives(&shader.dxbc)
                    .map_err(|e| format!("stream output: {e}"))?,
                info.output_class,
                info.instances.max(1),
            ),
            // the vertex shader's primitives: one per input primitive (vertices per
            // primitive follow the draw's topology)
            (ShaderStage::Vertex, _) => (true, Some(1), 0, 1),
            _ => return Err("stream output needs a geometry or vertex shader".into()),
        };
        Ok(StreamOutput {
            index,
            index12,
            shader,
            passthrough,
            layout,
            fixed,
            vpp,
            instances,
            mesh_variants: Variants::default(),
        })
    }

    /// Vertices per output primitive of draws with `topology`.
    pub fn vertices_per_primitive(&self, topology: InputTopology) -> u32 {
        if !self.passthrough {
            return self.vpp;
        }
        match topology {
            InputTopology::PointList => 1,
            InputTopology::LineList | InputTopology::LineStrip => 2,
            _ => 3,
        }
    }

    /// The mesh function for draws with vertex shader `vs` and `topology` (compiled on
    /// first use per pair), writing D3D12 targets when `origin` (`so12.rs`).
    pub fn mesh_function(
        &self,
        dev: &Device,
        vs: &Shader,
        topology: InputTopology,
        origin: bool,
    ) -> Result<Arc<Built>, String> {
        self.mesh_variants
            .get_or_build(&(vs.index, topology, origin), || {
                let source = match (self.shader.dxil, vs.dxil, self.shader.dxil_options()) {
                    (false, false, _) => {
                        use vmmate_dxbc::msl::gs::{translate_so_mesh, translate_so_mesh_origin};
                        let gs = (!self.passthrough).then_some(&self.shader.dxbc[..]);
                        let translate = if origin {
                            translate_so_mesh_origin
                        } else {
                            translate_so_mesh
                        };
                        translate(gs, &vs.dxbc, topology, &self.layout)
                            .map(|t| (t.source, t.entry.to_string()))
                            .map_err(|e| format!("translate (stream output): {e}"))
                    }
                    (true, true, Some(opts)) => vmmate_dxil::parse(&vs.dxbc)
                        .and_then(|vsh| {
                            use vmmate_dxil::msl::gs::{
                                translate_so_mesh, translate_so_passthrough,
                            };
                            if self.passthrough {
                                return translate_so_passthrough(
                                    &vsh,
                                    opts,
                                    topology,
                                    &self.layout,
                                    origin,
                                );
                            }
                            let gs = vmmate_dxil::parse(&self.shader.dxbc)?;
                            translate_so_mesh(&gs, &vsh, opts, topology, &self.layout, origin)
                        })
                        .map(|t| (t.source, t.entry))
                        .map_err(|e| format!("translate (stream output): {e}")),
                    (true, true, None) => {
                        Err("stream output: a DXIL shader without options".to_string())
                    }
                    _ => Err("stream output mixing DXBC and DXIL shaders".to_string()),
                };
                source.and_then(|(source, entry)| {
                    if profiling() {
                        eprintln!(
                            "vmmate-gpu: stream output {} mesh MSL:\n{source}",
                            self.index
                        );
                    }
                    build(dev, &source, &entry)
                })
            })
    }
}

/// DXIL raw / structured SRVs read through buffers (vmmate-dxil `Options::srv_buffers`; on
/// per stage, `VMMATE_GPU_SRV_BUFFERS` below; texture buffers otherwise).
/// A DXIL translation's SRV textures fit the texture record the executor sends: one id per
/// D3D array element in ascending register order, which holds only when every array has
/// its D3D length in the MSL and no two ranges share a register.
fn records_layout_matches(t: &vmmate_dxil::msl::Translated) -> bool {
    use vmmate_dxil::meta::ResClass;
    srv_ranges_fit_record(
        t.resources
            .iter()
            .filter(|r| r.class == ResClass::Srv && !r.buffer)
            .map(|r| (r.register, r.count, r.slots)),
    )
}

/// [`records_layout_matches`] on (register, D3D count, MSL slots) per SRV texture range.
fn srv_ranges_fit_record(srvs: impl Iterator<Item = (u32, u32, u32)>) -> bool {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for (register, count, slots) in srvs {
        if slots != count.max(1) {
            return false;
        }
        ranges.push((register, count.max(1)));
    }
    ranges.sort_unstable();
    !ranges
        .windows(2)
        .any(|w| u64::from(w[0].0) + u64::from(w[0].1) > u64::from(w[1].0))
}

fn srv_buffers_enabled(kind: vmmate_dxil::container::ShaderKind) -> bool {
    use vmmate_dxil::container::ShaderKind as K;
    // `VMMATE_GPU_SRV_BUFFERS`: unset / `all` = pixel and compute, `ps` = pixel shaders only,
    // `cs` = compute only, `0` = none. d3d12-perf4 kept compute on texture buffers after single
    // runs where `all` lost (Occlusion 151 vs 220 FPS); d3d12-perf5 traced it to the GPU clock:
    // those runs sat at 733-901 MHz while a CPU-heavy build shared the power budget, and at the
    // same clock `all` and `ps` match (lab14: 223 / 222 at 1398 MHz, 126.5 / 143 at 733-780 MHz;
    // the "slow" kernel was a depth resolve with no SRV buffers, overlapping the main pass)
    static MODE: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    let (ps, cs) =
        *MODE.get_or_init(
            || match vmmate_brand::var("VMMATE_GPU_SRV_BUFFERS").ok().as_deref() {
                Some("0") => (false, false),
                Some("ps") => (true, false),
                Some("cs") => (false, true),
                _ => (true, true),
            },
        );
    match kind {
        K::Pixel => ps,
        K::Compute => cs,
        _ => false,
    }
}

/// `VMMATE_GPU_DUMP_MSL=1` or `=failed` (debugging): which shaders [`dump_msl`] /
/// [`dump_failed`] keep. `1`: every one (and the failures); `failed`: only those whose
/// translation failed.
fn dump_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(
        || match vmmate_brand::var("VMMATE_GPU_DUMP_MSL").as_deref() {
            Ok("1") => 2,
            Ok("failed") => 1,
            _ => 0,
        },
    )
}

/// A DXIL shader whose translation failed (`VMMATE_GPU_DUMP_MSL=failed` or `=1`): its
/// container as `<fnv64>.dxil` and the error as `<fnv64>.err.txt`, beside [`dump_msl`]'s
/// files (same directory, safety rules and byte cap).
fn dump_failed(whole: &[u8], container: &[u8], err: &str) {
    if dump_mode() >= 1 {
        dump_files(whole, &[("dxil", container), ("err.txt", err.as_bytes())]);
    }
}

/// `VMMATE_GPU_DUMP_MSL=1` (debugging): every DXIL shader translated is kept in the Wine
/// prefix's `C:\vmmate\msl` (the sandbox lets the environment write there) as
/// `<fnv64>.dxil` (the container) and `<fnv64>.metal` (its MSL), the hash of the bytes as
/// sent. The guest controls `drive_c`, so the directories below the prefix are opened one by
/// one without following links (`O_NOFOLLOW`; a linked `C:\vmmate` turns dumping off), files
/// are created exclusively (`O_EXCL | O_NOFOLLOW`: existing files and links are left alone),
/// and a process dumps at most `DUMP_CAP` bytes.
fn dump_msl(whole: &[u8], container: &[u8], msl: &str) {
    if dump_mode() >= 2 {
        dump_files(whole, &[("dxil", container), ("metal", msl.as_bytes())]);
    }
}

/// `VMMATE_GPU_DUMP_MSL=1`: a DXBC shader as `<fnv64>.dxbc` and its MSL as `<fnv64>.metal`,
/// beside [`dump_msl`]'s files (cache-served ones too). Geometry and tessellation shaders,
/// whose functions are translated per draw, have no MSL here and are skipped.
fn dump_dxbc(dxbc: &[u8], msl: &str) {
    if dump_mode() >= 2 && !msl.is_empty() {
        dump_files(dxbc, &[("dxbc", dxbc), ("metal", msl.as_bytes())]);
    }
}

fn dump_files(whole: &[u8], files: &[(&str, &[u8])]) {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicU64, Ordering};
    const DUMP_CAP: u64 = 256 << 20;
    static DIR: std::sync::OnceLock<Option<OwnedFd>> = std::sync::OnceLock::new();
    static DUMPED: AtomicU64 = AtomicU64::new(0);
    let Some(dir) = DIR
        .get_or_init(|| {
            if dump_mode() == 0 {
                return None;
            }
            dump_dir(&std::path::PathBuf::from(std::env::var_os("WINEPREFIX")?))
        })
        .as_ref()
    else {
        return;
    };
    let need: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
    if DUMPED
        .fetch_add(need, Ordering::Relaxed)
        .saturating_add(need)
        > DUMP_CAP
    {
        return;
    }
    let hash = whole.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    });
    for &(ext, bytes) in files {
        let Ok(name) = std::ffi::CString::new(format!("{hash:016x}.{ext}")) else {
            continue;
        };
        // SAFETY: dir is an open directory fd; name is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o644 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: fd was just opened and is owned here.
            let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            let _ = f.write_all(bytes);
        }
    }
}

/// `<prefix>/drive_c/vmmate/msl`, created as needed, each component below the prefix opened
/// with `O_NOFOLLOW | O_DIRECTORY` (`guestfs`). None: a component is a link, or cannot be
/// made or opened.
fn dump_dir(prefix: &std::path::Path) -> Option<std::os::fd::OwnedFd> {
    crate::guestfs::open_dir(prefix, &["drive_c", "vmmate", "msl"], true)
}

#[cfg(test)]
mod dump_tests {
    use super::{count_refusal, refusal_class, refusals};

    #[test]
    fn refusals_are_counted_per_class() {
        assert_eq!(
            refusal_class("dxil translate: unsupported: ps: UAV register >= 16 in the slot model"),
            "ps: UAV register >= ## in the slot"
        );
        assert_eq!(
            refusal_class("vs: unsupported: UAV register >= 16 in the slot model"),
            "vs: UAV register >= ## in the slot"
        );
        assert_eq!(
            refusal_class("dxil translate: unsupported: 64-bit resource atomics"),
            "##-bit resource atomics"
        );
        assert_eq!(
            refusal_class("dx.op.waveMatch (165)"),
            "dx.op.waveMatch (###)"
        );
        count_refusal("test-only reason 12 a");
        count_refusal("test-only reason 34 a");
        let r = refusals();
        assert!(
            r.contains(&("test-only reason ## a".to_string(), 2)),
            "{r:?}"
        );
    }

    /// OBS1: each distinct failed translation counts once, as DXBC or DXIL, and the
    /// append/consume class beside it; a success counts as translated only.
    #[test]
    fn failed_translations_are_classified() {
        // gpu-test-guard: cpu-only: counters only, no Metal object
        use std::sync::Arc;
        let t = super::Timing::default();
        let err = |m: &str| -> super::Outcome { Err(Arc::from(m)) };
        super::counted(
            &t,
            &err(
                "test-only u0 (append/consume counters need a hidden counter buffer; not implemented)",
            ),
            || false,
        );
        super::counted(&t, &err("test-only dxbc refusal"), || false);
        super::counted(
            &t,
            &err("dxil translate: test-only append/consume counter of u1"),
            || true,
        );
        super::counted(&t, &err("dxil translate: test-only refusal"), || true);
        super::counted(&t, &err("dxil translate: test-only refusal 2"), || true);
        let o = std::sync::atomic::Ordering::Relaxed;
        assert_eq!(
            (
                t.failed_dxbc.load(o),
                t.failed_dxil.load(o),
                t.failed_append.load(o)
            ),
            (2, 3, 2)
        );
        assert_eq!(t.translated.load(o), 0);
        assert!(!super::is_dxil_code(b"DXBC not a real container"));
        assert!(!super::is_dxil_code(&[]));
    }

    #[test]
    fn dump_dir_refuses_a_linked_component() {
        let base = std::env::temp_dir().join(format!("vmm-dump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (good, bad, elsewhere) = (base.join("good"), base.join("bad"), base.join("elsewhere"));
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(bad.join("drive_c")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, bad.join("drive_c").join("vmmate")).unwrap();
        assert!(super::dump_dir(&good).is_some());
        assert!(good.join("drive_c/vmmate/msl").is_dir());
        assert!(super::dump_dir(&bad).is_none());
        assert!(
            !elsewhere.join("msl").exists(),
            "nothing made through the link"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod dxil_tests {
    use super::*;

    fn corpus(name: &str) -> Vec<u8> {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../vmmate-dxil/tests/corpus/dgs/"
        );
        std::fs::read(format!("{p}{name}")).unwrap()
    }

    /// A shader of its own, with no UAVs until the test adds them (the stage plays no part).
    fn plain() -> Shader {
        let s = ShaderCache::default()
            .get_or_compile(1, ShaderStage::Vertex, &corpus("HelloTexture-VSMain.cso"))
            .unwrap();
        // the cache went with the temporary: this is the only reference
        let s = Arc::into_inner(s).unwrap();
        assert!(!s.heap_uavs && s.uavs.is_empty());
        s
    }

    /// Declared UAVs and heap UAV records of every stage keep a draw from being skipped: the
    /// tessellation pre-pass runs the vertex and hull shaders' writes, a geometry shader
    /// writes in its object and mesh stages (review: vertex-declared UAVs were missed).
    #[test]
    fn any_stage_writing_uavs_makes_a_draw_write() {
        use crate::prewarm::draw_writes_uavs as writes;
        let declared = || {
            let mut s = plain();
            s.uavs.push((0, UavSlotKind::Words));
            s
        };
        let heap = || {
            let mut s = plain();
            s.heap_uavs = true;
            s
        };
        let p = plain();
        assert!(!writes(&p, Some(&p), Some(&p), Some((&p, &p))));
        for w in [declared(), heap()] {
            assert!(writes(&w, None, None, None), "vertex");
            assert!(writes(&p, Some(&w), None, None), "pixel");
            assert!(writes(&p, None, Some(&w), None), "geometry");
            assert!(writes(&p, None, None, Some((&w, &p))), "hull");
            assert!(writes(&p, None, None, Some((&p, &w))), "domain");
        }
    }

    /// The HelloWorld samples' DXIL shaders reach the cache with the slot contract: vertex
    /// inputs by semantic, the constant buffer at b0, texture t0 and sampler s0, one target.
    #[test]
    fn dgs_dxil_shaders_translate_with_slots() {
        let mut c = ShaderCache::default();
        let vs = c
            .get_or_compile(1, ShaderStage::Vertex, &corpus("HelloTexture-VSMain.cso"))
            .unwrap();
        assert!(vs.dxil);
        let sem: Vec<_> = vs.inputs.iter().map(|i| i.semantic.as_str()).collect();
        assert_eq!(sem, ["POSITION", "TEXCOORD"]);
        let ps = c
            .get_or_compile(2, ShaderStage::Pixel, &corpus("HelloTexture-PSMain.cso"))
            .unwrap();
        assert_eq!((ps.textures, ps.samplers, ps.color_outputs), (1, 1, 1));
        let cb = c
            .get_or_compile(
                3,
                ShaderStage::Vertex,
                &corpus("HelloConstBuffers-VSMain.cso"),
            )
            .unwrap();
        assert_eq!(cb.cbuffers, 1);
        assert!(cb.cb_bytes[0] >= 16);
        // the same bytes are one shader; the wrong stage is refused
        assert!(
            c.get_or_compile(4, ShaderStage::Pixel, &corpus("HelloTexture-VSMain.cso"))
                .is_err()
        );
        // a pool translation (VMMATE_XLATE_POOL=1, default off) is counted when its job's completion
        // runs, which may be just after its waiter got the result
        let t0 = std::time::Instant::now();
        while c.compiled < 3 && t0.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(1));
            c.sync();
        }
        assert_eq!(c.compiled, 3);
    }

    /// Godot's NIR-to-DXIL shaders bind at registers set * 10^8 + binding * 10^5 (push
    /// constants at b1700000000): a D3D12 pipeline's slot map places them in the slot model.
    #[test]
    fn godot_shader_translates_with_a_slot_map() {
        use vmmate_gpucmd::slotmap::{Entry, attach};
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../vmmate-dxil/tests/corpus/godot47/BlitShaderRD-47227a8b5a2ac260.cso"
        );
        let b = std::fs::read(p).unwrap();
        let mut c = ShaderCache::default();
        // without a map: the register is past the slot limit
        assert!(c.get_or_compile(1, ShaderStage::Pixel, &b).is_err());
        let e = |class, lower, slot| Entry {
            class,
            space: 0,
            lower,
            count: 1,
            slot,
        };
        let map = [e(2, 1_700_000_000, 3), e(0, 0, 5), e(3, 0, 2)];
        let ps = c
            .get_or_compile(2, ShaderStage::Pixel, &attach(&b, &map).unwrap())
            .unwrap();
        assert!(ps.dxil);
        assert_eq!(ps.cbuffers, 1 << 3);
        assert_eq!(ps.cb_bytes[3], 96);
        assert_eq!((ps.textures, ps.samplers), (1 << 5, 1 << 2));
        assert_eq!(ps.texture_types, [(5, TextureType::D2Array)]);
        // a map that misses a register the shader uses fails the shader
        let short = attach(&b, &map[..2]).unwrap();
        assert!(c.get_or_compile(3, ShaderStage::Pixel, &short).is_err());
        // a map on DXBC is refused; a malformed map too
        let mut bad = attach(&b, &map).unwrap();
        let n = bad.len();
        bad[n - 8] = 7;
        assert!(c.get_or_compile(4, ShaderStage::Pixel, &bad).is_err());
    }

    /// Texture records (`VMMATE_GPU_RECORDS`) on DXIL pixel shaders with a slot map
    /// (vmmate-dxil tests/hlsl/records.hlsl): disjoint SRV ranges use the record with ids in
    /// register order; ranges on overlapping slots (t0[4] and t2 of another space) and an
    /// unbounded array keep the slot layout, as the record's ids would not line up.
    #[test]
    fn dxil_texture_records_fall_back_on_overlap_and_unbounded_arrays() {
        use vmmate_gpucmd::slotmap::{Entry, attach};
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../vmmate-dxil/tests/slots/");
        let b = |name: &str| std::fs::read(format!("{dir}records-{name}.cso")).unwrap();
        let e = |class, space, lower, count, slot| Entry {
            class,
            space,
            lower,
            count,
            slot,
        };
        // SRV 0, sampler 3, CBV 2
        let map = [
            e(0, 0, 0, 4, 0),
            e(0, 1, 2, 1, 2),
            e(0, 2, 0, 2, 0),
            e(0, 2, 3, 1, 3),
            e(0, 4, 2, u32::MAX, 2),
            e(3, 0, 0, 1, 0),
            e(2, 0, 0, 1, 0),
        ];
        let mut c = ShaderCache::with_texture_records(true);
        let regs = |sh: &Shader| sh.texture_types.iter().map(|t| t.0).collect::<Vec<_>>();
        let d = c
            .get_or_compile(
                1,
                ShaderStage::Pixel,
                &attach(&b("disjoint"), &map).unwrap(),
            )
            .unwrap();
        assert!(d.tex_record);
        assert_eq!(regs(&d), [0, 1, 3]);
        let o = c
            .get_or_compile(2, ShaderStage::Pixel, &attach(&b("overlap"), &map).unwrap())
            .map(|s| s.tex_record);
        // the slot layout binds t2 twice, which Metal may refuse; never a record
        assert!(!o.clone().unwrap_or(false), "{o:?}");
        let u = c
            .get_or_compile(
                3,
                ShaderStage::Pixel,
                &attach(&b("unbounded"), &map).unwrap(),
            )
            .unwrap();
        assert!(!u.tex_record);
        assert_eq!(regs(&u), (2..112).collect::<Vec<u8>>());
        assert_eq!(u.textures, ((1u128 << 110) - 1) << 2);
        // the records-off cache never uses them
        let mut off = ShaderCache::default();
        let d = off
            .get_or_compile(
                1,
                ShaderStage::Pixel,
                &attach(&b("disjoint"), &map).unwrap(),
            )
            .unwrap();
        assert!(!d.tex_record);
    }

    #[test]
    fn srv_ranges_fit_a_record_only_disjoint_and_full_length() {
        let fit = |v: &[(u32, u32, u32)]| srv_ranges_fit_record(v.iter().copied());
        assert!(fit(&[]));
        assert!(fit(&[(3, 1, 1), (0, 2, 2)]));
        assert!(fit(&[(0, 0, 1), (1, 1, 1)]), "count 0 is one texture");
        assert!(!fit(&[(0, 4, 4), (2, 1, 1)]), "t0[4] and t2 overlap");
        assert!(!fit(&[(2, 1, 1), (2, 1, 1)]), "same register twice");
        assert!(!fit(&[(0, 0, 126)]), "unbounded sized to the room");
        assert!(!fit(&[(u32::MAX, 2, 2), (u32::MAX, 1, 1)]), "no wrap");
    }

    /// Typed UAV arrays take the slots the MSL declares (elements past the first optional);
    /// a slot map numbering typed UAVs apart puts them at 16-31, bound at texture 112 + k.
    #[test]
    fn typed_uav_arrays_take_declared_slots() {
        use vmmate_gpucmd::slotmap::{Entry, attach};
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../vmmate-dxil/tests/");
        let b = std::fs::read(format!("{dir}corpus/feature/cs_uav_arrays-main.cso")).unwrap();
        let mut c = ShaderCache::default();
        let typed = |sh: &Shader| -> Vec<u8> {
            sh.uavs
                .iter()
                .filter(|(_, k)| matches!(k, UavSlotKind::Typed(..)))
                .map(|&(n, _)| n)
                .collect()
        };
        let sh = c.get_or_compile(1, ShaderStage::Compute, &b).unwrap();
        assert_eq!(typed(&sh), [1, 2, 3, 4]);
        assert_eq!(sh.optional_uavs, 0b1_1100);
        let e = |class, lower, count, slot| Entry {
            class,
            space: 0,
            lower,
            count,
            slot,
        };
        // UAV class 1, CBV 2
        let map = [e(1, 0, 1, 0), e(1, 1, 4, 16), e(2, 0, 1, 0)];
        let sh = c
            .get_or_compile(2, ShaderStage::Compute, &attach(&b, &map).unwrap())
            .unwrap();
        assert_eq!(typed(&sh), [16, 17, 18, 19]);
        assert_eq!(sh.optional_uavs, 0b1110 << 16);
        assert!(sh.uavs.contains(&(0, UavSlotKind::Words)));
        assert_eq!(crate::bind::uav_texture_slot(17), UAV_TEXTURE_SLOT_BASE + 1);
        // an unbounded array: the room the map gives (3), not u5..u15
        let u = std::fs::read(format!("{dir}slots/slots-unbounded_uavs.cso")).unwrap();
        let map = [
            Entry {
                class: 1,
                space: 1,
                lower: 2,
                count: 3,
                slot: 5,
            },
            e(2, 0, 1, 0),
        ];
        let sh = c
            .get_or_compile(3, ShaderStage::Compute, &attach(&u, &map).unwrap())
            .unwrap();
        assert_eq!(typed(&sh), [5, 6, 7]);
    }

    #[test]
    fn variants_compile_outside_the_list_lock_and_once_per_key() {
        let v = Arc::new(Variants::<u32>::default());
        let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let slow = {
            let v = v.clone();
            std::thread::spawn(move || {
                v.get_or_build(&1, || {
                    in_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    Err("one".into())
                })
                .is_ok()
            })
        };
        in_rx.recv().unwrap();
        // another key finishes while the first is still compiling
        let other = v.get_or_build(&2, || Err("two".into())).unwrap();
        assert_eq!(
            other.as_ref().as_ref().err().map(String::as_str),
            Some("two")
        );
        go_tx.send(()).unwrap();
        assert!(slow.join().unwrap());
        // built once: a failure is cached like a success
        let again = v.get_or_build(&1, || unreachable!()).unwrap();
        assert_eq!(
            again.as_ref().as_ref().err().map(String::as_str),
            Some("one")
        );
    }

    #[test]
    fn slot_masks_stay_in_range() {
        assert_eq!(slot_bits(0, 1, 16), Some(1));
        assert_eq!(slot_bits(2, 4, 128), Some(0b11_1100));
        assert_eq!(slot_bits(15, 2, 16), None);
        assert_eq!(slot_bits(0, 128, 128), Some(u128::MAX));
        assert_eq!(slot_bits(u32::MAX, 2, 128), None);
    }

    /// Unbounded depth SRV and comparison sampler arrays keep their first slot only; other SRV
    /// and sampler arrays bind every slot of the MSL array.
    #[test]
    fn depth_and_comparison_arrays_keep_their_first_slot() {
        assert_eq!(bound_slots(0, 111, false, false), 111);
        assert_eq!(bound_slots(0, 111, true, false), 0);
        assert_eq!(
            slot_bits(1, bound_slots(0, 111, true, false), 128),
            Some(1 << 1)
        );
        assert_eq!(bound_slots(0, 111, false, true), 0);
        assert_eq!(slot_bits(0, bound_slots(0, 16, false, true), 16), Some(1));
        assert_eq!(bound_slots(4, 4, false, false), 4);
        assert_eq!(bound_slots(4, 4, true, false), 4);
        assert_eq!(bound_slots(4, 4, false, true), 4);
    }

    fn mesh(name: &str) -> vmmate_dxil::Translated {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../vmmate-dxil/tests/corpus/mesh/"
        );
        let b = std::fs::read(format!(
            "{p}Samples__Desktop__D3D12MeshShaders__src__{name}.cso"
        ))
        .unwrap();
        let c = vmmate_dxil::container::Container::parse(&b).unwrap();
        let layout = match c.root_signature() {
            Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
            None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(&b).unwrap().info),
        };
        let opts = vmmate_dxil::Options {
            binding: vmmate_dxil::msl::Binding::Root(layout),
            ..Default::default()
        };
        // through the crate's worker thread (translate), never on the caller's stack
        vmmate_dxil::translate(&b, &opts).unwrap()
    }

    /// A mesh pipeline's payload length comes only from the link check: a mesh shader reading
    /// more than its amplification shader writes, or a payload without one, is refused.
    #[test]
    fn mesh_payload_only_from_the_link_check() {
        let a = mesh("MeshletCull__MeshletAS.hlsl.main.as_6_5");
        let m = mesh("MeshletCull__MeshletMS.hlsl.main.ms_6_5");
        assert!(m.payload_bytes > 0);
        assert_eq!(link_mesh(Some(&a), &m), Ok(a.payload_bytes));
        let mut small = a.clone();
        small.payload_bytes = m.payload_bytes - 1;
        assert!(link_mesh(Some(&small), &m).is_err());
        assert!(link_mesh(None, &m).is_err());
        // shaders in the wrong roles
        assert!(link_mesh(Some(&m), &m).is_err());
        assert!(link_mesh(None, &a).is_err());
    }
}
