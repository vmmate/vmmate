// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The shared-memory request transport (docs/designs/vmmate-server.md, "Transport"):
//! one channel per client thread in a per-environment shared mapping, a doorbell word for the
//! server, wake-ups through `os_sync_wait_on_address` (shared flag) and a spin budget on both
//! sides. Phase 1 ships it as a measured prototype (`ringbench`); the registry family in
//! phase 1 needs no transport at all (its reads are served from the mirror in-process).
//!
//! Protocol per channel (`state`):
//! ```text
//! client: write request, state = REQUEST (release); if server_sleeping { ring doorbell }
//!         spin up to client budget for state == REPLY, else client_waits = 1 and wait on state
//! server: scan channels for REQUEST; handle; state = REPLY (release); if client_waits { wake }
//!         after the server budget with nothing to do: server_sleeping = 1, rescan, wait on doorbell
//! ```

use core::sync::atomic::{AtomicU32, Ordering, fence};

pub const IDLE: u32 = 0;
pub const REQUEST: u32 = 1;
pub const REPLY: u32 = 2;

pub const CHANNEL_SIZE: usize = 4096;
pub const PAYLOAD: usize = CHANNEL_SIZE - 64;

#[repr(C, align(64))]
pub struct Header {
    pub doorbell: AtomicU32,
    pub server_sleeping: AtomicU32,
    pub channels: AtomicU32,
    pub stop: AtomicU32,
}

#[repr(C, align(64))]
pub struct Channel {
    pub state: AtomicU32,
    pub client_waits: AtomicU32,
    pub len: AtomicU32,
    pub op: AtomicU32,
    pub _pad: [u8; 48],
    pub data: [u8; PAYLOAD],
}

const _: () = assert!(core::mem::size_of::<Channel>() == CHANNEL_SIZE);

use crate::host::{os_sync_wait_on_address, os_sync_wake_by_address_any};
const OS_SYNC_SHARED: u32 = 1;

/// Block while `*w == value` (spurious returns allowed). Cross-process.
pub fn wait(w: &AtomicU32, value: u32) {
    // SAFETY: `w` is a valid 4-byte word in shared memory.
    unsafe {
        os_sync_wait_on_address(
            w as *const AtomicU32 as *mut _,
            value as u64,
            4,
            OS_SYNC_SHARED,
        )
    };
}

/// Wake one waiter on `w`.
pub fn wake(w: &AtomicU32) {
    // SAFETY: as above.
    unsafe { os_sync_wake_by_address_any(w as *const AtomicU32 as *mut _, 4, OS_SYNC_SHARED) };
}

/// Spin until `f()` or `budget_ns` elapsed (checked every 64 iterations).
#[inline]
pub fn spin_until(budget_ns: u64, now_ns: impl Fn() -> u64, mut f: impl FnMut() -> bool) -> bool {
    if f() {
        return true;
    }
    if budget_ns == 0 {
        return false;
    }
    let start = now_ns();
    loop {
        for _ in 0..64 {
            if f() {
                return true;
            }
            core::hint::spin_loop();
        }
        if now_ns().saturating_sub(start) >= budget_ns {
            return f();
        }
    }
}

/// Client side: post the request in `ch` and wait for the reply.
pub fn call(h: &Header, ch: &Channel, spin_ns: u64, now_ns: impl Fn() -> u64) {
    ch.state.store(REQUEST, Ordering::Release);
    fence(Ordering::SeqCst);
    if h.server_sleeping.load(Ordering::Relaxed) != 0 {
        h.doorbell.fetch_add(1, Ordering::Release);
        wake(&h.doorbell);
    }
    if spin_until(spin_ns, now_ns, || {
        ch.state.load(Ordering::Acquire) == REPLY
    }) {
        return;
    }
    ch.client_waits.store(1, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    while ch.state.load(Ordering::Acquire) != REPLY {
        wait(&ch.state, REQUEST);
    }
    ch.client_waits.store(0, Ordering::Relaxed);
}

/// Server side: the reply to `ch` is written.
pub fn reply(ch: &Channel) {
    ch.state.store(REPLY, Ordering::Release);
    fence(Ordering::SeqCst);
    if ch.client_waits.load(Ordering::Relaxed) != 0 {
        wake(&ch.state);
    }
}

/// Server side: block until a client rings (after a scan found nothing). `rescan` returns
/// true when there is work after all.
pub fn server_sleep(h: &Header, mut rescan: impl FnMut() -> bool) {
    let bell = h.doorbell.load(Ordering::Acquire);
    h.server_sleeping.store(1, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    if !rescan() && h.stop.load(Ordering::Relaxed) == 0 {
        wait(&h.doorbell, bell);
    }
    h.server_sleeping.store(0, Ordering::Relaxed);
}
