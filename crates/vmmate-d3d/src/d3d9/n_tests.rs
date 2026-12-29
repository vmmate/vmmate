//! Section N through COM (docs/specs/d3d9-tables-n.md): the tests of NX-T, NQ-T, NP-T3 to NP-T5,
//! NS-T, NL-T, NF-T8, NF-T9, NR-T, NC-T and NM-T that need a device. Windows target, run under Wine; a device
//! needs the GPU executor, so these skip without one (com::executor_or_skip) and run on the
//! Mac under the gpu-tests lock. The watch and the device states without a device are in
//! fullscreen9_focus_tests.rs; NP-T1 and NP-T2 are in vmmate-d3d9's resource.rs.

use super::*;
use std::cell::Cell;
use std::ptr::{null, null_mut};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, GUITHREADINFO, GWLP_WNDPROC,
    GetClientRect, GetCursor, GetGUIThreadInfo, IsIconic, RegisterClassW, SW_MINIMIZE, SW_RESTORE,
    SendMessageW, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATEAPP,
    WM_APP, WNDCLASSW, WNDPROC,
};

const HAL: D3DDEVTYPE = D3DDEVTYPE(1);
const X8R8G8B8: D3DFORMAT = D3DFORMAT(22);
const A8R8G8B8: D3DFORMAT = D3DFORMAT(21);
const D24S8: D3DFORMAT = D3DFORMAT(75);
const DEFAULT: D3DPOOL = D3DPOOL(0);
const MANAGED: D3DPOOL = D3DPOOL(1);
const SYSMEM: D3DPOOL = D3DPOOL(2);
const SCRATCH: D3DPOOL = D3DPOOL(3);
const OK: i32 = 0;
const INVALID: i32 = D3DERR_INVALIDCALL.0;
const LOST: i32 = D3DERR_DEVICELOST_HR.0;
const NOT_RESET: i32 = D3DERR_DEVICENOTRESET_HR.0;
const OCCLUDED: i32 = S_PRESENT_OCCLUDED_HR.0;
const NOTFOUND: i32 = 0x8876_0866_u32 as i32;
/// IID_IDirect3DDevice9On12 (Microsoft's d3d9on12.h, as the `windows` crate declares it).
const IID_DEVICE9ON12: GUID = GUID::from_u128(0xe7fda234_b589_4049_940d_8878977531c8);

thread_local! {
    /// NR-T9's device window and focus window: the first message the device window receives
    /// sends WM_ACTIVATEAPP FALSE to the focus window, once ((0, 0): not armed).
    static TRIGGER: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// How many WM_APP + 1 messages the windows' own procedure received, and NF-T8's
    /// application procedure on top of it.
    static USER: Cell<u32> = const { Cell::new(0) };
    static SUB_USER: Cell<u32> = const { Cell::new(0) };
    /// The procedure value NF-T8's procedure passes on to.
    static SUB_NEXT: Cell<isize> = const { Cell::new(0) };
    /// How many WM_STYLECHANGED and WM_WINDOWPOSCHANGED messages the windows' own procedure
    /// received (NF-T9).
    static RESTYLED: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
    /// How many WM_ACTIVATEAPP FALSE messages the windows' own procedure received (NR-T9).
    static DEACTIVATED: Cell<u32> = const { Cell::new(0) };
    /// TRIGGER fires on the device window's first WM_STYLECHANGING only (NF-T10).
    static ON_STYLECHANGING: Cell<bool> = const { Cell::new(false) };
    /// How many WM_ACTIVATEAPP TRUE messages the windows' own procedure received (NL-T11).
    static ACTIVATED: Cell<u32> = const { Cell::new(0) };
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_APP + 1 {
        USER.with(|c| c.set(c.get() + 1));
    }
    // WM_STYLECHANGED, WM_WINDOWPOSCHANGED
    if m == 0x007D || m == 0x0047 {
        RESTYLED.with(|c| {
            let (style, pos) = c.get();
            c.set((style + (m == 0x007D) as u32, pos + (m == 0x0047) as u32));
        });
    }
    if m == WM_ACTIVATEAPP && w.0 == 0 {
        DEACTIVATED.with(|c| c.set(c.get() + 1));
    }
    if m == WM_ACTIVATEAPP && w.0 != 0 {
        ACTIVATED.with(|c| c.set(c.get() + 1));
    }
    let (device, focus) = TRIGGER.with(Cell::get);
    // WM_STYLECHANGING
    if device != 0 && device == h.0 as usize && (m == 0x007C || !ON_STYLECHANGING.with(Cell::get)) {
        TRIGGER.with(|t| t.set((0, 0)));
        activate_app(HWND(focus as *mut c_void), false);
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// NF-T8's procedure of the application's own.
unsafe extern "system" fn sub_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_APP + 1 {
        SUB_USER.with(|c| c.set(c.get() + 1));
    }
    // SAFETY: the procedure value this one replaced.
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(SUB_NEXT.with(Cell::get)),
            h,
            m,
            w,
            l,
        )
    }
}

/// GWLP_WNDPROC of a Unicode window; with `Some`, set to that value first, and the value from
/// before is returned.
fn wndproc_value(h: HWND, set: Option<isize>) -> isize {
    #[cfg(target_pointer_width = "64")]
    // SAFETY: plain calls on our window with a window procedure.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};
        match set {
            Some(p) => SetWindowLongPtrW(h, GWLP_WNDPROC, p),
            None => GetWindowLongPtrW(h, GWLP_WNDPROC),
        }
    }
    #[cfg(target_pointer_width = "32")]
    // SAFETY: plain calls on our window with a window procedure.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW};
        match set {
            Some(p) => SetWindowLongW(h, GWLP_WNDPROC, p as i32) as isize,
            None => GetWindowLongW(h, GWLP_WNDPROC) as isize,
        }
    }
}

/// This thread's active window.
fn active_window() -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain call with a sized structure.
    unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut info) }.unwrap();
    info.hwndActive
}

/// A visible top-level window of 320 x 240.
fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_d3d9_section_n"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_d3d9_section_n"),
            w!("d3d9 section N"),
            WINDOW_STYLE(0x10CF_0000),
            40,
            40,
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

fn destroy(h: HWND) {
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(h) };
}

/// Windowed parameters: 64 x 64, X8R8G8B8, one back buffer, DISCARD, a D24S8 depth stencil.
fn windowed(h: HWND) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 64,
        BackBufferHeight: 64,
        BackBufferFormat: X8R8G8B8,
        BackBufferCount: 1,
        SwapEffect: D3DSWAPEFFECT(1),
        hDeviceWindow: h,
        Windowed: true.into(),
        EnableAutoDepthStencil: true.into(),
        AutoDepthStencilFormat: D24S8,
        ..Default::default()
    }
}

/// Fullscreen parameters: 640 x 480.
fn fullscreen(h: HWND) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 640,
        BackBufferHeight: 480,
        Windowed: false.into(),
        EnableAutoDepthStencil: false.into(),
        ..windowed(h)
    }
}

/// Fullscreen parameters of another size: 800 x 600.
fn fullscreen_800(h: HWND) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 800,
        BackBufferHeight: 600,
        ..fullscreen(h)
    }
}

/// Whether the display refuses 800 x 600 at this point although modes are changed here (the
/// reference engine's list loses it after a real change to 640 x 480);
/// then the test ends here with a line saying so, and on a display that lists the mode nothing changes.
fn refuses_800(test: &str) -> bool {
    use crate::com::sysmodes;
    let listed = sysmodes::all()
        .iter()
        .any(|m| m.bpp == 32 && (m.width, m.height) == (800, 600));
    if sysmodes::can_change() && !listed {
        eprintln!("{test}: the 800x600 step was not tested: the display refused the mode");
        return true;
    }
    false
}

fn mode_640() -> D3DDISPLAYMODEEX {
    D3DDISPLAYMODEEX {
        Size: std::mem::size_of::<D3DDISPLAYMODEEX>() as u32,
        Width: 640,
        Height: 480,
        RefreshRate: 0,
        Format: X8R8G8B8,
        ScanLineOrdering: D3DSCANLINEORDERING(0),
    }
}

fn d3d9() -> IDirect3D9 {
    // SAFETY: the export; the reference it returns.
    unsafe {
        let p = Direct3DCreate9(32);
        assert!(!p.is_null());
        IDirect3D9::from_raw(p)
    }
}

fn d3d9ex() -> IDirect3D9Ex {
    let mut p = null_mut();
    // SAFETY: the export with a live out pointer; the reference it returns.
    unsafe {
        assert_eq!(Direct3DCreate9Ex(32, &mut p), S_OK);
        IDirect3D9Ex::from_raw(p)
    }
}

/// A Direct3D 9 device (kind 9 of the probes) on a new window, with `flags` beside software
/// vertex processing.
fn device9(pp: fn(HWND) -> D3DPRESENT_PARAMETERS, flags: u32) -> (IDirect3DDevice9, HWND) {
    let h = window();
    let mut pp = pp(h);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, h, 0x20 | flags, &mut pp, &mut dev) }.unwrap();
    (dev.unwrap(), h)
}

/// A Direct3D 9Ex device made by CreateDeviceEx (kind 9ex).
fn device9ex(pp: fn(HWND) -> D3DPRESENT_PARAMETERS) -> (IDirect3DDevice9Ex, HWND) {
    let h = window();
    let mut pp = pp(h);
    let mut mode = mode_640();
    let mode = if pp.Windowed.as_bool() {
        null_mut()
    } else {
        &mut mode
    };
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, h, 0x20, &mut pp, mode, &mut dev) }.unwrap();
    (dev.unwrap(), h)
}

fn hr<T>(r: windows_core::Result<T>) -> i32 {
    r.map_or_else(|e| e.code().0, |_| 0)
}

fn tcl(dev: &IDirect3DDevice9) -> i32 {
    // SAFETY: plain COM call.
    hr(unsafe { dev.TestCooperativeLevel() })
}

/// Present's HRESULT through the vtable (the wrapper turns a success code into Ok).
fn present(dev: &IDirect3DDevice9) -> i32 {
    // SAFETY: the device's own method with NULL rectangles, window and region.
    unsafe {
        (Interface::vtable(dev).Present)(dev.as_raw(), null(), null(), HWND::default(), null()).0
    }
}

/// CheckDeviceState's HRESULT through the vtable.
fn cds(dev: &IDirect3DDevice9Ex, h: HWND) -> i32 {
    // SAFETY: the device's own method.
    unsafe { (Interface::vtable(dev).CheckDeviceState)(dev.as_raw(), h).0 }
}

fn reset(dev: &IDirect3DDevice9, pp: &mut D3DPRESENT_PARAMETERS) -> i32 {
    // SAFETY: plain COM call with a live structure.
    hr(unsafe { dev.Reset(pp) })
}

fn activate_app(h: HWND, active: bool) {
    // SAFETY: plain call on our window.
    unsafe {
        SendMessageW(
            h,
            WM_ACTIVATEAPP,
            Some(WPARAM(active as usize)),
            Some(LPARAM(0)),
        )
    };
}

fn iconic(h: HWND) -> bool {
    // SAFETY: plain call.
    unsafe { IsIconic(h) }.as_bool()
}

fn size() -> (u32, u32) {
    let m = crate::com::sysmodes::current();
    (m.width, m.height)
}

/// QueryInterface for `iid` with the out pointer preset: the HRESULT, whether the pointer is
/// NULL afterwards, and the reference count before and after (a returned interface is
/// released first).
fn qi<T: Interface>(o: &T, iid: &GUID) -> (i32, bool, u32, u32) {
    let mut out = 0x1234usize as *mut c_void;
    // SAFETY: a live interface pointer; the out pointer is ours; a returned reference is
    // released through its own vtable.
    unsafe {
        let before = ref_count(o.as_raw());
        let r = o.query(iid, &mut out);
        if r.is_ok() && !out.is_null() {
            drop(IUnknown::from_raw(out));
        }
        (r.0, out.is_null(), before, ref_count(o.as_raw()))
    }
}

/// QueryInterface for `iid` with a NULL out pointer.
fn qi_null<T: Interface>(o: &T, iid: &GUID) -> i32 {
    // SAFETY: a live interface pointer; NULL is what the rule is about.
    unsafe { o.query(iid, null_mut()).0 }
}

fn additional(
    dev: &IDirect3DDevice9,
    pp: &mut D3DPRESENT_PARAMETERS,
) -> (i32, Option<IDirect3DSwapChain9>) {
    let mut sc = None;
    // SAFETY: plain COM call with live pointers.
    let r = hr(unsafe { dev.CreateAdditionalSwapChain(pp, &mut sc) });
    (r, sc)
}

fn texture(dev: &IDirect3DDevice9, pool: D3DPOOL) -> IDirect3DTexture9 {
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture(16, 16, 1, 0, A8R8G8B8, pool, &mut t, null_mut()) }.unwrap();
    t.unwrap()
}

fn plain(
    dev: &IDirect3DDevice9,
    w: u32,
    h: u32,
    f: D3DFORMAT,
    pool: D3DPOOL,
) -> Option<IDirect3DSurface9> {
    let mut s = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateOffscreenPlainSurface(w, h, f, pool, &mut s, null_mut()) }.ok()?;
    s
}

fn render_target(dev: &IDirect3DDevice9) -> IDirect3DSurface9 {
    let mut s = None;
    // SAFETY: plain COM call.
    unsafe {
        dev.CreateRenderTarget(
            64,
            64,
            X8R8G8B8,
            D3DMULTISAMPLE_TYPE(0),
            0,
            false,
            &mut s,
            null_mut(),
        )
    }
    .unwrap();
    s.unwrap()
}

// ---------------------------------------------------------------- N.1 exports

