//! vmmate's Vulkan driver interposer (block VKF1, docs/designs/gl43-plan.md §5.1a).
//!
//! win32u.so `dlopen`s this library through CrossOver's `CX_LIBVULKAN` in place of MoltenVK and looks up the
//! six symbols it exports. Three modes:
//! - Fixes-only (default on MoltenVK with `VMMATE_VK_FEATURES` unset): wraps only the minimum calls for the
//!   enabled MoltenVK workarounds — twinning stencil-only views in dynamic rendering, and rewriting
//!   subgroup-elected fragment atomic writes — while every other call returns the driver's own pointer and
//!   `vkCreateDevice` passes through unchanged.
//! - Profile on (`VMMATE_VK_FEATURES` set): also reports the features an app's device check wants, strips them
//!   at `vkCreateDevice`, and checks every graphics pipeline that would use one: proved, or refused with a log
//!   line and a count.
//! - Pure pass-through (no profile and no active fixes, e.g. all fix switches `0` or another driver): both
//!   proc-addr exports are one atomic load and a tail call into the real driver, and every pointer handed out
//!   is the driver's own.
//!
//! Licence class "own": this library links only libc. The LGPL win32u loads it through the Vulkan C API.

pub mod chain;
pub mod dsview;
pub mod elect;
pub mod features;
pub mod pipeline;
pub mod profile;
#[allow(non_upper_case_globals, reason = "SIZE_* keep vk.xml's struct names")]
#[rustfmt::skip]
mod registry;
pub mod spirv;
pub mod vk;

use core::ffi::{CStr, c_char, c_void};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use features::Truth;
use pipeline::{Shader, Verdict};
use profile::{Driver, Fakes, Profile, Refuse};
use vk::*;

type FnCreateInstance =
    unsafe extern "C" fn(*const InstanceCreateInfo, *const c_void, *mut Handle) -> VkResult;
type FnFeatures = unsafe extern "C" fn(Handle, *mut Features);
type FnFeatures2 = unsafe extern "C" fn(Handle, *mut Features2);
type FnProperties2 = unsafe extern "C" fn(Handle, *mut BaseOut);
type FnEnumDevExt =
    unsafe extern "C" fn(Handle, *const c_char, *mut u32, *mut ExtensionProperties) -> VkResult;
type FnCreateDevice =
    unsafe extern "C" fn(Handle, *const DeviceCreateInfo, *const c_void, *mut Handle) -> VkResult;
type FnCreateShaderModule = unsafe extern "C" fn(
    Handle,
    *const ShaderModuleCreateInfo,
    *const c_void,
    *mut u64,
) -> VkResult;
type FnDestroyShaderModule = unsafe extern "C" fn(Handle, u64, *const c_void);
type FnCreateGraphicsPipelines = unsafe extern "C" fn(
    Handle,
    u64,
    u32,
    *const GraphicsPipelineCreateInfo,
    *const c_void,
    *mut u64,
) -> VkResult;
type FnDestroyDevice = unsafe extern "C" fn(Handle, *const c_void);
type FnNegotiate = unsafe extern "C" fn(*mut u32) -> VkResult;

/// The real driver, opened once.
struct Drv {
    handle: usize,
    gipa: GetProcAddr,
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "the loader ICD exports exist off macOS only")
    )]
    negotiate: Option<FnNegotiate>,
    path: String,
}

struct State {
    profile: Profile,
    drv: Option<Drv>,
}

static STATE: OnceLock<State> = OnceLock::new();
/// The driver's `vkGetInstanceProcAddr` / `vkGetDeviceProcAddr` while passing through; 0 otherwise.
static PASS_GIPA: AtomicUsize = AtomicUsize::new(0);
static PASS_GDPA: AtomicUsize = AtomicUsize::new(0);
/// The driver's `vkGetDeviceProcAddr`: exported, or taken from the first instance (a Mesa ICD).
static DRIVER_GDPA: AtomicUsize = AtomicUsize::new(0);
/// Physical-device calls the wrappers use themselves, from the first instance.
static INTERNAL_FEATURES: AtomicUsize = AtomicUsize::new(0);
static INTERNAL_ENUM_EXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
enum Slot {
    CreateInstance,
    Features,
    Features2,
    Features2Khr,
    Properties2,
    Properties2Khr,
    EnumDevExt,
    CreateDevice,
}
const SLOTS_N: usize = 8;
/// The real pointer behind each instance-level wrapper, set once (compare-and-swap).
static SLOTS: [AtomicUsize; SLOTS_N] = [const { AtomicUsize::new(0) }; SLOTS_N];

/// Device-level real pointers, resolved at `vkCreateDevice`.
#[derive(Clone, Copy)]
struct Dev {
    enabled: Fakes,
    reported: Fakes,
    create_sm: usize,
    destroy_sm: usize,
    create_gp: usize,
    create_iv: usize,
    destroy_iv: usize,
    destroy: usize,
}

static DEVICES: Mutex<Option<HashMap<usize, Dev>>> = Mutex::new(None);
static MODULES: Mutex<Option<HashMap<(usize, u64), Shader>>> = Mutex::new(None);
static TRUTHS: Mutex<Option<HashMap<usize, Option<Truth>>>> = Mutex::new(None);
static APP: OnceLock<String> = OnceLock::new();
static LOGGED_ELECTED: AtomicBool = AtomicBool::new(false);
static ELECTED_REWRITTEN: AtomicU64 = AtomicU64::new(0);

static CALLS: AtomicU64 = AtomicU64::new(0);
static CHECKED: AtomicU64 = AtomicU64::new(0);
static PROVED: AtomicU64 = AtomicU64::new(0);
static FIRST: AtomicU64 = AtomicU64::new(0);
static REF_LOGIC: AtomicU64 = AtomicU64::new(0);
static REF_PV: AtomicU64 = AtomicU64::new(0);
static REF_GS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static TEST_DRIVER: OnceLock<(GetProcAddr, Option<GetProcAddr>)> = OnceLock::new();

static LOG_DROPPED: AtomicU64 = AtomicU64::new(0);

/// "vmmate-vkdrv: <line>\n", cut at a character boundary to at most LOG_LINE_MAX bytes.
fn log_line(line: &str) -> String {
    let mut s = String::with_capacity(LOG_LINE_MAX);
    s.push_str("vmmate-vkdrv: ");
    for c in line.chars() {
        if s.len() + c.len_utf8() > LOG_LINE_MAX - 1 {
            break;
        }
        s.push(c);
    }
    s.push('\n');
    s
}

