//! Per-primitive replacement of win32u's dibdrv tables (the WX pattern's per-export fallback,
//! applied to the DIB engine's own interface).
//!
//! The lane engine patch (`engine/patches/0216-win32u-dibdrv-vmmate-gdi.patch`) makes win32u's
//! nine `primitive_funcs` tables non-const in their own read-only-after-fixups section
//! (`__DATA_CONST,__vmm_gdi`) and, only when `VMMATE_GDI=1`, dlopen()s `libvmmate_gdi.dylib` from
//! win32u.so's directory at `gdi_init`, makes the tables' pages writable, calls
//! [`vmmate_gdi_install_v2`] with them and makes the pages read-only again. Every slot this crate implements is overwritten
//! with the Rust primitive; every other slot (other pixel formats, `create_dither_masks`, kill
//! switched slots) keeps Wine's function. Table identity is preserved (dibdrv compares
//! `dib->funcs == &funcs_8888`), only the slots change, before any drawing happens.
//!
//! `VMMATE_GDI_WINE=slot,...` keeps Wine's function for the named slots (`halftone`,
//! `8888:copy_rect`, `32:blend_rects`, or `all`); `VMMATE_GDI_LOG=1` prints what was replaced.

use crate::halftone::{
    halftone_1, halftone_4, halftone_8, halftone_16, halftone_24, halftone_32, halftone_555,
    halftone_888,
};
use crate::prim_lo::*;
use crate::prim1::*;
use crate::prim8::*;
use crate::prim16::*;
use crate::prim24::*;
use crate::prim32::*;
use crate::types::{PrimitiveFuncs, SLOT_NAMES, SLOT_OFFSETS};
use std::io::Write;

/// win32u's table order: `funcs_8888, funcs_32, funcs_24, funcs_555, funcs_16, funcs_8, funcs_4,
/// funcs_1, funcs_null`.
pub const FORMATS: [&str; 9] = ["8888", "32", "24", "555", "16", "8", "4", "1", "null"];