/// NX-T3 and NX-T5's return values (no object is made, so they run everywhere): a NULL out
/// pointer is D3DERR_INVALIDCALL, also with a list; both undocumented functions return 0 for
/// 0 and 1.
#[test]
fn nx_t3_t5_null_out_pointer_and_the_two_shims() {
    let mut entry = [1u32; 16];
    // SAFETY: the exports; a NULL out pointer on purpose, a list that must not be read.
    unsafe {
        assert_eq!(
            Direct3DCreate9On12Ex(32, null_mut(), 0, null_mut()),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            Direct3DCreate9On12Ex(32, entry.as_mut_ptr().cast(), 1, null_mut()),
            D3DERR_INVALIDCALL
        );
    }
    assert_eq!(entry, [1u32; 16]);
    for arg in [0, 1] {
        assert_eq!(Direct3D9EnableMaximizedWindowedModeShim(arg), 0, "NX-3");
        assert_eq!(d3d9_ordinal_16(arg), 0, "NX-4");
    }
}

/// NX-T1, NX-T2 and NX-T4: the 9On12 functions behave as Direct3DCreate9Ex and Direct3DCreate9
/// for an empty list and for an entry with Enable9On12 TRUE, whose bytes stay as they were;
/// a device of such an object is not a 9On12 device. Without the executor the exports hand
/// the call to the engine's own d3d9, which is not what these rules are about.
#[test]
fn nx_t1_t2_t4_on12_functions_are_the_plain_ones() {
    if !crate::com::executor_or_skip("nx_t1_t2_t4_on12_functions_are_the_plain_ones") {
        return;
    }
    // SAFETY: the exports with live out pointers; the references they return.
    unsafe {
        let mut p = null_mut();
        assert_eq!(
            Direct3DCreate9On12Ex(32, null_mut(), 0, &mut p),
            S_OK,
            "NX-T1"
        );
        let d3d = IDirect3D9Ex::from_raw(p);
        assert_eq!(qi(&d3d, &IDirect3D9Ex::IID).0, OK, "NX-T1");
        // D3D9ON12_ARGS: Enable9On12 TRUE first, every other member NULL or 0
        let mut entry = [0u32; 16];
        entry[0] = 1;
        let mut p = null_mut();
        assert_eq!(
            Direct3DCreate9On12Ex(32, entry.as_mut_ptr().cast(), 1, &mut p),
            S_OK
        );
        let on12 = IDirect3D9Ex::from_raw(p);
        assert_eq!(entry[0], 1, "NX-T2: the entry is not written");
        assert!(entry[1..].iter().all(|w| *w == 0), "NX-T2");
        assert_eq!(qi(&on12, &IDirect3D9Ex::IID).0, OK, "NX-T2");
        let p = Direct3DCreate9On12(32, null_mut(), 0);
        assert!(!p.is_null(), "NX-T4");
        let plain = IDirect3D9::from_raw(p);
        assert_eq!(
            qi(&plain, &IDirect3D9Ex::IID).0,
            E_NOINTERFACE.0,
            "NX-T4 (NQ-1)"
        );
        let p = Direct3DCreate9On12(32, entry.as_mut_ptr().cast(), 1);
        assert!(!p.is_null(), "NX-2 with an enabled entry");
        drop(IDirect3D9::from_raw(p));
        assert!(
            entry[0] == 1 && entry[1..].iter().all(|w| *w == 0),
            "NX-2: not written"
        );
        let h = window();
        let mut pp = windowed(h);
        let mut dev = None;
        on12.CreateDevice(0, HAL, h, 0x20, &mut pp, &mut dev)
            .unwrap();
        let dev = dev.unwrap();
        assert_eq!(
            qi(&dev, &IID_DEVICE9ON12),
            (E_NOINTERFACE.0, true, 1, 1),
            "NX-1a"
        );
        drop(dev);
        destroy(h);
    }
}

// ---------------------------------------------------------------- N.2 the Ex interfaces

/// NQ-T1 and NQ-T2: an object of Direct3DCreate9, its device and its swap chains refuse their
/// Ex interface with E_NOINTERFACE, store NULL and keep their reference count, on the
/// interface pointer and on IUnknown; with a NULL out pointer the answer is E_POINTER. The
/// object's part needs no device and runs everywhere, on objects made as create9 and
/// create9ex make them.
#[test]
fn nq_t1_t2_base_objects_refuse_the_ex_interfaces() {
    let refused = |name: &str, (r, null, before, after): (i32, bool, u32, u32)| {
        assert_eq!(r, E_NOINTERFACE.0, "{name}");
        assert!(null, "{name}: NULL is stored");
        assert_eq!(before, after, "{name}: the reference count stays");
    };
    let d3d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    patch_d3d_qi(&d3d);
    refused("d3d", qi(&d3d, &IDirect3D9Ex::IID));
    refused(
        "d3d unk",
        qi(&d3d.cast::<IUnknown>().unwrap(), &IDirect3D9Ex::IID),
    );
    assert_eq!(qi_null(&d3d, &IDirect3D9Ex::IID), E_POINTER.0, "NQ-T2 d3d");
    assert_eq!(qi(&d3d, &IDirect3D9::IID).0, OK, "every other id as before");
    assert_eq!(qi(&d3d, &IUnknown::IID).0, OK, "every other id as before");
    let ex: IDirect3D9Ex = Direct3D9 { ex: true }.into();
    assert_eq!(qi(&ex, &IDirect3D9Ex::IID).0, OK, "NQ-T3 d3d");
    if !crate::com::executor_or_skip("nq_t1_t2_base_objects_refuse_the_ex_interfaces (device)") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls.
    let sc = unsafe { dev.GetSwapChain(0) }.unwrap();
    let (r, sc2) = additional(&dev, &mut windowed(h));
    assert_eq!(r, OK);
    let sc2 = sc2.unwrap();
    refused("dev", qi(&dev, &IDirect3DDevice9Ex::IID));
    refused(
        "dev unk",
        qi(&dev.cast::<IUnknown>().unwrap(), &IDirect3DDevice9Ex::IID),
    );
    refused("sc", qi(&sc, &IDirect3DSwapChain9Ex::IID));
    refused(
        "sc unk",
        qi(&sc.cast::<IUnknown>().unwrap(), &IDirect3DSwapChain9Ex::IID),
    );
    refused("sc2", qi(&sc2, &IDirect3DSwapChain9Ex::IID));
    assert_eq!(
        qi_null(&dev, &IDirect3DDevice9Ex::IID),
        E_POINTER.0,
        "NQ-T2 dev"
    );
    assert_eq!(
        qi_null(&sc, &IDirect3DSwapChain9Ex::IID),
        E_POINTER.0,
        "NQ-T2 sc"
    );
    // every other interface id is answered as before
    assert_eq!(qi(&dev, &IDirect3DDevice9::IID).0, OK);
    drop((sc2, sc, dev));
    destroy(h);
}

/// NQ-T3: the same three calls succeed on an object of Direct3DCreate9Ex, on its CreateDeviceEx
/// device and on the device its CreateDevice makes (NEEDS-SOURCE, retained: a 9Ex device),
/// and on their swap chains.
#[test]
fn nq_t3_ex_objects_answer_the_ex_interfaces() {
    if !crate::com::executor_or_skip("nq_t3_ex_objects_answer_the_ex_interfaces") {
        return;
    }
    let d3d = d3d9ex();
    assert_eq!(qi(&d3d, &IDirect3D9Ex::IID).0, OK);
    let (ex, h) = device9ex(windowed);
    let h2 = window();
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d.CreateDevice(0, HAL, h2, 0x20, &mut windowed(h2), &mut dev) }.unwrap();
    let dev = dev.unwrap();
    for (name, d) in [
        ("CreateDeviceEx", ex.cast::<IDirect3DDevice9>().unwrap()),
        ("CreateDevice", dev),
    ] {
        assert_eq!(qi(&d, &IDirect3DDevice9Ex::IID).0, OK, "{name}");
        // SAFETY: plain COM call.
        let sc = unsafe { d.GetSwapChain(0) }.unwrap();
        assert_eq!(qi(&sc, &IDirect3DSwapChain9Ex::IID).0, OK, "{name}");
    }
    drop(ex);
    destroy(h);
    destroy(h2);
}

// ---------------------------------------------------------------- N.3, N.4 parameters, swap chains

/// NP-T3 (NP-5, NR-1c, NR-1 steps 5, 3 and 4): a Reset with swap effect 0 and a zero count is
/// refused; a Direct3D 9 device has then given its bindings up and is not reset, the format is
/// written back and the sizes and the count are as the caller wrote them, and a Reset with
/// DISCARD succeeds. A Direct3D 9Ex device is operational after the refusal (NR-7).
#[test]
fn np_t3_refused_reset_gives_the_state_up() {
    if !crate::com::executor_or_skip("np_t3_refused_reset_gives_the_state_up") {
        return;
    }
    let refused = |h: HWND| D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferHeight: 0,
        BackBufferFormat: D3DFORMAT(0),
        BackBufferCount: 0,
        SwapEffect: D3DSWAPEFFECT(0),
        ..windowed(h)
    };
    let (dev, h) = device9(windowed, 0);
    let tex = texture(&dev, MANAGED);
    // SAFETY: plain COM calls.
    unsafe {
        dev.SetTexture(0, &tex).unwrap();
        let mut pp = refused(h);
        assert_eq!(reset(&dev, &mut pp), INVALID);
        assert_eq!(
            (
                pp.BackBufferWidth,
                pp.BackBufferHeight,
                pp.BackBufferFormat,
                pp.BackBufferCount
            ),
            (0, 0, X8R8G8B8, 0),
            "NP-5: the format written, the sizes and the count as the caller wrote them"
        );
        assert_eq!(pp.SwapEffect.0, 0, "the rest as the caller wrote it");
        assert_eq!(tcl(&dev), NOT_RESET, "NR-1c");
        assert_eq!(present(&dev), INVALID, "NR-5");
        assert_ne!(
            dev.GetTexture(0).ok().map(|t| t.as_raw()),
            Some(tex.as_raw()),
            "NR-1c: the binding given up"
        );
        // NP-4: an interval that is no single value, and 2 on a windowed swap chain
        for interval in [3, 2] {
            let mut pp = windowed(h);
            pp.PresentationInterval = interval;
            assert_eq!(reset(&dev, &mut pp), INVALID, "interval {interval}");
            assert_eq!(tcl(&dev), NOT_RESET);
        }
        // NP-2: four back buffers on a Direct3D 9 device, the count left as written
        let mut pp = windowed(h);
        pp.BackBufferCount = 4;
        assert_eq!(reset(&dev, &mut pp), INVALID);
        assert_eq!(pp.BackBufferCount, 4);
        let mut pp = D3DPRESENT_PARAMETERS {
            SwapEffect: D3DSWAPEFFECT(1),
            ..refused(h)
        };
        assert_eq!(reset(&dev, &mut pp), OK, "DISCARD");
        assert_eq!(
            pp.BackBufferCount, 1,
            "NP-5: written by the call that succeeds"
        );
        assert_eq!((tcl(&dev), present(&dev)), (OK, OK));
    }
    drop((tex, dev));
    destroy(h);
    let (ex, h) = device9ex(windowed);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    assert_eq!(reset(&dev, &mut refused(h)), INVALID);
    assert_eq!((tcl(&dev), present(&dev)), (OK, OK), "NR-7: operational");
    drop((dev, ex));
    destroy(h);
}

/// NP-T4's refusals on either kind of device (NP-6): count 31, swap effect 0, COPY with count 2
/// and interval 2 on a windowed swap chain.
fn np_t4_refusals(dev: &IDirect3DDevice9, h: HWND) {
    let cases: [(&str, fn(&mut D3DPRESENT_PARAMETERS)); 4] = [
        ("count 31", |p| p.BackBufferCount = 31),
        ("swap effect 0", |p| p.SwapEffect = D3DSWAPEFFECT(0)),
        ("COPY, count 2", |p| {
            (p.SwapEffect, p.BackBufferCount) = (D3DSWAPEFFECT(3), 2)
        }),
        ("interval 2", |p| p.PresentationInterval = 2),
    ];
    for (name, change) in cases {
        let mut pp = windowed(h);
        change(&mut pp);
        let (r, sc) = additional(dev, &mut pp);
        assert!(r == INVALID && sc.is_none(), "NP-T4: {name}");
    }
}

