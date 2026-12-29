// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/converter.c
//   Copyright 2009 Vincent Povirk
//   Copyright 2016 Dmitry Timoshkov
//! Our IWICFormatConverter: conversions `convert::supported` covers run here, in bands of source
//! rows (reading our own frames' pixels in place, any other source through CopyPixels); any other
//! pair is handed to Wine's converter, made at Initialize and used for every later call.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_OUTOFMEMORY, WINCODEC_ERR_NOTINITIALIZED, WINCODEC_ERR_WRONGSTATE,
};
use windows::Win32::Graphics::Imaging::*;
use windows_core::{BOOL, GUID, Interface, Ref, Result, implement};

use super::decoder::Frame;
use super::{dst_buf, fmt_of, guid, invalid, rect_arg, wine};
use crate::convert;
use crate::fmt::{self, Fmt};
use crate::rect::{self, Converted, Via};

enum State {
    Empty,
    Ours {
        src: IWICBitmapSource,
        sf: Fmt,
        df: Fmt,
        w: u32,
        h: u32,
        /// the source's palette, or the error reading it gave: Wine's converter reads it in
        /// CopyPixels, so Initialize succeeds and CopyPixels answers that error (diff-fuzz wic
        /// regress case 7: an 8-bit BMP whose palette is cut short)
        pal: Result<Vec<u32>>,
    },
    /// Initialize failed: what Wine's converter does then (WRONGSTATE for palette and pixels)
    Failed,
    Wine(IWICFormatConverter),
}

#[implement(IWICFormatConverter)]
pub struct Converter {
    state: Mutex<State>,
}

impl Converter {
    pub fn new() -> Self {
        Converter {
            state: Mutex::new(State::Empty),
        }
    }
}

/// Wine's converter's verdict per (source, destination) format for the plain case (no dither,
/// no palette): 0 not asked yet, 1 accepted, 2 refused. Asking Wine costs a converter object and
/// its Initialize per conversion, more than an icon's pixels; the verdict depends only on the pair.
static VERDICT: [[AtomicU8; fmt::ALL.len()]; fmt::ALL.len()] =
    [const { [const { AtomicU8::new(0) }; fmt::ALL.len()] }; fmt::ALL.len()];
/// Wine's converter's CanConvert per pair (WICConvertBitmapSource), same encoding.
static CAN: [[AtomicU8; fmt::ALL.len()]; fmt::ALL.len()] =
    [const { [const { AtomicU8::new(0) }; fmt::ALL.len()] }; fmt::ALL.len()];

fn slot(
    t: &'static [[AtomicU8; fmt::ALL.len()]; fmt::ALL.len()],
    s: Fmt,
    d: Fmt,
) -> &'static AtomicU8 {
    &t[s as usize][d as usize]
}

/// Bytes of source rows converted per band: about L1 (128 KiB data cache on P cores, half of it).
const BAND_BYTES: usize = 64 << 10;

impl IWICBitmapSource_Impl for Converter_Impl {
    fn GetSize(&self, w: *mut u32, h: *mut u32) -> Result<()> {
        // SAFETY: plain COM calls / checked out-pointers
        unsafe {
            match &*self.lock() {
                State::Empty | State::Failed => Err(WINCODEC_ERR_NOTINITIALIZED.into()),
                State::Ours { src, .. } => src.GetSize(w, h),
                State::Wine(c) => c.GetSize(w, h),
            }
        }
    }

    fn GetPixelFormat(&self) -> Result<GUID> {
        // SAFETY: plain COM call
        unsafe {
            match &*self.lock() {
                State::Empty | State::Failed => Err(WINCODEC_ERR_NOTINITIALIZED.into()),
                State::Ours { df, .. } => Ok(guid(df.guid())),
                State::Wine(c) => c.GetPixelFormat(),
            }
        }
    }

    fn GetResolution(&self, x: *mut f64, y: *mut f64) -> Result<()> {
        // SAFETY: plain COM calls
        unsafe {
            match &*self.lock() {
                State::Empty | State::Failed => Err(WINCODEC_ERR_NOTINITIALIZED.into()),
                State::Ours { src, .. } => src.GetResolution(x, y),
                State::Wine(c) => c.GetResolution(x, y),
            }
        }
    }

