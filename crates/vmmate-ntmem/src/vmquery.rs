// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! `NtQueryVirtualMemory(MemoryBasicInformation)` for the current process, answered from the
//! address-space map ([`crate::vmspace`]) and the page-protection table ([`crate::vprot`]).
//! The same rules as Wine's `fill_basic_memory_info` (dlls/ntdll/unix/virtual.c), which verify
//! mode compares against on every call (docs/designs/rust-vm.md, section 6).

use crate::vmspace::{Error, Space, View};
use crate::vprot::Table;

/// The two map lookups the query and the buffer checks need: the locked map ([`Space`]) or a
/// lock-free read of it ([`Racy`]), which answers `Err` when what it read is inconsistent.
pub trait Lookup {
    /// The view containing `addr`.
    fn find(&self, addr: usize) -> Result<Option<View>, Error>;
    /// The first view whose base is above `addr`.
    fn next_after(&self, addr: usize) -> Result<Option<View>, Error>;
}

impl Lookup for Space {
    fn find(&self, addr: usize) -> Result<Option<View>, Error> {
        Ok(Space::find(self, addr))
    }
    fn next_after(&self, addr: usize) -> Result<Option<View>, Error> {
        Ok(Space::next_after(self, addr))
    }
}

/// A lock-free reader of a map ([`Space::racy_around`]). Its answers are only meaningful once the
/// caller's sequence check (`vm.rs` `Seq::read`) says no change overlapped the read.
pub struct Racy(pub *const Space);

impl Lookup for Racy {
    fn find(&self, addr: usize) -> Result<Option<View>, Error> {
        // SAFETY: Racy is built over a live, never-freed Space (vm.rs's SPACE, or a test's).
        let (le, _) = unsafe { Space::racy_around(self.0, addr) }?;
        Ok(le.filter(|v| addr < v.end()))
    }
    fn next_after(&self, addr: usize) -> Result<Option<View>, Error> {
        // SAFETY: as above.
        Ok(unsafe { Space::racy_around(self.0, addr) }?.1)
    }
}

/// Per-page protection bits (Wine's `VPROT_*`, one byte per 4 KiB page).
pub const VPROT_READ: u8 = 0x01;
pub const VPROT_WRITE: u8 = 0x02;
pub const VPROT_EXEC: u8 = 0x04;
pub const VPROT_WRITECOPY: u8 = 0x08;
pub const VPROT_GUARD: u8 = 0x10;
pub const VPROT_COMMITTED: u8 = 0x20;
pub const VPROT_WRITEWATCH: u8 = 0x40;
pub const VPROT_COPIED: u8 = 0x80;

/// View flags (`file_view.protect` above the page byte).
pub const SEC_FILE: u32 = 0x0080_0000;
pub const SEC_IMAGE: u32 = 0x0100_0000;
pub const SEC_RESERVE: u32 = 0x0400_0000;
pub const SEC_COMMIT: u32 = 0x0800_0000;
pub const SEC_NOCACHE: u32 = 0x1000_0000;

pub const PAGE_NOACCESS: u32 = 0x01;
pub const PAGE_READONLY: u32 = 0x02;
pub const PAGE_READWRITE: u32 = 0x04;
pub const PAGE_WRITECOPY: u32 = 0x08;
pub const PAGE_EXECUTE: u32 = 0x10;
pub const PAGE_EXECUTE_READ: u32 = 0x20;
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
pub const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
pub const PAGE_GUARD: u32 = 0x100;
pub const PAGE_NOCACHE: u32 = 0x200;

pub const MEM_COMMIT: u32 = 0x1000;
pub const MEM_RESERVE: u32 = 0x2000;
pub const MEM_FREE: u32 = 0x10000;
pub const MEM_PRIVATE: u32 = 0x20000;
pub const MEM_MAPPED: u32 = 0x40000;
pub const MEM_IMAGE: u32 = 0x100_0000;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
/// Not an NTSTATUS: "let Wine answer" (a case the Rust side does not cover yet).
pub const FALLBACK: u32 = 1;

pub const PAGE_SHIFT: usize = 12;
pub const PAGE_MASK: usize = 0xfff;

/// MEMORY_BASIC_INFORMATION's fields (ntdll copies them into the caller's struct).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mbi {
    pub base: u64,
    pub alloc_base: u64,
    pub region_size: u64,
    pub alloc_prot: u32,
    pub state: u32,
    pub protect: u32,
    pub kind: u32,
}

