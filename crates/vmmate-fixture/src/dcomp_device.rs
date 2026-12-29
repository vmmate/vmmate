//! `--dcomp-device`: DirectComposition v1 with a Direct3D 12 composition swap chain, the
//! sequence Godot 4.4.1's D3D12 driver runs (`swap_chain_resize` in
//! `rendering_device_driver_d3d12.cpp`): window, `CreateSwapChainForComposition` on an
//! `ID3D12CommandQueue` (R8G8B8A8_UNORM, 3 buffers, FLIP_DISCARD),
//! `DCompositionCreateDevice(NULL)`, `CreateTargetForHwnd`, `CreateVisual`, `SetContent`,
//! `SetRoot`, `Commit`, then clear green + Present + centre pixel check, red the same,
//! resize window + `ResizeBuffers` + `SetContent` + `Commit`, clear blue + Present + centre
//! pixel check.
//! Prints `dcomp-device: ...`; exit 0 = all right, 1 = wrong, 2 = not implemented.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, s, w};
use windows_core::Interface;

type Hr = i32;
type P = *mut c_void;

const IID_DCOMP_DEVICE: GUID = GUID::from_u128(0xc37ea93a_e7aa_450d_b16f_9746cb0407f3);
const E_NOTIMPL: Hr = 0x8000_4001_u32 as Hr;

/// Slot `i` of `p`'s vtable as `F`.
///
/// # Safety
/// `p` is a live COM pointer whose vtable has a slot `i` of type `F`.
unsafe fn slot<F: Copy>(p: P, i: usize) -> F {
    // SAFETY: the caller's contract.
    unsafe { std::mem::transmute_copy(&*(*(p as *const *const usize)).add(i)) }
}

