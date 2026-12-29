//! Null out pointers of the resources' retval methods (GetDevice, GetSurfaceLevel,
//! GetCubeMapSurface, GetVolumeLevel): D3DERR_INVALIDCALL, not a fault inside windows-rs
//! (`retval_guards`). Windows target; run under Wine with scripts/d3d-wine-tests.py
//! `d3d9::com::null_out_tests`, under the gpu-tests lock (a device opens the GPU executor).

use super::*;
use std::ptr::null_mut;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WNDCLASSW,
};

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_d3d9_nullout"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d9_nullout"),
            w!("d3d9"),
            WINDOW_STYLE(0x00CF_0000),
            0,
            0,
            320,
            240,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window")
}

/// The vtable of a COM interface pointer.
fn vt<'a, V>(p: *mut c_void) -> &'a V {
    // SAFETY: a live interface pointer of the vtable type V (the callers name it).
    unsafe { &**(p as *const *const V) }
}

#[test]
fn resource_retvals_answer_null_with_invalidcall() {
    if !crate::com::executor_or_skip("resource_retvals_answer_null_with_invalidcall") {
        return;
    }
    let h = window();
    let d3d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 64,
        BackBufferHeight: 64,
        BackBufferFormat: D3DFORMAT(22),
        BackBufferCount: 1,
        SwapEffect: D3DSWAPEFFECT(1),
        hDeviceWindow: h,
        Windowed: true.into(),
        ..Default::default()
    };
    let mut dev = None;
    // SAFETY: plain COM call; D3DCREATE_SOFTWARE_VERTEXPROCESSING.
    unsafe { d3d.CreateDevice(0, D3DDEVTYPE(1), h, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    let invalid = D3DERR_INVALIDCALL;
    let (argb, managed, sysmem) = (D3DFORMAT(21), D3DPOOL(1), D3DPOOL(2));

    let mut tex = None;
    let mut cube = None;
    let mut vol = None;
    let mut vb = None;
    let mut ib = None;
    let mut off = None;
    // SAFETY: plain COM calls with out pointers.
    unsafe {
        dev.CreateTexture(16, 16, 1, 0, argb, managed, &mut tex, null_mut())
            .unwrap();
        dev.CreateCubeTexture(16, 1, 0, argb, managed, &mut cube, null_mut())
            .unwrap();
        dev.CreateVolumeTexture(8, 8, 8, 1, 0, argb, managed, &mut vol, null_mut())
            .unwrap();
        dev.CreateVertexBuffer(64, 0, 0, managed, &mut vb, null_mut())
            .unwrap();
        dev.CreateIndexBuffer(64, 0, D3DFORMAT(101), managed, &mut ib, null_mut())
            .unwrap();
        dev.CreateOffscreenPlainSurface(16, 16, argb, sysmem, &mut off, null_mut())
            .unwrap();
    }
    let (tex, cube, vol) = (tex.unwrap(), cube.unwrap(), vol.unwrap());
    let (vb, ib, off) = (vb.unwrap(), ib.unwrap(), off.unwrap());
    // SAFETY: plain COM calls.
    let (level, vlevel, sb, query, decl) = unsafe {
        let ends = [D3DVERTEXELEMENT9 {
            Stream: 0xff,
            Type: 17, // D3DDECLTYPE_UNUSED
            ..Default::default()
        }];
        (
            tex.GetSurfaceLevel(0).unwrap(),
            vol.GetVolumeLevel(0).unwrap(),
            dev.CreateStateBlock(D3DSBT_ALL).unwrap(),
            dev.CreateQuery(D3DQUERYTYPE(8)).unwrap(), // EVENT
            dev.CreateVertexDeclaration(ends.as_ptr()).unwrap(),
        )
    };

    // SAFETY: each call goes through the object's own vtable with a null out pointer (the
    // guard answers before anything is written) or a valid one.
    unsafe {
        let r = tex.as_raw();
        let v = vt::<IDirect3DTexture9_Vtbl>(r);
        assert_eq!(
            (v.base__.base__.GetDevice)(r, null_mut()),
            invalid,
            "texture GetDevice"
        );
        assert_eq!(
            (v.GetSurfaceLevel)(r, 0, null_mut()),
            invalid,
            "GetSurfaceLevel"
        );
        let mut s = null_mut();
        assert_eq!(
            (v.GetSurfaceLevel)(r, 0, &mut s),
            S_OK,
            "GetSurfaceLevel non-null"
        );
        drop(IDirect3DSurface9::from_raw(s));

        let r = cube.as_raw();
        let v = vt::<IDirect3DCubeTexture9_Vtbl>(r);
        assert_eq!(
            (v.base__.base__.GetDevice)(r, null_mut()),
            invalid,
            "cube GetDevice"
        );
        assert_eq!(
            (v.GetCubeMapSurface)(r, D3DCUBEMAP_FACES(0), 0, null_mut()),
            invalid,
            "GetCubeMapSurface"
        );

        let r = vol.as_raw();
        let v = vt::<IDirect3DVolumeTexture9_Vtbl>(r);
        assert_eq!(
            (v.base__.base__.GetDevice)(r, null_mut()),
            invalid,
            "volume tex GetDevice"
        );
        assert_eq!(
            (v.GetVolumeLevel)(r, 0, null_mut()),
            invalid,
            "GetVolumeLevel"
        );

        for (r, what) in [
            (level.as_raw(), "level surface"),
            (off.as_raw(), "offscreen surface"),
        ] {
            let v = vt::<IDirect3DSurface9_Vtbl>(r);
            assert_eq!(
                (v.base__.GetDevice)(r, null_mut()),
                invalid,
                "{what} GetDevice"
            );
        }
        let r = vlevel.as_raw();
        assert_eq!(
            (vt::<IDirect3DVolume9_Vtbl>(r).GetDevice)(r, null_mut()),
            invalid,
            "volume GetDevice"
        );
        let r = vb.as_raw();
        assert_eq!(
            (vt::<IDirect3DVertexBuffer9_Vtbl>(r).base__.GetDevice)(r, null_mut()),
            invalid,
            "vertex buffer GetDevice"
        );
        let r = ib.as_raw();
        assert_eq!(
            (vt::<IDirect3DIndexBuffer9_Vtbl>(r).base__.GetDevice)(r, null_mut()),
            invalid,
            "index buffer GetDevice"
        );
        let r = sb.as_raw();
        assert_eq!(
            (vt::<IDirect3DStateBlock9_Vtbl>(r).GetDevice)(r, null_mut()),
            invalid,
            "state block GetDevice"
        );
        let r = query.as_raw();
        assert_eq!(
            (vt::<IDirect3DQuery9_Vtbl>(r).GetDevice)(r, null_mut()),
            invalid,
            "query GetDevice"
        );
        let r = decl.as_raw();
        assert_eq!(
            (vt::<IDirect3DVertexDeclaration9_Vtbl>(r).GetDevice)(r, null_mut()),
            invalid,
            "declaration GetDevice"
        );
        let mut d = null_mut();
        assert_eq!(
            (vt::<IDirect3DVertexDeclaration9_Vtbl>(r).GetDevice)(r, &mut d),
            S_OK,
            "GetDevice non-null"
        );
        assert_eq!(d, dev.as_raw(), "the device");
        drop(IDirect3DDevice9::from_raw(d));
    }
    drop((
        tex, cube, vol, vb, ib, off, level, vlevel, sb, query, decl, dev, d3d,
    ));
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}
