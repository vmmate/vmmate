// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/info.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012 Dmitry Timoshkov
// - dlls/windowscodecs/clsfactory.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! Wine's component info objects for its BMP, ICO and DDS decoder classes, with the crash guard in
//! front of IWICBitmapDecoderInfo::CreateInstance: Wine builds that decoder through its own class
//! table (clsfactory.c create_instance), never through DllGetClassObject, so without this an app
//! reaches the unguarded decoder through CreateComponentInfo, an enumerator or GetDecoderInfo.
//!
//! Every way our module hands out one of those info objects (the factory's CreateComponentInfo and
//! CreateComponentEnumerator, every decoder's GetDecoderInfo) passes it through [`wrap_info`]: one
//! wrapper per Wine object, kept for the process as Wine keeps its info cache (info.c), so repeated
//! lookups return the same pointer as Wine's do. The wrapper answers exactly Wine's interfaces
//! (IUnknown, IWICComponentInfo, IWICBitmapCodecInfo, IWICBitmapDecoderInfo: one vtable, as Wine's)
//! and forwards every method; CreateInstance returns Wine's decoder wrapped (com/wrap.rs).

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use windows::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICBmpDecoder, CLSID_WICDdsDecoder, CLSID_WICIcoDecoder, IWICBitmapCodecInfo,
    IWICBitmapDecoder, IWICBitmapDecoderInfo, IWICComponentInfo,
};
use windows::Win32::System::Com::IEnumUnknown;
use windows_core::{GUID, HRESULT, IUnknown, Interface, Result};

/// The decoder classes whose Wine decoders sit behind the guard.
pub(crate) const GUARDED: [GUID; 3] = [
    CLSID_WICBmpDecoder,
    CLSID_WICIcoDecoder,
    CLSID_WICDdsDecoder,
];

/// IWICBitmapDecoderInfo's slots: IUnknown 0-2, IWICComponentInfo 3-10, IWICBitmapCodecInfo 11-22,
/// IWICBitmapDecoderInfo 23-25 (wincodec.idl).
const SLOTS: usize = 26;

#[repr(C)]
struct Info {
    vtbl: *const InfoVtbl,
    refs: AtomicU32,
    /// Wine's info object as IWICBitmapDecoderInfo, owned
    inner: *mut c_void,
}

/// (Wine's info object's identity, our wrapper): each wrapper holds one reference for the cache.
static CACHE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// raw (one owned reference to any interface of a component info) as the caller may hand it out:
/// the wrapper when it is Wine's info for a guarded decoder class, else raw unchanged.
///
/// # Safety
/// raw is null or a live COM object the caller owns one reference on; ownership moves to the result.
pub(crate) unsafe fn wrap_info(raw: *mut c_void) -> *mut c_void {
    if raw.is_null() {
        return raw;
    }
    // SAFETY: a live COM object (the caller's contract), borrowed
    let Some(unk) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
        return raw;
    };
    let Ok(info) = unk.cast::<IWICBitmapDecoderInfo>() else {
        return raw;
    };
    // SAFETY: plain COM call
    if !unsafe { info.GetCLSID() }.is_ok_and(|c| GUARDED.contains(&c)) {
        return raw;
    }
    let Ok(id) = unk.cast::<IUnknown>() else {
        return raw;
    };
    let key = id.as_raw() as usize;
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let w = match cache.iter().find(|(k, _)| *k == key) {
        Some(&(_, w)) => w as *mut Info,
        None => {
            let w = Box::into_raw(Box::new(Info {
                vtbl: &INFO_VTBL,
                refs: AtomicU32::new(1),
                inner: info.into_raw(),
            }));
            cache.push((key, w as usize));
            w
        }
    };
    drop(cache);
    // SAFETY: a live wrapper (the cache holds a reference); the caller's reference is replaced
    unsafe {
        (*w).refs.fetch_add(1, Ordering::Relaxed);
        drop(IUnknown::from_raw(raw));
    }
    w.cast()
}

/// Wine's component info for clsid (its factory's CreateComponentInfo), through [`wrap_info`].
pub(crate) fn decoder_info(clsid: &GUID) -> Result<IWICBitmapDecoderInfo> {
    // SAFETY: plain COM call
    let i = unsafe { super::wine()?.CreateComponentInfo(clsid)? };
    // SAFETY: one owned reference in, one out
    let raw = unsafe { wrap_info(i.into_raw()) };
    // SAFETY: as above
    unsafe { IUnknown::from_raw(raw) }.cast()
}

