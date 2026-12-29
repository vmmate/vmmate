// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K2's served object queries (family OBJ, docs/designs/k2-handles.md §2.4), answered from the
//! wineserver's handle mirror (`crate::obj`) for live handles of this process; everything else
//! (other information classes, pseudo handles, handles the mirror does not cover, closed
//! values) goes to Wine's function, which asks the server. Written from the documented
//! contracts:
//! - `NtQueryObject(Handle, ObjectHandleFlagInformation, Buffer, Length, ReturnLength)`: the
//!   handle's attributes as two BOOLEANs, Inherit and ProtectFromClose. A buffer shorter than
//!   2 bytes is STATUS_INVALID_BUFFER_SIZE (Wine's answer, which the PE side expects);
//!   ReturnLength is zeroed first and set to 2 on success.
//! - `NtCompareObjects(First, Second)`: STATUS_SUCCESS when both handles name the same object,
//!   else STATUS_NOT_SAME_OBJECT.
//!
//! Both are side-effect free, so `VMMATE_NT_VERIFY=OBJ` runs Wine's function and compares.

use crate::abi::{NtStatus, STATUS_SUCCESS};
use crate::family::Family;
use crate::obj::layout::{ACCESS_INHERIT, ACCESS_PROTECT};
use crate::stats;
use crate::table::{Entry, F_COUNT, F_FALLBACK, F_VERIFY, Handler};

pub static QUERY_OBJECT: Entry = Entry::new(
    "NtQueryObject",
    Family::Obj,
    0,
    5,
    true,
    Handler(nt_query_object as *const ()),
);
pub static COMPARE_OBJECTS: Entry = Entry::new(
    "NtCompareObjects",
    Family::Obj,
    0,
    2,
    true,
    Handler(nt_compare_objects as *const ()),
);

pub const OBJECT_HANDLE_FLAG_INFORMATION: u32 = 4;
pub const STATUS_INVALID_BUFFER_SIZE: NtStatus = 0xc000_0206;
pub const STATUS_NOT_SAME_OBJECT: NtStatus = 0xc000_01ac;

type QueryFn = unsafe extern "C" fn(u64, u32, *mut u8, u32, *mut u32) -> NtStatus;
type CompareFn = unsafe extern "C" fn(u64, u64) -> NtStatus;

/// The two BOOLEANs, or None (Wine answers).
fn handle_flags(handle: u64) -> Option<[u8; 2]> {
    let e = crate::obj::live(handle as u32)?;
    Some([
        (e.access & ACCESS_INHERIT != 0) as u8,
        (e.access & ACCESS_PROTECT != 0) as u8,
    ])
}

/// # Safety
/// The caller's pointers, as Wine writes them.
unsafe fn query(
    handle: u64,
    class: u32,
    buf: *mut u8,
    len: u32,
    ret: *mut u32,
) -> Option<NtStatus> {
    if class != OBJECT_HANDLE_FLAG_INFORMATION {
        return None;
    }
    let flags = handle_flags(handle)?;
    crate::obj::count(crate::obj::ctr::QUERY);
    // SAFETY: caller contract (a bad pointer faults through Wine's syscall fault path).
    unsafe {
        if !ret.is_null() {
            *ret = 0;
        }
        if len < 2 {
            return Some(STATUS_INVALID_BUFFER_SIZE);
        }
        *buf = flags[0];
        *buf.add(1) = flags[1];
        if !ret.is_null() {
            *ret = 2;
        }
    }
    Some(STATUS_SUCCESS)
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_query_object(
    handle: u64,
    class: u32,
    buf: *mut u8,
    len: u32,
    ret: *mut u32,
) -> NtStatus {
    let e = &QUERY_OBJECT;
    let f = e.flags();
    if f & F_FALLBACK == 0 {
        if f & F_VERIFY != 0 && class == OBJECT_HANDLE_FLAG_INFORMATION && len >= 2 {
            let mut wb = [0u8; 2];
            let mut wl = 0u32;
            // SAFETY: local buffers; Wine's function of this signature.
            let ws = unsafe { e.wine::<QueryFn>()(handle, class, wb.as_mut_ptr(), 2, &mut wl) };
            let mut rb = [0u8; 2];
            let mut rl = 0u32;
            // SAFETY: local buffers.
            if let Some(rs) = unsafe { query(handle, class, rb.as_mut_ptr(), 2, &mut rl) }
                && (rs != ws || rb != wb || rl != wl)
            {
                e.verify_diff(format_args!(
                    "handle {handle:#x}: Wine {ws:#x} {wb:?} {wl}, Rust {rs:#x} {rb:?} {rl}"
                ));
            }
        }
        // SAFETY: same arguments.
        if let Some(s) = unsafe { query(handle, class, buf, len, ret) } {
            if f & F_COUNT != 0 {
                e.count(stats::RUST);
            }
            return s;
        }
    }
    if f & F_COUNT != 0 {
        e.count(stats::FALLBACK);
    }
    // SAFETY: installed entry, Wine's function of this signature.
    unsafe { e.wine::<QueryFn>()(handle, class, buf, len, ret) }
}

fn compare(first: u64, second: u64) -> Option<NtStatus> {
    // K5.7: the current process's pseudo handle against a handle, from this process's learned
    // object (crate::xproc)
    let (f, s) = (first as u32, second as u32);
    if f == crate::xproc::CURRENT_PROCESS || s == crate::xproc::CURRENT_PROCESS {
        let other = if f == crate::xproc::CURRENT_PROCESS {
            s
        } else {
            f
        };
        let same = crate::xproc::handle_is_self(other)?;
        crate::obj::count(crate::obj::ctr::QUERY);
        return Some(if same {
            STATUS_SUCCESS
        } else {
            STATUS_NOT_SAME_OBJECT
        });
    }
    let a = crate::obj::live(first as u32)?;
    let b = crate::obj::live(second as u32)?;
    // a handle this process made itself whose object the server has not placed yet carries no
    // identity unless its maker knew it (K5.4b): the server compares
    if a.obj == 0 || b.obj == 0 {
        return None;
    }
    crate::obj::count(crate::obj::ctr::QUERY);
    Some(if a.obj == b.obj {
        STATUS_SUCCESS
    } else {
        STATUS_NOT_SAME_OBJECT
    })
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_compare_objects(first: u64, second: u64) -> NtStatus {
    let e = &COMPARE_OBJECTS;
    let f = e.flags();
    if f & F_FALLBACK == 0
        && let Some(s) = compare(first, second)
    {
        if f & F_COUNT != 0 {
            e.count(stats::RUST);
        }
        if f & F_VERIFY != 0 {
            // SAFETY: Wine's function of this signature, no side effects.
            let w = unsafe { e.wine::<CompareFn>()(first, second) };
            if w != s {
                e.verify_diff(format_args!(
                    "{first:#x} {second:#x}: Wine {w:#x}, Rust {s:#x}"
                ));
            }
        }
        return s;
    }
    if f & F_COUNT != 0 {
        e.count(stats::FALLBACK);
    }
    // SAFETY: installed entry, Wine's function of this signature.
    unsafe { e.wine::<CompareFn>()(first, second) }
}