    fn CopyPalette(&self, p: Ref<IWICPalette>) -> Result<()> {
        let p = p.ok()?;
        // SAFETY: plain COM calls. Ours converts to non-indexed formats without a palette of its
        // own: the source's palette, as Wine's converter answers then.
        unsafe {
            match &*self.lock() {
                State::Empty | State::Failed => Err(WINCODEC_ERR_WRONGSTATE.into()),
                State::Ours { src, .. } => src.CopyPalette(p),
                State::Wine(c) => c.CopyPalette(p),
            }
        }
    }

    fn CopyPixels(&self, rc: *const WICRect, stride: u32, size: u32, buf: *mut u8) -> Result<()> {
        let (src, sf, df, w, h, pal) = match &*self.lock() {
            State::Empty | State::Failed => return Err(WINCODEC_ERR_WRONGSTATE.into()),
            State::Wine(c) => {
                // SAFETY: plain COM call with the caller's arguments
                return unsafe {
                    (Interface::vtable(c).base__.CopyPixels)(
                        Interface::as_raw(c),
                        rc,
                        stride,
                        size,
                        buf,
                    )
                    .ok()
                };
            }
            State::Ours {
                src,
                sf,
                df,
                w,
                h,
                pal,
            } => (src.clone(), *sf, *df, *w, *h, pal.clone()),
        };
        let pal = pal?;
        let rc = rect_arg(rc);
        // SAFETY: CopyPixels' contract
        let dst = unsafe { dst_buf(buf, size)? };
        // our frame: convert from its pixels in place
        if let Ok(f) = src.cast_object_ref::<Frame>()
            && f.s.has_rows()
            && rect::convert_rect(sf, |y| f.s.row(y), w, h, df, rc, stride, dst, &pal)
                .map_err(invalid)?
                == Converted::Done
        {
            return Ok(());
        }
        // any other source: bands of rows through CopyPixels, each converted as a source of its own
        let copy = |r: rect::Rect, s: u32, b: &mut [u8]| {
            let br = WICRect {
                X: r.x,
                Y: r.y,
                Width: r.w,
                Height: r.h,
            };
            // SAFETY: b holds r.h rows of s bytes (rect::convert_via)
            unsafe { src.CopyPixels(&br, s, b) }
        };
        rect::convert_via(sf, w, h, df, rc, stride, dst, &pal, BAND_BYTES, copy).map_err(
            |e| match e {
                Via::Invalid => E_INVALIDARG.into(),
                Via::NoMem => E_OUTOFMEMORY.into(),
                Via::Source(e) => e,
            },
        )
    }
}

