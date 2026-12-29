//! D3D11.2-11.4: ID3D11Device2-5, ID3D11DeviceContext2-4 and ID3D11Fence.
//!
//! Apps such as Paint.NET 5 query their D3D11 device for ID3D11Device5 and fail if only
//! ID3D11Device1 is implemented. The newer interfaces are
//! mostly the D3D11.1 objects under a newer description:
//! - the `*1` creation methods (textures with a layout, views with a plane slice, queries with a
//!   context type, rasterizer states with conservative rasterization) take only what the device
//!   supports (undefined layout, the plane a planar view format already selects, conservative
//!   rasterization off: the tier CheckFeatureSupport reports is 0) and create the D3D11.1 object;
//!   the objects answer the newer interfaces and their `GetDesc1`;
//! - fences are `d3d12::FenceInner` (D3D12's fence machinery). ID3D11DeviceContext4::Signal sets
//!   the value once the GPU finished the work submitted before it (the device's EventWaiter, as
//!   IDXGIDevice3::EnqueueSetEvent); Wait returns at once for the device's own fence, whose
//!   signalling work is already ahead in the device's one queue. Shared fences
//!   (`VMMATE_D3D_SHARED_FENCE=1`, `com/shared.rs`) may be signalled by another device: Wait
//!   blocks until a value already issued there completes;
//! - tiled resources stay unsupported (tier 0; the tile methods are `nyi`), as do cross-adapter
//!   fences and hardware content protection.

use super::*;

/// D3D11_FENCE_FLAG_SHARED.
const FENCE_SHARED: u32 = 0x2;
/// D3D11_FENCE_FLAG_SHARED_CROSS_ADAPTER.
const FENCE_SHARED_CROSS_ADAPTER: u32 = 0x4;
/// Every D3D11_FENCE_FLAG bit (NONE, SHARED, SHARED_CROSS_ADAPTER, NON_MONITORED).
const FENCE_FLAGS: u32 = 0x2 | 0x4 | 0x8;

/// The longest a D3D11 Wait blocks for a value issued on another device: GPU work completes
/// well within it, while a stale `issued` (a CPU Signal lowered the fence below a value signalled
/// earlier) costs at most this once, instead of null_wait_ms (10 s, 120 s with PROGRESS).
pub(crate) const SHARED_WAIT_MS: u64 = 1000;

/// An ID3D11Fence (ID3D11Device5::CreateFence).
#[implement(ID3D11Fence)]
pub struct Fence {
    device: ID3D11Device,
    pub(crate) inner: Arc<d3d12::FenceInner>,
    /// Created with D3D11_FENCE_FLAG_SHARED, or opened from an NT handle.
    shared: bool,
    pub(super) private: Private,
}

impl Fence_Impl {
    pub(super) fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    /// Only a shared fence has a handle (CreateFence takes the SHARED flag only with
    /// `VMMATE_D3D_SHARED_FENCE=1`). dwAccess is documented as GENERIC_ALL only; other values are
    /// not refused.
    pub(super) fn create_shared_handle(
        &self,
        attributes: *const windows::Win32::Security::SECURITY_ATTRIBUTES,
        _access: u32,
        name: &PCWSTR,
    ) -> Result<HANDLE> {
        if !self.shared {
            return Err(E_INVALIDARG.into());
        }
        shared::share_fence(&self.inner, attributes, name)
    }
    pub(super) fn get_completed_value(&self) -> u64 {
        self.inner.completed.load(Ordering::Acquire)
    }
    pub(super) fn set_event_on_completion(&self, value: u64, event: HANDLE) -> Result<()> {
        self.inner.set_event_on_completion(value, event)
    }
}

/// D3D11_SHADER_RESOURCE_VIEW_DESC1 / RENDER_TARGET / UNORDERED_ACCESS: dimension 4 is TEXTURE2D,
/// 5 TEXTURE2DARRAY in all three (the only dimensions with a plane slice).
const DIM_TEX2D: i32 = 4;
const DIM_TEX2D_ARRAY: i32 = 5;

