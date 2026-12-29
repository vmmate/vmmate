//! DXBC tessellation on Metal (docs/designs/d3d12.md 12.24): the same four steps and
//! executor contract as vmmate-dxil's `msl::tess` (12.22), from DXBC (SM5) bytecode:
//!
//! 1. the vertex shader as a compute kernel ([`translate_vs_kernel`]): one thread per input
//!    control point, vertex pulling as in geometry shader draws ([`super::gs::fetch`],
//!    robust bounds), its output registers to `cpin`, laid out by the hull shader's *input*
//!    registers (row r = HS input register r, filled from the VS output with the same
//!    semantic, linked here once);
//! 2. the hull shader's control-point phase as a kernel ([`translate_hs_kernel`]): one
//!    thread per output control point, `vicp` from `cpin`, its output registers to `cpout`
//!    (no control-point phase: a pass-through of the input point);
//! 3. the fork and join phases as one kernel ([`translate_pc_kernel`]): one thread per patch
//!    runs every fork phase as a loop over its instances (`vForkInstanceID` the counter),
//!    then the join phases, on one patch-constant register file `o` (`vpc` in join phases
//!    reads it); `o` goes to `pc`, the SV_TessFactor / SV_InsideTessFactor components named
//!    by the patch-constant signature to Metal's half factors (clamped; NaN and <= 0 cull);
//! 4. the domain shader as a `[[patch(...)]]` post-tessellation vertex function
//!    ([`translate_ds`]): `vicp` from `cpout`, `vpc` from `pc` (registers linked to the hull
//!    shader's by semantic), `vDomain` from `[[position_in_patch]]`, the VS output plumbing.
//!
//! DXBC registers are float4 rows already, so the buffers hold registers unchanged
//! (integer bits kept). Every count taken from the bytecode is bounded by D3D's limits
//! before anything is sized from it; register and control point indices are clamped (a
//! relative index) or checked (an immediate one).

use super::gs::{DRAW_SLOT, DRAW_STRUCT, LDW_HELPER, ObjectConfig, fetch};
use super::*;

/// Buffer slots (equal to vmmate-dxil's `msl::tess`: the executor binds both alike).
pub const CPIN_SLOT: u32 = 0;
pub const CPOUT_SLOT: u32 = 1;
pub const PC_SLOT: u32 = 2;
pub const FACTOR_SLOT: u32 = 3;
/// The kernels' threads per threadgroup.
pub const KERNEL_THREADS: u32 = 64;

/// D3D11: control points per patch, phase instances.
const MAX_POINTS: u32 = 32;
const MAX_INSTANCES: u32 = 32;
/// Fork + join phases a hull shader may have (far above what fxc emits: one per
/// patch-constant output at most).
const MAX_PHASES: usize = 64;
/// A row nothing writes.
const DEAD: u32 = u32::MAX;

/// What the executor needs to size and build a tessellated draw (the DXIL path's
/// `TessShape` fields).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TessInfo {
    pub input_cps: u32,
    pub output_cps: u32,
    /// float4 rows per input control point (`cpin`), output control point (`cpout`) and
    /// patch (`pc`).
    pub vs_regs: u32,
    pub cp_regs: u32,
    pub pc_regs: u32,
    /// D3D11_SB_TESSELLATOR_DOMAIN: 1 isoline ([`translate_isoline`]; refused elsewhere),
    /// 2 triangle, 3 quad.
    pub domain: u32,
    /// 1 integer, 2 pow2, 3 fractional odd, 4 fractional even.
    pub partitioning: u32,
    pub clockwise: bool,
    pub max_factor: f32,
}

impl TessInfo {
    /// Bytes of one patch's factors in Metal's half layouts.
    pub fn factor_bytes(&self) -> u32 {
        match self.domain {
            3 => 12,
            1 => ISO_RECORD_BYTES,
            _ => 8,
        }
    }
}

/// Reads of control points from a buffer: `buf[(patch * points + cp) * rows + row]`;
/// `map` turns the reading shader's register into a row (None: the same number).
#[derive(Clone, Debug)]
pub(crate) struct CpRead {
    buf: &'static str,
    patch: &'static str,
    points: u32,
    rows: u32,
    map: Option<(Vec<u32>, &'static str)>,
}

/// Reads of patch constants: `buf[patch * rows + row]`, or the register file `o` itself
/// (join phases: `patch` None).
#[derive(Clone, Debug)]
pub(crate) struct PcRead {
    buf: &'static str,
    patch: Option<&'static str>,
    rows: u32,
    map: Option<(Vec<u32>, &'static str)>,
}

/// Where a tessellation stage's special registers live (set on its `Gen`).
#[derive(Clone, Debug, Default)]
pub(crate) struct TessRegs {
    icp: Option<CpRead>,
    ocp: Option<CpRead>,
    pc: Option<PcRead>,
    cp_id: Option<&'static str>,
    inst_id: Option<&'static str>,
    prim: Option<&'static str>,
    domain: Option<&'static str>,
    /// The domain shader's entry qualifiers (`[[patch(...)]] vertex`).
    pub(crate) ds_stage: String,
}

impl Gen<'_> {
    /// An index operand into `len` entries: (expression, immediate value).
    fn tess_ix(&self, ix: Option<&Index>, len: u32, what: &str) -> Result<(String, Option<u32>)> {
        let len = len.max(1);
        let Some(ix) = ix else {
            return Ok(("0u".into(), Some(0)));
        };
        match &ix.rel {
            None => {
                if ix.imm >= u64::from(len) {
                    return Err(TranslateError::Malformed(format!(
                        "{what} index {} out of range ({len})",
                        ix.imm
                    )));
                }
                Ok((format!("{}u", ix.imm), Some(ix.imm as u32)))
            }
            Some(r) => {
                let v = self.src(r, Ty::U)?;
                Ok((
                    format!("min(({v}).x + {}u, {}u)", ix.imm as u32, len - 1),
                    None,
                ))
            }
        }
    }

