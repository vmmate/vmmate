use super::*;

fn sem_name(e: &SigElement) -> String {
    let n: String = e
        .semantic
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{n}{}", e.semantic_index)
}

fn comp_ty(ct: u32) -> &'static str {
    match ct {
        1 => "uint4",
        2 => "int4",
        _ => "float4",
    }
}

/// D3D_NAME values (signature system values).
mod sv {
    pub const POSITION: u32 = 1;
    pub const CLIP_DISTANCE: u32 = 2;
    pub const RENDER_TARGET_ARRAY_INDEX: u32 = 4;
    pub const VIEWPORT_ARRAY_INDEX: u32 = 5;
    pub const VERTEX_ID: u32 = 6;
    pub const PRIMITIVE_ID: u32 = 7;
    pub const INSTANCE_ID: u32 = 8;
    pub const IS_FRONT_FACE: u32 = 9;
    pub const SAMPLE_INDEX: u32 = 10;
    pub const TARGET: u32 = 64;
    pub const DEPTH: u32 = 65;
    pub const COVERAGE: u32 = 66;
    pub const DEPTH_GREATER_EQUAL: u32 = 67;
    pub const DEPTH_LESS_EQUAL: u32 = 68;
    pub const STENCIL_REF: u32 = 69;
}

/// How the stage's signatures map onto the Metal entry point: stage-in struct fields,
/// entry parameters (system values), the copies into `v[]`, the stage-out struct and
/// the copies out of `o[]` / the scalar outputs `o_s` (x depth, y coverage mask,
/// z stencil reference; float-typed bit patterns like every DXBC register).
#[derive(Default)]
pub(super) struct Io {
    in_fields: Vec<String>,
    pub(super) params: Vec<String>,
    copies: Vec<String>,
    pub out_fields: Vec<String>,
    finish: Vec<String>,
    pub inputs: Vec<VertexInput>,
    /// The vertex shader writes SV_RenderTargetArrayIndex (layered rendering).
    pub layer: bool,
    /// The pixel shader writes SV_Depth / SV_DepthGreaterEqual / SV_DepthLessEqual.
    pub writes_depth: bool,
}

/// The lane a scalar system value occupies (first set bit of its mask).
fn first_lane(mask: u8) -> char {
    lane(mask.trailing_zeros().min(3) as u8)
}

