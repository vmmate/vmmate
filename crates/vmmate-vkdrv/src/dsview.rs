//! Workaround for MoltenVK 1.4.0's stencil-only view bug (`MVKImageViewPlane::initSwizzledMTLPixelFormat`,
//! `MVKImage.mm:2036`): a stencil-only `VkImageView` (`aspectMask == STENCIL`) of a combined depth/stencil
//! image whose usage includes `SAMPLED` or `INPUT_ATTACHMENT` gets `MTLPixelFormatX32_Stencil8`, which has
//! no `VkFormat` and makes `MVKAttachmentDescription::encodeStoreAction` store depth with `DontCare`.
//! Vulkan ignores a view's `aspectMask` when used as a depth/stencil attachment, so we create a depth+stencil
//! twin view with identity swizzle and substitute it in `vkCmdBeginRendering(KHR)`.

use core::ffi::c_void;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::chain;
use crate::vk::*;
use crate::{as_fn, dev_of, device_real, log, pfn, state};

pub type FnCreateImageView =
    unsafe extern "C" fn(Handle, *const ImageViewCreateInfo, *const c_void, *mut u64) -> VkResult;
pub type FnDestroyImageView = unsafe extern "C" fn(Handle, u64, *const c_void);
pub type FnCmdBeginRendering = unsafe extern "C" fn(Handle, *const RenderingInfo);

const COMBINED_DS_FORMATS: [i32; 3] = [
    FORMAT_D16_UNORM_S8_UINT,
    FORMAT_D24_UNORM_S8_UINT,
    FORMAT_D32_SFLOAT_S8_UINT,
];

const RESOLVE_MODE_NONE: i32 = 0;
const LOAD_OP_LOAD: i32 = 0;
const STORE_OP_STORE: i32 = 0;

#[repr(C)]
struct ImageViewUsageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    usage: u32,
}

static TWINS: OnceLock<RwLock<HashMap<u64, (usize, u64)>>> = OnceLock::new();
/// Live twins currently in `TWINS` (0 = fast pass-through in `vkCmdBeginRendering`).
static TWIN_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Total twins created across the process lifetime (for the destroy-device summary).
static TWINS_CREATED: AtomicU64 = AtomicU64::new(0);

static REAL_BEGIN_RENDERING: AtomicUsize = AtomicUsize::new(0);
static REAL_BEGIN_RENDERING_KHR: AtomicUsize = AtomicUsize::new(0);
static LOGGED_SECOND_CORE: AtomicBool = AtomicBool::new(false);
static LOGGED_SECOND_KHR: AtomicBool = AtomicBool::new(false);
static LOGGED_FIRST_USE: AtomicBool = AtomicBool::new(false);

fn twins_lock() -> &'static RwLock<HashMap<u64, (usize, u64)>> {
    TWINS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn read_twins() -> RwLockReadGuard<'static, HashMap<u64, (usize, u64)>> {
    twins_lock().read().unwrap_or_else(|e| e.into_inner())
}

fn write_twins() -> RwLockWriteGuard<'static, HashMap<u64, (usize, u64)>> {
    twins_lock().write().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn twins_created() -> u64 {
    TWINS_CREATED.load(Ordering::Relaxed)
}

fn set_begin_slot(slot: &AtomicUsize, logged: &AtomicBool, name: &str, real: usize) -> bool {
    if real == 0 {
        return false;
    }
    match slot.compare_exchange(0, real, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(cur) if cur == real => true,
        Err(_) => {
            if !logged.swap(true, Ordering::Relaxed) {
                log(&format!(
                    "{name}: a second device has another driver entry point; \
                     it uses the driver's own call"
                ));
            }
            false
        }
    }
}

/// Record the driver's `vkCmdBeginRendering(KHR)` pointer and return our wrapper, or `None` if a
/// different driver pointer was already recorded (the caller then hands out the driver's own).
pub(crate) fn wrap_begin_rendering(khr: bool, real: usize) -> Pfn {
    if khr {
        if set_begin_slot(
            &REAL_BEGIN_RENDERING_KHR,
            &LOGGED_SECOND_KHR,
            "vkCmdBeginRenderingKHR",
            real,
        ) {
            pfn(cmd_begin_rendering_khr as FnCmdBeginRendering)
        } else {
            None
        }
    } else if set_begin_slot(
        &REAL_BEGIN_RENDERING,
        &LOGGED_SECOND_CORE,
        "vkCmdBeginRendering",
        real,
    ) {
        pfn(cmd_begin_rendering as FnCmdBeginRendering)
    } else {
        None
    }
}

