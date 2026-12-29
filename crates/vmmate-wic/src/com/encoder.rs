// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/wincodecs_common.c
//   Copyright 2020 Esme Povirk
// - dlls/windowscodecs/encoder.c
//   Copyright 2020 Esme Povirk
// - dlls/windowscodecs/bmpencode.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
// - dlls/windowscodecs/libpng.c
//   Copyright 2016 Dmitry Timoshkov
//   Copyright 2020 Esme Povirk
// - dlls/windowscodecs/libjpeg.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
// - dlls/windowscodecs/libtiff.c
//   Copyright 2010 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
//! Our IWICBitmapEncoder and IWICBitmapFrameEncode for PNG, JPEG, BMP and TIFF (behind
//! VMMATE_WIC2=1) over crate::enc. PNG, JPEG and TIFF answer as Wine 9.0's encoder.c
//! CommonEncoder and its frame (with the IWICMetadataBlockWriter stub), BMP as bmpencode.c.
//! Frames buffer their rows; PNG, JPEG and BMP are encoded at the frame's Commit, TIFF (every
//! frame) at the encoder's.
//!
//! Every call is recorded until the file is written. A frame we cannot encode (a pixel format
//! only Wine's encoder writes, a size past our cap, a variant crate::enc declines) is replayed
//! into Wine's encoder over the same stream before anything has been written to it: Initialize,
//! CreateNewFrame with the options read, SetSize, SetResolution, SetPixelFormat, SetPalette, the
//! buffered rows and Commit; from then on every call is Wine's.

use core::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    VARIANT_FALSE, VARIANT_TRUE, WINCODEC_ERR_NOTINITIALIZED, WINCODEC_ERR_UNSUPPORTEDOPERATION,
    WINCODEC_ERR_WRONGSTATE,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2};
use windows::Win32::System::Com::{
    IClassFactory, IClassFactory_Impl, IEnumUnknown, IStream, STATFLAG_NONAME, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_EMPTY, VT_I4, VT_R4, VT_UI1, VariantClear,
};
use windows_core::{
    BOOL, GUID, HRESULT, IUnknown, IUnknownImpl, Interface, OutRef, PCWSTR, PWSTR, Ref, Result,
    implement, w,
};

use super::{WINCODEC_ERR_COMPONENTNOTFOUND, fmt_of, guid, wine};
use crate::enc::{self, Image, bmp, jpeg, png, tiff};
use crate::fmt::{self, Fmt, MAX_FRAME_BYTES, row_bytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Png,
    Bmp,
    Jpeg,
    Tiff,
}

/// Our encoder class for CLSID `c` (DllGetClassObject).
pub fn class(c: &fmt::Guid) -> Option<Kind> {
    use crate::fmt::clsid::*;
    [
        (PNG_ENCODER, Kind::Png),
        (BMP_ENCODER, Kind::Bmp),
        (JPEG_ENCODER, Kind::Jpeg),
        (TIFF_ENCODER, Kind::Tiff),
    ]
    .into_iter()
    .find(|(g, _)| g == c)
    .map(|(_, k)| k)
}

/// Our encoder for container format `c` (the factory's CreateEncoder).
pub fn for_container(c: &GUID) -> Option<Kind> {
    [Kind::Png, Kind::Bmp, Kind::Jpeg, Kind::Tiff]
        .into_iter()
        .find(|k| k.container() == *c)
}

/// One encoder option: Wine's encoder_option_properties, plus bmpencode.c's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opt {
    Interlace,
    Filter,
    TiffCompression,
    CompressionQuality,
    ImageQuality,
    BitmapTransform,
    Luminance,
    Chrominance,
    Subsampling,
    SuppressApp0,
    V5Header,
}

impl Opt {
    fn prop(self) -> (PCWSTR, VARENUM) {
        let array = VARENUM(VT_I4.0 | VT_ARRAY.0);
        match self {
            Opt::Interlace => (w!("InterlaceOption"), VT_BOOL),
            Opt::Filter => (w!("FilterOption"), VT_UI1),
            Opt::TiffCompression => (w!("TiffCompressionMethod"), VT_UI1),
            Opt::CompressionQuality => (w!("CompressionQuality"), VT_R4),
            Opt::ImageQuality => (w!("ImageQuality"), VT_R4),
            Opt::BitmapTransform => (w!("BitmapTransform"), VT_UI1),
            Opt::Luminance => (w!("Luminance"), array),
            Opt::Chrominance => (w!("Chrominance"), array),
            Opt::Subsampling => (w!("JpegYCrCbSubsampling"), VT_UI1),
            Opt::SuppressApp0 => (w!("SuppressApp0"), VT_BOOL),
            Opt::V5Header => (w!("EnableV5Header32bppBGRA"), VT_BOOL),
        }
    }
}

impl Kind {
    fn clsid(self) -> GUID {
        match self {
            Kind::Png => CLSID_WICPngEncoder,
            Kind::Bmp => CLSID_WICBmpEncoder,
            Kind::Jpeg => CLSID_WICJpegEncoder,
            Kind::Tiff => CLSID_WICTiffEncoder,
        }
    }

    fn container(self) -> GUID {
        match self {
            Kind::Png => GUID_ContainerFormatPng,
            Kind::Bmp => GUID_ContainerFormatBmp,
            Kind::Jpeg => GUID_ContainerFormatJpeg,
            Kind::Tiff => GUID_ContainerFormatTiff,
        }
    }

