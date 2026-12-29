//! The guest side of the context methods: each handler reads its arguments (validate), runs the
//! [imm] method under the device lock and writes its outputs. [handler] maps a contract method id
//! to its handler by (interface, name), so the W0 table's numbering is never hard-coded here.
//!
//! One handler serves both kinds of context. Setters, draws and clears go through [rec]: run at once
//! on the immediate context, recorded with their copied arguments on a deferred one
//! ([super::deferred]); getters go through [get], answered from the recorder and holds or from the
//! deferred context's snapshot.

use std::sync::OnceLock;

use vmmate_d3d_w64abi::{NdllCallV2, Ret, methods::METHODS};
use vmmate_gpucmd::cmd::{self as gc, ShaderStage, limits};

use super::State;
use super::call::{Cx, Site, Stop, finish};
use super::deferred::Snapshot;
use super::hold::{self, stage_slot};
use super::imm::Imm;
use super::world::World;
use crate::fpcr::Fpcr;
use crate::guest::{Arena, Guest, Host};
use crate::layout32::{self as l32, Box3, Rect, Viewport};
use crate::objects::Obj;
use crate::table::{Handle, Kind};

pub type Handler<G> = fn(&Cx<'_, G>) -> Result<u32, Stop>;

const E_INVALIDARG: u32 = 0x8007_0057;
const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887a_0005;
const DXGI_ERROR_INVALID_CALL: u32 = 0x887a_0001;
const E_POINTER: u32 = 0x8000_4003;

/// The guests the handler tables exist for.
pub trait Dispatch: Guest + Sized + 'static {
    fn table() -> &'static OnceLock<Vec<Option<Handler<Self>>>>;
}

impl Dispatch for Host {
    fn table() -> &'static OnceLock<Vec<Option<Handler<Self>>>> {
        static T: OnceLock<Vec<Option<Handler<Host>>>> = OnceLock::new();
        &T
    }
}

impl Dispatch for Arena {
    fn table() -> &'static OnceLock<Vec<Option<Handler<Self>>>> {
        static T: OnceLock<Vec<Option<Handler<Arena>>>> = OnceLock::new();
        &T
    }
}

/// The handler of contract method id when it is a context method this module serves.
pub fn handler<G: Dispatch>(id: u16) -> Option<Handler<G>> {
    let t = G::table().get_or_init(|| METHODS.iter().map(|m| pick::<G>(m.iface, m.name)).collect());
    t.get(usize::from(id)).copied().flatten()
}

/// Runs a context method: FPCR at the IEEE default for the call, the outcome written to call.
/// Returns the ret_code (RETURN, or TAIL for the wait and AV stubs); None: not a context method.
/// via_private: the call came through vmm_w64_call (tail::VIA_PRIVATE), not a method export.
pub fn call<G: Dispatch>(
    guest: &G,
    id: u16,
    call: &mut NdllCallV2,
    via_private: bool,
) -> Option<u32> {
    let h = handler::<G>(id)?;
    let m = METHODS.get(usize::from(id))?;
    let _fp = Fpcr::enter();
    let site = Site::of(id, call, via_private);
    if !super::call::tls_ready(guest, site.teb32) {
        return Some(vmmate_d3d_w64abi::ret_code::DECLINE);
    }
    let mut token = None;
    let mut tries = 0;
    let r = loop {
        let r = Cx::new(guest, site, call).and_then(|cx| {
            let r = h(&cx);
            token = cx.token.get();
            r
        });
        // Invalid comes before anything is recorded or written to the app
        if matches!(r, Err(Stop::Invalid)) && super::call::on_immediate(m) {
            tries += 1;
            if tries < 4 {
                continue;
            }
            super::xfer_methods::log_rw_fail_once(
                m.name == "WriteToSubresource",
                "an object of another device, or a released one",
            );
        }
        break r;
    };
    call.pop = u32::from(m.pop);
    let hr = |code: u32| if m.ret == Ret::Hresult { code } else { 0 };
    Some(match r {
        Ok(eax) => finish(guest, site, call, eax),
        Err(Stop::Invalid) => finish(guest, site, call, hr(E_INVALIDARG)),
        Err(Stop::Removed) => finish(guest, site, call, hr(DXGI_ERROR_DEVICE_REMOVED)),
        Err(Stop::Fault(f)) => super::call::tail_av(guest, site, call, f),
        Err(Stop::Lock(c)) => super::call::tail_lock(guest, site, call, c),
        Err(Stop::Fence(_) | Stop::Room(_)) => super::call::tail_wait(guest, site, call, token),
    })
}

fn stage_of(prefix: &str) -> Option<ShaderStage> {
    Some(match prefix {
        "VS" => ShaderStage::Vertex,
        "PS" => ShaderStage::Pixel,
        "GS" => ShaderStage::Geometry,
        "HS" => ShaderStage::Hull,
        "DS" => ShaderStage::Domain,
        "CS" => ShaderStage::Compute,
        _ => return None,
    })
}

const fn stage_n(s: ShaderStage) -> u8 {
    s as u8
}

fn stage_from(n: u8) -> ShaderStage {
    [
        ShaderStage::Vertex,
        ShaderStage::Pixel,
        ShaderStage::Geometry,
        ShaderStage::Hull,
        ShaderStage::Domain,
        ShaderStage::Compute,
    ]
    .into_iter()
    .find(|s| *s as u8 == n)
    .unwrap_or(ShaderStage::Vertex)
}

macro_rules! per_stage {
    ($s:expr, $f:ident) => {
        match $s {
            ShaderStage::Vertex => Some($f::<G, { stage_n(ShaderStage::Vertex) }> as Handler<G>),
            ShaderStage::Pixel => Some($f::<G, { stage_n(ShaderStage::Pixel) }> as Handler<G>),
            ShaderStage::Geometry => {
                Some($f::<G, { stage_n(ShaderStage::Geometry) }> as Handler<G>)
            }
            ShaderStage::Hull => Some($f::<G, { stage_n(ShaderStage::Hull) }> as Handler<G>),
            ShaderStage::Domain => Some($f::<G, { stage_n(ShaderStage::Domain) }> as Handler<G>),
            ShaderStage::Compute => Some($f::<G, { stage_n(ShaderStage::Compute) }> as Handler<G>),
            _ => None,
        }
    };
}

