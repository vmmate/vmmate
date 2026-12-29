// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Our IWICBitmapDecoder and IWICBitmapFrameDecode (one frame: PNG, JPEG, BMP, HEIF). The frame is
//! decoded in Initialize, as Wine's decoders do (so a damaged file fails where it fails in Wine:
//! there the factory hands out Wine's decoder instead). Metadata, colour contexts and the decoder
//! info come from Wine's decoder over the same bytes, made on first use.
//!
//! HEIF (wic-rust.md §7) never reaches Wine's decoder: Wine has none, and once our
//! class is registered Wine's factory would find it and call back into us. Its colour context is
//! the file's ICC profile, it has no metadata reader, thumbnail or preview.

use core::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{
    E_INVALIDARG, WINCODEC_ERR_BADHEADER, WINCODEC_ERR_BADIMAGE, WINCODEC_ERR_CODECNOTHUMBNAIL,
};
use windows::Win32::Foundation::{
    WINCODEC_ERR_PALETTEUNAVAILABLE, WINCODEC_ERR_UNSUPPORTEDOPERATION, WINCODEC_ERR_WRONGSTATE,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{IEnumUnknown, IStream};
use windows_core::{GUID, Interface, Ref, Result, implement};

use super::{copy_pixels, guid, read_stream, wine};
use crate::codec::{self, Decoder as _, Info, Kind};

/// One decoded file, shared by the decoder and its frame.
pub struct Shared {
    pub kind: Kind,
    /// the file; shared with the stream Wine's decoder reads (which may outlive this Shared)
    pub bytes: Arc<Vec<u8>>,
    pub info: Info,
    pub stride: usize,
    pub rows: Rows,
    /// the stream the decoder was made from, held as Wine's decoders hold theirs (apps and GDI+
    /// count on its reference)
    _stream: Option<IStream>,
    /// Wine's decoder over `bytes` (raw, owned), 0: not made or failed
    wine: OnceLock<usize>,
    /// its frame `index` (raw, owned), 0: not made or failed; one per frame object, so metadata
    /// readers keep their identity across calls (as Wine's own frame keeps them)
    wine_frame: OnceLock<usize>,
    /// the frame's index in the file (multi-frame kinds; 0 otherwise)
    pub index: u32,
    /// the file it is a frame of (multi-frame kinds: Wine's decoder is the file's)
    pub parent: Option<Arc<super::multi::File>>,
    /// an interlaced GIF frame: Wine's copy_interlaced_pixels wants stride x height in the buffer
    pub interlaced: bool,
    /// the decoder COM object, held as Wine's GIF and TIFF frames hold theirs (tests count it)
    _owner: Option<IWICBitmapDecoder>,
    /// our metadata block readers (TIFF page, JPEG APP1; VMMATE_WIC2), made once per frame object
    /// (None inside: Wine's frame answers)
    blocks: OnceLock<Option<Vec<IWICMetadataReader>>>,
}

// SAFETY: WIC decoders are free-threaded. Everything but `_stream` and `_owner` is immutable after
// construction or a OnceLock; those two are only held (for its reference count, which COM keeps thread-safe) and
// released with the Shared, never called through.
unsafe impl Send for Shared {}
// SAFETY: as above
unsafe impl Sync for Shared {}

impl Shared {
    /// Decode `bytes` (None: not ours, or failed: the caller uses Wine's decoder); `on_demand`: the
    /// decoder was initialised with WICDecodeMetadataCacheOnDemand (`codec::decode_on_demand`).
    pub fn decode(
        kind: Kind,
        bytes: Vec<u8>,
        stream: Option<&IStream>,
        on_demand: bool,
    ) -> Option<Arc<Shared>> {
        super::hw::install();
        let bytes = Arc::new(bytes);
        let _stream = stream.cloned();
        if let Some(s) = stream {
            // leave the stream where Wine's decoder leaves it (PNG: after the image data)
            let pos = if kind == Kind::Png {
                codec::png::data_end(&bytes)
            } else {
                None
            };
            if let Some(p) = pos {
                // SAFETY: plain IStream call
                let _ =
                    unsafe { s.Seek(p as i64, windows::Win32::System::Com::STREAM_SEEK_SET, None) };
            }
        }
        let rle = kind == Kind::Bmp && codec::bmp::rle(&bytes);
        if rle && !super::multi::on() {
            return None;
        }
        if kind == Kind::Bmp && !rle {
            // uncompressed BMP rows are the frame's rows already: read in place, nothing decoded
            let b = codec::bmp::Bmp::new(&bytes).ok()?;
            let (info, (off, step, topdown)) = (b.info().clone(), b.rows_in_file());
            let stride = info.layout().ok()?.0;
            let rows = Rows::InFile { off, step, topdown };
            return Some(Arc::new(Shared {
                kind,
                bytes,
                info,
                stride,
                rows,
                _stream,
                wine: OnceLock::new(),
                wine_frame: OnceLock::new(),
                index: 0,
                parent: None,
                interlaced: false,
                _owner: None,
                blocks: OnceLock::new(),
            }));
        }
        let f = if on_demand {
            codec::decode_on_demand(kind, &bytes)
        } else {
            codec::decode(kind, &bytes)
        }
        .ok()?;
        let rows = Rows::Owned(f.pixels);
        Some(Arc::new(Shared {
            kind,
            bytes,
            info: f.info,
            stride: f.stride,
            rows,
            _stream,
            wine: OnceLock::new(),
            wine_frame: OnceLock::new(),
            index: 0,
            parent: None,
            interlaced: false,
            _owner: None,
            blocks: OnceLock::new(),
        }))
    }

    /// Frame `index` of a multi-frame file, its rows decoded already.
    pub fn frame_of(
        parent: &Arc<super::multi::File>,
        index: u32,
        info: Info,
        stride: usize,
        rows: Arc<Vec<u8>>,
        interlaced: bool,
        owner: Option<IWICBitmapDecoder>,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            kind: parent.kind,
            bytes: parent.bytes.clone(),
            info,
            stride,
            rows: Rows::Shared(rows),
            _stream: None,
            wine: OnceLock::new(),
            wine_frame: OnceLock::new(),
            index,
            parent: Some(parent.clone()),
            interlaced,
            _owner: owner,
            blocks: OnceLock::new(),
        })
    }

    /// Our block readers for this frame, or None (Wine's frame's answer).
    fn blocks(&self) -> Option<&[IWICMetadataReader]> {
        if !matches!(self.kind, Kind::Tiff | Kind::Jpeg) || !super::multi::on() {
            return None;
        }
        self.blocks
            .get_or_init(|| {
                let page = self.parent.as_ref().and_then(|p| p.tiff_page(self.index));
                super::metadata::block_readers(
                    &guid(self.kind.container()),
                    &self.bytes,
                    self.index,
                    page,
                )
            })
            .as_deref()
    }

    /// Row `y` of the frame (top-down), `stride` bytes (None: past the frame).
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        if y >= self.info.height as usize {
            return None;
        }
        match &self.rows {
            Rows::Owned(p) => p.get(y * self.stride..)?.get(..self.stride),
            Rows::Shared(p) => p.get(y * self.stride..)?.get(..self.stride),
            Rows::InFile { off, step, topdown } => {
                let fy = if *topdown {
                    y
                } else {
                    self.info.height as usize - 1 - y
                };
                self.bytes.get(off + fy * step..)?.get(..self.stride)
            }
            Rows::Tiff { .. } => None,
        }
    }

    /// Whether `row` serves every row (a lazy page does not: its pixels come through CopyPixels).
    pub fn has_rows(&self) -> bool {
        !matches!(self.rows, Rows::Tiff { .. })
    }

    /// Page `page` of the TIFF file `parent`, decoded band by band into CopyPixels' buffer.
    pub fn tiff_page(
        parent: &Arc<super::multi::File>,
        page: u32,
        info: Info,
        stride: usize,
        owner: Option<IWICBitmapDecoder>,
    ) -> Arc<Shared> {
        let band = Mutex::new(Band {
            index: usize::MAX,
            rows: Vec::new(),
            buf: Vec::new(),
        });
        Arc::new(Shared {
            kind: parent.kind,
            bytes: parent.bytes.clone(),
            info,
            stride,
            rows: Rows::Tiff { page, band },
            _stream: None,
            wine: OnceLock::new(),
            wine_frame: OnceLock::new(),
            index: page,
            parent: Some(parent.clone()),
            interlaced: false,
            _owner: owner,
            blocks: OnceLock::new(),
        })
    }

    /// CopyPixels of a lazy TIFF page: the bands under the rectangle decoded (each once while
    /// they are walked in order) and copied out; None: ours failed, Wine's frame answers.
    fn tiff_pixels(
        &self,
        page: u32,
        band: &Mutex<Band>,
        r: crate::rect::Rect,
        stride: u32,
        dst: &mut [u8],
    ) -> Option<()> {
        let (le, at) = self.parent.as_ref()?.tiff_page(page)?;
        let f = codec::tiff::page_again(&self.bytes, le, at).ok()?;
        let bh = f.band_height();
        let h = self.info.height as usize;
        let mut c = band.lock().ok()?;
        let mut y = r.y as usize;
        let end = y + r.h as usize;
        while y < end {
            let b = y / bh;
            let y0 = b * bh;
            let n = bh.min(h - y0);
            if c.index != b {
                c.index = usize::MAX;
                let need = n * self.stride;
                let have = c.rows.len();
                if have < need {
                    c.rows.try_reserve_exact(need - have).ok()?;
                    c.rows.resize(need, 0);
                }
                let Band { rows, buf, .. } = &mut *c;
                f.decode_band(b, buf, &mut rows[..need]).ok()?;
                c.index = b;
            }
            let k = (y0 + n).min(end) - y;
            let sub = crate::rect::Rect {
                x: r.x,
                y: (y - y0) as i32,
                w: r.w,
                h: k as i32,
            };
            let at = (y - r.y as usize) * stride as usize;
            let rows = &c.rows;
            crate::rect::copy_rect(
                self.info.fmt.bpp(),
                |yy| rows.get(yy * self.stride..)?.get(..self.stride),
                self.info.width,
                n as u32,
                Some(sub),
                stride,
                dst.get_mut(at..)?,
            )
            .ok()?;
            y += k;
        }
        Some(())
    }

    /// Wine's decoder for the same bytes (metadata, colour contexts). Never for HEIF (§7.1 item 1:
    /// Wine's factory would hand back our own class).
    fn wine_decoder(&self) -> Result<IWICBitmapDecoder> {
        if self.kind == Kind::Heif {
            return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
        }
        if let Some(p) = &self.parent {
            return p.wine_decoder();
        }
        let raw = *self.wine.get_or_init(|| {
            let make = || -> Result<IWICBitmapDecoder> {
                let f = wine()?;
                // Wine's decoder (and the frame and readers an app gets from it) may outlive this
                // Shared: its stream co-owns the bytes, nothing borrowed is handed to Wine
                let s = super::memstream::MemStream::stream(self.bytes.clone());
                // SAFETY: plain COM call
                unsafe {
                    f.CreateDecoderFromStream(&s, core::ptr::null(), WICDecodeMetadataCacheOnDemand)
                }
            };
            make().map_or(0, |d| d.into_raw() as usize)
        });
        // SAFETY: a decoder we hold a reference on
        unsafe { IWICBitmapDecoder::from_raw_borrowed(&(raw as *mut c_void)).cloned() }
            .ok_or_else(|| super::WINCODEC_ERR_COMPONENTNOTFOUND.into())
    }

    fn wine_frame(&self) -> Result<IWICBitmapFrameDecode> {
        let raw = *self.wine_frame.get_or_init(|| {
            // SAFETY: plain COM call
            unsafe { self.wine_decoder().and_then(|d| d.GetFrame(self.index)) }
                .map_or(0, |f| f.into_raw() as usize)
        });
        // SAFETY: a frame we hold a reference on
        unsafe { IWICBitmapFrameDecode::from_raw_borrowed(&(raw as *mut c_void)).cloned() }
            .ok_or_else(|| super::WINCODEC_ERR_COMPONENTNOTFOUND.into())
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(&raw) = self.wine_frame.get()
            && raw != 0
        {
            // SAFETY: the reference taken in wine_frame (before its decoder's)
            drop(unsafe { IWICBitmapFrameDecode::from_raw(raw as *mut c_void) });
        }
        if let Some(&raw) = self.wine.get()
            && raw != 0
        {
            // SAFETY: the reference taken in wine_decoder
            drop(unsafe { IWICBitmapDecoder::from_raw(raw as *mut c_void) });
        }
    }
}

