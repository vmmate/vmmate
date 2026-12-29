//! DirectComposition v1 (`DCompositionCreateDevice`, `IDCompositionDevice`,
//! `IDCompositionTarget`, `IDCompositionVisual`), built on the same `Compositor` / `Target` /
//! `Visual` core as `com.rs`. These are plain `IUnknown` COM objects (never `IInspectable` or
//! `IAgileObject`) backed by an explicit-commit compositor (nothing shows before `Commit`).

use crate::com::{
    Class, Compositor, InFn, NO, OutFn, Ref, SLOTS, Target, Unk, Visual, VoidFn, commit,
    create_target_obj, give, insert_visual, lock, make_swap_chain_surface, new,
    new_explicit_compositor, new_visual, notimpl, obj, of, ours, put, remove_all_visuals,
    remove_visual, set_target_root, unk_plain, vt_ptr,
};
use crate::logic;
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;

/// `VMMATE_DCOMP_DEVICE=0`: hand `DCompositionCreateDevice` to `dcomp_wine.dll`.
fn dcomp_device_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| logic::dcomp_device_on(std::env::var("VMMATE_DCOMP_DEVICE").ok().as_deref()))
}

type CreateDeviceFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

/// # Safety
/// `dxgi_device` is null or a live COM pointer; `iid` is null or readable; `out` is null or
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DCompositionCreateDevice(
    dxgi_device: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !dcomp_device_enabled() {
        trace!("DCompositionCreateDevice: Wine's (VMMATE_DCOMP_DEVICE=0)");
        // SAFETY: Wine's DCompositionCreateDevice has this exact signature.
        return match unsafe {
            proc::<CreateDeviceFn>("dcomp_wine.dll", c"DCompositionCreateDevice")
        } {
            // SAFETY: forwarding arguments as received.
            Some(f) => unsafe { f(dxgi_device, iid, out) },
            None => {
                if !out.is_null() {
                    // SAFETY: checked non-null.
                    unsafe { *out = null_mut() };
                }
                E_NOTIMPL
            }
        };
    }
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    if iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; caller's IID.
    let iid = unsafe { *iid };
    if iid != IID_IUNKNOWN && iid != IID_IDCOMPOSITIONDEVICE {
        return E_NOINTERFACE;
    }
    let comp = new_explicit_compositor();
    let dev = new(DCompDevice { comp });
    trace!("DCompositionCreateDevice = {:#x}", dev.addr());
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(dev)) }
}

// ---------------------------------------------------------------------------------------
// IDCompositionDevice

struct DCompDevice {
    comp: Ref,
}

impl Class for DCompDevice {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [vt_ptr(&DCOMP_DEVICE_VT), NO, NO, NO, NO]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_IDCOMPOSITIONDEVICE).then_some(0)
    }
    fn name(&self) -> &'static str {
        ""
    }
}

#[repr(C)]
struct DCompDeviceVtbl {
    unk: Unk,
    commit: VoidFn,
    wait_for_commit_completion: VoidFn,
    get_frame_statistics: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    create_target_for_hwnd:
        unsafe extern "system" fn(*mut c_void, HWND, i32, *mut *mut c_void) -> HRESULT,
    create_visual: OutFn,
    create_surface:
        unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, *mut *mut c_void) -> HRESULT,
    create_virtual_surface:
        unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, *mut *mut c_void) -> HRESULT,
    create_surface_from_handle:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    create_surface_from_hwnd:
        unsafe extern "system" fn(*mut c_void, HWND, *mut *mut c_void) -> HRESULT,
    create_translate_transform: OutFn,
    create_scale_transform: OutFn,
    create_rotate_transform: OutFn,
    create_skew_transform: OutFn,
    create_matrix_transform: OutFn,
    create_transform_group: unsafe extern "system" fn(
        *mut c_void,
        *const *mut c_void,
        u32,
        *mut *mut c_void,
    ) -> HRESULT,
    create_translate_transform_3d: OutFn,
    create_scale_transform_3d: OutFn,
    create_rotate_transform_3d: OutFn,
    create_matrix_transform_3d: OutFn,
    create_transform_3d_group: unsafe extern "system" fn(
        *mut c_void,
        *const *mut c_void,
        u32,
        *mut *mut c_void,
    ) -> HRESULT,
    create_effect_group: OutFn,
    create_rectangle_clip: OutFn,
    create_animation: OutFn,
    check_device_state: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
}

