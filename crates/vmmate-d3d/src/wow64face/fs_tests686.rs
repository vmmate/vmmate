//! i686 mock tests of the native DXGI fullscreen shims (`com::fs_w64`) against real Win32
//! windows and `wow64face::mock`: enter/leave, Release while fullscreen, cross-thread queueing,
//! ResizeTarget windowed and fullscreen, CreateSwapChain(Windowed=FALSE), lazy companion
//! lifetime, and `DXGI_DISPLAY` ordering before `IDXGIOutput::GetDesc`.

use super::mock;
use super::rt;
use super::tests686::Env;
use crate::com::{fs_w64, sysmodes};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use vmmate_d3d_w64abi as abi;
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOTIMPL, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Device1};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_INVALID_CALL, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH,
    DXGI_SWAP_EFFECT_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIFactory,
    IDXGISwapChain,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWL_STYLE, GetClientRect,
    GetWindowLongW, GetWindowRect, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_WINDOWPOSCHANGED, WNDCLASSW, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_STATICEDGE,
    WS_EX_TOPMOST, WS_EX_WINDOWEDGE, WS_POPUP,
};
use windows::core::w;
use windows_core::{BOOL, GUID, Interface, s};

const STYLE: u32 = 0x00C0_0000 | 0x0008_0000 | 0x0004_0000 | 0x0002_0000 | 0x0001_0000;
const EX_EDGES: u32 =
    WS_EX_DLGMODALFRAME.0 | WS_EX_WINDOWEDGE.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0;

static SC_PTR: AtomicUsize = AtomicUsize::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
static OTHER_HR: AtomicU32 = AtomicU32::new(u32::MAX);

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_WINDOWPOSCHANGED && ARMED.swap(false, Ordering::SeqCst) {
        let sc = SC_PTR.load(Ordering::SeqCst);
        let t = std::thread::spawn(move || {
            let p = sc as *mut c_void;
            // SAFETY: the test thread keeps the swap chain alive across this join.
            let s = unsafe { IDXGISwapChain::from_raw_borrowed(&p) }.unwrap();
            // SAFETY: plain COM call.
            let hr = unsafe { s.SetFullscreenState(false, None) };
            OTHER_HR.store(
                hr.map_or_else(|e| e.code().0 as u32, |_| 0),
                Ordering::SeqCst,
            );
        });
        t.join()
            .expect("second thread's SetFullscreenState returned");
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

struct ScopedWindow(HWND);
impl Drop for ScopedWindow {
    fn drop(&mut self) {
        // SAFETY: our test window.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn window() -> ScopedWindow {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_w64_fs_test"),
            ..Default::default()
        };
        // SAFETY: static class registration.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call.
    let h = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_w64_fs_test"),
            w!("w64fs"),
            WINDOW_STYLE(STYLE | 0x1000_0000),
            12,
            24,
            400,
            300,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window");
    ScopedWindow(h)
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

fn native_factory_and_device() -> (IDXGIFactory, ID3D11Device) {
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory::IID, &mut f) }
        .ok()
        .unwrap();
    // SAFETY: native factory reference.
    let f = unsafe { IDXGIFactory::from_raw(f) };
    let (mut d, mut c, mut l) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        Default::default(),
    );
    // SAFETY: out pointers.
    unsafe {
        crate::com::D3D11CreateDevice(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &mut d,
            &mut l,
            &mut c,
        )
    }
    .ok()
    .unwrap();
    // SAFETY: native device reference.
    let dev = unsafe { ID3D11Device::from_raw(d) };
    // SAFETY: native context reference.
    let _ctx = unsafe { windows_core::IUnknown::from_raw(c) };
    (f, dev)
}

