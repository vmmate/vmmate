//! Direct3D 8 wrapper lifetimes and shader measuring (Windows target; run under Wine with
//! scripts/d3d-wine-tests.py `d3d9::d3d8::tests`, under the gpu-tests lock: a device opens
//! the GPU executor).
//!
//! - An additional swap chain's back buffer released to 0, then a Reset, then the swap chain
//!   released: each wrapper is freed exactly once (Reset freed the owned back buffer, and the
//!   swap chain freed it again).
//! - The swap chain released while the app still holds its back buffer: the back buffer stays
//!   usable and both go with its last Release.
//! - Shaders with a raw 0x0000FFFF inside a comment or a `def` constant, and declarations with
//!   a 0xFFFFFFFF `D3DVSD_CONST` value, keep their full length.

use super::*;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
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
            lpszClassName: w!("vmmate_d3d8_test"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d8_test"),
            w!("d3d8"),
            WINDOW_STYLE(0x00CF_0000 | 0x1000_0000),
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

fn pp(hwnd: HWND) -> Pp8 {
    Pp8 {
        width: 160,
        height: 120,
        format: 22, // X8R8G8B8
        count: 1,
        ms: 0,
        swap: 1, // DISCARD
        hwnd: hwnd.0,
        windowed: 1,
        auto_ds: 0,
        ds_format: 0,
        flags: 0,
        refresh: 0,
        interval: 0,
    }
}

/// A windowed vmmate D3D8 device (IDirect3D8 released: the device holds it).
fn device(hwnd: HWND) -> P {
    // SAFETY: our own export.
    let d3d = unsafe { Direct3DCreate8(220) };
    assert!(!d3d.is_null());
    assert_eq!(
        obj_vtbl(d3d),
        &D3D8_VT as *const _ as *const c_void,
        "vmmate's D3D8, not Wine's"
    );
    let mut p = pp(hwnd);
    let mut dev: P = null_mut();
    // SAFETY: valid arguments; D3DCREATE_SOFTWARE_VERTEXPROCESSING.
    let hr = unsafe { d8_create_device(d3d, 0, 1, hwnd.0, 0x20, &mut p, &mut dev) };
    assert_eq!(hr, S_OK, "CreateDevice");
    // SAFETY: the reference Direct3DCreate8 returned.
    unsafe { d8_release(d3d) };
    dev
}

fn obj_vtbl(p: P) -> *const c_void {
    // SAFETY: a COM object.
    unsafe { *(p as *const *const c_void) }
}

fn live() -> usize {
    LIVE.lock().unwrap().len()
}

fn swap_chain(dev: P, hwnd: HWND) -> P {
    let mut p = pp(hwnd);
    let mut sc: P = null_mut();
    // SAFETY: valid arguments.
    assert_eq!(
        unsafe { dev_add_swapchain(dev, &mut p, &mut sc) },
        S_OK,
        "CreateAdditionalSwapChain"
    );
    sc
}

fn back_buffer(sc: P) -> P {
    let mut bb: P = null_mut();
    // SAFETY: valid arguments.
    assert_eq!(
        unsafe { sc_back_buffer(sc, 0, 0, &mut bb) },
        S_OK,
        "GetBackBuffer"
    );
    assert!(!bb.is_null());
    bb
}

/// CP-4 and CP-5 at the COM face: IDirect3D8::GetDeviceCaps's D3DCAPS8 (`caps_out`, which
/// d8_caps and the device's GetDeviceCaps share) follows the switch in both states.
#[test]
fn d3d8_caps_per_switch_state() {
    use super::super::core::CAPS_TEST;
    let mut c9 = [0u32; 80];
    (c9[3], c9[5], c9[39], c9[49], c9[51]) =
        (0x6002_0000, 0x8000_000f, 0x17b, 0xfffe_0300, 0xffff_0300);
    for (on, caps2, intervals, vp) in [
        (false, 0x6002_0000, 0x8000_0001, 0x17b),
        (true, 0x200a_0000, 0x8000_000f, 0x7b),
    ] {
        CAPS_TEST.with(|s| s.set(Some(on)));
        let mut c8 = [0u32; rules::CAPS8_DWORDS];
        // SAFETY: a D3DCAPS8-sized out buffer.
        unsafe { caps_out(&c9, c8.as_mut_ptr()) };
        CAPS_TEST.with(|s| s.set(None));
        assert_eq!(
            (c8[3], c8[5], c8[39], c8[49], c8[51]),
            (caps2, intervals, vp, 0xfffe_0101, 0xffff_0104),
            "switch {on}"
        );
    }
}

#[test]
fn swap_chain_back_buffer_freed_once_after_reset() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("swap_chain_back_buffer_freed_once_after_reset") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    let sc = swap_chain(dev, hwnd);
    let bb = back_buffer(sc);
    assert_eq!(live(), base + 2);
    // SAFETY: the app's references, as a D3D8 game drops them.
    unsafe {
        assert_eq!(o_release(bb), 0);
        // Reset frees idle implicit wrappers: never the swap chain's (freed with it below)
        let mut p = pp(hwnd);
        let _ = dev_reset(dev, &mut p);
        assert_eq!(
            live(),
            base + 2,
            "Reset left the owned back buffer to its swap chain"
        );
        assert_eq!(o_release(sc), 0);
        assert_eq!(live(), base, "the swap chain freed its back buffer once");
        assert_eq!(dev_release(dev), 0);
    }
    assert_eq!(live(), base);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

#[test]
fn back_buffer_outlives_released_swap_chain() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("back_buffer_outlives_released_swap_chain") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    let sc = swap_chain(dev, hwnd);
    let bb = back_buffer(sc);
    // SAFETY: the app's references; the back buffer is used after its swap chain's Release.
    unsafe {
        assert_eq!(o_release(sc), 0);
        assert_eq!(live(), base + 2, "a held back buffer keeps its swap chain");
        let mut desc = [0u32; 8];
        assert_eq!(s_desc(bb, desc.as_mut_ptr()), S_OK);
        assert_eq!(
            (desc[6], desc[7]),
            (160, 120),
            "the back buffer is still the swap chain's"
        );
        // AddRef/Release round trip while pinned, then a Reset (the held one is not idle)
        assert_eq!(o_addref(bb), 2);
        assert_eq!(o_release(bb), 1);
        assert_eq!(o_release(bb), 0);
        assert_eq!(live(), base, "the last back buffer Release freed both");
        assert_eq!(dev_release(dev), 0);
    }
    assert_eq!(live(), base);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

#[test]
fn shader_lengths_by_structure() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("shader_lengths_by_structure") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    // ps_1_1 with a comment and a def constant holding 0x0000FFFF before the real END
    let ps = [
        0xFFFF_0101_u32,
        0x0002_FFFE,
        0x0000_FFFF,
        0x1234_5678,
        0x0000_0051,
        0xA00F_0000,
        0x0000_FFFF,
        0,
        0,
        0,
        0x0000_0001,
        0x800F_0000,
        0xA0E4_0000,
        0x0000_FFFF,
    ];
    // a declaration whose CONST value is 0xFFFFFFFF
    let decl = [
        1 << 29,               // STREAM(0)
        2 << 29 | 2 << 16,     // REG(v0, FLOAT3)
        4 << 29 | 1 << 25 | 4, // CONST c4, one register
        0xFFFF_FFFF,
        0,
        0,
        0,
        0xFFFF_FFFF, // END
    ];
    // SAFETY: valid arguments.
    unsafe {
        let mut h = 0u32;
        assert_eq!(
            dev_create_ps(dev, ps.as_ptr(), &mut h),
            S_OK,
            "CreatePixelShader"
        );
        let mut size = 0u32;
        assert_eq!(dev_get_ps_func(dev, h, null_mut(), &mut size), S_OK);
        assert_eq!(
            size as usize,
            ps.len() * 4,
            "the whole function, not up to the comment's 0x0000FFFF"
        );
        assert_eq!(dev_delete_ps(dev, h), S_OK);
        let mut vh = 0u32;
        assert_eq!(
            dev_create_vs(dev, decl.as_ptr(), null_mut(), &mut vh, 0),
            S_OK,
            "CreateVertexShader"
        );
        let mut size = 0u32;
        assert_eq!(dev_get_vs_decl(dev, vh, null_mut(), &mut size), S_OK);
        assert_eq!(
            size as usize,
            decl.len() * 4,
            "the whole declaration, not up to the CONST value"
        );
        assert_eq!(dev_delete_vs(dev, vh), S_OK);
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

// ------------------------------------------------------------------ section T (F8-T)

/// F8-3 through lock_validated with a stand-in lock: the HRESULT, the D3DLOCKED_RECT after the
/// call (preset to Pitch 0x55555555, pBits 0x66666666) and whether the lock ran.
fn lock_case(
    rect: Option<[i32; 4]>,
    size: Option<(u32, u32)>,
    lock_hr: HR,
) -> (HR, i32, usize, bool) {
    let mut lr = LockedRect {
        pitch: 0x5555_5555,
        bits: 0x6666_6666_usize as P,
    };
    let lrp = &mut lr as *mut LockedRect;
    let rp = rect
        .as_ref()
        .map_or(null_mut(), |r| r as *const [i32; 4] as P);
    let mut ran = false;
    // SAFETY: lrp and rp point at the locals above.
    let hr = unsafe {
        lock_validated(
            lrp as P,
            rp,
            || size,
            || {
                ran = true;
                if lock_hr >= 0 {
                    (*lrp).pitch = 256;
                    (*lrp).bits = 0x1000_usize as P;
                }
                lock_hr
            },
        )
    };
    (hr, lr.pitch, lr.bits as usize, ran)
}

/// F8-T, F8-3 per refused rectangle (WP-20 step 6's list) and the cleared result.
#[test]
fn f8_3_lock_rect_refusals_clear_the_result() {
    let s = Some((64, 64));
    assert_eq!(
        lock_case(None, s, S_OK),
        (S_OK, 256, 0x1000, true),
        "NULL locks the whole surface"
    );
    assert_eq!(
        lock_case(Some([0, 0, 64, 64]), s, S_OK),
        (S_OK, 256, 0x1000, true)
    );
    assert_eq!(
        lock_case(Some([10, 20, 30, 40]), s, S_OK),
        (S_OK, 256, 0x1000, true)
    );
    for r in [
        [60, 60, 70, 70],
        [10, 10, 5, 5],
        [0, 0, 0, 0],
        [-1, 0, 4, 4],
        [0, -1, 4, 4],
        [0, 0, 65, 64],
        [0, 0, 64, 65],
    ] {
        assert_eq!(
            lock_case(Some(r), s, S_OK),
            (INVALIDCALL, 0, 0, false),
            "rect {r:?}"
        );
    }
    // a lock Direct3D 9 refuses (a second LockRect while locked): cleared too
    assert_eq!(lock_case(None, s, INVALIDCALL), (INVALIDCALL, 0, 0, true));
    assert_eq!(
        lock_case(Some([0, 0, 8, 8]), s, INVALIDCALL),
        (INVALIDCALL, 0, 0, true)
    );
    // OWN: an unreadable size leaves the rectangle to Direct3D 9's lock
    assert_eq!(
        lock_case(Some([60, 60, 70, 70]), None, INVALIDCALL),
        (INVALIDCALL, 0, 0, true)
    );
    // a NULL D3DLOCKED_RECT is not written
    let r = [0, 0, 0, 0];
    // SAFETY: a NULL result pointer and a local RECT.
    let hr = unsafe { lock_validated(null_mut(), &r as *const [i32; 4] as P, || s, || S_OK) };
    assert_eq!(hr, INVALIDCALL);
}

#[cfg(target_arch = "x86")]
fn x87_words() -> (u16, u16) {
    let (mut cw, mut sw) = (0u16, 0u16);
    // SAFETY: stores of this thread's x87 control and status words into locals.
    unsafe {
        std::arch::asm!(
            "fnstcw word ptr [{c}]",
            "fnstsw word ptr [{s}]",
            c = in(reg) &mut cw,
            s = in(reg) &mut sw,
            options(nostack, preserves_flags)
        )
    };
    (cw, sw)
}

#[cfg(target_arch = "x86")]
fn x87_set(cw: u16) {
    // SAFETY: this thread's x87 control word, pending exceptions cleared first.
    unsafe {
        std::arch::asm!(
            "fnclex",
            "fldcw word ptr [{c}]",
            c = in(reg) &cw,
            options(nostack, preserves_flags, readonly)
        )
    };
}

/// 0 / 0 on the x87 stack: sets the (masked) invalid-operation flag.
#[cfg(target_arch = "x86")]
fn x87_raise() {
    // SAFETY: pushes and pops two values; every x87 register is declared clobbered.
    unsafe {
        std::arch::asm!(
            "fldz",
            "fldz",
            "fdivp",
            "fstp st(0)",
            out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
            out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
            options(nostack, preserves_flags)
        )
    };
}

/// F8-T, F8-1 on the 32-bit build: fpu_setup gives control word 0x7F with no pending exception,
/// on a thread of its own (the harness threads keep their state).
#[cfg(target_arch = "x86")]
#[test]
fn f8_1_fpu_setup_sets_single_precision_masked() {
    std::thread::spawn(|| {
        x87_set(0x027F);
        x87_raise();
        assert_ne!(x87_words().1 & 0x3F, 0, "the probe set an exception flag");
        fpu_setup();
        let (cw, sw) = x87_words();
        // the reserved bit 6 aside: 24-bit precision (00), round to nearest (00), all six masked
        assert_eq!(cw & 0x1F3F, 0x003F, "control word {cw:#06x}");
        assert_eq!(sw & 0xBF, 0, "pending exceptions cleared");
        // a thread started now does not inherit it
        std::thread::spawn(|| {
            assert_ne!(
                x87_words().0 & 0x0300,
                0,
                "a new thread keeps its default precision"
            )
        })
        .join()
        .unwrap();
        x87_set(0x027F);
    })
    .join()
    .unwrap();
}

/// F8-1: a 64-bit build changes no floating-point state.
#[cfg(target_arch = "x86_64")]
#[test]
fn f8_1_fpu_setup_is_nothing_on_64_bit() {
    let csr = || {
        let mut v = 0u32;
        // SAFETY: a store of MXCSR into a local.
        unsafe {
            std::arch::asm!("stmxcsr [{p}]", p = in(reg) &mut v, options(nostack, preserves_flags))
        };
        v
    };
    let before = csr();
    fpu_setup();
    assert_eq!(csr(), before);
}

/// A vmmate D3D8 device with these CreateDevice flags and parameters: (HRESULT, device).
fn device_with(hwnd: HWND, flags: u32, p: &mut Pp8) -> (HR, P) {
    // SAFETY: our own export.
    let d3d = unsafe { Direct3DCreate8(220) };
    assert!(!d3d.is_null());
    let mut dev: P = null_mut();
    // SAFETY: valid arguments.
    let hr = unsafe { d8_create_device(d3d, 0, 1, hwnd.0, flags, p, &mut dev) };
    // SAFETY: the reference Direct3DCreate8 returned.
    unsafe { d8_release(d3d) };
    (hr, dev)
}

/// F8-T, F8-1 through CreateDevice, with and without D3DCREATE_FPU_PRESERVE (32-bit build).
#[cfg(target_arch = "x86")]
#[test]
fn f8_1_create_device_sets_the_fpu_unless_preserved() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_1_create_device_sets_the_fpu_unless_preserved") {
        return;
    }
    let hwnd = window();
    let raw = hwnd.0 as usize;
    std::thread::spawn(move || {
        let hwnd = HWND(raw as P);
        for (flags, want) in [(0x20, 0x007F), (0x22, 0x027F)] {
            x87_set(0x027F);
            let (hr, dev) = device_with(hwnd, flags, &mut pp(hwnd));
            assert_eq!(hr, S_OK);
            assert_eq!(x87_words().0 & 0x1F3F, want & 0x1F3F, "flags {flags:#x}");
            // SAFETY: the device's only reference.
            assert_eq!(unsafe { dev_release(dev) }, 0);
        }
        x87_set(0x027F);
    })
    .join()
    .unwrap();
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-6 through CreateDevice: refused fields, a count of 0 written back as 1, the app's
/// COPY_VSYNC left as it was.
#[test]
fn f8_6_create_device_present_parameters() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_6_create_device_present_parameters") {
        return;
    }
    let hwnd = window();
    for (swap, count, interval) in [
        (0, 1, 0),
        (5, 1, 0),
        (1, 4, 0),
        (3, 2, 0),
        (4, 2, 0),
        (1, 1, 3),
    ] {
        let mut p = Pp8 {
            swap,
            count,
            interval,
            ..pp(hwnd)
        };
        let (hr, dev) = device_with(hwnd, 0x22, &mut p);
        assert_eq!(
            (hr, dev),
            (INVALIDCALL, null_mut()),
            "swap {swap} count {count} interval {interval}"
        );
    }
    let mut p = Pp8 {
        swap: 4,
        count: 0,
        ..pp(hwnd)
    };
    let (hr, dev) = device_with(hwnd, 0x22, &mut p);
    assert_eq!(hr, S_OK);
    assert_eq!(
        (p.swap, p.count),
        (4, 1),
        "COPY_VSYNC kept, count 0 became 1"
    );
    // SAFETY: the device's only reference.
    assert_eq!(unsafe { dev_release(dev) }, 0);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-8: POINTSIZE_MIN is 0.0 on a new device and after Reset; CP-1b: POINTSIZE_MAX is the