/// Where a frame's rows are.
pub enum Rows {
    /// decoded, rows of `stride` bytes
    Owned(Vec<u8>),
    /// decoded, rows of `stride` bytes, kept by the file too (multi-frame kinds)
    Shared(Arc<Vec<u8>>),
    /// in the file (uncompressed BMP): first stored row at `off`, `step` bytes apart, bottom-up
    /// unless `topdown` (bounds checked when the header was parsed)
    InFile {
        off: usize,
        step: usize,
        topdown: bool,
    },
    /// a TIFF page decoded band by band as CopyPixels asks (the last band kept)
    Tiff { page: u32, band: Mutex<Band> },
}

/// The last decoded band of a lazy TIFF page and the scratch it was decoded with.
pub struct Band {
    index: usize,
    rows: Vec<u8>,
    buf: Vec<u8>,
}

enum State {
    Empty,
    /// QueryCapability was called: Initialize and QueryCapability are refused from now on (Wine)
    Queried,
    Ours(Arc<Shared>),
    /// Initialize got a file we do not decode: Wine's decoder does everything
    Wine(IWICBitmapDecoder),
}

/// No IWICMetadataBlockReader on the decoder: Wine's PNG/JPEG/BMP decoders have none (only its GIF
/// decoder keeps metadata at decoder level); the frame has it.
#[implement(IWICBitmapDecoder)]
pub struct Decoder {
    kind: Kind,
    state: Mutex<State>,
}

