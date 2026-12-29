//! DirectDraw 7 and Direct3D 7 on VMMate's Direct3D 9 (Windows only).
//!
//! `DirectDrawCreateEx(IID_IDirectDraw7)` returns an `IDirectDraw7` (with `IDirect3D7` on the
//! same object) whose surfaces live where DirectDraw games use them (docs/designs/d3d9-metal.md
//! "DirectDraw / Direct3D 7"):
//!
//! - Plain surfaces (offscreen, textures, system memory) keep their pixels in system memory, as
//!   ddraw's own HEL did: Lock, GetDC and blits between them are memory copies, and a GPU copy
//!   (a D3D9 texture, colour-keyed or palette-expanded when needed) is made only when Direct3D
//!   samples it or it is blitted onto a GPU surface.
//! - Render targets (3DDEVICE surfaces) are D3D9 render-target textures: Direct3D 7 draws,
//!   Clear, colour fills and blits onto them run on the GPU (blits as alpha-tested quads, so
//!   colour keys cost nothing); Lock reads them back.
//! - The primary surface is the window: a blit or flip to it draws into the D3D9 device's back
//!   buffer at the window-client position and presents that rectangle into the window.
//!
//! One D3D9 device serves a DirectDraw object (created on a hidden window of its own, presenting
//! into the app's window with D3D9's override window). Blits run with the device in a blit
//! state; the app's Direct3D 7 state is restored from a captured D3D9 state block before its next
//! device call, so a run of 2D blits (Blitz3D's text) costs one capture and one apply.
//!
//! Every method takes the DirectDraw object's lock (DirectDraw serialises its objects; callbacks
//! run without it). Signatures follow the DirectX 7 headers: stdcall on i386, so each method's
//! parameter list is part of the ABI.

#![allow(
    clippy::missing_safety_doc,
    clippy::too_many_arguments,
    non_snake_case,
    reason = "COM method implementations: their contract, parameter lists and names are DirectDraw's"
)]

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleDC, CreateDIBSection,
    DEVMODEW, DIB_RGB_COLORS, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
    HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetSystemMetrics, IsWindow, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP,
};
use windows_core::{GUID, Interface, PCWSTR, s, w};

use crate::com::log_line;
use vmmate_d3d9::ddraw::{self as rules, Fmt, Key, Kind, PixelFormat, Rect};

type P = *mut c_void;
type HR = i32;

const DD_OK: HR = 0;
const S_FALSE: HR = 1;
const E_NOINTERFACE: HR = 0x8000_4002_u32 as i32;
const E_NOTIMPL: HR = 0x8000_4001_u32 as i32;
const fn dderr(code: u32) -> HR {
    (0x8876_0000 | code) as i32
}
const DDERR_GENERIC: HR = 0x8000_4005_u32 as i32;
const DDERR_INVALIDPARAMS: HR = 0x8007_0057_u32 as i32;
const DDERR_OUTOFMEMORY: HR = 0x8007_000e_u32 as i32;
const DDERR_ALREADYINITIALIZED: HR = dderr(5);
const DDERR_CANNOTATTACHSURFACE: HR = dderr(10);
const DDERR_INVALIDCAPS: HR = dderr(100);
const DDERR_INVALIDPIXELFORMAT: HR = dderr(145);
const DDERR_INVALIDRECT: HR = dderr(150);
const DDERR_NOCOLORKEY: HR = dderr(215);
const DDERR_NOTFOUND: HR = dderr(255);
const DDERR_SURFACEBUSY: HR = dderr(430);
const DDERR_CANTLOCKSURFACE: HR = dderr(435);
const DDERR_UNSUPPORTED: HR = E_NOTIMPL;
const DDERR_NOCLIPPERATTACHED: HR = dderr(568);
const DDERR_NOPALETTEATTACHED: HR = dderr(572);
const DDERR_NOTAOVERLAYSURFACE: HR = dderr(580);
const DDERR_NOTFLIPPABLE: HR = dderr(582);
const DDERR_NOTLOCKED: HR = dderr(584);
const DDERR_CANTCREATEDC: HR = dderr(585);
const DDERR_NODC: HR = dderr(586);
const DDERR_TESTFINISHED: HR = dderr(692);
const D3DERR_SCENE_IN_SCENE: HR = dderr(760);
const D3DERR_SCENE_NOT_IN_SCENE: HR = dderr(761);
const D3DERR_INVALIDSTATEBLOCK: HR = dderr(2100);
const D3DERR_INBEGINSTATEBLOCK: HR = dderr(2101);
const D3DERR_NOTINBEGINSTATEBLOCK: HR = dderr(2102);

fn guid_eq(riid: *const GUID, g: &GUID) -> bool {
    // SAFETY: riid is the caller's REFIID.
    !riid.is_null() && unsafe { *riid == *g }
}

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_DD7: GUID = GUID::from_u128(0x15e65ec0_3b9c_11d2_b92f_00609797ea5b);
const IID_SURF7: GUID = GUID::from_u128(0x06675a80_3b9b_11d2_b92f_00609797ea5b);
const IID_GAMMA: GUID = GUID::from_u128(0x69c11c3e_b46b_11d1_ad7a_00c04fc29b4e);
const IID_CLIPPER: GUID = GUID::from_u128(0x6c14db85_a733_11ce_a521_0020af0be560);
const IID_PALETTE: GUID = GUID::from_u128(0x6c14db84_a733_11ce_a521_0020af0be560);
const IID_D3D7: GUID = GUID::from_u128(0xf5049e77_4861_11d2_a407_00a0c90629a8);
const IID_DEVICE7: GUID = GUID::from_u128(0xf5049e79_4861_11d2_a407_00a0c90629a8);
const IID_VB7: GUID = GUID::from_u128(0xf5049e7d_4861_11d2_a407_00a0c90629a8);
const IID_RGB_DEVICE: GUID = GUID::from_u128(0xa4665c60_2673_11cf_a31a_00aa00b93356);
const IID_HAL_DEVICE: GUID = GUID::from_u128(0x84e63de0_46aa_11cf_816f_0000c020156e);
const IID_TNLHAL_DEVICE: GUID = GUID::from_u128(0xf5049e78_4861_11d2_a407_00a0c90629a8);
const IID_REF_DEVICE: GUID = GUID::from_u128(0x50936643_13e9_11d1_89aa_00a0c9054129);

/// A static vtable of raw method pointers.
#[repr(C)]
struct Vt<const N: usize>([*const c_void; N]);
// SAFETY: function pointers only, never written.
unsafe impl<const N: usize> Sync for Vt<N> {}

macro_rules! vt {
    ($($f:expr),* $(,)?) => { Vt([$($f as *const c_void),*]) };
}

/// `VMMATE_DDRAW_DEBUG=1`: the first calls of each traced kind go to d3d.log.
fn dbg_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("VMMATE_DDRAW_DEBUG").is_ok_and(|v| v == "1"))
}
macro_rules! dbgd {
    ($limit:expr, $($fmt:tt)*) => {
        if dbg_on() {
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < $limit {
                log_line(&format!("ddraw dbg: {}", format!($($fmt)*)));
            }
        }
    };
}
/// Per-frame work counters (`VMMATE_DDRAW_DEBUG=1`: summarised every 200 presents).
static C_READBACK: AtomicU32 = AtomicU32::new(0);
static C_UPLOAD_KB: AtomicU32 = AtomicU32::new(0);
static C_TARGET_UPLOAD: AtomicU32 = AtomicU32::new(0);
static C_GPU_BLIT: AtomicU32 = AtomicU32::new(0);
static C_CPU_BLIT: AtomicU32 = AtomicU32::new(0);
static C_DRAW: AtomicU32 = AtomicU32::new(0);
static C_PRESENT: AtomicU32 = AtomicU32::new(0);

fn count(c: &AtomicU32, n: u32) {
    if dbg_on() {
        c.fetch_add(n, Ordering::Relaxed);
    }
}

/// Methods this layer does not implement yet: logged once each, so a title's gaps show in d3d.log.
macro_rules! gap {
    ($name:expr) => {{
        static N: AtomicU32 = AtomicU32::new(0);
        if N.fetch_add(1, Ordering::Relaxed) == 0 {
            log_line(&format!("ddraw: not implemented: {}", $name));
        }
    }};
}

// ------------------------------------------------------------------ structs (DirectX 7 headers)

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CKey {
    lo: u32,
    hi: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Caps2 {
    caps: u32,
    caps2: u32,
    caps3: u32,
    caps4: u32,
}

/// DDSURFACEDESC2 (124 bytes on i386).
#[repr(C)]
#[derive(Clone, Copy)]
struct Desc2 {
    size: u32,
    flags: u32,
    height: u32,
    width: u32,
    pitch: i32,
    back_count: u32,
    mip_count: u32,
    alpha_depth: u32,
    reserved: u32,
    surface: P,
    ck_dest_overlay: CKey,
    ck_dest_blt: CKey,
    ck_src_overlay: CKey,
    ck_src_blt: CKey,
    pf: PixelFormat,
    caps: Caps2,
    stage: u32,
}

impl Default for Desc2 {
    fn default() -> Self {
        // SAFETY: plain data, all-zero is a valid value (null pointer).
        unsafe { std::mem::zeroed() }
    }
}

/// DDBLTFX: unions that may hold pointers are pointer-sized.
#[repr(C)]
struct BltFx {
    size: u32,
    ddfx: u32,
    rop: u32,
    ddrop: u32,
    rotation: u32,
    zop: u32,
    zlow: u32,
    zhigh: u32,
    zbase: u32,
    zdest_depth: u32,
    zdest: usize,
    zsrc_depth: u32,
    zsrc: usize,
    ae_depth: u32,
    ae: u32,
    reserved: u32,
    adest_depth: u32,
    adest: usize,
    asrc_depth: u32,
    asrc: usize,
    fill: usize,
    ck_dest: CKey,
    ck_src: CKey,
}

const DDBLT_COLORFILL: u32 = 0x400;
const DDBLT_DDFX: u32 = 0x800;
const DDBLT_DEPTHFILL: u32 = 0x0200_0000;
const DDBLT_KEYDEST: u32 = 0x2000;
const DDBLT_KEYSRC: u32 = 0x8000;
const DDBLT_KEYSRCOVERRIDE: u32 = 0x10000;
const DDBLT_ROP: u32 = 0x20000;
const DDBLTFAST_SRCCOLORKEY: u32 = 0x1;
const DDBLTFAST_DESTCOLORKEY: u32 = 0x2;
const DDBLTFX_MIRRORLEFTRIGHT: u32 = 0x2;
const DDBLTFX_MIRRORUPDOWN: u32 = 0x4;
const BLACKNESS: u32 = 0x42;
const WHITENESS: u32 = 0x00ff_0062;
const SRCCOPY: u32 = 0x00cc_0020;
const DDCKEY_DESTBLT: u32 = 0x2;
const DDCKEY_SRCBLT: u32 = 0x8;
const DDCKEY_COLORSPACE: u32 = 0x1;
const DDLOCK_READONLY: u32 = 0x10;
const DDLOCK_DISCARDCONTENTS: u32 = 0x2000;
const DDLOCK_NOOVERWRITE: u32 = 0x1000;

// ------------------------------------------------------------------ exports

fn wine_ddraw() -> Option<HMODULE> {
    static M: OnceLock<Option<usize>> = OnceLock::new();
    let m = *M.get_or_init(|| {
        // SAFETY: plain library load from the system directory only.
        unsafe { LoadLibraryExW(w!("ddraw_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()
            .map(|h| h.0 as usize)
    });
    m.map(|h| HMODULE(h as P))
}

fn use_wine() -> bool {
    std::env::var("VMMATE_DDRAW").is_ok_and(|v| v == "wine") || !super::com::vmmate_enabled()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DirectDrawCreateEx(
    guid: *const GUID,
    out: *mut P,
    iid: *const GUID,
    outer: P,
) -> HR {
    let wine = || -> HR {
        // SAFETY: Wine's export with this signature.
        unsafe {
            match wine_ddraw().and_then(|m| GetProcAddress(m, s!("DirectDrawCreateEx"))) {
                Some(p) => std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(*const GUID, *mut P, *const GUID, P) -> HR,
                >(p)(guid, out, iid, outer),
                None => DDERR_GENERIC,
            }
        }
    };
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // DirectDrawCreateEx serves IDirectDraw7 for the default device (DirectDrawCreate serves
    // IDirectDraw v1 from ours too); any other interface or device GUID goes to Wine's ddraw
    if use_wine() || !guid_eq(iid, &IID_DD7) || (guid as usize > 2 && !guid.is_null()) {
        log_line("ddraw: using Wine's ddraw");
        return wine();
    }
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32; // CLASS_E_NOAGGREGATION
    }
    log_line("ddraw: vmmate DirectDraw 7 on Direct3D 9 (Metal)");
    // SAFETY: out checked non-null.
    unsafe { *out = DDraw::new(0) as P };
    DD_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DirectDrawCreateClipper(flags: u32, out: *mut P, outer: P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32;
    }
    let _ = flags;
    // SAFETY: out checked non-null.
    unsafe { *out = Clipper::new() as P };
    DD_OK
}

/// GetSurfaceFromDC: the surface (as IDirectDrawSurface; Windows; d3d9-tables.md section U) whose
/// GetDC handed out `dc`, over every live DirectDraw object of this layer, else Wine's ddraw
/// (objects a run made through Wine's).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetSurfaceFromDC(dc: HDC, out: *mut P, device_dc: *mut HDC) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS; // E_INVALIDARG
    }
    if device_dc.is_null() {
        // SAFETY: out checked.
        unsafe { *out = null_mut() };
        return DDERR_INVALIDPARAMS;
    }
    // hold each object while asking it (an object at 0 is being freed: skipped)
    let objs: Vec<*const DDraw> = LIVE_DDRAWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|&p| p as *const DDraw)
        // SAFETY: registered objects are not freed before they unregister (under this lock).
        .filter(|&p| inc_nonzero(unsafe { &(*p).refs }))
        .collect();
    let mut hr = DDERR_NOTFOUND;
    for &o in &objs {
        if hr < 0 {
            // SAFETY: a held object's IDirectDraw4 view; out checked.
            hr = unsafe { dd4_get_surface_from_dc(ddv_of7::<4>(o as P), dc, out) };
        }
    }
    for o in objs {
        dd_release(o);
    }
    if hr >= 0 {
        // SAFETY: device_dc checked.
        unsafe { *device_dc = HDC::default() };
        return DD_OK;
    }
    // SAFETY: Wine's export with this signature.
    unsafe {
        if let Some(p) = wine_ddraw().and_then(|m| GetProcAddress(m, s!("GetSurfaceFromDC"))) {
            return std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(HDC, *mut P, *mut HDC) -> HR,
            >(p)(dc, out, device_dc);
        }
        *out = null_mut();
        *device_dc = HDC::default();
    }
    DDERR_NOTFOUND
}

/// Every live DirectDraw object of this layer (GetSurfaceFromDC searches them all).
static LIVE_DDRAWS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Increment a count unless it is 0 (an object being freed).
fn inc_nonzero(a: &AtomicU32) -> bool {
    let mut c = a.load(Ordering::Acquire);
    loop {
        if c == 0 {
            return false;
        }
        match a.compare_exchange_weak(c, c + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(v) => c = v,
        }
    }
}

// ------------------------------------------------------------------ the DirectDraw object

/// Display mode (what GetDisplayMode reports and primaries are sized to).
#[derive(Clone, Copy, Debug)]
struct Mode {
    w: u32,
    h: u32,
    bpp: u32,
    hz: u32,
}

fn desktop_mode() -> Mode {
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: plain query into a sized struct.
    if unsafe { EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool() {
        return Mode {
            w: dm.dmPelsWidth,
            h: dm.dmPelsHeight,
            bpp: if dm.dmBitsPerPel == 0 {
                32
            } else {
                dm.dmBitsPerPel
            },
            hz: dm.dmDisplayFrequency.max(60),
        };
    }
    // SAFETY: plain queries.
    unsafe {
        Mode {
            w: GetSystemMetrics(SM_CXSCREEN) as u32,
            h: GetSystemMetrics(SM_CYSCREEN) as u32,
            bpp: 32,
            hz: 60,
        }
    }
}

/// The mutable state of a DirectDraw object (under its lock).
struct DdState {
    coop: u32,
    hwnd: HWND,
    mode: Mode,
    mode_set: bool,
    d3d9: Option<IDirect3D9>,
    dev: Option<IDirect3DDevice9>,
    dev_window: HWND,
    /// Back buffer size of `dev`'s swap chain (the screen size at creation).
    bb: (u32, u32),
    bb_surf: Option<IDirect3DSurface9>,
    primary: *mut Surf,
    /// The Direct3D 7 device (one per DirectDraw object in practice): its state is restored
    /// after blits.
    dev7: *mut Dev7,
    blit: BlitState,
    gamma: Option<Box<[u16; 768]>>,
    /// Lazily created staging resources.
    readback: Vec<(u32, u32, u32, IDirect3DSurface9)>,
    /// Render targets for reading back rectangles.
    tmp_rt: Vec<(u32, u32, u32, IDirect3DSurface9)>,
    /// Every live surface of this object, complex children included (EnumSurfaces).
    surfaces: Vec<*mut Surf>,
    /// Bytes of video-memory surfaces (GetAvailableVidMem answers less free memory while they live)
    /// (Windows; d3d9-tables.md section U).
    vidmem: u64,
}

#[derive(Default)]
struct BlitState {
    /// The device is in blit state; `saved` holds the app's state.
    active: bool,
    saved: Option<IDirect3DStateBlock9>,
    rt_set: usize,
    keyed: Option<bool>,
}

#[repr(C)]
struct DDraw {
    vt: *const Vt<30>,
    vt_d3d: *const Vt<8>,
    /// IDirectDraw, IDirectDraw2, IDirectDraw4.
    vt1: *const Vt<23>,
    vt2: *const Vt<24>,
    vt4: *const Vt<28>,
    /// Object lifetime: every interface reference plus internal holds (devices, vertex
    /// buffers, surfaces made through IDirectDraw/IDirectDraw2).
    refs: AtomicU32,
    /// What AddRef/Release answer, per interface as Windows counts them: by view index, 0 =
    /// IDirectDraw7 and IDirect3D7 (shared), 2 = IDirectDraw, 3 = IDirectDraw2, 4 = IDirectDraw4 (1
    /// unused) (Windows; d3d9-tables.md section U).
    ic: [AtomicU32; 5],
    lock: Mutex<()>,
    st: UnsafeCell<DdState>,
}
// SAFETY: `st` is only touched under `lock`.
unsafe impl Sync for DDraw {}

impl DDraw {
    /// A new object whose one reference is on view `k` (0 = IDirectDraw7, 2 = IDirectDraw).
    fn new(k: usize) -> *mut DDraw {
        let ic: [AtomicU32; 5] = Default::default();
        ic[k].store(1, Ordering::Relaxed);
        let p = Box::into_raw(Box::new(DDraw {
            vt: &DD7_VT,
            vt_d3d: &D3D7_VT,
            vt1: &DD1_VT,
            vt2: &DD2_VT,
            vt4: &DD4_VT,
            refs: AtomicU32::new(1),
            ic,
            lock: Mutex::new(()),
            st: UnsafeCell::new(DdState {
                coop: 0,
                hwnd: HWND::default(),
                mode: desktop_mode(),
                mode_set: false,
                d3d9: None,
                dev: None,
                dev_window: HWND::default(),
                bb: (0, 0),
                bb_surf: None,
                primary: null_mut(),
                dev7: null_mut(),
                blit: BlitState::default(),
                gamma: None,
                readback: Vec::new(),
                tmp_rt: Vec::new(),
                surfaces: Vec::new(),
                vidmem: 0,
            }),
        }));
        LIVE_DDRAWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(p as usize);
        p
    }

    /// Lock this object; the guard gives `&mut DdState`.
    fn guard(&self) -> Guard<'_> {
        Guard {
            _g: self.lock.lock().unwrap_or_else(|e| e.into_inner()),
            st: self.st.get(),
        }
    }
}

struct Guard<'a> {
    _g: MutexGuard<'a, ()>,
    st: *mut DdState,
}

impl std::ops::Deref for Guard<'_> {
    type Target = DdState;
    fn deref(&self) -> &DdState {
        // SAFETY: the lock is held for the guard's lifetime.
        unsafe { &*self.st }
    }
}
impl std::ops::DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut DdState {
        // SAFETY: the lock is held for the guard's lifetime.
        unsafe { &mut *self.st }
    }
}

fn dd<'a>(this: P) -> &'a DDraw {
    // SAFETY: `this` is the IDirectDraw7 pointer of a live DDraw.
    unsafe { &*(this as *const DDraw) }
}

/// The DDraw of an `IDirect3D7` pointer (the second vtable field).
fn dd_of_d3d(this: P) -> P {
    (this as usize - size_of::<usize>()) as P
}

fn dd_addref(p: *const DDraw) {
    // SAFETY: live object.
    unsafe { (*p).refs.fetch_add(1, Ordering::Relaxed) };
}

/// Decrement an atomic count unless it is 0 (compare-exchange loop): the previous value, or
/// Err for an over-release.
trait DecNonzero {
    fn dec_nonzero(&self) -> Result<u32, u32>;
}
impl DecNonzero for AtomicU32 {
    fn dec_nonzero(&self) -> Result<u32, u32> {
        let mut c = self.load(Ordering::Acquire);
        loop {
            if c == 0 {
                return Err(0);
            }
            match self.compare_exchange_weak(c, c - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(v) => return Ok(v),
                Err(v) => c = v,
            }
        }
    }
}

/// AddRef of interface view `k`: answers that interface's count.
fn dd_addref_if(p: *const DDraw, k: usize) -> u32 {
    dd_addref(p);
    // SAFETY: live object (the caller holds a reference).
    unsafe { (*p).ic[k].fetch_add(1, Ordering::Relaxed) + 1 }
}

/// Release of interface view `k`: an over-release of that interface answers 0 and changes
/// nothing (never wraps, never frees what other interfaces still hold).
fn dd_release_if(p: *const DDraw, k: usize) -> u32 {
    // SAFETY: live object (the caller owns the reference it releases).
    let Ok(c) = (unsafe { &(*p).ic[k] }).dec_nonzero() else {
        return 0;
    };
    dd_release(p);
    c - 1
}

/// Move one reference from interface view `from` to `to` (a wrapper handing out another
/// version's pointer); `None` drops the visible count only (the object reference stays as
/// an internal hold).
fn dd_move_if(p: *const DDraw, from: usize, to: Option<usize>) {
    // SAFETY: live object (the caller holds the reference it moves).
    let d = unsafe { &*p };
    if let Some(t) = to {
        d.ic[t].fetch_add(1, Ordering::Relaxed);
    }
    let _ = d.ic[from].dec_nonzero();
}

fn dd_release(p: *const DDraw) -> u32 {
    // SAFETY: live object; freed at 0 by the last reference.
    unsafe {
        let n = (*p).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if n == 0 {
            LIVE_DDRAWS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|&x| x != p as usize);
            let b = Box::from_raw(p as *mut DDraw);
            let st = &mut *b.st.get();
            if st.mode_set {
                restore_mode();
            }
            st.blit.saved = None;
            st.readback.clear();
            st.tmp_rt.clear();
            st.bb_surf = None;
            st.dev = None;
            st.d3d9 = None;
            if !st.dev_window.is_invalid() {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(st.dev_window);
            }
        }
        n
    }
}

fn restore_mode() {
    use windows::Win32::Graphics::Gdi::{CDS_TYPE, ChangeDisplaySettingsExW};
    // SAFETY: plain call (back to the registry mode).
    unsafe {
        let _ = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
    }
}

/// The hidden window the D3D9 device is created on (presents go to the app's window).
fn device_window() -> HWND {
    unsafe extern "system" fn proc_(
        h: HWND,
        m: u32,
        w: windows::Win32::Foundation::WPARAM,
        l: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: default handling.
        unsafe { DefWindowProcW(h, m, w, l) }
    }
    static CLASS: OnceLock<bool> = OnceLock::new();
    // SAFETY: plain window class registration and creation.
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        CLASS.get_or_init(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc_),
                hInstance: inst.into(),
                lpszClassName: w!("vmmate_ddraw_device"),
                ..Default::default()
            };
            RegisterClassW(&wc) != 0
        });
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_ddraw_device"),
            w!("vmmate ddraw"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .unwrap_or_default()
    }
}

impl DdState {
    /// The D3D9 device, created on first use.
    fn device(&mut self) -> Option<IDirect3DDevice9> {
        if let Some(d) = &self.dev {
            return Some(d.clone());
        }
        if self.d3d9.is_none() {
            // SAFETY: our own export; returns an owned IDirect3D9 or null.
            let p = unsafe { super::com::Direct3DCreate9(32) };
            if p.is_null() {
                return None;
            }
            // SAFETY: an owned IDirect3D9 reference.
            self.d3d9 = Some(unsafe { IDirect3D9::from_raw(p) });
        }
        let d3d9 = self.d3d9.clone()?;
        let win = device_window();
        let scr = desktop_mode();
        let (w, h) = (
            scr.w.max(self.mode.w).max(640),
            scr.h.max(self.mode.h).max(480),
        );
        let mut pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: w,
            BackBufferHeight: h,
            BackBufferFormat: D3DFMT_X8R8G8B8,
            BackBufferCount: 1,
            SwapEffect: D3DSWAPEFFECT_COPY,
            hDeviceWindow: win,
            Windowed: true.into(),
            PresentationInterval: 0x8000_0000, // IMMEDIATE: DirectDraw blits never wait for vblank
            ..Default::default()
        };
        let mut dev = None;
        // SAFETY: valid parameters; the device comes back owned.
        let r = unsafe {
            d3d9.CreateDevice(
                0,
                D3DDEVTYPE_HAL,
                win,
                (D3DCREATE_HARDWARE_VERTEXPROCESSING
                    | D3DCREATE_FPU_PRESERVE
                    | D3DCREATE_MULTITHREADED) as u32,
                &mut pp,
                &mut dev,
            )
        };
        if let Err(e) = r {
            log_line(&format!("ddraw: D3D9 CreateDevice failed: {e:?}"));
            return None;
        }
        let dev = dev?;
        // SAFETY: device calls.
        unsafe {
            self.bb_surf = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO).ok();
            let _ = dev.SetRenderState(D3DRS_LIGHTING, 1);
        }
        log_line(&format!(
            "ddraw: D3D9 device {w}x{h} (coop {:#x})",
            self.coop
        ));
        self.bb = (w, h);
        self.dev_window = win;
        self.dev = Some(dev.clone());
        // GR1: a ramp set before the device existed
        if let Some(g) = &self.gamma {
            // SAFETY: D3DGAMMARAMP has DDGAMMARAMP's layout (3 x 256 WORDs).
            unsafe { dev.SetGammaRamp(0, 0, g.as_ptr() as *const D3DGAMMARAMP) };
        }
        Some(dev)
    }

    /// Restore the app's Direct3D 7 state after blits (before any device call of the app).
    fn end_blits(&mut self) {
        if !self.blit.active {
            return;
        }
        self.blit.active = false;
        self.blit.keyed = None;
        let Some(dev) = self.dev.clone() else { return };
        // SAFETY: device calls with live objects.
        unsafe {
            if !self.dev7.is_null() {
                let d7 = &*self.dev7;
                let rt = (*d7.rt).target_surface();
                let _ = dev.SetRenderTarget(0, rt.as_ref());
                let ds = (*d7.rt).attached_depth();
                let _ = dev.SetDepthStencilSurface(ds.as_ref());
            }
            if let Some(sb) = &self.blit.saved {
                let _ = sb.Apply();
            }
        }
    }

    /// Put the device into blit state (capturing the app's state once per run of blits).
    fn begin_blits(&mut self, dev: &IDirect3DDevice9) {
        if self.blit.active {
            return;
        }
        // SAFETY: device calls.
        unsafe {
            if !self.dev7.is_null() {
                if self.blit.saved.is_none() {
                    self.blit.saved = dev.CreateStateBlock(D3DSBT_ALL).ok();
                } else if let Some(sb) = &self.blit.saved {
                    let _ = sb.Capture();
                }
            }
            for (s, v) in [
                (D3DRS_ZENABLE, 0),
                (D3DRS_ZWRITEENABLE, 0),
                (D3DRS_ALPHABLENDENABLE, 0),
                (D3DRS_CULLMODE, 1),
                (D3DRS_LIGHTING, 0),
                (D3DRS_FOGENABLE, 0),
                (D3DRS_STENCILENABLE, 0),
                (D3DRS_SCISSORTESTENABLE, 0),
                (D3DRS_COLORWRITEENABLE, 0xf),
                (D3DRS_SPECULARENABLE, 0),
                (D3DRS_CLIPPING, 0),
                (D3DRS_FILLMODE, 3),
                (D3DRS_SHADEMODE, 2),
                (D3DRS_ALPHAREF, 0x80),
                (D3DRS_ALPHAFUNC, 7), // GREATEREQUAL
                (D3DRS_TEXTUREFACTOR, 0xffff_ffff),
                (D3DRS_DEPTHBIAS, 0),
                (D3DRS_SRGBWRITEENABLE, 0),
            ] {
                let _ = dev.SetRenderState(s, v);
            }
            for (s, v) in [
                (D3DTSS_COLOROP, 2),   // SELECTARG1
                (D3DTSS_COLORARG1, 2), // TEXTURE
                (D3DTSS_ALPHAOP, 2),
                (D3DTSS_ALPHAARG1, 2),
                (D3DTSS_TEXCOORDINDEX, 0),
                (D3DTSS_TEXTURETRANSFORMFLAGS, 0),
            ] {
                let _ = dev.SetTextureStageState(0, s, v);
            }
            let _ = dev.SetTextureStageState(1, D3DTSS_COLOROP, 1);
            let _ = dev.SetTextureStageState(1, D3DTSS_ALPHAOP, 1);
            for (s, v) in [
                (D3DSAMP_ADDRESSU, 3), // CLAMP
                (D3DSAMP_ADDRESSV, 3),
                (D3DSAMP_MIPFILTER, 0),
                (D3DSAMP_MIPMAPLODBIAS, 0),
                (D3DSAMP_MAXMIPLEVEL, 0),
                (D3DSAMP_SRGBTEXTURE, 0),
            ] {
                let _ = dev.SetSamplerState(0, s, v);
            }
            let _ = dev.SetVertexShader(None);
            let _ = dev.SetPixelShader(None);
            let _ = dev.SetFVF(0x104); // XYZRHW | TEX1
            let _ = dev.SetDepthStencilSurface(None);
        }
        self.blit.active = true;
        self.blit.rt_set = 0;
        self.blit.keyed = None;
    }

    /// Draw `src_rect` of texture `tex` (`tw` x `th`) into `dst_rect` of render target `rt`.
    fn quad(
        &mut self,
        dev: &IDirect3DDevice9,
        tex: &IDirect3DTexture9,
        (tw, th): (u32, u32),
        src: Rect,
        rt: &IDirect3DSurface9,
        dst: Rect,
        keyed: bool,
        linear: bool,
        mirror: (bool, bool),
    ) {
        self.begin_blits(dev);
        // SAFETY: device calls with live objects.
        unsafe {
            let key = rt.as_raw() as usize;
            if self.blit.rt_set != key {
                let _ = dev.SetRenderTarget(0, rt);
                self.blit.rt_set = key;
            }
            if self.blit.keyed != Some(keyed) {
                let _ = dev.SetRenderState(D3DRS_ALPHATESTENABLE, keyed as u32);
                self.blit.keyed = Some(keyed);
            }
            let f = if linear { 2 } else { 1 };
            let _ = dev.SetSamplerState(0, D3DSAMP_MINFILTER, f);
            let _ = dev.SetSamplerState(0, D3DSAMP_MAGFILTER, f);
            let _ = dev.SetTexture(0, tex);
            let (mut u0, mut v0) = (src.l as f32 / tw as f32, src.t as f32 / th as f32);
            let (mut u1, mut v1) = (src.r as f32 / tw as f32, src.b as f32 / th as f32);
            if mirror.0 {
                std::mem::swap(&mut u0, &mut u1);
            }
            if mirror.1 {
                std::mem::swap(&mut v0, &mut v1);
            }
            let (x0, y0) = (dst.l as f32 - 0.5, dst.t as f32 - 0.5);
            let (x1, y1) = (dst.r as f32 - 0.5, dst.b as f32 - 0.5);
            let v: [f32; 24] = [
                x0, y0, 0.0, 1.0, u0, v0, //
                x1, y0, 0.0, 1.0, u1, v0, //
                x0, y1, 0.0, 1.0, u0, v1, //
                x1, y1, 0.0, 1.0, u1, v1,
            ];
            let _ = dev.DrawPrimitiveUP(D3DPT_TRIANGLESTRIP, 2, v.as_ptr() as *const c_void, 24);
            let _ = dev.SetTexture(0, None);
        }
    }

    /// Present `rect` of the back buffer into `hwnd`'s client area at the same position.
    fn present(&mut self, dev: &IDirect3DDevice9, hwnd: HWND, r: Rect) {
        let rc = RECT {
            left: r.l,
            top: r.t,
            right: r.r,
            bottom: r.b,
        };
        // GR1: exclusive mode is DirectDraw's fullscreen (its D3D9 device is windowed)
        if crate::gamma::enabled() {
            super::com::ddraw_exclusive(dev, self.coop & rules::DDSCL_EXCLUSIVE != 0);
        }
        // SAFETY: device call; rects live across it.
        let res = unsafe { dev.Present(&rc, &rc, hwnd, null()) };
        dbgd!(20, "present {:?} hwnd {:?} -> {:?}", r, hwnd.0, res.is_ok());
        if dbg_on() && C_PRESENT.fetch_add(1, Ordering::Relaxed) % 200 == 199 {
            let t = |c: &AtomicU32| c.swap(0, Ordering::Relaxed);
            log_line(&format!(
                "ddraw dbg: per 200 presents: readbacks {} uploads {} KB target uploads {} gpu blits {} cpu blits {} draws {}",
                t(&C_READBACK),
                t(&C_UPLOAD_KB),
                t(&C_TARGET_UPLOAD),
                t(&C_GPU_BLIT),
                t(&C_CPU_BLIT),
                t(&C_DRAW)
            ));
        }
    }

    /// A system-memory D3D9 surface for reading back render targets of this size and format.
    fn readback_surface(
        &mut self,
        dev: &IDirect3DDevice9,
        w: u32,
        h: u32,
        f: u32,
    ) -> Option<IDirect3DSurface9> {
        if let Some((_, _, _, s)) = self
            .readback
            .iter()
            .find(|(a, b, c, _)| (*a, *b, *c) == (w, h, f))
        {
            return Some(s.clone());
        }
        let mut s = None;
        // SAFETY: device call.
        unsafe {
            dev.CreateOffscreenPlainSurface(
                w,
                h,
                D3DFORMAT(f),
                D3DPOOL_SYSTEMMEM,
                &mut s,
                null_mut(),
            )
            .ok()?;
        }
        let s = s?;
        if self.readback.len() > 4 {
            self.readback.remove(0);
        }
        self.readback.push((w, h, f, s.clone()));
        Some(s)
    }

    /// The window primary blits and flips present into: the clipper's, else the cooperative
    /// level's.
    fn target_window(&self, clipper: *mut Clipper) -> HWND {
        if clipper_live(clipper) {
            // SAFETY: a live clipper the surface holds a reference on.
            let h = unsafe { (*clipper).hwnd() };
            if !h.is_invalid() {
                return h;
            }
        }
        self.hwnd
    }
}

// ------------------------------------------------------------------ surfaces

/// GDI access to a surface (GetDC): a DIB section holding a copy of its pixels.
struct DcState {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: P,
}