/// NP-T4 and NS-T1 to NS-T4 (NP-6, NS-1 to NS-4, NR-3, NR-1c).
#[test]
fn np_t4_ns_t_additional_swap_chains() {
    if !crate::com::executor_or_skip("np_t4_ns_t_additional_swap_chains") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    // NP-T4 (NP-6): NP-1 to NP-4 as Reset applies them, with the device kind's count limit
    np_t4_refusals(&dev, h);
    let mut pp = windowed(h);
    pp.BackBufferCount = 4;
    assert_eq!(
        additional(&dev, &mut pp).0,
        INVALID,
        "NP-T4: four on Direct3D 9"
    );
    // NS-T1: a fullscreen request, nothing filled, the implicit chain still presents
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferFormat: D3DFORMAT(0),
        BackBufferCount: 0,
        Windowed: false.into(),
        ..windowed(h)
    };
    let (r, sc) = additional(&dev, &mut pp);
    assert!(r == INVALID && sc.is_none(), "NS-T1");
    assert_eq!(
        (
            pp.BackBufferWidth,
            pp.BackBufferFormat.0,
            pp.BackBufferCount
        ),
        (0, 0, 0),
        "NS-T1"
    );
    assert_eq!(present(&dev), OK, "NS-T1");
    // NS-3: a NULL pointer
    // SAFETY: NULL parameters on purpose.
    assert_eq!(
        hr(unsafe { dev.CreateAdditionalSwapChain(null_mut(), &mut None) }),
        INVALID
    );
    // NS-T3: zero sizes, an unknown format and a zero count are filled and written back
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferHeight: 0,
        BackBufferFormat: D3DFORMAT(0),
        BackBufferCount: 0,
        EnableAutoDepthStencil: false.into(),
        ..windowed(h)
    };
    let (r, sc) = additional(&dev, &mut pp);
    assert_eq!(r, OK, "NS-T3");
    let mut client = RECT::default();
    // SAFETY: plain call on our window.
    unsafe { GetClientRect(h, &mut client) }.unwrap();
    assert_eq!(
        (
            pp.BackBufferWidth as i32,
            pp.BackBufferHeight as i32,
            pp.BackBufferFormat,
            pp.BackBufferCount
        ),
        (client.right.max(1), client.bottom.max(1), X8R8G8B8, 1),
        "NS-T3"
    );
    // NS-T4 (NS-4, NR-3): a live additional swap chain blocks a Direct3D 9 Reset
    assert_eq!(reset(&dev, &mut windowed(h)), INVALID, "NS-T4");
    assert_eq!(tcl(&dev), NOT_RESET);
    // NS-4: a device that is not reset answers CreateAdditionalSwapChain as an operational one
    let (r, sc2) = additional(&dev, &mut windowed(h));
    assert_eq!(r, OK, "NS-4");
    drop((sc, sc2));
    assert_eq!(reset(&dev, &mut windowed(h)), OK, "NS-T4");
    drop(dev);
    destroy(h);
    // NS-T2: on a fullscreen device a windowed request is refused too
    let (dev, h) = device9(fullscreen, 0);
    let h2 = window();
    let (r, sc) = additional(&dev, &mut windowed(h2));
    assert!(r == INVALID && sc.is_none(), "NS-T2");
    drop(dev);
    destroy(h2);
    destroy(h);
    // NP-T4 on a Direct3D 9Ex device: the same refusals, and four back buffers succeed
    let (ex, h) = device9ex(windowed);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    np_t4_refusals(&dev, h);
    let mut pp = windowed(h);
    pp.BackBufferCount = 4;
    let (r, sc) = additional(&dev, &mut pp);
    assert!(r == OK && sc.is_some(), "NP-T4: four on Direct3D 9Ex");
    drop((sc, dev, ex));
    destroy(h);
}

// ---------------------------------------------------------------- N.5 device states

/// A Direct3D 9 device on a separate device window and focus window (NL-T's setup, flags
/// D3DCREATE_SOFTWARE_VERTEXPROCESSING and flags).
fn device9_split(flags: u32) -> (IDirect3DDevice9, HWND, HWND) {
    let (focus, window) = (window(), window());
    let mut pp = fullscreen(window);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20 | flags, &mut pp, &mut dev) }.unwrap();
    (dev.unwrap(), focus, window)
}

fn window_rect(h: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: plain call on our window.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(h, &mut r) }.unwrap();
    r
}

/// NL-T1, NL-T3 and NL-T12 end to end (NL-1 to NL-4, NR-2): a fullscreen Direct3D 9 device with a
/// separate device window across WM_ACTIVATEAPP FALSE and TRUE at its focus window, then Reset.
#[test]
fn nl_t1_direct3d9_device_lost_not_reset_and_reset() {
    if !crate::com::executor_or_skip("nl_t1_direct3d9_device_lost_not_reset_and_reset") {
        return;
    }
    let before = size();
    let (dev, focus, h) = device9_split(0);
    assert_eq!((tcl(&dev), present(&dev)), (OK, OK));
    assert_eq!(size(), (640, 480));
    activate_app(focus, false);
    assert_eq!(tcl(&dev), LOST);
    assert_eq!(present(&dev), LOST, "NL-4");
    // no Reset on the lost device here: it would end not reset and unwatched (NR-2, NR-1c;
    // NR-T13 has that call)
    assert_eq!(size(), before, "NL-2 (1)");
    assert!(iconic(h), "NL-2 (3)");
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(focus) };
    activate_app(focus, true);
    assert_eq!(tcl(&dev), NOT_RESET);
    assert_eq!(present(&dev), LOST, "NL-4: lost or not reset");
    assert!(!iconic(h), "NL-3 (1): restored");
    let r = window_rect(h);
    assert_eq!(
        (r.left, r.top, r.right, r.bottom),
        (0, 0, 640, 480),
        "NL-T12: placed"
    );
    assert_eq!(size(), before, "NL-3 (2): still the desktop's mode");
    activate_app(focus, false);
    assert_eq!(tcl(&dev), NOT_RESET, "NL-T3");
    activate_app(focus, true);
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    assert_eq!((tcl(&dev), present(&dev)), (OK, OK));
    assert_eq!(
        size(),
        (640, 480),
        "NF-4 (4): the fullscreen mode with the Reset"
    );
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    drop(dev);
    assert_eq!(size(), before);
    destroy(h);
    destroy(focus);
}

/// NL-T2 and NR-T7 (NL-3 to NL-6, NR-8): a fullscreen Direct3D 9Ex device, NL-T2 with
/// D3DCREATE_NOWINDOWCHANGES (amended at e3ded8a7).
#[test]
fn nl_t2_nr_t7_direct3d9ex_device_occluded_and_back() {
    if !crate::com::executor_or_skip("nl_t2_nr_t7_direct3d9ex_device_occluded_and_back") {
        return;
    }
    let h = window();
    let mut pp = fullscreen(h);
    let mut ex = None;
    // SAFETY: plain COM call with live structures.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, h, 0x20 | 0x800, &mut pp, &mut mode_640(), &mut ex) }
        .unwrap();
    let ex = ex.unwrap();
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    let other = window();
    assert_eq!(
        (cds(&ex, h), cds(&ex, HWND::default()), cds(&ex, other)),
        (OK, OCCLUDED, OCCLUDED)
    );
    activate_app(h, false);
    assert_eq!(tcl(&dev), OK, "NL-6");
    assert_eq!(present(&dev), OCCLUDED, "NL-4");
    assert_eq!(cds(&ex, h), OCCLUDED, "NL-5 (b)");
    assert_eq!(
        (cds(&ex, HWND::default()), cds(&ex, other)),
        (OK, OK),
        "NL-5 (c)"
    );
    activate_app(h, true);
    assert_eq!((present(&dev), cds(&ex, h)), (OK, OK));
    assert_eq!(cds(&ex, HWND::default()), OCCLUDED, "NL-5 (c)");
    // NR-T7 (NR-8): Reset while occluded succeeds and leaves the device operational
    activate_app(h, false);
    assert_eq!(present(&dev), OCCLUDED);
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK, "NR-T7");
    assert_eq!(present(&dev), OK, "NR-T7");
    assert_eq!(cds(&ex, h), OK, "NL-5 (b): ends with the Reset");
    activate_app(h, false);
    let (mut pp, mut mode) = (fullscreen(h), mode_640());
    // SAFETY: plain COM call with live structures.
    assert_eq!(
        hr(unsafe { ex.ResetEx(&mut pp, &mut mode) }),
        OK,
        "NR-8: ResetEx"
    );
    assert_eq!((present(&dev), cds(&ex, h)), (OK, OK));
    drop((dev, ex));
    destroy(other);
    destroy(h);
}

/// NL-T11 (NL-3 (5), Direct3D 9, the device window as the focus window): after FALSE and then
/// TRUE the device is still lost, the window still minimized, the application's procedure has
/// not received the TRUE, and Reset returns D3DERR_DEVICELOST and leaves the device not reset.
#[test]
fn nl_t11_true_at_a_minimized_focus_window_device() {
    if !crate::com::executor_or_skip("nl_t11_true_at_a_minimized_focus_window_device") {
        return;
    }
    let (dev, h) = device9(fullscreen, 0);
    activate_app(h, false);
    assert!(iconic(h));
    ACTIVATED.with(|c| c.set(0));
    activate_app(h, true);
    assert_eq!(tcl(&dev), LOST, "NL-3 (5)");
    assert!(iconic(h), "NL-3 (5): still minimized");
    assert_eq!(ACTIVATED.with(Cell::get), 0, "NL-3 (5): not passed on");
    assert_eq!(reset(&dev, &mut fullscreen(h)), LOST, "NR-2");
    assert_eq!(tcl(&dev), NOT_RESET);
    drop(dev);
    destroy(h);
}

/// NL-T13 (NL-2, Direct3D 9Ex, a separate device window): once FALSE has reached the
/// application's procedure, the display is in the fullscreen mode, Present returns S_OK,
/// CheckDeviceState on the device window S_PRESENT_OCCLUDED, and the device window is minimized.
#[test]
fn nl_t13_direct3d9ex_separate_device_window_device() {
    if !crate::com::executor_or_skip("nl_t13_direct3d9ex_separate_device_window_device") {
        return;
    }
    let (focus, window) = (window(), window());
    let mut pp = fullscreen(window);
    let mut ex = None;
    // SAFETY: plain COM call with live structures.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, focus, 0x20, &mut pp, &mut mode_640(), &mut ex) }
        .unwrap();
    let ex = ex.unwrap();
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    activate_app(focus, false);
    assert_eq!(size(), (640, 480), "NL-2: the fullscreen mode again");
    assert_eq!(present(&dev), OK, "NL-2: not occluded");
    assert_eq!(cds(&ex, window), OCCLUDED, "NL-5 (b)");
    assert!(iconic(window), "NL-2 (3)");
    drop((dev, ex));
    destroy(window);
    destroy(focus);
}

/// NL-T14 (NL-5 (b), Direct3D 9Ex, the device window as the focus window): after FALSE and a
/// ResetEx to fullscreen parameters that leaves the window minimized (NF-4 (5) as amended for
/// LIC-N-12), CheckDeviceState on the device window returns S_OK while Present returns S_OK.
#[test]
fn nl_t14_check_device_state_after_reset_ex() {
    if !crate::com::executor_or_skip("nl_t14_check_device_state_after_reset_ex") {
        return;
    }
    let (ex, h) = device9ex(fullscreen);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    activate_app(h, false);
    assert_eq!(cds(&ex, h), OCCLUDED, "NL-5 (b)");
    let (mut pp, mut mode) = (fullscreen(h), mode_640());
    // SAFETY: plain COM call with live structures.
    assert_eq!(hr(unsafe { ex.ResetEx(&mut pp, &mut mode) }), OK);
    assert!(iconic(h), "NF-4 (5): still minimized");
    assert_eq!((cds(&ex, h), present(&dev)), (OK, OK), "NL-T14");
    drop((dev, ex));
    destroy(h);
}

/// NL-T4 (NL-7): with D3DCREATE_NOWINDOWCHANGES the states and the mode follow NL-T1 and the
/// window is neither minimized nor moved.
#[test]
fn nl_t4_no_window_changes_device() {
    if !crate::com::executor_or_skip("nl_t4_no_window_changes_device") {
        return;
    }
    let before = size();
    let (dev, h) = device9(fullscreen, 0x800);
    let mut at = RECT::default();
    let mut now = RECT::default();
    // SAFETY: plain calls on our window.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        GetWindowRect(h, &mut at).unwrap();
        activate_app(h, false);
        assert_eq!((tcl(&dev), size()), (LOST, before));
        GetWindowRect(h, &mut now).unwrap();
        assert!(!iconic(h) && now == at);
        activate_app(h, true);
        assert_eq!((tcl(&dev), size()), (NOT_RESET, before), "NL-3 (2)");
        GetWindowRect(h, &mut now).unwrap();
        assert!(!iconic(h) && now == at);
    }
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    assert_eq!(tcl(&dev), OK);
    drop(dev);
    destroy(h);
}

/// NL-T5 (NL-5 (a), NL-6): a windowed device ignores both messages, and CheckDeviceState is
/// S_OK for NULL, the device window and another window, and S_PRESENT_OCCLUDED for a minimized
/// window and for a value that is no window (WIN).
#[test]
fn nl_t5_windowed_devices_are_never_lost() {
    if !crate::com::executor_or_skip("nl_t5_windowed_devices_are_never_lost") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    activate_app(h, false);
    assert_eq!((tcl(&dev), present(&dev)), (OK, OK));
    activate_app(h, true);
    assert_eq!(tcl(&dev), OK);
    drop(dev);
    destroy(h);
    let (ex, h) = device9ex(windowed);
    let other = window();
    activate_app(h, false);
    assert_eq!(present(&ex.cast().unwrap()), OK);
    assert_eq!(cds(&ex, HWND::default()), OK, "NULL");
    assert_eq!(cds(&ex, h), OK, "the device window");
    assert_eq!(cds(&ex, other), OK, "another window");
    assert_eq!(
        cds(&ex, HWND(0x1234_5678usize as *mut c_void)),
        OCCLUDED,
        "no window"
    );
    // SAFETY: plain calls on our window.
    unsafe {
        let _ = ShowWindow(h, SW_MINIMIZE);
        assert_eq!(cds(&ex, h), OCCLUDED, "a minimized window");
        let _ = ShowWindow(h, SW_RESTORE);
    }
    drop(ex);
    destroy(other);
    destroy(h);
}

// ---------------------------------------------------------------- N.7 Reset

type Make = fn(&IDirect3DDevice9) -> IUnknown;