impl Decoder {
    pub fn new(kind: Kind) -> Self {
        Decoder {
            kind,
            state: Mutex::new(State::Empty),
        }
    }

    pub fn from_shared(s: Arc<Shared>) -> Self {
        Decoder {
            kind: s.kind,
            state: Mutex::new(State::Ours(s)),
        }
    }

    fn get(&self) -> Result<core::result::Result<Arc<Shared>, IWICBitmapDecoder>> {
        match &*self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            State::Empty | State::Queried => Err(WINCODEC_ERR_WRONGSTATE.into()),
            State::Ours(s) => Ok(Ok(s.clone())),
            State::Wine(w) => Ok(Err(w.clone())),
        }
    }
}

/// Wine's metadata block reader for a decoder or frame (E_NOINTERFACE-like failure as Wine's).
fn block<T: Interface>(o: &T) -> Result<IWICMetadataBlockReader> {
    o.cast()
}

impl IWICBitmapDecoder_Impl for Decoder_Impl {
    fn QueryCapability(&self, stream: Ref<IStream>) -> Result<u32> {
        let s = stream.ok()?;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*st, State::Empty) {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        if self.kind == Kind::Heif {
            let caps = heif_capability(s)?;
            *st = State::Queried;
            return Ok(caps);
        }
        // SAFETY: plain COM calls
        let caps = unsafe {
            wine()?
                .CreateDecoder(&guid(self.kind.container()), core::ptr::null())?
                .QueryCapability(s)?
        };
        *st = State::Queried;
        Ok(caps)
    }

