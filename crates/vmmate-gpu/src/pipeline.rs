//! Pipeline cache: (shaders, input layout, pass formats, blend; vertex strides only
//! without dynamic strides) -> one
//! Metal render pipeline, built on first use and reused. Build failures are cached too.
//!
//! With Metal 4 pipelines (default on since DF3; `VMMATE_MTL4_PIPELINES=0` turns them off) on a Metal 4 system ([`Mtl4Pipes`], docs/designs/zero-stutter.md
//! SP1b) plain vertex + fragment pipelines are specialisations of one unspecialised base per
//! [`UnspecKey`]: a new blend or format combination of a shader pair costs microseconds.

use crate::ExecError;
use crate::shader::Shader;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use vmmate_dxbc::msl::gs::{InputTopology, ObjectConfig, PullAttribute};
use vmmate_gpucmd::pipesplit::FixedOutputs;
use vmmate_metal::{
    AttachmentBlend, DYNAMIC_STRIDE, Device, MeshPipelineDesc, PipelineDesc, PixelFormat,
    RenderPipeline, VertexAttribute, VertexFormat, VertexLayout,
};

pub const VERTEX_SLOTS: usize = 16;
pub const COLOR_SLOTS: usize = 8;

/// One input-layout element, resolved at CreateInputLayout (append-aligned offsets
/// computed, format mapped).
#[derive(Clone, Debug)]
pub struct Element {
    pub semantic: String,
    pub index: u32,
    pub format: VertexFormat,
    pub size: u32,
    pub slot: u32,
    pub offset: u32,
    /// 0 = per vertex; n = per instance, advancing every n instances.
    pub step: u32,
    /// Data class of the format (must match the shader input's component type).
    pub class: vmmate_dxbc::msl::ComponentType,
}

pub struct InputLayout {
    /// Pipeline key part: the same for every input layout with the same elements (the
    /// executor interns layouts by `desc`), so pipelines are shared between identical
    /// layouts and a prewarmed pipeline matches whichever of them a draw uses.
    pub serial: u64,
    pub elements: Vec<Element>,
    /// The elements as the app described them (manifest form; also the intern key).
    pub desc: Vec<vmmate_gpucmd::manifest::Element>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    pub vs: u32,
    /// `u32::MAX` = no pixel shader.
    pub ps: u32,
    /// 0 = no input layout.
    pub layout: u64,
    /// Strides of the vertex buffers the layout reads (0 for unused slots).
    /// Strides of the vertex buffers the layout reads (0 for unused slots; all 0 with
    /// dynamic strides, where the stride comes with each binding).
    pub strides: [u32; VERTEX_SLOTS],
    /// MTLPixelFormat of color attachment i (0 = none).
    pub colors: [u16; COLOR_SLOTS],
    /// MTLPixelFormat of the depth attachment (0 = none).
    pub depth: u16,
    /// The resolved blend state.
    pub blend: BlendState,
    /// Point-list topology: the vertex function variant writing `[[point_size]]`.
    pub points: bool,
    /// The vertex function variant adding a constant depth bias (D24 depth attachments).
    pub zbias: bool,
    /// Samples per pixel of the pass's attachments (rasterSampleCount).
    pub samples: u8,
    /// D3D11 SampleMask restricted to the pass's samples, when it clears one of them
    /// (the pixel function variant ANDing its coverage); `u32::MAX` = all samples.
    pub sample_mask: u32,
    /// The vertex shader writes SV_RenderTargetArrayIndex: the draws' primitive
    /// topology class (1 point, 2 line, 3 triangle); 0 otherwise.
    pub layer_class: u8,
    /// The geometry shader (`u32::MAX` = none): a mesh pipeline (vmmate-dxbc gs.rs).
    pub gs: u32,
    /// With a geometry shader: the D3D11 primitive topology (list / strip / adjacency
    /// decide how the object function finds a primitive's vertices); 0 otherwise.
    pub gs_topology: u8,
    /// Hull and domain shader indices (`u32::MAX` = none): a tessellation pipeline
    /// (`tess.rs`; the patch-list topology is in `gs_topology`).
    pub tess: (u32, u32),
}

impl Key {
    /// The part of the key a Metal 4 base pipeline fixes (`vmmate_gpucmd::pipesplit`): None for
    /// pipelines that stay classic (no pixel shader, geometry or tessellation stages, dual-source
    /// blending: AGX aborts the process building an unspecialised base for a fragment function with
    /// a second blend source). Every field
    /// is named, so a new key field does not compile until it is classified here.
    pub(crate) fn unspecialized(&self, fixed: FixedOutputs) -> Option<UnspecKey> {
        let Key {
            vs,
            ps,
            layout,
            strides,
            // specialised: formats, blending and write masks; the depth format is no part of a
            // Metal 4 pipeline
            colors: _,
            depth: _,
            blend:
                BlendState {
                    targets: _,
                    alpha_to_coverage,
                },
            points,
            zbias,
            samples,
            sample_mask,
            layer_class,
            gs,
            // only with a geometry or hull shader
            gs_topology: _,
            tess,
        } = *self;
        if ps == u32::MAX
            || gs != u32::MAX
            || tess != (u32::MAX, u32::MAX)
            || fixed.used == 0
            || fixed.dual_source
        {
            return None;
        }
        Some(UnspecKey {
            vs,
            ps,
            layout,
            strides,
            alpha_to_coverage,
            points,
            zbias,
            samples,
            sample_mask,
            layer_class,
            fixed,
        })
    }
}

/// What one Metal 4 base pipeline serves: every [`Key`] with these fields, whatever its
/// colour formats, blending, write masks and depth format.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct UnspecKey {
    vs: u32,
    ps: u32,
    layout: u64,
    strides: [u32; VERTEX_SLOTS],
    alpha_to_coverage: bool,
    points: bool,
    zbias: bool,
    samples: u8,
    sample_mask: u32,
    layer_class: u8,
    fixed: FixedOutputs,
}

/// The output state a start-up guess takes (`VMMATE_STARTUP_PIPELINES=1`, startup-pipelines.md): the
/// latest draw's ([`GuessOut::of_key`]), else a pass's with D3D11's default states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuessOut {
    pub colors: [Option<PixelFormat>; COLOR_SLOTS],
    pub depth: Option<PixelFormat>,
    pub samples: u8,
    pub sample_mask: u32,
    pub blend: BlendState,
    /// The draws' primitive class: 1 point, 2 line, 3 triangle.
    pub class: u8,
    pub zbias: bool,
}

impl GuessOut {
    /// The output state of a draw with `key` into a pass with these attachment formats.
    pub(crate) fn of_key(
        key: &Key,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        class: u8,
    ) -> GuessOut {
        GuessOut {
            colors,
            depth,
            samples: key.samples,
            sample_mask: key.sample_mask,
            blend: key.blend,
            class,
            zbias: key.zbias,
        }
    }

    /// A pass's attachments with D3D11's default blend, sample mask and triangle lists.
    pub(crate) fn of_pass(
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        samples: u8,
    ) -> GuessOut {
        GuessOut {
            colors,
            depth,
            samples,
            sample_mask: u32::MAX,
            blend: BlendState::default(),
            class: 3,
            zbias: false,
        }
    }
}

/// The keys a draw of these shaders and layout with output state `o` computes (`Executor::update_pipeline`;
/// dynamic strides, no geometry or tessellation stage): one per value of the vertex shader's
/// `writes_layer`, both the same once it is known.
pub(crate) fn guess_keys(
    vs: u32,
    writes_layer: Option<bool>,
    ps: u32,
    layout: u64,
    o: &GuessOut,
) -> [Key; 2] {
    let key = |writes_layer: bool| Key {
        vs,
        ps,
        layout,
        strides: [0; VERTEX_SLOTS],
        colors: o.colors.map(|f| f.map_or(0, |f| f as u16)),
        depth: o.depth.map_or(0, |f| f as u16),
        blend: o.blend,
        points: o.class == 1,
        zbias: o.zbias,
        samples: o.samples,
        sample_mask: o.sample_mask,
        layer_class: if writes_layer { o.class } else { 0 },
        gs: u32::MAX,
        gs_topology: 0,
        tess: (u32::MAX, u32::MAX),
    };
    match writes_layer {
        Some(w) => [key(w); 2],
        None => [key(false), key(true)],
    }
}

/// What a draw's pipeline key is made of, as plain values: the draw has them in its bindings and
/// pass (`Executor::update_pipeline`), the compile lookahead resolves them from the ids of a queued
/// draw (`crate::lookahead`), a D3D12 hint takes them from the pipeline state object
/// (`Executor::prewarm_pipeline_hint`). One function, [`draw_key`], makes the key from them, so
/// the three cannot drift.
pub(crate) struct KeyParts<'a> {
    pub vs: u32,
    /// The vertex shader writes SV_RenderTargetArrayIndex.
    pub writes_layer: bool,
    /// `u32::MAX` = no pixel shader.
    pub ps: u32,
    pub layout: Option<&'a InputLayout>,
    /// Stride of the vertex buffer bound at each slot (0: none); None with dynamic strides.
    pub strides: Option<[u32; VERTEX_SLOTS]>,
    pub colors: [Option<PixelFormat>; COLOR_SLOTS],
    pub depth: Option<PixelFormat>,
    /// The depth attachment's UNORM maximum (`View::depth_unorm`; 0: float, or none).
    pub depth_unorm: u32,
    /// Samples per pixel of the attachments.
    pub samples: u32,
    pub blend: BlendState,
    pub primitive: vmmate_metal::Primitive,
    /// The D3D11 primitive topology.
    pub topology: u32,
    /// The D3D11 SampleMask.
    pub sample_mask: u32,
    /// The rasterizer state's constant depth bias.
    pub bias: f32,
    /// The geometry stage: a geometry shader's index, or a stream-output object's (its D3D12
    /// variant with D3D12 targets); `u32::MAX` = none.
    pub gs: u32,
    /// Hull and domain shader indices (`u32::MAX` = none).
    pub tess: (u32, u32),
}

/// [`KeyParts::gs`] of a draw's bindings: the stream-output object's index when one is bound
/// (`so`: its `index` and `index12`, the second with D3D12 targets, `so12`), else the geometry
/// shader's (`gs`), else none.
pub(crate) fn geometry_stage(so: Option<(u32, u32)>, so12: bool, gs: Option<u32>) -> u32 {
    match (so, gs) {
        (Some((_, index12)), _) if so12 => index12,
        (Some((index, _)), _) => index,
        (None, Some(g)) => g,
        (None, None) => u32::MAX,
    }
}

/// [`KeyParts::strides`] of a draw's bindings: the stride bound at each slot (`stride_at`), which
/// is part of the key only for a draw with an input layout and without dynamic strides.
pub(crate) fn bound_strides(
    dynamic_strides: bool,
    layout: bool,
    stride_at: impl FnMut(usize) -> u32,
) -> Option<[u32; VERTEX_SLOTS]> {
    (!dynamic_strides && layout).then(|| std::array::from_fn(stride_at))
}

/// The pipeline key of a draw with these parts.
pub(crate) fn draw_key(p: &KeyParts<'_>) -> Key {
    let geometry = p.gs != u32::MAX;
    // SampleMask bits that address the attachments' samples
    let bits = 1u32.checked_shl(p.samples).map_or(u32::MAX, |b| b - 1);
    let mut key = Key {
        vs: p.vs,
        ps: p.ps,
        layout: p.layout.map_or(0, |l| l.serial),
        strides: [0; VERTEX_SLOTS],
        colors: p.colors.map(|f| f.map_or(0, |f| f as u16)),
        depth: p.depth.map_or(0, |f| f as u16),
        blend: p.blend,
        points: p.primitive == vmmate_metal::Primitive::Point,
        samples: p.samples as u8,
        // MTLPrimitiveTopologyClass of the draws (layered rendering needs it).
        layer_class: match (p.writes_layer, p.primitive) {
            (false, _) => 0,
            (true, vmmate_metal::Primitive::Point) => 1,
            (true, vmmate_metal::Primitive::Line | vmmate_metal::Primitive::LineStrip) => 2,
            (true, _) => 3,
        },
        sample_mask: match p.sample_mask & bits {
            m if m == bits => u32::MAX,
            m => m,
        },
        gs: p.gs,
        gs_topology: if geometry || p.tess.0 != u32::MAX {
            p.topology.min(255) as u8
        } else {
            0
        },
        // vertex draws through a geometry shader or stream output take no bias (mesh functions);
        // the value is the draw's, the variant the key's
        zbias: !geometry && p.depth_unorm != 0 && p.bias != 0.0,
        tess: p.tess,
    };
    if let (Some(l), Some(strides)) = (p.layout, &p.strides) {
        for e in &l.elements {
            if let (Some(k), Some(s)) = (
                key.strides.get_mut(e.slot as usize),
                strides.get(e.slot as usize),
            ) {
                *k = *s;
            }
        }
    }
    key
}

/// A resolved D3D11 blend state: blend and write mask per color attachment.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct BlendState {
    pub targets: [AttachmentBlend; COLOR_SLOTS],
    pub alpha_to_coverage: bool,
}

/// A built pipeline plus what draws must validate against it.
pub struct Pipeline {
    pub state: RenderPipeline,
    /// Bytecode hashes of its vertex and pixel shaders (0: none), the names
    /// `VMMATE_GPU_PASS_TIMES` attributes pass time to.
    pub shaders: (u64, u64),
    /// Bit s: vertex buffer slot s is read.
    pub used_slots: u16,
    /// Bit s: slot s steps per instance.
    pub per_instance: u16,
    /// Bytes each element of slot s needs (max offset + size over its attributes).
    pub need: [u32; VERTEX_SLOTS],
    /// Instance step rate per slot (1 for per-vertex slots).
    pub rate: [u32; VERTEX_SLOTS],
    /// A geometry shader draw's mesh pipeline: how to launch it.
    pub mesh: Option<MeshDraw>,
    /// A tessellated draw's compute pre-pass (`tess.rs`).
    pub tess: Option<Arc<crate::tess::TessPipe>>,
    /// Built classic on the draw thread because its Metal 4 base was not ready: the base a
    /// prewarm worker should build ([`Mtl4Pipes::queue_base`]).
    pub(crate) base_wanted: Option<UnspecKey>,
}

/// How draws through a mesh pipeline (geometry shader) are launched and bound.
#[derive(Clone, Copy, Debug)]
pub struct MeshDraw {
    pub topology: InputTopology,
    /// Input primitives per object threadgroup.
    pub prims_per_group: u32,
    pub object_threads: u32,
    /// Object-stage buffer slot of the index buffer.
    pub index_slot: u32,
}

/// Who builds a pipeline: a draw waits for it (never for a Metal 4 base), a prewarm worker
/// does not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Path {
    Draw,
    Worker,
    /// A base job (`Prewarm::submit_base`, or a guess's first step): the only path that builds a
    /// part's base.
    Base,
    /// A start-up guess's job (`Prewarm::guess_pipeline`): its worker builds the part's base
    /// (`Base`), then the key as `Worker`; it never reaches [`build`] itself.
    Guess,
}