/// The DXGI format of `res` when it is a 2D texture.
fn tex2d_format(res: &ID3D11Resource) -> Option<u32> {
    res.cast_object_ref::<Texture2D>()
        .ok()
        .map(|t| t.desc.Format.0 as u32)
}

/// Whether a view of `view_format` on `res` may name `plane`: the plane its format selects on a
/// planar texture (planar::view_plane), plane 0 otherwise.
fn plane_ok(res: Option<&ID3D11Resource>, view_format: DXGI_FORMAT, plane: u32) -> bool {
    match res.and_then(tex2d_format) {
        Some(f) if crate::planar::is_planar(f) => {
            crate::planar::view_plane(f, view_format.0 as u32) == Some(plane)
        }
        _ => plane == 0,
    }
}

/// The plane a view of `view_format` on `res` reads (GetDesc1).
fn plane_of(res: &ID3D11Resource, view_format: DXGI_FORMAT) -> u32 {
    tex2d_format(res)
        .filter(|&f| crate::planar::is_planar(f))
        .and_then(|f| crate::planar::view_plane(f, view_format.0 as u32))
        .unwrap_or(0)
}

/// Copies the first `size_of::<To>()` bytes of a description union (the members other than the
/// 2D texture ones have the same layout in the D3D11.1 and D3D11.3 descriptions).
fn union_prefix<From: Copy, To: Copy>(from: &From) -> To {
    const { assert!(size_of::<To>() <= size_of::<From>()) };
    // SAFETY: both are plain C unions of u32 fields; To fits in From (checked above).
    unsafe { std::ptr::read_unaligned(from as *const From as *const To) }
}

/// The inverse of [`union_prefix`]: `to` keeps its tail (the plane slice, set by the caller).
fn union_into<From: Copy, To: Copy>(from: &From, to: &mut To) {
    const { assert!(size_of::<From>() <= size_of::<To>()) };
    // SAFETY: as above; From fits in To.
    unsafe { std::ptr::write_unaligned(to as *mut To as *mut From, *from) };
}

impl Device_Impl {
    // ---- ID3D11Device2
    pub(super) fn get_immediate_context2(&self, out: OutRef<ID3D11DeviceContext2>) {
        if let Some(c) = self.immediate().and_then(|c| c.cast().ok()) {
            let _ = out.write(Some(c));
        }
    }
    pub(super) fn create_deferred_context2(
        &self,
        flags: u32,
        out: OutRef<ID3D11DeviceContext2>,
    ) -> Result<()> {
        out.write(Some(self.new_deferred(flags)?.cast()?))
    }
    /// Tiled resources are not supported (tier 0): a resource has no tiling, as Windows answers
    /// for an untiled one.
    #[allow(clippy::too_many_arguments, reason = "the COM method's parameter list")]
    pub(super) fn get_resource_tiling(
        &self,
        _res: Ref<ID3D11Resource>,
        ntiles: *mut u32,
        packed: *mut D3D11_PACKED_MIP_DESC,
        shape: *mut D3D11_TILE_SHAPE,
        nsub: *mut u32,
        _first: u32,
        _subs: *mut D3D11_SUBRESOURCE_TILING,
    ) {
        // SAFETY: optional out pointers per API.
        unsafe {
            if let Some(n) = ntiles.as_mut() {
                *n = 0;
            }
            if let Some(p) = packed.as_mut() {
                *p = D3D11_PACKED_MIP_DESC::default();
            }
            if let Some(s) = shape.as_mut() {
                *s = D3D11_TILE_SHAPE::default();
            }
            if let Some(n) = nsub.as_mut() {
                *n = 0;
            }
        }
    }
    pub(super) fn check_multisample_quality_levels1(
        &self,
        f: DXGI_FORMAT,
        count: u32,
        flags: u32,
    ) -> Result<u32> {
        match flags {
            0 => self.check_multisample_quality_levels(f, count),
            // D3D11_CHECK_MULTISAMPLE_QUALITY_LEVELS_TILED_RESOURCE: no tiled resources
            1 => Ok(0),
            _ => Err(E_INVALIDARG.into()),
        }
    }