    fn Initialize(&self, stream: Ref<IStream>, opt: WICDecodeOptions) -> Result<()> {
        let s = stream.ok()?;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*st, State::Empty) {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        // a file whose frame size would wrap Wine's UINT is ours to refuse, never to forward:
        // Wine's decoder allocates the wrapped size and then reads and writes the true geometry
        // past it (a crash). The guard reads only the header, so it fires even when the whole file
        // is over the cap (read_stream would return None and forward it).
        if let Some(hr) = super::guard_stream(s) {
            return Err(hr.into());
        }
        // the signature first: a stream that is not ours is not read whole here
        if super::sniff_stream(s) == Some(self.kind)
            && let Some(bytes) = read_stream(s)?
            && codec::Kind::sniff(&bytes) == Some(self.kind)
            && let Some(sh) = Shared::decode(
                self.kind,
                bytes,
                Some(s),
                opt == WICDecodeMetadataCacheOnDemand,
            )
        {
            *st = State::Ours(sh);
            return Ok(());
        }
        if self.kind == Kind::Heif {
            // nothing of Wine's to fall back to
            return Err(if super::sniff_stream(s) == Some(Kind::Heif) {
                WINCODEC_ERR_BADIMAGE
            } else {
                WINCODEC_ERR_BADHEADER
            }
            .into());
        }
        // SAFETY: plain COM calls; Wine's decoder reads the stream from its start
        unsafe {
            s.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None)?;
            let w = wine()?.CreateDecoder(&guid(self.kind.container()), core::ptr::null())?;
            w.Initialize(s, opt)?;
            *st = State::Wine(w);
        }
        Ok(())
    }

    fn GetContainerFormat(&self) -> Result<GUID> {
        Ok(guid(self.kind.container()))
    }

    fn GetDecoderInfo(&self) -> Result<IWICBitmapDecoderInfo> {
        let clsid = match self.kind {
            Kind::Png => CLSID_WICPngDecoder,
            Kind::Jpeg => CLSID_WICJpegDecoder,
            Kind::Bmp => CLSID_WICBmpDecoder,
            // Wine's component info reads our registration (com/reg.rs)
            Kind::Heif => CLSID_WICHeifDecoder,
            Kind::Gif => CLSID_WICGifDecoder,
            Kind::Ico => CLSID_WICIcoDecoder,
            Kind::Tiff => CLSID_WICTiffDecoder,
        };
        super::info::decoder_info(&clsid)
    }

    fn CopyPalette(&self, p: Ref<IWICPalette>) -> Result<()> {
        // not initialized yet: no palette either (Wine's PNG/JPEG/BMP decoders; its GIF one says
        // WRONGSTATE, but GIF is not ours)
        let side = self
            .get()
            .map_err(|_| windows_core::Error::from(WINCODEC_ERR_PALETTEUNAVAILABLE))?;
        match side {
            Ok(_) => {
                p.ok()?;
                Err(WINCODEC_ERR_PALETTEUNAVAILABLE.into())
            }
            // SAFETY: plain COM call
            Err(w) => unsafe { w.CopyPalette(p.ok()?) },
        }
    }

    fn GetMetadataQueryReader(&self) -> Result<IWICMetadataQueryReader> {
        // SAFETY: plain COM calls
        unsafe {
            match self.get()? {
                Ok(s) => s.wine_decoder()?.GetMetadataQueryReader(),
                Err(w) => w.GetMetadataQueryReader(),
            }
        }
    }

    fn GetPreview(&self) -> Result<IWICBitmapSource> {
        match self.get()? {
            Ok(_) => Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into()),
            // SAFETY: plain COM call
            Err(w) => unsafe { w.GetPreview() },
        }
    }

    fn GetColorContexts(
        &self,
        n: u32,
        out: *mut Option<IWICColorContext>,
        actual: *mut u32,
    ) -> Result<()> {
        // SAFETY: plain COM calls with the caller's arguments
        unsafe {
            match self.get()? {
                Ok(s) if s.kind == Kind::Heif => Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into()),
                Ok(s) => {
                    let w = s.wine_decoder()?;
                    (Interface::vtable(&w).GetColorContexts)(
                        Interface::as_raw(&w),
                        n,
                        out.cast(),
                        actual,
                    )
                    .ok()
                }
                Err(w) => (Interface::vtable(&w).GetColorContexts)(
                    Interface::as_raw(&w),
                    n,
                    out.cast(),
                    actual,
                )
                .ok(),
            }
        }
    }

    fn GetThumbnail(&self) -> Result<IWICBitmapSource> {
        match self.get()? {
            Ok(_) => Err(WINCODEC_ERR_CODECNOTHUMBNAIL.into()),
            // SAFETY: plain COM call
            Err(w) => unsafe { w.GetThumbnail() },
        }
    }

    fn GetFrameCount(&self) -> Result<u32> {
        match self.get()? {
            Ok(_) => Ok(1),
            // SAFETY: plain COM call
            Err(w) => unsafe { w.GetFrameCount() },
        }
    }

    fn GetFrame(&self, index: u32) -> Result<IWICBitmapFrameDecode> {
        match self.get()? {
            Ok(s) if index == 0 && matches!(s.kind, Kind::Bmp | Kind::Heif) => {
                Ok(super::guard::plain_frame(PlainFrame { s }.into()))
            }
            Ok(s) if index == 0 => Ok(super::guard::frame(Frame { s }.into())),
            // Wine: its BMP decoder says E_INVALIDARG, the common decoder (PNG, JPEG) FRAMEMISSING
            Ok(s) if s.kind == Kind::Bmp => Err(E_INVALIDARG.into()),
            Ok(_) => Err(windows::Win32::Foundation::WINCODEC_ERR_FRAMEMISSING.into()),
            // SAFETY: plain COM call
            Err(w) => unsafe { w.GetFrame(index) },
        }
    }
}

