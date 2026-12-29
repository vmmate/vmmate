//! Command lists and bundles: recording (`D12List`) and replay onto the device's D3D11
//! immediate context at `ExecuteCommandLists` (`Replay`).
//!
//! D3D12 semantics kept by the replay:
//! - descriptor tables, root CBVs and vertex/index buffer views are resolved when a draw or
//!   dispatch executes, from the heap contents at that moment (descriptors are read at
//!   execution); render target and depth-stencil handles are read at record time (as D3D12
//!   specifies for OMSetRenderTargets and the clears);
//! - upload-heap memory is copied to the GPU per use, at most once per range per
//!   ExecuteCommandLists: the app's writes before Execute are what the GPU reads;
//! - readbacks (copies into readback-heap buffers) complete within the Execute;
//! - barriers are no-ops: the D3D11 executor tracks hazards itself.

use std::collections::HashSet;

use vmmate_d3d12::layout::{
    Binding, HEAP_TABLE, HEAP_TABLES, MAX_CBV, MAX_SAMPLER, MAX_SRV, MAX_UAV, NO_SLOT, Src, Stage,
    StageBind, stage_index, visible,
};
use vmmate_d3d12::ranges::buffer_box;
use vmmate_d3d12::rootsig::{RangeKind, ViewKind};

use super::*;

/// A copy location (D3D12_TEXTURE_COPY_LOCATION).
#[derive(Clone)]
pub(crate) enum Loc {
    Sub(Arc<ResInner>, u32),
    Placed(Arc<ResInner>, D3D12_PLACED_SUBRESOURCE_FOOTPRINT),
}

#[derive(Clone)]
pub(crate) enum Cmd {
    Pso(Option<Arc<PsoInner>>),
    /// SetDescriptorHeaps: the shader-visible CBV/SRV/UAV and sampler heaps (SM 6.6
    /// dynamic resources index them directly).
    Heaps(Option<Arc<HeapInner>>, Option<Arc<HeapInner>>),
    RootSig {
        compute: bool,
        sig: Option<Arc<RootSigInner>>,
    },
    Table {
        compute: bool,
        param: u32,
        handle: u64,
    },
    Consts {
        compute: bool,
        param: u32,
        offset: u32,
        values: Vec<u32>,
    },
    RootView {
        compute: bool,
        param: u32,
        va: u64,
    },
    Topology(D3D_PRIMITIVE_TOPOLOGY),
    Viewports(Vec<D3D11_VIEWPORT>),
    Scissors(Vec<RECT>),
    BlendFactor([f32; 4]),
    StencilRef(u32),
    /// OMSetDepthBounds (the replay applies it only when DepthBoundsTestSupported is TRUE).
    DepthBounds(f32, f32),
    VertexBuffers {
        start: u32,
        views: Vec<D3D12_VERTEX_BUFFER_VIEW>,
    },
    IndexBuffer(Option<D3D12_INDEX_BUFFER_VIEW>),
    Targets(
        Vec<Option<ID3D11RenderTargetView>>,
        Option<ID3D11DepthStencilView>,
    ),
    ClearRtv(ID3D11RenderTargetView, [f32; 4]),
    ClearRtvRects(ID3D11RenderTargetView, [f32; 4], Box<[[u32; 4]]>),
    ClearDsv(ID3D11DepthStencilView, u32, f32, u8),
    ClearDsvRects(ID3D11DepthStencilView, u32, f32, u8, Box<[[u32; 4]]>),
    ClearUavFloat(ID3D11UnorderedAccessView, [f32; 4]),
    ClearUavUint(ID3D11UnorderedAccessView, [u32; 4]),
    Draw(u32, u32, u32, u32),
    DrawIndexed(u32, u32, u32, i32, u32),
    Dispatch(u32, u32, u32),
    /// DispatchMesh (VMMATE_D3D12_MESH): thread-group counts.
    DispatchMesh(u32, u32, u32),
    CopyBuffer {
        dst: Arc<ResInner>,
        dst_off: u64,
        src: Arc<ResInner>,
        src_off: u64,
        n: u64,
    },
    CopyTexture {
        dst: Loc,
        at: [u32; 3],
        src: Loc,
        sbox: Option<D3D12_BOX>,
    },
    CopyResource(Arc<ResInner>, Arc<ResInner>),
    Resolve(Arc<ResInner>, u32, Arc<ResInner>, u32, DXGI_FORMAT),
    /// DiscardResource of every subresource (the executor may skip storing / loading it).
    Discard(Arc<ResInner>),
    /// A render pass's DISCARD access of one of its views (`VMMATE_D3D12_PASS_ACCESS`): DiscardView
    /// of the RTV or DSV, so the executor loads or stores just that view with DontCare.
    DiscardView(ID3D11View),
    /// A MetalFX upscale recorded by the FFX / NGX front ends (com/upscale.rs).
    Upscale(Arc<UpscaleJob>),
    Bundle(Arc<Vec<Cmd>>),
    Indirect {
        sig: Arc<vmmate_d3d12::indirect::Signature>,
        max: u32,
        args: Arc<ResInner>,
        off: u64,
        count: Option<(Arc<ResInner>, u64)>,
    },
    Timestamp(Arc<QueryHeapInner>, u32),
    /// Occlusion queries counted by the GPU: Begin (binary) and End of
    /// query `i` of a heap with cells, and ResolveQueryData of such a heap (the GPU copies
    /// its cells).
    OcclusionBegin(Arc<QueryHeapInner>, u32, bool),
    OcclusionEnd(Arc<QueryHeapInner>, u32, bool),
    ResolveOcclusion {
        heap: Arc<QueryHeapInner>,
        start: u32,
        n: u32,
        dst: Arc<ResInner>,
        off: u64,
        /// "visible" for the resolved type (a destination the GPU cannot write).
        visible: u64,
        /// BINARY_OCCLUSION queries (the native path's record names the type).
        binary: bool,
    },
    ResolveTimestamps {
        heap: Arc<QueryHeapInner>,
        start: u32,
        n: u32,
        dst: Arc<ResInner>,
        off: u64,
        /// Occlusion queries: this value for every query instead of the heap's timestamps.
        fill: Option<u64>,
    },
    /// SOSetTargets (`VMMATE_D3D12_SO=1`, `crate::so12`): slots `start`.. get the views (None:
    /// unbound).
    SoSet(u32, u32, Option<Vec<crate::so12::View>>),
    /// BeginQuery / EndQuery of an SO statistics query (stream 0): the GPU's statistics words to
    /// this byte of the heap's buffer.
    SoQuery(Arc<QueryHeapInner>, u64),
    /// ResolveQueryData of `n` SO statistics queries from byte `src_off` of the heap's buffer
    /// (`zero`: streams 1-3, which nothing writes).
    SoResolve {
        heap: Arc<QueryHeapInner>,
        src_off: u64,
        n: u32,
        dst: Arc<ResInner>,
        off: u64,
        zero: bool,
    },
    /// SetPredication: the 64-bit predicate at (buffer, offset) and the op; None turns
    /// predication off.
    Predicate(Option<(Arc<ResInner>, u64)>, D3D12_PREDICATION_OP),
    /// ResourceBarrier / Barrier (recorded only for native lists: the replay ignores
    /// them, the D3D11 executor tracks hazards itself).
    Barriers(Vec<Bar>),
    Barriers12(Vec<Bar12>),
    /// BeginRenderPass with its D3D12_RENDER_PASS_FLAGS, and EndRenderPass (native lists only;
    /// the replay ignores both).
    PassBegin(u32),
    PassEnd,
}

/// A recorded legacy barrier: its resources' executor ids are filled in at serialisation.
#[derive(Clone)]
pub(crate) struct Bar {
    pub(crate) b: vmmate_gpucmd::cmd12::Barrier,
    pub(crate) res: Option<Arc<ResInner>>,
    pub(crate) after: Option<Arc<ResInner>>,
}

/// A recorded enhanced barrier (its texture or buffer, none for a global one).
#[derive(Clone)]
pub(crate) struct Bar12 {
    pub(crate) b: vmmate_gpucmd::cmd12::Barrier12,
    pub(crate) res: Option<Arc<ResInner>>,
}

/// Commands D3D12 predication skips (SetPredication docs: draws, dispatches, ExecuteIndirect,
/// clears, copies and resolves).
fn predicated(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Draw(..)
            | Cmd::DrawIndexed(..)
            | Cmd::Dispatch(..)
            | Cmd::DispatchMesh(..)
            | Cmd::Indirect { .. }
            | Cmd::ClearRtv(..)
            | Cmd::ClearRtvRects(..)
            | Cmd::ClearDsv(..)
            | Cmd::ClearDsvRects(..)
            | Cmd::ClearUavFloat(..)
            | Cmd::ClearUavUint(..)
            | Cmd::CopyBuffer { .. }
            | Cmd::CopyTexture { .. }
            | Cmd::CopyResource(..)
            | Cmd::Resolve(..)
    )
}

/// What an occlusion query resolves to while samples are not counted: "visible". A sample
/// count of a 4K frame at 2x MSAA for OCCLUSION (any positive count reads as visible), 1 for
/// BINARY_OCCLUSION (its only "visible" value).
fn occlusion_visible(t: D3D12_QUERY_TYPE) -> u64 {
    if t == D3D12_QUERY_TYPE_BINARY_OCCLUSION {
        1
    } else {
        3840 * 2160 * 2
    }
}

/// Recorded commands, shared with the queue thread that replays them.
/// A closed list's commands, and its native close when it went to the executor.
pub(crate) struct Cmds(
    pub(crate) Vec<Cmd>,
    pub(crate) Option<crate::d12lists::Closed12>,
);

/// A recorded upscale: the front end's executor context id, its resources and settings.
pub(crate) struct UpscaleJob {
    /// The executor `context` was made on (checked against the list's device when recorded).
    pub(crate) gpu: crate::com::Gpu,
    pub(crate) context: u32,
    pub(crate) color: Option<Arc<ResInner>>,
    pub(crate) depth: Option<Arc<ResInner>>,
    pub(crate) motion: Option<Arc<ResInner>>,
    pub(crate) exposure: Option<Arc<ResInner>>,
    pub(crate) reactive: Option<Arc<ResInner>>,
    pub(crate) output: Option<Arc<ResInner>>,
    pub(crate) params: vmmate_gpucmd::cmd::UpscaleParams,
}

/// A recorded command's kind (diagnostics).
fn cmd_name(c: &Cmd) -> &'static str {
    match c {
        Cmd::Targets(..) => "OMSetRenderTargets",
        Cmd::ClearRtv(..) | Cmd::ClearRtvRects(..) => "ClearRenderTargetView (not the pass's)",
        Cmd::ClearDsv(..) | Cmd::ClearDsvRects(..) => "ClearDepthStencilView (not the pass's)",
        Cmd::ClearUavFloat(..) | Cmd::ClearUavUint(..) => "ClearUnorderedAccessView",
        Cmd::Dispatch(..) => "Dispatch",
        Cmd::CopyBuffer { .. } | Cmd::CopyTexture { .. } | Cmd::CopyResource(..) => "a copy",
        Cmd::Resolve(..) => "ResolveSubresource (subresource != 0)",
        Cmd::Bundle(..) => "ExecuteBundle",
        Cmd::Indirect { .. } => "ExecuteIndirect",
        Cmd::ResolveTimestamps { .. } | Cmd::ResolveOcclusion { .. } => "ResolveQueryData",
        _ => "another command",
    }
}

/// The commands from a pass's OMSetRenderTargets up to the next ResolveSubresource as short
/// tokens (resolve-hint diagnostics, logged once): `T<rts>[d]` targets (`T-` none), `D` draws,
/// `X` dispatches, `C` clears, `Y` copies, `R` the resolve, `.` state.
fn hint_trace(rts: &[Option<ID3D11RenderTargetView>], dsv: bool, rest: &[Cmd]) -> String {
    let mut out = format!(
        "T{}{} ",
        rts.iter().flatten().count(),
        if dsv { "d" } else { "" }
    );
    let mut last = ' ';
    for c in rest.iter().take(400) {
        let t = match c {
            Cmd::Targets(v, d) => {
                let n = v.iter().flatten().count();
                last = ' ';
                out.push_str(&if n == 0 && d.is_none() {
                    " T- ".to_string()
                } else {
                    format!(" T{n}{} ", if d.is_some() { "d" } else { "" })
                });
                continue;
            }
            Cmd::Draw(..) | Cmd::DrawIndexed(..) | Cmd::DispatchMesh(..) => 'D',
            Cmd::Dispatch(..) | Cmd::Indirect { .. } => 'X',
            Cmd::ClearRtv(..)
            | Cmd::ClearRtvRects(..)
            | Cmd::ClearDsv(..)
            | Cmd::ClearDsvRects(..)
            | Cmd::ClearUavFloat(..)
            | Cmd::ClearUavUint(..) => 'C',
            Cmd::CopyBuffer { .. } | Cmd::CopyTexture { .. } | Cmd::CopyResource(..) => 'Y',
            Cmd::Discard(..) | Cmd::DiscardView(..) => 'd',
            Cmd::Bundle(..) => 'B',
            Cmd::Resolve(..) => {
                out.push_str(" R");
                break;
            }
            _ => '.',
        };
        // runs of state collapse to one '.'
        if !(t == '.' && last == '.') {
            out.push(t);
        }
        last = t;
    }
    out
}

/// How far a resolve-hint look-ahead reads past an OMSetRenderTargets (commands; a Godot
/// Forward+ main pass is a few hundred). Bounds the cost of one look-ahead.
const HINT_LOOKAHEAD: usize = 4096;

/// The last resolve-hint look-ahead of a list replay: it covered commands up to `end` (the
/// index it stopped at), and every bound OMSetRenderTargets before `end` re-binds the same
/// attachments (any other stops the look-ahead), so it gets the same answer without a new
/// scan. An engine that re-binds its targets per draw would otherwise scan the rest of the
/// list at every draw (O(n^2) view comparisons).
#[derive(Default)]
struct HintMemo {
    end: usize,
    hint: Option<(u32, u32, u32)>,
}

impl HintMemo {
    /// The hint for an OMSetRenderTargets at command `i` (`bound`: it binds a target);
    /// `scan` runs the look-ahead and returns (commands covered after `i`, hint).
    fn at(
        &mut self,
        i: usize,
        bound: bool,
        scan: impl FnOnce() -> (usize, Option<(u32, u32, u32)>),
    ) -> Option<(u32, u32, u32)> {
        if i < self.end {
            // an unbind inside the covered range (the pass ended): no hint for it
            return if bound { self.hint } else { None };
        }
        let (covered, hint) = scan();
        self.end = i + 1 + covered;
        self.hint = hint;
        hint
    }
}

/// Render-pass DISCARD accesses become view discards (`VMMATE_D3D12_PASS_ACCESS`, BET-GPU memo S1a):
/// `1` on, `0` off, anything else (unset included) [`PASS_ACCESS_DEFAULT`].
pub(crate) const PASS_ACCESS_DEFAULT: bool = true;

pub(crate) fn pass_access_value(v: Option<&str>) -> bool {
    match v {
        Some("0") => false,
        Some("1") => true,
        _ => PASS_ACCESS_DEFAULT,
    }
}

pub(crate) fn pass_access_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| pass_access_value(std::env::var("VMMATE_D3D12_PASS_ACCESS").ok().as_deref()))
}

/// A depth-stencil view is discarded only as a whole (DiscardView drops both planes): when its
/// depth access is DISCARD and its stencil access is too, or the format has no stencil plane
/// (whose access, usually NO_ACCESS, then names nothing). NO_ACCESS on a plane that exists keeps
/// the view: that plane's contents must survive the pass.
pub(crate) fn dsv_discard(depth: bool, stencil: bool, has_stencil: bool) -> bool {
    depth && (stencil || !has_stencil)
}

/// `Ext::ResolveHint` (`VMMATE_D3D12_RESOLVE_HINT=0`: off).
fn resolve_hints_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_RESOLVE_HINT").is_ok_and(|v| v == "0"))
}

// SAFETY: the COM objects inside are our own free-threaded D3D11 objects; a recorded list is
// immutable once closed.
unsafe impl Send for Cmds {}
// SAFETY: as above.
unsafe impl Sync for Cmds {}

/// ID3D12GraphicsCommandList1..10 (one vtable, windows-rs parents): engines ask
/// CreateCommandList for a later interface (DGS master samples); see `list.rs` list1..
#[implement(ID3D12GraphicsCommandList10)]
pub(crate) struct D12List {
    device: ID3D12Device,
    ty: D3D12_COMMAND_LIST_TYPE,
    open: Mutex<Option<Vec<Cmd>>>,
    closed: Mutex<Option<Arc<Cmds>>>,
    /// BeginRenderPass's ending resolves, recorded at EndRenderPass.
    pass_end: Mutex<Vec<Cmd>>,
    /// Its device's `Core::runs12`.
    runs12: bool,
    /// Its executor id and generation, and the allocator it records into (native lists).
    list12: crate::d12lists::List12,
    alloc: Mutex<Option<Arc<crate::d12lists::Alloc12>>>,
    private: Private,
}

object12_hooks!(D12List_Impl);

impl D12List {
    pub(crate) fn create(
        device: ID3D12Device,
        ty: D3D12_COMMAND_LIST_TYPE,
        pso: Option<&ID3D12PipelineState>,
        alloc: Option<&ID3D12CommandAllocator>,
    ) -> ID3D12GraphicsCommandList {
        let mut cmds = Vec::new();
        if let Some(p) = pso_inner(pso) {
            cmds.push(Cmd::Pso(Some(p)));
        }
        let core = device
            .cast_object_ref::<D12Device>()
            .ok()
            .map(|d| d.core.clone());
        let runs12 = core.as_ref().is_some_and(|c| c.runs12);
        let id = match &core {
            Some(c) if runs12 => rec(&c.gpu, |r| r.mint12()).unwrap_or(0),
            _ => 0,
        };
        let l = D12List {
            device,
            ty,
            runs12,
            list12: crate::d12lists::List12::new(id),
            alloc: Mutex::new(alloc12(alloc)),
            open: Mutex::new(Some(cmds)),
            closed: Mutex::new(None),
            pass_end: Mutex::new(Vec::new()),
            private: Private::default(),
        };
        let leaf: ID3D12GraphicsCommandList10 = l.into();
        leaf.into()
    }

    /// The commands of a closed list.
    pub(crate) fn recorded(&self) -> Option<Arc<Cmds>> {
        self.closed.lock().ok()?.clone()
    }
}

/// An allocator's native-list arena (ours; another implementation's is none).
fn alloc12(a: Option<&ID3D12CommandAllocator>) -> Option<Arc<crate::d12lists::Alloc12>> {
    a.and_then(|a| a.cast_object_ref::<D12Allocator>().ok())
        .map(|a| a.inner.clone())
}

fn pso_inner(p: Option<&ID3D12PipelineState>) -> Option<Arc<PsoInner>> {
    p.and_then(|p| p.cast_object_ref::<D12Pso>().ok())
        .map(|p| p.inner.clone())
}

fn res(r: Ref<ID3D12Resource>) -> Option<Arc<ResInner>> {
    r.as_ref()
        .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
        .map(|r| r.inner.clone())
}

/// A render pass's RESOLVE ending access as whole-subresource resolves (others: nothing to do
/// at the end; a partial-rectangle resolve is dropped with a log).
fn pass_resolve(e: &D3D12_RENDER_PASS_ENDING_ACCESS, out: &mut Vec<Cmd>) {
    if e.Type != D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_RESOLVE {
        return;
    }
    // SAFETY: RESOLVE selects the Resolve member.
    let r = unsafe { &e.Anonymous.Resolve };
    let (Some(src), Some(dst)) = (
        r.pSrcResource
            .as_ref()
            .and_then(|x| x.cast_object_ref::<D12Resource>().ok()),
        r.pDstResource
            .as_ref()
            .and_then(|x| x.cast_object_ref::<D12Resource>().ok()),
    ) else {
        return;
    };
    if r.pSubresourceParameters.is_null() || r.SubresourceCount == 0 {
        return;
    }
    // SAFETY: SubresourceCount parameters per the API (capped: one per array slice and mip).
    let subs = unsafe {
        std::slice::from_raw_parts(
            r.pSubresourceParameters,
            r.SubresourceCount.min(4096) as usize,
        )
    };
    for p in subs {
        if p.DstX != 0
            || p.DstY != 0
            || r.ResolveMode != D3D12_RESOLVE_MODE_AVERAGE
            || !whole_rect(&src.inner.desc, p.SrcSubresource, &p.SrcRect)
        {
            once12("render pass resolve: only whole-subresource AVERAGE resolves: dropped");
            continue;
        }
        out.push(Cmd::Resolve(
            dst.inner.clone(),
            p.DstSubresource,
            src.inner.clone(),
            p.SrcSubresource,
            r.Format,
        ));
    }
}

/// `rect` covers all of subresource `sub` of texture `d` (a render pass resolve's SrcRect; the
/// replay resolves whole subresources only).
fn whole_rect(d: &D3D12_RESOURCE_DESC, sub: u32, rect: &RECT) -> bool {
    let mips = u32::from(d.MipLevels.max(1));
    let mip = sub % mips;
    let w = (d.Width >> mip).max(1);
    let h = u64::from((d.Height >> mip).max(1));
    rect.left == 0
        && rect.top == 0
        && u64::try_from(rect.right).is_ok_and(|r| r >= w)
        && u64::try_from(rect.bottom).is_ok_and(|b| b >= h)
}

/// # Safety
/// `l` is a valid copy location (API contract).
unsafe fn loc(l: *const D3D12_TEXTURE_COPY_LOCATION) -> Option<Loc> {
    // SAFETY: caller contract.
    let l = unsafe { l.as_ref() }?;
    let r = (*l.pResource)
        .as_ref()?
        .cast_object_ref::<D12Resource>()
        .ok()?
        .inner
        .clone();
    // SAFETY: the union member read is the one `Type` selects.
    Some(unsafe {
        if l.Type == D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT {
            Loc::Placed(r, l.Anonymous.PlacedFootprint)
        } else {
            Loc::Sub(r, l.Anonymous.SubresourceIndex)
        }
    })
}

