//! Multisampling and depth-texture answers of the Direct3D 9 face (block M9,
//! `VMMATE_D3D9_MSAA`; docs/designs/d3d9-msaa.md), switch on and off. Windows target, run
//! under Wine (scripts/linux-pregate.sh "tests d3d under wine"): the IDirect3D9 answers need
//! no GPU executor; the device tests skip without one (com::executor_or_skip) and run on the
//! Mac under the gpu-tests lock.

use super::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};

/// The switch for this test thread while it lives.
struct Switch;

impl Switch {
    fn set(on: bool) -> Switch {
        crate::d3d9::MSAA_TEST.with(|c| c.set(Some(on)));
        Switch
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        crate::d3d9::MSAA_TEST.with(|c| c.set(None));
    }
}

const HAL: D3DDEVTYPE = D3DDEVTYPE(1);
const X8R8G8B8: D3DFORMAT = D3DFORMAT(22);
const A8R8G8B8: D3DFORMAT = D3DFORMAT(21);
const D24S8: D3DFORMAT = D3DFORMAT(75);
const INTZ: D3DFORMAT = D3DFORMAT(d3dfmt::INTZ);
const NOTAVAILABLE: i32 = rules::D3DERR_NOTAVAILABLE;
const INVALIDCALL: i32 = rules::D3DERR_INVALIDCALL;

fn d3d() -> IDirect3D9Ex {
    Direct3D9 { ex: false }.into()
}

/// CheckDeviceMultiSampleType's HRESULT and what it left in the quality-levels pointer
/// (`u32::MAX` beforehand).
fn check_ms(d3d: &IDirect3D9Ex, f: D3DFORMAT, ty: i32) -> (i32, u32) {
    let mut q = u32::MAX;
    // SAFETY: plain COM call with a live out pointer.
    let r =
        unsafe { d3d.CheckDeviceMultiSampleType(0, HAL, f, true, D3DMULTISAMPLE_TYPE(ty), &mut q) };
    (r.map_or_else(|e| e.code().0, |()| 0), q)
}

fn check_format(d3d: &IDirect3D9Ex, usage: u32, rtype: i32, f: D3DFORMAT) -> i32 {
    // SAFETY: plain COM call.
    let r = unsafe { d3d.CheckDeviceFormat(0, HAL, X8R8G8B8, usage, D3DRESOURCETYPE(rtype), f) };
    r.map_or_else(|e| e.code().0, |()| 0)
}

#[test]
fn multisample_answers_off_are_the_old_ones() {
    let _s = Switch::set(false);
    let d3d = d3d();
    assert_eq!(check_ms(&d3d, X8R8G8B8, 0), (0, 1));
    for ty in [1, 2, 4, 8, 15] {
        assert_eq!(
            check_ms(&d3d, X8R8G8B8, ty),
            (NOTAVAILABLE, u32::MAX),
            "{ty}"
        );
    }
    assert_eq!(check_ms(&d3d, D3DFORMAT(0), 0), (0, 1));
    for f in [INTZ, D3DFORMAT(d3dfmt::DF24), D3DFORMAT(d3dfmt::DF16)] {
        assert_eq!(check_format(&d3d, 2, 3, f), NOTAVAILABLE);
    }
    assert_eq!(
        check_format(&d3d, 1, 1, D3DFORMAT(d3dfmt::RESZ)),
        NOTAVAILABLE
    );
}

