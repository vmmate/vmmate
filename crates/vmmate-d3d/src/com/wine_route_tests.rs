//! The Wine d3d12 bridge (wine_route), both ways (Windows target; run under Wine with
//! scripts/d3d-wine-tests.py, which puts the engine's own dxgi.dll into the environment as
//! dxgi_wine.dll, as the controller does):
//! - off (`d3d12: none`, the default): a D3D11 app that loads d3d12.dll first keeps our
//!   factory, adapter and swap chain; our adapter refuses IWineDXGIAdapter, so Wine's
//!   D3D12CreateDevice fails cleanly; our adapter reports its own LUID;
//! - on (`d3d12: wine`): our adapter answers IWineDXGIAdapter with Wine's adapter (one object,
//!   references balanced), reports that adapter's LUID, Wine's d3d12 makes a device on it whose
//!   LUID matches, and our factory routes a swap chain for its queue to Wine's DXGI.
//!
//! The bridge is switched per test (`wine_route::set_bridge`); tests run one at a time.

use super::release_tests::device;
use super::*;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, ID3D12CommandQueue, ID3D12Device,
};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, LoadLibraryW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WNDCLASSW,
};
use windows::core::w;

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default handling.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: w!("vmmate_route_test"),
            ..Default::default()
        };
        // SAFETY: a static class description.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: plain call; the class is registered above.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_route_test"),
            w!("route"),
            WINDOW_STYLE(0x00C0_0000 | 0x1000_0000), // caption, visible
            10,
            20,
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

fn factory() -> IDXGIFactory2 {
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    unsafe { IDXGIFactory2::from_raw(f) }
}

fn adapter() -> IDXGIAdapter1 {
    // SAFETY: plain COM call.
    unsafe { factory().EnumAdapters1(0) }.unwrap()
}

fn luid_of(a: &IDXGIAdapter1) -> (u32, i32) {
    // SAFETY: plain COM call.
    let l = unsafe { a.GetDesc1() }.unwrap().AdapterLuid;
    (l.LowPart, l.HighPart)
}

fn flip_desc() -> DXGI_SWAP_CHAIN_DESC1 {
    DXGI_SWAP_CHAIN_DESC1 {
        Width: 320,
        Height: 240,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        ..Default::default()
    }
}

/// The object's reference count (an AddRef/Release pair).
fn refs(p: *mut c_void) -> u32 {
    // SAFETY: a live COM pointer; the pair leaves the count as it was.
    unsafe {
        let v = &**(p as *const *const IUnknown_Vtbl);
        (v.AddRef)(p);
        (v.Release)(p)
    }
}

/// QueryInterface(IWineDXGIAdapter) on an interface pointer of our adapter.
fn wine_qi(raw: *mut c_void) -> (HRESULT, *mut c_void) {
    // SAFETY: a live interface pointer of ours.
    let u = unsafe { IUnknown::from_raw_borrowed(&raw) }.unwrap();
    let mut p = std::ptr::null_mut();
    // SAFETY: plain QueryInterface with a valid out pointer.
    let hr = unsafe { u.query(&wine_route::IID_IWINE_DXGI_ADAPTER, &mut p) };
    (hr, p)
}

type CreateDevice =
    unsafe extern "system" fn(*mut c_void, i32, *const GUID, *mut *mut c_void) -> HRESULT;

/// Wine's D3D12CreateDevice (the builtin d3d12.dll: the test process has no override for it).
fn wine_d3d12_create_device() -> CreateDevice {
    // SAFETY: plain library and export lookups.
    let m = unsafe { LoadLibraryW(w!("d3d12.dll")) }.expect("d3d12.dll loads");
    // SAFETY: as above.
    let f = unsafe { GetProcAddress(m, s!("D3D12CreateDevice")) }.expect("D3D12CreateDevice");
    // SAFETY: D3D12CreateDevice's signature.
    unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateDevice>(f) }
}

