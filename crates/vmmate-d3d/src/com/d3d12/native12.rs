//! Native D3D12 lists, the COM side (docs/designs/d3d12-mtl4.md §5.3): each
//! recorded `Cmd` as the classification sees it (`crate::d12native::Op`), and the serialiser
//! that writes a list as Cmd12 records into its command allocator's arena at Close
//! (`crate::d12lists::close`). The executor objects a list names exist before its
//! `ListClosed`: pipeline states (`Pso12`) and root signatures (`RootSig12`) at first native
//! use, buffers addressed by VA (`Va12`, `ResInner::gpu_buffer`), heap mirrors and views.
//! A query heap's executor id is the executor buffer that holds its results (8 bytes per query):
//! a GPU-mode timestamp heap's own, which the replay writes as well, or an occlusion heap's made
//! at first native use. Queries, predication and suspending or resuming passes are written
//! faithfully but keep their lists on the replay until the executor advertises them
//! (`crate::d12native::Caps`, S5); ExecuteIndirect falls back until S5.

use std::result::Result;
use vmmate_gpucmd::cmd12::{self, Barrier, Barrier12, Bind, Cmd12, Rect, TexLoc, VbView, Viewport};
use vmmate_gpucmd::wire::List;

use super::list::{Bar, Bar12, Cmd, Loc};
use super::*;
use crate::d12arena::ListWriter;
use crate::d12native::{Caps, Cause, Mem, Op};

/// The device's recorder for `crate::d12lists`, through `rec` (lock counting, deferred waits).
pub(super) struct GpuRec<'a>(pub(super) &'a Gpu);

impl crate::d12lists::Rec for GpuRec<'_> {
    fn with<R>(&self, f: impl FnOnce(&mut crate::recorder::Recorder) -> R) -> Option<R> {
        rec(self.0, f)
    }
}

/// A recorded command as the classification sees it.
pub(super) fn op(c: &Cmd) -> Op<'_, Cmd> {
    let mem = super::parallel::mem;
    let loc = |l: &Loc| match l {
        Loc::Sub(r, _) | Loc::Placed(r, _) => mem(r),
    };
    match c {
        Cmd::Predicate(..) => Op::Predicate,
        Cmd::SoSet(..) | Cmd::SoQuery(..) | Cmd::SoResolve { .. } => {
            Op::Fallback(Cause::StreamOutput)
        }
        Cmd::Upscale(..) => Op::Fallback(Cause::Upscale),
        Cmd::Timestamp(h, _) if h.gpu.is_none() => Op::Fallback(Cause::CpuTimestamp),
        Cmd::ResolveTimestamps { heap, fill, .. } if heap.gpu.is_none() || fill.is_some() => {
            Op::Fallback(Cause::CpuTimestamp)
        }
        Cmd::Timestamp(..) | Cmd::OcclusionBegin(..) | Cmd::OcclusionEnd(..) => {
            Op::Query { dst: Mem::Gpu }
        }
        Cmd::ResolveTimestamps { dst, .. } | Cmd::ResolveOcclusion { dst, .. } => {
            Op::Query { dst: mem(dst) }
        }
        Cmd::Indirect { .. } => Op::Indirect { gpu: false },
        Cmd::CopyBuffer { dst, src, .. }
        | Cmd::CopyResource(dst, src)
        | Cmd::Resolve(dst, _, src, ..) => Op::Copy {
            dst: mem(dst),
            src: mem(src),
        },
        Cmd::CopyTexture { dst, src, .. } => Op::Copy {
            dst: loc(dst),
            src: loc(src),
        },
        Cmd::Pso(Some(p)) => Op::Pso {
            root_binding: p.dxil,
        },
        Cmd::Heaps(r, s) if [r, s].into_iter().flatten().any(|h| !h.mirrorable) => {
            Op::Fallback(Cause::UnmirroredHeap)
        }
        Cmd::PassBegin(flags) => Op::Pass { flags: *flags },
        Cmd::Bundle(b) => Op::Bundle(b.as_slice()),
        Cmd::ClearRtvRects(..) | Cmd::ClearDsvRects(..) => Op::Fallback(Cause::ClearRects),
        _ => Op::Other,
    }
}

/// Whether a list of type `ty` may go native on an executor that runs `caps` (Err: the first
/// cause).
pub(super) fn classify(ty: D3D12_COMMAND_LIST_TYPE, cmds: &[Cmd], caps: Caps) -> Result<(), Cause> {
    crate::d12native::classify(ty.0, cmds, caps, op)
}