/// # Safety
/// When `nrects > 0` and `rects` is non-null, `rects` points to `nrects` rectangles per the API.
unsafe fn clear_rects_input(nrects: u32, rects: *const RECT) -> Option<Vec<[i32; 4]>> {
    if nrects == 0 || rects.is_null() {
        return None;
    }
    if nrects > 65536 {
        once12("a clear with more than 65536 rectangles: the rest stay uncleared");
    }
    // SAFETY: caller contract (`nrects` rectangles, capped as other list arrays).
    let s = unsafe { std::slice::from_raw_parts(rects, nrects.min(65536) as usize) };
    Some(
        s.iter()
            .map(|r| [r.left, r.top, r.right, r.bottom])
            .collect(),
    )
}

impl D12List_Impl {
    /// The device core this list records for (the FFX / NGX front ends' executor).
    pub(crate) fn core(&self) -> Option<Arc<Core>> {
        self.device
            .cast_object_ref::<D12Device>()
            .ok()
            .map(|d| d.core.clone())
    }
    pub(crate) fn push(&self, c: Cmd) {
        if let Ok(mut o) = self.open.lock() {
            match o.as_mut() {
                Some(v) => v.push(c),
                None => once12("a command recorded into a closed command list was dropped"),
            }
        }
    }
    pub(crate) fn get_device(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        parent(&self.device, riid, pp)
    }
    pub(crate) fn get_type(&self) -> D3D12_COMMAND_LIST_TYPE {
        self.ty
    }
    pub(crate) fn close(&self) -> Result<()> {
        let cmds = self
            .open
            .lock()
            .map_err(|_| Error::from(E_FAIL))?
            .take()
            .ok_or(Error::from(E_FAIL))?;
        let mut native = None;
        if crate::d12native::enabled()
            && self.ty != D3D12_COMMAND_LIST_TYPE_BUNDLE
            && let Some(core) = self.core()
        {
            let mut r = match core.native12.dev.off() {
                Some(c) => Err(c),
                None => super::native12::classify(self.ty, &cmds, core.caps12),
            };
            // a native executor: the list's Cmd12 records go into its allocator's arena now
            let alloc = if self.runs12 && r.is_ok() {
                self.alloc.lock().ok().and_then(|a| a.clone())
            } else {
                None
            };
            if r.is_ok()
                && let Some(alloc) = alloc
            {
                let write = |w: &mut crate::d12arena::ListWriter<'_>| {
                    super::native12::serialise(&core, &cmds, w)
                        .map(|()| super::native12::psos12(&cmds))
                };
                match crate::d12lists::close(
                    &core.native12,
                    &alloc,
                    &self.list12,
                    &super::native12::GpuRec(&core.gpu),
                    write,
                ) {
                    Ok(c) => native = c,
                    Err(c) => r = Err(c),
                }
            }
            if let Some(line) = core.native12.dev.note(r) {
                log12(&line);
            }
        }
        *self.closed.lock().map_err(|_| Error::from(E_FAIL))? = Some(Arc::new(Cmds(cmds, native)));
        Ok(())
    }
    pub(crate) fn reset(
        &self,
        alloc: Ref<ID3D12CommandAllocator>,
        pso: Ref<ID3D12PipelineState>,
    ) -> Result<()> {
        if self.runs12 {
            self.list12.reset();
            if let Ok(mut a) = self.alloc.lock() {
                *a = alloc12(alloc.as_ref());
            }
        }
        let mut cmds = Vec::new();
        if let Some(p) = pso_inner(pso.as_ref()) {
            cmds.push(Cmd::Pso(Some(p)));
        }
        *self.open.lock().map_err(|_| Error::from(E_FAIL))? = Some(cmds);
        *self.closed.lock().map_err(|_| Error::from(E_FAIL))? = None;
        if let Ok(mut e) = self.pass_end.lock() {
            e.clear();
        }
        Ok(())
    }
    pub(crate) fn clear_state(&self, pso: Ref<ID3D12PipelineState>) {
        self.push(Cmd::Pso(pso_inner(pso.as_ref())));
    }
    pub(crate) fn draw_instanced(&self, v: u32, i: u32, sv: u32, si: u32) {
        self.push(Cmd::Draw(v, i, sv, si));
    }
    pub(crate) fn draw_indexed_instanced(&self, n: u32, i: u32, si: u32, bv: i32, sinst: u32) {
        self.push(Cmd::DrawIndexed(n, i, si, bv, sinst));
    }
    pub(crate) fn dispatch(&self, x: u32, y: u32, z: u32) {
        self.push(Cmd::Dispatch(x, y, z));
    }
    /// ID3D12GraphicsCommandList6::DispatchMesh (with a mesh pipeline, VMMATE_D3D12_MESH).
    pub(crate) fn dispatch_mesh(&self, x: u32, y: u32, z: u32) {
        self.push(Cmd::DispatchMesh(x, y, z));
    }
    pub(crate) fn copy_buffer_region(
        &self,
        dst: Ref<ID3D12Resource>,
        dst_off: u64,
        src: Ref<ID3D12Resource>,
        src_off: u64,
        n: u64,
    ) {
        if let (Some(dst), Some(src)) = (res(dst), res(src)) {
            self.push(Cmd::CopyBuffer {
                dst,
                dst_off,
                src,
                src_off,
                n,
            });
        }
    }
    pub(crate) fn copy_texture_region(
        &self,
        dst: *const D3D12_TEXTURE_COPY_LOCATION,
        x: u32,
        y: u32,
        z: u32,
        src: *const D3D12_TEXTURE_COPY_LOCATION,
        sbox: *const D3D12_BOX,
    ) {
        // SAFETY: valid locations and box (or null) per the API.
        let (d, s, b) = unsafe { (loc(dst), loc(src), sbox.as_ref().copied()) };
        if let (Some(dst), Some(src)) = (d, s) {
            self.push(Cmd::CopyTexture {
                dst,
                at: [x, y, z],
                src,
                sbox: b,
            });
        }
    }
    pub(crate) fn copy_resource(&self, dst: Ref<ID3D12Resource>, src: Ref<ID3D12Resource>) {
        if let (Some(d), Some(s)) = (res(dst), res(src)) {
            self.push(Cmd::CopyResource(d, s));
        }
    }
    pub(crate) fn resolve_subresource(
        &self,
        dst: Ref<ID3D12Resource>,
        dsub: u32,
        src: Ref<ID3D12Resource>,
        ssub: u32,
        f: DXGI_FORMAT,
    ) {
        if let (Some(d), Some(s)) = (res(dst), res(src)) {
            self.push(Cmd::Resolve(d, dsub, s, ssub, f));
        }
    }
    pub(crate) fn ia_set_primitive_topology(&self, t: D3D_PRIMITIVE_TOPOLOGY) {
        self.push(Cmd::Topology(t));
    }
    pub(crate) fn rs_set_viewports(&self, n: u32, v: *const D3D12_VIEWPORT) {
        if v.is_null() {
            return;
        }
        // SAFETY: `n` viewports per the API; D3D12_VIEWPORT and D3D11_VIEWPORT share a layout.
        let s =
            unsafe { std::slice::from_raw_parts(v.cast::<D3D11_VIEWPORT>(), n.min(16) as usize) };
        self.push(Cmd::Viewports(s.to_vec()));
    }
    pub(crate) fn rs_set_scissor_rects(&self, n: u32, r: *const RECT) {
        if r.is_null() {
            return;
        }
        // SAFETY: `n` rectangles per the API.
        let s = unsafe { std::slice::from_raw_parts(r, n.min(16) as usize) };
        self.push(Cmd::Scissors(s.to_vec()));
    }
    pub(crate) fn om_set_blend_factor(&self, f: *const f32) {
        let v = if f.is_null() {
            [1.0; 4]
        } else {
            // SAFETY: four floats per the API.
            unsafe { *f.cast::<[f32; 4]>() }
        };
        self.push(Cmd::BlendFactor(v));
    }
    pub(crate) fn om_set_stencil_ref(&self, r: u32) {
        self.push(Cmd::StencilRef(r));
    }
    pub(crate) fn set_pipeline_state(&self, p: Ref<ID3D12PipelineState>) {
        self.push(Cmd::Pso(pso_inner(p.as_ref())));
    }
    pub(crate) fn resource_barrier(&self, n: u32, b: *const D3D12_RESOURCE_BARRIER) {
        if !self.runs12 || b.is_null() || n == 0 {
            return;
        }
        // SAFETY: `n` barriers per the API (checked non-null).
        let bs = unsafe { std::slice::from_raw_parts(b, n.min(65536) as usize) };
        self.push(Cmd::Barriers(
            bs.iter().filter_map(super::native12::bar).collect(),
        ));
    }
    pub(crate) fn execute_bundle(&self, b: Ref<ID3D12GraphicsCommandList>) {
        if let Some(c) = b
            .as_ref()
            .and_then(|b| b.cast_object_ref::<D12List>().ok())
            .and_then(|b| b.recorded())
        {
            self.push(Cmd::Bundle(Arc::new(c.0.clone())));
        }
    }
    pub(crate) fn set_descriptor_heaps(&self, n: u32, h: *const Option<ID3D12DescriptorHeap>) {
        // tables resolve their GPU handles to heaps directly; SM 6.6 dynamic resources read
        // the heaps set here
        if h.is_null() || n > 2 {
            return;
        }
        // SAFETY: `n` heap pointers per the API.
        let hs = unsafe { std::slice::from_raw_parts(h, n as usize) };
        let (mut res, mut smp) = (None, None);
        for d in hs.iter().flatten() {
            if let Ok(o) = d.cast_object_ref::<super::objects::D12DescHeap>() {
                if o.inner.desc.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER {
                    smp = Some(o.inner.clone());
                } else {
                    res = Some(o.inner.clone());
                }
            }
        }
        self.push(Cmd::Heaps(res, smp));
    }
    pub(crate) fn set_root_sig(&self, compute: bool, r: Ref<ID3D12RootSignature>) {
        let sig = r
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12RootSig>().ok())
            .map(|r| r.inner.clone());
        self.push(Cmd::RootSig { compute, sig });
    }
    pub(crate) fn set_compute_root_signature(&self, r: Ref<ID3D12RootSignature>) {
        self.set_root_sig(true, r);
    }
    pub(crate) fn set_graphics_root_signature(&self, r: Ref<ID3D12RootSignature>) {
        self.set_root_sig(false, r);
    }
    pub(crate) fn set_compute_root_descriptor_table(
        &self,
        param: u32,
        h: &D3D12_GPU_DESCRIPTOR_HANDLE,
    ) {
        self.push(Cmd::Table {
            compute: true,
            param,
            handle: h.ptr,
        });
    }
    pub(crate) fn set_graphics_root_descriptor_table(
        &self,
        param: u32,
        h: &D3D12_GPU_DESCRIPTOR_HANDLE,
    ) {
        self.push(Cmd::Table {
            compute: false,
            param,
            handle: h.ptr,
        });
    }
    pub(crate) fn consts(&self, compute: bool, param: u32, n: u32, p: *const c_void, offset: u32) {
        if p.is_null() || n == 0 {
            return;
        }
        // a root signature holds at most 64 DWORDs: anything longer is invalid (dropped at
        // replay against the parameter's own count)
        if n > 64 {
            once12("SetRoot32BitConstants with more than 64 values: dropped");
            return;
        }
        // SAFETY: `n` (<= 64) 32-bit values per the API.
        let v = unsafe { std::slice::from_raw_parts(p.cast::<u32>(), n as usize) };
        self.push(Cmd::Consts {
            compute,
            param,
            offset,
            values: v.to_vec(),
        });
    }
    pub(crate) fn set_compute_root32_bit_constant(&self, param: u32, v: u32, offset: u32) {
        self.consts(true, param, 1, std::ptr::from_ref(&v).cast(), offset);
    }
    pub(crate) fn set_graphics_root32_bit_constant(&self, param: u32, v: u32, offset: u32) {
        self.consts(false, param, 1, std::ptr::from_ref(&v).cast(), offset);
    }
    pub(crate) fn set_compute_root32_bit_constants(
        &self,
        param: u32,
        n: u32,
        p: *const c_void,
        offset: u32,
    ) {
        self.consts(true, param, n, p, offset);
    }
    pub(crate) fn set_graphics_root32_bit_constants(
        &self,
        param: u32,
        n: u32,
        p: *const c_void,
        offset: u32,
    ) {
        self.consts(false, param, n, p, offset);
    }
    pub(crate) fn set_compute_root_constant_buffer_view(&self, param: u32, va: u64) {
        self.push(Cmd::RootView {
            compute: true,
            param,
            va,
        });
    }
    pub(crate) fn set_graphics_root_constant_buffer_view(&self, param: u32, va: u64) {
        self.push(Cmd::RootView {
            compute: false,
            param,
            va,
        });
    }
    pub(crate) fn set_compute_root_shader_resource_view(&self, param: u32, va: u64) {
        self.set_compute_root_constant_buffer_view(param, va);
    }
    pub(crate) fn set_graphics_root_shader_resource_view(&self, param: u32, va: u64) {
        self.set_graphics_root_constant_buffer_view(param, va);
    }
    pub(crate) fn set_compute_root_unordered_access_view(&self, param: u32, va: u64) {
        self.set_compute_root_constant_buffer_view(param, va);
    }
    pub(crate) fn set_graphics_root_unordered_access_view(&self, param: u32, va: u64) {
        self.set_graphics_root_constant_buffer_view(param, va);
    }
    pub(crate) fn ia_set_index_buffer(&self, v: *const D3D12_INDEX_BUFFER_VIEW) {
        // SAFETY: a valid view or null.
        self.push(Cmd::IndexBuffer(unsafe { v.as_ref() }.copied()));
    }
    pub(crate) fn ia_set_vertex_buffers(
        &self,
        start: u32,
        n: u32,
        v: *const D3D12_VERTEX_BUFFER_VIEW,
    ) {
        let views = if v.is_null() {
            vec![D3D12_VERTEX_BUFFER_VIEW::default(); n.min(32) as usize]
        } else {
            // SAFETY: `n` views per the API.
            unsafe { std::slice::from_raw_parts(v, n.min(32) as usize) }.to_vec()
        };
        self.push(Cmd::VertexBuffers { start, views });
    }
    pub(crate) fn om_set_render_targets(
        &self,
        n: u32,
        rts: *const D3D12_CPU_DESCRIPTOR_HANDLE,
        single: BOOL,
        dsv: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        let n = n.min(8) as usize;
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            if rts.is_null() {
                break;
            }
            let h = if single.as_bool() {
                // SAFETY: one handle; the range is contiguous.
                unsafe { (*rts).ptr + i * DESC_INC as usize }
            } else {
                // SAFETY: `n` handles per the API.
                unsafe { (*rts.add(i)).ptr }
            };
            v.push(match desc_at(h) {
                Some(Desc::Rtv(r)) => Some(r),
                _ => None,
            });
        }
        // SAFETY: a valid handle or null.
        let d = unsafe { dsv.as_ref() }.and_then(|h| match desc_at(h.ptr) {
            Some(Desc::Dsv(d)) => Some(d),
            _ => None,
        });
        self.push(Cmd::Targets(v, d));
    }
    pub(crate) fn clear_depth_stencil_view(
        &self,
        h: &D3D12_CPU_DESCRIPTOR_HANDLE,
        flags: D3D12_CLEAR_FLAGS,
        depth: f32,
        stencil: u8,
        nrects: u32,
        rects: *const RECT,
    ) {
        let Some(Desc::Dsv(d)) = desc_at(h.ptr) else {
            return;
        };
        let f = flags.0 as u32;
        // SAFETY: `nrects` rectangles per the API when non-null.
        let Some(rs) = (unsafe { clear_rects_input(nrects, rects) }) else {
            self.push(Cmd::ClearDsv(d, f, depth, stencil));
            return;
        };
        match crate::com::rect_clear_plan_dsv(&d, &rs) {
            Some(crate::clearpack::Plan::Nothing) => {}
            Some(crate::clearpack::Plan::Whole) => {
                self.push(Cmd::ClearDsv(d, f, depth, stencil));
            }
            Some(crate::clearpack::Plan::Rects(v)) => {
                self.push(Cmd::ClearDsvRects(
                    d,
                    f,
                    depth,
                    stencil,
                    v.into_boxed_slice(),
                ));
            }
            None => {
                once12("ClearDepthStencilView with rectangles clears the whole view");
                self.push(Cmd::ClearDsv(d, f, depth, stencil));
            }
        }
    }
    pub(crate) fn clear_render_target_view(
        &self,
        h: &D3D12_CPU_DESCRIPTOR_HANDLE,
        c: *const f32,
        nrects: u32,
        rects: *const RECT,
    ) {
        if c.is_null() {
            return;
        }
        // SAFETY: four floats per the API.
        let c = unsafe { *c.cast::<[f32; 4]>() };
        let Some(Desc::Rtv(r)) = desc_at(h.ptr) else {
            return;
        };
        // SAFETY: `nrects` rectangles per the API when non-null.
        let Some(rs) = (unsafe { clear_rects_input(nrects, rects) }) else {
            self.push(Cmd::ClearRtv(r, c));
            return;
        };
        match crate::com::rect_clear_plan_rtv(&r, &rs) {
            Some(crate::clearpack::Plan::Nothing) => {}
            Some(crate::clearpack::Plan::Whole) => {
                self.push(Cmd::ClearRtv(r, c));
            }
            Some(crate::clearpack::Plan::Rects(v)) => {
                self.push(Cmd::ClearRtvRects(r, c, v.into_boxed_slice()));
            }
            None => {
                once12("ClearRenderTargetView with rectangles clears the whole view");
                self.push(Cmd::ClearRtv(r, c));
            }
        }
    }
    pub(crate) fn clear_unordered_access_view_uint(
        &self,
        _g: &D3D12_GPU_DESCRIPTOR_HANDLE,
        h: &D3D12_CPU_DESCRIPTOR_HANDLE,
        _r: Ref<ID3D12Resource>,
        v: *const u32,
        _n: u32,
        _rects: *const RECT,
    ) {
        if v.is_null() {
            return;
        }
        // SAFETY: four values per the API.
        let v = unsafe { *v.cast::<[u32; 4]>() };
        if let Some(Desc::Uav(u)) = desc_at(h.ptr) {
            self.push(Cmd::ClearUavUint(u, v));
        }
    }
    pub(crate) fn clear_unordered_access_view_float(
        &self,
        _g: &D3D12_GPU_DESCRIPTOR_HANDLE,
        h: &D3D12_CPU_DESCRIPTOR_HANDLE,
        _r: Ref<ID3D12Resource>,
        v: *const f32,
        _n: u32,
        _rects: *const RECT,
    ) {
        if v.is_null() {
            return;
        }
        // SAFETY: four values per the API.
        let v = unsafe { *v.cast::<[f32; 4]>() };
        if let Some(Desc::Uav(u)) = desc_at(h.ptr) {
            self.push(Cmd::ClearUavFloat(u, v));
        }
    }
    /// Whole-resource discards of textures go to the D3D11 context (`Ext::Discard`); a
    /// region of part of the resource keeps its contents (always valid).
    pub(crate) fn discard_resource(
        &self,
        r: Ref<ID3D12Resource>,
        region: *const D3D12_DISCARD_REGION,
    ) {
        let Some(r) = res(r) else {
            return;
        };
        if r.is_buffer() {
            return;
        }
        // SAFETY: null or the app's region.
        if let Some(g) = unsafe { region.as_ref() } {
            let d = &r.desc;
            // depth-stencil formats have two planes (depth, stencil), each its own
            // subresources: a depth-only region is not the whole resource
            let subs = u32::from(d.MipLevels.max(1))
                * u32::from(d.DepthOrArraySize.max(1))
                * plane_count(d.Format);
            if g.NumRects != 0 || g.FirstSubresource != 0 || g.NumSubresources < subs {
                return;
            }
        }
        self.push(Cmd::Discard(r));
    }
    pub(crate) fn set_marker(&self, _m: u32, _d: *const c_void, _s: u32) {}
    pub(crate) fn begin_event(&self, _m: u32, _d: *const c_void, _s: u32) {}
    pub(crate) fn end_event(&self) {}
    pub(crate) fn execute_indirect(
        &self,
        sig: Ref<ID3D12CommandSignature>,
        max: u32,
        args: Ref<ID3D12Resource>,
        off: u64,
        count: Ref<ID3D12Resource>,
        count_off: u64,
    ) {
        let Some(sig) = sig
            .as_ref()
            .and_then(|s| s.cast_object_ref::<D12CmdSig>().ok())
            .map(|s| s.inner.clone())
        else {
            once12("ExecuteIndirect without one of our command signatures: dropped");
            return;
        };
        let Some(args) = res(args) else {
            once12("ExecuteIndirect without an argument buffer: dropped");
            return;
        };
        let count = res(count).map(|c| (c, count_off));
        if max == 0 {
            return;
        }
        self.push(Cmd::Indirect {
            sig,
            max,
            args,
            off,
            count,
        });
    }
    pub(crate) fn begin_query(&self, h: Ref<ID3D12QueryHeap>, t: D3D12_QUERY_TYPE, i: u32) {
        // timestamps take EndQuery alone; occlusion queries count when their heap has cells,
        // SO statistics heaps (VMMATE_D3D12_SO) take both
        if let Some(c) = counted_occlusion(&h, t, i) {
            self.push(Cmd::OcclusionBegin(
                c,
                i,
                t == D3D12_QUERY_TYPE_BINARY_OCCLUSION,
            ));
            return;
        }
        self.record_so_query(h, t, i, false);
    }
    pub(crate) fn end_query(&self, h: Ref<ID3D12QueryHeap>, t: D3D12_QUERY_TYPE, i: u32) {
        if let Some(h) = counted_occlusion(&h, t, i) {
            self.push(Cmd::OcclusionEnd(
                h,
                i,
                t == D3D12_QUERY_TYPE_BINARY_OCCLUSION,
            ));
            return;
        }
        if t != D3D12_QUERY_TYPE_TIMESTAMP {
            self.record_so_query(h, t, i, true);
            return;
        }
        if let Some(h) = h
            .as_ref()
            .and_then(|h| h.cast_object_ref::<D12QueryHeap>().ok())
            .filter(|h| h.inner.ty == D3D12_QUERY_HEAP_TYPE_TIMESTAMP)
            .filter(|h| (i as usize) < h.inner.values.len())
        {
            self.push(Cmd::Timestamp(h.inner.clone(), i));
        }
    }
    /// BeginQuery (`end` false) / EndQuery of an SO statistics query: its words in the heap's
    /// buffer (stream 0; streams 1-3 resolve to zeros without them).
    fn record_so_query(&self, h: Ref<ID3D12QueryHeap>, t: D3D12_QUERY_TYPE, i: u32, end: bool) {
        if crate::so12::query_stream(t.0) != Some(0) {
            return;
        }
        if self.ty == D3D12_COMMAND_LIST_TYPE_BUNDLE {
            once12("SO statistics query in a bundle: dropped");
            return;
        }
        if let Some(h) = h
            .as_ref()
            .and_then(|h| h.cast_object_ref::<D12QueryHeap>().ok())
            .filter(|h| h.inner.so.is_some())
            .filter(|h| (i as usize) < h.inner.values.len())
        {
            self.push(Cmd::SoQuery(
                h.inner.clone(),
                crate::so12::query_offset(i, end),
            ));
        }
    }
    pub(crate) fn resolve_query_data(
        &self,
        h: Ref<ID3D12QueryHeap>,
        t: D3D12_QUERY_TYPE,
        start: u32,
        n: u32,
        dst: Ref<ID3D12Resource>,
        off: u64,
    ) {
        if n == 0 {
            return;
        }
        let Some(h) = h
            .as_ref()
            .and_then(|h| h.cast_object_ref::<D12QueryHeap>().ok())
            .map(|h| h.inner.clone())
        else {
            return;
        };
        if h.so.is_some() {
            let (Some(stream), Some(dst)) = (crate::so12::query_stream(t.0), res(dst)) else {
                once12("ResolveQueryData: query type does not match the heap: dropped");
                return;
            };
            let count = h.values.len() as u32;
            match crate::so12::resolve(count, start, n, dst.desc.Width, off) {
                Ok(src_off) => self.push(Cmd::SoResolve {
                    heap: h,
                    src_off,
                    n,
                    dst,
                    off,
                    zero: stream != 0,
                }),
                Err(why) => once12(why),
            }
            return;
        }
        let fill = match (h.ty, t) {
            (D3D12_QUERY_HEAP_TYPE_TIMESTAMP, D3D12_QUERY_TYPE_TIMESTAMP) => None,
            (
                D3D12_QUERY_HEAP_TYPE_OCCLUSION,
                D3D12_QUERY_TYPE_OCCLUSION | D3D12_QUERY_TYPE_BINARY_OCCLUSION,
            ) => Some(occlusion_visible(t)),
            _ => {
                once12("ResolveQueryData: query type does not match the heap: dropped");
                return;
            }
        };
        let end = start.checked_add(n);
        if end.is_none_or(|e| e as usize > h.values.len()) {
            once12("ResolveQueryData past the heap: dropped");
            return;
        }
        if let (Some(visible), true) = (fill, h.cells.is_some()) {
            if let Some(dst) = res(dst) {
                self.push(Cmd::ResolveOcclusion {
                    heap: h,
                    start,
                    n,
                    dst,
                    off,
                    visible,
                    binary: t == D3D12_QUERY_TYPE_BINARY_OCCLUSION,
                });
            }
            return;
        }
        if let Some(dst) = res(dst) {
            self.push(Cmd::ResolveTimestamps {
                heap: h,
                start,
                n,
                dst,
                off,
                fill,
            });
        }
    }
    pub(crate) fn so_set_targets(
        &self,
        start: u32,
        n: u32,
        views: *const D3D12_STREAM_OUTPUT_BUFFER_VIEW,
    ) {
        if !crate::so12::enabled() {
            once12("SOSetTargets: stream output is off (VMMATE_D3D12_SO=0)");
            return;
        }
        if start
            .checked_add(n)
            .is_none_or(|e| e as usize > crate::so12::SLOTS)
        {
            once12("SOSetTargets past slot 3: dropped");
            return;
        }
        if self.ty == D3D12_COMMAND_LIST_TYPE_BUNDLE {
            once12("SOSetTargets in a bundle: dropped");
            return;
        }
        let views = (!views.is_null()).then(|| {
            // SAFETY: the app passes `n` views (at most 4, checked).
            unsafe { std::slice::from_raw_parts(views, n as usize) }
                .iter()
                .map(|v| crate::so12::View {
                    location: v.BufferLocation,
                    size: v.SizeInBytes,
                    filled: v.BufferFilledSizeLocation,
                })
                .collect()
        });
        self.push(Cmd::SoSet(start, n, views));
    }
    // ---- ID3D12GraphicsCommandList1..10 (d3d12.md 12.16). Render passes are the tier-0
    // (emulated) form CheckFeatureSupport reports: OMSetRenderTargets + clears at the begin,
    // resolves at the end. Barriers need nothing (the executor tracks hazards), capabilities
    // reported absent (depth bounds, sample positions, view instancing, protected sessions)
    // are no-ops; ray tracing, meta commands, mesh shaders, shading rates and work graphs
    // stay `nyi` (reported unsupported).

    pub(crate) fn om_set_depth_bounds(&self, min: f32, max: f32) {
        // switch off: today's command stream (a no-op)
        if crate::com::hostcaps::raster() {
            self.push(Cmd::DepthBounds(min, max));
        }
    }
    pub(crate) fn set_sample_positions(
        &self,
        _n: u32,
        pixels: u32,
        _p: *const D3D12_SAMPLE_POSITION,
    ) {
        if pixels != 0 {
            once12("SetSamplePositions: programmable sample positions are not supported");
        }
    }
    // D3D honours the mask only in PSOs that declare view instance masking, which
    // stream::single_view refuses: a no-op for every pipeline this device creates
    pub(crate) fn set_view_instance_mask(&self, _mask: u32) {}
    pub(crate) fn set_protected_resource_session(&self, _s: Ref<ID3D12ProtectedResourceSession>) {}
    pub(crate) fn barrier(&self, n: u32, g: *const D3D12_BARRIER_GROUP) {
        if !self.runs12 || g.is_null() || n == 0 {
            return;
        }
        // SAFETY: `n` barrier groups per the API (checked non-null).
        let groups = unsafe { std::slice::from_raw_parts(g, n.min(65536) as usize) };
        let mut out = Vec::new();
        for g in groups {
            super::native12::bars12(g, &mut out);
        }
        self.push(Cmd::Barriers12(out));
    }
    pub(crate) fn om_set_front_and_back_stencil_ref(&self, front: u32, back: u32) {
        if front != back {
            once12(
                "OMSetFrontAndBackStencilRef: separate back-face reference: the front one applies",
            );
        }
        self.om_set_stencil_ref(front);
    }
    pub(crate) fn ia_set_index_buffer_strip_cut_value(
        &self,
        _v: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    ) {
        // the executor cuts strips at the index format's all-ones value (D3D11 rule)
    }
    pub(crate) fn resolve_subresource_region(
        &self,
        dst: Ref<ID3D12Resource>,
        dsub: u32,
        x: u32,
        y: u32,
        src: Ref<ID3D12Resource>,
        ssub: u32,
        rect: *const RECT,
        f: DXGI_FORMAT,
        mode: D3D12_RESOLVE_MODE,
    ) {
        if x != 0 || y != 0 || !rect.is_null() || mode != D3D12_RESOLVE_MODE_AVERAGE {
            once12("ResolveSubresourceRegion: only whole-subresource AVERAGE resolves: dropped");
            return;
        }
        self.resolve_subresource(dst, dsub, src, ssub, f);
    }
    pub(crate) fn begin_render_pass(
        &self,
        n: u32,
        rts: *const D3D12_RENDER_PASS_RENDER_TARGET_DESC,
        ds: *const D3D12_RENDER_PASS_DEPTH_STENCIL_DESC,
        flags: D3D12_RENDER_PASS_FLAGS,
    ) {
        // Suspend / resume (a pass split across command lists or around other work): the
        // chain's passes repeat the same targets and accesses (API rule), so a resuming pass
        // skips its beginning CLEARs (the first pass of the chain applied them) and a
        // suspending pass defers its ending resolves to the pass that finally ends the chain.
        // the dry run (no native executor) needs only the passes that keep a list on the replay
        if self.runs12
            || (crate::d12native::enabled()
                && flags.0 as u32 & crate::d12native::PASS_SUSPEND_RESUME != 0)
        {
            self.push(Cmd::PassBegin(flags.0 as u32));
        }
        let resuming = flags.0 & D3D12_RENDER_PASS_FLAG_RESUMING_PASS.0 != 0;
        let suspending = flags.0 & D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS.0 != 0;
        let n = if rts.is_null() { 0 } else { n.min(8) as usize };
        let rts: &[D3D12_RENDER_PASS_RENDER_TARGET_DESC] = if n == 0 {
            &[]
        } else {
            // SAFETY: `n` render target descriptions per the API (checked non-null).
            unsafe { std::slice::from_raw_parts(rts, n) }
        };
        // SAFETY: one description or null.
        let ds = unsafe { ds.as_ref() };
        let handles: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
            rts.iter().map(|r| r.cpuDescriptor).collect();
        let dsv = ds.map(|d| d.cpuDescriptor);
        self.om_set_render_targets(
            n as u32,
            handles.as_ptr(),
            FALSE,
            dsv.as_ref().map_or(std::ptr::null(), |h| h as *const _),
        );
        // DISCARD accesses (BET-GPU S1a): a view discard at the beginning (held by the executor
        // until the pass loads the view: DontCare) and after the ending resolves (the lingering
        // encoder's store of the view: DontCare); a resuming pass skips its beginning one and a
        // suspending pass its ending one, as with clears and resolves
        let access = pass_access_on();
        let mut end = Vec::new();
        let mut discards = Vec::new();
        for r in rts {
            if !resuming && r.BeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR
            {
                // SAFETY: CLEAR selects the Clear member.
                let c = unsafe { r.BeginningAccess.Anonymous.Clear.ClearValue.Anonymous.Color };
                self.clear_render_target_view(&r.cpuDescriptor, c.as_ptr(), 0, std::ptr::null());
            }
            pass_resolve(&r.EndingAccess, &mut end);
            if access && let Some(Desc::Rtv(v)) = desc_at(r.cpuDescriptor.ptr) {
                if !resuming
                    && r.BeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD
                {
                    self.push(Cmd::DiscardView(v.clone().into()));
                }
                if r.EndingAccess.Type == D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD {
                    discards.push(Cmd::DiscardView(v.into()));
                }
            }
        }
        if let Some(d) = ds {
            let mut clear = 0;
            let (mut z, mut st) = (1.0f32, 0u8);
            if d.DepthBeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR {
                clear |= D3D12_CLEAR_FLAG_DEPTH.0;
                // SAFETY: CLEAR selects the Clear member.
                z = unsafe {
                    d.DepthBeginningAccess
                        .Anonymous
                        .Clear
                        .ClearValue
                        .Anonymous
                        .DepthStencil
                        .Depth
                };
            }
            if d.StencilBeginningAccess.Type == D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR {
                clear |= D3D12_CLEAR_FLAG_STENCIL.0;
                // SAFETY: CLEAR selects the Clear member.
                st = unsafe {
                    d.StencilBeginningAccess
                        .Anonymous
                        .Clear
                        .ClearValue
                        .Anonymous
                        .DepthStencil
                        .Stencil
                };
            }
            if clear != 0 && !resuming {
                self.clear_depth_stencil_view(
                    &d.cpuDescriptor,
                    D3D12_CLEAR_FLAGS(clear),
                    z,
                    st,
                    0,
                    std::ptr::null(),
                );
            }
            pass_resolve(&d.DepthEndingAccess, &mut end);
            pass_resolve(&d.StencilEndingAccess, &mut end);
            if access && let Some(Desc::Dsv(v)) = desc_at(d.cpuDescriptor.ptr) {
                let mut vd = D3D11_DEPTH_STENCIL_VIEW_DESC::default();
                // SAFETY: a plain COM call on our own view.
                unsafe { v.GetDesc(&mut vd) };
                let stencil = plane_count(vd.Format) == 2;
                let begin = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD;
                if !resuming
                    && dsv_discard(
                        d.DepthBeginningAccess.Type == begin,
                        d.StencilBeginningAccess.Type == begin,
                        stencil,
                    )
                {
                    self.push(Cmd::DiscardView(v.clone().into()));
                }
                let ending = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD;
                if dsv_discard(
                    d.DepthEndingAccess.Type == ending,
                    d.StencilEndingAccess.Type == ending,
                    stencil,
                ) {
                    discards.push(Cmd::DiscardView(v.into()));
                }
            }
        }
        // every ending discard after every resolve (`Ext::ResolveHint` wants nothing but draws,
        // state and clears between a pass and its resolves)
        end.extend(discards);
        if suspending {
            end.clear();
        }
        if let Ok(mut e) = self.pass_end.lock() {
            *e = end;
        }
    }
    pub(crate) fn end_render_pass(&self) {
        let end = self
            .pass_end
            .lock()
            .map(|mut e| std::mem::take(&mut *e))
            .unwrap_or_default();
        if self.runs12 {
            self.push(Cmd::PassEnd);
        }
        for c in end {
            self.push(c);
        }
    }

    /// Real predication (docs/designs/d3d12.md 12.16): the replay reads the predicate where
    /// the list sets it, in queue order (Replay::set_predicate). Occlusion data our
    /// ResolveQueryData wrote reads "visible", so EQUAL_ZERO over it draws and
    /// NOT_EQUAL_ZERO skips; an app-written predicate (GPU culling) reads its real value.
    pub(crate) fn set_predication(
        &self,
        buf: Ref<ID3D12Resource>,
        off: u64,
        op: D3D12_PREDICATION_OP,
    ) {
        // bundles may not set predication (API rule; the debug layer rejects it)
        if self.ty == D3D12_COMMAND_LIST_TYPE_BUNDLE {
            once12("SetPredication in a bundle: ignored");
            return;
        }
        let Some(r) = res(buf) else {
            self.push(Cmd::Predicate(None, op));
            return;
        };
        // the predicate is a 64-bit value at an 8-byte aligned offset inside a buffer
        if op != D3D12_PREDICATION_OP_EQUAL_ZERO && op != D3D12_PREDICATION_OP_NOT_EQUAL_ZERO
            || !r.is_buffer()
            || !off.is_multiple_of(8)
            || off.checked_add(8).is_none_or(|e| e > r.desc.Width)
        {
            once12("SetPredication: invalid predicate (op, buffer or offset): ignored");
            return;
        }
        self.push(Cmd::Predicate(Some((r, off)), op));
    }
}

