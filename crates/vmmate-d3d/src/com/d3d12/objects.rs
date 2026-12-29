//! The D3D12 device and its non-command objects: resources, descriptor heaps, fences, command
//! allocators, root signatures and pipeline states.

use super::list::D12List;
use super::*;

/// Page size of `BufferMemory` regions (CPU heap memory comes in whole such pages).
const BUFFER_MEMORY_ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;

macro_rules! object12_hooks {
    ($($imp:ident),* $(,)?) => {$(
        impl $imp {
            pub(crate) fn set_private_data(&self, g: *const GUID, n: u32, d: *const c_void) -> Result<()> {
                self.private.set(g, n, d)
            }
            pub(crate) fn set_private_data_interface(&self, g: *const GUID, u: Ref<IUnknown>) -> Result<()> {
                self.private.set_interface(g, u)
            }
            pub(crate) fn get_private_data(&self, g: *const GUID, n: *mut u32, d: *mut c_void) -> Result<()> {
                self.private.get(g, n, d)
            }
            pub(crate) fn set_name(&self, _name: &PCWSTR) -> Result<()> {
                Ok(())
            }
        }
    )*};
}
pub(crate) use object12_hooks;

macro_rules! child12_hooks {
    ($($imp:ident),* $(,)?) => {$(
        $crate::com::d3d12::objects::object12_hooks!($imp);
        impl $imp {
            pub(crate) fn get_device(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
                parent(&self.device, riid, pp)
            }
        }
    )*};
}
pub(crate) use child12_hooks;

object12_hooks!(D12Device_Impl);
child12_hooks!(
    D12Resource_Impl,
    D12DescHeap_Impl,
    D12Fence_Impl,
    D12Allocator_Impl,
    D12RootSig_Impl,
    D12Pso_Impl,
    D12CmdSig_Impl,
    D12QueryHeap_Impl,
    D12Heap_Impl,
);

/// Writes a new object through `riid`/`pp`.
pub(crate) fn out<I: Interface>(obj: I, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
    if pp.is_null() {
        // a creation call without an out pointer only validates
        return Err(S_FALSE.into());
    }
    let r = parent(&obj, riid, pp);
    if r.is_err() {
        // the interface an app asked a new object for and we do not offer (the next gap)
        // SAFETY: the app passes a valid IID pointer (or null).
        let iid = unsafe { riid.as_ref() }
            .map(|g| format!("{g:?}"))
            .unwrap_or_default();
        once12(&format!(
            "created object does not offer the interface {iid}"
        ));
    }
    r
}

// ---------------------------------------------------------------- device

#[implement(ID3D12Device10)]
pub(crate) struct D12Device {
    pub(crate) core: Arc<Core>,
    adapter: IDXGIAdapter,
    private: Private,
}

impl D12Device {
    pub(crate) fn create(adapter: Option<IDXGIAdapter>) -> Result<ID3D12Device> {
        Self::create_in(adapter, |_| {})
    }

    #[cfg(test)]
    pub(crate) fn create_with_gpu(init: impl FnOnce(&Gpu)) -> Result<ID3D12Device> {
        Self::create_in(None, init)
    }

    fn create_in(adapter: Option<IDXGIAdapter>, init: impl FnOnce(&Gpu)) -> Result<ID3D12Device> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev: *mut c_void = std::ptr::null_mut();
        let mut ctx: *mut c_void = std::ptr::null_mut();
        let a = adapter
            .as_ref()
            .map_or(std::ptr::null_mut(), |a| a.as_raw());
        // SAFETY: our own D3D11CreateDevice with valid arguments; it AddRefs the outputs.
        let hr = unsafe {
            super::super::create_device_i686(
                a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                0,
                levels.as_ptr(),
                levels.len() as u32,
                7,
                &mut dev,
                std::ptr::null_mut(),
                &mut ctx,
            )
        };
        hr.ok()?;
        // SAFETY: both pointers were just returned owned by D3D11CreateDevice.
        let (dev, ctx) = unsafe {
            (
                ID3D11Device::from_raw(dev),
                ID3D11DeviceContext::from_raw(ctx),
            )
        };
        let d11: ID3D11Device1 = dev.cast()?;
        let ctx: ID3D11DeviceContext1 = ctx.cast()?;
        // Queues, presents and resource creation reach the device from any thread.
        if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
            // SAFETY: plain COM call.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let inner = d11
            .cast_object_ref::<Device>()
            .map_err(|_| Error::from(E_FAIL))?;
        // its shaders may be DXIL (Shader Model 6): the host translates them (vmmate-dxil)
        inner.d3d12.store(true, Ordering::Relaxed);
        let gpu = inner.gpu.clone();
        let fence_wait = inner.fence_wait;
        // The caps answers, once: the hello is read with the recorder held (it is there from
        // the executor's attach on), so every CheckFeatureSupport answers the same.
        let progress = gpu
            .lock_counted(crate::bstats::Lock::Recorder)
            .ok()
            .map(|r| {
                crate::com::hostcaps::note_gpu(&gpu, &r);
                // SAFETY: the cell lives in the core, which holds `gpu` (the recorder owning the
                // ring).
                unsafe { r.progress_cell() }
            });
        let (caps, host) = crate::com::hostcaps::answers();
        // mesh shaders: the switch, and a consumer that draws mesh pipelines
        let mesh = mesh_on()
            && gpu
                .lock_counted(crate::bstats::Lock::Recorder)
                .is_ok_and(|r| r.executes_mesh());
        let caps = caps.with_mesh(mesh, Some(&host));
        let adapter = match adapter {
            Some(a) => a,
            // SAFETY: plain COM calls on our own device.
            None => unsafe { d11.cast::<IDXGIDevice>()?.GetAdapter()? },
        };
        // only with the asynchronous executor: synchronous presents and readbacks would
        // just move the waiting to another thread
        let qthread: Option<Arc<QueueThread>> =
            (fence_wait.is_some() && queue_thread_on()).then(Arc::default);
        init(&gpu);
        let lanes = async_compute_on() && gpu.lock().is_ok_and(|r| r.runs_lanes());
        let runs12 = crate::d12native::enabled() && gpu.lock().is_ok_and(|r| r.runs_d3d12_mtl4());
        let caps12 = if runs12 {
            let flags = rec(&gpu, |r| {
                let _ = r.va12(0, 0, u32::MAX, 0, 0);
                r.flags12()
            })
            .unwrap_or(0);
            crate::d12native::Caps::of(flags).on_lanes(lanes)
        } else {
            crate::d12native::Caps::default()
        };
        let core = Arc::new(Core {
            d11,
            ctx,
            gpu,
            fence_wait,
            va: Mutex::new(VaSpace::default()),
            va_changes: AtomicU64::new(0),
            root_vas: Mutex::new((0, Err(vmmate_d3d12::indirect::CpuRoute::RootTable))),
            replay: Mutex::new(()),
            waiter: Arc::default(),
            removed: AtomicBool::new(false),
            progress,
            caps,
            qthread: qthread.clone(),
            gates: (progress_on() || lanes).then(|| DevGates::new(qthread)),
            lanes: lanes.then(Arc::default),
            next_queue: AtomicU32::new(1),
            kicked: AtomicBool::new(false),
            fences: Mutex::new(Vec::new()),
            native12: crate::d12lists::Native12::new(),
            runs12,
            caps12,
            rect_clear: std::sync::OnceLock::new(),
        });
        let d10: ID3D12Device10 = D12Device {
            core,
            adapter,
            private: Private::default(),
        }
        .into();
        // null out pointers of CreateSharedHandle / OpenSharedHandleByName (`retval_guards`)
        crate::com::retval_guards::install_D12Device(&d10);
        let d: ID3D12Device = d10.into();
        super::abi::fix_device(&d);
        Ok(d)
    }
}

/// The size and alignment of `descs` placed one after the other in one heap; with `info1`
/// non-null, each one's offset, size and alignment too (`descs.len()` entries, API contract).
/// GetResourceAllocationInfo's answer for invalid input (D3D12: SizeInBytes UINT64_MAX).
const ALLOCATION_INFO_ERROR: D3D12_RESOURCE_ALLOCATION_INFO = D3D12_RESOURCE_ALLOCATION_INFO {
    SizeInBytes: u64::MAX,
    Alignment: 0,
};

/// Descriptions one GetResourceAllocationInfo call may pass (the count is the app's; a
/// larger one is refused before any slice is formed from it).
const MAX_ALLOCATION_DESCS: u32 = 4096;

fn allocation_info(
    descs: &[D3D12_RESOURCE_DESC],
    info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
) -> D3D12_RESOURCE_ALLOCATION_INFO {
    let info = allocation_info_in(descs, info1, super::ue1::nyi2_on());
    super::ue1::trace_allocation(descs, &info);
    info
}

/// [`allocation_info`] in today's mode (`spec` false: the requested alignment or 64 KiB, and
/// at least 64 KiB overall) or D3D12's (`spec`, VMMATE_D3D12_NYI2: the runtime's alignment
/// rules, `ue1::placement_alignment`).
pub(crate) fn allocation_info_in(
    descs: &[D3D12_RESOURCE_DESC],
    info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
    spec: bool,
) -> D3D12_RESOURCE_ALLOCATION_INFO {
    let mut size = 0u64;
    let mut align = if spec && !descs.is_empty() {
        1
    } else {
        64u64 << 10
    };
    for (i, d) in descs.iter().enumerate() {
        let a = if spec {
            match super::ue1::placement_alignment(d) {
                Some(a) => a,
                None => return super::ue1::rejected_info(descs),
            }
        } else if d.Alignment != 0 {
            d.Alignment
        } else {
            64 << 10
        };
        align = align.max(a);
        // (app sizes: saturate instead of wrapping; an alignment that is no power of two
        // or rounds past u64 makes the answer the error value below)
        let Some(off) = size
            .checked_next_multiple_of(a)
            .filter(|_| a.is_power_of_two())
        else {
            return ALLOCATION_INFO_ERROR;
        };
        let bytes = placement_bytes(d, spec);
        if spec && bytes == u64::MAX {
            return super::ue1::rejected_info(descs);
        }
        size = off.saturating_add(bytes);
        if !info1.is_null() {
            // SAFETY: the app passes one entry per description (API contract).
            unsafe {
                *info1.add(i) = D3D12_RESOURCE_ALLOCATION_INFO1 {
                    Offset: off,
                    Alignment: a,
                    SizeInBytes: bytes,
                }
            };
        }
    }
    if spec {
        return match size.checked_next_multiple_of(align) {
            Some(s) => D3D12_RESOURCE_ALLOCATION_INFO {
                SizeInBytes: s,
                Alignment: align,
            },
            None => super::ue1::rejected_info(descs),
        };
    }
    D3D12_RESOURCE_ALLOCATION_INFO {
        SizeInBytes: size.next_multiple_of(align),
        Alignment: align,
    }
}

/// D3D12_RESOURCE_DESC1 without the sampler-feedback mip region (no sampler feedback here).
fn desc0(d: &D3D12_RESOURCE_DESC1) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: d.Dimension,
        Alignment: d.Alignment,
        Width: d.Width,
        Height: d.Height,
        DepthOrArraySize: d.DepthOrArraySize,
        MipLevels: d.MipLevels,
        Format: d.Format,
        SampleDesc: d.SampleDesc,
        Layout: d.Layout,
        Flags: d.Flags,
    }
}

/// The DESC1 at `p` as a DESC (null stays null: the callee refuses it).
fn desc0_ptr(p: *const D3D12_RESOURCE_DESC1) -> Option<D3D12_RESOURCE_DESC> {
    // SAFETY: the app passes a valid description or null.
    unsafe { p.as_ref() }.map(desc0)
}

impl D12Device_Impl {
    pub(crate) fn me(&self) -> ID3D12Device {
        // the leaf interface is the ID3D12Device pointer too (one vtable, windows-rs parents)
        let leaf: ID3D12Device10 = self.to_interface();
        leaf.into()
    }

    // ---- ID3D12Device1..10 (docs/designs/d3d12.md 12.15): the later device interfaces that
    // samples and engines ask D3D12CreateDevice for. Protected sessions, residency and
    // pipeline libraries are not offered; the rest forward to the ID3D12Device methods.

