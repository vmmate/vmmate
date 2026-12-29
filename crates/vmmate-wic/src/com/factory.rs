// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Our imaging factory: one object answering IWICImagingFactory, IWICComponentFactory and
//! IWICImagingFactory2 (each extends the one before, so one vtable serves all three). Four slots
//! are ours (CreateDecoderFromFilename/Stream, CreateDecoder, CreateFormatConverter); the other 32
//! call the same slot of Wine's factory with the caller's arguments unchanged. At the guard-only
//! level (super::guard_only) the decoder slots only run the crash guard before Wine's slot
//! (CreateDecoder still wraps Wine's BMP/ICO/DDS decoder) and the converter is Wine's.
//!
//! Hand-written rather than windows-rs `#[implement]`: its shims write a method's result through
//! the out-pointer without a check, so a NULL out-pointer (Wine's tests pass them; Windows and
//! Wine answer E_INVALIDARG or E_POINTER) would crash the app. Here a call we cannot serve as is
//! (a NULL pointer, a vendor we are not, a file we do not decode) is Wine's slot's, whatever it
//! answers. Every argument is pointer-sized or a 32-bit integer, so a forwarding slot passes each as
//! `usize` (in registers on aarch64/ARM64EC; one stack word each on i386 stdcall).

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOINTERFACE};
use windows::Win32::Graphics::Imaging::D2D::IWICImagingFactory2;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    IClassFactory, IClassFactory_Impl, IStream, STREAM_SEEK_CUR, STREAM_SEEK_SET,
};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement};

use super::converter::Converter;
use super::decoder::{self, Decoder};
use super::{WINCODEC_ERR_COMPONENTNOTFOUND, from_guid, read_stream, sniff_stream};
use crate::codec::Kind;

/// Slots: IUnknown 0-2, IWICImagingFactory 3-27, IWICComponentFactory 28-34, IWICImagingFactory2 35.
const SLOTS: usize = 36;

#[repr(C)]
pub struct Factory {
    vtbl: *const Vtbl,
    refs: AtomicU32,
    /// Wine's factory as IWICComponentFactory (slots 3-34), owned; null when Wine's copy is missing
    wine: *mut c_void,
    /// ... and as IWICImagingFactory2 (slot 35), owned; null when it has none
    wine2: *mut c_void,
    /// the guard-only level (super::guard_only): the guard, then Wine's slot, on every route
    guard_only: bool,
}

// SAFETY: the object is free-threaded (WIC factories are): refs is atomic, the rest immutable
unsafe impl Send for Factory {}
// SAFETY: as above
unsafe impl Sync for Factory {}

/// A new factory (one reference), as IUnknown/IWICImagingFactory/IWICImagingFactory2 alike.
pub fn create() -> *mut c_void {
    create_as(super::guard_only())
}

/// [`create`] at the given level.
fn create_as(guard_only: bool) -> *mut c_void {
    prepare();
    let (mut wine, mut wine2) = (core::ptr::null_mut(), core::ptr::null_mut());
    if let Some(w) = super::wine_factory() {
        // SAFETY: QueryInterface into our locals; we own the references
        unsafe {
            if w.query(&IWICComponentFactory::IID, &mut wine).is_err() {
                wine = core::ptr::null_mut();
            }
            if w.query(&IWICImagingFactory2::IID, &mut wine2).is_err() {
                wine2 = core::ptr::null_mut();
            }
        }
    }
    Box::into_raw(Box::new(Factory {
        vtbl: &VTBL,
        refs: AtomicU32::new(1),
        wine,
        wine2,
        guard_only,
    }))
    .cast()
}

/// Once per process, before our first object: the hardware decoders installed (HEIF sniffs only
/// with one) and the HEIF class registered while it is on and the media library decodes HEIF, its
/// keys removed while it is off, and metadata reader keys an earlier build wrote removed (com/reg.rs).
pub fn prepare() {
    super::hw::install();
    super::reg::ensure(super::hw::heif_on(), super::hw::heif_ready);
    super::reg::ensure_readers();
}

/// Wine's slot `i` (as a function of `N` pointer-sized arguments), or None when Wine's copy is
/// missing.
fn wine_slot(f: &Factory, i: usize) -> Option<(*mut c_void, usize)> {
    // Wine's IWICImagingFactory2 derives from IWICImagingFactory, not IWICComponentFactory (its
    // wincodec.idl): its CreateImageEncoder is slot 28 of that interface, where Microsoft's SDK
    // (and this vtable) has it at 35. Reading slot 35 of Wine's would run past its vtable.
    // Callers built against Wine's header would expect it at 28 of ours (CreateMetadataReader);
    // none exist (wic3, ref1's Wine tree: no module but windowscodecs uses IWICImagingFactory2,
    // its tests only QueryInterface; Wine's own CreateImageEncoder is an E_NOTIMPL stub), so the
    // vtable keeps the SDK layout apps are compiled against.
    let (w, i) = if i == 35 { (f.wine2, 28) } else { (f.wine, i) };
    if w.is_null() {
        return None;
    }
    // SAFETY: a COM object's first word is its vtable; slot i exists for the interface we hold
    Some((w, unsafe { *(*(w as *const *const usize)).add(i) }))
}

macro_rules! forward {
    ($( $name:ident = $slot:literal ($($a:ident),*); )*) => {
        $(
            unsafe extern "system" fn $name(this: *mut Factory, $($a: usize),*) -> HRESULT {
                // SAFETY: `this` is our object (COM's contract); Wine's slot has this signature
                unsafe {
                    match wine_slot(&*this, $slot) {
                        Some((w, f)) => {
                            let f: unsafe extern "system" fn(*mut c_void, $($a: usize),*) -> HRESULT =
                                core::mem::transmute(f);
                            f(w, $($a),*)
                        }
                        None => WINCODEC_ERR_COMPONENTNOTFOUND,
                    }
                }
            }
        )*
    };
}

forward! {
    w_from_filename = 3 (a, b, c, d, e);
    w_from_stream = 4 (a, b, c, d);
    w_from_handle = 5 (a, b, c, d);
    w_component_info = 6 (a, b);
    w_decoder = 7 (a, b, c);
    w_encoder = 8 (a, b, c);
    w_palette = 9 (a);
    w_converter = 10 (a);
    w_scaler = 11 (a);
    w_clipper = 12 (a);
    w_flip_rotator = 13 (a);
    w_stream = 14 (a);
    w_color_context = 15 (a);
    w_color_transformer = 16 (a);
    w_bitmap = 17 (a, b, c, d, e);
    w_bitmap_from_source = 18 (a, b, c);
    w_bitmap_from_source_rect = 19 (a, b, c, d, e, f);
    w_bitmap_from_memory = 20 (a, b, c, d, e, f, g);
    w_bitmap_from_hbitmap = 21 (a, b, c, d);
    w_bitmap_from_hicon = 22 (a, b);
    w_component_enumerator = 23 (a, b, c);
    w_fast_encoder_from_decoder = 24 (a, b);
    w_fast_encoder_from_frame = 25 (a, b);
    w_query_writer = 26 (a, b, c);
    w_query_writer_from_reader = 27 (a, b, c);
    w_metadata_reader = 28 (a, b, c, d, e);
    w_metadata_reader_from_container = 29 (a, b, c, d, e);
    w_metadata_writer = 30 (a, b, c, d);
    w_metadata_writer_from_reader = 31 (a, b, c);
    w_query_reader_from_block_reader = 32 (a, b);
    w_query_writer_from_block_writer = 33 (a, b);
    w_encoder_property_bag = 34 (a, b, c);
    w_image_encoder = 35 (a, b);
}