/// A pipe accepts a write of this many bytes whole once poll says it is writable (PIPE_BUF is 512 on
/// macOS, 4096 on Linux).
const LOG_LINE_MAX: usize = 512;
const LOG_WAIT_MS: i32 = 100;

/// One line to stderr (the run's engine.log), never a panic and never a long wait: the line is cut to
/// LOG_LINE_MAX bytes, written only when fd 2 takes it within LOG_WAIT_MS, and otherwise dropped and
/// counted (the summary line says how many). A write error is ignored.
fn log(line: &str) {
    let s = log_line(line);
    let mut p = libc::pollfd {
        fd: 2,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let ready = unsafe { libc::poll(&mut p, 1, LOG_WAIT_MS) } == 1
        && p.revents & libc::POLLOUT != 0
        && p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0;
    if !ready {
        LOG_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: s is s.len() readable bytes; the result (and EPIPE) is ignored on purpose.
    let _ = unsafe { libc::write(2, s.as_ptr().cast(), s.len()) };
}

fn lock<T>(m: &Mutex<Option<T>>) -> std::sync::MutexGuard<'_, Option<T>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A function pointer as the `PFN_vkVoidFunction` the proc-addr calls return.
fn pfn<F: Copy>(f: F) -> Pfn {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: F is a function pointer type (every caller passes one), the same size as the void function.
    Some(unsafe { core::mem::transmute_copy::<F, unsafe extern "C" fn()>(&f) })
}

/// The function at `addr` as type `F`, or None for 0.
///
/// # Safety
/// `addr` is 0 or a function of type `F`.
unsafe fn as_fn<F: Copy>(addr: usize) -> Option<F> {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: caller's contract.
    (addr != 0).then(|| unsafe { core::mem::transmute_copy::<usize, F>(&addr) })
}

fn addr(p: Pfn) -> usize {
    p.map_or(0, |f| f as usize)
}

fn state() -> &'static State {
    STATE.get_or_init(|| {
        let (profile, lines) = profile::from_env(|k| std::env::var(k).ok());
        for l in lines {
            log(&l);
        }
        let drv = open_driver(&profile.driver);
        match &drv {
            Ok(d) => {
                if profile.on() {
                    log(&format!(
                        "driver {}; profile fakes [{}]{}, refused pipelines drawn as {}, provoking vertex {}{}{}{}",
                        d.path,
                        profile.fakes.names(),
                        if profile.hide.any() { format!(" hide [{}]", profile.hide.names()) } else { String::new() },
                        if profile.refuse == Refuse::Discard { "discard" } else { "error" },
                        if profile.pv == profile::PvPolicy::Prove { "prove" } else { "first" },
                        if profile.fakes.has(Fakes::PROVOKING) { "; VK_EXT_graphics_pipeline_library hidden" } else { "" },
                        if profile.fakes.any() { "; VK_EXT_extended_dynamic_state hidden" } else { "" },
                        if profile.fixes.any() { format!("; fixes [{}]", profile.fixes.names()) } else { String::new() },
                    ));
                } else if profile.fixes.any() {
                    log(&format!(
                        "driver {}; fixes [{}]",
                        d.path,
                        profile.fixes.names(),
                    ));
                }
            }
            Err(e) => log(&format!("no Vulkan driver: {e}")),
        }
        let drv = drv.ok();
        if let Some(d) = &drv
            && !profile.active()
            && DRIVER_GDPA.load(Ordering::Acquire) != 0
        {
            PASS_GDPA.store(DRIVER_GDPA.load(Ordering::Acquire), Ordering::Release);
            PASS_GIPA.store(d.gipa as usize, Ordering::Release);
        }
        State { profile, drv }
    })
}

/// Where this library lives (the driver dylibs sit beside it).
fn own_dir() -> Option<String> {
    // SAFETY: an all-zero Dl_info is a valid out-struct.
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: dladdr reads the address of one of our own functions and fills info.
    if unsafe { libc::dladdr(own_dir as *const c_void, &mut info) } == 0 || info.dli_fname.is_null()
    {
        return None;
    }
    // SAFETY: dladdr's file name is a NUL-terminated string.
    let f = unsafe { CStr::from_ptr(info.dli_fname) }
        .to_string_lossy()
        .into_owned();
    f.rfind('/').map(|i| f[..i].to_string())
}

fn dlerror() -> String {
    // SAFETY: dlerror returns null or a NUL-terminated message.
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        return "unknown error".into();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
}

fn sym(handle: usize, name: &CStr) -> usize {
    // SAFETY: handle is a dlopen handle; name is NUL-terminated.
    unsafe { libc::dlsym(handle as *mut c_void, name.as_ptr()) as usize }
}

fn open_driver(d: &Driver) -> Result<Drv, String> {
    #[cfg(test)]
    if let Some(&(gipa, gdpa)) = TEST_DRIVER.get() {
        DRIVER_GDPA.store(gdpa.map_or(0, |g| g as usize), Ordering::Release);
        return Ok(Drv {
            handle: 0,
            gipa,
            negotiate: None,
            path: "test driver".into(),
        });
    }
    let path = match d {
        Driver::Path(p) => p.clone(),
        other => format!(
            "{}/{}",
            own_dir().ok_or("cannot find this library's directory")?,
            other.file()
        ),
    };
    let c = std::ffi::CString::new(path.clone()).map_err(|_| "a NUL in the driver path")?;
    // SAFETY: c is a NUL-terminated path.
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) } as usize;
    if h == 0 {
        return Err(format!("{path}: {}", dlerror()));
    }
    let mut negotiate = None;
    let mut gipa = sym(h, c"vkGetInstanceProcAddr");
    if gipa == 0 {
        // SAFETY: a Mesa ICD's exported negotiate function has this type.
        negotiate =
            unsafe { as_fn::<FnNegotiate>(sym(h, c"vk_icdNegotiateLoaderICDInterfaceVersion")) };
        if let Some(n) = negotiate {
            let mut v = 5u32;
            // SAFETY: the ICD's negotiate takes a pointer to the loader's version.
            unsafe { n(&mut v) };
        }
        gipa = sym(h, c"vk_icdGetInstanceProcAddr");
    }
    // SAFETY: the symbol is the driver's vkGetInstanceProcAddr (or the ICD's, same type).
    let gipa = unsafe { as_fn::<GetProcAddr>(gipa) }
        .ok_or_else(|| format!("{path}: no vkGetInstanceProcAddr"))?;
    DRIVER_GDPA.store(sym(h, c"vkGetDeviceProcAddr"), Ordering::Release);
    Ok(Drv {
        handle: h,
        gipa,
        negotiate,
        path,
    })
}