    pub(crate) fn set_residency_priority(
        &self,
        _n: u32,
        _objs: *const Option<ID3D12Pageable>,
        _prio: *const D3D12_RESIDENCY_PRIORITY,
    ) -> Result<()> {
        // unified memory: everything stays resident
        Ok(())
    }
    pub(crate) fn create_command_list1(
        &self,
        _mask: u32,
        ty: D3D12_COMMAND_LIST_TYPE,
        _flags: D3D12_COMMAND_LIST_FLAGS,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // created closed: the app Resets it with an allocator before recording
        let l = D12List::create(self.me(), ty, None, None);
        // SAFETY: plain COM call on our own list.
        unsafe { l.Close() }?;
        out(l, riid, pp)
    }
    pub(crate) fn create_committed_resource1(
        &self,
        heap: *const D3D12_HEAP_PROPERTIES,
        flags: D3D12_HEAP_FLAGS,
        desc: *const D3D12_RESOURCE_DESC,
        state: D3D12_RESOURCE_STATES,
        clear: *const D3D12_CLEAR_VALUE,
        session: Ref<ID3D12ProtectedResourceSession>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if session.is_some() {
            return Err(E_INVALIDARG.into());
        }
        self.create_committed_resource(heap, flags, desc, state, clear, riid, pp)
    }
    pub(crate) fn create_heap1(
        &self,
        desc: *const D3D12_HEAP_DESC,
        session: Ref<ID3D12ProtectedResourceSession>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if session.is_some() {
            return Err(E_INVALIDARG.into());
        }
        self.create_heap(desc, riid, pp)
    }
    pub(crate) fn get_resource_allocation_info1(
        &self,
        _mask: u32,
        n: u32,
        descs: *const D3D12_RESOURCE_DESC,
        info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
    ) -> D3D12_RESOURCE_ALLOCATION_INFO {
        if n == 0 {
            return allocation_info(&[], std::ptr::null_mut());
        }
        if descs.is_null() || n > MAX_ALLOCATION_DESCS {
            return ALLOCATION_INFO_ERROR;
        }
        // SAFETY: `n` descriptions per the API.
        let v = unsafe { std::slice::from_raw_parts(descs, n as usize) };
        allocation_info(v, info1)
    }
    pub(crate) fn get_resource_allocation_info2(
        &self,
        _mask: u32,
        n: u32,
        descs: *const D3D12_RESOURCE_DESC1,
        info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1,
    ) -> D3D12_RESOURCE_ALLOCATION_INFO {
        if n == 0 {
            return allocation_info(&[], std::ptr::null_mut());
        }
        if descs.is_null() || n > MAX_ALLOCATION_DESCS {
            return ALLOCATION_INFO_ERROR;
        }
        // SAFETY: `n` descriptions per the API.
        let v: Vec<_> = unsafe { std::slice::from_raw_parts(descs, n as usize) }
            .iter()
            .map(desc0)
            .collect();
        allocation_info(&v, info1)
    }
    pub(crate) fn create_committed_resource2(
        &self,
        heap: *const D3D12_HEAP_PROPERTIES,
        flags: D3D12_HEAP_FLAGS,
        desc: *const D3D12_RESOURCE_DESC1,
        state: D3D12_RESOURCE_STATES,
        clear: *const D3D12_CLEAR_VALUE,
        session: Ref<ID3D12ProtectedResourceSession>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let d = desc0_ptr(desc).ok_or(Error::from(E_INVALIDARG))?;
        self.create_committed_resource1(heap, flags, &d, state, clear, session, riid, pp)
    }
    pub(crate) fn create_placed_resource1(
        &self,
        heap: Ref<ID3D12Heap>,
        offset: u64,
        desc: *const D3D12_RESOURCE_DESC1,
        state: D3D12_RESOURCE_STATES,
        clear: *const D3D12_CLEAR_VALUE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let d = desc0_ptr(desc).ok_or(Error::from(E_INVALIDARG))?;
        self.create_placed_resource(heap, offset, &d, state, clear, riid, pp)
    }
    pub(crate) fn create_committed_resource3(
        &self,
        heap: *const D3D12_HEAP_PROPERTIES,
        flags: D3D12_HEAP_FLAGS,
        desc: *const D3D12_RESOURCE_DESC1,
        _layout: D3D12_BARRIER_LAYOUT,
        clear: *const D3D12_CLEAR_VALUE,
        session: Ref<ID3D12ProtectedResourceSession>,
        _ncast: u32,
        _cast: *const DXGI_FORMAT,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // layouts and castable formats: no enhanced barriers (OPTIONS12 says so), views of
        // another format of the same family work without the list
        self.create_committed_resource2(
            heap,
            flags,
            desc,
            D3D12_RESOURCE_STATE_COMMON,
            clear,
            session,
            riid,
            pp,
        )
    }
    pub(crate) fn create_placed_resource2(
        &self,
        heap: Ref<ID3D12Heap>,
        offset: u64,
        desc: *const D3D12_RESOURCE_DESC1,
        _layout: D3D12_BARRIER_LAYOUT,
        clear: *const D3D12_CLEAR_VALUE,
        _ncast: u32,
        _cast: *const DXGI_FORMAT,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        self.create_placed_resource1(
            heap,
            offset,
            desc,
            D3D12_RESOURCE_STATE_COMMON,
            clear,
            riid,
            pp,
        )
    }
    pub(crate) fn get_copyable_footprints1(
        &self,
        desc: *const D3D12_RESOURCE_DESC1,
        first: u32,
        n: u32,
        base: u64,
        layouts: *mut D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: *mut u32,
        row_bytes: *mut u64,
        total: *mut u64,
    ) {
        // a null description reports nothing, as GetCopyableFootprints does
        let Some(d) = desc0_ptr(desc) else {
            return;
        };
        self.get_copyable_footprints(&d, first, n, base, layouts, rows, row_bytes, total)
    }
    pub(crate) fn check_driver_matching_identifier(
        &self,
        _ty: D3D12_SERIALIZED_DATA_TYPE,
        _id: *const D3D12_SERIALIZED_DATA_DRIVER_MATCHING_IDENTIFIER,
    ) -> D3D12_DRIVER_MATCHING_IDENTIFIER_STATUS {
        // no serialized raytracing acceleration structures (raytracing tier: not supported)
        D3D12_DRIVER_MATCHING_IDENTIFIER_UNSUPPORTED_TYPE
    }
    pub(crate) fn create_pipeline_library(
        &self,
        blob: *const c_void,
        len: usize,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // switch off: DXGI_ERROR_UNSUPPORTED, the documented "no pipeline libraries" answer
        // (apps then create their PSOs directly; our PSO creation caches translated shaders)
        create_library(self.me(), blob, len, riid, pp)
    }
    /// ID3D12Device2::CreatePipelineState: a pipeline state stream (stream.rs) into the
    /// graphics or compute path.
    pub(crate) fn create_pipeline_state(
        &self,
        desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let Some(d) = (unsafe { desc.as_ref() }).filter(|d| {
            !d.pPipelineStateSubobjectStream.is_null()
                && d.SizeInBytes != 0
                && d.SizeInBytes <= super::stream::MAX_STREAM
        }) else {
            crate::stats::COUNTS.d12_pso_refused.bump();
            refused12(
                "CreatePipelineState: no description, no stream, or one empty or over 64 KiB",
            );
            return Err(E_INVALIDARG.into());
        };
        // SAFETY: the app's stream is SizeInBytes readable bytes (checked non-null, capped).
        let bytes = unsafe {
            std::slice::from_raw_parts(d.pPipelineStateSubobjectStream.cast::<u8>(), d.SizeInBytes)
        };
        // mesh pipelines only where OPTIONS7 answers tier 1 (Windows refuses them at tier 0)
        let parsed = super::stream::parse(bytes, self.core.caps.mesh_shader_tier >= 1)
            .inspect_err(|_| crate::stats::COUNTS.d12_pso_refused.bump())?;
        match parsed {
            super::stream::StreamPso::Graphics(g, folded) => {
                self.create_graphics(&g, &folded, riid, pp)
            }
            super::stream::StreamPso::Compute(c) => {
                self.create_compute_pipeline_state(&c, riid, pp)
            }
            super::stream::StreamPso::Mesh(m) => {
                let p = PsoInner::mesh(&self.core, &m)
                    .inspect_err(|_| crate::stats::COUNTS.d12_pso_refused.bump())?;
                if pp.is_null() {
                    return Err(S_FALSE.into());
                }
                // (no pipeline library digest: libraries hold graphics and compute pipelines)
                out(D12Pso::com(self.me(), p, None), riid, pp)
            }
        }
    }
    pub(crate) fn get_node_count(&self) -> u32 {
        1
    }
    pub(crate) fn create_command_queue(
        &self,
        desc: *const D3D12_COMMAND_QUEUE_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        out(D12Queue::create(self.core.clone(), self.me(), d), riid, pp)
    }
    pub(crate) fn create_command_allocator(
        &self,
        ty: D3D12_COMMAND_LIST_TYPE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let id = if self.core.runs12 {
            rec(&self.core.gpu, |r| r.mint12()).unwrap_or(0)
        } else {
            0
        };
        let a: ID3D12CommandAllocator = D12Allocator {
            device: self.me(),
            ty,
            inner: Arc::new(crate::d12lists::Alloc12::new(id)),
            private: Private::default(),
        }
        .into();
        out(a, riid, pp)
    }
    pub(crate) fn create_command_list(
        &self,
        _mask: u32,
        ty: D3D12_COMMAND_LIST_TYPE,
        alloc: Ref<ID3D12CommandAllocator>,
        pso: Ref<ID3D12PipelineState>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let l = D12List::create(self.me(), ty, pso.as_ref(), alloc.as_ref());
        out(l, riid, pp)
    }
    pub(crate) fn create_graphics_pipeline_state(
        &self,
        desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        self.create_graphics(d, &super::stream::Folded::default(), riid, pp)
    }
    /// A graphics PSO from a description and what its stream carried beside it (stream.rs):
    /// DepthBoundsTestEnable, and what folding dropped, for the pipeline library digest.
    fn create_graphics(
        &self,
        d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        folded: &super::stream::Folded,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let mut p = PsoInner::graphics(&self.core, d)
            .inspect_err(|e| pso_refused("CreateGraphicsPipelineState", e))?;
        p.depth_bounds = folded.depth_bounds;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        let digest = pipeline_library_on()
            .then(|| graphics_digest(d, folded))
            .flatten();
        out(D12Pso::com(self.me(), p, digest), riid, pp)
    }
    pub(crate) fn create_compute_pipeline_state(
        &self,
        desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let p = PsoInner::compute(&self.core, d)
            .inspect_err(|e| pso_refused("CreateComputePipelineState", e))?;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        let digest = pipeline_library_on().then(|| compute_digest(d)).flatten();
        out(D12Pso::com(self.me(), p, digest), riid, pp)
    }
    pub(crate) fn create_command_signature(
        &self,
        desc: *const D3D12_COMMAND_SIGNATURE_DESC,
        rs: Ref<ID3D12RootSignature>,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let n = d.NumArgumentDescs as usize;
        if n == 0 || n > vmmate_d3d12::indirect::MAX_ARGS || d.pArgumentDescs.is_null() {
            log12(&format!("CreateCommandSignature: {n} arguments"));
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: `NumArgumentDescs` descriptions per the API (count bounded above).
        let descs = unsafe { std::slice::from_raw_parts(d.pArgumentDescs, n) };
        let raw: Vec<vmmate_d3d12::indirect::RawArg> = descs
            .iter()
            .map(|a| {
                // SAFETY: every union member is three u32 or fewer; unread words are the
                // app's bytes of the same 12-byte union, never interpreted unless the type
                // says so.
                let w: [u32; 3] = unsafe { std::mem::transmute_copy(&a.Anonymous) };
                vmmate_d3d12::indirect::RawArg {
                    ty: a.Type.0 as u32,
                    a: w[0],
                    b: w[1],
                    c: w[2],
                }
            })
            .collect();
        let sig = rs
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12RootSig>().ok())
            .map(|r| r.inner.clone());
        // DISPATCH_MESH arguments only where OPTIONS7 answers tier 1, as mesh pipelines
        let new = if self.core.caps.mesh_shader_tier >= 1 {
            vmmate_d3d12::indirect::Signature::new_mesh
        } else {
            vmmate_d3d12::indirect::Signature::new
        };
        let inner = new(d.ByteStride, &raw, sig.as_ref().map(|s| &s.model)).map_err(|e| {
            log12(&format!("CreateCommandSignature: {e}"));
            Error::from(E_INVALIDARG)
        })?;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        out(
            ID3D12CommandSignature::from(D12CmdSig {
                device: self.me(),
                inner: Arc::new(inner),
                private: Private::default(),
            }),
            riid,
            pp,
        )
    }
    pub(crate) fn create_query_heap(
        &self,
        desc: *const D3D12_QUERY_HEAP_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        // timestamps: CPU nanoseconds at the replay, the queue's 1 GHz frequency. Occlusion:
        // the executor does not count samples yet, so every query reports "visible" (a
        // predicated or CPU-culled draw is never wrongly hidden; it costs the draw it would
        // have saved). Real counts: Metal visibility result buffers (d3d12.md 12.15).
        let so = d.Type == D3D12_QUERY_HEAP_TYPE_SO_STATISTICS && crate::so12::enabled();
        if d.Type != D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            && d.Type != D3D12_QUERY_HEAP_TYPE_OCCLUSION
            && !so
        {
            once12(&format!(
                "CreateQueryHeap type {}: only timestamp and occlusion heaps are supported",
                d.Type.0
            ));
            return Err(E_NOTIMPL.into());
        }
        if d.Count == 0 || d.Count > MAX_QUERIES {
            return Err(E_INVALIDARG.into());
        }
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        // SO statistics: the begin / end words live on the GPU (resolved there, no readback)
        let so = if so {
            if !rec(&self.core.gpu, |r| r.executes_so12()).unwrap_or(false) {
                once12(
                    "SO statistics query heap: the GPU executor does not run D3D12 stream output",
                );
                return Err(E_NOTIMPL.into());
            }
            let b: ID3D11Buffer = new_buffer11(
                &self.core,
                u64::from(d.Count) * crate::so12::QUERY_BYTES,
                D3D12_RESOURCE_FLAG_NONE,
            )?
            .cast()?;
            let id = b.cast_object_ref::<crate::com::Buffer>()?.id;
            Some((b, id))
        } else {
            None
        };
        // occlusion heaps: counted by the GPU with the switch on
        let cells = (d.Type == D3D12_QUERY_HEAP_TYPE_OCCLUSION)
            .then(|| {
                crate::com::rec(&self.core.gpu, |r| {
                    r.occlusion_alloc(d.Count, crate::com::virtual_alloc)
                })
                .flatten()
            })
            .flatten()
            .map(|first| (self.core.gpu.clone(), first));
        if d.Type == D3D12_QUERY_HEAP_TYPE_OCCLUSION && cells.is_none() {
            once12("occlusion query heap: results report every query visible (not counted)");
        }
        let values = (0..d.Count).map(|_| AtomicU64::new(0)).collect();
        // D3D12 has no Disjoint flag, so a heap is never undecided: the mode is decided here (load
        // time, at most 500 ms the first time) and a GPU-mode heap gets its GPU buffer
        let gpu = (d.Type == D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            && crate::recorder::ts::switch_on()
            && matches!(
                crate::com::tsq::decide(&self.core.gpu),
                crate::recorder::ts::Mode::Gpu(_)
            ))
        .then(|| ResInner::hidden_buffer(&self.core, u64::from(d.Count) * 8))
        .flatten();
        out(
            ID3D12QueryHeap::from(D12QueryHeap {
                device: self.me(),
                inner: Arc::new(QueryHeapInner {
                    ty: d.Type,
                    values,
                    gpu,
                    so,
                    cells,
                    buf12: std::sync::OnceLock::new(),
                }),
                private: Private::default(),
            }),
            riid,
            pp,
        )
    }
    pub(crate) fn check_feature_support(
        &self,
        feature: D3D12_FEATURE,
        data: *mut c_void,
        size: u32,
    ) -> Result<()> {
        check_feature(&self.core, feature, data, size)
    }
    pub(crate) fn create_descriptor_heap(
        &self,
        desc: *const D3D12_DESCRIPTOR_HEAP_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if d.NumDescriptors == 0 || d.NumDescriptors > 1_000_000 {
            return Err(E_INVALIDARG.into());
        }
        let n = d.NumDescriptors;
        // shader-visible heaps may get an executor mirror shaders read heap ranges through
        // (protocol 1.19, d3d12.md 12.19-12.20), made when a heap range first binds a table in
        // it (`HeapInner::mirror`): apps without heap ranges pay nothing per descriptor write
        let samplers = d.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER;
        let mirrorable = d.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0
            && (d.Type == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
                || (samplers && n <= sampler_mirror_max()));
        let inner = Arc::new(HeapInner {
            desc: d,
            base: new_handle_range(n),
            slots: Mutex::new(vec![Desc::Empty; n as usize]),
            mirrorable,
            gpu: Mutex::new(None),
            gpu_id: AtomicU32::new(0),
            cpu_recs: Mutex::new(HashMap::new()),
        });
        register_heap(&inner);
        let h: ID3D12DescriptorHeap = D12DescHeap {
            device: self.me(),
            inner,
            private: Private::default(),
        }
        .into();
        super::abi::fix_heap(&h);
        out(h, riid, pp)
    }
    pub(crate) fn get_descriptor_handle_increment_size(
        &self,
        _ty: D3D12_DESCRIPTOR_HEAP_TYPE,
    ) -> u32 {
        DESC_INC
    }
    pub(crate) fn create_root_signature(
        &self,
        _mask: u32,
        data: *const c_void,
        len: usize,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if data.is_null() || len == 0 {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the app passes `len` readable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
        let model = RootSignature::parse(bytes).map_err(|e| {
            log12(&format!("CreateRootSignature: {e:?}"));
            Error::from(super::validate::parse_refusal(bytes, e))
        })?;
        super::validate::root_signature(&model)?;
        let inner = RootSigInner::new(&self.core, model)?;
        let r: ID3D12RootSignature = D12RootSig {
            device: self.me(),
            inner: Arc::new(inner),
            digest: pipeline_library_on().then(|| vmmate_d3d12::psolib::sha256(bytes)),
            private: Private::default(),
        }
        .into();
        out(r, riid, pp)
    }
    pub(crate) fn create_constant_buffer_view(
        &self,
        desc: *const D3D12_CONSTANT_BUFFER_VIEW_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        // SAFETY: the app passes a valid description or null.
        let d = match unsafe { desc.as_ref() } {
            Some(d) => Desc::Cbv {
                va: d.BufferLocation,
                size: d.SizeInBytes,
            },
            None => Desc::Empty,
        };
        put_desc(&self.core, dest, d);
    }
    pub(crate) fn create_shader_resource_view(
        &self,
        res: Ref<ID3D12Resource>,
        desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        let r = res
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok());
        let d = r
            .as_ref()
            // SAFETY: the description is valid or null (API contract).
            .and_then(|r| r.inner.make_srv(&self.core, unsafe { desc.as_ref() }));
        if let (Some(v), Some(r)) = (&d, &r)
            && cpu_backed(&r.inner)
            && let Ok(o) = v.cast_object_ref::<crate::com::Srv>()
        {
            // SAFETY: as above.
            let b = unsafe { desc.as_ref() }
                .filter(|d| d.ViewDimension == D3D12_SRV_DIMENSION_BUFFER)
                // SAFETY: the buffer member of a buffer view.
                .map(|d| unsafe { d.Anonymous.Buffer })
                .map(|b| {
                    let stride = if b.StructureByteStride != 0 {
                        b.StructureByteStride
                    } else if b.Flags.contains(D3D12_BUFFER_SRV_FLAG_RAW) {
                        4
                    } else {
                        crate::format::format_info(desc_format_srv(desc)).0
                    };
                    (b.FirstElement, u64::from(b.NumElements), stride)
                });
            let _ = o.cpu_range.set(view_bytes(&r.inner, b));
        }
        put_desc(&self.core, dest, d.map_or(Desc::Empty, Desc::Srv));
    }
    pub(crate) fn create_unordered_access_view(
        &self,
        res: Ref<ID3D12Resource>,
        counter: Ref<ID3D12Resource>,
        desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        // SAFETY: the description is valid or null (API contract).
        let desc = unsafe { desc.as_ref() };
        let v = res
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
            .and_then(|r| r.inner.make_uav(&self.core, desc));
        let c = counter
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok());
        if let (Some(v), Some(c), Some(d)) = (&v, c, desc) {
            self.attach_counter(v, &c.inner, d);
        }
        if let Some(v) = &v
            && let Some(r) = res
                .as_ref()
                .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
                .filter(|r| cpu_backed(&r.inner))
            && let Ok(o) = v.cast_object_ref::<crate::com::Uav>()
        {
            let b = desc
                .filter(|d| d.ViewDimension == D3D12_UAV_DIMENSION_BUFFER)
                // SAFETY: the buffer member of a buffer view.
                .map(|d| (d.Format, unsafe { d.Anonymous.Buffer }))
                .map(|(f, b)| {
                    let stride = if b.StructureByteStride != 0 {
                        b.StructureByteStride
                    } else if b.Flags.contains(D3D12_BUFFER_UAV_FLAG_RAW) {
                        4
                    } else {
                        crate::format::format_info(f.0 as u32).0
                    };
                    (b.FirstElement, u64::from(b.NumElements), stride)
                });
            let _ = o.cpu_range.set(view_bytes(&r.inner, b));
        }
        put_desc(&self.core, dest, v.map_or(Desc::Empty, Desc::Uav));
    }

    /// A buffer UAV's append / consume counter in app memory (`pCounterResource` +
    /// `CounterOffsetInBytes`; protocol 1.18 `Ext::UavCounter`): shaders update that word on
    /// the GPU, where the app resets it with buffer copies and reads it as ExecuteIndirect's
    /// count. The executor checks the offset against the buffer again.
    fn attach_counter(
        &self,
        v: &ID3D11UnorderedAccessView,
        c: &Arc<ResInner>,
        d: &D3D12_UNORDERED_ACCESS_VIEW_DESC,
    ) {
        if d.ViewDimension != D3D12_UAV_DIMENSION_BUFFER {
            return;
        }
        // SAFETY: BUFFER selects the Buffer member.
        let off = unsafe { d.Anonymous.Buffer.CounterOffsetInBytes };
        let ok = c.is_buffer()
            && off.is_multiple_of(4)
            && off.checked_add(4).is_some_and(|e| e <= c.desc.Width);
        let ids = ok
            .then(|| c.gpu_buffer(&self.core))
            .flatten()
            .and_then(|b| b.cast_object_ref::<crate::com::Buffer>().ok().map(|b| b.id))
            .zip(v.cast_object_ref::<crate::com::Uav>().ok().map(|u| u.id))
            .zip(u32::try_from(off).ok());
        let sent = ids
            .and_then(|((buf, view), off)| rec(&self.core.gpu, |r| r.uav_counter(view, buf, off)));
        if sent != Some(true) {
            once12("UAV counter resource not attached (offset, resource or older executor)");
        }
    }
    pub(crate) fn create_render_target_view(
        &self,
        res: Ref<ID3D12Resource>,
        desc: *const D3D12_RENDER_TARGET_VIEW_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        let d = res
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
            // SAFETY: as above.
            .and_then(|r| r.inner.make_rtv(&self.core, unsafe { desc.as_ref() }))
            .map_or(Desc::Empty, Desc::Rtv);
        put_desc(&self.core, dest, d);
    }
    pub(crate) fn create_depth_stencil_view(
        &self,
        res: Ref<ID3D12Resource>,
        desc: *const D3D12_DEPTH_STENCIL_VIEW_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        let d = res
            .as_ref()
            .and_then(|r| r.cast_object_ref::<D12Resource>().ok())
            // SAFETY: as above.
            .and_then(|r| r.inner.make_dsv(&self.core, unsafe { desc.as_ref() }))
            .map_or(Desc::Empty, Desc::Dsv);
        put_desc(&self.core, dest, d);
    }
    pub(crate) fn create_sampler(
        &self,
        desc: *const D3D12_SAMPLER_DESC,
        dest: &D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
        // SAFETY: the app passes a valid description.
        let d = unsafe { desc.as_ref() }
            .and_then(|d| sampler_state(&self.core, &sampler11(d)))
            .map_or(Desc::Empty, Desc::Sampler);
        put_desc(&self.core, dest, d);
    }
    pub(crate) fn copy_descriptors(
        &self,
        ndst: u32,
        dst_starts: *const D3D12_CPU_DESCRIPTOR_HANDLE,
        dst_sizes: *const u32,
        nsrc: u32,
        src_starts: *const D3D12_CPU_DESCRIPTOR_HANDLE,
        src_sizes: *const u32,
        _ty: D3D12_DESCRIPTOR_HEAP_TYPE,
    ) {
        if dst_starts.is_null()
            || src_starts.is_null()
            || ndst as usize > MAX_DESC_COPY
            || nsrc as usize > MAX_DESC_COPY
        {
            return;
        }
        // SAFETY: arrays of the given lengths per the API (sizes arrays may be null: 1 each).
        let (ds, ss) = unsafe {
            (
                std::slice::from_raw_parts(dst_starts, ndst as usize),
                std::slice::from_raw_parts(src_starts, nsrc as usize),
            )
        };
        let size = |p: *const u32, i: usize| {
            if p.is_null() {
                1
            } else {
                // SAFETY: as above.
                unsafe { *p.add(i) as usize }
            }
        };
        // flatten the sources (at most the largest heap's worth), then scatter into the
        // destinations; a handle that would wrap around resolves to nothing
        let mut src = Vec::new();
        for (i, h) in ss.iter().enumerate() {
            let n = size(src_sizes, i);
            if n > MAX_DESC_COPY - src.len() {
                return;
            }
            for k in 0..n {
                src.push(
                    nth_handle(h.ptr, k)
                        .and_then(desc_at)
                        .unwrap_or(Desc::Empty),
                );
            }
        }
        let mut it = src.into_iter();
        for (i, h) in ds.iter().enumerate() {
            let n = size(dst_sizes, i);
            let mut written = 0;
            for k in 0..n {
                let Some(d) = it.next() else { break };
                if let Some(ptr) = nth_handle(h.ptr, k) {
                    put_desc_only(&D3D12_CPU_DESCRIPTOR_HANDLE { ptr }, d);
                    written = k + 1;
                }
            }
            // one HeapWrite per destination range of a shader-visible heap
            mirror_range(&self.core, h.ptr, written);
            if written < n {
                return;
            }
        }
    }
    pub(crate) fn copy_descriptors_simple(
        &self,
        n: u32,
        dst: &D3D12_CPU_DESCRIPTOR_HANDLE,
        src: &D3D12_CPU_DESCRIPTOR_HANDLE,
        ty: D3D12_DESCRIPTOR_HEAP_TYPE,
    ) {
        let one = 1u32;
        let _ = one;
        let sizes = [n];
        self.copy_descriptors(1, dst, sizes.as_ptr(), 1, src, sizes.as_ptr(), ty);
    }
    pub(crate) fn get_resource_allocation_info(
        &self,
        _mask: u32,
        n: u32,
        descs: *const D3D12_RESOURCE_DESC,
    ) -> D3D12_RESOURCE_ALLOCATION_INFO {
        let v = if descs.is_null() {
            Vec::new()
        } else {
            // SAFETY: `n` descriptions per the API.
            unsafe { std::slice::from_raw_parts(descs, n as usize) }.to_vec()
        };
        allocation_info(&v, std::ptr::null_mut())
    }
    pub(crate) fn get_custom_heap_properties(
        &self,
        _mask: u32,
        ty: D3D12_HEAP_TYPE,
    ) -> D3D12_HEAP_PROPERTIES {
        // unified memory: every heap is CPU-visible, write-back for readback, combining else
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: if ty == D3D12_HEAP_TYPE_READBACK {
                D3D12_CPU_PAGE_PROPERTY_WRITE_BACK
            } else if ty == D3D12_HEAP_TYPE_DEFAULT {
                D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE
            } else {
                D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE
            },
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        }
    }
    pub(crate) fn create_committed_resource(
        &self,
        heap: *const D3D12_HEAP_PROPERTIES,
        _flags: D3D12_HEAP_FLAGS,
        desc: *const D3D12_RESOURCE_DESC,
        _state: D3D12_RESOURCE_STATES,
        _clear: *const D3D12_CLEAR_VALUE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes valid descriptions.
        let (h, d) = unsafe { (heap.as_ref(), desc.as_ref()) };
        let (h, d) = (
            *h.ok_or(Error::from(E_INVALIDARG))?,
            *d.ok_or(Error::from(E_INVALIDARG))?,
        );
        let inner = ResInner::committed(&self.core, h, d).inspect_err(|e| {
            log12(&format!(
                "CreateCommittedResource: heap {} dim {} {}x{}x{} mips {} format {} samples {} layout {} align {} flags {:#x}: {:?}",
                h.Type.0,
                d.Dimension.0,
                d.Width,
                d.Height,
                d.DepthOrArraySize,
                d.MipLevels,
                d.Format.0,
                d.SampleDesc.Count,
                d.Layout.0,
                d.Alignment,
                d.Flags.0,
                e.code()
            ))
        })?;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        out(D12Resource::create(self.me(), inner), riid, pp)
    }
    pub(crate) fn create_heap(
        &self,
        desc: *const D3D12_HEAP_DESC,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let heap = PlacedHeap::new(&self.core, d).inspect_err(|e| {
            log12(&format!(
                "CreateHeap: type {} size {} align {} flags {:#x}: {:?}",
                d.Properties.Type.0,
                d.SizeInBytes,
                d.Alignment,
                d.Flags.0,
                e.code()
            ))
        })?;
        let h: ID3D12Heap = D12Heap {
            device: self.me(),
            inner: Arc::new(heap),
            private: Private::default(),
        }
        .into();
        super::abi::fix_placed_heap(&h);
        out(h, riid, pp)
    }
    /// ID3D12Device3::OpenExistingHeapFromAddress (VMMATE_D3D12_NYI2; off: not implemented, as
    /// before): a custom write-back heap over the app's VirtualAlloc allocation at `addr`,
    /// whose placed buffers read and write that memory (UE's GPU breadcrumbs, UE1).
    pub(crate) fn open_existing_heap_from_address(
        &self,
        addr: *const c_void,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if !super::ue1::nyi2_on() {
            nyi("ID3D12Device3::OpenExistingHeapFromAddress");
            return Err(E_NOTIMPL.into());
        }
        self.open_existing_heap(addr, riid, pp)
    }
    /// [`Self::open_existing_heap_from_address`] with the switch on.
    pub(crate) fn open_existing_heap(
        &self,
        addr: *const c_void,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let Some((ptr, bytes)) = super::ue1::host_region(addr) else {
            once12(
                "OpenExistingHeapFromAddress: not the start of one committed read/write allocation",
            );
            return Err(E_INVALIDARG.into());
        };
        let heap = PlacedHeap::external(super::ue1::existing_heap_desc(bytes), ptr)?;
        let h: ID3D12Heap = D12Heap {
            device: self.me(),
            inner: Arc::new(heap),
            private: Private::default(),
        }
        .into();
        super::abi::fix_placed_heap(&h);
        out(h, riid, pp)
    }
    #[allow(clippy::too_many_arguments, reason = "the COM method's parameters")]
    pub(crate) fn create_placed_resource(
        &self,
        heap: Ref<ID3D12Heap>,
        offset: u64,
        desc: *const D3D12_RESOURCE_DESC,
        _state: D3D12_RESOURCE_STATES,
        _clear: *const D3D12_CLEAR_VALUE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the app passes a valid description.
        let d = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let h = heap
            .as_ref()
            .and_then(|h| h.cast_object_ref::<D12Heap>().ok())
            .map(|h| h.inner.clone())
            .ok_or(Error::from(E_INVALIDARG))?;
        if super::ue1::nyi2_on() && super::ue1::texture_in_buffer_heap(h.desc.Flags, &d) {
            once12("CreatePlacedResource: a texture in a buffers-only heap is invalid");
            return Err(E_INVALIDARG.into());
        }
        if super::ue1::nyi2_on() && super::ue1::small_alignment_refused(&d) {
            once12("CreatePlacedResource: 4 KiB alignment on a texture that is not small");
            return Err(E_INVALIDARG.into());
        }
        let inner =
            ResInner::new(&self.core, h.desc.Properties, d, Some((&h, offset))).inspect_err(|e| {
                log12(&format!(
                    "CreatePlacedResource: heap type {} size {} offset {} dim {} {}x{}x{} format {} flags {:#x}: {:?}",
                    h.desc.Properties.Type.0,
                    h.desc.SizeInBytes,
                    offset,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.Format.0,
                    d.Flags.0,
                    e.code()
                ))
            })?;
        if pp.is_null() {
            return Err(S_FALSE.into());
        }
        out(D12Resource::create(self.me(), inner), riid, pp)
    }
    pub(crate) fn create_fence(
        &self,
        initial: u64,
        flags: D3D12_FENCE_FLAGS,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        self.fence_object(
            Arc::new(FenceInner::new(initial)),
            flags.0 & D3D12_FENCE_FLAG_SHARED.0 != 0,
            riid,
            pp,
        )
    }
    /// A fence object of this device over `inner` (a new fence, or a shared one opened).
    fn fence_object(
        &self,
        inner: Arc<FenceInner>,
        shared: bool,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        self.core.note_fence(&inner);
        let f: ID3D12Fence = D12Fence {
            device: self.me(),
            inner,
            gates: self.core.gates.clone(),
            lanes: self.core.lanes.clone(),
            shared,
            private: Private::default(),
        }
        .into();
        out(f, riid, pp)
    }
    /// ID3D12Device::CreateSharedHandle: fences created with D3D12_FENCE_FLAG_SHARED, within
    /// the process, with `VMMATE_D3D_SHARED_FENCE=1` (`com/shared.rs`). Resources and heaps (and
    /// everything with the switch off) answer as before: not implemented.
    pub(crate) fn create_shared_handle(
        &self,
        object: Ref<ID3D12DeviceChild>,
        attributes: *const windows::Win32::Security::SECURITY_ATTRIBUTES,
        _access: u32,
        name: &PCWSTR,
    ) -> Result<HANDLE> {
        if super::super::shared::shared_fence_on()
            && let Some(f) = object
                .as_ref()
                .and_then(|o| o.cast_object_ref::<D12Fence>().ok())
        {
            if !f.shared {
                return Err(E_INVALIDARG.into());
            }
            return super::super::shared::share_fence(&f.inner, attributes, name);
        }
        nyi("ID3D12Device::CreateSharedHandle");
        Err(E_NOTIMPL.into())
    }
    /// ID3D12Device::OpenSharedHandle: a fence NT handle of this process (D3D11's or D3D12's)
    /// opens as a fence object of this device with `VMMATE_D3D_SHARED_FENCE=1`; anything else
    /// answers as before.
    pub(crate) fn open_shared_handle(
        &self,
        h: HANDLE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if !pp.is_null() {
            // SAFETY: out pointer per API.
            unsafe { *pp = std::ptr::null_mut() };
        }
        if super::super::shared::shared_fence_on() && super::super::shared::is_fence_handle(h) {
            if riid.is_null() || pp.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let inner = super::super::shared::open_fence(h)?;
            return self.fence_object(inner, true, riid, pp);
        }
        nyi("ID3D12Device::OpenSharedHandle");
        Err(E_NOTIMPL.into())
    }
    /// ID3D12Device::OpenSharedHandleByName: a new NT handle to the named shared fence (with
    /// `VMMATE_D3D_SHARED_FENCE=1`); anything else answers as before.
    pub(crate) fn open_shared_handle_by_name(&self, name: &PCWSTR, _access: u32) -> Result<HANDLE> {
        use windows::Win32::System::Memory::{FILE_MAP_READ, OpenFileMappingW};
        if super::super::shared::shared_fence_on() && !name.is_null() {
            // SAFETY: the caller's name, read by OpenFileMapping.
            let h = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, *name) }?;
            if super::super::shared::is_fence_handle(h) {
                return Ok(h);
            }
            // SAFETY: the handle opened above, not handed out.
            let _ = unsafe { CloseHandle(h) };
        }
        nyi("ID3D12Device::OpenSharedHandleByName");
        Err(E_NOTIMPL.into())
    }
    pub(crate) fn get_device_removed_reason(&self) -> Result<()> {
        // the executor removed the device (a GPU watchdog kill, `VMMATE_GPU_REMOVE_LATCH`): so
        // is this one, once, without waiting for a signal to stall
        if self.core.poll_removed() {
            Err(DXGI_ERROR_DEVICE_HUNG.into())
        } else {
            Ok(())
        }
    }
    pub(crate) fn get_copyable_footprints(
        &self,
        desc: *const D3D12_RESOURCE_DESC,
        first: u32,
        n: u32,
        base: u64,
        layouts: *mut D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: *mut u32,
        row_bytes: *mut u64,
        total: *mut u64,
    ) {
        // SAFETY: the app passes a valid description.
        let Some(d) = (unsafe { desc.as_ref() }) else {
            return;
        };
        let fill_total = |v: u64| {
            if !total.is_null() {
                // SAFETY: out pointer from the app.
                unsafe { *total = v };
            }
        };
        if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            if first != 0 || n != 1 || d.Width == 0 || d.Width > MAX_BUFFER {
                fill_total(u64::MAX);
                return;
            }
            // SAFETY: out pointers from the app (each null or one element).
            unsafe {
                if !layouts.is_null() {
                    *layouts = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: base,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_UNKNOWN,
                            Width: d.Width as u32,
                            Height: 1,
                            Depth: 1,
                            RowPitch: (d.Width as u32).next_multiple_of(256),
                        },
                    };
                }
                if !rows.is_null() {
                    *rows = 1;
                }
                if !row_bytes.is_null() {
                    *row_bytes = d.Width;
                }
            }
            fill_total(d.Width);
            return;
        }
        let mut dd = *d;
        if dd.MipLevels == 0 {
            dd.MipLevels = full_mips(&dd);
        }
        let Some((fps, size)) = tex_shape(&dd).footprints(first, n, base) else {
            fill_total(u64::MAX);
            return;
        };
        for (i, f) in fps.iter().enumerate() {
            // SAFETY: the app's arrays hold `n` elements each (when non-null).
            unsafe {
                if !layouts.is_null() {
                    *layouts.add(i) = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: f.offset,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: d.Format,
                            Width: f.width,
                            Height: f.height,
                            Depth: f.depth,
                            RowPitch: f.row_pitch,
                        },
                    };
                }
                if !rows.is_null() {
                    *rows.add(i) = f.rows;
                }
                if !row_bytes.is_null() {
                    *row_bytes.add(i) = f.row_bytes;
                }
            }
        }
        fill_total(size);
    }
    pub(crate) fn set_stable_power_state(&self, _on: BOOL) -> Result<()> {
        Ok(())
    }
    pub(crate) fn make_resident(&self, _n: u32, _o: *const Option<ID3D12Pageable>) -> Result<()> {
        Ok(())
    }
    pub(crate) fn evict(&self, _n: u32, _o: *const Option<ID3D12Pageable>) -> Result<()> {
        Ok(())
    }
    pub(crate) fn get_adapter_luid(&self) -> LUID {
        // SAFETY: plain COM call on our adapter.
        unsafe { self.adapter.GetDesc() }
            .map(|d| d.AdapterLuid)
            .unwrap_or_default()
    }
}

