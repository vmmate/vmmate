//! C mirrors of win32u's DIB engine types (`dlls/win32u/dibdrv/dibdrv.h`, `wine/gdi_driver.h`,
//! `ntgdi_private.h`) on the aarch64-apple-darwin unix side (LP64, Wine's `LONG`/`BOOL` are 32-bit).
//! The oracle tests assert the sizes and offsets against Wine's own compiler view.

/// `RECT`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// `POINT`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// `RGBQUAD`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RgbQuad {
    pub blue: u8,
    pub green: u8,
    pub red: u8,
    pub reserved: u8,
}

/// `struct gdi_image_bits`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GdiImageBits {
    pub ptr: *mut u8,
    pub is_copy: i32,
    pub free: Option<unsafe extern "C" fn(*mut GdiImageBits)>,
    pub param: *mut core::ffi::c_void,
}

/// `dib_info`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DibInfo {
    pub bit_count: i32,
    pub width: i32,
    pub height: i32,
    pub compression: i32,
    /// visible rectangle relative to the bitmap origin
    pub rect: Rect,
    /// bytes; negative for bottom-up DIBs (`bits.ptr` always points at the top-left corner)
    pub stride: i32,
    pub bits: GdiImageBits,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub red_shift: i32,
    pub green_shift: i32,
    pub blue_shift: i32,
    pub red_len: i32,
    pub green_len: i32,
    pub blue_len: i32,
    pub color_table: *const RgbQuad,
    pub color_table_size: u32,
    pub funcs: *const PrimitiveFuncs,
}

/// `rop_mask`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RopMask {
    pub and: u32,
    pub xor: u32,
}

/// `rop_mask_bits`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RopMaskBits {
    pub and: *mut core::ffi::c_void,
    pub xor: *mut core::ffi::c_void,
}

/// `struct bitblt_coords`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BitbltCoords {
    pub log_x: i32,
    pub log_y: i32,
    pub log_width: i32,
    pub log_height: i32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visrect: Rect,
    pub layout: u32,
}

/// `struct line_params`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LineParams {
    pub err_start: i32,
    pub err_add_1: i32,
    pub err_add_2: i32,
    pub bias: i32,
    pub length: u32,
    pub x_inc: i32,
    pub y_inc: i32,
    pub x_major: i32,
}

/// `struct stretch_params`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StretchParams {
    pub err_start: i32,
    pub err_add_1: i32,
    pub err_add_2: i32,
    pub length: u32,
    pub dst_inc: i32,
    pub src_inc: i32,
}

/// `struct intensity_range` (17 per glyph draw, indexed by the glyph's 0..16 coverage)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IntensityRange {
    pub r_min: u8,
    pub r_max: u8,
    pub g_min: u8,
    pub g_max: u8,
    pub b_min: u8,
    pub b_max: u8,
}

/// `struct font_gamma_ramp`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FontGammaRamp {
    pub gamma: u32,
    pub encode: [u8; 256],
    pub decode: [u8; 256],
}

/// `TRIVERTEX`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TriVertex {
    pub x: i32,
    pub y: i32,
    pub red: u16,
    pub green: u16,
    pub blue: u16,
    pub alpha: u16,
}

/// `BLENDFUNCTION` (passed by value)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BlendFunction {
    pub blend_op: u8,
    pub blend_flags: u8,
    pub source_constant_alpha: u8,
    pub alpha_format: u8,
}

pub type SolidRectsFn = unsafe extern "C" fn(*const DibInfo, i32, *const Rect, u32, u32);
pub type SolidLineFn =
    unsafe extern "C" fn(*const DibInfo, *const Point, *const LineParams, u32, u32);
pub type PatternRectsFn = unsafe extern "C" fn(
    *const DibInfo,
    i32,
    *const Rect,
    *const Point,
    *const DibInfo,
    *const RopMaskBits,
);
pub type CopyRectFn =
    unsafe extern "C" fn(*const DibInfo, *const Rect, *const DibInfo, *const Point, i32, i32);
pub type BlendRectsFn = unsafe extern "C" fn(
    *const DibInfo,
    i32,
    *const Rect,
    *const DibInfo,
    *const Point,
    BlendFunction,
);
pub type GradientRectFn =
    unsafe extern "C" fn(*const DibInfo, *const Rect, *const TriVertex, i32) -> i32;
pub type MaskRectFn =
    unsafe extern "C" fn(*const DibInfo, *const Rect, *const DibInfo, *const Point, i32);
pub type DrawGlyphFn = unsafe extern "C" fn(
    *const DibInfo,
    *const Rect,
    *const DibInfo,
    *const Point,
    u32,
    *const IntensityRange,
);
pub type DrawSubpixelGlyphFn = unsafe extern "C" fn(
    *const DibInfo,
    *const Rect,
    *const DibInfo,
    *const Point,
    u32,
    *const FontGammaRamp,
);
pub type GetPixelFn = unsafe extern "C" fn(*const DibInfo, i32, i32) -> u32;
pub type ColorrefToPixelFn = unsafe extern "C" fn(*const DibInfo, u32) -> u32;
pub type PixelToColorrefFn = unsafe extern "C" fn(*const DibInfo, u32) -> u32;
pub type ConvertToFn = unsafe extern "C" fn(*mut DibInfo, *const DibInfo, *const Rect, i32);
pub type CreateRopMasksFn = unsafe extern "C" fn(
    *const DibInfo,
    *const u8,
    *const RopMask,
    *const RopMask,
    *mut RopMaskBits,
);
pub type CreateDitherMasksFn = unsafe extern "C" fn(*const DibInfo, i32, u32, *mut RopMaskBits);
pub type StretchRowFn = unsafe extern "C" fn(
    *const DibInfo,
    *const Point,
    *const DibInfo,
    *const Point,
    *const StretchParams,
    i32,
    i32,
);
pub type HalftoneFn =
    unsafe extern "C" fn(*const DibInfo, *const BitbltCoords, *const DibInfo, *const BitbltCoords);

