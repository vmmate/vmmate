// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Multi-frame decoders (GIF, ICO, TIFF; VMMATE_WIC2=1): one `File` per decoded file, frames
//! handed out as the single-frame decoders' frame objects (decoder.rs `Shared` with an index and
//! the file as parent). Each method answers as Wine's gifformat.c / icoformat.c / decoder.c (TIFF)
//! do; metadata,
//! and every frame we do not decode, come from Wine's decoder over the same bytes, made once per
//! file on first use. With the switch unset nothing here is reachable: Wine's classes serve.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{
    E_INVALIDARG, WINCODEC_ERR_CODECNOTHUMBNAIL, WINCODEC_ERR_FRAMEMISSING,
    WINCODEC_ERR_PALETTEUNAVAILABLE, WINCODEC_ERR_UNSUPPORTEDOPERATION, WINCODEC_ERR_WRONGSTATE,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{IEnumUnknown, IStream, STREAM_SEEK_SET};
use windows_core::{GUID, Interface, Ref, Result, implement};

use super::decoder::{Frame, PlainFrame, Shared};
use super::{guid, read_stream, wine};
use crate::codec::Kind;
use crate::codec::gif::Gif;
use crate::codec::ico::Ico;
use crate::fmt::MAX_FRAME_BYTES;

/// VMMATE_WIC2=1: the multi-frame classes serve (read once per process); never at the guard-only level.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !super::guard_only() && std::env::var("VMMATE_WIC2").is_ok_and(|v| v == "1"))
}

/// Whether this module serves files of kind `k` in this process.
pub(crate) fn accepts(k: Kind) -> bool {
    !k.multi() || on()
}

/// One decoded file.
pub struct File {
    pub kind: Kind,
    pub bytes: Arc<Vec<u8>>,
    /// held as Wine's decoders hold theirs
    _stream: Option<IStream>,
    count: u32,
    /// GIF: tables and extensions (pixels moved to `gif_px`)
    gif: Option<Gif>,
    gif_px: Vec<Arc<Vec<u8>>>,
    ico: Option<Ico>,
    /// TIFF: the byte order and every page's IFD offset, walked once at open
    tiff: Option<(bool, Vec<u32>)>,
    /// decoded bytes ICO and TIFF frames may still take from this file (frames own their pixels
    /// and free them on release, as Wine's; past it Wine's frames serve)
    budget: AtomicU64,
    /// GIF: the frame GetFrame handed out last (Wine's CopyPalette takes its transparency)
    current: AtomicU32,
    /// Wine's decoder over `bytes` (raw, owned), 0: not made or failed
    wine: OnceLock<usize>,
    /// ... and over the caller's stream (ICO frames we do not decode: Wine's reads its entries
    /// through the caller's stream, whose seek and read answers decide its errors)
    wine_own: OnceLock<usize>,
}

// SAFETY: as decoder.rs Shared: immutable after construction but for OnceLocks and an atomic;
// `_stream` is only held for its reference
unsafe impl Send for File {}
// SAFETY: as above
unsafe impl Sync for File {}

impl Drop for File {
    fn drop(&mut self) {
        for w in [&self.wine, &self.wine_own] {
            if let Some(&raw) = w.get()
                && raw != 0
            {
                // SAFETY: the reference taken in wine_decoder / wine_on_stream
                drop(unsafe { IWICBitmapDecoder::from_raw(raw as *mut c_void) });
            }
        }
    }
}

