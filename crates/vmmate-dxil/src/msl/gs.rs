//! DXIL geometry shaders on Metal mesh pipelines (docs/designs/d3d12.md 12.17; the DXBC
//! design is docs/designs/d3d11-geometry-shaders.md).
//!
//! The pipeline shape and the executor contract are vmmate-dxbc's (`msl::gs`), so the
//! executor's geometry draw path (pipeline cache, bindings, `GsDraw`) serves both
//! bytecodes:
//!
//! - **object function** ([`translate_vs_object`]): the draw's vertex shader. One object
//!   threadgroup assembles `K` input primitives with one thread per primitive vertex: the
//!   thread finds its vertex (topology + index buffer), fetches its attributes from the
//!   vertex buffers (vmmate-dxbc's `fetch`), runs the vertex shader body and writes the
//!   outputs into the payload, one `float4` per output element row ([`payload_rows`], the
//!   bits of integer rows kept); thread 0 launches `K * instances` mesh threadgroups.
//! - **mesh function** ([`translate_gs_mesh`]): the geometry shader, one thread per
//!   (primitive, GS instance). `loadInput`'s vertex axis reads the payload (inputs linked to
//!   the vertex shader's outputs by semantic), `storeOutput` fills the current vertex's
//!   registers, `emitStream` / `cutStream` collect vertices into strips that become lists
//!   (vmmate-dxbc's `emit_helper`), and the end writes them to the mesh.
//!
//! - **stream output** ([`translate_so_mesh`], [`translate_so_passthrough`];
//!   docs/designs/d3d12-streamout.md 4.2): the geometry shader, or the vertex shader's
//!   primitives passed through, also write vmmate-dxbc's stream-output targets
//!   (`so_writes`), the declaration moved from signature registers to output rows
//!   ([`so_remap`]).
//!
//! First cut: stream 0 only (other streams are refused), no patch inputs, Metal's mesh
//! limits (256 vertices, 512 primitives).

use std::collections::HashMap;
use std::fmt::Write as _;

use vmmate_dxbc::msl::gs as dg;
pub use vmmate_dxbc::msl::gs::{
    GsInfo, InputTopology, ObjectConfig, PayloadShape, PullAttribute, SoEntry, SoLayout,
};

use super::io::{Io, clip_size, comp_scalar, swz, user_name};
use super::{Gen, MAX_OUTPUT, Options, Result, Translated, malformed, unsupported};
use crate::Shader;
use crate::container::ShaderKind;
use crate::ir::{TypeId, ValueId};
use crate::meta::{SigElement, sem};

/// Payload registers a vertex shader may fill per vertex (D3D's 32 output registers).
const MAX_ROWS: u32 = 32;