    fn formats(self) -> &'static [Fmt] {
        match self {
            Kind::Png => png::FORMATS,
            Kind::Bmp => bmp::FORMATS,
            Kind::Jpeg => jpeg::FORMATS,
            Kind::Tiff => tiff::FORMATS,
        }
    }

    /// The options of the frame's property bag, in Wine's order.
    fn options(self) -> &'static [Opt] {
        match self {
            Kind::Png => &[Opt::Interlace, Opt::Filter],
            Kind::Bmp => &[Opt::V5Header],
            Kind::Jpeg => &[
                Opt::ImageQuality,
                Opt::BitmapTransform,
                Opt::Luminance,
                Opt::Chrominance,
                Opt::Subsampling,
                Opt::SuppressApp0,
            ],
            Kind::Tiff => &[Opt::TiffCompression, Opt::CompressionQuality],
        }
    }

    /// The format SetPixelFormat looks up for `g` (bmpencode.c and libtiff.c substitute some).
    fn remap(self, g: GUID) -> GUID {
        match self {
            Kind::Bmp if g == GUID_WICPixelFormatBlackWhite => GUID_WICPixelFormat1bppIndexed,
            Kind::Bmp | Kind::Tiff if g == GUID_WICPixelFormat2bppIndexed => {
                GUID_WICPixelFormat4bppIndexed
            }
            _ => g,
        }
    }

    /// Formats of Wine's list that crate::enc does not write: Wine's encoder takes the frame.
    fn wine_only(self, g: &GUID) -> bool {
        match self {
            Kind::Jpeg => *g == GUID_WICPixelFormat32bppCMYK,
            Kind::Tiff => *g == GUID_WICPixelFormat64bppPRGBA,
            _ => false,
        }
    }
}

/// A value read from the caller's property bag, as the option's type reads it.
#[derive(Clone, Copy, Debug)]
enum Val {
    Bool(bool),
    U1(u8),
    R4(f32),
}

#[derive(Clone, Copy, Debug, Default)]
struct Opts {
    png: png::Options,
    bmp: bmp::Options,
    jpeg: jpeg::Options,
    tiff: tiff::Options,
}

fn propbags(k: Kind) -> Vec<PROPBAG2> {
    k.options()
        .iter()
        .map(|o| {
            let (name, vt) = o.prop();
            PROPBAG2 {
                dwType: 1,
                vt,
                pstrName: PWSTR(name.0.cast_mut()),
                ..Default::default()
            }
        })
        .collect()
}

/// The caller's bag read as CommonEncoderFrame_Initialize reads it (one Read over the kind's
/// list; its failure is Initialize's), each value taken from the union as Wine takes it.
fn read_bag(k: Kind, bag: &IPropertyBag2) -> Result<Vec<Option<Val>>> {
    let props = propbags(k);
    let mut vars: Vec<VARIANT> = props.iter().map(|_| VARIANT::default()).collect();
    let mut hrs = vec![HRESULT(0); props.len()];
    // SAFETY: arrays of the count passed; the VARIANTs start empty
    let r = unsafe {
        bag.Read(
            props.len() as u32,
            props.as_ptr(),
            None,
            vars.as_mut_ptr(),
            hrs.as_mut_ptr(),
        )
    };
    let vals = vars
        .iter_mut()
        .zip(k.options())
        .map(|(v, o)| {
            // SAFETY: a VARIANT the bag wrote (or left empty); cleared once read
            unsafe {
                let a = &v.Anonymous.Anonymous;
                let val = (a.vt != VT_EMPTY)
                    .then(|| match o.prop().1 {
                        VT_BOOL => Some(Val::Bool(a.Anonymous.boolVal.0 != 0)),
                        VT_UI1 => Some(Val::U1(a.Anonymous.bVal)),
                        VT_R4 => Some(Val::R4(a.Anonymous.fltVal)),
                        _ => None,
                    })
                    .flatten();
                let _ = VariantClear(v);
                val
            }
        })
        .collect();
    r.map(|()| vals)
}

fn parse(k: Kind, vals: &[Option<Val>]) -> Opts {
    let mut o = Opts::default();
    for (opt, v) in k.options().iter().zip(vals) {
        match (opt, *v) {
            (Opt::Interlace, Some(Val::Bool(b))) => o.png.interlace = b,
            (Opt::Filter, Some(Val::U1(f))) => o.png.filter = if f > 6 { 0 } else { u32::from(f) },
            (Opt::ImageQuality, Some(Val::R4(q))) if (0.0..=1.0).contains(&q) => o.jpeg.quality = q,
            (Opt::Subsampling, Some(Val::U1(s))) => o.jpeg.subsampling = u32::from(s),
            (Opt::SuppressApp0, Some(Val::Bool(b))) => o.jpeg.suppress_app0 = b,
            (Opt::TiffCompression, Some(Val::U1(c))) => o.tiff.compression = u32::from(c),
            (Opt::CompressionQuality, Some(Val::R4(q))) if (0.0..=1.0).contains(&q) => {
                o.tiff.quality = q;
            }
            (Opt::V5Header, Some(Val::Bool(b))) => o.bmp.v5_header_32bpp_bgra = b,
            _ => {}
        }
    }
    o
}