    /// The row expression of register index `ix` under `map` (None: a register nothing
    /// links reads zero).
    fn tess_row(
        &self,
        ix: Option<&Index>,
        rows: u32,
        map: &Option<(Vec<u32>, &'static str)>,
    ) -> Result<Option<(String, Option<String>)>> {
        match map {
            None => Ok(Some((self.tess_ix(ix, rows, "register")?.0, None))),
            Some((m, name)) => {
                let (e, imm) = self.tess_ix(ix, m.len() as u32, "register")?;
                Ok(match imm {
                    Some(i) => match m.get(i as usize).copied() {
                        Some(DEAD) | None => None,
                        Some(r) => Some((format!("{}u", r.min(rows.saturating_sub(1))), None)),
                    },
                    None => Some((
                        format!("min({name}[{e}], {}u)", rows.saturating_sub(1)),
                        Some(format!("{name}[{e}] != {DEAD}u")),
                    )),
                })
            }
        }
    }

    fn cp_read(&self, c: &CpRead, op: &Operand) -> Result<String> {
        let (cp, _) = self.tess_ix(op.indices.first(), c.points, "control point")?;
        let Some((row, live)) = self.tess_row(op.indices.get(1), c.rows, &c.map)? else {
            return Ok("float4(0.0)".into());
        };
        let at = format!(
            "{}[({} * {}u + {cp}) * {}u + {row}]",
            c.buf, c.patch, c.points, c.rows
        );
        Ok(match live {
            Some(l) => format!("select(float4(0.0), {at}, {l})"),
            None => at,
        })
    }

    fn pc_read(&self, p: &PcRead, op: &Operand) -> Result<String> {
        let Some((row, live)) = self.tess_row(op.indices.first(), p.rows, &p.map)? else {
            return Ok("float4(0.0)".into());
        };
        let at = match p.patch {
            Some(pid) => format!("{}[{pid} * {}u + {row}]", p.buf, p.rows),
            None => format!("{}[{row}]", p.buf),
        };
        Ok(match live {
            Some(l) => format!("select(float4(0.0), {at}, {l})"),
            None => at,
        })
    }

    /// A tessellation stage's control point, patch constant or system value register.
    pub(super) fn tess_reg(&self, op: &Operand) -> Result<String> {
        let t = self
            .tess
            .as_ref()
            .ok_or_else(|| TranslateError::Malformed("tessellation register".into()))?;
        let missing = || {
            TranslateError::Malformed(format!(
                "register type {:#x} in this tessellation phase",
                op.ty
            ))
        };
        let u = |e: &str| format!("as_type<float4>(uint4({e}, 0u, 0u, 0u))");
        Ok(match op.ty {
            reg::INPUT_CONTROL_POINT => self.cp_read(t.icp.as_ref().ok_or_else(missing)?, op)?,
            reg::INPUT if op.indices.len() == 2 => {
                self.cp_read(t.icp.as_ref().ok_or_else(missing)?, op)?
            }
            reg::OUTPUT_CONTROL_POINT => self.cp_read(t.ocp.as_ref().ok_or_else(missing)?, op)?,
            reg::INPUT_PATCH_CONSTANT => self.pc_read(t.pc.as_ref().ok_or_else(missing)?, op)?,
            reg::OUTPUT_CONTROL_POINT_ID => u(t.cp_id.ok_or_else(missing)?),
            reg::INPUT_FORK_INSTANCE_ID | reg::INPUT_JOIN_INSTANCE_ID => {
                u(t.inst_id.ok_or_else(missing)?)
            }
            reg::INPUT_PRIMITIVEID => u(t.prim.ok_or_else(missing)?),
            reg::INPUT_DOMAIN_POINT => t.domain.ok_or_else(missing)?.to_string(),
            _ => return Err(missing()),
        })
    }
}

/// One hull shader phase: its instructions (without the phase opcode) and instances.
struct Phase {
    instrs: Vec<Instruction>,
    instances: u32,
}

/// A hull shader split into its parts.
struct Hull {
    globals: Vec<Instruction>,
    cp: Option<Vec<Instruction>>,
    forks: Vec<Phase>,
    joins: Vec<Phase>,
    input_cps: u32,
    output_cps: u32,
    domain: u32,
    partitioning: u32,
    output: u32,
    max_factor: f32,
    ins: Vec<SigElement>,
    outs: Vec<SigElement>,
    pcs: Vec<SigElement>,
}

fn parse(bytes: &[u8], want: ShaderKind) -> Result<(Front, Vec<SigElement>)> {
    let (c, kind) = super::gs::container(bytes)?;
    if kind != want {
        return Err(TranslateError::Malformed(format!(
            "{kind:?} shader is not a {want:?} shader"
        )));
    }
    let front = Front::parse(&c, kind)?;
    let pcs = match want {
        ShaderKind::Hull | ShaderKind::Domain => c
            .patch_constant_signature()
            .map_err(|e| TranslateError::Container(e.to_string()))?,
        _ => Vec::new(),
    };
    for e in &pcs {
        if e.register >= MAX_IO_REGISTERS {
            return Err(TranslateError::Malformed(format!(
                "patch constant register {}",
                e.register
            )));
        }
    }
    Ok((front, pcs))
}

/// float4 registers a signature spans (at least 1).
fn sig_regs(sig: &[SigElement]) -> u32 {
    sig.iter()
        .filter(|e| e.register < MAX_IO_REGISTERS)
        .map(|e| e.register + 1)
        .max()
        .unwrap_or(0)
        .max(1)
}

fn hull(bytes: &[u8], iso: bool) -> Result<Hull> {
    let (front, pcs) = parse(bytes, ShaderKind::Hull)?;
    let mut h = Hull {
        globals: Vec::new(),
        cp: None,
        forks: Vec::new(),
        joins: Vec::new(),
        input_cps: 0,
        output_cps: 0,
        domain: 0,
        partitioning: 0,
        output: 0,
        max_factor: 64.0,
        ins: front.ins_sig.clone(),
        outs: front.outs_sig.clone(),
        pcs,
    };
    #[derive(PartialEq)]
    enum At {
        Global,
        Cp,
        Fork,
        Join,
    }
    let mut at = At::Global;
    let malformed = |m: &str| TranslateError::Malformed(m.into());
    for i in &front.instrs {
        match i.op.name {
            "hs_decls" => {}
            "hs_control_point_phase" => {
                if h.cp.is_some() || !h.forks.is_empty() || !h.joins.is_empty() {
                    return Err(malformed("control point phase out of order"));
                }
                h.cp = Some(Vec::new());
                at = At::Cp;
            }
            "hs_fork_phase" | "hs_join_phase" => {
                if h.forks.len() + h.joins.len() >= MAX_PHASES {
                    return Err(malformed("too many hull shader phases"));
                }
                let p = Phase {
                    instrs: Vec::new(),
                    instances: 1,
                };
                if i.op.name == "hs_fork_phase" {
                    if !h.joins.is_empty() {
                        return Err(malformed("fork phase after a join phase"));
                    }
                    h.forks.push(p);
                    at = At::Fork;
                } else {
                    h.joins.push(p);
                    at = At::Join;
                }
            }
            "dcl_hs_fork_phase_instance_count" | "dcl_hs_join_phase_instance_count" => {
                let n = i.raw.first().copied().unwrap_or(0);
                if !(1..=MAX_INSTANCES).contains(&n) {
                    return Err(TranslateError::Malformed(format!(
                        "hull shader phase instance count {n}"
                    )));
                }
                let p = match (&at, i.op.name) {
                    (At::Fork, "dcl_hs_fork_phase_instance_count") => h.forks.last_mut(),
                    (At::Join, "dcl_hs_join_phase_instance_count") => h.joins.last_mut(),
                    _ => None,
                };
                p.ok_or_else(|| malformed("phase instance count outside its phase"))?
                    .instances = n;
            }
            "dcl_input_control_point_count" => h.input_cps = i.controls & 0x3f,
            "dcl_output_control_point_count" => h.output_cps = i.controls & 0x3f,
            "dcl_tess_domain" => h.domain = i.controls & 0x3,
            "dcl_tess_partitioning" => h.partitioning = i.controls & 0x7,
            "dcl_tess_output_primitive" => h.output = i.controls & 0x7,
            "dcl_hs_max_tessfactor" => {
                let f = f32::from_bits(i.raw.first().copied().unwrap_or(0));
                h.max_factor = if (1.0..=64.0).contains(&f) { f } else { 64.0 };
            }
            _ => {
                let dst = match at {
                    At::Global => &mut h.globals,
                    At::Cp => h.cp.as_mut().ok_or_else(|| malformed("phase"))?,
                    At::Fork => &mut h.forks.last_mut().ok_or_else(|| malformed("phase"))?.instrs,
                    At::Join => &mut h.joins.last_mut().ok_or_else(|| malformed("phase"))?.instrs,
                };
                if at == At::Global && !i.op.name.starts_with("dcl_") && i.op.name != "customdata" {
                    return Err(TranslateError::Malformed(format!(
                        "{} outside a hull shader phase",
                        i.op.name
                    )));
                }
                dst.push(i.clone());
            }
        }
    }
    if !(1..=MAX_POINTS).contains(&h.input_cps) || h.output_cps > MAX_POINTS {
        return Err(TranslateError::Malformed(format!(
            "control points {} in, {} out",
            h.input_cps, h.output_cps
        )));
    }
    match h.domain {
        1 if !iso => return unsupported("isoline tessellation (Metal has no isoline domain)"),
        1..=3 => {}
        d => return Err(TranslateError::Malformed(format!("tessellator domain {d}"))),
    }
    if !(1..=4).contains(&h.partitioning) {
        return Err(TranslateError::Malformed(format!(
            "tessellator partitioning {}",
            h.partitioning
        )));
    }
    if h.domain == 1 && h.output != 2 {
        return unsupported(format!(
            "isoline tessellation with output primitive {} (points)",
            h.output
        ));
    }
    if h.domain != 1 && !matches!(h.output, 3 | 4) {
        return unsupported(format!(
            "tessellator output primitive {} (points, lines)",
            h.output
        ));
    }
    if h.output_cps == 0 {
        if h.cp.is_some() {
            return unsupported("a control point phase without output control points");
        }
        h.output_cps = h.input_cps;
    }
    Ok(h)
}

impl Hull {
    fn info(&self) -> TessInfo {
        let vs_regs = sig_regs(&self.ins);
        TessInfo {
            input_cps: self.input_cps,
            output_cps: self.output_cps,
            vs_regs,
            cp_regs: if self.cp.is_some() {
                sig_regs(&self.outs)
            } else {
                vs_regs
            },
            pc_regs: sig_regs(&self.pcs),
            domain: self.domain,
            partitioning: self.partitioning,
            clockwise: self.output == 3,
            max_factor: self.max_factor,
        }
    }

