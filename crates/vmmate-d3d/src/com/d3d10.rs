//! Direct3D 10 on top of the Direct3D 11 objects (what d3d10.dll / d3d10_1.dll /
//! d3d10core.dll reach through dxgi's `DXGID3D10CreateDevice`, and what a D3D11 device
//! answers once a D3D10 context state was created on it).
//!
//! Every object implements its D3D10 interface next to its D3D11 one (one object, one
//! reference count: an ID3D10Buffer and the ID3D11Buffer QueryInterface reaches are the
//! same buffer). ID3D10Device1 is the D3D11 device plus its immediate context: each
//! method converts the D3D10 arguments (interfaces by QueryInterface, the few structures
//! whose layout differs field by field) and calls the D3D11 method through its vtable, so
//! validation, recording and the retval guards are the D3D11 ones.

use super::*;
use windows::Win32::Graphics::Direct3D10::*;

/// A COM method call through the interface's vtable (`$i` must stay alive).
macro_rules! vcall {
    ($i:expr, $m:ident $(, $a:expr)* $(,)?) => {{
        let i = &$i;
        // SAFETY: a live interface; arguments as the method documents.
        unsafe { (Interface::vtable(i).$m)(Interface::as_raw(i) $(, $a)*) }
    }};
}

/// An owned (+1) interface pointer from a call's out parameter.
fn adopt<T: Interface>(p: *mut c_void) -> Option<T> {
    // SAFETY: a +1 reference returned by one of our methods (or null).
    (!p.is_null()).then(|| unsafe { T::from_raw(p) })
}

/// The same object under another interface (ours implement both versions).
fn conv<T: Interface, U: Interface>(t: Option<&T>) -> Option<U> {
    t.and_then(|t| t.cast().ok())
}

/// `n` app interface pointers as another interface (null array: none).
fn arr<T: Interface, U: Interface>(p: *const Option<T>, n: u32) -> Vec<Option<U>> {
    if p.is_null() {
        return Vec::new();
    }
    // SAFETY: the app passes `n` interface pointers.
    unsafe { std::slice::from_raw_parts(p, n as usize) }
        .iter()
        .map(|t| conv(t.as_ref()))
        .collect()
}

fn arr_ptr<U>(v: &[Option<U>]) -> *const *mut c_void {
    if v.is_empty() {
        std::ptr::null()
    } else {
        v.as_ptr() as *const *mut c_void
    }
}

/// D3D11 objects returned through raw out pointers, written to the app's D3D10 array.
fn put_arr<U: Interface>(raw: &[*mut c_void], out: *mut Option<U>) {
    for (i, &p) in raw.iter().enumerate() {
        let t: Option<IUnknown> = adopt(p);
        // SAFETY: the app passes room for `raw.len()` pointers.
        unsafe { out.add(i).write(conv(t.as_ref())) };
    }
}

/// HRESULT of a create call -> the D3D10 method's result (S_FALSE: validated only).
fn created<U: Interface>(hr: HRESULT, p: *mut c_void, out: OutRef<U>) -> Result<()> {
    if hr.is_err() {
        let _ = out.write(None);
        return Err(hr.into());
    }
    if out.is_null() || hr == S_FALSE {
        return Err(S_FALSE.into());
    }
    let t: Option<IUnknown> = adopt(p);
    match conv::<IUnknown, U>(t.as_ref()) {
        Some(u) => out.write(Some(u)),
        None => Err(E_NOINTERFACE.into()),
    }
}

fn out_ptr<U: Interface>(out: &OutRef<U>, p: &mut *mut c_void) -> *mut *mut c_void {
    if out.is_null() {
        std::ptr::null_mut()
    } else {
        p
    }
}

/// D3D10 resource misc flags -> D3D11's (shared keyed mutex and GDI compatible moved).
fn misc_up(f: u32) -> u32 {
    (f & 0x7) | if f & 0x10 != 0 { 0x100 } else { 0 } | if f & 0x20 != 0 { 0x200 } else { 0 }
}

fn misc_down(f: u32) -> u32 {
    (f & 0x7) | if f & 0x100 != 0 { 0x10 } else { 0 } | if f & 0x200 != 0 { 0x20 } else { 0 }
}

/// Bit-for-bit copy between structures of the same layout (checked size).
fn same<A: Copy, B: Copy>(a: &A) -> B {
    assert_eq!(std::mem::size_of::<A>(), std::mem::size_of::<B>());
    // SAFETY: same size; both plain data with identical field layout (callers).
    unsafe { std::mem::transmute_copy(a) }
}

fn ctx_of(dev: &ID3D11Device) -> Option<ID3D11DeviceContext> {
    let mut p = std::ptr::null_mut();
    vcall!(*dev, GetImmediateContext, &mut p);
    adopt(p)
}

fn d10_device(dev: &ID3D11Device, out: OutRef<ID3D10Device>) {
    let _ = out.write(dev.cast().ok());
}

/// ID3D10DeviceChild of objects with `device` and `private`.
macro_rules! d10_child {
    ($($imp:ident),* $(,)?) => {$(
        impl ID3D10DeviceChild_Impl for $imp {
            fn GetDevice(&self, out: OutRef<ID3D10Device>) {
                d10_device(&self.device, out)
            }
            fn GetPrivateData(&self, g: *const GUID, n: *mut u32, d: *mut c_void) -> Result<()> {
                self.private.get(g, n, d)
            }
            fn SetPrivateData(&self, g: *const GUID, n: u32, d: *const c_void) -> Result<()> {
                self.private.set(g, n, d)
            }
            fn SetPrivateDataInterface(&self, g: *const GUID, u: Ref<IUnknown>) -> Result<()> {
                self.private.set_interface(g, u)
            }
        }
    )*};
}
d10_child!(
    Buffer_Impl,
    Texture1D_Impl,
    Texture2D_Impl,
    Texture3D_Impl,
    Rtv_Impl,
    Srv_Impl,
    Dsv_Impl,
    VertexShader_Impl,
    PixelShader_Impl,
    GeometryShader_Impl,
    InputLayout_Impl,
    BlendState_Impl,
    RasterizerState_Impl,
    DepthStencilState_Impl,
    SamplerState_Impl,
    Query_Impl,
    Predicate_Impl,
);

impl ID3D10VertexShader_Impl for VertexShader_Impl {}
impl ID3D10PixelShader_Impl for PixelShader_Impl {}
impl ID3D10GeometryShader_Impl for GeometryShader_Impl {}
impl ID3D10InputLayout_Impl for InputLayout_Impl {}

// ---------------------------------------------------------------- resources

macro_rules! d10_resource {
    ($($imp:ident = $dim:expr),* $(,)?) => {$(
        impl ID3D10Resource_Impl for $imp {
            fn GetType(&self, t: *mut D3D10_RESOURCE_DIMENSION) {
                if !t.is_null() {
                    // SAFETY: out pointer per API.
                    unsafe { *t = $dim };
                }
            }
            fn SetEvictionPriority(&self, _p: u32) {}
            fn GetEvictionPriority(&self) -> u32 {
                0
            }
        }
    )*};
}
d10_resource!(
    Buffer_Impl = D3D10_RESOURCE_DIMENSION_BUFFER,
    Texture1D_Impl = D3D10_RESOURCE_DIMENSION_TEXTURE1D,
    Texture2D_Impl = D3D10_RESOURCE_DIMENSION_TEXTURE2D,
    Texture3D_Impl = D3D10_RESOURCE_DIMENSION_TEXTURE3D,
);

/// Map through the immediate context: (data, row pitch, depth pitch).
fn map(
    dev: &ID3D11Device,
    res: &ID3D11Resource,
    sub: u32,
    ty: D3D10_MAP,
    flags: u32,
) -> Result<D3D11_MAPPED_SUBRESOURCE> {
    let ctx = ctx_of(dev).ok_or(Error::from(E_FAIL))?;
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    vcall!(ctx, Map, res.as_raw(), sub, D3D11_MAP(ty.0), flags, &mut m).ok()?;
    Ok(m)
}

