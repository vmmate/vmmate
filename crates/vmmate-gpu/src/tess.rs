//! Tessellated draws (protocol 1.20 `Ext::SetTessShaders`; docs/designs/d3d12.md 12.22).
//!
//! A draw with a hull and a domain shader bound runs as: one compute encoder with three
//! dispatches (the vertex shader per input control point, the hull shader's control-point
//! function per output control point, its patch-constant function per patch; vmmate-dxil
//! `msl::tess`), writing the control points, patch constants and Metal's half-precision
//! factors into scratch buffers; then `drawPatches` in the render pass, the domain shader as
//! the post-tessellation vertex function. The render pass ends for the compute encoder and
//! reopens with Load (the executor's compute-in-pass path; hoisting the pre-passes of a pass
//! ahead of it is the follow-up). Scratch buffers are ordinary hazard-tracked shared
//! buffers, so the render encoder waits for the kernels' writes.
//!
//! Isoline draws (DXBC only, `VMMATE_DXBC_NEXT` on, the default; `=0` refuses them;
//! docs/designs/dxbc-refusals.md): Metal has
//! no isoline domain, so after the three dispatches a scan kernel lays the patches' lines out
//! (one threadgroup; patches past the draw's capacity are culled, the kept ones a prefix) and
//! writes indexed indirect arguments, a domain kernel runs the domain shader at every point,
//! and the render pass draws an indexed line strip from those arguments (vmmate-dxbc
//! `msl::tess::Isoline`). Their pre-passes are never hoisted.

use vmmate_dxil::msl::tess::{self as dt, TessShape};
use vmmate_metal::{ComputePipeline, Device};

use crate::shader::{Built, Shader, build};

/// Scratch bytes one tessellated draw may use (control points, patch constants, factors).
pub const MAX_SCRATCH: u64 = 64 << 20;
/// Bytes per chunk of the executor's scratch ring (a draw needing more gets a buffer of
/// its own, still counted against [`CB_BUDGET`]).
pub const RING_CHUNK: usize = 8 << 20;
/// Scratch bytes one command buffer may hold: a tessellated draw past it commits the
/// command buffer first, so scratch in flight stays bounded by the GPU's progress and
/// the ring's chunks come back (an app drawing thousands of patches per frame).
pub const CB_BUDGET: u64 = 256 << 20;
/// Scratch bytes in flight at most (all command buffers): a draw past it waits for the
/// oldest serial the ring's memory waits on, so a GPU behind the app bounds the ring.
pub const IN_FLIGHT_CAP: u64 = 2 * CB_BUDGET;
/// Free ring chunks kept: everything the cap lets be in flight, so a burst of completions
/// is not released and made again (no churn at steady state; at most 528 MiB, held only
/// after an app used that much scratch at once).
pub const RING_FREE: usize = (IN_FLIGHT_CAP / RING_CHUNK as u64) as usize + 2;

/// The compute half of a tessellation pipeline.
pub struct TessPipe {
    pub vs: ComputePipeline,
    pub hs: ComputePipeline,
    pub pc: ComputePipeline,
    pub shape: TessShape,
    /// Vertex kernel buffer slots of the index buffer and of `cpin`.
    pub index_slot: u32,
    pub out_slot: u32,
    /// Isoline draws: the kernels after the three above (the pipeline's vertex function is
    /// the line strip's).
    pub iso: Option<IsoPipe>,
}

/// The isoline half of a [`TessPipe`] (module docs).
pub struct IsoPipe {
    pub scan: ComputePipeline,
    pub ds: ComputePipeline,
    /// Lines per patch and points per line at most (the domain kernel's grid width is their
    /// product), float4 rows per output vertex.
    pub lines: u32,
    pub points: u32,
    pub out_regs: u32,
}

/// Bytes of an isoline draw's output vertices and of its line-strip indices at most: past
/// them the scan culls the remaining patches.
pub const ISO_VERTEX_BYTES: u64 = MAX_SCRATCH / 2;
pub const ISO_INDEX_BYTES: u64 = MAX_SCRATCH / 8;

/// D3D11_PRIMITIVE_TOPOLOGY_n_CONTROL_POINT_PATCHLIST (33..=64): n.
pub fn patch_points(topology: u32) -> Option<u32> {
    (33..=64).contains(&topology).then(|| topology - 32)
}

fn kernel(dev: &Device, b: Built) -> Result<ComputePipeline, String> {
    let (_, f) = b?;
    let p = dev.new_compute_pipeline(&f)?;
    if p.max_threads() < dt::KERNEL_THREADS as usize {
        return Err("tessellation kernel thread group too large".into());
    }
    Ok(p)
}

