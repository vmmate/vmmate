// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi32/LICENSE)
//! vmmate's gdi32.dll face (docs/designs/wine-exit.md §9): gdi32's Uniscribe exports
//! (`Script*`, which usp10.dll forwards to gdi32 and user32/comctl32's edit controls import from
//! it) served by `vmmate-text` on every face; every other gdi32 export goes to Wine's gdi32
//! (`gdi32_wine.dll`) through the generated front.
//!
//! Rust and Wine objects coexist: our script caches and string analyses start with a magic word
//! (`usp::CACHE_MAGIC`, `usp::SSA_MAGIC`); a call that gets one of Wine's (made while a kill
//! switch routed some export to Wine) goes to Wine. Scripts the Rust shaper does not cover yet
//! decline to Wine: a string analysis as a whole (decided after itemizing), a ScriptShape/Place
//! call on one of our caches through that cache's own Wine cache (`ScriptCache::wine_cache`).

use core::ffi::c_void;

use vmmate_text::types::*;

pub mod gdi;
mod imp;

type H = *mut c_void;

vmmate_modrt::exports! {
    module GDI32 = "gdi32";
    fn ScriptGetProperties(props: *mut *const *const SCRIPT_PROPERTIES, num: *mut i32) -> HRESULT => imp::get_properties;
    fn ScriptFreeCache(psc: *mut H) -> HRESULT => imp::free_cache;
    fn ScriptGetFontProperties(hdc: H, psc: *mut H, sfp: *mut SCRIPT_FONTPROPERTIES) -> HRESULT => imp::get_font_properties;
    fn ScriptCacheGetHeight(hdc: H, psc: *mut H, height: *mut i32) -> HRESULT => imp::cache_get_height;
    fn ScriptGetGlyphABCWidth(hdc: H, psc: *mut H, glyph: u16, abc: *mut ABC) -> HRESULT => imp::get_glyph_abc_width;
    fn ScriptGetCMap(hdc: H, psc: *mut H, chars: *const u16, n: i32, flags: u32, glyphs: *mut u16) -> HRESULT => imp::get_cmap;
    fn ScriptShape(hdc: H, psc: *mut H, chars: *const u16, n: i32, max_glyphs: i32, sa: *mut SCRIPT_ANALYSIS,
        glyphs: *mut u16, log_clust: *mut u16, sva: *mut SCRIPT_VISATTR, n_glyphs: *mut i32) -> HRESULT => imp::shape;
    fn ScriptShapeOpenType(hdc: H, psc: *mut H, sa: *mut SCRIPT_ANALYSIS, tag_script: u32, tag_lang: u32,
        range_chars: *mut i32, range_props: *mut *mut TEXTRANGE_PROPERTIES, n_ranges: i32, chars: *const u16, n: i32,
        max_glyphs: i32, log_clust: *mut u16, char_props: *mut SCRIPT_CHARPROP, glyphs: *mut u16,
        glyph_props: *mut SCRIPT_GLYPHPROP, n_glyphs: *mut i32) -> HRESULT => imp::shape_open_type;
    fn ScriptPlace(hdc: H, psc: *mut H, glyphs: *const u16, n: i32, sva: *const SCRIPT_VISATTR, sa: *mut SCRIPT_ANALYSIS,
        adv: *mut i32, goffset: *mut GOFFSET, abc: *mut ABC) -> HRESULT => imp::place;
    fn ScriptPlaceOpenType(hdc: H, psc: *mut H, sa: *mut SCRIPT_ANALYSIS, tag_script: u32, tag_lang: u32,
        range_chars: *mut i32, range_props: *mut *mut TEXTRANGE_PROPERTIES, n_ranges: i32, chars: *const u16,
        log_clust: *mut u16, char_props: *mut SCRIPT_CHARPROP, n_chars: i32, glyphs: *const u16,
        glyph_props: *const SCRIPT_GLYPHPROP, n: i32, adv: *mut i32, goffset: *mut GOFFSET, abc: *mut ABC) -> HRESULT
        => imp::place_open_type;
    fn ScriptTextOut(hdc: H, psc: *mut H, x: i32, y: i32, options: u32, rect: *const RECT, sa: *const SCRIPT_ANALYSIS,
        reserved: *const u16, ireserved: i32, glyphs: *const u16, n: i32, adv: *const i32, justify: *const i32,
        goffset: *const GOFFSET) -> HRESULT => imp::text_out;
    fn ScriptCPtoX(cp: i32, trailing: i32, n_chars: i32, n_glyphs: i32, log_clust: *const u16, sva: *const SCRIPT_VISATTR,
        adv: *const i32, sa: *const SCRIPT_ANALYSIS, x: *mut i32) -> HRESULT => imp::cp_to_x;
    fn ScriptXtoCP(x: i32, n_chars: i32, n_glyphs: i32, log_clust: *const u16, sva: *const SCRIPT_VISATTR,
        adv: *const i32, sa: *const SCRIPT_ANALYSIS, cp: *mut i32, trailing: *mut i32) -> HRESULT => imp::x_to_cp;
    fn ScriptGetLogicalWidths(sa: *const SCRIPT_ANALYSIS, n_chars: i32, n_glyphs: i32, adv: *const i32,
        log_clust: *const u16, sva: *const SCRIPT_VISATTR, widths: *mut i32) -> HRESULT => imp::get_logical_widths;
    fn ScriptApplyLogicalWidth(dx: *const i32, n_chars: i32, n_glyphs: i32, log_clust: *const u16,
        sva: *const SCRIPT_VISATTR, adv: *const i32, sa: *const SCRIPT_ANALYSIS, abc: *mut ABC, justify: *mut i32) -> HRESULT
        => imp::apply_logical_width;
    fn ScriptJustify(sva: *const SCRIPT_VISATTR, adv: *const i32, n: i32, dx: i32, min_kashida: i32, justify: *mut i32)
        -> HRESULT => imp::justify;
    fn ScriptItemize(chars: *const u16, n: i32, max_items: i32, control: *const SCRIPT_CONTROL, state: *const SCRIPT_STATE,
        items: *mut SCRIPT_ITEM, n_items: *mut i32) -> HRESULT => imp::itemize;
    fn ScriptItemizeOpenType(chars: *const u16, n: i32, max_items: i32, control: *const SCRIPT_CONTROL,
        state: *const SCRIPT_STATE, items: *mut SCRIPT_ITEM, tags: *mut u32, n_items: *mut i32) -> HRESULT
        => imp::itemize_open_type;
    fn ScriptIsComplex(chars: *const u16, n: i32, flags: u32) -> HRESULT => imp::is_complex;
    fn ScriptLayout(runs: i32, levels: *const u8, vis_to_log: *mut i32, log_to_vis: *mut i32) -> HRESULT => imp::layout;
    fn ScriptBreak(chars: *const u16, n: i32, sa: *const SCRIPT_ANALYSIS, la: *mut SCRIPT_LOGATTR) -> HRESULT => imp::brk;
    fn ScriptStringAnalyse(hdc: H, string: *const c_void, n: i32, n_glyphs: i32, charset: i32, flags: u32, req_width: i32,
        control: *mut SCRIPT_CONTROL, state: *mut SCRIPT_STATE, dx: *const i32, tabdef: *mut SCRIPT_TABDEF,
        in_class: *const u8, pssa: *mut H) -> HRESULT => imp::string_analyse;
    fn ScriptStringFree(pssa: *mut H) -> HRESULT => imp::string_free;
    fn ScriptStringOut(ssa: H, x: i32, y: i32, options: u32, rect: *const RECT, min_sel: i32, max_sel: i32, disabled: i32)
        -> HRESULT => imp::string_out;
    fn ScriptStringCPtoX(ssa: H, cp: i32, trailing: i32, x: *mut i32) -> HRESULT => imp::string_cp_to_x;
    fn ScriptStringXtoCP(ssa: H, x: i32, cp: *mut i32, trailing: *mut i32) -> HRESULT => imp::string_x_to_cp;
    fn ScriptStringGetLogicalWidths(ssa: H, dx: *mut i32) -> HRESULT => imp::string_logical_widths;
    fn ScriptStringValidate(ssa: H) -> HRESULT => imp::string_validate;
    fn ScriptString_pSize(ssa: H) -> *const SIZE => imp::string_p_size;
    fn ScriptString_pLogAttr(ssa: H) -> *const SCRIPT_LOGATTR => imp::string_p_log_attr;
    fn ScriptString_pcOutChars(ssa: H) -> *const i32 => imp::string_pc_out_chars;
    fn ScriptStringGetOrder(ssa: H, order: *mut u32) -> HRESULT => imp::string_get_order;
}

#[cfg(test)]
mod tests;