#[test]
fn multisample_answers_on_ms_1_to_7_ms_12_of_5() {
    let _s = Switch::set(true);
    let d3d = d3d();
    // d3d9-tables.md MS-1 to MS-7
    assert_eq!(check_ms(&d3d, D3DFORMAT(0), 0).0, INVALIDCALL);
    assert_eq!(check_ms(&d3d, D3DFORMAT(65536), 0).0, 0);
    assert_eq!(check_ms(&d3d, X8R8G8B8, 0), (0, 1));
    assert_eq!(check_ms(&d3d, X8R8G8B8, 1), (0, 2));
    assert_eq!(check_ms(&d3d, X8R8G8B8, 2), (0, 1));
    assert_eq!(check_ms(&d3d, A8R8G8B8, 4), (0, 1));
    assert_eq!(check_ms(&d3d, D24S8, 4), (0, 1));
    assert_eq!(check_ms(&d3d, D3DFORMAT(77), 2), (0, 1)); // D24X8 (d3d9-tables.md MS-5)
    assert_eq!(check_ms(&d3d, X8R8G8B8, 15), (NOTAVAILABLE, 1));
    assert_eq!(check_ms(&d3d, X8R8G8B8, 65536), (INVALIDCALL, u32::MAX));
    assert_eq!(
        check_ms(&d3d, D3DFORMAT(d3dfmt::DXT5), 2),
        (NOTAVAILABLE, 1)
    );
    assert_eq!(check_ms(&d3d, INTZ, 2), (NOTAVAILABLE, 1));
    // a null quality-levels pointer
    // SAFETY: plain COM call; the pointer is optional.
    let r = unsafe {
        d3d.CheckDeviceMultiSampleType(
            0,
            HAL,
            X8R8G8B8,
            true,
            D3DMULTISAMPLE_TYPE(2),
            std::ptr::null_mut(),
        )
    };
    assert!(r.is_ok());
    // depth textures and RESZ (d3d9-tables-o.md OF-5, d3d9-tables.md MS-12)
    for f in [INTZ, D3DFORMAT(d3dfmt::DF24), D3DFORMAT(d3dfmt::DF16)] {
        assert_eq!(check_format(&d3d, 2, 3, f), 0, "{:#x}", f.0);
        assert_eq!(check_format(&d3d, 2, 1, f), NOTAVAILABLE, "{:#x}", f.0);
        assert_eq!(check_format(&d3d, 0, 3, f), NOTAVAILABLE, "{:#x}", f.0);
        // SAFETY: plain COM call.
        assert!(unsafe { d3d.CheckDepthStencilMatch(0, HAL, X8R8G8B8, X8R8G8B8, f) }.is_ok());
    }
    assert_eq!(check_format(&d3d, 1, 1, D3DFORMAT(d3dfmt::RESZ)), 0);
    assert_eq!(
        check_format(&d3d, 1, 3, D3DFORMAT(d3dfmt::RESZ)),
        NOTAVAILABLE
    );
    // untouched answers
    assert_eq!(check_format(&d3d, 2, 3, D24S8), 0);
    assert_eq!(check_format(&d3d, 1, 1, A8R8G8B8), 0);
}

#[test]
fn d3d8_forwards_the_multisample_answers() {
    // without the executor Direct3DCreate8 hands out Wine's d3d8
    if !crate::com::executor_or_skip("d3d8_forwards_the_multisample_answers") {
        return;
    }
    let _s = Switch::set(true);
    // SAFETY: plain export call; the object is released through its own vtable below.
    let p = unsafe { super::super::d3d8::Direct3DCreate8(220) };
    assert!(!p.is_null());
    // IDirect3D8: QueryInterface, AddRef, Release, RegisterSoftwareDevice, GetAdapterCount,
    // GetAdapterIdentifier, GetAdapterModeCount, EnumAdapterModes, GetAdapterDisplayMode,
    // CheckDeviceType, CheckDeviceFormat, CheckDeviceMultiSampleType (slot 11)
    type CheckMs = unsafe extern "system" fn(*mut c_void, u32, i32, u32, i32, i32) -> i32;
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    // SAFETY: p is a live IDirect3D8; slots 2 and 11 of its vtable have these signatures.
    unsafe {
        let vt = *(p as *const *const usize);
        let check: CheckMs = std::mem::transmute(*vt.add(11));
        assert_eq!(check(p, 0, 1, 22, 1, 4), 0);
        assert_eq!(check(p, 0, 1, 22, 1, 15), NOTAVAILABLE);
        let release: Release = std::mem::transmute(*vt.add(2));
        release(p);
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_d3d9_msaa"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d9_msaa"),
            w!("d3d9 msaa"),
            WINDOW_STYLE(0x00CF_0000),
            0,
            0,
            128,
            128,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window")
}

