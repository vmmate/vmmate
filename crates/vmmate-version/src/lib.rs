//! vmmate's version.dll: the module harness's toy module (docs/designs/wine-exit.md
//! §9; mapped by 6 of the 10 `bvs-apps` census runs). Rust serves the common path of
//! `GetFileVersionInfoSizeW/ExW`, `GetFileVersionInfoW/ExW` (a PE image's VS_VERSION_INFO
//! resource) and `VerQueryValueW` (a 32-bit version block); it declines (the call goes to Wine's
//! version.dll, `version_wine.dll`) for everything else: 16-bit blocks, NE/LE files, missing
//! files or resources, non-ASCII key comparisons, damaged blocks, CrossOver's hidden-builtin
//! switch. The ANSI exports, VerFindFile/VerInstallFile and VerLanguageName forward to Wine.
//!
//! Behaviour reference: Microsoft's documentation of the functions and of VS_VERSIONINFO /
//! String / StringFileInfo / Var layout, and Wine's version.dll to compare with (verify
//! mode, `VMMATE_VERSION_VERIFY=1`, compares every served call with Wine's answer).

use core::ffi::c_void;

pub mod tree;

vmmate_modrt::exports! {
    module VERSION = "version";
    fn GetFileVersionInfoSizeW(name: *const u16, handle: *mut u32) -> u32
        => imp::size_w, verify imp::verify_size_w;
    fn GetFileVersionInfoSizeExW(flags: u32, name: *const u16, handle: *mut u32) -> u32
        => imp::size_ex_w, verify imp::verify_size_ex_w_typed;
    fn GetFileVersionInfoW(name: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32
        => imp::info_w, verify imp::verify_info_w;
    fn GetFileVersionInfoExW(flags: u32, name: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32
        => imp::info_ex_w, verify imp::verify_info_ex_w_typed;
    fn VerQueryValueW(block: *const c_void, sub: *const u16, out: *mut *mut c_void, len: *mut u32) -> i32
        => imp::query_w, verify imp::verify_query_w;
}

/// FILE_VER_GET_LOCALISED: what the non-Ex functions pass.
const LOCALISED: u32 = 1;

mod imp {
    use super::{LOCALISED, sys, tree};
    use core::ffi::c_void;
    use vmmate_modrt::Verified;

    pub unsafe fn size_w(name: *const u16, handle: *mut u32) -> Option<u32> {
        // SAFETY: the caller's arguments.
        unsafe { size_ex_w(LOCALISED, name, handle) }
    }

    pub unsafe fn size_ex_w(flags: u32, name: *const u16, handle: *mut u32) -> Option<u32> {
        // SAFETY: the export's contract (a NUL-terminated name or null).
        let len = unsafe { sys::with_version_resource(flags, name, |res| res.len()) }?;
        if !handle.is_null() {
            // SAFETY: the caller's out pointer.
            unsafe { handle.write_unaligned(0) };
        }
        sys::set_last_error(0);
        // a 32-bit block: room for the ANSI copies the A calls make, and "FE2X"
        u32::try_from(len).ok()?.checked_mul(2)?.checked_add(4)
    }

    pub unsafe fn info_w(
        name: *const u16,
        handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> Option<i32> {
        // SAFETY: the caller's arguments.
        unsafe { info_ex_w(LOCALISED, name, handle, len, data) }
    }

    pub unsafe fn info_ex_w(
        flags: u32,
        name: *const u16,
        _handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> Option<i32> {
        if data.is_null() {
            return None;
        }
        // SAFETY: the export's contract: `data` holds `len` bytes.
        unsafe {
            sys::with_version_resource(flags, name, |res| {
                let n = res.len().min(len as usize);
                core::ptr::copy_nonoverlapping(res.as_ptr(), data.cast::<u8>(), n);
                // the 32-bit block's own length, then "FE2X" when it fits
                if n >= 2 {
                    let w = usize::from(u16::from_le_bytes([res[0], res[1]]));
                    if (len as usize) >= w + 4 {
                        core::ptr::copy_nonoverlapping(
                            b"FE2X".as_ptr(),
                            data.cast::<u8>().add(w),
                            4,
                        );
                    }
                }
            })
        }?;
        sys::set_last_error(0);
        Some(1)
    }

    pub unsafe fn query_w(
        block: *const c_void,
        sub: *const u16,
        out: *mut *mut c_void,
        len: *mut u32,
    ) -> Option<i32> {
        if block.is_null() || out.is_null() {
            return None;
        }
        // SAFETY: a version block from GetFileVersionInfo: its first word is its length.
        let b = unsafe { tree::block(block.cast()) }?;
        // SAFETY: a NUL-terminated wide string or null.
        let path = unsafe { tree::wstr(sub) };
        let v = tree::query(b, path)?;
        // SAFETY: the caller's out pointers; the value lies inside the block.
        unsafe {
            out.write_unaligned(block.cast::<u8>().add(v.offset).cast_mut().cast());
            if !len.is_null() {
                len.write_unaligned(u32::from(v.len));
            }
        }
        Some(1)
    }

    // ---- verify hooks: Wine's answer next to ours, on private out-variables ----

    type SizeW = unsafe extern "system" fn(*const u16, *mut u32) -> u32;
    type SizeExW = unsafe extern "system" fn(u32, *const u16, *mut u32) -> u32;
    type InfoW = unsafe extern "system" fn(*const u16, u32, u32, *mut c_void) -> i32;
    type InfoExW = unsafe extern "system" fn(u32, *const u16, u32, u32, *mut c_void) -> i32;
    type QueryW =
        unsafe extern "system" fn(*const c_void, *const u16, *mut *mut c_void, *mut u32) -> i32;

    pub unsafe fn verify_size_w(w: SizeW, name: *const u16, handle: *mut u32) -> Verified<u32> {
        // SAFETY: the caller's arguments.
        unsafe { verify_size_ex_w(|_, n, h| w(n, h), LOCALISED, name, handle) }
    }

    pub unsafe fn verify_size_ex_w(
        w: impl Fn(u32, *const u16, *mut u32) -> u32,
        flags: u32,
        name: *const u16,
        handle: *mut u32,
    ) -> Verified<u32> {
        let mut h = 0xdead_beef_u32;
        let wine = w(flags, name, &raw mut h);
        // SAFETY: the caller's arguments.
        match unsafe { size_ex_w(flags, name, handle) } {
            Some(r) if r == wine && h == 0 => Verified::Same(r),
            // Wine's value and Wine's handle out-value
            Some(_) => {
                if !handle.is_null() {
                    // SAFETY: the caller's out pointer.
                    unsafe { handle.write_unaligned(h) };
                }
                Verified::Differed(wine)
            }
            None => Verified::Declined(w(flags, name, handle)),
        }
    }

    pub unsafe fn verify_info_w(
        w: InfoW,
        name: *const u16,
        handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> Verified<i32> {
        // SAFETY: the caller's arguments.
        unsafe {
            verify_info_ex_w(
                |_, n, h, l, d| w(n, h, l, d),
                LOCALISED,
                name,
                handle,
                len,
                data,
            )
        }
    }

    pub unsafe fn verify_info_ex_w(
        w: impl Fn(u32, *const u16, u32, u32, *mut c_void) -> i32,
        flags: u32,
        name: *const u16,
        handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> Verified<i32> {
        if data.is_null() {
            return Verified::Declined(w(flags, name, handle, len, data));
        }
        // ours runs on a copy of the caller's buffer as it is now, Wine's on the buffer itself:
        // bytes neither writes stay what the caller had, in both
        // SAFETY: the caller's buffer of `len` bytes.
        let mut mine =
            unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len as usize) }.to_vec();
        // SAFETY: our own buffer of `len` bytes.
        match unsafe { info_ex_w(flags, name, handle, len, mine.as_mut_ptr().cast()) } {
            None => Verified::Declined(w(flags, name, handle, len, data)),
            Some(r) => {
                // Wine writes the caller's buffer itself: on a difference it is already Wine's
                let wr = w(flags, name, handle, len, data);
                // SAFETY: as above.
                let theirs =
                    unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len as usize) };
                if r == wr && theirs == mine.as_slice() {
                    Verified::Same(r)
                } else {
                    Verified::Differed(wr)
                }
            }
        }
    }

    pub unsafe fn verify_size_ex_w_typed(
        w: SizeExW,
        flags: u32,
        name: *const u16,
        handle: *mut u32,
    ) -> Verified<u32> {
        // SAFETY: the caller's arguments.
        unsafe { verify_size_ex_w(|f, n, h| w(f, n, h), flags, name, handle) }
    }

    pub unsafe fn verify_info_ex_w_typed(
        w: InfoExW,
        flags: u32,
        name: *const u16,
        handle: u32,
        len: u32,
        data: *mut c_void,
    ) -> Verified<i32> {
        // SAFETY: the caller's arguments.
        unsafe {
            verify_info_ex_w(
                |f, n, h, l, d| w(f, n, h, l, d),
                flags,
                name,
                handle,
                len,
                data,
            )
        }
    }

    pub unsafe fn verify_query_w(
        w: QueryW,
        block: *const c_void,
        sub: *const u16,
        out: *mut *mut c_void,
        len: *mut u32,
    ) -> Verified<i32> {
        let (mut p, mut l) = (core::ptr::null_mut(), 0u32);
        // SAFETY: the caller's arguments, our own out-variables.
        match unsafe { query_w(block, sub, &raw mut p, &raw mut l) } {
            // SAFETY: Wine's export with the caller's arguments.
            None => Verified::Declined(unsafe { w(block, sub, out, len) }),
            Some(r) => {
                let (mut wp, mut wl) = (core::ptr::null_mut(), 0u32);
                // SAFETY: as above.
                let wr = unsafe { w(block, sub, &raw mut wp, &raw mut wl) };
                let same = r == wr && p == wp && l == wl;
                // on a difference the caller gets Wine's pointer and length (the oracle)
                let (p, l) = if same { (p, l) } else { (wp, wl) };
                // SAFETY: the caller's out pointers (checked non-null by query_w for `out`).
                unsafe {
                    out.write_unaligned(p);
                    if !len.is_null() {
                        len.write_unaligned(l);
                    }
                }
                if same {
                    Verified::Same(r)
                } else {
                    Verified::Differed(wr)
                }
            }
        }
    }
}

#[cfg(windows)]
mod sys {
    use core::ffi::c_void;

    const LOAD_LIBRARY_AS_IMAGE_RESOURCE: u32 = 0x20;
    const RT_VERSION: usize = 16;
    const VS_VERSION_INFO: usize = 1;
    /// MAKELANGID(LANG_ENGLISH, SUBLANG_DEFAULT)
    const ENGLISH: u16 = 0x0409;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn FreeLibrary(m: *mut c_void) -> i32;
        fn FindResourceW(m: *mut c_void, name: *const u16, ty: *const u16) -> *mut c_void;
        fn FindResourceExW(
            m: *mut c_void,
            ty: *const u16,
            name: *const u16,
            lang: u16,
        ) -> *mut c_void;
        fn SizeofResource(m: *mut c_void, r: *mut c_void) -> u32;
        fn LoadResource(m: *mut c_void, r: *mut c_void) -> *mut c_void;
        fn LockResource(h: *mut c_void) -> *mut c_void;
        fn SetLastError(e: u32);
        fn GetEnvironmentVariableW(name: *const u16, buf: *mut u16, size: u32) -> u32;
    }

    pub fn set_last_error(e: u32) {
        // SAFETY: no pointers.
        unsafe { SetLastError(e) }
    }

    /// Runs `f` on the VS_VERSION_INFO resource of the PE file `name` (the English one first
    /// unless `flags` asks for the localised one, then any); None (decline) for no name, a file
    /// that is not a loadable PE image, no resource, or CrossOver's hidden-builtin switch.
    ///
    /// # Safety
    /// `name` is null or NUL-terminated.
    pub unsafe fn with_version_resource<R>(
        flags: u32,
        name: *const u16,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        // SAFETY: reading the first character of a NUL-terminated string.
        if name.is_null() || unsafe { *name } == 0 {
            return None;
        }
        // CW hack 25427 hides builtin DLLs' version resources when this is set: Wine's path
        let var: &[u16] = vmmate_modrt::wide!("CX_HIDE_BUILTIN_VERSION_RESOURCES");
        // SAFETY: a NUL-terminated name, no buffer.
        if unsafe { GetEnvironmentVariableW(var.as_ptr(), core::ptr::null_mut(), 0) } > 0 {
            return None;
        }
        // SAFETY: a NUL-terminated file name.
        let m =
            unsafe { LoadLibraryExW(name, core::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE) };
        if m.is_null() {
            return None;
        }
        let id = VS_VERSION_INFO as *const u16;
        let ty = RT_VERSION as *const u16;
        // SAFETY: a loaded resource module and integer resource ids (MAKEINTRESOURCE).
        let r = unsafe {
            let mut r = core::ptr::null_mut();
            if flags & super::LOCALISED == 0 {
                r = FindResourceExW(m, ty, id, ENGLISH);
            }
            if r.is_null() {
                r = FindResourceW(m, id, ty);
            }
            r
        };
        let out = (!r.is_null())
            .then(|| {
                // SAFETY: a found resource of that module, alive until FreeLibrary.
                unsafe {
                    let n = SizeofResource(m, r) as usize;
                    let p = LockResource(LoadResource(m, r));
                    (!p.is_null()).then(|| f(core::slice::from_raw_parts(p.cast::<u8>(), n)))
                }
            })
            .flatten();
        // SAFETY: the module we loaded.
        unsafe { FreeLibrary(m) };
        out
    }
}

#[cfg(not(windows))]
mod sys {
    pub fn set_last_error(_e: u32) {}
    /// # Safety
    /// None needed: host builds have no files to load (tests use `tree` directly).
    pub unsafe fn with_version_resource<R>(
        _flags: u32,
        _name: *const u16,
        _f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        None
    }
}
