// SPDX-License-Identifier: LGPL-2.1-or-later
//! The deep copy: one record is Wine's params struct for the command, then every pointee, each
//! 8-aligned, with the pointers in the copy rewritten to point at the copied pointees.
//!
//! Two walks over the same descriptors: [`Size`] reads the app's memory and sums what the record needs
//! (and finds an unknown pNext member before anything is written); [`Copy`] then copies into exactly that
//! much space, reading every pointer and count from the copy it has just made, so each app value is read
//! once per walk and a value changed in between can only make the copy fail ([`Reason::Changed`]),
//! never overrun the space.

use crate::cmds::{STRUCTS, STYPES};
use crate::desc::{Count, Ptr, Reason, What};
use core::ptr;

/// pNext chain members followed per chain.
pub const MAX_CHAIN: usize = 64;
/// Struct nesting followed through pointers.
pub const MAX_DEPTH: u32 = 8;
/// The biggest record (params and pointees): 16 MiB.
pub const MAX_RECORD: usize = 16 << 20;
/// The longest string copied (debug labels), NUL included.
pub const MAX_STR: usize = 64 << 10;
/// The record header: u32 unix call id, u32 length (header included, a multiple of 8).
pub const REC_HDR: usize = 8;

pub const fn round8(n: usize) -> usize {
    (n + 7) & !7
}

/// Where the walk puts pointees.
trait Place {
    /// Places `len` bytes from `src`; returns where the bytes now live (the walk reads nested
    /// pointers and counts there).
    unsafe fn place(&mut self, src: *const u8, len: usize) -> Result<*mut u8, Reason>;
    /// Points `slot` (a pointer member in placed bytes) at `to`.
    unsafe fn link(&mut self, slot: *mut u8, to: *mut u8);
}

/// Sizing: nothing is written; the walk reads the app's own memory.
struct Size {
    total: usize,
}

impl Place for Size {
    unsafe fn place(&mut self, src: *const u8, len: usize) -> Result<*mut u8, Reason> {
        self.total = self
            .total
            .checked_add(round8(len))
            .filter(|&t| t <= MAX_RECORD)
            .ok_or(Reason::TooBig)?;
        Ok(src.cast_mut())
    }

    unsafe fn link(&mut self, _: *mut u8, _: *mut u8) {}
}

/// Copying into [`at`, `end`) of a reserved record.
struct Copy {
    at: *mut u8,
    end: *mut u8,
}

impl Place for Copy {
    unsafe fn place(&mut self, src: *const u8, len: usize) -> Result<*mut u8, Reason> {
        let room = self.end as usize - self.at as usize;
        if round8(len) > room {
            return Err(Reason::Changed);
        }
        let dst = self.at;
        // SAFETY: src is readable for len bytes (the caller's descriptor says so, as for a direct
        // call's driver); dst has room for round8(len) bytes inside the reserved record.
        unsafe {
            ptr::copy_nonoverlapping(src, dst, len);
            ptr::write_bytes(dst.add(len), 0, round8(len) - len);
            self.at = dst.add(round8(len));
        }
        Ok(dst)
    }

    unsafe fn link(&mut self, slot: *mut u8, to: *mut u8) {
        // SAFETY: slot is a pointer member inside bytes this walk placed.
        unsafe { slot.cast::<*mut u8>().write_unaligned(to) };
    }
}

/// The sType table's struct for `s`.
fn lookup(s: u32) -> Option<usize> {
    STYPES
        .binary_search_by_key(&s, |e| e.0)
        .ok()
        .map(|i| STYPES[i].1 as usize)
}

/// The element count of `d`, read from its parent at `base`.
///
/// # Safety
/// `base` holds the parent (its descriptor names the count's offset).
unsafe fn count(base: *const u8, c: Count) -> u64 {
    // SAFETY: the count member lies inside the parent (generated offsets, checked by --c-check).
    unsafe {
        match c {
            Count::One => 1,
            Count::Fixed(n) => n as u64,
            Count::Field32(o) => base.add(o as usize).cast::<u32>().read_unaligned() as u64,
            Count::Field64(o) => base.add(o as usize).cast::<u64>().read_unaligned(),
        }
    }
}

fn bytes(n: u64, size: u32) -> Result<usize, Reason> {
    n.checked_mul(size as u64)
        .filter(|&b| b <= MAX_RECORD as u64)
        .map(|b| b as usize)
        .ok_or(Reason::TooBig)
}