/// The kernels and the domain shader's function of draws of (`vs`, `hs`, `ds`) with
/// `topology` (a patch list) and the vertex pulling `cfg`.
pub fn build_pipe(
    dev: &Device,
    vs: &Shader,
    hs: &Shader,
    ds: &Shader,
    topology: u32,
    cfg: &dt::ObjectConfig,
) -> Result<(TessPipe, Built), String> {
    if !vs.dxil && !hs.dxil && !ds.dxil {
        return build_pipe_dxbc(dev, vs, hs, ds, topology, cfg);
    }
    let (Some(vo), Some(ho), Some(dop)) = (vs.dxil_options(), hs.dxil_options(), ds.dxil_options())
    else {
        return Err("tessellation stages mix DXIL and DXBC shaders".into());
    };
    let p = |s: &Shader| vmmate_dxil::parse(s.dxbc()).map_err(|e| format!("dxil: {e}"));
    let (v, h, d) = (p(vs)?, p(hs)?, p(ds)?);
    let shape = dt::tess_shape(&v, &h, &d).map_err(|e| format!("tessellation: {e}"))?;
    if patch_points(topology) != Some(shape.input_cps) {
        return Err(format!(
            "topology {topology} does not feed the hull shader's {} control points",
            shape.input_cps
        ));
    }
    let t = |r: Result<vmmate_dxil::msl::Translated, vmmate_dxil::Error>| -> Built {
        let t = r.map_err(|e| format!("translate (tessellation): {e}"))?;
        if crate::shader::profiling() {
            eprintln!("vmmate-gpu: tessellation {} MSL:\n{}", t.entry, t.source);
        }
        build(dev, &t.source, &t.entry)
    };
    let out_slot = dt::vs_out_slot(cfg).map_err(|e| e.to_string())?;
    let vk = kernel(dev, t(dt::translate_vs_kernel(&v, &h, &d, vo, cfg)))?;
    let hk = kernel(dev, t(dt::translate_hs_kernel(&v, &h, &d, ho)))?;
    let pk = kernel(dev, t(dt::translate_pc_kernel(&v, &h, &d, ho)))?;
    let df = t(dt::translate_ds(&v, &h, &d, dop));
    Ok((
        TessPipe {
            vs: vk,
            hs: hk,
            pc: pk,
            shape,
            index_slot: cfg.index_slot,
            out_slot,
            iso: None,
        },
        df,
    ))
}

// the two translators' kernels bind alike
const _: () = {
    use vmmate_dxbc::msl::tess as xt;
    assert!(xt::CPIN_SLOT == dt::CPIN_SLOT && xt::CPOUT_SLOT == dt::CPOUT_SLOT);
    assert!(xt::PC_SLOT == dt::PC_SLOT && xt::FACTOR_SLOT == dt::FACTOR_SLOT);
    assert!(xt::KERNEL_THREADS == dt::KERNEL_THREADS);
};

/// [`build_pipe`] for DXBC (SM5) stages (vmmate-dxbc `msl::tess`, d3d12.md 12.24).
fn build_pipe_dxbc(
    dev: &Device,
    vs: &Shader,
    hs: &Shader,
    ds: &Shader,
    topology: u32,
    cfg: &dt::ObjectConfig,
) -> Result<(TessPipe, Built), String> {
    use vmmate_dxbc::msl::tess as xt;
    let (v, h, d) = (vs.dxbc(), hs.dxbc(), ds.dxbc());
    let i = match xt::tess_info(v, h, d) {
        Ok(i) => i,
        Err(vmmate_dxbc::msl::TranslateError::Unsupported(m))
            if m.contains("isoline") && crate::shader::dxbc_next() =>
        {
            return build_pipe_isoline(dev, (v, h, d), topology, cfg);
        }
        Err(e) => return Err(format!("tessellation: {e}")),
    };
    let shape = dxbc_shape(&i);
    if shape.factor_bytes() != i.factor_bytes() {
        return Err("tessellation factor layout".into());
    }
    if patch_points(topology) != Some(shape.input_cps) {
        return Err(format!(
            "topology {topology} does not feed the hull shader's {} control points",
            shape.input_cps
        ));
    }
    let t = |r: Result<vmmate_dxbc::msl::Translated, vmmate_dxbc::msl::TranslateError>| -> Built {
        dxbc_built(
            dev,
            r.map_err(|e| format!("translate (tessellation): {e}"))?,
        )
    };
    let out_slot = xt::vs_out_slot(cfg).map_err(|e| e.to_string())?;
    let vk = kernel(dev, t(xt::translate_vs_kernel(v, h, d, cfg)))?;
    let hk = kernel(dev, t(xt::translate_hs_kernel(v, h, d)))?;
    let pk = kernel(dev, t(xt::translate_pc_kernel(v, h, d)))?;
    let df = t(xt::translate_ds(v, h, d));
    Ok((
        TessPipe {
            vs: vk,
            hs: hk,
            pc: pk,
            shape,
            index_slot: cfg.index_slot,
            out_slot,
            iso: None,
        },
        df,
    ))
}