impl File {
    /// Parse `bytes` (None: not ours or damaged: the caller uses Wine's decoder).
    pub fn open(kind: Kind, bytes: Vec<u8>, stream: Option<&IStream>) -> Option<Arc<File>> {
        let mut f = File {
            kind,
            bytes: Arc::new(Vec::new()),
            _stream: stream.cloned(),
            count: 0,
            gif: None,
            gif_px: Vec::new(),
            ico: None,
            tiff: None,
            budget: AtomicU64::new(0),
            current: AtomicU32::new(0),
            wine: OnceLock::new(),
            wine_own: OnceLock::new(),
        };
        match kind {
            Kind::Gif => {
                let mut g = Gif::parse(&bytes).ok()?;
                f.gif_px = g
                    .frames
                    .iter_mut()
                    .map(|fr| Arc::new(core::mem::take(&mut fr.pixels)))
                    .collect();
                f.count = u32::try_from(g.frames.len()).ok()?;
                f.gif = Some(g);
            }
            Kind::Ico => {
                let i = Ico::new(&bytes).ok()?;
                f.count = u32::try_from(i.entries.len()).ok()?;
                f.ico = Some(i);
            }
            Kind::Tiff => {
                let (le, ifds) = crate::codec::tiff::pages(&bytes).ok()?;
                // Wine's Initialize fails on a first page it cannot read
                crate::codec::tiff::page_at(&bytes, le, *ifds.first()?).ok()?;
                f.count = u32::try_from(ifds.len()).ok()?;
                f.tiff = Some((le, ifds));
            }
            _ => return None,
        }
        f.budget = AtomicU64::new(
            (bytes.len() as u64)
                .saturating_mul(256)
                .max(MAX_FRAME_BYTES as u64),
        );
        f.bytes = Arc::new(bytes);
        Some(Arc::new(f))
    }

    /// Take `n` decoded bytes from the file's budget (false: spent, Wine's frame serves).
    fn charge(&self, n: u64) -> bool {
        let mut b = self.budget.load(Ordering::Relaxed);
        loop {
            let Some(left) = b.checked_sub(n) else {
                return false;
            };
            match self
                .budget
                .compare_exchange_weak(b, left, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => b = now,
            }
        }
    }

    /// TIFF: the byte order and page `i`'s IFD offset.
    pub fn tiff_page(&self, i: u32) -> Option<(bool, u32)> {
        let (le, ifds) = self.tiff.as_ref()?;
        Some((*le, *ifds.get(i as usize)?))
    }

    /// Wine's decoder over the same bytes (metadata, frames we do not decode).
    pub fn wine_decoder(&self) -> Result<IWICBitmapDecoder> {
        let raw = *self.wine.get_or_init(|| {
            let make = || -> Result<IWICBitmapDecoder> {
                let s = super::memstream::MemStream::stream(self.bytes.clone());
                // SAFETY: plain COM call
                unsafe {
                    wine()?.CreateDecoderFromStream(
                        &s,
                        core::ptr::null(),
                        WICDecodeMetadataCacheOnDemand,
                    )
                }
            };
            make().map_or(0, |d| d.into_raw() as usize)
        });
        // SAFETY: a decoder we hold a reference on
        unsafe { IWICBitmapDecoder::from_raw_borrowed(&(raw as *mut c_void)).cloned() }
            .ok_or_else(|| super::WINCODEC_ERR_COMPONENTNOTFOUND.into())
    }

    /// Wine's decoder over the caller's stream (Wine's own answers to bad entries), or over the
    /// bytes when the file came by name (Wine reads a file stream: past-end seeks allowed, as in
    /// memstream.rs).
    fn wine_on_stream(&self) -> Result<IWICBitmapDecoder> {
        let Some(s) = &self._stream else {
            return self.wine_decoder();
        };
        let raw = *self.wine_own.get_or_init(|| {
            let make = || -> Result<IWICBitmapDecoder> {
                // SAFETY: plain COM calls; Wine's decoder reads the stream from its start
                unsafe {
                    s.Seek(0, STREAM_SEEK_SET, None)?;
                    let w =
                        wine()?.CreateDecoder(&guid(self.kind.container()), core::ptr::null())?;
                    w.Initialize(s, WICDecodeMetadataCacheOnDemand)?;
                    Ok(w)
                }
            };
            make().map_or(0, |d| d.into_raw() as usize)
        });
        // SAFETY: a decoder we hold a reference on
        unsafe { IWICBitmapDecoder::from_raw_borrowed(&(raw as *mut c_void)).cloned() }
            .ok_or_else(|| super::WINCODEC_ERR_COMPONENTNOTFOUND.into())
    }