/// Our frame: PNG and JPEG answer IWICMetadataBlockReader (forwarded to Wine's frame), BMP and
/// HEIF do not (Wine's BMP frame has none: E_NOINTERFACE; HEIF has no metadata reader here), hence
/// two types over the same methods.
#[implement(IWICBitmapFrameDecode, IWICMetadataBlockReader)]
pub struct Frame {
    pub s: Arc<Shared>,
}

#[implement(IWICBitmapFrameDecode)]
pub struct PlainFrame {
    pub s: Arc<Shared>,
}

/// The frame methods, shared by both frame types.
impl Shared {
    fn f_size(&self, w: *mut u32, h: *mut u32) -> Result<()> {
        if w.is_null() || h.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked out-pointers
        unsafe {
            *w = self.info.width;
            *h = self.info.height;
        }
        Ok(())
    }

    fn f_resolution(&self, x: *mut f64, y: *mut f64) -> Result<()> {
        if x.is_null() || y.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked out-pointers
        unsafe {
            *x = self.info.dpi.0;
            *y = self.info.dpi.1;
        }
        Ok(())
    }

    fn f_palette(&self, p: Ref<IWICPalette>) -> Result<()> {
        let p = p.ok()?;
        match &self.info.palette {
            // SAFETY: plain COM call; the slice outlives it
            Some(c) => unsafe { p.InitializeCustom(c) },
            None => Err(WINCODEC_ERR_PALETTEUNAVAILABLE.into()),
        }
    }

    fn f_pixels(&self, rc: *const WICRect, stride: u32, size: u32, buf: *mut u8) -> Result<()> {
        let i = &self.info;
        if let Rows::Tiff { page, band } = &self.rows {
            let r = crate::rect::rect_or_full(super::rect_arg(rc), i.width, i.height)
                .map_err(super::invalid)?;
            let row = crate::rect::row_bytes(r.w, i.fmt.bpp())
                .ok_or(crate::rect::Invalid)
                .map_err(super::invalid)?;
            crate::rect::check_buffer(row, r.h as usize, stride, size).map_err(super::invalid)?;
            if r.w == 0 || r.h == 0 {
                return Ok(());
            }
            // SAFETY: CopyPixels' contract
            let dst = unsafe { super::dst_buf(buf, size)? };
            if self.tiff_pixels(*page, band, r, stride, dst).is_some() {
                return Ok(());
            }
            if let Ok(mut c) = band.lock() {
                *c = Band {
                    index: usize::MAX,
                    rows: Vec::new(),
                    buf: Vec::new(),
                };
            }
            // SAFETY: plain COM call with the caller's arguments
            return unsafe { self.wine_frame()?.CopyPixels(rc, stride, dst) };
        }
        if self.interlaced {
            // Wine's copy_interlaced_pixels: stride x height must fit, last row padding included
            let h = super::rect_arg(rc).map_or(i64::from(i.height), |r| i64::from(r.h));
            if i64::from(stride) * h > i64::from(size) {
                return Err(E_INVALIDARG.into());
            }
        }
        copy_pixels(
            i.fmt.bpp(),
            |y| self.row(y),
            i.width,
            i.height,
            rc,
            stride,
            size,
            buf,
        )
    }

