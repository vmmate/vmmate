//! Shader I/O: signatures -> stage-in / stage-out structs and entry parameters, and the
//! loadInput / storeOutput lowering.
//!
//! Contract (the same as vmmate-dxbc's, so the executor's vertex descriptors and pipeline
//! linking carry over):
//! - vertex inputs: `[[attribute(start_row + row)]]`, one attribute per element row, typed by
//!   the element's component type with the element's column count; the input layout maps
//!   (semantic, index) -> attribute through [`super::VertexInput`];
//! - stage-to-stage values: a 4-component 32-bit field per element row, `[[user(<semantic
//!   lowercase><index>)]]`, so a vertex output and a pixel input with the same semantic link
//!   whatever their packing (DXIL packs per stage);
//! - pixel SV_Position is D3D's: `.w` is clip w (Metal's `[[position]].w` is 1/w);
//! - SV_InstanceID excludes the base instance (`[[instance_id]] - [[base_instance]]`), as in
//!   D3D; SV_VertexID includes the base vertex in both APIs.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::{Gen, Result, VertexInput, malformed, unsupported};
use crate::container::ShaderKind;
use crate::meta::{SigElement, comp, interp, sem};

#[derive(Debug, Clone, Default)]
pub(crate) struct Io {
    pub struct_text: String,
    pub params: Vec<String>,
    pub prologue: Vec<String>,
    pub ret_type: String,
    pub return_stmt: String,
    pub vertex_inputs: Vec<VertexInput>,
    pub early_tests: bool,
    /// The pixel shader writes SV_Depth / SV_DepthGreaterEqual / SV_DepthLessEqual.
    pub writes_depth: bool,
    /// Mesh shaders: code after the body (copy-out of the staged vertices and primitives).
    pub epilogue: Vec<String>,
    /// Mesh shaders: indices per primitive (2 or 3), max vertices, max primitives.
    pub mesh: Option<(u32, u32, u32)>,
    inputs: HashMap<u32, Elem>,
    outputs: HashMap<u32, Elem>,
    /// Mesh primitive outputs (the patch-constant signature slot), staged like vertices.
    prim_outputs: HashMap<u32, Elem>,
}

/// How to reach one signature element: per row, an expression (an lvalue for outputs) and
/// whether it is a vector (component access by swizzle) or a scalar.
#[derive(Debug, Clone)]
struct Elem {
    rows: Vec<(String, bool)>,
    /// MSL scalar type of the storage.
    scalar: &'static str,
    /// Flat clip-distance array: base index into `out.vmm_clip`.
    clip_base: Option<u32>,
    cols: u32,
}

/// MSL scalar type of a signature component type, for storage.
pub(super) fn comp_scalar(c: u32) -> Result<&'static str> {
    Ok(match c {
        comp::F32
        | comp::F16
        | comp::SNORM_F32
        | comp::UNORM_F32
        | comp::SNORM_F16
        | comp::UNORM_F16 => "float",
        comp::I32 | comp::I16 => "int",
        comp::U32 | comp::U16 | comp::I1 => "uint",
        comp::F64 | comp::SNORM_F64 | comp::UNORM_F64 => return unsupported("double I/O"),
        comp::I64 | comp::U64 => return unsupported("64-bit I/O"),
        c => return unsupported(format!("I/O component type {c}")),
    })
}

fn vec_of(s: &str, n: u32) -> String {
    if n <= 1 {
        s.to_string()
    } else {
        format!("{s}{n}")
    }
}

/// The `[[user(...)]]` name of a semantic.
pub(super) fn user_name(e: &SigElement, row: usize) -> String {
    let mut s: String = e
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if s.as_bytes().first().is_none_or(|c| c.is_ascii_digit()) {
        s.insert(0, 's');
    }
    let idx = e.indices.get(row).copied().unwrap_or(row as u32);
    format!("{s}{idx}")
}