/// What a build does with a shader part seen for the first time: (build its base now, ask for its
/// base). Without `first_base` (`VMMATE_STARTUP_PIPELINES` off, or after the start-up phase) as
/// before: nothing (a base comes from the part's second key). With it a base job builds the base of
/// a part no key was built for yet (a guess), and a classic build of a part's first key asks for its
/// base (`Pipeline::base_wanted`).
pub(crate) fn new_part(path: Path, first_base: bool) -> (bool, bool) {
    match path {
        Path::Base => (first_base, false),
        Path::Draw | Path::Worker | Path::Guess => (false, first_base),
    }
}

/// A Metal 4 base pipeline (unspecialised colour formats, write masks and blending) or why it
/// failed.
type Base = Result<RenderPipeline, Arc<str>>;

/// One shader part's base: absent until a second key of the part shows up.
struct Part {
    base: Arc<crate::prewarm::BuildSlot<Base>>,
    /// A prewarm job for the base was queued.
    queued: bool,
    /// A specialisation of the base failed and was logged (once per part).
    spec_failure_said: bool,
}

/// What a base job ([`Path::Base`]) returns once the part's base is built: it builds no pipeline of
/// its own, so no specialisation or classic build is counted for it.
pub(crate) const BASE_JOB_DONE: &str = "Metal 4 base job: no pipeline of its own";

/// Metal 4 pipeline counters (cumulative; `VMMATE_GPU_STATS` `pipe_*`).
#[derive(Default)]
pub(crate) struct Mtl4Counters {
    pub parts: AtomicU64,
    pub unspec_builds: AtomicU64,
    pub unspec_us: AtomicU64,
    pub unspec_failures: AtomicU64,
    pub specialised: AtomicU64,
    pub specialise_us: AtomicU64,
    pub spec_failures: AtomicU64,
    pub full_builds: AtomicU64,
    pub bases_queued: AtomicU64,
    /// Draw-path specialisations of a ready base (a first draw that found its base ready).
    pub draw_specialised: AtomicU64,
    /// Parts whose base was asked for from their first pairing (`new_part`).
    pub first_bases: AtomicU64,
}

/// An executor's Metal 4 pipelines (`VMMATE_MTL4_PIPELINES` on, the default on a system with MTL4Compiler):
/// its compiler (shared by its threads; a synchronous compile runs at the calling thread's QoS,
/// so utility on prewarm workers) and one base per [`UnspecKey`]. Per executor, since keys name
/// the executor's shader ids.
pub(crate) struct Mtl4Pipes {
    compiler: vmmate_metal::Mtl4Compiler,
    parts: Mutex<HashMap<UnspecKey, Part>>,
    pub counters: Mtl4Counters,
    /// Bases from a part's first pairing ([`new_part`]): `VMMATE_STARTUP_PIPELINES=1` until the
    /// executor's start-up phase ends.
    first_base: std::sync::atomic::AtomicBool,
}

/// `VMMATE_MTL4_PIPELINES`: unset or "1" on; "0" off; anything else
/// on (the default), said once.
pub(crate) fn mtl4_switch(v: Option<&str>) -> bool {
    match v {
        None | Some("1") => true,
        Some("0") => false,
        Some(o) => {
            eprintln!(
                "vmmate-gpu: VMMATE_MTL4_PIPELINES={o:?} is not 0 or 1: Metal 4 pipelines on (the default)"
            );
            true
        }
    }
}

impl Mtl4Pipes {
    /// The executor's Metal 4 pipelines, or None (switch off, or this system has no
    /// MTL4Compiler: said once, classic pipelines as before).
    pub(crate) fn for_device(dev: &Device) -> Option<Arc<Mtl4Pipes>> {
        if !mtl4_switch(vmmate_brand::var("VMMATE_MTL4_PIPELINES").ok().as_deref()) {
            return None;
        }
        Self::with_compiler(dev)
    }

    /// As [`Mtl4Pipes::for_device`] without the switch.
    pub(crate) fn with_compiler(dev: &Device) -> Option<Arc<Mtl4Pipes>> {
        match dev.new_mtl4_compiler() {
            Ok(compiler) => Some(Arc::new(Mtl4Pipes {
                compiler,
                parts: Mutex::new(HashMap::new()),
                counters: Mtl4Counters::default(),
                first_base: std::sync::atomic::AtomicBool::new(false),
            })),
            Err(why) => {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    eprintln!("vmmate-gpu: Metal 4 pipelines off: {why}");
                });
                None
            }
        }
    }

    /// A pipeline state for `desc` (whose functions are `vertex` and `fragment`, as compiled
    /// for the shaders): a specialisation of the base of `part` when it is ready or this is
    /// the part's base job ([`Path::Base`], which builds it), else the classic full build
    /// (and, from the part's second key on while no base job is queued, Some(part) in the
    /// second value: queue its base). Draws and other prewarm jobs never build or wait for a
    /// base, so a draw that takes over or waits for a prewarm slot waits at most a classic
    /// build.
    fn state(
        &self,
        dev: &Device,
        part: UnspecKey,
        desc: &PipelineDesc<'_>,
        vertex: &(vmmate_metal::Library, vmmate_metal::Function),
        fragment: &(vmmate_metal::Library, vmmate_metal::Function),
        path: Path,
    ) -> Result<(RenderPipeline, Option<UnspecKey>), String> {
        let c = &self.counters;
        let (slot, wanted) = {
            let Ok(mut parts) = self.parts.lock() else {
                return Err("Metal 4 pipeline parts: lock poisoned".into());
            };
            match parts.get_mut(&part) {
                None => {
                    let (build, wanted) = new_part(path, self.first_base.load(Ordering::Relaxed));
                    let base = Arc::new(crate::prewarm::BuildSlot::new());
                    parts.insert(
                        part,
                        Part {
                            base: base.clone(),
                            queued: build,
                            spec_failure_said: false,
                        },
                    );
                    c.parts.fetch_add(1, Ordering::Relaxed);
                    if build || wanted {
                        c.first_bases.fetch_add(1, Ordering::Relaxed);
                    }
                    (build.then_some(base), wanted)
                }
                Some(p) => {
                    if matches!(path, Path::Base) || p.base.get().is_some() {
                        if matches!(path, Path::Base) {
                            p.queued = true;
                        }
                        (Some(p.base.clone()), false)
                    } else {
                        (None, !p.queued)
                    }
                }
            }
        };
        let vname = vertex.1.name();
        let fname = fragment.1.name();
        let d = vmmate_metal::Mtl4PipelineDesc {
            vertex: (&vertex.0, &vname),
            fragment: Some((&fragment.0, &fname)),
            colors: desc.colors,
            blend: desc.blend,
            samples: desc.samples,
            alpha_to_coverage: desc.alpha_to_coverage,
            input_primitive: desc.input_primitive,
            attributes: desc.attributes,
            layouts: desc.layouts,
        };
        let base = slot.as_deref().map(|s| {
            s.get_or_build(|| {
                let t = std::time::Instant::now();
                let b = self.compiler.new_unspecialized_pipeline(&d);
                c.unspec_us
                    .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                b.map_err(|e| Arc::from(e.as_str()))
            })
        });
        if matches!(path, Path::Base) {
            // counted once the base is published (only the part's one base job builds it)
            match base {
                Some(Ok(_)) => c.unspec_builds.fetch_add(1, Ordering::Relaxed),
                Some(Err(e)) => {
                    eprintln!(
                        "vmmate-gpu: Metal 4 base pipeline failed (classic builds instead): {e}"
                    );
                    c.unspec_failures.fetch_add(1, Ordering::Relaxed)
                }
                None => 0,
            };
            return Err(BASE_JOB_DONE.into());
        }
        if let Some(Ok(base)) = base {
            let t = std::time::Instant::now();
            match self.compiler.specialize(&d, base) {
                Ok(s) => {
                    c.specialise_us
                        .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                    c.specialised.fetch_add(1, Ordering::Relaxed);
                    if path == Path::Draw {
                        c.draw_specialised.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok((s, None));
                }
                Err(e) => {
                    c.spec_failures.fetch_add(1, Ordering::Relaxed);
                    let first = self.parts.lock().is_ok_and(|mut parts| {
                        parts
                            .get_mut(&part)
                            .is_some_and(|p| !std::mem::replace(&mut p.spec_failure_said, true))
                    });
                    if first {
                        eprintln!(
                            "vmmate-gpu: Metal 4 specialisation failed (classic builds instead;                              said once per shader part): {e}"
                        );
                    }
                }
            }
        }
        c.full_builds.fetch_add(1, Ordering::Relaxed);
        let s = dev.new_render_pipeline(desc)?;
        Ok((s, wanted.then_some(part)))
    }

    /// Bases from a part's first pairing on or off ([`new_part`]).
    pub(crate) fn set_first_base(&self, on: bool) {
        self.first_base.store(on, Ordering::Relaxed);
    }

    /// Marks `part`'s base queued: true the first time (the caller then submits the job).
    pub(crate) fn queue_base(&self, part: UnspecKey) -> bool {
        let Ok(mut parts) = self.parts.lock() else {
            return false;
        };
        let Some(p) = parts.get_mut(&part) else {
            return false;
        };
        if p.queued || p.base.get().is_some() {
            return false;
        }
        p.queued = true;
        self.counters.bases_queued.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The pipeline cache's `Key` hashing (`VMMATE_GPU_DRAWCOST` `pipehash`): SipHash with
/// a random key when off (std's default), else a multiply-rotate hasher (rustc's FxHash step,
/// eight bytes at a time). The keys come from the executor's own resolved state, and a map's
/// worst case under colliding keys costs only this process's own draws, so no flooding defence
/// is needed; the cache's lookups (`get_or_build`, `has_built`, `ready_within`) hash a key a
/// few times per pipeline change, which SipHash makes a visible share of a draw.
#[derive(Clone)]
pub(crate) struct KeyBuild(Option<std::collections::hash_map::RandomState>);

impl Default for KeyBuild {
    fn default() -> KeyBuild {
        KeyBuild(
            (!crate::drawcost::on(crate::drawcost::Cut::PipeHash))
                .then(std::collections::hash_map::RandomState::new),
        )
    }
}

impl std::hash::BuildHasher for KeyBuild {
    type Hasher = KeyHasher;
    fn build_hasher(&self) -> KeyHasher {
        match &self.0 {
            None => KeyHasher::Fast(0),
            Some(s) => KeyHasher::Sip(s.build_hasher()),
        }
    }
}

pub(crate) enum KeyHasher {
    Fast(u64),
    Sip(std::collections::hash_map::DefaultHasher),
}

impl KeyHasher {
    const K: u64 = 0xf135_7aea_2e62_a9c5;

    fn mix(h: &mut u64, w: u64) {
        *h = (h.rotate_left(5) ^ w).wrapping_mul(KeyHasher::K);
    }
}

impl std::hash::Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        let h = match self {
            KeyHasher::Sip(s) => return s.write(bytes),
            KeyHasher::Fast(h) => h,
        };
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            KeyHasher::mix(h, u64::from_le_bytes(*w));
        }
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            // (the length keeps a short tail of zeros apart from no tail)
            KeyHasher::mix(h, u64::from_le_bytes(last) ^ ((rest.len() as u64) << 56));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }
    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        match self {
            KeyHasher::Fast(h) => KeyHasher::mix(h, n),
            KeyHasher::Sip(s) => s.write_u64(n),
        }
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
    fn finish(&self) -> u64 {
        match self {
            // (the multiply leaves the entropy in the top bits; hashbrown takes the bucket from
            // the bottom ones, so rotate it down, as rustc-hash 2 does)
            KeyHasher::Fast(h) => h.rotate_left(26),
            KeyHasher::Sip(s) => s.finish(),
        }
    }
}

type KeyMap<V> = HashMap<Key, V, KeyBuild>;

#[derive(Default)]
pub struct PipelineCache {
    map: KeyMap<Result<Arc<Pipeline>, Arc<str>>>,
    /// Metal 4 pipelines (`VMMATE_MTL4_PIPELINES` on, the default): None = classic only.
    pub(crate) mtl4: Option<Arc<Mtl4Pipes>>,
    /// Pipelines a prewarm job builds (`prewarm`): taken by the first draw that needs one.
    pending: KeyMap<Arc<crate::prewarm::Slot>>,
    /// A hint's two candidate keys (`expect_either`), each to the other: when a draw takes one,
    /// the other, which no draw can ask for, leaves `pending` with it.
    siblings: KeyMap<Key>,
    pub built: u64,
    pub hits: u64,
    /// Time spent building pipelines, including waits for their shaders (microseconds).
    pub build_us: u64,
    /// First uses served by a prewarmed pipeline that was ready, or still being built
    /// (the draw waited for that build: its time is in `build_us`).
    pub prewarm_ready: u64,
    pub prewarm_waited: u64,
    /// First uses that did not find their pipeline ready: built here, or waited for a
    /// prewarm build (the draws a frame stalls on; zero-stutter.md).
    pub compile_waits: u64,
    /// Of `build_us`, the time this thread compiled or waited for Metal libraries
    /// (`shader::lib_wait_us`; startup-pipelines.md: `lib_wait_ms`).
    pub lib_us: u64,
    /// `VMMATE_STARTUP_PIPELINES=1`: a failed build a worker left in a slot is rebuilt by the draw
    /// instead of cached (`worker_failed`), for every job (seed, hints, skipped draws, guesses) and
    /// for the executor's whole life: a worker's failure is never the key's, in start-up or after.
    pub(crate) rebuild_failed: bool,
    /// Worker failures a draw rebuilt itself.
    pub fallbacks: u64,
    /// Pending start-up guesses (`expect_guess`), by key; a guess's two keys share its slot.
    guessed: KeyMap<Arc<crate::prewarm::Slot>>,
    /// Guesses a draw took (built fine), and of those the ones a worker had built (`guesses_wasted`).
    pub guess_taken: u64,
    guess_used: u64,
    /// Builds queued through `Executor::queue_pipeline_build` no draw took yet, oldest first (at
    /// most [`MAX_TRACKED`]), and their keys: the entry point's own key set.
    tracked: std::collections::VecDeque<Tracked>,
    tracked_keys: std::collections::HashSet<Key, KeyBuild>,
    /// Of `tracked`, the lookahead's whose draw is still ahead of the executor (at most
    /// [`MAX_AHEAD`]).
    outstanding: usize,
    pub(crate) ahead: AheadCounts,
    /// First uses that had no job at all; the longest single first-use build on the executor
    /// (with no job, after a worker's failure, or of a job no worker had started) and the longest
    /// single wait of a first use for a worker's build, in microseconds: kept whatever the
    /// switches (the `lookahead:` line's `exec_builds`, `max_build_ms` and `max_wait_ms`).
    pub exec_builds: u64,
    pub max_build_us: u64,
    pub max_wait_us: u64,
    /// FC1 (`vmmate_metal::timing` on): first uses since the profile last read them (at most
    /// [`RECORDS_MAX`]) and the ones past it.
    records: Vec<PipeRecord>,
    records_dropped: u64,
}