fn device(d3d: &IDirect3D9Ex, ms: i32) -> (IDirect3DDevice9, D3DPRESENT_PARAMETERS) {
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 128,
        BackBufferHeight: 128,
        BackBufferFormat: A8R8G8B8,
        BackBufferCount: 1,
        MultiSampleType: D3DMULTISAMPLE_TYPE(ms),
        SwapEffect: D3DSWAPEFFECT(1),
        hDeviceWindow: window(),
        Windowed: true.into(),
        EnableAutoDepthStencil: true.into(),
        AutoDepthStencilFormat: D24S8,
        ..Default::default()
    };
    let mut dev = None;
    // SAFETY: plain COM call; D3DCREATE_HARDWARE_VERTEXPROCESSING.
    unsafe { d3d.CreateDevice(0, HAL, pp.hDeviceWindow, 0x40, &mut pp, &mut dev) }.unwrap();
    (dev.unwrap(), pp)
}

fn hr<T>(r: windows_core::Result<T>) -> i32 {
    r.map_or_else(|e| e.code().0, |_| 0)
}

/// The colour at (x, y) of a 1-sample render target (GetRenderTargetData).
fn pixel(dev: &IDirect3DDevice9, rt: &IDirect3DSurface9, x: usize, y: usize) -> u32 {
    let mut sys = None;
    // SAFETY: plain COM calls with live out pointers; the locked rows are read inside the
    // lock.
    unsafe {
        dev.CreateOffscreenPlainSurface(
            128,
            128,
            A8R8G8B8,
            D3DPOOL(2),
            &mut sys,
            std::ptr::null_mut(),
        )
        .unwrap();
        let sys = sys.unwrap();
        dev.GetRenderTargetData(rt, &sys).unwrap();
        let mut l = D3DLOCKED_RECT::default();
        sys.LockRect(&mut l, std::ptr::null(), 0x10).unwrap();
        let v = *(l.pBits as *const u8)
            .add(y * l.Pitch as usize + x * 4)
            .cast::<u32>();
        sys.UnlockRect().unwrap();
        v
    }
}

