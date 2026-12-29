//! Command signatures (`CreateCommandSignature`) and the argument records `ExecuteIndirect`
//! reads. Everything here comes from the app: the signature's stride and arguments, and at
//! execution the count, the argument buffer's bytes and its offsets. Signatures are validated
//! once (one draw or dispatch, last; root arguments against the root signature); execution
//! reads only whole records inside the buffer ([`plan`]) and decodes them without trusting
//! any value ([`decode`]).

use crate::rootsig::{Param, RootSignature, ViewKind};

/// D3D12_INDIRECT_ARGUMENT_TYPE values.
pub mod ty {
    pub const DRAW: u32 = 0;
    pub const DRAW_INDEXED: u32 = 1;
    pub const DISPATCH: u32 = 2;
    pub const VERTEX_BUFFER_VIEW: u32 = 3;
    pub const INDEX_BUFFER_VIEW: u32 = 4;
    pub const CONSTANT: u32 = 5;
    pub const CONSTANT_BUFFER_VIEW: u32 = 6;
    pub const SHADER_RESOURCE_VIEW: u32 = 7;
    pub const UNORDERED_ACCESS_VIEW: u32 = 8;
    pub const DISPATCH_RAYS: u32 = 9;
    pub const DISPATCH_MESH: u32 = 10;
    pub const INCREMENTING_CONSTANT: u32 = 11;
}

/// Arguments one signature holds at most (D3D12 sets no limit; a record of more is not a
/// real engine's).
pub const MAX_ARGS: usize = 64;
/// The largest stride taken (bytes between records).
pub const MAX_STRIDE: u32 = 1 << 16;
/// Commands one ExecuteIndirect runs at most on the replay.
pub const MAX_COMMANDS: u32 = 1 << 16;
/// Work one ExecuteIndirect runs at most on the replay: the sum over its records of vertices
/// (or indices) times instances and of thread groups. A real engine's indirect batch is far
/// below this (Godot: thousands of vertices x a few instances per record); a hostile argument
/// buffer is not (65,536 records of u32::MAX instances each).
pub const MAX_WORK: u64 = 1 << 32;
/// DXGI_FORMAT_R16_UINT and DXGI_FORMAT_R32_UINT, the index buffer view formats D3D12 takes.
pub const INDEX_R16_UINT: u32 = 57;
pub const INDEX_R32_UINT: u32 = 42;

/// One D3D12_INDIRECT_ARGUMENT_DESC: its type and the union's three words (VertexBuffer.Slot;
/// Constant.RootParameterIndex, DestOffsetIn32BitValues, Num32BitValuesToSet; the views'
/// RootParameterIndex), as the app wrote them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawArg {
    pub ty: u32,
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    Draw,
    DrawIndexed,
    Dispatch,
    /// D3D12_DISPATCH_MESH_ARGUMENTS (three u32s; the layout of Metal's indirect mesh grid).
    DispatchMesh,
    VertexBuffer {
        slot: u32,
    },
    IndexBuffer,
    Constant {
        param: u32,
        dest: u32,
        num: u32,
    },
    Cbv {
        param: u32,
    },
}

impl ArgKind {
    /// Bytes of this argument in a record.
    pub fn size(self) -> u32 {
        match self {
            ArgKind::Draw => 16,
            ArgKind::DrawIndexed => 20,
            ArgKind::Dispatch | ArgKind::DispatchMesh => 12,
            ArgKind::VertexBuffer { .. } | ArgKind::IndexBuffer => 16,
            // checked against the root parameter; saturating so a hostile count fails the
            // stride check instead of wrapping
            ArgKind::Constant { num, .. } => num.saturating_mul(4),
            ArgKind::Cbv { .. } => 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    /// Bytes from one record to the next.
    pub stride: u32,
    /// (argument, byte offset in the record).
    pub args: Vec<(ArgKind, u32)>,
    /// Bytes of a record the arguments use (<= stride).
    pub size: u32,
}

impl Signature {
    /// Whether the signature's command is a dispatch (its root arguments are compute's).
    pub fn compute(&self) -> bool {
        matches!(self.args.last(), Some((ArgKind::Dispatch, _)))
    }

    /// Validates an app's signature: 1..=MAX_ARGS arguments, exactly one draw, indexed draw or
    /// dispatch and it last; vertex/index buffer views only for draws; root constants and
    /// root CBVs only against `rs` with a parameter of that type (constants inside its count).
    /// Root SRV/UAV views, rays, mesh dispatches and incrementing constants are not supported
    /// yet. The stride is 4-aligned, at least the record and at most MAX_STRIDE.
    pub fn new(stride: u32, raw: &[RawArg], rs: Option<&RootSignature>) -> Result<Self, String> {
        Self::build(stride, raw, rs, false)
    }

    /// [`Signature::new`] that also takes a mesh dispatch (DISPATCH_MESH) as the command
    /// (`VMMATE_D3D12_MESH=1`): no vertex or index buffer views with it; its root arguments
    /// are the graphics root signature's.
    pub fn new_mesh(
        stride: u32,
        raw: &[RawArg],
        rs: Option<&RootSignature>,
    ) -> Result<Self, String> {
        Self::build(stride, raw, rs, true)
    }

    /// Whether the signature's command is a mesh dispatch.
    pub fn mesh(&self) -> bool {
        matches!(self.args.last(), Some((ArgKind::DispatchMesh, _)))
    }

    fn build(
        stride: u32,
        raw: &[RawArg],
        rs: Option<&RootSignature>,
        mesh: bool,
    ) -> Result<Self, String> {
        if raw.is_empty() || raw.len() > MAX_ARGS {
            return Err(format!("{} arguments", raw.len()));
        }
        let mut args = Vec::with_capacity(raw.len());
        let mut at = 0u32;
        let last = raw.len() - 1;
        let draw = matches!(raw[last].ty, ty::DRAW | ty::DRAW_INDEXED);
        for (i, r) in raw.iter().enumerate() {
            let kind = match r.ty {
                ty::DRAW => ArgKind::Draw,
                ty::DRAW_INDEXED => ArgKind::DrawIndexed,
                ty::DISPATCH => ArgKind::Dispatch,
                ty::VERTEX_BUFFER_VIEW if r.a < 32 => ArgKind::VertexBuffer { slot: r.a },
                ty::VERTEX_BUFFER_VIEW => return Err(format!("vertex buffer slot {}", r.a)),
                ty::INDEX_BUFFER_VIEW => ArgKind::IndexBuffer,
                ty::CONSTANT => {
                    let p = root_param(rs, r.a)?;
                    let Param::Constants { num, .. } = p else {
                        return Err(format!("root parameter {} is not constants", r.a));
                    };
                    let end = r.b.checked_add(r.c);
                    if r.c == 0 || end.is_none_or(|e| e > *num) {
                        return Err(format!(
                            "constants {}+{} past parameter {}'s {num}",
                            r.b, r.c, r.a
                        ));
                    }
                    ArgKind::Constant {
                        param: r.a,
                        dest: r.b,
                        num: r.c,
                    }
                }
                ty::CONSTANT_BUFFER_VIEW => {
                    let p = root_param(rs, r.a)?;
                    if !matches!(
                        p,
                        Param::View {
                            kind: ViewKind::Cbv,
                            ..
                        }
                    ) {
                        return Err(format!("root parameter {} is not a root CBV", r.a));
                    }
                    ArgKind::Cbv { param: r.a }
                }
                ty::DISPATCH_MESH if mesh => ArgKind::DispatchMesh,
                ty::SHADER_RESOURCE_VIEW
                | ty::UNORDERED_ACCESS_VIEW
                | ty::DISPATCH_RAYS
                | ty::DISPATCH_MESH
                | ty::INCREMENTING_CONSTANT => {
                    return Err(format!("argument type {} is not supported yet", r.ty));
                }
                t => return Err(format!("argument type {t}")),
            };
            let command = matches!(
                kind,
                ArgKind::Draw | ArgKind::DrawIndexed | ArgKind::Dispatch | ArgKind::DispatchMesh
            );
            if command != (i == last) {
                return Err("one draw or dispatch, as the last argument".into());
            }
            if !draw && matches!(kind, ArgKind::VertexBuffer { .. } | ArgKind::IndexBuffer) {
                return Err("vertex or index buffer views in a dispatch signature".into());
            }
            args.push((kind, at));
            at = at
                .checked_add(kind.size())
                .ok_or_else(|| "record size".to_string())?;
        }
        if !stride.is_multiple_of(4) || stride < at || stride > MAX_STRIDE {
            return Err(format!("stride {stride} for a {at}-byte record"));
        }
        Ok(Signature {
            stride,
            args,
            size: at,
        })
    }
}

fn root_param(rs: Option<&RootSignature>, i: u32) -> Result<&Param, String> {
    let rs = rs.ok_or_else(|| "root arguments without a root signature".to_string())?;
    rs.params
        .get(i as usize)
        .map(|p| &p.param)
        .ok_or_else(|| format!("root parameter {i} of {}", rs.params.len()))
}

/// How many commands an ExecuteIndirect runs: `max`, lowered to the count buffer's value
/// (when there is one), to MAX_COMMANDS and to the whole records the argument buffer holds
/// from `offset` (`width` bytes). Also whether records were cut (a value past the buffer).
pub fn plan(sig: &Signature, max: u32, count: Option<u32>, offset: u64, width: u64) -> (u32, bool) {
    let want = count.map_or(max, |c| c.min(max));
    let n = want.min(MAX_COMMANDS);
    if n == 0 {
        return (0, false);
    }
    let Some(avail) = width.checked_sub(offset) else {
        return (0, true);
    };
    let size = u64::from(sig.size);
    let fits = if avail < size {
        0
    } else {
        // stride >= size >= 4 > 0 (Signature::new)
        (avail - size) / u64::from(sig.stride.max(1)) + 1
    };
    let n64 = u64::from(n).min(fits);
    (n64 as u32, n64 < u64::from(want))
}

/// Bytes an ExecuteIndirect of `n` commands reads from its offset: (n - 1) * stride + size.
pub fn span(sig: &Signature, n: u32) -> Option<u64> {
    let n = u64::from(n).checked_sub(1)?;
    n.checked_mul(u64::from(sig.stride))?
        .checked_add(u64::from(sig.size))
}

/// The command one ExecuteIndirect record runs on the GPU route (`VMMATE_D3D12_GPU_INDIRECT=1`,
/// docs/designs/d3d12-gpu-indirect.md): the GPU reads its arguments where they are, and the
/// replay never reads the argument or count buffer back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuCommand {
    Draw,
    DrawIndexed,
    Dispatch,
}

/// Why an ExecuteIndirect takes the CPU route (its count and records read back, then run as
/// direct commands) with the GPU route switched on, by kind. Counted per kind by the replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuRoute {
    /// The signature sets root constants or a root CBV per record.
    RootArguments,
    /// The signature sets vertex or index buffer views per record (GPU virtual addresses
    /// only the CPU side can turn into buffers).
    BufferViews,
    /// A DispatchMesh signature.
    Mesh,
    /// The argument buffer offset or the count buffer offset is not a multiple of 4, or a
    /// command's arguments or the count start past 4 GiB (the GPU commands carry u32 offsets).
    Offset,
    /// The executor does not run the commands the route needs (protocol 1.24 indirect
    /// draws; 1.33 count gates).
    Consumer,
    /// The recorder needs the counts on the CPU (stream output accounts the vertices).
    StreamOutput,
    /// A counted call would send more than [`GPU_COUNTED_MAX`] gated commands (each encoded
    /// and validated on the GPU even when the count gates it out).
    ManyRecords,
    /// The signature sets a root CBV per record and the executor could not resolve every
    /// address the records may hold on the GPU: an upload or readback buffer whose GPU copy is
    /// not the app's memory (not read in place, so the replay would have to know which range to
    /// sync), a buffer without a GPU buffer, or a parameter that is not what the argument sets.
    RootTable,
    /// The signature sets a root CBV per record and the device has more live buffers than the
    /// executor's address table takes (`vmmate_gpucmd::roots::MAX_ENTRIES`, 4096): each fill
    /// makes every registered buffer resident, so its cost is bounded by refusing past it.
    RootBuffers,
    /// The signature sets root arguments per record and the executor's root fill kernel did
    /// not build (its GPU hello lacks `INDIRECT_ROOTS`).
    FillKernel,
}