/// Most builds tracked for `Executor::queue_pipeline_build`; at it the oldest whose draw the
/// executor passed makes room (`PipelineCache::make_room`). More than [`MAX_AHEAD`], so there is
/// always one.
pub(crate) const MAX_TRACKED: usize = 256;
/// Most lookahead builds whose draw is still ahead of the executor: queued, building, or built and
/// not taken yet.
pub(crate) const MAX_AHEAD: usize = 32;

/// One build queued through `Executor::queue_pipeline_build`.
struct Tracked {
    keys: [Key; 2],
    slot: Arc<crate::prewarm::Slot>,
    /// The ring position after the draw the lookahead queued it for; None once the executor passed
    /// that draw, and for a build a live draw asked for.
    at: Option<u64>,
    /// The lookahead's: counted on the `lookahead:` line.
    ahead: bool,
    /// One more job on a slot another job registered (a seed entry, a hint, a guess), or a build
    /// a hint asked for after it was queued ([`PipelineCache::keep_for_hint`]): never taken out of
    /// `pending`.
    raised: bool,
}

/// Lookahead builds (the `lookahead:` line; plain counters of the executor's thread).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AheadCounts {
    /// Jobs queued (a new slot, or one more job on an unclaimed one).
    pub started: u64,
    /// First uses that found the build finished, waited for it while a worker ran it, or built
    /// it themselves before a worker started: each first use counts in exactly one.
    pub ready: u64,
    pub waited: u64,
    pub taken_over: u64,
    /// Of `dropped`, the builds a first use found failed on their worker (the draw then built the
    /// key itself).
    pub failures: u64,
    /// Builds no draw took and none will: dropped before a worker started
    /// ([`PipelineCache::reap`]), dropped at [`MAX_TRACKED`], or failed on the worker.
    pub dropped: u64,
    /// Builds whose draw the executor passed without taking them, still pending: unused so far.
    pub kept: u64,
}

impl AheadCounts {
    /// Lookahead compiles no draw used (so far).
    pub(crate) fn wasted(&self) -> u64 {
        self.dropped + self.kept
    }
}

/// What `Executor::queue_pipeline_build` does for a key ([`PipelineCache::queueable`]).
pub(crate) enum Queue {
    /// Built, or it has a job a worker claimed or one queued through the entry point: nothing.
    Known,
    /// A cap is reached: nothing.
    Full,
    /// A job into a new slot.
    New,
    /// One more job on this slot, registered by another job no worker has claimed yet.
    Raise(Arc<crate::prewarm::Slot>),
}

/// What a first use of a key gets from its prewarm job ([`PipelineCache::use_job`]).
enum FirstUse {
    /// No job: the draw builds the key.
    NoJob,
    /// A job whose build failed on its worker, a failure that is not the key's: the draw builds.
    Failed,
    /// The job's result: finished before the draw, waited for (`waited`), or built by the draw
    /// because no worker had started (`here`, which also sets `waited`).
    Taken {
        r: crate::prewarm::Built,
        waited: bool,
        here: bool,
        /// The slot's times (FC1: None while `vmmate_metal::timing` was off).
        asked: Option<std::time::Instant>,
        ready: Option<std::time::Instant>,
    },
}

/// Most first uses kept for the profile's `pipe:` lines between two reads
/// ([`PipelineCache::take_records`]); past it they are only counted.
pub(crate) const RECORDS_MAX: usize = 512;

/// One first use of a render pipeline, for the profile's `pipe:` lines (FC1, kept only while
/// `vmmate_metal::timing` is on). Seconds count from the profile's start
/// ([`vmmate_metal::timing::secs`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PipeRecord {
    /// The bytecode hashes of its vertex and pixel shaders (the pipeline manifest's names).
    pub vs: u64,
    pub ps: Option<u64>,
    /// Translation time of those shaders (inline or on the pool), microseconds.
    pub translate_us: u64,
    /// Metal library compiles this first use ran or waited for, microseconds.
    pub lib_us: u64,
    /// How the first use got it: "ready" (its job had finished), "waited" (its job was building),
    /// "here" (its job had not started: the first use built it), "exec" (no job, or the job's
    /// worker failed: the first use built it).
    pub how: &'static str,
    /// First asked for (its job queued, else the first use), ready, and the first use's start and
    /// end.
    pub asked_s: f64,
    pub ready_s: f64,
    pub used_s: f64,
    pub done_s: f64,
}

impl PipeRecord {
    fn of(
        inputs: &Inputs<'_>,
        how: &'static str,
        [asked, ready, used, done]: [std::time::Instant; 4],
        lib_us: u64,
    ) -> PipeRecord {
        let secs = vmmate_metal::timing::secs;
        PipeRecord {
            vs: inputs.vs.sref.hash,
            ps: inputs.ps.map(|p| p.sref.hash),
            translate_us: inputs.vs.translate_us + inputs.ps.map_or(0, |p| p.translate_us),
            lib_us,
            how,
            asked_s: secs(asked),
            ready_s: secs(ready),
            used_s: secs(used),
            done_s: secs(done),
        }
    }

    /// Its engine-log line: `wait_ms` is the part of the first use spent before the pipeline was
    /// ready (0 when it was), `use_ms` the whole first use.
    pub fn line(&self) -> String {
        let ps = self
            .ps
            .map_or_else(|| "-".to_string(), |h| format!("{h:016x}"));
        format!(
            "vmmate-gpu: pipe: v1 t={:.3} vs={:016x} ps={ps} how={} asked={:.3} ready={:.3} wait_ms={:.1} use_ms={:.1} translate_ms={:.1} lib_ms={:.1}",
            self.used_s,
            self.vs,
            self.how,
            self.asked_s,
            self.ready_s,
            ((self.ready_s - self.used_s) * 1e3).max(0.0),
            ((self.done_s - self.used_s) * 1e3).max(0.0),
            self.translate_us as f64 / 1e3,
            self.lib_us as f64 / 1e3,
        )
    }
}

/// Whether a draw rebuilds the key instead of using the slot's result `r`: only a failure a worker
/// produced (`built_here` false), and only with `VMMATE_STARTUP_PIPELINES=1` or for a lookahead
/// build (`rebuild`). A draw's own failure is the key's, and is cached.
pub(crate) fn worker_failed<T, E>(r: &Result<T, E>, built_here: bool, rebuild: bool) -> bool {
    rebuild && !built_here && r.is_err()
}

pub struct Inputs<'a> {
    pub vs: &'a Shader,
    pub ps: Option<&'a Shader>,
    pub layout: Option<&'a InputLayout>,
    pub colors: &'a [Option<PixelFormat>; COLOR_SLOTS],
    pub depth: Option<PixelFormat>,
    /// Bit s: a vertex buffer is bound at slot s.
    pub bound: u16,
    /// Opcode of the draw that needs the pipeline (for errors).
    pub op: u16,
    /// Layouts use DYNAMIC_STRIDE (strides are not part of the key: all zero).
    pub dynamic_strides: bool,
    /// The geometry shader (a mesh pipeline) and the D3D11 topology of the draws.
    pub gs: Option<&'a Shader>,
    /// A stream-output object bound as the geometry stage (its mesh function replaces
    /// the geometry shader's; a mesh pipeline even without a geometry shader).
    pub so: Option<&'a crate::shader::StreamOutput>,
    /// The stream output writes D3D12 targets (origin variants, `so12.rs`).
    pub so_origin: bool,
    pub topology: u32,
    /// The hull and domain shaders: a tessellation pipeline.
    pub tess: Option<(&'a Shader, &'a Shader)>,
}

