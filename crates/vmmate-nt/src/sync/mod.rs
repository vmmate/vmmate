// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K3: NT dispatcher objects in the process (docs/designs/k3-sync.md).
//!
//! Unnamed, non-inheritable events, semaphores, mutants and timers created by this process
//! (the bulk of sync traffic) live here, in process memory, with no wineserver object behind
//! them. Their handles are values in K3's own range ([`HBASE`], the interim shim until K2's
//! handle table: Wine never produces such values). Waits on them, signals, timers and APC
//! wake-ups need no server round trip and no Mach message unless a server object or an APC is
//! part of the wait.
//!
//! An object becomes a server object the first time a handle of it must be understood by Wine's
//! server ("promotion", §5 of the design): an overlapped I/O event, a duplicate into another
//! process, an inheritable handle, a security or name query. Its state is copied once into a new
//! server object (the "shadow"); from then on every operation on the local handle is forwarded
//! to the shadow, so the handle value never changes.
//!
//! Exactness rests on one rule: every state change of a local object happens under the process's
//! dispatcher lock ([`lock`]), and a signal hands the object to waiters in FIFO order before the
//! lock is released (no thundering herd, exact wait-all, exact abandonment, PulseEvent exact).
//! Nothing inside the lock touches user memory (a fault there would leave it held) or calls into
//! Wine.

pub mod apc;
pub mod cring;
pub mod ffi;
pub mod host;
pub mod iocp;
pub mod keyed;
pub mod lock;
pub mod ops;
pub mod os;
pub mod pin;
pub mod slab;
pub mod status;
pub mod wait;

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use lock::Lock;
use slab::Slab;
use status::*;

/// First local handle value is `HBASE + 4`; values are multiples of 4 (the low two bits are tag
/// bits, ignored as on Windows). Wine's handles are `(index + 1) << 2 < 2^26`, vmmate-server's
/// key handles `0x10000000 + ...` (< 0x14000000), global handles are XORed with 0x544a4def and
/// pseudo handles are >= 0xfffffffa: this range is free. 32-bit (WoW64) callers see the same
/// values (positive, below 2^31).
pub const HBASE: u64 = 0x2000_0000;
/// Handle values up to `HBASE + MAX_HANDLES * 4` (K2's `obj::local` table holds them).
pub const MAX_HANDLES: usize = 1 << 20;
/// Objects per process.
pub const MAX_OBJS: usize = 1 << 20;
/// `MAXIMUM_WAIT_OBJECTS`.
pub const MAXW: usize = 64;

/// Object kinds.
pub const K_FREE: u8 = 0;
pub const K_EVENT_MANUAL: u8 = 1;
pub const K_EVENT_AUTO: u8 = 2;
pub const K_SEMAPHORE: u8 = 3;
pub const K_MUTEX: u8 = 4;
pub const K_TIMER_MANUAL: u8 = 5;
pub const K_TIMER_AUTO: u8 = 6;
/// I/O completion port (`iocp.rs`): `a` = queued packets, `qh`/`qt` the packet queue, `b` = 1
/// once its last handle is closed.
pub const K_IOCP: u8 = 7;
/// Keyed event (`keyed.rs`): waiters and releasers rendezvous by key on its list.
pub const K_KEYED: u8 = 8;
/// The last kind K3 owns (K2's table also holds other owners' kinds).
pub const K_LAST: u8 = K_KEYED;

pub fn is_event(k: u8) -> bool {
    k == K_EVENT_MANUAL || k == K_EVENT_AUTO
}
pub fn is_timer(k: u8) -> bool {
    k == K_TIMER_MANUAL || k == K_TIMER_AUTO
}

/// Whether `h` is in K3's handle range (one subtraction and compare; the C hooks inline the
/// same test, `vmm_sync_is_local` in vmmate_nt.h).
#[inline(always)]
pub fn is_local(h: u64) -> bool {
    h.wrapping_sub(HBASE + 4) < (MAX_HANDLES as u64) << 2
}