/// One frame's record: its state as Wine's frame keeps it, and what the replay needs.
#[derive(Default)]
struct Frame {
    initialized: bool,
    /// values read from the caller's bag; None: Initialize without one (or not yet)
    bag: Option<Vec<Option<Val>>>,
    opts: Opts,
    size_set: bool,
    w: u32,
    h: u32,
    dpi: Option<(f64, f64)>,
    /// the format the caller last asked for, and ours for it
    req: Option<GUID>,
    fmt: Option<Fmt>,
    palette: Option<Vec<u32>>,
    /// rows started (Wine's frame_created; BMP: its bits allocated)
    created: bool,
    /// packed rows, top-down
    rows: Vec<u8>,
    lines: u32,
    committed: bool,
    stream: Option<IStream>,
    wine: Option<IWICBitmapFrameEncode>,
}

#[derive(Default)]
struct St {
    stream: Option<IStream>,
    frames: Vec<Frame>,
    uncommitted: bool,
    committed: bool,
    wine: Option<IWICBitmapEncoder>,
    /// TIFF, once a frame is written: the file's end and the last IFD's next pointer
    tiff: Option<(usize, usize)>,
}

struct Inner {
    kind: Kind,
    st: Mutex<St>,
}

// SAFETY: WIC encoders are free-threaded; the COM pointers held (the caller's stream, Wine's
// encoder and frames) are only called through under the lock, as Wine's under its critical section
unsafe impl Send for Inner {}
// SAFETY: as above
unsafe impl Sync for Inner {}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// modstats: an encode of ours counts `rust` on DllGetClassObject, a replay into Wine's encoder
/// `fallback`.
fn count(fell_back: bool) {
    let m = &crate::WINDOWSCODECS;
    if let Some(i) = m.exports.iter().position(|e| e.name == "DllGetClassObject") {
        if fell_back {
            m.fell_back(i);
        } else {
            m.served(i);
        }
    }
}

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

/// Wine's encoder of this kind, from windowscodecs_wine.dll's own class (Wine's factory would
/// find ours through the registry).
fn wine_encoder(k: Kind) -> Result<IWICBitmapEncoder> {
    let p = crate::WINDOWSCODECS
        .wine_proc("DllGetClassObject")
        .ok_or(windows_core::Error::from(WINCODEC_ERR_COMPONENTNOTFOUND))?;
    // SAFETY: Wine's DllGetClassObject; the class object's reference is ours
    unsafe {
        let get: GetClassObject = core::mem::transmute(p);
        let mut cf: *mut c_void = core::ptr::null_mut();
        get(&k.clsid(), &IClassFactory::IID, &mut cf).ok()?;
        if cf.is_null() {
            return Err(E_FAIL.into());
        }
        IClassFactory::from_raw(cf).CreateInstance::<Option<&IUnknown>, IWICBitmapEncoder>(None)
    }
}

/// Hands the encoder and every frame to Wine's encoder over the same stream, replaying what was
/// recorded. Nothing has been written to the stream yet.
fn switch(k: Kind, st: &mut St) -> Result<()> {
    // Wine's encoder cannot take over a TIFF we have begun writing (its libtiff starts a new file
    // at offset 0): past the first written frame, a frame we cannot encode is an error.
    if st.tiff.is_some() {
        return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
    }
    let stream = st
        .stream
        .clone()
        .ok_or(windows_core::Error::from(WINCODEC_ERR_NOTINITIALIZED))?;
    count(true);
    let w = wine_encoder(k)?;
    // SAFETY: plain COM calls on Wine's encoder and frames
    unsafe {
        w.Initialize(&stream, WICBitmapEncoderNoCache)?;
        st.wine = Some(w.clone());
        for f in &mut st.frames {
            let mut wf = None;
            let mut bag = None;
            let bp: *mut Option<IPropertyBag2> = if f.bag.is_some() {
                &mut bag
            } else {
                core::ptr::null_mut()
            };
            w.CreateNewFrame(&mut wf, bp)?;
            let wf = wf.ok_or(windows_core::Error::from(E_FAIL))?;
            f.wine = Some(wf.clone());
            let rows = core::mem::take(&mut f.rows);
            replay(k, f, &wf, bag.as_ref(), &rows)?;
        }
    }
    Ok(())
}

/// # Safety
/// `wf` is a fresh frame of Wine's encoder.
unsafe fn replay(
    k: Kind,
    f: &Frame,
    wf: &IWICBitmapFrameEncode,
    bag: Option<&IPropertyBag2>,
    rows: &[u8],
) -> Result<()> {
    if !f.initialized {
        return Ok(());
    }
    // SAFETY: plain COM calls; each VARIANT holds a scalar
    unsafe {
        if let (Some(b), Some(vals)) = (bag, &f.bag) {
            for ((o, v), p) in k.options().iter().zip(vals).zip(propbags(k)) {
                let Some(v) = *v else { continue };
                let mut var = VARIANT::default();
                let a = &mut *var.Anonymous.Anonymous;
                a.vt = o.prop().1;
                match v {
                    Val::Bool(x) => {
                        a.Anonymous.boolVal = if x { VARIANT_TRUE } else { VARIANT_FALSE };
                    }
                    Val::U1(x) => a.Anonymous.bVal = x,
                    Val::R4(x) => a.Anonymous.fltVal = x,
                }
                let _ = b.Write(1, &p, &var);
            }
        }
        wf.Initialize(bag)?;
        if f.size_set {
            wf.SetSize(f.w, f.h)?;
        }
        if let Some((x, y)) = f.dpi {
            wf.SetResolution(x, y)?;
        }
        if let Some(mut g) = f.req {
            wf.SetPixelFormat(&mut g)?;
        }
        if let Some(p) = &f.palette {
            let pal = super::palette::new();
            pal.InitializeCustom(p)?;
            wf.SetPalette(&pal)?;
        }
        if f.lines > 0 {
            wf.WritePixels(f.lines, (rows.len() / f.lines as usize) as u32, rows)?;
        }
        if f.committed {
            wf.Commit()?;
        }
    }
    Ok(())
}