/// device's MaxPointSize (256.0 without VMMATE_D3D9_CAPS, 511.0 with it), also after Reset.
#[test]
fn f8_8_pointsize_min_starts_at_zero() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_8_pointsize_min_starts_at_zero") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    // SAFETY: valid arguments.
    unsafe {
        let mut v = 1u32;
        assert_eq!(dev_get_rs(dev, 155, &mut v), S_OK);
        assert_eq!(v, 0, "new device");
        assert_eq!(dev_set_rs(dev, 155, 2.0f32.to_bits()), S_OK);
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
        assert_eq!(dev_get_rs(dev, 155, &mut v), S_OK);
        assert_eq!(v, 0, "after Reset");
        let mut caps = [0u32; 80];
        assert_eq!(dev_caps(dev, caps.as_mut_ptr()), S_OK);
        let mut c9 = [0u32; 80];
        assert_eq!(
            c9!(d9(dev), IDirect3DDevice9_Vtbl, GetDeviceCaps, (c9.as_mut_ptr() as P => P) -> HR),
            S_OK
        );
        let max = c9[44];
        assert!(
            max == 256.0f32.to_bits() || max == 511.0f32.to_bits(),
            "{max:#x}"
        );
        let get_max = || {
            let mut m = 0u32;
            assert_eq!(dev_get_rs(dev, 166, &mut m), S_OK);
            m
        };
        assert_eq!(get_max(), max, "POINTSIZE_MAX on a new device");
        assert_eq!(dev_set_rs(dev, 166, 7.0f32.to_bits()), S_OK);
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
        assert_eq!(get_max(), max, "POINTSIZE_MAX after Reset");
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-4 per refusal and per copy path (image surfaces: the locked CPU copy).
#[test]
fn f8_4_copy_rects_refusals_and_copies() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_4_copy_rects_refusals_and_copies") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    // SAFETY: valid arguments; the surfaces are ours.
    unsafe {
        let (mut a, mut b, mut c, mut z, mut z2) =
            (null_mut(), null_mut(), null_mut(), null_mut(), null_mut());
        assert_eq!(dev_create_image(dev, 16, 16, 21, &mut a), S_OK);
        assert_eq!(dev_create_image(dev, 8, 8, 21, &mut b), S_OK);
        assert_eq!(dev_create_image(dev, 16, 16, 23, &mut c), S_OK);
        assert_eq!(dev_create_ds(dev, 16, 16, 80, 0, &mut z), S_OK);
        assert_eq!(dev_create_ds(dev, 16, 16, 80, 0, &mut z2), S_OK);
        let r = |l, t, r, b| Rect { l, t, r, b };
        let copy = |s, rects: &[Rect], d, pts: Option<&[[i32; 2]]>| {
            dev_copy_rects(
                dev,
                s,
                if rects.is_empty() {
                    std::ptr::null()
                } else {
                    rects.as_ptr()
                },
                rects.len() as u32,
                d,
                pts.map_or(std::ptr::null(), |p| p.as_ptr()),
            )
        };
        assert_eq!(copy(a, &[], a, None), INVALIDCALL, "the same surface");
        assert_eq!(copy(a, &[], c, None), INVALIDCALL, "another format");
        assert_eq!(copy(z, &[], z2, None), INVALIDCALL, "depth stencil");
        assert_eq!(
            copy(a, &[r(0, 0, 17, 1)], b, None),
            INVALIDCALL,
            "past the source"
        );
        assert_eq!(
            copy(a, &[r(8, 8, 16, 16)], b, None),
            INVALIDCALL,
            "past the destination at its own position"
        );
        assert_eq!(
            copy(a, &[r(0, 0, 4, 4)], b, Some(&[[5, 0]])),
            INVALIDCALL,
            "point past the destination"
        );
        assert_eq!(copy(a, &[r(4, 4, 0, 0)], b, None), INVALIDCALL, "inverted");
        // WP-20 step 7: the empty {4, 4, 4, 8} and the inverted {8, 0, 4, 4} at the point (8, 8)
        assert_eq!(
            copy(b, &[r(4, 4, 4, 8)], a, Some(&[[8, 8]])),
            INVALIDCALL,
            "empty"
        );
        assert_eq!(
            copy(b, &[r(8, 0, 4, 4)], a, Some(&[[8, 8]])),
            INVALIDCALL,
            "inverted at a point"
        );
        assert_eq!(
            copy(b, &[r(0, 0, 4, 0)], a, None),
            INVALIDCALL,
            "zero height"
        );
        assert_eq!(
            copy(b, &[r(0, 0, 4, 4), r(4, 4, 4, 8)], a, None),
            INVALIDCALL,
            "an empty pair beside a good one"
        );
        assert_eq!(
            copy(a, &[], b, None),
            INVALIDCALL,
            "the whole 16x16 into 8x8"
        );
        assert_eq!(copy(b, &[], a, None), S_OK, "the whole surface");
        assert_eq!(copy(a, &[r(8, 8, 16, 16)], b, Some(&[[0, 0]])), S_OK);
        assert_eq!(copy(a, &[r(0, 0, 4, 4), r(4, 4, 8, 8)], b, None), S_OK);
        // a count of 0 with an array copies nothing, even a rectangle that would be refused
        let pts = [[i32::MAX, i32::MAX]];
        assert_eq!(
            dev_copy_rects(dev, b, [r(0, 0, 99, 99)].as_ptr(), 0, a, pts.as_ptr()),
            S_OK
        );
        // NULL rectangles with a count of 0 and a point array: the whole surface to (0, 0)
        assert_eq!(
            dev_copy_rects(dev, b, std::ptr::null(), 0, a, pts.as_ptr()),
            S_OK
        );
        for s in [a, b, c, z, z2] {
            o_release(s);
        }
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-5: NULL and regions past render target 0 (overflow included) refused, unchanged.
#[test]
fn f8_5_viewport_past_the_target_is_refused() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_5_viewport_past_the_target_is_refused") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let vp = |x: u32, y: u32, w: u32, h: u32| [x, y, w, h, 0, 1.0f32.to_bits()];
    // SAFETY: valid arguments.
    unsafe {
        let mut v = vp(10, 10, 20, 20);
        assert_eq!(dev_set_viewport(dev, v.as_mut_ptr() as P), S_OK);
        assert_eq!(dev_set_viewport(dev, null_mut()), INVALIDCALL);
        for mut bad in [
            vp(1, 0, 160, 120),
            vp(0, 1, 160, 120),
            vp(0, 0, 161, 1),
            vp(0, 0, 1, 121),
            vp(u32::MAX, 0, 2, 1),
            vp(0, u32::MAX, 1, 2),
        ] {
            assert_eq!(
                dev_set_viewport(dev, bad.as_mut_ptr() as P),
                INVALIDCALL,
                "{bad:?}"
            );
        }
        let mut got = [0u32; 6];
        assert_eq!(dev_get_viewport(dev, got.as_mut_ptr() as P), S_OK);
        assert_eq!(&got[..4], &[10, 10, 20, 20], "unchanged by the refusals");
        let mut full = vp(0, 0, 160, 120);
        assert_eq!(dev_set_viewport(dev, full.as_mut_ptr() as P), S_OK);
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

fn backend_vs_bound(dev: P) -> bool {
    let mut vs9: P = null_mut();
    assert_eq!(
        c9!(d9(dev), IDirect3DDevice9_Vtbl, GetVertexShader, (&mut vs9 as *mut P as P => P) -> HR),
        S_OK
    );
    let bound = !vs9.is_null();
    if bound {
        release(vs9);
    }
    bound
}

/// Candidate vertex shader handles (bits 31 and 0 set) versus fixed-function words, direct and
/// recorded state-block save/restore, backend VS unbinding, and non-live token rejection.
#[test]
fn f8_10_shader_handles_start_above_the_fvf_range() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_10_shader_handles_start_above_the_fvf_range") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let decl = [1 << 29, 2 << 29 | 2 << 16, 0xFFFF_FFFF_u32];
    let vs_code = [
        0xFFFE_0101_u32,
        0x0000_0001,
        0xC00F_0000,
        0x90E4_0000,
        0x0000_FFFF,
    ];
    let get_vs = || -> u32 {
        let mut cur = 0x5555_5555u32;
        // SAFETY: valid device and out pointer.
        assert_eq!(unsafe { dev_get_vs(dev, &mut cur) }, S_OK);
        cur
    };
    let expect = |want: u32, bound: bool| {
        assert_eq!(get_vs(), want);
        assert_eq!(backend_vs_bound(dev), bound);
    };
    let create_vs = |func: *const u32| -> u32 {
        let mut h = 0u32;
        assert_eq!(
            // SAFETY: valid device, declaration, optional shader bytecode, and out pointer.
            unsafe { dev_create_vs(dev, decl.as_ptr(), func, &mut h, 0) },
            S_OK
        );
        h
    };
    let assert_non_live = |tok: u32| {
        let mut sz = 0u32;
        // SAFETY: valid device and out pointer.
        unsafe {
            assert_eq!(dev_get_vs_decl(dev, tok, null_mut(), &mut sz), INVALIDCALL);
            assert_eq!(dev_get_vs_func(dev, tok, null_mut(), &mut sz), INVALIDCALL);
            assert_eq!(dev_delete_vs(dev, tok), INVALIDCALL);
        }
    };
    // SAFETY: valid arguments on our device.
    unsafe {
        let saved = get_vs();
        assert_eq!(saved, 0);
        assert!(!backend_vs_bound(dev));
        let mut sb_init = 0u32;
        assert_eq!(dev_create_sb(dev, 1, &mut sb_init), S_OK);

        let h_decl = create_vs(std::ptr::null());
        let h_prog = create_vs(vs_code.as_ptr());
        assert_eq!((h_decl, h_prog), (0x8000_0001, 0x8000_0003));
        let unissued = 0x8000_0005_u32;
        for tok in [0, 1, 3, 0x14, 0x40102, unissued, u32::MAX] {
            assert_non_live(tok);
        }

        assert_eq!(dev_set_vs(dev, h_decl), S_OK);
        expect(h_decl, false);
        assert_eq!(dev_set_vs(dev, h_prog), S_OK);
        expect(h_prog, true);
        assert_eq!(dev_set_vs(dev, saved), S_OK);
        expect(0, false);
        assert_eq!(
            VsBind::decode(super::dev(dev).vs.load(Ordering::Relaxed)),
            VsBind::Fvf(0)
        );
        assert_eq!(dev_set_vs(dev, h_prog), S_OK);
        expect(h_prog, true);
        assert_eq!(dev_apply_sb(dev, sb_init), S_OK);
        expect(0, false);

        for val in [
            0,
            0x14,
            0x40102,
            3,
            0x0000_0142,
            0xffff_0802,
            unissued,
            u32::MAX,
        ] {
            for (from, bound) in [(h_decl, false), (h_prog, true)] {
                assert_eq!(dev_set_vs(dev, from), S_OK);
                expect(from, bound);
                assert_eq!(dev_set_vs(dev, val), S_OK);
                expect(val, false);
            }
        }

        for val in [0, 0x14, 0x40102, u32::MAX] {
            assert_eq!(dev_set_vs(dev, val), S_OK);
            assert_eq!(dev_capture_sb(dev, sb_init), S_OK);
            assert_eq!(dev_set_vs(dev, h_prog), S_OK);
            expect(h_prog, true);
            assert_eq!(dev_apply_sb(dev, sb_init), S_OK);
            expect(val, false);
        }
        assert_eq!(dev_delete_sb(dev, sb_init), S_OK);

        for (start, start_bound, rec, rec_bound) in [
            (h_prog, true, 0, false),
            (h_prog, true, 3, false),
            (h_prog, true, 0x14, false),
            (h_prog, true, 0x40102, false),
            (h_prog, true, u32::MAX, false),
            (h_prog, true, unissued, false),
            (0x142, false, h_prog, true),
            (h_prog, true, h_decl, false),
        ] {
            assert_eq!(dev_set_vs(dev, start), S_OK);
            expect(start, start_bound);
            assert_eq!(dev_begin_sb(dev), S_OK);
            assert_eq!(dev_set_vs(dev, rec), S_OK);
            expect(start, start_bound);
            let mut sb = 0u32;
            assert_eq!(dev_end_sb(dev, &mut sb), S_OK);
            expect(start, start_bound);
            assert_eq!(dev_apply_sb(dev, sb), S_OK);
            expect(rec, rec_bound);
            assert_eq!(dev_delete_sb(dev, sb), S_OK);
        }

        assert_eq!(dev_set_vs(dev, unissued), S_OK);
        let mut sb_fvf = 0u32;
        assert_eq!(dev_create_sb(dev, 3, &mut sb_fvf), S_OK);
        let h3 = create_vs(vs_code.as_ptr());
        assert_eq!(h3, unissued);
        assert_eq!(dev_delete_vs(dev, h3), S_OK);
        expect(unissued, false);
        let h3 = create_vs(vs_code.as_ptr());
        assert_eq!(h3, unissued);
        assert_eq!(dev_set_vs(dev, h3), S_OK);
        expect(h3, true);
        assert_eq!(dev_apply_sb(dev, sb_fvf), S_OK);
        expect(unissued, false);
        assert_eq!(dev_delete_vs(dev, h3), S_OK);
        expect(unissued, false);
        assert_eq!(dev_delete_sb(dev, sb_fvf), S_OK);

        assert_eq!(dev_set_vs(dev, h_prog), S_OK);
        expect(h_prog, true);
        assert_eq!(dev_delete_vs(dev, h_prog), S_OK);
        assert_ne!(get_vs(), h_prog);
        assert!(!backend_vs_bound(dev));
        assert_non_live(h_prog);
        assert_eq!(dev_set_vs(dev, h_prog), S_OK);
        expect(h_prog, false);

        let reused = create_vs(vs_code.as_ptr());
        assert_eq!(reused, h_prog);
        assert_eq!(dev_delete_vs(dev, reused), S_OK);
        assert_eq!(dev_delete_vs(dev, h_decl), S_OK);
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-8: the four Direct3D 8-only states start at their defaults, and a successful Reset
/// sets them to their defaults again (WP-20 step 8: each set to 7 first); ZB-3: ZBIAS out of 0 to
/// 16 is accepted and returned unchanged.
#[test]
fn f8_8_d3d8_only_states_and_zbias_answers() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_8_d3d8_only_states_and_zbias_answers") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let get = |s: u32| {
        let mut v = 0x5555_5555u32;
        // SAFETY: valid arguments.
        assert_eq!(unsafe { dev_get_rs(dev, s, &mut v) }, S_OK, "state {s}");
        v
    };
    // SAFETY: valid arguments.
    unsafe {
        assert_eq!(
            [get(10), get(30), get(40), get(164)],
            [0, 0, 0, 1.0f32.to_bits()]
        );
        for s in [10, 30, 40, 164] {
            assert_eq!(dev_set_rs(dev, s, 7), S_OK);
        }
        assert_eq!([get(10), get(30), get(40), get(164)], [7; 4], "set");
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
        assert_eq!(
            [get(10), get(30), get(40), get(164)],
            [0, 0, 0, 1.0f32.to_bits()],
            "Reset sets the defaults again"
        );
        assert_eq!(get(47), 0, "ZBIAS after creation");
        for n in [3, 16, 17, 0xFFFF_FFFF] {
            assert_eq!(dev_set_rs(dev, 47, n), S_OK);
            assert_eq!(get(47), n, "ZBIAS {n}");
        }
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Fill a 16 x 16 X8R8G8B8 image surface with a pattern, or read it back.
unsafe fn pixels16(s: P, fill: bool) -> Vec<u32> {
    let mut lr = LockedRect {
        pitch: 0,
        bits: null_mut(),
    };
    // SAFETY: a lockable 16 x 16 surface of 4-byte pixels.
    unsafe {
        assert_eq!(
            s_lock(s, &mut lr as *mut LockedRect as P, null_mut(), 0),
            S_OK
        );
        let mut v = Vec::with_capacity(256);
        for y in 0..16usize {
            let row = (lr.bits as *mut u8).add(y * lr.pitch as usize) as *mut u32;
            for x in 0..16usize {
                if fill {
                    *row.add(x) = 0xFF00_0000 | (y as u32) << 16 | (x as u32) << 8 | 0x5A;
                }
                v.push(*row.add(x) & 0x00FF_FFFF);
            }
        }
        assert_eq!(s_unlock(s), S_OK);
        v
    }
}

/// F8-T, F8-4 per GPU copy path, with the copied pixels checked: UpdateSurface (image to render
/// target), StretchRect (render target to render target, a sub-rectangle at a point),
/// GetRenderTargetData (a whole render target into an image), and an empty rectangle between GPU
/// surfaces (refused before any copy).
#[test]
fn f8_4_copy_rects_gpu_paths_copy_the_pixels() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_4_copy_rects_gpu_paths_copy_the_pixels") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let r = |l, t, r, b| Rect { l, t, r, b };
    // SAFETY: valid arguments; the surfaces are ours.
    unsafe {
        let (mut a, mut b, mut c, mut rt1, mut rt2) =
            (null_mut(), null_mut(), null_mut(), null_mut(), null_mut());
        for s in [&mut a, &mut b, &mut c] {
            assert_eq!(dev_create_image(dev, 16, 16, 22, s), S_OK);
        }
        assert_eq!(dev_create_rt(dev, 16, 16, 22, 0, 0, &mut rt1), S_OK);
        assert_eq!(dev_create_rt(dev, 16, 16, 22, 0, 0, &mut rt2), S_OK);
        let src = pixels16(a, true);
        // UpdateSurface: the whole image into rt1
        assert_eq!(
            dev_copy_rects(dev, a, std::ptr::null(), 0, rt1, std::ptr::null()),
            S_OK
        );
        // GetRenderTargetData: the whole rt1 into b
        assert_eq!(
            dev_copy_rects(dev, rt1, std::ptr::null(), 0, b, std::ptr::null()),
            S_OK
        );
        assert_eq!(
            pixels16(b, false),
            src,
            "UpdateSurface then GetRenderTargetData"
        );
        // StretchRect: rt1's (4, 4, 12, 12) to rt2 at (0, 0); an empty pair beside it is refused
        let rects = [r(4, 4, 12, 12), r(4, 4, 4, 8)];
        let pts = [[0, 0], [8, 8]];
        assert_eq!(
            dev_copy_rects(dev, rt1, rects.as_ptr(), 2, rt2, pts.as_ptr()),
            INVALIDCALL,
            "an empty pair"
        );
        assert_eq!(
            dev_copy_rects(dev, rt1, rects.as_ptr(), 1, rt2, pts.as_ptr()),
            S_OK
        );
        assert_eq!(
            dev_copy_rects(dev, rt2, std::ptr::null(), 0, c, std::ptr::null()),
            S_OK
        );
        let got = pixels16(c, false);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    got[y * 16 + x],
                    src[(y + 4) * 16 + x + 4],
                    "StretchRect pixel ({x}, {y})"
                );
            }
        }
        for s in [a, b, c, rt1, rt2] {
            o_release(s);
        }
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-4: copy_locked itself copies nothing for an empty rectangle, also at the surface's right and
/// bottom edges and for a block-compressed format (a 0 width or height must not round up to a block).
#[test]
fn f8_4_copy_locked_empty_rectangles_touch_nothing() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_4_copy_locked_empty_rectangles_touch_nothing") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let r = |l, t, r, b| Rect { l, t, r, b };
    // SAFETY: valid arguments; the surfaces are ours.
    unsafe {
        let (mut a, mut b) = (null_mut(), null_mut());
        assert_eq!(dev_create_image(dev, 16, 16, 22, &mut a), S_OK);
        assert_eq!(dev_create_image(dev, 16, 16, 22, &mut b), S_OK);
        let before = pixels16(b, false);
        pixels16(a, true);
        for e in [
            r(16, 0, 16, 16),
            r(0, 16, 16, 16),
            r(16, 16, 16, 16),
            r(4, 4, 4, 8),
            r(8, 8, 4, 4),
        ] {
            assert_eq!(copy_locked(a, &e, b, &e, 22), S_OK);
        }
        assert_eq!(pixels16(b, false), before, "nothing copied");
        let (mut d1, mut d2) = (null_mut(), null_mut());
        let dxt1 = 0x3154_5844;
        if dev_create_image(dev, 16, 16, dxt1, &mut d1) >= 0
            && dev_create_image(dev, 16, 16, dxt1, &mut d2) >= 0
        {
            for e in [r(16, 0, 16, 16), r(0, 16, 16, 16)] {
                assert_eq!(copy_locked(d1, &e, d2, &e, dxt1), S_OK);
            }
        }
        for s in [a, b, d1, d2] {
            if !s.is_null() {
                o_release(s);
            }
        }
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// copy_locked returns before touching either surface for an empty rectangle (any format, any
/// edge), ATI1N and ATI2N included. The surfaces are NULL: any lock would fault.
#[test]
fn f8_4_copy_locked_returns_before_locking() {
    let r = |l, t, r, b| Rect { l, t, r, b };
    let (ati1, ati2, dxt1) = (fmt::d3dfmt::ATI1, fmt::d3dfmt::ATI2, 0x3154_5844);
    // SAFETY: neither path reaches a surface.
    unsafe {
        for f in [22, dxt1, ati1, ati2] {
            for e in [
                r(16, 0, 16, 16),
                r(0, 16, 16, 16),
                r(16, 16, 16, 16),
                r(4, 4, 4, 8),
                r(8, 8, 4, 4),
            ] {
                assert_eq!(
                    copy_locked(null_mut(), &e, null_mut(), &e, f),
                    S_OK,
                    "format {f:#x}"
                );
            }
        }
    }
}

fn dev_count(dev: P) -> u32 {
    // SAFETY: a live device.
    unsafe {
        dev_addref(dev);
        dev_release(dev)
    }
}

/// F8-T, F8-2, objects made by Create*: their own count, a device reference each, freed at 0.
#[test]
fn f8_2_created_objects_are_freed_at_zero() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_created_objects_are_freed_at_zero") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    assert_eq!(dev_count(dev), 1);
    // SAFETY: valid arguments; the objects are ours.
    unsafe {
        let (mut t, mut s) = (null_mut(), null_mut());
        assert_eq!(dev_create_texture(dev, 16, 16, 1, 0, 21, 1, &mut t), S_OK);
        assert_eq!(dev_create_image(dev, 16, 16, 21, &mut s), S_OK);
        assert_eq!((dev_count(dev), live()), (3, base + 2));
        for o in [t, s] {
            assert_eq!(o_addref(o), 2);
            assert_eq!(o_release(o), 1);
            assert_eq!(o_release(o), 0);
        }
        assert_eq!((dev_count(dev), live()), (1, base));
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-2, a texture's level surface: the texture's count, alive as long as the texture.
#[test]
fn f8_2_texture_levels_share_the_texture_count() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_texture_levels_share_the_texture_count") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    // SAFETY: valid arguments; the objects are ours.
    unsafe {
        let (mut t, mut s) = (null_mut(), null_mut());
        assert_eq!(dev_create_texture(dev, 16, 16, 3, 0, 21, 1, &mut t), S_OK);
        assert_eq!(tex_surface(t, 1, &mut s), S_OK);
        assert_eq!(
            o_addref(t),
            3,
            "GetSurfaceLevel added to the texture's count"
        );
        assert_eq!(o_release(t), 2);
        assert_eq!(o_addref(s), 3, "the level's AddRef is the texture's");
        assert_eq!(o_release(s), 2);
        assert_eq!(live(), base + 2);
        assert_eq!(o_release(t), 1, "the level still holds the texture");
        let mut d = [0u32; 8];
        assert_eq!(s_desc(s, d.as_mut_ptr()), S_OK);
        assert_eq!((d[6], d[7]), (8, 8));
        assert_eq!(o_release(s), 0);
        assert_eq!(
            (live(), dev_count(dev)),
            (base, 1),
            "both freed with the last Release"
        );
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-2, the device's own surfaces: their own count, a device reference while above 0, a
/// Release at 0 returns 0 and frees nothing, freed by Reset and with the device.
#[test]
fn f8_2_device_surfaces_keep_their_own_count() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_device_surfaces_keep_their_own_count") {
        return;
    }
    let hwnd = window();
    let base = live();
    let ds_pp = || Pp8 {
        auto_ds: 1,
        ds_format: 80, // D16
        ..pp(hwnd)
    };
    let (hr, dev) = device_with(hwnd, 0x22, &mut ds_pp());
    assert_eq!(hr, S_OK);
    // SAFETY: valid arguments; the surfaces are the device's.
    unsafe {
        let (mut bb, mut rt, mut ds) = (null_mut(), null_mut(), null_mut());
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut bb), S_OK);
        assert_eq!(dev_count(dev), 2, "a held back buffer holds the device");
        assert_eq!(dev_get_rt(dev, &mut rt), S_OK);
        assert_eq!(rt, bb, "render target 0 is the back buffer's wrapper");
        assert_eq!(o_release(rt), 1);
        assert_eq!(dev_get_ds(dev, &mut ds), S_OK);
        assert_eq!(dev_count(dev), 3);
        for s in [bb, ds] {
            assert_eq!(o_addref(s), 2);
            assert_eq!(o_release(s), 1);
            assert_eq!(o_release(s), 0);
            assert_eq!(o_release(s), 0, "a Release at 0 changes nothing");
        }
        assert_eq!(dev_count(dev), 1);
        assert_eq!(live(), base + 2, "not freed at 0");
        let mut again = null_mut();
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut again), S_OK);
        assert_eq!(again, bb, "taken again");
        assert_eq!(o_release(again), 0);
        assert_eq!(dev_reset(dev, &mut ds_pp()), S_OK);
        assert_eq!(live(), base, "freed by Reset");
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut bb), S_OK);
        assert_eq!(o_release(bb), 0);
        assert_eq!(dev_release(dev), 0);
    }
    assert_eq!(live(), base, "freed with the device");
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-2, an additional swap chain's back buffer: its own count, the device's count up by one
/// while held, the swap chain kept alive without a counted reference.
#[test]
fn f8_2_swap_chain_back_buffer_counts() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_swap_chain_back_buffer_counts") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    let sc = swap_chain(dev, hwnd);
    assert_eq!(dev_count(dev), 2);
    let bb = back_buffer(sc);
    assert_eq!(dev_count(dev), 3, "the back buffer holds the device");
    // SAFETY: the app's references.
    unsafe {
        assert_eq!(
            o_addref(sc),
            2,
            "the back buffer adds nothing to the swap chain's count"
        );
        assert_eq!(o_release(sc), 1);
        assert_eq!(
            o_release(sc),
            0,
            "the swap chain's last Release while the back buffer is held"
        );
        assert_eq!(
            dev_count(dev),
            2,
            "F8-2 item 4: the device's count falls by one"
        );
        assert_eq!(live(), base + 2);
        assert_eq!(o_release(bb), 0);
        assert_eq!(
            (live(), dev_count(dev)),
            (base, 1),
            "the back buffer's last Release freed both"
        );
        assert_eq!(dev_release(dev), 0);
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// ZB-T2 (Mac GPU pass; WARP draws no z-bias): with D16 and D24S8 at z0 0.25, 0.5 and 0.75, a
/// coplanar decal drawn first with ZBIAS 1 survives the base drawn with ZBIAS 0 under LESSEQUAL;
/// with both at 0 the base wins; decal 15 and base 16, the base; and the bisection of WP-25 gives,
/// for n = 1, 2, 4, 8 and 16, an offset within one depth step of n * 2^-15.
#[test]
fn zb_t2_zbias_moves_coplanar_polygons() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("zb_t2_zbias_moves_coplanar_polygons") {
        return;
    }
    let hwnd = window();
    let (red, green) = (0x00FF_0000_u32, 0x0000_FF00_u32);
    for (ds, step) in [(80u32, 2f32.powi(-16)), (75, 2f32.powi(-24))] {
        let mut p = Pp8 {
            width: 16,
            height: 16,
            auto_ds: 1,
            ds_format: ds,
            ..pp(hwnd)
        };
        let (hr, dev) = device_with(hwnd, 0x22, &mut p);
        if hr < 0 {
            eprintln!("zb_t2: depth format {ds} refused ({hr:#x}), skipped");
            continue;
        }
        // SAFETY: valid arguments on our device; the surfaces are ours.
        unsafe {
            let (mut bb, mut img) = (null_mut(), null_mut());
            assert_eq!(dev_back_buffer(dev, 0, 0, &mut bb), S_OK);
            assert_eq!(dev_create_image(dev, 16, 16, 22, &mut img), S_OK);
            for (s, v) in [(137, 0), (22, 1), (7, 1), (14, 1)] {
                assert_eq!(dev_set_rs(dev, s, v), S_OK); // lighting off, no culling, z on, z-writes on
            }
            assert_eq!(dev_set_vs(dev, 0x44), S_OK); // XYZRHW | DIFFUSE
            let quad = |z: f32, colour: u32, zbias: u32| {
                assert_eq!(dev_set_rs(dev, 47, zbias), S_OK);
                let mut v = [0u32; 20];
                for (i, (x, y)) in [(-0.5f32, -0.5f32), (15.5, -0.5), (-0.5, 15.5), (15.5, 15.5)]
                    .into_iter()
                    .enumerate()
                {
                    v[i * 5..i * 5 + 5].copy_from_slice(&[
                        x.to_bits(),
                        y.to_bits(),
                        z.to_bits(),
                        1.0f32.to_bits(),
                        colour,
                    ]);
                }
                assert_eq!(dev_draw_up(dev, 5, 2, v.as_ptr() as P, 20), S_OK);
            };
            let centre = |zfunc: u32, first: (f32, u32, u32), second: (f32, u32, u32)| -> u32 {
                assert_eq!(dev_clear(dev, 0, null_mut(), 3, 0, 1.0, 0), S_OK);
                assert_eq!(dev_set_rs(dev, 23, zfunc), S_OK);
                assert_eq!(dev_begin_scene(dev), S_OK);
                quad(first.0, first.1, first.2);
                quad(second.0, second.1, second.2);
                assert_eq!(dev_end_scene(dev), S_OK);
                assert_eq!(
                    dev_copy_rects(dev, bb, std::ptr::null(), 0, img, std::ptr::null()),
                    S_OK
                );
                pixels16(img, false)[8 * 16 + 8]
            };
            let (less, lessequal) = (2, 4);
            for z0 in [0.25f32, 0.5, 0.75] {
                assert_eq!(
                    centre(lessequal, (z0, green, 1), (z0, red, 0)),
                    green,
                    "ds {ds} z0 {z0}: decal with ZBIAS 1"
                );
                assert_eq!(
                    centre(lessequal, (z0, green, 0), (z0, red, 0)),
                    red,
                    "ds {ds} z0 {z0}: both 0"
                );
                assert_eq!(
                    centre(lessequal, (z0, green, 15), (z0, red, 16)),
                    red,
                    "ds {ds} z0 {z0}: 15 under 16"
                );
                for n in [1u32, 2, 4, 8, 16] {
                    let (mut lo, mut hi) = (0f32, 0.01f32);
                    for _ in 0..24 {
                        let d = (lo + hi) / 2.0;
                        if centre(less, (z0, red, 0), (z0 + d, green, n)) == green {
                            lo = d;
                        } else {
                            hi = d;
                        }
                    }
                    let want = n as f32 * 2f32.powi(-15);
                    assert!(
                        (lo - want).abs() <= step + 1e-7,
                        "ds {ds} z0 {z0} n {n}: offset {lo}, want {want}"
                    );
                }
            }
            assert_eq!(dev_set_rs(dev, 47, 0), S_OK);
            o_release(img);
            o_release(bb);
            assert_eq!(dev_release(dev), 0);
        }
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-3 through level_lock with a stand-in lock: (HRESULT, Pitch, pBits, the rectangle the lock
/// got: None for NULL). The D3DLOCKED_RECT starts at Pitch 0x55555555, pBits 0x66666666; the
/// stand-in lock answers `pitch` and pBits 0x100000.
fn level_case(
    rect: Option<[i32; 4]>,
    desc: Option<[u32; 8]>,
    pitch: i32,
    lock_hr: HR,
) -> (HR, i32, isize, Option<[i32; 4]>) {
    let mut lr = LockedRect {
        pitch: 0x5555_5555,
        bits: 0x6666_6666_usize as P,
    };
    let lrp = &mut lr as *mut LockedRect;
    let rp = rect
        .as_ref()
        .map_or(null_mut(), |r| r as *const [i32; 4] as P);
    let got = std::cell::Cell::new(None);
    // SAFETY: lrp and rp point at the locals above.
    let hr = unsafe {
        level_lock(lrp as P, rp, desc, |r| {
            got.set((!r.is_null()).then(|| *(r as *const [i32; 4])));
            if lock_hr >= 0 {
                (*lrp).pitch = pitch;
                (*lrp).bits = 0x10_0000_usize as P;
            } else {
                // Direct3D 9 clears the result of a failed lock
                (*lrp).pitch = 0;
                (*lrp).bits = null_mut();
            }
            lock_hr
        })
    };
    (hr, lr.pitch, lr.bits as isize - 0x10_0000, got.get())
}

/// F8-T, F8-3 on a 2D texture level: no rectangle refused; irregular ones lock the whole level
/// with the pointer moved by WP-20 step 6's offsets; a second lock leaves the result as it was.
#[test]
fn f8_3_texture_level_locks_take_any_rectangle() {
    let desc = |f: u32| Some([f, 3, 0, 1, 0, 0, 64, 64]);
    let argb = desc(21);
    assert_eq!(level_case(None, argb, 256, S_OK), (S_OK, 256, 0, None));
    let inside = Some([8, 8, 16, 16]);
    assert_eq!(
        level_case(inside, argb, 256, S_OK),
        (S_OK, 256, 0, inside),
        "handed on"
    );
    for (r, off) in [
        ([60, 60, 70, 70], 15600),
        ([70, 70, 80, 80], 18200),
        ([10, 10, 5, 5], 2600),
        ([8, 8, 8, 8], 2080),
        ([0, 0, 0, 0], 0),
        ([-1, 0, 4, 4], -4),
        ([-4, 0, 4, 4], -16),
    ] {
        assert_eq!(
            level_case(Some(r), argb, 256, S_OK),
            (S_OK, 256, off, None),
            "{r:?}"
        );
    }
    // DXT1 (table L-1): off the grid locks the whole level, LK-2's block offset
    let dxt1 = desc(0x3154_5844);
    assert_eq!(
        level_case(Some([4, 4, 12, 12]), dxt1, 128, S_OK),
        (S_OK, 128, 0, Some([4, 4, 12, 12]))
    );
    for (r, off) in [
        ([1, 1, 8, 8], 0),
        ([0, 0, 6, 6], 0),
        ([60, 60, 70, 70], 2040),
        ([-4, 0, 4, 4], -8),
    ] {
        assert_eq!(
            level_case(Some(r), dxt1, 128, S_OK),
            (S_OK, 128, off, None),
            "DXT1 {r:?}"
        );
    }
    // ATI1N (AT-2): per-texel offsets, no grid
    let ati1 = desc(fmt::d3dfmt::ATI1);
    assert_eq!(
        level_case(Some([1, 1, 3, 3]), ati1, 64, S_OK).3,
        Some([1, 1, 3, 3])
    );
    assert_eq!(
        level_case(Some([60, 60, 70, 70]), ati1, 64, S_OK),
        (S_OK, 64, 60 * 64 + 60, None)
    );
    // a second lock (Direct3D 9 refuses it): the result as it was, on both paths
    let kept = (INVALIDCALL, 0x5555_5555, 0x6666_6666 - 0x10_0000, None);
    assert_eq!(level_case(None, argb, 256, INVALIDCALL), kept);
    assert_eq!(
        level_case(Some([60, 60, 70, 70]), argb, 256, INVALIDCALL),
        kept
    );
    assert_eq!(level_case(inside, argb, 256, INVALIDCALL).1, 0x5555_5555);
    // OWN: an unknown format or an unreadable description leaves the rectangle to Direct3D 9
    let odd = Some([60, 60, 70, 70]);
    assert_eq!(level_case(odd, desc(0xDEAD), 256, S_OK).3, odd);
    assert_eq!(level_case(odd, None, 256, S_OK).3, odd);
}

/// F8-7: D3DERR_NOTAVAILABLE is 0x8876086A (MAKE_D3DHRESULT 2154), D3DERR_DEVICELOST 0x88760868.
#[test]
fn f8_7_check_device_type_answers_notavailable() {
    assert_eq!(NOTAVAILABLE as u32, 0x8876_086a);
    assert_eq!(NOTAVAILABLE, crate::d3d9::core::D3DERR_NOTAVAILABLE);
    assert_eq!(DEVICELOST as u32, 0x8876_0868);
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_7_check_device_type_answers_notavailable") {
        return;
    }
    // SAFETY: our own export.
    let d3d = unsafe { Direct3DCreate8(220) };
    assert_eq!(
        obj_vtbl(d3d),
        &D3D8_VT as *const _ as *const c_void,
        "vmmate's D3D8"
    );
    // SAFETY: a live IDirect3D8; X8R8G8B8 display, R5G6B5 back buffer.
    unsafe {
        assert_eq!(d8_check_type(d3d, 0, 1, 22, 23, 1), NOTAVAILABLE);
        assert_eq!(d8_check_type(d3d, 0, 1, 0, 22, 1), NOTAVAILABLE);
        d8_release(d3d);
    }
}

/// F8-T, F8-1 at Reset (32-bit build): without D3DCREATE_FPU_PRESERVE the word is 0x7F after
/// Reset, and 0x27F stays after SetRenderState, Clear and Present; with the flag it stays 0x27F.
#[cfg(target_arch = "x86")]
#[test]
fn f8_1_reset_loads_the_control_word_unless_preserved() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_1_reset_loads_the_control_word_unless_preserved") {
        return;
    }
    let hwnd = window();
    let raw = hwnd.0 as usize;
    std::thread::spawn(move || {
        let hwnd = HWND(raw as P);
        for (flags, want) in [(0x20, 0x007F), (0x22, 0x027F)] {
            let (hr, dev) = device_with(hwnd, flags, &mut pp(hwnd));
            assert_eq!(hr, S_OK);
            let word = || x87_words().0 & 0x1F3F;
            // SAFETY: a live device, valid arguments.
            unsafe {
                x87_set(0x027F);
                assert_eq!(dev_set_rs(dev, 7, 1), S_OK);
                assert_eq!(dev_clear(dev, 0, null_mut(), 1, 0, 1.0, 0), S_OK);
                assert_eq!(
                    dev_present(dev, null_mut(), null_mut(), null_mut(), null_mut()),
                    S_OK
                );
                // the word is compared under the same mask as `word` (bit 6 and the top bits are
                // not part of F8-1's answer)
                assert_eq!(
                    word(),
                    0x027F & 0x1F3F,
                    "no other call loads it, flags {flags:#x}"
                );
                assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
                assert_eq!(word(), want & 0x1F3F, "after Reset, flags {flags:#x}");
                x87_set(0x027F);
                assert_eq!(dev_release(dev), 0);
                assert_eq!(word(), 0x027F & 0x1F3F, "the device's release");
            }
        }
        x87_set(0x027F);
    })
    .join()
    .unwrap();
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-2 items 3 and 4: Reset while the application holds a back buffer (the device's, or an
/// additional swap chain's) gives D3DERR_DEVICELOST, frees nothing and adds no device reference;
/// once released, Reset succeeds and a new back buffer starts at 1.
#[test]
fn f8_2_reset_while_a_back_buffer_is_held() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_reset_while_a_back_buffer_is_held") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    // SAFETY: valid arguments; the surfaces are the device's.
    unsafe {
        let mut bb = null_mut();
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut bb), S_OK);
        assert_eq!((dev_count(dev), live()), (2, base + 1));
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), DEVICELOST);
        assert_eq!(
            (dev_count(dev), live()),
            (2, base + 1),
            "nothing freed, no reference added"
        );
        let mut again = null_mut();
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut again), S_OK);
        assert_eq!(again, bb, "the same back buffer");
        assert_eq!(o_release(again), 1);
        assert_eq!(o_release(bb), 0);
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
        assert_eq!(dev_back_buffer(dev, 0, 0, &mut bb), S_OK);
        assert_eq!(o_addref(bb), 2, "a new back buffer at 1");
        assert_eq!(o_release(bb), 1);
        assert_eq!(o_release(bb), 0);
        // an additional swap chain's back buffer, held past the swap chain's own release
        let sc = swap_chain(dev, hwnd);
        let sbb = back_buffer(sc);
        assert_eq!(dev_count(dev), 3);
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), DEVICELOST);
        assert_eq!(o_release(sc), 0);
        assert_eq!(dev_count(dev), 2);
        assert_eq!(
            dev_reset(dev, &mut pp(hwnd)),
            DEVICELOST,
            "the swap chain's back buffer"
        );
        let mut desc = [0u32; 8];
        assert_eq!(s_desc(sbb, desc.as_mut_ptr()), S_OK);
        assert_eq!(o_release(sbb), 0);
        assert_eq!(dev_count(dev), 1);
        assert_eq!(dev_reset(dev, &mut pp(hwnd)), S_OK);
        assert_eq!(
            dev_release(dev),
            0,
            "OWN: the failed Resets left no reference"
        );
    }
    assert_eq!(live(), base);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// F8-T, F8-2 item 5: the device's last Release while the application holds a texture returns
