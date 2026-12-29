// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The client side of the ring (proto.rs), linked into ntdll.so (x86_64, under Rosetta) through
//! vmmate-ntmem's staticlib. No allocation; every entry point is usable from a signal handler.
//!
//! - **Channels.** A thread claims a free channel the first time it calls (a CAS of its Unix pid
//!   into `owner`) and keeps it until it exits (a pthread key's destructor frees it; the server
//!   frees the channels of a process that exits). A call made while the thread is already in a
//!   call (a signal handler) uses a second channel; deeper nesting waits for a free one.
//! - **Waiting.** After posting, the client spins up to its budget (20 us) for the reply, then
//!   sleeps on the channel's `state` word with `os_sync_wait_on_address` (shared). The budget
//!   adapts: when the last replies took longer than the budget, the thread stops spinning
//!   until a reply comes back fast again, so a slow server never costs spinning CPU.
//! - **Large messages** go in parts of `PAYLOAD` bytes (proto.rs).

use crate::host::{
    os_sync_wait_on_address, os_sync_wait_on_address_with_timeout, os_sync_wake_by_address_any,
};
use crate::proto::*;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
const OS_CLOCK_MACH_ABSOLUTE_TIME: u32 = 32;

/// Block while `*w == value`, at most `timeout_ns` (spurious returns allowed). Cross-process.
#[inline]
pub fn wait_timeout(w: &AtomicU32, value: u32, timeout_ns: u64) {
    // SAFETY: `w` is a valid 4-byte word in shared memory.
    unsafe {
        os_sync_wait_on_address_with_timeout(
            w as *const AtomicU32 as *mut _,
            value as u64,
            4,
            OS_SYNC_SHARED,
            OS_CLOCK_MACH_ABSOLUTE_TIME,
            timeout_ns,
        )
    };
}

/// Is the server process (the ring's `H_SERVER_PID`) gone?
fn server_gone(r: &Ring) -> bool {
    let pid = r.a32(H_SERVER_PID).load(Ordering::Relaxed) as i32;
    // SAFETY: kill with signal 0 only checks the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == -1 && crate::host::errno() == libc::ESRCH
}
const OS_SYNC_SHARED: u32 = 1;

/// Block while `*w == value` (spurious returns allowed). Cross-process.
#[inline]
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
#[inline]
pub fn wake(w: &AtomicU32) {
    // SAFETY: as above.
    unsafe { os_sync_wake_by_address_any(w as *const AtomicU32 as *mut _, 4, OS_SYNC_SHARED) };
}

#[inline]
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// The client's spin budget after posting a request.
pub const SPIN_NS: u64 = 20_000;

static RING: AtomicUsize = AtomicUsize::new(0);
/// 0 not tried, 1 opening, 2 ready, 3 unavailable
static STATE: AtomicU32 = AtomicU32::new(0);
static KEY: AtomicUsize = AtomicUsize::new(usize::MAX);
static MY_PID: AtomicU32 = AtomicU32::new(0);
static WIN_PID: AtomicU32 = AtomicU32::new(0);
static FLAGS: AtomicU32 = AtomicU32::new(0);
/// counters: calls, parts, spins that got the reply, sleeps, channel claims
pub static COUNTS: [AtomicU64; 5] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Operations counted apart ([`op_count`]); an op at or past it counts in the last one.
pub const OPS: usize = 48;
static OPS_ON: AtomicU32 = AtomicU32::new(0);
static OP_COUNTS: [AtomicU64; OPS] = [const { AtomicU64::new(0) }; OPS];

/// Turns the per-operation request counts on or off (INST1's census, vmmate-nt file/inst.rs:
/// on while `VMMATE_INSTALL_FAST` is set). Off, a call costs one relaxed load more.
pub fn count_ops(on: bool) {
    OPS_ON.store(on as u32, Ordering::Relaxed);
}

/// Requests sent with operation `op` (`proto::OP_*`, the message header's first word) while the
/// counts were on; a request the server asked to repeat with the token counts twice, as it is sent.
pub fn op_count(op: u32) -> u64 {
    OP_COUNTS
        .get((op as usize).min(OPS - 1))
        .map_or(0, |c| c.load(Ordering::Relaxed))
}

