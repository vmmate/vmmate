//! DXIL tessellation on Metal (docs/designs/d3d12.md 12.22): a tessellated draw runs
//!
//! 1. the vertex shader as a compute kernel ([`translate_vs_kernel`]): one thread per input
//!    control point, vertex pulling as in geometry shader draws (vmmate-dxbc `fetch`, robust
//!    bounds), outputs to `cpin` (one `float4` register per output row, integer bits kept);
//! 2. the hull shader's control-point function as a kernel ([`translate_hs_kernel`]): one
//!    thread per output control point, inputs from `cpin`, outputs to `cpout`;
//! 3. its patch-constant function as a kernel ([`translate_pc_kernel`]): one thread per
//!    patch, inputs from `cpin` and `cpout`, patch constants to `pc`, the factors (clamped:
//!    NaN and <= 0 edges cull, as in D3D) as halves to Metal's factor buffer;
//! 4. the domain shader as a post-tessellation vertex function ([`translate_ds`]):
//!    `[[patch_id]]` selects the patch's rows in `cpout` and `pc`, `[[position_in_patch]]`
//!    is SV_DomainLocation.
//!
//! Instances fold into the patch count (global patch `p + i x patches`). Stages link rows by
//! semantic (kind, name, index), as geometry shader inputs do; an input nobody writes reads 0.
//! Register counts of every buffer are in [`TessShape`], which the executor sizes its scratch
//! from.

use std::collections::HashMap;

use vmmate_dxbc::msl::gs as dg;
pub use vmmate_dxbc::msl::gs::ObjectConfig;

use super::gs::{Row, payload_rows};
use super::io::{Io, comp_scalar, swz};
use super::{MAX_OUTPUT, Options, Result, Translated, malformed, unsupported};
use crate::Shader;
use crate::container::ShaderKind;
use crate::ir::{TypeId, ValueId};
use crate::meta::{HsState, SigElement, TessDomain, sem};

/// Buffer slots of the tessellation kernels and the domain shader (vertex buffers and the
/// index buffer of the vertex kernel use 0..15 below `cpin`, which the executor places in a
/// free vertex-buffer slot; constant buffers 16..29; `VmmGsDraw` at `dg::DRAW_SLOT`).
pub const CPOUT_SLOT: u32 = 1;
pub const PC_SLOT: u32 = 2;
pub const FACTOR_SLOT: u32 = 3;
pub const CPIN_SLOT: u32 = 0;

/// Signature element id -> register per row (None: nothing writes it), storage scalar.
type RegMap = HashMap<u32, (Vec<Option<u32>>, &'static str)>;

/// D3D's limit on the registers of a control point or a patch-constant set.
const MAX_ROWS: u32 = 32;

/// Register geometry of a tessellated draw's intermediate buffers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TessShape {
    /// Control points per input patch / per output patch.
    pub input_cps: u32,
    pub output_cps: u32,
    /// `float4` registers per input control point (vertex shader outputs), per output
    /// control point (hull shader outputs) and per patch (patch constants).
    pub vs_regs: u32,
    pub cp_regs: u32,
    pub pc_regs: u32,
    pub domain: TessDomain,
    /// `DXIL::TessellatorPartitioning`: 1 integer, 2 pow2, 3 fractional odd, 4 even.
    pub partitioning: u32,
    /// Triangle output wound clockwise (DXIL output primitive 3) or counter-clockwise (4).
    pub clockwise: bool,
    pub max_factor: f32,
}

impl TessShape {
    /// Bytes of one patch's factors in Metal's half-precision layouts.
    pub fn factor_bytes(&self) -> u32 {
        match self.domain {
            TessDomain::Quad => 12,
            _ => 8,
        }
    }
}

/// The rows of a signature, one register each, in order (any kind).
fn sig_rows(elems: &[SigElement]) -> Result<Vec<Row>> {
    let mut v = Vec::new();
    for e in elems {
        for r in 0..e.rows {
            v.push(Row {
                id: e.id,
                row: r,
                kind: e.kind,
                name: e.name.to_ascii_lowercase(),
                index: e.indices.get(r as usize).copied().unwrap_or(r),
            });
            if v.len() > MAX_ROWS as usize {
                return malformed("more than 32 signature rows");
            }
        }
    }
    Ok(v)
}