    /// The signature `cpout` rows follow (HS outputs, or its inputs when passed through).
    fn cpout_sig(&self) -> &[SigElement] {
        if self.cp.is_some() {
            &self.outs
        } else {
            &self.ins
        }
    }

    /// (register, lane) of each edge factor, then each inside factor; isolines: the line
    /// density, then the line detail.
    fn factors(&self) -> Result<Vec<(u32, u8)>> {
        let (edge, inside, ne, ni) = match self.domain {
            3 => (11, 12, 4, 2),
            1 => (16, 15, 1, 1),
            _ => (13, 14, 3, 1),
        };
        let mut out = Vec::new();
        if self.domain == 1 {
            // one scalar each (fxc numbers them SV_TessFactor 0 and 1)
            for sv in [edge, inside] {
                let mut v = self.pcs.iter().filter(|e| e.system_value == sv);
                let (Some(e), None) = (v.next(), v.next()) else {
                    return Err(TranslateError::Malformed(
                        "isoline density and detail factor declarations".into(),
                    ));
                };
                out.push((e.register, e.mask.trailing_zeros().min(3) as u8));
            }
            return Ok(out);
        }
        for (sv, n) in [(edge, ne), (inside, ni)] {
            let mut v: Vec<&SigElement> =
                self.pcs.iter().filter(|e| e.system_value == sv).collect();
            v.sort_by_key(|e| e.semantic_index);
            if v.len() != n
                || v.iter()
                    .enumerate()
                    .any(|(k, e)| e.semantic_index != k as u32)
            {
                return Err(TranslateError::Malformed(
                    "tessellation factor declarations do not match the domain".into(),
                ));
            }
            out.extend(
                v.iter()
                    .map(|e| (e.register, e.mask.trailing_zeros().min(3) as u8)),
            );
        }
        Ok(out)
    }
}

/// The same semantic: by name (a system value's name is its semantic; fxc lists
/// SV_Position with its system value on one side of a link and without on the other).
fn same_semantic(a: &SigElement, b: &SigElement) -> bool {
    a.semantic_index == b.semantic_index
        && (a.semantic.eq_ignore_ascii_case(&b.semantic)
            || (a.system_value != 0 && a.system_value == b.system_value))
}

/// Per register of `reader` (its signature): the register of `writer` holding the same
/// semantic (the first element of each register decides), or None when every linked
/// register keeps its number (the common case: fxc packs both sides alike).
fn link(reader: &[SigElement], writer: &[SigElement]) -> Option<(Vec<u32>, bool)> {
    let n = sig_regs(reader);
    let mut m = vec![DEAD; n as usize];
    let mut identity = true;
    for e in reader.iter().filter(|e| e.register < n) {
        if m[e.register as usize] != DEAD {
            continue;
        }
        if let Some(w) = writer.iter().find(|w| same_semantic(e, w)) {
            m[e.register as usize] = w.register;
            identity &= w.register == e.register;
        } else {
            identity = false;
        }
    }
    Some((m, identity))
}

fn map_of(
    reader: &[SigElement],
    writer: &[SigElement],
    name: &'static str,
) -> Option<(Vec<u32>, &'static str)> {
    match link(reader, writer) {
        Some((_, true)) | None => None,
        Some((m, false)) => Some((m, name)),
    }
}

fn map_decl(s: &mut String, map: &Option<(Vec<u32>, &'static str)>) {
    if let Some((m, name)) = map {
        let v: Vec<String> = m.iter().map(|x| format!("{x}u")).collect();
        let _ = writeln!(
            s,
            "constant uint {name}[{}] = {{ {} }};",
            m.len(),
            v.join(", ")
        );
    }
}

/// Front of `instrs` (declarations + one phase) over the given signatures.
fn front_of(
    kind: ShaderKind,
    ins: &[SigElement],
    outs: &[SigElement],
    instrs: Vec<Instruction>,
) -> Front {
    Front {
        kind,
        ins_sig: ins.to_vec(),
        outs_sig: outs.to_vec(),
        instrs,
    }
}

/// A phase body as `static void name(thread float4 *o, <params>, <resources>)`.
fn phase_fn(
    s: &mut String,
    name: &str,
    front: &Front,
    regs: TessRegs,
    params: &[&str],
) -> Result<ShaderResources> {
    let mut g = front.gen_for(Options::default())?;
    g.tess = Some(regs);
    g.ret = "return;".into();
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    let body = g.take_body();
    let res = super::gs::resource_params(&g)?;
    let mut decl = vec!["thread float4 *o".to_string()];
    decl.extend(params.iter().map(|p| p.to_string()));
    decl.extend(res.iter().map(|p| p.1.clone()));
    let _ = writeln!(s, "static void {name}({}) {{", decl.join(", "));
    super::gs::locals(&g, s);
    s.push_str(&body);
    s.push_str("}\n\n");
    Ok(shader_resources(&g.res))
}

/// The hull shader's declarations alone: its resources and the kernels' entry parameters.
fn globals_gen<'a>(front: &'a Front) -> Result<Gen<'a>> {
    front.gen_for(Options::default())
}

/// A domain shader's declarations.
struct Domain {
    front: Front,
    pcs: Vec<SigElement>,
    domain: u32,
    input_cps: u32,
}

fn domain(bytes: &[u8], iso: bool) -> Result<Domain> {
    let (front, pcs) = parse(bytes, ShaderKind::Domain)?;
    let (mut d, mut n) = (0, 0);
    for i in &front.instrs {
        match i.op.name {
            "dcl_tess_domain" => d = i.controls & 0x3,
            "dcl_input_control_point_count" => n = i.controls & 0x3f,
            _ => {}
        }
    }
    match d {
        1 if !iso => return unsupported("isoline tessellation (Metal has no isoline domain)"),
        1..=3 => {}
        d => return Err(TranslateError::Malformed(format!("tessellator domain {d}"))),
    }
    if !(1..=MAX_POINTS).contains(&n) {
        return Err(TranslateError::Malformed(format!(
            "domain shader control points {n}"
        )));
    }
    Ok(Domain {
        front,
        pcs,
        domain: d,
        input_cps: n,
    })
}

/// The tessellation state of a draw of `vs`, `hs` and `ds` (checks the stages agree).
pub fn tess_info(vs: &[u8], hs: &[u8], ds: &[u8]) -> Result<TessInfo> {
    let _ = parse(vs, ShaderKind::Vertex)?;
    let h = hull(hs, false)?;
    let d = domain(ds, false)?;
    check_pair(&h, &d)?;
    Ok(h.info())
}

fn check_pair(h: &Hull, d: &Domain) -> Result<()> {
    if h.domain != d.domain {
        return Err(TranslateError::Malformed(
            "hull and domain shader domains differ".into(),
        ));
    }
    if d.input_cps != h.output_cps {
        return Err(TranslateError::Malformed(format!(
            "the domain shader reads {} control points, the hull shader writes {}",
            d.input_cps, h.output_cps
        )));
    }
    Ok(())
}

/// The buffer slot of `cpin` in the vertex kernel (vmmate-dxil's rule): the first slot
/// below 16 that neither a vertex buffer nor the index buffer uses.
pub fn vs_out_slot(cfg: &ObjectConfig) -> Result<u32> {
    (0..16u32)
        .find(|s| *s != cfg.index_slot && !cfg.attributes.iter().any(|a| a.slot == *s))
        .ok_or_else(|| TranslateError::Unsupported("tessellation with 16 vertex buffers".into()))
}

fn lanes(mask: u8) -> Vec<char> {
    (0..4u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(lane)
        .collect()
}

/// Step 1: `vs` as a kernel writing `cpin` (rows = the hull shader's input registers).
pub fn translate_vs_kernel(
    vs: &[u8],
    hs: &[u8],
    ds: &[u8],
    cfg: &ObjectConfig,
) -> Result<Translated> {
    let h = hull(hs, false)?;
    check_pair(&h, &domain(ds, false)?)?;
    vs_kernel(&h, vs, cfg)
}

fn vs_kernel(h: &Hull, vs: &[u8], cfg: &ObjectConfig) -> Result<Translated> {
    let info = h.info();
    let (front, _) = parse(vs, ShaderKind::Vertex)?;
    let mut g = front.gen_for(Options::default())?;
    let io = plan_io(&g)?;
    g.ret = "return;".into();
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    let body = g.take_body();
    let out_slot = vs_out_slot(cfg)?;
    if cfg.index_slot >= 16 || cfg.attributes.iter().any(|a| a.slot == cfg.index_slot) {
        return Err(TranslateError::Malformed(format!(
            "index buffer slot {} is a vertex buffer slot",
            cfg.index_slot
        )));
    }
    let params = super::gs::resource_params(&g)?;
    let mut s = super::gs::header(&g);
    s.push_str(DRAW_STRUCT);
    s.push_str(LDW_HELPER);
    let helper: Vec<&str> = params.iter().map(|p| p.1.as_str()).collect();
    let _ = writeln!(
        s,
        "static void vmm_vs(thread float4 *v, thread float4 *o{}{}) {{",
        if helper.is_empty() { "" } else { ", " },
        helper.join(", ")
    );
    super::gs::locals(&g, &mut s);
    s.push_str(&body);
    s.push_str("}\n\n");
    let mut entry = vec![
        "uint vmm_t [[thread_position_in_grid]]".to_string(),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const uint *vmm_ib [[buffer({})]]", cfg.index_slot),
        format!("device float4 *vmm_cpin [[buffer({out_slot})]]"),
    ];
    let mut slots: Vec<u32> = cfg.attributes.iter().map(|a| a.slot).collect();
    slots.sort_unstable();
    slots.dedup();
    for sl in &slots {
        if *sl >= 16 {
            return Err(TranslateError::Malformed(format!(
                "vertex buffer slot {sl}"
            )));
        }
        entry.push(format!("device const uint *vmm_vb{sl} [[buffer({sl})]]"));
    }
    entry.extend(params.iter().map(|p| p.0.clone()));
    let n = info.input_cps;
    let _ = writeln!(s, "kernel void tess_vs({}) {{", entry.join(", "));
    let _ = writeln!(
        s,
        "    uint vmm_pg = vmm_t / {n}u;
    uint vmm_j = vmm_t - vmm_pg * {n}u;
    if (vmm_d.prims == 0u || vmm_pg >= vmm_d.prims * vmm_d.instances) {{
        return;
    }}
    uint inst = vmm_pg / vmm_d.prims;
    uint seq = (vmm_pg - inst * vmm_d.prims) * {n}u + vmm_j;
    uint idx = vmm_d.index_size != 0u ? vmm_index(vmm_ib, vmm_d, seq) : seq;
    uint vtx = vmm_d.index_size != 0u ? uint(int(idx) + vmm_d.base_vertex) : vmm_d.start_vertex + seq;
    float4 v[{}] = {{}};
    float4 o[{}] = {{}};",
        g.nin, g.nout
    );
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
    for e in g.ins_sig {
        let l = lane(e.mask.trailing_zeros().min(3) as u8);
        match e.system_value {
            6 => {
                let _ = writeln!(
                    s,
                    "    v[{}].{l} = as_type<float>(vmm_d.index_size != 0u ? idx : seq);",
                    e.register
                );
            }
            8 => {
                let _ = writeln!(s, "    v[{}].{l} = as_type<float>(inst);", e.register);
            }
            _ => {}
        }
    }
    let args: Vec<&str> = params.iter().map(|p| p.2.as_str()).collect();
    let _ = writeln!(
        s,
        "    vmm_vs(v, o{}{});",
        if args.is_empty() { "" } else { ", " },
        args.join(", ")
    );
    // rows = the hull shader's input registers, each element from the VS output with the
    // same semantic (lanes paired in order); unlinked rows read 0
    let r = info.vs_regs;
    let _ = writeln!(
        s,
        "    for (uint i = 0u; i < {r}u; i++) {{ vmm_cpin[vmm_t * {r}u + i] = float4(0.0); }}"
    );
    for e in h.ins.iter().filter(|e| e.register < r) {
        let Some(w) = front
            .outs_sig
            .iter()
            .find(|w| w.register < g.nout && same_semantic(e, w))
        else {
            continue;
        };
        let (dl, sl) = (lanes(e.mask), lanes(w.mask));
        let k = dl.len().min(sl.len());
        if k == 0 {
            continue;
        }
        let d: String = dl[..k].iter().collect();
        let sw: String = sl[..k].iter().collect();
        let _ = writeln!(
            s,
            "    vmm_cpin[vmm_t * {r}u + {}u].{d} = o[{}].{sw};",
            e.register, w.register
        );
    }
    s.push_str("}\n");
    Ok(Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Vertex,
        source: s,
        entry: "tess_vs",
        vertex_inputs: Vec::new(),
        inputs: io.inputs,
        resources: shader_resources(&g.res),
        threads_per_group: Some([KERNEL_THREADS, 1, 1]),
        writes_layer: false,
        color_outputs: 0,
        writes_depth: false,
    })
}

/// A resource parameter: (entry declaration, helper declaration, argument).
type ResParam = (String, String, String);

/// The kernels' resource entry parameters and call arguments (the hull shader's global
/// declarations), the file header (immediate constants) and the resources.
fn hull_resources(h: &Hull) -> Result<(Vec<ResParam>, String, ShaderResources)> {
    let gf = front_of(ShaderKind::Hull, &h.ins, &h.outs, h.globals.clone());
    let g = globals_gen(&gf)?;
    let p = super::gs::resource_params(&g)?;
    Ok((p, super::gs::header(&g), shader_resources(&g.res)))
}

fn call_args(fixed: &[&str], res: &[ResParam]) -> String {
    let mut a: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
    a.extend(res.iter().map(|p| p.2.clone()));
    a.join(", ")
}

fn phase_instrs(h: &Hull, own: &[Instruction]) -> Vec<Instruction> {
    let mut v = h.globals.clone();
    v.extend(own.iter().cloned());
    v
}

/// Step 2: the control-point phase (or a pass-through) per output control point.
pub fn translate_hs_kernel(vs: &[u8], hs: &[u8], ds: &[u8]) -> Result<Translated> {
    let _ = parse(vs, ShaderKind::Vertex)?;
    let h = hull(hs, false)?;
    check_pair(&h, &domain(ds, false)?)?;
    hs_kernel(&h)
}

fn hs_kernel(h: &Hull) -> Result<Translated> {
    let info = h.info();
    let (res, head, resources) = hull_resources(h)?;
    let mut s = head;
    s.push_str(DRAW_STRUCT);
    let (n_in, n_out, vr, cr) = (info.input_cps, info.output_cps, info.vs_regs, info.cp_regs);
    let body = match &h.cp {
        Some(own) => {
            let regs = TessRegs {
                icp: Some(CpRead {
                    buf: "vmm_cpin",
                    patch: "vmm_pg",
                    points: n_in,
                    rows: vr,
                    map: None,
                }),
                cp_id: Some("vmm_i"),
                prim: Some("vmm_prim"),
                ..Default::default()
            };
            let f = front_of(ShaderKind::Hull, &h.ins, &h.outs, phase_instrs(h, own));
            phase_fn(
                &mut s,
                "vmm_cp",
                &f,
                regs,
                &[
                    "uint vmm_pg",
                    "uint vmm_i",
                    "uint vmm_prim",
                    "device const float4 *vmm_cpin",
                ],
            )?;
            format!(
                "    vmm_cp({});",
                call_args(&["o", "vmm_pg", "vmm_i", "vmm_prim", "vmm_cpin"], &res)
            )
        }
        None => format!(
            "    for (uint r = 0u; r < {cr}u; r++) {{ o[r] = vmm_cpin[(vmm_pg * {n_in}u + min(vmm_i, {}u)) * {vr}u + r]; }}",
            n_in - 1
        ),
    };
    let mut entry = vec![
        "uint vmm_t [[thread_position_in_grid]]".to_string(),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const float4 *vmm_cpin [[buffer({CPIN_SLOT})]]"),
        format!("device float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]"),
    ];
    entry.extend(res.iter().map(|p| p.0.clone()));
    let _ = writeln!(
        s,
        "kernel void tess_hs({}) {{
    uint vmm_pg = vmm_t / {n_out}u;
    uint vmm_i = vmm_t - vmm_pg * {n_out}u;
    if (vmm_d.prims == 0u || vmm_pg >= vmm_d.prims * vmm_d.instances) {{
        return;
    }}
    uint vmm_prim = vmm_pg % vmm_d.prims;
    (void)vmm_prim;
    float4 o[{cr}] = {{}};
{body}
    for (uint r = 0u; r < {cr}u; r++) {{ vmm_cpout[vmm_t * {cr}u + r] = o[r]; }}
}}",
        entry.join(", ")
    );
    Ok(kernel_out(s, "tess_hs", resources))
}

