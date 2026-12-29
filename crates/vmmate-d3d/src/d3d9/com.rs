//! The COM side of VMMate's Direct3D 9 (Windows only): IDirect3D9Ex, IDirect3DDevice9Ex,
//! swap chains, surfaces, textures, buffers, declarations, shaders, queries and state
//! blocks. Every call is translated into the platform-independent device core
//! ([`super::core`]); the vtables come from windows-rs metadata (`generated.rs`,
//! `scripts/gen-d3d9-impls.py`).
//!
//! Locking: a device call takes the core lock, then the recorder lock; resource calls
//! (Lock/Unlock) take only the recorder lock. `Drop` never locks either: executor ids go
//! to the device's graveyard.

#![allow(
    clippy::missing_safety_doc,
    clippy::too_many_arguments,
    non_snake_case,
    reason = "COM method implementations: their contract, parameter lists and names are the D3D9 interface's"
)]

#[rustfmt::skip]
#[path = "generated.rs"]
mod generated;
/// D9N §6f S3: the i686 side of a native Direct3D 9 device (companion, creation and shims).
#[cfg(target_arch = "x86")]
#[path = "face9.rs"]
pub(crate) mod face9;
#[path = "fullscreen9.rs"]
mod fs9;
use super::rules9 as r9;
pub(crate) use super::rules9::locked_region;
use super::rules9::{dc_blocks_lock, dc_refused, dc_unlock, keeps_priority};
use super::stateblock as sb;
use crate::com::hotpatch::through_new_detour;

