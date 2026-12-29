// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Guard pages per 4 KiB page on hosts with larger pages (16 KiB on arm64 macOS);
//! docs/designs/rust-vm.md section 4.1.
//!
//! A host page holding a guard page is inaccessible (Wine's `get_unix_prot` of the union), so
//! the fault handler sees every access to it. Wine then cleared the guard of the whole host
//! page and grew thread stacks by whole host pages: a stack's guard region was 16 KiB and
//! RegionSize answers were host-sized. Here:
//!
//! - **thread stacks**: the stack grows by 4 KiB pages as on Windows (the touched guard page is
//!   committed and the page below becomes the guard), repeated until the faulting host page holds
//!   no guard page, so the access can complete. In steady state the guard is the top 4 KiB page of
//!   the host page below the committed stack: one 4 KiB guard page, exactly Windows' answers.
//! - **other guard pages**: touching a guard page clears that page's guard only and raises
//!   STATUS_GUARD_PAGE_VIOLATION once. An access to a page of the same host page that is not a
//!   guard page (it cannot complete while the host page is inaccessible) clears the host page's
//!   remaining guards silently and retries: the same outcome as Wine's (one exception per host
//!   page), with exact query answers until then. Exact emulation through an alias mapping is the
//!   documented follow-up.

use crate::vmquery::{
    PAGE_SHIFT, VPROT_COMMITTED, VPROT_EXEC, VPROT_GUARD, VPROT_READ, VPROT_WRITE, VPROT_WRITECOPY,
};
use crate::vprot::Table;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_GUARD_PAGE_VIOLATION: u32 = 0x8000_0001;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
pub const STATUS_STACK_OVERFLOW: u32 = 0xc000_00fd;

/// Access kinds (EXCEPTION_READ_FAULT / WRITE / EXECUTE).
pub const ACCESS_READ: u32 = 0;
pub const ACCESS_WRITE: u32 = 1;
pub const ACCESS_EXEC: u32 = 8;

/// The current thread's stack, when the fault address is inside it.
#[derive(Clone, Copy, Debug)]
pub struct Stack {
    /// DeallocationStack.
    pub start: usize,
    /// Bytes above the no-access bottom that stay usable after an overflow.
    pub guaranteed: usize,
}

/// What the caller does after [`fault`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// STATUS_SUCCESS (retry the access), a guard violation, a stack overflow, or an access
    /// violation (not a guard fault: Wine's handling continues).
    pub status: u32,
    /// New StackLimit (0: unchanged).
    pub limit: usize,
    /// Range whose host protection must be recomputed (empty when lo == hi).
    pub lo: usize,
    pub hi: usize,
}

fn allows(v: u8, access: u32) -> bool {
    if v & VPROT_COMMITTED == 0 || v & VPROT_GUARD != 0 {
        return false;
    }
    match access {
        ACCESS_WRITE => v & (VPROT_WRITE | VPROT_WRITECOPY) != 0,
        ACCESS_EXEC => v & VPROT_EXEC != 0,
        _ => v & (VPROT_READ | VPROT_WRITE | VPROT_WRITECOPY | VPROT_EXEC) != 0,
    }
}

/// Highest guard page (index) in `first..first+n`.
fn top_guard(table: &Table, first: usize, n: usize) -> Option<usize> {
    (first..first + n)
        .rev()
        .find(|&p| table.get(p) & VPROT_GUARD != 0)
}

/// Windows' reaction to a touch of stack guard page `g` (index): `g` is committed, the page below
/// becomes the guard; inside the guaranteed area the stack overflows instead (the guaranteed pages
/// are committed). Returns (status, new StackLimit, lowest page index touched).
pub fn grow_one(table: &Table, g: usize, stack: &Stack, host_size: usize) -> (u32, usize, usize) {
    let addr = g << PAGE_SHIFT;
    table.set_bits(g, g + 1, VPROT_COMMITTED, VPROT_GUARD);
    if addr >= stack.start + host_size + stack.guaranteed {
        table.set_bits(
            g - 1,
            g,
            VPROT_COMMITTED | VPROT_GUARD | VPROT_READ | VPROT_WRITE,
            0,
        );
        (STATUS_SUCCESS, addr, g - 1)
    } else {
        let page = stack.start + host_size;
        let (s, e) = (page >> PAGE_SHIFT, (page + stack.guaranteed) >> PAGE_SHIFT);
        table.set_bits(
            s,
            e,
            VPROT_COMMITTED | VPROT_READ | VPROT_WRITE,
            VPROT_GUARD,
        );
        (STATUS_STACK_OVERFLOW, page, s)
    }
}