// ---------------------------------------------------------------- replay

#[derive(Clone, Default)]
enum Arg {
    #[default]
    None,
    Table(u64),
    Consts(Vec<u32>),
    View(u64),
}

#[derive(Default)]
struct Root {
    sig: Option<Arc<RootSigInner>>,
    args: Vec<Arg>,
    /// Per argument: the replay's counter when it was last set (see `StageMemo`).
    gens: Vec<u64>,
}

/// What a stage's last full bind read: the root signature, the pipeline's own bindings, the
/// non-constant arguments (by when they were set) and the descriptor heaps (by their write
/// counter). While all of it is the same, a bind only uploads the root constants: every other
/// slot already holds what it would put there.
#[derive(PartialEq)]
struct StageMemo {
    /// The layout stage (a vertex and a mesh shader fill the same D3D11 tables).
    stage: usize,
    sig: usize,
    binds: usize,
    heaps: u64,
    gens: Vec<u64>,
}

/// The D3D11 stage whose tables a layout stage's bindings fill: a mesh shader's are the vertex
/// stage's, an amplification shader's the geometry stage's (d3d12-mesh.md D1).
fn d3d11_table(stage: Stage) -> Stage {
    match stage {
        Stage::Mesh => Stage::Vertex,
        Stage::Amplification => Stage::Geometry,
        s => s,
    }
}

/// One stage's D3D11 bindings as a draw assembles them.
#[derive(Default)]
struct StageSlots {
    cbs: [Option<ID3D11Buffer>; MAX_CBV as usize],
    first: [u32; MAX_CBV as usize],
    num: [u32; MAX_CBV as usize],
    srvs: Vec<Option<ID3D11ShaderResourceView>>,
    uavs: Vec<Option<ID3D11UnorderedAccessView>>,
    samplers: [Option<ID3D11SamplerState>; MAX_SAMPLER as usize],
    /// Heap ranges (protocol 1.19): the executor heaps and table bases the stage reads.
    heap: Option<HeapTables>,
}

/// A stage's `Ext::HeapTables`.
#[derive(Clone, Copy)]
struct HeapTables {
    res: u32,
    smp: u32,
    bases: [u32; HEAP_TABLES as usize],
}

impl Default for HeapTables {
    fn default() -> Self {
        HeapTables {
            res: 0,
            smp: 0,
            // unbound tables: past every heap (the null record)
            bases: [u32::MAX; HEAP_TABLES as usize],
        }
    }
}

/// One stage's bindings as last set (to clear slots a new layout leaves unused).
#[derive(Default, Clone, Copy)]
struct Bound {
    srvs: u32,
    uavs: u32,
}

/// Replays command lists onto the immediate context. One per ExecuteCommandLists: D3D12
/// state does not carry over between command lists (each starts from defaults).
pub(crate) struct Replay<'a> {
    core: &'a Core,
    ctx: &'a ID3D11DeviceContext1,
    /// The recorder behind `ctx` (the device's, or a parallel replay's chunk recorder).
    gpu: &'a Gpu,
    /// Upload-heap ranges already copied to the GPU in this Execute.
    synced: HashSet<(usize, u64, u64)>,
    pso: Option<Arc<PsoInner>>,
    pso_applied: bool,
    gfx: Root,
    cmp: Root,
    blend_factor: [f32; 4],
    stencil_ref: u32,
    /// OMSetDepthBounds's range (0, 1 until the list sets one), whether a depth buffer is
    /// bound, and the range the recorder was last given in this Execute (None: unknown).
    depth_bounds: (f32, f32),
    has_dsv: bool,
    depth_bounds_sent: Option<(f32, f32)>,
    vbs: [D3D12_VERTEX_BUFFER_VIEW; 32],
    vbs_dirty: bool,
    ib: Option<D3D12_INDEX_BUFFER_VIEW>,
    ib_dirty: bool,
    bound: [Bound; 6],
    /// What each stage last handed the D3D11 context in this Execute (unchanged slot classes
    /// are not sent again); None: send everything.
    sent: [Option<StageSlots>; 6],
    /// Root constants last written to each root signature constant buffer in this Execute
    /// (by buffer): a stage seeing the same values does not upload them again.
    consts_sent: Vec<(usize, Vec<u32>)>,
    /// Each stage's last full bind (valid with `sent`).
    memo: [Option<StageMemo>; 6],
    /// The heaps SetDescriptorHeaps set (SM 6.6 dynamic resources).
    dheaps: (Option<Arc<HeapInner>>, Option<Arc<HeapInner>>),
    /// Counter stamping root argument changes.
    stamp: u64,
    /// Buffers and descriptor heaps this Execute resolved (by address / handle range): later
    /// lookups skip the process-wide maps. Held for the Execute: their ranges stay theirs.
    bufs: Vec<(Arc<ResInner>, ID3D11Buffer)>,
    heaps: Vec<Arc<HeapInner>>,
    /// Descriptor heaps whose not-in-place upload records this Execute already refreshed.
    heaps_synced: HashSet<usize>,
    /// A worker's replay (`with_target`): the entries the lookup caches let go of, kept with
    /// the cached ones until the chunk is spliced ([`Replay::into_kept`]).
    spill: Option<Spill>,
    /// SetPredication's predicate read "skip": predicated commands are dropped.
    predicated: bool,
    /// Buffer ranges this Execute's ResolveQueryData filled with a known occlusion value
    /// (resource address, start, end, value), until a copy writes the resource: a predicate
    /// over them needs no GPU read (no stall). Only resources without UAV access (nothing
    /// else writes them), and none while stream-output targets are bound (SO draws write
    /// targets and words without UAV access). At most KNOWN_FILLS entries.
    known: Vec<(usize, u64, u64, u64)>,
    /// The list's SOSetTargets slots (`VMMATE_D3D12_SO=1`), and whether this Execute sent any.
    so: [crate::so12::View; crate::so12::SLOTS],
    so_sent: bool,
    /// The list's render targets and depth-stencil view, unbound from the D3D11 context because
    /// a dispatch reads what they wrote (`target_park_on`, [`Replay::bind_stage`]); bound
    /// again before the next draw.
    parked: Option<(
        Vec<Option<ID3D11RenderTargetView>>,
        Option<ID3D11DepthStencilView>,
    )>,
    /// [`target_park_on`], read once per replay.
    park: bool,
    /// Counted occlusion queries the list has open.
    open_queries: u32,
}

/// An ExecuteIndirect the GPU reads where it is, in queue order: a plain dispatch signature
/// without a count buffer (Godot's). Every other signature reads its arguments on the CPU.
pub(crate) fn gpu_read_indirect(sig: &vmmate_d3d12::indirect::Signature, counted: bool) -> bool {
    use vmmate_d3d12::indirect::ArgKind;
    !counted && sig.args.len() == 1 && sig.args[0] == (ArgKind::Dispatch, 0)
}

/// `VMMATE_D3D12_GPU_INDIRECT=1`: ExecuteIndirect's GPU route (docs/designs/d3d12-gpu-indirect.md).
/// Signatures whose one argument is a draw, indexed draw or dispatch, with or without a count
/// buffer, run as indirect commands the GPU reads in queue order (the count as a gate per
/// command, protocol 1.33): the replay reads nothing back. Default off.
/// `VMMATE_D3D12_TARGET_PARK`: a dispatch reading what the bound render targets wrote unbinds
/// them first (D3D12 has no binding hazards; [`Replay::bind_stage`]). `1` on, `0` off, unset:
/// on with `VMMATE_D3D12_NYI2=1`.
pub(crate) fn target_park_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        target_park_mode(
            std::env::var("VMMATE_D3D12_TARGET_PARK").ok().as_deref(),
            super::ue1::nyi2_on(),
        )
    })
}

/// [`target_park_on`] for the switch's value and `VMMATE_D3D12_NYI2`'s.
pub(crate) fn target_park_mode(v: Option<&str>, nyi2: bool) -> bool {
    match v {
        Some("1") => true,
        Some("0") => false,
        _ => nyi2,
    }
}

pub(crate) fn gpu_indirect12() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_GPU_INDIRECT"))
}

/// `VMMATE_D3D12_GPU_INDIRECT_ROOTS=0` turns off what the GPU route gained in D12I
/// (docs/designs/d3d12-gpu-indirect.md phase 2): signatures that set root constants or root
/// CBVs per record then take the CPU route again, and plain ones run one validation pass per
/// command instead of one per call. Unset: on whenever `VMMATE_D3D12_GPU_INDIRECT=1` is.
pub(crate) fn gpu_indirect_roots() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D12_GPU_INDIRECT_ROOTS").map_or(true, |v| v != "0"))
}

