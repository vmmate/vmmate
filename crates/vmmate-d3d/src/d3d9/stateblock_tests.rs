//! Direct3D 9 state blocks through COM (docs/specs/d3d9-tables.md A.5): SB-T6 and SB-T8, SB-T3
//! end to end, the retained answers of SB-1, SB-14, SB-17, SB-19 (SB-T10) and SB-D2 (SB-T11),
//! all five unconfirmed, and SB-7a's transforms (SB-T12, TODAY). Windows target, run under
//! Wine; the device needs the GPU executor, so the tests skip without one
//! (com::executor_or_skip) and run on the Mac under the gpu-tests lock.

use super::*;
use std::ptr::null_mut;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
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
            lpszClassName: w!("vmmate_d3d9_stateblock"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d9_stateblock"),
            w!("d3d9 state blocks"),
            WINDOW_STYLE(0x00CF_0000),
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window")
}

fn params(h: HWND) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 64,
        BackBufferHeight: 64,
        BackBufferFormat: D3DFORMAT(22),
        BackBufferCount: 1,
        SwapEffect: D3DSWAPEFFECT(1),
        hDeviceWindow: h,
        Windowed: true.into(),
        ..Default::default()
    }
}

fn device() -> IDirect3DDevice9 {
    device_with(0x20)
}

/// A device with the D3DCREATE_* `flags` (0x20 software, 0x40 hardware vertex processing).
pub(super) fn device_with(flags: u32) -> IDirect3DDevice9 {
    let h = window();
    let d3d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let mut pp = params(h);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d.CreateDevice(0, D3DDEVTYPE(1), h, flags, &mut pp, &mut dev) }.unwrap();
    dev.unwrap()
}

fn hr<T>(r: windows_core::Result<T>) -> i32 {
    r.map_or_else(|e| e.code().0, |_| 0)
}

/// The app-visible reference count of `i`.
fn count<I: Interface>(i: &I) -> u32 {
    // SAFETY: a live interface.
    unsafe { ref_count(i.as_raw()) }
}

fn matrix(seed: f32) -> windows_numerics::Matrix4x4 {
    windows_numerics::Matrix4x4 {
        M11: seed,
        M22: seed + 1.0,
        M33: seed + 2.0,
        M41: seed * 0.5,
        M44: 1.0,
        ..Default::default()
    }
}

fn viewport(x: u32) -> D3DVIEWPORT9 {
    D3DVIEWPORT9 {
        X: x,
        Y: 2,
        Width: 30,
        Height: 20,
        MinZ: 0.25,
        MaxZ: 0.75,
    }
}

fn material(r: f32) -> D3DMATERIAL9 {
    D3DMATERIAL9 {
        Diffuse: D3DCOLORVALUE {
            r,
            g: 0.5,
            b: 0.25,
            a: 1.0,
        },
        Power: r * 2.0,
        ..Default::default()
    }
}

/// SB-T3 through COM: Capture replaces a recorded block's value with the device's.
#[test]
fn sb_t3_capture_through_com() {
    if !crate::com::executor_or_skip("sb_t3_capture_through_com") {
        return;
    }
    let dev = device();
    // SAFETY: plain COM calls.
    unsafe {
        dev.SetRenderState(D3DRS_ZENABLE, 0).unwrap();
        dev.BeginStateBlock().unwrap();
        dev.SetRenderState(D3DRS_ZENABLE, 1).unwrap();
        let sb = dev.EndStateBlock().unwrap();
        let mut v = 9;
        dev.GetRenderState(D3DRS_ZENABLE, &mut v).unwrap();
        assert_eq!(v, 0, "the device does not change while recording (SB-13)");
        dev.SetRenderState(D3DRS_ZENABLE, 0).unwrap();
        sb.Capture().unwrap();
        dev.SetRenderState(D3DRS_ZENABLE, 1).unwrap();
        sb.Apply().unwrap();
        dev.GetRenderState(D3DRS_ZENABLE, &mut v).unwrap();
        assert_eq!(v, 0);
    }
}