unsafe extern "system" fn query(w: *mut Info, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked pointers; w is ours (COM's contract)
    unsafe {
        if ![
            IUnknown::IID,
            IWICComponentInfo::IID,
            IWICBitmapCodecInfo::IID,
            IWICBitmapDecoderInfo::IID,
        ]
        .contains(&*iid)
        {
            *out = core::ptr::null_mut();
            return E_NOINTERFACE;
        }
        (*w).refs.fetch_add(1, Ordering::Relaxed);
        *out = w.cast();
    }
    HRESULT(0)
}

unsafe extern "system" fn add_ref(w: *mut Info) -> u32 {
    // SAFETY: w is ours
    unsafe { (*w).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(w: *mut Info) -> u32 {
    // SAFETY: w is ours; the cache keeps one reference, so this never frees in practice, but the
    // last reference would free it and release the inner object once
    unsafe {
        let n = (*w).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            core::sync::atomic::fence(Ordering::Acquire);
            drop(IUnknown::from_raw(Box::from_raw(w).inner));
        }
        n
    }
}

/// Wine's info slot i.
///
/// # Safety
/// w is a live Info.
unsafe fn slot(w: *mut Info, i: usize) -> (*mut c_void, usize) {
    // SAFETY: inner is a live IWICBitmapDecoderInfo (SLOTS slots) we hold a reference on
    unsafe {
        let inner = (*w).inner;
        (inner, (**(inner as *const *const [usize; SLOTS]))[i])
    }
}

macro_rules! forward {
    ($( $name:ident = $slot:literal ($($a:ident),*); )*) => {
        $(
            unsafe extern "system" fn $name(w: *mut Info, $($a: usize),*) -> HRESULT {
                // SAFETY: Wine's info slot with the caller's arguments (wincodec.idl)
                unsafe {
                    let (inner, f) = slot(w, $slot);
                    let f: unsafe extern "system" fn(*mut c_void, $($a: usize),*) -> HRESULT =
                        core::mem::transmute(f);
                    f(inner, $($a),*)
                }
            }
        )*
    };
}

forward! {
    component_type = 3 (a);
    clsid = 4 (a);
    signing_status = 5 (a);
    author = 6 (a, b, c);
    vendor = 7 (a);
    version = 8 (a, b, c);
    spec_version = 9 (a, b, c);
    friendly_name = 10 (a, b, c);
    container_format = 11 (a);
    pixel_formats = 12 (a, b, c);
    color_management_version = 13 (a, b, c);
    device_manufacturer = 14 (a, b, c);
    device_models = 15 (a, b, c);
    mime_types = 16 (a, b, c);
    file_extensions = 17 (a, b, c);
    supports_animation = 18 (a);
    supports_chromakey = 19 (a);
    supports_lossless = 20 (a);
    supports_multiframe = 21 (a);
    matches_mime_type = 22 (a, b);
    patterns = 23 (a, b, c, d);
    matches_pattern = 24 (a, b);
}

unsafe extern "system" fn create_instance(w: *mut Info, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: Wine's CreateInstance slot; a decoder it hands out moves into our wrapper
    unsafe {
        let (inner, f) = slot(w, 25);
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(f);
        let hr = f(inner, out);
        if hr.is_ok() && !out.is_null() && !(*out).is_null() {
            *out = super::wrap::wrap(IWICBitmapDecoder::from_raw(*out)).into_raw();
        }
        hr
    }
}

#[expect(
    dead_code,
    reason = "read by COM callers through the object's first word, never by name"
)]
struct InfoVtbl([*const c_void; SLOTS]);

// SAFETY: a table of function pointers, immutable
unsafe impl Sync for InfoVtbl {}

static INFO_VTBL: InfoVtbl = InfoVtbl([
    query as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    component_type as *const c_void,
    clsid as *const c_void,
    signing_status as *const c_void,
    author as *const c_void,
    vendor as *const c_void,
    version as *const c_void,
    spec_version as *const c_void,
    friendly_name as *const c_void,
    container_format as *const c_void,
    pixel_formats as *const c_void,
    color_management_version as *const c_void,
    device_manufacturer as *const c_void,
    device_models as *const c_void,
    mime_types as *const c_void,
    file_extensions as *const c_void,
    supports_animation as *const c_void,
    supports_chromakey as *const c_void,
    supports_lossless as *const c_void,
    supports_multiframe as *const c_void,
    matches_mime_type as *const c_void,
    patterns as *const c_void,
    matches_pattern as *const c_void,
    create_instance as *const c_void,
]);