fn interp_qual(e: &SigElement, scalar: &str) -> &'static str {
    if scalar != "float" {
        return " [[flat]]";
    }
    match e.interp {
        interp::CONSTANT => " [[flat]]",
        interp::LINEAR_CENTROID => " [[centroid_perspective]]",
        interp::NOPERSPECTIVE => " [[center_no_perspective]]",
        interp::NOPERSPECTIVE_CENTROID => " [[centroid_no_perspective]]",
        interp::LINEAR_SAMPLE => " [[sample_perspective]]",
        interp::NOPERSPECTIVE_SAMPLE => " [[sample_no_perspective]]",
        _ => "",
    }
}

const SWZ: [&str; 4] = ["x", "y", "z", "w"];

impl Gen<'_> {
    pub(super) fn io_setup(&mut self) -> Result<()> {
        let (quad_params, quad_prologue) = self.compute_quads()?;
        let info = &self.sh.info;
        let mut io = Io {
            early_tests: info.flags & crate::meta::flags::EARLY_DEPTH_STENCIL != 0,
            params: quad_params,
            prologue: quad_prologue,
            ..Io::default()
        };
        match self.kind {
            ShaderKind::Vertex | ShaderKind::Domain => {
                let mut fields = String::new();
                // (domain shader inputs are control points read from buffers: tess.rs)
                let vertex_inputs: &[crate::meta::SigElement] = if self.kind == ShaderKind::Domain {
                    &[]
                } else {
                    &info.inputs
                };
                for e in vertex_inputs {
                    match e.kind {
                        sem::ARBITRARY => {
                            let s = comp_scalar(e.comp)?;
                            let mut rows = Vec::new();
                            if e.start_row < 0 {
                                return malformed("vertex input without a register");
                            }
                            for r in 0..e.rows {
                                let a = (e.start_row as u32).saturating_add(r);
                                if a >= 31 {
                                    return unsupported("vertex input attribute >= 31");
                                }
                                let _ = writeln!(
                                    fields,
                                    "    {} a{a} [[attribute({a})]];",
                                    vec_of(s, e.cols)
                                );
                                rows.push((format!("in.a{a}"), e.cols > 1));
                                io.vertex_inputs.push(VertexInput {
                                    semantic: e.name.clone(),
                                    semantic_index: e.indices.get(r as usize).copied().unwrap_or(r),
                                    attribute: a,
                                    comp: e.comp,
                                    cols: e.cols,
                                });
                            }
                            io.inputs.insert(
                                e.id,
                                Elem {
                                    rows,
                                    scalar: s,
                                    clip_base: None,
                                    cols: e.cols,
                                },
                            );
                        }
                        sem::VERTEX_ID => {
                            io.params.push("uint vmm_vid [[vertex_id]]".into());
                            io.inputs.insert(e.id, sys("vmm_vid", "uint"));
                        }
                        sem::INSTANCE_ID => {
                            io.params.push("uint vmm_iid [[instance_id]]".into());
                            io.params.push("uint vmm_bi [[base_instance]]".into());
                            io.inputs.insert(e.id, sys("(vmm_iid - vmm_bi)", "uint"));
                        }
                        k => {
                            return unsupported(format!(
                                "vertex input system value {k} ({})",
                                e.name
                            ));
                        }
                    }
                }
                if !fields.is_empty() {
                    let _ = writeln!(io.struct_text, "struct VsIn {{\n{fields}}};\n");
                    io.params.insert(0, "VsIn in [[stage_in]]".into());
                }
                let mut out = String::new();
                let mut clip = 0u32;
                for e in &info.outputs {
                    let s = comp_scalar(e.comp)?;
                    let mut rows = Vec::new();
                    let mut clip_base = None;
                    match e.kind {
                        sem::ARBITRARY => {
                            for r in 0..e.rows as usize {
                                let f = format!("o{}_{r}", e.id);
                                let _ =
                                    writeln!(out, "    {s}4 {f} [[user({})]];", user_name(e, r));
                                rows.push((format!("out.{f}"), true));
                            }
                        }
                        sem::POSITION => {
                            let _ = writeln!(out, "    float4 vmm_pos [[position, invariant]];");
                            rows.push(("out.vmm_pos".into(), true));
                        }
                        sem::CLIP_DISTANCE | sem::CULL_DISTANCE => {
                            if e.kind == sem::CLIP_DISTANCE {
                                clip_base = Some(clip);
                                clip = clip_size(clip, e.rows, e.cols)?;
                            }
                            // also a user varying, so a pixel shader can read it (Metal has no
                            // clip distance input and no cull distances)
                            for r in 0..e.rows as usize {
                                let f = format!("o{}_{r}", e.id);
                                let _ =
                                    writeln!(out, "    float4 {f} [[user({})]];", user_name(e, r));
                                rows.push((format!("out.{f}"), true));
                            }
                        }
                        sem::RT_ARRAY_INDEX => {
                            let _ =
                                writeln!(out, "    uint vmm_layer [[render_target_array_index]];");
                            rows.push(("out.vmm_layer".into(), false));
                        }
                        sem::VIEWPORT_ARRAY_INDEX => {
                            let _ = writeln!(out, "    uint vmm_vp [[viewport_array_index]];");
                            rows.push(("out.vmm_vp".into(), false));
                        }
                        k => {
                            return unsupported(format!(
                                "vertex output system value {k} ({})",
                                e.name
                            ));
                        }
                    }
                    io.outputs.insert(
                        e.id,
                        Elem {
                            rows,
                            scalar: s,
                            clip_base,
                            cols: e.cols,
                        },
                    );
                }
                if clip > 0 {
                    if clip > 8 {
                        return unsupported("more than 8 clip distances");
                    }
                    let _ = writeln!(out, "    float vmm_clip [[clip_distance]] [{clip}];");
                }
                if !info.outputs.iter().any(|e| e.kind == sem::POSITION) {
                    let _ = writeln!(out, "    float4 vmm_pos [[position, invariant]];");
                }
                let _ = writeln!(io.struct_text, "struct VsOut {{\n{out}}};\n");
                io.ret_type = "VsOut".into();
                io.prologue.push("VsOut out = {};".into());
                io.return_stmt = "return out;".into();
            }
            ShaderKind::Pixel => {
                let mut fields = String::new();
                for e in &info.inputs {
                    let s = comp_scalar(e.comp)?;
                    match e.kind {
                        sem::ARBITRARY | sem::CLIP_DISTANCE | sem::CULL_DISTANCE => {
                            let mut rows = Vec::new();
                            let per_vertex = self.cov.per_vertex.contains(&e.id);
                            if per_vertex && s == "float" && e.interp != interp::CONSTANT {
                                return unsupported(
                                    "GetAttributeAtVertex of an interpolated input",
                                );
                            }
                            for r in 0..e.rows as usize {
                                let f = format!("i{}_{r}", e.id);
                                if per_vertex {
                                    let _ = writeln!(
                                        fields,
                                        "    vertex_value<{s}4> {f} [[user({})]];",
                                        user_name(e, r)
                                    );
                                    rows.push((
                                        format!("in.{f}{}", super::cov::FIRST_VERTEX),
                                        true,
                                    ));
                                    continue;
                                }
                                let _ = writeln!(
                                    fields,
                                    "    {s}4 {f} [[user({})]]{};",
                                    user_name(e, r),
                                    interp_qual(e, s)
                                );
                                rows.push((format!("in.{f}"), true));
                            }
                            io.inputs.insert(
                                e.id,
                                Elem {
                                    rows,
                                    scalar: s,
                                    clip_base: None,
                                    cols: e.cols,
                                },
                            );
                        }
                        sem::POSITION => {
                            io.params.push("float4 vmm_fragpos [[position]]".into());
                            io.prologue.push(
                                "float4 vmm_svpos = float4(vmm_fragpos.xyz, 1.0f / vmm_fragpos.w);"
                                    .into(),
                            );
                            io.inputs.insert(e.id, vecsys("vmm_svpos", "float"));
                        }
                        sem::IS_FRONT_FACE => {
                            io.params.push("bool vmm_ff [[front_facing]]".into());
                            io.inputs.insert(e.id, sys("vmm_ff", "uint"));
                        }
                        sem::SAMPLE_INDEX => {
                            io.params.push("uint vmm_sid [[sample_id]]".into());
                            io.inputs.insert(e.id, sys("vmm_sid", "uint"));
                        }
                        sem::PRIMITIVE_ID => {
                            io.params.push("uint vmm_pid [[primitive_id]]".into());
                            io.inputs.insert(e.id, sys("vmm_pid", "uint"));
                        }
                        sem::RT_ARRAY_INDEX => {
                            io.params
                                .push("uint vmm_layer [[render_target_array_index]]".into());
                            io.inputs.insert(e.id, sys("vmm_layer", "uint"));
                        }
                        sem::VIEWPORT_ARRAY_INDEX => {
                            io.params
                                .push("uint vmm_vpi [[viewport_array_index]]".into());
                            io.inputs.insert(e.id, sys("vmm_vpi", "uint"));
                        }
                        sem::BARYCENTRICS => {
                            // Metal applies perspective correction to the weights only when
                            // the function also reads [[position]] or a perspective input
                            // (mtl12 devlog 024): declare the position whenever they are read
                            let q = match e.interp {
                                interp::NOPERSPECTIVE => "center_no_perspective",
                                interp::NOPERSPECTIVE_CENTROID => "centroid_no_perspective",
                                interp::NOPERSPECTIVE_SAMPLE => "sample_no_perspective",
                                interp::LINEAR_CENTROID => "centroid_perspective",
                                interp::LINEAR_SAMPLE => "sample_perspective",
                                _ => "center_perspective",
                            };
                            io.params
                                .push(format!("float3 vmm_bary [[barycentric_coord, {q}]]"));
                            if !info.inputs.iter().any(|x| x.kind == sem::POSITION) {
                                io.params.push("float4 vmm_bpos [[position]]".into());
                            }
                            io.inputs.insert(e.id, vecsys("vmm_bary", "float"));
                        }
                        sem::COVERAGE | sem::INNER_COVERAGE => {
                            return unsupported("coverage as a signature input");
                        }
                        k => {
                            return unsupported(format!(
                                "pixel input system value {k} ({})",
                                e.name
                            ));
                        }
                    }
                }
                if !fields.is_empty() {
                    let _ = writeln!(io.struct_text, "struct PsIn {{\n{fields}}};\n");
                    io.params.insert(0, "PsIn in [[stage_in]]".into());
                }
                let mut out = String::new();
                let mut alpha_to_red = String::new();
                for e in &info.outputs {
                    let s = comp_scalar(e.comp)?;
                    let mut rows = Vec::new();
                    match e.kind {
                        sem::TARGET => {
                            for r in 0..e.rows as usize {
                                let n = e.indices.get(r).copied().unwrap_or(r as u32);
                                if n >= 8 {
                                    return malformed("render target index >= 8");
                                }
                                let f = format!("o{}_{r}", e.id);
                                let _ = writeln!(out, "    {s}4 {f} [[color({n})]];");
                                if self.opts.alpha_to_red & (1 << n) != 0 {
                                    let _ = write!(alpha_to_red, "out.{f}.x = out.{f}.w; ");
                                }
                                rows.push((format!("out.{f}"), true));
                            }
                        }
                        sem::DEPTH | sem::DEPTH_LESS_EQUAL | sem::DEPTH_GREATER_EQUAL => {
                            let first = !io.writes_depth;
                            io.writes_depth = true;
                            if self.opts.drop_depth {
                                if first {
                                    io.prologue.push("float vmm_depth = 0.0f;".into());
                                }
                                rows.push(("vmm_depth".into(), false));
                            } else {
                                let q = match e.kind {
                                    sem::DEPTH => "any",
                                    sem::DEPTH_LESS_EQUAL => "less",
                                    _ => "greater",
                                };
                                let _ = writeln!(out, "    float vmm_depth [[depth({q})]];");
                                rows.push(("out.vmm_depth".into(), false));
                            }
                        }
                        sem::COVERAGE => {
                            let _ = writeln!(out, "    uint vmm_mask [[sample_mask]];");
                            rows.push(("out.vmm_mask".into(), false));
                        }
                        sem::STENCIL_REF => {
                            let _ = writeln!(out, "    uint vmm_stencil [[stencil]];");
                            rows.push(("out.vmm_stencil".into(), false));
                        }
                        k => {
                            return unsupported(format!(
                                "pixel output system value {k} ({})",
                                e.name
                            ));
                        }
                    }
                    io.outputs.insert(
                        e.id,
                        Elem {
                            rows,
                            scalar: s,
                            clip_base: None,
                            cols: e.cols,
                        },
                    );
                }
                if out.is_empty() {
                    io.ret_type = "void".into();
                    io.return_stmt = "return;".into();
                } else {
                    let _ = writeln!(io.struct_text, "struct PsOut {{\n{out}}};\n");
                    io.ret_type = "PsOut".into();
                    io.prologue.push("PsOut out = {};".into());
                    io.return_stmt = if alpha_to_red.is_empty() {
                        "return out;".into()
                    } else {
                        format!("{{ {alpha_to_red}return out; }}")
                    };
                }
            }
            ShaderKind::Mesh => self.mesh_io(&mut io)?,
            ShaderKind::Geometry => self.gs_mesh_io(&mut io)?,
            _ => {
                io.ret_type = "void".into();
                io.return_stmt = "return;".into();
                // (a quad remap defines vmm_lt in the prologue, cov.rs)
                if self.kind == ShaderKind::Amplification && !self.cov.remap {
                    io.params
                        .push("uint vmm_lt [[thread_index_in_threadgroup]]".into());
                }
                if self.kind == ShaderKind::Amplification {
                    io.params.push("mesh_grid_properties vmm_mgp".into());
                }
            }
        }
        if self.gsm.as_ref().is_some_and(|g| g.object.is_some()) {
            self.object_io(&mut io)?;
        }
        if self.tsm.is_some() {
            self.tess_io(&mut io)?;
        } else if matches!(self.kind, ShaderKind::Hull | ShaderKind::Domain) {
            return unsupported(format!(
                "{:?} shaders outside a tessellated draw",
                self.kind
            ));
        }
        self.io = io;
        Ok(())
    }

    /// Mesh shader I/O. D3D writes vertex and primitive outputs one component at a time;
    /// Metal's mesh object takes whole structs. Outputs are staged in threadgroup arrays (row
    /// fields named as in the Metal structs) and copied out after the body, which ends in a
    /// barrier every thread reaches (returns jump to the end).
    fn mesh_io(&mut self, io: &mut Io) -> Result<()> {
        let info = &self.sh.info;
        let ms = info
            .mesh
            .ok_or_else(|| crate::Error::Malformed("mesh shader without its state".into()))?;
        let (maxv, maxp) = (ms.max_vertices, ms.max_primitives);
        if maxv == 0 || maxv > 256 || maxp == 0 || maxp > 256 {
            return malformed("mesh output limits");
        }
        let (per_prim, topo) = match ms.topology {
            1 => (2, "line"),
            2 => (3, "triangle"),
            t => return unsupported(format!("mesh output topology {t}")),
        };
        let nt: u32 = info.num_threads.iter().product();
        if nt == 0 || nt > 1024 {
            return malformed("mesh threadgroup size");
        }
        let mut vf = String::new(); // the Metal vertex struct
        let mut vs = String::new(); // its staging struct
        let mut vcopy = Vec::new();
        let mut clip = 0u32;
        for e in &info.outputs {
            let sc = comp_scalar(e.comp)?;
            let mut rows = Vec::new();
            let mut clip_base = None;
            match e.kind {
                sem::ARBITRARY | sem::CLIP_DISTANCE | sem::CULL_DISTANCE => {
                    if e.kind == sem::CLIP_DISTANCE {
                        clip_base = Some(clip);
                        clip = clip_size(clip, e.rows, e.cols)?;
                    }
                    for r in 0..e.rows as usize {
                        let f = format!("o{}_{r}", e.id);
                        let _ = writeln!(vf, "    {sc}4 {f} [[user({})]];", user_name(e, r));
                        let _ = writeln!(vs, "    {sc}4 {f};");
                        vcopy.push(f.clone());
                        rows.push((format!("vmm_vs[{{i}}].{f}"), true));
                    }
                }
                sem::POSITION => {
                    let _ = writeln!(vf, "    float4 vmm_pos [[position, invariant]];");
                    let _ = writeln!(vs, "    float4 vmm_pos;");
                    vcopy.push("vmm_pos".into());
                    rows.push(("vmm_vs[{i}].vmm_pos".into(), true));
                }
                k => {
                    return unsupported(format!(
                        "mesh vertex output system value {k} ({})",
                        e.name
                    ));
                }
            }
            io.outputs.insert(
                e.id,
                Elem {
                    rows,
                    scalar: sc,
                    clip_base,
                    cols: e.cols,
                },
            );
        }
        if clip > 0 {
            if clip > 8 {
                return unsupported("more than 8 clip distances");
            }
            let _ = writeln!(vf, "    float vmm_clip [[clip_distance]] [{clip}];");
            let _ = writeln!(vs, "    float vmm_clip[{clip}];");
            for k in 0..clip {
                vcopy.push(format!("vmm_clip[{k}]"));
            }
        }
        if !info.outputs.iter().any(|e| e.kind == sem::POSITION) {
            let _ = writeln!(vf, "    float4 vmm_pos [[position, invariant]];");
        }
        let mut pf = String::new();
        let mut ps = String::new();
        let mut pcopy = Vec::new();
        for e in &info.patch_constants {
            let sc = comp_scalar(e.comp)?;
            let mut rows = Vec::new();
            let (decl, stage, name) = match e.kind {
                sem::ARBITRARY => {
                    for r in 0..e.rows as usize {
                        let f = format!("p{}_{r}", e.id);
                        let _ = writeln!(pf, "    {sc}4 {f} [[user({})]];", user_name(e, r));
                        let _ = writeln!(ps, "    {sc}4 {f};");
                        pcopy.push(f.clone());
                        rows.push((format!("vmm_ps[{{i}}].{f}"), true));
                    }
                    io.prim_outputs.insert(
                        e.id,
                        Elem {
                            rows,
                            scalar: sc,
                            clip_base: None,
                            cols: e.cols,
                        },
                    );
                    continue;
                }
                sem::PRIMITIVE_ID => (
                    "uint vmm_primid [[primitive_id]]",
                    "uint vmm_primid",
                    "vmm_primid",
                ),
                sem::RT_ARRAY_INDEX => (
                    "uint vmm_layer [[render_target_array_index]]",
                    "uint vmm_layer",
                    "vmm_layer",
                ),
                sem::VIEWPORT_ARRAY_INDEX => (
                    "uint vmm_vp [[viewport_array_index]]",
                    "uint vmm_vp",
                    "vmm_vp",
                ),
                sem::CULL_PRIMITIVE => (
                    "bool vmm_culled [[primitive_culled]]",
                    "bool vmm_culled",
                    "vmm_culled",
                ),
                k => {
                    return unsupported(format!(
                        "mesh primitive output system value {k} ({})",
                        e.name
                    ));
                }
            };
            let _ = writeln!(pf, "    {decl};");
            let _ = writeln!(ps, "    {stage};");
            pcopy.push(name.to_string());
            rows.push((format!("vmm_ps[{{i}}].{name}"), false));
            io.prim_outputs.insert(
                e.id,
                Elem {
                    rows,
                    scalar: if name == "vmm_culled" { "bool" } else { "uint" },
                    clip_base: None,
                    cols: 1,
                },
            );
        }
        let _ = writeln!(io.struct_text, "struct MsVtx {{\n{vf}}};\n");
        let _ = writeln!(
            io.struct_text,
            "struct VmmVtxStage {{\n{vs}    uint vmm_unused;\n}};\n"
        );
        let prim_ty = if pf.is_empty() {
            "void".to_string()
        } else {
            let _ = writeln!(io.struct_text, "struct MsPrim {{\n{pf}}};\n");
            let _ = writeln!(io.struct_text, "struct VmmPrimStage {{\n{ps}}};\n");
            "MsPrim".to_string()
        };
        io.params.push(format!(
            "metal::mesh<MsVtx, {prim_ty}, {maxv}, {maxp}, metal::topology::{topo}> vmm_mesh"
        ));
        if !self.cov.remap {
            io.params
                .push("uint vmm_lt [[thread_index_in_threadgroup]]".into());
        }
        io.prologue
            .push(format!("threadgroup VmmVtxStage vmm_vs[{maxv}];"));
        if !pf.is_empty() {
            io.prologue
                .push(format!("threadgroup VmmPrimStage vmm_ps[{maxp}];"));
        }
        io.prologue.push("threadgroup uint vmm_mcount[2];".into());
        io.prologue
            .push("if (vmm_lt == 0u) { vmm_mcount[0] = 0u; vmm_mcount[1] = 0u; }".into());
        io.prologue
            .push("threadgroup_barrier(mem_flags::mem_threadgroup);".into());
        let mut ep = vec!["threadgroup_barrier(mem_flags::mem_threadgroup);".to_string()];
        let mut vassign: String = vcopy
            .iter()
            .map(|f| format!(" v.{f} = vmm_vs[i].{f};"))
            .collect();
        // D24/D16 constant depth bias (the executor's exponent correction, as vmmate-dxbc's
        // vertex functions take it): NDC depth + the float at buffer(MESH_ZBIAS_SLOT), 0 for none
        if info.outputs.iter().any(|e| e.kind == sem::POSITION) {
            io.params.push(format!(
                "constant float &vmm_zbias [[buffer({})]]",
                super::MESH_ZBIAS_SLOT
            ));
            vassign.push_str(" v.vmm_pos.z += vmm_zbias * v.vmm_pos.w;");
        }
        ep.push(format!(
            "for (uint i = vmm_lt; i < vmm_mcount[0]; i += {nt}u) {{ MsVtx v;{vassign} vmm_mesh.set_vertex(i, v); }}"
        ));
        if !pf.is_empty() {
            let passign: String = pcopy
                .iter()
                .map(|f| format!(" p.{f} = vmm_ps[i].{f};"))
                .collect();
            ep.push(format!(
                "for (uint i = vmm_lt; i < vmm_mcount[1]; i += {nt}u) {{ MsPrim p;{passign} vmm_mesh.set_primitive(i, p); }}"
            ));
        }
        ep.push("if (vmm_lt == 0u) { vmm_mesh.set_primitive_count(vmm_mcount[1]); }".into());
        io.epilogue = ep;
        io.mesh = Some((per_prim, maxv, maxp));
        io.ret_type = "void".into();
        io.return_stmt = "return;".into();
        Ok(())
    }

    /// `storeVertexOutput` / `storePrimitiveOutput(id, row, col, value, index)`.
    pub(super) fn store_mesh_output(
        &mut self,
        prim: bool,
        id: u32,
        row: u32,
        col: u32,
        v: &str,
        index: &str,
    ) -> Result<()> {
        let (_, maxv, maxp) = self
            .io
            .mesh
            .ok_or_else(|| crate::Error::Malformed("mesh output outside a mesh shader".into()))?;
        let map = if prim {
            &self.io.prim_outputs
        } else {
            &self.io.outputs
        };
        let e = map
            .get(&id)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("mesh output element {id}")))?;
        if col >= 4 || col >= e.cols.max(1) {
            return malformed("output column");
        }
        let limit = if prim { maxp } else { maxv };
        let i = format!("min(uint({index}), {}u)", limit.saturating_sub(1));
        // the row is checked before it indexes anything (the clip array included)
        let (lv, vector) = e
            .rows
            .get(row as usize)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("output {id} row {row}")))?;
        if let Some(base) = e.clip_base {
            let k = clip_index(base, row, e.cols, col)?;
            self.line(&format!("vmm_vs[{i}].vmm_clip[{k}] = float({v});"));
        }
        let lv = lv.replace("{i}", &i);
        let lv = if vector {
            format!("{lv}.{}", swz(col)?)
        } else {
            lv
        };
        let val = if e.scalar == "bool" {
            format!("({v} != 0)")
        } else {
            format!("{}({v})", e.scalar)
        };
        self.line(&format!("{lv} = {val};"));
        Ok(())
    }

    /// Add an entry parameter once.
    pub(super) fn io_param(&mut self, p: &str) {
        if !self.io.params.iter().any(|x| x == p) {
            self.io.params.push(p.to_string());
        }
    }

    /// `dx.op.loadInput(id, row, col, vertex)`.
    pub(super) fn load_input(
        &mut self,
        id: u32,
        row: u32,
        col: u32,
        ret_ty: crate::ir::TypeId,
    ) -> Result<String> {
        let e = self
            .io
            .inputs
            .get(&id)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("input element {id}")))?;
        let (expr, vector) = e
            .rows
            .get(row as usize)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("input {id} row {row}")))?;
        if col >= 4 {
            return malformed("input column");
        }
        let comp = if vector {
            format!("{expr}.{}", swz(col)?)
        } else {
            expr
        };
        let t = self.msl_ty(ret_ty)?;
        Ok(if t == "bool" {
            format!("({comp} != 0)")
        } else if t == e.scalar {
            comp
        } else {
            format!("{t}({comp})")
        })
    }

    /// `dx.op.storeOutput(id, row, col, value)`.
    pub(super) fn store_output(&mut self, id: u32, row: u32, col: u32, v: &str) -> Result<()> {
        let e = self
            .io
            .outputs
            .get(&id)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("output element {id}")))?;
        if col >= 4 || col >= e.cols.max(1) {
            return malformed("output column");
        }
        // the row is checked before it indexes anything (the clip array included)
        let (lv, vector) = e
            .rows
            .get(row as usize)
            .cloned()
            .ok_or_else(|| crate::Error::Malformed(format!("output {id} row {row}")))?;
        if let Some(base) = e.clip_base {
            let i = clip_index(base, row, e.cols, col)?;
            self.line(&format!("out.vmm_clip[{i}] = float({v});"));
        }
        let lv = if vector {
            format!("{lv}.{}", swz(col)?)
        } else {
            lv
        };
        self.line(&format!("{lv} = {}({v});", e.scalar));
        Ok(())
    }
}