/// Bytes a resource occupies (allocation info; textures as their footprints, 64 KiB pages).
/// The bytes a resource takes (64 KiB aligned), or u64::MAX for an invalid description (what
/// GetResourceAllocationInfo reports for one).
fn resource_bytes(d: &D3D12_RESOURCE_DESC) -> u64 {
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        if d.Width == 0 || d.Width > MAX_BUFFER {
            return u64::MAX;
        }
        return d.Width.next_multiple_of(64 << 10);
    }
    let mut dd = *d;
    if dd.MipLevels == 0 {
        dd.MipLevels = full_mips(&dd);
    }
    let shape = tex_shape(&dd);
    let n = shape.subresources();
    let samples = u64::from(d.SampleDesc.Count.clamp(1, 32));
    // Metal lays textures out with some padding (measured: up to 2 % over the linear
    // footprint for large single-level targets, heaps.rs metal_heap_sizes_vs_d3d12_
    // allocations): a placed texture must fit what this reports (its heap reservation).
    shape
        .footprints(0, n, 0)
        .and_then(|(_, s)| s.checked_mul(samples))
        .and_then(|s| s.checked_add(s / 32 + (64 << 10)))
        .and_then(|s| s.checked_next_multiple_of(64 << 10))
        .unwrap_or(u64::MAX)
}

/// The bytes GetResourceAllocationInfo reports for `d` and a placed `d` reserves in its heap:
/// with `spec` (VMMATE_D3D12_NYI2) a small texture granted 4 KiB placement takes its 4 KiB-page
/// footprint (`ue1::small_bytes`), everything else [`resource_bytes`]. One function for both,
/// so a texture placed where the answer said fits the heap check.
pub(crate) fn placement_bytes(d: &D3D12_RESOURCE_DESC, spec: bool) -> u64 {
    if spec && super::ue1::placement_alignment(d) == Some(super::ue1::SMALL_ALIGN) {
        super::ue1::small_bytes(d)
    } else {
        resource_bytes(d)
    }
}

fn check_feature(core: &Core, feature: D3D12_FEATURE, data: *mut c_void, size: u32) -> Result<()> {
    macro_rules! data {
        ($t:ty) => {{
            if data.is_null() || size as usize != size_of::<$t>() {
                return Err(E_INVALIDARG.into());
            }
            // SAFETY: the app passes a writable struct of exactly this size (checked).
            unsafe { &mut *data.cast::<$t>() }
        }};
    }
    // the mode- and host-dependent answers (VMMATE_D3D12_CAPS; vmmate_d3d12::caps contract)
    let caps = core.caps;
    match feature {
        D3D12_FEATURE_D3D12_OPTIONS => {
            let o = data!(D3D12_FEATURE_DATA_D3D12_OPTIONS);
            *o = D3D12_FEATURE_DATA_D3D12_OPTIONS {
                ResourceBindingTier: D3D12_RESOURCE_BINDING_TIER(caps.resource_binding_tier as i32),
                // Tier 2 (every D3D12 GPU since 2015 but Kepler-era ones): a default heap may
                // hold buffers and textures together (each placed resource then gets its own
                // storage, `PlacedHeap`). Tier 1 made D3D12MA refuse pools of both kinds
                // itself: Wicked Engine's UMA pool, its "Errors found" banner (d3d12.md 12.25)
                ResourceHeapTier: D3D12_RESOURCE_HEAP_TIER_2,
                MaxGPUVirtualAddressBitsPerResource: 40,
                MinPrecisionSupport: D3D12_SHADER_MIN_PRECISION_SUPPORT_NONE,
                // Metal read-write textures load every FL 12_0 typed-UAV format on Apple GPUs
                // (design 12.3 step 4); Godot's D3D12 driver requires it
                TypedUAVLoadAdditionalFormats: TRUE,
                // VMMATE_D3D12_RASTER=1 under next (caps contract, d3d12-raster.md)
                ROVsSupported: caps.rovs.into(),
                PSSpecifiedStencilRefSupported: caps.ps_stencil_ref.into(),
                VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation: caps
                    .vp_rt_index
                    .into(),
                // reserved textures (VMMATE_D3D12_TILED=1 and a GPU process that maps them)
                TiledResourcesTier: super::tiled::tier(core),
                ..Default::default()
            };
        }
        D3D12_FEATURE_ARCHITECTURE => {
            let a = data!(D3D12_FEATURE_DATA_ARCHITECTURE);
            a.TileBasedRenderer = TRUE;
            a.UMA = TRUE;
            a.CacheCoherentUMA = TRUE;
        }
        D3D12_FEATURE_FEATURE_LEVELS => {
            let f = data!(D3D12_FEATURE_DATA_FEATURE_LEVELS);
            if f.NumFeatureLevels == 0 || f.pFeatureLevelsRequested.is_null() {
                return Err(E_INVALIDARG.into());
            }
            // SAFETY: `NumFeatureLevels` levels per the API.
            let req = unsafe {
                std::slice::from_raw_parts(f.pFeatureLevelsRequested, f.NumFeatureLevels as usize)
            };
            f.MaxSupportedFeatureLevel = req
                .iter()
                .copied()
                .filter(|l| l.0 <= D3D_FEATURE_LEVEL_12_0.0)
                .max_by_key(|l| l.0)
                .ok_or(Error::from(DXGI_ERROR_UNSUPPORTED))?;
        }
        D3D12_FEATURE_FORMAT_SUPPORT => {
            let f = data!(D3D12_FEATURE_DATA_FORMAT_SUPPORT);
            // SAFETY: plain COM call on our device.
            let s = unsafe { core.d11.CheckFormatSupport(f.Format) }.unwrap_or(0);
            f.Support1 = D3D12_FORMAT_SUPPORT1(s as i32);
            f.Support2 =
                D3D12_FORMAT_SUPPORT2(crate::format::format_support2(f.Format.0 as u32) as i32);
            if super::tiled::format_tiles(core, f.Format) {
                f.Support2 |= D3D12_FORMAT_SUPPORT2_TILED;
            }
            if s == 0 {
                return Err(E_FAIL.into());
            }
        }
        D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS => {
            let m = data!(D3D12_FEATURE_DATA_MULTISAMPLE_QUALITY_LEVELS);
            // SAFETY: plain COM call on our device.
            m.NumQualityLevels = unsafe {
                core.d11
                    .CheckMultisampleQualityLevels(m.Format, m.SampleCount)
            }
            .unwrap_or(0);
            // reserved textures are never multisampled (`tiled`)
            if m.Flags.0 & D3D12_MULTISAMPLE_QUALITY_LEVELS_FLAG_TILED_RESOURCE.0 != 0 {
                m.NumQualityLevels = 0;
            }
        }
        D3D12_FEATURE_FORMAT_INFO => {
            let f = data!(D3D12_FEATURE_DATA_FORMAT_INFO);
            f.PlaneCount = if caps.format_planes {
                // Windows' format table; an unknown format is E_INVALIDARG (eng review C3)
                vmmate_d3d12::caps::plane_count(f.Format.0 as u32)
                    .ok_or(Error::from(E_INVALIDARG))? as u8
            } else {
                1
            };
        }
        D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT => {
            let g = data!(D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT);
            g.MaxGPUVirtualAddressBitsPerResource = 40;
            g.MaxGPUVirtualAddressBitsPerProcess = 40;
        }
        D3D12_FEATURE_SHADER_MODEL => {
            let s = data!(D3D12_FEATURE_DATA_SHADER_MODEL);
            // DXIL through vmmate-dxil; 6.6 (dynamic resources on heap records, wave ops,
            // pack / unpack) only under VMMATE_D3D12_CAPS=next with a GPU hello (caps contract)
            let top = D3D_SHADER_MODEL(caps.highest_shader_model as i32);
            if s.HighestShaderModel.0 > top.0 {
                s.HighestShaderModel = top;
            }
        }
        D3D12_FEATURE_ROOT_SIGNATURE => {
            let r = data!(D3D12_FEATURE_DATA_ROOT_SIGNATURE);
            if r.HighestVersion.0 > D3D_ROOT_SIGNATURE_VERSION_1_1.0 {
                r.HighestVersion = D3D_ROOT_SIGNATURE_VERSION_1_1;
            }
        }
        // What the replay on the D3D11 executor runs, and nothing more (design 12.3): no wave
        // intrinsics yet (step 5; Apple GPUs run 32-lane SIMD groups), no 16-bit or 64-bit
        // shader ops, view instancing, variable-rate shading, mesh shaders, sampler feedback,
        // enhanced barriers, GPU upload heaps or tight alignment (depth bounds, ROVs, PS stencil
        // ref and the VS array index: the caps contract under VMMATE_D3D12_RASTER=1).
        D3D12_FEATURE_D3D12_OPTIONS1 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS1) = D3D12_FEATURE_DATA_D3D12_OPTIONS1 {
                WaveOps: caps.wave_ops.into(),
                WaveLaneCountMin: 32,
                WaveLaneCountMax: 32,
                TotalLaneCount: 32,
                ExpandedComputeResourceStates: TRUE,
                Int64ShaderOps: caps.int64_shader_ops.into(),
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS2 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS2) = D3D12_FEATURE_DATA_D3D12_OPTIONS2 {
                DepthBoundsTestSupported: caps.depth_bounds.into(),
                ProgrammableSamplePositionsTier:
                    D3D12_PROGRAMMABLE_SAMPLE_POSITIONS_TIER_NOT_SUPPORTED,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS3 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS3) = D3D12_FEATURE_DATA_D3D12_OPTIONS3 {
                CopyQueueTimestampQueriesSupported: FALSE,
                CastingFullyTypedFormatSupported: FALSE,
                WriteBufferImmediateSupportFlags: D3D12_COMMAND_LIST_SUPPORT_FLAGS(0),
                ViewInstancingTier: D3D12_VIEW_INSTANCING_TIER_NOT_SUPPORTED,
                BarycentricsSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS4 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS4) = D3D12_FEATURE_DATA_D3D12_OPTIONS4 {
                MSAA64KBAlignedTextureSupported: FALSE,
                SharedResourceCompatibilityTier: D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_0,
                Native16BitShaderOpsSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS6 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS6) = D3D12_FEATURE_DATA_D3D12_OPTIONS6 {
                AdditionalShadingRatesSupported: FALSE,
                PerPrimitiveShadingRateSupportedWithViewportIndexing: FALSE,
                VariableShadingRateTier: D3D12_VARIABLE_SHADING_RATE_TIER_NOT_SUPPORTED,
                ShadingRateImageTileSize: 0,
                BackgroundProcessingSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS7 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS7) = D3D12_FEATURE_DATA_D3D12_OPTIONS7 {
                // tier 1 only under VMMATE_D3D12_CAPS=next, VMMATE_D3D12_MESH=1 and an Apple7+
                // GPU (caps contract row "OPTIONS7.MeshShaderTier 1")
                MeshShaderTier: if caps.mesh_shader_tier >= 1 {
                    D3D12_MESH_SHADER_TIER_1
                } else {
                    D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                },
                SamplerFeedbackTier: D3D12_SAMPLER_FEEDBACK_TIER_NOT_SUPPORTED,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS12 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS12) = D3D12_FEATURE_DATA_D3D12_OPTIONS12 {
                MSPrimitivesPipelineStatisticIncludesCulledPrimitives: D3D12_TRI_STATE_FALSE,
                EnhancedBarriersSupported: FALSE,
                RelaxedFormatCastingSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS16 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS16) = D3D12_FEATURE_DATA_D3D12_OPTIONS16 {
                DynamicDepthBiasSupported: FALSE,
                GPUUploadHeapSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS19 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS19) = D3D12_FEATURE_DATA_D3D12_OPTIONS19 {
                MismatchingOutputDimensionsSupported: FALSE,
                // bit n: 2^n samples with no render targets bound (1 sample)
                SupportedSampleCountsWithNoOutputs: 1,
                PointSamplingAddressesNeverRoundUp: FALSE,
                RasterizerDesc2Supported: FALSE,
                NarrowQuadrilateralLinesSupported: FALSE,
                AnisoFilterWithPointMipSupported: FALSE,
                MaxSamplerDescriptorHeapSize: 2048,
                MaxSamplerDescriptorHeapSizeWithStaticSamplers: 2048,
                MaxViewDescriptorHeapSize: 1_000_000,
                ComputeOnlyCustomHeapSupported: FALSE,
            };
        }
        // The later option sets: answered (2026-11-02 review: E_INVALIDARG made engines
        // that probe them give up or assume defaults). Every capability we do not run is
        // reported absent: no raytracing, render passes emulated (tier 0), no mesh shaders,
        // no 64-bit atomics, no wave MMA, no work graphs.
        D3D12_FEATURE_D3D12_OPTIONS5 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS5) = D3D12_FEATURE_DATA_D3D12_OPTIONS5 {
                SRVOnlyTiledResourceTier3: FALSE,
                RenderPassesTier: D3D12_RENDER_PASS_TIER_0,
                RaytracingTier: D3D12_RAYTRACING_TIER_NOT_SUPPORTED,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS8 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS8) = D3D12_FEATURE_DATA_D3D12_OPTIONS8 {
                UnalignedBlockTexturesSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS9 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS9) = D3D12_FEATURE_DATA_D3D12_OPTIONS9 {
                MeshShaderPipelineStatsSupported: FALSE,
                MeshShaderSupportsFullRangeRenderTargetArrayIndex: FALSE,
                AtomicInt64OnTypedResourceSupported: caps.atomic64.into(),
                AtomicInt64OnGroupSharedSupported: FALSE,
                DerivativesInMeshAndAmplificationShadersSupported: FALSE,
                WaveMMATier: D3D12_WAVE_MMA_TIER_NOT_SUPPORTED,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS10 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS10) = D3D12_FEATURE_DATA_D3D12_OPTIONS10 {
                VariableRateShadingSumCombinerSupported: FALSE,
                MeshShaderPerPrimitiveShadingRateSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS11 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS11) = D3D12_FEATURE_DATA_D3D12_OPTIONS11 {
                AtomicInt64OnDescriptorHeapResourceSupported: caps.atomic64.into(),
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS13 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS13) = D3D12_FEATURE_DATA_D3D12_OPTIONS13 {
                UnrestrictedBufferTextureCopyPitchSupported: FALSE,
                UnrestrictedVertexElementAlignmentSupported: FALSE,
                InvertedViewportHeightFlipsYSupported: FALSE,
                InvertedViewportDepthFlipsZSupported: FALSE,
                TextureCopyBetweenDimensionsSupported: FALSE,
                AlphaBlendFactorSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS14 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS14) = D3D12_FEATURE_DATA_D3D12_OPTIONS14 {
                AdvancedTextureOpsSupported: FALSE,
                WriteableMSAATexturesSupported: FALSE,
                IndependentFrontAndBackStencilRefMaskSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS15 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS15) = D3D12_FEATURE_DATA_D3D12_OPTIONS15 {
                TriangleFanSupported: FALSE,
                DynamicIndexBufferStripCutSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS17 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS17) = D3D12_FEATURE_DATA_D3D12_OPTIONS17 {
                NonNormalizedCoordinateSamplersSupported: FALSE,
                ManualWriteTrackingResourceSupported: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS18 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS18) = D3D12_FEATURE_DATA_D3D12_OPTIONS18 {
                RenderPassesValid: FALSE,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS20 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS20) = D3D12_FEATURE_DATA_D3D12_OPTIONS20 {
                ComputeOnlyWriteWatchSupported: FALSE,
                RecreateAtTier: D3D12_RECREATE_AT_TIER_NOT_SUPPORTED,
            };
        }
        D3D12_FEATURE_D3D12_OPTIONS21 => {
            *data!(D3D12_FEATURE_DATA_D3D12_OPTIONS21) = D3D12_FEATURE_DATA_D3D12_OPTIONS21 {
                WorkGraphsTier: D3D12_WORK_GRAPHS_TIER_NOT_SUPPORTED,
                // ExecuteIndirect runs (indirect.rs); the 1.1 tier's state changes do not
                ExecuteIndirectTier: D3D12_EXECUTE_INDIRECT_TIER_1_0,
                SampleCmpGradientAndBiasSupported: FALSE,
                ExtendedCommandInfoSupported: FALSE,
            };
        }
        D3D12_FEATURE_ARCHITECTURE1 => {
            // NodeIndex is the app's input (one node)
            let a = data!(D3D12_FEATURE_DATA_ARCHITECTURE1);
            if a.NodeIndex != 0 {
                return Err(E_INVALIDARG.into());
            }
            a.TileBasedRenderer = TRUE;
            a.UMA = TRUE;
            a.CacheCoherentUMA = TRUE;
            a.IsolatedMMU = TRUE;
        }
        D3D12_FEATURE_SHADER_CACHE => {
            // no ID3D12Device9 shader cache sessions or cached PSO blobs; pipeline libraries
            // with VMMATE_D3D12_PIPELINE_LIBRARY on (the default; pipelib.rs)
            data!(D3D12_FEATURE_DATA_SHADER_CACHE).SupportFlags = if pipeline_library_on() {
                D3D12_SHADER_CACHE_SUPPORT_LIBRARY
            } else {
                D3D12_SHADER_CACHE_SUPPORT_NONE
            };
        }
        D3D12_FEATURE_COMMAND_QUEUE_PRIORITY => {
            // one GPU queue: normal and high priority queues are accepted (both run on it)
            let q = data!(D3D12_FEATURE_DATA_COMMAND_QUEUE_PRIORITY);
            q.PriorityForTypeIsSupported = (q.Priority
                == D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0 as u32
                || q.Priority == D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0 as u32)
                .into();
        }
        D3D12_FEATURE_EXISTING_HEAPS => {
            // OpenExistingHeapFromAddress is not implemented
            data!(D3D12_FEATURE_DATA_EXISTING_HEAPS).Supported = FALSE;
        }
        D3D12_FEATURE_SERIALIZATION => {
            let z = data!(D3D12_FEATURE_DATA_SERIALIZATION);
            if z.NodeIndex != 0 {
                return Err(E_INVALIDARG.into());
            }
            z.HeapSerializationTier = D3D12_HEAP_SERIALIZATION_TIER_0;
        }
        D3D12_FEATURE_CROSS_NODE => {
            *data!(D3D12_FEATURE_DATA_CROSS_NODE) = D3D12_FEATURE_DATA_CROSS_NODE {
                SharingTier: D3D12_CROSS_NODE_SHARING_TIER_NOT_SUPPORTED,
                AtomicShaderInstructions: FALSE,
            };
        }
        D3D12_FEATURE_DISPLAYABLE => {
            *data!(D3D12_FEATURE_DATA_DISPLAYABLE) = D3D12_FEATURE_DATA_DISPLAYABLE {
                DisplayableTexture: FALSE,
                SharedResourceCompatibilityTier: D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_0,
            };
        }
        D3D12_FEATURE_PROTECTED_RESOURCE_SESSION_SUPPORT => {
            let p = data!(D3D12_FEATURE_DATA_PROTECTED_RESOURCE_SESSION_SUPPORT);
            if p.NodeIndex != 0 {
                return Err(E_INVALIDARG.into());
            }
            p.Support = D3D12_PROTECTED_RESOURCE_SESSION_SUPPORT_FLAG_NONE;
        }
        D3D12_FEATURE_PROTECTED_RESOURCE_SESSION_TYPE_COUNT => {
            let p = data!(D3D12_FEATURE_DATA_PROTECTED_RESOURCE_SESSION_TYPE_COUNT);
            if p.NodeIndex != 0 {
                return Err(E_INVALIDARG.into());
            }
            p.Count = 0;
        }
        D3D12_FEATURE_PROTECTED_RESOURCE_SESSION_TYPES => {
            // { NodeIndex, Count, pTypes }: Count must be what TYPE_COUNT answered (0), so
            // nothing is written through pTypes
            let p = data!(D3D12_FEATURE_DATA_PROTECTED_RESOURCE_SESSION_TYPES);
            if p.NodeIndex != 0 || p.Count != 0 {
                return Err(E_INVALIDARG.into());
            }
        }
        D3D12_FEATURE_PREDICATION => {
            // (an Agility SDK capability bit, reported absent; SetPredication on direct
            // lists works either way, list.rs)
            data!(D3D12_FEATURE_DATA_PREDICATION).Supported = FALSE;
        }
        D3D12_FEATURE_HARDWARE_COPY => {
            data!(D3D12_FEATURE_DATA_HARDWARE_COPY).Supported = FALSE;
        }
        // D3D12_FEATURE_TIGHT_ALIGNMENT (Agility SDK 1.716; not in windows-rs 0.62):
        // D3D12_FEATURE_DATA_TIGHT_ALIGNMENT { SupportTier }, 0 = not supported
        D3D12_FEATURE(54) => {
            *data!(u32) = 0;
        }
        // D3D12_FEATURE_D3D12_OPTIONS22 (Agility SDK; not in windows-rs 0.62):
        // { BOOL ShaderExecutionReorderingActuallyReorders; BOOL CreateByteOffsetViewsSupported;
        //   UINT Max1DDispatchSize; UINT Max1DDispatchMeshSize } (16 bytes). No SER, no
        // byte-offset views; a 1D dispatch is bounded by the per-dimension group limit; a 1D
        // mesh dispatch likewise with mesh shaders (OPTIONS7 MeshShaderTier), else 0.
        D3D12_FEATURE(65) => {
            let mesh = if caps.mesh_shader_tier >= 1 {
                vmmate_d3d12::mesh::MAX_GROUPS_PER_DIM
            } else {
                0
            };
            *data!([u32; 4]) = [
                0,
                0,
                D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION,
                mesh,
            ];
        }
        other => {
            once12(&format!("CheckFeatureSupport({}) not supported", other.0));
            return Err(E_INVALIDARG.into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- descriptors

/// One descriptor. Views hold their resource (D3D11 views keep it alive), as D3D12
/// descriptors do not, but nothing reads a descriptor of a released resource either.
#[derive(Clone, Default)]
pub(crate) enum Desc {
    #[default]
    Empty,
    Cbv {
        va: u64,
        size: u32,
    },
    Srv(ID3D11ShaderResourceView),
    Uav(ID3D11UnorderedAccessView),
    Rtv(ID3D11RenderTargetView),
    Dsv(ID3D11DepthStencilView),
    Sampler(ID3D11SamplerState),
}

pub(crate) struct HeapInner {
    pub(crate) desc: D3D12_DESCRIPTOR_HEAP_DESC,
    /// First CPU (and GPU) handle.
    pub(crate) base: usize,
    pub(crate) slots: Mutex<Vec<Desc>>,
    /// A shader-visible CBV/SRV/UAV heap, or a sampler heap the executor takes (<= 2048).
    pub(crate) mirrorable: bool,
    /// The executor's copy (protocol 1.19), once a heap range read a table in this heap.
    pub(crate) gpu: Mutex<Option<GpuHeap>>,
    /// Its executor id (0: not mirrored), read without the lock by every descriptor write.
    pub(crate) gpu_id: AtomicU32,
    /// Mirrored records that name an upload-heap buffer the executor does not read in place:
    /// record index -> [the buffer's D3D12 address, viewed offset, length]. A replay binding this heap copies those
    /// buffers to their GPU copies once per ExecuteCommandLists (`Replay::sync_heap`).
    pub(crate) cpu_recs: Mutex<HashMap<usize, [u64; 3]>>,
}

/// A shader-visible descriptor heap's executor mirror: every write into the heap is sent as
/// an `Ext::HeapWrite` in API order (`put_desc`), so shaders reading heap ranges see what the
/// app wrote.
pub(crate) struct GpuHeap {
    pub(crate) gpu: Gpu,
    pub(crate) id: u32,
}

impl Drop for HeapInner {
    fn drop(&mut self) {
        if let Some(g) = self.gpu.get_mut().ok().and_then(|g| g.as_ref()) {
            let _ = rec(&g.gpu, |r| r.destroy_descriptor_heap(g.id));
        }
    }
}

impl HeapInner {
    /// The executor's copy of this heap (id, sampler heap), made on first use: the heap is
    /// created there and every descriptor written so far is sent (runs of non-empty ones);
    /// from then on `put_desc` mirrors each write. None: not mirrorable, or an older executor.
    /// The id is published under the slots lock, so a concurrent write is either in the
    /// snapshot or mirrored by its writer (or both: the same value twice).
    pub(crate) fn mirror(&self, core: &Core) -> Option<(u32, bool)> {
        let samplers = self.desc.Type == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER;
        let id = self.gpu_id.load(Ordering::Acquire);
        if id != 0 {
            return Some((id, samplers));
        }
        if !self.mirrorable {
            return None;
        }
        let mut g = self.gpu.lock().ok()?;
        if let Some(h) = g.as_ref() {
            return Some((h.id, samplers));
        }
        let n = u32::try_from(self.len()).ok()?;
        let id = rec(&core.gpu, |r| r.descriptor_heap(n, samplers)).filter(|id| *id != 0)?;
        *g = Some(GpuHeap {
            gpu: core.gpu.clone(),
            id,
        });
        // The snapshot is sent while the slots lock is held: a write after it (which takes
        // the lock) is mirrored by its writer after the snapshot in the stream, never before.
        let s = self.slots.lock().ok()?;
        self.gpu_id.store(id, Ordering::Release);
        drop(g);
        let mut k = 0;
        while k < s.len() {
            if matches!(s[k], Desc::Empty) {
                k += 1;
                continue;
            }
            let start = k;
            while k < s.len() && !matches!(s[k], Desc::Empty) {
                k += 1;
            }
            let words = super::heap_records(core, self, start, &s[start..k]);
            let first = u32::try_from(start).ok()?;
            let _ = rec(&core.gpu, |r| r.heap_write(id, first, &words));
        }
        drop(s);
        Some((id, samplers))
    }
}

// SAFETY: the D3D11 views inside are our free-threaded objects; access goes through the lock.
unsafe impl Send for HeapInner {}
// SAFETY: as above.
unsafe impl Sync for HeapInner {}

impl HeapInner {
    pub(crate) fn len(&self) -> usize {
        self.desc.NumDescriptors as usize
    }
}

#[implement(ID3D12DescriptorHeap)]
pub(crate) struct D12DescHeap {
    device: ID3D12Device,
    pub(crate) inner: Arc<HeapInner>,
    private: Private,
}

impl Drop for D12DescHeap {
    fn drop(&mut self) {
        unregister_heap(self.inner.base);
    }
}

impl D12DescHeap_Impl {
    pub(crate) fn get_desc(&self) -> D3D12_DESCRIPTOR_HEAP_DESC {
        self.inner.desc
    }
    pub(crate) fn get_cpu_descriptor_handle_for_heap_start(&self) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.inner.base,
        }
    }
    pub(crate) fn get_gpu_descriptor_handle_for_heap_start(&self) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        let visible = self.inner.desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0;
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: if visible { self.inner.base as u64 } else { 0 },
        }
    }
}