fn set_slot(s: Slot, real: usize) -> bool {
    match SLOTS[s as usize].compare_exchange(0, real, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(cur) => cur == real,
    }
}

/// # Safety
/// `F` is the type of the call the slot holds.
unsafe fn slot<F: Copy>(s: Slot) -> Option<F> {
    // SAFETY: caller's contract; slots hold only the driver's function of that name.
    unsafe { as_fn::<F>(SLOTS[s as usize].load(Ordering::Acquire)) }
}

fn our_gipa() -> Pfn {
    pfn(vkGetInstanceProcAddr as GetProcAddr)
}

fn our_gdpa() -> Pfn {
    pfn(vkGetDeviceProcAddr as GetProcAddr)
}

/// The instance-level wrapper for `name` with its slot.
fn instance_wrapper(p: &Profile, name: &[u8]) -> Option<(Slot, Pfn)> {
    Some(match name {
        b"vkCreateInstance" => (
            Slot::CreateInstance,
            pfn(create_instance as FnCreateInstance),
        ),
        b"vkGetPhysicalDeviceFeatures" if p.on() => {
            (Slot::Features, pfn(get_features as FnFeatures))
        }
        b"vkGetPhysicalDeviceFeatures2" if p.on() => {
            (Slot::Features2, pfn(get_features2 as FnFeatures2))
        }
        b"vkGetPhysicalDeviceFeatures2KHR" if p.on() => {
            (Slot::Features2Khr, pfn(get_features2_khr as FnFeatures2))
        }
        b"vkGetPhysicalDeviceProperties2" if p.on() => {
            (Slot::Properties2, pfn(get_properties2 as FnProperties2))
        }
        b"vkGetPhysicalDeviceProperties2KHR" if p.on() => (
            Slot::Properties2Khr,
            pfn(get_properties2_khr as FnProperties2),
        ),
        b"vkEnumerateDeviceExtensionProperties" if p.on() => {
            (Slot::EnumDevExt, pfn(enum_dev_ext as FnEnumDevExt))
        }
        b"vkCreateDevice" if p.on() || p.fixes.stencil_views || p.fixes.elected_writes => {
            (Slot::CreateDevice, pfn(create_device as FnCreateDevice))
        }
        _ => return None,
    })
}

fn device_wrapper(p: &Profile, name: &[u8], real: Pfn) -> Pfn {
    match name {
        b"vkCreateShaderModule" if p.on() || p.fixes.elected_writes => {
            pfn(create_shader_module as FnCreateShaderModule)
        }
        b"vkDestroyShaderModule" if p.on() => pfn(destroy_shader_module as FnDestroyShaderModule),
        b"vkCreateGraphicsPipelines" if p.on() => {
            pfn(create_graphics_pipelines as FnCreateGraphicsPipelines)
        }
        b"vkCreateImageView" if p.fixes.stencil_views => {
            pfn(dsview::create_image_view as dsview::FnCreateImageView)
        }
        b"vkDestroyImageView" if p.fixes.stencil_views => {
            pfn(dsview::destroy_image_view as dsview::FnDestroyImageView)
        }
        b"vkCmdBeginRendering" if p.fixes.stencil_views => {
            dsview::wrap_begin_rendering(false, addr(real))
        }
        b"vkCmdBeginRenderingKHR" if p.fixes.stencil_views => {
            dsview::wrap_begin_rendering(true, addr(real))
        }
        b"vkDestroyDevice" if p.on() || p.fixes.stencil_views || p.fixes.elected_writes => {
            pfn(destroy_device as FnDestroyDevice)
        }
        _ => None,
    }
}

/// `vkGetInstanceProcAddr` as win32u calls it.
///
/// # Safety
/// The Vulkan contract: `name` is a NUL-terminated string, `instance` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkGetInstanceProcAddr(instance: Handle, name: *const c_char) -> Pfn {
    let g = PASS_GIPA.load(Ordering::Acquire);
    if g != 0 {
        // SAFETY: g is the driver's vkGetInstanceProcAddr, stored once by state().
        return unsafe { core::mem::transmute::<usize, GetProcAddr>(g)(instance, name) };
    }
    // SAFETY: the caller's contract, passed on.
    unsafe { gipa_slow(instance, name) }
}

/// Without a driver, win32u still calls these two from `vkGetInstanceProcAddr(NULL, …)` with no null
/// check (CrossOver's vulkan.c:3036-3045): they fail, so the process has no Vulkan instead of a crash.
unsafe extern "C" fn no_driver_create_instance(
    _: *const InstanceCreateInfo,
    _: *const c_void,
    _: *mut Handle,
) -> VkResult {
    ERROR_INITIALIZATION_FAILED
}

unsafe extern "C" fn no_driver_enum_instance_ext(
    _: *const c_char,
    count: *mut u32,
    _: *mut ExtensionProperties,
) -> VkResult {
    if !count.is_null() {
        // SAFETY: the caller's count out-pointer.
        unsafe { *count = 0 };
    }
    ERROR_INITIALIZATION_FAILED
}

type FnEnumInstanceExt =
    unsafe extern "C" fn(*const c_char, *mut u32, *mut ExtensionProperties) -> VkResult;

unsafe fn gipa_slow(instance: Handle, name: *const c_char) -> Pfn {
    let st = state();
    if name.is_null() {
        return None;
    }
    let Some(d) = st.drv.as_ref() else {
        // SAFETY: the caller's NUL-terminated name.
        return match unsafe { CStr::from_ptr(name) }.to_bytes() {
            b"vkCreateInstance" => pfn(no_driver_create_instance as FnCreateInstance),
            b"vkEnumerateInstanceExtensionProperties" => {
                pfn(no_driver_enum_instance_ext as FnEnumInstanceExt)
            }
            _ => None,
        };
    };
    // SAFETY: the caller's NUL-terminated name.
    let n = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: the caller's contract, passed on.
    let real = unsafe { (d.gipa)(instance, name) };
    let capture = DRIVER_GDPA.load(Ordering::Acquire) == 0;
    if !st.profile.active() && !capture {
        return real;
    }
    match n {
        b"vkGetInstanceProcAddr" => return real.and(our_gipa()),
        b"vkGetDeviceProcAddr" => return real.and(our_gdpa()),
        _ => {}
    }
    if !st.profile.active() {
        if n == b"vkCreateInstance" && real.is_some() && set_slot(Slot::CreateInstance, addr(real))
        {
            return pfn(create_instance as FnCreateInstance);
        }
        return real;
    }
    real?;
    if let Some((s, w)) = instance_wrapper(&st.profile, n) {
        if set_slot(s, addr(real)) {
            return w;
        }
        log(&format!(
            "{}: a second instance has another driver entry point; it sees the driver's own answers",
            String::from_utf8_lossy(n)
        ));
        return real;
    }
    device_wrapper(&st.profile, n, real).or(real)
}