/// Translation state of a geometry shader draw's stage.
#[derive(Debug, Clone)]
pub struct GsGen {
    /// The vertex shader as an object function: how it fetches its vertices.
    pub(crate) object: Option<ObjectConfig>,
    pub(crate) shape: PayloadShape,
    /// Geometry shaders: the declarations.
    pub(crate) info: Option<GsInfo>,
    /// Geometry shaders: the draw's vertex shader outputs (payload rows), empty to
    /// validate a geometry shader alone (inputs then read zeros).
    pub(crate) vs_rows: Vec<Row>,
    /// Geometry shader inputs: element id -> payload register per row (None: not written
    /// by the vertex shader) and the storage scalar.
    pub(crate) inputs: HashMap<u32, (Vec<Option<u32>>, &'static str)>,
    /// Geometry shader outputs: element id -> output register per row, storage scalar.
    pub(crate) outputs: HashMap<u32, (Vec<u32>, &'static str)>,
    /// Geometry shaders with stream output: the declaration on signature registers and
    /// the origin mode (D3D12 targets).
    pub(crate) so: Option<(SoLayout, bool)>,
}

/// One payload register: row `row` of vertex shader output element `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: u32,
    pub row: u32,
    pub kind: u32,
    /// The semantic, lowercase, and its index for this row.
    pub name: String,
    pub index: u32,
}

/// The payload registers of a vertex shader's outputs, in signature order: one per
/// element row (system values included: position, clip / cull distances, layer, viewport).
pub fn payload_rows(outputs: &[SigElement]) -> Result<Vec<Row>> {
    let mut v = Vec::new();
    for e in outputs {
        if !matches!(
            e.kind,
            sem::ARBITRARY
                | sem::POSITION
                | sem::CLIP_DISTANCE
                | sem::CULL_DISTANCE
                | sem::RT_ARRAY_INDEX
                | sem::VIEWPORT_ARRAY_INDEX
        ) {
            return unsupported(format!(
                "vertex output system value {} ({}) in a geometry shader draw",
                e.kind, e.name
            ));
        }
        for r in 0..e.rows {
            v.push(Row {
                id: e.id,
                row: r,
                kind: e.kind,
                name: e.name.to_ascii_lowercase(),
                index: e.indices.get(r as usize).copied().unwrap_or(r),
            });
            if v.len() > MAX_ROWS as usize {
                return malformed("more than 32 vertex output rows");
            }
        }
    }
    Ok(v)
}

/// Payload registers per vertex (at least 1).
fn registers(rows: &[Row]) -> u32 {
    (rows.len() as u32).max(1)
}

/// The payload geometry of draws of `vs` with `topology` (the executor sizes the mesh
/// pipeline's payload and object threadgroup from it).
pub fn payload_shape(vs: &Shader, topology: InputTopology) -> Result<PayloadShape> {
    if vs.kind != ShaderKind::Vertex {
        return malformed("payload shape of a non-vertex shader");
    }
    let rows = payload_rows(&vs.info.outputs)?;
    Ok(shape_of(topology.vertices(), registers(&rows)))
}

fn shape_of(vertices: u32, registers: u32) -> PayloadShape {
    PayloadShape {
        prims: dg::prims_per_object_group(vertices, registers),
        vertices,
        registers,
    }
}

/// A geometry shader's declarations (DXIL GS state, `meta::GsState`), refused when the
/// first cut cannot run it: streams other than 0, patch inputs, Metal's mesh limits.
pub fn gs_info(gs: &Shader) -> Result<GsInfo> {
    if gs.kind != ShaderKind::Geometry {
        return malformed(format!("{:?} shader is not a geometry shader", gs.kind));
    }
    let st = gs
        .info
        .gs_state()
        .ok_or_else(|| crate::Error::Malformed("geometry shader state".into()))?;
    let input_vertices = match st.input_vertices() {
        Some(n) if st.input < 8 => n,
        _ => return unsupported(format!("geometry shader input primitive {}", st.input)),
    };
    if st.stream_mask & !1 != 0 {
        return unsupported("geometry shader streams other than 0");
    }
    let output_class = match st.topology {
        1 => 1,
        3 => 2,
        _ => 3,
    };
    dg::mesh_out(output_class, st.max_vertices).map_err(dxbc_err)?;
    let outputs = gs
        .info
        .outputs
        .iter()
        .filter(|e| e.stream == 0)
        .map(|e| e.rows)
        .sum::<u32>()
        .max(1);
    if outputs > MAX_ROWS {
        return malformed("more than 32 geometry shader output rows");
    }
    Ok(GsInfo {
        input_vertices,
        output_class,
        max_vertices: st.max_vertices,
        instances: st.instances.max(1),
        outputs,
    })
}

/// Primitives one invocation of `gs` outputs on stream 0 when that is the same for every
/// invocation (vmmate-dxbc's `fixed_primitives` on DXIL; strips counted as lists, capped by
/// maxvertexcount). The entry function (the only one defined) is walked from its first block with
/// integer constants folded: every branch on the way must follow from constants alone (a loop
/// with a constant trip count, DXC's `for (k = 0; k < 3; k++) s.Append(...)`), it calls nothing
/// but dx.op intrinsics and each Emit / Cut names a constant stream. None when the output may vary
/// (stream output then appends: ordered within an invocation only), or past [`FIXED_STEPS`].
pub fn fixed_primitives(gs: &Shader) -> Result<Option<u32>> {
    let info = gs_info(gs)?;
    let mut defined = gs.module.functions.iter().filter_map(|f| f.body.as_ref());
    let (Some(body), None) = (defined.next(), defined.next()) else {
        return Ok(None);
    };
    Ok(fixed_walk(
        &gs.module,
        body,
        info.max_vertices,
        info.output_class,
    ))
}

/// [`fixed_primitives`]'s walk of `body` (of `m`) for a geometry shader of output class `class`
/// (1 point, 2 line, 3 triangle) and `maxv` vertices at most.
fn fixed_walk(m: &crate::ir::Module, body: &crate::ir::Body, maxv: u32, class: u32) -> Option<u32> {
    use crate::ir::{BinOp, CastOp, Op, Pred, Type, ValueKind, const_int};
    use crate::ops::{CUT_STREAM, EMIT_STREAM, EMIT_THEN_CUT_STREAM};
    let (vpp, maxp) = match class {
        1 => (1, maxv),
        2 => (2, maxv.saturating_sub(1).max(1)),
        _ => (3, maxv.saturating_sub(2).max(1)),
    };
    let bits = |v: ValueId| match m.value(Some(body), v).map(|x| m.ty(x.ty)) {
        Some(Type::Int(b)) if (1..=64).contains(b) => Some(*b),
        _ => None,
    };
    // integers are kept sign-extended from their width
    let wrap = |x: i64, b: u32| {
        if b >= 64 {
            x
        } else {
            let s = 64u32.wrapping_sub(b);
            x.wrapping_shl(s).wrapping_shr(s)
        }
    };
    let unsigned = |x: i64, b: u32| {
        if b >= 64 {
            x as u64
        } else {
            (x as u64) & 1u64.wrapping_shl(b).wrapping_sub(1)
        }
    };
    let mut env: HashMap<ValueId, i64> = HashMap::new();
    let get = |env: &HashMap<ValueId, i64>, v: ValueId| {
        env.get(&v)
            .copied()
            .or_else(|| Some(wrap(const_int(m, Some(body), v)?, bits(v)?)))
    };
    let (mut block, mut prev, mut steps) = (0u32, u32::MAX, 0u32);
    let (mut nv, mut np, mut strip) = (0u32, 0u32, 0u32);
    loop {
        let b = body.blocks.get(block as usize)?;
        // phis read the values of the edge taken, all at once
        let phis: Vec<(Option<ValueId>, Option<i64>)> = b
            .insts
            .iter()
            .filter_map(|i| match &i.op {
                Op::Phi { incoming } => Some((
                    i.result,
                    incoming
                        .iter()
                        .find(|x| x.1 == prev)
                        .and_then(|x| get(&env, x.0)),
                )),
                _ => None,
            })
            .collect();
        for (r, v) in phis {
            if let Some(r) = r {
                match v {
                    Some(v) => env.insert(r, v),
                    None => env.remove(&r),
                };
            }
        }
        let mut next = None;
        for i in &b.insts {
            steps = steps.saturating_add(1);
            if steps > FIXED_STEPS {
                return None;
            }
            let val = match &i.op {
                Op::Phi { .. } => continue,
                Op::Binop { op, l, r, .. } => i.result.and_then(bits).and_then(|w| {
                    let (x, y) = (get(&env, *l)?, get(&env, *r)?);
                    let v = match op {
                        BinOp::Add => x.wrapping_add(y),
                        BinOp::Sub => x.wrapping_sub(y),
                        BinOp::Mul => x.wrapping_mul(y),
                        BinOp::And => x & y,
                        BinOp::Or => x | y,
                        BinOp::Xor => x ^ y,
                        BinOp::Shl => {
                            x.wrapping_shl(u32::try_from(unsigned(y, w)).ok().filter(|&s| s < w)?)
                        }
                        BinOp::LShr => unsigned(x, w)
                            .wrapping_shr(u32::try_from(unsigned(y, w)).ok().filter(|&s| s < w)?)
                            as i64,
                        BinOp::AShr => {
                            x.wrapping_shr(u32::try_from(unsigned(y, w)).ok().filter(|&s| s < w)?)
                        }
                        _ => return None,
                    };
                    Some(wrap(v, w))
                }),
                Op::Cast { op, val } => i.result.and_then(bits).and_then(|w| {
                    let x = get(&env, *val)?;
                    match op {
                        CastOp::Trunc | CastOp::SExt => Some(wrap(x, w)),
                        CastOp::ZExt => Some(unsigned(x, bits(*val)?) as i64),
                        _ => None,
                    }
                }),
                Op::Cmp { pred, l, r } => (|| {
                    let (x, y, w) = (get(&env, *l)?, get(&env, *r)?, bits(*l)?);
                    let (ux, uy) = (unsigned(x, w), unsigned(y, w));
                    let t = match pred.0 {
                        Pred::ICMP_EQ => x == y,
                        Pred::ICMP_NE => x != y,
                        Pred::ICMP_UGT => ux > uy,
                        Pred::ICMP_UGE => ux >= uy,
                        Pred::ICMP_ULT => ux < uy,
                        Pred::ICMP_ULE => ux <= uy,
                        Pred::ICMP_SGT => x > y,
                        Pred::ICMP_SGE => x >= y,
                        Pred::ICMP_SLT => x < y,
                        Pred::ICMP_SLE => x <= y,
                        _ => return None,
                    };
                    Some(if t { -1 } else { 0 })
                })(),
                Op::Select { cond, t, f } => {
                    get(&env, *cond).and_then(|c| get(&env, if c != 0 { *t } else { *f }))
                }
                Op::Call { callee, args } => {
                    let dxop = match m.value(Some(body), *callee).map(|v| &v.kind) {
                        Some(ValueKind::Function(f)) => m
                            .functions
                            .get(*f)
                            .is_some_and(|f| f.name.starts_with("dx.op.")),
                        _ => false,
                    };
                    let op = args.first().filter(|_| dxop).and_then(|&a| get(&env, a))?;
                    if [EMIT_STREAM, CUT_STREAM, EMIT_THEN_CUT_STREAM]
                        .iter()
                        .any(|&o| i64::from(o) == op)
                    {
                        match args.get(1).and_then(|&a| get(&env, a)) {
                            Some(0) => {
                                if op != i64::from(CUT_STREAM) && nv < maxv {
                                    nv = nv.saturating_add(1);
                                    if strip.saturating_add(1) >= vpp && np < maxp {
                                        np = np.saturating_add(1);
                                    }
                                    strip = strip.saturating_add(1);
                                }
                                if op != i64::from(EMIT_STREAM) {
                                    strip = 0;
                                }
                            }
                            Some(_) => {}
                            None => return None,
                        }
                    }
                    None
                }
                Op::Ret(_) => return Some(np),
                Op::Br(t) => {
                    next = Some(*t);
                    None
                }
                Op::CondBr { cond, t, f } => {
                    let c = get(&env, *cond)?;
                    next = Some(if c != 0 { *t } else { *f });
                    None
                }
                Op::Switch {
                    cond,
                    default,
                    cases,
                } => {
                    let c = get(&env, *cond)?;
                    next = Some(cases.iter().find(|x| x.0 == c).map_or(*default, |x| x.1));
                    None
                }
                Op::Unreachable => return None,
                _ => None,
            };
            if let Some(r) = i.result {
                match val {
                    Some(v) => env.insert(r, v),
                    None => env.remove(&r),
                };
            }
        }
        let n = next?;
        (prev, block) = (block, n);
    }
}

/// Instructions [`fixed_primitives`] walks at most (a constant loop of 4096 short iterations).
const FIXED_STEPS: u32 = 1 << 16;

fn dxbc_err(e: vmmate_dxbc::msl::TranslateError) -> crate::Error {
    crate::Error::Unsupported(e.to_string())
}

/// The vertex shader `vs` as a Metal object function for a geometry shader draw
/// (vmmate-dxbc's binding contract: vertex buffers at buffer(0..15), the index buffer at
/// `cfg.index_slot`, `GsDraw` at buffer(`DRAW_SLOT`), resources at their usual slots).
pub fn translate_vs_object(vs: &Shader, opts: &Options, cfg: &ObjectConfig) -> Result<Translated> {
    if vs.kind != ShaderKind::Vertex {
        return malformed(format!("{:?} shader is not a vertex shader", vs.kind));
    }
    let shape = payload_shape(vs, cfg.topology)?;
    let g = GsGen {
        object: Some(cfg.clone()),
        shape,
        info: None,
        vs_rows: payload_rows(&vs.info.outputs)?,
        inputs: HashMap::new(),
        outputs: HashMap::new(),
        so: None,
    };
    super::on_worker(|| {
        super::translate_mode(vs, opts, MAX_OUTPUT, Some(g)).map_err(|e| e.in_stage(vs.kind))
    })
}

/// The geometry shader `gs` as a Metal mesh function fed by [`translate_vs_object`]'s
/// payload for draws of `vs` with `topology`; with `vs` None, a validation translation
/// (CreateGraphicsPipelineState's check: inputs read zeros, the draw translates again).
pub fn translate_gs_mesh(
    gs: &Shader,
    vs: Option<&Shader>,
    opts: &Options,
    topology: Option<InputTopology>,
) -> Result<Translated> {
    gs_mesh(gs, vs, opts, topology, None)
}

/// [`translate_gs_mesh`] that also streams the geometry shader's stream-0 output (vmmate-dxbc's
/// SO binding contract: targets at mesh buffer(`SO_TARGET_SLOT` + n), counters at
/// buffer(`SO_COUNTER_SLOT` + n), `SoDraw` at buffer(`SO_DRAW_SLOT`), statistics at
/// buffer(`SO_STATS_SLOT`) and, with `origin`, the filled-size snapshot at
/// buffer(`SO_ORIGIN_SLOT`)). `so` names output signature registers and absolute lanes.
pub fn translate_so_mesh(
    gs: &Shader,
    vs: &Shader,
    opts: &Options,
    topology: InputTopology,
    so: &SoLayout,
    origin: bool,
) -> Result<Translated> {
    gs_mesh(
        gs,
        Some(vs),
        opts,
        Some(topology),
        Some((so.clone(), origin)),
    )
}

fn gs_mesh(
    gs: &Shader,
    vs: Option<&Shader>,
    opts: &Options,
    topology: Option<InputTopology>,
    so: Option<(SoLayout, bool)>,
) -> Result<Translated> {
    let info = gs_info(gs)?;
    let (vs_rows, vertices) = match (vs, topology) {
        (Some(vs), Some(t)) => {
            if vs.kind != ShaderKind::Vertex {
                return malformed("geometry shader draw without a vertex shader");
            }
            (payload_rows(&vs.info.outputs)?, t.vertices())
        }
        (None, None) => (Vec::new(), info.input_vertices),
        _ => return malformed("a vertex shader needs its topology"),
    };
    if vertices != info.input_vertices {
        return unsupported(format!(
            "the draw feeds {vertices} vertices per primitive, the geometry shader takes {}",
            info.input_vertices
        ));
    }
    let shape = shape_of(vertices, registers(&vs_rows));
    let g = GsGen {
        object: None,
        shape,
        info: Some(info),
        vs_rows,
        inputs: HashMap::new(),
        outputs: HashMap::new(),
        so,
    };
    super::on_worker(|| {
        super::translate_mode(gs, opts, MAX_OUTPUT, Some(g)).map_err(|e| e.in_stage(gs.kind))
    })
}

/// The vertex shader `vs`'s primitives unchanged as a Metal mesh function (entry `gs_mesh`)
/// fed by [`translate_vs_object`]'s payload for draws of `vs` with `topology` (stream output
/// declared on a vertex shader, the D3D11 contract): each primitive's vertices go to the
/// stream-output targets ([`translate_so_mesh`]'s binding, fixed output of one primitive per
/// invocation, one GS instance) and, when `so.rasterize`, to the mesh as the vertex shader's
/// outputs. `so` names output signature registers and absolute lanes.
pub fn translate_so_passthrough(
    vs: &Shader,
    _opts: &Options,
    topology: InputTopology,
    so: &SoLayout,
    origin: bool,
) -> Result<Translated> {
    if vs.kind != ShaderKind::Vertex {
        return malformed(format!("{:?} shader is not a vertex shader", vs.kind));
    }
    let class = match topology {
        InputTopology::PointList => 1,
        InputTopology::LineList | InputTopology::LineStrip => 2,
        InputTopology::TriangleList | InputTopology::TriangleStrip => 3,
        t => {
            return unsupported(format!("stream output of {t:?} without a geometry shader"));
        }
    };
    let rows = payload_rows(&vs.info.outputs)?;
    let shape = shape_of(topology.vertices(), registers(&rows));
    let mf = mesh_fields(vs.info.outputs.iter(), class).map_err(|e| e.in_stage(vs.kind))?;
    let so = so_remap(
        &vs.info.outputs,
        |id, row| {
            mf.regs
                .iter()
                .find(|r| r.0 == id)
                .and_then(|r| r.1.get(row as usize).copied())
        },
        so,
    )?;
    let (k, n, nvs) = (shape.prims, shape.vertices, shape.registers);
    let mo = dg::mesh_out(class, n).map_err(dxbc_err)?;
    let mut s =
        String::from("#include <metal_stdlib>\n#include <simd/simd.h>\nusing namespace metal;\n\n");
    s.push_str(&dg::payload_struct(k, n, nvs));
    let ptype = mf.structs(&mut s);
    s.push_str(&dg::emit_helper(class, n, nvs).map_err(dxbc_err)?);
    s.push_str(dg::SO_DRAW_STRUCT);
    let mut params = vec![
        format!(
            "metal::mesh<VmmV, {ptype}, {n}, {}, metal::topology::{}> vmm_m",
            mo.maxp, mo.topology
        ),
        "const object_data VmmPayload &vmm_p [[payload]]".into(),
        "uint vmm_tg [[threadgroup_position_in_grid]]".into(),
    ];
    params.extend(dg::so_params(&so, origin));
    let _ = write!(
        s,
        "[[mesh]] void gs_mesh({}) {{
    uint vmm_k = vmm_tg;
    if (vmm_k >= vmm_p.count || vmm_p.g[vmm_k] == {}u) {{ vmm_m.set_primitive_count(0u); return; }}
    VmmEmit vmm_e;
    vmm_e.nv = 0u; vmm_e.np = 0u; vmm_e.strip = 0u;
    for (uint j = 0u; j < {n}u; j++) {{
        float4 vmm_o[{nvs}];
        for (uint i = 0u; i < {nvs}u; i++) {{
            vmm_o[i] = vmm_p.v[vmm_k][j][i];
        }}
        vmm_emit(vmm_e, vmm_o);
    }}
    {}
    {}
}}
",
        params.join(", "),
        dg::DEAD,
        so_block(&so, mo.vpp, 1, origin, "0u")?,
        if so.rasterize {
            mf.finish(mo.vpp, true)
        } else {
            "vmm_m.set_primitive_count(0u);".into()
        }
    );
    if s.len() > MAX_OUTPUT {
        return unsupported("shader too large to translate (output budget)");
    }
    Ok(Translated {
        source: s,
        entry: "gs_mesh".into(),
        stage: ShaderKind::Geometry,
        threads_per_group: [1, 1, 1],
        vertex_inputs: Vec::new(),
        constant_buffers: Vec::new(),
        resources: Vec::new(),
        uses_discard: false,
        writes_depth: false,
        heap_args: false,
        texture_records: false,
        heap_uavs: false,
        dynamic_heap: false,
        loop_hits: false,
        payload_bytes: shape.bytes(),
        root_clamped: 0,
    })
}