fn pick<G: Guest>(iface: &str, name: &str) -> Option<Handler<G>> {
    if iface == "ID3D11Device3" {
        return super::xfer_methods::pick_device3(name);
    }
    if !iface.starts_with("ID3D11DeviceContext") {
        return None;
    }
    if let (Some(stage), Some(op)) = (name.get(..2).and_then(stage_of), name.get(2..)) {
        let h = match op {
            "SetShader" => per_stage!(stage, set_shader),
            "GetShader" => per_stage!(stage, get_shader),
            "SetConstantBuffers" => per_stage!(stage, set_constant_buffers),
            "SetConstantBuffers1" => per_stage!(stage, set_constant_buffers1),
            "GetConstantBuffers" => per_stage!(stage, get_constant_buffers),
            "GetConstantBuffers1" => per_stage!(stage, get_constant_buffers1),
            "SetShaderResources" => per_stage!(stage, set_shader_resources),
            "GetShaderResources" => per_stage!(stage, get_shader_resources),
            "SetSamplers" => per_stage!(stage, set_samplers),
            "GetSamplers" => per_stage!(stage, get_samplers),
            _ => None,
        };
        if h.is_some() {
            return h;
        }
    }
    let h: Handler<G> = match name {
        "Draw" => draw,
        "DrawIndexed" => draw_indexed,
        "DrawInstanced" => draw_instanced,
        "DrawIndexedInstanced" => draw_indexed_instanced,
        "DrawAuto" => draw_auto,
        "DrawInstancedIndirect" => draw_instanced_indirect,
        "DrawIndexedInstancedIndirect" => draw_indexed_instanced_indirect,
        "Dispatch" => dispatch,
        "DispatchIndirect" => dispatch_indirect,
        "IASetInputLayout" => ia_set_input_layout,
        "IASetVertexBuffers" => ia_set_vertex_buffers,
        "IASetIndexBuffer" => ia_set_index_buffer,
        "IASetPrimitiveTopology" => ia_set_primitive_topology,
        "IAGetInputLayout" => ia_get_input_layout,
        "IAGetVertexBuffers" => ia_get_vertex_buffers,
        "IAGetIndexBuffer" => ia_get_index_buffer,
        "IAGetPrimitiveTopology" => ia_get_primitive_topology,
        "CSSetUnorderedAccessViews" => cs_set_unordered_access_views,
        "CSGetUnorderedAccessViews" => cs_get_unordered_access_views,
        "OMSetRenderTargets" => om_set_render_targets,
        "OMSetRenderTargetsAndUnorderedAccessViews" => om_set_render_targets_and_uavs,
        "OMGetRenderTargets" => om_get_render_targets,
        "OMGetRenderTargetsAndUnorderedAccessViews" => om_get_render_targets_and_uavs,
        "OMSetBlendState" => om_set_blend_state,
        "OMGetBlendState" => om_get_blend_state,
        "OMSetDepthStencilState" => om_set_depth_stencil_state,
        "OMGetDepthStencilState" => om_get_depth_stencil_state,
        "RSSetViewports" => rs_set_viewports,
        "RSGetViewports" => rs_get_viewports,
        "RSSetScissorRects" => rs_set_scissor_rects,
        "RSGetScissorRects" => rs_get_scissor_rects,
        "RSSetState" => rs_set_state,
        "RSGetState" => rs_get_state,
        "SOSetTargets" => so_set_targets,
        "SOGetTargets" => so_get_targets,
        "ClearRenderTargetView" => clear_render_target_view,
        "ClearDepthStencilView" => clear_depth_stencil_view,
        "ClearUnorderedAccessViewUint" => clear_uav_uint,
        "ClearUnorderedAccessViewFloat" => clear_uav_float,
        "CopyStructureCount" => copy_structure_count,
        "ClearState" => clear_state,
        "Flush" => flush,
        "GetType" => get_type,
        "GetContextFlags" => get_context_flags,
        "Flush1" => flush1,
        "IsAnnotationEnabled" => |_| Ok(0),
        "SetMarkerInt" | "BeginEventInt" | "EndEvent" => |_| Ok(0),
        "SetHardwareProtectionState" => |_| Ok(0),
        "GetHardwareProtectionState" => get_hardware_protection_state,
        "Begin" => begin,
        "End" => end,
        "GetData" => get_data,
        "SetPredication" => set_predication,
        "GetPredication" => get_predication,
        "FinishCommandList" => finish_command_list,
        "ExecuteCommandList" => execute_command_list,
        "SwapDeviceContextState" => swap_device_context_state,
        _ => return super::xfer_methods::pick(name),
    };
    Some(h)
}

fn deferred<G: Guest>(cx: &Cx<'_, G>) -> bool {
    cx.peek.kind == Kind::Deferred
}

/// Runs body on the immediate context under the device lock (Invalid on a deferred context).
pub(super) fn on<G: Guest, R>(
    cx: &Cx<'_, G>,
    body: impl FnOnce(&mut Imm, &mut World<'_>) -> R,
) -> Result<R, Stop> {
    cx.locked(|s, w| match s {
        State::Immediate(c) => Ok(body(c, w)),
        State::Deferred(_) => Err(Stop::Invalid),
    })?
}

/// A setter, draw or clear: op runs at once on the immediate context. On a deferred context snap
/// updates its snapshot and op is recorded, the objects in keep held for the list's life.
pub(super) fn rec<G: Guest, F>(
    cx: &Cx<'_, G>,
    keep: &[Option<Handle>],
    snap: impl FnOnce(&mut Snapshot),
    op: F,
) -> Result<u32, Stop>
where
    F: Fn(&mut Imm, &mut World<'_>) + Send + Sync + 'static,
{
    // The immediate context's call goes to the device's off-thread queue when it has room
    let op = match queued(cx, op) {
        Ok(()) => return Ok(0),
        Err(op) => op,
    };
    cx.locked(|s, w| match s {
        State::Immediate(c) => op(c, w),
        State::Deferred(d) => {
            snap(&mut d.snap);
            d.record(w, keep.iter().flatten().copied(), Box::new(op));
        }
    })
    .map(|()| 0)
}

/// Queues op for the immediate context's worker ([super::cs]); Err(op): run it inline (a
/// deferred context, the switch off, another thread recording, or no room).
fn queued<G: Guest, F>(cx: &Cx<'_, G>, op: F) -> Result<(), F>
where
    F: Fn(&mut Imm, &mut World<'_>) + Send + Sync + 'static,
{
    if cx.peek.kind != Kind::Context {
        return Err(op);
    }
    let Some(q) = super::cs::queue(cx.peek.domain) else {
        return Err(op);
    };
    let Some(mut p) = q.producer(cx.site.teb32) else {
        return Err(op);
    };
    match p.push(
        0,
        |_| Ok::<(), std::convert::Infallible>(()),
        super::cs::Plain(op),
    ) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(super::cs::Plain(op))) => Err(op),
        Err(e) => match e {},
    }
}

/// [rec] for a call that changes no state a Get* reads (draws, clears, copies).
pub(super) fn work<G: Guest, F>(cx: &Cx<'_, G>, keep: &[Option<Handle>], op: F) -> Result<u32, Stop>
where
    F: Fn(&mut Imm, &mut World<'_>) + Send + Sync + 'static,
{
    rec(cx, keep, |_| {}, op)
}

/// What a Get* reads: the immediate context's holds (values from the recorder), or a deferred
/// context's snapshot.
#[derive(Clone, Copy)]
pub(super) enum Src<'a> {
    Imm(&'a Imm),
    Def(&'a Snapshot),
}

impl Src<'_> {
    fn one(self, w: &World<'_>, slot: usize) -> Option<Handle> {
        match self {
            Src::Imm(c) => c.held_one(w, slot),
            Src::Def(s) => s.one(slot),
        }
    }

    fn range(
        self,
        w: &World<'_>,
        base: usize,
        limit: u32,
        start: u32,
        n: u32,
    ) -> Vec<Option<Handle>> {
        match self {
            Src::Imm(c) => c.held_range(w, base, limit, start, n),
            Src::Def(s) => s.range(base, limit, start, n),
        }
    }
}

/// Runs a getter's body under the device lock on either kind of context.
pub(super) fn get<G: Guest, R>(
    cx: &Cx<'_, G>,
    body: impl FnOnce(Src<'_>, &mut World<'_>) -> R,
) -> Result<R, Stop> {
    cx.locked(|s, w| match s {
        State::Immediate(c) => body(Src::Imm(c), w),
        State::Deferred(d) => body(Src::Def(&d.snap), w),
    })
}

// ---- output helpers

fn vt(iface: &str) -> u16 {
    crate::faces::vtable_index(iface).unwrap_or(u16::MAX)
}

// A getter's outputs are probed before its decide and written after it, through these: a write
// that fails anyway (the app unmapped or protected the output while its own call ran) is dropped,
// never a Stop, since the retry would hand out the references taken under the lock again.

/// Writes words (faces, values) to the app's array at ptr.
fn write_faces<G: Guest>(cx: &Cx<'_, G>, ptr: u32, words: &[u32]) {
    if ptr == 0 || words.is_empty() {
        return;
    }
    let mut b = Vec::with_capacity(words.len() * 4);
    for w in words {
        b.extend_from_slice(&w.to_le_bytes());
    }
    let _ = cx.guest.write(ptr, &b);
}

fn out_u32<G: Guest>(cx: &Cx<'_, G>, ptr: u32, v: u32) {
    if ptr != 0 {
        let _ = cx.guest.write_u32(ptr, v);
    }
}

/// The handles' faces for interface iface, each AddRef'd for the app.
fn faces_out(w: &mut World<'_>, hs: &[Option<Handle>], iface: &str) -> Vec<u32> {
    let v = vt(iface);
    hs.iter().map(|h| w.face_out(*h, v)).collect()
}

// ---- draws and dispatches

fn draw<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (n, s) = (cx.arg(0), cx.arg(1));
    work(cx, &[], move |c, w| c.draw(w, n, 1, s, 0))
}
fn draw_indexed<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (n, s, b) = (cx.arg(0), cx.arg(1), cx.arg(2) as i32);
    work(cx, &[], move |c, w| c.draw_indexed(w, n, 1, s, b, 0))
}
fn draw_instanced<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let a = [cx.arg(0), cx.arg(1), cx.arg(2), cx.arg(3)];
    work(cx, &[], move |c, w| c.draw(w, a[0], a[1], a[2], a[3]))
}
fn draw_indexed_instanced<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let a = [cx.arg(0), cx.arg(1), cx.arg(2), cx.arg(3), cx.arg(4)];
    work(cx, &[], move |c, w| {
        c.draw_indexed(w, a[0], a[1], a[2], a[3] as i32, a[4])
    })
}
fn draw_auto<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    work(cx, &[], |c, w| c.draw_auto(w))
}
fn draw_instanced_indirect<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (b, o) = (cx.obj(cx.arg(0))?, cx.arg(1));
    if b.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[b], move |c, w| c.draw_indirect(w, b, o, false))
}
fn draw_indexed_instanced_indirect<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (b, o) = (cx.obj(cx.arg(0))?, cx.arg(1));
    if b.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[b], move |c, w| c.draw_indirect(w, b, o, true))
}
fn dispatch<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (x, y, z) = (cx.arg(0), cx.arg(1), cx.arg(2));
    work(cx, &[], move |c, w| c.dispatch(w, x, y, z))
}
fn dispatch_indirect<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (b, o) = (cx.obj(cx.arg(0))?, cx.arg(1));
    if b.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[b], move |c, w| c.dispatch_indirect(w, b, o))
}

