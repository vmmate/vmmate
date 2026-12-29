//! vmmate's offreg.dll, the Offline Registry Library, in Rust.
//!
//! Office Click-to-Run builds its App-V virtual registry hives (`root\vreg\*.vreg.dat`,
//! `VirtualRegistry.dat`) through these exports; Wine has no offreg, and Microsoft's copy under
//! Wine wrote empty hives. Every export Microsoft's offreg.dll has (21, including
//! OROpenHiveByHandle and ORRenameKey) plus the newer ORStart/ORShutdown is served here. There is
//! no Wine copy behind them: scripts/build-module.py builds this module with `--no-fallback`
//! (the export table is this crate's own), every implementation returns `Some`, and a kill switch
//! (`VMMATE_OFFREG_WINE`) finds no Wine copy and so runs Rust anyway (vmmate-modrt's dispatch).
//!
//! Layers: `regf` (format), `sd` (descriptors), `hive` (the in-memory model), `read`/`write`
//! (regf parse and serialise; these five are vmmate-regf's, re-exported), `api` (handles and OR* semantics on safe types), and this file's
//! `imp` (raw pointer marshalling only).

#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "the exports are reached from Windows callers and the tests"
    )
)]

pub mod api;
// the format layers live in vmmate-regf (LGPL-2.1-or-later: vmmate-server links them too)
pub use vmmate_regf::{err, hive, read, regf, sd, write};

use core::ffi::c_void;

type Orhkey = *mut c_void;

vmmate_modrt::exports! {
    module OFFREG = "offreg";
    fn ORCreateHive(phk: *mut Orhkey) -> u32 => imp::create_hive;
    fn OROpenHive(path: *const u16, phk: *mut Orhkey) -> u32 => imp::open_hive;
    fn OROpenHiveByHandle(file: *mut c_void, phk: *mut Orhkey) -> u32 => imp::open_hive_by_handle;
    fn ORCloseHive(h: Orhkey) -> u32 => imp::close_hive;
    fn ORSaveHive(h: Orhkey, path: *const u16, os_major: u32, os_minor: u32) -> u32 => imp::save_hive;
    fn ORCreateKey(h: Orhkey, sub: *const u16, class: *const u16, options: u32, sd: *const c_void,
        phk: *mut Orhkey, disposition: *mut u32) -> u32 => imp::create_key;
    fn OROpenKey(h: Orhkey, sub: *const u16, phk: *mut Orhkey) -> u32 => imp::open_key;
    fn ORCloseKey(h: Orhkey) -> u32 => imp::close_key;
    fn ORDeleteKey(h: Orhkey, sub: *const u16) -> u32 => imp::delete_key;
    fn ORRenameKey(h: Orhkey, name: *const u16) -> u32 => imp::rename_key;
    fn OREnumKey(h: Orhkey, index: u32, name: *mut u16, cch_name: *mut u32, class: *mut u16,
        cch_class: *mut u32, last_write: *mut c_void) -> u32 => imp::enum_key;
    fn ORQueryInfoKey(h: Orhkey, class: *mut u16, cch_class: *mut u32, subkeys: *mut u32,
        max_subkey: *mut u32, max_class: *mut u32, values: *mut u32, max_value_name: *mut u32,
        max_value: *mut u32, sd_len: *mut u32, last_write: *mut c_void) -> u32 => imp::query_info;
    fn ORGetValue(h: Orhkey, sub: *const u16, name: *const u16, ty: *mut u32, data: *mut c_void,
        cb: *mut u32) -> u32 => imp::get_value;
    fn ORSetValue(h: Orhkey, name: *const u16, ty: u32, data: *const u8, cb: u32) -> u32 => imp::set_value;
    fn ORDeleteValue(h: Orhkey, name: *const u16) -> u32 => imp::delete_value;
    fn OREnumValue(h: Orhkey, index: u32, name: *mut u16, cch_name: *mut u32, ty: *mut u32,
        data: *mut u8, cb: *mut u32) -> u32 => imp::enum_value;
    fn ORGetKeySecurity(h: Orhkey, info: u32, sd: *mut c_void, cb: *mut u32) -> u32 => imp::get_key_security;
    fn ORSetKeySecurity(h: Orhkey, info: u32, sd: *const c_void) -> u32 => imp::set_key_security;
    fn ORGetVersion(major: *mut u32, minor: *mut u32) -> () => imp::get_version;
    fn ORGetVirtualFlags(h: Orhkey, flags: *mut u32) -> u32 => imp::get_virtual_flags;
    fn ORSetVirtualFlags(h: Orhkey, flags: u32) -> u32 => imp::set_virtual_flags;
    fn ORStart() -> u32 => imp::start;
    fn ORShutdown() -> u32 => imp::shutdown;
}