use crate::bstats::CountedLock as _;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3DVECTOR;
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::Graphics::Gdi::{
    HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, PALETTEENTRY, RGNDATA,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows_core::*;

use super::core::{
    self as c, Buffer9, Core, Decl9, Graveyard, Image, ImageDesc, ImageKind, Light9, Material9,
    Shader9, Stream, Viewport9,
};
use crate::com::{
    Gpu, display_clock, log_line, new_gpu, now_ns, nyi, rec_d9 as rec, sleep_until, traced,
};
use crate::recorder::Recorder;
use crate::vblank::{self, FramePacer, Pace};
use vmmate_d3d9::format::{self as fmt, d3dfmt};
use vmmate_d3d9::fvf::{self, VertexElement};
use vmmate_d3d9::resource as rules;

pub(crate) const D3DERR_INVALIDCALL: HRESULT = HRESULT(c::D3DERR_INVALIDCALL);
const D3DERR_NOTAVAILABLE: HRESULT = HRESULT(c::D3DERR_NOTAVAILABLE);
const S_FALSE_HR: HRESULT = HRESULT(1);
const D3DERR_DEVICELOST_HR: HRESULT = HRESULT(r9::D3DERR_DEVICELOST);
const D3DERR_DEVICENOTRESET_HR: HRESULT = HRESULT(0x8876_0869_u32 as i32);
/// D3DERR_DEVICEHUNG (Direct3D 9Ex): the device's work hung the GPU; the app makes a new one.
const D3DERR_DEVICEHUNG_HR: HRESULT = HRESULT(0x8876_0874_u32 as i32);
/// D3DPRESENT_DONOTWAIT (Present(Ex) flags).
const D3DPRESENT_DONOTWAIT: u32 = 0x1;
/// D3DERR_WASSTILLDRAWING (MAKE_D3DHRESULT(540)).
const D3DERR_WASSTILLDRAWING_HR: HRESULT = HRESULT(0x8876_021c_u32 as i32);
/// MAKE_D3DSTATUS(2168) (0x08760868 would be 2152, DEVICELOST's code number).
const S_PRESENT_OCCLUDED_HR: HRESULT = HRESULT(r9::S_PRESENT_OCCLUDED);
/// S_PRESENT_MODE_CHANGED, the number Windows run 10 records (d3d9-tables-n.md NL-5a).
const S_PRESENT_MODE_CHANGED_HR: HRESULT = HRESULT(0x0876_0877);

/// D3DCAPS9.MaxPrimitiveCount (see `caps`).
const MAX_PRIMITIVES: u32 = 0x00ff_ffff;

/// `n` items of `size` bytes as a slice length: None when it overflows, exceeds u32::MAX
/// (the per-draw buffer the UP data is copied into is sized in u32) or isize::MAX
/// (app-supplied counts and strides of the UP draws).
fn up_bytes(n: u32, size: u32) -> Option<usize> {
    (n as usize)
        .checked_mul(size as usize)
        .filter(|b| *b <= u32::MAX as usize && *b <= isize::MAX as usize)
}

/// One live D3DPOOL_DEFAULT resource in its device's count (`Device9::default_pool`).
struct PoolRef(Arc<AtomicU32>);

impl PoolRef {
    fn new(count: &Arc<AtomicU32>) -> PoolRef {
        count.fetch_add(1, Ordering::AcqRel);
        PoolRef(count.clone())
    }
}

impl Drop for PoolRef {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn hr(e: i32) -> Error {
    Error::from(HRESULT(e))
}
fn res<T>(r: c::Hr<T>) -> Result<T> {
    r.map_err(hr)
}
fn invalid() -> Error {
    Error::from(D3DERR_INVALIDCALL)
}

// ------------------------------------------------------------------ call counts

/// Per-method call counts, in `generated::CALL_NAMES` order, kept while [`calls_on`]:
/// one relaxed atomic add per call and no lock, so a measurement run can leave them on.
static CALLS: [AtomicU64; generated::CALL_NAMES.len()] =
    [const { AtomicU64::new(0) }; generated::CALL_NAMES.len()];
/// [`calls_on`]: 0 not read yet, 1 off, 2 on.
static CALLS_STATE: AtomicU8 = AtomicU8::new(0);
/// Milliseconds after [`calls_epoch`] of the last `calls:` line, plus 1 (0: none yet).
static CALLS_LOGGED: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_D3D9_TRACE` is set: the counts also go to the log after the 300th Present, per
/// frame (the API profile of an app: what it calls, how often per frame).
static TRACE_ON: OnceLock<bool> = OnceLock::new();

fn trace_on() -> bool {
    *TRACE_ON.get_or_init(|| std::env::var_os("VMMATE_D3D9_TRACE").is_some())
}

/// Calls are counted: `VMMATE_D3D_CALLS=<n>` (the switch of the D3D11 call trace,
/// com/calltrace.rs) or `VMMATE_D3D9_TRACE` is set. Off: one relaxed load per call.
#[inline]
fn calls_on() -> bool {
    match CALLS_STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => calls_init(),
    }
}

#[cold]
fn calls_init() -> bool {
    let on = crate::com::calltrace::on() || trace_on();
    CALLS_STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

/// A call of method `i` (`generated::CALL_NAMES[i]`; the generated wrappers call it first).
#[inline]
pub(crate) fn count_call(i: usize) {
    if calls_on()
        && let Some(c) = CALLS.get(i)
    {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// The methods called so far with their counts.
fn call_counts() -> Vec<(&'static str, u64)> {
    generated::CALL_NAMES
        .iter()
        .zip(&CALLS)
        .map(|(n, c)| (*n, c.load(Ordering::Relaxed)))
        .filter(|(_, c)| *c > 0)
        .collect()
}

fn calls_epoch() -> std::time::Instant {
    static T: OnceLock<std::time::Instant> = OnceLock::new();
    *T.get_or_init(std::time::Instant::now)
}

/// At a Present: the cumulative counts as one `calls:` line (the D3D11 call trace's format;
/// the measurement gates copy those lines from the D3D log into counts.txt), at most one
/// line every 2 s, so the last line of a run is at most 2 s old.
fn log_counts_due() {
    if !calls_on() {
        return;
    }
    let now = calls_epoch().elapsed().as_millis() as u64 + 1;
    let last = CALLS_LOGGED.load(Ordering::Relaxed);
    if !crate::com::calltrace::line_due(last, now)
        || CALLS_LOGGED
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    log_line(&crate::com::calltrace::counts_line_of(call_counts()));
}

fn dump_counts(frames: u64) {
    if !trace_on() {
        return;
    }
    let mut v = call_counts();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    let lines: Vec<String> = v
        .iter()
        .map(|(n, k)| format!("{n} {:.1}/frame", *k as f64 / frames as f64))
        .collect();
    log_line(&format!(
        "d3d9 calls over {frames} presents: {}",
        lines.join(", ")
    ));
}

// ------------------------------------------------------------------ exports

/// The Wine d3d9 copy every export we do not implement forwards to (`d3d9_wine.dll`).
fn wine_d3d9() -> Option<windows::Win32::Foundation::HMODULE> {
    static M: OnceLock<Option<usize>> = OnceLock::new();
    let m = *M.get_or_init(|| {
        // SAFETY: plain library load, from the system directory only (syswow64 for 32-bit
        // processes): never a d3d9_wine.dll planted in the app's directory.
        unsafe { LoadLibraryExW(w!("d3d9_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()
            .map(|h| h.0 as usize)
    });
    m.map(|h| windows::Win32::Foundation::HMODULE(h as *mut c_void))
}

/// Whether VMMate's Direct3D 9 serves this process: the Metal executor attaches and
/// `VMMATE_D3D9` is not `wine`. Probed once (a ring attach/detach).
pub(crate) fn vmmate_enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| {
        let _ = c::LOG.set(log_line);
        let _ = c::DYN_ALLOC.set(crate::com::virtual_alloc);
        if std::env::var("VMMATE_D3D9").is_ok_and(|v| v == "wine") {
            log_line("d3d9: VMMATE_D3D9=wine, using Wine's d3d9");
            return false;
        }
        // tests: never the stand-in executor (com::executor_or_stand_in), whose thread may be
        // the first to ask: the answer holds for the whole process
        #[cfg(test)]
        let probe = crate::com::without_stand_in(new_gpu);
        #[cfg(not(test))]
        let probe = new_gpu();
        match probe {
            Some((g, true, _)) => {
                let (swizzles, packed16) = g
                    .lock()
                    .map_or((false, false), |r| (r.swizzles_views(), r.packed16()));
                c::set_view_swizzle(swizzles);
                c::set_native_formats(swizzles && packed16);
                true
            }
            _ => {
                log_line("d3d9: no Metal executor, using Wine's d3d9");
                false
            }
        }
    })
}

type Create9Fn = unsafe extern "system" fn(u32) -> *mut c_void;
type Create9ExFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Direct3DCreate9(sdk: u32) -> *mut c_void {
    through_new_detour!(D3d9, "Direct3DCreate9", Create9Fn, sdk);
    super::trace9::created("Direct3DCreate9");
    // SAFETY: forwarded unchanged.
    unsafe { create9(sdk) }
}

/// Direct3DCreate9's object (our d3d8 wraps it).
pub(crate) unsafe fn create9(sdk: u32) -> *mut c_void {
    if !vmmate_enabled() {
        // SAFETY: Wine's export with this signature.
        return unsafe {
            wine_d3d9()
                .and_then(|m| GetProcAddress(m, s!("Direct3DCreate9")))
                .map_or(std::ptr::null_mut(), |p| {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Create9Fn>(p)(sdk)
                })
        };
    }
    log_line("d3d9: vmmate Direct3D 9 (Metal)");
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    patch_d3d_qi(&d);
    crate::com::hotpatch::direct3d9(d.as_raw());
    super::trace9::object(d.as_raw(), super::trace9::Kind::D3d9);
    d.into_raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Direct3DCreate9Ex(sdk: u32, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return D3DERR_INVALIDCALL;
    }
    through_new_detour!(D3d9, "Direct3DCreate9Ex", Create9ExFn, sdk, out);
    super::trace9::created("Direct3DCreate9Ex");
    // SAFETY: forwarded unchanged (out checked non-null).
    unsafe { create9ex(sdk, out) }
}

/// `Direct3DCreate9On12Ex` (d3d9-tables-n.md NX-1, NX-1a, NX-1b): there is no Direct3D 12
/// mapping layer here, so the override list is never read, written or referenced, whatever
/// its entries say (NX-1a), and the call returns what `Direct3DCreate9Ex(sdk, out)` returns,
/// HRESULT and object (NX-1; NEEDS-SOURCE, retained, for a list whose entries all have
/// Enable9On12 FALSE).
///
/// # Safety
/// `out` is NULL or points to writable storage for one interface pointer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Direct3DCreate9On12Ex(
    sdk: u32,
    _overrides: *mut c_void,
    _override_count: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    // NX-1b (NEEDS-SOURCE, retained): a NULL out pointer is D3DERR_INVALIDCALL, nothing made
    if out.is_null() {
        return D3DERR_INVALIDCALL;
    }
    through_new_detour!(
        D3d9,
        "Direct3DCreate9On12Ex",
        unsafe extern "system" fn(u32, *mut c_void, u32, *mut *mut c_void) -> HRESULT,
        sdk,
        _overrides,
        _override_count,
        out,
    );
    // SAFETY: the export's own contract, `out` checked non-null.
    let hr = unsafe { Direct3DCreate9Ex(sdk, out) };
    if hr.is_err() {
        // NX-1b: a failed call stores NULL through the pointer
        // SAFETY: `out` checked non-null above.
        unsafe { *out = std::ptr::null_mut() };
    }
    hr
}

/// `Direct3DCreate9On12` (d3d9-tables-n.md NX-2): as [`Direct3DCreate9On12Ex`] with
/// `Direct3DCreate9` in place of `Direct3DCreate9Ex`; the object or NULL.
///
/// # Safety
/// None beyond `Direct3DCreate9`'s: the override list is never touched.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Direct3DCreate9On12(
    sdk: u32,
    _overrides: *mut c_void,
    _override_count: u32,
) -> *mut c_void {
    through_new_detour!(
        D3d9,
        "Direct3DCreate9On12",
        unsafe extern "system" fn(u32, *mut c_void, u32) -> *mut c_void,
        sdk,
        _overrides,
        _override_count,
    );
    // SAFETY: the export's own contract.
    unsafe { Direct3DCreate9(sdk) }
}

/// The export `Direct3D9EnableMaximizedWindowedModeShim` (d3d9-tables-n.md NX-3; NEEDS-SOURCE,
/// retained: the name, one 32-bit argument, the return value): 0 for every argument, and
/// nothing changes, because there is no compatibility shim to switch.
#[unsafe(no_mangle)]
pub extern "system" fn Direct3D9EnableMaximizedWindowedModeShim(_enable: u32) -> i32 {
    0
}

/// The function behind ordinal 16, which has no export name (d3d9-tables-n.md NX-4;
/// NEEDS-SOURCE, retained: the ordinal, one 32-bit argument, the return value): 0 for every
/// argument, and nothing changes, because there is one adapter and nothing to choose between.
/// The name is this crate's own; scripts/build-d3d.sh exports it by ordinal only.
#[unsafe(no_mangle)]
pub extern "system" fn d3d9_ordinal_16(_arg: u32) -> i32 {
    0
}

/// Direct3DCreate9Ex's object (`out` non-null; internal users call it directly).
pub(crate) unsafe fn create9ex(sdk: u32, out: *mut *mut c_void) -> HRESULT {
    if !vmmate_enabled() {
        // SAFETY: Wine's export with this signature.
        return unsafe {
            match wine_d3d9().and_then(|m| GetProcAddress(m, s!("Direct3DCreate9Ex"))) {
                Some(p) => {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Create9ExFn>(p)(
                        sdk, out,
                    )
                }
                None => D3DERR_NOTAVAILABLE,
            }
        };
    }
    let d: IDirect3D9Ex = Direct3D9 { ex: true }.into();
    patch_d3d_qi(&d);
    crate::com::hotpatch::direct3d9(d.as_raw());
    super::trace9::object(d.as_raw(), super::trace9::Kind::D3d9);
    // SAFETY: out checked non-null.
    unsafe { *out = d.into_raw() };
    S_OK
}

// ------------------------------------------------------------------ IDirect3D9Ex

#[implement(IDirect3D9Ex)]
pub struct Direct3D9 {
    ex: bool,
}

/// The system's modes of a D3D9 adapter format's depth (`sysmodes`, `crate::modes`).
fn screen_modes(f: D3DFORMAT) -> Vec<crate::modes::Mode> {
    match crate::modes::d3d9_depth(f.0) {
        Some(bpp) if mode_formats(f) => crate::modes::of_depth(&crate::com::sysmodes::all(), bpp),
        _ => Vec::new(),
    }
}

/// The current display mode as D3D9 reports it (its adapter format from the depth).
fn display_mode() -> D3DDISPLAYMODE {
    let m = crate::com::sysmodes::current();
    D3DDISPLAYMODE {
        Width: m.width,
        Height: m.height,
        RefreshRate: if m.hz == 0 {
            display_clock().hz()
        } else {
            m.hz
        },
        Format: D3DFORMAT(crate::modes::d3d9_format(m.bpp)),
    }
}

fn mode_formats(f: D3DFORMAT) -> bool {
    matches!(f.0, d3dfmt::X8R8G8B8 | d3dfmt::R5G6B5)
}

fn write_cstr(dst: &mut [i8], s: &str) {
    for (d, b) in dst.iter_mut().zip(s.bytes().chain(std::iter::once(0))) {
        *d = b as i8;
    }
}

/// D3DCAPS9 bits used below (d3d9caps.h names).
mod capbits {
    // filter caps
    pub const MINFPOINT: u32 = 0x100;
    pub const MINFLINEAR: u32 = 0x200;
    pub const MIPFPOINT: u32 = 0x1_0000;
    pub const MIPFLINEAR: u32 = 0x2_0000;
    pub const MAGFPOINT: u32 = 0x100_0000;
    pub const MAGFLINEAR: u32 = 0x200_0000;
}

/// What this device reports (D3DCAPS9): d3d9-tables.md section P.
fn caps() -> D3DCAPS9 {
    let mut caps = caps_for(c::caps9());
    if c::compat9() {
        compat_caps(&mut caps);
    }
    caps
}

/// VMMATE_D3D9_COMPAT's caps: vertex textures filter point or linear (min, mag and mip), the
/// set D3D10-class NVIDIA drivers report; no anisotropy in the vertex stage.
fn compat_caps(c: &mut D3DCAPS9) {
    use capbits::*;
    c.VertexTextureFilterCaps =
        MINFPOINT | MINFLINEAR | MIPFPOINT | MIPFLINEAR | MAGFPOINT | MAGFLINEAR;
}

/// [`caps`] with or without VMMATE_D3D9_CAPS (d3d9-tables.md section P). CP-1: the table's "P"
/// column field by field, for every device type and vertex processing [OWN, other device
/// types retained]; CP-4: without the switch, today's values in the three fields CP-1 names.
fn caps_for(caps_switch: bool) -> D3DCAPS9 {
    D3DCAPS9 {
        // CP-1 and CP-4: a row with a "today" value answers it without the switch
        DeviceType: D3DDEVTYPE(1),
        AdapterOrdinal: 0,
        Caps: 0,
        Caps2: 0x6002_0000,
        Caps3: 0x320,
        PresentationIntervals: 0x8000_000f,
        CursorCaps: 0,
        DevCaps: 0x19_aff0,
        PrimitiveMiscCaps: if caps_switch { 0x2f_cef2 } else { 0x2e_ccf2 },
        RasterCaps: if caps_switch { 0x773_2190 } else { 0x733_2191 },
        ZCmpCaps: 0xff,
        SrcBlendCaps: 0x3fff,
        DestBlendCaps: 0x27ff,
        AlphaCmpCaps: 0xff,
        ShadeCaps: 0x8_4208,
        TextureCaps: if caps_switch { 0x1_ecc5 } else { 0x1_ec85 },
        TextureFilterCaps: 0x703_0700,
        CubeTextureFilterCaps: 0x703_0700,
        VolumeTextureFilterCaps: 0x303_0300,
        TextureAddressCaps: 0x3f,
        VolumeTextureAddressCaps: 0x3f,
        LineCaps: 0x1f,
        MaxTextureWidth: 0x4000,
        MaxTextureHeight: 0x4000,
        MaxVolumeExtent: 0x800,
        MaxTextureRepeat: if caps_switch { 0x2000 } else { 0x8000 },
        MaxTextureAspectRatio: 0x4000,
        MaxAnisotropy: 0x10,
        MaxVertexW: 1e10,
        GuardBandLeft: -32768.0,
        GuardBandTop: -32768.0,
        GuardBandRight: if caps_switch { 32767.0 } else { 32768.0 },
        GuardBandBottom: if caps_switch { 32767.0 } else { 32768.0 },
        ExtentsAdjust: 0.0,
        StencilCaps: 0x1ff,
        FVFCaps: 0x10_0008,
        TextureOpCaps: if caps_switch { 0x3ff_ffff } else { 0x3fe_ffff },
        MaxTextureBlendStages: 8,
        MaxSimultaneousTextures: 8,
        // CP-1 and CP-4: TWEENING (0x40) with the switch (K-13)
        VertexProcessingCaps: if caps_switch { 0x17b } else { 0x13b },
        MaxActiveLights: 8,
        MaxUserClipPlanes: 6,
        // CP-3 and CP-4: four blend matrices with the switch (K-8 to K-11), no indexed blending
        MaxVertexBlendMatrices: if caps_switch { 4 } else { 0 },
        MaxVertexBlendMatrixIndex: 0,
        MaxPointSize: vmmate_d3d9::ff::max_point_size(caps_switch),
        MaxPrimitiveCount: if caps_switch { 0x7f_ffff } else { 0xff_ffff },
        MaxVertexIndex: 0xff_ffff,
        MaxStreams: 0x10,
        MaxStreamStride: if caps_switch { 0xffff } else { 0x400 },
        VertexShaderVersion: 0xfffe_0300,
        MaxVertexShaderConst: 0x100,
        PixelShaderVersion: 0xffff_0300,
        PixelShader1xMaxValue: if caps_switch { f32::MAX } else { 8.0 },
        DevCaps2: 0x51,
        MaxNpatchTessellationLevel: 0.0,
        Reserved5: 0,
        MasterAdapterOrdinal: 0,
        AdapterOrdinalInGroup: 0,
        NumberOfAdaptersInGroup: 1,
        // CP-2 and CP-4: every type but UDEC3 and DEC3N with the switch
        DeclTypes: if caps_switch { 0x33f } else { 0x322 },
        NumSimultaneousRTs: 4,
        StretchRectFilterCaps: 0x300_0300,
        VS20Caps: D3DVSHADERCAPS2_0 {
            Caps: 1,
            DynamicFlowControlDepth: 0x18,
            NumTemps: 0x20,
            StaticFlowControlDepth: 4,
        },
        PS20Caps: D3DPSHADERCAPS2_0 {
            Caps: 0x1f,
            DynamicFlowControlDepth: 0x18,
            NumTemps: 0x20,
            StaticFlowControlDepth: 4,
            NumInstructionSlots: 0x200,
        },
        // CP-1: none; VMMATE_D3D9_COMPAT adds point and linear (`compat_caps`)
        VertexTextureFilterCaps: 0,
        MaxVShaderInstructionsExecuted: if caps_switch { 0xffff_ffff } else { 0xffff },
        MaxPShaderInstructionsExecuted: if caps_switch { 0xffff_ffff } else { 0xffff },
        MaxVertexShader30InstructionSlots: 0x8000,
        MaxPixelShader30InstructionSlots: 0x8000,
    }
}

/// `CheckDeviceFormat` by vmmate-d3d9's resource rules; D3DOK_NOAUTOGEN is a success
/// code, returned through the error path of the generated shim like any HRESULT.
#[cfg(test)]
#[path = "caps9_tests.rs"]
mod caps9_tests;
#[cfg(test)]
#[path = "compat_tests.rs"]
mod compat_tests;
#[cfg(test)]
#[path = "section_o_device_tests.rs"]
mod section_o_device_tests;

/// A D3D9Ex system-memory texture or offscreen surface created with `pSharedHandle`: the
/// handle is the app's memory holding its one level (d3d9-tables-o.md OM-6: LockRect returns
/// that pointer), at OM-6b's pitch. With VMMATE_D3D9_COMPAT the image's CPU copy becomes that
/// memory; otherwise the image keeps its own copy (OM-6a).
fn app_memory(img: &Image, sh: *mut HANDLE) {
    const NYI: &str = "D3D9Ex system-memory resource on app memory (pSharedHandle)";
    // SAFETY: the app's non-null pSharedHandle (checked by the caller).
    let p = unsafe { *sh }.0.cast::<u8>();
    if !c::compat9() {
        nyi(NYI);
        return;
    }
    let (Some(ptr), Some((_, len))) = (std::ptr::NonNull::new(p), img.app_memory_layout()) else {
        return;
    };
    if !img.adopt(Box::new(AppMem { ptr, len })) {
        nyi(NYI);
    }
}

/// `*pSharedHandle` is not NULL, for `rules::check_shared`, which refuses a system-memory
/// texture or offscreen surface whose `*pSharedHandle` is NULL, with and without
/// VMMATE_D3D9_COMPAT (d3d9-tables-o.md OM-6a, OC-9).
fn shared_handle_set(sh: *mut HANDLE) -> bool {
    // SAFETY: the app's pSharedHandle, read only when non-null.
    !sh.is_null() && !unsafe { *sh }.0.is_null()
}

/// What a shared handle was written for (d3d9-tables-o.md OC-9a (b)): the kind (0 texture,
/// 1 cube texture, 2 volume texture, 3 offscreen plain surface, 4 render target, 5 depth
/// buffer), the format and the size.
type SharedDesc = (u8, u32, (u32, u32, u32));

/// The values this process's devices wrote ([`write_shared_handle`]), each with what it was
/// written for and a resource it names: the one it was written for, and each one opened with it.
/// A value names something while one of its resources is alive; the entries of released ones
/// are dropped at the next write, so the list is no longer than the live shared resources.
static SHARED: Mutex<Vec<(usize, SharedDesc, Weak<Image>)>> = Mutex::new(Vec::new());

/// A Direct3D 9Ex `Create*` in the default pool that succeeded with a non-NULL
/// `pSharedHandle` writes a value into a NULL `*pSharedHandle` (d3d9-tables-o.md OC-9): never
/// NULL, never a kernel handle's value (those are multiples of 4 below 2^24), and naming
/// nothing another device or process can open; the value is kept with `desc` and `img` for
/// OC-9a (b). A value [`open_shared`] took (OC-9a (b)) is not written again; `img`, the new
/// resource, is kept with it, so the value names something while either resource lives.
fn write_shared_handle(sh: *mut HANDLE, desc: SharedDesc, img: &Arc<Image>) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    // SAFETY: the app's pSharedHandle, read and written only when non-null.
    let Some(h) = (unsafe { sh.as_mut() }) else {
        return;
    };
    let Ok(mut s) = SHARED.lock() else {
        return;
    };
    s.retain(|(_, _, r)| r.strong_count() > 0);
    let v = if h.0.is_null() {
        let v = 0x4000_0001 | (NEXT.fetch_add(4, Ordering::Relaxed) & 0x3fff_fffc);
        *h = HANDLE(v as usize as *mut c_void);
        v as usize
    } else {
        let v = h.0 as usize;
        if !s.iter().any(|&(o, d, _)| o == v && d == desc) {
            return;
        }
        v
    };
    s.push((v, desc, Arc::downgrade(img)));
}

/// d3d9-tables-o.md OC-9a: a non-NULL `*pSharedHandle` in the default pool, or for a render
/// target or depth buffer, asks to open a shared resource. A value a device of this process
/// wrote for the same kind, format and size, while a resource it names lives, creates a new resource (Ok, the handle is not
/// written); any other value is E_INVALIDARG, nothing is created and the handle keeps its
/// value. The memory it may point at is neither read nor written.
fn open_shared(sh: *mut HANDLE, desc: SharedDesc) -> Result<()> {
    if !shared_handle_set(sh) {
        return Ok(());
    }
    // SAFETY: the app's pSharedHandle, non-null (shared_handle_set).
    let v = unsafe { *sh }.0 as usize;
    let known = SHARED.lock().is_ok_and(|s| {
        s.iter()
            .any(|(h, d, r)| *h == v && *d == desc && r.strong_count() > 0)
    });
    if known {
        Ok(())
    } else {
        Err(E_INVALIDARG.into())
    }
}

/// d3d9-tables-o.md OC-9, OC-9a: a creation with a non-NULL `pSharedHandle` that fails sets the out
/// pointer to NULL. Without Direct3D 9Ex every such creation fails. On Direct3D 9Ex it is said
/// only for a `*pSharedHandle` that is not NULL, and a texture, cube texture, volume texture or
/// buffer in the managed pool (`managed_keeps`) keeps the value. Set before the creation, which
/// writes the new object over it when it succeeds.
fn null_out_for_shared<T: Interface>(
    out: &OutRef<T>,
    sh: *mut HANDLE,
    ex: bool,
    managed_keeps: bool,
) {
    if sh.is_null() || (ex && (!shared_handle_set(sh) || managed_keeps)) {
        return;
    }
    // SAFETY: an OutRef of an interface is a transparent pointer to the application's interface
    // pointer (windows-core's OutRef, Abi = *mut c_void), written only when it is not NULL.
    let p: *mut *mut c_void = unsafe { std::mem::transmute_copy(out) };
    // SAFETY: the application's out pointer, which a creation writes; written only when non-NULL.
    if let Some(p) = unsafe { p.as_mut() } {
        *p = std::ptr::null_mut();
    }
}

/// The app's memory of a D3D9Ex system-memory resource (`app_memory`): a pointer, with a
/// slice built only for the duration of each access of the image's CPU store (the app may
/// write the memory at any time, outside Lock too).
#[derive(Debug)]
struct AppMem {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
}

// SAFETY: a plain address of the app's memory; every access goes through the image's CPU
// store mutex.
unsafe impl Send for AppMem {}

impl vmmate_d3d9::cpustore::AppMemory for AppMem {
    fn bytes(&self) -> &[u8] {
        // SAFETY: D3D9Ex's contract for system-memory resources on app memory: the memory
        // holds the whole level (D3D9's pitch, `Format::level_bytes` = `len`) and stays valid
        // until the resource's final Release, after which the store is not touched.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `bytes`; the slice lives only while the store's mutex is held.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

fn check_format(usage: u32, rtype: i32, f: u32) -> Result<()> {
    match rules::check_device_format_ext(usage, rtype as u32, f, c::ext9(f)) {
        Ok(rules::Support::Yes) => Ok(()),
        Ok(rules::Support::NoAutogen) => Err(HRESULT(rules::D3DOK_NOAUTOGEN).into()),
        Err(e) => Err(hr(e)),
    }
}

impl Direct3D9_Impl {
    fn get_adapter_count(&self) -> u32 {
        1
    }
    fn get_adapter_identifier(
        &self,
        adapter: u32,
        _flags: u32,
        id: *mut D3DADAPTER_IDENTIFIER9,
    ) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let id = unsafe { id.as_mut() }
            .filter(|_| adapter == 0)
            .ok_or_else(invalid)?;
        *id = D3DADAPTER_IDENTIFIER9::default();
        write_cstr(&mut id.Driver, "vmmate_d3d.dll");
        // the one identity DXGI, win32u's registry and WMI report (crate::gpuident)
        let gi = crate::gpuident::get();
        let mut desc = [0u8; 512];
        crate::gpuident::copy_ansi(&mut desc, &gi.name);
        for (d, b) in id.Description.iter_mut().zip(desc) {
            *d = b as i8;
        }
        write_cstr(&mut id.DeviceName, "\\\\.\\DISPLAY1");
        id.DriverVersion = gi.driver_version as i64;
        id.VendorId = gi.vendor;
        id.DeviceId = gi.device;
        id.SubSysId = gi.subsys;
        id.Revision = gi.revision;
        id.DeviceIdentifier = GUID::from_u128(0x766d_6d00_d3d9_4e65_9a5c_766d_6d61_7465);
        id.WHQLLevel = 1;
        Ok(())
    }
    fn get_adapter_mode_count(&self, adapter: u32, f: D3DFORMAT) -> u32 {
        if adapter != 0 {
            return 0;
        }
        screen_modes(f).len() as u32
    }
    fn enum_adapter_modes(
        &self,
        adapter: u32,
        f: D3DFORMAT,
        mode: u32,
        out: *mut D3DDISPLAYMODE,
    ) -> Result<()> {
        let modes = screen_modes(f);
        let m = *modes
            .get(mode as usize)
            .filter(|_| adapter == 0)
            .ok_or_else(invalid)?;
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = D3DDISPLAYMODE {
            Width: m.width,
            Height: m.height,
            RefreshRate: if m.hz == 0 {
                display_clock().hz()
            } else {
                m.hz
            },
            Format: f,
        };
        Ok(())
    }
    fn get_adapter_display_mode(&self, adapter: u32, out: *mut D3DDISPLAYMODE) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }
            .filter(|_| adapter == 0)
            .ok_or_else(invalid)?;
        *out = display_mode();
        Ok(())
    }
    fn check_device_type(
        &self,
        adapter: u32,
        ty: D3DDEVTYPE,
        af: D3DFORMAT,
        bf: D3DFORMAT,
        w: BOOL,
    ) -> Result<()> {
        if adapter != 0 || ty.0 != 1 {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        // D3D9: the adapter (display) format is one a display scans out (10-bit only full
        // screen, and full screen only with modes of it); a windowed back buffer is
        // converted to it (UNKNOWN: the display format), a full-screen one is the display
        // format or its alpha twin.
        let windowed = w.as_bool();
        let display = matches!(
            af.0,
            d3dfmt::X8R8G8B8 | d3dfmt::R5G6B5 | d3dfmt::X1R5G5B5 | d3dfmt::A2R10G10B10
        );
        let twin = |f: u32| match f {
            d3dfmt::X8R8G8B8 => d3dfmt::A8R8G8B8,
            d3dfmt::X1R5G5B5 => d3dfmt::A1R5G5B5,
            f => f,
        };
        let bb = if bf.0 == 0 && windowed { af.0 } else { bf.0 };
        let ok = display
            && !(windowed && af.0 == d3dfmt::A2R10G10B10)
            && (windowed || mode_formats(af))
            && fmt::is_display(bb)
            && if windowed {
                self.check_device_format_conversion(adapter, ty, D3DFORMAT(bb), af)
                    .is_ok()
            } else {
                bb == af.0 || bb == twin(af.0)
            };
        if c::tracing() {
            c::log(&format!(
                "d3d9: CheckDeviceType {:#x}/{:#x} -> {ok}",
                af.0, bf.0
            ));
        }
        if !ok {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        Ok(())
    }
    fn check_device_format(
        &self,
        adapter: u32,
        ty: D3DDEVTYPE,
        af: D3DFORMAT,
        usage: u32,
        rtype: D3DRESOURCETYPE,
        f: D3DFORMAT,
    ) -> Result<()> {
        // d3d9-tables-o.md OF-1: one adapter; HAL, REF and SW need an adapter format, NULLREF
        // does not look at it. OF-1a: device types 1 to 4 only, SW offers nothing, resource
        // types 1 to 5 only, and on HAL and REF only the four display formats are adapter formats
        // (X8R8G8B8, R5G6B5, X1R5G5B5, A2R10G10B10; every other value is NA).
        if adapter != 0 || !(1..=4).contains(&ty.0) || (ty.0 != 4 && af.0 == 0) {
            return Err(invalid());
        }
        if ty.0 == 3 {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        if !(1..=5).contains(&rtype.0) {
            return Err(invalid());
        }
        if ty.0 != 4
            && !matches!(
                af.0,
                d3dfmt::X8R8G8B8 | d3dfmt::R5G6B5 | d3dfmt::X1R5G5B5 | d3dfmt::A2R10G10B10
            )
        {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        let r = check_format(usage, rtype.0, f.0);
        if c::tracing() {
            c::log(&format!(
                "d3d9: CheckDeviceFormat {:#x} usage {usage:#x} type {} -> {}",
                f.0,
                rtype.0,
                r.as_ref()
                    .map_or_else(|e| e.code().0 == rules::D3DOK_NOAUTOGEN, |_| true)
            ));
        } else if let Err(e) = &r
            && e.code().0 != rules::D3DOK_NOAUTOGEN
        {
            c::log(&format!(
                "d3d9: CheckDeviceFormat {:#x} usage {usage:#x} type {} not available",
                f.0, rtype.0
            ));
        }
        r
    }
    fn check_device_multi_sample_type(
        &self,
        _a: u32,
        _t: D3DDEVTYPE,
        f: D3DFORMAT,
        _w: BOOL,
        ms: D3DMULTISAMPLE_TYPE,
        q: *mut u32,
    ) -> Result<()> {
        if super::msaa_on() {
            // SAFETY: optional app out pointer.
            let q = unsafe { q.as_mut() };
            return match vmmate_d3d9::msaa::check_multisample_type(f.0, ms.0 as u32) {
                Ok(levels) => {
                    if let Some(q) = q {
                        *q = levels;
                    }
                    Ok(())
                }
                Err(e) => {
                    if e == rules::D3DERR_NOTAVAILABLE
                        && let Some(q) = q
                    {
                        *q = 1;
                    }
                    Err(hr(e))
                }
            };
        }
        if ms.0 == 0 {
            // SAFETY: optional app out pointer.
            if let Some(q) = unsafe { q.as_mut() } {
                *q = 1;
            }
            return Ok(());
        }
        Err(D3DERR_NOTAVAILABLE.into())
    }
    fn check_depth_stencil_match(
        &self,
        _a: u32,
        _t: D3DDEVTYPE,
        _af: D3DFORMAT,
        _rf: D3DFORMAT,
        df: D3DFORMAT,
    ) -> Result<()> {
        match fmt::info_ext(df.0, vmmate_d3d9::format::Ext::msaa(super::msaa_on())) {
            Some(i) if i.depth => Ok(()),
            _ => Err(D3DERR_NOTAVAILABLE.into()),
        }
    }
    fn check_device_format_conversion(
        &self,
        a: u32,
        ty: D3DDEVTYPE,
        s: D3DFORMAT,
        t: D3DFORMAT,
    ) -> Result<()> {
        res(rules::check_format_conversion(a, ty.0 as u32, s.0, t.0))
    }
    fn get_device_caps(&self, adapter: u32, _t: D3DDEVTYPE, out: *mut D3DCAPS9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }
            .filter(|_| adapter == 0)
            .ok_or_else(invalid)?;
        *out = caps();
        Ok(())
    }
    fn get_adapter_monitor(&self, _adapter: u32) -> HMONITOR {
        // SAFETY: plain call.
        unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }
    }
    fn create_device(
        &self,
        adapter: u32,
        ty: D3DDEVTYPE,
        focus: HWND,
        flags: u32,
        pp: *mut D3DPRESENT_PARAMETERS,
        out: OutRef<IDirect3DDevice9>,
    ) -> Result<()> {
        let d = self.new_device(adapter, ty, focus, flags, pp, false, None)?;
        out.write(Some(d.cast()?))
    }
    fn get_adapter_mode_count_ex(&self, adapter: u32, _f: *const D3DDISPLAYMODEFILTER) -> u32 {
        self.get_adapter_mode_count(adapter, D3DFORMAT(d3dfmt::X8R8G8B8))
    }
    fn enum_adapter_modes_ex(
        &self,
        adapter: u32,
        _f: *const D3DDISPLAYMODEFILTER,
        mode: u32,
        out: *mut D3DDISPLAYMODEEX,
    ) -> Result<()> {
        let mut m = D3DDISPLAYMODE::default();
        self.enum_adapter_modes(adapter, D3DFORMAT(d3dfmt::X8R8G8B8), mode, &mut m)?;
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        out.Width = m.Width;
        out.Height = m.Height;
        out.RefreshRate = m.RefreshRate;
        out.Format = m.Format;
        out.ScanLineOrdering = D3DSCANLINEORDERING(1);
        Ok(())
    }
    fn get_adapter_display_mode_ex(
        &self,
        adapter: u32,
        out: *mut D3DDISPLAYMODEEX,
        rot: *mut D3DDISPLAYROTATION,
    ) -> Result<()> {
        let mut m = D3DDISPLAYMODE::default();
        self.get_adapter_display_mode(adapter, &mut m)?;
        // SAFETY: app-provided out pointers.
        unsafe {
            if let Some(out) = out.as_mut() {
                out.Width = m.Width;
                out.Height = m.Height;
                out.RefreshRate = m.RefreshRate;
                out.Format = m.Format;
                out.ScanLineOrdering = D3DSCANLINEORDERING(1);
            }
            if let Some(r) = rot.as_mut() {
                *r = D3DDISPLAYROTATION(1);
            }
        }
        Ok(())
    }
    fn create_device_ex(
        &self,
        adapter: u32,
        ty: D3DDEVTYPE,
        focus: HWND,
        flags: u32,
        pp: *mut D3DPRESENT_PARAMETERS,
        mode: *mut D3DDISPLAYMODEEX,
        out: OutRef<IDirect3DDevice9Ex>,
    ) -> Result<()> {
        // d3d9-tables-n.md NR-7a (WIN, run 13): the display mode argument is checked as ResetEx
        // checks it, and a refusal creates nothing; a fullscreen device switches to the mode
        // named (NF-4 (4))
        // SAFETY: app-provided pointers, NULL or live structures.
        let (p, m) = unsafe { (pp.as_ref().ok_or_else(invalid)?, mode.as_ref()) };
        let mode = reset_ex_mode(p, m)?;
        let d = self.new_device(adapter, ty, focus, flags, pp, true, mode)?;
        out.write(Some(d))
    }
    fn get_adapter_luid(&self, _adapter: u32, luid: *mut LUID) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let l = unsafe { luid.as_mut() }.ok_or_else(invalid)?;
        *l = LUID {
            LowPart: 0x766d_6d00,
            HighPart: 0,
        };
        Ok(())
    }

    fn new_device(
        &self,
        adapter: u32,
        ty: D3DDEVTYPE,
        focus: HWND,
        flags: u32,
        pp: *mut D3DPRESENT_PARAMETERS,
        ex: bool,
        mode: Option<crate::modes::Mode>,
    ) -> Result<IDirect3DDevice9Ex> {
        // diagnostics start before the first device is made; init runs once
        crate::com::diag::init();
        if adapter != 0 {
            return Err(invalid());
        }
        // SAFETY: app-provided in/out parameters.
        let pp = unsafe { pp.as_mut() }.ok_or_else(invalid)?;
        // the swap chain's shape is checked before anything is made or filled, so a refused
        // call leaves the caller's structure as it was (d3d9-tables-n.md NP-5a; NEEDS-SOURCE,
        // retained); D3DFMT_UNKNOWN is written as D3DFMT_X8R8G8B8 first (NP-5a, WIN)
        if pp.BackBufferFormat.0 == 0 {
            pp.BackBufferFormat = D3DFORMAT(d3dfmt::X8R8G8B8);
        }
        check_present_params(pp, ex || self.ex)?;
        // D9N §6f S3 (rev 2 H4): the native device first, after the checks and the fills; a
        // refusal makes today's Device9
        #[cfg(target_arch = "x86")]
        {
            let d3d: IDirect3D9 = self.to_interface::<IDirect3D9Ex>().cast()?;
            if let Some(made) =
                face9::create(&d3d, adapter, ty, focus, flags, pp, ex || self.ex, mode)
            {
                return made;
            }
        }
        let (gpu, executor, fence_wait) =
            new_gpu().ok_or_else(|| Error::from(D3DERR_NOTAVAILABLE))?;
        if !executor {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        let d3d: IDirect3D9 = self.to_interface::<IDirect3D9Ex>().cast()?;
        // SAFETY: the cell lives in the device, which holds `gpu` (the recorder owning the ring).
        let progress = crate::com::rec(&gpu, |r| unsafe { r.progress_cell() });
        let graveyard = Arc::new(Graveyard::default());
        let hwnd = if pp.hDeviceWindow.0.is_null() {
            focus
        } else {
            pp.hDeviceWindow
        };
        fill_present_params(pp, hwnd);
        let core = Core::new(
            graveyard.clone(),
            pp.BackBufferWidth,
            pp.BackBufferHeight,
            pp.EnableAutoDepthStencil.as_bool(),
        );
        let dev = Device9 {
            d3d,
            ex: ex || self.ex,
            params: D3DDEVICE_CREATION_PARAMETERS {
                AdapterOrdinal: 0,
                DeviceType: ty,
                hFocusWindow: focus,
                BehaviorFlags: flags,
            },
            gpu,
            fence_wait,
            progress,
            graveyard,
            core: Mutex::new(core),
            com: Mutex::new(Bound::default()),
            swapchain: Mutex::new(None),
            in_scene: AtomicU32::new(0),
            recording: Mutex::new(None),
            pacer: Mutex::new(FramePacer::new(
                display_clock(),
                vblank::DEFAULT_MAX_LATENCY,
            )),
            frames: AtomicU64::new(0),
            fs: fs9::Fs9::new(ex || self.ex, flags),
            max_latency: AtomicU32::new(0),
            gpu_priority: std::sync::atomic::AtomicI32::new(0),
            default_pool: Arc::new(AtomicU32::new(0)),
            cursor: Mutex::new(Cursor9::default()),
            gamma: Mutex::new(Gamma9::default()),
        };
        let obj: IDirect3DDevice9Ex = dev.into();
        patch_create_query(&obj);
        if let Ok(u) = obj.cast::<IUnknown>() {
            crate::com::retval_guards::install_Device9(&u);
        }
        crate::com::patch_slots(
            obj.as_raw(),
            &[
                (
                    std::mem::offset_of!(IDirect3DDevice9Ex_Vtbl, base__.base__.Release),
                    device_release as *const () as usize,
                    &ORIG_DEVICE_RELEASE,
                ),
                (
                    std::mem::offset_of!(IDirect3DDevice9Ex_Vtbl, base__.base__.QueryInterface),
                    device_qi as *const () as usize,
                    &ORIG_DEVICE_QI,
                ),
            ],
        );
        patch_unk_qi(
            &obj,
            device_unk_qi as *const () as usize,
            &ORIG_DEVICE_UNK_QI,
        );
        crate::com::hotpatch::device9(obj.as_raw());
        super::trace9::object(obj.as_raw(), super::trace9::Kind::Device);
        let d = obj.cast_object_ref::<Device9>()?;
        d.reset_swapchain(&obj, pp, mode)?;
        if flags & super::D3DCREATE_FPU_PRESERVE == 0 && super::fpu_setup9() {
            super::fpu_setup();
        }
        Ok(obj)
    }
}

/// The display mode argument of ResetEx and CreateDeviceEx (d3d9-tables-n.md NR-7a; WIN for both, run 13): with fullscreen parameters
/// a NULL mode is refused, with windowed parameters a mode is refused, and so is a mode whose
/// size differs from the back buffer's as the application passed it, each with
/// D3DERR_INVALIDCALL (Microsoft's ResetEx page, as NR-7a quotes it: "This value must be
/// provided for fullscreen applications, but can be NULL for windowed applications";
/// NEEDS-SOURCE, retained: the HRESULT, and the refusal of a mode with windowed parameters and
/// of another size). Otherwise the mode the display goes to (NF-4 (4)): its size, the colour
/// depth of its Format and its RefreshRate; None for windowed parameters.
fn reset_ex_mode(
    p: &D3DPRESENT_PARAMETERS,
    m: Option<&D3DDISPLAYMODEEX>,
) -> Result<Option<crate::modes::Mode>> {
    let m = m.map(|m| r9::ModeArg {
        width: m.Width,
        height: m.Height,
        format: m.Format.0,
        refresh: m.RefreshRate,
    });
    res(r9::reset_ex_mode(&present_params(p), m))
}

/// d3d9-tables-n.md NL-4, before every other check of Present: the refusal, if any. A Direct3D
/// 9Ex device that is not operational is occluded, and so is an operational one whose fullscreen
/// device window a Reset left minimized with no watch (NL-3a (a), WIN run 17;
/// `minimized_unwatched` is asked only then); a Direct3D 9 device that is not operational answers
/// D3DERR_DEVICELOST, and D3DERR_INVALIDCALL after a failed Reset (NR-5; WIN).
fn present_refusal(
    ex: bool,
    state: u32,
    minimized_unwatched: impl FnOnce() -> bool,
) -> Option<HRESULT> {
    r9::present_refusal(ex, state, minimized_unwatched).map(HRESULT)
}

const _: () = assert!(
    fs9::STATE_OK == r9::STATE_OK
        && fs9::STATE_LOST == r9::STATE_LOST
        && fs9::STATE_FAILED == r9::STATE_FAILED,
    "rules9's fullscreen states are fullscreen9's"
);
#[cfg(test)]
thread_local! {
    /// Tests: this thread's calls find every device removed by the executor.
    pub(super) static REMOVED_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Present's answer once the executor removed the device (`VMMATE_GPU_REMOVE_LATCH`, as D3D11's
/// DXGI_ERROR_DEVICE_REMOVED): D3DERR_DEVICELOST for Direct3D 9, whose TestCooperativeLevel then
/// stays lost, and D3DERR_DEVICEHUNG for 9Ex (CheckDeviceState answers the same); Reset and
/// ResetEx refuse with it too.
fn removed_hr(ex: bool) -> HRESULT {
    if ex {
        D3DERR_DEVICEHUNG_HR
    } else {
        D3DERR_DEVICELOST_HR
    }
}

/// d3d9-tables-n.md NL-5 (a), implicit swap chain windowed (WIN): occluded for a minimized
/// window and for a value that is no window, not for NULL, the device window or another window.
fn cds_windowed(window: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
    // SAFETY: plain calls; any value may be passed.
    !window.0.is_null()
        && unsafe { !IsWindow(Some(window)).as_bool() || IsIconic(window).as_bool() }
}

/// d3d9-tables-n.md NL-5a (WIN), implicit swap chain windowed and not occluded: the mode-changed
/// answer after a Direct3D 9Ex Reset from fullscreen to windowed, until a Reset succeeds.
fn cds_mode_changed(mode_changed: bool) -> bool {
    mode_changed
}

/// d3d9-tables-n.md NL-5 (b) (WIN, run 17), implicit swap chain fullscreen and the argument its
/// device window: occluded from NL-2's handling of a deactivation until the next Reset or
/// ResetEx that succeeds or NL-3 (`Focus::occluded`), also while Present answers S_OK (a
/// separate device window, NL-2), and not otherwise, also after a Reset that left the window
/// minimized (NL-3a).
fn cds_own_window(occluded: bool) -> bool {
    occluded
}

/// d3d9-tables-n.md NL-5 (c), implicit swap chain fullscreen and any other argument, NULL
/// included: occluded while the device is operational (the display is in its fullscreen mode,
/// also while the device window is minimized; WIN, run 17), not occluded otherwise, and not
/// occluded either once the watched focus window has been destroyed and a ResetEx has taken the
/// device fullscreen again (`unwatched`; WIN, run 20), although it is operational then. The
/// record sides against Microsoft's sentence for NULL, which names another device's fullscreen
/// ownership.
fn cds_other_window(operational: bool, unwatched: bool) -> bool {
    operational && !unwatched
}

/// The fields of `pp` the rules read ([`r9::PresentParams`]).
fn present_params(pp: &D3DPRESENT_PARAMETERS) -> r9::PresentParams {
    r9::PresentParams {
        width: pp.BackBufferWidth,
        height: pp.BackBufferHeight,
        format: pp.BackBufferFormat.0,
        count: pp.BackBufferCount,
        multisample: pp.MultiSampleType.0 as u32,
        multisample_quality: pp.MultiSampleQuality,
        swap_effect: pp.SwapEffect.0 as u32,
        windowed: pp.Windowed.as_bool(),
        auto_depth_stencil: pp.EnableAutoDepthStencil.as_bool(),
        auto_depth_stencil_format: pp.AutoDepthStencilFormat.0,
        flags: pp.Flags,
        interval: pp.PresentationInterval,
    }
}

/// The swap chain shape and presentation interval rules ([`r9::check_present_params`]).
fn check_present_params(pp: &D3DPRESENT_PARAMETERS, ex: bool) -> Result<()> {
    res(r9::check_present_params(&present_params(pp), ex))
}

/// Fills the defaults D3D9 writes back into D3DPRESENT_PARAMETERS
/// ([`r9::fill_present_params`], with `hwnd`'s client rectangle).
fn fill_present_params(pp: &mut D3DPRESENT_PARAMETERS, hwnd: HWND) {
    let mut p = present_params(pp);
    r9::fill_present_params(&mut p, || {
        let mut r = RECT::default();
        // SAFETY: valid out pointer; a bad hwnd leaves the rect empty.
        let _ = unsafe { GetClientRect(hwnd, &mut r) };
        [r.left, r.top, r.right, r.bottom]
    });
    pp.BackBufferWidth = p.width;
    pp.BackBufferHeight = p.height;
    pp.BackBufferFormat = D3DFORMAT(p.format);
    pp.BackBufferCount = p.count;
}

// ------------------------------------------------------------------ CreateQuery(NULL)

/// D3D9 apps ask whether a query type is supported with `CreateQuery(type, NULL)`;
/// windows-rs' vtable shim would write the new query through that NULL pointer. The
/// device's vtable is replaced by a copy whose CreateQuery answers NULL itself.
static ORIGINAL_CREATE_QUERY: OnceLock<usize> = OnceLock::new();
static PATCHED_VTABLE: OnceLock<usize> = OnceLock::new();

unsafe extern "system" fn create_query_checked(
    this: *mut c_void,
    ty: D3DQUERYTYPE,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return if query_supported(ty.0) {
            S_OK
        } else {
            D3DERR_NOTAVAILABLE
        };
    }
    let Some(f) = ORIGINAL_CREATE_QUERY.get() else {
        return D3DERR_INVALIDCALL;
    };
    // SAFETY: the original shim of the same signature.
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, D3DQUERYTYPE, *mut *mut c_void) -> HRESULT =
            std::mem::transmute(*f);
        f(this, ty, out)
    }
}

// Getters of bound objects (GetTexture, GetVertexDeclaration, GetVertexShader, GetPixelShader,
// GetIndices) return D3D_OK with NULL when nothing is bound; windows-rs' shims only write the out
// pointer for an object, so the patched vtable clears it first: a caller may preset the out pointer
// to a garbage value and must not get it back. No section: a robustness rule of ours.
type Get1Fn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type Get2Fn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT;
static ORIGINAL_GETTERS: OnceLock<[usize; 5]> = OnceLock::new();

macro_rules! null_first {
    ($name:ident, $i:expr) => {
        unsafe extern "system" fn $name(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
            if out.is_null() {
                return D3DERR_INVALIDCALL;
            }
            // SAFETY: the app's out pointer (checked non-null); the original shim of the
            // same signature, saved before the vtable was patched.
            unsafe {
                *out = std::ptr::null_mut();
                match ORIGINAL_GETTERS.get() {
                    Some(o) => std::mem::transmute::<usize, Get1Fn>(o[$i])(this, out),
                    None => D3DERR_INVALIDCALL,
                }
            }
        }
    };
}
null_first!(get_vertex_declaration_null, 1);
null_first!(get_vertex_shader_null, 2);
null_first!(get_pixel_shader_null, 3);
null_first!(get_indices_null, 4);

unsafe extern "system" fn get_texture_null(
    this: *mut c_void,
    stage: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return D3DERR_INVALIDCALL;
    }
    // SAFETY: as in `null_first!`.
    unsafe {
        *out = std::ptr::null_mut();
        match ORIGINAL_GETTERS.get() {
            Some(o) => std::mem::transmute::<usize, Get2Fn>(o[0])(this, stage, out),
            None => D3DERR_INVALIDCALL,
        }
    }
}

fn patch_create_query(obj: &IDirect3DDevice9Ex) {
    let raw = obj.as_raw();
    // SAFETY: a COM object's first word is its vtable pointer; the copy is leaked once
    // (all devices share windows-rs' one vtable for Device9) and outlives every object.
    unsafe {
        let slot = raw as *mut *const IDirect3DDevice9Ex_Vtbl;
        let orig = *slot;
        let patched = *PATCHED_VTABLE.get_or_init(|| {
            let mut copy: IDirect3DDevice9Ex_Vtbl = std::ptr::read(orig);
            let _ = ORIGINAL_CREATE_QUERY.set(copy.base__.CreateQuery as usize);
            copy.base__.CreateQuery = std::mem::transmute::<
                *const (),
                unsafe extern "system" fn(*mut c_void, D3DQUERYTYPE, *mut *mut c_void) -> HRESULT,
            >(create_query_checked as *const ());
            let b = &mut copy.base__;
            let _ = ORIGINAL_GETTERS.set([
                b.GetTexture as usize,
                b.GetVertexDeclaration as usize,
                b.GetVertexShader as usize,
                b.GetPixelShader as usize,
                b.GetIndices as usize,
            ]);
            b.GetTexture = std::mem::transmute::<*const (), Get2Fn>(get_texture_null as *const ());
            b.GetVertexDeclaration =
                std::mem::transmute::<*const (), Get1Fn>(get_vertex_declaration_null as *const ());
            b.GetVertexShader =
                std::mem::transmute::<*const (), Get1Fn>(get_vertex_shader_null as *const ());
            b.GetPixelShader =
                std::mem::transmute::<*const (), Get1Fn>(get_pixel_shader_null as *const ());
            b.GetIndices = std::mem::transmute::<*const (), Get1Fn>(get_indices_null as *const ());
            Box::into_raw(Box::new(copy)) as usize
        });
        *slot = patched as *const IDirect3DDevice9Ex_Vtbl;
    }
}

fn query_supported(ty: i32) -> bool {
    // EVENT, OCCLUSION; TIMESTAMP, TIMESTAMPDISJOINT, TIMESTAMPFREQ with VMMATE_GPU_TIMESTAMPS=1
    matches!(ty, 8 | 9) || (matches!(ty, 10..=12) && crate::recorder::ts::switch_on())
}

const Q_TIMESTAMP: i32 = 10;
const Q_TIMESTAMPDISJOINT: i32 = 11;
const Q_TIMESTAMPFREQ: i32 = 12;

// ------------------------------------------------------------------ device

/// COM references of bound objects (what the Get* calls return; D3D9 holds them).
#[derive(Default)]
///
/// Bindings are counted (D3D9 keeps a bound object alive after the app released it, and
/// Get* returns it). A bound object's own device reference would then keep the device
/// alive after the app released it: `device_release` drops the bindings when only they
/// hold the device.
struct Bound {
    /// What state blocks capture and apply (stateblock.rs).
    binds: sb::Binds<Bound>,
    rts: [Option<SurfHeld>; 4],
    ds: Option<SurfHeld>,
    auto_ds: Option<SurfObj>,
}

/// A bound surface: implicit ones by their owner's internal reference (their app-visible
/// count stays alone), app surfaces counted.
#[derive(Clone)]
enum SurfHeld {
    Implicit(SurfObj),
    App(IDirect3DSurface9),
}

impl SurfHeld {
    fn of(s: &IDirect3DSurface9) -> Result<Self> {
        let o = s.cast_object::<Surface9>()?;
        if o.public.is_some() {
            Ok(SurfHeld::Implicit(o))
        } else {
            Ok(SurfHeld::App(s.clone()))
        }
    }
    fn get(&self) -> Option<IDirect3DSurface9> {
        match self {
            SurfHeld::Implicit(o) => Some(o.to_interface()),
            SurfHeld::App(s) => Some(s.clone()),
        }
    }
}

impl sb::Holds for Bound {
    type Tex = Held;
    type Vb = Bind<IDirect3DVertexBuffer9>;
    type Ib = Bind<IDirect3DIndexBuffer9>;
    type Decl = Bind<IDirect3DVertexDeclaration9>;
    type Shader = Held;
}

impl Bound {
    /// The objects the bindings hold (each holds one device reference), with whether
    /// the binding is private (`binds`: the object's reported count leaves it out).
    fn counted(&self) -> Vec<(*mut c_void, bool)> {
        let mut v: Vec<(*mut c_void, bool)> = Vec::new();
        v.extend(
            self.binds
                .textures
                .iter()
                .flatten()
                .map(|x| (x.raw as *mut c_void, true)),
        );
        let b = &self.binds;
        v.extend(b.streams.iter().flatten().map(|x| (x.as_raw(), true)));
        v.extend(b.indices.iter().map(|x| (x.as_raw(), true)));
        v.extend(b.decl.iter().map(|x| (x.as_raw(), true)));
        v.extend(b.vs.iter().map(|x| (x.raw as *mut c_void, true)));
        v.extend(b.ps.iter().map(|x| (x.raw as *mut c_void, true)));
        for h in self.rts.iter().flatten().chain(self.ds.iter()) {
            if let SurfHeld::App(s) = h {
                // a level surface's count is its texture's: list the texture (which
                // holds the device reference), once per bound surface
                // SAFETY: the binding keeps the surface live.
                match unsafe { level_owner(s.as_raw()) } {
                    Some(t) => v.push((t as *mut c_void, false)),
                    None => v.push((s.as_raw(), false)),
                }
            }
        }
        v
    }
}

/// The current reference count of a COM object (AddRef + Release through its vtable).
///
/// # Safety
/// `p` is a live COM interface pointer.
unsafe fn ref_count(p: *mut c_void) -> u32 {
    // SAFETY: per the contract.
    unsafe {
        let u = IUnknown::from_raw_borrowed(&p).map(|u| u.vtable());
        match u {
            Some(vt) => {
                let n = (vt.AddRef)(p);
                (vt.Release)(p);
                n.saturating_sub(1)
            }
            None => 0,
        }
    }
}

static ORIG_DEVICE_RELEASE: AtomicUsize = AtomicUsize::new(0);

/// The Direct3D 8 face's CreateVertexShader makes its converted declaration here (`els`: the
/// D3DVERTEXELEMENT9 bytes of d3d8 `elements9`, the end included) instead of through
/// CreateVertexDeclaration: D8-3, FV-5 is not applied to converted elements, and a register
/// bound twice is refused with D3DERR_INVALIDCALL (no shader is made), as is what would be
/// unsafe (`fvf::parse_converted_decl`); `out` is set only on success.
pub(crate) fn create_converted_declaration(
    dev: *mut c_void,
    els: &[u8],
    out: &mut *mut c_void,
) -> i32 {
    // D9N §4 item 10: a native inner device makes it through the private CREATE_CONVERTED_DECL
    #[cfg(target_arch = "x86")]
    if let Some(hr) = face9::converted_declaration(dev, els, out) {
        return hr;
    }
    // SAFETY: `dev` is the Direct3D 8 device's own D3D9 device, alive for this call.
    let Some(d) = (unsafe { IDirect3DDevice9::from_raw_borrowed(&dev) }) else {
        return D3DERR_INVALIDCALL.0;
    };
    let made = d.cast_object_ref::<Device9>().and_then(|d| {
        let elems = res(fvf::parse_converted_decl(
            |i| {
                let mut b = [0; 8];
                b.copy_from_slice(&els[i * 8..i * 8 + 8]);
                b
            },
            fvf::DECL_READ_MAX.min(els.len() / 8),
        ))?;
        d.new_declaration(elems)
    });
    match made {
        Ok(decl) => {
            *out = decl.into_raw();
            0
        }
        Err(e) => e.code().0,
    }
}

/// The device's Release: when the references left would all be the device references of
/// objects only its bindings still hold (the app released the device and them), the
/// bindings are dropped with it, so the device and those objects are freed (D3D9 frees
/// a device when its app references are gone, bound objects or not).
unsafe extern "system" fn device_release(this: *mut c_void) -> u32 {
    // SAFETY: the saved original slot.
    let orig = unsafe {
        std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_DEVICE_RELEASE))
    };
    // SAFETY: called through our device vtable.
    let dev = unsafe { IDirect3DDevice9::from_raw_borrowed(&this) }
        .and_then(|d| d.cast_object_ref::<Device9>().ok());
    let Some(dev) = dev else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    let taken = {
        // try_lock: a binding change (holding the lock) may drop the last reference of
        // an object, which releases the device from inside it
        let Ok(mut b) = dev.com.try_lock() else {
            // SAFETY: the original Release.
            return unsafe { orig(this) };
        };
        let objs = b.counted();
        let mut only_bound = 0u32;
        let mut seen: Vec<*mut c_void> = Vec::new();
        for &(o, _) in &objs {
            if seen.contains(&o) {
                continue;
            }
            seen.push(o);
            // private bindings are not in the reported count: only bound when the count
            // is the object's counted (surface) bindings
            let held = objs.iter().filter(|&&(x, p)| x == o && !p).count() as u32;
            // SAFETY: the binding holds it.
            if unsafe { ref_count(o) } == held {
                only_bound += 1;
            }
        }
        // SAFETY: `this` is live (the caller holds the reference being released).
        let n = unsafe { ref_count(this) };
        if c::tracing() && n <= 16 {
            log_line(&format!(
                "d3d9: device release: {n} references, {} bound objects, {only_bound} held only by bindings",
                objs.len()
            ));
        }
        if only_bound > 0 && n == only_bound + 1 {
            Some((std::mem::take(&mut *b), only_bound))
        } else {
            None
        }
    };
    // SAFETY: the original Release.
    let left = unsafe { orig(this) };
    match taken {
        // dropping the bindings releases the objects and with them the device's last
        // references: the app's Release reports 0, as D3D9's does
        Some((bindings, refs)) => {
            drop(bindings);
            left.saturating_sub(refs)
        }
        None => left,
    }
}

/// The most shader constants one recorded set can name: the largest constant file (vertex
/// shader floats). A longer app count fails the set anyway; this bounds the keys it touches.
const RECORDED_CONSTANTS: usize = vmmate_d3d9::abi::VS_FLOAT_CONSTANTS as usize;

/// A set made while a state block records (`Device9_Impl::touch`): on drop, after the
/// set's own locks are gone, its new values go to the recording and the device's state
/// is put back. Lock order: recording, core, bindings (as BeginStateBlock).
///
/// The guard must be the setter's first local (it drops last, after the set's own guards).
struct Touched<'a> {
    dev: &'a Device9_Impl,
    /// The touched states, their values just before the set, and whether the state is
    /// only a side effect of the set (`Recording::settle`).
    old: Vec<(sb::Key, sb::Val<Bound>, bool)>,
}

impl Drop for Touched<'_> {
    fn drop(&mut self) {
        if self.old.is_empty() {
            return;
        }
        let Ok(mut rec) = self.dev.recording.lock() else {
            return;
        };
        let Some(r) = rec.as_mut() else {
            return;
        };
        let (Ok(mut core), Ok(mut bound)) = (self.dev.core.lock(), self.dev.com.lock()) else {
            return;
        };
        // in reverse: a later key's old value may depend on an earlier one's (a light's
        // enable after the light itself)
        for (k, old, side) in self.old.iter().rev() {
            r.settle(*k, old, *side, &mut core, &mut bound.binds);
        }
    }
}

/// A surface held by the device or a swap chain: an internal reference, which leaves
/// the app-visible reference count of implicit surfaces alone.
type SurfObj = ComObject<Surface9>;

#[implement(IDirect3DDevice9Ex)]
pub struct Device9 {
    d3d: IDirect3D9,
    /// Created through IDirect3D9Ex (never-lost semantics; phase 2 uses it).
    ex: bool,
    params: D3DDEVICE_CREATION_PARAMETERS,
    gpu: Gpu,
    /// The executor's blocking fence wait (queries polled in a loop wait on it).
    fence_wait: Option<crate::com::FenceWait>,
    /// The executor's progress and GPU-state words, read without the recorder's lock: the
    /// device-removed latch ([`Device9::removed`]).
    progress: Option<vmmate_gpucmd::ProgressCell>,
    graveyard: Arc<Graveyard>,
    core: Mutex<Core>,
    com: Mutex<Bound>,
    swapchain: Mutex<Option<ScObj>>,
    in_scene: AtomicU32,
    /// BeginStateBlock .. EndStateBlock: the states the app sets.
    recording: Mutex<Option<sb::Recording<Bound>>>,
    pacer: Mutex<FramePacer>,
    frames: AtomicU64,
    /// The implicit swap chain's fullscreen state, display mode and focus handling
    /// (`fullscreen9.rs`).
    fs: fs9::Fs9,
    /// SetMaximumFrameLatency's value (0: the default, 3).
    max_latency: AtomicU32,
    /// SetGPUThreadPriority's value (-7..=7; nothing schedules by it).
    gpu_priority: std::sync::atomic::AtomicI32,
    /// Live D3DPOOL_DEFAULT resources the app created (a D3D9 Reset refuses while any
    /// exist; d3d9-tables-n.md NR-3).
    default_pool: Arc<AtomicU32>,
    /// The device cursor (SetCursorProperties / ShowCursor).
    cursor: Mutex<Cursor9>,
    /// GR1 gamma ramp (`VMMATE_GAMMA=1`).
    gamma: Mutex<Gamma9>,
}

/// GR1 (docs/designs/gamma-ramps.md): SetGammaRamp's ramp for swap chain 0, shown while that
/// swap chain is fullscreen (D3DCAPS2_FULLSCREENGAMMA), and whether DirectDraw, whose device
/// is always windowed, holds exclusive mode (its fullscreen).
#[derive(Default)]
struct Gamma9 {
    ramp: Option<Box<crate::gamma::Ramp>>,
    ddraw_exclusive: bool,
}

/// DirectDraw's exclusive mode on its device `dev` (GR1: its gamma ramp then applies).
pub(crate) fn ddraw_exclusive(dev: &IDirect3DDevice9, on: bool) {
    if let Ok(d) = dev.cast_object_ref::<Device9>()
        && let Ok(mut g) = d.gamma.lock()
    {
        g.ddraw_exclusive = on;
    }
}

/// D3D9's cursor: a GDI cursor made from the app's surface, shown only once the app
/// asked for it and a surface was set (d3d9-tables-n.md NC-1).
#[derive(Default)]
struct Cursor9 {
    /// HCURSOR made from the last SetCursorProperties surface (0: none yet).
    handle: usize,
    visible: bool,
}

impl Drop for Cursor9 {
    fn drop(&mut self) {
        if self.handle != 0 {
            use windows::Win32::UI::WindowsAndMessaging::{
                DestroyCursor, GetCursor, HCURSOR, SetCursor,
            };
            // the queue's current cursor must not name the handle destroyed below; only when it
            // is this thread's current cursor (the app may have selected its own since, and
            // another thread's queue is not ours to change)
            // SAFETY: plain Win32 calls.
            if self.visible && unsafe { GetCursor() }.0 as usize == self.handle {
                // SAFETY: plain Win32 call on this thread's queue; no pointers.
                unsafe { SetCursor(None) };
            }
            // SAFETY: a cursor this device made and no longer uses.
            let _ = unsafe { DestroyCursor(HCURSOR(self.handle as *mut c_void)) };
        }
    }
}

/// A GDI cursor of `w` x `h` BGRA pixels (rows `pitch` bytes apart), hot spot (x, y).
fn make_cursor(px: &[u8], pitch: usize, w: u32, h: u32, x: u32, y: u32) -> Option<usize> {
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    let row = w as usize * 4;
    let mut color = Vec::with_capacity(row * h as usize);
    for r in 0..h as usize {
        color.extend_from_slice(px.get(r * pitch..r * pitch + row)?);
    }
    let mask = vec![0u8; (w as usize).div_ceil(16) * 2 * h as usize];
    // SAFETY: plain GDI calls with local buffers of the sizes they describe.
    unsafe {
        let hc = CreateBitmap(w as i32, h as i32, 1, 32, Some(color.as_ptr().cast()));
        let hm = CreateBitmap(w as i32, h as i32, 1, 1, Some(mask.as_ptr().cast()));
        let info = ICONINFO {
            fIcon: FALSE,
            xHotspot: x,
            yHotspot: y,
            hbmMask: hm,
            hbmColor: hc,
        };
        let c = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(hc.into());
        let _ = DeleteObject(hm.into());
        c.map(|c| c.0 as usize)
    }
}

impl Device9_Impl {
    /// The executor removed the device: it latched a GPU watchdog kill
    /// (`VMMATE_GPU_REMOVE_LATCH`) and runs no more draws or dispatches.
    fn removed(&self) -> bool {
        #[cfg(test)]
        if REMOVED_FOR_TEST.with(|c| c.get()) {
            return true;
        }
        self.progress
            .as_ref()
            .is_some_and(vmmate_gpucmd::ProgressCell::gpu_removed)
    }
    fn core(&self) -> Result<MutexGuard<'_, Core>> {
        self.core.lock().map_err(|_| invalid())
    }
    fn com(&self) -> Result<MutexGuard<'_, Bound>> {
        self.com.lock().map_err(|_| invalid())
    }
    /// Runs `f` under the device lock and the recorder's. A wait `f` left for the end of its lock
    /// scope (F3, `Recorder::wait_completed_after`: the Present's frame latency) runs once both
    /// are released.
    fn with<R>(&self, f: impl FnOnce(&mut Core, &mut Recorder) -> R) -> Result<R> {
        let (out, wait) = {
            let mut core = self.core()?;
            let mut r = crate::unlocked_wait::lock_counted(
                &self.gpu,
                crate::unlocked_wait::Which::Recorder,
                crate::bstats::Lock::D9,
            )
            .map_err(|_| invalid())?;
            r.begin_unlocked();
            let out = f(&mut core, &mut r);
            (out, r.end_unlocked())
        };
        if let Some(w) = wait {
            crate::com::wait_ticket(&self.gpu, &w);
        }
        Ok(out)
    }
    /// Apply, Capture and CreateStateBlock are refused while a state block records
    /// (D3DERR_INVALIDCALL).
    fn not_recording(&self) -> Result<()> {
        match self.recording.lock() {
            Ok(r) if r.is_none() => Ok(()),
            _ => Err(invalid()),
        }
    }
    /// Records states the app sets while a state block is being recorded.
    /// The keys a set changes while a state block records: the returned guard, dropped
    /// after the set, records the new values and puts the device's state back.
    fn touch(&self, keys: impl FnOnce() -> Vec<sb::Key>) -> Touched<'_> {
        let mut t = Touched {
            dev: self,
            old: Vec::new(),
        };
        if let Ok(r) = self.recording.lock()
            && r.is_some()
            && let (Ok(core), Ok(bound)) = (self.core.lock(), self.com.lock())
        {
            // the values just before the set, put back once it is recorded; a light the
            // same set enables is a side effect (it keeps an earlier recorded SetLight)
            let keys = keys();
            for &k in &keys {
                let side = matches!(k, sb::Key::Light(i)
                    if keys.contains(&sb::Key::LightEnable(i)));
                t.old.push((k, sb::capture(k, &core, &bound.binds), side));
            }
        }
        t
    }
    fn me(&self) -> Result<IDirect3DDevice9> {
        self.to_interface::<IDirect3DDevice9Ex>().cast()
    }
    fn new_declaration(&self, elems: Vec<VertexElement>) -> Result<IDirect3DVertexDeclaration9> {
        let d: IDirect3DVertexDeclaration9 = VertexDeclaration9 {
            binds: AtomicU32::new(0),
            decl: Arc::new(Decl9::new(elems, 0)),
            device: self.me()?,
        }
        .into();
        crate::com::retval_guards::install_VertexDeclaration9(&d);
        priv_decl::patch(d.as_raw());
        Ok(d)
    }

    /// (Re)creates the implicit swap chain, its back buffer and the auto depth stencil.
    fn reset_swapchain(
        &self,
        me: &IDirect3DDevice9Ex,
        pp: &D3DPRESENT_PARAMETERS,
        mode: Option<crate::modes::Mode>,
    ) -> Result<()> {
        // (also reached by the device's own paths: checked again here)
        check_present_params(pp, self.ex)?;
        log_line(&format!(
            "d3d9: swap chain hwnd {:#x} (focus {:#x}) {}x{} format {:#x} x{} swap {} windowed {} auto depth {} ({:#x}) flags {:#x} interval {:#x}",
            pp.hDeviceWindow.0 as usize,
            self.params.hFocusWindow.0 as usize,
            pp.BackBufferWidth,
            pp.BackBufferHeight,
            pp.BackBufferFormat.0,
            pp.BackBufferCount,
            pp.SwapEffect.0,
            pp.Windowed.0,
            pp.EnableAutoDepthStencil.0,
            pp.AutoDepthStencilFormat.0,
            pp.Flags,
            pp.PresentationInterval
        ));
        let hwnd = if pp.hDeviceWindow.0.is_null() {
            self.params.hFocusWindow
        } else {
            pp.hDeviceWindow
        };
        let imgs = self.create_back_buffers(pp)?;
        let img = imgs[0].clone();
        let desc = ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt: img.d3dfmt,
            width: pp.BackBufferWidth,
            height: pp.BackBufferHeight,
            depth: 1,
            levels: 1,
            usage: c::usage::RENDERTARGET,
            pool: c::pool::DEFAULT,
            samples: 1,
            lockable: true,
        };
        // D3D9 keeps the implicit swap chain object across Reset (its old back buffers
        // detach and report the device as their container)
        let existing = self.swapchain.lock().map_err(|_| invalid())?.clone();
        let sc = match existing {
            Some(sc) => sc,
            None => SwapChain9::create(me, None),
        };
        let dev9: IDirect3DDevice9 = me.cast()?;
        // GetPresentParameters reports the window the swap chain presents to
        let mut stored = *pp;
        if stored.hDeviceWindow.0.is_null() {
            stored.hDeviceWindow = hwnd;
        }
        let surfaces = sc.rebuild(
            &sc.as_interface::<IDirect3DSwapChain9Ex>(),
            &dev9,
            hwnd,
            stored,
            imgs,
        );
        let bb_surface = surfaces[0].clone();
        let mut auto_ds = None;
        if pp.EnableAutoDepthStencil.as_bool() {
            // multisampled as the back buffers (Metal: one sample count per pass)
            let ms = self.swap_chain_ms(pp, pp.AutoDepthStencilFormat.0)?;
            let d = ImageDesc {
                kind: ImageKind::DepthStencil,
                d3dfmt: pp.AutoDepthStencilFormat.0,
                usage: c::usage::DEPTHSTENCIL,
                samples: ms.0,
                ..desc
            };
            let dimg = {
                let mut r = self
                    .gpu
                    .lock_counted(crate::bstats::Lock::D9)
                    .map_err(|_| invalid())?;
                let mut img = res(c::create_image(Some(&mut r), &self.graveyard, d))?;
                img.ms = ms.1;
                Arc::new(img)
            };
            auto_ds = Some((
                dimg.clone(),
                Surface9::implicit(dimg, Container::None, &dev9),
            ));
        }
        {
            let mut core = self.core()?;
            let w = pp.BackBufferWidth;
            let h = pp.BackBufferHeight;
            if self.ex {
                // D3D9Ex's Reset keeps the device state (render, sampler and stage
                // states, transforms, lights, constants, bindings); only the targets,
                // viewport and scissor follow the new back buffer (d3d9-tables-n.md NR-7)
                for t in 1..4 {
                    core.set_render_target(t, None);
                }
                // the depth range is kept (d3d9-tables-n.md NR-7)
                let (min_z, max_z) = (core.viewport.min_z, core.viewport.max_z);
                core.set_viewport(c::Viewport9 {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    min_z,
                    max_z,
                });
                core.set_scissor([0, 0, w as i32, h as i32]);
                core.invalidate();
            } else {
                *core = Core::new(
                    self.graveyard.clone(),
                    w,
                    h,
                    pp.EnableAutoDepthStencil.as_bool(),
                );
            }
            core.set_render_target(0, Some((img, 0)));
            core.set_depth_stencil(auto_ds.as_ref().map(|(i, _)| (i.clone(), 0)));
        }
        {
            let mut b = self.com()?;
            let old = std::mem::take(&mut *b);
            if self.ex {
                b.binds = old.binds.clone();
            }
            drop(b);
            // an old automatic depth stencil the app still holds stays alive
            if let Some(ds) = old.auto_ds.clone() {
                sc.retire(ds);
            }
            // the old bindings are released after the lock (a Release may reach the device)
            drop(old);
            let mut b = self.com()?;
            b.rts[0] = Some(SurfHeld::Implicit(bb_surface));
            b.ds = auto_ds.as_ref().map(|(_, s)| SurfHeld::Implicit(s.clone()));
            b.auto_ds = auto_ds.map(|(_, s)| s);
        }
        *self.swapchain.lock().map_err(|_| invalid())? = Some(sc);
        if let Ok(mut r) = self.gpu.lock_counted(crate::bstats::Lock::D9) {
            r.clear_state();
        }
        // fullscreen in or out: display mode, device window, focus window (no lock held:
        // the window calls run the app's window procedures)
        self.fs.apply(pp, hwnd, self.params.hFocusWindow, mode);
        Ok(())
    }

    /// The back buffer images of a swap chain (D3D9: at most 30 back buffers).
    fn create_back_buffers(&self, pp: &D3DPRESENT_PARAMETERS) -> Result<Vec<Arc<Image>>> {
        let n = pp.BackBufferCount.max(1);
        if n > 30 {
            return Err(invalid());
        }
        let d3dfmt = if pp.BackBufferFormat.0 == d3dfmt::A8R8G8B8 {
            d3dfmt::A8R8G8B8
        } else {
            d3dfmt::X8R8G8B8
        };
        let ms = self.swap_chain_ms(pp, d3dfmt)?;
        let desc = ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt,
            width: pp.BackBufferWidth,
            height: pp.BackBufferHeight,
            depth: 1,
            levels: 1,
            usage: c::usage::RENDERTARGET,
            pool: c::pool::DEFAULT,
            samples: ms.0,
            lockable: true,
        };
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        (0..n)
            .map(|_| {
                let mut img = res(c::create_image(Some(&mut r), &self.graveyard, desc))?;
                img.ms = ms.1;
                Ok(Arc::new(img))
            })
            .collect()
    }

    /// The sample count and (D3DMULTISAMPLE_TYPE, quality) of a swap chain's surfaces in
    /// format `f` (back buffers, the automatic depth stencil): one sample unless
    /// `VMMATE_D3D9_MSAA` is on (before M9 the present parameters' type was ignored).
    fn swap_chain_ms(&self, pp: &D3DPRESENT_PARAMETERS, f: u32) -> Result<(u32, (u32, u32))> {
        if !super::msaa_on() {
            return Ok((1, (0, 0)));
        }
        let ms = (pp.MultiSampleType.0 as u32, pp.MultiSampleQuality);
        let n = res(vmmate_d3d9::msaa::swap_chain_samples(
            f,
            ms.0,
            ms.1,
            pp.Flags,
            pp.SwapEffect.0 as u32,
        ))?;
        Ok((n, if n > 1 { ms } else { (0, 0) }))
    }

    fn sc(&self) -> Result<ScObj> {
        self.swapchain
            .lock()
            .map_err(|_| invalid())?
            .clone()
            .ok_or_else(invalid)
    }

    // ---------------------------------------------------------------- IDirect3DDevice9

    /// The Reset-blocking count a new resource in `pool` holds.
    fn pool_ref(&self, pool: u32) -> Option<PoolRef> {
        (pool == c::pool::DEFAULT).then(|| PoolRef::new(&self.default_pool))
    }
    /// D3D9 (not Ex) refuses a Reset while the app holds D3DPOOL_DEFAULT resources or
    /// references to implicit surfaces (back buffers, the automatic depth stencil).
    fn reset_blocked(&self) -> Result<bool> {
        if self.default_pool.load(Ordering::Acquire) != 0 {
            return Ok(true);
        }
        let held = |s: &SurfObj| {
            s.public
                .as_ref()
                .is_some_and(|p| p.load(Ordering::Acquire) != 0)
        };
        if self.com()?.auto_ds.as_ref().is_some_and(held) {
            return Ok(true);
        }
        let sc = self.sc()?;
        let st = sc.st.lock().map_err(|_| invalid())?;
        Ok(st.surfaces.iter().chain(st.retired.iter()).any(held))
    }

    // ---------------------------------------------------------------- IDirect3DDevice9Ex

    fn present_ex(
        &self,
        src: *const RECT,
        dst: *const RECT,
        hwnd: HWND,
        region: *const RGNDATA,
        flags: u32,
    ) -> Result<()> {
        // the swap chain's own method (keeps S_PRESENT_OCCLUDED, see `present`)
        self.sc()?.present(src, dst, hwnd, region, flags)
    }
    fn set_maximum_frame_latency(&self, n: u32) -> Result<()> {
        if n > 30 {
            return Err(invalid());
        }
        self.max_latency.store(n, Ordering::Relaxed);
        if let Ok(mut p) = self.pacer.lock() {
            p.set_max_latency(if n == 0 {
                vblank::DEFAULT_MAX_LATENCY
            } else {
                n
            });
        }
        Ok(())
    }
    fn get_maximum_frame_latency(&self, out: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = match self.max_latency.load(Ordering::Relaxed) {
            0 => vblank::DEFAULT_MAX_LATENCY,
            n => n,
        };
        Ok(())
    }
    fn set_gpu_thread_priority(&self, p: i32) -> Result<()> {
        if !(-7..=7).contains(&p) {
            return Err(invalid());
        }
        self.gpu_priority.store(p, Ordering::Relaxed);
        Ok(())
    }
    fn get_gpu_thread_priority(&self, out: *mut i32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = self.gpu_priority.load(Ordering::Relaxed);
        Ok(())
    }
    fn wait_for_v_blank(&self, sc: u32) -> Result<()> {
        if sc != 0 {
            return Err(invalid());
        }
        pace_sleep(display_clock().next_after(crate::com::now_ns()));
        Ok(())
    }
    fn check_resource_residency(&self, r: OutRef<IDirect3DResource9>, n: u32) -> Result<()> {
        // everything is resident (unified memory); a count without an array is invalid
        if n != 0 && r.is_null() {
            return Err(invalid());
        }
        Ok(())
    }

    // ---------------------------------------------------------------- IDirect3DDevice9

    fn test_cooperative_level(&self) -> Result<()> {
        if self.ex {
            return Ok(());
        }
        // lost for good: never "not reset", so the app does not Reset into the same work
        if self.removed() {
            return Err(D3DERR_DEVICELOST_HR.into());
        }
        match self.fs.state() {
            fs9::STATE_LOST => Err(D3DERR_DEVICELOST_HR.into()),
            // NR-5 (WIN): also after a failed Reset
            fs9::STATE_NOT_RESET | fs9::STATE_FAILED => Err(D3DERR_DEVICENOTRESET_HR.into()),
            _ => Ok(()),
        }
    }
    /// The adapter's dedicated memory as DXGI reports it (`hostcaps::video_memory`: the host's
    /// working set on unified memory), at most 4095 MiB as a UINT can hold, rounded down to MiB
    /// like DXVK's. A fixed 2 GiB made engines pick lower texture tiers on Macs whose working
    /// set is far larger (MG3: 18,186 MB on the 24 GB M2).
    fn get_available_texture_mem(&self) -> u32 {
        let (dedicated, _) = crate::com::hostcaps::video_memory();
        dedicated.min(u64::from(u32::MAX)) as u32 & !((1 << 20) - 1)
    }
    fn evict_managed_resources(&self) -> Result<()> {
        Ok(())
    }
    fn get_direct3_d(&self) -> Result<IDirect3D9> {
        Ok(self.d3d.clone())
    }
    fn get_device_caps(&self, out: *mut D3DCAPS9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = caps();
        Ok(())
    }
    fn get_display_mode(&self, _sc: u32, out: *mut D3DDISPLAYMODE) -> Result<()> {
        // SAFETY: COM call on our own object.
        unsafe { self.d3d.GetAdapterDisplayMode(0, out) }
    }
    fn get_creation_parameters(&self, out: *mut D3DDEVICE_CREATION_PARAMETERS) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = self.params;
        Ok(())
    }
    /// The cursor image: an A8R8G8B8 surface whose sides are powers of two no larger than
    /// the display mode (d3d9-tables-n.md NC-2).
    fn set_cursor_properties(&self, x: u32, y: u32, s: Ref<IDirect3DSurface9>) -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{DestroyCursor, HCURSOR, SetCursor};
        let (img, sub) = surface_of(s.as_ref().ok_or_else(invalid)?)?;
        let (w, h, _) = img.level_size(img.level_of(sub));
        let mode = crate::com::sysmodes::current();
        // NC-2 (WIN): also a surface of CreateRenderTarget, and a hot spot outside the image
        if img.d3dfmt != d3dfmt::A8R8G8B8
            || img.kind == ImageKind::RenderTarget
            || x >= w
            || y >= h
            || !w.is_power_of_two()
            || !h.is_power_of_two()
            || w > mode.width
            || h > mode.height
        {
            return Err(invalid());
        }
        let handle = {
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            let (p, pitch, _) = res(img.lock(Some(&mut r), sub, None, c::lock::READONLY))?;
            let rows = (pitch as usize) * (h as usize - 1) + w as usize * 4;
            // SAFETY: the lock maps the whole level: `h` rows `pitch` bytes apart.
            let px = unsafe { std::slice::from_raw_parts(p.cast_const(), rows) };
            let handle = make_cursor(px, pitch as usize, w, h, x, y);
            let unlocked = res(img.unlock(&mut r, sub, None));
            match (handle, unlocked) {
                (Some(h), Ok(())) => h,
                (h, _) => {
                    if let Some(h) = h {
                        // SAFETY: the cursor just made, never selected.
                        let _ = unsafe { DestroyCursor(HCURSOR(h as *mut c_void)) };
                    }
                    // the old cursor stays
                    return Err(invalid());
                }
            }
        };
        let mut c = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut c.handle, handle);
        if c.visible && c.handle != 0 {
            // SAFETY: plain Win32 call with the cursor just made.
            unsafe { SetCursor(Some(HCURSOR(c.handle as *mut c_void))) };
        }
        if old != 0 {
            // SAFETY: the cursor this device made before, no longer selected.
            let _ = unsafe { DestroyCursor(HCURSOR(old as *mut c_void)) };
        }
        Ok(())
    }
    fn set_cursor_position(&self, _x: i32, _y: i32, _f: u32) {}
    /// The previous visibility; showing needs a cursor surface first (d3d9-tables-n.md NC-1,
    /// NC-3: hidden at first, and still hidden without SetCursorProperties).
    fn show_cursor(&self, show: BOOL) -> BOOL {
        use windows::Win32::UI::WindowsAndMessaging::{HCURSOR, SetCursor};
        let mut c = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        let was = c.visible;
        if c.handle != 0 {
            c.visible = show.as_bool();
            // SAFETY: plain Win32 calls with this device's cursor (or none: hidden).
            unsafe {
                if c.visible {
                    SetCursor(Some(HCURSOR(c.handle as *mut c_void)));
                } else if was {
                    SetCursor(None);
                }
            }
        }
        BOOL::from(was)
    }
    fn create_additional_swap_chain(
        &self,
        pp: *mut D3DPRESENT_PARAMETERS,
        out: OutRef<IDirect3DSwapChain9>,
    ) -> Result<()> {
        // SAFETY: app-provided in/out parameters.
        let pp = unsafe { pp.as_mut() }.ok_or_else(invalid)?;
        // additional swap chains are windowed, and only on a windowed device
        // (d3d9-tables-n.md NS-1, NS-2)
        if !pp.Windowed.as_bool() || self.fs.window().is_some() {
            return Err(invalid());
        }
        let hwnd = if pp.hDeviceWindow.0.is_null() {
            self.params.hFocusWindow
        } else {
            pp.hDeviceWindow
        };
        fill_present_params(pp, hwnd);
        // NP-6 (WIN): NP-1 to NP-4 as Reset applies them, with the device kind's count limit,
        // and the multisample members
        check_present_params(pp, self.ex)?;
        let mut stored = *pp;
        stored.hDeviceWindow = hwnd;
        let imgs = self.create_back_buffers(&stored)?;
        let me: IDirect3DDevice9Ex = self.to_interface::<IDirect3DDevice9Ex>();
        let dev9: IDirect3DDevice9 = me.cast()?;
        let sc = SwapChain9::create(&me, Some(dev9.clone()));
        if let Ok(mut p) = sc.pool.lock() {
            *p = self.pool_ref(c::pool::DEFAULT);
        }
        sc.rebuild(
            &sc.as_interface::<IDirect3DSwapChain9Ex>(),
            &dev9,
            hwnd,
            stored,
            imgs,
        );
        out.write(Some(sc.to_interface::<IDirect3DSwapChain9Ex>().into()))
    }
    fn get_swap_chain(&self, i: u32) -> Result<IDirect3DSwapChain9> {
        if i != 0 {
            return Err(invalid());
        }
        Ok(self.sc()?.to_interface::<IDirect3DSwapChain9Ex>().into())
    }
    fn get_number_of_swap_chains(&self) -> u32 {
        1
    }
    fn reset(&self, pp: *mut D3DPRESENT_PARAMETERS) -> Result<()> {
        self.reset_with(pp, None)
    }
    /// ResetEx (d3d9-tables-n.md NR-7a): the checks of the display mode argument come before
    /// NR-1's steps, so before NS-3 fills a zero size, and a refusal changes nothing.
    fn reset_ex(&self, pp: *mut D3DPRESENT_PARAMETERS, mode: *mut D3DDISPLAYMODEEX) -> Result<()> {
        // SAFETY: app-provided pointers.
        let (p, m) = unsafe { (pp.as_ref().ok_or_else(invalid)?, mode.as_ref()) };
        let m = reset_ex_mode(p, m)?;
        self.reset_with(pp, m)
    }
    /// `IDirect3DDevice9Ex::CheckDeviceState` (d3d9-tables-n.md NL-5; NEEDS-SOURCE, retained:
    /// every case). One function per case, so that a Windows record can change one alone:
    /// [`cds_windowed`] (a), [`cds_own_window`] (b), [`cds_other_window`] (c).
    fn check_device_state(&self, window: HWND) -> Result<()> {
        if self.removed() {
            return Err(D3DERR_DEVICEHUNG_HR.into());
        }
        let operational = self.fs.state() == fs9::STATE_OK;
        let windowed = self.fs.window().is_none();
        if windowed
            && !cds_windowed(window)
            && cds_mode_changed(self.fs.mode_changed.load(Ordering::SeqCst))
        {
            return Err(S_PRESENT_MODE_CHANGED_HR.into());
        }
        let occluded = match self.fs.window() {
            None => cds_windowed(window),
            Some(own) if own == window => {
                cds_own_window(self.fs.focus.occluded.load(Ordering::SeqCst))
            }
            Some(_) => cds_other_window(operational, self.fs.unwatched()),
        };
        if occluded {
            // a success code: not through `Ok`, which is S_OK (see `present`)
            return Err(S_PRESENT_OCCLUDED_HR.into());
        }
        Ok(())
    }
    fn get_display_mode_ex(
        &self,
        sc: u32,
        out: *mut D3DDISPLAYMODEEX,
        rot: *mut D3DDISPLAYROTATION,
    ) -> Result<()> {
        if sc != 0 {
            return Err(invalid());
        }
        // SAFETY: COM call on our own swap chain.
        unsafe {
            self.sc()?
                .as_interface::<IDirect3DSwapChain9Ex>()
                .GetDisplayModeEx(out, rot)
        }
    }
    /// `Reset` and `ResetEx` (d3d9-tables-n.md NR-1 to NR-5, NR-7 to NR-9) in the order NR-1's
    /// amendment gives (WIN): 2, 5, 1, 3, 4, 6, 7, 8. A Direct3D 9 device gives its state up
    /// before anything is checked (NR-1c), and every failure after that ends in one named state
    /// ([`Device9_Impl::reset_failed`]). A Direct3D 9Ex device skips steps 1, 5 and 6 (NR-7).
    /// `mode` is the display mode ResetEx named.
    fn reset_with(
        &self,
        pp: *mut D3DPRESENT_PARAMETERS,
        mode: Option<crate::modes::Mode>,
    ) -> Result<()> {
        // removed by the executor: no Reset brings it back, and nothing changes (a reset that
        // succeeded would loop the app through a lost Present)
        if self.removed() {
            return Err(removed_hr(self.ex).into());
        }
        // NR-1 step 2, first: a NULL pointer is refused and nothing changes (our own answer;
        // Windows does not survive the call)
        // SAFETY: app-provided in/out parameters.
        let pp = unsafe { pp.as_mut() }.ok_or_else(invalid)?;
        // F8-1: Reset loads the control word as CreateDevice does
        if self.params.BehaviorFlags & super::D3DCREATE_FPU_PRESERVE == 0 && super::fpu_setup9() {
            super::fpu_setup();
        }
        let was_fullscreen = self.fs.window().is_some();
        if !self.ex {
            let state = self.fs.state();
            // NR-1 step 5 (NR-1c, NR-4, NR-9): the recording ends, the device gives its
            // bindings up, and the fullscreen swap chain and its watch are given up
            let released = self.reset_release();
            let acted = self.fs.give_up();
            // NR-1 step 1 (NR-2), and a deactivation NL-2 handled during the give-up (NR-1a (2),
            // NR-1b, NF-4a; WIN)
            if let Some(e) = r9::reset_lost(state, acted) {
                return self.reset_failed(hr(e), true);
            }
            released.or_else(|e| self.reset_failed(e, false))?;
        }
        // NR-1 step 3 (NS-3, NP-5): the fills; the format is written back at once, the sizes and
        // a zero count only by a call that succeeds (WIN for the count; NEEDS-SOURCE for the
        // sizes, retained: NP-5a's answer)
        let hwnd = if pp.hDeviceWindow.0.is_null() {
            self.params.hFocusWindow
        } else {
            pp.hDeviceWindow
        };
        let mut filled = *pp;
        fill_present_params(&mut filled, hwnd);
        pp.BackBufferFormat = filled.BackBufferFormat;
        // NR-1 step 4 (NP-5)
        if let Err(e) = check_present_params(&filled, self.ex) {
            return self.reset_failed(e, false);
        }
        // NR-1 step 6 (NR-3; WIN)
        if !self.ex && !matches!(self.reset_blocked(), Ok(false)) {
            return self.reset_failed(invalid(), false);
        }
        // NR-1 step 7: the swap chain made anew; section B and N.6 for the new Windowed value
        // (step 8) are the end of `reset_swapchain`
        let me = self.to_interface::<IDirect3DDevice9Ex>();
        if let Err(e) = self.reset_swapchain(&me, &filled, mode) {
            return self.reset_failed(e, false);
        }
        *pp = filled;
        // NL-5 (b) (WIN, run 17): the device window's occlusion ends with a Reset that succeeds.
        // Cleared before the state step: a deactivation NL-2 handles after this sets it again
        // and is then the latest event, as if it came after the call; one before it is this
        // call's, as NR-8 and `settle` treat it
        self.fs.focus.occluded.store(false, Ordering::SeqCst);
        // NR-1 step 8
        if self.ex {
            // NR-8, NR-1a (3) (NEEDS-SOURCE, retained): operational even when it was lost and
            // no reactivation has arrived, also when the deactivation arrived during this call;
            // also when the call left the device window minimized with no watch, where Present
            // is occluded (NL-3a (a), `present_refusal`)
            self.fs.set_state(fs9::STATE_OK);
            // NL-5a (WIN): from fullscreen to windowed the answers are mode-changed until a
            // Reset succeeds
            let to_windowed = r9::reset_mode_changed(was_fullscreen, self.fs.window().is_some());
            self.fs.mode_changed.store(to_windowed, Ordering::SeqCst);
        } else {
            self.fs.settle(fs9::STATE_OK);
            // NC-4 (WIN): image and visibility do not survive; a visible device cursor is taken
            // down, as at the release
            let cursor =
                std::mem::take(&mut *self.cursor.lock().unwrap_or_else(|e| e.into_inner()));
            drop(cursor);
        }
        Ok(())
    }
    /// NR-1 step 5 on a Direct3D 9 device: an open state block recording ends (NR-9, SB-17 of
    /// section A), and the device gives up its own references to everything bound except the
    /// implicit swap chain's back buffers and the automatic depth stencil, so that a
    /// default-pool resource only the device still holds does not block the Reset (NR-4).
    /// Nothing replaces a render target 0 of the application's that is given up here: until a
    /// Reset succeeds index 0 has no target (NR-5a; NEEDS-SOURCE, retained).
    /// What is given up is released after the locks: a Release may come back to the device.
    fn reset_release(&self) -> Result<()> {
        let recording = self.recording.lock().map_err(|_| invalid())?.take();
        let implicit = self
            .sc()?
            .st
            .lock()
            .map_err(|_| invalid())?
            .surfaces
            .clone();
        let given_up = {
            let mut core = self.core()?;
            let mut b = self.com()?;
            let kept = |s: &Option<SurfHeld>| match s {
                Some(SurfHeld::Implicit(o)) => implicit
                    .iter()
                    .chain(b.auto_ds.iter())
                    .any(|i| std::ptr::eq::<Surface9_Impl>(&**i, &**o)),
                _ => false,
            };
            let keep_rts = [
                kept(&b.rts[0]),
                kept(&b.rts[1]),
                kept(&b.rts[2]),
                kept(&b.rts[3]),
            ];
            let keep_ds = kept(&b.ds);
            let mut old = std::mem::take(&mut *b);
            for (new, (old, keep)) in b.rts.iter_mut().zip(old.rts.iter_mut().zip(keep_rts)) {
                if keep {
                    *new = old.take();
                }
            }
            if keep_ds {
                b.ds = old.ds.take();
            }
            b.auto_ds = old.auto_ds.take();
            core.drop_bindings(keep_rts, keep_ds);
            old
        };
        drop(given_up);
        drop(recording);
        Ok(())
    }
    /// The state every Reset that failed after NR-1 step 5 ends in (d3d9-tables-n.md NR-1c, NR-5;
    /// WIN, against Microsoft's sentence, which says "lost"): a Direct3D 9 device is not reset,
    /// also one that was lost (NR-2), and no longer watched; the bindings of step 5 stay given up
    /// (NR-5a). `as_left`: a lost device, or one NL-2 acted on during the call, keeps the display
    /// and the window as NL-2 left them ([`fs9::Fs9::failed`]). A Direct3D 9Ex device keeps the
    /// state it had (NR-7, NR-1c). Returns `e`.
    fn reset_failed(&self, e: Error, as_left: bool) -> Result<()> {
        if !self.ex {
            self.fs.failed(as_left);
        }
        Err(e)
    }
    fn present(
        &self,
        src: *const RECT,
        dst: *const RECT,
        hwnd: HWND,
        region: *const RGNDATA,
    ) -> Result<()> {
        // the swap chain's own method, not through windows-rs' COM wrapper: that turns a
        // success code (D3D9Ex's S_PRESENT_OCCLUDED) into Ok
        self.sc()?.present(src, dst, hwnd, region, 0)
    }
    fn get_back_buffer(
        &self,
        sc: u32,
        i: u32,
        ty: D3DBACKBUFFER_TYPE,
    ) -> Result<IDirect3DSurface9> {
        if sc != 0 {
            return Err(invalid());
        }
        // SAFETY: COM call on our own swap chain.
        unsafe {
            self.sc()?
                .as_interface::<IDirect3DSwapChain9Ex>()
                .GetBackBuffer(i, ty)
        }
    }
    fn get_raster_status(&self, _sc: u32, out: *mut D3DRASTER_STATUS) -> Result<()> {
        // SAFETY: COM call on our own swap chain.
        unsafe {
            self.sc()?
                .as_interface::<IDirect3DSwapChain9Ex>()
                .GetRasterStatus(out)
        }
    }
    fn set_dialog_box_mode(&self, _b: BOOL) -> Result<()> {
        Ok(())
    }
    /// GR1: the ramp of swap chain 0 (the only one with a fullscreen mode; others are
    /// ignored), shown while it is fullscreen; flags ignored (D3DSGR_CALIBRATE: no
    /// calibrator). Without `VMMATE_GAMMA=1` a no-op.
    fn set_gamma_ramp(&self, sc: u32, _f: u32, r: *const D3DGAMMARAMP) {
        if !crate::gamma::enabled() || sc != 0 {
            return;
        }
        // SAFETY: app-provided ramp (3 x 256 WORDs, the layout of `gamma::Ramp`).
        let Some(r) = (unsafe { r.cast::<crate::gamma::Ramp>().as_ref() }) else {
            return;
        };
        if let Ok(mut g) = self.gamma.lock() {
            g.ramp = Some(Box::new(*r));
        }
    }
    /// The stored ramp (GR1), identity before any SetGammaRamp or without `VMMATE_GAMMA=1`.
    fn get_gamma_ramp(&self, _sc: u32, r: *mut D3DGAMMARAMP) {
        let stored = crate::gamma::enabled()
            .then(|| {
                self.gamma
                    .lock()
                    .ok()
                    .and_then(|g| g.ramp.as_deref().copied())
            })
            .flatten();
        // SAFETY: app-provided out pointer (the layout of `gamma::Ramp`).
        if let Some(r) = unsafe { r.cast::<crate::gamma::Ramp>().as_mut() } {
            *r = stored.unwrap_or_else(crate::gamma::identity);
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the D3D9 Create*Texture parameters, shared by the 2D, cube and volume creators"
    )]
    fn new_texture(
        &self,
        kind: ImageKind,
        w: u32,
        h: u32,
        d: u32,
        levels: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        lockable: bool,
    ) -> Result<Arc<Image>> {
        self.new_image(kind, w, h, d, levels, usage, f, pool, lockable, (0, 0))
    }

    /// [`Self::new_texture`] for a surface multisampled as D3DMULTISAMPLE_TYPE and quality
    /// `ms` (`vmmate_d3d9::msaa::samples`, checked by the caller).
    #[allow(
        clippy::too_many_arguments,
        reason = "new_texture's parameters plus the multisample type and quality"
    )]
    fn new_image(
        &self,
        kind: ImageKind,
        w: u32,
        h: u32,
        d: u32,
        levels: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        lockable: bool,
        ms: (u32, u32),
    ) -> Result<Arc<Image>> {
        let samples = match ms.0 {
            0 => 1,
            _ => res(vmmate_d3d9::msaa::samples(f.0, ms.0, ms.1))?,
        };
        // D3D9's format / pool / usage rules (D3DERR_INVALIDCALL, also for formats the
        // device does not support)
        let req = rules::CreateDesc {
            kind: match kind {
                ImageKind::Texture => rules::Kind::Texture,
                ImageKind::Cube => rules::Kind::Cube,
                ImageKind::Volume => rules::Kind::Volume,
                ImageKind::RenderTarget => rules::Kind::RenderTarget,
                ImageKind::DepthStencil => rules::Kind::DepthStencil,
                ImageKind::Offscreen => rules::Kind::Offscreen,
            },
            format: f.0,
            pool: pool.0 as u32,
            usage,
            width: w,
            height: h,
            depth: d,
            levels,
            ex: self.ex,
        };
        if let Err(e) = rules::check_create_ext(&req, c::ext9(f.0)) {
            c::log(&format!(
                "d3d9: {kind:?} {w}x{h}x{d} format {:#x} pool {} usage {usage:#x} not available",
                f.0, pool.0
            ));
            return Err(hr(e));
        }
        let desc = ImageDesc {
            kind,
            d3dfmt: f.0,
            width: w,
            height: h,
            depth: d,
            levels,
            usage,
            pool: pool.0 as u32,
            samples,
            lockable,
        };
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        let mut img = res(c::create_image(Some(&mut r), &self.graveyard, desc))?;
        img.ms = ms;
        Ok(Arc::new(img))
    }

    fn create_texture(
        &self,
        w: u32,
        h: u32,
        levels: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DTexture9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, pool.0 as u32 == c::pool::MANAGED);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Texture,
                pool.0 as u32,
                levels,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        let desc = (0, f.0, (w, h, 1));
        if pool.0 as u32 == c::pool::DEFAULT {
            open_shared(sh, desc)?;
        }
        let img = self.new_texture(ImageKind::Texture, w, h, 1, levels, usage, f, pool, false)?;
        if !sh.is_null() && pool.0 as u32 == c::pool::SYSTEMMEM {
            app_memory(&img, sh);
        }
        let keep = Arc::clone(&img);
        let t: IDirect3DTexture9 = Texture9 {
            private: PrivateStore::default(),
            binds: AtomicU32::new(0),
            subs: Mutex::new(Vec::new()),
            img,
            device: self.me()?,
            _pool: self.pool_ref(pool.0 as u32),
            raw: AtomicUsize::new(0),
        }
        .into();
        crate::com::retval_guards::install_Texture9(&t);
        register_texture(t.as_raw(), 0, t.cast_object_ref::<Texture9>()?);
        priv_tex::patch(t.as_raw());
        out.write(Some(t))?;
        // d3d9-tables-o.md OC-9
        if pool.0 as u32 == c::pool::DEFAULT {
            write_shared_handle(sh, desc, &keep);
        }
        Ok(())
    }
    fn create_volume_texture(
        &self,
        w: u32,
        h: u32,
        d: u32,
        levels: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DVolumeTexture9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, pool.0 as u32 == c::pool::MANAGED);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Volume,
                pool.0 as u32,
                levels,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        let desc = (2, f.0, (w, h, d));
        if pool.0 as u32 == c::pool::DEFAULT {
            open_shared(sh, desc)?;
        }
        let img = self.new_texture(ImageKind::Volume, w, h, d, levels, usage, f, pool, false)?;
        let keep = Arc::clone(&img);
        let t: IDirect3DVolumeTexture9 = VolumeTexture9 {
            private: PrivateStore::default(),
            binds: AtomicU32::new(0),
            vols: Mutex::new(Vec::new()),
            img,
            device: self.me()?,
            _pool: self.pool_ref(pool.0 as u32),
            raw: AtomicUsize::new(0),
        }
        .into();
        crate::com::retval_guards::install_VolumeTexture9(&t);
        register_texture(t.as_raw(), 2, t.cast_object_ref::<VolumeTexture9>()?);
        priv_vol::patch(t.as_raw());
        out.write(Some(t))?;
        // d3d9-tables-o.md OC-9
        if pool.0 as u32 == c::pool::DEFAULT {
            write_shared_handle(sh, desc, &keep);
        }
        Ok(())
    }
    fn create_cube_texture(
        &self,
        edge: u32,
        levels: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DCubeTexture9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, pool.0 as u32 == c::pool::MANAGED);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Cube,
                pool.0 as u32,
                levels,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        let desc = (1, f.0, (edge, edge, 1));
        if pool.0 as u32 == c::pool::DEFAULT {
            open_shared(sh, desc)?;
        }
        let img = self.new_texture(
            ImageKind::Cube,
            edge,
            edge,
            1,
            levels,
            usage,
            f,
            pool,
            false,
        )?;
        let keep = Arc::clone(&img);
        let t: IDirect3DCubeTexture9 = CubeTexture9 {
            private: PrivateStore::default(),
            binds: AtomicU32::new(0),
            subs: Mutex::new(Vec::new()),
            img,
            device: self.me()?,
            _pool: self.pool_ref(pool.0 as u32),
            raw: AtomicUsize::new(0),
        }
        .into();
        crate::com::retval_guards::install_CubeTexture9(&t);
        register_texture(t.as_raw(), 1, t.cast_object_ref::<CubeTexture9>()?);
        priv_cube::patch(t.as_raw());
        out.write(Some(t))?;
        // d3d9-tables-o.md OC-9
        if pool.0 as u32 == c::pool::DEFAULT {
            write_shared_handle(sh, desc, &keep);
        }
        Ok(())
    }
    fn create_vertex_buffer(
        &self,
        len: u32,
        usage: u32,
        fvf_: u32,
        pool: D3DPOOL,
        out: OutRef<IDirect3DVertexBuffer9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, pool.0 as u32 == c::pool::MANAGED);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Buffer,
                pool.0 as u32,
                1,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        res(rules::check_buffer(pool.0 as u32, usage, self.ex))?;
        let b = {
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            res(c::create_buffer(
                Some(&mut r),
                &self.graveyard,
                len,
                usage,
                pool.0 as u32,
                fvf_,
                0,
            ))?
        };
        let v: IDirect3DVertexBuffer9 = VertexBuffer9 {
            private: PrivateStore::default(),
            binds: AtomicU32::new(0),
            buf: Arc::new(b),
            device: self.me()?,
            gpu: self.gpu.clone(),
            _pool: self.pool_ref(pool.0 as u32),
        }
        .into();
        crate::com::retval_guards::install_VertexBuffer9(&v);
        priv_vb::patch(v.as_raw());
        out.write(Some(v))
    }
    fn create_index_buffer(
        &self,
        len: u32,
        usage: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DIndexBuffer9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, pool.0 as u32 == c::pool::MANAGED);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Buffer,
                pool.0 as u32,
                1,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        if f.0 != d3dfmt::INDEX16 && f.0 != d3dfmt::INDEX32 {
            return Err(invalid());
        }
        res(rules::check_buffer(pool.0 as u32, usage, self.ex))?;
        let b = {
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            res(c::create_buffer(
                Some(&mut r),
                &self.graveyard,
                len,
                usage,
                pool.0 as u32,
                0,
                f.0,
            ))?
        };
        let v: IDirect3DIndexBuffer9 = IndexBuffer9 {
            private: PrivateStore::default(),
            binds: AtomicU32::new(0),
            buf: Arc::new(b),
            device: self.me()?,
            gpu: self.gpu.clone(),
            _pool: self.pool_ref(pool.0 as u32),
        }
        .into();
        crate::com::retval_guards::install_IndexBuffer9(&v);
        priv_ib::patch(v.as_raw());
        out.write(Some(v))
    }
    /// A multisampled render target or depth surface (VMMATE_D3D9_MSAA): D3DPOOL_DEFAULT, never
    /// lockable; (type, quality) as vmmate_d3d9::msaa::samples accepts them, else
    /// D3DERR_INVALIDCALL (Windows; d3d9-tables.md section E).
    fn ms_surface(
        &self,
        kind: ImageKind,
        (w, h, f): (u32, u32, D3DFORMAT),
        usage: u32,
        ms: (u32, u32),
        out: OutRef<IDirect3DSurface9>,
    ) -> Result<Arc<Image>> {
        let img = self.new_image(
            kind,
            w,
            h,
            1,
            1,
            usage,
            f,
            D3DPOOL(c::pool::DEFAULT as i32),
            false,
            ms,
        )?;
        self.standalone_surface(img, c::pool::DEFAULT, out)
    }
    /// The app's standalone surface object of `img` (created in `pool`); `img` again.
    fn standalone_surface(
        &self,
        img: Arc<Image>,
        pool: u32,
        out: OutRef<IDirect3DSurface9>,
    ) -> Result<Arc<Image>> {
        let s: IDirect3DSurface9 = Surface9 {
            private: PrivateStore::default(),
            img: Arc::clone(&img),
            sub: 0,
            container: Container::None,
            device: DevRef::counted(self.me()?),
            public: None,
            _pool: self.pool_ref(pool),
        }
        .into();
        crate::com::retval_guards::install_Surface9(&s);
        out.write(Some(s))?;
        Ok(img)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "the D3D9 Create*Surface parameters, shared by the surface creators"
    )]
    fn surface(
        &self,
        kind: ImageKind,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        pool: u32,
        usage: u32,
        lockable: bool,
        out: OutRef<IDirect3DSurface9>,
    ) -> Result<Arc<Image>> {
        let img = self.new_texture(kind, w, h, 1, 1, usage, f, D3DPOOL(pool as i32), lockable)?;
        self.standalone_surface(img, pool, out)
    }
    fn create_render_target(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        ms: D3DMULTISAMPLE_TYPE,
        q: u32,
        lockable: BOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Target,
                c::pool::DEFAULT,
                1,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        self.create_render_target_ex(w, h, f, ms, q, lockable, out, sh, 0)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors IDirect3DDevice9Ex::CreateRenderTargetEx's parameter list"
    )]
    fn create_render_target_ex(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        ms: D3DMULTISAMPLE_TYPE,
        q: u32,
        lockable: BOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
        usage: u32,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        let desc = (4, f.0, (w, h, 1));
        open_shared(sh, desc)?;
        if super::msaa_on() && ms.0 != 0 {
            res(rules::check_ex_surface_usage(usage))?;
            let keep = self.ms_surface(
                ImageKind::RenderTarget,
                (w, h, f),
                c::usage::RENDERTARGET | usage,
                (ms.0 as u32, q),
                out,
            )?;
            // d3d9-tables-o.md OC-9
            write_shared_handle(sh, desc, &keep);
            return Ok(());
        }
        if ms.0 > 1 {
            c::log(&format!(
                "d3d9: render target {w}x{h} format {:#x} with {} samples not available",
                f.0, ms.0
            ));
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        res(rules::check_ex_surface_usage(usage))?;
        let keep = self.surface(
            ImageKind::RenderTarget,
            w,
            h,
            f,
            c::pool::DEFAULT,
            c::usage::RENDERTARGET | usage,
            lockable.as_bool(),
            out,
        )?;
        // d3d9-tables-o.md OC-9
        write_shared_handle(sh, desc, &keep);
        Ok(())
    }
    fn create_depth_stencil_surface(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        ms: D3DMULTISAMPLE_TYPE,
        q: u32,
        discard: BOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Target,
                c::pool::DEFAULT,
                1,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        self.create_depth_stencil_surface_ex(w, h, f, ms, q, discard, out, sh, 0)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors IDirect3DDevice9Ex::CreateDepthStencilSurfaceEx's parameter list"
    )]
    fn create_depth_stencil_surface_ex(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        ms: D3DMULTISAMPLE_TYPE,
        q: u32,
        _discard: BOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
        usage: u32,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        let desc = (5, f.0, (w, h, 1));
        open_shared(sh, desc)?;
        if super::msaa_on() && ms.0 != 0 {
            res(rules::check_ex_surface_usage(usage))?;
            let keep = self.ms_surface(
                ImageKind::DepthStencil,
                (w, h, f),
                c::usage::DEPTHSTENCIL | usage,
                (ms.0 as u32, q),
                out,
            )?;
            // d3d9-tables-o.md OC-9
            write_shared_handle(sh, desc, &keep);
            return Ok(());
        }
        if ms.0 > 1 {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        res(rules::check_ex_surface_usage(usage))?;
        let keep = self.surface(
            ImageKind::DepthStencil,
            w,
            h,
            f,
            c::pool::DEFAULT,
            c::usage::DEPTHSTENCIL | usage,
            false,
            out,
        )?;
        // d3d9-tables-o.md OC-9
        write_shared_handle(sh, desc, &keep);
        Ok(())
    }
    fn create_offscreen_plain_surface(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        if !sh.is_null() {
            res(rules::check_shared(
                rules::Shared::Offscreen,
                pool.0 as u32,
                1,
                shared_handle_set(sh),
                self.ex,
            ))?;
        }
        let desc = (3, f.0, (w, h, 1));
        if pool.0 as u32 == c::pool::DEFAULT {
            open_shared(sh, desc)?;
        }
        let img = self.new_texture(ImageKind::Offscreen, w, h, 1, 1, 0, f, pool, false)?;
        if !sh.is_null() && pool.0 as u32 == c::pool::SYSTEMMEM {
            app_memory(&img, sh);
        }
        let keep = self.standalone_surface(img, pool.0 as u32, out)?;
        // d3d9-tables-o.md OC-9
        if pool.0 as u32 == c::pool::DEFAULT {
            write_shared_handle(sh, desc, &keep);
        }
        Ok(())
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors IDirect3DDevice9Ex::CreateOffscreenPlainSurfaceEx's parameter list"
    )]
    fn create_offscreen_plain_surface_ex(
        &self,
        w: u32,
        h: u32,
        f: D3DFORMAT,
        pool: D3DPOOL,
        out: OutRef<IDirect3DSurface9>,
        sh: *mut HANDLE,
        usage: u32,
    ) -> Result<()> {
        // d3d9-tables-o.md OC-9, OC-9a
        null_out_for_shared(&out, sh, self.ex, false);
        res(rules::check_ex_surface_usage(usage))?;
        self.create_offscreen_plain_surface(w, h, f, pool, out, sh)
    }

    fn palette(&self) -> Option<fmt::Palette> {
        let core = self.core.lock().ok()?;
        core.palettes.get(&core.palette).copied()
    }

    fn update_surface(
        &self,
        src: Ref<IDirect3DSurface9>,
        srect: *const RECT,
        dst: Ref<IDirect3DSurface9>,
        dpoint: *const POINT,
    ) -> Result<()> {
        let s = surface_of(src.ok()?)?;
        let d = surface_of(dst.ok()?)?;
        // neither surface may be multisampled (docs/specs/d3d9-tables.md MS-13)
        if s.0.samples > 1 || d.0.samples > 1 {
            return Err(invalid());
        }
        // SAFETY: optional app rect/point.
        let (sr, dp) = unsafe { (srect.as_ref(), dpoint.as_ref()) };
        let (sw, sh, _) = s.0.level_size(s.0.level_of(s.1));
        let (dw, dh, _) = d.0.level_size(d.0.level_of(d.1));
        let end = |i: &Image, w, h| rules::SurfaceEnd {
            d3dfmt: i.d3dfmt,
            depth: i.fmt.depth,
            pool: i.pool,
            size: [w, h],
            block: [i.fmt.block_w, i.fmt.block_h],
        };
        let (sr, dp) = res(rules::check_update_surface(
            end(&s.0, sw, sh),
            end(&d.0, dw, dh),
            sr.map(|r| [r.left, r.top, r.right, r.bottom]),
            dp.map(|p| [p.x, p.y]),
        ))?;
        let pal = self.palette();
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        if s.0.is_sub_busy(s.1) || d.0.is_sub_busy(d.1) {
            return Err(invalid());
        }
        if dp == [0, 0] && (sw, sh) == (dw, dh) && sr.map(|v| v as u32) == [0, 0, sw, sh] {
            return res(d
                .0
                .copy_from_cpu(&mut r, &s.0, s.1, d.1, pal.as_ref(), true));
        }
        let sr = RECT {
            left: sr[0],
            top: sr[1],
            right: sr[2],
            bottom: sr[3],
        };
        let dp = POINT { x: dp[0], y: dp[1] };
        res(copy_rect(
            &mut r,
            &s.0,
            s.1,
            Some(&sr),
            &d.0,
            d.1,
            Some(&dp),
            pal.as_ref(),
        ))
    }
    fn update_texture(
        &self,
        src: Ref<IDirect3DBaseTexture9>,
        dst: Ref<IDirect3DBaseTexture9>,
    ) -> Result<()> {
        let s = image_of(src.ok()?)?;
        let d = image_of(dst.ok()?)?;
        res(rules::check_update_texture(s.pool, d.pool))?;
        if s.d3dfmt != d.d3dfmt || s.kind != d.kind || s.faces != d.faces {
            return Err(invalid());
        }
        // the source level whose size is the destination's top level (D3D9 skips the
        // source's larger levels); none: D3DERR_INVALIDCALL
        let skip = (0..s.levels)
            .find(|&l| s.level_size(l) == d.level_size(0))
            .ok_or_else(invalid)?;
        let pal = self.palette();
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        res(update_texture_images(&mut r, &s, &d, skip, pal.as_ref()))
    }
    fn get_render_target_data(
        &self,
        rt: Ref<IDirect3DSurface9>,
        dst: Ref<IDirect3DSurface9>,
    ) -> Result<()> {
        let s = surface_of(rt.ok()?)?;
        let d = surface_of(dst.ok()?)?;
        let _core = self.core()?;
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        res(s.0.read_into(&mut r, s.1, &d.0, d.1))
    }
    fn get_front_buffer_data(&self, _sc: u32, dst: Ref<IDirect3DSurface9>) -> Result<()> {
        let bb = self.sc()?.front()?;
        let d = surface_of(dst.ok()?)?;
        // a multisampled front buffer reads through its presented resolve
        let mut core = (bb.samples > 1).then(|| self.core()).transpose()?;
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        let front = match core.as_mut() {
            Some(c) => c.front_resolved(&mut r, &bb).ok_or_else(invalid)?,
            None => bb,
        };
        res(front.read_into(&mut r, 0, &d.0, d.1))
    }
    fn stretch_rect(
        &self,
        src: Ref<IDirect3DSurface9>,
        srect: *const RECT,
        dst: Ref<IDirect3DSurface9>,
        drect: *const RECT,
        filter: D3DTEXTUREFILTERTYPE,
    ) -> Result<()> {
        let s = surface_of(src.ok()?)?;
        let d = surface_of(dst.ok()?)?;
        let end = |i: &Image| match i.kind {
            ImageKind::RenderTarget => rules::StretchEnd::RenderTarget,
            ImageKind::DepthStencil => rules::StretchEnd::DepthStencil,
            ImageKind::Offscreen => rules::StretchEnd::Offscreen,
            _ if i.usage & c::usage::DEPTHSTENCIL != 0 => rules::StretchEnd::DepthTexture,
            _ if i.usage & c::usage::RENDERTARGET != 0 => rules::StretchEnd::RenderTarget,
            _ => rules::StretchEnd::Texture,
        };
        // SAFETY: optional app rects.
        let (sr, dr) = unsafe { (srect.as_ref(), drect.as_ref()) };
        let (sw, sh, _) = s.0.level_size(s.0.level_of(s.1));
        let (dw, dh, _) = d.0.level_size(d.0.level_of(d.1));
        let (sr, dr) = (stretch_rect_of(sr, sw, sh)?, stretch_rect_of(dr, dw, dh)?);
        res(rules::check_stretch(
            end(&s.0),
            s.0.pool,
            end(&d.0),
            d.0.pool,
            true, // D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES (caps())
            // d3d9-tables-o.md OS-1: the two rectangles differ in size
            (sr[2] - sr[0], sr[3] - sr[1]) != (dr[2] - dr[0], dr[3] - dr[1]),
        ))?;
        // StretchRect filters only by D3DTEXF_NONE, POINT or LINEAR (d3d9-tables-o.md OS-2:
        // ANISOTROPIC and the quad filters are invalid calls)
        if !(0..=2).contains(&filter.0) {
            return Err(invalid());
        }
        // a multisampled source is resolved first, also when the copy scales or converts
        // (d3d9-tables-o.md OS-3); multisampled depth does not stretch
        let s = if s.0.samples > 1 {
            if s.0.fmt.depth || d.0.fmt.depth {
                return Err(invalid());
            }
            let mut core = self.core()?;
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            let whole = sr == [0, 0, sw, sh] && dr == sr && (dw, dh) == (sw, sh);
            if whole
                && d.0.samples == 1
                && d.0.id != 0
                && s.0.id != 0
                && d.0.fmt.host == s.0.fmt.host
            {
                // straight into the destination: done by the pass that rendered the
                // source when the resolve follows it
                r.resolve_subresource(d.0.id, d.1, s.0.id, s.1, s.0.fmt.host);
                d.0.gpu_wrote(d.1);
                d.0.touched(d.1);
                return Ok(());
            }
            (core.resolved(&mut r, &s.0, 0).ok_or_else(invalid)?, 0)
        } else {
            s
        };
        if d.0.samples > 1 && d.0.fmt.depth {
            return Err(invalid());
        }
        if sr[2] - sr[0] != dr[2] - dr[0]
            || sr[3] - sr[1] != dr[3] - dr[1]
            || s.0.fmt.host != d.0.fmt.host
            || d.0.samples > 1
        {
            // scaling or a format conversion: drawn (D3DTEXF_LINEAR and up filter)
            let linear = filter.0 >= 2;
            let mut core = self.core()?;
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            return res(core.stretch_rect(&mut r, (&s.0, s.1, sr), (&d.0, d.1, dr), linear));
        }
        let _core = self.core()?;
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        r.copy_subresource_region(
            d.0.id,
            d.1,
            [dr[0], dr[1], 0],
            s.0.id,
            s.1,
            Some(vmmate_gpucmd::cmd::Box3 {
                left: sr[0],
                top: sr[1],
                front: 0,
                right: sr[2],
                bottom: sr[3],
                back: 1,
            }),
        );
        d.0.gpu_wrote(d.1);
        Ok(())
    }
    fn color_fill(
        &self,
        surf: Ref<IDirect3DSurface9>,
        rect: *const RECT,
        color: u32,
    ) -> Result<()> {
        let s = surface_of(surf.ok()?)?;
        // D3D9: DEFAULT-pool surfaces only
        if s.0.pool != c::pool::DEFAULT {
            return Err(invalid());
        }
        // SAFETY: optional app rect.
        let rect = unsafe { rect.as_ref() }.map(|r| [r.left, r.top, r.right, r.bottom]);
        let mut core = self.core()?;
        let mut r = self
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        res(core.color_fill(&mut r, &s.0, s.1, rect, color))
    }
    fn set_render_target(&self, i: u32, s: Ref<IDirect3DSurface9>) -> Result<()> {
        if i >= 4 || (i == 0 && s.is_none()) {
            return Err(invalid());
        }
        let t = s.as_ref().map(surface_of).transpose()?;
        // only render target surfaces bind as render targets
        if t.as_ref()
            .is_some_and(|(img, _)| img.usage & c::usage::RENDERTARGET == 0)
        {
            return Err(invalid());
        }
        let size = t
            .as_ref()
            .map(|(img, sub)| img.level_size(img.level_of(*sub)));
        {
            let mut core = self.core()?;
            core.set_render_target(i as usize, t);
            // D3D9: setting render target 0 resets the viewport (and scissor) to it; while a
            // block records, the reset changes the device and is not recorded (SB-14, unconfirmed)
            if i == 0
                && let Some((w, h, _)) = size
            {
                core.set_viewport(Viewport9 {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    min_z: 0.0,
                    max_z: 1.0,
                });
                core.set_scissor([0, 0, w as i32, h as i32]);
            }
        }
        self.com()?.rts[i as usize] = s.as_ref().map(SurfHeld::of).transpose()?;
        Ok(())
    }
    fn get_render_target(&self, i: u32) -> Result<IDirect3DSurface9> {
        // d3d9-tables-n.md NR-5a (WIN): no target 0 is read after a failed Reset
        if i == 0 && self.fs.state() == fs9::STATE_FAILED {
            return Err(invalid());
        }
        self.com()?
            .rts
            .get(i as usize)
            .and_then(|h| h.as_ref().and_then(SurfHeld::get))
            .ok_or_else(|| Error::from(HRESULT(0x8876_0866_u32 as i32))) // D3DERR_NOTFOUND
    }
    fn set_depth_stencil_surface(&self, s: Ref<IDirect3DSurface9>) -> Result<()> {
        let t = s.as_ref().map(surface_of).transpose()?;
        if t.as_ref()
            .is_some_and(|(img, _)| img.usage & c::usage::DEPTHSTENCIL == 0)
        {
            return Err(invalid());
        }
        self.core()?.set_depth_stencil(t);
        self.com()?.ds = s.as_ref().map(SurfHeld::of).transpose()?;
        Ok(())
    }
    fn get_depth_stencil_surface(&self) -> Result<IDirect3DSurface9> {
        // d3d9-tables-n.md NR-5a (WIN): refused after a failed Reset
        if self.fs.state() == fs9::STATE_FAILED {
            return Err(invalid());
        }
        self.com()?
            .ds
            .as_ref()
            .and_then(SurfHeld::get)
            .ok_or_else(|| Error::from(HRESULT(0x8876_0866_u32 as i32)))
    }
    fn begin_scene(&self) -> Result<()> {
        if self.in_scene.swap(1, Ordering::Relaxed) == 1 {
            return Err(invalid());
        }
        Ok(())
    }
    fn end_scene(&self) -> Result<()> {
        if self.in_scene.swap(0, Ordering::Relaxed) == 0 {
            return Err(invalid());
        }
        // a multisampled pass stays open for the StretchRect or Present that resolves it
        // in tile memory (a submission here ends it: the resolve would reload every sample)
        if super::msaa_on() && self.core().is_ok_and(|c| c.pass_samples() > 1) {
            return Ok(());
        }
        if let Ok(mut r) = self.gpu.lock_counted(crate::bstats::Lock::D9) {
            r.flush_hint();
        }
        Ok(())
    }
    fn clear(
        &self,
        count: u32,
        rects: *const D3DRECT,
        flags: u32,
        color: u32,
        z: f32,
        stencil: u32,
    ) -> Result<()> {
        let rects: Vec<[i32; 4]> = if count == 0 || rects.is_null() {
            Vec::new()
        } else {
            // SAFETY: `count` D3DRECTs at `rects` (checked non-null).
            unsafe { std::slice::from_raw_parts(rects, count.min(4096) as usize) }
                .iter()
                .map(|r| [r.x1, r.y1, r.x2, r.y2])
                .collect()
        };
        res(self.with(|c, r| c.clear(r, &rects, flags, color, z, stencil))?)
    }
    fn set_transform(
        &self,
        state: D3DTRANSFORMSTATETYPE,
        m: *const windows_numerics::Matrix4x4,
    ) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Transform(state.0 as u32)]);
        // SAFETY: app-provided matrix (16 floats).
        let m = unsafe { m.cast::<c::Matrix>().as_ref() }.ok_or_else(invalid)?;
        self.core()?.set_transform(state.0 as u32, *m);
        Ok(())
    }
    fn get_transform(
        &self,
        state: D3DTRANSFORMSTATETYPE,
        m: *mut windows_numerics::Matrix4x4,
    ) -> Result<()> {
        // SAFETY: app-provided out matrix.
        let out = unsafe { m.cast::<c::Matrix>().as_mut() }.ok_or_else(invalid)?;
        *out = self.core()?.transform(state.0 as u32).ok_or_else(invalid)?;
        Ok(())
    }
    fn multiply_transform(
        &self,
        state: D3DTRANSFORMSTATETYPE,
        m: *const windows_numerics::Matrix4x4,
    ) -> Result<()> {
        // MultiplyTransform goes straight to the device, recording or not, and is not
        // recorded (SB-14, unconfirmed)
        // SAFETY: app-provided matrix.
        let m = unsafe { m.cast::<c::Matrix>().as_ref() }.ok_or_else(invalid)?;
        let mut core = self.core()?;
        let cur = core.transform(state.0 as u32).ok_or_else(invalid)?;
        let mut out = [[0.0f32; 4]; 4];
        for (i, row) in out.iter_mut().enumerate() {
            for (j, v) in row.iter_mut().enumerate() {
                *v = (0..4).map(|k| m[i][k] * cur[k][j]).sum();
            }
        }
        core.set_transform(state.0 as u32, out);
        Ok(())
    }
    fn set_viewport(&self, v: *const D3DVIEWPORT9) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Viewport]);
        // SAFETY: app-provided viewport.
        let v = unsafe { v.as_ref() }.ok_or_else(invalid)?;
        self.core()?.set_viewport(Viewport9 {
            x: v.X,
            y: v.Y,
            width: v.Width,
            height: v.Height,
            min_z: v.MinZ,
            max_z: v.MaxZ,
        });
        Ok(())
    }
    fn get_viewport(&self, out: *mut D3DVIEWPORT9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let v = self.core()?.viewport;
        *out = D3DVIEWPORT9 {
            X: v.x,
            Y: v.y,
            Width: v.width,
            Height: v.height,
            MinZ: v.min_z,
            MaxZ: v.max_z,
        };
        Ok(())
    }
    fn set_material(&self, m: *const D3DMATERIAL9) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Material]);
        // SAFETY: app-provided material.
        let m = unsafe { m.as_ref() }.ok_or_else(invalid)?;
        let cv = |c: &D3DCOLORVALUE| [c.r, c.g, c.b, c.a];
        self.core()?.set_material(Material9 {
            diffuse: cv(&m.Diffuse),
            ambient: cv(&m.Ambient),
            specular: cv(&m.Specular),
            emissive: cv(&m.Emissive),
            power: m.Power,
        });
        Ok(())
    }
    fn get_material(&self, out: *mut D3DMATERIAL9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let m = self.core()?.material;
        let cv = |c: [f32; 4]| D3DCOLORVALUE {
            r: c[0],
            g: c[1],
            b: c[2],
            a: c[3],
        };
        *out = D3DMATERIAL9 {
            Diffuse: cv(m.diffuse),
            Ambient: cv(m.ambient),
            Specular: cv(m.specular),
            Emissive: cv(m.emissive),
            Power: m.power,
        };
        Ok(())
    }
    fn set_light(&self, i: u32, l: *const D3DLIGHT9) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Light(i)]);
        // SAFETY: app-provided light.
        let l = unsafe { l.as_ref() }.ok_or_else(invalid)?;
        let cv = |c: &D3DCOLORVALUE| [c.r, c.g, c.b, c.a];
        let v = |v: &D3DVECTOR| [v.x, v.y, v.z];
        res(self.core()?.set_light(
            i,
            Light9 {
                ty: l.Type.0 as u32,
                diffuse: cv(&l.Diffuse),
                specular: cv(&l.Specular),
                ambient: cv(&l.Ambient),
                position: v(&l.Position),
                direction: v(&l.Direction),
                range: l.Range,
                falloff: l.Falloff,
                attenuation: [l.Attenuation0, l.Attenuation1, l.Attenuation2],
                theta: l.Theta,
                phi: l.Phi,
            },
        ))
    }
    fn get_light(&self, i: u32, out: *mut D3DLIGHT9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let core = self.core()?;
        let l = core
            .lights
            .get(i as usize)
            .copied()
            .flatten()
            .ok_or_else(invalid)?;
        let cv = |c: [f32; 4]| D3DCOLORVALUE {
            r: c[0],
            g: c[1],
            b: c[2],
            a: c[3],
        };
        let v = |v: [f32; 3]| D3DVECTOR {
            x: v[0],
            y: v[1],
            z: v[2],
        };
        *out = D3DLIGHT9 {
            Type: D3DLIGHTTYPE(l.ty as i32),
            Diffuse: cv(l.diffuse),
            Specular: cv(l.specular),
            Ambient: cv(l.ambient),
            Position: v(l.position),
            Direction: v(l.direction),
            Range: l.range,
            Falloff: l.falloff,
            Attenuation0: l.attenuation[0],
            Attenuation1: l.attenuation[1],
            Attenuation2: l.attenuation[2],
            Theta: l.theta,
            Phi: l.phi,
        };
        Ok(())
    }
    fn light_enable(&self, i: u32, on: BOOL) -> Result<()> {
        // enabling an unset light creates it: its definition is part of the set
        let _t = self.touch(|| vec![sb::Key::Light(i), sb::Key::LightEnable(i)]);
        res(self.core()?.light_enable(i, on.as_bool()))
    }
    fn get_light_enable(&self, i: u32, out: *mut BOOL) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let core = self.core()?;
        if core.lights.get(i as usize).copied().flatten().is_none() {
            return Err(invalid());
        }
        // D3D9 reports an enabled light as 128, not TRUE (Windows; d3d9-tables.md section S).
        *out = BOOL(if core.light_enabled[i as usize] {
            128
        } else {
            0
        });
        Ok(())
    }
    fn set_clip_plane(&self, i: u32, p: *const f32) -> Result<()> {
        let i = rules::clip_plane_slot(i) as u32;
        // SAFETY: app-provided 4 floats.
        let p = unsafe { p.cast::<[f32; 4]>().as_ref() }.ok_or_else(invalid)?;
        let _t = self.touch(|| vec![sb::Key::ClipPlane(i)]);
        let mut core = self.core()?;
        *core.clip_planes.get_mut(i as usize).ok_or_else(invalid)? = *p;
        core.clip_planes_changed();
        Ok(())
    }
    fn get_clip_plane(&self, i: u32, p: *mut f32) -> Result<()> {
        let i = rules::clip_plane_slot(i) as u32;
        // SAFETY: app-provided out pointer (4 floats).
        let out = unsafe { p.cast::<[f32; 4]>().as_mut() }.ok_or_else(invalid)?;
        *out = *self
            .core()?
            .clip_planes
            .get(i as usize)
            .ok_or_else(invalid)?;
        Ok(())
    }
    fn set_render_state(&self, s: D3DRENDERSTATETYPE, v: u32) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Rs(s.0 as u32)]);
        let mut core = self.core()?;
        core.set_render_state(s.0 as u32, v);
        // RESZ (docs/specs/d3d9-tables.md MS-12)
        if s == D3DRS_POINTSIZE && v == vmmate_d3d9::msaa::RESZ_CODE && super::msaa_on() {
            let mut r = self
                .gpu
                .lock_counted(crate::bstats::Lock::D9)
                .map_err(|_| invalid())?;
            core.resz(&mut r);
        }
        Ok(())
    }
    fn get_render_state(&self, s: D3DRENDERSTATETYPE, out: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = *self.core()?.rs.get(s.0 as usize).ok_or_else(invalid)?;
        Ok(())
    }
    fn create_state_block(&self, ty: D3DSTATEBLOCKTYPE) -> Result<IDirect3DStateBlock9> {
        // SB-1 (unconfirmed, today's answer): any other type is D3DERR_INVALIDCALL
        if !matches!(ty.0, sb::ALL | sb::PIXELSTATE | sb::VERTEXSTATE) {
            return Err(invalid());
        }
        self.not_recording()?;
        let block = {
            let core = self.core()?;
            let bound = self.com()?;
            let mut b = sb::Block::capture_keys(&sb::keys_of(ty.0, &core), &core, &bound.binds);
            b.keep_stream_offsets = true;
            b
        };
        let o: IDirect3DStateBlock9 = StateBlock9 {
            device: self.me()?,
            block: Mutex::new(block),
            _pool: self.pool_ref(c::pool::DEFAULT),
        }
        .into();
        crate::com::retval_guards::install_StateBlock9(&o);
        Ok(o)
    }
    fn begin_state_block(&self) -> Result<()> {
        // SB-17 (unconfirmed, today's answers): Begin while recording and End while not
        // recording are D3DERR_INVALIDCALL and leave the recording as it was; End with a NULL
        // out pointer is refused before this code runs (com::retval_guards)
        let mut rec = self.recording.lock().map_err(|_| invalid())?;
        if rec.is_some() {
            return Err(invalid());
        }
        *rec = Some(sb::Recording::default());
        Ok(())
    }
    fn end_state_block(&self) -> Result<IDirect3DStateBlock9> {
        let r = self
            .recording
            .lock()
            .map_err(|_| invalid())?
            .take()
            .ok_or_else(invalid)?;
        // the device never left its state (Touched): the block is what was recorded
        let block = r.finish();
        let o: IDirect3DStateBlock9 = StateBlock9 {
            device: self.me()?,
            block: Mutex::new(block),
            _pool: self.pool_ref(c::pool::DEFAULT),
        }
        .into();
        crate::com::retval_guards::install_StateBlock9(&o);
        Ok(o)
    }
    fn set_clip_status(&self, _s: *const D3DCLIPSTATUS9) -> Result<()> {
        Ok(())
    }
    fn get_clip_status(&self, s: *mut D3DCLIPSTATUS9) -> Result<()> {
        // SAFETY: app-provided out pointer.
        if let Some(s) = unsafe { s.as_mut() } {
            *s = D3DCLIPSTATUS9::default();
        }
        Ok(())
    }
    fn get_texture(&self, stage: u32) -> Result<IDirect3DBaseTexture9> {
        let slot = c::sampler_slot(stage).ok_or_else(invalid)?;
        self.com()?.binds.textures[slot]
            .as_ref()
            .map(|h| h.get())
            .ok_or_else(|| Error::from(S_OK))
    }
    fn set_texture(&self, stage: u32, t: Ref<IDirect3DBaseTexture9>) -> Result<()> {
        let _t = self.touch(|| {
            c::sampler_slot(stage)
                .map(|sl| sb::Key::Texture(sl as u32))
                .into_iter()
                .collect()
        });
        let slot = c::sampler_slot(stage).ok_or_else(invalid)?;
        let img = t.as_ref().map(image_of).transpose()?;
        self.core()?.set_texture(stage, img);
        self.com()?.binds.textures[slot] = t
            .as_ref()
            .and_then(|t| Held::of(t.as_raw() as usize, &[LIVE_TEX, LIVE_CUBE, LIVE_VOLUME]));
        Ok(())
    }
    fn get_texture_stage_state(
        &self,
        stage: u32,
        ty: D3DTEXTURESTAGESTATETYPE,
        out: *mut u32,
    ) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let core = self.core()?;
        *out = *core
            .tss
            .get(stage as usize)
            .and_then(|s| s.get(ty.0 as usize))
            .ok_or_else(invalid)?;
        Ok(())
    }
    fn set_texture_stage_state(
        &self,
        stage: u32,
        ty: D3DTEXTURESTAGESTATETYPE,
        v: u32,
    ) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Tss(stage, ty.0 as u32)]);
        self.core()?.set_stage_state(stage, ty.0 as u32, v);
        Ok(())
    }
    fn get_sampler_state(&self, s: u32, ty: D3DSAMPLERSTATETYPE, out: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let slot = c::sampler_slot(s).ok_or_else(invalid)?;
        *out = *self.core()?.ss[slot]
            .get(ty.0 as usize)
            .ok_or_else(invalid)?;
        Ok(())
    }
    fn set_sampler_state(&self, s: u32, ty: D3DSAMPLERSTATETYPE, v: u32) -> Result<()> {
        let _t = self.touch(|| {
            c::sampler_slot(s)
                .map(|sl| sb::Key::Ss(sl as u32, ty.0 as u32))
                .into_iter()
                .collect()
        });
        self.core()?.set_sampler_state(s, ty.0 as u32, v);
        Ok(())
    }
    fn validate_device(&self, passes: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        if let Some(p) = unsafe { passes.as_mut() } {
            *p = 1;
        }
        Ok(())
    }
    fn set_palette_entries(&self, n: u32, e: *const PALETTEENTRY) -> Result<()> {
        // SAFETY: 256 PALETTEENTRYs (4 bytes each).
        let e = unsafe { e.cast::<fmt::Palette>().as_ref() }.ok_or_else(invalid)?;
        self.core()?.palettes.insert(n, *e);
        Ok(())
    }
    fn get_palette_entries(&self, n: u32, e: *mut PALETTEENTRY) -> Result<()> {
        // SAFETY: room for 256 PALETTEENTRYs.
        let out = unsafe { e.cast::<fmt::Palette>().as_mut() }.ok_or_else(invalid)?;
        *out = *self.core()?.palettes.get(&n).ok_or_else(invalid)?;
        Ok(())
    }
    fn set_current_texture_palette(&self, n: u32) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Palette]);
        self.core()?.palette = n;
        Ok(())
    }
    fn get_current_texture_palette(&self, n: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { n.as_mut() }.ok_or_else(invalid)? = self.core()?.palette;
        Ok(())
    }
    fn set_scissor_rect(&self, r: *const RECT) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Scissor]);
        // SAFETY: app-provided rect.
        let r = unsafe { r.as_ref() }.ok_or_else(invalid)?;
        self.core()?.set_scissor([r.left, r.top, r.right, r.bottom]);
        Ok(())
    }
    fn get_scissor_rect(&self, out: *mut RECT) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let s = self.core()?.scissor;
        *out = RECT {
            left: s[0],
            top: s[1],
            right: s[2],
            bottom: s[3],
        };
        Ok(())
    }
    fn set_software_vertex_processing(&self, _b: BOOL) -> Result<()> {
        Ok(())
    }
    fn get_software_vertex_processing(&self) -> BOOL {
        FALSE
    }
    fn set_n_patch_mode(&self, _n: f32) -> Result<()> {
        Ok(())
    }
    fn get_n_patch_mode(&self) -> f32 {
        0.0
    }
    fn draw_primitive(&self, pt: D3DPRIMITIVETYPE, start: u32, count: u32) -> Result<()> {
        // more primitives than the caps allow are refused before any work (a fan's
        // generated index list is sized by the count)
        if count > MAX_PRIMITIVES {
            return Err(invalid());
        }
        res(self.with(|c, r| c.draw(r, pt.0 as u32, start, count))?)
    }
    fn draw_indexed_primitive(
        &self,
        pt: D3DPRIMITIVETYPE,
        base: i32,
        _min: u32,
        _num: u32,
        start: u32,
        count: u32,
    ) -> Result<()> {
        if count > MAX_PRIMITIVES {
            return Err(invalid());
        }
        res(self.with(|c, r| c.draw_indexed(r, pt.0 as u32, base, start, count))?)
    }
    fn draw_primitive_up(
        &self,
        pt: D3DPRIMITIVETYPE,
        count: u32,
        data: *const c_void,
        stride: u32,
    ) -> Result<()> {
        // bounded by the caps (MaxPrimitiveCount) and to a slice length (no wrap on
        // 32-bit): the byte count is computed from app values
        let n = up_bytes(fvf::vertex_count(pt.0 as u32, count), stride).ok_or_else(invalid)?;
        if data.is_null() || n == 0 || count > MAX_PRIMITIVES {
            return Err(invalid());
        }
        // SAFETY: the app passes `count` primitives of `stride`-byte vertices.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), n) };
        res(self.with(|c, r| c.draw_up(r, pt.0 as u32, count, bytes, stride))?)?;
        // the stream reset is not recorded by a state block (SB-14, unconfirmed)
        self.com()?.binds.streams[0] = None;
        Ok(())
    }
    fn draw_indexed_primitive_up(
        &self,
        pt: D3DPRIMITIVETYPE,
        min: u32,
        num: u32,
        count: u32,
        idx: *const c_void,
        ifmt: D3DFORMAT,
        data: *const c_void,
        stride: u32,
    ) -> Result<()> {
        let n = fvf::vertex_count(pt.0 as u32, count);
        let isz = if ifmt.0 == d3dfmt::INDEX32 { 4 } else { 2 };
        if idx.is_null() || data.is_null() || n == 0 || count > MAX_PRIMITIVES {
            return Err(invalid());
        }
        let ilen = up_bytes(n, isz).ok_or_else(invalid)?;
        let vlen =
            up_bytes(min.checked_add(num).ok_or_else(invalid)?, stride).ok_or_else(invalid)?;
        let n = ilen / isz as usize;
        // SAFETY: the app passes `n` indices and `min + num` vertices.
        let (ib, vb) = unsafe {
            (
                std::slice::from_raw_parts(idx.cast::<u8>(), n * isz as usize),
                std::slice::from_raw_parts(data.cast::<u8>(), vlen),
            )
        };
        res(self.with(|c, r| {
            c.draw_indexed_up(r, pt.0 as u32, min, num, count, ib, ifmt.0, vb, stride)
        })?)?;
        let mut b = self.com()?;
        b.binds.streams[0] = None;
        b.binds.indices = None;
        Ok(())
    }
    fn create_vertex_declaration(
        &self,
        e: *const D3DVERTEXELEMENT9,
    ) -> Result<IDirect3DVertexDeclaration9> {
        // FV-5 item 3 (OWN; Windows ends the process): a null array is D3DERR_INVALIDCALL, as is
        // a null ppDecl (retval_guards)
        if e.is_null() {
            return Err(invalid());
        }
        let elems = res(fvf::parse_decl(
            |i| {
                // SAFETY: the app's array ends with D3DDECL_END (bounded to 65 elements).
                let x = unsafe { *e.add(i) };
                VertexElement {
                    stream: x.Stream,
                    offset: x.Offset,
                    ty: x.Type,
                    method: x.Method,
                    usage: x.Usage,
                    usage_index: x.UsageIndex,
                }
                .to_bytes()
            },
            fvf::DECL_READ_MAX,
        ))?;
        self.new_declaration(elems)
    }
    fn set_vertex_declaration(&self, d: Ref<IDirect3DVertexDeclaration9>) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Decl]);
        let decl = match d.as_ref() {
            Some(d) => Some(d.cast_object_ref::<VertexDeclaration9>()?.decl.clone()),
            None => None,
        };
        self.core()?.set_decl(decl);
        self.com()?.binds.decl = d.as_ref().map(Bind::new);
        Ok(())
    }
    fn get_vertex_declaration(&self) -> Result<IDirect3DVertexDeclaration9> {
        if let Some(d) = self.com()?.binds.decl.as_ref().map(Bind::get) {
            return Ok(d);
        }
        // a declaration set through SetFVF; FV-3a: none on a new device and after
        // SetVertexDeclaration(NULL), D3D_OK with a null declaration (the null-out shim)
        let decl = self.core()?.decl.clone().ok_or_else(|| Error::from(S_OK))?;
        let d: IDirect3DVertexDeclaration9 = VertexDeclaration9 {
            binds: AtomicU32::new(0),
            decl,
            device: self.me()?,
        }
        .into();
        crate::com::retval_guards::install_VertexDeclaration9(&d);
        priv_decl::patch(d.as_raw());
        Ok(d)
    }
    // FV-3a: SetFVF(0) is D3D_OK, leaves the declaration and records nothing in a recording
    // state block; FV-6: a non-zero code makes FV-2's declaration
    // current.
    fn set_fvf(&self, f: u32) -> Result<()> {
        // FV-3a: while a block records, SetFVF(0) returns D3D_OK and neither records nor sets
        // anything (sb::set_fvf_keys gives it no state to put back)
        if !self
            .recording
            .lock()
            .map_or(true, |r| sb::set_fvf_sets(f, &r))
        {
            return Ok(());
        }
        let _t = self.touch(|| sb::set_fvf_keys(f));
        self.core()?.set_fvf(f);
        self.com()?.binds.decl = None;
        Ok(())
    }
    // FV-6: the code as SetFVF got it, or FV-4 of the current declaration's elements; FV-3a: 0
    // on a new device and after SetVertexDeclaration(NULL).
    fn get_fvf(&self, out: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = self.core()?.decl.as_ref().map_or(0, |d| d.fvf);
        Ok(())
    }
    fn shader(&self, p: *const u32, vertex: bool) -> Result<Arc<Shader9>> {
        if p.is_null() {
            return Err(invalid());
        }
        // SAFETY: the app's bytecode ends with the END token (measure stops there).
        let n = vmmate_d3d9::sm::measure(|i| unsafe { *p.add(i) }, 1 << 20).ok_or_else(invalid)?;
        // SAFETY: as above, `n` tokens are readable.
        let tokens = unsafe { std::slice::from_raw_parts(p, n) }.to_vec();
        let s = Shader9::new(tokens, &self.graveyard).map_err(hr)?;
        if s.is_vertex() != vertex {
            return Err(invalid());
        }
        Ok(Arc::new(s))
    }
    fn create_vertex_shader(&self, p: *const u32) -> Result<IDirect3DVertexShader9> {
        let i: IDirect3DVertexShader9 = VertexShader9 {
            binds: AtomicU32::new(0),
            shader: self.shader(p, true)?,
            device: self.me()?,
            raw: AtomicUsize::new(0),
        }
        .into();
        crate::com::retval_guards::install_VertexShader9(&i);
        register_texture(i.as_raw(), LIVE_VS, i.cast_object_ref::<VertexShader9>()?);
        priv_vs::patch(i.as_raw());
        Ok(i)
    }
    fn set_vertex_shader(&self, s: Ref<IDirect3DVertexShader9>) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Vs]);
        // the binding is internal: no call through the app's pointer (D3D9 leaves its
        // count alone, and apps may hand over a pointer whose vtable they changed)
        let sh = match s.as_ref() {
            Some(s) => {
                let (kind, at) = live_entry(s.as_raw() as usize).ok_or_else(invalid)?;
                if kind != LIVE_VS {
                    return Err(invalid());
                }
                // SAFETY: a registered, live shader of this kind (the app holds it).
                Some(
                    unsafe { &*(at as *const VertexShader9_Impl) }
                        .shader
                        .clone(),
                )
            }
            None => None,
        };
        self.core()?.set_vertex_shader(sh);
        self.com()?.binds.vs = s
            .as_ref()
            .and_then(|s| Held::of(s.as_raw() as usize, &[LIVE_VS]));
        Ok(())
    }
    fn get_vertex_shader(&self) -> Result<IDirect3DVertexShader9> {
        self.com()?
            .binds
            .vs
            .as_ref()
            .map(|h| h.get())
            .ok_or_else(|| Error::from(S_OK))
    }
    fn set_vertex_shader_constant_f(&self, start: u32, d: *const f32, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::VsF)
                .collect()
        });
        let v = slice4::<f32>(d, n)?;
        res(self.core()?.set_vs_f(start, v))
    }
    fn get_vertex_shader_constant_f(&self, start: u32, d: *mut f32, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.vs_f, start, d.cast(), n)
    }
    fn set_vertex_shader_constant_i(&self, start: u32, d: *const i32, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::VsI)
                .collect()
        });
        let v = slice4::<i32>(d, n)?;
        res(self.core()?.set_vs_i(start, v))
    }
    fn get_vertex_shader_constant_i(&self, start: u32, d: *mut i32, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.vs_i, start, d.cast(), n)
    }
    fn set_vertex_shader_constant_b(&self, start: u32, d: *const BOOL, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::VsB)
                .collect()
        });
        let v = slice1(d, n)?;
        res(self.core()?.set_vs_b(start, &v))
    }
    fn get_vertex_shader_constant_b(&self, start: u32, d: *mut BOOL, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.vs_b, start, d.cast(), n)
    }
    fn set_stream_source(
        &self,
        i: u32,
        b: Ref<IDirect3DVertexBuffer9>,
        offset: u32,
        stride: u32,
    ) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Stream(i)]);
        if i >= 16 {
            return Err(invalid());
        }
        let buf = match b.as_ref() {
            Some(b) => Some(b.cast_object_ref::<VertexBuffer9>()?.buf.clone()),
            None => None,
        };
        {
            let mut core = self.core()?;
            let st = &mut core.streams[i as usize];
            // unbinding keeps the stream's offset and stride (Windows; d3d9-tables.md section S).
            *st = match buf {
                Some(_) => Stream {
                    buffer: buf,
                    offset,
                    stride,
                },
                None => Stream {
                    buffer: None,
                    ..*st
                },
            };
        }
        self.com()?.binds.streams[i as usize] = b.as_ref().map(Bind::new);
        Ok(())
    }
    fn get_stream_source(
        &self,
        i: u32,
        out: OutRef<IDirect3DVertexBuffer9>,
        offset: *mut u32,
        stride: *mut u32,
    ) -> Result<()> {
        if i >= 16 {
            return Err(invalid());
        }
        let core = self.core()?;
        let s = &core.streams[i as usize];
        // SAFETY: app-provided out pointers.
        unsafe {
            if let Some(o) = offset.as_mut() {
                *o = s.offset;
            }
            if let Some(o) = stride.as_mut() {
                *o = s.stride;
            }
        }
        out.write(
            self.com()?.binds.streams[i as usize]
                .as_ref()
                .map(Bind::get),
        )
    }
    fn set_stream_source_freq(&self, i: u32, f: u32) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::StreamFreq(i)]);
        if i >= 16 {
            return Err(invalid());
        }
        // stream 0 cannot hold instance data; a zero count is invalid
        if (i == 0 && f & c::stream_freq::INSTANCEDATA != 0) || f & c::stream_freq::COUNT == 0 {
            return Err(invalid());
        }
        self.core()?.stream_freq[i as usize] = f;
        Ok(())
    }
    fn get_stream_source_freq(&self, i: u32, out: *mut u32) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = *self
            .core()?
            .stream_freq
            .get(i as usize)
            .ok_or_else(invalid)?;
        Ok(())
    }
    fn set_indices(&self, b: Ref<IDirect3DIndexBuffer9>) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Indices]);
        let buf = match b.as_ref() {
            Some(b) => Some(b.cast_object_ref::<IndexBuffer9>()?.buf.clone()),
            None => None,
        };
        self.core()?.indices = buf;
        self.com()?.binds.indices = b.as_ref().map(Bind::new);
        Ok(())
    }
    fn get_indices(&self) -> Result<IDirect3DIndexBuffer9> {
        self.com()?
            .binds
            .indices
            .as_ref()
            .map(Bind::get)
            .ok_or_else(|| Error::from(S_OK))
    }
    fn create_pixel_shader(&self, p: *const u32) -> Result<IDirect3DPixelShader9> {
        let i: IDirect3DPixelShader9 = PixelShader9 {
            binds: AtomicU32::new(0),
            shader: self.shader(p, false)?,
            device: self.me()?,
            raw: AtomicUsize::new(0),
        }
        .into();
        crate::com::retval_guards::install_PixelShader9(&i);
        register_texture(i.as_raw(), LIVE_PS, i.cast_object_ref::<PixelShader9>()?);
        priv_ps::patch(i.as_raw());
        Ok(i)
    }
    fn set_pixel_shader(&self, s: Ref<IDirect3DPixelShader9>) -> Result<()> {
        let _t = self.touch(|| vec![sb::Key::Ps]);
        let sh = match s.as_ref() {
            Some(s) => {
                let (kind, at) = live_entry(s.as_raw() as usize).ok_or_else(invalid)?;
                if kind != LIVE_PS {
                    return Err(invalid());
                }
                // SAFETY: a registered, live shader of this kind (the app holds it).
                Some(unsafe { &*(at as *const PixelShader9_Impl) }.shader.clone())
            }
            None => None,
        };
        self.core()?.set_pixel_shader(sh);
        self.com()?.binds.ps = s
            .as_ref()
            .and_then(|s| Held::of(s.as_raw() as usize, &[LIVE_PS]));
        Ok(())
    }
    fn get_pixel_shader(&self) -> Result<IDirect3DPixelShader9> {
        self.com()?
            .binds
            .ps
            .as_ref()
            .map(|h| h.get())
            .ok_or_else(|| Error::from(S_OK))
    }
    fn set_pixel_shader_constant_f(&self, start: u32, d: *const f32, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::PsF)
                .collect()
        });
        let v = slice4::<f32>(d, n)?;
        res(self.core()?.set_ps_f(start, v))
    }
    fn get_pixel_shader_constant_f(&self, start: u32, d: *mut f32, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.ps_f, start, d.cast(), n)
    }
    fn set_pixel_shader_constant_i(&self, start: u32, d: *const i32, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::PsI)
                .collect()
        });
        let v = slice4::<i32>(d, n)?;
        res(self.core()?.set_ps_i(start, v))
    }
    fn get_pixel_shader_constant_i(&self, start: u32, d: *mut i32, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.ps_i, start, d.cast(), n)
    }
    fn set_pixel_shader_constant_b(&self, start: u32, d: *const BOOL, n: u32) -> Result<()> {
        let _t = self.touch(|| {
            (start..start.saturating_add(n))
                .take(RECORDED_CONSTANTS)
                .map(sb::Key::PsB)
                .collect()
        });
        let v = slice1(d, n)?;
        res(self.core()?.set_ps_b(start, &v))
    }
    fn get_pixel_shader_constant_b(&self, start: u32, d: *mut BOOL, n: u32) -> Result<()> {
        let core = self.core()?;
        copy_out(&core.ps_b, start, d.cast(), n)
    }
    fn create_query(&self, ty: D3DQUERYTYPE) -> Result<IDirect3DQuery9> {
        if !query_supported(ty.0) {
            return Err(D3DERR_NOTAVAILABLE.into());
        }
        let o: IDirect3DQuery9 = Query9 {
            ty: ty.0,
            device: self.me()?,
            gpu: self.gpu.clone(),
            fence_wait: self.fence_wait,
            fence: AtomicU64::new(0),
            polls: AtomicU32::new(0),
            stamp: AtomicU64::new(0),
            slot: Mutex::new(None),
            unslotted: AtomicU64::new(0),
            ends_from: AtomicU64::new(0),
            bracket: Mutex::new(None),
            occl: Default::default(),
            _pool: self.pool_ref(c::pool::DEFAULT),
        }
        .into();
        if matches!(ty.0, Q_TIMESTAMP..=Q_TIMESTAMPFREQ) && self.fence_wait.is_some() {
            // the clock handshake starts now (at load), so Issue never waits for it
            crate::com::tsq::start(&self.gpu);
        }
        crate::com::retval_guards::install_Query9(&o);
        Ok(o)
    }

    // ---------------------------------------------------------------- IDirect3DDevice9Ex
    // (only the ones not listed as NYI in the generator)
}

// ------------------------------------------------------------------ helpers

fn slice4<'a, T>(p: *const T, n: u32) -> Result<&'a [[T; 4]]> {
    if p.is_null() {
        return Err(invalid());
    }
    // SAFETY: the app passes `n` vectors of 4 values.
    Ok(unsafe { std::slice::from_raw_parts(p.cast::<[T; 4]>(), n.min(4096) as usize) })
}

fn slice1(p: *const BOOL, n: u32) -> Result<Vec<u32>> {
    if p.is_null() {
        return Err(invalid());
    }
    // SAFETY: the app passes `n` BOOLs.
    let s = unsafe { std::slice::from_raw_parts(p, n.min(4096) as usize) };
    Ok(s.iter().map(|b| u32::from(b.as_bool())).collect())
}

fn copy_out<T: Copy>(src: &[T], start: u32, dst: *mut T, n: u32) -> Result<()> {
    let s = start as usize;
    let part = src.get(s..s + n as usize).ok_or_else(invalid)?;
    if dst.is_null() {
        return Err(invalid());
    }
    // SAFETY: the app's buffer holds `n` elements.
    unsafe { std::ptr::copy_nonoverlapping(part.as_ptr(), dst, part.len()) };
    Ok(())
}

/// A StretchRect rectangle inside a `w` x `h` surface (None: the whole surface). Empty,
/// inverted, past the surface or with a negative left or top is an invalid call
/// (d3d9-tables-o.md OS-2).
fn stretch_rect_of(r: Option<&RECT>, w: u32, h: u32) -> Result<[u32; 4]> {
    let Some(r) = r else {
        return Ok([0, 0, w, h]);
    };
    if r.left < 0 || r.top < 0 {
        return Err(invalid());
    }
    let r = rect_u(r);
    if r[0] >= r[2] || r[1] >= r[3] || r[2] > w || r[3] > h {
        return Err(invalid());
    }
    Ok(r)
}

fn rect_u(r: &RECT) -> [u32; 4] {
    [
        r.left.max(0) as u32,
        r.top.max(0) as u32,
        r.right.max(0) as u32,
        r.bottom.max(0) as u32,
    ]
}

/// The image and subresource behind a surface interface.
fn surface_of(s: &IDirect3DSurface9) -> Result<(Arc<Image>, u32)> {
    let s = s.cast_object_ref::<Surface9>()?;
    Ok((s.img.clone(), s.sub))
}

/// The image behind any texture interface.
fn image_of(t: &IDirect3DBaseTexture9) -> Result<Arc<Image>> {
    let (kind, at) = live_entry(t.as_raw() as usize).ok_or_else(invalid)?;
    // SAFETY: a registered pointer names a live object of that kind at `at`; the app holds
    // it for the duration of the call.
    unsafe {
        Ok(match kind {
            LIVE_TEX => (&*(at as *const Texture9_Impl)).img.clone(),
            LIVE_CUBE => (&*(at as *const CubeTexture9_Impl)).img.clone(),
            LIVE_VOLUME => (&*(at as *const VolumeTexture9_Impl)).img.clone(),
            _ => return Err(invalid()),
        })
    }
}

const LIVE_TEX: u8 = 0;
const LIVE_CUBE: u8 = 1;
const LIVE_VOLUME: u8 = 2;
const LIVE_VS: u8 = 3;
const LIVE_PS: u8 = 4;

/// (kind, object address) of a registered interface pointer.
fn live_entry(raw: usize) -> Option<(u8, usize)> {
    let m = TEXTURES.lock().ok()?;
    let &(kind, delta) = m.get(&raw)?;
    Some((kind, raw.wrapping_sub(delta)))
}

/// A counted reference to a registered object (texture or shader) that is taken, cloned and
/// released on the object itself, never through its vtable: D3D9 apps may swap a bound object's
/// vtable, and binding must not call through it (Windows; d3d9-tables.md section S).
pub(crate) struct Held {
    raw: usize,
    kind: u8,
    at: usize,
}

impl Held {
    /// A counted reference to the registered object behind `raw` of one of `want`.
    fn of(raw: usize, want: &[u8]) -> Option<Held> {
        let m = TEXTURES.lock().ok()?;
        let &(kind, delta) = m.get(&raw)?;
        if !want.contains(&kind) {
            return None;
        }
        let h = Held {
            raw,
            kind,
            at: raw.wrapping_sub(delta),
        };
        // SAFETY: registered and live (the registry lock is held).
        unsafe {
            h.add_ref();
            h.binds().fetch_add(1, Ordering::AcqRel);
        }
        Some(h)
    }
    /// The object's private (binding) count.
    ///
    /// # Safety
    /// The object is live.
    unsafe fn binds(&self) -> &AtomicU32 {
        // SAFETY: per the contract.
        unsafe {
            match self.kind {
                LIVE_TEX => &(&*(self.at as *const Texture9_Impl)).binds,
                LIVE_CUBE => &(&*(self.at as *const CubeTexture9_Impl)).binds,
                LIVE_VOLUME => &(&*(self.at as *const VolumeTexture9_Impl)).binds,
                LIVE_VS => &(&*(self.at as *const VertexShader9_Impl)).binds,
                _ => &(&*(self.at as *const PixelShader9_Impl)).binds,
            }
        }
    }
    /// # Safety
    /// The object is live.
    unsafe fn add_ref(&self) {
        // SAFETY: per the contract.
        unsafe {
            match self.kind {
                LIVE_TEX => (&*(self.at as *const Texture9_Impl)).AddRef(),
                LIVE_CUBE => (&*(self.at as *const CubeTexture9_Impl)).AddRef(),
                LIVE_VOLUME => (&*(self.at as *const VolumeTexture9_Impl)).AddRef(),
                LIVE_VS => (&*(self.at as *const VertexShader9_Impl)).AddRef(),
                _ => (&*(self.at as *const PixelShader9_Impl)).AddRef(),
            };
        }
    }
    /// The object as `I` (a new counted reference).
    fn get<I: Interface>(&self) -> I {
        // SAFETY: this reference keeps the object alive; the new one is owned by the result.
        unsafe {
            self.add_ref();
            I::from_raw(self.raw as *mut c_void)
        }
    }
}

impl sb::Hold for Held {
    fn id(&self) -> usize {
        self.raw
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        // SAFETY: this reference keeps the object alive.
        unsafe {
            self.add_ref();
            self.binds().fetch_add(1, Ordering::AcqRel);
        }
        Held { ..*self }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: the reference this Held owns keeps the object alive until released.
        unsafe { self.binds().fetch_sub(1, Ordering::AcqRel) };
        // SAFETY: the reference this Held owns, released on the object (may free it).
        unsafe {
            match self.kind {
                LIVE_TEX => Texture9_Impl::Release(self.at as *mut Texture9_Impl),
                LIVE_CUBE => CubeTexture9_Impl::Release(self.at as *mut CubeTexture9_Impl),
                LIVE_VOLUME => VolumeTexture9_Impl::Release(self.at as *mut VolumeTexture9_Impl),
                LIVE_VS => VertexShader9_Impl::Release(self.at as *mut VertexShader9_Impl),
                _ => PixelShader9_Impl::Release(self.at as *mut PixelShader9_Impl),
            };
        }
    }
}

/// An object whose bindings are private references (`binds`).
pub(crate) trait BindCount: Interface + Clone {
    fn binds(&self) -> Option<&AtomicU32>;
}
impl BindCount for IDirect3DVertexBuffer9 {
    fn binds(&self) -> Option<&AtomicU32> {
        self.cast_object_ref::<VertexBuffer9>()
            .ok()
            .map(|o| &o.binds)
    }
}
impl BindCount for IDirect3DVertexDeclaration9 {
    fn binds(&self) -> Option<&AtomicU32> {
        self.cast_object_ref::<VertexDeclaration9>()
            .ok()
            .map(|o| &o.binds)
    }
}
impl BindCount for IDirect3DIndexBuffer9 {
    fn binds(&self) -> Option<&AtomicU32> {
        self.cast_object_ref::<IndexBuffer9>()
            .ok()
            .map(|o| &o.binds)
    }
}

/// A buffer the device binds (SetStreamSource, SetIndices) or a state block holds: a
/// reference that keeps it alive without showing in its count (D3D9: binding does not
/// change the count AddRef/Release report; the app's last Release while bound reports 0
/// and the buffer lives on until unbound).
pub(crate) struct Bind<I: BindCount>(I);

impl<I: BindCount> Bind<I> {
    pub(crate) fn new(i: &I) -> Self {
        let c = i.clone();
        if let Some(b) = c.binds() {
            b.fetch_add(1, Ordering::AcqRel);
        }
        Bind(c)
    }
    /// A new counted (app) reference.
    pub(crate) fn get(&self) -> I {
        self.0.clone()
    }
    pub(crate) fn as_raw(&self) -> *mut c_void {
        self.0.as_raw()
    }
}

impl<I: BindCount> sb::Hold for Bind<I> {
    fn id(&self) -> usize {
        self.as_raw() as usize
    }
}

impl<I: BindCount> Clone for Bind<I> {
    fn clone(&self) -> Self {
        Bind::new(&self.0)
    }
}

impl<I: BindCount> Drop for Bind<I> {
    fn drop(&mut self) {
        // the private count first: the Release that follows (the field's drop) may free it
        if let Some(b) = self.0.binds() {
            b.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// AddRef/Release hooks of objects with private binding references: the count they
/// report leaves `binds` out (read before the original runs: a Release may free it).
macro_rules! private_count_hooks {
    ($iface:ty, $obj:ty, $vt:ty, $add:ident, $rel:ident, $oa:ident, $or:ident, $patch:ident, $($f:ident).+) => {
        static $oa: AtomicUsize = AtomicUsize::new(0);
        static $or: AtomicUsize = AtomicUsize::new(0);
        unsafe fn binds_of(this: *mut c_void) -> u32 {
            // SAFETY: a live interface of ours (called through our vtable).
            unsafe { <$iface>::from_raw_borrowed(&this) }
                .and_then(|i| i.cast_object_ref::<$obj>().ok())
                .map_or(0, |o| o.binds.load(Ordering::Acquire))
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            // SAFETY: called through our vtable; the saved original slot.
            unsafe {
                let b = binds_of(this);
                let n = std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&$oa))(this);
                n.saturating_sub(b)
            }
        }
        unsafe extern "system" fn $rel(this: *mut c_void) -> u32 {
            // SAFETY: as above; nothing of the object is touched after its Release.
            unsafe {
                let b = binds_of(this);
                let n = std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&$or))(this);
                n.saturating_sub(b)
            }
        }
        pub(crate) fn $patch(raw: *mut c_void) {
            crate::com::patch_slots(
                raw,
                &[
                    (std::mem::offset_of!($vt, $($f).+.AddRef), $add as *const () as usize, &$oa),
                    (std::mem::offset_of!($vt, $($f).+.Release), $rel as *const () as usize, &$or),
                ],
            );
        }
    };
}

mod priv_tex {
    use super::*;
    private_count_hooks!(
        IDirect3DTexture9,
        Texture9,
        IDirect3DTexture9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__.base__.base__
    );
}
mod priv_cube {
    use super::*;
    private_count_hooks!(
        IDirect3DCubeTexture9,
        CubeTexture9,
        IDirect3DCubeTexture9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__.base__.base__
    );
}
mod priv_vol {
    use super::*;
    private_count_hooks!(
        IDirect3DVolumeTexture9,
        VolumeTexture9,
        IDirect3DVolumeTexture9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__.base__.base__
    );
}
mod priv_vb {
    use super::*;
    private_count_hooks!(
        IDirect3DVertexBuffer9,
        VertexBuffer9,
        IDirect3DVertexBuffer9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__.base__
    );
}
mod priv_ib {
    use super::*;
    private_count_hooks!(
        IDirect3DIndexBuffer9,
        IndexBuffer9,
        IDirect3DIndexBuffer9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__.base__
    );
}
mod priv_decl {
    use super::*;
    private_count_hooks!(
        IDirect3DVertexDeclaration9,
        VertexDeclaration9,
        IDirect3DVertexDeclaration9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__
    );
}
mod priv_vs {
    use super::*;
    private_count_hooks!(
        IDirect3DVertexShader9,
        VertexShader9,
        IDirect3DVertexShader9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__
    );
}
mod priv_ps {
    use super::*;
    private_count_hooks!(
        IDirect3DPixelShader9,
        PixelShader9,
        IDirect3DPixelShader9_Vtbl,
        add,
        rel,
        OA,
        OR,
        patch,
        base__
    );
}

/// Live textures by interface pointer: kind (0 2D, 1 cube, 2 volume) and the offset of the
/// object behind the pointer, so the device reaches a texture without calling through
/// the app's pointer (D3D9 binding leaves its count alone; apps may swap its vtable).
static TEXTURES: Mutex<crate::fasthash::FastMap<usize, (u8, usize)>> = Mutex::new(
    crate::fasthash::FastMap::with_hasher(crate::fasthash::FastBuild::new()),
);

trait TexRaw {
    fn raw_slot(&self) -> &AtomicUsize;
}
impl TexRaw for Texture9_Impl {
    fn raw_slot(&self) -> &AtomicUsize {
        &self.raw
    }
}
impl TexRaw for CubeTexture9_Impl {
    fn raw_slot(&self) -> &AtomicUsize {
        &self.raw
    }
}
impl TexRaw for VolumeTexture9_Impl {
    fn raw_slot(&self) -> &AtomicUsize {
        &self.raw
    }
}
impl TexRaw for VertexShader9_Impl {
    fn raw_slot(&self) -> &AtomicUsize {
        &self.raw
    }
}
impl TexRaw for PixelShader9_Impl {
    fn raw_slot(&self) -> &AtomicUsize {
        &self.raw
    }
}

fn register_texture<T: TexRaw>(raw: *mut c_void, kind: u8, obj: &T) {
    obj.raw_slot().store(raw as usize, Ordering::Relaxed);
    let delta = (raw as usize).wrapping_sub(obj as *const T as usize);
    if let Ok(mut m) = TEXTURES.lock() {
        m.insert(raw as usize, (kind, delta));
    }
}

fn unregister_texture(raw: usize) {
    if let Ok(mut m) = TEXTURES.lock() {
        m.remove(&raw);
    }
}

/// UpdateSurface with a source rect / destination point: rows through the CPU copies.
fn copy_rect(
    rec: &mut Recorder,
    s: &Image,
    ssub: u32,
    sr: Option<&RECT>,
    d: &Image,
    dsub: u32,
    dp: Option<&POINT>,
    pal: Option<&fmt::Palette>,
) -> c::Hr<()> {
    let (sw, sh, _) = s.level_size(s.level_of(ssub));
    let r = sr.map_or([0, 0, sw, sh], rect_u);
    let (dx, dy) = dp.map_or((0, 0), |p| (p.x.max(0) as u32, p.y.max(0) as u32));
    let (w, h) = (r[2].saturating_sub(r[0]), r[3].saturating_sub(r[1]));
    if s.d3dfmt != d.d3dfmt || w == 0 || h == 0 {
        return Err(c::D3DERR_INVALIDCALL);
    }
    let (sp, _) = s.level_layout(s.level_of(ssub));
    let (dpitch, _) = d.level_layout(d.level_of(dsub));
    let (bw, bh) = (s.fmt.block_w, s.fmt.block_h);
    let row = w.div_ceil(bw) as usize * s.fmt.block_bytes as usize;
    let src = s
        .source_bytes(rec, ssub)?
        .unwrap_or_else(|| vec![0; s.sub_bytes(ssub)]);
    // a destination whose copy was handed over is not fetched back for a rectangle: it is
    // handed over again below, so no copy that is current lacks rows (d3d9-tables-o.md OM-5)
    let lost = d.lost(dsub);
    let (dst_ptr, _, _) = d.lock(None, dsub, Some([dx, dy, dx + w, dy + h]), 0)?;
    for y in 0..h.div_ceil(bh) as usize {
        let so = (r[1] / bh) as usize * sp as usize
            + y * sp as usize
            + (r[0] / bw) as usize * s.fmt.block_bytes as usize;
        if let Some(srow) = src.get(so..so + row) {
            // SAFETY: the destination lock covers this rect's rows.
            unsafe {
                std::ptr::copy_nonoverlapping(srow.as_ptr(), dst_ptr.add(y * dpitch as usize), row)
            };
        }
    }
    d.unlock(rec, dsub, pal)?;
    if lost {
        d.release_subs([dsub]);
    }
    Ok(())
}

/// UpdateTexture of the part `b` (left, top, front, right, bottom, back) of a volume level:
/// the box's rows through the CPU copies, the level's other texels keeping what they held
/// (d3d9-tables-o.md OL-5b).
fn copy_box(
    rec: &mut Recorder,
    s: &Image,
    ssub: u32,
    d: &Image,
    dsub: u32,
    b: [u32; 6],
    pal: Option<&fmt::Palette>,
) -> c::Hr<()> {
    let (sp, sslice) = s.level_layout(s.level_of(ssub));
    let (dp, dslice) = d.level_layout(d.level_of(dsub));
    let (bw, bh) = (s.fmt.block_w.max(1), s.fmt.block_h.max(1));
    let bb = s.fmt.block_bytes as usize;
    let x = (b[0] / bw) as usize * bb;
    let row = (b[3].div_ceil(bw).saturating_sub(b[0] / bw)) as usize * bb;
    let src = s.source_bytes(rec, ssub)?.unwrap_or_default();
    let len = dslice.saturating_mul(d.level_size(d.level_of(dsub)).2 as usize);
    let (dst, _, _) = d.lock(None, dsub, None, 0)?;
    for z in b[2] as usize..b[5] as usize {
        for y in (b[1] / bh) as usize..b[4].div_ceil(bh) as usize {
            let so = z
                .saturating_mul(sslice)
                .saturating_add(y.saturating_mul(sp as usize))
                .saturating_add(x);
            let o = z
                .saturating_mul(dslice)
                .saturating_add(y.saturating_mul(dp as usize))
                .saturating_add(x);
            if let Some(srow) = src.get(so..so.saturating_add(row))
                && o.saturating_add(row) <= len
            {
                // SAFETY: the destination lock covers the whole level, `len` bytes.
                unsafe { std::ptr::copy_nonoverlapping(srow.as_ptr(), dst.add(o), row) };
            }
        }
    }
    d.unlock(rec, dsub, pal)
}

// ------------------------------------------------------------------ swap chain

#[implement(IDirect3DSwapChain9Ex)]
pub struct SwapChain9 {
    /// The device (not counted for the implicit swap chain, which the device owns).
    device: usize,
    /// Additional swap chains hold their device.
    #[allow(dead_code, reason = "held only for its reference count on the device")]
    owner: Option<IDirect3DDevice9>,
    st: Mutex<ScState>,
    /// The implicit swap chain's app-visible count (see `Surface9::public`).
    public: Option<AtomicU32>,
    /// An additional swap chain blocks a D3D9 Reset while it lives (Microsoft's Reset
    /// documentation: release additional swap chains first).
    pool: Mutex<Option<PoolRef>>,
}

static ORIG_SC_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_SC_RELEASE: AtomicUsize = AtomicUsize::new(0);

/// The implicit swap chain behind an app-visible pointer, if it is one.
///
/// # Safety
/// `this` is a live swap chain of ours.
unsafe fn implicit_sc<'a>(this: *mut c_void) -> Option<&'a SwapChain9_Impl> {
    // SAFETY: per the contract.
    let i = unsafe { IDirect3DSwapChain9::from_raw_borrowed(&this) }?;
    let s = i.cast_object_ref::<SwapChain9>().ok()?;
    s.public.as_ref()?;
    // SAFETY: the implementation lives as long as the interface it was reached from.
    Some(unsafe { &*(s as *const SwapChain9_Impl) })
}

unsafe extern "system" fn sc_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: called through our swap chain vtable.
    match unsafe { implicit_sc(this) } {
        Some(s) => match s.public.as_ref() {
            // SAFETY: the device owns (outlives) its implicit swap chain.
            Some(p) => unsafe { public_add_ref(p, s.device as *mut c_void) },
            None => 0,
        },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_SC_ADDREF))(this)
        },
    }
}

unsafe extern "system" fn sc_release(this: *mut c_void) -> u32 {
    // SAFETY: called through our swap chain vtable.
    match unsafe { implicit_sc(this) } {
        Some(s) => match s.public.as_ref() {
            // SAFETY: as above.
            Some(p) => unsafe { public_release(p, s.device as *mut c_void) },
            None => 0,
        },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_SC_RELEASE))(this)
        },
    }
}

/// The device's implicit swap chain, held internally (see `SurfObj`).
type ScObj = ComObject<SwapChain9>;

#[derive(Default)]
struct ScState {
    hwnd: HWND,
    params: D3DPRESENT_PARAMETERS,
    bbs: Vec<Arc<Image>>,
    /// The back buffer surfaces (stable objects; their container is this swap chain).
    surfaces: Vec<SurfObj>,
    /// Implicit surfaces a Reset replaced while the app still held them (D3D9Ex allows
    /// it): kept until the app's count is 0, so its later Release finds a live object.
    retired: Vec<SurfObj>,
}

/// Keeps the implicit surfaces the app still references, drops the others.
fn retain_held(v: &mut Vec<SurfObj>) {
    v.retain(|s| {
        s.public
            .as_ref()
            .is_some_and(|p| p.load(Ordering::Acquire) > 0)
    });
}

/// Back buffer surfaces stop naming a swap chain that drops them (Reset, release).
fn detach_surfaces(surfaces: &[SurfObj]) {
    for s in surfaces {
        if let Container::SwapChain(p) = &s.container {
            p.store(0, Ordering::Release);
        }
    }
}

impl Drop for SwapChain9 {
    fn drop(&mut self) {
        if let Ok(st) = self.st.get_mut() {
            detach_surfaces(&st.surfaces);
        }
    }
}

impl SwapChain9 {
    /// A swap chain: the implicit one (no `owner`, app-visible count) or an additional one.
    fn create(dev: &IDirect3DDevice9Ex, owner: Option<IDirect3DDevice9>) -> ScObj {
        let implicit = owner.is_none();
        let o = ComObject::new(SwapChain9 {
            device: dev.as_raw() as usize,
            owner,
            st: Mutex::new(ScState::default()),
            public: implicit.then(|| AtomicU32::new(0)),
            pool: Mutex::new(None),
        });
        let i = o.as_interface::<IDirect3DSwapChain9Ex>();
        if let Ok(u) = i.cast::<IUnknown>() {
            crate::com::retval_guards::install_SwapChain9(&u);
        }
        patch_unk_qi(&*i, sc_unk_qi as *const () as usize, &ORIG_SC_UNK_QI);
        crate::com::patch_slots(
            i.as_raw(),
            &[
                (
                    std::mem::offset_of!(IDirect3DSwapChain9Ex_Vtbl, base__.base__.QueryInterface),
                    sc_qi as *const () as usize,
                    &ORIG_SC_QI,
                ),
                (
                    std::mem::offset_of!(IDirect3DSwapChain9Ex_Vtbl, base__.base__.AddRef),
                    sc_add_ref as *const () as usize,
                    &ORIG_SC_ADDREF,
                ),
                (
                    std::mem::offset_of!(IDirect3DSwapChain9Ex_Vtbl, base__.base__.Release),
                    sc_release as *const () as usize,
                    &ORIG_SC_RELEASE,
                ),
            ],
        );
        crate::com::hotpatch::swap_chain9(i.as_raw());
        super::trace9::object(i.as_raw(), super::trace9::Kind::SwapChain);
        o
    }

    /// Replaces the back buffers (and their surfaces); returns the new surfaces.
    fn rebuild(
        &self,
        me: &IDirect3DSwapChain9,
        dev: &IDirect3DDevice9,
        hwnd: HWND,
        params: D3DPRESENT_PARAMETERS,
        bbs: Vec<Arc<Image>>,
    ) -> Vec<SurfObj> {
        let surfaces: Vec<SurfObj> = bbs
            .iter()
            .map(|img| {
                Surface9::implicit(
                    img.clone(),
                    Container::SwapChain(AtomicUsize::new(me.as_raw() as usize)),
                    dev,
                )
            })
            .collect();
        let old = match self.st.lock() {
            Ok(mut st) => {
                let mut old = std::mem::replace(
                    &mut *st,
                    ScState {
                        hwnd,
                        params,
                        bbs,
                        surfaces: surfaces.clone(),
                        retired: Vec::new(),
                    },
                );
                detach_surfaces(&old.surfaces);
                let mut retired = std::mem::take(&mut old.retired);
                retired.append(&mut old.surfaces);
                retain_held(&mut retired);
                st.retired = retired;
                old
            }
            Err(_) => ScState::default(),
        };
        // the dropped surfaces go after the lock
        drop(old);
        surfaces
    }

    /// Keeps a replaced implicit surface (the old automatic depth stencil) while the
    /// app holds it.
    fn retire(&self, s: SurfObj) {
        if let Ok(mut st) = self.st.lock() {
            st.retired.push(s);
            retain_held(&mut st.retired);
        }
    }

    /// The presented back buffer.
    fn front(&self) -> Result<Arc<Image>> {
        let st = self.st.lock().map_err(|_| invalid())?;
        st.bbs.first().cloned().ok_or_else(invalid)
    }
}

/// Diagnostics (VMMATE_D3D9_TRACE): a 5x5 grid of back buffer pixels, read back.
fn log_back_buffer(dev: &Device9_Impl, bb: &Image) {
    let Ok(sys) = c::create_image(
        None,
        &dev.graveyard,
        ImageDesc {
            kind: ImageKind::Offscreen,
            d3dfmt: bb.d3dfmt,
            width: bb.width,
            height: bb.height,
            depth: 1,
            levels: 1,
            usage: 0,
            pool: c::pool::SYSTEMMEM,
            samples: 1,
            lockable: true,
        },
    ) else {
        return;
    };
    let Ok(mut r) = dev.gpu.lock_counted(crate::bstats::Lock::D9) else {
        return;
    };
    if bb.read_into(&mut r, 0, &sys, 0).is_err() {
        return;
    }
    drop(r);
    let Ok((p, pitch, _)) = sys.lock(None, 0, None, c::lock::READONLY) else {
        return;
    };
    let mut px = Vec::new();
    for gy in 0..5 {
        for gx in 0..5 {
            let (x, y) = (bb.width * (2 * gx + 1) / 10, bb.height * (2 * gy + 1) / 10);
            // SAFETY: (x, y) is inside the locked surface of `pitch`-byte rows.
            let v = unsafe {
                p.add(y as usize * pitch as usize + x as usize * 4)
                    .cast::<u32>()
                    .read_unaligned()
            };
            px.push(format!("{v:08x}"));
        }
    }
    log_line(&format!(
        "d3d9: back buffer grid (BGRA as u32): {}",
        px.join(" ")
    ));
}

impl SwapChain9_Impl {
    fn dev(&self) -> Result<&Device9_Impl> {
        // SAFETY: the device outlives its swap chain (it owns it), so the borrowed
        // interface and the implementation behind it live as long as `self`.
        unsafe {
            let d: &IDirect3DDevice9Ex = IDirect3DDevice9Ex::from_raw_borrowed(
                &*(&self.device as *const usize as *const *mut c_void),
            )
            .ok_or_else(invalid)?;
            let i: &Device9_Impl = d.cast_object_ref::<Device9>()?;
            Ok(&*(i as *const Device9_Impl))
        }
    }

    fn present(
        &self,
        src: *const RECT,
        dst: *const RECT,
        hwnd: HWND,
        _region: *const RGNDATA,
        flags: u32,
    ) -> Result<()> {
        let dev = self.dev()?;
        if dev.removed() {
            return Err(removed_hr(dev.ex).into());
        }
        // d3d9-tables-n.md NL-4, before every other check
        if let Some(hr) = present_refusal(dev.ex, dev.fs.state(), || dev.fs.minimized_unwatched()) {
            return Err(hr.into());
        }
        let (interval, own_hwnd, bb, discard) = {
            let st = self.st.lock().map_err(|_| invalid())?;
            (
                st.params.PresentationInterval,
                st.hwnd,
                st.bbs.first().cloned().ok_or_else(invalid)?,
                st.params.SwapEffect.0 == 1 && super::msaa_discard(), // D3DSWAPEFFECT_DISCARD
            )
        };
        // what Present does with a multisampled back buffer's samples after its resolve
        if bb.samples > 1 {
            dev.core.lock().map_err(|_| invalid())?.present_discard = discard;
        }
        let sync = match interval {
            0x8000_0000 => 0,
            0 | 1 => 1,
            2 => 2,
            4 => 3,
            8 => 4,
            _ => 1,
        };
        // performance mode interp's limiter
        let fgp = vblank::fg_pace();
        let sync = match &fgp {
            Some(f) => dev.pacer.lock().map_or(sync, |mut p| {
                p.set_clock(display_clock());
                p.fg_enter(f, now_ns(), sync).min(4)
            }),
            None => sync,
        };
        // pace on the virtual display's vblanks (like DXGI)
        loop {
            let now = now_ns();
            let pace = match dev.pacer.lock() {
                Ok(mut p) => {
                    p.set_clock(display_clock());
                    p.present(now, sync, true)
                }
                Err(_) => break,
            };
            match pace {
                Pace::Queued { vblank, .. } => {
                    if fgp.is_some()
                        && let Ok(mut p) = dev.pacer.lock()
                    {
                        p.fg_queued(vblank, sync);
                    }
                    break;
                }
                // D3DPRESENT_DONOTWAIT: no room in the frame queue yet, nothing presented
                Pace::WaitUntil(_) if flags & D3DPRESENT_DONOTWAIT != 0 => {
                    return Err(D3DERR_WASSTILLDRAWING_HR.into());
                }
                Pace::WaitUntil(t) => pace_sleep(t),
            }
        }
        let target = if hwnd.0.is_null() { own_hwnd } else { hwnd };
        // SAFETY: the app's optional source RECT (D3D9 honours it for COPY swap chains;
        // with FLIP/DISCARD it must be NULL, so presenting it there too changes nothing valid).
        let src = (!src.is_null())
            .then(|| unsafe { *src })
            .map(|r| [r.left, r.top, r.right, r.bottom]);
        // without a dest rect the back buffer (or its source rect) is stretched over the
        // window's client; dest rects are not placed yet (phase 2): those Presents stay 1:1
        let stretch = dst.is_null();
        // GR1: the implicit swap chain's ramp while fullscreen (sent only when it changes)
        let gamma = crate::gamma::enabled().then(|| {
            dev.gamma
                .lock()
                .ok()
                .filter(|_| self.public.is_some())
                .and_then(|g| {
                    let full = dev.fs.window().is_some() || g.ddraw_exclusive;
                    crate::gamma::applied(g.ramp.as_deref(), full).copied()
                })
        });
        // LQ1: D3D9Ex's SetMaximumFrameLatency bounds the GPU frames too, as on Windows
        let latency = vblank::lq1()
            .then(|| vblank::d3d9ex_gpu_frames(dev.max_latency.load(Ordering::Relaxed)));
        dev.with(|c, r| {
            if let Some(n) = latency {
                r.set_frames_in_flight(n);
            }
            if let Some(g) = &gamma {
                r.set_gamma(target.0 as u64, g.as_ref());
            }
            c.present(r, &bb, target.0 as u64, sync, src, stretch);
            crate::com::vsync::note(r);
        })?;
        // The just-in-time sleep once the frame is recorded
        if let Some(f) = &fgp {
            crate::com::fg_sleep(&dev.pacer, f);
        }
        log_counts_due();
        if dev.frames.fetch_add(1, Ordering::Relaxed) + 1 == 300 {
            dump_counts(300);
            if c::tracing() {
                let st = dev.core.lock().map(|c| c.stats).unwrap_or_default();
                log_line(&format!("d3d9: device stats after 300 presents: {st:?}"));
                if let Ok(c) = dev.core.lock() {
                    use vmmate_d3d9::rs::d3drs as r;
                    let rs = |i: usize| c.rs[i];
                    let rt0 = c.rts[0].as_ref().map(|(i, s)| (i.id, *s, i.kind));
                    log_line(&format!(
                        "d3d9: back buffer texture {} {}x{}, render target 0 (texture, sub, kind) {rt0:?}",
                        bb.id, bb.width, bb.height
                    ));
                    log_line(&format!(
                        "d3d9: state: viewport {:?} scissor {:?} cull {} z {} zwrite {} alphatest {} func {} ref {} blend {} {}/{} colorwrite {:#x} scissortest {} fog {} lighting {} stencil {} rts {} ds {}",
                        c.viewport,
                        c.scissor,
                        rs(r::CULLMODE),
                        rs(r::ZENABLE),
                        rs(r::ZWRITEENABLE),
                        rs(r::ALPHATESTENABLE),
                        rs(r::ALPHAFUNC),
                        rs(r::ALPHAREF),
                        rs(r::ALPHABLENDENABLE),
                        rs(r::SRCBLEND),
                        rs(r::DESTBLEND),
                        rs(r::COLORWRITEENABLE),
                        rs(r::SCISSORTESTENABLE),
                        rs(r::FOGENABLE),
                        rs(r::LIGHTING),
                        rs(r::STENCILENABLE),
                        c.rts.iter().filter(|x| x.is_some()).count(),
                        c.ds.is_some()
                    ));
                }
                log_back_buffer(dev, &bb);
            }
        }
        // d3d9-tables-n.md NL-5a (WIN; NEEDS-SOURCE, retained: the frame is shown): after a
        // Direct3D 9Ex Reset from fullscreen to windowed, until a Reset succeeds
        if dev.ex && dev.fs.mode_changed.load(Ordering::SeqCst) {
            return Err(S_PRESENT_MODE_CHANGED_HR.into());
        }
        Ok(())
    }
    fn get_front_buffer_data(&self, dst: Ref<IDirect3DSurface9>) -> Result<()> {
        let d = surface_of(dst.ok()?)?;
        let bb = self.front()?;
        let dev = self.dev()?;
        // a multisampled front buffer reads through its presented resolve
        let mut core = if bb.samples > 1 {
            Some(dev.core.lock().map_err(|_| invalid())?)
        } else {
            None
        };
        let mut r = dev
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        let front = match core.as_mut() {
            Some(c) => c.front_resolved(&mut r, &bb).ok_or_else(invalid)?,
            None => bb,
        };
        res(front.read_into(&mut r, 0, &d.0, d.1))
    }
    fn get_back_buffer(&self, i: u32, _ty: D3DBACKBUFFER_TYPE) -> Result<IDirect3DSurface9> {
        let st = self.st.lock().map_err(|_| invalid())?;
        st.surfaces
            .get(i as usize)
            .map(|o| o.to_interface())
            .ok_or_else(invalid)
    }
    fn get_raster_status(&self, out: *mut D3DRASTER_STATUS) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        let clock = display_clock();
        let now = now_ns();
        let next = clock.next_after(now);
        let period = (clock.period_fp() >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS).max(1);
        let into = period.saturating_sub(next.saturating_sub(now));
        let h = crate::com::sysmodes::current().height;
        let line = (into as u128 * u128::from(h + 45) / u128::from(period.max(1))) as u32;
        out.InVBlank = BOOL::from(line >= h);
        out.ScanLine = if line >= h { 0 } else { line };
        Ok(())
    }
    fn get_display_mode(&self, out: *mut D3DDISPLAYMODE) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = display_mode();
        Ok(())
    }
    fn get_display_mode_ex(
        &self,
        out: *mut D3DDISPLAYMODEEX,
        rot: *mut D3DDISPLAYROTATION,
    ) -> Result<()> {
        let m = display_mode();
        // SAFETY: app-provided out pointers.
        unsafe {
            if let Some(out) = out.as_mut() {
                if out.Size != std::mem::size_of::<D3DDISPLAYMODEEX>() as u32 {
                    return Err(invalid());
                }
                out.Width = m.Width;
                out.Height = m.Height;
                out.RefreshRate = m.RefreshRate;
                out.Format = m.Format;
                out.ScanLineOrdering = D3DSCANLINEORDERING(1); // progressive
            }
            if let Some(r) = rot.as_mut() {
                *r = D3DDISPLAYROTATION(1); // D3DDISPLAYROTATION_IDENTITY
            }
        }
        Ok(())
    }
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        self.dev()?.me()
    }
    fn get_present_parameters(&self, out: *mut D3DPRESENT_PARAMETERS) -> Result<()> {
        // SAFETY: app-provided out pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(invalid)?;
        *out = self.st.lock().map_err(|_| invalid())?.params;
        Ok(())
    }
}

// ------------------------------------------------------------------ resources

/// Private data of a resource (SetPrivateData): not kept (phase 2), reported missing.
/// SetPrivateData's D3DSPD_IUNKNOWN: the data is an interface pointer, held counted.
const D3DSPD_IUNKNOWN: u32 = 1;
const D3DERR_NOTFOUND: i32 = 0x8876_0866_u32 as i32;
const D3DERR_MOREDATA: i32 = 0x8876_00a3_u32 as i32;

enum PrivEntry {
    Bytes(Vec<u8>),
    /// D3DSPD_IUNKNOWN: the pointer, with the reference the store holds.
    Unknown(IUnknown),
}

/// A resource's private data (IDirect3DResource9::Set/Get/FreePrivateData), per COM
/// object; held interfaces are released when the entry is replaced or freed, or with the
/// object.
#[derive(Default)]
pub(crate) struct PrivateStore(Mutex<Vec<(GUID, PrivEntry)>>, AtomicU32);

impl PrivateStore {
    fn set(&self, g: *const GUID, d: *const c_void, n: u32, flags: u32) -> Result<()> {
        // SAFETY: app-provided GUID pointer.
        let g = *unsafe { g.as_ref() }.ok_or_else(invalid)?;
        let e = if flags & D3DSPD_IUNKNOWN != 0 {
            if n as usize != size_of::<*mut c_void>() || d.is_null() {
                return Err(invalid());
            }
            let raw = d as *mut c_void;
            // SAFETY: the app passes a live interface pointer (non-null, checked above);
            // borrowed, then cloned (AddRef) into the store.
            let u = unsafe { IUnknown::from_raw_borrowed(&raw) }
                .ok_or_else(invalid)?
                .clone();
            PrivEntry::Unknown(u)
        } else {
            if d.is_null() && n != 0 {
                return Err(invalid());
            }
            let b = if n == 0 {
                Vec::new()
            } else {
                // SAFETY: the app's non-null buffer of `n` bytes (null with `n` != 0 refused
                // above), copied out before returning.
                unsafe { std::slice::from_raw_parts(d.cast::<u8>(), n as usize) }.to_vec()
            };
            PrivEntry::Bytes(b)
        };
        // a replaced held interface is released after the lock (its Release may call back)
        let old = {
            let mut v = self.0.lock().map_err(|_| invalid())?;
            let old = v
                .iter()
                .position(|(k, _)| *k == g)
                .map(|i| v.swap_remove(i));
            v.push((g, e));
            old
        };
        drop(old);
        Ok(())
    }

    fn get(&self, g: *const GUID, d: *mut c_void, n: *mut u32) -> Result<()> {
        // SAFETY: app-provided GUID pointer.
        let g = *unsafe { g.as_ref() }.ok_or_else(invalid)?;
        let v = self.0.lock().map_err(|_| invalid())?;
        let Some((_, e)) = v.iter().find(|(k, _)| *k == g) else {
            return Err(hr(D3DERR_NOTFOUND));
        };
        // SAFETY: app-provided size pointer (D3D9 requires it when the data exists).
        let n = unsafe { n.as_mut() }.ok_or_else(invalid)?;
        let size = match e {
            PrivEntry::Bytes(b) => b.len() as u32,
            PrivEntry::Unknown(_) => size_of::<*mut c_void>() as u32,
        };
        let room = *n;
        *n = size;
        if d.is_null() {
            return Ok(());
        }
        if room < size {
            return Err(hr(D3DERR_MOREDATA));
        }
        match e {
            // SAFETY: the app's buffer holds `room` >= `size` bytes.
            PrivEntry::Bytes(b) => unsafe {
                std::ptr::copy_nonoverlapping(b.as_ptr(), d.cast::<u8>(), b.len())
            },
            PrivEntry::Unknown(u) => {
                // the caller gets its own reference
                let p = u.clone().into_raw();
                // SAFETY: room for one pointer.
                unsafe { d.cast::<*mut c_void>().write_unaligned(p) };
            }
        }
        Ok(())
    }

    fn free(&self, g: *const GUID) -> Result<()> {
        // SAFETY: app-provided GUID pointer.
        let g = *unsafe { g.as_ref() }.ok_or_else(invalid)?;
        let removed = {
            let mut v = self.0.lock().map_err(|_| invalid())?;
            let i = v.iter().position(|(k, _)| *k == g);
            i.map(|i| v.remove(i))
        };
        // a held interface is released outside the lock
        match removed {
            Some(_) => Ok(()),
            None => Err(hr(D3DERR_NOTFOUND)),
        }
    }
}

macro_rules! resource_common {
    ($t:ty, $rtype:expr) => {
        impl $t {
            fn get_device(&self) -> Result<IDirect3DDevice9> {
                Ok(self.device.clone())
            }
            fn set_private_data(
                &self,
                g: *const GUID,
                d: *const c_void,
                n: u32,
                f: u32,
            ) -> Result<()> {
                self.private.set(g, d, n, f)
            }
            fn get_private_data(&self, g: *const GUID, d: *mut c_void, n: *mut u32) -> Result<()> {
                self.private.get(g, d, n)
            }
            fn free_private_data(&self, g: *const GUID) -> Result<()> {
                self.private.free(g)
            }
            /// D3DPOOL_MANAGED resources keep a priority (d3d9-tables-o.md OP-1), and on a
            /// Direct3D 9Ex device D3DPOOL_DEFAULT ones (OP-1b); the others answer 0.
            fn set_priority(&self, p: u32) -> u32 {
                if keeps_priority(self.pool_of(), on_ex_device(&self.device)) {
                    self.private.1.swap(p, Ordering::AcqRel)
                } else {
                    0
                }
            }
            fn get_priority(&self) -> u32 {
                if keeps_priority(self.pool_of(), on_ex_device(&self.device)) {
                    self.private.1.load(Ordering::Acquire)
                } else {
                    0
                }
            }
            fn pre_load(&self) {}
            fn get_type(&self) -> D3DRESOURCETYPE {
                D3DRESOURCETYPE($rtype)
            }
        }
    };
}

/// The resource's device was created through IDirect3D9Ex (d3d9-tables-o.md OP-1b).
fn on_ex_device(dev: &IDirect3DDevice9) -> bool {
    dev.cast_object_ref::<Device9>().is_ok_and(|d| d.ex)
}

fn surface_desc(img: &Image, level: u32) -> D3DSURFACE_DESC {
    let (w, h, _) = img.level_size(level);
    D3DSURFACE_DESC {
        Format: D3DFORMAT(img.d3dfmt),
        Type: D3DRESOURCETYPE(1),
        Usage: img.usage,
        Pool: D3DPOOL(img.pool as i32),
        MultiSampleType: D3DMULTISAMPLE_TYPE(img.ms.0 as i32),
        MultiSampleQuality: img.ms.1,
        Width: w,
        Height: h,
    }
}

fn do_lock(
    dev: &IDirect3DDevice9,
    img: &Image,
    sub: u32,
    out: *mut D3DLOCKED_RECT,
    rect: *const RECT,
    flags: u32,
) -> Result<()> {
    // SAFETY: app-provided out pointer and optional rect.
    let (out, rect) = unsafe { (out.as_mut().ok_or_else(invalid)?, rect.as_ref()) };
    // no lock while the texture's DC is out, but on another level or face after an
    // UnlockRect there (d3d9-tables-o.md OL-4)
    if dc_blocks_lock(img, sub) {
        return Err(invalid());
    }
    let d = dev.cast_object_ref::<Device9>()?;
    let mut r = d
        .gpu
        .lock_counted(crate::bstats::Lock::D9)
        .map_err(|_| invalid())?;
    let b = rect.map(|r| [r.left, r.top, 0, r.right, r.bottom, 1]);
    let (p, pitch, _) = res(img.app_lock(Some(&mut r), sub, b, flags))?;
    // d3d9-tables-o.md OL-5b
    img.lock_dirty(sub, flags, locked_region(img, sub, b));
    out.pBits = p.cast();
    out.Pitch = pitch as i32;
    Ok(())
}

/// `via_cube`: the call is IDirect3DCubeTexture9::UnlockRect (d3d9-tables-o.md OL-1).
fn do_unlock(dev: &IDirect3DDevice9, img: &Image, sub: u32, via_cube: bool) -> Result<()> {
    if let Some(r) = dc_unlock(img, sub, via_cube) {
        return res(r);
    }
    let d = dev.cast_object_ref::<Device9>()?;
    let pal = d.palette();
    let mut r = d
        .gpu
        .lock_counted(crate::bstats::Lock::D9)
        .map_err(|_| invalid())?;
    res(img.unlock_via(&mut r, sub, pal.as_ref(), via_cube))
}

/// UpdateTexture's copies once its arguments passed: each face's dirty region of the source
/// `s` (d3d9-tables-o.md OL-5b), from its level `skip`, into `d`, whose copied levels are then
/// handed over (OM-5); a successful copy leaves the source clean.
pub(crate) fn update_texture_images(
    r: &mut Recorder,
    s: &Image,
    d: &Image,
    skip: u32,
    pal: Option<&fmt::Palette>,
) -> c::Hr<()> {
    let mut copied = Vec::new();
    for face in 0..d.faces {
        // the source's dirty region and nothing else, box by box (d3d9-tables-o.md OL-5b)
        for dirty in s.dirty_boxes(face) {
            for level in 0..d.levels.min(s.levels - skip) {
                let ss = face * s.levels + level + skip;
                let ds = face * d.levels + level;
                let size = s.level_size(level + skip);
                if size != d.level_size(level) {
                    continue;
                }
                let b = s.region_at(level + skip, dirty);
                let whole = b == [0, 0, 0, size.0, size.1, size.2];
                let copy = if whole && d.dc_out() {
                    Err(c::D3DERR_INVALIDCALL)
                } else if whole {
                    d.copy_from_cpu(r, s, ss, ds, pal, false).map(|()| {
                        if !copied.contains(&ds) {
                            copied.push(ds);
                        }
                    })
                } else if s.kind == ImageKind::Volume {
                    copy_box(r, s, ss, d, ds, b, pal)
                } else {
                    let rect = RECT {
                        left: b[0] as i32,
                        top: b[1] as i32,
                        right: b[3] as i32,
                        bottom: b[4] as i32,
                    };
                    let at = POINT {
                        x: b[0] as i32,
                        y: b[1] as i32,
                    };
                    copy_rect(r, s, ss, Some(&rect), d, ds, Some(&at), pal)
                };
                if let Err(e) = copy {
                    d.release_subs(copied);
                    return Err(e);
                }
            }
        }
    }
    // d3d9-tables-o.md OM-5
    d.release_subs(copied);
    // a successful UpdateTexture leaves the source clean (d3d9-tables-o.md OL-5b)
    s.clean();
    Ok(())
}

/// What a surface reports as its container.
pub(crate) enum Container {
    /// Standalone (render target, depth stencil, offscreen plain): the device.
    None,
    /// A texture level or cube face: the owning texture's interface pointer, not counted
    /// (the texture owns its level surfaces, which forward AddRef/Release to it as D3D9's
    /// do: a level surface lives as long as its texture).
    Texture(usize),
    /// A swap chain back buffer: the swap chain's interface pointer (not counted: the
    /// swap chain owns the surface), cleared when the swap chain drops it; then the device.
    SwapChain(AtomicUsize),
}

/// A resource's device: counted, or not for objects the device itself owns (implicit
/// back buffers, the automatic depth stencil), which would otherwise keep it alive.
pub(crate) struct DevRef {
    dev: std::mem::ManuallyDrop<IDirect3DDevice9>,
    counted: bool,
}

impl DevRef {
    pub(crate) fn counted(dev: IDirect3DDevice9) -> Self {
        DevRef {
            dev: std::mem::ManuallyDrop::new(dev),
            counted: true,
        }
    }
    pub(crate) fn weak(dev: &IDirect3DDevice9) -> Self {
        DevRef {
            // SAFETY: a copy of the interface pointer without a reference; never released.
            dev: std::mem::ManuallyDrop::new(unsafe { std::mem::transmute_copy(dev) }),
            counted: false,
        }
    }
}

impl std::ops::Deref for DevRef {
    type Target = IDirect3DDevice9;
    fn deref(&self) -> &IDirect3DDevice9 {
        &self.dev
    }
}

impl Drop for DevRef {
    fn drop(&mut self) {
        if self.counted {
            // SAFETY: the counted reference this DevRef owns, dropped once.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.dev) };
        }
    }
}

impl Drop for Surface9 {
    fn drop(&mut self) {
        // standalone surfaces and back buffers own their image (a level's texture
        // destroys the DC); the image never outlives its owner, so its lock entry can stay
        if !matches!(self.container, Container::Texture(_)) {
            drop_dc(&self.img);
        }
    }
}

#[implement(IDirect3DSurface9)]
pub struct Surface9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    img: Arc<Image>,
    sub: u32,
    container: Container,
    device: DevRef,
    /// Implicit surfaces (back buffers, the automatic depth stencil) live as long as
    /// their owner; the count apps see starts at 0, holds a device reference while
    /// non-zero and never frees the surface (D3D9; over-releasing one is harmless).
    public: Option<AtomicU32>,
    /// A standalone D3DPOOL_DEFAULT surface (counted for Reset).
    _pool: Option<PoolRef>,
}

/// AddRef of an implicit object's app-visible count: the first reference takes one on
/// the device.
///
/// # Safety
/// `dev` is the live device's interface pointer.
unsafe fn public_add_ref(p: &AtomicU32, dev: *mut c_void) -> u32 {
    let n = p.fetch_add(1, Ordering::AcqRel) + 1;
    if n == 1 {
        // SAFETY: per the contract.
        if let Some(d) = unsafe { IUnknown::from_raw_borrowed(&dev) } {
            std::mem::forget(d.clone());
        }
    }
    n
}

/// Release of an implicit object's app-visible count (never below 0): the last
/// reference gives the device's back. Call it last: it may free the device and with it
/// the object.
///
/// # Safety
/// `dev` is the live device's interface pointer.
unsafe fn public_release(p: &AtomicU32, dev: *mut c_void) -> u32 {
    let mut cur = p.load(Ordering::Acquire);
    let n = loop {
        if cur == 0 {
            return 0;
        }
        match p.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break cur - 1,
            Err(now) => cur = now,
        }
    };
    if n == 0 {
        // SAFETY: the device reference taken when the count left 0.
        drop(unsafe { IUnknown::from_raw(dev) });
    }
    n
}

static ORIG_SURFACE_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_SURFACE_RELEASE: AtomicUsize = AtomicUsize::new(0);
type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;

type QiFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

static ORIG_D3D_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEVICE_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_SC_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_SURFACE_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_VOLUME_QI: AtomicUsize = AtomicUsize::new(0);
/// The same for the objects' IUnknown identity, a vtable of its own.
static ORIG_D3D_UNK_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEVICE_UNK_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_SC_UNK_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_SURFACE_UNK_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_VOLUME_UNK_QI: AtomicUsize = AtomicUsize::new(0);

const SC_QI_IIDS: [GUID; 2] = [IDirect3DSwapChain9::IID, IDirect3DSwapChain9Ex::IID];
const SURFACE_QI_IIDS: [GUID; 2] = [IDirect3DSurface9::IID, IDirect3DResource9::IID];
const VOLUME_QI_IIDS: [GUID; 1] = [IDirect3DVolume9::IID];

/// Moves a successful QueryInterface's reference from the object's own count to the
/// patched AddRef/Release count when `iid` names an interface in the patched vtable.
unsafe fn qi_move_ref(
    hr: HRESULT,
    iid: *const GUID,
    out: *mut *mut c_void,
    iids: &[GUID],
    patched_release: RefFn,
    orig_release: &AtomicUsize,
) -> HRESULT {
    if hr.is_err() {
        return hr;
    }
    // SAFETY: `orig` succeeded, so `iid` is readable; null is ignored.
    if !unsafe { iid.as_ref() }.is_some_and(|g| iids.contains(g)) {
        return hr;
    }
    // SAFETY: `orig` succeeded for a patched-vtable IID, so `out` holds a live COM
    // interface pointer into that vtable (never `DYNAMIC_CAST_IID`'s fat pointer).
    let Some(p) = (unsafe { out.as_ref() }).copied() else {
        return hr;
    };
    // SAFETY: `p` is the returned interface pointer (null is ignored).
    let Some(u) = (unsafe { IUnknown::from_raw_borrowed(&p) }) else {
        return hr;
    };
    let vt = u.vtable();
    if std::ptr::fn_addr_eq(vt.Release, patched_release) {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the returned pointer's AddRef/Release are patched; take the patched
        // reference first, then drop the object's own reference that `orig` took.
        unsafe {
            (vt.AddRef)(p);
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(orig_release))(p);
        }
    }
    hr
}

unsafe fn qi_patched(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig: &AtomicUsize,
    iids: &[GUID],
    patched_release: RefFn,
    orig_release: &AtomicUsize,
) -> HRESULT {
    // SAFETY: the saved original slot (set before the hook was installed).
    let orig = unsafe { std::mem::transmute::<usize, QiFn>(crate::com::saved_slot(orig)) };
    // SAFETY: the original QueryInterface.
    let hr = unsafe { orig(this, iid, out) };
    // SAFETY: `hr` is the result of the original QueryInterface above.
    unsafe { qi_move_ref(hr, iid, out, iids, patched_release, orig_release) }
}

/// QueryInterface of objects that implement the Ex interface whatever they were made
/// through: an object of a plain Direct3DCreate9 (its device, its swap chains) answers
/// E_NOINTERFACE for the Ex interface, as Windows' does (d3d9-tables-n.md NQ-1).
/// `ex(this)` is asked only for the Ex IID (other IIDs, including windows-rs' own
/// object queries, go straight to the original).
///
/// # Safety
/// `this` is one of our objects' interface pointers; `orig` its saved QueryInterface.
unsafe fn qi_not_ex(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    ex_iid: GUID,
    orig: &AtomicUsize,
    ex: impl FnOnce(*mut c_void) -> Option<bool>,
) -> HRESULT {
    // SAFETY: the saved original slot (set before the hook was installed).
    let orig = unsafe { std::mem::transmute::<usize, QiFn>(crate::com::saved_slot(orig)) };
    // SAFETY: an app-provided IID pointer (null is the original's to answer).
    if unsafe { iid.as_ref() }.is_some_and(|g| *g == ex_iid) && ex(this) == Some(false) {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: app-provided out pointer.
        unsafe { *out = std::ptr::null_mut() };
        return E_NOINTERFACE;
    }
    // SAFETY: the original QueryInterface.
    unsafe { orig(this, iid, out) }
}

/// Whether the object behind `t` (any of its interface pointers) is a D3D9Ex one.
fn d3d_is_ex(t: *mut c_void) -> Option<bool> {
    // SAFETY: `t` is a live interface pointer of one of our Direct3D9 objects.
    unsafe { IUnknown::from_raw_borrowed(&t) }
        .and_then(|u| u.cast_object_ref::<Direct3D9>().ok())
        .map(|o| o.ex)
}
fn device_is_ex(t: *mut c_void) -> Option<bool> {
    // SAFETY: as above, a device.
    unsafe { IUnknown::from_raw_borrowed(&t) }
        .and_then(|u| u.cast_object_ref::<Device9>().ok())
        .map(|d| d.ex)
}
fn sc_is_ex(t: *mut c_void) -> Option<bool> {
    // SAFETY: as above, a swap chain.
    unsafe { IUnknown::from_raw_borrowed(&t) }
        .and_then(|u| u.cast_object_ref::<SwapChain9>().ok())
        .and_then(|s| s.dev().ok().map(|d| d.ex))
}

macro_rules! qi_hook {
    ($name:ident, $iid:expr, $orig:ident, $ex:ident) => {
        unsafe extern "system" fn $name(
            this: *mut c_void,
            iid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: called through the vtable this hook was installed in.
            unsafe { qi_not_ex(this, iid, out, $iid, &$orig, $ex) }
        }
    };
}
qi_hook!(d3d_qi, IDirect3D9Ex::IID, ORIG_D3D_QI, d3d_is_ex);
qi_hook!(d3d_unk_qi, IDirect3D9Ex::IID, ORIG_D3D_UNK_QI, d3d_is_ex);
qi_hook!(
    device_qi,
    IDirect3DDevice9Ex::IID,
    ORIG_DEVICE_QI,
    device_is_ex
);
qi_hook!(
    device_unk_qi,
    IDirect3DDevice9Ex::IID,
    ORIG_DEVICE_UNK_QI,
    device_is_ex
);
unsafe extern "system" fn sc_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the swap chain vtable this hook was installed in.
    let hr = unsafe {
        qi_not_ex(
            this,
            iid,
            out,
            IDirect3DSwapChain9Ex::IID,
            &ORIG_SC_QI,
            sc_is_ex,
        )
    };
    // SAFETY: `hr` is the result of the swap chain's QueryInterface above.
    unsafe { qi_move_ref(hr, iid, out, &SC_QI_IIDS, sc_release, &ORIG_SC_RELEASE) }
}
unsafe extern "system" fn sc_unk_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the swap chain's identity vtable this hook was installed in.
    let hr = unsafe {
        qi_not_ex(
            this,
            iid,
            out,
            IDirect3DSwapChain9Ex::IID,
            &ORIG_SC_UNK_QI,
            sc_is_ex,
        )
    };
    // SAFETY: `hr` is the result of the swap chain's QueryInterface above.
    unsafe { qi_move_ref(hr, iid, out, &SC_QI_IIDS, sc_release, &ORIG_SC_RELEASE) }
}

macro_rules! qi_move_hook {
    ($name:ident, $orig:ident, $iids:ident, $rel:ident, $orig_rel:ident) => {
        unsafe extern "system" fn $name(
            this: *mut c_void,
            iid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: called through the vtable this hook was installed in.
            unsafe { qi_patched(this, iid, out, &$orig, &$iids, $rel, &$orig_rel) }
        }
    };
}
qi_move_hook!(
    surface_qi,
    ORIG_SURFACE_QI,
    SURFACE_QI_IIDS,
    surface_release,
    ORIG_SURFACE_RELEASE
);
qi_move_hook!(
    surface_unk_qi,
    ORIG_SURFACE_UNK_QI,
    SURFACE_QI_IIDS,
    surface_release,
    ORIG_SURFACE_RELEASE
);
qi_move_hook!(
    volume_qi,
    ORIG_VOLUME_QI,
    VOLUME_QI_IIDS,
    volume_release,
    ORIG_VOLUME_RELEASE
);
qi_move_hook!(
    volume_unk_qi,
    ORIG_VOLUME_UNK_QI,
    VOLUME_QI_IIDS,
    volume_release,
    ORIG_VOLUME_RELEASE
);

/// Hooks QueryInterface of an object's IUnknown identity (a separate vtable).
fn patch_unk_qi(obj: &impl Interface, hook: usize, orig: &'static AtomicUsize) {
    if let Ok(u) = obj.cast::<IUnknown>() {
        crate::com::patch_slots(
            u.as_raw(),
            &[(
                std::mem::offset_of!(windows_core::IUnknown_Vtbl, QueryInterface),
                hook,
                orig,
            )],
        );
    }
}

/// Installs the QueryInterface hook of a Direct3D9 object (once per vtable).
fn patch_d3d_qi(d: &IDirect3D9Ex) {
    patch_unk_qi(d, d3d_unk_qi as *const () as usize, &ORIG_D3D_UNK_QI);
    crate::com::patch_slots(
        d.as_raw(),
        &[(
            std::mem::offset_of!(IDirect3D9Ex_Vtbl, base__.base__.QueryInterface),
            d3d_qi as *const () as usize,
            &ORIG_D3D_QI,
        )],
    );
}

/// The implicit surface behind an app-visible surface pointer, if it is one.
///
/// # Safety
/// `this` is a live IDirect3DSurface9 of ours.
unsafe fn implicit_of<'a>(this: *mut c_void) -> Option<&'a Surface9_Impl> {
    // SAFETY: per the contract; the borrow does not outlive the call's object.
    let i = unsafe { IDirect3DSurface9::from_raw_borrowed(&this) }?;
    let s = i.cast_object_ref::<Surface9>().ok()?;
    s.public.as_ref()?;
    // SAFETY: the implementation lives as long as the interface it was reached from.
    Some(unsafe { &*(s as *const Surface9_Impl) })
}

/// AddRef or Release (`release`) through another object's IUnknown vtable: a level
/// surface or volume forwards its count to the texture that owns it.
///
/// # Safety
/// `owner` is a live COM interface pointer.
unsafe fn forward_ref(owner: usize, release: bool) -> u32 {
    let p = owner as *mut c_void;
    // SAFETY: per the contract.
    unsafe {
        match IUnknown::from_raw_borrowed(&p).map(|u| u.vtable()) {
            Some(vt) if release => (vt.Release)(p),
            Some(vt) => (vt.AddRef)(p),
            None => 0,
        }
    }
}

/// The owning texture of a level surface behind an app-visible pointer, if it is one.
///
/// # Safety
/// `this` is a live IDirect3DSurface9 of ours.
unsafe fn level_owner(this: *mut c_void) -> Option<usize> {
    // SAFETY: per the contract.
    let i = unsafe { IDirect3DSurface9::from_raw_borrowed(&this) }?;
    match i.cast_object_ref::<Surface9>().ok()?.container {
        Container::Texture(t) => Some(t),
        _ => None,
    }
}

unsafe extern "system" fn surface_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: called through our surface vtable; the owner outlives the surface.
    if let Some(t) = unsafe { level_owner(this) } {
        // SAFETY: `t` is the owning texture's live interface pointer.
        return unsafe { forward_ref(t, false) };
    }
    // SAFETY: called through our surface vtable.
    match unsafe { implicit_of(this) } {
        Some(s) => match s.public.as_ref() {
            // SAFETY: the surface's device outlives its implicit surfaces.
            Some(p) => unsafe { public_add_ref(p, s.device.as_raw()) },
            None => 0,
        },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_SURFACE_ADDREF))(this)
        },
    }
}

unsafe extern "system" fn surface_release(this: *mut c_void) -> u32 {
    // SAFETY: called through our surface vtable; the texture's Release may free the
    // surface with it, so nothing of it is touched afterwards.
    if let Some(t) = unsafe { level_owner(this) } {
        // SAFETY: `t` is the owning texture's live interface pointer; `this` is not used after.
        return unsafe { forward_ref(t, true) };
    }
    // SAFETY: called through our surface vtable.
    match unsafe { implicit_of(this) } {
        Some(s) => match s.public.as_ref() {
            // SAFETY: as above.
            Some(p) => unsafe { public_release(p, s.device.as_raw()) },
            None => 0,
        },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_SURFACE_RELEASE))(this)
        },
    }
}

impl Surface9 {
    /// A texture level or cube face surface, owned by the texture (`owner`, its interface
    /// pointer): created once per subresource, its AddRef/Release are the texture's.
    fn level(img: Arc<Image>, sub: u32, owner: usize, dev: &IDirect3DDevice9) -> SurfObj {
        let o = ComObject::new(Surface9 {
            private: PrivateStore::default(),
            img,
            sub,
            container: Container::Texture(owner),
            device: DevRef::weak(dev),
            public: None,
            _pool: None,
        });
        patch_surface_slots(&o);
        o
    }

    /// An implicit surface (see `public`), held by its owner.
    fn implicit(img: Arc<Image>, container: Container, dev: &IDirect3DDevice9) -> SurfObj {
        let o = ComObject::new(Surface9 {
            private: PrivateStore::default(),
            img,
            sub: 0,
            container,
            device: DevRef::weak(dev),
            public: Some(AtomicU32::new(0)),
            _pool: None,
        });
        patch_surface_slots(&o);
        o
    }
}

/// Routes the surface vtable's AddRef/Release through `surface_add_ref` /
/// `surface_release` (once; implicit and level surfaces need them).
fn patch_surface_slots(o: &SurfObj) {
    let i = o.as_interface::<IDirect3DSurface9>();
    crate::com::retval_guards::install_Surface9(&*i);
    patch_unk_qi(
        &*i,
        surface_unk_qi as *const () as usize,
        &ORIG_SURFACE_UNK_QI,
    );
    crate::com::patch_slots(
        i.as_raw(),
        &[
            (
                std::mem::offset_of!(IDirect3DSurface9_Vtbl, base__.base__.QueryInterface),
                surface_qi as *const () as usize,
                &ORIG_SURFACE_QI,
            ),
            (
                std::mem::offset_of!(IDirect3DSurface9_Vtbl, base__.base__.AddRef),
                surface_add_ref as *const () as usize,
                &ORIG_SURFACE_ADDREF,
            ),
            (
                std::mem::offset_of!(IDirect3DSurface9_Vtbl, base__.base__.Release),
                surface_release as *const () as usize,
                &ORIG_SURFACE_RELEASE,
            ),
        ],
    );
}
impl Surface9_Impl {
    /// A level surface keeps no priority, whatever its pool (d3d9-tables-o.md OP-1a); a
    /// standalone surface or back buffer answers by its pool (OP-1b on Direct3D 9Ex; never
    /// managed, OC-2).
    fn pool_of(&self) -> u32 {
        match self.container {
            Container::Texture(_) => u32::MAX,
            _ => self.img.pool,
        }
    }
}
resource_common!(Surface9_Impl, 1);

impl Surface9_Impl {
    fn get_container(&self, riid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        let c: IUnknown = match &self.container {
            Container::Texture(t) => {
                let raw = *t as *mut c_void;
                // SAFETY: the owning texture outlives its level surfaces.
                unsafe { IUnknown::from_raw_borrowed(&raw) }
                    .ok_or_else(invalid)?
                    .clone()
            }
            Container::SwapChain(p) => {
                let raw = p.load(Ordering::Acquire) as *mut c_void;
                // SAFETY: a non-zero pointer names the live swap chain that owns this surface.
                match unsafe { IDirect3DSwapChain9::from_raw_borrowed(&raw) } {
                    Some(sc) => {
                        // SAFETY: app pointers; the swap chain answers its own interfaces
                        // with a counted (app-visible) reference.
                        unsafe {
                            if out.is_null() || riid.is_null() {
                                return Err(invalid());
                            }
                            let iid = *riid;
                            *out = std::ptr::null_mut();
                            // the Ex interface only of a D3D9Ex device's swap chain
                            let ex_ok =
                                iid == IDirect3DSwapChain9Ex::IID && sc_is_ex(raw) != Some(false);
                            if iid == IDirect3DSwapChain9::IID || ex_ok || iid == IUnknown::IID {
                                *out = sc.clone().into_raw();
                                return Ok(());
                            }
                            return Err(E_NOINTERFACE.into());
                        }
                    }
                    None => self.device.cast()?,
                }
            }
            Container::None => self.device.cast()?,
        };
        // SAFETY: COM QueryInterface with app pointers.
        unsafe { c.query(riid, out).ok() }
    }
    fn get_desc(&self, out: *mut D3DSURFACE_DESC) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? =
            surface_desc(&self.img, self.img.level_of(self.sub));
        Ok(())
    }
    fn lock_rect(&self, out: *mut D3DLOCKED_RECT, rect: *const RECT, flags: u32) -> Result<()> {
        do_lock(&self.device, &self.img, self.sub, out, rect, flags)
    }
    fn unlock_rect(&self) -> Result<()> {
        do_unlock(&self.device, &self.img, self.sub, false)
    }
    /// A GDI DC over the surface's memory (D3DKMTCreateDCFromMemory, as D3D9 runtimes
    /// do): the surface stays locked until ReleaseDC, which uploads what GDI drew. One DC
    /// per texture at a time; not while the surface is locked.
    fn get_dc(&self, hdc: *mut HDC) -> Result<()> {
        use windows::Wdk::Graphics::Direct3D::{
            D3DKMT_CREATEDCFROMMEMORY, D3DKMTCreateDCFromMemory,
        };
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC};
        // SAFETY: app-provided out pointer.
        let out = unsafe { hdc.as_mut() }.ok_or_else(invalid)?;
        let img = &self.img;
        if dc_refused(img) {
            return Err(invalid());
        }
        // lock order as ReleaseDC's: the device's recorder, then the DC slot
        let d = self.device.cast_object_ref::<Device9>()?;
        let mut r = d
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        let mut dc = img.dc.lock().map_err(|_| invalid())?;
        if dc.is_some() {
            return Err(invalid());
        }
        let (p, pitch, _) = res(img.lock(Some(&mut r), self.sub, None, 0))?;
        let (w, h, _) = img.level_size(img.level_of(self.sub));
        // SAFETY: a memory DC for D3DKMTCreateDCFromMemory's device DC, deleted after.
        let dev_dc = unsafe { CreateCompatibleDC(None) };
        let mut desc = D3DKMT_CREATEDCFROMMEMORY {
            pMemory: p.cast(),
            Format: windows::Wdk::Graphics::Direct3D::D3DDDIFORMAT(img.d3dfmt),
            Width: w,
            Height: h,
            Pitch: pitch,
            hDeviceDc: dev_dc,
            ..Default::default()
        };
        // SAFETY: the locked copy (stable until ReleaseDC unlocks it) of `pitch`-byte rows.
        let status = unsafe { D3DKMTCreateDCFromMemory(&mut desc) };
        // SAFETY: the DC created above.
        unsafe {
            let _ = DeleteDC(dev_dc);
        }
        if status.is_err() || desc.hDc.is_invalid() {
            let _ = img.unlock(&mut r, self.sub, None);
            return Err(invalid());
        }
        *dc = Some((self.sub, desc.hDc.0 as usize, desc.hBitmap.0 as usize));
        // d3d9-tables-o.md OL-4: no UnlockRect on the context's surface yet
        img.dc_unlocked.store(false, Ordering::Relaxed);
        for f in &img.dc_freed {
            f.store(false, Ordering::Relaxed);
        }
        *out = desc.hDc;
        Ok(())
    }
    fn release_dc(&self, hdc: HDC) -> Result<()> {
        let img = &self.img;
        // the device first: once the DC is taken the unlock must happen
        let d = self.device.cast_object_ref::<Device9>()?;
        let pal = d.palette();
        let mut r = d
            .gpu
            .lock_counted(crate::bstats::Lock::D9)
            .map_err(|_| invalid())?;
        {
            let mut dc = img.dc.lock().map_err(|_| invalid())?;
            match *dc {
                Some((sub, h, _)) if sub == self.sub && h == hdc.0 as usize => {}
                _ => return Err(invalid()),
            }
            destroy_dc(&mut dc);
        }
        res(img.unlock(&mut r, self.sub, pal.as_ref()))
    }
}

/// Destroys a GetDC's DC and bitmap (ReleaseDC, or the image's owner going away with a
/// DC still out: its bitmap points into the CPU copy about to be freed).
fn destroy_dc(dc: &mut Option<(u32, usize, usize)>) {
    use windows::Wdk::Graphics::Direct3D::{D3DKMT_DESTROYDCFROMMEMORY, D3DKMTDestroyDCFromMemory};
    if let Some((_, h, b)) = dc.take() {
        let desc = D3DKMT_DESTROYDCFROMMEMORY {
            hDc: HDC(h as *mut c_void),
            hBitmap: HANDLE(b as *mut c_void),
        };
        // SAFETY: the DC and bitmap GetDC created, destroyed once (taken).
        let _ = unsafe { D3DKMTDestroyDCFromMemory(&desc) };
    }
}

/// `destroy_dc` for an image whose owner is dropped.
fn drop_dc(img: &Image) {
    if let Ok(mut dc) = img.dc.lock() {
        destroy_dc(&mut dc);
    }
}

macro_rules! base_texture {
    ($t:ty) => {
        impl $t {
            fn set_lod(&self, _l: u32) -> u32 {
                0
            }
            fn get_lod(&self) -> u32 {
                0
            }
            fn get_level_count(&self) -> u32 {
                self.img.app_levels()
            }
            fn set_auto_gen_filter_type(&self, f: D3DTEXTUREFILTERTYPE) -> Result<()> {
                // D3DTEXF_NONE is refused (always on volumes, which never autogenerate);
                // any other filter is kept and reported back
                if f.0 == 0 || self.img.kind == ImageKind::Volume {
                    return Err(invalid());
                }
                self.img.autogen_filter.store(f.0 as u32, Ordering::Relaxed);
                Ok(())
            }
            fn get_auto_gen_filter_type(&self) -> D3DTEXTUREFILTERTYPE {
                D3DTEXTUREFILTERTYPE(self.img.autogen_filter.load(Ordering::Relaxed) as i32)
            }
            fn generate_mip_sub_levels(&self) {
                // regenerated before the next draw that samples it
                self.img.touched(0);
            }
        }
    };
}

#[implement(IDirect3DTexture9)]
pub struct Texture9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    /// References the device's bindings and state blocks hold (`Bind`, `Held`): kept
    /// out of the count AddRef/Release report, as D3D9 binds without counting.
    binds: AtomicU32,
    /// The level (and face) surfaces handed out so far, per subresource (they live as
    /// long as the texture: see `Container::Texture`).
    subs: Mutex<Vec<Option<SurfObj>>>,
    img: Arc<Image>,
    device: IDirect3DDevice9,
    /// A D3DPOOL_DEFAULT resource (counted for Reset).
    _pool: Option<PoolRef>,
    /// Its interface pointer (see `TEXTURES`).
    raw: AtomicUsize,
}

impl Drop for Texture9 {
    fn drop(&mut self) {
        drop_dc(&self.img);
        unregister_texture(self.raw.load(Ordering::Relaxed));
    }
}
impl Texture9_Impl {
    fn pool_of(&self) -> u32 {
        self.img.pool
    }
}
resource_common!(Texture9_Impl, 3);
base_texture!(Texture9_Impl);

impl Texture9_Impl {
    fn get_level_desc(&self, level: u32, out: *mut D3DSURFACE_DESC) -> Result<()> {
        if level >= self.img.app_levels() {
            return Err(invalid());
        }
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = surface_desc(&self.img, level);
        Ok(())
    }
    fn get_surface_level(&self, level: u32) -> Result<IDirect3DSurface9> {
        if level >= self.img.app_levels() {
            return Err(invalid());
        }
        let me: IDirect3DTexture9 = self.to_interface();
        level_surface(
            &self.subs,
            &self.img,
            level,
            me.as_raw() as usize,
            &self.device,
        )
    }
    fn lock_rect(
        &self,
        level: u32,
        out: *mut D3DLOCKED_RECT,
        rect: *const RECT,
        flags: u32,
    ) -> Result<()> {
        do_lock(&self.device, &self.img, level, out, rect, flags)
    }
    fn unlock_rect(&self, level: u32) -> Result<()> {
        do_unlock(&self.device, &self.img, level, false)
    }
    fn add_dirty_rect(&self, r: *const RECT) -> Result<()> {
        dirty_rect(&self.img, 0, r)
    }
}

/// AddDirtyRect on `face`: a rectangle past level 0, empty, inverted or with a negative edge
/// fails (d3d9-tables-o.md OL-5); NULL or a valid rectangle joins the face's dirty region
/// (OL-5b).
fn dirty_rect(img: &Image, face: u32, r: *const RECT) -> Result<()> {
    // a face above 5 is refused, for NULL too (d3d9-tables-o.md OL-5)
    if face >= img.faces {
        return Err(invalid());
    }
    // SAFETY: the app's optional RECT.
    let b = match unsafe { r.as_ref() } {
        None => None,
        Some(r) if r.left < 0 || r.top < 0 => return Err(invalid()),
        Some(r) => Some([
            r.left as u32,
            r.top as u32,
            0,
            r.right as u32,
            r.bottom as u32,
            1,
        ]),
    };
    res(dirty_region(img, face, b))
}

/// `b` (left, top, front, right, bottom, back; None: the whole face) checked against level 0
/// (d3d9-tables-o.md OL-5, OL-5a) and added to `face`'s dirty region (OL-5b).
fn dirty_region(img: &Image, face: u32, b: Option<[u32; 6]>) -> c::Hr<()> {
    if let Some(b) = b {
        let size = [img.width, img.height, img.depth];
        let ok = (0..3).all(|i| b[i] < b[i + 3] && b[i + 3] <= size[i]);
        if !ok {
            return Err(c::D3DERR_INVALIDCALL);
        }
    }
    img.add_dirty(face, b);
    Ok(())
}

#[implement(IDirect3DCubeTexture9)]
pub struct CubeTexture9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    /// References the device's bindings and state blocks hold (`Bind`, `Held`): kept
    /// out of the count AddRef/Release report, as D3D9 binds without counting.
    binds: AtomicU32,
    /// The level (and face) surfaces handed out so far, per subresource (they live as
    /// long as the texture: see `Container::Texture`).
    subs: Mutex<Vec<Option<SurfObj>>>,
    img: Arc<Image>,
    device: IDirect3DDevice9,
    /// A D3DPOOL_DEFAULT resource (counted for Reset).
    _pool: Option<PoolRef>,
    /// Its interface pointer (see `TEXTURES`).
    raw: AtomicUsize,
}

impl Drop for CubeTexture9 {
    fn drop(&mut self) {
        drop_dc(&self.img);
        unregister_texture(self.raw.load(Ordering::Relaxed));
    }
}
impl CubeTexture9_Impl {
    fn pool_of(&self) -> u32 {
        self.img.pool
    }
}
resource_common!(CubeTexture9_Impl, 5);
base_texture!(CubeTexture9_Impl);

impl CubeTexture9_Impl {
    fn get_level_desc(&self, level: u32, out: *mut D3DSURFACE_DESC) -> Result<()> {
        if level >= self.img.app_levels() {
            return Err(invalid());
        }
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = surface_desc(&self.img, level);
        Ok(())
    }
    fn get_cube_map_surface(
        &self,
        face: D3DCUBEMAP_FACES,
        level: u32,
    ) -> Result<IDirect3DSurface9> {
        if level >= self.img.app_levels() || !(0..6).contains(&face.0) {
            return Err(invalid());
        }
        let me: IDirect3DCubeTexture9 = self.to_interface();
        let sub = face.0 as u32 * self.img.levels + level;
        level_surface(
            &self.subs,
            &self.img,
            sub,
            me.as_raw() as usize,
            &self.device,
        )
    }
    fn lock_rect(
        &self,
        face: D3DCUBEMAP_FACES,
        level: u32,
        out: *mut D3DLOCKED_RECT,
        rect: *const RECT,
        flags: u32,
    ) -> Result<()> {
        if level >= self.img.app_levels() || !(0..6).contains(&face.0) {
            return Err(invalid());
        }
        do_lock(
            &self.device,
            &self.img,
            face.0 as u32 * self.img.levels + level,
            out,
            rect,
            flags,
        )
    }
    fn unlock_rect(&self, face: D3DCUBEMAP_FACES, level: u32) -> Result<()> {
        do_unlock(
            &self.device,
            &self.img,
            face.0.max(0) as u32 * self.img.levels + level,
            true,
        )
    }
    fn add_dirty_rect(&self, f: D3DCUBEMAP_FACES, r: *const RECT) -> Result<()> {
        dirty_rect(&self.img, f.0 as u32, r)
    }
}

#[implement(IDirect3DVolumeTexture9)]
pub struct VolumeTexture9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    /// References the device's bindings and state blocks hold (`Bind`, `Held`): kept
    /// out of the count AddRef/Release report, as D3D9 binds without counting.
    binds: AtomicU32,
    /// The level volumes handed out so far (owned like `Texture9::subs`).
    vols: Mutex<Vec<Option<ComObject<Volume9>>>>,
    img: Arc<Image>,
    device: IDirect3DDevice9,
    /// A D3DPOOL_DEFAULT resource (counted for Reset).
    _pool: Option<PoolRef>,
    /// Its interface pointer (see `TEXTURES`).
    raw: AtomicUsize,
}

impl Drop for VolumeTexture9 {
    fn drop(&mut self) {
        unregister_texture(self.raw.load(Ordering::Relaxed));
    }
}
impl VolumeTexture9_Impl {
    fn pool_of(&self) -> u32 {
        self.img.pool
    }
}
resource_common!(VolumeTexture9_Impl, 4);
base_texture!(VolumeTexture9_Impl);

fn volume_desc(img: &Image, level: u32) -> D3DVOLUME_DESC {
    let (w, h, d) = img.level_size(level);
    D3DVOLUME_DESC {
        Format: D3DFORMAT(img.d3dfmt),
        Type: D3DRESOURCETYPE(2),
        Usage: img.usage,
        Pool: D3DPOOL(img.pool as i32),
        Width: w,
        Height: h,
        Depth: d,
    }
}

fn lock_box(
    dev: &IDirect3DDevice9,
    img: &Image,
    level: u32,
    out: *mut D3DLOCKED_BOX,
    b: *const D3DBOX,
    flags: u32,
) -> Result<()> {
    // SAFETY: app-provided out pointer and optional box.
    let (out, b) = unsafe { (out.as_mut().ok_or_else(invalid)?, b.as_ref()) };
    let d = dev.cast_object_ref::<Device9>()?;
    let mut r = d
        .gpu
        .lock_counted(crate::bstats::Lock::D9)
        .map_err(|_| invalid())?;
    // D3DBOX is unsigned: a huge value is a bad box (negative here), as it is on Windows
    let b = b.map(|b| [b.Left, b.Top, b.Front, b.Right, b.Bottom, b.Back].map(|v| v as i32));
    // a failed LockBox clears pBits (LockRect leaves it alone)
    let (p, pitch, slice) = img.app_lock(Some(&mut r), level, b, flags).map_err(|e| {
        out.pBits = std::ptr::null_mut();
        hr(e)
    })?;
    // d3d9-tables-o.md OL-5b
    img.lock_dirty(level, flags, locked_region(img, level, b));
    out.pBits = p.cast();
    out.RowPitch = pitch as i32;
    out.SlicePitch = slice as i32;
    Ok(())
}

impl VolumeTexture9_Impl {
    fn get_level_desc(&self, level: u32, out: *mut D3DVOLUME_DESC) -> Result<()> {
        if level >= self.img.app_levels() {
            return Err(invalid());
        }
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = volume_desc(&self.img, level);
        Ok(())
    }
    fn get_volume_level(&self, level: u32) -> Result<IDirect3DVolume9> {
        if level >= self.img.app_levels() {
            return Err(invalid());
        }
        let me: IDirect3DVolumeTexture9 = self.to_interface();
        let owner = me.as_raw() as usize;
        let v = {
            let mut vols = self.vols.lock().map_err(|_| invalid())?;
            if vols.len() <= level as usize {
                vols.resize(level as usize + 1, None);
            }
            vols[level as usize]
                .get_or_insert_with(|| {
                    let o = ComObject::new(Volume9 {
                        private: PrivateStore::default(),
                        img: self.img.clone(),
                        level,
                        container: owner,
                        device: DevRef::weak(&self.device),
                    });
                    patch_volume_slots(&o);
                    o
                })
                .clone()
        };
        // the app's reference: AddRef through the vtable, i.e. on the texture
        Ok(v.to_interface())
    }
    fn lock_box(
        &self,
        level: u32,
        out: *mut D3DLOCKED_BOX,
        b: *const D3DBOX,
        flags: u32,
    ) -> Result<()> {
        lock_box(&self.device, &self.img, level, out, b, flags)
    }
    fn unlock_box(&self, level: u32) -> Result<()> {
        do_unlock(&self.device, &self.img, level, false)
    }
    fn add_dirty_box(&self, b: *const D3DBOX) -> Result<()> {
        // SAFETY: the app's optional box.
        let b = unsafe { b.as_ref() }.map(|b| [b.Left, b.Top, b.Front, b.Right, b.Bottom, b.Back]);
        res(dirty_region(&self.img, 0, b))
    }
}

#[implement(IDirect3DVolume9)]
pub struct Volume9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    img: Arc<Image>,
    level: u32,
    /// The owning volume texture's interface pointer, not counted: the texture owns its
    /// level volumes, whose AddRef/Release are the texture's (as D3D9's).
    container: usize,
    /// Not counted (the texture holds the device and outlives its volumes).
    device: DevRef,
}

static ORIG_VOLUME_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_VOLUME_RELEASE: AtomicUsize = AtomicUsize::new(0);

/// The owning texture behind an app-visible volume pointer.
///
/// # Safety
/// `this` is a live IDirect3DVolume9 of ours.
unsafe fn volume_owner(this: *mut c_void) -> Option<usize> {
    // SAFETY: per the contract.
    let i = unsafe { IDirect3DVolume9::from_raw_borrowed(&this) }?;
    Some(i.cast_object_ref::<Volume9>().ok()?.container)
}

unsafe extern "system" fn volume_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: called through our volume vtable; the owner outlives the volume.
    match unsafe { volume_owner(this) } {
        // SAFETY: `t` is the owning texture's live interface pointer.
        Some(t) => unsafe { forward_ref(t, false) },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_VOLUME_ADDREF))(this)
        },
    }
}

unsafe extern "system" fn volume_release(this: *mut c_void) -> u32 {
    // SAFETY: as volume_add_ref; nothing of the volume is touched after the texture's
    // Release.
    match unsafe { volume_owner(this) } {
        // SAFETY: `t` is the owning texture's live interface pointer; `this` is not used after.
        Some(t) => unsafe { forward_ref(t, true) },
        // SAFETY: the saved original slot.
        None => unsafe {
            std::mem::transmute::<usize, RefFn>(crate::com::saved_slot(&ORIG_VOLUME_RELEASE))(this)
        },
    }
}

fn patch_volume_slots(o: &ComObject<Volume9>) {
    let i = o.as_interface::<IDirect3DVolume9>();
    crate::com::retval_guards::install_Volume9(&*i);
    patch_unk_qi(
        &*i,
        volume_unk_qi as *const () as usize,
        &ORIG_VOLUME_UNK_QI,
    );
    crate::com::patch_slots(
        i.as_raw(),
        &[
            (
                std::mem::offset_of!(IDirect3DVolume9_Vtbl, base__.QueryInterface),
                volume_qi as *const () as usize,
                &ORIG_VOLUME_QI,
            ),
            (
                std::mem::offset_of!(IDirect3DVolume9_Vtbl, base__.AddRef),
                volume_add_ref as *const () as usize,
                &ORIG_VOLUME_ADDREF,
            ),
            (
                std::mem::offset_of!(IDirect3DVolume9_Vtbl, base__.Release),
                volume_release as *const () as usize,
                &ORIG_VOLUME_RELEASE,
            ),
        ],
    );
}

/// The level surface of `sub` (created on first use), with the app's reference: an
/// AddRef through the surface vtable, i.e. on the owning texture.
fn level_surface(
    subs: &Mutex<Vec<Option<SurfObj>>>,
    img: &Arc<Image>,
    sub: u32,
    owner: usize,
    dev: &IDirect3DDevice9,
) -> Result<IDirect3DSurface9> {
    let o = {
        let mut v = subs.lock().map_err(|_| invalid())?;
        if v.len() <= sub as usize {
            v.resize(sub as usize + 1, None);
        }
        v[sub as usize]
            .get_or_insert_with(|| Surface9::level(img.clone(), sub, owner, dev))
            .clone()
    };
    Ok(o.to_interface())
}

impl Volume9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn set_private_data(&self, g: *const GUID, d: *const c_void, n: u32, f: u32) -> Result<()> {
        self.private.set(g, d, n, f)
    }
    fn get_private_data(&self, g: *const GUID, d: *mut c_void, n: *mut u32) -> Result<()> {
        self.private.get(g, d, n)
    }
    fn free_private_data(&self, g: *const GUID) -> Result<()> {
        self.private.free(g)
    }
    fn get_container(&self, riid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        let raw = self.container as *mut c_void;
        // SAFETY: the owning texture outlives the volume; COM QueryInterface with app
        // pointers.
        unsafe {
            IUnknown::from_raw_borrowed(&raw)
                .ok_or_else(invalid)?
                .query(riid, out)
                .ok()
        }
    }
    fn get_desc(&self, out: *mut D3DVOLUME_DESC) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = volume_desc(&self.img, self.level);
        Ok(())
    }
    fn lock_box(&self, out: *mut D3DLOCKED_BOX, b: *const D3DBOX, flags: u32) -> Result<()> {
        lock_box(&self.device, &self.img, self.level, out, b, flags)
    }
    fn unlock_box(&self) -> Result<()> {
        do_unlock(&self.device, &self.img, self.level, false)
    }
}

#[implement(IDirect3DVertexBuffer9)]
pub struct VertexBuffer9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    /// References the device's bindings and state blocks hold (`Bind`, `Held`): kept
    /// out of the count AddRef/Release report, as D3D9 binds without counting.
    binds: AtomicU32,
    buf: Arc<Buffer9>,
    device: IDirect3DDevice9,
    gpu: Gpu,
    /// A D3DPOOL_DEFAULT resource (counted for Reset).
    _pool: Option<PoolRef>,
}
impl VertexBuffer9_Impl {
    fn pool_of(&self) -> u32 {
        self.buf.pool
    }
}
resource_common!(VertexBuffer9_Impl, 6);

impl VertexBuffer9_Impl {
    fn lock(&self, offset: u32, size: u32, out: *mut *mut c_void, flags: u32) -> Result<()> {
        if out.is_null() {
            return Err(invalid());
        }
        let p = rec(&self.gpu, |r| res(self.buf.lock(r, offset, size, flags)))
            .unwrap_or_else(|| Err(invalid()))?;
        // SAFETY: checked non-null.
        unsafe { *out = p.cast() };
        Ok(())
    }
    fn unlock(&self) -> Result<()> {
        rec(&self.gpu, |r| res(self.buf.unlock(r))).unwrap_or_else(|| Err(invalid()))
    }
    fn get_desc(&self, out: *mut D3DVERTEXBUFFER_DESC) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = D3DVERTEXBUFFER_DESC {
            Format: D3DFORMAT(d3dfmt::VERTEXDATA),
            Type: D3DRESOURCETYPE(6),
            Usage: self.buf.usage,
            Pool: D3DPOOL(self.buf.pool as i32),
            Size: self.buf.size,
            FVF: self.buf.fvf,
        };
        Ok(())
    }
}

#[implement(IDirect3DIndexBuffer9)]
pub struct IndexBuffer9 {
    /// Set/Get/FreePrivateData.
    private: PrivateStore,
    /// References the device's bindings and state blocks hold (`Bind`, `Held`): kept
    /// out of the count AddRef/Release report, as D3D9 binds without counting.
    binds: AtomicU32,
    buf: Arc<Buffer9>,
    device: IDirect3DDevice9,
    gpu: Gpu,
    /// A D3DPOOL_DEFAULT resource (counted for Reset).
    _pool: Option<PoolRef>,
}
impl IndexBuffer9_Impl {
    fn pool_of(&self) -> u32 {
        self.buf.pool
    }
}
resource_common!(IndexBuffer9_Impl, 7);

impl IndexBuffer9_Impl {
    fn lock(&self, offset: u32, size: u32, out: *mut *mut c_void, flags: u32) -> Result<()> {
        if out.is_null() {
            return Err(invalid());
        }
        let p = rec(&self.gpu, |r| res(self.buf.lock(r, offset, size, flags)))
            .unwrap_or_else(|| Err(invalid()))?;
        // SAFETY: checked non-null.
        unsafe { *out = p.cast() };
        Ok(())
    }
    fn unlock(&self) -> Result<()> {
        rec(&self.gpu, |r| res(self.buf.unlock(r))).unwrap_or_else(|| Err(invalid()))
    }
    fn get_desc(&self, out: *mut D3DINDEXBUFFER_DESC) -> Result<()> {
        // SAFETY: app-provided out pointer.
        *unsafe { out.as_mut() }.ok_or_else(invalid)? = D3DINDEXBUFFER_DESC {
            Format: D3DFORMAT(self.buf.index_format),
            Type: D3DRESOURCETYPE(7),
            Usage: self.buf.usage,
            Pool: D3DPOOL(self.buf.pool as i32),
            Size: self.buf.size,
        };
        Ok(())
    }
}

#[implement(IDirect3DVertexDeclaration9)]
pub struct VertexDeclaration9 {
    /// As `Texture9::binds` (SetVertexDeclaration binds without counting).
    binds: AtomicU32,
    decl: Arc<Decl9>,
    device: IDirect3DDevice9,
}

impl VertexDeclaration9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn get_declaration(&self, out: *mut D3DVERTEXELEMENT9, n: *mut u32) -> Result<()> {
        // SAFETY: app-provided count pointer.
        let n = unsafe { n.as_mut() }.ok_or_else(invalid)?;
        let elems = &self.decl.elements;
        *n = elems.len() as u32 + 1;
        if !out.is_null() {
            for (i, e) in elems
                .iter()
                .chain(std::iter::once(&VertexElement::END))
                .enumerate()
            {
                // SAFETY: the app's array has room for *n elements (its contract).
                unsafe {
                    *out.add(i) = D3DVERTEXELEMENT9 {
                        Stream: e.stream,
                        Offset: e.offset,
                        Type: e.ty,
                        Method: e.method,
                        Usage: e.usage,
                        UsageIndex: e.usage_index,
                    }
                };
            }
        }
        Ok(())
    }
}

fn shader_function(sh: &Shader9, data: *mut c_void, size: *mut u32) -> Result<()> {
    // SAFETY: app-provided size pointer.
    let size = unsafe { size.as_mut() }.ok_or_else(invalid)?;
    let bytes = sh.tokens.len() as u32 * 4;
    if !data.is_null() {
        if *size < bytes {
            return Err(invalid());
        }
        // SAFETY: the app's buffer holds `size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                sh.tokens.as_ptr().cast::<u8>(),
                data.cast(),
                bytes as usize,
            )
        };
    }
    *size = bytes;
    Ok(())
}

