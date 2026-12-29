//! The buffer model a swap chain's Presents carry (present_flags `Turns` and `model`, the
//! executor's zero-copy presents, docs/designs/present-zerocopy.md), under Wine: the parity
//! cases (present_flags::parity) replayed through this DLL's own swap chains, as
//! vmmate-d3d-ndll's swapchain_tests replay them through the WoW64 provider's.

use super::release_tests::device;
use super::*;
use gc::present_flags::parity::{CASES, Call};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

#[test]
fn parity_cases_carry_the_same_flip_model_as_the_wow64_provider() {
    let _devices = crate::com::test_devices::shared();
    let _stand_in = crate::com::executor_or_stand_in(
        "parity_cases_carry_the_same_flip_model_as_the_wow64_provider",
    );
    let (dev, _ctx) = device();
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    let f = unsafe { IDXGIFactory2::from_raw(f) };
    // SAFETY: plain call (a STATIC control's built-in class), hidden.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("flip parity"),
            WINDOW_STYLE(0),
            0,
            0,
            64,
            32,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window");
    let dirty = [RECT {
        left: 2,
        top: 3,
        right: 10,
        bottom: 12,
    }];
    let params = DXGI_PRESENT_PARAMETERS {
        DirtyRectsCount: 1,
        pDirtyRects: dirty.as_ptr().cast_mut(),
        pScrollRect: std::ptr::null_mut(),
        pScrollOffset: std::ptr::null_mut(),
    };
    for (n, &(effect, count, calls)) in CASES.iter().enumerate() {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 64,
            Height: 32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: count,
            SwapEffect: DXGI_SWAP_EFFECT(effect as i32),
            ..Default::default()
        };
        // SAFETY: plain COM call with our device and window.
        let sc = unsafe { f.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None) }.unwrap();
        let ours = sc.cast_object_ref::<SwapChain>().expect("our swap chain");
        for (k, c) in calls.iter().enumerate() {
            let want = match *c {
                Call::Present(want) => {
                    // SAFETY: plain COM call.
                    let _ = unsafe { sc.Present(0, DXGI_PRESENT(0)) };
                    want
                }
                Call::Dirty(want) => {
                    // SAFETY: plain COM call; `params` points at `dirty`, alive here.
                    let _ = unsafe { sc.Present1(0, DXGI_PRESENT(0), &params) };
                    want
                }
                Call::GetBuffer(i, ok) => {
                    // SAFETY: plain COM call.
                    let b = unsafe { sc.GetBuffer::<ID3D11Texture2D>(i) };
                    assert_eq!(b.is_ok(), ok, "case {n} call {k}: GetBuffer({i})");
                    continue;
                }
                Call::Resize => {
                    // SAFETY: plain COM call; no buffer is held.
                    unsafe {
                        sc.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                    }
                    .unwrap();
                    continue;
                }
            };
            assert_eq!(ours.flip_model(), want, "case {n} call {k}");
        }
    }
    // SAFETY: our window.
    let _ = unsafe { DestroyWindow(hwnd) };
}