/// One object's state (all fields guarded by the dispatcher lock).
#[derive(Clone, Copy)]
pub struct O {
    pub kind: u8,
    pub abandoned: bool,
    /// A promotion is in flight: operations wait for it (see `promote`).
    pub promoting: bool,
    /// Timer armed (due/period valid).
    pub armed: bool,
    /// Local handles + operations in flight holding it.
    pub refs: u32,
    /// IO1 part b (`pin.rs`): pool reads in flight that signal it; a promotion waits for 0.
    pub pins: u32,
    /// Event / timer: signaled; semaphore: count; mutex: recursion count.
    pub a: i32,
    /// Semaphore: maximum; mutex: owner's Windows tid (0 = free).
    pub b: i32,
    /// Mutex: owning thread block + 1, and the links of that thread's owned list.
    pub owner_tb: u32,
    pub own_next: u32,
    pub own_prev: u32,
    /// Timer: due time (Mach absolute), period (Mach ticks and the caller's ms), 0 = one-shot.
    pub due: u64,
    pub period: u64,
    pub period_ms: u32,
    /// Waiter list (node ids, `wait.rs`).
    pub head: u32,
    pub tail: u32,
    /// Completion port: its packet queue (packet index + 1, `iocp.rs`).
    pub qh: u32,
    pub qt: u32,
    /// Handles open on the object (a completion port's waiters learn of its last close).
    pub nh: u32,
    /// The server handle after promotion (0 = local).
    pub shadow: u64,
    /// Completion port: the server port files bound to it complete to (`iocp::feed`, 0 = none);
    /// promotion makes it the shadow.
    pub feed: u64,
    /// Completion port: the thread taking packets from the feed (`iocp::fetch_into`; thread
    /// block + 1, 0 = none); one fetch at a time keeps them in order, and a promotion on another
    /// thread waits for it. That thread's exit ends the fetch (`iocp::thread_exit`).
    pub fetcher: u32,
    /// Completion port (K9e, `cring.rs`): its feed's packet ring (the mapping's address, 0 =
    /// none; unmapped when the port is freed), `ringoff` once it went off here (promotion, a dead
    /// ring), and the thread sleeping for it (thread block + 1, 0 = none; one at a time, the
    /// others wait on the port alone and run again when it leaves, as with `fetcher`).
    pub ring: u64,
    /// kernel-diet `ovdone`: what the server echoes for this feed in a read/write/ioctl reply so
    /// the caller can post that I/O's packet here itself (`iocp::make_cookie`; 0 = none).
    pub cookie: u64,
    pub ringoff: bool,
    pub ringwaiter: u32,
    /// k9i: the data record (its `dhead`) whose copy a thread began and did not
    /// consume (it died in between), with the status it wrote: never copied again (the read may be
    /// freed once its IOSB is complete), only consumed. k9j: the third field says
    /// the copy finished; a thread that died inside it left partial data and no final IOSB, so the
    /// next consumer copies again.
    pub dmark: Option<(u32, u32, bool)>,
    /// Completion port (U4, `iocp::post_obj`): packets a pool worker posted while the feed still
    /// held older packets it could not take (packet index + 1, a list like `qh`/`qt`), each
    /// queued once `fseq` reaches its target; `fseq` counts the feed's packets queued here.
    pub lh: u32,
    pub lt: u32,
    pub fseq: u32,
    /// Free list link (object index + 1).
    pub next_free: u32,
}

pub struct Obj(UnsafeCell<O>);
// SAFETY: fields are only touched under the dispatcher lock.
unsafe impl Sync for Obj {}

/// A local handle as K3 sees it: K2's `obj::local` slot (docs/designs/k2-handles.md §2.7) holds
/// the object index, access, attributes and kind. Freed values come back first in, first out
/// after 64 others (`obj::local::REUSE_DISTANCE`): Wine's threadpool closes a waited duplicate
/// and duplicates the same object again while its wait thread may still wait on the old value,
/// and a value handed straight back let that stale wait take the new registration's signal
/// (ntdll:threadpool test_RtlRegisterWait). K3 changes slots only under its dispatcher lock.
#[derive(Clone, Copy)]
pub struct H {
    pub access: u32,
    /// `OBJ_PROTECT_CLOSE` (inheritable handles are never local: they are promoted).
    pub attr: u32,
    /// The slot's generation (`obj::local::still`).
    pub hgen: u32,
}

/// `OBJ_PROTECT_CLOSE` <-> the slot's `ATTR_PROTECT`.
fn to_slot_attrs(attr: u32) -> u8 {
    if attr & OBJ_PROTECT_CLOSE != 0 {
        obj_local::ATTR_PROTECT
    } else {
        0
    }
}

fn from_slot_attrs(a: u8) -> u32 {
    let mut r = 0;
    if a & obj_local::ATTR_PROTECT != 0 {
        r |= OBJ_PROTECT_CLOSE;
    }
    if a & obj_local::ATTR_INHERIT != 0 {
        r |= OBJ_INHERIT;
    }
    r
}

use crate::obj::local as obj_local;

struct State {
    obj_len: u32,
    obj_free: u32,
}

pub struct Kernel {
    pub lock: Lock,
    st: UnsafeCell<State>,
}
// SAFETY: `st` only under `lock`.
unsafe impl Sync for Kernel {}

pub static K: Kernel = Kernel {
    lock: Lock::new_owned(),
    st: UnsafeCell::new(State {
        obj_len: 0,
        obj_free: 0,
    }),
};

static OBJS: Slab<Obj, 4096, 256> = Slab::new();

/// Counters (relaxed; `stats()` and the probe read them).
pub static STAT_CREATED: AtomicU32 = AtomicU32::new(0);
pub static STAT_PROMOTED: AtomicU32 = AtomicU32::new(0);
pub static STAT_LIVE: AtomicU32 = AtomicU32::new(0);
pub static STAT_WAITS: AtomicU64 = AtomicU64::new(0);
pub static STAT_BLOCKED: AtomicU64 = AtomicU64::new(0);
pub static STAT_MIXED: AtomicU64 = AtomicU64::new(0);
pub static STAT_ALERTABLE: AtomicU64 = AtomicU64::new(0);

/// The dispatcher lock, held: access to the guarded state. Not `Send`: the thread that took the
/// lock releases it (`os_unfair_lock` aborts the process otherwise, RENDER-QOS).
pub struct Guard(signals::Held);