/// Gated commands one counted ExecuteIndirect sends at most on the GPU route: past this the
/// per-record cost of records the count may never run (a gate, a validation kernel and an
/// empty draw each) outweighs the CPU route's two readbacks. Until the ICB phase
/// (`executeCommandsInBuffer` with a GPU range) such calls take the CPU route, counted.
pub const GPU_COUNTED_MAX: u32 = 1024;

impl CpuRoute {
    pub const COUNT: usize = 10;
    pub const ALL: [CpuRoute; Self::COUNT] = [
        CpuRoute::RootArguments,
        CpuRoute::BufferViews,
        CpuRoute::Mesh,
        CpuRoute::Offset,
        CpuRoute::Consumer,
        CpuRoute::StreamOutput,
        CpuRoute::ManyRecords,
        CpuRoute::RootTable,
        CpuRoute::RootBuffers,
        CpuRoute::FillKernel,
    ];

    pub fn name(self) -> &'static str {
        match self {
            CpuRoute::RootArguments => "root arguments per record",
            CpuRoute::BufferViews => "vertex or index buffer views per record",
            CpuRoute::Mesh => "mesh dispatch",
            CpuRoute::Offset => "offset unaligned or past 4 GiB",
            CpuRoute::Consumer => "executor too old",
            CpuRoute::StreamOutput => "stream output bound",
            CpuRoute::ManyRecords => "counted call past the GPU record cap",
            CpuRoute::RootTable => "root CBV addresses not resolvable on the GPU",
            CpuRoute::RootBuffers => "root CBVs with more than 4096 live buffers",
            CpuRoute::FillKernel => "executor's root fill kernel did not build",
        }
    }
}

/// The GPU route's command for `sig`, or why the signature takes the CPU route. Only a
/// signature whose one argument is its draw, indexed draw or dispatch translates: state
/// arguments (root constants, root CBVs, vertex and index buffer views) would have to change
/// bindings between the GPU's records, which the recorder cannot do without reading them.
pub fn gpu_command(sig: &Signature) -> Result<GpuCommand, CpuRoute> {
    let views =
        |a: &(ArgKind, u32)| matches!(a.0, ArgKind::VertexBuffer { .. } | ArgKind::IndexBuffer);
    let roots = |a: &(ArgKind, u32)| matches!(a.0, ArgKind::Constant { .. } | ArgKind::Cbv { .. });
    if sig.args.iter().any(views) {
        return Err(CpuRoute::BufferViews);
    }
    if sig.args.iter().any(roots) {
        return Err(CpuRoute::RootArguments);
    }
    match sig.args.as_slice() {
        [(ArgKind::Draw, 0)] => Ok(GpuCommand::Draw),
        [(ArgKind::DrawIndexed, 0)] => Ok(GpuCommand::DrawIndexed),
        [(ArgKind::Dispatch, 0)] => Ok(GpuCommand::Dispatch),
        // (Signature::new admits one command, last: only a mesh dispatch is left)
        _ => Err(CpuRoute::Mesh),
    }
}

/// Root ops one GPU-route signature carries at most (`vmmate_gpucmd::roots::MAX_OPS`).
pub const MAX_ROOT_OPS: usize = 16;

/// A root argument every record of a GPU-route signature sets (D12I, phase 2 of
/// docs/designs/d3d12-gpu-indirect.md): root constants (`num` values for constants
/// `dest..` of parameter `param`) or a root CBV of parameter `param`, at byte `at` of the
/// record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootArg {
    Constants {
        param: u32,
        dest: u32,
        num: u32,
        at: u32,
    },
    Cbv {
        param: u32,
        at: u32,
    },
}

/// A signature the GPU route runs: its command, the command's byte offset in a record, and
/// the root arguments each record sets before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuSignature {
    pub cmd: GpuCommand,
    pub at: u32,
    pub roots: Vec<RootArg>,
}

