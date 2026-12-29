//! Geometry shaders on Metal mesh pipelines (docs/designs/d3d11-geometry-shaders.md).
//!
//! Metal has no geometry stage. A draw with a geometry shader bound becomes one
//! `drawMeshThreadgroups` in the same render pass (no pass split, no memory round trip):
//!
//! - **object function** ([`translate_vs_object`]): the draw's vertex shader. One object
//!   threadgroup assembles `K` input primitives ([`prims_per_object_group`]) with one
//!   thread per primitive vertex: it finds the vertex (topology + index buffer), fetches
//!   its attributes from the vertex buffers itself (vertex pulling, decoded per
//!   MTLVertexFormat), runs the vertex shader and writes its output registers into the
//!   payload. It then launches `K * instances` mesh threadgroups.
//! - **mesh function** ([`translate_gs_mesh`]): the geometry shader, one thread per
//!   (primitive, GS instance). Its inputs are linked to the vertex shader's outputs by
//!   semantic; `emit` / `cut` collect vertices and turn the output strips into lists
//!   (D3D's strip winding and provoking vertex kept); at the end the vertices, indices and
//!   per-primitive values (render target array index, viewport index) go to the mesh.
//! - The pixel shader is the unchanged fragment function: the mesh vertex fields carry the
//!   same `[[user(semantic)]]` names a vertex shader's outputs do.
//!
//! Binding (backend obligations): the object stage gets the vertex shader's constant
//! buffers / textures / samplers at the usual slots, the vertex buffers at buffer(0..15)
//! (byte offset of the binding applied there, strides in [`GsDraw`]), the index buffer at
//! `ObjectConfig::index_slot` (offset 0; the start offset in [`GsDraw`]) and [`GsDraw`] at
//! buffer([`DRAW_SLOT`]); the mesh stage gets the geometry shader's resources at the usual
//! slots. Stream output ([`translate_so_mesh`]) writes stream 0 from the mesh function;
//! other streams are dropped.

use super::*;

/// Object-stage buffer slot of the [`GsDraw`] constants.
pub const DRAW_SLOT: u32 = super::bindidx::GS_DRAW;
/// Metal's payload limit per object threadgroup (bytes).
pub const MAX_PAYLOAD: u32 = 16384;
/// Metal's mesh limits: vertices and primitives one mesh threadgroup may output.
pub const MAX_MESH_VERTICES: u32 = 256;
pub const MAX_MESH_PRIMITIVES: u32 = 512;

/// Stream output (D3D11 SO): mesh-stage buffer slots of the targets (+ slot 0..3), their
/// append counters (+ slot) and the per-draw [`SoDraw`]. Below the geometry shader's
/// constant buffers (`CBUFFER_SLOT_BASE` + n).
pub const SO_TARGET_SLOT: u32 = super::bindidx::SO_TARGET_BASE;
pub const SO_COUNTER_SLOT: u32 = super::bindidx::SO_COUNTER_BASE;
pub const SO_DRAW_SLOT: u32 = super::bindidx::SO_DRAW;
/// Mesh buffer of the stream-output statistics words (fixed and varying output): primitives
/// needed, primitives written (atomic, wrapping; the executor's `so_stats`).
pub const SO_STATS_SLOT: u32 = super::bindidx::SO_STATS;
/// D3D12 stream output ([`translate_so_mesh_origin`], docs/designs/d3d12-streamout.md): mesh
/// buffer of the targets' BufferFilledSize words as they were before the draw (4 words, a
/// snapshot the executor copies on the GPU).
pub const SO_ORIGIN_SLOT: u32 = super::bindidx::SO_ORIGIN;
/// [`SoEntry::register`] of a gap (bytes skipped in the target).
pub const SO_GAP: u8 = 0xff;
/// D3D11_SO_BUFFER_MAX_STRIDE_IN_BYTES (D3D12's too).
pub const SO_MAX_STRIDE: u32 = 2048;
/// D3D11_SO_BUFFER_SLOT_COUNT.
pub const SO_SLOTS: usize = super::bindidx::SO_TARGETS as usize;

/// One stream-output declaration entry, resolved against the output signature: what
/// lands at byte `offset` of each vertex in target `slot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SoEntry {
    /// Output register ([`SO_GAP`]: a gap).
    pub register: u8,
    /// First component (0..3) of the register.
    pub lane: u8,
    /// Components (1..4; a gap: any count of skipped 32-bit words).
    pub count: u8,
    /// Target slot (0..3).
    pub slot: u8,
    /// Byte offset in the slot's vertex.
    pub offset: u32,
}

/// A stream-output declaration (CreateGeometryShaderWithStreamOutput, stream 0).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SoLayout {
    pub entries: Vec<SoEntry>,
    /// Bytes per vertex in each target (the app's strides, or the declaration's size).
    pub strides: [u32; SO_SLOTS],
    /// Stream 0 is also rasterized.
    pub rasterize: bool,
}

impl SoLayout {
    /// From (register, lane, count, slot) entries in declaration order; `strides` 0 =
    /// the slot's declared size.
    pub fn new(
        entries: &[(u8, u8, u8, u8)],
        strides: [u32; SO_SLOTS],
        rasterize: bool,
    ) -> Result<SoLayout> {
        let mut at = [0u32; SO_SLOTS];
        let mut out = Vec::with_capacity(entries.len());
        for &(register, lane, count, slot) in entries {
            let s = slot as usize;
            if s >= SO_SLOTS
                || count == 0
                || (register != SO_GAP
                    && (u32::from(lane) + u32::from(count) > 4
                        || u32::from(register) >= MAX_IO_REGISTERS))
            {
                return Err(TranslateError::Malformed(format!(
                    "stream output entry r{register}.{lane}+{count} slot {slot}"
                )));
            }
            out.push(SoEntry {
                register,
                lane,
                count,
                slot,
                offset: at[s],
            });
            at[s] += 4 * u32::from(count);
        }
        let mut st = [0u32; SO_SLOTS];
        for s in 0..SO_SLOTS {
            st[s] = if strides[s] != 0 { strides[s] } else { at[s] };
            if st[s] < at[s] || st[s] % 4 != 0 || st[s] > SO_MAX_STRIDE {
                return Err(TranslateError::Malformed(format!(
                    "stream output stride {} for {} bytes",
                    st[s], at[s]
                )));
            }
        }
        Ok(SoLayout {
            entries: out,
            strides: st,
            rasterize,
        })
    }

    /// Bytes of one primitive of `vpp` vertices in each target (checked: the strides come from
    /// the ring, which the guest writes).
    pub fn primitive_bytes(&self, vpp: u32) -> Result<[u32; SO_SLOTS]> {
        let mut out = [0u32; SO_SLOTS];
        for (o, &st) in out.iter_mut().zip(&self.strides) {
            *o = vpp.checked_mul(st).ok_or_else(|| {
                TranslateError::Malformed(format!("stream output: {vpp} vertices of {st} bytes"))
            })?;
        }
        Ok(out)
    }

    /// Target slots the declaration writes (a register, not only gaps).
    pub fn slots(&self) -> impl Iterator<Item = u32> + '_ {
        (0..SO_SLOTS as u32).filter(|&b| {
            self.entries
                .iter()
                .any(|e| u32::from(e.slot) == b && e.register != SO_GAP)
        })
    }
}

/// Per-draw stream-output values, at mesh buffer([`SO_DRAW_SLOT`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoDraw {
    /// Fixed mode: byte offset of the draw's first primitive in each target.
    pub base: [u32; SO_SLOTS],
    /// Bytes in each target (0: unbound, nothing written there).
    pub size: [u32; SO_SLOTS],
    /// Fixed mode: primitives the draw writes (the rest overflow).
    pub limit: u32,
    /// Primitives every geometry shader invocation outputs (0: it varies; each
    /// invocation then reserves its place in the targets with their counters).
    pub fixed: u32,
    /// Append mode: the target whose counter reserves the places (slot + 1; 0: no target
    /// bound, nothing written).
    pub lead: u32,
    /// Append mode with several targets bound: `base` holds each target's filled size at
    /// the start of the draw, and a reservation on the lead's counter is a range of
    /// primitive places in every target (written only when it fits all of them, D3D's
    /// BufferFilledSize semantics). With one target its counter is the write position.
    pub multi: u32,
    /// Nonzero: the draw streams but rasterizes nothing (its scissor is empty: D3D streams
    /// before the scissor test).
    pub cull: u32,
}

impl SoDraw {
    pub fn to_bytes(&self) -> [u8; 52] {
        let mut b = [0u8; 52];
        let words = self
            .base
            .iter()
            .chain(&self.size)
            .copied()
            .chain([self.limit, self.fixed, self.lead, self.multi, self.cull]);
        for (i, w) in words.enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        b
    }
}

pub const SO_DRAW_STRUCT: &str = "struct VmmSoDraw {
    uint base[4];
    uint size[4];
    uint limit;
    uint fixed;
    uint lead;
    uint multi;
    uint cull;
};
";

/// Primitives one invocation of the geometry shader outputs on stream 0 when that is
/// the same for every invocation (no emit or cut under control flow; strips counted as
/// lists, capped by maxvertexcount); None when it may vary.
pub fn fixed_primitives(gs: &[u8]) -> Result<Option<u32>> {
    let (c, kind) = container(gs)?;
    if kind != ShaderKind::Geometry {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a geometry shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    let info = info_of(&front)?;
    let maxv = info.max_vertices;
    let (vpp, maxp) = match info.output_class {
        1 => (1, maxv),
        2 => (2, maxv.saturating_sub(1).max(1)),
        _ => (3, maxv.saturating_sub(2).max(1)),
    };
    let (mut depth, mut nv, mut np, mut strip) = (0u32, 0u32, 0u32, 0u32);
    for i in &front.instrs {
        let name = i.op.name;
        match name {
            "if" | "loop" | "switch" => depth += 1,
            "endif" | "endloop" | "endswitch" => depth = depth.saturating_sub(1),
            "retc" | "call" | "callc" | "label" => return Ok(None),
            "ret" if depth > 0 => return Ok(None),
            "ret" => break,
            "emit" | "cut" | "emit_stream" | "cut_stream" | "emitthencut"
            | "emitthencut_stream" => {
                let stream = i
                    .operands
                    .first()
                    .and_then(|o| o.indices.first())
                    .map_or(0, |x| x.imm);
                if stream != 0 {
                    continue;
                }
                if depth > 0 {
                    return Ok(None);
                }
                if name.starts_with("emit") && nv < maxv {
                    nv += 1;
                    if strip + 1 >= vpp && np < maxp {
                        np += 1;
                    }
                    strip += 1;
                }
                if name.contains("cut") {
                    strip = 0;
                }
            }
            _ => {}
        }
    }
    Ok(Some(np))
}

/// The draw's input assembler topology (list / strip / adjacency), which fixes how a
/// primitive's vertices are found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputTopology {
    PointList,
    LineList,
    LineStrip,
    TriangleList,
    TriangleStrip,
    LineListAdj,
    LineStripAdj,
    TriangleListAdj,
}