#[cfg(test)]
std::thread_local! {
    /// The dispatcher lock takes of this thread (tests count a wait's takes, S2).
    pub(crate) static TAKES: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

impl Guard {
    #[inline]
    #[allow(
        clippy::new_without_default,
        reason = "taking the lock is not a default value"
    )]
    pub fn new() -> Guard {
        #[cfg(test)]
        TAKES.with(|t| t.set(t.get() + 1));
        let held = signals::Held::new();
        K.lock.lock();
        Guard(held)
    }

    /// Whether object slot `i` was ever allocated (an index from outside this module).
    pub fn o_allocated(&self, i: u32) -> bool {
        OBJS.get(i as usize).is_some()
    }

    /// Object `i` (index, not +1).
    #[inline]
    #[allow(
        clippy::mut_from_ref,
        reason = "returns dispatcher state; `self` (Guard) proves the lock is held"
    )]
    pub fn o(&self, i: u32) -> &mut O {
        // SAFETY: allocated objects only (callers pass indices from live handles/nodes), and the
        // lock is held for the guard's lifetime; no two `&mut` to one object are kept across
        // calls that could alias (each use is a short statement or a copy).
        unsafe { &mut *OBJS.get(i as usize).expect("k3: object").0.get() }
    }

    #[allow(
        clippy::mut_from_ref,
        reason = "returns dispatcher state; `self` (Guard) proves the lock is held"
    )]
    fn st(&self) -> &mut State {
        // SAFETY: under the lock.
        unsafe { &mut *K.st.get() }
    }

    /// The live handle `h`: (handle, object index, its access and attributes). Under the lock
    /// (K3 changes slots only under it, so the answer holds while the guard is held).
    pub fn lookup(&self, h: u64) -> Option<(u64, u32, H)> {
        if !is_local(h) {
            return None;
        }
        let r = match obj_local::lookup(h) {
            Some(r) => r,
            // a value this process never made: maybe one it inherited (patch 0075)
            None if self.load_inherited() => obj_local::lookup(h)?,
            None => return None,
        };
        Some((
            h,
            r.object,
            H {
                access: r.access,
                attr: from_slot_attrs(r.attrs),
                hgen: r.hgen,
            },
        ))
    }

    /// Inherited local values (patch 0075). A parent's local handle that was made inheritable is
    /// promoted there (its server handle S is what the child inherits, at the same value), but the
    /// program goes on using the local value V, and so does the child it hands V to. The parent puts
    /// `VMMATE_NT_ALIAS=V:S,...` (hex) into the child's environment; on its first miss in the local
    /// range the child reads it once and makes each V a local handle of an object already promoted to S,
    /// so every operation on V goes to S. True when entries were added now.
    fn load_inherited(&self) -> bool {
        static DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        // (the host tests set the variable later, so they read it at every miss)
        if DONE.swap(true, Ordering::AcqRel) && !cfg!(test) {
            return false;
        }
        let Some(hst) = host::get().filter(|h| h.has_alias()) else {
            return false;
        };
        let mut buf = [0u8; 1024];
        // SAFETY: host call into our buffer.
        let n = unsafe { (hst.alias_env)(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let mut added = false;
        for pair in buf[..n.min(buf.len())].split(|&c| c == b',') {
            let mut it = pair.split(|&c| c == b':');
            let (Some(v), Some(s)) = (it.next(), it.next()) else {
                continue;
            };
            let (Some(v), Some(s)) = (parse_hex(v), parse_hex(s)) else {
                continue;
            };
            if !is_local(v) || s == 0 {
                continue;
            }
            let Some(i) = self.alloc_obj(K_EVENT_MANUAL) else {
                break;
            };
            self.o(i).shadow = s;
            if obj_local::insert_at(v, i, 0x001f_0003, obj_local::ATTR_INHERIT, K_EVENT_MANUAL) {
                self.o(i).refs = 1;
                self.o(i).nh = 1;
                added = true;
            } else {
                self.unref_new(i);
            }
        }
        added
    }

    fn alloc_obj(&self, kind: u8) -> Option<u32> {
        let st = self.st();
        let i = if st.obj_free != 0 {
            let i = st.obj_free - 1;
            st.obj_free = self.o(i).next_free;
            i
        } else {
            let i = st.obj_len;
            if i as usize >= MAX_OBJS || !OBJS.ensure(i as usize) {
                return None;
            }
            st.obj_len += 1;
            i
        };
        *self.o(i) = O {
            kind,
            abandoned: false,
            promoting: false,
            armed: false,
            refs: 0,
            a: 0,
            b: 0,
            owner_tb: 0,
            own_next: 0,
            own_prev: 0,
            due: 0,
            period: 0,
            period_ms: 0,
            head: 0,
            tail: 0,
            qh: 0,
            qt: 0,
            nh: 0,
            pins: 0,
            shadow: 0,
            feed: 0,
            fetcher: 0,
            ring: 0,
            cookie: 0,
            ringoff: false,
            ringwaiter: 0,
            dmark: None,
            lh: 0,
            lt: 0,
            fseq: 0,
            next_free: 0,
        };
        STAT_LIVE.fetch_add(1, Ordering::Relaxed);
        Some(i)
    }

    /// Drops one reference; returns the shadow handle to close (outside the lock) when the
    /// object was freed with one.
    pub fn unref(&self, i: u32) -> u64 {
        let o = self.o(i);
        o.refs -= 1;
        if o.refs != 0 {
            return 0;
        }
        // Copied out: unlink_owned takes its own &mut to object i, so `o` must not be used
        // after it (two live &mut to one object: undefined behaviour, fixed 2026-10-26).
        // a port's feed is closed with it (a promoted port's feed is its shadow)
        let (shadow, kind, owned) = (
            if o.shadow != 0 { o.shadow } else { o.feed },
            o.kind,
            o.owner_tb != 0,
        );
        if kind == K_MUTEX && owned {
            wait::unlink_owned(self, i);
        }
        if kind == K_IOCP {
            iocp::freed(self, i);
        }
        let o = self.o(i);
        o.kind = K_FREE;
        o.shadow = 0;
        o.feed = 0;
        o.fetcher = 0;
        o.ring = 0;
        o.cookie = 0;
        o.ringoff = false;
        o.ringwaiter = 0;
        o.dmark = None;
        let st = self.st();
        o.next_free = st.obj_free;
        st.obj_free = i + 1;
        STAT_LIVE.fetch_sub(1, Ordering::Relaxed);
        shadow
    }

    /// A new handle for object `obj` (one more reference).
    fn alloc_handle(&self, obj: u32, access: u32, attr: u32) -> Option<u64> {
        let kind = self.o(obj).kind;
        let h = obj_local::insert(obj, access, to_slot_attrs(attr), kind)?;
        self.o(obj).refs += 1;
        self.o(obj).nh += 1;
        Some(h as u64)
    }
}

impl Drop for Guard {
    #[inline]
    fn drop(&mut self) {
        // (the field's drop, after this, leaves the region)
        K.lock.unlock();
    }
}

/// Wine's suspend (SIGUSR1) and kill (SIGQUIT) signals are held back while a thread is inside
/// (or entering) the dispatcher lock: a thread suspended or killed there would leave the lock held
/// and stop every other thread's sync calls (Windows never suspends a thread inside its
/// dispatcher; the same applies to the emulator's JIT lock). Patch 0064's
/// `usr1_handler`/`quit_handler` call `vmm_sync_defer_signal` first; a deferred signal is raised
/// again on the thread when it leaves the lock.
///
/// Per-thread state is three pthread values (cheap, async-signal-safe): "inside" (1 or 0), and
/// one "pending" value per signal, which only the handler sets. A handler interrupts its own
/// thread, so the thread's code and the handler never run at once, but the thread can be
/// interrupted between any two of its steps: no step of the thread may read a value and then
/// write back something computed from it. `leave` clears "inside" first and reads the pending
/// values after: a signal before the clear was recorded and is seen, one after it is handled at
/// once and records nothing. (one word holding all three, read and then cleared by
/// `leave`, lost a signal that arrived between the read and the clear. That was Wine's SIGUSR1
/// for a queued system APC, so a thread then waiting for that APC's I/O, a blocking
/// connect/accept/recv, waited for good: ws2_32:sock hung in about one run in eight.) A pending
/// value is only ever set to a constant, never read-modify-written, so a SIGQUIT handler that
/// interrupts a SIGUSR1 handler cannot undo its record either.
pub mod signals {
    use core::sync::atomic::{AtomicU64, Ordering};

    /// The three keys, 16 bits each (inside, SIGUSR1 pending, SIGQUIT pending), | `MADE` once
    /// created; 0 before.
    static KEYS: AtomicU64 = AtomicU64::new(0);
    const MADE: u64 = 1 << 63;

    #[derive(Clone, Copy)]
    struct Keys {
        inside: libc::pthread_key_t,
        usr1: libc::pthread_key_t,
        quit: libc::pthread_key_t,
    }

    fn unpack(v: u64) -> Keys {
        Keys {
            inside: (v & 0xffff) as libc::pthread_key_t,
            usr1: (v >> 16 & 0xffff) as libc::pthread_key_t,
            quit: (v >> 32 & 0xffff) as libc::pthread_key_t,
        }
    }

    /// The keys, created on first use (never from a signal handler: [`defer`] only loads them).
    fn keys() -> Option<Keys> {
        let v = KEYS.load(Ordering::Acquire);
        if v & MADE != 0 {
            return Some(unpack(v));
        }
        let mut k: [libc::pthread_key_t; 3] = [0; 3];
        for i in 0..k.len() {
            // SAFETY: plain libc call, no destructor.
            let failed = unsafe { libc::pthread_key_create(&mut k[i], None) } != 0;
            if failed || k[i] > 0xffff {
                let made = if failed { i } else { i + 1 };
                for &key in &k[..made] {
                    // SAFETY: our unused keys.
                    unsafe { libc::pthread_key_delete(key) };
                }
                return None;
            }
        }
        // (pthread_key_t is a u64 on Darwin, a u32 on Linux; each key was checked to fit 16 bits)
        #[allow(
            clippy::unnecessary_cast,
            reason = "pthread_key_t is a u64 on Darwin, a u32 on Linux"
        )]
        let packed = k[0] as u64 | (k[1] as u64) << 16 | (k[2] as u64) << 32 | MADE;
        match KEYS.compare_exchange(0, packed, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Some(unpack(packed)),
            Err(other) => {
                for key in k {
                    // SAFETY: our unused keys.
                    unsafe { libc::pthread_key_delete(key) };
                }
                Some(unpack(other))
            }
        }
    }

    #[inline]
    fn get(k: libc::pthread_key_t) -> usize {
        // SAFETY: a key made by keys(); TSD access is async-signal-safe on Darwin.
        unsafe { libc::pthread_getspecific(k) as usize }
    }

    #[inline]
    fn set(k: libc::pthread_key_t, v: usize) {
        // SAFETY: as above (a store into this thread's own slot).
        unsafe { libc::pthread_setspecific(k, core::ptr::without_provenance::<libc::c_void>(v)) };
    }

    /// Holds the signals back (nested: the dispatcher lock, and a port's fetch around it).
    #[inline]
    pub fn enter() {
        if let Some(k) = keys() {
            set(k.inside, get(k.inside) + 1);
        }
    }

    #[inline]
    pub fn leave() {
        let Some(k) = keys() else { return };
        let n = get(k.inside).saturating_sub(1);
        set(k.inside, n);
        // read only now: a record made before the clear is seen, none can be made after it
        if n == 0 && get(k.usr1) | get(k.quit) != 0 {
            reraise(k);
        }
    }

    #[cold]
    fn reraise(k: Keys) {
        for (key, sig) in [(k.usr1, libc::SIGUSR1), (k.quit, libc::SIGQUIT)] {
            if get(key) != 0 {
                set(key, 0);
                raise(sig);
            }
        }
    }

    /// The deferred signal, to the calling thread: the SIGQUIT handler then ends the thread as
    /// ntdll's `vmm_kill_now` does (pending while the caller has it blocked).
    fn raise(sig: i32) {
        // SAFETY: a signal to the calling thread.
        unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
    }

    /// Tests: this thread's nesting depth.
    #[cfg(test)]
    pub fn depth() -> usize {
        keys().map_or(0, |k| get(k.inside))
    }

    /// Kill safety for this crate's own locks (K8c's rule for ntdll's): every lock a
    /// thread of a Windows process holds across code where Wine's SIGQUIT (TerminateThread, the
    /// kills of ExitProcess) or SIGUSR1 (a suspend) can land is taken with one of these alive,
    /// entered before the take and dropped after the release. A kill or suspend that comes in
    /// between waits for the outermost drop, which raises it again on the thread. One pthread
    /// value per thread (no allocation, async-signal-safe); nests. Not `Send`: the thread that
    /// entered leaves. Spin locks held with every signal blocked ([`crate::sig::Blocked`]) need
    /// none: the signal stays pending until the mask is restored.
    pub struct Held(core::marker::PhantomData<*const ()>);

    impl Held {
        #[inline]
        #[allow(
            clippy::new_without_default,
            reason = "entering the region is not a default value"
        )]
        pub fn new() -> Held {
            enter();
            Held(core::marker::PhantomData)
        }
    }

    impl Drop for Held {
        #[inline]
        fn drop(&mut self) {
            leave();
        }
    }

    /// K6h: the calling thread is inside the dispatcher lock or a port fetch (async-signal-safe;
    /// never creates the keys).
    pub fn inside() -> bool {
        let v = KEYS.load(Ordering::Acquire);
        v & MADE != 0 && get(unpack(v).inside) != 0
    }

    /// From a signal handler: 1 when the thread is inside the dispatcher lock (the signal is
    /// recorded and raised again when it leaves), 0 to handle it now.
    pub fn defer(sig: i32) -> i32 {
        let v = KEYS.load(Ordering::Acquire);
        if v & MADE == 0 {
            return 0;
        }
        let k = unpack(v);
        let key = match sig {
            libc::SIGUSR1 => k.usr1,
            libc::SIGQUIT => k.quit,
            _ => return 0,
        };
        if get(k.inside) == 0 {
            return 0;
        }
        set(key, 1);
        1
    }
}