fn make_swapchain(
    f: &IDXGIFactory,
    dev: &ID3D11Device,
    hwnd: HWND,
    windowed: bool,
    flags: u32,
) -> IDXGISwapChain {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 640,
            Height: 480,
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
        Windowed: windowed.into(),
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

fn make_device_and_swapchain(
    adapter: Option<&IDXGIAdapter>,
    hwnd: HWND,
    windowed: bool,
    flags: u32,
) -> (IDXGISwapChain, ID3D11Device, windows_core::IUnknown) {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 640,
            Height: 480,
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
        Windowed: windowed.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: flags,
    };
    let (mut sc, mut dev, mut ctx, mut level) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        Default::default(),
    );
    let (adapter_raw, driver) = match adapter {
        Some(a) => (a.as_raw(), D3D_DRIVER_TYPE_UNKNOWN),
        None => (std::ptr::null_mut(), D3D_DRIVER_TYPE_HARDWARE),
    };
    // SAFETY: out pointers and our own swap chain description.
    unsafe {
        crate::com::D3D11CreateDeviceAndSwapChain(
            adapter_raw,
            driver,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &desc,
            &mut sc,
            &mut dev,
            &mut level,
            &mut ctx,
        )
    }
    .ok()
    .unwrap();
    // SAFETY: swap chain, device and context references returned by the call.
    unsafe {
        (
            IDXGISwapChain::from_raw(sc),
            ID3D11Device::from_raw(dev),
            windows_core::IUnknown::from_raw(ctx),
        )
    }
}

fn is_fullscreen(sc: &IDXGISwapChain) -> bool {
    let mut on = BOOL(0);
    // SAFETY: plain COM call.
    unsafe { sc.GetFullscreenState(Some(&mut on), None) }.unwrap();
    on.as_bool()
}

struct ModeOkGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}
impl ModeOkGuard {
    fn enable() -> Self {
        let _lock = sysmodes::TEST_MODE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sysmodes::TEST_SET_FAIL.store(false, Ordering::SeqCst);
        sysmodes::TEST_MODE_OK.store(true, Ordering::SeqCst);
        Self { _lock }
    }
}
impl Drop for ModeOkGuard {
    fn drop(&mut self) {
        sysmodes::TEST_MODE_OK.store(false, Ordering::SeqCst);
        sysmodes::TEST_SET_FAIL.store(false, Ordering::SeqCst);
    }
}

#[test]
fn enter_and_leave_change_and_restore_window() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    assert_eq!(fs_w64::live_count(), 0);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(&f, &dev, w.0, true, 0);
    assert_eq!(
        fs_w64::live_count(),
        0,
        "a windowed swap chain never creates a companion"
    );
    let (style, exstyle, rect) = styles(w.0);
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert_eq!(fs_w64::live_count(), 1);
    let (fs, fex, frect) = styles(w.0);
    assert_eq!(fs, (style | WS_POPUP.0) & !STYLE);
    assert_eq!(fex, (exstyle & !EX_EDGES) | WS_EX_TOPMOST.0);
    assert_eq!(
        (frect.left, frect.top, frect.right, frect.bottom),
        (0, 0, 800, 600)
    );
    assert!(is_fullscreen(&sc));
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    assert_eq!(styles(w.0), (style, exstyle, rect));
    assert!(!is_fullscreen(&sc));
    drop(sc);
    assert_eq!(
        fs_w64::live_count(),
        0,
        "no companion is left after the last Release"
    );
}