/// A stream-output declaration on output signature registers and absolute lanes (OSG1, as
/// the runtime resolves D3D's entries) moved to the translator's output rows: each entry
/// goes to the packed stream-0 element holding its register and lanes, its register becomes
/// that element row's `rows(element id, row)` and its lane is relative to the element's first
/// column. Gaps pass unchanged; an entry no packed element holds is refused.
fn so_remap(
    outputs: &[SigElement],
    rows: impl Fn(u32, u32) -> Option<u32>,
    so: &SoLayout,
) -> Result<SoLayout> {
    let mut out = so.clone();
    for en in &mut out.entries {
        if en.register == dg::SO_GAP {
            continue;
        }
        let (r, l, n) = (
            u32::from(en.register),
            u32::from(en.lane),
            u32::from(en.count),
        );
        let Some((e, row, lane)) = outputs.iter().filter(|e| e.stream == 0).find_map(|e| {
            let row = r
                .checked_sub(u32::try_from(e.start_row).ok()?)
                .filter(|&x| x < e.rows)?;
            let lane = l.checked_sub(u32::try_from(e.start_col).ok()?)?;
            (lane.checked_add(n)? <= e.cols).then_some((e, row, u8::try_from(lane).ok()?))
        }) else {
            return unsupported(format!(
                "stream output of r{r}.{l}+{n}: no packed stream-0 output element holds it"
            ));
        };
        let reg = rows(e.id, row)
            .and_then(|x| u8::try_from(x).ok())
            .filter(|&x| u32::from(x) < MAX_ROWS)
            .ok_or_else(|| {
                crate::Error::Malformed(format!("stream output row {row} of {}", e.name))
            })?;
        en.register = reg;
        en.lane = lane;
    }
    Ok(out)
}