/// The GPU route's view of `sig`, or why it takes the CPU route: root constants and root CBVs
/// before a draw, indexed draw or dispatch translate when `roots` is on
/// (`VMMATE_D3D12_GPU_INDIRECT_ROOTS`, at most [`MAX_ROOT_OPS`]); vertex and index buffer
/// views never do (the encoder binds them; the GPU cannot change them between records
/// without indirect command buffers).
pub fn gpu_signature(sig: &Signature, roots: bool) -> Result<GpuSignature, CpuRoute> {
    let mut ops = Vec::new();
    for &(kind, at) in &sig.args {
        match kind {
            ArgKind::VertexBuffer { .. } | ArgKind::IndexBuffer => {
                return Err(CpuRoute::BufferViews);
            }
            ArgKind::Constant { param, dest, num } => ops.push(RootArg::Constants {
                param,
                dest,
                num,
                at,
            }),
            ArgKind::Cbv { param } => ops.push(RootArg::Cbv { param, at }),
            _ => {}
        }
    }
    // (two arguments of one parameter would bind one slot twice, the CPU route merges them)
    let param = |r: &RootArg| match *r {
        RootArg::Constants { param, .. } | RootArg::Cbv { param, .. } => param,
    };
    let repeated = (1..ops.len()).any(|i| ops[..i].iter().any(|o| param(o) == param(&ops[i])));
    if !ops.is_empty() && (!roots || ops.len() > MAX_ROOT_OPS || repeated) {
        return Err(CpuRoute::RootArguments);
    }
    let cmd = match sig.args.last() {
        Some((ArgKind::Draw, _)) => GpuCommand::Draw,
        Some((ArgKind::DrawIndexed, _)) => GpuCommand::DrawIndexed,
        Some((ArgKind::Dispatch, _)) => GpuCommand::Dispatch,
        // (Signature::new admits one command, last: only a mesh dispatch is left)
        _ => return Err(CpuRoute::Mesh),
    };
    Ok(GpuSignature {
        cmd,
        at: sig.args.last().map_or(0, |a| a.1),
        roots: ops,
    })
}

/// Stages in the order a root op lists the constant buffer slot each reads it from (the
/// protocol's `vmmate_gpucmd::roots::STAGES`).
pub const ROOT_STAGES: [crate::layout::Stage; 6] = {
    use crate::layout::Stage;
    [
        Stage::Vertex,
        Stage::Pixel,
        Stage::Geometry,
        Stage::Hull,
        Stage::Domain,
        Stage::Compute,
    ]
};

/// A stage that reads no slot of an op ([`RootOp::slots`]).
pub const NO_SLOT: u8 = 0xFF;
/// Constants a root constants parameter holds at most (the root signature's 64 DWORDs).
pub const MAX_PARAM_CONSTANTS: u32 = 64;

/// One root argument as ExecuteIndirect's GPU route sends it (`vmmate_gpucmd::roots::Op`):
/// its byte offset in a record, for root constants the words it sets (`dest`, `num`) over the
/// parameter's current values (`base`, the parameter's whole count), and the constant buffer
/// slot each of [`ROOT_STAGES`] reads the parameter from ([`NO_SLOT`]: none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootOp {
    pub at: u32,
    pub constants: Option<(u32, u32, Vec<u32>)>,
    pub slots: [u8; 6],
}

/// The GPU route's root ops for `roots` ([`gpu_signature`]) under the root signature's
/// `layout`: `own[k]` is the pipeline's own bindings of stage `ROOT_STAGES[k]` (None: the
/// layout's), `runs[k]` whether the call's pipeline runs that stage, `current(param)` the root
/// constants the list set (shorter or empty: zeros). Err(RootTable) when a parameter is not
/// what the argument sets (the CPU route then reads the records and applies the replay's own
/// checks) or holds more than [`MAX_PARAM_CONSTANTS`].
pub fn root_ops(
    roots: &[RootArg],
    layout: &crate::layout::Layout,
    own: [Option<&[crate::layout::StageBind]>; 6],
    runs: [bool; 6],
    current: impl Fn(u32) -> Vec<u32>,
) -> Result<Vec<RootOp>, CpuRoute> {
    use crate::layout::{Binding, root_cb_slot};
    let mut ops = Vec::with_capacity(roots.len());
    for r in roots {
        let (param, at) = match *r {
            RootArg::Constants { param, at, .. } | RootArg::Cbv { param, at } => (param, at),
        };
        let binding = layout
            .params
            .get(param as usize)
            .map(|p| &p.binding)
            .ok_or(CpuRoute::RootTable)?;
        let constants = match (*r, binding) {
            (RootArg::Constants { dest, num, .. }, Binding::Constants { num: count, .. }) => {
                if *count > MAX_PARAM_CONSTANTS || dest.checked_add(num).is_none_or(|e| e > *count)
                {
                    return Err(CpuRoute::RootTable);
                }
                let mut base = current(param);
                base.resize(*count as usize, 0);
                Some((dest, num, base))
            }
            (
                RootArg::Cbv { .. },
                Binding::View {
                    kind: ViewKind::Cbv,
                    ..
                },
            ) => None,
            _ => return Err(CpuRoute::RootTable),
        };
        let mut slots = [NO_SLOT; 6];
        for (k, stage) in ROOT_STAGES.iter().enumerate() {
            if !runs[k] {
                continue;
            }
            if let Some(s) = root_cb_slot(own[k], layout, param, *stage) {
                // (below MAX_CBV, 14: a slot past it the replay does not bind either)
                slots[k] = s as u8;
            }
        }
        ops.push(RootOp {
            at,
            constants,
            slots,
        });
    }
    Ok(ops)
}

/// The CPU route's root constants update (the replay's `SetGraphicsRoot32BitConstants` and
/// a record's constants argument): `values` replace words `offset..` of the parameter's
/// current constants `cur`, which first grow to the parameter's `room` with zeros. False
/// (nothing changes) past the parameter's count.
pub fn apply_root_constants(cur: &mut Vec<u32>, room: u32, offset: u32, values: &[u32]) -> bool {
    let room = room as usize;
    let Some(end) = (offset as usize).checked_add(values.len()) else {
        return false;
    };
    if end > room {
        return false;
    }
    cur.resize(room, 0);
    cur[offset as usize..end].copy_from_slice(values);
    true
}

/// The constant buffer the CPU route binds for a root constants parameter of `num` values
/// whose current constants are `cur`: the values in whole vectors, zeros after them (the
/// shader reads 0 past the buffer).
pub fn root_constant_words(cur: &[u32], num: u32) -> Vec<u32> {
    let mut v = cur.to_vec();
    v.resize((num as usize).max(1).next_multiple_of(4), 0);
    v
}

/// An ExecuteIndirect on the GPU route: `n` commands, command `i`'s arguments at byte
/// `first + i * stride + at` of the argument buffer (record `i` starts at `first + i * stride`), each gated on the count buffer when there is
/// one (command `i` runs when the count is greater than `i`, decided on the GPU), and whether
/// records were cut (past the buffer or MAX_COMMANDS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPlan {
    pub n: u32,
    pub first: u32,
    pub stride: u32,
    /// The command's byte offset in a record (0 for a signature of one command).
    pub at: u32,
    pub cut: bool,
    /// Each command's work cap: its share of the call's budget, [`MAX_WORK`] / `n`, but never
    /// below [`WORK_FLOOR`] (at most u32::MAX). The GPU runs nothing for a command over it
    /// (vertices or indices times instances, or thread groups). `n` counts the planned
    /// records, not the ones a count lets run, so without the floor a large MaxCommandCount
    /// would drop real draws the CPU route's cumulative budget runs; with it a call's total
    /// stays below max(MAX_WORK, n * WORK_FLOOR), at most 2^40 (a bound on a hostile
    /// buffer's GPU time, not D3D's limit).
    pub work: u32,
}

impl GpuPlan {
    /// Command `i`'s argument offset (`i < n`: no overflow, [`gpu_plan`] checked the last).
    pub fn offset(&self, i: u32) -> u32 {
        self.first + i * self.stride + self.at
    }
}