const WIN32_FLAGS: [u8; 16] = [
    PAGE_NOACCESS as u8,
    PAGE_READONLY as u8,
    PAGE_READWRITE as u8,
    PAGE_READWRITE as u8,
    PAGE_EXECUTE as u8,
    PAGE_EXECUTE_READ as u8,
    PAGE_EXECUTE_READWRITE as u8,
    PAGE_EXECUTE_READWRITE as u8,
    PAGE_WRITECOPY as u8,
    PAGE_WRITECOPY as u8,
    PAGE_WRITECOPY as u8,
    PAGE_WRITECOPY as u8,
    PAGE_EXECUTE_WRITECOPY as u8,
    PAGE_EXECUTE_WRITECOPY as u8,
    PAGE_EXECUTE_WRITECOPY as u8,
    PAGE_EXECUTE_WRITECOPY as u8,
];

/// Wine's `get_win32_prot`: page byte (+ the view's SEC_NOCACHE) to PAGE_*.
pub fn win32_prot(vprot: u8, map_prot: u32) -> u32 {
    let mut v = vprot;
    if v & (VPROT_COPIED | VPROT_WRITECOPY) == VPROT_COPIED | VPROT_WRITECOPY {
        v = (v & !VPROT_WRITECOPY) | VPROT_WRITE;
    }
    let mut r = WIN32_FLAGS[(v & 0x0f) as usize] as u32;
    if v & VPROT_GUARD != 0 {
        r |= PAGE_GUARD;
    }
    if map_prot & SEC_NOCACHE != 0 {
        r |= PAGE_NOCACHE;
    }
    r
}

/// MEM_IMAGE / MEM_MAPPED / MEM_PRIVATE of a view.
pub fn view_type(view: &View) -> u32 {
    if view.prot & SEC_IMAGE != 0 {
        MEM_IMAGE
    } else if view.prot & (SEC_FILE | SEC_RESERVE | SEC_COMMIT) != 0 {
        MEM_MAPPED
    } else {
        MEM_PRIVATE
    }
}

/// The basic information of the page holding `addr`; `limit` is the working-set limit (the top
/// of the user address space). STATUS_SUCCESS, STATUS_INVALID_PARAMETER, or [`FALLBACK`] for
/// views whose committed state lives in the wineserver (SEC_RESERVE sections) and for a lock-free
/// read that saw an inconsistent map.
pub fn query(map: &impl Lookup, table: &Table, addr: usize, limit: usize, out: &mut Mbi) -> u32 {
    let base = addr & !PAGE_MASK;
    // is_beyond_limit( base, 1, limit )
    if base >= limit {
        return STATUS_INVALID_PARAMETER;
    }
    let Ok(found) = map.find(base) else {
        return FALLBACK;
    };
    out.base = base as u64;
    match found {
        None => {
            let Ok(next) = map.next_after(base) else {
                return FALLBACK;
            };
            // the next view starts above base (Lookup's contract), or nothing does: up to the limit
            let end = next.map_or(limit, |v| v.base);
            *out = Mbi {
                base: base as u64,
                alloc_base: 0,
                region_size: (end - base) as u64,
                alloc_prot: 0,
                state: MEM_FREE,
                protect: PAGE_NOACCESS,
                kind: 0,
            };
        }
        Some(view) => {
            if view.prot & SEC_RESERVE != 0 {
                return FALLBACK;
            }
            let pages = (view.end() - base) >> PAGE_SHIFT;
            let (n, vprot) = table.range_pages(base >> PAGE_SHIFT, pages, !VPROT_WRITEWATCH);
            let committed = vprot & VPROT_COMMITTED != 0;
            *out = Mbi {
                base: base as u64,
                alloc_base: view.base as u64,
                region_size: (n << PAGE_SHIFT) as u64,
                alloc_prot: win32_prot(view.prot as u8, view.prot),
                state: if committed { MEM_COMMIT } else { MEM_RESERVE },
                protect: if committed {
                    win32_prot(vprot, view.prot)
                } else {
                    0
                },
                kind: view_type(&view),
            };
        }
    }
    STATUS_SUCCESS
}

