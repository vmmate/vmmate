// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Pinned objects for completions from threads that are not Windows threads (IO1 part b's read
//! pool, `io/pool.rs`; docs/designs/k4-file-io.md "IO1 part b").
//!
//! A pool worker signals an event and posts a packet after the read, possibly after the app closed
//! the handles it passed (the I/O holds its own reference on Windows), and it cannot make a server
//! call (no TEB). So the issuing thread [`pin`]s each object while it is still local: one more
//! reference, and `pins` holds off a promotion (`promote_once` waits for [`PIN_SEQ`], bounded by one
//! read), so the object stays local until [`unpin`]. Signalling then goes by object index.
//! Dropping the last reference can free a port whose feed is a server handle to close, which needs a
//! Windows thread: such a drop is parked in `DEFERRED` and done by the next [`drain_deferred`]
//! (called by every pool submit, on the issuing thread).

use super::wait::{self, Wakes};
use super::*;
use core::sync::atomic::{AtomicU32, Ordering};

/// Bumped by every [`unpin`]; a promotion of a pinned object waits on it.
pub static PIN_SEQ: AtomicU32 = AtomicU32::new(0);

/// Objects (index + 1) whose last reference a worker dropped; 0 = free slot.
static DEFERRED: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

/// Pinned objects never released because `DEFERRED` was full (a leak, counted).
pub static STAT_LEAKED: AtomicU32 = AtomicU32::new(0);

/// A pin: the object and the generation of the handle it was taken through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub oi: u32,
    pub hgen: u32,
}

/// Pins local handle `h` when it is live, local (not promoted, no promotion in flight), of a kind
/// `kinds` accepts, and opened with `access`. None otherwise (the caller keeps Wine's path).
pub fn pin(h: u64, kinds: fn(u8) -> bool, access: u32) -> Option<Pin> {
    let g = Guard::new();
    let (_, i, e) = g.lookup(h)?;
    let o = g.o(i);
    if o.promoting || o.shadow != 0 || !kinds(o.kind) || e.access & access != access {
        return None;
    }
    o.refs += 1;
    o.pins += 1;
    Some(Pin {
        oi: i,
        hgen: e.hgen,
    })
}

/// The generation of local port handle `h` while the port is local; None otherwise.
pub fn port_gen(h: u64) -> Option<u32> {
    let g = Guard::new();
    let (_, i, e) = g.lookup(h)?;
    let o = g.o(i);
    (o.kind == K_IOCP && o.shadow == 0 && !o.promoting).then_some(e.hgen)
}

/// An event: `NtSetEvent` on the pinned object.
pub fn set_event(p: Pin) {
    let mut wakes = Wakes::new();
    let g = Guard::new();
    let o = g.o(p.oi);
    o.a = 1;
    if o.head != 0 {
        wait::signal(&g, p.oi, &mut wakes);
    }
    drop(g);
    wakes.run();
}

/// An event: `NtResetEvent` on the pinned object.
pub fn reset_event(p: Pin) {
    let g = Guard::new();
    g.o(p.oi).a = 0;
}

/// A completion port: `NtSetIoCompletion` on the pinned object; false when out of packets.
pub fn post(p: Pin, key: u64, value: u64, status: u32, info: u64) -> bool {
    iocp::post_obj(p.oi, key, value, status, info)
}

/// Whether a worker's post on pinned port `p` can keep FIFO with its feed (U4, `iocp::post_obj`):
/// the port has no feed, or its feed has a ring that is on, so the worker can count the feed's
/// older packets. A feed without one (`VMMATE_NT_OFF=cring`) keeps Wine's path: its list could
/// hold older packets the worker cannot see.
pub fn port_ordered(p: &Pin) -> bool {
    let g = Guard::new();
    let o = g.o(p.oi);
    o.feed == 0 || (o.ring != 0 && !o.ringoff)
}

/// Drops a pin (any thread). The object's last reference is parked for [`drain_deferred`].
pub fn unpin(p: Pin) {
    {
        let g = Guard::new();
        let o = g.o(p.oi);
        o.pins -= 1;
        if o.refs > 1 {
            o.refs -= 1;
        } else if !DEFERRED.iter().any(|d| {
            d.compare_exchange(0, p.oi + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        }) {
            STAT_LEAKED.fetch_add(1, Ordering::Relaxed);
        }
    }
    PIN_SEQ.fetch_add(1, Ordering::Release);
    os::wake_all(&PIN_SEQ, false);
}

/// Releases the references [`unpin`] parked (on a Windows thread: it may close a server handle).
pub fn drain_deferred() {
    if DEFERRED.iter().all(|d| d.load(Ordering::Relaxed) == 0) {
        return;
    }
    for d in &DEFERRED {
        let shadow = {
            let g = Guard::new();
            let v = d.swap(0, Ordering::Relaxed);
            if v == 0 {
                continue;
            }
            g.unref(v - 1)
        };
        if shadow != 0
            && let Some(hst) = host::get()
        {
            // SAFETY: a server handle the freed object owned.
            unsafe { (hst.close)(shadow) };
        }
    }
}

/// Test hook: how many releases are parked.
#[cfg(test)]
pub fn deferred_len() -> usize {
    DEFERRED
        .iter()
        .filter(|d| d.load(Ordering::Relaxed) != 0)
        .count()
}