fn unmap(dev: &ID3D11Device, res: &ID3D11Resource, sub: u32) {
    if let Some(ctx) = ctx_of(dev) {
        vcall!(ctx, Unmap, res.as_raw(), sub);
    }
}

impl ID3D10Buffer_Impl for Buffer_Impl {
    fn Map(&self, ty: D3D10_MAP, flags: u32, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let me: ID3D11Resource = self.to_interface::<ID3D11Buffer>().into();
        let m = map(&self.device, &me, 0, ty, flags)?;
        // SAFETY: checked out pointer.
        unsafe { *out = m.pData };
        Ok(())
    }
    fn Unmap(&self) {
        let me: ID3D11Resource = self.to_interface::<ID3D11Buffer>().into();
        unmap(&self.device, &me, 0)
    }
    fn GetDesc(&self, d: *mut D3D10_BUFFER_DESC) {
        if !d.is_null() {
            let s = &self.desc;
            // SAFETY: out pointer per API.
            unsafe {
                *d = D3D10_BUFFER_DESC {
                    ByteWidth: s.ByteWidth,
                    Usage: D3D10_USAGE(s.Usage.0),
                    BindFlags: s.BindFlags,
                    CPUAccessFlags: s.CPUAccessFlags,
                    MiscFlags: misc_down(s.MiscFlags),
                }
            };
        }
    }
}

impl ID3D10Texture1D_Impl for Texture1D_Impl {
    fn Map(&self, sub: u32, ty: D3D10_MAP, flags: u32, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture1D>().into();
        let m = map(&self.device, &me, sub, ty, flags)?;
        // SAFETY: checked out pointer.
        unsafe { *out = m.pData };
        Ok(())
    }
    fn Unmap(&self, sub: u32) {
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture1D>().into();
        unmap(&self.device, &me, sub)
    }
    fn GetDesc(&self, d: *mut D3D10_TEXTURE1D_DESC) {
        if !d.is_null() {
            let mut t: D3D10_TEXTURE1D_DESC = same(&self.desc);
            t.MiscFlags = misc_down(t.MiscFlags);
            // SAFETY: out pointer per API.
            unsafe { *d = t };
        }
    }
}

impl ID3D10Texture2D_Impl for Texture2D_Impl {
    fn Map(&self, sub: u32, ty: D3D10_MAP, flags: u32) -> Result<D3D10_MAPPED_TEXTURE2D> {
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture2D>().into();
        let m = map(&self.device, &me, sub, ty, flags)?;
        Ok(D3D10_MAPPED_TEXTURE2D {
            pData: m.pData,
            RowPitch: m.RowPitch,
        })
    }
    fn Unmap(&self, sub: u32) {
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture2D>().into();
        unmap(&self.device, &me, sub)
    }
    fn GetDesc(&self, d: *mut D3D10_TEXTURE2D_DESC) {
        if !d.is_null() {
            let mut t: D3D10_TEXTURE2D_DESC = same(&self.desc);
            t.MiscFlags = misc_down(t.MiscFlags);
            // SAFETY: out pointer per API.
            unsafe { *d = t };
        }
    }
}

impl ID3D10Texture3D_Impl for Texture3D_Impl {
    fn Map(&self, sub: u32, ty: D3D10_MAP, flags: u32) -> Result<D3D10_MAPPED_TEXTURE3D> {
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture3D>().into();
        let m = map(&self.device, &me, sub, ty, flags)?;
        Ok(D3D10_MAPPED_TEXTURE3D {
            pData: m.pData,
            RowPitch: m.RowPitch,
            DepthPitch: m.DepthPitch,
        })
    }
    fn Unmap(&self, sub: u32) {
        let me: ID3D11Resource = self.to_interface::<ID3D11Texture3D>().into();
        unmap(&self.device, &me, sub)
    }
    fn GetDesc(&self, d: *mut D3D10_TEXTURE3D_DESC) {
        if !d.is_null() {
            let mut t: D3D10_TEXTURE3D_DESC = same(&self.desc);
            t.MiscFlags = misc_down(t.MiscFlags);
            // SAFETY: out pointer per API.
            unsafe { *d = t };
        }
    }
}

// ---------------------------------------------------------------- views

macro_rules! d10_view {
    ($($imp:ident),* $(,)?) => {$(
        impl ID3D10View_Impl for $imp {
            fn GetResource(&self, out: OutRef<ID3D10Resource>) {
                let r = self.resource.get();
                let _ = out.write(conv(r.as_ref()));
            }
        }
    )*};
}
d10_view!(Rtv_Impl, Srv_Impl, Dsv_Impl);

impl ID3D10RenderTargetView_Impl for Rtv_Impl {
    fn GetDesc(&self, d: *mut D3D10_RENDER_TARGET_VIEW_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API; the D3D10 description is the D3D11 one's prefix
            // (same dimensions and members).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &self.desc as *const _ as *const u8,
                    d as *mut u8,
                    std::mem::size_of::<D3D10_RENDER_TARGET_VIEW_DESC>(),
                )
            };
        }
    }
}

impl ID3D10ShaderResourceView_Impl for Srv_Impl {
    fn GetDesc(&self, d: *mut D3D10_SHADER_RESOURCE_VIEW_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API; a prefix of the D3D11 description.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &self.desc as *const _ as *const u8,
                    d as *mut u8,
                    std::mem::size_of::<D3D10_SHADER_RESOURCE_VIEW_DESC>(),
                )
            };
        }
    }
}

impl ID3D10ShaderResourceView1_Impl for Srv_Impl {
    fn GetDesc1(&self, d: *mut D3D10_SHADER_RESOURCE_VIEW_DESC1) {
        if !d.is_null() {
            // SAFETY: out pointer per API; a prefix of the D3D11 description.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &self.desc as *const _ as *const u8,
                    d as *mut u8,
                    std::mem::size_of::<D3D10_SHADER_RESOURCE_VIEW_DESC1>(),
                )
            };
        }
    }
}

impl ID3D10DepthStencilView_Impl for Dsv_Impl {
    fn GetDesc(&self, d: *mut D3D10_DEPTH_STENCIL_VIEW_DESC) {
        if d.is_null() {
            return;
        }
        let s = &self.desc;
        let mut t = D3D10_DEPTH_STENCIL_VIEW_DESC {
            Format: s.Format,
            ViewDimension: D3D10_DSV_DIMENSION(s.ViewDimension.0),
            ..Default::default()
        };
        // SAFETY: the unions hold the same members (D3D11 adds Flags before them).
        unsafe {
            std::ptr::copy_nonoverlapping(
                &s.Anonymous as *const _ as *const u8,
                &mut t.Anonymous as *mut _ as *mut u8,
                std::mem::size_of::<D3D10_DEPTH_STENCIL_VIEW_DESC_0>(),
            );
            *d = t;
        }
    }
}

// ---------------------------------------------------------------- states

fn blend_down(b: &D3D11_BLEND_DESC1) -> D3D10_BLEND_DESC {
    let t0 = &b.RenderTarget[0];
    D3D10_BLEND_DESC {
        AlphaToCoverageEnable: b.AlphaToCoverageEnable,
        BlendEnable: std::array::from_fn(|i| b.RenderTarget[i].BlendEnable),
        SrcBlend: D3D10_BLEND(t0.SrcBlend.0),
        DestBlend: D3D10_BLEND(t0.DestBlend.0),
        BlendOp: D3D10_BLEND_OP(t0.BlendOp.0),
        SrcBlendAlpha: D3D10_BLEND(t0.SrcBlendAlpha.0),
        DestBlendAlpha: D3D10_BLEND(t0.DestBlendAlpha.0),
        BlendOpAlpha: D3D10_BLEND_OP(t0.BlendOpAlpha.0),
        RenderTargetWriteMask: std::array::from_fn(|i| b.RenderTarget[i].RenderTargetWriteMask),
    }
}

