//! Direct3D 8 on VMMate's Direct3D 9 (Windows only).
//!
//! `Direct3DCreate8` returns an `IDirect3D8` that wraps VMMate's own `IDirect3D9`; every D3D8
//! object wraps the D3D9 object it was made from and calls it through its vtable, so D3D8
//! games (Game Maker 7/8, many 2001-2004 titles) render through the same device core,
//! recorder and Metal executor as D3D9 ones, instead of Wine's d3d8 -> wined3d -> OpenGL.
//! What differs between the APIs is decided by the pure rules in `vmmate_d3d9::d3d8`
//! (host-tested): presentation parameters and swap intervals, D3D8-only render states,
//! texture-stage states that became sampler states, vertex shader declarations and bytecode,
//! caps and resource descriptions.
//!
//! Object identity: a D3D9 object handed out again (GetTexture, GetSurfaceLevel,
//! GetRenderTarget, ...) maps back to its live D3D8 wrapper through the device's map; a
//! wrapper owns one reference on its D3D9 object and one on the D3D8 device, as D3D8
//! resources keep their device alive. Hot paths (state setters, draws) are one indirect call
//! plus an unwrap; only object creation, release and handle lookups take the device's locks.
//!
//! Signatures follow the D3D8 headers exactly: on i386 these are stdcall and the callee
//! pops its arguments, so every method's parameter list is part of the ABI.

#![allow(
    clippy::missing_safety_doc,
    clippy::too_many_arguments,
    non_snake_case,
    reason = "COM method implementations: their contract, parameter lists and names are the D3D8 interface's"
)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_core::{GUID, Interface, s, w};

use crate::com::log_line;
use vmmate_d3d9::d3d8 as rules;
use vmmate_d3d9::format as fmt;

type P = *mut c_void;
type HR = i32;

const S_OK: HR = 0;
const S_FALSE: HR = 1;
const E_FAIL: HR = 0x8000_4005_u32 as i32;
const E_NOINTERFACE: HR = 0x8000_4002_u32 as i32;
const E_POINTER: HR = 0x8000_4003_u32 as i32;
const INVALIDCALL: HR = 0x8876_086c_u32 as i32;
/// D3DERR_NOTAVAILABLE (F8-7; it read 0x88760868, D3DERR_DEVICELOST's value, before).
const NOTAVAILABLE: HR = 0x8876_086a_u32 as i32;
/// D3DERR_DEVICELOST (F8-2 items 3 and 4).
const DEVICELOST: HR = 0x8876_0868_u32 as i32;

const POOL_DEFAULT: u32 = 0;
const POOL_SYSTEMMEM: u32 = 2;
const POOL_SCRATCH: u32 = 3;
const LOCK_READONLY: u32 = 0x10;
const USAGE_DEPTHSTENCIL: u32 = 0x2;
const E_OUTOFMEMORY: HR = 0x8007_000E_u32 as i32;

// ------------------------------------------------------------------ raw COM helpers

/// Slot index of `$m` in windows-rs's vtable struct `$vt` (so D3D9 slots are never counted
/// by hand).
macro_rules! slot {
    ($vt:ty, $m:ident) => {
        offset_of!($vt, $m) / size_of::<usize>()
    };
}

/// Call method `$m` of D3D9 interface vtable `$vt` on raw object `$p`, with the given
/// argument types (ABI-identical to windows-rs's: u32/i32 enums, raw pointers).
macro_rules! c9 {
    ($p:expr, $vt:ty, $m:ident, ($($a:expr => $t:ty),*) -> $r:ty) => {{
        let p: P = $p;
        // SAFETY: `p` is a live COM object implementing `$vt`; the slot's signature is the
        // interface's (argument types ABI-identical to the header's).
        #[allow(unused_unsafe, reason = "callers may already be inside an unsafe block")]
        unsafe {
            let f: unsafe extern "system" fn(P $(, $t)*) -> $r =
                std::mem::transmute::<usize, _>(*(*(p as *const *const usize)).add(slot!($vt, $m)));
            f(p $(, $a)*)
        }
    }};
}

fn release(p: P) -> u32 {
    c9!(p, windows_core::IUnknown_Vtbl, Release, () -> u32)
}

fn guid_eq(riid: *const GUID, g: &GUID) -> bool {
    // SAFETY: riid is the caller's REFIID.
    !riid.is_null() && unsafe { *riid == *g }
}

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_D3D8: GUID = GUID::from_u128(0x1dd9e8da_1c77_4d40_b0cf_98fefdff9512);
const IID_DEVICE8: GUID = GUID::from_u128(0x7385e5df_8fe8_41d5_86b6_d7b48547b6cf);
const IID_RESOURCE8: GUID = GUID::from_u128(0x1b36bb7b_09b7_410a_b445_7d1430d7b33f);
const IID_VB8: GUID = GUID::from_u128(0x8aeeeac7_05f9_44d4_b591_000b0df1cb95);
const IID_VOLUME8: GUID = GUID::from_u128(0xbd7349f5_14f1_42e4_9c79_972380db40c0);
const IID_SWAPCHAIN8: GUID = GUID::from_u128(0x928c088b_76b9_4c6b_a536_a590853876cd);
const IID_SURFACE8: GUID = GUID::from_u128(0xb96eebca_b326_4ea5_882f_2ff5bae021dd);
const IID_IB8: GUID = GUID::from_u128(0x0e689c9a_053d_44a0_9d92_db0e3d750f86);
const IID_BASETEX8: GUID = GUID::from_u128(0xb4211cfa_51b9_4a9f_ab78_db99b2bb678e);
const IID_TEX8: GUID = GUID::from_u128(0xe4cdd575_2866_4f01_b12e_7eece1ec9358);
const IID_CUBE8: GUID = GUID::from_u128(0x3ee5b968_2aca_4c34_8bb5_7e0c3d19b750);
const IID_VOLTEX8: GUID = GUID::from_u128(0x4b8aaafa_140f_42ba_9131_597eafaa2ead);

/// A static vtable of raw method pointers.
#[repr(C)]
struct Vt<const N: usize>([*const c_void; N]);
// SAFETY: function pointers only, never written.
unsafe impl<const N: usize> Sync for Vt<N> {}

macro_rules! vt {
    ($($f:expr),* $(,)?) => { Vt([$($f as *const c_void),*]) };
}

// ------------------------------------------------------------------ export

fn wine_d3d8() -> Option<windows::Win32::Foundation::HMODULE> {
    static M: OnceLock<Option<usize>> = OnceLock::new();
    let m = *M.get_or_init(|| {
        // SAFETY: plain library load from the system directory only.
        unsafe { LoadLibraryExW(w!("d3d8_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()
            .map(|h| h.0 as usize)
    });
    m.map(|h| windows::Win32::Foundation::HMODULE(h as *mut c_void))
}

fn vsync_windowed() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("VMMATE_D3D8_VSYNC").is_ok_and(|v| v == "1"))
}

/// `VMMATE_D3D8_DEBUG=1`: the first calls of each traced kind go to d3d.log (what a D3D8 game
/// asks for: textures, locks and their contents, transforms, states, draws, presents).
fn dbg_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("VMMATE_D3D8_DEBUG").is_ok_and(|v| v == "1"))
}
macro_rules! dbg8 {
    ($limit:expr, $($fmt:tt)*) => {
        if dbg_on() {
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < $limit {
                log_line(&format!("d3d8 dbg: {}", format!($($fmt)*)));
            }
        }
    };
}

/// `Direct3D8EnableMaximizedWindowedModeShim`: the app-compat shim engine's switch for the
/// maximized-windowed mode; our windows need no shim (0).
#[unsafe(no_mangle)]
pub extern "system" fn Direct3D8EnableMaximizedWindowedModeShim(_enable: u32) -> i32 {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Direct3DCreate8(sdk: u32) -> P {
    crate::com::hotpatch::through_new_detour!(
        D3d8,
        "Direct3DCreate8",
        unsafe extern "system" fn(u32) -> P,
        sdk,
    );
    let wine = || -> P {
        // SAFETY: Wine's export with this signature.
        unsafe {
            wine_d3d8()
                .and_then(|m| GetProcAddress(m, s!("Direct3DCreate8")))
                .map_or(null_mut(), |p| {
                    std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(u32) -> P,
                    >(p)(sdk)
                })
        }
    };
    if std::env::var("VMMATE_D3D8").is_ok_and(|v| v == "wine") || !super::com::vmmate_enabled() {
        log_line("d3d8: using Wine's d3d8");
        return wine();
    }
    // SAFETY: our own creator (not the export: no app-visible hook sees our d3d8 internals).
    let d9 = unsafe { super::com::create9(32) };
    if d9.is_null() {
        return wine();
    }
    log_line("d3d8: vmmate Direct3D 8 on Direct3D 9 (Metal)");
    Box::into_raw(Box::new(D3d8 {
        vtbl: &D3D8_VT,
        refs: AtomicU32::new(1),
        inner: d9,
    })) as P
}

// ------------------------------------------------------------------ IDirect3D8

#[repr(C)]
struct D3d8 {
    vtbl: *const Vt<16>,
    refs: AtomicU32,
    inner: P,
}

static D3D8_VT: Vt<16> = vt![
    d8_qi,
    d8_addref,
    d8_release,
    d8_register_sw,
    d8_adapter_count,
    d8_adapter_identifier,
    d8_mode_count,
    d8_enum_modes,
    d8_display_mode,
    d8_check_type,
    d8_check_format,
    d8_check_ms,
    d8_check_ds,
    d8_caps,
    d8_monitor,
    d8_create_device,
];

fn d8<'a>(this: P) -> &'a D3d8 {
    // SAFETY: `this` is a D3d8 handed out by Direct3DCreate8.
    unsafe { &*(this as *const D3d8) }
}

unsafe extern "system" fn d8_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_D3D8) {
            d8_addref(this);
            *out = this;
            return S_OK;
        }
        *out = null_mut();
    }
    E_NOINTERFACE
}
unsafe extern "system" fn d8_addref(this: P) -> u32 {
    d8(this).refs.fetch_add(1, Ordering::AcqRel) + 1
}
unsafe extern "system" fn d8_release(this: P) -> u32 {
    let n = d8(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        // SAFETY: last reference: the box is ours.
        let b = unsafe { Box::from_raw(this as *mut D3d8) };
        release(b.inner);
    }
    n
}
unsafe extern "system" fn d8_register_sw(this: P, f: P) -> HR {
    c9!(d8(this).inner, IDirect3D9_Vtbl, RegisterSoftwareDevice, (f => P) -> HR)
}
unsafe extern "system" fn d8_adapter_count(this: P) -> u32 {
    c9!(d8(this).inner, IDirect3D9_Vtbl, GetAdapterCount, () -> u32)
}
unsafe extern "system" fn d8_adapter_identifier(
    this: P,
    adapter: u32,
    _flags: u32,
    out: *mut u8,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut id9 = [0u64; 1104 / 8];
    let hr = c9!(d8(this).inner, IDirect3D9_Vtbl, GetAdapterIdentifier,
        (adapter => u32, 0 => u32, id9.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        let b = id9.as_ptr() as *const u8;
        // SAFETY: D3DADAPTER_IDENTIFIER8 = 9's without DeviceName[32] (1068 bytes, 8-aligned).
        unsafe {
            std::ptr::copy_nonoverlapping(b, out, 1024);
            std::ptr::copy_nonoverlapping(b.add(1056), out.add(1024), 44);
        }
    }
    hr
}
unsafe extern "system" fn d8_mode_count(this: P, adapter: u32) -> u32 {
    let d = d8(this).inner;
    rules::MODE_FORMATS
        .iter()
        .map(|f| c9!(d, IDirect3D9_Vtbl, GetAdapterModeCount, (adapter => u32, *f => u32) -> u32))
        .sum()
}
unsafe extern "system" fn d8_enum_modes(this: P, adapter: u32, mut mode: u32, out: P) -> HR {
    let d = d8(this).inner;
    for f in rules::MODE_FORMATS {
        let n = c9!(d, IDirect3D9_Vtbl, GetAdapterModeCount, (adapter => u32, f => u32) -> u32);
        if mode < n {
            return c9!(d, IDirect3D9_Vtbl, EnumAdapterModes, (adapter => u32, f => u32, mode => u32, out => P) -> HR);
        }
        mode -= n;
    }
    INVALIDCALL
}
unsafe extern "system" fn d8_display_mode(this: P, adapter: u32, out: P) -> HR {
    c9!(d8(this).inner, IDirect3D9_Vtbl, GetAdapterDisplayMode, (adapter => u32, out => P) -> HR)
}
unsafe extern "system" fn d8_check_type(
    this: P,
    a: u32,
    t: u32,
    disp: u32,
    bb: u32,
    windowed: i32,
) -> HR {
    if !rules::device_type_ok(disp, bb) {
        return NOTAVAILABLE;
    }
    c9!(d8(this).inner, IDirect3D9_Vtbl, CheckDeviceType,
        (a => u32, t => u32, disp => u32, bb => u32, windowed => i32) -> HR)
}
unsafe extern "system" fn d8_check_format(
    this: P,
    a: u32,
    t: u32,
    af: u32,
    usage: u32,
    rt: u32,
    f: u32,
) -> HR {
    c9!(d8(this).inner, IDirect3D9_Vtbl, CheckDeviceFormat,
        (a => u32, t => u32, af => u32, usage => u32, rt => u32, f => u32) -> HR)
}
unsafe extern "system" fn d8_check_ms(
    this: P,
    a: u32,
    t: u32,
    f: u32,
    windowed: i32,
    ms: u32,
) -> HR {
    c9!(d8(this).inner, IDirect3D9_Vtbl, CheckDeviceMultiSampleType,
        (a => u32, t => u32, f => u32, windowed => i32, ms => u32, null_mut() => P) -> HR)
}
unsafe extern "system" fn d8_check_ds(this: P, a: u32, t: u32, af: u32, rf: u32, df: u32) -> HR {
    c9!(d8(this).inner, IDirect3D9_Vtbl, CheckDepthStencilMatch,
        (a => u32, t => u32, af => u32, rf => u32, df => u32) -> HR)
}
unsafe fn caps_out(caps9: &[u32; 80], out: *mut u32) {
    let c = rules::caps8(&caps9[..], super::core::caps9());
    // SAFETY: out is a D3DCAPS8 (53 dwords).
    unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), out, rules::CAPS8_DWORDS) };
}
unsafe extern "system" fn d8_caps(this: P, a: u32, t: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut c9 = [0u32; 80];
    let hr = c9!(d8(this).inner, IDirect3D9_Vtbl, GetDeviceCaps, (a => u32, t => u32, c9.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { caps_out(&c9, out) };
    }
    hr
}
unsafe extern "system" fn d8_monitor(this: P, a: u32) -> P {
    c9!(d8(this).inner, IDirect3D9_Vtbl, GetAdapterMonitor, (a => u32) -> P)
}

/// D3DPRESENT_PARAMETERS (D3D8).
#[repr(C)]
#[derive(Clone, Copy)]
struct Pp8 {
    width: u32,
    height: u32,
    format: u32,
    count: u32,
    ms: u32,
    swap: u32,
    hwnd: P,
    windowed: i32,
    auto_ds: i32,
    ds_format: u32,
    flags: u32,
    refresh: u32,
    interval: u32,
}

/// D3DPRESENT_PARAMETERS (D3D9).
#[repr(C)]
#[derive(Clone, Copy)]
struct Pp9 {
    width: u32,
    height: u32,
    format: u32,
    count: u32,
    ms: u32,
    ms_quality: u32,
    swap: u32,
    hwnd: P,
    windowed: i32,
    auto_ds: i32,
    ds_format: u32,
    flags: u32,
    refresh: u32,
    interval: u32,
}

fn pp9(p: &Pp8) -> Result<Pp9, HR> {
    let r = rules::present_params(
        p.windowed != 0,
        p.swap,
        p.count,
        p.interval,
        vsync_windowed(),
    )?;
    Ok(Pp9 {
        width: p.width,
        height: p.height,
        format: p.format,
        count: r.back_buffers,
        ms: p.ms,
        ms_quality: 0,
        swap: r.swap_effect,
        hwnd: p.hwnd,
        windowed: p.windowed,
        auto_ds: p.auto_ds,
        ds_format: p.ds_format,
        flags: p.flags,
        refresh: p.refresh,
        interval: r.interval,
    })
}

/// The values D3D9 filled in (back buffer size and format of a window-sized swap chain,
/// count 0 -> 1) go back to the app's parameters, as D3D8 writes them too.
fn d8_defaults(dev9: P) {
    for (s, v) in rules::DEFAULT_STATES {
        c9!(dev9, IDirect3DDevice9_Vtbl, SetRenderState, (s => u32, v => u32) -> HR);
    }
    // CP-1b through F8-8: POINTSIZE_MAX starts at the MaxPointSize the device advertises
    let mut caps = [0u32; 80];
    if c9!(dev9, IDirect3DDevice9_Vtbl, GetDeviceCaps, (caps.as_mut_ptr() as P => P) -> HR) >= 0
        && let Some((s, v)) = rules::point_size_max_default(&caps)
    {
        c9!(dev9, IDirect3DDevice9_Vtbl, SetRenderState, (s => u32, v => u32) -> HR);
    }
}

fn pp8_back(p: &mut Pp8, q: &Pp9) {
    p.width = q.width;
    p.height = q.height;
    p.format = q.format;
    p.count = q.count;
}

use super::{D3DCREATE_FPU_PRESERVE, fpu_setup};

unsafe extern "system" fn d8_create_device(
    this: P,
    a: u32,
    t: u32,
    hwnd: P,
    flags: u32,
    pp: *mut Pp8,
    out: *mut P,
) -> HR {
    if out.is_null() || pp.is_null() {
        return INVALIDCALL;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = null_mut() };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    let p = unsafe { &mut *pp };
    let mut q = match pp9(p) {
        Ok(q) => q,
        Err(e) => return e,
    };
    let mut dev9: P = null_mut();
    let hr = c9!(d8(this).inner, IDirect3D9_Vtbl, CreateDevice,
        (a => u32, t => u32, hwnd => P, flags => u32, &mut q as *mut Pp9 as P => P, &mut dev9 as *mut P as P => P) -> HR);
    if hr < 0 {
        return hr;
    }
    pp8_back(p, &q);
    d8_defaults(dev9);
    if flags & D3DCREATE_FPU_PRESERVE == 0 {
        fpu_setup();
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { d8_addref(this) };
    let dev = Box::new(Dev8 {
        vtbl: &DEV8_VT,
        refs: AtomicU32::new(1),
        inner: dev9,
        d3d: this,
        map: Mutex::new(HashMap::new()),
        base_vertex: AtomicI32::new(0),
        vs: AtomicU64::new(VsBind::Fvf(0).encode()),
        ps: AtomicU32::new(0),
        tables: Mutex::new(Tables::default()),
        // F8-8: in kept_slot's order
        kept: rules::D3D8_ONLY_DEFAULTS.map(|(_, v)| AtomicU32::new(v)),
        zbias: AtomicU32::new(0),
        fpu_preserve: flags & D3DCREATE_FPU_PRESERVE != 0,
        sb_recording: AtomicU32::new(0),
        sb_vs: AtomicU64::new(VsBind::Unknown.encode()),
    });
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = Box::into_raw(dev) as P };
    log_line(&format!(
        "d3d8: device {}x{} fmt {} windowed {} swap {} -> interval {:#x}",
        q.width, q.height, q.format, q.windowed, p.swap, q.interval
    ));
    S_OK
}

// ------------------------------------------------------------------ wrapped objects

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Surface,
    Volume,
    Texture,
    Cube,
    VolTex,
    Vb,
    Ib,
    Swap,
}