struct SurfState {
    desc: Desc2,
    fmt: Fmt,
    w: u32,
    h: u32,
    pitch: u32,
    kind: Kind,
    /// System-memory pixels (`pitch` x rows); valid when `cpu_ok`.
    cpu: Vec<u8>,
    cpu_ok: bool,
    /// The GPU copy is current (Plain: `tex` level; Target: the render target).
    gpu_ok: bool,
    /// While `gpu_ok` is false: the only rectangle changed since the GPU copy was current
    /// (CPU blits and fills report theirs), so the upload covers just that (Blitz3D text:
    /// a few glyphs into a 1280-wide line surface per Text call). None: the whole surface.
    part: Option<Rect>,
    /// Bumped on every CPU-side change.
    serial: u32,
    /// Plain roots: the sampled texture (all mip levels; colour key baked as alpha 0);
    /// Target: the render-target texture.
    tex: Option<IDirect3DTexture9>,
    /// Cube map roots: the sampled cube texture (all faces and levels; `tex` stays None).
    cube: Option<IDirect3DCubeTexture9>,
    tex_key: Option<Key>,
    tex_pal: u32,
    /// Target: level 0 of `tex`. Depth: the depth stencil.
    surf9: Option<IDirect3DSurface9>,
    /// Target: staging texture for CPU -> GPU uploads.
    staging: Option<IDirect3DTexture9>,
    /// Keyed copy for keyed blits from render targets and mip sublevels.
    kcopy: Option<(IDirect3DTexture9, Option<Key>, u32)>,
    /// Complex root (self for roots and standalone surfaces); mip chain of a root (index =
    /// level, root first) or flip chain (primary first).
    root: *mut Surf,
    chain: Vec<*mut Surf>,
    /// Attached surfaces: (surface, holds a reference). Complex children are owned by the
    /// root and hold none.
    attached: Vec<(*mut Surf, bool)>,
    ck_src: Option<Key>,
    ck_dst: Option<Key>,
    clipper: *mut Clipper,
    palette: *mut Pal,
    locked: bool,
    lock_flags: u32,
    dc: Option<DcState>,
    private: Vec<(GUID, Vec<u8>, bool)>,
    uniq: u32,
    priority: u32,
    lod: u32,
    freed: bool,
    /// Client memory (CreateSurface with DDSD_LPSURFACE): the app owns the pixels and may write
    /// them at any time (Blitz3D decodes images straight into it); `cpu` mirrors it, copied in
    /// before every read and out after every write of this layer.
    ext: usize,
    /// Video-memory bytes this surface counts in its DirectDraw's `vidmem`.
    vram: u64,
}

#[repr(C)]
struct Surf {
    vt: *const Vt<49>,
    vt_gamma: *const Vt<5>,
    /// IDirectDrawSurface, IDirectDrawSurface2, IDirectDrawSurface3, IDirectDrawSurface4.
    vt1: *const Vt<36>,
    vt2: *const Vt<39>,
    vt3: *const Vt<40>,
    vt4: *const Vt<45>,
    /// Object lifetime: every interface reference, the implicit reference of a complex
    /// child and internal holds (attachments, the device's render target and textures).
    refs: AtomicU32,
    /// What AddRef/Release answer, per interface as Windows counts them: by view index, 0 =
    /// IDirectDrawSurface7, 1 = gamma control, 2/3/4 = IDirectDrawSurface/2/3, 5 =
    /// IDirectDrawSurface4 (Windows; d3d9-tables.md section U). A complex child starts at 1 on its
    /// creation interface (its implicit reference).
    ic: [AtomicU32; 6],
    /// The DirectDraw interface view a root holds a visible reference on (0 = IDirectDraw7,
    /// 4 = IDirectDraw4; NO_VIEW for IDirectDraw/IDirectDraw2 creations, an internal hold).
    dd_view: AtomicUsize,
    dd: *const DDraw,
    s: UnsafeCell<SurfState>,
}

const NO_VIEW: usize = usize::MAX;

/// DDERR_INVALIDOBJECT: an interface pointer that is not one of ours.
const DDERR_INVALIDOBJECT: HR = dderr(130);

/// `p` is non-null and not an IDirectDrawSurface7 of ours (an app or another DirectDraw, e.g.
/// Wine's, handed us its object): never cast it to our layout (review finding 5).
fn foreign_surf(p: P) -> bool {
    // SAFETY: a COM pointer starts with its vtable pointer.
    !p.is_null() && !std::ptr::eq(unsafe { *(p as *const *const Vt<49>) }, &SURF7_VT)
}

/// The IDirectDrawSurface7 pointer of a surface given through any of its interfaces (an app may
/// pass a surface of another interface version); other pointers come back unchanged and are then
/// refused as foreign (Windows; d3d9-tables.md section U).
fn norm_surf(p: P) -> P {
    if p.is_null() {
        return p;
    }
    // SAFETY: a COM pointer starts with its vtable pointer.
    let vt = unsafe { *(p as *const *const c_void) };
    let views: [(*const c_void, usize); 6] = [
        (&SURF7_VT as *const Vt<49> as *const c_void, 0),
        (&GAMMA_VT as *const Vt<5> as *const c_void, 1),
        (&SURF1_VT as *const Vt<36> as *const c_void, 2),
        (&SURF2_VT as *const Vt<39> as *const c_void, 3),
        (&SURF3_VT as *const Vt<40> as *const c_void, 4),
        (&SURF4_VT as *const Vt<45> as *const c_void, 5),
    ];
    match views.iter().find(|(v, _)| *v == vt) {
        Some(&(_, k)) => (p as usize - k * size_of::<usize>()) as P,
        None => p,
    }
}

fn surf<'a>(this: P) -> &'a Surf {
    // SAFETY: `this` is the IDirectDrawSurface7 pointer of a live Surf.
    unsafe { &*(this as *const Surf) }
}

impl Surf {
    /// The surface's state; callers hold the DirectDraw lock.
    #[allow(
        clippy::mut_from_ref,
        reason = "guarded by the DirectDraw object's lock"
    )]
    fn st(&self) -> &mut SurfState {
        // SAFETY: only touched under the owning DirectDraw object's lock.
        unsafe { &mut *self.s.get() }
    }
    fn dd(&self) -> &DDraw {
        // SAFETY: a surface holds a reference on its DirectDraw object.
        unsafe { &*self.dd }
    }
    /// The D3D9 render target of a Target surface.
    fn target_surface(&self) -> Option<IDirect3DSurface9> {
        let st = self.st();
        if st.kind == Kind::Target {
            st.surf9.clone()
        } else {
            None
        }
    }
    /// The depth stencil attached to this surface, if any.
    fn attached_depth(&self) -> Option<IDirect3DSurface9> {
        self.st().attached.iter().find_map(|&(a, _)| {
            // SAFETY: attached surfaces are live while attached.
            let a = unsafe { &*a };
            if a.st().kind == Kind::Depth {
                a.st().surf9.clone()
            } else {
                None
            }
        })
    }
    fn ptr(&self) -> *mut Surf {
        self as *const Surf as *mut Surf
    }
}

fn s_addref(p: *const Surf) -> u32 {
    // SAFETY: live surface.
    unsafe { (*p).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

/// Release a surface reference. A complex surface (mip chain, flip chain) is freed as a whole
/// once its root and every child are unreferenced: a child the app or the D3D7 device still
/// holds (GetAttachedSurface, SetRenderTarget, SetTexture of a sublevel) keeps the chain alive
/// after the root's last Release (review 2026-10-29, finding 1). The count only drops under the
/// DirectDraw lock, so the "whole chain unreferenced" decision cannot race another release.
/// AddRef of interface view `k`: answers that interface's count.
fn s_addref_if(p: *const Surf, k: usize) -> u32 {
    s_addref(p);
    // SAFETY: live surface.
    unsafe { (*p).ic[k].fetch_add(1, Ordering::Relaxed) + 1 }
}

/// Release of interface view `k`: an over-release of that interface answers 0 and changes
/// nothing.
fn s_release_if(p: *mut Surf, k: usize) -> u32 {
    // SAFETY: live surface (the caller owns the reference it releases).
    let Ok(c) = (unsafe { &(*p).ic[k] }).dec_nonzero() else {
        return 0;
    };
    s_release(p);
    c - 1
}

/// Move one reference of surface `p` from interface view 0 to `to` (an older-version wrapper
/// handing out its own pointer).
fn s_move_if(p: P, to: usize) {
    if p.is_null() {
        return;
    }
    // SAFETY: a live surface the caller holds a view-0 reference on.
    let s = unsafe { &*(p as *const Surf) };
    s.ic[to].fetch_add(1, Ordering::Relaxed);
    let _ = s.ic[0].dec_nonzero();
}

/// A new surface chain made through an older CreateSurface: its creation interface is view
/// `k` for the root and every complex child, and the root's DirectDraw reference moves to
/// view `ddk` (IDirectDraw4) or becomes an internal hold (IDirectDraw/IDirectDraw2).
fn s_created_as(root: P, k: usize, ddk: Option<usize>) {
    if root.is_null() {
        return;
    }
    let s = surf(root);
    let members: Vec<*mut Surf> = {
        let _g = s.dd().guard();
        let mut m = s.st().chain.clone();
        if !m.iter().any(|&c| std::ptr::eq(c, s.ptr())) {
            m.push(s.ptr());
        }
        m
    };
    for c in members {
        // SAFETY: members of a chain the caller just created and holds.
        let c = unsafe { &*c };
        let n = c.ic[0].swap(0, Ordering::AcqRel);
        c.ic[k].fetch_add(n, Ordering::AcqRel);
    }
    if s.dd_view.swap(ddk.unwrap_or(NO_VIEW), Ordering::AcqRel) == 0 {
        dd_move_if(s.dd, 0, ddk);
    }
}

fn s_release(p: *mut Surf) -> u32 {
    // SAFETY: live surface (the caller owns the reference it releases).
    let s = unsafe { &*p };
    let dd = s.dd;
    let mut later = Deferred::default();
    let n;
    let dd_view;
    {
        let mut g = s.dd().guard();
        let cur = s.refs.load(Ordering::Acquire);
        if cur == 0 {
            // an over-release by the app: never wrap the count
            return 0;
        }
        n = s.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        let root = s.st().root;
        let child = !std::ptr::eq(root, p);
        // a root at 0, or a child back at its implicit reference, may end the chain
        if n > child as u32 || !chain_unreferenced(root) {
            return n;
        }
        // SAFETY: live root until free_surface below.
        dd_view = unsafe { (*root).dd_view.load(Ordering::Acquire) };
        free_surface(&mut g, root, &mut later);
    }
    later.run();
    if dd_view == NO_VIEW {
        dd_release(dd);
    } else {
        dd_release_if(dd, dd_view);
    }
    n
}

/// The root holds no reference and every child of its complex chain only its implicit one
/// (under the lock).
fn chain_unreferenced(root: *mut Surf) -> bool {
    // SAFETY: live root; chain members live until the root is freed.
    let r = unsafe { &*root };
    r.refs.load(Ordering::Acquire) == 0
        && r.st()
            .chain
            .iter()
            .filter(|&&c| !std::ptr::eq(c, root))
            // SAFETY: as above.
            .all(|&c| unsafe { (*c).refs.load(Ordering::Acquire) } <= 1)
}

/// Releases owed by a freed surface, run after the DirectDraw lock is dropped: attachments
/// holding a reference and private-data IUnknowns (an app Release may call back into
/// DirectDraw; the lock is not reentrant, review finding 6).
#[derive(Default)]
struct Deferred {
    surfs: Vec<*mut Surf>,
    unks: Vec<P>,
    /// Palettes and clippers: their last release detaches them from surfaces under those
    /// surfaces' DirectDraw lock (re-review E/B).
    pals: Vec<*mut Pal>,
    clippers: Vec<*mut Clipper>,
}

impl Deferred {
    fn run(self) {
        for q in self.surfs {
            s_release(q);
        }
        for c in self.clippers {
            clipper_release(c);
        }
        for p in self.pals {
            pal_release(p);
        }
        for u in self.unks {
            unknown_release(u);
        }
    }
}

/// Free a root surface and its complex children (under the lock); attachments holding a
/// reference and private IUnknowns are released by the caller afterwards (`later.run()`).
fn free_surface(g: &mut DdState, p: *mut Surf, later: &mut Deferred) {
    // SAFETY: live surface, owned by this call from here on.
    let s = unsafe { &*p };
    let st = s.st();
    if st.freed {
        return;
    }
    st.freed = true;
    let chain = std::mem::take(&mut st.chain);
    for &c in chain.iter().filter(|&&c| !std::ptr::eq(c, p)) {
        free_surface(g, c, later);
    }
    for (a, held) in std::mem::take(&mut st.attached) {
        if held {
            later.surfs.push(a);
        }
    }
    if let Some(dc) = st.dc.take() {
        free_dc(dc);
    }
    g.vidmem = g.vidmem.saturating_sub(std::mem::take(&mut st.vram));
    if !st.clipper.is_null() {
        clipper_unlist(st.clipper, p);
        later.clippers.push(st.clipper);
    }
    if !st.palette.is_null() {
        pal_user(st.palette, p, false);
        later.pals.push(st.palette);
    }
    for (_, d, iu) in std::mem::take(&mut st.private) {
        if iu && d.len() == size_of::<usize>() {
            let q =
                usize::from_ne_bytes(d[..size_of::<usize>()].try_into().unwrap_or_default()) as P;
            later.unks.push(q);
        }
    }
    g.surfaces.retain(|&x| !std::ptr::eq(x, p));
    if g.primary == p {
        g.primary = null_mut();
    }
    if let Some(s9) = &st.surf9
        && g.blit.rt_set == s9.as_raw() as usize
    {
        g.blit.rt_set = 0;
    }
    // SAFETY: allocated by Box in create; no other owner.
    drop(unsafe { Box::from_raw(p) });
}

fn unknown_release(p: P) {
    if p.is_null() {
        return;
    }
    // SAFETY: an IUnknown the app gave us with DDSPD_IUNKNOWNPOINTER.
    unsafe {
        let vt = *(p as *const *const usize);
        let f: unsafe extern "system" fn(P) -> u32 = std::mem::transmute(*vt.add(2));
        f(p);
    }
}

fn unknown_addref(p: P) {
    if p.is_null() {
        return;
    }
    // SAFETY: as above.
    unsafe {
        let vt = *(p as *const *const usize);
        let f: unsafe extern "system" fn(P) -> u32 = std::mem::transmute(*vt.add(1));
        f(p);
    }
}

fn free_dc(dc: DcState) {
    // SAFETY: our own GDI objects.
    unsafe {
        SelectObject(dc.dc, dc.old);
        let _ = DeleteObject(dc.bmp.into());
        let _ = DeleteDC(dc.dc);
    }
}

impl SurfState {
    /// A face (or face mip level) of a cube map.
    fn is_cube(&self) -> bool {
        self.desc.caps.caps2 & rules::DDSCAPS2_CUBEMAP != 0
    }
    fn rect(&self) -> Rect {
        Rect::wh(self.w, self.h)
    }
    fn rows(&self) -> u32 {
        rules::rows(self.fmt, self.h)
    }
    fn row_bytes(&self) -> usize {
        if self.fmt.is_dxt() {
            self.pitch as usize
        } else {
            self.w as usize * self.fmt.bytes() as usize
        }
    }
    /// Bytes of an app-owned (DDSD_LPSURFACE) surface: full pitches but the last row, which
    /// needs only its pixels.
    fn client_len(&self) -> usize {
        let rows = self.rows() as usize;
        if rows == 0 {
            return 0;
        }
        (rows - 1) * self.pitch as usize + self.row_bytes()
    }
    fn alloc_cpu(&mut self) {
        let n = self.pitch as usize * self.rows() as usize;
        if self.cpu.len() != n {
            self.cpu = vec![0; n];
        }
    }
    fn palette(&self) -> [u32; 256] {
        if self.palette.is_null() {
            return [0; 256];
        }
        // SAFETY: held palette.
        unsafe { (*self.palette).entries() }
    }
    fn pal_version(&self) -> u32 {
        if self.palette.is_null() {
            0
        } else {
            // SAFETY: held palette.
            unsafe { (*self.palette).version.load(Ordering::Relaxed) }
        }
    }
    /// Client memory -> `cpu` (before reads).
    fn sync_in(&mut self) {
        if self.ext != 0 {
            self.alloc_cpu();
            let n = self.client_len().min(self.cpu.len());
            // SAFETY: the app's surface memory holds `client_len` bytes (pitch validated at
            // CreateSurface: positive, DWORD-aligned, at least a row).
            unsafe {
                std::ptr::copy_nonoverlapping(self.ext as *const u8, self.cpu.as_mut_ptr(), n)
            };
            self.cpu_ok = true;
            self.gpu_ok = false;
            self.part = None;
        }
    }
    /// `cpu` -> client memory (after this layer wrote the pixels).
    fn sync_out(&mut self) {
        if self.ext != 0 {
            let n = self.client_len().min(self.cpu.len());
            // SAFETY: as in sync_in.
            unsafe { std::ptr::copy_nonoverlapping(self.cpu.as_ptr(), self.ext as *mut u8, n) };
        }
    }
    fn touched_cpu(&mut self) {
        self.cpu_ok = true;
        self.gpu_ok = false;
        self.part = None;
        self.serial = self.serial.wrapping_add(1);
        self.uniq = self.uniq.wrapping_add(1);
    }
    /// `touched_cpu` for a change confined to `r`: a GPU copy that was current before needs
    /// only `r` (with earlier partial changes) uploaded.
    fn touched_cpu_rect(&mut self, r: Rect) {
        let prev = if self.gpu_ok {
            Some(None)
        } else {
            self.part.map(Some)
        };
        self.touched_cpu();
        self.part = match prev {
            Some(None) => Some(r),
            Some(Some(p)) => Some(Rect {
                l: p.l.min(r.l),
                t: p.t.min(r.t),
                r: p.r.max(r.r),
                b: p.b.max(r.b),
            }),
            None => None,
        };
    }
    fn touched_gpu(&mut self) {
        self.cpu_ok = false;
        self.serial = self.serial.wrapping_add(1);
        self.uniq = self.uniq.wrapping_add(1);
    }
}

/// Make a surface's system-memory pixels current (reads back render targets).
fn ensure_cpu(g: &mut DdState, s: &Surf) -> bool {
    let st = s.st();
    st.sync_in();
    if st.cpu_ok {
        return true;
    }
    st.alloc_cpu();
    if st.kind != Kind::Target {
        st.cpu_ok = true;
        return true;
    }
    let (Some(dev), Some(rt)) = (g.device(), st.surf9.clone()) else {
        return false;
    };
    let Some(f9) = st.fmt.d3d9() else {
        return false;
    };
    let Some(rb) = g.readback_surface(&dev, st.w, st.h, f9) else {
        return false;
    };
    g.end_blits();
    let rbytes = st.row_bytes();
    // SAFETY: device and surface calls on live objects; rows copied within both pitches.
    unsafe {
        if dev.GetRenderTargetData(&rt, &rb).is_err() {
            return false;
        }
        let mut lr = D3DLOCKED_RECT::default();
        if rb.LockRect(&mut lr, null(), DDLOCK_READONLY).is_err() {
            return false;
        }
        for y in 0..st.h as usize {
            let src = (lr.pBits as *const u8).add(y * lr.Pitch as usize);
            let dst = st.cpu.as_mut_ptr().add(y * st.pitch as usize);
            std::ptr::copy_nonoverlapping(src, dst, rbytes);
        }
        let _ = rb.UnlockRect();
    }
    dbgd!(20, "readback {}x{} {:?}", st.w, st.h, st.fmt);
    count(&C_READBACK, 1);
    st.cpu_ok = true;
    true
}

/// Read rectangle `r` of render target `s` (rows of `r.w()` pixels, tightly packed): a GPU copy
/// into a render target of that size, then a readback of just that.
fn read_target_rect(g: &mut DdState, s: &Surf, r: Rect) -> Option<Vec<u8>> {
    let st = s.st();
    let dev = g.device()?;
    let rt = st.surf9.clone()?;
    let f9 = st.fmt.d3d9()?;
    let (w, h) = (r.w() as u32, r.h() as u32);
    let tmp = match g
        .tmp_rt
        .iter()
        .find(|(a, b, c, _)| (*a, *b, *c) == (w, h, f9))
    {
        Some((_, _, _, t)) => t.clone(),
        None => {
            let mut t = None;
            // SAFETY: device call.
            unsafe {
                dev.CreateRenderTarget(
                    w,
                    h,
                    D3DFORMAT(f9),
                    D3DMULTISAMPLE_NONE,
                    0,
                    false,
                    &mut t,
                    null_mut(),
                )
                .ok()?;
            }
            let t = t?;
            if g.tmp_rt.len() > 4 {
                g.tmp_rt.remove(0);
            }
            g.tmp_rt.push((w, h, f9, t.clone()));
            t
        }
    };
    let rb = g.readback_surface(&dev, w, h, f9)?;
    let rc = RECT {
        left: r.l,
        top: r.t,
        right: r.r,
        bottom: r.b,
    };
    let row = (w * st.fmt.bytes()) as usize;
    let mut out = vec![0u8; row * h as usize];
    // SAFETY: device and surface calls on live objects; rows copied within both pitches.
    unsafe {
        dev.StretchRect(&rt, &rc, &tmp, null(), D3DTEXF_NONE).ok()?;
        dev.GetRenderTargetData(&tmp, &rb).ok()?;
        let mut lr = D3DLOCKED_RECT::default();
        rb.LockRect(&mut lr, null(), DDLOCK_READONLY).ok()?;
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(
                (lr.pBits as *const u8).add(y * lr.Pitch as usize),
                out.as_mut_ptr().add(y * row),
                row,
            );
        }
        let _ = rb.UnlockRect();
    }
    count(&C_READBACK, 1);
    dbgd!(20, "readback rect {:?} of {}x{}", r, st.w, st.h);
    Some(out)
}

/// Copy `st`'s CPU pixels into level `level` of `tex` (converted to A8R8G8B8 when `conv`).
fn upload_level(
    st: &SurfState,
    tex: &IDirect3DTexture9,
    level: u32,
    conv: bool,
    key: Option<Key>,
) -> bool {
    upload_rect(st, TexRef::Flat(tex), level, conv, key, None)
}

/// `upload_level` of rectangle `part` only (None: the whole level; DXT formats always whole).
fn upload_rect(
    st: &SurfState,
    tex: TexRef<'_>,
    level: u32,
    conv: bool,
    key: Option<Key>,
    part: Option<Rect>,
) -> bool {
    let pal = if st.fmt == Fmt::P8 {
        st.palette()
    } else {
        [0; 256]
    };
    let full = st.rect();
    let r = match part {
        Some(p) if !st.fmt.is_dxt() => p.intersect(&full),
        _ => full,
    };
    if r.empty() {
        return true;
    }
    let whole = r == full;
    let rc = RECT {
        left: r.l,
        top: r.t,
        right: r.r,
        bottom: r.b,
    };
    let mut lr = D3DLOCKED_RECT::default();
    // SAFETY: texture lock of `r` of an existing level (pBits points at its top-left texel);
    // rows copied within both pitches and inside `r`.
    unsafe {
        let rp = if whole { null() } else { &rc as *const RECT };
        if !tex.lock(level, &mut lr, rp) {
            return false;
        }
        let (rows, rb, x0, y0, w) = if whole {
            (st.rows() as usize, st.row_bytes(), 0, 0, st.w as usize)
        } else {
            let b = st.fmt.bytes() as usize;
            (
                r.h() as usize,
                r.w() as usize * b,
                r.l as usize * b,
                r.t as usize,
                r.w() as usize,
            )
        };
        for y in 0..rows {
            let so = (y0 + y) * st.pitch as usize + x0;
            let src = &st.cpu[so..so + rb];
            let dst = (lr.pBits as *mut u8).add(y * lr.Pitch as usize);
            if conv {
                let d = std::slice::from_raw_parts_mut(dst, w * 4);
                rules::convert_row(st.fmt, src, d, w, key, &pal);
            } else {
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, rb);
            }
        }
        tex.unlock(level);
    }
    true
}

/// Make a surface's GPU copy current: Plain roots upload dirty levels into their texture
/// (re-created when the key or palette changed), Targets get their CPU pixels drawn in.
/// The surface whose `tex` holds `s`'s GPU copy: the root of a mip chain, else `s` itself
/// (flip-chain back buffers and standalone surfaces have their own).
fn tex_owner(s: &Surf) -> &Surf {
    let st = s.st();
    if st.desc.caps.caps & rules::DDSCAPS_MIPMAP != 0 || st.is_cube() {
        // SAFETY: the root of a live complex surface.
        unsafe { &*st.root }
    } else {
        s
    }
}

/// The levels of `owner`'s texture (index = level; cube maps: face * levels + level).
fn tex_levels(owner: &Surf) -> Vec<*mut Surf> {
    let os = owner.st();
    if (os.desc.caps.caps & rules::DDSCAPS_MIPMAP != 0 || os.is_cube()) && !os.chain.is_empty() {
        os.chain.clone()
    } else {
        vec![owner.ptr()]
    }
}

/// The faces of cube map `st` (DDSCAPS2_CUBEMAP_* bits): a root's are its chain's, every other
/// face's its own (its chain is empty); 0 for a surface that is not a cube map.
fn cube_faces(st: &SurfState) -> u32 {
    if !st.is_cube() {
        return 0;
    }
    st.chain.iter().fold(st.desc.caps.caps2, |m, &c| {
        // SAFETY: live chain members.
        m | unsafe { (*c).st().desc.caps.caps2 }
    }) & rules::DDSCAPS2_CUBEMAP_ALLFACES
}

/// A Direct3D 9 texture level (or cube face level) the CPU pixels upload into.
#[derive(Clone, Copy)]
enum TexRef<'a> {
    Flat(&'a IDirect3DTexture9),
    Face(&'a IDirect3DCubeTexture9, D3DCUBEMAP_FACES),
}

impl TexRef<'_> {
    /// LockRect of `level` (`r` None: the whole level).
    unsafe fn lock(&self, level: u32, lr: &mut D3DLOCKED_RECT, r: *const RECT) -> bool {
        // SAFETY: device calls on a live texture.
        unsafe {
            match self {
                TexRef::Flat(t) => t.LockRect(level, lr, r, 0).is_ok(),
                TexRef::Face(t, f) => t.LockRect(*f, level, lr, r, 0).is_ok(),
            }
        }
    }
    unsafe fn unlock(&self, level: u32) {
        // SAFETY: device calls on a live, locked texture level.
        unsafe {
            let _ = match self {
                TexRef::Flat(t) => t.UnlockRect(level),
                TexRef::Face(t, f) => t.UnlockRect(*f, level),
            };
        }
    }
}

fn ensure_gpu(g: &mut DdState, s: &Surf) -> bool {
    let st = s.st();
    match st.kind {
        Kind::Plain | Kind::Primary => {
            let root = tex_owner(s);
            let rs = root.st();
            let chain = tex_levels(root);
            for &c in &chain {
                // SAFETY: live chain members.
                unsafe { (*c).st().sync_in() };
            }
            let key = rs.ck_src;
            let pal = rs.pal_version();
            let conv = key.is_some() || rs.fmt.d3d9().is_none();
            let f9 = if conv {
                21
            } else {
                rs.fmt.d3d9().unwrap_or(21)
            };
            let cube = rs.is_cube();
            let has = if cube {
                rs.cube.is_some()
            } else {
                rs.tex.is_some()
            };
            let stale = !has || rs.tex_key != key || (rs.fmt == Fmt::P8 && rs.tex_pal != pal);
            // SAFETY: live chain members.
            if !stale && chain.iter().all(|&c| unsafe { (*c).st().gpu_ok }) {
                return true;
            }
            let Some(dev) = g.device() else { return false };
            // cube maps: the named faces, `levels` levels each, in the chain
            let levels = if cube {
                (chain.len() / (cube_faces(rs).count_ones() as usize).max(1)).max(1) as u32
            } else {
                chain.len() as u32
            };
            if stale {
                // SAFETY: device calls.
                let ok = unsafe {
                    if cube {
                        let mut t = None;
                        let r = dev.CreateCubeTexture(
                            rs.w,
                            levels,
                            0,
                            D3DFORMAT(f9),
                            D3DPOOL_MANAGED,
                            &mut t,
                            null_mut(),
                        );
                        let ok = r.is_ok() && t.is_some();
                        rs.cube = t;
                        ok
                    } else {
                        let mut t = None;
                        let r = dev.CreateTexture(
                            rs.w,
                            rs.h,
                            levels,
                            0,
                            D3DFORMAT(f9),
                            D3DPOOL_MANAGED,
                            &mut t,
                            null_mut(),
                        );
                        let ok = r.is_ok() && t.is_some();
                        rs.tex = t;
                        ok
                    }
                };
                if !ok {
                    log_line(&format!(
                        "ddraw: texture {}x{} fmt {f9} (cube {cube}) failed",
                        rs.w, rs.h
                    ));
                    return false;
                }
                rs.tex_key = key;
                rs.tex_pal = pal;
                for &c in &chain {
                    // SAFETY: live chain members.
                    unsafe {
                        (*c).st().gpu_ok = false;
                        (*c).st().part = None;
                    }
                }
            }
            let (tex, ctex) = (rs.tex.clone(), rs.cube.clone());
            for (i, &c) in chain.iter().enumerate() {
                // SAFETY: live chain members.
                let cs = unsafe { (*c).st() };
                if !cs.gpu_ok {
                    if !cs.cpu_ok {
                        cs.alloc_cpu();
                        cs.cpu_ok = true;
                    }
                    let i = i as u32;
                    let (t, l) = match (&tex, &ctex) {
                        (_, Some(ct)) if cube => (
                            TexRef::Face(
                                ct,
                                D3DCUBEMAP_FACES(rules::cube_face_index(cs.desc.caps.caps2) as i32),
                            ),
                            i % levels,
                        ),
                        (Some(t), _) if !cube => (TexRef::Flat(t), i),
                        _ => return false,
                    };
                    let part = cs.part.take();
                    upload_rect(cs, t, l, conv, key, part);
                    cs.gpu_ok = true;
                }
            }
            dbgd!(
                40,
                "upload {}x{} {:?} levels {} key {:?}",
                rs.w,
                rs.h,
                rs.fmt,
                chain.len(),
                key
            );
            count(&C_UPLOAD_KB, rs.pitch * rs.h / 1024);
            true
        }
        Kind::Target => {
            if st.gpu_ok {
                return true;
            }
            let Some(dev) = g.device() else { return false };
            let Some(f9) = st.fmt.d3d9() else {
                return false;
            };
            if st.staging.is_none() {
                let mut t = None;
                // SAFETY: device call.
                unsafe {
                    let _ = dev.CreateTexture(
                        st.w,
                        st.h,
                        1,
                        0,
                        D3DFORMAT(f9),
                        D3DPOOL_MANAGED,
                        &mut t,
                        null_mut(),
                    );
                }
                st.staging = t;
            }
            let (Some(stg), Some(rt)) = (st.staging.clone(), st.surf9.clone()) else {
                return false;
            };
            upload_level(st, &stg, 0, false, None);
            let r = st.rect();
            g.quad(
                &dev,
                &stg,
                (st.w, st.h),
                r,
                &rt,
                r,
                false,
                false,
                (false, false),
            );
            st.gpu_ok = true;
            dbgd!(20, "target upload {}x{}", st.w, st.h);
            count(&C_TARGET_UPLOAD, 1);
            true
        }
        Kind::Depth => true,
    }
}

/// The texture a blit from `s` samples, with its size.
fn blit_source(
    g: &mut DdState,
    s: &Surf,
    key: Option<Key>,
) -> Option<(IDirect3DTexture9, (u32, u32))> {
    let st = s.st();
    // a texture whose level 0 is this surface (blits sample level 0: MAXMIPLEVEL 0)
    // (cube faces: always the private copy, their texture is a cube)
    let plain_root = st.kind == Kind::Plain && std::ptr::eq(tex_owner(s), s) && !st.is_cube();
    if st.kind == Kind::Target && key.is_none() {
        ensure_gpu(g, s);
        return st.tex.clone().map(|t| (t, (st.w, st.h)));
    }
    if plain_root && (key.is_none() || key == st.ck_src) {
        if !ensure_gpu(g, s) {
            return None;
        }
        return st.tex.clone().map(|t| (t, (st.w, st.h)));
    }
    // keyed copies of render targets, blits from mip levels, key overrides: a private
    // A8R8G8B8 copy of the CPU pixels
    if !ensure_cpu(g, s) {
        return None;
    }
    let serial = st.serial;
    if let Some((t, k, gn)) = &st.kcopy
        && *k == key
        && *gn == serial
    {
        return Some((t.clone(), (st.w, st.h)));
    }
    let dev = g.device()?;
    let mut t = None;
    // SAFETY: device call.
    unsafe {
        dev.CreateTexture(
            st.w,
            st.h,
            1,
            0,
            D3DFMT_A8R8G8B8,
            D3DPOOL_MANAGED,
            &mut t,
            null_mut(),
        )
        .ok()?;
    }
    let t = t?;
    upload_level(st, &t, 0, true, key);
    st.kcopy = Some((t.clone(), key, serial));
    Some((t, (st.w, st.h)))
}

/// CPU blit between system-memory pixels (nearest-neighbour stretch, source key, mirroring).
/// `src` None: a blit within `dst` (the source rows are copied first).
/// A blit source in system memory: pixels, pitch, format, palette.
type CpuSrc<'a> = (&'a [u8], usize, Fmt, [u32; 256]);

fn cpu_src(s: &SurfState) -> CpuSrc<'_> {
    let pal = if s.fmt == Fmt::P8 {
        s.palette()
    } else {
        [0; 256]
    };
    (&s.cpu[..], s.pitch as usize, s.fmt, pal)
}

fn cpu_blit(
    dst: &mut SurfState,
    dr: Rect,
    src: Option<CpuSrc<'_>>,
    sr: Rect,
    key: Option<Key>,
    mirror: (bool, bool),
) {
    let db = dst.fmt.bytes() as usize;
    let dpitch = dst.pitch as usize;
    let tmp: Vec<u8>;
    let (sbuf, spitch, sfmt, spal) = match src {
        Some(s) => s,
        None => {
            tmp = dst.cpu.clone();
            (&tmp[..], dst.pitch as usize, dst.fmt, dst.palette())
        }
    };
    let sbpp = sfmt.bytes() as usize;
    let (dw, dh) = (dr.w() as usize, dr.h() as usize);
    let (sw, sh) = (sr.w() as usize, sr.h() as usize);
    let same = sfmt == dst.fmt;
    let stretch = dw != sw || dh != sh;
    // block formats: whole 4x4 blocks between surfaces of the same format, nothing else (no
    // per-pixel path for them) (Windows; d3d9-tables.md section U).
    if sfmt.is_dxt() || dst.fmt.is_dxt() {
        if !same || stretch || key.is_some() || mirror.0 || mirror.1 {
            return;
        }
        if [sr.l, sr.t, dr.l, dr.t].iter().any(|&v| v % 4 != 0) {
            return;
        }
        let bb = db; // bytes per block
        let (bw, bh) = (dw.div_ceil(4), dh.div_ceil(4));
        for by in 0..bh {
            let so = (sr.t as usize / 4 + by) * spitch + sr.l as usize / 4 * bb;
            let o = (dr.t as usize / 4 + by) * dpitch + dr.l as usize / 4 * bb;
            let n = bw * bb;
            if so + n > sbuf.len() || o + n > dst.cpu.len() {
                return;
            }
            dst.cpu[o..o + n].copy_from_slice(&sbuf[so..so + n]);
        }
        return;
    }
    for y in 0..dh {
        let sy0 = if stretch { y * sh / dh } else { y };
        let sy = sr.t as usize + if mirror.1 { sh - 1 - sy0 } else { sy0 };
        let srow = &sbuf[sy * spitch..];
        let drow = (dr.t as usize + y) * dpitch + dr.l as usize * db;
        if same && !stretch && key.is_none() && !mirror.0 {
            let n = dw * db;
            let so = sr.l as usize * sbpp;
            dst.cpu[drow..drow + n].copy_from_slice(&srow[so..so + n]);
            continue;
        }
        for x in 0..dw {
            let sx0 = if stretch { x * sw / dw } else { x };
            let sx = sr.l as usize + if mirror.0 { sw - 1 - sx0 } else { sx0 };
            let sp = &srow[sx * sbpp..sx * sbpp + sbpp];
            let v = rules::raw(sfmt, sp);
            if let Some(k) = key
                && k.hit(sfmt, v)
            {
                continue;
            }
            let out = if same {
                v
            } else {
                rules::from_argb(dst.fmt, rules::to_argb(sfmt, sp, &spal))
            };
            let o = drow + x * db;
            rules::put_raw(db as u32, &mut dst.cpu[o..o + db], out);
        }
    }
}

fn cpu_fill(st: &mut SurfState, r: Rect, v: u32) {
    let b = st.fmt.bytes() as usize;
    if b > 4 {
        return; // block and wide depth formats: refused by the callers
    }
    let mut px = [0u8; 4];
    rules::put_raw(b as u32, &mut px, v);
    for y in r.t..r.b {
        let o = y as usize * st.pitch as usize + r.l as usize * b;
        for x in 0..r.w() as usize {
            st.cpu[o + x * b..o + x * b + b].copy_from_slice(&px[..b]);
        }
    }
}

/// Client-area origin (screen coordinates) and size of `hwnd`.
fn client_of(hwnd: HWND) -> (POINT, (u32, u32)) {
    let mut p = POINT::default();
    let mut rc = RECT::default();
    // SAFETY: plain window queries (a dead window leaves zeros).
    unsafe {
        let _ = ClientToScreen(hwnd, &mut p);
        let _ = GetClientRect(hwnd, &mut rc);
    }
    (
        p,
        (
            (rc.right - rc.left).max(0) as u32,
            (rc.bottom - rc.top).max(0) as u32,
        ),
    )
}