#[implement(IDirect3DVertexShader9)]
pub struct VertexShader9 {
    /// As `Texture9::binds`.
    binds: AtomicU32,
    shader: Arc<Shader9>,
    device: IDirect3DDevice9,
    raw: AtomicUsize,
}

impl Drop for VertexShader9 {
    fn drop(&mut self) {
        unregister_texture(self.raw.load(Ordering::Relaxed));
    }
}

impl VertexShader9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn get_function(&self, data: *mut c_void, size: *mut u32) -> Result<()> {
        shader_function(&self.shader, data, size)
    }
}

#[implement(IDirect3DPixelShader9)]
pub struct PixelShader9 {
    /// As `Texture9::binds`.
    binds: AtomicU32,
    shader: Arc<Shader9>,
    device: IDirect3DDevice9,
    raw: AtomicUsize,
}

impl Drop for PixelShader9 {
    fn drop(&mut self) {
        unregister_texture(self.raw.load(Ordering::Relaxed));
    }
}

impl PixelShader9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn get_function(&self, data: *mut c_void, size: *mut u32) -> Result<()> {
        shader_function(&self.shader, data, size)
    }
}

#[implement(IDirect3DQuery9)]
pub struct Query9 {
    ty: i32,
    device: IDirect3DDevice9,
    gpu: Gpu,
    fence_wait: Option<crate::com::FenceWait>,
    fence: AtomicU64,
    /// Not-yet answers since the last Issue: an app polling in a loop is waiting for the
    /// GPU, so after [`SPIN_POLLS`] of them GetData waits on the fence instead of
    /// letting the app burn a core (games' frame limiters poll event queries thousands
    /// of times per frame).
    polls: AtomicU32,
    /// TIMESTAMP: the time at Issue(END) (the CPU estimate a GPU slot still 0 falls back to);
    /// TIMESTAMPFREQ: the rate; TIMESTAMPDISJOINT: 1 when the bracket mixed GPU and CPU times.
    stamp: AtomicU64,
    /// TIMESTAMP in GPU timestamp mode (VMMATE_GPU_TIMESTAMPS): the pool slot the GPU writes.
    slot: Mutex<Option<crate::recorder::ts::Slot>>,
    /// TIMESTAMPDISJOINT: the device's CPU-valued timestamps ([crate::recorder::ts::Timestamps::mixed])
    /// at Issue(BEGIN).
    unslotted: AtomicU64,
    /// TIMESTAMPDISJOINT: the device's slot-end count at Issue(BEGIN), and the bracket's slot
    /// timestamps (END), checked by GetData: one the GPU did not write makes it disjoint.
    ends_from: AtomicU64,
    bracket: Mutex<Option<crate::recorder::ts::Bracket>>,
    /// OCCLUSION counted by the GPU (`VMMATE_GPU_OCCLUSION`).
    occl: crate::com::OcclQuery,
    /// d3d9-tables-n.md NR-3 (WIN): a query the application holds blocks a Direct3D 9 Reset.
    _pool: Option<PoolRef>,
}