/// How a wrapper lives: the lifetimes of d3d9-tables.md F8-2, which this code meets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Life {
    Own,
    Child(usize),
    Implicit,
}

#[repr(C)]
struct Obj {
    vtbl: *const c_void,
    refs: AtomicU32,
    inner: P,
    dev: *mut Dev8,
    kind: Kind,
    life: Life,
    /// `Own` textures: their `Child` wrappers; `Own` swap chains: their back buffers'.
    children: Mutex<Vec<usize>>,
    /// `Implicit` back buffers of an additional swap chain: that swap chain's wrapper (else 0).
    owner: usize,
    /// `Own`: how many owned implicit children have a count above 0. Changed, and read
    /// together with `dead`, under the device map lock only.
    pins: AtomicU32,
    /// `Own`: the count reached 0 while pinned; the last unpin frees the wrapper.
    dead: AtomicBool,
}

fn vtbl_of(kind: Kind) -> *const c_void {
    match kind {
        Kind::Surface => &SURFACE8_VT as *const _ as _,
        Kind::Volume => &VOLUME8_VT as *const _ as _,
        Kind::Texture => &TEX8_VT as *const _ as _,
        Kind::Cube => &CUBE8_VT as *const _ as _,
        Kind::VolTex => &VOLTEX8_VT as *const _ as _,
        Kind::Vb | Kind::Ib => &BUF8_VT as *const _ as _,
        Kind::Swap => &SWAP8_VT as *const _ as _,
    }
}

/// Test builds: the live wrappers, so the tests see each freed exactly once.
#[cfg(test)]
static LIVE: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn new_obj(dev: *mut Dev8, inner: P, kind: Kind, life: Life, refs: u32, owner: usize) -> *mut Obj {
    let w = Box::into_raw(Box::new(Obj {
        vtbl: vtbl_of(kind),
        refs: AtomicU32::new(refs),
        inner,
        dev,
        kind,
        life,
        children: Mutex::new(Vec::new()),
        owner,
        pins: AtomicU32::new(0),
        dead: AtomicBool::new(false),
    }));
    #[cfg(test)]
    LIVE.lock().unwrap().push(w as usize);
    w
}

/// An owned implicit wrapper's count went 0 -> 1: pin its owner.
fn pin_owner(o: &Obj) {
    // SAFETY: the device outlives its wrappers.
    let _map = unsafe { &*o.dev }
        .map
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    obj(o.owner as P).pins.fetch_add(1, Ordering::AcqRel);
}

/// An owned implicit wrapper's count went 1 -> 0: unpin its owner, and free the owner (this
/// wrapper with it) if the app released the owner meanwhile (its device reference went with that
/// Release, F8-2 item 4). `o` is dangling afterwards.
fn unpin_owner(o: &Obj) {
    let dev = o.dev;
    let owner = o.owner as P;
    let free = {
        // SAFETY: the device outlives its wrappers.
        let _map = unsafe { &*dev }
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ow = obj(owner);
        ow.pins.fetch_sub(1, Ordering::AcqRel) == 1 && ow.dead.load(Ordering::Acquire)
    };
    if free {
        // out of the map since its count reached 0; nothing references it now
        free_obj(owner as *mut Obj);
    }
}

/// Free a wrapper that is out of the map: its D3D9 reference and the box (children first).
fn free_obj(w: *mut Obj) {
    #[cfg(test)]
    {
        let mut l = LIVE.lock().unwrap();
        let Some(i) = l.iter().position(|&x| x == w as usize) else {
            // a panic cannot unwind out of the COM methods: report and stop
            eprintln!("d3d8 test: wrapper {w:?} freed twice");
            std::process::abort();
        };
        l.swap_remove(i);
    }
    // SAFETY: the caller removed `w` from the map and holds its last use.
    let b = unsafe { Box::from_raw(w) };
    let kids = std::mem::take(&mut *b.children.lock().unwrap_or_else(|e| e.into_inner()));
    if !kids.is_empty() {
        // SAFETY: the device outlives its wrappers.
        let d = unsafe { &*b.dev };
        let mut map = d.map.lock().unwrap_or_else(|e| e.into_inner());
        for &k in &kids {
            map.remove(&(obj(k as P).inner as usize));
        }
        drop(map);
        for k in kids {
            free_obj(k as *mut Obj);
        }
    }
    release(b.inner);
}

/// Free the device's implicit wrappers whose count is 0 (all of them at device destruction):
/// before Reset, which fails while a back buffer is still referenced.
fn free_idle_implicit(d: &Dev8) {
    let idle: Vec<usize> = {
        let mut map = d.map.lock().unwrap_or_else(|e| e.into_inner());
        let v: Vec<(usize, usize)> = map
            .iter()
            .filter(|(_, w)| {
                let o = obj(**w as P);
                // an owned back buffer goes with its swap chain only (freeing it here left a
                // dangling child in the owner, freed again with it)
                o.life == Life::Implicit && o.owner == 0 && o.refs.load(Ordering::Acquire) == 0
            })
            .map(|(k, w)| (*k, *w))
            .collect();
        for (k, _) in &v {
            map.remove(k);
        }
        v.into_iter().map(|(_, w)| w).collect()
    };
    for w in idle {
        free_obj(w as *mut Obj);
    }
}

/// The wrapper of a surface or volume a Get* call returned (its D3D9 reference handed over):
/// a texture level becomes a `Child` of its texture's wrapper, anything else `Implicit`.
unsafe fn wrap_got(dev: *mut Dev8, inner: P, kind: Kind) -> P {
    // SAFETY: as wrap_got_owned's.
    unsafe { wrap_got_owned(dev, inner, kind, None) }
}

/// [`wrap_got`] for an additional swap chain's back buffers: an implicit wrapper is also
/// freed with the swap chain's wrapper (`owner`), whose D3D9 swap chain owns the surface.
unsafe fn wrap_got_owned(dev: *mut Dev8, inner: P, kind: Kind, owner: Option<P>) -> P {
    if inner.is_null() {
        return null_mut();
    }
    // SAFETY: the device outlives its wrappers.
    let d = unsafe { &*dev };
    let found = {
        let map = d.map.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.get(&(inner as usize)).copied();
        // an Own wrapper's reference is taken under the lock (see `wrap`)
        if let Some(w) = w
            && obj(w as P).life == Life::Own
        {
            obj(w as P).refs.fetch_add(1, Ordering::AcqRel);
        }
        w
    };
    if let Some(w) = found {
        if obj(w as P).life != Life::Own {
            // SAFETY: children and implicit wrappers are not freed by their counts.
            unsafe { o_addref(w as P) };
        }
        release(inner);
        return w as P;
    }
    let mut t: P = null_mut();
    let g = &IDirect3DBaseTexture9::IID as *const GUID as P;
    let hr = if kind == Kind::Volume {
        c9!(inner, IDirect3DVolume9_Vtbl, GetContainer, (g => P, &mut t as *mut P as P => P) -> HR)
    } else {
        c9!(inner, IDirect3DSurface9_Vtbl, GetContainer, (g => P, &mut t as *mut P as P => P) -> HR)
    };
    let (life, refs) = if hr >= 0 && !t.is_null() {
        // the texture wrapper's new reference is the one this Get hands out
        // SAFETY: t is a live D3D9 texture whose reference wrap_tex takes over.
        (Life::Child(unsafe { wrap_tex(dev, t) } as usize), 0)
    } else {
        // SAFETY: a live device.
        unsafe { dev_addref(dev as P) };
        (Life::Implicit, 1)
    };
    let own = match (life, owner) {
        (Life::Implicit, Some(k)) => k as usize,
        _ => 0,
    };
    let w = new_obj(dev, inner, kind, life, refs, own);
    if own != 0 {
        // its first reference (the one this Get hands out); the caller holds the owner
        pin_owner(obj(w as P));
    }
    d.map
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(inner as usize, w as usize);
    let keeper = match life {
        Life::Child(parent) => Some(parent as P),
        _ => owner,
    };
    if let Some(k) = keeper {
        obj(k)
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(w as usize);
    }
    w as P
}

unsafe fn out_got(dev: *mut Dev8, hr: HR, inner: P, kind: Kind, out: *mut P) -> HR {
    // SAFETY: out checked non-null by the caller.
    unsafe {
        *out = if hr >= 0 {
            wrap_got(dev, inner, kind)
        } else {
            null_mut()
        }
    };
    hr
}