fn blend_up(b: &D3D10_BLEND_DESC) -> D3D11_BLEND_DESC {
    let mut d = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: b.AlphaToCoverageEnable,
        IndependentBlendEnable: TRUE,
        ..Default::default()
    };
    for (i, t) in d.RenderTarget.iter_mut().enumerate() {
        *t = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: b.BlendEnable[i],
            SrcBlend: D3D11_BLEND(b.SrcBlend.0),
            DestBlend: D3D11_BLEND(b.DestBlend.0),
            BlendOp: D3D11_BLEND_OP(b.BlendOp.0),
            SrcBlendAlpha: D3D11_BLEND(b.SrcBlendAlpha.0),
            DestBlendAlpha: D3D11_BLEND(b.DestBlendAlpha.0),
            BlendOpAlpha: D3D11_BLEND_OP(b.BlendOpAlpha.0),
            RenderTargetWriteMask: b.RenderTargetWriteMask[i],
        };
    }
    d
}

fn blend1_up(b: &D3D10_BLEND_DESC1) -> D3D11_BLEND_DESC {
    let mut d = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: b.AlphaToCoverageEnable,
        IndependentBlendEnable: b.IndependentBlendEnable,
        ..Default::default()
    };
    for (t, s) in d.RenderTarget.iter_mut().zip(&b.RenderTarget) {
        *t = same(s);
    }
    d
}

impl ID3D10BlendState_Impl for BlendState_Impl {
    fn GetDesc(&self, d: *mut D3D10_BLEND_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API.
            unsafe { *d = blend_down(&self.desc) };
        }
    }
}

impl ID3D10BlendState1_Impl for BlendState_Impl {
    fn GetDesc1(&self, d: *mut D3D10_BLEND_DESC1) {
        if d.is_null() {
            return;
        }
        let s = &self.desc;
        let t = D3D10_BLEND_DESC1 {
            AlphaToCoverageEnable: s.AlphaToCoverageEnable,
            IndependentBlendEnable: s.IndependentBlendEnable,
            RenderTarget: std::array::from_fn(|i| {
                let r = &s.RenderTarget[i];
                D3D10_RENDER_TARGET_BLEND_DESC1 {
                    BlendEnable: r.BlendEnable,
                    SrcBlend: D3D10_BLEND(r.SrcBlend.0),
                    DestBlend: D3D10_BLEND(r.DestBlend.0),
                    BlendOp: D3D10_BLEND_OP(r.BlendOp.0),
                    SrcBlendAlpha: D3D10_BLEND(r.SrcBlendAlpha.0),
                    DestBlendAlpha: D3D10_BLEND(r.DestBlendAlpha.0),
                    BlendOpAlpha: D3D10_BLEND_OP(r.BlendOpAlpha.0),
                    RenderTargetWriteMask: r.RenderTargetWriteMask,
                }
            }),
        };
        // SAFETY: out pointer per API.
        unsafe { *d = t };
    }
}

impl ID3D10RasterizerState_Impl for RasterizerState_Impl {
    fn GetDesc(&self, d: *mut D3D10_RASTERIZER_DESC) {
        if d.is_null() {
            return;
        }
        let s = &self.desc;
        let t = D3D10_RASTERIZER_DESC {
            FillMode: D3D10_FILL_MODE(s.FillMode.0),
            CullMode: D3D10_CULL_MODE(s.CullMode.0),
            FrontCounterClockwise: s.FrontCounterClockwise,
            DepthBias: s.DepthBias,
            DepthBiasClamp: s.DepthBiasClamp,
            SlopeScaledDepthBias: s.SlopeScaledDepthBias,
            DepthClipEnable: s.DepthClipEnable,
            ScissorEnable: s.ScissorEnable,
            MultisampleEnable: s.MultisampleEnable,
            AntialiasedLineEnable: s.AntialiasedLineEnable,
        };
        // SAFETY: out pointer per API.
        unsafe { *d = t };
    }
}

impl ID3D10DepthStencilState_Impl for DepthStencilState_Impl {
    fn GetDesc(&self, d: *mut D3D10_DEPTH_STENCIL_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API; identical layouts.
            unsafe { *d = same(&self.desc) };
        }
    }
}

impl ID3D10SamplerState_Impl for SamplerState_Impl {
    fn GetDesc(&self, d: *mut D3D10_SAMPLER_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API; identical layouts.
            unsafe { *d = same(&self.desc) };
        }
    }
}

// ---------------------------------------------------------------- queries

/// D3D10's PIPELINE_STATISTICS lacks D3D11's hull/domain/compute counters (64 bytes).
const D3D10_PIPELINE_STATISTICS_BYTES: u32 = 64;

macro_rules! d10_async {
    ($($imp:ident / $iface:ident),* $(,)?) => {$(
        impl ID3D10Asynchronous_Impl for $imp {
            fn Begin(&self) {
                if let Some(ctx) = ctx_of(&self.device) {
                    let me: $iface = self.to_interface();
                    vcall!(ctx, Begin, me.as_raw());
                }
            }
            fn End(&self) {
                if let Some(ctx) = ctx_of(&self.device) {
                    let me: $iface = self.to_interface();
                    vcall!(ctx, End, me.as_raw());
                }
            }
            fn GetData(&self, data: *mut c_void, size: u32, flags: u32) -> Result<()> {
                let ctx = ctx_of(&self.device).ok_or(Error::from(E_FAIL))?;
                let me: $iface = self.to_interface();
                if self.core.desc.Query == D3D11_QUERY_PIPELINE_STATISTICS && !data.is_null() {
                    if size != D3D10_PIPELINE_STATISTICS_BYTES {
                        return Err(E_INVALIDARG.into());
                    }
                    let mut full = [0u8; 88];
                    let hr = vcall!(ctx, GetData, me.as_raw(), full.as_mut_ptr() as *mut c_void, 88, flags);
                    if hr == S_OK {
                        // SAFETY: the app passes `size` (64) writable bytes.
                        unsafe { std::ptr::copy_nonoverlapping(full.as_ptr(), data as *mut u8, 64) };
                    }
                    return if hr == S_FALSE { Err(S_FALSE.into()) } else { hr.ok() };
                }
                let hr = vcall!(ctx, GetData, me.as_raw(), data, size, flags);
                if hr == S_FALSE { Err(S_FALSE.into()) } else { hr.ok() }
            }
            fn GetDataSize(&self) -> u32 {
                match self.core.desc.Query {
                    D3D11_QUERY_PIPELINE_STATISTICS => D3D10_PIPELINE_STATISTICS_BYTES,
                    _ => self.core.data_size(),
                }
            }
        }
        impl ID3D10Query_Impl for $imp {
            fn GetDesc(&self, d: *mut D3D10_QUERY_DESC) {
                if !d.is_null() {
                    // SAFETY: out pointer per API; identical layouts.
                    unsafe { *d = same(&self.core.desc) };
                }
            }
        }
    )*};
}
d10_async!(Query_Impl / ID3D11Query, Predicate_Impl / ID3D11Predicate);
impl ID3D10Predicate_Impl for Predicate_Impl {}

// ---------------------------------------------------------------- the device

/// A view of the D3D10 viewport as D3D11's.
fn vp_up(v: &D3D10_VIEWPORT) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: v.TopLeftX as f32,
        TopLeftY: v.TopLeftY as f32,
        Width: v.Width as f32,
        Height: v.Height as f32,
        MinDepth: v.MinDepth,
        MaxDepth: v.MaxDepth,
    }
}

fn vp_down(v: &D3D11_VIEWPORT) -> D3D10_VIEWPORT {
    D3D10_VIEWPORT {
        TopLeftX: v.TopLeftX as i32,
        TopLeftY: v.TopLeftY as i32,
        Width: v.Width as u32,
        Height: v.Height as u32,
        MinDepth: v.MinDepth,
        MaxDepth: v.MaxDepth,
    }
}

impl Device_Impl {
    fn d11(&self) -> ID3D11Device {
        self.me()
    }
}

