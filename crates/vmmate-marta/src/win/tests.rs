//! Under Wine (scripts/wine-tests.py): Chromium's CreateClientStateMedium sequence, the WoW64 view,
//! and that the reopen grants nothing the key's descriptor does not.

use std::ffi::c_void;

use super::*;
use crate::{DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};

const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const KEY_WRITE: u32 = 0x0002_0006;
const KEY_ALL_ACCESS: u32 = 0x000f_003f;
const KEY_WOW64_32KEY: u32 = 0x0200;
const READ_CONTROL: u32 = 0x0002_0000;
const DELETE: u32 = 0x0001_0000;
const KEY_CREATE_LINK: u32 = 0x0020;
const REG_OPTION_CREATE_LINK: u32 = 0x2;
const REG_OPTION_OPEN_LINK: u32 = 0x8;
const REG_LINK: u32 = 6;
const SDDL_REVISION_1: u32 = 1;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegCreateKeyExW(
        key: isize,
        sub: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        sam: u32,
        sa: *const c_void,
        out: *mut Handle,
        disposition: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, out: *mut Handle) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
    fn RegDeleteTreeW(key: isize, sub: *const u16) -> i32;
    fn RegSetValueExW(
        key: Handle,
        name: *const u16,
        reserved: u32,
        kind: u32,
        data: *const u8,
        len: u32,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        s: *const u16,
        rev: u32,
        sd: *mut *mut c_void,
        len: *mut u32,
    ) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        sd: *const c_void,
        rev: u32,
        info: u32,
        out: *mut *mut u16,
        len: *mut u32,
    ) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySecurityObject(
        h: Handle,
        info: u32,
        sd: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> NtStatus;
    fn NtDeleteKey(key: Handle) -> NtStatus;
    fn RtlFormatCurrentUserKeyPath(path: *mut UnicodeString) -> NtStatus;
    fn RtlFreeUnicodeString(s: *mut UnicodeString);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(p: *mut c_void) -> *mut c_void;
    fn CreateEventW(sa: *const c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct Sd(*mut c_void);
impl Sd {
    fn new(sddl: &str) -> Sd {
        let mut sd = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated string and out pointer
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w(sddl).as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                std::ptr::null_mut(),
            )
        };
        assert!(ok != 0, "sddl {sddl}");
        Sd(sd)
    }
}
impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertString..., freed once
        unsafe { LocalFree(self.0) };
    }
}

fn create(path: &str, sam: u32) -> Handle {
    create_with(path, 0, sam)
}

fn create_with(path: &str, options: u32, sam: u32) -> Handle {
    let mut h = std::ptr::null_mut();
    // SAFETY: valid strings, out pointer, optional attributes
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w(path).as_ptr(),
            0,
            std::ptr::null(),
            options,
            sam,
            std::ptr::null(),
            &raw mut h,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(r, 0, "create {path}");
    h
}

fn dacl_string(path: &str, sam: u32) -> String {
    let h = open(path, 0, READ_CONTROL | sam);
    let mut buf = vec![0u8; 4096];
    let mut needed = 0;
    // SAFETY: buf is 4096 writable bytes
    let st = unsafe {
        NtQuerySecurityObject(
            h,
            DACL_SECURITY_INFORMATION,
            buf.as_mut_ptr().cast(),
            4096,
            &raw mut needed,
        )
    };
    assert_eq!(st, STATUS_SUCCESS);
    let mut s = std::ptr::null_mut();
    // SAFETY: buf holds a descriptor; out pointer local
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            buf.as_ptr().cast(),
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut s,
            std::ptr::null_mut(),
        )
    };
    assert!(ok != 0);
    // SAFETY: s is a NUL-terminated string from the call above
    let out = unsafe {
        let mut n = 0;
        while *s.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(s, n))
    };
    // SAFETY: freed once
    unsafe {
        LocalFree(s.cast());
        RegCloseKey(h);
    }
    out
}

fn open(path: &str, options: u32, sam: u32) -> Handle {
    let mut h = std::ptr::null_mut();
    // SAFETY: valid string and out pointer
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w(path).as_ptr(),
            options,
            sam,
            &raw mut h,
        )
    };
    assert_eq!(r, 0, "open {path}");
    h
}

fn delete(path: &str) {
    // SAFETY: valid string
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w(path).as_ptr()) };
}

