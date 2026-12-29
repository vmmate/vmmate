// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/metadatahandler.c
//   Copyright 2012 Vincent Povirk for CodeWeavers
//   Copyright 2012 Dmitry Timoshkov
// - dlls/windowscodecs/libtiff.c
//   Copyright 2010 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
//! Our metadata readers (VMMATE_WIC2=1): CLSID_WIC{Ifd,Exif,Gps,App1,XMP}MetadataReader
//! over crate::meta, answering as Wine master's metadatahandler.c (items as its PROPVARIANTs in
//! CoTaskMem, GetValue's matching, LoadEx's persist options and cached stream). Nested readers
//! (Exif, GPS, Interop, the XMP arrays and structs) are objects of this type too, made once per
//! load. `block_readers` hands a TIFF page's and a JPEG file's readers to our frames.

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, FILETIME, S_FALSE,
    VARIANT_FALSE, VARIANT_TRUE, WINCODEC_ERR_BADMETADATAHEADER, WINCODEC_ERR_PROPERTYNOTFOUND,
    WINCODEC_ERR_STREAMNOTAVAILABLE,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{
    CAC, CADBL, CAFLT, CAH, CAI, CAL, CAUB, CAUH, CAUI, CAUL, PROPVAR_CHANGE_FLAGS,
    PROPVAR_COMPARE_FLAGS, PROPVARIANT, PVCU_DEFAULT, PropVariantChangeType, PropVariantClear,
    PropVariantCompareEx,
};
use windows::Win32::System::Com::{
    BLOB, CoTaskMemAlloc, IClassFactory, IClassFactory_Impl, IPersist_Impl, IPersistStream_Impl,
    IStream, STREAM_SEEK_CUR, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::*;
use windows_core::{
    BOOL, ComObject, GUID, HRESULT, IUnknown, IUnknownImpl, Interface, PSTR, PWSTR, Ref, Result,
    implement,
};

use super::read_stream_at;
use crate::fmt;
use crate::meta::{self, Format, Value};

/// PVCF_USESTRCMPI (propvarutil.h)
const USESTRCMPI: PROPVAR_COMPARE_FLAGS = PROPVAR_COMPARE_FLAGS(0x10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Ifd,
    Exif,
    Gps,
    Interop,
    App1,
    Xmp,
    XmpStruct,
    XmpBag,
    XmpSeq,
    XmpAlt,
}

impl Class {
    fn of(f: Format) -> Option<Class> {
        Some(match f {
            Format::Ifd => Class::Ifd,
            Format::Exif => Class::Exif,
            Format::Gps => Class::Gps,
            Format::Interop => Class::Interop,
            Format::App1 => Class::App1,
            Format::Xmp => Class::Xmp,
            Format::XmpStruct => Class::XmpStruct,
            Format::XmpBag => Class::XmpBag,
            Format::XmpSeq => Class::XmpSeq,
            Format::XmpAlt => Class::XmpAlt,
            Format::Unknown => return None,
        })
    }

    fn meta(self) -> Format {
        match self {
            Class::Ifd => Format::Ifd,
            Class::Exif => Format::Exif,
            Class::Gps => Format::Gps,
            Class::Interop => Format::Interop,
            Class::App1 => Format::App1,
            Class::Xmp => Format::Xmp,
            Class::XmpStruct => Format::XmpStruct,
            Class::XmpBag => Format::XmpBag,
            Class::XmpSeq => Format::XmpSeq,
            Class::XmpAlt => Format::XmpAlt,
        }
    }

    fn clsid(self) -> GUID {
        match self {
            Class::Ifd => CLSID_WICIfdMetadataReader,
            Class::Exif => CLSID_WICExifMetadataReader,
            Class::Gps => CLSID_WICGpsMetadataReader,
            Class::Interop => CLSID_WICInteropMetadataReader,
            Class::App1 => CLSID_WICApp1MetadataReader,
            Class::Xmp => CLSID_WICXMPMetadataReader,
            Class::XmpStruct => CLSID_WICXMPStructMetadataReader,
            Class::XmpBag => CLSID_WICXMPBagMetadataReader,
            Class::XmpSeq => CLSID_WICXMPSeqMetadataReader,
            Class::XmpAlt => CLSID_WICXMPAltMetadataReader,
        }
    }

    fn format(self) -> GUID {
        match self {
            Class::Ifd => GUID_MetadataFormatIfd,
            Class::Exif => GUID_MetadataFormatExif,
            Class::Gps => GUID_MetadataFormatGps,
            Class::Interop => GUID_MetadataFormatInterop,
            Class::App1 => GUID_MetadataFormatApp1,
            Class::Xmp => GUID_MetadataFormatXMP,
            Class::XmpStruct => GUID_MetadataFormatXMPStruct,
            Class::XmpBag => GUID_MetadataFormatXMPBag,
            Class::XmpSeq => GUID_MetadataFormatXMPSeq,
            Class::XmpAlt => GUID_MetadataFormatXMPAlt,
        }
    }
}

/// The reader class DllGetClassObject serves for `c` (Wine's IFD, Wine master's Exif, GPS and
/// App1, Windows' XMP).
pub fn class(c: &fmt::Guid) -> Option<Class> {
    use crate::fmt::clsid::*;
    [
        (IFD_READER, Class::Ifd),
        (EXIF_READER, Class::Exif),
        (GPS_READER, Class::Gps),
        (APP1_READER, Class::App1),
        (XMP_READER, Class::Xmp),
    ]
    .into_iter()
    .find(|(g, _)| g == c)
    .map(|(_, k)| k)
}

/// The class object of reader class `c`, queried for `iid` into `out`.
///
/// # Safety
/// DllGetClassObject's contract (`iid` and `out` valid).
pub unsafe fn class_object(c: Class, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    let cf: IClassFactory = Factory { class: c }.into();
    // SAFETY: the caller's contract
    unsafe { cf.query(iid, out) }
}

/// A new, empty reader of class `c` (LoadEx fills it).
pub fn create(c: Class) -> IWICMetadataReader {
    new(c, Vec::new(), 0)
}

#[implement(IClassFactory)]
struct Factory {
    class: Class,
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
        unsafe { new(self.class, Vec::new(), 0).query(iid, out).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// Our readers for frame `frame` of a file of container `container`: a TIFF page's IFD reader
/// (as Wine's tiff_decoder_get_metadata_blocks: the page's byte order, no cached stream), a JPEG
/// file's App1 and XMP readers (meta::jpeg_blocks); None where Wine's block reader answers (other
/// containers, a block we cannot read). `page`: a TIFF page's byte order and IFD offset (the
/// decoder's page table).
pub fn block_readers(
    container: &GUID,
    bytes: &[u8],
    frame: u32,
    page: Option<(bool, u32)>,
) -> Option<Vec<IWICMetadataReader>> {
    let make = |f: Format, b: &[u8], at: usize, le: bool, options: u32| {
        let r = meta::read_at(f, b, at, le).ok()?;
        Some(new(
            Class::of(f)?,
            entries(r, options, &mut HashMap::new()),
            options,
        ))
    };
    if *container == GUID_ContainerFormatTiff {
        let (le, at) = page?;
        let order = if le {
            0
        } else {
            WICPersistOptionBigEndian.0 as u32
        };
        let options = order | WICPersistOptionNoCacheStream.0 as u32;
        return Some(vec![make(Format::Ifd, bytes, at as usize, le, options)?]);
    }
    if *container == GUID_ContainerFormatJpeg && frame == 0 {
        return meta::jpeg_blocks(bytes)
            .into_iter()
            .map(|(f, r)| make(f, &bytes[r], 0, true, 0))
            .collect();
    }
    None
}

enum Val {
    Plain(Value),
    Obj(IWICMetadataReader),
}

struct Entry {
    schema: Value,
    id: Value,
    value: Val,
}

impl Entry {
    /// # Safety
    /// Each pointer is NULL or a writable PROPVARIANT (its old contents are not freed, as Wine).
    /// All three are made before any is written: on a failure none is, and those made are freed.
    unsafe fn write(
        &self,
        schema: *mut PROPVARIANT,
        id: *mut PROPVARIANT,
        value: *mut PROPVARIANT,
    ) -> Result<()> {
        let make =
            |p: *mut PROPVARIANT, f: &dyn Fn() -> Result<PROPVARIANT>| (!p.is_null()).then(f);
        let parts = [
            (schema, make(schema, &|| prop(&self.schema))),
            (id, make(id, &|| prop(&self.id))),
            (
                value,
                make(value, &|| match &self.value {
                    Val::Plain(v) => prop(v),
                    Val::Obj(r) => r.cast().map(unknown),
                }),
            ),
        ];
        if parts.iter().any(|(_, x)| matches!(x, Some(Err(_)))) {
            let mut err = windows_core::Error::from(E_OUTOFMEMORY);
            for (_, x) in parts {
                match x {
                    // SAFETY: a PROPVARIANT made above and never handed out
                    Some(Ok(mut v)) => unsafe {
                        let _ = PropVariantClear(&mut v);
                    },
                    Some(Err(e)) => err = e,
                    None => {}
                }
            }
            return Err(err);
        }
        for (p, x) in parts {
            if let Some(Ok(x)) = x {
                // SAFETY: the caller's contract
                unsafe { p.write(x) };
            }
        }
        Ok(())
    }
}

/// The items of a parsed reader, nested readers made into objects: one object per nested reader,
/// shared by every item holding it (`made`, by the reader's address, which stays unique while the
/// parse's readers are alive).
fn entries(
    r: meta::Reader,
    options: u32,
    made: &mut HashMap<usize, IWICMetadataReader>,
) -> Vec<Entry> {
    r.items
        .into_iter()
        .map(|i| Entry {
            schema: i.schema,
            id: i.id,
            value: match i.value {
                Value::Reader(n) => match Class::of(n.format) {
                    Some(c) => {
                        let key = Arc::as_ptr(&n) as usize;
                        if let Some(o) = made.get(&key) {
                            Val::Obj(o.clone())
                        } else {
                            let n = Arc::try_unwrap(n).unwrap_or_else(|n| (*n).clone());
                            let o = new(c, entries(n, options, made), options);
                            made.insert(key, o.clone());
                            Val::Obj(o)
                        }
                    }
                    None => Val::Plain(Value::Empty),
                },
                v => Val::Plain(v),
            },
        })
        .collect()
}

struct State {
    items: Vec<Entry>,
    stream: Option<IStream>,
    origin: u64,
    options: u32,
}

#[implement(IWICMetadataReader, IWICPersistStream, IWICStreamProvider)]
pub struct Reader {
    class: Class,
    st: Mutex<State>,
}

// SAFETY: WIC metadata readers are free-threaded; every COM pointer held is only used under the
// lock (or immutable after load), as Wine's handler under its critical section
unsafe impl Send for Reader {}
// SAFETY: as above
unsafe impl Sync for Reader {}

/// A new reader of class `c` holding `items`, guarded.
fn new(class: Class, items: Vec<Entry>, options: u32) -> IWICMetadataReader {
    let st = Mutex::new(State {
        items,
        stream: None,
        origin: 0,
        options,
    });
    super::guard::metadata_reader(Reader { class, st }.into())
}

impl Reader {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(&self, s: &IStream, origin: u64, options: u32) -> Result<Vec<Entry>> {
        let f = self.class.meta();
        let ifd = matches!(
            f,
            Format::Ifd | Format::Exif | Format::Gps | Format::Interop
        );
        let bytes = read_stream_at(s, if ifd { 0 } else { origin })?
            .ok_or(windows_core::Error::from(E_OUTOFMEMORY))?;
        let at = if ifd {
            usize::try_from(origin)
                .unwrap_or(usize::MAX)
                .min(bytes.len())
        } else {
            0
        };
        let le = options & WICPersistOptionBigEndian.0 as u32 == 0;
        let r = meta::read_at_ex(f, &bytes, at, le).map_err(|f| {
            windows_core::Error::from(match f {
                meta::Failure {
                    error: meta::Error::TooBig,
                    ..
                } => E_OUTOFMEMORY,
                meta::Failure {
                    bad_header: true, ..
                } => WINCODEC_ERR_BADMETADATAHEADER,
                _ => E_FAIL,
            })
        })?;
        Ok(entries(
            r,
            options & WICPersistOptionMask.0 as u32,
            &mut HashMap::new(),
        ))
    }
}

/// Wine's metadatahandler_get_item: a VT_CLSID id picks the schema-th nested reader of that
/// format; otherwise the first item whose id matches (and schema, when the item has one).
///
/// # Safety
/// `schema` is NULL or a valid PROPVARIANT, `id` a valid PROPVARIANT.
unsafe fn find(
    items: &[Entry],
    schema: *const PROPVARIANT,
    id: *const PROPVARIANT,
) -> Option<&Entry> {
    // SAFETY: the caller's contract
    unsafe {
        let idv = &*(*id).Anonymous.Anonymous;
        if idv.vt == VT_CLSID && !schema.is_null() && !idv.Anonymous.puuid.is_null() {
            let mut index = PROPVARIANT::default();
            if PropVariantChangeType(&mut index, schema, PROPVAR_CHANGE_FLAGS(0), VT_UI4).is_ok() {
                let want = *idv.Anonymous.puuid;
                let mut n = index.Anonymous.Anonymous.Anonymous.ulVal;
                for e in items {
                    let Val::Obj(r) = &e.value else {
                        continue;
                    };
                    if r.GetMetadataFormat().is_ok_and(|f| f == want) {
                        if n == 0 {
                            return Some(e);
                        }
                        n -= 1;
                    }
                }
            }
        }
        items.iter().find(|e| {
            (schema.is_null() || e.schema == Value::Empty || same(schema, &e.schema))
                && same(id, &e.id)
        })
    }
}

/// PropVariantCompareEx(a, b, PVCU_DEFAULT, PVCF_USESTRCMPI) == 0.
///
/// # Safety
/// `a` is a valid PROPVARIANT.
unsafe fn same(a: *const PROPVARIANT, b: &Value) -> bool {
    let Ok(mut t) = prop(b) else {
        return false;
    };
    // SAFETY: two valid PROPVARIANTs; ours is cleared after
    unsafe {
        let eq = PropVariantCompareEx(a, &t, PVCU_DEFAULT, USESTRCMPI) == 0;
        let _ = PropVariantClear(&mut t);
        eq
    }
}

/// `v` in CoTaskMem (`s` empty: NULL).
fn cotask<T: Copy>(s: &[T]) -> Result<*mut T> {
    if s.is_empty() {
        return Ok(core::ptr::null_mut());
    }
    #[cfg(test)]
    if tests::ALLOCS_LEFT.with(|n| n.replace(n.get().saturating_sub(1))) == 0 {
        return Err(E_OUTOFMEMORY.into());
    }
    let n = core::mem::size_of_val(s);
    // SAFETY: a fresh allocation of n bytes, filled from s
    unsafe {
        let p = CoTaskMemAlloc(n) as *mut T;
        if p.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        core::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
        Ok(p)
    }
}

fn unknown(u: IUnknown) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    // SAFETY: writing the union member the type names
    unsafe {
        let d = &mut *p.Anonymous.Anonymous;
        d.vt = VT_UNKNOWN;
        d.Anonymous.punkVal = ManuallyDrop::new(Some(u));
    }
    p
}

/// `v` as Wine's PROPVARIANT (CoTaskMem for strings, blobs and vectors).
fn prop(v: &Value) -> Result<PROPVARIANT> {
    let mut p = PROPVARIANT::default();
    // SAFETY: each arm writes the union member its type names
    unsafe {
        let d = &mut *p.Anonymous.Anonymous;
        let a = &mut d.Anonymous;
        d.vt = match v {
            Value::Empty | Value::Reader(_) => VT_EMPTY,
            Value::I1(x) => {
                a.cVal = *x;
                VT_I1
            }
            Value::U1(x) => {
                a.bVal = *x;
                VT_UI1
            }
            Value::I2(x) => {
                a.iVal = *x;
                VT_I2
            }
            Value::U2(x) => {
                a.uiVal = *x;
                VT_UI2
            }
            Value::I4(x) => {
                a.lVal = *x;
                VT_I4
            }
            Value::U4(x) => {
                a.ulVal = *x;
                VT_UI4
            }
            Value::I8(x) => {
                a.hVal = *x;
                VT_I8
            }
            Value::U8(x) => {
                a.uhVal = *x;
                VT_UI8
            }
            Value::R4(x) => {
                a.fltVal = *x;
                VT_R4
            }
            Value::R8(x) => {
                a.dblVal = *x;
                VT_R8
            }
            Value::Bool(b) => {
                a.boolVal = if *b { VARIANT_TRUE } else { VARIANT_FALSE };
                VT_BOOL
            }
            Value::Filetime(t) => {
                a.filetime = FILETIME {
                    dwLowDateTime: *t as u32,
                    dwHighDateTime: (*t >> 32) as u32,
                };
                VT_FILETIME
            }
            Value::Clsid(b) => {
                a.puuid = cotask(&[GUID::from_values(
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    u16::from_le_bytes([b[4], b[5]]),
                    u16::from_le_bytes([b[6], b[7]]),
                    [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
                )])?;
                VT_CLSID
            }
            Value::Str(s) => {
                let mut b: Vec<u8> = s.chars().map(|c| c as u32 as u8).collect();
                b.push(0);
                a.pszVal = PSTR(cotask(&b)?);
                VT_LPSTR
            }
            Value::WStr(s) => {
                let mut w: Vec<u16> = s.encode_utf16().collect();
                w.push(0);
                a.pwszVal = PWSTR(cotask(&w)?);
                VT_LPWSTR
            }
            Value::Blob(b) => {
                a.blob = BLOB {
                    cbSize: b.len() as u32,
                    pBlobData: cotask(b)?,
                };
                VT_BLOB
            }
            Value::Vector(v) => {
                let n = v.len() as u32;
                let vt = match v.first() {
                    Some(Value::I1(_)) => {
                        let e: Vec<u8> = v
                            .iter()
                            .map(|x| if let Value::I1(y) = x { *y as u8 } else { 0 })
                            .collect();
                        a.cac = CAC {
                            cElems: n,
                            pElems: PSTR(cotask(&e)?),
                        };
                        VT_I1
                    }
                    Some(Value::U1(_)) => {
                        let e: Vec<u8> = v
                            .iter()
                            .map(|x| if let Value::U1(y) = x { *y } else { 0 })
                            .collect();
                        a.caub = CAUB {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_UI1
                    }
                    Some(Value::I2(_)) => {
                        let e: Vec<i16> = v
                            .iter()
                            .map(|x| if let Value::I2(y) = x { *y } else { 0 })
                            .collect();
                        a.cai = CAI {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_I2
                    }
                    Some(Value::U2(_)) => {
                        let e: Vec<u16> = v
                            .iter()
                            .map(|x| if let Value::U2(y) = x { *y } else { 0 })
                            .collect();
                        a.caui = CAUI {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_UI2
                    }
                    Some(Value::I4(_)) => {
                        let e: Vec<i32> = v
                            .iter()
                            .map(|x| if let Value::I4(y) = x { *y } else { 0 })
                            .collect();
                        a.cal = CAL {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_I4
                    }
                    Some(Value::U4(_)) => {
                        let e: Vec<u32> = v
                            .iter()
                            .map(|x| if let Value::U4(y) = x { *y } else { 0 })
                            .collect();
                        a.caul = CAUL {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_UI4
                    }
                    Some(Value::R4(_)) => {
                        let e: Vec<f32> = v
                            .iter()
                            .map(|x| if let Value::R4(y) = x { *y } else { 0.0 })
                            .collect();
                        a.caflt = CAFLT {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_R4
                    }
                    Some(Value::I8(_)) => {
                        let e: Vec<i64> = v
                            .iter()
                            .map(|x| if let Value::I8(y) = x { *y } else { 0 })
                            .collect();
                        a.cah = CAH {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_I8
                    }
                    Some(Value::U8(_)) => {
                        let e: Vec<u64> = v
                            .iter()
                            .map(|x| if let Value::U8(y) = x { *y } else { 0 })
                            .collect();
                        a.cauh = CAUH {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_UI8
                    }
                    Some(Value::R8(_)) => {
                        let e: Vec<f64> = v
                            .iter()
                            .map(|x| if let Value::R8(y) = x { *y } else { 0.0 })
                            .collect();
                        a.cadbl = CADBL {
                            cElems: n,
                            pElems: cotask(&e)?,
                        };
                        VT_R8
                    }
                    _ => return Ok(PROPVARIANT::default()),
                };
                VARENUM(VT_VECTOR.0 | vt.0)
            }
        };
    }
    Ok(p)
}

impl IWICMetadataReader_Impl for Reader_Impl {
    fn GetMetadataFormat(&self) -> Result<GUID> {
        Ok(self.class.format())
    }

    fn GetMetadataHandlerInfo(&self) -> Result<IWICMetadataHandlerInfo> {
        // SAFETY: plain COM calls on Wine's factory
        unsafe {
            super::wine()?
                .CreateComponentInfo(&self.class.clsid())?
                .cast()
        }
    }

    fn GetCount(&self) -> Result<u32> {
        Ok(self.lock().items.len() as u32)
    }

    fn GetValueByIndex(
        &self,
        i: u32,
        schema: *mut PROPVARIANT,
        id: *mut PROPVARIANT,
        value: *mut PROPVARIANT,
    ) -> Result<()> {
        let st = self.lock();
        let e = st
            .items
            .get(i as usize)
            .ok_or(windows_core::Error::from(E_INVALIDARG))?;
        // SAFETY: the caller's PROPVARIANTs (each may be NULL)
        unsafe { e.write(schema, id, value) }
    }

    fn GetValue(
        &self,
        schema: *const PROPVARIANT,
        id: *const PROPVARIANT,
        value: *mut PROPVARIANT,
    ) -> Result<()> {
        if id.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let st = self.lock();
        // SAFETY: the caller's PROPVARIANTs
        let e = unsafe { find(&st.items, schema, id) }
            .ok_or(windows_core::Error::from(WINCODEC_ERR_PROPERTYNOTFOUND))?;
        // SAFETY: as above
        unsafe { e.write(core::ptr::null_mut(), core::ptr::null_mut(), value) }
    }

    fn GetEnumerator(&self) -> Result<IWICEnumMetadataItem> {
        Ok(enumerator(self.to_object(), 0))
    }
}

impl IPersist_Impl for Reader_Impl {
    fn GetClassID(&self) -> Result<GUID> {
        Ok(self.class.clsid())
    }
}

impl IPersistStream_Impl for Reader_Impl {
    fn IsDirty(&self) -> HRESULT {
        E_NOTIMPL
    }

    fn Load(&self, stream: Ref<IStream>) -> Result<()> {
        IWICPersistStream_Impl::LoadEx(self, stream, core::ptr::null(), 0)
    }

    fn Save(&self, _stream: Ref<IStream>, _clear: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetSizeMax(&self) -> Result<u64> {
        Err(E_NOTIMPL.into())
    }
}

impl IWICPersistStream_Impl for Reader_Impl {
    fn LoadEx(&self, stream: Ref<IStream>, _vendor: *const GUID, options: u32) -> Result<()> {
        let mut st = self.lock();
        st.origin = 0;
        let mut r = Ok(());
        if let Some(s) = stream.as_ref() {
            let mut pos = 0u64;
            // SAFETY: plain IStream call into a local
            r = unsafe { s.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)) };
            if r.is_ok() {
                st.origin = pos;
                r = self.load(s, pos, options).map(|items| st.items = items);
            }
        }
        st.stream = if options & WICPersistOptionNoCacheStream.0 as u32 == 0 {
            stream.cloned()
        } else {
            None
        };
        st.options = options & WICPersistOptionMask.0 as u32;
        r
    }

    fn SaveEx(&self, _stream: Ref<IStream>, _options: u32, _clear: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IWICStreamProvider_Impl for Reader_Impl {
    fn GetStream(&self) -> Result<IStream> {
        let st = self.lock();
        let s = st
            .stream
            .clone()
            .ok_or(windows_core::Error::from(WINCODEC_ERR_STREAMNOTAVAILABLE))?;
        // SAFETY: plain IStream call
        unsafe { s.Seek(st.origin as i64, STREAM_SEEK_SET, None)? };
        Ok(s)
    }

    fn GetPersistOptions(&self) -> Result<u32> {
        Ok(self.lock().options)
    }

    fn GetPreferredVendorGUID(&self) -> Result<GUID> {
        Ok(GUID_VendorMicrosoft)
    }

    fn RefreshStream(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IWICEnumMetadataItem)]
struct Enum {
    parent: ComObject<Reader>,
    index: Mutex<u32>,
}

fn enumerator(parent: ComObject<Reader>, index: u32) -> IWICEnumMetadataItem {
    super::guard::metadata_enum(
        Enum {
            parent,
            index: Mutex::new(index),
        }
        .into(),
    )
}

impl Enum {
    fn index(&self) -> MutexGuard<'_, u32> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl IWICEnumMetadataItem_Impl for Enum_Impl {
    fn Next(
        &self,
        celt: u32,
        schema: *mut PROPVARIANT,
        id: *mut PROPVARIANT,
        value: *mut PROPVARIANT,
        fetched: *mut u32,
    ) -> Result<()> {
        let st = self.parent.lock();
        let mut i = self.index();
        let n = st.items.len() as u32;
        let k = n.min(i.saturating_add(celt)).saturating_sub(*i);
        if !fetched.is_null() {
            // SAFETY: the caller's counter
            unsafe { *fetched = k };
        }
        if k == 0 {
            return Err(windows_core::Error::from_hresult(S_FALSE));
        }
        if id.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let at = |p: *mut PROPVARIANT, j: usize| {
            // SAFETY: the caller's arrays of celt >= k elements (NULL stays NULL)
            if p.is_null() { p } else { unsafe { p.add(j) } }
        };
        for j in 0..k as usize {
            // SAFETY: as above
            let r =
                unsafe { st.items[*i as usize + j].write(at(schema, j), at(id, j), at(value, j)) };
            if let Err(e) = r {
                for w in 0..j {
                    for p in [at(schema, w), at(id, w), at(value, w)] {
                        if !p.is_null() {
                            // SAFETY: an element this call wrote above
                            let _ = unsafe { PropVariantClear(p) };
                        }
                    }
                }
                if !fetched.is_null() {
                    // SAFETY: the caller's counter
                    unsafe { *fetched = 0 };
                }
                return Err(e);
            }
        }
        *i += k;
        Ok(())
    }

    fn Skip(&self, celt: u32) -> Result<()> {
        let mut i = self.index();
        *i = i.saturating_add(celt);
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        *self.index() = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IWICEnumMetadataItem> {
        let i = *self.index();
        Ok(enumerator(self.parent.clone(), i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    thread_local! {
        /// CoTaskMem allocations `cotask` makes before it fails.
        pub(super) static ALLOCS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    fn entry(id: &str) -> Entry {
        Entry {
            schema: Value::WStr("ns".into()),
            id: Value::WStr(id.into()),
            value: Val::Plain(Value::WStr("v".into())),
        }
    }

    fn marked() -> PROPVARIANT {
        let mut p = PROPVARIANT::default();
        // SAFETY: the tag of a local
        unsafe { (*p.Anonymous.Anonymous).vt = VT_I4 };
        p
    }

    fn vt(p: &PROPVARIANT) -> VARENUM {
        // SAFETY: the tag of a local
        unsafe { p.Anonymous.Anonymous.vt }
    }

    /// A value that cannot be made leaves all three outputs unwritten.
    #[test]
    fn write_is_all_or_nothing() {
        let e = entry("a");
        let mut p: [PROPVARIANT; 3] = core::array::from_fn(|_| marked());
        let [s, i, v] = &mut p;
        ALLOCS_LEFT.set(2);
        // SAFETY: three locals
        let r = unsafe { e.write(s, i, v) };
        ALLOCS_LEFT.set(usize::MAX);
        assert_eq!(r.map_err(|e| e.code()), Err(E_OUTOFMEMORY));
        assert!(p.iter().all(|x| vt(x) == VT_I4));
        let [s, i, v] = &mut p;
        // SAFETY: as above
        unsafe { e.write(s, i, v).unwrap() };
        for x in &mut p {
            assert_eq!(vt(x), VT_LPWSTR);
            // SAFETY: written above
            unsafe { PropVariantClear(x).unwrap() };
        }
    }

    /// Next fails whole: the items it wrote before the failing one are cleared, nothing
    /// is counted as fetched and the enumerator does not advance.
    #[test]
    fn next_fails_whole() {
        let parent = ComObject::new(Reader {
            class: Class::Xmp,
            st: Mutex::new(State {
                items: vec![entry("a"), entry("b"), entry("c")],
                stream: None,
                origin: 0,
                options: 0,
            }),
        });
        let en = enumerator(parent, 0);
        let mut s: [PROPVARIANT; 3] = core::array::from_fn(|_| marked());
        let mut i: [PROPVARIANT; 3] = core::array::from_fn(|_| marked());
        let mut v: [PROPVARIANT; 3] = core::array::from_fn(|_| marked());
        let mut got = 7;
        ALLOCS_LEFT.set(8);
        // SAFETY: arrays of 3
        let hr = unsafe { en.Next(3, s.as_mut_ptr(), i.as_mut_ptr(), v.as_mut_ptr(), &mut got) };
        ALLOCS_LEFT.set(usize::MAX);
        assert_eq!(hr.map_err(|e| e.code()), Err(E_OUTOFMEMORY));
        assert_eq!(got, 0);
        for a in [&s, &i, &v] {
            assert_eq!(a.each_ref().map(vt), [VT_EMPTY, VT_EMPTY, VT_I4]);
        }
        // SAFETY: one element each
        let hr = unsafe { en.Next(1, s.as_mut_ptr(), i.as_mut_ptr(), v.as_mut_ptr(), &mut got) };
        assert!(hr.is_ok() && got == 1);
        // SAFETY: the id Next wrote
        let id = unsafe { i[0].Anonymous.Anonymous.Anonymous.pwszVal.to_string() };
        assert_eq!(id.unwrap(), "a");
        for p in [&mut s[0], &mut i[0], &mut v[0]] {
            // SAFETY: written above
            unsafe { PropVariantClear(p).unwrap() };
        }
    }
}