unsafe extern "system" fn dev_commit(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompDevice>; comp is slot 0 of an Obj<Compositor>.
    unsafe {
        let c = &obj::<DCompDevice, 0>(this).d.comp;
        commit(of::<Compositor>(c), c);
    }
    S_OK
}

unsafe extern "system" fn dev_wait(_: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn dev_frame_stats(_: *mut c_void, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dev_create_target(
    this: *mut c_void,
    hwnd: HWND,
    topmost: i32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: this is slot 0 of a live Obj<DCompDevice>.
    let comp = unsafe { &obj::<DCompDevice, 0>(this).d.comp };
    let target = match create_target_obj(comp, hwnd, topmost != 0) {
        Ok(t) => t,
        Err(hr) => return hr,
    };
    let dt = new(DCompTarget { target });
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(dt)) }
}

unsafe extern "system" fn dev_create_visual(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null.
    unsafe { *out = null_mut() };
    // SAFETY: this is slot 0 of a live Obj<DCompDevice>.
    let comp = unsafe { obj::<DCompDevice, 0>(this).d.comp.clone() };
    let visual = new_visual(comp.clone(), false);
    let dv = new(DCompVisual { comp, visual });
    trace!("IDCompositionDevice::CreateVisual = {:#x}", dv.addr());
    // SAFETY: out checked non-null.
    unsafe { give(out, Some(dv)) }
}

unsafe extern "system" fn dev_out_notimpl(_: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}

unsafe extern "system" fn dev_surface_notimpl(
    _: *mut c_void,
    _: u32,
    _: u32,
    _: u32,
    _: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}

unsafe extern "system" fn dev_ptr_out_notimpl(
    _: *mut c_void,
    _: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}

unsafe extern "system" fn dev_group_notimpl(
    _: *mut c_void,
    _: *const *mut c_void,
    _: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out is the caller's.
    unsafe { notimpl(out) }
}

unsafe extern "system" fn dev_check_state(_: *mut c_void, valid: *mut i32) -> HRESULT {
    // SAFETY: valid is the caller's (null checked in put).
    unsafe { put(valid, 1) }
}

static DCOMP_DEVICE_VT: DCompDeviceVtbl = DCompDeviceVtbl {
    unk: unk_plain::<DCompDevice, 0>(),
    commit: dev_commit,
    wait_for_commit_completion: dev_wait,
    get_frame_statistics: dev_frame_stats,
    create_target_for_hwnd: dev_create_target,
    create_visual: dev_create_visual,
    create_surface: dev_surface_notimpl,
    create_virtual_surface: dev_surface_notimpl,
    create_surface_from_handle: dev_ptr_out_notimpl,
    create_surface_from_hwnd: dev_ptr_out_notimpl,
    create_translate_transform: dev_out_notimpl,
    create_scale_transform: dev_out_notimpl,
    create_rotate_transform: dev_out_notimpl,
    create_skew_transform: dev_out_notimpl,
    create_matrix_transform: dev_out_notimpl,
    create_transform_group: dev_group_notimpl,
    create_translate_transform_3d: dev_out_notimpl,
    create_scale_transform_3d: dev_out_notimpl,
    create_rotate_transform_3d: dev_out_notimpl,
    create_matrix_transform_3d: dev_out_notimpl,
    create_transform_3d_group: dev_group_notimpl,
    create_effect_group: dev_out_notimpl,
    create_rectangle_clip: dev_out_notimpl,
    create_animation: dev_out_notimpl,
    check_device_state: dev_check_state,
};

// ---------------------------------------------------------------------------------------
// IDCompositionTarget

struct DCompTarget {
    /// Slot 0 of an `Obj<Target>` registered on the device's `Compositor`.
    target: Ref,
}

impl Class for DCompTarget {
    fn vt(&self) -> [*const c_void; SLOTS] {
        [vt_ptr(&DCOMP_TARGET_VT), NO, NO, NO, NO]
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_IDCOMPOSITIONTARGET).then_some(0)
    }
    fn name(&self) -> &'static str {
        ""
    }
}

#[repr(C)]
struct DCompTargetVtbl {
    unk: Unk,
    set_root: InFn,
}

