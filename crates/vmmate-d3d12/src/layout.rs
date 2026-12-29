//! A root signature as shader-register bindings: what each root parameter binds, for which
//! stages, at which registers. Phase 1 executes D3D12 through the D3D11 binding model of the
//! executor (docs/designs/d3d12.md section 12), so a table range of `count` descriptors at base
//! register `b` becomes slots `b..b + count` of its register class in every stage the parameter
//! is visible to; root constants and root CBVs become constant-buffer slots.

use crate::rootsig::{OFFSET_APPEND, Param, RangeKind, RootSignature, UNBOUNDED, ViewKind, vis};

/// Shader stages the executor binds (D3D11's six, and a D3D12 mesh pipeline's amplification
/// and mesh stages: their own visibility and slots here; the executor binds them through the
/// geometry and vertex tables, which a mesh pipeline does not use).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Vertex,
    Hull,
    Domain,
    Geometry,
    Pixel,
    Compute,
    Amplification,
    Mesh,
}

pub const GRAPHICS_STAGES: [Stage; 5] = [
    Stage::Vertex,
    Stage::Hull,
    Stage::Domain,
    Stage::Geometry,
    Stage::Pixel,
];

/// Stages a binding has slots in ([`Slots`], [`stage_index`]).
pub const STAGE_COUNT: usize = 8;

/// Whether a parameter with `visibility` is seen by `stage` (compute sees every parameter
/// of a compute root signature: visibility only applies to graphics).
pub fn visible(visibility: u32, stage: Stage) -> bool {
    match stage {
        Stage::Compute => true,
        Stage::Vertex => matches!(visibility, vis::ALL | vis::VERTEX),
        Stage::Hull => matches!(visibility, vis::ALL | vis::HULL),
        Stage::Domain => matches!(visibility, vis::ALL | vis::DOMAIN),
        Stage::Geometry => matches!(visibility, vis::ALL | vis::GEOMETRY),
        Stage::Pixel => matches!(visibility, vis::ALL | vis::PIXEL),
        Stage::Amplification => matches!(visibility, vis::ALL | vis::AMPLIFICATION),
        Stage::Mesh => matches!(visibility, vis::ALL | vis::MESH),
    }
}

/// Register-class slot limits of the executor's binding model.
pub const MAX_CBV: u32 = 14;
pub const MAX_SRV: u32 = 128;
pub const MAX_SAMPLER: u32 = 16;
pub const MAX_UAV: u32 = 64;
/// UAV slots the executor's shaders bind (vmmate-dxbc / vmmate-dxil slot model).
pub const MAX_SHADER_UAV: u32 = 16;
/// The first UAV slot of typed UAVs numbered apart from raw ones (`stage_binds` with
/// `split_uavs`; vmmate_gpucmd::cmd::limits::TYPED_UAV_BASE).
pub const TYPED_UAV_SLOT_BASE: u32 = 16;
/// SRV slots the executor's shaders bind (typed UAVs take texture slots 112-127).
pub const MAX_SHADER_SRV: u32 = 112;

pub fn slot_limit(kind: RangeKind) -> u32 {
    match kind {
        RangeKind::Cbv => MAX_CBV,
        RangeKind::Srv => MAX_SRV,
        RangeKind::Sampler => MAX_SAMPLER,
        RangeKind::Uav => MAX_UAV,
    }
}

/// Slots a compact layout hands out per stage and class (the shaders' own limits).
fn compact_limit(kind: RangeKind) -> u32 {
    match kind {
        RangeKind::Uav => MAX_SHADER_UAV,
        RangeKind::Srv => MAX_SHADER_SRV,
        k => slot_limit(k),
    }
}

pub const STAGES: [Stage; STAGE_COUNT] = [
    Stage::Vertex,
    Stage::Hull,
    Stage::Domain,
    Stage::Geometry,
    Stage::Pixel,
    Stage::Compute,
    Stage::Amplification,
    Stage::Mesh,
];

pub fn stage_index(s: Stage) -> usize {
    match s {
        Stage::Vertex => 0,
        Stage::Hull => 1,
        Stage::Domain => 2,
        Stage::Geometry => 3,
        Stage::Pixel => 4,
        Stage::Compute => 5,
        Stage::Amplification => 6,
        Stage::Mesh => 7,
    }
}

/// A binding's first slot per stage ([`stage_index`]); [`NO_SLOT`] where it has none.
pub type Slots = [u32; STAGE_COUNT];
pub const NO_SLOT: u32 = u32::MAX;

/// One table range with its offset in the table resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRange {
    pub kind: RangeKind,
    /// First register.
    pub reg: u32,
    /// Descriptors, clamped to what the slots hold (unbounded ranges included).
    pub count: u32,
    /// Offset of the range's first descriptor from the table's base handle, in descriptors.
    pub offset: u32,
    pub space: u32,
    /// First slot per stage.
    pub slot: Slots,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    Table(Vec<TableRange>),
    /// Root constants: `num` 32-bit values in the constant buffer at register `reg`.
    Constants {
        reg: u32,
        num: u32,
        slot: Slots,
    },
    /// A root descriptor (GPU virtual address) at register `reg` of its class.
    View {
        kind: ViewKind,
        reg: u32,
        slot: Slots,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamLayout {
    pub visibility: u32,
    pub binding: Binding,
}

/// The layout of every parameter, and what it could not express.
///
/// Registers bind at their own numbers when every one fits its class's slots in space 0
/// (`compact` false: DXBC and DXIL shaders bind as they are). Otherwise (Godot's
/// NIR-to-DXIL registers such as b1700000000, or other register spaces) each stage numbers
/// the bindings it sees from 0 per class, in parameter order, then static samplers; the
/// pipeline's DXIL shaders carry that map ([`Layout::slot_map`]) and DXBC shaders are refused.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layout {
    pub params: Vec<ParamLayout>,
    /// Static samplers' first slot per stage (in the root signature's order).
    pub static_slots: Vec<Slots>,
    pub compact: bool,
    pub unsupported: Vec<String>,
}

/// One map entry: registers `lower..lower + count` of `kind` in `space` at slots from `slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotEntry {
    pub kind: RangeKind,
    pub space: u32,
    pub lower: u32,
    pub count: u32,
    pub slot: u32,
}

fn view_kind(k: ViewKind) -> RangeKind {
    match k {
        ViewKind::Cbv => RangeKind::Cbv,
        ViewKind::Srv => RangeKind::Srv,
        ViewKind::Uav => RangeKind::Uav,
    }
}

/// Resolved table offsets: (offset, kind, count or UNBOUNDED, base, space) per range.
fn table_offsets(ranges: &[crate::rootsig::Range]) -> Vec<(u32, &crate::rootsig::Range)> {
    let mut next = 0u32;
    ranges
        .iter()
        .map(|r| {
            let offset = if r.offset == OFFSET_APPEND {
                next
            } else {
                r.offset
            };
            // an unbounded range is last; APPEND after it has no meaning
            next = offset.saturating_add(if r.count == UNBOUNDED { 0 } else { r.count });
            (offset, r)
        })
        .collect()
}

/// Compact slot allocation: the next free slot per stage and class (`RangeKind::raw` order).
#[derive(Default)]
struct Alloc {
    next: [[u32; 4]; STAGE_COUNT],
    over: [[bool; 4]; STAGE_COUNT],
}

impl Alloc {
    /// Slots of `kind` left in every stage that sees `visibility` (the fewest).
    fn left(&self, kind: RangeKind, visibility: u32) -> u32 {
        STAGES
            .iter()
            .filter(|s| visible(visibility, **s))
            .map(|s| {
                compact_limit(kind).saturating_sub(self.next[stage_index(*s)][kind.raw() as usize])
            })
            .min()
            .unwrap_or(0)
    }

    /// Takes `n` slots of `kind` in every stage that sees `visibility`.
    fn take(&mut self, kind: RangeKind, visibility: u32, n: u32) -> Slots {
        let mut slots = [NO_SLOT; STAGE_COUNT];
        for st in STAGES {
            if !visible(visibility, st) {
                continue;
            }
            let (si, ki) = (stage_index(st), kind.raw() as usize);
            let first = self.next[si][ki];
            let end = first.saturating_add(n);
            if end > compact_limit(kind) {
                self.over[si][ki] = true;
            }
            self.next[si][ki] = end.min(compact_limit(kind));
            slots[si] = first;
        }
        slots
    }
}

impl Layout {
    pub fn new(rs: &RootSignature) -> Self {
        if Self::fits(rs) {
            Self::identity(rs)
        } else {
            Self::compacted(rs)
        }
    }