/// The host is registered and runs msync (K3 needs msync's per-thread words for APCs and
/// mixed waits; without it no local object is ever created and everything stays Wine's).
pub fn enabled() -> bool {
    host::get().is_some_and(|h| h.msync != 0)
}

/// New objects may be local: K3 is on and K2's local handle table is
/// (`VMMATE_NT_OFF=local_handles` leaves every object to Wine).
pub fn creates_local() -> bool {
    enabled() && obj_local::enabled()
}

/// Maps generic rights to the type's specific rights (the generic mappings Windows documents for
/// event, semaphore, mutant and timer objects).
pub fn map_access(kind: u8, access: u32) -> u32 {
    let (read, write, exec, all) = match kind {
        K_MUTEX => (
            READ_CONTROL | QUERY_STATE,
            READ_CONTROL,
            READ_CONTROL | SYNCHRONIZE,
            MUTANT_ALL_ACCESS,
        ),
        // keyed events are not waitable objects: no SYNCHRONIZE in their mapping
        K_KEYED => (
            READ_CONTROL | QUERY_STATE,
            READ_CONTROL | MODIFY_STATE,
            READ_CONTROL,
            STANDARD_RIGHTS_REQUIRED | 3,
        ),
        _ => (
            READ_CONTROL | QUERY_STATE,
            READ_CONTROL | MODIFY_STATE,
            READ_CONTROL | SYNCHRONIZE,
            STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3,
        ),
    };
    let mut a = access;
    if a & MAXIMUM_ALLOWED != 0 {
        a |= GENERIC_ALL;
    }
    let mut out =
        a & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL | MAXIMUM_ALLOWED);
    if a & GENERIC_READ != 0 {
        out |= read;
    }
    if a & GENERIC_WRITE != 0 {
        out |= write;
    }
    if a & GENERIC_EXECUTE != 0 {
        out |= exec;
    }
    if a & GENERIC_ALL != 0 {
        out |= all;
    }
    out
}

