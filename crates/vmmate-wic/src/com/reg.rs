// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/regsvr.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
// - dlls/windowscodecs/info.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012 Dmitry Timoshkov
//! The HEIF decoder's registration (docs/designs/wic-rust.md §7 item 4): the keys
//! Windows' HEIF extension writes, in the layout Wine's windowscodecs reads (regsvr.c, info.c), so
//! `CoCreateInstance(CLSID_WICHeifDecoder)`, component info, the component enumerator and Wine's
//! CreateDecoderFromStream find the class.
//!
//! Written by our `DllRegisterServer` (after Wine's) and, for prefixes made before this module,
//! once per process: one registry read of the marker value, the writes only when it is missing
//! (marker last, so an interrupted write is redone; the values are fixed, so two processes writing
//! at once write the same thing). A failed write is ignored: our factory decodes HEIC without it.
//!
//! Removed by our `DllUnregisterServer` (after Wine's), and once per process when
//! the class is off (VMMATE_WIC_HEIF=0) or the engine's media library cannot decode HEIF: Wine's
//! component enumerator then lists no HEIF decoder, as a Wine without one. Only keys we wrote
//! (`Author` = vmmate) are removed. A prefix whose keys are current is not re-checked against the
//! media library (that would load it in every process); a library downgrade under a registered
//! prefix leaves the keys, and the class then declines (`codec::heif::has_hw`), as Wine does.
//!
//! The metadata readers Wine 9.0 does not register (Exif, GPS, App1, XMP) are not registered:
//! registry keys outlive the process, so a later process without VMMATE_WIC2 (or kill-switched,
//! running none of our code) would list classes Wine does not have. Under VMMATE_WIC2 they are
//! reached process-locally instead: as block readers of our frames, nested values, our factory's
//! CreateMetadataReaderFromContainer (factory.rs) and DllGetClassObject. Keys an earlier build
//! wrote are removed once per process and by DllRegisterServer.