    // ---- ID3D11Device3
    pub(super) fn create_texture2_d1(
        &self,
        d: *const D3D11_TEXTURE2D_DESC1,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Texture2D1>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let d1 = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        // only the driver's own layout (row-major / 64K swizzle need tiled or mapped-default
        // texture support, which the device does not report)
        if d1.TextureLayout != D3D11_TEXTURE_LAYOUT_UNDEFINED {
            return Err(E_INVALIDARG.into());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: d1.Width,
            Height: d1.Height,
            MipLevels: d1.MipLevels,
            ArraySize: d1.ArraySize,
            Format: d1.Format,
            SampleDesc: d1.SampleDesc,
            Usage: d1.Usage,
            BindFlags: d1.BindFlags,
            CPUAccessFlags: d1.CPUAccessFlags,
            MiscFlags: d1.MiscFlags,
        };
        if out.is_null() {
            return self.create_texture2_d(&desc, init, OutRef::default());
        }
        let mut t: Option<ID3D11Texture2D> = None;
        self.create_texture2_d(&desc, init, OutRef::from(&mut t))?;
        out.write(t.map(|t| t.cast()).transpose()?)
    }
    pub(super) fn create_texture3_d1(
        &self,
        d: *const D3D11_TEXTURE3D_DESC1,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Texture3D1>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let d1 = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if d1.TextureLayout != D3D11_TEXTURE_LAYOUT_UNDEFINED {
            return Err(E_INVALIDARG.into());
        }
        let desc = D3D11_TEXTURE3D_DESC {
            Width: d1.Width,
            Height: d1.Height,
            Depth: d1.Depth,
            MipLevels: d1.MipLevels,
            Format: d1.Format,
            Usage: d1.Usage,
            BindFlags: d1.BindFlags,
            CPUAccessFlags: d1.CPUAccessFlags,
            MiscFlags: d1.MiscFlags,
        };
        if out.is_null() {
            return self.create_texture3_d(&desc, init, OutRef::default());
        }
        let mut t: Option<ID3D11Texture3D> = None;
        self.create_texture3_d(&desc, init, OutRef::from(&mut t))?;
        out.write(t.map(|t| t.cast()).transpose()?)
    }
    pub(super) fn create_rasterizer_state2(
        &self,
        d: *const D3D11_RASTERIZER_DESC2,
        out: OutRef<ID3D11RasterizerState2>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let d2 = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        // conservative rasterization tier 0 (D3D11_OPTIONS2)
        if d2.ConservativeRaster != D3D11_CONSERVATIVE_RASTERIZATION_MODE_OFF {
            return Err(E_INVALIDARG.into());
        }
        let d1 = D3D11_RASTERIZER_DESC1 {
            FillMode: d2.FillMode,
            CullMode: d2.CullMode,
            FrontCounterClockwise: d2.FrontCounterClockwise,
            DepthBias: d2.DepthBias,
            DepthBiasClamp: d2.DepthBiasClamp,
            SlopeScaledDepthBias: d2.SlopeScaledDepthBias,
            DepthClipEnable: d2.DepthClipEnable,
            ScissorEnable: d2.ScissorEnable,
            MultisampleEnable: d2.MultisampleEnable,
            AntialiasedLineEnable: d2.AntialiasedLineEnable,
            ForcedSampleCount: d2.ForcedSampleCount,
        };
        if out.is_null() {
            return self.create_rasterizer_state1(&d1, OutRef::default());
        }
        let mut s: Option<ID3D11RasterizerState1> = None;
        self.create_rasterizer_state1(&d1, OutRef::from(&mut s))?;
        out.write(s.map(|s| s.cast()).transpose()?)
    }
    pub(super) fn create_shader_resource_view1(
        &self,
        res: Ref<ID3D11Resource>,
        d: *const D3D11_SHADER_RESOURCE_VIEW_DESC1,
        out: OutRef<ID3D11ShaderResourceView1>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let desc = match unsafe { d.as_ref() } {
            None => None,
            Some(d1) => {
                let mut d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: d1.Format,
                    ViewDimension: d1.ViewDimension,
                    ..Default::default()
                };
                // SAFETY: the union member the dimension names.
                let plane = unsafe {
                    match d1.ViewDimension.0 {
                        DIM_TEX2D => {
                            let t = d1.Anonymous.Texture2D;
                            d.Anonymous.Texture2D = D3D11_TEX2D_SRV {
                                MostDetailedMip: t.MostDetailedMip,
                                MipLevels: t.MipLevels,
                            };
                            t.PlaneSlice
                        }
                        DIM_TEX2D_ARRAY => {
                            let t = d1.Anonymous.Texture2DArray;
                            d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                                MostDetailedMip: t.MostDetailedMip,
                                MipLevels: t.MipLevels,
                                FirstArraySlice: t.FirstArraySlice,
                                ArraySize: t.ArraySize,
                            };
                            t.PlaneSlice
                        }
                        _ => {
                            d.Anonymous = union_prefix(&d1.Anonymous);
                            0
                        }
                    }
                };
                if !plane_ok(res.as_ref(), d1.Format, plane) {
                    return Err(E_INVALIDARG.into());
                }
                Some(d)
            }
        };
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        if out.is_null() {
            return self.create_shader_resource_view(res, dp, OutRef::default());
        }
        let mut v: Option<ID3D11ShaderResourceView> = None;
        self.create_shader_resource_view(res, dp, OutRef::from(&mut v))?;
        out.write(v.map(|v| v.cast()).transpose()?)
    }
    pub(super) fn create_render_target_view1(
        &self,
        res: Ref<ID3D11Resource>,
        d: *const D3D11_RENDER_TARGET_VIEW_DESC1,
        out: OutRef<ID3D11RenderTargetView1>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let desc = match unsafe { d.as_ref() } {
            None => None,
            Some(d1) => {
                let mut d = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: d1.Format,
                    ViewDimension: d1.ViewDimension,
                    ..Default::default()
                };
                // SAFETY: the union member the dimension names.
                let plane = unsafe {
                    match d1.ViewDimension.0 {
                        DIM_TEX2D => {
                            let t = d1.Anonymous.Texture2D;
                            d.Anonymous.Texture2D = D3D11_TEX2D_RTV {
                                MipSlice: t.MipSlice,
                            };
                            t.PlaneSlice
                        }
                        DIM_TEX2D_ARRAY => {
                            let t = d1.Anonymous.Texture2DArray;
                            d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_RTV {
                                MipSlice: t.MipSlice,
                                FirstArraySlice: t.FirstArraySlice,
                                ArraySize: t.ArraySize,
                            };
                            t.PlaneSlice
                        }
                        _ => {
                            d.Anonymous = union_prefix(&d1.Anonymous);
                            0
                        }
                    }
                };
                if !plane_ok(res.as_ref(), d1.Format, plane) {
                    return Err(E_INVALIDARG.into());
                }
                Some(d)
            }
        };
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        if out.is_null() {
            return self.create_render_target_view(res, dp, OutRef::default());
        }
        let mut v: Option<ID3D11RenderTargetView> = None;
        self.create_render_target_view(res, dp, OutRef::from(&mut v))?;
        out.write(v.map(|v| v.cast()).transpose()?)
    }
    pub(super) fn create_unordered_access_view1(
        &self,
        res: Ref<ID3D11Resource>,
        d: *const D3D11_UNORDERED_ACCESS_VIEW_DESC1,
        out: OutRef<ID3D11UnorderedAccessView1>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let desc = match unsafe { d.as_ref() } {
            None => None,
            Some(d1) => {
                let mut d = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: d1.Format,
                    ViewDimension: d1.ViewDimension,
                    ..Default::default()
                };
                // SAFETY: the union member the dimension names.
                let plane = unsafe {
                    match d1.ViewDimension.0 {
                        DIM_TEX2D => {
                            let t = d1.Anonymous.Texture2D;
                            d.Anonymous.Texture2D = D3D11_TEX2D_UAV {
                                MipSlice: t.MipSlice,
                            };
                            t.PlaneSlice
                        }
                        DIM_TEX2D_ARRAY => {
                            let t = d1.Anonymous.Texture2DArray;
                            d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_UAV {
                                MipSlice: t.MipSlice,
                                FirstArraySlice: t.FirstArraySlice,
                                ArraySize: t.ArraySize,
                            };
                            t.PlaneSlice
                        }
                        _ => {
                            d.Anonymous = union_prefix(&d1.Anonymous);
                            0
                        }
                    }
                };
                if !plane_ok(res.as_ref(), d1.Format, plane) {
                    return Err(E_INVALIDARG.into());
                }
                Some(d)
            }
        };
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        if out.is_null() {
            return self.create_unordered_access_view(res, dp, OutRef::default());
        }
        let mut v: Option<ID3D11UnorderedAccessView> = None;
        self.create_unordered_access_view(res, dp, OutRef::from(&mut v))?;
        out.write(v.map(|v| v.cast()).transpose()?)
    }
    pub(super) fn create_query1(
        &self,
        d: *const D3D11_QUERY_DESC1,
        out: OutRef<ID3D11Query1>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let d1 = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        // D3D11_CONTEXT_TYPE_ALL..VIDEO: one queue does all (GetDesc1 says ALL)
        if !(0..=4).contains(&d1.ContextType.0) {
            return Err(E_INVALIDARG.into());
        }
        let desc = D3D11_QUERY_DESC {
            Query: d1.Query,
            MiscFlags: d1.MiscFlags,
        };
        if out.is_null() {
            return self.create_query(&desc, OutRef::default());
        }
        let mut q: Option<ID3D11Query> = None;
        self.create_query(&desc, OutRef::from(&mut q))?;
        out.write(q.map(|q| q.cast()).transpose()?)
    }
    pub(super) fn get_immediate_context3(&self, out: OutRef<ID3D11DeviceContext3>) {
        if let Some(c) = self.immediate().and_then(|c| c.cast().ok()) {
            let _ = out.write(Some(c));
        }
    }
    pub(super) fn create_deferred_context3(
        &self,
        flags: u32,
        out: OutRef<ID3D11DeviceContext3>,
    ) -> Result<()> {
        out.write(Some(self.new_deferred(flags)?.cast()?))
    }

    // ---- ID3D11Device4: the device is never removed, so no event is ever set; cookies are
    // handed out for Unregister.
    pub(super) fn register_device_removed_event(&self, event: HANDLE) -> Result<u32> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        if event.0.is_null() || event.is_invalid() {
            return Err(E_INVALIDARG.into());
        }
        Ok(NEXT.fetch_add(1, Ordering::Relaxed))
    }
    pub(super) fn unregister_device_removed(&self, _cookie: u32) {}

    // ---- ID3D11Device5
    pub(super) fn create_fence(
        &self,
        initial: u64,
        flags: D3D11_FENCE_FLAG,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if !pp.is_null() {
            // SAFETY: out pointer per API.
            unsafe { *pp = std::ptr::null_mut() };
        }
        let flags = flags.0 as u32;
        if flags & !FENCE_FLAGS != 0 || riid.is_null() || pp.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // no cross-adapter fences (one adapter); shared ones only within the process and with
        // the switch: refused up front rather than a fence whose CreateSharedHandle fails later
        if flags & FENCE_SHARED_CROSS_ADAPTER != 0
            || (flags & FENCE_SHARED != 0 && !shared::shared_fence_on())
        {
            return Err(E_INVALIDARG.into());
        }
        self.fence_object(
            Arc::new(d3d12::FenceInner::new(initial)),
            flags & FENCE_SHARED != 0,
            riid,
            pp,
        )
    }
    /// A fence object of this device over `inner` (a new fence, or a shared one opened).
    fn fence_object(
        &self,
        inner: Arc<d3d12::FenceInner>,
        shared: bool,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let f: ID3D11Fence = Fence {
            device: self.me(),
            inner,
            shared,
            private: Private::default(),
        }
        .into();
        // a null CreateSharedHandle out pointer (`retval_guards`)
        super::retval_guards::install_Fence(&f);
        // SAFETY: riid/pp from the caller (checked non-null).
        unsafe { f.query(riid, pp) }.ok()
    }
    /// OpenSharedFence: a fence object of this device over the shared fence (D3D11's or
    /// D3D12's) NT handle `h` names, with `VMMATE_D3D_SHARED_FENCE=1`; E_INVALIDARG otherwise.
    pub(super) fn open_shared_fence(
        &self,
        h: HANDLE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        if !pp.is_null() {
            // SAFETY: out pointer per API.
            unsafe { *pp = std::ptr::null_mut() };
        }
        if !shared::shared_fence_on() || riid.is_null() || pp.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let inner = shared::open_fence(h)?;
        self.fence_object(inner, true, riid, pp)
    }

    /// ID3D11DeviceContext4::Signal on the immediate context: `fence` reaches `value` once the
    /// GPU finished the work submitted so far (at once without an executor or when it has).
    pub(super) fn signal_fence(&self, fence: &Arc<d3d12::FenceInner>, value: u64) {
        // a Wait on another device for this value now knows the signal will come
        fence.issued.fetch_max(value, Ordering::AcqRel);
        let (target, done) = rec(&self.gpu, |r| {
            r.flush();
            (r.work_fence(), r.completed_fence())
        })
        .unwrap_or((0, u64::MAX));
        match self.fence_wait {
            Some(wait) if done < target => {
                self.events
                    .push_done(wait, target, Done::Fence(fence.clone(), value));
            }
            _ => fence.complete(value),
        }
    }
}

