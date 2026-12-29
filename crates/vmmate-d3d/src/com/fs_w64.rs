//! Native i386 DXGI fullscreen shims (`IDXGISwapChain::SetFullscreenState`,
//! `IDXGISwapChain::ResizeTarget`, `IDXGIFactory::CreateSwapChain` and swap-chain `Release`).
//!
//! Shares [`FsCore`] with the COM [`SwapChain`](super::SwapChain) so window styles, z-order,
//! display-mode switching, cross-thread queueing, bounded waits, pending-restore take-over and
//! gamma output counts behave identically on both routes. Companions live in [`LIVE`] keyed by the
//! native swap chain face's handle and are created lazily at the first `SetFullscreenState` or
//! `ResizeTarget`, so windowed swap chains pay nothing.

use super::fullscreen::{FsCore, FsHost};
use super::*;
use crate::wow64face::{self as w64, Guest as _, rt};
use std::sync::{MutexGuard, OnceLock};
use vmmate_d3d_w64abi as abi;

fn id_set_fullscreen() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| {
        u32::from(
            w64::d9::id_of("IDXGISwapChain", "SetFullscreenState")
                .expect("IDXGISwapChain::SetFullscreenState in METHODS"),
        )
    })
}

fn id_resize_target() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| {
        u32::from(
            w64::d9::id_of("IDXGISwapChain", "ResizeTarget")
                .expect("IDXGISwapChain::ResizeTarget in METHODS"),
        )
    })
}

fn id_create_swap_chain() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| {
        u32::from(
            w64::d9::id_of("IDXGIFactory", "CreateSwapChain")
                .expect("IDXGIFactory::CreateSwapChain in METHODS"),
        )
    })
}

fn id_create_class_linkage() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| {
        u32::from(
            w64::d9::id_of("ID3D11Device", "CreateClassLinkage")
                .expect("ID3D11Device::CreateClassLinkage in METHODS"),
        )
    })
}

fn is_device_iface(iface: usize) -> bool {
    abi::methods::VTABLES.get(iface).is_some_and(|(n, _)| {
        matches!(
            *n,
            "ID3D11Device"
                | "ID3D11Device1"
                | "ID3D11Device2"
                | "ID3D11Device3"
                | "ID3D11Device4"
                | "ID3D11Device5"
        )
    })
}

fn is_swapchain_iface(iface: usize) -> bool {
    abi::methods::VTABLES.get(iface).is_some_and(|(n, _)| {
        matches!(
            *n,
            "IDXGISwapChain"
                | "IDXGISwapChain1"
                | "IDXGISwapChain2"
                | "IDXGISwapChain3"
                | "IDXGISwapChain4"
        )
    })
}

fn is_output_iface(iface: usize) -> bool {
    abi::methods::VTABLES
        .get(iface)
        .is_some_and(|(n, _)| n.starts_with("IDXGIOutput"))
}

fn forward(id: u32, esp: u32) -> u32 {
    let mut res = 0u64;
    rt::forward(id, esp, &mut res)
}

/// Rebuild the process's `DisplayBlock` from Win32 display state and push it to the native
/// provider through `DXGI_DISPLAY`. Serialized by a leaf mutex so two threads cannot read the
/// display state and deliver `DXGI_DISPLAY` out of order; safe because it is a leaf lock and the
/// `DXGI_DISPLAY` step takes no app callback and no other i686 lock. Holds no reference to any
/// swap chain, so it can also run on a deferred-restore helper thread.
pub(super) fn send_display_block() {
    // Leaf lock: `display_block` and the `DXGI_DISPLAY` private step take no app callback and no
    // other i686 lock.
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut modes = Vec::new();
    let block = crate::com::display_block(&mut modes);
    let frame = [0u32, &raw const block as u32];
    let _ = rt::private(u32::from(abi::DXGI_DISPLAY), &frame);
    drop(modes);
}

/// [`FsHost`] backed by a native swap chain face as an ordinary `IDXGISwapChain1` COM pointer
/// without owning a reference.
struct W64Host {
    face: u32,
}

impl FsHost for W64Host {
    fn desc(&self) -> Option<(u32, u32, DXGI_FORMAT, u32)> {
        let raw = self.face as usize as *mut c_void;
        // SAFETY: `self.face` is a live native swap chain face for the duration of this call;
        // borrowed without owning a reference.
        let sc = unsafe { IDXGISwapChain1::from_raw_borrowed(&raw) }?;
        // SAFETY: plain COM call on the swap chain face.
        let d = unsafe { sc.GetDesc1() }.ok()?;
        Some((d.Width, d.Height, d.Format, d.Flags))
    }

    fn containing_output(&self) -> Result<IDXGIOutput> {
        let raw = self.face as usize as *mut c_void;
        // SAFETY: as above.
        let sc = unsafe { IDXGISwapChain1::from_raw_borrowed(&raw) }
            .ok_or_else(|| Error::from(E_INVALIDARG))?;
        // SAFETY: plain COM call returning one AddRef'd IDXGIOutput.
        unsafe { sc.GetContainingOutput() }
    }