fn sampler11(d: &D3D12_SAMPLER_DESC) -> D3D11_SAMPLER_DESC {
    D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER(d.Filter.0),
        AddressU: D3D11_TEXTURE_ADDRESS_MODE(d.AddressU.0),
        AddressV: D3D11_TEXTURE_ADDRESS_MODE(d.AddressV.0),
        AddressW: D3D11_TEXTURE_ADDRESS_MODE(d.AddressW.0),
        MipLODBias: d.MipLODBias,
        MaxAnisotropy: d.MaxAnisotropy,
        ComparisonFunc: D3D11_COMPARISON_FUNC(d.ComparisonFunc.0),
        BorderColor: d.BorderColor,
        MinLOD: d.MinLOD,
        MaxLOD: d.MaxLOD,
    }
}

fn sampler_state(core: &Core, d: &D3D11_SAMPLER_DESC) -> Option<ID3D11SamplerState> {
    let mut s = None;
    // SAFETY: valid description and out pointer.
    unsafe { core.d11.CreateSamplerState(d, Some(&mut s)) }.ok()?;
    s
}

// ---------------------------------------------------------------- heaps

/// The largest CPU-visible heap (the largest buffer, which is what goes into one).
const MAX_CPU_HEAP: u64 = MAX_BUFFER;

/// An `ID3D12Heap`: its description, and for upload/readback (CPU-visible custom) heaps the
/// memory the buffers placed in it share. Default heaps of one resource kind (resource heap
/// tier 1: buffers only, or textures only) are an executor heap (protocol 1.12 `CreateHeap`)
/// the resources are placed in, aliasing as on Windows; a default heap allowing both kinds
/// (or a consumer before 1.12) holds no memory: each placed resource gets its own.
pub(crate) struct PlacedHeap {
    pub(crate) desc: D3D12_HEAP_DESC,
    pub(crate) cpu: Option<Arc<HeapMem>>,
    /// (recorder, executor heap id, holds textures) of an aliasing default heap.
    gpu: Option<(Gpu, u32, bool)>,
    /// (recorder, executor tile pool id) once a tile mapping named this heap and the executor
    /// took it (`Ext::TilePool`, reserved textures: `tiled`); a refusal is not kept.
    pub(crate) tile_pool: Mutex<Option<(Gpu, u32)>>,
}

impl PlacedHeap {
    /// The executor heap of a texture heap (`Ext::CreateHeap`; 0: none), which its tile pool
    /// may share (`Ext::TilePool::heap`).
    pub(crate) fn texture_heap_id(&self) -> u32 {
        self.gpu.as_ref().filter(|g| g.2).map_or(0, |g| g.1)
    }
}

impl Drop for PlacedHeap {
    fn drop(&mut self) {
        // after every resource placed in it (each holds the heap)
        if let Some((g, id, _)) = &self.gpu {
            rec(g, |r| r.destroy(*id));
        }
        if let Some((g, id)) = self.tile_pool.get_mut().ok().and_then(|p| p.take()) {
            rec(&g, |r| r.destroy(id));
        }
        heap_release(self.desc.SizeInBytes);
    }
}

/// Live `ID3D12Heap`s of the process: at most [`MAX_LIVE_HEAPS`] heaps of
/// [`MAX_LIVE_HEAP_BYTES`] in all; CreateHeap past either returns E_OUTOFMEMORY (a runaway
/// app cannot make the executor or this process allocate heaps without bound; the
/// executor caps its Metal heaps per stream too, vmmate-gpu `HeapBudget`).
pub(crate) const MAX_LIVE_HEAPS: u64 = 4096;
/// 16 GiB: the adapter's local (2 GiB) and non-local (8 GiB) budgets with room to spare.
pub(crate) const MAX_LIVE_HEAP_BYTES: u64 = 16 << 30;
static LIVE_HEAPS: Mutex<(u64, u64)> = Mutex::new((0, 0));

fn heap_reserve(bytes: u64) -> Result<()> {
    let mut l = LIVE_HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    let total = l.1.saturating_add(bytes);
    if l.0 >= MAX_LIVE_HEAPS || total > MAX_LIVE_HEAP_BYTES {
        return Err(E_OUTOFMEMORY.into());
    }
    *l = (l.0 + 1, total);
    Ok(())
}

fn heap_release(bytes: u64) {
    let mut l = LIVE_HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    *l = (l.0.saturating_sub(1), l.1.saturating_sub(bytes));
}

/// Bytes of a resource with storage of its own inside a heap (no heap count): E_OUTOFMEMORY
/// past [`MAX_LIVE_HEAP_BYTES`].
fn heap_reserve_bytes(bytes: u64) -> Result<()> {
    let mut l = LIVE_HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    let total = l.1.saturating_add(bytes);
    if total > MAX_LIVE_HEAP_BYTES {
        return Err(E_OUTOFMEMORY.into());
    }
    l.1 = total;
    Ok(())
}

fn heap_release_bytes(bytes: u64) {
    let mut l = LIVE_HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    l.1 = l.1.saturating_sub(bytes);
}

/// Bytes counted in the live heap budget now (tests).
#[cfg(test)]
pub(crate) fn live_heap_bytes() -> u64 {
    LIVE_HEAPS.lock().unwrap_or_else(|e| e.into_inner()).1
}

/// The one resource kind a default heap's flags allow (tier 1): Some(true) textures (render
/// target/depth or not), Some(false) buffers, None both kinds.
fn heap_kind(flags: D3D12_HEAP_FLAGS) -> Option<bool> {
    let f = flags.0;
    let deny_buffers = f & D3D12_HEAP_FLAG_DENY_BUFFERS.0 != 0;
    let deny_rt_ds = f & D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES.0 != 0;
    let deny_other = f & D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES.0 != 0;
    match (deny_buffers, deny_rt_ds && deny_other) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

/// Whether heap properties describe CPU-visible memory.
fn cpu_visible(p: &D3D12_HEAP_PROPERTIES) -> bool {
    matches!(p.Type, D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK)
        || (p.Type == D3D12_HEAP_TYPE_CUSTOM
            && p.CPUPageProperty != D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE)
}

impl PlacedHeap {
    pub(crate) fn new(core: &Core, mut desc: D3D12_HEAP_DESC) -> Result<Self> {
        if desc.SizeInBytes == 0 {
            return Err(E_INVALIDARG.into());
        }
        if desc.Alignment == 0 {
            desc.Alignment = 64 << 10;
        }
        // 64 KiB or 4 MiB (MSAA), as D3D12 validates
        if desc.Alignment != 64 << 10 && desc.Alignment != 4 << 20 {
            return Err(E_INVALIDARG.into());
        }
        let mut gpu = None;
        let cpu = if cpu_visible(&desc.Properties) {
            if desc.SizeInBytes > MAX_CPU_HEAP {
                return Err(E_OUTOFMEMORY.into());
            }
            heap_reserve(desc.SizeInBytes)?;
            // whole 16 KiB pages: the executor can wrap them in place (`BufferMemory`)
            let len = (desc.SizeInBytes as usize).next_multiple_of(BUFFER_MEMORY_ALIGN);
            let Some(m) = virtual_alloc(len) else {
                heap_release(desc.SizeInBytes);
                return Err(E_OUTOFMEMORY.into());
            };
            Some(Arc::new(HeapMem::new(m)))
        } else {
            heap_reserve(desc.SizeInBytes)?;
            if let Some(textures) = heap_kind(desc.Flags) {
                let id = rec(&core.gpu, |r| r.create_heap(desc.SizeInBytes, textures)).unwrap_or(0);
                if id != 0 {
                    gpu = Some((core.gpu.clone(), id, textures));
                }
            }
            None
        };
        Ok(PlacedHeap {
            desc,
            cpu,
            gpu,
            tile_pool: Mutex::new(None),
        })
    }

    /// A CPU-visible heap over `desc.SizeInBytes` bytes of app memory at `ptr`
    /// (OpenExistingHeapFromAddress): the app keeps the memory until the heap is released.
    pub(crate) fn external(desc: D3D12_HEAP_DESC, ptr: *mut u8) -> Result<Self> {
        if desc.SizeInBytes == 0
            || desc.SizeInBytes > MAX_CPU_HEAP
            || !cpu_visible(&desc.Properties)
        {
            return Err(E_INVALIDARG.into());
        }
        heap_reserve(desc.SizeInBytes)?;
        Ok(PlacedHeap {
            desc,
            cpu: Some(Arc::new(HeapMem::external(ptr, desc.SizeInBytes as usize))),
            gpu: None,
            tile_pool: Mutex::new(None),
        })
    }
}

#[implement(ID3D12Heap)]
pub(crate) struct D12Heap {
    device: ID3D12Device,
    pub(crate) inner: Arc<PlacedHeap>,
    private: Private,
}

impl D12Heap_Impl {
    pub(crate) fn get_desc(&self) -> D3D12_HEAP_DESC {
        self.inner.desc
    }
}

// ---------------------------------------------------------------- resources

/// CPU memory of an upload or readback heap (a committed buffer's own, or an `ID3D12Heap`'s
/// that placed buffers share). Once the executor reads it in place (`BufferMemory`, see
/// [`ResInner::gpu_buffer`]) it is freed only after the GPU work recorded by then completed.
pub(crate) struct HeapMem {
    map: Option<Mapping>,
    ptr: *mut u8,
    len: usize,
    /// The recorder that was handed this memory (set at the first in-place buffer).
    shared: Mutex<Option<Gpu>>,
}

impl HeapMem {
    pub(crate) fn new(m: Mapping) -> Self {
        HeapMem {
            ptr: m.as_ptr(),
            len: m.len(),
            map: Some(m),
            shared: Mutex::new(None),
        }
    }
    /// App memory this heap does not own (OpenExistingHeapFromAddress): never freed or
    /// retired here, and never handed to the executor to read in place, since the app may free
    /// it once the heap is gone.
    pub(crate) fn external(ptr: *mut u8, len: usize) -> Self {
        HeapMem {
            map: None,
            ptr,
            len,
            shared: Mutex::new(None),
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.len
    }
    /// Whether this memory is ours (not the app's, `external`).
    fn owned(&self) -> bool {
        self.map.is_some()
    }
}

impl Drop for HeapMem {
    fn drop(&mut self) {
        let gpu = self.shared.get_mut().ok().and_then(Option::take);
        if let (Some(gpu), Some(m)) = (gpu, self.map.take()) {
            // the executor may still read it: retired behind the work recorded so far
            // (a poisoned recorder: leaked rather than freed under the GPU)
            let mut m = Some(m);
            let _ = rec(&gpu, |r| {
                if let Some(m) = m.take() {
                    r.retire_memory(m);
                }
            });
            if let Some(m) = m {
                std::mem::forget(m);
            }
        }
    }
}

// SAFETY: plain memory the app reads and writes through its mapping; our reads (uploads) and
// writes (readbacks) happen on the queue, ordered by the app's fences as on Windows.
unsafe impl Sync for HeapMem {}
// SAFETY: as above (the mapping is freed once, by its last owner).
unsafe impl Send for HeapMem {}

/// CPU memory of an upload or readback buffer: `len` bytes at `off` of a heap's memory (the
/// app's persistent mapping). Placed buffers of one heap alias it, as on Windows.
pub(crate) struct CpuMem {
    mem: Arc<HeapMem>,
    off: usize,
    len: usize,
}

impl CpuMem {
    /// `len` bytes at `off` of `mem`, or None when they are not inside it.
    pub(crate) fn new(mem: Arc<HeapMem>, off: usize, len: usize) -> Option<Self> {
        (off.checked_add(len)? <= mem.len()).then_some(CpuMem { mem, off, len })
    }
    pub(crate) fn ptr(&self) -> *mut u8 {
        // SAFETY: `off` is inside the mapping (checked at creation).
        unsafe { self.mem.ptr.add(self.off) }
    }
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

pub(crate) struct ResInner {
    /// The heap a placed resource lives in (kept until the resource goes, as on Windows).
    _placed_in: Option<Arc<PlacedHeap>>,
    pub(crate) desc: D3D12_RESOURCE_DESC,
    pub(crate) heap: D3D12_HEAP_PROPERTIES,
    /// Buffers: their GPU virtual address range's base (0 for textures).
    pub(crate) va: u64,
    /// Upload and readback buffers.
    pub(crate) cpu: Option<CpuMem>,
    /// The D3D11 resource: textures and default-heap buffers at creation, upload buffers on
    /// first GPU use (`gpu_buffer`).
    pub(crate) d11: Mutex<Option<ID3D11Resource>>,
    /// Raw views root SRVs and UAVs bound at an offset of this buffer (a few per buffer:
    /// engines rotate dynamic buffers through a handful of offsets).
    pub(crate) root_views: Mutex<Vec<(u64, RootViewD11)>>,
    /// Upload and readback buffers whose GPU buffer is their CPU memory itself (protocol 1.4
    /// `BufferMemory`): the app's writes need no copy, GPU writes land in the mapping.
    pub(crate) in_place: AtomicBool,
    /// The executor buffer its virtual address range was registered for
    /// (`Core::register_root_vas`; 0: none), unregistered when this resource drops.
    pub(crate) va_id: AtomicU32,
    /// Bytes this resource reserved in the live heap budget itself (a texture placed in a
    /// CPU-visible custom heap: its own GPU texture), released on drop.
    own_bytes: u64,
    core: std::sync::Weak<Core>,
    /// A reserved texture's tiling and tile mappings (CreateReservedResource, `tiled`).
    pub(crate) reserved: Option<super::tiled::Reserved>,
}

#[derive(Clone)]
pub(crate) enum RootViewD11 {
    Srv(ID3D11ShaderResourceView),
    Uav(ID3D11UnorderedAccessView),
}

/// Root views one buffer keeps at most (the oldest go first).
const MAX_ROOT_VIEWS: usize = 16;

// SAFETY: as `Core` (our own free-threaded D3D11 objects, behind a lock).
unsafe impl Send for ResInner {}
// SAFETY: as above.
unsafe impl Sync for ResInner {}

impl Drop for ResInner {
    fn drop(&mut self) {
        // the address range first: a descriptor may keep the D3D11 buffer (and so the executor's
        // buffer) alive past this resource
        let va_id = *self.va_id.get_mut();
        if va_id != 0
            && let Some(c) = self.core.upgrade()
        {
            rec(&c.gpu, |g| g.buffer_va(va_id, self.va, 0));
        }
        // the D3D11 resource (its executor Destroy) before the CPU memory it may read in
        // place is retired
        if let Ok(d) = self.d11.get_mut() {
            if self.va != 0
                && let Some(r) = d.as_ref()
                && let Ok(buf) = r.cast_object_ref::<crate::com::Buffer>()
                && buf.id != 0
                && let Some(c) = self.core.upgrade()
                && c.runs12
            {
                let va = self.va;
                let id = buf.id;
                let gpu = c.gpu.clone();
                let unmap = move || {
                    let _ = rec(&gpu, |r| r.va12(va, 0, id, 0, 0));
                };
                match &c.qthread {
                    Some(q) => q.submit_if_started(Box::new(unmap)),
                    None => unmap(),
                }
            }
            drop(d.take());
        }
        if self.va != 0
            && let Some(c) = self.core.upgrade()
            && let Ok(mut m) = c.va.lock()
        {
            m.free(self.va);
            c.va_changes.fetch_add(1, Ordering::Release);
        }
        if self.own_bytes != 0 {
            heap_release_bytes(self.own_bytes);
        }
    }
}

/// D3D12 mesh and amplification shaders (`VMMATE_D3D12_MESH=1`, d3d12-mesh.md; default off:
/// refused at pipeline creation and MeshShaderTier NOT_SUPPORTED, as before).
pub(crate) fn mesh_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_MESH"))
}

/// Upload/readback buffers read in place by the executor (`VMMATE_D3D12_IN_PLACE=0`: copied
/// per use, as before).
pub(crate) fn in_place_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_IN_PLACE").is_ok_and(|v| v == "0"))
}

/// In-place upload buffer footprints copied into textures by the GPU (protocol 1.16;
/// `VMMATE_D3D12_GPU_UPLOAD=0`: copied on the CPU through UpdateSubresource, as before, A/B).
pub(crate) fn gpu_texture_uploads_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_GPU_UPLOAD").is_ok_and(|v| v == "0"))
}

/// The `BufferMemory` region of a buffer `width` bytes long in `m`: its first byte on a
/// 16 KiB page boundary, whole pages that cover the buffer and stay inside the heap's memory.
pub(crate) fn in_place_region(m: &CpuMem, width: u64) -> Option<(u64, u64)> {
    let addr = m.ptr() as u64;
    let len = width.checked_next_multiple_of(BUFFER_MEMORY_ALIGN as u64)?;
    let end = (m.off as u64).checked_add(len)?;
    (addr.is_multiple_of(BUFFER_MEMORY_ALIGN as u64) && len > 0 && end <= m.mem.len() as u64)
        .then_some((addr, len))
}

fn is_depth_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_D32_FLOAT
            | DXGI_FORMAT_D24_UNORM_S8_UINT
            | DXGI_FORMAT_D16_UNORM
            | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
    )
}

/// Where D3D12 subresource `sub` of a texture lives (WriteToSubresource /
/// ReadFromSubresource): the D3D11 subresource, the plane, its full box and format block.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SubPlace {
    /// The D3D11 texture's subresource (mip + layer x mips; planes share it).
    pub(crate) d11_sub: u32,
    /// 0, or 1 for a planar video format's chroma plane.
    pub(crate) plane: u32,
    pub(crate) planar: bool,
    /// The subresource's (plane's) full box.
    pub(crate) full: D3D11_BOX,
    /// The format's texels per block edge (1, 4 for block-compressed formats).
    pub(crate) block: u32,
    /// The format the rows are in (a planar format's plane format).
    pub(crate) format: DXGI_FORMAT,
    /// The mip level's size in texels (the D3D11 texture's, luma for planar formats).
    pub(crate) mip_size: (u32, u32, u32),
}

impl SubPlace {
    /// D3D12 subresource indexing: mip + layer x mips + plane x mips x layers. Refused:
    /// past the last subresource, and the depth-stencil formats (their D3D12 planes are not
    /// the D3D11 texel layout; D3D12 keeps depth-stencil textures out of CPU-visible heaps).
    pub(crate) fn of(d: &D3D12_RESOURCE_DESC, sub: u32) -> Option<Self> {
        if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER || is_depth_format(d.Format) {
            return None;
        }
        let three_d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        let mips = u32::from(d.MipLevels.max(1));
        let layers = if three_d {
            1
        } else {
            u32::from(d.DepthOrArraySize.max(1))
        };
        let planes = super::list::plane_count(d.Format);
        if planes > 1 && !crate::planar::is_planar(d.Format.0 as u32) {
            return None; // typeless depth-stencil families
        }
        let per_plane = mips.checked_mul(layers)?;
        if sub >= per_plane.checked_mul(planes)? {
            return None;
        }
        let (plane, d11_sub) = (sub / per_plane, sub % per_plane);
        let mip = (d11_sub % mips).min(31);
        let w = u32::try_from(d.Width).ok()?;
        let mip_size = (
            (w >> mip).max(1),
            (d.Height >> mip).max(1),
            if three_d {
                (u32::from(d.DepthOrArraySize) >> mip).max(1)
            } else {
                1
            },
        );
        let planar = crate::planar::planes(d.Format.0 as u32);
        let (pw, ph) = match planar {
            Some(_) => crate::planar::plane_size(plane, mip_size.0, mip_size.1),
            None => (mip_size.0, mip_size.1),
        };
        let format = match planar {
            Some(p) => DXGI_FORMAT(p.formats[plane as usize] as i32),
            None => d.Format,
        };
        Some(SubPlace {
            d11_sub,
            plane,
            planar: planar.is_some(),
            full: D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: pw,
                bottom: ph,
                back: mip_size.2,
            },
            block: format_info(format).1.max(1),
            format,
            mip_size,
        })
    }

    /// The app's box (null: the whole subresource) checked against the subresource: None
    /// for an empty box (nothing to do), E_INVALIDARG past its extent (block-compressed:
    /// rounded up to whole blocks). A 2D texture's box spans front 0..1.
    pub(crate) fn app_box(&self, b: Option<&D3D12_BOX>) -> Result<Option<D3D11_BOX>> {
        let Some(b) = b else {
            return Ok(Some(self.full));
        };
        let b = D3D11_BOX {
            left: b.left,
            top: b.top,
            front: b.front,
            right: b.right,
            bottom: b.bottom,
            back: b.back,
        };
        if b.left >= b.right || b.top >= b.bottom || b.front >= b.back {
            return Ok(None);
        }
        let ext = gc::Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: self.full.right,
            bottom: self.full.bottom,
            back: self.full.back,
        };
        if !box_within(&b, &ext, self.block, true) {
            return Err(E_INVALIDARG.into());
        }
        Ok(Some(b))
    }
}