#[test]
fn multisampled_surfaces_create_resolve_and_refuse_cpu_access() {
    if !crate::com::executor_or_skip("multisampled_surfaces_create_resolve_and_refuse_cpu_access") {
        return;
    }
    let _s = Switch::set(true);
    let d3d = d3d();
    let (dev, _) = device(&d3d, 0);
    let mut ms = None;
    let mut plain = None;
    // SAFETY: plain COM calls with live out pointers.
    unsafe {
        // multisample types a surface cannot be created with (d3d9-tables.md section E)
        let mut bad = None;
        let e = dev.CreateRenderTarget(
            128,
            128,
            X8R8G8B8,
            D3DMULTISAMPLE_TYPE(2),
            1,
            false,
            &mut bad,
            std::ptr::null_mut(),
        );
        assert_eq!(hr(e), INVALIDCALL);
        let e = dev.CreateRenderTarget(
            128,
            128,
            X8R8G8B8,
            D3DMULTISAMPLE_TYPE(1),
            2,
            false,
            &mut bad,
            std::ptr::null_mut(),
        );
        assert_eq!(hr(e), INVALIDCALL);
        let e = dev.CreateRenderTarget(
            128,
            128,
            X8R8G8B8,
            D3DMULTISAMPLE_TYPE(15),
            0,
            false,
            &mut bad,
            std::ptr::null_mut(),
        );
        assert_eq!(hr(e), INVALIDCALL);
        dev.CreateRenderTarget(
            128,
            128,
            A8R8G8B8,
            D3DMULTISAMPLE_TYPE(4),
            0,
            false,
            &mut ms,
            std::ptr::null_mut(),
        )
        .unwrap();
        dev.CreateRenderTarget(
            128,
            128,
            A8R8G8B8,
            D3DMULTISAMPLE_TYPE(0),
            0,
            false,
            &mut plain,
            std::ptr::null_mut(),
        )
        .unwrap();
        let (ms, plain) = (ms.unwrap(), plain.unwrap());
        let mut desc = D3DSURFACE_DESC::default();
        ms.GetDesc(&mut desc).unwrap();
        assert_eq!((desc.MultiSampleType.0, desc.MultiSampleQuality), (4, 0));
        let mut l = D3DLOCKED_RECT::default();
        assert_eq!(hr(ms.LockRect(&mut l, std::ptr::null(), 0)), INVALIDCALL);
        // multisampled surfaces: UpdateSurface refuses, StretchRect resolves (d3d9-tables.md
        // section E)
        assert_eq!(
            hr(dev.UpdateSurface(&plain, std::ptr::null(), &ms, std::ptr::null())),
            INVALIDCALL
        );
        assert_eq!(
            hr(dev.UpdateSurface(&ms, std::ptr::null(), &plain, std::ptr::null())),
            INVALIDCALL
        );
        dev.SetRenderTarget(0, &ms).unwrap();
        dev.Clear(0, std::ptr::null(), 1, 0x00ff_00ff, 0.0, 0)
            .unwrap();
        for filter in 0..3 {
            dev.SetRenderTarget(0, &plain).unwrap();
            dev.Clear(0, std::ptr::null(), 1, 0xffff_ffff, 0.0, 0)
                .unwrap();
            dev.StretchRect(
                &ms,
                std::ptr::null(),
                &plain,
                std::ptr::null(),
                D3DTEXTUREFILTERTYPE(filter),
            )
            .unwrap();
            assert_eq!(
                pixel(&dev, &plain, 64, 64) & 0x00ff_ffff,
                0x00ff_00ff,
                "filter {filter}"
            );
        }
        // scaled from the multisampled surface
        let half = RECT {
            left: 0,
            top: 0,
            right: 64,
            bottom: 64,
        };
        dev.Clear(0, std::ptr::null(), 1, 0xffff_ffff, 0.0, 0)
            .unwrap();
        dev.StretchRect(&ms, std::ptr::null(), &plain, &half, D3DTEXF_LINEAR)
            .unwrap();
        assert_eq!(pixel(&dev, &plain, 32, 32) & 0x00ff_ffff, 0x00ff_00ff);
        assert_eq!(pixel(&dev, &plain, 96, 96) & 0x00ff_ffff, 0x00ff_ffff);
        // GetRenderTargetData of a multisampled target
        let mut sys = None;
        dev.CreateOffscreenPlainSurface(
            128,
            128,
            A8R8G8B8,
            D3DPOOL(2),
            &mut sys,
            std::ptr::null_mut(),
        )
        .unwrap();
        assert_eq!(hr(dev.GetRenderTargetData(&ms, &sys.unwrap())), INVALIDCALL);
    }
}

#[test]
fn multisampled_swap_chain_presents_and_resets() {
    if !crate::com::executor_or_skip("multisampled_swap_chain_presents_and_resets") {
        return;
    }
    let _s = Switch::set(true);
    let d3d = d3d();
    let (dev, mut pp) = device(&d3d, 4);
    // SAFETY: plain COM calls with live out pointers.
    unsafe {
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
        let mut desc = D3DSURFACE_DESC::default();
        bb.GetDesc(&mut desc).unwrap();
        assert_eq!(desc.MultiSampleType.0, 4);
        let ds = dev.GetDepthStencilSurface().unwrap();
        ds.GetDesc(&mut desc).unwrap();
        assert_eq!(desc.MultiSampleType.0, 4);
        drop((bb, ds));
        dev.Clear(0, std::ptr::null(), 3, 0xff00_ff00, 1.0, 0)
            .unwrap();
        dev.Present(
            std::ptr::null(),
            std::ptr::null(),
            HWND::default(),
            std::ptr::null(),
        )
        .unwrap();
        let mut front = None;
        dev.CreateOffscreenPlainSurface(
            128,
            128,
            A8R8G8B8,
            D3DPOOL(2),
            &mut front,
            std::ptr::null_mut(),
        )
        .unwrap();
        let front = front.unwrap();
        dev.GetFrontBufferData(0, &front).unwrap();
        // d3d9-tables-n.md NM-2
        pp.MultiSampleType = D3DMULTISAMPLE_TYPE(2);
        pp.MultiSampleQuality = 0;
        dev.Reset(&mut pp).unwrap();
        pp.Flags = 1; // D3DPRESENTFLAG_LOCKABLE_BACKBUFFER
        assert_eq!(hr(dev.Reset(&mut pp)), INVALIDCALL);
    }
}

