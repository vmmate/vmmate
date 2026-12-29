//! `Pso12` builds (plan §5.6 and S1 fact a): a D3D12 pipeline state on the root
//! binding model, built on a prewarm worker into its `PsoEntry12` slot.
//!
//! Each stage is translated from the shader's own bytecode with the root signature's layout
//! (DXBC: `vmmate_dxbc::msl::translate_root`; DXIL: `vmmate_dxil::msl` with
//! `Binding::Root`), never from the executor's slot-model translation, and compiled into a
//! classic pipeline: S1 showed classic render and compute pipelines (and classic mesh
//! pipelines) run on Metal 4 encoders. Vertex buffers use dynamic strides
//! (`MTLBufferLayoutStrideDynamic`) at `ROOT_VERTEX_BUFFER_BASE + slot`, so one pipeline serves
//! every stride the list binds.
//!
//! Nothing here reuses the executor's pipeline or function caches: those hold slot-model
//! translations, and a root-model function differs for each root layout. A `Pso12` is one
//! build; its identity is its slot.
//!
//! The work is split in two: [`plan12`] (translation and fixed-function state, no device, what
//! the CPU tests cover) and [`build_pso12`] (Metal libraries, pipeline states, static samplers).
//! Geometry, hull and domain shaders have no root-model translation: such a PSO fails and the
//! lists that bind it replay (its state word says refused).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use vmmate_dxbc::msl::ComponentType;
use vmmate_dxbc::msl::bindidx::{ROOT_VERTEX_BUFFER_BASE, ROOT_VERTEX_BUFFERS};
use vmmate_dxbc::msl::root::{self, RootLayout};
use vmmate_gpucmd::cmd::{Pso12Desc, ShaderStage};
use vmmate_metal::{
    self as mtl, AttachmentBlend, DYNAMIC_STRIDE, Device, PixelFormat, VertexAttribute,
    VertexLayout,
};

use super::enc::{Cull, Raster};
use super::mtl4::Mtl;
use super::reg::{Built12, ComputePso12, GfxPso12, Layout12, Obj12, Samplers12};
use crate::formats;
use crate::pipeline::{BlendState, COLOR_SLOTS, InputLayout};
use crate::shader::Shader;

/// `Pso12Desc::shaders` and [`Pso12Inputs::shaders`] indices.
pub(crate) mod stage {
    pub const VS: usize = 0;
    pub const HS: usize = 1;
    pub const DS: usize = 2;
    pub const GS: usize = 3;
    pub const PS: usize = 4;
    pub const CS: usize = 5;
    pub const AS: usize = 6;
    pub const MS: usize = 7;
}

/// What a `Pso12` build needs, resolved by the executor when the record arrives (its objects
/// may be destroyed before the build runs).
pub(crate) struct Pso12Inputs {
    pub desc: Pso12Desc,
    /// The root signature's layout as `PsoEntry12::layout` holds it.
    pub layout: Layout12,
    /// The shaders, in `Pso12Desc::shaders` order (VS, HS, DS, GS, PS, CS, AS, MS): filled on
    /// the worker from `created` ([`Pso12Inputs::resolve`]).
    pub shaders: [Option<Arc<Shader>>; 8],
    /// The executor's shader objects, resolved on the worker (never waited for on the executor
    /// thread).
    pub created: [Option<crate::shader::Created>; 8],
    pub input_layout: Option<Arc<InputLayout>>,
    /// None: D3D12's default (no blending, every channel written).
    pub blend: Option<BlendState>,
    /// None: D3D12's default (solid, cull back, clockwise front, depth clip).
    pub raster: Option<formats::Raster>,
    /// None: no depth-stencil state (Metal's default: no test, no write).
    pub depth: Option<Arc<mtl::DepthStencilState>>,
}

/// How long a Pso12 build waits on its worker for one shader's translation.
pub(crate) const SHADER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Unbounded DXIL shader arrays bound clamped at a non-contiguous root table range
/// (`d12n_unbounded_clamped`).
pub(crate) static UNBOUNDED_CLAMPED: AtomicU64 = AtomicU64::new(0);