#[test]
fn windowed_swapchain_never_creates_companion() {
    let _e = Env::new();
    assert_eq!(fs_w64::live_count(), 0);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(&f, &dev, w.0, true, 0);
    assert!(!is_fullscreen(&sc));
    assert_eq!(fs_w64::live_count(), 0);
    drop(sc);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn release_while_fullscreen_restores_window() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    assert_eq!(fs_w64::live_count(), 0);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(&f, &dev, w.0, true, 0);
    let before = styles(w.0);
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert_ne!(styles(w.0), before);
    assert_eq!(fs_w64::live_count(), 1);
    drop(sc);
    assert_eq!(styles(w.0), before, "styles, exstyle and rect restored");
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn second_threads_request_during_change_is_applied() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(&f, &dev, w.0, true, 0);
    let before = styles(w.0);
    SC_PTR.store(sc.as_raw() as usize, Ordering::SeqCst);
    OTHER_HR.store(u32::MAX, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    // SAFETY: plain COM call; wndproc runs a second thread's SetFullscreenState(FALSE) mid-call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert!(!ARMED.load(Ordering::SeqCst), "the window procedure ran");
    assert_eq!(OTHER_HR.load(Ordering::SeqCst), 0);
    assert!(!is_fullscreen(&sc), "the later request won");
    assert_eq!(styles(w.0), before);
    drop(sc);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn resize_target_windowed_and_fullscreen() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(&f, &dev, w.0, true, 0);
    let mode = DXGI_MODE_DESC {
        Width: 480,
        Height: 360,
        RefreshRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ..Default::default()
    };
    // SAFETY: plain COM call (windowed).
    unsafe { sc.ResizeTarget(&mode) }.unwrap();
    let mut client = RECT::default();
    // SAFETY: plain call on our window.
    unsafe { GetClientRect(w.0, &mut client) }.unwrap();
    assert_eq!(
        (client.right - client.left, client.bottom - client.top),
        (480, 360)
    );
    // SAFETY: plain COM call (enter fullscreen, then ResizeTarget with a new output rect).
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    *mock::OUTPUT_SIZE.lock().unwrap() = (1024, 768);
    let mode_fs = DXGI_MODE_DESC {
        Width: 1024,
        Height: 768,
        ..mode
    };
    // SAFETY: plain COM call.
    unsafe { sc.ResizeTarget(&mode_fs) }.unwrap();
    let (_, _, r) = styles(w.0);
    assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1024, 768));
    drop(sc);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn create_swap_chain_windowed_false_enters_fullscreen() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let before = styles(w.0);
    let sc = make_swapchain(&f, &dev, w.0, false, 0);
    assert!(is_fullscreen(&sc));
    let (fs, fex, frect) = styles(w.0);
    assert_eq!(fs, (before.0 | WS_POPUP.0) & !STYLE);
    assert_eq!(fex, (before.1 & !EX_EDGES) | WS_EX_TOPMOST.0);
    assert_eq!(
        (frect.left, frect.top, frect.right, frect.bottom),
        (0, 0, 800, 600)
    );
    assert_eq!(fs_w64::live_count(), 1);
    drop(sc);
    assert_eq!(styles(w.0), before);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn create_device_and_swap_chain_windowed_false_enters_fullscreen() {
    let _e = Env::new();
    *mock::OUTPUT_SIZE.lock().unwrap() = (800, 600);
    assert_eq!(fs_w64::live_count(), 0);
    let mut f_raw = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory::IID, &mut f_raw) }
        .ok()
        .unwrap();
    // SAFETY: native factory reference.
    let f = unsafe { IDXGIFactory::from_raw(f_raw) };
    // SAFETY: plain COM call on our native factory.
    let adapter = unsafe { f.EnumAdapters(0) }.unwrap();
    assert!(rt::is_native_ptr(adapter.as_raw() as u32));
    let w = window();
    let before = styles(w.0);
    let (sc, dev, ctx) = make_device_and_swapchain(Some(&adapter), w.0, false, 0);
    assert!(rt::is_native_ptr(dev.as_raw() as u32));
    assert!(rt::is_native_ptr(sc.as_raw() as u32));
    assert!(is_fullscreen(&sc));
    let (fs, fex, frect) = styles(w.0);
    assert_eq!(fs, (before.0 | WS_POPUP.0) & !STYLE);
    assert_eq!(fex, (before.1 & !EX_EDGES) | WS_EX_TOPMOST.0);
    assert_eq!(
        (frect.left, frect.top, frect.right, frect.bottom),
        (0, 0, 800, 600)
    );
    assert_eq!(fs_w64::live_count(), 1);
    drop(sc);
    drop(ctx);
    drop(dev);
    assert_eq!(styles(w.0), before);
    assert_eq!(fs_w64::live_count(), 0);

    let (sc_win, dev_win, ctx_win) = make_device_and_swapchain(Some(&adapter), w.0, true, 0);
    assert!(rt::is_native_ptr(dev_win.as_raw() as u32));
    assert!(!is_fullscreen(&sc_win));
    assert_eq!(styles(w.0), before);
    assert_eq!(fs_w64::live_count(), 0);
    drop(sc_win);
    drop(ctx_win);
    drop(dev_win);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn mode_change_sends_private_step_before_output_rect_is_read() {
    let _e = Env::new();
    let _mode = ModeOkGuard::enable();
    *mock::OUTPUT_SIZE.lock().unwrap() = (640, 480);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(
        &f,
        &dev,
        w.0,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    );
    let out_get_desc = super::d9::id_of("IDXGIOutput", "GetDesc").unwrap();

    // 1. Entering fullscreen with ALLOW_MODE_SWITCH: DXGI_DISPLAY before IDXGIOutput::GetDesc
    mock::clear_log();
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    let log = mock::log();
    let disp_pos = log
        .iter()
        .position(|s| s.id == abi::DXGI_DISPLAY)
        .expect("DXGI_DISPLAY sent on mode switch");
    let desc_pos = log
        .iter()
        .position(|s| s.id == out_get_desc)
        .expect("IDXGIOutput::GetDesc called");
    assert!(
        disp_pos < desc_pos,
        "DXGI_DISPLAY ({disp_pos}) must precede IDXGIOutput::GetDesc ({desc_pos})"
    );

    // 2. ResizeTarget in fullscreen: DXGI_DISPLAY before IDXGIOutput::GetDesc
    let mode = DXGI_MODE_DESC {
        Width: 800,
        Height: 600,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ..Default::default()
    };
    mock::clear_log();
    // SAFETY: plain COM call.
    unsafe { sc.ResizeTarget(&mode) }.unwrap();
    let log = mock::log();
    let disp_pos = log
        .iter()
        .position(|s| s.id == abi::DXGI_DISPLAY)
        .expect("DXGI_DISPLAY sent on ResizeTarget mode switch");
    let desc_pos = log
        .iter()
        .position(|s| s.id == out_get_desc)
        .expect("IDXGIOutput::GetDesc called on ResizeTarget");
    assert!(
        disp_pos < desc_pos,
        "DXGI_DISPLAY ({disp_pos}) must precede IDXGIOutput::GetDesc ({desc_pos})"
    );

    // 3. Leaving fullscreen: DXGI_DISPLAY sent on mode restore
    mock::clear_log();
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent on leaving fullscreen"
    );

    // 4. Releasing while fullscreen: DXGI_DISPLAY sent on mode restore, companion removed
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    mock::clear_log();
    drop(sc);
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent on Release mode restore"
    );
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn i686_swapchain_mode_change_refreshes_native_display_block() {
    let _devices = crate::com::test_devices::shared();
    let _e = Env::new();
    let _mode = ModeOkGuard::enable();
    // Latch native mode in this process with a native factory/device.
    let (_nf, _ndev) = native_factory_and_device();
    assert!(rt::native_live());

    // NULL-adapter D3D11CreateDeviceAndSwapChain falls through to the i686 COM route.
    let w = window();
    let (sc, dev, ctx) = make_device_and_swapchain(
        None,
        w.0,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    );
    assert!(!rt::is_native_ptr(dev.as_raw() as u32));
    assert!(!rt::is_native_ptr(sc.as_raw() as u32));

    mock::clear_log();
    // SAFETY: plain COM call on the i686 COM swap chain.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent when i686 COM swap chain switches display mode"
    );

    mock::clear_log();
    // SAFETY: plain COM call on the i686 COM swap chain.
    unsafe { sc.SetFullscreenState(false, None) }.unwrap();
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent when i686 COM swap chain restores display mode"
    );

    // SAFETY: plain COM call on the i686 COM swap chain.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    mock::clear_log();
    drop(sc);
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent when i686 COM swap chain restores display mode on Release"
    );
    drop(ctx);
    drop(dev);
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn destroying_window_before_release_restores_mode_and_sends_display_block() {
    let _e = Env::new();
    let _mode = ModeOkGuard::enable();
    *mock::OUTPUT_SIZE.lock().unwrap() = (640, 480);
    assert_eq!(fs_w64::live_count(), 0);
    let (f, dev) = native_factory_and_device();
    let w = window();
    let sc = make_swapchain(
        &f,
        &dev,
        w.0,
        true,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
    );
    mock::clear_log();
    // SAFETY: plain COM call.
    unsafe { sc.SetFullscreenState(true, None) }.unwrap();
    assert!(is_fullscreen(&sc));
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent on fullscreen entry"
    );

    // SAFETY: our test window.
    unsafe { DestroyWindow(w.0) }.unwrap();
    std::mem::forget(w);
    mock::clear_log();
    drop(sc);

    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY)
        && std::time::Instant::now() < until
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        mock::log().iter().any(|s| s.id == abi::DXGI_DISPLAY),
        "DXGI_DISPLAY sent on deferred mode restore after DestroyWindow"
    );
    assert_eq!(fs_w64::live_count(), 0);
}