impl InputTopology {
    /// From D3D11_PRIMITIVE_TOPOLOGY (triangle strips with adjacency: None).
    pub fn from_d3d(t: u32) -> Option<Self> {
        Some(match t {
            1 => Self::PointList,
            2 => Self::LineList,
            3 => Self::LineStrip,
            4 => Self::TriangleList,
            5 => Self::TriangleStrip,
            10 => Self::LineListAdj,
            11 => Self::LineStripAdj,
            12 => Self::TriangleListAdj,
            _ => return None,
        })
    }

    /// Vertices per primitive the geometry shader receives.
    pub fn vertices(self) -> u32 {
        match self {
            Self::PointList => 1,
            Self::LineList | Self::LineStrip => 2,
            Self::TriangleList | Self::TriangleStrip => 3,
            Self::LineListAdj | Self::LineStripAdj => 4,
            Self::TriangleListAdj => 6,
        }
    }

    /// Primitives in a draw of `count` vertices (or indices), per instance.
    pub fn primitives(self, count: u32) -> u32 {
        match self {
            Self::PointList => count,
            Self::LineList => count / 2,
            Self::LineStrip => count.saturating_sub(1),
            Self::TriangleList => count / 3,
            Self::TriangleStrip => count.saturating_sub(2),
            Self::LineListAdj => count / 4,
            Self::LineStripAdj => count.saturating_sub(3),
            Self::TriangleListAdj => count / 6,
        }
    }

    /// MSL expression: position in the draw's vertex sequence of vertex `j` of primitive
    /// `prim`. Odd strip triangles (`par`: the triangle's parity since the strip's start)
    /// are (i, i+2, i+1): winding kept, vertex i leads.
    pub fn sequence(self) -> &'static str {
        match self {
            Self::PointList => "prim",
            Self::LineList => "prim * 2u + j",
            Self::LineStrip => "prim + j",
            Self::TriangleList => "prim * 3u + j",
            Self::TriangleStrip => "prim + (par != 0u && j != 0u ? 3u - j : j)",
            Self::LineListAdj => "prim * 4u + j",
            Self::LineStripAdj => "prim + j",
            Self::TriangleListAdj => "prim * 6u + j",
        }
    }
}

/// `VmmPayload::g` of a primitive the input assembler dropped (a strip cut): its mesh
/// threadgroups output nothing.
pub const DEAD: u32 = u32::MAX;

/// D3D's limit on a geometry shader's maxvertexcount x output scalars.
pub const MAX_GS_OUTPUT_SCALARS: u32 = 1024;

/// Per-draw constants of the object function, at object buffer([`DRAW_SLOT`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GsDraw {
    /// Stride of vertex buffer slot n.
    pub strides: [u32; 16],
    /// Primitives per instance.
    pub prims: u32,
    pub instances: u32,
    /// Non-indexed: the first vertex.
    pub start_vertex: u32,
    pub base_vertex: i32,
    pub start_instance: u32,
    /// 0 = not indexed, else 2 or 4.
    pub index_size: u32,
    /// Byte offset of the draw's first index in the bound index buffer.
    pub index_offset: u32,
    /// Bytes of the index buffer (bound at offset 0): index reads past it return 0.
    pub ib_bytes: u32,
    /// Bytes of vertex buffer slot n from its bound offset: an element that does not lie
    /// wholly inside reads 0 (D3D's robust input assembly; the GPU never reads past it).
    pub vb_bytes: [u32; 16],
    /// Indexed strips: the cut index (0xffff / 0xffffffff by index size; 0 = none). A
    /// primitive holding it is dropped (D3D's strip cut).
    pub restart: u32,
    /// Triangle strips with cuts: the number of cut positions (ascending places in the
    /// draw) at word `cuts_at` of the bound index buffer, which the host then builds as the
    /// draw's indices from offset 0 followed by that table. A triangle takes its winding
    /// parity from the last cut before it (binary search: O(log n) reads per primitive).
    pub cuts: u32,
    pub cuts_at: u32,
}

impl GsDraw {
    pub fn to_bytes(&self) -> [u8; 172] {
        let mut b = [0u8; 172];
        let words = self
            .strides
            .iter()
            .copied()
            .chain([
                self.prims,
                self.instances,
                self.start_vertex,
                self.base_vertex as u32,
                self.start_instance,
                self.index_size,
                self.index_offset,
                self.ib_bytes,
            ])
            .chain(self.vb_bytes.iter().copied())
            .chain([self.restart, self.cuts, self.cuts_at]);
        for (i, w) in words.enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        b
    }
}

/// The MSL declaration of [`GsDraw`].
pub const DRAW_STRUCT: &str = "struct VmmGsDraw {
    uint strides[16];
    uint prims;
    uint instances;
    uint start_vertex;
    int base_vertex;
    uint start_instance;
    uint index_size;
    uint index_offset;
    uint ib_bytes;
    uint vb_bytes[16];
    uint restart;
    uint cuts;
    uint cuts_at;
};

/* index number `seq` of the draw; past the index buffer's end: 0 (D3D's robust fetch) */
static inline uint vmm_index(device const uint *ib, constant VmmGsDraw &d, uint seq) {
    ulong a = ulong(d.index_offset) + ulong(seq) * ulong(d.index_size);
    if ((d.index_size != 4u && d.index_size != 2u) || a + ulong(d.index_size) > ulong(d.ib_bytes)) {
        return 0u;
    }
    uint b = uint(a);
    return d.index_size == 4u ? ib[b >> 2] : uint(((device const ushort *)ib)[b >> 1]);
}
";

/// MSL statements of primitive assembly for the object function's thread (vertex `j` of
/// primitive `prim`, both uint expressions; `vmm_d`, `vmm_ib` in scope): declares `seq`
/// (the vertex's place in the draw), `idx` (its index, = `seq` when not indexed) and
/// `dead` (bool: an indexed strip primitive holding the cut index, which D3D drops; the
/// vertex is then not fetched). Index reads go through `vmm_index` ([`DRAW_STRUCT`]), so
/// none leaves the index buffer. Public for the GPU test of these reads (vmmate-metal) and
/// shared with vmmate-dxil's object functions.
pub fn assemble(
    topology: InputTopology,
    prim: &str,
    j: &str,
    seq: &str,
    idx: &str,
    dead: &str,
) -> String {
    let n = topology.vertices();
    let strip = matches!(
        topology,
        InputTopology::LineStrip | InputTopology::TriangleStrip | InputTopology::LineStripAdj
    );
    let mut s = format!(
        "bool {dead} = false;
    uint {seq};
    {{
        uint vmm_ap = {prim};
        uint vmm_aj = {j};
        {{
        uint prim = vmm_ap;
        uint j = vmm_aj;
        uint par = prim & 1u;
"
    );
    if strip {
        let _ = write!(
            s,
            "        if (vmm_d.restart != 0u && vmm_d.index_size != 0u) {{
            for (uint t = 0u; t < {n}u; t++) {{
                if (vmm_index(vmm_ib, vmm_d, prim + t) == vmm_d.restart) {{
                    {dead} = true;
                }}
            }}
"
        );
        if topology == InputTopology::TriangleStrip {
            // the strip restarts after the last cut: its parity counts from there (the
            // host's ascending table of cut places; at most 32 steps)
            s.push_str(
                "            if (vmm_d.cuts != 0u) {
                uint lo = 0u;
                uint hi = vmm_d.cuts;
                for (uint it = 0u; it < 32u && lo < hi; it++) {
                    uint mid = (lo + hi) >> 1;
                    if (vmm_ib[vmm_d.cuts_at + mid] < prim) {
                        lo = mid + 1u;
                    } else {
                        hi = mid;
                    }
                }
                if (lo != 0u) {
                    par = (prim - vmm_ib[vmm_d.cuts_at + lo - 1u] - 1u) & 1u;
                }
            }
",
            );
        }
        s.push_str(
            "        }
",
        );
    }
    let _ = write!(
        s,
        "        {seq} = {};
        }}
    }}
    uint {idx} = {seq};
    if (vmm_d.index_size != 0u && !{dead}) {{
        {idx} = vmm_index(vmm_ib, vmm_d, {seq});
    }}",
        topology.sequence()
    );
    s
}

/// One vertex shader input the object function fetches itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PullAttribute {
    /// The input's Metal attribute index ([`VertexInput::attribute`]).
    pub attribute: u32,
    /// MTLVertexFormat (raw value) of the layout element.
    pub format: u32,
    /// Vertex buffer slot.
    pub slot: u32,
    /// Byte offset in the element.
    pub offset: u32,
    /// 0 = per vertex, n = per instance, advancing every n instances.
    pub step: u32,
}

/// How the object function finds and fetches the vertices.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectConfig {
    pub topology: InputTopology,
    /// One per vertex shader input (every input must be fed).
    pub attributes: Vec<PullAttribute>,
    /// Buffer slot of the index buffer (a vertex buffer slot the layout does not read).
    pub index_slot: u32,
    /// The geometry shader's instance count (dcl_gs_instances, 1 without).
    pub gs_instances: u32,
}