unsafe extern "system" fn dt_set_root(this: *mut c_void, visual: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompTarget>; target is slot 0 of Obj<Target>.
    let target = unsafe { of::<Target>(&obj::<DCompTarget, 0>(this).d.target) };
    let r = if visual.is_null() {
        None
    } else {
        // SAFETY: visual is the caller's COM pointer (non-null).
        let Some(dv) = (unsafe { ours(visual, &[DCOMP_VISUAL_VTS]) }) else {
            return E_INVALIDARG;
        };
        // SAFETY: checked by `ours` to be slot 0 of an Obj<DCompVisual>.
        Some(unsafe { of::<DCompVisual>(&dv) }.d.visual.clone())
    };
    set_target_root(&target.d, r)
}

static DCOMP_TARGET_VT: DCompTargetVtbl = DCompTargetVtbl {
    unk: unk_plain::<DCompTarget, 0>(),
    set_root: dt_set_root,
};

// ---------------------------------------------------------------------------------------
// IDCompositionVisual

struct DCompVisual {
    comp: Ref,
    /// Slot 0 of an `Obj<Visual>`.
    visual: Ref,
}

impl Class for DCompVisual {
    fn vt(&self) -> [*const c_void; SLOTS] {
        DCOMP_VISUAL_VTS
    }
    fn slot(&self, iid: &GUID) -> Option<usize> {
        (*iid == IID_IDCOMPOSITIONVISUAL).then_some(0)
    }
    fn name(&self) -> &'static str {
        ""
    }
}

#[repr(C)]
struct Matrix3x2 {
    m: [f32; 6],
}

#[repr(C)]
struct RectF {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

#[repr(C)]
struct DCompVisualVtbl {
    unk: Unk,
    set_offset_x_anim: InFn,
    set_offset_x: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    set_offset_y_anim: InFn,
    set_offset_y: unsafe extern "system" fn(*mut c_void, f32) -> HRESULT,
    set_transform: InFn,
    set_transform_matrix: unsafe extern "system" fn(*mut c_void, *const Matrix3x2) -> HRESULT,
    set_transform_parent: InFn,
    set_effect: InFn,
    set_bitmap_interpolation_mode: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    set_border_mode: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    set_clip: InFn,
    set_clip_rect: unsafe extern "system" fn(*mut c_void, *const RectF) -> HRESULT,
    set_content: InFn,
    add_visual: unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut c_void) -> HRESULT,
    remove_visual: InFn,
    remove_all_visuals: VoidFn,
    set_composite_mode: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

/// The inner `Visual` behind slot 0 of a live `Obj<DCompVisual>`.
///
/// # Safety
/// `this` is slot 0 of a live `Obj<DCompVisual>`.
unsafe fn dvis<'a>(this: *mut c_void) -> (&'a DCompVisual, &'a Visual) {
    // SAFETY: the caller's contract; `visual` is slot 0 of an `Obj<Visual>`.
    unsafe {
        let dv = &obj::<DCompVisual, 0>(this).d;
        (dv, &of::<Visual>(&dv.visual).d)
    }
}

unsafe extern "system" fn dv_anim_notimpl(_: *mut c_void, _: *mut c_void) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn dv_set_offset_x(this: *mut c_void, x: f32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).offset[0] = logic::sane(x);
    S_OK
}

unsafe extern "system" fn dv_set_offset_y(this: *mut c_void, y: f32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).offset[1] = logic::sane(y);
    S_OK
}

unsafe extern "system" fn dv_set_transform(this: *mut c_void, t: *mut c_void) -> HRESULT {
    if !t.is_null() {
        return E_NOTIMPL;
    }
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).tx = [0.0, 0.0];
    S_OK
}

unsafe extern "system" fn dv_set_transform_matrix(
    this: *mut c_void,
    matrix: *const Matrix3x2,
) -> HRESULT {
    if matrix.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; caller's matrix (unaligned read avoids alignment UB).
    let m = unsafe { matrix.read_unaligned() }.m;
    let Some((dx, dy)) = logic::pure_translation(m) else {
        return E_NOTIMPL;
    };
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).tx = [dx, dy];
    S_OK
}

unsafe extern "system" fn dv_null_only(_: *mut c_void, p: *mut c_void) -> HRESULT {
    if p.is_null() { S_OK } else { E_NOTIMPL }
}

unsafe extern "system" fn dv_set_clip_rect(_: *mut c_void, r: *const RectF) -> HRESULT {
    if r.is_null() { S_OK } else { E_NOTIMPL }
}

unsafe extern "system" fn dv_set_interp(this: *mut c_void, mode: i32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).interpolation = mode;
    S_OK
}

unsafe extern "system" fn dv_set_border(this: *mut c_void, mode: i32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).border = mode;
    S_OK
}