unsafe extern "system" fn query(
    this: *mut Factory,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked pointers; `this` is our object
    unsafe {
        let i = *iid;
        let known =
            i == IUnknown::IID || i == IWICImagingFactory::IID || i == IWICComponentFactory::IID;
        if known || (i == IWICImagingFactory2::IID && !(*this).wine2.is_null()) {
            (*this).refs.fetch_add(1, Ordering::Relaxed);
            *out = this.cast();
            return HRESULT(0);
        }
        *out = core::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut Factory) -> u32 {
    // SAFETY: our object
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut Factory) -> u32 {
    // SAFETY: our object; the last reference frees it and releases Wine's
    unsafe {
        let n = (*this).refs.fetch_sub(1, Ordering::Release) - 1;
        if n == 0 {
            core::sync::atomic::fence(Ordering::Acquire);
            let f = Box::from_raw(this);
            for w in [f.wine, f.wine2] {
                if !w.is_null() {
                    drop(IUnknown::from_raw(w));
                }
            }
        }
        n
    }
}

/// The preferred vendor allows our decoders (none, or Microsoft's: the vendor of Wine's and ours).
/// The class of the App1 (Exif) or XMP block at the start of `s`, with the position the caller
/// left `s` at; `s` is then at 0 for LoadEx. None (anything else, or a failing stream): `s` is
/// put back where the caller left it, for Wine's slot.
fn container_class(s: &IStream) -> Option<(super::metadata::Class, u64)> {
    let mut pos = 0u64;
    // SAFETY: plain IStream call into a local
    unsafe { s.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)) }.ok()?;
    let mut head = [0u8; 29];
    let mut got = 0u32;
    // SAFETY: plain IStream calls into a local buffer
    let read = unsafe {
        s.Seek(0, STREAM_SEEK_SET, None).is_ok()
            && s.Read(head.as_mut_ptr().cast(), head.len() as u32, Some(&mut got))
                .is_ok()
    };
    let head = &head[..(got as usize).min(head.len())];
    let class = if !read {
        None
    } else if head.starts_with(b"Exif\0\0") {
        Some(super::metadata::Class::App1)
    } else if head == b"http://ns.adobe.com/xap/1.0/\0" {
        Some(super::metadata::Class::Xmp)
    } else {
        None
    };
    let back = if class.is_some() { 0 } else { pos };
    // SAFETY: plain IStream call
    unsafe { s.Seek(back as i64, STREAM_SEEK_SET, None) }.ok()?;
    class.map(|c| (c, pos))
}

fn vendor_ok(v: *const GUID) -> bool {
    // SAFETY: the caller's optional GUID
    v.is_null()
        || unsafe { *v } == GUID_VendorMicrosoft
        || unsafe { *v } == GUID_VendorMicrosoftBuiltIn
}

/// After one of Wine's CreateDecoderFrom* slots: hr unchanged, and on success Wine's BMP, ICO or DDS
/// decoder in *o wrapped (com/wrap.rs), so its GetDecoderInfo is the info wrapper and a later
/// Initialize or QueryCapability is screened. Wine's slot runs on Wine's own
/// factory object, so the decoder is always Wine's own, never ours. Any other format is handed back
/// unchanged.
///
/// # Safety
/// o is the caller's out-pointer Wine's slot wrote to (checked for null here).
unsafe fn wrap_wine_decoder(hr: HRESULT, o: *mut *mut c_void) -> HRESULT {
    // SAFETY: the caller's contract; on success Wine wrote one owned decoder reference to *o
    unsafe {
        if hr.is_err() || o.is_null() || (*o).is_null() {
            return hr;
        }
        let d = IWICBitmapDecoder::from_raw(*o);
        let guarded = d.GetContainerFormat().is_ok_and(|c| {
            [
                GUID_ContainerFormatBmp,
                GUID_ContainerFormatIco,
                GUID_ContainerFormatDds,
            ]
            .contains(&c)
        });
        *o = if guarded { super::wrap::wrap(d) } else { d }.into_raw();
    }
    hr
}

fn give(d: IWICBitmapDecoder, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: the caller's checked out-pointer takes our reference
    unsafe { *out = d.into_raw() };
    HRESULT(0)
}

unsafe extern "system" fn from_filename(
    this: *mut Factory,
    name: usize,
    vendor: usize,
    access: usize,
    opt: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    if name == 0 || o.is_null() {
        // SAFETY: Wine's slot with the caller's arguments (it answers the invalid argument)
        return unsafe { w_from_filename(this, name, vendor, access, opt, out) };
    }
    // exactly what Wine's CreateDecoderFromFilename does (imgfactory.c): open the file as an
    // IWICStream with the caller's access, then CreateDecoderFromStream. Through our from_stream the
    // crash guard reads the header from the very stream the decoder will read, so no separate open
    // of the path (which can fail where Wine's succeeds and let the file through) decides whether
    // the guard runs. A file the stream cannot open fails here with Wine's own status.
    let mut raw: *mut c_void = core::ptr::null_mut();
    // SAFETY: Wine's CreateStream slot with a local out-pointer
    let hr = unsafe { w_stream(this, (&raw mut raw) as usize) };
    if hr.is_err() || raw.is_null() {
        return if hr.is_err() { hr } else { E_FAIL };
    }
    // SAFETY: CreateStream handed us one owned IWICStream reference
    let s = unsafe { IWICStream::from_raw(raw) };
    // SAFETY: a NUL-terminated wide string from the caller (checked non-null above)
    if let Err(e) = unsafe { s.InitializeFromFilename(PCWSTR(name as *const u16), access as u32) } {
        return e.code();
    }
    // SAFETY: our own slot with a live stream; the decoder takes its own reference to it
    unsafe { from_stream(this, s.as_raw() as usize, vendor, opt, out) }
}

unsafe extern "system" fn from_stream(
    this: *mut Factory,
    stream: usize,
    vendor: usize,
    opt: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    if stream != 0 && !o.is_null() {
        let s = stream as *mut c_void;
        // SAFETY: the caller's stream, borrowed for the call
        if let Some(s) = unsafe { IStream::from_raw_borrowed(&s) } {
            // the crash guard runs whatever the vendor GUID (Wine retries with a null one)
            if let Some(hr) = super::guard_stream(s) {
                // Wine's CreateDecoderFromStream nulls the out-pointer on every failure (imgfactory.c:226)
                // SAFETY: the caller's out-pointer, checked non-null above
                unsafe { *o = core::ptr::null_mut() };
                return hr;
            }
            // SAFETY: our own live object
            if unsafe { (*this).guard_only } {
                // SAFETY: Wine's slot with the caller's arguments (the stream where the caller left
                // it); its decoder wrapped
                return unsafe {
                    wrap_wine_decoder(w_from_stream(this, stream, vendor, opt, out), o)
                };
            }
            // only a format we decode is read whole; a read error, too large a stream or a file
            // we do not take is Wine's (from the stream's start, where every decoder reads)
            if vendor_ok(vendor as *const GUID)
                && sniff_stream(s).is_some()
                && let Ok(Some(bytes)) = read_stream(s)
            {
                match decoder::route(
                    bytes,
                    Some(s),
                    opt as i32 == WICDecodeMetadataCacheOnDemand.0,
                ) {
                    decoder::Route::Ours(d) => return give(d, o),
                    decoder::Route::Refuse(hr) => {
                        // as Wine on every failure (imgfactory.c:226)
                        // SAFETY: the caller's out-pointer, checked non-null above
                        unsafe { *o = core::ptr::null_mut() };
                        return hr;
                    }
                    decoder::Route::Forward => {}
                }
            }
            // SAFETY: plain IStream call
            let _ = unsafe { s.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None) };
        }
    }
    // SAFETY: Wine's slot with the caller's arguments; its decoder wrapped
    unsafe { wrap_wine_decoder(w_from_stream(this, stream, vendor, opt, out), o) }
}