/// Per element of `elems`: the register of each row in `rows` with the same semantic.
fn link(elems: &[SigElement], rows: &[Row]) -> Result<RegMap> {
    let mut m = HashMap::new();
    for e in elems {
        let name = e.name.to_ascii_lowercase();
        let regs = (0..e.rows)
            .map(|r| {
                let index = e.indices.get(r as usize).copied().unwrap_or(r);
                rows.iter()
                    .position(|v| {
                        v.kind == e.kind
                            && (e.kind != sem::ARBITRARY || v.name == name)
                            && v.index == index
                    })
                    .map(|p| p as u32)
            })
            .collect();
        m.insert(e.id, (regs, comp_scalar(e.comp)?));
    }
    Ok(m)
}

/// Per element: its own registers (rows in signature order).
fn own(elems: &[SigElement]) -> Result<RegMap> {
    let mut m = HashMap::new();
    let mut n = 0u32;
    for e in elems {
        let regs = (0..e.rows).map(|r| Some(n.saturating_add(r))).collect();
        n = n.saturating_add(e.rows);
        m.insert(e.id, (regs, comp_scalar(e.comp)?));
    }
    Ok(m)
}

/// What a tessellation translation reads and writes.
#[derive(Debug, Clone)]
pub(crate) enum Mode {
    /// The vertex shader as a kernel (step 1).
    Vs(ObjectConfig),
    /// The hull shader's control-point function (step 2).
    HsCp,
    /// The hull shader's patch-constant function (step 3).
    HsPc,
    /// The domain shader (step 4).
    Ds,
}