fn kernel_out(source: String, entry: &'static str, resources: ShaderResources) -> Translated {
    Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Hull,
        source,
        entry,
        vertex_inputs: Vec::new(),
        inputs: Vec::new(),
        resources,
        threads_per_group: Some([KERNEL_THREADS, 1, 1]),
        writes_layer: false,
        color_outputs: 0,
        writes_depth: false,
    }
}

/// Step 3: the fork and join phases per patch, writing `pc` and the factors.
pub fn translate_pc_kernel(vs: &[u8], hs: &[u8], ds: &[u8]) -> Result<Translated> {
    let _ = parse(vs, ShaderKind::Vertex)?;
    let h = hull(hs, false)?;
    check_pair(&h, &domain(ds, false)?)?;
    pc_kernel(&h)
}

fn pc_kernel(h: &Hull) -> Result<Translated> {
    let info = h.info();
    let iso = h.domain == 1;
    let factors = h.factors()?;
    let (res, head, resources) = hull_resources(h)?;
    let mut s = head;
    s.push_str(DRAW_STRUCT);
    if iso {
        s.push_str(ISO_HELPER);
    }
    let (n_in, n_out, vr, cr, pr) = (
        info.input_cps,
        info.output_cps,
        info.vs_regs,
        info.cp_regs,
        info.pc_regs,
    );
    let mut calls = String::new();
    let params = [
        "uint vmm_fi",
        "uint vmm_pg",
        "uint vmm_prim",
        "device const float4 *vmm_cpin",
        "device const float4 *vmm_cpout",
    ];
    for (k, (p, join)) in h
        .forks
        .iter()
        .map(|p| (p, false))
        .chain(h.joins.iter().map(|p| (p, true)))
        .enumerate()
    {
        let regs = TessRegs {
            icp: Some(CpRead {
                buf: "vmm_cpin",
                patch: "vmm_pg",
                points: n_in,
                rows: vr,
                map: None,
            }),
            ocp: Some(CpRead {
                buf: "vmm_cpout",
                patch: "vmm_pg",
                points: n_out,
                rows: cr,
                map: None,
            }),
            // join phases read what the fork phases wrote (the same register file)
            pc: join.then_some(PcRead {
                buf: "o",
                patch: None,
                rows: pr,
                map: None,
            }),
            inst_id: Some("vmm_fi"),
            prim: Some("vmm_prim"),
            ..Default::default()
        };
        let name = format!("vmm_phase{k}");
        let f = front_of(ShaderKind::Hull, &h.ins, &h.pcs, phase_instrs(h, &p.instrs));
        phase_fn(&mut s, &name, &f, regs, &params)?;
        let _ = writeln!(
            calls,
            "    for (uint vmm_k = 0u; vmm_k < {}u; vmm_k++) {{ {name}({}); }}",
            p.instances,
            call_args(
                &["o", "vmm_k", "vmm_pg", "vmm_prim", "vmm_cpin", "vmm_cpout"],
                &res
            )
        );
    }
    let mut entry = vec![
        "uint vmm_t [[thread_position_in_grid]]".to_string(),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const float4 *vmm_cpin [[buffer({CPIN_SLOT})]]"),
        format!("device const float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]"),
        format!("device float4 *vmm_pc [[buffer({PC_SLOT})]]"),
        format!(
            "device {} *vmm_tf [[buffer({FACTOR_SLOT})]]",
            if iso { "uint4" } else { "half" }
        ),
    ];
    entry.extend(res.iter().map(|p| p.0.clone()));
    let maxf = info.max_factor.clamp(1.0, 64.0);
    let per = info.factor_bytes() / 2;
    let mut tf = String::new();
    // D3D culls a patch whose factor is <= 0 or NaN (NaN by its bits: fast math may fold
    // isnan away)
    let factor = |reg: u32, l: u8| {
        let x = format!("o[{reg}].{}", lane(l));
        format!(
            "(as_type<uint>({x}) & 0x7fffffffu) > 0x7f800000u ? 0.0 : clamp({x}, 0.0, {maxf:?})"
        )
    };
    if iso {
        let (lines, points) = iso_bounds(info.max_factor);
        let _ = writeln!(
            tf,
            "    float vmm_dn = ({});
    float vmm_dt = ({});
    uint2 vmm_c = vmm_iso_counts(vmm_dn, vmm_dt, {});
    vmm_tf[vmm_t] = uint4(as_type<uint>(vmm_dn), as_type<uint>(vmm_dt), min(vmm_c.x, {lines}u), min(vmm_c.y, {points}u));",
            factor(factors[0].0, factors[0].1),
            factor(factors[1].0, factors[1].1),
            info.partitioning
        );
    }
    for (k, (reg, l)) in factors.iter().enumerate().filter(|_| !iso) {
        // Metal culls a 0 edge
        let _ = writeln!(
            tf,
            "    vmm_tf[vmm_t * {per}u + {k}u] = half({});",
            factor(*reg, *l)
        );
    }
    let _ = writeln!(
        s,
        "kernel void tess_pc({}) {{
    uint vmm_pg = vmm_t;
    if (vmm_d.prims == 0u || vmm_pg >= vmm_d.prims * vmm_d.instances) {{
        return;
    }}
    uint vmm_prim = vmm_pg % vmm_d.prims;
    (void)vmm_prim;
    float4 o[{pr}] = {{}};
{calls}    for (uint r = 0u; r < {pr}u; r++) {{ vmm_pc[vmm_t * {pr}u + r] = o[r]; }}
{tf}}}",
        entry.join(", ")
    );
    Ok(kernel_out(s, "tess_pc", resources))
}