fn image(f: &Frame) -> Option<Image<'_>> {
    let fmt = f.fmt?;
    Some(Image {
        width: f.w,
        height: f.h,
        fmt,
        stride: row_bytes(f.w, fmt.bpp())?,
        pixels: &f.rows,
        palette: f.palette.as_deref(),
        dpi: f.dpi.unwrap_or((0.0, 0.0)),
    })
}

fn encode_frame(k: Kind, f: &Frame) -> core::result::Result<Vec<u8>, enc::Error> {
    let img = image(f).ok_or(enc::Error::Unsupported)?;
    match k {
        Kind::Png => png::encode(&img, &f.opts.png),
        Kind::Jpeg => jpeg::encode(&img, &f.opts.jpeg),
        Kind::Bmp | Kind::Tiff => Err(enc::Error::Unsupported),
    }
}

/// Bytes per staged write (BMP rows bottom-up) and per converted band (WriteSource).
const CHUNK_BYTES: usize = 256 << 10;

/// Grows the stream to `end` bytes when it is shorter, never shrinking it (the writes that
/// follow would not): one allocation for them instead of one per write.
fn presize(s: &IStream, end: u64) {
    let mut st = Default::default();
    // SAFETY: plain IStream calls
    unsafe {
        if s.Stat(&mut st, STATFLAG_NONAME).is_ok() && st.cbSize < end {
            let _ = s.SetSize(end);
        }
    }
}

fn write_all(s: &IStream, mut b: &[u8]) -> Result<()> {
    while !b.is_empty() {
        let n = b.len().min(1 << 30);
        let mut got = 0u32;
        // SAFETY: `n` readable bytes
        unsafe { s.Write(b.as_ptr().cast(), n as u32, Some(&mut got)).ok()? };
        if got as usize != n {
            return Err(E_FAIL.into());
        }
        b = &b[n..];
    }
    Ok(())
}

/// A new encoder of kind `k`, guarded.
pub fn new(k: Kind) -> IWICBitmapEncoder {
    super::guard::encoder(
        Encoder(Arc::new(Inner {
            kind: k,
            st: Mutex::new(St::default()),
        }))
        .into(),
    )
}

/// The class object of encoder class `k`, queried for `iid` into `out`.
///
/// # Safety
/// DllGetClassObject's contract (`iid` and `out` valid).
pub unsafe fn class_object(k: Kind, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    let cf: IClassFactory = Factory { kind: k }.into();
    // SAFETY: the caller's contract
    unsafe { cf.query(iid, out) }
}

