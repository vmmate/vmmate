//! The D3D12 root binding model of DXBC shaders ([`super::translate_root`]): the body keeps the
//! slot model's names (`cb#`, `t#`, `s#`, `u#`, `uc#`, `vmm_uav_bytes`), and the function's
//! top defines them as locals read from the root arguments and the descriptor heap records
//! (contract: vmmate-dxil `msl/root.rs`; indices: [`super::bindidx`]).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::memory::{SrvKind, UavKind};
use super::root::{self, ResClass, RootLayout, RootLoc};
use super::{Gen, Result, TranslateError, resource, unsupported};
use crate::ShaderKind;
use crate::opcodes::reg;
use crate::program::Instruction;

/// What the executor binds for a root-model translation besides the root arguments, the heaps
/// record and (vertex shaders) the vertex buffers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootBindings {
    /// Static samplers MSL cannot express as `constexpr sampler` that the shader samples
    /// with: bind the sampler of `RootLayout::static_samplers[i]` at `[[sampler(slot)]]`, as
    /// (index into `static_samplers`, slot), ascending.
    pub sampler_slots: Vec<(usize, u32)>,
}

/// The program-scope types, entry parameters and body-top locals of a root-model function.
#[derive(Debug, Clone, Default)]
pub(super) struct RootParts {
    pub types: String,
    pub params: Vec<String>,
    pub locals: Vec<String>,
}

/// Root constants backing a constant buffer are copied into a local float4 array of at most this
/// many rows (D3D12 allows 64 values = 16 rows; a larger declared cbuffer reads 0 past them).
const ROOT_CONSTANT_ROWS: u32 = 64;