/// Walks the pointer members `ptrs` of the bytes at `base` (placed, or the app's own when sizing).
/// `in_chain`: base is a pNext member, whose own pNext (offset 8) the chain loop follows.
///
/// # Safety
/// `base` holds a value of the shape `ptrs` describes, and every non-null pointer in it is valid for
/// its count (the command's valid usage).
unsafe fn walk<P: Place>(
    p: &mut P,
    base: *mut u8,
    ptrs: &[Ptr],
    depth: u32,
    in_chain: bool,
) -> Result<(), Reason> {
    if depth > MAX_DEPTH {
        return Err(Reason::Deep);
    }
    for d in ptrs {
        // SAFETY: d.off is a pointer member inside base's value.
        let slot = unsafe { base.add(d.off as usize) };
        if d.what == What::Next {
            // a chain member's own pNext (offset 8) is followed by the chain loop; an embedded struct's
            // pNext is a chain of its own
            if !in_chain || d.off != 8 {
                // SAFETY: as for walk.
                unsafe { chain(p, slot, depth)? };
            }
            continue;
        }
        // SAFETY: as above.
        let v = unsafe { slot.cast::<*const u8>().read_unaligned() };
        if v.is_null() {
            continue;
        }
        // SAFETY: base holds the parent.
        let n = unsafe { count(base, d.count) };
        if n == 0 {
            // a pointer with no elements keeps the app's value: nothing reads it
            continue;
        }
        match d.what {
            What::Bytes(size) => {
                let len = bytes(n, size)?;
                // SAFETY: v is valid for n elements of size bytes.
                unsafe {
                    let c = p.place(v, len)?;
                    p.link(slot, c);
                }
            }
            What::Struct(i) => {
                let s = &STRUCTS[i as usize];
                let len = bytes(n, s.size)?;
                // SAFETY: v is valid for n structs.
                let c = unsafe { p.place(v, len)? };
                // SAFETY: slot is inside placed bytes.
                unsafe { p.link(slot, c) };
                if !s.ptrs.is_empty() {
                    for k in 0..n as usize {
                        // SAFETY: element k of the placed array.
                        unsafe { walk(p, c.add(k * s.size as usize), s.ptrs, depth + 1, false)? };
                    }
                }
            }
            What::CStr => {
                let mut len = 0;
                // SAFETY: a NUL-terminated string (bounded by MAX_STR).
                while unsafe { v.add(len).read() } != 0 {
                    len += 1;
                    if len >= MAX_STR {
                        return Err(Reason::TooBig);
                    }
                }
                // SAFETY: len + 1 bytes are readable.
                unsafe {
                    let c = p.place(v, len + 1)?;
                    p.link(slot, c);
                }
            }
            What::Next => unreachable!(),
        }
    }
    Ok(())
}

/// Follows the pNext chain whose head pointer is at `slot`.
///
/// # Safety
/// As for [`walk`]: every member of the chain is a valid struct of its sType.
unsafe fn chain<P: Place>(p: &mut P, mut slot: *mut u8, depth: u32) -> Result<(), Reason> {
    for _ in 0..MAX_CHAIN {
        // SAFETY: slot is a pNext member inside placed bytes (or the app's, when sizing).
        let v = unsafe { slot.cast::<*const u8>().read_unaligned() };
        if v.is_null() {
            return Ok(());
        }
        // SAFETY: every chain member starts with its u32 sType.
        let st = unsafe { v.cast::<u32>().read_unaligned() };
        let i = lookup(st).ok_or(Reason::PNext)?;
        let s = &STRUCTS[i];
        // SAFETY: v is a struct of that sType.
        let c = unsafe { p.place(v, s.size as usize)? };
        // SAFETY: slot is inside placed bytes.
        unsafe { p.link(slot, c) };
        // SAFETY: c holds the member.
        unsafe { walk(p, c, s.ptrs, depth + 1, true)? };
        // the next member: pNext follows the u32 sType at offset 8 in every chainable struct
        // SAFETY: inside the member.
        slot = unsafe { c.add(8) };
    }
    Err(Reason::ChainLong)
}

/// The bytes the record of a command needs (header, params, pointees).
///
/// # Safety
/// `params` is Wine's params struct for a command of shape `size`/`ptrs`, valid as for the direct call.
pub unsafe fn measure(params: *const u8, size: u32, ptrs: &[Ptr]) -> Result<usize, Reason> {
    let mut s = Size {
        total: REC_HDR + round8(size as usize),
    };
    // SAFETY: Size never writes; the walk only reads the app's memory.
    unsafe { walk(&mut s, params.cast_mut(), ptrs, 0, false)? };
    Ok(s.total)
}

/// Writes the record of unix call `id` into `dst`, which has room for exactly `len` bytes (from
/// [`measure`]); on an error nothing outside `dst..dst+len` was touched.
///
/// # Safety
/// As for [`measure`]; `dst` is 8-aligned and writable for `len` bytes.
pub unsafe fn write(
    dst: *mut u8,
    len: usize,
    id: u32,
    params: *const u8,
    size: u32,
    ptrs: &[Ptr],
) -> Result<(), Reason> {
    let psize = round8(size as usize);
    if len < REC_HDR + psize || len > MAX_RECORD {
        return Err(Reason::Changed);
    }
    // SAFETY: dst has len bytes; the params fit (checked above).
    unsafe {
        dst.cast::<u32>().write(id);
        dst.add(4).cast::<u32>().write(len as u32);
        ptr::copy_nonoverlapping(params, dst.add(REC_HDR), size as usize);
        ptr::write_bytes(dst.add(REC_HDR + size as usize), 0, psize - size as usize);
    }
    let mut c = Copy {
        // SAFETY: inside the record.
        at: unsafe { dst.add(REC_HDR + psize) },
        // SAFETY: one past the record.
        end: unsafe { dst.add(len) },
    };
    // SAFETY: the params copy has the shape ptrs describes.
    unsafe { walk(&mut c, dst.add(REC_HDR), ptrs, 0, false)? };
    if c.at != c.end {
        // the app's memory shrank between the walks: the sizes no longer agree
        return Err(Reason::Changed);
    }
    Ok(())
}