/// `primitive_funcs`: one table per pixel format in win32u (`funcs_8888`, `funcs_32`, ...).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PrimitiveFuncs {
    pub solid_rects: SolidRectsFn,
    pub solid_line: SolidLineFn,
    pub pattern_rects: PatternRectsFn,
    pub copy_rect: CopyRectFn,
    pub blend_rects: BlendRectsFn,
    pub gradient_rect: GradientRectFn,
    pub mask_rect: MaskRectFn,
    pub draw_glyph: DrawGlyphFn,
    pub draw_subpixel_glyph: DrawSubpixelGlyphFn,
    pub get_pixel: GetPixelFn,
    pub colorref_to_pixel: ColorrefToPixelFn,
    pub pixel_to_colorref: PixelToColorrefFn,
    pub convert_to: ConvertToFn,
    pub create_rop_masks: CreateRopMasksFn,
    pub create_dither_masks: CreateDitherMasksFn,
    pub stretch_row: StretchRowFn,
    pub shrink_row: StretchRowFn,
    pub halftone: HalftoneFn,
}

/// Slot names in table order (the kill switch `VMMATE_GDI_WINE=name,...` and the counters use them).
pub const SLOT_NAMES: [&str; 18] = [
    "solid_rects",
    "solid_line",
    "pattern_rects",
    "copy_rect",
    "blend_rects",
    "gradient_rect",
    "mask_rect",
    "draw_glyph",
    "draw_subpixel_glyph",
    "get_pixel",
    "colorref_to_pixel",
    "pixel_to_colorref",
    "convert_to",
    "create_rop_masks",
    "create_dither_masks",
    "stretch_row",
    "shrink_row",
    "halftone",
];

/// Every slot's byte offset in [`PrimitiveFuncs`], in [`SLOT_NAMES`] order: the install compares
/// them with the engine's `offsetof(primitive_funcs, ...)` list, so a reordered or changed C struct
/// is refused even when its size still matches.
pub const SLOT_OFFSETS: [u32; 18] = {
    use core::mem::offset_of;
    [
        offset_of!(PrimitiveFuncs, solid_rects) as u32,
        offset_of!(PrimitiveFuncs, solid_line) as u32,
        offset_of!(PrimitiveFuncs, pattern_rects) as u32,
        offset_of!(PrimitiveFuncs, copy_rect) as u32,
        offset_of!(PrimitiveFuncs, blend_rects) as u32,
        offset_of!(PrimitiveFuncs, gradient_rect) as u32,
        offset_of!(PrimitiveFuncs, mask_rect) as u32,
        offset_of!(PrimitiveFuncs, draw_glyph) as u32,
        offset_of!(PrimitiveFuncs, draw_subpixel_glyph) as u32,
        offset_of!(PrimitiveFuncs, get_pixel) as u32,
        offset_of!(PrimitiveFuncs, colorref_to_pixel) as u32,
        offset_of!(PrimitiveFuncs, pixel_to_colorref) as u32,
        offset_of!(PrimitiveFuncs, convert_to) as u32,
        offset_of!(PrimitiveFuncs, create_rop_masks) as u32,
        offset_of!(PrimitiveFuncs, create_dither_masks) as u32,
        offset_of!(PrimitiveFuncs, stretch_row) as u32,
        offset_of!(PrimitiveFuncs, shrink_row) as u32,
        offset_of!(PrimitiveFuncs, halftone) as u32,
    ]
};

/// Win32 constants the primitives use.
pub mod c {
    pub const BI_RGB: i32 = 0;
    pub const BI_BITFIELDS: i32 = 3;
    pub const R2_BLACK: i32 = 1;
    pub const R2_COPYPEN: i32 = 13;
    pub const R2_WHITE: i32 = 16;
    pub const STRETCH_ANDSCANS: i32 = 1;
    pub const STRETCH_ORSCANS: i32 = 2;
    pub const STRETCH_DELETESCANS: i32 = 3;
    pub const GRADIENT_FILL_RECT_H: i32 = 0;
    pub const GRADIENT_FILL_RECT_V: i32 = 1;
    pub const GRADIENT_FILL_TRIANGLE: i32 = 2;
    pub const AC_SRC_ALPHA: u8 = 1;
    pub const OVERLAP_RIGHT: i32 = 0x02;
    pub const OVERLAP_BELOW: i32 = 0x08;
}

const _: () = {
    assert!(core::mem::size_of::<DibInfo>() == 136);
    assert!(core::mem::offset_of!(DibInfo, bits) == 40);
    assert!(core::mem::offset_of!(DibInfo, red_mask) == 72);
    assert!(core::mem::offset_of!(DibInfo, color_table) == 112);
    assert!(core::mem::offset_of!(DibInfo, funcs) == 128);
    assert!(core::mem::size_of::<PrimitiveFuncs>() == 18 * 8);
    assert!(core::mem::size_of::<BitbltCoords>() == 52);
    assert!(core::mem::size_of::<IntensityRange>() == 6);
    assert!(core::mem::size_of::<FontGammaRamp>() == 516);
    assert!(core::mem::size_of::<TriVertex>() == 16);
    assert!(core::mem::size_of::<BlendFunction>() == 4);
};