unsafe extern "system" fn dv_set_composite(this: *mut c_void, mode: i32) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (_, v) = unsafe { dvis(this) };
    lock(&v.st).composite = mode;
    S_OK
}

unsafe extern "system" fn dv_set_content(this: *mut c_void, content: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (dv, v) = unsafe { dvis(this) };
    let next = if content.is_null() {
        None
    } else {
        // SAFETY: content is the caller's live COM pointer (non-null).
        let Some(sur) = (unsafe { make_swap_chain_surface(dv.comp.clone(), content) }) else {
            return E_INVALIDARG;
        };
        Some(sur)
    };
    let old = std::mem::replace(&mut lock(&v.st).content, next);
    drop(old);
    S_OK
}

unsafe extern "system" fn dv_add_visual(
    this: *mut c_void,
    visual: *mut c_void,
    insert_above: i32,
    reference: *mut c_void,
) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (dv, _) = unsafe { dvis(this) };
    // SAFETY: visual is the caller's COM pointer (or null).
    let Some(child_dv) = (unsafe { ours(visual, &[DCOMP_VISUAL_VTS]) }) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked by `ours` to be slot 0 of an Obj<DCompVisual>.
    let child = unsafe { of::<DCompVisual>(&child_dv) }.d.visual.clone();
    let ref_addr = if reference.is_null() {
        None
    } else {
        // SAFETY: reference is the caller's COM pointer (non-null).
        let Some(ref_dv) = (unsafe { ours(reference, &[DCOMP_VISUAL_VTS]) }) else {
            return E_INVALIDARG;
        };
        // SAFETY: checked by `ours` to be slot 0 of an Obj<DCompVisual>.
        let ref_obj = unsafe { of::<DCompVisual>(&ref_dv) };
        if ref_obj.d.comp.addr() != dv.comp.addr() {
            return E_INVALIDARG;
        }
        Some(ref_obj.d.visual.addr())
    };
    let at = logic::add_visual_insert(insert_above != 0, ref_addr);
    insert_visual(&dv.comp, &dv.visual, child, at)
}

unsafe extern "system" fn dv_remove_visual(this: *mut c_void, visual: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (dv, _) = unsafe { dvis(this) };
    // SAFETY: visual is the caller's COM pointer (or null).
    let Some(child_dv) = (unsafe { ours(visual, &[DCOMP_VISUAL_VTS]) }) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked by `ours` to be slot 0 of an Obj<DCompVisual>.
    let child = &unsafe { of::<DCompVisual>(&child_dv) }.d.visual;
    remove_visual(&dv.comp, &dv.visual, child)
}

unsafe extern "system" fn dv_remove_all_visuals(this: *mut c_void) -> HRESULT {
    // SAFETY: this is slot 0 of a live Obj<DCompVisual>.
    let (dv, _) = unsafe { dvis(this) };
    remove_all_visuals(&dv.comp, &dv.visual);
    S_OK
}

static DCOMP_VISUAL_VT: DCompVisualVtbl = DCompVisualVtbl {
    unk: unk_plain::<DCompVisual, 0>(),
    set_offset_x_anim: dv_anim_notimpl,
    set_offset_x: dv_set_offset_x,
    set_offset_y_anim: dv_anim_notimpl,
    set_offset_y: dv_set_offset_y,
    set_transform: dv_set_transform,
    set_transform_matrix: dv_set_transform_matrix,
    set_transform_parent: dv_null_only,
    set_effect: dv_null_only,
    set_bitmap_interpolation_mode: dv_set_interp,
    set_border_mode: dv_set_border,
    set_clip: dv_null_only,
    set_clip_rect: dv_set_clip_rect,
    set_content: dv_set_content,
    add_visual: dv_add_visual,
    remove_visual: dv_remove_visual,
    remove_all_visuals: dv_remove_all_visuals,
    set_composite_mode: dv_set_composite,
};

const DCOMP_VISUAL_VTS: [*const c_void; SLOTS] = [
    (&DCOMP_VISUAL_VT as *const DCompVisualVtbl).cast(),
    NO,
    NO,
    NO,
    NO,
];

const _: () = {
    assert!(std::mem::size_of::<Matrix3x2>() == 24);
    assert!(std::mem::size_of::<RectF>() == 16);
    assert!(std::mem::size_of::<DCompDeviceVtbl>() == 27 * 8);
    assert!(std::mem::size_of::<DCompTargetVtbl>() == 4 * 8);
    assert!(std::mem::size_of::<DCompVisualVtbl>() == 20 * 8);
};