/// Draw `sr` of a source surface (or fill with D3DCOLOR `fill`) into the window at screen
/// rect `dr` (None: the whole client area, a flip) and present that rectangle.
fn to_window(
    g: &mut DdState,
    hwnd: HWND,
    dr: Option<Rect>,
    src: Option<(&Surf, Rect, Option<Key>)>,
    fill: Option<u32>,
    mirror: (bool, bool),
) -> HR {
    // SAFETY: plain query.
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return DD_OK;
    }
    let Some(dev) = g.device() else {
        return DDERR_GENERIC;
    };
    let (org, (cw, ch)) = client_of(hwnd);
    let client = Rect::wh(cw, ch).intersect(&Rect::wh(g.bb.0, g.bb.1));
    let d = match dr {
        Some(r) => r.offset(-org.x, -org.y),
        None => Rect::wh(cw, ch),
    };
    let Some(bb) = g.bb_surf.clone() else {
        return DDERR_GENERIC;
    };
    let shown = match (src, fill) {
        (Some((s, sr, key)), _) => {
            let Some((sr, d)) = rules::clip_blit(sr, d, client) else {
                return DD_OK;
            };
            let Some((tex, size)) = blit_source(g, s, key) else {
                return DDERR_GENERIC;
            };
            g.quad(&dev, &tex, size, sr, &bb, d, key.is_some(), false, mirror);
            d
        }
        (None, Some(c)) => {
            let d = d.intersect(&client);
            if d.empty() {
                return DD_OK;
            }
            let rc = RECT {
                left: d.l,
                top: d.t,
                right: d.r,
                bottom: d.b,
            };
            // SAFETY: device call.
            unsafe {
                let _ = dev.ColorFill(&bb, &rc, c);
            }
            d
        }
        _ => return DD_OK,
    };
    g.end_blits();
    g.present(&dev, hwnd, shown);
    DD_OK
}

fn rect_of(p: *const RECT) -> Option<Rect> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the app's RECT.
    let r = unsafe { *p };
    Some(Rect {
        l: r.left,
        t: r.top,
        r: r.right,
        b: r.bottom,
    })
}

/// One blit (Blt and BltFast): `fast` skips clippers and reports out-of-bounds rects. A clipped Blt
/// to a surface whose clipper holds a list of several rectangles runs once per rectangle: a
/// two-rectangle region leaves the rest of the destination untouched (Windows; d3d9-tables.md
/// section U).
fn blit(
    g: &mut DdState,
    d: &Surf,
    dr: Option<Rect>,
    src: Option<&Surf>,
    sr: Option<Rect>,
    flags: u32,
    fx: Option<&BltFx>,
    key: Option<Key>,
    fast: bool,
) -> HR {
    let ds = d.st();
    if !fast && ds.kind != Kind::Primary && clipper_live(ds.clipper) {
        // SAFETY: held clipper.
        if let Some(list) = unsafe { &*ds.clipper }.list()
            && list.len() > 1
        {
            let full = ds.rect();
            let mut hr = DD_OK;
            for r in list {
                let r = r.intersect(&full);
                if r.empty() {
                    continue;
                }
                hr = blit_one(g, d, dr, src, sr, flags, fx, key, fast, Some(r));
                if hr < 0 {
                    break;
                }
            }
            return hr;
        }
    }
    blit_one(g, d, dr, src, sr, flags, fx, key, fast, None)
}

/// `blit` with the destination clip given (`clip_in`) or taken from the clipper.
fn blit_one(
    g: &mut DdState,
    d: &Surf,
    dr: Option<Rect>,
    src: Option<&Surf>,
    sr: Option<Rect>,
    flags: u32,
    fx: Option<&BltFx>,
    key: Option<Key>,
    fast: bool,
    clip_in: Option<Rect>,
) -> HR {
    let ds = d.st();
    if ds.locked && d.st().kind != Kind::Primary {
        return DDERR_SURFACEBUSY;
    }
    let full = if ds.kind == Kind::Primary {
        Rect::wh(g.mode.w, g.mode.h)
    } else {
        ds.rect()
    };
    let dr0 = dr.unwrap_or(full);
    let mirror = match fx {
        Some(f) if flags & DDBLT_DDFX != 0 => (
            f.ddfx & DDBLTFX_MIRRORLEFTRIGHT != 0,
            f.ddfx & DDBLTFX_MIRRORUPDOWN != 0,
        ),
        _ => (false, false),
    };
    // the window primary blits present into
    let win = if ds.kind == Kind::Primary {
        g.target_window(ds.clipper)
    } else {
        HWND::default()
    };
    // destination clip: the clipper's window or list for clipped Blts, else the surface
    // (non-primary destinations: rect validation always, the clip never leaves the surface;
    // review 2026-10-29 finding 3)
    if ds.kind != Kind::Primary && dr.is_some() && !dr0.inside(full.w() as u32, full.h() as u32) {
        return DDERR_INVALIDRECT;
    }
    let clip = if let Some(c) = clip_in {
        c
    } else if !fast && clipper_live(ds.clipper) {
        // SAFETY: held clipper.
        let c = unsafe { &*ds.clipper };
        match c.bounds() {
            Some(b) if ds.kind == Kind::Primary => b,
            Some(b) => b.intersect(&full),
            None => full,
        }
    } else {
        full
    };
    if dr0.r < dr0.l || dr0.b < dr0.t {
        return DDERR_INVALIDRECT;
    }

    // fills
    let fill = if flags & DDBLT_COLORFILL != 0 {
        Some(fx.map_or(0, |f| f.fill as u32))
    } else if flags & DDBLT_ROP != 0 && src.is_none() {
        match fx.map_or(0, |f| f.rop) {
            BLACKNESS => Some(0),
            WHITENESS => Some(u32::MAX),
            _ => return DDERR_INVALIDPARAMS,
        }
    } else {
        None
    };
    if flags & DDBLT_DEPTHFILL != 0 {
        return depth_fill(g, d, fx.map_or(0, |f| f.fill as u32));
    }
    // block formats are never filled (COLORFILL E_NOTIMPL, a ROP fill INVALIDPARAMS) (Windows;
    // d3d9-tables.md section U).
    if fill.is_some() && ds.fmt.is_dxt() {
        return if flags & DDBLT_COLORFILL != 0 {
            0x8000_4001_u32 as i32
        } else {
            DDERR_INVALIDPARAMS
        };
    }
    if let Some(v) = fill {
        let r = dr0.intersect(&clip);
        if r.empty() {
            return DD_OK;
        }
        dbgd!(40, "fill {:?} {:?} v {v:#x} kind {:?}", ds.fmt, r, ds.kind);
        return match ds.kind {
            Kind::Primary => {
                let c = rules::fill_argb(ds.fmt, v, &ds.palette());
                to_window(g, win, Some(r), None, Some(c), mirror)
            }
            Kind::Target => {
                let Some(dev) = g.device() else {
                    return DDERR_GENERIC;
                };
                ensure_gpu(g, d);
                let c = rules::fill_argb(ds.fmt, v, &ds.palette());
                let rc = RECT {
                    left: r.l,
                    top: r.t,
                    right: r.r,
                    bottom: r.b,
                };
                if let Some(s9) = &ds.surf9 {
                    // SAFETY: device call.
                    unsafe {
                        let _ = dev.ColorFill(s9, &rc, c);
                    }
                }
                ds.touched_gpu();
                DD_OK
            }
            Kind::Plain => {
                if !ensure_cpu(g, d) {
                    return DDERR_GENERIC;
                }
                cpu_fill(ds, r, v);
                ds.touched_cpu_rect(r);
                ds.sync_out();
                DD_OK
            }
            Kind::Depth => DDERR_UNSUPPORTED,
        };
    }

    let Some(s) = src else {
        return DDERR_INVALIDPARAMS;
    };
    let ss = s.st();
    if ss.locked && !std::ptr::eq(s, d) {
        return DDERR_SURFACEBUSY;
    }
    let sfull = if ss.kind == Kind::Primary {
        Rect::wh(g.mode.w, g.mode.h)
    } else {
        ss.rect()
    };
    let sr0 = sr.unwrap_or(sfull);
    if !sr0.inside(sfull.w() as u32, sfull.h() as u32) {
        return DDERR_INVALIDRECT;
    }
    if sr0.empty() || dr0.empty() {
        return if fast { DD_OK } else { DDERR_INVALIDRECT };
    }
    let Some((sr1, dr1)) = rules::clip_blit(sr0, dr0, clip) else {
        return DD_OK;
    };
    if ss.kind == Kind::Plain && ds.kind == Kind::Plain {
        dbgd!(
            60,
            "blt cpu {:?}{:?} -> {:?}{:?} key {:?}",
            sr1,
            ss.fmt,
            dr1,
            ds.fmt,
            key
        );
    } else {
        dbgd!(
            300,
            "blt {:?}{:?} -> {:?}{:?} key {:?} src {:?} dst {:?}",
            sr1,
            ss.fmt,
            dr1,
            ds.fmt,
            key,
            ss.kind,
            ds.kind
        );
    }
    match ds.kind {
        Kind::Primary => {
            if ss.kind == Kind::Primary {
                return DD_OK;
            }
            to_window(g, win, Some(dr1), Some((s, sr1, key)), None, mirror)
        }
        Kind::Target if !std::ptr::eq(s, d) && ss.kind != Kind::Depth => {
            let Some(dev) = g.device() else {
                return DDERR_GENERIC;
            };
            ensure_gpu(g, d);
            let Some((tex, size)) = blit_source(g, s, key) else {
                return DDERR_GENERIC;
            };
            let Some(rt) = ds.surf9.clone() else {
                return DDERR_GENERIC;
            };
            if dbg_on() && ss.cpu_ok && !ss.cpu.is_empty() {
                let b = ss.fmt.bytes() as usize;
                let o = (ss.h as usize / 2) * ss.pitch as usize + (ss.w as usize / 2) * b;
                let keyed = (0..ss.h as usize)
                    .flat_map(|y| (0..ss.w as usize).map(move |x| (y, x)))
                    .filter(|&(y, x)| {
                        let q = y * ss.pitch as usize + x * b;
                        key.is_some_and(|k| k.hit(ss.fmt, rules::raw(ss.fmt, &ss.cpu[q..q + b])))
                    })
                    .count();
                dbgd!(
                    80,
                    "gpu blt src {}x{} centre {:#x} keyed {keyed} of {} gpu_ok {}",
                    ss.w,
                    ss.h,
                    rules::raw(ss.fmt, &ss.cpu[o..o + b]),
                    ss.w * ss.h,
                    ss.gpu_ok
                );
            }
            g.quad(
                &dev,
                &tex,
                size,
                sr1,
                &rt,
                dr1,
                key.is_some(),
                false,
                mirror,
            );
            count(&C_GPU_BLIT, 1);
            ds.touched_gpu();
            DD_OK
        }
        Kind::Target | Kind::Plain => {
            if !ensure_cpu(g, d) {
                return DDERR_GENERIC;
            }
            if ss.kind == Kind::Target && !ss.cpu_ok && !std::ptr::eq(s, d) {
                // a rectangle of a render target into system memory: read back only that rectangle
                let Some(buf) = read_target_rect(g, s, sr1) else {
                    return DDERR_GENERIC;
                };
                let pitch = sr1.w() as usize * ss.fmt.bytes() as usize;
                let r0 = Rect::wh(sr1.w() as u32, sr1.h() as u32);
                cpu_blit(
                    ds,
                    dr1,
                    Some((&buf, pitch, ss.fmt, [0; 256])),
                    r0,
                    key,
                    mirror,
                );
            } else if !ensure_cpu(g, s) {
                return DDERR_GENERIC;
            } else if std::ptr::eq(s, d) {
                cpu_blit(ds, dr1, None, sr1, key, mirror);
            } else {
                cpu_blit(ds, dr1, Some(cpu_src(ss)), sr1, key, mirror);
            }
            ds.touched_cpu_rect(dr1);
            ds.sync_out();
            count(&C_CPU_BLIT, 1);
            DD_OK
        }
        Kind::Depth => DDERR_UNSUPPORTED,
    }
}

/// DDBLT_DEPTHFILL: clear a Z buffer attached to the Direct3D 7 device's render target.
fn depth_fill(g: &mut DdState, d: &Surf, v: u32) -> HR {
    let ds = d.st();
    if ds.kind != Kind::Depth {
        return DDERR_INVALIDPARAMS;
    }
    let Some(dev) = g.device() else {
        return DDERR_GENERIC;
    };
    let Some(z) = ds.surf9.clone() else {
        return DDERR_GENERIC;
    };
    // a render target of at most the Z buffer's size: the device's, if this is its Z buffer
    if g.dev7.is_null() {
        return DD_OK;
    }
    // SAFETY: the live Direct3D 7 device (it unregisters itself when freed).
    let rt = unsafe { &*(*g.dev7).rt };
    if rt.attached_depth().as_ref().map(|s| s.as_raw()) != Some(z.as_raw()) {
        return DD_OK;
    }
    let bits = ds.fmt.pixel_format().m2;
    let zf = if bits == 0 {
        0.0
    } else {
        (v & bits) as f32 / bits as f32
    };
    g.end_blits();
    // SAFETY: device calls; the app's viewport is put back.
    unsafe {
        let mut vp = D3DVIEWPORT9::default();
        let _ = dev.GetViewport(&mut vp);
        let full = D3DVIEWPORT9 {
            X: 0,
            Y: 0,
            Width: ds.w,
            Height: ds.h,
            MinZ: 0.0,
            MaxZ: 1.0,
        };
        let _ = dev.SetViewport(&full);
        let _ = dev.Clear(0, null(), D3DCLEAR_ZBUFFER as u32, 0, zf, 0);
        let _ = dev.SetViewport(&vp);
    }
    DD_OK
}

fn src_key(s: &Surf, flags_key: bool, override_: Option<Key>) -> Option<Key> {
    if let Some(k) = override_ {
        return Some(k);
    }
    if flags_key { s.st().ck_src } else { None }
}

// ------------------------------------------------------------------ IDirectDrawSurface7

static SURF7_VT: Vt<49> = vt![
    s_qi,
    s_addref_m,
    s_release_m,
    s_add_attached,
    s_add_overlay_dirty,
    s_blt,
    s_blt_batch,
    s_blt_fast,
    s_delete_attached,
    s_enum_attached,
    s_enum_overlay_z,
    s_flip,
    s_get_attached,
    s_get_blt_status,
    s_get_caps,
    s_get_clipper,
    s_get_color_key,
    s_get_dc,
    s_get_flip_status,
    s_get_overlay_pos,
    s_get_palette,
    s_get_pixel_format,
    s_get_desc,
    s_initialize,
    s_is_lost,
    s_lock,
    s_release_dc,
    s_restore,
    s_set_clipper,
    s7_set_color_key,
    s_set_overlay_pos,
    s7_set_palette,
    s_unlock,
    s_update_overlay,
    s_update_overlay_display,
    s_update_overlay_z,
    s_get_dd,
    s_page_lock,
    s_page_unlock,
    s_set_desc,
    s_set_private,
    s_get_private,
    s_free_private,
    s_get_uniq,
    s_change_uniq,
    s_set_priority,
    s_get_priority,
    s_set_lod,
    s_get_lod,
];

unsafe extern "system" fn s_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, &IID_SURF7) || guid_eq(riid, &IID_IUNKNOWN) {
        s_addref_if(this as *const Surf, 0);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    for (k, iid) in [
        (2, &IID_SURF1),
        (3, &IID_SURF2),
        (4, &IID_SURF3),
        (5, &IID_SURF4),
    ] {
        if guid_eq(riid, iid) {
            s_addref_if(this as *const Surf, k);
            // SAFETY: out checked.
            unsafe { *out = (this as usize + k * PTR) as P };
            return DD_OK;
        }
    }
    if guid_eq(riid, &IID_GAMMA) {
        s_addref_if(this as *const Surf, 1);
        // SAFETY: out checked; the gamma vtable field follows the surface vtable.
        unsafe { *out = (this as usize + size_of::<usize>()) as P };
        return DD_OK;
    }
    if !riid.is_null() {
        // SAFETY: non-null REFIID.
        let iid = unsafe { *riid };
        log_line(&format!("ddraw: surface QI {iid:?} -> E_NOINTERFACE"));
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn s_addref_m(this: P) -> u32 {
    s_addref_if(this as *const Surf, 0)
}
unsafe extern "system" fn s_release_m(this: P) -> u32 {
    s_release_if(this as *mut Surf, 0)
}

unsafe extern "system" fn s_add_attached(this: P, a: P) -> HR {
    if a.is_null() || a == this {
        return DDERR_CANNOTATTACHSURFACE;
    }
    if foreign_surf(a) {
        return DDERR_INVALIDOBJECT;
    }
    let s = surf(this);
    let at = surf(a);
    let _g = s.dd().guard();
    let st = s.st();
    // Z buffers attach to render targets / offscreen surfaces (one each)
    if at.st().kind != Kind::Depth || st.kind == Kind::Depth {
        return DDERR_CANNOTATTACHSURFACE;
    }
    // SAFETY: attached surfaces are live while attached.
    let is_depth = |x: *mut Surf| {
        // SAFETY: attached surfaces are live while attached.
        unsafe { (*x).st().kind == Kind::Depth }
    };
    if st.attached.iter().any(|&(x, _)| is_depth(x)) {
        return DDERR_CANNOTATTACHSURFACE;
    }
    s_addref(at);
    st.attached.push((at.ptr(), true));
    dbgd!(
        10,
        "attach Z {}x{} to {}x{}",
        at.st().w,
        at.st().h,
        st.w,
        st.h
    );
    DD_OK
}

unsafe extern "system" fn s_delete_attached(this: P, _flags: u32, a: P) -> HR {
    let s = surf(this);
    let found = {
        let _g = s.dd().guard();
        let st = s.st();
        match st
            .attached
            .iter()
            .position(|&(x, held)| held && (a.is_null() || x as P == a))
        {
            Some(i) => Some(st.attached.remove(i).0),
            None => None,
        }
    };
    match found {
        Some(x) => {
            s_release(x);
            DD_OK
        }
        None => DDERR_NOTFOUND,
    }
}

unsafe extern "system" fn s_add_overlay_dirty(_this: P, _r: *const RECT) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}

unsafe extern "system" fn s_blt(
    this: P,
    dr: *const RECT,
    src: P,
    sr: *const RECT,
    flags: u32,
    fx: *const BltFx,
) -> HR {
    if foreign_surf(src) {
        return DDERR_INVALIDOBJECT;
    }
    let d = surf(this);
    let mut g = d.dd().guard();
    // SAFETY: the app's DDBLTFX when given.
    let fx = unsafe { fx.as_ref() };
    let s = (!src.is_null()).then(|| surf(src));
    let ov = if flags & DDBLT_KEYSRCOVERRIDE != 0 {
        fx.map(|f| Key {
            lo: f.ck_src.lo,
            hi: f.ck_src.hi,
        })
    } else {
        None
    };
    let key = s.and_then(|s| src_key(s, flags & DDBLT_KEYSRC != 0, ov));
    if flags & DDBLT_KEYDEST != 0 {
        gap!("Blt DDBLT_KEYDEST");
    }
    if flags & DDBLT_ROP != 0 && !src.is_null() && fx.is_some_and(|f| f.rop != SRCCOPY) {
        gap!("Blt with a ROP other than SRCCOPY");
    }
    let src = if flags & (DDBLT_COLORFILL | DDBLT_DEPTHFILL) != 0 {
        None
    } else {
        s
    };
    blit(
        &mut g,
        d,
        rect_of(dr),
        src,
        rect_of(sr),
        flags,
        fx,
        key,
        false,
    )
}

unsafe extern "system" fn s_blt_batch(_this: P, _b: P, _n: u32, _f: u32) -> HR {
    DDERR_UNSUPPORTED
}

unsafe extern "system" fn s_blt_fast(
    this: P,
    x: u32,
    y: u32,
    src: P,
    sr: *const RECT,
    flags: u32,
) -> HR {
    if src.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if foreign_surf(src) {
        return DDERR_INVALIDOBJECT;
    }
    let d = surf(this);
    let s = surf(src);
    let mut g = d.dd().guard();
    // BltFast never clips: a destination with a clipper refuses it (Windows; d3d9-tables.md section
    // U).
    if clipper_live(d.st().clipper) {
        return dderr(574); // DDERR_BLTFASTCANTCLIP
    }
    let sfull = s.st().rect();
    let r = rect_of(sr).unwrap_or(sfull);
    let dr = Rect {
        l: x as i32,
        t: y as i32,
        r: x as i32 + r.w(),
        b: y as i32 + r.h(),
    };
    if flags & DDBLTFAST_DESTCOLORKEY != 0 {
        gap!("BltFast DDBLTFAST_DESTCOLORKEY");
    }
    let key = src_key(s, flags & DDBLTFAST_SRCCOLORKEY != 0, None);
    blit(&mut g, d, Some(dr), Some(s), Some(r), 0, None, key, true)
}

unsafe extern "system" fn s_enum_attached(this: P, ctx: P, cb: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let list: Vec<*mut Surf> = {
        let _g = s.dd().guard();
        s.st().attached.iter().map(|&(a, _)| a).collect()
    };
    // SAFETY: LPDDENUMSURFACESCALLBACK7 (surface, desc, context) -> HRESULT.
    let f: unsafe extern "system" fn(P, *mut Desc2, P) -> HR = unsafe { std::mem::transmute(cb) };
    for a in list {
        s_addref_if(a, 0);
        // SAFETY: live surface (we hold a reference for the callback, which owns it).
        let mut d = unsafe { (*a).st().desc };
        // SAFETY: app callback.
        if unsafe { f(a as P, &mut d, ctx) } == 0 {
            break;
        }
    }
    DD_OK
}

unsafe extern "system" fn s_enum_overlay_z(_this: P, _f: u32, _ctx: P, _cb: P) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}

unsafe extern "system" fn s_flip(this: P, target: P, flags: u32) -> HR {
    let _ = flags;
    if foreign_surf(target) {
        return DDERR_INVALIDOBJECT;
    }
    let s = surf(this);
    let mut g = s.dd().guard();
    let st = s.st();
    if st.desc.caps.caps & rules::DDSCAPS_FLIP == 0
        || st.desc.caps.caps & rules::DDSCAPS_FRONTBUFFER == 0
        || st.chain.len() < 2
    {
        return DDERR_NOTFLIPPABLE;
    }
    if st.kind == Kind::Primary && g.coop & rules::DDSCL_EXCLUSIVE == 0 {
        return dderr(225); // DDERR_NOEXCLUSIVEMODE
    }
    let chain = st.chain.clone();
    // the surface whose contents become the front's: the given back buffer of this chain, or
    // the first back buffer
    let back = if target.is_null() {
        chain[1]
    } else {
        let t = target as *mut Surf;
        if std::ptr::eq(t, s.ptr()) || !chain.contains(&t) {
            return DDERR_NOTFLIPPABLE;
        }
        t
    };
    // SAFETY: live chain members (the chain lives while its root does).
    let busy = chain
        .iter()
        .any(|&c| unsafe { (*c).st().locked || (*c).st().dc.is_some() });
    if busy {
        return DDERR_SURFACEBUSY;
    }
    g.end_blits();
    let mut hr = DD_OK;
    // the order whose contents rotate: front <- first back <- ... <- last back <- front
    // (with a target: only the front and the target swap). A primary's front has no storage
    // of its own (it is the window): the shown back buffer is presented, then the back
    // buffers rotate among themselves.
    let ring: Vec<*mut Surf> = if st.kind == Kind::Primary {
        // SAFETY: as above.
        let b = unsafe { &*back };
        let win = g.target_window(st.clipper);
        let r = b.st().rect();
        hr = to_window(&mut g, win, None, Some((b, r, None)), None, (false, false));
        g.end_blits();
        if target.is_null() {
            chain[1..].to_vec()
        } else {
            Vec::new()
        }
    } else if target.is_null() {
        chain.clone()
    } else {
        vec![s.ptr(), back]
    };
    for w in ring.windows(2) {
        // SAFETY: distinct live chain members, under the lock.
        unsafe { swap_storage((*w[0]).st(), (*w[1]).st()) };
    }
    if ring.len() >= 2 {
        // the D3D7 device may render into a member whose storage moved: rebind its target,
        // and rebind textures on the next draw
        if !g.dev7.is_null() {
            // SAFETY: the device and its render target are live while registered.
            unsafe {
                let d7 = &*g.dev7;
                if let Some(dev) = g.dev.clone() {
                    let _ = dev.SetRenderTarget(0, (*d7.rt).target_surface().as_ref());
                    let _ = dev.SetDepthStencilSurface((*d7.rt).attached_depth().as_ref());
                }
                d7.ds().bound = [0; 8];
            }
        }
        g.blit.rt_set = 0;
    }
    hr
}

/// Exchange the pixel storage (CPU copy, GPU resources, validity) of two surfaces of one flip
/// chain: a Flip moves contents, the surface objects stay where the app holds them.
fn swap_storage(a: &mut SurfState, b: &mut SurfState) {
    std::mem::swap(&mut a.cpu, &mut b.cpu);
    std::mem::swap(&mut a.cpu_ok, &mut b.cpu_ok);
    std::mem::swap(&mut a.gpu_ok, &mut b.gpu_ok);
    std::mem::swap(&mut a.part, &mut b.part);
    std::mem::swap(&mut a.tex, &mut b.tex);
    std::mem::swap(&mut a.tex_key, &mut b.tex_key);
    std::mem::swap(&mut a.tex_pal, &mut b.tex_pal);
    std::mem::swap(&mut a.surf9, &mut b.surf9);
    std::mem::swap(&mut a.staging, &mut b.staging);
    std::mem::swap(&mut a.kcopy, &mut b.kcopy);
    for x in [a, b] {
        x.serial = x.serial.wrapping_add(1);
        x.uniq = x.uniq.wrapping_add(1);
    }
}

unsafe extern "system" fn s_get_attached(this: P, caps: *const Caps2, out: *mut P) -> HR {
    if caps.is_null() || out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: the app's DDSCAPS2.
    let want = unsafe { *caps };
    for &(a, _) in &s.st().attached {
        // SAFETY: live attached surface.
        let c = unsafe { (*a).st().desc.caps };
        if c.caps & want.caps == want.caps && c.caps2 & want.caps2 == want.caps2 {
            s_addref_if(a, 0);
            // SAFETY: out checked.
            unsafe { *out = a as P };
            return DD_OK;
        }
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    DDERR_NOTFOUND
}

unsafe extern "system" fn s_get_blt_status(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s_get_flip_status(_this: P, _f: u32) -> HR {
    DD_OK
}

unsafe extern "system" fn s_get_caps(this: P, caps: *mut Caps2) -> HR {
    if caps.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: out checked.
    unsafe { *caps = s.st().desc.caps };
    DD_OK
}

unsafe extern "system" fn s_get_clipper(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    let c = s.st().clipper;
    // SAFETY: out checked.
    unsafe { *out = c as P };
    if c.is_null() {
        return DDERR_NOCLIPPERATTACHED;
    }
    clipper_addref(c);
    DD_OK
}

unsafe extern "system" fn s_set_clipper(this: P, c: P) -> HR {
    let s = surf(this);
    let g = s.dd().guard();
    let st = s.st();
    if c as *mut Clipper == st.clipper {
        return DD_OK;
    }
    // Only registered clippers: one of another DirectDraw (CoCreateInstance(
    // CLSID_DirectDrawClipper) is Wine's) or a freed one never gets cast to ours.
    // (reference and holder entry taken atomically against a racing final release)
    if !c.is_null() && !clipper_attach(c as *mut Clipper, s.ptr()) {
        gap!("SetClipper with a clipper that is not vmmate's");
        return DDERR_INVALIDOBJECT;
    }
    let old = std::mem::replace(&mut st.clipper, c as *mut Clipper);
    clipper_unlist(old, s.ptr());
    drop(g);
    // outside the lock: a last release detaches the clipper from other surfaces under it
    if !old.is_null() {
        clipper_release(old);
    }
    DD_OK
}

unsafe extern "system" fn s_get_color_key(this: P, flags: u32, out: *mut CKey) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    let st = s.st();
    let k = match flags {
        DDCKEY_SRCBLT => st.ck_src,
        DDCKEY_DESTBLT => st.ck_dst,
        0x4 | 0x10 => return DDERR_NOCOLORKEY,
        _ => return DDERR_INVALIDPARAMS,
    };
    match k {
        Some(k) => {
            // SAFETY: out checked.
            unsafe { *out = CKey { lo: k.lo, hi: k.hi } };
            DD_OK
        }
        None => DDERR_NOCOLORKEY,
    }
}

/// IDirectDrawSurface7 only: mip sublevels, cube face levels included, refuse their own colour key;
/// the older interfaces accept it (Windows; d3d9-tables.md section U).
unsafe extern "system" fn s7_set_color_key(this: P, flags: u32, key: *const CKey) -> HR {
    if sublevel(this) {
        return dderr(603); // DDERR_NOTONMIPMAPSUBLEVEL
    }
    // SAFETY: same contract.
    unsafe { s_set_color_key(this, flags, key) }
}
fn sublevel(this: P) -> bool {
    let s = surf(this);
    let _g = s.dd().guard();
    s.st().desc.caps.caps2 & rules::DDSCAPS2_MIPMAPSUBLEVEL != 0
}
unsafe extern "system" fn s7_set_palette(this: P, p: P) -> HR {
    if sublevel(this) {
        return dderr(603); // DDERR_NOTONMIPMAPSUBLEVEL
    }
    // SAFETY: same contract.
    unsafe { s_set_palette(this, p) }
}
unsafe extern "system" fn s_set_color_key(this: P, flags: u32, key: *const CKey) -> HR {
    let s = surf(this);
    let _g = s.dd().guard();
    let st = s.st();
    if flags & DDCKEY_COLORSPACE != 0 {
        return DDERR_UNSUPPORTED;
    }
    // SAFETY: the app's DDCOLORKEY when given.
    let k = unsafe { key.as_ref() }.map(|k| Key {
        lo: k.lo,
        hi: k.hi.max(k.lo),
    });
    let k = k.map(|k| {
        if k.hi < k.lo {
            Key { lo: k.lo, hi: k.lo }
        } else {
            k
        }
    });
    match flags & !DDCKEY_COLORSPACE {
        DDCKEY_SRCBLT => {
            st.ck_src = k;
            if let Some(k) = k {
                st.desc.flags |= rules::DDSD_CKSRCBLT;
                st.desc.ck_src_blt = CKey { lo: k.lo, hi: k.hi };
            } else {
                st.desc.flags &= !rules::DDSD_CKSRCBLT;
            }
            // the GPU copy bakes the key: re-upload (all levels of the root)
            // SAFETY: root of a live complex surface.
            let root = unsafe { &*st.root };
            for &c in &root.st().chain {
                // SAFETY: live chain members.
                unsafe {
                    (*c).st().gpu_ok = false;
                    (*c).st().part = None;
                }
            }
            st.gpu_ok = st.kind == Kind::Target && st.gpu_ok;
        }
        DDCKEY_DESTBLT => {
            st.ck_dst = k;
            if k.is_some() {
                st.desc.flags |= rules::DDSD_CKDESTBLT;
            } else {
                st.desc.flags &= !rules::DDSD_CKDESTBLT;
            }
        }
        0x4 | 0x10 => return DDERR_NOTAOVERLAYSURFACE,
        _ => return DDERR_INVALIDPARAMS,
    }
    DD_OK
}

/// BITMAPINFO with room for masks or a 256-entry colour table.
#[repr(C)]
struct BmInfo {
    h: BITMAPINFOHEADER,
    colors: [u32; 256],
}

unsafe extern "system" fn s_get_dc(this: P, out: *mut HDC) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let mut g = s.dd().guard();
    let st = s.st();
    if st.dc.is_some() {
        return dderr(620); // DDERR_DCALREADYCREATED
    }
    dbgd!(60, "getdc {}x{} {:?} {:?}", st.w, st.h, st.fmt, st.kind);
    // GetDC of a locked surface works; Lock while a DC is out does not (Windows; d3d9-tables.md
    // section U).
    if st.fmt.is_dxt() || st.fmt.is_depth() || st.fmt == Fmt::L8 {
        return DDERR_CANTCREATEDC;
    }
    if st.kind == Kind::Primary {
        st.alloc_cpu();
        st.cpu_ok = true;
    } else if !ensure_cpu(&mut g, s) {
        return DDERR_GENERIC;
    }
    let bpp = st.fmt.bytes() * 8;
    let mut bi = BmInfo {
        h: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: (st.pitch / st.fmt.bytes()) as i32,
            biHeight: -(st.h as i32),
            biPlanes: 1,
            biBitCount: bpp as u16,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        colors: [0; 256],
    };
    if bpp == 16 {
        let pf = st.fmt.pixel_format();
        bi.h.biCompression = BI_BITFIELDS.0;
        bi.colors[0] = pf.m1;
        bi.colors[1] = pf.m2;
        bi.colors[2] = pf.m3;
    } else if st.fmt == Fmt::P8 {
        let pal = st.palette();
        for (i, e) in pal.iter().enumerate() {
            // PALETTEENTRY (r, g, b) -> RGBQUAD (b, g, r)
            bi.colors[i] = (e & 0xff) << 16 | (e & 0xff00) | (e >> 16) & 0xff;
        }
        bi.h.biClrUsed = 256;
    }
    let mut bits: P = null_mut();
    // SAFETY: GDI object creation with a valid header; the DIB holds pitch * h bytes.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return DDERR_CANTCREATEDC;
        }
        let Ok(bmp) = CreateDIBSection(
            Some(dc),
            &bi as *const BmInfo as *const windows::Win32::Graphics::Gdi::BITMAPINFO,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        ) else {
            let _ = DeleteDC(dc);
            return DDERR_CANTCREATEDC;
        };
        let stride = dib_stride(bi.h.biWidth as u32, bpp);
        copy_rows(
            st.cpu.as_ptr(),
            st.pitch as usize,
            bits as *mut u8,
            stride,
            st.h as usize,
            st.cpu.len(),
        );
        let old = SelectObject(dc, bmp.into());
        *out = dc;
        st.dc = Some(DcState { dc, bmp, old, bits });
    }
    DD_OK
}

/// Row stride of a DIB section `w` pixels wide at `bpp` bits (DWORD-aligned).
fn dib_stride(w: u32, bpp: u32) -> usize {
    (w as usize * bpp as usize).div_ceil(32) * 4
}

/// Copy `h` rows from a `sp`-pitched buffer of `slen` bytes into a DIB of stride `dp` (each row
/// the shorter of the two pitches; never past either buffer: review finding 2).
///
/// # Safety
/// `dst` holds `dp` x `h` bytes, `src` holds `slen` bytes.
unsafe fn copy_rows(src: *const u8, sp: usize, dst: *mut u8, dp: usize, h: usize, slen: usize) {
    let n = sp.min(dp);
    for y in 0..h {
        let o = y * sp;
        if o + n > slen {
            break;
        }
        // SAFETY: bounds checked against both buffers.
        unsafe { std::ptr::copy_nonoverlapping(src.add(o), dst.add(y * dp), n) };
    }
}

/// The reverse of `copy_rows`: a DIB of stride `sp` back into a `dp`-pitched buffer of `dlen`.
///
/// # Safety
/// `src` holds `sp` x `h` bytes, `dst` holds `dlen` bytes.
unsafe fn copy_rows_back(
    src: *const u8,
    sp: usize,
    dst: *mut u8,
    dp: usize,
    h: usize,
    dlen: usize,
) {
    let n = sp.min(dp);
    for y in 0..h {
        let o = y * dp;
        if o + n > dlen {
            break;
        }
        // SAFETY: bounds checked against both buffers.
        unsafe { std::ptr::copy_nonoverlapping(src.add(y * sp), dst.add(o), n) };
    }
}

unsafe extern "system" fn s_release_dc(this: P, dc: HDC) -> HR {
    let s = surf(this);
    let mut g = s.dd().guard();
    let st = s.st();
    match st.dc.take() {
        Some(d) if d.dc == dc => {
            let stride = dib_stride(st.pitch / st.fmt.bytes(), st.fmt.bytes() * 8);
            // SAFETY: the DIB holds `stride` x h bytes (s_get_dc), `cpu` pitch x rows.
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::GdiFlush();
                copy_rows_back(
                    d.bits as *const u8,
                    stride,
                    st.cpu.as_mut_ptr(),
                    st.pitch as usize,
                    st.h as usize,
                    st.cpu.len(),
                );
            }
            free_dc(d);
            st.touched_cpu();
            st.sync_out();
            if st.kind == Kind::Primary {
                let win = g.target_window(st.clipper);
                let r = st.rect();
                return to_window(
                    &mut g,
                    win,
                    Some(r),
                    Some((s, r, None)),
                    None,
                    (false, false),
                );
            }
            DD_OK
        }
        Some(d) => {
            st.dc = Some(d);
            DDERR_NODC
        }
        None => DDERR_NODC,
    }
}