/// ExecuteIndirect calls with the GPU route on: [0] on the GPU, then on the CPU per
/// [`vmmate_d3d12::indirect::CpuRoute`] kind (index 1 + its value).
static ROUTES: [std::sync::atomic::AtomicU64; 1 + vmmate_d3d12::indirect::CpuRoute::COUNT] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 1 + vmmate_d3d12::indirect::CpuRoute::COUNT];

/// Of [`ROUTES`], the calls whose argument or count buffer is a placed resource (D3D12MA and
/// UE5 place most buffers): placed and committed buffers take the same routes, and the split
/// shows how much of a title's indirect work each covers.
static PLACED: [std::sync::atomic::AtomicU64; 1 + vmmate_d3d12::indirect::CpuRoute::COUNT] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 1 + vmmate_d3d12::indirect::CpuRoute::COUNT];

/// Counts a call's route; logs a CPU-route kind the first time, and every count when the
/// total reaches a power of two from 256 on (so a run's log shows the split without a flood).
fn count_route(cpu: Option<vmmate_d3d12::indirect::CpuRoute>, placed: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let at = cpu.map_or(0, |k| 1 + k as usize);
    let first = ROUTES[at].fetch_add(1, Relaxed) == 0;
    if placed {
        PLACED[at].fetch_add(1, Relaxed);
    }
    if let Some(k) = cpu.filter(|_| first) {
        log12(&format!(
            "ExecuteIndirect: CPU route ({}), VMMATE_D3D12_GPU_INDIRECT",
            k.name()
        ));
    }
    let total: u64 = ROUTES.iter().map(|c| c.load(Relaxed)).sum();
    if total >= 256 && total.is_power_of_two() {
        let kinds: Vec<String> = vmmate_d3d12::indirect::CpuRoute::ALL
            .iter()
            .map(|k| {
                let at = 1 + *k as usize;
                format!(
                    "{} {} (placed {})",
                    k.name(),
                    ROUTES[at].load(Relaxed),
                    PLACED[at].load(Relaxed)
                )
            })
            .collect();
        log12(&format!(
            "ExecuteIndirect routes: gpu {} (placed {}), cpu: {}",
            ROUTES[0].load(Relaxed),
            PLACED[0].load(Relaxed),
            kinds.join(", ")
        ));
    }
}

/// Lookup-cache entries a worker's replay let go of (`Replay::spill`).
type Spill = (Vec<(Arc<ResInner>, ID3D11Buffer)>, Vec<Arc<HeapInner>>);

/// What [`Replay::into_kept`] holds (dropped after the splice).
pub(crate) struct Kept {
    _pso: Option<Arc<PsoInner>>,
    _roots: (Root, Root),
    _dheaps: (Option<Arc<HeapInner>>, Option<Arc<HeapInner>>),
    _bufs: Vec<(Arc<ResInner>, ID3D11Buffer)>,
    _heaps: Vec<Arc<HeapInner>>,
    _spill: Option<Spill>,
}

/// Entries of `Replay::known`.
const KNOWN_FILLS: usize = 64;

/// A `Replay::known` value: counted occlusion results the GPU has not written yet (a
/// predicate over them draws).
const OCCLUSION_PENDING: u64 = u64::MAX;

/// The heap of a counted occlusion query (BeginQuery/EndQuery of query `i` of type `t` in an
/// occlusion heap with cells).
fn counted_occlusion(
    h: &Ref<ID3D12QueryHeap>,
    t: D3D12_QUERY_TYPE,
    i: u32,
) -> Option<Arc<QueryHeapInner>> {
    if t != D3D12_QUERY_TYPE_OCCLUSION && t != D3D12_QUERY_TYPE_BINARY_OCCLUSION {
        return None;
    }
    h.as_ref()
        .and_then(|h| h.cast_object_ref::<D12QueryHeap>().ok())
        .map(|h| h.inner.clone())
        .filter(|h| h.ty == D3D12_QUERY_HEAP_TYPE_OCCLUSION && h.cells.is_some())
        .filter(|h| (i as usize) < h.values.len())
}

/// Entries of the per-Execute lookup caches (most recent first).
const LOOKUP_CACHE: usize = 16;

impl<'a> Replay<'a> {
    pub(crate) fn new(core: &'a Core) -> Self {
        Replay {
            core,
            ctx: &core.ctx,
            gpu: &core.gpu,
            synced: HashSet::new(),
            pso: None,
            pso_applied: false,
            gfx: Root::default(),
            cmp: Root::default(),
            blend_factor: [1.0; 4],
            stencil_ref: 0,
            depth_bounds: (0.0, 1.0),
            has_dsv: false,
            depth_bounds_sent: None,
            vbs: [D3D12_VERTEX_BUFFER_VIEW::default(); 32],
            vbs_dirty: true,
            ib: None,
            ib_dirty: true,
            bound: [Bound::default(); 6],
            sent: Default::default(),
            consts_sent: Vec::new(),
            memo: Default::default(),
            dheaps: (None, None),
            stamp: 0,
            bufs: Vec::new(),
            heaps: Vec::new(),
            heaps_synced: HashSet::new(),
            spill: None,
            predicated: false,
            known: Vec::new(),
            so: Default::default(),
            so_sent: false,
            parked: None,
            park: target_park_on(),
            open_queries: 0,
        }
    }

    /// A replay onto `ctx`, a context over the recorder `gpu` (`parallel`: a worker's chunk).
    pub(crate) fn with_target(core: &'a Core, ctx: &'a ID3D11DeviceContext1, gpu: &'a Gpu) -> Self {
        Replay {
            ctx,
            gpu,
            spill: Some(Default::default()),
            ..Replay::new(core)
        }
    }

    /// The objects this replay holds (pipeline state, root signatures, descriptor heaps,
    /// resolved buffers), kept by a worker's replay until its chunk is spliced: the serial path
    /// holds them to the end of the Execute, so a last release never precedes their use.
    pub(crate) fn into_kept(self) -> Kept {
        Kept {
            _pso: self.pso,
            _roots: (self.gfx, self.cmp),
            _dheaps: self.dheaps,
            _bufs: self.bufs,
            _heaps: self.heaps,
            _spill: self.spill,
        }
    }

    /// After a chunk recorded elsewhere was spliced into this replay's stream: what this
    /// Execute assumed the consumer and the root-signature buffers hold may have changed.
    pub(crate) fn after_splice(&mut self) {
        self.sent = Default::default();
        self.memo = Default::default();
        self.consts_sent.clear();
        self.known.clear();
        self.depth_bounds_sent = None;
    }

