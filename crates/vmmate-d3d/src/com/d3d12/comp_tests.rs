//! Direct3D 12 composition swap chains (CreateSwapChainForComposition on our command queue):
//! buffer creation, GetHwnd refusal, detached Presents advancing the current back buffer,
//! ResizeBuffers after a held Present, and attach/Present/detach on a real hidden window.

use super::objects::D12Device;
use super::*;
use crate::com::composition::IVmmCompositionSwapChain;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetClientRect, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

struct HiddenWindow(HWND);

impl HiddenWindow {
    fn new(w: i32, h: i32) -> HiddenWindow {
        // SAFETY: built-in STATIC class, hidden window in this process.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("d3d12 comp test"),
                WINDOW_STYLE(0),
                0,
                0,
                w,
                h,
                None,
                None,
                None,
                None,
            )
        }
        .expect("CreateWindowExW");
        HiddenWindow(hwnd)
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: window created by HiddenWindow::new.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
fn d3d12_composition_swap_chain_lifecycle() {
    let _devices = crate::com::test_devices::shared();
    let _stand_in = executor_or_stand_in("d3d12_composition_swap_chain_lifecycle");
    let dev: ID3D12Device = D12Device::create(None).expect("our D3D12 device");
    let qdesc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: valid description.
    let queue: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&qdesc) }.expect("CreateCommandQueue");
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }
        .ok()
        .expect("CreateDXGIFactory1");
    // SAFETY: reference returned by CreateDXGIFactory1.
    let factory = unsafe { IDXGIFactory2::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: 320,
        Height: 240,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 3,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        ..Default::default()
    };
    // SAFETY: valid queue and description.
    let sc1 = unsafe { factory.CreateSwapChainForComposition(&queue, &desc, None) }
        .expect("CreateSwapChainForComposition");
    let sc3: IDXGISwapChain3 = sc1.cast().expect("IDXGISwapChain3");
    let comp: IVmmCompositionSwapChain = sc1.cast().expect("IVmmCompositionSwapChain");

    // SAFETY: composition swap chain has no HWND.
    assert!(unsafe { sc1.GetHwnd() }.is_err(), "GetHwnd must fail");

    let mut ptrs = Vec::with_capacity(3);
    for i in 0..3 {
        // SAFETY: buffer index within BufferCount.
        let r: ID3D12Resource = unsafe { sc1.GetBuffer(i) }.expect("GetBuffer");
        ptrs.push(r.as_raw());
    }
    assert_ne!(ptrs[0], ptrs[1]);
    assert_ne!(ptrs[1], ptrs[2]);
    assert_ne!(ptrs[0], ptrs[2]);

    // Three detached Presents advance GetCurrentBackBufferIndex 0 -> 1 -> 2 -> 0.
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(sc3.GetCurrentBackBufferIndex(), 0);
        assert_eq!(sc1.Present(0, DXGI_PRESENT(0)), S_OK);
        assert_eq!(sc3.GetCurrentBackBufferIndex(), 1);
        assert_eq!(sc1.Present(0, DXGI_PRESENT(0)), S_OK);
        assert_eq!(sc3.GetCurrentBackBufferIndex(), 2);
        assert_eq!(sc1.Present(0, DXGI_PRESENT(0)), S_OK);
        assert_eq!(sc3.GetCurrentBackBufferIndex(), 0);
    }

    // ResizeBuffers succeeds after a held Present (no buffer reference held in pending).
    // SAFETY: all app buffer references were dropped above.
    unsafe {
        sc1.ResizeBuffers(
            3,
            160,
            120,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_SWAP_CHAIN_FLAG(0),
        )
        .expect("ResizeBuffers after held Present");
        assert_eq!(sc3.GetCurrentBackBufferIndex(), 0);
    }

    let win = HiddenWindow::new(160, 120);
    let r = RECT {
        left: 0,
        top: 0,
        right: 160,
        bottom: 120,
    };
    // SAFETY: valid window and rectangles, then detach with null HWND.
    unsafe {
        assert_eq!(comp.SetCompositionTarget(win.0, &r, &r), S_OK);
        assert_eq!(sc1.Present(0, DXGI_PRESENT(0)), S_OK);
    }
    // Only a picture over the whole client area marks its window as drawn directly.
    let marked = || {
        sc1.cast_object_ref::<SwapChain>()
            .expect("our swap chain")
            .test_marked()
    };
    let mut client = RECT::default();
    // SAFETY: valid out pointer and window.
    unsafe { GetClientRect(win.0, &mut client) }.expect("GetClientRect");
    let covers =
        client.right > 0 && client.right <= 160 && client.bottom > 0 && client.bottom <= 120;
    assert!(covers, "the picture covers the test window");
    if !crate::com::desktop_display() {
        assert_eq!(marked(), Some(win.0));
        // the same place again keeps the mark, a place inside the window drops it
        // SAFETY: valid window and rectangles.
        assert_eq!(unsafe { comp.SetCompositionTarget(win.0, &r, &r) }, S_OK);
        assert_eq!(marked(), Some(win.0));
        let inside = RECT { left: 8, ..r };
        // SAFETY: as above.
        let hr = unsafe { comp.SetCompositionTarget(win.0, &r, &inside) };
        assert_eq!(hr, S_OK);
        assert_eq!(marked(), None);
    }
    // SAFETY: a null window detaches.
    unsafe {
        assert_eq!(
            comp.SetCompositionTarget(HWND::default(), std::ptr::null(), std::ptr::null()),
            S_OK
        );
    }
    assert_eq!(marked(), None);
}