/// Step 4: the domain shader as a post-tessellation vertex function.
pub fn translate_ds(vs: &[u8], hs: &[u8], ds: &[u8]) -> Result<Translated> {
    let _ = parse(vs, ShaderKind::Vertex)?;
    let h = hull(hs, false)?;
    let d = domain(ds, false)?;
    check_pair(&h, &d)?;
    let info = h.info();
    ds_function(
        &d,
        info.output_cps,
        info.cp_regs,
        info.pc_regs,
        map_of(&d.front.ins_sig, h.cpout_sig(), "vmm_cpmap"),
        map_of(&d.pcs, &h.pcs, "vmm_pcmap"),
    )
}

fn ds_function(
    d: &Domain,
    points: u32,
    cp_regs: u32,
    pc_regs: u32,
    cpmap: Option<(Vec<u32>, &'static str)>,
    pcmap: Option<(Vec<u32>, &'static str)>,
) -> Result<Translated> {
    let quad = d.domain == 3;
    let regs = TessRegs {
        icp: Some(CpRead {
            buf: "vmm_cpout",
            patch: "vmm_pid",
            points,
            rows: cp_regs,
            map: cpmap.clone(),
        }),
        pc: Some(PcRead {
            buf: "vmm_pc",
            patch: Some("vmm_pid"),
            rows: pc_regs,
            map: pcmap.clone(),
        }),
        prim: Some("(vmm_pid % max(vmm_d.prims, 1u))"),
        domain: Some(if quad {
            "float4(vmm_loc, 0.0, 0.0)"
        } else {
            "float4(vmm_loc, 0.0)"
        }),
        ds_stage: format!(
            "[[patch({}, {points})]] vertex",
            if quad { "quad" } else { "triangle" }
        ),
        ..Default::default()
    };
    let front = &d.front;
    let mut g = front.gen_for(Options::default())?;
    g.tess = Some(regs);
    let mut io = plan_io(&g)?;
    g.ret = if io.out_fields.is_empty() {
        "return;".into()
    } else {
        "return finish(o, o_s);".into()
    };
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    io.params.extend([
        "uint vmm_pid [[patch_id]]".to_string(),
        format!(
            "{} vmm_loc [[position_in_patch]]",
            if quad { "float2" } else { "float3" }
        ),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]"),
        format!("device const float4 *vmm_pc [[buffer({PC_SLOT})]]"),
    ]);
    let body = g.take_body();
    let mut src = assemble(&g, &io, &body);
    let mut extra = String::from(DRAW_STRUCT);
    map_decl(&mut extra, &cpmap);
    map_decl(&mut extra, &pcmap);
    let head = "using namespace metal;\n\n";
    if let Some(at) = src.find(head) {
        src.insert_str(at + head.len(), &extra);
    }
    Ok(Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Domain,
        source: src,
        entry: "tess_ds",
        vertex_inputs: Vec::new(),
        inputs: Vec::new(),
        resources: shader_resources(&g.res),
        threads_per_group: None,
        writes_layer: io.layer,
        color_outputs: 0,
        writes_depth: false,
    })
}