/// NR-T1 and NR-T3 (NR-3, NR-5): each kind of object NR-3 names, held across a Direct3D 9
/// Reset, makes it fail and leaves the device not reset; after its release Reset succeeds.
/// The kinds NR-3 excludes do not block.
#[test]
fn nr_t1_t3_what_blocks_a_reset() {
    if !crate::com::executor_or_skip("nr_t1_t3_what_blocks_a_reset") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    let blocking: [(&str, Make); 13] = [
        // SAFETY: plain COM call.
        ("sb", |d| {
            unsafe { d.CreateStateBlock(D3DSBT_ALL) }.unwrap().into()
        }),
        // SAFETY: plain COM call; D3DQUERYTYPE_EVENT.
        ("query", |d| {
            unsafe { d.CreateQuery(D3DQUERYTYPE(8)) }.unwrap().into()
        }),
        ("tex-default", |d| texture(d, DEFAULT).into()),
        ("cube-default", |d| {
            let mut t = None;
            // SAFETY: plain COM call.
            unsafe { d.CreateCubeTexture(16, 1, 0, A8R8G8B8, DEFAULT, &mut t, null_mut()) }
                .unwrap();
            t.unwrap().into()
        }),
        ("volume-default", |d| {
            let mut t = None;
            // SAFETY: plain COM call.
            unsafe { d.CreateVolumeTexture(8, 8, 8, 1, 0, A8R8G8B8, DEFAULT, &mut t, null_mut()) }
                .unwrap();
            t.unwrap().into()
        }),
        ("vb-default", |d| {
            let mut b = None;
            // SAFETY: plain COM call.
            unsafe { d.CreateVertexBuffer(64, 0, 0, DEFAULT, &mut b, null_mut()) }.unwrap();
            b.unwrap().into()
        }),
        ("ib-default", |d| {
            let mut b = None;
            // SAFETY: plain COM call.
            unsafe { d.CreateIndexBuffer(64, 0, D3DFORMAT(101), DEFAULT, &mut b, null_mut()) }
                .unwrap();
            b.unwrap().into()
        }),
        ("rt", |d| render_target(d).into()),
        ("ds", |d| {
            let mut s = None;
            // SAFETY: plain COM call.
            unsafe {
                d.CreateDepthStencilSurface(
                    64,
                    64,
                    D24S8,
                    D3DMULTISAMPLE_TYPE(0),
                    0,
                    false,
                    &mut s,
                    null_mut(),
                )
            }
            .unwrap();
            s.unwrap().into()
        }),
        ("plain-default", |d| {
            plain(d, 16, 16, A8R8G8B8, DEFAULT).unwrap().into()
        }),
        ("asc", |d| {
            let mut cp = D3DDEVICE_CREATION_PARAMETERS::default();
            // SAFETY: plain COM call.
            unsafe { d.GetCreationParameters(&mut cp) }.unwrap();
            additional(d, &mut windowed(cp.hFocusWindow))
                .1
                .unwrap()
                .into()
        }),
        // SAFETY: plain COM calls.
        ("backbuffer", |d| {
            unsafe { d.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO) }
                .unwrap()
                .into()
        }),
        // SAFETY: plain COM call.
        ("autods", |d| {
            unsafe { d.GetDepthStencilSurface() }.unwrap().into()
        }),
    ];
    for (name, make) in blocking {
        let held = make(&dev);
        assert_eq!(reset(&dev, &mut windowed(h)), INVALID, "{name}: NR-3");
        assert_eq!(tcl(&dev), NOT_RESET, "{name}: NR-5");
        assert_eq!(present(&dev), INVALID, "{name}: NR-5");
        drop(held);
        assert_eq!(
            reset(&dev, &mut windowed(h)),
            OK,
            "{name}: after the release"
        );
        assert_eq!((tcl(&dev), present(&dev)), (OK, OK), "{name}");
    }
    /// vs_3_0; dcl_position v0; dcl_position o0; mov o0, v0.
    const VS: [u32; 11] = [
        0xfffe0300, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x80000000, 0xe00f0000,
        0x02000001, 0xe00f0000, 0x90e40000, 0x0000ffff,
    ];
    let free: [(&str, Make); 7] = [
        ("tex-managed", |d| texture(d, MANAGED).into()),
        ("tex-sysmem", |d| texture(d, SYSMEM).into()),
        ("vb-managed", |d| {
            let mut b = None;
            // SAFETY: plain COM call.
            unsafe { d.CreateVertexBuffer(64, 0, 0, MANAGED, &mut b, null_mut()) }.unwrap();
            b.unwrap().into()
        }),
        ("plain-sysmem", |d| {
            plain(d, 16, 16, A8R8G8B8, SYSMEM).unwrap().into()
        }),
        ("plain-scratch", |d| {
            plain(d, 16, 16, A8R8G8B8, SCRATCH).unwrap().into()
        }),
        // SAFETY: plain COM call with a complete token stream.
        ("vs", |d| {
            unsafe { d.CreateVertexShader(VS.as_ptr()) }.unwrap().into()
        }),
        ("decl", |d| {
            let elements = [
                D3DVERTEXELEMENT9 {
                    Type: 2, // D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION
                    ..Default::default()
                },
                D3DVERTEXELEMENT9 {
                    Stream: 0xff,
                    Type: 17, // D3DDECLTYPE_UNUSED
                    ..Default::default()
                },
            ];
            // SAFETY: plain COM call with a terminated array.
            unsafe { d.CreateVertexDeclaration(elements.as_ptr()) }
                .unwrap()
                .into()
        }),
    ];
    for (name, make) in free {
        let held = make(&dev);
        assert_eq!(reset(&dev, &mut windowed(h)), OK, "{name}: does not block");
        assert_eq!(tcl(&dev), OK, "{name}");
        drop(held);
    }
    drop(dev);
    destroy(h);
}

/// NR-T2 (NR-4, NR-1 step 5): default-pool resources the application has released but that
/// are still bound do not block, because the device gives its own bindings up first.
#[test]
fn nr_t2_released_but_bound_does_not_block() {
    if !crate::com::executor_or_skip("nr_t2_released_but_bound_does_not_block") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls.
    unsafe {
        let tex = texture(&dev, DEFAULT);
        dev.SetTexture(0, &tex).unwrap();
        drop(tex);
        assert_eq!(reset(&dev, &mut windowed(h)), OK, "a texture at stage 0");
        let rt = render_target(&dev);
        dev.SetRenderTarget(0, &rt).unwrap();
        drop(rt);
        assert_eq!(
            reset(&dev, &mut windowed(h)),
            OK,
            "a render target at index 0"
        );
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
        let rt0 = dev.GetRenderTarget(0).unwrap();
        assert_eq!(
            rt0.as_raw(),
            bb.as_raw(),
            "NR-6: render target 0 is back buffer 0"
        );
        drop((bb, rt0));
        // held and bound: blocks, and the binding of step 5 stays dropped (NR-5)
        let tex = texture(&dev, DEFAULT);
        dev.SetTexture(0, &tex).unwrap();
        assert_eq!(reset(&dev, &mut windowed(h)), INVALID);
        let mut bound = 0x1234usize as *mut c_void;
        assert_eq!(
            (Interface::vtable(&dev).GetTexture)(dev.as_raw(), 0, &mut bound),
            S_OK
        );
        assert!(bound.is_null(), "NR-5: the bindings stay dropped");
        drop(tex);
        assert_eq!(reset(&dev, &mut windowed(h)), OK);
    }
    drop(dev);
    destroy(h);
}

/// NR-T4 and NR-T8 (NR-1 step 2, NR-1c, NR-7, NR-9): Reset(NULL) is refused and leaves the
/// device operational and a recording open (our own choice, NR-1 step 2); on a Direct3D 9 device
/// a recording opened before a Reset refused for swap effect 0 has ended, on a Direct3D 9Ex
/// device it is still open, and also after a Reset that succeeds.
#[test]
fn nr_t4_t8_refused_resets_and_the_recording() {
    if !crate::com::executor_or_skip("nr_t4_t8_refused_resets_and_the_recording") {
        return;
    }
    let refused = |h: HWND| D3DPRESENT_PARAMETERS {
        SwapEffect: D3DSWAPEFFECT(0),
        ..windowed(h)
    };
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls; the NULL parameters are the rule's.
    unsafe {
        assert_eq!(hr(dev.Reset(null_mut())), INVALID, "NR-T4");
        assert_eq!((tcl(&dev), present(&dev)), (OK, OK), "NR-T4");
        dev.BeginStateBlock().unwrap();
        assert_eq!(hr(dev.Reset(null_mut())), INVALID);
        assert!(dev.EndStateBlock().is_ok(), "NR-1 step 2: still recording");
        dev.BeginStateBlock().unwrap();
        assert_eq!(reset(&dev, &mut refused(h)), INVALID);
        assert_eq!(
            hr(dev.EndStateBlock()),
            INVALID,
            "NR-T8: the refused Reset ended it (NR-1c)"
        );
        assert_eq!(reset(&dev, &mut windowed(h)), OK);
        dev.BeginStateBlock().unwrap();
        assert_eq!(reset(&dev, &mut windowed(h)), OK);
        assert_eq!(hr(dev.EndStateBlock()), INVALID, "NR-9: the Reset ended it");
    }
    drop(dev);
    destroy(h);
    // NR-7: on a Direct3D 9Ex device an open recording goes on through a refused Reset and
    // through one that succeeds
    let (ex, h) = device9ex(windowed);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    // SAFETY: plain COM calls.
    unsafe {
        ex.BeginStateBlock().unwrap();
        assert_eq!(reset(&dev, &mut refused(h)), INVALID);
        assert!(ex.EndStateBlock().is_ok(), "NR-T8: still recording");
        ex.BeginStateBlock().unwrap();
        assert_eq!(reset(&dev, &mut windowed(h)), OK);
        assert!(ex.EndStateBlock().is_ok(), "NR-7: the recording goes on");
    }
    drop((dev, ex));
    destroy(h);
}

/// What NR-T5 and NR-T6 set before the Reset, and what they read afterwards: D3DRS_ZFUNC,
/// sampler 0's D3DSAMP_MAGFILTER, D3DTS_WORLD's _11, whether a texture is bound at stage 0, the
/// viewport and the scissor rectangle.
type Readback = (u32, u32, f32, bool, [u32; 4], [f32; 2], [i32; 4]);

fn set_states(dev: &IDirect3DDevice9, tex: &IDirect3DTexture9) {
    // SAFETY: plain COM calls with live pointers.
    unsafe {
        dev.SetRenderState(D3DRENDERSTATETYPE(23), 8).unwrap(); // D3DRS_ZFUNC, D3DCMP_ALWAYS
        dev.SetSamplerState(0, D3DSAMPLERSTATETYPE(5), 2).unwrap(); // MAGFILTER, LINEAR
        let world = windows_numerics::Matrix4x4 {
            M11: 2.0,
            M22: 1.0,
            M33: 1.0,
            M44: 1.0,
            ..Default::default()
        };
        dev.SetTransform(D3DTRANSFORMSTATETYPE(256), &world)
            .unwrap();
        dev.SetTexture(0, tex).unwrap();
        dev.SetViewport(&D3DVIEWPORT9 {
            X: 10,
            Y: 20,
            Width: 30,
            Height: 40,
            MinZ: 0.25,
            MaxZ: 0.75,
        })
        .unwrap();
        dev.SetScissorRect(&RECT {
            left: 1,
            top: 2,
            right: 3,
            bottom: 4,
        })
        .unwrap();
    }
}

fn read_states(dev: &IDirect3DDevice9) -> Readback {
    // SAFETY: plain COM calls with live out pointers; GetTexture through the vtable, because
    // it answers S_OK with NULL when nothing is bound.
    unsafe {
        let (mut zfunc, mut mag) = (0, 0);
        dev.GetRenderState(D3DRENDERSTATETYPE(23), &mut zfunc)
            .unwrap();
        dev.GetSamplerState(0, D3DSAMPLERSTATETYPE(5), &mut mag)
            .unwrap();
        let mut world = windows_numerics::Matrix4x4::default();
        dev.GetTransform(D3DTRANSFORMSTATETYPE(256), &mut world)
            .unwrap();
        let mut tex = null_mut();
        assert_eq!(
            (Interface::vtable(dev).GetTexture)(dev.as_raw(), 0, &mut tex),
            S_OK
        );
        let bound = !tex.is_null();
        if bound {
            drop(IUnknown::from_raw(tex));
        }
        let mut vp = D3DVIEWPORT9::default();
        dev.GetViewport(&mut vp).unwrap();
        let mut sc = RECT::default();
        dev.GetScissorRect(&mut sc).unwrap();
        (
            zfunc,
            mag,
            world.M11,
            bound,
            [vp.X, vp.Y, vp.Width, vp.Height],
            [vp.MinZ, vp.MaxZ],
            [sc.left, sc.top, sc.right, sc.bottom],
        )
    }
}

/// The parameters NR-T5 and NR-T6 reset to: a back buffer of 48 x 32.
fn smaller(h: HWND) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 48,
        BackBufferHeight: 32,
        ..windowed(h)
    }
}

/// NR-T5 (NR-6): after a successful Direct3D 9 Reset every state has a new device's value,
/// the bindings are NULL, the viewport and the scissor rectangle are the new back buffer, and
/// the implicit swap chain is the same object.
#[test]
fn nr_t5_direct3d9_reset_loses_all_state() {
    if !crate::com::executor_or_skip("nr_t5_direct3d9_reset_loses_all_state") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    let tex = texture(&dev, MANAGED);
    set_states(&dev, &tex);
    // SAFETY: plain COM calls.
    let sc = unsafe { dev.GetSwapChain(0) }.unwrap().as_raw();
    assert_eq!(reset(&dev, &mut smaller(h)), OK);
    assert_eq!(
        read_states(&dev),
        // D3DCMP_LESSEQUAL, D3DTEXF_POINT, identity, nothing bound
        (4, 1, 1.0, false, [0, 0, 48, 32], [0.0, 1.0], [0, 0, 48, 32])
    );
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(
            dev.GetSwapChain(0).unwrap().as_raw(),
            sc,
            "the same swap chain object"
        );
        assert_eq!(hr(dev.GetRenderTarget(1)), NOTFOUND);
        assert!(
            dev.GetDepthStencilSurface().is_ok(),
            "the new automatic depth stencil"
        );
        let mut pp = smaller(h);
        pp.EnableAutoDepthStencil = false.into();
        assert_eq!(reset(&dev, &mut pp), OK);
        assert_eq!(
            hr(dev.GetDepthStencilSurface()),
            NOTFOUND,
            "none without EnableAutoDepthStencil"
        );
    }
    drop((tex, dev));
    destroy(h);
}