    fn f_query_reader(&self) -> Result<IWICMetadataQueryReader> {
        if matches!(self.kind, Kind::Heif | Kind::Ico) {
            return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
        }
        // SAFETY: plain COM call
        unsafe { self.wine_frame()?.GetMetadataQueryReader() }
    }

    fn f_color_contexts(
        &self,
        n: u32,
        out: *mut Option<IWICColorContext>,
        actual: *mut u32,
    ) -> Result<()> {
        if matches!(self.kind, Kind::Bmp | Kind::Gif | Kind::Ico) {
            return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
        }
        if self.kind == Kind::Heif {
            return self.heif_color_contexts(n, out, actual);
        }
        if self.info.color_contexts == 0 {
            if actual.is_null() {
                return Err(E_INVALIDARG.into());
            }
            // SAFETY: checked out-pointer
            unsafe { *actual = 0 };
            return Ok(());
        }
        let w = self.wine_frame()?;
        // SAFETY: Wine's method with the caller's arguments
        unsafe {
            (Interface::vtable(&w).GetColorContexts)(Interface::as_raw(&w), n, out.cast(), actual)
                .ok()
        }
    }
}

impl Shared {
    /// HEIF: the file's ICC profile (`colr`) as the one colour context, as Wine's PNG/JPEG frames
    /// answer theirs (count first; the caller's first context initialized from the profile).
    fn heif_color_contexts(
        &self,
        n: u32,
        out: *mut Option<IWICColorContext>,
        actual: *mut u32,
    ) -> Result<()> {
        if actual.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let h = codec::heif::Heif::new(&self.bytes)
            .map_err(|_| windows_core::Error::from(WINCODEC_ERR_BADIMAGE))?;
        let icc = h.icc();
        if let Some(icc) = icc
            && n > 0
            && !out.is_null()
        {
            // SAFETY: the caller's array of at least n contexts (GetColorContexts' contract)
            let c = unsafe { (*out).as_ref() }.ok_or(windows_core::Error::from(E_INVALIDARG))?;
            // SAFETY: plain COM call; the profile outlives it (the context copies it)
            unsafe { c.InitializeFromMemory(icc)? };
        }
        // the count only once every context is filled: a failure leaves the caller's as it was
        // SAFETY: checked out-pointer
        unsafe { *actual = u32::from(icc.is_some()) };
        Ok(())
    }
}

/// QueryCapability for HEIF: what our decoder can do with the stream (position restored).
fn heif_capability(s: &IStream) -> Result<u32> {
    use windows::Win32::System::Com::{STREAM_SEEK_CUR, STREAM_SEEK_SET};
    // SAFETY: plain IStream calls
    let pos = unsafe {
        let mut p = 0u64;
        s.Seek(0, STREAM_SEEK_CUR, Some(&mut p))?;
        p
    };
    let ok = super::sniff_stream(s) == Some(Kind::Heif)
        && read_stream(s)?.is_some_and(|b| codec::heif::parse(&b).is_ok());
    // SAFETY: plain IStream call
    unsafe { s.Seek(pos as i64, STREAM_SEEK_SET, None)? };
    Ok(if ok {
        (WICBitmapDecoderCapabilityCanDecodeAllImages.0
            | WICBitmapDecoderCapabilityCanDecodeSomeImages.0) as u32
    } else {
        0
    })
}

