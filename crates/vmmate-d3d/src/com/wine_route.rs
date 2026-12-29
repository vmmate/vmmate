//! Wine's Direct3D 12 (vkd3d) beside VMMate's DXGI: an opt-in bridge, decided per object.
//!
//! With `d3d11: vmmate` the process loads our dxgi.dll next to Wine's builtin d3d12.dll. vkd3d
//! accepts only Wine's adapters: `D3D12CreateDevice` asks the adapter for IWineDXGIAdapter.
//!
//! By default (the controller's `d3d12: none`) our adapter answers E_NOINTERFACE, so
//! D3D12CreateDevice fails cleanly ("d3d12_get_adapter Invalid adapter") and engines that can
//! use either API (UE4/5, Unity, Godot) take our Direct3D 11, which is faster than vkd3d on
//! MoltenVK and has no DXIL gaps.
//!
//! With `d3d12: wine` the controller sets `VMMATE_D3D12=wine` (read once) and two bridges go
//! to Wine's own DXGI, which the controller copies beside ours as dxgi_wine.dll:
//! - our adapter answers IWineDXGIAdapter with Wine's first adapter (the same GPU), created
//!   once, so Wine's d3d12 makes its device there; our adapters then report that adapter's
//!   LUID, so a D3D12 device's GetAdapterLuid matches our GetDesc both ways;
//! - our factory hands a swap chain for a D3D12 command queue that is not ours to Wine's
//!   factory, which presents vkd3d queues.
//!
//! Everything else stays ours: a D3D11 device, its swap chains and the factory itself. The load
//! order does not matter (docs/designs/d3d12.md section 12.1).

use super::*;
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};

/// IWineDXGIAdapter (Wine's dlls/dxgi, include/wine/winedxgi.idl).
pub(crate) const IID_IWINE_DXGI_ADAPTER: GUID =
    GUID::from_u128(0x17399d75_964e_4c03_99f8_9d4fd196dd62);
/// ID3D12CommandQueue.
const IID_ID3D12_COMMAND_QUEUE: GUID = GUID::from_u128(0x0ec870a6_5d7e_4c22_8cfc_5baae07616ed);

/// The bridge: `VMMATE_D3D12=wine` (set by the controller for `d3d12: wine`), read once.
#[cfg(not(test))]
pub(crate) fn bridge_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D12").is_ok_and(|v| v == "wine"))
}

/// Tests switch the bridge per test (`set_bridge`).
#[cfg(test)]
static TEST_BRIDGE: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn bridge_on() -> bool {
    TEST_BRIDGE.load(Ordering::SeqCst)
}

/// Switches the bridge for one test; the returned guard switches it off again, also when the
/// test panics.
#[cfg(test)]
#[must_use]
pub(crate) fn set_bridge(on: bool) -> BridgeGuard {
    TEST_BRIDGE.store(on, Ordering::SeqCst);
    BridgeGuard
}

#[cfg(test)]
pub(crate) struct BridgeGuard;

#[cfg(test)]
impl Drop for BridgeGuard {
    fn drop(&mut self) {
        TEST_BRIDGE.store(false, Ordering::SeqCst);
    }
}

type CreateFactory2Fn = unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> HRESULT;