impl Context_Impl {
    // ---- ID3D11DeviceContext2 (tile methods: nyi; tiled resources tier 0)
    pub(super) fn is_annotation_enabled(&self) -> BOOL {
        // no capture tool listens (ID3DUserDefinedAnnotation::GetStatus says the same)
        false.into()
    }
    pub(super) fn set_marker_int(&self, _label: &PCWSTR, _data: i32) {}
    pub(super) fn begin_event_int(&self, _label: &PCWSTR, _data: i32) {}

    // ---- ID3D11DeviceContext3
    /// Flush1: a flush; an event is set once the GPU finished (IDXGIDevice3::EnqueueSetEvent).
    pub(super) fn flush1(&self, _ty: D3D11_CONTEXT_TYPE, event: HANDLE) {
        self.flush();
        if !event.0.is_null()
            && !event.is_invalid()
            && let Ok(d) = self.device.cast_object_ref::<Device>()
        {
            let _ = d.enqueue_set_event(event);
        }
    }
    pub(super) fn set_hardware_protection_state(&self, _on: BOOL) {}
    pub(super) fn get_hardware_protection_state(&self, on: *mut BOOL) {
        // SAFETY: optional out pointer per API.
        if let Some(on) = unsafe { on.as_mut() } {
            *on = false.into();
        }
    }