unsafe extern "system" fn s_get_overlay_pos(_this: P, _x: *mut i32, _y: *mut i32) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s_set_overlay_pos(_this: P, _x: i32, _y: i32) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s_update_overlay(
    _this: P,
    _a: *const RECT,
    _d: P,
    _b: *const RECT,
    _f: u32,
    _fx: P,
) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s_update_overlay_display(_this: P, _f: u32) -> HR {
    DDERR_UNSUPPORTED
}
unsafe extern "system" fn s_update_overlay_z(_this: P, _f: u32, _r: P) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}

unsafe extern "system" fn s_get_palette(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    let p = s.st().palette;
    // SAFETY: out checked.
    unsafe { *out = p as P };
    if p.is_null() {
        return DDERR_NOPALETTEATTACHED;
    }
    pal_addref(p);
    DD_OK
}

unsafe extern "system" fn s_set_palette(this: P, p: P) -> HR {
    let s = surf(this);
    let g = s.dd().guard();
    let st = s.st();
    if st.fmt != Fmt::P8 {
        return dderr(589); // DDERR_NOTPALETTIZED
    }
    // SAFETY: a COM pointer starts with its vtable pointer.
    if !p.is_null() && !std::ptr::eq(unsafe { *(p as *const *const Vt<7>) }, &PAL_VT) {
        return DDERR_INVALIDOBJECT;
    }
    if !p.is_null() {
        pal_addref(p as *mut Pal);
        pal_user(p as *mut Pal, s.ptr(), true);
    }
    let old = std::mem::replace(&mut st.palette, p as *mut Pal);
    if !old.is_null() {
        pal_user(old, s.ptr(), false);
    }
    st.gpu_ok = false;
    st.part = None;
    drop(g);
    // outside the lock: a last release detaches the palette from other surfaces under it
    if !old.is_null() {
        pal_release(old);
    }
    DD_OK
}

unsafe extern "system" fn s_get_pixel_format(this: P, pf: *mut PixelFormat) -> HR {
    if pf.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: out checked.
    unsafe { *pf = s.st().desc.pf };
    DD_OK
}

unsafe extern "system" fn s_get_desc(this: P, d: *mut Desc2) -> HR {
    // SAFETY: the app's DDSURFACEDESC2 when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc2>() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: checked above.
    unsafe { *d = s.st().desc };
    DD_OK
}

unsafe extern "system" fn s_initialize(_this: P, _dd: P, _d: P) -> HR {
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn s_is_lost(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn s_restore(_this: P) -> HR {
    DD_OK
}

unsafe extern "system" fn s_lock(
    this: P,
    r: *const RECT,
    d: *mut Desc2,
    flags: u32,
    _ev: HANDLE,
) -> HR {
    // SAFETY: the app's DDSURFACEDESC2 when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc2>() {
        return DDERR_INVALIDPARAMS;
    }
    // a failed Lock leaves no pointer behind (Windows; d3d9-tables.md section U).
    // SAFETY: checked above.
    unsafe { (*d).surface = null_mut() };
    let s = surf(this);
    let mut g = s.dd().guard();
    let st = s.st();
    if st.locked || st.dc.is_some() {
        return DDERR_SURFACEBUSY;
    }
    let rc = rect_of(r);
    // empty rectangles inside the surface lock fine; inverted or outside ones do not
    if let Some(rc) = rc
        && !rc.inside(st.w, st.h)
    {
        return DDERR_INVALIDPARAMS;
    }
    match st.kind {
        Kind::Primary | Kind::Depth => {
            st.alloc_cpu();
            st.cpu_ok = true;
        }
        Kind::Target if flags & 0x20 != 0 => {
            // DDLOCK_WRITEONLY: no readback
            st.alloc_cpu();
            st.cpu_ok = true;
        }
        _ => {
            if !ensure_cpu(&mut g, s) {
                return DDERR_CANTLOCKSURFACE;
            }
        }
    }
    let off = match rc {
        Some(rc) if st.fmt.is_dxt() => {
            (rc.t as u32 / 4 * st.pitch + rc.l as u32 / 4 * st.fmt.bytes()) as usize
        }
        Some(rc) => (rc.t as u32 * st.pitch + rc.l as u32 * st.fmt.bytes()) as usize,
        None => 0,
    };
    let mut out = st.desc;
    out.flags |= rules::DDSD_LPSURFACE;
    // SAFETY: inside the buffer (rect validated).
    out.surface = if st.ext != 0 {
        (st.ext + off) as P
    } else {
        // SAFETY: inside the buffer (rect validated).
        (unsafe { st.cpu.as_mut_ptr().add(off) }) as P
    };
    // SAFETY: checked above.
    unsafe { *d = out };
    st.locked = true;
    st.lock_flags = flags;
    if st.kind == Kind::Plain {
        dbgd!(
            40,
            "lock {}x{} {:?} {:?} rect {:?} flags {flags:#x}",
            st.w,
            st.h,
            st.fmt,
            st.kind,
            rc
        );
    } else {
        dbgd!(
            100,
            "lock {}x{} {:?} {:?} rect {:?} flags {flags:#x}",
            st.w,
            st.h,
            st.fmt,
            st.kind,
            rc
        );
    }
    DD_OK
}

unsafe extern "system" fn s_unlock(this: P, _r: *const RECT) -> HR {
    let s = surf(this);
    let mut g = s.dd().guard();
    let st = s.st();
    if !st.locked {
        return DDERR_NOTLOCKED;
    }
    st.locked = false;
    dbgd!(
        80,
        "unlock {}x{} {:?} nonzero bytes {}",
        st.w,
        st.h,
        st.fmt,
        st.cpu.iter().filter(|&&b| b != 0).count()
    );
    if st.lock_flags & DDLOCK_READONLY != 0 {
        return DD_OK;
    }
    st.touched_cpu();
    st.sync_in();
    if st.kind == Kind::Primary {
        let win = g.target_window(st.clipper);
        let r = st.rect();
        return to_window(
            &mut g,
            win,
            Some(r),
            Some((s, r, None)),
            None,
            (false, false),
        );
    }
    DD_OK
}

unsafe extern "system" fn s_get_dd(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    dd_addref_if(s.dd, 0);
    // SAFETY: out checked.
    unsafe { *out = s.dd as P };
    DD_OK
}
unsafe extern "system" fn s_page_lock(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s_page_unlock(_this: P, _f: u32) -> HR {
    DD_OK
}
/// SetSurfaceDesc: point a system-memory surface at app memory, optionally with a new size, pitch
/// and pixel format, by Windows' rules and their priority (Windows; d3d9-tables.md section U).
unsafe extern "system" fn s_set_desc(this: P, d: *const Desc2, f: u32) -> HR {
    // SAFETY: the app's DDSURFACEDESC2 when non-null.
    if d.is_null() || f != 0 || unsafe { (*d).size } as usize != size_of::<Desc2>() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: checked above.
    let d = unsafe { *d };
    let s = surf(this);
    let _g = s.dd().guard();
    let st = s.st();
    let caps = st.desc.caps;
    // only system memory surfaces, never managed, primary or flipping ones (first: Windows
    // answers this before any check of the descriptor)
    if st.kind != Kind::Plain
        || caps.caps & rules::DDSCAPS_SYSTEMMEMORY == 0
        || caps.caps & (rules::DDSCAPS_PRIMARYSURFACE | rules::DDSCAPS_FLIP) != 0
        || caps.caps2 & (rules::DDSCAPS2_TEXTUREMANAGE | rules::DDSCAPS2_D3DTEXTUREMANAGE) != 0
    {
        return DDERR_INVALIDSURFACETYPE;
    }
    let allowed = rules::DDSD_LPSURFACE
        | rules::DDSD_WIDTH
        | rules::DDSD_HEIGHT
        | rules::DDSD_PITCH
        | rules::DDSD_PIXELFORMAT
        | rules::DDSD_CAPS;
    if d.flags & !allowed != 0 || d.flags & rules::DDSD_LPSURFACE == 0 || d.surface.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // DDSD_CAPS is accepted only with dwCaps 0 (and ignored)
    if d.flags & rules::DDSD_CAPS != 0 && d.caps.caps != 0 {
        return DDERR_INVALIDCAPS;
    }
    let size = d.flags & (rules::DDSD_WIDTH | rules::DDSD_PITCH);
    if size != 0 && size != rules::DDSD_WIDTH | rules::DDSD_PITCH {
        return DDERR_INVALIDPARAMS;
    }
    let (mut w, mut h, mut pitch, mut fmt) = (st.w, st.h, st.pitch, st.fmt);
    if d.flags & rules::DDSD_HEIGHT != 0 {
        if d.height == 0 || d.height > MAX_SURFACE_DIM {
            return DDERR_INVALIDPARAMS;
        }
        h = d.height;
    }
    if size != 0 {
        if d.width == 0 || d.width > MAX_SURFACE_DIM || d.pitch <= 0 || d.pitch % 4 != 0 {
            return DDERR_INVALIDPARAMS;
        }
        w = d.width;
        pitch = d.pitch as u32;
    }
    if d.flags & rules::DDSD_PIXELFORMAT != 0 {
        match rules::fmt_of(&d.pf) {
            Some(x) if !x.is_dxt() && !x.is_depth() => fmt = x,
            _ => return DDERR_INVALIDPIXELFORMAT,
        }
    }
    // Windows does not check the pitch against the width; this layer reads whole rows, so the
    // memory passes CreateSurface's client-memory rules (pitch covers a row, fits, not DXTn,
    // including a block-format surface given new memory without DDSD_PIXELFORMAT)
    if !rules::client_ok(w, h, pitch as i64, fmt) {
        return DDERR_INVALIDPARAMS;
    }
    // a mip level keeps its size and format (its storage is part of the root's texture)
    let mip = !st.chain.is_empty() || !std::ptr::eq(st.root, s.ptr());
    if mip && (w != st.w || h != st.h || fmt != st.fmt) {
        return DDERR_INVALIDPARAMS;
    }
    if st.locked || st.dc.is_some() {
        return DDERR_SURFACEBUSY;
    }
    st.w = w;
    st.h = h;
    st.pitch = pitch;
    st.fmt = fmt;
    st.desc.width = w;
    st.desc.height = h;
    st.desc.pitch = pitch as i32;
    st.desc.pf = fmt.pixel_format();
    st.desc.flags &= !rules::DDSD_LPSURFACE;
    st.desc.surface = null_mut();
    st.ext = d.surface as usize;
    if !mip {
        st.tex = None;
        st.tex_key = None;
        st.kcopy = None;
        st.staging = None;
    }
    st.alloc_cpu();
    st.sync_in();
    st.touched_cpu();
    DD_OK
}
const DDERR_INVALIDSURFACETYPE: HR = dderr(592);

const DDSPD_IUNKNOWNPOINTER: u32 = 1;

unsafe extern "system" fn s_set_private(
    this: P,
    tag: *const GUID,
    data: *const c_void,
    size: u32,
    flags: u32,
) -> HR {
    // Windows refuses NULL data whatever the size (Windows; d3d9-tables.md section U).
    if tag.is_null() || data.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let iu = flags & DDSPD_IUNKNOWNPOINTER != 0;
    if iu && size as usize != size_of::<P>() {
        return DDERR_INVALIDPARAMS;
    }
    // The IUnknown may be this surface or its DirectDraw, whose AddRef/Release take the DirectDraw
    // lock: both run outside it (not reentrant) (Windows; d3d9-tables.md section U).
    if iu {
        unknown_addref(data as P);
    }
    let s = surf(this);
    let mut old_iu = None;
    let g = s.dd().guard();
    let st = s.st();
    // SAFETY: the app's tag and data (`size` bytes).
    let (tag, bytes) = unsafe {
        let b = if iu {
            (data as usize).to_ne_bytes().to_vec()
        } else {
            std::slice::from_raw_parts(data as *const u8, size as usize).to_vec()
        };
        (*tag, b)
    };
    if let Some(i) = st.private.iter().position(|(g, _, _)| *g == tag) {
        let (_, old, oiu) = st.private.remove(i);
        if oiu {
            old_iu = Some(usize::from_ne_bytes(
                old[..size_of::<usize>()].try_into().unwrap_or_default(),
            ));
        }
    }
    st.private.push((tag, bytes, iu));
    drop(g);
    if let Some(o) = old_iu {
        unknown_release(o as P);
    }
    DD_OK
}

unsafe extern "system" fn s_get_private(
    this: P,
    tag: *const GUID,
    data: *mut c_void,
    size: *mut u32,
) -> HR {
    if tag.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: the app's pointers. Windows' order: an unknown tag is NOTFOUND even with NULL
    // pointers; a NULL size is INVALIDPARAMS; a short size is MOREDATA with the needed size; NULL
    // data with a big enough size is INVALIDPARAMS (Windows; d3d9-tables.md section U).
    unsafe {
        let Some((_, d, _)) = s.st().private.iter().find(|(g, _, _)| *g == *tag) else {
            return DDERR_NOTFOUND;
        };
        if size.is_null() {
            return DDERR_INVALIDPARAMS;
        }
        if (*size as usize) >= d.len() && data.is_null() {
            return DDERR_INVALIDPARAMS;
        }
        if data.is_null() || (*size as usize) < d.len() {
            *size = d.len() as u32;
            return dderr(1110); // DDERR_MOREDATA
        }
        std::ptr::copy_nonoverlapping(d.as_ptr(), data as *mut u8, d.len());
        *size = d.len() as u32;
    }
    DD_OK
}

unsafe extern "system" fn s_free_private(this: P, tag: *const GUID) -> HR {
    if tag.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let g = s.dd().guard();
    let st = s.st();
    // SAFETY: the app's tag.
    let tag = unsafe { *tag };
    match st.private.iter().position(|(g, _, _)| *g == tag) {
        Some(i) => {
            let (_, d, iu) = st.private.remove(i);
            drop(g);
            // Outside the lock: the IUnknown may be this surface or its DirectDraw.
            if iu {
                unknown_release(usize::from_ne_bytes(
                    d[..size_of::<usize>()].try_into().unwrap_or_default(),
                ) as P);
            }
            DD_OK
        }
        None => DDERR_NOTFOUND,
    }
}

unsafe extern "system" fn s_get_uniq(this: P, v: *mut u32) -> HR {
    if v.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: out checked.
    unsafe { *v = s.st().uniq };
    DD_OK
}
unsafe extern "system" fn s_change_uniq(this: P) -> HR {
    let s = surf(this);
    let _g = s.dd().guard();
    let st = s.st();
    st.uniq = st.uniq.wrapping_add(1);
    DD_OK
}
/// Priorities belong to managed textures: other textures answer INVALIDPARAMS, other surfaces
/// INVALIDOBJECT, and the out value stays untouched (Windows; d3d9-tables.md section U).
fn priority_check(s: &Surf) -> HR {
    let c = s.st().desc.caps;
    if c.caps & rules::DDSCAPS_TEXTURE == 0 {
        DDERR_INVALIDOBJECT
    } else if c.caps2 & (rules::DDSCAPS2_TEXTUREMANAGE | rules::DDSCAPS2_D3DTEXTUREMANAGE) == 0
        // only the root of a mip chain or cube map (Windows; d3d9-tables.md section U).
        || !std::ptr::eq(s.st().root, s.ptr())
    {
        DDERR_INVALIDPARAMS
    } else {
        DD_OK
    }
}
unsafe extern "system" fn s_set_priority(this: P, v: u32) -> HR {
    let s = surf(this);
    let _g = s.dd().guard();
    let hr = priority_check(s);
    if hr >= 0 {
        s.st().priority = v;
    }
    hr
}
unsafe extern "system" fn s_get_priority(this: P, v: *mut u32) -> HR {
    if v.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    let hr = priority_check(s);
    if hr >= 0 {
        // SAFETY: out checked.
        unsafe { *v = s.st().priority };
    }
    hr
}
unsafe extern "system" fn s_set_lod(this: P, v: u32) -> HR {
    let s = surf(this);
    let _g = s.dd().guard();
    s.st().lod = v;
    DD_OK
}
unsafe extern "system" fn s_get_lod(this: P, v: *mut u32) -> HR {
    if v.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(this);
    let _g = s.dd().guard();
    // SAFETY: out checked.
    unsafe { *v = s.st().lod };
    DD_OK
}

// ------------------------------------------------------------------ IDirectDrawGammaControl

static GAMMA_VT: Vt<5> = vt![g_qi, g_addref, g_release, g_get_ramp, g_set_ramp];

fn gamma_surf(this: P) -> P {
    (this as usize - size_of::<usize>()) as P
}
unsafe extern "system" fn g_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    // SAFETY: forwards to the surface's QI.
    unsafe { s_qi(gamma_surf(this), riid, out) }
}
unsafe extern "system" fn g_addref(this: P) -> u32 {
    s_addref_if(gamma_surf(this) as *const Surf, 1)
}
unsafe extern "system" fn g_release(this: P) -> u32 {
    s_release_if(gamma_surf(this) as *mut Surf, 1)
}
unsafe extern "system" fn g_get_ramp(this: P, _f: u32, ramp: *mut [u16; 768]) -> HR {
    if ramp.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(gamma_surf(this));
    let g = s.dd().guard();
    let r = g.gamma.as_deref().copied().unwrap_or_else(|| {
        let mut r = [0u16; 768];
        for (i, v) in r.iter_mut().enumerate() {
            *v = ((i % 256) * 257) as u16;
        }
        r
    });
    // SAFETY: out checked.
    unsafe { *ramp = r };
    DD_OK
}
unsafe extern "system" fn g_set_ramp(this: P, _f: u32, ramp: *const [u16; 768]) -> HR {
    if ramp.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let s = surf(gamma_surf(this));
    let mut g = s.dd().guard();
    // SAFETY: the app's DDGAMMARAMP.
    let r = unsafe { *ramp };
    g.gamma = Some(Box::new(r));
    if let Some(dev) = g.dev.clone() {
        // SAFETY: D3DGAMMARAMP has DDGAMMARAMP's layout (3 x 256 WORDs).
        unsafe { dev.SetGammaRamp(0, 0, ramp as *const D3DGAMMARAMP) };
    }
    DD_OK
}

// ------------------------------------------------------------------ surface creation

fn new_surface(dd: *const DDraw, desc: Desc2, fmt: Fmt, kind: Kind, level: u32) -> *mut Surf {
    let pitch = rules::pitch(fmt, desc.width);
    let mut d = desc;
    d.flags |= rules::DDSD_CAPS | rules::DDSD_WIDTH | rules::DDSD_HEIGHT | rules::DDSD_PIXELFORMAT;
    if fmt.is_dxt() {
        d.flags = (d.flags & !rules::DDSD_PITCH) | rules::DDSD_LINEARSIZE;
        d.pitch = (pitch * rules::rows(fmt, desc.height)) as i32;
    } else {
        d.flags = (d.flags & !rules::DDSD_LINEARSIZE) | rules::DDSD_PITCH;
        d.pitch = pitch as i32;
    }
    d.pf = fmt.pixel_format();
    d.surface = null_mut();
    d.flags &= !rules::DDSD_LPSURFACE;
    // a complex surface's children live on their root's reference to the DirectDraw object
    // (created through IDirectDraw7 here: a visible IDirectDraw7 reference, moved by the
    // older interfaces' CreateSurface)
    if level == 0 {
        dd_addref_if(dd, 0);
    }
    let ck_src = (desc.flags & rules::DDSD_CKSRCBLT != 0).then_some(Key {
        lo: desc.ck_src_blt.lo,
        hi: desc.ck_src_blt.hi.max(desc.ck_src_blt.lo),
    });
    let ck_dst = (desc.flags & rules::DDSD_CKDESTBLT != 0).then_some(Key {
        lo: desc.ck_dest_blt.lo,
        hi: desc.ck_dest_blt.hi,
    });
    let p = Box::into_raw(Box::new(Surf {
        vt: &SURF7_VT,
        vt_gamma: &GAMMA_VT,
        vt1: &SURF1_VT,
        vt2: &SURF2_VT,
        vt3: &SURF3_VT,
        vt4: &SURF4_VT,
        // complex children start with the root's implicit reference (Windows: Release of a
        // back buffer the app got once from GetAttachedSurface returns 1)
        refs: AtomicU32::new(1),
        ic: [
            AtomicU32::new(1),
            AtomicU32::new(0),
            AtomicU32::new(0),
            AtomicU32::new(0),
            AtomicU32::new(0),
            AtomicU32::new(0),
        ],
        dd_view: AtomicUsize::new(if level == 0 { 0 } else { NO_VIEW }),
        dd,
        s: UnsafeCell::new(SurfState {
            desc: d,
            fmt,
            w: desc.width,
            h: desc.height,
            pitch,
            kind,
            cpu: Vec::new(),
            cpu_ok: false,
            gpu_ok: false,
            part: None,
            serial: 0,
            tex: None,
            cube: None,
            tex_key: None,
            tex_pal: 0,
            surf9: None,
            staging: None,
            kcopy: None,
            root: null_mut(),
            chain: Vec::new(),
            attached: Vec::new(),
            ck_src,
            ck_dst,
            clipper: null_mut(),
            palette: null_mut(),
            locked: false,
            lock_flags: 0,
            dc: None,
            private: Vec::new(),
            uniq: 1,
            priority: 0,
            lod: 0,
            freed: false,
            ext: 0,
            vram: 0,
        }),
    }));
    // SAFETY: just allocated.
    unsafe { (*p).st().root = p };
    p
}

/// Give a new surface its storage (under the lock).
fn alloc_storage(g: &mut DdState, s: &Surf) -> HR {
    let st = s.st();
    match st.kind {
        Kind::Plain | Kind::Primary => {
            if st.kind == Kind::Plain {
                st.alloc_cpu();
            }
            st.cpu_ok = true;
            DD_OK
        }
        Kind::Target => {
            let Some(dev) = g.device() else {
                return DDERR_GENERIC;
            };
            let Some(f9) = st.fmt.d3d9() else {
                return DDERR_INVALIDPIXELFORMAT;
            };
            let mut t = None;
            // SAFETY: device calls.
            unsafe {
                if dev
                    .CreateTexture(
                        st.w,
                        st.h,
                        1,
                        D3DUSAGE_RENDERTARGET as u32,
                        D3DFORMAT(f9),
                        D3DPOOL_DEFAULT,
                        &mut t,
                        null_mut(),
                    )
                    .is_err()
                {
                    log_line(&format!(
                        "ddraw: render target {}x{} fmt {f9} failed",
                        st.w, st.h
                    ));
                    return DDERR_OUTOFMEMORY;
                }
                let Some(t) = t else { return DDERR_OUTOFMEMORY };
                let s9 = t.GetSurfaceLevel(0).ok();
                if let Some(s9) = &s9 {
                    let _ = dev.ColorFill(s9, null(), 0);
                }
                st.tex = Some(t);
                st.surf9 = s9;
            }
            st.alloc_cpu();
            st.cpu_ok = true;
            st.gpu_ok = true;
            DD_OK
        }
        Kind::Depth => {
            let Some(dev) = g.device() else {
                return DDERR_GENERIC;
            };
            let f9 = st.fmt.d3d9().unwrap_or(80);
            let mut z = None;
            // SAFETY: device call.
            unsafe {
                if dev
                    .CreateDepthStencilSurface(
                        st.w,
                        st.h,
                        D3DFORMAT(f9),
                        D3DMULTISAMPLE_NONE,
                        0,
                        false,
                        &mut z,
                        null_mut(),
                    )
                    .is_err()
                {
                    return DDERR_OUTOFMEMORY;
                }
            }
            st.surf9 = z;
            st.alloc_cpu();
            st.cpu_ok = true;
            DD_OK
        }
    }
}

/// The faces `faces` names other than the root (the first of them, level 0, storage already
/// allocated), and every face's mip levels, of cube map `root`: a cube map holds exactly the
/// faces its creation named (docs/specs/d3d9-tables.md CU-2). `chain` is face-major over those
/// faces in +X..-Z order (root levels 0..n, next face levels 0..n, ...), the order `tex_levels`
/// and Load pair by. The root holds the other faces' top levels, last face first (CU-2 leaves
/// the order open), then its own level 1, which GetAttachedSurface with the root's own face bit
/// finds (CU-2b, NEEDS-SOURCE); each face's level l holds its level l + 1. On failure
/// the members made so far are in the chain, so freeing the root frees them.
#[allow(
    clippy::too_many_arguments,
    reason = "create_surface's checked request, passed through as it is"
)]
fn build_cube(
    g: &mut DdState,
    ddo: &DDraw,
    root: *mut Surf,
    desc: &Desc2,
    fmt: Fmt,
    kind: Kind,
    levels: u32,
    faces: u32,
) -> HR {
    // SAFETY: just created by the caller, not yet visible to the app.
    let rs = unsafe { &*root };
    let base2 = desc.caps.caps2 & !rules::DDSCAPS2_CUBEMAP_ALLFACES;
    let first = rules::cube_first_face(faces);
    let mut chain = vec![root];
    let mut tops = Vec::new();
    let mut hr = DD_OK;
    'faces: for f in 0..6u32 {
        if faces & rules::cube_face(f) == 0 {
            continue;
        }
        let mut prev = root;
        for l in 0..levels {
            if rules::cube_face(f) == first && l == 0 {
                continue;
            }
            let (w, h) = rules::mip_size(desc.width, desc.height, l);
            let mut ld = *desc;
            ld.width = w;
            ld.height = h;
            ld.caps.caps2 = base2 | rules::cube_face(f);
            if l > 0 {
                ld.mip_count = levels - l;
                ld.caps.caps2 |= rules::DDSCAPS2_MIPMAPSUBLEVEL;
                ld.flags &= !(rules::DDSD_CKSRCBLT | rules::DDSD_CKDESTBLT);
            }
            let c = new_surface(ddo, ld, fmt, kind, 1);
            // SAFETY: just created.
            let cs = unsafe { &*c };
            cs.st().root = root;
            chain.push(c);
            hr = alloc_storage(g, cs);
            if l == 0 {
                tops.push(c);
            } else {
                // SAFETY: live member made above.
                unsafe { (*prev).st().attached.push((c, false)) };
            }
            prev = c;
            if hr < 0 {
                break 'faces;
            }
        }
    }
    let st = rs.st();
    st.chain = chain;
    if hr >= 0 {
        let mut a: Vec<(*mut Surf, bool)> = tops.iter().rev().map(|&t| (t, false)).collect();
        a.append(&mut st.attached);
        st.attached = a;
    }
    hr
}

fn create_surface(this: P, d: &Desc2, out: *mut P) -> HR {
    let ddo = dd(this);
    let mut g = ddo.guard();
    if g.coop == 0 {
        return dderr(212); // DDERR_NOCOOPERATIVELEVELSET
    }
    // DDSD_CAPS may be missing: ddsCaps is used as given (Windows; d3d9-tables.md section U).
    let caps = d.caps.caps;
    let cube_req = d.caps.caps2 & rules::DDSCAPS2_CUBEMAP != 0;
    if caps & rules::DDSCAPS_SYSTEMMEMORY != 0 && caps & rules::DDSCAPS_VIDEOMEMORY != 0 {
        return DDERR_INVALIDCAPS;
    }
    // FRONTBUFFER/BACKBUFFER are outputs, never requests; a primary is never a texture, and is
    // complex only as a flip chain (Windows; d3d9-tables.md section U).
    if caps & (rules::DDSCAPS_FRONTBUFFER | rules::DDSCAPS_BACKBUFFER) != 0
        || (caps & rules::DDSCAPS_PRIMARYSURFACE != 0
            && (caps & rules::DDSCAPS_TEXTURE != 0
                || (caps & rules::DDSCAPS_COMPLEX != 0 && caps & rules::DDSCAPS_FLIP == 0)))
    {
        return DDERR_INVALIDCAPS;
    }
    let kind = rules::kind(caps);
    // flip chains (any surface kind): FLIP needs COMPLEX and a back buffer count, and a back buffer
    // count needs FLIP (Windows; d3d9-tables.md section U).
    let flip = caps & rules::DDSCAPS_FLIP != 0;
    if flip
        && (caps & rules::DDSCAPS_COMPLEX == 0
            || d.flags & rules::DDSD_BACKBUFFERCOUNT == 0
            || d.back_count == 0)
    {
        return DDERR_INVALIDCAPS;
    }
    // cube maps never flip; a back buffer count on one is INVALIDPARAMS (Windows; d3d9-tables.md
    // section U).
    if flip && cube_req {
        return DDERR_INVALIDPARAMS;
    }
    if !flip && d.flags & rules::DDSD_BACKBUFFERCOUNT != 0 {
        return if cube_req {
            DDERR_INVALIDPARAMS
        } else {
            DDERR_INVALIDCAPS
        };
    }
    if flip && kind == Kind::Depth {
        return DDERR_INVALIDCAPS;
    }
    // managed textures: TEXTURE without a memory type; they report SYSTEMMEMORY (Windows;
    // d3d9-tables.md section U).
    let managed =
        d.caps.caps2 & (rules::DDSCAPS2_TEXTUREMANAGE | rules::DDSCAPS2_D3DTEXTUREMANAGE) != 0;
    if managed
        && (caps & rules::DDSCAPS_TEXTURE == 0
            || caps & (rules::DDSCAPS_SYSTEMMEMORY | rules::DDSCAPS_VIDEOMEMORY) != 0)
    {
        return DDERR_INVALIDCAPS;
    }
    // mip chains: MIPMAP needs TEXTURE, COMPLEX needs MIPMAP or FLIP, a mip count needs a complex
    // mip chain (Windows; d3d9-tables.md section U).
    let mip = caps & rules::DDSCAPS_MIPMAP != 0;
    let complex = caps & rules::DDSCAPS_COMPLEX != 0;
    if (mip && caps & rules::DDSCAPS_TEXTURE == 0)
        || (complex && !mip && !flip && d.caps.caps2 & rules::DDSCAPS2_CUBEMAP == 0)
        || (d.flags & rules::DDSD_MIPMAPCOUNT != 0 && !(mip && complex))
        // a flipping mip chain would ring-swap storage of different sizes (re-review C)
        || (mip && flip)
    {
        return DDERR_INVALIDCAPS;
    }
    let cube = match rules::cube_check(caps, d.caps.caps2, d.width, d.height) {
        Ok(c) => c,
        Err(hr) => return hr,
    };
    if cube && kind != Kind::Plain {
        gap!("render-target or depth cube maps");
        return DDERR_INVALIDCAPS;
    }
    // app memory is a single surface: complex (mip chain, cube) user-memory surfaces are
    // INVALIDCAPS, MIPMAP alone is one level and allowed; app memory is system memory only
    // (INVALIDCAPS), then a pointer (INVALIDPARAMS; the pitch rules follow below) (Windows;
    // d3d9-tables.md section U).
    if d.flags & rules::DDSD_LPSURFACE != 0 {
        if caps & rules::DDSCAPS_SYSTEMMEMORY == 0 {
            return DDERR_INVALIDCAPS;
        }
        if d.surface.is_null() {
            return DDERR_INVALIDPARAMS;
        }
    }
    // ALLOCONLOAD (like MIPMAP) needs TEXTURE
    if caps & rules::DDSCAPS_ALLOCONLOAD != 0 && caps & rules::DDSCAPS_TEXTURE == 0 {
        return DDERR_INVALIDCAPS;
    }
    if d.flags & rules::DDSD_LPSURFACE != 0 && complex && (mip || cube) {
        return DDERR_INVALIDCAPS;
    }
    let mut desc = *d;
    let fmt;
    if kind == Kind::Primary {
        if !g.primary.is_null() {
            return dderr(564); // DDERR_PRIMARYSURFACEALREADYEXISTS
        }
        if d.flags & (rules::DDSD_WIDTH | rules::DDSD_HEIGHT) != 0 {
            return DDERR_INVALIDPARAMS;
        }
        desc.width = g.mode.w;
        desc.height = g.mode.h;
        fmt = rules::display_fmt(g.mode.bpp);
        if flip && g.coop & rules::DDSCL_EXCLUSIVE == 0 {
            return dderr(225); // DDERR_NOEXCLUSIVEMODE
        }
    } else {
        if d.flags & rules::DDSD_WIDTH == 0
            || d.flags & rules::DDSD_HEIGHT == 0
            || d.width == 0
            || d.height == 0
            || d.width > MAX_SURFACE_DIM
            || d.height > MAX_SURFACE_DIM
        {
            return DDERR_INVALIDPARAMS;
        }
        fmt = if d.flags & rules::DDSD_PIXELFORMAT != 0 {
            match rules::fmt_of(&d.pf) {
                Some(f) => f,
                None => {
                    log_line(&format!("ddraw: unsupported pixel format {:?}", d.pf));
                    return DDERR_INVALIDPIXELFORMAT;
                }
            }
        } else if kind == Kind::Depth {
            Fmt::Depth(16, 0)
        } else {
            rules::display_fmt(g.mode.bpp)
        };
        if (kind == Kind::Depth) != fmt.is_depth() {
            return DDERR_INVALIDPIXELFORMAT;
        }
        if kind == Kind::Target && fmt.d3d9().is_none_or(|_| fmt.is_dxt() || fmt == Fmt::L8) {
            return DDERR_INVALIDPIXELFORMAT;
        }
    }
    let levels = if kind == Kind::Plain {
        match rules::mip_levels(d.flags, caps, d.mip_count, desc.width, desc.height) {
            Some(n) => n,
            None => return DDERR_INVALIDPARAMS,
        }
    } else {
        1
    };
    desc.caps.caps = if managed {
        caps | rules::DDSCAPS_SYSTEMMEMORY
    } else {
        rules::mem_caps(caps)
    };
    if kind == Kind::Primary {
        desc.caps.caps |= rules::DDSCAPS_VISIBLE;
    }
    if flip {
        desc.caps.caps |= rules::DDSCAPS_FRONTBUFFER;
    }
    if levels > 1 {
        desc.flags |= rules::DDSD_MIPMAPCOUNT;
        desc.mip_count = levels;
    }
    // block formats need whole 4x4 blocks at the top level: Windows answers INVALIDPARAMS for every
    // other size (Windows; d3d9-tables.md section U).
    if fmt.is_dxt() && (!desc.width.is_multiple_of(4) || !desc.height.is_multiple_of(4)) {
        return DDERR_INVALIDPARAMS;
    }
    // never flipped: a flip ring swaps storage, and app memory has its own pitch (re-review D)
    let client = d.flags & rules::DDSD_LPSURFACE != 0
        && !d.surface.is_null()
        && kind == Kind::Plain
        && levels == 1
        && !flip;
    if d.flags & rules::DDSD_LPSURFACE != 0 && !client {
        gap!("DDSD_LPSURFACE on a non-plain or mipmapped surface");
    }
    if client {
        // The app owns the memory: its pitch must be given, positive, DWORD-aligned, a whole
        // number of pixels and at least one row, and pitch x rows must fit (review finding 2).
        let ok = d.flags & rules::DDSD_PITCH != 0
            && rules::client_ok(desc.width, desc.height, d.pitch as i64, fmt);
        if !ok {
            log_line(&format!(
                "ddraw: client-memory surface {}x{} with pitch {} (flags {:#x}) rejected",
                desc.width, desc.height, d.pitch, d.flags
            ));
            return DDERR_INVALIDPARAMS;
        }
    }
    if cube {
        // every face reports its own face bit, never ALLFACES; the root is the first named
        // face (docs/specs/d3d9-tables.md CU-2)
        desc.caps.caps2 = (desc.caps.caps2 & !rules::DDSCAPS2_CUBEMAP_ALLFACES)
            | rules::cube_first_face(d.caps.caps2);
    }
    let root = new_surface(ddo, desc, fmt, kind, 0);
    // SAFETY: just created.
    let rs = unsafe { &*root };
    if client {
        let st = rs.st();
        st.pitch = d.pitch as u32;
        st.desc.pitch = d.pitch;
        // (GetSurfaceDesc reports neither DDSD_LPSURFACE nor the pointer; Lock hands it out)
        st.ext = d.surface as usize;
    }
    let mut hr = alloc_storage(&mut g, rs);
    if hr >= 0 && cube {
        hr = build_cube(&mut g, ddo, root, &desc, fmt, kind, levels, d.caps.caps2);
    } else if hr >= 0 && levels > 1 {
        rs.st().chain.push(root);
        let mut prev = root;
        for l in 1..levels {
            let (w, h) = rules::mip_size(desc.width, desc.height, l);
            let mut ld = desc;
            ld.width = w;
            ld.height = h;
            ld.mip_count = levels - l;
            ld.caps.caps2 |= rules::DDSCAPS2_MIPMAPSUBLEVEL;
            ld.flags &= !(rules::DDSD_CKSRCBLT | rules::DDSD_CKDESTBLT);
            let c = new_surface(ddo, ld, fmt, kind, l);
            // SAFETY: just created.
            let cs = unsafe { &*c };
            cs.st().root = root;
            hr = alloc_storage(&mut g, cs);
            rs.st().chain.push(c);
            // SAFETY: live.
            unsafe { (*prev).st().attached.push((c, false)) };
            prev = c;
            if hr < 0 {
                break;
            }
        }
    }
    if hr >= 0 && flip {
        // front, then the back buffers; the first carries BACKBUFFER; the last one's
        // attachment closes the ring to the front (not a reference)
        rs.st().chain.push(root);
        let mut prev = root;
        for i in 0..d.back_count {
            let mut bd = desc;
            bd.flags &= !rules::DDSD_BACKBUFFERCOUNT;
            bd.back_count = 0;
            bd.caps.caps = desc.caps.caps
                & !(rules::DDSCAPS_PRIMARYSURFACE
                    | rules::DDSCAPS_FRONTBUFFER
                    | rules::DDSCAPS_VISIBLE);
            if i == 0 {
                bd.caps.caps |= rules::DDSCAPS_BACKBUFFER;
            }
            let bk = match kind {
                Kind::Primary if caps & rules::DDSCAPS_3DDEVICE != 0 => Kind::Target,
                Kind::Primary => Kind::Plain,
                k => k,
            };
            let c = new_surface(ddo, bd, fmt, bk, 1);
            // SAFETY: just created.
            let cs = unsafe { &*c };
            cs.st().root = root;
            hr = alloc_storage(&mut g, cs);
            rs.st().chain.push(c);
            // SAFETY: live.
            unsafe { (*prev).st().attached.push((c, false)) };
            prev = c;
            if hr < 0 {
                break;
            }
        }
        if hr >= 0 {
            // SAFETY: live chain member.
            unsafe { (*prev).st().attached.push((root, false)) };
        }
    }
    if hr < 0 {
        let mut later = Deferred::default();
        free_surface(&mut g, root, &mut later);
        drop(g);
        later.run();
        dd_release_if(ddo, 0);
        return hr;
    }
    if kind == Kind::Primary {
        g.primary = root;
    }
    g.surfaces.push(root);
    for &c in rs
        .st()
        .chain
        .iter()
        .filter(|&&c| c != root)
        .chain([root].iter())
    {
        // SAFETY: live members of the new surface.
        let cs = unsafe { (*c).st() };
        if cs.desc.caps.caps & rules::DDSCAPS_VIDEOMEMORY != 0 {
            cs.vram = cs.pitch as u64 * cs.rows() as u64;
            g.vidmem += cs.vram;
        }
    }
    let members: Vec<*mut Surf> = rs
        .st()
        .chain
        .iter()
        .copied()
        .filter(|&c| c != root)
        .collect();
    g.surfaces.extend(members);
    dbgd!(
        100,
        "create {}x{} {:?} {:?} caps {:#x} levels {levels}",
        desc.width,
        desc.height,
        fmt,
        kind,
        desc.caps.caps
    );
    // SAFETY: out checked by the caller.
    unsafe { *out = root as P };
    DD_OK
}