/// [`build_pipe_dxbc`] for an isoline hull / domain pair (module docs): the returned
/// function is the line strip's vertex function.
fn build_pipe_isoline(
    dev: &Device,
    (v, h, d): (&[u8], &[u8], &[u8]),
    topology: u32,
    cfg: &dt::ObjectConfig,
) -> Result<(TessPipe, Built), String> {
    use vmmate_dxbc::msl::tess as xt;
    let iso =
        xt::translate_isoline(v, h, d, cfg).map_err(|e| format!("translate (isoline): {e}"))?;
    let shape = dxbc_shape(&iso.info);
    if patch_points(topology) != Some(shape.input_cps) {
        return Err(format!(
            "topology {topology} does not feed the hull shader's {} control points",
            shape.input_cps
        ));
    }
    let out_slot = xt::vs_out_slot(cfg).map_err(|e| e.to_string())?;
    let vk = kernel(dev, dxbc_built(dev, iso.vs))?;
    let hk = kernel(dev, dxbc_built(dev, iso.hs))?;
    let pk = kernel(dev, dxbc_built(dev, iso.pc))?;
    let (_, f) = dxbc_built(dev, iso.scan)?;
    let scan = dev.new_compute_pipeline(&f)?;
    if scan.max_threads() < xt::ISO_SCAN_THREADS as usize {
        return Err("isoline scan kernel thread group too large".into());
    }
    let dk = kernel(dev, dxbc_built(dev, iso.ds))?;
    Ok((
        TessPipe {
            vs: vk,
            hs: hk,
            pc: pk,
            shape,
            index_slot: cfg.index_slot,
            out_slot,
            iso: Some(IsoPipe {
                scan,
                ds: dk,
                lines: iso.lines,
                points: iso.points,
                out_regs: iso.out_regs.max(1),
            }),
        },
        dxbc_built(dev, iso.draw),
    ))
}

fn dxbc_built(dev: &Device, t: vmmate_dxbc::msl::Translated) -> Built {
    if crate::shader::profiling() {
        eprintln!("vmmate-gpu: tessellation {} MSL:\n{}", t.entry, t.source);
    }
    build(dev, &t.source, t.entry)
}

/// The shape of a DXBC draw (D3D11_SB_TESSELLATOR_DOMAIN: 1 isoline, 2 tri, 3 quad).
fn dxbc_shape(i: &vmmate_dxbc::msl::tess::TessInfo) -> TessShape {
    use vmmate_dxil::meta::TessDomain;
    TessShape {
        input_cps: i.input_cps,
        output_cps: i.output_cps,
        vs_regs: i.vs_regs,
        cp_regs: i.cp_regs,
        pc_regs: i.pc_regs,
        domain: match i.domain {
            1 => TessDomain::Isoline,
            3 => TessDomain::Quad,
            _ => TessDomain::Tri,
        },
        partitioning: i.partitioning,
        clockwise: i.clockwise,
        max_factor: i.max_factor,
    }
}

/// Byte sizes of a draw's scratch buffers for `patches` patches (instances included):
/// (cpin, cpout, pc, factors), or None past [`MAX_SCRATCH`].
pub fn scratch_sizes(s: &TessShape, patches: u64) -> Option<[u64; 4]> {
    let v = patches
        .checked_mul(u64::from(s.input_cps))?
        .checked_mul(u64::from(s.vs_regs))?
        .checked_mul(16)?;
    let c = patches
        .checked_mul(u64::from(s.output_cps))?
        .checked_mul(u64::from(s.cp_regs))?
        .checked_mul(16)?;
    let p = patches.checked_mul(u64::from(s.pc_regs))?.checked_mul(16)?;
    // an isoline patch's record: factors, lines and points (vmmate-dxbc ISO_RECORD_BYTES)
    let fb = match s.domain {
        vmmate_dxil::meta::TessDomain::Isoline => vmmate_dxbc::msl::tess::ISO_RECORD_BYTES,
        _ => s.factor_bytes(),
    };
    let f = patches.checked_mul(u64::from(fb))?;
    let total = v.checked_add(c)?.checked_add(p)?.checked_add(f)?;
    (total <= MAX_SCRATCH).then_some([v.max(16), c.max(16), p.max(16), f.max(16)])
}