    // ---- ID3D11DeviceContext4
    pub(super) fn signal(&self, fence: Ref<ID3D11Fence>, value: u64) -> Result<()> {
        let f = fence
            .as_ref()
            .and_then(|f| f.cast_object_ref::<Fence>().ok())
            .ok_or(Error::from(E_INVALIDARG))?;
        let d = self
            .device
            .cast_object_ref::<Device>()
            .map_err(|_| Error::from(E_FAIL))?;
        d.signal_fence(&f.inner, value);
        Ok(())
    }
    /// The device's one queue runs in submission order, so for a fence only this device signals
    /// the signal a wait names is ahead of everything recorded after it. A shared fence may be
    /// signalled by another device (its own queue): a value issued there but not completed is
    /// waited for here, before this context records more (at most [`SHARED_WAIT_MS`]). A value
    /// nobody issued yet is not waited for (a later signal on
    /// this thread would deadlock): logged once.
    pub(super) fn wait(&self, fence: Ref<ID3D11Fence>, value: u64) -> Result<()> {
        let f = fence
            .as_ref()
            .and_then(|f| f.cast_object_ref::<Fence>().ok())
            .ok_or(Error::from(E_INVALIDARG))?;
        let inner = &f.inner;
        if inner.share_serial.get().is_none() || inner.completed.load(Ordering::Acquire) >= value {
            return Ok(());
        }
        if inner.issued.load(Ordering::Acquire) >= value {
            inner.wait(value, SHARED_WAIT_MS);
        } else {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log_line(
                    "ID3D11DeviceContext4::Wait on a shared fence for a value not signalled yet: not waited for",
                );
            }
        }
        Ok(())
    }
}