/// A hull or domain shader alone (CreateShader's check and the resources its stage binds):
/// every part translated with its own layouts (no other stage linked).
pub fn describe(bytes: &[u8]) -> Result<Translated> {
    describe_with(bytes, false)
}

/// [`describe`]; `isolines`: an isoline hull or domain shader is described as
/// [`translate_isoline`] translates it (the executor's `VMMATE_DXBC_NEXT`) instead of
/// refused.
pub fn describe_with(bytes: &[u8], isolines: bool) -> Result<Translated> {
    let (_, kind) = super::gs::container(bytes)?;
    match kind {
        ShaderKind::Hull => {
            let h = hull(bytes, isolines)?;
            h.factors()?;
            let mut t = hs_kernel(&h)?;
            let pc = pc_kernel(&h)?;
            // (the phases' resources are the global declarations: the same lists)
            t.resources = pc.resources;
            Ok(t)
        }
        ShaderKind::Domain => {
            let d = domain(bytes, isolines)?;
            let rows = sig_regs(&d.front.ins_sig);
            let pcs = sig_regs(&d.pcs);
            if d.domain == 1 {
                // the bounds of a hull shader declaring no maximum factor (64)
                return iso_ds_kernel(
                    &d,
                    [d.input_cps, rows, pcs],
                    (None, None),
                    1,
                    iso_bounds(64.0),
                );
            }
            ds_function(&d, d.input_cps, rows, pcs, None, None)
        }
        k => Err(TranslateError::Malformed(format!(
            "{k:?} shader is not a hull or domain shader"
        ))),
    }
}

// Isolines (D3D11_SB_TESSELLATOR_DOMAIN 1). Metal's tessellator has triangle and quad
// domains only, so an isoline draw replaces steps 4 (the post-tessellation vertex function)
// with three parts of our own (docs/designs/dxbc-refusals.md):
//
// 4a. the patch-constant kernel (step 3) writes one 16-byte record per patch to the factor
//     buffer: the line density and detail factors (as f32 bits, after the HS's maximum
//     factor; <= 0 or NaN: 0, the patch is culled), then the lines and points per line the
//     D3D11 fixed-function tessellator makes of them ([ISO_HELPER]);
// 4b. the scan kernel ([Isoline::scan], one threadgroup): an exclusive prefix sum of the
//     patches' vertex and index counts into the base table, in patch order; a patch past the
//     executor's capacity (ISO_CAP_SLOT) is culled (lines = 0; the patches kept are a
//     prefix, so D3D's primitive order holds); the indexed indirect draw arguments;
// 4c. the domain kernel ([Isoline::ds]), one thread per (point slot, patch) on a 2D grid of
//     (lines * points, patches): a point that exists runs the domain shader at its domain
//     location and writes its output registers to the vertex buffer and its index (and the
//     line's strip restart) to the index buffer;
// 4d. the draw ([Isoline::draw]): a vertex function reading those registers by vertex_id,
//     drawn as an indexed line strip (uint32 indices, restart 0xffffffff) from the indirect
//     arguments.

/// Isoline draws: compute-stage buffer slots of the per-patch base table (uint2: first
/// vertex, first index), the domain kernel's output vertices (float4 rows; also the draw
/// function's), its line-strip indices (uint32), the indirect draw arguments
/// (MTLDrawIndexedPrimitivesIndirectArguments) and the capacity (uint2: vertices, indices).
pub const ISO_BASE_SLOT: u32 = 4;
pub const ISO_OUT_SLOT: u32 = 5;
pub const ISO_INDEX_SLOT: u32 = 6;
pub const ISO_ARGS_SLOT: u32 = 7;
pub const ISO_CAP_SLOT: u32 = 8;
/// Threads of the scan kernel's single threadgroup.
pub const ISO_SCAN_THREADS: u32 = 256;
/// Bytes of one patch's isoline record in the factor buffer.
pub const ISO_RECORD_BYTES: u32 = 16;

/// The D3D11 reference tessellator's isoline factor processing and 1D point placement
/// (16.16 fixed point), after Microsoft's D3D11 fixed-function tessellator reference (MIT
/// licence; Mesa src/gallium/auxiliary/tessellator).
const ISO_HELPER: &str = "struct VmmTfCtx {
    int frac;
    int half_points;
    int split;
    uint inv_floor;
    uint inv_ceil;
};

struct VmmIso {
    bool culled;
    bool dn_odd;
    int dn;
    bool dt_odd;
    int dt;
};

static inline int vmm_fxp(float f) { return int(fma(f, 65536.0f, 0.5f)); }
static inline int vmm_fceil(int x) { return (x & 0xffff) != 0 ? (x & 0x7fff0000) + 0x10000 : x; }
static inline int vmm_ffloor(int x) { return x & 0x7fff0000; }
static inline uint vmm_rmsb(uint v) { return v == 0u ? 0u : v & ~(1u << (31u - clz(v))); }