/// An isoline draw's extra scratch for `patches` patches: byte sizes of the base table
/// (uint2 per patch), the indirect arguments, the output vertices and the indices, and the
/// vertices and indices they hold (the scan kernel's capacity).
pub fn iso_sizes(i: &IsoPipe, patches: u64) -> Option<([u64; 4], [u32; 2])> {
    let row = u64::from(i.out_regs.max(1)) * 16;
    let lines = patches.checked_mul(u64::from(i.lines))?;
    let verts = lines
        .checked_mul(u64::from(i.points))?
        .min(ISO_VERTEX_BYTES / row);
    let indices = lines
        .checked_mul(u64::from(i.points) + 1)?
        .min(ISO_INDEX_BYTES / 4);
    let cap = [u32::try_from(verts).ok()?, u32::try_from(indices).ok()?];
    let base = patches.checked_mul(8)?;
    Some((
        [
            base.max(16),
            32,
            (verts * row).max(16),
            (indices * 4).max(16),
        ],
        cap,
    ))
}

/// A draw's scratch parts in allocation order (`scratch_sizes`, then `iso_sizes` for an
/// isoline draw) and the isoline capacity.
fn parts(s: &TessShape, iso: Option<&IsoPipe>, patches: u64) -> Option<(Vec<u64>, [u32; 2])> {
    let mut v = scratch_sizes(s, patches)?.to_vec();
    let mut cap = [0; 2];
    if let Some(i) = iso {
        let (z, c) = iso_sizes(i, patches)?;
        v.extend(z);
        cap = c;
    }
    Some((v, cap))
}

/// A draw's scratch: (buffer, offset) of each part, from the executor's ring (reused once
/// the serial that encoded the draw completed; the command buffer keeps them alive).
pub struct Scratch {
    pub cpin: (vmmate_metal::Buffer, usize),
    pub cpout: (vmmate_metal::Buffer, usize),
    pub pc: (vmmate_metal::Buffer, usize),
    pub factors: (vmmate_metal::Buffer, usize),
    pub iso: Option<IsoScratch>,
    /// Bytes taken (the parts, aligned).
    pub bytes: u64,
}

/// An isoline draw's extra parts ([`iso_sizes`]).
pub struct IsoScratch {
    pub base: (vmmate_metal::Buffer, usize),
    pub args: (vmmate_metal::Buffer, usize),
    pub verts: (vmmate_metal::Buffer, usize),
    pub indices: (vmmate_metal::Buffer, usize),
    pub cap: [u32; 2],
}

/// Scratch for `patches` patches from `ring` (serials: encoding, completed). One
/// allocation split in parts, so a draw's parts share a chunk.
pub fn scratch(
    dev: &Device,
    ring: &mut crate::ring::Transient,
    (encoding, completed): (u64, u64),
    (s, iso): (&TessShape, Option<&IsoPipe>),
    patches: u64,
) -> Result<Scratch, String> {
    let (sizes, cap) = parts(s, iso, patches).ok_or("tessellated draw too large")?;
    let a = |n: u64| n.next_multiple_of(256);
    let total: u64 = sizes.iter().map(|&n| a(n)).sum();
    let (b, base) = ring.alloc(dev, total as usize, encoding, completed)?;
    let mut at = base;
    let mut part = |n: u64| {
        let p = (b.clone(), at);
        at += a(n) as usize;
        p
    };
    Ok(Scratch {
        cpin: part(sizes[0]),
        cpout: part(sizes[1]),
        pc: part(sizes[2]),
        factors: part(sizes[3]),
        iso: (sizes.len() == 8).then(|| IsoScratch {
            base: part(sizes[4]),
            args: part(sizes[5]),
            verts: part(sizes[6]),
            indices: part(sizes[7]),
            cap,
        }),
        bytes: total,
    })
}

/// Keys of passes the hoisting history keeps (cleared past it).
const HOIST_HISTORY: usize = 1024;

/// Tessellation pre-pass hoisting (design 12.26): whether the open pass may run its
/// pre-passes in the batch's prologue, and which passes had tessellated draws.
#[derive(Default)]
pub(crate) struct Hoist {
    /// Per pass (its attachments' parent textures): whether it had tessellated draws the
    /// last time it ran.
    history: std::collections::HashMap<u64, bool, std::hash::BuildHasherDefault<crate::IdHasher>>,
    /// The open pass's key.
    key: Option<u64>,
    /// The open pass had a tessellated draw.
    pub(crate) seen: bool,
    /// The batch began at the open pass's `BeginPass` (or later, empty) and every render
    /// encoder of the pass opened on an empty executor buffer (rules 1 and 2).
    pub(crate) clean: bool,
    /// A draw of the pass wrote memory (pixel shader UAVs, heap UAV writes, stream output):
    /// a later pre-pass might read it (rule 3).
    pub(crate) wrote: bool,
    /// Prologue compute encoders opened (their `dheap` epochs).
    pub(crate) prologue_encoders: u64,
    /// Buffer and texture slots the last hoisted pre-pass bound in the prologue's open
    /// compute encoder: the next one unbinds those it does not bind itself, so a slot the
    /// app left unbound never reads an earlier draw's resource (a split pre-pass gets a
    /// fresh encoder).
    pub(crate) bound: (u64, u128),
}

