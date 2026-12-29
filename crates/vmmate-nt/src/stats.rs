// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Per-thread system-call counters in a shared file (`VMMATE_NT_STATS=<dir>`), read by
//! scripts/nt-stats.py.
//!
//! Each thread owns a row (claimed on first use, returned when it exits) and bumps its own
//! counters with plain loads and stores: no atomic read-modify-write, no shared cache line,
//! no flush. Row 0 is the overflow row shared with atomic adds by threads that found no free
//! row. The reader sums all rows (a returned row keeps its counts; its next owner adds to them).
//!
//! Layout (little endian; version 1):
//!
//! | offset | contents |
//! |---|---|
//! | 0 | magic `VMMNTST1`, u32 version, u32 pid, u32 rows, u32 cols, u32 counters, u32 names_off, u32 names_size, u32 routes_off, u32 rows_off, u32 flags |
//! | 64 | u64 x 2: bitmap of claimed rows |
//! | 256 | image name (ASCII, NUL-terminated) |
//! | 4096 | names area (shm.rs) |
//! | routes_off | u8 per id: 0 Wine, 1 Rust, 2 Rust with forced fallback, 3 Rust verified |
//! | rows_off | rows x cols x counters u32 |
//!
//! Columns are system-call ids (`table << 12 | index`, tables 0 and 1).

use crate::shm::{self, Mapping};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const MAGIC: &[u8; 8] = b"VMMNTST1";
pub const ROWS: usize = 128;
pub const COLS: usize = 2 * crate::abi::MAX_ENTRIES;
pub const COUNTERS: usize = 4;
/// Every dispatch (only with `VMMATE_NT_COUNT=1`: the hook sees all calls).
pub const CALLS: usize = 0;
/// Served by Rust.
pub const RUST: usize = 1;
/// Reached a Rust entry and was handed to Wine (unsupported argument shape, forced fallback).
pub const FALLBACK: usize = 2;
/// Verify mode found a difference.
pub const VDIFF: usize = 3;

pub const ROUTE_WINE: u8 = 0;
pub const ROUTE_RUST: u8 = 1;
pub const ROUTE_FALLBACK: u8 = 2;
pub const ROUTE_VERIFY: u8 = 3;

const NAMES_OFF: usize = shm::PAGE;
const ROUTES_OFF: usize = NAMES_OFF + shm::NAMES_SIZE;
const ROWS_OFF: usize = ROUTES_OFF + COLS;
const ROW_BYTES: usize = COLS * COUNTERS * 4;
pub const SIZE: usize = ROWS_OFF + ROWS * ROW_BYTES;
const BITMAP_OFF: usize = 64;

static FILE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

pub fn enabled() -> bool {
    !FILE.load(Ordering::Relaxed).is_null()
}

fn mapping() -> Option<Mapping> {
    let p = FILE.load(Ordering::Acquire);
    (!p.is_null()).then_some(Mapping {
        base: p,
        size: SIZE,
    })
}

/// Creates the process's counters file. `flags`: 1 = every call counted, 2 = Rust routing on.
pub fn open(dir: &[u8], flags: u32) -> bool {
    let Some(m) = shm::create(dir, b"ntstats", SIZE) else {
        return false;
    };
    let mut h = [0u8; 48];
    h[..8].copy_from_slice(MAGIC);
    let words = [
        1u32,
        // SAFETY: plain libc call.
        unsafe { libc::getpid() } as u32,
        ROWS as u32,
        COLS as u32,
        COUNTERS as u32,
        NAMES_OFF as u32,
        shm::NAMES_SIZE as u32,
        ROUTES_OFF as u32,
        ROWS_OFF as u32,
        flags,
    ];
    for (i, w) in words.iter().enumerate() {
        h[8 + 4 * i..12 + 4 * i].copy_from_slice(&w.to_le_bytes());
    }
    // SAFETY: fresh mapping of SIZE bytes; row 0 (overflow) marked claimed.
    unsafe {
        m.write(0, &h);
        (*(m.base.add(BITMAP_OFF) as *const AtomicU64)).store(1, Ordering::Relaxed);
    }
    FILE.store(m.base, Ordering::Release);
    true
}

