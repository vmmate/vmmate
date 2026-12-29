//! The Windows side: the export advapi32's glue calls, and its tests under Wine.

use std::ffi::c_void;

use crate::{ABI_VERSION, reopen_access};

type Handle = *mut c_void;
type NtStatus = i32;

pub const STATUS_SUCCESS: NtStatus = 0;
pub const STATUS_ACCESS_DENIED: NtStatus = 0xC000_0022_u32 as i32;
pub const STATUS_PRIVILEGE_NOT_HELD: NtStatus = 0xC000_0061_u32 as i32;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: Handle,
    object_name: *mut UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtOpenKeyEx(
        key: *mut Handle,
        access: u32,
        attr: *const ObjectAttributes,
        options: u32,
    ) -> NtStatus;
    fn NtSetSecurityObject(handle: Handle, info: u32, sd: *const c_void) -> NtStatus;
    fn NtClose(handle: Handle) -> NtStatus;
}

vmmate_modrt::exports! {
    module MARTA = "vmmate_marta", abi "C";
    fn vmmate_marta_version() -> u32 => version;
    fn vmmate_marta_set_key_security(key: Handle, info: u32, sd: *const c_void) -> NtStatus => set_key_security;
}

fn version() -> Option<u32> {
    Some(ABI_VERSION)
}

/// Set `sd`'s parts named by `info` on the key behind `key` through a handle reopened with the
/// access they need. Returns the NTSTATUS of that set. When the reopen fails it returns the reopen's
/// status only if that is the access answer (STATUS_ACCESS_DENIED, or STATUS_PRIVILEGE_NOT_HELD for a
/// SACL), and otherwise the caller's original STATUS_ACCESS_DENIED: a handle that is not a key (type
/// mismatch) or a deleted key keeps the error the caller had. STATUS_ACCESS_DENIED unchanged when
/// `info` needs no access.
///
/// # Safety
/// `key` is a registry key handle of this process (or anything NtOpenKeyEx rejects); `sd` is a valid
/// security descriptor for NtSetSecurityObject.
unsafe fn set_key_security(key: Handle, info: u32, sd: *const c_void) -> Option<NtStatus> {
    let Some(access) = reopen_access(info) else {
        return Some(STATUS_ACCESS_DENIED);
    };
    let mut empty = [0u16; 1];
    let mut name = UnicodeString {
        length: 0,
        maximum_length: 2,
        buffer: empty.as_mut_ptr(),
    };
    let attr = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: key,
        object_name: &raw mut name,
        attributes: 0,
        security_descriptor: std::ptr::null_mut(),
        security_quality_of_service: std::ptr::null_mut(),
    };
    let mut reopened: Handle = std::ptr::null_mut();
    // SAFETY: attr and name live across the call; reopened is a writable local
    let st = unsafe { NtOpenKeyEx(&raw mut reopened, access, &raw const attr, 0) };
    if st != STATUS_SUCCESS {
        return Some(if st == STATUS_PRIVILEGE_NOT_HELD {
            st
        } else {
            STATUS_ACCESS_DENIED
        });
    }
    // SAFETY: reopened is the key handle just opened; sd is the caller's descriptor (contract)
    let st = unsafe { NtSetSecurityObject(reopened, info, sd) };
    // SAFETY: reopened is ours and closed once
    unsafe { NtClose(reopened) };
    Some(st)
}

#[cfg(test)]
mod tests;