/// Not-yet answers to one issued query after which GetData blocks on the fence.
const SPIN_POLLS: u32 = 8;
/// Longest single wait in GetData (it still returns S_FALSE after it if not done).
const SPIN_WAIT_MS: u32 = 2;

/// GetData's bounded wait for fence `f` once the app spins on a query, its time counted in
/// `Q9_WAIT_NS` (`VMMATE_BOUNDARY_STATS`; the clock is read only when counting is on).
fn spin_wait(w: &crate::com::FenceWait, f: u64) -> bool {
    let t = crate::bstats::Timer::start();
    let got = w.wait(f, SPIN_WAIT_MS);
    let done = got != vmmate_gpucmd::ring::WAIT_REMOVED && got >= f;
    t.stop(crate::bstats::col::Q9_WAIT_NS);
    done
}

/// Present's pacing sleep and WaitForVBlank: sleeps until `t` (`now_ns` time), the time
/// counted in `PW_PACE_NS` (`VMMATE_BOUNDARY_STATS`; a Present that queues at once sleeps
/// nowhere and reads no clock for it).
fn pace_sleep(t: u64) {
    let timer = crate::bstats::Timer::start();
    sleep_until(t);
    timer.stop(crate::bstats::col::PW_PACE_NS);
}

impl Query9 {
    /// The device's timestamp mode: GPU times need fence waits (a slot is read after its fence).
    fn ts_mode(&self) -> crate::recorder::ts::Mode {
        if self.fence_wait.is_none() {
            return crate::recorder::ts::Mode::Cpu;
        }
        crate::com::tsq::mode(&self.gpu)
    }
}