// ---- input assembler

fn ia_set_input_layout<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let l = cx.obj(cx.arg(0))?;
    rec(
        cx,
        &[l],
        |s| s.slots[hold::LAYOUT] = l,
        move |c, w| c.ia_set_input_layout(w, l),
    )
}
fn ia_set_vertex_buffers<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::VERTEX_BUFFERS as usize;
    let start = cx.arg(0);
    let n = cx.arg(1).min(limits::VERTEX_BUFFERS.saturating_sub(start));
    let (bufs, _) = cx.objs::<N>(cx.arg(2), n)?;
    let mut strides = [0u32; N];
    let mut offsets = [0u32; N];
    if cx.arg(3) != 0 {
        cx.words_at(cx.arg(3), &mut strides[..n as usize])?;
    }
    if cx.arg(4) != 0 {
        cx.words_at(cx.arg(4), &mut offsets[..n as usize])?;
    }
    let n = n as usize;
    // com/deferred.rs drops a call missing one of its three arrays
    if deferred(cx) && n > 0 && (cx.arg(2) == 0 || cx.arg(3) == 0 || cx.arg(4) == 0) {
        return Ok(0);
    }
    rec(
        cx,
        &bufs[..n],
        |s| {
            s.put(hold::VB, limits::VERTEX_BUFFERS, start, &bufs[..n]);
            for i in 0..n {
                let k = start as usize + i;
                if k < N {
                    s.strides[k] = strides[i];
                    s.offsets[k] = offsets[i];
                }
            }
        },
        move |c, w| c.ia_set_vertex_buffers(w, start, &bufs[..n], &strides[..n], &offsets[..n]),
    )
}
fn ia_set_index_buffer<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (b, f, o) = (cx.obj(cx.arg(0))?, cx.arg(1), cx.arg(2));
    rec(
        cx,
        &[b],
        |s| {
            s.slots[hold::IB] = b;
            s.ib_format = f;
            s.ib_offset = o;
        },
        move |c, w| c.ia_set_index_buffer(w, b, f, o),
    )
}
fn ia_set_primitive_topology<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let t = cx.arg(0);
    rec(
        cx,
        &[],
        |s| s.topology = t,
        move |c, w| c.ia_set_primitive_topology(w, t),
    )
}
fn ia_get_input_layout<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let out = cx.arg(0);
    if out == 0 {
        return Ok(0);
    }
    cx.probe_out(out, 4)?;
    let f = get(cx, |src, w| {
        let h = src.one(w, hold::LAYOUT);
        w.face_out(h, vt("ID3D11InputLayout"))
    })?;
    out_u32(cx, out, f);
    Ok(0)
}
fn ia_get_vertex_buffers<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (start, n, bufs, strides, offsets) =
        (cx.arg(0), cx.arg(1), cx.arg(2), cx.arg(3), cx.arg(4));
    let len = (n as usize).checked_mul(4).ok_or(Stop::Invalid)?;
    for p in [bufs, strides, offsets] {
        if p != 0 {
            cx.probe_out(p, len)?;
        }
    }
    // the slots past the 16 stay as the probe left them (zeros)
    let live = limits::VERTEX_BUFFERS.saturating_sub(start).min(n) as usize;
    let (faces, vbs) = get(cx, |src, w| {
        let hs = if bufs != 0 {
            src.range(w, hold::VB, limits::VERTEX_BUFFERS, start, n)
        } else {
            Vec::new()
        };
        let vbs: Vec<(u32, u32)> = match src {
            Src::Imm(_) => w
                .rec
                .vertex_buffers()
                .iter()
                .map(|v| (v.stride, v.offset))
                .collect(),
            Src::Def(s) => s.strides.iter().copied().zip(s.offsets).collect(),
        };
        (faces_out(w, &hs, "ID3D11Buffer"), vbs)
    })?;
    write_faces(cx, bufs, &faces);
    let at = |i: usize| {
        vbs.get((start as usize).saturating_add(i))
            .copied()
            .unwrap_or_default()
    };
    if strides != 0 {
        let v: Vec<u32> = (0..live).map(|i| at(i).0).collect();
        write_faces(cx, strides, &v);
    }
    if offsets != 0 {
        let v: Vec<u32> = (0..live).map(|i| at(i).1).collect();
        write_faces(cx, offsets, &v);
    }
    Ok(0)
}
fn ia_get_index_buffer<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (buf, fmt, off) = (cx.arg(0), cx.arg(1), cx.arg(2));
    for p in [buf, fmt, off] {
        if p != 0 {
            cx.probe_out(p, 4)?;
        }
    }
    let (face, f, o) = get(cx, |src, w| {
        let h = src.one(w, hold::IB);
        let (f, o) = match src {
            Src::Imm(_) => {
                let (_, f, o) = w.rec.index_buffer();
                (f, o)
            }
            Src::Def(s) => (s.ib_format, s.ib_offset),
        };
        let face = if buf != 0 {
            w.face_out(h, vt("ID3D11Buffer"))
        } else {
            0
        };
        (face, f, o)
    })?;
    out_u32(cx, buf, face);
    out_u32(cx, fmt, f);
    out_u32(cx, off, o);
    Ok(0)
}
fn ia_get_primitive_topology<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let out = cx.arg(0);
    if out == 0 {
        return Ok(0);
    }
    cx.probe_out(out, 4)?;
    let t = get(cx, |src, w| match src {
        Src::Imm(_) => w.rec.topology(),
        Src::Def(s) => s.topology,
    })?;
    out_u32(cx, out, t);
    Ok(0)
}

// ---- shader stages

fn shader_iface(s: ShaderStage) -> &'static str {
    match s {
        ShaderStage::Vertex => "ID3D11VertexShader",
        ShaderStage::Pixel => "ID3D11PixelShader",
        ShaderStage::Geometry => "ID3D11GeometryShader",
        ShaderStage::Hull => "ID3D11HullShader",
        ShaderStage::Domain => "ID3D11DomainShader",
        ShaderStage::Compute => "ID3D11ComputeShader",
        _ => "",
    }
}