/// Can every 4 KiB page of `[base, base+size)` that lies inside a view be read (or written)
/// according to its own protection? Pages outside views (host memory: unix-side buffers) and
/// guard pages are not judged here (the caller's probe decides). Used on hosts whose pages are
/// larger than 4 KiB, where a NOACCESS page inside an accessible host page would otherwise be
/// readable (docs/designs/rust-vm.md section 4.4). `Err` when a lock-free read saw an
/// inconsistent map.
pub fn check_access(
    map: &impl Lookup,
    table: &Table,
    base: usize,
    size: usize,
    write: bool,
) -> Result<bool, Error> {
    let end = base.saturating_add(size);
    let mut a = base & !PAGE_MASK;
    while a < end {
        let Some(view) = map.find(a)? else {
            match map.next_after(a)? {
                // above a (Lookup's contract): the walk always moves forward
                Some(v) if v.base < end => {
                    a = v.base;
                    continue;
                }
                _ => return Ok(true),
            }
        };
        let stop = view.end().min(end);
        while a < stop {
            let pages = (stop - a).div_ceil(PAGE_MASK + 1);
            let (n, v) = table.range_pages(a >> PAGE_SHIFT, pages, 0xff);
            let ok = v & VPROT_GUARD != 0
                || (v & VPROT_COMMITTED != 0
                    && if write {
                        v & (VPROT_WRITE | VPROT_WRITECOPY) != 0
                    } else {
                        v & (VPROT_READ | VPROT_WRITE | VPROT_WRITECOPY | VPROT_EXEC) != 0
                    });
            if !ok {
                return Ok(false);
            }
            a = a.saturating_add(n.max(1) << PAGE_SHIFT);
        }
    }
    Ok(true)
}

/// Wine's `get_unix_prot` of a page byte (or of a host page's union of page bytes).
pub fn unix_prot(v: u8) -> i32 {
    let mut p = 0;
    if v & VPROT_COMMITTED != 0 && v & VPROT_GUARD == 0 {
        if v & VPROT_READ != 0 {
            p |= libc::PROT_READ;
        }
        if v & (VPROT_WRITE | VPROT_WRITECOPY) != 0 {
            p |= libc::PROT_WRITE | libc::PROT_READ;
        }
        if v & VPROT_EXEC != 0 {
            p |= libc::PROT_EXEC | libc::PROT_READ;
        }
        if v & VPROT_WRITEWATCH != 0 {
            p &= !libc::PROT_WRITE;
        }
    }
    p
}