static inline int vmm_npoints(bool odd, int f) {
    int r = vmm_fceil((f + (odd ? 0x10001 : 1)) / 2) >> 15;
    return odd ? r : r + 1;
}

static inline VmmTfCtx vmm_tfctx(bool odd, int f) {
    VmmTfCtx c;
    int h = (f + 1) / 2;
    if (odd || h == 0x8000) {
        h += 0x8000;
    }
    int fl = vmm_ffloor(h);
    int ce = vmm_fceil(h);
    c.frac = h - fl;
    c.half_points = ce >> 16;
    if (ce == fl) {
        c.split = c.half_points + 1;
    } else if (odd) {
        c.split = fl == 0x10000 ? 0 : int(vmm_rmsb(uint((fl >> 16) - 1)) << 1) + 1;
    } else {
        c.split = int(vmm_rmsb(uint(fl >> 16)) << 1) + 1;
    }
    int nf = (fl * 2) >> 16;
    int nc = (ce * 2) >> 16;
    if (odd) {
        nf -= 1;
        nc -= 1;
    }
    c.inv_floor = uint(vmm_fxp(1.0f / float(max(nf, 1))));
    c.inv_ceil = uint(vmm_fxp(1.0f / float(max(nc, 1))));
    return c;
}

static inline float vmm_place(VmmTfCtx c, bool odd, int p) {
    bool flip = p >= c.half_points;
    if (flip) {
        p = (c.half_points << 1) - p - int(odd);
    }
    if (p == c.half_points) {
        return 0.5f;
    }
    uint ic = uint(p);
    uint ifl = p > c.split ? ic - 1u : ic;
    uint loc = (ifl * c.inv_floor * uint(0x10000 - c.frac) + ic * c.inv_ceil * uint(c.frac) + 0x8000u) >> 16;
    if (flip) {
        loc = 0x10000u - loc;
    }
    return float(loc >> 16) + float(loc & 0xffffu) / 65536.0f;
}

static inline VmmIso vmm_iso(float dn, float dt, int part) {
    VmmIso s;
    s.culled = !(dn > 0.0f) || !(dt > 0.0f);
    dn = ceil(clamp(dn, 1.0f, 64.0f));
    bool integer = part <= 2;
    dt = clamp(dt, part == 4 ? 2.0f : 1.0f, part == 3 ? 63.0f : 64.0f);
    if (integer) {
        dt = ceil(dt);
    }
    s.dt_odd = integer ? (int(dt) & 1) != 0 : part == 3;
    s.dt = vmm_fxp(dt);
    s.dn_odd = (int(dn) & 1) != 0;
    s.dn = vmm_fxp(dn);
    return s;
}

static inline uint2 vmm_iso_counts(float dn, float dt, int part) {
    VmmIso s = vmm_iso(dn, dt, part);
    if (s.culled) {
        return uint2(0u);
    }
    return uint2(uint(vmm_npoints(s.dn_odd, s.dn) - 1), uint(vmm_npoints(s.dt_odd, s.dt)));
}

static inline float2 vmm_iso_loc(float dn, float dt, int part, int line, int point) {
    VmmIso s = vmm_iso(dn, dt, part);
    float v = vmm_place(vmm_tfctx(s.dn_odd, s.dn), s.dn_odd, line);
    float u = vmm_place(vmm_tfctx(s.dt_odd, s.dt), s.dt_odd, point);
    return float2(u, v);
}

";

/// A register map (`map_of`).
type RegMap = Option<(Vec<u32>, &'static str)>;

/// Lines per patch and points per line an isoline hull shader with maximum factor `maxf`
/// can make at most (the patch-constant kernel clamps both factors to it).
fn iso_bounds(maxf: f32) -> (u32, u32) {
    let m = maxf.clamp(1.0, 64.0).ceil() as u32;
    (m, (m + 1).min(64) + 1)
}

/// The kernels and functions of an isoline draw (steps 1-3 as for the other domains, then
/// 4a-4d above). Backend contract: dispatch `vs`, `hs` and `pc` as for the other domains
/// (`pc` writes [`ISO_RECORD_BYTES`] per patch to the factor buffer), then `scan` as one
/// threadgroup of [`ISO_SCAN_THREADS`] with the factor buffer, the base table (8 bytes per
/// patch), the arguments (20 bytes) and the capacity, then `ds` over a grid of (`lines *
/// points`, patches) threads with `cpout`, `pc`, the factor buffer, the base table, the
/// vertex buffer (capacity.x * `out_regs` * 16 bytes) and the index buffer (capacity.y * 4
/// bytes) and the domain shader's resources; then draw the line strip with `draw` as the
/// vertex function (the vertex buffer at [`ISO_OUT_SLOT`]) and the pixel shader.
#[derive(Debug, Clone)]
pub struct Isoline {
    pub info: TessInfo,
    /// Lines per patch and points per line at most (the domain kernel's grid width is
    /// their product).
    pub lines: u32,
    pub points: u32,
    /// float4 rows per output vertex.
    pub out_regs: u32,
    pub vs: Translated,
    pub hs: Translated,
    pub pc: Translated,
    pub scan: Translated,
    pub ds: Translated,
    pub draw: Translated,
}

/// An isoline draw of (`vs`, `hs`, `ds`) (see [`Isoline`]).
pub fn translate_isoline(vs: &[u8], hs: &[u8], ds: &[u8], cfg: &ObjectConfig) -> Result<Isoline> {
    let h = hull(hs, true)?;
    let d = domain(ds, true)?;
    check_pair(&h, &d)?;
    if h.domain != 1 {
        return Err(TranslateError::Malformed(
            "translate_isoline on a triangle or quad hull shader".into(),
        ));
    }
    let info = h.info();
    let (lines, points) = iso_bounds(info.max_factor);
    let cpmap = map_of(&d.front.ins_sig, h.cpout_sig(), "vmm_cpmap");
    let pcmap = map_of(&d.pcs, &h.pcs, "vmm_pcmap");
    let ds_kernel = iso_ds_kernel(
        &d,
        [info.output_cps, info.cp_regs, info.pc_regs],
        (cpmap, pcmap),
        info.partitioning,
        (lines, points),
    )?;
    Ok(Isoline {
        info,
        lines,
        points,
        out_regs: sig_regs(&d.front.outs_sig),
        vs: vs_kernel(&h, vs, cfg)?,
        hs: hs_kernel(&h)?,
        pc: pc_kernel(&h)?,
        scan: Translated {
            threads_per_group: Some([ISO_SCAN_THREADS, 1, 1]),
            ..kernel_out(iso_scan(), "tess_iso_scan", ShaderResources::default())
        },
        ds: ds_kernel,
        draw: iso_draw(&d)?,
    })
}

/// Step 4b (no shader-specific part).
fn iso_scan() -> String {
    let n = ISO_SCAN_THREADS;
    let mut s = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    s.push_str(DRAW_STRUCT);
    let _ = writeln!(
        s,
        "kernel void tess_iso_scan(uint vmm_l [[thread_index_in_threadgroup]], constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]], device uint4 *vmm_tf [[buffer({FACTOR_SLOT})]], device uint2 *vmm_base [[buffer({ISO_BASE_SLOT})]], device uint *vmm_args [[buffer({ISO_ARGS_SLOT})]], constant uint2 &vmm_cap [[buffer({ISO_CAP_SLOT})]]) {{
    threadgroup uint2 vmm_s[{n}];
    threadgroup uint2 vmm_tot;
    threadgroup atomic_uint vmm_kept;
    if (vmm_l == 0u) {{
        vmm_tot = uint2(0u);
        atomic_store_explicit(&vmm_kept, 0u, memory_order_relaxed);
    }}
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint vmm_n = vmm_d.prims == 0u ? 0u : vmm_d.prims * vmm_d.instances;
    for (uint vmm_c = 0u; vmm_c < vmm_n; vmm_c += {n}u) {{
        uint vmm_p = vmm_c + vmm_l;
        uint2 vmm_k = uint2(0u);
        if (vmm_p < vmm_n) {{
            uint4 vmm_f = vmm_tf[vmm_p];
            vmm_k = uint2(vmm_f.z * vmm_f.w, vmm_f.z * (vmm_f.w + 1u));
        }}
        vmm_s[vmm_l] = vmm_k;
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint vmm_o = 1u; vmm_o < {n}u; vmm_o <<= 1u) {{
            uint2 vmm_x = vmm_l >= vmm_o ? vmm_s[vmm_l - vmm_o] : uint2(0u);
            threadgroup_barrier(mem_flags::mem_threadgroup);
            vmm_s[vmm_l] = addsat(vmm_s[vmm_l], vmm_x);
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }}
        uint2 vmm_i = addsat(vmm_tot, vmm_s[vmm_l]);
        if (vmm_p < vmm_n) {{
            vmm_base[vmm_p] = vmm_i - vmm_k;
            if (vmm_i.x <= vmm_cap.x && vmm_i.y <= vmm_cap.y) {{
                atomic_fetch_max_explicit(&vmm_kept, vmm_i.y, memory_order_relaxed);
            }} else {{
                vmm_tf[vmm_p].z = 0u;
            }}
        }}
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (vmm_l == {}u) {{
            vmm_tot = vmm_i;
        }}
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }}
    if (vmm_l == 0u) {{
        vmm_args[0] = atomic_load_explicit(&vmm_kept, memory_order_relaxed);
        vmm_args[1] = 1u;
        vmm_args[2] = 0u;
        vmm_args[3] = 0u;
        vmm_args[4] = 0u;
    }}
}}",
        n - 1
    );
    s
}

