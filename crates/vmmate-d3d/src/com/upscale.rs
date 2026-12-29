//! FSR 3.1 (FFX API) and DLSS (NGX core) entry points, evaluated on MetalFX by the executor
//! (protocol 1.22 `Ext::Upscale`; docs/designs/metalfx-upscale.md). Served with
//! `VMMATE_UPSCALE=temporal` or in a game launch (`VMMATE_UPSCALE_FRONTENDS=1`, set by the
//! controller: vmmate-upscale `Profile::frontends_served`) and a 1.22 executor; otherwise every
//! entry reports "no upscaler", which the SDKs' callers take as "not available".
//!
//! - `amd_fidelityfx_dx12.dll` (forwarder, scripts/build-d3d.sh) -> `ffx*` below: one executor
//!   context per FFX context; dispatches are recorded into the game's D3D12 command list
//!   (`Cmd::Upscale`) and replayed in queue order like every other command.
//! - `_nvngx.dll` (forwarder) -> `NVSDK_NGX_D3D12_*` / `NVSDK_NGX_D3D11_*` (not with
//!   `VMMATE_UPSCALE_NGX=0`: [`ngx_enabled`]): the parameter block is a C++
//!   `NVSDK_NGX_Parameter` (MSVC vtable: overloads in reverse declaration order, pinned by the
//!   x64-caller probe, a private test), one executor context per DLSS feature handle.
//!
//! Pointers from the game (contexts, parameter blocks, feature handles) are looked up in our
//! own registries before use: a stale or foreign pointer is an error code, never a deref.

use super::d3d12::{Cmd as Cmd12, Core, D12Device, D12List, D12Resource, ResInner, UpscaleJob};
use super::*;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char};
use vmmate_gpucmd::cmd::UpscaleParams;
use vmmate_upscale::ngx::{self, Value, result as ngx_result};
use vmmate_upscale::{Dispatch, ffx, profile::Profile};
use windows::Win32::Graphics::Direct3D12::{
    ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource,
};

fn enabled() -> bool {
    Profile::current().frontends_served()
}

/// The NGX entries serve with the front ends unless `VMMATE_UPSCALE_NGX=0`. Off, Init and
/// CreateFeature report "not supported" and no parameter block is handed out, so no game code
/// ever calls into them.
pub(crate) fn ngx_enabled() -> bool {
    Profile::current().ngx_served()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records an upscale of D3D11 resources (color, depth, motion, exposure, reactive, output)
/// on our immediate context `ctx`; whether it was sent. `gpu` is the executor the context id
/// `context` was made on: a context of another device is refused (review metalfx LOW-3: its
/// id means nothing, or another context, in this executor).
pub(crate) fn record_upscale(
    ctx: &ID3D11DeviceContext,
    gpu: &Gpu,
    context: u32,
    res: &[Option<ID3D11Resource>; 6],
    params: UpscaleParams,
) -> bool {
    let Ok(c) = ctx.cast_object_ref::<Context>() else {
        return false;
    };
    if !Arc::ptr_eq(&c.gpu, gpu) {
        return false;
    }
    let id = |r: &Option<ID3D11Resource>| r.as_ref().map_or(0, |r| resource_info(r).id);
    let [color, depth, motion, exposure, reactive, output] = res.each_ref().map(id);
    rec(&c.gpu, |r| {
        r.upscale(
            context,
            (color, depth, motion),
            (exposure, reactive, output),
            params,
        )
    })
    .unwrap_or(false)
}

/// A new executor context id (None: the executor does not upscale).
fn new_context(gpu: &Gpu) -> Option<u32> {
    rec(gpu, |r| r.upscales().then(|| r.alloc_id())).flatten()
}

fn release_context(gpu: &Gpu, id: u32) {
    rec(gpu, |r| r.destroy(id));
}

/// Our D3D12 device core behind an `ID3D12Device*` (None: not ours).
fn core12(device: *mut c_void) -> Option<Arc<Core>> {
    // SAFETY: a borrowed interface pointer from the game (null checked by from_raw_borrowed).
    let d = unsafe { ID3D12Device::from_raw_borrowed(&device) }?;
    d.cast_object_ref::<D12Device>()
        .ok()
        .map(|d| d.core.clone())
}

fn res12(p: *mut c_void) -> Option<Arc<ResInner>> {
    // SAFETY: as core12.
    let r = unsafe { ID3D12Resource::from_raw_borrowed(&p) }?;
    r.cast_object_ref::<D12Resource>()
        .ok()
        .map(|r| r.inner.clone())
}

/// Records an upscale of D3D12 resources into command list `list`; whether it was ours and
/// of the device whose executor `gpu` made `context`.
fn record12(
    list: *mut c_void,
    gpu: &Gpu,
    context: u32,
    [color, depth, motion, exposure, reactive, output]: [*mut c_void; 6],
    d: &Dispatch,
) -> bool {
    // SAFETY: as core12.
    let Some(l) = (unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&list) }) else {
        return false;
    };
    let Ok(l) = l.cast_object_ref::<D12List>() else {
        return false;
    };
    if !l.core().is_some_and(|c| Arc::ptr_eq(&c.gpu, gpu)) {
        return false;
    }
    let job = UpscaleJob {
        gpu: gpu.clone(),
        context,
        color: res12(color),
        depth: res12(depth),
        motion: res12(motion),
        exposure: res12(exposure),
        reactive: res12(reactive),
        output: res12(output),
        params: d.wire(),
    };
    if job.color.is_none() || job.output.is_none() {
        return false;
    }
    l.push(Cmd12::Upscale(Arc::new(job)));
    true
}