/// Whether `ci` is a stencil-only view of a combined depth/stencil format that may be used as a
/// depth/stencil attachment.
///
/// # Safety
/// `ci.p_next` is null or the start of a valid `pNext` chain.
unsafe fn needs_twin(ci: &ImageViewCreateInfo) -> bool {
    if ci.subresource_range.aspect_mask != ASPECT_STENCIL
        || !COMBINED_DS_FORMATS.contains(&ci.format)
    {
        return false;
    }
    // SAFETY: caller's contract.
    let Some(u) = (unsafe { chain::find(ci.p_next, IMAGE_VIEW_USAGE_CREATE_INFO) }) else {
        return true;
    };
    // SAFETY: sType says this node is a VkImageViewUsageCreateInfo (header, then usage: u32).
    let usage = unsafe { (*u.cast::<ImageViewUsageCreateInfo>()).usage };
    usage & IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT != 0
}

pub(crate) unsafe extern "C" fn create_image_view(
    device: Handle,
    info: *const ImageViewCreateInfo,
    alloc: *const c_void,
    out: *mut u64,
) -> VkResult {
    let dev = dev_of(device);
    // SAFETY: the driver's vkCreateImageView.
    let Some(real) = (unsafe {
        as_fn::<FnCreateImageView>(device_real(
            device,
            dev.map(|d| d.create_iv),
            c"vkCreateImageView",
        ))
    }) else {
        return ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the app's arguments, passed on.
    let r = unsafe { real(device, info, alloc, out) };
    if r != SUCCESS
        || dev.is_none()
        || info.is_null()
        || out.is_null()
        || !state().profile.fixes.stencil_views
    {
        return r;
    }
    // SAFETY: the driver wrote the app's image view handle.
    let app_view = unsafe { *out };
    if app_view == 0 {
        return r;
    }
    // SAFETY: info is the app's valid VkImageViewCreateInfo for this call.
    let ci = unsafe { &*info };
    // SAFETY: ci.p_next is null or the app's valid pNext chain.
    if !unsafe { needs_twin(ci) } {
        return r;
    }
    let mut twin_info = *ci;
    twin_info.subresource_range.aspect_mask = ASPECT_DEPTH | ASPECT_STENCIL;
    twin_info.components = ComponentMapping {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    let mut twin = 0u64;
    // SAFETY: twin_info borrows ci.p_next for this call only; alloc is the app's allocator.
    let tr = unsafe { real(device, &twin_info, alloc, &mut twin) };
    if tr != SUCCESS || twin == 0 {
        log(&format!(
            "stencil-only view twin failed (VkResult {tr}): keeping the app's view alone"
        ));
        return r;
    }
    {
        let mut m = write_twins();
        m.insert(app_view, (device as usize, twin));
        TWIN_COUNT.store(m.len(), Ordering::Release);
    }
    TWINS_CREATED.fetch_add(1, Ordering::Relaxed);
    r
}

pub(crate) unsafe extern "C" fn destroy_image_view(
    device: Handle,
    view: u64,
    alloc: *const c_void,
) {
    let dev = dev_of(device);
    // SAFETY: the driver's vkDestroyImageView.
    let real = unsafe {
        as_fn::<FnDestroyImageView>(device_real(
            device,
            dev.map(|d| d.destroy_iv),
            c"vkDestroyImageView",
        ))
    };
    if view == 0 {
        if let Some(real) = real {
            // SAFETY: the app's arguments, passed on.
            unsafe { real(device, view, alloc) };
        }
        return;
    }
    let twin = if TWIN_COUNT.load(Ordering::Acquire) != 0 {
        let mut m = write_twins();
        let t = m.remove(&view).map(|(_, twin)| twin);
        TWIN_COUNT.store(m.len(), Ordering::Release);
        t
    } else {
        None
    };
    if let Some(real) = real {
        if let Some(twin) = twin {
            // SAFETY: twin was created on device with the same allocator.
            unsafe { real(device, twin, alloc) };
        }
        // SAFETY: the app's arguments, passed on.
        unsafe { real(device, view, alloc) };
    }
}

/// Drop `device`'s entries from the map and destroy any leftover twins before `vkDestroyDevice`.
pub(crate) fn on_destroy_device(device: Handle, destroy_iv: usize, alloc: *const c_void) {
    if TWIN_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let leftover: Vec<u64> = {
        let mut m = write_twins();
        let mut out = Vec::new();
        m.retain(|_, &mut (d, twin)| {
            if d == device as usize {
                out.push(twin);
                false
            } else {
                true
            }
        });
        TWIN_COUNT.store(m.len(), Ordering::Release);
        out
    };
    if leftover.is_empty() {
        return;
    }
    // SAFETY: the driver's vkDestroyImageView.
    let Some(real) = (unsafe {
        as_fn::<FnDestroyImageView>(device_real(device, Some(destroy_iv), c"vkDestroyImageView"))
    }) else {
        return;
    };
    for twin in leftover {
        // SAFETY: leftover twin created on this device; destroyed before the driver's vkDestroyDevice.
        unsafe { real(device, twin, alloc) };
    }
}

fn preserve_other_aspect(from: RenderingAttachmentInfo, twin: u64) -> RenderingAttachmentInfo {
    RenderingAttachmentInfo {
        p_next: core::ptr::null(),
        image_view: twin,
        resolve_mode: RESOLVE_MODE_NONE,
        resolve_image_view: 0,
        load_op: LOAD_OP_LOAD,
        store_op: STORE_OP_STORE,
        ..from
    }
}

/// Substitute depth+stencil twin views on `VkRenderingInfo`'s depth and stencil attachments.
///
/// When only one of `pDepthAttachment` / `pStencilAttachment` is present (the other is null or has
/// `imageView == 0`), MoltenVK 1.4.0's `MVKRenderingAttachmentIterator::getAttachmentInfo` reuses
/// the given attachment (with its load/store ops, clear value and resolve) for the missing aspect.
/// With a depth+stencil twin view that would clobber the omitted aspect, so we also pass a
/// `LOAD`/`STORE` attachment on the stack for the absent aspect.
unsafe fn begin_rendering(real_slot: &AtomicUsize, cmd: Handle, info: *const RenderingInfo) {
    // SAFETY: the slot holds the driver's vkCmdBeginRendering(KHR).
    let Some(real) = (unsafe { as_fn::<FnCmdBeginRendering>(real_slot.load(Ordering::Acquire)) })
    else {
        return;
    };
    if info.is_null() || TWIN_COUNT.load(Ordering::Acquire) == 0 {
        // SAFETY: the app's arguments, passed on.
        unsafe { real(cmd, info) };
        return;
    }
    // SAFETY: info is a valid VkRenderingInfo for this call.
    let mut copy = unsafe { *info };
    let d_in = if !copy.depth_attachment.is_null() {
        // SAFETY: valid depth attachment struct from the app.
        let a = unsafe { *copy.depth_attachment };
        (a.image_view != 0).then_some(a)
    } else {
        None
    };
    let s_in = if !copy.stencil_attachment.is_null() {
        // SAFETY: valid stencil attachment struct from the app.
        let a = unsafe { *copy.stencil_attachment };
        (a.image_view != 0).then_some(a)
    } else {
        None
    };
    if d_in.is_none() && s_in.is_none() {
        // SAFETY: no depth or stencil attachment; pass straight through.
        unsafe { real(cmd, info) };
        return;
    }
    let (d_iv, d_riv, s_iv, s_riv) = {
        let m = read_twins();
        let look = |v: u64| {
            if v != 0 {
                m.get(&v).map(|&(_, t)| t)
            } else {
                None
            }
        };
        (
            d_in.and_then(|a| look(a.image_view)),
            d_in.and_then(|a| look(a.resolve_image_view)),
            s_in.and_then(|a| look(a.image_view)),
            s_in.and_then(|a| look(a.resolve_image_view)),
        )
    };
    if d_iv.is_none() && d_riv.is_none() && s_iv.is_none() && s_riv.is_none() {
        // SAFETY: no twin matched; pass the app's struct straight through.
        unsafe { real(cmd, info) };
        return;
    }
    let mut depth_copy: Option<RenderingAttachmentInfo> = None;
    let mut stencil_copy: Option<RenderingAttachmentInfo> = None;
    match d_in {
        Some(mut a) if d_iv.is_some() || d_riv.is_some() => {
            if let Some(t) = d_iv {
                a.image_view = t;
            }
            if let Some(t) = d_riv {
                a.resolve_image_view = t;
            }
            copy.depth_attachment = depth_copy.insert(a);
        }
        Some(_) => {}
        None => {
            if let Some((s, twin)) = s_in.zip(s_iv) {
                copy.depth_attachment = depth_copy.insert(preserve_other_aspect(s, twin));
            }
        }
    }
    match s_in {
        Some(mut a) if s_iv.is_some() || s_riv.is_some() => {
            if let Some(t) = s_iv {
                a.image_view = t;
            }
            if let Some(t) = s_riv {
                a.resolve_image_view = t;
            }
            copy.stencil_attachment = stencil_copy.insert(a);
        }
        Some(_) => {}
        None => {
            if let Some((d, twin)) = d_in.zip(d_iv) {
                copy.stencil_attachment = stencil_copy.insert(preserve_other_aspect(d, twin));
            }
        }
    }
    if !LOGGED_FIRST_USE.swap(true, Ordering::Relaxed) {
        log(concat!(
            "stencil-only view used as a depth/stencil attachment: ",
            "drawn through a depth+stencil view (MoltenVK stores no depth otherwise)",
        ));
    }
    // SAFETY: copy, depth_copy and stencil_copy live on this stack frame for the duration of the call;
    // color_attachments and p_next still point to the app's untouched data.
    unsafe { real(cmd, &copy) };
}

unsafe extern "C" fn cmd_begin_rendering(cmd: Handle, info: *const RenderingInfo) {
    // SAFETY: passed on.
    unsafe { begin_rendering(&REAL_BEGIN_RENDERING, cmd, info) };
}

unsafe extern "C" fn cmd_begin_rendering_khr(cmd: Handle, info: *const RenderingInfo) {
    // SAFETY: passed on.
    unsafe { begin_rendering(&REAL_BEGIN_RENDERING_KHR, cmd, info) };
}