/// The D3D11.3 descriptions of the resources, views, queries and rasterizer states.
impl Texture2D_Impl {
    pub(super) fn get_desc1(&self, d: *mut D3D11_TEXTURE2D_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        if let Some(d) = unsafe { d.as_mut() } {
            let s = &self.desc;
            *d = D3D11_TEXTURE2D_DESC1 {
                Width: s.Width,
                Height: s.Height,
                MipLevels: s.MipLevels,
                ArraySize: s.ArraySize,
                Format: s.Format,
                SampleDesc: s.SampleDesc,
                Usage: s.Usage,
                BindFlags: s.BindFlags,
                CPUAccessFlags: s.CPUAccessFlags,
                MiscFlags: s.MiscFlags,
                TextureLayout: D3D11_TEXTURE_LAYOUT_UNDEFINED,
            };
        }
    }
}

impl Texture3D_Impl {
    pub(super) fn get_desc1(&self, d: *mut D3D11_TEXTURE3D_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        if let Some(d) = unsafe { d.as_mut() } {
            let s = &self.desc;
            *d = D3D11_TEXTURE3D_DESC1 {
                Width: s.Width,
                Height: s.Height,
                Depth: s.Depth,
                MipLevels: s.MipLevels,
                Format: s.Format,
                Usage: s.Usage,
                BindFlags: s.BindFlags,
                CPUAccessFlags: s.CPUAccessFlags,
                MiscFlags: s.MiscFlags,
                TextureLayout: D3D11_TEXTURE_LAYOUT_UNDEFINED,
            };
        }
    }
}