/// NR-T6 (NR-7): a Direct3D 9Ex Reset and ResetEx succeed with a live default-pool texture
/// and keep every state and binding, except: render target 1 is NULL, the viewport's
/// rectangle and the scissor rectangle are the new back buffer; MinZ and MaxZ stay.
#[test]
fn nr_t6_direct3d9ex_reset_keeps_state() {
    if !crate::com::executor_or_skip("nr_t6_direct3d9ex_reset_keeps_state") {
        return;
    }
    let (ex, h) = device9ex(windowed);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    let live = texture(&dev, DEFAULT);
    // D3DPOOL_MANAGED "is not valid with IDirect3DDevice9Ex" (MS "D3DPOOL")
    let tex = texture(&dev, DEFAULT);
    for resetex in [false, true] {
        set_states(&dev, &tex);
        let rt1 = render_target(&dev);
        // SAFETY: plain COM calls with live structures.
        unsafe {
            dev.SetRenderTarget(1, &rt1).unwrap();
            let mut pp = smaller(h);
            if resetex {
                assert_eq!(hr(ex.ResetEx(&mut pp, null_mut())), OK, "ResetEx");
            } else {
                assert_eq!(reset(&dev, &mut pp), OK, "Reset");
            }
            assert_eq!(
                read_states(&dev),
                (
                    8,
                    2,
                    2.0,
                    true,
                    [0, 0, 48, 32],
                    [0.25, 0.75],
                    [0, 0, 48, 32]
                ),
                "ResetEx: {resetex}"
            );
            assert_eq!(
                hr(dev.GetRenderTarget(1)),
                NOTFOUND,
                "render target 1 is NULL"
            );
            let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
            assert_eq!(dev.GetRenderTarget(0).unwrap().as_raw(), bb.as_raw());
            assert_eq!(reset(&dev, &mut windowed(h)), OK);
        }
    }
    drop((live, tex, dev, ex));
    destroy(h);
}

// ---------------------------------------------------------------- N.8 the device cursor

/// NC-T1 to NC-T5 (NC-1 to NC-4).
#[test]
fn nc_t_device_cursor() {
    if !crate::com::executor_or_skip("nc_t_device_cursor") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    let cursor = |x: u32, y: u32, s: Option<&IDirect3DSurface9>| {
        // SAFETY: plain COM call.
        hr(unsafe { dev.SetCursorProperties(x, y, s) })
    };
    // SAFETY: plain COM and user32 calls.
    let show = |on: bool| unsafe { dev.ShowCursor(on) }.as_bool();
    // SAFETY: plain call.
    let current = || unsafe { GetCursor() }.0 as usize;
    // NC-T1: no image yet
    let at_start = current();
    assert!(!show(true) && !show(true), "NC-T1");
    assert_eq!(
        current(),
        at_start,
        "NC-1: the system cursor is not touched"
    );
    // NC-T2: the refusals
    let (mw, mh) = size();
    assert_eq!(cursor(0, 0, None), INVALID, "NULL");
    let s = |w, h, f| plain(&dev, w, h, f, SYSMEM);
    assert_eq!(
        cursor(0, 0, s(32, 32, X8R8G8B8).as_ref()),
        INVALID,
        "X8R8G8B8"
    );
    assert_eq!(
        cursor(0, 0, s(48, 32, A8R8G8B8).as_ref()),
        INVALID,
        "48 x 32"
    );
    assert_eq!(
        cursor(0, 0, s(32, 48, A8R8G8B8).as_ref()),
        INVALID,
        "32 x 48"
    );
    if let Some(wide) = s((mw + 1).next_power_of_two(), 32, A8R8G8B8) {
        assert_eq!(cursor(0, 0, Some(&wide)), INVALID, "wider than the mode");
    }
    if let Some(high) = s(32, (mh + 1).next_power_of_two(), A8R8G8B8) {
        assert_eq!(cursor(0, 0, Some(&high)), INVALID, "higher than the mode");
    }
    // NC-2 (WIN): a hot spot outside the image, and a surface of CreateRenderTarget
    for (x, y) in [(32, 32), (1000, 1000)] {
        assert_eq!(
            cursor(x, y, s(32, 32, A8R8G8B8).as_ref()),
            INVALID,
            "hot spot ({x}, {y})"
        );
    }
    let mut rt = None;
    // SAFETY: plain COM call.
    unsafe {
        dev.CreateRenderTarget(
            32,
            32,
            A8R8G8B8,
            D3DMULTISAMPLE_TYPE(0),
            0,
            false,
            &mut rt,
            null_mut(),
        )
    }
    .unwrap();
    assert_eq!(cursor(0, 0, rt.as_ref()), INVALID, "a render target");
    drop(rt);
    assert!(!show(true), "NC-4: failed calls set no image");
    // NC-T2: the acceptances
    assert_eq!(cursor(0, 0, s(16, 64, A8R8G8B8).as_ref()), OK, "16 x 64");
    if mw.is_power_of_two()
        && let Some(wide) = s(mw, 32, A8R8G8B8)
    {
        assert_eq!(
            cursor(0, 0, Some(&wide)),
            OK,
            "as wide as the mode (NEEDS-SOURCE, retained)"
        );
    }
    let image = s(32, 32, A8R8G8B8).unwrap();
    for (x, y) in [(31, 31), (0, 0)] {
        assert_eq!(cursor(x, y, Some(&image)), OK, "hot spot ({x}, {y})");
    }
    // the image is copied: the surface can go
    drop(image);
    // NC-T3
    assert!(!show(true), "NC-T3: was hidden");
    let shown = current();
    assert_ne!(shown, 0, "NC-3: the device's cursor is the current one");
    assert!(show(true), "NC-3: was visible");
    // NC-T4: a failed call while visible changes nothing; a good one replaces the cursor
    assert_eq!(cursor(0, 0, s(32, 32, X8R8G8B8).as_ref()), INVALID);
    assert_eq!(current(), shown, "NC-T4");
    assert_eq!(cursor(0, 0, s(32, 32, A8R8G8B8).as_ref()), OK);
    assert_ne!(current(), 0, "NC-4: the new image at once");
    // NC-T5 (NC-4, WIN): neither the image nor the visibility survives a Reset, and the visible
    // device cursor has been taken down
    assert_eq!(reset(&dev, &mut windowed(h)), OK);
    assert!(!show(true), "NC-T5: hidden after Reset");
    assert_eq!(current(), 0, "NC-T5: taken down, and no image to show");
    assert!(!show(true), "NC-T5: still hidden");
    // NC-T3 with a new image
    assert_eq!(cursor(0, 0, s(32, 32, A8R8G8B8).as_ref()), OK);
    assert!(!show(true), "NC-T3: was hidden");
    assert!(show(false), "NC-T3");
    assert_eq!(current(), 0, "NC-3: none");
    assert!(!show(false), "NC-T3");
    assert!(!show(true));
    assert_ne!(current(), 0);
    // NC-4: release takes a visible device cursor down
    drop(dev);
    assert_eq!(current(), 0, "NC-4: taken down on release");
    destroy(h);
}

// ---------------------------------------------------------------- N.9 the back buffer after Present

/// The colour at (x, y) of a 64 x 64 one-sample render target.
fn pixel(dev: &IDirect3DDevice9, rt: &IDirect3DSurface9, x: usize, y: usize) -> u32 {
    let sys = plain(dev, 64, 64, X8R8G8B8, SYSMEM).unwrap();
    // SAFETY: plain COM calls; the locked rows are read inside the lock.
    unsafe {
        dev.GetRenderTargetData(rt, &sys).unwrap();
        let mut l = D3DLOCKED_RECT::default();
        sys.LockRect(&mut l, null(), 0x10).unwrap();
        let v = (l.pBits as *const u8)
            .add(y * l.Pitch as usize + x * 4)
            .cast::<u32>()
            .read_unaligned();
        sys.UnlockRect().unwrap();
        v | 0xff00_0000
    }
}

/// NM-T1 (NM-1): on a back buffer that is not multisampled, a DISCARD swap chain keeps the
/// presented image.
#[test]
fn nm_t1_back_buffer_keeps_the_presented_image() {
    if !crate::com::executor_or_skip("nm_t1_back_buffer_keeps_the_presented_image") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls.
    unsafe {
        dev.Clear(0, null(), 1, 0xff33_6699, 1.0, 0).unwrap();
        assert_eq!(present(&dev), OK);
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
        assert_eq!(pixel(&dev, &bb, 32, 32), 0xff33_6699);
    }
    drop(dev);
    destroy(h);
}

/// NM-T2 and NM-T3 (NM-1, NM-2) with multisampling on: Reset to a multisampled DISCARD back
/// buffer succeeds, the chain presents, a full clear after Present gives the clear colour
/// everywhere (nothing is asserted about the contents before it), and the same parameters
/// with D3DPRESENTFLAG_LOCKABLE_BACKBUFFER are refused. With VMMATE_D3D9_MSAA=2 in the
/// environment this is NM-T2's discarding switch; otherwise the image-keeping one.
#[test]
fn nm_t2_t3_multisampled_back_buffer_after_present() {
    if !crate::com::executor_or_skip("nm_t2_t3_multisampled_back_buffer_after_present") {
        return;
    }
    crate::d3d9::MSAA_TEST.with(|c| c.set(Some(true)));
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls.
    unsafe {
        let mut pp = windowed(h);
        pp.MultiSampleType = D3DMULTISAMPLE_TYPE(4);
        assert_eq!(reset(&dev, &mut pp), OK, "NM-T3 (NM-2)");
        dev.Clear(0, null(), 3, 0xff10_2030, 1.0, 0).unwrap();
        assert_eq!(present(&dev), OK, "NM-T3");
        dev.Clear(0, null(), 3, 0xff33_6699, 1.0, 0).unwrap();
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
        let resolved = render_target(&dev);
        dev.StretchRect(&bb, null(), &resolved, null(), D3DTEXTUREFILTERTYPE(0))
            .unwrap();
        for (x, y) in [(0, 0), (32, 32), (63, 63)] {
            assert_eq!(
                pixel(&dev, &resolved, x, y),
                0xff33_6699,
                "NM-T2 at ({x}, {y})"
            );
        }
        drop((bb, resolved));
        pp.Flags = 1; // D3DPRESENTFLAG_LOCKABLE_BACKBUFFER
        assert_eq!(reset(&dev, &mut pp), INVALID, "NM-T3 (MS-11)");
        // the refused Reset gave the state up (NR-1c); one with good parameters succeeds
        assert_eq!((tcl(&dev), present(&dev)), (NOT_RESET, INVALID));
        pp.Flags = 0;
        assert_eq!(reset(&dev, &mut pp), OK);
        assert_eq!((tcl(&dev), present(&dev)), (OK, OK));
    }
    drop(dev);
    crate::d3d9::MSAA_TEST.with(|c| c.set(None));
    destroy(h);
}

// ---------------------------------------------------------------- the tests added 12 Nov 2026

/// NP-T5 (NP-5a): a CreateDevice with zero sizes, D3DFMT_UNKNOWN, a zero count and swap effect
/// 0 is refused, leaves the sizes and the count as they were and writes D3DFMT_X8R8G8B8 into the
/// format (WIN); the same call with DISCARD succeeds and has filled them.
#[test]
fn np_t5_refused_create_device_leaves_the_structure() {
    if !crate::com::executor_or_skip("np_t5_refused_create_device_leaves_the_structure") {
        return;
    }
    let h = window();
    let mut pp = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferHeight: 0,
        BackBufferFormat: D3DFORMAT(0),
        BackBufferCount: 0,
        SwapEffect: D3DSWAPEFFECT(0),
        ..windowed(h)
    };
    let members = |pp: &D3DPRESENT_PARAMETERS| {
        (
            pp.BackBufferWidth as i32,
            pp.BackBufferHeight as i32,
            pp.BackBufferFormat,
            pp.BackBufferCount,
        )
    };
    let mut dev = None;
    // SAFETY: plain COM calls with live pointers.
    unsafe {
        let r = hr(d3d9().CreateDevice(0, HAL, h, 0x20, &mut pp, &mut dev));
        assert!(r == INVALID && dev.is_none(), "refused");
        assert_eq!(
            members(&pp),
            (0, 0, X8R8G8B8, 0),
            "the format written, the rest as the caller wrote it"
        );
        pp.SwapEffect = D3DSWAPEFFECT(1);
        d3d9()
            .CreateDevice(0, HAL, h, 0x20, &mut pp, &mut dev)
            .unwrap();
        let mut client = RECT::default();
        GetClientRect(h, &mut client).unwrap();
        assert_eq!(
            members(&pp),
            (client.right.max(1), client.bottom.max(1), X8R8G8B8, 1),
            "filled by the call that succeeds"
        );
    }
    drop(dev);
    destroy(h);
}

/// NL-T7 (NL-2a, WIN): after WM_ACTIVATEAPP FALSE the device window is minimized and is still
/// the thread's active window; a second FALSE leaves it minimized and the device lost.
#[test]
fn nl_t7_minimized_and_still_active() {
    if !crate::com::executor_or_skip("nl_t7_minimized_and_still_active") {
        return;
    }
    // the next top-level window in the z-order, to which SW_MINIMIZE would hand activation
    let other = window();
    let (dev, h) = device9(fullscreen, 0);
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(h) };
    let active = active_window() == h;
    activate_app(h, false);
    assert!(iconic(h), "NL-2a: minimized");
    if active {
        assert_eq!(
            active_window(),
            h,
            "NL-2a: still the thread's active window"
        );
    } else {
        eprintln!("nl_t7_minimized_and_still_active: the window was not active, check skipped");
    }
    assert_eq!(tcl(&dev), LOST);
    activate_app(h, false);
    assert!(iconic(h), "asked again: still minimized");
    assert_eq!(tcl(&dev), LOST);
    drop(dev);
    destroy(h);
    destroy(other);
}