/// Records a system call's name.
pub fn name(id: u32, name: &[u8]) {
    if let Some(m) = mapping() {
        // SAFETY: the file has a names area at NAMES_OFF.
        unsafe { shm::add_name(&m, NAMES_OFF, id, name) };
    }
}

/// Records how `id` is routed.
pub fn route(id: u32, route: u8) {
    if let Some(m) = mapping()
        && (id as usize) < COLS
    {
        // SAFETY: within the routes area.
        unsafe { m.write(ROUTES_OFF + id as usize, &[route]) };
    }
}

pub fn set_image(name: &[u8]) {
    if let Some(m) = mapping() {
        let n = name.len().min(shm::IMAGE_LEN - 1);
        // SAFETY: within the header; written once at start.
        unsafe { m.write(shm::IMAGE_OFF, &name[..n]) };
    }
}

fn claim_row(m: &Mapping) -> u32 {
    for w in 0..ROWS / 64 {
        // SAFETY: the bitmap words are in the header.
        let word = unsafe { &*(m.base.add(BITMAP_OFF + 8 * w) as *const AtomicU64) };
        let mut cur = word.load(Ordering::Relaxed);
        while cur != u64::MAX {
            let bit = (!cur).trailing_zeros();
            match word.compare_exchange_weak(
                cur,
                cur | 1 << bit,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return (w * 64) as u32 + bit,
                Err(c) => cur = c,
            }
        }
    }
    0
}

/// Returns a thread's row to the free set (pthread key destructor, thread.rs).
pub fn release_row(row_plus_one: u32) {
    if row_plus_one <= 1 {
        return;
    }
    if let Some(m) = mapping() {
        let r = (row_plus_one - 1) as usize;
        // SAFETY: the bitmap words are in the header.
        let word = unsafe { &*(m.base.add(BITMAP_OFF + 8 * (r / 64)) as *const AtomicU64) };
        word.fetch_and(!(1u64 << (r % 64)), Ordering::Release);
    }
}

/// Adds one to counter `which` of system call `id` for the calling thread.
#[inline]
pub fn bump(id: u32, which: usize) {
    add(id, which, 1);
}

/// M0 (docs/designs/inproc-msgqueue-afd.md §6): counters that are not system calls ride in
/// table 0 columns above every real ntdll system call (`PSEUDO_BASE + k`, named
/// [`pseudo::NAMES`]), so the readers that already take per-second deltas by name
/// (scripts/nt-stats.py, perf-cliff's `nt_delta`) show them with no change. Only the CALLS
/// counter is used; a duration column adds microseconds instead of 1.
pub const PSEUDO_BASE: u32 = 0xe00;