/// The clip-distance array size after an element of `rows` x `cols` (checked: the sizes come
/// from the shader).
pub(super) fn clip_size(clip: u32, rows: u32, cols: u32) -> Result<u32> {
    rows.checked_mul(cols)
        .and_then(|n| clip.checked_add(n))
        .filter(|&n| n <= 32)
        .ok_or_else(|| crate::Error::Malformed("clip distance size".into()))
}

/// The flat clip-distance index of (row, col) of an element at `base` (row and col already
/// checked against the element).
fn clip_index(base: u32, row: u32, cols: u32, col: u32) -> Result<u32> {
    row.checked_mul(cols)
        .and_then(|x| x.checked_add(col))
        .and_then(|x| x.checked_add(base))
        .ok_or_else(|| crate::Error::Malformed("clip distance index".into()))
}

/// The swizzle letter of component `col` (< 4).
pub(super) fn swz(col: u32) -> Result<&'static str> {
    SWZ.get(col as usize)
        .copied()
        .ok_or_else(|| crate::Error::Malformed(format!("component {col}")))
}

fn sys(expr: &str, scalar: &'static str) -> Elem {
    Elem {
        rows: vec![(expr.to_string(), false)],
        scalar,
        clip_base: None,
        cols: 1,
    }
}

fn vecsys(expr: &str, scalar: &'static str) -> Elem {
    Elem {
        rows: vec![(expr.to_string(), true)],
        scalar,
        clip_base: None,
        cols: 4,
    }
}