impl Srv_Impl {
    pub(super) fn get_desc1(&self, out: *mut D3D11_SHADER_RESOURCE_VIEW_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        let mut d = D3D11_SHADER_RESOURCE_VIEW_DESC::default();
        self.get_desc(&mut d);
        let plane = self.resource.with(|r| plane_of(r, d.Format)).unwrap_or(0);
        *out = D3D11_SHADER_RESOURCE_VIEW_DESC1 {
            Format: d.Format,
            ViewDimension: d.ViewDimension,
            ..Default::default()
        };
        // SAFETY: the union member the dimension names.
        unsafe {
            match d.ViewDimension.0 {
                DIM_TEX2D => {
                    let t = d.Anonymous.Texture2D;
                    out.Anonymous.Texture2D = D3D11_TEX2D_SRV1 {
                        MostDetailedMip: t.MostDetailedMip,
                        MipLevels: t.MipLevels,
                        PlaneSlice: plane,
                    };
                }
                DIM_TEX2D_ARRAY => {
                    let t = d.Anonymous.Texture2DArray;
                    out.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV1 {
                        MostDetailedMip: t.MostDetailedMip,
                        MipLevels: t.MipLevels,
                        FirstArraySlice: t.FirstArraySlice,
                        ArraySize: t.ArraySize,
                        PlaneSlice: plane,
                    };
                }
                _ => union_into(&d.Anonymous, &mut out.Anonymous),
            }
        }
    }
}

