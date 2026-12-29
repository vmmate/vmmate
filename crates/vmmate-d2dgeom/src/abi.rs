//! The C ABI d2d1 calls (exported from vmmate_d3d.dll as `vmmate_d2dgeom_*`).
//!
//! ```c
//! struct vmm_geom_figures { const D2D1_POINT_2F *points; UINT32 point_count;
//!                           const UINT32 *figure_lens; UINT32 figure_count; UINT32 fill_mode; };
//! struct vmm_geom_result  { const D2D1_POINT_2F *points; UINT32 point_count;
//!                           const UINT32 *figure_lens; UINT32 figure_count; void *owner; };
//! HRESULT vmmate_d2dgeom_combine(const struct vmm_geom_figures *a, const struct vmm_geom_figures *b,
//!                                UINT32 op, struct vmm_geom_result *out);  /* op: D2D1_COMBINE_MODE, 4 = Outline (b may be NULL) */
//! struct vmm_geom_stroke  { float width; UINT32 start_cap, end_cap, dash_cap, line_join; float miter_limit;
//!                           UINT32 dash_style; float dash_offset; const float *dashes; UINT32 dash_count; };
//! HRESULT vmmate_d2dgeom_widen(const struct vmm_geom_figures *a, const BYTE *closed /* figure_count */,
//!                              const struct vmm_geom_stroke *stroke, float tolerance, struct vmm_geom_result *out);
//! void    vmmate_d2dgeom_free(struct vmm_geom_result *out);
//! ```
//! The result stays valid until `vmmate_d2dgeom_free`; on failure `out` is zeroed and needs no free.

use crate::widen::{Cap, Join, Stroke};
use crate::{Error, Figures, FillMode, Op, Output, combine as combine_figures};
use core::ffi::c_void;

/// Bumped on any layout change of the structs below.
pub const ABI_VERSION: u32 = 1;

pub const S_OK: i32 = 0;
pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;

#[repr(C)]
pub struct GeomFigures {
    pub points: *const [f32; 2],
    pub point_count: u32,
    pub figure_lens: *const u32,
    pub figure_count: u32,
    pub fill_mode: u32,
}

#[repr(C)]
pub struct GeomResult {
    pub points: *const [f32; 2],
    pub point_count: u32,
    pub figure_lens: *const u32,
    pub figure_count: u32,
    pub owner: *mut c_void,
}

#[repr(C)]
pub struct GeomStroke {
    pub width: f32,
    pub start_cap: u32,
    pub end_cap: u32,
    pub dash_cap: u32,
    pub line_join: u32,
    pub miter_limit: f32,
    pub dash_style: u32,
    pub dash_offset: f32,
    pub dashes: *const f32,
    pub dash_count: u32,
}

/// # Safety
/// `f` is null or points to a `GeomFigures` whose arrays hold `point_count` / `figure_count`
/// elements (each pointer may be null only when its count is 0), valid for the call.
unsafe fn figures<'a>(f: *const GeomFigures) -> Result<Figures<'a>, i32> {
    if f.is_null() {
        return Err(E_INVALIDARG);
    }
    // SAFETY: non-null, valid per the caller contract.
    let f = unsafe { &*f };
    if (f.points.is_null() && f.point_count != 0)
        || (f.figure_lens.is_null() && f.figure_count != 0)
    {
        return Err(E_INVALIDARG);
    }
    let points = if f.point_count == 0 {
        &[][..]
    } else {
        // SAFETY: non-null and `point_count` elements per the caller contract.
        unsafe { core::slice::from_raw_parts(f.points, f.point_count as usize) }
    };
    let lens = if f.figure_count == 0 {
        &[][..]
    } else {
        // SAFETY: non-null and `figure_count` elements per the caller contract.
        unsafe { core::slice::from_raw_parts(f.figure_lens, f.figure_count as usize) }
    };
    Ok(Figures {
        points,
        lens,
        fill: FillMode::from_raw(f.fill_mode),
    })
}