/// What the executor needs to know about a geometry shader before building a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GsInfo {
    /// Vertices per input primitive (dcl_input_primitive).
    pub input_vertices: u32,
    /// Output primitive: 1 point, 2 line, 3 triangle (dcl_output_topology).
    pub output_class: u32,
    /// dcl_vertices_out.
    pub max_vertices: u32,
    /// dcl_gs_instances (1 without).
    pub instances: u32,
    /// Output registers (stream 0).
    pub outputs: u32,
}

/// Reads a geometry shader's declarations.
pub fn gs_info(bytes: &[u8]) -> Result<GsInfo> {
    let (c, kind) = container(bytes)?;
    if kind != ShaderKind::Geometry {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a geometry shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    info_of(&front)
}

fn info_of(front: &Front) -> Result<GsInfo> {
    let (mut input, mut class, mut maxv, mut inst) = (0, 0, None, 1);
    for i in &front.instrs {
        match i.op.name {
            // D3D10_SB_PRIMITIVE
            "dcl_gs_input_primitive" => {
                input = match i.controls & 0x3f {
                    1 => 1,
                    2 => 2,
                    3 => 3,
                    6 => 4,
                    7 => 6,
                    p => return unsupported(format!("geometry shader input primitive {p}")),
                }
            }
            // D3D10_SB_PRIMITIVE_TOPOLOGY: point list, line strip, triangle strip
            "dcl_gs_output_primitive_topology" => {
                class = match i.controls & 0x3f {
                    1 => 1,
                    3 => 2,
                    5 => 3,
                    t => return unsupported(format!("geometry shader output topology {t}")),
                }
            }
            "dcl_max_output_vertex_count" => maxv = i.raw.first().copied(),
            "dcl_gs_instance_count" => inst = i.raw.first().copied().unwrap_or(1),
            _ => {}
        }
    }
    let max_vertices =
        maxv.ok_or_else(|| TranslateError::Malformed("no dcl_vertices_out".into()))?;
    if input == 0 || class == 0 {
        return Err(TranslateError::Malformed(
            "geometry shader without input primitive or output topology".into(),
        ));
    }
    if max_vertices == 0 || max_vertices > MAX_MESH_VERTICES {
        return unsupported(format!(
            "geometry shader maxvertexcount {max_vertices} (a Metal mesh outputs at most {MAX_MESH_VERTICES})"
        ));
    }
    if !(1..=32).contains(&inst) {
        return Err(TranslateError::Malformed(format!(
            "dcl_gs_instances {inst}"
        )));
    }
    let outputs = front
        .outs_sig
        .iter()
        .filter(|e| e.stream == 0 && e.register < MAX_IO_REGISTERS)
        .map(|e| e.register + 1)
        .max()
        .unwrap_or(1);
    Ok(GsInfo {
        input_vertices: input,
        output_class: class,
        max_vertices,
        instances: inst,
        outputs,
    })
}

pub(super) fn container(bytes: &[u8]) -> Result<(Container<'_>, ShaderKind)> {
    let c = Container::parse(bytes).map_err(|e| TranslateError::Container(e.to_string()))?;
    let prog = c
        .program()
        .ok_or_else(|| TranslateError::Container("no program chunk".into()))?;
    let header = program_header(prog)
        .ok_or_else(|| TranslateError::Container("bad program header".into()))?;
    Ok((c, header.kind))
}

/// Output registers of a vertex shader (what the payload holds per vertex).
fn vs_outputs(vs: &Front) -> u32 {
    vs.outs_sig
        .iter()
        .filter(|e| e.register < MAX_IO_REGISTERS)
        .map(|e| e.register + 1)
        .max()
        .unwrap_or(1)
}

/// Input primitives one object threadgroup assembles: about a SIMD group of vertex
/// threads, within the payload limit.
pub fn prims_per_object_group(vertices: u32, vs_outputs: u32) -> u32 {
    let per_prim = vertices * vs_outputs * 16 + 8;
    (32 / vertices.max(1))
        .min((MAX_PAYLOAD - 16) / per_prim)
        .max(1)
}

/// Payload bytes for `k` primitives of `n` vertices with `nvs` registers each.
pub fn payload_bytes(k: u32, n: u32, nvs: u32) -> u32 {
    (k * n * nvs * 16 + k * 8 + 4).next_multiple_of(16)
}

/// The MSL payload struct of [`payload_bytes`]'s geometry: the vertex shader outputs of `k`
/// primitives of `n` vertices (`nvs` registers each), each primitive's index in its
/// instance and in the draw, and the count of primitives the threadgroup assembled.
pub fn payload_struct(k: u32, n: u32, nvs: u32) -> String {
    format!(
        "struct VmmPayload {{\n    float4 v[{k}][{n}][{nvs}];\n    uint prim[{k}];\n    uint g[{k}];\n    uint count;\n}};\n"
    )
}

/// The pieces both translations share: the payload geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadShape {
    /// Primitives per object threadgroup.
    pub prims: u32,
    /// Vertices per primitive.
    pub vertices: u32,
    /// Vertex shader output registers.
    pub registers: u32,
}

impl PayloadShape {
    pub fn for_draw(vs: &[u8], topology: InputTopology) -> Result<PayloadShape> {
        let (c, kind) = container(vs)?;
        if kind != ShaderKind::Vertex {
            return Err(TranslateError::Malformed(format!(
                "{kind:?} shader is not a vertex shader"
            )));
        }
        let front = Front::parse(&c, kind)?;
        let registers = vs_outputs(&front);
        let vertices = topology.vertices();
        Ok(PayloadShape {
            prims: prims_per_object_group(vertices, registers),
            vertices,
            registers,
        })
    }

    pub fn bytes(&self) -> u32 {
        payload_bytes(self.prims, self.vertices, self.registers)
    }

    /// Threads per object threadgroup.
    pub fn object_threads(&self) -> u32 {
        self.prims * self.vertices
    }
}

/// Resource parameters of a stage function: (entry declaration with its attribute,
/// helper declaration, argument).
pub(super) fn resource_params(g: &Gen<'_>) -> Result<Vec<(String, String, String)>> {
    let mut v = Vec::new();
    let mut push = |decl: String, slot: String, name: String| {
        v.push((
            format!("{decl} {name} [[{slot}]]"),
            format!("{decl} {name}"),
            name,
        ));
    };
    for n in g.res.cbuffers.keys() {
        push(
            "constant float4 *".into(),
            format!("buffer({})", CBUFFER_SLOT_BASE + n),
            format!("cb{n}"),
        );
    }
    for (n, srv) in &g.res.textures {
        let depth = g.res.depth.contains(n);
        if srv.kind != memory::SrvKind::Typed {
            push(
                "texture_buffer<uint>".into(),
                format!("texture({n})"),
                format!("t{n}"),
            );
            continue;
        }
        let ty = resource::metal_type(srv.dim, depth)?;
        let comp = if depth { "float" } else { srv.comp };
        push(
            format!("{ty}<{comp}>"),
            format!("texture({n})"),
            format!("t{n}"),
        );
    }
    for n in g.res.samplers.keys() {
        push("sampler".into(), format!("sampler({n})"), format!("s{n}"));
    }
    if !g.res.uavs.is_empty() {
        return unsupported("UAVs in vertex or geometry shaders run through a geometry shader");
    }
    // `*` belongs to the type: "constant float4 * cb0" is fine MSL.
    Ok(v)
}

/// Local register files of a helper function body.
pub(super) fn locals(g: &Gen<'_>, s: &mut String) {
    let _ = writeln!(s, "    float4 r[{}] = {{}};", g.res.temps.max(1));
    for (n, size) in &g.res.indexable {
        let _ = writeln!(s, "    float4 x{n}[{}] = {{}};", size.max(&1));
    }
    let _ = writeln!(
        s,
        "    float4 o_s = float4(0.0);\n    float4 null_reg = float4(0.0);"
    );
    if g.uses_spin {
        let _ = writeln!(
            s,
            "    {}",
            super::loop_budget_decl(super::loop_budget(), None)
        );
    }
}

pub(super) fn header(g: &Gen<'_>) -> String {
    let mut s = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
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
    s
}

/// (components, bits per component, kind, BGRA order) of a MTLVertexFormat.
/// kind: 'u' uint, 'i' sint, 'n' unorm, 's' snorm, 'h' half, 'f' float.
fn vertex_format(f: u32) -> Option<(u32, u32, char, bool)> {
    Some(match f {
        1..=3 => (f + 1, 8, 'u', false),
        4..=6 => (f - 2, 8, 'i', false),
        7..=9 => (f - 5, 8, 'n', false),
        10..=12 => (f - 8, 8, 's', false),
        13..=15 => (f - 11, 16, 'u', false),
        16..=18 => (f - 14, 16, 'i', false),
        19..=21 => (f - 17, 16, 'n', false),
        22..=24 => (f - 20, 16, 's', false),
        25..=27 => (f - 23, 16, 'h', false),
        28..=31 => (f - 27, 32, 'f', false),
        32..=35 => (f - 31, 32, 'i', false),
        36..=39 => (f - 35, 32, 'u', false),
        42 => (4, 8, 'n', true),
        45 => (1, 8, 'u', false),
        46 => (1, 8, 'i', false),
        47 => (1, 8, 'n', false),
        48 => (1, 8, 's', false),
        49 => (1, 16, 'u', false),
        50 => (1, 16, 'i', false),
        51 => (1, 16, 'n', false),
        52 => (1, 16, 's', false),
        53 => (1, 16, 'h', false),
        _ => return None,
    })
}

/// The object function's unaligned word load from a vertex buffer of `n` bytes (vertex
/// pulling): bytes at or past `n` read 0, so no load leaves the buffer.
pub const LDW_HELPER: &str = "
static inline uint vmm_ldw1(device const uint *b, uint i, uint n) {
    ulong e = ulong(i) * 4ul;
    if (e + 4ul <= ulong(n)) {
        return b[i];
    }
    if (e >= ulong(n)) {
        return 0u;
    }
    device const uchar *c = (device const uchar *)b;
    uint w = 0u;
    for (uint k = 0u; k < n - uint(e); k++) {
        w |= uint(c[uint(e) + k]) << (k * 8u);
    }
    return w;
}