/// A Commit inside ID3D11Multithread::Enter on the device's own D3D11 context (D3D11On12) must
/// not wait for the queue thread, whose replay needs that lock. The whole scene runs on a helper
/// thread, so a hang fails the test instead of stopping the run.
#[test]
fn target_changes_under_the_multithread_lock_do_not_wait_for_the_queue_thread() {
    let _devices = crate::com::test_devices::shared();
    let (tx, rx) = std::sync::mpsc::channel();
    let helper = std::thread::spawn(move || {
        let _stand_in = executor_or_stand_in("target_changes_under_the_multithread_lock");
        let dev: ID3D12Device = D12Device::create(None).expect("our D3D12 device");
        let qdesc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        // SAFETY: valid description.
        let queue: ID3D12CommandQueue =
            unsafe { dev.CreateCommandQueue(&qdesc) }.expect("CreateCommandQueue");
        let core = queue
            .cast_object_ref::<super::queue::D12Queue>()
            .expect("our queue")
            .core
            .clone();
        let mut f = std::ptr::null_mut();
        // SAFETY: out pointer.
        unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }
            .ok()
            .expect("CreateDXGIFactory1");
        // SAFETY: reference returned by CreateDXGIFactory1.
        let factory = unsafe { IDXGIFactory2::from_raw(f) };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 160,
            Height: 120,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        // SAFETY: valid queue and description.
        let sc = unsafe { factory.CreateSwapChainForComposition(&queue, &desc, None) }
            .expect("CreateSwapChainForComposition");
        let comp: IVmmCompositionSwapChain = sc.cast().expect("IVmmCompositionSwapChain");
        let held = || {
            sc.cast_object_ref::<SwapChain>()
                .expect("our swap chain")
                .test_held()
        };
        let (a, b) = (HiddenWindow::new(320, 240), HiddenWindow::new(320, 240));
        let r = RECT {
            left: 0,
            top: 0,
            right: 160,
            bottom: 120,
        };
        let mt: ID3D11Multithread = core.ctx.cast().expect("ID3D11Multithread");
        // SAFETY: plain COM calls; valid windows and rectangles.
        unsafe {
            assert!(mt.GetMultithreadProtected().as_bool());
            assert_eq!(sc.Present(0, DXGI_PRESENT(0)), S_OK);
            assert!(held(), "a detached Present is held");
            // as a replayed list: the queue thread calls the context and waits for the lock
            let replay = || {
                let ctx = SendCom(core.ctx.clone());
                core.queue_job(
                    Box::new(move || {
                        let ctx = ctx;
                        ctx.0.Flush();
                    }),
                    false,
                );
            };
            mt.Enter();
            replay();
            assert_eq!(comp.SetCompositionTarget(a.0, &r, &r), S_OK);
            mt.Leave();
            core.queue_drain();
            assert!(!held(), "the queue thread showed the held frame");
            // a direct Present still queued for the first window when the second takes over
            mt.Enter();
            replay();
            assert_eq!(sc.Present(0, DXGI_PRESENT(0)), S_OK);
            assert_eq!(comp.SetCompositionTarget(b.0, &r, &r), S_OK);
            mt.Leave();
            core.queue_drain();
            assert!(!held(), "the late frame is shown in the new window");
            mt.Enter();
            replay();
            assert_eq!(
                comp.SetCompositionTarget(HWND::default(), std::ptr::null(), std::ptr::null()),
                S_OK
            );
            mt.Leave();
            core.queue_drain();
        }
        let _ = tx.send(());
    });
    if rx.recv_timeout(std::time::Duration::from_secs(60))
        == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    {
        panic!("a Commit under the multithread lock waits for the queue thread");
    }
    helper.join().expect("the helper's checks");
}