use core::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICApp1MetadataReader, CLSID_WICExifMetadataReader, CLSID_WICGpsMetadataReader,
    CLSID_WICXMPMetadataReader,
};
use windows::Win32::System::Registry::{
    HKEY, KEY_WRITE, REG_BINARY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows_core::{GUID, PCWSTR};

/// Where class registrations go (as vmmate-media's DllRegisterServer, F-number in its comment):
/// the 32-bit DLL writes the 32-bit view's own key under WoW64.
#[cfg(target_arch = "x86")]
const ROOT: HKEY = windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
#[cfg(target_arch = "x86")]
const CLSID: &str = "Software\\Classes\\Wow6432Node\\CLSID";
#[cfg(not(target_arch = "x86"))]
const ROOT: HKEY = windows::Win32::System::Registry::HKEY_CLASSES_ROOT;
#[cfg(not(target_arch = "x86"))]
const CLSID: &str = "CLSID";

const HEIF_DECODER: &str = "{E9A4A80A-44FE-4DE4-8971-7150B10A5199}";
const CATID_DECODERS: &str = "{7ED96837-96F0-4812-B211-F13C24117ED3}";
/// Bumped when the values below change (then every prefix rewrites them once).
const MARKER: &str = "VmmateHeif";
const MARKER_VALUE: &str = "1";
/// Our `Author` value: what [`unregister`] checks before removing anything.
const AUTHOR: &str = "vmmate";
/// The front DLL apps load (Wine's own registration names this path on both views).
const SERVER: &str = "C:\\windows\\system32\\windowscodecs.dll";

/// `ftyp` + brand at offset 4 (codec::heif's brands, the ones Windows' extension matches).
const BRANDS: [&[u8; 4]; 10] = [
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs", b"mif1", b"msf1",
];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// An open key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a key this guard opened
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn create(path: &str) -> Option<Key> {
    let p = wide(path);
    let mut k = HKEY::default();
    // SAFETY: owned NUL-terminated path, out-pointer to a local
    let r = unsafe {
        RegCreateKeyExW(
            ROOT,
            PCWSTR(p.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut k,
            None,
        )
    };
    (r == ERROR_SUCCESS).then_some(Key(k))
}

fn set(k: &Key, name: Option<&str>, ty: REG_VALUE_TYPE, data: &[u8]) -> bool {
    let n = name.map(wide);
    let np = n.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    // SAFETY: an open key, owned name and data
    unsafe { RegSetValueExW(k.0, np, None, ty, Some(data)) == ERROR_SUCCESS }
}

fn set_str(k: &Key, name: Option<&str>, v: &str) -> bool {
    let w = wide(v);
    let b: Vec<u8> = w.iter().flat_map(|c| c.to_le_bytes()).collect();
    set(k, name, REG_SZ, &b)
}

fn set_dword(k: &Key, name: &str, v: u32) -> bool {
    set(k, Some(name), REG_DWORD, &v.to_le_bytes())
}

/// The string value `name` of class `class`'s key, if it is a short string.
fn value(class: &str, name: &str) -> Option<String> {
    let sub = wide(&format!("{CLSID}\\{class}"));
    let name = wide(name);
    let mut buf = [0u16; 16];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: owned strings, a local buffer of `len` bytes
    let r = unsafe {
        RegGetValueW(
            ROOT,
            PCWSTR(sub.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut len),
        )
    };
    let n = (len as usize / 2).min(buf.len());
    (r == ERROR_SUCCESS).then(|| {
        String::from_utf16_lossy(&buf[..n])
            .trim_end_matches('\0')
            .to_owned()
    })
}

/// Whether the marker says the keys are current.
fn current() -> bool {
    value(HEIF_DECODER, MARKER).as_deref() == Some(MARKER_VALUE)
}

/// Whether the class's key is one we wrote (`Author`, the second value written).
fn ours() -> bool {
    value(HEIF_DECODER, "Author").as_deref() == Some(AUTHOR)
}

/// Writes every key and value; true when all were written.
pub fn register() -> bool {
    let base = format!("{CLSID}\\{HEIF_DECODER}");
    let Some(k) = create(&base) else {
        return false;
    };
    let mut ok = set_str(&k, None, "WIC HEIF Decoder")
        && set_str(&k, Some("Author"), AUTHOR)
        && set_str(&k, Some("FriendlyName"), "HEIF Decoder")
        && set_str(&k, Some("Vendor"), "{F0E749CA-EDEF-4589-A73A-EE0E626A2A2B}")
        && set_str(
            &k,
            Some("ContainerFormat"),
            "{E1E62521-6787-405B-A339-500715B5763F}",
        )
        && set_str(&k, Some("Version"), "1.0.0.0")
        && set_str(&k, Some("SpecVersion"), "1.0.0.0")
        && set_str(&k, Some("MimeTypes"), "image/heic,image/heif")
        && set_str(&k, Some("FileExtensions"), ".heic,.heif,.hif")
        && set_dword(&k, "SupportAnimation", 0)
        && set_dword(&k, "SupportChromakey", 0)
        && set_dword(&k, "SupportLossless", 0)
        && set_dword(&k, "SupportMultiframe", 0);
    ok = ok
        && create(&format!("{base}\\InprocServer32")).is_some_and(|s| {
            set_str(&s, None, SERVER) && set_str(&s, Some("ThreadingModel"), "Both")
        });
    // the native formats: 32bppBGR, 32bppBGRA
    for pf in [
        "{6FDDC324-4E03-4BFE-B185-3D77768DC90E}",
        "{6FDDC324-4E03-4BFE-B185-3D77768DC90F}",
    ] {
        ok = ok && create(&format!("{base}\\Formats\\{pf}")).is_some();
    }
    for (i, brand) in BRANDS.iter().enumerate() {
        let mut pat = *b"ftyp____";
        pat[4..].copy_from_slice(*brand);
        ok = ok
            && create(&format!("{base}\\Patterns\\{i}")).is_some_and(|p| {
                set_dword(&p, "Position", 4)
                    && set_dword(&p, "Length", 8)
                    && set(&p, Some("Pattern"), REG_BINARY, &pat)
                    && set(&p, Some("Mask"), REG_BINARY, &[0xff; 8])
                    && set_dword(&p, "EndOfStream", 0)
            });
    }
    ok = ok
        && create(&format!(
            "{CLSID}\\{CATID_DECODERS}\\Instance\\{HEIF_DECODER}"
        ))
        .is_some_and(|i| {
            set_str(&i, Some("CLSID"), HEIF_DECODER)
                && set_str(&i, Some("FriendlyName"), "HEIF Decoder")
        });
    // last: only a complete registration is marked current
    ok && set_str(&k, Some(MARKER), MARKER_VALUE)
}

/// Removes the keys [`register`] writes, when they are ours; true when none of ours are left.
pub fn unregister() -> bool {
    if !ours() {
        return true;
    }
    // the category instance first: Wine's enumerator reads it, the class key is what `ours` reads
    let a = del(&format!(
        "{CLSID}\\{CATID_DECODERS}\\Instance\\{HEIF_DECODER}"
    ));
    a && del(&format!("{CLSID}\\{HEIF_DECODER}"))
}

/// Deletes `path` under our root; true when it is gone.
fn del(path: &str) -> bool {
    let p = wide(path);
    // SAFETY: owned NUL-terminated path under our root
    let r = unsafe { RegDeleteTreeW(ROOT, PCWSTR(p.as_ptr())) };
    r == ERROR_SUCCESS || r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
}

/// Once per process: with the class on, the keys unless the marker says they are there (and only
/// when `ready`, the media library check, says the class can decode); with it off, our keys gone.
pub fn ensure(on: bool, ready: impl FnOnce() -> bool) {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        if !on {
            let _ = unregister();
        } else if !current() {
            if ready() {
                let _ = register();
            } else {
                let _ = unregister();
            }
        }
    });
}

/// The metadata reader category (Wine's CATID_WICMetadataReader).
const CATID_READERS: &str = "{05AF94D8-7174-4CD2-BE4A-4124B80EE4B8}";
/// The metadata readers earlier builds registered; none is registered now.
const READERS: [GUID; 4] = [
    CLSID_WICExifMetadataReader,
    CLSID_WICGpsMetadataReader,
    CLSID_WICApp1MetadataReader,
    CLSID_WICXMPMetadataReader,
];

/// `{XXXXXXXX-…}`, as StringFromGUID2 writes it (windows-core's Debug is the unbraced form).
fn braced(g: &GUID) -> String {
    format!("{{{g:?}}}")
}

/// Removes the metadata readers' keys that are ours; true when none of ours are left.
pub fn unregister_readers() -> bool {
    READERS.iter().all(|r| {
        let id = braced(r);
        value(&id, "Author").as_deref() != Some(AUTHOR)
            || (del(&format!("{CLSID}\\{CATID_READERS}\\Instance\\{id}"))
                && del(&format!("{CLSID}\\{id}")))
    })
}

/// Once per process: keys an earlier build wrote for the metadata readers removed (Wine's
/// enumerator and factory must list exactly Wine's readers in every process).
pub fn ensure_readers() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let _ = unregister_readers();
    });
}
