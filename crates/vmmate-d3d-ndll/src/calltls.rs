//! The calling thread's per-call state in one block. A Mach-O thread-local access is
//! a call into dyld (`_tlv_get_addr`), and a call used to make about nine of them (0.57 % of
//! Valley's samples with xtajit's). xtajit keeps this block's address per guest thread
//! ([NdllCallV2::thread]), so a call reaches it with a load; the paths without the call record
//! (an unlock's wake, a Present's kick, swapchain's host answer, a deferred factory release) take
//! it from the thread-local, the same storage.

use std::cell::Cell;

use vmmate_d3d_w64abi::NdllCallV2;

use crate::exec::PendingKick;

/// Lock words one thread carries at most (one per device lock it waits behind); past it the
/// oldest is dropped and its waiter sits out W2's 100 ms bound.
pub const CARRY_MAX: usize = 4;

/// One thread's per-call state. Plain `Cell`s of `Copy` values, so the thread-local needs no
/// destructor; `!Sync`, so a reference to it never leaves its thread.
pub struct CallTls {
    /// Lock words unlocks asked to wake while their calls ended with another tail (a fence or
    /// room wait after the lock was dropped), newest first: the thread's next RETURNs wake them.
    pub(crate) carry: Cell<[u64; CARRY_MAX]>,
    /// Rev 2.9: the HOST query this thread's last call tailed with: (method, query, token seq).
    pub(crate) host_asked: Cell<Option<(u16, u32, u32)>>,
    /// The answer the current call took for it: (query, value).
    pub(crate) host_answer: Cell<Option<(u32, u32)>>,
    /// Up to two lock words this thread's unlocks owe a wake (a call that drops a factory's and a
    /// device's lock, both contended, owes two; the second goes at the thread's next return).
    pub(crate) pending_wake: Cell<[u64; 2]>,
    /// A Present's kick held for the end of its call ([crate::exec::defer_kick]).
    pub(crate) kick: Cell<Option<PendingKick>>,
    /// A factory crossing may be queued ([crate::dxgi::defer_release]): only then does
    /// [crate::dxgi::run_deferred] look at its queue.
    pub(crate) deferred: Cell<bool>,
    /// G24: the teb32 of this thread's EVENT tails still in flight (0: none), so
    /// [crate::budget::landed] is a load for every other call.
    pub(crate) carried: Cell<u32>,
    /// The method id of the call this thread is inside ([NO_METHOD] outside a
    /// call, [LOOKUP] in the recorder's resource lookup), so the queue's stats can say which call
    /// queued an operation or forced a catch-up.
    pub(crate) method: Cell<u16>,
}

/// [CallTls::method] outside a call.
pub(crate) const NO_METHOD: u16 = u16::MAX - 1;
/// [CallTls::method] while the recorder looks a resource up under the device lock.
pub(crate) const LOOKUP: u16 = u16::MAX;

thread_local! {
    static CALL_TLS: CallTls = const {
        CallTls {
            carry: Cell::new([0; CARRY_MAX]),
            host_asked: Cell::new(None),
            host_answer: Cell::new(None),
            pending_wake: Cell::new([0; 2]),
            kick: Cell::new(None),
            deferred: Cell::new(false),
            carried: Cell::new(0),
            method: Cell::new(NO_METHOD),
        }
    };
}

impl CallTls {
    /// The calling thread's block, through its thread-local.
    pub fn here() -> &'static CallTls {
        // SAFETY: the thread's own storage, live until the thread exits, which no use outlives:
        // the reference is !Send (CallTls is !Sync), so it stays on this thread.
        CALL_TLS.with(|t| unsafe { &*(t as *const CallTls) })
    }

    /// The calling thread's block for a call: the address xtajit kept for this thread, else the
    /// thread-local's (recorded in the call for xtajit to keep).
    pub fn of(call: &mut NdllCallV2) -> &'static CallTls {
        if call.thread == 0 {
            let t = Self::here();
            call.thread = t as *const CallTls as u64;
            return t;
        }
        // SAFETY: xtajit passes back only what this provider stored on the same guest thread
        // (its XtThread's), i.e. the address of this thread's CALL_TLS.
        unsafe { &*(call.thread as *const CallTls) }
    }
}