pub(super) fn plan_io(g: &Gen<'_>) -> Result<Io> {
    // a domain shader's outputs are a vertex function's (post-tessellation); its inputs
    // are control points and patch constants in buffers (tess.rs), not stage inputs
    let ds = g.kind == ShaderKind::Domain;
    let vs = g.kind == ShaderKind::Vertex || ds;
    let mut io = Io::default();
    for e in g.ins_sig.iter().filter(|_| !ds) {
        let (r, m, name) = (e.register, mask_str(e.mask), sem_name(e));
        let ty = comp_ty(e.component_type);
        let as_f4 = |field: &str, ty: &str| {
            if ty == "float4" {
                field.to_string()
            } else {
                format!("as_type<float4>({field})")
            }
        };
        // a scalar system value delivered as an entry parameter
        let scalar = |io: &mut Io, ty: &str, attr: &str| {
            let p = format!("vmm_sv{r}_{}", first_lane(e.mask));
            io.params.push(format!("{ty} {p} [[{attr}]]"));
            io.copies.push(format!(
                "v[{r}].{} = as_type<float>({p});",
                first_lane(e.mask)
            ));
        };
        if vs {
            match e.system_value {
                0 => {
                    let attribute = io.inputs.len() as u32;
                    if attribute >= MAX_VERTEX_ATTRIBUTES {
                        return unsupported(format!(
                            "more than {MAX_VERTEX_ATTRIBUTES} vertex inputs (Metal's attribute limit)"
                        ));
                    }
                    io.inputs.push(VertexInput {
                        semantic: e.semantic.clone(),
                        semantic_index: e.semantic_index,
                        register: r,
                        attribute,
                        mask: e.mask,
                        used: e.rw_mask,
                        component: match e.component_type {
                            1 => ComponentType::Uint,
                            2 => ComponentType::Sint,
                            0 | 3 => ComponentType::Float,
                            t => {
                                return unsupported(format!(
                                    "vertex input {} component type {t}",
                                    e.semantic
                                ));
                            }
                        },
                    });
                    let f = format!("in{r}_{name}");
                    // Declared as the layout feeds it when that differs (the register
                    // keeps the bits; the shader's own ops read them as it declared).
                    let ty = match g.opts.input_types.get(attribute as usize) {
                        Some(Some(ComponentType::Uint)) => "uint4",
                        Some(Some(ComponentType::Sint)) => "int4",
                        Some(Some(ComponentType::Float)) => "float4",
                        _ => ty,
                    };
                    io.in_fields
                        .push(format!("{ty} {f} [[attribute({attribute})]];"));
                    io.copies.push(format!(
                        "v[{r}].{m} = ({}).{m};",
                        as_f4(&format!("in.{f}"), ty)
                    ));
                }
                // D3D SV_VertexID is the raw index (indexed draws, BaseVertexLocation
                // not added) or a 0-based counter (StartVertexLocation not added);
                // SV_InstanceID never includes StartInstanceLocation. Metal's ids
                // include the base, so subtract it.
                sv::VERTEX_ID | sv::INSTANCE_ID => {
                    let (id, base) = if e.system_value == sv::VERTEX_ID {
                        ("vertex_id", "base_vertex")
                    } else {
                        ("instance_id", "base_instance")
                    };
                    let l = first_lane(e.mask);
                    io.params.push(format!("uint vmm_{id} [[{id}]]"));
                    io.params.push(format!("uint vmm_{base} [[{base}]]"));
                    io.copies.push(format!(
                        "v[{r}].{l} = as_type<float>(vmm_{id} - vmm_{base});"
                    ));
                }
                other => {
                    return unsupported(format!(
                        "vertex shader input system value {other} ({})",
                        e.semantic
                    ));
                }
            }
            continue;
        }
        match e.system_value {
            // Direct3D 9 point sprites: texture coordinates replaced by the point's
            // (VMMate's D3D9 names them so; Metal's [[point_coord]], origin top left).
            0 if e.semantic.eq_ignore_ascii_case("VMM_POINTCOORD") => {
                if !io.params.iter().any(|p| p.ends_with("[[point_coord]]")) {
                    io.params
                        .push("float2 vmm_point_coord [[point_coord]]".into());
                }
                io.copies.push(format!(
                    "v[{r}].{m} = float4(vmm_point_coord, 0.0, 1.0).{m};"
                ));
            }
            0 => {
                let f = format!("in{r}_{name}");
                let q = g.res.interp.get(&r).copied().unwrap_or("");
                io.in_fields.push(format!("{ty} {f} [[user({name})]]{q};"));
                io.copies.push(format!(
                    "v[{r}].{m} = ({}).{m};",
                    as_f4(&format!("in.{f}"), ty)
                ));
            }
            sv::POSITION => {
                // Metal's [[position]].w is 1/w; D3D's SV_Position.w is w.
                let p = format!("vmm_pos{r}");
                io.params.push(format!("float4 {p} [[position]]"));
                io.copies
                    .push(format!("v[{r}].{m} = float4({p}.xyz, 1.0 / {p}.w).{m};"));
            }
            sv::IS_FRONT_FACE => {
                let p = format!("vmm_ff{r}");
                io.params.push(format!("bool {p} [[front_facing]]"));
                io.copies.push(format!(
                    "v[{r}].{} = as_type<float>({p} ? 0xffffffffu : 0u);",
                    first_lane(e.mask)
                ));
            }
            sv::SAMPLE_INDEX => scalar(&mut io, "uint", "sample_id"),
            sv::PRIMITIVE_ID => scalar(&mut io, "uint", "primitive_id"),
            sv::RENDER_TARGET_ARRAY_INDEX => scalar(&mut io, "uint", "render_target_array_index"),
            sv::VIEWPORT_ARRAY_INDEX => scalar(&mut io, "uint", "viewport_array_index"),
            other => {
                return unsupported(format!(
                    "pixel shader input system value {other} ({})",
                    e.semantic
                ));
            }
        }
    }
    let mut clip = Vec::new();
    let mut coverage = false;
    for e in g.outs_sig {
        let (r, name) = (e.register, sem_name(e));
        let ty = comp_ty(e.component_type);
        let from_o = |ty: &str| {
            if ty == "float4" {
                format!("o[{r}]")
            } else {
                format!("as_type<{ty}>(o[{r}])")
            }
        };
        let scalar_out = |io: &mut Io, attr: &str| {
            let f = format!("out{r}_{name}");
            io.out_fields.push(format!("uint {f} [[{attr}]];"));
            io.finish.push(format!(
                "out.{f} = as_type<uint>(o[{r}].{});",
                first_lane(e.mask)
            ));
        };
        let f = format!("out{r}_{name}");
        // SM4/5 pixel shader outputs carry no system value in the signature (only SM6
        // does): identify them by name (SV_Target, SV_Depth, ...).
        let sysval = if vs || e.system_value != 0 {
            e.system_value
        } else {
            match e.semantic.to_ascii_lowercase().as_str() {
                "sv_target" => sv::TARGET,
                "sv_depth" => sv::DEPTH,
                "sv_coverage" => sv::COVERAGE,
                "sv_depthgreaterequal" => sv::DEPTH_GREATER_EQUAL,
                "sv_depthlessequal" => sv::DEPTH_LESS_EQUAL,
                "sv_stencilref" => sv::STENCIL_REF,
                _ => 0,
            }
        };
        match (vs, sysval) {
            (true, 0) => {
                io.out_fields.push(format!("{ty} {f} [[user({name})]];"));
                io.finish.push(format!("out.{f} = {};", from_o(ty)));
            }
            (true, sv::POSITION) => {
                io.out_fields
                    .push(format!("float4 {f} [[position, invariant]];"));
                io.finish.push(format!("out.{f} = o[{r}];"));
                if g.opts.z_bias {
                    // D3D biases after clipping and clamps to the depth range: a vertex
                    // inside the depth range stays inside it
                    io.finish.push(format!(
                        "{{ float z0 = out.{f}.z, w = out.{f}.w, zb = z0 + vmm_zbias * w; out.{f}.z = (z0 >= 0.0 && z0 <= w) ? clamp(zb, 0.0, w) : zb; }}"
                    ));
                    io.params.push(format!(
                        "constant float &vmm_zbias [[buffer({})]]",
                        if g.root.is_some() {
                            super::bindidx::ROOT_AUX
                        } else {
                            super::ZBIAS_SLOT
                        }
                    ));
                }
                // D3D point lists rasterize 1-pixel points; Metal leaves the size
                // undefined unless the vertex function writes it (the point variant).
                if g.opts.point_size {
                    // a vertex output named PSIZE (Direct3D 9's point size) sets it
                    let psize = g
                        .outs_sig
                        .iter()
                        .find(|p| p.system_value == 0 && p.semantic.eq_ignore_ascii_case("PSIZE"));
                    io.out_fields
                        .push("float vmm_point_size [[point_size]];".into());
                    io.finish.push(match psize {
                        Some(p) => format!(
                            "out.vmm_point_size = max(o[{}].{}, 1.0);",
                            p.register,
                            first_lane(p.mask)
                        ),
                        None => "out.vmm_point_size = 1.0;".into(),
                    });
                }
            }
            (true, sv::CLIP_DISTANCE) => {
                for i in 0..4u8 {
                    if e.mask & (1 << i) != 0 {
                        clip.push(format!("o[{r}].{}", lane(i)));
                    }
                }
            }
            (true, sv::RENDER_TARGET_ARRAY_INDEX) => {
                scalar_out(&mut io, "render_target_array_index");
                io.layer = true;
            }
            (true, sv::VIEWPORT_ARRAY_INDEX) => scalar_out(&mut io, "viewport_array_index"),
            (false, sv::TARGET) => {
                io.out_fields
                    .push(match (g.opts.dual_source, e.semantic_index) {
                        (true, i @ (0 | 1)) => format!("{ty} {f} [[color(0), index({i})]];"),
                        (_, i) => format!("{ty} {f} [[color({i})]];"),
                    });
                io.finish.push(format!("out.{f} = {};", from_o(ty)));
                let second_source = g.opts.dual_source && e.semantic_index == 1;
                if !second_source
                    && e.semantic_index < 8
                    && g.opts.alpha_to_red & (1 << e.semantic_index) != 0
                {
                    io.finish.push(format!("out.{f}.x = out.{f}.w;"));
                }
            }
            (false, sv::DEPTH | sv::DEPTH_GREATER_EQUAL | sv::DEPTH_LESS_EQUAL) => {
                io.writes_depth = true;
                if !g.opts.drop_depth {
                    let kind = match sysval {
                        sv::DEPTH => "any",
                        sv::DEPTH_GREATER_EQUAL => "greater",
                        _ => "less",
                    };
                    io.out_fields
                        .push(format!("float depth [[depth({kind})]];"));
                    io.finish.push("out.depth = o_s.x;".into());
                }
            }
            (false, sv::COVERAGE) => {
                io.out_fields.push("uint mask [[sample_mask]];".into());
                io.finish.push(match g.opts.sample_mask {
                    None => "out.mask = as_type<uint>(o_s.y);".into(),
                    Some(m) => format!("out.mask = as_type<uint>(o_s.y) & {m:#x}u;"),
                });
                coverage = true;
            }
            (false, sv::STENCIL_REF) => {
                io.out_fields.push("uint stencil [[stencil]];".into());
                io.finish.push("out.stencil = as_type<uint>(o_s.z);".into());
            }
            (_, other) => {
                return unsupported(format!(
                    "{} shader output system value {other} ({})",
                    if vs { "vertex" } else { "pixel" },
                    e.semantic
                ));
            }
        }
    }
    if let (false, false, Some(m)) = (vs, coverage, g.opts.sample_mask) {
        io.out_fields
            .push("uint vmm_sample_mask [[sample_mask]];".into());
        io.finish.push(format!("out.vmm_sample_mask = {m:#x}u;"));
    }
    if !clip.is_empty() {
        io.out_fields
            .push(format!("float clip [[clip_distance]] [{}];", clip.len()));
        for (i, c) in clip.iter().enumerate() {
            io.finish.push(format!("out.clip[{i}] = {c};"));
        }
    }
    Ok(io)
}