impl PipelineCache {
    /// A cache building Metal 4 specialisations through `mtl4` (None: classic only).
    pub(crate) fn with_mtl4(mtl4: Option<Arc<Mtl4Pipes>>) -> Self {
        PipelineCache {
            mtl4,
            ..Default::default()
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    fn note(&mut self, r: PipeRecord) {
        if self.records.len() < RECORDS_MAX {
            self.records.push(r);
        } else {
            self.records_dropped += 1;
        }
    }

    /// The first uses recorded since the last call, and how many did not fit (FC1).
    pub(crate) fn take_records(&mut self) -> (Vec<PipeRecord>, u64) {
        (
            std::mem::take(&mut self.records),
            std::mem::take(&mut self.records_dropped),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether the pipeline for `key` is ready within `budget` when it is not built yet:
    /// `Some(true)` built or a prewarm build finished, `Some(false)` a prewarm build is
    /// queued or running and did not finish in time, None no build exists for it.
    pub(crate) fn ready_within(&self, key: &Key, budget: std::time::Duration) -> Option<bool> {
        if self.map.contains_key(key) {
            return Some(true);
        }
        self.pending
            .get(key)
            .map(|slot| slot.wait_for(budget).is_some())
    }

    /// The pipeline built for `key` (or its build error), counted as a hit; None if not built.
    pub(crate) fn cached(&mut self, key: &Key) -> Option<Result<Arc<Pipeline>, ExecError>> {
        let r = self.map.get(key)?;
        self.hits += 1;
        Some(r.clone().map_err(|m| ExecError::Pipeline(m.to_string())))
    }

    /// Whether the pipeline for `key` is built (or failed).
    pub(crate) fn has_built(&self, key: &Key) -> bool {
        self.map.contains_key(key)
    }

    /// A prewarm job builds the pipeline for one of `keys` into `slot` (a hint whose vertex shader
    /// is still translating: which one depends on its `writes_layer`).
    pub(crate) fn expect_either(&mut self, keys: [Key; 2], slot: Arc<crate::prewarm::Slot>) {
        let [a, b] = keys;
        self.expect(a, slot.clone());
        if a != b {
            self.expect(b, slot);
            self.siblings.insert(a, b);
            self.siblings.insert(b, a);
        }
    }

    /// A start-up guess builds the pipeline for one of `keys` into `slot` (as `expect_either`).
    /// Registered only for keys with no pipeline and no job yet, so a draw takes it only on an exact
    /// match and every other key keeps its own path.
    pub(crate) fn expect_guess(&mut self, keys: [Key; 2], slot: Arc<crate::prewarm::Slot>) {
        if !self.guessable(&keys) {
            return;
        }
        for k in keys {
            self.guessed.insert(k, slot.clone());
        }
        self.expect_either(keys, slot);
    }

    /// The prewarm slot registered for exactly `key`, and whether it is a guess; its sibling key
    /// (`expect_either`), which no draw can ask for, leaves with it.
    fn take_pending(&mut self, key: &Key) -> Option<(Arc<crate::prewarm::Slot>, bool)> {
        if let Some(other) = self.siblings.remove(key) {
            self.siblings.remove(&other);
            self.pending.remove(&other);
            self.guessed.remove(&other);
        }
        let guess = self.guessed.remove(key).is_some();
        self.pending.remove(key).map(|s| (s, guess))
    }

    /// Whether a guess for `keys` may be queued: none of them has a pipeline or a job yet.
    pub(crate) fn guessable(&self, keys: &[Key; 2]) -> bool {
        !keys
            .iter()
            .any(|k| self.map.contains_key(k) || self.pending.contains_key(k))
    }

    /// Guesses a worker built (`worker_built`, ok or failed) that no draw used: worker time spent for
    /// nothing so far. Two counters, no walk: `Executor::stats` runs on the display's real-time path.
    pub(crate) fn guesses_wasted(&self, worker_built: u64) -> u64 {
        worker_built.saturating_sub(self.guess_used)
    }

    /// A prewarm job builds the pipeline for `key` into `slot`.
    pub(crate) fn expect(&mut self, key: Key, slot: Arc<crate::prewarm::Slot>) {
        if !self.map.contains_key(&key) {
            self.pending.entry(key).or_insert(slot);
        }
    }

    /// What the entry point may do for `keys` (a build's two candidate keys, the same once the
    /// vertex shader's `writes_layer` is known). A slot another job registered is raised only when
    /// it is registered for exactly these keys, so the extra job builds what that job would.
    /// `lookahead`: counts against [`MAX_AHEAD`].
    pub(crate) fn queueable(&mut self, keys: &[Key; 2], lookahead: bool) -> Queue {
        if keys
            .iter()
            .any(|k| self.map.contains_key(k) || self.tracked_keys.contains(k))
        {
            return Queue::Known;
        }
        let slot = match (self.pending.get(&keys[0]), self.pending.get(&keys[1])) {
            (None, None) => None,
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) && !a.claimed() => Some(a.clone()),
            _ => return Queue::Known,
        };
        if (lookahead && self.outstanding >= MAX_AHEAD) || !self.make_room() {
            return Queue::Full;
        }
        slot.map_or(Queue::New, Queue::Raise)
    }

    /// Room for one more tracked build: at the bound the oldest one whose draw the executor passed
    /// goes, a finished one first, so builds no draw takes never pile up.
    fn make_room(&mut self) -> bool {
        if self.tracked.len() < MAX_TRACKED {
            return true;
        }
        let passed = |t: &Tracked| t.at.is_none();
        let Some(i) = self
            .tracked
            .iter()
            .position(|t| passed(t) && t.slot.get().is_some())
            .or_else(|| self.tracked.iter().position(passed))
        else {
            return false;
        };
        if let Some(t) = self.tracked.remove(i) {
            if t.ahead {
                self.ahead.kept -= 1;
                self.ahead.dropped += 1;
            }
            self.drop_tracked(&t);
        }
        true
    }

    /// `t` is no longer tracked: its keys leave the entry point's key set, and a slot of its own
    /// leaves `pending` with its sibling key, only where the map still holds this very slot (a
    /// slot another job registered stays: `raised`).
    fn drop_tracked(&mut self, t: &Tracked) {
        for k in &t.keys {
            self.tracked_keys.remove(k);
            if !t.raised && self.pending.get(k).is_some_and(|s| Arc::ptr_eq(s, &t.slot)) {
                self.pending.remove(k);
                self.siblings.remove(k);
            }
        }
    }

    fn forget(&mut self, t: &Tracked) {
        for k in &t.keys {
            self.tracked_keys.remove(k);
        }
    }

    /// A job for `keys` was queued through the entry point (after [`queueable`](Self::queueable)
    /// said so) and builds into `slot`: registered for the draw unless another job registered it
    /// (`raised`), and tracked until a draw takes it.
    pub(crate) fn track(
        &mut self,
        keys: [Key; 2],
        slot: Arc<crate::prewarm::Slot>,
        origin: crate::prewarm::Origin,
        raised: bool,
    ) {
        if !raised {
            self.expect_either(keys, slot.clone());
        }
        self.tracked_keys.extend(keys);
        let at = match origin {
            crate::prewarm::Origin::Lookahead { at } => Some(at),
            crate::prewarm::Origin::Draw => None,
        };
        if at.is_some() {
            self.outstanding += 1;
            self.ahead.started += 1;
        }
        self.tracked.push_back(Tracked {
            keys,
            slot,
            at,
            ahead: at.is_some(),
            raised,
        });
    }

    /// The executor is at ring position `at`: lookahead builds whose draw it passed without taking
    /// them (the draw failed, exited early or was dropped by a decode error) stop counting as
    /// ahead. One no worker has claimed leaves `pending` ([`drop_tracked`](Self::drop_tracked)),
    /// and the worker that pops its job later skips it (`prewarm::orphaned`). A running or
    /// finished one stays pending, tracked until [`MAX_TRACKED`]: its key is exact, so a later
    /// draw with that state takes it. `keep`: nothing leaves `pending` here
    /// (`VMMATE_SKIP_DRAW=1`: a skipped draw leaves its slot pending on purpose).
    pub(crate) fn reap(&mut self, at: u64, keep: bool) {
        let mut i = 0;
        while self.outstanding != 0 && i < self.tracked.len() {
            let t = &mut self.tracked[i];
            if !t.at.is_some_and(|p| p < at) {
                i += 1;
                continue;
            }
            t.at = None;
            self.outstanding -= 1;
            if keep || t.raised || t.slot.claimed() {
                self.ahead.kept += 1;
                i += 1;
                continue;
            }
            let Some(t) = self.tracked.remove(i) else {
                break;
            };
            self.drop_tracked(&t);
            self.ahead.dropped += 1;
        }
    }

    /// A hint asked for one of `keys` and got no job of its own, because a build queued through
    /// the entry point is pending for it: that build is the hint's as well from here, so it stays
    /// pending whatever happens to the draw it was queued for (`reap`, `make_room`), as the
    /// hint's own slot would. Nothing with no such build (always, with the lookahead off).
    pub(crate) fn keep_for_hint(&mut self, keys: &[Key; 2]) {
        if !keys.iter().any(|k| self.tracked_keys.contains(k)) {
            return;
        }
        for t in &mut self.tracked {
            if t.keys.iter().any(|k| keys.contains(k)) {
                t.raised = true;
            }
        }
    }

    /// No lookahead job can be queued now ([`MAX_AHEAD`] are ahead of the executor): a scan stops
    /// at the next draw and keeps its place.
    pub(crate) fn ahead_full(&self) -> bool {
        self.outstanding >= MAX_AHEAD
    }

    /// A first use of `key`: the build tracked for it, if any, is no longer tracked. Some(true): it
    /// was the lookahead's.
    fn untrack(&mut self, key: &Key) -> Option<bool> {
        if !self.tracked_keys.contains(key) {
            return None;
        }
        let i = self.tracked.iter().position(|t| t.keys.contains(key))?;
        let t = self.tracked.remove(i)?;
        self.forget(&t);
        match (t.ahead, t.at) {
            (true, Some(_)) => self.outstanding -= 1,
            (true, None) => self.ahead.kept -= 1,
            (false, _) => {}
        }
        Some(t.ahead)
    }

    /// A first use took a lookahead build: counted once. `here`: no worker had started it and the
    /// draw built it; `waited`: it was not finished when the draw came.
    fn ahead_taken(&mut self, waited: bool, here: bool) {
        if here {
            self.ahead.taken_over += 1;
        } else if waited {
            self.ahead.waited += 1;
        } else {
            self.ahead.ready += 1;
        }
    }

    /// A first use of `key` takes its prewarm job's pipeline: done, being built (it waits for
    /// it), or not started (`build` runs here, the job then finds it done). `ahead`: the job is
    /// the lookahead's ([`untrack`](Self::untrack)). A build that failed on its worker is the
    /// key's result only for a seed's, a hint's or a guess's job without
    /// `VMMATE_STARTUP_PIPELINES=1` (as before); a lookahead build's failure never is: the draw
    /// builds the key itself, and the build counts as wasted and failed, never as ready or waited.
    fn use_job(
        &mut self,
        key: &Key,
        ahead: bool,
        build: impl FnOnce() -> crate::prewarm::Built,
    ) -> FirstUse {
        let Some((slot, guess)) = self.take_pending(key) else {
            // (a lookahead build whose slot is gone)
            self.ahead.dropped += u64::from(ahead);
            return FirstUse::NoJob;
        };
        let waited = slot.get().is_none();
        let mut here = false;
        let r = slot
            .get_or_build(|| {
                here = true;
                build()
            })
            .clone();
        if worker_failed(&r, here, self.rebuild_failed || ahead) {
            // the worker's failure is not the key's: the draw builds it as without a job
            self.fallbacks += 1;
            if ahead {
                self.ahead.dropped += 1;
                self.ahead.failures += 1;
            }
            return FirstUse::Failed;
        }
        if !waited {
            self.prewarm_ready += 1;
        } else {
            self.prewarm_waited += 1;
            self.compile_waits += 1;
        }
        if guess && r.is_ok() {
            self.guess_taken += 1;
            if !here {
                self.guess_used += 1;
            }
        }
        if ahead {
            self.ahead_taken(waited, here);
        }
        FirstUse::Taken {
            r,
            waited,
            here,
            asked: slot.asked(),
            ready: slot.ready_at(),
        }
    }

    /// The pipeline for `key`, and whether this call made it (built it, or took it from a
    /// prewarm job) rather than finding it cached.
    pub fn get_or_build(
        &mut self,
        dev: &Device,
        key: &Key,
        inputs: &Inputs<'_>,
    ) -> Result<(Arc<Pipeline>, bool), ExecError> {
        if let Some(r) = self.cached(key) {
            return r.map(|p| (p, false));
        }
        let start = std::time::Instant::now();
        let lib0 = crate::shader::lib_wait_us();
        let mtl4 = self.mtl4.clone();
        let ahead = self.untrack(key) == Some(true);
        // Built from the same key, so a job's pipeline is the one the code below would build.
        let job = self.use_job(key, ahead, || {
            build_prewarm(
                dev,
                key,
                inputs.vs,
                inputs.ps,
                inputs.gs,
                inputs.tess,
                inputs.layout,
                inputs.colors,
                inputs.depth,
                inputs.dynamic_strides,
                mtl4.as_deref(),
                Path::Draw,
            )
        });
        let job = match job {
            FirstUse::Taken {
                r,
                waited,
                here,
                asked,
                ready,
            } => {
                let us = start.elapsed().as_micros() as u64;
                self.build_us += us;
                if here {
                    self.max_build_us = self.max_build_us.max(us);
                } else if waited {
                    self.max_wait_us = self.max_wait_us.max(us);
                }
                let lib = crate::shader::lib_wait_us().saturating_sub(lib0);
                self.lib_us += lib;
                if vmmate_metal::timing::on() {
                    let how = match (here, waited) {
                        (true, _) => "here",
                        (false, true) => "waited",
                        (false, false) => "ready",
                    };
                    let end = std::time::Instant::now();
                    let times = [asked.unwrap_or(start), ready.unwrap_or(end), start, end];
                    self.note(PipeRecord::of(inputs, how, times, lib));
                }
                if waited {
                    count_build(start);
                }
                log_slow_build(
                    start,
                    if here {
                        "built here"
                    } else {
                        "built by a worker"
                    },
                );
                self.map.insert(*key, r.clone());
                return r
                    .map(|p| (p, true))
                    .map_err(|m| ExecError::Pipeline(m.to_string()));
            }
            FirstUse::Failed => {
                // the time until here waited for the worker's build that failed: a wait, not the
                // executor's build (it stays in the first use's total, `build_us`)
                self.max_wait_us = self.max_wait_us.max(start.elapsed().as_micros() as u64);
                true
            }
            FirstUse::NoJob => false,
        };
        self.compile_waits += 1;
        self.exec_builds += u64::from(!job);
        let own = std::time::Instant::now();
        let built = build(dev, key, inputs, mtl4.as_deref(), Path::Draw);
        self.build_us += start.elapsed().as_micros() as u64;
        self.max_build_us = self.max_build_us.max(own.elapsed().as_micros() as u64);
        let lib = crate::shader::lib_wait_us().saturating_sub(lib0);
        self.lib_us += lib;
        if vmmate_metal::timing::on() {
            let end = std::time::Instant::now();
            self.note(PipeRecord::of(
                inputs,
                "exec",
                [start, end, start, end],
                lib,
            ));
        }
        count_build(start);
        log_slow_build(start, "built here");
        let r = match built {
            // Not a property of the key: nothing to cache.
            Err(Fail::Unbound(slot)) => {
                return Err(ExecError::Unbound {
                    op: inputs.op,
                    what: "vertex buffer",
                    slot,
                });
            }
            Err(Fail::Build(m)) => Err(m),
            Ok(p) => {
                self.built += 1;
                Ok(p)
            }
        };
        self.map
            .insert(*key, r.clone().map_err(|m| Arc::from(m.as_str())));
        r.map(|p| (p, true)).map_err(ExecError::Pipeline)
    }
}

/// One pipeline build (or wait for a prewarm job's) on the executor thread since `start`, in the
/// boundary counters' `pso_build` and `pso_build_ns` (CEN1).
pub(crate) fn count_build(start: std::time::Instant) {
    if vmmate_bstats::enabled() {
        vmmate_bstats::unix::add(vmmate_bstats::col::PSO_BUILD, 1);
        vmmate_bstats::unix::add(
            vmmate_bstats::col::PSO_BUILD_NS,
            start.elapsed().as_nanos() as u64,
        );
    }
}

/// Logs a slow first-use pipeline build or wait (5 s or longer), at most 16 lines per process.
fn log_slow_build(start: std::time::Instant, how: &str) {
    let ms = start.elapsed().as_millis();
    if ms < 5_000 {
        return;
    }
    static LINES: AtomicU32 = AtomicU32::new(0);
    if LINES.load(Ordering::Relaxed) < 16 && LINES.fetch_add(1, Ordering::Relaxed) < 16 {
        eprintln!("vmmate-gpu: a draw waited {ms} ms for its pipeline ({how})");
    }
}

/// Builds the pipeline for `key` from the app's own objects off the draw path (a prewarm
/// job, or a draw taking over a job that has not started). Every vertex buffer slot
/// counts as bound: draws check their bindings against the pipeline themselves.
#[allow(
    clippy::too_many_arguments,
    reason = "the pipeline key's parts (shaders, layout, attachment formats) as the prewarm job holds them"
)]
pub(crate) fn build_prewarm(
    dev: &Device,
    key: &Key,
    vs: &Shader,
    ps: Option<&Shader>,
    gs: Option<&Shader>,
    tess: Option<(&Shader, &Shader)>,
    layout: Option<&InputLayout>,
    colors: &[Option<PixelFormat>; COLOR_SLOTS],
    depth: Option<PixelFormat>,
    dynamic_strides: bool,
    mtl4: Option<&Mtl4Pipes>,
    path: Path,
) -> Result<Arc<Pipeline>, Arc<str>> {
    let inputs = Inputs {
        vs,
        ps,
        layout,
        colors,
        depth,
        bound: u16::MAX,
        op: 0,
        dynamic_strides,
        gs,
        so: None,
        so_origin: false,
        topology: u32::from(key.gs_topology),
        tess,
    };
    match build(dev, key, &inputs, mtl4, path) {
        Ok(p) => Ok(p),
        Err(Fail::Build(m)) => Err(Arc::from(m.as_str())),
        Err(Fail::Unbound(s)) => Err(Arc::from(format!("vertex buffer {s} unbound").as_str())),
    }
}

enum Fail {
    /// The shader reads a vertex buffer slot nothing is bound to.
    Unbound(u32),
    Build(String),
}

impl From<String> for Fail {
    fn from(m: String) -> Fail {
        Fail::Build(m)
    }
}

/// Output-fixed pipeline state derived from the pass attachments, blend state, and pixel shader
/// (`ps`: `(color_outputs, writes_depth)` when a pixel shader is bound). Shared by [`build`]
/// (classic, `mesh12`, tessellation, GS, and Metal 4 base keys) and `d12n::pso::outputs`:
/// - `alpha_to_red`: A8-as-R8 targets (bit 4 of the resolved write mask) the PS writes;
/// - `dual_source`: SRC1 blend factors on a blended, written, non-integer target 0;
/// - `drop_depth`: the PS writes `SV_Depth*` and the pass has no depth attachment.
pub(crate) fn fixed_outputs_for(
    colors: &[Option<PixelFormat>; COLOR_SLOTS],
    depth: Option<PixelFormat>,
    blend: &[AttachmentBlend; COLOR_SLOTS],
    ps: Option<(u8, bool)>,
) -> FixedOutputs {
    let integer = colors
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_some_and(|f| f.is_integer()))
        .fold(0u8, |m, (n, _)| m | 1 << n);
    let drop_depth = ps.is_some_and(|(_, writes_depth)| writes_depth) && depth.is_none();
    vmmate_gpucmd::pipesplit::fixed_outputs(
        &colors.map(|c| c.map_or(0, |f| f as u16)),
        &blend.map(|b| crate::prewarm::blend_to(&b)),
        integer,
        ps.map(|(color_outputs, _)| color_outputs),
        drop_depth,
    )
}