/// `vkGetDeviceProcAddr` as win32u calls it.
///
/// # Safety
/// The Vulkan contract: `name` is a NUL-terminated string, `device` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkGetDeviceProcAddr(device: Handle, name: *const c_char) -> Pfn {
    let g = PASS_GDPA.load(Ordering::Acquire);
    if g != 0 {
        // SAFETY: g is the driver's vkGetDeviceProcAddr, stored once by state().
        return unsafe { core::mem::transmute::<usize, GetProcAddr>(g)(device, name) };
    }
    let st = state();
    // SAFETY: DRIVER_GDPA holds only the driver's vkGetDeviceProcAddr.
    let g = unsafe { as_fn::<GetProcAddr>(DRIVER_GDPA.load(Ordering::Acquire)) }?;
    // SAFETY: the caller's contract, passed on.
    let real = unsafe { g(device, name) };
    if !st.profile.active() || name.is_null() {
        return real;
    }
    // SAFETY: the caller's NUL-terminated name.
    let n = unsafe { CStr::from_ptr(name) }.to_bytes();
    if n == b"vkGetDeviceProcAddr" {
        return real.and(our_gdpa());
    }
    real?;
    device_wrapper(&st.profile, n, real).or(real)
}

unsafe extern "C" fn create_instance(
    info: *const InstanceCreateInfo,
    alloc: *const c_void,
    out: *mut Handle,
) -> VkResult {
    // SAFETY: the slot holds the driver's vkCreateInstance.
    let Some(real) = (unsafe { slot::<FnCreateInstance>(Slot::CreateInstance) }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the app's create info and its application info, when present, are valid.
    unsafe {
        if !info.is_null() && !(*info).app_info.is_null() && !(*(*info).app_info).app_name.is_null()
        {
            let s = CStr::from_ptr((*(*info).app_info).app_name).to_string_lossy();
            let s: String = s.chars().take(64).flat_map(char::escape_debug).collect();
            let _ = APP.set(s);
        }
    }
    // SAFETY: the app's arguments, passed on.
    let r = unsafe { real(info, alloc, out) };
    if r != SUCCESS || out.is_null() {
        return r;
    }
    // SAFETY: the driver wrote the new instance.
    let inst = unsafe { *out };
    let Some(d) = state().drv.as_ref() else {
        return r;
    };
    // SAFETY: the driver's own lookups on its own new instance.
    unsafe {
        let _ = INTERNAL_FEATURES.compare_exchange(
            0,
            addr((d.gipa)(inst, c"vkGetPhysicalDeviceFeatures".as_ptr())),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = INTERNAL_ENUM_EXT.compare_exchange(
            0,
            addr((d.gipa)(
                inst,
                c"vkEnumerateDeviceExtensionProperties".as_ptr(),
            )),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = DRIVER_GDPA.compare_exchange(
            0,
            addr((d.gipa)(inst, c"vkGetDeviceProcAddr".as_ptr())),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    r
}

/// The driver's device extensions (two-call idiom, a few retries).
unsafe fn driver_extensions(real: FnEnumDevExt, pd: Handle) -> Option<Vec<ExtensionProperties>> {
    for _ in 0..4 {
        let mut n = 0u32;
        // SAFETY: the count query.
        if unsafe { real(pd, core::ptr::null(), &mut n, core::ptr::null_mut()) } != SUCCESS
            || n > 4096
        {
            return None;
        }
        let mut v = vec![
            ExtensionProperties {
                name: [0; MAX_EXTENSION_NAME],
                spec_version: 0
            };
            n as usize
        ];
        // SAFETY: v holds n entries.
        match unsafe { real(pd, core::ptr::null(), &mut n, v.as_mut_ptr()) } {
            SUCCESS => {
                v.truncate(n as usize);
                return Some(v);
            }
            INCOMPLETE => continue,
            _ => return None,
        }
    }
    None
}

/// What the driver really offers on `pd` (after the test-only hide); None when it cannot be asked.
fn truth(pd: Handle) -> Option<Truth> {
    if let Some(t) = lock(&TRUTHS)
        .get_or_insert_with(HashMap::new)
        .get(&(pd as usize))
    {
        return *t;
    }
    let hide = state().profile.hide;
    // SAFETY: the internal slots hold the driver's own functions of these types.
    let t = unsafe {
        let gf = as_fn::<FnFeatures>(INTERNAL_FEATURES.load(Ordering::Acquire));
        let ge = as_fn::<FnEnumDevExt>(INTERNAL_ENUM_EXT.load(Ordering::Acquire));
        match (gf, ge) {
            (Some(gf), Some(ge)) => {
                let mut f = Features([0; FEATURE_COUNT]);
                gf(pd, &mut f);
                features::report_features(&mut f, hide, Fakes::NONE);
                driver_extensions(ge, pd).map(|e| Truth {
                    features: f,
                    has_pv_ext: features::has_pv_ext(&e, hide),
                })
            }
            _ => None,
        }
    };
    if t.is_none() {
        log("cannot ask the driver for its features: nothing is faked on this device");
    }
    lock(&TRUTHS)
        .get_or_insert_with(HashMap::new)
        .insert(pd as usize, t);
    t
}

fn fakes_for(pd: Handle) -> Fakes {
    truth(pd).map_or(Fakes::NONE, |t| t.fakes(state().profile.fakes))
}

unsafe extern "C" fn get_features(pd: Handle, out: *mut Features) {
    // SAFETY: the slot holds the driver's vkGetPhysicalDeviceFeatures.
    let Some(real) = (unsafe { slot::<FnFeatures>(Slot::Features) }) else {
        return;
    };
    // SAFETY: the app's arguments, passed on.
    unsafe { real(pd, out) };
    if !out.is_null() {
        // SAFETY: the app's out-struct, just filled.
        features::report_features(unsafe { &mut *out }, state().profile.hide, fakes_for(pd));
    }
}

unsafe fn features2(s: Slot, pd: Handle, out: *mut Features2) {
    // SAFETY: the slot holds the driver's vkGetPhysicalDeviceFeatures2(KHR).
    let Some(real) = (unsafe { slot::<FnFeatures2>(s) }) else {
        return;
    };
    // SAFETY: the app's arguments, passed on.
    unsafe { real(pd, out) };
    if !out.is_null() {
        // SAFETY: the app's out-chain, just filled.
        unsafe { features::report_features2(out, state().profile.hide, fakes_for(pd)) };
    }
}

unsafe extern "C" fn get_features2(pd: Handle, out: *mut Features2) {
    // SAFETY: passed on.
    unsafe { features2(Slot::Features2, pd, out) }
}

unsafe extern "C" fn get_features2_khr(pd: Handle, out: *mut Features2) {
    // SAFETY: passed on.
    unsafe { features2(Slot::Features2Khr, pd, out) }
}

unsafe fn properties2(s: Slot, pd: Handle, out: *mut BaseOut) {
    // SAFETY: the slot holds the driver's vkGetPhysicalDeviceProperties2(KHR).
    let Some(real) = (unsafe { slot::<FnProperties2>(s) }) else {
        return;
    };
    // SAFETY: the app's arguments, passed on.
    unsafe { real(pd, out) };
    if !out.is_null() {
        // SAFETY: the app's VkPhysicalDeviceProperties2 starts with a VkBaseOutStructure header.
        unsafe { features::report_properties2_chain((*out).p_next.cast(), fakes_for(pd)) };
    }
}

unsafe extern "C" fn get_properties2(pd: Handle, out: *mut BaseOut) {
    // SAFETY: passed on.
    unsafe { properties2(Slot::Properties2, pd, out) }
}

unsafe extern "C" fn get_properties2_khr(pd: Handle, out: *mut BaseOut) {
    // SAFETY: passed on.
    unsafe { properties2(Slot::Properties2Khr, pd, out) }
}

unsafe extern "C" fn enum_dev_ext(
    pd: Handle,
    layer: *const c_char,
    count: *mut u32,
    props: *mut ExtensionProperties,
) -> VkResult {
    // SAFETY: the slot holds the driver's vkEnumerateDeviceExtensionProperties.
    let Some(real) = (unsafe { slot::<FnEnumDevExt>(Slot::EnumDevExt) }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    let p = &state().profile;
    let fakes = fakes_for(pd);
    if !layer.is_null() || count.is_null() || (!fakes.any() && !p.hide.has(Fakes::PROVOKING)) {
        // SAFETY: the app's arguments, passed on.
        return unsafe { real(pd, layer, count, props) };
    }
    // SAFETY: the driver's own call.
    let Some(list) = (unsafe { driver_extensions(real, pd) }) else {
        // SAFETY: as above.
        return unsafe { real(pd, layer, count, props) };
    };
    let shown = features::report_extensions(&list, p.hide, fakes);
    // SAFETY: the app's count and array of *count entries (Vulkan's two-call idiom).
    unsafe {
        if props.is_null() {
            *count = shown.len() as u32;
            return SUCCESS;
        }
        let n = (*count as usize).min(shown.len());
        core::ptr::copy_nonoverlapping(shown.as_ptr(), props, n);
        *count = n as u32;
        if n < shown.len() { INCOMPLETE } else { SUCCESS }
    }
}

unsafe extern "C" fn create_device(
    pd: Handle,
    info: *const DeviceCreateInfo,
    alloc: *const c_void,
    out: *mut Handle,
) -> VkResult {
    // SAFETY: the slot holds the driver's vkCreateDevice.
    let Some(real) = (unsafe { slot::<FnCreateDevice>(Slot::CreateDevice) }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    let p = &state().profile;
    if !p.on() {
        // SAFETY: the app's arguments, passed on unchanged.
        let r = unsafe { real(pd, info, alloc, out) };
        if r != SUCCESS || out.is_null() {
            return r;
        }
        // SAFETY: the driver wrote the device.
        let device = unsafe { *out };
        // SAFETY: DRIVER_GDPA holds only the driver's vkGetDeviceProcAddr.
        let gdpa = unsafe { as_fn::<GetProcAddr>(DRIVER_GDPA.load(Ordering::Acquire)) };
        // SAFETY: the driver's own lookups on its own new device.
        let look = |n: &CStr| gdpa.map_or(0, |g| addr(unsafe { g(device, n.as_ptr()) }));
        let dev = Dev {
            enabled: Fakes::NONE,
            reported: Fakes::NONE,
            create_sm: look(c"vkCreateShaderModule"),
            destroy_sm: 0,
            create_gp: 0,
            create_iv: look(c"vkCreateImageView"),
            destroy_iv: look(c"vkDestroyImageView"),
            destroy: look(c"vkDestroyDevice"),
        };
        lock(&DEVICES)
            .get_or_insert_with(HashMap::new)
            .insert(device as usize, dev);
        return r;
    }
    let t = truth(pd);
    let reported = t.map_or(Fakes::NONE, |t| t.fakes(p.fakes));
    // With stencil_views or elected_writes on, the device is recorded even without a fake:
    // dsview.rs needs it for twin views, and create_shader_module / destroy_device use its real pointers.
    if info.is_null()
        || (!reported.any() && !p.hide.any() && !p.fixes.stencil_views && !p.fixes.elected_writes)
    {
        // SAFETY: the app's arguments, passed on.
        return unsafe { real(pd, info, alloc, out) };
    }
    // SAFETY: the app's valid create info.
    let rw = match unsafe {
        features::rewrite_device(&*info, p.hide, reported, t.is_some_and(|t| t.has_pv_ext))
    } {
        Ok(rw) => rw,
        Err(e) => {
            log(&format!(
                "vkCreateDevice refused for app \"{}\": {e}",
                app()
            ));
            return ERROR_INITIALIZATION_FAILED;
        }
    };
    // SAFETY: our rewritten copy, valid for this call; the app's alloc and out.
    let r = unsafe { real(pd, &rw.info, alloc, out) };
    if r != SUCCESS || out.is_null() {
        return r;
    }
    // SAFETY: the driver wrote the device.
    let device = unsafe { *out };
    // SAFETY: DRIVER_GDPA holds only the driver's vkGetDeviceProcAddr.
    let gdpa = unsafe { as_fn::<GetProcAddr>(DRIVER_GDPA.load(Ordering::Acquire)) };
    // SAFETY: the driver's own lookups on its own new device.
    let look = |n: &CStr| gdpa.map_or(0, |g| addr(unsafe { g(device, n.as_ptr()) }));
    let dev = Dev {
        enabled: rw.enabled,
        reported,
        create_sm: look(c"vkCreateShaderModule"),
        destroy_sm: look(c"vkDestroyShaderModule"),
        create_gp: look(c"vkCreateGraphicsPipelines"),
        create_iv: look(c"vkCreateImageView"),
        destroy_iv: look(c"vkDestroyImageView"),
        destroy: look(c"vkDestroyDevice"),
    };
    lock(&DEVICES)
        .get_or_insert_with(HashMap::new)
        .insert(device as usize, dev);
    log(&format!(
        "device for app \"{}\": reported [{}], enabled by the app [{}]",
        app(),
        reported.names(),
        rw.enabled.names()
    ));
    r
}

fn app() -> &'static str {
    APP.get().map_or("?", |s| s.as_str())
}

fn dev_of(device: Handle) -> Option<Dev> {
    lock(&DEVICES).as_ref()?.get(&(device as usize)).copied()
}

/// A device call's real pointer: from the device's record, or looked up now.
fn device_real(device: Handle, recorded: Option<usize>, name: &CStr) -> usize {
    if let Some(a) = recorded.filter(|&a| a != 0) {
        return a;
    }
    // SAFETY: DRIVER_GDPA holds only the driver's vkGetDeviceProcAddr; device is the app's.
    unsafe { as_fn::<GetProcAddr>(DRIVER_GDPA.load(Ordering::Acquire)) }
        .map_or(0, |g| addr(unsafe { g(device, name.as_ptr()) }))
}

unsafe extern "C" fn create_shader_module(
    device: Handle,
    info: *const ShaderModuleCreateInfo,
    alloc: *const c_void,
    out: *mut u64,
) -> VkResult {
    let dev = dev_of(device);
    // SAFETY: the driver's vkCreateShaderModule.
    let Some(real) = (unsafe {
        as_fn::<FnCreateShaderModule>(device_real(
            device,
            dev.map(|d| d.create_sm),
            c"vkCreateShaderModule",
        ))
    }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    let p = &state().profile;
    let mut app_words = None;
    let r = if p.fixes.elected_writes && !info.is_null() && !out.is_null() {
        // SAFETY: info is non-null; the app's create info has code_size bytes at code
        // (spirv::words rejects null, non-multiple-of-4 and oversized buffers safely).
        let words = unsafe { spirv::words((*info).code, (*info).code_size) };
        let rewritten = words.as_ref().ok().and_then(|w| elect::rewrite(w));
        app_words = Some(words);
        if let Some(new_words) = rewritten {
            // SAFETY: info is non-null (checked above).
            let orig = unsafe { &*info };
            let rw_info = ShaderModuleCreateInfo {
                s_type: orig.s_type,
                p_next: orig.p_next,
                flags: orig.flags,
                code_size: core::mem::size_of_val(new_words.as_slice()),
                code: new_words.as_ptr(),
            };
            // SAFETY: rw_info points at new_words (alive for this call) and keeps orig's pNext and flags.
            let rr = unsafe { real(device, &rw_info, alloc, out) };
            if rr == SUCCESS {
                ELECTED_REWRITTEN.fetch_add(1, Ordering::Relaxed);
                if !LOGGED_ELECTED.swap(true, Ordering::Relaxed) {
                    log(concat!(
                        "fragment shader with one elected writer per subgroup: ",
                        "every pixel writes (MoltenVK loses a helper pixel's write)",
                    ));
                }
                rr
            } else {
                // SAFETY: the driver rejected the rewritten words; retry with the app's own arguments.
                unsafe { real(device, info, alloc, out) }
            }
        } else {
            // SAFETY: the app's arguments, passed on.
            unsafe { real(device, info, alloc, out) }
        }
    } else {
        // SAFETY: the app's arguments, passed on.
        unsafe { real(device, info, alloc, out) }
    };
    let Some(dev) = dev else { return r };
    if r != SUCCESS || info.is_null() || out.is_null() || !p.on() || !dev.enabled.any() {
        return r;
    }
    let words = app_words.unwrap_or_else(|| {
        // SAFETY: the app's valid create info: code_size bytes of code.
        unsafe { spirv::words((*info).code, (*info).code_size) }
    });
    let hash = words.as_ref().map_or(0, |w| {
        // SAFETY: plain u32 words viewed as bytes.
        spirv::fnv1a(unsafe { core::slice::from_raw_parts(w.as_ptr().cast::<u8>(), w.len() * 4) })
    });
    let summary = if dev.enabled.has(Fakes::PROVOKING) {
        words.and_then(|w| spirv::summarize(&w))
    } else {
        Err("not analysed (no provoking-vertex fake on this device)".into())
    };
    // SAFETY: the driver wrote the module handle.
    let module = unsafe { *out };
    lock(&MODULES).get_or_insert_with(HashMap::new).insert(
        (device as usize, module),
        Shader {
            hash,
            summary: Arc::new(summary),
        },
    );
    r
}

unsafe extern "C" fn destroy_shader_module(device: Handle, module: u64, alloc: *const c_void) {
    let dev = dev_of(device);
    if dev.is_some()
        && let Some(m) = lock(&MODULES).as_mut()
    {
        m.remove(&(device as usize, module));
    }
    // SAFETY: the driver's vkDestroyShaderModule.
    if let Some(real) = unsafe {
        as_fn::<FnDestroyShaderModule>(device_real(
            device,
            dev.map(|d| d.destroy_sm),
            c"vkDestroyShaderModule",
        ))
    } {
        // SAFETY: the app's arguments, passed on.
        unsafe { real(device, module, alloc) };
    }
}

fn refusals() -> String {
    let (a, b, c) = (
        REF_LOGIC.load(Ordering::Relaxed),
        REF_PV.load(Ordering::Relaxed),
        REF_GS.load(Ordering::Relaxed),
    );
    format!(
        "{} (logic_op {a} provoking_vertex {b} geometry_shader {c})",
        a + b + c
    )
}

fn hash_name(h: Option<u64>) -> String {
    h.map_or_else(|| "-".into(), |h| format!("{h:016x}"))
}

/// The first 50 of each kind print in full, then every 1000th.
fn loud(n: u64) -> bool {
    n <= 50 || n.is_multiple_of(1000)
}

unsafe extern "C" fn create_graphics_pipelines(
    device: Handle,
    cache: u64,
    count: u32,
    infos: *const GraphicsPipelineCreateInfo,
    alloc: *const c_void,
    out: *mut u64,
) -> VkResult {
    let dev = dev_of(device);
    // SAFETY: the driver's vkCreateGraphicsPipelines.
    let Some(real) = (unsafe {
        as_fn::<FnCreateGraphicsPipelines>(device_real(
            device,
            dev.map(|d| d.create_gp),
            c"vkCreateGraphicsPipelines",
        ))
    }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    let Some(dev) = dev.filter(|d| d.enabled.any()) else {
        // SAFETY: the app's arguments, passed on.
        return unsafe { real(device, cache, count, infos, alloc, out) };
    };
    if count == 0 || count > 65536 || infos.is_null() || out.is_null() {
        // SAFETY: as above.
        return unsafe { real(device, cache, count, infos, alloc, out) };
    }
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: the app's array of count create infos.
    let list = unsafe { core::slice::from_raw_parts(infos, count as usize) };
    let p = &state().profile;
    let lookup = |s: &ShaderStage| -> Option<Shader> {
        if s.module != 0 {
            lock(&MODULES)
                .as_ref()?
                .get(&(device as usize, s.module))
                .cloned()
        } else {
            // SAFETY: the app's valid stage.
            unsafe { pipeline::inline_shader(s) }
        }
    };
    let mut sent: Vec<pipeline::Rewritten> = Vec::with_capacity(list.len());
    let mut created: Vec<bool> = Vec::with_capacity(list.len());
    for (i, info) in list.iter().enumerate() {
        // SAFETY: the app's valid create info.
        let c = unsafe { pipeline::check(info, dev.enabled, p.pv, &lookup) };
        CHECKED.fetch_add(1, Ordering::Relaxed);
        let what = format!(
            "app \"{}\" pid {}: vkCreateGraphicsPipelines #{call} pipeline {}/{} (vert {} frag {}, {})",
            app(),
            std::process::id(),
            i + 1,
            list.len(),
            hash_name(c.vert),
            hash_name(c.frag),
            pipeline::topology_name(c.topology)
        );
        let refused = match &c.verdict {
            Verdict::Clean => None,
            Verdict::Proved(_) => {
                PROVED.fetch_add(1, Ordering::Relaxed);
                None
            }
            Verdict::First(why) => {
                let n = FIRST.fetch_add(1, Ordering::Relaxed) + 1;
                if loud(n) {
                    log(&format!(
                        "provoking_vertex_first {what}: {why}; drawn with the first vertex; first {n}"
                    ));
                }
                None
            }
            Verdict::Refused(f, why) => Some((*f, why.clone())),
        };
        let discard = refused.is_some() && p.refuse == Refuse::Discard;
        // SAFETY: the app's valid create info; the rewrite borrows it for this call only.
        let rw = unsafe { pipeline::rewrite(info, c.strip_pv, discard) };
        let (rw, refused) = match (rw, refused) {
            (Ok(Some(rw)), None) => (Some(rw), None),
            (Ok(Some(rw)), Some(r)) if discard => (Some(rw), Some((r, "discard"))),
            (Ok(Some(_)), Some(r)) => (None, Some((r, "error"))),
            (Ok(None), Some(r)) => (
                None,
                Some((r, "error (no static rasterization state to discard)")),
            ),
            (Err(e), r) => {
                let f = r.map_or(Fakes::PROVOKING, |r| r.0);
                (
                    None,
                    Some((
                        (f, format!("its rasterization chain cannot be copied: {e}")),
                        "error",
                    )),
                )
            }
            (Ok(None), None) => (
                None,
                Some(((Fakes::PROVOKING, "no rasterization state".into()), "error")),
            ),
        };
        if let Some(((f, why), drawn)) = refused {
            let counter = if f.has(Fakes::LOGIC_OP) {
                &REF_LOGIC
            } else if f.has(Fakes::GEOMETRY) {
                &REF_GS
            } else {
                &REF_PV
            };
            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
            if loud(n) {
                log(&format!(
                    "refused {} {what}: {why}; drawn as {drawn}; refusals {}",
                    f.names(),
                    refusals()
                ));
            }
        }
        created.push(rw.is_some());
        if let Some(rw) = rw {
            sent.push(rw);
        }
    }
    let mut infos2: Vec<GraphicsPipelineCreateInfo> = sent.iter().map(|r| r.info).collect();
    if infos2.len() == list.len() {
        // SAFETY: our rewritten copies (alive in sent) and the app's cache, alloc and out array.
        return unsafe { real(device, cache, count, infos2.as_ptr(), alloc, out) };
    }
    for i in &mut infos2 {
        if i.flags & 0x4 != 0 {
            i.flags &= !0x4;
            i.base_pipeline = 0;
            i.base_index = -1;
        }
    }
    let mut handles = vec![0u64; infos2.len()];
    let r = if infos2.is_empty() {
        SUCCESS
    } else {
        // SAFETY: as above, into our own handle array.
        unsafe {
            real(
                device,
                cache,
                infos2.len() as u32,
                infos2.as_ptr(),
                alloc,
                handles.as_mut_ptr(),
            )
        }
    };
    let mut h = handles.into_iter();
    for (i, made) in created.iter().enumerate() {
        // SAFETY: the app's out array of count handles.
        unsafe { *out.add(i) = if *made { h.next().unwrap_or(0) } else { 0 } };
    }
    if r < 0 { r } else { ERROR_FEATURE_NOT_PRESENT }
}

unsafe extern "C" fn destroy_device(device: Handle, alloc: *const c_void) {
    let dev = lock(&DEVICES)
        .as_mut()
        .and_then(|m| m.remove(&(device as usize)));
    if let Some(d) = dev {
        dsview::on_destroy_device(device, d.destroy_iv, alloc);
        if let Some(m) = lock(&MODULES).as_mut() {
            m.retain(|k, _| k.0 != device as usize);
        }
        let twins = dsview::twins_created();
        let elected = ELECTED_REWRITTEN.load(Ordering::Relaxed);
        let dropped = match LOG_DROPPED.load(Ordering::Relaxed) {
            0 => String::new(),
            n => format!("; log lines dropped {n}"),
        };
        if state().profile.on() {
            log(&(format!(
                "summary app \"{}\": fakes [{}] enabled [{}]; pipelines {}; provoking vertex proved {}, first {}; refused {}; stencil-only attachment views {twins}; elected-writer fragment shaders {elected}",
                app(),
                d.reported.names(),
                d.enabled.names(),
                CHECKED.load(Ordering::Relaxed),
                PROVED.load(Ordering::Relaxed),
                FIRST.load(Ordering::Relaxed),
                refusals(),
            ) + &dropped));
        } else if twins > 0 || elected > 0 {
            log(&(format!(
                "summary app \"{}\": stencil-only attachment views {twins}; elected-writer fragment shaders {elected}",
                app(),
            ) + &dropped));
        }
    }
    // SAFETY: the driver's vkDestroyDevice.
    if let Some(real) = unsafe {
        as_fn::<FnDestroyDevice>(device_real(
            device,
            dev.map(|d| d.destroy),
            c"vkDestroyDevice",
        ))
    } {
        // SAFETY: the app's arguments, passed on.
        unsafe { real(device, alloc) };
    }
}

/// A driver symbol for the forwarding exports, looked up once (1 = absent).
fn extra(cache: &AtomicUsize, name: &CStr) -> usize {
    let v = cache.load(Ordering::Acquire);
    if v != 0 {
        return if v == 1 { 0 } else { v };
    }
    let a = state()
        .drv
        .as_ref()
        .filter(|d| d.handle != 0)
        .map_or(0, |d| sym(d.handle, name));
    cache.store(if a == 0 { 1 } else { a }, Ordering::Release);
    a
}

static X_METAL_SURFACE: AtomicUsize = AtomicUsize::new(0);
static X_TEXTURE: AtomicUsize = AtomicUsize::new(0);
static X_QUEUE: AtomicUsize = AtomicUsize::new(0);
static X_CONFIG: AtomicUsize = AtomicUsize::new(0);

/// Forwarded to the driver (winemac.drv looks it up on the driver handle).
///
/// # Safety
/// The Vulkan contract for `vkCreateMetalSurfaceEXT`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkCreateMetalSurfaceEXT(
    instance: Handle,
    info: *const c_void,
    alloc: *const c_void,
    surface: *mut u64,
) -> VkResult {
    type F = unsafe extern "C" fn(Handle, *const c_void, *const c_void, *mut u64) -> VkResult;
    let mut a = extra(&X_METAL_SURFACE, c"vkCreateMetalSurfaceEXT");
    if a == 0
        && let Some(d) = state().drv.as_ref()
    {
        // SAFETY: the driver's own lookup.
        a = addr(unsafe { (d.gipa)(instance, c"vkCreateMetalSurfaceEXT".as_ptr()) });
    }
    // SAFETY: the driver's vkCreateMetalSurfaceEXT.
    match unsafe { as_fn::<F>(a) } {
        // SAFETY: the caller's arguments, passed on.
        Some(f) => unsafe { f(instance, info, alloc, surface) },
        None => {
            if !surface.is_null() {
                // SAFETY: the caller's out handle.
                unsafe { *surface = 0 };
            }
            ERROR_FEATURE_NOT_PRESENT
        }
    }
}

/// MoltenVK's `vkGetMTLTextureMVK` (the layer feed, engine patch 0184), or a null texture.
///
/// # Safety
/// MoltenVK's contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkGetMTLTextureMVK(image: u64, texture: *mut *mut c_void) {
    type F = unsafe extern "C" fn(u64, *mut *mut c_void);
    // SAFETY: the driver's function of that name.
    match unsafe { as_fn::<F>(extra(&X_TEXTURE, c"vkGetMTLTextureMVK")) } {
        // SAFETY: passed on.
        Some(f) => unsafe { f(image, texture) },
        None if !texture.is_null() => {
            // SAFETY: the caller's out pointer.
            unsafe { *texture = core::ptr::null_mut() }
        }
        None => {}
    }
}

/// MoltenVK's `vkGetMTLCommandQueueMVK`, or a null queue.
///
/// # Safety
/// MoltenVK's contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkGetMTLCommandQueueMVK(queue: Handle, mtl: *mut *mut c_void) {
    type F = unsafe extern "C" fn(Handle, *mut *mut c_void);
    // SAFETY: the driver's function of that name.
    match unsafe { as_fn::<F>(extra(&X_QUEUE, c"vkGetMTLCommandQueueMVK")) } {
        // SAFETY: passed on.
        Some(f) => unsafe { f(queue, mtl) },
        None if !mtl.is_null() => {
            // SAFETY: the caller's out pointer.
            unsafe { *mtl = core::ptr::null_mut() }
        }
        None => {}
    }
}

/// MoltenVK's `vkGetMoltenVKConfigurationMVK`; without it, `VK_ERROR_FEATURE_NOT_PRESENT` (the layer feed
/// stays off).
///
/// # Safety
/// MoltenVK's contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vkGetMoltenVKConfigurationMVK(
    instance: Handle,
    config: *mut c_void,
    size: *mut usize,
) -> VkResult {
    type F = unsafe extern "C" fn(Handle, *mut c_void, *mut usize) -> VkResult;
    // SAFETY: the driver's function of that name.
    match unsafe { as_fn::<F>(extra(&X_CONFIG, c"vkGetMoltenVKConfigurationMVK")) } {
        // SAFETY: passed on.
        Some(f) => unsafe { f(instance, config, size) },
        None => ERROR_FEATURE_NOT_PRESENT,
    }
}

/// Off macOS only: the Vulkan loader's ICD entry points, so a Linux test runs a real app (Blender under
/// Wine) through this library in front of lavapipe (`VK_DRIVER_FILES` naming a manifest for it).
#[cfg(not(target_os = "macos"))]
mod icd {
    use super::*;

    /// # Safety
    /// The loader's contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn vk_icdNegotiateLoaderICDInterfaceVersion(v: *mut u32) -> VkResult {
        match state().drv.as_ref().and_then(|d| d.negotiate) {
            // SAFETY: passed on.
            Some(n) => unsafe { n(v) },
            None => -9,
        }
    }

    /// # Safety
    /// The loader's contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn vk_icdGetInstanceProcAddr(
        instance: Handle,
        name: *const c_char,
    ) -> Pfn {
        // SAFETY: passed on.
        unsafe { vkGetInstanceProcAddr(instance, name) }
    }

    /// # Safety
    /// The loader's contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn vk_icdGetPhysicalDeviceProcAddr(
        instance: Handle,
        name: *const c_char,
    ) -> Pfn {
        let d = state().drv.as_ref().filter(|d| d.handle != 0)?;
        // SAFETY: the ICD's own function of that type.
        let f = unsafe { as_fn::<GetProcAddr>(sym(d.handle, c"vk_icdGetPhysicalDeviceProcAddr")) }?;
        // SAFETY: passed on.
        unsafe { f(instance, name) }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod moltenvk_tests;
#[cfg(test)]
mod tests;