/// The GPU route's records for a translatable signature (its command at the record offset of
/// its last argument):
/// `max` lowered to MAX_COMMANDS and to the whole records the buffer holds, as [`plan`]
/// does without the count (the GPU applies it; `counted`: the call has a count buffer).
/// Err(Offset) when `offset` is not 4-aligned or a command's arguments would start past
/// u32::MAX (the CPU route reads those); Err(ManyRecords) for a counted call of more than
/// [`GPU_COUNTED_MAX`] records.
pub fn gpu_plan(
    sig: &Signature,
    max: u32,
    counted: bool,
    offset: u64,
    width: u64,
) -> Result<GpuPlan, CpuRoute> {
    if !offset.is_multiple_of(4) {
        return Err(CpuRoute::Offset);
    }
    let (n, cut) = plan(sig, max, None, offset, width);
    if counted && n > GPU_COUNTED_MAX {
        return Err(CpuRoute::ManyRecords);
    }
    let at = sig.args.last().map_or(0, |a| a.1);
    if n == 0 {
        return Ok(GpuPlan {
            n,
            first: 0,
            stride: sig.stride,
            at,
            cut,
            work: 0,
        });
    }
    let last = u64::from(n - 1) * u64::from(sig.stride) + offset + u64::from(at);
    if last > u64::from(u32::MAX) {
        return Err(CpuRoute::Offset);
    }
    Ok(GpuPlan {
        n,
        // (offset <= last <= u32::MAX)
        first: offset as u32,
        stride: sig.stride,
        at,
        cut,
        work: (MAX_WORK / u64::from(n))
            .max(WORK_FLOOR)
            .min(u64::from(u32::MAX)) as u32,
    })
}

/// The least work cap a GPU-route command gets ([`GpuPlan::work`]): 16.7M vertices or indices
/// times instances, above any single real draw seen in Unity, UE5 or Godot captures.
pub const WORK_FLOOR: u64 = 1 << 24;

/// The count buffer's word for the GPU route: Some(its offset), as the GPU commands carry
/// it; None when the word is not inside the buffer of `width` bytes (the call is dropped, as
/// the CPU route drops it); Err(Offset) (the CPU route) when the offset is not 4-aligned or
/// past u32::MAX.
pub fn gpu_count(offset: u64, width: u64) -> Result<Option<u32>, CpuRoute> {
    if !offset.is_multiple_of(4) {
        return Err(CpuRoute::Offset);
    }
    if offset.checked_add(4).is_none_or(|end| end > width) {
        return Ok(None);
    }
    u32::try_from(offset)
        .map(Some)
        .map_err(|_| CpuRoute::Offset)
}

/// One decoded argument of a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    Draw {
        vertices: u32,
        instances: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    DrawIndexed {
        indices: u32,
        instances: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    },
    Dispatch([u32; 3]),
    DispatchMesh([u32; 3]),
    VertexBuffer {
        slot: u32,
        va: u64,
        size: u32,
        stride: u32,
    },
    IndexBuffer {
        va: u64,
        size: u32,
        format: u32,
    },
    Constant {
        param: u32,
        dest: u32,
        values: Vec<u32>,
    },
    Cbv {
        param: u32,
        va: u64,
    },
}