/// Step 4c: the domain shader at each point of each line, as a kernel.
/// `rows`: control points, rows per control point, rows per patch; `maps`: the control
/// point and patch constant register maps; `bounds`: lines per patch, points per line.
fn iso_ds_kernel(
    d: &Domain,
    [cps, cp_regs, pc_regs]: [u32; 3],
    (cpmap, pcmap): (RegMap, RegMap),
    partitioning: u32,
    (lines, points): (u32, u32),
) -> Result<Translated> {
    let regs = TessRegs {
        icp: Some(CpRead {
            buf: "vmm_cpout",
            patch: "vmm_pid",
            points: cps,
            rows: cp_regs,
            map: cpmap.clone(),
        }),
        pc: Some(PcRead {
            buf: "vmm_pc",
            patch: Some("vmm_pid"),
            rows: pc_regs,
            map: pcmap.clone(),
        }),
        prim: Some("(vmm_pid % max(vmm_d.prims, 1u))"),
        domain: Some("float4(vmm_loc, 0.0, 0.0)"),
        ..Default::default()
    };
    let g = d.front.gen_for(Options::default())?;
    let res = super::gs::resource_params(&g)?;
    let nout = g.nout;
    let mut s = super::gs::header(&g);
    s.push_str(DRAW_STRUCT);
    s.push_str(ISO_HELPER);
    map_decl(&mut s, &cpmap);
    map_decl(&mut s, &pcmap);
    let resources = phase_fn(
        &mut s,
        "vmm_ds",
        &d.front,
        regs,
        &[
            "uint vmm_pid",
            "float2 vmm_loc",
            "constant VmmGsDraw &vmm_d",
            "device const float4 *vmm_cpout",
            "device const float4 *vmm_pc",
        ],
    )?;
    let mut entry = vec![
        "uint2 vmm_t [[thread_position_in_grid]]".to_string(),
        format!("constant VmmGsDraw &vmm_d [[buffer({DRAW_SLOT})]]"),
        format!("device const float4 *vmm_cpout [[buffer({CPOUT_SLOT})]]"),
        format!("device const float4 *vmm_pc [[buffer({PC_SLOT})]]"),
        format!("device const uint4 *vmm_tf [[buffer({FACTOR_SLOT})]]"),
        format!("device const uint2 *vmm_base [[buffer({ISO_BASE_SLOT})]]"),
        format!("device float4 *vmm_dsout [[buffer({ISO_OUT_SLOT})]]"),
        format!("device uint *vmm_idx [[buffer({ISO_INDEX_SLOT})]]"),
    ];
    entry.extend(res.iter().map(|p| p.0.clone()));
    let slots = lines * points;
    let _ = writeln!(
        s,
        "kernel void tess_iso_ds({}) {{
    uint vmm_pid = vmm_t.y;
    if (vmm_d.prims == 0u || vmm_pid >= vmm_d.prims * vmm_d.instances || vmm_t.x >= {slots}u) {{
        return;
    }}
    uint4 vmm_f = vmm_tf[vmm_pid];
    uint vmm_ln = vmm_t.x / {points}u;
    uint vmm_pt = vmm_t.x - vmm_ln * {points}u;
    if (vmm_ln >= vmm_f.z || vmm_pt >= vmm_f.w) {{
        return;
    }}
    uint2 vmm_b = vmm_base[vmm_pid];
    uint vmm_vi = vmm_b.x + vmm_ln * vmm_f.w + vmm_pt;
    uint vmm_ii = vmm_b.y + vmm_ln * (vmm_f.w + 1u) + vmm_pt;
    vmm_idx[vmm_ii] = vmm_vi;
    if (vmm_pt + 1u == vmm_f.w) {{
        vmm_idx[vmm_ii + 1u] = 0xffffffffu;
    }}
    float2 vmm_loc = vmm_iso_loc(as_type<float>(vmm_f.x), as_type<float>(vmm_f.y), {partitioning}, int(vmm_ln), int(vmm_pt));
    float4 o[{nout}] = {{}};
    vmm_ds({});
    for (uint vmm_k = 0u; vmm_k < {nout}u; vmm_k++) {{ vmm_dsout[vmm_vi * {nout}u + vmm_k] = o[vmm_k]; }}
}}",
        entry.join(", "),
        call_args(
            &["o", "vmm_pid", "vmm_loc", "vmm_d", "vmm_cpout", "vmm_pc"],
            &res
        )
    );
    let mut t = kernel_out(s, "tess_iso_ds", resources);
    t.kind = ShaderKind::Domain;
    Ok(t)
}

/// Step 4d: the vertex function of the line strip (the domain shader's output plumbing).
fn iso_draw(d: &Domain) -> Result<Translated> {
    let decls: Vec<Instruction> = d
        .front
        .instrs
        .iter()
        .filter(|i| i.op.name.starts_with("dcl_output"))
        .cloned()
        .collect();
    let front = front_of(
        ShaderKind::Domain,
        &d.front.ins_sig,
        &d.front.outs_sig,
        decls,
    );
    let mut g = front.gen_for(Options::default())?;
    g.tess = Some(TessRegs {
        ds_stage: "vertex".into(),
        ..Default::default()
    });
    let mut io = plan_io(&g)?;
    let n = g.nout;
    let body = if io.out_fields.is_empty() {
        "    return;\n".to_string()
    } else {
        format!(
            "    for (uint vmm_k = 0u; vmm_k < {n}u; vmm_k++) {{ o[vmm_k] = vmm_dsout[vmm_vid * {n}u + vmm_k]; }}\n    return finish(o, o_s);\n"
        )
    };
    io.params.extend([
        "uint vmm_vid [[vertex_id]]".to_string(),
        format!("device const float4 *vmm_dsout [[buffer({ISO_OUT_SLOT})]]"),
    ]);
    Ok(Translated {
        specload: false,
        hwld: false,
        kind: ShaderKind::Domain,
        source: assemble(&g, &io, &body),
        entry: "tess_ds",
        vertex_inputs: Vec::new(),
        inputs: Vec::new(),
        resources: shader_resources(&g.res),
        threads_per_group: None,
        writes_layer: io.layer,
        color_outputs: 0,
        writes_depth: false,
    })
}