/// SB-T6: Capture and Apply on another block refuse while a block records; End succeeds.
#[test]
fn sb_t6_capture_and_apply_refuse_while_recording() {
    if !crate::com::executor_or_skip("sb_t6_capture_and_apply_refuse_while_recording") {
        return;
    }
    let dev = device();
    // SAFETY: plain COM calls.
    unsafe {
        let other = dev.CreateStateBlock(D3DSBT_ALL).unwrap();
        dev.BeginStateBlock().unwrap();
        assert_eq!(hr(other.Capture()), D3DERR_INVALIDCALL.0);
        assert_eq!(hr(other.Apply()), D3DERR_INVALIDCALL.0);
        assert!(dev.EndStateBlock().is_ok());
        assert!(
            other.Apply().is_ok(),
            "accepted again once the recording ended"
        );
    }
}

/// SB-T8: an ALL block restores textures, streams, indices, viewport, scissor, matrices, clip
/// planes, material and palette, and holds its objects without changing their reported
/// counts once released.
#[test]
fn sb_t8_all_block_restores_and_releases() {
    if !crate::com::executor_or_skip("sb_t8_all_block_restores_and_releases") {
        return;
    }
    let dev = device();
    let (argb, managed) = (D3DFORMAT(21), D3DPOOL(1));
    let (mut tex, mut tex2, mut vb, mut vb2, mut ib, mut ib2) =
        (None, None, None, None, None, None);
    // SAFETY: plain COM calls with out pointers.
    unsafe {
        dev.CreateTexture(16, 16, 1, 0, argb, managed, &mut tex, null_mut())
            .unwrap();
        dev.CreateTexture(8, 8, 1, 0, argb, managed, &mut tex2, null_mut())
            .unwrap();
        dev.CreateVertexBuffer(64, 0, 0, managed, &mut vb, null_mut())
            .unwrap();
        dev.CreateVertexBuffer(64, 0, 0, managed, &mut vb2, null_mut())
            .unwrap();
        dev.CreateIndexBuffer(64, 0, D3DFORMAT(101), managed, &mut ib, null_mut())
            .unwrap();
        dev.CreateIndexBuffer(64, 0, D3DFORMAT(101), managed, &mut ib2, null_mut())
            .unwrap();
    }
    let (tex, tex2, vb, vb2, ib, ib2) = (
        tex.unwrap(),
        tex2.unwrap(),
        vb.unwrap(),
        vb2.unwrap(),
        ib.unwrap(),
        ib2.unwrap(),
    );
    let scissor = RECT {
        left: 1,
        top: 2,
        right: 30,
        bottom: 40,
    };
    let plane = [1.0f32, 0.0, 0.5, 2.0];
    let palette = [PALETTEENTRY::default(); 256];
    // SAFETY: plain COM calls with live arguments.
    unsafe {
        dev.SetTexture(0, &tex).unwrap();
        dev.SetTexture(257, &tex).unwrap();
        dev.SetStreamSource(0, &vb, 8, 16).unwrap();
        dev.SetIndices(&ib).unwrap();
        dev.SetViewport(&viewport(1)).unwrap();
        dev.SetScissorRect(&scissor).unwrap();
        for (s, seed) in [(2, 1.0), (3, 2.0), (16, 3.0), (256, 4.0), (300, 5.0)] {
            dev.SetTransform(D3DTRANSFORMSTATETYPE(s), &matrix(seed))
                .unwrap();
        }
        dev.SetClipPlane(0, plane.as_ptr()).unwrap();
        dev.SetMaterial(&material(0.75)).unwrap();
        dev.SetPaletteEntries(3, palette.as_ptr()).unwrap();
        dev.SetCurrentTexturePalette(3).unwrap();
    }
    let counts = [count(&tex), count(&vb), count(&ib)];
    // SAFETY: plain COM calls with live arguments.
    unsafe {
        let sb = dev.CreateStateBlock(D3DSBT_ALL).unwrap();
        assert_eq!(
            [count(&tex), count(&vb), count(&ib)],
            counts,
            "holding does not count"
        );
        dev.SetTexture(0, &tex2).unwrap();
        dev.SetTexture(257, None).unwrap();
        dev.SetStreamSource(0, &vb2, 4, 12).unwrap();
        dev.SetIndices(&ib2).unwrap();
        dev.SetViewport(&viewport(5)).unwrap();
        dev.SetScissorRect(&RECT::default()).unwrap();
        for (s, seed) in [(2, 9.0), (3, 9.0), (16, 9.0), (256, 9.0), (300, 9.0)] {
            dev.SetTransform(D3DTRANSFORMSTATETYPE(s), &matrix(seed))
                .unwrap();
        }
        dev.SetClipPlane(0, [0.0f32; 4].as_ptr()).unwrap();
        dev.SetMaterial(&material(0.125)).unwrap();
        dev.SetCurrentTexturePalette(0).unwrap();
        sb.Apply().unwrap();

        let t = dev.GetTexture(0).unwrap();
        assert_eq!(t.as_raw(), tex.as_raw());
        drop(t);
        let t = dev.GetTexture(257).unwrap();
        assert_eq!(t.as_raw(), tex.as_raw());
        drop(t);
        let (mut b, mut off, mut stride) = (None, 0, 0);
        dev.GetStreamSource(0, &mut b, &mut off, &mut stride)
            .unwrap();
        assert_eq!((b.unwrap().as_raw(), off, stride), (vb.as_raw(), 8, 16));
        assert_eq!(dev.GetIndices().unwrap().as_raw(), ib.as_raw());
        let mut v = D3DVIEWPORT9::default();
        dev.GetViewport(&mut v).unwrap();
        assert_eq!((v.X, v.Width, v.MinZ), (1, 30, 0.25));
        let mut r = RECT::default();
        dev.GetScissorRect(&mut r).unwrap();
        assert_eq!(r, scissor);
        for (s, seed) in [(2, 1.0), (3, 2.0), (16, 3.0), (256, 4.0), (300, 5.0)] {
            let mut m = windows_numerics::Matrix4x4::default();
            dev.GetTransform(D3DTRANSFORMSTATETYPE(s), &mut m).unwrap();
            assert_eq!(m, matrix(seed), "transform {s}");
        }
        let mut p = [0.0f32; 4];
        dev.GetClipPlane(0, p.as_mut_ptr()).unwrap();
        assert_eq!(p, plane);
        let mut m = D3DMATERIAL9::default();
        dev.GetMaterial(&mut m).unwrap();
        assert_eq!((m.Diffuse.r, m.Power), (0.75, 1.5));
        let mut n = 0;
        dev.GetCurrentTexturePalette(&mut n).unwrap();
        assert_eq!(n, 3);
        drop(sb);
    }
    assert_eq!(
        [count(&tex), count(&vb), count(&ib)],
        counts,
        "back once the block is gone"
    );
    // SAFETY: plain COM calls.
    unsafe {
        dev.SetTexture(0, None).unwrap();
        dev.SetTexture(257, None).unwrap();
        dev.SetStreamSource(0, None, 0, 0).unwrap();
        dev.SetIndices(None).unwrap();
    }
    assert_eq!([count(&tex), count(&vb), count(&ib)], counts);
    drop((tex2, vb2, ib2));
}

