// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The COM face (windows-rs): our factory, decoders, frames and converter, and the way to Wine's
//! copy (windowscodecs_wine.dll) for everything they do not do themselves. Objects only ever meet
//! through interface calls, so ours and Wine's mix freely.

use core::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    IClassFactory, IStream, STATFLAG_NONAME, STREAM_SEEK_CUR, STREAM_SEEK_SET,
};
use windows_core::{GUID, Interface, Result};

use crate::fmt::{self, Fmt};
use crate::rect::{self, Invalid, Rect};

pub mod converter;
pub mod decoder;
pub mod encoder;
pub mod factory;
pub mod guard;
pub mod hw;
pub mod info;
pub mod memstream;
pub mod metadata;
pub mod multi;
pub mod palette;
pub mod reg;
pub mod wrap;

/// The level a process runs this module at (docs/designs/wic-guard-only.md).
/// The set is installed when an environment is made, so the switches the process itself sees
/// decide: the whole module only when VMMATE_WIC=1 reaches it, the guard-only level only when
/// VMMATE_WIC_GUARD=1 does (VMMATE_WIC=1 wins), and with neither every export goes to Wine's copy,
/// as bcrypt's set does with its switch off. The kill switch VMMATE_WINDOWSCODECS_WINE wins over both.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Level {
    /// Every export is Wine's: the kill switch, or neither switch.
    Wine { killed: bool },
    /// The factory only screens files before Wine's decoders; Wine's BMP, ICO and DDS classes
    /// behind the same screen; every other class, decode, converter and export is Wine's.
    GuardOnly,
    /// The whole module.
    Full,
}

/// This process's Level, read once.
pub(crate) fn level() -> Level {
    static L: OnceLock<Level> = OnceLock::new();
    *L.get_or_init(|| {
        level_of(
            crate::WINDOWSCODECS.killed("DllGetClassObject"),
            std::env::var("VMMATE_WIC_GUARD").ok().as_deref(),
            std::env::var("VMMATE_WIC").ok().as_deref(),
        )
    })
}

/// level for the kill switch and the two switches' values.
fn level_of(killed: bool, guard: Option<&str>, wic: Option<&str>) -> Level {
    let on = |v: Option<&str>| v.map(str::trim) == Some("1");
    if killed {
        Level::Wine { killed: true }
    } else if on(wic) {
        Level::Full
    } else if on(guard) {
        Level::GuardOnly
    } else {
        Level::Wine { killed: false }
    }
}

/// Whether this process runs the guard-only level.
pub(crate) fn guard_only() -> bool {
    level() == Level::GuardOnly
}

/// The level's name as the harness reads it (lib.rs imp::attach).
pub(crate) fn level_name(l: Level, wic2: bool) -> &'static str {
    match l {
        Level::Wine { killed: true } => "wine (VMMATE_WINDOWSCODECS_WINE)",
        Level::Wine { killed: false } => "wine (neither VMMATE_WIC=1 nor VMMATE_WIC_GUARD=1)",
        Level::GuardOnly => "guard-only",
        Level::Full if wic2 => "full+wic2",
        Level::Full => "full",
    }
}

pub(crate) fn guid(g: fmt::Guid) -> GUID {
    GUID {
        data1: g.d1,
        data2: g.d2,
        data3: g.d3,
        data4: g.d4,
    }
}

pub(crate) fn from_guid(g: &GUID) -> fmt::Guid {
    fmt::Guid {
        d1: g.data1,
        d2: g.data2,
        d3: g.data3,
        d4: g.data4,
    }
}

pub(crate) fn fmt_of(g: &GUID) -> Option<Fmt> {
    Fmt::from_guid(&from_guid(g))
}