fn set_shader<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let stage = stage_from(S);
    let s = cx.obj(cx.arg(0))?;
    rec(
        cx,
        &[s],
        |snap| snap.slots[hold::SHADER + stage_slot(stage)] = s,
        move |c, w| c.set_shader(w, stage, s),
    )
}
fn get_shader<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let stage = stage_from(S);
    let (out, _ci, count) = (cx.arg(0), cx.arg(1), cx.arg(2));
    if out != 0 {
        cx.probe_out(out, 4)?;
    }
    if count != 0 {
        cx.probe_out(count, 4)?;
    }
    let f = get(cx, |src, w| {
        let h = src.one(w, hold::SHADER + stage_slot(stage));
        if out != 0 {
            w.face_out(h, vt(shader_iface(stage)))
        } else {
            0
        }
    })?;
    out_u32(cx, out, f);
    out_u32(cx, count, 0);
    Ok(0)
}
/// The snapshot side of *SetConstantBuffers(1): the buffers from slot start, their ranges (zeros
/// when set without).
fn snap_cbs(
    s: &mut Snapshot,
    stage: ShaderStage,
    start: u32,
    bufs: &[Option<Handle>],
    ranges: Option<(&[u32], &[u32])>,
) {
    let st = stage_slot(stage);
    let base = hold::CB + st * limits::CONSTANT_BUFFERS as usize;
    s.put(base, limits::CONSTANT_BUFFERS, start, bufs);
    for i in 0..bufs.len() {
        let k = start as usize + i;
        if k < limits::CONSTANT_BUFFERS as usize {
            let (f, n) = ranges.map_or((0, 0), |(f, n)| (f[i], n[i]));
            s.cb_first[st][k] = f;
            s.cb_num[st][k] = n;
        }
    }
}
fn set_constant_buffers<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::CONSTANT_BUFFERS as usize;
    let stage = stage_from(S);
    let start = cx.arg(0);
    let n = cx
        .arg(1)
        .min(limits::CONSTANT_BUFFERS.saturating_sub(start));
    let (b, nb) = cx.objs::<N>(cx.arg(2), n)?;
    rec(
        cx,
        &b[..nb],
        |s| snap_cbs(s, stage, start, &b[..nb], None),
        move |c, w| c.set_constant_buffers(w, stage, start, &b[..nb], None),
    )
}
fn set_constant_buffers1<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::CONSTANT_BUFFERS as usize;
    let stage = stage_from(S);
    let start = cx.arg(0);
    let n = cx
        .arg(1)
        .min(limits::CONSTANT_BUFFERS.saturating_sub(start));
    let (b, nb) = cx.objs::<N>(cx.arg(2), n)?;
    let (pf, pn) = (cx.arg(3), cx.arg(4));
    let mut first = [0u32; N];
    let mut num = [0u32; N];
    let n = n as usize;
    let ranged = pf != 0 && pn != 0;
    if ranged {
        cx.words_at(pf, &mut first[..n])?;
        cx.words_at(pn, &mut num[..n])?;
    }
    rec(
        cx,
        &b[..nb],
        |s| {
            let r = ranged.then_some((&first[..nb], &num[..nb]));
            snap_cbs(s, stage, start, &b[..nb], r)
        },
        move |c, w| {
            let r = ranged.then_some((&first[..n], &num[..n]));
            c.set_constant_buffers(w, stage, start, &b[..nb], r)
        },
    )
}
fn get_range_faces<G: Guest>(
    cx: &Cx<'_, G>,
    base: usize,
    limit: u32,
    iface: &str,
) -> Result<u32, Stop> {
    let (start, n, out) = (cx.arg(0), cx.arg(1), cx.arg(2));
    if out == 0 {
        return Ok(0);
    }
    cx.probe_out(out, (n as usize).checked_mul(4).ok_or(Stop::Invalid)?)?;
    let faces = get(cx, |src, w| {
        let hs = src.range(w, base, limit, start, n);
        faces_out(w, &hs, iface)
    })?;
    write_faces(cx, out, &faces);
    Ok(0)
}
fn get_constant_buffers<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let base = hold::CB + stage_slot(stage_from(S)) * limits::CONSTANT_BUFFERS as usize;
    get_range_faces(cx, base, limits::CONSTANT_BUFFERS, "ID3D11Buffer")
}
fn get_constant_buffers1<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let stage = stage_from(S);
    let (start, n, out, pf, pn) = (cx.arg(0), cx.arg(1), cx.arg(2), cx.arg(3), cx.arg(4));
    let len = (n as usize).checked_mul(4).ok_or(Stop::Invalid)?;
    for p in [out, pf, pn] {
        if p != 0 {
            cx.probe_out(p, len)?;
        }
    }
    let st = stage_slot(stage);
    let base = hold::CB + st * limits::CONSTANT_BUFFERS as usize;
    // the slots past the stage's 14 stay as the probe left them (zeros)
    let live = limits::CONSTANT_BUFFERS.saturating_sub(start).min(n);
    let (faces, ranges) = get(cx, |src, w| {
        let hs = src.range(w, base, limits::CONSTANT_BUFFERS, start, n);
        let f = if out != 0 {
            faces_out(w, &hs, "ID3D11Buffer")
        } else {
            Vec::new()
        };
        let rg: Vec<(u32, u32)> = match src {
            Src::Imm(c) => {
                let all = w.rec.constant_buffer_ranges(stage);
                (0..live)
                    .map(|i| {
                        let slot = start.saturating_add(i);
                        let (mut off, mut size) = all.get(slot as usize).copied().unwrap_or((0, 0));
                        if size == 0 {
                            off = 0;
                            let h = c.held_one(w, base + slot as usize);
                            size = w.buffer(h).map_or(0, |b| b.desc.size);
                        }
                        (off / 16, size / 16)
                    })
                    .collect()
            }
            Src::Def(s) => (0..live)
                .map(|i| {
                    let k = start.saturating_add(i) as usize;
                    (
                        s.cb_first[st].get(k).copied().unwrap_or(0),
                        s.cb_num[st].get(k).copied().unwrap_or(0),
                    )
                })
                .collect(),
        };
        (f, rg)
    })?;
    write_faces(cx, out, &faces);
    if pf != 0 {
        write_faces(cx, pf, &ranges.iter().map(|r| r.0).collect::<Vec<_>>());
    }
    if pn != 0 {
        write_faces(cx, pn, &ranges.iter().map(|r| r.1).collect::<Vec<_>>());
    }
    Ok(0)
}
fn set_shader_resources<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::SHADER_RESOURCES as usize;
    let stage = stage_from(S);
    let start = cx.arg(0);
    let n = cx
        .arg(1)
        .min(limits::SHADER_RESOURCES.saturating_sub(start));
    let (v, nv) = cx.objs::<N>(cx.arg(2), n)?;
    let base = hold::SRV + stage_slot(stage) * N;
    rec(
        cx,
        &v[..nv],
        |s| s.put(base, limits::SHADER_RESOURCES, start, &v[..nv]),
        move |c, w| c.set_shader_resources(w, stage, start, &v[..nv]),
    )
}
fn get_shader_resources<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let base = hold::SRV + stage_slot(stage_from(S)) * limits::SHADER_RESOURCES as usize;
    get_range_faces(
        cx,
        base,
        limits::SHADER_RESOURCES,
        "ID3D11ShaderResourceView",
    )
}
fn set_samplers<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::SAMPLERS as usize;
    let stage = stage_from(S);
    let start = cx.arg(0);
    let n = cx.arg(1).min(limits::SAMPLERS.saturating_sub(start));
    let (v, nv) = cx.objs::<N>(cx.arg(2), n)?;
    let base = hold::SAMPLER + stage_slot(stage) * N;
    rec(
        cx,
        &v[..nv],
        |s| s.put(base, limits::SAMPLERS, start, &v[..nv]),
        move |c, w| c.set_samplers(w, stage, start, &v[..nv]),
    )
}
fn get_samplers<G: Guest, const S: u8>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let base = hold::SAMPLER + stage_slot(stage_from(S)) * limits::SAMPLERS as usize;
    get_range_faces(cx, base, limits::SAMPLERS, "ID3D11SamplerState")
}