/// The stream-output writes of one invocation (vmmate-dxbc's `so_writes`) in their own
/// block, with `k` the payload primitive (`vmm_k`) and `gsi` the GS instance (`gsi`, an
/// expression) in scope.
fn so_block(so: &SoLayout, vpp: u32, gsi_count: u32, origin: bool, gsi: &str) -> Result<String> {
    let mut s = format!("{{\n        uint k = vmm_k;\n        uint gsi = {gsi};\n");
    dg::so_writes(&mut s, so, vpp, gsi_count, origin).map_err(dxbc_err)?;
    s.push_str("    }");
    Ok(s)
}

/// The mesh vertex (`VmmV`) and primitive (`VmmP`) of output elements, one register per
/// element row in order (`o[reg]`, the vertex shader's payload rows or a geometry shader's
/// `vmm_o`), with the statements filling them from a vertex's registers `o`.
struct MeshFields {
    /// Element id, its registers per row and its storage scalar.
    regs: Vec<(u32, Vec<u32>, &'static str)>,
    /// Registers per vertex (at least 1).
    nout: u32,
    vfields: Vec<String>,
    vfinish: Vec<String>,
    pfields: Vec<String>,
    pfinish: Vec<String>,
}

/// [`MeshFields`] of `outputs` for output class `class` (1 point, 2 line, 3 triangle);
/// fields are named as the DXIL pixel shader's inputs expect (`[[user(...)]]`).
fn mesh_fields<'a>(
    outputs: impl Iterator<Item = &'a SigElement>,
    class: u32,
) -> Result<MeshFields> {
    let mut nout = 0u32;
    let mut all = Vec::new();
    let mut vfields = Vec::new();
    let mut vfinish = Vec::new();
    let mut pfields = Vec::new();
    let mut pfinish = Vec::new();
    let mut clip = 0u32;
    let mut clip_finish = Vec::new();
    for e in outputs {
        let s = comp_scalar(e.comp)?;
        let mut regs = Vec::new();
        for _ in 0..e.rows {
            regs.push(nout);
            nout = nout.saturating_add(1);
        }
        let reg = |r: u32| regs.get(r as usize).copied().unwrap_or(0);
        match e.kind {
            sem::ARBITRARY | sem::CLIP_DISTANCE | sem::CULL_DISTANCE => {
                for r in 0..e.rows {
                    let f = format!("o{}_{r}", e.id);
                    vfields.push(format!("{s}4 {f} [[user({})]];", user_name(e, r as usize)));
                    let o = format!("o[{}]", reg(r));
                    vfinish.push(if s == "float" {
                        format!("out.{f} = {o};")
                    } else {
                        format!("out.{f} = as_type<{s}4>({o});")
                    });
                }
                if e.kind == sem::CLIP_DISTANCE {
                    let base = clip;
                    clip = clip_size(clip, e.rows, e.cols)?;
                    for r in 0..e.rows {
                        for c in 0..e.cols {
                            let k = r
                                .checked_mul(e.cols)
                                .and_then(|x| x.checked_add(c))
                                .and_then(|x| x.checked_add(base))
                                .ok_or_else(|| {
                                    crate::Error::Malformed("clip distance index".into())
                                })?;
                            clip_finish.push(format!(
                                "out.vmm_clip[{k}] = o[{}].{};",
                                reg(r),
                                swz(c)?
                            ));
                        }
                    }
                }
            }
            sem::POSITION => {
                vfields.push("float4 vmm_pos [[position, invariant]];".into());
                vfinish.push(format!("out.vmm_pos = o[{}];", reg(0)));
            }
            sem::RT_ARRAY_INDEX => {
                pfields.push("uint vmm_layer [[render_target_array_index]];".to_string());
                pfinish.push(format!("p.vmm_layer = as_type<uint>(o[{}].x);", reg(0)));
            }
            sem::VIEWPORT_ARRAY_INDEX => {
                pfields.push("uint vmm_vp [[viewport_array_index]];".to_string());
                pfinish.push(format!("p.vmm_vp = as_type<uint>(o[{}].x);", reg(0)));
            }
            k => {
                return unsupported(format!(
                    "geometry shader output system value {k} ({})",
                    e.name
                ));
            }
        }
        all.push((e.id, regs, s));
    }
    if clip > 0 {
        if clip > 8 {
            return unsupported("more than 8 clip distances");
        }
        vfields.push(format!("float vmm_clip [[clip_distance]] [{clip}];"));
        vfinish.extend(clip_finish);
    }
    if !vfields.iter().any(|f| f.contains("[[position")) {
        vfields.push("float4 vmm_pos [[position, invariant]];".into());
        vfinish.push("out.vmm_pos = float4(0.0);".into());
    }
    if class == 1 {
        vfields.push("float vmm_point_size [[point_size]];".into());
        vfinish.push("out.vmm_point_size = 1.0;".into());
    }
    Ok(MeshFields {
        regs: all,
        nout: nout.max(1),
        vfields,
        vfinish,
        pfields,
        pfinish,
    })
}