#[test]
fn client_state_medium_sequence() {
    let path = "Software\\vmmate-marta-test\\ClientStateMedium";
    delete("Software\\vmmate-marta-test");
    let key = create(path, KEY_WRITE);
    let sd = Sd::new("D:(A;OICIIO;KRKW;;;IU)(A;OICI;KA;;;WD)");
    // the handle has no WRITE_DAC: the direct set fails, as on Windows' kernel
    // SAFETY: key is a key handle, sd a descriptor
    let r = unsafe { NtSetSecurityObject(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_ACCESS_DENIED);
    // SAFETY: as above
    let r = unsafe { vmmate_marta_set_key_security(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_SUCCESS);
    let d = dacl_string(path, 0);
    assert!(d.contains(";;;IU)"), "{d}");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };
    delete("Software\\vmmate-marta-test");
}

#[test]
fn nothing_to_set_is_not_reopened() {
    let path = "Software\\vmmate-marta-test3";
    delete(path);
    let key = create(path, KEY_WRITE);
    let sd = Sd::new("D:(A;;KA;;;WD)");
    // SAFETY: key handle, descriptor
    let r = unsafe { vmmate_marta_set_key_security(key, 0, sd.0) };
    assert_eq!(r, STATUS_ACCESS_DENIED);
    let none = std::ptr::null_mut();
    // SAFETY: an invalid handle is rejected by the reopen (no write anywhere); the caller keeps its error
    let r = unsafe { vmmate_marta_set_key_security(none, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_ACCESS_DENIED, "{r:#x}");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };
    delete(path);
}

/// A key whose own descriptor gives the caller no WRITE_DAC: the reopen is refused by the server's
/// access check, so the call still fails (nothing granted beyond what an open would get).
#[test]
fn the_reopen_grants_nothing_the_descriptor_does_not() {
    let path = "Software\\vmmate-marta-test2";
    delete(path);
    // owner SYSTEM, group SYSTEM, everyone may read and write values only (set after the create:
    // Wine's create ignores a descriptor for registry keys, and the creator would own the key)
    let locked = Sd::new("O:SYG:SYD:P(A;;KRKW;;;WD)");
    let full = create(path, KEY_ALL_ACCESS);
    // SAFETY: full has WRITE_DAC | WRITE_OWNER; locked is a descriptor
    let st = unsafe {
        NtSetSecurityObject(
            full,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            locked.0,
        )
    };
    assert_eq!(st, STATUS_SUCCESS);
    // SAFETY: closed once
    unsafe { RegCloseKey(full) };
    let key = create(path, KEY_WRITE);
    let sd = Sd::new("D:(A;;KA;;;WD)");
    // SAFETY: key handle, descriptor
    let st = unsafe { vmmate_marta_set_key_security(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(st, STATUS_ACCESS_DENIED, "{st:#x}");
    // and the key's descriptor is unchanged
    assert_eq!(dacl_string(path, 0), "D:P(A;;CCDCLCSWRPRC;;;WD)");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };
    delete(path);
}

/// A 32-bit view handle (what Chromium's Wow6432(KEY_WRITE) opens) gets its own key's DACL set, not
/// that of a redirect.
#[test]
fn wow64_view_handle_keeps_its_key() {
    let path = "Software\\vmmate-marta-test4";
    delete(path);
    let key = create(path, KEY_WRITE | KEY_WOW64_32KEY);
    let sd = Sd::new("D:(A;;KA;;;WD)(A;;KR;;;IU)");
    // SAFETY: key handle, descriptor
    let r = unsafe { vmmate_marta_set_key_security(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_SUCCESS);
    let d = dacl_string(path, KEY_WOW64_32KEY);
    assert!(d.contains(";;;IU)"), "{d}");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };
    delete(path);
}

/// A handle that is not a key (the reopen fails with a type mismatch) and a deleted key (KEY_DELETED)
/// keep the caller's original STATUS_ACCESS_DENIED: only the access answer of the reopen is reported.
#[test]
fn a_failed_reopen_keeps_access_denied() {
    let sd = Sd::new("D:(A;;KA;;;WD)");
    // SAFETY: an anonymous event
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    assert!(!event.is_null());
    // SAFETY: an event handle (NtOpenKeyEx rejects it as the root), a descriptor
    let r = unsafe { vmmate_marta_set_key_security(event, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_ACCESS_DENIED, "{r:#x}");
    // SAFETY: closed once
    unsafe { CloseHandle(event) };

    let path = "Software\\vmmate-marta-test6";
    delete(path);
    let key = create(path, KEY_WRITE);
    delete(path);
    // SAFETY: a handle to a deleted key, a descriptor
    let r = unsafe { vmmate_marta_set_key_security(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_ACCESS_DENIED, "{r:#x}");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };
}

/// Deletes the symbolic link key `path` itself (RegDeleteTree would follow it), if it exists.
fn delete_link(path: &str) {
    let mut h = std::ptr::null_mut();
    // SAFETY: valid string and out pointer
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w(path).as_ptr(),
            REG_OPTION_OPEN_LINK,
            DELETE,
            &raw mut h,
        )
    };
    if r == 0 {
        // SAFETY: h is the link key, opened with DELETE; closed once
        unsafe {
            assert_eq!(NtDeleteKey(h), STATUS_SUCCESS);
            RegCloseKey(h);
        }
    }
}

/// A handle to a symbolic link key (opened with REG_OPTION_OPEN_LINK): the reopen relative to it with
/// an empty name lands on the link itself, not on its target, so the DACL is set on the key the caller
/// holds and the target is unchanged.
#[test]
fn a_link_handle_sets_the_link_not_its_target() {
    let base = "Software\\vmmate-marta-test5";
    let (target, link) = (format!("{base}\\target"), format!("{base}\\link"));
    delete_link(&link);
    delete(base);
    // SAFETY: closed once
    unsafe { RegCloseKey(create(&target, KEY_WRITE)) };
    let before = dacl_string(&target, 0);

    let mut user = UnicodeString {
        length: 0,
        maximum_length: 0,
        buffer: std::ptr::null_mut(),
    };
    // SAFETY: an out UNICODE_STRING, freed below
    let st = unsafe { RtlFormatCurrentUserKeyPath(&raw mut user) };
    assert_eq!(st, STATUS_SUCCESS);
    // SAFETY: user holds length bytes of UTF-16 from the call above
    let mut nt: Vec<u16> =
        unsafe { std::slice::from_raw_parts(user.buffer, usize::from(user.length) / 2).to_vec() };
    // SAFETY: allocated by RtlFormatCurrentUserKeyPath, freed once
    unsafe { RtlFreeUnicodeString(&raw mut user) };
    nt.extend(format!("\\{target}").encode_utf16());
    let h = create_with(
        &link,
        REG_OPTION_CREATE_LINK,
        KEY_ALL_ACCESS | KEY_CREATE_LINK,
    );
    let name = w("SymbolicLinkValue");
    // SAFETY: a REG_LINK value of nt.len() UTF-16 units (no terminator)
    let r = unsafe {
        RegSetValueExW(
            h,
            name.as_ptr(),
            0,
            REG_LINK,
            nt.as_ptr().cast(),
            (nt.len() * 2) as u32,
        )
    };
    assert_eq!(r, 0);
    // SAFETY: closed once
    unsafe { RegCloseKey(h) };

    let key = open(&link, REG_OPTION_OPEN_LINK, KEY_WRITE);
    let sd = Sd::new("D:(A;;KA;;;WD)(A;;KR;;;IU)");
    // SAFETY: the link's key handle, a descriptor
    let r = unsafe { vmmate_marta_set_key_security(key, DACL_SECURITY_INFORMATION, sd.0) };
    assert_eq!(r, STATUS_SUCCESS, "{r:#x}");
    // SAFETY: closed once
    unsafe { RegCloseKey(key) };

    let on_link = open(&link, REG_OPTION_OPEN_LINK, READ_CONTROL);
    let mut buf = vec![0u8; 4096];
    let mut needed = 0;
    // SAFETY: buf is 4096 writable bytes
    let st = unsafe {
        NtQuerySecurityObject(
            on_link,
            DACL_SECURITY_INFORMATION,
            buf.as_mut_ptr().cast(),
            4096,
            &raw mut needed,
        )
    };
    assert_eq!(st, STATUS_SUCCESS);
    // SAFETY: closed once
    unsafe { RegCloseKey(on_link) };
    let mut s = std::ptr::null_mut();
    // SAFETY: buf holds a descriptor; out pointer local
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            buf.as_ptr().cast(),
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut s,
            std::ptr::null_mut(),
        )
    };
    assert!(ok != 0);
    // SAFETY: s is a NUL-terminated string from the call above, freed once
    let link_dacl = unsafe {
        let mut n = 0;
        while *s.add(n) != 0 {
            n += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s.cast());
        out
    };
    assert!(link_dacl.contains(";;;IU)"), "{link_dacl}");
    assert_eq!(dacl_string(&target, 0), before, "the target's DACL changed");
    delete_link(&link);
    delete(base);
}