// ------------------------------------------------------------------ FFX API (FSR 3.1)

struct FfxContext {
    create: ffx::UpscaleCreate,
    core: Arc<Core>,
    id: u32,
}

// SAFETY: `create` holds the game's device pointer only as the value it passed (never
// dereferenced after `ffxCreateContext`); the core and the id are Send.
unsafe impl Send for FfxContext {}

/// Live FFX contexts by the address handed to the game.
static FFX: Mutex<Option<HashMap<usize, FfxContext>>> = Mutex::new(None);

/// `ffxCreateContext`.
///
/// # Safety
/// FFX API contract: `context` writable, `desc` a descriptor chain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ffxCreateContext(
    context: *mut *mut c_void,
    desc: *const ffx::Header,
    _mem: *const c_void,
) -> u32 {
    if context.is_null() {
        return ffx::ret::ERROR_PARAMETER;
    }
    if !enabled() {
        return ffx::ret::ERROR_NO_PROVIDER;
    }
    // SAFETY: the caller's descriptor chain.
    let create = match unsafe { ffx::parse_create(desc) } {
        Ok(c) => c,
        Err(e) => return e,
    };
    let Some(core) = core12(create.device) else {
        return ffx::ret::ERROR_NO_PROVIDER;
    };
    let Some(id) = new_context(&core.gpu) else {
        return ffx::ret::ERROR_NO_PROVIDER;
    };
    // the handle is only an address the game hands back: a heap cell nobody reads
    let handle = Box::into_raw(Box::new(0u64)) as usize;
    lock(&FFX)
        .get_or_insert_with(HashMap::new)
        .insert(handle, FfxContext { create, core, id });
    // SAFETY: writable out pointer (checked non-null).
    unsafe { context.write(handle as *mut c_void) };
    ffx::ret::OK
}

/// `ffxDestroyContext`.
///
/// # Safety
/// As [`ffxCreateContext`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ffxDestroyContext(context: *mut *mut c_void, _mem: *const c_void) -> u32 {
    if context.is_null() {
        return ffx::ret::ERROR_PARAMETER;
    }
    // SAFETY: readable (the caller's contract, non-null).
    let handle = unsafe { context.read() } as usize;
    let Some(c) = lock(&FFX).as_mut().and_then(|m| m.remove(&handle)) else {
        return ffx::ret::ERROR_PARAMETER;
    };
    release_context(&c.core.gpu, c.id);
    // SAFETY: the cell `ffxCreateContext` allocated for this handle (removed above, once).
    drop(unsafe { Box::from_raw(handle as *mut u64) });
    // SAFETY: as above.
    unsafe { context.write(std::ptr::null_mut()) };
    ffx::ret::OK
}

/// `ffxConfigure`: key-value settings are accepted and ignored (MetalFX has none of FSR's
/// tuning knobs); other descriptors are unknown.
///
/// # Safety
/// As [`ffxCreateContext`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ffxConfigure(_context: *mut *mut c_void, desc: *const ffx::Header) -> u32 {
    if desc.is_null() {
        return ffx::ret::ERROR_PARAMETER;
    }
    // SAFETY: a live header (the caller's contract).
    match unsafe { (*desc).ty } {
        ffx::ty::CONFIGURE_UPSCALE_KEYVALUE => ffx::ret::OK,
        _ => ffx::ret::ERROR_UNKNOWN_DESCTYPE,
    }
}