/// the texture's reference and frees nothing; GetDevice gives the same device back.
#[test]
fn f8_2_device_lives_while_an_object_holds_it() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_2_device_lives_while_an_object_holds_it") {
        return;
    }
    let hwnd = window();
    let base = live();
    let dev = device(hwnd);
    // SAFETY: valid arguments; the objects are ours.
    unsafe {
        let mut t = null_mut();
        assert_eq!(dev_create_texture(dev, 16, 16, 1, 0, 21, 1, &mut t), S_OK);
        assert_eq!(dev_release(dev), 1, "the texture's reference");
        let mut d = null_mut();
        assert_eq!(o_get_device(t, &mut d), S_OK);
        assert_eq!(d, dev, "the same device");
        assert_eq!(dev_release(d), 1);
        assert_eq!(o_release(t), 0, "the texture's last Release frees both");
    }
    assert_eq!(live(), base);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Fill a 16 x 16 block-format image surface's memory (4 rows of 4 blocks of `bb` bytes, in the
/// block layout, whatever pitch the lock reports) with each block's index, or read it back.
unsafe fn blocks16(s: P, bb: usize, fill: bool) -> Vec<u8> {
    let mut lr = LockedRect {
        pitch: 0,
        bits: null_mut(),
    };
    // SAFETY: a lockable 16 x 16 block-format surface: 4 x 4 blocks, rows 4 * bb bytes apart.
    unsafe {
        assert_eq!(
            s_lock(s, &mut lr as *mut LockedRect as P, null_mut(), 0),
            S_OK
        );
        let m = std::slice::from_raw_parts_mut(lr.bits as *mut u8, 16 * bb);
        if fill {
            for (i, b) in m.iter_mut().enumerate() {
                *b = (i / bb) as u8 + 1;
            }
        }
        let v = m.iter().step_by(bb).copied().collect();
        assert_eq!(s_unlock(s), S_OK);
        v
    }
}