pub mod pseudo {
    /// AFD (net/afd.rs): the ioctl split and the fast path's answers and reasons.
    pub const AFD_RECVMSG: u32 = 0;
    pub const AFD_SENDMSG: u32 = 1;
    pub const AFD_POLL: u32 = 2;
    pub const AFD_POLL0: u32 = 3;
    pub const AFD_OTHER: u32 = 4;
    pub const AFD_FAST_RECV: u32 = 5;
    pub const AFD_FAST_EAGAIN: u32 = 6;
    pub const AFD_FAST_ERROR: u32 = 7;
    pub const AFD_SLOW_NOTABLE: u32 = 8;
    pub const AFD_SLOW_NOSLOT: u32 = 9;
    pub const AFD_SLOW_GEN: u32 = 10;
    pub const AFD_SLOW_ARGS: u32 = 11;
    /// Plus the server's reason (net/afd.rs `reason::*`, 1..=11). Reason 0 never occurs, so its
    /// column counts the stream reads redone through the server (net/afd.rs `F_STREAM`).
    pub const AFD_SLOW_SRV: u32 = 12;
    pub const AFD_FAST_EAGAIN_STREAM: u32 = AFD_SLOW_SRV;
    pub const AFD_VERIFY_OK: u32 = 24;
    pub const AFD_VERIFY_DIFF: u32 = 25;
    /// win32u check_queue_bits (qstat.rs): served in the process, then why not
    pub const Q_LOCAL: u32 = 26;
    pub const Q_PENDING: u32 = 27;
    /// + the kept request kind (qstat.rs `kept::*`, 0..=5)
    pub const Q_PENDING_KIND: u32 = 28;
    pub const Q_INTERNAL: u32 = 34;
    pub const Q_MASK: u32 = 35;
    pub const Q_HUNG: u32 = 36;
    pub const Q_STATUS: u32 = 37;
    /// + the QS bit (0..=12) that was signalled / needed clearing
    pub const Q_SIGNAL_BIT: u32 = 38;
    pub const Q_CLEAR_BIT: u32 = 51;
    /// get_message round trips (qstat.rs): count, microseconds, histograms
    pub const GM_CALLS: u32 = 64;
    pub const GM_BATCHED: u32 = 65;
    pub const GM_TOTAL_US: u32 = 66;
    pub const GM_WAKE_US: u32 = 67;
    pub const GM_SRV_US: u32 = 68;
    pub const GM_BACK_US: u32 = 69;
    /// + bucket (0: < 10 us, 1: < 100 us, 2: < 1 ms, 3: < 10 ms, 4: more)
    pub const GM_TOTAL_HIST: u32 = 70;
    pub const GM_WAKE_HIST: u32 = 75;
    /// msgq/ (docs/designs/inproc-msgqueue-afd.md §5): posts, and why a post went to the server
    pub const MSGQ_FIRST: u32 = 80;
    pub const MSGQ_POST: u32 = 80;
    pub const MSGQ_POST_NOAREA: u32 = 81;
    pub const MSGQ_POST_SRVPOSTED: u32 = 82;
    pub const MSGQ_POST_FULL: u32 = 83;
    pub const MSGQ_POST_STALE: u32 = 84;
    pub const MSGQ_WAKE: u32 = 85;
    /// a local answer to a peek, and a peek with a local match that asked the server first
    pub const MSGQ_PEEK: u32 = 86;
    pub const MSGQ_SERVER_FIRST: u32 = 87;
    pub const MSGQ_DROP_GONE: u32 = 88;
    pub const MSGQ_TIMER_SET: u32 = 89;
    pub const MSGQ_TIMER_FIRED: u32 = 90;
    pub const MSGQ_WAIT: u32 = 91;
    pub const MSGQ_DETACH: u32 = 92;
    pub const MSGQ_VERIFY_OK: u32 = 93;
    pub const MSGQ_VERIFY_DIFF: u32 = 94;
    pub const MSGQ_END: u32 = 95;
    /// sys/wait.rs: why a wait took Wine's route, one count per fallback call of
    /// `NtWaitForSingleObject`, `NtWaitForMultipleObjects` and `NtSignalAndWaitForSingleObject`
    /// (docs/designs/k3-wine-route-plan.md step 1). OFF: the switch or a forced fallback;
    /// FORWARD: K3 handed a local wait to the server (promoted object, mixed wait-all); SHAPE: an
    /// argument shape Wine checks (count, null array, no signal handle); then the kind of the
    /// server handle waited on (the K2 mirror's type; a wait on several takes the first kind in
    /// this order: pseudo handle, process, thread, sync object, file, other, unknown).
    pub const WAIT_FB_OFF: u32 = 95;
    pub const WAIT_FB_FORWARD: u32 = 96;
    pub const WAIT_FB_SHAPE: u32 = 97;
    pub const WAIT_FB_PSEUDO: u32 = 98;
    pub const WAIT_FB_PROCESS: u32 = 99;
    pub const WAIT_FB_THREAD: u32 = 100;
    pub const WAIT_FB_SYNC: u32 = 101;
    pub const WAIT_FB_FILE: u32 = 102;
    pub const WAIT_FB_OTHER: u32 = 103;
    /// not in the mirror (mirror off, or a handle it does not know)
    pub const WAIT_FB_UNKNOWN: u32 = 104;
    /// msgq/hit.rs: window_from_point's hit-test list served from the process's cache, asked of the
    /// server (no entry for the key and stamp), stored after the server's answer, not stored (a list
    /// over the entry's size, the table busy), verify mode's comparisons, and asked of the server
    /// because the thread keeps requests it has not seen (patch 0050's batch).
    pub const HIT_FIRST: u32 = 105;
    pub const HIT_HIT: u32 = 105;
    pub const HIT_MISS: u32 = 106;
    pub const HIT_STORE: u32 = 107;
    pub const HIT_SKIP: u32 = 108;
    pub const HIT_VERIFY_OK: u32 = 109;
    pub const HIT_VERIFY_DIFF: u32 = 110;
    pub const HIT_KEPT: u32 = 111;
    pub const HIT_END: u32 = 112;
    /// IO1 part a (crate::io, `VMMATE_IO_STATS=1`): overlapped reads and writes of plain files
    /// that Wine served synchronously (STATUS_PENDING after the data moved), with their KiB and
    /// the microseconds the calling thread spent in them; reads on handles bound to a completion
    /// port, and what became of the completions tracked for them (removed by the app, dropped
    /// after 2 s, their OVERLAPPED reused, no room); STATUS_PENDING on a handle the mirror does
    /// not know; handles bound to a port. Then three histograms of reads (7 buckets each): the
    /// requested size (<=4K, <=16K, <=64K, <=256K, <=1M, <=4M, more), the queue depth the read
    /// would join on Windows (1, 2, 3, 4-7, 8-15, 16-31, 32+), and the microseconds spent in
    /// reads at that depth. Last, the wall time (us) the process spent with 1, 2, 3, 4-7, ...
    /// port reads outstanding (the time-weighted depth M-IO1 reads; time at 0 is not counted).
    pub const IO_READS: u32 = 112;
    pub const IO_READ_KB: u32 = 113;
    pub const IO_READ_US: u32 = 114;
    pub const IO_WRITES: u32 = 115;
    pub const IO_WRITE_KB: u32 = 116;
    pub const IO_WRITE_US: u32 = 117;
    pub const IO_PORT_READS: u32 = 118;
    pub const IO_PORT_MATCHED: u32 = 119;
    pub const IO_PORT_STALE: u32 = 120;
    pub const IO_PORT_REUSED: u32 = 121;
    pub const IO_PORT_FULL: u32 = 122;
    pub const IO_UNTYPED: u32 = 123;
    pub const IO_BIND: u32 = 124;
    pub const IO_SIZE_HIST: u32 = 125;
    pub const IO_QD_HIST: u32 = 132;
    pub const IO_QD_US: u32 = 139;
    pub const IO_PORT_WALL_US: u32 = 146;
    /// a plain file's binding to a port found the bound set full of live bindings (not tracked)
    pub const IO_BIND_FULL: u32 = 153;
    /// fault/mod.rs (OPT-PLAT-SYS, MISMATCH-OS M7): write-watch faults the memory-fault rule saw
    /// (`VMMATE_NT_FAULT=1` or `verify`): Wine's per-host-page watch (4 KiB pages: one fault per
    /// written page per reset, about 5 µs each), and the Rust VM's per-4 KiB watch on 16 KiB
    /// hosts. The rate says whether coarser re-arming would pay.
    pub const VM_WW_FAULTS: u32 = 154;
    pub const VM_WW_FAULTS_VM4K: u32 = 155;
    /// io/pool.rs (IO1 part b, `VMMATE_IO_POOL=1`): reads the pread pool took, their KiB, the reads it
    /// left to Wine by reason (an APC; no completion port record for a value; the port or event not
    /// local; the ring full; anything else), and the pool's depth at each submit (the io.qd buckets)
    pub const IO_POOL_TAKEN: u32 = 156;
    pub const IO_POOL_KB: u32 = 157;
    pub const IO_POOL_FB_APC: u32 = 158;
    pub const IO_POOL_FB_UNBOUND: u32 = 159;
    pub const IO_POOL_FB_PORT: u32 = 160;
    pub const IO_POOL_FB_EVENT: u32 = 161;
    pub const IO_POOL_FB_FULL: u32 = 162;
    pub const IO_POOL_FB_OTHER: u32 = 163;
    pub const IO_POOL_QD_HIST: u32 = 164;
    /// fault/wwblock.rs (OPT-PLAT-RT): write-watch faults that cleared their whole
    /// 16 KiB block (`VMMATE_NT_ON=wwblock` while the fault rate is above 2 k/s)
    pub const VM_WW_BLOCKS: u32 = 171;
    /// SPIN-PARK ([`crate::sync::wait::yield_execution`]): yield traps that found the
    /// core free (the thread's next yields skip the trap for a while), traps that ran another
    /// thread first, and yields that skipped the trap.
    pub const YIELD_TRAP: u32 = 172;
    pub const YIELD_SLOW: u32 = 173;
    pub const YIELD_ELIDED: u32 = 174;
    pub const YIELD_PARKED: u32 = 175;
    pub const YIELD_READY: u32 = 176;
    /// io/post.rs (U4): overlapped plain-file completions queued in the process, sent to
    /// the server because the port's feed held packets, because the port is not a live ringed local
    /// port, or because the handle has no binding record; and bind records copied to a duplicate
    pub const IO_POST_LOCAL: u32 = 177;
    pub const IO_POST_SRV_RING: u32 = 178;
    pub const IO_POST_SRV_PORT: u32 = 179;
    pub const IO_POST_UNBOUND: u32 = 180;
    pub const IO_BIND_DUP: u32 = 181;
    /// cpus.rs (T2): a thread's own priority set and a thread start mapped with no
    /// query, the sets and starts that asked the server, and (`VMMATE_NT_ON=prio_verify`) local
    /// answers the server's disagreed with
    pub const PRIO_SELF_LOCAL: u32 = 182;
    pub const PRIO_START_LOCAL: u32 = 183;
    pub const PRIO_LOCAL_FB: u32 = 184;
    pub const PRIO_LOCAL_MISMATCH: u32 = 185;
    pub const N: usize = 186;