/// `XSSetConstantBuffers` & co.: D3D10 arrays to the D3D11 method.
macro_rules! set_arr {
    ($self:ident, $m:ident, $start:expr, $n:expr, $p:expr, $t11:ty) => {{
        if let Some(ctx) = $self.immediate() {
            let v: Vec<Option<$t11>> = arr($p, $n);
            vcall!(ctx, $m, $start, v.len() as u32, arr_ptr(&v));
        }
    }};
}

/// `XSGetConstantBuffers` & co.
macro_rules! get_arr {
    ($self:ident, $m:ident, $start:expr, $n:expr, $out:expr) => {{
        if $out.is_null() {
            return;
        }
        let mut raw = vec![std::ptr::null_mut::<c_void>(); $n as usize];
        if let Some(ctx) = $self.immediate() {
            vcall!(ctx, $m, $start, $n, raw.as_mut_ptr());
        }
        put_arr(&raw, $out);
    }};
}

/// `XSSetShader`.
macro_rules! set_shader {
    ($self:ident, $m:ident, $s:expr, $t11:ty) => {{
        if let Some(ctx) = $self.immediate() {
            let s: Option<$t11> = conv($s.as_ref());
            vcall!(
                ctx,
                $m,
                s.as_ref().map_or(std::ptr::null_mut(), |s| s.as_raw()),
                std::ptr::null(),
                0
            );
        }
    }};
}

/// `XSGetShader`.
macro_rules! get_shader {
    ($self:ident, $m:ident, $out:expr) => {{
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = $self.immediate() {
            let mut n = 0u32;
            vcall!(ctx, $m, &mut p, std::ptr::null_mut(), &mut n);
        }
        let t: Option<IUnknown> = adopt(p);
        let _ = $out.write(conv(t.as_ref()));
    }};
}

fn raw_of<T: Interface>(t: &Option<T>) -> *mut c_void {
    t.as_ref().map_or(std::ptr::null_mut(), |t| t.as_raw())
}

