//! DXGI fullscreen on the virtual display (Windows target; run under Wine with
//! scripts/d3d-wine-tests.py): the window's styles in and out of fullscreen, the window
//! restored when a fullscreen swap chain is released, and a SetFullscreenState from
//! another thread while one is changing the window (queued, applied before the outer call
//! returns).

use super::release_tests::device;
use super::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWL_STYLE, GetClientRect,
    GetWindowLongW, GetWindowRect, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_WINDOWPOSCHANGED, WNDCLASSW, WS_BORDER, WS_CHILD, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME,
    WS_EX_STATICEDGE, WS_EX_TOPMOST, WS_EX_WINDOWEDGE, WS_POPUP,
};
use windows::core::w;

const STYLE: u32 = 0x00C0_0000 | 0x0008_0000 | 0x0004_0000 | 0x0002_0000 | 0x0001_0000; // caption, sysmenu, thickframe, min/max

/// The swap chain the window procedure acts on (cross-thread test), and whether it should.
static SC: AtomicUsize = AtomicUsize::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
static OTHER_HR: AtomicU32 = AtomicU32::new(u32::MAX);

/// During the outer SetFullscreenState's window changes, another thread asks for
/// windowed, and this procedure waits for that call to return (it must not wait for us).
unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_WINDOWPOSCHANGED && ARMED.swap(false, Ordering::SeqCst) {
        let sc = SC.load(Ordering::SeqCst);
        let t = std::thread::spawn(move || {
            let p = sc as *mut c_void;
            // SAFETY: the test thread's reference keeps the swap chain.
            let s = unsafe { IDXGISwapChain::from_raw_borrowed(&p) }.unwrap();
            // SAFETY: plain COM call.
            let hr = unsafe { s.SetFullscreenState(false, None) };
            OTHER_HR.store(
                hr.map_or_else(|e| e.code().0 as u32, |_| 0),
                Ordering::SeqCst,
            );
        });
        t.join().expect("the other thread's call returned");
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_fs_test"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_fs_test"),
            w!("fs"),
            WINDOW_STYLE(STYLE | 0x1000_0000), // visible
            10,
            20,
            400,
            300,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window")
}

fn swap_chain_with(
    dev: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
    flags: u32,
) -> IDXGISwapChain {
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    let f = unsafe { IDXGIFactory::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: hwnd,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: flags,
    };
    let mut sc = None;
    // SAFETY: plain COM call.
    unsafe { f.CreateSwapChain(dev, &desc, &mut sc) }
        .ok()
        .unwrap();
    sc.unwrap()
}

fn swap_chain(dev: &ID3D11Device, hwnd: HWND) -> IDXGISwapChain {
    swap_chain_with(dev, hwnd, 320, 240, 0)
}

fn styles(h: HWND) -> (u32, u32, RECT) {
    let mut r = RECT::default();
    // SAFETY: plain calls on our window.
    unsafe {
        let _ = GetWindowRect(h, &mut r);
        (
            GetWindowLongW(h, GWL_STYLE) as u32,
            GetWindowLongW(h, GWL_EXSTYLE) as u32,
            r,
        )
    }
}

fn is_fullscreen(sc: &IDXGISwapChain) -> bool {
    let mut on = BOOL(0);
    // SAFETY: plain COM call.
    unsafe { sc.GetFullscreenState(Some(&mut on), None) }.unwrap();
    on.as_bool()
}

#[test]
fn fullscreen_styles_and_back() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("fullscreen_styles_and_back") {
        return;
    }
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let (style, exstyle, rect) = styles(h);
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    let (fs, fex, _) = styles(h);
    let ex_edges =
        WS_EX_DLGMODALFRAME.0 | WS_EX_WINDOWEDGE.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0;
    assert_eq!(
        fs,
        (style | WS_POPUP.0) & !STYLE,
        "fullscreen popup style without frame: {fs:#x}"
    );
    assert_eq!(
        fex,
        (exstyle & !ex_edges) | WS_EX_TOPMOST.0,
        "topmost, no edges: {fex:#x}"
    );
    assert!(is_fullscreen(&sc));
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    assert_eq!(styles(h), (style, exstyle, rect), "the window as before");
    assert!(!is_fullscreen(&sc));
    drop(sc);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