    pub const NAMES: [&str; N] = [
        "afd.recvmsg",
        "afd.sendmsg",
        "afd.poll",
        "afd.poll0",
        "afd.other",
        "afd.fast_recv",
        "afd.fast_eagain",
        "afd.fast_error",
        "afd.slow_notable",
        "afd.slow_noslot",
        "afd.slow_gen",
        "afd.slow_args",
        "afd.fast_eagain_stream",
        "afd.slow_off",
        "afd.slow_blocking",
        "afd.slow_mask",
        "afd.slow_readq",
        "afd.slow_poll",
        "afd.slow_shut",
        "afd.slow_notconn",
        "afd.slow_oob",
        "afd.slow_completion",
        "afd.slow_type",
        "afd.slow_dead",
        "afd.verify_ok",
        "afd.verify_diff",
        "q.local",
        "q.pending",
        "q.pending_redraw",
        "q.pending_settimer",
        "q.pending_killtimer",
        "q.pending_initwin",
        "q.pending_text",
        "q.pending_other",
        "q.internal",
        "q.mask",
        "q.hung",
        "q.status",
        "q.signal_key",
        "q.signal_mousemove",
        "q.signal_mousebutton",
        "q.signal_postmessage",
        "q.signal_timer",
        "q.signal_paint",
        "q.signal_sendmessage",
        "q.signal_hotkey",
        "q.signal_allpost",
        "q.signal_200",
        "q.signal_rawinput",
        "q.signal_800",
        "q.signal_1000",
        "q.clear_key",
        "q.clear_mousemove",
        "q.clear_mousebutton",
        "q.clear_postmessage",
        "q.clear_timer",
        "q.clear_paint",
        "q.clear_sendmessage",
        "q.clear_hotkey",
        "q.clear_allpost",
        "q.clear_200",
        "q.clear_rawinput",
        "q.clear_800",
        "q.clear_1000",
        "gm.calls",
        "gm.batched",
        "gm.total_us",
        "gm.wake_us",
        "gm.srv_us",
        "gm.back_us",
        "gm.total_lt10us",
        "gm.total_lt100us",
        "gm.total_lt1ms",
        "gm.total_lt10ms",
        "gm.total_ge10ms",
        "gm.wake_lt10us",
        "gm.wake_lt100us",
        "gm.wake_lt1ms",
        "gm.wake_lt10ms",
        "gm.wake_ge10ms",
        "msgq.post",
        "msgq.post_noarea",
        "msgq.post_srvposted",
        "msgq.post_full",
        "msgq.post_stale",
        "msgq.wake",
        "msgq.peek",
        "msgq.server_first",
        "msgq.drop_gone",
        "msgq.timer_set",
        "msgq.timer_fired",
        "msgq.wait",
        "msgq.detach",
        "msgq.verify_ok",
        "msgq.verify_diff",
        "wait.fb_off",
        "wait.fb_forward",
        "wait.fb_shape",
        "wait.fb_pseudo",
        "wait.fb_process",
        "wait.fb_thread",
        "wait.fb_sync",
        "wait.fb_file",
        "wait.fb_other",
        "wait.fb_unknown",
        "hit.hit",
        "hit.miss",
        "hit.store",
        "hit.skip",
        "hit.verify_ok",
        "hit.verify_diff",
        "hit.kept",
        "io.reads",
        "io.read_kb",
        "io.read_us",
        "io.writes",
        "io.write_kb",
        "io.write_us",
        "io.port_reads",
        "io.port_matched",
        "io.port_stale",
        "io.port_reused",
        "io.port_full",
        "io.untyped",
        "io.bind",
        "io.size_le4k",
        "io.size_le16k",
        "io.size_le64k",
        "io.size_le256k",
        "io.size_le1m",
        "io.size_le4m",
        "io.size_gt4m",
        "io.qd1",
        "io.qd2",
        "io.qd3",
        "io.qd4_7",
        "io.qd8_15",
        "io.qd16_31",
        "io.qd32",
        "io.qd1_us",
        "io.qd2_us",
        "io.qd3_us",
        "io.qd4_7_us",
        "io.qd8_15_us",
        "io.qd16_31_us",
        "io.qd32_us",
        "io.pqd1_us",
        "io.pqd2_us",
        "io.pqd3_us",
        "io.pqd4_7_us",
        "io.pqd8_15_us",
        "io.pqd16_31_us",
        "io.pqd32_us",
        "io.bind_full",
        "vm.ww_faults",
        "vm.ww_faults_vm4k",
        "io.pool_taken",
        "io.pool_kb",
        "io.pool_fb_apc",
        "io.pool_fb_unbound",
        "io.pool_fb_port",
        "io.pool_fb_event",
        "io.pool_fb_full",
        "io.pool_fb_other",
        "io.pool_qd1",
        "io.pool_qd2",
        "io.pool_qd3",
        "io.pool_qd4_7",
        "io.pool_qd8_15",
        "io.pool_qd16_31",
        "io.pool_qd32",
        "vm.ww_blocks",
        "yield.trap",
        "yield.slow",
        "yield.elided",
        "yield.parked",
        "yield.ready",
        "io.post_local",
        "io.post_srv_ring",
        "io.post_srv_port",
        "io.post_unbound",
        "io.bind_dup",
        "prio.self_local",
        "prio.start_local",
        "prio.local_fb",
        "prio.local_mismatch",
    ];
}