impl MeshFields {
    /// Appends `VmmV` and, with per-primitive values, `VmmP` to `st`; the mesh's primitive
    /// type (`VmmP` or `void`).
    fn structs(&self, st: &mut String) -> &'static str {
        let _ = writeln!(st, "struct VmmV {{");
        for f in &self.vfields {
            let _ = writeln!(st, "    {f}");
        }
        let _ = writeln!(st, "}};\n");
        if self.pfields.is_empty() {
            return "void";
        }
        let _ = writeln!(st, "struct VmmP {{");
        for f in &self.pfields {
            let _ = writeln!(st, "    {f}");
        }
        let _ = writeln!(st, "}};\n");
        "VmmP"
    }

    /// The emitted vertices and primitives (`vmm_e`) to the mesh `vmm_m` (`so`: of a stream-output
    /// mesh function, `dg::mesh_finish`).
    fn finish(&self, vpp: u32, so: bool) -> String {
        let mut fin = String::from(
            "for (uint i = 0u; i < vmm_e.nv; i++) {\n        thread float4 *o = vmm_e.vtx[i];\n        VmmV out;\n",
        );
        for f in &self.vfinish {
            let _ = writeln!(fin, "        {f}");
        }
        fin.push_str(&dg::mesh_finish(vpp, &self.pfinish, so));
        fin
    }
}

/// A typed vector of `n` components of `s`.
fn vec_n(s: &str, n: u32) -> String {
    if n <= 1 {
        s.to_string()
    } else {
        format!("{s}{n}")
    }
}

/// `" [[...]]"` attributes removed from struct field declarations (the object function
/// keeps the vertex shader's input / output structs as plain locals).
pub(super) fn strip_attributes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((head, tail)) = rest.split_once(" [[") {
        out.push_str(head);
        rest = tail.split_once("]]").map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}