// our GUID tables against windows-rs' (a typo here would silently route formats wrongly)
const _: () = {
    const fn same(a: fmt::Guid, b: GUID) -> bool {
        let mut i = 0;
        while i < 8 {
            if a.d4[i] != b.data4[i] {
                return false;
            }
            i += 1;
        }
        a.d1 == b.data1 && a.d2 == b.data2 && a.d3 == b.data3
    }
    assert!(same(Fmt::Indexed1.guid(), GUID_WICPixelFormat1bppIndexed));
    assert!(same(Fmt::BlackWhite.guid(), GUID_WICPixelFormatBlackWhite));
    assert!(same(Fmt::Gray16.guid(), GUID_WICPixelFormat16bppGray));
    assert!(same(Fmt::Bgr565.guid(), GUID_WICPixelFormat16bppBGR565));
    assert!(same(Fmt::Bgr24.guid(), GUID_WICPixelFormat24bppBGR));
    assert!(same(Fmt::Rgb24.guid(), GUID_WICPixelFormat24bppRGB));
    assert!(same(Fmt::Pbgra32.guid(), GUID_WICPixelFormat32bppPBGRA));
    assert!(same(Fmt::Rgba32.guid(), GUID_WICPixelFormat32bppRGBA));
    assert!(same(Fmt::Prgba32.guid(), GUID_WICPixelFormat32bppPRGBA));
    assert!(same(Fmt::Rgb48.guid(), GUID_WICPixelFormat48bppRGB));
    assert!(same(Fmt::Rgba64.guid(), GUID_WICPixelFormat64bppRGBA));
    assert!(same(fmt::container::PNG, GUID_ContainerFormatPng));
    assert!(same(fmt::container::JPEG, GUID_ContainerFormatJpeg));
    assert!(same(fmt::container::BMP, GUID_ContainerFormatBmp));
    assert!(same(fmt::container::HEIF, GUID_ContainerFormatHeif));
    assert!(same(fmt::clsid::HEIF_DECODER, CLSID_WICHeifDecoder));
    assert!(same(Fmt::Bgr32.guid(), GUID_WICPixelFormat32bppBGR));
    assert!(same(Fmt::Bgra32.guid(), GUID_WICPixelFormat32bppBGRA));
    assert!(same(fmt::clsid::PNG_DECODER, CLSID_WICPngDecoder));
    assert!(same(fmt::clsid::JPEG_DECODER, CLSID_WICJpegDecoder));
    assert!(same(fmt::clsid::BMP_DECODER, CLSID_WICBmpDecoder));
    assert!(same(fmt::clsid::IMAGING_FACTORY, CLSID_WICImagingFactory));
    assert!(same(fmt::clsid::IMAGING_FACTORY2, CLSID_WICImagingFactory2));
    assert!(same(fmt::container::GIF, GUID_ContainerFormatGif));
    assert!(same(fmt::container::ICO, GUID_ContainerFormatIco));
    assert!(same(fmt::container::TIFF, GUID_ContainerFormatTiff));
    assert!(same(fmt::clsid::GIF_DECODER, CLSID_WICGifDecoder));
    assert!(same(fmt::clsid::ICO_DECODER, CLSID_WICIcoDecoder));
    assert!(same(fmt::clsid::TIFF_DECODER, CLSID_WICTiffDecoder));
    assert!(same(fmt::clsid::PNG_ENCODER, CLSID_WICPngEncoder));
    assert!(same(fmt::clsid::BMP_ENCODER, CLSID_WICBmpEncoder));
    assert!(same(fmt::clsid::JPEG_ENCODER, CLSID_WICJpegEncoder));
    assert!(same(fmt::clsid::TIFF_ENCODER, CLSID_WICTiffEncoder));
    assert!(same(fmt::clsid::IFD_READER, CLSID_WICIfdMetadataReader));
    assert!(same(fmt::clsid::EXIF_READER, CLSID_WICExifMetadataReader));
    assert!(same(fmt::clsid::GPS_READER, CLSID_WICGpsMetadataReader));
    assert!(same(fmt::clsid::APP1_READER, CLSID_WICApp1MetadataReader));
    assert!(same(fmt::clsid::XMP_READER, CLSID_WICXMPMetadataReader));
};

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> windows_core::HRESULT;

/// Wine's imaging factory (from windowscodecs_wine.dll's DllGetClassObject), one per process;
/// None when Wine's copy is missing (then forwarded methods fail, ours still work).
pub(crate) fn wine_factory() -> Option<IWICImagingFactory> {
    static F: OnceLock<usize> = OnceLock::new();
    let raw = *F.get_or_init(|| {
        let Ok(cf) = wine_class(&CLSID_WICImagingFactory2) else {
            return 0;
        };
        // SAFETY: Wine's class factory; the factory is kept for the process (never released)
        match unsafe {
            cf.CreateInstance::<Option<&windows_core::IUnknown>, IWICImagingFactory>(None)
        } {
            Ok(f) => f.into_raw() as usize,
            Err(_) => 0,
        }
    });
    // SAFETY: a factory pointer we hold a reference on for the process
    (raw != 0)
        .then(|| unsafe { IWICImagingFactory::from_raw_borrowed(&(raw as *mut c_void)).cloned() })
        .flatten()
}

