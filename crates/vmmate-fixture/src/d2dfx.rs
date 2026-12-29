// `--d2d-effects`: Direct2D effect chains drawn offscreen and read back
// (docs/designs/d2d-effects.md). Chain A, built-in effects: Flood (blue) under
// ColorMatrix(GaussianBlur(bitmap)) through Composite, drawn at offset (8, 8). Chain B, an app
// effect: a custom ID2D1EffectImpl + ID2D1DrawTransform whose pixel shader (compiled here with
// D3DCompile) inverts premultiplied colour and scales it by a constant-buffer tint. Expected
// pixels come from vmmate-d2dfx's CPU reference (same kernels) for A and from the shader's
// formula for B; tolerance 3/255 (8-bit target, 16-bit float intermediates).
// One line `d2dfx: {...}` on stdout; exit 0 pass, 1 mismatch, 2 nothing drawn (Wine's d2d1
// without vmmate-d2dfx draws no effect), 3 setup failure.

use std::cell::{Cell, RefCell};
use vmmate_d2dfx::cpu::{self, Image};
use vmmate_d2dfx::graph::{NoDraw, Node, Op, plan};
use vmmate_d2dfx::rect::Rect;
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_core::{GUID, HRESULT, IUnknown, IUnknownImpl, Interface, PCSTR, Ref, implement, s, w};
use windows_numerics::Vector2;

const SRC: u32 = 16; // source bitmap side
const TGT: u32 = 64; // target side
const TOL: i32 = 3;
const CLSID_INVERT: GUID = GUID::from_u128(0x7d1d7b2e_5a1c_4a8e_9a31_6e0f5d2a7c01);
const CLSID_REWIRE: GUID = GUID::from_u128(0x7d1d7b2e_5a1c_4a8e_9a31_6e0f5d2a7c03);
const CLSID_GROW: GUID = GUID::from_u128(0x7d1d7b2e_5a1c_4a8e_9a31_6e0f5d2a7c04);
const E_INVALIDARG_CODE: i32 = 0x8007_0057_u32 as i32;
const D2DERR_WRONG_STATE: u32 = 0x8899_0001;
const PS_INVERT: GUID = GUID::from_u128(0x7d1d7b2e_5a1c_4a8e_9a31_6e0f5d2a7c02);
const TINT: [f32; 4] = [1.0, 0.5, 0.25, 1.0];

const INVERT_HLSL: &str = "cbuffer C : register(b0) { float4 tint; };\n\
Texture2D InputTexture0 : register(t0);\nSamplerState InputSampler0 : register(s0);\n\
float4 main(float4 pos : SV_POSITION, float4 scene : SCENE_POSITION, float4 uv0 : TEXCOORD0) : SV_Target {\n\
    float4 c = InputTexture0.Sample(InputSampler0, uv0.xy);\n\
    return float4((c.a - c.rgb) * tint.rgb, c.a);\n}\n";

const INVERT_XML: &str = "<?xml version='1.0'?><Effect>\
<Property name='DisplayName' type='string' value='vmmate invert'/>\
<Property name='Author' type='string' value='vmmate'/>\
<Property name='Category' type='string' value='Test'/>\
<Property name='Description' type='string' value='Inverts premultiplied colour times a tint'/>\
<Inputs><Input name='Source'/></Inputs></Effect>\0";

const GROW_XML: &str = "<?xml version='1.0'?><Effect>\
<Property name='DisplayName' type='string' value='vmmate grow'/>\
<Property name='Author' type='string' value='vmmate'/>\
<Property name='Category' type='string' value='Test'/>\
<Property name='Description' type='string' value='Input count changes between calls'/>\
<Inputs><Input name='A'/><Input name='B'/></Inputs></Effect>\0";

/// Source pixel (x, y) as straight BGRA bytes before premultiplication.
fn src_straight(x: u32, y: u32) -> [u8; 4] {
    let inside = (4..12).contains(&x) && (4..12).contains(&y);
    let a = if inside { 255 } else { 128 };
    [128, (y * 16) as u8, (x * 16) as u8, a] // b, g, r, a
}

fn src_premul() -> Vec<u8> {
    let mut v = Vec::new();
    for y in 0..SRC {
        for x in 0..SRC {
            let [b, g, r, a] = src_straight(x, y);
            let m = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
            v.extend_from_slice(&[m(b), m(g), m(r), a]);
        }
    }
    v
}

fn unorm(v: u8) -> f32 {
    v as f32 / 255.0
}

/// The source bitmap as a CPU image (premultiplied RGBA floats).
fn src_image(bytes: &[u8]) -> Image {
    Image::from_fn(Rect::new(0, 0, SRC as i64, SRC as i64), |x, y| {
        let i = ((y as u32 * SRC + x as u32) * 4) as usize;
        [
            unorm(bytes[i + 2]),
            unorm(bytes[i + 1]),
            unorm(bytes[i]),
            unorm(bytes[i + 3]),
        ]
    })
}

type CompileFn = unsafe extern "system" fn(
    *const core::ffi::c_void,
    usize,
    PCSTR,
    *const core::ffi::c_void,
    *mut core::ffi::c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut Option<ID3DBlob>,
    *mut Option<ID3DBlob>,
) -> HRESULT;

fn compile_ps(src: &str) -> Result<Vec<u8>, String> {
    // SAFETY: plain library load and symbol lookup; the symbol is D3DCompile.
    unsafe {
        let h: HMODULE =
            LoadLibraryW(w!("d3dcompiler_47.dll")).map_err(|e| format!("d3dcompiler_47: {e}"))?;
        let f = GetProcAddress(h, s!("D3DCompile")).ok_or("no D3DCompile")?;
        let f: CompileFn = std::mem::transmute(f);
        let (mut code, mut err) = (None, None);
        let hr = f(
            src.as_ptr().cast(),
            src.len(),
            s!("invert"),
            std::ptr::null(),
            std::ptr::null_mut(),
            s!("main"),
            s!("ps_4_0"),
            0,
            0,
            &mut code,
            &mut err,
        );
        let bytes = |b: &ID3DBlob| {
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                .to_vec()
        };
        match code {
            Some(c) if hr.is_ok() => Ok(bytes(&c)),
            _ => Err(format!(
                "D3DCompile {hr:?}: {}",
                err.map(|e| String::from_utf8_lossy(&bytes(&e)).into_owned())
                    .unwrap_or_default()
            )),
        }
    }
}