fn obj<'a>(this: P) -> &'a Obj {
    // SAFETY: `this` is one of our wrappers.
    unsafe { &*(this as *const Obj) }
}

/// The D3D9 object inside a D3D8 wrapper (null stays null).
#[inline]
fn un(p: P) -> P {
    if p.is_null() {
        null_mut()
    } else {
        obj(p).inner
    }
}

/// The wrapper of `inner`, whose reference the caller hands over: the live wrapper (one
/// more reference on it, the extra D3D9 reference dropped) or a new one.
unsafe fn wrap(dev: *mut Dev8, inner: P, kind: Kind) -> P {
    if inner.is_null() {
        return null_mut();
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    let d = unsafe { &*dev };
    let mut map = d.map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&w) = map.get(&(inner as usize)) {
        let o = obj(w as P);
        if o.life == Life::Own {
            // under the map lock: a concurrent final Release frees an Own wrapper only there
            o.refs.fetch_add(1, Ordering::AcqRel);
            drop(map);
        } else {
            drop(map);
            // SAFETY: children and implicit wrappers are not freed by their counts.
            unsafe { o_addref(w as P) };
        }
        release(inner);
        return w as P;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { dev_addref(dev as P) };
    let w = new_obj(dev, inner, kind, Life::Own, 1, 0);
    map.insert(inner as usize, w as usize);
    w as P
}

/// Wrap a D3D9 base texture of whichever type it is.
unsafe fn wrap_tex(dev: *mut Dev8, inner: P) -> P {
    if inner.is_null() {
        return null_mut();
    }
    let kind = match c9!(inner, IDirect3DResource9_Vtbl, GetType, () -> u32) {
        4 => Kind::VolTex,
        5 => Kind::Cube,
        _ => Kind::Texture,
    };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { wrap(dev, inner, kind) }
}

unsafe fn out_wrap(dev: *mut Dev8, hr: HR, inner: P, kind: Kind, out: *mut P) -> HR {
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        *out = if hr >= 0 {
            wrap(dev, inner, kind)
        } else {
            null_mut()
        }
    };
    hr
}

fn iids(kind: Kind) -> &'static [GUID] {
    match kind {
        Kind::Surface => &[IID_SURFACE8],
        Kind::Volume => &[IID_VOLUME8],
        Kind::Texture => &[IID_RESOURCE8, IID_BASETEX8, IID_TEX8],
        Kind::Cube => &[IID_RESOURCE8, IID_BASETEX8, IID_CUBE8],
        Kind::VolTex => &[IID_RESOURCE8, IID_BASETEX8, IID_VOLTEX8],
        Kind::Vb => &[IID_RESOURCE8, IID_VB8],
        Kind::Ib => &[IID_RESOURCE8, IID_IB8],
        Kind::Swap => &[IID_SWAPCHAIN8],
    }
}

unsafe extern "system" fn o_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return E_POINTER;
    }
    let o = obj(this);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    if guid_eq(riid, &IID_IUNKNOWN) || iids(o.kind).iter().any(|g| guid_eq(riid, g)) {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe {
            o_addref(this);
            *out = this;
        }
        return S_OK;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn o_addref(this: P) -> u32 {
    let o = obj(this);
    match o.life {
        // SAFETY: a child's texture wrapper outlives it.
        Life::Child(parent) => unsafe { o_addref(parent as P) },
        Life::Implicit => {
            let n = o.refs.fetch_add(1, Ordering::AcqRel) + 1;
            if n == 1 {
                // SAFETY: the device outlives its wrappers.
                unsafe { dev_addref(o.dev as P) };
                if o.owner != 0 {
                    pin_owner(o);
                }
            }
            n
        }
        Life::Own => o.refs.fetch_add(1, Ordering::AcqRel) + 1,
    }
}
unsafe extern "system" fn o_release(this: P) -> u32 {
    let o = obj(this);
    let dev = o.dev;
    match o.life {
        // SAFETY: a child's texture wrapper outlives it.
        Life::Child(parent) => return unsafe { o_release(parent as P) },
        Life::Implicit => {
            // F8-2: a release at 0 stays at 0 (the surface is not freed)
            let mut cur = o.refs.load(Ordering::Acquire);
            let n = loop {
                if cur == 0 {
                    return 0;
                }
                match o.refs.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break cur - 1,
                    Err(c) => cur = c,
                }
            };
            if n == 0 {
                if o.owner != 0 {
                    // may free `o` with its owner
                    unpin_owner(o);
                }
                // SAFETY: the reference the count held.
                unsafe { dev_release(dev as P) };
            }
            return n;
        }
        Life::Own => {}
    }
    let n = {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        let mut map = unsafe { &*dev }
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let n = o.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if n == 0 {
            map.remove(&(o.inner as usize));
            if o.pins.load(Ordering::Acquire) > 0 {
                // the app still holds one of its back buffers: the last of those frees it, and
                // F8-2 item 4: the device's count falls by one now (the held back buffer keeps
                // its own device reference)
                o.dead.store(true, Ordering::Release);
                drop(map);
                // SAFETY: the reference this wrapper held; the back buffer's keeps the device.
                unsafe { dev_release(dev as P) };
                return 0;
            }
        }
        n
    };
    if n == 0 {
        free_obj(this as *mut Obj);
        // SAFETY: the reference this wrapper held.
        unsafe { dev_release(dev as P) };
    }
    n
}
unsafe extern "system" fn o_get_device(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let d = obj(this).dev as P;
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        dev_addref(d);
        *out = d;
    }
    S_OK
}
// IDirect3DResource8 slots 4-10 and the buffers' / base textures' 11-13 sit at the same
// slots in D3D9: plain forwards.
unsafe extern "system" fn o_set_private(this: P, g: P, data: P, size: u32, flags: u32) -> HR {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, SetPrivateData, (g => P, data => P, size => u32, flags => u32) -> HR)
}
unsafe extern "system" fn o_get_private(this: P, g: P, data: P, size: P) -> HR {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, GetPrivateData, (g => P, data => P, size => P) -> HR)
}
unsafe extern "system" fn o_free_private(this: P, g: P) -> HR {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, FreePrivateData, (g => P) -> HR)
}
unsafe extern "system" fn o_set_priority(this: P, p: u32) -> u32 {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, SetPriority, (p => u32) -> u32)
}
unsafe extern "system" fn o_get_priority(this: P) -> u32 {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, GetPriority, () -> u32)
}
unsafe extern "system" fn o_preload(this: P) {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, PreLoad, () -> ())
}
unsafe extern "system" fn o_get_type(this: P) -> u32 {
    c9!(obj(this).inner, IDirect3DResource9_Vtbl, GetType, () -> u32)
}
unsafe extern "system" fn t_set_lod(this: P, l: u32) -> u32 {
    c9!(obj(this).inner, IDirect3DBaseTexture9_Vtbl, SetLOD, (l => u32) -> u32)
}
unsafe extern "system" fn t_get_lod(this: P) -> u32 {
    c9!(obj(this).inner, IDirect3DBaseTexture9_Vtbl, GetLOD, () -> u32)
}
unsafe extern "system" fn t_level_count(this: P) -> u32 {
    c9!(obj(this).inner, IDirect3DBaseTexture9_Vtbl, GetLevelCount, () -> u32)
}
unsafe extern "system" fn b_lock(this: P, off: u32, size: u32, out: P, flags: u32) -> HR {
    c9!(obj(this).inner, IDirect3DVertexBuffer9_Vtbl, Lock, (off => u32, size => u32, out => P, flags => u32) -> HR)
}
unsafe extern "system" fn b_unlock(this: P) -> HR {
    c9!(obj(this).inner, IDirect3DVertexBuffer9_Vtbl, Unlock, () -> HR)
}
unsafe extern "system" fn b_desc(this: P, out: P) -> HR {
    // D3DVERTEXBUFFER_DESC and D3DINDEXBUFFER_DESC are the same in D3D8 and D3D9.
    c9!(obj(this).inner, IDirect3DVertexBuffer9_Vtbl, GetDesc, (out => P) -> HR)
}

static BUF8_VT: Vt<14> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    o_set_private,
    o_get_private,
    o_free_private,
    o_set_priority,
    o_get_priority,
    o_preload,
    o_get_type,
    b_lock,
    b_unlock,
    b_desc,
];

/// D3DSURFACE_DESC (D3D8) from D3D9's.
unsafe fn surface_desc8(d9: &[u32; 8], out: *mut u32) {
    let size = rules::level_size(d9[0], d9[6], d9[7], 1);
    let d8 = [d9[0], d9[1], d9[2], d9[3], size, d9[4], d9[6], d9[7]];
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { std::ptr::copy_nonoverlapping(d8.as_ptr(), out, 8) };
}
/// D3DVOLUME_DESC (D3D8) from D3D9's.
unsafe fn volume_desc8(d9: &[u32; 7], out: *mut u32) {
    let size = rules::level_size(d9[0], d9[4], d9[5], d9[6]);
    let d8 = [d9[0], d9[1], d9[2], d9[3], size, d9[4], d9[5], d9[6]];
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { std::ptr::copy_nonoverlapping(d8.as_ptr(), out, 8) };
}