    /// Resets the per-list state (a new command list starts with D3D12's defaults).
    pub(crate) fn begin_list(&mut self) {
        self.pso = None;
        self.pso_applied = false;
        self.gfx = Root::default();
        self.cmp = Root::default();
        self.blend_factor = [1.0; 4];
        self.stencil_ref = 0;
        self.depth_bounds = (0.0, 1.0);
        self.has_dsv = false;
        self.vbs = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        self.vbs_dirty = true;
        self.ib = None;
        self.ib_dirty = true;
        // every command list starts without predication
        self.predicated = false;
        // and without render targets or open queries
        self.parked = None;
        self.open_queries = 0;
        // SAFETY: COM call on the device's context; queue work is serialized by `replay`.
        unsafe {
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_UNDEFINED)
        };
        // and without stream-output targets
        self.so_unbind();
    }

    /// Unbinds the stream-output targets this Execute bound (the executor keeps D3D12 targets
    /// until the next SetStreamOutputTargets12).
    pub(crate) fn so_unbind(&mut self) {
        if self.so_sent {
            self.so = Default::default();
            self.send_so();
            self.so_sent = false;
        }
    }

    /// The SOSetTargets slots to the executor: each view's buffer and offset, and its
    /// BufferFilledSize word's (0: the executor's own word, from 0).
    fn send_so(&mut self) {
        let mut t = [(0u32, 0u64, 0u32, 0u32, 0u64); crate::so12::SLOTS];
        let id = |b: &ID3D11Buffer| {
            b.cast_object_ref::<crate::com::Buffer>()
                .map_or(0, |b| b.id)
        };
        for (s, slot) in t.iter_mut().enumerate() {
            let v = match crate::so12::bindable(&self.so[s]) {
                Ok(Some(v)) => v,
                Ok(None) => continue,
                Err(why) => {
                    once12(why);
                    continue;
                }
            };
            let Some((b, off, r)) = self.buffer_at(v.location, v.size.max(1)) else {
                once12("SOSetTargets: BufferLocation is not in a buffer: slot unbound");
                continue;
            };
            if off.checked_add(v.size).is_none_or(|end| end > r.desc.Width) {
                once12("SOSetTargets: a view past its buffer: slot unbound");
                continue;
            }
            let filled = match v.filled {
                0 => Some((0, 0)),
                a => self
                    .buffer_at(a, 4)
                    .filter(|(_, o, r)| o.checked_add(4).is_some_and(|e| e <= r.desc.Width))
                    .map(|(f, o, _)| (id(&f), o)),
            };
            let Some((fid, foff)) = filled else {
                once12("SOSetTargets: BufferFilledSizeLocation is not in a buffer: slot unbound");
                continue;
            };
            *slot = (id(&b), off, v.size.min(1 << 31) as u32, fid, foff);
        }
        let sent = rec(self.gpu, |r| r.so_targets12(t)).unwrap_or(false);
        if !sent {
            once12(
                "SOSetTargets: the GPU executor does not run D3D12 stream output: nothing written",
            );
        }
        self.so_sent = true;
    }

    /// ResolveQueryData of SO statistics queries on the GPU into `dst` (GPU memory, or readback
    /// memory the executor writes in place; other CPU memory is not supported: dropped).
    fn so_resolve(
        &mut self,
        heap: &QueryHeapInner,
        (src_off, n): (u64, u32),
        dst: &Arc<ResInner>,
        off: u64,
        zero: bool,
    ) {
        let Some((_, src)) = heap.so.as_ref() else {
            return;
        };
        let gpu_dst = dst.cpu.is_none() || (is_readback(dst) && dst.is_in_place());
        let Some(d) = dst.gpu_buffer(self.core).filter(|_| gpu_dst) else {
            once12("ResolveQueryData (SO statistics) into CPU memory not read in place: dropped");
            return;
        };
        let Ok(did) = d.cast_object_ref::<crate::com::Buffer>().map(|b| b.id) else {
            return;
        };
        let _ = rec(self.gpu, |r| {
            r.resolve_so_queries((*src, src_off), n, (did, off), zero)
        });
    }

    pub(crate) fn run(&mut self, cmds: &[Cmd]) {
        let mut memo = HintMemo::default();
        for (i, c) in cmds.iter().enumerate() {
            if let Cmd::Targets(rts, dsv) = c
                && !self.predicated
            {
                let bound = rts.iter().any(Option::is_some);
                let hint = memo.at(i, bound, || {
                    self.hint_resolve(rts, dsv.as_ref(), cmds.get(i + 1..).unwrap_or(&[]))
                });
                if let Some((src, dst, sub)) = hint {
                    let _ = rec(self.gpu, |r| r.resolve_hint(src, dst, sub));
                }
            }
            self.exec(c);
        }
    }

    /// Before `Cmd::Targets(rts, dsv)`: when the list's next command touching a resource
    /// after it is a ResolveSubresource of a multisampled texture that pass renders (only
    /// draws, state and clears of its own attachments between), tells the executor
    /// (`Ext::ResolveHint`, protocol 1.17): the pass then resolves straight into the
    /// destination as it ends instead of into a scratch texture copied at the resolve
    /// (Godot Forward+: a 13 MB copy a frame, 0.19 ms GPU, d3d12-perf3).
    /// `VMMATE_D3D12_RESOLVE_HINT=0` turns it off.
    ///
    /// Returns how many commands of `rest` the look-ahead covered (it stopped at
    /// `rest[covered]`; every Targets before that re-binds the same attachments, so
    /// [`HintMemo`] reuses the answer for them) and the hint to send.
    fn hint_resolve(
        &self,
        rts: &[Option<ID3D11RenderTargetView>],
        dsv: Option<&ID3D11DepthStencilView>,
        rest: &[Cmd],
    ) -> (usize, Option<(u32, u32, u32)>) {
        if !resolve_hints_on() || rts.iter().all(Option::is_none) {
            return (0, None);
        }
        // only a pass rendering a TEXTURE2DMS target can resolve in place: most passes
        // return here without scanning
        let ms: Vec<u32> = rts
            .iter()
            .flatten()
            .filter_map(crate::com::rtv_ms_texture)
            .collect();
        if ms.is_empty() {
            return (0, None);
        }
        let rest = &rest[..rest.len().min(HINT_LOOKAHEAD)];
        let attached =
            |v: &ID3D11RenderTargetView| rts.iter().flatten().any(|r| r.as_raw() == v.as_raw());
        // DiscardResource between is fine unless it names the resolve's textures
        let mut discarded: Vec<&Arc<ResInner>> = Vec::new();
        // after an OMSetRenderTargets that unbinds every target (the pass has ended), no draws
        let mut unbound = false;
        // the same attachments, through the same or equal views (Godot creates new views for
        // the same targets: lab15's sequence `T1d .D T1d .D...D R`)
        let same = |v: &[Option<ID3D11RenderTargetView>], d: Option<&ID3D11DepthStencilView>| {
            // (the arrays may differ in length: missing slots are unbound ones; lab17: one RTV
            // slot, then three with two empty)
            (0..v.len().max(rts.len())).all(|i| {
                crate::com::same_rtv(
                    v.get(i).and_then(Option::as_ref),
                    rts.get(i).and_then(Option::as_ref),
                )
            }) && crate::com::same_dsv(d, dsv)
        };
        for (k, c) in rest.iter().enumerate() {
            match c {
                // the same targets again (no new pass), or none (the pass ends; nothing may
                // draw before the resolve then)
                Cmd::Targets(v, d) if !unbound && same(v, d.as_ref()) => {}
                Cmd::Targets(v, None) if v.iter().all(Option::is_none) => unbound = true,
                Cmd::Draw(..) | Cmd::DrawIndexed(..) | Cmd::DispatchMesh(..) if unbound => {
                    if rest
                        .iter()
                        .skip(k)
                        .take(64)
                        .any(|c| matches!(c, Cmd::Resolve(..)))
                    {
                        once12("resolve hint: stopped by a draw without targets before a resolve");
                        static SEQ: std::sync::Once = std::sync::Once::new();
                        SEQ.call_once(|| {
                            log12(&format!(
                                "resolve hint: sequence {}",
                                hint_trace(rts, dsv.is_some(), rest)
                            ))
                        });
                    }
                    return (k, None);
                }
                Cmd::Resolve(d, dsub, s, 0, _) => {
                    if discarded
                        .iter()
                        .any(|r| Arc::ptr_eq(r, d) || Arc::ptr_eq(r, s))
                    {
                        return (k, None);
                    }
                    let (Some(dr), Some(sr)) = (d.d11(), s.d11()) else {
                        return (k, None);
                    };
                    let (src, dst) = (crate::com::texture_id(&sr), crate::com::texture_id(&dr));
                    if src == 0 || dst == 0 || src == dst {
                        return (k, None);
                    }
                    if ms.contains(&src) {
                        return (k, Some((src, dst, *dsub)));
                    }
                    once12("resolve hint: the source is not a TEXTURE2DMS target of the pass");
                    return (k, None);
                }
                Cmd::Discard(r) => discarded.push(r),
                // a DISCARD access of the pass's own views: at its beginning (before it draws) or
                // at its end (after its resolves, which end this scan)
                Cmd::DiscardView(..)
                | Cmd::Pso(_)
                | Cmd::RootSig { .. }
                | Cmd::Table { .. }
                | Cmd::Consts { .. }
                | Cmd::RootView { .. }
                | Cmd::Topology(_)
                | Cmd::Viewports(_)
                | Cmd::Scissors(_)
                | Cmd::BlendFactor(_)
                | Cmd::StencilRef(_)
                | Cmd::DepthBounds(..)
                | Cmd::VertexBuffers { .. }
                | Cmd::IndexBuffer(_)
                | Cmd::Draw(..)
                | Cmd::DrawIndexed(..)
                | Cmd::DispatchMesh(..)
                | Cmd::OcclusionBegin(..)
                | Cmd::OcclusionEnd(..)
                | Cmd::Barriers(_)
                | Cmd::Barriers12(_)
                | Cmd::PassBegin(_)
                | Cmd::PassEnd => {}
                Cmd::ClearRtv(v, _) if attached(v) => {}
                Cmd::ClearDsv(v, ..) if dsv.is_some_and(|d| d.as_raw() == v.as_raw()) => {}
                _ => {
                    // diagnostics: what keeps a resolve that follows from being hinted
                    if rest
                        .iter()
                        .skip(k)
                        .take(64)
                        .any(|c| matches!(c, Cmd::Resolve(..)))
                    {
                        once12(&format!(
                            "resolve hint: stopped by {} before a resolve",
                            cmd_name(c)
                        ));
                        static WHY: std::sync::Once = std::sync::Once::new();
                        if let Cmd::Targets(v, d) = c
                            && !WHY.is_completed()
                        {
                            WHY.call_once(|| {
                                let slots: Vec<String> = (0..rts.len().max(v.len()))
                                    .map(|i| {
                                        crate::com::rtv_diff(
                                            rts.get(i).and_then(Option::as_ref),
                                            v.get(i).and_then(Option::as_ref),
                                        )
                                    })
                                    .collect();
                                log12(&format!(
                                    "resolve hint: targets differ: rtv {slots:?}, dsv {}",
                                    crate::com::dsv_diff(dsv, d.as_ref())
                                ))
                            });
                        }
                        static SEQ: std::sync::Once = std::sync::Once::new();
                        if !SEQ.is_completed() {
                            SEQ.call_once(|| {
                                log12(&format!(
                                    "resolve hint: sequence {}",
                                    hint_trace(rts, dsv.is_some(), rest)
                                ))
                            });
                        }
                    }
                    return (k, None);
                }
            }
        }
        (rest.len(), None)
    }

    /// Copies an upload-heap range to its GPU buffer (once per Execute); nothing for buffers
    /// the executor reads in place.
    pub(crate) fn sync(&mut self, r: &Arc<ResInner>, off: u64, len: u64) {
        let Some(m) = &r.cpu else { return };
        if r.is_in_place() {
            return;
        }
        let width = r.desc.Width;
        if off >= width {
            return;
        }
        let len = len.min(width - off);
        if len == 0 || !self.synced.insert((Arc::as_ptr(r) as usize, off, len)) {
            return;
        }
        let Some(buf) = r.gpu_buffer(self.core) else {
            return;
        };
        // The first gpu_buffer() may have just put the buffer over the mapping (in place):
        // the executor then reads the app's memory, and an update would rename it away.
        if r.is_in_place() {
            return;
        }
        if off + len > m.len() as u64 {
            return;
        }
        let Some(b) = box1(off, len, width) else {
            return;
        };
        let mut t = crate::prof::Scope::new(crate::prof::Ev::D12Sync);
        t.bytes = len as usize;
        // SAFETY: `len` bytes at `off` inside the mapping (checked); our own buffer.
        unsafe {
            self.ctx
                .UpdateSubresource(&buf, 0, Some(&b), m.ptr().add(off as usize).cast(), 0, 0)
        };
    }

    /// The GPU buffer at a virtual address range (synced if it is upload memory) and the
    /// offset into it.
    pub(crate) fn buffer_at(
        &mut self,
        va: u64,
        len: u64,
    ) -> Option<(ID3D11Buffer, u64, Arc<ResInner>)> {
        if let Some(i) = self
            .bufs
            .iter()
            .position(|(r, _)| va >= r.va && va - r.va < r.desc.Width)
        {
            let (r, b) = self.bufs[i].clone();
            let off = va - r.va;
            self.sync(&r, off, len);
            return Some((b, off, r));
        }
        let (r, off) = self.core.resolve_va(va)?;
        self.sync(&r, off, len);
        let b = r.gpu_buffer(self.core)?;
        if r.va != 0 {
            if self.bufs.len() >= LOOKUP_CACHE {
                let old = self.bufs.split_off(LOOKUP_CACHE - 1);
                if let Some(s) = self.spill.as_mut() {
                    s.0.extend(old);
                }
            }
            self.bufs.insert(0, (r.clone(), b.clone()));
        }
        Some((b, off, r))
    }

    fn root(&mut self, compute: bool) -> &mut Root {
        if compute {
            &mut self.cmp
        } else {
            &mut self.gfx
        }
    }

    /// Argument `param` of the current root signature, to be set (stamped as changed).
    fn arg(&mut self, compute: bool, param: u32) -> Option<&mut Arg> {
        self.stamp += 1;
        let g = self.stamp;
        let root = self.root(compute);
        if let Some(at) = root.gens.get_mut(param as usize) {
            *at = g;
        }
        root.args.get_mut(param as usize)
    }

    pub(crate) fn exec(&mut self, c: &Cmd) {
        use crate::prof::Ev;
        if matches!(
            c,
            Cmd::Barriers(_) | Cmd::Barriers12(_) | Cmd::PassBegin(_) | Cmd::PassEnd
        ) {
            return;
        }
        let _t = crate::prof::on().then(|| {
            crate::prof::Scope::new(match c {
                Cmd::Draw(..) | Cmd::DrawIndexed(..) | Cmd::DispatchMesh(..) => Ev::D12CDraw,
                Cmd::Dispatch(..) | Cmd::Indirect { .. } => Ev::D12CDispatch,
                Cmd::CopyBuffer { .. }
                | Cmd::CopyTexture { .. }
                | Cmd::CopyResource(..)
                | Cmd::Resolve(..) => Ev::D12CCopy,
                Cmd::Pso(_)
                | Cmd::RootSig { .. }
                | Cmd::Table { .. }
                | Cmd::Consts { .. }
                | Cmd::RootView { .. }
                | Cmd::VertexBuffers { .. }
                | Cmd::IndexBuffer(_)
                | Cmd::Topology(_)
                | Cmd::BlendFactor(_)
                | Cmd::StencilRef(_)
                | Cmd::DepthBounds(..) => Ev::D12CState,
                _ => Ev::D12COther,
            })
        });
        if self.predicated && predicated(c) {
            return;
        }
        self.track_fills(c);
        let ctx = self.ctx;
        // SAFETY (every block below): COM calls on the device's own context and objects, with
        // arrays that live through the call; queue work is serialized by `Core::replay`.
        match c {
            Cmd::Pso(p) => {
                self.pso = p.clone();
                self.pso_applied = false;
            }
            Cmd::Heaps(res, smp) => {
                self.dheaps = (res.clone(), smp.clone());
                // the stages' heap tables are sent again at their next bind
                self.memo = Default::default();
            }
            Cmd::RootSig { compute, sig } => {
                self.stamp += 1;
                let g = self.stamp;
                let root = self.root(*compute);
                let n = sig.as_ref().map_or(0, |s| s.model.params.len());
                root.sig = sig.clone();
                root.args = vec![Arg::None; n];
                root.gens = vec![g; n];
            }
            Cmd::Table {
                compute,
                param,
                handle,
            } => {
                if let Some(a) = self.arg(*compute, *param) {
                    *a = Arg::Table(*handle);
                }
            }
            Cmd::Consts {
                compute,
                param,
                offset,
                values,
            } => {
                // bounded by the root signature: the parameter's own number of constants
                let room = self.root(*compute).sig.as_ref().and_then(|sig| {
                    match sig.layout.params.get(*param as usize).map(|p| &p.binding) {
                        Some(Binding::Constants { num, .. }) => Some(*num as usize),
                        _ => None,
                    }
                });
                let Some(room) = room else {
                    once12(
                        "root constants for a parameter that is not a constants parameter: dropped",
                    );
                    return;
                };
                let room = u32::try_from(room).unwrap_or(u32::MAX);
                if let Some(a) = self.arg(*compute, *param) {
                    let mut v = match a {
                        Arg::Consts(v) => std::mem::take(v),
                        _ => Vec::new(),
                    };
                    if vmmate_d3d12::indirect::apply_root_constants(&mut v, room, *offset, values) {
                        *a = Arg::Consts(v);
                    } else {
                        // (unchanged: put back what was taken)
                        if let Arg::Consts(old) = a {
                            *old = v;
                        }
                        once12("root constants beyond the parameter's count: dropped");
                    }
                }
            }
            Cmd::RootView { compute, param, va } => {
                if let Some(a) = self.arg(*compute, *param) {
                    *a = Arg::View(*va);
                }
            }
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::Topology(t) => unsafe { ctx.IASetPrimitiveTopology(*t) },
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::Viewports(v) => unsafe { ctx.RSSetViewports(Some(v)) },
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::Scissors(r) => unsafe { ctx.RSSetScissorRects(Some(r)) },
            Cmd::BlendFactor(f) => {
                self.blend_factor = *f;
                self.pso_applied = false;
            }
            Cmd::StencilRef(r) => {
                self.stencil_ref = *r;
                self.pso_applied = false;
            }
            Cmd::DepthBounds(min, max) => self.depth_bounds = (*min, *max),
            Cmd::VertexBuffers { start, views } => {
                for (i, v) in views.iter().enumerate() {
                    if let Some(s) = self.vbs.get_mut(*start as usize + i) {
                        *s = *v;
                    }
                }
                self.vbs_dirty = true;
            }
            Cmd::IndexBuffer(v) => {
                self.ib = *v;
                self.ib_dirty = true;
            }
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::Targets(rts, dsv) => {
                // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                unsafe { ctx.OMSetRenderTargets(Some(rts), dsv.as_ref()) };
                self.parked = None;
                self.has_dsv = dsv.is_some();
                // (new outputs unbind the shader resources that read them)
                self.forget_sent();
            }
            // (parked targets come back first: a clear of a bound target folds into the next
            // pass's load action, as it would without the park)
            Cmd::ClearRtv(r, c) => {
                self.unpark_targets();
                // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                unsafe { ctx.ClearRenderTargetView(r, c) }
            }
            Cmd::ClearRtvRects(r, c, rects) => {
                self.unpark_targets();
                self.note_clear_in_query();
                if let Some(objs) = self.core.rect_clear_objects() {
                    crate::com::rect_clear_rtv(self.gpu, &objs, r, *c, rects);
                }
            }
            Cmd::ClearDsv(d, f, z, s) => {
                self.unpark_targets();
                // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                unsafe { ctx.ClearDepthStencilView(d, *f, *z, *s) }
            }
            Cmd::ClearDsvRects(d, f, z, s, rects) => {
                self.unpark_targets();
                self.note_clear_in_query();
                if let Some(objs) = self.core.rect_clear_objects() {
                    crate::com::rect_clear_dsv(self.gpu, &objs, d, *f, *z, *s, rects);
                }
            }
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::ClearUavFloat(u, v) => unsafe { ctx.ClearUnorderedAccessViewFloat(u, v) },
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::ClearUavUint(u, v) => unsafe { ctx.ClearUnorderedAccessViewUint(u, v) },
            Cmd::Draw(v, i, sv, si) => {
                if self.prepare_draw() {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.DrawInstanced(*v, *i, *sv, *si) };
                }
            }
            Cmd::DrawIndexed(n, i, si, bv, sinst) => {
                if self.prepare_draw() {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.DrawIndexedInstanced(*n, *i, *si, *bv, *sinst) };
                }
            }
            Cmd::Dispatch(x, y, z) => {
                if self.prepare_dispatch() {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.Dispatch(*x, *y, *z) };
                }
            }
            Cmd::DispatchMesh(x, y, z) => {
                if let Some(amp) = self.prepare_mesh() {
                    let _ = rec(self.gpu, |r| r.dispatch_mesh(amp, [*x, *y, *z], None));
                }
            }
            Cmd::CopyBuffer {
                dst,
                dst_off,
                src,
                src_off,
                n,
            } => self.copy_buffer(dst, *dst_off, src, *src_off, *n),
            Cmd::CopyTexture { dst, at, src, sbox } => self.copy_texture(dst, *at, src, *sbox),
            Cmd::CopyResource(d, s) => {
                if d.is_buffer() && s.is_buffer() {
                    self.copy_buffer(d, 0, s, 0, d.desc.Width.min(s.desc.Width));
                } else if let (Some(d), Some(s)) = (d.d11(), s.d11()) {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.CopyResource(&d, &s) };
                }
            }
            Cmd::Discard(r) => {
                if let Some(r) = r.d11() {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.DiscardResource(&r) };
                }
            }
            // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
            Cmd::DiscardView(v) => unsafe { ctx.DiscardView(v) },
            Cmd::Resolve(d, ds, s, ss, f) => {
                if let (Some(d), Some(s)) = (d.d11(), s.d11()) {
                    // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
                    unsafe { ctx.ResolveSubresource(&d, *ds, &s, *ss, *f) };
                }
            }
            Cmd::Upscale(job) => {
                let d11 = |r: &Option<Arc<ResInner>>| r.as_ref().and_then(|r| r.d11());
                let res = [
                    d11(&job.color),
                    d11(&job.depth),
                    d11(&job.motion),
                    d11(&job.exposure),
                    d11(&job.reactive),
                    d11(&job.output),
                ];
                let ctx: &ID3D11DeviceContext = ctx;
                if !crate::com::upscale::record_upscale(
                    ctx,
                    &job.gpu,
                    job.context,
                    &res,
                    job.params,
                ) {
                    once12("an upscale could not be recorded (no executor upscaling): skipped");
                }
            }
            Cmd::Bundle(cmds) => {
                for c in cmds.iter() {
                    self.exec(c);
                }
            }
            Cmd::Indirect {
                sig,
                max,
                args,
                off,
                count,
            } => self.execute_indirect(sig, *max, args, *off, count.as_ref()),
            Cmd::Timestamp(h, i) => {
                if let Some((_, id)) = &h.gpu {
                    // a GPU-mode heap (the mode never leaves GPU): the GPU writes it, an unsampled one
                    // repeating the command buffer's previous value
                    let (id, at) = (*id, u64::from(*i) * 8);
                    let _ = rec(self.gpu, |r| r.gpu_timestamp_repeat(id, at));
                } else if let Some(v) = h.values.get(*i as usize) {
                    // GPU mode without the heap's buffer (it could not be made): the GPU clock
                    // estimated from the device's calibration, so values match the frequency
                    let mode = crate::recorder::ts::switch_on()
                        .then(|| rec(self.gpu, |r| r.ts_mode()))
                        .flatten();
                    let t = match mode {
                        Some(crate::recorder::ts::Mode::Gpu(c)) => c.gpu_at(crate::com::tsq::qpc()),
                        _ => now_ns(),
                    };
                    v.store(t, Ordering::Relaxed);
                }
            }
            Cmd::OcclusionBegin(h, i, binary) => {
                if let Some((_, first)) = &h.cells {
                    rec(self.gpu, |r| r.occlusion_begin(first + i, *binary));
                    self.open_queries += 1;
                }
            }
            Cmd::OcclusionEnd(h, i, _) => {
                if let Some((_, first)) = &h.cells {
                    rec(self.gpu, |r| r.occlusion_end(first + i));
                    self.open_queries = self.open_queries.saturating_sub(1);
                }
            }
            Cmd::ResolveOcclusion {
                heap,
                start,
                n,
                dst,
                off,
                visible,
                ..
            } => self.resolve_occlusion(heap, *start, *n, dst, *off, *visible),
            Cmd::ResolveTimestamps {
                heap: _,
                start: _,
                n,
                dst,
                off,
                fill: Some(v),
            } => {
                let vals: Vec<u8> = std::iter::repeat_n(*v, *n as usize)
                    .flat_map(u64::to_le_bytes)
                    .collect();
                self.write_buffer(dst, *off, &vals);
            }
            Cmd::ResolveTimestamps {
                heap,
                start,
                n,
                dst,
                off,
                fill: None,
            } if heap.gpu.is_some() => {
                if let Some((src, _)) = &heap.gpu {
                    self.copy_buffer(dst, *off, src, u64::from(*start) * 8, u64::from(*n) * 8);
                }
            }
            Cmd::ResolveTimestamps {
                heap,
                start,
                n,
                dst,
                off,
                fill: None,
            } => {
                let vals: Vec<u8> = heap
                    .values
                    .iter()
                    .skip(*start as usize)
                    .take(*n as usize)
                    .flat_map(|v| v.load(Ordering::Relaxed).to_le_bytes())
                    .collect();
                self.write_buffer(dst, *off, &vals);
            }
            Cmd::SoSet(start, n, views) => {
                match crate::so12::set_targets(&mut self.so, *start, *n, views.as_deref()) {
                    Ok(()) => self.send_so(),
                    Err(why) => once12(why),
                }
            }
            Cmd::SoQuery(h, at) => {
                if let Some((_, id)) = h.so.as_ref() {
                    let _ = rec(self.gpu, |r| r.so_query(*id, *at));
                }
            }
            Cmd::SoResolve {
                heap,
                src_off,
                n,
                dst,
                off,
                zero,
            } => self.so_resolve(heap, (*src_off, *n), dst, *off, *zero),
            Cmd::Predicate(p, op) => self.set_predicate(p.as_ref(), *op),
            Cmd::Barriers(_) | Cmd::Barriers12(_) | Cmd::PassBegin(_) | Cmd::PassEnd => {}
        }
    }

    /// Keeps `known` current: an occlusion fill records its value, any other write to a
    /// buffer (copies, timestamp resolves) forgets that buffer's entries.
    fn track_fills(&mut self, c: &Cmd) {
        let dst = match c {
            Cmd::CopyBuffer { dst, .. } | Cmd::CopyResource(dst, _) => dst,
            Cmd::CopyTexture {
                dst: Loc::Sub(dst, _) | Loc::Placed(dst, _),
                ..
            } => dst,
            Cmd::ResolveTimestamps { dst, .. } | Cmd::SoResolve { dst, .. } => dst,
            Cmd::ResolveOcclusion { dst, n, off, .. } => {
                // counted results land when the GPU gets there: a predicate over them in this
                // Execute draws (unknown: never a wait)
                let key = Arc::as_ptr(dst) as usize;
                self.known.retain(|k| k.0 != key);
                if self.known.len() < KNOWN_FILLS
                    && let Some(end) = u64::from(*n)
                        .checked_mul(8)
                        .and_then(|b| off.checked_add(b))
                {
                    self.known.push((key, *off, end, OCCLUSION_PENDING));
                }
                return;
            }
            // stream output writes its targets and words, which need no UAV access
            Cmd::SoSet(..) => {
                self.known.clear();
                return;
            }
            _ => return,
        };
        let key = Arc::as_ptr(dst) as usize;
        if self.known.is_empty() && !matches!(c, Cmd::ResolveTimestamps { fill: Some(_), .. }) {
            return;
        }
        self.known.retain(|k| k.0 != key);
        if let Cmd::ResolveTimestamps {
            n,
            off,
            fill: Some(v),
            ..
        } = c
            && (dst.desc.Flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS).0 == 0
            && self.so.iter().all(|v| v.location == 0)
            && self.known.len() < KNOWN_FILLS
            && let Some(end) = u64::from(*n)
                .checked_mul(8)
                .and_then(|b| off.checked_add(b))
        {
            self.known.push((key, *off, end, *v));
        }
    }

    /// ResolveQueryData of a counted occlusion heap: the GPU copies the cells into `dst`
    /// (readback memory in place, a buffer the GPU owns) in queue order. A destination it
    /// cannot write gets "visible", as before.
    fn resolve_occlusion(
        &mut self,
        h: &Arc<QueryHeapInner>,
        start: u32,
        n: u32,
        dst: &Arc<ResInner>,
        off: u64,
        visible: u64,
    ) {
        let Some((_, first)) = &h.cells else {
            return;
        };
        let bytes = u64::from(n) * 8;
        if off.checked_add(bytes).is_none_or(|e| e > dst.desc.Width) || !dst.is_buffer() {
            once12("query results past the destination buffer: dropped");
            return;
        }
        let id = |b: ID3D11Buffer| b.cast_object_ref::<crate::com::Buffer>().ok().map(|b| b.id);
        let target = if dst.cpu.is_some() {
            match dst.readback_region(off, bytes) {
                Some((addr, len)) => Some(vmmate_gpucmd::occlusion::Dst::Memory { addr, len }),
                // a buffer over the CPU memory itself (in place): the GPU writes the memory
                None => dst
                    .gpu_buffer(self.core)
                    .filter(|_| dst.is_in_place())
                    .and_then(id)
                    .map(|id| vmmate_gpucmd::occlusion::Dst::Buffer { id, offset: off }),
            }
        } else {
            dst.gpu_buffer(self.core)
                .and_then(id)
                .map(|id| vmmate_gpucmd::occlusion::Dst::Buffer { id, offset: off })
        };
        match target {
            Some(d) => {
                if dst.cpu.is_some() {
                    dst.mark_shared(self.core);
                }
                rec(self.gpu, |r| r.occlusion_copy(first + start, n, d));
            }
            None => {
                once12("ResolveQueryData: occlusion results into this buffer read visible");
                let vals: Vec<u8> = std::iter::repeat_n(visible, n as usize)
                    .flat_map(u64::to_le_bytes)
                    .collect();
                self.write_buffer(dst, off, &vals);
            }
        }
    }

    /// SetPredication at this point of the replay: reads the 64-bit predicate as the GPU
    /// sees it now (upload/readback memory directly, GPU memory through a staging copy: one
    /// stall per SetPredication on a GPU-written predicate). EQUAL_ZERO skips while it is
    /// zero, NOT_EQUAL_ZERO while it is not. An unreadable predicate draws (never hides).
    fn set_predicate(&mut self, p: Option<&(Arc<ResInner>, u64)>, op: D3D12_PREDICATION_OP) {
        let Some((r, off)) = p else {
            self.predicated = false;
            return;
        };
        let key = Arc::as_ptr(r) as usize;
        let known = self
            .known
            .iter()
            .find(|k| k.0 == key && k.1 <= *off && off + 8 <= k.2)
            .map(|k| k.3);
        let v = known.or_else(|| {
            self.read_buffer(r, *off, 8, crate::bstats::col::RB_D12_PRED)
                .and_then(|b| <[u8; 8]>::try_from(b.as_slice()).ok())
                .map(u64::from_le_bytes)
        });
        if known == Some(OCCLUSION_PENDING) {
            self.predicated = false;
            return;
        }
        self.predicated = match v {
            Some(v) => (v == 0) == (op == D3D12_PREDICATION_OP_EQUAL_ZERO),
            None => {
                once12("SetPredication: predicate unreadable: not predicated");
                false
            }
        };
    }

    /// Bytes `off..off + n` of a buffer as the GPU sees them at this point of the replay:
    /// upload and readback memory directly, GPU memory through a staging copy (a stall,
    /// counted in `rb_d12` and its origin column `origin`, a `col::RB_D12_*`).
    /// None when the range is not inside the buffer.
    fn read_buffer(
        &mut self,
        r: &Arc<ResInner>,
        off: u64,
        n: u64,
        origin: usize,
    ) -> Option<Vec<u8>> {
        let end = off.checked_add(n)?;
        if n == 0 || end > r.desc.Width || !r.is_buffer() {
            return None;
        }
        // (an in-place readback buffer may have GPU writes pending: read through the GPU)
        if let Some(m) = r
            .cpu
            .as_ref()
            .filter(|_| !(r.is_in_place() && is_readback(r)))
        {
            if end > m.len() as u64 {
                return None;
            }
            // SAFETY: `n` bytes at `off` inside the mapping (checked).
            return Some(unsafe {
                std::slice::from_raw_parts(m.ptr().add(off as usize), n as usize).to_vec()
            });
        }
        let src = r.gpu_buffer(self.core)?;
        let bytes = u32::try_from(n).ok()?.checked_next_multiple_of(16)?;
        let sd = D3D11_BUFFER_DESC {
            ByteWidth: bytes,
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut st = None;
        let ctx = self.ctx;
        // SAFETY: COM calls on our own objects; the box is inside the source (checked against
        // Width, which the GPU buffer covers) and the staging buffer holds at least `n` bytes.
        unsafe {
            self.core.d11.CreateBuffer(&sd, None, Some(&mut st)).ok()?;
            let st = st?;
            let bx = box1(off, n, r.desc.Width)?;
            ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, &src, 0, Some(&bx));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
            // the Map above counted the readback and its time (rb_buf or rb_map): this only
            // says it came from the D3D12 replay, and from where
            rb_d12(origin);
            let v = std::slice::from_raw_parts(m.pData.cast::<u8>(), n as usize).to_vec();
            ctx.Unmap(&st, 0);
            Some(v)
        }
    }

    /// Writes `data` at `off` of a buffer (its CPU memory, or its GPU buffer). Out of range:
    /// dropped with one log line.
    fn write_buffer(&mut self, r: &Arc<ResInner>, off: u64, data: &[u8]) {
        let n = data.len() as u64;
        if n == 0 {
            return;
        }
        if off.checked_add(n).is_none_or(|e| e > r.desc.Width) || !r.is_buffer() {
            once12("query results past the destination buffer: dropped");
            return;
        }
        if let Some(m) = &r.cpu {
            if off + n <= m.len() as u64 {
                // SAFETY: `n` bytes at `off` inside the mapping (checked).
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        m.ptr().add(off as usize),
                        data.len(),
                    )
                };
            }
            return;
        }
        let Some(b) = r.gpu_buffer(self.core) else {
            return;
        };
        let Some(bx) = box1(off, n, r.desc.Width) else {
            once12("buffer write past 4 GiB: dropped");
            return;
        };
        // SAFETY: `data` holds the box's bytes; our own buffer.
        unsafe {
            self.ctx
                .UpdateSubresource(&b, 0, Some(&bx), data.as_ptr().cast(), 0, 0)
        };
    }

    /// ExecuteIndirect on the replay: the count and the argument records are read where the
    /// GPU left them (a stall for GPU-written buffers; phase 2 encodes indirect commands), and
    /// each record's arguments run as the equivalent direct commands. Only whole records
    /// inside the argument buffer run ([`vmmate_d3d12::indirect::plan`]).
    fn execute_indirect(
        &mut self,
        sig: &vmmate_d3d12::indirect::Signature,
        max: u32,
        args: &Arc<ResInner>,
        off: u64,
        count: Option<&(Arc<ResInner>, u64)>,
    ) {
        self.execute_indirect_routes(sig, max, args, off, count);
        // (with the GPU route's switch only: default-off behaviour is unchanged)
        if gpu_indirect12() {
            self.reset_after_indirect(sig);
        }
    }

    /// D3D12's state leakage rule (IndirectDrawing spec, "State leakage"), with
    /// `VMMATE_D3D12_GPU_INDIRECT=1`: after ExecuteIndirect every binding its signature sets is
    /// reset, whatever the records held and whichever route ran them: root constants to 0,
    /// root views to a null view, its vertex buffer slots and the index buffer to null.
    fn reset_after_indirect(&mut self, sig: &vmmate_d3d12::indirect::Signature) {
        use vmmate_d3d12::indirect::ArgKind;
        let compute = sig.compute();
        for &(kind, _) in &sig.args {
            let c = match kind {
                ArgKind::Constant { param, dest, num } => Cmd::Consts {
                    compute,
                    param,
                    offset: dest,
                    values: vec![0; num as usize],
                },
                ArgKind::Cbv { param } => Cmd::RootView {
                    compute,
                    param,
                    va: 0,
                },
                ArgKind::VertexBuffer { slot } => Cmd::VertexBuffers {
                    start: slot,
                    views: vec![D3D12_VERTEX_BUFFER_VIEW::default()],
                },
                ArgKind::IndexBuffer => Cmd::IndexBuffer(None),
                _ => continue,
            };
            self.exec(&c);
        }
    }

    fn execute_indirect_routes(
        &mut self,
        sig: &vmmate_d3d12::indirect::Signature,
        max: u32,
        args: &Arc<ResInner>,
        off: u64,
        count: Option<&(Arc<ResInner>, u64)>,
    ) {
        use vmmate_d3d12::indirect::{Budget, Decoded, Refused, decode, plan, span};
        if gpu_indirect12() {
            let placed = args.is_placed() || count.is_some_and(|(c, _)| c.is_placed());
            match self.execute_indirect_gpu(sig, max, args, off, count) {
                Ok(()) => {
                    count_route(None, placed);
                    return;
                }
                Err(k) => count_route(Some(k), placed),
            }
        }
        // A plain dispatch signature without a count buffer (Godot's): each record is a
        // DispatchIndirect the GPU reads where it is, in queue order (no CPU read-back stall).
        if gpu_read_indirect(sig, count.is_some()) {
            let (n, cut) = plan(sig, max, None, off, args.desc.Width);
            if cut {
                once12(
                    "ExecuteIndirect records past the argument buffer or the command limit: cut",
                );
            }
            let Some(len) = span(sig, n) else {
                return;
            };
            // (upload memory reaches the GPU first)
            self.sync(args, off, len);
            let Some(b) = args.gpu_buffer(self.core) else {
                return;
            };
            let base = off;
            if !self.prepare_dispatch() {
                return;
            }
            for i in 0..u64::from(n) {
                let Some(at) = i
                    .checked_mul(u64::from(sig.stride))
                    .and_then(|o| o.checked_add(base))
                    .and_then(|o| u32::try_from(o).ok())
                    .filter(|o| o.is_multiple_of(4))
                else {
                    once12("ExecuteIndirect dispatch arguments past 4 GiB or unaligned: cut");
                    break;
                };
                // SAFETY: a call on the device's own context and buffer (queue order:
                // Core::replay); the records lie inside the buffer (`plan`).
                unsafe { self.ctx.DispatchIndirect(&b, at) };
            }
            return;
        }
        let count = match count {
            Some((c, coff)) => match self
                .read_buffer(c, *coff, 4, crate::bstats::col::RB_D12_IND)
                .and_then(|b| b.try_into().ok())
            {
                Some(b) => Some(u32::from_le_bytes(b)),
                None => {
                    once12("ExecuteIndirect count outside its buffer: dropped");
                    return;
                }
            },
            None => None,
        };
        let (n, cut) = plan(sig, max, count, off, args.desc.Width);
        if cut {
            once12("ExecuteIndirect records past the argument buffer or the command limit: cut");
        }
        let Some(len) = span(sig, n) else {
            return;
        };
        let Some(bytes) = self.read_buffer(args, off, len, crate::bstats::col::RB_D12_IND) else {
            once12("ExecuteIndirect argument buffer unreadable: dropped");
            return;
        };
        let compute = sig.compute();
        const _: () = assert!(
            vmmate_d3d12::indirect::INDEX_R16_UINT as i32 == DXGI_FORMAT_R16_UINT.0
                && vmmate_d3d12::indirect::INDEX_R32_UINT as i32 == DXGI_FORMAT_R32_UINT.0
        );
        let mut budget = Budget::default();
        for i in 0..n as usize {
            let Some(rec) = i
                .checked_mul(sig.stride as usize)
                .and_then(|at| bytes.get(at..))
            else {
                break;
            };
            let Some(decoded) = decode(sig, rec) else {
                break;
            };
            // the whole record is validated (and its work charged) before any argument of it
            // is applied: a skipped record leaves no partial state behind
            match budget.admit(&decoded) {
                Ok(()) => {}
                Err(Refused::IndexFormat(_)) => {
                    once12("ExecuteIndirect index buffer view format: record skipped");
                    continue;
                }
                Err(Refused::Work) => {
                    once12(
                        "ExecuteIndirect past its work limit (vertices x instances, groups): cut",
                    );
                    break;
                }
            }
            for d in decoded {
                let c = match d {
                    Decoded::Draw {
                        vertices,
                        instances,
                        first_vertex,
                        first_instance,
                    } => Cmd::Draw(vertices, instances, first_vertex, first_instance),
                    Decoded::DrawIndexed {
                        indices,
                        instances,
                        first_index,
                        base_vertex,
                        first_instance,
                    } => Cmd::DrawIndexed(
                        indices,
                        instances,
                        first_index,
                        base_vertex,
                        first_instance,
                    ),
                    Decoded::Dispatch([x, y, z]) => Cmd::Dispatch(x, y, z),
                    Decoded::DispatchMesh([x, y, z]) => Cmd::DispatchMesh(x, y, z),
                    Decoded::VertexBuffer {
                        slot,
                        va,
                        size,
                        stride,
                    } => Cmd::VertexBuffers {
                        start: slot,
                        views: vec![D3D12_VERTEX_BUFFER_VIEW {
                            BufferLocation: va,
                            SizeInBytes: size,
                            StrideInBytes: stride,
                        }],
                    },
                    // the format is R16_UINT or R32_UINT (Budget::admit)
                    Decoded::IndexBuffer { va, size, format } => {
                        Cmd::IndexBuffer(Some(D3D12_INDEX_BUFFER_VIEW {
                            BufferLocation: va,
                            SizeInBytes: size,
                            Format: DXGI_FORMAT(format as i32),
                        }))
                    }
                    Decoded::Constant {
                        param,
                        dest,
                        values,
                    } => Cmd::Consts {
                        compute,
                        param,
                        offset: dest,
                        values,
                    },
                    Decoded::Cbv { param, va } => Cmd::RootView { compute, param, va },
                };
                self.exec(&c);
            }
        }
    }

    /// ExecuteIndirect's GPU route (`VMMATE_D3D12_GPU_INDIRECT=1`): each command an indirect
    /// draw or dispatch on the argument buffer at its record's offset, preceded by its count
    /// gate when the call has a count buffer, all under one recorder lock. The records and the
    /// count are never read here, so this thread never waits for the GPU. Err: the CPU route
    /// runs the call instead (nothing was sent), by kind.
    fn execute_indirect_gpu(
        &mut self,
        sig: &vmmate_d3d12::indirect::Signature,
        max: u32,
        args: &Arc<ResInner>,
        off: u64,
        count: Option<&(Arc<ResInner>, u64)>,
    ) -> std::result::Result<(), vmmate_d3d12::indirect::CpuRoute> {
        use crate::recorder::{CountGate, IndirectFallback};
        use vmmate_d3d12::indirect::{
            CpuRoute, GpuCommand, RootArg, gpu_count, gpu_plan, gpu_signature, span,
        };
        let roots_on = gpu_indirect_roots();
        let gs = gpu_signature(sig, roots_on)?;
        let cmd = gs.cmd;
        let p = gpu_plan(sig, max, count.is_some(), off, args.desc.Width)?;
        let counted = match count {
            Some((c, coff)) => match gpu_count(*coff, c.desc.Width)?.filter(|_| c.is_buffer()) {
                Some(o) => Some((c, *coff, o)),
                None => {
                    once12("ExecuteIndirect count outside its buffer: dropped");
                    return Ok(());
                }
            },
            None => None,
        };
        if p.cut {
            once12("ExecuteIndirect records past the argument buffer or the command limit: cut");
        }
        let Some(len) = span(sig, p.n) else {
            return Ok(());
        };
        let draw = cmd != GpuCommand::Dispatch;
        // the pipeline first: its stream output decides the route
        let ready = if draw {
            self.prepare_draw()
        } else {
            self.prepare_dispatch()
        };
        if !ready {
            return Ok(());
        }
        // (every command carries a gate: its work share, and the count when there is one)
        match rec(self.gpu, |r| r.indirect12_ready(true, draw)) {
            Some(Err(IndirectFallback::Consumer)) => return Err(CpuRoute::Consumer),
            Some(Err(IndirectFallback::StreamOutput)) => return Err(CpuRoute::StreamOutput),
            Some(Ok(())) => {}
            None => return Ok(()),
        }
        // the call header (protocol 1.34): the records' root arguments, and one validation
        // pass for the whole call; root arguments need it (an older executor: CPU route)
        let call = roots_on && rec(self.gpu, |r| r.supports_indirect_call()) == Some(true);
        if !gs.roots.is_empty() && !call {
            return Err(CpuRoute::Consumer);
        }
        // (the executor builds its root fill kernel at start and says whether it did)
        if !gs.roots.is_empty() && rec(self.gpu, |r| r.supports_root_fill()) != Some(true) {
            return Err(CpuRoute::FillKernel);
        }
        let ops = if gs.roots.is_empty() {
            Vec::new()
        } else {
            self.root_ops(&gs.roots, draw)?
        };
        // root CBVs: every buffer an address can name, readable on the GPU where it is
        if gs.roots.iter().any(|r| matches!(r, RootArg::Cbv { .. })) {
            self.core.register_root_vas()?;
        }
        // (upload memory reaches the GPU first)
        self.sync(args, off, len);
        let (count_id, count_at) = match counted {
            Some((c, coff, o)) => {
                self.sync(c, coff, 4);
                let Some(cb) = c.gpu_buffer(self.core) else {
                    return Ok(());
                };
                (id_of!(Buffer, Some(&cb)), o)
            }
            None => (0, 0),
        };
        let Some(b) = args.gpu_buffer(self.core) else {
            return Ok(());
        };
        let id = id_of!(Buffer, Some(&b));
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        let sent = rec(self.gpu, |r| {
            if call {
                r.begin_indirect_call(id, p.first, p.stride, p.n, p.at, ops);
            }
            let mut sent = Ok(());
            for i in 0..p.n {
                let g = Some(CountGate {
                    buffer: count_id,
                    offset: count_at,
                    index: i,
                    work: p.work,
                });
                let at = p.offset(i);
                let done = match cmd {
                    GpuCommand::Draw => r.draw_indirect_gated(id, at, false, g),
                    GpuCommand::DrawIndexed => r.draw_indirect_gated(id, at, true, g),
                    GpuCommand::Dispatch => r.dispatch_indirect_gated(id, at, g),
                };
                if let Err(f) = done {
                    sent = Err((i, f));
                    break;
                }
            }
            if call {
                r.end_indirect_call();
            }
            sent
        });
        // (indirect12_ready checked what the recorder refuses, under the same state)
        match sent {
            Some(Err((0, f))) => Err(match f {
                IndirectFallback::Consumer => CpuRoute::Consumer,
                IndirectFallback::StreamOutput => CpuRoute::StreamOutput,
            }),
            Some(Err(_)) => {
                once12("ExecuteIndirect GPU route refused mid-call: rest dropped");
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The GPU route's root ops (`vmmate_gpucmd::roots::encode`d) for `roots` under the
    /// current root signature and pipeline: each argument's place in a record, the parameter's
    /// constants as the list set them, and the slot each stage the call runs reads it from
    /// (`bind_stage`'s, `vmmate_d3d12::layout::root_cb_slot`).
    fn root_ops(
        &self,
        roots: &[vmmate_d3d12::indirect::RootArg],
        draw: bool,
    ) -> std::result::Result<Vec<u32>, vmmate_d3d12::indirect::CpuRoute> {
        use vmmate_d3d12::indirect::{CpuRoute, ROOT_STAGES, root_ops};
        let root = if draw { &self.gfx } else { &self.cmp };
        let sig = root.sig.as_ref().ok_or(CpuRoute::RootTable)?;
        let pso = self.pso.as_ref();
        let own = ROOT_STAGES.map(|s| {
            pso.and_then(|p| p.binds[stage_index(s)].as_deref())
                .map(Vec::as_slice)
        });
        let gs = pso.is_some_and(|p| p.gs.is_some());
        let tess = pso.is_some_and(|p| p.hs.is_some());
        let runs = if draw {
            [true, true, gs, tess, tess, false]
        } else {
            [false, false, false, false, false, true]
        };
        let ops = root_ops(roots, &sig.layout, own, runs, |param| {
            match root.args.get(param as usize) {
                Some(Arg::Consts(v)) => v.clone(),
                _ => Vec::new(),
            }
        })?;
        Ok(vmmate_gpucmd::roots::encode(
            &crate::indirect12::gpucmd_ops(ops),
        ))
    }

    pub(crate) fn apply_pso(&mut self) -> bool {
        let _t = crate::prof::Scope::new(crate::prof::Ev::D12Pso);
        let Some(p) = self.pso.clone() else {
            crate::stats::COUNTS.d12_no_pso.bump();
            once12("draw or dispatch without a pipeline state: skipped");
            return false;
        };
        if self.pso_applied {
            return true;
        }
        let ctx = self.ctx;
        // SAFETY: COM calls on the device's own context and objects.
        unsafe {
            if p.compute {
                ctx.CSSetShader(p.cs.as_ref(), None);
            } else {
                ctx.VSSetShader(p.vs.as_ref(), None);
                ctx.PSSetShader(p.ps.as_ref(), None);
                ctx.GSSetShader(p.gs.as_ref(), None);
                ctx.HSSetShader(p.hs.as_ref(), None);
                ctx.DSSetShader(p.ds.as_ref(), None);
                ctx.IASetInputLayout(p.il.as_ref());
                ctx.OMSetBlendState(p.blend.as_ref(), Some(&self.blend_factor), p.sample_mask);
                ctx.RSSetState(p.raster.as_ref());
                ctx.OMSetDepthStencilState(p.depth.as_ref(), self.stencil_ref);
            }
        }
        self.pso_applied = true;
        true
    }

    pub(crate) fn apply_ia(&mut self) {
        let _t = crate::prof::Scope::new(crate::prof::Ev::D12Ia);
        let ctx = self.ctx;
        if self.vbs_dirty {
            self.vbs_dirty = false;
            let n = self
                .vbs
                .iter()
                .rposition(|v| v.BufferLocation != 0)
                .map_or(0, |i| i + 1);
            let mut bufs: Vec<Option<ID3D11Buffer>> = Vec::with_capacity(n);
            let mut strides = Vec::with_capacity(n);
            let mut offsets = Vec::with_capacity(n);
            // each view's SizeInBytes: the executor reads 0 past a view's end, not the bytes
            // of the buffer behind it (D3D12 bounds vertex reads by the view)
            let mut sizes = [u32::MAX; vmmate_gpucmd::cmd::limits::VERTEX_BUFFERS as usize];
            for i in 0..n {
                let v = self.vbs[i];
                // (an offset past 32 bits cannot be expressed: unbound, never truncated)
                let b = (v.BufferLocation != 0)
                    .then(|| self.buffer_at(v.BufferLocation, u64::from(v.SizeInBytes)))
                    .flatten()
                    .and_then(|(b, off, _)| Some((b, u32::try_from(off).ok()?)));
                strides.push(v.StrideInBytes);
                offsets.push(b.as_ref().map_or(0, |b| b.1));
                if b.is_some()
                    && let Some(s) = sizes.get_mut(i)
                {
                    *s = v.SizeInBytes;
                }
                bufs.push(b.map(|b| b.0));
            }
            let _ = rec(self.gpu, |r| r.set_vertex_buffer_sizes(0, &sizes));
            if n > 0 {
                // SAFETY: arrays of `n` elements that outlive the call.
                unsafe {
                    ctx.IASetVertexBuffers(
                        0,
                        n as u32,
                        Some(bufs.as_ptr()),
                        Some(strides.as_ptr()),
                        Some(offsets.as_ptr()),
                    )
                };
            }
        }
        if self.ib_dirty {
            self.ib_dirty = false;
            let ib = self.ib.and_then(|v| {
                let b = self.buffer_at(v.BufferLocation, u64::from(v.SizeInBytes))?;
                Some((b.0, v.Format, u32::try_from(b.1).ok()?))
            });
            // SAFETY: COM call with our own buffer (or none).
            unsafe {
                match &ib {
                    Some((b, f, o)) => ctx.IASetIndexBuffer(b, *f, *o),
                    None => ctx.IASetIndexBuffer(None, DXGI_FORMAT_R16_UINT, 0),
                }
            }
        }
    }

    pub(crate) fn prepare_draw(&mut self) -> bool {
        if self.pso.as_ref().is_some_and(|p| p.mesh) {
            once12("draw with a mesh pipeline state (only DispatchMesh draws it): skipped");
            return false;
        }
        self.unpark_targets();
        if !self.apply_pso() {
            return false;
        }
        if self.core.caps.depth_bounds && !self.apply_depth_bounds() {
            return false;
        }
        self.apply_ia();
        let gs = self.pso.as_ref().is_some_and(|p| p.gs.is_some());
        let tess = self.pso.as_ref().is_some_and(|p| p.hs.is_some());
        self.bind_stage(Stage::Vertex, false);
        self.bind_stage(Stage::Pixel, false);
        if gs {
            self.bind_stage(Stage::Geometry, false);
        }
        if tess {
            self.bind_stage(Stage::Hull, false);
            self.bind_stage(Stage::Domain, false);
        }
        true
    }

    /// The depth bounds test of the next draw (DepthBoundsTestSupported answered TRUE,
    /// d3d12-raster.md): the pipeline's enable and the list's range, resolved by the D3D12
    /// rules (`vmmate_d3d12::raster`) and sent to the recorder when it changed. False: the
    /// range is inverted and a depth buffer is bound, so every pixel fails; Metal has no such
    /// range, so the draw is dropped. (Without a depth buffer the test passes.)
    fn apply_depth_bounds(&mut self) -> bool {
        use vmmate_d3d12::raster::{DepthBounds, depth_bounds};
        let on = self.pso.as_ref().is_some_and(|p| p.depth_bounds);
        let b = depth_bounds(on, self.depth_bounds.0, self.depth_bounds.1);
        if b == DepthBounds::Never && self.has_dsv {
            once12("draw with an inverted depth bounds range: skipped (every pixel fails)");
            return false;
        }
        let w = b.wire();
        if self.depth_bounds_sent != Some(w) {
            let _ = rec(self.gpu, |r| r.set_depth_bounds(w.0, w.1));
            self.depth_bounds_sent = Some(w);
        }
        true
    }

    /// A DispatchMesh's pipeline and bindings: the mesh shader's in the vertex stage's D3D11
    /// tables, the amplification shader's in the geometry stage's (d3d12-mesh.md D1). The
    /// amplification shader's id (0: none); None: no mesh pipeline state is set.
    pub(crate) fn prepare_mesh(&mut self) -> Option<u32> {
        let Some(amp) = self
            .pso
            .as_ref()
            .filter(|p| p.mesh)
            .map(|p| id_of!(GeometryShader, p.amp.as_ref()))
        else {
            crate::stats::COUNTS.d12_no_pso.bump();
            once12("DispatchMesh without a mesh pipeline state: skipped");
            return None;
        };
        self.unpark_targets();
        if !self.apply_pso() {
            return None;
        }
        self.bind_stage(Stage::Mesh, false);
        self.bind_stage(Stage::Pixel, false);
        if amp != 0 {
            self.bind_stage(Stage::Amplification, false);
        }
        Some(amp)
    }

    /// Logs a rectangle clear inside an open occlusion query, whose count its draw adds to.
    fn note_clear_in_query(&self) {
        if self.open_queries != 0 {
            once12("a rectangle clear inside an occlusion query adds to its count");
        }
    }

    /// The render targets a dispatch unbound ([`Replay::bind_stage`]) back on the D3D11
    /// context: D3D12 keeps them across dispatches, so a draw may follow without
    /// OMSetRenderTargets.
    fn unpark_targets(&mut self) {
        let Some((rts, dsv)) = self.parked.take() else {
            return;
        };
        // SAFETY: a call on the device's own context and objects (queue order: Core::replay).
        unsafe { self.ctx.OMSetRenderTargets(Some(&rts), dsv.as_ref()) };
        // (new outputs unbind the shader resources that read them)
        self.forget_sent();
    }

    pub(crate) fn prepare_dispatch(&mut self) -> bool {
        if !self.pso.as_ref().is_some_and(|p| p.compute) {
            crate::stats::COUNTS.d12_no_pso.bump();
            once12("Dispatch without a compute pipeline state: skipped");
            return false;
        }
        // a compute PSO after a graphics one (and back) re-applies
        self.pso_applied = false;
        if !self.apply_pso() {
            return false;
        }
        self.pso_applied = false;
        self.bind_stage(Stage::Compute, true);
        true
    }

    /// Binds the current root signature's parameters visible to `stage` into its D3D11 slots:
    /// the pipeline's own per-stage bindings when its shader binds through a map of the
    /// registers it uses, else every visible parameter by the root signature's layout.
    pub(crate) fn bind_stage(&mut self, stage: Stage, compute: bool) {
        let _t = crate::prof::Scope::new(crate::prof::Ev::D12Bind);
        let root = if compute {
            &mut self.cmp
        } else {
            &mut self.gfx
        };
        let Some(sig) = root.sig.clone() else {
            return;
        };
        // (taken for the call: nothing below changes the root arguments)
        let args = std::mem::take(&mut root.args);
        let si = stage_index(stage);
        let own = self.pso.as_ref().and_then(|p| p.binds[si].clone());
        // the D3D11 tables the stage fills (a mesh shader's are the vertex stage's, an
        // amplification shader's the geometry stage's): what was sent there is kept per table
        let table = d3d11_table(stage);
        let ti = stage_index(table);
        let memo = StageMemo {
            stage: si,
            sig: Arc::as_ptr(&sig) as usize,
            binds: own.as_ref().map_or(0, |b| Arc::as_ptr(b) as usize),
            heaps: super::desc_writes(),
            gens: root
                .gens
                .iter()
                .zip(&args)
                .map(|(g, a)| if matches!(a, Arg::Consts(_)) { 0 } else { *g })
                .collect(),
        };
        if self.sent[ti].is_some() && self.memo[ti].as_ref() == Some(&memo) {
            let _m = crate::prof::Scope::new(crate::prof::Ev::D12Memo);
            // only root constants changed: upload them (same buffers, same slots)
            let mut st = StageSlots::default();
            match &own {
                Some(binds) => {
                    for b in binds.iter().filter(|b| matches!(b.src, Src::Constants)) {
                        self.bind_one(&sig, &args, b, &mut st);
                    }
                }
                None => self.bind_layout_consts(&sig, &args, stage, &mut st),
            }
            if compute {
                self.cmp.args = args;
            } else {
                self.gfx.args = args;
            }
            return;
        }
        let tables = crate::prof::Scope::new(crate::prof::Ev::D12Tables);
        let mut st = StageSlots::default();
        if let Some(binds) = own {
            for b in binds.iter() {
                self.bind_one(&sig, &args, b, &mut st);
            }
        } else {
            self.bind_layout(&sig, &args, stage, &mut st);
        }
        if compute {
            self.cmp.args = args;
        } else {
            self.gfx.args = args;
        }
        if self.pso.as_ref().is_some_and(|p| p.dynamic_heap) {
            let res = self.dheaps.0.clone();
            let ht = st.heap.get_or_insert_with(HeapTables::default);
            if let Some((id, _)) = res.as_ref().and_then(|h| h.mirror(self.core)) {
                ht.res = id;
            }
            if let Some((id, _)) = self.dheaps.1.as_ref().and_then(|h| h.mirror(self.core)) {
                ht.smp = id;
            }
            // (after the mirror: its first snapshot lists the upload records)
            if let Some(h) = &res {
                self.sync_heap(h);
            }
        }
        if let Some(ht) = st.heap.take() {
            let stage11 = match table {
                Stage::Vertex | Stage::Mesh => ShaderStage::Vertex,
                Stage::Pixel => ShaderStage::Pixel,
                Stage::Geometry | Stage::Amplification => ShaderStage::Geometry,
                Stage::Compute => ShaderStage::Compute,
                Stage::Hull => ShaderStage::Hull,
                Stage::Domain => ShaderStage::Domain,
            };
            let _ = rec(self.gpu, |r| {
                r.heap_tables(stage11, ht.res, ht.smp, &ht.bases)
            });
        }
        let prev = self.bound[ti];
        let nsrv = (st.srvs.len() as u32).max(prev.srvs);
        st.srvs.resize(nsrv as usize, None);
        let nuav = (st.uavs.len() as u32).max(prev.uavs);
        st.uavs.resize(nuav as usize, None);
        self.bound[ti] = Bound {
            srvs: st.srvs.len() as u32,
            uavs: st.uavs.len() as u32,
        };
        // Only what changed since this stage's last bind in this Execute reaches the D3D11
        // context (each call there checks hazards and takes the recorder lock per slot).
        drop(tables);
        let _set = crate::prof::Scope::new(crate::prof::Ev::D12Set);
        let mut sent = self.sent[ti].take();
        // a dispatch reading what the bound render targets wrote (D3D12 keeps them bound and
        // has no binding hazards): they are unbound first, or D3D11's rule binds null views;
        // every slot is sent again (one that read null before is in `sent` as its view)
        if compute
            && self.park
            && let Some(t) = crate::com::park_outputs_read_by(self.ctx, &st.srvs)
        {
            self.parked.get_or_insert(t);
            sent = None;
        }
        // the slots that differ from what was sent: (first, end), None when all are equal
        let cbr = changed(st.cbs.len(), |i| {
            sent.as_ref().is_some_and(|p| {
                p.cbs[i] == st.cbs[i] && p.first[i] == st.first[i] && p.num[i] == st.num[i]
            })
        });
        let srvr = changed(st.srvs.len(), |i| {
            sent.as_ref()
                .is_some_and(|p| p.srvs.get(i) == Some(&st.srvs[i]))
        });
        let samr = changed(st.samplers.len(), |i| {
            sent.as_ref()
                .is_some_and(|p| p.samplers[i] == st.samplers[i])
        });
        let same_uavs = sent.as_ref().is_some_and(|p| p.uavs == st.uavs);
        let ctx = self.ctx;
        let StageSlots {
            cbs,
            first,
            num,
            srvs,
            uavs,
            samplers,
            heap: _,
        } = &st;
        // SAFETY: COM calls with arrays that outlive them; our own objects.
        unsafe {
            match table {
                Stage::Vertex => {
                    if let Some((lo, hi)) = cbr {
                        ctx.VSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.VSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.VSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                }
                Stage::Pixel => {
                    if let Some((lo, hi)) = cbr {
                        ctx.PSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.PSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.PSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                    // D3D12 pixel-shader UAVs (u# at slot #). D3D11 shares those slots with
                    // the render targets; our executor binds them apart (Metal), so the
                    // targets are kept and the UAVs go to their own registers.
                    if nuav > 0 && !same_uavs {
                        // (the raw slot: windows-rs' wrapper derives NumRTVs from a slice
                        // and cannot pass D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL)
                        (Interface::vtable(ctx)
                            .base__
                            .OMSetRenderTargetsAndUnorderedAccessViews)(
                            Interface::as_raw(ctx),
                            D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL,
                            std::ptr::null(),
                            std::ptr::null_mut(),
                            0,
                            nuav,
                            uavs.as_ptr().cast(),
                            std::ptr::null(),
                        );
                    }
                }
                Stage::Geometry => {
                    if let Some((lo, hi)) = cbr {
                        ctx.GSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.GSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.GSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                }
                Stage::Compute => {
                    if let Some((lo, hi)) = cbr {
                        ctx.CSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.CSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.CSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                    if nuav > 0 && !same_uavs {
                        ctx.CSSetUnorderedAccessViews(0, nuav, Some(uavs.as_ptr()), None);
                    }
                }
                Stage::Hull => {
                    if let Some((lo, hi)) = cbr {
                        ctx.HSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.HSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.HSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                }
                Stage::Domain => {
                    if let Some((lo, hi)) = cbr {
                        ctx.DSSetConstantBuffers1(
                            lo as u32,
                            (hi - lo) as u32,
                            Some(cbs.as_ptr().add(lo)),
                            Some(first.as_ptr().add(lo)),
                            Some(num.as_ptr().add(lo)),
                        );
                    }
                    if let Some((lo, hi)) = srvr {
                        ctx.DSSetShaderResources(lo as u32, Some(&srvs[lo..hi]));
                    }
                    if let Some((lo, hi)) = samr {
                        ctx.DSSetSamplers(lo as u32, Some(&samplers[lo..hi]));
                    }
                }
                // (`d3d11_table` maps them to the vertex and geometry tables)
                Stage::Mesh | Stage::Amplification => {}
            }
        }
        // Binding UAVs may unbind shader resources anywhere (D3D11's hazard rule): every
        // stage binds again in full next time.
        if nuav > 0 && !same_uavs {
            self.forget_sent();
        }
        self.sent[ti] = Some(st);
        self.memo[ti] = Some(memo);
    }

    /// The root constants of the parameters visible to `stage`, by the root signature's layout.
    fn bind_layout_consts(
        &mut self,
        sig: &RootSigInner,
        args: &[Arg],
        stage: Stage,
        st: &mut StageSlots,
    ) {
        let si = stage_index(stage);
        for (i, p) in sig.layout.params.iter().enumerate() {
            if !visible(p.visibility, stage) {
                continue;
            }
            if let (Binding::Constants { num: n, slot, .. }, Some(Arg::Consts(v))) =
                (&p.binding, args.get(i))
            {
                self.put_consts(st, sig, i, *n, v, slot[si] as usize);
            }
        }
    }

    /// The D3D11 bindings may differ from what the stages last sent (render targets or UAVs
    /// were bound): the next bind of every stage sends everything.
    fn forget_sent(&mut self) {
        self.sent = Default::default();
        self.memo = Default::default();
    }

    /// One descriptor into slot `slot` of its class (descriptors of another kind are ignored).
    fn put(&mut self, st: &mut StageSlots, kind: RangeKind, slot: usize, d: &Desc) {
        match (kind, d) {
            (RangeKind::Cbv, Desc::Cbv { va, size }) if slot < st.cbs.len() => {
                if let Some((b, off, _)) = self.buffer_at(*va, u64::from(*size))
                    && let Ok(first) = u32::try_from(off / 16)
                {
                    st.cbs[slot] = Some(b);
                    st.first[slot] = first;
                    st.num[slot] = size.div_ceil(16).next_multiple_of(16);
                }
            }
            (RangeKind::Srv, Desc::Srv(v)) if slot < MAX_SRV as usize => {
                if st.srvs.len() <= slot {
                    st.srvs.resize(slot + 1, None);
                }
                st.srvs[slot] = Some(v.clone());
            }
            (RangeKind::Uav, Desc::Uav(v)) if slot < MAX_UAV as usize => {
                if st.uavs.len() <= slot {
                    st.uavs.resize(slot + 1, None);
                }
                st.uavs[slot] = Some(v.clone());
            }
            (RangeKind::Sampler, Desc::Sampler(s)) if slot < st.samplers.len() => {
                st.samplers[slot] = Some(s.clone());
            }
            _ => {}
        }
    }

    /// `count` descriptors of a table from `offset`, copied under the heap's lock (heaps hold
    /// up to 1M records; the rest is never touched).
    fn table_descs(&mut self, h: u64, offset: u32, count: u32) -> Option<Vec<Desc>> {
        let cached = self.heaps.iter().find_map(|heap| {
            let off = usize::try_from(h).ok()?.checked_sub(heap.base)?;
            (off < heap.len() * DESC_INC as usize && off % DESC_INC as usize == 0)
                .then(|| (heap.clone(), off / DESC_INC as usize))
        });
        let (heap, base) = match cached {
            Some(c) => c,
            None => {
                let Some((heap, base)) = heap_at(h) else {
                    once12("descriptor table handle outside any heap");
                    return None;
                };
                if self.heaps.len() >= LOOKUP_CACHE {
                    let old = self.heaps.split_off(LOOKUP_CACHE - 1);
                    if let Some(s) = self.spill.as_mut() {
                        s.1.extend(old);
                    }
                }
                self.heaps.insert(0, heap.clone());
                (heap, base)
            }
        };
        let s = heap.slots.lock().ok()?;
        let lo = base.saturating_add(offset as usize).min(s.len());
        let hi = lo.saturating_add(count as usize).min(s.len());
        Some(s[lo..hi].to_vec())
    }

    /// Root constants of parameter `i` into constant buffer slot `slot`.
    fn put_consts(
        &mut self,
        st: &mut StageSlots,
        sig: &RootSigInner,
        i: usize,
        n: u32,
        v: &[u32],
        slot: usize,
    ) {
        let Some(Some(b)) = sig.const_bufs.get(i) else {
            return;
        };
        if slot >= st.cbs.len() {
            return;
        }
        let vals = vmmate_d3d12::indirect::root_constant_words(v, n);
        let key = Interface::as_raw(b) as usize;
        match self.consts_sent.iter_mut().find(|(k, _)| *k == key) {
            Some((_, last)) if *last == vals => {}
            found => {
                // SAFETY: the buffer holds `num` values rounded up to 16 bytes (RootSigInner::new).
                unsafe {
                    self.ctx
                        .UpdateSubresource(b, 0, None, vals.as_ptr().cast(), 0, 0)
                };
                match found {
                    Some((_, last)) => *last = vals,
                    None => self.consts_sent.push((key, vals)),
                }
            }
        }
        st.cbs[slot] = Some(b.clone());
        st.first[slot] = 0;
        st.num[slot] = 16;
    }

    /// A root CBV at `va` into constant buffer slot `slot`.
    fn put_root_cbv(&mut self, st: &mut StageSlots, va: u64, slot: usize) {
        if slot >= st.cbs.len() {
            return;
        }
        let Some((r, off)) = self.core.resolve_va(va) else {
            return;
        };
        // the window ends inside the buffer (at most 64 KiB)
        let Some((f, n)) = vmmate_d3d12::footprint::root_cbv_window(off, r.desc.Width) else {
            once12("root CBV outside its buffer or not 16-byte aligned: unbound");
            return;
        };
        if let Some((b, _, _)) = self.buffer_at(va, u64::from(n) * 16) {
            st.cbs[slot] = Some(b);
            st.first[slot] = f;
            st.num[slot] = n;
        }
    }

    /// A root SRV or UAV at `va`: a raw view from there to the buffer's end (the shader's
    /// accesses stay inside the buffer; D3D12 root views carry no size).
    fn put_root_view(&mut self, st: &mut StageSlots, va: u64, uav: bool, slot: usize) {
        let Some((r, off)) = self.core.resolve_va(va) else {
            once12("root SRV/UAV outside any buffer: unbound");
            return;
        };
        let Some(len) = r.desc.Width.checked_sub(off) else {
            return;
        };
        // upload memory reaches the GPU first
        if self.buffer_at(va, len).is_none() {
            return;
        }
        match r.root_view(self.core, off, uav) {
            Some(RootViewD11::Srv(v)) => self.put(st, RangeKind::Srv, slot, &Desc::Srv(v)),
            Some(RootViewD11::Uav(v)) => self.put(st, RangeKind::Uav, slot, &Desc::Uav(v)),
            None => once12("root SRV/UAV not 4-byte aligned or past its buffer: unbound"),
        }
    }

    /// One of a pipeline stage's own bindings.
    fn bind_one(&mut self, sig: &RootSigInner, args: &[Arg], b: &StageBind, st: &mut StageSlots) {
        if b.slot & HEAP_TABLE != 0 {
            if let Some(h) = Self::bind_heap_range(self.core, args, b, st) {
                self.sync_heap(&h);
            }
            return;
        }
        let slot = b.slot as usize;
        match (b.src, args.get(b.param as usize)) {
            (Src::Table { offset }, Some(Arg::Table(h))) => {
                let Some(descs) = self.table_descs(*h, offset, b.count) else {
                    return;
                };
                for (k, d) in descs.iter().enumerate() {
                    self.put(st, b.kind, slot.saturating_add(k), d);
                }
            }
            (Src::Constants, Some(Arg::Consts(v))) => {
                let n = match sig.layout.params.get(b.param as usize).map(|p| &p.binding) {
                    Some(Binding::Constants { num, .. }) => *num,
                    _ => return,
                };
                self.put_consts(st, sig, b.param as usize, n, v, slot);
            }
            (Src::View, Some(Arg::View(va))) => match b.kind {
                RangeKind::Cbv => self.put_root_cbv(st, *va, slot),
                k => self.put_root_view(st, *va, k == RangeKind::Uav, slot),
            },
            (Src::Static(k), _) => {
                if let Some((_, _, s)) = sig.samplers.get(k as usize)
                    && let Some(at) = st.samplers.get_mut(slot)
                {
                    *at = Some(s.clone());
                }
            }
            _ => {}
        }
    }

    /// A heap range (protocol 1.19): the table's first record in the executor's copy of its
    /// heap, plus the range's offset in the table, becomes heap table `b.slot & !HEAP_TABLE`'s
    /// base. A table outside a mirrored heap reads null records (heap 0).
    fn bind_heap_range(
        core: &Core,
        args: &[Arg],
        b: &StageBind,
        st: &mut StageSlots,
    ) -> Option<Arc<HeapInner>> {
        let t = (b.slot & !HEAP_TABLE) as usize;
        let ht = st.heap.get_or_insert_with(HeapTables::default);
        let (Src::Table { offset }, Some(Arg::Table(h))) = (b.src, args.get(b.param as usize))
        else {
            return None;
        };
        let found = super::heap_at(*h).and_then(|(heap, i)| {
            let (id, samplers) = heap.mirror(core)?;
            Some((
                id,
                samplers,
                u32::try_from(i).ok()?.checked_add(offset)?,
                heap,
            ))
        });
        let Some((id, samplers, base, heap)) = found else {
            once12("heap range table outside a shader-visible heap: null records");
            // past every heap: the shader's 64-bit sum clamps to the null record of whatever
            // heap `ht.res` / `ht.smp` names (another table's), never its record 0
            if let Some(at) = ht.bases.get_mut(t) {
                *at = u32::MAX;
            }
            return None;
        };
        if let Some(at) = ht.bases.get_mut(t) {
            *at = base;
        }
        if samplers {
            ht.smp = id;
        } else {
            ht.res = id;
        }
        Some(heap)
    }

    /// Upload-heap buffers that records of `h` name but the executor does not read in place
    /// (an executor without `BufferMemory`, `VMMATE_D3D12_IN_PLACE=0`): their GPU copies are
    /// refreshed from the app's memory once per Execute, before the first command reading the
    /// heap. D3D12 requires CPU writes to upload memory a submission reads to land before
    /// ExecuteCommandLists, so the copy sees them; the buffers are pinned by their records
    /// (dheap), so each refresh is an ordered GPU copy, never a rename under a reader.
    fn sync_heap(&mut self, h: &Arc<HeapInner>) {
        if !self.heaps_synced.insert(Arc::as_ptr(h) as usize) {
            return;
        }
        let mut ranges: Vec<[u64; 3]> = match h.cpu_recs.lock() {
            Ok(m) if !m.is_empty() => m.values().copied().collect(),
            _ => return,
        };
        // only the viewed bytes, overlapping / adjacent views of a buffer merged (a heap of
        // per-object views of one big upload buffer copies each byte once, not the buffer
        // once per view)
        for [va, off, len] in merge_ranges(&mut ranges) {
            if let Some((r, _)) = self.core.resolve_va(va) {
                self.sync(&r, off, len);
            }
        }
    }

    /// Every parameter visible to `stage`, by the root signature's layout.
    fn bind_layout(&mut self, sig: &RootSigInner, args: &[Arg], stage: Stage, st: &mut StageSlots) {
        let si = stage_index(stage);
        for (i, p) in sig.layout.params.iter().enumerate() {
            if !visible(p.visibility, stage) {
                continue;
            }
            match (&p.binding, args.get(i)) {
                (Binding::Table(ranges), Some(Arg::Table(h))) => {
                    for r in ranges {
                        let base = r.slot[si];
                        if base == NO_SLOT {
                            continue;
                        }
                        let Some(descs) = self.table_descs(*h, r.offset, r.count) else {
                            break;
                        };
                        for (k, d) in descs.iter().enumerate() {
                            self.put(st, r.kind, (base as usize).saturating_add(k), d);
                        }
                    }
                }
                (Binding::Constants { num: n, slot, .. }, Some(Arg::Consts(v))) => {
                    self.put_consts(st, sig, i, *n, v, slot[si] as usize);
                }
                (
                    Binding::View {
                        kind: ViewKind::Cbv,
                        slot,
                        ..
                    },
                    Some(Arg::View(va)),
                ) => self.put_root_cbv(st, *va, slot[si] as usize),
                (Binding::View { kind, slot, .. }, Some(Arg::View(va))) => {
                    self.put_root_view(st, *va, *kind == ViewKind::Uav, slot[si] as usize);
                }
                _ => {}
            }
        }
        for ((vis, _, s), at) in sig.samplers.iter().zip(&sig.layout.static_slots) {
            if visible(*vis, stage)
                && let Some(slot) = st.samplers.get_mut(at[si] as usize)
            {
                *slot = Some(s.clone());
            }
        }
    }

    pub(crate) fn copy_buffer(
        &mut self,
        dst: &Arc<ResInner>,
        dst_off: u64,
        src: &Arc<ResInner>,
        src_off: u64,
        n: u64,
    ) {
        let _t = crate::prof::Scope::new(crate::prof::Ev::D12CopyBuf);
        if n == 0
            || dst_off.checked_add(n).is_none_or(|e| e > dst.desc.Width)
            || src_off.checked_add(n).is_none_or(|e| e > src.desc.Width)
        {
            once12("CopyBufferRegion out of bounds: dropped");
            return;
        }
        let ctx = self.ctx;
        // Buffers read in place copy on the GPU, in queue order: from upload memory (the
        // GPU reads it when the copy runs, as on Windows) and into readback memory (in place
        // once the app's fence completes; no wait here).
        let mut gpu_src =
            src.cpu.is_none() || (src.gpu_buffer(self.core).is_some() && src.is_in_place());
        let gpu_dst = dst.cpu.is_none()
            || (is_readback(dst) && dst.gpu_buffer(self.core).is_some() && dst.is_in_place());
        if gpu_dst && !gpu_src && src.cpu.is_some() && is_readback(dst) && dst.cpu.is_some() {
            // Upload memory the executor does not read in place into an in-place readback
            // buffer: a CPU copy now would land before GPU writes queued earlier in this
            // list. Sync the source range to its GPU buffer and copy in queue order. (Into
            // GPU memory, UpdateSubresource below is already in queue order: one copy.)
            self.sync(src, src_off, n);
            gpu_src = true;
        }
        if gpu_src && gpu_dst {
            let (Some(d), Some(s)) = (dst.gpu_buffer(self.core), src.gpu_buffer(self.core)) else {
                return;
            };
            let (Some(bx), Some((dst_x, _))) = (
                box1(src_off, n, src.desc.Width),
                buffer_box(dst_off, n, dst.desc.Width),
            ) else {
                once12("CopyBufferRegion past 4 GiB: dropped");
                return;
            };
            // SAFETY: our own buffers.
            unsafe { ctx.CopySubresourceRegion(&d, 0, dst_x, 0, 0, &s, 0, Some(&bx)) };
            return;
        }
        match (&dst.cpu, &src.cpu) {
            (Some(d), Some(s)) => {
                // SAFETY: both ranges are inside their mappings (checked against Width).
                unsafe {
                    std::ptr::copy(
                        s.ptr().add(src_off as usize),
                        d.ptr().add(dst_off as usize),
                        n as usize,
                    )
                };
            }
            (None, Some(s)) => {
                let Some(b) = dst.gpu_buffer(self.core) else {
                    return;
                };
                let Some(bx) = box1(dst_off, n, dst.desc.Width) else {
                    once12("CopyBufferRegion past 4 GiB: dropped");
                    return;
                };
                // SAFETY: `n` bytes at `src_off` in the source mapping (checked).
                unsafe {
                    ctx.UpdateSubresource(
                        &b,
                        0,
                        Some(&bx),
                        s.ptr().add(src_off as usize).cast(),
                        0,
                        0,
                    )
                };
            }
            (None, None) => {
                let (Some(d), Some(s)) = (dst.gpu_buffer(self.core), src.gpu_buffer(self.core))
                else {
                    return;
                };
                let (Some(bx), Some((dst_x, _))) = (
                    box1(src_off, n, src.desc.Width),
                    buffer_box(dst_off, n, dst.desc.Width),
                ) else {
                    once12("CopyBufferRegion past 4 GiB: dropped");
                    return;
                };
                // SAFETY: our own buffers.
                unsafe { ctx.CopySubresourceRegion(&d, 0, dst_x, 0, 0, &s, 0, Some(&bx)) };
            }
            (Some(d), None) => {
                // GPU -> readback: through a staging buffer, read within this Execute
                let Some(s) = src.gpu_buffer(self.core) else {
                    return;
                };
                let Some(bytes) = u32::try_from(n)
                    .ok()
                    .and_then(|n| n.checked_next_multiple_of(16))
                else {
                    return;
                };
                let sd = D3D11_BUFFER_DESC {
                    ByteWidth: bytes,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                };
                let mut st = None;
                // SAFETY: COM calls on our own objects; the mapping holds `n` bytes at
                // `dst_off` (checked) and the staging buffer at least `n`.
                unsafe {
                    if self
                        .core
                        .d11
                        .CreateBuffer(&sd, None, Some(&mut st))
                        .is_err()
                    {
                        return;
                    }
                    let Some(st) = st else { return };
                    let Some(bx) = box1(src_off, n, src.desc.Width) else {
                        once12("CopyBufferRegion past 4 GiB: dropped");
                        return;
                    };
                    ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, &s, 0, Some(&bx));
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    if ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_ok() {
                        rb_d12(crate::bstats::col::RB_D12_COPY);
                        std::ptr::copy_nonoverlapping(
                            m.pData.cast::<u8>(),
                            d.ptr().add(dst_off as usize),
                            n as usize,
                        );
                        ctx.Unmap(&st, 0);
                    }
                }
            }
        }
    }

    pub(crate) fn copy_texture(
        &mut self,
        dst: &Loc,
        at: [u32; 3],
        src: &Loc,
        sbox: Option<D3D12_BOX>,
    ) {
        let ctx = self.ctx;
        let _t = crate::prof::Scope::new(match (dst, src) {
            (Loc::Sub(..), Loc::Sub(..)) => crate::prof::Ev::D12CopyTex,
            (Loc::Sub(..), Loc::Placed(..)) => crate::prof::Ev::D12CopyUp,
            _ => crate::prof::Ev::D12CopyBack,
        });
        match (dst, src) {
            (Loc::Sub(d, dsub), Loc::Sub(s, ssub)) => {
                let (Some(dr), Some(sr)) = (d.d11(), s.d11()) else {
                    return;
                };
                // both subresources exist, the box is inside the source's and, placed at `at`,
                // inside the destination's (whole blocks for block-compressed formats)
                let (Some(se), Some(de)) = (sub_extent(s, *ssub), sub_extent(d, *dsub)) else {
                    once12("CopyTextureRegion: no such subresource: dropped");
                    return;
                };
                let bx = sbox.map_or([0, 0, 0, se[0], se[1], se[2]], |b| {
                    [b.left, b.top, b.front, b.right, b.bottom, b.back]
                });
                // compared in blocks: a copy between a block-compressed format and its
                // uncompressed reinterpretation moves one block per texel
                let (sb, db) = (block_of(s.desc.Format), block_of(d.desc.Format));
                let (sw, sh, dw, dh) = (sb.w.max(1), sb.h.max(1), db.w.max(1), db.h.max(1));
                let blocks =
                    |v: [u32; 3], w: u32, h: u32| [v[0].div_ceil(w), v[1].div_ceil(h), v[2]];
                let bxb = [
                    bx[0] / sw,
                    bx[1] / sh,
                    bx[2],
                    bx[3].div_ceil(sw),
                    bx[4].div_ceil(sh),
                    bx[5],
                ];
                let atb = [at[0] / dw, at[1] / dh, at[2]];
                if !vmmate_d3d12::footprint::copy_fits(
                    bxb,
                    blocks(se, sw, sh),
                    atb,
                    blocks(de, dw, dh),
                ) {
                    once12("CopyTextureRegion: box outside a subresource: dropped");
                    return;
                }
                let b = sbox.map(|b| D3D11_BOX {
                    left: b.left,
                    top: b.top,
                    front: b.front,
                    right: b.right,
                    bottom: b.bottom,
                    back: b.back,
                });
                // SAFETY: our own resources; the box (if any) from the app.
                unsafe {
                    ctx.CopySubresourceRegion(
                        &dr,
                        *dsub,
                        at[0],
                        at[1],
                        at[2],
                        &sr,
                        *ssub,
                        b.as_ref().map(std::ptr::from_ref),
                    )
                };
            }
            (Loc::Sub(d, dsub), Loc::Placed(s, fp)) => {
                // buffer footprint (upload memory or a GPU buffer) -> texture
                let Some(dr) = d.d11() else { return };
                let len = s.cpu.as_ref().map_or(s.desc.Width, |m| m.len() as u64);
                let f = fp.Footprint;
                // texels are sized by the destination texture's format: that is what
                // UpdateSubresource reads (the footprint's own format may be smaller)
                let blk = block_of(d.desc.Format);
                let (x0, y0, z0, x1, y1, z1) = match sbox {
                    Some(b) => (b.left, b.top, b.front, b.right, b.bottom, b.back),
                    None => (0, 0, 0, f.Width, f.Height, f.Depth),
                };
                let Some((start, span)) = vmmate_d3d12::footprint::placed_span(
                    fp.Offset,
                    f.RowPitch,
                    [f.Width, f.Height, f.Depth],
                    blk,
                    [x0, y0, z0, x1, y1, z1],
                ) else {
                    once12("CopyTextureRegion: invalid footprint or box: dropped");
                    return;
                };
                if start.checked_add(span).is_none_or(|e| e > len) {
                    once12("CopyTextureRegion footprint outside its buffer: dropped");
                    return;
                }
                let (Some(right), Some(bottom), Some(back)) = (
                    at[0].checked_add(x1 - x0),
                    at[1].checked_add(y1 - y0),
                    at[2].checked_add(z1 - z0),
                ) else {
                    return;
                };
                // the destination box inside the destination subresource
                let dd = &d.desc;
                let mips = u32::from(dd.MipLevels.max(1));
                let mip = (*dsub % mips).min(31);
                let mw = u32::try_from((dd.Width >> mip).max(1)).unwrap_or(u32::MAX);
                let mh = (dd.Height >> mip).max(1);
                let md = if dd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                    (u32::from(dd.DepthOrArraySize) >> mip).max(1)
                } else {
                    1
                };
                // block-compressed mips are whole blocks
                if right > mw.next_multiple_of(blk.w)
                    || bottom > mh.next_multiple_of(blk.h)
                    || back > md
                {
                    once12("CopyTextureRegion: box outside the destination: dropped");
                    return;
                }
                let rows_per_slice = u64::from(f.Height.div_ceil(blk.h));
                let Ok(depth_pitch) = u32::try_from(rows_per_slice * u64::from(f.RowPitch)) else {
                    return;
                };
                let b = D3D11_BOX {
                    left: at[0],
                    top: at[1],
                    front: at[2],
                    right,
                    bottom,
                    back,
                };
                // The GPU copies the rows in queue order (protocol 1.16) where it reads the
                // buffer itself: upload memory the executor reads in place (no CPU copy) or
                // a GPU buffer.
                let gpu_src =
                    s.cpu.is_none() || (s.gpu_buffer(self.core).is_some() && s.is_in_place());
                if gpu_src
                    && (s.cpu.is_none() || super::objects::gpu_texture_uploads_on())
                    && let Some(sb) = s.gpu_buffer(self.core)
                    && let Ok(sbuf) = sb.cast_object_ref::<crate::com::Buffer>()
                {
                    let (src_id, dst_id) = (sbuf.id, crate::com::texture_id(&dr));
                    let bx = vmmate_gpucmd::cmd::Box3 {
                        left: b.left,
                        top: b.top,
                        front: b.front,
                        right: b.right,
                        bottom: b.bottom,
                        back: b.back,
                    };
                    let sent = rec(self.gpu, |r| {
                        r.copy_buffer_to_texture(
                            (dst_id, *dsub, bx),
                            (src_id, start),
                            (f.RowPitch, depth_pitch),
                        )
                    })
                    .unwrap_or(false);
                    if sent {
                        return;
                    }
                }
                let Some(m) = &s.cpu else {
                    once12("CopyTextureRegion from a GPU buffer footprint: needs protocol 1.16");
                    return;
                };
                // SAFETY: the source rows lie inside the mapping (checked above).
                unsafe {
                    ctx.UpdateSubresource(
                        &dr,
                        *dsub,
                        Some(&b),
                        m.ptr().add(start as usize).cast(),
                        f.RowPitch,
                        depth_pitch,
                    )
                };
            }
            (Loc::Placed(d, fp), Loc::Sub(s, ssub)) => {
                self.readback_texture(d, fp, at, s, *ssub, sbox)
            }
            (Loc::Placed(..), Loc::Placed(..)) => {
                once12("CopyTextureRegion between two buffer footprints is not supported");
            }
        }
    }

    /// Texture -> readback buffer footprint, read within this Execute (2D textures).
    pub(crate) fn readback_texture(
        &mut self,
        d: &Arc<ResInner>,
        fp: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        at: [u32; 3],
        s: &Arc<ResInner>,
        ssub: u32,
        sbox: Option<D3D12_BOX>,
    ) {
        let Some(m) = &d.cpu else {
            once12("CopyTextureRegion into a GPU buffer footprint is not supported yet");
            return;
        };
        let Some(sr) = s.d11() else { return };
        let Ok(t2) = sr.cast::<ID3D11Texture2D>() else {
            once12("readback of a non-2D texture is not supported yet");
            return;
        };
        let mut td = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain COM call.
        unsafe { t2.GetDesc(&mut td) };
        let mips = td.MipLevels.max(1);
        let mip = ssub % mips;
        let (mw, mh) = ((td.Width >> mip).max(1), (td.Height >> mip).max(1));
        let (x0, y0, x1, y1) = match sbox {
            Some(b) => (b.left, b.top, b.right.min(mw), b.bottom.min(mh)),
            None => (0, 0, mw, mh),
        };
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        // a 2D subresource is one slice deep: the box's front/back must be 0/1, and the slice
        // goes to depth `at[2]` of the footprint
        if sbox.is_some_and(|b| b.front != 0 || b.back != 1) {
            once12("readback: box front/back outside a 2D texture: dropped");
            return;
        }
        let Some(az1) = at[2].checked_add(1) else {
            return;
        };
        let (w, h) = (x1 - x0, y1 - y0);
        let blk = block_of(td.Format);
        let f = fp.Footprint;
        let (Some(ax1), Some(ay1)) = (at[0].checked_add(w), at[1].checked_add(h)) else {
            return;
        };
        let Some((start, span)) = vmmate_d3d12::footprint::placed_span(
            fp.Offset,
            f.RowPitch,
            [f.Width, f.Height, f.Depth.max(1)],
            blk,
            [at[0], at[1], at[2], ax1, ay1, az1],
        ) else {
            once12("readback: invalid footprint or box: dropped");
            return;
        };
        if start.checked_add(span).is_none_or(|e| e > m.len() as u64) {
            once12("readback footprint outside its buffer: dropped");
            return;
        }
        // The GPU copies into the readback memory in queue order (protocol 1.5
        // `ReadbackMemory`): in place once the app's fence completes, no wait here. Needs the
        // footprint's first byte on a 16 KiB page of the heap's memory.
        let rows_per_slice = u64::from(f.Height.div_ceil(blk.h));
        if td.SampleDesc.Count <= 1
            && let Some(region) = d.readback_region(start, span)
            && let Ok(depth_pitch) = u32::try_from(rows_per_slice * u64::from(f.RowPitch))
            && let Ok(t) = t2.cast_object_ref::<crate::com::Texture2D>()
        {
            let bx = vmmate_gpucmd::cmd::Box3 {
                left: x0,
                top: y0,
                front: 0,
                right: x1,
                bottom: y1,
                back: 1,
            };
            let id = t.id;
            let sent = rec(self.gpu, |r| {
                r.readback_texture_into(id, ssub, bx, region, (f.RowPitch, depth_pitch))
            })
            .unwrap_or(false);
            if sent {
                d.mark_shared(self.core);
                return;
            }
        }
        let (start, row_bytes, rows) = (
            start as usize,
            w.div_ceil(blk.w) as usize * blk.bytes as usize,
            h.div_ceil(blk.h) as usize,
        );
        let sd = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: td.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let ctx = self.ctx;
        let mut st = None;
        // SAFETY: COM calls on our own objects; rows written inside the mapping (checked).
        unsafe {
            if self
                .core
                .d11
                .CreateTexture2D(&sd, None, Some(&mut st))
                .is_err()
            {
                return;
            }
            let Some(st) = st else { return };
            let b = D3D11_BOX {
                left: x0,
                top: y0,
                front: 0,
                right: x1,
                bottom: y1,
                back: 1,
            };
            ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, &t2, ssub, Some(&b));
            let mut mm = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut mm)).is_ok() {
                rb_d12(crate::bstats::col::RB_D12_TEX);
                for r in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        mm.pData.cast::<u8>().add(r * mm.RowPitch as usize),
                        m.ptr().add(start + r * f.RowPitch as usize),
                        row_bytes,
                    );
                }
                ctx.Unmap(&st, 0);
            }
        }
    }
}