    fn frame(self: &Arc<Self>, i: u32, owner: IWICBitmapDecoder) -> Result<IWICBitmapFrameDecode> {
        match self.kind {
            Kind::Gif => {
                if i >= self.count {
                    return Err(E_INVALIDARG.into());
                }
                let g = self
                    .gif
                    .as_ref()
                    .ok_or(windows_core::Error::from(E_INVALIDARG))?;
                let info = g
                    .info(i as usize)
                    .ok_or(windows_core::Error::from(E_INVALIDARG))?;
                self.current.store(i, Ordering::Relaxed);
                let px = self.gif_px[i as usize].clone();
                let interlaced = g.frames[i as usize].interlaced;
                let w = info.width as usize;
                let s = Shared::frame_of(self, i, info, w, px, interlaced, Some(owner));
                Ok(super::guard::frame(Frame { s }.into()))
            }
            Kind::Ico => {
                // Wine checks "count < index": the entry after the directory is Wine's to read
                if i > self.count {
                    return Err(E_INVALIDARG.into());
                }
                let mine = self
                    .ico
                    .as_ref()
                    .filter(|ico| {
                        ico.frame_bytes(&self.bytes, i as usize)
                            .is_some_and(|n| self.charge(n))
                    })
                    .and_then(|ico| ico.frame(&self.bytes, i as usize).ok());
                match mine.map(|(info, px)| (info, Arc::new(px))) {
                    Some((info, px)) => {
                        let stride = 4 * info.width as usize;
                        let s = Shared::frame_of(self, i, info, stride, px, false, None);
                        Ok(super::guard::plain_frame(PlainFrame { s }.into()))
                    }
                    // an entry whose embedded image would wrap Wine's 32bpp frame UINT is ours to
                    // refuse, not to forward (icoformat.c malloc(width*height*4) then a copy past it)
                    None if crate::oflow::ico_frame_overflows(&self.bytes, i as usize) => {
                        Err(super::GUARD_REFUSED.into())
                    }
                    // SAFETY: plain COM call
                    None => unsafe { self.wine_on_stream()?.GetFrame(i) },
                }
            }
            Kind::Tiff => {
                if i >= self.count {
                    return Err(WINCODEC_ERR_FRAMEMISSING.into());
                }
                let mine = self
                    .tiff_page(i)
                    .and_then(|(le, at)| crate::codec::tiff::page_at(&self.bytes, le, at).ok())
                    .map(|f| crate::codec::Decoder::info(&f).clone())
                    .and_then(|info| Some((info.layout().ok()?, info)))
                    .filter(|((_, size), _)| self.charge(*size as u64))
                    .map(|((stride, _), info)| (stride, info));
                match mine {
                    Some((stride, info)) => {
                        let s = Shared::tiff_page(self, i, info, stride, Some(owner));
                        Ok(super::guard::frame(Frame { s }.into()))
                    }
                    // SAFETY: plain COM call
                    None => unsafe { self.wine_on_stream()?.GetFrame(i) },
                }
            }
            _ => Err(WINCODEC_ERR_FRAMEMISSING.into()),
        }
    }
}

enum State {
    Empty,
    Ours(Arc<File>),
    /// Initialize got a file we do not decode: Wine's decoder does everything
    Wine(IWICBitmapDecoder),
}

/// The decoder state both decoder types share.
pub struct Core {
    kind: Kind,
    state: Mutex<State>,
}