/// `ffxQueryDescGetVersions`.
#[repr(C)]
struct QueryVersions {
    header: ffx::Header,
    create_desc_type: u64,
    device: *mut c_void,
    output_count: *mut u64,
    version_ids: *mut u64,
    version_names: *mut *const c_char,
}

/// Our provider's version id (3.1.0 in the FFX encoding) and name.
const FFX_VERSION_ID: u64 = (3 << 22) | (1 << 12);
const FFX_VERSION_NAME: &CStr = c"3.1.0 (vmmate MetalFX)";

/// `ffxQuery`: the upscale queries (quality ratios, render sizes, jitter) and the provider
/// versions.
///
/// # Safety
/// As [`ffxCreateContext`]; out pointers writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ffxQuery(_context: *mut *mut c_void, desc: *mut ffx::Header) -> u32 {
    if desc.is_null() {
        return ffx::ret::ERROR_PARAMETER;
    }
    // SAFETY: a live header (the caller's contract).
    if unsafe { (*desc).ty } == ffx::ty::QUERY_GET_VERSIONS {
        // SAFETY: a GET_VERSIONS header heads an ffxQueryDescGetVersions.
        let q = unsafe { &*desc.cast::<QueryVersions>() };
        if ffx::ty::effect(q.create_desc_type) != 1 || !enabled() || q.output_count.is_null() {
            if !q.output_count.is_null() {
                // SAFETY: writable out pointer.
                unsafe { q.output_count.write_unaligned(0) };
            }
            return ffx::ret::OK;
        }
        // SAFETY: the caller's out arrays hold *output_count entries (FFX contract).
        unsafe {
            let room = q.output_count.read_unaligned();
            if room >= 1 && !q.version_ids.is_null() {
                q.version_ids.write_unaligned(FFX_VERSION_ID);
            }
            if room >= 1 && !q.version_names.is_null() {
                q.version_names.write_unaligned(FFX_VERSION_NAME.as_ptr());
            }
            q.output_count.write_unaligned(1);
        }
        return ffx::ret::OK;
    }
    // SAFETY: as above.
    unsafe { ffx::answer_query(desc) }
}

/// `ffxDispatch`: an upscale recorded into the dispatch's command list.
///
/// # Safety
/// As [`ffxCreateContext`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ffxDispatch(context: *mut *mut c_void, desc: *const ffx::Header) -> u32 {
    if context.is_null() {
        return ffx::ret::ERROR_PARAMETER;
    }
    // SAFETY: readable (the caller's contract, non-null).
    let handle = unsafe { context.read() } as usize;
    let Some((create, id, gpu)) = lock(&FFX)
        .as_ref()
        .and_then(|m| m.get(&handle))
        .map(|c| (c.create, c.id, c.core.gpu.clone()))
    else {
        return ffx::ret::ERROR_PARAMETER;
    };
    // SAFETY: the caller's descriptor chain.
    let d = match unsafe { ffx::parse_dispatch(desc, &create) } {
        Ok(d) => d,
        Err(e) => return e,
    };
    let res = [d.color, d.depth, d.motion, d.exposure, d.reactive, d.output];
    if record12(d.command_list, &gpu, id, res, &d.dispatch) {
        ffx::ret::OK
    } else {
        ffx::ret::ERROR_PARAMETER
    }
}

// ------------------------------------------------------------------ NGX (DLSS)

/// `NVSDK_NGX_Parameter`'s vtable as MSVC lays it out: overloads of one name grouped at the
/// first declaration, in reverse declaration order (Set(void*) .. Set(unsigned long long),
/// Get likewise, then Reset).
#[repr(C)]
struct ParamVtbl {
    set_ptr: unsafe extern "C" fn(*mut NgxParams, *const c_char, *mut c_void),
    set_d3d12: unsafe extern "C" fn(*mut NgxParams, *const c_char, *mut c_void),
    set_d3d11: unsafe extern "C" fn(*mut NgxParams, *const c_char, *mut c_void),
    set_i32: unsafe extern "C" fn(*mut NgxParams, *const c_char, i32),
    set_u32: unsafe extern "C" fn(*mut NgxParams, *const c_char, u32),
    set_f64: unsafe extern "C" fn(*mut NgxParams, *const c_char, f64),
    set_f32: unsafe extern "C" fn(*mut NgxParams, *const c_char, f32),
    set_u64: unsafe extern "C" fn(*mut NgxParams, *const c_char, u64),
    get_ptr: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut *mut c_void) -> u32,
    get_d3d12: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut *mut c_void) -> u32,
    get_d3d11: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut *mut c_void) -> u32,
    get_i32: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut i32) -> u32,
    get_u32: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut u32) -> u32,
    get_f64: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut f64) -> u32,
    get_f32: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut f32) -> u32,
    get_u64: unsafe extern "C" fn(*const NgxParams, *const c_char, *mut u64) -> u32,
    reset: unsafe extern "C" fn(*mut NgxParams),
}