// IDirect3DTexture8
unsafe extern "system" fn tex_level_desc(this: P, level: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut d = [0u32; 8];
    let hr = c9!(obj(this).inner, IDirect3DTexture9_Vtbl, GetLevelDesc, (level => u32, d.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { surface_desc8(&d, out) };
    }
    hr
}
unsafe extern "system" fn tex_surface(this: P, level: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let o = obj(this);
    let mut s: P = null_mut();
    let hr = c9!(o.inner, IDirect3DTexture9_Vtbl, GetSurfaceLevel, (level => u32, &mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(o.dev, hr, s, Kind::Surface, out) }
}
unsafe extern "system" fn tex_lock(this: P, level: u32, lr: P, rect: P, flags: u32) -> HR {
    let inner = obj(this).inner;
    let mut d = [0u32; 8];
    let desc = (c9!(inner, IDirect3DTexture9_Vtbl, GetLevelDesc, (level => u32, d.as_mut_ptr() as P => P) -> HR) >= 0)
        .then_some(d);
    // SAFETY: the app's D3DLOCKED_RECT and optional RECT.
    unsafe {
        level_lock(
            lr,
            rect,
            desc,
            |r| c9!(inner, IDirect3DTexture9_Vtbl, LockRect, (level => u32, lr => P, r => P, flags => u32) -> HR),
        )
    }
}
unsafe extern "system" fn tex_unlock(this: P, level: u32) -> HR {
    c9!(obj(this).inner, IDirect3DTexture9_Vtbl, UnlockRect, (level => u32) -> HR)
}
unsafe extern "system" fn tex_dirty(this: P, rect: P) -> HR {
    c9!(obj(this).inner, IDirect3DTexture9_Vtbl, AddDirtyRect, (rect => P) -> HR)
}
static TEX8_VT: Vt<19> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    o_set_private,
    o_get_private,
    o_free_private,
    o_set_priority,
    o_get_priority,
    o_preload,
    o_get_type,
    t_set_lod,
    t_get_lod,
    t_level_count,
    tex_level_desc,
    tex_surface,
    tex_lock,
    tex_unlock,
    tex_dirty,
];

// IDirect3DCubeTexture8
unsafe extern "system" fn cube_level_desc(this: P, level: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut d = [0u32; 8];
    let hr = c9!(obj(this).inner, IDirect3DCubeTexture9_Vtbl, GetLevelDesc, (level => u32, d.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { surface_desc8(&d, out) };
    }
    hr
}
unsafe extern "system" fn cube_surface(this: P, face: u32, level: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let o = obj(this);
    let mut s: P = null_mut();
    let hr = c9!(o.inner, IDirect3DCubeTexture9_Vtbl, GetCubeMapSurface, (face => u32, level => u32, &mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(o.dev, hr, s, Kind::Surface, out) }
}
unsafe extern "system" fn cube_lock(
    this: P,
    face: u32,
    level: u32,
    lr: P,
    rect: P,
    flags: u32,
) -> HR {
    let inner = obj(this).inner;
    let size = || {
        let mut d = [0u32; 8];
        (c9!(inner, IDirect3DCubeTexture9_Vtbl, GetLevelDesc, (level => u32, d.as_mut_ptr() as P => P) -> HR) >= 0)
            .then_some((d[6], d[7]))
    };
    // SAFETY: the app's D3DLOCKED_RECT and optional RECT.
    unsafe {
        lock_validated(
            lr,
            rect,
            size,
            || c9!(inner, IDirect3DCubeTexture9_Vtbl, LockRect, (face => u32, level => u32, lr => P, rect => P, flags => u32) -> HR),
        )
    }
}

/// D3DLOCKED_RECT.
#[repr(C)]
struct LockedRect {
    pitch: i32,
    bits: P,
}

/// The format rows a lock can meet: every switch's (ATI1N and ATI2N exist only while
/// VMMATE_D3D9_CAPS=1 offers them, and then lock per texel, AT-2).
const LOCK_EXT: fmt::Ext = fmt::Ext {
    ati: true,
    msaa: true,
    compat: true,
    native: true,
};

/// F8-3: D3D8's LockRect of a 2D texture level (`desc`: its D3D9 description) checks no rectangle.
/// A rectangle Direct3D 9 takes as it is in every pool ([`rules::level_rect_direct`]) goes to
/// `lock`; any other locks the whole level (`lock` with NULL), and the application's pointer moves
/// by [`rules::level_lock_offset`] from the level's start: the unlock then uploads the whole level,
/// and nothing of ours reads or writes through the moved pointer (LK-4). A failed lock (a second
/// lock while locked) leaves the application's D3DLOCKED_RECT as it was. A level whose format is
/// unknown passes the rectangle to Direct3D 9's own checks (OWN).
unsafe fn level_lock(lr: P, rect: P, desc: Option<[u32; 8]>, lock: impl Fn(P) -> HR) -> HR {
    if lr.is_null() {
        return lock(rect);
    }
    let l = lr as *mut LockedRect;
    // SAFETY: the app's D3DLOCKED_RECT.
    let before = unsafe {
        (
            std::ptr::addr_of!((*l).pitch).read_unaligned(),
            std::ptr::addr_of!((*l).bits).read_unaligned(),
        )
    };
    // SAFETY: the app's optional RECT.
    let r = (!rect.is_null()).then(|| unsafe { (rect as *const [i32; 4]).read_unaligned() });
    let layout = desc.and_then(|d| {
        let f = fmt::info_ext(d[0], LOCK_EXT)?;
        let (block, bytes) = if f.broken_pitch() {
            ([1, 1], 1)
        } else {
            ([f.block_w, f.block_h], f.block_bytes)
        };
        Some((d[6], d[7], block, bytes))
    });
    let hr = match (r, layout) {
        (Some(r), Some((w, h, block, bytes))) if !rules::level_rect_direct(r, w, h, block) => {
            let hr = lock(null_mut());
            if hr >= 0 {
                // SAFETY: the D3DLOCKED_RECT the whole-level lock just filled.
                unsafe {
                    let pitch = std::ptr::addr_of!((*l).pitch).read_unaligned();
                    let bits = std::ptr::addr_of!((*l).bits).read_unaligned();
                    let off = rules::level_lock_offset(r, pitch, block, bytes) as isize;
                    std::ptr::addr_of_mut!((*l).bits)
                        .write_unaligned(bits.wrapping_byte_offset(off));
                }
            }
            hr
        }
        _ => lock(rect),
    };
    if hr < 0 {
        // SAFETY: the app's D3DLOCKED_RECT.
        unsafe {
            std::ptr::addr_of_mut!((*l).pitch).write_unaligned(before.0);
            std::ptr::addr_of_mut!((*l).bits).write_unaligned(before.1);
        }
    }
    hr
}

/// F8-3: D3D8's LockRect of a standalone surface or a cube face. A rectangle that is negative at
/// left or top, empty, or past the surface gives D3DERR_INVALIDCALL without locking; a NULL one
/// locks the whole surface; every failed lock sets the application's D3DLOCKED_RECT to Pitch 0
/// and pBits NULL.
unsafe fn lock_validated(
    lr: P,
    rect: P,
    size: impl FnOnce() -> Option<(u32, u32)>,
    lock: impl FnOnce() -> HR,
) -> HR {
    // SAFETY: the app's optional RECT.
    let r = (!rect.is_null()).then(|| unsafe { (rect as *const [i32; 4]).read_unaligned() });
    // OWN: a surface whose size cannot be read leaves the rectangle to Direct3D 9's own checks
    let refused = r.is_some_and(|r| size().is_some_and(|(w, h)| !rules::lock_rect_ok(r, w, h)));
    let hr = if refused { INVALIDCALL } else { lock() };
    if hr < 0 && !lr.is_null() {
        let l = lr as *mut LockedRect;
        // SAFETY: the app's D3DLOCKED_RECT (F8-3: cleared on every failed lock).
        unsafe {
            std::ptr::addr_of_mut!((*l).pitch).write_unaligned(0);
            std::ptr::addr_of_mut!((*l).bits).write_unaligned(null_mut());
        }
    }
    hr
}
unsafe extern "system" fn cube_unlock(this: P, face: u32, level: u32) -> HR {
    c9!(obj(this).inner, IDirect3DCubeTexture9_Vtbl, UnlockRect, (face => u32, level => u32) -> HR)
}
unsafe extern "system" fn cube_dirty(this: P, face: u32, rect: P) -> HR {
    c9!(obj(this).inner, IDirect3DCubeTexture9_Vtbl, AddDirtyRect, (face => u32, rect => P) -> HR)
}
static CUBE8_VT: Vt<19> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    o_set_private,
    o_get_private,
    o_free_private,
    o_set_priority,
    o_get_priority,
    o_preload,
    o_get_type,
    t_set_lod,
    t_get_lod,
    t_level_count,
    cube_level_desc,
    cube_surface,
    cube_lock,
    cube_unlock,
    cube_dirty,
];

// IDirect3DVolumeTexture8
unsafe extern "system" fn vt_level_desc(this: P, level: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut d = [0u32; 7];
    let hr = c9!(obj(this).inner, IDirect3DVolumeTexture9_Vtbl, GetLevelDesc, (level => u32, d.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { volume_desc8(&d, out) };
    }
    hr
}
unsafe extern "system" fn vt_volume(this: P, level: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let o = obj(this);
    let mut s: P = null_mut();
    let hr = c9!(o.inner, IDirect3DVolumeTexture9_Vtbl, GetVolumeLevel, (level => u32, &mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(o.dev, hr, s, Kind::Volume, out) }
}
unsafe extern "system" fn vt_lock(this: P, level: u32, lb: P, b: P, flags: u32) -> HR {
    c9!(obj(this).inner, IDirect3DVolumeTexture9_Vtbl, LockBox, (level => u32, lb => P, b => P, flags => u32) -> HR)
}
unsafe extern "system" fn vt_unlock(this: P, level: u32) -> HR {
    c9!(obj(this).inner, IDirect3DVolumeTexture9_Vtbl, UnlockBox, (level => u32) -> HR)
}
unsafe extern "system" fn vt_dirty(this: P, b: P) -> HR {
    c9!(obj(this).inner, IDirect3DVolumeTexture9_Vtbl, AddDirtyBox, (b => P) -> HR)
}
static VOLTEX8_VT: Vt<19> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    o_set_private,
    o_get_private,
    o_free_private,
    o_set_priority,
    o_get_priority,
    o_preload,
    o_get_type,
    t_set_lod,
    t_get_lod,
    t_level_count,
    vt_level_desc,
    vt_volume,
    vt_lock,
    vt_unlock,
    vt_dirty,
];

/// GetContainer of a surface or volume: the D3D8 device, or the texture's D3D8 wrapper
/// asked for by `riid`.
unsafe fn container(
    o: &Obj,
    riid: *const GUID,
    out: *mut P,
    get9: impl Fn(&GUID, *mut P) -> HR,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = null_mut() };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    if guid_eq(riid, &IID_DEVICE8) {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        return unsafe { dev_qi(o.dev as P, riid, out) };
    }
    let mut t: P = null_mut();
    if get9(&IDirect3DBaseTexture9::IID, &mut t) >= 0 && !t.is_null() {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        let w = unsafe { wrap_tex(o.dev, t) };
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        let hr = unsafe { o_qi(w, riid, out) };
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { o_release(w) };
        return hr;
    }
    // swap chain back buffers and stand-alone surfaces: their container is the device
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { dev_qi(o.dev as P, riid, out) }
}

// IDirect3DSurface8
unsafe extern "system" fn s_container(this: P, riid: *const GUID, out: *mut P) -> HR {
    let o = obj(this);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        container(
            o,
            riid,
            out,
            |g, t| c9!(o.inner, IDirect3DSurface9_Vtbl, GetContainer, (g as *const GUID as P => P, t as P => P) -> HR),
        )
    }
}
unsafe extern "system" fn s_desc(this: P, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut d = [0u32; 8];
    let hr =
        c9!(obj(this).inner, IDirect3DSurface9_Vtbl, GetDesc, (d.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { surface_desc8(&d, out) };
    }
    hr
}
std::thread_local! {
    /// VMMATE_D3D8_DEBUG: the last surface lock (surface, bits, pitch, layout rows, bytes of
    /// the last row) for the unlock's content check.
    static LAST_LOCK: std::cell::Cell<(usize, usize, i32, usize, usize)> = const { std::cell::Cell::new((0, 0, 0, 0, 0)) };
}
unsafe extern "system" fn s_lock(this: P, lr: P, rect: P, flags: u32) -> HR {
    let o = obj(this);
    let inner = o.inner;
    let lock =
        |r: P| c9!(inner, IDirect3DSurface9_Vtbl, LockRect, (lr => P, r => P, flags => u32) -> HR);
    let level_2d = matches!(o.life, Life::Child(t) if obj(t as P).kind == Kind::Texture);
    let hr = if level_2d {
        // SAFETY: the app's D3DLOCKED_RECT and optional RECT.
        unsafe { level_lock(lr, rect, surface_desc9(inner), lock) }
    } else {
        // SAFETY: the app's D3DLOCKED_RECT and optional RECT.
        unsafe {
            lock_validated(
                lr,
                rect,
                || surface_desc9(inner).map(|d| (d[6], d[7])),
                || lock(rect),
            )
        }
    };
    // LK-4: the unlock's content check reads only a rectangle inside the surface
    let record = dbg_on()
        && hr >= 0
        && !lr.is_null()
        && (rect.is_null()
            || surface_desc9(inner).is_some_and(|d| {
                // SAFETY: the app's optional lock RECT (non-null here).
                let r = unsafe { (rect as *const [i32; 4]).read_unaligned() };
                rules::lock_rect_ok(r, d[6], d[7])
            }));
    if dbg_on() && !record {
        LAST_LOCK.with(|c| c.set((0, 0, 0, 0, 0)));
    }
    if record {
        let l = lr as *const usize;
        // SAFETY: lr is the D3DLOCKED_RECT LockRect just filled.
        let (pitch, bits) = unsafe { (*l as i32, *l.add(1)) };
        // SAFETY: the app's optional lock RECT.
        let r = (!rect.is_null()).then(|| unsafe { *(rect as *const Rect) });
        let d = surface_desc9(obj(this).inner).unwrap_or_default();
        // LK-4: the span the lock covers at the reported pitch (per texel for ATI1N and ATI2N,
        // AT-2; else every block the rectangle touches), inside the surface (record checked)
        let span = r.map_or([0, 0, d[6], d[7]], |r| {
            [r.l, r.t, r.r, r.b].map(|v| v.max(0) as u32)
        });
        let (rows, last) =
            fmt::info_ext(d[0], LOCK_EXT).map_or((0, 0), |f| rules::lock_span(&f, span));
        LAST_LOCK.with(|c| c.set((this as usize, bits, pitch, rows, last)));
        dbg8!(
            40,
            "surface lock {this:?} rect {:?} flags {flags:#x} pitch {pitch} -> {hr:#x}",
            r.map(|r| (r.l, r.t, r.r, r.b))
        );
    }
    hr
}
unsafe extern "system" fn s_unlock(this: P) -> HR {
    if dbg_on() {
        let (s, bits, pitch, rows, last) = LAST_LOCK.with(|c| c.replace((0, 0, 0, 0, 0)));
        if s == this as usize && bits != 0 && pitch > 0 && rows > 0 && last > 0 {
            let d = surface_desc9(obj(this).inner).unwrap_or_default();
            let n = (pitch as usize) * (rows - 1) + last.min(pitch as usize);
            // SAFETY: the lock covers `rows` layout rows at `pitch` from bits, `last` bytes of the last.
            let b = unsafe { std::slice::from_raw_parts(bits as *const u8, n) };
            let nz = b.iter().filter(|x| **x != 0).count();
            let alpha_nz = b.chunks(4).filter(|p| p.len() == 4 && p[3] != 0).count();
            dbg8!(
                40,
                "surface unlock {this:?} {}x{} fmt {} pool {}: {nz} of {n} bytes non-zero, {alpha_nz} texels alpha>0",
                d[6],
                d[7],
                d[0],
                d[3]
            );
        }
    }
    c9!(obj(this).inner, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR)
}
static SURFACE8_VT: Vt<11> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    o_set_private,
    o_get_private,
    o_free_private,
    s_container,
    s_desc,
    s_lock,
    s_unlock,
];

// IDirect3DVolume8 (D3D9's volume has no Resource base either: same slots up to GetContainer)
unsafe extern "system" fn v_container(this: P, riid: *const GUID, out: *mut P) -> HR {
    let o = obj(this);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        container(
            o,
            riid,
            out,
            |g, t| c9!(o.inner, IDirect3DVolume9_Vtbl, GetContainer, (g as *const GUID as P => P, t as P => P) -> HR),
        )
    }
}
unsafe extern "system" fn v_desc(this: P, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut d = [0u32; 7];
    let hr = c9!(obj(this).inner, IDirect3DVolume9_Vtbl, GetDesc, (d.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { volume_desc8(&d, out) };
    }
    hr
}
unsafe extern "system" fn v_lock(this: P, lb: P, b: P, flags: u32) -> HR {
    c9!(obj(this).inner, IDirect3DVolume9_Vtbl, LockBox, (lb => P, b => P, flags => u32) -> HR)
}
unsafe extern "system" fn v_unlock(this: P) -> HR {
    c9!(obj(this).inner, IDirect3DVolume9_Vtbl, UnlockBox, () -> HR)
}
unsafe extern "system" fn v_set_private(this: P, g: P, data: P, size: u32, flags: u32) -> HR {
    c9!(obj(this).inner, IDirect3DVolume9_Vtbl, SetPrivateData, (g => P, data => P, size => u32, flags => u32) -> HR)
}
unsafe extern "system" fn v_get_private(this: P, g: P, data: P, size: P) -> HR {
    c9!(obj(this).inner, IDirect3DVolume9_Vtbl, GetPrivateData, (g => P, data => P, size => P) -> HR)
}
unsafe extern "system" fn v_free_private(this: P, g: P) -> HR {
    c9!(obj(this).inner, IDirect3DVolume9_Vtbl, FreePrivateData, (g => P) -> HR)
}
static VOLUME8_VT: Vt<11> = vt![
    o_qi,
    o_addref,
    o_release,
    o_get_device,
    v_set_private,
    v_get_private,
    v_free_private,
    v_container,
    v_desc,
    v_lock,
    v_unlock,
];

// IDirect3DSwapChain8
unsafe extern "system" fn sc_present(this: P, src: P, dst: P, hwnd: P, dirty: P) -> HR {
    c9!(obj(this).inner, IDirect3DSwapChain9_Vtbl, Present, (src => P, dst => P, hwnd => P, dirty => P, 0 => u32) -> HR)
}
unsafe extern "system" fn sc_back_buffer(this: P, i: u32, t: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let o = obj(this);
    let mut s: P = null_mut();
    let hr = c9!(o.inner, IDirect3DSwapChain9_Vtbl, GetBackBuffer, (i => u32, t => u32, &mut s as *mut P as P => P) -> HR);
    if hr < 0 {
        return hr; // the app's pointer stays as it was
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = wrap_got_owned(o.dev, s, Kind::Surface, Some(this)) };
    hr
}
static SWAP8_VT: Vt<5> = vt![o_qi, o_addref, o_release, sc_present, sc_back_buffer];

// ------------------------------------------------------------------ IDirect3DDevice8

struct Vs8 {
    decl9: P,
    vs9: P,
    decl: Vec<u32>,
    func: Vec<u32>,
    consts: Vec<(u32, Vec<f32>)>,
}
struct Ps8 {
    ps9: P,
    func: Vec<u32>,
}

/// Cached D3D8 vertex shader binding: distinguishes an unknown cache from a known
/// fixed-function word (any u32, including 0, u32::MAX, or an unissued/deleted
/// candidate-shaped word) and a known live vertex shader handle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VsBind {
    Unknown,
    Fvf(u32),
    Handle(u32),
}