#[implement(IClassFactory)]
struct Factory {
    kind: Kind,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked out-pointer
        unsafe { *out = core::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        // SAFETY: QueryInterface into the caller's out-pointer
        unsafe { new(self.kind).query(iid, out).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

#[implement(IWICBitmapEncoder)]
struct Encoder(Arc<Inner>);

impl IWICBitmapEncoder_Impl for Encoder_Impl {
    fn Initialize(&self, stream: Ref<IStream>, cache: WICBitmapEncoderCacheOption) -> Result<()> {
        let s = stream
            .ok()
            .map_err(|_| windows_core::Error::from(E_POINTER))?;
        let mut st = self.0.lock();
        if let Some(w) = st.wine.clone() {
            drop(st);
            // SAFETY: plain COM call
            return unsafe { w.Initialize(s, cache) };
        }
        if self.0.kind != Kind::Bmp && st.stream.is_some() {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        st.stream = Some(s.clone());
        Ok(())
    }

    fn GetContainerFormat(&self) -> Result<GUID> {
        Ok(self.0.kind.container())
    }

    fn GetEncoderInfo(&self) -> Result<IWICBitmapEncoderInfo> {
        // SAFETY: plain COM calls on Wine's factory
        unsafe { wine()?.CreateComponentInfo(&self.0.kind.clsid())?.cast() }
    }

    fn SetColorContexts(&self, _n: u32, _c: *const Option<IWICColorContext>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetPalette(&self, _p: Ref<IWICPalette>) -> Result<()> {
        Err(if self.0.lock().stream.is_some() {
            WINCODEC_ERR_UNSUPPORTEDOPERATION
        } else {
            WINCODEC_ERR_NOTINITIALIZED
        }
        .into())
    }

    fn SetThumbnail(&self, _t: Ref<IWICBitmapSource>) -> Result<()> {
        Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
    }

    fn SetPreview(&self, _p: Ref<IWICBitmapSource>) -> Result<()> {
        Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
    }

    fn CreateNewFrame(
        &self,
        frame: OutRef<IWICBitmapFrameEncode>,
        options: OutRef<IPropertyBag2>,
    ) -> Result<()> {
        let k = self.0.kind;
        let mut st = self.0.lock();
        if let Some(w) = st.wine.clone() {
            drop(st);
            let (mut f, mut b) = (None, None);
            let bp: *mut Option<IPropertyBag2> = if options.is_null() {
                core::ptr::null_mut()
            } else {
                &mut b
            };
            // SAFETY: plain COM call into our locals
            unsafe { w.CreateNewFrame(&mut f, bp)? };
            if let Some(b) = b {
                options.write(Some(b))?;
            }
            return frame.write(f);
        }
        if frame.is_null() {
            return Err(E_INVALIDARG.into());
        }
        if k == Kind::Bmp {
            if !st.frames.is_empty() {
                return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
            }
            if st.stream.is_none() {
                return Err(WINCODEC_ERR_NOTINITIALIZED.into());
            }
        } else {
            if !st.frames.is_empty() && k != Kind::Tiff {
                return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
            }
            if st.stream.is_none() || st.committed || st.uncommitted {
                return Err(WINCODEC_ERR_NOTINITIALIZED.into());
            }
        }
        let bag = if options.is_null() {
            None
        } else {
            let f: IWICComponentFactory = wine()?.cast()?;
            // SAFETY: plain COM call; Wine's bag copies the names
            Some(unsafe { f.CreateEncoderPropertyBag(&propbags(k))? })
        };
        if st.frames.try_reserve(1).is_err() {
            return Err(E_OUTOFMEMORY.into());
        }
        let i = st.frames.len();
        let stream = st.stream.clone();
        st.frames.push(Frame {
            stream,
            ..Default::default()
        });
        st.uncommitted = k != Kind::Bmp;
        drop(st);
        let fr = Fr {
            inner: self.0.clone(),
            i,
        };
        let obj: IWICBitmapFrameEncode = if k == Kind::Bmp {
            BmpFrame(fr).into()
        } else {
            super::guard::encoder_frame(FrameEncode(fr).into())
        };
        if let Some(b) = bag {
            options.write(Some(b))?;
        }
        frame.write(Some(obj))
    }

    fn Commit(&self) -> Result<()> {
        let k = self.0.kind;
        let mut st = self.0.lock();
        if let Some(w) = st.wine.clone() {
            drop(st);
            // SAFETY: plain COM call
            return unsafe { w.Commit() };
        }
        if k == Kind::Bmp {
            return match st.frames.first() {
                Some(f) if f.committed => Ok(()),
                _ => Err(WINCODEC_ERR_WRONGSTATE.into()),
            };
        }
        if st.committed || st.uncommitted {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        if k == Kind::Tiff && st.tiff.is_none() {
            switch(k, &mut st)?;
            let w = st.wine.clone().ok_or(windows_core::Error::from(E_FAIL))?;
            drop(st);
            // SAFETY: plain COM call
            return unsafe { w.Commit() };
        }
        st.committed = true;
        Ok(())
    }

    fn GetMetadataQueryWriter(&self) -> Result<IWICMetadataQueryWriter> {
        Err(E_NOTIMPL.into())
    }
}

/// A frame: its encoder's shared state and its index there.
struct Fr {
    inner: Arc<Inner>,
    i: usize,
}

/// Runs `$call` on the frame's Wine frame once the frame has been handed over; otherwise
/// goes on with the lock held in `$st`.
macro_rules! ours {
    ($self:ident, $st:ident, |$w:ident| $call:expr) => {
        let mut $st = $self.inner.lock();
        if let Some($w) = $st.frames[$self.i].wine.clone() {
            drop($st);
            // SAFETY: plain COM call on Wine's frame with the caller's arguments
            return unsafe { $call };
        }
    };
}

impl Fr {
    fn wine(&self) -> Option<IWICBitmapFrameEncode> {
        self.inner.lock().frames[self.i].wine.clone()
    }

    fn initialize(&self, bag: Option<&IPropertyBag2>) -> Result<()> {
        let k = self.inner.kind;
        if let Some(w) = self.wine() {
            // SAFETY: plain COM call
            return unsafe { w.Initialize(bag) };
        }
        let vals = match bag {
            Some(b) if k == Kind::Bmp => read_bag(k, b).ok(),
            Some(b) => Some(read_bag(k, b)?),
            None => None,
        };
        ours!(self, st, |w| w.Initialize(bag));
        let f = &mut st.frames[self.i];
        if f.initialized {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        f.opts = parse(k, vals.as_deref().unwrap_or(&[]));
        f.bag = vals;
        f.initialized = true;
        Ok(())
    }

    fn set_size(&self, w: u32, h: u32) -> Result<()> {
        ours!(self, st, |wf| wf.SetSize(w, h));
        let f = &mut st.frames[self.i];
        if !f.initialized || f.created {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        (f.w, f.h, f.size_set) = (w, h, true);
        Ok(())
    }

    fn set_resolution(&self, x: f64, y: f64) -> Result<()> {
        ours!(self, st, |w| w.SetResolution(x, y));
        let f = &mut st.frames[self.i];
        if !f.initialized || f.created {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        f.dpi = Some((x, y));
        Ok(())
    }

    fn set_pixel_format(&self, p: *mut GUID) -> Result<()> {
        if p.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let k = self.inner.kind;
        ours!(self, st, |w| w.SetPixelFormat(p));
        let begun = st.tiff.is_some();
        let f = &mut st.frames[self.i];
        if !f.initialized || f.created {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        // SAFETY: checked pointer
        let req = unsafe { *p };
        let mut g = k.remap(req);
        // past a streamed TIFF frame Wine's encoder cannot take over: our nearest format instead
        if k == Kind::Tiff && begun && g == GUID_WICPixelFormat64bppPRGBA {
            g = GUID_WICPixelFormat64bppRGBA;
        }
        if k.wine_only(&g) {
            switch(k, &mut st)?;
            let w = st.frames[self.i].wine.clone();
            drop(st);
            let w = w.ok_or(windows_core::Error::from(E_FAIL))?;
            // SAFETY: plain COM call with the caller's pointer
            return unsafe { w.SetPixelFormat(p) };
        }
        let fmt = fmt_of(&g)
            .filter(|x| k.formats().contains(x))
            .unwrap_or(k.formats()[0]);
        (f.req, f.fmt) = (Some(req), Some(fmt));
        // SAFETY: checked pointer
        unsafe { *p = guid(fmt.guid()) };
        Ok(())
    }

    fn set_palette(&self, pal: Option<&IWICPalette>) -> Result<()> {
        let pal = pal.ok_or(windows_core::Error::from(E_INVALIDARG))?;
        let bmp = self.inner.kind == Kind::Bmp;
        ours!(self, st, |w| w.SetPalette(pal));
        let f = &mut st.frames[self.i];
        if !f.initialized {
            return Err(WINCODEC_ERR_NOTINITIALIZED.into());
        }
        if !bmp && f.created {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        let mut c = [0u32; 256];
        let mut n = 0u32;
        // SAFETY: plain COM call into a local array
        unsafe { pal.GetColors(&mut c, &mut n)? };
        f.palette = Some(c[..(n as usize).min(256)].to_vec());
        Ok(())
    }

    fn write_pixels(&self, n: u32, stride: u32, size: u32, px: *const u8) -> Result<()> {
        let k = self.inner.kind;
        ours!(self, st, |w| w.WritePixels(
            n,
            stride,
            if px.is_null() {
                &[]
            } else {
                core::slice::from_raw_parts(px, size as usize)
            }
        ));
        let f = &mut st.frames[self.i];
        let fmt = match f.fmt {
            Some(x) if f.initialized && f.w != 0 && f.h != 0 => x,
            _ => return Err(WINCODEC_ERR_WRONGSTATE.into()),
        };
        let rb = (u64::from(f.w) * u64::from(fmt.bpp())).div_ceil(8);
        if k != Kind::Bmp
            && (n == 0
                || f.h - f.lines < n
                || u64::from(stride) < rb
                || u64::from(size) < u64::from(stride) * u64::from(n - 1) + rb
                || px.is_null())
        {
            return Err(E_INVALIDARG.into());
        }
        if !f.created {
            let total = rb * u64::from(f.h);
            if total > MAX_FRAME_BYTES as u64 || f.rows.try_reserve_exact(total as usize).is_err() {
                switch(k, &mut st)?;
                drop(st);
                return self.write_pixels(n, stride, size, px);
            }
            f.created = true;
        }
        if k == Kind::Bmp {
            let stride4 = (u64::from(f.w) * u64::from(fmt.bpp())).div_ceil(32) * 4;
            let ok = if n == 0 {
                stride4 == rb
            } else {
                n <= f.h - f.lines
                    && u64::from(stride) >= rb
                    && u64::from(size) >= u64::from(stride) * u64::from(n - 1) + rb
            };
            if !ok || (n > 0 && px.is_null()) {
                return Err(E_INVALIDARG.into());
            }
        }
        for y in 0..u64::from(n) {
            // SAFETY: WritePixels' contract: `n` rows `stride` bytes apart, within `size`
            // (checked above for every kind, as CommonEncoder checks it)
            let row = unsafe {
                core::slice::from_raw_parts(px.add((y * u64::from(stride)) as usize), rb as usize)
            };
            f.rows.extend_from_slice(row);
        }
        f.lines += n;
        Ok(())
    }

    fn write_source(&self, src: Option<&IWICBitmapSource>, prc: *const WICRect) -> Result<()> {
        if let Some(w) = self.wine() {
            // SAFETY: plain COM call
            return unsafe { w.WriteSource(src, prc) };
        }
        let src = src.ok_or(windows_core::Error::from(E_INVALIDARG))?;
        let snap = |s: &Self| {
            let st = s.inner.lock();
            let f = &st.frames[s.i];
            (
                f.initialized,
                f.fmt,
                f.w,
                f.h,
                f.dpi.unwrap_or((0.0, 0.0)),
                f.palette.as_ref().is_none_or(|p| p.is_empty()),
            )
        };
        let (init, fmt, w, h, dpi, _) = snap(self);
        if !init {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        // configure_write_source (wincodecs_common.c)
        // SAFETY: plain COM calls on the caller's source and rectangle
        unsafe {
            let (mut width, mut height) = (w as i32, h as i32);
            if width == 0 && height == 0 {
                if prc.is_null() {
                    let (mut sw, mut sh) = (0, 0);
                    src.GetSize(&mut sw, &mut sh)?;
                    if sw == 0 || sh == 0 {
                        return Err(E_INVALIDARG.into());
                    }
                    (width, height) = (sw as i32, sh as i32);
                } else {
                    let r = *prc;
                    if r.Width <= 0 || r.Height <= 0 {
                        return Err(E_INVALIDARG.into());
                    }
                    (width, height) = (r.Width, r.Height);
                }
                self.set_size(width as u32, height as u32)?;
            }
            if width == 0 || height == 0 {
                return Err(E_INVALIDARG.into());
            }
            if fmt.is_none() {
                let mut g = src.GetPixelFormat()?;
                self.set_pixel_format(&mut g)?;
            }
            if dpi.0 == 0.0 || dpi.1 == 0.0 {
                let (mut x, mut y) = (0.0, 0.0);
                src.GetResolution(&mut x, &mut y)?;
                self.set_resolution(x, y)?;
            }
        }
        if let Some(w) = self.wine() {
            // SAFETY: plain COM call; Wine's frame is configured as ours was
            return unsafe { w.WriteSource(src, prc) };
        }
        // write_source (wincodecs_common.c)
        let (_, fmt, w, _, _, no_palette) = snap(self);
        let fmt = fmt.ok_or(windows_core::Error::from(WINCODEC_ERR_WRONGSTATE))?;
        // SAFETY: plain COM calls; the buffer is ours
        unsafe {
            let rc = if prc.is_null() {
                let (mut sw, mut sh) = (0, 0);
                src.GetSize(&mut sw, &mut sh)?;
                WICRect {
                    X: 0,
                    Y: 0,
                    Width: sw as i32,
                    Height: sh as i32,
                }
            } else {
                *prc
            };
            if rc.Width != w as i32 || rc.Height <= 0 {
                return Err(E_INVALIDARG.into());
            }
            let conv = super::converter::convert_source(&guid(fmt.guid()), src)
                .map_err(|_| windows_core::Error::from(E_NOTIMPL))?;
            if no_palette && fmt.indexed() {
                let p = super::palette::new();
                conv.CopyPalette(&p)?;
                self.set_palette(Some(&p))?;
            }
            let stride = (u64::from(fmt.bpp()) * u64::from(w)).div_ceil(8);
            let total = stride * rc.Height as u64;
            if total > u64::from(u32::MAX) || total > MAX_FRAME_BYTES as u64 {
                return Err(E_OUTOFMEMORY.into());
            }
            let height = rc.Height as u32;
            let (sw, sh) = {
                let (mut sw, mut sh) = (0u32, 0u32);
                conv.GetSize(&mut sw, &mut sh)?;
                (i64::from(sw), i64::from(sh))
            };
            let inside = rc.X >= 0
                && rc.Y >= 0
                && i64::from(rc.X) + i64::from(rc.Width) <= sw
                && i64::from(rc.Y) + i64::from(rc.Height) <= sh;
            let room = {
                let st = self.inner.lock();
                let f = &st.frames[self.i];
                u64::from(f.lines) + u64::from(height) <= u64::from(f.h)
            };
            let band = ((CHUNK_BYTES as u64 / stride.max(1)).max(1) as u32).min(height);
            let (n, banded) = if inside && room && band < height {
                (band, true)
            } else {
                (height, false)
            };
            let mut buf = Vec::new();
            if buf.try_reserve_exact(n as usize * stride as usize).is_err() {
                return Err(E_OUTOFMEMORY.into());
            }
            buf.resize(n as usize * stride as usize, 0u8);
            if !banded {
                conv.CopyPixels(&rc, stride as u32, &mut buf)?;
                return self.write_pixels(height, stride as u32, total as u32, buf.as_ptr());
            }
            let mut y = 0;
            while y < height {
                let m = band.min(height - y);
                let r = WICRect {
                    X: rc.X,
                    Y: rc.Y + y as i32,
                    Width: rc.Width,
                    Height: m as i32,
                };
                let len = m as usize * stride as usize;
                conv.CopyPixels(&r, stride as u32, &mut buf[..len])?;
                self.write_pixels(m, stride as u32, len as u32, buf.as_ptr())?;
                y += m;
            }
            Ok(())
        }
    }

    fn commit(&self) -> Result<()> {
        let k = self.inner.kind;
        ours!(self, guard, |w| w.Commit());
        let st = &mut *guard;
        let f = &mut st.frames[self.i];
        if !f.created || f.lines != f.h || f.committed {
            return Err(WINCODEC_ERR_WRONGSTATE.into());
        }
        if k == Kind::Tiff {
            let (base, link) = st.tiff.unwrap_or((tiff::HEADER.len(), 4));
            let piece = image(f)
                .ok_or(enc::Error::Unsupported)
                .and_then(|i| tiff::piece(&i, &f.opts.tiff, base));
            let Ok(p) = piece else {
                if st.tiff.is_some() {
                    return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
                }
                f.committed = true;
                return switch(k, st);
            };
            let s = f.stream.clone().ok_or(windows_core::Error::from(E_FAIL))?;
            // SAFETY: plain IStream calls
            unsafe {
                if st.tiff.is_none() {
                    s.Seek(0, STREAM_SEEK_SET, None)?;
                    write_all(&s, &tiff::HEADER)?;
                }
                presize(&s, p.end as u64);
                s.Seek(base as i64, STREAM_SEEK_SET, None)?;
                write_all(&s, &p.bytes)?;
                if p.rows_follow {
                    if let Some(fmt) = f.fmt {
                        tiff::to_file_order(fmt, &mut f.rows);
                    }
                    let w = write_all(&s, &f.rows);
                    if let (Err(_), Some(fmt)) = (&w, f.fmt) {
                        tiff::to_file_order(fmt, &mut f.rows);
                    }
                    w?;
                }
                s.Seek(link as i64, STREAM_SEEK_SET, None)?;
                write_all(&s, &(p.ifd as u32).to_le_bytes())?;
                s.Seek(p.end as i64, STREAM_SEEK_SET, None)?;
            }
            count(false);
            f.committed = true;
            f.rows = Vec::new();
            st.tiff = Some((p.end, p.link));
            st.uncommitted = false;
            return Ok(());
        }
        let s = f.stream.clone().ok_or(windows_core::Error::from(E_FAIL))?;
        if k == Kind::Bmp {
            let built = image(f)
                .ok_or(enc::Error::Unsupported)
                .and_then(|i| Ok((bmp::header(&i, &f.opts.bmp)?, i.stride)));
            let Ok(((head, stride), rb)) = built else {
                f.committed = true;
                return switch(k, st);
            };
            // SAFETY: plain IStream call
            unsafe { s.Seek(0, STREAM_SEEK_SET, None)? };
            presize(
                &s,
                (head.len() as u64).saturating_add(stride as u64 * u64::from(f.h)),
            );
            write_all(&s, &head)?;
            let mut stage = Vec::new();
            if stage
                .try_reserve_exact((CHUNK_BYTES / stride).max(1) * stride)
                .is_err()
            {
                return Err(E_OUTOFMEMORY.into());
            }
            for row in f.rows.chunks_exact(rb).rev() {
                stage.extend_from_slice(row);
                stage.resize(stage.len() + stride - rb, 0);
                if stage.len() + stride > stage.capacity() {
                    write_all(&s, &stage)?;
                    stage.clear();
                }
            }
            write_all(&s, &stage)?;
        } else {
            let Ok(file) = encode_frame(k, f) else {
                f.committed = true;
                return switch(k, st);
            };
            write_all(&s, &file)?;
        }
        count(false);
        f.committed = true;
        f.rows = Vec::new();
        st.uncommitted = false;
        Ok(())
    }

    fn query_writer(&self, bw: Option<IWICMetadataBlockWriter>) -> Result<IWICMetadataQueryWriter> {
        let st = self.inner.lock();
        let f = &st.frames[self.i];
        if let Some(w) = f.wine.clone() {
            drop(st);
            // SAFETY: plain COM call
            return unsafe { w.GetMetadataQueryWriter() };
        }
        if !f.initialized {
            return Err(WINCODEC_ERR_NOTINITIALIZED.into());
        }
        drop(st);
        let Some(bw) = bw else {
            return Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into());
        };
        let f: IWICComponentFactory = wine()?.cast()?;
        // SAFETY: plain COM call; Wine's query writer holds our block writer
        unsafe { f.CreateQueryWriterFromBlockWriter(&bw) }
    }
}

/// A PNG, JPEG or TIFF frame (CommonEncoderFrame, with its block writer).
#[implement(IWICBitmapFrameEncode, IWICMetadataBlockWriter)]
struct FrameEncode(Fr);

/// A BMP frame (BmpFrameEncode: no block writer).
#[implement(IWICBitmapFrameEncode)]
struct BmpFrame(Fr);

macro_rules! frame_impl {
    ($t:ty, $bw:expr) => {
        impl IWICBitmapFrameEncode_Impl for $t {
            fn Initialize(&self, bag: Ref<IPropertyBag2>) -> Result<()> {
                self.0.initialize(bag.as_ref())
            }

            fn SetSize(&self, w: u32, h: u32) -> Result<()> {
                self.0.set_size(w, h)
            }

            fn SetResolution(&self, x: f64, y: f64) -> Result<()> {
                self.0.set_resolution(x, y)
            }

            fn SetPixelFormat(&self, p: *mut GUID) -> Result<()> {
                self.0.set_pixel_format(p)
            }

            fn SetColorContexts(&self, _n: u32, _c: *const Option<IWICColorContext>) -> Result<()> {
                Err(E_NOTIMPL.into())
            }

            fn SetPalette(&self, p: Ref<IWICPalette>) -> Result<()> {
                self.0.set_palette(p.as_ref())
            }

            fn SetThumbnail(&self, _t: Ref<IWICBitmapSource>) -> Result<()> {
                Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
            }

            fn WritePixels(&self, n: u32, stride: u32, size: u32, px: *const u8) -> Result<()> {
                self.0.write_pixels(n, stride, size, px)
            }

            fn WriteSource(&self, src: Ref<IWICBitmapSource>, prc: *const WICRect) -> Result<()> {
                self.0.write_source(src.as_ref(), prc)
            }

            fn Commit(&self) -> Result<()> {
                self.0.commit()
            }

            fn GetMetadataQueryWriter(&self) -> Result<IWICMetadataQueryWriter> {
                let bw: fn(&Self) -> Option<IWICMetadataBlockWriter> = $bw;
                self.0.query_writer(bw(self))
            }
        }
    };
}

frame_impl!(FrameEncode_Impl, |s| Some(s.to_interface()));
frame_impl!(BmpFrame_Impl, |_| None);

impl IWICMetadataBlockReader_Impl for FrameEncode_Impl {
    fn GetContainerFormat(&self) -> Result<GUID> {
        Err(E_NOTIMPL.into())
    }

    fn GetCount(&self) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn GetReaderByIndex(&self, _i: u32) -> Result<IWICMetadataReader> {
        Err(E_NOTIMPL.into())
    }

    fn GetEnumerator(&self) -> Result<IEnumUnknown> {
        Err(E_NOTIMPL.into())
    }
}

impl IWICMetadataBlockWriter_Impl for FrameEncode_Impl {
    fn InitializeFromBlockReader(&self, _r: Ref<IWICMetadataBlockReader>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetWriterByIndex(&self, _i: u32) -> Result<IWICMetadataWriter> {
        Err(E_NOTIMPL.into())
    }

    fn AddWriter(&self, _w: Ref<IWICMetadataWriter>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetWriterByIndex(&self, _i: u32, _w: Ref<IWICMetadataWriter>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn RemoveWriterByIndex(&self, _i: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}