/// What an operation on a local handle did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Res {
    /// Served here: the NTSTATUS.
    Done(u32),
    /// A promoted object: run Wine's operation on this server handle.
    Fwd(u64),
}

/// Creates a local object and its handle with state `a`/`b` (see [`O`]); a mutex with `a` = 1
/// is owned by the calling thread.
pub fn create(kind: u8, access: u32, attr: u32, a: i32, b: i32) -> Result<u64, u32> {
    let access = map_access(kind, access);
    let me = wait::current();
    let g = Guard::new();
    let Some(i) = g.alloc_obj(kind) else {
        return Err(STATUS_INSUFFICIENT_RESOURCES);
    };
    {
        let o = g.o(i);
        o.a = a;
        o.b = b;
    }
    if kind == K_MUTEX && a > 0 {
        let tid = g.t(me).tid;
        g.o(i).b = tid as i32;
    }
    match g.alloc_handle(i, access, attr & OBJ_PROTECT_CLOSE) {
        Some(h) => {
            if kind == K_MUTEX && a > 0 {
                wait::own_by(&g, i, me);
            }
            STAT_CREATED.fetch_add(1, Ordering::Relaxed);
            Ok(h)
        }
        None => {
            g.unref_new(i);
            Err(STATUS_INSUFFICIENT_RESOURCES)
        }
    }
}

