// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! What the text core asks of the device context: the GDI calls Wine's Uniscribe makes on its
//! HDC, as a trait. The gdi32 face implements it with Wine's gdi32/win32u (`gdi32_wine.dll`
//! exports, phase 1) and later on CoreText (phase 2); host tests use a mock over a font file.

use crate::types::{ABC, FONTSIGNATURE, LOGFONTW, OutlineMetrics, TEXTMETRICW};

/// `GGI_MARK_NONEXISTING_GLYPHS`
pub const GGI_MARK_NONEXISTING_GLYPHS: u32 = 1;

/// The selected font of a device context, plus the few drawing calls Uniscribe makes.
pub trait Dc {
    /// `NtGdiGetGlyphIndicesW(hdc, chars, n, out, flags)`; false on GDI_ERROR.
    fn glyph_indices(&self, chars: &[u16], out: &mut [u16], flags: u32) -> bool;
    /// `NtGdiGetFontData(hdc, tag, offset, buf, len)`: with `buf` None, the table size;
    /// `GDI_ERROR` (u32::MAX) when absent. `tag` is GDI's packing ([`crate::types::ms_tag`]),
    /// 0 for the whole font file.
    fn font_data(&self, tag: u32, offset: u32, buf: Option<&mut [u8]>) -> u32;
    /// `GetTextMetricsW`.
    fn text_metrics(&self) -> Option<TEXTMETRICW>;
    /// `GetOutlineTextMetricsW` (None for bitmap fonts).
    fn outline_metrics(&self) -> Option<OutlineMetrics>;
    /// `GetObjectW(GetCurrentObject(hdc, OBJ_FONT))`.
    fn logfont(&self) -> Option<LOGFONTW>;
    /// `GetCharABCWidthsI(hdc, 0, n, glyphs, abc)`; false on failure.
    fn char_abc_widths_i(&self, glyphs: &[u16], out: &mut [ABC]) -> bool;
    /// `GetCharWidthI(hdc, 0, n, glyphs, widths)`; false on failure.
    fn char_width_i(&self, glyphs: &[u16], out: &mut [i32]) -> bool;
    /// `GetCharABCWidthsW(hdc, c, c, abc)` for one character; false on failure.
    fn char_abc_width_w(&self, c: u32, out: &mut ABC) -> bool;
    /// `NtGdiGetTextCharsetInfo(hdc, &fs, 0)`: (charset, signature).
    fn text_charset_info(&self) -> (u32, FONTSIGNATURE);
    /// The DC state that maps logical to device units besides the font: graphics mode, mapping
    /// mode, window and viewport extents, and the world transform (as f32 bits). Font instances
    /// (glyph and width caches kept across script caches) are keyed by it. Zeros when unknown.
    fn transform_key(&self) -> [u32; 12] {
        [0; 12]
    }
}