/// NL-T8 (NL-2b) with NL-T1's setup (a separate device window, the foreground granted before the
/// TRUE): where the display lists a second mode, the display is in the desktop's mode after
/// WM_ACTIVATEAPP FALSE, after Reset to windowed and after release. The fullscreen size is a
/// 32 bpp size of the display's own list other than the desktop's.
#[test]
fn nl_t8_desktop_mode_after_loss_windowed_and_release() {
    if !crate::com::executor_or_skip("nl_t8_desktop_mode_after_loss_windowed_and_release") {
        return;
    }
    use crate::com::sysmodes;
    // width, height and colour depth: what NL-2b compares (the registry's refresh rate can be 0)
    let depth_mode = |m: crate::modes::Mode| (m.width, m.height, m.bpp);
    let desktop = depth_mode(sysmodes::registry());
    let second = sysmodes::all()
        .into_iter()
        .filter(|m| m.bpp == 32)
        .map(|m| (m.width, m.height))
        .find(|&s| s != (desktop.0, desktop.1));
    let Some(second) = second.filter(|_| sysmodes::can_change()) else {
        eprintln!(
            "nl_t8_desktop_mode_after_loss_windowed_and_release: skipped: no second display mode to change to"
        );
        return;
    };
    let at = |h: HWND| D3DPRESENT_PARAMETERS {
        BackBufferWidth: second.0,
        BackBufferHeight: second.1,
        ..fullscreen(h)
    };
    let (focus, h) = (window(), window());
    let mut pp = at(h);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    assert_eq!(size(), second);
    activate_app(focus, false);
    assert_eq!(
        depth_mode(sysmodes::current()),
        desktop,
        "after WM_ACTIVATEAPP FALSE"
    );
    // SAFETY: plain call on our window.
    let _ = unsafe { SetForegroundWindow(focus) };
    activate_app(focus, true);
    assert_eq!(tcl(&dev), NOT_RESET, "NL-3 (3)");
    assert_eq!(
        depth_mode(sysmodes::current()),
        desktop,
        "NL-3 (2): still the desktop's mode"
    );
    assert_eq!(reset(&dev, &mut windowed(h)), OK);
    assert_eq!(
        depth_mode(sysmodes::current()),
        desktop,
        "after Reset to windowed"
    );
    assert_eq!(reset(&dev, &mut at(h)), OK);
    assert_eq!(size(), second);
    drop(dev);
    assert_eq!(depth_mode(sysmodes::current()), desktop, "after release");
    destroy(h);
    destroy(focus);
}

/// NF-T8 (NF-5a): the application puts a procedure of its own on the focus window while
/// fullscreen; after Reset to windowed and Reset back to fullscreen GWLP_WNDPROC is still that
/// procedure, a user message reaches it once and the original procedure once, a
/// WM_ACTIVATEAPP FALSE makes the device lost, and after release both procedures still receive
/// a user message once.
#[test]
fn nf_t8_watching_again_under_an_application_procedure() {
    if !crate::com::executor_or_skip("nf_t8_watching_again_under_an_application_procedure") {
        return;
    }
    let (dev, h) = device9(fullscreen, 0);
    let sub = sub_proc as *const () as isize;
    SUB_NEXT.with(|n| n.set(wndproc_value(h, Some(sub))));
    assert_eq!(reset(&dev, &mut windowed(h)), OK);
    assert_eq!(wndproc_value(h, None), sub, "NF-5: left alone");
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    assert_eq!(wndproc_value(h, None), sub, "NF-5a: not changed");
    let once = || {
        USER.with(|c| c.set(0));
        SUB_USER.with(|c| c.set(0));
        // SAFETY: plain call on our window.
        unsafe { SendMessageW(h, WM_APP + 1, Some(WPARAM(1)), Some(LPARAM(2))) };
        assert_eq!(
            SUB_USER.with(Cell::get),
            1,
            "the application's procedure, once"
        );
        assert_eq!(USER.with(Cell::get), 1, "the original procedure, once");
    };
    once();
    activate_app(h, false);
    assert_eq!(tcl(&dev), LOST, "NF-5a: the watch works again");
    drop(dev);
    assert_eq!(wndproc_value(h, None), sub, "NF-5 again");
    once();
    destroy(h);
}

/// NR-T9 (NR-1a, WIN): the device window's procedure sends WM_ACTIVATEAPP FALSE to the separate
/// focus window from the first message it receives during the call. A Reset from windowed to
/// fullscreen returns D3D_OK, the device is operational, the display is in the fullscreen mode and
/// the application's focus procedure received no WM_ACTIVATEAPP during the call (NR-1a (1)); a
/// fullscreen device made not reset first (FALSE, then TRUE) and reset to another fullscreen size
/// the same way returns D3DERR_DEVICELOST, is not reset, and the application's focus procedure
/// received the FALSE (NR-1a (2)); a Direct3D 9Ex device is operational in both (NR-1a (3)).
#[test]
fn nr_t9_deactivation_during_reset() {
    if !crate::com::executor_or_skip("nr_t9_deactivation_during_reset") {
        return;
    }
    let (focus, window) = (window(), window());
    let arm = || TRIGGER.with(|t| t.set((window.0 as usize, focus.0 as usize)));
    let fired = || TRIGGER.with(Cell::get) == (0, 0);
    let deactivated = || DEACTIVATED.with(Cell::get);
    let mut pp = windowed(window);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    arm();
    let seen = deactivated();
    assert_eq!(reset(&dev, &mut fullscreen(window)), OK);
    assert!(
        fired(),
        "the device window received a message during the call"
    );
    assert_eq!(tcl(&dev), OK, "NR-1a (1): operational");
    assert_eq!(size(), (640, 480), "the fullscreen mode");
    assert_eq!(deactivated(), seen, "NR-1a (1): not passed on");
    activate_app(focus, false);
    activate_app(focus, true);
    assert_eq!(tcl(&dev), NOT_RESET);
    if refuses_800("nr_t9_deactivation_during_reset") {
        drop(dev);
        destroy(window);
        destroy(focus);
        return;
    }
    arm();
    let seen = deactivated();
    assert_eq!(reset(&dev, &mut fullscreen_800(window)), LOST, "NR-1a (2)");
    assert!(fired());
    assert_eq!(tcl(&dev), NOT_RESET, "NR-1a (2)");
    assert_eq!(deactivated(), seen + 1, "NR-1a (2): passed on at once");
    drop(dev);

    let mut pp = windowed(window);
    let mut ex = None;
    // SAFETY: plain COM call.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, focus, 0x20, &mut pp, null_mut(), &mut ex) }.unwrap();
    let ex = ex.unwrap();
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    arm();
    assert_eq!(reset(&dev, &mut fullscreen(window)), OK);
    assert!(fired());
    assert_eq!(
        (present(&dev), cds(&ex, window)),
        (OK, OK),
        "NR-8: operational"
    );
    activate_app(focus, false);
    // NL-2: a Direct3D 9Ex device with a separate device window and no ResetEx since it went
    // fullscreen is not occluded after the FALSE, and its device window is minimized
    assert_eq!((present(&dev), iconic(window)), (OK, true), "NL-2");
    activate_app(focus, true);
    arm();
    assert_eq!(reset(&dev, &mut fullscreen_800(window)), OK);
    assert!(fired());
    assert_eq!(
        (present(&dev), cds(&ex, window)),
        (OK, OK),
        "NR-8: operational"
    );
    drop((dev, ex));
    destroy(window);
    destroy(focus);
}

/// NR-T10 (NR-5a, WIN): with a render target of the application's set at index 0 and held, Reset
/// fails, and GetRenderTarget(0) and GetDepthStencilSurface then both return
/// D3DERR_INVALIDCALL; after the release and a new Reset, GetRenderTarget(0) returns the back
/// buffer.
#[test]
fn nr_t10_render_target_0_after_a_refused_reset() {
    if !crate::com::executor_or_skip("nr_t10_render_target_0_after_a_refused_reset") {
        return;
    }
    let (dev, h) = device9(windowed, 0);
    // SAFETY: plain COM calls.
    unsafe {
        let rt = render_target(&dev);
        dev.SetRenderTarget(0, &rt).unwrap();
        assert_eq!(reset(&dev, &mut windowed(h)), INVALID, "NR-3: held");
        assert_eq!(hr(dev.GetRenderTarget(0)), INVALID, "NR-5a");
        assert_eq!(hr(dev.GetDepthStencilSurface()), INVALID, "NR-5a");
        drop(rt);
        assert_eq!(reset(&dev, &mut windowed(h)), OK);
        let bb = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).unwrap();
        assert_eq!(dev.GetRenderTarget(0).unwrap().as_raw(), bb.as_raw());
        assert!(dev.GetDepthStencilSurface().is_ok());
    }
    drop(dev);
    destroy(h);
}

/// NF-T9 (NF-3b): with the device window as focus window, the application's procedure receives
/// WM_STYLECHANGED and WM_WINDOWPOSCHANGED between the call of Reset to windowed and its
/// return, and again between the call of the last Release of a fullscreen device and its
/// return.
#[test]
fn nf_t9_restore_messages_reach_the_application() {
    if !crate::com::executor_or_skip("nf_t9_restore_messages_reach_the_application") {
        return;
    }
    let (dev, h) = device9(fullscreen, 0);
    RESTYLED.with(|c| c.set((0, 0)));
    assert_eq!(reset(&dev, &mut windowed(h)), OK);
    let (style, pos) = RESTYLED.with(Cell::get);
    assert!(
        style > 0 && pos > 0,
        "during Reset to windowed: {style}, {pos}"
    );
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    RESTYLED.with(|c| c.set((0, 0)));
    drop(dev);
    let (style, pos) = RESTYLED.with(Cell::get);
    assert!(
        style > 0 && pos > 0,
        "during the last Release: {style}, {pos}"
    );
    destroy(h);
}

/// NR-T11 (NR-1b, WIN run 13; NR-T9's setup and trigger): a Reset from fullscreen to windowed
/// during which the device window's procedure sends WM_ACTIVATEAPP FALSE to the focus window
/// returns D3DERR_DEVICELOST, TestCooperativeLevel then returns D3DERR_DEVICENOTRESET, the device
/// window is minimized and the display is in the desktop's mode, and a second Reset to windowed
/// succeeds; a Direct3D 9Ex device's call returns D3D_OK and CheckDeviceState does not fail
/// afterwards.
#[test]
fn nr_t11_deactivation_during_a_reset_to_windowed() {
    if !crate::com::executor_or_skip("nr_t11_deactivation_during_a_reset_to_windowed") {
        return;
    }
    let before = size();
    let (focus, window) = (window(), window());
    let mut pp = fullscreen(window);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    assert_eq!(tcl(&dev), OK);
    TRIGGER.with(|t| t.set((window.0 as usize, focus.0 as usize)));
    assert_eq!(reset(&dev, &mut windowed(window)), LOST, "NR-1b");
    TRIGGER.with(|t| t.set((0, 0)));
    assert_eq!(tcl(&dev), NOT_RESET, "NR-1b, NR-1c");
    assert!(iconic(window), "NL-2 (3)");
    assert_eq!(size(), before, "NL-2 (1)");
    assert_eq!(reset(&dev, &mut windowed(window)), OK);
    assert_eq!(tcl(&dev), OK);
    drop(dev);

    let mut pp = fullscreen(window);
    let mut ex = None;
    // SAFETY: plain COM call.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, focus, 0x20, &mut pp, &mut mode_640(), &mut ex) }
        .unwrap();
    let ex = ex.unwrap();
    TRIGGER.with(|t| t.set((window.0 as usize, focus.0 as usize)));
    assert_eq!(
        reset(&ex.cast().unwrap(), &mut windowed(window)),
        OK,
        "NR-1a (3)"
    );
    TRIGGER.with(|t| t.set((0, 0)));
    assert!(cds(&ex, window) >= 0, "CheckDeviceState does not fail");
    assert!(
        !iconic(window),
        "NR-1b: the watch ended first, nothing minimized (LIC-N-11)"
    );
    drop(ex);
    destroy(window);
    destroy(focus);
}

/// NR-T12 (NR-7a): on a fullscreen Direct3D 9Ex device, ResetEx with fullscreen parameters and
/// a NULL mode, with windowed parameters and a mode, and with fullscreen parameters and a mode
/// 16 pixels wider than the back buffer each return D3DERR_INVALIDCALL and leave the device as
/// it was; CreateDeviceEx returns D3DERR_INVALIDCALL in the same three cases and gives no device
/// (WIN, run 13).
#[test]
fn nr_t12_display_mode_argument() {
    if !crate::com::executor_or_skip("nr_t12_display_mode_argument") {
        return;
    }
    let wider = D3DDISPLAYMODEEX {
        Width: 656,
        ..mode_640()
    };
    let (ex, h) = device9ex(fullscreen);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    let before = (present(&dev), cds(&ex, h), size());
    // SAFETY: plain COM calls with live structures.
    unsafe {
        assert_eq!(
            hr(ex.ResetEx(&mut fullscreen(h), null_mut())),
            INVALID,
            "fullscreen parameters, NULL mode"
        );
        assert_eq!(
            hr(ex.ResetEx(&mut windowed(h), &mut mode_640())),
            INVALID,
            "windowed parameters, a mode"
        );
        assert_eq!(
            hr(ex.ResetEx(&mut fullscreen(h), &mut { wider })),
            INVALID,
            "a mode of another size"
        );
    }
    assert_eq!(
        (present(&dev), cds(&ex, h), size()),
        before,
        "the device as it was"
    );
    drop((dev, ex));
    destroy(h);
    for case in ["full-null", "full-othersize", "win-mode"] {
        let h = window();
        let (mut pp, mut mode) = match case {
            "full-null" => (fullscreen(h), None),
            "full-othersize" => (fullscreen(h), Some(wider)),
            _ => (windowed(h), Some(mode_640())),
        };
        let mode = mode.as_mut().map_or(null_mut(), std::ptr::from_mut);
        let mut dev = None;
        // SAFETY: plain COM call.
        let made = unsafe { d3d9ex().CreateDeviceEx(0, HAL, h, 0x20, &mut pp, mode, &mut dev) };
        assert!(
            hr(made) == INVALID && dev.is_none(),
            "CreateDeviceEx, {case}"
        );
        drop(dev);
        destroy(h);
    }
}