macro_rules! frame_impl {
    ($t:ident) => {
        impl IWICBitmapSource_Impl for $t {
            fn GetSize(&self, w: *mut u32, h: *mut u32) -> Result<()> {
                self.s.f_size(w, h)
            }

            fn GetPixelFormat(&self) -> Result<GUID> {
                Ok(guid(self.s.info.fmt.guid()))
            }

            fn GetResolution(&self, x: *mut f64, y: *mut f64) -> Result<()> {
                self.s.f_resolution(x, y)
            }

            fn CopyPalette(&self, p: Ref<IWICPalette>) -> Result<()> {
                self.s.f_palette(p)
            }

            fn CopyPixels(
                &self,
                rc: *const WICRect,
                stride: u32,
                size: u32,
                buf: *mut u8,
            ) -> Result<()> {
                self.s.f_pixels(rc, stride, size, buf)
            }
        }

        impl IWICBitmapFrameDecode_Impl for $t {
            fn GetMetadataQueryReader(&self) -> Result<IWICMetadataQueryReader> {
                self.query_reader()
            }

            fn GetColorContexts(
                &self,
                n: u32,
                out: *mut Option<IWICColorContext>,
                actual: *mut u32,
            ) -> Result<()> {
                self.s.f_color_contexts(n, out, actual)
            }

            fn GetThumbnail(&self) -> Result<IWICBitmapSource> {
                // Wine's ICO frame is its own thumbnail
                if self.s.kind == Kind::Ico {
                    let f: IWICBitmapFrameDecode = windows_core::IUnknownImpl::to_interface(self);
                    return f.cast();
                }
                Err(WINCODEC_ERR_CODECNOTHUMBNAIL.into())
            }
        }
    };
}

frame_impl!(Frame_Impl);
frame_impl!(PlainFrame_Impl);

impl Frame_Impl {
    fn query_reader(&self) -> Result<IWICMetadataQueryReader> {
        if self.s.blocks().is_none() {
            return self.s.f_query_reader();
        }
        let b: IWICMetadataBlockReader = windows_core::IUnknownImpl::to_interface(self);
        // SAFETY: plain COM call
        unsafe {
            wine()?
                .cast::<IWICComponentFactory>()?
                .CreateQueryReaderFromBlockReader(&b)
        }
    }
}

impl PlainFrame_Impl {
    fn query_reader(&self) -> Result<IWICMetadataQueryReader> {
        self.s.f_query_reader()
    }
}

impl IWICMetadataBlockReader_Impl for Frame_Impl {
    fn GetContainerFormat(&self) -> Result<GUID> {
        Ok(guid(self.s.kind.container()))
    }

    fn GetCount(&self) -> Result<u32> {
        if let Some(b) = self.s.blocks() {
            return Ok(b.len() as u32);
        }
        // SAFETY: plain COM calls
        unsafe { block(&self.s.wine_frame()?)?.GetCount() }
    }

    fn GetReaderByIndex(&self, i: u32) -> Result<IWICMetadataReader> {
        if let Some(b) = self.s.blocks() {
            return b.get(i as usize).cloned().ok_or(E_INVALIDARG.into());
        }
        // SAFETY: plain COM calls
        unsafe { block(&self.s.wine_frame()?)?.GetReaderByIndex(i) }
    }

    fn GetEnumerator(&self) -> Result<IEnumUnknown> {
        // SAFETY: plain COM calls
        unsafe { block(&self.s.wine_frame()?)?.GetEnumerator() }
    }
}

/// A decoder over `bytes` for the factory: ours, or None when the bytes are not ours or do not
/// decode (the caller then asks Wine's factory); `on_demand`: the caller asked for
/// WICDecodeMetadataCacheOnDemand.
/// How the factory routes a sniffed file: ours to decode, ours to refuse (it would wrap Wine's
/// frame-size UINT and crash Wine's decoder), or Wine's to decode. The overflow guard runs before
/// `accepts`, so a file that would crash Wine is refused even for a kind ours does not decode in
/// this configuration (ICO with VMMATE_WIC2 unset: ours hands the kind over, but not a crashing one).
pub enum Route {
    Ours(IWICBitmapDecoder),
    Refuse(windows_core::HRESULT),
    Forward,
}

