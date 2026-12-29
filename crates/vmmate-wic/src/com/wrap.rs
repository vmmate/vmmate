//! A thin delegating IWICBitmapDecoder around a decoder of Wine's that our CreateDecoder hands
//! back (BMP for another vendor, ICO with VMMATE_WIC2 off, DDS) and that Wine's BMP, ICO and DDS
//! classes hand out through our DllGetClassObject (factory.rs WrapClass): its QueryCapability and
//! Initialize run the same header guard as every factory route, so a file whose frame size would
//! wrap Wine's UINT never reaches that decoder (com/mod.rs guard_stream, src/oflow.rs). Every
//! other method is forwarded unchanged. The wrapper answers exactly the interfaces Wine's decoders
//! answer (IUnknown, IWICBitmapDecoder and, for DDS, IWICDdsDecoder as a second face of the
//! wrapper), so every QueryInterface of the object, from either face, returns the wrapper: one COM
//! identity, and no way back to the unguarded inner decoder.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE};
use windows::Win32::Graphics::Imaging::{IWICBitmapDecoder, IWICDdsDecoder};
use windows_core::{GUID, HRESULT, IUnknown, Interface};

#[repr(C)]
struct Wrap {
    vtbl: *const Vtbl,
    /// the IWICDdsDecoder face (used only when dds is not null)
    dds_vtbl: *const DdsVtbl,
    refs: AtomicU32,
    /// the wrapped decoder, owned (one reference, released when refs reaches zero)
    inner: *mut c_void,
    /// the wrapped decoder's IWICDdsDecoder, owned; null when it has none (BMP, ICO)
    dds: *mut c_void,
}

/// The wrapped decoder's slot `i`.
///
/// # Safety
/// `w` is a live Wrap.
unsafe fn slot(w: *mut Wrap, i: usize) -> (*mut c_void, usize) {
    // SAFETY: inner is a live IWICBitmapDecoder (14 slots, wincodec.idl) we hold a reference on
    unsafe {
        let inner = (*w).inner;
        (inner, (**(inner as *const *const [usize; 14]))[i])
    }
}