/// Names the pseudo columns (called once the file exists).
pub fn pseudo_names() {
    for (k, n) in pseudo::NAMES.iter().enumerate() {
        name(PSEUDO_BASE + k as u32, n.as_bytes());
    }
}

/// Adds `n` to pseudo column `k` (a [`pseudo`] constant) for the calling thread.
#[inline]
pub fn pseudo_add(k: u32, n: u32) {
    if (k as usize) < pseudo::N {
        add(PSEUDO_BASE + k, CALLS, n);
    }
}

/// Adds `n` to counter `which` of column `id` for the calling thread.
#[inline]
pub fn add(id: u32, which: usize, n: u32) {
    let p = FILE.load(Ordering::Relaxed);
    if p.is_null() || id as usize >= COLS {
        return;
    }
    let m = Mapping {
        base: p,
        size: SIZE,
    };
    let row = match crate::thread::current() {
        Some(t) => {
            if t.row == 0 {
                t.row = claim_row(&m) + 1;
            }
            t.row - 1
        }
        None => 0,
    };
    let off = ROWS_OFF + row as usize * ROW_BYTES + (id as usize * COUNTERS + which) * 4;
    // SAFETY: within the rows area.
    let c: &AtomicU32 = unsafe { m.u32_at(off) };
    if row == 0 {
        c.fetch_add(n, Ordering::Relaxed);
    } else {
        // own row: only this thread writes it
        c.store(c.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits() {
        const { assert!(SIZE < 32 << 20) };
        assert_eq!(ROWS_OFF % 4, 0);
        const { assert!(ROWS <= 128) };
    }

    #[test]
    fn pseudo_columns_fit_above_the_system_calls() {
        assert_eq!(pseudo::NAMES.len(), pseudo::N);
        const { assert!(PSEUDO_BASE as usize + pseudo::N <= crate::abi::MAX_ENTRIES) };
        assert_eq!(
            pseudo::NAMES[pseudo::AFD_SLOW_SRV as usize + 11],
            "afd.slow_dead"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::Q_PENDING_KIND as usize + 5],
            "q.pending_other"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::Q_SIGNAL_BIT as usize + 12],
            "q.signal_1000"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::Q_CLEAR_BIT as usize + 12],
            "q.clear_1000"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::GM_WAKE_HIST as usize + 4],
            "gm.wake_ge10ms"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::AFD_VERIFY_DIFF as usize],
            "afd.verify_diff"
        );
        assert_eq!(pseudo::NAMES[pseudo::IO_READS as usize], "io.reads");
        assert_eq!(pseudo::NAMES[pseudo::IO_BIND as usize], "io.bind");
        assert_eq!(
            pseudo::NAMES[pseudo::IO_SIZE_HIST as usize + 6],
            "io.size_gt4m"
        );
        assert_eq!(pseudo::NAMES[pseudo::IO_QD_HIST as usize + 6], "io.qd32");
        assert_eq!(pseudo::NAMES[pseudo::IO_QD_US as usize + 6], "io.qd32_us");
        assert_eq!(
            pseudo::NAMES[pseudo::IO_PORT_WALL_US as usize + 3],
            "io.pqd4_7_us"
        );
        assert_eq!(pseudo::NAMES[pseudo::IO_BIND_FULL as usize], "io.bind_full");
        assert_eq!(pseudo::NAMES[pseudo::VM_WW_FAULTS as usize], "vm.ww_faults");
        assert_eq!(
            pseudo::NAMES[pseudo::IO_POOL_FB_OTHER as usize],
            "io.pool_fb_other"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::IO_POOL_QD_HIST as usize + 6],
            "io.pool_qd32"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::VM_WW_FAULTS_VM4K as usize],
            "vm.ww_faults_vm4k"
        );
        assert_eq!(
            pseudo::IO_POOL_QD_HIST as usize + 7,
            pseudo::VM_WW_BLOCKS as usize
        );
        assert_eq!(pseudo::NAMES[pseudo::VM_WW_BLOCKS as usize], "vm.ww_blocks");
        assert_eq!(
            pseudo::VM_WW_BLOCKS as usize + 1,
            pseudo::YIELD_TRAP as usize
        );
        assert_eq!(pseudo::NAMES[pseudo::YIELD_TRAP as usize], "yield.trap");
        assert_eq!(pseudo::NAMES[pseudo::YIELD_ELIDED as usize], "yield.elided");
        assert_eq!(pseudo::NAMES[pseudo::YIELD_PARKED as usize], "yield.parked");
        assert_eq!(pseudo::NAMES[pseudo::YIELD_READY as usize], "yield.ready");
        assert_eq!(
            pseudo::YIELD_READY as usize + 1,
            pseudo::IO_POST_LOCAL as usize
        );
        assert_eq!(
            pseudo::NAMES[pseudo::IO_POST_LOCAL as usize],
            "io.post_local"
        );
        assert_eq!(
            pseudo::NAMES[pseudo::IO_POST_UNBOUND as usize],
            "io.post_unbound"
        );
        assert_eq!(pseudo::NAMES[pseudo::IO_BIND_DUP as usize], "io.bind_dup");
        assert_eq!(
            pseudo::IO_BIND_DUP as usize + 1,
            pseudo::PRIO_SELF_LOCAL as usize
        );
        assert_eq!(
            pseudo::NAMES[pseudo::PRIO_LOCAL_MISMATCH as usize],
            "prio.local_mismatch"
        );
        assert_eq!(pseudo::PRIO_LOCAL_MISMATCH as usize + 1, pseudo::N);
    }
}