impl VsBind {
    const UNKNOWN: u64 = 0;
    const FVF: u64 = 1 << 32;
    const HANDLE: u64 = 2 << 32;

    const fn encode(self) -> u64 {
        match self {
            Self::Unknown => Self::UNKNOWN,
            Self::Fvf(v) => Self::FVF | v as u64,
            Self::Handle(h) => Self::HANDLE | h as u64,
        }
    }

    const fn decode(raw: u64) -> Self {
        match raw & !(u32::MAX as u64) {
            Self::FVF => Self::Fvf(raw as u32),
            Self::HANDLE => Self::Handle(raw as u32),
            _ => Self::Unknown,
        }
    }
}

#[derive(Default)]
struct Tables {
    vs: Vec<Option<Vs8>>,
    ps: Vec<Option<Ps8>>,
    /// State blocks: the D3D9 block and the D3D8 vertex shader binding it holds (None: the
    /// block does not hold vertex shader state).
    sb: Vec<Option<(P, Option<VsBind>)>>,
}

// SAFETY: the raw D3D9 pointers in the tables are free-threaded COM objects.
unsafe impl Send for Tables {}

#[repr(C)]
struct Dev8 {
    vtbl: *const Vt<97>,
    refs: AtomicU32,
    inner: P,
    d3d: P,
    /// D3D9 object -> its live D3D8 wrapper.
    map: Mutex<HashMap<usize, usize>>,
    base_vertex: AtomicI32,
    /// Current vertex shader binding (`VsBind`, encoded in u64) and pixel shader handle.
    vs: AtomicU64,
    ps: AtomicU32,
    tables: Mutex<Tables>,
    /// D3D8-only render states D3D9 does not have: LINEPATTERN, ZVISIBLE, EDGEANTIALIAS,
    /// PATCHSEGMENTS (rules::D3D8_ONLY_DEFAULTS's order).
    kept: [AtomicU32; 4],
    /// ZB-3: the ZBIAS value last set.
    zbias: AtomicU32,
    /// F8-1: created with D3DCREATE_FPU_PRESERVE (Reset leaves the control word alone too).
    fpu_preserve: bool,
    sb_recording: AtomicU32,
    /// The last vertex shader binding set while recording a state block (`VsBind::Unknown`: none).
    sb_vs: AtomicU64,
}

// SAFETY: every field is either atomic, locked or a free-threaded COM pointer.
unsafe impl Sync for Dev8 {}

fn dev<'a>(this: P) -> &'a Dev8 {
    // SAFETY: `this` is a Dev8 made by d8_create_device.
    unsafe { &*(this as *const Dev8) }
}
#[inline]
fn d9(this: P) -> P {
    dev(this).inner
}

macro_rules! dfwd {
    ($name:ident, $m:ident, ($($a:ident : $t:ty),*) -> $r:ty) => {
        unsafe extern "system" fn $name(this: P $(, $a: $t)*) -> $r {
            c9!(d9(this), IDirect3DDevice9_Vtbl, $m, ($($a => $t),*) -> $r)
        }
    };
}

unsafe extern "system" fn dev_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_DEVICE8) {
            dev_addref(this);
            *out = this;
            return S_OK;
        }
        *out = null_mut();
    }
    E_NOINTERFACE
}
unsafe extern "system" fn dev_addref(this: P) -> u32 {
    dev(this).refs.fetch_add(1, Ordering::AcqRel) + 1
}
unsafe extern "system" fn dev_release(this: P) -> u32 {
    let n = dev(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        // SAFETY: last reference (wrappers hold device references, so none is left).
        let b = unsafe { Box::from_raw(this as *mut Dev8) };
        free_idle_implicit(&b);
        let t = std::mem::take(&mut *b.tables.lock().unwrap_or_else(|e| e.into_inner()));
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe {
            for v in t.vs.into_iter().flatten() {
                release_vs(&v);
            }
            for p in t.ps.into_iter().flatten() {
                release(p.ps9);
            }
            for (s, _) in t.sb.into_iter().flatten() {
                release(s);
            }
            release(b.inner);
            d8_release(b.d3d);
        }
    }
    n
}
fn release_vs(v: &Vs8) {
    release(v.decl9);
    if !v.vs9.is_null() {
        release(v.vs9);
    }
}

dfwd!(dev_test_coop, TestCooperativeLevel, () -> HR);
dfwd!(dev_tex_mem, GetAvailableTextureMem, () -> u32);
unsafe extern "system" fn dev_discard_bytes(this: P, _bytes: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, EvictManagedResources, () -> HR)
}
unsafe extern "system" fn dev_get_d3d(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this).d3d;
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        d8_addref(d);
        *out = d;
    }
    S_OK
}
unsafe extern "system" fn dev_caps(this: P, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut c9 = [0u32; 80];
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetDeviceCaps, (c9.as_mut_ptr() as P => P) -> HR);
    if hr >= 0 {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { caps_out(&c9, out) };
    }
    hr
}
unsafe extern "system" fn dev_display_mode(this: P, out: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetDisplayMode, (0 => u32, out => P) -> HR)
}
dfwd!(dev_creation, GetCreationParameters, (out: P) -> HR);
unsafe extern "system" fn dev_cursor_props(this: P, x: u32, y: u32, s: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetCursorProperties, (x => u32, y => u32, un(s) => P) -> HR)
}
dfwd!(dev_cursor_pos, SetCursorPosition, (x: u32, y: u32, flags: u32) -> ());
dfwd!(dev_show_cursor, ShowCursor, (show: i32) -> i32);
unsafe extern "system" fn dev_add_swapchain(this: P, pp: *mut Pp8, out: *mut P) -> HR {
    if out.is_null() || pp.is_null() {
        return INVALIDCALL;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = null_mut() };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    let p = unsafe { &mut *pp };
    let mut q = match pp9(p) {
        Ok(q) => q,
        Err(e) => return e,
    };
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateAdditionalSwapChain,
        (&mut q as *mut Pp9 as P => P, &mut s as *mut P as P => P) -> HR);
    if hr >= 0 {
        p.count = q.count;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, s, Kind::Swap, out) }
}
/// F8-2 items 3 and 4: whether the application holds a back buffer of the device's swap chain or
/// of an additional one (an implicit wrapper above 0 whose D3D9 surface a swap chain contains).
fn back_buffer_held(d: &Dev8) -> bool {
    let map = d.map.lock().unwrap_or_else(|e| e.into_inner());
    map.values().any(|&w| {
        let o = obj(w as P);
        if o.life != Life::Implicit || o.refs.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut sc: P = null_mut();
        let g = &IDirect3DSwapChain9::IID as *const GUID as P;
        let hr = c9!(o.inner, IDirect3DSurface9_Vtbl, GetContainer, (g => P, &mut sc as *mut P as P => P) -> HR);
        if hr < 0 || sc.is_null() {
            return false;
        }
        release(sc);
        true
    })
}
unsafe extern "system" fn dev_reset(this: P, pp: *mut Pp8) -> HR {
    if pp.is_null() {
        return INVALIDCALL;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    let p = unsafe { &mut *pp };
    let mut q = match pp9(p) {
        Ok(q) => q,
        Err(e) => return e,
    };
    let d = dev(this);
    // F8-1: Reset loads the control word as CreateDevice does
    if !d.fpu_preserve {
        fpu_setup();
    }
    // F8-2 items 3 and 4: a back buffer the application holds fails the Reset, which frees
    // nothing and adds no device reference (OWN)
    if back_buffer_held(d) {
        return DEVICELOST;
    }
    // idle back buffer and depth wrappers hold D3D9 references Reset would refuse
    free_idle_implicit(d);
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, Reset, (&mut q as *mut Pp9 as P => P) -> HR);
    if hr >= 0 {
        pp8_back(p, &q);
        d8_defaults(d.inner);
        // F8-8: the four D3D8-only states read their starting values again
        for (k, (_, v)) in d.kept.iter().zip(rules::D3D8_ONLY_DEFAULTS) {
            k.store(v, Ordering::Relaxed);
        }
        d.base_vertex.store(0, Ordering::Relaxed);
        d.vs.store(VsBind::Fvf(0).encode(), Ordering::Relaxed);
        d.ps.store(0, Ordering::Relaxed);
    }
    hr
}
unsafe extern "system" fn dev_present(this: P, src: P, dst: P, hwnd: P, dirty: P) -> HR {
    if dbg_on() {
        let r = |p: P| {
            (!p.is_null())
                // SAFETY: the app's optional RECTs.
                .then(|| unsafe { *(p as *const Rect) })
                .map(|r| (r.l, r.t, r.r, r.b))
        };
        dbg8!(5, "present src {:?} dst {:?} hwnd {hwnd:?}", r(src), r(dst));
        if std::env::var("VMMATE_D3D8_DEBUG_MARK").is_ok() {
            // a red 64x64 mark at the back buffer's origin: tells drawing from presenting
            let mut bb: P = null_mut();
            let d = d9(this);
            if c9!(d, IDirect3DDevice9_Vtbl, GetBackBuffer, (0 => u32, 0 => u32, 0 => u32, &mut bb as *mut P as P => P) -> HR)
                >= 0
            {
                let rc = Rect {
                    l: 0,
                    t: 0,
                    r: 64,
                    b: 64,
                };
                c9!(d, IDirect3DDevice9_Vtbl, ColorFill, (bb => P, &rc as *const Rect as P => P, 0xffff_0000 => u32) -> HR);
                release(bb);
            }
        }
    }
    c9!(d9(this), IDirect3DDevice9_Vtbl, Present, (src => P, dst => P, hwnd => P, dirty => P) -> HR)
}
unsafe extern "system" fn dev_back_buffer(this: P, i: u32, t: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetBackBuffer, (0 => u32, i => u32, t => u32, &mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(this as *mut Dev8, hr, s, Kind::Surface, out) }
}
unsafe extern "system" fn dev_raster_status(this: P, out: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetRasterStatus, (0 => u32, out => P) -> HR)
}
unsafe extern "system" fn dev_set_gamma(this: P, flags: u32, ramp: P) {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetGammaRamp, (0 => u32, flags => u32, ramp => P) -> ())
}
unsafe extern "system" fn dev_get_gamma(this: P, ramp: P) {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetGammaRamp, (0 => u32, ramp => P) -> ())
}
unsafe extern "system" fn dev_create_texture(
    this: P,
    w: u32,
    h: u32,
    levels: u32,
    usage: u32,
    f: u32,
    pool: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut t: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateTexture,
        (w => u32, h => u32, levels => u32, usage => u32, f => u32, pool => u32, &mut t as *mut P as P => P, null_mut() => P) -> HR);
    dbg8!(
        40,
        "create texture {w}x{h} levels {levels} usage {usage:#x} fmt {f} pool {pool} -> {hr:#x}"
    );
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, t, Kind::Texture, out) }
}
unsafe extern "system" fn dev_create_voltex(
    this: P,
    w: u32,
    h: u32,
    d: u32,
    levels: u32,
    usage: u32,
    f: u32,
    pool: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut t: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateVolumeTexture,
        (w => u32, h => u32, d => u32, levels => u32, usage => u32, f => u32, pool => u32, &mut t as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, t, Kind::VolTex, out) }
}
unsafe extern "system" fn dev_create_cube(
    this: P,
    edge: u32,
    levels: u32,
    usage: u32,
    f: u32,
    pool: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut t: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateCubeTexture,
        (edge => u32, levels => u32, usage => u32, f => u32, pool => u32, &mut t as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, t, Kind::Cube, out) }
}
unsafe extern "system" fn dev_create_vb(
    this: P,
    len: u32,
    usage: u32,
    fvf: u32,
    pool: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut b: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateVertexBuffer,
        (len => u32, usage => u32, fvf => u32, pool => u32, &mut b as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, b, Kind::Vb, out) }
}
unsafe extern "system" fn dev_create_ib(
    this: P,
    len: u32,
    usage: u32,
    f: u32,
    pool: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut b: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateIndexBuffer,
        (len => u32, usage => u32, f => u32, pool => u32, &mut b as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, b, Kind::Ib, out) }
}
unsafe extern "system" fn dev_create_rt(
    this: P,
    w: u32,
    h: u32,
    f: u32,
    ms: u32,
    lockable: i32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateRenderTarget,
        (w => u32, h => u32, f => u32, ms => u32, 0 => u32, lockable => i32, &mut s as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, s, Kind::Surface, out) }
}
unsafe extern "system" fn dev_create_ds(
    this: P,
    w: u32,
    h: u32,
    f: u32,
    ms: u32,
    out: *mut P,
) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateDepthStencilSurface,
        (w => u32, h => u32, f => u32, ms => u32, 0 => u32, 0 => i32, &mut s as *mut P as P => P, null_mut() => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, s, Kind::Surface, out) }
}
/// D3D8 image surfaces are lockable CPU surfaces of any format the runtime knows.
unsafe extern "system" fn dev_create_image(this: P, w: u32, h: u32, f: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let mut hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateOffscreenPlainSurface,
        (w => u32, h => u32, f => u32, POOL_SYSTEMMEM => u32, &mut s as *mut P as P => P, null_mut() => P) -> HR);
    if hr < 0 {
        hr = c9!(d9(this), IDirect3DDevice9_Vtbl, CreateOffscreenPlainSurface,
            (w => u32, h => u32, f => u32, POOL_SCRATCH => u32, &mut s as *mut P as P => P, null_mut() => P) -> HR);
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, s, Kind::Surface, out) }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