impl Pso12Inputs {
    /// On the worker: each shader object's translation into `shaders` (waited for at most
    /// `budget` each, never translated twice). Err: a translation failed or its wait ran out (the
    /// build fails; lists binding it replay).
    pub(crate) fn resolve(&mut self, budget: std::time::Duration) -> Result<(), Arc<str>> {
        for (i, c) in self.created.iter_mut().enumerate() {
            let Some(c) = c.take() else { continue };
            let s = c
                .wait_off_executor(budget)
                .ok_or_else(|| {
                    Arc::<str>::from(format!("Pso12 stage {i}: translation wait ran out"))
                })?
                .map_err(|e| Arc::<str>::from(format!("Pso12 stage {i}: {e:?}")))?;
            self.shaders[i] = Some(s);
        }
        Ok(())
    }
}

/// One stage translated on the root binding model.
pub(crate) struct Fn12 {
    pub source: String,
    pub entry: String,
    /// Vertex shaders: (semantic, semantic index, `[[attribute(n)]]`, the declared class; None
    /// for DXIL, which takes no reinterpreted inputs yet).
    pub inputs: Vec<(String, u32, u32, Option<ComponentType>)>,
    /// Compute, mesh and amplification shaders: threads per threadgroup.
    pub threads: [u32; 3],
    /// Indices into the layout's `static_samplers` the function takes at `[[sampler(slot)]]`.
    pub samplers: Vec<usize>,
    /// Mesh and amplification shaders: the translation (MSL dropped) for the payload link.
    pub link: Option<Box<vmmate_dxil::Translated>>,
}

/// The colour, depth and blend state of a render or mesh pipeline.
pub(crate) struct Out12 {
    pub colors: [Option<PixelFormat>; COLOR_SLOTS],
    /// Attachments up to the last bound one.
    pub n: usize,
    pub depth: Option<PixelFormat>,
    pub blend: [AttachmentBlend; COLOR_SLOTS],
    pub alpha_to_coverage: bool,
    pub samples: u32,
}

pub(crate) struct GfxPlan {
    pub vs: Fn12,
    pub ps: Option<Fn12>,
    pub attributes: Vec<VertexAttribute>,
    pub layouts: Vec<VertexLayout>,
    pub out: Out12,
    /// Set when the vertex shader writes SV_RenderTargetArrayIndex.
    pub input_primitive: Option<mtl::Primitive>,
    pub raster: Raster,
}

pub(crate) struct MeshPlan {
    pub ms: Fn12,
    pub amp: Option<Fn12>,
    pub ps: Option<Fn12>,
    pub payload_bytes: u32,
    pub out: Out12,
    pub raster: Raster,
}

pub(crate) enum Plan12 {
    Gfx(GfxPlan),
    Compute(Fn12),
    Mesh(MeshPlan),
}