impl Query9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn get_type(&self) -> D3DQUERYTYPE {
        D3DQUERYTYPE(self.ty)
    }
    fn get_data_size(&self) -> u32 {
        match self.ty {
            Q_TIMESTAMP | Q_TIMESTAMPFREQ => 8,
            _ => 4,
        }
    }
    fn issue(&self, flags: u32) -> Result<()> {
        let timed = matches!(self.ty, Q_TIMESTAMP..=Q_TIMESTAMPFREQ);
        if flags & 2 != 0 && matches!(self.ty, Q_TIMESTAMP | Q_TIMESTAMPFREQ) {
            return Err(invalid()); // D3DISSUE_BEGIN: these have END only
        }
        let mode = timed.then(|| self.ts_mode());
        let cal = match mode {
            Some(crate::recorder::ts::Mode::Gpu(c)) => Some(c),
            _ => None,
        };
        // not decided yet (the executor's answer is on its way): CPU times, the bracket disjoint
        let undecided = mode == Some(crate::recorder::ts::Mode::Undecided);
        if flags & 2 != 0 && self.ty == Q_TIMESTAMPDISJOINT && crate::recorder::ts::switch_on() {
            let (n, e) = rec(&self.gpu, |r| (r.ts_mixed(), r.ts_ends())).unwrap_or((0, 0));
            self.unslotted.store(n, Ordering::Relaxed);
            self.ends_from.store(e, Ordering::Relaxed);
        }
        if self.ty == 9 && flags & 2 != 0 {
            // D3DISSUE_BEGIN of an occlusion query
            self.occl.begin(&self.gpu, false);
        }
        if flags & 1 != 0 {
            // D3DISSUE_END (the occlusion End before the fence: the fence covers its sum)
            let occl = self.ty == 9;
            let mut slot = (cal.is_some() && self.ty == Q_TIMESTAMP)
                .then(|| self.slot.lock().ok())
                .flatten();
            let (f, unslotted) = rec(&self.gpu, |r| {
                if let Some(s) = slot.as_deref_mut() {
                    if s.is_none() {
                        *s = r.ts_slot(crate::com::tsq::pool_memory);
                    }
                    match s.as_ref() {
                        Some(s) => r.ts_end(s),
                        None => r.ts_note_mixed(),
                    }
                }
                if undecided {
                    r.ts_note_mixed();
                }
                let bracket = (self.ty == Q_TIMESTAMPDISJOINT && crate::recorder::ts::switch_on())
                    .then(|| r.ts_bracket(self.ends_from.load(Ordering::Relaxed)));
                if let Ok(mut b) = self.bracket.lock() {
                    *b = bracket;
                }
                if occl {
                    self.occl.end(r);
                }
                (r.work_fence(), r.ts_mixed())
            })
            .unwrap_or((0, 0));
            drop(slot);
            let v = match (self.ty, cal) {
                (Q_TIMESTAMP, Some(c)) => c.gpu_at(crate::com::tsq::qpc()),
                (Q_TIMESTAMP, None) => now_ns(),
                (Q_TIMESTAMPFREQ, Some(c)) => c.freq,
                (Q_TIMESTAMPFREQ, None) => 1_000_000_000,
                (Q_TIMESTAMPDISJOINT, _) => {
                    u64::from(unslotted != self.unslotted.load(Ordering::Relaxed))
                }
                _ => 0,
            };
            self.stamp.store(v, Ordering::Relaxed);
            self.fence.store(f, Ordering::Relaxed);
            self.polls.store(0, Ordering::Relaxed);
        }
        Ok(())
    }
    fn get_data(&self, data: *mut c_void, size: u32, flags: u32) -> Result<()> {
        let f = self.fence.load(Ordering::Relaxed);
        let (mut done, removed) = rec(&self.gpu, |r| {
            if flags & 1 != 0 {
                r.submit_through_for(f, crate::bstats::col::SUBMIT_GD); // D3DGETDATA_FLUSH
            }
            (r.completed_fence() >= f, r.gpu_removed())
        })
        .unwrap_or((true, false));
        // timestamp queries never block (an app polls them once a frame for the previous frames)
        if !done
            && !removed
            && !matches!(self.ty, Q_TIMESTAMP..=Q_TIMESTAMPFREQ)
            && let Some(w) = self.fence_wait
            && self.polls.fetch_add(1, Ordering::Relaxed) >= SPIN_POLLS
        {
            // the app is spinning on this query: wait for the GPU (submitted: either a
            // flush above or an earlier one; a fence that is not submitted yet times out)
            let submitted = rec(&self.gpu, |r| r.submitted_fence() >= f).unwrap_or(false);
            if submitted {
                done = spin_wait(&w, f);
            }
        }
        // a counted occlusion query: its count once done; after the bounded waits above, a
        // caller still spinning past the budget reads "visible"
        let counted = self.ty == 9 && self.occl.counted();
        if !done && !(counted && self.occl.spent()) {
            return Err(Error::from(if removed {
                D3DERR_DEVICELOST_HR
            } else {
                S_FALSE_HR
            }));
        }
        if !data.is_null() && matches!(self.ty, Q_TIMESTAMP | Q_TIMESTAMPFREQ) {
            if size < 8 {
                return Err(invalid());
            }
            // a slot the GPU did not write: the CPU estimate (its DISJOINT bracket says so)
            let gpu = (self.ty == Q_TIMESTAMP)
                .then(|| {
                    self.slot
                        .lock()
                        .ok()
                        .and_then(|s| s.as_ref().and_then(|s| s.gpu_time()))
                })
                .flatten();
            let v = gpu.unwrap_or_else(|| self.stamp.load(Ordering::Relaxed));
            // SAFETY: the app's buffer holds `size` (>= 8) bytes.
            unsafe { data.cast::<u64>().write_unaligned(v) };
            return Ok(());
        }
        if !data.is_null() && size >= 4 {
            // SAFETY: the app's buffer holds `size` bytes.
            unsafe {
                if self.ty == Q_TIMESTAMPDISJOINT {
                    // CPU times in the bracket, or a slot timestamp of it the GPU did not write
                    let unwritten = self
                        .bracket
                        .lock()
                        .ok()
                        .is_some_and(|b| b.as_ref().is_some_and(|b| !b.complete()));
                    *data.cast::<u32>() =
                        u32::from(self.stamp.load(Ordering::Relaxed) != 0 || unwritten);
                } else if self.ty == 9 {
                    // occlusion: the GPU's count (DWORD), or everything visible when not
                    // counted
                    *data.cast::<u32>() = match done.then(|| self.occl.value()).flatten() {
                        Some(n) => n.min(u64::from(u32::MAX)) as u32,
                        None => 0x10_0000,
                    };
                } else {
                    *data.cast::<u32>() = 1;
                }
            }
        }
        Ok(())
    }
}