    /// Whether every register binds at its own number: space 0, inside its class's slots.
    fn fits(rs: &RootSignature) -> bool {
        let ok = |kind: RangeKind, space: u32, reg: u32, count: u32| {
            space == 0
                && (count == UNBOUNDED && reg < slot_limit(kind)
                    || reg
                        .checked_add(count)
                        .is_some_and(|e| e <= slot_limit(kind)))
        };
        rs.params.iter().all(|p| match &p.param {
            Param::Table(ranges) => ranges.iter().all(|r| ok(r.kind, r.space, r.base, r.count)),
            Param::Constants { reg, space, .. } => ok(RangeKind::Cbv, *space, *reg, 1),
            Param::View {
                kind, reg, space, ..
            } => ok(view_kind(*kind), *space, *reg, 1),
        }) && rs
            .samplers
            .iter()
            .all(|s| ok(RangeKind::Sampler, s.space, s.reg, 1))
    }

    fn identity(rs: &RootSignature) -> Self {
        let mut l = Layout::default();
        for p in &rs.params {
            let binding = match &p.param {
                Param::Table(ranges) => Binding::Table(
                    table_offsets(ranges)
                        .into_iter()
                        .map(|(offset, r)| TableRange {
                            kind: r.kind,
                            reg: r.base,
                            count: if r.count == UNBOUNDED {
                                slot_limit(r.kind) - r.base
                            } else {
                                r.count
                            },
                            offset,
                            space: r.space,
                            slot: [r.base; STAGE_COUNT],
                        })
                        .collect(),
                ),
                Param::Constants { reg, num, .. } => Binding::Constants {
                    reg: *reg,
                    num: *num,
                    slot: [*reg; STAGE_COUNT],
                },
                Param::View { kind, reg, .. } => Binding::View {
                    kind: *kind,
                    reg: *reg,
                    slot: [*reg; STAGE_COUNT],
                },
            };
            l.params.push(ParamLayout {
                visibility: p.visibility,
                binding,
            });
        }
        l.static_slots = rs.samplers.iter().map(|s| [s.reg; STAGE_COUNT]).collect();
        l
    }

    fn compacted(rs: &RootSignature) -> Self {
        let mut l = Layout {
            compact: true,
            ..Default::default()
        };
        let mut a = Alloc::default();
        for p in &rs.params {
            let binding = match &p.param {
                Param::Table(ranges) => {
                    let mut out = Vec::with_capacity(ranges.len());
                    for (offset, r) in table_offsets(ranges) {
                        // an unbounded range takes what is left (in its first visible stage)
                        let count = if r.count == UNBOUNDED {
                            a.left(r.kind, p.visibility).max(1)
                        } else {
                            r.count
                        };
                        let slot = a.take(r.kind, p.visibility, count);
                        out.push(TableRange {
                            kind: r.kind,
                            reg: r.base,
                            count,
                            offset,
                            space: r.space,
                            slot,
                        });
                    }
                    Binding::Table(out)
                }
                Param::Constants { reg, num, .. } => Binding::Constants {
                    reg: *reg,
                    num: *num,
                    slot: a.take(RangeKind::Cbv, p.visibility, 1),
                },
                Param::View { kind, reg, .. } => Binding::View {
                    kind: *kind,
                    reg: *reg,
                    slot: a.take(view_kind(*kind), p.visibility, 1),
                },
            };
            l.params.push(ParamLayout {
                visibility: p.visibility,
                binding,
            });
        }
        l.static_slots = rs
            .samplers
            .iter()
            .map(|s| a.take(RangeKind::Sampler, s.visibility, 1))
            .collect();
        // the mesh stages are reported only for a signature that names them (an ALL parameter
        // overflows them exactly as it does the vertex stage: no second line for it)
        let mesh = rs
            .params
            .iter()
            .any(|p| p.visibility == vis::MESH || p.visibility == vis::AMPLIFICATION);
        for (si, st) in STAGES.iter().enumerate() {
            if !mesh && matches!(st, Stage::Mesh | Stage::Amplification) {
                continue;
            }
            for kind in [
                RangeKind::Srv,
                RangeKind::Uav,
                RangeKind::Cbv,
                RangeKind::Sampler,
            ] {
                if a.over[si][kind.raw() as usize] {
                    l.unsupported.push(format!(
                        "{st:?} stage: more {kind:?} bindings than its {} slots",
                        compact_limit(kind)
                    ));
                }
            }
        }
        l
    }

    /// The register-to-slot map `stage`'s shader of a pipeline with this layout carries
    /// (empty when registers bind at their own numbers). Only slots inside the class's limit
    /// are mapped: a register past them leaves the shader unmapped, and it fails to build.
    pub fn slot_map(&self, rs: &RootSignature, stage: Stage) -> Vec<SlotEntry> {
        if !self.compact {
            return Vec::new();
        }
        let si = stage_index(stage);
        let mut out = Vec::new();
        let mut push = |kind: RangeKind, space: u32, lower: u32, count: u32, slot: u32| {
            if slot == NO_SLOT {
                return;
            }
            let room = compact_limit(kind).saturating_sub(slot);
            let count = count.min(room);
            if count > 0 {
                out.push(SlotEntry {
                    kind,
                    space,
                    lower,
                    count,
                    slot,
                });
            }
        };
        for (p, pl) in rs.params.iter().zip(&self.params) {
            match &pl.binding {
                Binding::Table(ranges) => {
                    for r in ranges {
                        push(r.kind, r.space, r.reg, r.count, r.slot[si]);
                    }
                }
                Binding::Constants { reg, slot, .. } => {
                    let space = match p.param {
                        Param::Constants { space, .. } => space,
                        _ => 0,
                    };
                    push(RangeKind::Cbv, space, *reg, 1, slot[si]);
                }
                Binding::View { kind, reg, slot } => {
                    let space = match p.param {
                        Param::View { space, .. } => space,
                        _ => 0,
                    };
                    push(view_kind(*kind), space, *reg, 1, slot[si]);
                }
            }
        }
        for (s, slot) in rs.samplers.iter().zip(&self.static_slots) {
            push(RangeKind::Sampler, s.space, s.reg, 1, slot[si]);
        }
        out
    }
}

/// One register range a shader uses (its `PSV0` resource table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Used {
    pub kind: RangeKind,
    pub space: u32,
    pub lower: u32,
    /// Registers (u32::MAX: unbounded).
    pub count: u32,
    /// A typed UAV (PSV resource type UAVTyped: a texture or typed buffer, bound at a texture
    /// slot), as opposed to a raw or structured one (a buffer slot).
    pub typed: bool,
}

/// Resources one `PSV0` part lists at most (a shader declaring more is not bound this way).
pub const MAX_PSV_RESOURCES: u32 = 4096;

/// The resources a DXIL container's `PSV0` part (pipeline state validation) lists: u32 runtime
/// info size, the info, u32 resource count, then (when any) u32 record size (>= 16) and the
/// records (type, space, lower bound, upper bound, ...). None: malformed.
pub fn psv_resources(psv: &[u8]) -> Option<Vec<Used>> {
    let rd = |o: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            psv.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let info = rd(0)? as usize;
    let at = info.checked_add(4)?;
    let n = rd(at)?;
    if n == 0 {
        return Some(Vec::new());
    }
    if n > MAX_PSV_RESOURCES {
        return None;
    }
    let size = rd(at + 4)? as usize;
    if !(16..=256).contains(&size) {
        return None;
    }
    let base = at + 8;
    (0..n as usize)
        .map(|i| {
            let o = base.checked_add(i.checked_mul(size)?)?;
            let (ty, space, lower, upper) = (rd(o)?, rd(o + 4)?, rd(o + 8)?, rd(o + 12)?);
            let kind = match ty {
                1 => RangeKind::Sampler,
                2 => RangeKind::Cbv,
                3..=5 => RangeKind::Srv,
                6..=9 => RangeKind::Uav,
                _ => return None,
            };
            let count = if upper == u32::MAX {
                u32::MAX
            } else {
                upper.checked_sub(lower)?.checked_add(1)?
            };
            Some(Used {
                kind,
                space,
                lower,
                count,
                typed: ty == 6,
            })
        })
        .collect()
}

