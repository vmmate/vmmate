// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/palette.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012,2016 Dmitry Timoshkov
//   Copyright 2016 Sebastian Lackner
//! Our IWICPalette (VMMATE_WIC2=1: the factory's CreatePalette), Wine's palette.c
//! answers over crate::palette.

use core::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
use windows::Win32::Graphics::Imaging::*;
use windows_core::{BOOL, GUID, Interface, Ref, Result, implement};

use super::guid;
use crate::fmt::Fmt;
use crate::palette::{kind, median_cut, predefined};

#[implement(IWICPalette)]
pub struct Palette {
    /// (WICBitmapPaletteType, colours)
    p: Mutex<(i32, Vec<u32>)>,
}

/// A new palette (Custom, no colours), guarded.
pub fn new() -> IWICPalette {
    super::guard::palette(
        Palette {
            p: Mutex::new((kind::CUSTOM as i32, Vec::new())),
        }
        .into(),
    )
}

impl Palette {
    fn lock(&self) -> std::sync::MutexGuard<'_, (i32, Vec<u32>)> {
        self.p
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

type ConvertFn =
    unsafe extern "system" fn(*const GUID, *mut c_void, *mut *mut c_void) -> windows_core::HRESULT;

/// The source as 24bppBGR (Wine's own WICConvertBitmapSource: it decides what converts).
fn to_bgr24(src: &IWICBitmapSource) -> Result<IWICBitmapSource> {
    // SAFETY: plain COM call
    if unsafe { src.GetPixelFormat()? } == GUID_WICPixelFormat24bppBGR {
        return Ok(src.clone());
    }
    let p = crate::WINDOWSCODECS
        .wine_proc("WICConvertBitmapSource")
        .ok_or(windows_core::Error::from(
            super::WINCODEC_ERR_COMPONENTNOTFOUND,
        ))?;
    let mut out = core::ptr::null_mut();
    // SAFETY: Wine's export with a borrowed source and our out-pointer, which takes its reference
    unsafe {
        let f: ConvertFn = core::mem::transmute(p);
        f(&guid(Fmt::Bgr24.guid()), src.as_raw(), &mut out).ok()?;
        Ok(IWICBitmapSource::from_raw(out))
    }
}

impl IWICPalette_Impl for Palette_Impl {
    fn InitializePredefined(&self, t: WICBitmapPaletteType, add_transparent: BOOL) -> Result<()> {
        let c = u32::try_from(t.0)
            .ok()
            .and_then(|t| predefined(t, add_transparent.as_bool()))
            .ok_or(windows_core::Error::from(E_INVALIDARG))?;
        *self.lock() = (t.0, c);
        Ok(())
    }

    fn InitializeCustom(&self, colors: *const u32, n: u32) -> Result<()> {
        let c = if n == 0 {
            Vec::new()
        } else {
            if colors.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let mut v = Vec::new();
            v.try_reserve_exact(n as usize)
                .map_err(|_| windows_core::Error::from(E_OUTOFMEMORY))?;
            // SAFETY: the caller's array of n colours (InitializeCustom's contract)
            v.extend_from_slice(unsafe { core::slice::from_raw_parts(colors, n as usize) });
            v
        };
        *self.lock() = (kind::CUSTOM as i32, c);
        Ok(())
    }

    fn InitializeFromBitmap(
        &self,
        src: Ref<IWICBitmapSource>,
        desired: u32,
        add_transparent: BOOL,
    ) -> Result<()> {
        let Some(src) = src.as_ref() else {
            return Err(E_INVALIDARG.into());
        };
        if !(2..=256).contains(&desired) {
            return Err(E_INVALIDARG.into());
        }
        let s = to_bgr24(src)?;
        let (mut w, mut h) = (0u32, 0u32);
        // SAFETY: plain COM calls into locals
        unsafe { s.GetSize(&mut w, &mut h)? };
        let stride =
            crate::fmt::row_bytes(w, 24).ok_or(windows_core::Error::from(E_OUTOFMEMORY))?;
        let size = stride
            .checked_mul(h as usize)
            .filter(|&n| n <= crate::fmt::MAX_FRAME_BYTES && u32::try_from(n).is_ok())
            .ok_or(windows_core::Error::from(E_OUTOFMEMORY))?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(size)
            .map_err(|_| windows_core::Error::from(E_OUTOFMEMORY))?;
        buf.resize(size, 0);
        let rc = WICRect {
            X: 0,
            Y: 0,
            Width: w as i32,
            Height: h as i32,
        };
        // SAFETY: our buffer of \`size\` bytes, rows of \`stride\`
        unsafe { s.CopyPixels(&rc, stride as u32, &mut buf)? };
        let t = add_transparent.as_bool();
        let mut c = median_cut(
            buf.chunks(stride.max(1)),
            w as usize,
            desired as usize - usize::from(t),
        );
        if c.is_empty() {
            return Err(E_OUTOFMEMORY.into());
        }
        if t {
            c.push(0);
        }
        *self.lock() = (kind::CUSTOM as i32, c);
        Ok(())
    }

    fn InitializeFromPalette(&self, src: Ref<IWICPalette>) -> Result<()> {
        let Some(src) = src.as_ref() else {
            return Err(E_INVALIDARG.into());
        };
        // SAFETY: plain COM calls into locals
        let (t, c) = unsafe {
            let t = src.GetType()?;
            let n = src.GetColorCount()?;
            let mut c = Vec::new();
            if n > 0 {
                c.try_reserve_exact(n as usize)
                    .map_err(|_| windows_core::Error::from(E_OUTOFMEMORY))?;
                c.resize(n as usize, 0);
                let mut got = 0;
                src.GetColors(&mut c, &mut got)?;
                c.truncate(got as usize);
            }
            (t, c)
        };
        *self.lock() = (t.0, c);
        Ok(())
    }

    fn GetType(&self) -> Result<WICBitmapPaletteType> {
        Ok(WICBitmapPaletteType(self.lock().0))
    }

    fn GetColorCount(&self) -> Result<u32> {
        Ok(self.lock().1.len() as u32)
    }

    fn GetColors(&self, n: u32, colors: *mut u32, actual: *mut u32) -> Result<()> {
        if colors.is_null() || actual.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let p = self.lock();
        let k = p.1.len().min(n as usize);
        // SAFETY: the caller's array of n >= k colours; checked out-pointer
        unsafe {
            core::ptr::copy_nonoverlapping(p.1.as_ptr(), colors, k);
            *actual = k as u32;
        }
        Ok(())
    }

    fn IsBlackWhite(&self) -> Result<BOOL> {
        Ok((self.lock().0 == kind::FIXED_BW as i32).into())
    }

    fn IsGrayscale(&self) -> Result<BOOL> {
        let t = self.lock().0 as u32;
        Ok(matches!(
            t,
            kind::FIXED_BW | kind::GRAY4 | kind::GRAY16 | kind::GRAY256
        )
        .into())
    }

    fn HasAlpha(&self) -> Result<BOOL> {
        Ok(self.lock().1.iter().any(|c| c >> 24 != 0xff).into())
    }
}