/// A staging texture (CPU read) of one subresource's size and format, for ReadFromSubresource.
fn staging_of_sub(core: &Core, d: &D3D12_RESOURCE_DESC, s: &SubPlace) -> Result<ID3D11Resource> {
    let (w, h, dd) = s.mip_size;
    let read = D3D11_CPU_ACCESS_READ.0 as u32;
    let r: ID3D11Resource = match d.Dimension {
        D3D12_RESOURCE_DIMENSION_TEXTURE1D => {
            let t = D3D11_TEXTURE1D_DESC {
                Width: w,
                MipLevels: 1,
                ArraySize: 1,
                Format: d.Format,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: read,
                MiscFlags: 0,
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture1D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_OUTOFMEMORY))?.cast()?
        }
        D3D12_RESOURCE_DIMENSION_TEXTURE3D => {
            let t = D3D11_TEXTURE3D_DESC {
                Width: w,
                Height: h,
                Depth: dd,
                MipLevels: 1,
                Format: d.Format,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: read,
                MiscFlags: 0,
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture3D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_OUTOFMEMORY))?.cast()?
        }
        _ => {
            let t = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: d.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: read,
                MiscFlags: 0,
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture2D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_OUTOFMEMORY))?.cast()?
        }
    };
    Ok(r)
}

fn row_pitch_of(f: DXGI_FORMAT, w: u32) -> u32 {
    crate::format::row_pitch(f.0 as u32, w)
}

fn row_count_of(f: DXGI_FORMAT, h: u32) -> u32 {
    crate::format::row_count(f.0 as u32, h)
}

impl ResInner {
    pub(crate) fn is_buffer(&self) -> bool {
        self.desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER
    }

    /// Whether it is a placed resource (CreatePlacedResource), not a committed one.
    pub(crate) fn is_placed(&self) -> bool {
        self._placed_in.is_some()
    }

    pub(crate) fn committed(
        core: &Arc<Core>,
        heap: D3D12_HEAP_PROPERTIES,
        d: D3D12_RESOURCE_DESC,
    ) -> Result<Arc<Self>> {
        Self::new(core, heap, d, None)
    }

    /// A committed resource (`placed` None), or one placed at an offset of an `ID3D12Heap`.
    /// Placed buffers in CPU-visible heaps share the heap's memory (aliasing as on Windows);
    /// placed resources in default heaps get their own storage: their contents start
    /// undefined after an aliasing barrier on Windows too, so only the memory saving is lost.
    pub(crate) fn new(
        core: &Arc<Core>,
        heap: D3D12_HEAP_PROPERTIES,
        d: D3D12_RESOURCE_DESC,
        placed: Option<(&Arc<PlacedHeap>, u64)>,
    ) -> Result<Arc<Self>> {
        if let Some((h, off)) = placed {
            // the offset is a multiple of the resource's placement alignment: its own
            // (4 KiB small resources, 64 KiB, 4 MiB), else 4 MiB for MSAA and 64 KiB for the
            // rest, as D3D12 validates
            let align = match d.Alignment {
                0 if d.SampleDesc.Count > 1 => 4 << 20,
                0 => 64 << 10,
                a => a,
            };
            if !matches!(align, 4096 | 65536 | 4194304) || !off.is_multiple_of(align) {
                once12("CreatePlacedResource: offset not a multiple of the placement alignment");
                return Err(E_INVALIDARG.into());
            }
            // the resource lies inside the heap (its allocation size, as D3D12 checks)
            // (buffers by their width: a buffer at the heap's end need not fill a 64 KiB page)
            let bytes = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                d.Width
            } else {
                placement_bytes(&d, super::ue1::nyi2_on())
            };
            if bytes == 0
                || bytes == u64::MAX
                || off
                    .checked_add(bytes)
                    .is_none_or(|end| end > h.desc.SizeInBytes)
            {
                once12("CreatePlacedResource: the resource does not fit the heap at that offset");
                return Err(E_INVALIDARG.into());
            }
        }
        let mut d = d;
        let cpu_heap = cpu_visible(&heap);
        let buffer = d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
        if !buffer && d.MipLevels == 0 {
            d.MipLevels = full_mips(&d);
        }
        if buffer && (d.Width == 0 || d.Width > MAX_BUFFER) {
            return Err(E_INVALIDARG.into());
        }
        if !buffer && !tex_shape(&d).valid() {
            once12("CreateCommittedResource: texture beyond D3D12's limits");
            return Err(E_INVALIDARG.into());
        }
        let (cpu, d11) = if buffer && cpu_heap {
            let cpu = match placed {
                Some((heap, off)) => {
                    let mem = heap.cpu.clone().ok_or(Error::from(E_INVALIDARG))?;
                    let off = usize::try_from(off).map_err(|_| Error::from(E_INVALIDARG))?;
                    CpuMem::new(mem, off, d.Width as usize).ok_or(Error::from(E_INVALIDARG))?
                }
                None => {
                    let len = (d.Width as usize).next_multiple_of(BUFFER_MEMORY_ALIGN);
                    let m = virtual_alloc(len).ok_or(Error::from(E_OUTOFMEMORY))?;
                    CpuMem::new(Arc::new(HeapMem::new(m)), 0, d.Width as usize)
                        .ok_or(Error::from(E_OUTOFMEMORY))?
                }
            };
            (Some(cpu), None)
        } else if cpu_heap && !buffer && heap.Type != D3D12_HEAP_TYPE_CUSTOM {
            // upload / readback heaps hold buffers only (D3D12)
            once12("textures in upload or readback heaps are invalid");
            return Err(E_INVALIDARG.into());
        } else {
            // (a texture in a CPU-visible custom heap, resource heap tier 2 on a cache-coherent
            // UMA adapter: D3D12MA pools such as Wicked Engine's; it is a GPU texture of its
            // own, written through WriteToSubresource)
            // a default heap of this kind of resource: placed in the executor's heap at
            // `off`, `reserved` bytes (what GetResourceAllocationInfo reports, up to the
            // heap's end)
            let _place = placed.and_then(|(h, off)| {
                let (_, id, textures) = h.gpu.as_ref()?;
                (*textures != buffer).then(|| {
                    let reserved =
                        placement_bytes(&d, super::ue1::nyi2_on()).min(h.desc.SizeInBytes - off);
                    crate::recorder::place_next(*id, off, reserved)
                })
            });
            let r = if buffer {
                new_buffer11(core, d.Width, d.Flags)?
            } else {
                new_texture11(core, &d)?
            };
            (None, Some(r))
        };
        // a texture placed in a CPU-visible custom heap is a GPU texture of its own beside the
        // heap's (counted) CPU memory: its bytes count against the live heap budget too, or
        // textures aliased at one offset of one heap would allocate without bound. (Aliasing
        // limitation: such aliases are separate textures, a write through one is not seen
        // through another.)
        let own_bytes = if cpu_heap && !buffer && placed.is_some() {
            let b = resource_bytes(&d);
            heap_reserve_bytes(b)?;
            b
        } else {
            0
        };
        let eager = if buffer { d11.clone() } else { None };
        let me = Arc::new_cyclic(|w: &std::sync::Weak<ResInner>| {
            let va = if buffer {
                core.va
                    .lock()
                    .ok()
                    .and_then(|mut m| m.alloc(d.Width, w.clone()))
                    .unwrap_or(0)
            } else {
                0
            };
            ResInner {
                _placed_in: placed.map(|(h, _)| h.clone()),
                desc: d,
                heap,
                va,
                cpu,
                d11: Mutex::new(d11),
                root_views: Mutex::default(),
                in_place: AtomicBool::new(false),
                va_id: AtomicU32::new(0),
                own_bytes,
                core: Arc::downgrade(core),
                reserved: None,
            }
        });
        // (after the resource exists: a sweep that sees the change can upgrade it)
        if me.va != 0 {
            if let Some(r) = eager.as_ref() {
                me.send_va12(core, r);
            }
            core.va_changes.fetch_add(1, Ordering::Release);
        }
        Ok(me)
    }

    /// A reserved texture (CreateReservedResource): a D3D11 texture the executor makes sparse
    /// (`Ext::ReserveTexture`), with the tiling and an all-unmapped table.
    pub(crate) fn reserved(
        core: &Arc<Core>,
        d: D3D12_RESOURCE_DESC,
        reserved: super::tiled::Reserved,
    ) -> Result<Arc<Self>> {
        let d11 = {
            let _reserve = crate::recorder::reserve_next(reserved.tile(), reserved.packed_mip());
            new_texture11(core, &d)?
        };
        Ok(Arc::new(ResInner {
            _placed_in: None,
            desc: d,
            heap: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            },
            va: 0,
            cpu: None,
            d11: Mutex::new(Some(d11)),
            root_views: Mutex::default(),
            in_place: AtomicBool::new(false),
            va_id: AtomicU32::new(0),
            own_bytes: 0,
            core: Arc::downgrade(core),
            reserved: Some(reserved),
        }))
    }

    /// A swap chain buffer (a D3D11 texture of our own) as a D3D12 resource.
    pub(crate) fn wrap_texture(core: &Arc<Core>, t: &ID3D11Texture2D) -> Arc<Self> {
        let mut td = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain COM call.
        unsafe { t.GetDesc(&mut td) };
        let d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(td.Width),
            Height: td.Height,
            DepthOrArraySize: td.ArraySize as u16,
            MipLevels: td.MipLevels as u16,
            Format: td.Format,
            SampleDesc: td.SampleDesc,
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        };
        Arc::new(ResInner {
            _placed_in: None,
            desc: d,
            heap: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            },
            va: 0,
            cpu: None,
            d11: Mutex::new(t.cast::<ID3D11Resource>().ok()),
            root_views: Mutex::default(),
            in_place: AtomicBool::new(false),
            va_id: AtomicU32::new(0),
            own_bytes: 0,
            core: Arc::downgrade(core),
            reserved: None,
        })
    }

    /// A buffer of ours in GPU memory (a timestamp heap's backing, VMMATE_GPU_TIMESTAMPS): a plain
    /// shader-resource D3D11 buffer (never an inline constant buffer), with its executor id.
    pub(crate) fn hidden_buffer(core: &Arc<Core>, width: u64) -> Option<(Arc<Self>, u32)> {
        let d = D3D11_BUFFER_DESC {
            ByteWidth: u32::try_from(width).ok()?.checked_next_multiple_of(16)?,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: valid description and out pointer.
        unsafe { core.d11.CreateBuffer(&d, None, Some(&mut b)) }.ok()?;
        let b = b?;
        let id = b.cast_object_ref::<crate::com::Buffer>().ok()?.id;
        if id == 0 {
            return None;
        }
        let r = Arc::new(ResInner {
            _placed_in: None,
            desc: D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            },
            heap: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            },
            va: 0,
            cpu: None,
            d11: Mutex::new(b.cast::<ID3D11Resource>().ok()),
            root_views: Mutex::default(),
            in_place: AtomicBool::new(false),
            va_id: AtomicU32::new(0),
            own_bytes: 0,
            core: Arc::downgrade(core),
            reserved: None,
        });
        Some((r, id))
    }

    /// A raw view of this buffer from byte `off` (4-aligned) to its end, for a root SRV
    /// (`uav` false) or root UAV: cached per offset.
    pub(crate) fn root_view(&self, core: &Core, off: u64, uav: bool) -> Option<RootViewD11> {
        if !self.is_buffer() || !off.is_multiple_of(4) || off >= self.desc.Width {
            return None;
        }
        let mut cache = self.root_views.lock().ok()?;
        if let Some((_, v)) = cache
            .iter()
            .find(|(o, v)| *o == off && matches!(v, RootViewD11::Uav(_)) == uav)
        {
            return Some(v.clone());
        }
        let first = u32::try_from(off / 4).ok()?;
        let n = u32::try_from((self.desc.Width - off) / 4).ok()?;
        if n == 0 {
            return None;
        }
        let b: ID3D11Resource = self.gpu_buffer(core)?.cast().ok()?;
        let v = if uav {
            let d = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV {
                        FirstElement: first,
                        NumElements: n,
                        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                    },
                },
            };
            let mut v = None;
            // SAFETY: COM call on our own buffer with a valid description.
            unsafe {
                core.d11
                    .CreateUnorderedAccessView(&b, Some(&d), Some(&mut v))
            }
            .ok()?;
            RootViewD11::Uav(v?)
        } else {
            let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D_SRV_DIMENSION_BUFFEREX,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    BufferEx: D3D11_BUFFEREX_SRV {
                        FirstElement: first,
                        NumElements: n,
                        Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                    },
                },
            };
            let mut v = None;
            // SAFETY: COM call on our own buffer with a valid description.
            unsafe {
                core.d11
                    .CreateShaderResourceView(&b, Some(&d), Some(&mut v))
            }
            .ok()?;
            RootViewD11::Srv(v?)
        };
        if cache.len() >= MAX_ROOT_VIEWS {
            cache.remove(0);
        }
        cache.push((off, v.clone()));
        Some(v)
    }

    pub(crate) fn d11(&self) -> Option<ID3D11Resource> {
        self.d11.lock().ok()?.clone()
    }

    /// Registers this buffer's GPU VA range with the native-list executor (`Ext::Va12`).
    fn send_va12(&self, core: &Core, d11: &ID3D11Resource) {
        if core.runs12
            && self.va != 0
            && let Ok(buf) = d11.cast_object_ref::<crate::com::Buffer>()
            && buf.id != 0
        {
            let flags = if self.heap.Type == D3D12_HEAP_TYPE_UPLOAD {
                vmmate_gpucmd::cmd::va12_flags::GPU_READ_ONLY
            } else {
                0
            };
            let _ = rec(&core.gpu, |r| {
                r.va12(self.va, self.desc.Width, buf.id, 0, flags)
            });
        }
    }

    /// The D3D11 buffer holding this buffer's contents on the GPU: an upload buffer gets one
    /// on first use (its contents are copied in per use, `list.rs`).
    ///
    /// Where the executor can read process memory (in-process, protocol 1.4), the new buffer's
    /// contents are the CPU memory itself (`BufferMemory`, sent before any view of it
    /// exists): nothing is copied per use, as on Windows (the app keeps memory the GPU
    /// still reads untouched, by its fences). `in_place` says so.
    pub(crate) fn gpu_buffer(&self, core: &Core) -> Option<ID3D11Buffer> {
        let mut g = self.d11.lock().ok()?;
        if g.is_none() && self.is_buffer() {
            let b = new_buffer11(core, self.desc.Width, D3D12_RESOURCE_FLAG_NONE).ok();
            let region = self
                .cpu
                .as_ref()
                .filter(|m| b.is_some() && in_place_on() && m.mem.owned())
                .map(|m| in_place_region(m, self.desc.Width));
            if region == Some(None) {
                crate::bstats::add(crate::bstats::col::D12_INPLACE_REFUSED, 1);
                if let Some(line) = core.native12.dev.refuse() {
                    log12(line);
                }
            }
            if let (Some(b), Some(m)) = (&b, &self.cpu)
                && let Some(Some((addr, len))) = region
                && let Ok(buf) = b.cast_object_ref::<crate::com::Buffer>()
            {
                let id = buf.id;
                let sent = rec(&core.gpu, |r| {
                    let ok = id != 0 && r.supports_buffer_memory() && !r.is_inline(id);
                    if ok {
                        r.buffer_memory_at(id, addr, len);
                    }
                    ok
                })
                .unwrap_or(false);
                if sent {
                    if let Ok(mut s) = m.mem.shared.lock()
                        && s.is_none()
                    {
                        *s = Some(core.gpu.clone());
                    }
                    self.in_place.store(true, Ordering::Release);
                    crate::bstats::add(crate::bstats::col::D12_INPLACE, 1);
                }
            }
            *g = b;
            if let Some(r) = g.as_ref() {
                self.send_va12(core, r);
            }
        }
        g.as_ref()?.cast().ok()
    }

    /// The `ReadbackMemory` region (16 KiB pages of the heap's memory) for `span` bytes from
    /// byte `start` of this readback buffer: (address, length), None when `start` is not on
    /// a page or the pages run past the heap's memory.
    pub(crate) fn readback_region(&self, start: u64, span: u64) -> Option<(u64, u64)> {
        let m = self.cpu.as_ref()?;
        if !self.gpu_writable_cpu() || span == 0 {
            return None;
        }
        let addr = (m.ptr() as u64).checked_add(start)?;
        let len = span.checked_next_multiple_of(BUFFER_MEMORY_ALIGN as u64)?;
        let end = (m.off as u64).checked_add(start)?.checked_add(len)?;
        (addr.is_multiple_of(BUFFER_MEMORY_ALIGN as u64)
            && start.checked_add(span)? <= m.len() as u64
            && end <= m.mem.len() as u64)
            .then_some((addr, len))
    }

    /// The executor may write this buffer's CPU memory (a readback issued into it): the
    /// memory is freed only after the work recorded so far completed.
    pub(crate) fn mark_shared(&self, core: &Core) {
        if let Some(m) = &self.cpu
            && let Ok(mut s) = m.mem.shared.lock()
            && s.is_none()
        {
            *s = Some(core.gpu.clone());
        }
    }

    /// CPU memory the GPU may write: readback heaps and CPU-visible custom heaps.
    pub(crate) fn gpu_writable_cpu(&self) -> bool {
        self.cpu.is_some()
            && matches!(
                self.heap.Type,
                D3D12_HEAP_TYPE_READBACK | D3D12_HEAP_TYPE_CUSTOM
            )
    }

    /// Whether this buffer's GPU buffer is its CPU memory (see `gpu_buffer`).
    pub(crate) fn is_in_place(&self) -> bool {
        self.in_place.load(Ordering::Acquire)
    }

    pub(crate) fn make_srv(
        &self,
        core: &Core,
        d: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>,
    ) -> Option<ID3D11ShaderResourceView> {
        let r = if self.is_buffer() {
            self.gpu_buffer(core)?.cast::<ID3D11Resource>().ok()?
        } else {
            self.d11()?
        };
        let d11 = d.and_then(|d| srv_desc11(d, &self.desc));
        if d.is_some() && d11.is_none() {
            once12("CreateShaderResourceView: view description not supported yet");
            return None;
        }
        let swizzle = match d {
            Some(d) if !self.is_buffer() => component_mapping(d.Shader4ComponentMapping),
            _ => vmmate_gpucmd::cmd::swizzle::IDENTITY,
        };
        let mut v = None;
        crate::com::with_srv_swizzle(swizzle, || {
            // SAFETY: our own resource; description valid or null (whole resource).
            unsafe {
                core.d11.CreateShaderResourceView(
                    &r,
                    d11.as_ref().map(std::ptr::from_ref),
                    Some(&mut v),
                )
            }
        })
        .map_err(|e| log12(&format!("CreateShaderResourceView: {:?}", e.code())))
        .ok()?;
        v
    }

    pub(crate) fn make_uav(
        &self,
        core: &Core,
        d: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
    ) -> Option<ID3D11UnorderedAccessView> {
        let d11 = d.and_then(|d| uav_desc11(d, &self.desc));
        if d.is_some() && d11.is_none() {
            once12("CreateUnorderedAccessView: view description not supported yet");
            return None;
        }
        let r = if self.is_buffer() {
            self.gpu_buffer(core)?.cast::<ID3D11Resource>().ok()?
        } else {
            self.d11()?
        };
        let mut v = None;
        // SAFETY: our own resource; description valid or null (whole resource).
        unsafe {
            core.d11.CreateUnorderedAccessView(
                &r,
                d11.as_ref().map(std::ptr::from_ref),
                Some(&mut v),
            )
        }
        .map_err(|e| log12(&format!("CreateUnorderedAccessView: {:?}", e.code())))
        .ok()?;
        v
    }

    pub(crate) fn make_rtv(
        &self,
        core: &Core,
        d: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> Option<ID3D11RenderTargetView> {
        self.make_rtv_with(core, d, super::ue1::nyi2_on())
    }

    /// [`Self::make_rtv`] with the VMMATE_D3D12_NYI2 view dimensions (`more`) or without.
    pub(crate) fn make_rtv_with(
        &self,
        core: &Core,
        d: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
        more: bool,
    ) -> Option<ID3D11RenderTargetView> {
        let r = self.d11()?;
        let d11 = d.and_then(|d| rtv_desc11(d, more));
        if let (Some(d), None) = (d, &d11) {
            super::ue1::RTV_LOG.log(|| {
                format!(
                    "CreateRenderTargetView: view description not supported yet: {}",
                    super::ue1::rtv_text(d)
                )
            });
            return None;
        }
        let mut v = None;
        // SAFETY: our own resource; description valid or null.
        unsafe {
            core.d11
                .CreateRenderTargetView(&r, d11.as_ref().map(std::ptr::from_ref), Some(&mut v))
        }
        .map_err(|e| log12(&format!("CreateRenderTargetView: {:?}", e.code())))
        .ok()?;
        v
    }

    pub(crate) fn make_dsv(
        &self,
        core: &Core,
        d: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> Option<ID3D11DepthStencilView> {
        self.make_dsv_with(core, d, super::ue1::nyi2_on())
    }

    /// [`Self::make_dsv`] with the VMMATE_D3D12_NYI2 view dimensions (`more`) or without.
    pub(crate) fn make_dsv_with(
        &self,
        core: &Core,
        d: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
        more: bool,
    ) -> Option<ID3D11DepthStencilView> {
        let r = self.d11()?;
        let d11 = d.and_then(|d| dsv_desc11(d, more));
        if let (Some(d), None) = (d, &d11) {
            super::ue1::DSV_LOG.log(|| {
                format!(
                    "CreateDepthStencilView: view description not supported yet: {}",
                    super::ue1::dsv_text(d)
                )
            });
            return None;
        }
        let mut v = None;
        // SAFETY: our own resource; description valid or null.
        unsafe {
            core.d11
                .CreateDepthStencilView(&r, d11.as_ref().map(std::ptr::from_ref), Some(&mut v))
        }
        .map_err(|e| log12(&format!("CreateDepthStencilView: {:?}", e.code())))
        .ok()?;
        v
    }
}

/// The largest buffer we make: D3D11 buffer sizes are 32-bit, and every offset into a
/// buffer then fits a D3D11 box (D3D12 allows larger; none of the phase 1 targets uses one).
pub(crate) const MAX_BUFFER: u64 = 1 << 31;

fn new_buffer11(core: &Core, width: u64, flags: D3D12_RESOURCE_FLAGS) -> Result<ID3D11Resource> {
    let size = u32::try_from(width)
        .ok()
        .filter(|&w| (1..=MAX_BUFFER as u32).contains(&w))
        .and_then(|w| w.checked_next_multiple_of(16))
        .ok_or(Error::from(E_INVALIDARG))?;
    let mut bind = (D3D11_BIND_VERTEX_BUFFER.0
        | D3D11_BIND_INDEX_BUFFER.0
        | D3D11_BIND_SHADER_RESOURCE.0) as u32;
    if size <= 65536 * 16 {
        bind |= D3D11_BIND_CONSTANT_BUFFER.0 as u32;
    }
    if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0 {
        bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
    }
    let d = D3D11_BUFFER_DESC {
        ByteWidth: size,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        // raw views serve D3D12's raw and structured buffer views (views.rs)
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        StructureByteStride: 0,
    };
    let mut b = None;
    // SAFETY: valid description and out pointer.
    unsafe { core.d11.CreateBuffer(&d, None, Some(&mut b)) }?;
    b.ok_or(Error::from(E_FAIL))?.cast()
}

fn new_texture11(core: &Core, d: &D3D12_RESOURCE_DESC) -> Result<ID3D11Resource> {
    let f = d.Flags.0;
    let mut bind = 0u32;
    if f & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0 != 0 {
        bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
    }
    if f & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0 != 0 {
        bind |= D3D11_BIND_DEPTH_STENCIL.0 as u32;
    }
    if f & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0 {
        bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
    }
    if f & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0 && !is_depth_format(d.Format) {
        bind |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
    }
    let mips = u32::from(d.MipLevels);
    let r: ID3D11Resource = match d.Dimension {
        D3D12_RESOURCE_DIMENSION_TEXTURE1D => {
            let t = D3D11_TEXTURE1D_DESC {
                Width: d.Width as u32,
                MipLevels: mips,
                ArraySize: u32::from(d.DepthOrArraySize.max(1)),
                Format: d.Format,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture1D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_FAIL))?.cast()?
        }
        D3D12_RESOURCE_DIMENSION_TEXTURE2D => {
            let array = u32::from(d.DepthOrArraySize.max(1));
            let t = D3D11_TEXTURE2D_DESC {
                Width: d.Width as u32,
                Height: d.Height,
                MipLevels: mips,
                ArraySize: array,
                Format: d.Format,
                SampleDesc: d.SampleDesc,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind,
                CPUAccessFlags: 0,
                // arrays of 6n square slices may be bound as cubes (not the planar formats)
                MiscFlags: if array % 6 == 0
                    && crate::format::format_support(d.Format.0 as u32)
                        & crate::format::support::TEXTURECUBE
                        != 0
                    && d.Width == u64::from(d.Height)
                    && d.SampleDesc.Count <= 1
                {
                    D3D11_RESOURCE_MISC_TEXTURECUBE.0 as u32
                } else {
                    0
                },
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture2D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_FAIL))?.cast()?
        }
        D3D12_RESOURCE_DIMENSION_TEXTURE3D => {
            let t = D3D11_TEXTURE3D_DESC {
                Width: d.Width as u32,
                Height: d.Height,
                Depth: u32::from(d.DepthOrArraySize.max(1)),
                MipLevels: mips,
                Format: d.Format,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut o = None;
            // SAFETY: valid description and out pointer.
            unsafe { core.d11.CreateTexture3D(&t, None, Some(&mut o)) }?;
            o.ok_or(Error::from(E_FAIL))?.cast()?
        }
        _ => return Err(E_INVALIDARG.into()),
    };
    Ok(r)
}