/// Whether a DXIL shader under a layout that binds registers at their own numbers (`compact`
/// false) needs a register map instead, because the slot model cannot place its UAVs (D3D12
/// promises 64 UAVs at binding tiers 1 (FL 11_1+) and 2; the slot model binds u0-u15). With
/// the map ([`stage_binds_heaps`]) raw UAVs take slots 0-15, typed ones 16-31 and the rest of
/// a table heap ranges (docs/designs/dxil.md section 10).
///
/// Always: a UAV whose first register is past the slot model's (it refuses every such shader).
/// With `next` (`VMMATE_DXIL_NEXT=1`): also a UAV range that crosses u16 or is unbounded, which
/// the slot model runs with the array cut at u15.
pub fn uav_remap(used: &[Used], next: bool) -> bool {
    used.iter().any(|u| {
        u.kind == RangeKind::Uav
            && (u.lower >= MAX_SHADER_UAV
                || next
                    && u.lower
                        .checked_add(u.count)
                        .is_none_or(|end| end > MAX_SHADER_UAV))
    })
}

/// Whether a DXIL shader under a layout that binds registers at their own numbers (`compact`
/// false) needs a register map instead: whenever [`uav_remap`] picks it, or, with `next`
/// (`VMMATE_DXIL_NEXT=1`), when any SRV or sampler range is unbounded (`u32::MAX`) or ends
/// past `compact_limit(kind)` (`t112+`, `s16+`), which the slot model otherwise cuts at its
/// room.
pub fn array_remap(used: &[Used], next: bool) -> bool {
    uav_remap(used, next)
        || next
            && used.iter().any(|u| {
                matches!(u.kind, RangeKind::Srv | RangeKind::Sampler)
                    && (u.count == u32::MAX
                        || u.lower
                            .checked_add(u.count)
                            .is_none_or(|end| end > compact_limit(u.kind)))
            })
}

/// Whether a stage may take the SRV/sampler array remap, whose heap ranges the executor runs only
/// outside geometry-shader, stream-output and mesh draws.
pub fn arrays_take_heaps(stage: Stage, gs_so_or_mesh: bool) -> bool {
    !gs_so_or_mesh && !matches!(stage, Stage::Geometry | Stage::Mesh | Stage::Amplification)
}

/// Whether an identity-layout DXIL shader triggers a register map: [`array_remap`] when `arrays`
/// ([`arrays_take_heaps`]), else [`uav_remap`].
pub fn remap_trigger(used: &[Used], next: bool, arrays: bool) -> bool {
    if arrays {
        array_remap(used, next)
    } else {
        uav_remap(used, next)
    }
}

/// Whether a register map has a heap range beside a constant buffer at slot 13: vmmate-dxil's
/// heap arguments take that buffer (buffer 29 is both), so the translator refuses the pair.
pub fn heap_beside_cb13(map: &[SlotEntry]) -> bool {
    map.iter().any(|e| e.slot & HEAP_TABLE != 0)
        && map.iter().any(|e| {
            e.kind == RangeKind::Cbv
                && e.slot & HEAP_TABLE == 0
                && (e.slot..e.slot.saturating_add(e.count)).contains(&(MAX_CBV - 1))
        })
}

/// The bindings and register map of a shader under a layout that binds registers as they are,
/// when [`array_remap`] picks it and the map places every register: an executor that numbers
/// typed UAVs apart (protocol 1.14) and reads heap ranges (1.19), nothing left unplaced, and no
/// [`heap_beside_cb13`]. Err: why not (the shader keeps binding registers as they are).
pub fn identity_remap(
    rs: &RootSignature,
    stage: Stage,
    used: &[Used],
    (split_uavs, heaps): (bool, bool),
    next: bool,
) -> Result<(Vec<StageBind>, Vec<SlotEntry>), String> {
    if !array_remap(used, next) {
        return Err("every UAV and array fits the slot model".into());
    }
    if !(split_uavs && heaps) {
        return Err("the executor predates split UAVs or heap ranges (protocol 1.14, 1.19)".into());
    }
    let (binds, map, bad) = stage_binds_heaps(rs, stage, used, true, true);
    if let Some(b) = bad.first() {
        return Err(b.clone());
    }
    if heap_beside_cb13(&map) {
        return Err("a heap range beside constant buffer slot 13".into());
    }
    Ok((binds, map))
}

/// The bindings of a shader whose registers bind at their own numbers (a DXBC shader, which
/// carries no register map) under a compact root signature: each range it uses, in space 0 and
/// inside the slots the slot model places (u0-u15, t0-t111), is found in the root signature and bound at its own register's
/// slot, whatever else the root signature holds (UE's root signatures carry registers past the
/// slots or other spaces that an SM 5.0 shader cannot use). Err: the first range that cannot
/// bind that way (the pipeline is refused, as D3D12 refuses a shader register no root parameter
/// covers).
pub fn identity_binds(
    rs: &RootSignature,
    stage: Stage,
    used: &[Used],
) -> Result<Vec<StageBind>, String> {
    used.iter()
        .map(|u| {
            let fits = u.count != u32::MAX
                && u
                    .lower
                    .checked_add(u.count)
                    .is_some_and(|e| e <= compact_limit(u.kind));
            if u.space != 0 || !fits {
                return Err(format!(
                    "{stage:?}: {:?} register {} x{} space {} is past the slots or in another space",
                    u.kind, u.lower, u.count, u.space
                ));
            }
            match find_source(rs, stage, u) {
                Some((param, src, room)) if u.count <= room => Ok(StageBind {
                    param,
                    src,
                    kind: u.kind,
                    slot: u.lower,
                    count: u.count,
                }),
                _ => Err(format!(
                    "{stage:?}: {:?} register {} x{} is in no visible root parameter",
                    u.kind, u.lower, u.count
                )),
            }
        })
        .collect()
}

/// Where a pipeline stage's binding reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Src {
    /// A descriptor table: this many descriptors from the table's start.
    Table {
        offset: u32,
    },
    Constants,
    /// A root descriptor (root CBV).
    View,
    /// The root signature's static sampler of this index.
    Static(u32),
}

/// One binding of a pipeline stage: `count` descriptors of `kind` from root parameter `param`
/// (`src`) into slots from `slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageBind {
    pub param: u32,
    pub src: Src,
    pub kind: RangeKind,
    pub slot: u32,
    pub count: u32,
}

/// A pipeline stage's bindings from the registers its shader uses: each used range is found in
/// the root signature (a table range, root constants, a root CBV or a static sampler visible
/// to `stage`) and gets the next slots of its class. Only what the shader reads is bound, so
/// root signatures with many more registers than the slots (Godot's) fit. Returns the
/// bindings, the shader's register-to-slot map, and what could not be placed (a register no
/// parameter covers, or more than a class's slots).
///
/// `split_uavs` (a consumer of protocol 1.14 or later): typed UAVs are numbered apart from
/// raw/structured ones, at slots `TYPED_UAV_SLOT_BASE + k` (16 of each kind; the shaders bind
/// slot 16 + k at register u`k`'s texture slot), so a stage binds up to 32 UAVs (Godot's
/// VoxelGI SDF shader uses 17). Otherwise both kinds share UAV slots 0-15.
pub fn stage_binds(
    rs: &RootSignature,
    stage: Stage,
    used: &[Used],
    split_uavs: bool,
) -> (Vec<StageBind>, Vec<SlotEntry>, Vec<String>) {
    stage_binds_heaps(rs, stage, used, split_uavs, false)
}

/// A [`StageBind`] / [`SlotEntry`] whose `slot` has this bit is a *heap range* (protocol 1.19,
/// d3d12.md 12.19-12.20): the shader reads its registers from descriptor heap records starting
/// at heap table `slot & !HEAP_TABLE`'s base (the table's heap index + the range's offset),
/// not from slots. Same value as vmmate_gpucmd::slotmap::HEAP_TABLE.
pub const HEAP_TABLE: u32 = 0x8000_0000;
/// Heap tables one stage reads.
pub const HEAP_TABLES: u32 = 64;