static inline uint vmm_ldw(device const uint *b, uint a, uint n) {
    uint s = (a & 3u) * 8u;
    uint lo = vmm_ldw1(b, a >> 2, n);
    if (s == 0u) {
        return lo;
    }
    return (lo >> s) | (vmm_ldw1(b, (a >> 2) + 1u, n) << (32u - s));
}

";

/// MSL statements fetching attribute `a` (MTLVertexFormat `format`) of element `vmm_e`
/// from `vmm_vb<slot>` (strides in `vmm_d`, [`LDW_HELPER`]) into `vmm_val` (float4 / uint4 /
/// int4 as the format's class): returns the type. Public for the GPU test of these reads
/// (vmmate-metal gs_fetch_bounds) and shared with vmmate-dxil's object functions.
pub fn fetch(format: u32, slot: u32, offset: u32, out: &mut String) -> Result<&'static str> {
    // The element's bytes must lie wholly inside the slot's `vb_bytes` (64-bit address:
    // a huge index or base vertex cannot wrap back into the buffer), else it reads 0.
    let bounds = |out: &mut String, bytes: u32| {
        let _ = writeln!(
            out,
            "        ulong vmm_a64 = ulong(vmm_e) * ulong(vmm_d.strides[{slot}]) + {offset}ul;
        bool vmm_in = vmm_a64 + {bytes}ul <= ulong(vmm_d.vb_bytes[{slot}]);
        uint vmm_a = vmm_in ? uint(vmm_a64) : 0u;
        uint vmm_n = vmm_d.vb_bytes[{slot}];"
        );
    };
    // 10:10:10:2 formats
    if format == 40 || format == 41 {
        bounds(out, 4);
        let _ = writeln!(
            out,
            "        uint vmm_w = vmm_in ? vmm_ldw(vmm_vb{slot}, vmm_a, vmm_n) : 0u;"
        );
        let _ = writeln!(
            out,
            "        uint4 vmm_u = uint4(vmm_w & 0x3ffu, (vmm_w >> 10) & 0x3ffu, (vmm_w >> 20) & 0x3ffu, vmm_w >> 30);"
        );
        if format == 41 {
            let _ = writeln!(
                out,
                "        float4 vmm_val = float4(vmm_u) / float4(1023.0, 1023.0, 1023.0, 3.0);"
            );
        } else {
            let _ = writeln!(
                out,
                "        int4 vmm_s = int4(vmm_u << uint4(22u, 22u, 22u, 30u)) >> int4(22, 22, 22, 30);\n        float4 vmm_val = max(float4(vmm_s) / float4(511.0, 511.0, 511.0, 1.0), -1.0);"
            );
        }
        return Ok("float4");
    }
    let Some((n, bits, kind, bgra)) = vertex_format(format) else {
        return unsupported(format!("vertex format {format} in a geometry shader draw"));
    };
    let words = (n * bits).div_ceil(32);
    bounds(out, (n * bits).div_ceil(8));
    for w in 0..words {
        let _ = writeln!(
            out,
            "        uint vmm_w{w} = vmm_in ? vmm_ldw(vmm_vb{slot}, vmm_a + {}u, vmm_n) : 0u;",
            w * 4
        );
    }
    let comp = |i: u32| -> String {
        let bit = i * bits;
        let (w, sh) = (bit / 32, bit % 32);
        if bits == 32 {
            format!("vmm_w{w}")
        } else {
            format!("((vmm_w{w} >> {sh}u) & {:#x}u)", (1u64 << bits) - 1)
        }
    };
    let sext = |e: String| format!("(int({e} << {}u) >> {})", 32 - bits, 32 - bits);
    let mut cs = Vec::new();
    let ty = match kind {
        'u' => "uint4",
        'i' => "int4",
        _ => "float4",
    };
    for i in 0..4 {
        if i >= n {
            cs.push(match ty {
                "uint4" => if i == 3 { "1u" } else { "0u" }.to_string(),
                "int4" => if i == 3 { "1" } else { "0" }.to_string(),
                _ => if i == 3 { "1.0" } else { "0.0" }.to_string(),
            });
            continue;
        }
        let c = comp(i);
        cs.push(match kind {
            'u' => c,
            'i' if bits == 32 => format!("int({c})"),
            'i' => sext(c),
            'n' => format!("(float({c}) / {:.1})", ((1u64 << bits) - 1) as f64),
            's' => format!(
                "max(float({}) / {:.1}, -1.0)",
                sext(c),
                ((1u64 << (bits - 1)) - 1) as f64
            ),
            'h' => format!("float(as_type<half>(ushort({c})))"),
            _ => format!("as_type<float>({c})"),
        });
    }
    if bgra {
        cs.swap(0, 2);
    }
    let _ = writeln!(out, "        {ty} vmm_val = {ty}({});", cs.join(", "));
    Ok(ty)
}

/// The vertex shader as a Metal object function for a geometry shader draw.
pub fn translate_vs_object(vs: &[u8], cfg: &ObjectConfig) -> Result<Translated> {
    let (c, kind) = container(vs)?;
    if kind != ShaderKind::Vertex {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a vertex shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    let mut g = front.gen_for(Options::default())?;
    // reuse the stage planner for the input list (attribute numbering) and validation
    let io = plan_io(&g)?;
    g.ret = "return;".into();
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    let body = g.take_body();
    let shape = PayloadShape {
        prims: prims_per_object_group(cfg.topology.vertices(), vs_outputs(&front)),
        vertices: cfg.topology.vertices(),
        registers: vs_outputs(&front),
    };
    let (k, n, nvs) = (shape.prims, shape.vertices, shape.registers);
    let params = resource_params(&g)?;
    let mut s = header(&g);
    s.push_str(DRAW_STRUCT);
    s.push_str(&payload_struct(k, n, nvs));
    s.push_str(LDW_HELPER);
    // the vertex shader body as a function: `ret` returns from it
    let helper: Vec<&str> = params.iter().map(|p| p.1.as_str()).collect();
    let _ = writeln!(
        s,
        "static void vmm_vs(thread float4 *v, thread float4 *o{}{}) {{",
        if helper.is_empty() { "" } else { ", " },
        helper.join(", ")
    );
    locals(&g, &mut s);
    s.push_str(&body);
    s.push_str("}\n\n");

    let mut entry = vec![
        "object_data VmmPayload &vmm_p [[payload]]".to_string(),
        "mesh_grid_properties vmm_mgp".into(),
        "uint vmm_tg [[threadgroup_position_in_grid]]".into(),
        "uint vmm_lt [[thread_index_in_threadgroup]]".into(),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const uint *vmm_ib [[buffer({})]]", cfg.index_slot),
    ];
    let mut slots: Vec<u32> = cfg.attributes.iter().map(|a| a.slot).collect();
    slots.sort_unstable();
    slots.dedup();
    if slots.contains(&cfg.index_slot) || cfg.index_slot >= 16 {
        return Err(TranslateError::Malformed(format!(
            "index buffer slot {} is a vertex buffer slot",
            cfg.index_slot
        )));
    }
    for sl in &slots {
        entry.push(format!("device const uint *vmm_vb{sl} [[buffer({sl})]]"));
    }
    entry.extend(params.iter().map(|p| p.0.clone()));
    let _ = writeln!(s, "[[object]] void vs_object({}) {{", entry.join(", "));
    let _ = writeln!(
        s,
        "    uint k = vmm_lt / {n}u;
    uint j = vmm_lt - k * {n}u;
    uint g = vmm_tg * {k}u + k;
    uint total = vmm_d.prims * vmm_d.instances;
    if (k < {k}u && g < total) {{
        uint inst = g / vmm_d.prims;
        uint prim = g - inst * vmm_d.prims;
        {}
        uint vtx = vmm_d.index_size != 0u ? uint(int(idx) + vmm_d.base_vertex) : vmm_d.start_vertex + seq;
        float4 v[{}] = {{}};
        float4 o[{}] = {{}};",
        assemble(cfg.topology, "prim", "j", "seq", "idx", "dead"),
        g.nin,
        g.nout
    );
    // vertex inputs: fetched per layout element
    for input in &io.inputs {
        let a = cfg
            .attributes
            .iter()
            .find(|a| a.attribute == input.attribute)
            .ok_or_else(|| {
                TranslateError::Malformed(format!(
                    "input {}{} has no attribute",
                    input.semantic, input.semantic_index
                ))
            })?;
        let _ = writeln!(s, "        {{");
        let e = if a.step == 0 {
            "vtx".to_string()
        } else {
            format!("vmm_d.start_instance + inst / {}u", a.step)
        };
        let _ = writeln!(s, "        uint vmm_e = {e};");
        let ty = fetch(a.format, a.slot, a.offset, &mut s)?;
        let m = mask_str(input.mask);
        let val = if ty == "float4" {
            "vmm_val".to_string()
        } else {
            "as_type<float4>(vmm_val)".to_string()
        };
        let _ = writeln!(
            s,
            "        v[{}].{m} = ({val}).{m};\n        }}",
            input.register
        );
    }
    // vertex / instance ids (D3D: the raw index, or the 0-based vertex counter; the
    // instance id without StartInstanceLocation)
    for e in g.ins_sig {
        let l = lane(e.mask.trailing_zeros().min(3) as u8);
        match e.system_value {
            6 => {
                let _ = writeln!(
                    s,
                    "        v[{}].{l} = as_type<float>(vmm_d.index_size != 0u ? idx : seq);",
                    e.register
                );
            }
            8 => {
                let _ = writeln!(s, "        v[{}].{l} = as_type<float>(inst);", e.register);
            }
            _ => {}
        }
    }
    let args: Vec<&str> = params.iter().map(|p| p.2.as_str()).collect();
    let _ = writeln!(
        s,
        "        if (!dead) {{
            vmm_vs(v, o{}{});
        }}
        for (uint i = 0u; i < {nvs}u; i++) {{
            vmm_p.v[k][j][i] = o[i];
        }}
        if (j == 0u) {{
            vmm_p.prim[k] = prim;
            vmm_p.g[k] = dead ? {DEAD}u : g;
        }}
    }}
    if (vmm_lt == 0u) {{
        uint first = min(total, vmm_tg * {k}u);
        uint count = min({k}u, total - first);
        vmm_p.count = count;
        vmm_mgp.set_threadgroups_per_grid(uint3(count * {}u, 1u, 1u));
    }}
}}",
        if args.is_empty() { "" } else { ", " },
        args.join(", "),
        cfg.gs_instances.max(1)
    );
    Ok(Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Vertex,
        source: s,
        entry: "vs_object",
        vertex_inputs: Vec::new(),
        inputs: io.inputs,
        resources: shader_resources(&g.res),
        threads_per_group: Some([shape.object_threads(), 1, 1]),
        writes_layer: false,
        color_outputs: 0,
        writes_depth: false,
    })
}