/// A staging read of the D3D12 replay (its Map counted the readback and its time): `rb_d12`,
/// and `origin` (a `col::RB_D12_*`, `col::RB_D12_COPY` for a copy into a readback buffer that
/// is not in place; `col::RB_D12` alone counts no origin).
fn rb_d12(origin: usize) {
    crate::bstats::add(crate::bstats::col::RB_D12, 1);
    if origin != crate::bstats::col::RB_D12 {
        crate::bstats::add(origin, 1);
    }
}

/// The smallest range `lo..hi` of `0..n` holding every index where `same` is false.
fn changed(n: usize, same: impl Fn(usize) -> bool) -> Option<(usize, usize)> {
    let lo = (0..n).find(|&i| !same(i))?;
    let hi = (lo..n).rev().find(|&i| !same(i))? + 1;
    Some((lo, hi))
}

/// CPU memory the GPU may write: a readback heap's, or a custom heap's (CPU-visible custom
/// heaps take copies and UAV writes; upload heaps are only read by the GPU).
fn is_readback(r: &ResInner) -> bool {
    r.gpu_writable_cpu()
}

/// The extent of subresource `sub` of a texture (in whole blocks for block-compressed formats),
/// or None for a buffer or a subresource past the last one.
fn sub_extent(r: &ResInner, sub: u32) -> Option<[u32; 3]> {
    use vmmate_d3d12::footprint::{mip_extent, sub_mip};
    let d = &r.desc;
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return None;
    }
    let three_d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let array = if three_d {
        1
    } else {
        u32::from(d.DepthOrArraySize)
    };
    let mip = sub_mip(sub, u32::from(d.MipLevels.max(1)), array)?;
    let depth = if three_d {
        u32::from(d.DepthOrArraySize)
    } else {
        1
    };
    Some(mip_extent(
        d.Width,
        d.Height,
        depth,
        mip,
        block_of(d.Format),
    ))
}