    fn mode_changed(&self) {
        send_display_block();
    }

    fn deferred_mode_changed(&self) -> Option<Box<dyn FnOnce() + Send>> {
        Some(Box::new(send_display_block))
    }

    fn state_changed(&self, on: bool, target: Option<&IDXGIOutput>) {
        let target_raw = target.map_or(0u32, |o| o.as_raw() as usize as u32);
        let frame = [0u32, self.face, u32::from(on), target_raw];
        let _ = rt::private(id_set_fullscreen(), &frame);
    }
}

/// [`FsHost`] for restoring the window and display mode after the swap chain's final `Release`
/// returned 0: the native swap chain is already gone, so `state_changed` is a no-op while mode
/// restores still refresh the provider's display block.
struct RestoreHost;

impl FsHost for RestoreHost {
    fn desc(&self) -> Option<(u32, u32, DXGI_FORMAT, u32)> {
        None
    }

    fn containing_output(&self) -> Result<IDXGIOutput> {
        Err(E_INVALIDARG.into())
    }

    fn mode_changed(&self) {
        send_display_block();
    }

    fn deferred_mode_changed(&self) -> Option<Box<dyn FnOnce() + Send>> {
        Some(Box::new(send_display_block))
    }
}

struct Companion {
    handle: u32,
    core: FsCore,
    host: W64Host,
}

static LIVE: Mutex<Vec<Arc<Companion>>> = Mutex::new(Vec::new());

fn live() -> MutexGuard<'static, Vec<Arc<Companion>>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

fn find_live(handle: u32) -> Option<Arc<Companion>> {
    live().iter().find(|c| c.handle == handle).cloned()
}

fn take_live(handle: u32) -> Option<Arc<Companion>> {
    let mut list = live();
    let i = list.iter().position(|c| c.handle == handle)?;
    Some(list.swap_remove(i))
}

fn put_back(comp: Arc<Companion>) {
    let mut list = live();
    if !list.iter().any(|c| c.handle == comp.handle) {
        list.push(comp);
    }
}

fn get_or_create(handle: u32, face: u32) -> std::result::Result<Arc<Companion>, u32> {
    if let Some(c) = find_live(handle) {
        return Ok(c);
    }
    let hwnd = {
        let raw = face as usize as *mut c_void;
        // SAFETY: `face` is a classified native swap chain face; borrowed without taking a ref.
        let Some(sc) = (unsafe { IDXGISwapChain1::from_raw_borrowed(&raw) }) else {
            return Err(E_INVALIDARG.0 as u32);
        };
        // SAFETY: plain COM call outside every lock.
        unsafe { sc.GetHwnd() }.map_err(|e| e.code().0 as u32)?
    };
    let cand = Arc::new(Companion {
        handle,
        core: FsCore::new(hwnd),
        host: W64Host { face },
    });
    let mut list = live();
    if let Some(existing) = list.iter().find(|c| c.handle == handle) {
        return Ok(existing.clone());
    }
    list.push(cand.clone());
    Ok(cand)
}

/// Dispatch a DXGI/D3D11 `Class::Shim` row from `rt::shim_body`.
pub(crate) fn shim(id: u32, esp: u32) -> u32 {
    if id == id_set_fullscreen() {
        set_fullscreen_state(id, esp)
    } else if id == id_resize_target() {
        resize_target(id, esp)
    } else if id == id_create_swap_chain() {
        create_swap_chain(id, esp)
    } else if id == id_create_class_linkage() {
        create_class_linkage(id, esp)
    } else {
        forward(id, esp)
    }
}

fn set_fullscreen_state(id: u32, esp: u32) -> u32 {
    let Ok(f) = w64::read_frame(id, esp, &rt::InProc) else {
        return forward(id, esp);
    };
    let Ok(w64::Obj::Native { face, iface }) = w64::classify(f.this, &rt::dir(), &rt::InProc)
    else {
        return forward(id, esp);
    };
    if !is_swapchain_iface(iface) {
        return forward(id, esp);
    }
    let (full, target_raw) = (f.slots[0], f.slots[1]);
    if full == 0 && target_raw != 0 {
        return DXGI_ERROR_INVALID_CALL.0 as u32;
    }
    let target = if target_raw == 0 {
        None
    } else {
        match w64::classify(target_raw, &rt::dir(), &rt::InProc) {
            Ok(w64::Obj::Native { iface: ti, .. }) if is_output_iface(ti) => {
                let p = target_raw as usize as *mut c_void;
                // SAFETY: classified as a live native IDXGIOutput* face; clone takes one ref.
                unsafe { IDXGIOutput::from_raw_borrowed(&p) }.cloned()
            }
            _ => return forward(id, esp),
        }
    };
    let comp = match get_or_create(face.handle, f.this) {
        Ok(c) => c,
        Err(hr) => return hr,
    };
    match comp
        .core
        .set_fullscreen_state(&comp.host, BOOL(full as i32), target)
    {
        Ok(()) => 0,
        Err(e) => e.code().0 as u32,
    }
}