#[implement(IDirect3DStateBlock9)]
pub struct StateBlock9 {
    device: IDirect3DDevice9,
    block: Mutex<sb::Block<Bound>>,
    /// d3d9-tables-n.md NR-3 (WIN): a state block the application holds blocks a Direct3D 9
    /// Reset.
    _pool: Option<PoolRef>,
}

impl StateBlock9_Impl {
    fn get_device(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    /// The device (no QueryInterface: a plain D3D9 device refuses its Ex interface).
    fn dev(&self) -> Result<IDirect3DDevice9> {
        Ok(self.device.clone())
    }
    fn capture(&self) -> Result<()> {
        let dev = self.dev()?;
        let d = dev.cast_object_ref::<Device9>()?;
        d.not_recording()?;
        let core = d.core()?;
        let bound = d.com()?;
        self.block
            .lock()
            .map_err(|_| invalid())?
            .capture(&core, &bound.binds);
        Ok(())
    }
    fn apply(&self) -> Result<()> {
        let dev = self.dev()?;
        let d = dev.cast_object_ref::<Device9>()?;
        d.not_recording()?;
        let mut core = d.core()?;
        let mut bound = d.com()?;
        self.block
            .lock()
            .map_err(|_| invalid())?
            .apply_app(&mut core, &mut bound.binds);
        Ok(())
    }
}

#[allow(
    dead_code,
    reason = "keeps `traced` referenced in builds where no method uses it"
)]
fn unused(_: &Buffer9) -> Option<HANDLE> {
    let _ = traced::<()>;
    None
}

