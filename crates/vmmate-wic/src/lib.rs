// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! vmmate's windowscodecs.dll (docs/designs/wic-rust.md): the Windows Imaging
//! Component's decode path in Rust on every face (aarch64, ARM64EC, i386).
//!
//! - `DllGetClassObject` serves our imaging factory (CLSID_WICImagingFactory/2) and our PNG, JPEG,
//!   BMP and HEIF decoder classes; any other class declines to Wine's export (windowscodecs_wine.dll).
//!   HEIF (wic-rust.md §7) is a class Wine does not have: `DllRegisterServer` registers it after
//!   Wine's classes (and the factory does once per process in older prefixes); `DllUnregisterServer`
//!   and a process with the class off (VMMATE_WIC_HEIF=0, or a media library without HEIF) remove it.
//! - Our factory decodes PNG, JPEG (not CMYK) and uncompressed BMP itself and converts pixel
//!   formats; every other method is Wine's factory's. A file our decoders do not take (other
//!   formats, damaged data, variants) gets Wine's decoder: callers see Wine's behaviour.
//! - `WICCreateImagingFactory_Proxy` and `WICConvertBitmapSource` are ours too.
//! - Wine's ICO (VMMATE_WIC2 off) and DDS decoder classes are Wine's objects behind the crash
//!   guard (com/wrap.rs, factory.rs WrapClass).
//! - VMMATE_WIC_GUARD=1 without VMMATE_WIC=1 (docs/designs/wic-guard-only.md): only our factory,
//!   which only screens headers (the crash guard) before Wine's slot, and Wine's BMP, ICO and DDS
//!   classes behind the same guard; every other class, decode, converter and
//!   `WICConvertBitmapSource` is Wine's.
//!
//! Switches as every vmmate module (`vmmate-modrt`): VMMATE_WINDOWSCODECS_WINE=* sends every
//! export to Wine, VMMATE_MODSTATS counts.

pub mod codec;
pub mod convert;
pub mod enc;
pub mod fmt;
pub mod meta;
pub mod oflow;
pub mod palette;
pub mod rect;

#[cfg(windows)]
mod com;

/// Whether an InprocServer32 value names Wine's own copy of this module (`windowscodecs_wine.dll`
/// in any directory, any case): what Wine's DllRegisterServer writes, `vmmate_modrt::comreg`
/// rewrites.
#[must_use]
pub fn is_wine_server(v: &str) -> bool {
    vmmate_modrt::comreg::front_value(v.trim(), "windowscodecs").is_some()
}

#[cfg(windows)]
mod imp {
    use core::ffi::c_void;
    use windows::Win32::Graphics::Imaging::IWICBitmapSource;
    use windows_core::{GUID, HRESULT, Interface};

    use crate::codec::Kind;
    use crate::com::{converter, factory, from_guid};
    use crate::fmt::clsid;

    /// DllMain: on process attach, when the harness switch VMMATE_MODSTATS names a directory, the
    /// level this process runs at goes to <dir>\windowscodecs-<face>-<pid>.level as one line
    /// "level=<name>" (com::level_name), so a run shows which code served it. Nothing reaches the
    /// app's stdout or stderr; without the switch nothing is written.
    ///
    /// # Safety
    /// DllMain's contract.
    pub unsafe fn attach(_h: *mut c_void, reason: u32, _r: *mut c_void) -> i32 {
        const DLL_PROCESS_ATTACH: u32 = 1;
        if reason == DLL_PROCESS_ATTACH
            && let Some(dir) = crate::WINDOWSCODECS.config().stats_dir.as_deref()
        {
            let name = crate::com::level_name(crate::com::level(), crate::com::multi::on());
            let path = format!(
                "{dir}\\windowscodecs-{}-{}.level",
                vmmate_modrt::FACE,
                std::process::id()
            );
            // best effort, as the modstats file: a missing or read-only directory loses only the line
            let _ = std::fs::write(path, format!("level={name}\n"));
        }
        1
    }

