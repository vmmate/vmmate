//! vmmate-ndrtl: the typelib marshalling rules for the VARTYPEs Wine's `dlls/rpcrt4/ndr_typelib.c`
//! does not handle, asked by that file's glue (engine/patches-lane, `VMMATE_NDRTL=1`) before it falls
//! back to Wine's own switch (docs/designs/com-install-compat.md).
//!
//! ndr_typelib.c turns an interface's ITypeInfo into MIDL /Oicf format strings (procedure and type),
//! the input of rpcrt4's stubless proxy and stub. Per parameter it needs: the type's memory size and
//! alignment, its type format string, whether a pointer to it must be dereferenced
//! (`FC_POINTER_DEREF`), and the parameter attributes and server allocation size for the parameter
//! passed directly or through one pointer. This crate answers those questions for the types it claims,
//! and only for a parameter itself; it declines the rest, so Wine keeps every type it already handles.
//!
//! Claimed today: `VT_LPWSTR` and `VT_LPSTR`, null-terminated strings (`[string] WCHAR*` and
//! `[string] char*`). The shapes are MIDL's for `[in, string] const WCHAR*` and
//! `[out, string] WCHAR**` (widl -Oicf emits the same bytes): a top-level string is a ref pointer
//! `FC_RP FC_SIMPLE_POINTER FC_C_WSTRING FC_PAD`; a string behind another pointer is a unique pointer
//! (`FC_UP`, may be NULL), and that outer pointer needs `FC_POINTER_DEREF`. A string by value must be
//! `[in]`: an `[out]`-only or returned string by value has no MIDL shape and is declined. A string inside
//! a struct or an array is not claimed: the glue asks only where ndr_typelib.c writes a parameter (its
//! top-level type, or the target of the parameter's own pointer), never from the struct, array or
//! memory-size paths, so members keep Wine's format string byte for byte.

/// VARTYPE values (oaidl.h).
pub const VT_LPSTR: u16 = 30;
pub const VT_LPWSTR: u16 = 31;

/// NDR format characters (MS-RPCE 2.2.4, ndrtypes.h).
pub const FC_RP: u8 = 0x11;
pub const FC_UP: u8 = 0x12;
pub const FC_SIMPLE_POINTER: u8 = 0x08;
pub const FC_POINTER_DEREF: u8 = 0x10;
pub const FC_C_CSTRING: u8 = 0x22;
pub const FC_C_WSTRING: u8 = 0x25;
pub const FC_PAD: u8 = 0x5c;

/// Oif parameter attributes (PARAM_ATTRIBUTES, ndr_typelib.c's names).
pub const MUST_SIZE: u16 = 0x0001;
pub const MUST_FREE: u16 = 0x0002;

/// The ABI version the glue checks (`vmmate_ndrtl_version`); a different value and the glue
/// leaves every type on Wine's path.
pub const ABI_VERSION: u32 = 2;

/// A parameter's direction bits (`param`'s `dir`, the C ABI's).
pub const DIR_IN: u32 = 1;
pub const DIR_OUT: u32 = 2;

/// A parameter's attributes beyond `IsIn`/`IsOut`/`IsReturn` (the glue adds those) and its server
/// allocation size in bytes (`ServerAllocSize`, before the glue's /8 encoding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Param {
    pub flags: u16,
    pub server_size: u16,
}

fn char_fc(vt: u16) -> Option<u8> {
    match vt {
        VT_LPWSTR => Some(FC_C_WSTRING),
        VT_LPSTR => Some(FC_C_CSTRING),
        _ => None,
    }
}

/// Whether this crate answers for `vt` (the glue's first question at every point).
#[must_use]
pub fn claims(vt: u16) -> bool {
    char_fc(vt).is_some()
}

/// (size, alignment) in memory, for a process with `ptr_size`-byte pointers (the server size of a
/// pointer to it).
#[must_use]
pub fn memsize(vt: u16, ptr_size: u32) -> Option<(u32, u32)> {
    char_fc(vt)?;
    matches!(ptr_size, 4 | 8).then_some((ptr_size, ptr_size))
}

/// The type format string of `vt` (position independent: no offsets). `toplevel`: the parameter
/// itself (`write_param_fs`), not the target of the parameter's pointer (`write_pointer_tfs`).
#[must_use]
pub fn tfs(vt: u16, toplevel: bool) -> Option<[u8; 4]> {
    let c = char_fc(vt)?;
    Some([
        if toplevel { FC_RP } else { FC_UP },
        FC_SIMPLE_POINTER,
        c,
        FC_PAD,
    ])
}