/// NR-T12 on the check alone (NR-7a): what ResetEx refuses before NR-1's steps, with the sizes
/// as the application passed them, and the mode it hands on otherwise.
#[test]
fn nr_t12_reset_ex_mode_checks() {
    let h = HWND(null_mut());
    let (full, win, mode) = (fullscreen(h), windowed(h), mode_640());
    let refused = |p: &D3DPRESENT_PARAMETERS, m: Option<&D3DDISPLAYMODEEX>| {
        reset_ex_mode(p, m).map(|_| ()).map_err(|e| e.code().0)
    };
    assert_eq!(refused(&full, None), Err(INVALID), "fullscreen, NULL mode");
    assert_eq!(refused(&win, Some(&mode)), Err(INVALID), "windowed, a mode");
    let wider = D3DDISPLAYMODEEX { Width: 656, ..mode };
    let taller = D3DDISPLAYMODEEX {
        Height: 496,
        ..mode
    };
    assert_eq!(refused(&full, Some(&wider)), Err(INVALID));
    assert_eq!(refused(&full, Some(&taller)), Err(INVALID));
    // a zero size is not filled in before the comparison
    let zero = D3DPRESENT_PARAMETERS {
        BackBufferWidth: 0,
        BackBufferHeight: 0,
        ..full
    };
    assert_eq!(refused(&zero, Some(&mode)), Err(INVALID));
    assert!(reset_ex_mode(&win, None).unwrap().is_none());
    let named = D3DDISPLAYMODEEX {
        RefreshRate: 75,
        ..mode
    };
    let m = reset_ex_mode(&full, Some(&named)).unwrap().unwrap();
    assert_eq!((m.width, m.height, m.bpp, m.hz), (640, 480, 32, 75));
}

/// NR-T13 (NR-2, NR-1c, WIN; NL-T's setup, Direct3D 9): after WM_ACTIVATEAPP FALSE, Reset returns
/// D3DERR_DEVICELOST; then TestCooperativeLevel returns D3DERR_DEVICENOTRESET, Present
/// D3DERR_INVALIDCALL and the focus window's GWLP_WNDPROC is the application's procedure; a
/// WM_ACTIVATEAPP TRUE then changes neither these answers nor the display mode; a Reset after it
/// succeeds and the display is in the fullscreen mode.
#[test]
fn nr_t13_reset_of_a_lost_device() {
    if !crate::com::executor_or_skip("nr_t13_reset_of_a_lost_device") {
        return;
    }
    let before = size();
    let (dev, h) = device9(fullscreen, 0);
    let app = {
        let other = window();
        let p = wndproc_value(other, None);
        destroy(other);
        p
    };
    activate_app(h, false);
    assert_eq!(tcl(&dev), LOST);
    let lost = size();
    assert_eq!(reset(&dev, &mut fullscreen(h)), LOST, "NR-2");
    let answers = || (tcl(&dev), present(&dev));
    assert_eq!(answers(), (NOT_RESET, INVALID), "NR-1c");
    assert_eq!(wndproc_value(h, None), app, "NR-1c: no longer watched");
    assert_eq!(size(), lost, "NR-1c (e): the display as NL-2 left it");
    activate_app(h, true);
    assert_eq!(answers(), (NOT_RESET, INVALID), "TRUE changes nothing");
    assert_eq!(size(), lost, "TRUE changes nothing");
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK);
    assert_eq!(answers(), (OK, OK));
    assert_eq!(size(), (640, 480), "the fullscreen mode");
    drop(dev);
    assert_eq!(size(), before);
    destroy(h);
}

/// NL-T10 (NL-3a; NL-T's setup with a separate focus window): after WM_ACTIVATEAPP FALSE the focus
/// window is destroyed; TestCooperativeLevel returns D3DERR_DEVICELOST; Reset with the same
/// fullscreen parameters returns D3DERR_DEVICELOST and TestCooperativeLevel then
/// D3DERR_DEVICENOTRESET; the same Reset again returns D3D_OK and TestCooperativeLevel D3D_OK.
#[test]
fn nl_t10_lost_device_whose_focus_window_is_destroyed() {
    if !crate::com::executor_or_skip("nl_t10_lost_device_whose_focus_window_is_destroyed") {
        return;
    }
    let (focus, window) = (window(), window());
    let mut pp = fullscreen(window);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    activate_app(focus, false);
    assert_eq!(tcl(&dev), LOST);
    destroy(focus);
    assert_eq!(tcl(&dev), LOST, "NL-3a: still lost");
    assert_eq!(reset(&dev, &mut fullscreen(window)), LOST, "NR-2");
    assert_eq!(tcl(&dev), NOT_RESET, "NR-1c");
    assert_eq!(
        reset(&dev, &mut fullscreen(window)),
        OK,
        "NL-3a: no watch begins"
    );
    assert_eq!(tcl(&dev), OK);
    // NL-T10a (NL-3a (a))
    assert!(iconic(window), "NL-T10a: still minimized");
    assert_eq!(size(), (640, 480), "NL-T10a: the back buffer's mode");
    drop(dev);
    destroy(window);
    // NL-T10a on a Direct3D 9Ex device: both calls succeed, Present is occluded and
    // CheckDeviceState on the device window is not
    let (focus, dev_window) = (self::window(), self::window());
    let mut pp = fullscreen(dev_window);
    let mut ex = None;
    // SAFETY: plain COM call with live structures.
    unsafe { d3d9ex().CreateDeviceEx(0, HAL, focus, 0x20, &mut pp, &mut mode_640(), &mut ex) }
        .unwrap();
    let ex = ex.unwrap();
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    activate_app(focus, false);
    destroy(focus);
    for n in 1..=2 {
        let (mut pp, mut mode) = (fullscreen(dev_window), mode_640());
        // SAFETY: plain COM call with live structures.
        let r = hr(unsafe { ex.ResetEx(&mut pp, &mut mode) });
        assert_eq!(r, OK, "NL-T10a: Direct3D 9Ex, call {n}");
    }
    assert!(iconic(dev_window), "NL-3a (a)");
    assert_eq!(present(&dev), OCCLUDED, "NL-T10a: NL-4");
    assert_eq!(cds(&ex, dev_window), OK, "NL-T10a: NL-5 (b)");
    // NL-T17 (NL-5 (c), WIN run 20): S_OK for NULL and another window while the display is in
    // the fullscreen mode
    let other = self::window();
    assert_eq!(size(), (640, 480));
    assert_eq!(
        (cds(&ex, HWND::default()), cds(&ex, other)),
        (OK, OK),
        "NL-T17: NL-5 (c) once the focus window is gone"
    );
    destroy(other);
    // the occlusion ends with the minimized state, not with the next Reset
    // SAFETY: plain call on our window.
    let _ = unsafe { ShowWindow(dev_window, SW_RESTORE) };
    assert_eq!(present(&dev), OK, "NL-4: operational");
    drop((dev, ex));
    destroy(dev_window);
}

/// NR-T14 (NR-1a (2), a separate device window): after FALSE and then TRUE the device is not
/// reset and a Reset with the same fullscreen parameters succeeds; from the same state, with the
/// device window's procedure sending FALSE to the focus window on its first WM_STYLECHANGING of
/// the call, a Reset to other fullscreen parameters returns D3DERR_DEVICELOST.
#[test]
fn nr_t14_reset_after_false_and_true() {
    if !crate::com::executor_or_skip("nr_t14_reset_after_false_and_true") {
        return;
    }
    let (dev, focus, window) = device9_split(0);
    let away_and_back = || {
        activate_app(focus, false);
        // SAFETY: plain call on our window.
        let _ = unsafe { SetForegroundWindow(focus) };
        activate_app(focus, true);
        assert_eq!(tcl(&dev), NOT_RESET);
    };
    away_and_back();
    assert_eq!(reset(&dev, &mut fullscreen(window)), OK, "NR-T14");
    away_and_back();
    if refuses_800("nr_t14_reset_after_false_and_true") {
        drop(dev);
        destroy(window);
        destroy(focus);
        return;
    }
    ON_STYLECHANGING.with(|s| s.set(true));
    TRIGGER.with(|t| t.set((window.0 as usize, focus.0 as usize)));
    let r = reset(&dev, &mut fullscreen_800(window));
    TRIGGER.with(|t| t.set((0, 0)));
    ON_STYLECHANGING.with(|s| s.set(false));
    assert_eq!(r, LOST, "NR-T14: NR-1a (2)");
    drop(dev);
    destroy(window);
    destroy(focus);
}

/// NR-T15 (NR-1c (a) and (e)): a Reset of an operational fullscreen device with swap effect 0
/// fails with D3DERR_INVALIDCALL; the device is not reset, no longer watched, the display in the
/// desktop's mode, and the device window not minimized and in its rectangle.
#[test]
fn nr_t15_refused_reset_of_an_operational_fullscreen_device() {
    if !crate::com::executor_or_skip("nr_t15_refused_reset_of_an_operational_fullscreen_device") {
        return;
    }
    let before = size();
    let app = {
        let other = window();
        let p = wndproc_value(other, None);
        destroy(other);
        p
    };
    let (dev, h) = device9(fullscreen, 0);
    let at = window_rect(h);
    let mut pp = D3DPRESENT_PARAMETERS {
        SwapEffect: D3DSWAPEFFECT(0),
        ..fullscreen(h)
    };
    assert_eq!(reset(&dev, &mut pp), INVALID, "NR-T15");
    assert_eq!(tcl(&dev), NOT_RESET);
    assert_eq!(wndproc_value(h, None), app, "NR-1c: no longer watched");
    assert_eq!(size(), before, "NR-1c (e)");
    assert!(!iconic(h));
    assert_eq!(window_rect(h), at);
    drop(dev);
    destroy(h);
}

/// NR-T16 (NR-2): after FALSE, a Reset with swap effect 0 returns D3DERR_DEVICELOST, and the next
/// Reset with good fullscreen parameters succeeds with no TRUE between.
#[test]
fn nr_t16_refused_reset_of_a_lost_device() {
    if !crate::com::executor_or_skip("nr_t16_refused_reset_of_a_lost_device") {
        return;
    }
    let (dev, h) = device9(fullscreen, 0);
    activate_app(h, false);
    let mut pp = D3DPRESENT_PARAMETERS {
        SwapEffect: D3DSWAPEFFECT(0),
        ..fullscreen(h)
    };
    assert_eq!(reset(&dev, &mut pp), LOST, "NR-2");
    assert_eq!(reset(&dev, &mut fullscreen(h)), OK, "NR-T16");
    assert_eq!(tcl(&dev), OK);
    drop(dev);
    destroy(h);
}

/// NF-T10 (NF-4a; NL-T's setup with a separate device window whose procedure sends
/// WM_ACTIVATEAPP FALSE to the focus window on its first WM_STYLECHANGING of the call): a ResetEx
/// of a fullscreen Direct3D 9Ex device to another fullscreen size returns D3D_OK, the display is
/// in the new size and CheckDeviceState on the device window answers D3D_OK; the same Reset on a
/// Direct3D 9 device that was operational returns D3DERR_DEVICELOST, TestCooperativeLevel then
/// returns D3DERR_DEVICENOTRESET, the display is in the desktop's mode, and the next Reset
/// succeeds and puts the display in the new size.
#[test]
fn nf_t10_deactivation_while_the_reset_restyles() {
    if !crate::com::executor_or_skip("nf_t10_deactivation_while_the_reset_restyles") {
        return;
    }
    let before = size();
    let (focus, window) = (window(), window());
    let arm = || {
        ON_STYLECHANGING.with(|s| s.set(true));
        TRIGGER.with(|t| t.set((window.0 as usize, focus.0 as usize)));
    };
    let disarm = || {
        TRIGGER.with(|t| t.set((0, 0)));
        ON_STYLECHANGING.with(|s| s.set(false));
    };
    let mode_800 = || D3DDISPLAYMODEEX {
        Width: 800,
        Height: 600,
        ..mode_640()
    };
    let mut pp = fullscreen(window);
    let mut ex = None;
    // SAFETY: plain COM calls with live structures.
    unsafe {
        d3d9ex()
            .CreateDeviceEx(0, HAL, focus, 0x20, &mut pp, &mut mode_640(), &mut ex)
            .unwrap();
        let ex = ex.unwrap();
        if refuses_800("nf_t10_deactivation_while_the_reset_restyles") {
            drop(ex);
            destroy(window);
            destroy(focus);
            return;
        }
        arm();
        let r = hr(ex.ResetEx(&mut fullscreen_800(window), &mut mode_800()));
        disarm();
        assert_eq!(r, OK, "NF-4a: Direct3D 9Ex");
        assert_eq!(size(), (800, 600), "the new size");
        assert_eq!(cds(&ex, window), OK);
    }
    let mut pp = fullscreen(window);
    let mut dev = None;
    // SAFETY: plain COM call.
    unsafe { d3d9().CreateDevice(0, HAL, focus, 0x20, &mut pp, &mut dev) }.unwrap();
    let dev = dev.unwrap();
    assert_eq!(tcl(&dev), OK);
    arm();
    let r = reset(&dev, &mut fullscreen_800(window));
    disarm();
    assert_eq!(r, LOST, "NF-4a: Direct3D 9");
    assert_eq!(tcl(&dev), NOT_RESET);
    assert_eq!(size(), before, "the desktop's mode");
    assert_eq!(reset(&dev, &mut fullscreen_800(window)), OK);
    assert_eq!(size(), (800, 600), "the new size");
    drop(dev);
    destroy(window);
    destroy(focus);
}