impl ID3D10Device_Impl for Device_Impl {
    fn VSSetConstantBuffers(&self, s: u32, n: u32, p: *const Option<ID3D10Buffer>) {
        set_arr!(self, VSSetConstantBuffers, s, n, p, ID3D11Buffer)
    }
    fn PSSetShaderResources(&self, s: u32, n: u32, p: *const Option<ID3D10ShaderResourceView>) {
        set_arr!(
            self,
            PSSetShaderResources,
            s,
            n,
            p,
            ID3D11ShaderResourceView
        )
    }
    fn PSSetShader(&self, s: Ref<ID3D10PixelShader>) {
        set_shader!(self, PSSetShader, s, ID3D11PixelShader)
    }
    fn PSSetSamplers(&self, s: u32, n: u32, p: *const Option<ID3D10SamplerState>) {
        set_arr!(self, PSSetSamplers, s, n, p, ID3D11SamplerState)
    }
    fn VSSetShader(&self, s: Ref<ID3D10VertexShader>) {
        set_shader!(self, VSSetShader, s, ID3D11VertexShader)
    }
    fn DrawIndexed(&self, count: u32, start: u32, base: i32) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, DrawIndexed, count, start, base);
        }
    }
    fn Draw(&self, count: u32, start: u32) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, Draw, count, start);
        }
    }
    fn PSSetConstantBuffers(&self, s: u32, n: u32, p: *const Option<ID3D10Buffer>) {
        set_arr!(self, PSSetConstantBuffers, s, n, p, ID3D11Buffer)
    }
    fn IASetInputLayout(&self, l: Ref<ID3D10InputLayout>) {
        if let Some(ctx) = self.immediate() {
            let l: Option<ID3D11InputLayout> = conv(l.as_ref());
            vcall!(ctx, IASetInputLayout, raw_of(&l));
        }
    }
    fn IASetVertexBuffers(
        &self,
        s: u32,
        n: u32,
        p: *const Option<ID3D10Buffer>,
        strides: *const u32,
        offsets: *const u32,
    ) {
        if let Some(ctx) = self.immediate() {
            let v: Vec<Option<ID3D11Buffer>> = arr(p, n);
            vcall!(
                ctx,
                IASetVertexBuffers,
                s,
                v.len() as u32,
                arr_ptr(&v),
                strides,
                offsets
            );
        }
    }
    fn IASetIndexBuffer(&self, b: Ref<ID3D10Buffer>, format: DXGI_FORMAT, offset: u32) {
        if let Some(ctx) = self.immediate() {
            let b: Option<ID3D11Buffer> = conv(b.as_ref());
            vcall!(ctx, IASetIndexBuffer, raw_of(&b), format, offset);
        }
    }
    fn DrawIndexedInstanced(&self, count: u32, inst: u32, start: u32, base: i32, start_inst: u32) {
        if let Some(ctx) = self.immediate() {
            vcall!(
                ctx,
                DrawIndexedInstanced,
                count,
                inst,
                start,
                base,
                start_inst
            );
        }
    }
    fn DrawInstanced(&self, count: u32, inst: u32, start: u32, start_inst: u32) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, DrawInstanced, count, inst, start, start_inst);
        }
    }
    fn GSSetConstantBuffers(&self, s: u32, n: u32, p: *const Option<ID3D10Buffer>) {
        set_arr!(self, GSSetConstantBuffers, s, n, p, ID3D11Buffer)
    }
    fn GSSetShader(&self, s: Ref<ID3D10GeometryShader>) {
        set_shader!(self, GSSetShader, s, ID3D11GeometryShader)
    }
    fn IASetPrimitiveTopology(&self, t: D3D_PRIMITIVE_TOPOLOGY) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, IASetPrimitiveTopology, t);
        }
    }
    fn VSSetShaderResources(&self, s: u32, n: u32, p: *const Option<ID3D10ShaderResourceView>) {
        set_arr!(
            self,
            VSSetShaderResources,
            s,
            n,
            p,
            ID3D11ShaderResourceView
        )
    }
    fn VSSetSamplers(&self, s: u32, n: u32, p: *const Option<ID3D10SamplerState>) {
        set_arr!(self, VSSetSamplers, s, n, p, ID3D11SamplerState)
    }
    fn SetPredication(&self, p: Ref<ID3D10Predicate>, value: BOOL) {
        if let Some(ctx) = self.immediate() {
            let p: Option<ID3D11Predicate> = conv(p.as_ref());
            vcall!(ctx, SetPredication, raw_of(&p), value);
        }
    }
    fn GSSetShaderResources(&self, s: u32, n: u32, p: *const Option<ID3D10ShaderResourceView>) {
        set_arr!(
            self,
            GSSetShaderResources,
            s,
            n,
            p,
            ID3D11ShaderResourceView
        )
    }
    fn GSSetSamplers(&self, s: u32, n: u32, p: *const Option<ID3D10SamplerState>) {
        set_arr!(self, GSSetSamplers, s, n, p, ID3D11SamplerState)
    }
    fn OMSetRenderTargets(
        &self,
        n: u32,
        p: *const Option<ID3D10RenderTargetView>,
        dsv: Ref<ID3D10DepthStencilView>,
    ) {
        if let Some(ctx) = self.immediate() {
            let v: Vec<Option<ID3D11RenderTargetView>> = arr(p, n);
            let d: Option<ID3D11DepthStencilView> = conv(dsv.as_ref());
            vcall!(
                ctx,
                OMSetRenderTargets,
                v.len() as u32,
                arr_ptr(&v),
                raw_of(&d)
            );
        }
    }
    fn OMSetBlendState(&self, b: Ref<ID3D10BlendState>, factor: *const f32, mask: u32) {
        if let Some(ctx) = self.immediate() {
            let b: Option<ID3D11BlendState> = conv(b.as_ref());
            vcall!(ctx, OMSetBlendState, raw_of(&b), factor, mask);
        }
    }
    fn OMSetDepthStencilState(&self, d: Ref<ID3D10DepthStencilState>, sref: u32) {
        if let Some(ctx) = self.immediate() {
            let d: Option<ID3D11DepthStencilState> = conv(d.as_ref());
            vcall!(ctx, OMSetDepthStencilState, raw_of(&d), sref);
        }
    }
    fn SOSetTargets(&self, n: u32, p: *const Option<ID3D10Buffer>, offsets: *const u32) {
        if let Some(ctx) = self.immediate() {
            let v: Vec<Option<ID3D11Buffer>> = arr(p, n);
            vcall!(ctx, SOSetTargets, v.len() as u32, arr_ptr(&v), offsets);
        }
    }
    fn DrawAuto(&self) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, DrawAuto);
        }
    }
    fn RSSetState(&self, r: Ref<ID3D10RasterizerState>) {
        if let Some(ctx) = self.immediate() {
            let r: Option<ID3D11RasterizerState> = conv(r.as_ref());
            vcall!(ctx, RSSetState, raw_of(&r));
        }
    }
    fn RSSetViewports(&self, n: u32, p: *const D3D10_VIEWPORT) {
        if let Some(ctx) = self.immediate() {
            let v: Vec<D3D11_VIEWPORT> = if p.is_null() {
                Vec::new()
            } else {
                // SAFETY: the app passes `n` viewports.
                unsafe { std::slice::from_raw_parts(p, n as usize) }
                    .iter()
                    .map(vp_up)
                    .collect()
            };
            let ptr = if v.is_empty() {
                std::ptr::null()
            } else {
                v.as_ptr()
            };
            vcall!(ctx, RSSetViewports, v.len() as u32, ptr);
        }
    }
    fn RSSetScissorRects(&self, n: u32, p: *const RECT) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, RSSetScissorRects, n, p);
        }
    }
    fn CopySubresourceRegion(
        &self,
        dst: Ref<ID3D10Resource>,
        ds: u32,
        x: u32,
        y: u32,
        z: u32,
        src: Ref<ID3D10Resource>,
        ss: u32,
        bx: *const D3D10_BOX,
    ) {
        if let Some(ctx) = self.immediate() {
            let d: Option<ID3D11Resource> = conv(dst.as_ref());
            let s: Option<ID3D11Resource> = conv(src.as_ref());
            vcall!(
                ctx,
                CopySubresourceRegion,
                raw_of(&d),
                ds,
                x,
                y,
                z,
                raw_of(&s),
                ss,
                bx as *const D3D11_BOX
            );
        }
    }
    fn CopyResource(&self, dst: Ref<ID3D10Resource>, src: Ref<ID3D10Resource>) {
        if let Some(ctx) = self.immediate() {
            let d: Option<ID3D11Resource> = conv(dst.as_ref());
            let s: Option<ID3D11Resource> = conv(src.as_ref());
            vcall!(ctx, CopyResource, raw_of(&d), raw_of(&s));
        }
    }
    fn UpdateSubresource(
        &self,
        dst: Ref<ID3D10Resource>,
        sub: u32,
        bx: *const D3D10_BOX,
        data: *const c_void,
        pitch: u32,
        depth_pitch: u32,
    ) {
        if let Some(ctx) = self.immediate() {
            let d: Option<ID3D11Resource> = conv(dst.as_ref());
            vcall!(
                ctx,
                UpdateSubresource,
                raw_of(&d),
                sub,
                bx as *const D3D11_BOX,
                data,
                pitch,
                depth_pitch
            );
        }
    }
    fn ClearRenderTargetView(&self, v: Ref<ID3D10RenderTargetView>, color: *const f32) {
        if let Some(ctx) = self.immediate() {
            let v: Option<ID3D11RenderTargetView> = conv(v.as_ref());
            vcall!(ctx, ClearRenderTargetView, raw_of(&v), color);
        }
    }
    fn ClearDepthStencilView(
        &self,
        v: Ref<ID3D10DepthStencilView>,
        flags: u32,
        depth: f32,
        stencil: u8,
    ) {
        if let Some(ctx) = self.immediate() {
            let v: Option<ID3D11DepthStencilView> = conv(v.as_ref());
            vcall!(
                ctx,
                ClearDepthStencilView,
                raw_of(&v),
                flags,
                depth,
                stencil
            );
        }
    }
    fn GenerateMips(&self, v: Ref<ID3D10ShaderResourceView>) {
        if let Some(ctx) = self.immediate() {
            let v: Option<ID3D11ShaderResourceView> = conv(v.as_ref());
            vcall!(ctx, GenerateMips, raw_of(&v));
        }
    }
    fn ResolveSubresource(
        &self,
        dst: Ref<ID3D10Resource>,
        ds: u32,
        src: Ref<ID3D10Resource>,
        ss: u32,
        format: DXGI_FORMAT,
    ) {
        if let Some(ctx) = self.immediate() {
            let d: Option<ID3D11Resource> = conv(dst.as_ref());
            let s: Option<ID3D11Resource> = conv(src.as_ref());
            vcall!(
                ctx,
                ResolveSubresource,
                raw_of(&d),
                ds,
                raw_of(&s),
                ss,
                format
            );
        }
    }
    fn VSGetConstantBuffers(&self, s: u32, n: u32, out: *mut Option<ID3D10Buffer>) {
        get_arr!(self, VSGetConstantBuffers, s, n, out)
    }
    fn PSGetShaderResources(&self, s: u32, n: u32, out: *mut Option<ID3D10ShaderResourceView>) {
        get_arr!(self, PSGetShaderResources, s, n, out)
    }
    fn PSGetShader(&self, out: OutRef<ID3D10PixelShader>) {
        get_shader!(self, PSGetShader, out)
    }
    fn PSGetSamplers(&self, s: u32, n: u32, out: *mut Option<ID3D10SamplerState>) {
        get_arr!(self, PSGetSamplers, s, n, out)
    }
    fn VSGetShader(&self, out: OutRef<ID3D10VertexShader>) {
        get_shader!(self, VSGetShader, out)
    }
    fn PSGetConstantBuffers(&self, s: u32, n: u32, out: *mut Option<ID3D10Buffer>) {
        get_arr!(self, PSGetConstantBuffers, s, n, out)
    }
    fn IAGetInputLayout(&self, out: OutRef<ID3D10InputLayout>) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, IAGetInputLayout, &mut p);
        }
        let t: Option<IUnknown> = adopt(p);
        let _ = out.write(conv(t.as_ref()));
    }
    fn IAGetVertexBuffers(
        &self,
        s: u32,
        n: u32,
        out: OutRef<ID3D10Buffer>,
        strides: *mut u32,
        offsets: *mut u32,
    ) {
        // the generated signature names the array's first element; it is an array of `n`
        // SAFETY: OutRef is repr(transparent) over the raw out pointer, and Option<ID3D10Buffer>
        // has the ABI pointer's layout; only the pointer value is copied.
        let out: *mut Option<ID3D10Buffer> = unsafe { std::mem::transmute_copy(&out) };
        let mut raw = vec![std::ptr::null_mut::<c_void>(); n as usize];
        if let Some(ctx) = self.immediate() {
            let p = if out.is_null() {
                std::ptr::null_mut()
            } else {
                raw.as_mut_ptr()
            };
            vcall!(ctx, IAGetVertexBuffers, s, n, p, strides, offsets);
        }
        if !out.is_null() {
            put_arr(&raw, out);
        }
    }
    fn IAGetIndexBuffer(
        &self,
        out: OutRef<ID3D10Buffer>,
        format: *mut DXGI_FORMAT,
        offset: *mut u32,
    ) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            let pp = if out.is_null() {
                std::ptr::null_mut()
            } else {
                &mut p as *mut _
            };
            vcall!(ctx, IAGetIndexBuffer, pp, format, offset);
        }
        if !out.is_null() {
            let t: Option<IUnknown> = adopt(p);
            let _ = out.write(conv(t.as_ref()));
        }
    }
    fn GSGetConstantBuffers(&self, s: u32, n: u32, out: *mut Option<ID3D10Buffer>) {
        get_arr!(self, GSGetConstantBuffers, s, n, out)
    }
    fn GSGetShader(&self, out: OutRef<ID3D10GeometryShader>) {
        get_shader!(self, GSGetShader, out)
    }
    fn IAGetPrimitiveTopology(&self, t: *mut D3D_PRIMITIVE_TOPOLOGY) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, IAGetPrimitiveTopology, t);
        }
    }
    fn VSGetShaderResources(&self, s: u32, n: u32, out: *mut Option<ID3D10ShaderResourceView>) {
        get_arr!(self, VSGetShaderResources, s, n, out)
    }
    fn VSGetSamplers(&self, s: u32, n: u32, out: *mut Option<ID3D10SamplerState>) {
        get_arr!(self, VSGetSamplers, s, n, out)
    }
    fn GetPredication(&self, out: OutRef<ID3D10Predicate>, value: *mut BOOL) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            let pp = if out.is_null() {
                std::ptr::null_mut()
            } else {
                &mut p as *mut _
            };
            vcall!(ctx, GetPredication, pp, value);
        }
        if !out.is_null() {
            let t: Option<IUnknown> = adopt(p);
            let _ = out.write(conv(t.as_ref()));
        }
    }
    fn GSGetShaderResources(&self, s: u32, n: u32, out: *mut Option<ID3D10ShaderResourceView>) {
        get_arr!(self, GSGetShaderResources, s, n, out)
    }
    fn GSGetSamplers(&self, s: u32, n: u32, out: *mut Option<ID3D10SamplerState>) {
        get_arr!(self, GSGetSamplers, s, n, out)
    }
    fn OMGetRenderTargets(
        &self,
        n: u32,
        out: *mut Option<ID3D10RenderTargetView>,
        dsv: OutRef<ID3D10DepthStencilView>,
    ) {
        let mut raw = vec![std::ptr::null_mut::<c_void>(); n as usize];
        let mut d = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            let p = if out.is_null() {
                std::ptr::null_mut()
            } else {
                raw.as_mut_ptr()
            };
            let dp = if dsv.is_null() {
                std::ptr::null_mut()
            } else {
                &mut d as *mut _
            };
            vcall!(ctx, OMGetRenderTargets, n, p, dp);
        }
        if !out.is_null() {
            put_arr(&raw, out);
        }
        if !dsv.is_null() {
            let t: Option<IUnknown> = adopt(d);
            let _ = dsv.write(conv(t.as_ref()));
        }
    }
    fn OMGetBlendState(&self, out: OutRef<ID3D10BlendState>, factor: *mut f32, mask: *mut u32) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            let pp = if out.is_null() {
                std::ptr::null_mut()
            } else {
                &mut p as *mut _
            };
            vcall!(ctx, OMGetBlendState, pp, factor, mask);
        }
        if !out.is_null() {
            let t: Option<IUnknown> = adopt(p);
            let _ = out.write(conv(t.as_ref()));
        }
    }
    fn OMGetDepthStencilState(&self, out: OutRef<ID3D10DepthStencilState>, sref: *mut u32) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            let pp = if out.is_null() {
                std::ptr::null_mut()
            } else {
                &mut p as *mut _
            };
            vcall!(ctx, OMGetDepthStencilState, pp, sref);
        }
        if !out.is_null() {
            let t: Option<IUnknown> = adopt(p);
            let _ = out.write(conv(t.as_ref()));
        }
    }
    fn SOGetTargets(&self, n: u32, out: OutRef<ID3D10Buffer>, offsets: *mut u32) {
        // an array of `n` (see IAGetVertexBuffers)
        // SAFETY: OutRef is repr(transparent) over the raw out pointer; only the pointer value is
        // copied (see IAGetVertexBuffers).
        let out: *mut Option<ID3D10Buffer> = unsafe { std::mem::transmute_copy(&out) };
        let mut raw = vec![std::ptr::null_mut::<c_void>(); n as usize];
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, SOGetTargets, n, raw.as_mut_ptr());
        }
        if !out.is_null() {
            put_arr(&raw, out);
        } else {
            for p in raw {
                drop(adopt::<IUnknown>(p));
            }
        }
        // D3D10 reports the offsets; D3D11 dropped them (the append position)
        if !offsets.is_null() {
            for i in 0..n as usize {
                // SAFETY: the app passes room for `n` offsets.
                unsafe { offsets.add(i).write(0) };
            }
        }
    }
    fn RSGetState(&self, out: OutRef<ID3D10RasterizerState>) {
        let mut p = std::ptr::null_mut();
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, RSGetState, &mut p);
        }
        let t: Option<IUnknown> = adopt(p);
        let _ = out.write(conv(t.as_ref()));
    }
    fn RSGetViewports(&self, n: *mut u32, out: *mut D3D10_VIEWPORT) {
        let Some(ctx) = self.immediate() else {
            return;
        };
        if n.is_null() {
            return;
        }
        if out.is_null() {
            vcall!(ctx, RSGetViewports, n, std::ptr::null_mut());
            return;
        }
        // SAFETY: checked pointer.
        let count = unsafe { *n };
        // at most the pipeline's 16 come back: the copy is sized by that, not by the
        // app's count (which only says how much room `out` has)
        const MAX: u32 = D3D10_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE;
        let mut v = [D3D11_VIEWPORT::default(); MAX as usize];
        let mut got = count.min(MAX);
        vcall!(ctx, RSGetViewports, &mut got, v.as_mut_ptr());
        for i in 0..count as usize {
            let vp = v.get(i).map_or_else(D3D10_VIEWPORT::default, vp_down);
            // SAFETY: the app passes room for `*n` viewports.
            unsafe { out.add(i).write(vp) };
        }
        // as the D3D11 getter (and the scissor one, which forwards): `*n` entries written,
        // zero past the bound ones, and `*n` the bound ones among them
        // SAFETY: checked pointer.
        unsafe { *n = got.min(count) };
    }
    fn RSGetScissorRects(&self, n: *mut u32, out: *mut RECT) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, RSGetScissorRects, n, out);
        }
    }
    fn GetDeviceRemovedReason(&self) -> Result<()> {
        Ok(())
    }
    fn SetExceptionMode(&self, _flags: u32) -> Result<()> {
        Ok(())
    }
    fn GetExceptionMode(&self) -> u32 {
        0
    }
    fn GetPrivateData(&self, g: *const GUID, n: *mut u32, d: *mut c_void) -> Result<()> {
        self.private.get(g, n, d)
    }
    fn SetPrivateData(&self, g: *const GUID, n: u32, d: *const c_void) -> Result<()> {
        self.private.set(g, n, d)
    }
    fn SetPrivateDataInterface(&self, g: *const GUID, u: Ref<IUnknown>) -> Result<()> {
        self.private.set_interface(g, u)
    }
    fn ClearState(&self) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, ClearState);
        }
    }
    fn Flush(&self) {
        if let Some(ctx) = self.immediate() {
            vcall!(ctx, Flush);
        }
    }
    fn CreateBuffer(
        &self,
        d: *const D3D10_BUFFER_DESC,
        init: *const D3D10_SUBRESOURCE_DATA,
        out: OutRef<ID3D10Buffer>,
    ) -> Result<()> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let s = unsafe { &*d };
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: s.ByteWidth,
            Usage: D3D11_USAGE(s.Usage.0),
            BindFlags: s.BindFlags,
            CPUAccessFlags: s.CPUAccessFlags,
            MiscFlags: misc_up(s.MiscFlags),
            StructureByteStride: 0,
        };
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateBuffer,
            &desc,
            init as *const D3D11_SUBRESOURCE_DATA,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateTexture1D(
        &self,
        d: *const D3D10_TEXTURE1D_DESC,
        init: *const D3D10_SUBRESOURCE_DATA,
    ) -> Result<ID3D10Texture1D> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let mut desc: D3D11_TEXTURE1D_DESC = same(unsafe { &*d });
        desc.MiscFlags = misc_up(desc.MiscFlags);
        let mut p = std::ptr::null_mut();
        vcall!(
            self.d11(),
            CreateTexture1D,
            &desc,
            init as *const D3D11_SUBRESOURCE_DATA,
            &mut p
        )
        .ok()?;
        let t: Option<IUnknown> = adopt(p);
        conv(t.as_ref()).ok_or(E_NOINTERFACE.into())
    }
    fn CreateTexture2D(
        &self,
        d: *const D3D10_TEXTURE2D_DESC,
        init: *const D3D10_SUBRESOURCE_DATA,
    ) -> Result<ID3D10Texture2D> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let mut desc: D3D11_TEXTURE2D_DESC = same(unsafe { &*d });
        desc.MiscFlags = misc_up(desc.MiscFlags);
        let mut p = std::ptr::null_mut();
        vcall!(
            self.d11(),
            CreateTexture2D,
            &desc,
            init as *const D3D11_SUBRESOURCE_DATA,
            &mut p
        )
        .ok()?;
        let t: Option<IUnknown> = adopt(p);
        conv(t.as_ref()).ok_or(E_NOINTERFACE.into())
    }
    fn CreateTexture3D(
        &self,
        d: *const D3D10_TEXTURE3D_DESC,
        init: *const D3D10_SUBRESOURCE_DATA,
    ) -> Result<ID3D10Texture3D> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let mut desc: D3D11_TEXTURE3D_DESC = same(unsafe { &*d });
        desc.MiscFlags = misc_up(desc.MiscFlags);
        let mut p = std::ptr::null_mut();
        vcall!(
            self.d11(),
            CreateTexture3D,
            &desc,
            init as *const D3D11_SUBRESOURCE_DATA,
            &mut p
        )
        .ok()?;
        let t: Option<IUnknown> = adopt(p);
        conv(t.as_ref()).ok_or(E_NOINTERFACE.into())
    }
    fn CreateShaderResourceView(
        &self,
        r: Ref<ID3D10Resource>,
        d: *const D3D10_SHADER_RESOURCE_VIEW_DESC,
        out: OutRef<ID3D10ShaderResourceView>,
    ) -> Result<()> {
        self.srv10(r, d as *const D3D10_SHADER_RESOURCE_VIEW_DESC1, out)
    }
    fn CreateRenderTargetView(
        &self,
        r: Ref<ID3D10Resource>,
        d: *const D3D10_RENDER_TARGET_VIEW_DESC,
        out: OutRef<ID3D10RenderTargetView>,
    ) -> Result<()> {
        let r: Option<ID3D11Resource> = conv(r.as_ref());
        let desc = (!d.is_null()).then(|| {
            let mut t = D3D11_RENDER_TARGET_VIEW_DESC::default();
            // SAFETY: the D3D10 description is a prefix of D3D11's (same members).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    d as *const u8,
                    &mut t as *mut _ as *mut u8,
                    std::mem::size_of::<D3D10_RENDER_TARGET_VIEW_DESC>(),
                )
            };
            t
        });
        let mut p = std::ptr::null_mut();
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        let hr = vcall!(
            self.d11(),
            CreateRenderTargetView,
            raw_of(&r),
            dp,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateDepthStencilView(
        &self,
        r: Ref<ID3D10Resource>,
        d: *const D3D10_DEPTH_STENCIL_VIEW_DESC,
        out: OutRef<ID3D10DepthStencilView>,
    ) -> Result<()> {
        let r: Option<ID3D11Resource> = conv(r.as_ref());
        let desc = (!d.is_null()).then(|| {
            // SAFETY: checked pointer.
            let s = unsafe { &*d };
            let mut t = D3D11_DEPTH_STENCIL_VIEW_DESC {
                Format: s.Format,
                ViewDimension: D3D11_DSV_DIMENSION(s.ViewDimension.0),
                Flags: 0,
                ..Default::default()
            };
            // SAFETY: the unions hold the same members.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &s.Anonymous as *const _ as *const u8,
                    &mut t.Anonymous as *mut _ as *mut u8,
                    std::mem::size_of::<D3D10_DEPTH_STENCIL_VIEW_DESC_0>(),
                )
            };
            t
        });
        let mut p = std::ptr::null_mut();
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        let hr = vcall!(
            self.d11(),
            CreateDepthStencilView,
            raw_of(&r),
            dp,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateInputLayout(
        &self,
        e: *const D3D10_INPUT_ELEMENT_DESC,
        n: u32,
        code: *const c_void,
        len: usize,
        out: OutRef<ID3D10InputLayout>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateInputLayout,
            e as *const D3D11_INPUT_ELEMENT_DESC,
            n,
            code,
            len,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateVertexShader(
        &self,
        code: *const c_void,
        len: usize,
        out: OutRef<ID3D10VertexShader>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateVertexShader,
            code,
            len,
            std::ptr::null_mut(),
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateGeometryShader(
        &self,
        code: *const c_void,
        len: usize,
        out: OutRef<ID3D10GeometryShader>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateGeometryShader,
            code,
            len,
            std::ptr::null_mut(),
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateGeometryShaderWithStreamOutput(
        &self,
        code: *const c_void,
        len: usize,
        decl: *const D3D10_SO_DECLARATION_ENTRY,
        n: u32,
        stride: u32,
        out: OutRef<ID3D10GeometryShader>,
    ) -> Result<()> {
        let entries: Vec<D3D11_SO_DECLARATION_ENTRY> = if decl.is_null() {
            Vec::new()
        } else {
            // SAFETY: the app passes `n` entries.
            unsafe { std::slice::from_raw_parts(decl, n as usize) }
                .iter()
                .map(|e| D3D11_SO_DECLARATION_ENTRY {
                    Stream: 0,
                    SemanticName: e.SemanticName,
                    SemanticIndex: e.SemanticIndex,
                    StartComponent: e.StartComponent,
                    ComponentCount: e.ComponentCount,
                    OutputSlot: e.OutputSlot,
                })
                .collect()
        };
        // D3D10's one stride: required for a single-buffer declaration, not allowed for
        // several buffers (one entry each) or without a declaration
        let multi = entries.iter().any(|e| e.OutputSlot > 0);
        if (stride == 0) != (entries.is_empty() || multi) {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        let strides = [stride];
        let (sp, sn) = if stride == 0 {
            (std::ptr::null(), 0)
        } else {
            (strides.as_ptr(), 1)
        };
        let dp = if decl.is_null() {
            std::ptr::null()
        } else {
            entries.as_ptr()
        };
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateGeometryShaderWithStreamOutput,
            code,
            len,
            dp,
            n,
            sp,
            sn,
            0,
            std::ptr::null_mut(),
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreatePixelShader(
        &self,
        code: *const c_void,
        len: usize,
        out: OutRef<ID3D10PixelShader>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreatePixelShader,
            code,
            len,
            std::ptr::null_mut(),
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateBlendState(
        &self,
        d: *const D3D10_BLEND_DESC,
        out: OutRef<ID3D10BlendState>,
    ) -> Result<()> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let desc = blend_up(unsafe { &*d });
        let mut p = std::ptr::null_mut();
        let hr = vcall!(self.d11(), CreateBlendState, &desc, out_ptr(&out, &mut p));
        created(hr, p, out)
    }
    fn CreateDepthStencilState(
        &self,
        d: *const D3D10_DEPTH_STENCIL_DESC,
        out: OutRef<ID3D10DepthStencilState>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateDepthStencilState,
            d as *const D3D11_DEPTH_STENCIL_DESC,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateRasterizerState(
        &self,
        d: *const D3D10_RASTERIZER_DESC,
        out: OutRef<ID3D10RasterizerState>,
    ) -> Result<()> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let s = unsafe { &*d };
        let desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_MODE(s.FillMode.0),
            CullMode: D3D11_CULL_MODE(s.CullMode.0),
            FrontCounterClockwise: s.FrontCounterClockwise,
            DepthBias: s.DepthBias,
            DepthBiasClamp: s.DepthBiasClamp,
            SlopeScaledDepthBias: s.SlopeScaledDepthBias,
            DepthClipEnable: s.DepthClipEnable,
            ScissorEnable: s.ScissorEnable,
            MultisampleEnable: s.MultisampleEnable,
            AntialiasedLineEnable: s.AntialiasedLineEnable,
        };
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateRasterizerState,
            &desc,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateSamplerState(
        &self,
        d: *const D3D10_SAMPLER_DESC,
        out: OutRef<ID3D10SamplerState>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateSamplerState,
            d as *const D3D11_SAMPLER_DESC,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateQuery(&self, d: *const D3D10_QUERY_DESC, out: OutRef<ID3D10Query>) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreateQuery,
            d as *const D3D11_QUERY_DESC,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreatePredicate(
        &self,
        d: *const D3D10_QUERY_DESC,
        out: OutRef<ID3D10Predicate>,
    ) -> Result<()> {
        let mut p = std::ptr::null_mut();
        let hr = vcall!(
            self.d11(),
            CreatePredicate,
            d as *const D3D11_QUERY_DESC,
            out_ptr(&out, &mut p)
        );
        created(hr, p, out)
    }
    fn CreateCounter(
        &self,
        _d: *const D3D10_COUNTER_DESC,
        out: OutRef<ID3D10Counter>,
    ) -> Result<()> {
        let _ = out.write(None);
        Err(DXGI_ERROR_UNSUPPORTED.into())
    }
    fn CheckFormatSupport(&self, format: DXGI_FORMAT) -> Result<u32> {
        let mut s = 0u32;
        vcall!(self.d11(), CheckFormatSupport, format, &mut s).ok()?;
        Ok(s)
    }
    fn CheckMultisampleQualityLevels(&self, format: DXGI_FORMAT, samples: u32) -> Result<u32> {
        let mut q = 0u32;
        vcall!(
            self.d11(),
            CheckMultisampleQualityLevels,
            format,
            samples,
            &mut q
        )
        .ok()?;
        Ok(q)
    }
    fn CheckCounterInfo(&self, info: *mut D3D10_COUNTER_INFO) {
        if !info.is_null() {
            // SAFETY: out pointer per API: no device-dependent counters.
            unsafe { *info = D3D10_COUNTER_INFO::default() };
        }
    }
    fn CheckCounter(
        &self,
        _d: *const D3D10_COUNTER_DESC,
        _t: *mut D3D10_COUNTER_TYPE,
        _a: *mut u32,
        _n: PSTR,
        _nl: *mut u32,
        _u: PSTR,
        _ul: *mut u32,
        _s: PSTR,
        _sl: *mut u32,
    ) -> Result<()> {
        Err(E_INVALIDARG.into())
    }
    fn GetCreationFlags(&self) -> u32 {
        self.flags
    }
    fn OpenSharedResource(
        &self,
        h: HANDLE,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        vcall!(self.d11(), OpenSharedResource, h, riid, out).ok()
    }
    fn SetTextFilterSize(&self, _w: u32, _h: u32) {}
    fn GetTextFilterSize(&self, w: *mut u32, h: *mut u32) {
        // SAFETY: optional out pointers per API.
        unsafe {
            if !w.is_null() {
                *w = 0;
            }
            if !h.is_null() {
                *h = 0;
            }
        }
    }
}

impl Device_Impl {
    fn srv10<U: Interface>(
        &self,
        r: Ref<ID3D10Resource>,
        d: *const D3D10_SHADER_RESOURCE_VIEW_DESC1,
        out: OutRef<U>,
    ) -> Result<()> {
        let r: Option<ID3D11Resource> = conv(r.as_ref());
        let desc = (!d.is_null()).then(|| {
            let mut t = D3D11_SHADER_RESOURCE_VIEW_DESC::default();
            // SAFETY: the D3D10(.1) description is a prefix of D3D11's (same dimension
            // numbers, same members); the app passes at least the D3D10 one.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    d as *const u8,
                    &mut t as *mut _ as *mut u8,
                    std::mem::size_of::<D3D10_SHADER_RESOURCE_VIEW_DESC>(),
                )
            };
            t
        });
        let mut p = std::ptr::null_mut();
        let dp = desc.as_ref().map_or(std::ptr::null(), |d| d as *const _);
        let pp = if out.is_null() {
            std::ptr::null_mut()
        } else {
            &mut p as *mut _
        };
        let hr = vcall!(self.d11(), CreateShaderResourceView, raw_of(&r), dp, pp);
        created(hr, p, out)
    }
}

impl ID3D10Device1_Impl for Device_Impl {
    fn CreateShaderResourceView1(
        &self,
        r: Ref<ID3D10Resource>,
        d: *const D3D10_SHADER_RESOURCE_VIEW_DESC1,
        out: OutRef<ID3D10ShaderResourceView1>,
    ) -> Result<()> {
        self.srv10(r, d, out)
    }
    fn CreateBlendState1(
        &self,
        d: *const D3D10_BLEND_DESC1,
        out: OutRef<ID3D10BlendState1>,
    ) -> Result<()> {
        if d.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let desc = blend1_up(unsafe { &*d });
        let mut p = std::ptr::null_mut();
        let hr = vcall!(self.d11(), CreateBlendState, &desc, out_ptr(&out, &mut p));
        created(hr, p, out)
    }
    fn GetFeatureLevel(&self) -> D3D10_FEATURE_LEVEL1 {
        D3D10_FEATURE_LEVEL1(self.level.0.min(D3D10_FEATURE_LEVEL_10_1.0))
    }
}

impl ID3D10Multithread_Impl for Device_Impl {
    fn Enter(&self) {
        self.mt.enter();
    }
    fn Leave(&self) {
        self.mt.leave();
    }
    fn SetMultithreadProtected(&self, on: BOOL) -> BOOL {
        BOOL(i32::from(self.mt.set_protected(on.as_bool())))
    }
    fn GetMultithreadProtected(&self) -> BOOL {
        BOOL(i32::from(self.mt.protected()))
    }
}

/// ID3D11Multithread of the immediate context: the device's ID3D10Multithread flag.
impl ID3D11Multithread_Impl for Context_Impl {
    fn Enter(&self) {
        self.mt.enter();
    }
    fn Leave(&self) {
        self.mt.leave();
    }
    fn SetMultithreadProtected(&self, on: BOOL) -> BOOL {
        BOOL(i32::from(self.mt.set_protected(on.as_bool())))
    }
    fn GetMultithreadProtected(&self) -> BOOL {
        BOOL(i32::from(self.mt.protected()))
    }
}

impl Device_Impl {
    /// IDXGIDevice::CreateSurface: `n` single-mip 2D textures of `desc`, bound as the DXGI
    /// usage says (render target output, shader input, unordered access).
    pub(super) fn create_surface(
        &self,
        desc: *const DXGI_SURFACE_DESC,
        n: u32,
        usage: DXGI_USAGE,
        _shared: *const DXGI_SHARED_RESOURCE,
        out: *mut Option<IDXGISurface>,
    ) -> Result<()> {
        if desc.is_null() || n == 0 || out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked pointer.
        let d = unsafe { &*desc };
        let mut bind = 0u32;
        if usage.0 & DXGI_USAGE_RENDER_TARGET_OUTPUT.0 != 0 {
            bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
        }
        if usage.0 & DXGI_USAGE_SHADER_INPUT.0 != 0 {
            bind |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
        }
        if usage.0 & DXGI_USAGE_UNORDERED_ACCESS.0 != 0 {
            bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
        }
        let t = D3D11_TEXTURE2D_DESC {
            Width: d.Width,
            Height: d.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: d.Format,
            SampleDesc: d.SampleDesc,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut made = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let mut p = std::ptr::null_mut();
            vcall!(self.d11(), CreateTexture2D, &t, std::ptr::null(), &mut p).ok()?;
            let tex: Option<IUnknown> = adopt(p);
            made.push(conv::<IUnknown, IDXGISurface>(tex.as_ref()).ok_or(Error::from(E_FAIL))?);
        }
        for (i, s) in made.into_iter().enumerate() {
            // SAFETY: the app passes room for `n` surfaces.
            unsafe { out.add(i).write(Some(s)) };
        }
        Ok(())
    }
}