impl Rtv_Impl {
    pub(super) fn get_desc1(&self, out: *mut D3D11_RENDER_TARGET_VIEW_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        let mut d = D3D11_RENDER_TARGET_VIEW_DESC::default();
        self.get_desc(&mut d);
        let plane = self.resource.with(|r| plane_of(r, d.Format)).unwrap_or(0);
        *out = D3D11_RENDER_TARGET_VIEW_DESC1 {
            Format: d.Format,
            ViewDimension: d.ViewDimension,
            ..Default::default()
        };
        // SAFETY: the union member the dimension names.
        unsafe {
            match d.ViewDimension.0 {
                DIM_TEX2D => {
                    out.Anonymous.Texture2D = D3D11_TEX2D_RTV1 {
                        MipSlice: d.Anonymous.Texture2D.MipSlice,
                        PlaneSlice: plane,
                    };
                }
                DIM_TEX2D_ARRAY => {
                    let t = d.Anonymous.Texture2DArray;
                    out.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_RTV1 {
                        MipSlice: t.MipSlice,
                        FirstArraySlice: t.FirstArraySlice,
                        ArraySize: t.ArraySize,
                        PlaneSlice: plane,
                    };
                }
                _ => union_into(&d.Anonymous, &mut out.Anonymous),
            }
        }
    }
}

impl Uav_Impl {
    pub(super) fn get_desc1(&self, out: *mut D3D11_UNORDERED_ACCESS_VIEW_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        let mut d = D3D11_UNORDERED_ACCESS_VIEW_DESC::default();
        self.get_desc(&mut d);
        let plane = self.resource.with(|r| plane_of(r, d.Format)).unwrap_or(0);
        *out = D3D11_UNORDERED_ACCESS_VIEW_DESC1 {
            Format: d.Format,
            ViewDimension: d.ViewDimension,
            ..Default::default()
        };
        // SAFETY: the union member the dimension names.
        unsafe {
            match d.ViewDimension.0 {
                DIM_TEX2D => {
                    out.Anonymous.Texture2D = D3D11_TEX2D_UAV1 {
                        MipSlice: d.Anonymous.Texture2D.MipSlice,
                        PlaneSlice: plane,
                    };
                }
                DIM_TEX2D_ARRAY => {
                    let t = d.Anonymous.Texture2DArray;
                    out.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_UAV1 {
                        MipSlice: t.MipSlice,
                        FirstArraySlice: t.FirstArraySlice,
                        ArraySize: t.ArraySize,
                        PlaneSlice: plane,
                    };
                }
                _ => union_into(&d.Anonymous, &mut out.Anonymous),
            }
        }
    }
}

impl Query_Impl {
    pub(super) fn get_desc1(&self, out: *mut D3D11_QUERY_DESC1) {
        // SAFETY: out pointer per API (null: nothing to write).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        let mut d = D3D11_QUERY_DESC::default();
        self.get_desc(&mut d);
        *out = D3D11_QUERY_DESC1 {
            Query: d.Query,
            MiscFlags: d.MiscFlags,
            ContextType: D3D11_CONTEXT_TYPE_ALL,
        };
    }
}

impl RasterizerState_Impl {
    pub(super) fn get_desc2(&self, out: *mut D3D11_RASTERIZER_DESC2) {
        // SAFETY: out pointer per API (null: nothing to write).
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        let mut d = D3D11_RASTERIZER_DESC1::default();
        self.get_desc1(&mut d);
        *out = D3D11_RASTERIZER_DESC2 {
            FillMode: d.FillMode,
            CullMode: d.CullMode,
            FrontCounterClockwise: d.FrontCounterClockwise,
            DepthBias: d.DepthBias,
            DepthBiasClamp: d.DepthBiasClamp,
            SlopeScaledDepthBias: d.SlopeScaledDepthBias,
            DepthClipEnable: d.DepthClipEnable,
            ScissorEnable: d.ScissorEnable,
            MultisampleEnable: d.MultisampleEnable,
            AntialiasedLineEnable: d.AntialiasedLineEnable,
            ForcedSampleCount: d.ForcedSampleCount,
            ConservativeRaster: D3D11_CONSERVATIVE_RASTERIZATION_MODE_OFF,
        };
    }
}