#[test]
fn intz_textures_and_resz() {
    if !crate::com::executor_or_skip("intz_textures_and_resz") {
        return;
    }
    let _s = Switch::set(true);
    let d3d = d3d();
    let (dev, _) = device(&d3d, 0);
    // SAFETY: plain COM calls with live out pointers.
    unsafe {
        let mut tex = None;
        dev.CreateTexture(
            128,
            128,
            1,
            2,
            INTZ,
            D3DPOOL(0),
            &mut tex,
            std::ptr::null_mut(),
        )
        .unwrap();
        let tex = tex.unwrap();
        let level = tex.GetSurfaceLevel(0).unwrap();
        // an INTZ level is a depth stencil surface
        dev.SetDepthStencilSurface(&level).unwrap();
        dev.Clear(0, std::ptr::null(), 2, 0, 0.5, 0).unwrap();
        let mut ds = None;
        dev.CreateDepthStencilSurface(
            128,
            128,
            D24S8,
            D3DMULTISAMPLE_TYPE(4),
            0,
            true,
            &mut ds,
            std::ptr::null_mut(),
        )
        .unwrap();
        let ds = ds.unwrap();
        let mut rt = None;
        dev.CreateRenderTarget(
            128,
            128,
            A8R8G8B8,
            D3DMULTISAMPLE_TYPE(4),
            0,
            false,
            &mut rt,
            std::ptr::null_mut(),
        )
        .unwrap();
        dev.SetRenderTarget(0, &rt.unwrap()).unwrap();
        dev.SetDepthStencilSurface(&ds).unwrap();
        dev.Clear(0, std::ptr::null(), 2, 0, 0.25, 0).unwrap();
        dev.SetTexture(0, &tex).unwrap();
        // RESZ: stored, then the resolve
        dev.SetRenderState(D3DRS_POINTSIZE, vmmate_d3d9::msaa::RESZ_CODE)
            .unwrap();
        let mut v = 0;
        dev.GetRenderState(D3DRS_POINTSIZE, &mut v).unwrap();
        assert_eq!(v, vmmate_d3d9::msaa::RESZ_CODE);
    }
}

const DF16: D3DFORMAT = D3DFORMAT(d3dfmt::DF16);

/// ps_2_0 that outputs what sampler 0 returns at t0: dcl t0.xy; dcl_2d s0; texld r0, t0, s0;
/// mov oC0, r0.
const SAMPLE_PS: [u32; 15] = [
    0xFFFF_0200,
    0x0200_001F,
    0x8000_0000,
    0xB003_0000,
    0x0200_001F,
    0x9000_0000,
    0xA00F_0800,
    0x0300_0042,
    0x800F_0000,
    0xB0E4_0000,
    0xA0E4_0800,
    0x0200_0001,
    0x800F_0800,
    0x80E4_0000,
    0x0000_FFFF,
];

/// A render target of `size` x `size` with `ms` samples.
fn target(dev: &IDirect3DDevice9, size: u32, ms: i32) -> IDirect3DSurface9 {
    let mut rt = None;
    // SAFETY: plain COM call with a live out pointer.
    unsafe {
        dev.CreateRenderTarget(
            size,
            size,
            A8R8G8B8,
            D3DMULTISAMPLE_TYPE(ms),
            0,
            false,
            &mut rt,
            std::ptr::null_mut(),
        )
    }
    .unwrap();
    rt.unwrap()
}

/// A full-target quad of pre-transformed vertices (x, y, z, rhw, u, v) at depth `z`.
fn quad(size: f32, z: f32) -> [[f32; 6]; 4] {
    let v = |x: f32, y: f32| [x - 0.5, y - 0.5, z, 1.0, x / size, y / size];
    [v(0.0, 0.0), v(size, 0.0), v(0.0, size), v(size, size)]
}