/// F8-T, F8-4a per refusal and the CPU copy by blocks, with WP-20 step 11's rectangles (run 21):
/// DXT1 and DXT5 image surfaces, and ATI1N and ATI2N where VMMATE_D3D9_CAPS=1 offers them (else
/// they are not created and that part is skipped).
#[test]
fn f8_4a_block_formats_copy_whole_blocks() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("f8_4a_block_formats_copy_whole_blocks") {
        return;
    }
    let hwnd = window();
    let dev = device(hwnd);
    let r = |l, t, r, b| Rect { l, t, r, b };
    for (f, bb) in [
        (0x3154_5844, 8),
        (fmt::d3dfmt::DXT5, 16),
        (fmt::d3dfmt::ATI1, 8),
        (fmt::d3dfmt::ATI2, 16),
    ] {
        // SAFETY: valid arguments; the surfaces are ours.
        unsafe {
            let (mut a, mut b) = (null_mut(), null_mut());
            if dev_create_image(dev, 16, 16, f, &mut a) < 0 {
                assert!(
                    matches!(f, fmt::d3dfmt::ATI1 | fmt::d3dfmt::ATI2),
                    "{f:#x} image surfaces exist"
                );
                continue;
            }
            assert_eq!(dev_create_image(dev, 16, 16, f, &mut b), S_OK);
            let src = blocks16(a, bb, true);
            let zero = blocks16(b, bb, false);
            let copy = |rc: Rect, at: [i32; 2]| dev_copy_rects(dev, a, &rc, 1, b, &at);
            for (rc, at, why) in [
                (r(1, 0, 8, 8), [0, 0], "left off the grid"),
                (r(0, 2, 8, 8), [0, 0], "top off the grid"),
                (r(0, 0, 8, 8), [2, 0], "point off the grid"),
                (r(0, 0, 6, 8), [0, 0], "right off the grid"),
                (r(0, 0, 8, 7), [8, 8], "bottom off the grid"),
                (r(2, 2, 6, 6), [8, 8], "step 11: {2, 2, 6, 6} to (8, 8)"),
                (r(4, 4, 8, 8), [6, 6], "step 11: {4, 4, 8, 8} to (6, 6)"),
                (r(4, 4, 7, 7), [8, 8], "step 11: {4, 4, 7, 7} to (8, 8)"),
            ] {
                assert_eq!(copy(rc, at), INVALIDCALL, "{f:#x}: {why}");
            }
            assert_eq!(
                blocks16(b, bb, false),
                zero,
                "{f:#x}: the refusals copied nothing"
            );
            // blocks (1, 1)..(2, 2) to (0, 2)..(1, 3)
            assert_eq!(copy(r(4, 4, 12, 12), [0, 8]), S_OK, "{f:#x}");
            let got = blocks16(b, bb, false);
            for (i, &v) in got.iter().enumerate() {
                let (x, y) = (i % 4, i / 4);
                let want = if x < 2 && y >= 2 {
                    src[(y - 1) * 4 + x + 1]
                } else {
                    zero[i]
                };
                assert_eq!(v, want, "{f:#x}: block ({x}, {y})");
            }
            // WP-20 step 11's copies: block (1, 1) to (2, 2), block (3, 3) to (0, 0), and the two
            // blocks of {0, 0, 8, 4} to (1, 2) and (2, 2)
            let block = |v: &[u8], x: usize, y: usize| v[y * 4 + x];
            assert_eq!(copy(r(4, 4, 8, 8), [8, 8]), S_OK, "{f:#x}");
            assert_eq!(block(&blocks16(b, bb, false), 2, 2), block(&src, 1, 1));
            assert_eq!(copy(r(12, 12, 16, 16), [0, 0]), S_OK, "{f:#x}");
            assert_eq!(block(&blocks16(b, bb, false), 0, 0), block(&src, 3, 3));
            assert_eq!(copy(r(0, 0, 8, 4), [4, 8]), S_OK, "{f:#x}");
            let got = blocks16(b, bb, false);
            assert_eq!(
                (block(&got, 1, 2), block(&got, 2, 2), block(&got, 3, 2)),
                (block(&src, 0, 0), block(&src, 1, 0), zero[2 * 4 + 3])
            );
            o_release(a);
            o_release(b);
        }
    }
    // SAFETY: the device's only reference.
    assert_eq!(unsafe { dev_release(dev) }, 0);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}