fn surface_desc9(s: P) -> Option<[u32; 8]> {
    let mut d = [0u32; 8];
    (c9!(s, IDirect3DSurface9_Vtbl, GetDesc, (d.as_mut_ptr() as P => P) -> HR) >= 0).then_some(d)
}

/// One rectangle by CPU copy: both surfaces locked, rows copied (same format).
unsafe fn copy_locked(src: P, sr: &Rect, dst: P, dr: &Rect, format: u32) -> HR {
    // an empty rectangle copies nothing (dev_copy_rects refuses them, F8-4; a 0 width or height
    // would round up to one block past the surface's edge)
    if sr.r <= sr.l || sr.b <= sr.t {
        return S_OK;
    }
    // F8-4a: ATI1N and ATI2N lock one byte per texel (AT-2) over memory in the block layout, so
    // their copy goes by blocks over the whole surfaces' memory
    if matches!(format, fmt::d3dfmt::ATI1 | fmt::d3dfmt::ATI2) {
        // SAFETY: as this function's.
        return unsafe { copy_locked_blocks(src, sr, dst, dr, format) };
    }
    let Some(f) = fmt::info(format) else {
        return INVALIDCALL;
    };
    let (w, h) = ((sr.r - sr.l) as u32, (sr.b - sr.t) as u32);
    let mut sl = [0usize; 2];
    let mut dl = [0usize; 2];
    let hr = c9!(src, IDirect3DSurface9_Vtbl, LockRect, (sl.as_mut_ptr() as P => P, sr as *const Rect as P => P, LOCK_READONLY => u32) -> HR);
    if hr < 0 {
        return hr;
    }
    let hr = c9!(dst, IDirect3DSurface9_Vtbl, LockRect, (dl.as_mut_ptr() as P => P, dr as *const Rect as P => P, 0 => u32) -> HR);
    if hr < 0 {
        c9!(src, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
        return hr;
    }
    let (sp, dp) = (sl[0] as i32 as isize, dl[0] as i32 as isize);
    let row = f.row_bytes(w) as usize;
    for y in 0..f.rows(h) as isize {
        // SAFETY: both locks cover `rows` rows of `row` bytes at their pitches.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (sl[1] as *const u8).offset(y * sp),
                (dl[1] as *mut u8).offset(y * dp),
                row,
            );
        }
    }
    c9!(dst, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
    c9!(src, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
    S_OK
}

/// F8-4a: the CPU copy of an ATI1N or ATI2N rectangle (on the grid, inside both surfaces): both
/// surfaces locked whole, and the 4 x 4 blocks the rectangle covers copied in the block layout the
/// memory holds (BC4 / BC5, AT-1), whose rows of blocks lie the D3D9 layout's pitch apart, not the
/// per-texel pitch the lock reports (AT-2). Each surface's memory is bounded by its layout's size.
unsafe fn copy_locked_blocks(src: P, sr: &Rect, dst: P, dr: &Rect, format: u32) -> HR {
    let (Some(sd), Some(dd)) = (surface_desc9(src), surface_desc9(dst)) else {
        return INVALIDCALL;
    };
    let Some(f) = fmt::info(format) else {
        return INVALIDCALL;
    };
    let to_u = |v: i32| u32::try_from(v).ok();
    let (Some(l), Some(t), Some(r), Some(b), Some(x), Some(y)) = (
        to_u(sr.l),
        to_u(sr.t),
        to_u(sr.r),
        to_u(sr.b),
        to_u(dr.l),
        to_u(dr.t),
    ) else {
        return INVALIDCALL;
    };
    let mut sl = [0usize; 2];
    let mut dl = [0usize; 2];
    let hr = c9!(src, IDirect3DSurface9_Vtbl, LockRect, (sl.as_mut_ptr() as P => P, null_mut() => P, LOCK_READONLY => u32) -> HR);
    if hr < 0 {
        return hr;
    }
    let hr = c9!(dst, IDirect3DSurface9_Vtbl, LockRect, (dl.as_mut_ptr() as P => P, null_mut() => P, 0 => u32) -> HR);
    if hr < 0 {
        c9!(src, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
        return hr;
    }
    let (sn, dn) = (f.surface_bytes(sd[6], sd[7]), f.surface_bytes(dd[6], dd[7]));
    let ok =
        sl[1] != 0 && dl[1] != 0 && sn <= isize::MAX as usize && dn <= isize::MAX as usize && {
            // SAFETY: a whole-surface lock gives the start of the surface's memory, which holds at least
            // its D3D9 layout (Format::level_bytes); the two surfaces differ.
            let (s, d) = unsafe {
                (
                    std::slice::from_raw_parts(sl[1] as *const u8, sn),
                    std::slice::from_raw_parts_mut(dl[1] as *mut u8, dn),
                )
            };
            rules::copy_blocks(
                s,
                f.pitch(sd[6]) as usize,
                [l, t, r, b],
                d,
                f.pitch(dd[6]) as usize,
                [x, y],
                f.block_bytes as usize,
            )
        };
    c9!(dst, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
    c9!(src, IDirect3DSurface9_Vtbl, UnlockRect, () -> HR);
    if ok { S_OK } else { INVALIDCALL }
}

/// CopyRects: D3D8's any-pool, no-scaling copy (d3d9-tables.md F8-4). GPU surfaces copy on the
/// GPU (UpdateSurface from CPU pools, StretchRect between GPU surfaces, GetRenderTargetData
/// for a whole render target into memory); everything else is a locked CPU copy.
unsafe extern "system" fn dev_copy_rects(
    this: P,
    src8: P,
    rects: *const Rect,
    n: u32,
    dst8: P,
    points: *const [i32; 2],
) -> HR {
    let (src, dst) = (un(src8), un(dst8));
    if src.is_null() || dst.is_null() || src == dst {
        return INVALIDCALL;
    }
    let (Some(sd), Some(dd)) = (surface_desc9(src), surface_desc9(dst)) else {
        return INVALIDCALL;
    };
    // F8-4: the same format; depth stencil surfaces refused
    let depth =
        |d: &[u32; 8]| d[1] & USAGE_DEPTHSTENCIL != 0 || fmt::info(d[0]).is_some_and(|f| f.depth);
    if sd[0] != dd[0] || depth(&sd) || depth(&dd) {
        return INVALIDCALL;
    }
    let dev9 = d9(this);
    // F8-4: a NULL array copies the whole surface to (0, 0), the point array not read; a count of 0
    // with an array copies nothing
    let whole = rects.is_null();
    if !whole && n == 0 {
        return S_OK;
    }
    // F8-4a: block formats copy whole 4 x 4 blocks on every path
    let blocks = rules::copies_blocks(sd[0]);
    let count = if whole { 1 } else { n as usize };
    let pair = |i: usize| -> Option<(Rect, Rect)> {
        let sr = if whole {
            [
                0,
                0,
                i32::try_from(sd[6]).unwrap_or(i32::MAX),
                i32::try_from(sd[7]).unwrap_or(i32::MAX),
            ]
        } else {
            // SAFETY: the app's array of n rects (i < n).
            let r = unsafe { rects.add(i).read_unaligned() };
            [r.l, r.t, r.r, r.b]
        };
        // F8-4: a NULL point array puts each rectangle at its source position
        let at = if whole || points.is_null() {
            [sr[0], sr[1]]
        } else {
            // SAFETY: the app's array of n points (i < n).
            unsafe { points.add(i).read_unaligned() }
        };
        // F8-4: each rectangle inside both surfaces, not empty; F8-4a: block formats on the grid
        let [l, t, r, b] = rules::copy_rect_dest(sr, at, [sd[6], sd[7]], [dd[6], dd[7]], blocks)?;
        let [sl, st, srr, sb] = sr;
        Some((
            Rect {
                l: sl,
                t: st,
                r: srr,
                b: sb,
            },
            Rect { l, t, r, b },
        ))
    };
    // every rectangle is checked before the first copy, so a refused call copies nothing (OWN)
    if (0..count).any(|i| pair(i).is_none()) {
        return INVALIDCALL;
    }
    for i in 0..count {
        let Some((sr, dr)) = pair(i) else {
            return INVALIDCALL;
        };
        let sr = &sr;
        let (sp, dp) = (sd[3], dd[3]);
        let mut hr = INVALIDCALL;
        if sp != POOL_DEFAULT && dp == POOL_DEFAULT {
            hr = c9!(dev9, IDirect3DDevice9_Vtbl, UpdateSurface,
                (src => P, sr as *const Rect as P => P, dst => P, &dr as *const Rect as P => P) -> HR);
        } else if sp == POOL_DEFAULT && dp == POOL_DEFAULT {
            hr = c9!(dev9, IDirect3DDevice9_Vtbl, StretchRect,
                (src => P, sr as *const Rect as P => P, dst => P, &dr as *const Rect as P => P, 0 => u32) -> HR);
        } else if sp == POOL_DEFAULT
            && dp == POOL_SYSTEMMEM
            && sd[1] == 1
            && sd[2] & 1 != 0
            && count == 1
            && sd[6] == dd[6]
            && sd[7] == dd[7]
            && dr.l == 0
            && dr.t == 0
            && sr.l == 0
            && sr.t == 0
            && sr.r == sd[6] as i32
            && sr.b == sd[7] as i32
        {
            hr = c9!(dev9, IDirect3DDevice9_Vtbl, GetRenderTargetData, (src => P, dst => P) -> HR);
        }
        if hr < 0 {
            // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
            hr = unsafe { copy_locked(src, sr, dst, &dr, sd[0]) };
        }
        if hr < 0 {
            return hr;
        }
    }
    S_OK
}
unsafe extern "system" fn dev_update_texture(this: P, src: P, dst: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, UpdateTexture, (un(src) => P, un(dst) => P) -> HR)
}
unsafe extern "system" fn dev_front_buffer(this: P, dst: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetFrontBufferData, (0 => u32, un(dst) => P) -> HR)
}
unsafe extern "system" fn dev_set_rt(this: P, rt: P, ds: P) -> HR {
    let d = d9(this);
    if !rt.is_null() {
        let hr = c9!(d, IDirect3DDevice9_Vtbl, SetRenderTarget, (0 => u32, un(rt) => P) -> HR);
        if hr < 0 {
            return hr;
        }
    }
    c9!(d, IDirect3DDevice9_Vtbl, SetDepthStencilSurface, (un(ds) => P) -> HR)
}
unsafe extern "system" fn dev_get_rt(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetRenderTarget, (0 => u32, &mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(this as *mut Dev8, hr, s, Kind::Surface, out) }
}
unsafe extern "system" fn dev_get_ds(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut s: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetDepthStencilSurface, (&mut s as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_got(this as *mut Dev8, hr, s, Kind::Surface, out) }
}
dfwd!(dev_begin_scene, BeginScene, () -> HR);
dfwd!(dev_end_scene, EndScene, () -> HR);
dfwd!(dev_clear, Clear, (n: u32, rects: P, flags: u32, color: u32, z: f32, stencil: u32) -> HR);
unsafe extern "system" fn dev_set_transform(this: P, s: u32, m: P) -> HR {
    if dbg_on() && !m.is_null() {
        // SAFETY: the app's D3DMATRIX.
        let f = unsafe { std::slice::from_raw_parts(m as *const f32, 16) };
        dbg8!(20, "transform {s} = {f:?}");
    }
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetTransform, (s => u32, m => P) -> HR)
}
dfwd!(dev_get_transform, GetTransform, (s: u32, m: P) -> HR);
dfwd!(dev_mul_transform, MultiplyTransform, (s: u32, m: P) -> HR);
unsafe extern "system" fn dev_set_viewport(this: P, v: P) -> HR {
    if dbg_on() && !v.is_null() {
        // SAFETY: the app's D3DVIEWPORT8 (4 dwords, 2 floats).
        let d = unsafe { std::slice::from_raw_parts(v as *const u32, 6) };
        dbg8!(
            10,
            "viewport {:?} z {} {}",
            &d[..4],
            f32::from_bits(d[4]),
            f32::from_bits(d[5])
        );
    }
    if v.is_null() {
        return INVALIDCALL;
    }
    // D3D8 refuses a viewport past the render target (d3d9-tables.md F8-5); D3D9 clips it
    // SAFETY: the app's D3DVIEWPORT8 (X, Y, Width, Height first).
    let [x, y, w, h] = unsafe { *(v as *const [u32; 4]) };
    let dev9 = d9(this);
    let mut rt: P = null_mut();
    if c9!(dev9, IDirect3DDevice9_Vtbl, GetRenderTarget, (0 => u32, &mut rt as *mut P as P => P) -> HR)
        >= 0
        && !rt.is_null()
    {
        let desc = surface_desc9(rt);
        release(rt);
        if let Some(d) = desc
            && (x.checked_add(w).is_none_or(|r| r > d[6])
                || y.checked_add(h).is_none_or(|b| b > d[7]))
        {
            return INVALIDCALL;
        }
    }
    c9!(dev9, IDirect3DDevice9_Vtbl, SetViewport, (v => P) -> HR)
}
dfwd!(dev_get_viewport, GetViewport, (v: P) -> HR);
dfwd!(dev_set_material, SetMaterial, (m: P) -> HR);
dfwd!(dev_get_material, GetMaterial, (m: P) -> HR);
dfwd!(dev_set_light, SetLight, (i: u32, l: P) -> HR);
dfwd!(dev_get_light, GetLight, (i: u32, l: P) -> HR);
dfwd!(dev_light_enable, LightEnable, (i: u32, on: i32) -> HR);
dfwd!(dev_get_light_enable, GetLightEnable, (i: u32, on: P) -> HR);
dfwd!(dev_set_clip_plane, SetClipPlane, (i: u32, p: P) -> HR);
dfwd!(dev_get_clip_plane, GetClipPlane, (i: u32, p: P) -> HR);