/// The D3D11 box of bytes `[off, off + n)` of a buffer `width` bytes wide; None when the range
/// leaves the buffer or 32 bits ([`buffer_box`]: offsets are never truncated).
fn box1(off: u64, n: u64, width: u64) -> Option<D3D11_BOX> {
    let (left, right) = buffer_box(off, n, width)?;
    Some(D3D11_BOX {
        left,
        right,
        top: 0,
        bottom: 1,
        front: 0,
        back: 1,
    })
}

/// D3D12 plane count of `f` for subresource indexing: 2 for the depth-stencil formats
/// (and their typeless / view families) and the planar video formats (NV12, P010: luma and
/// chroma), else 1.
pub(crate) fn plane_count(f: DXGI_FORMAT) -> u32 {
    if crate::planar::is_planar(f.0 as u32) {
        return 2;
    }
    match f {
        DXGI_FORMAT_D24_UNORM_S8_UINT
        | DXGI_FORMAT_R24G8_TYPELESS
        | DXGI_FORMAT_R24_UNORM_X8_TYPELESS
        | DXGI_FORMAT_X24_TYPELESS_G8_UINT
        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        | DXGI_FORMAT_R32G8X24_TYPELESS
        | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
        | DXGI_FORMAT_X32_TYPELESS_G8X24_UINT => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod hint_memo_tests {
    use super::HintMemo;

    /// 10k draws, each after an OMSetRenderTargets of the same targets, no resolve: one
    /// look-ahead for the whole list (it was one per draw: O(n^2)).
    #[test]
    fn rebind_per_draw_scans_once() {
        let n = 20_000; // Targets, Draw, Targets, Draw, ...
        let mut scans = 0;
        let mut m = HintMemo::default();
        for i in (0..n).step_by(2) {
            let h = m.at(i, true, || {
                scans += 1;
                (n - i - 1, None)
            });
            assert_eq!(h, None);
        }
        assert_eq!(scans, 1);
    }

    /// Re-binds inside the covered range get the hint; an unbind there gets none; the
    /// first Targets past the covered range scans again.
    #[test]
    fn covered_range_reuses_the_hint() {
        let mut m = HintMemo::default();
        let h = Some((3, 4, 0));
        // Targets at 0; the look-ahead stops at the resolve, command 10
        assert_eq!(m.at(0, true, || (9, h)), h);
        assert_eq!(m.at(4, true, || unreachable!()), h);
        assert_eq!(m.at(8, false, || unreachable!()), None);
        let mut scanned = false;
        assert_eq!(
            m.at(10, true, || {
                scanned = true;
                (0, None)
            }),
            None
        );
        assert!(scanned);
    }
}

/// `[address, offset, length]` ranges sorted and merged per address (overlapping or adjacent
/// byte ranges become one; empty ones are dropped).
pub(crate) fn merge_ranges(v: &mut [[u64; 3]]) -> Vec<[u64; 3]> {
    v.sort_unstable();
    let mut out: Vec<[u64; 3]> = Vec::with_capacity(v.len());
    for &[va, off, len] in v.iter() {
        if len == 0 {
            continue;
        }
        let end = off.saturating_add(len);
        match out.last_mut() {
            Some(l) if l[0] == va && off <= l[1].saturating_add(l[2]) => {
                l[2] = end.max(l[1].saturating_add(l[2])) - l[1];
            }
            _ => out.push([va, off, len]),
        }
    }
    out
}

#[cfg(test)]
mod merge_ranges_tests {
    use super::merge_ranges;

    #[test]
    fn views_of_one_buffer_copy_each_byte_once() {
        let mut v = [
            [7, 256, 256],
            [7, 0, 256],
            [9, 0, 16],
            [7, 1024, 64],
            [7, 100, 50],
            [7, 2048, 0],
            [7, u64::MAX - 1, 8],
        ];
        assert_eq!(
            merge_ranges(&mut v),
            vec![[7, 0, 512], [7, 1024, 64], [7, u64::MAX - 1, 8], [9, 0, 16]]
        );
    }
}

#[cfg(test)]
mod cnt1_tests {
    use crate::bstats::{capture, col};

    /// CNT1: every staging read of the replay counts in `rb_d12`, and in its origin column
    /// (BET-STALL: a copy into a not-in-place readback buffer has its own, `rb_d12_copy`).
    #[test]
    fn rb_d12_counts_by_origin() {
        let ((), c) = capture::run(|| {
            super::rb_d12(col::RB_D12_IND);
            super::rb_d12(col::RB_D12_IND);
            super::rb_d12(col::RB_D12_PRED);
            super::rb_d12(col::RB_D12_TEX);
            super::rb_d12(col::RB_D12_COPY);
            super::rb_d12(col::RB_D12);
        });
        assert_eq!(c[col::RB_D12], 6);
        assert_eq!(
            (
                c[col::RB_D12_IND],
                c[col::RB_D12_PRED],
                c[col::RB_D12_TEX],
                c[col::RB_D12_COPY]
            ),
            (2, 1, 1, 1)
        );
    }
}

#[cfg(test)]
mod target_park_tests {
    use super::super::objects::{D12Device, D12Resource, D12RootSig};
    use super::*;

    fn cs_srv0(ctx: &ID3D11DeviceContext1) -> Option<ID3D11ShaderResourceView> {
        let mut out = [None];
        // SAFETY: plain COM call with one slot.
        unsafe { ctx.CSGetShaderResources(0, Some(&mut out)) };
        out[0].take()
    }

    fn target0(ctx: &ID3D11DeviceContext1) -> Option<ID3D11RenderTargetView> {
        let mut out = [None];
        // SAFETY: plain COM call with one slot.
        unsafe { ctx.OMGetRenderTargets(Some(&mut out), None) };
        out[0].take()
    }

    /// The replay through Targets(A), a dispatch whose table reads A, a draw, a second
    /// dispatch and a clear: the dispatch reads A with A unbound, the draw has A bound again,
    /// the second dispatch (after the draw cleared what was sent) parks again, and the clear
    /// binds A again. Switch off: the dispatch's view of A binds null, as before.
    #[test]
    fn a_dispatch_reading_the_bound_target_parks_it_until_the_next_draw() {
        let _devices = crate::com::test_devices::shared();
        let dev = D12Device::create(None).expect("our D3D12 device");
        let core = dev
            .cast_object_ref::<D12Device>()
            .expect("ours")
            .core
            .clone();
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 16,
            Height: 16,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut a: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer.
        unsafe {
            dev.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut a,
            )
        }
        .expect("A");
        let a = a.expect("resource");
        let a11 = a
            .cast_object_ref::<D12Resource>()
            .expect("ours")
            .inner
            .d11()
            .expect("A's D3D11 texture");
        let mut rtv = None;
        // SAFETY: a view of our own texture.
        unsafe { core.d11.CreateRenderTargetView(&a11, None, Some(&mut rtv)) }.expect("RTV");
        let rtv = rtv.expect("RTV");
        // SAFETY: plain creation call.
        let gheap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .expect("heap");
        // SAFETY: COM calls on a live heap; an SRV of A at its record 0.
        let gpu = unsafe {
            dev.CreateShaderResourceView(&a, None, gheap.GetCPUDescriptorHandleForHeapStart());
            gheap.GetGPUDescriptorHandleForHeapStart()
        };
        let range = D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let params = [D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        }];
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: 1,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: 0,
                    pStaticSamplers: std::ptr::null(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
                },
            },
        };
        // SAFETY: a valid description whose pointers outlive the call.
        let blob = unsafe { super::super::root_signature_model(&rs_desc) }
            .expect("model")
            .serialize()
            .expect("serialize");
        // SAFETY: plain creation call.
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig");
        let sig = rs
            .cast_object_ref::<D12RootSig>()
            .expect("ours")
            .inner
            .clone();
        let ctx = &core.ctx;
        let dispatch_reading_a = |park: bool| {
            let mut r = Replay::new(&core);
            r.park = park;
            r.begin_list();
            r.exec(&Cmd::Targets(vec![Some(rtv.clone())], None));
            r.exec(&Cmd::RootSig {
                compute: true,
                sig: Some(sig.clone()),
            });
            r.exec(&Cmd::Table {
                compute: true,
                param: 0,
                handle: gpu.ptr,
            });
            r.bind_stage(Stage::Compute, true);
            r
        };

        let mut r = dispatch_reading_a(true);
        assert!(cs_srv0(ctx).is_some(), "the dispatch reads A");
        assert!(target0(ctx).is_none(), "A is unbound at the dispatch");
        // (no pipeline state: the draw is skipped once the targets are back)
        r.exec(&Cmd::Draw(3, 1, 0, 0));
        assert!(
            target0(ctx).is_some_and(|t| t.as_raw() == rtv.as_raw()),
            "A is bound again at the draw"
        );
        assert!(
            cs_srv0(ctx).is_none(),
            "binding A unbound the dispatch's view"
        );
        r.bind_stage(Stage::Compute, true);
        assert!(cs_srv0(ctx).is_some(), "a second dispatch reads A");
        assert!(target0(ctx).is_none(), "and parked A again");
        // a clear brings the targets back first (it folds into the next pass's load)
        r.exec(&Cmd::ClearRtv(rtv.clone(), [0.0; 4]));
        assert!(target0(ctx).is_some(), "A is bound again at the clear");
        drop(r);

        let _r = dispatch_reading_a(false);
        assert!(
            cs_srv0(ctx).is_none(),
            "switch off: D3D11's rule binds null"
        );
        assert!(target0(ctx).is_some(), "switch off: A stays bound");
    }
}