/// A parameter block handed to the game (`NVSDK_NGX_Parameter*`).
#[repr(C)]
struct NgxParams {
    vtbl: &'static ParamVtbl,
    p: Mutex<ngx::Params>,
}

/// Live parameter blocks (AllocateParameters / GetCapabilityParameters / GetParameters).
static PARAMS: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

/// Runs `f` on block `this`'s parameters while the registry is held, so a concurrent
/// DestroyParameters cannot free the block in between (lock order: PARAMS, then the block).
/// None for a block that is not ours (or no longer).
fn with_block<R>(this: *const NgxParams, f: impl FnOnce(&mut ngx::Params) -> R) -> Option<R> {
    let set = lock(&PARAMS);
    if !set.as_ref().is_some_and(|s| s.contains(&(this as usize))) {
        return None;
    }
    // SAFETY: a live block of ours: blocks are freed only by DestroyParameters, which removes
    // them from PARAMS under this same lock first.
    let me = unsafe { &*this };
    let r = f(&mut lock(&me.p));
    drop(set);
    Some(r)
}

/// Runs `f` on block `this` with parameter `name` (nothing for a foreign block or a name
/// that is not UTF-8).
///
/// # Safety
/// `name` is null or NUL-terminated.
unsafe fn with<R>(
    this: *const NgxParams,
    name: *const c_char,
    f: impl FnOnce(&mut ngx::Params, &str) -> R,
) -> Option<R> {
    if name.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated (the caller's contract).
    let n = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    with_block(this, |p| f(p, n))
}

macro_rules! setter {
    ($name:ident, $t:ty, $wrap:expr) => {
        unsafe extern "C" fn $name(this: *mut NgxParams, name: *const c_char, v: $t) {
            // SAFETY: the NGX parameter contract (NUL-terminated name).
            unsafe { with(this, name, |p, n| p.set(n, $wrap(v))) };
        }
    };
}
setter!(set_ptr, *mut c_void, |v: *mut c_void| Value::Ptr(
    v as usize
));
setter!(set_i32, i32, Value::I32);
setter!(set_u32, u32, Value::U32);
setter!(set_f64, f64, Value::F64);
setter!(set_f32, f32, Value::F32);
setter!(set_u64, u64, Value::U64);

macro_rules! getter {
    ($name:ident, $t:ty, $get:expr) => {
        unsafe extern "C" fn $name(
            this: *const NgxParams,
            name: *const c_char,
            out: *mut $t,
        ) -> u32 {
            if out.is_null() {
                return ngx_result::INVALID_PARAMETER;
            }
            // SAFETY: the NGX parameter contract (NUL-terminated name).
            match unsafe { with(this, name, |p, n| $get(p, n)) }.flatten() {
                Some(v) => {
                    // SAFETY: writable out pointer (non-null).
                    unsafe { out.write_unaligned(v) };
                    ngx_result::SUCCESS
                }
                None => ngx_result::FAIL,
            }
        }
    };
}
getter!(get_ptr, *mut c_void, |p: &mut ngx::Params, n: &str| {
    match p.get(n) {
        Some(Value::Ptr(v)) => Some(v as *mut c_void),
        Some(Value::U64(v)) => Some(v as usize as *mut c_void),
        _ => None,
    }
});
getter!(get_i32, i32, |p: &mut ngx::Params, n: &str| p.i32(n));
getter!(get_u32, u32, |p: &mut ngx::Params, n: &str| p.u32(n));
getter!(get_f64, f64, |p: &mut ngx::Params, n: &str| p.f64(n));
getter!(get_f32, f32, |p: &mut ngx::Params, n: &str| p.f32(n));
getter!(get_u64, u64, |p: &mut ngx::Params, n: &str| p.u64(n));

unsafe extern "C" fn reset(this: *mut NgxParams) {
    with_block(this, ngx::Params::reset);
}

static VTBL: ParamVtbl = ParamVtbl {
    set_ptr,
    set_d3d12: set_ptr,
    set_d3d11: set_ptr,
    set_i32,
    set_u32,
    set_f64,
    set_f32,
    set_u64,
    get_ptr,
    get_d3d12: get_ptr,
    get_d3d11: get_ptr,
    get_i32,
    get_u32,
    get_f64,
    get_f32,
    get_u64,
    reset,
};

/// Blocks kept at most (a game allocating without destroying).
const MAX_BLOCKS: usize = 256;

fn new_params(capabilities: bool) -> *mut NgxParams {
    if !ngx_enabled() {
        return std::ptr::null_mut();
    }
    let mut p = ngx::Params::default();
    if capabilities {
        ngx::capability_params(
            &mut p,
            ngx_enabled(),
            optimal_settings as *const () as usize,
            get_stats as *const () as usize,
        );
    }
    let mut set = lock(&PARAMS);
    let set = set.get_or_insert_with(HashSet::new);
    if set.len() >= MAX_BLOCKS {
        return std::ptr::null_mut();
    }
    let b = Box::into_raw(Box::new(NgxParams {
        vtbl: &VTBL,
        p: Mutex::new(p),
    }));
    set.insert(b as usize);
    b
}

/// The `DLSSOptimalSettingsCallback` the SDK helpers call with the game's block.
unsafe extern "C" fn optimal_settings(params: *mut NgxParams) -> u32 {
    // MetalFX temporal scales up to 2x on every GPU it supports (M1 baseline); the executor
    // falls back to spatial beyond the GPU's range
    with_block(params, |p| ngx::optimal_settings(p, 2.0)).unwrap_or(ngx_result::INVALID_PARAMETER)
}

/// The `DLSSGetStatsCallback`: no scratch memory.
unsafe extern "C" fn get_stats(params: *mut NgxParams) -> u32 {
    with_block(params, |p| p.set("SizeInBytes", Value::U64(0)))
        .map_or(ngx_result::INVALID_PARAMETER, |_| ngx_result::SUCCESS)
}

/// `NVSDK_NGX_Handle`.
#[repr(C)]
struct Handle {
    id: u32,
}

struct Feature {
    create: ngx::DlssCreate,
    gpu: Gpu,
    context: u32,
}

static FEATURES: Mutex<Option<HashMap<usize, Feature>>> = Mutex::new(None);
static NEXT_HANDLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn init_result() -> u32 {
    if ngx_enabled() {
        ngx_result::SUCCESS
    } else {
        ngx_result::FEATURE_NOT_SUPPORTED
    }
}

/// CreateFeature for executor `gpu`.
fn create_feature(gpu: Gpu, feature: u32, params: *mut NgxParams, out: *mut *mut Handle) -> u32 {
    if feature != ngx::feature::SUPER_SAMPLING || !ngx_enabled() {
        return ngx_result::FEATURE_NOT_SUPPORTED;
    }
    if out.is_null() {
        return ngx_result::INVALID_PARAMETER;
    }
    let create = match with_block(params, |p| ngx::dlss_create(p)) {
        Some(Ok(c)) => c,
        Some(Err(e)) => return e,
        None => return ngx_result::INVALID_PARAMETER,
    };
    let Some(context) = new_context(&gpu) else {
        return ngx_result::FEATURE_NOT_SUPPORTED;
    };
    let id = NEXT_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let h = Box::into_raw(Box::new(Handle { id }));
    lock(&FEATURES).get_or_insert_with(HashMap::new).insert(
        h as usize,
        Feature {
            create,
            gpu,
            context,
        },
    );
    // SAFETY: writable out pointer (non-null).
    unsafe { out.write(h) };
    ngx_result::SUCCESS
}

/// The feature behind handle `h` and the evaluate settings of block `params`.
fn evaluate_inputs(
    h: *const Handle,
    params: *const NgxParams,
) -> std::result::Result<(Gpu, u32, ngx::DlssEvaluate), u32> {
    let (gpu, context, create) = lock(&FEATURES)
        .as_ref()
        .and_then(|m| m.get(&(h as usize)))
        .map(|f| (f.gpu.clone(), f.context, f.create))
        .ok_or(ngx_result::FEATURE_NOT_FOUND)?;
    let e = with_block(params, |p| ngx::dlss_evaluate(p, &create))
        .ok_or(ngx_result::INVALID_PARAMETER)??;
    Ok((gpu, context, e))
}

fn release_feature(h: *mut Handle) -> u32 {
    let Some(f) = lock(&FEATURES)
        .as_mut()
        .and_then(|m| m.remove(&(h as usize)))
    else {
        return ngx_result::FEATURE_NOT_FOUND;
    };
    release_context(&f.gpu, f.context);
    // SAFETY: the handle CreateFeature allocated (removed from the registry above, once).
    drop(unsafe { Box::from_raw(h) });
    ngx_result::SUCCESS
}

fn destroy_params(p: *mut NgxParams) -> u32 {
    // the shared GetParameters block outlives every caller (GetParameters hands it out again)
    if !p.is_null() && SHARED_BLOCK.load(std::sync::atomic::Ordering::Acquire) == p as usize {
        return ngx_result::SUCCESS;
    }
    let removed = lock(&PARAMS)
        .as_mut()
        .is_some_and(|s| s.remove(&(p as usize)));
    if !removed {
        return ngx_result::INVALID_PARAMETER;
    }
    // SAFETY: a block `new_params` allocated, out of the registry now (freed once).
    drop(unsafe { Box::from_raw(p) });
    ngx_result::SUCCESS
}

/// The deprecated `GetParameters` block: one per process, never destroyed.
static SHARED_BLOCK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn shared_params() -> *mut NgxParams {
    static SHARED: Mutex<()> = Mutex::new(());
    let _g = lock(&SHARED);
    let cur = SHARED_BLOCK.load(std::sync::atomic::Ordering::Acquire);
    if cur != 0 {
        return cur as *mut NgxParams;
    }
    // null (the block cap reached) is not kept: a later call tries again
    let b = new_params(true);
    SHARED_BLOCK.store(b as usize, std::sync::atomic::Ordering::Release);
    b
}

fn write_params(out: *mut *mut NgxParams, p: *mut NgxParams) -> u32 {
    if out.is_null() || p.is_null() {
        return ngx_result::INVALID_PARAMETER;
    }
    // SAFETY: writable out pointer (non-null).
    unsafe { out.write(p) };
    ngx_result::SUCCESS
}

/// `NVSDK_NGX_FeatureRequirement`'s first two fields.
#[repr(C)]
struct FeatureRequirement {
    supported: u32,
    min_hw_architecture: u32,
}

fn feature_requirements(out: *mut FeatureRequirement) -> u32 {
    if out.is_null() {
        return ngx_result::INVALID_PARAMETER;
    }
    // NVSDK_NGX_FeatureSupportResult: 0 supported, 16 not implemented
    let supported = if ngx_enabled() { 0 } else { 16 };
    // SAFETY: writable out pointer (non-null).
    unsafe {
        (*out).supported = supported;
        (*out).min_hw_architecture = 0;
    }
    ngx_result::SUCCESS
}

macro_rules! ngx_common {
    ($api:ident) => {
        paste_ngx! {$api}
    };
}

/// The entry points both APIs share (parameter blocks, release, requirements, scratch).
macro_rules! paste_ngx {
    (D3D12) => {
        ngx_exports!(
            NVSDK_NGX_D3D12_GetParameters,
            NVSDK_NGX_D3D12_GetCapabilityParameters,
            NVSDK_NGX_D3D12_AllocateParameters,
            NVSDK_NGX_D3D12_DestroyParameters,
            NVSDK_NGX_D3D12_ReleaseFeature,
            NVSDK_NGX_D3D12_GetScratchBufferSize,
            NVSDK_NGX_D3D12_Shutdown,
            NVSDK_NGX_D3D12_Shutdown1,
            NVSDK_NGX_D3D12_GetFeatureRequirements
        );
    };
    (D3D11) => {
        ngx_exports!(
            NVSDK_NGX_D3D11_GetParameters,
            NVSDK_NGX_D3D11_GetCapabilityParameters,
            NVSDK_NGX_D3D11_AllocateParameters,
            NVSDK_NGX_D3D11_DestroyParameters,
            NVSDK_NGX_D3D11_ReleaseFeature,
            NVSDK_NGX_D3D11_GetScratchBufferSize,
            NVSDK_NGX_D3D11_Shutdown,
            NVSDK_NGX_D3D11_Shutdown1,
            NVSDK_NGX_D3D11_GetFeatureRequirements
        );
    };
}

macro_rules! ngx_exports {
    ($get:ident, $caps:ident, $alloc:ident, $destroy:ident, $release:ident, $scratch:ident,
     $shutdown:ident, $shutdown1:ident, $reqs:ident) => {
        #[unsafe(no_mangle)]
        extern "C" fn $get(out: *mut *mut NgxParams) -> u32 {
            write_params(out, shared_params())
        }
        #[unsafe(no_mangle)]
        extern "C" fn $caps(out: *mut *mut NgxParams) -> u32 {
            write_params(out, new_params(true))
        }
        #[unsafe(no_mangle)]
        extern "C" fn $alloc(out: *mut *mut NgxParams) -> u32 {
            write_params(out, new_params(false))
        }
        #[unsafe(no_mangle)]
        extern "C" fn $destroy(p: *mut NgxParams) -> u32 {
            destroy_params(p)
        }
        #[unsafe(no_mangle)]
        extern "C" fn $release(h: *mut Handle) -> u32 {
            release_feature(h)
        }
        #[unsafe(no_mangle)]
        extern "C" fn $scratch(_feature: u32, _p: *const NgxParams, out: *mut usize) -> u32 {
            if out.is_null() {
                return ngx_result::INVALID_PARAMETER;
            }
            // SAFETY: writable out pointer (non-null).
            unsafe { out.write(0) };
            ngx_result::SUCCESS
        }
        #[unsafe(no_mangle)]
        extern "C" fn $shutdown() -> u32 {
            ngx_result::SUCCESS
        }
        #[unsafe(no_mangle)]
        extern "C" fn $shutdown1(_device: *mut c_void) -> u32 {
            ngx_result::SUCCESS
        }
        #[unsafe(no_mangle)]
        extern "C" fn $reqs(
            _adapter: *mut c_void,
            _info: *const c_void,
            out: *mut FeatureRequirement,
        ) -> u32 {
            feature_requirements(out)
        }
    };
}

ngx_common!(D3D12);
ngx_common!(D3D11);

/// `NVSDK_NGX_D3D12_Init`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_Init(
    _app_id: u64,
    _path: *const u16,
    device: *mut c_void,
    _info: *const c_void,
    _version: u32,
) -> u32 {
    if core12(device).is_none() {
        return ngx_result::PLATFORM_ERROR;
    }
    init_result()
}