/// Overlays the Rust primitives on Wine's table `wine` of format index `format` (see [`FORMATS`]),
/// skipping the slots `keep_wine(format_name, slot_name)` names. Returns the table and how many
/// slots now run Rust.
pub fn overlay(
    format: usize,
    wine: &PrimitiveFuncs,
    keep_wine: impl Fn(&str, &str) -> bool,
) -> (PrimitiveFuncs, u32) {
    let mut t = *wine;
    let mut n = 0;
    let fname = FORMATS.get(format).copied().unwrap_or("?");
    macro_rules! set {
        ($slot:ident, $f:expr) => {
            if !keep_wine(fname, stringify!($slot)) {
                t.$slot = $f;
                n += 1;
            }
        };
    }
    match format {
        0 | 1 => {
            let is8888 = format == 0;
            set!(solid_rects, solid_rects_32);
            set!(solid_line, solid_line_32);
            set!(pattern_rects, pattern_rects_32);
            set!(copy_rect, copy_rect_32);
            set!(
                blend_rects,
                if is8888 {
                    blend_rects_8888
                } else {
                    blend_rects_32
                }
            );
            set!(
                gradient_rect,
                if is8888 {
                    gradient_rect_8888
                } else {
                    gradient_rect_32
                }
            );
            set!(mask_rect, mask_rect_32);
            set!(
                draw_glyph,
                if is8888 {
                    draw_glyph_8888
                } else {
                    draw_glyph_32
                }
            );
            set!(
                draw_subpixel_glyph,
                if is8888 {
                    draw_subpixel_glyph_8888
                } else {
                    draw_subpixel_glyph_32
                }
            );
            set!(get_pixel, get_pixel_32);
            set!(
                colorref_to_pixel,
                if is8888 {
                    colorref_to_pixel_888
                } else {
                    colorref_to_pixel_masks
                }
            );
            set!(
                pixel_to_colorref,
                if is8888 {
                    pixel_to_colorref_888
                } else {
                    pixel_to_colorref_masks
                }
            );
            set!(
                convert_to,
                if is8888 {
                    convert_to_8888
                } else {
                    convert_to_32
                }
            );
            set!(create_rop_masks, create_rop_masks_32);
            set!(stretch_row, stretch_row_32);
            set!(shrink_row, shrink_row_32);
            set!(halftone, if is8888 { halftone_888 } else { halftone_32 });
        }
        2 => {
            // 24 bpp (WX-4c, WX-4e): every slot but create_dither_masks (a no-op there)
            set!(solid_rects, solid_rects_24);
            set!(solid_line, solid_line_24);
            set!(pattern_rects, pattern_rects_24);
            set!(copy_rect, copy_rect_24);
            set!(blend_rects, blend_rects_24);
            set!(gradient_rect, gradient_rect_24);
            set!(mask_rect, mask_rect_24);
            set!(draw_glyph, draw_glyph_24);
            set!(draw_subpixel_glyph, draw_subpixel_glyph_24);
            set!(get_pixel, get_pixel_24);
            set!(colorref_to_pixel, colorref_to_pixel_888);
            set!(pixel_to_colorref, pixel_to_colorref_888);
            set!(convert_to, convert_to_24);
            set!(create_rop_masks, create_rop_masks_24);
            set!(stretch_row, stretch_row_24);
            set!(shrink_row, shrink_row_24);
            set!(halftone, halftone_24);
        }
        3 | 4 => {
            // 16 bpp, 5-5-5 and bit fields (WX-4e): every slot but create_dither_masks (a no-op
            // there)
            let is555 = format == 3;
            set!(solid_rects, solid_rects_16);
            set!(solid_line, solid_line_16);
            set!(pattern_rects, pattern_rects_16);
            set!(copy_rect, copy_rect_16);
            set!(
                blend_rects,
                if is555 {
                    blend_rects_555
                } else {
                    blend_rects_16
                }
            );
            set!(
                gradient_rect,
                if is555 {
                    gradient_rect_555
                } else {
                    gradient_rect_16
                }
            );
            set!(mask_rect, mask_rect_16);
            set!(
                draw_glyph,
                if is555 { draw_glyph_555 } else { draw_glyph_16 }
            );
            set!(
                draw_subpixel_glyph,
                if is555 {
                    draw_subpixel_glyph_555
                } else {
                    draw_subpixel_glyph_16
                }
            );
            set!(get_pixel, get_pixel_16);
            set!(
                colorref_to_pixel,
                if is555 {
                    colorref_to_pixel_555
                } else {
                    colorref_to_pixel_masks
                }
            );
            set!(
                pixel_to_colorref,
                if is555 {
                    pixel_to_colorref_555
                } else {
                    pixel_to_colorref_masks
                }
            );
            set!(
                convert_to,
                if is555 { convert_to_555 } else { convert_to_16 }
            );
            set!(create_rop_masks, create_rop_masks_16);
            set!(stretch_row, stretch_row_16);
            set!(shrink_row, shrink_row_16);
            set!(halftone, if is555 { halftone_555 } else { halftone_16 });
        }
        5 => {
            // 8 bpp (WX-4e): every slot
            set!(solid_rects, solid_rects_8);
            set!(solid_line, solid_line_8);
            set!(pattern_rects, pattern_rects_8);
            set!(copy_rect, copy_rect_8);
            set!(blend_rects, blend_rects_8);
            set!(gradient_rect, gradient_rect_8);
            set!(mask_rect, mask_rect_8);
            set!(draw_glyph, draw_glyph_8);
            set!(draw_subpixel_glyph, draw_subpixel_glyph_null);
            set!(get_pixel, get_pixel_8);
            set!(colorref_to_pixel, colorref_to_pixel_colortable);
            set!(pixel_to_colorref, pixel_to_colorref_colortable);
            set!(convert_to, convert_to_8);
            set!(create_rop_masks, create_rop_masks_8);
            set!(create_dither_masks, create_dither_masks_8);
            set!(stretch_row, stretch_row_8);
            set!(shrink_row, shrink_row_8);
            set!(halftone, halftone_8);
        }
        6 => {
            // 4 bpp (WX-4e): every slot
            set!(solid_rects, solid_rects_4);
            set!(solid_line, solid_line_4);
            set!(pattern_rects, pattern_rects_4);
            set!(copy_rect, copy_rect_4);
            set!(blend_rects, blend_rects_4);
            set!(gradient_rect, gradient_rect_4);
            set!(mask_rect, mask_rect_4);
            set!(draw_glyph, draw_glyph_4);
            set!(draw_subpixel_glyph, draw_subpixel_glyph_null);
            set!(get_pixel, get_pixel_4);
            set!(colorref_to_pixel, colorref_to_pixel_colortable);
            set!(pixel_to_colorref, pixel_to_colorref_colortable);
            set!(convert_to, convert_to_4);
            set!(create_rop_masks, create_rop_masks_4);
            set!(create_dither_masks, create_dither_masks_4);
            set!(stretch_row, stretch_row_4);
            set!(shrink_row, shrink_row_4);
            set!(halftone, halftone_4);
        }
        7 => {
            // 1 bpp (WX-4c, WX-4e): every slot
            set!(solid_rects, solid_rects_1);
            set!(solid_line, solid_line_1);
            set!(pattern_rects, pattern_rects_1);
            set!(copy_rect, copy_rect_1);
            set!(blend_rects, blend_rects_1);
            set!(gradient_rect, gradient_rect_1);
            set!(mask_rect, mask_rect_null);
            set!(draw_glyph, draw_glyph_1);
            set!(draw_subpixel_glyph, draw_subpixel_glyph_null);
            set!(get_pixel, get_pixel_1);
            set!(colorref_to_pixel, colorref_to_pixel_colortable);
            set!(pixel_to_colorref, pixel_to_colorref_colortable);
            set!(convert_to, convert_to_1);
            set!(create_rop_masks, create_rop_masks_1);
            set!(create_dither_masks, create_dither_masks_1);
            set!(stretch_row, stretch_row_1);
            set!(shrink_row, shrink_row_1);
            set!(halftone, halftone_1);
        }
        _ => {}
    }
    (t, n)
}