fn require_dxgi_wine() {
    // SAFETY: plain library load, as wine_route's (system directory only).
    let ok =
        unsafe { LoadLibraryExW(w!("dxgi_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_ok();
    assert!(
        ok,
        "dxgi_wine.dll in system32 (scripts/d3d-wine-tests.py installs it)"
    );
}

#[test]
fn bridge_off_d3d11_app_with_d3d12_loaded_keeps_our_dxgi() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("bridge_off_d3d11_app_with_d3d12_loaded_keeps_our_dxgi") {
        return;
    }
    require_dxgi_wine();
    let _bridge = wine_route::set_bridge(false);
    let create = wine_d3d12_create_device();
    let f = factory();
    assert!(f.cast_object_ref::<Factory>().is_ok(), "our factory");
    let a = adapter();
    assert!(a.cast_object_ref::<Adapter>().is_ok(), "our adapter");
    assert_eq!(luid_of(&a), (0x766d_6d00, 0), "our own LUID");
    for raw in [a.as_raw(), a.cast::<IUnknown>().unwrap().as_raw()] {
        let (hr, p) = wine_qi(raw);
        assert_eq!(hr, E_NOINTERFACE, "the bridge is off");
        assert!(p.is_null());
    }
    // Wine's d3d12 on our adapter fails cleanly: the app falls back to D3D11
    let mut d = std::ptr::null_mut();
    // SAFETY: Wine's export with our adapter and a valid out pointer.
    let hr = unsafe { create(a.as_raw(), 0xb000, &ID3D12Device::IID, &mut d) };
    assert!(hr.is_err(), "D3D12CreateDevice fails ({hr:?})");
    assert!(d.is_null());
    // runs before the bridge-on test (tests run in name order, one at a time)
    assert!(
        !wine_route::wine_adapter_made(),
        "Wine's DXGI is never loaded with the bridge off"
    );
    // D3D11 stays ours
    let (dev, _ctx) = device();
    let dev_u: IUnknown = dev.cast().unwrap();
    assert!(
        !wine_route::foreign_d3d12_queue(&dev_u),
        "a D3D11 device is not a foreign queue"
    );
    let f_u: IUnknown = f.cast().unwrap();
    assert!(
        !wine_route::foreign_d3d12_queue(&f_u),
        "nor is any other object"
    );
    let hwnd = window();
    // SAFETY: plain COM calls with our device and window.
    let sc = unsafe { f.CreateSwapChainForHwnd(&dev, hwnd, &flip_desc(), None, None) }.unwrap();
    assert!(sc.cast_object_ref::<SwapChain>().is_ok(), "our swap chain");
    // SAFETY: plain COM call.
    assert_eq!(unsafe { sc.Present(0, DXGI_PRESENT(0)) }, S_OK);
    drop(sc);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

#[test]
fn bridge_on_wine_d3d12_gets_wines_adapter_luid_and_swap_chain() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("bridge_on_wine_d3d12_gets_wines_adapter_luid_and_swap_chain")
    {
        return;
    }
    require_dxgi_wine();
    let _bridge = wine_route::set_bridge(true);
    let a = adapter();
    assert!(
        a.cast_object_ref::<Adapter>().is_ok(),
        "the factory and adapter are still ours"
    );
    // GetDesc never loads Wine's DXGI (it may run under the loader lock): our own LUID until
    // Wine's d3d12 asks for Wine's adapter (the bridge-off test ran first and made none)
    assert_eq!(luid_of(&a), (0x766d_6d00, 0));
    assert!(!wine_route::wine_adapter_made());
    // one Wine adapter, references balanced, through both of our adapter's QueryInterfaces
    let (hr, w1) = wine_qi(a.as_raw());
    assert_eq!(hr, S_OK, "Wine's adapter answers");
    assert!(!w1.is_null());
    // SAFETY: the reference QueryInterface returned.
    let w1 = unsafe { IUnknown::from_raw(w1) };
    let before = refs(w1.as_raw());
    for raw in [a.as_raw(), a.cast::<IUnknown>().unwrap().as_raw()] {
        let (hr, p) = wine_qi(raw);
        assert_eq!(hr, S_OK);
        // SAFETY: the reference QueryInterface returned.
        let p = unsafe { IUnknown::from_raw(p) };
        assert_eq!(p.as_raw(), w1.as_raw(), "the same Wine adapter each time");
        assert_eq!(refs(w1.as_raw()), before + 1);
        drop(p);
        assert_eq!(refs(w1.as_raw()), before, "balanced");
    }
    let wine_a: IDXGIAdapter1 = w1.cast().unwrap();
    assert!(
        wine_a.cast_object_ref::<Adapter>().is_err(),
        "not one of ours"
    );
    assert_eq!(
        luid_of(&a),
        luid_of(&wine_a),
        "our adapter reports Wine's adapter's LUID"
    );
    // Wine's d3d12 makes a device through our adapter, on the same LUID
    let create = wine_d3d12_create_device();
    let mut d = std::ptr::null_mut();
    // SAFETY: Wine's export with our adapter and a valid out pointer.
    let hr = unsafe { create(a.as_raw(), 0xb000, &ID3D12Device::IID, &mut d) };
    assert_eq!(hr, S_OK, "D3D12CreateDevice through the bridge");
    // SAFETY: the reference D3D12CreateDevice returned.
    let dev = unsafe { ID3D12Device::from_raw(d) };
    // SAFETY: plain COM call.
    let dl = unsafe { dev.GetAdapterLuid() };
    assert_eq!(
        (dl.LowPart, dl.HighPart),
        luid_of(&a),
        "the device's LUID is our adapter's"
    );
    let f = factory();
    // SAFETY: plain COM call.
    let by_luid: IDXGIAdapter1 =
        unsafe { f.cast::<IDXGIFactory4>().unwrap().EnumAdapterByLuid(dl) }.unwrap();
    assert!(
        by_luid.cast_object_ref::<Adapter>().is_ok(),
        "EnumAdapterByLuid finds our adapter"
    );
    // a swap chain on its queue goes to Wine's DXGI
    let qd = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: plain COM call.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&qd) }.unwrap();
    let q_u: IUnknown = q.cast().unwrap();
    assert!(
        wine_route::foreign_d3d12_queue(&q_u),
        "Wine's queue is foreign"
    );
    let hwnd = window();
    let full = DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
        Windowed: true.into(),
        ..Default::default()
    };
    // SAFETY: plain COM call with Wine's queue and our window.
    let sc = unsafe { f.CreateSwapChainForHwnd(&q, hwnd, &flip_desc(), Some(&full), None) }
        .expect("a swap chain from Wine's DXGI");
    assert!(
        sc.cast_object_ref::<SwapChain>().is_err(),
        "not one of ours"
    );
    drop(sc);
    drop(q);
    drop(dev);
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}