/// `write_pointer_tfs`: whether a pointer whose target is `vt` needs `FC_POINTER_DEREF` (the target is
/// itself a pointer).
#[must_use]
pub fn pointer_needs_deref(vt: u16) -> Option<bool> {
    claims(vt).then_some(true)
}

/// `get_param_info` (`by_pointer` false: the parameter is `vt`) and `get_param_pointer_info`
/// (`by_pointer` true: the parameter is a pointer to `vt`, e.g. `[out] LPWSTR*`), with the parameter's
/// direction `dir` (`DIR_IN` | `DIR_OUT`, ndr_typelib.c's `is_in` and `is_out`; neither for a return value). The type format
/// string the glue writes stays the parameter's own type: the string itself, or the outer pointer
/// (which then reaches the string with `FC_POINTER_DEREF`). A string by value that is not `[in]` is
/// declined: the stub would have no buffer to unmarshal an `[out]` string into (MIDL rejects it).
#[must_use]
pub fn param(vt: u16, by_pointer: bool, dir: u32, ptr_size: u32) -> Option<Param> {
    let (size, _) = memsize(vt, ptr_size)?;
    if !by_pointer && dir & DIR_IN == 0 {
        return None;
    }
    Some(if by_pointer {
        // the stub keeps the string pointer itself on its stack (FC_ALLOCED_ON_STACK)
        Param {
            flags: MUST_SIZE | MUST_FREE,
            server_size: u16::try_from(size).ok()?,
        }
    } else {
        Param {
            flags: MUST_SIZE | MUST_FREE,
            server_size: 0,
        }
    })
}

/// The C ABI rpcrt4's glue calls (GetProcAddress on vmmate_ndrtl.dll). Every function returns 1
/// when it answered and 0 when it declined (the glue then runs Wine's own code). The exports are
/// [`vmmate_modrt::exports!`]'s (build-module.py takes the module's table from them); none of them
/// declines to the module runtime: there is no Wine copy behind them.
pub mod abi {
    use super::{ABI_VERSION, param, pointer_needs_deref, tfs};

    /// `struct vmm_ndrtl_param` in the glue.
    #[repr(C)]
    pub struct NdrtlParam {
        pub flags: u16,
        pub server_size: u16,
    }

    vmmate_modrt::exports! {
        module NDRTL = "vmmate_ndrtl", abi "C";
        fn vmmate_ndrtl_version() -> u32 => version;
        fn vmmate_ndrtl_tfs(vt: u16, toplevel: i32, buf: *mut u8, cap: u32, len: *mut u32) -> i32 => write_tfs;
        fn vmmate_ndrtl_deref(vt: u16) -> i32 => deref;
        fn vmmate_ndrtl_param(vt: u16, by_pointer: i32, dir: u32, ptr_size: u32, out: *mut NdrtlParam) -> i32
            => write_param;
    }

    fn version() -> Option<u32> {
        Some(ABI_VERSION)
    }

    /// # Safety
    /// `buf` holds `cap` writable bytes; `len` is writable.
    unsafe fn write_tfs(
        vt: u16,
        toplevel: i32,
        buf: *mut u8,
        cap: u32,
        len: *mut u32,
    ) -> Option<i32> {
        let Some(b) = tfs(vt, toplevel != 0) else {
            return Some(0);
        };
        if buf.is_null() || len.is_null() || (cap as usize) < b.len() {
            return Some(0);
        }
        // SAFETY: buf has cap >= b.len() writable bytes and len is writable (checked above)
        unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr(), buf, b.len());
            len.write(b.len() as u32);
        }
        Some(1)
    }

    fn deref(vt: u16) -> Option<i32> {
        Some(i32::from(pointer_needs_deref(vt) == Some(true)))
    }

    /// # Safety
    /// `out` is writable.
    unsafe fn write_param(
        vt: u16,
        by_pointer: i32,
        dir: u32,
        ptr_size: u32,
        out: *mut NdrtlParam,
    ) -> Option<i32> {
        let Some(p) = param(vt, by_pointer != 0, dir, ptr_size) else {
            return Some(0);
        };
        if out.is_null() {
            return Some(0);
        }
        // SAFETY: out is a writable NdrtlParam (checked non-null; glue: a local)
        unsafe {
            out.write(NdrtlParam {
                flags: p.flags,
                server_size: p.server_size,
            })
        };
        Some(1)
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
mod win_tests;