// ---- unordered access views

fn cs_set_unordered_access_views<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::UAVS as usize;
    let start = cx.arg(0);
    let n = cx.arg(1).min(limits::REGISTER_UAVS.saturating_sub(start));
    let (v, nv) = cx.objs::<N>(cx.arg(2), n)?;
    let mut counts = [0u32; N];
    let pc = cx.arg(3);
    if pc != 0 {
        cx.words_at(pc, &mut counts[..nv])?;
    }
    rec(
        cx,
        &v[..nv],
        |s| s.put(hold::CS_UAV, limits::UAVS, start, &v[..nv]),
        move |c, w| {
            let counts = (pc != 0).then_some(&counts[..nv]);
            c.cs_set_unordered_access_views(w, start, &v[..nv], counts)
        },
    )
}
fn cs_get_unordered_access_views<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    get_range_faces(cx, hold::CS_UAV, limits::UAVS, "ID3D11UnorderedAccessView")
}

// ---- output merger

fn read_rtvs<G: Guest>(
    cx: &Cx<'_, G>,
    n: u32,
    ptr: u32,
) -> Result<([Option<Handle>; 8], usize), Stop> {
    cx.objs::<8>(ptr, n.min(limits::RENDER_TARGETS))
}

/// The snapshot side of OMSetRenderTargets: the targets from slot 0, the rest unbound.
fn snap_targets(s: &mut Snapshot, rtvs: &[Option<Handle>], dsv: Option<Handle>) {
    s.replace(hold::RTV, limits::RENDER_TARGETS, 0, rtvs);
    s.slots[hold::DSV] = dsv;
}

fn om_set_render_targets<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let n = cx.arg(0).min(limits::RENDER_TARGETS);
    let (v, nv) = read_rtvs(cx, n, cx.arg(1))?;
    let nv = if cx.arg(1) == 0 { 0 } else { nv };
    let dsv = cx.obj(cx.arg(2))?;
    let keep: Vec<Option<Handle>> = v[..nv].iter().copied().chain([dsv]).collect();
    rec(
        cx,
        &keep,
        |s| snap_targets(s, &v[..nv], dsv),
        move |c, w| c.om_set_render_targets(w, &v[..nv], dsv),
    )
}
fn om_set_render_targets_and_uavs<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    const N: usize = limits::UAVS as usize;
    let nrtv = cx.arg(0);
    let keep_rt = nrtv == super::imm::KEEP;
    let (v, nv) = if keep_rt {
        ([None; 8], 0)
    } else {
        read_rtvs(cx, nrtv, cx.arg(1))?
    };
    let dsv = if keep_rt { None } else { cx.obj(cx.arg(2))? };
    let (start, n) = (cx.arg(3), cx.arg(4));
    let keep_uav = n == super::imm::KEEP;
    let max = limits::REGISTER_UAVS;
    let nu = if keep_uav {
        0
    } else {
        n.min(max.saturating_sub(start.min(max)))
    };
    let (u, nuv) = cx.objs::<N>(cx.arg(5), nu)?;
    let mut counts = [0u32; N];
    let pc = cx.arg(6);
    if pc != 0 && nu > 0 {
        cx.words_at(pc, &mut counts[..nu as usize])?;
    }
    let keep: Vec<Option<Handle>> = v[..nv]
        .iter()
        .copied()
        .chain([dsv])
        .chain(u[..nuv].iter().copied())
        .collect();
    rec(
        cx,
        &keep,
        |s| {
            if !keep_rt {
                snap_targets(s, &v[..nv], dsv);
            }
            if !keep_uav {
                s.replace(hold::PS_UAV, limits::UAVS, start, &u[..nuv]);
            }
        },
        move |c, w| {
            let counts = (pc != 0).then_some(&counts[..nu as usize]);
            c.om_set_render_targets_and_unordered_access_views(
                w,
                nrtv,
                &v[..nv],
                dsv,
                start,
                n,
                &u[..nuv],
                counts,
            )
        },
    )
}
fn om_get_render_targets<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (n, views, dsv) = (cx.arg(0), cx.arg(1), cx.arg(2));
    om_get(cx, (n, views, dsv), (0, 0, 0))
}
fn om_get_render_targets_and_uavs<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let rt = (cx.arg(0), cx.arg(1), cx.arg(2));
    om_get(cx, rt, (cx.arg(3), cx.arg(4), cx.arg(5)))
}
/// OMGetRenderTargets(AndUnorderedAccessViews): (count, views, dsv) and (start, count, uavs). Every
/// output is probed first, then one decide takes the references, then the writes.
fn om_get<G: Guest>(
    cx: &Cx<'_, G>,
    (n, views, dsv): (u32, u32, u32),
    (start, nu, uavs): (u32, u32, u32),
) -> Result<u32, Stop> {
    for (p, k) in [(views, n), (dsv, 1), (uavs, nu)] {
        if p != 0 {
            cx.probe_out(p, (k as usize).checked_mul(4).ok_or(Stop::Invalid)?)?;
        }
    }
    let (fv, fd, fu) = get(cx, |src, w| {
        let hs = if views != 0 {
            src.range(w, hold::RTV, limits::RENDER_TARGETS, 0, n)
        } else {
            Vec::new()
        };
        let fv = faces_out(w, &hs, "ID3D11RenderTargetView");
        let fd = if dsv != 0 {
            let d = src.one(w, hold::DSV);
            w.face_out(d, vt("ID3D11DepthStencilView"))
        } else {
            0
        };
        let hu = if uavs != 0 {
            src.range(w, hold::PS_UAV, limits::UAVS, start, nu)
        } else {
            Vec::new()
        };
        (fv, fd, faces_out(w, &hu, "ID3D11UnorderedAccessView"))
    })?;
    write_faces(cx, views, &fv);
    out_u32(cx, dsv, fd);
    write_faces(cx, uavs, &fu);
    Ok(0)
}
fn om_set_blend_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let b = cx.obj(cx.arg(0))?;
    let factor = match cx.arg(1) {
        0 => None,
        p => {
            let mut f = [0u8; 16];
            cx.read(p, &mut f)?;
            Some(l32::f32x4(&f))
        }
    };
    let mask = cx.arg(2);
    rec(
        cx,
        &[b],
        |s| {
            s.slots[hold::BLEND] = b;
            s.blend_factor = factor.unwrap_or([1.0; 4]);
            s.sample_mask = mask;
        },
        move |c, w| c.om_set_blend_state(w, b, factor, mask),
    )
}
fn om_get_blend_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (out, factor, mask) = (cx.arg(0), cx.arg(1), cx.arg(2));
    for (p, n) in [(out, 4), (factor, 16), (mask, 4)] {
        if p != 0 {
            cx.probe_out(p, n)?;
        }
    }
    let (face, f, m) = get(cx, |src, w| {
        let h = src.one(w, hold::BLEND);
        let face = if out != 0 {
            w.face_out(h, vt("ID3D11BlendState"))
        } else {
            0
        };
        let (f, m) = match src {
            Src::Imm(_) => {
                let (_, f, m) = w.rec.blend_state();
                (f, m)
            }
            Src::Def(s) => (s.blend_factor, s.sample_mask),
        };
        (face, f, m)
    })?;
    out_u32(cx, out, face);
    if factor != 0 {
        write_faces(cx, factor, &f.map(f32::to_bits));
    }
    out_u32(cx, mask, m);
    Ok(0)
}
fn om_set_depth_stencil_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (d, r) = (cx.obj(cx.arg(0))?, cx.arg(1));
    rec(
        cx,
        &[d],
        |s| {
            s.slots[hold::DEPTH] = d;
            s.stencil_ref = r;
        },
        move |c, w| c.om_set_depth_stencil_state(w, d, r),
    )
}
fn om_get_depth_stencil_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (out, sref) = (cx.arg(0), cx.arg(1));
    for p in [out, sref] {
        if p != 0 {
            cx.probe_out(p, 4)?;
        }
    }
    let (face, v) = get(cx, |src, w| {
        let h = src.one(w, hold::DEPTH);
        let face = if out != 0 {
            w.face_out(h, vt("ID3D11DepthStencilState"))
        } else {
            0
        };
        let v = match src {
            Src::Imm(_) => w.rec.depth_stencil_state().1,
            Src::Def(s) => s.stencil_ref,
        };
        (face, v)
    })?;
    out_u32(cx, out, face);
    out_u32(cx, sref, v);
    Ok(0)
}