fn build(
    dev: &Device,
    key: &Key,
    i: &Inputs<'_>,
    mtl4: Option<&Mtl4Pipes>,
    path: Path,
) -> Result<Arc<Pipeline>, Fail> {
    // a base job for a key that has no base (a guess's first step) compiles nothing
    if path == Path::Base
        && (mtl4.is_none()
            || i.ps.is_none()
            || i.gs.is_some()
            || i.so.is_some()
            || i.tess.is_some()
            || i.vs.stage == vmmate_gpucmd::cmd::ShaderStage::Mesh)
    {
        return Err(Fail::Build(BASE_JOB_DONE.into()));
    }
    let shaders = (i.vs.bytecode_hash(), i.ps.map_or(0, |p| p.bytecode_hash()));
    let mut attributes = Vec::with_capacity(i.vs.inputs.len());
    let mut opts = vmmate_dxbc::msl::Options {
        point_size: key.points,
        z_bias: key.zbias,
        msl: crate::shader::msl_opt(),
        ..Default::default()
    };
    let mut used_slots = 0u16;
    let mut per_instance = 0u16;
    let mut need = [0u32; VERTEX_SLOTS];
    let mut rate = [1u32; VERTEX_SLOTS];
    // geometry shader draws fetch the same elements in the object function
    let mut pulls = Vec::new();
    // Every shader input is bound (even unused ones: Metal needs a vertex descriptor
    // entry per stage-in attribute), at its compact Metal attribute index.
    for input in &i.vs.inputs {
        let (sem, index) = (&input.semantic, input.semantic_index);
        let layout = i.layout.ok_or_else(|| {
            format!("vertex shader reads {sem}{index} but no input layout is set")
        })?;
        let e = layout
            .elements
            .iter()
            .find(|e| e.index == index && e.semantic.eq_ignore_ascii_case(sem))
            .ok_or_else(|| format!("input layout lacks {sem}{index}"))?;
        // D3D hands the shader the element's 32-bit values whatever type it declares
        // (uint data read as int, float data as int): the vertex function variant
        // declares that attribute as the layout feeds it.
        if e.class != input.component {
            let slot = opts
                .input_types
                .get_mut(input.attribute as usize)
                .ok_or_else(|| format!("{sem}{index}: attribute index"))?;
            *slot = Some(e.class);
        }
        let s = e.slot as usize;
        used_slots |= 1 << s;
        need[s] = need[s].max(e.offset.saturating_add(e.size));
        if e.step > 0 {
            per_instance |= 1 << s;
            rate[s] = e.step;
        }
        attributes.push(VertexAttribute {
            location: input.attribute,
            format: e.format,
            buffer: e.slot,
            offset: e.offset,
        });
        pulls.push(PullAttribute {
            attribute: input.attribute,
            format: e.format.0 as u32,
            slot: e.slot,
            offset: e.offset,
            step: e.step,
        });
    }
    let mut layouts = Vec::new();
    for (s, &stride) in key.strides.iter().enumerate() {
        if used_slots & (1 << s) == 0 {
            continue;
        }
        if i.bound & (1 << s) == 0 {
            return Err(Fail::Unbound(s as u32));
        }
        // Dynamic strides: the stride comes with each binding (checked at draw time).
        if !i.dynamic_strides && (stride == 0 || !stride.is_multiple_of(4)) {
            return Err(Fail::Build(format!(
                "vertex buffer {s} stride {stride} (Metal needs a nonzero multiple of 4)"
            )));
        }
        layouts.push(VertexLayout {
            buffer: s as u32,
            stride: if i.dynamic_strides {
                DYNAMIC_STRIDE
            } else {
                stride
            },
            instance_step_rate: if per_instance & (1 << s) != 0 {
                rate[s]
            } else {
                0
            },
        });
    }
    // Attachments up to the last bound one (holes stay None). Integer formats cannot
    // blend (D3D ignores blending on them).
    let n = i
        .colors
        .iter()
        .rposition(|c| c.is_some())
        .map_or(0, |p| p + 1);
    // The fragment variants the output state selects (vmmate_gpucmd::pipesplit, shared with the
    // Metal 4 base key and d12n::pso::outputs).
    let fixed = fixed_outputs_for(
        i.colors,
        i.depth,
        &key.blend.targets,
        i.ps.map(|p| (p.color_outputs, p.writes_depth)),
    );
    let (alpha_to_red, dual, drop_depth) =
        (fixed.alpha_to_red, fixed.dual_source, fixed.drop_depth);
    // Metal takes SRC1 factors on attachment 0 alone and asserts on any other bound target
    // (D3D leaves dual-source blending with more than one target undefined)
    if dual && n > 1 {
        return Err(Fail::Build(
            "dual-source blending with more than one render target".to_string(),
        ));
    }
    let mut blend = key.blend.targets;
    for (n, (b, c)) in blend.iter_mut().zip(i.colors).enumerate() {
        b.write_mask &= vmmate_metal::write_mask::ALL;
        if c.is_some_and(|f| f.is_integer()) {
            b.blend = None;
        }
        // An attachment the pixel shader does not write keeps its contents (what D3D
        // hardware does; Metal refuses to blend into an unwritten attachment).
        if let Some(ps) = i.ps
            && ps.color_outputs & (1 << n) == 0
        {
            b.blend = None;
            b.write_mask = 0;
        }
    }
    // a D3D12 mesh pipeline: the mesh shader in the vertex shader's place (`mesh12`)
    if i.vs.stage == vmmate_gpucmd::cmd::ShaderStage::Mesh {
        let attachments = (&i.colors[..n], &blend[..n]);
        return crate::mesh12::build(dev, key, i, attachments, alpha_to_red, dual, drop_depth)
            .map_err(Fail::Build);
    }
    if let Some((hs, ds)) = i.tess {
        if i.gs.is_some() || i.so.is_some() {
            return Err(Fail::Build(
                "a geometry shader or stream output after tessellation (not implemented)".into(),
            ));
        }
        let index_slot = (0..16u32)
            .find(|s| used_slots & (1 << s) == 0)
            .ok_or_else(|| {
                "tessellated draw: every buffer slot holds a vertex buffer".to_string()
            })?;
        let cfg = ObjectConfig {
            topology: InputTopology::PointList,
            attributes: pulls,
            index_slot,
            gs_instances: 1,
        };
        let (pipe, df) = crate::tess::build_pipe(dev, i.vs, hs, ds, i.topology, &cfg)?;
        let (_lib, vertex) = df?;
        let masked;
        let fragment = match (i.ps, key.sample_mask, dual) {
            (None, u32::MAX, _) => None,
            (None, _, _) => {
                return Err(Fail::Build("a sample mask without a pixel shader".into()));
            }
            (Some(p), u32::MAX, false) if alpha_to_red == 0 && !drop_depth => {
                Some(p.function(dev)?)
            }
            (Some(p), m, d) => {
                masked = p.masked_function(dev, m, d, alpha_to_red, drop_depth)?;
                Some(&masked.as_ref().as_ref().map_err(Clone::clone)?.1)
            }
        };
        let s = pipe.shape;
        let desc = PipelineDesc {
            vertex: &vertex,
            fragment,
            colors: &i.colors[..n],
            depth: i.depth,
            blend: &blend[..n],
            alpha_to_coverage: key.blend.alpha_to_coverage,
            samples: key.samples.into(),
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        };
        // isolines (tess.rs): an ordinary pipeline drawing the domain kernel's line strips
        let state = if pipe.iso.is_some() {
            dev.new_render_pipeline(&PipelineDesc {
                input_primitive: Some(vmmate_metal::Primitive::LineStrip),
                ..desc
            })?
        } else {
            dev.new_tessellation_pipeline(
                &desc,
                &vmmate_metal::Tessellation {
                    // DXIL partitioning 1 integer, 2 pow2, 3 fractional odd, 4 fractional even
                    partition: match s.partitioning {
                        2 => 0,
                        3 => 2,
                        4 => 3,
                        _ => 1,
                    },
                    // the patch-constant kernel clamps to the hull shader's own maximum
                    max_factor: 64,
                    // Metal's domain origin is lower-left, D3D's upper-left: the same domain
                    // coordinates wind the other way (GPU test dxil_tessellated_triangles_keep_d3d_winding;
                    // MoltenVK flips Vulkan's upper-left winding the same way)
                    clockwise: !s.clockwise,
                },
            )?
        };
        return Ok(Arc::new(Pipeline {
            state,
            shaders,
            used_slots,
            per_instance,
            need,
            rate,
            mesh: None,
            tess: Some(Arc::new(pipe)),
            base_wanted: None,
        }));
    }
    if i.gs.is_some() || i.so.is_some() {
        let topology = InputTopology::from_d3d(i.topology).ok_or_else(|| {
            format!(
                "geometry shader draws with topology {} (strips with adjacency are not emulated)",
                i.topology
            )
        })?;
        let index_slot = (0..16u32)
            .find(|s| used_slots & (1 << s) == 0)
            .ok_or_else(|| {
                "geometry shader draw: every buffer slot holds a vertex buffer".to_string()
            })?;
        let cfg = ObjectConfig {
            topology,
            attributes: pulls,
            index_slot,
            gs_instances: match (i.so, i.gs) {
                (Some(so), _) => so.instances,
                (None, Some(gs)) => gs.gs.map_or(1, |g| g.instances),
                (None, None) => 1,
            },
        };
        let shape = i.vs.payload_shape(topology)?;
        let object = i.vs.object_function(dev, &cfg)?;
        let object = &object.as_ref().as_ref().map_err(Clone::clone)?.1;
        let mesh = match (i.so, i.gs) {
            (Some(so), _) => so.mesh_function(dev, i.vs, topology, i.so_origin)?,
            (None, Some(gs)) => gs.mesh_function(dev, i.vs, topology)?,
            (None, None) => return Err(Fail::Build("no geometry stage".into())),
        };
        let mesh = &mesh.as_ref().as_ref().map_err(Clone::clone)?.1;
        let masked;
        // stream output alone (nothing rasterized): no fragment stage
        // Rasterized: stream output may ask for none; with neither a pixel shader nor a
        // depth attachment nothing would be written, so nothing is rasterized either. A
        // mesh pipeline that rasterizes needs a fragment function: depth-only draws get an
        // empty one.
        let rasterize =
            i.so.is_none_or(|so| so.layout.rasterize) && (i.ps.is_some() || i.depth.is_some());
        let ps = i.ps.filter(|_| rasterize);
        let nop;
        let fragment = match (ps, key.sample_mask, dual) {
            (None, _, _) if !rasterize => None,
            (None, u32::MAX, _) => {
                nop = crate::shader::build(
                    dev,
                    "#include <metal_stdlib>\nusing namespace metal;\nfragment void vmm_nop_fragment() {}\n",
                    "vmm_nop_fragment",
                )?;
                Some(&nop.1)
            }
            (None, _, _) => {
                return Err(Fail::Build("a sample mask without a pixel shader".into()));
            }
            (Some(p), u32::MAX, false) if alpha_to_red == 0 && !drop_depth => {
                Some(p.function(dev)?)
            }
            (Some(p), m, d) => {
                masked = p.masked_function(dev, m, d, alpha_to_red, drop_depth)?;
                Some(&masked.as_ref().as_ref().map_err(Clone::clone)?.1)
            }
        };
        let state = dev.new_mesh_pipeline(&MeshPipelineDesc {
            object: Some(object),
            mesh,
            fragment,
            colors: &i.colors[..n],
            depth: i.depth,
            blend: &blend[..n],
            alpha_to_coverage: key.blend.alpha_to_coverage,
            samples: key.samples.into(),
            payload_bytes: shape.bytes(),
            object_threads: shape.object_threads(),
            mesh_threads: 1,
            rasterize,
        })?;
        return Ok(Arc::new(Pipeline {
            state,
            shaders,
            used_slots,
            per_instance,
            need,
            rate,
            tess: None,
            base_wanted: None,
            mesh: Some(MeshDraw {
                topology,
                prims_per_group: shape.prims,
                object_threads: shape.object_threads(),
                index_slot,
            }),
        }));
    }
    let variant = i.vs.vertex_variant(dev, opts)?;
    let vertex = match &variant {
        None => i.vs.built(dev)?,
        Some(b) => b.as_ref().as_ref().map_err(Clone::clone)?,
    };
    let masked;
    let fragment = match (i.ps, key.sample_mask, dual) {
        (None, u32::MAX, _) => None,
        (None, _, _) => {
            return Err(Fail::Build("a sample mask without a pixel shader".into()));
        }
        (Some(p), u32::MAX, false) if alpha_to_red == 0 && !drop_depth => Some(p.built(dev)?),
        (Some(p), m, d) => {
            masked = p.masked_function(dev, m, d, alpha_to_red, drop_depth)?;
            Some(masked.as_ref().as_ref().map_err(Clone::clone)?)
        }
    };
    let desc = PipelineDesc {
        vertex: &vertex.1,
        fragment: fragment.map(|f| &f.1),
        colors: &i.colors[..n],
        depth: i.depth,
        blend: &blend[..n],
        alpha_to_coverage: key.blend.alpha_to_coverage,
        samples: key.samples.into(),
        input_primitive: match key.layer_class {
            0 => None,
            1 => Some(vmmate_metal::Primitive::Point),
            2 => Some(vmmate_metal::Primitive::Line),
            _ => Some(vmmate_metal::Primitive::Triangle),
        },
        attributes: &attributes,
        layouts: &layouts,
    };
    let (state, base_wanted) = match (mtl4, fragment, key.unspecialized(fixed)) {
        (Some(m), Some(f), Some(part)) => m.state(dev, part, &desc, vertex, f, path)?,
        _ if path == Path::Base => return Err(Fail::Build(BASE_JOB_DONE.into())),
        _ => (dev.new_render_pipeline(&desc)?, None),
    };
    Ok(Arc::new(Pipeline {
        state,
        shaders,
        used_slots,
        per_instance,
        need,
        rate,
        mesh: None,
        tess: None,
        base_wanted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prewarm::Slot;

    fn out() -> GuessOut {
        let mut colors = [None; COLOR_SLOTS];
        colors[0] = Some(PixelFormat::Rgba8Unorm);
        GuessOut::of_pass(colors, None, 1)
    }

    fn failed(slot: &Slot, why: &str) {
        let _ = slot.get_or_build(|| Err(Arc::from(why)));
    }

    #[test]
    fn a_guess_is_keyed_as_the_draw_and_both_layer_keys_while_translating() {
        let o = out();
        let [a, b] = guess_keys(3, Some(false), 4, 7, &o);
        assert_eq!(a, b, "known writes_layer: one key");
        assert_eq!((a.vs, a.ps, a.layout), (3, 4, 7));
        assert_eq!(a.colors[0], PixelFormat::Rgba8Unorm as u16);
        assert_eq!(a.colors[1..], [0; COLOR_SLOTS - 1]);
        assert_eq!((a.depth, a.samples, a.sample_mask), (0, 1, u32::MAX));
        assert_eq!(a.blend, BlendState::default());
        assert_eq!((a.points, a.zbias, a.layer_class), (false, false, 0));
        assert_eq!(
            (a.gs, a.gs_topology, a.tess),
            (u32::MAX, 0, (u32::MAX, u32::MAX))
        );
        assert_eq!(a.strides, [0; VERTEX_SLOTS], "dynamic strides");
        let [x, y] = guess_keys(3, None, 4, 7, &o);
        assert_eq!((x.layer_class, y.layer_class), (0, 3), "translating: both");
        assert_eq!(guess_keys(3, Some(true), 4, 7, &o)[0], y);
        let points = GuessOut { class: 1, ..o };
        let [p, _] = guess_keys(3, Some(true), 4, 7, &points);
        assert_eq!((p.points, p.layer_class), (true, 1));
    }

    #[test]
    fn a_draw_key_gives_its_output_state_back() {
        let [k, _] = guess_keys(1, Some(false), 2, 3, &out());
        let k = Key {
            samples: 4,
            sample_mask: 0b0101,
            zbias: true,
            ..k
        };
        let o = GuessOut::of_key(&k, out().colors, Some(PixelFormat::Depth32Float), 3);
        let [g, _] = guess_keys(1, Some(false), 2, 3, &o);
        assert_eq!(
            g,
            Key {
                depth: PixelFormat::Depth32Float as u16,
                ..k
            }
        );
    }

    #[test]
    fn a_wrong_guess_is_never_taken_by_another_key() {
        let mut c = PipelineCache::default();
        let [want, sibling] = guess_keys(1, None, 2, 3, &out());
        let other = Key { vs: 9, ..want };
        let slot = Arc::new(Slot::new());
        c.expect_guess([want, sibling], slot.clone());
        assert!(c.take_pending(&other).is_none(), "a different key");
        let blended = Key {
            blend: BlendState {
                alpha_to_coverage: true,
                ..want.blend
            },
            ..want
        };
        assert!(c.take_pending(&blended).is_none(), "another output state");
        let (got, guess) = c.take_pending(&sibling).expect("its own key");
        assert!(guess && Arc::ptr_eq(&got, &slot));
        assert!(c.take_pending(&want).is_none(), "the sibling left with it");
        assert!(c.guessed.is_empty() && c.pending.is_empty() && c.siblings.is_empty());
    }

    #[test]
    fn a_guess_never_replaces_a_job_or_a_pipeline() {
        let mut c = PipelineCache::default();
        let [k, _] = guess_keys(1, Some(false), 2, 3, &out());
        let job = Arc::new(Slot::new());
        c.expect(k, job.clone());
        c.expect_guess([k, k], Arc::new(Slot::new()));
        let (got, guess) = c.take_pending(&k).expect("the job's slot");
        assert!(!guess && Arc::ptr_eq(&got, &job));
        c.map.insert(k, Err(Arc::from("built")));
        c.expect_guess([k, k], Arc::new(Slot::new()));
        assert!(c.take_pending(&k).is_none() && c.guessed.is_empty());
    }

    #[test]
    fn wasted_guesses_are_worker_builds_no_draw_used() {
        let mut c = PipelineCache::default();
        assert_eq!(c.guesses_wasted(0), 0);
        assert_eq!(c.guesses_wasted(2), 2, "built, not taken");
        c.guess_used = 1;
        assert_eq!(c.guesses_wasted(2), 1);
        // a draw can see a worker's value before the worker counts it
        assert_eq!(c.guesses_wasted(0), 0, "never below zero");
    }

    #[test]
    fn wasted_guesses_cost_the_same_whatever_their_number() {
        // no walk over the guesses: the value comes from the two counters alone
        let mut c = PipelineCache::default();
        for vs in 0..2000 {
            let [k, _] = guess_keys(vs, Some(false), 1, 0, &out());
            let s = Arc::new(Slot::new());
            failed(&s, "finished");
            c.expect_guess([k, k], s);
        }
        assert_eq!(c.guessed.len(), 2000);
        assert_eq!(c.guesses_wasted(7), 7);
        assert_eq!(PipelineCache::default().guesses_wasted(7), 7);
    }

    #[test]
    fn a_key_with_a_job_or_a_pipeline_gets_no_guess() {
        let mut c = PipelineCache::default();
        let [k, sibling] = guess_keys(1, None, 2, 3, &out());
        assert!(c.guessable(&[k, sibling]));
        c.expect(sibling, Arc::new(Slot::new()));
        assert!(!c.guessable(&[k, sibling]), "one of the keys is pending");
        assert!(c.guessable(&[k, k]));
        c.map.insert(k, Err(Arc::from("built")));
        assert!(!c.guessable(&[k, k]), "built");
    }

    #[test]
    fn only_a_workers_failure_is_rebuilt_and_only_with_the_switch() {
        let ok: Result<u8, u8> = Ok(1);
        let err: Result<u8, u8> = Err(1);
        assert!(worker_failed(&err, false, true));
        assert!(
            !worker_failed(&err, true, true),
            "the draw's own failure is the key's"
        );
        assert!(!worker_failed(&ok, false, true));
        assert!(!worker_failed(&err, false, false), "switch off: as before");
        // a slot a worker failed: the draw finds the value without building it
        let slot = Slot::new();
        assert!(slot.build_on_worker(|| Err(Arc::from("refused"))).is_some());
        let mut here = false;
        let r = slot
            .get_or_build(|| {
                here = true;
                Err(Arc::from("draw"))
            })
            .clone();
        assert!(!here);
        assert!(worker_failed(&r, here, true));
    }

    #[test]
    fn first_pairing_bases_only_with_the_switch() {
        for p in [Path::Draw, Path::Worker, Path::Base, Path::Guess] {
            assert_eq!(
                new_part(p, false),
                (false, false),
                "off: as on main ({p:?})"
            );
        }
        assert_eq!(new_part(Path::Base, true), (true, false));
        assert_eq!(new_part(Path::Draw, true), (false, true));
        assert_eq!(new_part(Path::Worker, true), (false, true));
    }

    fn layout(serial: u64, slots: &[u32]) -> InputLayout {
        InputLayout {
            serial,
            elements: slots
                .iter()
                .map(|&slot| Element {
                    semantic: "POSITION".into(),
                    index: 0,
                    format: VertexFormat::HALF4,
                    size: 8,
                    slot,
                    offset: 0,
                    step: 0,
                    class: vmmate_dxbc::msl::ComponentType::Float,
                })
                .collect(),
            desc: Vec::new(),
        }
    }

    /// What a draw has bound, as `Executor::update_pipeline` read it from its bindings and pass.
    #[derive(Clone)]
    struct Bound {
        /// The vertex shader's index and `writes_layer`.
        vs: (u32, bool),
        ps: Option<u32>,
        layout: Option<Arc<InputLayout>>,
        dynamic_strides: bool,
        /// Stride of the buffer bound at each slot.
        vbs: [Option<u32>; VERTEX_SLOTS],
        formats: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        depth_unorm: u32,
        samples: u32,
        blend: BlendState,
        primitive: vmmate_metal::Primitive,
        topology: u32,
        sample_mask: u32,
        bias: f32,
        /// A stream-output object's `index` and `index12`, and whether D3D12 targets are bound.
        so: Option<(u32, u32)>,
        so12: bool,
        gs: Option<u32>,
        tess: Option<(u32, u32)>,
    }

    fn bound() -> Bound {
        let mut formats = [None; COLOR_SLOTS];
        formats[0] = Some(PixelFormat::Rgba8Unorm);
        Bound {
            vs: (3, false),
            ps: Some(4),
            layout: None,
            dynamic_strides: true,
            vbs: [None; VERTEX_SLOTS],
            formats,
            depth: None,
            depth_unorm: 0,
            samples: 1,
            blend: BlendState::default(),
            primitive: vmmate_metal::Primitive::Triangle,
            topology: 4,
            sample_mask: u32::MAX,
            bias: 0.0,
            so: None,
            so12: false,
            gs: None,
            tess: None,
        }
    }

    /// The key as `Executor::update_pipeline` made it inline before [`draw_key`] (f629bcb7),
    /// statement for statement.
    fn inline_key(b: &Bound) -> Key {
        let sample_bits = (1u32 << b.samples) - 1;
        // z_bias: none through a geometry stage; depth_bias: none without a UNORM depth or a bias
        let z_bias = (!(b.gs.is_some() || b.so.is_some()))
            .then(|| {
                (!(b.depth_unorm == 0 || b.bias == 0.0)).then(|| b.bias / b.depth_unorm as f32)
            })
            .flatten();
        let mut key = Key {
            vs: b.vs.0,
            ps: b.ps.unwrap_or(u32::MAX),
            layout: b.layout.as_ref().map_or(0, |l| l.serial),
            strides: [0; VERTEX_SLOTS],
            colors: b.formats.map(|f| f.map_or(0, |f| f as u16)),
            depth: b.depth.map_or(0, |f| f as u16),
            blend: b.blend,
            points: b.primitive == vmmate_metal::Primitive::Point,
            samples: b.samples as u8,
            layer_class: match (b.vs.1, b.primitive) {
                (false, _) => 0,
                (true, vmmate_metal::Primitive::Point) => 1,
                (true, vmmate_metal::Primitive::Line | vmmate_metal::Primitive::LineStrip) => 2,
                (true, _) => 3,
            },
            sample_mask: match b.sample_mask & sample_bits {
                m if m == sample_bits => u32::MAX,
                m => m,
            },
            gs: match (&b.so, &b.gs) {
                (Some(so), _) if b.so12 => so.1,
                (Some(so), _) => so.0,
                (None, Some(g)) => *g,
                (None, None) => u32::MAX,
            },
            gs_topology: match (&b.so, &b.gs, &b.tess) {
                (None, None, None) => 0,
                _ => b.topology.min(255) as u8,
            },
            zbias: z_bias.is_some(),
            tess: b.tess.unwrap_or((u32::MAX, u32::MAX)),
        };
        if let Some(l) = &b.layout
            && !b.dynamic_strides
        {
            for e in &l.elements {
                let s = e.slot as usize;
                key.strides[s] = b.vbs[s].unwrap_or(0);
            }
        }
        key
    }

    /// The parts as `exec::key_parts` reads them from the same bindings: the same field mapping,
    /// through the two functions that decide anything ([`geometry_stage`], [`bound_strides`]).
    fn parts(b: &Bound) -> KeyParts<'_> {
        KeyParts {
            vs: b.vs.0,
            writes_layer: b.vs.1,
            ps: b.ps.unwrap_or(u32::MAX),
            layout: b.layout.as_deref(),
            strides: bound_strides(b.dynamic_strides, b.layout.is_some(), |s| {
                b.vbs[s].unwrap_or(0)
            }),
            colors: b.formats,
            depth: b.depth,
            depth_unorm: b.depth_unorm,
            samples: b.samples,
            blend: b.blend,
            primitive: b.primitive,
            topology: b.topology,
            sample_mask: b.sample_mask,
            bias: b.bias,
            gs: geometry_stage(b.so, b.so12, b.gs),
            tess: b.tess.unwrap_or((u32::MAX, u32::MAX)),
        }
    }

    fn rows() -> Vec<(&'static str, Bound)> {
        use vmmate_metal::Primitive;
        let b = bound();
        // (D24 is stored as Depth32Float_Stencil8)
        let d24 = Bound {
            depth: Some(PixelFormat::Depth32FloatStencil8),
            depth_unorm: 16_777_215,
            ..b.clone()
        };
        let mut strided = Bound {
            layout: Some(Arc::new(layout(7, &[0, 2, 5]))),
            dynamic_strides: false,
            ..b.clone()
        };
        // slot 5 is read and unbound, slot 9 is bound and not read
        (strided.vbs[0], strided.vbs[2], strided.vbs[9]) = (Some(12), Some(32), Some(20));
        let mut mrt = b.clone();
        mrt.formats[3] = Some(PixelFormat::Bgra8Unorm);
        mrt.blend.alpha_to_coverage = true;
        vec![
            ("plain", b.clone()),
            (
                "no pixel shader",
                Bound {
                    ps: None,
                    ..d24.clone()
                },
            ),
            ("several targets and a blend state", mrt),
            (
                "a layout with dynamic strides",
                Bound {
                    layout: Some(Arc::new(layout(7, &[0, 2]))),
                    ..b.clone()
                },
            ),
            ("static strides", strided.clone()),
            (
                "static strides without a layout",
                Bound {
                    layout: None,
                    ..strided
                },
            ),
            (
                "points",
                Bound {
                    primitive: Primitive::Point,
                    topology: 1,
                    ..b.clone()
                },
            ),
            (
                "layered points",
                Bound {
                    vs: (3, true),
                    primitive: Primitive::Point,
                    topology: 1,
                    ..b.clone()
                },
            ),
            (
                "layered lines",
                Bound {
                    vs: (3, true),
                    primitive: Primitive::Line,
                    ..b.clone()
                },
            ),
            (
                "layered line strips",
                Bound {
                    vs: (3, true),
                    primitive: Primitive::LineStrip,
                    ..b.clone()
                },
            ),
            (
                "layered triangles",
                Bound {
                    vs: (3, true),
                    ..b.clone()
                },
            ),
            (
                "layered strips",
                Bound {
                    vs: (3, true),
                    primitive: Primitive::TriangleStrip,
                    ..b.clone()
                },
            ),
            (
                "4 samples, every sample",
                Bound {
                    samples: 4,
                    sample_mask: 0xffff_ff0f,
                    ..b.clone()
                },
            ),
            (
                "4 samples, two masked",
                Bound {
                    samples: 4,
                    sample_mask: 0b0101,
                    ..b.clone()
                },
            ),
            (
                "8 samples, one",
                Bound {
                    samples: 8,
                    sample_mask: 0x80,
                    ..b.clone()
                },
            ),
            (
                "a mask without any of the samples",
                Bound {
                    samples: 2,
                    sample_mask: 0b100,
                    ..b.clone()
                },
            ),
            (
                "a depth bias into D24",
                Bound {
                    bias: 4.0,
                    ..d24.clone()
                },
            ),
            (
                "a negative bias into D16",
                Bound {
                    bias: -1.0,
                    depth: Some(PixelFormat::Depth16Unorm),
                    depth_unorm: 65_535,
                    ..d24.clone()
                },
            ),
            (
                "a depth bias into float depth",
                Bound {
                    bias: 4.0,
                    depth: Some(PixelFormat::Depth32Float),
                    depth_unorm: 0,
                    ..d24.clone()
                },
            ),
            ("no bias into D24", d24.clone()),
            (
                "a geometry shader",
                Bound {
                    gs: Some(11),
                    topology: 10,
                    ..b.clone()
                },
            ),
            (
                "a geometry shader takes no bias",
                Bound {
                    gs: Some(11),
                    bias: 4.0,
                    ..d24.clone()
                },
            ),
            (
                "a geometry shader on a wide topology",
                Bound {
                    gs: Some(11),
                    topology: 300,
                    ..b.clone()
                },
            ),
            (
                "stream output",
                Bound {
                    so: Some((20, 21)),
                    ..b.clone()
                },
            ),
            (
                "stream output into D3D12 targets",
                Bound {
                    so: Some((20, 21)),
                    so12: true,
                    bias: 4.0,
                    ..d24.clone()
                },
            ),
            (
                "stream output over a geometry shader",
                Bound {
                    so: Some((20, 21)),
                    gs: Some(11),
                    topology: 10,
                    ..b.clone()
                },
            ),
            (
                "D3D12 targets without a stream-output object",
                Bound {
                    so12: true,
                    ..b.clone()
                },
            ),
            (
                "tessellation",
                Bound {
                    tess: Some((30, 31)),
                    topology: 35,
                    ..b.clone()
                },
            ),
            (
                "tessellation with a bias",
                Bound {
                    tess: Some((30, 31)),
                    topology: 35,
                    bias: 2.0,
                    ..d24.clone()
                },
            ),
            (
                "tessellation and a geometry shader",
                Bound {
                    tess: Some((30, 31)),
                    gs: Some(11),
                    topology: 35,
                    ..b
                },
            ),
        ]
    }

    #[test]
    fn draw_key_is_the_key_the_draw_made_inline() {
        let rows = rows();
        for (what, b) in &rows {
            assert_eq!(draw_key(&parts(b)), inline_key(b), "{what}");
        }
        // the rows differ where they should; four share a key with another on purpose (strides
        // without a layout, D3D12 targets without a stream-output object, line strips as lines,
        // triangle strips as triangles)
        let keys: std::collections::HashSet<Key> =
            rows.iter().map(|(_, b)| inline_key(b)).collect();
        assert!(
            keys.len() >= rows.len() - 4,
            "{} of {}",
            keys.len(),
            rows.len()
        );
        let strided = &rows[4].1;
        let k = draw_key(&parts(strided));
        assert_eq!(
            (k.strides[0], k.strides[2], k.strides[5], k.strides[9]),
            (12, 32, 0, 0)
        );
        assert_eq!(draw_key(&parts(&rows[22].1)).gs_topology, 255);
    }

    /// A PS writing depth with no DSV bound derives `drop_depth = true` through the same helper
    /// [`fixed_outputs_for`] that [`build`] (classic, `mesh12`, Metal 4) and `d12n::pso::outputs`
    /// call: classic keys differ on `Key::depth`, and Metal 4's `UnspecKey` (which ignores
    /// `Key::depth`) separates them via `FixedOutputs::drop_depth` so a no-depth base is never
    /// reused with a DSV, while a non-depth-writing PS still shares one Metal 4 base.
    #[test]
    fn drop_depth_derivation_for_classic_and_mtl4_pipeline_keys() {
        let mut colors = [None; COLOR_SLOTS];
        colors[0] = Some(PixelFormat::Rgba8Unorm);
        let blend = BlendState::default();
        let make_key =
            |depth: Option<PixelFormat>, ps: u32, cols: [Option<PixelFormat>; COLOR_SLOTS]| {
                draw_key(&KeyParts {
                    vs: 1,
                    writes_layer: false,
                    ps,
                    layout: None,
                    strides: None,
                    colors: cols,
                    depth,
                    depth_unorm: 0,
                    samples: 1,
                    blend,
                    primitive: vmmate_metal::Primitive::Triangle,
                    topology: 4,
                    sample_mask: u32::MAX,
                    bias: 0.0,
                    gs: u32::MAX,
                    tess: (u32::MAX, u32::MAX),
                })
            };
        let dsv = Some(PixelFormat::Depth32Float);
        let key_no_dsv = make_key(None, 2, colors);
        let key_with_dsv = make_key(dsv, 2, colors);
        assert_eq!(key_no_dsv.depth, 0);
        assert_eq!(key_with_dsv.depth, PixelFormat::Depth32Float as u16);
        assert_ne!(
            key_no_dsv, key_with_dsv,
            "classic pipeline keys differ on depth"
        );

        // 1. PS writes depth, no depth attachment -> drop_depth = true.
        let fixed_drop = fixed_outputs_for(&colors, None, &blend.targets, Some((1, true)));
        assert!(fixed_drop.drop_depth);

        // 2. PS writes depth, DSV bound -> drop_depth = false.
        let fixed_keep = fixed_outputs_for(&colors, dsv, &blend.targets, Some((1, true)));
        assert!(!fixed_keep.drop_depth);

        // Metal 4 base keys for a depth-writing PS must not alias across no-DSV vs DSV.
        assert_ne!(
            key_no_dsv.unspecialized(fixed_drop),
            key_with_dsv.unspecialized(fixed_keep),
            "Metal 4 base built without depth must not be reused with a DSV"
        );

        // 3. PS does not write depth -> drop_depth = false regardless of DSV, sharing one Metal 4 base.
        let fixed_plain_no_dsv = fixed_outputs_for(&colors, None, &blend.targets, Some((1, false)));
        let fixed_plain_with_dsv =
            fixed_outputs_for(&colors, dsv, &blend.targets, Some((1, false)));
        assert!(!fixed_plain_no_dsv.drop_depth);
        assert!(!fixed_plain_with_dsv.drop_depth);
        assert_eq!(
            key_no_dsv.unspecialized(fixed_plain_no_dsv),
            key_with_dsv.unspecialized(fixed_plain_with_dsv),
            "non-depth-writing PS still shares one Metal 4 base across depth/no-depth passes"
        );

        // 4. No pixel shader -> drop_depth = false even with no depth attachment.
        assert!(!fixed_outputs_for(&colors, None, &blend.targets, None).drop_depth);
        assert!(!fixed_outputs_for(&colors, dsv, &blend.targets, None).drop_depth);

        // 5. Depth-only PS (color_outputs == 0, writes_depth == true) with no RTV and no DSV:
        //    classic path still drops depth; Metal 4 stays classic because no colour slots are used.
        let no_colors = [None; COLOR_SLOTS];
        let fixed_depth_only = fixed_outputs_for(&no_colors, None, &blend.targets, Some((0, true)));
        assert!(fixed_depth_only.drop_depth);
        assert_eq!(
            make_key(None, 2, no_colors).unspecialized(fixed_depth_only),
            None
        );
    }

    /// DXIL parity through `ShaderCache`, `fixed_outputs_for`, and `d12n::pso::plan12`: a DXIL
    /// depth-writing PS reports `writes_depth = true`, drives `drop_depth` from pass depth, and
    /// omits `[[depth(...)]]` in root-model D3D12 PSOs when `dsv_format == 0`.
    #[test]
    fn dxil_depth_ps_drives_drop_depth_in_fixed_outputs_and_d12n_pso() {
        use crate::d12n::pso::{Plan12, Pso12Inputs, plan12, stage};
        use std::path::PathBuf;
        use vmmate_gpucmd::cmd::{Pso12Desc, ShaderStage};

        let dxil_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus");
        let ps_bytes = std::fs::read(dxil_dir.join("feature/gfx_features-PSMain.cso")).unwrap();
        let vs_bytes = std::fs::read(dxil_dir.join("dgs/HelloTriangle-VSMain.cso")).unwrap();

        let mut cache = crate::shader::ShaderCache::default();
        let vs = cache
            .get_or_compile(1, ShaderStage::Vertex, &vs_bytes)
            .unwrap();
        let ps = cache
            .get_or_compile(2, ShaderStage::Pixel, &ps_bytes)
            .unwrap();
        assert!(ps.dxil);
        assert!(
            ps.writes_depth,
            "DXIL depth-writing PS must set writes_depth"
        );

        let mut colors = [None; COLOR_SLOTS];
        colors[0] = Some(PixelFormat::Rgba8Unorm);
        let blend = BlendState::default();
        assert!(
            fixed_outputs_for(
                &colors,
                None,
                &blend.targets,
                Some((ps.color_outputs, ps.writes_depth)),
            )
            .drop_depth
        );
        assert!(
            !fixed_outputs_for(
                &colors,
                Some(PixelFormat::Depth32Float),
                &blend.targets,
                Some((ps.color_outputs, ps.writes_depth)),
            )
            .drop_depth
        );

        let parsed = vmmate_dxil::parse(&ps_bytes).unwrap();
        let layout = Arc::new(vmmate_dxil::rootsig::synthesize(&parsed.info));
        let make_inp = |dsv_format: u32| {
            let mut shaders: [Option<Arc<Shader>>; 8] = Default::default();
            shaders[stage::VS] = Some(vs.clone());
            shaders[stage::PS] = Some(ps.clone());
            Pso12Inputs {
                desc: Pso12Desc {
                    root_sig: 1,
                    kind: 0,
                    shaders: [0; 8],
                    input_layout: 0,
                    blend: 0,
                    raster: 0,
                    depth: 0,
                    sample_mask: u32::MAX,
                    topology: 3,
                    rtv_count: 1,
                    rtv_formats: [crate::formats::dxgi::R8G8B8A8_UNORM, 0, 0, 0, 0, 0, 0, 0],
                    dsv_format,
                    samples: 1,
                    quality: 0,
                    strip_cut: 0,
                    flags: 0,
                },
                layout: Ok(layout.clone()),
                shaders,
                created: Default::default(),
                input_layout: Some(Arc::new(InputLayout {
                    serial: 1,
                    elements: vec![
                        Element {
                            semantic: "POSITION".into(),
                            index: 0,
                            format: VertexFormat::FLOAT3,
                            size: 12,
                            slot: 0,
                            offset: 0,
                            step: 0,
                            class: vmmate_dxbc::msl::ComponentType::Float,
                        },
                        Element {
                            semantic: "COLOR".into(),
                            index: 0,
                            format: VertexFormat::FLOAT4,
                            size: 16,
                            slot: 0,
                            offset: 12,
                            step: 0,
                            class: vmmate_dxbc::msl::ComponentType::Float,
                        },
                    ],
                    desc: Vec::new(),
                })),
                blend: None,
                raster: None,
                depth: None,
            }
        };

        let Plan12::Gfx(no_dsv) = plan12(&make_inp(0), &layout).unwrap() else {
            panic!("expected graphics plan");
        };
        let ps_no_dsv = no_dsv.ps.as_ref().unwrap();
        assert!(
            !ps_no_dsv.source.contains("[[depth("),
            "DXIL PSO with dsv_format=0 must drop depth:\n{}",
            ps_no_dsv.source
        );
        assert!(
            ps_no_dsv.source.contains("float vmm_depth = 0.0f;"),
            "{}",
            ps_no_dsv.source
        );

        let Plan12::Gfx(with_dsv) =
            plan12(&make_inp(crate::formats::dxgi::D32_FLOAT), &layout).unwrap()
        else {
            panic!("expected graphics plan");
        };
        let ps_with_dsv = with_dsv.ps.as_ref().unwrap();
        assert!(
            ps_with_dsv
                .source
                .contains("float vmm_depth [[depth(any)]];"),
            "DXIL PSO with DSV must keep depth:\n{}",
            ps_with_dsv.source
        );
    }

    /// `pipehash`: the fast key hasher keeps equal keys together and tells the table's
    /// distinct keys apart, and a map built with it finds every key (both hashers).
    #[test]
    fn fast_key_hash_separates_the_keys() {
        use std::hash::BuildHasher;
        let rows = rows();
        let keys: Vec<Key> = rows.iter().map(|(_, b)| inline_key(b)).collect();
        let fast = KeyBuild(None);
        let distinct: std::collections::HashSet<Key> = keys.iter().copied().collect();
        let hashes: std::collections::HashSet<u64> =
            distinct.iter().map(|k| fast.hash_one(k)).collect();
        assert_eq!(
            hashes.len(),
            distinct.len(),
            "a collision among the table's keys"
        );
        // one field changed at a time, by one
        let base = keys[0];
        let mut varied = vec![base];
        for i in 0..16u32 {
            varied.push(Key {
                vs: base.vs ^ (1 << i),
                ..base
            });
            varied.push(Key {
                sample_mask: base.sample_mask ^ (1 << i),
                ..base
            });
            let mut s = base;
            s.strides[i as usize % VERTEX_SLOTS] ^= 4;
            varied.push(s);
        }
        let h: std::collections::HashSet<u64> = varied.iter().map(|k| fast.hash_one(k)).collect();
        assert_eq!(h.len(), varied.len());
        for build in [KeyBuild(None), KeyBuild(Some(Default::default()))] {
            let mut m: KeyMap<usize> = HashMap::with_hasher(build);
            for (i, k) in keys.iter().enumerate() {
                m.entry(*k).or_insert(i);
            }
            for k in &keys {
                assert_eq!(keys[m[k]], *k);
            }
        }
    }

    /// A D3D12 hint states its pipeline before any pass exists: its key (dynamic strides, no
    /// geometry or tessellation stage, the PSO's formats and sample count) is the key of the draw
    /// with that state, and a start-up guess of the same output state names it too.
    #[test]
    fn a_hint_and_a_guess_name_the_draws_key() {
        for (what, b) in rows() {
            if b.gs.is_some() || b.so.is_some() || b.tess.is_some() || !b.dynamic_strides {
                continue;
            }
            let hint = KeyParts {
                strides: None,
                gs: u32::MAX,
                tess: (u32::MAX, u32::MAX),
                ..parts(&b)
            };
            assert_eq!(draw_key(&hint), inline_key(&b), "{what}");
            let (Some(ps), None) = (b.ps, &b.layout) else {
                continue;
            };
            let k = inline_key(&b);
            let class = match b.primitive {
                vmmate_metal::Primitive::Point => 1,
                vmmate_metal::Primitive::Line | vmmate_metal::Primitive::LineStrip => 2,
                _ => 3,
            };
            let o = GuessOut::of_key(&k, b.formats, b.depth, class);
            assert_eq!(guess_keys(b.vs.0, Some(b.vs.1), ps, 0, &o)[0], k, "{what}");
        }
    }

    fn ahead(at: u64) -> crate::prewarm::Origin {
        crate::prewarm::Origin::Lookahead { at }
    }

    fn key(vs: u32) -> Key {
        guess_keys(vs, Some(false), 2, 3, &out())[0]
    }

    /// A lookahead job for `keys` whose draw's record ends at `at`, as
    /// `Executor::queue_pipeline_build` registers it.
    fn queue(c: &mut PipelineCache, keys: [Key; 2], at: u64) -> Arc<Slot> {
        assert!(matches!(c.queueable(&keys, true), Queue::New));
        let slot = Arc::new(Slot::new());
        c.track(keys, slot.clone(), ahead(at), false);
        slot
    }

    /// A first use of `key` as `get_or_build` takes it: (it was a lookahead build, the slot).
    fn first_use(c: &mut PipelineCache, key: &Key) -> (bool, Option<Arc<Slot>>) {
        let ahead = c.untrack(key) == Some(true);
        (ahead, c.take_pending(key).map(|(s, _)| s))
    }

    #[test]
    fn a_lookahead_build_is_counted_once_as_ready_waited_or_taken_over() {
        let mut c = PipelineCache::default();
        let (ready, waited, over) = (key(1), key(2), key(3));
        let slots = [ready, waited, over].map(|k| queue(&mut c, [k, k], 100));
        assert_eq!((c.ahead.started, c.outstanding), (3, 3));
        // finished before the draw came
        failed(&slots[0], "finished");
        let (ahead, slot) = first_use(&mut c, &ready);
        let slot = slot.expect("registered for the draw");
        assert!(ahead && Arc::ptr_eq(&slot, &slots[0]));
        c.ahead_taken(slot.get().is_none(), false);
        // a worker was on it: the draw waited
        let (ahead, slot) = first_use(&mut c, &waited);
        assert!(ahead && slot.is_some_and(|s| s.get().is_none()));
        c.ahead_taken(true, false);
        // no worker had started: the draw built it itself
        let (ahead, slot) = first_use(&mut c, &over);
        assert!(ahead && slot.is_some_and(|s| !s.claimed()));
        c.ahead_taken(true, true);
        let a = c.ahead;
        assert_eq!((a.ready, a.waited, a.taken_over), (1, 1, 1));
        assert_eq!((a.wasted(), c.outstanding), (0, 0));
        // taken: a second first use of the key finds nothing to count
        for k in [ready, waited, over] {
            let (ahead, slot) = first_use(&mut c, &k);
            assert!(!ahead && slot.is_none());
        }
        assert!(c.tracked.is_empty() && c.tracked_keys.is_empty() && c.pending.is_empty());
        // a first use nothing was queued for counts nowhere
        assert_eq!(c.untrack(&key(9)), None);
        assert_eq!(c.ahead, a);
    }

    #[test]
    fn a_build_the_executor_passed_unstarted_leaves_with_its_sibling_and_is_wasted() {
        let mut c = PipelineCache::default();
        let [a, b] = guess_keys(1, None, 2, 3, &out());
        let slot = queue(&mut c, [a, b], 100);
        assert_eq!((c.pending.len(), c.siblings.len()), (2, 2));
        // the executor is at the draw (its record ends at 100), then one record further
        c.reap(92, false);
        c.reap(100, false);
        assert_eq!(
            (c.outstanding, c.pending.len()),
            (1, 2),
            "its draw is not passed yet"
        );
        c.reap(108, false);
        assert!(c.pending.is_empty() && c.siblings.is_empty());
        assert!(c.tracked.is_empty() && c.tracked_keys.is_empty());
        assert_eq!(
            (c.outstanding, c.ahead.dropped, c.ahead.wasted()),
            (0, 1, 1)
        );
        assert_eq!(
            Arc::strong_count(&slot),
            1,
            "only the job holds it now: it is skipped"
        );
        // the key may be queued again (a later draw with that state)
        assert!(matches!(c.queueable(&[a, b], true), Queue::New));
    }

    #[test]
    fn a_passed_build_leaves_only_where_the_map_still_holds_its_own_slot() {
        let mut c = PipelineCache::default();
        let k = key(1);
        let _mine = queue(&mut c, [k, k], 100);
        // (cannot happen through the entry point: another job's slot under the key)
        let other = Arc::new(Slot::new());
        c.pending.insert(k, other.clone());
        c.reap(200, false);
        assert!(c.tracked.is_empty());
        assert!(
            c.pending.get(&k).is_some_and(|s| Arc::ptr_eq(s, &other)),
            "another job's slot stays"
        );
    }

    #[test]
    fn a_build_a_hint_asked_for_stays_when_its_draw_is_passed() {
        let mut c = PipelineCache::default();
        let (hinted, other) = (key(1), key(2));
        let slot = queue(&mut c, [hinted, hinted], 100);
        let _gone = queue(&mut c, [other, other], 100);
        // the app's PrewarmPipeline for the first key: no job of its own (`guessable`)
        assert!(!c.guessable(&[hinted, key(3)]));
        c.keep_for_hint(&[hinted, key(3)]);
        // the executor passes both draws before a worker claimed either job
        c.reap(200, false);
        assert!(
            c.pending
                .get(&hinted)
                .is_some_and(|s| Arc::ptr_eq(s, &slot)),
            "the hint's build now: pending like a hint's own slot"
        );
        assert!(Arc::strong_count(&slot) > 1, "so its worker builds it");
        assert!(!c.pending.contains_key(&other), "nobody else asked");
        assert_eq!((c.outstanding, c.ahead.kept, c.ahead.dropped), (0, 1, 1));
        // nothing to keep for a key without a tracked build
        c.keep_for_hint(&[key(4), key(4)]);
        assert_eq!(c.tracked.len(), 1);
    }

    #[test]
    fn a_lookahead_build_that_failed_on_its_worker_is_rebuilt_by_the_draw_and_counted_wasted() {
        let mut c = PipelineCache::default();
        assert!(!c.rebuild_failed, "VMMATE_STARTUP_PIPELINES off");
        let k = key(1);
        let slot = queue(&mut c, [k, k], 100);
        assert!(
            slot.build_on_worker(|| Err(Arc::from("the worker's")))
                .is_some()
        );
        let ahead = c.untrack(&k) == Some(true);
        assert!(ahead);
        let used = c.use_job(&k, ahead, || unreachable!("a worker built it"));
        assert!(
            matches!(used, FirstUse::Failed),
            "not the key's failure: the draw builds the key on the executor"
        );
        let a = c.ahead;
        assert_eq!((a.failures, a.wasted()), (1, 1), "each counts it once");
        assert_eq!((a.ready, a.waited, a.taken_over), (0, 0, 0));
        assert_eq!((c.prewarm_ready, c.prewarm_waited, c.fallbacks), (0, 0, 1));
        assert!(!c.has_built(&k) && c.pending.is_empty() && c.outstanding == 0);

        // a seed's or a hint's failed build is still the key's result (lookahead off, and
        // VMMATE_STARTUP_PIPELINES off: as before)
        let other = key(2);
        let seed = Arc::new(Slot::new());
        c.expect(other, seed.clone());
        assert!(
            seed.build_on_worker(|| Err(Arc::from("the worker's")))
                .is_some()
        );
        let ahead = c.untrack(&other) == Some(true);
        assert!(!ahead);
        let used = c.use_job(&other, ahead, || unreachable!("a worker built it"));
        assert!(matches!(
            used,
            FirstUse::Taken {
                r: Err(_),
                waited: false,
                here: false,
                ..
            }
        ));
        assert_eq!((c.prewarm_ready, c.fallbacks), (1, 1));

        // a lookahead job the draw builds itself: its failure is the key's, and no worker's
        let own = key(3);
        let _unstarted = queue(&mut c, [own, own], 100);
        let ahead = c.untrack(&own) == Some(true);
        let used = c.use_job(&own, ahead, || Err(Arc::from("the draw's")));
        assert!(matches!(
            used,
            FirstUse::Taken {
                r: Err(_),
                waited: true,
                here: true,
                ..
            }
        ));
        let a = c.ahead;
        assert_eq!((a.taken_over, a.failures, a.wasted()), (1, 1, 1));
        // without a job there is nothing to take
        assert!(matches!(
            c.use_job(&key(4), false, || unreachable!("no slot")),
            FirstUse::NoJob
        ));
    }

    #[test]
    fn a_passed_build_that_is_running_or_finished_stays_for_a_later_draw() {
        let mut c = PipelineCache::default();
        let (done, running) = (key(1), key(2));
        let finished = queue(&mut c, [done, done], 100);
        let slow = queue(&mut c, [running, running], 100);
        failed(&finished, "finished");
        let _ = slow.build_on_worker(|| {
            // a worker is on it while the executor passes its draw
            c.reap(200, false);
            Err(Arc::from("built"))
        });
        assert_eq!(c.pending.len(), 2, "both keys are exact: kept");
        assert_eq!((c.outstanding, c.ahead.kept, c.ahead.dropped), (0, 2, 0));
        assert_eq!(c.ahead.wasted(), 2, "unused so far");
        assert!(matches!(c.queueable(&[done, done], true), Queue::Known));
        // a later draw with that state takes it like any prewarmed pipeline, counted then
        let (ahead, slot) = first_use(&mut c, &done);
        assert!(ahead && slot.is_some_and(|s| Arc::ptr_eq(&s, &finished)));
        c.ahead_taken(false, false);
        assert_eq!((c.ahead.ready, c.ahead.kept, c.ahead.wasted()), (1, 1, 1));
    }

    #[test]
    fn with_skip_draw_nothing_leaves_pending() {
        let mut c = PipelineCache::default();
        let k = key(1);
        let slot = queue(&mut c, [k, k], 100);
        // a skipped draw sees the lookahead's job and queues none of its own
        assert_eq!(c.ready_within(&k, std::time::Duration::ZERO), Some(false));
        c.reap(200, true);
        assert_eq!(
            c.ready_within(&k, std::time::Duration::ZERO),
            Some(false),
            "still its job"
        );
        assert_eq!((c.outstanding, c.ahead.kept, c.ahead.dropped), (0, 1, 0));
        assert!(
            Arc::strong_count(&slot) > 1,
            "registered: its worker builds it"
        );
        failed(&slot, "finished");
        assert_eq!(c.ready_within(&k, std::time::Duration::ZERO), Some(true));
        let (ahead, taken) = first_use(&mut c, &k);
        assert!(ahead && taken.is_some());
        c.ahead_taken(false, false);
        assert_eq!((c.ahead.ready, c.ahead.wasted()), (1, 0));
    }

    #[test]
    fn nothing_is_queued_for_a_built_claimed_or_already_queued_key() {
        let mut c = PipelineCache::default();
        let (built, queued, claimed) = (key(1), key(2), key(3));
        c.map.insert(built, Err(Arc::from("built")));
        assert!(matches!(c.queueable(&[built, built], true), Queue::Known));
        let _slot = queue(&mut c, [queued, queued], 100);
        assert!(matches!(c.queueable(&[queued, queued], true), Queue::Known));
        assert!(
            matches!(c.queueable(&[queued, queued], false), Queue::Known),
            "a live draw's call too"
        );
        // a seed's job a worker is on, or has finished
        let seed = Arc::new(Slot::new());
        failed(&seed, "finished");
        c.expect(claimed, seed);
        assert!(matches!(
            c.queueable(&[claimed, claimed], true),
            Queue::Known
        ));
        // one of two candidate keys is enough
        let [a, b] = guess_keys(7, None, 2, 3, &out());
        c.map.insert(b, Err(Arc::from("built")));
        assert!(matches!(c.queueable(&[a, b], true), Queue::Known));
        assert_eq!((c.ahead.started, c.tracked.len()), (1, 1));
    }

    #[test]
    fn an_unclaimed_slot_of_another_job_gets_one_more_job_and_is_never_dropped() {
        let mut c = PipelineCache::default();
        // a seed entry's slot further back in the queue, and a hint's for two candidate keys
        let k = key(1);
        let seed = Arc::new(Slot::new());
        c.expect(k, seed.clone());
        let [a, b] = guess_keys(7, None, 2, 3, &out());
        let hint = Arc::new(Slot::new());
        c.expect_either([a, b], hint.clone());
        let Queue::Raise(s) = c.queueable(&[k, k], true) else {
            panic!("an unclaimed slot is raised");
        };
        assert!(Arc::ptr_eq(&s, &seed), "the same slot: built once");
        c.track([k, k], s, ahead(100), true);
        assert!(matches!(c.queueable(&[k, k], true), Queue::Known), "once");
        let Queue::Raise(s) = c.queueable(&[a, b], true) else {
            panic!("registered for exactly these two keys");
        };
        assert!(Arc::ptr_eq(&s, &hint));
        // the hint's slot is not raised for one of its keys alone, or with another job's key: the
        // extra job could build another key than the slot is registered for
        assert!(matches!(c.queueable(&[a, key(9)], true), Queue::Known));
        let other = Arc::new(Slot::new());
        let [x, y] = guess_keys(8, None, 2, 3, &out());
        c.expect(x, other.clone());
        c.expect(y, Arc::new(Slot::new()));
        assert!(
            matches!(c.queueable(&[x, y], true), Queue::Known),
            "two jobs' slots"
        );
        // passed unstarted: the seed's registration stays (its own job still builds it)
        c.reap(200, false);
        assert!(c.pending.get(&k).is_some_and(|s| Arc::ptr_eq(s, &seed)));
        assert_eq!((c.ahead.started, c.ahead.kept, c.ahead.dropped), (1, 1, 0));
        let (ahead, slot) = first_use(&mut c, &k);
        assert!(ahead && slot.is_some_and(|s| Arc::ptr_eq(&s, &seed)));
    }

    #[test]
    fn a_live_draws_build_is_registered_and_counts_on_no_lookahead_counter() {
        let mut c = PipelineCache::default();
        let k = key(1);
        assert!(matches!(c.queueable(&[k, k], false), Queue::New));
        let slot = Arc::new(Slot::new());
        c.track([k, k], slot.clone(), crate::prewarm::Origin::Draw, false);
        assert!(
            matches!(c.queueable(&[k, k], false), Queue::Known),
            "one job per key"
        );
        assert!(
            matches!(c.queueable(&[k, k], true), Queue::Known),
            "and none from the lookahead"
        );
        // never ahead of the executor: the lookahead's bound and its reaper leave it alone
        c.reap(u64::MAX, false);
        assert_eq!(c.ahead, AheadCounts::default());
        assert_eq!(c.outstanding, 0);
        let (ahead, taken) = first_use(&mut c, &k);
        assert!(!ahead && taken.is_some_and(|s| Arc::ptr_eq(&s, &slot)));
        assert!(c.tracked.is_empty() && c.tracked_keys.is_empty());
    }

    #[test]
    fn the_lookahead_stops_at_its_bound_and_the_tracked_list_never_passes_its_own() {
        let mut c = PipelineCache::default();
        let mut at = 0u64;
        let mut slots = Vec::new();
        for vs in 0..MAX_AHEAD as u32 {
            at += 8;
            slots.push(queue(&mut c, [key(vs), key(vs)], at));
        }
        assert!(c.ahead_full());
        assert!(matches!(
            c.queueable(&[key(999), key(999)], true),
            Queue::Full
        ));
        assert!(
            matches!(c.queueable(&[key(999), key(999)], false), Queue::New),
            "a live draw's build is not ahead of the executor"
        );
        // the executor takes one: room for one more
        let (ahead, _) = first_use(&mut c, &key(0));
        assert!(ahead && !c.ahead_full());
        // builds the executor passes while a worker has them stay, up to the bound
        for vs in 1000..1000 + 2 * MAX_TRACKED as u32 {
            slots.iter().for_each(|s| failed(s, "finished"));
            c.reap(at + 1, false);
            at += 8;
            slots.push(queue(&mut c, [key(vs), key(vs)], at));
            assert!(c.tracked.len() <= MAX_TRACKED, "{}", c.tracked.len());
            assert!(c.tracked_keys.len() <= MAX_TRACKED);
            assert!(
                c.pending.len() <= MAX_TRACKED,
                "what is dropped leaves pending too"
            );
        }
        assert_eq!(c.tracked.len(), MAX_TRACKED);
        let a = c.ahead;
        assert_eq!(a.started, (MAX_AHEAD + 2 * MAX_TRACKED) as u64);
        assert_eq!((a.kept, c.outstanding), (MAX_TRACKED as u64 - 1, 1));
        assert_eq!(
            a.started,
            a.dropped + a.kept + 1 + 1,
            "dropped, kept, ahead, taken"
        );
        // the oldest went first
        assert!(
            !c.pending.contains_key(&key(1))
                && c.pending
                    .contains_key(&key(1000 + 2 * MAX_TRACKED as u32 - 1))
        );
    }
}

#[cfg(test)]
mod fc1_tests {
    use super::*;

    fn rec(how: &'static str, ready_s: f64) -> PipeRecord {
        PipeRecord {
            vs: 0x0123_4567_89ab_cdef,
            ps: None,
            translate_us: 1500,
            lib_us: 250_000,
            how,
            asked_s: 10.0,
            ready_s,
            used_s: 12.0,
            done_s: 12.5,
        }
    }

    #[test]
    fn a_pipe_line_names_its_shaders_and_times() {
        assert_eq!(
            rec("waited", 12.4).line(),
            "vmmate-gpu: pipe: v1 t=12.000 vs=0123456789abcdef ps=- how=waited asked=10.000 ready=12.400 wait_ms=400.0 use_ms=500.0 translate_ms=1.5 lib_ms=250.0"
        );
        let mut r = rec("ready", 11.0);
        r.ps = Some(0xff);
        let l = r.line();
        assert!(l.contains("ps=00000000000000ff"), "{l}");
        assert!(l.contains("wait_ms=0.0"), "{l}");
    }

    #[test]
    fn records_past_the_cap_are_only_counted() {
        let mut c = PipelineCache::default();
        for _ in 0..RECORDS_MAX + 3 {
            c.note(rec("exec", 12.5));
        }
        let (r, dropped) = c.take_records();
        assert_eq!((r.len(), dropped), (RECORDS_MAX, 3));
        assert_eq!(c.take_records(), (Vec::new(), 0));
    }
}