// ------------------------------------------------------------------ IDirectDraw7

static DD7_VT: Vt<30> = vt![
    dd_qi,
    dd_addref_m,
    dd_release_m,
    dd_compact,
    dd_create_clipper,
    dd_create_palette,
    dd_create_surface,
    dd_duplicate_surface,
    dd_enum_display_modes,
    dd_enum_surfaces,
    dd_flip_to_gdi,
    dd_get_caps,
    dd_get_display_mode,
    dd_get_fourcc,
    dd_get_gdi_surface,
    dd_get_monitor_freq,
    dd_get_scan_line,
    dd_get_vblank_status,
    dd_initialize,
    dd_restore_display_mode,
    dd_set_coop,
    dd_set_display_mode,
    dd_wait_vblank,
    dd_get_vidmem,
    dd_get_surface_from_dc,
    dd_restore_all,
    dd_test_coop,
    dd_get_device_identifier,
    dd_start_mode_test,
    dd_evaluate_mode,
];

unsafe extern "system" fn dd_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let (r, k) = if guid_eq(riid, &IID_DD7) || guid_eq(riid, &IID_IUNKNOWN) {
        (this, 0)
    } else if guid_eq(riid, &IID_D3D7) {
        ((this as usize + size_of::<usize>()) as P, 0)
    } else if guid_eq(riid, &IID_DD1) {
        (ddv_of7::<2>(this), 2)
    } else if guid_eq(riid, &IID_DD2) {
        (ddv_of7::<3>(this), 3)
    } else if guid_eq(riid, &IID_DD4) {
        (ddv_of7::<4>(this), 4)
    } else {
        if !riid.is_null() {
            // SAFETY: non-null REFIID.
            let iid = unsafe { *riid };
            log_line(&format!(
                "ddraw: IDirectDraw7 QI {:?} -> E_NOINTERFACE",
                iid
            ));
        }
        // SAFETY: out checked.
        unsafe { *out = null_mut() };
        return E_NOINTERFACE;
    };
    dd_addref_if(this as *const DDraw, k);
    // SAFETY: out checked.
    unsafe { *out = r };
    DD_OK
}
unsafe extern "system" fn dd_addref_m(this: P) -> u32 {
    dd_addref_if(this as *const DDraw, 0)
}
unsafe extern "system" fn dd_release_m(this: P) -> u32 {
    dd_release_if(this as *const DDraw, 0)
}
unsafe extern "system" fn dd_compact(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn dd_create_clipper(_this: P, _f: u32, out: *mut P, outer: P) -> HR {
    // SAFETY: same contract as the export.
    unsafe { DirectDrawCreateClipper(0, out, outer) }
}
unsafe extern "system" fn dd_create_palette(
    this: P,
    flags: u32,
    entries: *const u32,
    out: *mut P,
    outer: P,
) -> HR {
    if out.is_null() || entries.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32;
    }
    // after the aggregation check (Windows; d3d9-tables.md section U).
    if dd(this).guard().coop == 0 {
        return dderr(212); // DDERR_NOCOOPERATIVELEVELSET
    }
    // DDPCAPS_1BIT 0x100, 2BIT 0x200, 4BIT 0x1, 8BIT 0x4, 8BITENTRIES 0x2
    let n = match flags & 0x305 {
        0x4 => 256,
        0x1 => 16,
        0x200 => 4,
        0x100 => 2,
        _ => return DDERR_INVALIDPARAMS,
    };
    let mut e = [0u32; 256];
    // SAFETY: the app's PALETTEENTRY array of `n` entries.
    unsafe { std::ptr::copy_nonoverlapping(entries, e.as_mut_ptr(), n) };
    // SAFETY: out checked.
    unsafe { *out = Pal::new(this as *const DDraw, flags, e) as P };
    DD_OK
}
/// p points at committed, writable memory: DirectDraw answers E_INVALIDARG for a bad out pointer
/// instead of faulting (Windows; d3d9-tables.md section U).
fn writable_ptr(p: *mut P) -> bool {
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    if p.is_null() {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only reads the address space map.
    let n = unsafe {
        VirtualQuery(
            Some(p as *const c_void),
            &mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    let end = p as usize + size_of::<P>();
    let w =
        PAGE_READWRITE.0 | PAGE_WRITECOPY.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
    n != 0
        && mbi.State == MEM_COMMIT
        && mbi.Protect.0 & w != 0
        && end <= mbi.BaseAddress as usize + mbi.RegionSize
}

unsafe extern "system" fn dd_create_surface(this: P, d: *const Desc2, out: *mut P, outer: P) -> HR {
    if out.is_null() || d.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if !writable_ptr(out) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32;
    }
    // SAFETY: the app's descriptor.
    let d = unsafe { &*d };
    if d.size as usize != size_of::<Desc2>() {
        return DDERR_INVALIDPARAMS;
    }
    create_surface(this, d, out)
}
unsafe extern "system" fn dd_duplicate_surface(_this: P, _s: P, _out: *mut P) -> HR {
    gap!("IDirectDraw7::DuplicateSurface");
    dderr(222) // DDERR_CANTDUPLICATE
}

/// The system's display modes (deduplicated), 16 and 32 bpp.
fn modes() -> Vec<Mode> {
    let mut v: Vec<Mode> = Vec::new();
    let mut i = 0;
    loop {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: plain query.
        if !unsafe {
            EnumDisplaySettingsW(
                PCWSTR::null(),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(i),
                &mut dm,
            )
        }
        .as_bool()
        {
            break;
        }
        i += 1;
        let bpps: &[u32] = if dm.dmBitsPerPel == 32 {
            &[16, 32]
        } else {
            &[dm.dmBitsPerPel]
        };
        for &bpp in bpps {
            let m = Mode {
                w: dm.dmPelsWidth,
                h: dm.dmPelsHeight,
                bpp,
                hz: dm.dmDisplayFrequency,
            };
            if (bpp == 16 || bpp == 32)
                && !v
                    .iter()
                    .any(|o| (o.w, o.h, o.bpp, o.hz) == (m.w, m.h, m.bpp, m.hz))
            {
                v.push(m);
            }
        }
        if i > 4096 {
            break;
        }
    }
    if v.is_empty() {
        v.push(desktop_mode());
    }
    v
}

fn mode_desc(m: Mode, refresh: bool) -> Desc2 {
    let f = rules::display_fmt(m.bpp);
    let mut d = Desc2 {
        size: size_of::<Desc2>() as u32,
        flags: rules::DDSD_WIDTH | rules::DDSD_HEIGHT | rules::DDSD_PITCH | rules::DDSD_PIXELFORMAT,
        width: m.w,
        height: m.h,
        pitch: rules::pitch(f, m.w) as i32,
        pf: f.pixel_format(),
        ..Default::default()
    };
    // DDSD_REFRESHRATE always; the rate only when asked for (DDEDM_REFRESHRATES / GetDisplayMode)
    d.flags |= 0x40000;
    d.mip_count = if refresh { m.hz } else { 0 };
    d
}

unsafe extern "system" fn dd_enum_display_modes(
    _this: P,
    flags: u32,
    filter: *const Desc2,
    ctx: P,
    cb: P,
) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: LPDDENUMMODESCALLBACK2 (desc, context) -> HRESULT.
    let f: unsafe extern "system" fn(*mut Desc2, P) -> HR = unsafe { std::mem::transmute(cb) };
    // SAFETY: the app's filter when given.
    let filt = unsafe { filter.as_ref() };
    let refresh = flags & 1 != 0; // DDEDM_REFRESHRATES
    let mut seen: Vec<(u32, u32, u32, u32)> = Vec::new();
    for m in modes() {
        let hz = if refresh { m.hz } else { 0 };
        if seen.contains(&(m.w, m.h, m.bpp, hz)) {
            continue;
        }
        if let Some(fl) = filt {
            if fl.flags & rules::DDSD_WIDTH != 0 && fl.width != m.w {
                continue;
            }
            if fl.flags & rules::DDSD_HEIGHT != 0 && fl.height != m.h {
                continue;
            }
            if fl.flags & rules::DDSD_PIXELFORMAT != 0 && fl.pf.bits != m.bpp {
                continue;
            }
        }
        seen.push((m.w, m.h, m.bpp, hz));
        let mut d = mode_desc(m, refresh);
        // SAFETY: app callback.
        if unsafe { f(&mut d, ctx) } == 0 {
            break;
        }
    }
    DD_OK
}
const DDENUMSURFACES_ALL: u32 = 0x1;
const DDENUMSURFACES_MATCH: u32 = 0x2;
const DDENUMSURFACES_NOMATCH: u32 = 0x4;
const DDENUMSURFACES_CANBECREATED: u32 = 0x8;
const DDENUMSURFACES_DOESEXIST: u32 = 0x10;

/// A surface description matches an EnumSurfaces filter: every field the filter's flags name
/// (caps as a subset, size, pixel format, mip count) is equal.
fn desc_matches(d: &Desc2, f: &Desc2) -> bool {
    let fl = f.flags;
    (fl & rules::DDSD_CAPS == 0
        || (d.caps.caps & f.caps.caps == f.caps.caps
            && d.caps.caps2 & f.caps.caps2 == f.caps.caps2))
        && (fl & rules::DDSD_WIDTH == 0 || d.width == f.width)
        && (fl & rules::DDSD_HEIGHT == 0 || d.height == f.height)
        && (fl & rules::DDSD_PIXELFORMAT == 0
            || (d.pf.flags == f.pf.flags
                && d.pf.bits == f.pf.bits
                && d.pf.m1 == f.pf.m1
                && d.pf.m2 == f.pf.m2
                && d.pf.m3 == f.pf.m3
                && d.pf.m4 == f.pf.m4))
        && (fl & rules::DDSD_MIPMAPCOUNT == 0
            || d.flags & rules::DDSD_MIPMAPCOUNT == 0
            || d.mip_count == f.mip_count)
}

/// EnumSurfaces over this object's existing surfaces (complex children included). `f` gets
/// each surface with a reference it owns and its description; an answer other than
/// DDENUMRET_OK (1) stops. DDENUMSURFACES_CANBECREATED enumerates nothing (a gap).
fn enum_surfaces(
    this: P,
    flags: u32,
    filter: Option<Desc2>,
    has_cb: bool,
    mut f: impl FnMut(*mut Surf, &mut Desc2) -> HR,
) -> HR {
    let exist = flags & DDENUMSURFACES_DOESEXIST != 0;
    let create = flags & DDENUMSURFACES_CANBECREATED != 0;
    let all = flags & DDENUMSURFACES_ALL != 0;
    if !has_cb || exist == create || (!all && filter.is_none()) {
        return DDERR_INVALIDPARAMS;
    }
    if create {
        if all {
            return DDERR_INVALIDPARAMS;
        }
        gap!("EnumSurfaces(DDENUMSURFACES_CANBECREATED)");
        return DD_OK;
    }
    let nomatch = flags & DDENUMSURFACES_NOMATCH != 0;
    let _ = DDENUMSURFACES_MATCH;
    let list: Vec<(*mut Surf, Desc2)> = {
        let g = dd(this).guard();
        g.surfaces
            .iter()
            .filter_map(|&p| {
                // SAFETY: registered surfaces are live (removed when freed).
                let sp = unsafe { &*p };
                let d = sp.st().desc;
                let keep = all
                    || filter
                        .as_ref()
                        .is_some_and(|fd| desc_matches(&d, fd) != nomatch);
                keep.then(|| {
                    s_addref_if(sp, 0);
                    (p, d)
                })
            })
            .collect()
    };
    let mut it = list.into_iter();
    for (p, mut d) in it.by_ref() {
        if f(p, &mut d) != 1 {
            break;
        }
    }
    // not handed to the callback: drop our references
    for (p, _) in it {
        s_release_if(p, 0);
    }
    DD_OK
}

unsafe extern "system" fn dd_enum_surfaces(
    this: P,
    flags: u32,
    d: *const Desc2,
    ctx: P,
    cb: P,
) -> HR {
    // SAFETY: the app's DDSURFACEDESC2 when given.
    let filter = unsafe { d.as_ref() }.copied();
    // SAFETY: LPDDENUMSURFACESCALLBACK7 (surface, desc, context) -> HRESULT.
    let f: Option<unsafe extern "system" fn(P, *mut Desc2, P) -> HR> =
        (!cb.is_null()).then(|| unsafe { std::mem::transmute(cb) });
    enum_surfaces(this, flags, filter, f.is_some(), |p, d| match f {
        // SAFETY: app callback; it owns the reference.
        Some(f) => unsafe { f(p as P, d, ctx) },
        None => 0,
    })
}
unsafe extern "system" fn dd_flip_to_gdi(_this: P) -> HR {
    DD_OK
}

const DDCAPS_DX7_SIZE: usize = 380;

fn fill_caps(c: *mut u32, vid_total: u32, vid_free: u32) {
    if c.is_null() {
        return;
    }
    // SAFETY: the app's DDCAPS, size in its first dword (checked by the caller).
    unsafe {
        let n = (*c as usize).min(DDCAPS_DX7_SIZE) / 4;
        let v = std::slice::from_raw_parts_mut(c, n);
        for x in v.iter_mut().skip(1) {
            *x = 0;
        }
        let set = |v: &mut [u32], i: usize, x: u32| {
            if i < v.len() {
                v[i] = x;
            }
        };
        // DDCAPS_3D | BLT | BLTCOLORFILL | BLTDEPTHFILL | BLTSTRETCH | COLORKEY | GDI | PALETTE | CANBLTSYSMEM
        let caps = 0x1
            | 0x40
            | 0x0400_0000
            | 0x1000_0000
            | 0x200
            | 0x0040_0000
            | 0x80000
            | 0x4000_0000
            | 0x8000_0000;
        set(v, 1, caps);
        set(v, 2, 0x0002_0000 | 0x0008_0000 | 0x200 | 0x2000_0000); // CANRENDERWINDOWED, WIDESURFACES, PRIMARYGAMMA, FLIPNOVSYNC
        set(v, 3, 0x200); // DDCKEYCAPS_SRCBLT
        set(v, 4, 0x20 | 0x40 | 0x10 | 0x0002_0000 | 0x0004_0000); // stretch/mirror blit fx
        set(v, 6, 0x4 | 0x40); // DDPCAPS_8BIT | PRIMARYSURFACE
        set(v, 14, 0x400 | 0x200 | 0x100); // Z depths 16, 24, 32 (DDBD_*)
        set(v, 15, vid_total);
        set(v, 16, vid_free);
        set(v, 19, 5);
        let all = rules::DDSCAPS_ALPHA
            | rules::DDSCAPS_BACKBUFFER
            | rules::DDSCAPS_COMPLEX
            | rules::DDSCAPS_FLIP
            | rules::DDSCAPS_FRONTBUFFER
            | rules::DDSCAPS_OFFSCREENPLAIN
            | rules::DDSCAPS_PALETTE
            | rules::DDSCAPS_PRIMARYSURFACE
            | rules::DDSCAPS_SYSTEMMEMORY
            | rules::DDSCAPS_TEXTURE
            | rules::DDSCAPS_3DDEVICE
            | rules::DDSCAPS_VIDEOMEMORY
            | rules::DDSCAPS_VISIBLE
            | rules::DDSCAPS_ZBUFFER
            | rules::DDSCAPS_OWNDC
            | rules::DDSCAPS_MIPMAP
            | rules::DDSCAPS_LOCALVIDMEM;
        set(v, 33, all);
        set(v, 91, all);
        // system <-> video blits: same caps
        for i in [43, 54, 65] {
            set(v, i, caps);
        }
    }
}

unsafe extern "system" fn dd_get_caps(this: P, drv: *mut u32, hel: *mut u32) -> HR {
    if drv.is_null() && hel.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    for c in [drv, hel] {
        // SAFETY: the app's DDCAPS when non-null.
        if !c.is_null() && !matches!(unsafe { *c } as usize, 316 | 364 | 380) {
            return DDERR_INVALIDPARAMS;
        }
    }
    let (vid_total, vid_free) = rules::vidmem_budget(dd(this).guard().vidmem);
    fill_caps(drv, vid_total, vid_free);
    fill_caps(hel, vid_total, vid_free);
    DD_OK
}

unsafe extern "system" fn dd_get_display_mode(this: P, d: *mut Desc2) -> HR {
    // SAFETY: the app's descriptor when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc2>() {
        return DDERR_INVALIDPARAMS;
    }
    let g = dd(this).guard();
    // SAFETY: checked above.
    unsafe { *d = mode_desc(g.mode, true) };
    DD_OK
}
unsafe extern "system" fn dd_get_fourcc(_this: P, n: *mut u32, codes: *mut u32) -> HR {
    if n.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let list: Vec<u32> = (1..=5u8)
        .map(|i| u32::from_le_bytes([b'D', b'X', b'T', b'0' + i]))
        .collect();
    // SAFETY: the app's count and array (of *n entries when non-null).
    unsafe {
        if !codes.is_null() {
            let k = (*n as usize).min(list.len());
            std::ptr::copy_nonoverlapping(list.as_ptr(), codes, k);
        }
        *n = list.len() as u32;
    }
    DD_OK
}
unsafe extern "system" fn dd_get_gdi_surface(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let g = dd(this).guard();
    let p = g.primary;
    // SAFETY: out checked.
    unsafe { *out = p as P };
    if p.is_null() {
        return DDERR_NOTFOUND;
    }
    s_addref_if(p, 0);
    DD_OK
}
unsafe extern "system" fn dd_get_monitor_freq(this: P, f: *mut u32) -> HR {
    if f.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let g = dd(this).guard();
    // SAFETY: out checked.
    unsafe { *f = g.mode.hz };
    DD_OK
}
unsafe extern "system" fn dd_get_scan_line(_this: P, l: *mut u32) -> HR {
    if l.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *l = 0 };
    DD_OK
}
unsafe extern "system" fn dd_get_vblank_status(_this: P, b: *mut i32) -> HR {
    if b.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *b = 1 };
    DD_OK
}
unsafe extern "system" fn dd_initialize(_this: P, _g: *const GUID) -> HR {
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn dd_restore_display_mode(this: P) -> HR {
    let mut g = dd(this).guard();
    if g.mode_set {
        restore_mode();
        g.mode_set = false;
    }
    g.mode = desktop_mode();
    DD_OK
}
unsafe extern "system" fn dd_set_coop(this: P, hwnd: HWND, flags: u32) -> HR {
    if !rules::coop_ok(flags) {
        return DDERR_INVALIDPARAMS;
    }
    if flags & rules::DDSCL_EXCLUSIVE != 0 && hwnd.is_invalid() {
        return DDERR_INVALIDPARAMS;
    }
    let mut g = dd(this).guard();
    if flags & rules::DDSCL_SETFOCUSWINDOW != 0 {
        // exclusive mode already has its window (Windows; d3d9-tables.md section U).
        if g.coop & rules::DDSCL_EXCLUSIVE != 0 && !g.hwnd.is_invalid() {
            return dderr(571); // DDERR_HWNDALREADYSET
        }
        if !hwnd.is_invalid() && g.hwnd.is_invalid() {
            g.hwnd = hwnd;
        }
        return DD_OK;
    }
    // (SETDEVICEWINDOW / CREATEDEVICEWINDOW come with a full level: coop_ok)
    g.coop = flags & !(rules::DDSCL_SETDEVICEWINDOW | rules::DDSCL_CREATEDEVICEWINDOW);
    if !hwnd.is_invalid() {
        g.hwnd = hwnd;
    }
    log_line(&format!(
        "ddraw: cooperative level {flags:#x} hwnd {:?}",
        hwnd.0
    ));
    DD_OK
}
unsafe extern "system" fn dd_set_display_mode(
    this: P,
    w: u32,
    h: u32,
    bpp: u32,
    hz: u32,
    _f: u32,
) -> HR {
    use windows::Win32::Graphics::Gdi::{
        CDS_FULLSCREEN, ChangeDisplaySettingsExW, DM_BITSPERPEL, DM_PELSHEIGHT, DM_PELSWIDTH,
    };
    if w == 0 || h == 0 || !matches!(bpp, 8 | 16 | 24 | 32) {
        return DDERR_INVALIDPARAMS;
    }
    let mut g = dd(this).guard();
    let dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmBitsPerPel: 32,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    };
    // SAFETY: plain display call with a sized DEVMODEW.
    let r =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), Some(&dm), None, CDS_FULLSCREEN, None) };
    log_line(&format!("ddraw: SetDisplayMode {w}x{h}x{bpp} -> {}", r.0));
    g.mode = Mode {
        w,
        h,
        bpp,
        hz: if hz == 0 { 60 } else { hz },
    };
    g.mode_set = true;
    DD_OK
}
unsafe extern "system" fn dd_wait_vblank(_this: P, _f: u32, _h: HANDLE) -> HR {
    DD_OK
}
unsafe extern "system" fn dd_get_vidmem(
    this: P,
    _caps: *const Caps2,
    total: *mut u32,
    free: *mut u32,
) -> HR {
    if total.is_null() && free.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let (t, f) = rules::vidmem_budget(dd(this).guard().vidmem);
    // SAFETY: the app's outputs when non-null.
    unsafe {
        if !total.is_null() {
            *total = t;
        }
        if !free.is_null() {
            *free = f;
        }
    }
    DD_OK
}
unsafe extern "system" fn dd_get_surface_from_dc(this: P, dc: HDC, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let g = dd(this).guard();
    let found = if dc.is_invalid() {
        None
    } else {
        g.surfaces.iter().copied().find(|&p| {
            // SAFETY: registered surfaces are live (removed when freed).
            unsafe { &*p }.st().dc.as_ref().is_some_and(|d| d.dc == dc)
        })
    };
    // SAFETY: out checked.
    unsafe { *out = found.map_or(null_mut(), |p| p as P) };
    match found {
        Some(p) => {
            s_addref_if(p, 0);
            DD_OK
        }
        None => DDERR_NOTFOUND,
    }
}
/// IDirectDraw4::GetSurfaceFromDC hands out the IDirectDrawSurface (v1) interface (Windows;
/// d3d9-tables.md section U).
unsafe extern "system" fn dd4_get_surface_from_dc(this: P, dc: HDC, out: *mut P) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_get_surface_from_dc(dd7_of::<D4>(this), dc, out) };
    if hr >= 0 {
        // SAFETY: out set by the call (a view-0 reference, moved to IDirectDrawSurface).
        unsafe {
            s_move_if(*out, 2);
            *out = sv_of7::<2>(*out);
        }
    }
    hr
}
unsafe extern "system" fn dd_restore_all(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn dd_test_coop(_this: P) -> HR {
    DD_OK
}

/// DDDEVICEIDENTIFIER2.
#[repr(C)]
struct DevId2 {
    driver: [u8; 512],
    desc: [u8; 512],
    version: u64,
    vendor: u32,
    device: u32,
    subsys: u32,
    revision: u32,
    guid: GUID,
    whql: u32,
}

unsafe extern "system" fn dd_get_device_identifier(_this: P, id: *mut DevId2, _f: u32) -> HR {
    if id.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: the app's DDDEVICEIDENTIFIER2.
    unsafe {
        let id = &mut *id;
        // field by field: the trailing padding of the app's struct is not ours to write
        id.driver = [0; 512];
        id.desc = [0; 512];
        id.driver[..10].copy_from_slice(b"vmmate.dll");
        // the one identity DXGI, D3D9 and win32u's registry report (crate::gpuident)
        let gi = crate::gpuident::get();
        crate::gpuident::copy_ansi(&mut id.desc, &gi.name);
        id.version = gi.driver_version;
        id.vendor = gi.vendor;
        id.device = gi.device;
        id.subsys = gi.subsys;
        id.revision = gi.revision;
        id.guid = GUID::from_u128(0x5d2a4e8c_7a1e_4f39_9e4b_6d6d61746531);
        id.whql = 1;
    }
    DD_OK
}
unsafe extern "system" fn dd_start_mode_test(_this: P, _m: P, _n: u32, _f: u32) -> HR {
    DDERR_TESTFINISHED
}
unsafe extern "system" fn dd_evaluate_mode(_this: P, _f: u32, _t: *mut u32) -> HR {
    DDERR_TESTFINISHED
}

// ------------------------------------------------------------------ IDirectDrawClipper

#[repr(C)]
struct Clipper {
    vt: *const Vt<9>,
    refs: AtomicU32,
    st: Mutex<(usize, Option<Vec<RECT>>)>,
    /// Surfaces holding this clipper (SetClipper): an over-released clipper is detached from
    /// them before it is freed (re-review B), as palettes are.
    users: Mutex<Vec<usize>>,
}

static CLIPPER_VT: Vt<9> = vt![
    c_qi,
    c_addref,
    c_release,
    c_get_clip_list,
    c_get_hwnd,
    c_initialize,
    c_is_changed,
    c_set_clip_list,
    c_set_hwnd
];

/// Every live clipper's address. Windows' clipper methods validate their this pointer against its
/// own object list, not the vtable: AddRef/IsClipListChanged/Initialize on a freed clipper, a
/// calloc'd fake with the real vtable or 0xdeadbeef answer 0 / DDERR_INVALIDPARAMS, never crash,
/// and a surface whose clipper the app over-released releases it without touching freed memory
/// (Windows; d3d9-tables.md section U).
static LIVE_CLIPPERS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn clipper_live(c: *const Clipper) -> bool {
    !c.is_null()
        && LIVE_CLIPPERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(c as usize))
}

impl Clipper {
    fn new() -> *mut Clipper {
        let c = Box::into_raw(Box::new(Clipper {
            vt: &CLIPPER_VT,
            refs: AtomicU32::new(1),
            st: Mutex::new((0, None)),
            users: Mutex::new(Vec::new()),
        }));
        LIVE_CLIPPERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(c as usize);
        c
    }
    fn hwnd(&self) -> HWND {
        HWND(self.st.lock().map_or(0, |s| s.0) as P)
    }
    /// The clip list's rectangles (screen coordinates) when the clipper has no window.
    fn list(&self) -> Option<Vec<Rect>> {
        let st = self.st.lock().ok()?;
        if st.0 != 0 {
            return None;
        }
        Some(
            st.1.as_ref()?
                .iter()
                .map(|r| Rect {
                    l: r.left,
                    t: r.top,
                    r: r.right,
                    b: r.bottom,
                })
                .collect(),
        )
    }
    /// The clip area in screen coordinates (window client area, else the clip list's bounds).
    fn bounds(&self) -> Option<Rect> {
        let st = self.st.lock().ok()?;
        if st.0 != 0 {
            let (o, (w, h)) = client_of(HWND(st.0 as P));
            return Some(Rect::wh(w, h).offset(o.x, o.y));
        }
        let l = st.1.as_ref()?;
        let mut b = Rect {
            l: i32::MAX,
            t: i32::MAX,
            r: i32::MIN,
            b: i32::MIN,
        };
        for r in l {
            b = Rect {
                l: b.l.min(r.left),
                t: b.t.min(r.top),
                r: b.r.max(r.right),
                b: b.b.max(r.bottom),
            };
        }
        Some(b)
    }
}

/// AddRef of a registered clipper (0 for anything else); the count changes under the
/// registry lock so a racing final Release cannot free it in between.
fn clipper_addref(c: *mut Clipper) -> u32 {
    let live = LIVE_CLIPPERS.lock().unwrap_or_else(|e| e.into_inner());
    if c.is_null() || !live.contains(&(c as usize)) {
        return 0;
    }
    // SAFETY: registered, so not freed (frees unregister under this lock).
    unsafe { (*c).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}
/// Release of a registered clipper (0 for anything else, e.g. one the app over-released
/// while a surface still pointed at it); unregistered and freed at 0.
fn clipper_release(c: *mut Clipper) -> u32 {
    let mut live = LIVE_CLIPPERS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(i) = live.iter().position(|&x| x == c as usize) else {
        return 0;
    };
    // SAFETY: registered, so not freed.
    let n = unsafe { (*c).refs.fetch_sub(1, Ordering::AcqRel) } - 1;
    if n == 0 {
        live.swap_remove(i);
        drop(live);
        // over-released while attached: detach it from its surfaces (their owners drop their
        // user entry first and release outside their DirectDraw lock)
        // SAFETY: unregistered (no new holders), freed only below by this call.
        detach_users(&unsafe { &*c }.users, |st| {
            if st.clipper == c {
                st.clipper = null_mut();
            }
        });
        // SAFETY: last reference, unregistered, no holders left: nobody can reach it any more.
        drop(unsafe { Box::from_raw(c) });
    }
    n
}

/// Detach a palette or clipper whose last reference is gone from the surfaces still listed
/// as its holders. A listed surface is alive: free_surface unlists it (under its DirectDraw
/// lock and this list's lock) before freeing it. Each holder is handled under its own
/// DirectDraw lock and stays listed until then, so a surface freed concurrently either
/// unlists itself first (and is skipped) or waits for its detach; the DirectDraw is held by
/// an internal reference across the unlocked gap (lock order DirectDraw -> list, as the
/// surface side). Re-review low (ddraw-v4): taking the whole list and then locking each
/// surface's DirectDraw raced with that surface's free.
fn detach_users(users: &Mutex<Vec<usize>>, f: impl Fn(&mut SurfState)) {
    loop {
        let (u, d) = {
            let us = users.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&u) = us.last() else {
                break;
            };
            // SAFETY: listed, so alive (see above); a live surface's DirectDraw is alive.
            let d = unsafe { &*(u as *const Surf) }.dd() as *const DDraw;
            dd_addref(d);
            (u, d)
        };
        {
            // SAFETY: held by the internal reference taken above.
            let _g = unsafe { &*d }.guard();
            let mut us = users.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = us.iter().position(|&x| x == u) {
                us.swap_remove(i);
                drop(us);
                // SAFETY: still listed under its DirectDraw lock, so not freed.
                f(unsafe { &*(u as *const Surf) }.st());
            }
        }
        dd_release(d);
    }
}

/// Record clipper `c` as held by surface `s` (under `s`'s DirectDraw lock) and take the
/// surface's reference: false (nothing taken) when `c` is not a live vmmate clipper. Done
/// under the registry lock, so a holder is either listed before a final release unregisters
/// the clipper (and detached by it) or refused.
fn clipper_attach(c: *mut Clipper, s: *mut Surf) -> bool {
    let live = LIVE_CLIPPERS.lock().unwrap_or_else(|e| e.into_inner());
    if c.is_null() || !live.contains(&(c as usize)) {
        return false;
    }
    // SAFETY: registered, so not freed (frees unregister under this lock).
    let cl = unsafe { &*c };
    cl.refs.fetch_add(1, Ordering::Relaxed);
    cl.users
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(s as usize);
    true
}