impl Gen<'_> {
    /// Object-function I/O on top of the vertex shader's: the stage-in struct becomes a
    /// local the prologue fills by vertex pulling, the outputs a local the epilogue writes
    /// to the payload (returns jump there).
    pub(super) fn object_io(&mut self, io: &mut Io) -> Result<()> {
        let g = self
            .gsm
            .clone()
            .ok_or_else(|| crate::Error::Malformed("object mode".into()))?;
        let cfg = g
            .object
            .ok_or_else(|| crate::Error::Malformed("object mode".into()))?;
        let shape = g.shape;
        let (k, n) = (shape.prims, shape.vertices);
        let gsi = cfg.gs_instances.max(1);
        if cfg.index_slot >= 16 || cfg.attributes.iter().any(|a| a.slot == cfg.index_slot) {
            return malformed(format!(
                "index buffer slot {} is a vertex buffer slot",
                cfg.index_slot
            ));
        }
        let has_in = io.params.iter().any(|p| p.starts_with("VsIn in "));
        io.struct_text = strip_attributes(&io.struct_text);
        io.params.retain(|p| {
            !(p.starts_with("VsIn in ")
                || p.contains("[[vertex_id]]")
                || p.contains("[[instance_id]]")
                || p.contains("[[base_instance]]"))
        });
        let mut params = vec![
            "object_data VmmPayload &vmm_p [[payload]]".to_string(),
            "mesh_grid_properties vmm_mgp".into(),
            "uint vmm_tg [[threadgroup_position_in_grid]]".into(),
            "uint vmm_lt [[thread_index_in_threadgroup]]".into(),
            format!("constant VmmGsDraw &vmm_d [[buffer({})]]", dg::DRAW_SLOT),
            format!("device const uint *vmm_ib [[buffer({})]]", cfg.index_slot),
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
        st.push_str(&dg::payload_struct(k, n, shape.registers));
        st.push_str(dg::LDW_HELPER);
        st.push_str(&io.struct_text);
        io.struct_text = st;

        let mut pro = String::new();
        let _ = write!(
            pro,
            "uint vmm_k = vmm_lt / {n}u;
    uint vmm_j = vmm_lt - vmm_k * {n}u;
    uint vmm_g = vmm_tg * {k}u + vmm_k;
    uint vmm_total = vmm_d.prims * vmm_d.instances;
    if (vmm_lt == 0u) {{
        uint first = min(vmm_total, vmm_tg * {k}u);
        uint count = min({k}u, vmm_total - first);
        vmm_p.count = count;
        vmm_mgp.set_threadgroups_per_grid(uint3(count * {gsi}u, 1u, 1u));
    }}
    if (vmm_k >= {k}u || vmm_g >= vmm_total) {{
        return;
    }}
    uint vmm_inst = vmm_g / vmm_d.prims;
    uint vmm_prim = vmm_g - vmm_inst * vmm_d.prims;
    {}
    uint vmm_vid = vmm_d.index_size != 0u ? uint(int(vmm_idx) + vmm_d.base_vertex) : vmm_d.start_vertex + vmm_seq;
    uint vmm_iid = vmm_inst;
    uint vmm_bi = 0u;",
            dg::assemble(cfg.topology, "vmm_prim", "vmm_j", "vmm_seq", "vmm_idx", "vmm_dead")
        );
        io.prologue.retain(|l| l != "VsOut out = {};");
        io.prologue.insert(0, pro);
        if has_in {
            io.prologue.push("VsIn in = {};".into());
        }
        self.pull_vertex_inputs(&cfg, io, "vmm_inst")?;
        io.prologue.push("VsOut out = {};".into());
        // the outputs to the payload, one float4 per element row (bits kept)
        let mut ep = Vec::new();
        for (r, row) in g.vs_rows.iter().enumerate() {
            let e = self
                .sh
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
                _ if comp_scalar(e.comp)? == "float" => format!("out.o{}_{}", row.id, row.row),
                _ => format!("as_type<float4>(out.o{}_{})", row.id, row.row),
            };
            ep.push(format!("vmm_p.v[vmm_k][vmm_j][{r}] = {src};"));
        }
        ep.push(
            format!("if (vmm_j == 0u) {{ vmm_p.prim[vmm_k] = vmm_prim; vmm_p.g[vmm_k] = vmm_dead ? {}u : vmm_g; }}", dg::DEAD),
        );
        io.epilogue = ep;
        io.ret_type = "void".into();
        io.return_stmt = "return;".into();
        // the input assembler's vertex description is not used (vertex pulling)
        Ok(())
    }

    /// Vertex pulling for a vertex shader run outside the vertex stage (object function,
    /// tessellation kernel): one prologue block per input fetching `in.a<attribute>` from its
    /// vertex buffer (`vmm_vid`, `vmm_d`, `vmm_vb<slot>` and `inst` in scope).
    pub(super) fn pull_vertex_inputs(
        &mut self,
        cfg: &ObjectConfig,
        io: &mut Io,
        inst: &str,
    ) -> Result<()> {
        for vi in &io.vertex_inputs {
            let a = cfg
                .attributes
                .iter()
                .find(|a| a.attribute == vi.attribute)
                .ok_or_else(|| {
                    crate::Error::Malformed(format!(
                        "input {}{} has no attribute",
                        vi.semantic, vi.semantic_index
                    ))
                })?;
            let e = if a.step == 0 {
                "vmm_vid".to_string()
            } else {
                format!("vmm_d.start_instance + {inst} / {}u", a.step)
            };
            let mut f = String::new();
            let _ = writeln!(f, "{{\n        uint vmm_e = {e};");
            let ty = dg::fetch(a.format, a.slot, a.offset, &mut f).map_err(dxbc_err)?;
            let s = comp_scalar(vi.comp)?;
            let have = ty.trim_end_matches('4');
            let val = if have == s {
                "vmm_val".to_string()
            } else {
                format!("as_type<{s}4>(vmm_val)")
            };
            let lanes = ["x", "xy", "xyz", "xyzw"]
                .get(vi.cols.clamp(1, 4).saturating_sub(1) as usize)
                .copied()
                .unwrap_or("x");
            let _ = write!(
                f,
                "        in.a{} = {}(({val}).{lanes});\n    }}",
                vi.attribute,
                vec_n(s, vi.cols)
            );
            io.prologue.push(f);
        }
        Ok(())
    }

    /// Geometry shader I/O as a mesh function: inputs linked to the payload rows, outputs
    /// to registers `vmm_o`, the emit state, and the mesh writes after the body.
    pub(super) fn gs_mesh_io(&mut self, io: &mut Io) -> Result<()> {
        let mut g = self
            .gsm
            .clone()
            .ok_or_else(|| crate::Error::Malformed("geometry shader without its mode".into()))?;
        let info = g
            .info
            .ok_or_else(|| crate::Error::Malformed("geometry shader state".into()))?;
        let shape = g.shape;
        let sh = self.sh;
        // inputs: per row, the payload register of the vertex shader output with the same
        // semantic (kind, name, index)
        for e in &sh.info.inputs {
            match e.kind {
                sem::ARBITRARY
                | sem::POSITION
                | sem::CLIP_DISTANCE
                | sem::CULL_DISTANCE
                | sem::RT_ARRAY_INDEX
                | sem::VIEWPORT_ARRAY_INDEX => {}
                // read by their own intrinsics
                sem::PRIMITIVE_ID | sem::GS_INSTANCE_ID => continue,
                k => {
                    return unsupported(format!(
                        "geometry shader input system value {k} ({})",
                        e.name
                    ));
                }
            }
            let name = e.name.to_ascii_lowercase();
            let mut regs = Vec::new();
            for r in 0..e.rows {
                let index = e.indices.get(r as usize).copied().unwrap_or(r);
                regs.push(
                    g.vs_rows
                        .iter()
                        .position(|v| {
                            v.kind == e.kind
                                && (e.kind != sem::ARBITRARY || v.name == name)
                                && v.index == index
                        })
                        .map(|p| p as u32),
                );
            }
            g.inputs.insert(e.id, (regs, comp_scalar(e.comp)?));
        }
        // outputs: registers in signature order (stream 0)
        let mf = mesh_fields(
            sh.info.outputs.iter().filter(|e| e.stream == 0),
            info.output_class,
        )?;
        for (id, regs, s) in &mf.regs {
            g.outputs.insert(*id, (regs.clone(), s));
        }
        let nout = mf.nout;
        let so = match &g.so {
            Some((so, origin)) => {
                let outs = &g.outputs;
                let rows = |id: u32, row: u32| {
                    outs.get(&id)
                        .and_then(|(r, _)| r.get(row as usize).copied())
                };
                Some((so_remap(&sh.info.outputs, rows, so)?, *origin))
            }
            None => None,
        };
        let maxv = info.max_vertices;
        let mo = dg::mesh_out(info.output_class, maxv).map_err(dxbc_err)?;
        let (k, n) = (shape.prims, shape.vertices);
        let gsi = info.instances.max(1);
        let mut st = dg::payload_struct(k, n, shape.registers);
        let ptype = mf.structs(&mut st);
        st.push_str(&dg::emit_helper(info.output_class, maxv, nout).map_err(dxbc_err)?);
        if so.is_some() {
            st.push_str(dg::SO_DRAW_STRUCT);
        }
        io.struct_text = st;
        io.params = vec![
            format!(
                "metal::mesh<VmmV, {ptype}, {maxv}, {}, metal::topology::{}> vmm_m",
                mo.maxp, mo.topology
            ),
            "const object_data VmmPayload &vmm_p [[payload]]".into(),
            "uint vmm_tg [[threadgroup_position_in_grid]]".into(),
        ];
        if let Some((so, origin)) = &so {
            io.params.extend(dg::so_params(so, *origin));
        }
        io.prologue = vec![
            format!("uint vmm_k = vmm_tg / {gsi}u;"),
            format!("uint vmm_gsi = vmm_tg - vmm_k * {gsi}u;"),
            format!(
                "if (vmm_k >= vmm_p.count || vmm_p.g[vmm_k] == {}u) {{ vmm_m.set_primitive_count(0u); return; }}",
                dg::DEAD
            ),
            "VmmEmit vmm_e;".into(),
            "vmm_e.nv = 0u; vmm_e.np = 0u; vmm_e.strip = 0u;".into(),
            format!("float4 vmm_o[{nout}] = {{}};"),
        ];
        io.epilogue = match &so {
            Some((so, origin)) => vec![
                so_block(so, mo.vpp, gsi, *origin, "vmm_gsi")?,
                if so.rasterize {
                    mf.finish(mo.vpp, true)
                } else {
                    "vmm_m.set_primitive_count(0u);".into()
                },
            ],
            None => vec![mf.finish(mo.vpp, false)],
        };
        io.ret_type = "void".into();
        io.return_stmt = "return;".into();
        self.gsm = Some(g);
        Ok(())
    }

    /// `loadInput(id, row, col, vertex)` in a geometry shader: the payload register linked
    /// to the input (zeros when the vertex shader does not write it).
    pub(super) fn gs_load_input(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        vertex: ValueId,
        ty: TypeId,
    ) -> Result<String> {
        if col >= 4 {
            return malformed("input column");
        }
        let (n, entry) = {
            let g = self
                .gsm
                .as_ref()
                .ok_or_else(|| crate::Error::Malformed("geometry shader input".into()))?;
            (
                g.shape.vertices,
                g.inputs
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| crate::Error::Malformed(format!("input element {id}")))?,
            )
        };
        let (regs, scalar) = entry;
        let reg = regs
            .get(row as usize)
            .copied()
            .ok_or_else(|| crate::Error::Malformed(format!("input {id} row {row}")))?;
        let t = self.msl_ty(ty)?;
        let Some(reg) = reg else {
            return self.zero(ty);
        };
        let v = if self.is_undef(vertex) {
            "0u".to_string()
        } else {
            match self.const_int(vertex) {
                Some(c) => format!("{}u", (c.max(0) as u64).min(u64::from(n.saturating_sub(1)))),
                None => format!("min(uint({}), {}u)", self.val(vertex)?, n.saturating_sub(1)),
            }
        };
        let raw = format!("vmm_p.v[vmm_k][{v}][{reg}].{}", swz(col)?);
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

    /// `storeOutput(id, row, col, value)` in a geometry shader: the current vertex's
    /// register (bits of integer outputs kept).
    pub(super) fn gs_store_output(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        v: &str,
        vt: TypeId,
    ) -> Result<()> {
        if col >= 4 {
            return malformed("output column");
        }
        let (regs, scalar) = self
            .gsm
            .as_ref()
            .and_then(|g| g.outputs.get(&id).cloned())
            .ok_or_else(|| crate::Error::Malformed(format!("output element {id}")))?;
        let reg = regs
            .get(row as usize)
            .copied()
            .ok_or_else(|| crate::Error::Malformed(format!("output {id} row {row}")))?;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, name: &str, rows: u32, cols: u32, start_row: i32, start_col: i32) -> SigElement {
        SigElement {
            id,
            name: name.into(),
            comp: 9,
            kind: sem::ARBITRARY,
            indices: (0..rows).collect(),
            interp: 0,
            rows,
            cols,
            start_row,
            start_col,
            stream: 0,
        }
    }

    /// Element id -> first translator row, rows consecutive (the signature-order layout).
    fn rows_of(first: &[(u32, u32)]) -> impl Fn(u32, u32) -> Option<u32> + '_ {
        |id, row| first.iter().find(|f| f.0 == id).map(|f| f.1 + row)
    }

    fn layout(entries: &[(u8, u8, u8, u8)]) -> SoLayout {
        SoLayout::new(entries, [0; 4], true).unwrap()
    }

    fn regs(so: &SoLayout) -> Vec<(u8, u8, u8, u8, u32)> {
        so.entries
            .iter()
            .map(|e| (e.register, e.lane, e.count, e.slot, e.offset))
            .collect()
    }

    #[test]
    fn packed_elements_sharing_a_register_land_on_their_rows() {
        let outs = [
            el(0, "SV_Position", 1, 4, 0, 0),
            el(1, "TEXCOORD", 1, 2, 1, 0),
            el(2, "TEXCOORD", 1, 2, 1, 2),
        ];
        let so = layout(&[(1, 2, 2, 0), (1, 0, 2, 0), (0, 0, 4, 1)]);
        let m = so_remap(&outs, rows_of(&[(0, 0), (1, 1), (2, 2)]), &so).unwrap();
        assert_eq!(
            regs(&m),
            [(2, 0, 2, 0, 0), (1, 0, 2, 0, 8), (0, 0, 4, 1, 0)],
            "TEXCOORD1 (r1.zw) is row 2 lane 0, TEXCOORD0 (r1.xy) row 1"
        );
        assert_eq!(m.strides, so.strides);
        let part = layout(&[(1, 3, 1, 0)]);
        assert_eq!(
            regs(&so_remap(&outs, rows_of(&[(0, 0), (1, 1), (2, 2)]), &part).unwrap()),
            [(2, 1, 1, 0, 0)]
        );
        let across = layout(&[(1, 1, 2, 0)]);
        assert!(
            so_remap(&outs, rows_of(&[(0, 0), (1, 1), (2, 2)]), &across).is_err(),
            "r1.yz spans two elements"
        );
    }

    #[test]
    fn multi_row_elements_and_gaps() {
        let outs = [el(0, "M", 3, 4, 2, 0), el(1, "N", 1, 1, 0, 3)];
        let rows = rows_of(&[(0, 4), (1, 1)]);
        let so = layout(&[
            (4, 1, 3, 0),
            (dg::SO_GAP, 0, 2, 0),
            (0, 3, 1, 0),
            (2, 0, 4, 0),
        ]);
        let m = so_remap(&outs, rows, &so).unwrap();
        assert_eq!(
            regs(&m),
            [
                (6, 1, 3, 0, 0),
                (dg::SO_GAP, 0, 2, 0, 12),
                (1, 0, 1, 0, 20),
                (4, 0, 4, 0, 24)
            ]
        );
        assert!(
            so_remap(&outs, rows_of(&[(0, 4), (1, 1)]), &layout(&[(5, 0, 1, 0)])).is_err(),
            "r5 is past M"
        );
        assert!(
            so_remap(&outs, rows_of(&[(0, 4), (1, 1)]), &layout(&[(0, 0, 1, 0)])).is_err(),
            "r0.x is no element"
        );
    }

    #[test]
    fn unpacked_and_other_stream_elements_are_refused() {
        let mut other = el(1, "T", 1, 4, 0, 0);
        other.stream = 1;
        let outs = [el(0, "SV_PrimitiveID", 1, 1, -1, -1), other];
        for so in [layout(&[(0, 0, 1, 0)]), layout(&[(0, 0, 4, 0)])] {
            let e = so_remap(&outs, |_, r| Some(r), &so).unwrap_err();
            assert!(matches!(e, crate::Error::Unsupported(_)), "{e}");
        }
        let gap = layout(&[(dg::SO_GAP, 0, 4, 0)]);
        assert_eq!(so_remap(&outs, |_, r| Some(r), &gap).unwrap(), gap);
    }
    /// [`fixed_walk`] (triangles, maxvertexcount 3) over an entry of `blocks`, in a module of
    /// `dx.op.emitStream` (value 0), the i32 constants 97 (EmitStream), 0, 1 and -1 (values 1-4)
    /// and an i32 undef (5). Binop and Cmp results are the body's values from 6 on, in order.
    fn walk(blocks: Vec<Vec<crate::ir::Op>>) -> Option<u32> {
        use crate::ir::{
            BasicBlock, Body, Const, Function, Inst, Module, Op, Type, Value, ValueKind,
        };
        let mut m = Module::default();
        m.types = vec![Type::Void, Type::Int(32), Type::Int(1)];
        let c = |k| Value {
            ty: 1,
            kind: ValueKind::Const(k),
        };
        m.values = vec![
            Value {
                ty: 0,
                kind: ValueKind::Function(0),
            },
            c(Const::Int(97)),
            c(Const::Int(0)),
            c(Const::Int(1)),
            c(Const::Int(-1)),
            c(Const::Undef),
        ];
        let mut values = Vec::new();
        let mut bbs = Vec::new();
        for (bi, ops) in blocks.into_iter().enumerate() {
            let mut insts = Vec::new();
            for (ii, op) in ops.into_iter().enumerate() {
                let ty = match op {
                    Op::Binop { .. } => 1,
                    Op::Cmp { .. } => 2,
                    _ => 0,
                };
                let result = (ty != 0).then(|| {
                    values.push(Value {
                        ty,
                        kind: ValueKind::Inst(bi as u32, ii as u32),
                    });
                    5 + values.len() as u32
                });
                insts.push(Inst { result, ty, op });
            }
            bbs.push(BasicBlock { insts });
        }
        let body = Body {
            blocks: bbs,
            values,
        };
        m.functions = vec![Function {
            name: "dx.op.emitStream".into(),
            ty: 0,
            is_proto: true,
            value: 0,
            body: None,
        }];
        fixed_walk(&m, &body, 3, 3)
    }

    /// One triangle (three EmitStream on stream 0), then return.
    fn triangle() -> Vec<crate::ir::Op> {
        use crate::ir::Op;
        let emit = || Op::Call {
            callee: 0,
            args: vec![1, 2],
        };
        vec![emit(), emit(), emit(), Op::Ret(None)]
    }

    /// A switch case value and the folded condition are both sign-extended from the
    /// type's width, so an i32 -1 case matches -1 folded (0 - 1) and the constant -1.
    #[test]
    fn switch_cases_match_folded_negative_values() {
        use crate::ir::{BinOp, Op};
        let switch = |cond| Op::Switch {
            cond,
            default: 2,
            cases: vec![(-1, 1)],
        };
        let sub = Op::Binop {
            op: BinOp::Sub,
            l: 2,
            r: 3,
            flags: 0,
        };
        assert_eq!(
            walk(vec![vec![sub, switch(6)], triangle(), vec![Op::Ret(None)]]),
            Some(1)
        );
        assert_eq!(
            walk(vec![vec![switch(4)], triangle(), vec![Op::Ret(None)]]),
            Some(1)
        );
        assert_eq!(
            walk(vec![vec![switch(3)], triangle(), vec![Op::Ret(None)]]),
            Some(0)
        );
    }

    /// Undef is never folded: a branch or switch on it, or on a compare of it, is
    /// not a fixed output.
    #[test]
    fn undef_is_never_folded() {
        use crate::ir::{Op, Pred};
        let cmp = Op::Cmp {
            pred: Pred(Pred::ICMP_EQ),
            l: 5,
            r: 5,
        };
        let br = Op::CondBr {
            cond: 6,
            t: 1,
            f: 1,
        };
        assert_eq!(walk(vec![vec![cmp, br], triangle()]), None);
        let switch = Op::Switch {
            cond: 5,
            default: 1,
            cases: vec![(0, 1)],
        };
        assert_eq!(walk(vec![vec![switch], triangle()]), None);
        assert_eq!(walk(vec![triangle()]), Some(1));
    }
}