/// `NVSDK_NGX_D3D12_Init_Ext` (version before the feature info).
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_Init_Ext(
    app_id: u64,
    path: *const u16,
    device: *mut c_void,
    version: u32,
    info: *const c_void,
) -> u32 {
    NVSDK_NGX_D3D12_Init(app_id, path, device, info, version)
}

/// `NVSDK_NGX_D3D12_Init_with_ProjectID`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_Init_with_ProjectID(
    _project: *const c_char,
    _engine: u32,
    _engine_version: *const c_char,
    path: *const u16,
    device: *mut c_void,
    info: *const c_void,
    version: u32,
) -> u32 {
    NVSDK_NGX_D3D12_Init(0, path, device, info, version)
}

/// `NVSDK_NGX_D3D12_Init_ProjectID` (same arguments).
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_Init_ProjectID(
    project: *const c_char,
    engine: u32,
    engine_version: *const c_char,
    path: *const u16,
    device: *mut c_void,
    info: *const c_void,
    version: u32,
) -> u32 {
    NVSDK_NGX_D3D12_Init_with_ProjectID(
        project,
        engine,
        engine_version,
        path,
        device,
        info,
        version,
    )
}

fn list_core(list: *mut c_void) -> Option<Arc<Core>> {
    // SAFETY: as core12.
    let l = unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&list) }?;
    l.cast_object_ref::<D12List>().ok()?.core()
}