fn kept_slot(state: u32) -> usize {
    match state {
        rules::D3DRS_LINEPATTERN => 0,
        rules::D3DRS_ZVISIBLE => 1,
        rules::D3DRS_EDGEANTIALIAS => 2,
        _ => 3,
    }
}
unsafe extern "system" fn dev_set_rs(this: P, state: u32, value: u32) -> HR {
    dbg8!(150, "rs {state} = {value:#x}");
    let d = dev(this);
    match rules::render_state(state, value) {
        rules::Rs::Same(s, v) => {
            c9!(d.inner, IDirect3DDevice9_Vtbl, SetRenderState, (s => u32, v => u32) -> HR)
        }
        rules::Rs::DepthBias(b) => {
            let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, SetRenderState, (rules::D3DRS_DEPTHBIAS => u32, b => u32) -> HR);
            if hr >= 0 {
                d.zbias.store(value, Ordering::Relaxed);
            }
            hr
        }
        rules::Rs::SoftwareVp(on) => {
            c9!(d.inner, IDirect3DDevice9_Vtbl, SetSoftwareVertexProcessing, (on as i32 => i32) -> HR)
        }
        rules::Rs::Kept => {
            d.kept[kept_slot(state)].store(value, Ordering::Relaxed);
            S_OK
        }
    }
}
unsafe extern "system" fn dev_get_rs(this: P, state: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    match rules::render_state(state, 0) {
        rules::Rs::Same(s, _) => {
            c9!(d.inner, IDirect3DDevice9_Vtbl, GetRenderState, (s => u32, out as P => P) -> HR)
        }
        rules::Rs::DepthBias(_) => {
            let mut b = 0u32;
            let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, GetRenderState, (rules::D3DRS_DEPTHBIAS => u32, &mut b as *mut u32 as P => P) -> HR);
            // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
            unsafe { *out = rules::zbias_get(d.zbias.load(Ordering::Relaxed), b) };
            hr
        }
        rules::Rs::SoftwareVp(_) => {
            // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
            unsafe {
                *out = c9!(d.inner, IDirect3DDevice9_Vtbl, GetSoftwareVertexProcessing, () -> i32)
                    as u32
            };
            S_OK
        }
        rules::Rs::Kept => {
            // F8-8: the value last set, from rules::D3D8_ONLY_DEFAULTS at creation; Reset keeps it
            // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
            unsafe { *out = d.kept[kept_slot(state)].load(Ordering::Relaxed) };
            S_OK
        }
    }
}

// State blocks: D3D8 tokens are table indices + 1.
fn sb_token(t: &mut Tables, sb: P, vs: Option<VsBind>) -> u32 {
    if let Some(i) = t.sb.iter().position(Option::is_none) {
        t.sb[i] = Some((sb, vs));
        return i as u32 + 1;
    }
    t.sb.push(Some((sb, vs)));
    t.sb.len() as u32
}
fn sb_slot(t: &mut Tables, token: u32) -> Option<&mut (P, Option<VsBind>)> {
    token
        .checked_sub(1)
        .and_then(|i| t.sb.get_mut(i as usize))
        .and_then(Option::as_mut)
}
/// The vertex shader binding a D3D8 query or state block sees: the cached one, or D3D9's FVF
/// when a state block apply or bound-shader delete left it unknown.
fn current_vs_bind(d: &Dev8) -> VsBind {
    match VsBind::decode(d.vs.load(Ordering::Relaxed)) {
        VsBind::Unknown => {
            let mut fvf = 0u32;
            c9!(d.inner, IDirect3DDevice9_Vtbl, GetFVF, (&mut fvf as *mut u32 as P => P) -> HR);
            VsBind::Fvf(fvf)
        }
        bind => bind,
    }
}
/// The vertex shader handle a D3D8 query reports.
fn current_vs(d: &Dev8) -> u32 {
    match current_vs_bind(d) {
        VsBind::Fvf(v) | VsBind::Handle(v) => v,
        VsBind::Unknown => 0,
    }
}
unsafe extern "system" fn dev_begin_sb(this: P) -> HR {
    let d = dev(this);
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, BeginStateBlock, () -> HR);
    if hr >= 0 {
        d.sb_recording.store(1, Ordering::Relaxed);
        d.sb_vs.store(VsBind::Unknown.encode(), Ordering::Relaxed);
    }
    hr
}
unsafe extern "system" fn dev_end_sb(this: P, token: *mut u32) -> HR {
    if token.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    let mut sb: P = null_mut();
    let hr =
        c9!(d.inner, IDirect3DDevice9_Vtbl, EndStateBlock, (&mut sb as *mut P as P => P) -> HR);
    d.sb_recording.store(0, Ordering::Relaxed);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *token = 0 };
    if hr >= 0 && !sb.is_null() {
        let vs = match VsBind::decode(d.sb_vs.load(Ordering::Relaxed)) {
            VsBind::Unknown => None,
            bind => Some(bind),
        };
        let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { *token = sb_token(&mut t, sb, vs) };
    }
    hr
}
unsafe extern "system" fn dev_apply_sb(this: P, token: u32) -> HR {
    let d = dev(this);
    let Some((sb, vs)) = sb_slot(
        &mut d.tables.lock().unwrap_or_else(|e| e.into_inner()),
        token,
    )
    .map(|s| {
        // a reference of our own: a concurrent DeleteStateBlock may release the table's
        c9!(s.0, windows_core::IUnknown_Vtbl, AddRef, () -> u32);
        *s
    }) else {
        return INVALIDCALL;
    };
    let hr = c9!(sb, IDirect3DStateBlock9_Vtbl, Apply, () -> HR);
    release(sb);
    // the block may have changed the shader or FVF behind the cached handles
    d.vs.store(vs.unwrap_or(VsBind::Unknown).encode(), Ordering::Relaxed);
    d.ps.store(u32::MAX, Ordering::Relaxed);
    hr
}
unsafe extern "system" fn dev_capture_sb(this: P, token: u32) -> HR {
    let d = dev(this);
    let cur = current_vs_bind(d);
    let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = sb_slot(&mut t, token) else {
        return INVALIDCALL;
    };
    if slot.1.is_some() {
        slot.1 = Some(cur);
    }
    c9!(slot.0, IDirect3DStateBlock9_Vtbl, Capture, () -> HR)
}
unsafe extern "system" fn dev_delete_sb(this: P, token: u32) -> HR {
    let d = dev(this);
    let sb = {
        let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        match token.checked_sub(1).and_then(|i| t.sb.get_mut(i as usize)) {
            Some(slot) => slot.take(),
            None => None,
        }
    };
    match sb {
        Some((sb, _)) => {
            release(sb);
            S_OK
        }
        None => INVALIDCALL,
    }
}
unsafe extern "system" fn dev_create_sb(this: P, ty: u32, token: *mut u32) -> HR {
    if token.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    let mut sb: P = null_mut();
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, CreateStateBlock, (ty => u32, &mut sb as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *token = 0 };
    if hr >= 0 && !sb.is_null() {
        // D3DSBT_ALL (1) and D3DSBT_VERTEXSTATE (3) hold the vertex shader
        let vs = matches!(ty, 1 | 3).then(|| current_vs_bind(d));
        let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        unsafe { *token = sb_token(&mut t, sb, vs) };
    }
    hr
}
dfwd!(dev_set_clip_status, SetClipStatus, (s: P) -> HR);
dfwd!(dev_get_clip_status, GetClipStatus, (s: P) -> HR);
unsafe extern "system" fn dev_get_texture(this: P, stage: u32, out: *mut P) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let mut t: P = null_mut();
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetTexture, (stage => u32, &mut t as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe {
        *out = if hr >= 0 {
            wrap_tex(this as *mut Dev8, t)
        } else {
            null_mut()
        }
    };
    hr
}
unsafe extern "system" fn dev_set_texture(this: P, stage: u32, t: P) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetTexture, (stage => u32, un(t) => P) -> HR)
}
unsafe extern "system" fn dev_get_tss(this: P, stage: u32, ty: u32, out: P) -> HR {
    match rules::texture_stage_state(ty) {
        rules::Tss::Stage(s) => {
            c9!(d9(this), IDirect3DDevice9_Vtbl, GetTextureStageState, (stage => u32, s => u32, out => P) -> HR)
        }
        rules::Tss::Sampler(s) => {
            c9!(d9(this), IDirect3DDevice9_Vtbl, GetSamplerState, (stage => u32, s => u32, out => P) -> HR)
        }
    }
}
unsafe extern "system" fn dev_set_tss(this: P, stage: u32, ty: u32, v: u32) -> HR {
    dbg8!(100, "tss {stage}.{ty} = {v:#x}");
    match rules::texture_stage_state(ty) {
        rules::Tss::Stage(s) => {
            c9!(d9(this), IDirect3DDevice9_Vtbl, SetTextureStageState, (stage => u32, s => u32, v => u32) -> HR)
        }
        rules::Tss::Sampler(s) => {
            c9!(d9(this), IDirect3DDevice9_Vtbl, SetSamplerState, (stage => u32, s => u32, v => u32) -> HR)
        }
    }
}
dfwd!(dev_validate, ValidateDevice, (passes: P) -> HR);
unsafe extern "system" fn dev_get_info(_this: P, id: u32, _data: P, _size: u32) -> HR {
    if id < 4 { E_FAIL } else { S_FALSE }
}
dfwd!(dev_set_palette, SetPaletteEntries, (i: u32, e: P) -> HR);
dfwd!(dev_get_palette, GetPaletteEntries, (i: u32, e: P) -> HR);
dfwd!(dev_set_cur_palette, SetCurrentTexturePalette, (i: u32) -> HR);
dfwd!(dev_get_cur_palette, GetCurrentTexturePalette, (i: P) -> HR);
dfwd!(dev_draw, DrawPrimitive, (t: u32, start: u32, count: u32) -> HR);
unsafe extern "system" fn dev_draw_indexed(
    this: P,
    t: u32,
    min: u32,
    nv: u32,
    start: u32,
    count: u32,
) -> HR {
    let d = dev(this);
    let base = d.base_vertex.load(Ordering::Relaxed);
    c9!(d.inner, IDirect3DDevice9_Vtbl, DrawIndexedPrimitive,
        (t => u32, base => i32, min => u32, nv => u32, start => u32, count => u32) -> HR)
}
unsafe extern "system" fn dev_draw_up(this: P, t: u32, count: u32, data: P, stride: u32) -> HR {
    if dbg_on() && !data.is_null() {
        // SAFETY: the app's vertex data holds at least one vertex of `stride` bytes.
        let f = unsafe { std::slice::from_raw_parts(data as *const u32, (stride / 4) as usize) };
        let v: Vec<String> = f
            .iter()
            .map(|x| format!("{}/{x:#x}", f32::from_bits(*x)))
            .collect();
        dbg8!(
            20,
            "draw_up type {t} count {count} stride {stride} v0 {v:?} vs-handle {:?}",
            VsBind::decode(dev(this).vs.load(Ordering::Relaxed))
        );
    }
    c9!(d9(this), IDirect3DDevice9_Vtbl, DrawPrimitiveUP, (t => u32, count => u32, data => P, stride => u32) -> HR)
}
dfwd!(dev_draw_indexed_up, DrawIndexedPrimitiveUP, (t: u32, min: u32, nv: u32, count: u32, idx: P, f: u32, data: P, stride: u32) -> HR);
unsafe extern "system" fn dev_process_vertices(
    this: P,
    src: u32,
    dst_i: u32,
    n: u32,
    dst: P,
    flags: u32,
) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, ProcessVertices,
        (src => u32, dst_i => u32, n => u32, un(dst) => P, null_mut() => P, flags => u32) -> HR)
}

/// Table slot of a candidate shader handle (None for any other word).
fn handle_index(h: u32) -> Option<usize> {
    rules::shader_slot(h)
}

unsafe fn tokens<'a>(p: *const u32, n: usize) -> &'a [u32] {
    // SAFETY: the caller measured n tokens at p.
    unsafe { std::slice::from_raw_parts(p, n) }
}