#[cfg(test)]
#[path = "msaa_tests.rs"]
mod msaa_tests;

#[cfg(test)]
#[path = "d3d8_decl_tests.rs"]
mod d3d8_decl_tests;
#[cfg(test)]
#[path = "n_tests.rs"]
mod n_tests;
#[cfg(test)]
#[path = "null_out_tests.rs"]
mod null_out_tests;

/// CNT1: GetData's spin wait and the pacing sleep count their time in their own columns.
#[cfg(test)]
mod cnt1_tests {
    use crate::bstats::{capture, col};

    unsafe extern "C" fn slow_wait(_handle: u64, value: u64, _ms: u32) -> u64 {
        std::thread::sleep(std::time::Duration::from_millis(2));
        value
    }

    #[test]
    fn getdata_spin_wait_counts_q9_wait() {
        let w = crate::com::FenceWait::test(slow_wait);
        let (done, row) = capture::run(|| super::spin_wait(&w, 5));
        assert!(done);
        assert!(
            row[col::Q9_WAIT_NS] >= 1_000_000,
            "{}",
            row[col::Q9_WAIT_NS]
        );
        assert_eq!(row[col::FW_OTHER_NS] + row[col::FW_D9LOCK_NS], 0);
    }

    #[test]
    fn pacing_sleep_counts_pw_pace() {
        let ((), row) = capture::run(|| super::pace_sleep(crate::com::now_ns() + 2_000_000));
        assert!(
            row[col::PW_PACE_NS] >= 1_000_000,
            "{}",
            row[col::PW_PACE_NS]
        );
        assert_eq!(row[col::Q9_WAIT_NS], 0);
    }
}

/// The stand-in executor never decides [`vmmate_enabled`] for the process.
#[cfg(test)]
mod stand_in_tests {
    #[test]
    fn the_stand_in_never_enables_our_d3d9() {
        let _devices = crate::com::test_devices::shared();
        let real = crate::com::winemagic_proc(windows::core::s!("magic_gpu_attach")).is_some();
        let _executor = crate::com::executor_or_stand_in("the_stand_in_never_enables_our_d3d9");
        assert_eq!(
            super::new_gpu().map(|g| g.1),
            Some(true),
            "the stand-in is on"
        );
        assert_eq!(
            crate::com::without_stand_in(super::new_gpu).map(|g| g.1),
            Some(real),
            "the probe sees only a real executor"
        );
        assert_eq!(
            super::new_gpu().map(|g| g.1),
            Some(true),
            "and the stand-in is back"
        );
        if std::env::var_os("VMMATE_D3D9").is_none() {
            assert_eq!(super::vmmate_enabled(), real);
        }
    }
}
#[cfg(test)]
#[path = "stateblock_tests.rs"]
mod stateblock_tests;
#[cfg(test)]
#[path = "ts_tests.rs"]
mod ts_tests;