/// SB-1 (unconfirmed, today's answer): CreateStateBlock with a type other than ALL,
/// PIXELSTATE or VERTEXSTATE is D3DERR_INVALIDCALL.
#[test]
fn sb_1_unconfirmed_other_block_types_are_refused() {
    if !crate::com::executor_or_skip("sb_1_unconfirmed_other_block_types_are_refused") {
        return;
    }
    let dev = device();
    for ty in [0, 4, 5, -1, 0x7fff_ffff] {
        // SAFETY: plain COM call.
        let r = hr(unsafe { dev.CreateStateBlock(D3DSTATEBLOCKTYPE(ty)) });
        assert_eq!(r, D3DERR_INVALIDCALL.0, "type {ty}");
    }
}

/// SB-14 (unconfirmed, today's answers): while a block records, MultiplyTransform,
/// SetRenderTarget's viewport reset and DrawPrimitiveUP's stream reset change the device and
/// are not recorded.
#[test]
fn sb_14_unconfirmed_side_effects_change_the_device_and_are_not_recorded() {
    if !crate::com::executor_or_skip(
        "sb_14_unconfirmed_side_effects_change_the_device_and_are_not_recorded",
    ) {
        return;
    }
    let dev = device();
    let world = D3DTRANSFORMSTATETYPE(256);
    let mut vb = None;
    // SAFETY: plain COM call with an out pointer.
    unsafe {
        dev.CreateVertexBuffer(64, 0, 0, D3DPOOL(1), &mut vb, null_mut())
            .unwrap();
    }
    let vb = vb.unwrap();
    let triangle = [0.0f32; 9];
    // SAFETY: plain COM calls with live arguments; the vertices outlive the draw.
    unsafe {
        dev.SetTransform(world, &matrix(1.0)).unwrap();
        dev.SetViewport(&viewport(3)).unwrap();
        dev.SetStreamSource(0, &vb, 0, 12).unwrap();
        dev.SetFVF(2).unwrap();
        let rt = dev.GetRenderTarget(0).unwrap();
        dev.BeginStateBlock().unwrap();
        dev.MultiplyTransform(world, &matrix(2.0)).unwrap();
        dev.SetRenderTarget(0, &rt).unwrap();
        dev.BeginScene().unwrap();
        dev.DrawPrimitiveUP(D3DPRIMITIVETYPE(4), 1, triangle.as_ptr().cast(), 12)
            .unwrap();
        dev.EndScene().unwrap();
        let sb = dev.EndStateBlock().unwrap();

        let mut m = windows_numerics::Matrix4x4::default();
        dev.GetTransform(world, &mut m).unwrap();
        assert_ne!(m, matrix(1.0), "MultiplyTransform changes the device");
        let mut v = D3DVIEWPORT9::default();
        dev.GetViewport(&mut v).unwrap();
        assert_eq!(
            (v.X, v.Y, v.Width, v.Height),
            (0, 0, 64, 64),
            "SetRenderTarget resets the viewport"
        );
        let (mut b, mut off, mut stride) = (None, 0, 0);
        dev.GetStreamSource(0, &mut b, &mut off, &mut stride)
            .unwrap();
        assert!(b.is_none(), "DrawPrimitiveUP resets stream 0");

        dev.SetTransform(world, &matrix(5.0)).unwrap();
        dev.SetViewport(&viewport(7)).unwrap();
        dev.SetStreamSource(0, &vb, 4, 12).unwrap();
        sb.Apply().unwrap();
        dev.GetTransform(world, &mut m).unwrap();
        assert_eq!(m, matrix(5.0), "MultiplyTransform was not recorded");
        dev.GetViewport(&mut v).unwrap();
        assert_eq!(v.X, 7, "the viewport reset was not recorded");
        let mut b = None;
        dev.GetStreamSource(0, &mut b, &mut off, &mut stride)
            .unwrap();
        assert_eq!(
            (b.unwrap().as_raw(), off),
            (vb.as_raw(), 4),
            "the stream reset was not recorded"
        );
        dev.SetStreamSource(0, None, 0, 0).unwrap();
    }
}