/// The buffer at GPU virtual address `va` gets its executor buffer (and with it its `Va12`)
/// before the list that reads it closes (an unknown address binds the executor's dummy, L4).
fn force_va(core: &Core, va: u64) {
    if va != 0
        && let Some((r, _)) = core.resolve_va(va)
    {
        r.gpu_buffer(core);
    }
}

/// A pipeline state's executor id: `Ext::Pso12` (after its root signature's) at first native
/// use.
fn pso_id(core: &Core, p: &PsoInner) -> Result<u32, Cause> {
    nonzero(*p.id12.get_or_init(|| {
        let Ok(root_sig) = p.sig12.as_deref().map_or(Ok(0), |s| root_sig_id(core, s)) else {
            return 0;
        };
        let mut d = p.desc12;
        d.root_sig = root_sig;
        d.kind = if p.compute {
            1
        } else if p.mesh {
            2
        } else {
            0
        };
        let ps = id_of!(PixelShader, p.ps.as_ref());
        d.shaders = if p.mesh {
            let amp = id_of!(GeometryShader, p.amp.as_ref());
            [0, 0, 0, 0, ps, 0, amp, id_of!(VertexShader, p.vs.as_ref())]
        } else {
            [
                id_of!(VertexShader, p.vs.as_ref()),
                id_of!(HullShader, p.hs.as_ref()),
                id_of!(DomainShader, p.ds.as_ref()),
                id_of!(GeometryShader, p.gs.as_ref()),
                ps,
                id_of!(ComputeShader, p.cs.as_ref()),
                0,
                0,
            ]
        };
        d.input_layout = id_of!(InputLayout, p.il.as_ref());
        d.blend = id_of!(BlendState, p.blend.as_ref());
        d.raster = id_of!(RasterizerState, p.raster.as_ref());
        d.depth = id_of!(DepthStencilState, p.depth.as_ref());
        d.flags = u32::from(p.depth_bounds);
        rec(&core.gpu, |r| {
            let id = r.mint12();
            let word = p
                .word12
                .get_or_init(|| core.native12.pso_word(id))
                .as_ref()
                .map_or(0, |w| w.addr());
            if word != 0 && r.pso12(id, word, d) {
                id
            } else {
                0
            }
        })
        .unwrap_or(0)
    }))
}