/// super::guard over the file behind h (positioned reads, wherever an ICO entry lies); the file
/// pointer is saved and restored. A file the screen cannot read is refused, never handed on unscreened.
fn guard_file_handle(h: usize) -> Option<HRESULT> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_BEGIN, FILE_CURRENT, SetFilePointerEx};
    let handle = HANDLE(h as *mut c_void);
    // a positioned read (OVERLAPPED.Offset) works on a synchronous or an overlapped handle alike,
    // but on a synchronous handle it moves the file pointer, so the pointer is saved here and
    // restored after the screen, whichever way it ends.
    let mut saved = 0i64;
    // SAFETY: the caller's handle; a zero move that only reports the pointer into a local
    let saved_ok = unsafe { SetFilePointerEx(handle, 0, Some(&mut saved), FILE_CURRENT) }.is_ok();
    let hr = super::guard(&mut |off, len| file_at(handle, off, len));
    if saved_ok {
        // SAFETY: the caller's handle, put back where it was before the reads
        let _ = unsafe { SetFilePointerEx(handle, saved, None, FILE_BEGIN) };
    }
    hr
}

/// At most len bytes of the file behind handle from off (fewer at its end), None when a read fails.
/// Loops until filled or the file ends, so a short read does not slip past the guard.
fn file_at(handle: windows::Win32::Foundation::HANDLE, off: u64, len: usize) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_IO_PENDING};
    use windows::Win32::Storage::FileSystem::ReadFile;
    use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    let mut v = vec![0u8; len];
    let mut got = 0usize;
    while got < len {
        let at = off.checked_add(got as u64)?;
        let mut ov = OVERLAPPED::default();
        ov.Anonymous.Anonymous.Offset = at as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
        let mut n = 0u32;
        // SAFETY: a file handle the caller owns; a positioned read into a local buffer
        let r = unsafe { ReadFile(handle, v.get_mut(got..), Some(&mut n), Some(&mut ov)) };
        match r {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                // an overlapped handle completes asynchronously: wait for this one read
                // SAFETY: the OVERLAPPED above outlives the wait; the handle is the caller's
                if let Err(e) = unsafe { GetOverlappedResult(handle, &ov, &mut n, true) } {
                    if e.code() != ERROR_HANDLE_EOF.to_hresult() {
                        return None;
                    }
                    n = 0;
                }
            }
            Err(e) if e.code() == ERROR_HANDLE_EOF.to_hresult() => n = 0,
            Err(_) => return None,
        }
        if n == 0 {
            break;
        }
        got += (n as usize).min(len - got);
    }
    v.truncate(got);
    Some(v)
}

unsafe extern "system" fn from_handle(
    this: *mut Factory,
    file: usize,
    vendor: usize,
    opt: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    if file != 0
        && !o.is_null()
        && let Some(hr) = guard_file_handle(file)
    {
        // as Wine's CreateDecoderFromStream under its CreateDecoderFromFileHandle (imgfactory.c:226)
        // SAFETY: the caller's out-pointer, checked non-null above
        unsafe { *o = core::ptr::null_mut() };
        return hr;
    }
    // SAFETY: Wine's slot with the caller's arguments (ours decodes no file handle; it only guards);
    // its decoder wrapped
    unsafe { wrap_wine_decoder(w_from_handle(this, file, vendor, opt, out), o) }
}

/// Wine's CreateComponentInfo, its info for Wine's BMP/ICO/DDS decoders behind the guard (com/info.rs).
unsafe extern "system" fn component_info(this: *mut Factory, clsid: usize, out: usize) -> HRESULT {
    // SAFETY: Wine's slot with the caller's arguments; on success it wrote one owned reference
    unsafe {
        let hr = w_component_info(this, clsid, out);
        let o = out as *mut *mut c_void;
        if hr.is_ok() && !o.is_null() {
            *o = super::info::wrap_info(*o);
        }
        hr
    }
}

/// Wine's CreateComponentEnumerator, its items through the same wrapper (com/info.rs).
unsafe extern "system" fn component_enumerator(
    this: *mut Factory,
    types: usize,
    options: usize,
    out: usize,
) -> HRESULT {
    // SAFETY: Wine's slot with the caller's arguments; on success it wrote one owned reference
    unsafe {
        let hr = w_component_enumerator(this, types, options, out);
        let o = out as *mut *mut c_void;
        if hr.is_ok() && !o.is_null() {
            *o = super::info::wrap_enum(*o);
        }
        hr
    }
}

unsafe extern "system" fn create_decoder(
    this: *mut Factory,
    container: usize,
    vendor: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    // SAFETY: our own live object
    let ours = unsafe { !(*this).guard_only };
    if ours && container != 0 && !o.is_null() && vendor_ok(vendor as *const GUID) {
        // SAFETY: checked pointer
        if let Some(k) = Kind::from_container(&from_guid(unsafe { &*(container as *const GUID) }))
            .filter(|&k| super::multi::accepts(k))
        {
            let d = if k.multi() {
                super::multi::new(k)
            } else {
                super::guard::decoder(Decoder::new(k).into())
            };
            return give(d, o);
        }
    }
    // SAFETY: Wine's slot with the caller's arguments
    let hr = unsafe { w_decoder(this, container, vendor, out) };
    // Wine's BMP (a non-Microsoft vendor skips ours above), ICO (switch off) and DDS decoders get
    // our guard on QueryCapability and Initialize (com/wrap.rs); every other container is handed
    // back unchanged. The guard must not depend on the vendor GUID.
    // SAFETY: checked pointers; on success Wine wrote one owned decoder reference to *o
    unsafe {
        if hr.is_ok()
            && container != 0
            && !o.is_null()
            && !(*o).is_null()
            && [
                GUID_ContainerFormatBmp,
                GUID_ContainerFormatIco,
                GUID_ContainerFormatDds,
            ]
            .contains(&*(container as *const GUID))
        {
            let d = super::wrap::wrap(IWICBitmapDecoder::from_raw(*o));
            *o = d.into_raw();
        }
    }
    hr
}

/// JPEG APP1 blocks under VMMATE_WIC2: our App1 reader for an Exif block, our XMP reader for an
/// XMP block, matched at the stream's start and loaded from it as Wine's
/// CreateMetadataReaderFromContainer does with a registered reader (none of ours is registered,
/// so a process without the switch sees exactly Wine's factory); anything else is Wine's.
unsafe extern "system" fn metadata_reader_from_container(
    this: *mut Factory,
    container: usize,
    vendor: usize,
    options: usize,
    stream: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    let ours = || -> Option<IWICMetadataReader> {
        if !super::multi::on() || container == 0 || stream == 0 || o.is_null() {
            return None;
        }
        // SAFETY: checked pointer
        if unsafe { *(container as *const GUID) } != GUID_ContainerFormatJpeg
            || !vendor_ok(vendor as *const GUID)
        {
            return None;
        }
        // SAFETY: the caller's stream, borrowed for this call
        let raw = stream as *mut c_void;
        // SAFETY: as above
        let s = unsafe { IStream::from_raw_borrowed(&raw) }?;
        let (class, pos) = container_class(s)?;
        let r = super::metadata::create(class);
        let loaded = r.cast::<IWICPersistStream>().is_ok_and(|p| {
            // SAFETY: plain COM call with the caller's stream and vendor
            unsafe { p.LoadEx(s, vendor as *const GUID, options as u32 & 0xffff) }.is_ok()
        });
        if !loaded {
            // SAFETY: plain IStream call; Wine's slot gets the stream where the caller left it
            let _ = unsafe { s.Seek(pos as i64, STREAM_SEEK_SET, None) };
            return None;
        }
        Some(r)
    };
    if let Some(r) = ours() {
        // SAFETY: the caller's checked out-pointer takes our reference
        unsafe { *o = r.into_raw() };
        return HRESULT(0);
    }
    // SAFETY: Wine's slot with the caller's arguments
    unsafe { w_metadata_reader_from_container(this, container, vendor, options, stream, out) }
}