impl Plan12 {
    /// Static samplers (indices into `static_samplers`) any stage takes at a sampler slot.
    fn samplers(&self) -> Vec<usize> {
        let fns: Vec<&Fn12> = match self {
            Plan12::Gfx(g) => [Some(&g.vs), g.ps.as_ref()].into_iter().flatten().collect(),
            Plan12::Compute(c) => vec![c],
            Plan12::Mesh(m) => [Some(&m.ms), m.amp.as_ref(), m.ps.as_ref()]
                .into_iter()
                .flatten()
                .collect(),
        };
        let mut v: Vec<usize> = fns
            .iter()
            .flat_map(|f| f.samplers.iter().copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

/// Builds `inp` on `dev`: the entry `PsoEntry12::slot` holds (`Gfx` or `Compute`), or why
/// there is none.
pub(crate) fn build_pso12(dev: &Device, inp: &Pso12Inputs) -> Built12<Mtl> {
    let built = (|| -> Result<Obj12<Mtl>, String> {
        let layout = inp.layout.as_ref().map_err(|e| e.to_string())?;
        let plan = plan12(inp, layout)?;
        let samplers = samplers12(dev, layout, &plan.samplers())?;
        let root_sig = inp.desc.root_sig;
        Ok(match plan {
            Plan12::Compute(cs) => {
                let (_lib, f) = crate::shader::build(dev, &cs.source, &cs.entry)?;
                Obj12::Compute(ComputePso12 {
                    pso: dev.new_compute_pipeline(&f)?,
                    threads: cs.threads,
                    root_sig,
                    samplers,
                })
            }
            Plan12::Gfx(g) => {
                if !dev.supports_dynamic_strides() {
                    return Err("no dynamic vertex strides on this device".into());
                }
                let (_vl, vf) = crate::shader::build(dev, &g.vs.source, &g.vs.entry)?;
                let pf =
                    g.ps.as_ref()
                        .map(|p| crate::shader::build(dev, &p.source, &p.entry))
                        .transpose()?;
                let o = &g.out;
                let pso = dev.new_render_pipeline(&mtl::PipelineDesc {
                    vertex: &vf,
                    fragment: pf.as_ref().map(|p| &p.1),
                    colors: &o.colors[..o.n],
                    depth: o.depth,
                    blend: &o.blend[..o.n],
                    alpha_to_coverage: o.alpha_to_coverage,
                    samples: o.samples,
                    input_primitive: g.input_primitive,
                    attributes: &g.attributes,
                    layouts: &g.layouts,
                })?;
                Obj12::Gfx(GfxPso12 {
                    pso,
                    ds: inp.depth.clone(),
                    raster: g.raster,
                    root_sig,
                    mesh: None,
                    tess: false,
                    samplers,
                })
            }
            Plan12::Mesh(m) => {
                let (_ml, mf) = crate::shader::build(dev, &m.ms.source, &m.ms.entry)?;
                let of = m
                    .amp
                    .as_ref()
                    .map(|a| crate::shader::build(dev, &a.source, &a.entry))
                    .transpose()?;
                let o = &m.out;
                // A mesh pipeline that rasterizes needs a fragment function: depth-only draws
                // get an empty one (as `mesh12`); with neither nothing is rasterized.
                let rasterize = m.ps.is_some() || o.depth.is_some();
                let pf = match &m.ps {
                    Some(p) => Some(crate::shader::build(dev, &p.source, &p.entry)?),
                    None if rasterize => Some(crate::shader::build(
                        dev,
                        "#include <metal_stdlib>\nusing namespace metal;\nfragment void vmm_nop_fragment() {}\n",
                        "vmm_nop_fragment",
                    )?),
                    None => None,
                };
                let product = |t: [u32; 3]| t.iter().product::<u32>();
                let object_threads = m.amp.as_ref().map_or([1; 3], |a| a.threads);
                let pso = dev.new_mesh_pipeline(&mtl::MeshPipelineDesc {
                    object: of.as_ref().map(|o| &o.1),
                    mesh: &mf,
                    fragment: pf.as_ref().map(|p| &p.1),
                    colors: &o.colors[..o.n],
                    depth: o.depth,
                    blend: &o.blend[..o.n],
                    alpha_to_coverage: o.alpha_to_coverage,
                    samples: o.samples,
                    payload_bytes: m.payload_bytes,
                    object_threads: product(object_threads),
                    mesh_threads: product(m.ms.threads),
                    rasterize,
                })?;
                Obj12::Gfx(GfxPso12 {
                    pso,
                    ds: inp.depth.clone(),
                    raster: m.raster,
                    root_sig,
                    mesh: Some((object_threads, m.ms.threads)),
                    tess: false,
                    samplers,
                })
            }
        })
    })();
    built
        .map(Arc::new)
        .map_err(|e| Arc::from(format!("pso12: {e}").as_str()))
}

/// The stages and state of `inp` checked and translated (no device).
pub(crate) fn plan12(inp: &Pso12Inputs, layout: &RootLayout) -> Result<Plan12, String> {
    let d = &inp.desc;
    let sh = |i: usize, want: ShaderStage| -> Result<Option<&Shader>, String> {
        match inp.shaders[i].as_deref() {
            Some(s) if s.stage != want => Err(format!("shader {i} is a {:?} shader", s.stage)),
            s => Ok(s),
        }
    };
    if [stage::HS, stage::DS, stage::GS]
        .iter()
        .any(|&i| inp.shaders[i].is_some())
    {
        return Err("tessellation/geometry in root mode".into());
    }
    let msl = crate::shader::msl_opt();
    let only = |allowed: &[usize]| {
        (0..8)
            .filter(|i| !allowed.contains(i))
            .all(|i| inp.shaders[i].is_none())
    };
    match d.kind {
        1 => {
            if !only(&[stage::CS]) {
                return Err("a compute PSO with graphics shaders".into());
            }
            let cs = sh(stage::CS, ShaderStage::Compute)?.ok_or("a compute PSO without CS")?;
            let opts = vmmate_dxbc::msl::Options {
                msl,
                ..Default::default()
            };
            Ok(Plan12::Compute(translate(cs, layout, opts)?))
        }
        0 => {
            if !only(&[stage::VS, stage::PS]) {
                return Err("a graphics PSO with compute or mesh shaders".into());
            }
            let vs = sh(stage::VS, ShaderStage::Vertex)?.ok_or("a graphics PSO without VS")?;
            let ps = sh(stage::PS, ShaderStage::Pixel)?;
            let prim = match d.topology {
                1 => mtl::Primitive::Point,
                2 => mtl::Primitive::Line,
                0 | 3 => mtl::Primitive::Triangle,
                t => return Err(format!("primitive topology type {t}")),
            };
            let (out, ps_opts) = outputs(inp, ps, msl)?;
            let mut opts = vmmate_dxbc::msl::Options {
                point_size: prim == mtl::Primitive::Point,
                msl,
                ..Default::default()
            };
            let mut vf = translate(vs, layout, opts)?;
            let (mut attributes, mut layouts, types) = vertex_io(&vf, inp.input_layout.as_deref())?;
            // D3D hands the shader the element's 32-bit values whatever type it declares: the
            // vertex function declares those attributes as the layout feeds them (DXBC)
            if types.iter().any(Option::is_some) {
                opts.input_types = types;
                vf = translate(vs, layout, opts)?;
                (attributes, layouts, _) = vertex_io(&vf, inp.input_layout.as_deref())?;
            }
            let pf = ps.map(|p| translate(p, layout, ps_opts)).transpose()?;
            Ok(Plan12::Gfx(GfxPlan {
                vs: vf,
                ps: pf,
                attributes,
                layouts,
                out,
                input_primitive: vs.writes_layer.then_some(prim),
                raster: raster12(inp.raster.as_ref()),
            }))
        }
        2 => {
            if !only(&[stage::AS, stage::MS, stage::PS]) {
                return Err("a mesh PSO with vertex or compute shaders".into());
            }
            let ms = sh(stage::MS, ShaderStage::Mesh)?.ok_or("a mesh PSO without MS")?;
            let amp = sh(stage::AS, ShaderStage::Amplification)?;
            let ps = sh(stage::PS, ShaderStage::Pixel)?;
            let (out, ps_opts) = outputs(inp, ps, msl)?;
            let base = vmmate_dxbc::msl::Options {
                msl,
                ..Default::default()
            };
            let mf = translate(ms, layout, base)?;
            let af = amp.map(|a| translate(a, layout, base)).transpose()?;
            fn link(f: &Fn12) -> Result<&vmmate_dxil::Translated, &'static str> {
                f.link.as_deref().ok_or("mesh pipeline: a DXBC stage")
            }
            let payload_bytes =
                crate::shader::link_mesh(af.as_ref().map(link).transpose()?, link(&mf)?)?;
            let pf = ps.map(|p| translate(p, layout, ps_opts)).transpose()?;
            Ok(Plan12::Mesh(MeshPlan {
                ms: mf,
                amp: af,
                ps: pf,
                payload_bytes,
                out,
                raster: raster12(inp.raster.as_ref()),
            }))
        }
        k => Err(format!("pso kind {k}")),
    }
}

/// The d12n_check_fail / d12n_lost cause of a list whose Pso12 build failed with `e`: one
/// name per known gap of the native path (`pso_failed:sm51_array`: SM 5.1 resource arrays
/// and dynamic resource indexing, which the root-model DXBC translation refuses), and
/// `pso_failed:other` for the rest (the first message of each cause is logged).
pub(crate) fn fail_reason(e: &str) -> &'static str {
    const REASONS: &[(&str, &str)] = &[
        ("SM 5.1 resource arrays", "pso_failed:sm51_array"),
        ("SM 5.1 dynamic indexing", "pso_failed:sm51_array"),
        (
            "spans non-contiguous root table ranges",
            "pso_failed:split_range",
        ),
        ("is not in the root signature", "pso_failed:not_in_root"),
        ("tessellation/geometry in root mode", "pso_failed:tess_gs"),
        ("translation wait ran out", "pso_failed:shader_wait"),
        ("unknown or another kind", "pso_failed:inputs"),
        ("dxil", "pso_failed:dxil"),
        ("translate: ", "pso_failed:dxbc"),
        ("pso12: ", "pso_failed:pipeline"),
    ];
    REASONS
        .iter()
        .find(|(k, _)| e.contains(k))
        .map_or("pso_failed:other", |&(_, r)| r)
}

/// One stage on the root binding model, with the variant options `opts` asks for.
fn translate(
    sh: &Shader,
    layout: &RootLayout,
    opts: vmmate_dxbc::msl::Options,
) -> Result<Fn12, String> {
    let bytes = sh.dxbc();
    if !sh.dxil {
        let (t, b) = vmmate_dxbc::msl::translate_root(bytes, opts, layout)
            .map_err(|e| format!("translate: {e}"))?;
        return Ok(Fn12 {
            source: t.source,
            entry: t.entry.into(),
            inputs: t
                .inputs
                .into_iter()
                .map(|i| (i.semantic, i.semantic_index, i.attribute, Some(i.component)))
                .collect(),
            threads: t.threads_per_group.unwrap_or([1; 3]),
            samplers: b.sampler_slots.iter().map(|&(i, _)| i).collect(),
            link: None,
        });
    }
    // vmmate-dxil has no sample mask or dual-source variant (the slot model refuses them too)
    if opts.sample_mask.is_some() || opts.dual_source {
        return Err("a sample mask or dual-source blending with a DXIL pixel shader".into());
    }
    let mut parsed = vmmate_dxil::parse(bytes).map_err(|e| format!("dxil: {e}"))?;
    if crate::selftest::atomic64_known() != Some(true) {
        vmmate_dxil::meta::narrow_atomic64(&mut parsed.info.resources);
    }
    let o = vmmate_dxil::msl::Options {
        binding: vmmate_dxil::msl::Binding::Root(layout.clone()),
        alpha_to_red: opts.alpha_to_red,
        drop_depth: opts.drop_depth,
        msl: opts.msl,
        ..Default::default()
    };
    let mut t = vmmate_dxil::msl::translate_shader(&parsed, &o)
        .map_err(|e| format!("dxil translate: {e}"))?;
    if t.root_clamped > 0 {
        UNBOUNDED_CLAMPED.fetch_add(u64::from(t.root_clamped), Ordering::Relaxed);
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "vmmate-gpu: d3d12-mtl4: an unbounded shader array is clamped at a non-contiguous root table range (d12n_unbounded_clamped)"
            );
        }
    }
    let source = std::mem::take(&mut t.source);
    // Every static sampler MSL cannot express as a constexpr sampler is a `[[sampler(slot)]]`
    // parameter of each stage it is visible to; binding them all is harmless (one slot each).
    let samplers = layout
        .static_samplers
        .iter()
        .enumerate()
        .filter(|(_, s)| s.constexpr_args().is_none())
        .map(|(i, _)| i)
        .collect();
    let mesh = matches!(sh.stage, ShaderStage::Mesh | ShaderStage::Amplification);
    Ok(Fn12 {
        source,
        entry: t.entry.clone(),
        inputs: t
            .vertex_inputs
            .iter()
            .map(|i| (i.semantic.clone(), i.semantic_index, i.attribute, None))
            .collect(),
        threads: t.threads_per_group,
        samplers,
        link: mesh.then(|| Box::new(t)),
    })
}