/// [`stage_binds`]; with `heaps` (a consumer of protocol 1.19), a range from a descriptor table
/// that is unbounded or does not fit the slots left becomes a heap range (one heap table each,
/// at most [`HEAP_TABLES`] per stage) instead of failing: Wicked Engine's unbounded arrays in
/// register spaces.
pub fn stage_binds_heaps(
    rs: &RootSignature,
    stage: Stage,
    used: &[Used],
    split_uavs: bool,
    heaps: bool,
) -> (Vec<StageBind>, Vec<SlotEntry>, Vec<String>) {
    // (hull / domain shaders: heap tables since protocol 1.20, which every executor that runs
    // them speaks: the executor binds their `VmmHeapArgs` in the tessellation pre-pass and on
    // the domain shader's vertex stage)
    // heap tables by (root parameter, offset in the table): ranges that start at the same
    // descriptor share one (Wicked Engine's spaces all alias its bindless table's start)
    let mut tables: Vec<(u32, u32)> = Vec::new();
    let mut binds = Vec::new();
    let mut map = Vec::new();
    let mut bad = Vec::new();
    // per class (`RangeKind::raw` order), then the separately numbered typed UAVs
    let mut next = [0u32; 5];
    let mut used = used.to_vec();
    used.sort_by_key(|u| (u.kind.raw(), u.space, u.lower));
    for u in &used {
        let found = find_source(rs, stage, u);
        let Some((param, src, room)) = found else {
            bad.push(format!(
                "{stage:?}: {:?} register {} space {} is in no visible root parameter",
                u.kind, u.lower, u.space
            ));
            continue;
        };
        let typed_apart = split_uavs && u.kind == RangeKind::Uav && u.typed;
        let ki = if typed_apart {
            4
        } else {
            u.kind.raw() as usize
        };
        let limit = compact_limit(u.kind);
        let left = limit.saturating_sub(next[ki]);
        if heaps
            && matches!(src, Src::Table { .. })
            && (u.count == u32::MAX || u.count > left)
            && (u.count == u32::MAX || u.count <= room)
        {
            let Src::Table { offset } = src else {
                continue;
            };
            let t = match tables.iter().position(|&k| k == (param, offset)) {
                Some(t) => t as u32,
                None if (tables.len() as u32) < HEAP_TABLES => {
                    tables.push((param, offset));
                    tables.len() as u32 - 1
                }
                None => {
                    bad.push(format!(
                        "{stage:?}: {:?} register {} space {}: more than {HEAP_TABLES} heap tables",
                        u.kind, u.lower, u.space
                    ));
                    continue;
                }
            };
            let slot = HEAP_TABLE | t;
            binds.push(StageBind {
                param,
                src,
                kind: u.kind,
                slot,
                count: u.count,
            });
            map.push(SlotEntry {
                kind: u.kind,
                space: u.space,
                lower: u.lower,
                count: u.count,
                slot,
            });
            continue;
        }
        let count = if u.count == u32::MAX {
            room.min(left)
        } else {
            u.count
        };
        if count == 0 || count > room || count > left {
            bad.push(format!(
                "{stage:?}: {:?} register {} x{} past its range or the {limit} slots",
                u.kind, u.lower, u.count
            ));
            continue;
        }
        let slot = next[ki] + if typed_apart { TYPED_UAV_SLOT_BASE } else { 0 };
        next[ki] += count;
        binds.push(StageBind {
            param,
            src,
            kind: u.kind,
            slot,
            count,
        });
        map.push(SlotEntry {
            kind: u.kind,
            space: u.space,
            lower: u.lower,
            count,
            slot,
        });
    }
    (binds, map, bad)
}

/// The root parameter covering `u`'s first register in `stage`: (parameter, source, registers
/// the source holds from there).
fn find_source(rs: &RootSignature, stage: Stage, u: &Used) -> Option<(u32, Src, u32)> {
    for (i, p) in rs.params.iter().enumerate() {
        if !visible(p.visibility, stage) {
            continue;
        }
        let i = i as u32;
        match &p.param {
            Param::Table(ranges) => {
                for (offset, r) in table_offsets(ranges) {
                    if r.kind != u.kind || r.space != u.space {
                        continue;
                    }
                    let Some(off) = u.lower.checked_sub(r.base) else {
                        continue;
                    };
                    let room = if r.count == UNBOUNDED {
                        u32::MAX - off
                    } else {
                        match r.count.checked_sub(off) {
                            Some(x) if x > 0 => x,
                            _ => continue,
                        }
                    };
                    let Some(offset) = offset.checked_add(off) else {
                        continue;
                    };
                    return Some((i, Src::Table { offset }, room));
                }
            }
            Param::Constants { reg, space, .. }
                if u.kind == RangeKind::Cbv && *reg == u.lower && *space == u.space =>
            {
                return Some((i, Src::Constants, 1));
            }
            Param::View {
                kind, reg, space, ..
            } if view_kind(*kind) == u.kind && *reg == u.lower && *space == u.space => {
                return Some((i, Src::View, 1));
            }
            _ => {}
        }
    }
    rs.samplers.iter().enumerate().find_map(|(k, s)| {
        (u.kind == RangeKind::Sampler
            && s.reg == u.lower
            && s.space == u.space
            && visible(s.visibility, stage))
        .then_some((0, Src::Static(k as u32), 1))
    })
}