/// SB-17 (unconfirmed, today's answers): EndStateBlock while not recording, BeginStateBlock
/// while recording and EndStateBlock with a NULL out pointer are D3DERR_INVALIDCALL and leave
/// the recording as it was; Reset ends a recording.
#[test]
fn sb_17_unconfirmed_begin_and_end_answers() {
    if !crate::com::executor_or_skip("sb_17_unconfirmed_begin_and_end_answers") {
        return;
    }
    let dev = device();
    // SAFETY: plain COM calls; the raw EndStateBlock call passes a NULL out pointer on purpose.
    unsafe {
        assert_eq!(
            hr(dev.EndStateBlock()),
            D3DERR_INVALIDCALL.0,
            "End while not recording"
        );
        dev.BeginStateBlock().unwrap();
        assert_eq!(
            hr(dev.BeginStateBlock()),
            D3DERR_INVALIDCALL.0,
            "Begin while recording"
        );
        let end = Interface::vtable(&dev).EndStateBlock;
        assert_eq!(
            end(Interface::as_raw(&dev), null_mut()),
            D3DERR_INVALIDCALL,
            "End with a NULL out pointer"
        );
        assert!(
            dev.EndStateBlock().is_ok(),
            "the refused calls left the recording on"
        );
        dev.BeginStateBlock().unwrap();
        let mut cp = D3DDEVICE_CREATION_PARAMETERS::default();
        dev.GetCreationParameters(&mut cp).unwrap();
        let mut pp = params(cp.hFocusWindow);
        dev.Reset(&mut pp).unwrap();
        assert_eq!(
            hr(dev.EndStateBlock()),
            D3DERR_INVALIDCALL.0,
            "Reset ended the recording"
        );
    }
}