impl Core {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self) -> Option<core::result::Result<Arc<File>, IWICBitmapDecoder>> {
        match &*self.lock() {
            State::Empty => None,
            State::Ours(f) => Some(Ok(f.clone())),
            State::Wine(w) => Some(Err(w.clone())),
        }
    }

    fn initialize(&self, s: &IStream, opt: WICDecodeOptions) -> Result<()> {
        let mut st = self.lock();
        if !matches!(*st, State::Empty) {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        // a file whose frame size would wrap Wine's UINT never reaches Wine's decoder: the
        // fallback below forwards a file ours cannot open or one over the cap (header-only check)
        if let Some(hr) = super::guard_stream(s) {
            return Err(hr.into());
        }
        if super::sniff_stream(s) == Some(self.kind)
            && let Some(bytes) = read_stream(s)?
            && let Some(f) = File::open(self.kind, bytes, Some(s))
        {
            // SAFETY: plain IStream call (Wine's decoders leave the stream at the start)
            unsafe { s.Seek(0, STREAM_SEEK_SET, None)? };
            *st = State::Ours(f);
            return Ok(());
        }
        // SAFETY: plain COM calls; Wine's decoder reads the stream from its start
        unsafe {
            s.Seek(0, STREAM_SEEK_SET, None)?;
            let w = wine()?.CreateDecoder(&guid(self.kind.container()), core::ptr::null())?;
            w.Initialize(s, opt)?;
            *st = State::Wine(w);
        }
        Ok(())
    }

    fn block(&self) -> Result<IWICMetadataBlockReader> {
        match self.get() {
            None => Err(WINCODEC_ERR_WRONGSTATE.into()),
            Some(Ok(f)) => f.wine_decoder()?.cast(),
            Some(Err(w)) => w.cast(),
        }
    }
}

/// ICO's decoder (no metadata block reader, as Wine's).
#[implement(IWICBitmapDecoder)]
pub struct Decoder {
    c: Core,
}

/// GIF's decoder: Wine's keeps the file's metadata (screen descriptor, application extensions,
/// comments) at decoder level, so it answers IWICMetadataBlockReader too.
#[implement(IWICBitmapDecoder, IWICMetadataBlockReader)]
pub struct GifDecoder {
    c: Core,
}

/// A new, uninitialized decoder of `kind` (GIF or ICO), guarded.
pub fn new(kind: Kind) -> IWICBitmapDecoder {
    let c = Core {
        kind,
        state: Mutex::new(State::Empty),
    };
    if kind == Kind::Gif {
        super::guard::gif_decoder(GifDecoder { c }.into())
    } else {
        super::guard::multi_decoder(Decoder { c }.into())
    }
}

/// A decoder over `bytes` for the factory, or None (not ours, damaged: Wine's).
pub fn ours(kind: Kind, bytes: Vec<u8>, stream: Option<&IStream>) -> Option<IWICBitmapDecoder> {
    let f = File::open(kind, bytes, stream)?;
    let c = Core {
        kind,
        state: Mutex::new(State::Ours(f)),
    };
    Some(if kind == Kind::Gif {
        super::guard::gif_decoder(GifDecoder { c }.into())
    } else {
        super::guard::multi_decoder(Decoder { c }.into())
    })
}