/// The constant buffer slot `stage` reads root parameter `param` (root constants or a root
/// CBV) from, as the replay's `bind_stage` places it (vmmate-d3d list.rs `bind_one` and
/// `bind_layout`): the pipeline stage's own bindings (`own`) when it has them, else the root
/// signature's layout. None: the stage does not read the parameter through a slot (not
/// visible, a heap range, or no slot). ExecuteIndirect's GPU route sends it per record op
/// (D12I) so the executor binds each record's root block where the shader reads it.
pub fn root_cb_slot(
    own: Option<&[StageBind]>,
    layout: &Layout,
    param: u32,
    stage: Stage,
) -> Option<u32> {
    let slot = match own {
        Some(binds) => {
            binds
                .iter()
                .find(|b| {
                    b.param == param
                        && b.slot & HEAP_TABLE == 0
                        && (b.src == Src::Constants
                            || (b.src == Src::View && b.kind == RangeKind::Cbv))
                })?
                .slot
        }
        None => {
            let p = layout.params.get(param as usize)?;
            if !visible(p.visibility, stage) {
                return None;
            }
            match &p.binding {
                Binding::Constants { slot, .. }
                | Binding::View {
                    kind: ViewKind::Cbv,
                    slot,
                    ..
                } => slot[stage_index(stage)],
                _ => return None,
            }
        }
    };
    (slot < MAX_CBV).then_some(slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rootsig::{Range, RootParam};

    /// D12I: the slot a root parameter binds to, from a stage's own bindings or the layout.
    #[test]
    fn root_cb_slots_follow_bind_stage() {
        let rs = RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 4,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Cbv,
                        reg: 1,
                        space: 0,
                        flags: 0,
                    },
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Srv,
                        reg: 0,
                        space: 0,
                        flags: 0,
                    },
                    visibility: vis::ALL,
                },
            ],
            ..Default::default()
        };
        let l = Layout::new(&rs);
        assert_eq!(root_cb_slot(None, &l, 0, Stage::Vertex), Some(0));
        assert_eq!(root_cb_slot(None, &l, 0, Stage::Pixel), Some(0));
        assert_eq!(root_cb_slot(None, &l, 1, Stage::Pixel), Some(1));
        assert_eq!(root_cb_slot(None, &l, 1, Stage::Vertex), None, "pixel-only");
        assert_eq!(root_cb_slot(None, &l, 2, Stage::Vertex), None, "a root SRV");
        assert_eq!(root_cb_slot(None, &l, 9, Stage::Vertex), None);
        let own = [
            StageBind {
                param: 1,
                src: Src::View,
                kind: RangeKind::Cbv,
                slot: 3,
                count: 1,
            },
            StageBind {
                param: 0,
                src: Src::Constants,
                kind: RangeKind::Cbv,
                slot: 5,
                count: 1,
            },
            StageBind {
                param: 2,
                src: Src::View,
                kind: RangeKind::Srv,
                slot: 0,
                count: 1,
            },
        ];
        assert_eq!(root_cb_slot(Some(&own), &l, 1, Stage::Vertex), Some(3));
        assert_eq!(root_cb_slot(Some(&own), &l, 0, Stage::Vertex), Some(5));
        assert_eq!(root_cb_slot(Some(&own), &l, 2, Stage::Vertex), None);
        assert_eq!(
            root_cb_slot(Some(&own[2..]), &l, 0, Stage::Vertex),
            None,
            "unused"
        );
        let heap = [StageBind {
            slot: HEAP_TABLE | 3,
            ..own[1]
        }];
        assert_eq!(root_cb_slot(Some(&heap), &l, 0, Stage::Vertex), None);
        let far = [StageBind {
            slot: MAX_CBV,
            ..own[1]
        }];
        assert_eq!(root_cb_slot(Some(&far), &l, 0, Stage::Vertex), None);
    }

    fn range(kind: RangeKind, count: u32, base: u32, offset: u32) -> Range {
        Range {
            kind,
            count,
            base,
            space: 0,
            flags: 0,
            offset,
        }
    }

    #[test]
    fn append_offsets_and_limits() {
        let rs = RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Table(vec![
                        range(RangeKind::Srv, 2, 0, OFFSET_APPEND),
                        range(RangeKind::Cbv, 1, 0, OFFSET_APPEND),
                        range(RangeKind::Srv, 3, 4, 10),
                        range(RangeKind::Uav, 1, 0, OFFSET_APPEND),
                    ]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Sampler, UNBOUNDED, 2, 0)]),
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::Constants {
                        reg: 1,
                        space: 0,
                        num: 4,
                    },
                    visibility: vis::VERTEX,
                },
            ],
            ..Default::default()
        };
        let l = Layout::new(&rs);
        assert!(l.unsupported.is_empty());
        let Binding::Table(t) = &l.params[0].binding else {
            panic!()
        };
        assert_eq!(
            t.iter().map(|r| (r.offset, r.count)).collect::<Vec<_>>(),
            [(0, 2), (2, 1), (10, 3), (13, 1)]
        );
        let Binding::Table(t) = &l.params[1].binding else {
            panic!()
        };
        assert_eq!((t[0].reg, t[0].count), (2, MAX_SAMPLER - 2));
        assert_eq!(
            l.params[2].binding,
            Binding::Constants {
                reg: 1,
                num: 4,
                slot: [1; STAGE_COUNT]
            }
        );
        assert!(!l.compact);
        assert!(l.slot_map(&rs, Stage::Pixel).is_empty());
        assert!(visible(vis::VERTEX, Stage::Vertex));
        assert!(!visible(vis::VERTEX, Stage::Pixel));
        assert!(visible(vis::PIXEL, Stage::Compute));
    }

    /// Godot's root signature shape: root constants at b1700000000, a resource table and a
    /// sampler table per uniform set at registers set * 10^8 + binding * 10^5.
    fn godot_like() -> RootSignature {
        let r = |kind, count, base, space| Range {
            kind,
            count,
            base,
            space,
            flags: 0,
            offset: OFFSET_APPEND,
        };
        RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 1_700_000_000,
                        space: 0,
                        num: 24,
                    },
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::Table(vec![
                        r(RangeKind::Cbv, 1, 0, 0),
                        r(RangeKind::Srv, 12, 100_000, 0),
                        r(RangeKind::Uav, 1, 200_000, 0),
                    ]),
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::Table(vec![r(RangeKind::Srv, 4, 100_000_000, 0)]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Table(vec![r(RangeKind::Sampler, 12, 0, 0)]),
                    visibility: vis::ALL,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Cbv,
                        reg: 300_000,
                        space: 2,
                        flags: 0,
                    },
                    visibility: vis::VERTEX,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn large_registers_and_spaces_compact_per_stage() {
        let rs = godot_like();
        let l = Layout::new(&rs);
        assert!(l.compact);
        assert!(l.unsupported.is_empty(), "{:?}", l.unsupported);
        let v = stage_index(Stage::Vertex);
        let p = stage_index(Stage::Pixel);
        // root constants: CBV slot 0 everywhere; the table's CBV slot 1
        let Binding::Constants { slot, .. } = &l.params[0].binding else {
            panic!()
        };
        assert_eq!(slot[v], 0);
        let Binding::Table(t) = &l.params[1].binding else {
            panic!()
        };
        assert_eq!((t[0].slot[p], t[1].slot[p], t[2].slot[p]), (1, 0, 0));
        assert_eq!(t.iter().map(|r| r.offset).collect::<Vec<_>>(), [0, 1, 13]);
        // the pixel-only table follows the shared SRVs in the pixel stage only
        let Binding::Table(t) = &l.params[2].binding else {
            panic!()
        };
        assert_eq!((t[0].slot[p], t[0].slot[v]), (12, NO_SLOT));
        // the vertex root CBV in space 2 takes the vertex stage's next CBV slot
        let Binding::View { slot, .. } = &l.params[4].binding else {
            panic!()
        };
        assert_eq!((slot[v], slot[p]), (2, NO_SLOT));
        let m = l.slot_map(&rs, Stage::Pixel);
        assert!(m.contains(&SlotEntry {
            kind: RangeKind::Srv,
            space: 0,
            lower: 100_000_000,
            count: 4,
            slot: 12
        }));
        assert!(!m.iter().any(|e| e.space == 2));
        let mv = l.slot_map(&rs, Stage::Vertex);
        assert!(mv.contains(&SlotEntry {
            kind: RangeKind::Cbv,
            space: 2,
            lower: 300_000,
            count: 1,
            slot: 2
        }));
    }

    #[test]
    fn compact_overflow_is_reported_and_unmapped() {
        let mut rs = godot_like();
        // 20 samplers do not fit 16 slots; 17 UAVs do not fit the shaders' 16
        rs.params.push(RootParam {
            param: Param::Table(vec![
                Range {
                    kind: RangeKind::Sampler,
                    count: 8,
                    base: 500_000,
                    space: 0,
                    flags: 0,
                    offset: 0,
                },
                Range {
                    kind: RangeKind::Uav,
                    count: 16,
                    base: 600_000,
                    space: 0,
                    flags: 0,
                    offset: 8,
                },
            ]),
            visibility: vis::PIXEL,
        });
        let l = Layout::new(&rs);
        // pixel, and compute (which sees every parameter of a root signature)
        assert_eq!(l.unsupported.len(), 4, "{:?}", l.unsupported);
        let m = l.slot_map(&rs, Stage::Pixel);
        // the samplers past slot 15 are not in the map; every mapped slot is inside its limit
        assert!(m.iter().all(|e| e.slot + e.count <= compact_limit(e.kind)));
        let s = m
            .iter()
            .find(|e| e.lower == 500_000)
            .expect("the first 4 fit");
        assert_eq!((s.slot, s.count), (12, 4));
        // hostile counts never wrap
        let mut big = godot_like();
        big.params.push(RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Srv,
                count: u32::MAX - 1,
                base: u32::MAX - 1,
                space: 7,
                flags: 0,
                offset: u32::MAX - 2,
            }]),
            visibility: vis::ALL,
        });
        let l = Layout::new(&big);
        assert!(!l.unsupported.is_empty());
        assert!(
            l.slot_map(&big, Stage::Compute)
                .iter()
                .all(|e| e.slot.checked_add(e.count).is_some_and(|x| x <= 128))
        );
    }

    #[test]
    fn unbounded_range_takes_the_rest() {
        let rs = RootSignature {
            version: 2,
            params: vec![RootParam {
                param: Param::Table(vec![
                    Range {
                        kind: RangeKind::Srv,
                        count: 2,
                        base: 0,
                        space: 1,
                        flags: 0,
                        offset: 0,
                    },
                    Range {
                        kind: RangeKind::Srv,
                        count: UNBOUNDED,
                        base: 10,
                        space: 1,
                        flags: 0,
                        offset: OFFSET_APPEND,
                    },
                ]),
                visibility: vis::PIXEL,
            }],
            ..Default::default()
        };
        let l = Layout::new(&rs);
        assert!(l.compact && l.unsupported.is_empty());
        let Binding::Table(t) = &l.params[0].binding else {
            panic!()
        };
        // (SRVs below the typed UAVs' texture slots 112-127)
        assert_eq!((t[1].slot[4], t[1].count, t[1].offset), (2, 110, 2));
    }

    fn psv(records: &[[u32; 4]]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&(records.len() as u32).to_le_bytes());
        b.extend_from_slice(&24u32.to_le_bytes());
        for r in records {
            for w in r {
                b.extend_from_slice(&w.to_le_bytes());
            }
            b.extend_from_slice(&[0; 8]);
        }
        b
    }

    #[test]
    fn psv_tables_parse_and_refuse_junk() {
        let b = psv(&[
            [2, 0, 1_700_000_000, 1_700_000_000],
            [3, 0, 100_000, 100_011],
            [1, 0, 0, u32::MAX],
        ]);
        let u = psv_resources(&b).unwrap();
        assert_eq!(u.len(), 3);
        assert_eq!((u[1].kind, u[1].count), (RangeKind::Srv, 12));
        assert_eq!(u[2].count, u32::MAX);
        // upper below lower, bad type, short, a huge count
        assert!(psv_resources(&psv(&[[3, 0, 5, 4]])).is_none());
        assert!(psv_resources(&psv(&[[12, 0, 0, 0]])).is_none());
        assert!(psv_resources(&b[..b.len() - 9]).is_none());
        let mut h = b.clone();
        h[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(psv_resources(&h).is_none());
        assert_eq!(psv_resources(&psv(&[])), Some(Vec::new()));
    }

    /// With heaps (protocol 1.19), unbounded ranges and ranges past the slots become heap
    /// ranges, one heap table each; bounded ones that fit keep slots.
    #[test]
    fn unbounded_ranges_become_heap_ranges() {
        let table = |kind, space| RootParam {
            param: Param::Table(vec![Range {
                kind,
                count: UNBOUNDED,
                base: 0,
                space,
                flags: 0,
                offset: 0,
            }]),
            visibility: vis::ALL,
        };
        let rs = RootSignature {
            version: 2,
            params: (1..=3)
                .map(|s| table(RangeKind::Srv, s))
                .chain([table(RangeKind::Uav, 4), table(RangeKind::Srv, 0)])
                .collect(),
            ..Default::default()
        };
        let used = |kind, space, count| Used {
            kind,
            space,
            lower: 0,
            count,
            typed: false,
        };
        let u = [
            used(RangeKind::Srv, 1, u32::MAX),
            used(RangeKind::Srv, 2, u32::MAX),
            used(RangeKind::Srv, 3, 4),
            used(RangeKind::Uav, 4, u32::MAX),
            used(RangeKind::Srv, 0, 200),
        ];
        let (b, m, bad) = stage_binds_heaps(&rs, Stage::Pixel, &u, true, true);
        assert!(bad.is_empty(), "{bad:?}");
        let slots: Vec<(u32, u32, u32)> = m.iter().map(|e| (e.space, e.count, e.slot)).collect();
        assert_eq!(
            slots,
            [
                (0, 200, HEAP_TABLE),
                (1, u32::MAX, HEAP_TABLE | 1),
                (2, u32::MAX, HEAP_TABLE | 2),
                (3, 4, 0),
                (4, u32::MAX, HEAP_TABLE | 3),
            ]
        );
        assert_eq!(b.len(), 5);
        // without heaps the unbounded arrays take the slots (and the rest fail)
        let (_, _, bad) = stage_binds(&rs, Stage::Pixel, &u, true);
        assert!(!bad.is_empty());
        // hull and domain shaders take heap tables like the other stages (protocol 1.20)
        for st in [Stage::Hull, Stage::Domain] {
            let (_, m, bad) = stage_binds_heaps(&rs, st, &u, true, true);
            assert!(m.iter().any(|e| e.slot & HEAP_TABLE != 0), "{st:?}");
            assert!(bad.is_empty(), "{st:?}");
        }
        // 65 tables: the 65th is refused
        let rs65 = RootSignature {
            version: 2,
            params: (1..=65).map(|s| table(RangeKind::Srv, s)).collect(),
            ..Default::default()
        };
        let u65: Vec<Used> = (1..=65)
            .map(|s| used(RangeKind::Srv, s, u32::MAX))
            .collect();
        let (_, m, bad) = stage_binds_heaps(&rs65, Stage::Pixel, &u65, true, true);
        assert_eq!((m.len(), bad.len()), (64, 1));
        // ranges of one table that start at the same descriptor share a heap table
        let shared = RootSignature {
            version: 2,
            params: vec![RootParam {
                param: Param::Table(
                    (1..=40)
                        .map(|s| Range {
                            kind: RangeKind::Srv,
                            count: UNBOUNDED,
                            base: 0,
                            space: s,
                            flags: 0,
                            offset: 0,
                        })
                        .collect(),
                ),
                visibility: vis::ALL,
            }],
            ..Default::default()
        };
        let u40: Vec<Used> = (1..=40)
            .map(|s| used(RangeKind::Srv, s, u32::MAX))
            .collect();
        let (_, m, bad) = stage_binds_heaps(&shared, Stage::Pixel, &u40, true, true);
        assert!(bad.is_empty(), "{bad:?}");
        assert!(m.iter().all(|e| e.slot == HEAP_TABLE));
    }

    /// Only what a shader uses is bound: 20 samplers in the root signature, 3 used.
    #[test]
    fn stage_binds_take_only_used_registers() {
        let mut rs = godot_like();
        rs.params.push(RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Sampler,
                count: 20,
                base: 500_000,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
            visibility: vis::PIXEL,
        });
        let used = [
            Used {
                kind: RangeKind::Sampler,
                space: 0,
                lower: 500_017,
                count: 3,
                typed: false,
            },
            Used {
                kind: RangeKind::Cbv,
                space: 0,
                lower: 1_700_000_000,
                count: 1,
                typed: false,
            },
            Used {
                kind: RangeKind::Srv,
                space: 0,
                lower: 100_000_002,
                count: 2,
                typed: false,
            },
        ];
        let (b, m, bad) = stage_binds(&rs, Stage::Pixel, &used, true);
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!(
            b,
            [
                StageBind {
                    param: 2,
                    src: Src::Table { offset: 2 },
                    kind: RangeKind::Srv,
                    slot: 0,
                    count: 2
                },
                StageBind {
                    param: 0,
                    src: Src::Constants,
                    kind: RangeKind::Cbv,
                    slot: 0,
                    count: 1
                },
                StageBind {
                    param: 5,
                    src: Src::Table { offset: 17 },
                    kind: RangeKind::Sampler,
                    slot: 0,
                    count: 3
                },
            ]
        );
        assert_eq!(m.len(), 3);
        // the vertex stage does not see the pixel-only tables
        let (_, _, bad) = stage_binds(&rs, Stage::Vertex, &used, true);
        assert_eq!(bad.len(), 2);
        // past the range's end, and an unbounded use takes what is left
        let over = [Used {
            kind: RangeKind::Sampler,
            space: 0,
            lower: 500_018,
            count: 3,
            typed: false,
        }];
        assert_eq!(stage_binds(&rs, Stage::Pixel, &over, true).2.len(), 1);
        let unb = [Used {
            kind: RangeKind::Sampler,
            space: 0,
            lower: 500_000,
            count: u32::MAX,
            typed: false,
        }];
        let (b, _, bad) = stage_binds(&rs, Stage::Pixel, &unb, true);
        assert!(bad.is_empty());
        assert_eq!(b[0].count, 16);
    }

    /// Godot's VoxelGI SDF shader: 1 raw and 16 typed UAVs. Numbered apart (a 1.14 consumer)
    /// the raw one takes slot 0 and the typed ones 16-31; shared, the 17th does not fit.
    #[test]
    fn typed_uavs_are_numbered_apart_from_raw_ones() {
        let mut rs = godot_like();
        rs.params.push(RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Uav,
                count: 40,
                base: 1_100_000,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
            visibility: vis::ALL,
        });
        let mut used = vec![Used {
            kind: RangeKind::Uav,
            space: 0,
            lower: 1_100_000,
            count: 1,
            typed: false,
        }];
        for k in 1..=16 {
            used.push(Used {
                kind: RangeKind::Uav,
                space: 0,
                lower: 1_100_000 + k,
                count: 1,
                typed: true,
            });
        }
        let (b, m, bad) = stage_binds(&rs, Stage::Compute, &used, true);
        assert!(bad.is_empty(), "{bad:?}");
        let slots: Vec<u32> = b.iter().map(|b| b.slot).collect();
        let mut want = vec![0];
        want.extend(TYPED_UAV_SLOT_BASE..TYPED_UAV_SLOT_BASE + 16);
        assert_eq!(slots, want);
        assert_eq!(m.len(), 17);
        // each binds its own register's descriptor (table offset = register - base)
        let offsets: Vec<Src> = b.iter().map(|b| b.src).collect();
        let want: Vec<Src> = (0..17).map(|offset| Src::Table { offset }).collect();
        assert_eq!(offsets, want);
        // 17 typed ones do not fit their 16
        used.push(Used {
            kind: RangeKind::Uav,
            space: 0,
            lower: 1_100_017,
            count: 1,
            typed: true,
        });
        assert_eq!(stage_binds(&rs, Stage::Compute, &used, true).2.len(), 1);
        used.pop();
        // shared numbering (an older consumer): 17 UAVs do not fit 16
        let (b, _, bad) = stage_binds(&rs, Stage::Compute, &used, false);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert!(b.iter().all(|b| b.slot < 16));
    }

    /// A mesh pipeline's stages have their own visibility and slots: UE-style per-stage tables
    /// at the same registers never share a stage's slots, and ALL reaches them too.
    #[test]
    fn mesh_and_amplification_stages_have_their_own_slots() {
        assert!(visible(vis::MESH, Stage::Mesh) && visible(vis::ALL, Stage::Mesh));
        assert!(visible(vis::AMPLIFICATION, Stage::Amplification));
        assert!(!visible(vis::MESH, Stage::Vertex) && !visible(vis::VERTEX, Stage::Mesh));
        assert!(!visible(vis::MESH, Stage::Amplification));
        assert!(!visible(vis::AMPLIFICATION, Stage::Geometry));
        assert_eq!(STAGES.map(stage_index), [0, 1, 2, 3, 4, 5, 6, 7]);
        let r = |kind, count, base| Range {
            kind,
            count,
            base,
            space: 3,
            flags: 0,
            offset: OFFSET_APPEND,
        };
        let table = |visibility| RootParam {
            param: Param::Table(vec![r(RangeKind::Srv, 4, 0)]),
            visibility,
        };
        let rs = RootSignature {
            version: 2,
            params: vec![
                table(vis::VERTEX),
                table(vis::MESH),
                table(vis::AMPLIFICATION),
                table(vis::ALL),
            ],
            ..Default::default()
        };
        let l = Layout::new(&rs);
        assert!(l.compact && l.unsupported.is_empty(), "{:?}", l.unsupported);
        let slot = |p: usize, st| {
            let Binding::Table(t) = &l.params[p].binding else {
                panic!()
            };
            t[0].slot[stage_index(st)]
        };
        // each stage numbers its own tables from 0; the shared one follows in each
        assert_eq!((slot(0, Stage::Vertex), slot(0, Stage::Mesh)), (0, NO_SLOT));
        assert_eq!((slot(1, Stage::Mesh), slot(1, Stage::Vertex)), (0, NO_SLOT));
        assert_eq!(slot(2, Stage::Amplification), 0);
        assert_eq!(slot(2, Stage::Mesh), NO_SLOT);
        for st in [Stage::Vertex, Stage::Mesh, Stage::Amplification] {
            assert_eq!(slot(3, st), 4, "{st:?}");
        }
        assert_eq!(slot(3, Stage::Pixel), 0);
        let m = l.slot_map(&rs, Stage::Mesh);
        assert_eq!(m.iter().map(|e| e.slot).collect::<Vec<_>>(), [0, 4]);
    }

    /// A compact signature whose ALL parameters overflow a stage's slots reports the mesh
    /// stages only when a parameter names them (no extra lines for vertex pipelines).
    #[test]
    fn mesh_stage_overflow_is_reported_only_for_mesh_signatures() {
        let table = |visibility, count| RootParam {
            param: Param::Table(vec![Range {
                kind: RangeKind::Cbv,
                count,
                base: 0,
                space: 3,
                flags: 0,
                offset: OFFSET_APPEND,
            }]),
            visibility,
        };
        let lines = |params| {
            let rs = RootSignature {
                version: 2,
                params,
                ..Default::default()
            };
            Layout::new(&rs).unsupported
        };
        let plain = lines(vec![table(vis::ALL, 40)]);
        assert!(!plain.is_empty());
        assert!(
            plain
                .iter()
                .all(|l| !l.contains("Mesh") && !l.contains("Amplification")),
            "{plain:?}"
        );
        let mesh = lines(vec![table(vis::ALL, 40), table(vis::MESH, 1)]);
        assert!(mesh.iter().any(|l| l.starts_with("Mesh stage")), "{mesh:?}");
    }

    fn uav(lower: u32, count: u32, typed: bool) -> Used {
        Used {
            kind: RangeKind::Uav,
            space: 0,
            lower,
            count,
            typed,
        }
    }

    /// The remap trigger: registers past u15 always; ranges that cross u16 or are unbounded only
    /// with `next`; other classes never.
    #[test]
    fn uav_remap_picks_what_the_slot_model_cannot_place() {
        assert!(!uav_remap(&[uav(0, 16, true), uav(15, 1, false)], false));
        assert!(!uav_remap(&[uav(0, 16, true)], true));
        assert!(uav_remap(&[uav(0, 1, false), uav(16, 1, false)], false));
        assert!(uav_remap(&[uav(47, 1, true)], false));
        // an array across u16, and an unbounded one: cut at u15 today, remapped with next
        assert!(!uav_remap(&[uav(10, 12, true)], false));
        assert!(uav_remap(&[uav(10, 12, true)], true));
        assert!(!uav_remap(&[uav(3, u32::MAX, true)], false));
        assert!(uav_remap(&[uav(3, u32::MAX, true)], true));
        assert!(uav_remap(&[uav(0, u32::MAX, true)], true));
        let r = |kind, lower, count| Used {
            kind,
            space: 0,
            lower,
            count,
            typed: false,
        };
        let srv = r(RangeKind::Srv, 100, 1);
        assert!(!uav_remap(&[srv], true));
        assert!(!array_remap(&[srv], true));
        assert!(!array_remap(&[r(RangeKind::Srv, 100, 20)], false));
        assert!(array_remap(&[r(RangeKind::Srv, 100, 20)], true));
        assert!(!array_remap(&[r(RangeKind::Srv, 1, u32::MAX)], false));
        assert!(array_remap(&[r(RangeKind::Srv, 1, u32::MAX)], true));
        assert!(!array_remap(&[r(RangeKind::Sampler, 15, 2)], false));
        assert!(array_remap(&[r(RangeKind::Sampler, 15, 2)], true));
    }

    /// D3D12DynamicIndexing: a space-0 root signature with an SRV table t0..t120 binds registers
    /// as they are (`compact` false), so a pixel shader with an unbounded SRV array at t1 gets a
    /// register map through [`array_remap`] and [`identity_remap`], placing t1 in a heap range.
    #[test]
    fn dynamic_indexing_arrays_bind_through_the_map() {
        let rs = RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Srv, 121, 0, 0)]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Sampler, 1, 0, 0)]),
                    visibility: vis::PIXEL,
                },
                RootParam {
                    param: Param::Table(vec![range(RangeKind::Cbv, 1, 0, 0)]),
                    visibility: vis::VERTEX,
                },
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 1,
                    },
                    visibility: vis::PIXEL,
                },
            ],
            ..Default::default()
        };
        let u = |kind, lower, count| Used {
            kind,
            space: 0,
            lower,
            count,
            typed: false,
        };
        let used = [
            u(RangeKind::Cbv, 0, 1),
            u(RangeKind::Sampler, 0, 1),
            u(RangeKind::Srv, 0, 1),
            u(RangeKind::Srv, 1, u32::MAX),
        ];
        assert!(!Layout::new(&rs).compact);
        assert!(!uav_remap(&used, true));
        assert!(array_remap(&used, true));
        assert!(!array_remap(&used, false));
        let (binds, map) = identity_remap(&rs, Stage::Pixel, &used, (true, true), true).unwrap();
        let entry = |kind, lower| {
            map.iter()
                .find(|e| e.kind == kind && e.lower == lower)
                .copied()
                .unwrap()
        };
        let t0 = entry(RangeKind::Srv, 0);
        let t1 = entry(RangeKind::Srv, 1);
        let s0 = entry(RangeKind::Sampler, 0);
        assert_eq!(t0.slot, 0);
        assert!(t1.slot & HEAP_TABLE != 0, "{t1:?}");
        assert_eq!(s0.slot, 0);
        let t1_bind = binds
            .iter()
            .find(|b| b.kind == RangeKind::Srv && b.slot == t1.slot)
            .unwrap();
        assert_eq!(t1_bind.param, 0);
        assert_eq!(t1_bind.src, Src::Table { offset: 1 });
        assert!(identity_remap(&rs, Stage::Pixel, &used, (true, false), true).is_err());
    }

    /// SRV/sampler array remaps run only outside geometry-shader, stream-output and mesh draws;
    /// UAV remaps keep running everywhere.
    #[test]
    fn arrays_take_heaps_outside_gs_so_and_mesh() {
        for stage in STAGES {
            let expected = !matches!(stage, Stage::Geometry | Stage::Mesh | Stage::Amplification);
            assert_eq!(arrays_take_heaps(stage, false), expected, "{stage:?}");
            assert!(!arrays_take_heaps(stage, true), "{stage:?}");
        }
        let u = |kind, lower, count| Used {
            kind,
            space: 0,
            lower,
            count,
            typed: false,
        };
        let dynidx = [
            u(RangeKind::Cbv, 0, 1),
            u(RangeKind::Sampler, 0, 1),
            u(RangeKind::Srv, 0, 1),
            u(RangeKind::Srv, 1, u32::MAX),
        ];
        assert!(remap_trigger(&dynidx, true, true));
        assert!(!remap_trigger(&dynidx, true, false));
        assert!(remap_trigger(&[uav(16, 1, false)], false, false));
        assert!(remap_trigger(&[uav(16, 1, false)], true, false));
    }

    /// A space-0 root signature with a UAV table u0-u63 binds registers as they are (identity),
    /// so a shader with 20 raw and 28 typed UAVs (u0-u47) needs the map: raw u0-u15 at slots
    /// 0-15, typed u20-u35 at 16-31, the rest of the table as heap ranges, nothing refused.
    #[test]
    fn identity_layout_binds_64_uavs_through_the_map() {
        let rs = RootSignature {
            version: 2,
            params: vec![RootParam {
                param: Param::Table(vec![range(RangeKind::Uav, 64, 0, 0)]),
                visibility: vis::ALL,
            }],
            ..Default::default()
        };
        assert!(!Layout::new(&rs).compact);
        let used: Vec<Used> = (0..48).map(|n| uav(n, 1, n >= 20)).collect();
        assert!(uav_remap(&used, false));
        let (b, m, bad) = stage_binds_heaps(&rs, Stage::Compute, &used, true, true);
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!(b.len(), 48);
        assert_eq!(m.len(), 48);
        for (bind, n) in b.iter().zip(0u32..) {
            assert_eq!(bind.src, Src::Table { offset: n }, "u{n}");
            assert_eq!(bind.count, 1);
            let want = match n {
                0..16 => n,
                16..20 => HEAP_TABLE | (n - 16),
                20..36 => TYPED_UAV_SLOT_BASE + (n - 20),
                _ => HEAP_TABLE | (n - 36 + 4),
            };
            assert_eq!(bind.slot, want, "u{n}");
        }
        // without heap ranges (an executor before protocol 1.19) the overflow stays refused
        let (_, m, bad) = stage_binds_heaps(&rs, Stage::Compute, &used, true, false);
        assert_eq!(bad.len(), 16);
        assert_eq!(m.len(), 32);
    }

    /// [`identity_remap`]: only on an executor with split UAVs and heap ranges, only with every
    /// register placed, and never a heap range beside a constant buffer at slot 13.
    #[test]
    fn identity_remap_keeps_the_identity_binding_unless_the_map_is_whole() {
        let table = |kind, count, base| RootParam {
            param: Param::Table(vec![range(kind, count, base, 0)]),
            visibility: vis::ALL,
        };
        let mut rs = RootSignature {
            version: 2,
            params: vec![table(RangeKind::Uav, 64, 0), table(RangeKind::Cbv, 14, 0)],
            ..Default::default()
        };
        let mut used: Vec<Used> = (0..48).map(|n| uav(n, 1, n >= 20)).collect();
        let s = Stage::Compute;
        assert!(identity_remap(&rs, s, &used, (true, true), false).is_ok());
        // an executor before protocol 1.14 or 1.19
        let e = identity_remap(&rs, s, &used, (false, true), false).unwrap_err();
        assert!(e.contains("protocol 1.14"), "{e}");
        assert!(identity_remap(&rs, s, &used, (true, false), false).is_err());
        // 14 constant buffers: b13 lands on slot 13, the heap arguments' buffer
        let cbs = |n: u32| Used {
            kind: RangeKind::Cbv,
            space: 0,
            lower: 0,
            count: n,
            typed: false,
        };
        used.push(cbs(14));
        let e = identity_remap(&rs, s, &used, (true, true), false).unwrap_err();
        assert!(e.contains("slot 13"), "{e}");
        used.pop();
        used.push(cbs(13));
        let (_, m) = identity_remap(&rs, s, &used, (true, true), false).unwrap();
        assert!(m.iter().any(|e| e.kind == RangeKind::Cbv && e.count == 13));
        used.pop();
        // 14 constant buffers without heap ranges (32 UAVs fit the slots)
        let mut fits: Vec<Used> = (0..16).map(|n| uav(n, 1, false)).collect();
        fits.extend((16..32).map(|n| uav(n, 1, true)));
        fits.push(cbs(14));
        assert!(identity_remap(&rs, s, &fits, (true, true), false).is_ok());
        // a register no parameter covers
        rs.params.truncate(1);
        used.push(Used {
            kind: RangeKind::Srv,
            space: 0,
            lower: 0,
            count: 1,
            typed: false,
        });
        let e = identity_remap(&rs, s, &used, (true, true), false).unwrap_err();
        assert!(e.contains("in no visible root parameter"), "{e}");
        // a typed array across u16 only with next; nothing past u15 not at all
        let arr = [uav(0, 1, false), uav(10, 12, true)];
        assert!(identity_remap(&rs, s, &arr, (true, true), false).is_err());
        let (b, _) = identity_remap(&rs, s, &arr, (true, true), true).unwrap();
        assert_eq!(
            b.iter().map(|b| (b.slot, b.count)).collect::<Vec<_>>(),
            [(0, 1), (TYPED_UAV_SLOT_BASE, 12)]
        );
        assert!(identity_remap(&rs, s, &arr[..1], (true, true), true).is_err());
    }

    /// UE's shape: root CBVs b0-b15 (past the 14 CBV slots) and a root constant in space 1
    /// make the layout compact; an SM 5.0 shader's registers still bind at their own numbers.
    #[test]
    fn identity_binds_place_registers_at_their_own_slots_under_a_compact_layout() {
        let r = |kind, count, base| Range {
            kind,
            count,
            base,
            space: 0,
            flags: 0,
            offset: OFFSET_APPEND,
        };
        let mut params: Vec<RootParam> = (0..16)
            .map(|reg| RootParam {
                param: Param::View {
                    kind: ViewKind::Cbv,
                    reg,
                    space: 0,
                    flags: 0,
                },
                visibility: vis::ALL,
            })
            .collect();
        params.push(RootParam {
            param: Param::Table(vec![r(RangeKind::Srv, 64, 0), r(RangeKind::Uav, 8, 0)]),
            visibility: vis::ALL,
        });
        params.push(RootParam {
            param: Param::Table(vec![r(RangeKind::Sampler, 16, 0)]),
            visibility: vis::ALL,
        });
        params.push(RootParam {
            param: Param::Constants {
                reg: 0,
                space: 1,
                num: 4,
            },
            visibility: vis::ALL,
        });
        params.push(RootParam {
            param: Param::Table(vec![r(RangeKind::Srv, 16, 112), r(RangeKind::Uav, 48, 16)]),
            visibility: vis::ALL,
        });
        let rs = RootSignature {
            version: 2,
            params,
            ..Default::default()
        };
        assert!(Layout::new(&rs).compact);
        let used = |kind, lower, count, space| Used {
            kind,
            space,
            lower,
            count,
            typed: false,
        };
        let b = identity_binds(
            &rs,
            Stage::Compute,
            &[
                used(RangeKind::Cbv, 13, 1, 0),
                used(RangeKind::Srv, 5, 1, 0),
                used(RangeKind::Uav, 7, 1, 0),
                used(RangeKind::Sampler, 3, 1, 0),
            ],
        )
        .unwrap();
        assert_eq!(
            b,
            [
                StageBind {
                    param: 13,
                    src: Src::View,
                    kind: RangeKind::Cbv,
                    slot: 13,
                    count: 1
                },
                StageBind {
                    param: 16,
                    src: Src::Table { offset: 5 },
                    kind: RangeKind::Srv,
                    slot: 5,
                    count: 1
                },
                StageBind {
                    param: 16,
                    src: Src::Table { offset: 71 },
                    kind: RangeKind::Uav,
                    slot: 7,
                    count: 1
                },
                StageBind {
                    param: 17,
                    src: Src::Table { offset: 3 },
                    kind: RangeKind::Sampler,
                    slot: 3,
                    count: 1
                },
            ]
        );
        assert_eq!(
            root_cb_slot(Some(&b), &Layout::new(&rs), 13, Stage::Compute),
            Some(13)
        );
        // registers the root signature covers but the slot model cannot place (u16+, t112+:
        // binding them at their own numbers would misbind silently)
        for bad in [
            used(RangeKind::Uav, 16, 1, 0),
            used(RangeKind::Srv, 112, 1, 0),
        ] {
            let e = identity_binds(&rs, Stage::Compute, &[bad]).unwrap_err();
            assert!(e.contains("past the slots"), "{bad:?}: {e}");
        }
        // a register no parameter covers, past the slots, in another space or unbounded
        for bad in [
            used(RangeKind::Uav, 8, 1, 0),
            used(RangeKind::Cbv, 14, 1, 0),
            used(RangeKind::Cbv, 0, 1, 1),
            used(RangeKind::Srv, 0, u32::MAX, 0),
        ] {
            assert!(
                identity_binds(&rs, Stage::Compute, &[bad]).is_err(),
                "{bad:?}"
            );
        }
    }
}