/// SB-T10 (SB-19, unconfirmed, today's answer): a Set call that fails while a block records
/// is recorded with the states it names at their unchanged values; constants past the last
/// register are not recorded.
#[test]
fn sb_t10_failed_sets_record_the_unchanged_values() {
    if !crate::com::executor_or_skip("sb_t10_failed_sets_record_the_unchanged_values") {
        return;
    }
    let dev = device();
    let light = |r: f32| D3DLIGHT9 {
        Type: D3DLIGHTTYPE(1),
        Diffuse: D3DCOLORVALUE {
            r,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        },
        Range: 10.0,
        ..Default::default()
    };
    // SAFETY: plain COM calls; the NULL light and the overlong constant range fail on purpose.
    unsafe {
        dev.SetLight(1, &light(0.5)).unwrap();
        dev.SetVertexShaderConstantF(250, [1.0f32; 4].as_ptr(), 1)
            .unwrap();
        dev.BeginStateBlock().unwrap();
        assert_eq!(hr(dev.SetLight(1, std::ptr::null())), D3DERR_INVALIDCALL.0);
        let ten = [[2.0f32; 4]; 10];
        assert_eq!(
            hr(dev.SetVertexShaderConstantF(250, ten.as_ptr().cast(), 10)),
            D3DERR_INVALIDCALL.0
        );
        let sb = dev.EndStateBlock().unwrap();
        dev.SetLight(1, &light(0.75)).unwrap();
        dev.SetVertexShaderConstantF(250, [3.0f32; 4].as_ptr(), 1)
            .unwrap();
        sb.Apply().unwrap();
        let mut l = D3DLIGHT9::default();
        dev.GetLight(1, &mut l).unwrap();
        assert_eq!(l.Diffuse.r, 0.5, "light 1 put back");
        let mut c = [[9.0f32; 4]; 6];
        dev.GetVertexShaderConstantF(250, c.as_mut_ptr().cast(), 6)
            .unwrap();
        assert_eq!(c[0], [1.0; 4], "constant 250 put back");
        assert_eq!(c[1..], [[0.0; 4]; 5], "251 to 255 recorded unchanged");
    }
}

/// SB-T11 (SB-D2, unconfirmed, value retained) through COM: a recorded block holds a
/// `D3DTSS_CONSTANT` set while recording, on stages 0 and 7; Apply sets it and Capture
/// updates it.
#[test]
fn sb_t11_recorded_blocks_hold_the_stage_constant() {
    if !crate::com::executor_or_skip("sb_t11_recorded_blocks_hold_the_stage_constant") {
        return;
    }
    let dev = device();
    let constant = D3DTEXTURESTAGESTATETYPE(32);
    let set = |v: u32| {
        for stage in [0u32, 7] {
            // SAFETY: plain COM call.
            unsafe { dev.SetTextureStageState(stage, constant, v) }.unwrap();
        }
    };
    let get = || {
        [0u32, 7].map(|stage| {
            let mut v = 0u32;
            // SAFETY: plain COM call; out pointer.
            unsafe { dev.GetTextureStageState(stage, constant, &mut v) }.unwrap();
            v
        })
    };
    // SAFETY: plain COM calls.
    unsafe {
        dev.BeginStateBlock().unwrap();
        set(0x11);
        let sb = dev.EndStateBlock().unwrap();
        set(0x22);
        sb.Apply().unwrap();
        assert_eq!(get(), [0x11; 2], "Apply sets the recorded value");
        set(0x33);
        sb.Capture().unwrap();
        set(0x22);
        sb.Apply().unwrap();
        assert_eq!(get(), [0x33; 2], "Capture updates it");
    }
}