unsafe extern "system" fn create_encoder(
    this: *mut Factory,
    container: usize,
    vendor: usize,
    out: usize,
) -> HRESULT {
    let o = out as *mut *mut c_void;
    if container != 0 && !o.is_null() && super::multi::on() && vendor_ok(vendor as *const GUID) {
        // SAFETY: checked pointer
        if let Some(k) = super::encoder::for_container(unsafe { &*(container as *const GUID) }) {
            // SAFETY: checked out-pointer takes our reference
            unsafe { *o = super::encoder::new(k).into_raw() };
            return HRESULT(0);
        }
    }
    // SAFETY: Wine's slot with the caller's arguments
    unsafe { w_encoder(this, container, vendor, out) }
}

unsafe extern "system" fn create_palette(this: *mut Factory, out: usize) -> HRESULT {
    let o = out as *mut *mut c_void;
    if o.is_null() || !super::multi::on() {
        // SAFETY: Wine's slot with the caller's argument
        return unsafe { w_palette(this, out) };
    }
    // SAFETY: checked out-pointer takes our reference
    unsafe { *o = super::palette::new().into_raw() };
    HRESULT(0)
}

unsafe extern "system" fn create_converter(this: *mut Factory, out: usize) -> HRESULT {
    let o = out as *mut *mut c_void;
    // SAFETY: our own live object
    if o.is_null() || unsafe { (*this).guard_only } {
        // SAFETY: Wine's slot with the caller's argument
        return unsafe { w_converter(this, out) };
    }
    let c = super::guard::converter(Converter::new().into());
    // SAFETY: checked out-pointer takes our reference
    unsafe { *o = c.into_raw() };
    HRESULT(0)
}

/// The vtable (fn pointers as raw pointers: a static may not turn them into integers).
#[allow(
    dead_code,
    reason = "read by COM callers through the object's first word, never by name"
)]
struct Vtbl([*const c_void; SLOTS]);
// SAFETY: immutable table of function addresses
unsafe impl Sync for Vtbl {}

static VTBL: Vtbl = Vtbl([
    query as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    from_filename as *const c_void,
    from_stream as *const c_void,
    from_handle as *const c_void,
    component_info as *const c_void,
    create_decoder as *const c_void,
    create_encoder as *const c_void,
    create_palette as *const c_void,
    create_converter as *const c_void,
    w_scaler as *const c_void,
    w_clipper as *const c_void,
    w_flip_rotator as *const c_void,
    w_stream as *const c_void,
    w_color_context as *const c_void,
    w_color_transformer as *const c_void,
    w_bitmap as *const c_void,
    w_bitmap_from_source as *const c_void,
    w_bitmap_from_source_rect as *const c_void,
    w_bitmap_from_memory as *const c_void,
    w_bitmap_from_hbitmap as *const c_void,
    w_bitmap_from_hicon as *const c_void,
    component_enumerator as *const c_void,
    w_fast_encoder_from_decoder as *const c_void,
    w_fast_encoder_from_frame as *const c_void,
    w_query_writer as *const c_void,
    w_query_writer_from_reader as *const c_void,
    w_metadata_reader as *const c_void,
    metadata_reader_from_container as *const c_void,
    w_metadata_writer as *const c_void,
    w_metadata_writer_from_reader as *const c_void,
    w_query_reader_from_block_reader as *const c_void,
    w_query_writer_from_block_writer as *const c_void,
    w_encoder_property_bag as *const c_void,
    w_image_encoder as *const c_void,
]);

/// The class factory DllGetClassObject hands out: our imaging factory, or one of our decoders.
#[implement(IClassFactory)]
pub struct ClassFactory {
    pub kind: Option<Kind>,
}

impl IClassFactory_Impl for ClassFactory_Impl {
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
        let obj: IUnknown = match self.kind {
            // SAFETY: create() returns an owned IUnknown-compatible pointer
            None => unsafe { IUnknown::from_raw(create()) },
            Some(k) if k.multi() => super::multi::new(k).into(),
            Some(k) => super::guard::decoder(Decoder::new(k).into()).into(),
        };
        // SAFETY: QueryInterface into the caller's out-pointer
        unsafe { obj.query(iid, out).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// Wine's BMP, ICO or DDS decoder class with the crash guard in front: each object is Wine's
/// decoder from Wine's own class factory, wrapped (com/wrap.rs); aggregation and null pointers get
/// Wine's class factory's own answer. Not agile: Wine's class factory answers only IUnknown and
/// IClassFactory (clsfactory.c), so the wrapper answers no IAgileObject or IMarshal either.
#[implement(IClassFactory, Agile = false)]
struct WrapClass {
    wine: IClassFactory,
}

impl IClassFactory_Impl for WrapClass_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        let create = |o: *mut c_void, iid: *const GUID, out: *mut *mut c_void| {
            // SAFETY: Wine's IClassFactory::CreateInstance with the given pointers
            unsafe {
                (Interface::vtable(&self.wine).CreateInstance)(self.wine.as_raw(), o, iid, out)
            }
        };
        let o = outer.ok().map_or(core::ptr::null_mut(), |u| u.as_raw());
        if !o.is_null() || iid.is_null() || out.is_null() {
            return create(o, iid, out).ok();
        }
        // SAFETY: checked out-pointer
        unsafe { *out = core::ptr::null_mut() };
        let mut raw: *mut c_void = core::ptr::null_mut();
        create(core::ptr::null_mut(), &IWICBitmapDecoder::IID, &mut raw).ok()?;
        // SAFETY: Wine handed us one owned IWICBitmapDecoder reference
        let d = super::wrap::wrap(unsafe { IWICBitmapDecoder::from_raw(raw) });
        // SAFETY: QueryInterface into the caller's out-pointer
        unsafe { d.query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        // SAFETY: Wine's class factory, a plain call
        unsafe { self.wine.LockServer(lock.as_bool()) }
    }
}

/// DllGetClassObject for Wine's BMP, ICO or DDS decoder class: Wine's class factory behind
/// WrapClass. None for any other class, or when Wine's copy has no such class (then Wine's
/// export answers).
///
/// # Safety
/// DllGetClassObject's contract for iid and out.
pub unsafe fn wrap_class(cls: &GUID, iid: *const GUID, out: *mut *mut c_void) -> Option<HRESULT> {
    if !super::info::GUARDED.contains(cls) {
        return None;
    }
    let cf = super::guard::class_factory(
        WrapClass {
            wine: super::wine_class(cls).ok()?,
        }
        .into(),
    );
    // SAFETY: QueryInterface into the caller's out-pointer
    Some(unsafe { cf.query(iid, out) })
}

#[cfg(test)]
mod tests {
    use super::super::memstream::MemStream;
    use super::super::metadata::Class;
    use super::*;
    use crate::com::GUARD_REFUSED;
    use std::sync::Arc;

    fn stream_at(bytes: &[u8], pos: u64) -> IStream {
        let s = MemStream::stream(Arc::new(bytes.to_vec()));
        // SAFETY: plain IStream call
        unsafe { s.Seek(pos as i64, STREAM_SEEK_SET, None) }.unwrap();
        s
    }

    fn pos(s: &IStream) -> u64 {
        let mut p = 0u64;
        // SAFETY: plain IStream call into a local
        unsafe { s.Seek(0, STREAM_SEEK_CUR, Some(&mut p)) }.unwrap();
        p
    }