/// Release a raw COM pointer.
///
/// # Safety
/// `p` is a live COM pointer owned by the caller.
unsafe fn release(p: P) {
    // SAFETY: slot 2 is IUnknown::Release.
    unsafe { slot::<unsafe extern "system" fn(P) -> u32>(p, 2)(p) };
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default window procedure.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn opt(name: &str) -> Option<String> {
    let pre = format!("{name}=");
    std::env::args()
        .find_map(|a| a.strip_prefix(&pre).map(str::to_string))
        .or_else(|| std::env::var(name).ok())
}

fn hold_ms() -> u64 {
    opt("DCOMP_HOLD_MS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
        .min(60_000)
}

fn pump(ms: u64) {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    let mut msg = MSG::default();
    while std::time::Instant::now() < end {
        // SAFETY: plain message loop on this thread.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The window's pixel at (x, y) as 0xRRGGBB (GDI), or None (CLR_INVALID).
fn pixel(h: HWND, x: i32, y: i32) -> Option<u32> {
    // SAFETY: window belongs to this process; DC is released.
    unsafe {
        let dc = GetDC(Some(h));
        let c = GetPixel(dc, x, y).0;
        ReleaseDC(Some(h), dc);
        (c != 0xffff_ffff).then_some(((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff))
    }
}

/// Records one resource transition barrier without leaking the `ID3D12Resource` reference.
///
/// # Safety
/// `list` is an open command list and `res` is a live resource of the same device.
unsafe fn transition(
    list: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(res.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    // SAFETY: valid barrier slice; ManuallyDrop resource reference is dropped right after.
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&barrier));
        ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
    }
}

pub fn run() -> i32 {
    match run_inner() {
        Ok(()) => {
            println!("dcomp-device: ok");
            0
        }
        Err((code, msg)) => {
            println!("dcomp-device: {msg}");
            code
        }
    }
}

fn run_inner() -> Result<(), (i32, String)> {
    let bad = |m: String| (1, m);
    // SAFETY: Win32/D3D12/DirectComposition calls; every COM pointer and export is checked
    // before use; DirectComposition v1 vtable slots match dcomp.h.
    unsafe {
        let d3d12 = LoadLibraryW(w!("d3d12.dll")).map_err(|_| (2, "no d3d12.dll".to_string()))?;
        let Some(create_d3d12) = GetProcAddress(d3d12, s!("D3D12CreateDevice")) else {
            return Err((2, "no D3D12CreateDevice".into()));
        };
        type CreateD3D12 = unsafe extern "system" fn(P, i32, *const GUID, *mut P) -> Hr;
        let create_d3d12: CreateD3D12 = std::mem::transmute(create_d3d12);

        let dcomp = LoadLibraryW(w!("dcomp.dll")).map_err(|_| (2, "no dcomp.dll".to_string()))?;
        let Some(create_dcomp) = GetProcAddress(dcomp, s!("DCompositionCreateDevice")) else {
            return Err((2, "no DCompositionCreateDevice".into()));
        };
        type CreateDComp = unsafe extern "system" fn(P, *const GUID, *mut P) -> Hr;
        let create_dcomp: CreateDComp = std::mem::transmute(create_dcomp);

        let mut dev_raw = null_mut();
        let hr = create_d3d12(
            null_mut(),
            D3D_FEATURE_LEVEL_11_0.0,
            &ID3D12Device::IID,
            &mut dev_raw,
        );
        if hr < 0 || dev_raw.is_null() {
            let code = if hr == E_NOTIMPL { 2 } else { 1 };
            return Err((code, format!("D3D12CreateDevice {:#x}", hr as u32)));
        }
        let dev = ID3D12Device::from_raw(dev_raw);

        let qdesc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        let queue: ID3D12CommandQueue = dev
            .CreateCommandQueue(&qdesc)
            .map_err(|e| bad(format!("CreateCommandQueue {e}")))?;

        let inst = GetModuleHandleW(None).map_err(|e| bad(format!("module {e}")))?;
        let cls = w!("VmmFixtureDcompDevice");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: cls,
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut c_void),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("dcomp-device fixture"),
            WS_POPUP | WS_VISIBLE,
            100,
            100,
            320,
            240,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| bad(format!("CreateWindowExW {e}")))?;

        let factory: IDXGIFactory2 =
            CreateDXGIFactory1().map_err(|e| bad(format!("CreateDXGIFactory1 {e}")))?;
        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 320,
            Height: 240,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let sc1 = match factory.CreateSwapChainForComposition(&queue, &sc_desc, None) {
            Ok(sc) => sc,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let code = if e.code().0 == E_NOTIMPL { 2 } else { 1 };
                return Err((
                    code,
                    format!("CreateSwapChainForComposition {:#x}", e.code().0 as u32),
                ));
            }
        };
        let sc3: IDXGISwapChain3 = sc1
            .cast()
            .map_err(|e| bad(format!("IDXGISwapChain3 {e}")))?;

        let mut dc_dev = null_mut();
        let hr = create_dcomp(null_mut(), &IID_DCOMP_DEVICE, &mut dc_dev);
        if hr < 0 || dc_dev.is_null() {
            let _ = DestroyWindow(hwnd);
            let code = if hr == E_NOTIMPL { 2 } else { 1 };
            return Err((code, format!("DCompositionCreateDevice {:#x}", hr as u32)));
        }

        type CreateTargetFn = unsafe extern "system" fn(P, HWND, i32, *mut P) -> Hr;
        type OutFn = unsafe extern "system" fn(P, *mut P) -> Hr;
        type InFn = unsafe extern "system" fn(P, P) -> Hr;
        type VoidFn = unsafe extern "system" fn(P) -> Hr;

        let mut target = null_mut();
        let hr = slot::<CreateTargetFn>(dc_dev, 6)(dc_dev, hwnd, 1, &mut target);
        if hr < 0 || target.is_null() {
            release(dc_dev);
            let _ = DestroyWindow(hwnd);
            return Err(bad(format!("CreateTargetForHwnd {:#x}", hr as u32)));
        }
        let mut visual = null_mut();
        let hr = slot::<OutFn>(dc_dev, 7)(dc_dev, &mut visual);
        if hr < 0 || visual.is_null() {
            release(target);
            release(dc_dev);
            let _ = DestroyWindow(hwnd);
            return Err(bad(format!("CreateVisual {:#x}", hr as u32)));
        }
        let hr = slot::<InFn>(visual, 15)(visual, sc1.as_raw());
        if hr < 0 {
            release(visual);
            release(target);
            release(dc_dev);
            let _ = DestroyWindow(hwnd);
            return Err(bad(format!("SetContent {:#x}", hr as u32)));
        }
        let hr = slot::<InFn>(target, 3)(target, visual);
        if hr < 0 {
            release(visual);
            release(target);
            release(dc_dev);
            let _ = DestroyWindow(hwnd);
            return Err(bad(format!("SetRoot {:#x}", hr as u32)));
        }
        let hr = slot::<VoidFn>(dc_dev, 3)(dc_dev);
        if hr < 0 {
            release(visual);
            release(target);
            release(dc_dev);
            let _ = DestroyWindow(hwnd);
            return Err(bad(format!("Commit {:#x}", hr as u32)));
        }

        let alloc: ID3D12CommandAllocator = dev
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .map_err(|e| bad(format!("CreateCommandAllocator {e}")))?;
        let list: ID3D12GraphicsCommandList = dev
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
            .map_err(|e| bad(format!("CreateCommandList {e}")))?;
        list.Close().map_err(|e| bad(format!("Close {e}")))?;

        let rtv_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 3,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        let heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&rtv_desc)
            .map_err(|e| bad(format!("CreateDescriptorHeap {e}")))?;
        let rtv_inc = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let fence: ID3D12Fence = dev
            .CreateFence(0, D3D12_FENCE_FLAG_NONE)
            .map_err(|e| bad(format!("CreateFence {e}")))?;
        let ev =
            CreateEventW(None, false, false, None).map_err(|e| bad(format!("CreateEventW {e}")))?;
        let mut fence_val = 0u64;

        let mut clear_present = |rgba: [f32; 4]| -> Result<(), (i32, String)> {
            let idx = sc3.GetCurrentBackBufferIndex();
            let buf: ID3D12Resource = sc3
                .GetBuffer(idx)
                .map_err(|e| bad(format!("GetBuffer({idx}) {e}")))?;
            let mut rtv = heap.GetCPUDescriptorHandleForHeapStart();
            rtv.ptr += idx as usize * rtv_inc;
            dev.CreateRenderTargetView(&buf, None, rtv);
            alloc.Reset().map_err(|e| bad(format!("alloc Reset {e}")))?;
            list.Reset(&alloc, None)
                .map_err(|e| bad(format!("list Reset {e}")))?;
            transition(
                &list,
                &buf,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            );
            list.ClearRenderTargetView(rtv, &rgba, None);
            transition(
                &list,
                &buf,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PRESENT,
            );
            list.Close().map_err(|e| bad(format!("list Close {e}")))?;
            let cl: ID3D12CommandList = list.cast().map_err(|e| bad(format!("cast list {e}")))?;
            queue.ExecuteCommandLists(&[Some(cl)]);
            let hr = sc3.Present(0, DXGI_PRESENT(0));
            if hr.is_err() {
                return Err(bad(format!("Present {:#x}", hr.0 as u32)));
            }
            fence_val += 1;
            queue
                .Signal(&fence, fence_val)
                .map_err(|e| bad(format!("Signal {e}")))?;
            if fence.GetCompletedValue() < fence_val {
                fence
                    .SetEventOnCompletion(fence_val, ev)
                    .map_err(|e| bad(format!("SetEventOnCompletion {e}")))?;
                let waited = WaitForSingleObject(ev, 5000);
                if waited != WAIT_OBJECT_0 {
                    return Err(bad(format!("fence wait {:#x}", waited.0)));
                }
            }
            drop(buf);
            Ok(())
        };

        let mut errs = Vec::new();
        let check_pixels = opt("DCOMP_PIXELS").is_none_or(|v| v != "0");

        clear_present([0.0, 1.0, 0.0, 1.0])?;
        pump(hold_ms());
        let p_green = pixel(hwnd, 160, 120);
        println!("dcomp-device: green centre {p_green:06x?}");
        if check_pixels && p_green != Some(0x00ff00) {
            errs.push(format!("green shows {p_green:06x?}, want 00ff00"));
        }

        clear_present([1.0, 0.0, 0.0, 1.0])?;
        pump(hold_ms());
        let p_red = pixel(hwnd, 160, 120);
        println!("dcomp-device: red centre {p_red:06x?}");
        if check_pixels && p_red != Some(0xff0000) {
            errs.push(format!("red shows {p_red:06x?}, want ff0000"));
        }

        // Resize window and swap chain, re-attach content and commit, then clear blue.
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            240,
            180,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        pump(50);
        sc3.ResizeBuffers(
            3,
            240,
            180,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_SWAP_CHAIN_FLAG(0),
        )
        .map_err(|e| bad(format!("ResizeBuffers {:#x}", e.code().0 as u32)))?;
        let hr = slot::<InFn>(visual, 15)(visual, sc1.as_raw());
        if hr < 0 {
            errs.push(format!("SetContent after resize {:#x}", hr as u32));
        }
        let hr = slot::<VoidFn>(dc_dev, 3)(dc_dev);
        if hr < 0 {
            errs.push(format!("Commit after resize {:#x}", hr as u32));
        }

        clear_present([0.0, 0.0, 1.0, 1.0])?;
        pump(hold_ms());
        let p_blue = pixel(hwnd, 120, 90);
        println!("dcomp-device: blue centre after resize {p_blue:06x?}");
        if check_pixels && p_blue != Some(0x0000ff) {
            errs.push(format!("blue shows {p_blue:06x?}, want 0000ff"));
        }

        // Larger again, with ResizeBuffers alone (no SetContent, no Commit): the visual shows
        // the new size, so a pixel outside the old 240x180 has the new colour.
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            400,
            300,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        pump(50);
        sc3.ResizeBuffers(
            3,
            400,
            300,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_SWAP_CHAIN_FLAG(0),
        )
        .map_err(|e| bad(format!("second ResizeBuffers {:#x}", e.code().0 as u32)))?;
        clear_present([0.0, 1.0, 0.0, 1.0])?;
        pump(hold_ms());
        let p_grown = pixel(hwnd, 320, 240);
        println!("dcomp-device: green outside the old size {p_grown:06x?}");
        if check_pixels && p_grown != Some(0x00ff00) {
            errs.push(format!("grown shows {p_grown:06x?}, want 00ff00"));
        }

        release(visual);
        release(target);
        release(dc_dev);
        let _ = CloseHandle(ev);
        let _ = DestroyWindow(hwnd);

        if errs.is_empty() {
            Ok(())
        } else {
            Err(bad(errs.join("; ")))
        }
    }
}