/// Wine's `CreateDXGIFactory2` from dxgi_wine.dll in the system directory only (never the
/// app's directory or the search path: no DLL planting), or None when it is not there.
fn create_factory2() -> Option<CreateFactory2Fn> {
    static F: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let f = (*F.get_or_init(|| {
        // SAFETY: plain module and export lookups.
        unsafe {
            let m = LoadLibraryExW(w!("dxgi_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            GetProcAddress(m, s!("CreateDXGIFactory2")).map(|p| p as usize)
        }
    }))?;
    // SAFETY: CreateDXGIFactory2's signature (DXGI 1.3).
    Some(unsafe { std::mem::transmute::<usize, CreateFactory2Fn>(f) })
}

/// A new factory of Wine's DXGI.
fn wine_factory() -> Result<IDXGIFactory2> {
    let f = create_factory2().ok_or(Error::from(E_NOINTERFACE))?;
    let mut p: *mut c_void = std::ptr::null_mut();
    // SAFETY: CreateDXGIFactory2's signature; valid out pointer.
    unsafe { f(0, &IDXGIFactory2::IID, &mut p) }.ok()?;
    if p.is_null() {
        return Err(E_FAIL.into());
    }
    // SAFETY: an owned IDXGIFactory2 just returned.
    Ok(unsafe { IDXGIFactory2::from_raw(p) })
}

/// Wine's first adapter and its LUID, made once per process (feature-level probes call
/// D3D12CreateDevice many times). The reference is kept for the process's lifetime; Wine's
/// DXGI objects are free-threaded.
struct WineAdapter {
    raw: usize,
    luid: LUID,
}

/// Whether Wine's adapter (and so Wine's DXGI) was ever made in this process.
#[cfg(test)]
pub(crate) fn wine_adapter_made() -> bool {
    MADE.load(Ordering::SeqCst)
}

#[cfg(test)]
static MADE: AtomicBool = AtomicBool::new(false);

static WINE_ADAPTER: std::sync::OnceLock<Option<WineAdapter>> = std::sync::OnceLock::new();

/// Wine's adapter, made on the first call (only from IWineDXGIAdapter's QueryInterface: never
/// from GetDesc, which apps may call under the loader lock, where loading Wine's DXGI could
/// deadlock).
fn wine_adapter() -> Option<&'static WineAdapter> {
    WINE_ADAPTER
        .get_or_init(|| {
            #[cfg(test)]
            MADE.store(true, Ordering::SeqCst);
            // SAFETY: plain COM calls on Wine's factory and adapter.
            let a = unsafe { wine_factory().ok()?.EnumAdapters1(0) }.ok()?;
            // SAFETY: plain COM call.
            let luid = unsafe { a.GetDesc1() }.ok()?.AdapterLuid;
            log_line(&format!(
                "dxgi: d3d12=wine: Wine's adapter from dxgi_wine.dll, LUID {:#x}:{:#x}",
                luid.HighPart, luid.LowPart
            ));
            Some(WineAdapter {
                raw: a.into_raw() as usize,
                luid,
            })
        })
        .as_ref()
}

/// The LUID our adapters report: Wine's adapter's once Wine's d3d12 has asked for it under the
/// bridge (a D3D12 device made through our adapter reports that one), else None (our own).
/// Never loads Wine's DXGI (see `wine_adapter`).
pub(crate) fn adapter_luid() -> Option<LUID> {
    if !bridge_on() {
        return None;
    }
    WINE_ADAPTER.get()?.as_ref().map(|a| a.luid)
}

/// Whether `luid` is the Wine adapter's (EnumAdapterByLuid maps it to ours: an app that
/// recorded our LUID before Wine's adapter was made still finds the adapter by the device's).
pub(crate) fn is_wine_luid(luid: &LUID) -> bool {
    adapter_luid().is_some_and(|l| l.LowPart == luid.LowPart && l.HighPart == luid.HighPart)
}

/// QueryInterface(IWineDXGIAdapter) on our adapter: Wine's first adapter answers it while the
/// bridge is on; E_NOINTERFACE otherwise (D3D12 device creation fails, the app keeps D3D11).
fn wine_adapter_qi(out: *mut *mut c_void) -> HRESULT {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    // the bridge first: with it off, Wine's DXGI is never loaded
    let hr = match bridge_on().then(wine_adapter).flatten() {
        Some(a) => {
            let p = a.raw as *mut c_void;
            // SAFETY: the process-lifetime reference above; QueryInterface AddRefs what it returns.
            let u = unsafe { IUnknown::from_raw_borrowed(&p) };
            // SAFETY: out pointer from the caller.
            u.map_or(E_NOINTERFACE, |u| unsafe {
                u.query(&IID_IWINE_DXGI_ADAPTER, out)
            })
        }
        None => E_NOINTERFACE,
    };
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log_line(&if bridge_on() {
            format!(
                "dxgi: Wine's d3d12 asked our adapter for IWineDXGIAdapter: Wine's adapter ({:#x})",
                hr.0
            )
        } else {
            "dxgi: Wine's d3d12 asked our adapter for IWineDXGIAdapter: refused (d3d12 is not wine; the app falls back)".to_string()
        });
    }
    if hr.is_err() {
        // SAFETY: out pointer per QueryInterface (checked non-null by the caller).
        unsafe { *out = std::ptr::null_mut() };
        return E_NOINTERFACE;
    }
    S_OK
}