impl Hoist {
    /// A pass with key `key` begins: the previous pass's outcome goes into the history;
    /// returns whether this one is predicted to hold tessellated draws.
    pub(crate) fn begin(&mut self, key: u64) -> bool {
        if let Some(k) = self.key.take() {
            if self.history.len() >= HOIST_HISTORY && !self.history.contains_key(&k) {
                self.history.clear();
            }
            self.history.insert(k, self.seen);
        }
        self.key = Some(key);
        self.seen = false;
        self.clean = false;
        self.wrote = false;
        self.history.get(&key).copied().unwrap_or(false)
    }
}

/// The hoisting key of a pass: its attachments' parent textures (FNV-1a over their
/// identities, colour slots in order, then depth).
pub(crate) fn pass_key(pass: &crate::Pass) -> u64 {
    let ids = pass.parents[..pass.count]
        .iter()
        .map(|p| p.as_deref().map_or(0, crate::passes::key))
        .chain(std::iter::once(
            pass.depth_parent.as_deref().map_or(1, crate::passes::key),
        ));
    ids.fold(0xcbf2_9ce4_8422_2325u64, |h, k| {
        (h ^ k as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The set bits of `m` (slot indices).
fn bits64(m: u64) -> impl Iterator<Item = u32> {
    (0..64).filter(move |i| m >> i & 1 != 0)
}

fn bits128(m: u128) -> impl Iterator<Item = u32> {
    (0..128).filter(move |i| m >> i & 1 != 0)
}

/// What the render half of a tessellated draw needs from its pre-pass.
pub struct Prepass {
    pub scratch: Scratch,
    /// The kernels' draw constants (the domain shader reads `prims` for SV_PrimitiveID).
    pub draw: [u8; 172],
    /// Patches over all instances.
    pub patches: u32,
}

impl crate::Executor {
    /// A pass that is not a continuation of the previous one's encoder begins (its
    /// `BeginPass`, after the old encoder ended): when it is predicted to hold tessellated
    /// draws the batch is committed, so the pass starts one; the pass may hoist when the
    /// batch is empty now (design 12.26, rule 1).
    pub(crate) fn tess_pass_begins(&mut self, predicted: bool) {
        let on = self.passopt.hoist && !self.dumping();
        if on && predicted && (self.cb_used || self.batch.prologue.is_some()) {
            self.commit();
            self.stats.tess_hoist_commits += 1;
        }
        self.tess_hoist.clean = on && !self.cb_used && self.batch.prologue.is_none();
    }

    /// Whether the next tessellated draw's pre-pass may go into the batch's prologue
    /// (design 12.26, rules 1-4).
    pub(crate) fn tess_hoistable(&self) -> bool {
        let h = &self.tess_hoist;
        h.clean
            && !h.wrote
            && !self.bind.ps_wrote
            && !self.er1.pending.active()
            && self.bind.so.is_none()
            && !self.dumping()
            && self.lanes_hoist_ok()
            // the batch is empty (it begins after this point), or holds only the pass's
            // open encoder, opened on an empty buffer (`open` clears `clean` otherwise)
            && (!self.cb_used || self.encoder_open())
    }

    /// The compute half of a tessellated draw: ends the open render encoder, runs the vertex,
    /// control-point and patch-constant kernels on a compute encoder (one dispatch each,
    /// ordered by hazard tracking of the scratch buffers). None: nothing to draw (fewer
    /// vertices than one patch, no instances).
    pub(crate) fn tess_prepass(
        &mut self,
        op: u16,
        range: crate::bind::Range,
        instances: (u32, u32),
        t: &TessPipe,
        used_slots: u16,
    ) -> Result<Option<Prepass>, crate::ExecError> {
        use crate::ExecError;
        use crate::bind::{HS_STAGE, Range, StageBinding};
        let s = t.shape;
        let (Range::Vertices { count, .. } | Range::Indexed { count, .. }) = range;
        // D3D: a trailing partial patch is not drawn
        let per = count / s.input_cps.max(1);
        let total = u64::from(per) * u64::from(instances.1);
        if total == 0 {
            return Ok(None);
        }
        let patches = u32::try_from(total).map_err(|_| ExecError::BadValue {
            op,
            what: "tessellated draw size",
        })?;
        let (Some(st), Some((hs, _))) = (self.bind.state.as_ref(), self.bind.tess.clone()) else {
            return Err(ExecError::NoState { op });
        };
        let vs = st.vs.clone();
        let metal = |msg| ExecError::Metal { op, msg };
        // the command buffer's scratch budget: past it, commit first; scratch in flight past
        // IN_FLIGHT_CAP waits for the GPU.
        let need = parts(&s, t.iso.as_ref(), total)
            .ok_or(ExecError::BadValue {
                op,
                what: "tessellated draw size",
            })?
            .0
            .iter()
            .map(|n| n.next_multiple_of(256))
            .sum::<u64>();
        if self.tess_cb.0 == self.encoding_serial()
            && self.tess_cb.1 > 0
            && self.tess_cb.1 + need > CB_BUDGET
        {
            if self.encoder_open() {
                self.note_break(crate::tbdr::BreakCause::Commit);
                self.end_encoder();
            }
            self.commit();
            self.stats.tess_budget_commits += 1;
        }
        // chunks of completed command buffers come back now, not only at the next fence
        self.retire();
        self.tess_ring.collect(self.completed);
        if self.tess_ring.in_flight_bytes() + need > IN_FLIGHT_CAP
            && let Some(oldest) = self.tess_ring.oldest_in_flight()
        {
            // (the wait may commit the batch being encoded: its encoder ends first)
            if self.encoder_open() {
                self.note_break(crate::tbdr::BreakCause::Commit);
                self.end_encoder();
            }
            self.wait_serial(op, oldest)?;
            self.tess_ring.collect(self.completed);
            self.stats.tess_ring_waits += 1;
        }
        // The pre-pass writes memory (heap UAV records of the vertex or hull shader, or UAVs
        // they declare): it must stay in order after the pass's earlier draws, which may
        // read what it writes, and later pre-passes of the pass may read it.
        let heap_writes = (vs.heap_args && vs.heap_uavs) || (hs.heap_args && hs.heap_uavs);
        let writes = heap_writes || !vs.uavs.is_empty() || !hs.uavs.is_empty();
        // Hoisted (design 12.26): the dispatches go into the batch's prologue, which the GPU
        // runs before the batch, and the render encoder stays open. Else the pass splits.
        let hoist = !writes && t.iso.is_none() && self.tess_hoistable();
        // ER2: a hoisted pre-pass runs before the pass's earlier draws, so it must not read
        // what they render into (an attachment or an alias, through a slot or a heap)
        let feedback =
            hoist && self.er2.fixes() && self.prepass_reads_attachment(vs.heap_args, hs.heap_args);
        if feedback {
            self.stats.er2.tess_feedback_splits += 1;
            self.tbdr.note_er2(crate::hazard::Event::TessFeedback);
        }
        let hoist = hoist && !feedback;
        self.tess_hoist.seen = true;
        if writes {
            self.tess_hoist.wrote = true;
        }
        if hoist {
            self.stats.tess_hoisted += 1;
        } else {
            if self.encoder_open() {
                self.note_break(crate::tbdr::BreakCause::Compute);
                self.end_encoder();
            }
            self.stats.tess_splits += 1;
        }
        // (`completed` as `retire` last left it: the event alone may run ahead of earlier
        // prologue buffers)
        let serials = (self.encoding_serial(), self.completed);
        let scratch = scratch(
            &self.device,
            &mut self.tess_ring,
            serials,
            (&s, t.iso.as_ref()),
            total,
        )
        .map_err(metal)?;
        if self.tess_cb.0 != serials.0 {
            self.tess_cb = (serials.0, 0);
        }
        self.tess_cb.1 += scratch.bytes;
        self.stats.tess_scratch_bytes += scratch.bytes;
        self.stats.tess_scratch_made = self.tess_ring.made;
        let (d, vbs, ib) = self.bind.tess_draw(op, range, instances, used_slots, per)?;
        let draw = d.to_bytes();
        // the upload ring's serials for this pre-pass's constants (set before draw's own)
        self.bind.serials = serials;
        let vb = self.bind.stage_bindings(op, &self.device, 0, &vs)?;
        let hb = self.bind.stage_bindings(op, &self.device, HS_STAGE, &hs)?;
        // an isoline draw's domain kernel binds the domain shader's resources
        let db = match (&t.iso, self.bind.tess.clone()) {
            (Some(_), Some((_, ds))) => {
                self.bind
                    .stage_bindings(op, &self.device, crate::bind::DS_STAGE, &ds)?
            }
            _ => Vec::new(),
        };
        // a new compute encoder: its heap hazard sets are declared afresh (`dheap`; the
        // prologue's encoders have epochs of their own, counted down from u64::MAX)
        let epoch = if hoist {
            if !self.batch.prologue.as_ref().is_some_and(|p| p.in_compute()) {
                self.tess_hoist.prologue_encoders += 1;
            }
            u64::MAX - self.tess_hoist.prologue_encoders
        } else {
            self.command_buffer();
            self.compute.all_dirty();
            self.compute.encoders
        };
        let serial = self.encoding_serial();
        // heap ranges (protocol 1.19 / 1.20): the vertex shader's heaps (stage 0) for the
        // vertex kernel, the hull shader's for both hull kernels, at buffer(29)
        let mut heap_stages = Vec::with_capacity(2);
        if vs.heap_args {
            heap_stages.push(0);
        }
        if hs.heap_args {
            heap_stages.push(crate::dheap::HULL_HEAPS);
        }
        let heap_ids = if heap_stages.is_empty() {
            Vec::new()
        } else {
            self.heaps.for_encoder(
                &heap_stages,
                (true, epoch),
                heap_writes,
                serial,
                &mut self.stats.heap_hazard_decls,
            )
        };
        let vs_args = vs.heap_args.then(|| self.heaps.args(0, &self.dummy));
        let hs_args = hs
            .heap_args
            .then(|| self.heaps.args(crate::dheap::HULL_HEAPS, &self.dummy));
        let e = if hoist {
            let (e, fresh) =
                self.batch
                    .prologue_compute(&self.queue, &mut self.copies, self.cb.as_ref());
            // unbind what the previous hoisted pre-pass bound and this one does not
            let prev = if fresh { (0, 0) } else { self.tess_hoist.bound };
            let mut cur = (0u64, 0u128);
            let mut buf = |slot: u32| cur.0 |= 1u64.checked_shl(slot).unwrap_or(0);
            for list in [&vb, &hb] {
                for b in list.iter() {
                    match b {
                        StageBinding::Buffer(slot, ..) | StageBinding::Bytes(slot, _) => buf(*slot),
                        StageBinding::Texture(slot, _) => {
                            cur.1 |= 1u128.checked_shl(*slot).unwrap_or(0);
                        }
                        StageBinding::Sampler(..) => {}
                    }
                }
            }
            for (slot, ..) in &vbs {
                buf(*slot);
            }
            for slot in [
                t.index_slot,
                t.out_slot,
                dt::CPIN_SLOT,
                dt::CPOUT_SLOT,
                dt::PC_SLOT,
            ] {
                buf(slot);
            }
            buf(dt::FACTOR_SLOT);
            buf(vmmate_dxbc::msl::gs::DRAW_SLOT);
            if vs_args.is_some() || hs_args.is_some() {
                buf(vmmate_dxil::msl::HEAP_ARGS_SLOT);
            }
            for slot in bits64(prev.0 & !cur.0) {
                e.unset_buffer(slot);
            }
            for slot in bits128(prev.1 & !cur.1) {
                e.unset_texture(slot);
            }
            self.tess_hoist.bound = cur;
            self.stats.tess_unbinds += u64::from((prev.0 & !cur.0).count_ones())
                + u64::from((prev.1 & !cur.1).count_ones());
            e
        } else {
            let Some(cb) = self.cb.as_mut() else {
                return Err(ExecError::NoPass { op });
            };
            cb.compute()
        };
        if !heap_stages.is_empty() {
            e.use_resources(&heap_ids, heap_writes);
            if vs_args.iter().chain(&hs_args).any(|(_, dummy)| *dummy) {
                e.use_resources(&[self.dummy.raw()], false);
            }
            self.stats.heap_draws += 1;
        }
        let heap_slot = vmmate_dxil::msl::HEAP_ARGS_SLOT;
        let bind = |e: &mut vmmate_metal::ComputeEncoder, list: &[StageBinding]| {
            for b in list {
                match b {
                    StageBinding::Buffer(slot, buf, off) => e.set_buffer(*slot, buf, *off)?,
                    StageBinding::Bytes(slot, data) => e.set_bytes(*slot, data)?,
                    StageBinding::Texture(slot, tex) => e.set_texture(*slot, tex),
                    StageBinding::Sampler(slot, sm) => e.set_sampler(*slot, sm),
                }
            }
            Ok::<(), String>(())
        };
        let groups = |threads: u64| -> Result<(u32, u32, u32), ExecError> {
            let g = threads.div_ceil(u64::from(dt::KERNEL_THREADS));
            Ok((
                u32::try_from(g).map_err(|_| ExecError::BadValue {
                    op,
                    what: "tessellated draw size",
                })?,
                1,
                1,
            ))
        };
        let tg = (dt::KERNEL_THREADS, 1, 1);
        let draw_slot = vmmate_dxbc::msl::gs::DRAW_SLOT;
        // 1. the vertex shader per input control point
        e.set_pipeline(&t.vs);
        bind(e, &vb).map_err(metal)?;
        if let Some((args, _)) = &vs_args {
            e.set_bytes(heap_slot, args).map_err(metal)?;
        }
        for (slot, b, off) in &vbs {
            e.set_buffer(*slot, b, *off).map_err(metal)?;
        }
        match &ib {
            Some(b) => e.set_buffer(t.index_slot, b, 0).map_err(metal)?,
            None => e.set_buffer(t.index_slot, &self.dummy, 0).map_err(metal)?,
        }
        e.set_buffer(t.out_slot, &scratch.cpin.0, scratch.cpin.1)
            .map_err(metal)?;
        e.set_bytes(draw_slot, &draw).map_err(metal)?;
        e.dispatch(groups(total * u64::from(s.input_cps))?, tg);
        // 2. the control-point function per output control point
        e.set_pipeline(&t.hs);
        bind(e, &hb).map_err(metal)?;
        // (kept for step 3: the patch-constant function reads the same heaps)
        if let Some((args, _)) = &hs_args {
            e.set_bytes(heap_slot, args).map_err(metal)?;
        }
        e.set_buffer(dt::CPIN_SLOT, &scratch.cpin.0, scratch.cpin.1)
            .map_err(metal)?;
        e.set_buffer(dt::CPOUT_SLOT, &scratch.cpout.0, scratch.cpout.1)
            .map_err(metal)?;
        e.set_bytes(draw_slot, &draw).map_err(metal)?;
        e.dispatch(groups(total * u64::from(s.output_cps))?, tg);
        // 3. the patch-constant function per patch
        e.set_pipeline(&t.pc);
        e.set_buffer(dt::PC_SLOT, &scratch.pc.0, scratch.pc.1)
            .map_err(metal)?;
        e.set_buffer(dt::FACTOR_SLOT, &scratch.factors.0, scratch.factors.1)
            .map_err(metal)?;
        e.dispatch(groups(total)?, tg);
        // 4. isolines: the scan (one threadgroup), then the domain shader at each point slot
        // of each patch; the render half draws from their buffers
        if let (Some(iso), Some(sc)) = (&t.iso, &scratch.iso) {
            use vmmate_dxbc::msl::tess as xt;
            let cap: Vec<u8> = sc.cap.iter().flat_map(|c| c.to_le_bytes()).collect();
            e.set_pipeline(&iso.scan);
            e.set_buffer(xt::ISO_BASE_SLOT, &sc.base.0, sc.base.1)
                .map_err(metal)?;
            e.set_buffer(xt::ISO_ARGS_SLOT, &sc.args.0, sc.args.1)
                .map_err(metal)?;
            e.set_bytes(xt::ISO_CAP_SLOT, &cap).map_err(metal)?;
            e.dispatch((1, 1, 1), (xt::ISO_SCAN_THREADS, 1, 1));
            e.set_pipeline(&iso.ds);
            bind(e, &db).map_err(metal)?;
            for (slot, (b, off)) in [
                (dt::CPOUT_SLOT, &scratch.cpout),
                (dt::PC_SLOT, &scratch.pc),
                (dt::FACTOR_SLOT, &scratch.factors),
                (xt::ISO_BASE_SLOT, &sc.base),
                (xt::ISO_OUT_SLOT, &sc.verts),
                (xt::ISO_INDEX_SLOT, &sc.indices),
            ] {
                e.set_buffer(slot, b, *off).map_err(metal)?;
            }
            e.set_bytes(draw_slot, &draw).map_err(metal)?;
            let (gx, ..) = groups(u64::from(iso.lines) * u64::from(iso.points))?;
            e.dispatch((gx, patches, 1), tg);
            self.stats.tess_isolines += 1;
            crate::shader::DXBC_NEXT_ROUTE.bump(vmmate_gpucmd::dxbcnext::ISOLINE_DRAWS);
        }
        // the compute state's own bindings are gone (a split's encoder was the executor's)
        if !hoist {
            self.compute.all_dirty();
        }
        self.stats.tess_prepasses += 1;
        Ok(Some(Prepass {
            scratch,
            draw,
            patches,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_dxil::meta::TessDomain;

    fn shape() -> TessShape {
        TessShape {
            input_cps: 3,
            output_cps: 3,
            vs_regs: 2,
            cp_regs: 2,
            pc_regs: 5,
            domain: TessDomain::Tri,
            partitioning: 1,
            clockwise: true,
            max_factor: 64.0,
        }
    }

    #[test]
    fn scratch_is_bounded_by_app_counts() {
        let s = shape();
        assert_eq!(scratch_sizes(&s, 2), Some([192, 192, 160, 16]));
        assert_eq!(scratch_sizes(&s, 0), Some([16, 16, 16, 16]));
        assert_eq!(scratch_sizes(&s, u64::from(u32::MAX) * 64), None);
        assert_eq!(scratch_sizes(&s, u64::MAX), None);
    }

    #[test]
    fn patch_lists_name_their_control_points() {
        assert_eq!(patch_points(33), Some(1));
        assert_eq!(patch_points(64), Some(32));
        assert_eq!(patch_points(4), None);
        assert_eq!(patch_points(65), None);
    }
}