unsafe extern "system" fn query(w: *mut Wrap, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked pointers; w is ours (COM's contract)
    unsafe {
        let face: *mut c_void = if *iid == IUnknown::IID || *iid == IWICBitmapDecoder::IID {
            w.cast()
        } else if *iid == IWICDdsDecoder::IID && !(*w).dds.is_null() {
            (&raw mut (*w).dds_vtbl).cast()
        } else {
            *out = core::ptr::null_mut();
            return E_NOINTERFACE;
        };
        (*w).refs.fetch_add(1, Ordering::Relaxed);
        *out = face;
        HRESULT(0)
    }
}

unsafe extern "system" fn add_ref(w: *mut Wrap) -> u32 {
    // SAFETY: `w` is ours
    unsafe { (*w).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(w: *mut Wrap) -> u32 {
    // SAFETY: `w` is ours; the last reference frees it and releases the inner decoder once
    unsafe {
        let n = (*w).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            core::sync::atomic::fence(Ordering::Acquire);
            let b = Box::from_raw(w);
            if !b.dds.is_null() {
                drop(IUnknown::from_raw(b.dds));
            }
            drop(IUnknown::from_raw(b.inner));
        }
        n
    }
}

/// The guard on a caller's stream (None for a null one: the inner decoder answers that).
fn guarded(stream: usize) -> Option<HRESULT> {
    let s = stream as *mut c_void;
    // SAFETY: the caller's stream, borrowed for the call
    let s = unsafe { windows::Win32::System::Com::IStream::from_raw_borrowed(&s) }?;
    super::guard_stream(s)
}

unsafe extern "system" fn query_capability(w: *mut Wrap, stream: usize, cap: usize) -> HRESULT {
    // Wine's ICO QueryCapability initializes the decoder itself (icoformat.c:498)
    if let Some(hr) = guarded(stream) {
        return hr;
    }
    // SAFETY: the inner slot 3 with the caller's arguments
    unsafe {
        let (inner, f) = slot(w, 3);
        let f: unsafe extern "system" fn(*mut c_void, usize, usize) -> HRESULT =
            core::mem::transmute(f);
        f(inner, stream, cap)
    }
}

unsafe extern "system" fn initialize(w: *mut Wrap, stream: usize, opt: usize) -> HRESULT {
    if let Some(hr) = guarded(stream) {
        return hr;
    }
    // SAFETY: the inner slot 4 with the caller's arguments
    unsafe {
        let (inner, f) = slot(w, 4);
        let f: unsafe extern "system" fn(*mut c_void, usize, usize) -> HRESULT =
            core::mem::transmute(f);
        f(inner, stream, opt)
    }
}

unsafe extern "system" fn info(w: *mut Wrap, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: the inner slot 6 (GetDecoderInfo); the info it hands out goes through com/info.rs
    unsafe {
        let (inner, f) = slot(w, 6);
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(f);
        let hr = f(inner, out);
        if hr.is_ok() && !out.is_null() {
            *out = super::info::wrap_info(*out);
        }
        hr
    }
}

macro_rules! forward {
    ($( $name:ident = $slot:literal ($($a:ident),*); )*) => {
        $(
            unsafe extern "system" fn $name(w: *mut Wrap, $($a: usize),*) -> HRESULT {
                // SAFETY: the inner decoder's slot with the caller's arguments (wincodec.idl)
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
    container = 5 (a);
    copy_palette = 7 (a);
    query_reader = 8 (a);
    preview = 9 (a);
    color_contexts = 10 (a, b, c);
    thumbnail = 11 (a);
    frame_count = 12 (a);
    frame = 13 (a, b);
}

/// The wrapper behind its IWICDdsDecoder face.
///
/// # Safety
/// p is the IWICDdsDecoder face (its dds_vtbl field) of a live Wrap.
unsafe fn of_dds(p: *mut c_void) -> *mut Wrap {
    // SAFETY: the face is a field of the Wrap
    unsafe { p.byte_sub(core::mem::offset_of!(Wrap, dds_vtbl)).cast() }
}

/// The wrapped decoder's IWICDdsDecoder slot i.
///
/// # Safety
/// p is the IWICDdsDecoder face of a live Wrap whose dds is not null.
unsafe fn dds_slot(p: *mut c_void, i: usize) -> (*mut c_void, usize) {
    // SAFETY: dds is a live IWICDdsDecoder (5 slots, wincodec.idl) we hold a reference on
    unsafe {
        let dds = (*of_dds(p)).dds;
        (dds, (**(dds as *const *const [usize; 5]))[i])
    }
}

unsafe extern "system" fn dds_query(
    p: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: COM's contract: p is our face
    unsafe { query(of_dds(p), iid, out) }
}

unsafe extern "system" fn dds_add_ref(p: *mut c_void) -> u32 {
    // SAFETY: as above
    unsafe { add_ref(of_dds(p)) }
}

unsafe extern "system" fn dds_release(p: *mut c_void) -> u32 {
    // SAFETY: as above
    unsafe { release(of_dds(p)) }
}

unsafe extern "system" fn dds_parameters(p: *mut c_void, a: usize) -> HRESULT {
    // SAFETY: the inner IWICDdsDecoder's GetParameters with the caller's argument
    unsafe {
        let (dds, f) = dds_slot(p, 3);
        let f: unsafe extern "system" fn(*mut c_void, usize) -> HRESULT = core::mem::transmute(f);
        f(dds, a)
    }
}

unsafe extern "system" fn dds_frame(
    p: *mut c_void,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
) -> HRESULT {
    // SAFETY: the inner IWICDdsDecoder's GetFrame with the caller's arguments
    unsafe {
        let (dds, f) = dds_slot(p, 4);
        let f: unsafe extern "system" fn(*mut c_void, usize, usize, usize, usize) -> HRESULT =
            core::mem::transmute(f);
        f(dds, a, b, c, d)
    }
}

#[expect(
    dead_code,
    reason = "read by COM callers through the object's first word, never by name"
)]
struct Vtbl([*const c_void; 14]);

#[expect(
    dead_code,
    reason = "read by COM callers through the face's first word, never by name"
)]
struct DdsVtbl([*const c_void; 5]);

// SAFETY: a table of function pointers, immutable
unsafe impl Sync for DdsVtbl {}

static DDS_VTBL: DdsVtbl = DdsVtbl([
    dds_query as *const c_void,
    dds_add_ref as *const c_void,
    dds_release as *const c_void,
    dds_parameters as *const c_void,
    dds_frame as *const c_void,
]);

// SAFETY: a table of function pointers, immutable
unsafe impl Sync for Vtbl {}

static VTBL: Vtbl = Vtbl([
    query as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    query_capability as *const c_void,
    initialize as *const c_void,
    container as *const c_void,
    info as *const c_void,
    copy_palette as *const c_void,
    query_reader as *const c_void,
    preview as *const c_void,
    color_contexts as *const c_void,
    thumbnail as *const c_void,
    frame_count as *const c_void,
    frame as *const c_void,
]);

/// `inner` wrapped (its reference moves into the wrapper).
pub fn wrap(inner: IWICBitmapDecoder) -> IWICBitmapDecoder {
    let dds = inner
        .cast::<IWICDdsDecoder>()
        .map_or(core::ptr::null_mut(), IWICDdsDecoder::into_raw);
    let w = Box::into_raw(Box::new(Wrap {
        vtbl: &VTBL,
        dds_vtbl: &DDS_VTBL,
        refs: AtomicU32::new(1),
        inner: inner.into_raw(),
        dds,
    }));
    // SAFETY: a Wrap is IWICBitmapDecoder-compatible (its vtable above) with one reference
    unsafe { IWICBitmapDecoder::from_raw(w.cast()) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::memstream::MemStream;
    use super::*;
    use crate::com::GUARD_REFUSED;
    use std::sync::Arc;
    use windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IClassFactory,
    };
    use windows_core::IUnknown_Vtbl;

    pub(crate) const BIGICO: &[u8] = include_bytes!("../../tests/overflow/bigico.ico");
    pub(crate) const BIG3DDS: &[u8] = include_bytes!("../../tests/overflow/big3.dds");

    /// ICO crashers whose bad entry or directory slot lies anywhere in the file.
    /// The icowrap1 three (a 1bpp entry 0xFFFFFFF0 wide) page-fault in Wine's GetFrame on plain Wine
    /// 9 x86_64 and on ref1 arm64 and x64; the bigico two carry the rule's class (Wine answers them
    /// 80070057) at an offset or directory index a 64 KiB header read never sees.
    pub(crate) const ICO_CRASHERS: [(&str, &[u8]); 5] = [
        (
            "icowrap1.ico",
            include_bytes!("../../tests/overflow/icowrap1.ico"),
        ),
        (
            "icowrap1-moved.ico",
            include_bytes!("../../tests/overflow/icowrap1-moved.ico"),
        ),
        (
            "icowrap1-idx4096.ico",
            include_bytes!("../../tests/overflow/icowrap1-idx4096.ico"),
        ),
        (
            "bigico-moved.ico",
            include_bytes!("../../tests/overflow/bigico-moved.ico"),
        ),
        (
            "bigico-idx4096.ico",
            include_bytes!("../../tests/overflow/bigico-idx4096.ico"),
        ),
    ];

    /// A normal 2x2 32bpp ICO (one DIB entry; the stored height counts the AND mask).
    pub(crate) fn normal_ico() -> Vec<u8> {
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&4i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        dib.extend_from_slice(&[0x11, 0x22, 0x33, 0xff, 0x44, 0x55, 0x66, 0xff]);
        dib.extend_from_slice(&[0x77, 0x88, 0x99, 0xff, 0xaa, 0xbb, 0xcc, 0xff]);
        dib.extend_from_slice(&[0; 8]);
        let mut ico = vec![0u8, 0, 1, 0, 1, 0];
        ico.extend_from_slice(&[2, 2, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&((6 + 16) as u32).to_le_bytes());
        ico.extend_from_slice(&dib);
        ico
    }

    /// A normal 4x4 DXT1 DDS (one block).
    pub(crate) fn normal_dds() -> Vec<u8> {
        let mut d = b"DDS ".to_vec();
        for v in [124u32, 0x1007, 4, 4, 0, 0, 0] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&[0; 44]);
        for v in [32u32, 4] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(b"DXT1");
        d.extend_from_slice(&[0; 20]);
        for v in [0x1000u32, 0, 0, 0, 0] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&[0x00, 0xf8, 0x1f, 0x00, 0xe4, 0xe4, 0xe4, 0xe4]);
        d
    }

    fn wine(clsid: &GUID) -> IWICBitmapDecoder {
        // SAFETY: plain COM calls; Wine's own builtin class from the prefix's registry
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER).unwrap()
        }
    }

    pub(crate) fn decode(d: &IWICBitmapDecoder, bytes: &[u8]) -> (u32, u32, u32, Vec<u8>) {
        let s = MemStream::stream(Arc::new(bytes.to_vec()));
        // SAFETY: plain COM calls into locals
        unsafe {
            d.Initialize(&s, WICDecodeMetadataCacheOnDemand).unwrap();
            let n = d.GetFrameCount().unwrap();
            let f = d.GetFrame(0).unwrap();
            let (mut w, mut h) = (0, 0);
            f.GetSize(&mut w, &mut h).unwrap();
            let mut px = vec![0u8; (w * h * 4) as usize];
            f.CopyPixels(core::ptr::null(), w * 4, &mut px).unwrap();
            (n, w, h, px)
        }
    }

    fn count(raw: *mut c_void) -> u32 {
        // SAFETY: a live COM object; AddRef then Release leaves its count unchanged
        unsafe {
            let vt = *(raw as *const *const IUnknown_Vtbl);
            ((*vt).AddRef)(raw);
            ((*vt).Release)(raw)
        }
    }

    #[test]
    fn wrapped_wine_decoder_refuses_the_crashers_on_every_stream_call() {
        for (clsid, bytes) in [
            (CLSID_WICIcoDecoder, BIGICO),
            (CLSID_WICDdsDecoder, BIG3DDS),
        ] {
            let d = wrap(wine(&clsid));
            let s = MemStream::stream(Arc::new(bytes.to_vec()));
            // SAFETY: plain COM calls on local objects
            unsafe {
                for _ in 0..2 {
                    let e = d
                        .Initialize(&s, WICDecodeMetadataCacheOnDemand)
                        .unwrap_err();
                    assert_eq!(e.code(), GUARD_REFUSED);
                    let e = d.QueryCapability(&s).unwrap_err();
                    assert_eq!(e.code(), GUARD_REFUSED);
                }
                assert!(
                    d.GetFrame(0).is_err(),
                    "the inner decoder was never initialized"
                );
            }
        }
    }

    #[test]
    fn wrapped_wine_decoder_decodes_a_normal_ico_and_dds_as_before() {
        for (clsid, bytes) in [
            (CLSID_WICIcoDecoder, normal_ico()),
            (CLSID_WICDdsDecoder, normal_dds()),
        ] {
            let plain = decode(&wine(&clsid), &bytes);
            let wrapped = decode(&wrap(wine(&clsid)), &bytes);
            assert_eq!(plain, wrapped);
            assert_eq!(plain.0, 1);
            assert!(plain.3.iter().any(|&b| b != 0), "the frame has pixels");
        }
    }

    #[test]
    fn wrapper_forwards_other_interfaces_and_releases_the_inner_once() {
        let inner = wine(&CLSID_WICDdsDecoder);
        let keep = inner.clone();
        let base = count(keep.as_raw());
        let d = wrap(inner);
        assert_eq!(d.cast::<IUnknown>().unwrap().as_raw(), d.as_raw());
        let dds: IWICDdsDecoder = d.cast().unwrap();
        let s = MemStream::stream(Arc::new(normal_dds()));
        // SAFETY: plain COM calls on local objects
        unsafe {
            d.Initialize(&s, WICDecodeMetadataCacheOnDemand).unwrap();
            let (mut w, mut h) = (0, 0);
            dds.GetFrame(0, 0, 0)
                .unwrap()
                .GetSize(&mut w, &mut h)
                .unwrap();
            assert_eq!((w, h), (4, 4));
        }
        drop(dds);
        let raw = d.into_raw();
        assert_eq!(count(raw), 1, "one reference on the wrapper");
        // SAFETY: our one reference
        drop(unsafe { IWICBitmapDecoder::from_raw(raw) });
        assert_eq!(
            count(keep.as_raw()),
            base - 1,
            "the wrapper released its inner reference once"
        );
    }

    pub(crate) const BIGBMP: &[u8] = include_bytes!("../../tests/overflow/big.bmp");

    /// A normal 2x2 32bpp BMP.
    pub(crate) fn normal_bmp() -> Vec<u8> {
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&(54u32 + 16).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        for v in [40u32, 2, 2] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        b.extend_from_slice(&[
            0x10, 0x20, 0x30, 0xff, 0x40, 0x50, 0x60, 0xff, 0x70, 0x80, 0x90, 0xff, 0xa0, 0xb0,
            0xc0, 0xff,
        ]);
        b
    }

    /// The class factory CoCreateInstance reaches for cls at a level: ours from DllGetClassObject,
    /// or Wine's own when ours declines.
    fn class(guard_only: bool, cls: &GUID) -> IClassFactory {
        let mut cf: *mut c_void = core::ptr::null_mut();
        // SAFETY: our DllGetClassObject with local pointers
        match unsafe {
            crate::imp::get_class_object_at(cls, &IClassFactory::IID, &mut cf, guard_only)
        } {
            Some(hr) => {
                hr.unwrap();
                // SAFETY: one owned reference on success
                unsafe { IClassFactory::from_raw(cf) }
            }
            None => crate::com::wine_class(cls).unwrap(),
        }
    }

    fn make<T: Interface>(cf: &IClassFactory) -> windows_core::Result<T> {
        // SAFETY: plain COM call
        unsafe { cf.CreateInstance::<Option<&IUnknown>, T>(None) }
    }

    fn vtable<T: Interface>(o: &T) -> usize {
        // SAFETY: a live COM object's first word
        unsafe { *(o.as_raw() as *const usize) }
    }

    const CLASSES: [GUID; 3] = [
        CLSID_WICBmpDecoder,
        CLSID_WICIcoDecoder,
        CLSID_WICDdsDecoder,
    ];

    #[test]
    fn the_ico_class_refuses_a_crashing_entry_wherever_it_lies_at_both_levels() {
        let od = WICDecodeMetadataCacheOnDemand;
        for guard_only in [false, true] {
            for (name, bytes) in ICO_CRASHERS {
                let d: IWICBitmapDecoder = make(&class(guard_only, &CLSID_WICIcoDecoder)).unwrap();
                let s = MemStream::stream(Arc::new(bytes.to_vec()));
                // SAFETY: plain COM calls on local objects
                unsafe {
                    let e = d.QueryCapability(&s).unwrap_err();
                    assert_eq!(
                        e.code(),
                        GUARD_REFUSED,
                        "{guard_only} {name}: QueryCapability"
                    );
                    let e = d.Initialize(&s, od).unwrap_err();
                    assert_eq!(e.code(), GUARD_REFUSED, "{guard_only} {name}: Initialize");
                }
            }
        }
    }

    #[test]
    fn every_guarded_class_refuses_the_crashers_through_co_create_instance_at_both_levels() {
        let od = WICDecodeMetadataCacheOnDemand;
        for guard_only in [false, true] {
            for (cls, bytes) in CLASSES.iter().zip([BIGBMP, BIGICO, BIG3DDS]) {
                let d: IWICBitmapDecoder = make(&class(guard_only, cls)).unwrap();
                let s = MemStream::stream(Arc::new(bytes.to_vec()));
                // SAFETY: plain COM calls on local objects
                unsafe {
                    for _ in 0..2 {
                        let e = d.Initialize(&s, od).unwrap_err();
                        assert_eq!(e.code(), GUARD_REFUSED, "{guard_only} {cls:?}");
                    }
                    // the DDS face leads back to the guarded decoder, never Wine's
                    if let Ok(dds) = d.cast::<IWICDdsDecoder>() {
                        let back: IWICBitmapDecoder = dds.cast().unwrap();
                        let e = back.Initialize(&s, od).unwrap_err();
                        assert_eq!(
                            e.code(),
                            GUARD_REFUSED,
                            "{guard_only} {cls:?} via IWICDdsDecoder"
                        );
                    }
                }
            }
        }
    }

    /// The wrapped class factory answers exactly the interfaces Wine's class
    /// factory answers (clsfactory.c: IUnknown and IClassFactory; no IAgileObject, no IMarshal),
    /// with a null out-pointer too, at both levels.
    #[test]
    fn the_wrapped_class_factory_answers_exactly_wine_s_interfaces() {
        const PROBES: [GUID; 7] = [
            IUnknown::IID,
            IClassFactory::IID,
            GUID::from_u128(0x0000_0003_0000_0000_c000_0000_0000_0046),
            GUID::from_u128(0x94ea_2b94_e9cc_49e0_c0ff_ee64_ca8f_5b90),
            GUID::from_u128(0xb196_b28f_bab4_101a_b69c_00aa_0034_1d07),
            IWICBitmapDecoder::IID,
            GUID::from_u128(0x0000_0018_0000_0000_c000_0000_0000_0046),
        ];
        for guard_only in [false, true] {
            for cls in &CLASSES {
                if !guard_only && *cls == CLSID_WICBmpDecoder {
                    continue; // the whole module's own BMP class, not Wine's behind the guard
                }
                let cf = class(guard_only, cls);
                let wine_cf = crate::com::wine_class(cls).unwrap();
                assert_ne!(
                    vtable(&cf),
                    vtable(&wine_cf),
                    "{guard_only} {cls:?}: wrapped"
                );
                for iid in PROBES {
                    let (mut a, mut b) = (core::ptr::null_mut(), core::ptr::null_mut());
                    // SAFETY: QueryInterface into locals
                    let (ha, hb) = unsafe { (wine_cf.query(&iid, &mut a), cf.query(&iid, &mut b)) };
                    assert_eq!(ha, hb, "{guard_only} {cls:?} {iid:?}");
                    if hb.is_ok() {
                        // SAFETY: one owned reference each
                        drop(unsafe { (IUnknown::from_raw(a), IUnknown::from_raw(b)) });
                    }
                }
                // SAFETY: QueryInterface with a null out-pointer through each object's own slot
                let (ha, hb) = unsafe {
                    (
                        (Interface::vtable(&wine_cf).base__.QueryInterface)(
                            wine_cf.as_raw(),
                            &IClassFactory::IID,
                            core::ptr::null_mut(),
                        ),
                        (Interface::vtable(&cf).base__.QueryInterface)(
                            cf.as_raw(),
                            &IClassFactory::IID,
                            core::ptr::null_mut(),
                        ),
                    )
                };
                assert_eq!(ha, hb, "{guard_only} {cls:?}: null out-pointer");
            }
        }
    }

    /// At the guard-only level each class's object is Wine's decoder behind the wrapper: it decodes
    /// as Wine's does, describes Wine's class, hands out Wine's own frames, answers exactly Wine's
    /// interfaces with one COM identity, and its class factory answers aggregation and unknown
    /// interfaces as Wine's does.
    #[test]
    fn guard_only_classes_are_wine_s_decoders_behind_one_identity() {
        const PROBES: [GUID; 7] = [
            IUnknown::IID,
            IWICBitmapDecoder::IID,
            IWICDdsDecoder::IID,
            IWICBitmapSource::IID,
            IWICBitmapFrameDecode::IID,
            GUID::from_u128(0x0000_0003_0000_0000_c000_0000_0000_0046),
            GUID::from_u128(0x94ea_2b94_e9cc_49e0_c0ff_ee64_ca8f_5b90),
        ];
        for (cls, bytes) in CLASSES
            .iter()
            .zip([normal_bmp(), normal_ico(), normal_dds()])
        {
            let cf = class(true, cls);
            let wine_cf = crate::com::wine_class(cls).unwrap();
            let d: IWICBitmapDecoder = make(&cf).unwrap();
            let plain: IWICBitmapDecoder = make(&wine_cf).unwrap();
            assert_ne!(vtable(&d), vtable(&plain), "{cls:?}: wrapped");
            assert_eq!(decode(&d, &bytes), decode(&plain, &bytes), "{cls:?}");
            // SAFETY: plain COM calls on local objects (both decoders are initialized)
            unsafe {
                assert_eq!(d.GetDecoderInfo().unwrap().GetCLSID().unwrap(), *cls);
                assert_eq!(
                    vtable(&d.GetFrame(0).unwrap()),
                    vtable(&plain.GetFrame(0).unwrap()),
                    "{cls:?}: Wine's own frame"
                );
            }
            for iid in PROBES {
                let (mut a, mut b) = (core::ptr::null_mut(), core::ptr::null_mut());
                // SAFETY: QueryInterface into locals
                let (ha, hb) = unsafe { (plain.query(&iid, &mut a), d.query(&iid, &mut b)) };
                assert_eq!(ha, hb, "{cls:?} {iid:?}");
                if hb.is_ok() {
                    // SAFETY: one owned reference each
                    let (_wine, face) = unsafe { (IUnknown::from_raw(a), IUnknown::from_raw(b)) };
                    let u: IUnknown = face.cast().unwrap();
                    assert_eq!(u.as_raw(), d.as_raw(), "{cls:?} {iid:?}: one identity");
                    let back: IWICBitmapDecoder = face.cast().unwrap();
                    assert_eq!(back.as_raw(), d.as_raw(), "{cls:?} {iid:?}");
                } else {
                    assert!(b.is_null());
                }
            }
            let outer: IUnknown = MemStream::stream(Arc::new(Vec::new())).cast().unwrap();
            let aggregate = |f: &IClassFactory| {
                // SAFETY: plain COM call
                unsafe { f.CreateInstance::<_, IUnknown>(&outer) }
                    .map(|_| ())
                    .unwrap_err()
                    .code()
            };
            assert_eq!(aggregate(&cf), aggregate(&wine_cf), "{cls:?}");
            assert_eq!(aggregate(&cf), CLASS_E_NOAGGREGATION);
            let as_dds = |f: &IClassFactory| make::<IWICDdsDecoder>(f).err().map(|e| e.code());
            assert_eq!(as_dds(&cf), as_dds(&wine_cf), "{cls:?}: IWICDdsDecoder");
            // SAFETY: plain COM calls
            unsafe {
                for lock in [true, false] {
                    let code = |f: &IClassFactory| f.LockServer(lock).err().map(|e| e.code());
                    assert_eq!(code(&cf), code(&wine_cf), "{cls:?}: LockServer({lock})");
                }
            }
        }
    }
}