static ORIG_ADAPTER_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_ADAPTER_ID_QI: AtomicUsize = AtomicUsize::new(0);

unsafe fn adapter_qi(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
    orig: &AtomicUsize,
) -> HRESULT {
    // SAFETY: the caller's GUID pointer (or null).
    if !out.is_null() && unsafe { riid.as_ref() } == Some(&IID_IWINE_DXGI_ADAPTER) {
        return wine_adapter_qi(out);
    }
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, QiFn>(saved_slot(orig)) };
    // SAFETY: the original QueryInterface.
    unsafe { orig(this, riid, out) }
}

unsafe extern "system" fn adapter_qi_dxgi(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the adapter's IDXGIAdapter4 vtable.
    unsafe { adapter_qi(this, riid, out, &ORIG_ADAPTER_QI) }
}

unsafe extern "system" fn adapter_qi_identity(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the adapter's identity vtable.
    unsafe { adapter_qi(this, riid, out, &ORIG_ADAPTER_ID_QI) }
}

/// Hooks QueryInterface of our adapters (their vtables are static, so once per process).
pub(crate) fn hook_adapter(a: &IDXGIAdapter4) {
    patch_slots(
        a.as_raw(),
        &[(
            std::mem::offset_of!(
                IDXGIAdapter4_Vtbl,
                base__.base__.base__.base__.base__.base__.QueryInterface
            ),
            adapter_qi_dxgi as *const () as usize,
            &ORIG_ADAPTER_QI,
        )],
    );
    if let Ok(u) = a.cast::<IUnknown>() {
        patch_slots(
            u.as_raw(),
            &[(
                std::mem::offset_of!(IUnknown_Vtbl, QueryInterface),
                adapter_qi_identity as *const () as usize,
                &ORIG_ADAPTER_ID_QI,
            )],
        );
    }
}

/// Whether a swap chain's device is a D3D12 command queue of another implementation (Wine's
/// d3d12): not one of our D3D11 devices, it answers ID3D12CommandQueue, and it is not ours.
pub(crate) fn foreign_d3d12_queue(device: &IUnknown) -> bool {
    if device.cast::<ID3D11Device>().is_ok() {
        return false;
    }
    let mut q: *mut c_void = std::ptr::null_mut();
    // SAFETY: plain QueryInterface with a valid out pointer.
    if unsafe { device.query(&IID_ID3D12_COMMAND_QUEUE, &mut q) }.is_err() || q.is_null() {
        return false;
    }
    // SAFETY: the reference QueryInterface returned.
    let q = unsafe { IUnknown::from_raw(q) };
    // our own queues (`d3d12: vmmate`) present through our swap chains
    q.cast_object_ref::<super::d3d12::D12Queue>().is_err()
}

/// A swap chain for another implementation's D3D12 queue, made by Wine's DXGI, with the
/// app's fullscreen description. A restrict-to-output is one of our outputs, which Wine's DXGI
/// cannot use (Wine ignores the parameter as well), so it is not passed.
pub(crate) fn wine_swap_chain(
    device: &IUnknown,
    hwnd: HWND,
    d: &DXGI_SWAP_CHAIN_DESC1,
    full: Option<&DXGI_SWAP_CHAIN_FULLSCREEN_DESC>,
) -> Result<IDXGISwapChain1> {
    let Ok(factory) = wine_factory() else {
        log_line("dxgi: swap chain for a foreign D3D12 queue and no dxgi_wine.dll: unsupported");
        return Err(DXGI_ERROR_UNSUPPORTED.into());
    };
    log_line("dxgi: swap chain for a foreign D3D12 queue: through Wine's DXGI (dxgi_wine.dll)");
    // SAFETY: plain COM call with the app's queue, window and descriptions.
    unsafe { factory.CreateSwapChainForHwnd(device, hwnd, d, full.map(std::ptr::from_ref), None) }
}