/// The attribute classes an input layout feeds that differ from the declared ones.
type InputTypes = [Option<ComponentType>; vmmate_dxbc::msl::MAX_VERTEX_ATTRIBUTES as usize];

/// The vertex descriptor of `vs` fed by `layout`: attributes, one dynamic-stride layout per
/// input slot read (at `ROOT_VERTEX_BUFFER_BASE + slot`), and the reinterpreted classes.
fn vertex_io(
    vs: &Fn12,
    layout: Option<&InputLayout>,
) -> Result<(Vec<VertexAttribute>, Vec<VertexLayout>, InputTypes), String> {
    let mut attributes = Vec::with_capacity(vs.inputs.len());
    let mut types: InputTypes = Default::default();
    let mut step: [Option<u32>; ROOT_VERTEX_BUFFERS as usize] = Default::default();
    for (sem, index, attribute, class) in &vs.inputs {
        let l = layout.ok_or_else(|| {
            format!("vertex shader reads {sem}{index} but the PSO has no input layout")
        })?;
        let e = l
            .elements
            .iter()
            .find(|e| e.index == *index && e.semantic.eq_ignore_ascii_case(sem))
            .ok_or_else(|| format!("input layout lacks {sem}{index}"))?;
        let s = step
            .get_mut(e.slot as usize)
            .ok_or_else(|| format!("{sem}{index}: input slot {}", e.slot))?;
        *s = Some(e.step);
        if class.is_some_and(|c| c != e.class) {
            *types
                .get_mut(*attribute as usize)
                .ok_or_else(|| format!("{sem}{index}: attribute index"))? = Some(e.class);
        }
        attributes.push(VertexAttribute {
            location: *attribute,
            format: e.format,
            buffer: ROOT_VERTEX_BUFFER_BASE + e.slot,
            offset: e.offset,
        });
    }
    let layouts = (0..ROOT_VERTEX_BUFFERS)
        .filter_map(|s| {
            step[s as usize].map(|rate| VertexLayout {
                buffer: ROOT_VERTEX_BUFFER_BASE + s,
                stride: DYNAMIC_STRIDE,
                instance_step_rate: rate,
            })
        })
        .collect();
    Ok((attributes, layouts, types))
}