/// NL-T15 (NL-3 (7), Direct3D 9, a separate device window, an operational fullscreen device):
/// while the foreground window is none of the application's (the test's seam stands for a window
/// of another process), a TRUE at the focus window reaches the application's procedure as FALSE,
/// the device is lost and its window minimized; sent again to a minimized focus window (the
/// device window as the focus window) it reaches no procedure.
#[test]
fn nl_t15_true_without_the_foreground_device() {
    if !crate::com::executor_or_skip("nl_t15_true_without_the_foreground_device") {
        return;
    }
    let away = |h: HWND| {
        let elsewhere = std::process::id().wrapping_add(4);
        super::fs9::FOREGROUND_PROCESS.with(|f| f.set(Some(elsewhere)));
        activate_app(h, true);
        super::fs9::FOREGROUND_PROCESS.with(|f| f.set(None));
    };
    let (dev, focus, window) = device9_split(0);
    let (before_false, before_true) = (DEACTIVATED.with(Cell::get), ACTIVATED.with(Cell::get));
    away(focus);
    assert_eq!(
        DEACTIVATED.with(Cell::get),
        before_false + 1,
        "goes on as FALSE"
    );
    assert_eq!(ACTIVATED.with(Cell::get), before_true, "not as TRUE");
    assert_eq!(tcl(&dev), LOST);
    assert!(iconic(window));
    drop(dev);
    destroy(window);
    destroy(focus);
    let (dev, h) = device9(fullscreen, 0);
    activate_app(h, false);
    assert!(iconic(h));
    let (before_false, before_true) = (DEACTIVATED.with(Cell::get), ACTIVATED.with(Cell::get));
    away(h);
    assert_eq!(
        (DEACTIVATED.with(Cell::get), ACTIVATED.with(Cell::get)),
        (before_false, before_true),
        "NL-3 (5): no procedure"
    );
    drop(dev);
    destroy(h);
}

/// NL-T16 (NL-3 (5), Direct3D 9Ex, the device window as the focus window): after FALSE and then
/// TRUE, Present returns S_PRESENT_OCCLUDED, the window is still minimized, the application's
/// procedure has not received the TRUE, and ResetEx to fullscreen returns D3D_OK.
#[test]
fn nl_t16_direct3d9ex_true_at_a_minimized_focus_window() {
    if !crate::com::executor_or_skip("nl_t16_direct3d9ex_true_at_a_minimized_focus_window") {
        return;
    }
    let (ex, h) = device9ex(fullscreen);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    activate_app(h, false);
    let before = ACTIVATED.with(Cell::get);
    activate_app(h, true);
    assert_eq!(present(&dev), OCCLUDED, "NL-3 (5)");
    assert!(iconic(h));
    assert_eq!(ACTIVATED.with(Cell::get), before, "not passed on");
    let (mut pp, mut mode) = (fullscreen(h), mode_640());
    // SAFETY: plain COM call with live structures.
    let r = hr(unsafe { ex.ResetEx(&mut pp, &mut mode) });
    assert_eq!(r, OK);
    drop((dev, ex));
    destroy(h);
}

/// NL-T18 (NL-2's Reset sentence, WIN run 24; Direct3D 9Ex, the device window as the focus
/// window, a fullscreen device): Reset to windowed, then to fullscreen, then WM_ACTIVATEAPP FALSE,
/// then Reset to fullscreen give, after each step, the answers of the same sequence with ResetEx
/// on a second device: mode-changed after going windowed, S_OK in the fullscreen mode after going
/// fullscreen, occluded in the desktop's mode with the window minimized after the FALSE, and S_OK
/// in the fullscreen mode after the last call.
#[test]
fn nl_t18_reset_as_reset_ex_on_direct3d9ex() {
    if !crate::com::executor_or_skip("nl_t18_reset_as_reset_ex_on_direct3d9ex") {
        return;
    }
    type Answers = (i32, i32, i32, i32, i32, (u32, u32), bool);
    let before = size();
    let run = |reset_ex: bool| -> Vec<Answers> {
        let (ex, h) = device9ex(fullscreen);
        let dev: IDirect3DDevice9 = ex.cast().unwrap();
        let other = window();
        let call = |pp: &mut D3DPRESENT_PARAMETERS| -> i32 {
            if !reset_ex {
                return reset(&dev, pp);
            }
            let mut mode = mode_640();
            let m: *mut D3DDISPLAYMODEEX = if pp.Windowed.as_bool() {
                null_mut()
            } else {
                &mut mode
            };
            // SAFETY: plain COM call with live structures or NULL.
            hr(unsafe { ex.ResetEx(pp, m) })
        };
        let answers = || -> Answers {
            (
                tcl(&dev),
                present(&dev),
                cds(&ex, HWND::default()),
                cds(&ex, h),
                cds(&ex, other),
                size(),
                iconic(h),
            )
        };
        let mut seen = Vec::new();
        assert_eq!(call(&mut windowed(h)), OK);
        seen.push(answers());
        assert_eq!(call(&mut fullscreen(h)), OK);
        seen.push(answers());
        activate_app(h, false);
        seen.push(answers());
        assert_eq!(call(&mut fullscreen(h)), OK);
        seen.push(answers());
        drop((dev, ex));
        destroy(other);
        destroy(h);
        seen
    };
    let with_reset_ex = run(true);
    assert_eq!(run(false), with_reset_ex, "NL-T18: Reset as ResetEx");
    const MODE_CHANGED: i32 = 0x0876_0877;
    let [gone_windowed, full, away, back]: [Answers; 4] = with_reset_ex.try_into().unwrap();
    assert_eq!(
        (
            gone_windowed.1,
            gone_windowed.2,
            gone_windowed.3,
            gone_windowed.4
        ),
        (MODE_CHANGED, MODE_CHANGED, MODE_CHANGED, MODE_CHANGED),
        "after going windowed (NL-5a)"
    );
    assert_eq!(
        (full.1, full.3, full.5),
        (OK, OK, (640, 480)),
        "after going fullscreen"
    );
    assert_eq!(
        (away.1, away.3, away.5, away.6),
        (OCCLUDED, OCCLUDED, before, true),
        "after the FALSE"
    );
    assert_eq!(
        (back.0, back.1, back.3, back.5, back.6),
        (OK, OK, OK, (640, 480), true),
        "after the last call: NF-4 (5) leaves the focus window minimized"
    );
}

thread_local! {
    /// NL-T18b: the window whose first message [`top_proc`] answers with WM_ACTIVATEAPP FALSE,
    /// once (0: not armed), and the procedure it passes on to.
    static TOP_TRIGGER: Cell<usize> = const { Cell::new(0) };
    static TOP_NEXT: Cell<isize> = const { Cell::new(0) };
}

/// An application's procedure set on top of the watch (NL-T18b).
unsafe extern "system" fn top_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if TOP_TRIGGER.with(Cell::get) == h.0 as usize {
        TOP_TRIGGER.with(|t| t.set(0));
        activate_app(h, false);
    }
    // SAFETY: the procedure value this one replaced.
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(TOP_NEXT.with(Cell::get)),
            h,
            m,
            w,
            l,
        )
    }
}

/// NL-T18a (NF-4 (5) as amended 13 Nov 2026; WIN, runs 10 to 24, step C4's reset-back) and
/// NL-T18b (NF-4a as amended, NEEDS-SOURCE, retained) on NL-T18's kind of device, Direct3D 9Ex
/// with the device window as the focus window. NL-T18a: after NL-T18's sequence, a TRUE (withheld,
/// NL-3 (5)) and a further ResetEx to fullscreen leave the window minimized, with Present S_OK.
/// NL-T18b: on such a device, operational in the fullscreen mode, a FALSE sent from inside the
/// window's first message of a ResetEx to another fullscreen size: D3D_OK, the display in that
/// size's mode, Present S_OK and the window minimized.
#[test]
fn nl_t18a_t18b_later_calls_leave_the_focus_window_minimized() {
    if !crate::com::executor_or_skip("nl_t18a_t18b_later_calls_leave_the_focus_window_minimized") {
        return;
    }
    let reset_ex = |ex: &IDirect3DDevice9Ex, pp: &mut D3DPRESENT_PARAMETERS| -> i32 {
        let mut mode = D3DDISPLAYMODEEX {
            Width: pp.BackBufferWidth,
            Height: pp.BackBufferHeight,
            ..mode_640()
        };
        let m: *mut D3DDISPLAYMODEEX = if pp.Windowed.as_bool() {
            null_mut()
        } else {
            &mut mode
        };
        // SAFETY: plain COM call with live structures or NULL.
        hr(unsafe { ex.ResetEx(pp, m) })
    };
    let (ex, h) = device9ex(fullscreen);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    assert_eq!(reset_ex(&ex, &mut windowed(h)), OK);
    assert_eq!(reset_ex(&ex, &mut fullscreen(h)), OK);
    activate_app(h, false);
    assert_eq!(reset_ex(&ex, &mut fullscreen(h)), OK);
    assert!(iconic(h), "NL-T18's last state");
    activate_app(h, true);
    assert!(iconic(h), "NL-3 (5): withheld");
    assert_eq!(reset_ex(&ex, &mut fullscreen(h)), OK);
    assert_eq!(
        (present(&dev), size(), iconic(h)),
        (OK, (640, 480), true),
        "NL-T18a: still minimized"
    );
    drop((dev, ex));
    destroy(h);

    let (ex, h) = device9ex(fullscreen);
    let dev: IDirect3DDevice9 = ex.cast().unwrap();
    assert_eq!((present(&dev), iconic(h)), (OK, false));
    if refuses_800("nl_t18a_t18b_later_calls_leave_the_focus_window_minimized") {
        drop((dev, ex));
        destroy(h);
        return;
    }
    TOP_TRIGGER.with(|t| t.set(h.0 as usize));
    TOP_NEXT.with(|n| n.set(wndproc_value(h, Some(top_proc as *const () as isize))));
    assert_eq!(reset_ex(&ex, &mut fullscreen_800(h)), OK, "NL-T18b: D3D_OK");
    assert_eq!(TOP_TRIGGER.with(|t| t.replace(0)), 0, "the FALSE was sent");
    wndproc_value(h, Some(TOP_NEXT.with(Cell::get)));
    assert_eq!(
        (present(&dev), size(), iconic(h)),
        (OK, (800, 600), true),
        "NL-T18b: the call's mode, the window minimized"
    );
    drop((dev, ex));
    destroy(h);
}

/// F8-1 on Direct3D 9 (32-bit build): CreateDevice and Reset load x87 control word 0x7F unless
/// the device was made with D3DCREATE_FPU_PRESERVE (MISMATCH-CPU).
#[cfg(target_arch = "x86")]
#[test]
fn f8_1_d3d9_create_device_and_reset_set_the_fpu_unless_preserved() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "f8_1_d3d9_create_device_and_reset_set_the_fpu_unless_preserved",
    ) {
        return;
    }
    std::thread::spawn(|| {
        let words = || {
            let mut cw = 0u16;
            // SAFETY: stores this thread's x87 control word into a local.
            unsafe {
                std::arch::asm!(
                    "fnstcw word ptr [{c}]",
                    c = in(reg) &mut cw,
                    options(nostack, preserves_flags)
                )
            };
            cw & 0x1F3F
        };
        let set = |cw: u16| {
            // SAFETY: this thread's x87 control word, pending exceptions cleared first.
            unsafe {
                std::arch::asm!(
                    "fnclex",
                    "fldcw word ptr [{c}]",
                    c = in(reg) &cw,
                    options(nostack, preserves_flags, readonly)
                )
            };
        };
        for (flags, want) in [(0, 0x003F), (0x2, 0x023F)] {
            set(0x027F);
            let (dev, h) = device9(windowed, flags);
            assert_eq!(words(), want, "CreateDevice, flags {flags:#x}");
            set(0x027F);
            let mut pp = windowed(h);
            // SAFETY: plain COM call.
            unsafe { dev.Reset(&mut pp) }.unwrap();
            assert_eq!(words(), want, "Reset, flags {flags:#x}");
            drop(dev);
            // SAFETY: our window.
            let _ = unsafe { DestroyWindow(h) };
        }
        set(0x027F);
    })
    .join()
    .unwrap();
}

/// The executor removed the device (`VMMATE_GPU_REMOVE_LATCH`):
/// Direct3D 9 stays lost (Present, TestCooperativeLevel, and a Reset that fails without
/// changing anything), Direct3D 9Ex answers D3DERR_DEVICEHUNG to PresentEx, CheckDeviceState and
/// ResetEx; once the executor has not removed it, the same calls succeed again.
#[test]
fn removed_devices_stay_lost_through_reset() {
    if !crate::com::executor_or_skip("removed_devices_stay_lost_through_reset") {
        return;
    }
    const HUNG: i32 = 0x8876_0874_u32 as i32;
    struct Removed;
    impl Drop for Removed {
        fn drop(&mut self) {
            REMOVED_FOR_TEST.with(|c| c.set(false));
        }
    }
    let (dev, h) = device9(windowed, 0);
    let (ex, hx) = device9ex(windowed);
    let removed = Removed;
    REMOVED_FOR_TEST.with(|c| c.set(true));
    assert_eq!(present(&dev), LOST);
    assert_eq!(tcl(&dev), LOST);
    let mut pp = windowed(h);
    assert_eq!(reset(&dev, &mut pp), LOST);
    assert_eq!(present(&dev), LOST, "a Reset does not bring it back");
    assert_eq!(tcl(&dev), LOST, "never not reset");
    assert_eq!(present(&ex), HUNG);
    assert_eq!(cds(&ex, hx), HUNG);
    let mut ppx = windowed(hx);
    // SAFETY: plain COM call with a live structure; windowed, no mode.
    assert_eq!(hr(unsafe { ex.ResetEx(&mut ppx, null_mut()) }), HUNG);
    drop(removed);
    assert_eq!(present(&dev), OK);
    assert_eq!(tcl(&dev), OK);
    assert_eq!(present(&ex), OK);
    drop((dev, ex));
    destroy(h);
    destroy(hx);
}