/// Raw pointer marshalling: every function takes the export's arguments as the caller passed
/// them and returns `Some` (no Wine copy to decline to).
#[allow(clippy::too_many_arguments, reason = "the exports' own signatures")]
#[allow(
    clippy::missing_safety_doc,
    reason = "each is its export's Windows contract, documented on the export"
)]
mod imp {
    use super::{Orhkey, api, err, sd};
    use core::ffi::c_void;

    /// Longest NUL-terminated string read from a caller (UTF-16 units): far above any registry
    /// path or value name, a guard against an unterminated buffer.
    const MAX_WSTR: usize = 1 << 20;

    /// A caller's NUL-terminated UTF-16 string (None for NULL or no terminator within reach).
    ///
    /// # Safety
    /// `p` is NULL or a readable NUL-terminated string.
    unsafe fn wstr(p: *const u16) -> Option<Vec<u16>> {
        if p.is_null() {
            return None;
        }
        let mut out = Vec::new();
        loop {
            // SAFETY: the caller's string, read unit by unit (no alignment assumed) up to and
            // excluding its terminator.
            let c = unsafe { p.add(out.len()).read_unaligned() };
            if c == 0 {
                return Some(out);
            }
            out.push(c);
            if out.len() >= MAX_WSTR {
                return None;
            }
        }
    }

    /// A string argument: NULL is the empty string; a string too long is an error.
    ///
    /// # Safety
    /// As [`wstr`].
    unsafe fn arg(p: *const u16) -> Result<Vec<u16>, u32> {
        if p.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: as this function.
        unsafe { wstr(p) }.ok_or(err::INVALID_PARAMETER)
    }

    fn handle(h: Orhkey) -> api::Handle {
        h as usize
    }

    /// # Safety
    /// `p` is NULL or writable.
    unsafe fn put<T>(p: *mut T, v: T) {
        if !p.is_null() {
            // SAFETY: the caller's out-parameter.
            unsafe { p.write_unaligned(v) };
        }
    }

    /// # Safety
    /// `p` is NULL or a writable FILETIME.
    unsafe fn put_filetime(p: *mut c_void, t: u64) {
        if !p.is_null() {
            // SAFETY: FILETIME is two DWORDs, low first; written without alignment assumptions.
            unsafe { (p as *mut [u32; 2]).write_unaligned([t as u32, (t >> 32) as u32]) };
        }
    }