    /// A stream CreateMetadataReaderFromContainer declines goes to
    /// Wine's slot where the caller left it, not at 0; a block we take is loaded from 0.
    #[test]
    fn container_class_keeps_the_callers_position() {
        for (bytes, at) in [
            (&b"\xff\xd8\xff\xe0 not a metadata block"[..], 7),
            (b"Exi", 2),
            (b"", 0),
            (b"http://ns.adobe.com/xap/1.0/", 9),
        ] {
            let s = stream_at(bytes, at);
            assert_eq!(container_class(&s), None, "{bytes:?}");
            assert_eq!(pos(&s), at, "{bytes:?}");
        }
        let s = stream_at(b"Exif\0\0II*\0\x08\0\0\0\0\0", 5);
        assert_eq!(container_class(&s), Some((Class::App1, 5)));
        assert_eq!(pos(&s), 0);
        let s = stream_at(b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta/>", 30);
        assert_eq!(container_class(&s), Some((Class::Xmp, 30)));
        assert_eq!(pos(&s), 0);
    }

    /// The five files that crash Wine 9.0's windowscodecs, and one normal BMP.
    const CRASHERS: [(&str, &[u8]); 5] = [
        ("big.bmp", include_bytes!("../../tests/overflow/big.bmp")),
        (
            "bigunc.bmp",
            include_bytes!("../../tests/overflow/bigunc.bmp"),
        ),
        ("bf.bmp", include_bytes!("../../tests/overflow/bf.bmp")),
        (
            "bigico.ico",
            include_bytes!("../../tests/overflow/bigico.ico"),
        ),
        ("big3.dds", include_bytes!("../../tests/overflow/big3.dds")),
    ];

    /// A normal 2x2 24bpp BMP, which every route still opens.
    fn normal_bmp() -> Vec<u8> {
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&(54u32 + 16).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&2i32.to_le_bytes());
        b.extend_from_slice(&2i32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        b.extend_from_slice(&[0x40; 16]);
        b
    }

    fn factory() -> IWICImagingFactory {
        // SAFETY: create() returns one owned reference to an IWICImagingFactory-compatible object
        unsafe { IWICImagingFactory::from_raw(create()) }
    }

    /// Our factory at the whole-module level and at the guard-only level.
    fn factories() -> [(&'static str, IWICImagingFactory); 2] {
        [false, true].map(|g| {
            let level = if g { "guard-only" } else { "whole" };
            // SAFETY: create_as returns one owned reference to an IWICImagingFactory-compatible object
            (level, unsafe { IWICImagingFactory::from_raw(create_as(g)) })
        })
    }

    /// A COM object's vtable (its first word): Wine's objects of one class share it.
    fn vtable<T: Interface>(o: &T) -> usize {
        // SAFETY: a live COM object's first word
        unsafe { *(o.as_raw() as *const usize) }
    }

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p =
            std::env::temp_dir().join(format!("vmmate-wic-oflow-{}-{name}", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn wide(p: &std::path::Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    fn code<T>(r: Result<T>) -> HRESULT {
        r.err().map_or(HRESULT(0), |e| e.code())
    }

    /// Every factory route an app loads a file through refuses each crashing file before Wine's
    /// decoder sees it, and a normal file still opens on each.
    #[test]
    fn every_factory_route_refuses_the_five_crashing_files() {
        use std::os::windows::io::AsRawHandle;
        let od = WICDecodeMetadataCacheOnDemand;
        let normal = normal_bmp();
        for ((level, f), (name, bytes)) in factories().into_iter().flat_map(|f| {
            CRASHERS
                .iter()
                .copied()
                .chain([("normal.bmp", &normal[..])])
                .map(move |c| (f.clone(), c))
        }) {
            let name = &format!("{level} {name}");
            let want = if name.ends_with(" normal.bmp") {
                HRESULT(0)
            } else {
                GUARD_REFUSED
            };
            let s = MemStream::stream(Arc::new(bytes.to_vec()));
            // SAFETY: plain COM calls on local objects
            let got = code(unsafe { f.CreateDecoderFromStream(&s, core::ptr::null(), od) });
            assert_eq!(got, want, "{name}: CreateDecoderFromStream");
            let p = temp_file(name, bytes);
            let w = wide(&p);
            // SAFETY: as above; the wide path is NUL-terminated and outlives the call
            let got = code(unsafe {
                f.CreateDecoderFromFilename(
                    PCWSTR(w.as_ptr()),
                    None,
                    windows::Win32::Foundation::GENERIC_READ,
                    od,
                )
            });
            assert_eq!(got, want, "{name}: CreateDecoderFromFilename");
            let file = std::fs::File::open(&p).unwrap();
            // SAFETY: as above; the handle outlives the call
            let got = code(unsafe {
                f.CreateDecoderFromFileHandle(file.as_raw_handle() as usize, core::ptr::null(), od)
            });
            // ours decodes no file handle: a normal file goes on to Wine's slot (absent from this
            // test process, so it answers COMPONENTNOTFOUND); only a crasher is refused here
            assert_eq!(
                got == GUARD_REFUSED,
                want == GUARD_REFUSED,
                "{name}: CreateDecoderFromFileHandle {got:?}"
            );
            drop(file);
            let _ = std::fs::remove_file(&p);
        }
    }

    /// CreateDecoder(BMP) + Initialize (and a second Initialize) refuses the three BMP crashers.
    #[test]
    fn create_decoder_then_initialize_refuses_the_bmp_crashers() {
        let f = factory();
        for (name, bytes) in &CRASHERS[..3] {
            // SAFETY: plain COM calls on local objects
            unsafe {
                let d = f
                    .CreateDecoder(&GUID_ContainerFormatBmp, core::ptr::null())
                    .unwrap();
                let s = MemStream::stream(Arc::new(bytes.to_vec()));
                let od = WICDecodeMetadataCacheOnDemand;
                assert_eq!(code(d.Initialize(&s, od)), GUARD_REFUSED, "{name}");
                assert_eq!(code(d.Initialize(&s, od)), GUARD_REFUSED, "{name}: again");
            }
        }
    }
    /// The reviewer's three further crashers, built as synthetic headers: an RLE8
    /// BMP of a 3 GiB frame (signed-index fault, N2), and two DDS files (a width-2^27 frame whose
    /// stride wraps, and a FOURCC+RGB header whose block size is 0). Refused on every load route.
    fn rle_3gib_bmp() -> Vec<u8> {
        // BITMAPFILEHEADER + BITMAPINFOHEADER, RLE8 16384x49152: bytesperrow 0x10000, frame 3 GiB
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&128u32.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&16384i32.to_le_bytes());
        b.extend_from_slice(&49152i32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&8u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes()); // BI_RLE8
        b.extend_from_slice(&[0; 20]);
        b.extend_from_slice(&[0; 8]);
        b
    }

    fn dds_hdr(w: u32, h: u32, pf_flags: u32, fourcc: &[u8; 4], rgb_bits: u32) -> Vec<u8> {
        let mut d = b"DDS ".to_vec();
        d.extend_from_slice(&124u32.to_le_bytes());
        d.extend_from_slice(&0x1007u32.to_le_bytes());
        d.extend_from_slice(&h.to_le_bytes());
        d.extend_from_slice(&w.to_le_bytes());
        d.resize(76, 0);
        d.extend_from_slice(&32u32.to_le_bytes());
        d.extend_from_slice(&pf_flags.to_le_bytes());
        d.extend_from_slice(fourcc);
        d.extend_from_slice(&rgb_bits.to_le_bytes());
        d.resize(128, 0);
        d
    }

    /// Run `bytes` through every factory load route and the matching CreateDecoder, asserting it is
    /// refused with GUARD_REFUSED on each (container is the GUID CreateDecoder is called with).
    fn assert_refused_everywhere(name: &str, bytes: &[u8], container: &GUID) {
        for (level, f) in factories() {
            assert_refused_by(&f, &format!("{level} {name}"), bytes, container);
        }
    }

    fn assert_refused_by(f: &IWICImagingFactory, name: &str, bytes: &[u8], container: &GUID) {
        use std::os::windows::io::AsRawHandle;
        let od = WICDecodeMetadataCacheOnDemand;
        let s = MemStream::stream(Arc::new(bytes.to_vec()));
        // SAFETY: plain COM calls on local objects
        unsafe {
            assert_eq!(
                code(f.CreateDecoderFromStream(&s, core::ptr::null(), od)),
                GUARD_REFUSED,
                "{name}: FromStream"
            );
            let p = temp_file(name, bytes);
            let w = wide(&p);
            assert_eq!(
                code(f.CreateDecoderFromFilename(
                    PCWSTR(w.as_ptr()),
                    None,
                    windows::Win32::Foundation::GENERIC_READ,
                    od
                )),
                GUARD_REFUSED,
                "{name}: FromFilename"
            );
            let file = std::fs::File::open(&p).unwrap();
            assert_eq!(
                code(f.CreateDecoderFromFileHandle(
                    file.as_raw_handle() as usize,
                    core::ptr::null(),
                    od
                )),
                GUARD_REFUSED,
                "{name}: FromFileHandle"
            );
            drop(file);
            let _ = std::fs::remove_file(&p);
            // CreateDecoder(container) + Initialize: for BMP ours returns its own guarded decoder;
            // for ICO/DDS it returns Wine's, wrapped. Wine 9.0's factory CreateDecoder answers
            // COMPONENTNOTFOUND for the DDS/ICO container here, so exercise this route only when the
            // decoder is actually created (the wrapper's Initialize guard is tested in com/wrap.rs).
            if let Ok(d) = f.CreateDecoder(container, core::ptr::null()) {
                assert_eq!(
                    code(d.Initialize(&s, od)),
                    GUARD_REFUSED,
                    "{name}: CreateDecoder+Initialize"
                );
                assert_eq!(code(d.Initialize(&s, od)), GUARD_REFUSED, "{name}: again");
            }
        }
    }

    #[test]
    fn ico_crashers_are_refused_on_every_route_wherever_the_entry_lies() {
        for (name, bytes) in super::super::wrap::tests::ICO_CRASHERS {
            assert_refused_everywhere(name, bytes, &GUID_ContainerFormatIco);
        }
    }

    /// No valid icon is refused for its size: a multi-size icon with 256x256 PNG entries far past the
    /// first 64 KiB is screened entry by entry and goes on to Wine on every route, the stream left
    /// where the caller had it.
    #[test]
    fn a_valid_icon_with_entries_past_the_first_64_kib_is_not_refused() {
        use std::os::windows::io::AsRawHandle;
        let od = WICDecodeMetadataCacheOnDemand;
        let bytes = crate::oflow::testfiles::big_png_icon();
        let s = stream_at(&bytes, 9);
        assert_eq!(crate::com::guard_stream(&s), None);
        assert_eq!(pos(&s), 9, "the screen restores the position");
        for (level, f) in factories() {
            let s = MemStream::stream(Arc::new(bytes.clone()));
            let p = temp_file(&format!("{level}-bigpng.ico"), &bytes);
            let w = wide(&p);
            let file = std::fs::File::open(&p).unwrap();
            // SAFETY: plain COM calls on local objects
            unsafe {
                for (route, d) in [
                    (
                        "FromStream",
                        f.CreateDecoderFromStream(&s, core::ptr::null(), od),
                    ),
                    (
                        "FromFilename",
                        f.CreateDecoderFromFilename(
                            PCWSTR(w.as_ptr()),
                            None,
                            windows::Win32::Foundation::GENERIC_READ,
                            od,
                        ),
                    ),
                    (
                        "FromFileHandle",
                        f.CreateDecoderFromFileHandle(
                            file.as_raw_handle() as usize,
                            core::ptr::null(),
                            od,
                        ),
                    ),
                ] {
                    let d = d.unwrap_or_else(|e| panic!("{level} {route}: {e}"));
                    assert_eq!(d.GetFrameCount().unwrap(), 3, "{level} {route}");
                }
            }
            drop(file);
            let _ = std::fs::remove_file(&p);
        }
    }

    /// A stream whose Seek(STREAM_SEEK_CUR) fails is still screened (and left at
    /// its start, where Wine's decoders read), never handed on unscreened.
    #[test]
    fn a_stream_that_cannot_report_its_position_is_still_screened() {
        for (name, bytes) in super::super::wrap::tests::ICO_CRASHERS {
            let s = MemStream::stream_without_position(Arc::new(bytes.to_vec()));
            assert_eq!(crate::com::guard_stream(&s), Some(GUARD_REFUSED), "{name}");
            for (level, f) in factories() {
                // SAFETY: plain COM call on local objects
                let r = unsafe {
                    f.CreateDecoderFromStream(&s, core::ptr::null(), WICDecodeMetadataCacheOnDemand)
                };
                assert_eq!(code(r), GUARD_REFUSED, "{level} {name}");
            }
        }
        let s =
            MemStream::stream_without_position(Arc::new(crate::oflow::testfiles::big_png_icon()));
        assert_eq!(crate::com::guard_stream(&s), None);
    }

    /// A decoder any factory route creates for a valid BMP, ICO or DDS file leads
    /// only to guarded objects: its GetDecoderInfo is the same wrapper CreateComponentInfo returns,
    /// and that info's CreateInstance gives a decoder whose Initialize refuses the crasher.
    #[test]
    fn a_decoder_from_any_route_leads_only_to_guarded_decoders() {
        use super::super::wrap::tests::{
            BIG3DDS, BIGBMP, BIGICO, normal_bmp, normal_dds, normal_ico,
        };
        use std::os::windows::io::AsRawHandle;
        let od = WICDecodeMetadataCacheOnDemand;
        let cases = [
            (CLSID_WICBmpDecoder, normal_bmp(), BIGBMP, "bmp"),
            (CLSID_WICIcoDecoder, normal_ico(), BIGICO, "ico"),
            (CLSID_WICDdsDecoder, normal_dds(), BIG3DDS, "dds"),
        ];
        for (level, f) in factories() {
            for (cls, good, bad, ext) in &cases {
                let p = temp_file(&format!("{level}-n1.{ext}"), good);
                let w = wide(&p);
                let file = std::fs::File::open(&p).unwrap();
                let s = MemStream::stream(Arc::new(good.clone()));
                // SAFETY: plain COM calls on local objects
                unsafe {
                    let ci: IWICBitmapDecoderInfo =
                        f.CreateComponentInfo(cls).unwrap().cast().unwrap();
                    for (route, d) in [
                        (
                            "FromStream",
                            f.CreateDecoderFromStream(&s, core::ptr::null(), od),
                        ),
                        (
                            "FromFilename",
                            f.CreateDecoderFromFilename(
                                PCWSTR(w.as_ptr()),
                                None,
                                windows::Win32::Foundation::GENERIC_READ,
                                od,
                            ),
                        ),
                        (
                            "FromFileHandle",
                            f.CreateDecoderFromFileHandle(
                                file.as_raw_handle() as usize,
                                core::ptr::null(),
                                od,
                            ),
                        ),
                    ] {
                        let name = format!("{level} {ext} {route}");
                        let d = d.unwrap_or_else(|e| panic!("{name}: {e}"));
                        let info = d.GetDecoderInfo().unwrap();
                        assert_eq!(
                            info.as_raw(),
                            ci.as_raw(),
                            "{name}: CreateComponentInfo's wrapper"
                        );
                        let fresh = info.CreateInstance().unwrap();
                        let crafted = MemStream::stream(Arc::new(bad.to_vec()));
                        assert_eq!(
                            code(fresh.Initialize(&crafted, od)),
                            GUARD_REFUSED,
                            "{name}"
                        );
                    }
                }
                drop(file);
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    /// A stream that answers a read past its end with an error is screened on the
    /// bytes it has (end of data), so small valid files are not refused, and crashers still are.
    #[test]
    fn a_stream_that_errors_at_its_end_is_screened_on_its_bytes() {
        use super::super::wrap::tests::normal_bmp;
        let od = WICDecodeMetadataCacheOnDemand;
        for good in [normal_bmp(), crate::oflow::testfiles::big_png_icon()] {
            let s = MemStream::stream_with_end_errors(Arc::new(good.clone()));
            assert_eq!(crate::com::guard_stream(&s), None);
        }
        for (name, bytes) in super::super::wrap::tests::ICO_CRASHERS {
            let s = MemStream::stream_with_end_errors(Arc::new(bytes.to_vec()));
            assert_eq!(crate::com::guard_stream(&s), Some(GUARD_REFUSED), "{name}");
        }
        for (level, f) in factories() {
            let s = MemStream::stream_with_end_errors(Arc::new(normal_bmp()));
            // SAFETY: plain COM call on local objects
            let r = unsafe { f.CreateDecoderFromStream(&s, core::ptr::null(), od) };
            assert_ne!(code(r), GUARD_REFUSED, "{level}");
        }
    }

    /// A stream whose Stat says size 0 and whose read asking for more than
    /// remains fails with nothing copied is read in halving steps down to one byte, so the head read
    /// sees the file's bytes: the BMP, DDS and ICO crashers are refused and small valid files are not.
    #[test]
    fn a_size_zero_stream_that_fails_long_reads_is_screened_on_its_bytes() {
        use super::super::wrap::tests::{
            BIG3DDS, ICO_CRASHERS, normal_bmp, normal_dds, normal_ico,
        };
        let od = WICDecodeMetadataCacheOnDemand;
        let bf: &[u8] = include_bytes!("../../tests/overflow/bf.bmp");
        let mut bad = vec![("bf.bmp", bf), ("big3.dds", BIG3DDS)];
        bad.extend(ICO_CRASHERS);
        for (name, bytes) in bad {
            let s = MemStream::stream_with_strict_reads(Arc::new(bytes.to_vec()));
            assert_eq!(crate::com::guard_stream(&s), Some(GUARD_REFUSED), "{name}");
        }
        for good in [normal_bmp(), normal_dds(), normal_ico()] {
            let s = MemStream::stream_with_strict_reads(Arc::new(good));
            assert_eq!(crate::com::guard_stream(&s), None);
        }
        for (level, f) in factories() {
            let s = MemStream::stream_with_strict_reads(Arc::new(bf.to_vec()));
            // SAFETY: plain COM call on local objects
            let r = unsafe { f.CreateDecoderFromStream(&s, core::ptr::null(), od) };
            assert_eq!(code(r), GUARD_REFUSED, "{level}");
        }
    }

    /// Wine's own icoformat test (Premature end of data): a truncated ICO in Wine's memory stream,
    /// which refuses seeks past its end, is screened on its bytes and gets Wine's own answer at both
    /// levels (WINCODEC_ERR_STREAMREAD for 5 bytes, WINCODEC_ERR_BADIMAGE for 21), never the refusal.
    #[test]
    fn a_truncated_ico_in_wine_s_memory_stream_gets_wine_s_answer() {
        let ico = super::super::wrap::tests::normal_ico();
        let od = WICDecodeMetadataCacheOnDemand;
        for (len, want) in [
            (5, windows::Win32::Foundation::WINCODEC_ERR_STREAMREAD),
            (21, windows::Win32::Foundation::WINCODEC_ERR_BADIMAGE),
        ] {
            // SAFETY: plain COM calls on local objects; the stream borrows ico for this scope
            unsafe {
                let s = factory().CreateStream().unwrap();
                s.InitializeFromMemory(&ico[..len]).unwrap();
                assert_eq!(crate::com::guard_stream(&s), None, "{len}");
                let mut cf: *mut c_void = core::ptr::null_mut();
                wrap_class(&CLSID_WICIcoDecoder, &IClassFactory::IID, &mut cf)
                    .unwrap()
                    .unwrap();
                let cf = IClassFactory::from_raw(cf);
                let d: IWICBitmapDecoder = cf.CreateInstance(None).unwrap();
                assert_eq!(
                    code(d.Initialize(&s, od)),
                    want,
                    "the wrapped class, {len} bytes"
                );
            }
        }
    }

    /// A refusal writes NULL to the out-pointer, as Wine's CreateDecoderFromStream
    /// does on every failure (imgfactory.c:226).
    #[test]
    fn a_refusal_nulls_the_out_pointer() {
        let bytes = super::super::wrap::tests::ICO_CRASHERS[1].1;
        for (level, f) in factories() {
            let s = MemStream::stream(Arc::new(bytes.to_vec()));
            let mut out = core::ptr::dangling_mut::<c_void>();
            let vt = vtable(&f) as *const usize;
            // SAFETY: the factory's CreateDecoderFromStream slot (IWICImagingFactory slot 4) with live
            // arguments and a local out-pointer
            let hr = unsafe {
                let slot: unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *const GUID,
                    i32,
                    *mut *mut c_void,
                ) -> HRESULT = core::mem::transmute(*vt.add(4));
                slot(
                    f.as_raw(),
                    s.as_raw(),
                    core::ptr::null(),
                    WICDecodeMetadataCacheOnDemand.0,
                    &mut out,
                )
            };
            assert_eq!(hr, GUARD_REFUSED, "{level}");
            assert!(out.is_null(), "{level}: out-pointer written");
        }
    }

    #[test]
    fn the_reviewer_s_three_further_crashers_are_refused_on_every_route() {
        const FOURCC: u32 = 0x4;
        const RGB: u32 = 0x40;
        assert_refused_everywhere("rley.bmp", &rle_3gib_bmp(), &GUID_ContainerFormatBmp);
        assert_refused_everywhere(
            "ddsw27.dds",
            &dds_hdr(0x0800_0000, 4, FOURCC, b"DXT1", 0),
            &GUID_ContainerFormatDds,
        );
        assert_refused_everywhere(
            "ddsbpb0.dds",
            &dds_hdr(4096, 4096, FOURCC | RGB, b"DXT1", 0),
            &GUID_ContainerFormatDds,
        );
    }

    /// A 4x4 BC1 DDS with `mips` and, when `array` is Some, a DX10 header (TEXTURE2D) with that
    /// arraySize.
    fn dds_frames_hdr(mips: u32, array: Option<u32>) -> Vec<u8> {
        let fourcc = if array.is_some() { b"DX10" } else { b"DXT1" };
        let mut d = dds_hdr(4, 4, 0x4, fourcc, 0);
        d[28..32].copy_from_slice(&mips.to_le_bytes());
        if let Some(a) = array {
            for v in [71u32, 3, 0, a, 0] {
                d.extend_from_slice(&v.to_le_bytes());
            }
        }
        d
    }

    #[test]
    fn dds_frame_count_crashers_are_refused_on_every_route() {
        // review round 2: arraySize 0x80000000 wraps Wine's UINT frame count to 0 (GetFrame divides
        // by it); a mip count of 33 is past the 32 cap.
        assert_refused_everywhere(
            "ddsarrdiv0.dds",
            &dds_frames_hdr(2, Some(0x8000_0000)),
            &GUID_ContainerFormatDds,
        );
        assert_refused_everywhere(
            "ddsmip33.dds",
            &dds_frames_hdr(33, None),
            &GUID_ContainerFormatDds,
        );
    }

    /// The guard's positioned header read must leave a synchronous handle's file pointer where the
    /// caller put it, on the refused path and on the forwarded one.
    #[test]
    fn create_decoder_from_file_handle_keeps_the_file_pointer() {
        use std::io::{Seek, SeekFrom};
        use std::os::windows::io::AsRawHandle;
        let f = factory();
        let od = WICDecodeMetadataCacheOnDemand;
        let normal = normal_bmp();
        for (name, bytes) in [
            ("big-ptr.bmp", CRASHERS[0].1),
            ("normal-ptr.bmp", &normal[..]),
        ] {
            let p = temp_file(name, bytes);
            let mut file = std::fs::File::open(&p).unwrap();
            file.seek(SeekFrom::Start(37)).unwrap();
            // SAFETY: plain COM call with a file handle that outlives it
            let r = unsafe {
                f.CreateDecoderFromFileHandle(file.as_raw_handle() as usize, core::ptr::null(), od)
            };
            drop(r);
            assert_eq!(file.stream_position().unwrap(), 37, "{name}");
            drop(file);
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn the_guard_runs_whatever_the_vendor_or_access_flags() {
        // Wine retries with a null vendor, so a non-Microsoft vendor GUID, read-write
        // access, or CreateDecoder(BMP, vendor) must not skip the guard. big.bmp is a known crasher.
        let f = factory();
        let od = WICDecodeMetadataCacheOnDemand;
        let bytes = CRASHERS[0].1; // big.bmp
        let vendor = GUID::from_u128(0x1234_5678_9abc_def0_1122_3344_5566_7788);
        let s = MemStream::stream(Arc::new(bytes.to_vec()));
        let p = temp_file("big-n3.bmp", bytes);
        let w = wide(&p);
        // SAFETY: plain COM calls on local objects
        unsafe {
            assert_eq!(
                code(f.CreateDecoderFromStream(&s, &vendor, od)),
                GUARD_REFUSED,
                "stream, vendor"
            );
            assert_eq!(
                code(f.CreateDecoderFromFilename(
                    PCWSTR(w.as_ptr()),
                    Some(&vendor),
                    windows::Win32::Foundation::GENERIC_READ,
                    od
                )),
                GUARD_REFUSED,
                "filename, vendor"
            );
            // read-write access: Wine's IWICStream opens the file with STGM_CREATE (it truncates it),
            // exactly as Wine's own CreateDecoderFromFilename does, so nothing is left to decode or
            // crash on; the call fails with Wine's status and the file is empty
            let hr = code(f.CreateDecoderFromFilename(
                PCWSTR(w.as_ptr()),
                Some(&vendor),
                windows::Win32::Foundation::GENERIC_READ
                    | windows::Win32::Foundation::GENERIC_WRITE,
                od,
            ));
            assert!(hr.is_err(), "filename, vendor + read-write: {hr:?}");
            // CreateDecoder(BMP, vendor): ours skips its own branch for a non-MS vendor and wraps
            // Wine's decoder; Wine 9.0's factory returns COMPONENTNOTFOUND here, so test when created.
            if let Ok(d) = f.CreateDecoder(&GUID_ContainerFormatBmp, &vendor) {
                assert_eq!(
                    code(d.Initialize(&s, od)),
                    GUARD_REFUSED,
                    "CreateDecoder(BMP, vendor)"
                );
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn a_normal_dds_is_not_refused_on_the_load_route() {
        const FOURCC: u32 = 0x4;
        let f = factory();
        let od = WICDecodeMetadataCacheOnDemand;
        // a normal 256x256 DXT1 DDS header: the guard does not refuse it (the whole-file decode is
        // Wine's; whatever Wine answers, it is never our GUARD_REFUSED refusal)
        let s = MemStream::stream(Arc::new(dds_hdr(256, 256, FOURCC, b"DXT1", 0)));
        // SAFETY: plain COM call on a local object
        let hr = code(unsafe { f.CreateDecoderFromStream(&s, core::ptr::null(), od) });
        assert_ne!(
            hr, GUARD_REFUSED,
            "a normal DDS is not refused by the guard"
        );
    }

    /// The guard-only level hands every file the guard passes to Wine unchanged: the decoder, the
    /// converter and CreateDecoder's object are Wine's own (its vtables), the stream is where the caller
    /// left it, and the whole-module level still serves its own.
    #[test]
    fn the_guard_only_level_forwards_every_decode_to_wine() {
        let Some(w) = crate::com::wine_factory() else {
            panic!("Wine's windowscodecs_wine.dll is not in this prefix");
        };
        let od = WICDecodeMetadataCacheOnDemand;
        let normal = normal_bmp();
        let wine_dec = |s: &IStream| {
            // SAFETY: plain COM call on Wine's factory
            vtable(&unsafe { w.CreateDecoderFromStream(s, core::ptr::null(), od) }.unwrap())
        };
        let wine_bmp = wine_dec(&MemStream::stream(Arc::new(normal.clone())));
        let wrapped_bmp = vtable(&super::super::wrap::wrap(
            // SAFETY: plain COM call on Wine's factory
            unsafe {
                w.CreateDecoderFromStream(
                    &MemStream::stream(Arc::new(normal.clone())),
                    core::ptr::null(),
                    od,
                )
            }
            .unwrap(),
        ));
        // SAFETY: plain COM calls on Wine's factory
        let wine_conv = vtable(&unsafe { w.CreateFormatConverter() }.unwrap());
        // SAFETY: as above
        let wine_png = vtable(
            &unsafe { w.CreateDecoder(&GUID_ContainerFormatPng, core::ptr::null()) }.unwrap(),
        );
        for (level, f) in factories() {
            let guard_only = level == "guard-only";
            let s = stream_at(&normal, 0);
            // SAFETY: plain COM calls on local objects
            let d = unsafe { f.CreateDecoderFromStream(&s, core::ptr::null(), od) }.unwrap();
            // Wine's decoder behind the guard's wrapper at the guard-only level,
            // ours at the whole-module level: never Wine's raw object
            assert_ne!(vtable(&d), wine_bmp, "{level}: FromStream");
            assert_eq!(
                vtable(&d) == wrapped_bmp,
                guard_only,
                "{level}: FromStream wrapped"
            );
            // SAFETY: as above
            let c = unsafe { f.CreateFormatConverter() }.unwrap();
            assert_eq!(vtable(&c) == wine_conv, guard_only, "{level}: converter");
            // SAFETY: as above
            let p =
                unsafe { f.CreateDecoder(&GUID_ContainerFormatPng, core::ptr::null()) }.unwrap();
            assert_eq!(
                vtable(&p) == wine_png,
                guard_only,
                "{level}: CreateDecoder(PNG)"
            );
        }
        // a stream the guard passes reaches Wine's slot where the caller left it: Wine's own answer
        // for a BMP read from offset 5 (it seeks to the start itself or fails) is ours too
        let (_, g) = &factories()[1];
        // SAFETY: plain COM calls on local objects
        let ours = code(unsafe {
            g.CreateDecoderFromStream(&stream_at(&normal, 5), core::ptr::null(), od)
        });
        // SAFETY: as above
        let wine = code(unsafe {
            w.CreateDecoderFromStream(&stream_at(&normal, 5), core::ptr::null(), od)
        });
        assert_eq!(ours, wine, "guard-only, stream at 5");
    }
}