// ---- rasterizer

fn rs_set_viewports<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let p = cx.arg(1);
    let n = if p == 0 {
        0
    } else {
        cx.arg(0).min(limits::VIEWPORTS) as usize
    };
    let mut b = [0u8; Viewport::SIZE as usize * limits::VIEWPORTS as usize];
    let len = n * Viewport::SIZE as usize;
    if n > 0 {
        cx.read(p, &mut b[..len])?;
    }
    let mut vps = [gc::Viewport::default(); limits::VIEWPORTS as usize];
    for (i, o) in vps.iter_mut().enumerate().take(n) {
        let v = Viewport::decode(&b[i * 24..i * 24 + 24]);
        *o = gc::Viewport {
            x: v.x,
            y: v.y,
            width: v.w,
            height: v.h,
            min_depth: v.min_depth,
            max_depth: v.max_depth,
        };
    }
    rec(
        cx,
        &[],
        |s| s.viewports = vps[..n].to_vec(),
        move |c, w| c.rs_set_viewports(w, &vps[..n]),
    )
}
fn rs_set_scissor_rects<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let p = cx.arg(1);
    let n = if p == 0 {
        0
    } else {
        cx.arg(0).min(limits::VIEWPORTS) as usize
    };
    let mut b = [0u8; Rect::SIZE as usize * limits::VIEWPORTS as usize];
    if n > 0 {
        cx.read(p, &mut b[..n * Rect::SIZE as usize])?;
    }
    let mut rs = [gc::Rect::default(); limits::VIEWPORTS as usize];
    for (i, o) in rs.iter_mut().enumerate().take(n) {
        let r = Rect::decode(&b[i * 16..i * 16 + 16]);
        *o = gc::Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
    }
    rec(
        cx,
        &[],
        |s| s.scissors = rs[..n].to_vec(),
        move |c, w| c.rs_set_scissor_rects(w, &rs[..n]),
    )
}
fn rs_set_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let s = cx.obj(cx.arg(0))?;
    rec(
        cx,
        &[s],
        |snap| snap.slots[hold::RAST] = s,
        move |c, w| c.rs_set_state(w, s),
    )
}
fn rs_get_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let out = cx.arg(0);
    if out == 0 {
        return Ok(0);
    }
    cx.probe_out(out, 4)?;
    let f = get(cx, |src, w| {
        let h = src.one(w, hold::RAST);
        w.face_out(h, vt("ID3D11RasterizerState"))
    })?;
    out_u32(cx, out, f);
    Ok(0)
}
/// RSGetViewports / RSGetScissorRects (com.rs get_counted): a null array returns the count;
/// otherwise *count entries are written, zero past the bound ones, and *count becomes the
/// number written from bound ones.
fn get_counted<G: Guest>(cx: &Cx<'_, G>, have: &[Vec<u8>], size: usize) -> Result<u32, Stop> {
    let (count, out) = (cx.arg(0), cx.arg(1));
    if count == 0 {
        return Ok(0);
    }
    let want = cx.guest.read_u32(count)?;
    if out == 0 {
        cx.guest.write_u32(count, have.len() as u32)?;
        return Ok(0);
    }
    // the app's *count entries: zeros (written in place, nothing app-sized allocated), then the
    // bound ones over them
    let len = (want as usize).checked_mul(size).ok_or(Stop::Invalid)?;
    cx.probe_out(out, len)?;
    let n = have.len().min(want as usize);
    cx.guest.write(out, &have[..n].concat())?;
    cx.guest.write_u32(count, n as u32)?;
    Ok(0)
}
fn rs_get_viewports<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let vps = get(cx, |src, w| match src {
        Src::Imm(_) => w.rec.viewports().to_vec(),
        Src::Def(s) => s.viewports.clone(),
    })?;
    let have: Vec<Vec<u8>> = vps
        .iter()
        .map(|v| {
            [v.x, v.y, v.width, v.height, v.min_depth, v.max_depth]
                .iter()
                .flat_map(|f| f.to_bits().to_le_bytes())
                .collect()
        })
        .collect();
    get_counted(cx, &have, Viewport::SIZE as usize)
}
fn rs_get_scissor_rects<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let rs = get(cx, |src, w| match src {
        Src::Imm(_) => w.rec.scissors().to_vec(),
        Src::Def(s) => s.scissors.clone(),
    })?;
    let have: Vec<Vec<u8>> = rs
        .iter()
        .map(|r| {
            [r.left, r.top, r.right, r.bottom]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
        })
        .collect();
    get_counted(cx, &have, Rect::SIZE as usize)
}

// ---- stream output

fn so_set_targets<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let n = cx.arg(0).min(4);
    let (t, nt) = cx.objs::<4>(cx.arg(1), n)?;
    let mut offs = [0u32; 4];
    if cx.arg(2) != 0 && nt > 0 {
        cx.words_at(cx.arg(2), &mut offs[..nt])?;
    }
    rec(
        cx,
        &t[..nt],
        |s| s.replace(hold::SO, 4, 0, &t[..nt]),
        move |c, w| c.so_set_targets(w, &t[..nt], &offs[..nt]),
    )
}
fn so_get_targets<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (n, out) = (cx.arg(0), cx.arg(1));
    if out == 0 {
        return Ok(0);
    }
    cx.probe_out(out, (n as usize).checked_mul(4).ok_or(Stop::Invalid)?)?;
    let faces = get(cx, |src, w| {
        let hs = src.range(w, hold::SO, 4, 0, n);
        faces_out(w, &hs, "ID3D11Buffer")
    })?;
    write_faces(cx, out, &faces);
    Ok(0)
}

// ---- clears

fn clear_render_target_view<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let v = cx.obj(cx.arg(0))?;
    let p = cx.arg(1);
    if p == 0 || (v.is_none() && deferred(cx)) {
        return Ok(0);
    }
    let mut b = [0u8; 16];
    cx.read(p, &mut b)?;
    let c4 = l32::f32x4(&b);
    work(cx, &[v], move |c, w| c.clear_render_target_view(w, v, c4))
}
fn clear_depth_stencil_view<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (v, flags, depth, stencil) = (
        cx.obj(cx.arg(0))?,
        cx.arg(1),
        cx.arg_f32(2),
        cx.arg(3) as u8,
    );
    if v.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[v], move |c, w| {
        c.clear_depth_stencil_view(w, v, flags, depth, stencil)
    })
}
fn clear_uav<G: Guest>(cx: &Cx<'_, G>, float: bool) -> Result<u32, Stop> {
    let v = cx.obj(cx.arg(0))?;
    let p = cx.arg(1);
    if p == 0 || (v.is_none() && deferred(cx)) {
        return Ok(0);
    }
    let mut b = [0u8; 16];
    cx.read(p, &mut b)?;
    let vals = l32::u32x4(&b);
    work(cx, &[v], move |c, w| {
        c.clear_unordered_access_view(w, v, float, vals)
    })
}
fn clear_uav_uint<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    clear_uav(cx, false)
}
fn clear_uav_float<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    clear_uav(cx, true)
}
fn copy_structure_count<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (d, o, v) = (cx.obj(cx.arg(0))?, cx.arg(1), cx.obj(cx.arg(2))?);
    if (d.is_none() || v.is_none()) && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[d, v], move |c, w| c.copy_structure_count(w, d, o, v))
}

// ---- context