impl Converter_Impl {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl IWICFormatConverter_Impl for Converter_Impl {
    fn Initialize(
        &self,
        source: Ref<IWICBitmapSource>,
        dst: *const GUID,
        dither: WICBitmapDitherType,
        palette: Ref<IWICPalette>,
        alpha: f64,
        translate: WICBitmapPaletteType,
    ) -> Result<()> {
        let src = source.ok()?;
        if dst.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let mut st = self.lock();
        if !matches!(*st, State::Empty | State::Failed) {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        // SAFETY: plain COM calls; dst checked above
        unsafe {
            // Wine's converter decides what is accepted (and its error codes): ours then does the
            // pixels when it covers the pair, Wine's otherwise. The plain case's verdict is cached.
            let sfg = src.GetPixelFormat()?;
            let (sf, df) = (fmt_of(&sfg), fmt_of(&*dst));
            let ours = match (sf, df) {
                (Some(s), Some(d)) if convert::supported(s, d) && palette.is_none() => Some((s, d)),
                _ => None,
            };
            let cached = ours
                .filter(|_| dither == WICBitmapDitherTypeNone)
                .map(|(s, d)| slot(&VERDICT, s, d));
            let mut wine_conv = None;
            if cached.is_none_or(|v| v.load(Ordering::Relaxed) != 1) {
                let c = wine()?.CreateFormatConverter()?;
                let r = c.Initialize(src, dst, dither, palette.as_ref(), alpha, translate);
                if let Some(v) = cached {
                    v.store(if r.is_ok() { 1 } else { 2 }, Ordering::Relaxed);
                }
                if r.is_err() {
                    *st = State::Failed;
                }
                r?;
                wine_conv = Some(c);
            }
            if let Some((sf, df)) = ours {
                let pal = if sf.indexed() {
                    (|| {
                        let p = wine()?.CreatePalette()?;
                        src.CopyPalette(&p)?;
                        let n = p.GetColorCount()?;
                        let mut c = vec![0u32; n as usize];
                        let mut got = 0;
                        p.GetColors(&mut c, &mut got)?;
                        c.truncate(got as usize);
                        Ok(c)
                    })()
                } else {
                    Ok(convert::gray_palette(sf).unwrap_or_default())
                };
                let (mut w, mut h) = (0, 0);
                src.GetSize(&mut w, &mut h)?;
                *st = State::Ours {
                    src: src.clone(),
                    sf,
                    df,
                    w,
                    h,
                    pal,
                };
                return Ok(());
            }
            *st = State::Wine(wine_conv.ok_or_else(|| windows_core::Error::from(E_INVALIDARG))?);
        }
        Ok(())
    }

    fn CanConvert(&self, s: *const GUID, d: *const GUID) -> Result<BOOL> {
        // SAFETY: plain COM calls with the caller's arguments
        unsafe { wine()?.CreateFormatConverter()?.CanConvert(s, d) }
    }
}

/// WICConvertBitmapSource as Wine's (info.c): the source itself only when it already is `dst`, else
/// a converter that says it can convert the pair and initializes; ours. BlackWhite and 1bppIndexed
/// are different formats there: the result reports `dst` (Wine 11.18 and Windows, Wine's
/// converter.c:368 "BlackWhite -> 1bppIndexed").
/// An error means "not here": the export then goes to Wine's, which gives Wine's answer.
pub fn convert_source(dst: &GUID, src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
    // SAFETY: plain COM calls
    unsafe {
        let sf = src.GetPixelFormat()?;
        if sf == *dst {
            return Ok(src.clone());
        }
        let can = match (fmt_of(&sf), fmt_of(dst)) {
            (Some(s), Some(d)) => Some(slot(&CAN, s, d)),
            _ => None,
        };
        let ok = match can.map(|c| c.load(Ordering::Relaxed)) {
            Some(1) => true,
            Some(2) => false,
            _ => {
                let ok = wine()?
                    .CreateFormatConverter()?
                    .CanConvert(&sf, dst)?
                    .as_bool();
                if let Some(c) = can {
                    c.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
                }
                ok
            }
        };
        if !ok {
            return Err(super::WINCODEC_ERR_COMPONENTNOTFOUND.into());
        }
        let c = super::guard::converter(Converter::new().into());
        c.Initialize(
            src,
            dst,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )?;
        c.cast()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[implement(IWICBitmapSource)]
    struct Fixed(GUID);

    impl IWICBitmapSource_Impl for Fixed_Impl {
        fn GetSize(&self, w: *mut u32, h: *mut u32) -> Result<()> {
            // SAFETY: the caller's out-pointers
            unsafe { (*w, *h) = (8, 1) };
            Ok(())
        }
        fn GetPixelFormat(&self) -> Result<GUID> {
            Ok(self.0)
        }
        fn GetResolution(&self, x: *mut f64, y: *mut f64) -> Result<()> {
            // SAFETY: the caller's out-pointers
            unsafe { (*x, *y) = (96.0, 96.0) };
            Ok(())
        }
        fn CopyPalette(&self, _p: Ref<IWICPalette>) -> Result<()> {
            Err(WINCODEC_ERR_WRONGSTATE.into())
        }
        fn CopyPixels(
            &self,
            _rc: *const WICRect,
            _stride: u32,
            _size: u32,
            _buf: *mut u8,
        ) -> Result<()> {
            Err(WINCODEC_ERR_WRONGSTATE.into())
        }
    }

    /// Wine's converter.c:368: BlackWhite -> 1bppIndexed and back is a
    /// conversion, never the source returned as is (it would report the source's format).
    #[test]
    fn one_bit_formats_are_not_the_same_format() {
        for (s, d) in [
            (
                GUID_WICPixelFormatBlackWhite,
                GUID_WICPixelFormat1bppIndexed,
            ),
            (
                GUID_WICPixelFormat1bppIndexed,
                GUID_WICPixelFormatBlackWhite,
            ),
        ] {
            let src: IWICBitmapSource = Fixed(s).into();
            if let Ok(got) = convert_source(&d, &src) {
                assert_ne!(
                    got.as_raw(),
                    src.as_raw(),
                    "{s:?} -> {d:?}: the source itself"
                );
                // SAFETY: plain COM call
                assert_eq!(unsafe { got.GetPixelFormat() }.ok(), Some(d));
            }
        }
        let src: IWICBitmapSource = Fixed(GUID_WICPixelFormatBlackWhite).into();
        let same = convert_source(&GUID_WICPixelFormatBlackWhite, &src).unwrap();
        assert_eq!(same.as_raw(), src.as_raw());
    }
}