/// Drop surface `s` as a holder of clipper `c` (under `s`'s DirectDraw lock). Never skipped
/// for an unregistered clipper: a surface whose `clipper` is still set is listed, and the
/// clipper's final release waits for this surface's lock before freeing it.
fn clipper_unlist(c: *mut Clipper, s: *mut Surf) {
    if c.is_null() {
        return;
    }
    // SAFETY: still set on a surface whose lock the caller holds: not freed (above).
    let mut u = unsafe { &*c }
        .users
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(i) = u.iter().position(|&x| x == s as usize) {
        u.swap_remove(i);
    }
}
unsafe extern "system" fn c_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() || !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, &IID_CLIPPER) || guid_eq(riid, &IID_IUNKNOWN) {
        clipper_addref(this as *mut Clipper);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn c_addref(this: P) -> u32 {
    clipper_addref(this as *mut Clipper)
}
unsafe extern "system" fn c_release(this: P) -> u32 {
    // Windows' Release (alone among the clipper methods) answers 0 and keeps the count when the
    // object's vtable was overwritten (Windows; d3d9-tables.md section U).
    if !clipper_live(this as *const Clipper)
        // SAFETY: registered, so readable.
        || !std::ptr::eq(unsafe { (*(this as *const Clipper)).vt }, &CLIPPER_VT)
    {
        return 0;
    }
    clipper_release(this as *mut Clipper)
}
unsafe extern "system" fn c_get_clip_list(
    this: P,
    r: *const RECT,
    data: *mut u8,
    size: *mut u32,
) -> HR {
    if size.is_null() || !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live clipper.
    let c = unsafe { &*(this as *const Clipper) };
    let rects: Vec<RECT> = {
        let st = c.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.0 != 0 {
            // a destroyed window has no clip list: E_FAIL (Windows; d3d9-tables.md section U)
            // SAFETY: IsWindow accepts any handle.
            if !unsafe { IsWindow(Some(HWND(st.0 as P))) }.as_bool() {
                return 0x8000_4005_u32 as i32;
            }
            let (o, (w, h)) = client_of(HWND(st.0 as P));
            vec![RECT {
                left: o.x,
                top: o.y,
                right: o.x + w as i32,
                bottom: o.y + h as i32,
            }]
        } else if let Some(l) = &st.1 {
            l.clone()
        } else {
            return DDERR_NOCLIPLIST;
        }
    };
    let clip = rect_of(r);
    let rects: Vec<RECT> = rects
        .into_iter()
        .filter_map(|x| {
            let a = Rect {
                l: x.left,
                t: x.top,
                r: x.right,
                b: x.bottom,
            };
            let a = clip.map_or(a, |c| a.intersect(&c));
            (!a.empty()).then_some(RECT {
                left: a.l,
                top: a.t,
                right: a.r,
                bottom: a.b,
            })
        })
        .collect();
    let need = 32 + 16 * rects.len();
    // SAFETY: the app's buffer of `*size` bytes when non-null.
    unsafe {
        if data.is_null() {
            *size = need as u32;
            return DD_OK;
        }
        if (*size as usize) < need {
            *size = need as u32;
            return dderr(1110); // DDERR_REGIONTOOSMALL
        }
        let mut b = Rect {
            l: 0,
            t: 0,
            r: 0,
            b: 0,
        };
        if let Some(f) = rects.first() {
            b = Rect {
                l: f.left,
                t: f.top,
                r: f.right,
                b: f.bottom,
            };
        }
        for x in &rects {
            b = Rect {
                l: b.l.min(x.left),
                t: b.t.min(x.top),
                r: b.r.max(x.right),
                b: b.b.max(x.bottom),
            };
        }
        let hdr: [u32; 8] = [
            32,
            1,
            rects.len() as u32,
            16 * rects.len() as u32,
            b.l as u32,
            b.t as u32,
            b.r as u32,
            b.b as u32,
        ];
        std::ptr::copy_nonoverlapping(hdr.as_ptr() as *const u8, data, 32);
        std::ptr::copy_nonoverlapping(rects.as_ptr() as *const u8, data.add(32), 16 * rects.len());
    }
    DD_OK
}
const DDERR_NOCLIPLIST: HR = dderr(205);
unsafe extern "system" fn c_get_hwnd(this: P, h: *mut HWND) -> HR {
    if h.is_null() || !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live clipper; out checked.
    unsafe { *h = (*(this as *const Clipper)).hwnd() };
    DD_OK
}
unsafe extern "system" fn c_initialize(this: P, _dd: P, _f: u32) -> HR {
    if !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn c_is_changed(this: P, b: *mut i32) -> HR {
    if b.is_null() || !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *b = 0 };
    DD_OK
}
unsafe extern "system" fn c_set_clip_list(this: P, data: *const u8, _f: u32) -> HR {
    if !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live clipper.
    let c = unsafe { &*(this as *const Clipper) };
    let mut st = c.st.lock().unwrap_or_else(|e| e.into_inner());
    if st.0 != 0 {
        return dderr(567); // DDERR_CLIPPERISUSINGHWND
    }
    if data.is_null() {
        st.1 = None;
        return DD_OK;
    }
    // SAFETY: the app's RGNDATA (header then nCount RECTs).
    unsafe {
        let hdr = std::slice::from_raw_parts(data as *const u32, 8);
        let n = hdr[2] as usize;
        let rects =
            std::slice::from_raw_parts(data.add(hdr[0] as usize) as *const RECT, n).to_vec();
        st.1 = Some(rects);
    }
    DD_OK
}
unsafe extern "system" fn c_set_hwnd(this: P, _f: u32, h: HWND) -> HR {
    if !clipper_live(this as *const Clipper) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live clipper.
    let c = unsafe { &*(this as *const Clipper) };
    c.st.lock().unwrap_or_else(|e| e.into_inner()).0 = h.0 as usize;
    DD_OK
}

// ------------------------------------------------------------------ IDirectDrawPalette

#[repr(C)]
struct Pal {
    vt: *const Vt<7>,
    refs: AtomicU32,
    flags: u32,
    e: Mutex<[u32; 256]>,
    version: AtomicU32,
    /// Surfaces holding this palette (SetPalette): an app may release the palette more often than
    /// it got it (Windows then detaches it from the primary) and so free it while attached; they
    /// are detached first, never left dangling (Windows; d3d9-tables.md section U).
    users: Mutex<Vec<usize>>,
    /// The DirectDraw object and the interface view the palette holds a reference on
    /// (IDirectDraw7/4 palettes count on that interface, IDirectDraw/2 ones on none: NO_VIEW, an
    /// internal hold) (Windows; d3d9-tables.md section U).
    dd: *const DDraw,
    dd_view: AtomicUsize,
}

static PAL_VT: Vt<7> = vt![
    p_qi,
    p_addref,
    p_release,
    p_get_caps,
    p_get_entries,
    p_initialize,
    p_set_entries
];

impl Pal {
    /// A palette of `dd` holding a visible IDirectDraw7 reference on it (moved by the older
    /// interfaces' CreatePalette).
    fn new(dd: *const DDraw, flags: u32, e: [u32; 256]) -> *mut Pal {
        dd_addref_if(dd, 0);
        Box::into_raw(Box::new(Pal {
            vt: &PAL_VT,
            refs: AtomicU32::new(1),
            flags,
            e: Mutex::new(e),
            version: AtomicU32::new(1),
            users: Mutex::new(Vec::new()),
            dd,
            dd_view: AtomicUsize::new(0),
        }))
    }
    fn entries(&self) -> [u32; 256] {
        *self.e.lock().unwrap_or_else(|e| e.into_inner())
    }
}
fn pal_addref(p: *mut Pal) {
    // SAFETY: live palette.
    unsafe { (*p).refs.fetch_add(1, Ordering::Relaxed) };
}
/// Never called under a DirectDraw lock (free_surface and SetPalette defer it): the last
/// release takes the lock of every surface still holding the palette.
fn pal_release(p: *mut Pal) -> u32 {
    // SAFETY: live palette; freed at 0.
    unsafe {
        // never below 0: an over-release answers 0 (compare-exchange, no load/sub race)
        let Ok(cur) = (*p).refs.dec_nonzero() else {
            return 0;
        };
        let n = cur - 1;
        if n == 0 {
            // over-released while attached: detach it from its surfaces first (their owners
            // drop their user entry before releasing, and release outside their lock)
            detach_users(&(*p).users, |st| {
                if st.palette == p {
                    st.palette = null_mut();
                    st.gpu_ok = false;
                    st.part = None;
                }
            });
            let b = Box::from_raw(p);
            match b.dd_view.load(Ordering::Acquire) {
                NO_VIEW => {
                    dd_release(b.dd);
                }
                v => {
                    dd_release_if(b.dd, v);
                }
            }
        }
        n
    }
}

/// Record or drop surface `s` as a holder of palette `p` (under `s`'s DirectDraw lock).
fn pal_user(p: *mut Pal, s: *mut Surf, add: bool) {
    if p.is_null() {
        return;
    }
    // SAFETY: live palette (the caller holds a reference).
    let mut u = unsafe { (*p).users.lock().unwrap_or_else(|e| e.into_inner()) };
    if add {
        u.push(s as usize);
    } else if let Some(i) = u.iter().position(|&x| x == s as usize) {
        u.swap_remove(i);
    }
}
unsafe extern "system" fn p_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, &IID_PALETTE) || guid_eq(riid, &IID_IUNKNOWN) {
        pal_addref(this as *mut Pal);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn p_addref(this: P) -> u32 {
    // SAFETY: live palette.
    unsafe { (*(this as *mut Pal)).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}
unsafe extern "system" fn p_release(this: P) -> u32 {
    pal_release(this as *mut Pal)
}
unsafe extern "system" fn p_get_caps(this: P, c: *mut u32) -> HR {
    if c.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live palette; out checked.
    unsafe { *c = (*(this as *const Pal)).flags };
    DD_OK
}
unsafe extern "system" fn p_get_entries(this: P, _f: u32, start: u32, n: u32, out: *mut u32) -> HR {
    if out.is_null() || start as usize + n as usize > 256 {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live palette; the app's array of `n` entries.
    unsafe {
        let e = (*(this as *const Pal)).entries();
        std::ptr::copy_nonoverlapping(e.as_ptr().add(start as usize), out, n as usize);
    }
    DD_OK
}
unsafe extern "system" fn p_initialize(_this: P, _dd: P, _f: u32, _e: P) -> HR {
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn p_set_entries(this: P, _f: u32, start: u32, n: u32, e: *const u32) -> HR {
    if e.is_null() || start as usize + n as usize > 256 {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: live palette; the app's array of `n` entries.
    unsafe {
        let p = &*(this as *const Pal);
        let mut a = p.e.lock().unwrap_or_else(|e| e.into_inner());
        std::ptr::copy_nonoverlapping(e, a.as_mut_ptr().add(start as usize), n as usize);
        p.version.fetch_add(1, Ordering::Relaxed);
    }
    DD_OK
}

// ------------------------------------------------------------------ IDirect3D7

static D3D7_VT: Vt<8> = vt![
    d3_qi,
    d3_addref,
    d3_release,
    d3_enum_devices,
    d3_create_device,
    d3_create_vb,
    d3_enum_zformats,
    d3_evict,
];

unsafe extern "system" fn d3_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    // SAFETY: same object.
    unsafe { dd_qi(dd_of_d3d(this), riid, out) }
}
unsafe extern "system" fn d3_addref(this: P) -> u32 {
    // SAFETY: same object.
    unsafe { dd_addref_m(dd_of_d3d(this)) }
}
unsafe extern "system" fn d3_release(this: P) -> u32 {
    dd_release_if(dd_of_d3d(this) as *const DDraw, 0)
}

/// D3DPRIMCAPS.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PrimCaps {
    size: u32,
    misc: u32,
    raster: u32,
    zcmp: u32,
    src_blend: u32,
    dst_blend: u32,
    alpha_cmp: u32,
    shade: u32,
    texture: u32,
    filter: u32,
    blend: u32,
    address: u32,
    stipple_w: u32,
    stipple_h: u32,
}

/// D3DDEVICEDESC7 (236 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DevDesc7 {
    dev_caps: u32,
    line: PrimCaps,
    tri: PrimCaps,
    render_depth: u32,
    z_depth: u32,
    min_tw: u32,
    min_th: u32,
    max_tw: u32,
    max_th: u32,
    max_repeat: u32,
    max_aspect: u32,
    max_aniso: u32,
    guard: [f32; 4],
    extents_adjust: f32,
    stencil: u32,
    fvf: u32,
    texop: u32,
    max_stages: u16,
    max_textures: u16,
    max_lights: u32,
    max_w: f32,
    guid: GUID,
    max_clip_planes: u16,
    max_blend_matrices: u16,
    vp_caps: u32,
    reserved: [u32; 4],
}

const _: () = assert!(size_of::<DevDesc7>() == 236);

fn dev_desc(guid: &GUID) -> DevDesc7 {
    let hw = *guid != IID_RGB_DEVICE;
    let tnl = *guid == IID_TNLHAL_DEVICE;
    let pc = PrimCaps {
        size: size_of::<PrimCaps>() as u32,
        misc: 0x72,
        raster: 0x1
            | 0x10
            | 0x20
            | 0x80
            | 0x100
            | 0x2000
            | 0x4000
            | 0x10000
            | 0x20000
            | 0x100000
            | 0x200000,
        zcmp: 0xff,
        src_blend: 0x1fff,
        dst_blend: 0x1fff,
        alpha_cmp: 0xff,
        shade: 0x4 | 0x8 | 0x200 | 0x4000 | 0x80000,
        // 0x800 D3DPTEXTURECAPS_CUBEMAP, in a 64-bit process too although it refuses every
        // cube map (docs/specs/d3d9-tables.md CU-4a, NEEDS-SOURCE)
        texture: 0x1 | 0x4 | 0x8 | 0x80 | 0x400 | 0x800,
        filter: 0x0703_073f,
        blend: 0xcf,
        address: 0x1f,
        stipple_w: 0,
        stipple_h: 0,
    };
    let mut caps =
        0x1 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200 | 0x400 | 0x800 | 0x1000 | 0x2000 | 0x8000;
    if hw {
        caps |= 0x80000 | 0x20000;
    }
    if tnl {
        caps |= 0x10000;
    }
    DevDesc7 {
        dev_caps: caps,
        line: pc,
        tri: pc,
        render_depth: 0x400 | 0x100,
        z_depth: 0x400 | 0x200 | 0x100,
        min_tw: 1,
        min_th: 1,
        max_tw: 4096,
        max_th: 4096,
        max_repeat: 8192,
        max_aspect: 4096,
        max_aniso: 16,
        guard: [-32768.0, -32768.0, 32767.0, 32767.0],
        extents_adjust: 0.0,
        stencil: 0xff,
        fvf: 0x8 | 0x80000,
        texop: 0x03ff_ffff,
        max_stages: 8,
        max_textures: 8,
        max_lights: 8,
        max_w: 1e10,
        guid: *guid,
        max_clip_planes: 6,
        max_blend_matrices: 4,
        vp_caps: 0x3b,
        reserved: [0; 4],
    }
}

unsafe extern "system" fn d3_enum_devices(_this: P, cb: P, ctx: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: LPD3DENUMDEVICESCALLBACK7 (description, name, desc, context) -> HRESULT.
    let f: unsafe extern "system" fn(*const u8, *const u8, *mut DevDesc7, P) -> HR =
        unsafe { std::mem::transmute(cb) };
    for (g, desc, name) in [
        (
            IID_RGB_DEVICE,
            &b"VMMate RGB Emulation\0"[..],
            &b"RGB Emulation\0"[..],
        ),
        (IID_HAL_DEVICE, b"VMMate Direct3D HAL\0", b"Direct3D HAL\0"),
        (
            IID_TNLHAL_DEVICE,
            b"VMMate Direct3D T&L HAL\0",
            b"Direct3D T&L HAL\0",
        ),
    ] {
        let mut d = dev_desc(&g);
        // the strings are writable copies that outlive the call (apps keep and even write
        // through them) (Windows; d3d9-tables.md section U); the last few calls' are kept
        let (dp, np) = enum_strings(desc, name);
        // SAFETY: app callback with NUL-terminated strings. Any answer but DDENUMRET_OK (1)
        // stops the enumeration (Windows; d3d9-tables.md section U).
        if unsafe { f(dp, np, &mut d, ctx) } != 1 {
            break;
        }
    }
    DD_OK
}

/// Writable copies of an enumerated device's description and name, kept for the next 16
/// enumerated devices (heap memory: never freed while an app may still read it soon after).
fn enum_strings(desc: &[u8], name: &[u8]) -> (*const u8, *const u8) {
    static KEPT: Mutex<std::collections::VecDeque<Box<[u8]>>> =
        Mutex::new(std::collections::VecDeque::new());
    let mut k = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let d: Box<[u8]> = desc.into();
    let n: Box<[u8]> = name.into();
    let ptrs = (d.as_ptr(), n.as_ptr());
    k.push_back(d);
    k.push_back(n);
    while k.len() > 32 {
        k.pop_front();
    }
    ptrs
}

unsafe extern "system" fn d3_enum_zformats(_this: P, _g: *const GUID, cb: P, ctx: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: LPD3DENUMPIXELFORMATSCALLBACK (pixel format, context) -> HRESULT.
    let f: unsafe extern "system" fn(*mut PixelFormat, P) -> HR =
        unsafe { std::mem::transmute(cb) };
    for z in [
        Fmt::Depth(16, 0),
        Fmt::Depth(24, 0),
        Fmt::Depth(24, 8),
        Fmt::Depth(32, 0),
    ] {
        let mut pf = z.pixel_format();
        // SAFETY: app callback.
        if unsafe { f(&mut pf, ctx) } == 0 {
            break;
        }
    }
    DD_OK
}
unsafe extern "system" fn d3_evict(_this: P) -> HR {
    DD_OK
}

unsafe extern "system" fn d3_create_device(this: P, guid: *const GUID, s: P, out: *mut P) -> HR {
    if out.is_null() || s.is_null() || guid.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    // SAFETY: guid checked.
    let gd = unsafe { *guid };
    if ![
        IID_RGB_DEVICE,
        IID_HAL_DEVICE,
        IID_TNLHAL_DEVICE,
        IID_REF_DEVICE,
    ]
    .contains(&gd)
    {
        return DDERR_INVALIDPARAMS;
    }
    if foreign_surf(s) {
        return DDERR_INVALIDOBJECT;
    }
    let ddp = dd_of_d3d(this);
    let ddo = dd(ddp);
    let rt = surf(s);
    let mut g = ddo.guard();
    if rt.st().kind != Kind::Target {
        log_line(&format!(
            "ddraw: CreateDevice on a non-3D surface ({:?})",
            rt.st().kind
        ));
        return DDERR_INVALIDCAPS;
    }
    let Some(dev) = g.device() else {
        return DDERR_GENERIC;
    };
    g.end_blits();
    ensure_gpu(&mut g, rt);
    g.end_blits();
    let z = rt.attached_depth();
    // SAFETY: device calls.
    unsafe {
        let _ = dev.SetRenderTarget(0, rt.target_surface().as_ref());
        let _ = dev.SetDepthStencilSurface(z.as_ref());
        let _ = dev.SetRenderState(D3DRS_ZENABLE, z.is_some() as u32);
        let _ = dev.SetRenderState(D3DRS_LIGHTING, 1);
    }
    s_addref(rt);
    dd_addref(ddp as *const DDraw);
    let d = Box::into_raw(Box::new(Dev7 {
        vt: &DEV7_VT,
        refs: AtomicU32::new(1),
        dd: ddp as *const DDraw,
        dev,
        rt: rt.ptr(),
        d: UnsafeCell::new(DevState::default()),
    }));
    g.dev7 = d;
    g.blit.saved = None;
    log_line(&format!(
        "ddraw: Direct3D 7 device {:?} on {}x{} {:?} z {}",
        gd,
        rt.st().w,
        rt.st().h,
        rt.st().fmt,
        z.is_some()
    ));
    // SAFETY: out checked.
    unsafe { *out = d as P };
    DD_OK
}

// ------------------------------------------------------------------ IDirect3DVertexBuffer7

#[repr(C)]
struct Vb7 {
    vt: *const Vt<9>,
    refs: AtomicU32,
    dd: *const DDraw,
    vb: IDirect3DVertexBuffer9,
    caps: u32,
    fvf: u32,
    n: u32,
    stride: u32,
    locked: AtomicU32,
}

static VB7_VT: Vt<9> = vt![
    vb_qi,
    vb_addref,
    vb_release,
    vb_lock,
    vb_unlock,
    vb_process,
    vb_get_desc,
    vb_optimize,
    vb_process_strided
];

fn vb<'a>(p: P) -> &'a Vb7 {
    // SAFETY: a live IDirect3DVertexBuffer7 of ours.
    unsafe { &*(p as *const Vb7) }
}

unsafe extern "system" fn d3_create_vb(
    this: P,
    desc: *const [u32; 4],
    out: *mut P,
    _flags: u32,
) -> HR {
    if desc.is_null() || out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: the app's D3DVERTEXBUFFERDESC (size, caps, fvf, count).
    let [size, caps, fvf, n] = unsafe { *desc };
    if size != 16 || n == 0 {
        return DDERR_INVALIDPARAMS;
    }
    let stride = rules::fvf_stride7(fvf);
    // review finding 4: the byte size must fit (D3D9 takes a UINT)
    if stride == 0 || stride.checked_mul(n).is_none_or(|b| b > i32::MAX as u32) {
        return DDERR_INVALIDPARAMS;
    }
    let ddp = dd_of_d3d(this);
    let mut g = dd(ddp).guard();
    let Some(dev) = g.device() else {
        return DDERR_GENERIC;
    };
    // D3DVBCAPS_SYSTEMMEMORY 0x800, WRITEONLY 0x10000, DONOTCLIP 1
    let usage = D3DUSAGE_DYNAMIC as u32
        | if caps & 0x10000 != 0 {
            D3DUSAGE_WRITEONLY as u32
        } else {
            0
        };
    let pool = if caps & 0x800 != 0 {
        D3DPOOL_SYSTEMMEM
    } else {
        D3DPOOL_DEFAULT
    };
    let mut b = None;
    // SAFETY: device call.
    if unsafe { dev.CreateVertexBuffer(stride * n, usage, 0, pool, &mut b, null_mut()) }.is_err() {
        return DDERR_OUTOFMEMORY;
    }
    let Some(b) = b else { return DDERR_OUTOFMEMORY };
    dd_addref(ddp as *const DDraw);
    dbgd!(40, "vb fvf {fvf:#x} n {n} caps {caps:#x}");
    // SAFETY: out checked.
    unsafe {
        *out = Box::into_raw(Box::new(Vb7 {
            vt: &VB7_VT,
            refs: AtomicU32::new(1),
            dd: ddp as *const DDraw,
            vb: b,
            caps,
            fvf,
            n,
            stride,
            locked: AtomicU32::new(0),
        })) as P
    };
    DD_OK
}

unsafe extern "system" fn vb_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, &IID_VB7) || guid_eq(riid, &IID_IUNKNOWN) {
        vb(this).refs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn vb_addref(this: P) -> u32 {
    vb(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn vb_release(this: P) -> u32 {
    let n = vb(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        let ddp = vb(this).dd;
        {
            let _g = dd(ddp as P).guard();
            // SAFETY: allocated by Box in create; last reference.
            drop(unsafe { Box::from_raw(this as *mut Vb7) });
        }
        dd_release(ddp);
    }
    n
}
unsafe extern "system" fn vb_lock(this: P, flags: u32, data: *mut P, size: *mut u32) -> HR {
    if data.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let v = vb(this);
    let _g = dd(v.dd as P).guard();
    let f = flags & (DDLOCK_READONLY | DDLOCK_DISCARDCONTENTS | DDLOCK_NOOVERWRITE);
    // SAFETY: buffer lock; out pointers checked.
    unsafe {
        if v.vb.Lock(0, 0, data, f).is_err() {
            return DDERR_GENERIC;
        }
        if !size.is_null() {
            *size = v.stride * v.n;
        }
    }
    v.locked.store(1, Ordering::Relaxed);
    DD_OK
}
unsafe extern "system" fn vb_unlock(this: P) -> HR {
    let v = vb(this);
    let _g = dd(v.dd as P).guard();
    if v.locked.swap(0, Ordering::Relaxed) == 0 {
        return dderr(2063); // D3DERR_VERTEXBUFFERUNLOCKFAILED
    }
    // SAFETY: buffer call.
    let _ = unsafe { v.vb.Unlock() };
    DD_OK
}
/// D3DVOP_TRANSFORM: ProcessVertices transforms positions (lighting, clipping and extents
/// are not computed: diffuse/specular/texture coordinates are copied when both FVFs have them).
const D3DVOP_TRANSFORM: u32 = 0x1;

unsafe extern "system" fn vb_process(
    this: P,
    op: u32,
    di: u32,
    n: u32,
    src: P,
    si: u32,
    dev: P,
    _f: u32,
) -> HR {
    if src.is_null() || dev.is_null() || op & D3DVOP_TRANSFORM == 0 {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: a COM pointer starts with its vtable pointer.
    let ours = |p: P, vt: *const c_void| unsafe { *(p as *const *const c_void) } == vt;
    if !ours(src, &VB7_VT as *const Vt<9> as *const c_void)
        || !ours(dev, &DEV7_VT as *const Vt<49> as *const c_void)
    {
        return DDERR_INVALIDOBJECT;
    }
    let (dv, sv, d) = (vb(this), vb(src), dev7(dev));
    // destination: transformed positions only (D3DFVF_XYZRHW, or XYZ as the test's quirk)
    let dpos = dv.fvf & 0xe;
    if (dpos != 0x4 && dpos != 0x2)
        || di.checked_add(n).is_none_or(|e| e > dv.n)
        || si.checked_add(n).is_none_or(|e| e > sv.n)
        || std::ptr::eq(dv, sv)
    {
        return DDERR_INVALIDPARAMS;
    }
    let _g = d.enter();
    let mut m = [[[0f32; 4]; 4]; 3];
    let mut vp = D3DVIEWPORT9::default();
    // SAFETY: device calls with out pointers to 16 floats / a viewport.
    unsafe {
        for (k, t) in [256, 2, 3].into_iter().enumerate() {
            let _ = d.dev.GetTransform(
                D3DTRANSFORMSTATETYPE(t),
                &mut m[k] as *mut [[f32; 4]; 4] as *mut windows_numerics::Matrix4x4,
            );
        }
        let _ = d.dev.GetViewport(&mut vp);
    }
    let wvp = rules::mat_mul(&rules::mat_mul(&m[0], &m[1]), &m[2]);
    let view = rules::Viewport7 {
        x: vp.X as f32,
        y: vp.Y as f32,
        w: vp.Width as f32,
        h: vp.Height as f32,
        min_z: vp.MinZ,
        max_z: vp.MaxZ,
    };
    // a code whose parts do not fit its stride (FV-3 item 1's 0x4004 to 0x400E) is refused
    let (Some((spos, sdif, sspec, stex, stexn)), Some((_, ddif, dspec, dtex, dtexn))) =
        (rules::fvf_parts7(sv.fvf), rules::fvf_parts7(dv.fvf))
    else {
        return DDERR_INVALIDPARAMS;
    };
    if spos < 12 {
        return DDERR_INVALIDPARAMS;
    }
    let (ss, ds) = (sv.stride as usize, dv.stride as usize);
    let dlen = ds * dv.n as usize;
    let mut sp: P = null_mut();
    let mut dp: P = null_mut();
    // SAFETY: buffer locks of whole buffers (`n` x stride bytes each, bounds checked above);
    // reads and writes stay inside them.
    unsafe {
        if sv.vb.Lock(0, 0, &mut sp, DDLOCK_READONLY).is_err() {
            return DDERR_GENERIC;
        }
        if dv.vb.Lock(0, 0, &mut dp, 0).is_err() {
            let _ = sv.vb.Unlock();
            return DDERR_GENERIC;
        }
        let (sb, db) = (sp as *const u8, dp as *mut u8);
        let rd = |o: usize| (sb.add(o) as *const f32).read_unaligned();
        for i in 0..n as usize {
            let so = (si as usize + i) * ss;
            let doff = (di as usize + i) * ds;
            let v = rules::transform_vertex([rd(so), rd(so + 4), rd(so + 8)], &wvp, &view);
            // an XYZ destination still gets the RHW written after its position, where the next
            // vertex (or the buffer's end) begins, as Windows does
            let k = if dpos == 0x4 || doff + 16 <= dlen {
                4
            } else {
                3
            };
            for (j, c) in v.iter().take(k).enumerate() {
                (db.add(doff + j * 4) as *mut f32).write_unaligned(*c);
            }
            for (s_off, d_off, len) in [
                (sdif, ddif, 4),
                (sspec, dspec, 4),
                (Some(stex), (dtexn > 0).then_some(dtex), stexn.min(dtexn)),
            ] {
                if let (Some(a), Some(b)) = (s_off, d_off)
                    && len > 0
                {
                    std::ptr::copy_nonoverlapping(
                        sb.add(so + a as usize),
                        db.add(doff + b as usize),
                        len as usize,
                    );
                }
            }
        }
        let _ = dv.vb.Unlock();
        let _ = sv.vb.Unlock();
    }
    DD_OK
}
unsafe extern "system" fn vb_process_strided(
    _this: P,
    _op: u32,
    _di: u32,
    _n: u32,
    _d: P,
    _fvf: u32,
    _dev: P,
    _f: u32,
) -> HR {
    gap!("IDirect3DVertexBuffer7::ProcessVerticesStrided");
    DDERR_UNSUPPORTED
}
unsafe extern "system" fn vb_get_desc(this: P, d: *mut [u32; 4]) -> HR {
    if d.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let v = vb(this);
    // SAFETY: the app's D3DVERTEXBUFFERDESC.
    unsafe {
        if (*d)[0] != 16 {
            return DDERR_INVALIDPARAMS;
        }
        *d = [16, v.caps, v.fvf, v.n];
    }
    DD_OK
}
unsafe extern "system" fn vb_optimize(_this: P, _dev: P, _f: u32) -> HR {
    DD_OK
}

// ------------------------------------------------------------------ IDirect3DDevice7

/// Most indices one indexed draw takes (D3D7 devices report 65535-vertex limits; 16 M indices
/// keeps cap * 2 and pos + n far from overflow).
const MAX_INDICES: u32 = 1 << 24;
/// Largest surface edge (D3D9 caps; bounds every pitch x rows product).
const MAX_SURFACE_DIM: u32 = 16384;

#[derive(Default)]
struct DevState {
    tex: [usize; 8],
    bound: [usize; 8],
    kept: Vec<(u32, u32)>,
    ib: Option<(IDirect3DIndexBuffer9, u32, u32)>,
    blocks: Vec<Option<IDirect3DStateBlock9>>,
    scene: bool,
    recording: bool,
    strided: Vec<u8>,
}

#[repr(C)]
struct Dev7 {
    vt: *const Vt<49>,
    refs: AtomicU32,
    dd: *const DDraw,
    dev: IDirect3DDevice9,
    rt: *mut Surf,
    d: UnsafeCell<DevState>,
}

fn dev7<'a>(p: P) -> &'a Dev7 {
    // SAFETY: a live IDirect3DDevice7 of ours.
    unsafe { &*(p as *const Dev7) }
}

impl Dev7 {
    #[allow(
        clippy::mut_from_ref,
        reason = "guarded by the DirectDraw object's lock"
    )]
    fn ds(&self) -> &mut DevState {
        // SAFETY: only touched under the DirectDraw object's lock.
        unsafe { &mut *self.d.get() }
    }
    /// Lock the DirectDraw object and put the app's state back after blits.
    fn enter(&self) -> Guard<'_> {
        // SAFETY: the device holds a reference on its DirectDraw object.
        let mut g = unsafe { &*self.dd }.guard();
        g.end_blits();
        g
    }
    fn rt(&self) -> &Surf {
        // SAFETY: the device holds a reference on its render target.
        unsafe { &*self.rt }
    }
}

/// The D3D9 texture a D3D7 texture surface samples (uploading it when stale).
fn texture_of(g: &mut DdState, s: &Surf) -> Option<IDirect3DBaseTexture9> {
    ensure_gpu(g, s);
    let st = s.st();
    match st.kind {
        Kind::Target => st.tex.as_ref().and_then(|t| t.cast().ok()),
        _ => {
            let os = tex_owner(s).st();
            if os.is_cube() {
                os.cube.as_ref().and_then(|t| t.cast().ok())
            } else {
                os.tex.as_ref().and_then(|t| t.cast().ok())
            }
        }
    }
}

/// Before a draw or clear: bring the render target and bound textures up to date.
fn prep_draw(g: &mut DdState, d: &Dev7) {
    let rt = d.rt();
    if !rt.st().gpu_ok {
        ensure_gpu(g, rt);
    }
    let ds = d.ds();
    for i in 0..8 {
        let t = ds.tex[i];
        if t == 0 {
            continue;
        }
        // SAFETY: the device holds a reference on bound textures.
        let s = unsafe { &*(t as *const Surf) };
        let st = s.st();
        let fresh = match st.kind {
            Kind::Target => st.gpu_ok,
            _ => {
                let r = tex_owner(s);
                (r.st().tex.is_some() || r.st().cube.is_some())
                    && r.st().tex_key == r.st().ck_src
                    // SAFETY: live chain members.
                    && tex_levels(r).iter().all(|&c| unsafe { (*c).st().gpu_ok })
            }
        };
        if (!fresh || ds.bound[i] == 0)
            && let Some(t9) = texture_of(g, s)
        {
            {
                g.end_blits();
                if ds.bound[i] != t9.as_raw() as usize || !fresh {
                    // SAFETY: device call.
                    unsafe {
                        let _ = d.dev.SetTexture(i as u32, &t9);
                    }
                    ds.bound[i] = t9.as_raw() as usize;
                }
            }
        }
    }
    g.end_blits();
}

fn after_draw(d: &Dev7) {
    count(&C_DRAW, 1);
    d.rt().st().touched_gpu();
}

fn prims(pt: u32, n: u32) -> Option<u32> {
    Some(match pt {
        1 => n,
        2 => n / 2,
        3 => n.saturating_sub(1),
        4 => n / 3,
        5 | 6 => n.saturating_sub(2),
        _ => return None,
    })
}

static DEV7_VT: Vt<49> = vt![
    d7_qi,
    d7_addref,
    d7_release,
    d7_get_caps,
    d7_enum_tex_formats,
    d7_begin_scene,
    d7_end_scene,
    d7_get_d3d,
    d7_set_rt,
    d7_get_rt,
    d7_clear,
    d7_set_transform,
    d7_get_transform,
    d7_set_viewport,
    d7_multiply_transform,
    d7_get_viewport,
    d7_set_material,
    d7_get_material,
    d7_set_light,
    d7_get_light,
    d7_set_rs,
    d7_get_rs,
    d7_begin_sb,
    d7_end_sb,
    d7_preload,
    d7_draw,
    d7_draw_indexed,
    d7_set_clip_status,
    d7_get_clip_status,
    d7_draw_strided,
    d7_draw_indexed_strided,
    d7_draw_vb,
    d7_draw_indexed_vb,
    d7_sphere_vis,
    d7_get_texture,
    d7_set_texture,
    d7_get_tss,
    d7_set_tss,
    d7_validate,
    d7_apply_sb,
    d7_capture_sb,
    d7_delete_sb,
    d7_create_sb,
    d7_load,
    d7_light_enable,
    d7_get_light_enable,
    d7_set_clip_plane,
    d7_get_clip_plane,
    d7_get_info,
];

fn hr9(r: windows_core::Result<()>) -> HR {
    match r {
        Ok(()) => DD_OK,
        Err(e) => e.code().0,
    }
}

unsafe extern "system" fn d7_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, &IID_DEVICE7) || guid_eq(riid, &IID_IUNKNOWN) {
        dev7(this).refs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}
unsafe extern "system" fn d7_addref(this: P) -> u32 {
    dev7(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn d7_release(this: P) -> u32 {
    let d = dev7(this);
    let n = d.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        let ddp = d.dd;
        let mut rel = vec![d.rt];
        {
            let mut g = d.enter();
            if std::ptr::eq(g.dev7, d) {
                g.dev7 = null_mut();
                g.blit.saved = None;
            }
            for i in 0..8 {
                let t = d.ds().tex[i];
                if t != 0 {
                    rel.push(t as *mut Surf);
                    // SAFETY: device call.
                    unsafe {
                        let _ = d.dev.SetTexture(i as u32, None);
                    }
                }
            }
            // SAFETY: allocated by Box in CreateDevice; last reference.
            drop(unsafe { Box::from_raw(this as *mut Dev7) });
        }
        for s in rel {
            s_release(s);
        }
        dd_release(ddp);
    }
    n
}
unsafe extern "system" fn d7_get_caps(this: P, desc: *mut DevDesc7) -> HR {
    if desc.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let _ = this;
    // SAFETY: out checked.
    unsafe { *desc = dev_desc(&IID_TNLHAL_DEVICE) };
    DD_OK
}
unsafe extern "system" fn d7_enum_tex_formats(_this: P, cb: P, ctx: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: LPD3DENUMPIXELFORMATSCALLBACK.
    let f: unsafe extern "system" fn(*mut PixelFormat, P) -> HR =
        unsafe { std::mem::transmute(cb) };
    for t in [
        Fmt::X8R8G8B8,
        Fmt::A8R8G8B8,
        Fmt::R5G6B5,
        Fmt::X1R5G5B5,
        Fmt::A1R5G5B5,
        Fmt::A4R4G4B4,
        Fmt::R8G8B8,
        Fmt::L8,
        Fmt::P8,
        Fmt::Dxt(1),
        Fmt::Dxt(2),
        Fmt::Dxt(3),
        Fmt::Dxt(4),
        Fmt::Dxt(5),
    ] {
        let mut pf = t.pixel_format();
        // SAFETY: app callback.
        if unsafe { f(&mut pf, ctx) } == 0 {
            break;
        }
    }
    DD_OK
}
unsafe extern "system" fn d7_begin_scene(this: P) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    let ds = d.ds();
    if ds.scene {
        return D3DERR_SCENE_IN_SCENE;
    }
    ds.scene = true;
    // SAFETY: device call.
    hr9(unsafe { d.dev.BeginScene() })
}
unsafe extern "system" fn d7_end_scene(this: P) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    let ds = d.ds();
    if !ds.scene {
        return D3DERR_SCENE_NOT_IN_SCENE;
    }
    ds.scene = false;
    // SAFETY: device call.
    hr9(unsafe { d.dev.EndScene() })
}
unsafe extern "system" fn d7_get_d3d(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    dd_addref_if(d.dd, 0);
    // SAFETY: out checked; IDirect3D7 is the second vtable field.
    unsafe { *out = (d.dd as usize + size_of::<usize>()) as P };
    DD_OK
}
unsafe extern "system" fn d7_set_rt(this: P, s: P, _f: u32) -> HR {
    if s.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if foreign_surf(s) {
        return DDERR_INVALIDOBJECT;
    }
    let d = dev7(this);
    let ns = surf(s);
    let old;
    {
        let mut g = d.enter();
        if ns.st().kind != Kind::Target {
            return DDERR_INVALIDCAPS;
        }
        ensure_gpu(&mut g, ns);
        g.end_blits();
        // SAFETY: device calls.
        unsafe {
            let _ = d.dev.SetRenderTarget(0, ns.target_surface().as_ref());
            let _ = d.dev.SetDepthStencilSurface(ns.attached_depth().as_ref());
        }
        s_addref(ns);
        // SAFETY: Dev7 fields are under the lock.
        old = std::mem::replace(unsafe { &mut (*(this as *mut Dev7)).rt }, ns.ptr());
    }
    s_release(old);
    DD_OK
}
unsafe extern "system" fn d7_get_rt(this: P, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    s_addref_if(d.rt, 0);
    // SAFETY: out checked.
    unsafe { *out = d.rt as P };
    DD_OK
}
unsafe extern "system" fn d7_clear(
    this: P,
    n: u32,
    rects: *const D3DRECT,
    flags: u32,
    color: u32,
    z: f32,
    stencil: u32,
) -> HR {
    let d = dev7(this);
    let mut g = d.enter();
    prep_draw(&mut g, d);
    // SAFETY: device call with the app's rects.
    let r = hr9(unsafe { d.dev.Clear(n, rects, flags, color, z, stencil) });
    if flags & 1 != 0 {
        after_draw(d);
    }
    dbgd!(10, "clear flags {flags:#x} color {color:#x} -> {r:#x}");
    r
}
unsafe extern "system" fn d7_set_transform(this: P, t: u32, m: *const [f32; 16]) -> HR {
    let Some(t9) = rules::transform(t) else {
        return DDERR_INVALIDPARAMS;
    };
    if m.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call; D3DMATRIX is 16 floats.
    hr9(unsafe {
        d.dev.SetTransform(
            D3DTRANSFORMSTATETYPE(t9 as i32),
            m as *const windows_numerics::Matrix4x4,
        )
    })
}
unsafe extern "system" fn d7_get_transform(this: P, t: u32, m: *mut [f32; 16]) -> HR {
    let Some(t9) = rules::transform(t) else {
        return DDERR_INVALIDPARAMS;
    };
    if m.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe {
        d.dev.GetTransform(
            D3DTRANSFORMSTATETYPE(t9 as i32),
            m as *mut windows_numerics::Matrix4x4,
        )
    })
}
unsafe extern "system" fn d7_multiply_transform(this: P, t: u32, m: *const [f32; 16]) -> HR {
    let Some(t9) = rules::transform(t) else {
        return DDERR_INVALIDPARAMS;
    };
    if m.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe {
        d.dev.MultiplyTransform(
            D3DTRANSFORMSTATETYPE(t9 as i32),
            m as *const windows_numerics::Matrix4x4,
        )
    })
}
unsafe extern "system" fn d7_set_viewport(this: P, vp: *const D3DVIEWPORT9) -> HR {
    if vp.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: D3DVIEWPORT7 has D3DVIEWPORT9's layout.
    let v = unsafe { *vp };
    let rs = d.rt().st();
    if v.X + v.Width > rs.w || v.Y + v.Height > rs.h {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: device call.
    hr9(unsafe { d.dev.SetViewport(&v) })
}
unsafe extern "system" fn d7_get_viewport(this: P, vp: *mut D3DVIEWPORT9) -> HR {
    if vp.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe { d.dev.GetViewport(vp) })
}
unsafe extern "system" fn d7_set_material(this: P, m: *const D3DMATERIAL9) -> HR {
    if m.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: D3DMATERIAL7 has D3DMATERIAL9's layout.
    hr9(unsafe { d.dev.SetMaterial(m) })
}
unsafe extern "system" fn d7_get_material(this: P, m: *mut D3DMATERIAL9) -> HR {
    if m.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe { d.dev.GetMaterial(m) })
}
unsafe extern "system" fn d7_set_light(this: P, i: u32, l: *const D3DLIGHT9) -> HR {
    if l.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: checked non-null; the app's D3DLIGHT7.
    let lt = unsafe { &*l };
    // D3D7 validates the light type and rejects negative attenuations (NaN passes, as on Windows)
    // (directional lights ignore attenuation)
    if !(1..=3).contains(&lt.Type.0)
        || (lt.Type.0 != 3
            && (lt.Attenuation0 < 0.0 || lt.Attenuation1 < 0.0 || lt.Attenuation2 < 0.0))
    {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: D3DLIGHT7 has D3DLIGHT9's layout.
    hr9(unsafe { d.dev.SetLight(i, l) })
}
unsafe extern "system" fn d7_get_light(this: P, i: u32, l: *mut D3DLIGHT9) -> HR {
    if l.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call. A light never set is DDERR_INVALIDPARAMS in D3D7.
    let r = hr9(unsafe { d.dev.GetLight(i, l) });
    if r < 0 { DDERR_INVALIDPARAMS } else { r }
}
unsafe extern "system" fn d7_set_rs(this: P, s: u32, v: u32) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    dbgd!(300, "rs {s} = {v:#x}");
    // SAFETY: device calls.
    unsafe {
        match rules::render_state(s, v) {
            rules::Rs7::Same(s, v) => hr9(d.dev.SetRenderState(D3DRENDERSTATETYPE(s as i32), v)),
            rules::Rs7::Sampler0(list, n) => {
                for &(st, val) in &list[..n] {
                    let _ = d
                        .dev
                        .SetSamplerState(0, D3DSAMPLERSTATETYPE(st as i32), val);
                }
                DD_OK
            }
            rules::Rs7::DepthBias(b) => hr9(d.dev.SetRenderState(D3DRS_DEPTHBIAS, b)),
            rules::Rs7::Kept => {
                let k = &mut d.ds().kept;
                match k.iter_mut().find(|(a, _)| *a == s) {
                    Some(e) => e.1 = v,
                    None => k.push((s, v)),
                }
                DD_OK
            }
            rules::Rs7::Invalid => DDERR_INVALIDPARAMS,
        }
    }
}
unsafe extern "system" fn d7_get_rs(this: P, s: u32, out: *mut u32) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    let mut v = 0u32;
    // SAFETY: device calls; out checked.
    unsafe {
        let hr = match rules::render_state(s, 0) {
            rules::Rs7::Same(s, _) => {
                hr9(d.dev.GetRenderState(D3DRENDERSTATETYPE(s as i32), &mut v))
            }
            rules::Rs7::Sampler0(list, _) => {
                let r =
                    hr9(d
                        .dev
                        .GetSamplerState(0, D3DSAMPLERSTATETYPE(list[0].0 as i32), &mut v));
                if s == rules::RS_TEXTUREMIN {
                    let mut m = 0;
                    let _ = d.dev.GetSamplerState(0, D3DSAMP_MIPFILTER, &mut m);
                    v = match (v, m) {
                        (2, 0) => 2,
                        (1, 1) => 3,
                        (2, 1) => 4,
                        (1, 2) => 5,
                        (2, 2) => 6,
                        _ => 1,
                    };
                } else if s == rules::RS_TEXTUREMAG {
                    v = if v == 2 { 2 } else { 1 };
                }
                r
            }
            rules::Rs7::DepthBias(_) => {
                let r = hr9(d.dev.GetRenderState(D3DRS_DEPTHBIAS, &mut v));
                v = vmmate_d3d9::d3d8::zbias_from_depth_bias(v);
                r
            }
            rules::Rs7::Kept => {
                v = d.ds().kept.iter().find(|(a, _)| *a == s).map_or(0, |e| e.1);
                DD_OK
            }
            rules::Rs7::Invalid => return DDERR_INVALIDPARAMS,
        };
        *out = v;
        hr
    }
}
unsafe extern "system" fn d7_begin_sb(this: P) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    if d.ds().recording {
        return D3DERR_INBEGINSTATEBLOCK;
    }
    d.ds().recording = true;
    // SAFETY: device call.
    hr9(unsafe { d.dev.BeginStateBlock() })
}
unsafe extern "system" fn d7_end_sb(this: P, h: *mut u32) -> HR {
    if h.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    let ds = d.ds();
    if !ds.recording {
        return D3DERR_NOTINBEGINSTATEBLOCK;
    }
    ds.recording = false;
    // SAFETY: device call; out checked.
    unsafe {
        match d.dev.EndStateBlock() {
            Ok(sb) => {
                ds.blocks.push(Some(sb));
                *h = ds.blocks.len() as u32;
                DD_OK
            }
            Err(e) => {
                *h = 0;
                e.code().0
            }
        }
    }
}
fn block(d: &Dev7, h: u32) -> Option<IDirect3DStateBlock9> {
    d.ds()
        .blocks
        .get((h as usize).wrapping_sub(1))
        .cloned()
        .flatten()
}
unsafe extern "system" fn d7_apply_sb(this: P, h: u32) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    if d.ds().recording {
        return D3DERR_INBEGINSTATEBLOCK;
    }
    let Some(sb) = block(d, h) else {
        return D3DERR_INVALIDSTATEBLOCK;
    };
    d.ds().bound = [usize::MAX; 8];
    // SAFETY: state block call.
    hr9(unsafe { sb.Apply() })
}
unsafe extern "system" fn d7_capture_sb(this: P, h: u32) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    if d.ds().recording {
        return D3DERR_INBEGINSTATEBLOCK;
    }
    let Some(sb) = block(d, h) else {
        return D3DERR_INVALIDSTATEBLOCK;
    };
    // SAFETY: state block call.
    hr9(unsafe { sb.Capture() })
}
unsafe extern "system" fn d7_delete_sb(this: P, h: u32) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    if d.ds().recording {
        return D3DERR_INBEGINSTATEBLOCK;
    }
    match d.ds().blocks.get_mut((h as usize).wrapping_sub(1)) {
        Some(b @ Some(_)) => {
            *b = None;
            DD_OK
        }
        _ => D3DERR_INVALIDSTATEBLOCK,
    }
}
unsafe extern "system" fn d7_create_sb(this: P, t: u32, h: *mut u32) -> HR {
    if h.is_null() || !(1..=3).contains(&t) {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    if d.ds().recording {
        return D3DERR_INBEGINSTATEBLOCK;
    }
    // SAFETY: device call; out checked.
    unsafe {
        match d.dev.CreateStateBlock(D3DSTATEBLOCKTYPE(t as i32)) {
            Ok(sb) => {
                d.ds().blocks.push(Some(sb));
                *h = d.ds().blocks.len() as u32;
                DD_OK
            }
            Err(e) => e.code().0,
        }
    }
}
unsafe extern "system" fn d7_preload(this: P, s: P) -> HR {
    if s.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if foreign_surf(s) {
        return DDERR_INVALIDOBJECT;
    }
    let d = dev7(this);
    let mut g = d.enter();
    ensure_gpu(&mut g, surf(s));
    g.end_blits();
    DD_OK
}
unsafe extern "system" fn d7_draw(
    this: P,
    pt: u32,
    fvf: u32,
    v: *const c_void,
    n: u32,
    _f: u32,
) -> HR {
    let Some(p) = prims(pt, n) else {
        return DDERR_INVALIDPARAMS;
    };
    if v.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let mut g = d.enter();
    if p == 0 {
        return DD_OK;
    }
    prep_draw(&mut g, d);
    dbgd!(50, "draw pt {pt} fvf {fvf:#x} n {n}");
    // SAFETY: device calls with the app's vertices.
    let r = unsafe {
        let _ = d.dev.SetFVF(fvf);
        hr9(d
            .dev
            .DrawPrimitiveUP(D3DPRIMITIVETYPE(pt as i32), p, v, rules::fvf_stride7(fvf)))
    };
    after_draw(d);
    r
}
unsafe extern "system" fn d7_draw_indexed(
    this: P,
    pt: u32,
    fvf: u32,
    v: *const c_void,
    nv: u32,
    idx: *const u16,
    ni: u32,
    _f: u32,
) -> HR {
    let Some(p) = prims(pt, ni) else {
        return DDERR_INVALIDPARAMS;
    };
    if v.is_null() || idx.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let mut g = d.enter();
    if p == 0 || nv == 0 {
        return DD_OK;
    }
    prep_draw(&mut g, d);
    dbgd!(50, "draw indexed pt {pt} fvf {fvf:#x} nv {nv} ni {ni}");
    // SAFETY: device calls with the app's data.
    let r = unsafe {
        let _ = d.dev.SetFVF(fvf);
        hr9(d.dev.DrawIndexedPrimitiveUP(
            D3DPRIMITIVETYPE(pt as i32),
            0,
            nv,
            p,
            idx as *const c_void,
            D3DFMT_INDEX16,
            v,
            rules::fvf_stride7(fvf),
        ))
    };
    after_draw(d);
    r
}
unsafe extern "system" fn d7_set_clip_status(_this: P, _cs: P) -> HR {
    DD_OK
}
unsafe extern "system" fn d7_get_clip_status(_this: P, cs: *mut [u32; 6]) -> HR {
    if cs.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: the app's D3DCLIPSTATUS (6 dwords).
    unsafe { *cs = [0; 6] };
    DD_OK
}

/// D3DDRAWPRIMITIVESTRIDEDDATA entry.
#[repr(C)]
#[derive(Clone, Copy)]
struct PtrStride {
    p: *const u8,
    stride: u32,
}

/// Interleave strided vertex data into `out` in FVF order.
fn gather(fvf: u32, data: &[PtrStride; 12], n: u32, out: &mut Vec<u8>) {
    let pos = match fvf & 0xe {
        0x2 => 12,
        0x4 => 16,
        x => 12 + 4 * ((x >> 1) as usize - 2),
    };
    let mut parts: Vec<(usize, usize)> = vec![(0, pos)];
    if fvf & 0x10 != 0 {
        parts.push((1, 12));
    }
    if fvf & 0x40 != 0 {
        parts.push((2, 4));
    }
    if fvf & 0x80 != 0 {
        parts.push((3, 4));
    }
    let ntex = ((fvf >> 8) & 0xf) as usize;
    for t in 0..ntex.min(8) {
        let sz = match (fvf >> (16 + 2 * t)) & 3 {
            0 => 8,
            1 => 12,
            2 => 16,
            _ => 4,
        };
        parts.push((4 + t, sz));
    }
    out.clear();
    for i in 0..n as usize {
        for &(e, sz) in &parts {
            let d = data[e];
            if d.p.is_null() {
                out.extend(std::iter::repeat_n(0u8, sz));
                continue;
            }
            // SAFETY: the app's stream of `n` elements at `stride`.
            unsafe {
                out.extend_from_slice(std::slice::from_raw_parts(
                    d.p.add(i * d.stride as usize),
                    sz,
                ))
            };
        }
    }
}

unsafe extern "system" fn d7_draw_strided(
    this: P,
    pt: u32,
    fvf: u32,
    data: *const [PtrStride; 12],
    n: u32,
    f: u32,
) -> HR {
    if data.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let mut buf = {
        let _g = d.enter();
        std::mem::take(&mut d.ds().strided)
    };
    // SAFETY: the app's strided data.
    gather(fvf, unsafe { &*data }, n, &mut buf);
    // SAFETY: re-enters with the gathered vertices.
    let r = unsafe { d7_draw(this, pt, fvf, buf.as_ptr() as *const c_void, n, f) };
    let _g = d.enter();
    d.ds().strided = buf;
    r
}
unsafe extern "system" fn d7_draw_indexed_strided(
    this: P,
    pt: u32,
    fvf: u32,
    data: *const [PtrStride; 12],
    nv: u32,
    idx: *const u16,
    ni: u32,
    f: u32,
) -> HR {
    if data.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let mut buf = {
        let _g = d.enter();
        std::mem::take(&mut d.ds().strided)
    };
    // SAFETY: the app's strided data.
    gather(fvf, unsafe { &*data }, nv, &mut buf);
    // SAFETY: re-enters with the gathered vertices.
    let r =
        unsafe { d7_draw_indexed(this, pt, fvf, buf.as_ptr() as *const c_void, nv, idx, ni, f) };
    let _g = d.enter();
    d.ds().strided = buf;
    r
}
unsafe extern "system" fn d7_draw_vb(this: P, pt: u32, b: P, start: u32, n: u32, _f: u32) -> HR {
    let Some(p) = prims(pt, n) else {
        return DDERR_INVALIDPARAMS;
    };
    if b.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let v = vb(b);
    let mut g = d.enter();
    if p == 0 {
        return DD_OK;
    }
    prep_draw(&mut g, d);
    dbgd!(50, "draw vb pt {pt} fvf {:#x} start {start} n {n}", v.fvf);
    // SAFETY: device calls.
    let r = unsafe {
        let _ = d.dev.SetFVF(v.fvf);
        let _ = d.dev.SetStreamSource(0, &v.vb, 0, v.stride);
        hr9(d.dev.DrawPrimitive(D3DPRIMITIVETYPE(pt as i32), start, p))
    };
    after_draw(d);
    r
}
unsafe extern "system" fn d7_draw_indexed_vb(
    this: P,
    pt: u32,
    b: P,
    start: u32,
    nv: u32,
    idx: *const u16,
    ni: u32,
    _f: u32,
) -> HR {
    let Some(p) = prims(pt, ni) else {
        return DDERR_INVALIDPARAMS;
    };
    if b.is_null() || idx.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let v = vb(b);
    let mut g = d.enter();
    if p == 0 || nv == 0 {
        return DD_OK;
    }
    // review finding 4: bounded index counts keep the ring arithmetic in range
    if ni > MAX_INDICES {
        return DDERR_INVALIDPARAMS;
    }
    prep_draw(&mut g, d);
    let ds = d.ds();
    // indices go through a ring of a dynamic index buffer
    let need = ni.max(1);
    if ds.ib.as_ref().is_none_or(|(_, cap, _)| *cap < need) {
        let cap = need.max(1 << 16).next_power_of_two();
        let mut ib = None;
        // SAFETY: device call.
        unsafe {
            let _ = d.dev.CreateIndexBuffer(
                cap * 2,
                (D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY) as u32,
                D3DFMT_INDEX16,
                D3DPOOL_DEFAULT,
                &mut ib,
                null_mut(),
            );
        }
        let Some(ib) = ib else {
            return DDERR_OUTOFMEMORY;
        };
        ds.ib = Some((ib, cap, cap));
    }
    let Some((ib, cap, pos)) = ds.ib.as_mut() else {
        return DDERR_GENERIC;
    };
    let (off, flags) = if *pos + ni > *cap {
        (0, DDLOCK_DISCARDCONTENTS)
    } else {
        (*pos, DDLOCK_NOOVERWRITE)
    };
    let mut ptr: P = null_mut();
    // SAFETY: buffer lock of `ni` indices inside the buffer; copy from the app's array.
    let r = unsafe {
        if ib.Lock(off * 2, ni * 2, &mut ptr, flags).is_err() {
            return DDERR_GENERIC;
        }
        std::ptr::copy_nonoverlapping(idx, ptr as *mut u16, ni as usize);
        let _ = ib.Unlock();
        *pos = off + ni;
        let _ = d.dev.SetFVF(v.fvf);
        let _ = d.dev.SetStreamSource(0, &v.vb, 0, v.stride);
        let _ = d.dev.SetIndices(&*ib);
        hr9(d
            .dev
            .DrawIndexedPrimitive(D3DPRIMITIVETYPE(pt as i32), start as i32, 0, nv, off, p))
    };
    dbgd!(
        50,
        "draw indexed vb pt {pt} fvf {:#x} start {start} nv {nv} ni {ni} -> {r:#x}",
        v.fvf
    );
    after_draw(d);
    r
}
unsafe extern "system" fn d7_sphere_vis(
    _this: P,
    _c: P,
    _r: P,
    _n: u32,
    _f: u32,
    _out: *mut u32,
) -> HR {
    gap!("IDirect3DDevice7::ComputeSphereVisibility");
    DDERR_UNSUPPORTED
}
unsafe extern "system" fn d7_get_texture(this: P, stage: u32, out: *mut P) -> HR {
    if out.is_null() || stage >= 8 {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    let t = d.ds().tex[stage as usize];
    if t != 0 {
        s_addref_if(t as *const Surf, 0);
    }
    // SAFETY: out checked.
    unsafe { *out = t as P };
    DD_OK
}
unsafe extern "system" fn d7_set_texture(this: P, stage: u32, s: P) -> HR {
    if stage >= 8 {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let old;
    {
        let mut g = d.enter();
        let ds = d.ds();
        if ds.tex[stage as usize] == s as usize {
            return DD_OK;
        }
        let t9 = if s.is_null() {
            None
        } else {
            if foreign_surf(s) {
                return DDERR_INVALIDOBJECT;
            }
            let ns = surf(s);
            if ns.st().desc.caps.caps & rules::DDSCAPS_TEXTURE == 0 && ns.st().kind != Kind::Target
            {
                return DDERR_INVALIDPARAMS;
            }
            s_addref(ns);
            texture_of(&mut g, ns)
        };
        g.end_blits();
        // SAFETY: device call.
        unsafe {
            let _ = d.dev.SetTexture(stage, t9.as_ref());
        }
        ds.bound[stage as usize] = t9.as_ref().map_or(0, |t| t.as_raw() as usize);
        old = std::mem::replace(&mut ds.tex[stage as usize], s as usize);
    }
    if old != 0 {
        s_release(old as *mut Surf);
    }
    DD_OK
}
unsafe extern "system" fn d7_get_tss(this: P, stage: u32, s: u32, out: *mut u32) -> HR {
    if out.is_null() || stage >= 8 {
        return DDERR_INVALIDPARAMS;
    }
    let Some((tss, _)) = rules::stage_state(s, 0) else {
        return DDERR_INVALIDPARAMS;
    };
    let d = dev7(this);
    let _g = d.enter();
    let mut v = 0;
    // SAFETY: device calls; out checked.
    unsafe {
        let r = match tss {
            vmmate_d3d9::d3d8::Tss::Stage(x) => {
                hr9(d
                    .dev
                    .GetTextureStageState(stage, D3DTEXTURESTAGESTATETYPE(x as i32), &mut v))
            }
            vmmate_d3d9::d3d8::Tss::Sampler(x) => {
                let r = hr9(d
                    .dev
                    .GetSamplerState(stage, D3DSAMPLERSTATETYPE(x as i32), &mut v));
                v = rules::stage_filter_back(s, v);
                r
            }
        };
        *out = v;
        r
    }
}
unsafe extern "system" fn d7_set_tss(this: P, stage: u32, s: u32, v: u32) -> HR {
    if stage >= 8 {
        return DDERR_INVALIDPARAMS;
    }
    let Some((tss, v9)) = rules::stage_state(s, v) else {
        return DDERR_INVALIDPARAMS;
    };
    let d = dev7(this);
    let _g = d.enter();
    dbgd!(200, "tss {stage}.{s} = {v:#x}");
    // SAFETY: device calls.
    unsafe {
        match tss {
            vmmate_d3d9::d3d8::Tss::Stage(x) => {
                hr9(d
                    .dev
                    .SetTextureStageState(stage, D3DTEXTURESTAGESTATETYPE(x as i32), v9))
            }
            vmmate_d3d9::d3d8::Tss::Sampler(x) => {
                if s == 12 {
                    let _ = d.dev.SetSamplerState(stage, D3DSAMP_ADDRESSV, v9);
                }
                hr9(d
                    .dev
                    .SetSamplerState(stage, D3DSAMPLERSTATETYPE(x as i32), v9))
            }
        }
    }
}
unsafe extern "system" fn d7_validate(this: P, passes: *mut u32) -> HR {
    let d = dev7(this);
    let mut g = d.enter();
    prep_draw(&mut g, d);
    let mut n = 0;
    // SAFETY: device call.
    let r = hr9(unsafe { d.dev.ValidateDevice(&mut n) });
    if !passes.is_null() {
        // SAFETY: the app's output.
        unsafe { *passes = n.max(1) };
    }
    r
}
unsafe extern "system" fn d7_load(
    this: P,
    dst: P,
    pt: *const POINT,
    src: P,
    r: *const RECT,
    flags: u32,
) -> HR {
    if dst.is_null() || src.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if foreign_surf(dst) || foreign_surf(src) {
        return DDERR_INVALIDOBJECT;
    }
    let d = dev7(this);
    let mut g = d.enter();
    let (ds, ss) = (surf(dst), surf(src));
    let sr = rect_of(r).unwrap_or(ss.st().rect());
    // SAFETY: the app's point when given.
    let p = unsafe { pt.as_ref() }.copied().unwrap_or_default();
    let dr = Rect {
        l: p.x,
        t: p.y,
        r: p.x + sr.w(),
        b: p.y + sr.h(),
    };
    let full = sr == ss.st().rect() && dr == ds.st().rect();
    let (dc, sc) = (&ds.st().chain, &ss.st().chain);
    let pairs = match rules::load_pairs(
        cube_faces(ds.st()),
        cube_faces(ss.st()),
        dc.len(),
        sc.len(),
        full,
        flags,
    ) {
        Some(p) => p,
        None => return DDERR_INVALIDPARAMS,
    };
    let pairs: Vec<(*mut Surf, *mut Surf, bool)> = pairs
        .into_iter()
        .map(|(a, b, top)| {
            (
                a.map_or(ds.ptr(), |i| dc[i]),
                b.map_or(ss.ptr(), |i| sc[i]),
                top,
            )
        })
        .collect();
    for (a, b, top) in pairs {
        // SAFETY: live chain members.
        let (a, b) = unsafe { (&*a, &*b) };
        let (sr, dr) = if top {
            (sr, dr)
        } else {
            (b.st().rect(), a.st().rect())
        };
        if !sr.inside(b.st().w, b.st().h) || !dr.inside(a.st().w, a.st().h) {
            return DDERR_INVALIDPARAMS;
        }
        let hr = blit(&mut g, a, Some(dr), Some(b), Some(sr), 0, None, None, true);
        if hr < 0 {
            return hr;
        }
    }
    g.end_blits();
    DD_OK
}
unsafe extern "system" fn d7_light_enable(this: P, i: u32, on: i32) -> HR {
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe { d.dev.LightEnable(i, on != 0) })
}
unsafe extern "system" fn d7_get_light_enable(this: P, i: u32, out: *mut i32) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    let mut b = windows_core::BOOL(0);
    // SAFETY: device call; out checked.
    unsafe {
        let r = hr9(d.dev.GetLightEnable(i, &mut b));
        if r < 0 {
            return DDERR_INVALIDPARAMS;
        }
        *out = b.0;
        r
    }
}
unsafe extern "system" fn d7_set_clip_plane(this: P, i: u32, p: *const f32) -> HR {
    if p.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe { d.dev.SetClipPlane(i, p) })
}
unsafe extern "system" fn d7_get_clip_plane(this: P, i: u32, p: *mut f32) -> HR {
    if p.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let d = dev7(this);
    let _g = d.enter();
    // SAFETY: device call.
    hr9(unsafe { d.dev.GetClipPlane(i, p) })
}
unsafe extern "system" fn d7_get_info(_this: P, _id: u32, _info: P, _size: u32) -> HR {
    S_FALSE
}

