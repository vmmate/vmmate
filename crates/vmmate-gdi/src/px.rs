//! Pixel addressing of a [`DibInfo`] (Wine's `get_pixel_ptr_*`): `bits.ptr` is the top-left
//! corner, `rect` the visible rectangle inside the bitmap, `stride` bytes (negative bottom-up).
//! The addresses are computed with wrapping arithmetic; dereferencing them is the caller's
//! contract (win32u clips every rectangle to the DIB before it calls a primitive).

use crate::types::DibInfo;

#[inline]
fn byte_offset(d: &DibInfo, x_bytes: isize, y: i32) -> *mut u8 {
    d.bits
        .ptr
        .wrapping_offset((d.rect.top as isize + y as isize) * d.stride as isize + x_bytes)
}

/// `get_pixel_ptr_32`
#[inline]
pub fn p32(d: &DibInfo, x: i32, y: i32) -> *mut u32 {
    byte_offset(d, (d.rect.left as isize + x as isize) * 4, y).cast()
}

/// `get_pixel_ptr_24`
#[inline]
pub fn p24(d: &DibInfo, x: i32, y: i32) -> *mut u8 {
    byte_offset(d, (d.rect.left as isize + x as isize) * 3, y)
}

/// `get_pixel_ptr_16`
#[inline]
pub fn p16(d: &DibInfo, x: i32, y: i32) -> *mut u16 {
    byte_offset(d, (d.rect.left as isize + x as isize) * 2, y).cast()
}

/// `get_pixel_ptr_8`
#[inline]
pub fn p8(d: &DibInfo, x: i32, y: i32) -> *mut u8 {
    byte_offset(d, d.rect.left as isize + x as isize, y)
}

/// `get_pixel_ptr_4` (C's `/ 2` truncates toward zero)
#[inline]
pub fn p4(d: &DibInfo, x: i32, y: i32) -> *mut u8 {
    byte_offset(d, ((d.rect.left + x) / 2) as isize, y)
}

/// `get_pixel_ptr_1`
#[inline]
pub fn p1(d: &DibInfo, x: i32, y: i32) -> *mut u8 {
    byte_offset(d, ((d.rect.left + x) / 8) as isize, y)
}

/// `stride / 4` in pixels of 32 bits (C integer division)
#[inline]
pub fn s32(d: &DibInfo) -> isize {
    (d.stride / 4) as isize
}

/// `stride / 2`
#[inline]
pub fn s16(d: &DibInfo) -> isize {
    (d.stride / 2) as isize
}