#[test]
fn fullscreen_style_helpers_preserve_child_and_non_edge_exstyles() {
    assert_eq!(
        fullscreen::fullscreen_style(0x16cf_0000) as u32,
        0x9600_0000
    );
    assert_eq!(
        fullscreen::fullscreen_style(0x56cf_0000) as u32,
        0x5600_0000
    );
    assert_eq!(
        fullscreen::fullscreen_style((WS_CHILD.0 | WS_BORDER.0) as i32) as u32,
        WS_CHILD.0
    );
    assert_eq!(
        fullscreen::fullscreen_style((WS_CHILD.0 | WS_BORDER.0 | STYLE) as i32) as u32,
        WS_CHILD.0
    );
    assert_eq!(
        fullscreen::fullscreen_style((WS_CHILD.0 | WS_BORDER.0 | STYLE) as i32) as u32 & WS_POPUP.0,
        0
    );
    assert_eq!(
        fullscreen::fullscreen_style((WS_CHILD.0 | WS_POPUP.0 | WS_BORDER.0 | STYLE) as i32) as u32,
        WS_CHILD.0
    );
    assert_eq!(fullscreen::fullscreen_exstyle(0x0802_0309), 0x0800_0008);
    assert_eq!(
        fullscreen::fullscreen_exstyle(0x0002_0000 | 0x0400 | 0x0200 | 0x0100 | 0x0080 | 0x0001),
        0x0480
    );
}

struct ScopedWindow(HWND);
impl Drop for ScopedWindow {
    fn drop(&mut self) {
        // SAFETY: our window.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[test]
fn fullscreen_child_window_strips_frame_without_popup_and_restores() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "fullscreen_child_window_strips_frame_without_popup_and_restores",
    ) {
        return;
    }
    let (dev, _ctx) = device();
    let parent = ScopedWindow(window());
    let ex_edges =
        WS_EX_DLGMODALFRAME.0 | WS_EX_WINDOWEDGE.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0;
    for child_style in [
        WS_CHILD.0 | WS_BORDER.0 | 0x1000_0000,
        WS_CHILD.0 | WS_BORDER.0 | STYLE | 0x1000_0000,
    ] {
        // SAFETY: plain call; parent and class are valid.
        let child = ScopedWindow(
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("vmmate_fs_test"),
                    w!("child"),
                    WINDOW_STYLE(child_style),
                    10,
                    20,
                    200,
                    150,
                    Some(parent.0),
                    None,
                    None,
                    None,
                )
            }
            .expect("child window"),
        );
        let sc = swap_chain(&dev, child.0);
        let (style, exstyle, rect) = styles(child.0);
        // SAFETY: plain COM call.
        unsafe { sc.SetFullscreenState(true, None) }.unwrap();
        let (fs, fex, frect) = styles(child.0);
        let mut client = RECT::default();
        // SAFETY: plain call on our window.
        unsafe { GetClientRect(child.0, &mut client) }.unwrap();
        assert_eq!(
            fs,
            style & !(STYLE | WS_POPUP.0),
            "child frame stripped without WS_POPUP: {fs:#x}"
        );
        assert_eq!(fs & (WS_BORDER.0 | STYLE), 0, "frame bits cleared: {fs:#x}");
        assert_ne!(fs & WS_CHILD.0, 0, "WS_CHILD preserved: {fs:#x}");
        assert_eq!(fs & WS_POPUP.0, 0, "no WS_POPUP on child: {fs:#x}");
        assert_eq!(fex, exstyle & !ex_edges, "child edges stripped: {fex:#x}");
        assert_eq!(fex & WS_EX_TOPMOST.0, 0, "child not topmost: {fex:#x}");
        assert_eq!(
            (client.right - client.left, client.bottom - client.top),
            (frect.right - frect.left, frect.bottom - frect.top),
            "child client area equals outer size in fullscreen"
        );
        assert!(is_fullscreen(&sc));
        // SAFETY: plain COM call.
        unsafe { sc.SetFullscreenState(false, None) }.unwrap();
        let (rstyle, rexstyle, rrect) = styles(child.0);
        assert_eq!(
            (rstyle, rexstyle),
            (style, exstyle),
            "child styles restored"
        );
        assert_eq!(
            (rrect.right - rrect.left, rrect.bottom - rrect.top),
            (rect.right - rect.left, rect.bottom - rect.top),
            "child size restored"
        );
        assert!(!is_fullscreen(&sc));
        drop(sc);
    }
}

#[test]
fn releasing_a_fullscreen_swap_chain_restores_the_window() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("releasing_a_fullscreen_swap_chain_restores_the_window") {
        return;
    }
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let before = styles(h);
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert_ne!(styles(h), before);
    drop(sc);
    assert_eq!(styles(h), before, "styles and rect back");
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