impl Gen<'_> {
    /// The qualifier raw / structured UAV u`n`'s pointer starts with: device-coherent when it is
    /// declared globallycoherent (the slot model's rule, `super::coherent`).
    fn coherent_prefix(&self, n: u32) -> &'static str {
        if self.res.coherent.contains(&n) {
            super::COHERENT_BUFFER
        } else {
            ""
        }
    }

    fn visible(&self, v: u32) -> bool {
        use root::visibility as vis;
        match self.kind {
            ShaderKind::Compute => true,
            ShaderKind::Vertex => v == vis::ALL || v == vis::VERTEX,
            ShaderKind::Pixel => v == vis::ALL || v == vis::PIXEL,
            _ => v == vis::ALL,
        }
    }

    /// (lower, upper, space) of declaration `id` of `class`.
    fn range_of(&self, class: ResClass, id: u32) -> Result<(u32, u32, u32)> {
        self.ranges
            .get(&(class as u8, id))
            .copied()
            .ok_or_else(|| TranslateError::Malformed(format!("{class:?} id {id} not declared")))
    }

    fn locate_decl(&self, l: &RootLayout, class: ResClass, id: u32) -> Result<RootLoc> {
        let (lower, upper, space) = self.range_of(class, id)?;
        if upper != lower {
            return unsupported(format!(
                "SM 5.1 resource arrays ({class:?} registers {lower}..={upper} space {space})"
            ));
        }
        root::locate(l, class, space, lower, 1, &|v| self.visible(v)).map_or_else(
            || {
                unsupported(format!(
                    "{class:?} register {lower} space {space} is not in the root signature"
                ))
            },
            Ok,
        )
    }

    /// SM 5.1: every resource operand names a declared id at its lower register with an
    /// immediate index (resource arrays and dynamic indexing are refused).
    pub(super) fn check_sm51_operands(&self, instrs: &[Instruction]) -> Result<()> {
        for i in instrs {
            if super::decl_class(i.op.name).is_some() {
                continue;
            }
            for o in &i.operands {
                let class = match o.ty {
                    reg::CONSTANT_BUFFER => ResClass::Cbv,
                    reg::RESOURCE => ResClass::Srv,
                    reg::SAMPLER => ResClass::Sampler,
                    reg::UNORDERED_ACCESS_VIEW => ResClass::Uav,
                    _ => continue,
                };
                let id = Self::reg_index(o, 0)?;
                let (lower, _, _) = self.range_of(class, id)?;
                match o.indices.get(1) {
                    Some(x) if x.rel.is_none() && x.imm == u64::from(lower) => {}
                    Some(x) if x.rel.is_none() => {
                        return unsupported(format!(
                            "SM 5.1 {class:?} id {id} register {} outside its declaration",
                            x.imm
                        ));
                    }
                    _ => {
                        return unsupported(format!(
                            "SM 5.1 dynamic indexing of {class:?} id {id}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Root-model preparation after the declaration scan: raw / structured SRVs become device
    /// buffers (virtual sizes-table entries past the raw UAVs), constant buffers backed by root
    /// constants get their local array's length, and the parts `io::assemble` emits are built.
    pub(super) fn prepare_root(&mut self) -> Result<RootBindings> {
        let l = self
            .root
            .clone()
            .ok_or_else(|| TranslateError::Malformed("not the root binding model".into()))?;
        self.res.cb_refs = false;
        let first = self
            .res
            .uavs
            .iter()
            .filter(|(_, k)| !matches!(k, UavKind::Typed { .. }))
            .map(|(n, _)| n + 1)
            .max()
            .unwrap_or(0);
        let raw_srvs: Vec<u32> = self
            .res
            .textures
            .iter()
            .filter(|(_, s)| s.kind != SrvKind::Typed)
            .map(|(n, _)| *n)
            .collect();
        self.res.srv_buffers = raw_srvs
            .iter()
            .zip(first..)
            .map(|(&n, slot)| (n, slot))
            .collect();
        let ids: Vec<u32> = self.res.cbuffers.keys().copied().collect();
        for n in ids {
            if let RootLoc::Constants { num, .. } = self.locate_decl(&l, ResClass::Cbv, n)? {
                let rows = num.div_ceil(4);
                let sized = self.res.cb_sized.contains(&n);
                let len = self.res.cbuffers.get(&n).copied().unwrap_or(rows);
                let len = if sized { len.max(rows) } else { rows };
                if len > ROOT_CONSTANT_ROWS {
                    return unsupported(format!("cb{n} of {len} rows backed by root constants"));
                }
                self.res.cbuffers.insert(n, len);
            }
        }
        for &n in self.res.cbuffers.keys() {
            if let RootLoc::Table { .. } = self.locate_decl(&l, ResClass::Cbv, n)? {
                self.cb_checked.insert(n);
            }
        }
        let (parts, bindings) = self.root_parts(&l)?;
        self.root_parts = Some(parts);
        Ok(bindings)
    }

    /// Row `ix` of descriptor-table constant buffer cb`n` (root model): rows past the record's
    /// size (`vmm_cbr{n}`) read 0 and are never loaded (a branch, not a select).
    pub(super) fn checked_cb(
        &self,
        n: u32,
        ix: Option<&crate::program::Index>,
        len: u32,
    ) -> Result<String> {
        let len = len.max(1);
        let row = match ix {
            None => "0u".to_string(),
            Some(x) => match &x.rel {
                None => {
                    if x.imm >= u64::from(len) {
                        return Err(TranslateError::Malformed(format!(
                            "cb{n}[{}] out of range (size {len})",
                            x.imm
                        )));
                    }
                    format!("{}u", x.imm)
                }
                Some(r) => format!("(({}).x + {}u)", self.src(r, super::Ty::U)?, x.imm as u32),
            },
        };
        Ok(format!(
            "(({row} < vmm_cbr{n}) ? cb{n}[min({row}, {}u)] : float4(0.0))",
            len - 1
        ))
    }

    /// A local holding the checked heap index of table location `loc` (record `root + base`,
    /// record 0 past the heap's count).
    fn heap_index(
        parts: &mut RootParts,
        name: &str,
        param: usize,
        base: u32,
        sampler: bool,
    ) -> String {
        let cnt = if sampler {
            "vmm_heaps.smp_count"
        } else {
            "vmm_heaps.res_count"
        };
        let v = format!("vmm_hi_{name}");
        // in 64 bits: a root index near u32::MAX plus the offset lands on record 0, not on a
        // wrapped valid record
        parts.locals.push(format!(
            "ulong {v}w = ulong(vmm_root.p{param}) + {base}ul; uint {v} = {v}w < ulong({cnt}) ? uint({v}w) : 0u;"
        ));
        v
    }

    fn root_parts(&self, l: &RootLayout) -> Result<(RootParts, RootBindings)> {
        let mut p = RootParts {
            types: root::root_struct_msl(l).map_err(TranslateError::Malformed)?,
            ..Default::default()
        };
        p.types.push_str(root::HEAP_RECORDS_MSL);
        p.params.push(format!(
            "constant VmmRoot &vmm_root [[buffer({})]]",
            l.arg_buffer_index
        ));
        p.params.push(format!(
            "constant VmmHeaps &vmm_heaps [[buffer({})]]",
            l.heaps_index
        ));
        let mut bindings = RootBindings::default();
        let rec = |ty: &str| format!("((device const {ty} *)vmm_heaps.res)");
        // constant buffers
        for (&n, &len) in &self.res.cbuffers {
            match self.locate_decl(l, ResClass::Cbv, n)? {
                RootLoc::Constants { param, num } => {
                    p.locals
                        .push(format!("float4 cb{n}[{}] = {{}};", len.max(1)));
                    for row in 0..num.div_ceil(4).min(len) {
                        let w: Vec<String> = (0..4)
                            .map(|k| {
                                let i = row * 4 + k;
                                if i < num {
                                    format!("vmm_root.p{param}[{i}]")
                                } else {
                                    "0u".into()
                                }
                            })
                            .collect();
                        p.locals.push(format!(
                            "cb{n}[{row}] = as_type<float4>(uint4({}));",
                            w.join(", ")
                        ));
                    }
                }
                RootLoc::View { param } => p.locals.push(format!(
                    "constant float4 *cb{n} = (constant float4 *)vmm_root.p{param};"
                )),
                RootLoc::Table { param, base, .. } => {
                    let i = Self::heap_index(&mut p, &format!("cb{n}"), param, base, false);
                    let r = format!("{}[{i}]", rec("VmmRecCb"));
                    p.locals.push(format!(
                        "constant float4 *cb{n} = (constant float4 *){r}.va;"
                    ));
                    // rows the descriptor holds: reads past them (and of a null descriptor,
                    // size 0) return 0 without a load (Gen::checked_cb)
                    p.locals.push(format!(
                        "uint vmm_cbr{n} = min({r}.size / 16u, {}u);",
                        len.max(1)
                    ));
                }
                RootLoc::Static { .. } => unreachable!("static samplers are samplers"),
            }
        }
        // sizes of raw / structured buffers (the slot model's table, here a local)
        let sizes = self
            .res
            .uavs
            .iter()
            .filter(|(_, k)| !matches!(k, UavKind::Typed { .. }))
            .map(|(n, _)| n + 1)
            .chain(self.res.srv_buffers.values().map(|s| s + 1))
            .max();
        if let Some(k) = sizes {
            p.locals.push(format!("uint vmm_uav_bytes[{k}] = {{}};"));
        }
        // SRVs
        for (&n, srv) in &self.res.textures {
            let loc = self.locate_decl(l, ResClass::Srv, n)?;
            if let Some(slot) = self.res.srv_buffers.get(&n) {
                match loc {
                    RootLoc::View { param } => {
                        p.locals.push(format!(
                            "device const uint *t{n} = (device const uint *)vmm_root.p{param};"
                        ));
                        p.locals
                            .push(format!("vmm_uav_bytes[{slot}] = 0xFFFFFFFFu;"));
                    }
                    RootLoc::Table { param, base, .. } => {
                        let i = Self::heap_index(&mut p, &format!("t{n}"), param, base, false);
                        let r = format!("{}[{i}]", rec("VmmRecBuf"));
                        p.locals.push(format!(
                            "device const uint *t{n} = (device const uint *){r}.va;"
                        ));
                        p.locals.push(format!("vmm_uav_bytes[{slot}] = {r}.size;"));
                    }
                    _ => return unsupported(format!("t{n} bound as root constants")),
                }
                continue;
            }
            let RootLoc::Table { param, base, .. } = loc else {
                return unsupported(format!(
                    "typed SRV t{n} as a root descriptor (D3D12 root SRVs are buffers)"
                ));
            };
            let depth = self.res.depth.contains(&n);
            let ty = resource::metal_type(srv.dim, depth)?;
            let comp = if depth { "float" } else { srv.comp };
            let decl = format!("{ty}<{comp}>");
            let name = root::tex_record(&mut p.types, &decl);
            let i = Self::heap_index(&mut p, &format!("t{n}"), param, base, false);
            p.locals
                .push(format!("{decl} t{n} = {}[{i}].t;", rec(&name)));
        }
        // samplers
        let mut statics = BTreeMap::new();
        for &n in self.res.samplers.keys() {
            match self.locate_decl(l, ResClass::Sampler, n)? {
                RootLoc::Static { index } => {
                    let st = &l.static_samplers[index];
                    let name = format!("vmm_ss{}_{}", st.space, st.reg);
                    if statics.insert(index, ()).is_none() {
                        match st.constexpr_args() {
                            Some(args) => {
                                let _ = writeln!(p.types, "constexpr sampler {name}({args});\n");
                            }
                            None => {
                                if st.slot >= super::bindidx::MAX_SAMPLERS {
                                    return unsupported(format!("static sampler slot {}", st.slot));
                                }
                                p.params
                                    .push(format!("sampler {name} [[sampler({})]]", st.slot));
                                bindings.sampler_slots.push((index, st.slot));
                            }
                        }
                    }
                    p.locals.push(format!("sampler s{n} = {name};"));
                }
                RootLoc::Table { param, base, .. } => {
                    let i = Self::heap_index(&mut p, &format!("s{n}"), param, base, true);
                    p.locals.push(format!(
                        "sampler s{n} = ((device const VmmRecSmp *)vmm_heaps.smp)[{i}].s;"
                    ));
                }
                _ => return unsupported(format!("sampler s{n} as a root descriptor")),
            }
        }
        // UAVs
        for (&n, kind) in &self.res.uavs {
            let loc = self.locate_decl(l, ResClass::Uav, n)?;
            let counter = self.res.uav_counters.contains(&n) && self.opts.append_consume;
            match (kind, loc) {
                (UavKind::Typed { dim, comp }, RootLoc::Table { param, base, .. }) => {
                    let ty = super::memory::uav_texture_type(*dim)?;
                    let coherent = if self.res.coherent.contains(&n) {
                        format!(", {}", super::COHERENT_TEXTURE)
                    } else {
                        String::new()
                    };
                    let decl = format!("{ty}<{comp}, {}{coherent}>", self.res.uav_access(n).msl());
                    let name = root::tex_record(&mut p.types, &decl);
                    let i = Self::heap_index(&mut p, &format!("u{n}"), param, base, false);
                    p.locals
                        .push(format!("{decl} u{n} = {}[{i}].t;", rec(&name)));
                }
                (UavKind::Typed { .. }, _) => {
                    return unsupported(format!(
                        "typed UAV u{n} as a root descriptor (D3D12 root UAVs are buffers)"
                    ));
                }
                (_, RootLoc::View { param }) => {
                    if counter {
                        return unsupported(format!("the counter of root UAV u{n}"));
                    }
                    p.locals.push(format!(
                        "{}device uint *u{n} = vmm_root.p{param};",
                        self.coherent_prefix(n)
                    ));
                    p.locals.push(format!("vmm_uav_bytes[{n}] = 0xFFFFFFFFu;"));
                }
                (_, RootLoc::Table { param, base, .. }) => {
                    let i = Self::heap_index(&mut p, &format!("u{n}"), param, base, false);
                    let r = format!("{}[{i}]", rec("VmmRecBuf"));
                    p.locals.push(format!(
                        "{}device uint *u{n} = {r}.va;",
                        self.coherent_prefix(n)
                    ));
                    p.locals.push(format!("vmm_uav_bytes[{n}] = {r}.size;"));
                    if counter {
                        p.locals
                            .push(format!("device atomic_uint *uc{n} = {r}.counter;"));
                    }
                }
                _ => return unsupported(format!("u{n} bound as root constants")),
            }
        }
        Ok((p, bindings))
    }
}