thread_local! {
    static PS_CODE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[implement(ID2D1EffectImpl, ID2D1DrawTransform)]
struct Invert {
    info: RefCell<Option<ID2D1DrawInfo>>,
}

impl ID2D1EffectImpl_Impl for Invert_Impl {
    fn Initialize(
        &self,
        ctx: Ref<ID2D1EffectContext>,
        graph: Ref<ID2D1TransformGraph>,
    ) -> windows_core::Result<()> {
        let code = PS_CODE.with(|c| c.borrow().clone());
        // SAFETY: live COM objects handed to us for this call.
        unsafe {
            ctx.ok()?.LoadPixelShader(&PS_INVERT, &code)?;
            let me: ID2D1DrawTransform = self.to_interface();
            graph.ok()?.SetSingleTransformNode(&me)
        }
    }
    fn PrepareForRender(&self, _t: D2D1_CHANGE_TYPE) -> windows_core::Result<()> {
        let cb: Vec<u8> = TINT.iter().flat_map(|f| f.to_le_bytes()).collect();
        match self.info.borrow().as_ref() {
            // SAFETY: the draw info D2D gave us in SetDrawInfo.
            Some(i) => unsafe { i.SetPixelShaderConstantBuffer(&cb) },
            None => Ok(()),
        }
    }
    fn SetGraph(&self, _g: Ref<ID2D1TransformGraph>) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl ID2D1DrawTransform_Impl for Invert_Impl {
    fn SetDrawInfo(&self, info: Ref<ID2D1DrawInfo>) -> windows_core::Result<()> {
        let info = info.ok()?.clone();
        // SAFETY: a live draw info.
        unsafe { info.SetPixelShader(&PS_INVERT, D2D1_PIXEL_OPTIONS_NONE)? };
        *self.info.borrow_mut() = Some(info);
        Ok(())
    }
}

impl ID2D1Transform_Impl for Invert_Impl {
    fn MapOutputRectToInputRects(
        &self,
        out: *const RECT,
        ins: *mut RECT,
        n: u32,
    ) -> windows_core::Result<()> {
        if n != 1 || out.is_null() || ins.is_null() {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: D2D passes one output rect and room for n input rects.
        unsafe { *ins = *out };
        Ok(())
    }
    fn MapInputRectsToOutputRect(
        &self,
        ins: *const RECT,
        _o: *const RECT,
        n: u32,
        out: *mut RECT,
        oo: *mut RECT,
    ) -> windows_core::Result<()> {
        if n != 1 || ins.is_null() || out.is_null() {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: one input rect, two out rects.
        unsafe {
            *out = *ins;
            if !oo.is_null() {
                *oo = RECT::default();
            }
        }
        Ok(())
    }
    fn MapInvalidRect(&self, _i: u32, r: &RECT) -> windows_core::Result<RECT> {
        Ok(*r)
    }
}

impl ID2D1TransformNode_Impl for Invert_Impl {
    fn GetInputCount(&self) -> u32 {
        1
    }
}

/// Review d2d3 L2: an app effect whose transform rewires its own graph from inside
/// MapInputRectsToOutputRect (offset -> this transform -> effect input, then a single node), so
/// GetImageLocalBounds' graph walk must not touch the freed offset node afterwards.
#[implement(ID2D1EffectImpl, ID2D1Transform)]
struct Rewire {
    graph: RefCell<Option<ID2D1TransformGraph>>,
    rewired: Cell<bool>,
}

impl ID2D1EffectImpl_Impl for Rewire_Impl {
    fn Initialize(
        &self,
        ctx: Ref<ID2D1EffectContext>,
        graph: Ref<ID2D1TransformGraph>,
    ) -> windows_core::Result<()> {
        // SAFETY: live COM objects handed to us for this call.
        unsafe {
            let g = graph.ok()?;
            let offset = ctx.ok()?.CreateOffsetTransform(POINT { x: 0, y: 0 })?;
            let me: ID2D1Transform = self.to_interface();
            g.AddNode(&me)?;
            g.AddNode(&offset)?;
            g.ConnectToEffectInput(0, &me, 0)?;
            g.ConnectNode(&me, &offset, 0)?;
            g.SetOutputNode(&offset)?;
            *self.graph.borrow_mut() = Some(g.clone());
        }
        Ok(())
    }
    fn PrepareForRender(&self, _t: D2D1_CHANGE_TYPE) -> windows_core::Result<()> {
        Ok(())
    }
    fn SetGraph(&self, _g: Ref<ID2D1TransformGraph>) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl ID2D1Transform_Impl for Rewire_Impl {
    fn MapOutputRectToInputRects(
        &self,
        out: *const RECT,
        ins: *mut RECT,
        n: u32,
    ) -> windows_core::Result<()> {
        if n != 1 || out.is_null() || ins.is_null() {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: D2D passes one output rect and room for n input rects.
        unsafe { *ins = *out };
        Ok(())
    }
    fn MapInputRectsToOutputRect(
        &self,
        ins: *const RECT,
        _o: *const RECT,
        n: u32,
        out: *mut RECT,
        oo: *mut RECT,
    ) -> windows_core::Result<()> {
        if n != 1 || ins.is_null() || out.is_null() {
            return Err(E_NOTIMPL.into());
        }
        if !self.rewired.replace(true) {
            let g = self.graph.borrow().clone();
            if let Some(g) = g {
                let me: ID2D1Transform = self.to_interface();
                // SAFETY: the graph D2D gave us in Initialize; frees the offset node.
                unsafe { g.SetSingleTransformNode(&me)? };
            }
        }
        // SAFETY: one input rect, two out rects.
        unsafe {
            *out = *ins;
            if !oo.is_null() {
                *oo = RECT::default();
            }
        }
        Ok(())
    }
    fn MapInvalidRect(&self, _i: u32, r: &RECT) -> windows_core::Result<RECT> {
        Ok(*r)
    }
}

impl ID2D1TransformNode_Impl for Rewire_Impl {
    fn GetInputCount(&self) -> u32 {
        1
    }
}

unsafe extern "system" fn rewire_factory(out: windows_core::OutRef<IUnknown>) -> HRESULT {
    let obj: IUnknown = Rewire {
        graph: RefCell::new(None),
        rewired: Cell::new(false),
    }
    .into();
    match out.write(Some(obj)) {
        Ok(()) => HRESULT(0),
        Err(e) => e.code(),
    }
}

/// Review d2d-effects-draw H1: a transform whose GetInputCount answers 1, 2, 1, 2, ... (an app may
/// return anything): AddNode sizes the node for 1 input, then ConnectToEffectInput(0, node, 1) and
/// SetSingleTransformNode (2 effect inputs) see 2. d2d1 must refuse both (E_INVALIDARG) instead of
/// writing past the node's per-input array. Results in GROW_HR (connect, single).
#[implement(ID2D1EffectImpl, ID2D1Transform)]
struct Grow {
    calls: Cell<u32>,
}

thread_local! {
    static GROW_HR: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

impl ID2D1EffectImpl_Impl for Grow_Impl {
    fn Initialize(
        &self,
        _ctx: Ref<ID2D1EffectContext>,
        graph: Ref<ID2D1TransformGraph>,
    ) -> windows_core::Result<()> {
        let g = graph.ok()?;
        let me: ID2D1Transform = self.to_interface();
        // SAFETY: the live graph D2D hands us for this call.
        let connect = unsafe {
            g.AddNode(&me)?;
            g.ConnectToEffectInput(0, &me, 1)
        };
        // SAFETY: as above.
        let single = unsafe { g.SetSingleTransformNode(&me) };
        let code = |r: windows_core::Result<()>| r.map_or_else(|x| x.code().0, |()| 0);
        GROW_HR.with(|c| c.set(Some((code(connect), code(single)))));
        Ok(())
    }
    fn PrepareForRender(&self, _t: D2D1_CHANGE_TYPE) -> windows_core::Result<()> {
        Ok(())
    }
    fn SetGraph(&self, _g: Ref<ID2D1TransformGraph>) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl ID2D1Transform_Impl for Grow_Impl {
    fn MapOutputRectToInputRects(
        &self,
        _out: *const RECT,
        _ins: *mut RECT,
        _n: u32,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn MapInputRectsToOutputRect(
        &self,
        _ins: *const RECT,
        _o: *const RECT,
        _n: u32,
        _out: *mut RECT,
        _oo: *mut RECT,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn MapInvalidRect(&self, _i: u32, r: &RECT) -> windows_core::Result<RECT> {
        Ok(*r)
    }
}

impl ID2D1TransformNode_Impl for Grow_Impl {
    fn GetInputCount(&self) -> u32 {
        let n = self.calls.get();
        self.calls.set(n.wrapping_add(1));
        1 + (n & 1)
    }
}

unsafe extern "system" fn grow_factory(out: windows_core::OutRef<IUnknown>) -> HRESULT {
    let obj: IUnknown = Grow {
        calls: Cell::new(0),
    }
    .into();
    match out.write(Some(obj)) {
        Ok(()) => HRESULT(0),
        Err(e) => e.code(),
    }
}

/// Review d2d3 L3: a BitmapSource effect over an 8x4 WIC bitmap, rotated 90 degrees.
unsafe fn bitmap_source_rotated(dc: &ID2D1DeviceContext) -> Result<(ID2D1Image, IUnknown), String> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    let e = |w: &'static str| move |err: windows_core::Error| format!("{w}: {err}");
    // SAFETY: COM and WIC calls with valid arguments.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(e("WIC factory"))?;
        let wb = wic
            .CreateBitmap(8, 4, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnDemand)
            .map_err(e("WIC bitmap"))?;
        let unk: IUnknown = wb.cast().map_err(e("WIC IUnknown"))?;
        let bs = dc
            .CreateEffect(&CLSID_D2D1BitmapSource)
            .map_err(e("BitmapSource"))?;
        bs.SetValue(
            0,
            D2D1_PROPERTY_TYPE_IUNKNOWN,
            &(unk.as_raw() as usize).to_le_bytes(),
        )
        .map_err(e("WicBitmapSource"))?;
        // D2D1_BITMAPSOURCE_PROP_ORIENTATION = D2D1_BITMAPSOURCE_ORIENTATION_ROTATE_CLOCKWISE90
        bs.SetValue(5, D2D1_PROPERTY_TYPE_ENUM, &6u32.to_le_bytes())
            .map_err(e("Orientation"))?;
        // the property store may not hold a reference (Wine's does not): the caller keeps unk alive
        Ok((bs.GetOutput().map_err(e("BitmapSource output"))?, unk))
    }
}

unsafe extern "system" fn invert_factory(out: windows_core::OutRef<IUnknown>) -> HRESULT {
    let obj: IUnknown = Invert {
        info: RefCell::new(None),
    }
    .into();
    match out.write(Some(obj)) {
        Ok(()) => HRESULT(0),
        Err(e) => e.code(),
    }
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

struct Readback {
    px: Vec<u8>, // BGRA, TGT x TGT
}

impl Readback {
    fn rgba(&self, x: u32, y: u32) -> [i32; 4] {
        let i = ((y * TGT + x) * 4) as usize;
        [
            self.px[i + 2] as i32,
            self.px[i + 1] as i32,
            self.px[i] as i32,
            self.px[i + 3] as i32,
        ]
    }
}

fn to8(p: [f32; 4]) -> [i32; 4] {
    p.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as i32)
}

type CreateFactoryFn = unsafe extern "system" fn(
    D2D1_FACTORY_TYPE,
    *const GUID,
    *const D2D1_FACTORY_OPTIONS,
    *mut *mut core::ffi::c_void,
) -> HRESULT;

pub(crate) fn d2d_factory() -> Result<ID2D1Factory1, String> {
    // SAFETY: plain library load and symbol lookup (d2d1 loaded only by this mode, so the
    // other fixture modes keep their import set); the symbol is D2D1CreateFactory.
    unsafe {
        let h = LoadLibraryW(w!("d2d1.dll")).map_err(|e| format!("d2d1: {e}"))?;
        let f = GetProcAddress(h, s!("D2D1CreateFactory")).ok_or("no D2D1CreateFactory")?;
        let f: CreateFactoryFn = std::mem::transmute(f);
        let mut p = std::ptr::null_mut();
        f(
            D2D1_FACTORY_TYPE_SINGLE_THREADED,
            &ID2D1Factory1::IID,
            std::ptr::null(),
            &mut p,
        )
        .ok()
        .map_err(|e| e.to_string())?;
        Ok(ID2D1Factory1::from_raw(p))
    }
}

fn run_inner() -> Result<(i32, String), String> {
    let e = |w: &'static str| move |err: windows_core::Error| format!("{w}: {err}");
    PS_CODE.with(|c| compile_ps(INVERT_HLSL).map(|v| *c.borrow_mut() = v))?;
    // SAFETY: Direct3D 11 / Direct2D calls with valid arguments; objects live for this scope.
    unsafe {
        let mut dev = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )
        .map_err(e("D3D11CreateDevice"))?;
        let dev = dev.ok_or("no device")?;
        let dxgi: IDXGIDevice = dev.cast().map_err(e("IDXGIDevice"))?;
        let factory = d2d_factory()?;
        factory
            .RegisterEffectFromString(
                &CLSID_INVERT,
                windows_core::PCWSTR(INVERT_XML.encode_utf16().collect::<Vec<_>>().as_ptr()),
                None,
                Some(invert_factory),
            )
            .map_err(e("RegisterEffectFromString"))?;
        factory
            .RegisterEffectFromString(
                &CLSID_REWIRE,
                windows_core::PCWSTR(INVERT_XML.encode_utf16().collect::<Vec<_>>().as_ptr()),
                None,
                Some(rewire_factory),
            )
            .map_err(e("RegisterEffectFromString rewire"))?;
        factory
            .RegisterEffectFromString(
                &CLSID_GROW,
                windows_core::PCWSTR(GROW_XML.encode_utf16().collect::<Vec<_>>().as_ptr()),
                None,
                Some(grow_factory),
            )
            .map_err(e("RegisterEffectFromString grow"))?;
        let d2d = factory.CreateDevice(&dxgi).map_err(e("CreateDevice"))?;
        let dc = d2d
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(e("CreateDeviceContext"))?;
        let fmt = D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        };
        let props = |opt: D2D1_BITMAP_OPTIONS| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: fmt,
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: opt,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let src_bytes = src_premul();
        let src = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: SRC,
                    height: SRC,
                },
                Some(src_bytes.as_ptr().cast()),
                SRC * 4,
                &props(D2D1_BITMAP_OPTIONS_NONE),
            )
            .map_err(e("CreateBitmap src"))?;
        let target = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: TGT,
                    height: TGT,
                },
                None,
                0,
                &props(D2D1_BITMAP_OPTIONS_TARGET),
            )
            .map_err(e("CreateBitmap target"))?;
        let read = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: TGT,
                    height: TGT,
                },
                None,
                0,
                &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
            )
            .map_err(e("CreateBitmap read"))?;

        // chain A
        let flood = dc.CreateEffect(&CLSID_D2D1Flood).map_err(e("Flood"))?;
        flood
            .SetValue(
                0,
                D2D1_PROPERTY_TYPE_VECTOR4,
                &floats(&[0.0, 0.0, 1.0, 1.0]),
            )
            .map_err(e("flood colour"))?;
        let blur = dc
            .CreateEffect(&CLSID_D2D1GaussianBlur)
            .map_err(e("GaussianBlur"))?;
        blur.SetValue(0, D2D1_PROPERTY_TYPE_FLOAT, &floats(&[1.5]))
            .map_err(e("blur sigma"))?;
        blur.SetInput(0, &src, true);
        let mut mm = [0f32; 20];
        // D2D1_MATRIX_5X4_F, row r column c = mm[4r + c]: r' = 0.25 r + 0.75 g, g' = g, b' = b, a' = a
        mm[0] = 0.25;
        mm[4] = 0.75;
        mm[5] = 1.0;
        mm[10] = 1.0;
        mm[15] = 1.0;
        let matrix = dc
            .CreateEffect(&CLSID_D2D1ColorMatrix)
            .map_err(e("ColorMatrix"))?;
        matrix
            .SetValue(0, D2D1_PROPERTY_TYPE_MATRIX_5X4, &floats(&mm))
            .map_err(e("matrix"))?;
        let blur_out = blur.GetOutput().map_err(e("blur output"))?;
        matrix.SetInput(0, &blur_out, true);
        let comp = dc
            .CreateEffect(&CLSID_D2D1Composite)
            .map_err(e("Composite"))?;
        let flood_out = flood.GetOutput().map_err(e("flood output"))?;
        let matrix_out = matrix.GetOutput().map_err(e("matrix output"))?;
        comp.SetInput(0, &flood_out, true);
        comp.SetInput(1, &matrix_out, true);
        let comp_out = comp.GetOutput().map_err(e("composite output"))?;

        // chain B
        let inv = dc.CreateEffect(&CLSID_INVERT).map_err(e("custom effect"))?;
        inv.SetInput(0, &src, true);
        let inv_out = inv.GetOutput().map_err(e("custom output"))?;

        // chain C (d2d-v2 built-ins): Saturation -> HueRotation -> Scale about (4, 4)
        let sat = dc
            .CreateEffect(&CLSID_D2D1Saturation)
            .map_err(e("Saturation"))?;
        sat.SetValue(0, D2D1_PROPERTY_TYPE_FLOAT, &floats(&[0.4]))
            .map_err(e("saturation"))?;
        sat.SetInput(0, &src, true);
        let hue = dc
            .CreateEffect(&CLSID_D2D1HueRotation)
            .map_err(e("HueRotation"))?;
        hue.SetValue(0, D2D1_PROPERTY_TYPE_FLOAT, &floats(&[60.0]))
            .map_err(e("hue angle"))?;
        let sat_out = sat.GetOutput().map_err(e("saturation output"))?;
        hue.SetInput(0, &sat_out, true);
        let scale = dc.CreateEffect(&CLSID_D2D1Scale).map_err(e("Scale"))?;
        scale
            .SetValue(0, D2D1_PROPERTY_TYPE_VECTOR2, &floats(&[2.0, 2.0]))
            .map_err(e("scale"))?;
        scale
            .SetValue(1, D2D1_PROPERTY_TYPE_VECTOR2, &floats(&[4.0, 4.0]))
            .map_err(e("scale centre"))?;
        // nearest neighbour: exact on the CPU and the GPU alike
        scale
            .SetValue(2, D2D1_PROPERTY_TYPE_ENUM, &0u32.to_le_bytes())
            .map_err(e("scale interpolation"))?;
        let hue_out = hue.GetOutput().map_err(e("hue output"))?;
        scale.SetInput(0, &hue_out, true);
        let scale_out = scale.GetOutput().map_err(e("scale output"))?;

        // GetImageLocalBounds of effect images (engine lane patch d2d1-effect-image-local-bounds; Paint.NET's
        // ScaledDeviceImageProvider): Scale about (4, 4) by 2 maps the source rect, the blur inflates by
        // 3 sigma (ceil 4.5 = 5), the colour matrix keeps its input's, the custom effect's draw transform
        // maps 1:1, the flood is infinite. A failure (Wine's E_NOTIMPL) is reported, a wrong rect fails.
        let s = SRC as f32;
        let want_bounds: [(&str, &ID2D1Image, [f32; 4]); 4] = [
            (
                "scale",
                &scale_out,
                [-4.0, -4.0, 2.0 * s - 4.0, 2.0 * s - 4.0],
            ),
            (
                "matrix_of_blur",
                &matrix_out,
                [-5.0, -5.0, s + 5.0, s + 5.0],
            ),
            ("custom", &inv_out, [0.0, 0.0, s, s]),
            (
                "flood",
                &flood_out,
                [-f32::MAX, -f32::MAX, f32::MAX, f32::MAX],
            ),
        ];
        // Review d2d3 L1, L3, L4: a 192-DPI bitmap behind an effect counts in DIPs (half its pixels), as
        // GetImageLocalBounds gives for the bitmap itself; a 90-degree BitmapSource swaps width and height;
        // an infinite blur sigma gives +-FLT_MAX edges, not infinities. Setup failures are reported only.
        let mut extra: Vec<(&str, Result<ID2D1Image, String>, [f32; 4])> = Vec::new();
        let hi_dpi = (|| -> Result<ID2D1Image, String> {
            let hi = dc
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: SRC,
                        height: SRC,
                    },
                    Some(src_bytes.as_ptr().cast()),
                    SRC * 4,
                    &D2D1_BITMAP_PROPERTIES1 {
                        dpiX: 192.0,
                        dpiY: 192.0,
                        ..props(D2D1_BITMAP_OPTIONS_NONE)
                    },
                )
                .map_err(e("CreateBitmap 192 dpi"))?;
            let m = dc
                .CreateEffect(&CLSID_D2D1ColorMatrix)
                .map_err(e("ColorMatrix 192 dpi"))?;
            m.SetInput(0, &hi, true);
            m.GetOutput().map_err(e("matrix 192 dpi output"))
        })();
        extra.push(("matrix_of_192dpi", hi_dpi, [0.0, 0.0, s * 0.5, s * 0.5]));
        let inf_blur = (|| -> Result<ID2D1Image, String> {
            let b = dc
                .CreateEffect(&CLSID_D2D1GaussianBlur)
                .map_err(e("GaussianBlur inf"))?;
            b.SetValue(0, D2D1_PROPERTY_TYPE_FLOAT, &floats(&[f32::INFINITY]))
                .map_err(e("blur sigma inf"))?;
            b.SetInput(0, &src, true);
            b.GetOutput().map_err(e("blur inf output"))
        })();
        extra.push((
            "blur_inf_sigma",
            inf_blur,
            [-f32::MAX, -f32::MAX, f32::MAX, f32::MAX],
        ));
        // GaussianBlur with D2D1_BORDER_MODE_HARD (property 2) keeps its input's bounds
        let hard_blur = (|| -> Result<ID2D1Image, String> {
            let b = dc
                .CreateEffect(&CLSID_D2D1GaussianBlur)
                .map_err(e("GaussianBlur hard"))?;
            b.SetValue(0, D2D1_PROPERTY_TYPE_FLOAT, &floats(&[1.5]))
                .map_err(e("blur sigma hard"))?;
            b.SetValue(2, D2D1_PROPERTY_TYPE_ENUM, &1u32.to_le_bytes())
                .map_err(e("blur border mode"))?;
            b.SetInput(0, &src, true);
            b.GetOutput().map_err(e("blur hard output"))
        })();
        extra.push(("blur_hard_border", hard_blur, [0.0, 0.0, s, s]));
        // Review d2d4 N2: growing effects report finite bounds at their defaults (Wine's stubs keep
        // them): ConvolveMatrix by its 3x3 kernel (3, a bound), Morphology width 1, DisplacementMap
        // scale 0 and DpiCompensation at 96 DPI keep the source rect.
        for (name, clsid, want) in [
            (
                "convolve_3x3",
                CLSID_D2D1ConvolveMatrix,
                [-3.0, -3.0, s + 3.0, s + 3.0],
            ),
            ("morphology_1", CLSID_D2D1Morphology, [0.0, 0.0, s, s]),
            (
                "displacement_0",
                CLSID_D2D1DisplacementMap,
                [0.0, 0.0, s, s],
            ),
            (
                "dpi_compensation_96",
                CLSID_D2D1DpiCompensation,
                [0.0, 0.0, s, s],
            ),
        ] {
            let img = (|| -> Result<ID2D1Image, String> {
                let fx = dc.CreateEffect(&clsid).map_err(e("growing effect"))?;
                fx.SetInput(0, &src, true);
                fx.GetOutput().map_err(e("growing effect output"))
            })();
            extra.push((name, img, want));
        }
        let (rot, _wic_keep) = match bitmap_source_rotated(&dc) {
            Ok((img, keep)) => (Ok(img), Some(keep)),
            Err(x) => (Err(x), None),
        };
        extra.push(("bitmapsource_rot90", rot, [0.0, 0.0, 4.0, 8.0]));

        let mut bounds_wrong = false;
        let mut bounds_parts = Vec::new();
        for (name, img, want) in &extra {
            let img = match img {
                Ok(i) => i,
                Err(x) => {
                    bounds_parts.push(format!("\"{name}\": \"setup {}\"", x.replace('"', "'")));
                    continue;
                }
            };
            match dc.GetImageLocalBounds(img) {
                Ok(r) => {
                    let got = [r.left, r.top, r.right, r.bottom];
                    let ok = got.iter().all(|g| g.is_finite())
                        && got
                            .iter()
                            .zip(want)
                            .all(|(g, w)| (g - w).abs() <= 1e-3 * (1.0 + w.abs()));
                    bounds_wrong |= !ok;
                    bounds_parts.push(format!(
                        "\"{name}\": \"{} {got:?}\"",
                        if ok { "ok" } else { "MISMATCH" }
                    ));
                }
                Err(x) => {
                    bounds_parts.push(format!("\"{name}\": \"error {:#010x}\"", x.code().0 as u32))
                }
            }
        }
        // Review d2d4: at 192 DPI in D2D1_UNIT_MODE_PIXELS, bounds are pixels at the context's DPI:
        // the 192-DPI bitmap's 8 DIPs are 16 pixels, the custom effect's 16-DIP source 32 (its
        // transform graph walked in pixels).
        dc.SetDpi(192.0, 192.0);
        dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        let px_checks = [
            (
                "px192_matrix_of_192dpi",
                extra[0].1.as_ref().ok().cloned(),
                s,
            ),
            ("px192_custom", Some(inv_out.clone()), 2.0 * s),
        ];
        for (name, img, side) in px_checks {
            let Some(img) = img else { continue };
            match dc.GetImageLocalBounds(&img) {
                Ok(r) => {
                    let got = [r.left, r.top, r.right, r.bottom];
                    let ok = got == [0.0, 0.0, side, side];
                    bounds_wrong |= !ok;
                    bounds_parts.push(format!(
                        "\"{name}\": \"{} {got:?}\"",
                        if ok { "ok" } else { "MISMATCH" }
                    ));
                }
                Err(x) => {
                    bounds_parts.push(format!("\"{name}\": \"error {:#010x}\"", x.code().0 as u32))
                }
            }
        }
        dc.SetUnitMode(D2D1_UNIT_MODE_DIPS);
        dc.SetDpi(96.0, 96.0);
        // Review d2d3 L2: the graph rewired from inside the walk: D2DERR_WRONG_STATE (or a right rect),
        // never a crash; the next call walks the new single-node graph.
        match dc.CreateEffect(&CLSID_REWIRE).and_then(|fx| {
            fx.SetInput(0, &src, true);
            fx.GetOutput()
        }) {
            Ok(img) => {
                for pass in ["rewire_1", "rewire_2"] {
                    match dc.GetImageLocalBounds(&img) {
                        Ok(r) => {
                            let got = [r.left, r.top, r.right, r.bottom];
                            let ok = got == [0.0, 0.0, s, s];
                            bounds_wrong |= !ok;
                            bounds_parts.push(format!(
                                "\"{pass}\": \"{} {got:?}\"",
                                if ok { "ok" } else { "MISMATCH" }
                            ));
                        }
                        Err(x) => {
                            let code = x.code().0 as u32;
                            let what = if code == D2DERR_WRONG_STATE {
                                "graph changed"
                            } else {
                                "error"
                            };
                            bounds_parts.push(format!("\"{pass}\": \"{what} {code:#010x}\""));
                        }
                    }
                }
            }
            Err(x) => bounds_parts.push(format!("\"rewire\": \"setup {x}\"")),
        }
        // Review d2d-effects-draw H1: input counts that change after AddNode are refused
        GROW_HR.with(|c| c.set(None));
        let grow = dc.CreateEffect(&CLSID_GROW).map(drop);
        match GROW_HR.with(Cell::get) {
            Some((connect, single)) => {
                let ok = connect == E_INVALIDARG_CODE && single == E_INVALIDARG_CODE;
                bounds_wrong |= !ok;
                bounds_parts.push(format!(
                    "\"grow_inputs\": \"{} connect {:#010x} single {:#010x}\"",
                    if ok { "ok" } else { "MISMATCH" },
                    connect as u32,
                    single as u32
                ));
            }
            None => bounds_parts.push(format!("\"grow_inputs\": \"setup {grow:?}\"")),
        }
        for (name, img, want) in want_bounds {
            match dc.GetImageLocalBounds(img) {
                Ok(r) => {
                    let got = [r.left, r.top, r.right, r.bottom];
                    let ok = got
                        .iter()
                        .zip(want)
                        .all(|(g, w)| (g - w).abs() <= 1e-3 * (1.0 + w.abs()));
                    bounds_wrong |= !ok;
                    bounds_parts.push(format!(
                        "\"{name}\": \"{} {got:?}\"",
                        if ok { "ok" } else { "MISMATCH" }
                    ));
                }
                Err(x) => {
                    bounds_parts.push(format!("\"{name}\": \"error {:#010x}\"", x.code().0 as u32))
                }
            }
        }

        let draw_with = |img: &ID2D1Image,
                         at: Vector2,
                         bg: D2D1_COLOR_F,
                         mode: D2D1_COMPOSITE_MODE|
         -> Result<Readback, String> {
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(Some(&bg));
            dc.DrawImage(img, Some(&at), None, D2D1_INTERPOLATION_MODE_LINEAR, mode);
            dc.EndDraw(None, None).map_err(e("EndDraw"))?;
            read.CopyFromBitmap(None, &target, None)
                .map_err(e("CopyFromBitmap"))?;
            let map = read.Map(D2D1_MAP_OPTIONS_READ).map_err(e("Map"))?;
            let mut px = Vec::with_capacity((TGT * TGT * 4) as usize);
            for y in 0..TGT {
                let row = std::slice::from_raw_parts(
                    map.bits.add((y * map.pitch) as usize),
                    (TGT * 4) as usize,
                );
                px.extend_from_slice(row);
            }
            read.Unmap().map_err(e("Unmap"))?;
            Ok(Readback { px })
        };
        const CLEAR_BG: D2D1_COLOR_F = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        let draw = |img: &ID2D1Image, at: Vector2| {
            draw_with(img, at, CLEAR_BG, D2D1_COMPOSITE_MODE_SOURCE_OVER)
        };
        // chains D and E (Paint.NET's canvas): a command list (a red square at
        // 2..10 and the source bitmap at 12..28) as an effect input, UnPremultiply -> Premultiply drawn
        // with BOUNDED_SOURCE_COPY over opaque green (the list's bounds 2..28 replaced, the rest kept),
        // and the list itself drawn as an image (played back) at (5, 5).
        let list = dc.CreateCommandList().map_err(e("CreateCommandList"))?;
        let red = dc
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                },
                None,
            )
            .map_err(e("red brush"))?;
        dc.SetTarget(&list);
        dc.BeginDraw();
        dc.FillRectangle(
            &D2D_RECT_F {
                left: 2.0,
                top: 2.0,
                right: 10.0,
                bottom: 10.0,
            },
            &red,
        );
        dc.DrawBitmap(
            &src,
            Some(&D2D_RECT_F {
                left: 12.0,
                top: 12.0,
                right: 12.0 + s,
                bottom: 12.0 + s,
            }),
            1.0,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            None,
            None,
        );
        // Enough empty fills after the DrawBitmap that the list's command buffer
        // grows (realloc moves it) while the DrawBitmap's recorded dst rect points into it: Wine's command
        // list kept the old pointer (Paint.NET's first canvas tile drawn with freed rects)
        for _ in 0..512 {
            dc.FillRectangle(
                &D2D_RECT_F {
                    left: 3.0,
                    top: 3.0,
                    right: 3.0,
                    bottom: 3.0,
                },
                &red,
            );
        }
        dc.EndDraw(None, None).map_err(e("EndDraw list"))?;
        dc.SetTarget(None);
        list.Close().map_err(e("Close list"))?;
        let unpre = dc
            .CreateEffect(&CLSID_D2D1UnPremultiply)
            .map_err(e("UnPremultiply"))?;
        unpre.SetInput(0, &list, true);
        let pre = dc
            .CreateEffect(&CLSID_D2D1Premultiply)
            .map_err(e("Premultiply"))?;
        let unpre_out = unpre.GetOutput().map_err(e("unpremultiply output"))?;
        pre.SetInput(0, &unpre_out, true);
        let pre_out = pre.GetOutput().map_err(e("premultiply output"))?;
        let green = D2D1_COLOR_F {
            r: 0.0,
            g: 1.0,
            b: 0.0,
            a: 1.0,
        };
        let list_img: ID2D1Image = list.cast().map_err(e("list image"))?;
        let dd = draw_with(
            &pre_out,
            Vector2 { X: 4.0, Y: 4.0 },
            green,
            D2D1_COMPOSITE_MODE_BOUNDED_SOURCE_COPY,
        )?;
        let ee = draw(&list_img, Vector2 { X: 5.0, Y: 5.0 })?;
        // Review d2d-effects-draw M2: a command list recorded on another Direct2D device (same factory)
        // is a resource of that device: drawn into this device's context it must draw nothing (Windows:
        // D2DERR_WRONG_RESOURCE_DOMAIN at EndDraw), never play its resources into this device.
        {
            let d2d2 = factory.CreateDevice(&dxgi).map_err(e("CreateDevice 2"))?;
            let dc2 = d2d2
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .map_err(e("CreateDeviceContext 2"))?;
            let red2 = dc2
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    },
                    None,
                )
                .map_err(e("red brush 2"))?;
            let list2 = dc2.CreateCommandList().map_err(e("CreateCommandList 2"))?;
            dc2.SetTarget(&list2);
            dc2.BeginDraw();
            dc2.FillRectangle(
                &D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: 8.0,
                    bottom: 8.0,
                },
                &red2,
            );
            dc2.EndDraw(None, None).map_err(e("EndDraw list 2"))?;
            dc2.SetTarget(None);
            list2.Close().map_err(e("Close list 2"))?;
            let img2: ID2D1Image = list2.cast().map_err(e("list 2 image"))?;
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(Some(&CLEAR_BG));
            dc.DrawImage(
                &img2,
                None,
                None,
                D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            let end = dc.EndDraw(None, None);
            read.CopyFromBitmap(None, &target, None)
                .map_err(e("CopyFromBitmap"))?;
            let map = read.Map(D2D1_MAP_OPTIONS_READ).map_err(e("Map"))?;
            let alpha = *map.bits.add((2 * map.pitch + 2 * 4 + 3) as usize);
            read.Unmap().map_err(e("Unmap"))?;
            let ok = alpha == 0;
            bounds_wrong |= !ok;
            bounds_parts.push(format!(
                "\"cross_device_list\": \"{} end {:#010x} alpha {alpha}\"",
                if ok { "ok" } else { "MISMATCH" },
                end.map_or_else(|x| x.code().0, |()| 0) as u32
            ));
        }
        let a = draw(&comp_out, Vector2 { X: 8.0, Y: 8.0 })?;
        let b = draw(&inv_out, Vector2 { X: 0.0, Y: 0.0 })?;
        let c = draw(&scale_out, Vector2 { X: 10.0, Y: 10.0 })?;
        // --bench N: N more frames of chain A (blur + matrix + flood + composite), drawn and
        // flushed each (EndDraw), timed; the readback stays out of the loop
        let bench = std::env::args()
            .skip_while(|a| a != "--bench")
            .nth(1)
            .and_then(|n| n.parse::<u32>().ok());
        let mut bench_us = 0.0f64;
        if let Some(n) = bench.filter(|n| *n > 0) {
            dc.SetTarget(&target);
            let t0 = std::time::Instant::now();
            for _ in 0..n {
                dc.BeginDraw();
                dc.DrawImage(
                    &comp_out,
                    Some(&Vector2 { X: 8.0, Y: 8.0 }),
                    None,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    D2D1_COMPOSITE_MODE_SOURCE_OVER,
                );
                dc.EndDraw(None, None).map_err(e("EndDraw"))?;
            }
            read.CopyFromBitmap(None, &target, None)
                .map_err(e("CopyFromBitmap"))?;
            read.Map(D2D1_MAP_OPTIONS_READ).map_err(e("Map"))?;
            read.Unmap().map_err(e("Unmap"))?;
            bench_us = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
        }
        // --bench N also times the command-list raster: UnPremultiply ->
        // Premultiply over a small list (red fill + the source bitmap; rasterised every frame) vs the
        // same chain over the bitmap itself; the difference is the raster's cost per frame.
        let (mut bench_list_us, mut bench_bitmap_us) = (0.0f64, 0.0f64);
        if let Some(n) = bench.filter(|n| *n > 0) {
            let lb = dc
                .CreateCommandList()
                .map_err(e("CreateCommandList bench"))?;
            dc.SetTarget(&lb);
            dc.BeginDraw();
            dc.FillRectangle(
                &D2D_RECT_F {
                    left: 2.0,
                    top: 2.0,
                    right: 10.0,
                    bottom: 10.0,
                },
                &red,
            );
            dc.DrawBitmap(
                &src,
                Some(&D2D_RECT_F {
                    left: 12.0,
                    top: 12.0,
                    right: 12.0 + s,
                    bottom: 12.0 + s,
                }),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );
            dc.EndDraw(None, None).map_err(e("EndDraw bench list"))?;
            lb.Close().map_err(e("Close bench list"))?;
            let chain = |input: &ID2D1Image| -> Result<ID2D1Image, String> {
                let u = dc
                    .CreateEffect(&CLSID_D2D1UnPremultiply)
                    .map_err(e("UnPremultiply bench"))?;
                u.SetInput(0, input, true);
                let p = dc
                    .CreateEffect(&CLSID_D2D1Premultiply)
                    .map_err(e("Premultiply bench"))?;
                p.SetInput(0, &u.GetOutput().map_err(e("bench output"))?, true);
                p.GetOutput().map_err(e("bench output"))
            };
            let lb_img: ID2D1Image = lb.cast().map_err(e("bench list image"))?;
            let src_img: ID2D1Image = src.cast().map_err(e("bench bitmap image"))?;
            for (img, out) in [
                (chain(&lb_img)?, &mut bench_list_us),
                (chain(&src_img)?, &mut bench_bitmap_us),
            ] {
                dc.SetTarget(&target);
                let t0 = std::time::Instant::now();
                for _ in 0..n {
                    dc.BeginDraw();
                    dc.DrawImage(
                        &img,
                        Some(&Vector2 { X: 4.0, Y: 4.0 }),
                        None,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        D2D1_COMPOSITE_MODE_SOURCE_OVER,
                    );
                    dc.EndDraw(None, None).map_err(e("EndDraw bench"))?;
                }
                read.CopyFromBitmap(None, &target, None)
                    .map_err(e("CopyFromBitmap"))?;
                read.Map(D2D1_MAP_OPTIONS_READ).map_err(e("Map"))?;
                read.Unmap().map_err(e("Unmap"))?;
                *out = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
            }
        }
        dc.SetTarget(None);

        // expected A: the same graph on the CPU, image space = target - (8, 8)
        let g = vec![
            Node {
                op: Op::Bitmap { w: SRC, h: SRC },
                inputs: vec![],
            },
            Node {
                op: Op::GaussianBlur {
                    sigma: 1.5,
                    hard: false,
                },
                inputs: vec![Some(0)],
            },
            Node {
                op: Op::ColorMatrix {
                    m: mm,
                    premultiplied: true,
                    clamp: false,
                },
                inputs: vec![Some(1)],
            },
            Node {
                op: Op::Flood {
                    color: [0.0, 0.0, 1.0, 1.0],
                },
                inputs: vec![],
            },
            Node {
                op: Op::Composite { mode: 0 },
                inputs: vec![Some(3), Some(2)],
            },
        ];
        let p = plan(
            &g,
            4,
            Rect::new(-8, -8, TGT as i64 - 8, TGT as i64 - 8),
            &NoDraw,
        )
        .map_err(|x| format!("{x:?}"))?;
        let si = src_image(&src_bytes);
        let want_a = cpu::eval(&g, &p, &|_| Some(si.clone())).map_err(|x| format!("{x:?}"))?;
        let (mut worst_a, mut bad_a, mut drawn_a) = (0, 0, 0);
        for y in 0..TGT {
            for x in 0..TGT {
                let got = a.rgba(x, y);
                if got[3] != 0 {
                    drawn_a += 1;
                }
                let want = to8(want_a.get(x as i64 - 8, y as i64 - 8));
                let d = (0..4).map(|c| (got[c] - want[c]).abs()).max().unwrap_or(0);
                worst_a = worst_a.max(d);
                if d > TOL {
                    bad_a += 1;
                }
            }
        }
        // expected B: ((a - rgb) * tint, a) over the source at the origin, transparent elsewhere
        let (mut worst_b, mut bad_b, mut drawn_b) = (0, 0, 0);
        for y in 0..TGT {
            for x in 0..TGT {
                let got = b.rgba(x, y);
                if got[3] != 0 {
                    drawn_b += 1;
                }
                let s = si.get(x as i64, y as i64);
                let want = to8([
                    (s[3] - s[0]) * TINT[0],
                    (s[3] - s[1]) * TINT[1],
                    (s[3] - s[2]) * TINT[2],
                    s[3],
                ]);
                let d = (0..4).map(|c| (got[c] - want[c]).abs()).max().unwrap_or(0);
                worst_b = worst_b.max(d);
                if d > TOL {
                    bad_b += 1;
                }
            }
        }
        // expected C: the same chain on the CPU, image space = target - (10, 10)
        let gc = vec![
            Node {
                op: Op::Bitmap { w: SRC, h: SRC },
                inputs: vec![],
            },
            Node {
                op: Op::ColorMatrix {
                    m: vmmate_d2dfx::builtin::saturation_matrix(0.4),
                    premultiplied: true,
                    clamp: true,
                },
                inputs: vec![Some(0)],
            },
            Node {
                op: Op::ColorMatrix {
                    m: vmmate_d2dfx::builtin::hue_rotation_matrix(60.0),
                    premultiplied: true,
                    clamp: true,
                },
                inputs: vec![Some(1)],
            },
            Node {
                op: Op::Affine {
                    m: [2.0, 0.0, 0.0, 2.0, -4.0, -4.0],
                    nearest: true,
                },
                inputs: vec![Some(2)],
            },
        ];
        let pc = plan(
            &gc,
            3,
            Rect::new(-10, -10, TGT as i64 - 10, TGT as i64 - 10),
            &NoDraw,
        )
        .map_err(|x| format!("{x:?}"))?;
        let want_c = cpu::eval(&gc, &pc, &|_| Some(si.clone())).map_err(|x| format!("{x:?}"))?;
        let (mut worst_c, mut bad_c, mut drawn_c) = (0, 0, 0);
        for y in 0..TGT {
            for x in 0..TGT {
                let got = c.rgba(x, y);
                if got[3] != 0 {
                    drawn_c += 1;
                }
                let want = to8(want_c.get(x as i64 - 10, y as i64 - 10));
                let d = (0..4).map(|k| (got[k] - want[k]).abs()).max().unwrap_or(0);
                worst_c = worst_c.max(d);
                if d > TOL {
                    bad_c += 1;
                }
            }
        }
        // expected D / E: the list's pixels (list space), green / transparent outside
        let list_px = |x: i64, y: i64| -> [f32; 4] {
            if (2..10).contains(&x) && (2..10).contains(&y) {
                [1.0, 0.0, 0.0, 1.0]
            } else if (12..12 + SRC as i64).contains(&x) && (12..12 + SRC as i64).contains(&y) {
                si.get(x - 12, y - 12)
            } else {
                [0.0; 4]
            }
        };
        let in_bounds =
            |x: i64, y: i64| (2..12 + SRC as i64).contains(&x) && (2..12 + SRC as i64).contains(&y);
        let (mut worst_d, mut bad_d, mut worst_e, mut bad_e) = (0, 0, 0, 0);
        for y in 0..TGT {
            for x in 0..TGT {
                let (lx, ly) = (x as i64 - 4, y as i64 - 4);
                let want = to8(if in_bounds(lx, ly) {
                    list_px(lx, ly)
                } else {
                    [0.0, 1.0, 0.0, 1.0]
                });
                let got = dd.rgba(x, y);
                let d = (0..4).map(|k| (got[k] - want[k]).abs()).max().unwrap_or(0);
                worst_d = worst_d.max(d);
                bad_d += (d > TOL) as u32;
                let want = to8(list_px(x as i64 - 5, y as i64 - 5));
                let got = ee.rgba(x, y);
                let d = (0..4).map(|k| (got[k] - want[k]).abs()).max().unwrap_or(0);
                worst_e = worst_e.max(d);
                bad_e += (d > TOL) as u32;
            }
        }
        let report = format!(
            "{{\"list_effect_copy\": {{\"max_diff\": {worst_d}, \"bad\": {bad_d}, \"probe_20_20\": {:?}}}, \
             \"list_image\": {{\"max_diff\": {worst_e}, \"bad\": {bad_e}, \"probe_10_10\": {:?}}}, \
             \"builtin\": {{\"max_diff\": {worst_a}, \"bad\": {bad_a}, \"drawn\": {drawn_a}, \"probe_10_10\": {:?}}}, \
             \"custom\": {{\"max_diff\": {worst_b}, \"bad\": {bad_b}, \"drawn\": {drawn_b}, \"probe_6_6\": {:?}}}, \
             \"colour_scale\": {{\"max_diff\": {worst_c}, \"bad\": {bad_c}, \"drawn\": {drawn_c}, \"probe_20_20\": {:?}}}, \
             \"bounds\": {{{}}}, \"bench_us_per_frame\": {bench_us:.1}, \"bench_list_us\": {bench_list_us:.1}, \"bench_bitmap_us\": {bench_bitmap_us:.1}}}",
            dd.rgba(20, 20),
            ee.rgba(10, 10),
            a.rgba(10, 10),
            b.rgba(6, 6),
            c.rgba(20, 20),
            bounds_parts.join(", ")
        );
        let code = if bounds_wrong {
            1
        } else if drawn_a == 0 && drawn_b == 0 && drawn_c == 0 {
            2
        } else if bad_a == 0 && bad_b == 0 && bad_c == 0 && bad_d == 0 && bad_e == 0 {
            0
        } else {
            1
        };
        Ok((code, report))
    }
}

pub fn run() -> i32 {
    match run_inner() {
        Ok((code, report)) => {
            println!("d2dfx: {report}");
            code
        }
        Err(msg) => {
            println!("d2dfx: {{\"error\": {msg:?}}}");
            3
        }
    }
}