/// Tests: a prefix without windowscodecs_wine.dll (the pregate's) still has Wine's own
/// windowscodecs.dll, which a test process (not our DLL) loads as Wine's, so the forwarding routes
/// run against Wine's real factory there too.
#[cfg(test)]
fn test_wine_proc() -> Option<usize> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    // SAFETY: loading a system DLL by name and looking up one export
    unsafe {
        let m = LoadLibraryW(windows_core::w!("windowscodecs.dll")).ok()?;
        GetProcAddress(m, windows_core::s!("DllGetClassObject")).map(|p| p as usize)
    }
}

#[cfg(not(test))]
fn test_wine_proc() -> Option<usize> {
    None
}

/// Wine's class factory for clsid (windowscodecs_wine.dll's DllGetClassObject).
pub(crate) fn wine_class(clsid: &GUID) -> Result<IClassFactory> {
    let p = crate::WINDOWSCODECS
        .wine_proc("DllGetClassObject")
        .or_else(test_wine_proc)
        .ok_or_else(|| windows_core::Error::from(WINCODEC_ERR_COMPONENTNOTFOUND))?;
    // SAFETY: Wine's DllGetClassObject with local pointers; it hands us one owned reference
    unsafe {
        let get: GetClassObject = core::mem::transmute(p);
        let mut cf: *mut c_void = core::ptr::null_mut();
        get(clsid, &IClassFactory::IID, &mut cf).ok()?;
        if cf.is_null() {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        Ok(IClassFactory::from_raw(cf))
    }
}

pub(crate) fn wine() -> Result<IWICImagingFactory> {
    wine_factory().ok_or_else(|| WINCODEC_ERR_COMPONENTNOTFOUND.into())
}

pub(crate) const WINCODEC_ERR_COMPONENTNOTFOUND: windows_core::HRESULT =
    windows::Win32::Foundation::WINCODEC_ERR_COMPONENTNOTFOUND;

/// Room reserved before the first read when the stream states its size: a hostile Stat size
/// reserves no more than this (beyond it the buffer grows only as bytes arrive).
const FIRST_READ: usize = 16 << 20;

/// The whole stream, from its start (where every WIC decoder reads from); None: too large to hold.
pub(crate) fn read_stream(s: &IStream) -> Result<Option<Vec<u8>>> {
    read_stream_at(s, 0)
}

/// The stream from byte `at` to its end; None: too large to hold.
pub(crate) fn read_stream_at(s: &IStream, at: u64) -> Result<Option<Vec<u8>>> {
    // SAFETY: plain IStream calls on a stream the caller passed; reads go to the vector's spare
    // capacity and only the bytes the stream says it wrote become part of it
    unsafe {
        s.Seek(i64::try_from(at).unwrap_or(i64::MAX), STREAM_SEEK_SET, None)?;
        let mut st = Default::default();
        let hint = if s.Stat(&mut st, STATFLAG_NONAME).is_ok() {
            st.cbSize.saturating_sub(at)
        } else {
            0
        };
        if hint > fmt::MAX_FRAME_BYTES as u64 {
            return Ok(None);
        }
        // the stated size (+1 to see the end in the same read), up to FIRST_READ, nothing
        // zero-filled; then growing while bytes arrive, never past the cap (+1 to see that the
        // stream is longer)
        let mut v: Vec<u8> = Vec::new();
        if v.try_reserve_exact((hint as usize + 1).clamp(64 << 10, FIRST_READ))
            .is_err()
        {
            return Ok(None);
        }
        loop {
            if v.len() == v.capacity() {
                let n = (v.capacity() * 2).clamp(64 << 10, fmt::MAX_FRAME_BYTES + 1);
                if n <= v.len() || v.try_reserve_exact(n - v.len()).is_err() {
                    return Ok(None);
                }
            }
            let len = v.len();
            let want = (v.capacity() - len).min(u32::MAX as usize) as u32;
            let mut got = 0u32;
            let hr = s.Read(v.as_mut_ptr().add(len).cast(), want, Some(&mut got));
            if hr.is_err() {
                return Err(hr.into());
            }
            if got == 0 {
                break;
            }
            // a stream claiming more than it was asked for is held to what it was given
            v.set_len(len + (got as usize).min(want as usize));
            if v.len() > fmt::MAX_FRAME_BYTES {
                return Ok(None);
            }
        }
        Ok(Some(v))
    }
}

/// Bytes the signatures need (HEIF: `ftyp` and its brand, 12).
pub(crate) const SNIFF: usize = 16;

/// GUARD_REFUSED when a file whose header is `head` would wrap Wine's frame-size UINT (so it must
/// never reach Wine's decoder), else None. Runs for a guarded kind (BMP, ICO) whatever this
/// configuration decodes, since ours routes the file even when it hands the kind to Wine.
/// What the crash guard answers when it refuses a file: E_FAIL, Wine's own answer at decoder creation for
/// a BMP/ICO/DDS header it rejects (the wic fuzz seed 6 run on the engine: 166 cases where Wine said
/// 80004005 and the guard 8007000e). Windows' answer for these files is unverified (oracle line in WIC1.md).
pub(crate) const GUARD_REFUSED: windows_core::HRESULT = windows::Win32::Foundation::E_FAIL;

/// The crash guard over a file read through at (oflow::screen: the first oflow::HEADER bytes, and for
/// an ICO every directory slot and entry image header wherever they lie): GUARD_REFUSED when the
/// file would wrap Wine's frame UINT, or when a read the screen needs fails (a file the guard cannot
/// read is never handed on unscreened), else None. Runs for every BMP, ICO and DDS whatever this
/// configuration decodes: ours routes the file even when it hands the kind to Wine, and it claims no
/// DDS class, so a normal DDS reaches Wine's own decoder.
pub(crate) fn guard(at: &mut crate::oflow::ReadAt<'_>) -> Option<windows_core::HRESULT> {
    (crate::oflow::screen(at) != Some(false)).then_some(GUARD_REFUSED)
}

/// guard over a whole file held in memory.
#[cfg(test)]
pub(crate) fn guard_header(bytes: &[u8]) -> Option<windows_core::HRESULT> {
    guard(&mut |off, len| Some(crate::oflow::slice_at(bytes, off, len)))
}

/// At most len bytes of the stream from off (fewer at its end), None when the seek or a read fails.
/// A stream that returns the bytes in several short reads is read until it ends. A read
/// error at the end of the stream is the end of data, not a failure: some
/// streams answer a read past their end with an error instead of zero bytes, and the screen asks
/// for more than a small file holds, while Wine's decoders read only what the format needs. So an
/// error after some bytes, or at or past the size Stat reports, ends the read; any other error is None.
/// Likewise a seek past the end, which Wine's own memory stream refuses (stream.c StreamOnMemory_Seek):
/// at or past the size Stat reports it reads nothing.
fn stream_at(s: &IStream, off: u64, len: usize) -> Option<Vec<u8>> {
    let mut v = vec![0u8; len];
    let mut got = 0usize;
    // SAFETY: plain IStream calls into a local buffer
    unsafe {
        if s.Seek(i64::try_from(off).ok()?, STREAM_SEEK_SET, None)
            .is_err()
        {
            return (off >= stream_size(s)?).then(Vec::new);
        }
        let mut cap = u32::MAX;
        while got < len {
            let mut n = 0u32;
            let want = u32::try_from(len - got).unwrap_or(u32::MAX).min(cap);
            let hr = s.Read(v[got..].as_mut_ptr().cast(), want, Some(&mut n));
            let n = (n as usize).min(len - got);
            got += n;
            if hr.is_err() {
                if n > 0 {
                    continue;
                }
                if want > 1 {
                    cap = want / 2;
                    continue;
                }
                if got > 0 || off >= stream_size(s)? {
                    break;
                }
                return None;
            }
            if n == 0 {
                break;
            }
        }
    }
    v.truncate(got);
    Some(v)
}

/// The stream's size as Stat reports it, None when Stat fails.
fn stream_size(s: &IStream) -> Option<u64> {
    let mut st = windows::Win32::System::Com::STATSTG::default();
    // SAFETY: Stat into a local without the name (nothing to free)
    unsafe { s.Stat(&mut st, STATFLAG_NONAME) }.ok()?;
    Some(st.cbSize)
}

/// guard over a stream. The position is saved and restored, so a later decode (ours or Wine's) reads
/// from where it expects; a stream that cannot report its position is still screened and left at its
/// start, where every Wine decoder reads (find_decoder seeks there first). A stream that returns
/// different bytes on a second read is the app attacking itself, outside the threat model.
pub(crate) fn guard_stream(s: &IStream) -> Option<windows_core::HRESULT> {
    let mut pos = 0u64;
    // SAFETY: a zero move that only reports the position into a local
    let known = unsafe { s.Seek(0, STREAM_SEEK_CUR, Some(&raw mut pos)) }.is_ok();
    let hr = guard(&mut |off, len| stream_at(s, off, len));
    let back = if known {
        pos.min(i64::MAX as u64) as i64
    } else {
        0
    };
    // SAFETY: plain IStream call
    let _ = unsafe { s.Seek(back, STREAM_SEEK_SET, None) };
    hr
}

/// The decoder kind for the stream's first bytes (read from its start; position left after them).
pub(crate) fn sniff_stream(s: &IStream) -> Option<crate::codec::Kind> {
    let mut head = [0u8; SNIFF];
    let mut got = 0u32;
    // SAFETY: plain IStream calls into a local buffer
    unsafe {
        s.Seek(0, STREAM_SEEK_SET, None).ok()?;
        s.Read(head.as_mut_ptr().cast(), SNIFF as u32, Some(&mut got))
            .ok()
            .ok()?;
    }
    crate::codec::Kind::sniff(&head[..(got as usize).min(SNIFF)]).filter(|&k| multi::accepts(k))
}

/// The caller's rectangle (None: the whole source).
pub(crate) fn rect_arg(rc: *const WICRect) -> Option<Rect> {
    // SAFETY: the caller's rectangle, when given
    (!rc.is_null()).then(|| unsafe { *rc }).map(|r| Rect {
        x: r.X,
        y: r.Y,
        w: r.Width,
        h: r.Height,
    })
}

pub(crate) fn invalid(_: Invalid) -> windows_core::Error {
    E_INVALIDARG.into()
}

/// The caller's CopyPixels buffer, `size` bytes (NULL: E_INVALIDARG, as Wine).
///
/// # Safety
/// `buf` is NULL or points at `size` writable bytes (CopyPixels' contract).
pub(crate) unsafe fn dst_buf<'a>(buf: *mut u8, size: u32) -> Result<&'a mut [u8]> {
    if buf.is_null() {
        return Err(E_INVALIDARG.into());
    }
    // A slice may not pass isize::MAX bytes nor wrap the address space; on the 32-bit face an app
    // may say UINT_MAX ("big enough"). Clamped, a request past what the address space can hold
    // then fails the buffer check (E_INVALIDARG) instead of being undefined behaviour.
    let room = (usize::MAX - buf as usize).min(isize::MAX as usize);
    // SAFETY: the caller's contract, within the address space
    Ok(unsafe { core::slice::from_raw_parts_mut(buf, (size as usize).min(room)) })
}

/// Copy `rect` (or all) of a frame held as rows into the caller's buffer, with the checks of
/// Wine's copy_pixels (crate::rect::copy_rect, host-fuzzed).
#[allow(
    clippy::too_many_arguments,
    reason = "CopyPixels' arguments plus the frame's layout"
)]
pub(crate) fn copy_pixels<'a>(
    bpp: u32,
    src: impl Fn(usize) -> Option<&'a [u8]>,
    w: u32,
    h: u32,
    rc: *const WICRect,
    dst_stride: u32,
    dst_size: u32,
    dst: *mut u8,
) -> Result<()> {
    // SAFETY: CopyPixels' contract
    let d = unsafe { dst_buf(dst, dst_size)? };
    rect::copy_rect(bpp, src, w, h, rect_arg(rc), dst_stride, d).map_err(invalid)
}