/// The arguments of the record at the start of `rec`, or None when `rec` is shorter than the
/// signature's record.
pub fn decode(sig: &Signature, rec: &[u8]) -> Option<Vec<Decoded>> {
    let word = |at: u32, k: u32| -> Option<u32> {
        let o = at.checked_add(k.checked_mul(4)?)? as usize;
        Some(u32::from_le_bytes(
            rec.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let qword = |at: u32| -> Option<u64> {
        Some(u64::from(word(at, 0)?) | (u64::from(word(at, 1)?) << 32))
    };
    sig.args
        .iter()
        .map(|&(kind, at)| {
            Some(match kind {
                ArgKind::Draw => Decoded::Draw {
                    vertices: word(at, 0)?,
                    instances: word(at, 1)?,
                    first_vertex: word(at, 2)?,
                    first_instance: word(at, 3)?,
                },
                ArgKind::DrawIndexed => Decoded::DrawIndexed {
                    indices: word(at, 0)?,
                    instances: word(at, 1)?,
                    first_index: word(at, 2)?,
                    base_vertex: word(at, 3)? as i32,
                    first_instance: word(at, 4)?,
                },
                ArgKind::Dispatch => Decoded::Dispatch([word(at, 0)?, word(at, 1)?, word(at, 2)?]),
                ArgKind::DispatchMesh => {
                    Decoded::DispatchMesh([word(at, 0)?, word(at, 1)?, word(at, 2)?])
                }
                ArgKind::VertexBuffer { slot } => Decoded::VertexBuffer {
                    slot,
                    va: qword(at)?,
                    size: word(at, 2)?,
                    stride: word(at, 3)?,
                },
                ArgKind::IndexBuffer => Decoded::IndexBuffer {
                    va: qword(at)?,
                    size: word(at, 2)?,
                    format: word(at, 3)?,
                },
                ArgKind::Constant { param, dest, num } => Decoded::Constant {
                    param,
                    dest,
                    values: (0..num).map(|k| word(at, k)).collect::<Option<_>>()?,
                },
                ArgKind::Cbv { param } => Decoded::Cbv {
                    param,
                    va: qword(at)?,
                },
            })
        })
        .collect()
}

/// Why a decoded record does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Its index buffer view's format is neither R16_UINT nor R32_UINT: the record is skipped
    /// whole (no argument of it is applied) and the next record runs.
    IndexFormat(u32),
    /// It would take the call past [`MAX_WORK`]: it and every later record are dropped.
    Work,
}

/// The work of a decoded record: vertices (or indices) x instances of its draw, or the thread
/// groups of its dispatch; saturating, so a hostile record counts as at least [`MAX_WORK`].
pub fn work(decoded: &[Decoded]) -> u64 {
    decoded
        .iter()
        .map(|d| match *d {
            Decoded::Draw {
                vertices,
                instances,
                ..
            } => u64::from(vertices).saturating_mul(u64::from(instances)),
            Decoded::DrawIndexed {
                indices, instances, ..
            } => u64::from(indices).saturating_mul(u64::from(instances)),
            Decoded::Dispatch([x, y, z]) | Decoded::DispatchMesh([x, y, z]) => u64::from(x)
                .saturating_mul(u64::from(y))
                .saturating_mul(u64::from(z)),
            _ => 0,
        })
        .fold(0u64, u64::saturating_add)
}

/// The work an ExecuteIndirect call has left ([`MAX_WORK`] at its start).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget(u64);

impl Default for Budget {
    fn default() -> Self {
        Self(MAX_WORK)
    }
}

impl Budget {
    /// Validates a whole decoded record before any of its arguments is applied, and charges its
    /// work. Ok: run every argument of it. Err(IndexFormat): skip it (nothing charged).
    /// Err(Work): stop the call (this budget stays exhausted, so later records stop too).
    pub fn admit(&mut self, decoded: &[Decoded]) -> Result<(), Refused> {
        if self.0 == 0 {
            return Err(Refused::Work);
        }
        for d in decoded {
            if let Decoded::IndexBuffer { format, .. } = *d
                && format != INDEX_R16_UINT
                && format != INDEX_R32_UINT
            {
                return Err(Refused::IndexFormat(format));
            }
        }
        let w = work(decoded);
        if w > self.0 {
            self.0 = 0;
            return Err(Refused::Work);
        }
        self.0 -= w;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rootsig::RootParam;

    fn raw(ty: u32) -> RawArg {
        RawArg {
            ty,
            a: 0,
            b: 0,
            c: 0,
        }
    }

    fn rs() -> RootSignature {
        RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 4,
                    },
                    visibility: 0,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Cbv,
                        reg: 1,
                        space: 0,
                        flags: 0,
                    },
                    visibility: 0,
                },
            ],
            ..Default::default()
        }
    }

    /// Godot's three signatures: one argument each, the stride its size.
    #[test]
    fn godot_signatures() {
        for (t, n) in [(ty::DRAW, 16), (ty::DRAW_INDEXED, 20), (ty::DISPATCH, 12)] {
            let s = Signature::new(n, &[raw(t)], None).unwrap();
            assert_eq!((s.size, s.stride), (n, n));
            assert_eq!(s.compute(), t == ty::DISPATCH);
        }
        let s = Signature::new(20, &[raw(ty::DRAW_INDEXED)], None).unwrap();
        let mut rec = Vec::new();
        for v in [36u32, 2, 6, (-3i32) as u32, 1] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            decode(&s, &rec).unwrap(),
            [Decoded::DrawIndexed {
                indices: 36,
                instances: 2,
                first_index: 6,
                base_vertex: -3,
                first_instance: 1
            }]
        );
        assert!(decode(&s, &rec[..19]).is_none());
    }

    #[test]
    fn root_arguments_and_views() {
        let r = rs();
        let args = [
            RawArg {
                ty: ty::CONSTANT,
                a: 0,
                b: 1,
                c: 3,
            },
            RawArg {
                ty: ty::CONSTANT_BUFFER_VIEW,
                a: 1,
                b: 0,
                c: 0,
            },
            RawArg {
                ty: ty::VERTEX_BUFFER_VIEW,
                a: 2,
                b: 0,
                c: 0,
            },
            raw(ty::INDEX_BUFFER_VIEW),
            raw(ty::DRAW_INDEXED),
        ];
        let s = Signature::new(72, &args, Some(&r)).unwrap();
        assert_eq!(s.size, 12 + 8 + 16 + 16 + 20);
        assert_eq!(
            s.args.iter().map(|a| a.1).collect::<Vec<_>>(),
            [0, 12, 20, 36, 52]
        );
        let mut rec = vec![0u8; 72];
        rec[0..4].copy_from_slice(&7u32.to_le_bytes());
        rec[12..20].copy_from_slice(&0x1_0000_0100u64.to_le_bytes());
        let d = decode(&s, &rec).unwrap();
        assert_eq!(
            d[0],
            Decoded::Constant {
                param: 0,
                dest: 1,
                values: vec![7, 0, 0]
            }
        );
        assert_eq!(
            d[1],
            Decoded::Cbv {
                param: 1,
                va: 0x1_0000_0100
            }
        );
    }

    #[test]
    fn hostile_signatures_are_refused() {
        let r = rs();
        let bad = |stride, args: &[RawArg], rs| Signature::new(stride, args, rs).is_err();
        assert!(bad(16, &[], None));
        assert!(bad(16, &[raw(ty::DRAW); 65], None));
        // command not last, two commands, none
        assert!(bad(32, &[raw(ty::DRAW), raw(ty::INDEX_BUFFER_VIEW)], None));
        assert!(bad(32, &[raw(ty::DRAW), raw(ty::DRAW)], None));
        assert!(bad(16, &[raw(ty::INDEX_BUFFER_VIEW)], None));
        // stride: short, unaligned, huge
        assert!(bad(12, &[raw(ty::DRAW)], None));
        assert!(bad(18, &[raw(ty::DRAW)], None));
        assert!(bad(MAX_STRIDE + 4, &[raw(ty::DRAW)], None));
        // root arguments: no root signature, wrong parameter, past the count, wrapping
        let c = |a, b, cc| RawArg {
            ty: ty::CONSTANT,
            a,
            b,
            c: cc,
        };
        assert!(bad(64, &[c(0, 0, 1), raw(ty::DRAW)], None));
        assert!(bad(64, &[c(1, 0, 1), raw(ty::DRAW)], Some(&r)));
        assert!(bad(64, &[c(5, 0, 1), raw(ty::DRAW)], Some(&r)));
        assert!(bad(64, &[c(0, 2, 3), raw(ty::DRAW)], Some(&r)));
        assert!(bad(64, &[c(0, u32::MAX, 2), raw(ty::DRAW)], Some(&r)));
        assert!(bad(64, &[c(0, 0, 0), raw(ty::DRAW)], Some(&r)));
        // views in a dispatch, slots past 31, unsupported types
        assert!(bad(
            64,
            &[raw(ty::INDEX_BUFFER_VIEW), raw(ty::DISPATCH)],
            None
        ));
        let vb = RawArg {
            ty: ty::VERTEX_BUFFER_VIEW,
            a: 32,
            b: 0,
            c: 0,
        };
        assert!(bad(64, &[vb, raw(ty::DRAW)], None));
        for t in [7, 8, 9, 10, 11, 12, u32::MAX] {
            assert!(bad(64, &[raw(t)], None));
        }
    }

    #[test]
    fn plans_stay_inside_the_buffer() {
        let s = Signature::new(32, &[raw(ty::DRAW)], None).unwrap();
        // 3 whole records from offset 8 in 8 + 32 * 2 + 16 bytes
        assert_eq!(plan(&s, 10, None, 8, 8 + 64 + 16), (3, true));
        assert_eq!(plan(&s, 2, None, 8, 8 + 64 + 16), (2, false));
        // the count buffer lowers, never raises
        assert_eq!(plan(&s, 2, Some(9), 0, 1 << 20), (2, false));
        assert_eq!(plan(&s, 9, Some(1), 0, 1 << 20), (1, false));
        assert_eq!(plan(&s, 9, Some(0), 0, 1 << 20), (0, false));
        // offset past the end, a record that does not fit, huge counts
        assert_eq!(plan(&s, 1, None, 100, 50), (0, true));
        assert_eq!(plan(&s, 1, None, 0, 15), (0, true));
        assert_eq!(
            plan(&s, u32::MAX, Some(u32::MAX), 0, u64::MAX),
            (MAX_COMMANDS, true)
        );
        assert_eq!(span(&s, 3), Some(80));
        assert_eq!(span(&s, 0), None);
    }

    fn draw(vertices: u32, instances: u32) -> Decoded {
        Decoded::Draw {
            vertices,
            instances,
            first_vertex: 0,
            first_instance: 0,
        }
    }

    #[test]
    fn work_is_capped_per_call() {
        // one hostile record: u32::MAX x u32::MAX, refused and the call stops
        let mut b = Budget::default();
        assert_eq!(b.admit(&[draw(u32::MAX, u32::MAX)]), Err(Refused::Work));
        assert_eq!(b.admit(&[draw(3, 1)]), Err(Refused::Work));
        // 65,536 records of 3 x u32::MAX instances: the first is already past the cap ...
        let mut b = Budget::default();
        let mut ran = 0u32;
        for _ in 0..MAX_COMMANDS {
            if b.admit(&[draw(3, u32::MAX)]).is_err() {
                break;
            }
            ran += 1;
        }
        assert_eq!(ran, 0);
        // ... and of 64 vertices x 1,024 instances (2^16 each): exactly 2^16 records fit
        let mut b = Budget::default();
        let ran = (0..MAX_COMMANDS + 8)
            .take_while(|_| b.admit(&[draw(64, 1024)]).is_ok())
            .count();
        assert_eq!(ran, 1 << 16);
        // dispatches count thread groups, saturating
        assert_eq!(work(&[Decoded::Dispatch([u32::MAX; 3])]), u64::MAX);
        assert_eq!(work(&[Decoded::Dispatch([2, 3, 4])]), 24);
        let indexed = Decoded::DrawIndexed {
            indices: 6,
            instances: 7,
            first_index: 0,
            base_vertex: 0,
            first_instance: 0,
        };
        assert_eq!(work(&[indexed]), 42);
        // a real batch: thousands of small draws stay far below the cap
        let mut b = Budget::default();
        assert!((0..4096).all(|_| b.admit(&[draw(36_000, 4)]).is_ok()));
    }

    #[test]
    fn bad_index_formats_skip_the_whole_record() {
        let ib = |format| Decoded::IndexBuffer {
            va: 0x1_0000_0000,
            size: 64,
            format,
        };
        let rec = |format| {
            vec![
                Decoded::Constant {
                    param: 0,
                    dest: 0,
                    values: vec![1],
                },
                ib(format),
                Decoded::DrawIndexed {
                    indices: 6,
                    instances: 1,
                    first_index: 0,
                    base_vertex: 0,
                    first_instance: 0,
                },
            ]
        };
        let mut b = Budget::default();
        // refused before anything is charged or applied; the next record still runs
        assert_eq!(b.admit(&rec(28)), Err(Refused::IndexFormat(28)));
        assert_eq!(b.admit(&rec(0)), Err(Refused::IndexFormat(0)));
        assert_eq!(b, Budget::default());
        assert_eq!(b.admit(&rec(INDEX_R16_UINT)), Ok(()));
        assert_eq!(b.admit(&rec(INDEX_R32_UINT)), Ok(()));
        assert_eq!(b, Budget(MAX_WORK - 12));
    }

    /// DISPATCH_MESH only through `Signature::new_mesh` (VMMATE_D3D12_MESH=1): the last
    /// argument, after graphics root arguments, never with buffer views; 12-byte records.
    #[test]
    fn mesh_dispatch_signatures() {
        let r = rs();
        assert!(Signature::new(12, &[raw(ty::DISPATCH_MESH)], None).is_err());
        let s = Signature::new_mesh(12, &[raw(ty::DISPATCH_MESH)], None).unwrap();
        assert!(s.mesh() && !s.compute());
        assert_eq!(
            (s.size, s.args.clone()),
            (12, vec![(ArgKind::DispatchMesh, 0)])
        );
        let c = RawArg {
            ty: ty::CONSTANT,
            a: 0,
            b: 0,
            c: 2,
        };
        let s = Signature::new_mesh(24, &[c, raw(ty::DISPATCH_MESH)], Some(&r)).unwrap();
        assert_eq!(s.args.last(), Some(&(ArgKind::DispatchMesh, 8)));
        let bad = |stride, args: &[RawArg]| Signature::new_mesh(stride, args, Some(&r)).is_err();
        assert!(bad(8, &[raw(ty::DISPATCH_MESH)]));
        assert!(bad(
            64,
            &[raw(ty::INDEX_BUFFER_VIEW), raw(ty::DISPATCH_MESH)]
        ));
        assert!(bad(
            64,
            &[raw(ty::VERTEX_BUFFER_VIEW), raw(ty::DISPATCH_MESH)]
        ));
        assert!(bad(64, &[raw(ty::DISPATCH_MESH), raw(ty::DISPATCH_MESH)]));
        assert!(bad(64, &[raw(ty::DISPATCH_MESH), raw(ty::DRAW)]));
        // the other unsupported types stay unsupported
        for t in [7, 8, 9, 11] {
            assert!(bad(64, &[raw(t)]), "{t}");
        }
        // records decode and charge their thread groups
        let s = Signature::new_mesh(16, &[raw(ty::DISPATCH_MESH)], None).unwrap();
        let mut rec = Vec::new();
        for w in [3u32, 4, 5, 0xdead] {
            rec.extend_from_slice(&w.to_le_bytes());
        }
        let d = decode(&s, &rec).unwrap();
        assert_eq!(d, vec![Decoded::DispatchMesh([3, 4, 5])]);
        assert_eq!(work(&d), 60);
        assert!(decode(&s, &rec[..11]).is_none());
        let huge = [Decoded::DispatchMesh([u32::MAX; 3])];
        let mut b = Budget::default();
        assert_eq!(b.admit(&huge), Err(Refused::Work));
    }
}