/// The output state of a graphics or mesh PSO, and the pixel shader's variant options.
fn outputs(
    inp: &Pso12Inputs,
    ps: Option<&Shader>,
    msl: vmmate_dxbc::msl::MslOpt,
) -> Result<(Out12, vmmate_dxbc::msl::Options), String> {
    let d = &inp.desc;
    let mut colors = [None; COLOR_SLOTS];
    for (c, &f) in colors
        .iter_mut()
        .zip(&d.rtv_formats)
        .take(d.rtv_count.min(COLOR_SLOTS as u32) as usize)
    {
        if f == 0 {
            continue;
        }
        // the slot model renders A8 through an R8 view with an alpha-to-red variant; native
        // lists make no such views yet
        if f == formats::dxgi::A8_UNORM {
            return Err("an A8_UNORM render target".into());
        }
        *c = Some(
            formats::pixel_format(f)
                .filter(|p| !p.is_depth())
                .ok_or_else(|| format!("render target format {f}"))?,
        );
    }
    let depth = match d.dsv_format {
        0 => None,
        f => Some(
            formats::pixel_format(f)
                .filter(|p| p.is_depth())
                .ok_or_else(|| format!("depth format {f}"))?,
        ),
    };
    let n = colors
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |p| p + 1);
    let state = inp.blend.unwrap_or_default();
    let fixed = crate::pipeline::fixed_outputs_for(
        &colors,
        depth,
        &state.targets,
        ps.map(|p| (p.color_outputs, p.writes_depth)),
    );
    // Metal takes SRC1 factors on attachment 0 alone (as pipeline.rs)
    if fixed.dual_source && n > 1 {
        return Err("dual-source blending with more than one render target".into());
    }
    let mut blend = state.targets;
    for (i, (b, c)) in blend.iter_mut().zip(&colors).enumerate() {
        b.write_mask &= mtl::write_mask::ALL;
        if c.is_some_and(|f| f.is_integer()) {
            b.blend = None;
        }
        // an attachment the pixel shader does not write keeps its contents
        if ps.is_some_and(|p| p.color_outputs & (1 << i) == 0) {
            b.blend = None;
            b.write_mask = 0;
        }
    }
    let samples = d.samples.clamp(1, 32);
    let all = if samples == 32 {
        u32::MAX
    } else {
        (1u32 << samples) - 1
    };
    let mask = d.sample_mask & all;
    let sample_mask = (mask != all).then_some(mask);
    if sample_mask.is_some() && ps.is_none() {
        return Err("a sample mask without a pixel shader".into());
    }
    Ok((
        Out12 {
            colors,
            n,
            depth,
            blend,
            alpha_to_coverage: state.alpha_to_coverage,
            samples,
        },
        vmmate_dxbc::msl::Options {
            sample_mask,
            dual_source: fixed.dual_source,
            drop_depth: fixed.drop_depth,
            msl,
            ..Default::default()
        },
    ))
}