macro_rules! decoder_impl {
    ($t:ident) => {
        impl IWICBitmapDecoder_Impl for $t {
            fn QueryCapability(&self, stream: Ref<IStream>) -> Result<u32> {
                // Wine's GIF and ICO decoders initialize themselves here
                self.c
                    .initialize(stream.ok()?, WICDecodeMetadataCacheOnDemand)?;
                Ok(if self.c.kind != Kind::Ico {
                    (WICBitmapDecoderCapabilityCanDecodeAllImages.0
                        | WICBitmapDecoderCapabilityCanDecodeSomeImages.0
                        | WICBitmapDecoderCapabilityCanEnumerateMetadata.0) as u32
                } else {
                    WICBitmapDecoderCapabilityCanDecodeAllImages.0 as u32
                })
            }

            fn Initialize(&self, stream: Ref<IStream>, opt: WICDecodeOptions) -> Result<()> {
                self.c.initialize(stream.ok()?, opt)
            }

            fn GetContainerFormat(&self) -> Result<GUID> {
                Ok(guid(self.c.kind.container()))
            }

            fn GetDecoderInfo(&self) -> Result<IWICBitmapDecoderInfo> {
                let clsid = match self.c.kind {
                    Kind::Gif => CLSID_WICGifDecoder,
                    Kind::Tiff => CLSID_WICTiffDecoder,
                    _ => CLSID_WICIcoDecoder,
                };
                super::info::decoder_info(&clsid)
            }

            fn CopyPalette(&self, p: Ref<IWICPalette>) -> Result<()> {
                if self.c.kind != Kind::Gif {
                    return Err(WINCODEC_ERR_PALETTEUNAVAILABLE.into());
                }
                match self.c.get() {
                    None => Err(WINCODEC_ERR_WRONGSTATE.into()),
                    Some(Ok(f)) => {
                        let g = f
                            .gif
                            .as_ref()
                            .ok_or(windows_core::Error::from(E_INVALIDARG))?;
                        let c = g.global_palette(f.current.load(Ordering::Relaxed) as usize);
                        // SAFETY: plain COM call; the colours outlive it
                        unsafe { p.ok()?.InitializeCustom(&c) }
                    }
                    // SAFETY: plain COM call
                    Some(Err(w)) => unsafe { w.CopyPalette(p.ok()?) },
                }
            }

            fn GetMetadataQueryReader(&self) -> Result<IWICMetadataQueryReader> {
                if self.c.kind != Kind::Gif {
                    return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
                }
                // SAFETY: plain COM calls
                unsafe {
                    match self.c.get() {
                        None => Err(WINCODEC_ERR_WRONGSTATE.into()),
                        Some(Ok(f)) => f.wine_decoder()?.GetMetadataQueryReader(),
                        Some(Err(w)) => w.GetMetadataQueryReader(),
                    }
                }
            }

            fn GetPreview(&self) -> Result<IWICBitmapSource> {
                Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
            }

            fn GetColorContexts(
                &self,
                _n: u32,
                _out: *mut Option<IWICColorContext>,
                _actual: *mut u32,
            ) -> Result<()> {
                Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
            }

            fn GetThumbnail(&self) -> Result<IWICBitmapSource> {
                Err(WINCODEC_ERR_CODECNOTHUMBNAIL.into())
            }

            fn GetFrameCount(&self) -> Result<u32> {
                match self.c.get() {
                    None => Ok(0),
                    Some(Ok(f)) => Ok(f.count),
                    // SAFETY: plain COM call
                    Some(Err(w)) => unsafe { w.GetFrameCount() },
                }
            }

            fn GetFrame(&self, index: u32) -> Result<IWICBitmapFrameDecode> {
                match self.c.get() {
                    None => Err(WINCODEC_ERR_FRAMEMISSING.into()),
                    Some(Ok(f)) => f.frame(index, windows_core::IUnknownImpl::to_interface(self)),
                    // SAFETY: plain COM call
                    Some(Err(w)) => unsafe { w.GetFrame(index) },
                }
            }
        }
    };
}

decoder_impl!(Decoder_Impl);
decoder_impl!(GifDecoder_Impl);

impl IWICMetadataBlockReader_Impl for GifDecoder_Impl {
    fn GetContainerFormat(&self) -> Result<GUID> {
        Ok(guid(self.c.kind.container()))
    }

    fn GetCount(&self) -> Result<u32> {
        // SAFETY: plain COM call
        unsafe { self.c.block()?.GetCount() }
    }

    fn GetReaderByIndex(&self, i: u32) -> Result<IWICMetadataReader> {
        // SAFETY: plain COM call
        unsafe { self.c.block()?.GetReaderByIndex(i) }
    }

    fn GetEnumerator(&self) -> Result<IEnumUnknown> {
        // SAFETY: plain COM call
        unsafe { self.c.block()?.GetEnumerator() }
    }
}