fn clear_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    cx.locked(|s, w| match s {
        State::Immediate(c) => c.clear_state(w),
        State::Deferred(d) => d.clear_state(w),
    })
    .map(|()| 0)
}
fn flush<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    if deferred(cx) {
        return Ok(0);
    }
    on(cx, |c, w| c.flush(w)).map(|()| 0)
}
fn get_type<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    Ok(u32::from(deferred(cx)))
}
fn get_context_flags<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    Ok(0)
}

/// FinishCommandList(RestoreDeferredContextState, ppCommandList): the deferred context's
/// operations become a new command list (com/deferred.rs finish_command_list). A null out still
/// ends the list (its operations dropped) and returns E_POINTER, as OutRef::write does there.
fn finish_command_list<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (restore, out) = (cx.arg(0) != 0, cx.arg(1));
    if !deferred(cx) {
        if out != 0 {
            cx.guest.write_u32(out, 0)?;
        }
        return Ok(DXGI_ERROR_INVALID_CALL);
    }
    if out != 0 {
        cx.probe_out(out, 4)?;
    }
    let g = cx.guest;
    let made = cx.locked(|s, w| {
        let State::Deferred(d) = s else {
            return Err(DXGI_ERROR_INVALID_CALL);
        };
        let list = d.finish(w, restore);
        let held = list.held().to_vec();
        let made = if out == 0 {
            drop(list);
            Err(E_POINTER)
        } else {
            w.add_child(g, Kind::CommandList, Obj::CommandList(Box::new(list)))
                .map(|(_, f)| f.first)
        };
        if made.is_err() {
            for h in held {
                w.release(h);
            }
        }
        made
    })?;
    match made {
        Ok(face) => {
            // probed above; a fault now must not retry the call (the list is made)
            let _ = cx.guest.write_u32(out, face);
            Ok(0)
        }
        Err(hr) => Ok(hr),
    }
}

/// ExecuteCommandList(pCommandList, RestoreContextState): replayed on the immediate context
/// ([super::deferred::execute]) or recorded into a deferred one ([super::deferred::Def::execute]).
fn execute_command_list<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let l = cx.obj(cx.arg(0))?;
    let restore = cx.arg(1) != 0;
    cx.locked(|s, w| {
        let Some(l) = l else { return };
        let Some(Obj::CommandList(list)) = w.objs.get(l, Kind::CommandList) else {
            return;
        };
        let ops = list.ops.clone();
        match s {
            State::Immediate(c) => super::deferred::execute(c, w, &ops, restore),
            State::Deferred(d) => d.execute(w, l, ops, restore),
        }
    })
    .map(|()| 0)
}

/// SwapDeviceContextState(pState, ppPreviousState) (com.rs swap_device_context_state): a null,
/// foreign or wrong-kind state changes nothing and writes no previous state. A deferred context has
/// no state object of its own: prev is null and a given state resets it (ClearState).
fn swap_device_context_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (s, prev) = (cx.arg(0), cx.arg(1));
    if prev != 0 {
        cx.probe_out(prev, 4)?;
    }
    let state = cx.obj(s).ok().flatten();
    let g = cx.guest;
    let face = cx.locked(|st, w| match st {
        State::Deferred(d) => {
            if s != 0 {
                d.clear_state(w);
            }
            0
        }
        State::Immediate(c) => {
            let Some(state) = state.filter(|h| w.kind(*h) == Some(Kind::ContextState)) else {
                return 0;
            };
            let vtable = (prev != 0).then(|| vt("ID3DDeviceContextState"));
            super::deferred::swap_state(c, w, g, state, vtable)
        }
    })?;
    if prev != 0 {
        // probed above; a fault now must not retry the swap
        let _ = cx.guest.write_u32(prev, face);
    }
    Ok(0)
}

#[allow(dead_code, reason = "used by the transfer handlers")]
fn read_box<G: Guest>(cx: &Cx<'_, G>, p: u32) -> Result<Option<Box3>, Stop> {
    if p == 0 {
        return Ok(None);
    }
    let mut b = [0u8; Box3::SIZE as usize];
    cx.read(p, &mut b)?;
    Ok(Some(Box3::decode(&b)))
}

// ---- queries and predication

fn begin<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let a = cx.obj(cx.arg(0))?;
    if a.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[a], move |c, w| c.begin(w, a))
}

fn end<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let a = cx.obj(cx.arg(0))?;
    if a.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[a], move |c, w| {
        let teb = w.teb32;
        c.end(w, a, teb)
    })
}

/// Queries are read on the immediate context only (DXGI_ERROR_INVALID_CALL on a deferred one).
fn get_data<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    if deferred(cx) {
        return Ok(DXGI_ERROR_INVALID_CALL);
    }
    let a = cx.obj(cx.arg(0))?;
    let (data, size, flags) = (cx.arg(1), cx.arg(2), cx.arg(3));
    // com.rs get_data writes nothing unless it returns S_OK with data. The output is probed before
    // the decide without changing it (its bytes read and written back), so a poll's effects (a
    // flush, the DONOTFLUSH budget) never belong to a call that then faults and retries; a size no
    // query returns is refused under the lock without touching anything.
    if data != 0 && size != 0 && size <= super::query::DATA_MAX {
        let mut keep = [0u8; super::query::DATA_MAX as usize];
        let b = &mut keep[..size as usize];
        cx.read(data, b)?;
        cx.guest.write(data, b)?;
    }
    let teb = cx.site.teb32;
    let got = on(cx, |c, w| c.get_data(w, a, size, data != 0, flags, teb))?;
    if !got.data.is_empty() {
        // probed above; a fault now must not retry the poll
        let _ = cx.guest.write(data, &got.data);
    }
    Ok(got.hr)
}

fn set_predication<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let p = cx.obj(cx.arg(0))?;
    let value = cx.arg(1) != 0;
    rec(
        cx,
        &[p],
        |s| s.predication = (p, value),
        move |c, w| c.set_predication(w, p, value),
    )
}

fn get_predication<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (pp, pv) = (cx.arg(0), cx.arg(1));
    for p in [pp, pv] {
        if p != 0 {
            cx.probe_out(p, 4)?;
        }
    }
    let (face, value) = get(cx, |src, w| {
        let (p, v) = match src {
            Src::Imm(c) => c.predication,
            Src::Def(s) => s.predication,
        };
        let face = if pp != 0 {
            w.face_out(p, vt("ID3D11Predicate"))
        } else {
            0
        };
        (face, v)
    })?;
    out_u32(cx, pp, face);
    out_u32(cx, pv, u32::from(value));
    Ok(0)
}

// ---- ID3D11DeviceContext2 and 3 (com/dev11x.rs: no annotation listener, no hardware protection)

/// Flush1(ContextType, hEvent): a flush. The event (IDXGIDevice3::EnqueueSetEvent on GPU completion)
/// is W4's: it needs the executor's completion to set a Wine event.
fn flush1<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    flush(cx)
}

fn get_hardware_protection_state<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    if cx.arg(0) != 0 {
        cx.guest.write_u32(cx.arg(0), 0)?;
    }
    Ok(0)
}

#[cfg(test)]
mod review_tests {
    use vmmate_d3d_w64abi::{NdllCallV2, methods::METHODS, ret_code};

    use super::super::deferred_tests::{ARGS, OUT, Rig, SCRATCH};
    use crate::device::{lock_of, parts};
    use crate::table::TABLE;

    const TEB: u32 = 0x10_0000;
    const ESP: u32 = TEB + 0x800;
    const END: u32 = TEB + 0x8_0000;
    const AV: u64 = 0x5000_0010;
    const E_INVALIDARG: u32 = 0x8007_0057;
    const INVALID_CALL: u32 = 0x887a_0001;

