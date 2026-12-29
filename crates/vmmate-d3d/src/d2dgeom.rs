//! The Direct2D geometry-boolean entry points (crates/vmmate-d2dgeom): Wine's d2d1 calls them for
//! ID2D1Geometry::CombineWithGeometry, ::Outline and ::Widen (docs/designs/d2d-effects.md section 9). CPU
//! only: no device, no GPU state.

use vmmate_d2dgeom::abi::{self, GeomFigures, GeomResult, GeomStroke};

/// The ABI version of `vmm_geom_figures` / `vmm_geom_result` this DLL reads and writes.
#[unsafe(no_mangle)]
pub extern "system" fn vmmate_d2dgeom_version() -> u32 {
    abi::ABI_VERSION
}

/// Combine two flattened geometries (op: D2D1_COMBINE_MODE, 4 = Outline of `a`).
///
/// # Safety
/// Pointers per vmmate_d2dgeom::abi::combine.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmmate_d2dgeom_combine(
    a: *const GeomFigures,
    b: *const GeomFigures,
    op: u32,
    out: *mut GeomResult,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { abi::combine(a, b, op, out) }
}

/// Widen a flattened geometry with a stroke (ID2D1Geometry::Widen).
///
/// # Safety
/// Pointers per vmmate_d2dgeom::abi::widen.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmmate_d2dgeom_widen(
    a: *const GeomFigures,
    closed: *const u8,
    stroke: *const GeomStroke,
    tolerance: f32,
    out: *mut GeomResult,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { abi::widen(a, closed, stroke, tolerance, out) }
}

/// Release a result of vmmate_d2dgeom_combine.
///
/// # Safety
/// `out` per vmmate_d2dgeom::abi::free.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmmate_d2dgeom_free(out: *mut GeomResult) {
    // SAFETY: forwarded caller contract.
    unsafe { abi::free(out) }
}