/// The geometry shader as a Metal mesh function fed by [`translate_vs_object`]'s
/// payload (`vs`: the draw's vertex shader, whose outputs the inputs link to).
pub fn translate_gs_mesh(gs: &[u8], vs: &[u8], topology: InputTopology) -> Result<Translated> {
    mesh_function(Some(gs), vs, topology, None)
}

/// A mesh function that also streams its output (D3D11 stream output, [`SoLayout`]):
/// the geometry shader `gs`, or with `None` the vertex shader's own primitives passed
/// through (stream output declared on a vertex shader). Binding: the stream-output
/// targets at mesh buffer([`SO_TARGET_SLOT`] + n), their append counters at
/// buffer([`SO_COUNTER_SLOT`] + n) and [`SoDraw`] at buffer([`SO_DRAW_SLOT`]).
pub fn translate_so_mesh(
    gs: Option<&[u8]>,
    vs: &[u8],
    topology: InputTopology,
    so: &SoLayout,
) -> Result<Translated> {
    mesh_function(gs, vs, topology, Some((so, false)))
}

/// [`translate_so_mesh`] for D3D12 stream-output targets (origin mode): each target's filled
/// size is the app's BufferFilledSize word, bound as the target's counter, and its value before
/// the draw is at buffer([`SO_ORIGIN_SLOT`]) ([`so_writes`]). [`SoDraw::base`] is then 0.
pub fn translate_so_mesh_origin(
    gs: Option<&[u8]>,
    vs: &[u8],
    topology: InputTopology,
    so: &SoLayout,
) -> Result<Translated> {
    mesh_function(gs, vs, topology, Some((so, true)))
}

/// What the mesh function runs: a translated geometry shader, or the pass-through of
/// the vertex shader's primitives.
struct MeshSource {
    header: String,
    params: Vec<(String, String, String)>,
    /// `vmm_gs`'s locals and body.
    body: String,
    nin: u32,
    nout: u32,
    info: GsInfo,
    outs: Vec<SigElement>,
    /// Statements linking the payload (`vmm_p.v[k][j]`) to the inputs `v[j]`.
    link: String,
    resources: ShaderResources,
}

fn gs_source(gs: &[u8], vs: &[u8], shape: &PayloadShape) -> Result<MeshSource> {
    let (c, kind) = container(gs)?;
    if kind != ShaderKind::Geometry {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a geometry shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    let info = info_of(&front)?;
    if shape.vertices != info.input_vertices {
        return unsupported(format!(
            "the draw feeds {} vertices per primitive, the geometry shader takes {}",
            shape.vertices, info.input_vertices
        ));
    }
    let (vc, _) = container(vs)?;
    let vs_out = vc
        .output_signature()
        .map_err(|e| TranslateError::Container(e.to_string()))?;
    let mut g = front.gen_for(Options::default())?;
    g.gs_verts = info.input_vertices;
    g.ret = "return;".into();
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    let code = g.take_body();
    let mut body = String::new();
    locals(&g, &mut body);
    let _ = writeln!(body, "    float4 o[{}] = {{}};", g.nout);
    body.push_str(&code);
    // inputs linked to the vertex shader's outputs by semantic (lane positions follow
    // each signature's own mask)
    let mut link = String::new();
    for e in g.ins_sig {
        if !matches!(e.system_value, 0..=3) {
            continue;
        }
        let Some(src) = vs_out.iter().find(|o| {
            o.semantic.eq_ignore_ascii_case(&e.semantic)
                && o.semantic_index == e.semantic_index
                && o.register < shape.registers
        }) else {
            continue;
        };
        let (gf, vf) = (e.mask.trailing_zeros(), src.mask.trailing_zeros());
        for lane_i in 0..4u32 {
            if e.mask & (1 << lane_i) == 0 {
                continue;
            }
            let from = vf + (lane_i - gf);
            if from > 3 {
                continue;
            }
            let _ = writeln!(
                link,
                "        v[j][{}].{} = vmm_p.v[k][j][{}].{};",
                e.register,
                lane(lane_i as u8),
                src.register,
                lane(from as u8)
            );
        }
    }
    Ok(MeshSource {
        header: header(&g),
        params: resource_params(&g)?,
        body,
        nin: g.nin,
        nout: g.nout,
        info,
        outs: front.outs_sig.clone(),
        link,
        resources: shader_resources(&g.res),
    })
}

/// The vertex shader's primitives unchanged (stream output without a geometry shader).
fn passthrough_source(
    vs: &[u8],
    topology: InputTopology,
    shape: &PayloadShape,
) -> Result<MeshSource> {
    let class = match topology {
        InputTopology::PointList => 1,
        InputTopology::LineList | InputTopology::LineStrip => 2,
        InputTopology::TriangleList | InputTopology::TriangleStrip => 3,
        t => return unsupported(format!("stream output of {t:?} without a geometry shader")),
    };
    let (vc, _) = container(vs)?;
    let outs = vc
        .output_signature()
        .map_err(|e| TranslateError::Container(e.to_string()))?;
    let n = shape.vertices;
    let nvs = shape.registers;
    let body = format!(
        "    for (uint j = 0u; j < {n}u; j++) {{\n        vmm_emit(vmm_e, v[j]);\n    }}\n"
    );
    let link = format!(
        "        for (uint i = 0u; i < {nvs}u; i++) {{\n            v[j][i] = vmm_p.v[k][j][i];\n        }}\n"
    );
    Ok(MeshSource {
        header: String::from("#include <metal_stdlib>\nusing namespace metal;\n\n"),
        params: Vec::new(),
        body,
        nin: nvs,
        nout: nvs,
        info: GsInfo {
            input_vertices: n,
            output_class: class,
            max_vertices: n,
            instances: 1,
            outputs: nvs,
        },
        outs,
        link,
        resources: ShaderResources::default(),
    })
}

/// A geometry shader's output primitive as a Metal mesh: vertices per primitive, the most
/// primitives `max_vertices` strip vertices make, and the mesh topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshOut {
    pub vpp: u32,
    pub maxp: u32,
    pub topology: &'static str,
}

/// [`MeshOut`] of output class `class` (1 point, 2 line, 3 triangle) and `maxv` vertices
/// ([`MAX_MESH_VERTICES`] at most), refused past Metal's mesh limits.
pub fn mesh_out(class: u32, maxv: u32) -> Result<MeshOut> {
    if maxv == 0 || maxv > MAX_MESH_VERTICES {
        return unsupported(format!(
            "geometry shader maxvertexcount {maxv} (a Metal mesh outputs at most {MAX_MESH_VERTICES})"
        ));
    }
    let (vpp, maxp, topology) = match class {
        1 => (1, maxv, "point"),
        2 => (2, maxv.saturating_sub(1).max(1), "line"),
        3 => (3, maxv.saturating_sub(2).max(1), "triangle"),
        c => return unsupported(format!("geometry shader output class {c}")),
    };
    if maxp > MAX_MESH_PRIMITIVES {
        return unsupported(format!("{maxp} output primitives"));
    }
    Ok(MeshOut {
        vpp,
        maxp,
        topology,
    })
}

/// The emit state of one geometry shader invocation (`VmmEmit`) and `vmm_emit(e, o)`,
/// which appends output registers `o[0..nout]` as a vertex and turns the output strip into
/// a list (D3D's strip winding: odd triangles (i, i+2, i+1), the provoking vertex first);
/// a cut is `e.strip = 0u`. Shared with vmmate-dxil's geometry shaders.
pub fn emit_helper(class: u32, maxv: u32, nout: u32) -> Result<String> {
    let MeshOut { vpp, maxp, .. } = mesh_out(class, maxv)?;
    // D3D: maxvertexcount x output scalars <= 1024, and every output register holds at
    // least one scalar, so a valid shader has maxv x nout <= 1024: this bounds the
    // emit state's per-thread memory (16 KiB) whatever the bytecode declares
    if u64::from(maxv) * u64::from(nout) > u64::from(MAX_GS_OUTPUT_SCALARS) {
        return unsupported(format!(
            "geometry shader output {maxv} vertices x {nout} registers (D3D allows {MAX_GS_OUTPUT_SCALARS} scalars)"
        ));
    }
    let mut s = String::new();
    let _ = writeln!(
        s,
        "struct VmmEmit {{
    float4 vtx[{maxv}][{nout}];
    ushort idx[{}];
    uint nv;
    uint np;
    uint strip;
}};
",
        maxp * vpp
    );
    let assemble = match class {
        1 => format!("    if (e.np < {maxp}u) {{ e.idx[e.np] = ushort(n); e.np++; }}"),
        2 => format!(
            "    if (e.strip >= 1u && e.np < {maxp}u) {{
        e.idx[e.np * 2u] = ushort(n - 1u);
        e.idx[e.np * 2u + 1u] = ushort(n);
        e.np++;
    }}"
        ),
        _ => format!(
            "    if (e.strip >= 2u && e.np < {maxp}u) {{
        bool odd = ((e.strip - 2u) & 1u) != 0u;
        e.idx[e.np * 3u] = ushort(n - 2u);
        e.idx[e.np * 3u + 1u] = ushort(odd ? n : n - 1u);
        e.idx[e.np * 3u + 2u] = ushort(odd ? n - 1u : n);
        e.np++;
    }}"
        ),
    };
    let _ = writeln!(
        s,
        "static inline void vmm_emit(thread VmmEmit &e, thread const float4 *o) {{
    if (e.nv >= {maxv}u) {{
        return;
    }}
    uint n = e.nv;
    for (uint i = 0u; i < {nout}u; i++) {{
        e.vtx[n][i] = o[i];
    }}
    e.nv++;
{assemble}
    e.strip++;
}}
"
    );
    Ok(s)
}