impl Guard {
    fn unref_new(&self, i: u32) {
        self.o(i).refs = 1;
        self.unref(i);
    }
}

/// Looks up `h` for an operation needing `kinds` (a predicate) and `access`; waits out a
/// promotion in flight. `Ok((guard, object))`, or the result to return.
pub fn checked(h: u64, kinds: fn(u8) -> bool, access: u32) -> Result<(Guard, u32), Res> {
    loop {
        let g = Guard::new();
        let Some((_, i, e)) = g.lookup(h) else {
            return Err(Res::Done(STATUS_INVALID_HANDLE));
        };
        let o = *g.o(i);
        if o.promoting {
            drop(g);
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            continue;
        }
        if o.shadow != 0 {
            return Err(Res::Fwd(o.shadow));
        }
        if !kinds(o.kind) {
            return Err(Res::Done(STATUS_OBJECT_TYPE_MISMATCH));
        }
        if e.access & access != access {
            return Err(Res::Done(STATUS_ACCESS_DENIED));
        }
        return Ok((g, i));
    }
}

/// `NtClose` of a local handle.
pub fn close(h: u64) -> u32 {
    let shadow;
    let mut wakes = wait::Wakes::new();
    {
        let g = Guard::new();
        // the slot's generation is gone before the object is released
        let r = match obj_local::remove(h) {
            Ok(r) => r,
            Err(e) => return e.status(),
        };
        let o = g.o(r.object);
        o.nh = o.nh.saturating_sub(1);
        if o.nh == 0 && o.kind == K_IOCP && o.shadow == 0 {
            iocp::last_close(&g, r.object, &mut wakes);
        }
        shadow = g.unref(r.object);
    }
    wakes.run();
    if shadow != 0
        && let Some(hst) = host::get()
    {
        // SAFETY: a server handle we own.
        unsafe { (hst.close)(shadow) };
    }
    STATUS_SUCCESS
}

/// `NtDuplicateObject` within this process (`source_process` and `dest_process` are both this
/// process): a new local handle to the same object. Returns the status and the new handle.
pub fn dup_local(h: u64, access: u32, attributes: u32, options: u32) -> (u32, u64) {
    let g = Guard::new();
    let Some((_, i, e)) = g.lookup(h) else {
        return (STATUS_INVALID_HANDLE, 0);
    };
    let kind = g.o(i).kind;
    let acc = if options & DUPLICATE_SAME_ACCESS != 0 {
        e.access
    } else {
        map_access(kind, access)
    };
    let attr = if options & DUPLICATE_SAME_ATTRIBUTES != 0 {
        e.attr
    } else {
        attributes & (OBJ_PROTECT_CLOSE | OBJ_INHERIT)
    };
    if attr & OBJ_INHERIT != 0 {
        // an inheritable handle must exist in the server's table: the caller promotes
        return (VMM_FORWARD, 0);
    }
    // DUPLICATE_CLOSE_SOURCE: the duplicate takes the source's value in place (as Wine's server
    // hands the freed value straight back); a handle protected from close stays open
    if options & DUPLICATE_CLOSE_SOURCE != 0 && e.attr & OBJ_PROTECT_CLOSE == 0 {
        return match obj_local::retarget(h, acc, to_slot_attrs(attr)) {
            Some(_) => (STATUS_SUCCESS, h & !3),
            None => (STATUS_INVALID_HANDLE, 0),
        };
    }
    match g.alloc_handle(i, acc, attr & OBJ_PROTECT_CLOSE) {
        Some(nh) => (STATUS_SUCCESS, nh),
        None => (STATUS_INSUFFICIENT_RESOURCES, 0),
    }
}

fn parse_hex(s: &[u8]) -> Option<u64> {
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        v = v << 4
            | match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return None,
            } as u64;
    }
    Some(v)
}

/// Marks or clears the inherit attribute of local handle `h` (its object is promoted when set).
pub fn set_inherit_attr(h: u64, inherit: bool) {
    let _g = Guard::new();
    let v = if inherit { obj_local::ATTR_INHERIT } else { 0 };
    let _ = obj_local::set_attrs(h, obj_local::ATTR_INHERIT, v);
}

/// The local handles a child created with inheritance gets (patch 0075): `(V << 32) | S` for every
/// handle with the inherit attribute whose object is promoted to server handle S. Returns the count
/// (at most `out.len()`).
pub fn inherit_aliases(out: &mut [u64]) -> usize {
    let g = Guard::new();
    let mut n = 0;
    obj_local::for_each(|v, r| {
        // K3's kinds only (the table is K2's: another owner's slots are not our objects)
        if n < out.len()
            && r.attrs & obj_local::ATTR_INHERIT != 0
            && (K_EVENT_MANUAL..=K_LAST).contains(&r.kind)
            && OBJS.get(r.object as usize).is_some()
        {
            let s = g.o(r.object).shadow;
            if s != 0 && s >> 32 == 0 {
                out[n] = (v as u64) << 32 | s;
                n += 1;
            }
        }
    });
    n
}

/// The handle's protect-from-close flag (`ObjectHandleFlagInformation`), set locally.
pub fn set_protect(h: u64, protect: bool) -> u32 {
    let _g = Guard::new();
    let v = if protect { obj_local::ATTR_PROTECT } else { 0 };
    match obj_local::set_attrs(h, obj_local::ATTR_PROTECT, v) {
        Some(_) => STATUS_SUCCESS,
        None => STATUS_INVALID_HANDLE,
    }
}