#[cfg(test)]
mod level_tests {
    use super::{Level, level_name, level_of};

    #[test]
    fn the_level_follows_the_switches_the_process_sees() {
        let wine = Level::Wine { killed: false };
        for (guard, wic, want) in [
            (None, None, wine),
            (Some("0"), Some("0"), wine),
            (Some("1"), None, Level::GuardOnly),
            (Some(" 1 "), Some("0"), Level::GuardOnly),
            (None, Some("1"), Level::Full),
            (Some("0"), Some("1"), Level::Full),
            (Some("1"), Some("1"), Level::Full),
            (Some("yes"), Some(""), wine),
        ] {
            assert_eq!(level_of(false, guard, wic), want, "{guard:?} {wic:?}");
            assert_eq!(
                level_of(true, guard, wic),
                Level::Wine { killed: true },
                "the kill switch wins: {guard:?} {wic:?}"
            );
        }
    }

    #[test]
    fn the_load_line_names_the_level() {
        assert_eq!(level_name(Level::GuardOnly, true), "guard-only");
        assert_eq!(level_name(Level::Full, false), "full");
        assert_eq!(level_name(Level::Full, true), "full+wic2");
        for killed in [true, false] {
            assert!(level_name(Level::Wine { killed }, false).starts_with("wine"));
        }
    }
}