// ------------------------------------------------------------------ IDirectDraw / IDirectDrawSurface (version 1)
//
// The version-1 interfaces are a third vtable on the same objects: each method converts
// IDirectDrawSurface pointers and DDSURFACEDESC (108 bytes, one-dword caps) to the
// version-7 forms and calls the version-7 method. One reference count per object.

const IID_DD1: GUID = GUID::from_u128(0x6c14db80_a733_11ce_a521_0020af0be560);
const IID_SURF1: GUID = GUID::from_u128(0x6c14db81_a733_11ce_a521_0020af0be560);
const IID_DD2: GUID = GUID::from_u128(0xb3a6f3e0_2b43_11cf_a2de_00aa00b93356);
const IID_DD4: GUID = GUID::from_u128(0x9c59509a_39bd_11d1_8c4a_00c04fd930c5);
const IID_SURF2: GUID = GUID::from_u128(0x57805885_6eec_11cf_9441_a82303c10e27);
const IID_SURF3: GUID = GUID::from_u128(0xda044e00_69b2_11d0_a1d5_00aa00b8dfbb);
const IID_SURF4: GUID = GUID::from_u128(0x0b2b8630_ad35_11d0_8ea6_00609797ea5b);

/// DDSURFACEDESC (108 bytes on i386).
#[repr(C)]
#[derive(Clone, Copy)]
struct Desc1 {
    size: u32,
    flags: u32,
    height: u32,
    width: u32,
    pitch: i32,
    back_count: u32,
    mip_count: u32,
    alpha_depth: u32,
    reserved: u32,
    surface: P,
    ck_dest_overlay: CKey,
    ck_dest_blt: CKey,
    ck_src_overlay: CKey,
    ck_src_blt: CKey,
    pf: PixelFormat,
    caps: u32,
}

fn desc2_of(d: &Desc1) -> Desc2 {
    let mut o = Desc2 {
        size: size_of::<Desc2>() as u32,
        flags: d.flags,
        height: d.height,
        width: d.width,
        pitch: d.pitch,
        back_count: d.back_count,
        mip_count: d.mip_count,
        alpha_depth: d.alpha_depth,
        reserved: d.reserved,
        surface: d.surface,
        ck_dest_overlay: d.ck_dest_overlay,
        ck_dest_blt: d.ck_dest_blt,
        ck_src_overlay: d.ck_src_overlay,
        ck_src_blt: d.ck_src_blt,
        pf: d.pf,
        caps: Caps2 {
            caps: d.caps,
            ..Default::default()
        },
        stage: 0,
    };
    // DDSD_ZBUFFERBITDEPTH: the depth in the mip-count union
    if d.flags & rules::DDSD_ZBUFFERBITDEPTH != 0 && d.flags & rules::DDSD_PIXELFORMAT == 0 {
        o.flags = (o.flags & !rules::DDSD_ZBUFFERBITDEPTH) | rules::DDSD_PIXELFORMAT;
        o.pf = Fmt::Depth(d.mip_count.clamp(16, 32) as u8, 0).pixel_format();
        o.mip_count = 0;
    }
    o
}

fn desc1_of(d: &Desc2) -> Desc1 {
    Desc1 {
        size: size_of::<Desc1>() as u32,
        flags: d.flags,
        height: d.height,
        width: d.width,
        pitch: d.pitch,
        back_count: d.back_count,
        mip_count: d.mip_count,
        alpha_depth: d.alpha_depth,
        reserved: d.reserved,
        surface: d.surface,
        ck_dest_overlay: d.ck_dest_overlay,
        ck_dest_blt: d.ck_dest_blt,
        ck_src_overlay: d.ck_src_overlay,
        ck_src_blt: d.ck_src_blt,
        pf: d.pf,
        caps: d.caps.caps,
    }
}

const PTR: usize = size_of::<usize>();

// Interface pointers of older versions are further vtable fields of the same objects, K pointers
// in: DDraw 2 = IDirectDraw, 3 = IDirectDraw2, 4 = IDirectDraw4; Surf 2 = IDirectDrawSurface,
// 3 = IDirectDrawSurface2, 4 = IDirectDrawSurface3, 5 = IDirectDrawSurface4.

/// The IDirectDraw7 pointer of the version-K pointer `p`, and back.
fn dd7_of<const K: usize>(p: P) -> P {
    (p as usize - K * PTR) as P
}
fn ddv_of7<const K: usize>(p: P) -> P {
    if p.is_null() {
        p
    } else {
        (p as usize + K * PTR) as P
    }
}
/// The IDirectDrawSurface7 pointer of the version-K pointer `p`, and back.
fn s7_of<const K: usize>(p: P) -> P {
    if p.is_null() {
        p
    } else {
        (p as usize - K * PTR) as P
    }
}
fn sv_of7<const K: usize>(p: P) -> P {
    if p.is_null() {
        p
    } else {
        (p as usize + K * PTR) as P
    }
}
fn dd_iid(k: usize) -> &'static GUID {
    match k {
        2 => &IID_DD1,
        3 => &IID_DD2,
        _ => &IID_DD4,
    }
}
fn surf_iid(k: usize) -> &'static GUID {
    match k {
        2 => &IID_SURF1,
        3 => &IID_SURF2,
        4 => &IID_SURF3,
        _ => &IID_SURF4,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DirectDrawCreate(guid: *const GUID, out: *mut P, outer: P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if use_wine() || (guid as usize > 2 && !guid.is_null()) {
        log_line("ddraw: using Wine's ddraw (DirectDrawCreate)");
        // SAFETY: Wine's export with this signature.
        return unsafe {
            match wine_ddraw().and_then(|m| GetProcAddress(m, s!("DirectDrawCreate"))) {
                Some(p) => std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(*const GUID, *mut P, P) -> HR,
                >(p)(guid, out, outer),
                None => DDERR_GENERIC,
            }
        };
    }
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32;
    }
    log_line("ddraw: vmmate DirectDraw (IDirectDraw) on Direct3D 9 (Metal)");
    // SAFETY: out checked non-null.
    unsafe { *out = ddv_of7::<2>(DDraw::new(2) as P) };
    DD_OK
}

static DD1_VT: Vt<23> = vt![
    dd1_qi::<2>,
    dd1_addref::<2>,
    dd1_release::<2>,
    dd1_compact::<2>,
    dd1_create_clipper::<2>,
    dd1_create_palette::<2>,
    dd1_create_surface::<2>,
    dd1_duplicate::<2>,
    dd1_enum_modes::<2>,
    dd1_enum_surfaces::<2>,
    dd1_flip_to_gdi::<2>,
    dd1_get_caps::<2>,
    dd1_get_display_mode::<2>,
    dd1_get_fourcc::<2>,
    dd1_get_gdi_surface::<2>,
    dd1_get_monitor_freq::<2>,
    dd1_get_scan_line::<2>,
    dd1_get_vblank_status::<2>,
    dd1_initialize::<2>,
    dd1_restore_display_mode::<2>,
    dd1_set_coop::<2>,
    dd1_set_display_mode::<2>,
    dd1_wait_vblank::<2>,
];

static DD2_VT: Vt<24> = vt![
    dd1_qi::<3>,
    dd1_addref::<3>,
    dd1_release::<3>,
    dd1_compact::<3>,
    dd1_create_clipper::<3>,
    dd1_create_palette::<3>,
    dd1_create_surface::<3>,
    dd1_duplicate::<3>,
    dd1_enum_modes::<3>,
    dd1_enum_surfaces::<3>,
    dd1_flip_to_gdi::<3>,
    dd1_get_caps::<3>,
    dd1_get_display_mode::<3>,
    dd1_get_fourcc::<3>,
    dd1_get_gdi_surface::<3>,
    dd1_get_monitor_freq::<3>,
    dd1_get_scan_line::<3>,
    dd1_get_vblank_status::<3>,
    dd1_initialize::<3>,
    dd1_restore_display_mode::<3>,
    dd1_set_coop::<3>,
    dd2_set_display_mode::<3>,
    dd1_wait_vblank::<3>,
    dd2_get_vidmem::<3>,
];

unsafe extern "system" fn dd1_qi<const K: usize>(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, dd_iid(K)) {
        dd_addref_if(dd7_of::<K>(this) as *const DDraw, K);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: same object.
    unsafe { dd_qi(dd7_of::<K>(this), riid, out) }
}
unsafe extern "system" fn dd1_addref<const K: usize>(this: P) -> u32 {
    dd_addref_if(dd7_of::<K>(this) as *const DDraw, K)
}
unsafe extern "system" fn dd1_release<const K: usize>(this: P) -> u32 {
    dd_release_if(dd7_of::<K>(this) as *const DDraw, K)
}
unsafe extern "system" fn dd1_compact<const K: usize>(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn dd1_create_clipper<const K: usize>(
    this: P,
    f: u32,
    out: *mut P,
    outer: P,
) -> HR {
    // SAFETY: same contract.
    unsafe { dd_create_clipper(dd7_of::<K>(this), f, out, outer) }
}
unsafe extern "system" fn dd1_create_palette<const K: usize>(
    this: P,
    f: u32,
    e: *const u32,
    out: *mut P,
    outer: P,
) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_create_palette(dd7_of::<K>(this), f, e, out, outer) };
    if hr >= 0 {
        // SAFETY: out set by the call.
        unsafe { pal_created_as(*out, None) };
    }
    hr
}