/// Parses `VMMATE_GDI_WINE`: does it keep Wine's `slot` of format `fmt`?
pub fn kill_switch(spec: &str) -> impl Fn(&str, &str) -> bool + '_ {
    move |fmt: &str, slot: &str| {
        spec.split(',').map(str::trim).any(|e| {
            e == "all"
                || e == slot
                || e.split_once(':')
                    .is_some_and(|(f, s)| f == fmt && (s == slot || s == "all"))
        })
    }
}

/// Does the engine's `primitive_funcs` layout (its size and every slot's `offsetof`, in table
/// order) match [`PrimitiveFuncs`]?
pub fn layout_matches(table_size: u32, offsets: &[u32]) -> bool {
    table_size as usize == core::mem::size_of::<PrimitiveFuncs>() && offsets == SLOT_OFFSETS
}

/// Called by the lane engine patch (win32u `gdi_init`, VMMATE_GDI=1 only): overwrites the
/// implemented slots of win32u's `count` primitive tables in place. Returns the number of slots
/// replaced, -1 when the caller's `primitive_funcs` has another size and -2 when its slot offsets
/// differ (an engine/dylib mismatch: nothing is touched and Wine's dibdrv runs unchanged).
///
/// # Safety
/// `tables` points at `count` writable `primitive_funcs` tables in win32u's order ([`FORMATS`]),
/// `offsets` at `noffsets` slot offsets, and no other thread draws while this runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_gdi_install_v2(
    tables: *const *mut PrimitiveFuncs,
    count: u32,
    table_size: u32,
    offsets: *const u32,
    noffsets: u32,
) -> i32 {
    if table_size as usize != core::mem::size_of::<PrimitiveFuncs>() || tables.is_null() {
        return -1;
    }
    if offsets.is_null() {
        return -2;
    }
    // SAFETY: the function's contract.
    let offsets = unsafe { core::slice::from_raw_parts(offsets, noffsets as usize) };
    if !layout_matches(table_size, offsets) {
        return -2;
    }
    let spec = std::env::var("VMMATE_GDI_WINE").unwrap_or_default();
    let keep = kill_switch(&spec);
    let log = std::env::var("VMMATE_GDI_LOG").is_ok_and(|v| v == "1");
    let mut total = 0i32;
    for (i, fmt) in FORMATS.iter().enumerate().take(count as usize) {
        // SAFETY: the function's contract.
        let t = unsafe { *tables.add(i) };
        if t.is_null() {
            continue;
        }
        // SAFETY: the function's contract (a valid, writable table nobody calls concurrently).
        let (new, n) = unsafe { overlay(i, &*t, &keep) };
        // SAFETY: as above.
        unsafe { t.write(new) };
        total += n as i32;
        if log && n > 0 {
            // writeln!, not eprintln!: a closed stderr must not panic (panic = abort here)
            let _ = writeln!(
                std::io::stderr(),
                "vmmate-gdi: funcs_{fmt}: {n} of {} primitives in Rust",
                SLOT_NAMES.len()
            );
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_switch_forms() {
        let k = kill_switch("halftone, 32:copy_rect");
        assert!(k("8888", "halftone"));
        assert!(k("32", "copy_rect"));
        assert!(!k("8888", "copy_rect"));
        let all = kill_switch("8888:all");
        assert!(all("8888", "blend_rects"));
        assert!(!all("32", "blend_rects"));
        assert!(!kill_switch("")("8888", "halftone"));
    }

    #[test]
    fn layout_guard() {
        let ok: Vec<u32> = (0..18).map(|i| i * 8).collect();
        assert!(layout_matches(18 * 8, &ok));
        let mut swapped = ok.clone();
        swapped.swap(15, 16);
        assert!(!layout_matches(18 * 8, &swapped));
        assert!(!layout_matches(18 * 8, &ok[..17]));
        assert!(!layout_matches(17 * 8, &ok));
        // a refused layout leaves the tables untouched
        let mut t = core::mem::MaybeUninit::<PrimitiveFuncs>::uninit();
        let tables = [t.as_mut_ptr()];
        // SAFETY: refused before any table or offset beyond the slice is touched.
        let r = unsafe { vmmate_gdi_install_v2(tables.as_ptr(), 1, 18 * 8, swapped.as_ptr(), 18) };
        assert_eq!(r, -2);
    }
}