/// A fault at `addr` (`access` kind) in a host page of `host_size` bytes whose protection union
/// has a guard page. `stack`: the current thread stack if `addr` is inside it.
pub fn fault(
    table: &Table,
    addr: usize,
    access: u32,
    host_size: usize,
    stack: Option<&Stack>,
) -> Outcome {
    let per = host_size >> PAGE_SHIFT;
    let first = (addr & !(host_size - 1)) >> PAGE_SHIFT;
    let s = addr >> PAGE_SHIFT;
    let host_lo = first << PAGE_SHIFT;
    let host_hi = host_lo + host_size;
    if let Some(st) = stack {
        // grow 4 KiB at a time until this host page has no guard page left
        let mut out = Outcome {
            status: STATUS_SUCCESS,
            limit: 0,
            lo: host_lo,
            hi: host_hi,
        };
        let mut low = first;
        while let Some(g) = top_guard(table, first, per) {
            let (status, limit, touched) = grow_one(table, g, st, host_size);
            out.limit = limit;
            low = low.min(touched);
            if status != STATUS_SUCCESS {
                out.status = status;
                break;
            }
        }
        out.lo = (low << PAGE_SHIFT) & !(host_size - 1);
        if out.status == STATUS_STACK_OVERFLOW {
            out.lo = out.lo.min(st.start + host_size) & !(host_size - 1);
            out.hi = out
                .hi
                .max((st.start + host_size + st.guaranteed + host_size - 1) & !(host_size - 1));
        }
        return out;
    }
    let v = table.get(s);
    if v & VPROT_GUARD != 0 {
        // the guard page itself: one exception, only this page loses its guard
        table.set_bits(s, s + 1, 0, VPROT_GUARD);
        return Outcome {
            status: STATUS_GUARD_PAGE_VIOLATION,
            limit: 0,
            lo: host_lo,
            hi: host_hi,
        };
    }
    if allows(v, access) {
        // a neighbour of guard pages: the host page cannot stay inaccessible for this access
        table.set_bits(first, first + per, 0, VPROT_GUARD);
        return Outcome {
            status: STATUS_SUCCESS,
            limit: 0,
            lo: host_lo,
            hi: host_hi,
        };
    }
    Outcome {
        status: STATUS_ACCESS_VIOLATION,
        limit: 0,
        lo: 0,
        hi: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RW: u8 = VPROT_READ | VPROT_WRITE | VPROT_COMMITTED;
    const H: usize = 0x4000;

    fn q(t: &Table, a: usize) -> u8 {
        t.get(a >> 12)
    }

    /// A 1 MiB stack at 0x100000 laid out as on Windows: no-access bottom, one 4 KiB guard page
    /// at the top of the second host page, committed above.
    fn stack_table() -> (Table, Stack) {
        let t = Table::new(1 << 24);
        let start = 0x10_0000;
        t.set((start + 2 * H) >> 12, (start + 0x10_0000) >> 12, RW);
        t.set(
            (start + 2 * H - 0x1000) >> 12,
            (start + 2 * H) >> 12,
            RW | VPROT_GUARD,
        );
        // pretend the stack is only committed from +0x80000 (guard below it)
        t.set((start + 2 * H) >> 12, (start + 0x80000) >> 12, 0);
        t.set((start + 2 * H - 0x1000) >> 12, (start + 2 * H) >> 12, 0);
        t.set(
            (start + 0x7f000) >> 12,
            (start + 0x80000) >> 12,
            RW | VPROT_GUARD,
        );
        (
            t,
            Stack {
                start,
                guaranteed: H,
            },
        )
    }

    #[test]
    fn stack_grows_by_4k_until_host_page_clean() {
        let (t, st) = stack_table();
        // touch the guard page at +0x7f000 (top of host page +0x7c000)
        let o = fault(&t, st.start + 0x7f010, ACCESS_WRITE, H, Some(&st));
        assert_eq!(o.status, STATUS_SUCCESS);
        // pages 0x7c000..0x80000 committed; the guard is the top page of the host page below
        assert_eq!(o.limit, st.start + 0x7c000);
        for off in [0x7c000, 0x7d000, 0x7e000, 0x7f000] {
            assert_eq!(q(&t, st.start + off), RW);
        }
        assert_eq!(q(&t, st.start + 0x7b000), RW | VPROT_GUARD);
        assert_eq!(q(&t, st.start + 0x7a000), 0);
        assert_eq!((o.lo, o.hi), (st.start + 0x78000, st.start + 0x80000));
    }

    #[test]
    fn stack_overflow_in_guaranteed_area() {
        let (t, st) = stack_table();
        t.set((st.start + 0x7f000) >> 12, (st.start + 0x80000) >> 12, RW);
        t.set(
            (st.start + H + 0x1000) >> 12,
            (st.start + H + 0x2000) >> 12,
            RW | VPROT_GUARD,
        );
        let o = fault(&t, st.start + H + 0x1000, ACCESS_WRITE, H, Some(&st));
        assert_eq!(o.status, STATUS_STACK_OVERFLOW);
        assert_eq!(o.limit, st.start + H);
        assert_eq!(q(&t, st.start + H), RW);
    }

    #[test]
    fn plain_guard_pages() {
        let t = Table::new(1 << 24);
        let b = 0x20_0000;
        // two guard pages and two RW pages in one host page
        t.set(b >> 12, (b + 0x2000) >> 12, RW | VPROT_GUARD);
        t.set((b + 0x2000) >> 12, (b + 0x4000) >> 12, RW);
        let o = fault(&t, b + 0x10, ACCESS_READ, H, None);
        assert_eq!(o.status, STATUS_GUARD_PAGE_VIOLATION);
        assert_eq!(q(&t, b), RW);
        assert_eq!(q(&t, b + 0x1000), RW | VPROT_GUARD);
        // the retry (host page still inaccessible): silent, clears the rest
        let o = fault(&t, b + 0x10, ACCESS_READ, H, None);
        assert_eq!(o.status, STATUS_SUCCESS);
        assert_eq!(q(&t, b + 0x1000), RW);
        // a reserved page next to a guard page: access violation
        t.set(b >> 12, (b + 0x1000) >> 12, 0);
        t.set((b + 0x1000) >> 12, (b + 0x2000) >> 12, RW | VPROT_GUARD);
        assert_eq!(
            fault(&t, b + 0x10, ACCESS_READ, H, None).status,
            STATUS_ACCESS_VIOLATION
        );
        // a write to a read-only neighbour: access violation
        t.set(b >> 12, (b + 0x1000) >> 12, VPROT_READ | VPROT_COMMITTED);
        assert_eq!(
            fault(&t, b + 0x10, ACCESS_WRITE, H, None).status,
            STATUS_ACCESS_VIOLATION
        );
    }
}