/// The handle's flags (`OBJ_PROTECT_CLOSE`), access and kind.
pub fn handle_info(h: u64) -> Option<(u32, u32, u8)> {
    let g = Guard::new();
    let (_, i, e) = g.lookup(h)?;
    Some((e.attr, e.access, g.o(i).kind))
}

/// Promotes the object behind local handle `h` to a server object (once) and returns the server
/// handle every later operation goes to. Waiters blocked on it in K3 are woken to re-run their
/// wait against the server object.
pub fn promote(h: u64) -> Result<u64, u32> {
    promote_why(h, "")
}

/// [`promote`], saying why in the `VMMATE_NT_LOG=1` log (each object is promoted once).
pub fn promote_why(h: u64, why: &str) -> Result<u64, u32> {
    loop {
        if let Some(r) = promote_once(h, why) {
            return r;
        }
    }
}

/// The owner [`promote_once`] passes for a mutex whose server object it makes abandoned (msync's
/// mark in a mutex record's owner field).
const OWNER_ABANDONED: u32 = u32::MAX;

/// One promotion attempt; None: the mutex's owner exited while its server object was being
/// made (that object names a dead thread): closed, try again from the abandoned local state.
fn promote_once(h: u64, why: &str) -> Option<Result<u64, u32>> {
    let Some(hst) = host::get() else {
        return Some(Err(STATUS_INVALID_HANDLE));
    };
    // the caller's Windows thread id, only for an owned mutex (a non-Windows thread, such as an
    // audio callback thread, has none)
    let mut tid: Option<u32> = None;
    // The owner the server mutex is made for (engine patch 0176 of vmm_host_create): a mutex that
    // another thread owns gets that thread's id and recursion count in its msync record before
    // anyone else can see the handle, an abandoned free one msync's abandoned mark. 0: as before
    // (owned by the caller, or free). Without msync the server knows only the creating thread as
    // an owner, so a mutex owned by another thread cannot be promoted there.
    let mut owner: u32;
    let me = wait::current();
    let (i, snap, access) = loop {
        owner = 0;
        let g = Guard::new();
        let Some((_, i, e)) = g.lookup(h) else {
            return Some(Err(STATUS_INVALID_HANDLE));
        };
        let o = g.o(i);
        if o.shadow != 0 {
            return Some(Ok(o.shadow));
        }
        if o.promoting {
            drop(g);
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            continue;
        }
        // a fetch from the port's feed in flight on another thread finishes first (its packets
        // land in order): sleep until a fetch ends, not spin (the fetcher may be suspended). On
        // the fetching thread itself (a system APC promoting the port inside the fetch) it goes
        // on: that fetch puts its packets in front of the shadow (`iocp::fetch_into`).
        if o.fetcher != 0 && o.fetcher != me + 1 {
            let seq = iocp::FETCH_SEQ.load(Ordering::Acquire);
            drop(g);
            os::wait(&iocp::FETCH_SEQ, seq, false, None);
            continue;
        }
        // a pool read that will signal it (`pin.rs`) finishes first: its worker cannot follow the
        // object to the server (bounded by one read)
        if o.pins != 0 {
            let seq = pin::PIN_SEQ.load(Ordering::Acquire);
            drop(g);
            os::wait(&pin::PIN_SEQ, seq, false, None);
            continue;
        }
        if is_timer(o.kind) {
            wait::refresh_timer(o, os::now());
        }
        if o.kind == K_MUTEX && o.a != 0 {
            let Some(t) = tid else {
                drop(g);
                tid = Some(wait::current_tid());
                continue;
            };
            if o.b as u32 != t {
                if hst.msync == 0 || o.b == 0 {
                    return Some(Err(STATUS_NOT_SUPPORTED));
                }
                // Chromium's sandbox broker holds such a mutex on one thread while another
                // duplicates it into a child (k3-sync.md 5)
                owner = o.b as u32;
            }
        } else if o.kind == K_MUTEX && o.abandoned && hst.msync != 0 {
            owner = OWNER_ABANDONED;
        }
        o.promoting = true;
        o.refs += 1;
        // every handle of the object gets the union of their access (the shadow serves all)
        break (i, *o, e.access | SYNCHRONIZE);
    };
    let (a, b, due, period) = match snap.kind {
        K_SEMAPHORE => (snap.a, snap.b, 0, 0),
        K_MUTEX => (snap.a, owner as i32, 0, 0),
        k if is_timer(k) => {
            let due = if snap.armed {
                let now = os::now();
                -(os::ticks_to_100ns(snap.due.saturating_sub(now)).max(1) as i64)
            } else {
                0
            };
            (snap.a, 0, due, snap.period_ms)
        }
        _ => (snap.a, 0, 0, 0),
    };
    let mut shadow: host::Handle = 0;
    // a port promoted through its feed: the feed's own handle, closed once the shadow serves
    let mut old_feed: host::Handle = 0;
    let st = match snap.kind {
        // completion ports and keyed events: the table of `iocp.rs` (patch 0080); a port's queued
        // packets move to the server object in order before anyone can see it
        K_IOCP | K_KEYED => match host::get_port() {
            // a port with a feed becomes its feed (the files bound to it complete there already),
            // through a handle of its own with the access a promotion gives (the feed's handle has
            // all access); its queued packets go in front of the feed's, in order
            Some(ph) if snap.kind == K_IOCP && snap.feed != 0 => match ph.feed_ops() {
                Some(f) => {
                    // SAFETY: host call with a local out parameter on K3's feed handle.
                    let mut st = unsafe { (f.dup)(snap.feed, access, &mut shadow) };
                    if st == STATUS_SUCCESS && snap.ring != 0 && !snap.ringoff {
                        // K9e: the ring's packets go to the front of the feed's list and the
                        // ring goes off, so the local ones go in front of them next. A detach
                        // that fails (k9f) fails the promotion: the port stays local with its
                        // ring, which a server port must not keep (its packets would not signal
                        // the port's sync for a handle wait of this process).
                        if let Some(r) = ph.ring_ops() {
                            // k9g stage A: the ring's data packets are completed here first (the
                            // server never moves one to its list: it refuses the detach with
                            // STATUS_DEVICE_BUSY while one is in the ring, so one that came
                            // after the drain is drained in the next round). k9i:
                            // that refusal also seals the ring (no new packets), so the
                            // second round's detach goes through; a promotion inside this
                            // thread's own fetch fails at once (promote_drain: DEVICE_BUSY)
                            for _ in 0..4 {
                                st = iocp::promote_drain(i);
                                if st != STATUS_SUCCESS {
                                    break;
                                }
                                // SAFETY: host call on K3's feed handle.
                                st = unsafe { (r.detach)(snap.feed) };
                                if st != STATUS_DEVICE_BUSY {
                                    break;
                                }
                            }
                        }
                        if st == STATUS_SUCCESS {
                            Guard::new().o(i).ringoff = true;
                        } else {
                            // SAFETY: the handle this promotion made; nobody else has it.
                            unsafe { (hst.close)(shadow) };
                            shadow = 0;
                        }
                    }
                    if st == STATUS_SUCCESS {
                        st = iocp::move_to_feed(i, snap.feed, f.put_front);
                        if st == STATUS_SUCCESS {
                            old_feed = snap.feed;
                        } else {
                            // still the port's feed: kept, with the packets that did not move
                            // SAFETY: the handle this promotion made; nobody else has it.
                            unsafe { (hst.close)(shadow) };
                            shadow = 0;
                        }
                    }
                    st
                }
                None => STATUS_NOT_SUPPORTED,
            },
            Some(ph) => {
                // SAFETY: host call with a local out parameter.
                let mut st = unsafe { (ph.create)(snap.kind as u32, access, &mut shadow) };
                if st == STATUS_SUCCESS && snap.kind == K_IOCP {
                    st = iocp::move_to_server(i, shadow, ph);
                    if st != STATUS_SUCCESS {
                        // SAFETY: the server port this promotion made; it is nobody else's yet.
                        unsafe { (hst.close)(shadow) };
                        shadow = 0;
                    }
                }
                st
            }
            None => STATUS_NOT_SUPPORTED,
        },
        // SAFETY: host call with a local out parameter.
        _ => unsafe { (hst.create)(snap.kind as u32, access, a, b, due, period, &mut shadow) },
    };
    let mut wakes = wait::Wakes::new();
    let freed;
    let retry;
    {
        let g = Guard::new();
        let o = g.o(i);
        o.promoting = false;
        // the owner's K3 thread exit ran meanwhile (it abandoned the local mutex, maybe granted
        // it to a linked waiter): made again from the local state. An exit the server saw first
        // is the C side's case: it abandons the record of an owner the server no longer runs.
        retry = st == STATUS_SUCCESS
            && owner != 0
            && owner != OWNER_ABANDONED
            && (o.owner_tb, o.b) != (snap.owner_tb, snap.b);
        if st == STATUS_SUCCESS && !retry {
            o.shadow = shadow;
            o.feed = 0;
            if o.kind == K_MUTEX && o.owner_tb != 0 {
                wait::unlink_owned(&g, i);
            }
            STAT_PROMOTED.fetch_add(1, Ordering::Relaxed);
        }
        // waiters run their wait again: on the server object, or (a failed promotion) here, where
        // a port's packets that did not move are queued again; those moved to the closed server
        // port before the failure are lost (only the server failing an allocation does that)
        wait::redispatch_all(&g, i, &mut wakes);
        freed = g.unref(i);
    }
    wakes.run();
    if freed != 0 {
        // SAFETY: our server handle.
        unsafe { (hst.close)(freed) };
    }
    if old_feed != 0 {
        // SAFETY: K3's private handle of the feed; the shadow holds the port now.
        unsafe { (hst.close)(old_feed) };
    }
    if retry {
        // SAFETY: the server mutex this attempt made; nobody else has seen it.
        unsafe { (hst.close)(shadow) };
        return None;
    }
    if crate::config().log {
        crate::log::line(format_args!(
            "k3: promoted {h:#x} (kind {}, owner {owner:#x}) to {shadow:#x}, status {st:#x}: {why}",
            snap.kind
        ));
    }
    Some(if st == STATUS_SUCCESS {
        Ok(shadow)
    } else {
        Err(st)
    })
}

/// The server handle Wine's code must use for `h` (promoting it): `wine_server_obj_handle` of
/// patch 0064. An invalid local handle maps to an invalid server handle value.
pub fn server_handle(h: u64) -> u64 {
    promote_why(h, "handle sent to the server").unwrap_or(0xffff_fff0)
}

/// Counters for the probe and logs: created, promoted, live, waits, blocked, mixed, alertable.
pub fn stats() -> [u64; 7] {
    [
        STAT_CREATED.load(Ordering::Relaxed) as u64,
        STAT_PROMOTED.load(Ordering::Relaxed) as u64,
        STAT_LIVE.load(Ordering::Relaxed) as u64,
        STAT_WAITS.load(Ordering::Relaxed),
        STAT_BLOCKED.load(Ordering::Relaxed),
        STAT_MIXED.load(Ordering::Relaxed),
        STAT_ALERTABLE.load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
pub(crate) mod tests;