/// `NVSDK_NGX_D3D12_CreateFeature`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_CreateFeature(
    list: *mut c_void,
    feature: u32,
    params: *mut NgxParams,
    out: *mut *mut Handle,
) -> u32 {
    let Some(core) = list_core(list) else {
        return ngx_result::PLATFORM_ERROR;
    };
    create_feature(core.gpu.clone(), feature, params, out)
}

/// `NVSDK_NGX_D3D12_EvaluateFeature`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_EvaluateFeature(
    list: *mut c_void,
    h: *const Handle,
    params: *const NgxParams,
    _progress: *const c_void,
) -> u32 {
    let (gpu, context, e) = match evaluate_inputs(h, params) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let res =
        [e.color, e.depth, e.motion, e.exposure, e.reactive, e.output].map(|p| p as *mut c_void);
    if record12(list, &gpu, context, res, &e.dispatch) {
        ngx_result::SUCCESS
    } else {
        ngx_result::INVALID_PARAMETER
    }
}

/// `NVSDK_NGX_D3D12_EvaluateFeature_C` (a C progress callback: unused, as above).
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D12_EvaluateFeature_C(
    list: *mut c_void,
    h: *const Handle,
    params: *const NgxParams,
    progress: *const c_void,
) -> u32 {
    NVSDK_NGX_D3D12_EvaluateFeature(list, h, params, progress)
}