unsafe extern "system" fn dev_create_vs(
    this: P,
    decl: *const u32,
    func: *const u32,
    out: *mut u32,
    _usage: u32,
) -> HR {
    if decl.is_null() || out.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    // a declaration is at most a few hundred tokens; measured by token structure up to END
    // SAFETY: D3D8 COM contract: the declaration is readable up to its END token, and
    // declaration_len reads no token past it.
    let Some(n) = rules::declaration_len(|i| unsafe { *decl.add(i) }, 4096) else {
        return INVALIDCALL;
    };
    // SAFETY: measured above.
    let decl_tokens = unsafe { tokens(decl, n) }.to_vec();
    let parsed = match rules::parse_declaration(&decl_tokens) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let els = rules::elements9(&parsed);
    let mut decl9: P = null_mut();
    let hr = super::com::create_converted_declaration(d.inner, &els, &mut decl9);
    if hr < 0 {
        return hr;
    }
    let mut vs9: P = null_mut();
    let mut func_tokens = Vec::new();
    if !func.is_null() {
        // SAFETY: D3D8 COM contract: the function is readable up to its END token, and
        // function_len (D3D9's own measure) reads no token past it.
        let Some(m) = rules::function_len(|i| unsafe { *func.add(i) }, 1 << 16) else {
            release(decl9);
            return INVALIDCALL;
        };
        // SAFETY: measured above.
        func_tokens = unsafe { tokens(func, m) }.to_vec();
        let Some(code) = rules::vs_bytecode9(&func_tokens, &parsed) else {
            release(decl9);
            return INVALIDCALL;
        };
        let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, CreateVertexShader, (code.as_ptr() as P => P, &mut vs9 as *mut P as P => P) -> HR);
        if hr < 0 {
            release(decl9);
            return hr;
        }
    }
    let v = Vs8 {
        decl9,
        vs9,
        decl: decl_tokens,
        func: func_tokens,
        consts: parsed.constants,
    };
    let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
    let free = t.vs.iter().position(Option::is_none);
    // Candidate handles by creation slot; reserve u32::MAX at allocation.
    let Some(h) = rules::shader_handle(free.unwrap_or(t.vs.len())).filter(|&h| h != u32::MAX)
    else {
        drop(t);
        release_vs(&v);
        return E_OUTOFMEMORY;
    };
    match free {
        Some(i) => t.vs[i] = Some(v),
        None => t.vs.push(Some(v)),
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = h };
    S_OK
}
unsafe extern "system" fn dev_set_vs(this: P, h: u32) -> HR {
    let d = dev(this);
    let recording = d.sb_recording.load(Ordering::Relaxed) != 0;
    if let Some(i) = handle_index(h) {
        let t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(v)) = t.vs.get(i) {
            if recording {
                d.sb_vs.store(VsBind::Handle(h).encode(), Ordering::Relaxed);
            }
            c9!(d.inner, IDirect3DDevice9_Vtbl, SetVertexDeclaration, (v.decl9 => P) -> HR);
            let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, SetVertexShader, (v.vs9 => P) -> HR);
            for (reg, vals) in &v.consts {
                c9!(d.inner, IDirect3DDevice9_Vtbl, SetVertexShaderConstantF, (*reg => u32, vals.as_ptr() as P => P, (vals.len() / 4) as u32 => u32) -> HR);
            }
            if !recording {
                d.vs.store(VsBind::Handle(h).encode(), Ordering::Relaxed);
            }
            return hr;
        }
    }
    if recording {
        d.sb_vs.store(VsBind::Fvf(h).encode(), Ordering::Relaxed);
    }
    let prev = VsBind::decode(d.vs.load(Ordering::Relaxed));
    if prev == VsBind::Fvf(h) && !recording {
        return S_OK;
    }
    if !matches!(prev, VsBind::Fvf(_)) || recording {
        c9!(d.inner, IDirect3DDevice9_Vtbl, SetVertexShader, (null_mut() => P) -> HR);
    }
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, SetFVF, (h => u32) -> HR);
    if !recording {
        d.vs.store(VsBind::Fvf(h).encode(), Ordering::Relaxed);
    }
    hr
}
unsafe extern "system" fn dev_get_vs(this: P, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let h = current_vs(dev(this));
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = h };
    S_OK
}
unsafe extern "system" fn dev_delete_vs(this: P, h: u32) -> HR {
    let d = dev(this);
    let v = {
        let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        match handle_index(h).and_then(|i| t.vs.get_mut(i)) {
            Some(slot) => slot.take(),
            None => None,
        }
    };
    let Some(v) = v else { return INVALIDCALL };
    if VsBind::decode(d.vs.load(Ordering::Relaxed)) == VsBind::Handle(h) {
        c9!(d.inner, IDirect3DDevice9_Vtbl, SetVertexShader, (null_mut() => P) -> HR);
        d.vs.store(VsBind::Unknown.encode(), Ordering::Relaxed);
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    release_vs(&v);
    S_OK
}
unsafe extern "system" fn dev_set_vs_const(this: P, reg: u32, data: P, n: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetVertexShaderConstantF, (reg => u32, data => P, n => u32) -> HR)
}
unsafe extern "system" fn dev_get_vs_const(this: P, reg: u32, data: P, n: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetVertexShaderConstantF, (reg => u32, data => P, n => u32) -> HR)
}
/// Copy `src` dwords out the D3D8 way: a null buffer asks for the size; a short one fails
/// with D3DERR_MOREDATA after reporting it.
unsafe fn tokens_out(src: &[u32], data: P, size: *mut u32) -> HR {
    if size.is_null() {
        return INVALIDCALL;
    }
    let bytes = (src.len() * 4) as u32;
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    let have = unsafe { *size };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *size = bytes };
    if data.is_null() {
        return S_OK;
    }
    if have < bytes {
        return 0x8876_0187_u32 as i32; // D3DERR_MOREDATA
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), data as *mut u32, src.len()) };
    S_OK
}
unsafe extern "system" fn dev_get_vs_decl(this: P, h: u32, data: P, size: *mut u32) -> HR {
    let t = dev(this).tables.lock().unwrap_or_else(|e| e.into_inner());
    match handle_index(h).and_then(|i| t.vs.get(i)) {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        Some(Some(v)) => unsafe { tokens_out(&v.decl, data, size) },
        _ => INVALIDCALL,
    }
}
unsafe extern "system" fn dev_get_vs_func(this: P, h: u32, data: P, size: *mut u32) -> HR {
    let t = dev(this).tables.lock().unwrap_or_else(|e| e.into_inner());
    match handle_index(h).and_then(|i| t.vs.get(i)) {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        Some(Some(v)) => unsafe { tokens_out(&v.func, data, size) },
        _ => INVALIDCALL,
    }
}
unsafe extern "system" fn dev_set_stream(this: P, stream: u32, vb: P, stride: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetStreamSource, (stream => u32, un(vb) => P, 0 => u32, stride => u32) -> HR)
}
unsafe extern "system" fn dev_get_stream(
    this: P,
    stream: u32,
    out: *mut P,
    stride: *mut u32,
) -> HR {
    if out.is_null() || stride.is_null() {
        return INVALIDCALL;
    }
    let mut b: P = null_mut();
    let mut off = 0u32;
    let hr = c9!(d9(this), IDirect3DDevice9_Vtbl, GetStreamSource,
        (stream => u32, &mut b as *mut P as P => P, &mut off as *mut u32 as P => P, stride as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, b, Kind::Vb, out) }
}
unsafe extern "system" fn dev_set_indices(this: P, ib: P, base: u32) -> HR {
    let d = dev(this);
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, SetIndices, (un(ib) => P) -> HR);
    if hr >= 0 {
        d.base_vertex.store(base as i32, Ordering::Relaxed);
    }
    hr
}
unsafe extern "system" fn dev_get_indices(this: P, out: *mut P, base: *mut u32) -> HR {
    if out.is_null() || base.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    let mut b: P = null_mut();
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, GetIndices, (&mut b as *mut P as P => P) -> HR);
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *base = d.base_vertex.load(Ordering::Relaxed) as u32 };
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { out_wrap(this as *mut Dev8, hr, b, Kind::Ib, out) }
}
unsafe extern "system" fn dev_create_ps(this: P, func: *const u32, out: *mut u32) -> HR {
    if func.is_null() || out.is_null() {
        return INVALIDCALL;
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    if !rules::ps_version_ok(unsafe { *func }) {
        return INVALIDCALL;
    }
    // SAFETY: as dev_create_vs's function.
    let Some(m) = rules::function_len(|i| unsafe { *func.add(i) }, 1 << 16) else {
        return INVALIDCALL;
    };
    // SAFETY: measured above.
    let code = unsafe { tokens(func, m) }.to_vec();
    let d = dev(this);
    let mut ps9: P = null_mut();
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, CreatePixelShader, (code.as_ptr() as P => P, &mut ps9 as *mut P as P => P) -> HR);
    if hr < 0 {
        return hr;
    }
    let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
    let free = t.ps.iter().position(Option::is_none);
    // Candidate handles by creation slot; reserve u32::MAX for the unknown cache sentinel.
    let Some(h) = rules::shader_handle(free.unwrap_or(t.ps.len())).filter(|&h| h != u32::MAX)
    else {
        drop(t);
        release(ps9);
        return E_OUTOFMEMORY;
    };
    let p = Ps8 { ps9, func: code };
    match free {
        Some(i) => t.ps[i] = Some(p),
        None => t.ps.push(Some(p)),
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = h };
    S_OK
}
unsafe extern "system" fn dev_set_ps(this: P, h: u32) -> HR {
    let d = dev(this);
    let recording = d.sb_recording.load(Ordering::Relaxed) != 0;
    let ps9 = if h == 0 {
        null_mut()
    } else {
        let t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        match handle_index(h).and_then(|i| t.ps.get(i)) {
            // a reference of our own: a concurrent DeletePixelShader may release the table's
            Some(Some(p)) => {
                c9!(p.ps9, windows_core::IUnknown_Vtbl, AddRef, () -> u32);
                p.ps9
            }
            _ => return INVALIDCALL,
        }
    };
    let hr = c9!(d.inner, IDirect3DDevice9_Vtbl, SetPixelShader, (ps9 => P) -> HR);
    if !ps9.is_null() {
        release(ps9);
    }
    if !recording {
        d.ps.store(h, Ordering::Relaxed);
    }
    hr
}
unsafe extern "system" fn dev_get_ps(this: P, out: *mut u32) -> HR {
    if out.is_null() {
        return INVALIDCALL;
    }
    let d = dev(this);
    let mut h = d.ps.load(Ordering::Relaxed);
    if h == u32::MAX {
        // after a state block: find the handle of D3D9's current shader
        let mut cur: P = null_mut();
        c9!(d.inner, IDirect3DDevice9_Vtbl, GetPixelShader, (&mut cur as *mut P as P => P) -> HR);
        h = 0;
        if !cur.is_null() {
            let t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) =
                t.ps.iter()
                    .position(|p| p.as_ref().is_some_and(|p| p.ps9 == cur))
            {
                h = rules::shader_handle(i).unwrap_or(0);
            }
            drop(t);
            release(cur);
        }
    }
    // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
    unsafe { *out = h };
    S_OK
}
unsafe extern "system" fn dev_delete_ps(this: P, h: u32) -> HR {
    let d = dev(this);
    let p = {
        let mut t = d.tables.lock().unwrap_or_else(|e| e.into_inner());
        match handle_index(h).and_then(|i| t.ps.get_mut(i)) {
            Some(slot) => slot.take(),
            None => None,
        }
    };
    let Some(p) = p else { return INVALIDCALL };
    if d.ps.load(Ordering::Relaxed) == h {
        c9!(d.inner, IDirect3DDevice9_Vtbl, SetPixelShader, (null_mut() => P) -> HR);
        d.ps.store(0, Ordering::Relaxed);
    }
    release(p.ps9);
    S_OK
}
unsafe extern "system" fn dev_set_ps_const(this: P, reg: u32, data: P, n: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, SetPixelShaderConstantF, (reg => u32, data => P, n => u32) -> HR)
}
unsafe extern "system" fn dev_get_ps_const(this: P, reg: u32, data: P, n: u32) -> HR {
    c9!(d9(this), IDirect3DDevice9_Vtbl, GetPixelShaderConstantF, (reg => u32, data => P, n => u32) -> HR)
}
unsafe extern "system" fn dev_get_ps_func(this: P, h: u32, data: P, size: *mut u32) -> HR {
    let t = dev(this).tables.lock().unwrap_or_else(|e| e.into_inner());
    match handle_index(h).and_then(|i| t.ps.get(i)) {
        // SAFETY: D3D8 COM contract: `this` and the app's pointers are valid (nulls checked above).
        Some(Some(p)) => unsafe { tokens_out(&p.func, data, size) },
        _ => INVALIDCALL,
    }
}
dfwd!(dev_draw_rect_patch, DrawRectPatch, (h: u32, segs: P, info: P) -> HR);
dfwd!(dev_draw_tri_patch, DrawTriPatch, (h: u32, segs: P, info: P) -> HR);
dfwd!(dev_delete_patch, DeletePatch, (h: u32) -> HR);

static DEV8_VT: Vt<97> = vt![
    dev_qi,
    dev_addref,
    dev_release,
    dev_test_coop,
    dev_tex_mem,
    dev_discard_bytes,
    dev_get_d3d,
    dev_caps,
    dev_display_mode,
    dev_creation,
    dev_cursor_props,
    dev_cursor_pos,
    dev_show_cursor,
    dev_add_swapchain,
    dev_reset,
    dev_present,
    dev_back_buffer,
    dev_raster_status,
    dev_set_gamma,
    dev_get_gamma,
    dev_create_texture,
    dev_create_voltex,
    dev_create_cube,
    dev_create_vb,
    dev_create_ib,
    dev_create_rt,
    dev_create_ds,
    dev_create_image,
    dev_copy_rects,
    dev_update_texture,
    dev_front_buffer,
    dev_set_rt,
    dev_get_rt,
    dev_get_ds,
    dev_begin_scene,
    dev_end_scene,
    dev_clear,
    dev_set_transform,
    dev_get_transform,
    dev_mul_transform,
    dev_set_viewport,
    dev_get_viewport,
    dev_set_material,
    dev_get_material,
    dev_set_light,
    dev_get_light,
    dev_light_enable,
    dev_get_light_enable,
    dev_set_clip_plane,
    dev_get_clip_plane,
    dev_set_rs,
    dev_get_rs,
    dev_begin_sb,
    dev_end_sb,
    dev_apply_sb,
    dev_capture_sb,
    dev_delete_sb,
    dev_create_sb,
    dev_set_clip_status,
    dev_get_clip_status,
    dev_get_texture,
    dev_set_texture,
    dev_get_tss,
    dev_set_tss,
    dev_validate,
    dev_get_info,
    dev_set_palette,
    dev_get_palette,
    dev_set_cur_palette,
    dev_get_cur_palette,
    dev_draw,
    dev_draw_indexed,
    dev_draw_up,
    dev_draw_indexed_up,
    dev_process_vertices,
    dev_create_vs,
    dev_set_vs,
    dev_get_vs,
    dev_delete_vs,
    dev_set_vs_const,
    dev_get_vs_const,
    dev_get_vs_decl,
    dev_get_vs_func,
    dev_set_stream,
    dev_get_stream,
    dev_set_indices,
    dev_get_indices,
    dev_create_ps,
    dev_set_ps,
    dev_get_ps,
    dev_delete_ps,
    dev_set_ps_const,
    dev_get_ps_const,
    dev_get_ps_func,
    dev_draw_rect_patch,
    dev_draw_tri_patch,
    dev_delete_patch,
];

#[cfg(test)]
#[path = "d3d8_tests.rs"]
mod tests;