/// Translation state of a tessellated draw's stage.
#[derive(Debug, Clone)]
pub struct TessGen {
    pub(crate) mode: Mode,
    pub(crate) shape: TessShape,
    /// The vertex shader's output rows (`cpin` registers).
    vs_rows: Vec<Row>,
    /// `loadInput` element id -> registers (linked), storage scalar.
    pub(crate) inputs: HashMap<u32, (Vec<Option<u32>>, &'static str)>,
    /// `storeOutput` / `storePatchConstant` element id -> registers.
    pub(crate) outputs: HashMap<u32, (Vec<Option<u32>>, &'static str)>,
    /// `loadOutputControlPoint` (patch-constant function) element id -> `cpout` registers.
    pub(crate) ocps: HashMap<u32, (Vec<Option<u32>>, &'static str)>,
    /// `loadPatchConstant` (domain shader) element id -> `pc` registers.
    pub(crate) pcs: HashMap<u32, (Vec<Option<u32>>, &'static str)>,
    /// Patch constants: the edge and inside factor registers (step 3).
    factors: (Vec<u32>, Vec<u32>),
}

/// The tessellation state of a draw of `vs`, `hs` and `ds`: checks the stages agree and the
/// first cut can run them (tri / quad domains, triangle output).
pub fn tess_shape(vs: &Shader, hs: &Shader, ds: &Shader) -> Result<TessShape> {
    if vs.kind != ShaderKind::Vertex || hs.kind != ShaderKind::Hull || ds.kind != ShaderKind::Domain
    {
        return malformed("tessellation draw stages");
    }
    let st: HsState = hs
        .info
        .hs_state()
        .ok_or_else(|| crate::Error::Malformed("hull shader state".into()))?;
    let dst = ds
        .info
        .ds_state()
        .ok_or_else(|| crate::Error::Malformed("domain shader state".into()))?;
    if st.domain == TessDomain::Isoline || dst.domain == TessDomain::Isoline {
        return unsupported("isoline tessellation (Metal has no isoline domain)");
    }
    if st.domain != dst.domain {
        return malformed("hull and domain shader domains differ");
    }
    if !matches!(st.output, 3 | 4) {
        return unsupported(format!(
            "tessellator output primitive {} (points, lines)",
            st.output
        ));
    }
    if st.output_cps == 0 {
        return unsupported("hull shaders without output control points");
    }
    let vs_rows = payload_rows(&vs.info.outputs)?;
    Ok(TessShape {
        input_cps: st.input_cps,
        output_cps: st.output_cps,
        vs_regs: (vs_rows.len() as u32).max(1),
        cp_regs: (sig_rows(&hs.info.outputs)?.len() as u32).max(1),
        pc_regs: (sig_rows(&hs.info.patch_constants)?.len() as u32).max(1),
        domain: st.domain,
        partitioning: st.partitioning,
        clockwise: st.output == 3,
        max_factor: st.max_factor,
    })
}

fn tgen(mode: Mode, shape: TessShape, vs: &Shader) -> Result<TessGen> {
    tgen_rows(mode, shape, payload_rows(&vs.info.outputs)?)
}

fn tgen_rows(mode: Mode, shape: TessShape, vs_rows: Vec<Row>) -> Result<TessGen> {
    Ok(TessGen {
        mode,
        shape,
        vs_rows,
        inputs: HashMap::new(),
        outputs: HashMap::new(),
        ocps: HashMap::new(),
        pcs: HashMap::new(),
        factors: (Vec::new(), Vec::new()),
    })
}

/// Step 1: `vs` as a kernel writing `cpin` (at buffer(`cfg.index_slot` + ...): see
/// [`vs_out_slot`]).
pub fn translate_vs_kernel(
    vs: &Shader,
    hs: &Shader,
    ds: &Shader,
    opts: &Options,
    cfg: &ObjectConfig,
) -> Result<Translated> {
    let shape = tess_shape(vs, hs, ds)?;
    let g = tgen(Mode::Vs(cfg.clone()), shape, vs)?;
    super::on_worker(|| {
        super::translate_tess(vs, opts, MAX_OUTPUT, g, vs.info.function)
            .map_err(|e| e.in_stage(vs.kind))
    })
}

/// Step 2: the hull shader's control-point function.
pub fn translate_hs_kernel(
    vs: &Shader,
    hs: &Shader,
    ds: &Shader,
    opts: &Options,
) -> Result<Translated> {
    let shape = tess_shape(vs, hs, ds)?;
    let g = tgen(Mode::HsCp, shape, vs)?;
    super::on_worker(|| {
        super::translate_tess(hs, opts, MAX_OUTPUT, g, hs.info.function)
            .map_err(|e| e.in_stage(hs.kind))
    })
}

/// Step 3: the hull shader's patch-constant function.
pub fn translate_pc_kernel(
    vs: &Shader,
    hs: &Shader,
    ds: &Shader,
    opts: &Options,
) -> Result<Translated> {
    let shape = tess_shape(vs, hs, ds)?;
    let g = tgen(Mode::HsPc, shape, vs)?;
    let f = hs
        .info
        .patch_constant_function
        .ok_or_else(|| crate::Error::Malformed("patch constant function".into()))?;
    super::on_worker(|| {
        super::translate_tess(hs, opts, MAX_OUTPUT, g, f).map_err(|e| e.in_stage(hs.kind))
    })
}

/// Step 4: the domain shader as a post-tessellation vertex function.
pub fn translate_ds(vs: &Shader, hs: &Shader, ds: &Shader, opts: &Options) -> Result<Translated> {
    let shape = tess_shape(vs, hs, ds)?;
    let mut g = tgen(Mode::Ds, shape, vs)?;
    let cp_rows = sig_rows(&hs.info.outputs)?;
    let pc_rows = sig_rows(&hs.info.patch_constants)?;
    g.inputs = link(&ds.info.inputs, &cp_rows)?;
    g.pcs = link(&ds.info.patch_constants, &pc_rows)?;
    super::on_worker(|| {
        super::translate_tess(ds, opts, MAX_OUTPUT, g, ds.info.function)
            .map_err(|e| e.in_stage(ds.kind))
    })
}

/// A hull or domain shader alone (pipeline creation's check, and the resources and
/// constant buffers the executor binds for its stage): translated without the other stages
/// (inputs nobody links read zeros). A hull shader's two functions are both translated; the
/// result lists the union of their bindings.
pub fn describe(sh: &Shader, opts: &Options) -> Result<Translated> {
    match sh.kind {
        ShaderKind::Hull => {
            let st = sh
                .info
                .hs_state()
                .ok_or_else(|| crate::Error::Malformed("hull shader state".into()))?;
            if st.domain == TessDomain::Isoline {
                return unsupported("isoline tessellation (Metal has no isoline domain)");
            }
            if !matches!(st.output, 3 | 4) || st.output_cps == 0 {
                return unsupported("tessellator output other than triangles");
            }
            let shape = TessShape {
                input_cps: st.input_cps,
                output_cps: st.output_cps,
                vs_regs: 1,
                cp_regs: (sig_rows(&sh.info.outputs)?.len() as u32).max(1),
                pc_regs: (sig_rows(&sh.info.patch_constants)?.len() as u32).max(1),
                domain: st.domain,
                partitioning: st.partitioning,
                clockwise: st.output == 3,
                max_factor: st.max_factor,
            };
            let f = sh
                .info
                .patch_constant_function
                .ok_or_else(|| crate::Error::Malformed("patch constant function".into()))?;
            let (mut cp, pc) = super::on_worker(|| {
                let cp = super::translate_tess(
                    sh,
                    opts,
                    MAX_OUTPUT,
                    tgen_rows(Mode::HsCp, shape, Vec::new())?,
                    sh.info.function,
                )?;
                let pc = super::translate_tess(
                    sh,
                    opts,
                    MAX_OUTPUT,
                    tgen_rows(Mode::HsPc, shape, Vec::new())?,
                    f,
                )?;
                Ok((cp, pc))
            })
            .map_err(|e: crate::Error| e.in_stage(sh.kind))?;
            for b in pc.constant_buffers {
                if !cp
                    .constant_buffers
                    .iter()
                    .any(|c| c.register == b.register && c.space == b.space)
                {
                    cp.constant_buffers.push(b);
                } else if let Some(c) = cp
                    .constant_buffers
                    .iter_mut()
                    .find(|c| c.register == b.register && c.space == b.space)
                {
                    c.bytes = c.bytes.max(b.bytes);
                }
            }
            for r in pc.resources {
                if !cp.resources.contains(&r) {
                    cp.resources.push(r);
                }
            }
            cp.heap_args |= pc.heap_args;
            // the patch-constant function's heap UAV writes are the hull shader's too
            cp.heap_uavs |= pc.heap_uavs;
            cp.dynamic_heap |= pc.dynamic_heap;
            Ok(cp)
        }
        ShaderKind::Domain => {
            let st = sh
                .info
                .ds_state()
                .ok_or_else(|| crate::Error::Malformed("domain shader state".into()))?;
            if st.domain == TessDomain::Isoline {
                return unsupported("isoline tessellation (Metal has no isoline domain)");
            }
            let shape = TessShape {
                input_cps: st.input_cps.max(1),
                output_cps: st.input_cps.max(1),
                vs_regs: 1,
                cp_regs: 1,
                pc_regs: 1,
                domain: st.domain,
                partitioning: 1,
                clockwise: true,
                max_factor: 64.0,
            };
            let mut g = tgen_rows(Mode::Ds, shape, Vec::new())?;
            g.inputs = link(&sh.info.inputs, &[])?;
            g.pcs = link(&sh.info.patch_constants, &[])?;
            super::on_worker(|| {
                super::translate_tess(sh, opts, MAX_OUTPUT, g, sh.info.function)
                    .map_err(|e| e.in_stage(sh.kind))
            })
        }
        k => malformed(format!("{k:?} shader is not a hull or domain shader")),
    }
}

/// The kernels' threads per threadgroup.
pub const KERNEL_THREADS: u32 = 64;

impl super::Gen<'_> {
    fn tsm_ref(&self) -> Result<&TessGen> {
        self.tsm
            .as_ref()
            .ok_or_else(|| crate::Error::Malformed("tessellation mode".into()))
    }

    /// Entry I/O of a tessellation stage (after the stage's own `io_setup`).
    pub(super) fn tess_io(&mut self, io: &mut Io) -> Result<()> {
        let mut g = self.tsm_ref()?.clone();
        let sh = self.sh;
        let s = g.shape;
        let draw = format!("constant VmmGsDraw &vmm_d [[buffer({})]]", dg::DRAW_SLOT);
        match g.mode.clone() {
            Mode::Vs(cfg) => {
                if cfg.index_slot >= 16 || cfg.attributes.iter().any(|a| a.slot == cfg.index_slot) {
                    return malformed("index buffer slot is a vertex buffer slot");
                }
                let out_slot = vs_out_slot(&cfg)?;
                let has_in = io.params.iter().any(|p| p.starts_with("VsIn in "));
                io.struct_text = super::gs::strip_attributes(&io.struct_text);
                io.params.retain(|p| {
                    !(p.starts_with("VsIn in ")
                        || p.contains("[[vertex_id]]")
                        || p.contains("[[instance_id]]")
                        || p.contains("[[base_instance]]"))
                });
                let mut params = vec![
                    "uint vmm_t [[thread_position_in_grid]]".to_string(),
                    draw,
                    format!("device const uint *vmm_ib [[buffer({})]]", cfg.index_slot),
                    format!("device float4 *vmm_cpin [[buffer({out_slot})]]"),
                ];
                let mut slots: Vec<u32> = cfg.attributes.iter().map(|a| a.slot).collect();
                slots.sort_unstable();
                slots.dedup();
                for sl in &slots {
                    if *sl >= 16 {
                        return malformed(format!("vertex buffer slot {sl}"));
                    }
                    params.push(format!("device const uint *vmm_vb{sl} [[buffer({sl})]]"));
                }
                params.append(&mut io.params);
                io.params = params;
                let mut st = String::from(dg::DRAW_STRUCT);
                st.push_str(dg::LDW_HELPER);
                st.push_str(&io.struct_text);
                io.struct_text = st;
                let n = s.input_cps;
                let pro = format!(
                    "uint vmm_pg = vmm_t / {n}u;
    uint vmm_j = vmm_t - vmm_pg * {n}u;
    if (vmm_d.prims == 0u || vmm_pg >= vmm_d.prims * vmm_d.instances) {{
        return;
    }}
    uint vmm_inst = vmm_pg / vmm_d.prims;
    uint vmm_seq = (vmm_pg - vmm_inst * vmm_d.prims) * {n}u + vmm_j;
    uint vmm_idx = vmm_d.index_size != 0u ? vmm_index(vmm_ib, vmm_d, vmm_seq) : vmm_seq;
    uint vmm_vid = vmm_d.index_size != 0u ? uint(int(vmm_idx) + vmm_d.base_vertex) : vmm_d.start_vertex + vmm_seq;
    uint vmm_iid = vmm_inst;
    uint vmm_bi = 0u;"
                );
                io.prologue.retain(|l| l != "VsOut out = {};");
                io.prologue.insert(0, pro);
                if has_in {
                    io.prologue.push("VsIn in = {};".into());
                }
                self.pull_vertex_inputs(&cfg, io, "vmm_inst")?;
                io.prologue.push("VsOut out = {};".into());
                let r = s.vs_regs;
                let mut ep = Vec::new();
                for (k, row) in g.vs_rows.iter().enumerate() {
                    let e = sh
                        .info
                        .outputs
                        .iter()
                        .find(|e| e.id == row.id)
                        .ok_or_else(|| crate::Error::Malformed("output row".into()))?;
                    let src = match row.kind {
                        sem::POSITION => "out.vmm_pos".to_string(),
                        sem::RT_ARRAY_INDEX => {
                            "float4(as_type<float>(out.vmm_layer), 0.0, 0.0, 0.0)".into()
                        }
                        sem::VIEWPORT_ARRAY_INDEX => {
                            "float4(as_type<float>(out.vmm_vp), 0.0, 0.0, 0.0)".into()
                        }
                        _ if comp_scalar(e.comp)? == "float" => {
                            format!("out.o{}_{}", row.id, row.row)
                        }
                        _ => format!("as_type<float4>(out.o{}_{})", row.id, row.row),
                    };
                    ep.push(format!("vmm_cpin[vmm_t * {r}u + {k}u] = {src};"));
                }
                io.epilogue = ep;
                io.ret_type = "void".into();
                io.return_stmt = "return;".into();
            }
            Mode::HsCp | Mode::HsPc => {
                let pc = matches!(g.mode, Mode::HsPc);
                g.inputs = link(&sh.info.inputs, &g.vs_rows)?;
                if pc {
                    g.outputs = own(&sh.info.patch_constants)?;
                    g.ocps = own(&sh.info.outputs)?;
                    let mut edges = Vec::new();
                    let mut inside = Vec::new();
                    let mut n = 0u32;
                    for e in &sh.info.patch_constants {
                        for r in 0..e.rows {
                            match e.kind {
                                sem::TESS_FACTOR => edges.push(n.saturating_add(r)),
                                sem::INSIDE_TESS_FACTOR => inside.push(n.saturating_add(r)),
                                _ => {}
                            }
                        }
                        n = n.saturating_add(e.rows);
                    }
                    let (ne, ni) = s.domain.factor_counts();
                    if edges.len() != ne as usize || inside.len() != ni as usize {
                        return malformed(
                            "tessellation factor declarations do not match the domain",
                        );
                    }
                    g.factors = (edges, inside);
                } else {
                    g.outputs = own(&sh.info.outputs)?;
                }
                let (per, regs) = if pc {
                    (1, s.pc_regs)
                } else {
                    (s.output_cps, s.cp_regs)
                };
                io.struct_text = String::from(dg::DRAW_STRUCT);
                io.params = vec![
                    "uint vmm_t [[thread_position_in_grid]]".to_string(),
                    draw,
                    format!("device const float4 *vmm_cpin [[buffer({CPIN_SLOT})]]"),
                    if pc {
                        format!("device const float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]")
                    } else {
                        format!("device float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]")
                    },
                ];
                if pc {
                    io.params
                        .push(format!("device float4 *vmm_pc [[buffer({PC_SLOT})]]"));
                    io.params
                        .push(format!("device half *vmm_tf [[buffer({FACTOR_SLOT})]]"));
                }
                io.prologue = vec![
                    format!("uint vmm_pg = vmm_t / {per}u;"),
                    format!("uint vmm_i = vmm_t - vmm_pg * {per}u;"),
                    "if (vmm_d.prims == 0u || vmm_pg >= vmm_d.prims * vmm_d.instances) {\n        return;\n    }".into(),
                    "uint vmm_prim = vmm_pg % vmm_d.prims;".into(),
                    format!("float4 vmm_o[{regs}] = {{}};"),
                ];
                let mut ep = Vec::new();
                if pc {
                    ep.push(format!(
                        "for (uint r = 0u; r < {regs}u; r++) {{ vmm_pc[vmm_pg * {regs}u + r] = vmm_o[r]; }}"
                    ));
                    // D3D culls a patch whose edge factor is <= 0 or NaN; Metal culls a 0 edge
                    let maxf = s.max_factor.clamp(1.0, 64.0);
                    let f = |reg: u32| {
                        // (NaN by its bits: fast math may fold isnan away)
                        format!(
                            "half((as_type<uint>(vmm_o[{reg}].x) & 0x7fffffffu) > 0x7f800000u ? 0.0 : clamp(vmm_o[{reg}].x, 0.0, {maxf:?}))"
                        )
                    };
                    let per = s.factor_bytes() / 2;
                    for (k, &reg) in g.factors.0.iter().chain(&g.factors.1).enumerate() {
                        ep.push(format!("vmm_tf[vmm_pg * {per}u + {k}u] = {};", f(reg)));
                    }
                } else {
                    ep.push(format!(
                        "for (uint r = 0u; r < {regs}u; r++) {{ vmm_cpout[vmm_t * {regs}u + r] = vmm_o[r]; }}"
                    ));
                }
                io.epilogue = ep;
                io.ret_type = "void".into();
                io.return_stmt = "return;".into();
            }
            Mode::Ds => {
                // the vertex-style outputs io_setup built stay; inputs come from buffers
                io.struct_text = format!("{}{}", dg::DRAW_STRUCT, io.struct_text);
                let loc = match s.domain {
                    TessDomain::Quad => "float2",
                    _ => "float3",
                };
                io.params = vec![
                    "uint vmm_pid [[patch_id]]".to_string(),
                    format!("{loc} vmm_loc [[position_in_patch]]"),
                    draw,
                    format!("device const float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]"),
                    format!("device const float4 *vmm_pc [[buffer({PC_SLOT})]]"),
                ];
                io.vertex_inputs.clear();
                // (returns jump to the end, where the outputs return)
                io.epilogue = vec![io.return_stmt.clone()];
            }
        }
        self.tsm = Some(g);
        Ok(())
    }

    /// A register of a tessellation input buffer as a value of `ty`.
    fn tess_reg(&mut self, raw: String, scalar: &str, ty: TypeId) -> Result<String> {
        let t = self.msl_ty(ty)?;
        let typed = if scalar == "float" {
            raw
        } else {
            format!("as_type<{scalar}>({raw})")
        };
        Ok(if t == "bool" {
            format!("({typed} != 0)")
        } else if t == scalar {
            typed
        } else {
            format!("{t}({typed})")
        })
    }

    /// A control point index operand clamped into `n` points.
    fn cp_index(&mut self, v: ValueId, n: u32) -> Result<String> {
        let last = n.saturating_sub(1);
        Ok(if self.is_undef(v) {
            "0u".to_string()
        } else {
            match self.const_int(v) {
                Some(c) => format!("{}u", (c.max(0) as u64).min(u64::from(last))),
                None => format!("min(uint({}), {last}u)", self.val(v)?),
            }
        })
    }

    fn lookup(
        m: &HashMap<u32, (Vec<Option<u32>>, &'static str)>,
        id: u32,
        row: u32,
        col: u32,
    ) -> Result<(Option<u32>, &'static str)> {
        if col >= 4 {
            return malformed("component");
        }
        let (regs, s) = m
            .get(&id)
            .ok_or_else(|| crate::Error::Malformed(format!("signature element {id}")))?;
        let r = regs
            .get(row as usize)
            .copied()
            .ok_or_else(|| crate::Error::Malformed(format!("element {id} row {row}")))?;
        Ok((r, s))
    }

    /// `loadInput(id, row, col, vertex)` in the hull shader (from `cpin`) or the domain
    /// shader (from `cpout`).
    pub(super) fn tess_load_input(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        vertex: ValueId,
        ty: TypeId,
    ) -> Result<String> {
        let g = self.tsm_ref()?;
        let s = g.shape;
        let ds = matches!(g.mode, Mode::Ds);
        let (reg, scalar) = Self::lookup(&g.inputs, id, row, col)?;
        let Some(reg) = reg else {
            return self.zero(ty);
        };
        let raw = if ds {
            let v = self.cp_index(vertex, s.output_cps)?;
            format!(
                "vmm_cpout[(vmm_pid * {}u + {v}) * {}u + {reg}u].{}",
                s.output_cps,
                s.cp_regs,
                swz(col)?
            )
        } else {
            let v = self.cp_index(vertex, s.input_cps)?;
            format!(
                "vmm_cpin[(vmm_pg * {}u + {v}) * {}u + {reg}u].{}",
                s.input_cps,
                s.vs_regs,
                swz(col)?
            )
        };
        self.tess_reg(raw, scalar, ty)
    }

    /// `loadOutputControlPoint(id, row, col, index)` in the patch-constant function.
    pub(super) fn tess_load_ocp(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        vertex: ValueId,
        ty: TypeId,
    ) -> Result<String> {
        let g = self.tsm_ref()?;
        if !matches!(g.mode, Mode::HsPc) {
            return malformed("LoadOutputControlPoint outside a patch-constant function");
        }
        let s = g.shape;
        let (reg, scalar) = Self::lookup(&g.ocps, id, row, col)?;
        let Some(reg) = reg else {
            return self.zero(ty);
        };
        let v = self.cp_index(vertex, s.output_cps)?;
        let raw = format!(
            "vmm_cpout[(vmm_pg * {}u + {v}) * {}u + {reg}u].{}",
            s.output_cps,
            s.cp_regs,
            swz(col)?
        );
        self.tess_reg(raw, scalar, ty)
    }

    /// `loadPatchConstant(id, row, col)` in the domain shader.
    pub(super) fn tess_load_pc(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        ty: TypeId,
    ) -> Result<String> {
        let g = self.tsm_ref()?;
        if !matches!(g.mode, Mode::Ds) {
            return malformed("LoadPatchConstant outside a domain shader");
        }
        let s = g.shape;
        let (reg, scalar) = Self::lookup(&g.pcs, id, row, col)?;
        let Some(reg) = reg else {
            return self.zero(ty);
        };
        let raw = format!("vmm_pc[vmm_pid * {}u + {reg}u].{}", s.pc_regs, swz(col)?);
        self.tess_reg(raw, scalar, ty)
    }

    /// `storeOutput` (control-point function) / `storePatchConstant` (patch-constant
    /// function): the thread's register `vmm_o` (integer bits kept).
    pub(super) fn tess_store(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        v: &str,
        vt: TypeId,
    ) -> Result<()> {
        let g = self.tsm_ref()?;
        if !matches!(g.mode, Mode::HsCp | Mode::HsPc) {
            return malformed("hull shader store outside the hull shader");
        }
        let (reg, scalar) = Self::lookup(&g.outputs, id, row, col)?;
        let reg = reg.ok_or_else(|| crate::Error::Malformed("output register".into()))?;
        let src = self.msl_ty(vt)?;
        let val = if src == "bool" {
            format!("{scalar}({v} ? 1 : 0)")
        } else {
            format!("{scalar}({v})")
        };
        let bits = if scalar == "float" {
            val
        } else {
            format!("as_type<float>({val})")
        };
        self.line(&format!("vmm_o[{reg}].{} = {bits};", swz(col)?));
        Ok(())
    }

    /// SV_PrimitiveID in a tessellation stage: the patch within its instance.
    pub(super) fn tess_primitive_id(&self) -> Option<&'static str> {
        match self.tsm.as_ref()?.mode {
            Mode::HsCp | Mode::HsPc => Some("vmm_prim"),
            Mode::Ds => Some("(vmm_pid % max(vmm_d.prims, 1u))"),
            Mode::Vs(_) => None,
        }
    }

    pub(super) fn tess_entry(&self) -> Option<(&'static str, String)> {
        let g = self.tsm.as_ref()?;
        Some(match g.mode {
            Mode::Vs(_) => ("tess_vs", "kernel void".into()),
            Mode::HsCp => ("tess_hs", "kernel void".into()),
            Mode::HsPc => ("tess_pc", "kernel void".into()),
            Mode::Ds => (
                "tess_ds",
                format!(
                    "[[patch({}, {})]] vertex {}",
                    if g.shape.domain == TessDomain::Quad {
                        "quad"
                    } else {
                        "triangle"
                    },
                    g.shape.output_cps,
                    self.io.ret_type
                ),
            ),
        })
    }
}

/// The buffer slot of `cpin` in the vertex kernel: the first slot below 16 that neither a
/// vertex buffer nor the index buffer uses.
pub fn vs_out_slot(cfg: &ObjectConfig) -> Result<u32> {
    (0..16u32)
        .find(|s| *s != cfg.index_slot && !cfg.attributes.iter().any(|a| a.slot == *s))
        .ok_or_else(|| crate::Error::Unsupported("tessellation with 16 vertex buffers".into()))
}