/// A palette made through IDirectDraw4 (`Some(D4)`) or IDirectDraw/2 (`None`): its visible
/// IDirectDraw7 reference moves to that interface or becomes an internal hold.
fn pal_created_as(p: P, ddk: Option<usize>) {
    // SAFETY: a palette the caller just created and holds.
    let pal = unsafe { &*(p as *const Pal) };
    if pal.dd_view.swap(ddk.unwrap_or(NO_VIEW), Ordering::AcqRel) == 0 {
        dd_move_if(pal.dd, 0, ddk);
    }
}
unsafe extern "system" fn dd1_create_surface<const K: usize>(
    this: P,
    d: *const Desc1,
    out: *mut P,
    outer: P,
) -> HR {
    if out.is_null() || d.is_null() || !writable_ptr(out) {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: out checked.
    unsafe { *out = null_mut() };
    if !outer.is_null() {
        return 0x8004_0110_u32 as i32;
    }
    // SAFETY: the app's DDSURFACEDESC.
    let d = unsafe { &*d };
    if d.size as usize != size_of::<Desc1>() {
        return DDERR_INVALIDPARAMS;
    }
    let d2 = desc2_of(d);
    let mut s: P = null_mut();
    let hr = create_surface(dd7_of::<K>(this), &d2, &mut s);
    if hr >= 0 {
        // IDirectDraw/IDirectDraw2 surfaces count on IDirectDrawSurface and hold no visible
        // DirectDraw reference (Windows; d3d9-tables.md section U).
        s_created_as(s, 2, None);
        // SAFETY: out checked.
        unsafe { *out = sv_of7::<2>(s) };
    }
    hr
}
unsafe extern "system" fn dd1_duplicate<const K: usize>(_this: P, _s: P, _out: *mut P) -> HR {
    dderr(222)
}

struct EnumCtx1 {
    cb: unsafe extern "system" fn(*mut Desc1, P) -> HR,
    ctx: P,
}
unsafe extern "system" fn enum_modes1(d: *mut Desc2, ctx: P) -> HR {
    // SAFETY: our own context and descriptor.
    unsafe {
        let c = &*(ctx as *const EnumCtx1);
        let mut d1 = desc1_of(&*d);
        (c.cb)(&mut d1, c.ctx)
    }
}
unsafe extern "system" fn dd1_enum_modes<const K: usize>(
    this: P,
    flags: u32,
    filter: *const Desc1,
    ctx: P,
    cb: P,
) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let c = EnumCtx1 {
        // SAFETY: LPDDENUMMODESCALLBACK (DDSURFACEDESC*, context).
        cb: unsafe { std::mem::transmute::<P, unsafe extern "system" fn(*mut Desc1, P) -> HR>(cb) },
        ctx,
    };
    // SAFETY: the app's filter when given.
    let f2 = unsafe { filter.as_ref() }.map(desc2_of);
    let fp = f2.as_ref().map_or(null(), |f| f as *const Desc2);
    // SAFETY: same contract with our trampoline.
    unsafe {
        dd_enum_display_modes(
            dd7_of::<K>(this),
            flags,
            fp,
            &c as *const EnumCtx1 as P,
            enum_modes1 as *const () as P,
        )
    }
}
unsafe extern "system" fn dd1_enum_surfaces<const K: usize>(
    this: P,
    flags: u32,
    d: *const Desc1,
    ctx: P,
    cb: P,
) -> HR {
    // SAFETY: the app's DDSURFACEDESC when given.
    let filter = unsafe { d.as_ref() }.map(desc2_of);
    // SAFETY: LPDDENUMSURFACESCALLBACK (IDirectDrawSurface, DDSURFACEDESC*, context).
    let f: Option<unsafe extern "system" fn(P, *mut Desc1, P) -> HR> =
        (!cb.is_null()).then(|| unsafe { std::mem::transmute(cb) });
    enum_surfaces(dd7_of::<K>(this), flags, filter, f.is_some(), |p, d| {
        let mut d1 = desc1_of(d);
        match f {
            // SAFETY: app callback; it owns the reference (the v1 view of the surface).
            Some(f) => unsafe {
                s_move_if(p as P, 2);
                f(sv_of7::<2>(p as P), &mut d1, ctx)
            },
            None => 0,
        }
    })
}
unsafe extern "system" fn dd1_flip_to_gdi<const K: usize>(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn dd1_get_caps<const K: usize>(this: P, a: *mut u32, b: *mut u32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_get_caps(dd7_of::<K>(this), a, b) }
}
unsafe extern "system" fn dd1_get_display_mode<const K: usize>(this: P, d: *mut Desc1) -> HR {
    // SAFETY: the app's DDSURFACEDESC when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc1>() {
        return DDERR_INVALIDPARAMS;
    }
    let mut d2 = Desc2 {
        size: size_of::<Desc2>() as u32,
        ..Default::default()
    };
    // SAFETY: our descriptor.
    let hr = unsafe { dd_get_display_mode(dd7_of::<K>(this), &mut d2) };
    // SAFETY: checked above.
    unsafe { *d = desc1_of(&d2) };
    hr
}
unsafe extern "system" fn dd1_get_fourcc<const K: usize>(this: P, n: *mut u32, c: *mut u32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_get_fourcc(dd7_of::<K>(this), n, c) }
}
unsafe extern "system" fn dd1_get_gdi_surface<const K: usize>(this: P, out: *mut P) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_get_gdi_surface(dd7_of::<K>(this), out) };
    if hr >= 0 {
        // SAFETY: out set by the call (a view-0 reference, moved to IDirectDrawSurface).
        unsafe {
            s_move_if(*out, 2);
            *out = sv_of7::<2>(*out);
        }
    }
    hr
}
unsafe extern "system" fn dd1_get_monitor_freq<const K: usize>(this: P, f: *mut u32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_get_monitor_freq(dd7_of::<K>(this), f) }
}
unsafe extern "system" fn dd1_get_scan_line<const K: usize>(this: P, l: *mut u32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_get_scan_line(dd7_of::<K>(this), l) }
}
unsafe extern "system" fn dd1_get_vblank_status<const K: usize>(this: P, b: *mut i32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_get_vblank_status(dd7_of::<K>(this), b) }
}
unsafe extern "system" fn dd1_initialize<const K: usize>(_this: P, _g: *const GUID) -> HR {
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn dd1_restore_display_mode<const K: usize>(this: P) -> HR {
    // SAFETY: same contract.
    unsafe { dd_restore_display_mode(dd7_of::<K>(this)) }
}
unsafe extern "system" fn dd1_set_coop<const K: usize>(this: P, h: HWND, f: u32) -> HR {
    // SAFETY: same contract.
    unsafe { dd_set_coop(dd7_of::<K>(this), h, f) }
}
unsafe extern "system" fn dd1_set_display_mode<const K: usize>(
    this: P,
    w: u32,
    h: u32,
    bpp: u32,
) -> HR {
    // SAFETY: same contract (no refresh rate in version 1).
    unsafe { dd_set_display_mode(dd7_of::<K>(this), w, h, bpp, 0, 0) }
}
unsafe extern "system" fn dd1_wait_vblank<const K: usize>(this: P, f: u32, h: HANDLE) -> HR {
    // SAFETY: same contract.
    unsafe { dd_wait_vblank(dd7_of::<K>(this), f, h) }
}

static SURF1_VT: Vt<36> = vt![
    s1_qi::<2>,
    s1_addref::<2>,
    s1_release::<2>,
    s1_add_attached::<2>,
    s1_add_overlay_dirty::<2>,
    s1_blt::<2>,
    s1_blt_batch::<2>,
    s1_blt_fast::<2>,
    s1_delete_attached::<2>,
    s1_enum_attached::<2>,
    s1_enum_overlay_z::<2>,
    s1_flip::<2>,
    s1_get_attached::<2>,
    s1_get_blt_status::<2>,
    s1_get_caps::<2>,
    s1_get_clipper::<2>,
    s1_get_color_key::<2>,
    s1_get_dc::<2>,
    s1_get_flip_status::<2>,
    s1_get_overlay_pos::<2>,
    s1_get_palette::<2>,
    s1_get_pixel_format::<2>,
    s1_get_desc::<2>,
    s1_initialize::<2>,
    s1_is_lost::<2>,
    s1_lock::<2>,
    s1_release_dc::<2>,
    s1_restore::<2>,
    s1_set_clipper::<2>,
    s1_set_color_key::<2>,
    s1_set_overlay_pos::<2>,
    s1_set_palette::<2>,
    s1_unlock::<2>,
    s1_update_overlay::<2>,
    s1_update_overlay_display::<2>,
    s1_update_overlay_z::<2>,
];

static SURF2_VT: Vt<39> = vt![
    s1_qi::<3>,
    s1_addref::<3>,
    s1_release::<3>,
    s1_add_attached::<3>,
    s1_add_overlay_dirty::<3>,
    s1_blt::<3>,
    s1_blt_batch::<3>,
    s1_blt_fast::<3>,
    s1_delete_attached::<3>,
    s1_enum_attached::<3>,
    s1_enum_overlay_z::<3>,
    s1_flip::<3>,
    s1_get_attached::<3>,
    s1_get_blt_status::<3>,
    s1_get_caps::<3>,
    s1_get_clipper::<3>,
    s1_get_color_key::<3>,
    s1_get_dc::<3>,
    s1_get_flip_status::<3>,
    s1_get_overlay_pos::<3>,
    s1_get_palette::<3>,
    s1_get_pixel_format::<3>,
    s1_get_desc::<3>,
    s1_initialize::<3>,
    s1_is_lost::<3>,
    s1_lock::<3>,
    s1_release_dc::<3>,
    s1_restore::<3>,
    s1_set_clipper::<3>,
    s1_set_color_key::<3>,
    s1_set_overlay_pos::<3>,
    s1_set_palette::<3>,
    s1_unlock::<3>,
    s1_update_overlay::<3>,
    s1_update_overlay_display::<3>,
    s1_update_overlay_z::<3>,
    s23_get_dd::<3>,
    s23_page_lock,
    s23_page_unlock,
];

static SURF3_VT: Vt<40> = vt![
    s1_qi::<4>,
    s1_addref::<4>,
    s1_release::<4>,
    s1_add_attached::<4>,
    s1_add_overlay_dirty::<4>,
    s1_blt::<4>,
    s1_blt_batch::<4>,
    s1_blt_fast::<4>,
    s1_delete_attached::<4>,
    s1_enum_attached::<4>,
    s1_enum_overlay_z::<4>,
    s1_flip::<4>,
    s1_get_attached::<4>,
    s1_get_blt_status::<4>,
    s1_get_caps::<4>,
    s1_get_clipper::<4>,
    s1_get_color_key::<4>,
    s1_get_dc::<4>,
    s1_get_flip_status::<4>,
    s1_get_overlay_pos::<4>,
    s1_get_palette::<4>,
    s1_get_pixel_format::<4>,
    s1_get_desc::<4>,
    s1_initialize::<4>,
    s1_is_lost::<4>,
    s1_lock::<4>,
    s1_release_dc::<4>,
    s1_restore::<4>,
    s1_set_clipper::<4>,
    s1_set_color_key::<4>,
    s1_set_overlay_pos::<4>,
    s1_set_palette::<4>,
    s1_unlock::<4>,
    s1_update_overlay::<4>,
    s1_update_overlay_display::<4>,
    s1_update_overlay_z::<4>,
    s23_get_dd::<4>,
    s23_page_lock,
    s23_page_unlock,
    s3_set_desc,
];

unsafe extern "system" fn s1_qi<const K: usize>(this: P, riid: *const GUID, out: *mut P) -> HR {
    if out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    if guid_eq(riid, surf_iid(K)) {
        s_addref_if(s7_of::<K>(this) as *const Surf, K);
        // SAFETY: out checked.
        unsafe { *out = this };
        return DD_OK;
    }
    // SAFETY: same object.
    unsafe { s_qi(s7_of::<K>(this), riid, out) }
}
unsafe extern "system" fn s1_addref<const K: usize>(this: P) -> u32 {
    s_addref_if(s7_of::<K>(this) as *const Surf, K)
}
unsafe extern "system" fn s1_release<const K: usize>(this: P) -> u32 {
    s_release_if(s7_of::<K>(this) as *mut Surf, K)
}
unsafe extern "system" fn s1_add_attached<const K: usize>(this: P, a: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_add_attached(s7_of::<K>(this), norm_surf(a)) }
}
unsafe extern "system" fn s1_add_overlay_dirty<const K: usize>(_this: P, _r: *const RECT) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s1_blt<const K: usize>(
    this: P,
    dr: *const RECT,
    src: P,
    sr: *const RECT,
    f: u32,
    fx: *const BltFx,
) -> HR {
    // SAFETY: same contract.
    unsafe { s_blt(s7_of::<K>(this), dr, norm_surf(src), sr, f, fx) }
}
unsafe extern "system" fn s1_blt_batch<const K: usize>(_this: P, _b: P, _n: u32, _f: u32) -> HR {
    DDERR_UNSUPPORTED
}
unsafe extern "system" fn s1_blt_fast<const K: usize>(
    this: P,
    x: u32,
    y: u32,
    src: P,
    r: *const RECT,
    f: u32,
) -> HR {
    // SAFETY: same contract.
    unsafe { s_blt_fast(s7_of::<K>(this), x, y, norm_surf(src), r, f) }
}
unsafe extern "system" fn s1_delete_attached<const K: usize>(this: P, f: u32, a: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_delete_attached(s7_of::<K>(this), f, norm_surf(a)) }
}
struct EnumAttCtx1 {
    cb: unsafe extern "system" fn(P, *mut Desc1, P) -> HR,
    ctx: P,
    k: usize,
}
unsafe extern "system" fn enum_att1(s: P, d: *mut Desc2, ctx: P) -> HR {
    // SAFETY: our own context and descriptor.
    unsafe {
        let c = &*(ctx as *const EnumAttCtx1);
        let mut d1 = desc1_of(&*d);
        s_move_if(s, c.k);
        (c.cb)(
            if s.is_null() {
                s
            } else {
                (s as usize + c.k * PTR) as P
            },
            &mut d1,
            c.ctx,
        )
    }
}
unsafe extern "system" fn s1_enum_attached<const K: usize>(this: P, ctx: P, cb: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let c = EnumAttCtx1 {
        // SAFETY: LPDDENUMSURFACESCALLBACK (surface, DDSURFACEDESC*, context).
        cb: unsafe {
            std::mem::transmute::<P, unsafe extern "system" fn(P, *mut Desc1, P) -> HR>(cb)
        },
        ctx,
        k: K,
    };
    // SAFETY: same contract with our trampoline.
    unsafe {
        s_enum_attached(
            s7_of::<K>(this),
            &c as *const EnumAttCtx1 as P,
            enum_att1 as *const () as P,
        )
    }
}
unsafe extern "system" fn s1_enum_overlay_z<const K: usize>(
    _this: P,
    _f: u32,
    _ctx: P,
    _cb: P,
) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s1_flip<const K: usize>(this: P, t: P, f: u32) -> HR {
    // SAFETY: same contract.
    unsafe { s_flip(s7_of::<K>(this), norm_surf(t), f) }
}
unsafe extern "system" fn s1_get_attached<const K: usize>(
    this: P,
    caps: *const u32,
    out: *mut P,
) -> HR {
    if caps.is_null() || out.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: the app's DDSCAPS (one dword).
    let caps = unsafe { *caps };
    let c = Caps2 {
        caps,
        ..Default::default()
    };
    // SAFETY: same contract.
    let hr = unsafe { s_get_attached(s7_of::<K>(this), &c, out) };
    if hr >= 0 {
        // SAFETY: out set by the call (a view-0 reference, moved to this version's).
        unsafe {
            s_move_if(*out, K);
            *out = sv_of7::<K>(*out);
        }
    }
    hr
}
unsafe extern "system" fn s1_get_blt_status<const K: usize>(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s1_get_caps<const K: usize>(this: P, caps: *mut u32) -> HR {
    if caps.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let mut c = Caps2::default();
    // SAFETY: same contract.
    let hr = unsafe { s_get_caps(s7_of::<K>(this), &mut c) };
    // SAFETY: out checked.
    unsafe { *caps = c.caps };
    hr
}
unsafe extern "system" fn s1_get_clipper<const K: usize>(this: P, out: *mut P) -> HR {
    // SAFETY: same contract.
    unsafe { s_get_clipper(s7_of::<K>(this), out) }
}
unsafe extern "system" fn s1_get_color_key<const K: usize>(this: P, f: u32, k: *mut CKey) -> HR {
    // SAFETY: same contract.
    unsafe { s_get_color_key(s7_of::<K>(this), f, k) }
}
unsafe extern "system" fn s1_get_dc<const K: usize>(this: P, dc: *mut HDC) -> HR {
    // SAFETY: same contract.
    unsafe { s_get_dc(s7_of::<K>(this), dc) }
}
unsafe extern "system" fn s1_get_flip_status<const K: usize>(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s1_get_overlay_pos<const K: usize>(
    _this: P,
    _x: *mut i32,
    _y: *mut i32,
) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s1_get_palette<const K: usize>(this: P, out: *mut P) -> HR {
    // SAFETY: same contract.
    unsafe { s_get_palette(s7_of::<K>(this), out) }
}
unsafe extern "system" fn s1_get_pixel_format<const K: usize>(this: P, pf: *mut PixelFormat) -> HR {
    // SAFETY: same contract.
    unsafe { s_get_pixel_format(s7_of::<K>(this), pf) }
}
unsafe extern "system" fn s1_get_desc<const K: usize>(this: P, d: *mut Desc1) -> HR {
    // SAFETY: the app's DDSURFACEDESC when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc1>() {
        return DDERR_INVALIDPARAMS;
    }
    let mut d2 = Desc2 {
        size: size_of::<Desc2>() as u32,
        ..Default::default()
    };
    // SAFETY: our descriptor.
    let hr = unsafe { s_get_desc(s7_of::<K>(this), &mut d2) };
    // SAFETY: checked above.
    unsafe { *d = desc1_of(&d2) };
    hr
}
unsafe extern "system" fn s1_initialize<const K: usize>(_this: P, _dd: P, _d: P) -> HR {
    DDERR_ALREADYINITIALIZED
}
unsafe extern "system" fn s1_is_lost<const K: usize>(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn s1_lock<const K: usize>(
    this: P,
    r: *const RECT,
    d: *mut Desc1,
    f: u32,
    h: HANDLE,
) -> HR {
    // SAFETY: the app's DDSURFACEDESC when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc1>() {
        return DDERR_INVALIDPARAMS;
    }
    let mut d2 = Desc2 {
        size: size_of::<Desc2>() as u32,
        ..Default::default()
    };
    // SAFETY: our descriptor.
    let hr = unsafe { s_lock(s7_of::<K>(this), r, &mut d2, f, h) };
    // SAFETY: checked above.
    unsafe {
        if hr >= 0 {
            *d = desc1_of(&d2);
        } else {
            (*d).surface = null_mut();
        }
    }
    hr
}
unsafe extern "system" fn s1_release_dc<const K: usize>(this: P, dc: HDC) -> HR {
    // SAFETY: same contract.
    unsafe { s_release_dc(s7_of::<K>(this), dc) }
}
unsafe extern "system" fn s1_restore<const K: usize>(_this: P) -> HR {
    DD_OK
}
unsafe extern "system" fn s1_set_clipper<const K: usize>(this: P, c: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_set_clipper(s7_of::<K>(this), c) }
}
unsafe extern "system" fn s1_set_color_key<const K: usize>(this: P, f: u32, k: *const CKey) -> HR {
    // SAFETY: same contract.
    unsafe { s_set_color_key(s7_of::<K>(this), f, k) }
}
unsafe extern "system" fn s1_set_overlay_pos<const K: usize>(_this: P, _x: i32, _y: i32) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s1_set_palette<const K: usize>(this: P, p: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_set_palette(s7_of::<K>(this), p) }
}
unsafe extern "system" fn s1_unlock<const K: usize>(this: P, _data: P) -> HR {
    // SAFETY: same contract (version 1 passes the locked pointer; one lock per surface here).
    unsafe { s_unlock(s7_of::<K>(this), null()) }
}
unsafe extern "system" fn s1_update_overlay<const K: usize>(
    _this: P,
    _a: *const RECT,
    _d: P,
    _b: *const RECT,
    _f: u32,
    _fx: P,
) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
unsafe extern "system" fn s1_update_overlay_display<const K: usize>(_this: P, _f: u32) -> HR {
    DDERR_UNSUPPORTED
}
unsafe extern "system" fn s1_update_overlay_z<const K: usize>(_this: P, _f: u32, _r: P) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}

// ------------------------------------------------------------------ IDirectDraw2 / IDirectDrawSurface2/3 extras

unsafe extern "system" fn dd2_get_vidmem<const K: usize>(
    this: P,
    caps: *const u32,
    total: *mut u32,
    free: *mut u32,
) -> HR {
    // SAFETY: the app's DDSCAPS when non-null.
    let caps = unsafe { caps.as_ref() }.copied().unwrap_or(0);
    let c = Caps2 {
        caps,
        ..Default::default()
    };
    // SAFETY: same contract (DDSCAPS widened to DDSCAPS2).
    unsafe { dd_get_vidmem(dd7_of::<K>(this), &c, total, free) }
}
unsafe extern "system" fn dd2_set_display_mode<const K: usize>(
    this: P,
    w: u32,
    h: u32,
    bpp: u32,
    hz: u32,
    f: u32,
) -> HR {
    // SAFETY: same contract.
    unsafe { dd_set_display_mode(dd7_of::<K>(this), w, h, bpp, hz, f) }
}
unsafe extern "system" fn s23_get_dd<const K: usize>(this: P, out: *mut P) -> HR {
    // IDirectDrawSurface2/3::GetDDInterface hands out an IDirectDraw
    // SAFETY: same contract.
    let hr = unsafe { s_get_dd(s7_of::<K>(this), out) };
    if hr >= 0 {
        // SAFETY: out set by the call (an IDirectDraw7 reference, moved to IDirectDraw).
        unsafe {
            dd_move_if(*out as *const DDraw, 0, Some(2));
            *out = ddv_of7::<2>(*out);
        }
    }
    hr
}
unsafe extern "system" fn s23_page_lock(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s23_page_unlock(_this: P, _f: u32) -> HR {
    DD_OK
}
unsafe extern "system" fn s3_set_desc(this: P, d: *const Desc1, f: u32) -> HR {
    // SAFETY: the app's DDSURFACEDESC when non-null.
    if d.is_null() || unsafe { (*d).size } as usize != size_of::<Desc1>() {
        return DDERR_INVALIDPARAMS;
    }
    // SAFETY: checked above.
    let d2 = desc2_of(unsafe { &*d });
    // SAFETY: same contract with the version-7 descriptor.
    unsafe { s_set_desc(s7_of::<4>(this), &d2, f) }
}

// ------------------------------------------------------------------ IDirectDrawSurface4 (the version-7 methods but
// the last four, with IDirectDrawSurface4 pointers)

const K4: usize = 5;

macro_rules! fwd4 {
    ($name:ident => $target:ident ( $($a:ident : $t:ty),* ) -> $r:ty) => {
        unsafe extern "system" fn $name(this: P $(, $a: $t)*) -> $r {
            // SAFETY: same contract on the same object.
            unsafe { $target(s7_of::<K4>(this) $(, $a)*) }
        }
    };
}

unsafe extern "system" fn s4_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    // SAFETY: same object.
    unsafe { s_qi(s7_of::<K4>(this), riid, out) }
}
unsafe extern "system" fn s4_addref(this: P) -> u32 {
    s_addref_if(s7_of::<K4>(this) as *const Surf, K4)
}
unsafe extern "system" fn s4_release(this: P) -> u32 {
    s_release_if(s7_of::<K4>(this) as *mut Surf, K4)
}
unsafe extern "system" fn s4_add_attached(this: P, a: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_add_attached(s7_of::<K4>(this), norm_surf(a)) }
}
unsafe extern "system" fn s4_blt(
    this: P,
    dr: *const RECT,
    src: P,
    sr: *const RECT,
    f: u32,
    fx: *const BltFx,
) -> HR {
    // SAFETY: same contract.
    unsafe { s_blt(s7_of::<K4>(this), dr, norm_surf(src), sr, f, fx) }
}
unsafe extern "system" fn s4_blt_fast(
    this: P,
    x: u32,
    y: u32,
    src: P,
    r: *const RECT,
    f: u32,
) -> HR {
    // SAFETY: same contract.
    unsafe { s_blt_fast(s7_of::<K4>(this), x, y, norm_surf(src), r, f) }
}
unsafe extern "system" fn s4_delete_attached(this: P, f: u32, a: P) -> HR {
    // SAFETY: same contract.
    unsafe { s_delete_attached(s7_of::<K4>(this), f, norm_surf(a)) }
}
struct EnumAttCtx4 {
    cb: unsafe extern "system" fn(P, *mut Desc2, P) -> HR,
    ctx: P,
}
unsafe extern "system" fn enum_att4(s: P, d: *mut Desc2, ctx: P) -> HR {
    // SAFETY: our own context.
    unsafe {
        let c = &*(ctx as *const EnumAttCtx4);
        s_move_if(s, K4);
        (c.cb)(sv_of7::<K4>(s), d, c.ctx)
    }
}
unsafe extern "system" fn s4_enum_attached(this: P, ctx: P, cb: P) -> HR {
    if cb.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    let c = EnumAttCtx4 {
        // SAFETY: LPDDENUMSURFACESCALLBACK2.
        cb: unsafe {
            std::mem::transmute::<P, unsafe extern "system" fn(P, *mut Desc2, P) -> HR>(cb)
        },
        ctx,
    };
    // SAFETY: same contract with our trampoline.
    unsafe {
        s_enum_attached(
            s7_of::<K4>(this),
            &c as *const EnumAttCtx4 as P,
            enum_att4 as *const () as P,
        )
    }
}
unsafe extern "system" fn s4_flip(this: P, t: P, f: u32) -> HR {
    // SAFETY: same contract.
    unsafe { s_flip(s7_of::<K4>(this), norm_surf(t), f) }
}
unsafe extern "system" fn s4_get_attached(this: P, caps: *const Caps2, out: *mut P) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { s_get_attached(s7_of::<K4>(this), caps, out) };
    if hr >= 0 {
        // SAFETY: out set by the call (a view-0 reference, moved to IDirectDrawSurface4).
        unsafe {
            s_move_if(*out, K4);
            *out = sv_of7::<K4>(*out);
        }
    }
    hr
}
unsafe extern "system" fn s4_get_dd(this: P, out: *mut P) -> HR {
    // IDirectDrawSurface4::GetDDInterface hands out an IDirectDraw4
    // SAFETY: same contract.
    let hr = unsafe { s_get_dd(s7_of::<K4>(this), out) };
    if hr >= 0 {
        // SAFETY: out set by the call (an IDirectDraw7 reference, moved to IDirectDraw4).
        unsafe {
            dd_move_if(*out as *const DDraw, 0, Some(4));
            *out = ddv_of7::<4>(*out);
        }
    }
    hr
}
unsafe extern "system" fn s4_update_overlay(
    _this: P,
    _a: *const RECT,
    _d: P,
    _b: *const RECT,
    _f: u32,
    _fx: P,
) -> HR {
    DDERR_NOTAOVERLAYSURFACE
}
fwd4!(s4_add_overlay_dirty => s_add_overlay_dirty(r: *const RECT) -> HR);
fwd4!(s4_blt_batch => s_blt_batch(b: P, n: u32, f: u32) -> HR);
fwd4!(s4_enum_overlay_z => s_enum_overlay_z(f: u32, ctx: P, cb: P) -> HR);
fwd4!(s4_get_blt_status => s_get_blt_status(f: u32) -> HR);
fwd4!(s4_get_caps => s_get_caps(c: *mut Caps2) -> HR);
fwd4!(s4_get_clipper => s_get_clipper(out: *mut P) -> HR);
fwd4!(s4_get_color_key => s_get_color_key(f: u32, k: *mut CKey) -> HR);
fwd4!(s4_get_dc => s_get_dc(dc: *mut HDC) -> HR);
fwd4!(s4_get_flip_status => s_get_flip_status(f: u32) -> HR);
fwd4!(s4_get_overlay_pos => s_get_overlay_pos(x: *mut i32, y: *mut i32) -> HR);
fwd4!(s4_get_palette => s_get_palette(out: *mut P) -> HR);
fwd4!(s4_get_pixel_format => s_get_pixel_format(pf: *mut PixelFormat) -> HR);
fwd4!(s4_get_desc => s_get_desc(d: *mut Desc2) -> HR);
fwd4!(s4_initialize => s_initialize(dd: P, d: P) -> HR);
fwd4!(s4_is_lost => s_is_lost() -> HR);
fwd4!(s4_lock => s_lock(r: *const RECT, d: *mut Desc2, f: u32, h: HANDLE) -> HR);
fwd4!(s4_release_dc => s_release_dc(dc: HDC) -> HR);
fwd4!(s4_restore => s_restore() -> HR);
fwd4!(s4_set_clipper => s_set_clipper(c: P) -> HR);
fwd4!(s4_set_color_key => s_set_color_key(f: u32, k: *const CKey) -> HR);
fwd4!(s4_set_overlay_pos => s_set_overlay_pos(x: i32, y: i32) -> HR);
fwd4!(s4_set_palette => s_set_palette(p: P) -> HR);
fwd4!(s4_unlock => s_unlock(r: *const RECT) -> HR);
fwd4!(s4_update_overlay_display => s_update_overlay_display(f: u32) -> HR);
fwd4!(s4_update_overlay_z => s_update_overlay_z(f: u32, r: P) -> HR);
fwd4!(s4_page_lock => s_page_lock(f: u32) -> HR);
fwd4!(s4_page_unlock => s_page_unlock(f: u32) -> HR);
fwd4!(s4_set_desc => s_set_desc(d: *const Desc2, f: u32) -> HR);
fwd4!(s4_set_private => s_set_private(t: *const GUID, d: *const c_void, n: u32, f: u32) -> HR);
fwd4!(s4_get_private => s_get_private(t: *const GUID, d: *mut c_void, n: *mut u32) -> HR);
fwd4!(s4_free_private => s_free_private(t: *const GUID) -> HR);
fwd4!(s4_get_uniq => s_get_uniq(v: *mut u32) -> HR);
fwd4!(s4_change_uniq => s_change_uniq() -> HR);

static SURF4_VT: Vt<45> = vt![
    s4_qi,
    s4_addref,
    s4_release,
    s4_add_attached,
    s4_add_overlay_dirty,
    s4_blt,
    s4_blt_batch,
    s4_blt_fast,
    s4_delete_attached,
    s4_enum_attached,
    s4_enum_overlay_z,
    s4_flip,
    s4_get_attached,
    s4_get_blt_status,
    s4_get_caps,
    s4_get_clipper,
    s4_get_color_key,
    s4_get_dc,
    s4_get_flip_status,
    s4_get_overlay_pos,
    s4_get_palette,
    s4_get_pixel_format,
    s4_get_desc,
    s4_initialize,
    s4_is_lost,
    s4_lock,
    s4_release_dc,
    s4_restore,
    s4_set_clipper,
    s4_set_color_key,
    s4_set_overlay_pos,
    s4_set_palette,
    s4_unlock,
    s4_update_overlay,
    s4_update_overlay_display,
    s4_update_overlay_z,
    s4_get_dd,
    s4_page_lock,
    s4_page_unlock,
    s4_set_desc,
    s4_set_private,
    s4_get_private,
    s4_free_private,
    s4_get_uniq,
    s4_change_uniq,
];

// ------------------------------------------------------------------ IDirectDraw4 (the version-7 methods but the
// last two, with IDirectDrawSurface4 pointers)

const D4: usize = 4;

macro_rules! fwdd4 {
    ($name:ident => $target:ident ( $($a:ident : $t:ty),* ) -> $r:ty) => {
        unsafe extern "system" fn $name(this: P $(, $a: $t)*) -> $r {
            // SAFETY: same contract on the same object.
            unsafe { $target(dd7_of::<D4>(this) $(, $a)*) }
        }
    };
}

unsafe extern "system" fn dd4_qi(this: P, riid: *const GUID, out: *mut P) -> HR {
    // SAFETY: same object.
    unsafe { dd_qi(dd7_of::<D4>(this), riid, out) }
}
unsafe extern "system" fn dd4_addref(this: P) -> u32 {
    dd_addref_if(dd7_of::<D4>(this) as *const DDraw, D4)
}
unsafe extern "system" fn dd4_release(this: P) -> u32 {
    dd_release_if(dd7_of::<D4>(this) as *const DDraw, D4)
}
unsafe extern "system" fn dd4_create_surface(
    this: P,
    d: *const Desc2,
    out: *mut P,
    outer: P,
) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_create_surface(dd7_of::<D4>(this), d, out, outer) };
    if hr >= 0 {
        // SAFETY: out set by the call; IDirectDraw4 surfaces count on IDirectDrawSurface4 and hold
        // an IDirectDraw4 reference (Windows; d3d9-tables.md section U).
        unsafe {
            s_created_as(*out, K4, Some(D4));
            *out = sv_of7::<K4>(*out);
        }
    }
    hr
}
unsafe extern "system" fn dd4_get_gdi_surface(this: P, out: *mut P) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_get_gdi_surface(dd7_of::<D4>(this), out) };
    if hr >= 0 {
        // SAFETY: out set by the call (a view-0 reference, moved to IDirectDrawSurface4).
        unsafe {
            s_move_if(*out, K4);
            *out = sv_of7::<K4>(*out);
        }
    }
    hr
}
unsafe extern "system" fn dd4_get_device_identifier(_this: P, id: *mut u8, _f: u32) -> HR {
    if id.is_null() {
        return DDERR_INVALIDPARAMS;
    }
    // DDDEVICEIDENTIFIER: DDDEVICEIDENTIFIER2 without dwWHQLLevel
    let mut full = std::mem::MaybeUninit::<DevId2>::zeroed();
    // SAFETY: our own struct, then the app's DDDEVICEIDENTIFIER (whql's offset bytes).
    unsafe {
        dd_get_device_identifier(null_mut(), full.as_mut_ptr(), 0);
        std::ptr::copy_nonoverlapping(
            full.as_ptr() as *const u8,
            id,
            std::mem::offset_of!(DevId2, whql),
        );
    }
    DD_OK
}
fwdd4!(dd4_compact => dd_compact() -> HR);
fwdd4!(dd4_create_clipper => dd_create_clipper(f: u32, out: *mut P, outer: P) -> HR);
unsafe extern "system" fn dd4_create_palette(
    this: P,
    f: u32,
    e: *const u32,
    out: *mut P,
    outer: P,
) -> HR {
    // SAFETY: same contract.
    let hr = unsafe { dd_create_palette(dd7_of::<D4>(this), f, e, out, outer) };
    if hr >= 0 {
        // SAFETY: out set by the call.
        unsafe { pal_created_as(*out, Some(D4)) };
    }
    hr
}
fwdd4!(dd4_duplicate_surface => dd_duplicate_surface(s: P, out: *mut P) -> HR);
fwdd4!(dd4_enum_display_modes => dd_enum_display_modes(f: u32, d: *const Desc2, ctx: P, cb: P) -> HR);
unsafe extern "system" fn dd4_enum_surfaces(
    this: P,
    flags: u32,
    d: *const Desc2,
    ctx: P,
    cb: P,
) -> HR {
    // SAFETY: the app's DDSURFACEDESC2 when given.
    let filter = unsafe { d.as_ref() }.copied();
    // SAFETY: LPDDENUMSURFACESCALLBACK2 (IDirectDrawSurface4, DDSURFACEDESC2*, context).
    let f: Option<unsafe extern "system" fn(P, *mut Desc2, P) -> HR> =
        (!cb.is_null()).then(|| unsafe { std::mem::transmute(cb) });
    enum_surfaces(
        dd7_of::<D4>(this),
        flags,
        filter,
        f.is_some(),
        |p, d| match f {
            // SAFETY: app callback; it owns the reference (the IDirectDrawSurface4 view).
            Some(f) => unsafe {
                s_move_if(p as P, K4);
                f(sv_of7::<K4>(p as P), d, ctx)
            },
            None => 0,
        },
    )
}
fwdd4!(dd4_flip_to_gdi => dd_flip_to_gdi() -> HR);
fwdd4!(dd4_get_caps => dd_get_caps(a: *mut u32, b: *mut u32) -> HR);
fwdd4!(dd4_get_display_mode => dd_get_display_mode(d: *mut Desc2) -> HR);
fwdd4!(dd4_get_fourcc => dd_get_fourcc(n: *mut u32, c: *mut u32) -> HR);
fwdd4!(dd4_get_monitor_freq => dd_get_monitor_freq(f: *mut u32) -> HR);
fwdd4!(dd4_get_scan_line => dd_get_scan_line(l: *mut u32) -> HR);
fwdd4!(dd4_get_vblank_status => dd_get_vblank_status(b: *mut i32) -> HR);
fwdd4!(dd4_initialize => dd_initialize(g: *const GUID) -> HR);
fwdd4!(dd4_restore_display_mode => dd_restore_display_mode() -> HR);
fwdd4!(dd4_set_coop => dd_set_coop(h: HWND, f: u32) -> HR);
fwdd4!(dd4_set_display_mode => dd_set_display_mode(w: u32, h: u32, bpp: u32, hz: u32, f: u32) -> HR);
fwdd4!(dd4_wait_vblank => dd_wait_vblank(f: u32, h: HANDLE) -> HR);
fwdd4!(dd4_get_vidmem => dd_get_vidmem(c: *const Caps2, t: *mut u32, f: *mut u32) -> HR);
fwdd4!(dd4_restore_all => dd_restore_all() -> HR);
fwdd4!(dd4_test_coop => dd_test_coop() -> HR);

static DD4_VT: Vt<28> = vt![
    dd4_qi,
    dd4_addref,
    dd4_release,
    dd4_compact,
    dd4_create_clipper,
    dd4_create_palette,
    dd4_create_surface,
    dd4_duplicate_surface,
    dd4_enum_display_modes,
    dd4_enum_surfaces,
    dd4_flip_to_gdi,
    dd4_get_caps,
    dd4_get_display_mode,
    dd4_get_fourcc,
    dd4_get_gdi_surface,
    dd4_get_monitor_freq,
    dd4_get_scan_line,
    dd4_get_vblank_status,
    dd4_initialize,
    dd4_restore_display_mode,
    dd4_set_coop,
    dd4_set_display_mode,
    dd4_wait_vblank,
    dd4_get_vidmem,
    dd4_get_surface_from_dc,
    dd4_restore_all,
    dd4_test_coop,
    dd4_get_device_identifier,
];

#[cfg(test)]
#[path = "ddraw_cube_tests.rs"]
mod cube_tests;