    /// Copies `s` and a terminator into the caller's buffer of `*cch` units. On success `*cch`
    /// becomes the length without the terminator; when the buffer is too small, ERROR_MORE_DATA
    /// with `*cch` = the units needed including the terminator.
    ///
    /// # Safety
    /// `buf` is writable for `*cch` units; `cch` is valid.
    unsafe fn put_wstr(buf: *mut u16, cch: *mut u32, s: &[u16]) -> Result<(), u32> {
        // SAFETY: the caller's in/out count.
        let cap = unsafe { cch.read_unaligned() } as usize;
        let need = s.len() + 1;
        if buf.is_null() || cap < need {
            // SAFETY: as above.
            unsafe { cch.write_unaligned(u32::try_from(need).unwrap_or(u32::MAX)) };
            return Err(err::MORE_DATA);
        }
        // SAFETY: cap >= need units are writable.
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr().cast::<u8>(), buf.cast::<u8>(), s.len() * 2);
            buf.add(s.len()).write_unaligned(0);
            cch.write_unaligned(s.len() as u32);
        }
        Ok(())
    }

    /// Copies `d` into the caller's buffer of `*cb` bytes (`data` may be NULL: size query).
    ///
    /// # Safety
    /// `data` is NULL or writable for `*cb` bytes; `cb` is NULL or valid.
    unsafe fn put_data(data: *mut u8, cb: *mut u32, d: &[u8]) -> Result<(), u32> {
        let len = u32::try_from(d.len()).map_err(|_| err::MORE_DATA)?;
        if cb.is_null() {
            return if data.is_null() {
                Ok(())
            } else {
                Err(err::INVALID_PARAMETER)
            };
        }
        // SAFETY: the caller's in/out size.
        let cap = unsafe { cb.read_unaligned() };
        // SAFETY: as above.
        unsafe { cb.write_unaligned(len) };
        if data.is_null() {
            return Ok(());
        }
        if cap < len {
            return Err(err::MORE_DATA);
        }
        // SAFETY: cap >= len bytes are writable.
        unsafe { core::ptr::copy_nonoverlapping(d.as_ptr(), data, d.len()) };
        Ok(())
    }

    fn code(r: Result<(), u32>) -> Option<u32> {
        Some(r.err().unwrap_or(err::SUCCESS))
    }

    /// A SID at `p` from caller memory.
    ///
    /// # Safety
    /// `p` is NULL or a readable SID.
    unsafe fn read_sid(p: *const u8) -> Result<Option<Vec<u8>>, u32> {
        if p.is_null() {
            return Ok(None);
        }
        // SAFETY: a SID's fixed 8-byte header.
        let head = unsafe { core::slice::from_raw_parts(p, 8) };
        let n = usize::from(head[1]);
        if head[0] != 1 || n > 15 {
            return Err(err::INVALID_SECURITY_DESCR);
        }
        // SAFETY: the SID's full length, from its header.
        Ok(Some(
            unsafe { core::slice::from_raw_parts(p, 8 + 4 * n) }.to_vec(),
        ))
    }

    /// An ACL at `p` from caller memory (validated).
    ///
    /// # Safety
    /// `p` is NULL or a readable ACL.
    unsafe fn read_acl(p: *const u8) -> Result<Vec<u8>, u32> {
        if p.is_null() {
            return Ok(Vec::new()); // a NULL ACL
        }
        // SAFETY: an ACL's fixed 8-byte header.
        let head = unsafe { core::slice::from_raw_parts(p, 8) };
        let size = usize::from(u16::from_le_bytes([head[2], head[3]]));
        if size < 8 {
            return Err(err::INVALID_SECURITY_DESCR);
        }
        // SAFETY: the ACL's own size.
        let acl = unsafe { core::slice::from_raw_parts(p, size) };
        sd::acl_len(acl).ok_or(err::INVALID_SECURITY_DESCR)?;
        Ok(acl.to_vec())
    }

    /// A caller's descriptor, absolute or self-relative, taken apart and validated.
    ///
    /// # Safety
    /// `p` is a readable SECURITY_DESCRIPTOR (either form).
    pub(super) unsafe fn read_sd(p: *const c_void) -> Result<sd::Parts, u32> {
        let p = p as *const u8;
        // SAFETY: the 4-byte header common to both forms.
        let head = unsafe { core::slice::from_raw_parts(p, 4) };
        let control = u16::from_le_bytes([head[2], head[3]]);
        if head[0] != 1 {
            return Err(err::INVALID_SECURITY_DESCR);
        }
        if control & sd::SE_SELF_RELATIVE != 0 {
            // SAFETY: the self-relative header (5 DWORDs).
            let h = unsafe { core::slice::from_raw_parts(p, 20) };
            let off = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]) as usize;
            let mut end = 20usize;
            for (field, is_acl, present) in [
                (4, false, true),
                (8, false, true),
                (12, true, control & sd::SE_SACL_PRESENT != 0),
                (16, true, control & sd::SE_DACL_PRESENT != 0),
            ] {
                let o = off(field);
                if o == 0 || !present {
                    continue;
                }
                if !(20..0x0010_0000).contains(&o) {
                    return Err(err::INVALID_SECURITY_DESCR);
                }
                // SAFETY: a part of the caller's descriptor, at its offset.
                let len = unsafe {
                    if is_acl {
                        read_acl(p.add(o))?.len()
                    } else {
                        read_sid(p.add(o))?.map_or(0, |s| s.len())
                    }
                };
                end = end.max(o + len);
            }
            // SAFETY: every part lies within `end` bytes of the descriptor.
            let all = unsafe { core::slice::from_raw_parts(p, end) };
            return sd::parse(all).ok_or(err::INVALID_SECURITY_DESCR);
        }
        // absolute: Revision, Sbz1, Control, then four pointers at pointer alignment
        let ptr = size_of::<usize>();
        // SAFETY: the absolute descriptor's pointer fields.
        let field =
            |i: usize| unsafe { (p.add(ptr * (1 + i)) as *const *const u8).read_unaligned() };
        // SAFETY: the pointers the caller's descriptor holds.
        unsafe {
            let owner = read_sid(field(0))?;
            let group = read_sid(field(1))?;
            let sacl = if control & sd::SE_SACL_PRESENT != 0 {
                Some(read_acl(field(2))?)
            } else {
                None
            };
            let dacl = if control & sd::SE_DACL_PRESENT != 0 {
                Some(read_acl(field(3))?)
            } else {
                None
            };
            Ok(sd::Parts {
                control,
                owner,
                group,
                sacl,
                dacl,
            })
        }
    }

    fn io_error(e: &std::io::Error) -> u32 {
        // only ORSaveHive creates files; its page documents this code for a file that exists
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return err::ALREADY_EXISTS;
        }
        #[cfg(windows)]
        if let Some(c) = e.raw_os_error() {
            return c as u32;
        }
        match e.kind() {
            std::io::ErrorKind::NotFound => err::FILE_NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => err::ACCESS_DENIED,
            std::io::ErrorKind::OutOfMemory => err::NOT_ENOUGH_MEMORY,
            _ => err::READ_FAULT,
        }
    }

    /// The largest regf file: the base block and the most hbin data a hive can address.
    pub(crate) const MAX_HIVE_FILE: u64 = 4096 + 0x7fff_f000;

    /// A hive file's bytes, refused (ERROR_BADDB) past [`MAX_HIVE_FILE`] before anything is
    /// read, and read without aborting on OOM (ERROR_NOT_ENOUGH_MEMORY).
    pub(crate) fn read_hive_file(f: &std::fs::File) -> Result<Vec<u8>, u32> {
        use std::io::{Read, Seek};
        let len = f.metadata().map_err(|e| io_error(&e))?.len();
        if len > MAX_HIVE_FILE {
            return Err(err::BADDB);
        }
        let mut b = Vec::new();
        b.try_reserve_exact(usize::try_from(len).map_err(|_| err::NOT_ENOUGH_MEMORY)?)
            .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
        let mut r = f;
        r.seek(std::io::SeekFrom::Start(0))
            .map_err(|e| io_error(&e))?;
        // the file may grow after the stat: the cap holds for what is read
        r.take(MAX_HIVE_FILE + 1)
            .read_to_end(&mut b)
            .map_err(|e| io_error(&e))?;
        if b.len() as u64 > MAX_HIVE_FILE {
            return Err(err::BADDB);
        }
        Ok(b)
    }

    /// Removes the file just created through `f` after a failed write: by the handle on
    /// Windows (FileDispositionInfo), so a file another process put at the path in between is
    /// never deleted; by path on the host (tests only).
    fn discard_created(f: &std::fs::File, p: &std::path::Path) {
        #[cfg(windows)]
        {
            let _ = p;
            use std::os::windows::io::AsRawHandle;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetFileInformationByHandle(
                    h: *mut c_void,
                    class: i32,
                    info: *const c_void,
                    size: u32,
                ) -> i32;
            }
            const FILE_DISPOSITION_INFO: i32 = 4;
            let delete: u8 = 1; // FILE_DISPOSITION_INFO { BOOLEAN DeleteFile }
            // SAFETY: our own open handle (save_hive opens it with DELETE access) and the
            // 1-byte FILE_DISPOSITION_INFO.
            unsafe {
                SetFileInformationByHandle(
                    f.as_raw_handle(),
                    FILE_DISPOSITION_INFO,
                    (&raw const delete).cast(),
                    1,
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = f;
            let _ = std::fs::remove_file(p);
        }
    }

    fn path(w: &[u16]) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(w).into()
        }
        #[cfg(not(windows))]
        {
            String::from_utf16_lossy(w).into()
        }
    }

    unsafe fn out_handle(phk: *mut Orhkey, r: Result<api::Handle, u32>) -> Option<u32> {
        match r {
            Ok(h) => {
                // SAFETY: checked non-NULL by the caller of this helper.
                unsafe { phk.write_unaligned(h as Orhkey) };
                Some(err::SUCCESS)
            }
            Err(e) => Some(e),
        }
    }

    pub unsafe fn create_hive(phk: *mut Orhkey) -> Option<u32> {
        if phk.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: phk is non-NULL.
        unsafe { out_handle(phk, api::create_hive()) }
    }

    pub unsafe fn open_hive(p: *const u16, phk: *mut Orhkey) -> Option<u32> {
        if phk.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's path string.
        let Some(w) = (unsafe { wstr(p) }).filter(|w| !w.is_empty()) else {
            return Some(err::INVALID_PARAMETER);
        };
        let r = std::fs::File::open(path(&w))
            .map_err(|e| io_error(&e))
            .and_then(|f| read_hive_file(&f))
            .and_then(|b| api::open_hive_bytes(&b));
        // SAFETY: phk is non-NULL.
        unsafe { out_handle(phk, r) }
    }

    pub unsafe fn open_hive_by_handle(file: *mut c_void, phk: *mut Orhkey) -> Option<u32> {
        if phk.is_null() || file.is_null() || file as isize == -1 {
            return Some(err::INVALID_PARAMETER);
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            // SAFETY: the caller's open file handle; ManuallyDrop keeps it the caller's.
            let f = core::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(file) });
            let r = read_hive_file(&f).and_then(|b| api::open_hive_bytes(&b));
            // SAFETY: phk is non-NULL.
            unsafe { out_handle(phk, r) }
        }
        #[cfg(not(windows))]
        Some(err::INVALID_HANDLE)
    }

    pub unsafe fn close_hive(h: Orhkey) -> Option<u32> {
        Some(api::close_hive(handle(h)))
    }

    pub unsafe fn save_hive(h: Orhkey, p: *const u16, os_major: u32, os_minor: u32) -> Option<u32> {
        // SAFETY: the caller's path string.
        let Some(w) = (unsafe { wstr(p) }).filter(|w| !w.is_empty()) else {
            return Some(err::INVALID_PARAMETER);
        };
        let bytes = match api::save_hive(handle(h), os_major, os_minor) {
            Ok(b) => b,
            Err(e) => return Some(e),
        };
        let p = path(&w);
        // a new file only: ERROR_ALREADY_EXISTS when it exists (learn.microsoft.com, ORSaveHive)
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            o.access_mode(0x4000_0000 | 0x0001_0000); // GENERIC_WRITE | DELETE (discard_created)
        }
        let f = o.open(&p);
        let r = f.map_err(|e| io_error(&e)).and_then(|mut f| {
            use std::io::Write;
            f.write_all(&bytes).and_then(|()| f.flush()).map_err(|e| {
                discard_created(&f, &p);
                if e.raw_os_error().is_some() {
                    io_error(&e)
                } else {
                    err::WRITE_FAULT
                }
            })
        });
        code(r)
    }

    pub unsafe fn create_key(
        h: Orhkey,
        sub: *const u16,
        class: *const u16,
        options: u32,
        psd: *const c_void,
        phk: *mut Orhkey,
        disposition: *mut u32,
    ) -> Option<u32> {
        if phk.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's strings and descriptor.
        let (sub, class, parts) = unsafe {
            let sub = match arg(sub) {
                Ok(s) => s,
                Err(e) => return Some(e),
            };
            let class = match arg(class) {
                Ok(c) => c,
                Err(e) => return Some(e),
            };
            let parts = if psd.is_null() {
                None
            } else {
                match read_sd(psd) {
                    Ok(p) => Some(p),
                    Err(e) => return Some(e),
                }
            };
            (sub, class, parts)
        };
        match api::create_key(handle(h), &sub, Some(&class), options, parts.as_ref()) {
            Ok((k, d)) => {
                // SAFETY: the caller's out-parameters (phk non-NULL).
                unsafe {
                    phk.write_unaligned(k as Orhkey);
                    put(disposition, d);
                }
                Some(err::SUCCESS)
            }
            Err(e) => Some(e),
        }
    }

    pub unsafe fn open_key(h: Orhkey, sub: *const u16, phk: *mut Orhkey) -> Option<u32> {
        if phk.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's string.
        let sub = match unsafe { arg(sub) } {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        // SAFETY: phk is non-NULL.
        unsafe { out_handle(phk, api::open_key(handle(h), &sub)) }
    }

    pub unsafe fn close_key(h: Orhkey) -> Option<u32> {
        Some(api::close_key(handle(h)))
    }

    pub unsafe fn delete_key(h: Orhkey, sub: *const u16) -> Option<u32> {
        // SAFETY: the caller's string.
        match unsafe { arg(sub) } {
            Ok(s) => code(api::delete_key(handle(h), Some(&s))),
            Err(e) => Some(e),
        }
    }

    pub unsafe fn rename_key(h: Orhkey, name: *const u16) -> Option<u32> {
        // SAFETY: the caller's string.
        match unsafe { wstr(name) } {
            Some(s) => code(api::rename_key(handle(h), &s)),
            None => Some(err::INVALID_PARAMETER),
        }
    }

    pub unsafe fn enum_key(
        h: Orhkey,
        index: u32,
        name: *mut u16,
        cch_name: *mut u32,
        class: *mut u16,
        cch_class: *mut u32,
        last_write: *mut c_void,
    ) -> Option<u32> {
        if name.is_null() || cch_name.is_null() || (!class.is_null() && cch_class.is_null()) {
            return Some(err::INVALID_PARAMETER);
        }
        let (n, c, t) = match api::enum_key(handle(h), index) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's buffers and counts.
        unsafe {
            if let Err(e) = put_wstr(name, cch_name, &n) {
                return Some(e);
            }
            if !class.is_null() {
                if let Err(e) = put_wstr(class, cch_class, &c) {
                    return Some(e);
                }
            } else if !cch_class.is_null() {
                cch_class.write_unaligned(c.len() as u32);
            }
            put_filetime(last_write, t);
        }
        Some(err::SUCCESS)
    }

    pub unsafe fn query_info(
        h: Orhkey,
        class: *mut u16,
        cch_class: *mut u32,
        subkeys: *mut u32,
        max_subkey: *mut u32,
        max_class: *mut u32,
        values: *mut u32,
        max_value_name: *mut u32,
        max_value: *mut u32,
        sd_len: *mut u32,
        last_write: *mut c_void,
    ) -> Option<u32> {
        if !class.is_null() && cch_class.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        let (c, i) = match api::query_info(handle(h)) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's out-parameters, each NULL or writable.
        unsafe {
            let mut r = err::SUCCESS;
            if !class.is_null() {
                if let Err(e) = put_wstr(class, cch_class, &c) {
                    r = e;
                }
            } else if !cch_class.is_null() {
                cch_class.write_unaligned(c.len() as u32);
            }
            put(subkeys, i.subkeys);
            put(max_subkey, i.max_subkey_len);
            put(max_class, i.max_class_len);
            put(values, i.values);
            put(max_value_name, i.max_value_name_len);
            put(max_value, i.max_value_len);
            put(sd_len, i.sd_len);
            put_filetime(last_write, i.last_write);
            Some(r)
        }
    }

    pub unsafe fn get_value(
        h: Orhkey,
        sub: *const u16,
        name: *const u16,
        ty: *mut u32,
        data: *mut c_void,
        cb: *mut u32,
    ) -> Option<u32> {
        if !data.is_null() && cb.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's strings.
        let (sub, name) = match unsafe { (arg(sub), arg(name)) } {
            (Ok(s), Ok(n)) => (s, n),
            (Err(e), _) | (_, Err(e)) => return Some(e),
        };
        let (t, d) = match api::get_value(handle(h), &sub, &name) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's out-parameters.
        unsafe {
            put(ty, t);
            code(put_data(data as *mut u8, cb, &d))
        }
    }

    pub unsafe fn set_value(
        h: Orhkey,
        name: *const u16,
        ty: u32,
        data: *const u8,
        cb: u32,
    ) -> Option<u32> {
        if data.is_null() && cb != 0 {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's string.
        let name = match unsafe { arg(name) } {
            Ok(n) => n,
            Err(e) => return Some(e),
        };
        let d = if cb == 0 {
            &[][..]
        } else {
            // SAFETY: the caller's cb bytes of data.
            unsafe { core::slice::from_raw_parts(data, cb as usize) }
        };
        code(api::set_value(handle(h), &name, ty, d))
    }

    pub unsafe fn delete_value(h: Orhkey, name: *const u16) -> Option<u32> {
        // SAFETY: the caller's string.
        match unsafe { arg(name) } {
            Ok(n) => code(api::delete_value(handle(h), &n)),
            Err(e) => Some(e),
        }
    }

    pub unsafe fn enum_value(
        h: Orhkey,
        index: u32,
        name: *mut u16,
        cch_name: *mut u32,
        ty: *mut u32,
        data: *mut u8,
        cb: *mut u32,
    ) -> Option<u32> {
        if name.is_null() || cch_name.is_null() || (!data.is_null() && cb.is_null()) {
            return Some(err::INVALID_PARAMETER);
        }
        let (n, t, d) = match api::enum_value(handle(h), index) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's buffers and out-parameters.
        unsafe {
            if let Err(e) = put_wstr(name, cch_name, &n) {
                return Some(e);
            }
            put(ty, t);
            code(put_data(data, cb, &d))
        }
    }

    pub unsafe fn get_key_security(
        h: Orhkey,
        info: u32,
        psd: *mut c_void,
        cb: *mut u32,
    ) -> Option<u32> {
        if cb.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        let s = match api::get_security(handle(h), info) {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's size and buffer.
        unsafe {
            let cap = cb.read_unaligned() as usize;
            cb.write_unaligned(s.len() as u32);
            if psd.is_null() || cap < s.len() {
                return Some(err::INSUFFICIENT_BUFFER);
            }
            core::ptr::copy_nonoverlapping(s.as_ptr(), psd as *mut u8, s.len());
        }
        Some(err::SUCCESS)
    }

    pub unsafe fn set_key_security(h: Orhkey, info: u32, psd: *const c_void) -> Option<u32> {
        if psd.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        // SAFETY: the caller's descriptor.
        match unsafe { read_sd(psd) } {
            Ok(p) => code(api::set_security(handle(h), info, &p)),
            Err(e) => Some(e),
        }
    }

    pub unsafe fn get_version(major: *mut u32, minor: *mut u32) -> Option<()> {
        // Microsoft's offreg.dll reports 1.0
        // SAFETY: the caller's out-parameters.
        unsafe {
            put(major, 1);
            put(minor, 0);
        }
        Some(())
    }

    pub unsafe fn get_virtual_flags(h: Orhkey, flags: *mut u32) -> Option<u32> {
        if flags.is_null() {
            return Some(err::INVALID_PARAMETER);
        }
        match api::virtual_flags(handle(h)) {
            Ok(f) => {
                // SAFETY: flags is non-NULL.
                unsafe { flags.write_unaligned(f) };
                Some(err::SUCCESS)
            }
            Err(e) => Some(e),
        }
    }

    pub unsafe fn set_virtual_flags(h: Orhkey, flags: u32) -> Option<u32> {
        code(api::set_virtual_flags(handle(h), flags))
    }

    pub unsafe fn start() -> Option<u32> {
        Some(err::SUCCESS)
    }

    pub unsafe fn shutdown() -> Option<u32> {
        Some(err::SUCCESS)
    }
}

#[cfg(test)]
mod tests;