/// A component enumerator of Wine's whose items pass through [`wrap_info`].
#[repr(C)]
struct Enum {
    vtbl: *const EnumVtbl,
    refs: AtomicU32,
    /// Wine's IEnumUnknown, owned
    inner: *mut c_void,
}

/// raw (one owned IEnumUnknown reference from Wine's CreateComponentEnumerator or Clone) wrapped.
///
/// # Safety
/// raw is null or a live IEnumUnknown the caller owns one reference on; ownership moves to the result.
pub(crate) unsafe fn wrap_enum(raw: *mut c_void) -> *mut c_void {
    if raw.is_null() {
        return raw;
    }
    Box::into_raw(Box::new(Enum {
        vtbl: &ENUM_VTBL,
        refs: AtomicU32::new(1),
        inner: raw,
    }))
    .cast()
}

/// Wine's enumerator slot i (IUnknown 0-2, Next 3, Skip 4, Reset 5, Clone 6).
///
/// # Safety
/// e is a live Enum.
unsafe fn enum_slot(e: *mut Enum, i: usize) -> (*mut c_void, usize) {
    // SAFETY: inner is a live IEnumUnknown (7 slots) we hold a reference on
    unsafe {
        let inner = (*e).inner;
        (inner, (**(inner as *const *const [usize; 7]))[i])
    }
}

unsafe extern "system" fn enum_query(
    e: *mut Enum,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked pointers; e is ours (COM's contract)
    unsafe {
        if *iid != IUnknown::IID && *iid != IEnumUnknown::IID {
            *out = core::ptr::null_mut();
            return E_NOINTERFACE;
        }
        (*e).refs.fetch_add(1, Ordering::Relaxed);
        *out = e.cast();
    }
    HRESULT(0)
}

unsafe extern "system" fn enum_add_ref(e: *mut Enum) -> u32 {
    // SAFETY: e is ours
    unsafe { (*e).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn enum_release(e: *mut Enum) -> u32 {
    // SAFETY: e is ours; the last reference frees it and releases Wine's enumerator once
    unsafe {
        let n = (*e).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            core::sync::atomic::fence(Ordering::Acquire);
            drop(IUnknown::from_raw(Box::from_raw(e).inner));
        }
        n
    }
}

unsafe extern "system" fn enum_next(
    e: *mut Enum,
    celt: u32,
    items: *mut *mut c_void,
    fetched: *mut u32,
) -> HRESULT {
    // SAFETY: Wine's Next with the caller's arguments and a local count; each item it wrote is one
    // owned reference that wrap_info replaces in place
    unsafe {
        let (inner, f) = enum_slot(e, 3);
        let f: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> HRESULT =
            core::mem::transmute(f);
        let mut n = 0u32;
        let hr = f(inner, celt, items, &mut n);
        if !items.is_null() {
            for i in 0..n.min(celt) as usize {
                *items.add(i) = wrap_info(*items.add(i));
            }
        }
        if !fetched.is_null() {
            *fetched = n;
        }
        hr
    }
}

unsafe extern "system" fn enum_skip(e: *mut Enum, celt: u32) -> HRESULT {
    // SAFETY: Wine's Skip with the caller's argument
    unsafe {
        let (inner, f) = enum_slot(e, 4);
        let f: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT = core::mem::transmute(f);
        f(inner, celt)
    }
}

unsafe extern "system" fn enum_reset(e: *mut Enum) -> HRESULT {
    // SAFETY: Wine's Reset
    unsafe {
        let (inner, f) = enum_slot(e, 5);
        let f: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(f);
        f(inner)
    }
}

unsafe extern "system" fn enum_clone(e: *mut Enum, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: Wine's Clone; the copy it hands out is wrapped the same way
    unsafe {
        let (inner, f) = enum_slot(e, 6);
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(f);
        let hr = f(inner, out);
        if hr.is_ok() && !out.is_null() {
            *out = wrap_enum(*out);
        }
        hr
    }
}

#[expect(
    dead_code,
    reason = "read by COM callers through the object's first word, never by name"
)]
struct EnumVtbl([*const c_void; 7]);

// SAFETY: a table of function pointers, immutable
unsafe impl Sync for EnumVtbl {}