#[test]
fn another_threads_request_during_a_change_is_applied() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("another_threads_request_during_a_change_is_applied") {
        return;
    }
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let before = styles(h);
    SC.store(sc.as_raw() as usize, Ordering::SeqCst);
    OTHER_HR.store(u32::MAX, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    // the window procedure (this thread) runs another thread's SetFullscreenState(FALSE)
    // to completion in the middle of this call
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert!(!ARMED.load(Ordering::SeqCst), "the window procedure ran");
    assert_eq!(
        OTHER_HR.load(Ordering::SeqCst),
        0,
        "the other call returned S_OK"
    );
    assert!(!is_fullscreen(&sc), "the later request won");
    assert_eq!(styles(h), before);
    drop(sc);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

/// Releases the swap chain on another thread while this (the window's) thread either
/// pumps its messages or is blocked; returns the window's styles and rect afterwards.
fn release_elsewhere(pump: bool) -> ((u32, u32, RECT), (u32, u32, RECT), std::time::Duration) {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let before = styles(h);
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    let raw = sc.into_raw() as usize;
    let t0 = std::time::Instant::now();
    let t = std::thread::spawn(move || {
        // SAFETY: the reference handed over; its release is the swap chain's last.
        drop(unsafe { IDXGISwapChain::from_raw(raw as *mut c_void) });
    });
    if pump {
        while !t.is_finished() {
            let mut m = MSG::default();
            // SAFETY: this thread's message queue.
            unsafe {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    t.join().expect("the release returned");
    let took = t0.elapsed();
    // let asynchronous window changes land
    let mut m = MSG::default();
    for _ in 0..50 {
        // SAFETY: this thread's message queue.
        unsafe {
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let after = styles(h);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
    (before, after, took)
}

#[test]
fn released_on_another_thread_restores_when_the_window_thread_answers() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "released_on_another_thread_restores_when_the_window_thread_answers",
    ) {
        return;
    }
    let (before, after, _) = release_elsewhere(true);
    assert_eq!(after, before, "styles and rect back");
}

#[test]
fn released_on_another_thread_does_not_wait_for_a_blocked_window_thread() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "released_on_another_thread_does_not_wait_for_a_blocked_window_thread",
    ) {
        return;
    }
    let (before, after, took) = release_elsewhere(false);
    // the release returns after its bounded wait; the window is restored once its thread
    // handles its messages again
    assert!(
        took < std::time::Duration::from_secs(2),
        "bounded: {took:?}"
    );
    assert_eq!(after, before, "restored after the window thread pumped");
}

/// Leaving fullscreen from another thread while the window's thread does not answer leaves
/// the restore pending; going fullscreen again meanwhile takes it over (saving the
/// window's own values, not the fullscreen ones it still shows), so leaving again later
/// restores the window as the app had it.
#[test]
fn a_pending_restore_is_taken_over_by_the_next_transition() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("a_pending_restore_is_taken_over_by_the_next_transition") {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let before = styles(h);
    let pump_on = Arc::new(AtomicBool::new(true));
    let step = Arc::new(AtomicU32::new(0));
    let raw = sc.as_raw() as usize;
    let (p2, s2) = (pump_on.clone(), step.clone());
    let t = std::thread::spawn(move || {
        let p = raw as *mut c_void;
        // SAFETY: the test thread's reference keeps the swap chain.
        let s = unsafe { IDXGISwapChain::from_raw_borrowed(&p) }.unwrap();
        // SAFETY: plain COM calls.
        unsafe {
            s.SetFullscreenState(true, None).unwrap();
            // the window's thread stops answering: this restore stays pending
            p2.store(false, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(50));
            s.SetFullscreenState(false, None).unwrap();
            // answering again, fullscreen again: takes the pending restore over
            p2.store(true, Ordering::SeqCst);
            s.SetFullscreenState(true, None).unwrap();
            s.SetFullscreenState(false, None).unwrap();
        }
        s2.store(1, Ordering::SeqCst);
    });
    while step.load(Ordering::SeqCst) == 0 {
        if pump_on.load(Ordering::SeqCst) {
            let mut m = MSG::default();
            // SAFETY: this thread's message queue.
            unsafe {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    t.join().expect("no panic");
    // let the last window calls land
    for _ in 0..50 {
        let mut m = MSG::default();
        // SAFETY: this thread's message queue.
        unsafe {
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(styles(h), before, "the window as the app had it");
    drop(sc);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

/// The window's own thread goes fullscreen while a restore from another thread is blocked
/// sending it a window call: the take-over lets that call land first (handling its sent
/// messages), so the window ends fullscreen-styled, not with the late windowed style over
/// it; going windowed again on the window's thread then restores the app's window.
#[test]
fn a_take_over_on_the_window_thread_lets_a_blocked_call_land_first() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "a_take_over_on_the_window_thread_lets_a_blocked_call_land_first",
    ) {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let pump = |ms: u32| {
        for _ in 0..ms / 2 {
            let mut m = MSG::default();
            // SAFETY: this thread's message queue.
            unsafe {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain(&dev, h);
    let before = styles(h);
    // SAFETY: plain COM call (the window's own thread).
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    let full = styles(h);
    // another thread leaves fullscreen while this one does not handle messages: its
    // restore's first window call stays blocked, sent to this thread
    let raw = sc.as_raw() as usize;
    std::thread::spawn(move || {
        let p = raw as *mut c_void;
        // SAFETY: the test thread's reference keeps the swap chain.
        let s = unsafe { IDXGISwapChain::from_raw_borrowed(&p) }.unwrap();
        // SAFETY: plain COM call.
        unsafe { s.SetFullscreenState(false, None) }.unwrap();
    })
    .join()
    .expect("returned (bounded wait)");
    // fullscreen again on the window's own thread
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    pump(100);
    let now = styles(h);
    assert_eq!(
        (now.0, now.1),
        (full.0, full.1),
        "fullscreen styles, not the late windowed ones"
    );
    // and windowed again on the window's thread: the app's window
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    pump(100);
    assert_eq!(styles(h), before);
    drop(sc);
    // SAFETY: our window.
    unsafe { DestroyWindow(h) }.unwrap();
}

#[test]
fn destroying_window_before_release_restores_mode() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("destroying_window_before_release_restores_mode") {
        return;
    }
    let before = (sysmodes::current().width, sysmodes::current().height);
    let modes = crate::modes::of_depth(&sysmodes::all(), 32);
    let target = modes
        .iter()
        .find(|m| (m.width, m.height) == (640, 480) && (m.width, m.height) != before)
        .or_else(|| modes.iter().find(|m| (m.width, m.height) != before))
        .copied()
        .expect("at least one 32 bpp display mode different from the current mode");
    let (dev, _ctx) = device();
    let h = window();
    let sc = swap_chain_with(
        &dev,
        h,
        target.width,
        target.height,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    );
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    let cur = sysmodes::current();
    assert_eq!(
        (cur.width, cur.height),
        (target.width, target.height),
        "mode switched on fullscreen entry"
    );
    // SAFETY: our test window.
    unsafe { DestroyWindow(h) }.unwrap();
    drop(sc);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < until {
        let now = sysmodes::current();
        if (now.width, now.height) == before {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let now = sysmodes::current();
    assert_eq!(
        (now.width, now.height),
        before,
        "display mode restored after DestroyWindow and Release"
    );
}

#[test]
fn create_device_and_swap_chain_failed_swap_chain_releases_context_and_clears_outs() {
    let _devices = crate::com::test_devices::exclusive();
    let before = LIVE_DEVICES.load(Ordering::SeqCst);
    let h = window();
    let bad_desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 320,
            Height: 240,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 0,
        OutputWindow: h,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: 0,
    };
    let mut sc = std::ptr::dangling_mut::<c_void>();
    let mut dev = std::ptr::dangling_mut::<c_void>();
    let mut ctx = std::ptr::dangling_mut::<c_void>();
    // SAFETY: valid out pointers and swap chain desc; NULL adapter takes the common path.
    let hr = unsafe {
        D3D11CreateDeviceAndSwapChain(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &bad_desc,
            &mut sc,
            &mut dev,
            std::ptr::null_mut(),
            &mut ctx,
        )
    };
    // SAFETY: our test window.
    unsafe { DestroyWindow(h) }.unwrap();
    assert_eq!(hr, DXGI_ERROR_INVALID_CALL);
    assert!(sc.is_null(), "swapchain out cleared on failure");
    assert!(dev.is_null(), "device out cleared on failure");
    assert!(ctx.is_null(), "context out cleared on failure");
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        before,
        "device and context were both released (no leak)"
    );
}

#[test]
fn create_device_with_unsupported_levels_clears_outs() {
    let levels = [windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL(
        0xb100,
    )];
    let mut dev = std::ptr::dangling_mut::<c_void>();
    let mut ctx = std::ptr::dangling_mut::<c_void>();
    // SAFETY: a valid level list and out pointers; NULL adapter takes the common path.
    let hr = unsafe {
        crate::com::D3D11CreateDevice(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            levels.as_ptr(),
            1,
            7,
            &mut dev,
            std::ptr::null_mut(),
            &mut ctx,
        )
    };
    assert_eq!(hr, windows::Win32::Foundation::E_INVALIDARG);
    assert!(dev.is_null() && ctx.is_null(), "outs cleared on failure");
}