/// The red channel (0-255) that sampling level 0 of the depth texture `tex` writes at the
/// centre of a 128 x 128 target; depth textures return the depth in red.
fn sampled_red(dev: &IDirect3DDevice9, tex: &IDirect3DTexture9) -> u32 {
    let rt = target(dev, 128, 0);
    let q = quad(128.0, 0.0);
    // SAFETY: plain COM calls with live arguments; the vertices outlive the draw.
    unsafe {
        dev.SetRenderTarget(0, &rt).unwrap();
        dev.SetDepthStencilSurface(None).unwrap();
        dev.SetRenderState(D3DRS_ZENABLE, 0).unwrap();
        let ps = dev.CreatePixelShader(SAMPLE_PS.as_ptr()).unwrap();
        dev.SetPixelShader(&ps).unwrap();
        dev.SetTexture(0, tex).unwrap();
        dev.SetSamplerState(0, D3DSAMP_MINFILTER, 1).unwrap();
        dev.SetSamplerState(0, D3DSAMP_MAGFILTER, 1).unwrap();
        dev.SetSamplerState(0, D3DSAMP_MIPFILTER, 0).unwrap();
        dev.SetFVF(0x104).unwrap();
        dev.BeginScene().unwrap();
        dev.DrawPrimitiveUP(D3DPRIMITIVETYPE(5), 2, q.as_ptr().cast(), 24)
            .unwrap();
        dev.EndScene().unwrap();
        dev.SetPixelShader(None).unwrap();
        dev.SetTexture(0, None).unwrap();
    }
    (pixel(dev, &rt, 64, 64) >> 16) & 0xff
}

/// RESZ into a `tex_size` texture of `tex_fmt` cleared to depth 0.5, from a 128 x 128
/// D24S8 depth buffer with `ms` samples cleared to 0.25; with `mask`, a quad at depth 0.75
/// is then drawn into the samples `mask` names (D3DRS_MULTISAMPLEMASK). The sampled red
/// channel before and after RESZ.
fn resz(ms: i32, tex_size: u32, tex_fmt: D3DFORMAT, mask: Option<u32>) -> (u32, u32) {
    let _s = Switch::set(true);
    let d3d = d3d();
    let (dev, _) = device(&d3d, 0);
    // SAFETY: plain COM calls with live arguments and out pointers; the vertices outlive the
    // draw.
    unsafe {
        let mut tex = None;
        dev.CreateTexture(
            tex_size,
            tex_size,
            1,
            2,
            tex_fmt,
            D3DPOOL(0),
            &mut tex,
            std::ptr::null_mut(),
        )
        .unwrap();
        let tex = tex.unwrap();
        dev.SetRenderTarget(0, &target(&dev, tex_size, 0)).unwrap();
        dev.SetDepthStencilSurface(&tex.GetSurfaceLevel(0).unwrap())
            .unwrap();
        dev.Clear(0, std::ptr::null(), 2, 0, 0.5, 0).unwrap();
        let mut ds = None;
        dev.CreateDepthStencilSurface(
            128,
            128,
            D24S8,
            D3DMULTISAMPLE_TYPE(ms),
            0,
            false,
            &mut ds,
            std::ptr::null_mut(),
        )
        .unwrap();
        let ds = ds.unwrap();
        let rt = target(&dev, 128, ms);
        dev.SetRenderTarget(0, &rt).unwrap();
        dev.SetDepthStencilSurface(&ds).unwrap();
        dev.Clear(0, std::ptr::null(), 2, 0, 0.25, 0).unwrap();
        if let Some(mask) = mask {
            let q = quad(128.0, 0.75);
            dev.SetRenderState(D3DRS_ZENABLE, 1).unwrap();
            dev.SetRenderState(D3DRS_ZWRITEENABLE, 1).unwrap();
            dev.SetRenderState(D3DRS_ZFUNC, 8).unwrap();
            dev.SetRenderState(D3DRS_MULTISAMPLEMASK, mask).unwrap();
            dev.SetFVF(0x4).unwrap();
            dev.BeginScene().unwrap();
            dev.DrawPrimitiveUP(D3DPRIMITIVETYPE(5), 2, q.as_ptr().cast(), 24)
                .unwrap();
            dev.EndScene().unwrap();
            dev.SetRenderState(D3DRS_MULTISAMPLEMASK, u32::MAX).unwrap();
        }
        let before = sampled_red(&dev, &tex);
        dev.SetRenderTarget(0, &rt).unwrap();
        dev.SetDepthStencilSurface(&ds).unwrap();
        dev.SetTexture(0, &tex).unwrap();
        dev.SetRenderState(D3DRS_POINTSIZE, vmmate_d3d9::msaa::RESZ_CODE)
            .unwrap();
        (before, sampled_red(&dev, &tex))
    }
}