#[test]
fn create_device_and_swap_chain_errors_clear_outs_and_do_not_leak() {
    let _e = Env::new();
    assert_eq!(fs_w64::live_count(), 0);
    let mut f_raw = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory::IID, &mut f_raw) }
        .ok()
        .unwrap();
    // SAFETY: native factory reference.
    let f = unsafe { IDXGIFactory::from_raw(f_raw) };
    // SAFETY: plain COM call on our native factory.
    let adapter = unsafe { f.EnumAdapters(0) }.unwrap();
    assert!(rt::is_native_ptr(adapter.as_raw() as u32));

    let adapter_count = || {
        let face = mock::face_at(adapter.as_raw() as u32).unwrap();
        super::read_u32(&rt::InProc, face.count).unwrap()
    };
    let devs_before = mock::live_devices();
    let objs_before = mock::live_objects();
    let count_before = adapter_count();
    let w = window();

    // 1. Native adapter with D3D_DRIVER_TYPE_HARDWARE: refused with E_INVALIDARG, outs cleared.
    let valid_desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: 640,
            Height: 480,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: w.0,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        Flags: 0,
    };
    let (mut sc, mut dev, mut ctx) = (
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
    );
    // SAFETY: valid native adapter, swap chain desc and out pointers.
    let hr = unsafe {
        crate::com::D3D11CreateDeviceAndSwapChain(
            adapter.as_raw(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &valid_desc,
            &mut sc,
            &mut dev,
            std::ptr::null_mut(),
            &mut ctx,
        )
    };
    assert_eq!(hr, E_INVALIDARG);
    assert!(sc.is_null() && dev.is_null() && ctx.is_null());
    assert_eq!(fs_w64::live_count(), 0);
    assert_eq!(mock::live_devices(), devs_before);
    assert_eq!(mock::live_objects(), objs_before);
    assert_eq!(adapter_count(), count_before);

    // 2. Native adapter + invalid swap chain description (BufferCount=0): device is created,
    // CreateSwapChain fails, all three outs are cleared, no companion or native object leaks.
    let bad_desc = DXGI_SWAP_CHAIN_DESC {
        BufferCount: 0,
        Windowed: false.into(),
        ..valid_desc
    };
    let (mut sc, mut dev, mut ctx) = (
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
    );
    let id_create_sc = super::d9::id_of("IDXGIFactory", "CreateSwapChain").unwrap();
    mock::clear_log();
    // SAFETY: valid native adapter, swap chain desc and out pointers.
    let hr = unsafe {
        crate::com::D3D11CreateDeviceAndSwapChain(
            adapter.as_raw(),
            D3D_DRIVER_TYPE_UNKNOWN,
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
    assert_eq!(hr, DXGI_ERROR_INVALID_CALL);
    assert!(
        mock::log().iter().any(|s| s.id == id_create_sc),
        "device was created and CreateSwapChain was reached"
    );
    assert!(sc.is_null() && dev.is_null() && ctx.is_null());
    assert_eq!(fs_w64::live_count(), 0);
    assert_eq!(
        mock::live_devices(),
        devs_before,
        "no native device leaked after CreateSwapChain failure"
    );
    assert_eq!(
        mock::live_objects(),
        objs_before,
        "no native device or context leaked after CreateSwapChain failure"
    );
    assert_eq!(
        adapter_count(),
        count_before,
        "adapter refcount restored after CreateSwapChain failure"
    );
}

#[test]
fn class_linkage_on_native_device() {
    let _e = Env::new();
    let (_f, dev) = native_factory_and_device();
    assert!(rt::is_native_ptr(dev.as_raw() as u32));
    let dev_count = || {
        let face = mock::face_at(dev.as_raw() as u32).unwrap();
        super::read_u32(&rt::InProc, face.count).unwrap()
    };
    let before = dev_count();

    // SAFETY: vtable call with null out pointer on live native device face.
    let null_hr =
        unsafe { (Interface::vtable(&dev).CreateClassLinkage)(dev.as_raw(), std::ptr::null_mut()) };
    assert_eq!(null_hr, E_INVALIDARG);
    assert_eq!(dev_count(), before);

    // SAFETY: unwritable out pointer is caught by InProc before writing.
    let bad_hr = unsafe {
        (Interface::vtable(&dev).CreateClassLinkage)(dev.as_raw(), 1usize as *mut *mut c_void)
    };
    assert_eq!(bad_hr, E_INVALIDARG);
    assert_eq!(dev_count(), before);

    // SAFETY: plain COM call on live native device face.
    let linkage = unsafe { dev.CreateClassLinkage() }.expect("CreateClassLinkage");
    assert!(
        !rt::is_native_ptr(linkage.as_raw() as u32),
        "ClassLinkage is an i686 COM object"
    );
    assert_eq!(dev_count(), before + 1);

    // SAFETY: plain COM call on our i686 ClassLinkage.
    let got = unsafe { linkage.GetDevice() }.expect("GetDevice");
    assert_eq!(got.as_raw(), dev.as_raw());
    assert_eq!(dev_count(), before + 2);
    drop(got);
    assert_eq!(dev_count(), before + 1);

    let guid = GUID::from_u128(0x1122_3344_5566_7788_99aa_bbcc_ddee_ff01);
    let payload = [0xdeu8, 0xad, 0xbe, 0xef];
    // SAFETY: valid guid and 4-byte payload.
    unsafe { linkage.SetPrivateData(&guid, payload.len() as u32, Some(payload.as_ptr().cast())) }
        .expect("SetPrivateData");
    let mut out = [0u8; 4];
    let mut size = out.len() as u32;
    // SAFETY: valid guid and 4-byte output buffer.
    unsafe { linkage.GetPrivateData(&guid, &mut size, Some(out.as_mut_ptr().cast())) }
        .expect("GetPrivateData");
    assert_eq!(size, 4);
    assert_eq!(out, payload);

    // SAFETY: valid C string name; shader interfaces stay unsupported.
    let err = unsafe { linkage.GetClassInstance(s!("c"), 0) }.unwrap_err();
    assert_eq!(err.code(), E_NOTIMPL);
    // SAFETY: valid C string name; shader interfaces stay unsupported.
    let err = unsafe { linkage.CreateClassInstance(s!("c"), 0, 0, 0, 0) }.unwrap_err();
    assert_eq!(err.code(), E_NOTIMPL);
    // SAFETY: vtable call with null out pointer guarded by retval_guards.
    let gci_null = unsafe {
        (Interface::vtable(&linkage).GetClassInstance)(
            linkage.as_raw(),
            s!("c"),
            0,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(gci_null, E_INVALIDARG);

    drop(linkage);
    assert_eq!(dev_count(), before);

    // CreateClassLinkage called through ID3D11Device1 still returns the canonical ID3D11Device.
    let dev1: ID3D11Device1 = dev.cast().expect("ID3D11Device1");
    // SAFETY: plain COM call on native ID3D11Device1 face.
    let linkage1 = unsafe { dev1.CreateClassLinkage() }.expect("ID3D11Device1::CreateClassLinkage");
    // SAFETY: plain COM call on our i686 ClassLinkage.
    let got1 = unsafe { linkage1.GetDevice() }.expect("GetDevice from Device1 linkage");
    assert_eq!(got1.as_raw(), dev.as_raw());
    drop(got1);
    drop(linkage1);
    drop(dev1);
    assert_eq!(dev_count(), before);
}