/// What `mprotect_range` gives a host page whose page bytes OR to `union`: `get_unix_prot`, then
/// `mprotect_exec` (arm64 macOS W^X keeps write+exec writable; `force_exec` adds PROT_EXEC to
/// readable pages, falling back to the plain value where write+exec is refused).
pub fn host_unix_prot(union: u8, force_exec: bool) -> i32 {
    let p = unix_prot(union);
    let wx = libc::PROT_WRITE | libc::PROT_EXEC;
    let arm64_macos = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    if arm64_macos && p & wx == wx {
        return p & !libc::PROT_EXEC;
    }
    if force_exec && p & libc::PROT_READ != 0 && p & libc::PROT_EXEC == 0 {
        if arm64_macos && p & libc::PROT_WRITE != 0 {
            return p; // RWX is refused without MAP_JIT: Wine falls back to RW
        }
        return p | libc::PROT_EXEC;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_prot_rules() {
        let rw = VPROT_READ | VPROT_WRITE | VPROT_COMMITTED;
        assert_eq!(
            host_unix_prot(rw, false),
            libc::PROT_READ | libc::PROT_WRITE
        );
        assert_eq!(
            host_unix_prot(rw | VPROT_WRITEWATCH, false),
            libc::PROT_READ
        );
        assert_eq!(host_unix_prot(rw | VPROT_GUARD, false), 0);
        assert_eq!(host_unix_prot(VPROT_READ, false), 0); // not committed
        assert_eq!(
            host_unix_prot(VPROT_READ | VPROT_COMMITTED, true),
            libc::PROT_READ | libc::PROT_EXEC
        );
        let rwx = host_unix_prot(rw | VPROT_EXEC, false);
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(rwx, libc::PROT_READ | libc::PROT_WRITE);
        } else {
            assert_eq!(rwx, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC);
        }
    }

    /// check_access on the locked map, checked against the lock-free reader on the same state.
    fn ca(s: &Space, t: &Table, base: usize, size: usize, write: bool) -> bool {
        let locked = check_access(s, t, base, size, write).unwrap();
        assert_eq!(
            check_access(&Racy(s), t, base, size, write),
            Ok(locked),
            "lock-free reader differs at {base:#x}+{size:#x}"
        );
        locked
    }

    /// query on the locked map, checked against the lock-free reader on the same state.
    fn query(s: &Space, t: &Table, addr: usize, limit: usize, out: &mut Mbi) -> u32 {
        let mut racy = Mbi::default();
        let st = super::query(s, t, addr, limit, out);
        assert_eq!(super::query(&Racy(s), t, addr, limit, &mut racy), st);
        if st == STATUS_SUCCESS {
            assert_eq!(racy, *out, "lock-free reader differs at {addr:#x}");
        }
        st
    }

    #[test]
    fn access() {
        let t = Table::new(1 << 24);
        let mut s = Space::new();
        let b = 0x40_0000;
        s.insert(View {
            base: b,
            size: 0x10000,
            prot: 0x04,
            cookie: 0,
        })
        .unwrap();
        t.set(
            b >> 12,
            (b + 0x10000) >> 12,
            VPROT_READ | VPROT_WRITE | VPROT_COMMITTED,
        );
        t.set((b + 0x2000) >> 12, (b + 0x3000) >> 12, VPROT_COMMITTED); // NOACCESS
        t.set(
            (b + 0x5000) >> 12,
            (b + 0x6000) >> 12,
            VPROT_READ | VPROT_COMMITTED,
        );
        assert!(ca(&s, &t, b, 0x2000, true));
        assert!(!ca(&s, &t, b, 0x2001, false));
        assert!(!ca(&s, &t, b + 0x1fff, 2, false));
        assert!(ca(&s, &t, b + 0x5000, 0x1000, false));
        assert!(!ca(&s, &t, b + 0x4000, 0x2000, true));
        // outside views: not judged; a view after a gap is
        assert!(ca(&s, &t, 0x1000, 0x1000, true));
        assert!(!ca(&s, &t, b - 0x10000, 0x13000, false));
        assert!(ca(&s, &t, b - 0x10000, 0x12000, false));
        // guard pages are left to the probe
        t.set(
            (b + 0x2000) >> 12,
            (b + 0x3000) >> 12,
            VPROT_COMMITTED | VPROT_GUARD | VPROT_READ,
        );
        assert!(ca(&s, &t, b, 0x4000, false));
    }

    #[test]
    fn answers() {
        let t = Table::new(1 << 24);
        let mut s = Space::new();
        // a 64 KiB reservation with 2 committed RW pages at +0x1000, one of them write-watched
        let b = 0x10_0000;
        s.insert(View {
            base: b,
            size: 0x10000,
            prot: VPROT_WRITEWATCH as u32 | 0x02,
            cookie: 0,
        })
        .unwrap();
        t.set(
            (b >> 12) + 1,
            (b >> 12) + 2,
            VPROT_READ | VPROT_WRITE | VPROT_COMMITTED,
        );
        t.set(
            (b >> 12) + 2,
            (b >> 12) + 3,
            VPROT_READ | VPROT_WRITE | VPROT_COMMITTED | VPROT_WRITEWATCH,
        );
        let mut m = Mbi::default();
        assert_eq!(query(&s, &t, b + 0x1234, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(m.base, (b + 0x1000) as u64);
        assert_eq!(m.region_size, 0x2000); // the write-watch bit does not split regions
        assert_eq!(m.state, MEM_COMMIT);
        assert_eq!(m.protect, PAGE_READWRITE);
        assert_eq!(m.alloc_base, b as u64);
        assert_eq!(m.alloc_prot, PAGE_READWRITE);
        assert_eq!(m.kind, MEM_PRIVATE);
        assert_eq!(query(&s, &t, b, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(
            (m.state, m.protect, m.region_size),
            (MEM_RESERVE, 0, 0x1000)
        );
        assert_eq!(query(&s, &t, b + 0x3000, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(m.region_size, 0xd000);
        // free: up to the next view, or the limit
        assert_eq!(query(&s, &t, 0x5000, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(
            (m.base, m.region_size, m.state, m.protect),
            (0x5000, (b - 0x5000) as u64, MEM_FREE, PAGE_NOACCESS)
        );
        assert_eq!(query(&s, &t, b + 0x10000, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(m.region_size, 0x7fff_ffff_0000 - (b + 0x10000) as u64);
        assert_eq!(
            query(&s, &t, 0x7fff_ffff_0000, 0x7fff_ffff_0000, &mut m),
            STATUS_INVALID_PARAMETER
        );
        // image view, SEC_RESERVE falls back
        s.insert(View {
            base: 0x20_0000,
            size: 0x1000,
            prot: SEC_IMAGE | 0x08,
            cookie: 0,
        })
        .unwrap();
        t.set(
            0x200,
            0x201,
            VPROT_READ | VPROT_WRITECOPY | VPROT_COPIED | VPROT_COMMITTED,
        );
        assert_eq!(query(&s, &t, 0x20_0000, 0x7fff_ffff_0000, &mut m), 0);
        assert_eq!(
            (m.kind, m.protect, m.alloc_prot),
            (MEM_IMAGE, PAGE_READWRITE, PAGE_WRITECOPY)
        );
        s.insert(View {
            base: 0x30_0000,
            size: 0x1000,
            prot: SEC_RESERVE,
            cookie: 0,
        })
        .unwrap();
        assert_eq!(query(&s, &t, 0x30_0000, 0x7fff_ffff_0000, &mut m), FALLBACK);
    }
}