/// A D3D12 `Shader4ComponentMapping` as protocol 1.11 selectors (per output component: 0-3 a
/// texel component, 4 zero, 5 one). 0 (a zero-filled description, which the debug layer
/// rejects) reads the identity; selectors 6 and 7 do not exist and read one.
pub(crate) fn component_mapping(m: u32) -> [u8; 4] {
    if m == 0 {
        return vmmate_gpucmd::cmd::swizzle::IDENTITY;
    }
    std::array::from_fn(|i| ((m >> (3 * i)) & 7).min(5) as u8)
}

/// D3D12 SRV descriptions as D3D11's (the common dimensions; the component mapping travels
/// separately, `component_mapping`).
fn srv_desc11(
    d: &D3D12_SHADER_RESOURCE_VIEW_DESC,
    r: &D3D12_RESOURCE_DESC,
) -> Option<D3D11_SHADER_RESOURCE_VIEW_DESC> {
    let mut o = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: d.Format,
        ViewDimension: D3D_SRV_DIMENSION(d.ViewDimension.0),
        ..Default::default()
    };
    // SAFETY: the union member read is the one `ViewDimension` selects.
    unsafe {
        match d.ViewDimension {
            D3D12_SRV_DIMENSION_TEXTURE2D => {
                let t = d.Anonymous.Texture2D;
                o.Anonymous.Texture2D = D3D11_TEX2D_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
                let t = d.Anonymous.Texture2DArray;
                o.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURE1D => {
                let t = d.Anonymous.Texture1D;
                o.Anonymous.Texture1D = D3D11_TEX1D_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURE3D => {
                let t = d.Anonymous.Texture3D;
                o.Anonymous.Texture3D = D3D11_TEX3D_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURECUBE => {
                let t = d.Anonymous.TextureCube;
                o.Anonymous.TextureCube = D3D11_TEXCUBE_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURE2DMS => {}
            D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = d.Anonymous.Texture2DMSArray;
                o.Anonymous.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_SRV {
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURE1DARRAY => {
                let t = d.Anonymous.Texture1DArray;
                o.Anonymous.Texture1DArray = D3D11_TEX1D_ARRAY_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_SRV_DIMENSION_TEXTURECUBEARRAY => {
                let t = d.Anonymous.TextureCubeArray;
                o.Anonymous.TextureCubeArray = D3D11_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: t.MostDetailedMip,
                    MipLevels: t.MipLevels,
                    First2DArrayFace: t.First2DArrayFace,
                    NumCubes: t.NumCubes,
                };
            }
            D3D12_SRV_DIMENSION_BUFFER => {
                let b = d.Anonymous.Buffer;
                let raw = b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0;
                if raw || b.StructureByteStride != 0 {
                    // raw and structured views read words (texture_buffer<uint>): a raw view
                    let (first, n) = vmmate_d3d12::views::word_range(
                        b.FirstElement,
                        b.NumElements,
                        if raw { 0 } else { b.StructureByteStride },
                        r.Width,
                    )?;
                    o.Format = DXGI_FORMAT_R32_TYPELESS;
                    o.ViewDimension = D3D_SRV_DIMENSION_BUFFEREX;
                    o.Anonymous.BufferEx = D3D11_BUFFEREX_SRV {
                        FirstElement: first,
                        NumElements: n,
                        Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                    };
                    return Some(o);
                }
                o.Anonymous.Buffer = D3D11_BUFFER_SRV {
                    Anonymous1: D3D11_BUFFER_SRV_0 {
                        FirstElement: b.FirstElement as u32,
                    },
                    Anonymous2: D3D11_BUFFER_SRV_1 {
                        NumElements: b.NumElements,
                    },
                };
            }
            _ => return None,
        }
    }
    Some(o)
}

/// A D3D12 UAV description as D3D11's. Raw and structured buffer views become raw views over
/// words (the executor's `device uint *`); counters attach to the view after its creation
/// (`D12Device::attach_counter`).
fn uav_desc11(
    d: &D3D12_UNORDERED_ACCESS_VIEW_DESC,
    r: &D3D12_RESOURCE_DESC,
) -> Option<D3D11_UNORDERED_ACCESS_VIEW_DESC> {
    let mut o = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: d.Format,
        ViewDimension: D3D11_UAV_DIMENSION(d.ViewDimension.0),
        ..Default::default()
    };
    // SAFETY: the union member read is the one `ViewDimension` selects.
    unsafe {
        match d.ViewDimension {
            D3D12_UAV_DIMENSION_BUFFER => {
                let b = d.Anonymous.Buffer;
                let raw = b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0;
                if raw || b.StructureByteStride != 0 {
                    let (first, n) = vmmate_d3d12::views::word_range(
                        b.FirstElement,
                        b.NumElements,
                        if raw { 0 } else { b.StructureByteStride },
                        r.Width,
                    )?;
                    o.Format = DXGI_FORMAT_R32_TYPELESS;
                    o.Anonymous.Buffer = D3D11_BUFFER_UAV {
                        FirstElement: first,
                        NumElements: n,
                        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                    };
                } else {
                    o.Anonymous.Buffer = D3D11_BUFFER_UAV {
                        FirstElement: u32::try_from(b.FirstElement).ok()?,
                        NumElements: b.NumElements,
                        Flags: 0,
                    };
                }
            }
            D3D12_UAV_DIMENSION_TEXTURE1D => {
                o.Anonymous.Texture1D = D3D11_TEX1D_UAV {
                    MipSlice: d.Anonymous.Texture1D.MipSlice,
                };
            }
            D3D12_UAV_DIMENSION_TEXTURE1DARRAY => {
                let t = d.Anonymous.Texture1DArray;
                o.Anonymous.Texture1DArray = D3D11_TEX1D_ARRAY_UAV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_UAV_DIMENSION_TEXTURE2D => {
                o.Anonymous.Texture2D = D3D11_TEX2D_UAV {
                    MipSlice: d.Anonymous.Texture2D.MipSlice,
                };
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                let t = d.Anonymous.Texture2DArray;
                o.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_UAV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_UAV_DIMENSION_TEXTURE3D => {
                let t = d.Anonymous.Texture3D;
                o.Anonymous.Texture3D = D3D11_TEX3D_UAV {
                    MipSlice: t.MipSlice,
                    FirstWSlice: t.FirstWSlice,
                    WSize: t.WSize,
                };
            }
            _ => return None,
        }
    }
    Some(o)
}

/// D3D12 render target view descriptions as D3D11's: 2D, 2D arrays and MSAA, and with `more`
/// (VMMATE_D3D12_NYI2) 1D, 1D arrays, MSAA arrays and 3D W slices too. Buffer views stay
/// refused (D3D12 buffers cannot allow render targets).
pub(crate) fn rtv_desc11(
    d: &D3D12_RENDER_TARGET_VIEW_DESC,
    more: bool,
) -> Option<D3D11_RENDER_TARGET_VIEW_DESC> {
    let mut o = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: d.Format,
        ViewDimension: D3D11_RTV_DIMENSION(d.ViewDimension.0),
        ..Default::default()
    };
    // SAFETY: the union member read is the one `ViewDimension` selects.
    unsafe {
        match d.ViewDimension {
            D3D12_RTV_DIMENSION_TEXTURE2D => {
                o.Anonymous.Texture2D = D3D11_TEX2D_RTV {
                    MipSlice: d.Anonymous.Texture2D.MipSlice,
                };
            }
            D3D12_RTV_DIMENSION_TEXTURE2DARRAY => {
                let t = d.Anonymous.Texture2DArray;
                o.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_RTV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_RTV_DIMENSION_TEXTURE2DMS => {}
            D3D12_RTV_DIMENSION_TEXTURE1D if more => {
                o.Anonymous.Texture1D = D3D11_TEX1D_RTV {
                    MipSlice: d.Anonymous.Texture1D.MipSlice,
                };
            }
            D3D12_RTV_DIMENSION_TEXTURE1DARRAY if more => {
                let t = d.Anonymous.Texture1DArray;
                o.Anonymous.Texture1DArray = D3D11_TEX1D_ARRAY_RTV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY if more => {
                let t = d.Anonymous.Texture2DMSArray;
                o.Anonymous.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_RTV {
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_RTV_DIMENSION_TEXTURE3D if more => {
                let t = d.Anonymous.Texture3D;
                o.Anonymous.Texture3D = D3D11_TEX3D_RTV {
                    MipSlice: t.MipSlice,
                    FirstWSlice: t.FirstWSlice,
                    WSize: t.WSize,
                };
            }
            _ => return None,
        }
    }
    Some(o)
}

/// D3D12 depth stencil view descriptions as D3D11's: 2D, 2D arrays and MSAA, and with `more`
/// (VMMATE_D3D12_NYI2) 1D, 1D arrays and MSAA arrays too.
pub(crate) fn dsv_desc11(
    d: &D3D12_DEPTH_STENCIL_VIEW_DESC,
    more: bool,
) -> Option<D3D11_DEPTH_STENCIL_VIEW_DESC> {
    let mut o = D3D11_DEPTH_STENCIL_VIEW_DESC {
        Format: d.Format,
        ViewDimension: D3D11_DSV_DIMENSION(d.ViewDimension.0),
        Flags: d.Flags.0 as u32,
        ..Default::default()
    };
    // SAFETY: the union member read is the one `ViewDimension` selects.
    unsafe {
        match d.ViewDimension {
            D3D12_DSV_DIMENSION_TEXTURE2D => {
                o.Anonymous.Texture2D = D3D11_TEX2D_DSV {
                    MipSlice: d.Anonymous.Texture2D.MipSlice,
                };
            }
            D3D12_DSV_DIMENSION_TEXTURE2DARRAY => {
                let t = d.Anonymous.Texture2DArray;
                o.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_DSV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_DSV_DIMENSION_TEXTURE2DMS => {}
            D3D12_DSV_DIMENSION_TEXTURE1D if more => {
                o.Anonymous.Texture1D = D3D11_TEX1D_DSV {
                    MipSlice: d.Anonymous.Texture1D.MipSlice,
                };
            }
            D3D12_DSV_DIMENSION_TEXTURE1DARRAY if more => {
                let t = d.Anonymous.Texture1DArray;
                o.Anonymous.Texture1DArray = D3D11_TEX1D_ARRAY_DSV {
                    MipSlice: t.MipSlice,
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY if more => {
                let t = d.Anonymous.Texture2DMSArray;
                o.Anonymous.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_DSV {
                    FirstArraySlice: t.FirstArraySlice,
                    ArraySize: t.ArraySize,
                };
            }
            _ => return None,
        }
    }
    Some(o)
}

#[implement(ID3D12Resource)]
pub(crate) struct D12Resource {
    pub(crate) device: ID3D12Device,
    pub(crate) inner: Arc<ResInner>,
    private: Private,
}

impl D12Resource {
    pub(crate) fn create(device: ID3D12Device, inner: Arc<ResInner>) -> ID3D12Resource {
        let r: ID3D12Resource = D12Resource {
            device,
            inner,
            private: Private::default(),
        }
        .into();
        super::abi::fix_resource(&r);
        r
    }
}

impl D12Resource_Impl {
    pub(crate) fn map(
        &self,
        _sub: u32,
        _read: *const D3D12_RANGE,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let Some(m) = &self.inner.cpu else {
            // a texture in a CPU-visible heap: mapped without a pointer (D3D12: textures of
            // unknown layout are written with WriteToSubresource)
            if pp.is_null() && !self.inner.is_buffer() && cpu_visible(&self.inner.heap) {
                return Ok(());
            }
            if !pp.is_null() {
                // SAFETY: non-null out pointer.
                unsafe { *pp = std::ptr::null_mut() };
            }
            return Err(E_INVALIDARG.into());
        };
        if !pp.is_null() {
            // SAFETY: non-null out pointer.
            unsafe { *pp = m.ptr().cast() };
        }
        Ok(())
    }
    pub(crate) fn unmap(&self, _sub: u32, _written: *const D3D12_RANGE) {}

    /// WriteToSubresource: a texture in a CPU-visible heap takes the app's rows now, in
    /// queue order (after the work submitted so far reached the immediate context, before
    /// any submitted later), through the D3D11 device's UpdateSubresource; a planar video
    /// format's plane slice through the context's per-plane update. A box outside the
    /// subresource (or plane) is E_INVALIDARG, as D3D12's: its rows are not the app's data.
    pub(crate) fn write_to_subresource(
        &self,
        sub: u32,
        dst_box: *const D3D12_BOX,
        src: *const c_void,
        row_pitch: u32,
        depth_pitch: u32,
    ) -> Result<()> {
        if src.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let (core, t, s) = self.cpu_texture_sub(sub)?;
        // SAFETY: the app's box (may be null).
        let b = match s.app_box(unsafe { dst_box.as_ref() })? {
            Some(b) => b,
            None => return Ok(()), // an empty box writes nothing
        };
        if !core.queue_worker_drain() && core.poll_removed() {
            return Err(DXGI_ERROR_DEVICE_REMOVED.into());
        }
        let _order = core
            .replay
            .lock_counted(crate::bstats::Lock::Replay)
            .unwrap_or_else(|e| e.into_inner());
        if s.planar {
            let ctx: &ID3D11DeviceContext = &core.ctx;
            let Ok(cx) = ctx.cast_object_ref::<Context>() else {
                return Err(E_INVALIDARG.into());
            };
            let pb = [b.left, b.top, b.right, b.bottom];
            // SAFETY: the app's rows of the box at `row_pitch` (D3D12 pSrcData contract).
            return if cx.planar_update_plane(&t, s.d11_sub, s.plane, pb, src, row_pitch as usize) {
                Ok(())
            } else {
                Err(E_INVALIDARG.into())
            };
        }
        // SAFETY: the app's rows at `src` with its pitches, covering the box (inside the
        // subresource: checked above), as for D3D11 UpdateSubresource.
        unsafe {
            core.ctx
                .UpdateSubresource(&t, s.d11_sub, Some(&b), src, row_pitch, depth_pitch)
        };
        Ok(())
    }

    /// ReadFromSubresource: a texture in a CPU-visible heap gives its rows back now, in the
    /// same queue order as WriteToSubresource (work submitted so far drained to the
    /// immediate context, then a GPU copy into a staging texture of the subresource and a
    /// mapped read, which waits for that work). A box outside the subresource is
    /// E_INVALIDARG; the app's pitches place the box's rows and slices at `dst`.
    pub(crate) fn read_from_subresource(
        &self,
        dst: *mut c_void,
        row_pitch: u32,
        depth_pitch: u32,
        sub: u32,
        src_box: *const D3D12_BOX,
    ) -> Result<()> {
        if dst.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let (core, t, s) = self.cpu_texture_sub(sub)?;
        // SAFETY: the app's box (may be null).
        let b = match s.app_box(unsafe { src_box.as_ref() })? {
            Some(b) => b,
            None => return Ok(()),
        };
        if !core.queue_worker_drain() && core.poll_removed() {
            return Err(DXGI_ERROR_DEVICE_REMOVED.into());
        }
        let _order = core
            .replay
            .lock_counted(crate::bstats::Lock::Replay)
            .unwrap_or_else(|e| e.into_inner());
        let staging = staging_of_sub(&core, &self.inner.desc, &s)?;
        // SAFETY: both resources are ours; the whole subresource is copied (planar copies
        // need even boxes, so no box here).
        unsafe {
            core.ctx
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, &t, s.d11_sub, None)
        };
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture of ours, mapped for reading, unmapped below.
        unsafe { core.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)) }?;
        let f = s.format;
        let row_bytes = row_pitch_of(f, b.right - b.left) as usize;
        let rows = row_count_of(f, b.bottom - b.top) as usize;
        let slices = (b.back - b.front) as usize;
        let (left, top) = (x_offset(f, b.left), (b.top / s.block) as usize);
        let plane_off = if s.plane == 1 {
            m.RowPitch as usize * s.mip_size.1 as usize // chroma rows follow the luma rows
        } else {
            0
        };
        let dp = if depth_pitch == 0 {
            row_pitch as usize * rows
        } else {
            depth_pitch as usize
        };
        let rp = if row_pitch == 0 {
            row_bytes
        } else {
            row_pitch as usize
        };
        for z in 0..slices {
            for r in 0..rows {
                let from = plane_off
                    + (b.front as usize + z) * m.DepthPitch as usize
                    + (top + r) * m.RowPitch as usize
                    + left;
                // SAFETY: `from..from + row_bytes` lies in the mapped subresource (the box is
                // inside it, checked above); the app's buffer holds `slices` slices of
                // `rows` rows at its pitches (D3D12 pDstData contract).
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (m.pData as *const u8).add(from),
                        (dst as *mut u8).add(z * dp + r * rp),
                        row_bytes,
                    )
                };
            }
        }
        // SAFETY: mapped above.
        unsafe { core.ctx.Unmap(&staging, 0) };
        Ok(())
    }

    /// The D3D11 texture and geometry of subresource `sub` of a texture in a CPU-visible
    /// heap (Write/ReadFromSubresource), or E_INVALIDARG.
    fn cpu_texture_sub(&self, sub: u32) -> Result<(Arc<Core>, ID3D11Resource, SubPlace)> {
        if self.inner.is_buffer() || !cpu_visible(&self.inner.heap) {
            return Err(E_INVALIDARG.into());
        }
        let s = SubPlace::of(&self.inner.desc, sub).ok_or(Error::from(E_INVALIDARG))?;
        let (Some(core), Some(t)) = (
            self.inner.core.upgrade(),
            self.inner.d11.lock().ok().and_then(|g| g.clone()),
        ) else {
            return Err(E_INVALIDARG.into());
        };
        Ok((core, t, s))
    }
    pub(crate) fn get_desc(&self) -> D3D12_RESOURCE_DESC {
        self.inner.desc
    }
    pub(crate) fn get_gpu_virtual_address(&self) -> u64 {
        self.inner.va
    }
    pub(crate) fn get_heap_properties(
        &self,
        props: *mut D3D12_HEAP_PROPERTIES,
        flags: *mut D3D12_HEAP_FLAGS,
    ) -> Result<()> {
        // SAFETY: out pointers from the app (each may be null).
        unsafe {
            if !props.is_null() {
                *props = self.inner.heap;
            }
            if !flags.is_null() {
                *flags = D3D12_HEAP_FLAG_NONE;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- fences

#[derive(Default)]
struct FenceWaiters {
    /// (value, event handle we own).
    events: Vec<(u64, usize)>,
    /// (value, queue gates to tell).
    gates: Vec<(u64, std::sync::Weak<DevGates>)>,
    /// (value, SetEventOnMultipleFenceCompletion to tell).
    multi: Vec<(u64, Arc<Multi>)>,
}

pub(crate) struct FenceInner {
    pub(crate) completed: AtomicU64,
    /// The highest value a queue Signal was issued for (queued, maybe not yet run): a queue
    /// Wait for it is satisfied by submission order (`D12Queue_Impl::wait`).
    pub(crate) issued: AtomicU64,
    /// This fence in the queue gates (`progress`): unique, never reused.
    pub(crate) id: u64,
    /// The device was removed: stays at `u64::MAX`, a CPU signal cannot lower it.
    poisoned: AtomicBool,
    /// Who waits for completion.
    events: Mutex<FenceWaiters>,
    /// Threads blocked in SetEventOnCompletion with a null event (waits on `events`).
    cv: Condvar,
    /// Its serial in the process's shared fences once an NT handle names it (`com/shared.rs`):
    /// a signal may then come from another device.
    pub(crate) share_serial: std::sync::OnceLock<u32>,
}

impl FenceInner {
    /// A fence at `initial` (D3D12 and D3D11 fences share it: ID3D11Fence, com/fence11.rs).
    pub(crate) fn new(initial: u64) -> Self {
        Self {
            completed: AtomicU64::new(initial),
            issued: AtomicU64::new(initial),
            id: next_fence_id(),
            poisoned: AtomicBool::new(false),
            events: Mutex::default(),
            cv: Condvar::new(),
            share_serial: std::sync::OnceLock::new(),
        }
    }

    /// SetEventOnCompletion: `event` is set once the fence reaches `value` (now, if it has); a
    /// null event blocks until then (bounded by [`null_wait_ms`]).
    pub(crate) fn set_event_on_completion(&self, value: u64, event: HANDLE) -> Result<()> {
        if self.completed.load(Ordering::Acquire) >= value {
            if !event.is_invalid() && !event.0.is_null() {
                // SAFETY: the app's event handle.
                unsafe { SetEvent(event) }?;
            }
            return Ok(());
        }
        if event.0.is_null() {
            // a null event: wait here
            let t = crate::bstats::Timer::start();
            self.wait(value, null_wait_ms());
            t.stop(crate::bstats::col::FW_D12EV_NS);
            return Ok(());
        }
        let mut dup = HANDLE::default();
        // SAFETY: duplicating the app's handle within this process (it may close its own).
        unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, event, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
        }?;
        if let Ok(mut e) = self.events.lock() {
            e.events.push((value, dup.0 as usize));
        }
        // completed meanwhile?
        let now = self.completed.load(Ordering::Acquire);
        if now >= value {
            self.complete(now);
        }
        Ok(())
    }

    /// The fence reached `value` (monotonic max, as GPU signals in submission order).
    pub(crate) fn complete(&self, value: u64) {
        let now = self.completed.fetch_max(value, Ordering::AcqRel).max(value);
        let (ready, gates, multi) = match self.events.lock() {
            Ok(mut e) => {
                let mut r = Vec::new();
                e.events.retain(|&(v, h)| {
                    if v <= now {
                        r.push(h);
                        false
                    } else {
                        true
                    }
                });
                let mut gates = Vec::new();
                e.gates.retain(|(v, g)| {
                    if *v <= now {
                        gates.push(g.clone());
                        false
                    } else {
                        true
                    }
                });
                let mut multi = Vec::new();
                e.multi.retain(|(v, m)| {
                    if *v <= now {
                        multi.push(m.clone());
                        false
                    } else {
                        true
                    }
                });
                (r, gates, multi)
            }
            Err(_) => return,
        };
        // under `events` the value was read after fetch_max: a null-event waiter either
        // saw it or is waiting and gets this notification
        self.cv.notify_all();
        for h in ready {
            set_and_close(h);
        }
        // no lock held: these may run queue work
        for g in gates.iter().filter_map(std::sync::Weak::upgrade) {
            g.fence_reached(self.id, now);
        }
        for m in multi {
            m.one_reached();
        }
    }

    /// Queue gates want to hear when the fence reaches `value`. Under the lock `complete`
    /// takes after raising the value: if it ran first, the caller's next read sees the value.
    pub(crate) fn watch(&self, value: u64, gates: std::sync::Weak<DevGates>) {
        if let Ok(mut e) = self.events.lock() {
            e.gates.retain(|(_, g)| g.strong_count() > 0);
            e.gates.push((value, gates));
        }
    }

    /// Tells `m` when the fence reaches `value`. True: it already has (not registered).
    pub(crate) fn add_multi(&self, value: u64, m: &Arc<Multi>) -> bool {
        let Ok(mut e) = self.events.lock() else {
            return true;
        };
        if self.completed.load(Ordering::Acquire) >= value {
            return true;
        }
        e.multi.push((value, m.clone()));
        false
    }

    /// The device is removed: `GetCompletedValue` answers `u64::MAX` from now on and every
    /// waiter wakes.
    pub(crate) fn poison(&self) {
        {
            let _e = self.events.lock().unwrap_or_else(|e| e.into_inner());
            self.poisoned.store(true, Ordering::Release);
            self.completed.store(u64::MAX, Ordering::Release);
        }
        self.complete(u64::MAX);
    }

    /// A CPU signal sets the value (it may go down, as on Windows), except on a removed
    /// device's fence, which stays at `u64::MAX`: the check and the store are one step under
    /// the lock [`Self::poison`] takes. False: poisoned, nothing changed.
    fn cpu_set(&self, value: u64) -> bool {
        {
            let _e = self.events.lock().unwrap_or_else(|e| e.into_inner());
            if self.poisoned.load(Ordering::Acquire) {
                return false;
            }
            self.completed.store(value, Ordering::Release);
        }
        self.complete(value);
        true
    }

    /// Blocks until the fence reaches `value` or `timeout_ms` passed (a null event in
    /// SetEventOnCompletion). Woken by [`FenceInner::complete`], no polling.
    pub(crate) fn wait(&self, value: u64, timeout_ms: u64) {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let Ok(mut g) = self.events.lock() else {
            return;
        };
        while self.completed.load(Ordering::Acquire) < value {
            let now = std::time::Instant::now();
            if now >= end {
                return;
            }
            g = match self.cv.wait_timeout(g, end - now) {
                Ok((g, _)) => g,
                Err(_) => return,
            };
        }
    }
}

impl Drop for FenceInner {
    fn drop(&mut self) {
        if let Ok(e) = self.events.get_mut() {
            for (_, h) in e.events.drain(..) {
                let h = HANDLE(h as *mut c_void);
                // SAFETY: a duplicate we own, closed once (never signalled: the fence is gone).
                let _ = unsafe { CloseHandle(h) };
            }
        }
    }
}

#[implement(ID3D12Fence)]
pub(crate) struct D12Fence {
    device: ID3D12Device,
    pub(crate) inner: Arc<FenceInner>,
    gates: Option<Arc<DevGates>>,
    /// The device's async compute fence map (`Core::lanes`).
    lanes: Option<Arc<Mutex<vmmate_gpucmd::asyncq::FenceMap>>>,
    /// Created with D3D12_FENCE_FLAG_SHARED, or opened from an NT handle.
    shared: bool,
    private: Private,
}

impl Drop for D12Fence {
    fn drop(&mut self) {
        if let Some(g) = &self.gates {
            g.fence_gone(self.inner.id);
        }
        // its lane signals go with it; not while another object (a shared
        // fence opened again) or a queue job still holds it
        if let Some(m) = &self.lanes
            && Arc::strong_count(&self.inner) == 1
            && let Ok(mut m) = m.lock()
        {
            m.reset(self.inner.id);
        }
    }
}

impl D12Fence_Impl {
    pub(crate) fn get_completed_value(&self) -> u64 {
        let v = self.inner.completed.load(Ordering::Acquire);
        ftrace::ev(ftrace::Ev::GetCompleted, v);
        v
    }
    pub(crate) fn set_event_on_completion(&self, value: u64, event: HANDLE) -> Result<()> {
        ftrace::ev(ftrace::Ev::Soc, value);
        let r = self.set_event_on_completion_inner(value, event);
        ftrace::ev(ftrace::Ev::SocEnd, value);
        r
    }
    fn set_event_on_completion_inner(&self, value: u64, event: HANDLE) -> Result<()> {
        self.inner.set_event_on_completion(value, event)
    }
    pub(crate) fn signal(&self, value: u64) -> Result<()> {
        let before = self.inner.completed.load(Ordering::Acquire);
        if !self.inner.cpu_set(value) {
            return Ok(());
        }
        // Out of stream order (documented, not fixed): a queue Signal of this
        // fence still waiting in the queue thread is recorded after this, so a later wait may
        // pick it. It is also later on the GPU than this CPU set, so the order holds unless
        // the app lowers a fence with GPU signals of it still pending (racy in D3D12 too).
        if let Some(m) = &self.lanes
            && let Ok(mut m) = m.lock()
        {
            m.cpu_set(self.inner.id, before, value);
        }
        if let Some(g) = &self.gates {
            g.fence_set(self.inner.id, value);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- allocators

#[implement(ID3D12CommandAllocator)]
pub(crate) struct D12Allocator {
    device: ID3D12Device,
    #[allow(dead_code, reason = "kept for list type validation")]
    ty: D3D12_COMMAND_LIST_TYPE,
    /// Its arena of native lists (id 0 and unused without a native executor).
    pub(crate) inner: Arc<crate::d12lists::Alloc12>,
    private: Private,
}

impl D12Allocator {
    fn native(&self) -> Option<Arc<Core>> {
        let d = self.device.cast_object_ref::<D12Device>().ok()?;
        d.core.runs12.then(|| d.core.clone())
    }
}

impl D12Allocator_Impl {
    /// Command lists own their recorded commands (list.rs); native lists' arena pages move
    /// to a new epoch (reused once the executor acknowledges the old one).
    pub(crate) fn reset(&self) -> Result<()> {
        ftrace::ev(ftrace::Ev::AllocReset, 0);
        if let Some(core) = self.native() {
            self.inner
                .reset(&core.native12, &super::native12::GpuRec(&core.gpu));
        }
        Ok(())
    }
}

impl Drop for D12Allocator {
    fn drop(&mut self) {
        if let Some(core) = self.native() {
            self.inner
                .release(&core.native12, &super::native12::GpuRec(&core.gpu));
        }
    }
}

// ---------------------------------------------------------------- root signatures

pub(crate) struct RootSigInner {
    pub(crate) model: RootSignature,
    pub(crate) layout: Layout,
    /// Static samplers: (visibility, register, state).
    pub(crate) samplers: Vec<(u32, u32, ID3D11SamplerState)>,
    /// Per root-constants parameter: the D3D11 constant buffer its values go into.
    pub(crate) const_bufs: Vec<Option<ID3D11Buffer>>,
    /// Its executor id for native lists (`Ext::RootSig12` at first native use; 0: none).
    pub(crate) id12: std::sync::OnceLock<u32>,
}

// SAFETY: as `Core`.
unsafe impl Send for RootSigInner {}
// SAFETY: as above.
unsafe impl Sync for RootSigInner {}

fn border(b: u32) -> [f32; 4] {
    match b {
        0 => [0.0; 4],
        1 => [0.0, 0.0, 0.0, 1.0],
        _ => [1.0; 4],
    }
}

impl RootSigInner {
    pub(crate) fn new(core: &Core, model: RootSignature) -> Result<Self> {
        let layout = Layout::new(&model);
        // a compact layout's overflow matters only for shaders without a PSV0 table (pipelines
        // bind what their shaders use; stage_code reports those)
        if !layout.compact {
            for u in &layout.unsupported {
                once12(&format!("root signature: {u}"));
            }
        }
        let mut samplers = Vec::with_capacity(model.samplers.len());
        for s in &model.samplers {
            let d = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER(s.filter as i32),
                AddressU: D3D11_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                AddressV: D3D11_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                AddressW: D3D11_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                MipLODBias: f32::from_bits(s.mip_lod_bias),
                MaxAnisotropy: s.max_anisotropy,
                ComparisonFunc: D3D11_COMPARISON_FUNC(s.comparison as i32),
                BorderColor: border(s.border),
                MinLOD: f32::from_bits(s.min_lod),
                MaxLOD: f32::from_bits(s.max_lod),
            };
            let st = sampler_state(core, &d).ok_or(Error::from(E_INVALIDARG))?;
            samplers.push((s.visibility, s.reg, st));
        }
        let mut const_bufs = Vec::with_capacity(model.params.len());
        for p in &model.params {
            const_bufs.push(match p.param {
                rs::Param::Constants { num, .. } => {
                    let d = D3D11_BUFFER_DESC {
                        ByteWidth: num
                            .max(1)
                            .checked_mul(4)
                            .and_then(|b| b.checked_next_multiple_of(16))
                            .filter(|&b| b <= 256)
                            .ok_or(Error::from(E_INVALIDARG))?,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    };
                    let mut b = None;
                    // SAFETY: valid description and out pointer.
                    unsafe { core.d11.CreateBuffer(&d, None, Some(&mut b)) }?;
                    b
                }
                _ => None,
            });
        }
        Ok(Self {
            model,
            layout,
            samplers,
            const_bufs,
            id12: std::sync::OnceLock::new(),
        })
    }
}

#[implement(ID3D12RootSignature)]
pub(crate) struct D12RootSig {
    device: ID3D12Device,
    pub(crate) inner: Arc<RootSigInner>,
    /// SHA-256 of the serialized blob it was created from (pipeline libraries' PSO digests;
    /// only with VMMATE_D3D12_PIPELINE_LIBRARY on (the default)).
    pub(crate) digest: Option<[u8; 32]>,
    private: Private,
}

// ---------------------------------------------------------------- indirect and queries

#[implement(ID3D12CommandSignature)]
pub(crate) struct D12CmdSig {
    device: ID3D12Device,
    pub(crate) inner: Arc<vmmate_d3d12::indirect::Signature>,
    private: Private,
}

/// Queries one heap holds at most.
pub(crate) const MAX_QUERIES: u32 = 1 << 16;

pub(crate) struct QueryHeapInner {
    /// D3D12_QUERY_HEAP_TYPE_TIMESTAMP or _OCCLUSION.
    pub(crate) ty: D3D12_QUERY_HEAP_TYPE,
    /// Timestamp values, written at the replay (unused by occlusion heaps).
    pub(crate) values: Vec<AtomicU64>,
    /// GPU timestamp mode (VMMATE_GPU_TIMESTAMPS): the buffer the GPU writes the heap's values to
    /// (`values.len() * 8` bytes) and its executor id; resolves copy from it on the GPU.
    pub(crate) gpu: Option<(Arc<ResInner>, u32)>,
    /// SO statistics heaps (`VMMATE_D3D12_SO=1`): the GPU buffer of every query's begin and end
    /// words (`crate::so12::QUERY_BYTES` each) and its executor id.
    pub(crate) so: Option<(ID3D11Buffer, u32)>,
    /// An occlusion heap counted by the GPU (`VMMATE_GPU_OCCLUSION`): the
    /// recorder and the first of its result cells, one per query. None: every query
    /// resolves "visible".
    pub(crate) cells: Option<(crate::com::Gpu, u32)>,
    /// An occlusion heap's results buffer on the native path, made at first native
    /// use, and its executor id. Separate from the replay's cells: a heap begun on one path and
    /// resolved on the other is not coherent until S5 decides (docs/STATE-d3d12-mtl4-s2.md).
    pub(crate) buf12: std::sync::OnceLock<Option<(Arc<ResInner>, u32)>>,
}

impl Drop for QueryHeapInner {
    fn drop(&mut self) {
        if let Some((gpu, first)) = self.cells.take() {
            let n = self.values.len() as u32;
            crate::com::rec(&gpu, |r| r.occlusion_free(first, n));
        }
    }
}

// SAFETY: as `Core` (the buffer is only used through the device's serialized recorder).
unsafe impl Send for QueryHeapInner {}
// SAFETY: as above.
unsafe impl Sync for QueryHeapInner {}

#[implement(ID3D12QueryHeap)]
pub(crate) struct D12QueryHeap {
    device: ID3D12Device,
    pub(crate) inner: Arc<QueryHeapInner>,
    private: Private,
}

// ---------------------------------------------------------------- pipeline states

pub(crate) struct PsoInner {
    pub(crate) vs: Option<ID3D11VertexShader>,
    pub(crate) ps: Option<ID3D11PixelShader>,
    pub(crate) gs: Option<ID3D11GeometryShader>,
    /// Hull and domain shaders (tessellation, protocol 1.20; both or neither).
    pub(crate) hs: Option<ID3D11HullShader>,
    pub(crate) ds: Option<ID3D11DomainShader>,
    pub(crate) cs: Option<ID3D11ComputeShader>,
    pub(crate) il: Option<ID3D11InputLayout>,
    pub(crate) blend: Option<ID3D11BlendState>,
    pub(crate) raster: Option<ID3D11RasterizerState>,
    pub(crate) depth: Option<ID3D11DepthStencilState>,
    pub(crate) sample_mask: u32,
    pub(crate) compute: bool,
    /// Per stage (layout::stage_index): bindings from the shader's own registers, when its
    /// shader binds through a register-to-slot map from them (else the root signature's
    /// layout binds).
    pub(crate) binds: [StageBinds; vmmate_d3d12::layout::STAGE_COUNT],
    /// A mesh pipeline (VMMATE_D3D12_MESH): `vs` holds its mesh shader (d3d12-mesh.md D2),
    /// drawn only by DispatchMesh.
    pub(crate) mesh: bool,
    /// The mesh pipeline's amplification shader (as a geometry shader object: it owns the
    /// executor's shader).
    pub(crate) amp: Option<ID3D11GeometryShader>,
    /// The root signature lets shaders index the descriptor heaps directly (SM 6.6
    /// `ResourceDescriptorHeap`, flags CBV_SRV_UAV / SAMPLER_HEAP_DIRECTLY_INDEXED) and the
    /// executor reads heaps: every bind sends the list's heaps as the stages' heap tables.
    pub(crate) dynamic_heap: bool,
    /// The stream's DepthBoundsTestEnable (DEPTH_STENCIL1/2; the replay honours it when the
    /// device answers DepthBoundsTestSupported, d3d12-raster.md).
    pub(crate) depth_bounds: bool,
    /// Every shader is DXIL (SM 6): the root-binding translation native lists need takes only
    /// DXIL (DXBC until S4).
    pub(crate) dxil: bool,
    /// Its root signature, and what `Ext::Pso12` needs beside the executor's state objects
    /// (formats, topology, samples; ids filled in at first native use, `id12`).
    pub(crate) sig12: Option<Arc<RootSigInner>>,
    pub(crate) desc12: vmmate_gpucmd::cmd::Pso12Desc,
    /// Its executor id for native lists (0: none could be made).
    pub(crate) id12: std::sync::OnceLock<u32>,
    /// Where the executor stores its build state (`Ext::Pso12::word`), made with `id12`.
    pub(crate) word12: std::sync::OnceLock<Option<Arc<crate::d12lists::Word>>>,
}

/// A graphics description's part of `Ext::Pso12` (None: a compute pipeline).
fn pso12_desc(d: Option<&D3D12_GRAPHICS_PIPELINE_STATE_DESC>) -> vmmate_gpucmd::cmd::Pso12Desc {
    vmmate_gpucmd::cmd::Pso12Desc {
        root_sig: 0,
        kind: 0,
        shaders: [0; 8],
        input_layout: 0,
        blend: 0,
        raster: 0,
        depth: 0,
        sample_mask: d.map_or(0, |d| d.SampleMask),
        topology: d.map_or(0, |d| d.PrimitiveTopologyType.0 as u32),
        rtv_count: d.map_or(0, |d| d.NumRenderTargets.min(8)),
        rtv_formats: d.map_or([0; 8], |d| {
            let n = d.NumRenderTargets.min(8) as usize;
            std::array::from_fn(|i| if i < n { d.RTVFormats[i].0 as u32 } else { 0 })
        }),
        dsv_format: d.map_or(0, |d| d.DSVFormat.0 as u32),
        samples: d.map_or(1, |d| d.SampleDesc.Count),
        quality: d.map_or(0, |d| d.SampleDesc.Quality),
        strip_cut: d.map_or(0, |d| d.IBStripCutValue.0 as u32),
        flags: 0,
    }
}

/// Whether every shader present is DXIL.
fn all_dxil(codes: &[Option<&[u8]>]) -> bool {
    codes
        .iter()
        .flatten()
        .all(|c| crate::shaderck::dxil_program(c).is_some())
}

/// D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED | SAMPLER_HEAP_DIRECTLY_INDEXED.
const HEAP_DIRECTLY_INDEXED: u32 = 0x400 | 0x800;

fn dynamic_heap(sig: Option<&RootSigInner>, heaps: bool) -> bool {
    heaps && sig.is_some_and(|s| s.model.flags & HEAP_DIRECTLY_INDEXED != 0)
}

// SAFETY: as `Core`.
unsafe impl Send for PsoInner {}
// SAFETY: as above.
unsafe impl Sync for PsoInner {}

/// The bytecode of a shader slot (None: no shader).
pub(crate) fn bytecode(b: &D3D12_SHADER_BYTECODE) -> Option<&[u8]> {
    if b.pShaderBytecode.is_null() || b.BytecodeLength == 0 {
        return None;
    }
    // SAFETY: the app passes `BytecodeLength` readable bytes.
    Some(unsafe { std::slice::from_raw_parts(b.pShaderBytecode.cast::<u8>(), b.BytecodeLength) })
}

/// A shader a pipeline state takes: DXBC (SM 5.x and below) or DXIL (SM 6.x), whose bytes
/// travel unchanged to the host (vmmate-dxil translates them with the slot binding model).
/// Anything else is refused here with one log line.
fn check_dxbc(code: &[u8]) -> Result<()> {
    let dxbc = vmmate_dxbc::Container::parse(code).is_ok_and(|c| c.program().is_some());
    if !dxbc && crate::shaderck::dxil_program(code).is_none() {
        once12("pipeline state with a shader that is neither DXBC nor DXIL: refused");
        return Err(E_INVALIDARG.into());
    }
    Ok(())
}

/// Logs a pipeline state the device refused, per call and HRESULT (the stage that refused it
/// logs its own reason first where it has one).
fn pso_refused(call: &str, e: &Error) {
    crate::stats::COUNTS.d12_pso_refused.bump();
    refused12(&format!("{call}: {:#010x}", e.code().0 as u32));
}

/// A pipeline's root signature (ours; another implementation's is none).
fn pso_root_sig(r: &Option<ID3D12RootSignature>) -> Option<Arc<RootSigInner>> {
    r.as_ref()
        .and_then(|r| r.cast_object_ref::<D12RootSig>().ok())
        .map(|r| r.inner.clone())
}

/// A shader's resource table (its DXIL container's `PSV0` part).
fn shader_resources(code: &[u8]) -> Option<Vec<vmmate_d3d12::layout::Used>> {
    let c = vmmate_dxbc::Container::parse(vmmate_gpucmd::slotmap::strip(code)).ok()?;
    vmmate_d3d12::layout::psv_resources(c.chunk(b"PSV0")?.data)
}

/// The registers an SM 4.x / 5.0 DXBC shader declares (`dcl_constant_buffer`, `dcl_sampler`,
/// `dcl_resource*`, `dcl_unordered_access_view*`), one each, in space 0. None: not a DXBC
/// program, SM 5.1 (register ranges and spaces), or a declaration without an immediate register.
fn dxbc_resources(code: &[u8]) -> Option<Vec<vmmate_d3d12::layout::Used>> {
    use vmmate_d3d12::rootsig::RangeKind;
    let c = vmmate_dxbc::Container::parse(vmmate_gpucmd::slotmap::strip(code)).ok()?;
    let program = c.program()?;
    let h = vmmate_dxbc::program_header(program)?;
    if (h.major, h.minor) > (5, 0) {
        return None;
    }
    let mut used = Vec::new();
    for i in vmmate_dxbc::program::decode(program).ok()? {
        let (kind, typed) = match i.op.name {
            "dcl_constant_buffer" => (RangeKind::Cbv, false),
            "dcl_sampler" => (RangeKind::Sampler, false),
            "dcl_resource" | "dcl_resource_raw" | "dcl_resource_structured" => {
                (RangeKind::Srv, false)
            }
            "dcl_unordered_access_view_typed" => (RangeKind::Uav, true),
            "dcl_unordered_access_view_raw" | "dcl_unordered_access_view_structured" => {
                (RangeKind::Uav, false)
            }
            _ => continue,
        };
        let ix = i.operands.first()?.indices.first()?;
        if ix.rel.is_some() {
            return None;
        }
        used.push(vmmate_d3d12::layout::Used {
            kind,
            space: 0,
            lower: u32::try_from(ix.imm).ok()?,
            count: 1,
            typed,
        });
    }
    Some(used)
}

/// Whether the executor numbers typed UAVs apart from raw ones (protocol 1.14; false before
/// a consumer attached, which keeps the shared numbering every consumer binds), and whether
/// it reads heap ranges (protocol 1.19, descriptor heaps).
fn splits_uavs(core: &Core) -> (bool, bool) {
    core.gpu
        .lock()
        .map_or((false, false), |r| (r.splits_uavs(), r.supports_heaps()))
}

/// Per-stage bindings of a pipeline whose shaders bind through a slot map.
pub(crate) type StageBinds = Option<Arc<Vec<vmmate_d3d12::layout::StageBind>>>;

/// `VMMATE_DXIL_NEXT` (read once; logged once when set): `1` also maps identity-layout DXIL
/// shaders whose UAV ranges cross u16 or are unbounded, and unbounded or past-the-slots SRV and
/// sampler arrays outside GS, stream-output and mesh pipelines; `0` turns the register map for
/// UAVs past u15 and those SRV/sampler arrays off (the kill switch: registers bind as they are);
/// `2` is main's old default before the all-on build (UAVs from u16 only, the bisect setting);
/// unset and any other value as `1` since the all-on build (docs/release/all-on-switches.md).
/// Some(next), or None for off (vmmate_d3d12::layout::remap_trigger, docs/designs/dxil.md
/// section 10).
fn dxil_next() -> Option<bool> {
    static MODE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let v = std::env::var("VMMATE_DXIL_NEXT").ok();
        match v.as_deref() {
            Some("1") => log12(
                "VMMATE_DXIL_NEXT=1: UAV ranges across u16 and unbounded or past-the-slots SRV \
                 and sampler arrays (outside GS, stream-output and mesh pipelines) bind through a \
                 register map",
            ),
            Some("0") => {
                log12("VMMATE_DXIL_NEXT=0: no register map for UAVs past u15 or SRV/sampler arrays")
            }
            Some("2") => log12("VMMATE_DXIL_NEXT=2: UAVs from u16 only (main's old default)"),
            _ => {}
        }
        dxil_next_value(v.as_deref())
    })
}

/// [`dxil_next`] for the switch's value.
fn dxil_next_value(v: Option<&str>) -> Option<bool> {
    match v {
        Some("0") => None,
        Some("2") => Some(false),
        _ => Some(true),
    }
}

/// The bytecode a pipeline's `stage` shader is created from, and the stage's own bindings.
/// Under a compact layout (registers past the slots, or spaces other than 0) a DXIL shader
/// carries a register-to-slot map (vmmate_gpucmd::slotmap): from the registers it uses
/// (its PSV0 table), so only those take slots, else from the root signature's layout. A DXBC
/// shader cannot be remapped: its registers bind at their own numbers
/// ([`vmmate_d3d12::layout::identity_binds`]), and it is refused when one is not there. Under a
/// layout that binds registers as they are, a DXIL shader whose UAVs or (when `arrays`)
/// SRV/sampler arrays the slot model cannot place gets the same map
/// ([`vmmate_d3d12::layout::remap_trigger`]).
/// `split_uavs`: the executor binds typed UAVs at slots 16-31 apart from raw ones
/// ([`splits_uavs`]).
/// `arrays`: whether `stage` may take the SRV/sampler array remap
/// ([`vmmate_d3d12::layout::arrays_take_heaps`]).
fn stage_code<'a>(
    code: &'a [u8],
    sig: Option<&RootSigInner>,
    stage: vmmate_d3d12::layout::Stage,
    (split_uavs, heaps): (bool, bool),
    arrays: bool,
) -> Result<(std::borrow::Cow<'a, [u8]>, StageBinds)> {
    check_dxbc(code)?;
    // a root signature whose heaps shaders index directly binds through a slot map too: the
    // executor translates SM 6.6 dynamic resources only with one (d3d12.md 12.20)
    let dynamic = dynamic_heap(sig, heaps);
    let Some(sig) = sig else {
        return Ok((std::borrow::Cow::Borrowed(code), None));
    };
    let used = shader_resources(code);
    let (entries, binds) = if !sig.layout.compact && !dynamic {
        if crate::shaderck::dxil_program(code).is_none() {
            return Ok((std::borrow::Cow::Borrowed(code), None));
        }
        let (Some(u), Some(next)) = (used, dxil_next()) else {
            return Ok((std::borrow::Cow::Borrowed(code), None));
        };
        if !vmmate_d3d12::layout::remap_trigger(&u, next, arrays) {
            return Ok((std::borrow::Cow::Borrowed(code), None));
        }
        match vmmate_d3d12::layout::identity_remap(&sig.model, stage, &u, (split_uavs, heaps), next)
        {
            Ok((binds, map)) => {
                once12(
                    "pipeline: UAVs or arrays the slot model cannot place (space-0 root \
                     signature) bind through a register map",
                );
                (map, Some(Arc::new(binds)))
            }
            Err(why) => {
                let what = if vmmate_d3d12::layout::uav_remap(&u, false) {
                    "UAVs past u15 stay refused"
                } else if vmmate_d3d12::layout::uav_remap(&u, next) {
                    "a UAV array across u16 stays cut at u15"
                } else {
                    "an SRV or sampler array past the slots stays cut at the slot model's room \
                     (refused when it starts past them)"
                };
                once12(&format!(
                    "pipeline: {what}, no whole register map: {why}; registers bind as they are"
                ));
                return Ok((std::borrow::Cow::Borrowed(code), None));
            }
        }
    } else {
        if crate::shaderck::dxil_program(code).is_none() {
            // a DXBC shader carries no register map: its registers bind at their own numbers
            // when the root signature has them there (UE5's compute PSOs)
            let binds = dxbc_resources(code)
                .ok_or_else(|| "not an SM 4.x / 5.0 program".to_string())
                .and_then(|u| vmmate_d3d12::layout::identity_binds(&sig.model, stage, &u));
            return match binds {
                Ok(b) => {
                    once12(
                        "DXBC shader under a root signature with registers past the slots or \
                         register spaces: its registers bind at their own numbers",
                    );
                    Ok((std::borrow::Cow::Borrowed(code), Some(Arc::new(b))))
                }
                Err(why) => {
                    once12(&format!(
                        "DXBC shader under a root signature with registers past the slots or \
                         register spaces: refused ({why})"
                    ));
                    Err(E_INVALIDARG.into())
                }
            };
        }
        match used {
            Some(used) => {
                let (binds, map, bad) = vmmate_d3d12::layout::stage_binds_heaps(
                    &sig.model, stage, &used, split_uavs, heaps,
                );
                for b in &bad {
                    once12(&format!("pipeline: {b}"));
                }
                (map, Some(Arc::new(binds)))
            }
            None => {
                for u in &sig.layout.unsupported {
                    once12(&format!("root signature: {u}"));
                }
                (sig.layout.slot_map(&sig.model, stage), None)
            }
        }
    };
    let mut map: Vec<vmmate_gpucmd::slotmap::Entry> = entries
        .iter()
        .map(|e| vmmate_gpucmd::slotmap::Entry {
            class: e.kind.raw(),
            space: e.space,
            lower: e.lower,
            count: e.count,
            slot: e.slot,
        })
        .collect();
    if map.is_empty() && dynamic {
        // (an empty map attaches nothing: one entry no register uses keeps the slot model)
        map.push(vmmate_gpucmd::slotmap::Entry {
            class: 3,
            space: u32::MAX,
            lower: 0,
            count: 1,
            slot: 0,
        });
    }
    let code = vmmate_gpucmd::slotmap::attach(code, &map)
        .map(std::borrow::Cow::Owned)
        .ok_or_else(|| Error::from(E_INVALIDARG))?;
    Ok((code, binds))
}

/// A graphics pipeline's stream output (`VMMATE_D3D12_SO=1`, `crate::so12`): the last stage
/// before the rasterizer (the geometry shader, else the vertex shader) becomes a D3D11
/// stream-output geometry shader, which the executor runs on its stream-output path into the D3D12
/// targets (vmmate-gpu `so12.rs`). Off, or a declaration this side does not run: the pipeline
/// draws without it (logged once), as before.
///
/// # Safety
/// `d` is the app's description, its pointers valid for the call.
unsafe fn pso_stream_output(
    core: &Core,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    sig: Option<&RootSigInner>,
    split: (bool, bool),
    p: &mut PsoInner,
) -> Result<()> {
    use vmmate_d3d12::layout::{Stage as St, stage_index as si};
    let so = &d.StreamOutput;
    if !crate::so12::enabled() {
        once12("stream output in a PSO: off (VMMATE_D3D12_SO=0): drawn without it");
        return Ok(());
    }
    if so.pSODeclaration.is_null()
        || so.NumEntries > 512
        || so.NumStrides > 4
        || (so.NumStrides != 0 && so.pBufferStrides.is_null())
    {
        return Err(E_INVALIDARG.into());
    }
    // SAFETY: the app passes NumEntries entries and NumStrides strides (bounded above).
    let entries = unsafe { std::slice::from_raw_parts(so.pSODeclaration, so.NumEntries as usize) };
    let strides: &[u32] = match so.NumStrides {
        0 => &[],
        // SAFETY: as above.
        n => unsafe { std::slice::from_raw_parts(so.pBufferStrides, n as usize) },
    };
    let flags = sig.map(|s| s.model.flags);
    match crate::so12::pso(
        flags,
        entries.iter().map(|e| e.Stream),
        bytecode(&d.HS).is_some() || bytecode(&d.DS).is_some(),
    ) {
        crate::so12::Pso::Run => {}
        crate::so12::Pso::Skip(why) => {
            once12(why);
            return Ok(());
        }
        crate::so12::Pso::Invalid(why) => {
            once12(why);
            return Err(E_INVALIDARG.into());
        }
    }
    if !rec(&core.gpu, |r| r.executes_so12()).unwrap_or(false) {
        once12(
            "stream output in a PSO: the GPU executor does not run D3D12 stream output: drawn without it",
        );
        return Ok(());
    }
    let (code, stage) = match (bytecode(&d.GS), bytecode(&d.VS)) {
        (Some(g), _) => (g, St::Geometry),
        (None, Some(v)) => (v, St::Vertex),
        (None, None) => return Err(E_INVALIDARG.into()),
    };
    let geometry = matches!(stage, St::Geometry);
    let (c, b) = stage_code(code, sig, stage, split, false)?;
    let decl: Vec<D3D11_SO_DECLARATION_ENTRY> = entries
        .iter()
        .map(|e| D3D11_SO_DECLARATION_ENTRY {
            Stream: e.Stream,
            SemanticName: e.SemanticName,
            SemanticIndex: e.SemanticIndex,
            StartComponent: e.StartComponent,
            ComponentCount: e.ComponentCount,
            OutputSlot: e.OutputSlot,
        })
        .collect();
    let mut s = None;
    // SAFETY: COM call on our device with the app's declaration, copied.
    unsafe {
        core.d11.CreateGeometryShaderWithStreamOutput(
            &c,
            Some(&decl),
            Some(strides),
            so.RasterizedStream,
            None,
            Some(&mut s),
        )
    }?;
    p.gs = s;
    if geometry {
        p.binds[si(St::Geometry)] = b;
    }
    Ok(())
}

impl PsoInner {
    pub(crate) fn graphics(core: &Core, d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> Result<Self> {
        Self::graphics_inner(core, d, false)
    }

    fn graphics_inner(
        core: &Core,
        d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        mesh: bool,
    ) -> Result<Self> {
        super::validate::graphics(d)?;
        let dev = &core.d11;
        let vs_code = bytecode(&d.VS);
        let sig12 = pso_root_sig(&d.pRootSignature);
        let sig = sig12.as_deref();
        let split = splits_uavs(core);
        let gs_so_or_mesh = mesh || bytecode(&d.GS).is_some() || d.StreamOutput.NumEntries != 0;
        let mut p = PsoInner {
            vs: None,
            ps: None,
            gs: None,
            hs: None,
            ds: None,
            cs: None,
            il: None,
            blend: None,
            raster: None,
            depth: None,
            sample_mask: d.SampleMask,
            compute: false,
            binds: Default::default(),
            mesh: false,
            amp: None,
            dynamic_heap: dynamic_heap(sig, split.1),
            depth_bounds: false,
            sig12: sig12.clone(),
            desc12: pso12_desc(Some(d)),
            id12: std::sync::OnceLock::new(),
            word12: std::sync::OnceLock::new(),
            dxil: all_dxil(&[
                vs_code,
                bytecode(&d.PS),
                bytecode(&d.GS),
                bytecode(&d.HS),
                bytecode(&d.DS),
            ]),
        };
        use vmmate_d3d12::layout::{Stage as St, arrays_take_heaps, stage_index as si};
        // SAFETY: COM calls on our device with bytecode slices from the app's description.
        unsafe {
            if let Some(c) = vs_code {
                let (c, b) = stage_code(
                    c,
                    sig,
                    St::Vertex,
                    split,
                    arrays_take_heaps(St::Vertex, gs_so_or_mesh),
                )?;
                let mut s = None;
                dev.CreateVertexShader(&c, None, Some(&mut s))?;
                p.vs = s;
                p.binds[si(St::Vertex)] = b;
            }
            if let Some(c) = bytecode(&d.PS) {
                let (c, b) = stage_code(
                    c,
                    sig,
                    St::Pixel,
                    split,
                    arrays_take_heaps(St::Pixel, gs_so_or_mesh),
                )?;
                let mut s = None;
                dev.CreatePixelShader(&c, None, Some(&mut s))?;
                p.ps = s;
                p.binds[si(St::Pixel)] = b;
            }
            if let Some(c) = bytecode(&d.GS) {
                let (c, b) = stage_code(
                    c,
                    sig,
                    St::Geometry,
                    split,
                    arrays_take_heaps(St::Geometry, gs_so_or_mesh),
                )?;
                let mut s = None;
                dev.CreateGeometryShader(&c, None, Some(&mut s))?;
                p.gs = s;
                p.binds[si(St::Geometry)] = b;
            }
            // Tessellation: D3D12 takes a hull and a domain shader together (one alone is
            // E_INVALIDARG). A pair this side cannot bind (a register outside its ranges) or
            // the executor cannot run (DXBC phases): the pipeline is created without it, and
            // its patch draws are dropped (never rasterized as triangles).
            match (bytecode(&d.HS), bytecode(&d.DS)) {
                (Some(h), Some(dc)) => {
                    // D3D12: a hull shader requires the patch topology type
                    if d.PrimitiveTopologyType != D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH {
                        refused12("pipeline state: hull shader without the patch topology type");
                        return Err(E_INVALIDARG.into());
                    }
                    let pair = (|| -> Result<_> {
                        let (hc, hb) = stage_code(
                            h,
                            sig,
                            St::Hull,
                            split,
                            arrays_take_heaps(St::Hull, gs_so_or_mesh),
                        )?;
                        let (dcode, db) = stage_code(
                            dc,
                            sig,
                            St::Domain,
                            split,
                            arrays_take_heaps(St::Domain, gs_so_or_mesh),
                        )?;
                        let (mut hs, mut ds) = (None, None);
                        dev.CreateHullShader(&hc, None, Some(&mut hs))?;
                        dev.CreateDomainShader(&dcode, None, Some(&mut ds))?;
                        Ok((hs, hb, ds, db))
                    })();
                    match pair {
                        Ok((hs, hb, ds, db)) => {
                            p.hs = hs;
                            p.ds = ds;
                            p.binds[si(St::Hull)] = hb;
                            p.binds[si(St::Domain)] = db;
                        }
                        Err(_) => once12(
                            "tessellation shaders in a PSO the executor cannot bind: patch draws dropped",
                        ),
                    }
                }
                (None, None) => {}
                _ => {
                    refused12("pipeline state: a hull or a domain shader without the other");
                    return Err(E_INVALIDARG.into());
                }
            }
            if d.StreamOutput.NumEntries != 0 {
                pso_stream_output(core, d, sig, split, &mut p)?;
            }
            let il = &d.InputLayout;
            if let (Some(c), true) = (
                vs_code,
                il.NumElements > 0 && !il.pInputElementDescs.is_null(),
            ) {
                let e = std::slice::from_raw_parts(il.pInputElementDescs, il.NumElements as usize);
                let e11: Vec<D3D11_INPUT_ELEMENT_DESC> = e
                    .iter()
                    .map(|e| D3D11_INPUT_ELEMENT_DESC {
                        SemanticName: e.SemanticName,
                        SemanticIndex: e.SemanticIndex,
                        Format: e.Format,
                        InputSlot: e.InputSlot,
                        AlignedByteOffset: e.AlignedByteOffset,
                        InputSlotClass: D3D11_INPUT_CLASSIFICATION(e.InputSlotClass.0),
                        InstanceDataStepRate: e.InstanceDataStepRate,
                    })
                    .collect();
                let mut l = None;
                dev.CreateInputLayout(&e11, c, Some(&mut l))?;
                p.il = l;
            }
            let b = &d.BlendState;
            let mut bd = D3D11_BLEND_DESC1 {
                AlphaToCoverageEnable: b.AlphaToCoverageEnable,
                IndependentBlendEnable: b.IndependentBlendEnable,
                ..Default::default()
            };
            for (o, i) in bd.RenderTarget.iter_mut().zip(b.RenderTarget.iter()) {
                *o = D3D11_RENDER_TARGET_BLEND_DESC1 {
                    BlendEnable: i.BlendEnable,
                    LogicOpEnable: i.LogicOpEnable,
                    SrcBlend: D3D11_BLEND(i.SrcBlend.0),
                    DestBlend: D3D11_BLEND(i.DestBlend.0),
                    BlendOp: D3D11_BLEND_OP(i.BlendOp.0),
                    SrcBlendAlpha: D3D11_BLEND(i.SrcBlendAlpha.0),
                    DestBlendAlpha: D3D11_BLEND(i.DestBlendAlpha.0),
                    BlendOpAlpha: D3D11_BLEND_OP(i.BlendOpAlpha.0),
                    LogicOp: D3D11_LOGIC_OP(i.LogicOp.0),
                    RenderTargetWriteMask: i.RenderTargetWriteMask,
                };
            }
            let mut bs = None;
            dev.CreateBlendState1(&bd, Some(&mut bs))?;
            p.blend = bs.and_then(|b| b.cast().ok());
            let r = &d.RasterizerState;
            let rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_MODE(r.FillMode.0),
                CullMode: D3D11_CULL_MODE(r.CullMode.0),
                FrontCounterClockwise: r.FrontCounterClockwise,
                DepthBias: r.DepthBias,
                DepthBiasClamp: r.DepthBiasClamp,
                SlopeScaledDepthBias: r.SlopeScaledDepthBias,
                DepthClipEnable: r.DepthClipEnable,
                // D3D12 always scissors
                ScissorEnable: TRUE,
                MultisampleEnable: r.MultisampleEnable,
                AntialiasedLineEnable: r.AntialiasedLineEnable,
            };
            let mut rs_ = None;
            dev.CreateRasterizerState(&rd, Some(&mut rs_))?;
            p.raster = rs_;
            let z = &d.DepthStencilState;
            let op = |o: &D3D12_DEPTH_STENCILOP_DESC| D3D11_DEPTH_STENCILOP_DESC {
                StencilFailOp: D3D11_STENCIL_OP(o.StencilFailOp.0),
                StencilDepthFailOp: D3D11_STENCIL_OP(o.StencilDepthFailOp.0),
                StencilPassOp: D3D11_STENCIL_OP(o.StencilPassOp.0),
                StencilFunc: D3D11_COMPARISON_FUNC(o.StencilFunc.0),
            };
            let zd = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: z.DepthEnable,
                DepthWriteMask: D3D11_DEPTH_WRITE_MASK(z.DepthWriteMask.0),
                DepthFunc: D3D11_COMPARISON_FUNC(z.DepthFunc.0.max(1)),
                StencilEnable: z.StencilEnable,
                StencilReadMask: z.StencilReadMask,
                StencilWriteMask: z.StencilWriteMask,
                FrontFace: op(&z.FrontFace),
                BackFace: op(&z.BackFace),
            };
            let mut zs = None;
            dev.CreateDepthStencilState(&zd, Some(&mut zs))?;
            p.depth = zs;
        }
        if let Some(state) = p.prewarm_state(d)
            && let Ok(mut r) = core.gpu.lock_counted(crate::bstats::Lock::Recorder)
        {
            r.prewarm_pipeline(state);
        }
        Ok(p)
    }

    /// What the executor needs to build this pipeline ahead of its first draw (protocol
    /// 1.10 PrewarmPipeline), or None for one it could not build from the PSO alone: a
    /// geometry, hull or domain shader or stream output (the draw's exact topology is part
    /// of a mesh pipeline), an undefined or patch topology type, or no vertex shader.
    fn prewarm_state(
        &self,
        d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    ) -> Option<vmmate_gpucmd::cmd::PipelineState> {
        if self.gs.is_some()
            || bytecode(&d.HS).is_some()
            || bytecode(&d.DS).is_some()
            || d.StreamOutput.NumEntries != 0
        {
            return None;
        }
        // a D3D11 topology of the type: the executor's pipeline depends only on the class
        let topology = match d.PrimitiveTopologyType {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT => 1,
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE => 2,
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE => 4,
            _ => return None,
        };
        let vs = id_of!(VertexShader, self.vs.as_ref());
        if vs == 0 {
            return None;
        }
        let n = (d.NumRenderTargets as usize).min(8);
        let mut rt_formats = [0u32; 8];
        for (o, f) in rt_formats.iter_mut().zip(&d.RTVFormats[..n]) {
            *o = f.0 as u32;
        }
        Some(vmmate_gpucmd::cmd::PipelineState {
            vs,
            ps: id_of!(PixelShader, self.ps.as_ref()),
            input_layout: id_of!(InputLayout, self.il.as_ref()),
            blend: id_of!(BlendState, self.blend.as_ref()),
            rasterizer: id_of!(RasterizerState, self.raster.as_ref()),
            depth_stencil: id_of!(DepthStencilState, self.depth.as_ref()),
            topology,
            sample_mask: self.sample_mask,
            rt_formats,
            depth_format: d.DSVFormat.0 as u32,
            sample_count: d.SampleDesc.Count.max(1),
        })
    }

    /// A mesh pipeline (VMMATE_D3D12_MESH, d3d12-mesh.md): the pixel shader and the fixed
    /// function state as a graphics pipeline, the mesh shader in the vertex slot (D2) and the
    /// amplification shader's id. DXIL only. A pixel shader input the mesh shader does not
    /// write is E_INVALIDARG (D9), as is a consumer without mesh pipelines (refused as before).
    pub(crate) fn mesh(core: &Core, m: &super::stream::MeshPso) -> Result<Self> {
        use vmmate_d3d12::layout::{Stage as St, stage_index as si};
        let ms = bytecode(&m.ms).ok_or(Error::from(E_INVALIDARG))?;
        let amp = bytecode(&m.amp);
        if std::iter::once(ms)
            .chain(amp)
            .any(|c| crate::shaderck::dxil_program(c).is_none())
        {
            once12("mesh pipeline with a mesh or amplification shader that is not DXIL: refused");
            return Err(E_INVALIDARG.into());
        }
        if let Some(ps) = bytecode(&m.g.PS)
            && let vmmate_d3d12::mesh::Link::Missing { semantic, index } =
                vmmate_d3d12::mesh::link_pixel(ms, ps)
        {
            log12(&format!(
                "mesh pipeline: the pixel shader reads {semantic}{index}, which the mesh shader does not write: E_INVALIDARG"
            ));
            return Err(E_INVALIDARG.into());
        }
        let mut p = Self::graphics_inner(core, &m.g, true)?;
        let sig = pso_root_sig(&m.g.pRootSignature);
        let sig = sig.as_deref();
        let split = splits_uavs(core);
        let (ms, mb) = stage_code(ms, sig, St::Mesh, split, false)?;
        let amp = amp
            .map(|c| stage_code(c, sig, St::Amplification, split, false))
            .transpose()?;
        let dev: &ID3D11Device = &core.d11;
        let Some((vs, amp_shader)) =
            crate::com::mesh_shaders(dev, &ms, amp.as_ref().map(|a| &*a.0))
        else {
            once12("mesh pipeline: the executor draws no mesh pipelines: refused");
            return Err(E_INVALIDARG.into());
        };
        p.vs = Some(vs);
        p.mesh = true;
        p.amp = amp_shader;
        p.binds[si(St::Mesh)] = mb;
        if let Some((_, ab)) = amp {
            p.binds[si(St::Amplification)] = ab;
        }
        Ok(p)
    }

    pub(crate) fn compute(core: &Core, d: &D3D12_COMPUTE_PIPELINE_STATE_DESC) -> Result<Self> {
        let c = bytecode(&d.CS).ok_or_else(|| {
            refused12("pipeline state: compute without a compute shader");
            Error::from(E_INVALIDARG)
        })?;
        super::validate::compute(d)?;
        let dxil = all_dxil(&[Some(c)]);
        let sig = pso_root_sig(&d.pRootSignature);
        let (c, b) = stage_code(
            c,
            sig.as_deref(),
            vmmate_d3d12::layout::Stage::Compute,
            splits_uavs(core),
            true,
        )?;
        let mut binds: [StageBinds; vmmate_d3d12::layout::STAGE_COUNT] = Default::default();
        binds[vmmate_d3d12::layout::stage_index(vmmate_d3d12::layout::Stage::Compute)] = b;
        let mut s = None;
        // SAFETY: COM call on our device with the app's bytecode.
        unsafe { core.d11.CreateComputeShader(&c, None, Some(&mut s)) }?;
        if let Ok(mut r) = core.gpu.lock_counted(crate::bstats::Lock::Recorder) {
            r.prewarm_compute(id_of!(ComputeShader, s.as_ref()));
        }
        Ok(PsoInner {
            vs: None,
            ps: None,
            gs: None,
            hs: None,
            ds: None,
            cs: s,
            il: None,
            blend: None,
            raster: None,
            depth: None,
            sample_mask: u32::MAX,
            compute: true,
            binds,
            mesh: false,
            amp: None,
            dynamic_heap: dynamic_heap(sig.as_deref(), splits_uavs(core).1),
            depth_bounds: false,
            dxil,
            sig12: sig.clone(),
            desc12: pso12_desc(None),
            id12: std::sync::OnceLock::new(),
            word12: std::sync::OnceLock::new(),
        })
    }
}

#[implement(ID3D12PipelineState)]
pub(crate) struct D12Pso {
    device: ID3D12Device,
    pub(crate) inner: Arc<PsoInner>,
    /// The canonical description's digest (pipelib.rs; only with
    /// VMMATE_D3D12_PIPELINE_LIBRARY on (the default)): what a pipeline library stores for it.
    pub(crate) digest: Option<[u8; 32]>,
    private: Private,
}

impl D12Pso {
    /// A pipeline state object with its null out-pointer guard (GetCachedBlob,
    /// `retval_guards`).
    fn com(device: ID3D12Device, p: PsoInner, digest: Option<[u8; 32]>) -> ID3D12PipelineState {
        let pso = ID3D12PipelineState::from(D12Pso {
            device,
            inner: Arc::new(p),
            digest,
            private: Private::default(),
        });
        crate::com::retval_guards::install_D12Pso(&pso);
        pso
    }
}

/// The most descriptors one CopyDescriptors call moves: the largest shader-visible heap
/// (D3D12's 1,000,000 CBV/SRV/UAV descriptors), rounded up.
const MAX_DESC_COPY: usize = 1 << 20;

/// The `k`th descriptor handle from `base`, or None when it would wrap around.
fn nth_handle(base: usize, k: usize) -> Option<usize> {
    k.checked_mul(DESC_INC as usize)?.checked_add(base)
}

/// The SRV description's format (0 without one).
fn desc_format_srv(d: *const D3D12_SHADER_RESOURCE_VIEW_DESC) -> u32 {
    // SAFETY: valid or null (API contract).
    unsafe { d.as_ref() }.map_or(0, |d| d.Format.0 as u32)
}

/// A buffer view's bytes in its upload-heap buffer `r`: [D3D12 address, offset, length]
/// from (first element, elements, stride), clamped to the buffer (app numbers, u64 math
/// saturating); None (no description, or an unknown stride): the whole buffer.
pub(crate) fn view_bytes(r: &ResInner, b: Option<(u64, u64, u32)>) -> [u64; 3] {
    let w = r.desc.Width;
    match b {
        Some((first, n, stride)) if stride != 0 => {
            let off = first.saturating_mul(u64::from(stride)).min(w);
            let len = n.saturating_mul(u64::from(stride)).min(w - off);
            [r.va, off, len]
        }
        _ => [r.va, 0, w],
    }
}

#[cfg(test)]
mod dxil_next_tests {
    #[test]
    fn dxil_next_is_on_unless_exactly_zero_since_the_all_on_build() {
        assert_eq!(super::dxil_next_value(None), Some(true));
        assert_eq!(super::dxil_next_value(Some("1")), Some(true));
        assert_eq!(super::dxil_next_value(Some("0")), None, "the kill switch");
        assert_eq!(
            super::dxil_next_value(Some("2")),
            Some(false),
            "main's old default, the bisect setting"
        );
    }
}