/// The end of a mesh function after the invocation's emits: the vertices to `vmm_m` (each
/// `VmmV out` filled by the caller's statements that precede this text, inside the loop it
/// opens: this text starts after them), the indices, the per-primitive values (`pfinish`
/// statements filling `VmmP p` from the leading vertex's registers `o`) and the count. The
/// caller writes `for (uint i = 0u; i < vmm_e.nv; i++) {{ thread float4 *o = vmm_e.vtx[i];
/// VmmV out; ...` before; the function's closing brace is the caller's.
/// `so`: of a stream-output mesh function, whose draw may rasterize nothing ([`SoDraw::cull`]).
pub fn mesh_finish(vpp: u32, pfinish: &[String], so: bool) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "        vmm_m.set_vertex(i, out);
    }}
    for (uint i = 0u; i < vmm_e.np * {vpp}u; i++) {{
        vmm_m.set_index(i, vmm_e.idx[i]);
    }}"
    );
    if !pfinish.is_empty() {
        // per-primitive values come from the primitive's leading (first) vertex
        let _ = writeln!(
            s,
            "    for (uint i = 0u; i < vmm_e.np; i++) {{
        thread float4 *o = vmm_e.vtx[vmm_e.idx[i * {vpp}u]];
        VmmP p;"
        );
        for f in pfinish {
            let _ = writeln!(s, "        {f}");
        }
        let _ = writeln!(s, "        vmm_m.set_primitive(i, p);\n    }}");
    }
    let count = if so {
        "vmm_sod.cull != 0u ? 0u : vmm_e.np"
    } else {
        "vmm_e.np"
    };
    let _ = writeln!(s, "    vmm_m.set_primitive_count({count});");
    s
}

fn mesh_function(
    gs: Option<&[u8]>,
    vs: &[u8],
    topology: InputTopology,
    so: Option<(&SoLayout, bool)>,
) -> Result<Translated> {
    let shape = PayloadShape::for_draw(vs, topology)?;
    let src = match gs {
        Some(gs) => gs_source(gs, vs, &shape)?,
        None => passthrough_source(vs, topology, &shape)?,
    };
    let info = src.info;
    let (k, n, nvs) = (shape.prims, shape.vertices, shape.registers);
    let (nin, nout) = (src.nin, src.nout);
    let maxv = info.max_vertices;
    let MeshOut {
        vpp,
        maxp,
        topology: topo,
    } = mesh_out(info.output_class, maxv)?;
    // D3D: maxvertexcount x output scalars <= 1024, and every output register holds at
    // least one scalar, so a valid shader has maxv x nout <= 1024: this bounds the
    // emit state's per-thread memory (16 KiB) whatever the bytecode declares
    if u64::from(maxv) * u64::from(nout) > u64::from(MAX_GS_OUTPUT_SCALARS) {
        return unsupported(format!(
            "geometry shader output {maxv} vertices x {nout} registers (D3D allows {MAX_GS_OUTPUT_SCALARS} scalars)"
        ));
    }
    let rasterize = so.is_none_or(|(s, _)| s.rasterize);

    // mesh vertex / primitive structs from the stream-0 outputs
    let mut vfields = Vec::new();
    let mut vfinish = Vec::new();
    let mut pfields = Vec::new();
    let mut pfinish = Vec::new();
    let mut clip = Vec::new();
    for e in src.outs.iter().filter(|e| e.stream == 0) {
        let r = e.register;
        let name = io_sem_name(e);
        let ty = match e.component_type {
            1 => "uint4",
            2 => "int4",
            _ => "float4",
        };
        let from_o = if ty == "float4" {
            format!("o[{r}]")
        } else {
            format!("as_type<{ty}>(o[{r}])")
        };
        let l = lane(e.mask.trailing_zeros().min(3) as u8);
        match e.system_value {
            // not rasterized: only streamed
            _ if !rasterize => {}
            0 => {
                vfields.push(format!("{ty} out{r}_{name} [[user({name})]];"));
                vfinish.push(format!("out.out{r}_{name} = {from_o};"));
            }
            1 => {
                vfields.push(format!("float4 out{r}_pos [[position, invariant]];"));
                vfinish.push(format!("out.out{r}_pos = o[{r}];"));
                if info.output_class == 1 {
                    vfields.push("float vmm_point_size [[point_size]];".into());
                    vfinish.push("out.vmm_point_size = 1.0;".into());
                }
            }
            2 => {
                for i in 0..4u8 {
                    if e.mask & (1 << i) != 0 {
                        clip.push(format!("o[{r}].{}", lane(i)));
                    }
                }
            }
            4 => {
                pfields.push("uint layer [[render_target_array_index]];".to_string());
                pfinish.push(format!("p.layer = as_type<uint>(o[{r}].{l});"));
            }
            5 => {
                pfields.push("uint viewport [[viewport_array_index]];".to_string());
                pfinish.push(format!("p.viewport = as_type<uint>(o[{r}].{l});"));
            }
            other => {
                return unsupported(format!(
                    "geometry shader output system value {other} ({})",
                    e.semantic
                ));
            }
        }
    }
    if !clip.is_empty() {
        vfields.push(format!("float clip [[clip_distance]] [{}];", clip.len()));
        for (i, c) in clip.iter().enumerate() {
            vfinish.push(format!("out.clip[{i}] = {c};"));
        }
    }
    if !vfields.iter().any(|f| f.contains("[[position")) {
        // a mesh vertex needs a position (nothing is rasterized without one)
        vfields.push("float4 vmm_pos [[position, invariant]];".to_string());
        vfinish.push("out.vmm_pos = float4(0.0);".to_string());
    }

    let mut s = src.header.clone();
    s.push_str(&payload_struct(k, n, nvs));
    let _ = writeln!(s, "struct VmmV {{");
    for f in &vfields {
        let _ = writeln!(s, "    {f}");
    }
    let _ = writeln!(s, "}};\n");
    let ptype = if pfields.is_empty() {
        "void"
    } else {
        let _ = writeln!(s, "struct VmmP {{");
        for f in &pfields {
            let _ = writeln!(s, "    {f}");
        }
        let _ = writeln!(s, "}};\n");
        "VmmP"
    };
    s.push_str(&emit_helper(info.output_class, maxv, nout)?);
    let helper: Vec<&str> = src.params.iter().map(|p| p.1.as_str()).collect();
    let _ = writeln!(
        s,
        "static void vmm_gs(thread float4 (*v)[{nin}], thread VmmEmit &vmm_e, uint vmm_primid, uint vmm_gsi{}{}) {{",
        if helper.is_empty() { "" } else { ", " },
        helper.join(", ")
    );
    s.push_str(&src.body);
    s.push_str("}\n\n");

    let mut entry = vec![
        format!("mesh<VmmV, {ptype}, {maxv}, {maxp}, topology::{topo}> vmm_m"),
        "const object_data VmmPayload &vmm_p [[payload]]".into(),
        "uint vmm_tg [[threadgroup_position_in_grid]]".into(),
    ];
    entry.extend(src.params.iter().map(|p| p.0.clone()));
    if let Some((so, origin)) = so {
        s.push_str(SO_DRAW_STRUCT);
        entry.extend(so_params(so, origin));
    }
    let gsi = info.instances.max(1);
    let _ = writeln!(s, "[[mesh]] void gs_mesh({}) {{", entry.join(", "));
    let _ = writeln!(
        s,
        "    uint k = vmm_tg / {gsi}u;
    uint gsi = vmm_tg - k * {gsi}u;
    if (k >= vmm_p.count || vmm_p.g[k] == {DEAD}u) {{
        vmm_m.set_primitive_count(0u);
        return;
    }}
    float4 v[{n}][{nin}] = {{}};
    for (uint j = 0u; j < {n}u; j++) {{"
    );
    s.push_str(&src.link);
    let args: Vec<&str> = src.params.iter().map(|p| p.2.as_str()).collect();
    let _ = writeln!(
        s,
        "    }}
    VmmEmit vmm_e;
    vmm_e.nv = 0u;
    vmm_e.np = 0u;
    vmm_e.strip = 0u;
    vmm_gs(v, vmm_e, vmm_p.prim[k], gsi{}{});",
        if args.is_empty() { "" } else { ", " },
        args.join(", ")
    );
    if let Some((so, origin)) = so {
        so_writes(&mut s, so, vpp, gsi, origin)?;
    }
    if !rasterize {
        s.push_str("    vmm_m.set_primitive_count(0u);\n}\n");
    } else {
        let _ = writeln!(
            s,
            "    for (uint i = 0u; i < vmm_e.nv; i++) {{
        thread float4 *o = vmm_e.vtx[i];
        VmmV out;"
        );
        for f in &vfinish {
            let _ = writeln!(s, "        {f}");
        }
        s.push_str(&mesh_finish(vpp, &pfinish, so.is_some()));
        s.push_str("}\n");
    }
    Ok(Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Geometry,
        source: s,
        entry: "gs_mesh",
        vertex_inputs: Vec::new(),
        inputs: Vec::new(),
        resources: src.resources,
        threads_per_group: Some([1, 1, 1]),
        writes_layer: rasterize && !pfields.is_empty(),
        color_outputs: 0,
        writes_depth: false,
    })
}

/// The mesh function's stream-output parameters ([`so_writes`]'s bindings): each written
/// target and its counter, the [`SoDraw`], the statistics words and, in origin mode, the
/// snapshot of the filled sizes.
pub fn so_params(so: &SoLayout, origin: bool) -> Vec<String> {
    let mut p = Vec::new();
    for b in so.slots() {
        p.push(format!(
            "device uint *vmm_so{b} [[buffer({})]]",
            SO_TARGET_SLOT + b
        ));
        p.push(format!(
            "device atomic_uint *vmm_soc{b} [[buffer({})]]",
            SO_COUNTER_SLOT + b
        ));
    }
    p.push(format!(
        "constant VmmSoDraw &vmm_sod [[buffer({SO_DRAW_SLOT})]]"
    ));
    p.push(format!(
        "device atomic_uint *vmm_sost [[buffer({SO_STATS_SLOT})]]"
    ));
    if origin {
        p.push(format!(
            "device const uint *vmm_soorg [[buffer({SO_ORIGIN_SLOT})]]"
        ));
    }
    p
}

/// The stream-output writes after the geometry shader ran: the invocation's primitives
/// (as lists) go to the targets, each vertex as the declaration's components. In scope:
/// the emit state `vmm_e`, the payload `vmm_p`, `k` (the payload primitive) and `gsi` (the GS
/// instance); `gsi_count` is the shader's instance count.
///
/// Origin mode (D3D12): the targets' counters are the app's BufferFilledSize words and
/// `vmm_soorg` holds their values before the draw. The draw's starting filled sizes (D3D11:
/// [`SoDraw::base`], known on the CPU) are those values, clamped to each target's size (an app
/// word is untrusted: placed memory is not zeroed), and every bound word is first pulled down to
/// its size (a no-op for valid words), so a garbage word overflows instead of wrapping a
/// position. A fixed output's limit becomes the smallest room left (64-bit arithmetic), and its
/// primitives advance the words by atomic max (they do not reserve through them). The rest is
/// the D3D11 algorithm over a local copy of the draw values.
pub fn so_writes(
    s: &mut String,
    so: &SoLayout,
    vpp: u32,
    gsi_count: u32,
    origin: bool,
) -> Result<()> {
    let gsi = gsi_count;
    let bytes = so.primitive_bytes(vpp)?;
    let slots: Vec<u32> = so.slots().collect();
    let _ = writeln!(s, "    {{\n        uint vmm_cnt = vmm_e.np;");
    for b in &slots {
        let _ = writeln!(s, "        uint vmm_sb{b} = 0u;");
    }
    if origin {
        let _ = writeln!(s, "        VmmSoDraw vmm_sd = vmm_sod;");
        for b in &slots {
            let _ = writeln!(
                s,
                "        if (vmm_sod.size[{b}] != 0u) {{
            atomic_fetch_min_explicit(vmm_soc{b}, vmm_sod.size[{b}], memory_order_relaxed);
            vmm_sd.base[{b}] = min(vmm_soorg[{b}], vmm_sod.size[{b}]);
        }}"
            );
        }
        let _ = writeln!(
            s,
            "        if (vmm_sod.fixed != 0u) {{\n            ulong vmm_lim = ulong(vmm_sod.limit);"
        );
        for b in &slots {
            let per = bytes[*b as usize];
            let _ = writeln!(
                s,
                "            if (vmm_sod.size[{b}] != 0u) {{
                vmm_lim = min(vmm_lim, ulong(vmm_sod.size[{b}] - vmm_sd.base[{b}]) / {per}ul);
            }}"
            );
        }
        let _ = writeln!(s, "            vmm_sd.limit = uint(vmm_lim);\n        }}");
    }
    let mut w = String::new();
    so_place(&mut w, &bytes, gsi, &slots);
    if origin {
        let _ = writeln!(w, "        if (vmm_sod.fixed != 0u && vmm_cnt > 0u) {{");
        for b in &slots {
            let bytes = bytes[*b as usize];
            let _ = writeln!(
                w,
                "            if (vmm_sod.size[{b}] != 0u) {{
                atomic_fetch_max_explicit(vmm_soc{b}, vmm_sb{b} + vmm_cnt * {bytes}u, memory_order_relaxed);
            }}"
            );
        }
        let _ = writeln!(w, "        }}");
    }
    so_store(&mut w, so, vpp, &slots);
    if origin {
        w = w.replace("vmm_sod.", "vmm_sd.");
    }
    s.push_str(&w);
    Ok(())
}