    /// # Safety
    /// DllGetClassObject's contract.
    pub unsafe fn get_class_object(
        cls: *const GUID,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Option<HRESULT> {
        match crate::com::level() {
            // neither switch: every class is Wine's
            crate::com::Level::Wine { .. } => None,
            // SAFETY: the caller's contract
            l => unsafe { get_class_object_at(cls, iid, out, l == crate::com::Level::GuardOnly) },
        }
    }

    /// get_class_object at the whole-module level or the guard-only level.
    ///
    /// # Safety
    /// DllGetClassObject's contract.
    pub(crate) unsafe fn get_class_object_at(
        cls: *const GUID,
        iid: *const GUID,
        out: *mut *mut c_void,
        guard_only: bool,
    ) -> Option<HRESULT> {
        if cls.is_null() || iid.is_null() || out.is_null() {
            return None;
        }
        // SAFETY: checked pointers from the caller
        let (raw, c) = unsafe { (&*cls, from_guid(&*cls)) };
        // the guard-only level serves the imaging factory and Wine's BMP, ICO and DDS decoder
        // classes behind the guard; every other class is Wine's
        if guard_only && c != clsid::IMAGING_FACTORY && c != clsid::IMAGING_FACTORY2 {
            // SAFETY: the caller's contract
            return unsafe { factory::wrap_class(raw, iid, out) };
        }
        factory::prepare();
        let kind = match c {
            x if x == clsid::IMAGING_FACTORY || x == clsid::IMAGING_FACTORY2 => None,
            x if x == clsid::PNG_DECODER => Some(Kind::Png),
            x if x == clsid::JPEG_DECODER => Some(Kind::Jpeg),
            x if x == clsid::BMP_DECODER => Some(Kind::Bmp),
            x if x == clsid::HEIF_DECODER && crate::codec::heif::has_hw() => Some(Kind::Heif),
            x if x == clsid::GIF_DECODER && crate::com::multi::on() => Some(Kind::Gif),
            x if x == clsid::ICO_DECODER && crate::com::multi::on() => Some(Kind::Ico),
            x if x == clsid::TIFF_DECODER && crate::com::multi::on() => Some(Kind::Tiff),
            x if crate::com::multi::on()
                && let Some(k) = crate::com::encoder::class(&x) =>
            {
                // SAFETY: checked pointers from the caller
                return Some(unsafe { crate::com::encoder::class_object(k, iid, out) });
            }
            x if crate::com::multi::on()
                && let Some(k) = crate::com::metadata::class(&x) =>
            {
                // SAFETY: checked pointers from the caller
                return Some(unsafe { crate::com::metadata::class_object(k, iid, out) });
            }
            // Wine's ICO (VMMATE_WIC2 off) and DDS classes behind the guard; any other is Wine's
            // SAFETY: the caller's contract
            _ => return unsafe { factory::wrap_class(raw, iid, out) },
        };
        let cf: windows::Win32::System::Com::IClassFactory = factory::ClassFactory { kind }.into();
        // SAFETY: QueryInterface into the caller's out-pointer
        Some(unsafe { cf.query(iid, out) })
    }

    /// Wine's registration, then the HEIF class's; metadata reader keys of earlier builds removed.
    ///
    /// # Safety
    /// DllRegisterServer's contract (none).
    pub unsafe fn register_server() -> Option<HRESULT> {
        // Wine's registration, its classes back on the front DLL (Wine registers its own
        // module's path): vmmate_modrt::comreg, shared by every front with COM classes
        let hr = HRESULT(crate::WINDOWSCODECS.register_server());
        if hr.is_err() {
            return Some(hr);
        }
        // below the whole module (kill switch, neither switch, guard-only: class objects other than
        // the guarded ones go to Wine's copy): Wine's registration only, our HEIF class out (Wine
        // would list a class its DllGetClassObject does not have); the media library is not loaded
        let full = crate::com::level() == crate::com::Level::Full;
        let ok = if full && crate::com::hw::heif_on() && crate::com::hw::heif_ready() {
            crate::com::reg::register()
        } else {
            crate::com::reg::unregister()
        };
        let ok = crate::com::reg::unregister_readers() && ok;
        Some(if ok {
            hr
        } else {
            windows::Win32::Foundation::E_FAIL
        })
    }

    /// Wine's unregistration, then the HEIF class's and the metadata readers' keys (ours only).
    ///
    /// # Safety
    /// DllUnregisterServer's contract (none).
    pub unsafe fn unregister_server() -> Option<HRESULT> {
        let hr = match crate::WINDOWSCODECS.wine_proc("DllUnregisterServer") {
            // SAFETY: Wine's export, no arguments
            Some(p) => unsafe {
                core::mem::transmute::<usize, unsafe extern "system" fn() -> HRESULT>(p)()
            },
            None => HRESULT(0),
        };
        let ok = crate::com::reg::unregister_readers();
        if !(crate::com::reg::unregister() && ok) && hr.is_ok() {
            return Some(windows::Win32::Foundation::E_FAIL);
        }
        Some(hr)
    }

    /// # Safety
    /// WICCreateImagingFactory_Proxy's contract.
    pub unsafe fn create_factory_proxy(_version: u32, out: *mut *mut c_void) -> Option<HRESULT> {
        if out.is_null() || matches!(crate::com::level(), crate::com::Level::Wine { .. }) {
            return None;
        }
        // SAFETY: the caller's out-pointer takes our new factory's reference
        unsafe { *out = factory::create() };
        Some(HRESULT(0))
    }

    /// # Safety
    /// WICConvertBitmapSource's contract.
    pub unsafe fn convert_bitmap_source(
        dst: *const GUID,
        src: *mut c_void,
        out: *mut *mut c_void,
    ) -> Option<HRESULT> {
        if dst.is_null()
            || src.is_null()
            || out.is_null()
            || crate::com::level() != crate::com::Level::Full
        {
            return None;
        }
        // SAFETY: the caller's source interface, borrowed for the call
        let s = unsafe { IWICBitmapSource::from_raw_borrowed(&src) }?;
        // SAFETY: checked pointer
        match converter::convert_source(unsafe { &*dst }, s) {
            Ok(c) => {
                // SAFETY: the caller's out-pointer takes our reference
                unsafe { *out = c.into_raw() };
                Some(HRESULT(0))
            }
            Err(_) => None,
        }
    }
}

#[cfg(windows)]
vmmate_modrt::exports! {
    module WINDOWSCODECS = "windowscodecs", attach imp::attach;
    fn DllGetClassObject(cls: *const windows_core::GUID, iid: *const windows_core::GUID, out: *mut *mut core::ffi::c_void)
        -> windows_core::HRESULT => imp::get_class_object;
    fn WICCreateImagingFactory_Proxy(version: u32, out: *mut *mut core::ffi::c_void) -> windows_core::HRESULT
        => imp::create_factory_proxy;
    fn DllRegisterServer() -> windows_core::HRESULT => imp::register_server;
    fn DllUnregisterServer() -> windows_core::HRESULT => imp::unregister_server;
    fn WICConvertBitmapSource(dst: *const windows_core::GUID, src: *mut core::ffi::c_void, out: *mut *mut core::ffi::c_void)
        -> windows_core::HRESULT => imp::convert_bitmap_source;
}