/// SB-T12 (SB-7a, TODAY until WP-26) through COM, with software and hardware vertex
/// processing: sbprobe's script for the seven transforms, every line compared with build A's
/// record (docs/specs/probes/sbtt/records/A-sbprobe.txt), m1's MultiplyTransform rows and
/// SetTransform(WORLDMATRIX(255)) included.
#[test]
fn sb_t12_transforms_in_blocks_through_com() {
    if !crate::com::executor_or_skip("sb_t12_transforms_in_blocks_through_com") {
        return;
    }
    let record = include_str!("../../../../docs/specs/probes/sbtt/records/A-sbprobe.txt");
    let ty = |t: u32| D3DTRANSFORMSTATETYPE(t as i32);
    let mat = |base: f32| -> [f32; 16] { std::array::from_fn(|i| base + i as f32 / 16.0) };
    let name = |t: u32| match t {
        2 => "VIEW".to_string(),
        3 => "PROJECTION".to_string(),
        16..=23 => format!("TEXTURE{}", t - 16),
        _ => format!("WORLD{}", t - 256),
    };
    for (vpn, flags) in [("swvp", 0x20u32), ("hwvp", 0x40)] {
        let want: Vec<&str> = record
            .lines()
            .filter_map(|l| l.strip_prefix(vpn).and_then(|l| l.strip_prefix(' ')))
            .filter(|l| !l.starts_with("MaxVertexBlend"))
            .collect();
        let dev = device_with(flags);
        let mut got: Vec<String> = Vec::new();
        // SAFETY: plain COM calls; every matrix pointer is a live 16-float array.
        unsafe {
            let set = |t: u32, base: f32| {
                dev.SetTransform(ty(t), mat(base).as_ptr().cast()).unwrap();
            };
            let get = |t: u32| {
                let mut g = [0.0f32; 16];
                dev.GetTransform(ty(t), g.as_mut_ptr().cast()).unwrap();
                g
            };
            let which = |t: u32, a: f32| -> &'static str {
                let g = get(t);
                [("A", a), ("B", a + 1.0), ("C", a + 2.0)]
                    .into_iter()
                    .find(|&(_, v)| g == mat(v))
                    .map_or("other", |(n, _)| n)
            };
            got.push(format!(
                "settransform-world255={:08x}",
                hr(dev.SetTransform(ty(511), mat(5.0).as_ptr().cast())) as u32
            ));
            for (x, t) in [2u32, 3, 16, 23, 256, 257, 511].into_iter().enumerate() {
                let a = (10 * (x + 1)) as f32;
                let tn = name(t);
                for (k, kn) in [(1, "ALL"), (2, "PIXEL"), (3, "VERTEX")] {
                    set(t, a);
                    let sb = dev.CreateStateBlock(D3DSTATEBLOCKTYPE(k)).unwrap();
                    set(t, a + 1.0);
                    sb.Apply().unwrap();
                    got.push(format!("s1-create-apply {kn} {tn} {}", which(t, a)));
                    set(t, a + 2.0);
                    sb.Capture().unwrap();
                    set(t, a + 1.0);
                    sb.Apply().unwrap();
                    got.push(format!("s2-capture-apply {kn} {tn} {}", which(t, a)));
                }
                set(t, a + 2.0);
                dev.BeginStateBlock().unwrap();
                set(t, a);
                got.push(format!("r0-get-while-recording {tn} {}", which(t, a)));
                let rb = dev.EndStateBlock().unwrap();
                got.push(format!("r0-get-after-end {tn} {}", which(t, a)));
                set(t, a + 1.0);
                rb.Apply().unwrap();
                got.push(format!("r1-record-apply {tn} {}", which(t, a)));
                set(t, a + 2.0);
                rb.Capture().unwrap();
                set(t, a + 1.0);
                rb.Apply().unwrap();
                got.push(format!("r2-capture-apply {tn} {}", which(t, a)));
                dev.BeginStateBlock().unwrap();
                dev.SetRenderState(D3DRENDERSTATETYPE(7), 1).unwrap();
                let rb = dev.EndStateBlock().unwrap();
                set(t, a + 2.0);
                rb.Capture().unwrap();
                set(t, a + 1.0);
                rb.Apply().unwrap();
                got.push(format!("r3-other-state {tn} {}", which(t, a)));
                dev.BeginStateBlock().unwrap();
                dev.SetRenderState(D3DRENDERSTATETYPE(7), 0).unwrap();
                let r1 = dev.EndStateBlock().unwrap();
                dev.BeginStateBlock().unwrap();
                set(t, a);
                let r2 = dev.EndStateBlock().unwrap();
                set(t, a + 1.0);
                r1.Apply().unwrap();
                got.push(format!("r4-first-of-two {tn} {}", which(t, a)));
                r2.Apply().unwrap();
                got.push(format!("r4-second-of-two {tn} {}", which(t, a)));
                let id: [f32; 16] = std::array::from_fn(|i| f32::from(i % 5 == 0));
                let mut two = id;
                for i in [0, 5, 10] {
                    two[i] = 2.0;
                }
                let m11 = || get(t)[0];
                dev.SetTransform(ty(t), id.as_ptr().cast()).unwrap();
                dev.BeginStateBlock().unwrap();
                dev.MultiplyTransform(ty(t), two.as_ptr().cast()).unwrap();
                got.push(format!("m1-multiply-while-recording {tn} _11={}", m11()));
                let rb = dev.EndStateBlock().unwrap();
                got.push(format!("m1-after-end {tn} _11={}", m11()));
                dev.SetTransform(ty(t), id.as_ptr().cast()).unwrap();
                rb.Apply().unwrap();
                got.push(format!("m1-after-apply {tn} _11={}", m11()));
            }
            set(256, 90.0);
            got.push(format!("w0-world-is-worldmatrix0 {}", which(256, 90.0)));
        }
        assert_eq!(got.len(), want.len(), "{vpn}");
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g, w, "{vpn}");
        }
    }
}