pub(super) fn assemble(g: &Gen<'_>, io: &Io, body: &str) -> String {
    let mut s = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    let (nin, nout) = (g.nin, g.nout);
    if !g.res.icb.is_empty() {
        let vals: Vec<String> = g
            .res
            .icb
            .chunks(4)
            .map(|c| {
                let w = |i: usize| c.get(i).copied().unwrap_or(0);
                format!(
                    "uint4({:#x}u, {:#x}u, {:#x}u, {:#x}u)",
                    w(0),
                    w(1),
                    w(2),
                    w(3)
                )
            })
            .collect();
        let _ = writeln!(
            s,
            "constant uint4 icb[{}] = {{ {} }};\n",
            vals.len(),
            vals.join(", ")
        );
    }
    // An empty stage_in struct would demand a vertex descriptor for nothing: omit it.
    if !io.in_fields.is_empty() {
        let _ = writeln!(s, "struct StageIn {{");
        for f in &io.in_fields {
            let _ = writeln!(s, "    {f}");
        }
        let _ = writeln!(s, "}};\n");
    }
    // Without outputs the entry returns void (finish() is not emitted).
    let ret_ty = if io.out_fields.is_empty() {
        "void"
    } else {
        let _ = writeln!(s, "struct StageOut {{");
        for f in &io.out_fields {
            let _ = writeln!(s, "    {f}");
        }
        let _ = writeln!(s, "}};\n");
        let zb = if g.opts.z_bias {
            ", float vmm_zbias"
        } else {
            ""
        };
        let _ = writeln!(
            s,
            "static inline StageOut finish(thread float4 *o, float4 o_s{zb}) {{\n    StageOut out;"
        );
        for f in &io.finish {
            let _ = writeln!(s, "    {f}");
        }
        let _ = writeln!(s, "    return out;\n}}\n");
        "StageOut"
    };
    let mut params = Vec::new();
    if !io.in_fields.is_empty() {
        params.push("StageIn in [[stage_in]]".to_string());
    }
    let mut rec_fields = Vec::new();
    if let Some(rp) = &g.root_parts {
        // the root binding model: resources are body-top locals (rootbind.rs)
        s.push_str(&rp.types);
        params.extend(rp.params.iter().cloned());
    } else {
        for (n, rows) in &g.res.cbuffers {
            if g.res.cb_ref(*n) {
                let _ = writeln!(
                    s,
                    "struct VmmCb{n} {{\n    float4 v[{}];\n}};\n",
                    rows.max(&1)
                );
                params.push(format!(
                    "constant VmmCb{n} &cb{n} [[buffer({})]]",
                    CBUFFER_SLOT_BASE + n
                ));
            } else {
                params.push(format!(
                    "constant float4 *cb{n} [[buffer({})]]",
                    CBUFFER_SLOT_BASE + n
                ));
            }
        }
        // Texture record (Options::texture_records): one struct member per declared texture
        // in register order, copied to locals t# at the top of the body.
        let textures = || {
            g.res
                .textures
                .iter()
                .filter(|(n, _)| !g.res.srv_buffers.contains_key(n))
        };
        let records = g.opts.texture_records
            && matches!(g.kind, ShaderKind::Vertex | ShaderKind::Pixel)
            && textures().next().is_some()
            && !g.res.cbuffers.contains_key(&13);
        for (n, slot) in &g.res.srv_buffers {
            params.push(format!("device const uint *t{n} [[buffer({slot})]]"));
        }
        for (n, srv) in textures() {
            // validated by translate()
            let depth = g.res.depth.contains(n);
            let decl = if srv.kind != memory::SrvKind::Typed {
                "texture_buffer<uint>".to_string()
            } else {
                let ty = resource::metal_type(srv.dim, depth).unwrap_or("texture2d");
                let comp = if depth { "float" } else { srv.comp };
                format!("{ty}<{comp}>")
            };
            if records {
                rec_fields.push((decl, *n));
            } else {
                params.push(format!("{decl} t{n} [[texture({n})]]"));
            }
        }
        if records {
            let _ = writeln!(s, "struct VmmTexRec {{");
            for (decl, n) in &rec_fields {
                let _ = writeln!(s, "    {decl} t{n};");
            }
            let _ = writeln!(s, "}};\n");
            params.push(format!(
                "constant VmmTexRec &vmm_tr [[buffer({})]]",
                super::TEXTURE_RECORD_SLOT
            ));
        }
        if g.res.loop_hits {
            s.push_str(super::LOOP_HITS_TYPE);
        }
        for n in g.res.samplers.keys() {
            params.push(format!("sampler s{n} [[sampler({n})]]"));
        }
        let mut sizes = !g.res.srv_buffers.is_empty() || g.res.loop_hits;
        for (n, u) in &g.res.uavs {
            match u {
                memory::UavKind::Typed { dim, comp } => {
                    let ty = memory::uav_texture_type(*dim).unwrap_or("texture2d");
                    let coherent = if g.res.coherent.contains(n) {
                        format!(", {}", super::COHERENT_TEXTURE)
                    } else {
                        String::new()
                    };
                    params.push(format!(
                        "{ty}<{comp}, {}{coherent}> u{n} [[texture({})]]",
                        g.res.uav_access(*n).msl(),
                        UAV_TEXTURE_SLOT_BASE + n
                    ));
                }
                _ => {
                    sizes = true;
                    let coherent = if g.res.coherent.contains(n) {
                        super::COHERENT_BUFFER
                    } else {
                        ""
                    };
                    params.push(format!(
                        "{coherent}device uint *u{n} [[buffer({})]]",
                        UAV_BUFFER_SLOT_BASE + n
                    ));
                }
            }
        }
        for n in &g.res.uav_counters {
            params.push(format!(
                "device atomic_uint *uc{n} [[buffer({})]]",
                memory::UAV_COUNTER_SLOT_BASE + n
            ));
        }
        if sizes {
            params.push(format!(
                "constant uint *vmm_uav_bytes [[buffer({UAV_SIZES_SLOT})]]"
            ));
        }
    }
    params.extend(io.params.iter().cloned());
    let compute = g.kind == ShaderKind::Compute;
    if compute {
        params.extend([
            "uint3 vmm_tid [[thread_position_in_grid]]".to_string(),
            "uint3 vmm_gid [[threadgroup_position_in_grid]]".to_string(),
            "uint3 vmm_ltid [[thread_position_in_threadgroup]]".to_string(),
            "uint vmm_lidx [[thread_index_in_threadgroup]]".to_string(),
        ]);
    }
    let ds_stage = g
        .tess
        .as_ref()
        .map(|t| t.ds_stage.clone())
        .unwrap_or_default();
    let (stage, entry) = match g.kind {
        ShaderKind::Vertex => ("vertex", "vs_main"),
        ShaderKind::Domain => (ds_stage.as_str(), "tess_ds"),
        ShaderKind::Compute => ("kernel", "cs_main"),
        _ if g.res.early_depth => ("[[early_fragment_tests]] fragment", "ps_main"),
        _ => ("fragment", "ps_main"),
    };
    let _ = writeln!(s, "{stage} {ret_ty} {entry}({}) {{", params.join(", "));
    for (decl, n) in &rec_fields {
        let _ = writeln!(s, "    {decl} t{n} = vmm_tr.t{n};");
    }
    for l in g.root_parts.iter().flat_map(|rp| &rp.locals) {
        let _ = writeln!(s, "    {l}");
    }
    for (n, t) in &g.res.tgsm {
        let _ = writeln!(s, "    threadgroup uint g{n}[{}];", t.words.max(1));
    }
    let _ = writeln!(s, "    float4 r[{}] = {{}};", g.res.temps.max(1));
    for (n, size) in &g.res.indexable {
        let _ = writeln!(s, "    float4 x{n}[{}] = {{}};", size.max(&1));
    }
    let _ = writeln!(s, "    float4 v[{nin}] = {{}};");
    let _ = writeln!(s, "    float4 o[{nout}] = {{}};");
    let _ = writeln!(
        s,
        "    float4 o_s = float4(0.0);\n    float4 null_reg = float4(0.0);"
    );
    if g.uses_spin {
        let table = g.res.loop_hits.then_some("vmm_uav_bytes");
        let _ = writeln!(
            s,
            "    {}",
            super::loop_budget_decl(super::loop_budget(), table)
        );
    }
    if g.uses_spin_g {
        let _ = writeln!(
            s,
            "    {}",
            super::loop_budget_group_decl(super::loop_budget())
        );
    }
    for c in &io.copies {
        let _ = writeln!(s, "    {c}");
    }
    s.push_str(body);
    if !g.returned {
        let _ = writeln!(s, "    {}", g.ret);
    }
    s.push_str("}\n");
    s
}