/// See the module documentation.
///
/// # Safety
/// `a` (and `b` unless `op` is 4) per [`figures`]; `out` points to writable `GeomResult`.
pub unsafe fn combine(
    a: *const GeomFigures,
    b: *const GeomFigures,
    op: u32,
    out: *mut GeomResult,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `out` is writable per the caller contract.
    unsafe {
        out.write(GeomResult {
            points: core::ptr::null(),
            point_count: 0,
            figure_lens: core::ptr::null(),
            figure_count: 0,
            owner: core::ptr::null_mut(),
        })
    };
    let Some(op) = Op::from_raw(op) else {
        return E_INVALIDARG;
    };
    // SAFETY: forwarded caller contract.
    let fa = match unsafe { figures(a) } {
        Ok(f) => f,
        Err(hr) => return hr,
    };
    let fb = if op == Op::Outline {
        fa
    } else {
        // SAFETY: forwarded caller contract.
        match unsafe { figures(b) } {
            Ok(f) => f,
            Err(hr) => return hr,
        }
    };
    let res = match combine_figures(&fa, &fb, op) {
        Ok(r) => r,
        Err(Error::InvalidArg) => return E_INVALIDARG,
        Err(Error::TooLarge) => return E_OUTOFMEMORY,
    };
    let owner = Box::new(res);
    let r = GeomResult {
        points: owner.points.as_ptr(),
        point_count: owner.points.len() as u32,
        figure_lens: owner.lens.as_ptr(),
        figure_count: owner.lens.len() as u32,
        owner: Box::into_raw(owner).cast(),
    };
    // SAFETY: `out` is writable per the caller contract.
    unsafe { out.write(r) };
    S_OK
}

fn zero(out: *mut GeomResult) {
    // SAFETY: callers pass a non-null, writable `out` (checked by them).
    unsafe {
        out.write(GeomResult {
            points: core::ptr::null(),
            point_count: 0,
            figure_lens: core::ptr::null(),
            figure_count: 0,
            owner: core::ptr::null_mut(),
        })
    };
}

fn publish(res: Output, out: *mut GeomResult) -> i32 {
    let owner = Box::new(res);
    let r = GeomResult {
        points: owner.points.as_ptr(),
        point_count: owner.points.len() as u32,
        figure_lens: owner.lens.as_ptr(),
        figure_count: owner.lens.len() as u32,
        owner: Box::into_raw(owner).cast(),
    };
    // SAFETY: `out` is non-null and writable (checked by the caller).
    unsafe { out.write(r) };
    S_OK
}

/// Widen figures `a` (`closed[i]` nonzero: figure i is closed) with `stroke`.
///
/// # Safety
/// `a` per [`figures`]; `closed` holds `a.figure_count` bytes (may be null when that is 0);
/// `stroke` points to a `GeomStroke` whose `dashes` hold `dash_count` floats; `out` writable.
pub unsafe fn widen(
    a: *const GeomFigures,
    closed: *const u8,
    stroke: *const GeomStroke,
    tolerance: f32,
    out: *mut GeomResult,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    zero(out);
    if stroke.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: forwarded caller contract.
    let fa = match unsafe { figures(a) } {
        Ok(f) => f,
        Err(hr) => return hr,
    };
    let n = fa.lens.len();
    if closed.is_null() && n != 0 {
        return E_INVALIDARG;
    }
    let closed: Vec<bool> = if n == 0 {
        Vec::new()
    } else {
        // SAFETY: `n` bytes per the caller contract.
        unsafe { core::slice::from_raw_parts(closed, n) }
            .iter()
            .map(|&c| c != 0)
            .collect()
    };
    // SAFETY: non-null, valid per the caller contract.
    let st = unsafe { &*stroke };
    if st.dashes.is_null() && st.dash_count != 0 {
        return E_INVALIDARG;
    }
    if st.dash_count as usize > crate::widen::MAX_DASHES {
        return E_OUTOFMEMORY;
    }
    let dashes = if st.dash_count == 0 {
        &[][..]
    } else {
        // SAFETY: `dash_count` floats per the caller contract.
        unsafe { core::slice::from_raw_parts(st.dashes, st.dash_count as usize) }
    };
    let s = Stroke {
        width: st.width,
        start_cap: Cap::from_raw(st.start_cap),
        end_cap: Cap::from_raw(st.end_cap),
        dash_cap: Cap::from_raw(st.dash_cap),
        join: Join::from_raw(st.line_join),
        miter_limit: st.miter_limit,
        dash_style: st.dash_style,
        dash_offset: st.dash_offset,
        dashes,
    };
    match crate::widen::widen(&fa, &closed, &s, tolerance) {
        Ok(r) => publish(r, out),
        Err(Error::InvalidArg) => E_INVALIDARG,
        Err(Error::TooLarge) => E_OUTOFMEMORY,
    }
}

/// # Safety
/// `out` is null or a `GeomResult` filled by [`combine`] and not yet freed.
pub unsafe fn free(out: *mut GeomResult) {
    if out.is_null() {
        return;
    }
    // SAFETY: valid per the caller contract.
    let r = unsafe { &mut *out };
    if !r.owner.is_null() {
        // SAFETY: `owner` came from Box::into_raw in `combine` and is freed once (nulled below).
        drop(unsafe { Box::from_raw(r.owner.cast::<Output>()) });
    }
    r.owner = core::ptr::null_mut();
    r.points = core::ptr::null();
    r.figure_lens = core::ptr::null();
    r.point_count = 0;
    r.figure_count = 0;
}