pub fn route(bytes: Vec<u8>, stream: Option<&IStream>, on_demand: bool) -> Route {
    let Some(kind) = Kind::sniff(&bytes) else {
        return Route::Forward;
    };
    if crate::oflow::overflows(kind, &bytes) {
        return Route::Refuse(super::GUARD_REFUSED);
    }
    if !super::multi::accepts(kind) {
        return Route::Forward;
    }
    if kind.multi() {
        return super::multi::ours(kind, bytes, stream).map_or(Route::Forward, Route::Ours);
    }
    match Shared::decode(kind, bytes, stream, on_demand) {
        Some(s) => Route::Ours(super::guard::decoder(Decoder::from_shared(s).into())),
        None => Route::Forward,
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use crate::com::GUARD_REFUSED;
    use crate::com::memstream::MemStream;
    use std::sync::Arc;

    /// A BMP file header (BITMAPFILEHEADER + BITMAPINFOHEADER) with the given geometry.
    fn bmp(w: i32, h: i32, bpp: u16, compression: u32) -> Vec<u8> {
        let off = 14 + 40;
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&((off + 64) as u32).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&(off as u32).to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&bpp.to_le_bytes());
        b.extend_from_slice(&compression.to_le_bytes());
        b.extend_from_slice(&[0; 84]);
        b
    }

    fn is_refuse(r: &Route) -> bool {
        matches!(r, Route::Refuse(hr) if *hr == GUARD_REFUSED)
    }

    #[test]
    fn route_refuses_a_wrapping_bmp_and_forwards_none() {
        // the three reproduced BMP wraps: RLE8, uncompressed, and the 32-bit-intermediate bitfields
        assert!(is_refuse(&route(bmp(0x4000_0000, 1, 8, 1), None, false)));
        assert!(is_refuse(&route(bmp(0x100, 0x40_0000, 32, 0), None, false)));
        assert!(is_refuse(&route(bmp(0x0800_0001, 1, 32, 3), None, false)));
    }

    #[test]
    fn route_never_refuses_a_normal_bmp_or_a_non_image() {
        // a normal frame is decoded or forwarded, never refused (the guard touches only wraps)
        assert!(!is_refuse(&route(bmp(16, 16, 24, 0), None, false)));
        assert!(matches!(
            route(b"not an image".to_vec(), None, false),
            Route::Forward
        ));
    }

    #[test]
    fn guard_stream_refuses_a_wrapping_bmp_and_restores_the_position() {
        let s = MemStream::stream(Arc::new(bmp(0x4000_0000, 1, 8, 1)));
        // SAFETY: plain IStream call into a local
        unsafe { s.Seek(7, windows::Win32::System::Com::STREAM_SEEK_SET, None) }.unwrap();
        assert_eq!(super::super::guard_stream(&s), Some(GUARD_REFUSED));
        let mut pos = 0u64;
        // SAFETY: plain IStream call into a local
        unsafe {
            s.Seek(
                0,
                windows::Win32::System::Com::STREAM_SEEK_CUR,
                Some(&raw mut pos),
            )
        }
        .unwrap();
        assert_eq!(pos, 7, "the guard restores the caller's stream position");
    }

    #[test]
    fn guard_stream_passes_a_normal_bmp() {
        let s = MemStream::stream(Arc::new(bmp(16, 16, 24, 0)));
        assert_eq!(super::super::guard_stream(&s), None);
    }

    #[test]
    fn guard_header_refuses_a_wrapping_dds_by_magic_bytes() {
        // a block-compressed DDS whose 32bpp frame wraps (width 0x80000000): refused by magic bytes
        // at the factory, without claiming the DDS class (a normal DDS still goes to Wine)
        let mut d = b"DDS ".to_vec();
        d.extend_from_slice(&124u32.to_le_bytes());
        d.extend_from_slice(&0x1007u32.to_le_bytes());
        d.extend_from_slice(&1u32.to_le_bytes());
        d.extend_from_slice(&0x8000_0000u32.to_le_bytes());
        d.extend_from_slice(&[0; 104]);
        assert_eq!(super::super::guard_header(&d), Some(GUARD_REFUSED));
    }

    #[test]
    fn guard_header_refuses_an_ico_wrap_in_any_configuration() {
        // an ICO with one entry whose embedded RLE8 DIB has width 0x40000000 (w*4 wraps); the ICO
        // guard runs whether or not this process decodes ICO (VMMATE_WIC2)
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&0x4000_0000i32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&8u16.to_le_bytes());
        dib.extend_from_slice(&1u32.to_le_bytes());
        dib.extend_from_slice(&[0; 20]);
        let mut ico = vec![0u8, 0, 1, 0, 1, 0];
        ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 8, 0]);
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&((6 + 16) as u32).to_le_bytes());
        ico.extend_from_slice(&dib);
        assert_eq!(super::super::guard_header(&ico), Some(GUARD_REFUSED));
    }

    fn wrapping_ico() -> Vec<u8> {
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&0x2000_0000i32.to_le_bytes());
        dib.extend_from_slice(&4i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        let mut ico = vec![0u8, 0, 1, 0, 1, 0];
        ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&((6 + 16) as u32).to_le_bytes());
        ico.extend_from_slice(&dib);
        ico
    }

    #[test]
    fn multi_initialize_refuses_a_wrapping_ico_before_its_wine_fallback() {
        // the ICO multi decoder (VMMATE_WIC2) forwards to Wine a file it cannot open; a wrapping
        // one is refused at Initialize first, and a second Initialize stays refused, not forwarded
        let d = crate::com::multi::new(codec::Kind::Ico);
        let s = MemStream::stream(Arc::new(wrapping_ico()));
        // SAFETY: plain COM calls on local objects
        unsafe {
            let e = d
                .Initialize(&s, WICDecodeMetadataCacheOnDemand)
                .unwrap_err();
            assert_eq!(e.code(), GUARD_REFUSED);
            let e = d
                .Initialize(&s, WICDecodeMetadataCacheOnDemand)
                .unwrap_err();
            assert_eq!(e.code(), GUARD_REFUSED);
        }
    }
}