#[cfg(test)]
mod gpu_route_tests {
    use super::*;
    use crate::rootsig::RootParam;

    fn raw(ty: u32, a: u32, b: u32, c: u32) -> RawArg {
        RawArg { ty, a, b, c }
    }

    fn consts_rs() -> RootSignature {
        RootSignature {
            version: 2,
            params: vec![
                RootParam {
                    param: Param::Constants {
                        reg: 0,
                        space: 0,
                        num: 4,
                    },
                    visibility: 0,
                },
                RootParam {
                    param: Param::View {
                        kind: ViewKind::Cbv,
                        reg: 1,
                        space: 0,
                        flags: 0,
                    },
                    visibility: 0,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn only_lone_commands_translate() {
        let one = |t| Signature::new(32, &[raw(t, 0, 0, 0)], None).unwrap();
        assert_eq!(gpu_command(&one(ty::DRAW)), Ok(GpuCommand::Draw));
        assert_eq!(
            gpu_command(&one(ty::DRAW_INDEXED)),
            Ok(GpuCommand::DrawIndexed)
        );
        assert_eq!(gpu_command(&one(ty::DISPATCH)), Ok(GpuCommand::Dispatch));
        let rs = consts_rs();
        let vb = raw(ty::VERTEX_BUFFER_VIEW, 1, 0, 0);
        let ib = raw(ty::INDEX_BUFFER_VIEW, 0, 0, 0);
        let k = raw(ty::CONSTANT, 0, 1, 2);
        let cbv = raw(ty::CONSTANT_BUFFER_VIEW, 1, 0, 0);
        let sig = |args: &[RawArg]| Signature::new(64, args, Some(&rs)).unwrap();
        assert_eq!(
            gpu_command(&sig(&[vb, raw(ty::DRAW, 0, 0, 0)])),
            Err(CpuRoute::BufferViews)
        );
        assert_eq!(
            gpu_command(&sig(&[ib, raw(ty::DRAW_INDEXED, 0, 0, 0)])),
            Err(CpuRoute::BufferViews)
        );
        assert_eq!(
            gpu_command(&sig(&[k, raw(ty::DRAW, 0, 0, 0)])),
            Err(CpuRoute::RootArguments)
        );
        assert_eq!(
            gpu_command(&sig(&[cbv, raw(ty::DISPATCH, 0, 0, 0)])),
            Err(CpuRoute::RootArguments)
        );
        assert_eq!(
            gpu_command(&sig(&[k, vb, raw(ty::DRAW, 0, 0, 0)])),
            Err(CpuRoute::BufferViews),
            "views are named first"
        );
        let mesh = Signature::new_mesh(32, &[raw(ty::DISPATCH_MESH, 0, 0, 0)], None).unwrap();
        assert_eq!(gpu_command(&mesh), Err(CpuRoute::Mesh));
        for (i, k) in CpuRoute::ALL.iter().enumerate() {
            assert_eq!(*k as usize, i, "ALL is in value order (counter index)");
            assert!(!k.name().is_empty());
        }
    }

    /// D12I: root constants and root CBVs before the command translate (the D3D12ExecuteIndirect
    /// sample's {CBV, Draw}, UE-style {constants, DrawIndexed}); buffer views never do; the
    /// kill switch keeps the old refusal.
    #[test]
    fn root_ops_carry_bases_and_slots() {
        use crate::layout::{Layout, Src, StageBind};
        use crate::rootsig::RangeKind;
        let mut rs = consts_rs();
        rs.params[1].visibility = crate::rootsig::vis::PIXEL;
        let l = Layout::new(&rs);
        let graphics = [true, true, false, false, false, false];
        let roots = [
            RootArg::Constants {
                param: 0,
                dest: 1,
                num: 2,
                at: 0,
            },
            RootArg::Cbv { param: 1, at: 8 },
        ];
        let ops = root_ops(&roots, &l, [None; 6], graphics, |p| {
            if p == 0 { vec![7, 8] } else { vec![] }
        })
        .unwrap();
        assert_eq!(
            ops,
            [
                RootOp {
                    at: 0,
                    constants: Some((1, 2, vec![7, 8, 0, 0])),
                    slots: [0, 0, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
                },
                RootOp {
                    at: 8,
                    constants: None,
                    slots: [NO_SLOT, 1, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
                },
            ]
        );
        // the pipeline's own bindings win; a compute call reads only the compute slot
        let own = [StageBind {
            param: 1,
            src: Src::View,
            kind: RangeKind::Cbv,
            slot: 6,
            count: 1,
        }];
        let ops = root_ops(
            &roots[1..],
            &l,
            [None, Some(&own[..]), None, None, None, None],
            graphics,
            |_| vec![],
        )
        .unwrap();
        assert_eq!(ops[0].slots[1], 6);
        let compute = [false, false, false, false, false, true];
        let ops = root_ops(&roots[..1], &l, [None; 6], compute, |_| vec![]).unwrap();
        assert_eq!(
            ops[0].slots,
            [NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, 0]
        );
        assert_eq!(ops[0].constants, Some((1, 2, vec![0; 4])));
        // a slot past the 14 the replay binds: read nowhere, as the replay leaves it
        let far = [StageBind { slot: 14, ..own[0] }];
        let ops = root_ops(
            &roots[1..],
            &l,
            [None, Some(&far[..]), None, None, None, None],
            graphics,
            |_| vec![],
        )
        .unwrap();
        assert_eq!(ops[0].slots, [NO_SLOT; 6]);
        // a parameter of another kind, constants past its count, no such parameter
        let swapped = [RootArg::Cbv { param: 0, at: 0 }];
        assert_eq!(
            root_ops(&swapped, &l, [None; 6], graphics, |_| vec![]),
            Err(CpuRoute::RootTable)
        );
        let past = [RootArg::Constants {
            param: 0,
            dest: 3,
            num: 2,
            at: 0,
        }];
        assert_eq!(
            root_ops(&past, &l, [None; 6], graphics, |_| vec![]),
            Err(CpuRoute::RootTable)
        );
        let missing = [RootArg::Cbv { param: 5, at: 0 }];
        assert_eq!(
            root_ops(&missing, &l, [None; 6], graphics, |_| vec![]),
            Err(CpuRoute::RootTable)
        );
    }

    #[test]
    fn root_signatures_translate() {
        let rs = consts_rs();
        let sig = |stride, args: &[RawArg]| Signature::new(stride, args, Some(&rs)).unwrap();
        let cbv = raw(ty::CONSTANT_BUFFER_VIEW, 1, 0, 0);
        let k = raw(ty::CONSTANT, 0, 1, 2);
        let sample = sig(24, &[cbv, raw(ty::DRAW, 0, 0, 0)]);
        assert_eq!(
            gpu_signature(&sample, true),
            Ok(GpuSignature {
                cmd: GpuCommand::Draw,
                at: 8,
                roots: vec![RootArg::Cbv { param: 1, at: 0 }],
            })
        );
        assert_eq!(gpu_signature(&sample, false), Err(CpuRoute::RootArguments));
        // two arguments of one parameter (disjoint constants the CPU route merges)
        let k2 = raw(ty::CONSTANT, 0, 3, 1);
        let twice = sig(28, &[k, k2, raw(ty::DRAW, 0, 0, 0)]);
        assert_eq!(gpu_signature(&twice, true), Err(CpuRoute::RootArguments));
        let mixed = sig(40, &[k, cbv, raw(ty::DRAW_INDEXED, 0, 0, 0)]);
        assert_eq!(
            gpu_signature(&mixed, true),
            Ok(GpuSignature {
                cmd: GpuCommand::DrawIndexed,
                at: 16,
                roots: vec![
                    RootArg::Constants {
                        param: 0,
                        dest: 1,
                        num: 2,
                        at: 0
                    },
                    RootArg::Cbv { param: 1, at: 8 }
                ],
            })
        );
        let dispatch = sig(24, &[k, raw(ty::DISPATCH, 0, 0, 0)]);
        assert_eq!(
            gpu_signature(&dispatch, true).map(|g| (g.cmd, g.at)),
            Ok((GpuCommand::Dispatch, 8))
        );
        let vb = raw(ty::VERTEX_BUFFER_VIEW, 1, 0, 0);
        let ib = raw(ty::INDEX_BUFFER_VIEW, 0, 0, 0);
        for args in [
            &[cbv, vb, raw(ty::DRAW, 0, 0, 0)][..],
            &[ib, k, raw(ty::DRAW_INDEXED, 0, 0, 0)][..],
        ] {
            assert_eq!(
                gpu_signature(&sig(64, args), true),
                Err(CpuRoute::BufferViews)
            );
        }
        // lone commands: as phase 1, whatever the switch
        let lone = sig(16, &[raw(ty::DRAW, 0, 0, 0)]);
        for on in [false, true] {
            assert_eq!(
                gpu_signature(&lone, on),
                Ok(GpuSignature {
                    cmd: GpuCommand::Draw,
                    at: 0,
                    roots: vec![]
                })
            );
        }
        // more root ops than a call carries (one parameter each)
        let wide = RootSignature {
            version: 2,
            params: (0..=MAX_ROOT_OPS as u32)
                .map(|reg| RootParam {
                    param: Param::Constants {
                        reg,
                        space: 0,
                        num: 1,
                    },
                    visibility: 0,
                })
                .collect(),
            ..Default::default()
        };
        let rs = wide;
        let mut args: Vec<RawArg> = (0..=MAX_ROOT_OPS as u32)
            .map(|p| raw(ty::CONSTANT, p, 0, 1))
            .collect();
        args.push(raw(ty::DRAW, 0, 0, 0));
        let s = Signature::new(4 * (MAX_ROOT_OPS as u32 + 1) + 16, &args, Some(&rs)).unwrap();
        assert_eq!(gpu_signature(&s, true), Err(CpuRoute::RootArguments));
        args.remove(0);
        let s = Signature::new(4 * MAX_ROOT_OPS as u32 + 16, &args, Some(&rs)).unwrap();
        assert_eq!(
            gpu_signature(&s, true).map(|g| g.roots.len()),
            Ok(MAX_ROOT_OPS)
        );
        let mesh = Signature::new_mesh(32, &[raw(ty::DISPATCH_MESH, 0, 0, 0)], None).unwrap();
        assert_eq!(gpu_signature(&mesh, true), Err(CpuRoute::Mesh));
    }

    /// Property (D12I): with root arguments before the command, the GPU route's command
    /// offsets are the CPU route's records plus the command's offset in the record, the whole
    /// record lies inside the buffer, and only commands past 4 GiB are refused.
    #[test]
    fn gpu_route_with_roots_runs_the_cpu_routes_records() {
        let rs = consts_rs();
        let mut rng = Rng(0x0d12_1d12_1d12_1d12);
        for case in 0..20_000 {
            let mut args = Vec::new();
            for _ in 0..rng.below(4) {
                args.push(if rng.below(2) == 0 {
                    raw(ty::CONSTANT_BUFFER_VIEW, 1, 0, 0)
                } else {
                    let num = 1 + rng.below(4) as u32;
                    raw(ty::CONSTANT, 0, rng.below(u64::from(5 - num)) as u32, num)
                });
            }
            let (t, size) =
                [(ty::DRAW, 16), (ty::DRAW_INDEXED, 20), (ty::DISPATCH, 12)][rng.below(3) as usize];
            args.push(raw(t, 0, 0, 0));
            let rec: u32 = args
                .iter()
                .map(|a| match a.ty {
                    ty::CONSTANT => 4 * a.c,
                    ty::CONSTANT_BUFFER_VIEW => 8,
                    _ => size,
                })
                .sum();
            let stride = rec + 4 * rng.below(8) as u32;
            let sig = Signature::new(stride, &args, Some(&rs)).unwrap();
            // a parameter set twice takes the CPU route (it merges them)
            let twice = |t| args.iter().filter(|a| a.ty == t).count() > 1;
            if twice(ty::CONSTANT) || twice(ty::CONSTANT_BUFFER_VIEW) {
                assert_eq!(gpu_signature(&sig, true), Err(CpuRoute::RootArguments));
                continue;
            }
            let g = gpu_signature(&sig, true).unwrap();
            assert_eq!(g.at, rec - size, "case {case}");
            let max = rng.u32ish(80);
            let offset = if rng.below(16) == 0 {
                (1u64 << 32) - 4 * rng.below(64)
            } else {
                4 * rng.below(64)
            };
            let width = offset.saturating_add(rng.below(4096));
            let (n_cpu, _) = plan(&sig, max, None, offset, width);
            let p = match gpu_plan(&sig, max, false, offset, width) {
                Ok(p) => p,
                Err(e) => {
                    assert_eq!(e, CpuRoute::Offset, "case {case}");
                    let last = u64::from(n_cpu.saturating_sub(1)) * u64::from(stride)
                        + offset
                        + u64::from(g.at);
                    assert!(n_cpu > 0 && last > u64::from(u32::MAX), "case {case}");
                    continue;
                }
            };
            assert_eq!(p.n, n_cpu, "case {case}");
            for i in 0..p.n {
                let start = offset + u64::from(i) * u64::from(stride);
                assert_eq!(
                    u64::from(p.offset(i)),
                    start + u64::from(g.at),
                    "case {case}"
                );
                assert!(start + u64::from(sig.size) <= width, "case {case}");
            }
        }
    }

    /// Real draws inside large calls keep running on the GPU route: the
    /// share is floored, so a call's planned record count no longer starves its big draws.
    #[test]
    fn large_draws_in_large_calls_stay_within_their_cap() {
        let s = Signature::new(20, &[raw(ty::DRAW_INDEXED, 0, 0, 0)], None).unwrap();
        let fits = |p: &GpuPlan, count: u32, instances: u32| {
            u64::from(count) * u64::from(instances) <= u64::from(p.work)
        };
        let w = u64::MAX;
        // a counted call of 1024 records: a 5k-index x 1000-instance foliage draw
        let counted = gpu_plan(&s, GPU_COUNTED_MAX, true, 0, w).unwrap();
        assert!(fits(&counted, 5_000, 1_000));
        // an uncounted call of 10k records: a 30k-index x 20-instance draw
        let wide = gpu_plan(&s, 10_000, false, 0, w).unwrap();
        assert!(fits(&wide, 30_000, 20));
        // the largest call: anything up to the floor, nothing past it
        let max = gpu_plan(&s, MAX_COMMANDS, false, 0, w).unwrap();
        assert!(fits(&max, 4096, 4096));
        assert!(!fits(&max, 4096, 4097));
        // a hostile record is still capped
        assert!(!fits(&max, u32::MAX, u32::MAX));
    }

    #[test]
    fn gpu_plans_and_count_words() {
        let s = Signature::new(32, &[raw(ty::DRAW_INDEXED, 0, 0, 0)], None).unwrap();
        let p = gpu_plan(&s, 10, true, 8, 8 + 64 + 20).unwrap();
        assert_eq!((p.n, p.first, p.stride, p.cut), (3, 8, 32, true));
        assert_eq!([p.offset(0), p.offset(2)], [8, 72]);
        assert_eq!(gpu_plan(&s, 10, false, 6, 1 << 20), Err(CpuRoute::Offset));
        assert_eq!(gpu_plan(&s, 0, false, 6, 1 << 20), Err(CpuRoute::Offset));
        assert_eq!(gpu_plan(&s, 0, false, 8, 1 << 20).map(|p| p.n), Ok(0));
        // the last command's arguments past 4 GiB: the CPU route
        let big = 1u64 << 33;
        assert_eq!(
            gpu_plan(&s, 2, false, (1 << 32) - 32, big),
            Err(CpuRoute::Offset)
        );
        assert_eq!(
            gpu_plan(&s, 1, false, (1 << 32) - 32, big).map(|p| p.offset(0)),
            Ok(u32::MAX - 31)
        );
        // counted calls: up to GPU_COUNTED_MAX records on the GPU
        let m = GPU_COUNTED_MAX;
        let w = 1 << 20;
        assert_eq!(gpu_plan(&s, m, true, 0, w).map(|p| p.n), Ok(m));
        assert_eq!(gpu_plan(&s, m + 1, true, 0, w), Err(CpuRoute::ManyRecords));
        assert_eq!(gpu_plan(&s, m + 1, false, 0, w).map(|p| p.n), Ok(m + 1));
        // (the cap applies to the records the buffer holds, not to max)
        assert_eq!(gpu_plan(&s, u32::MAX, true, 0, 32 * 4).map(|p| p.n), Ok(4));
        // work shares: the call's total stays within MAX_WORK
        assert_eq!(gpu_plan(&s, 1, false, 0, w).map(|p| p.work), Ok(u32::MAX));
        assert_eq!(gpu_plan(&s, 4, false, 0, w).map(|p| p.work), Ok(1 << 30));
        // the floor: a large call's share never drops below WORK_FLOOR
        let p = gpu_plan(&s, MAX_COMMANDS, false, 0, u64::MAX).unwrap();
        assert_eq!((p.n, u64::from(p.work)), (MAX_COMMANDS, WORK_FLOOR));
        // count words: inside, outside (dropped), unaligned or far (CPU route)
        assert_eq!(gpu_count(12, 16), Ok(Some(12)));
        assert_eq!(gpu_count(16, 16), Ok(None));
        assert_eq!(gpu_count(u64::MAX - 3, u64::MAX), Ok(None));
        assert_eq!(gpu_count(2, 16), Err(CpuRoute::Offset));
        assert_eq!(gpu_count(1 << 32, big), Err(CpuRoute::Offset));
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        /// Small values most of the time, edge values sometimes.
        fn u32ish(&mut self, small: u64) -> u32 {
            match self.below(8) {
                0 => u32::MAX - self.below(4) as u32,
                1 => 0,
                _ => self.below(small) as u32,
            }
        }
    }

    /// Property: on every signature the GPU route translates, the commands it runs (the
    /// records the plan sends whose position the count gate admits, `index < count` as the
    /// consumer kernels decide it) are exactly the CPU route's records, at the same byte
    /// offsets, all inside the argument buffer and 4-aligned; and the GPU plan refuses only
    /// unaligned offsets and commands past 4 GiB.
    #[test]
    fn gpu_route_runs_the_cpu_routes_records() {
        let mut rng = Rng(0x00f1_d3d1_2c0d_e5e7);
        let kinds = [ty::DRAW, ty::DRAW_INDEXED, ty::DISPATCH];
        let mut runs = 0u64;
        for case in 0..40_000 {
            let t = kinds[rng.below(3) as usize];
            let size = match t {
                ty::DRAW => 16,
                ty::DRAW_INDEXED => 20,
                _ => 12,
            };
            let stride = size + 4 * rng.below(16) as u32;
            let sig = Signature::new(stride, &[raw(t, 0, 0, 0)], None).unwrap();
            assert!(gpu_command(&sig).is_ok());
            let max = rng.u32ish(80);
            let far = rng.below(16) == 0;
            let offset = if far {
                (1u64 << 32) - 4 * rng.below(64)
            } else {
                4 * rng.below(64) + if rng.below(10) == 0 { 2 } else { 0 }
            };
            let width = offset.saturating_add(rng.below(2048)).max(rng.below(64));
            let count = (rng.below(3) != 0).then(|| rng.u32ish(100));
            let (n_cpu, _) = plan(&sig, max, count, offset, width);
            let cpu: Vec<u64> = (0..u64::from(n_cpu))
                .map(|i| offset + i * u64::from(stride))
                .collect();
            let g = match gpu_plan(&sig, max, count.is_some(), offset, width) {
                Ok(g) => g,
                Err(CpuRoute::ManyRecords) => {
                    let (n, _) = plan(&sig, max, None, offset, width);
                    assert!(count.is_some() && n > GPU_COUNTED_MAX, "case {case}");
                    continue;
                }
                Err(e) => {
                    assert_eq!(e, CpuRoute::Offset, "case {case}");
                    let (n, _) = plan(&sig, max, None, offset, width);
                    let last = u64::from(n.saturating_sub(1)) * u64::from(stride) + offset;
                    assert!(
                        offset % 4 != 0 || (n > 0 && last > u64::from(u32::MAX)),
                        "case {case}: refused {offset} n {n}"
                    );
                    continue;
                }
            };
            assert!(g.n <= MAX_COMMANDS && g.n <= max);
            assert!(
                u64::from(g.n) * u64::from(g.work) <= MAX_WORK.max(u64::from(g.n) * WORK_FLOOR),
                "case {case}"
            );
            assert!(
                g.n == 0 || u64::from(g.work) >= WORK_FLOOR,
                "case {case}: a command gets at least the floor"
            );
            let gpu: Vec<u64> = (0..g.n)
                .filter(|&i| count.is_none_or(|c| i < c))
                .map(|i| u64::from(g.offset(i)))
                .collect();
            assert_eq!(
                gpu, cpu,
                "case {case}: sig {stride}/{t} max {max} off {offset} width {width} count {count:?}"
            );
            for o in &gpu {
                assert_eq!(o % 4, 0);
                assert!(
                    o + u64::from(size) <= width,
                    "case {case}: record past the buffer"
                );
            }
            runs += gpu.len() as u64;
        }
        assert!(runs > 100_000, "the cases run commands: {runs}");
    }
}