/// FV-3a (docs/specs/d3d9-tables.md section Q): SetFVF(0) is D3D_OK; outside a recording GetFVF
/// then answers 0 and the declaration has no elements (the end marker alone), and while a state
/// block records it records nothing: the block neither captures the current declaration nor
/// changes it when applied. A recorded non-zero code is applied. FV-5 item 1: a refused array
/// is E_FAIL; a null one D3DERR_INVALIDCALL (item 3, retained).
#[test]
fn fv_3a_setfvf_0_records_nothing_through_com() {
    if !crate::com::executor_or_skip("fv_3a_setfvf_0_records_nothing_through_com") {
        return;
    }
    let dev = device();
    let fvf = || {
        let mut v = 9;
        // SAFETY: plain COM call with a live out pointer.
        unsafe { dev.GetFVF(&mut v) }.unwrap();
        v
    };
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(fvf(), 0, "no declaration set");
        assert_eq!(hr(dev.SetFVF(0)), 0);
        assert_eq!(fvf(), 0);
        dev.SetFVF(0x42).unwrap();
        dev.BeginStateBlock().unwrap();
        assert_eq!(hr(dev.SetFVF(0)), 0);
        let sb = dev.EndStateBlock().unwrap();
        assert_eq!(fvf(), 0x42);
        dev.SetFVF(0x44).unwrap();
        sb.Apply().unwrap();
        assert_eq!(fvf(), 0x44, "the block holds no declaration");
        dev.BeginStateBlock().unwrap();
        dev.SetFVF(0x42).unwrap();
        let sb = dev.EndStateBlock().unwrap();
        assert_eq!(fvf(), 0x44);
        sb.Apply().unwrap();
        assert_eq!(fvf(), 0x42);
        dev.SetFVF(0x42).unwrap();
        dev.SetFVF(0).unwrap();
        assert_eq!(fvf(), 0, "SetFVF(0) after 0x042");
        let mut n = 0;
        dev.GetVertexDeclaration()
            .unwrap()
            .GetDeclaration(null_mut(), &mut n)
            .unwrap();
        assert_eq!(n, 1, "the end marker alone");
        let pos = D3DVERTEXELEMENT9 {
            Type: 2,
            ..Default::default()
        };
        let end = D3DVERTEXELEMENT9 {
            Stream: 0xff,
            Type: 17,
            ..Default::default()
        };
        for bad in [D3DVERTEXELEMENT9 { Type: 18, ..pos }, pos] {
            let r = dev.CreateVertexDeclaration([pos, bad, end].as_ptr());
            assert_eq!(r.map(|_| ()).map_err(|e| e.code()), Err(E_FAIL));
        }
        let r = dev.CreateVertexDeclaration(std::ptr::null());
        assert_eq!(hr(r.map(|_| ())), rules::D3DERR_INVALIDCALL);
    }
}