/// The pipelines `cmds` (and their bundles) bind, each once with its state word (each has an
/// executor id once [`serialise`] passed).
pub(super) fn psos12(cmds: &[Cmd]) -> crate::d12lists::Psos12 {
    fn walk(cmds: &[Cmd], out: &mut crate::d12lists::Psos12) {
        for c in cmds {
            match c {
                Cmd::Bundle(b) => walk(b.as_slice(), out),
                Cmd::Pso(Some(p)) => {
                    if let (Some(&id), Some(Some(w))) = (p.id12.get(), p.word12.get())
                        && id != 0
                        && !out.iter().any(|(i, _)| *i == id)
                    {
                        out.push((id, w.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(cmds, &mut out);
    out
}

/// A root signature's executor id: `Ext::RootSig12` of its pack at first native use (0 when it
/// does not pack: the lists that set it fall back).
fn root_sig_id(core: &Core, s: &RootSigInner) -> Result<u32, Cause> {
    nonzero(*s.id12.get_or_init(|| {
        let Some(p) = vmmate_d3d12::rootpack::RootPack::new(&s.model) else {
            return 0;
        };
        let Some((params, ranges, samplers)) = crate::d12lists::root_sig_records(&p) else {
            return 0;
        };
        rec(&core.gpu, |r| {
            let id = r.mint12();
            if r.root_sig12(id, p.flags, p.size, &params, &ranges, &samplers) {
                id
            } else {
                0
            }
        })
        .unwrap_or(0)
    }))
}

fn nonzero(id: u32) -> Result<u32, Cause> {
    (id != 0).then_some(id).ok_or(Cause::MissingId)
}

/// The executor id of a resource (a buffer's GPU buffer is created here if it was not yet).
fn res_id(core: &Core, r: &ResInner) -> Result<u32, Cause> {
    let d11: Option<ID3D11Resource> = if r.is_buffer() {
        r.gpu_buffer(core).and_then(|b| b.cast().ok())
    } else {
        r.d11.lock().ok().and_then(|g| g.clone())
    };
    nonzero(d11.map_or(0, |d| crate::com::resource_id(&d)))
}

fn opt_res_id(core: &Core, r: Option<&Arc<ResInner>>) -> Result<u32, Cause> {
    r.map_or(Ok(0), |r| res_id(core, r))
}

/// A query heap's executor id: the executor buffer holding its results, 8 bytes per query (a
/// GPU-mode timestamp heap's own; an occlusion heap's made at first native use). A timestamp
/// heap without one is written on the CPU.
fn query_heap_id(core: &Arc<Core>, h: &QueryHeapInner) -> Result<u32, Cause> {
    if let Some((_, id)) = &h.gpu {
        return nonzero(*id);
    }
    if h.ty != D3D12_QUERY_HEAP_TYPE_OCCLUSION {
        return Err(Cause::CpuTimestamp);
    }
    let b = h
        .buf12
        .get_or_init(|| ResInner::hidden_buffer(core, h.values.len() as u64 * 8));
    nonzero(b.as_ref().map_or(0, |(_, id)| *id))
}

/// D3D12_QUERY_TYPE of an occlusion query.
fn occlusion_kind(binary: bool) -> u32 {
    if binary {
        D3D12_QUERY_TYPE_BINARY_OCCLUSION.0 as u32
    } else {
        D3D12_QUERY_TYPE_OCCLUSION.0 as u32
    }
}

fn view_id(v: &ID3D11View) -> Result<u32, Cause> {
    nonzero(crate::com::view_id(v))
}

fn heap_id(core: &Core, h: Option<&Arc<HeapInner>>) -> Result<u32, Cause> {
    match h {
        None => Ok(0),
        Some(h) => h
            .mirror(core)
            .map(|(id, _)| id)
            .ok_or(Cause::UnmirroredHeap),
    }
}

fn bind(compute: bool) -> Bind {
    if compute {
        Bind::Compute
    } else {
        Bind::Graphics
    }
}

fn tex_loc(core: &Core, l: &Loc) -> Result<TexLoc, Cause> {
    Ok(match l {
        Loc::Sub(r, sub) => TexLoc {
            resource: res_id(core, r)?,
            kind: 0,
            subresource: *sub,
            offset: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            row_pitch: 0,
        },
        Loc::Placed(r, f) => TexLoc {
            resource: res_id(core, r)?,
            kind: 1,
            subresource: 0,
            offset: f.Offset,
            format: f.Footprint.Format.0 as u32,
            width: f.Footprint.Width,
            height: f.Footprint.Height,
            depth: f.Footprint.Depth,
            row_pitch: f.Footprint.RowPitch,
        },
    })
}

/// Barriers per record (enhanced ones are 76 bytes, so a run stays well inside a page).
const BARRIER_RUN: usize = 256;

/// Writes list `cmds` as Cmd12 records (Err: the list falls back, for that reason).
pub(super) fn serialise(
    core: &Arc<Core>,
    cmds: &[Cmd],
    w: &mut ListWriter<'_>,
) -> Result<(), Cause> {
    cmds.iter().try_for_each(|c| record(core, c, w))
}

fn record(core: &Arc<Core>, c: &Cmd, w: &mut ListWriter<'_>) -> Result<(), Cause> {
    let one = match c {
        Cmd::Bundle(b) => return serialise(core, b, w),
        Cmd::Pso(p) => Cmd12::SetPso {
            pso: p.as_deref().map_or(Ok(0), |p| pso_id(core, p))?,
        },
        Cmd::RootSig { compute, sig } => Cmd12::SetRootSig {
            bind: bind(*compute),
            sig: sig.as_deref().map_or(Ok(0), |s| root_sig_id(core, s))?,
        },
        Cmd::Heaps(r, s) => Cmd12::SetHeaps {
            res: heap_id(core, r.as_ref())?,
            smp: heap_id(core, s.as_ref())?,
        },
        Cmd::Table {
            compute,
            param,
            handle,
        } => {
            let (heap, i) = super::heap_at(*handle).ok_or(Cause::UnmirroredHeap)?;
            Cmd12::RootTable {
                bind: bind(*compute),
                param: *param,
                heap: heap_id(core, Some(&heap))?,
                index: u32::try_from(i).map_err(|_| Cause::Invalid)?,
            }
        }
        Cmd::Consts {
            compute,
            param,
            offset,
            values,
        } => Cmd12::RootConsts {
            bind: bind(*compute),
            param: *param,
            first: *offset,
            values: List::Slice(values),
        },
        Cmd::RootView { compute, param, va } => {
            force_va(core, *va);
            Cmd12::RootView {
                bind: bind(*compute),
                param: *param,
                va: *va,
            }
        }
        Cmd::Topology(t) => Cmd12::Topology(t.0 as u32),
        Cmd::Viewports(v) => {
            let v: Vec<Viewport> = v
                .iter()
                .map(|v| Viewport {
                    x: v.TopLeftX,
                    y: v.TopLeftY,
                    width: v.Width,
                    height: v.Height,
                    min_depth: v.MinDepth,
                    max_depth: v.MaxDepth,
                })
                .collect();
            return w.push(&Cmd12::Viewports(List::Slice(&v)));
        }
        Cmd::Scissors(r) => {
            let r: Vec<Rect> = r
                .iter()
                .map(|r| Rect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                })
                .collect();
            return w.push(&Cmd12::Scissors(List::Slice(&r)));
        }
        Cmd::BlendFactor(f) => Cmd12::BlendFactor(*f),
        Cmd::StencilRef(s) => Cmd12::StencilRef(*s),
        Cmd::DepthBounds(min, max) => Cmd12::DepthBounds {
            min: *min,
            max: *max,
        },
        Cmd::VertexBuffers { start, views } => {
            for v in views {
                force_va(core, v.BufferLocation);
            }
            let v: Vec<VbView> = views
                .iter()
                .map(|v| VbView {
                    va: v.BufferLocation,
                    size: v.SizeInBytes,
                    stride: v.StrideInBytes,
                })
                .collect();
            return w.push(&Cmd12::VertexBuffers {
                first: *start,
                views: List::Slice(&v),
            });
        }
        Cmd::IndexBuffer(v) => {
            force_va(core, v.map_or(0, |v| v.BufferLocation));
            Cmd12::IndexBuffer {
                va: v.map_or(0, |v| v.BufferLocation),
                size: v.map_or(0, |v| v.SizeInBytes),
                format: v.map_or(0, |v| v.Format.0 as u32),
            }
        }
        Cmd::Targets(rtvs, dsv) => {
            let ids = rtvs
                .iter()
                .map(|v| v.as_ref().map_or(Ok(0), |v| view_id(v)))
                .collect::<Result<Vec<u32>, Cause>>()?;
            return w.push(&Cmd12::Targets {
                rtvs: List::Slice(&ids),
                dsv: dsv.as_ref().map_or(Ok(0), |v| view_id(v))?,
                flags: 0,
            });
        }
        Cmd::ClearRtv(v, color) => Cmd12::ClearRtv {
            view: view_id(v)?,
            color: *color,
            rects: List::Slice(&[]),
        },
        Cmd::ClearRtvRects(..) | Cmd::ClearDsvRects(..) => return Err(Cause::ClearRects),
        Cmd::ClearDsv(v, flags, depth, stencil) => Cmd12::ClearDsv {
            view: view_id(v)?,
            flags: *flags,
            depth: *depth,
            stencil: u32::from(*stencil),
            rects: List::Slice(&[]),
        },
        Cmd::ClearUavFloat(v, f) => Cmd12::ClearUav {
            view: view_id(v)?,
            uint: false,
            values: f.map(f32::to_bits),
            rects: List::Slice(&[]),
        },
        Cmd::ClearUavUint(v, u) => Cmd12::ClearUav {
            view: view_id(v)?,
            uint: true,
            values: *u,
            rects: List::Slice(&[]),
        },
        Cmd::Draw(v, i, sv, si) => Cmd12::Draw {
            vertices: *v,
            instances: *i,
            first_vertex: *sv,
            first_instance: *si,
        },
        Cmd::DrawIndexed(n, i, si, bv, sinst) => Cmd12::DrawIndexed {
            indices: *n,
            instances: *i,
            first_index: *si,
            base_vertex: *bv,
            first_instance: *sinst,
        },
        Cmd::Dispatch(x, y, z) => Cmd12::Dispatch {
            x: *x,
            y: *y,
            z: *z,
        },
        Cmd::DispatchMesh(x, y, z) => Cmd12::DispatchMesh {
            x: *x,
            y: *y,
            z: *z,
        },
        Cmd::CopyBuffer {
            dst,
            dst_off,
            src,
            src_off,
            n,
        } => Cmd12::CopyBuffer {
            dst: res_id(core, dst)?,
            dst_offset: *dst_off,
            src: res_id(core, src)?,
            src_offset: *src_off,
            size: *n,
        },
        Cmd::CopyTexture { dst, at, src, sbox } => Cmd12::CopyTexture {
            dst: tex_loc(core, dst)?,
            at: *at,
            src: tex_loc(core, src)?,
            src_box: sbox.map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]),
        },
        Cmd::CopyResource(d, s) => Cmd12::CopyResource {
            dst: res_id(core, d)?,
            src: res_id(core, s)?,
        },
        Cmd::Resolve(d, dsub, s, ssub, f) => Cmd12::Resolve {
            dst: res_id(core, d)?,
            dst_sub: *dsub,
            src: res_id(core, s)?,
            src_sub: *ssub,
            format: f.0 as u32,
        },
        Cmd::Discard(r) => Cmd12::DiscardResource {
            resource: res_id(core, r)?,
            first: 0,
            count: cmd12::ALL,
        },
        Cmd::DiscardView(v) => Cmd12::DiscardView { view: view_id(v)? },
        Cmd::Barriers(bs) => {
            let v = bs
                .iter()
                .map(|b| {
                    Ok(Barrier {
                        resource: opt_res_id(core, b.res.as_ref())?,
                        after_resource: opt_res_id(core, b.after.as_ref())?,
                        ..b.b
                    })
                })
                .collect::<Result<Vec<Barrier>, Cause>>()?;
            return v
                .chunks(BARRIER_RUN)
                .try_for_each(|run| w.push(&Cmd12::Barriers(List::Slice(run))));
        }
        Cmd::Barriers12(bs) => {
            let v = bs
                .iter()
                .map(|b| {
                    Ok(Barrier12 {
                        resource: opt_res_id(core, b.res.as_ref())?,
                        ..b.b
                    })
                })
                .collect::<Result<Vec<Barrier12>, Cause>>()?;
            return v
                .chunks(BARRIER_RUN)
                .try_for_each(|run| w.push(&Cmd12::Barriers12(List::Slice(run))));
        }
        Cmd::PassBegin(flags) => Cmd12::BeginPass { flags: *flags },
        Cmd::PassEnd => Cmd12::EndPass,
        Cmd::Indirect { .. } => return Err(Cause::CpuIndirect),
        Cmd::Predicate(p, op) => crate::d12lists::predicate12(
            p.as_ref()
                .map(|(r, off)| Ok((res_id(core, r)?, *off)))
                .transpose()?,
            op.0,
        ),
        Cmd::Upscale(..) => return Err(Cause::Upscale),
        Cmd::SoSet(..) | Cmd::SoQuery(..) | Cmd::SoResolve { .. } => {
            return Err(Cause::StreamOutput);
        }
        Cmd::Timestamp(h, i) => Cmd12::EndQuery {
            heap: query_heap_id(core, h)?,
            kind: cmd12::QUERY_TIMESTAMP,
            index: *i,
        },
        Cmd::OcclusionBegin(h, i, binary) => Cmd12::BeginQuery {
            heap: query_heap_id(core, h)?,
            kind: occlusion_kind(*binary),
            index: *i,
        },
        Cmd::OcclusionEnd(h, i, binary) => Cmd12::EndQuery {
            heap: query_heap_id(core, h)?,
            kind: occlusion_kind(*binary),
            index: *i,
        },
        Cmd::ResolveOcclusion {
            heap,
            start,
            n,
            dst,
            off,
            binary,
            ..
        } => Cmd12::ResolveQuery {
            heap: query_heap_id(core, heap)?,
            kind: occlusion_kind(*binary),
            first: *start,
            count: *n,
            dst: res_id(core, dst)?,
            dst_offset: *off,
        },
        Cmd::ResolveTimestamps { fill: Some(_), .. } => return Err(Cause::CpuTimestamp),
        Cmd::ResolveTimestamps {
            heap,
            start,
            n,
            dst,
            off,
            fill: None,
        } => Cmd12::ResolveQuery {
            heap: query_heap_id(core, heap)?,
            kind: cmd12::QUERY_TIMESTAMP,
            first: *start,
            count: *n,
            dst: res_id(core, dst)?,
            dst_offset: *off,
        },
    };
    w.push(&one)
}

/// The resource behind a barrier's `pResource` (ours; another implementation's is none).
fn barrier_res(r: &Option<ID3D12Resource>) -> Option<Arc<ResInner>> {
    r.as_ref()
        .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
        .map(|r| r.inner.clone())
}

/// A recorded legacy barrier with its resources (their ids are filled in at serialisation);
/// None for an unknown type.
pub(super) fn bar(b: &D3D12_RESOURCE_BARRIER) -> Option<Bar> {
    let mut out = Bar {
        b: Barrier {
            kind: u32::try_from(b.Type.0).ok()?,
            flags: b.Flags.0 as u32 & 3,
            resource: 0,
            after_resource: 0,
            subresource: 0,
            before: 0,
            after: 0,
        },
        res: None,
        after: None,
    };
    // SAFETY: the union member read is the one `Type` selects.
    unsafe {
        match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                let t = &b.Anonymous.Transition;
                out.res = barrier_res(&t.pResource);
                out.b.subresource = t.Subresource;
                out.b.before = t.StateBefore.0 as u32;
                out.b.after = t.StateAfter.0 as u32;
            }
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {
                let a = &b.Anonymous.Aliasing;
                out.res = barrier_res(&a.pResourceBefore);
                out.after = barrier_res(&a.pResourceAfter);
            }
            D3D12_RESOURCE_BARRIER_TYPE_UAV => out.res = barrier_res(&b.Anonymous.UAV.pResource),
            _ => return None,
        }
    }
    Some(out)
}

const NO_BARRIER12: Barrier12 = Barrier12 {
    kind: 0,
    sync_before: 0,
    sync_after: 0,
    access_before: 0,
    access_after: 0,
    layout_before: 0,
    layout_after: 0,
    resource: 0,
    subresources: [0; 6],
    flags: 0,
    offset: 0,
    size: 0,
};

/// One enhanced barrier group's barriers, appended to `out` (an unknown type adds none).
pub(super) fn bars12(g: &D3D12_BARRIER_GROUP, out: &mut Vec<Bar12>) {
    let n = g.NumBarriers.min(65536) as usize;
    // SAFETY: the union member read is the one `Type` selects, each pointing at `NumBarriers`
    // barriers per the API (checked non-null).
    unsafe {
        match g.Type {
            D3D12_BARRIER_TYPE_GLOBAL if !g.Anonymous.pGlobalBarriers.is_null() => {
                for b in std::slice::from_raw_parts(g.Anonymous.pGlobalBarriers, n) {
                    out.push(Bar12 {
                        b: Barrier12 {
                            kind: cmd12::barrier12::GLOBAL,
                            sync_before: b.SyncBefore.0 as u32,
                            sync_after: b.SyncAfter.0 as u32,
                            access_before: b.AccessBefore.0 as u32,
                            access_after: b.AccessAfter.0 as u32,
                            ..NO_BARRIER12
                        },
                        res: None,
                    });
                }
            }
            D3D12_BARRIER_TYPE_TEXTURE if !g.Anonymous.pTextureBarriers.is_null() => {
                for b in std::slice::from_raw_parts(g.Anonymous.pTextureBarriers, n) {
                    let s = &b.Subresources;
                    out.push(Bar12 {
                        b: Barrier12 {
                            kind: cmd12::barrier12::TEXTURE,
                            sync_before: b.SyncBefore.0 as u32,
                            sync_after: b.SyncAfter.0 as u32,
                            access_before: b.AccessBefore.0 as u32,
                            access_after: b.AccessAfter.0 as u32,
                            layout_before: b.LayoutBefore.0 as u32,
                            layout_after: b.LayoutAfter.0 as u32,
                            subresources: [
                                s.IndexOrFirstMipLevel,
                                s.NumMipLevels,
                                s.FirstArraySlice,
                                s.NumArraySlices,
                                s.FirstPlane,
                                s.NumPlanes,
                            ],
                            flags: b.Flags.0 as u32,
                            ..NO_BARRIER12
                        },
                        res: barrier_res(&b.pResource),
                    });
                }
            }
            D3D12_BARRIER_TYPE_BUFFER if !g.Anonymous.pBufferBarriers.is_null() => {
                for b in std::slice::from_raw_parts(g.Anonymous.pBufferBarriers, n) {
                    out.push(Bar12 {
                        b: Barrier12 {
                            kind: cmd12::barrier12::BUFFER,
                            sync_before: b.SyncBefore.0 as u32,
                            sync_after: b.SyncAfter.0 as u32,
                            access_before: b.AccessBefore.0 as u32,
                            access_after: b.AccessAfter.0 as u32,
                            offset: b.Offset,
                            size: b.Size,
                            ..NO_BARRIER12
                        },
                        res: barrier_res(&b.pResource),
                    });
                }
            }
            _ => {}
        }
    }
}