/// [`so_writes`]: where the invocation's primitives go (fixed places or an append reservation),
/// over the draw values `vmm_sod`.
fn so_place(s: &mut String, bytes: &[u32; SO_SLOTS], gsi: u32, slots: &[u32]) {
    // fixed: the invocation's place follows from its index; append: reserve the bytes in
    // every bound target (written only when all of them have room)
    let _ = writeln!(
        s,
        "        if (vmm_sod.fixed != 0u) {{
            uint first = (vmm_p.g[k] * {gsi}u + gsi) * vmm_sod.fixed;
            vmm_cnt = first >= vmm_sod.limit ? 0u : min(vmm_cnt, vmm_sod.limit - first);
            atomic_fetch_add_explicit(vmm_sost, vmm_e.np, memory_order_relaxed);
            atomic_fetch_add_explicit(vmm_sost + 1, vmm_cnt, memory_order_relaxed);"
    );
    for b in slots {
        let _ = writeln!(
            s,
            "            vmm_sb{b} = vmm_sod.base[{b}] + first * {}u;",
            bytes[*b as usize]
        );
    }
    // append, without any loop (a GPU function must always finish: a spinning
    // compare-and-swap loop wedged the GPU, 2026-10-17): one atomic add on the lead
    // target's counter reserves the invocation's primitives; it writes those that fit
    // every bound target (all primitives of a draw are the same size, so the stream stops
    // at the first that does not). One target: the counter is the write position. Several:
    // the reservation is a range of primitive places (relative to the lead's filled size at
    // the draw's start), each target's position its own start plus the place times its
    // bytes per primitive. An invocation that did not fit pulls the lead counter back to
    // the end of what fits (atomic min: later reservations then start there and fit
    // nothing); the other targets' counters advance to the end of what was written (atomic
    // max). Fit arithmetic in 64 bits. The statistics words count the primitives needed and
    // written (D3D's SO statistics; the fixed path adds its own). `so_reserve_model` (tests) is this
    // algorithm on the CPU.
    let _ = writeln!(
        s,
        "        }} else {{
            atomic_fetch_add_explicit(vmm_sost, vmm_cnt, memory_order_relaxed);
            uint vmm_lb = 0u;
            device atomic_uint *vmm_lc = nullptr;"
    );
    for b in slots {
        let _ = writeln!(
            s,
            "            if (vmm_sod.lead == {}u) {{ vmm_lc = vmm_soc{b}; vmm_lb = {}u; }}",
            b + 1,
            bytes[*b as usize]
        );
    }
    let _ = writeln!(
        s,
        "            if (vmm_cnt > 0u && vmm_lc != nullptr && vmm_lb != 0u) {{
                uint vmm_l = vmm_sod.lead - 1u;
                uint o = atomic_fetch_add_explicit(vmm_lc, vmm_cnt * vmm_lb, memory_order_relaxed);
                ulong k;
                ulong q = 0ul;
                if (vmm_sod.multi != 0u) {{
                    // places from the draw's start; the room is the smallest of the targets'
                    q = o >= vmm_sod.base[vmm_l] ? ulong(o - vmm_sod.base[vmm_l]) / ulong(vmm_lb) : 0xffffffffffful;
                    ulong cap = 0xffffffffffful;"
    );
    for b in slots {
        let bytes = bytes[*b as usize];
        let _ = writeln!(
            s,
            "                    if (vmm_sod.size[{b}] != 0u) {{
                        cap = min(cap, vmm_sod.base[{b}] <= vmm_sod.size[{b}]
                            ? ulong(vmm_sod.size[{b}] - vmm_sod.base[{b}]) / {bytes}ul : 0ul);
                    }}"
        );
    }
    let _ = writeln!(
        s,
        "                    k = q < cap ? min(ulong(vmm_cnt), cap - q) : 0ul;
                    if (k < ulong(vmm_cnt)) {{
                        atomic_fetch_min_explicit(vmm_lc, uint(min(ulong(vmm_sod.base[vmm_l]) + (q + k) * ulong(vmm_lb), 0xfffffffful)), memory_order_relaxed);
                    }}
                }} else {{
                    k = o <= vmm_sod.size[vmm_l] ? min(ulong(vmm_cnt), ulong(vmm_sod.size[vmm_l] - o) / ulong(vmm_lb)) : 0ul;
                    if (k < ulong(vmm_cnt)) {{
                        atomic_fetch_min_explicit(vmm_lc, o + uint(k) * vmm_lb, memory_order_relaxed);
                    }}
                }}
                vmm_cnt = uint(k);"
    );
    for b in slots {
        let bytes = bytes[*b as usize];
        let _ = writeln!(
            s,
            "                if (vmm_sod.size[{b}] != 0u) {{
                    vmm_sb{b} = vmm_sod.multi != 0u ? vmm_sod.base[{b}] + uint(q) * {bytes}u : o;
                    if (vmm_sod.multi != 0u && vmm_sod.lead != {}u && vmm_cnt > 0u) {{
                        atomic_fetch_max_explicit(vmm_soc{b}, vmm_sb{b} + vmm_cnt * {bytes}u, memory_order_relaxed);
                    }}
                }}",
            b + 1
        );
    }
    let _ = writeln!(
        s,
        "            }} else {{
                vmm_cnt = 0u;
            }}
            atomic_fetch_add_explicit(vmm_sost + 1, vmm_cnt, memory_order_relaxed);
        }}"
    );
}