fn resize_target(id: u32, esp: u32) -> u32 {
    let Ok(f) = w64::read_frame(id, esp, &rt::InProc) else {
        return forward(id, esp);
    };
    let Ok(w64::Obj::Native { face, iface }) = w64::classify(f.this, &rt::dir(), &rt::InProc)
    else {
        return forward(id, esp);
    };
    if !is_swapchain_iface(iface) {
        return forward(id, esp);
    }
    let mode_ptr = f.slots[0];
    if mode_ptr == 0 {
        return DXGI_ERROR_INVALID_CALL.0 as u32;
    }
    let mut raw = [0u8; std::mem::size_of::<DXGI_MODE_DESC>()];
    if rt::InProc.read(mode_ptr, &mut raw).is_err() {
        return E_INVALIDARG.0 as u32;
    }
    // SAFETY: DXGI_MODE_DESC is plain repr(C) integers/enums with no invalid bit patterns.
    let mode: DXGI_MODE_DESC = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
    let comp = match get_or_create(face.handle, f.this) {
        Ok(c) => c,
        Err(hr) => return hr,
    };
    match comp.core.resize_target(&comp.host, &mode) {
        Ok(()) => 0,
        Err(e) => e.code().0 as u32,
    }
}

fn create_swap_chain(id: u32, esp: u32) -> u32 {
    let Ok(f) = w64::read_frame(id, esp, &rt::InProc) else {
        return forward(id, esp);
    };
    let desc_ptr = f.slots[1];
    let want_fs = desc_ptr != 0
        && w64::read_u32(
            &rt::InProc,
            desc_ptr.wrapping_add(std::mem::offset_of!(DXGI_SWAP_CHAIN_DESC, Windowed) as u32),
        )
        .is_ok_and(|w| w == 0);
    let out_ptr = f.slots[2];
    let hr = forward(id, esp);
    if (hr as i32) >= 0
        && want_fs
        && out_ptr != 0
        && let Ok(sc_ptr) = w64::read_u32(&rt::InProc, out_ptr)
        && sc_ptr != 0
    {
        let p = sc_ptr as usize as *mut c_void;
        // SAFETY: newly created swap chain face written to `out_ptr`; borrowed without ref.
        if let Some(sc) = unsafe { IDXGISwapChain::from_raw_borrowed(&p) } {
            // SAFETY: plain COM call; result ignored as com.rs create_swap_chain does.
            let _ = unsafe { sc.SetFullscreenState(true, None) };
        }
    }
    hr
}

fn create_class_linkage(id: u32, esp: u32) -> u32 {
    let Ok(f) = w64::read_frame(id, esp, &rt::InProc) else {
        return forward(id, esp);
    };
    let Ok(w64::Obj::Native { iface, .. }) = w64::classify(f.this, &rt::dir(), &rt::InProc) else {
        return forward(id, esp);
    };
    if !is_device_iface(iface) {
        return forward(id, esp);
    }
    let out_ptr = f.slots[0];
    if out_ptr == 0 || rt::InProc.write(out_ptr, &0u32.to_le_bytes()).is_err() {
        return E_INVALIDARG.0 as u32;
    }
    let p = f.this as usize as *mut c_void;
    // SAFETY: `f.this` is classified as a live native ID3D11Device-family face; borrowed without
    // taking a reference, then `cast` acquires one real reference on the canonical ID3D11Device
    // face outside every lock.
    let Some(dev_ref) = (unsafe { ID3D11Device::from_raw_borrowed(&p) }) else {
        return E_INVALIDARG.0 as u32;
    };
    let Ok(device) = dev_ref.cast::<ID3D11Device>() else {
        return E_INVALIDARG.0 as u32;
    };
    let linkage = ClassLinkage::create(device);
    let raw = linkage.as_raw() as usize as u32;
    if rt::InProc.write(out_ptr, &raw.to_le_bytes()).is_err() {
        drop(linkage);
        return E_INVALIDARG.0 as u32;
    }
    let _ = linkage.into_raw();
    0
}

/// Swap-chain `Release` once the inline decrement took the count to 0 (`esp` is the app's entry
/// esp: `[esp + 4]` is `this`). Takes any companion out before crossing; restores window and mode
/// (then releases the companion's output ref) if the native `Release` returned 0, or puts the
/// companion back if a racing `AddRef` kept the swap chain alive.
pub(crate) fn release_zero(esp: u32) -> u32 {
    let handle = w64::read_u32(&rt::InProc, esp.wrapping_add(4))
        .ok()
        .and_then(|this| w64::classify(this, &rt::dir(), &rt::InProc).ok())
        .and_then(|obj| match obj {
            w64::Obj::Native { face, .. } => Some(face.handle),
            _ => None,
        });
    let comp = handle.and_then(take_live);
    let count = forward(2, esp);
    if let Some(comp) = comp {
        if count == 0 {
            comp.core.restore_window(&RestoreHost);
        } else {
            put_back(comp);
        }
    }
    count
}

#[cfg(test)]
pub(crate) fn live_count() -> usize {
    live().len()
}