/// Counts the request made of `iov` by its operation, when the counts are on.
///
/// # Safety
/// `iov` is NULL or points to `n` entries whose buffers are valid.
unsafe fn count_op(iov: *const Iov, n: usize) {
    if OPS_ON.load(Ordering::Relaxed) == 0 {
        return;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { count_op_in(&OP_COUNTS, iov, n) }
}

/// Counts the request made of `iov` in `counts` by its operation.
///
/// # Safety
/// `iov` is NULL or points to `n` entries whose buffers are valid.
unsafe fn count_op_in(counts: &[AtomicU64; OPS], iov: *const Iov, n: usize) {
    if iov.is_null() || n == 0 {
        return;
    }
    // SAFETY: per this function's contract, the first entry is readable.
    let head = unsafe { *iov };
    if head.ptr.is_null() || head.len < 4 {
        return;
    }
    // SAFETY: the first buffer holds at least four bytes.
    let op = u32::from_le_bytes(unsafe { core::ptr::read_unaligned(head.ptr as *const [u8; 4]) });
    if let Some(c) = counts.get((op as usize).min(OPS - 1)) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

fn ring() -> Option<Ring> {
    match RING.load(Ordering::Acquire) {
        0 => None,
        b => Some(Ring { base: b as *mut u8 }),
    }
}

/// This process's deferred closes (dclose.rs; INST1 part 2, default off).
pub static DQ: crate::dclose::DClose = crate::dclose::DClose::new();
/// The switch asked for them ([`dq_want`]); they start once the ring is open too.
static DQ_WANT: AtomicU32 = AtomicU32::new(0);

/// The switch's word (vmmate-nt file/inst.rs: the `reg` piece of `VMMATE_INSTALL_FAST`), once
/// per process and never taken back. Closes are deferred from the moment the ring is open and
/// only if its server takes them (`HF_DCLOSE`). Never called: nothing of dclose.rs runs.
pub fn dq_want() {
    DQ_WANT.store(1, Ordering::SeqCst);
    // (pairs with `open`'s SeqCst store of RING and load of DQ_WANT: one of the two enables)
    fence(Ordering::SeqCst);
    if let Some(r) = ring() {
        DQ.enable(
            &r,
            MY_PID.load(Ordering::Relaxed),
            WIN_PID.load(Ordering::Relaxed),
        );
    }
}

/// Is a close of `handle` deferred and still waiting? Then the mirror must not answer for the
/// handle (ffi.rs `vmm_regfast_call`). One relaxed load while D is off; three loads (on, the
/// ring, the mark) while it is on and nothing waits.
#[inline]
pub fn dq_queued(handle: u32) -> bool {
    DQ.on() && ring().is_some_and(|r| DQ.queued(&r, handle))
}

/// The idle flush (vmmate-nt's relief thread, about once a second in a process that defers):
/// when closes are waiting, one `OP_PING` whose only effect is that the server empties the
/// slot in front of it. Returns whether a ping was sent. Not for a signal handler's use only
/// because nothing needs it there; it is a plain [`call`].
pub fn dq_idle_flush() -> bool {
    let Some(r) = ring() else { return false };
    if !DQ.on() || !DQ.pending(&r) {
        return false;
    }
    let mut head = [0u8; MSG_HEADER];
    put32(&mut head, 0, OP_PING);
    // the reply must not carry the bridge's close list: nobody here could close those handles
    put32(&mut head, 4, MF_KEEP_CLOSES);
    let fixed = [0u8; FIXED];
    let iov = [
        Iov {
            ptr: head.as_ptr(),
            len: MSG_HEADER as u32,
            pad: 0,
        },
        Iov {
            ptr: fixed.as_ptr(),
            len: FIXED as u32,
            pad: 0,
        },
    ];
    let mut out = [0u8; REP_HEADER + FIXED];
    // SAFETY: two entries over live arrays; `out` is valid for its length.
    unsafe { call(iov.as_ptr(), iov.len(), out.as_mut_ptr(), out.len()) >= 0 }
}

/// Did the switch ask for deferred closes ([`dq_want`])? The relief thread then looks for
/// waiting closes every second, whether or not any was deferred yet.
pub fn dq_wanted() -> bool {
    DQ_WANT.load(Ordering::Relaxed) != 0
}

/// What the request made of `iov` names (dclose.rs `describe`), or None when it is not the
/// bridge's shape (a 32-byte header, then Wine's 64-byte request struct).
///
/// # Safety
/// `iov` points to `n` entries whose buffers are valid.
unsafe fn dq_describe(iov: *const Iov, n: usize) -> Option<crate::dclose::Req> {
    if iov.is_null() || n < 2 {
        return None;
    }
    // SAFETY: per this function's contract, two entries are readable.
    let (head, fx) = unsafe { (*iov, *iov.add(1)) };
    if head.ptr.is_null()
        || fx.ptr.is_null()
        || head.len as usize != MSG_HEADER
        || fx.len as usize != FIXED
    {
        return None;
    }
    // SAFETY: the two buffers hold exactly these many bytes.
    let (h, f) = unsafe {
        (
            core::ptr::read_unaligned(head.ptr as *const [u8; MSG_HEADER]),
            core::ptr::read_unaligned(fx.ptr as *const [u8; FIXED]),
        )
    };
    let op = get32(&h, 0)?;
    let mut oa = None;
    if matches!(op, OP_CREATE_KEY | OP_LOAD_REGISTRY) && n > 2 && get32(&h, 12)? >= 16 {
        // the request data starts with Wine's object_attributes: rootdir, attributes
        // SAFETY: n > 2, so the third entry is readable.
        let d = unsafe { *iov.add(2) };
        if !d.ptr.is_null() && d.len >= 16 {
            // SAFETY: the buffer holds at least 16 bytes.
            let b = unsafe { core::ptr::read_unaligned(d.ptr as *const [u8; 16]) };
            oa = Some((get32(&b, 0)?, get32(&b, 4)?));
        }
    }
    Some(crate::dclose::describe(op, &f, oa))
}

/// Map the ring at `path` if it belongs to the server started at `server_start`.
///
/// # Safety
/// `path` is a NUL-terminated path.
pub unsafe fn open(path: *const libc::c_char, server_start: i64, win_pid: u32, flags: u32) -> bool {
    if STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        while STATE.load(Ordering::Acquire) == 1 {
            core::hint::spin_loop();
        }
        return STATE.load(Ordering::Acquire) == 2;
    }
    let mut ok = false;
    // SAFETY: per this function's contract; the mapping stays for the process's life.
    unsafe {
        let p = ring_base(crate::srvshm::source(crate::shmobj::Family::Registry), path);
        if !p.is_null() {
            let r = Ring { base: p };
            if r.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
                && r.a32(H_VERSION).load(Ordering::Relaxed) == VERSION
                && r.a64(H_SERVER_START).load(Ordering::Relaxed) as i64 == server_start
                && r.a32(H_STOP).load(Ordering::Relaxed) == 0
            {
                let mut key: libc::pthread_key_t = 0;
                if libc::pthread_key_create(&mut key, Some(thread_gone)) == 0 {
                    KEY.store(key as usize, Ordering::Relaxed);
                    MY_PID.store(libc::getpid() as u32, Ordering::Relaxed);
                    WIN_PID.store(win_pid, Ordering::Relaxed);
                    vmmate_bstats::unix::set_win_pid(win_pid);
                    FLAGS.store(flags, Ordering::Relaxed);
                    RING.store(p as usize, Ordering::SeqCst);
                    if DQ_WANT.load(Ordering::SeqCst) != 0 {
                        DQ.enable(&r, libc::getpid() as u32, win_pid);
                    }
                    ok = true;
                }
            }
            if !ok {
                libc::munmap(p.cast(), TOTAL_SIZE);
            }
        }
    }
    STATE.store(if ok { 2 } else { 3 }, Ordering::Release);
    ok
}

/// The ring's mapping (read-write, TOTAL_SIZE bytes), or null. CON4: from `src`
/// (crate::srvshm::source): the object this process adopted (tag 7, sent exactly when the native
/// server owns the registry), never `path` whatever is there; or the file at `path` (today's).
///
/// # Safety
/// `path` is a NUL-terminated path.
pub(crate) unsafe fn ring_base(src: crate::srvshm::Source, path: *const libc::c_char) -> *mut u8 {
    use crate::srvshm::Source;
    if src == Source::Objects {
        return crate::srvshm::adopted(crate::shmobj::tag::SRV_RING);
    }
    let mut base = core::ptr::null_mut();
    // SAFETY: per this function's contract.
    unsafe {
        let fd = libc::open(path, libc::O_RDWR | libc::O_CLOEXEC);
        if fd >= 0 {
            let mut st: libc::stat = core::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0 && st.st_size as usize >= TOTAL_SIZE {
                let p = libc::mmap(
                    core::ptr::null_mut(),
                    TOTAL_SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                if p != libc::MAP_FAILED {
                    base = p.cast();
                }
            }
            libc::close(fd);
        }
    }
    base
}

pub fn ready() -> bool {
    STATE.load(Ordering::Acquire) == 2
}

/// Change this process's CF_* flags; every later request carries them (a process started
/// without a parent learns that it is WoW64 only once its main image is mapped, after its
/// first registry requests: patch 0091).
pub fn set_flags(flags: u32) {
    FLAGS.store(flags, Ordering::Relaxed);
}

// Per-thread state in one pthread-specific word (no allocation, signal safe):
// bits 0..15 channel A + 1, 16..31 channel B + 1, 32..39 depth, 40..47 slow-reply streak.
const A_SHIFT: u32 = 0;
const B_SHIFT: u32 = 16;
const D_SHIFT: u32 = 32;
const S_SHIFT: u32 = 40;
const TAG: usize = 1 << 63; // never zero (a zero value would not run the destructor)

fn tls_get() -> usize {
    let k = KEY.load(Ordering::Relaxed);
    // SAFETY: valid key once the ring is open.
    let v = unsafe { libc::pthread_getspecific(k as libc::pthread_key_t) } as usize;
    if v == 0 { TAG } else { v }
}
fn tls_set(v: usize) {
    let k = KEY.load(Ordering::Relaxed);
    // SAFETY: valid key; the value is a plain word, never dereferenced.
    unsafe { libc::pthread_setspecific(k as libc::pthread_key_t, v as *const core::ffi::c_void) };
}
#[inline]
fn field(v: usize, shift: u32) -> usize {
    (v >> shift) & 0xffff
}
#[inline]
fn with_field(v: usize, shift: u32, x: usize) -> usize {
    (v & !(0xffff << shift)) | ((x & 0xffff) << shift)
}

/// pthread key destructor: give the thread's channels back.
unsafe extern "C" fn thread_gone(v: *mut core::ffi::c_void) {
    let v = v as usize;
    if let Some(r) = ring() {
        for shift in [A_SHIFT, B_SHIFT] {
            let c = field(v, shift);
            if c != 0 {
                release(&r, c - 1);
            }
        }
    }
}

fn release(r: &Ring, ch: usize) {
    if ch < CHANNELS {
        r.ch32(ch, C_STATE).store(IDLE, Ordering::Relaxed);
        // (the next owner may be a process that never defers: it must not inherit a slot)
        r.ch32(ch, C_DSLOT).store(0, Ordering::Relaxed);
        r.ch32(ch, C_OWNER).store(0, Ordering::Release);
    }
}

/// Claim a free channel for this process (scanning from a per-thread start point).
fn claim(r: &Ring) -> Option<usize> {
    let me = MY_PID.load(Ordering::Relaxed);
    let start = crate::host::thread_number().wrapping_mul(0x9e37) % CHANNELS;
    for k in 0..CHANNELS {
        let ch = (start + k) % CHANNELS;
        let owner = r.ch32(ch, C_OWNER);
        if owner.load(Ordering::Relaxed) == 0
            && owner
                .compare_exchange(0, me, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            r.ch32(ch, C_WINPID)
                .store(WIN_PID.load(Ordering::Relaxed), Ordering::Relaxed);
            r.ch32(ch, C_FLAGS)
                .store(FLAGS.load(Ordering::Relaxed), Ordering::Relaxed);
            r.ch32(ch, C_DSLOT).store(0, Ordering::Relaxed);
            r.ch32(ch, C_STATE).store(IDLE, Ordering::Release);
            COUNTS[4].fetch_add(1, Ordering::Relaxed);
            return Some(ch);
        }
    }
    None
}

/// Post the channel's current part and wait for the server's answer; returns the reply kind.
fn exchange(r: &Ring, ch: usize, spin: bool) -> (u32, bool) {
    let state = r.ch32(ch, C_STATE);
    let waits = r.ch32(ch, C_WAITS);
    state.store(REQUEST, Ordering::Release);
    r.pending(ch / 64)
        .fetch_or(1u64 << (ch % 64), Ordering::AcqRel);
    fence(Ordering::SeqCst);
    if r.a32(H_SLEEPING).load(Ordering::Relaxed) != 0 {
        r.a32(H_DOORBELL).fetch_add(1, Ordering::Release);
        wake(r.a32(H_DOORBELL));
    }
    let mut fast = false;
    let t0 = now_ns();
    if spin {
        'spin: loop {
            for _ in 0..64 {
                if state.load(Ordering::Acquire) == REPLY {
                    fast = true;
                    break 'spin;
                }
                core::hint::spin_loop();
            }
            if now_ns().saturating_sub(t0) >= SPIN_NS {
                break;
            }
        }
    }
    if fast {
        COUNTS[2].fetch_add(1, Ordering::Relaxed);
    } else {
        // (`fast` is set again below when a sleep still ended within the budget)
        COUNTS[3].fetch_add(1, Ordering::Relaxed);
        waits.store(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        while state.load(Ordering::Acquire) != REPLY {
            if r.a32(H_STOP).load(Ordering::Relaxed) != 0 {
                waits.store(0, Ordering::Relaxed);
                return (PART_ERR, false);
            }
            // a second at a time: a server that died never answers (it is checked, not trusted)
            wait_timeout(state, REQUEST, 1_000_000_000);
            if state.load(Ordering::Acquire) != REPLY
                && now_ns().saturating_sub(t0) > 1_000_000_000
                && server_gone(r)
            {
                waits.store(0, Ordering::Relaxed);
                return (PART_ERR, false);
            }
        }
        waits.store(0, Ordering::Relaxed);
        fast = now_ns().saturating_sub(t0) < SPIN_NS;
    }
    COUNTS[1].fetch_add(1, Ordering::Relaxed);
    (r.ch32(ch, C_KIND).load(Ordering::Acquire), fast)
}

/// A gather list entry (C: `struct vmm_srv_iov`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iov {
    pub ptr: *const u8,
    pub len: u32,
    pub pad: u32,
}

/// Send the request made of `iov` and copy the reply into `out` (up to `cap` bytes).
/// Returns the reply's whole length (which may exceed `cap`: then call [`rest`] before any
/// other call on this thread), or a negative value when the server could not be reached.
///
/// # Safety
/// `iov` points to `n` entries whose buffers are valid; `out` is valid for `cap` bytes.
pub unsafe fn call(iov: *const Iov, n: usize, out: *mut u8, cap: usize) -> i64 {
    let Some(r) = ring() else { return -1 };
    // D (dclose.rs; one relaxed load while off): a close that can wait is answered here
    let local_ok = cap >= REP_HEADER + FIXED;
    let mut dq = None;
    if DQ.on() {
        // SAFETY: per this function's contract.
        dq = unsafe { dq_describe(iov, n) };
        if dq.is_none() {
            // a request this module cannot read (not the bridge's shape): whatever handle it
            // names, a later close of it must be a request
            DQ.forget_all();
        }
        if let Some(q) = &dq
            && let crate::dclose::Verdict::Local(status) = DQ.before(&r, q, local_ok)
        {
            // the reply the server would send: its header (status, no data, no extra, no
            // close list) and an empty reply struct
            let mut rep = [0u8; REP_HEADER + FIXED];
            put32(&mut rep, 0, status);
            // SAFETY: `out` is valid for `cap` bytes and `local_ok` says they are enough.
            unsafe { core::ptr::copy_nonoverlapping(rep.as_ptr(), out, rep.len()) };
            return rep.len() as i64;
        }
    }
    COUNTS[0].fetch_add(1, Ordering::Relaxed);
    // SAFETY: per this function's contract.
    unsafe { count_op(iov, n) };
    let t0 = if vmmate_bstats::enabled() {
        now_ns()
    } else {
        0
    };
    let mut v = tls_get();
    let depth = (v >> D_SHIFT) & 0xff;
    let shift = match depth {
        0 => A_SHIFT,
        1 => B_SHIFT,
        _ => return -2, // a third nesting level: the bridge blocks signals and retries
    };
    let mut c = field(v, shift);
    if c == 0 {
        match claim(&r) {
            Some(ch) => {
                c = ch + 1;
                v = with_field(v, shift, c);
            }
            None => return -3,
        }
    }
    let ch = c - 1;
    // depth + 1 while we use the channel (a signal handler that calls nests on channel B)
    tls_set((v & !(0xff << D_SHIFT)) | ((depth + 1) << D_SHIFT));

    // SAFETY: per this function's contract.
    let res = unsafe { run(&r, ch, iov, n, out, cap, v) };
    if let Some(q) = &dq {
        let mut rep = [0u8; REP_HEADER + FIXED];
        let got = local_ok && res.0 >= rep.len() as i64;
        if got {
            // SAFETY: `run` copied at least these many bytes of the reply into `out`.
            unsafe { core::ptr::copy_nonoverlapping(out, rep.as_mut_ptr(), rep.len()) };
        }
        DQ.after(
            q,
            got.then(|| (get32(&rep, 0).unwrap_or(0), &rep[REP_HEADER..])),
        );
    }
    let mut v2 = tls_get();
    v2 = (v2 & !(0xff << D_SHIFT)) | (depth << D_SHIFT);
    // slow-reply streak (bits 40..47): spin only while replies come back within the budget
    // after 8 slow replies in a row the thread stops spinning, and tries again every 16th call
    let streak = (v2 >> S_SHIFT) & 0xff;
    let streak = match res.1 {
        true => 0,
        false if streak >= 255 => 8,
        false => streak + 1,
    };
    v2 = (v2 & !(0xff << S_SHIFT)) | (streak << S_SHIFT);
    tls_set(v2);
    if t0 != 0 {
        use vmmate_bstats::col;
        let row = vmmate_bstats::unix::row();
        row.add(col::SRV, 1);
        row.add(if res.1 { col::SRV_FAST } else { col::SRV_SLOW }, 1);
        row.add(col::SRV_NS, now_ns().saturating_sub(t0));
    }
    res.0
}

unsafe fn run(
    r: &Ring,
    ch: usize,
    iov: *const Iov,
    n: usize,
    out: *mut u8,
    cap: usize,
    v: usize,
) -> (i64, bool) {
    // SAFETY: per `call`'s contract.
    let iov = unsafe { core::slice::from_raw_parts(iov, n) };
    let total: usize = iov.iter().map(|e| e.len as usize).sum();
    if total > MESSAGE_MAX {
        return (-4, true);
    }
    // a thread whose recent replies were all slow (8 in a row) sleeps at once
    let streak = (v >> S_SHIFT) & 0xff;
    let spin = streak < 8 || streak.is_multiple_of(16);
    let pay = r.payload(ch);
    let (mut seg, mut seg_off, mut sent) = (0usize, 0usize, 0usize);
    let mut fast_all = true;
    // the flags as they are now (set_flags); published with the request by exchange's Release
    r.ch32(ch, C_FLAGS)
        .store(FLAGS.load(Ordering::Relaxed), Ordering::Relaxed);
    if DQ.on() {
        // this process's slot: the server empties it in front of the request
        r.ch32(ch, C_DSLOT)
            .store(DQ.publish_word(r), Ordering::Relaxed);
    }
    loop {
        // fill one part
        let mut part = 0usize;
        while part < PAYLOAD && seg < iov.len() {
            let e = iov[seg];
            let take = (e.len as usize - seg_off).min(PAYLOAD - part);
            if take > 0 {
                // SAFETY: source valid per contract; destination inside the channel payload.
                unsafe { core::ptr::copy_nonoverlapping(e.ptr.add(seg_off), pay.add(part), take) };
            }
            part += take;
            seg_off += take;
            if seg_off == e.len as usize {
                seg += 1;
                seg_off = 0;
            }
        }
        r.ch32(ch, C_KIND).store(PART_REQ, Ordering::Relaxed);
        r.ch32(ch, C_PART_LEN).store(part as u32, Ordering::Relaxed);
        r.ch32(ch, C_PART_OFF).store(sent as u32, Ordering::Relaxed);
        r.ch32(ch, C_TOTAL).store(total as u32, Ordering::Relaxed);
        sent += part;
        let (kind, fast) = exchange(r, ch, spin);
        fast_all &= fast;
        match kind {
            PART_ACK if sent < total => continue,
            PART_REP => break,
            _ => return (-5, fast_all),
        }
    }
    // the first reply part is in the channel
    let rtotal = r.ch32(ch, C_TOTAL).load(Ordering::Relaxed) as usize;
    if rtotal > MESSAGE_MAX {
        return (-6, fast_all);
    }
    let mut got = 0usize;
    loop {
        let plen = (r.ch32(ch, C_PART_LEN).load(Ordering::Relaxed) as usize).min(PAYLOAD);
        let poff = r.ch32(ch, C_PART_OFF).load(Ordering::Relaxed) as usize;
        if poff != got || got + plen > rtotal {
            return (-7, fast_all);
        }
        let copy = plen.min(cap.saturating_sub(got));
        if copy > 0 {
            // SAFETY: destination valid for cap bytes; source inside the payload.
            unsafe { core::ptr::copy_nonoverlapping(pay, out.add(got), copy) };
        }
        got += plen;
        if got >= rtotal || got >= cap {
            break;
        }
        r.ch32(ch, C_KIND).store(PART_PULL, Ordering::Relaxed);
        r.ch32(ch, C_PART_OFF).store(got as u32, Ordering::Relaxed);
        let (kind, fast) = exchange(r, ch, spin);
        fast_all &= fast;
        if kind != PART_REP {
            return (-5, fast_all);
        }
    }
    (rtotal as i64, fast_all)
}

/// Copy the whole reply of this thread's last call (which did not fit) into `out` (`total`
/// bytes, as `call` returned). Returns `total`, or a negative value.
///
/// # Safety
/// `out` is valid for `total` bytes.
pub unsafe fn rest(out: *mut u8, total: usize) -> i64 {
    let Some(r) = ring() else { return -1 };
    let v = tls_get();
    let depth = (v >> D_SHIFT) & 0xff;
    let c = field(v, if depth == 0 { A_SHIFT } else { B_SHIFT });
    if c == 0 {
        return -1;
    }
    let ch = c - 1;
    // busy while we pull (a signal handler that calls meanwhile nests on the other channel)
    tls_set((v & !(0xff << D_SHIFT)) | ((depth + 1) << D_SHIFT));
    // SAFETY: per this function's contract.
    let res = unsafe { pull_all(&r, ch, out, total) };
    tls_set(v);
    res
}

unsafe fn pull_all(r: &Ring, ch: usize, out: *mut u8, total: usize) -> i64 {
    let pay = r.payload(ch);
    let mut got = 0usize;
    while got < total {
        r.ch32(ch, C_KIND).store(PART_PULL, Ordering::Relaxed);
        r.ch32(ch, C_PART_OFF).store(got as u32, Ordering::Relaxed);
        let (kind, _) = exchange(r, ch, false);
        if kind != PART_REP {
            return -5;
        }
        let plen = (r.ch32(ch, C_PART_LEN).load(Ordering::Relaxed) as usize).min(PAYLOAD);
        if r.ch32(ch, C_PART_OFF).load(Ordering::Relaxed) as usize != got
            || got + plen > total
            || plen == 0
        {
            return -7;
        }
        // SAFETY: destination valid for total bytes.
        unsafe { core::ptr::copy_nonoverlapping(pay, out.add(got), plen) };
        got += plen;
    }
    total as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-operation counts (INST1's census): one per request by the header's first word, a
    /// short or missing header never read. Counted in the test's own array: the process-wide
    /// counts also see the requests of the tests running beside it.
    #[test]
    fn requests_count_by_operation() {
        let counts: [AtomicU64; OPS] = [const { AtomicU64::new(0) }; OPS];
        let count = |op: u32| counts[(op as usize).min(OPS - 1)].load(Ordering::Relaxed);
        let head = |op: u32| {
            let mut h = [0u8; crate::proto::MSG_HEADER];
            h[..4].copy_from_slice(&op.to_le_bytes());
            h
        };
        let send = |h: &[u8]| {
            let iov = [Iov {
                ptr: h.as_ptr(),
                len: h.len() as u32,
                pad: 0,
            }];
            // SAFETY: one entry over a live slice.
            unsafe { count_op_in(&counts, iov.as_ptr(), 1) };
        };
        let (open, close) = (crate::proto::OP_OPEN_KEY, crate::proto::OP_CLOSE_HANDLE);
        send(&head(open));
        send(&head(close));
        send(&head(close));
        send(&head(OPS as u32 + 7));
        send(&head(u32::MAX));
        send(&head(open)[..3]);
        // SAFETY: a null list and an empty one are refused before anything is read.
        unsafe {
            count_op_in(&counts, core::ptr::null(), 1);
            count_op_in(&counts, core::ptr::NonNull::dangling().as_ptr(), 0);
        }
        assert_eq!(count(open), 1);
        assert_eq!(count(close), 2);
        assert_eq!(count(u32::MAX), 2);
        assert_eq!(
            counts
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .sum::<u64>(),
            5
        );
    }

    /// The switch: off, a request is not looked at; on, it is counted in the process-wide counts.
    #[test]
    fn requests_count_only_while_on() {
        let h = [0xffu8; crate::proto::MSG_HEADER];
        let iov = [Iov {
            ptr: h.as_ptr(),
            len: h.len() as u32,
            pad: 0,
        }];
        let before = op_count(u32::MAX);
        count_ops(true);
        // SAFETY: one entry over a live slice.
        unsafe { count_op(iov.as_ptr(), 1) };
        assert!(op_count(u32::MAX) > before);
        count_ops(false);
        assert_eq!(OPS_ON.load(Ordering::Relaxed), 0);
    }

    /// The handles a stand-in server has for the one test process, and what it was asked.
    #[derive(Default)]
    struct Model {
        open: Vec<bool>,
        requests: u64,
        close_requests: u64,
        applied: u64,
        refused: u64,
    }
    impl Model {
        fn close(&mut self, h: u32) -> u32 {
            match native_index(h).and_then(|i| self.open.get_mut(i as usize)) {
                Some(o) if *o => {
                    *o = false;
                    0
                }
                _ => crate::dclose::STATUS_INVALID_HANDLE,
            }
        }
        /// One single-part request on channel `ch`, as server/mod.rs serves it: the sender's
        /// slot first (server/dq.rs), then the operation.
        fn serve(&mut self, r: &Ring, ch: usize) {
            let mut msg = [0u8; MSG_HEADER + FIXED];
            let len = r.ch32(ch, C_PART_LEN).load(Ordering::Relaxed) as usize;
            // SAFETY: the payload holds PAYLOAD bytes; at most msg.len() are copied.
            unsafe {
                core::ptr::copy_nonoverlapping(r.payload(ch), msg.as_mut_ptr(), len.min(msg.len()))
            };
            let word = r.ch32(ch, C_DSLOT).load(Ordering::Relaxed) as usize;
            let mut kind = PART_REP;
            if word != 0 {
                let s = word - 1;
                let owner = r.ch32(ch, C_OWNER).load(Ordering::Relaxed);
                if s >= DQ_SLOTS || r.dq32(s, DQ_OWNER).load(Ordering::Relaxed) != owner {
                    kind = PART_ERR;
                } else {
                    // server/dq.rs apply: mark, close, clear, then the count
                    for i in 0..DQ_DEPTH {
                        let w = r.dq32(s, DQ_VALUES + 4 * i);
                        let v = w.load(Ordering::SeqCst);
                        if v == 0
                            || w.compare_exchange(
                                v,
                                v | DQ_TAKEN,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            )
                            .is_err()
                        {
                            continue;
                        }
                        match self.close(v) {
                            0 => self.applied += 1,
                            _ => self.refused += 1,
                        }
                        w.store(0, Ordering::SeqCst);
                        r.dq32(s, DQ_COUNT).fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            self.requests += 1;
            let mut rep = [0u8; REP_HEADER + FIXED];
            match get32(&msg, 0).unwrap() {
                OP_OPEN_KEY => {
                    let i = self.open.iter().position(|o| !o).unwrap_or(self.open.len());
                    if i == self.open.len() {
                        self.open.push(true);
                    } else {
                        self.open[i] = true;
                    }
                    put32(&mut rep, REP_HEADER + 8, native_handle(i as u32));
                }
                OP_CLOSE_HANDLE => {
                    self.close_requests += 1;
                    let st = self.close(get32(&msg, MSG_HEADER + 12).unwrap());
                    put32(&mut rep, 0, st);
                }
                _ => {}
            }
            // SAFETY: the reply fits the payload.
            unsafe { core::ptr::copy_nonoverlapping(rep.as_ptr(), r.payload(ch), rep.len()) };
            r.ch32(ch, C_KIND).store(kind, Ordering::Relaxed);
            r.ch32(ch, C_PART_OFF).store(0, Ordering::Relaxed);
            r.ch32(ch, C_PART_LEN)
                .store(rep.len() as u32, Ordering::Relaxed);
            r.ch32(ch, C_TOTAL)
                .store(rep.len() as u32, Ordering::Relaxed);
            r.ch32(ch, C_STATE).store(REPLY, Ordering::Release);
            fence(Ordering::SeqCst);
            if r.ch32(ch, C_WAITS).load(Ordering::Relaxed) != 0 {
                wake(r.ch32(ch, C_STATE));
            }
        }
    }

    /// One request through the real [`call`]: (status, the handle in the reply).
    fn request(op: u32, fields: &[(usize, u32)], cap: usize) -> (u32, u32) {
        let mut head = [0u8; MSG_HEADER];
        put32(&mut head, 0, op);
        let mut fixed = [0u8; FIXED];
        for &(o, v) in fields {
            put32(&mut fixed, o, v);
        }
        let iov = [&head[..], &fixed[..]].map(|b| Iov {
            ptr: b.as_ptr(),
            len: b.len() as u32,
            pad: 0,
        });
        let mut out = [0u8; 256];
        // SAFETY: two entries over live arrays; `out` holds `cap` bytes (cap <= 256).
        let n = unsafe { call(iov.as_ptr(), 2, out.as_mut_ptr(), cap.min(out.len())) };
        assert_eq!(n, (REP_HEADER + FIXED) as i64, "op {op}");
        (
            get32(&out, 0).unwrap(),
            get32(&out, REP_HEADER + 8).unwrap_or(0),
        )
    }

    /// Deferred closes through the real client (`open`, `call`, the process's `DQ`) against a
    /// stand-in server on a real ring file: a deferrable close and a second close send
    /// nothing, every request publishes the slot, the idle ping empties it, a reused value
    /// closes again, and with four threads opening and closing while a fifth sends requests
    /// every close reaches the server exactly once and no open is ever given a live value. The only test that opens the ring (the
    /// client's state is the process's).
    #[test]
    fn deferred_closes_through_the_ring() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        const INVALID: u32 = crate::dclose::STATUS_INVALID_HANDLE;
        let path = std::env::temp_dir().join(format!("vmm-dq-ring-{}", std::process::id()));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(TOTAL_SIZE as u64).unwrap();
        let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path of a file of TOTAL_SIZE bytes.
        let base = unsafe { ring_base(crate::srvshm::Source::Paths, cpath.as_ptr()) };
        assert!(!base.is_null());
        let r = Ring { base };
        r.a32(H_VERSION).store(VERSION, Ordering::Relaxed);
        r.a64(H_SERVER_START).store(77, Ordering::Relaxed);
        r.a32(H_FEATURES).store(HF_DCLOSE, Ordering::Relaxed);
        r.a64(H_MAGIC).store(MAGIC, Ordering::Release);
        let model = Arc::new(Mutex::new(Model::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let (model, stop) = (model.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    for wi in 0..CHANNELS / 64 {
                        let mut bits = r.pending(wi).swap(0, Ordering::AcqRel);
                        while bits != 0 {
                            let ch = wi * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if r.ch32(ch, C_STATE).load(Ordering::Acquire) == REQUEST {
                                model.lock().unwrap().serve(&r, ch);
                            }
                        }
                    }
                    std::thread::yield_now();
                }
            })
        };
        // the switch first, the ring afterwards: deferral starts with the ring
        assert!(!dq_wanted());
        dq_want();
        assert!(dq_wanted() && !DQ.on());
        // the ring is a file here: `open` maps it by path only with VMMATE_SRV_SHM=0 (on by
        // default, a client maps the wineserver's objects and never a path)
        let opened = {
            let _g = crate::srvshm::tests::lock();
            let off = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"0"[..]);
            let _off = crate::shmobj::set_decision_for_tests(&off);
            // SAFETY: a NUL-terminated path.
            unsafe { open(cpath.as_ptr(), 77, 0x40, 0) }
        };
        assert!(opened);
        // (the slot is claimed by the first request, before any reply is recorded)
        assert!(DQ.on() && DQ.slot_word() == 0);
        let stats = |m: &Mutex<Model>| {
            let m = m.lock().unwrap();
            (m.requests, m.close_requests, m.applied, m.refused)
        };
        let full = REP_HEADER + FIXED;
        let (st, h) = request(OP_OPEN_KEY, &[], full);
        assert_eq!((st, h), (0, native_handle(0)));
        // answered here: no request, the value waits in the slot, the mirror must miss
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full), (0, 0));
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, INVALID);
        assert_eq!(stats(&model), (1, 0, 0, 0));
        assert!(DQ.slot_word() != 0 && dq_queued(h) && !dq_queued(native_handle(1)));
        // the idle ping: one request, the close done in front of it; then nothing to send
        assert!(dq_idle_flush());
        assert!(!dq_queued(h) && !dq_idle_flush());
        assert_eq!(stats(&model), (2, 0, 1, 0));
        // after the flush a close of the value is a request again
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, INVALID);
        assert_eq!(stats(&model), (3, 1, 1, 0));
        // the server hands the value out again; the new handle closes, once
        assert_eq!(request(OP_OPEN_KEY, &[], full), (0, h));
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, 0);
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, INVALID);
        // any request carries the queue: the next open gets the freed value back
        assert_eq!(request(OP_OPEN_KEY, &[], full), (0, h));
        assert_eq!(stats(&model), (5, 1, 2, 0));
        // an inheritable handle is not this module's to defer: its close is a request
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, 0);
        assert!(dq_idle_flush());
        let (_, hi) = request(OP_OPEN_KEY, &[(20, 2)], full);
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, hi)], full).0, 0);
        assert_eq!(stats(&model).1, 2);
        assert!(!dq_idle_flush());
        // a request in a shape this module cannot read: whatever it named, the
        // process's recorded handles are forgotten, so the next close is a request
        let (_, h2) = request(OP_OPEN_KEY, &[], full);
        let mut head = [0u8; MSG_HEADER];
        put32(&mut head, 0, OP_PING);
        let one = [Iov {
            ptr: head.as_ptr(),
            len: MSG_HEADER as u32,
            pad: 0,
        }];
        let mut o = [0u8; 256];
        // SAFETY: one entry over a live array; `o` holds `full` bytes.
        assert!(unsafe { call(one.as_ptr(), 1, o.as_mut_ptr(), full) } >= 0);
        let sent = stats(&model).1;
        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h2)], full).0, 0);
        assert_eq!(stats(&model).1, sent + 1, "the close went to the server");
        // several threads open, close and close again while another one sends requests
        let before = stats(&model);
        let busy = Arc::new(AtomicBool::new(true));
        let sender = {
            let busy = busy.clone();
            std::thread::spawn(move || {
                let (st, keep) = request(OP_OPEN_KEY, &[(20, 2)], full);
                assert_eq!(st, 0);
                let mut n = 0u64;
                while busy.load(Ordering::Acquire) {
                    assert_eq!(request(OP_PING, &[(12, keep)], full).0, 0);
                    n += 1;
                }
                assert_eq!(request(OP_CLOSE_HANDLE, &[(12, keep)], full).0, 0);
                n
            })
        };
        const ROUNDS: u64 = 3000;
        let workers: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || {
                    for i in 0..ROUNDS {
                        let (st, h) = request(OP_OPEN_KEY, &[], full);
                        assert_eq!(st, 0);
                        assert_eq!(request(OP_CLOSE_HANDLE, &[(12, h)], full).0, 0, "round {i}");
                        // (no second close here: once the server took the first, the value
                        // may be another thread's new handle, with or without deferral)
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        busy.store(false, Ordering::Release);
        assert!(sender.join().unwrap() > 0);
        dq_idle_flush();
        let after = stats(&model);
        // every one of the 4 x ROUNDS + 1 closes was done once: by a request or from the slot
        let closed = (after.1 - before.1) + (after.2 - before.2);
        assert_eq!(closed, 4 * ROUNDS + 1);
        assert_eq!(after.3, 0, "nothing in the slot was refused");
        assert!(model.lock().unwrap().open.iter().all(|o| !o));
        assert!(after.2 - before.2 > ROUNDS, "most closes were deferred");
        assert_eq!(
            DQ.count(crate::dclose::ctr::DCLOSE),
            after.2,
            "what was answered here is what the server took"
        );
        stop.store(true, Ordering::Release);
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