/// [`so_writes`]: the stores of the `vmm_cnt` primitives that fit, at `vmm_sb<n>` in each target.
fn so_store(s: &mut String, so: &SoLayout, vpp: u32, slots: &[u32]) {
    let _ = writeln!(
        s,
        "        for (uint p = 0u; p < vmm_cnt; p++) {{
            for (uint vi = 0u; vi < {vpp}u; vi++) {{
                thread float4 *o = vmm_e.vtx[vmm_e.idx[p * {vpp}u + vi]];"
    );
    for b in slots {
        let stride = so.strides[*b as usize];
        let _ = writeln!(
            s,
            "                if (vmm_sod.size[{b}] != 0u) {{
                    uint a = (vmm_sb{b} + (p * {vpp}u + vi) * {stride}u) >> 2u;"
        );
        for e in so
            .entries
            .iter()
            .filter(|e| u32::from(e.slot) == *b && e.register != SO_GAP)
        {
            for c in 0..u32::from(e.count) {
                let l = lane((u32::from(e.lane) + c).min(3) as u8);
                let _ = writeln!(
                    s,
                    "                    vmm_so{b}[a + {}u] = as_type<uint>(o[{}].{l});",
                    e.offset / 4 + c,
                    e.register
                );
            }
        }
        let _ = writeln!(s, "                }}");
    }
    s.push_str("            }\n        }\n    }\n");
}

/// A geometry shader's declarations and the resources it binds, with its body translated
/// once to validate it (what CreateGeometryShader can check; the mesh function itself
/// depends on the draw's vertex shader and topology: [`translate_gs_mesh`]).
pub fn describe(gs: &[u8]) -> Result<(Translated, GsInfo)> {
    let (c, kind) = container(gs)?;
    if kind != ShaderKind::Geometry {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a geometry shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    let info = info_of(&front)?;
    let mut g = front.gen_for(Options::default())?;
    g.gs_verts = info.input_vertices;
    g.ret = "return;".into();
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    resource_params(&g)?;
    for e in front.outs_sig.iter().filter(|e| e.stream == 0) {
        if !matches!(e.system_value, 0 | 1 | 2 | 4 | 5) {
            return unsupported(format!(
                "geometry shader output system value {} ({})",
                e.system_value, e.semantic
            ));
        }
    }
    Ok((
        Translated {
            specload: false,
            hwld: false,
            kind: ShaderKind::Geometry,
            source: String::new(),
            entry: "gs_mesh",
            vertex_inputs: Vec::new(),
            inputs: Vec::new(),
            resources: shader_resources(&g.res),
            threads_per_group: Some([1, 1, 1]),
            writes_layer: front
                .outs_sig
                .iter()
                .any(|e| e.stream == 0 && matches!(e.system_value, 4 | 5)),
            color_outputs: 0,
            writes_depth: false,
        },
        info,
    ))
}

fn io_sem_name(e: &SigElement) -> String {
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

/// The appending stream-output reservation of [`so_writes`] on the CPU, step by step, to
/// prove it under every interleaving the GPU may run (it has no loop: each invocation
/// takes a fixed number of atomic steps).
#[cfg(test)]
mod so_reserve_model {
    /// A draw's targets: (start = filled size at the draw's start, size, bytes per
    /// primitive). Target 0 is the lead.
    #[derive(Clone)]
    struct Draw {
        targets: Vec<(u32, u32, u32)>,
    }

    /// A primitive written: (target, byte range start, end, invocation, primitive).
    type Write = (usize, u64, u64, usize, u64);

    /// One invocation's progress through its atomic steps.
    #[derive(Clone, Copy, Default)]
    struct Inv {
        cnt: u32,
        step: u8,
        o: u32,
        q: u64,
        k: u64,
    }

    /// Runs `cnts` invocations in the order `pick` chooses among those not finished;
    /// returns the final counters and every (target, byte range, invocation, primitive).
    fn run(d: &Draw, cnts: &[u32], mut pick: impl FnMut(usize) -> usize) -> (Vec<u32>, Vec<Write>) {
        let multi = d.targets.len() > 1;
        let lb = d.targets[0].2;
        let mut counters: Vec<u32> = d.targets.iter().map(|t| t.0).collect();
        let mut invs: Vec<Inv> = cnts
            .iter()
            .map(|&cnt| Inv {
                cnt,
                ..Default::default()
            })
            .collect();
        let mut writes = Vec::new();
        loop {
            let live: Vec<usize> = (0..invs.len()).filter(|&i| invs[i].step < 3).collect();
            if live.is_empty() {
                break;
            }
            let i = live[pick(live.len())];
            let v = &mut invs[i];
            match v.step {
                // the reservation (atomic add on the lead counter)
                0 => {
                    if v.cnt == 0 {
                        v.step = 3;
                        continue;
                    }
                    v.o = counters[0];
                    counters[0] = counters[0].wrapping_add(v.cnt * lb);
                    v.step = 1;
                }
                // what fits; an overflow pulls the lead back (atomic min)
                1 => {
                    if multi {
                        let base = u64::from(d.targets[0].0);
                        v.q = if u64::from(v.o) >= base {
                            (u64::from(v.o) - base) / u64::from(lb)
                        } else {
                            0xfff_ffff_ffff
                        };
                        let cap = d
                            .targets
                            .iter()
                            .map(|&(b, s, bytes)| {
                                if b <= s {
                                    u64::from(s - b) / u64::from(bytes)
                                } else {
                                    0
                                }
                            })
                            .min()
                            .unwrap();
                        v.k = if v.q < cap {
                            u64::from(v.cnt).min(cap - v.q)
                        } else {
                            0
                        };
                        if v.k < u64::from(v.cnt) {
                            let end = (base + (v.q + v.k) * u64::from(lb)).min(0xffff_ffff) as u32;
                            counters[0] = counters[0].min(end);
                        }
                    } else {
                        let size = d.targets[0].1;
                        v.k = if v.o <= size {
                            u64::from(v.cnt).min(u64::from(size - v.o) / u64::from(lb))
                        } else {
                            0
                        };
                        if v.k < u64::from(v.cnt) {
                            counters[0] = counters[0].min(v.o + v.k as u32 * lb);
                        }
                    }
                    v.step = 2;
                }
                // the writes, and the other targets' counters (atomic max)
                _ => {
                    for (t, &(base, _, bytes)) in d.targets.iter().enumerate() {
                        let sb = if multi {
                            u64::from(base) + v.q * u64::from(bytes)
                        } else {
                            u64::from(v.o)
                        };
                        for p in 0..v.k {
                            let at = sb + p * u64::from(bytes);
                            writes.push((t, at, at + u64::from(bytes), i, p));
                        }
                        if multi && t != 0 && v.k > 0 {
                            let end = (sb + v.k * u64::from(bytes)) as u32;
                            counters[t] = counters[t].max(end);
                        }
                    }
                    v.step = 3;
                }
            }
        }
        (counters, writes)
    }

    /// Every interleaving property: writes inside [start, size), no overlap, no hole (the
    /// written primitives tile [start, start + n * bytes) with n = min(total, room)), the
    /// counters at the end of what was written, and with several targets the same
    /// (invocation, primitive) at the same place in each.
    fn check(d: &Draw, cnts: &[u32], seed: u64) {
        let mut x = seed | 1;
        let mut rng = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (counters, writes) = run(d, cnts, &mut rng);
        let total: u64 = cnts.iter().map(|&c| u64::from(c)).sum();
        let room = d
            .targets
            .iter()
            .map(|&(b, s, bytes)| u64::from(s.saturating_sub(b)) / u64::from(bytes))
            .min()
            .unwrap();
        let n = total.min(room);
        let mut places: Vec<Vec<(usize, u64)>> = vec![Vec::new(); d.targets.len()];
        for (t, &(base, size, bytes)) in d.targets.iter().enumerate() {
            let mut w: Vec<_> = writes.iter().filter(|w| w.0 == t).collect();
            w.sort_by_key(|w| w.1);
            assert_eq!(
                w.len() as u64,
                n,
                "target {t}: primitives written ({cnts:?}, seed {seed})"
            );
            for (j, w) in w.iter().enumerate() {
                assert_eq!(
                    w.1,
                    u64::from(base) + j as u64 * u64::from(bytes),
                    "no hole or overlap"
                );
                assert!(w.2 <= u64::from(size), "inside the buffer");
                places[t].push((w.3, w.4));
            }
            assert_eq!(
                u64::from(counters[t]),
                u64::from(base) + n * u64::from(bytes),
                "target {t}: counter at the end of the written data ({cnts:?}, seed {seed})"
            );
        }
        for t in 1..places.len() {
            assert_eq!(places[t], places[0], "the same primitive at the same place");
        }
    }

    #[test]
    fn every_interleaving_fills_without_holes_and_stops() {
        let draws = [
            // one target: fits, overflows mid-invocation, starts full, starts past the end
            Draw {
                targets: vec![(0, 1024, 8)],
            },
            Draw {
                targets: vec![(32, 40, 8)],
            },
            Draw {
                targets: vec![(40, 40, 8)],
            },
            Draw {
                targets: vec![(40, 44, 8)],
            },
            Draw {
                targets: vec![(4, 100, 12)],
            },
            // several targets, the smallest room decides
            Draw {
                targets: vec![(0, 1024, 8), (0, 4, 4)],
            },
            Draw {
                targets: vec![(16, 64, 8), (0, 12, 4), (8, 1000, 16)],
            },
            Draw {
                targets: vec![(0, 64, 8), (0, 1000, 12)],
            },
            Draw {
                targets: vec![(0, 0, 8), (0, 1000, 12)],
            },
        ];
        let cnt_sets: [&[u32]; 6] = [
            &[1, 0, 1],
            &[2, 2, 2, 2],
            &[1, 3, 0, 2, 5, 1],
            &[4; 10],
            &[7, 1, 1, 1, 3],
            &[0, 0],
        ];
        for d in &draws {
            for cnts in cnt_sets {
                for seed in 1..400u64 {
                    check(d, cnts, seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
                }
            }
        }
    }

    /// The emit state's per-thread memory is bounded by D3D's 1024-scalar output limit.
    #[test]
    fn emit_state_beyond_d3d_output_limit_is_refused() {
        assert!(super::emit_helper(1, 256, 4).is_ok());
        assert!(super::emit_helper(3, 128, 8).is_ok());
        assert!(super::emit_helper(1, 256, 5).is_err());
        assert!(super::emit_helper(3, 128, 9).is_err());
    }

    /// Strip assembly reads the cut index only for strips; lists never see `restart`.
    #[test]
    fn assembly_checks_cuts_only_for_strips() {
        use super::{InputTopology as T, assemble};
        let tri = assemble(T::TriangleStrip, "p", "j", "s", "i", "d");
        assert!(tri.contains("vmm_d.restart") && tri.contains("vmm_d.cuts_at"));
        let line = assemble(T::LineStrip, "p", "j", "s", "i", "d");
        assert!(line.contains("vmm_d.restart") && !line.contains("cuts_at"));
        let list = assemble(T::TriangleList, "p", "j", "s", "i", "d");
        assert!(!list.contains("restart") && list.contains("vmm_index(vmm_ib, vmm_d, s)"));
    }
}