/// The executor's resolved rasterizer state as the encoder sets it; None is D3D12's default.
pub(crate) fn raster12(r: Option<&formats::Raster>) -> Raster {
    let r = r.copied().unwrap_or_default();
    Raster {
        cull: match r.cull {
            mtl::CullMode::None => Cull::None,
            mtl::CullMode::Front => Cull::Front,
            mtl::CullMode::Back => Cull::Back,
        },
        front_ccw: matches!(r.winding, mtl::Winding::CounterClockwise),
        wireframe: matches!(r.fill, mtl::FillMode::Lines),
        depth_bias: r.bias[0],
        slope_scale: r.bias[1],
        bias_clamp: r.bias[2],
        depth_clip: matches!(r.clip, mtl::DepthClip::Clip),
    }
}

/// D3D12_STATIC_SAMPLER_DESC (as the root layout keeps it) → a Metal sampler description.
pub(crate) fn static_sampler(d: &root::SamplerDesc) -> Result<mtl::SamplerDesc, String> {
    if d.flags != 0 {
        return Err(format!("static sampler flags {:#x}", d.flags));
    }
    // D3D12_STATIC_BORDER_COLOR: transparent black, opaque black, opaque white, and the
    // UINT forms of the last two
    let border = match d.border {
        0 => [0.0; 4],
        1 | 3 => [0.0, 0.0, 0.0, 1.0],
        2 | 4 => [1.0; 4],
        b => return Err(format!("static sampler border colour {b}")),
    };
    formats::sampler(&vmmate_gpucmd::cmd::SamplerDesc {
        filter: d.filter,
        address: d.address,
        mip_lod_bias: f32::from_bits(d.mip_lod_bias),
        max_anisotropy: d.max_anisotropy,
        comparison: d.comparison,
        border,
        min_lod: f32::from_bits(d.min_lod),
        max_lod: f32::from_bits(d.max_lod),
    })
    .map_err(|e| format!("static sampler: {e:?}"))
}

/// The argument-buffer sampler states for static samplers `which` of `layout`, at their slots.
/// One sampler per distinct description in the process (argument-buffer samplers count
/// against a device-wide cap, and Apple GPUs have one Metal device).
fn samplers12(dev: &Device, layout: &RootLayout, which: &[usize]) -> Result<Samplers12, String> {
    type Cache = Mutex<HashMap<[u32; 12], Arc<mtl::Sampler>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let mut out = Samplers12::default();
    for &i in which {
        let st = layout
            .static_samplers
            .get(i)
            .ok_or("static sampler index")?;
        let desc = static_sampler(
            st.desc
                .as_ref()
                .ok_or("static sampler without a description")?,
        )?;
        let s = {
            let mut c = CACHE
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match c.get(&desc.key()) {
                Some(s) => s.clone(),
                None => {
                    let s = Arc::new(dev.new_sampler_for_argument_buffers(&desc)?);
                    c.insert(desc.key(), s.clone());
                    s
                }
            }
        };
        out.slots.push((st.slot, s.gpu_resource_id()));
        out.keep.push(s);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "pso_tests.rs"]
mod tests;