/// `NVSDK_NGX_D3D11_Init`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_Init(
    _app_id: u64,
    _path: *const u16,
    _device: *mut c_void,
    _info: *const c_void,
    _version: u32,
) -> u32 {
    init_result()
}

/// `NVSDK_NGX_D3D11_Init_Ext`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_Init_Ext(
    app_id: u64,
    path: *const u16,
    device: *mut c_void,
    version: u32,
    info: *const c_void,
) -> u32 {
    NVSDK_NGX_D3D11_Init(app_id, path, device, info, version)
}

/// `NVSDK_NGX_D3D11_Init_with_ProjectID`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_Init_with_ProjectID(
    _project: *const c_char,
    _engine: u32,
    _engine_version: *const c_char,
    path: *const u16,
    device: *mut c_void,
    info: *const c_void,
    version: u32,
) -> u32 {
    NVSDK_NGX_D3D11_Init(0, path, device, info, version)
}

/// `NVSDK_NGX_D3D11_Init_ProjectID`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_Init_ProjectID(
    project: *const c_char,
    engine: u32,
    engine_version: *const c_char,
    path: *const u16,
    device: *mut c_void,
    info: *const c_void,
    version: u32,
) -> u32 {
    NVSDK_NGX_D3D11_Init_with_ProjectID(
        project,
        engine,
        engine_version,
        path,
        device,
        info,
        version,
    )
}

