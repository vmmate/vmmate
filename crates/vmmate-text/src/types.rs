// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! Uniscribe's and GDI's C structures with their exact layouts (usp10.h, wingdi.h), shared by the
//! portable core and the faces. Bit fields are transparent integers with accessors.

#![allow(non_camel_case_types, non_snake_case, reason = "the Windows names")]

pub type HRESULT = i32;
pub const S_OK: HRESULT = 0;
pub const S_FALSE: HRESULT = 1;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
pub const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
/// MAKE_HRESULT(SEVERITY_ERROR, FACILITY_ITF, 0x200)
pub const USP_E_SCRIPT_NOT_IN_FONT: HRESULT = 0x8004_0200_u32 as i32;
pub const GDI_ERROR: u32 = 0xFFFF_FFFF;

/// Defines getters/setters for bit fields of a transparent integer.
macro_rules! bits {
    ($t:ident : $int:ty { $($get:ident / $set:ident : $shift:expr, $width:expr;)* }) => {
        impl $t {
            $(
                #[inline]
                #[must_use]
                pub const fn $get(&self) -> $int {
                    (self.0 >> $shift) & ((1 << $width) - 1)
                }
                #[inline]
                pub fn $set(&mut self, v: $int) {
                    let m: $int = ((1 << $width) - 1) << $shift;
                    self.0 = (self.0 & !m) | ((v << $shift) & m);
                }
            )*
        }
    };
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_CONTROL(pub u32);
bits!(SCRIPT_CONTROL: u32 {
    uDefaultLanguage / set_uDefaultLanguage: 0, 16;
    fContextDigits / set_fContextDigits: 16, 1;
    fInvertPreBoundDir / set_fInvertPreBoundDir: 17, 1;
    fInvertPostBoundDir / set_fInvertPostBoundDir: 18, 1;
    fLinkStringBefore / set_fLinkStringBefore: 19, 1;
    fLinkStringAfter / set_fLinkStringAfter: 20, 1;
    fNeutralOverride / set_fNeutralOverride: 21, 1;
    fNumericOverride / set_fNumericOverride: 22, 1;
    fLegacyBidiClass / set_fLegacyBidiClass: 23, 1;
    fMergeNeutralItems / set_fMergeNeutralItems: 24, 1;
    fUseStandardBidi / set_fUseStandardBidi: 25, 1;
});

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_STATE(pub u16);
bits!(SCRIPT_STATE: u16 {
    uBidiLevel / set_uBidiLevel: 0, 5;
    fOverrideDirection / set_fOverrideDirection: 5, 1;
    fInhibitSymSwap / set_fInhibitSymSwap: 6, 1;
    fCharShape / set_fCharShape: 7, 1;
    fDigitSubstitute / set_fDigitSubstitute: 8, 1;
    fInhibitLigate / set_fInhibitLigate: 9, 1;
    fDisplayZWG / set_fDisplayZWG: 10, 1;
    fArabicNumContext / set_fArabicNumContext: 11, 1;
    fGcpClusters / set_fGcpClusters: 12, 1;
    fReserved / set_fReserved: 13, 1;
    fEngineReserved / set_fEngineReserved: 14, 2;
});

/// `eScript` etc. in the first word, the [`SCRIPT_STATE`] in the second.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_ANALYSIS {
    pub w: u16,
    pub s: SCRIPT_STATE,
}
impl SCRIPT_ANALYSIS {
    #[inline]
    #[must_use]
    pub const fn eScript(&self) -> u16 {
        self.w & 0x3ff
    }
    #[inline]
    pub fn set_eScript(&mut self, v: u16) {
        self.w = (self.w & !0x3ff) | (v & 0x3ff);
    }
}
macro_rules! sa_flag {
    ($($get:ident / $set:ident : $bit:expr;)*) => {
        impl SCRIPT_ANALYSIS {
            $(
                #[inline]
                #[must_use]
                pub const fn $get(&self) -> u16 {
                    (self.w >> $bit) & 1
                }
                #[inline]
                pub fn $set(&mut self, v: u16) {
                    self.w = (self.w & !(1 << $bit)) | ((v & 1) << $bit);
                }
            )*
        }
    };
}
sa_flag! {
    fRTL / set_fRTL: 10;
    fLayoutRTL / set_fLayoutRTL: 11;
    fLinkBefore / set_fLinkBefore: 12;
    fLinkAfter / set_fLinkAfter: 13;
    fLogicalOrder / set_fLogicalOrder: 14;
    fNoGlyphIndex / set_fNoGlyphIndex: 15;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_ITEM {
    pub iCharPos: i32,
    pub a: SCRIPT_ANALYSIS,
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_VISATTR(pub u16);
bits!(SCRIPT_VISATTR: u16 {
    uJustification / set_uJustification: 0, 4;
    fClusterStart / set_fClusterStart: 4, 1;
    fDiacritic / set_fDiacritic: 5, 1;
    fZeroWidth / set_fZeroWidth: 6, 1;
    fReserved / set_fReserved: 7, 1;
    fShapeReserved / set_fShapeReserved: 8, 8;
});

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_LOGATTR(pub u8);
bits!(SCRIPT_LOGATTR: u8 {
    fSoftBreak / set_fSoftBreak: 0, 1;
    fWhiteSpace / set_fWhiteSpace: 1, 1;
    fCharStop / set_fCharStop: 2, 1;
    fWordStop / set_fWordStop: 3, 1;
    fInvalid / set_fInvalid: 4, 1;
});

/// Two DWORDs of bit fields (usp10.h order).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_PROPERTIES {
    pub d0: u32,
    pub d1: u32,
}
impl SCRIPT_PROPERTIES {
    /// From the fields in header order: langid, fNumeric, fComplex, fNeedsWordBreaking,
    /// fNeedsCaretInfo, bCharSet, fControl, fPrivateUseArea, fNeedsCharacterJustify,
    /// fInvalidGlyph, fInvalidLogAttr, fCDM, fAmbiguousCharSet, fClusterSizeVaries,
    /// fRejectInvalid.
    #[allow(
        clippy::too_many_arguments,
        clippy::fn_params_excessive_bools,
        reason = "the header's fields"
    )]
    #[must_use]
    pub const fn new(
        langid: u32,
        numeric: bool,
        complex: bool,
        word_breaking: bool,
        caret_info: bool,
        charset: u32,
        control: bool,
        pua: bool,
        char_justify: bool,
        invalid_glyph: bool,
        invalid_logattr: bool,
        cdm: bool,
        ambiguous_charset: bool,
        cluster_size_varies: bool,
        reject_invalid: bool,
    ) -> Self {
        let d0 = (langid & 0xffff)
            | (numeric as u32) << 16
            | (complex as u32) << 17
            | (word_breaking as u32) << 18
            | (caret_info as u32) << 19
            | (charset & 0xff) << 20
            | (control as u32) << 28
            | (pua as u32) << 29
            | (char_justify as u32) << 30
            | (invalid_glyph as u32) << 31;
        let d1 = (invalid_logattr as u32)
            | (cdm as u32) << 1
            | (ambiguous_charset as u32) << 2
            | (cluster_size_varies as u32) << 3
            | (reject_invalid as u32) << 4;
        Self { d0, d1 }
    }
    #[must_use]
    pub const fn langid(&self) -> u32 {
        self.d0 & 0xffff
    }
    #[must_use]
    pub const fn fNumeric(&self) -> bool {
        self.d0 >> 16 & 1 != 0
    }
    #[must_use]
    pub const fn fComplex(&self) -> bool {
        self.d0 >> 17 & 1 != 0
    }
    #[must_use]
    pub const fn fNeedsWordBreaking(&self) -> bool {
        self.d0 >> 18 & 1 != 0
    }
    #[must_use]
    pub const fn fNeedsCaretInfo(&self) -> bool {
        self.d0 >> 19 & 1 != 0
    }
    #[must_use]
    pub const fn bCharSet(&self) -> u32 {
        self.d0 >> 20 & 0xff
    }
    #[must_use]
    pub const fn fControl(&self) -> bool {
        self.d0 >> 28 & 1 != 0
    }
    #[must_use]
    pub const fn fPrivateUseArea(&self) -> bool {
        self.d0 >> 29 & 1 != 0
    }
    #[must_use]
    pub const fn fNeedsCharacterJustify(&self) -> bool {
        self.d0 >> 30 & 1 != 0
    }
    #[must_use]
    pub const fn fInvalidGlyph(&self) -> bool {
        self.d0 >> 31 & 1 != 0
    }
    #[must_use]
    pub const fn fInvalidLogAttr(&self) -> bool {
        self.d1 & 1 != 0
    }
    #[must_use]
    pub const fn fCDM(&self) -> bool {
        self.d1 >> 1 & 1 != 0
    }
    #[must_use]
    pub const fn fAmbiguousCharSet(&self) -> bool {
        self.d1 >> 2 & 1 != 0
    }
    #[must_use]
    pub const fn fClusterSizeVaries(&self) -> bool {
        self.d1 >> 3 & 1 != 0
    }
    #[must_use]
    pub const fn fRejectInvalid(&self) -> bool {
        self.d1 >> 4 & 1 != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_FONTPROPERTIES {
    pub cBytes: i32,
    pub wgBlank: u16,
    pub wgDefault: u16,
    pub wgInvalid: u16,
    pub wgKashida: u16,
    pub iKashidaWidth: i32,
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_CHARPROP(pub u16);
bits!(SCRIPT_CHARPROP: u16 {
    fCanGlyphAlone / set_fCanGlyphAlone: 0, 1;
});

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_GLYPHPROP {
    pub sva: SCRIPT_VISATTR,
    pub reserved: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GOFFSET {
    pub du: i32,
    pub dv: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ABC {
    pub abcA: i32,
    pub abcB: u32,
    pub abcC: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OPENTYPE_FEATURE_RECORD {
    pub tagFeature: u32,
    pub lParameter: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TEXTRANGE_PROPERTIES {
    pub potfRecords: *mut OPENTYPE_FEATURE_RECORD,
    pub cotfRecords: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SCRIPT_TABDEF {
    pub cTabStops: i32,
    pub iScale: i32,
    pub pTabStops: *mut i32,
    pub iTabOrigin: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCRIPT_DIGITSUBSTITUTE {
    /// `NationalDigitLanguage:16, TraditionalDigitLanguage:16`
    pub langs: u32,
    /// `DigitSubstitute:8`
    pub DigitSubstitute: u32,
    pub dwReserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LOGFONTW {
    pub lfHeight: i32,
    pub lfWidth: i32,
    pub lfEscapement: i32,
    pub lfOrientation: i32,
    pub lfWeight: i32,
    pub lfItalic: u8,
    pub lfUnderline: u8,
    pub lfStrikeOut: u8,
    pub lfCharSet: u8,
    pub lfOutPrecision: u8,
    pub lfClipPrecision: u8,
    pub lfQuality: u8,
    pub lfPitchAndFamily: u8,
    pub lfFaceName: [u16; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TEXTMETRICW {
    pub tmHeight: i32,
    pub tmAscent: i32,
    pub tmDescent: i32,
    pub tmInternalLeading: i32,
    pub tmExternalLeading: i32,
    pub tmAveCharWidth: i32,
    pub tmMaxCharWidth: i32,
    pub tmWeight: i32,
    pub tmOverhang: i32,
    pub tmDigitizedAspectX: i32,
    pub tmDigitizedAspectY: i32,
    pub tmFirstChar: u16,
    pub tmLastChar: u16,
    pub tmDefaultChar: u16,
    pub tmBreakChar: u16,
    pub tmItalic: u8,
    pub tmUnderlined: u8,
    pub tmStruckOut: u8,
    pub tmPitchAndFamily: u8,
    pub tmCharSet: u8,
}

/// The OUTLINETEXTMETRICW fields the core reads (the face copies them out of the real
/// structure). Add fields here when a port needs more of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutlineMetrics {
    /// `otmTextMetrics`
    pub otmTextMetrics: TEXTMETRICW,
    pub otmEMSquare: u32,
    pub otmAscent: i32,
    pub otmDescent: i32,
}

/// FONTSIGNATURE (NtGdiGetTextCharsetInfo).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FONTSIGNATURE {
    pub fsUsb: [u32; 4],
    pub fsCsb: [u32; 2],
}

/// `MS_MAKE_TAG('a','b','c','d')`: the OpenType tag as GDI's GetFontData wants it (little-endian
/// packing of the four bytes).
#[must_use]
pub const fn ms_tag(t: &[u8; 4]) -> u32 {
    (t[0] as u32) | (t[1] as u32) << 8 | (t[2] as u32) << 16 | (t[3] as u32) << 24
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        assert_eq!(size_of::<SCRIPT_ANALYSIS>(), 4);
        assert_eq!(size_of::<SCRIPT_ITEM>(), 8);
        assert_eq!(size_of::<SCRIPT_PROPERTIES>(), 8);
        assert_eq!(size_of::<SCRIPT_FONTPROPERTIES>(), 16);
        assert_eq!(size_of::<LOGFONTW>(), 92);
        assert_eq!(size_of::<TEXTMETRICW>(), 60);
        assert_eq!(size_of::<SCRIPT_GLYPHPROP>(), 4);
        let mut a = SCRIPT_ANALYSIS::default();
        a.set_eScript(0x51);
        a.set_fRTL(1);
        a.set_fNoGlyphIndex(1);
        assert_eq!(a.w, 0x51 | 1 << 10 | 1 << 15);
        a.s.set_uBidiLevel(3);
        a.s.set_fDigitSubstitute(1);
        assert_eq!(a.s.0, 3 | 1 << 8);
        assert_eq!(ms_tag(b"GSUB"), 0x4255_5347);
    }
}