fn near(got: u32, depth: f32) -> bool {
    (got as f32 - depth * 255.0).abs() <= 2.0
}

/// MS-12: RESZ from a multisampled depth buffer writes the depth of its first sample: a clear
/// (every sample 0.25), sample 0 alone at 0.75, every sample but 0 at 0.75.
#[test]
fn resz_resolves_the_first_sample_of_a_multisampled_depth_buffer() {
    if !crate::com::executor_or_skip(
        "resz_resolves_the_first_sample_of_a_multisampled_depth_buffer",
    ) {
        return;
    }
    for (mask, depth) in [(None, 0.25), (Some(0x1), 0.75), (Some(0xE), 0.25)] {
        let (before, after) = resz(4, 128, INTZ, mask);
        assert!(near(before, 0.5), "mask {mask:?}: before {before}");
        assert!(
            near(after, depth),
            "mask {mask:?}: after {after}, want {depth}"
        );
    }
}

/// MS-12: RESZ from a depth buffer that is not multisampled copies it.
#[test]
fn resz_copies_a_one_sample_depth_buffer() {
    if !crate::com::executor_or_skip("resz_copies_a_one_sample_depth_buffer") {
        return;
    }
    let (before, after) = resz(0, 128, INTZ, None);
    assert!(near(before, 0.5), "before {before}");
    assert!(near(after, 0.25), "after {after}");
}

/// MS-14 (unconfirmed, the lane's choice): RESZ leaves a texture whose depth format (DF16
/// with a D24S8 buffer) or size differs from the depth buffer's unchanged.
#[test]
fn resz_leaves_a_mismatched_texture_unchanged() {
    if !crate::com::executor_or_skip("resz_leaves_a_mismatched_texture_unchanged") {
        return;
    }
    let (before, after) = resz(4, 128, DF16, None);
    assert_eq!(after, before, "DF16 texture, D24S8 buffer");
    let (before, after) = resz(4, 64, INTZ, None);
    assert!(near(before, 0.5), "before {before}");
    assert_eq!(after, before, "64 x 64 texture, 128 x 128 buffer");
}

/// MS-T17: with VMMATE_D3D9_MSAA off, a NONMASKABLE render target is created without
/// multisampling, reports D3DMULTISAMPLE_NONE, and UpdateSurface to it succeeds (MS-13).
#[test]
fn ms_t17_switch_off_nonmaskable_target_takes_update_surface() {
    if !crate::com::executor_or_skip("ms_t17_switch_off_nonmaskable_target_takes_update_surface") {
        return;
    }
    let _s = Switch::set(false);
    let d3d = d3d();
    let (dev, _) = device(&d3d, 0);
    let mut src = None;
    // SAFETY: plain COM calls with live arguments and out pointers.
    unsafe {
        let rt = target(&dev, 128, 1);
        let mut desc = D3DSURFACE_DESC::default();
        rt.GetDesc(&mut desc).unwrap();
        assert_eq!(desc.MultiSampleType, D3DMULTISAMPLE_TYPE(0));
        dev.CreateOffscreenPlainSurface(
            128,
            128,
            A8R8G8B8,
            D3DPOOL(2),
            &mut src,
            std::ptr::null_mut(),
        )
        .unwrap();
        dev.UpdateSurface(&src.unwrap(), std::ptr::null(), &rt, std::ptr::null())
            .unwrap();
    }
}