/// `NVSDK_NGX_D3D11_CreateFeature`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_CreateFeature(
    ctx: *mut c_void,
    feature: u32,
    params: *mut NgxParams,
    out: *mut *mut Handle,
) -> u32 {
    // SAFETY: a borrowed interface pointer from the game, used within this call.
    let c = unsafe { ID3D11DeviceContext::from_raw_borrowed(&ctx) };
    let Some(c) = c.and_then(|c| c.cast_object_ref::<Context>().ok()) else {
        return ngx_result::PLATFORM_ERROR;
    };
    create_feature(c.gpu.clone(), feature, params, out)
}

/// `NVSDK_NGX_D3D11_EvaluateFeature`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_EvaluateFeature(
    ctx: *mut c_void,
    h: *const Handle,
    params: *const NgxParams,
    _progress: *const c_void,
) -> u32 {
    let (gpu, context, e) = match evaluate_inputs(h, params) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // SAFETY: a borrowed interface pointer from the game, used within this call.
    let Some(c) = (unsafe { ID3D11DeviceContext::from_raw_borrowed(&ctx) }) else {
        return ngx_result::PLATFORM_ERROR;
    };
    let res11 = |p: usize| {
        let raw = p as *mut c_void;
        // SAFETY: a borrowed ID3D11Resource* from the game's parameters (null -> None).
        unsafe { ID3D11Resource::from_raw_borrowed(&raw) }.cloned()
    };
    let res = [e.color, e.depth, e.motion, e.exposure, e.reactive, e.output].map(res11);
    if record_upscale(c, &gpu, context, &res, e.dispatch.wire()) {
        ngx_result::SUCCESS
    } else {
        ngx_result::INVALID_PARAMETER
    }
}

/// `NVSDK_NGX_D3D11_EvaluateFeature_C`.
#[unsafe(no_mangle)]
extern "C" fn NVSDK_NGX_D3D11_EvaluateFeature_C(
    ctx: *mut c_void,
    h: *const Handle,
    params: *const NgxParams,
    progress: *const c_void,
) -> u32 {
    NVSDK_NGX_D3D11_EvaluateFeature(ctx, h, params, progress)
}