    /// Context method name on face: Some(eax) on a return, None on the access-violation tail.
    fn raw(r: &Rig, face: u32, name: &str, args: &[u32]) -> Option<u32> {
        let id = METHODS
            .iter()
            .position(|m| m.iface.starts_with("ID3D11DeviceContext") && m.name == name)
            .unwrap() as u16;
        let mut words = vec![face];
        words.extend_from_slice(args);
        r.words(ESP + 4, &words);
        let mut c = NdllCallV2 {
            teb32: u64::from(TEB),
            esp: u64::from(ESP),
            ..Default::default()
        };
        match super::call(&r.g, id, &mut c, false).unwrap() {
            ret_code::RETURN => Some(c.eax),
            ret_code::TAIL if c.target == AV => None,
            rc => panic!("{name}: rc {rc} target {:#x}", c.target),
        }
    }

    fn peek(r: &Rig, at: u32, n: u32) -> Vec<u32> {
        (0..n).map(|k| r.g.peek_u32(at + 4 * k)).collect()
    }

    fn rtv(r: &Rig) -> u32 {
        r.words(SCRATCH, &[8, 8, 1, 1, 28, 1, 0, 0, 0x28, 0, 0]);
        let t = crate::resource::create_texture(&TABLE, &r.g, r.dev.device, 2, SCRATCH, 0, OUT);
        assert_eq!(t, Ok(0));
        let tex = r.g.peek_u32(OUT);
        let v = crate::views::create_render_target_view(&TABLE, &r.g, r.dev.device, tex, 0, OUT);
        assert_eq!(v, Ok(0));
        r.g.peek_u32(OUT)
    }

    #[test]
    fn a_faulting_uav_out_takes_no_render_target_reference() {
        let r = Rig::new();
        let i = r.imm();
        let v = rtv(&r);
        r.words(ARGS, &[v]);
        assert!(raw(&r, i, "OMSetRenderTargets", &[1, ARGS, 0]).is_some());
        let refs = r.count(v);
        let uavs = END - 4;
        r.g.protect(uavs, 4);
        let get = "OMGetRenderTargetsAndUnorderedAccessViews";
        assert_eq!(raw(&r, i, get, &[1, OUT, 0, 0, 1, uavs]), None);
        assert_eq!(r.count(v), refs, "no reference without its face written");
        assert_eq!(raw(&r, i, get, &[1, OUT, 0, 0, 1, ARGS + 0x10]), Some(0));
        assert_eq!((r.g.peek_u32(OUT), r.g.peek_u32(ARGS + 0x10)), (v, 0));
        assert_eq!(r.count(v), refs + 1);
    }

    #[test]
    fn get_data_leaves_the_buffer_alone_unless_it_answers() {
        let r = Rig::new();
        let i = r.imm();
        r.words(SCRATCH, &[0, 0]);
        let made = crate::queries::create_query(&TABLE, &r.g, r.dev.device, SCRATCH, OUT);
        assert_eq!(made, Ok(0));
        let q = r.g.peek_u32(OUT);
        let data = ARGS + 0x40;
        r.words(data, &[0xdead_beef; 2]);
        assert_eq!(raw(&r, i, "GetData", &[q, data, 4, 0]), Some(INVALID_CALL));
        assert!(raw(&r, i, "End", &[q]).is_some());
        assert_eq!(raw(&r, i, "GetData", &[q, data, 8, 0]), Some(E_INVALIDARG));
        // a size no query returns is refused without touching memory past the arena
        assert_eq!(
            raw(&r, i, "GetData", &[q, END - 4, 0x1000, 0]),
            Some(E_INVALIDARG)
        );
        assert_eq!(peek(&r, data, 2), [0xdead_beef; 2]);
        let ro = END - 8;
        r.g.protect(ro, 4);
        assert_eq!(raw(&r, i, "GetData", &[q, ro, 4, 0]), None);
        match raw(&r, i, "GetData", &[q, data, 4, 0]) {
            Some(0) => assert_eq!(peek(&r, data, 2), [1, 0xdead_beef]),
            Some(1) => assert_eq!(peek(&r, data, 2), [0xdead_beef; 2]),
            other => panic!("{other:?}"),
        }
        assert!(
            (0..=0x20).all(|k| super::super::query::data_size(k) <= super::super::query::DATA_MAX)
        );
    }

    #[test]
    fn getters_past_the_limits_zero_fill_without_app_sized_work() {
        let r = Rig::new();
        let i = r.imm();
        let cb = r.buffer(256, 0x4);
        let vb = r.buffer(256, 0x1);
        r.words(ARGS, &[cb]);
        assert!(raw(&r, i, "VSSetConstantBuffers", &[13, 1, ARGS]).is_some());
        let out = SCRATCH + 0x200;
        r.words(out, &[!0; 8]);
        assert_eq!(raw(&r, i, "VSGetConstantBuffers", &[12, 8, out]), Some(0));
        assert_eq!(peek(&r, out, 8), [0, cb, 0, 0, 0, 0, 0, 0]);
        let (pf, pn) = (out + 0x40, out + 0x80);
        r.words(pf, &[!0; 32]);
        assert_eq!(
            raw(&r, i, "VSGetConstantBuffers1", &[12, 8, 0, pf, pn]),
            Some(0)
        );
        assert_eq!(peek(&r, pf, 8), [0; 8]);
        assert_eq!(peek(&r, pn, 8), [0, 16, 0, 0, 0, 0, 0, 0]);
        r.words(out, &[!0; 4]);
        assert_eq!(
            raw(&r, i, "VSGetConstantBuffers", &[0xffff_fff0, 4, out]),
            Some(0)
        );
        assert_eq!(peek(&r, out, 4), [0; 4]);
        // a count no guest holds faults in the probe instead of allocating
        assert_eq!(
            raw(&r, i, "VSGetConstantBuffers", &[0, 0x4000_0000, out]),
            None
        );

        r.words(ARGS, &[vb, 16, 4]);
        let set = [15, 1, ARGS, ARGS + 4, ARGS + 8];
        assert!(raw(&r, i, "IASetVertexBuffers", &set).is_some());
        let (b, s, o) = (out, out + 0x10, out + 0x20);
        r.words(out, &[!0; 12]);
        assert_eq!(raw(&r, i, "IAGetVertexBuffers", &[14, 4, b, s, o]), Some(0));
        assert_eq!(peek(&r, b, 4), [0, vb, 0, 0]);
        assert_eq!(peek(&r, s, 4), [0, 16, 0, 0]);
        assert_eq!(peek(&r, o, 4), [0, 4, 0, 0]);

        let vp = [0.0f32, 0.0, 640.0, 480.0, 0.0, 1.0].map(f32::to_bits);
        r.words(ARGS + 0x40, &vp);
        assert!(raw(&r, i, "RSSetViewports", &[1, ARGS + 0x40]).is_some());
        r.words(ARGS, &[20]);
        r.words(out, &[!0; 120]);
        assert_eq!(raw(&r, i, "RSGetViewports", &[ARGS, out]), Some(0));
        assert_eq!(r.g.peek_u32(ARGS), 1);
        assert_eq!(peek(&r, out, 6), vp);
        assert_eq!(peek(&r, out + 24, 114), [0; 114]);
    }

    #[test]
    fn a_device_without_its_recorder_keeps_the_context_state() {
        let r = Rig::new();
        let i = r.imm();
        assert!(raw(&r, i, "IASetPrimitiveTopology", &[4]).is_some());
        let take = |back: Option<_>| {
            let mut g = lock_of(&TABLE, r.dev.device).unwrap().unwrap();
            let rec = &mut parts(&mut g).unwrap().0.recorder;
            match back {
                Some(b) => {
                    *rec = Some(b);
                    None
                }
                None => rec.take(),
            }
        };
        let rec = take(None);
        assert!(rec.is_some());
        r.words(OUT, &[9]);
        assert!(raw(&r, i, "IAGetPrimitiveTopology", &[OUT]).is_some());
        assert_eq!(r.g.peek_u32(OUT), 0, "probed, never answered");
        take(rec);
        r.words(OUT, &[0]);
        assert_eq!(raw(&r, i, "IAGetPrimitiveTopology", &[OUT]), Some(0));
        assert_eq!(r.g.peek_u32(OUT), 4);
    }
}