static ENUM_VTBL: EnumVtbl = EnumVtbl([
    enum_query as *const c_void,
    enum_add_ref as *const c_void,
    enum_release as *const c_void,
    enum_next as *const c_void,
    enum_skip as *const c_void,
    enum_reset as *const c_void,
    enum_clone as *const c_void,
]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::com::GUARD_REFUSED;
    use crate::com::memstream::MemStream;
    use crate::com::wrap::tests::{
        BIG3DDS, BIGBMP, BIGICO, decode, normal_bmp, normal_dds, normal_ico,
    };
    use std::sync::Arc;
    use windows::Win32::Graphics::Imaging::*;

    fn factory() -> IWICImagingFactory {
        // SAFETY: create() returns one owned reference to an IWICImagingFactory-compatible object
        unsafe { IWICImagingFactory::from_raw(crate::com::factory::create()) }
    }

    /// Our factory's info for cls, as IWICBitmapDecoderInfo.
    fn ours(f: &IWICImagingFactory, cls: &GUID) -> IWICBitmapDecoderInfo {
        // SAFETY: plain COM call
        unsafe { f.CreateComponentInfo(cls) }
            .unwrap()
            .cast()
            .unwrap()
    }

    /// The info for cls from our factory's decoder enumerator (and from a clone of it).
    fn enumerated(f: &IWICImagingFactory, cls: &GUID, clone: bool) -> IWICBitmapDecoderInfo {
        // SAFETY: plain COM calls on local objects
        unsafe {
            let mut e = f
                .CreateComponentEnumerator(
                    WICDecoder.0 as u32,
                    WICComponentEnumerateDefault.0 as u32,
                )
                .unwrap();
            if clone {
                e = e.Clone().unwrap();
            }
            loop {
                let mut item = [None];
                let mut n = 0u32;
                let _ = e.Next(&mut item, Some(&mut n));
                assert_eq!(n, 1, "{cls:?} not enumerated");
                let i: IWICBitmapDecoderInfo = item[0].take().unwrap().cast().unwrap();
                if i.GetCLSID().unwrap() == *cls {
                    return i;
                }
            }
        }
    }

    fn refused(info: &IWICBitmapDecoderInfo, bytes: &[u8], what: &str) {
        let s = MemStream::stream(Arc::new(bytes.to_vec()));
        // SAFETY: plain COM calls on local objects
        unsafe {
            let d = info.CreateInstance().unwrap();
            let e = d
                .Initialize(&s, WICDecodeMetadataCacheOnDemand)
                .unwrap_err();
            assert_eq!(e.code(), GUARD_REFUSED, "{what}");
        }
    }

    /// Every way to Wine's BMP/ICO/DDS component info ends in a guarded decoder: CreateComponentInfo,
    /// the enumerator and its clone, a wrapped decoder's GetDecoderInfo and our own BMP decoder's.
    #[test]
    fn every_info_route_creates_a_guarded_decoder() {
        let f = factory();
        for (cls, bytes) in GUARDED.iter().zip([BIGBMP, BIGICO, BIG3DDS]) {
            refused(
                &ours(&f, cls),
                bytes,
                &format!("{cls:?} CreateComponentInfo"),
            );
            refused(
                &enumerated(&f, cls, false),
                bytes,
                &format!("{cls:?} enumerator"),
            );
            refused(
                &enumerated(&f, cls, true),
                bytes,
                &format!("{cls:?} enumerator clone"),
            );
            let plain: IWICBitmapDecoder =
                // SAFETY: plain COM call on Wine's class factory
                unsafe { crate::com::wine_class(cls).unwrap().CreateInstance(None) }.unwrap();
            let wrapped = crate::com::wrap::wrap(plain);
            // SAFETY: plain COM call
            let info = unsafe { wrapped.GetDecoderInfo() }.unwrap();
            refused(
                &info,
                bytes,
                &format!("{cls:?} wrapped decoder's GetDecoderInfo"),
            );
        }
        // SAFETY: plain COM calls (ours decodes BMP at the whole-module level)
        let d = unsafe { f.CreateDecoder(&GUID_ContainerFormatBmp, core::ptr::null()) }.unwrap();
        // SAFETY: as above
        refused(
            &unsafe { d.GetDecoderInfo() }.unwrap(),
            BIGBMP,
            "our BMP decoder's GetDecoderInfo",
        );
    }

    /// The wrapper is Wine's info object behind one identity: one pointer per Wine object (as Wine's
    /// cache gives), the same from every route and interface, Wine's interface set, Wine's answers
    /// for every forwarded method, and a decoder that decodes as Wine's. Other classes' infos are Wine's own.
    #[test]
    fn the_info_wrapper_is_wine_s_info_with_one_identity() {
        const PROBES: [GUID; 8] = [
            IUnknown::IID,
            IWICComponentInfo::IID,
            IWICBitmapCodecInfo::IID,
            IWICBitmapDecoderInfo::IID,
            IWICBitmapEncoderInfo::IID,
            IWICFormatConverterInfo::IID,
            GUID::from_u128(0x0000_0003_0000_0000_c000_0000_0000_0046),
            GUID::from_u128(0x94ea_2b94_e9cc_49e0_c0ff_ee64_ca8f_5b90),
        ];
        let f = factory();
        let w = crate::com::wine().unwrap();
        for (cls, bytes) in GUARDED
            .iter()
            .zip([normal_bmp(), normal_ico(), normal_dds()])
        {
            let i = ours(&f, cls);
            // SAFETY: plain COM calls on local objects
            let plain: IWICBitmapDecoderInfo = unsafe { w.CreateComponentInfo(cls) }
                .unwrap()
                .cast()
                .unwrap();
            assert_ne!(i.as_raw(), plain.as_raw(), "{cls:?}: wrapped");
            for again in [
                ours(&f, cls),
                enumerated(&f, cls, false),
                enumerated(&f, cls, true),
            ] {
                assert_eq!(
                    again.as_raw(),
                    i.as_raw(),
                    "{cls:?}: one wrapper per Wine object"
                );
            }
            for iid in PROBES {
                let (mut a, mut b) = (core::ptr::null_mut(), core::ptr::null_mut());
                // SAFETY: QueryInterface into locals
                let (ha, hb) = unsafe { (plain.query(&iid, &mut a), i.query(&iid, &mut b)) };
                assert_eq!(ha, hb, "{cls:?} {iid:?}");
                if hb.is_ok() {
                    // SAFETY: one owned reference each
                    let (_wine, face) = unsafe { (IUnknown::from_raw(a), IUnknown::from_raw(b)) };
                    assert_eq!(face.as_raw(), i.as_raw(), "{cls:?} {iid:?}: one identity");
                } else {
                    assert!(b.is_null());
                }
            }
            let s = MemStream::stream(Arc::new(bytes.clone()));
            // SAFETY: plain COM calls on local objects
            unsafe {
                let text = |x: &IWICBitmapDecoderInfo| {
                    let code = |r: windows_core::Result<()>| r.map_err(|e| e.code());
                    let (mut name, mut ext, mut mime) = ([0u16; 256], [0u16; 256], [0u16; 256]);
                    let mut n = [0u32; 3];
                    let (mut count, mut cb) = (0u32, 0u32);
                    let calls = [
                        code(x.GetFriendlyName(&mut name, &mut n[0])),
                        code(x.GetFileExtensions(&mut ext, &mut n[1])),
                        code(x.GetMimeTypes(&mut mime, &mut n[2])),
                        code(x.GetPatterns(0, None, Some(&mut count), &mut cb)),
                    ];
                    (
                        calls,
                        (name, ext, mime, n, count, cb),
                        x.GetCLSID().map_err(|e| e.code()),
                        x.GetContainerFormat().map_err(|e| e.code()),
                        x.GetVendorGUID().map_err(|e| e.code()),
                        x.GetComponentType().map_err(|e| e.code()),
                        x.DoesSupportMultiframe().map_err(|e| e.code()),
                        x.MatchesPattern(&s).map_err(|e| e.code()),
                    )
                };
                assert_eq!(text(&i), text(&plain), "{cls:?}: forwarded answers");
                let d = i.CreateInstance().unwrap();
                let wd = plain.CreateInstance().unwrap();
                assert_ne!(
                    *(d.as_raw() as *const usize),
                    *(wd.as_raw() as *const usize),
                    "{cls:?}: wrapped"
                );
                assert_eq!(decode(&d, &bytes), decode(&wd, &bytes), "{cls:?}");
                assert_eq!(
                    d.GetDecoderInfo().unwrap().as_raw(),
                    i.as_raw(),
                    "{cls:?}: the same info"
                );
            }
        }
        // SAFETY: plain COM calls
        unsafe {
            let png = f.CreateComponentInfo(&CLSID_WICPngDecoder).unwrap();
            let wine_png = w.CreateComponentInfo(&CLSID_WICPngDecoder).unwrap();
            assert_eq!(
                png.as_raw(),
                wine_png.as_raw(),
                "a class without the guard keeps Wine's object"
            );
        }
    }
}
