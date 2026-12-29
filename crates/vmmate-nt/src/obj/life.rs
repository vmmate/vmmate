// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K8a (docs/designs/k8a-lifetime.md): thread and process lifetime facts in shared memory.
//!
//! **Life records.** When a thread or process ends, the wineserver writes the reply its
//! `get_thread_info` / `get_process_info` handler gives from then on (the C side fills a
//! `struct vmm_life_thread` / `struct vmm_life_process`, vmmate_nt.h; this module keeps the
//! bytes) into a 128-byte record in the handle mirror's unused gap ([`LIFE_OFF`]). Records are
//! direct-mapped by the server object's address; a seqlock per record (one writer, the server's
//! main loop). The server clears a record when the object is destroyed and whenever a handler
//! that could change a published field runs on the ended object. A client answers a query on a
//! handle whose mirror entry is a live THREAD/PROCESS handle with the handler's access bit from
//! the record, and re-reads the entry afterwards: same generation and still live means the handle
//! stayed open, so the object (and the record that matched its address) stayed the same.
//!
//! **Running threads.** One word per mirror region ([`RUN_OFF`]): `pid << 32 | running_threads`,
//! written by the server whenever the count changes; `ThreadAmILastThread` on the current thread
//! reads it (the same number the handler reads).
//!
//! **Switches.** Opt-in `VMMATE_NT_ON=lifetime` (OBJ family); verify mode
//! `VMMATE_NT_VERIFY=NtQueryInformationThread` / `NtQueryInformationProcess` (or `OBJ`): ntdll
//! formats both answers and reports the comparison ([`vmm_life_verified`], `life-vdiff`).
//! Mixed versions: an old server never sets [`FEAT_LIFE`], so nothing is read.

use super::layout::{self, FEAT_LIFE, FEAT_START, View, ty};
use crate::family::Family;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// Records: 4,096 x 128 bytes from 512 KiB, ending where the regions start (1 MiB). Every offset
/// in this module comes from the mirror's one table of areas (layout::AREAS).
pub const LIFE_OFF: usize = layout::AREAS[layout::area::LIFE].off;
pub const LIFE_SLOTS: usize = 4096;
pub const LIFE_BITS: u32 = LIFE_SLOTS.trailing_zeros();
/// 128 bytes: one Apple Silicon cache line (sota-apple-silicon.md §1.1), one writer.
pub const REC_SIZE: usize = 128;
pub const R_SEQ: usize = 0;
pub const R_KIND: usize = 4;
pub const R_OBJ: usize = 8;
pub const R_LEN: usize = 16;
pub const R_DATA: usize = 24;
/// Bytes of reply a record holds (13 words).
pub const DATA_MAX: usize = REC_SIZE - R_DATA;
/// Running-thread words: one u64 per region, in the page below the records.
pub const RUN_OFF: usize = layout::AREAS[layout::area::RUN].off;
const _: () = assert!(layout::REGIONS * 8 <= layout::AREAS[layout::area::RUN].len);
const _: () = assert!(LIFE_SLOTS * REC_SIZE == layout::AREAS[layout::area::LIFE].len);
const _: () = assert!(LIFE_SLOTS.is_power_of_two() && DATA_MAX.is_multiple_of(8));

/// Record kinds (`VMM_LIFE_*` in vmmate_nt.h).
pub const KIND_THREAD: u32 = 1;
pub const KIND_PROCESS: u32 = 2;

/// Access bits the handlers check (`get_thread_from_handle(.., THREAD_QUERY_LIMITED_INFORMATION)`,
/// `get_process_from_handle(.., PROCESS_QUERY_LIMITED_INFORMATION)`).
pub const THREAD_QUERY_LIMITED: u32 = 0x0800;
pub const PROCESS_QUERY_LIMITED: u32 = 0x1000;

#[inline]
pub fn slot_of(obj: u64) -> usize {
    (obj.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - LIFE_BITS)) as usize
}

#[inline]
fn rec_off(slot: usize) -> usize {
    LIFE_OFF + slot * REC_SIZE
}

// ---------------------------------------------------------------- writer (wineserver)

/// Publishes `data` as the record of `obj` (an ended object). Overwrites whatever held the slot:
/// a collision only sends the other object's queries to the server.
pub fn put_in(v: &View, kind: u32, obj: u64, data: &[u8]) -> bool {
    if obj == 0 || data.len() > DATA_MAX {
        return false;
    }
    let off = rec_off(slot_of(obj));
    let (Some(seq), Some(k), Some(o), Some(l)) = (
        v.a32(off + R_SEQ),
        v.a32(off + R_KIND),
        v.a64(off + R_OBJ),
        v.a32(off + R_LEN),
    ) else {
        return false;
    };
    let s = seq.load(Ordering::Relaxed);
    let s = if s & 1 != 0 { s.wrapping_add(1) } else { s };
    seq.store(s.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    k.store(kind, Ordering::Relaxed);
    o.store(obj, Ordering::Relaxed);
    l.store(data.len() as u32, Ordering::Relaxed);
    let mut w = [0u8; DATA_MAX];
    w[..data.len()].copy_from_slice(data);
    for i in 0..DATA_MAX / 8 {
        if let Some(a) = v.a64(off + R_DATA + i * 8) {
            let mut b = [0u8; 8];
            b.copy_from_slice(&w[i * 8..i * 8 + 8]);
            a.store(u64::from_le_bytes(b), Ordering::Relaxed);
        }
    }
    seq.store(s.wrapping_add(2), Ordering::Release);
    true
}

/// Clears `obj`'s record (if the slot still holds it).
pub fn forget_in(v: &View, obj: u64) {
    if obj == 0 {
        return;
    }
    let off = rec_off(slot_of(obj));
    let (Some(seq), Some(o)) = (v.a32(off + R_SEQ), v.a64(off + R_OBJ)) else {
        return;
    };
    if o.load(Ordering::Relaxed) != obj {
        return;
    }
    let s = seq.load(Ordering::Relaxed);
    let s = if s & 1 != 0 { s.wrapping_add(1) } else { s };
    seq.store(s.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    o.store(0, Ordering::Relaxed);
    if let Some(k) = v.a32(off + R_KIND) {
        k.store(0, Ordering::Relaxed);
    }
    seq.store(s.wrapping_add(2), Ordering::Release);
}

pub fn running_in(v: &View, region: usize, pid: u32, count: u32) {
    if region < layout::REGIONS
        && let Some(a) = v.a64(RUN_OFF + region * 8)
    {
        a.store((pid as u64) << 32 | count as u64, Ordering::Release);
    }
}

// ---------------------------------------------------------------- reader (clients)

/// Copies `obj`'s record of `kind` into `out` (exactly `out.len()` bytes recorded). False when
/// there is none, it is being written, or it belongs to another object.
pub fn get_in(v: &View, kind: u32, obj: u64, out: &mut [u8]) -> bool {
    if obj == 0 || out.len() > DATA_MAX {
        return false;
    }
    let off = rec_off(slot_of(obj));
    let (Some(seq), Some(k), Some(o), Some(l)) = (
        v.a32(off + R_SEQ),
        v.a32(off + R_KIND),
        v.a64(off + R_OBJ),
        v.a32(off + R_LEN),
    ) else {
        return false;
    };
    for _ in 0..4 {
        let s1 = seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        if k.load(Ordering::Relaxed) != kind
            || o.load(Ordering::Relaxed) != obj
            || l.load(Ordering::Relaxed) as usize != out.len()
        {
            fence(Ordering::Acquire);
            if seq.load(Ordering::Relaxed) == s1 {
                return false;
            }
            continue;
        }
        let mut w = [0u8; DATA_MAX];
        for i in 0..DATA_MAX / 8 {
            let Some(a) = v.a64(off + R_DATA + i * 8) else {
                return false;
            };
            w[i * 8..i * 8 + 8].copy_from_slice(&a.load(Ordering::Relaxed).to_le_bytes());
        }
        fence(Ordering::Acquire);
        if seq.load(Ordering::Relaxed) == s1 {
            out.copy_from_slice(&w[..out.len()]);
            return true;
        }
    }
    false
}

/// The running-thread count of `pid` in `region` (None: not published for this pid).
pub fn running_get(v: &View, region: usize, pid: u32) -> Option<u32> {
    if region >= layout::REGIONS {
        return None;
    }
    let w = v.a64(RUN_OFF + region * 8)?.load(Ordering::Acquire);
    ((w >> 32) as u32 == pid && pid != 0).then_some(w as u32)
}

// ---------------------------------------------------------------- switches and counters

/// [`vmm_life_switches`] bits (`VMM_LIFE_*` in vmmate_nt.h).
pub const LIFE_ON: u32 = 1;
pub const LIFE_VERIFY_THREAD: u32 = 2;
pub const LIFE_VERIFY_PROCESS: u32 = 4;
const DECIDED: u32 = 0x8000_0000;
static SWITCHES: AtomicU32 = AtomicU32::new(0);

pub mod ctr {
    pub const LOCAL: usize = 0;
    pub const SERVER: usize = 1;
    pub const VERIFIED: usize = 2;
    pub const VDIFF: usize = 3;
    pub const LAST_LOCAL: usize = 4;
    pub const N: usize = 5;
    pub const NAMES: [&str; N] = [
        "life-local",
        "life-server",
        "life-verified",
        "life-vdiff",
        "life-last-local",
    ];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

fn bump(which: usize) {
    COUNTERS[which].fetch_add(1, Ordering::Relaxed);
}

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

/// The switches from the configuration (pure; tested).
pub fn decide(cfg: &crate::config::Config) -> u32 {
    if !cfg.opted_in(b"lifetime", Family::Obj) {
        return 0;
    }
    let mut s = LIFE_ON;
    if cfg.verifies(b"NtQueryInformationThread", Family::Obj) {
        s |= LIFE_VERIFY_THREAD;
    }
    if cfg.verifies(b"NtQueryInformationProcess", Family::Obj) {
        s |= LIFE_VERIFY_PROCESS;
    }
    s
}

/// ntdll and the server: `LIFE_*` for this process.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_switches() -> u32 {
    let s = SWITCHES.load(Ordering::Relaxed);
    if s & DECIDED != 0 {
        return s & !DECIDED;
    }
    let s = decide(crate::config());
    SWITCHES.store(s | DECIDED, Ordering::Relaxed);
    s
}

fn client_on() -> bool {
    vmm_life_switches() & LIFE_ON != 0
        && super::features() & super::OBJ_MIRROR != 0
        && super::mirror::features() & FEAT_LIFE != 0
}

/// Pure: whether a decoded mirror entry may be answered from a record of `kind`.
pub fn entry_fits(e: &layout::EntryVal, kind: u32) -> bool {
    let (want_ty, need) = match kind {
        KIND_THREAD => (ty::THREAD, THREAD_QUERY_LIMITED),
        KIND_PROCESS => (ty::PROCESS, PROCESS_QUERY_LIMITED),
        _ => return false,
    };
    e.live() && e.ty == want_ty && e.obj != 0 && e.access & need != 0
}

/// ntdll: the ended thread's / process's `get_*_info` reply for `handle`, into `out` (`len`
/// bytes: the C struct's size). 1 = answered (no request needed), 0 = ask the server.
///
/// # Safety
/// `out` points to `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_life_get(kind: u32, handle: u64, out: *mut u8, len: u32) -> i32 {
    if out.is_null() || len as usize > DATA_MAX || !client_on() {
        return 0;
    }
    let Some(v) = super::mirror::view() else {
        return 0;
    };
    let Some(e) = super::live(handle as u32) else {
        return 0;
    };
    if !entry_fits(&e, kind) {
        return 0;
    }
    let mut buf = [0u8; DATA_MAX];
    let buf = &mut buf[..len as usize];
    if !get_in(&v, kind, e.obj, buf) {
        return 0;
    }
    // the handle stayed open over the record read: its object is the one the record named
    if super::live(handle as u32) != Some(e) {
        return 0;
    }
    // SAFETY: the caller's buffer holds `len` bytes.
    unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), out, buf.len()) };
    1
}

/// ntdll, `ThreadAmILastThread` on the current thread: 1 last, 0 not, -1 ask the server.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_last_thread() -> i32 {
    if !client_on() {
        return -1;
    }
    let (Some(v), Some(r)) = (super::mirror::view(), super::mirror::region()) else {
        return -1;
    };
    match running_get(&v, r, super::mirror::pid()) {
        Some(n) if n > 0 => {
            bump(ctr::LAST_LOCAL);
            (n == 1) as i32
        }
        _ => -1,
    }
}

/// ntdll: one query answered locally (`local` 1) or by the server.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_count(local: i32) {
    bump(if local != 0 { ctr::LOCAL } else { ctr::SERVER });
}

/// ntdll, verify mode: a local answer compared with the server's.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_verified(kind: u32, same: i32) {
    bump(ctr::VERIFIED);
    if same == 0 {
        bump(ctr::VDIFF);
        crate::log::line(format_args!(
            "vmmate-nt: verify life kind {kind}: local answer differs from the server's"
        ));
    }
}

// ---------------------------------------------------------------- FFI (wineserver)

/// The server: `obj` ended; `data` is its info reply from now on.
///
/// # Safety
/// `data` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_life_put(kind: u32, obj: u64, data: *const u8, len: u32) {
    if data.is_null() || len as usize > DATA_MAX {
        return;
    }
    let Some(v) = super::writer::view() else {
        return;
    };
    // SAFETY: the caller's buffer holds `len` bytes.
    let d = unsafe { core::slice::from_raw_parts(data, len as usize) };
    // the mirror's entries carry the object's address in 48 bits (layout::word_b)
    put_in(&v, kind, obj & layout::OBJ_MASK, d);
}

/// The server: `obj` is destroyed, or a published field of it is about to change.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_forget(obj: u64) {
    if let Some(v) = super::writer::view() {
        forget_in(&v, obj & layout::OBJ_MASK);
    }
}

/// The server: `pid` (in mirror `region`) now has `count` running threads.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_running(region: i32, pid: u32, count: u32) {
    if region >= 0
        && let Some(v) = super::writer::view()
    {
        running_in(&v, region as usize, pid, count);
    }
}

// ---- K8b: folded thread start and the creator's local first resume (k8b-lifetime.md A) ----

/// ntdll: 1 when `new_thread` may carry the new thread's init (switch on, the server folds).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_start_fold() -> i32 {
    (client_on() && super::mirror::features() & FEAT_START != 0) as i32
}

/// K8b review F1: first-resume epoch words, one u64 per region (`pid << 32 | epoch`) in the page
/// below the running-thread words. The server bumps a process's word whenever a suspend, a
/// resume that is not the posted first one (any caller, any process, a process-wide one too) or a
/// kill reaches one of its threads whose first resume is still open (`vmm_first`). A note taken
/// before such an event is not used: that resume makes the round trip and gets the real count.
pub const EPOCH_OFF: usize = layout::AREAS[layout::area::EPOCH].off;
const _: () = assert!(layout::REGIONS * 8 <= layout::AREAS[layout::area::EPOCH].len);

/// The server (one writer): bumps `pid`'s epoch in `region` (a region of another pid restarts at 1).
pub fn epoch_bump_in(v: &View, region: usize, pid: u32) {
    if region < layout::REGIONS
        && let Some(a) = v.a64(EPOCH_OFF + region * 8)
    {
        let w = a.load(Ordering::Relaxed);
        let e = if (w >> 32) as u32 == pid {
            (w as u32).wrapping_add(1).max(1)
        } else {
            1
        };
        // SeqCst: the Dekker pair with the take's in-flight slot (POST_OFF; K8c)
        a.store((pid as u64) << 32 | e as u64, Ordering::SeqCst);
    }
}

/// `pid`'s epoch in `region` (0: none published for this pid).
pub fn epoch_get(v: &View, region: usize, pid: u32) -> u32 {
    if region >= layout::REGIONS || pid == 0 {
        return 0;
    }
    match v.a64(EPOCH_OFF + region * 8) {
        Some(a) => {
            let w = a.load(Ordering::SeqCst); // K8c: after the take's slot store (POST_OFF)
            if (w >> 32) as u32 == pid { w as u32 } else { 0 }
        }
        None => 0,
    }
}

/// The server: a suspend, resume or kill reached a thread of `pid` (mirror `region`) whose first
/// resume is open.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_epoch_bump(region: i32, pid: u32) {
    if region >= 0
        && let Some(v) = super::writer::view()
    {
        epoch_bump_in(&v, region as usize, pid);
    }
}

// ---- kernel-diet thr_self: what a thread knows about itself, without a request ----

/// Per region (below [`POST_OFF`]): `pid << 32 | counter`, bumped by the server whenever a priority
/// or affinity of a thread of that process changes. ntdll keeps its `get_thread_info` answer about the
/// current thread per thread (`GetThreadPriority` was 10-17 us, Windows' under 1 us) while
/// this word stays the same: read before the request, so a change during it invalidates the answer.
/// 128-byte false sharing does not matter: written only on such changes.
pub const THRINFO_OFF: usize = layout::AREAS[layout::area::THRINFO].off;
const _: () = assert!(layout::REGIONS * 8 <= layout::AREAS[layout::area::THRINFO].len);

pub fn thrinfo_bump_in(v: &View, region: usize, pid: u32) {
    if region < layout::REGIONS
        && let Some(a) = v.a64(THRINFO_OFF + region * 8)
    {
        let w = a.load(Ordering::Relaxed);
        let e = if (w >> 32) as u32 == pid {
            (w as u32).wrapping_add(1).max(1)
        } else {
            1
        };
        a.store((pid as u64) << 32 | e as u64, Ordering::SeqCst);
    }
}

/// The word's value for `pid`, never 0 (a region not bumped yet reads as generation 0 of `pid`).
pub fn thrinfo_get(v: &View, region: usize, pid: u32) -> u64 {
    if region >= layout::REGIONS {
        return 0;
    }
    match v.a64(THRINFO_OFF + region * 8) {
        Some(a) => {
            let w = a.load(Ordering::SeqCst);
            if (w >> 32) as u32 == pid {
                w
            } else {
                (pid as u64) << 32 | u32::MAX as u64
            }
        }
        None => 0,
    }
}

/// The server: a priority or affinity of a thread of `pid` (mirror `region`) changed.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_thrinfo_bump(region: i32, pid: u32) {
    if region >= 0
        && let Some(v) = super::writer::view()
    {
        thrinfo_bump_in(&v, region as usize, pid);
    }
}

/// ntdll: the word for this process, 0 when `thr_self` is off (`VMMATE_NT_OFF=thr_self`; on by default) or no mirror.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_thrinfo_epoch() -> u64 {
    static STATE: AtomicU32 = AtomicU32::new(0);
    let on = match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"thr_self", Family::Obj);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    };
    if !on {
        return 0;
    }
    match (super::mirror::view(), super::mirror::region()) {
        (Some(v), Some(r)) => thrinfo_get(&v, r, super::mirror::pid()),
        _ => 0,
    }
}

// ---- the process's priority class, so a thread maps its own set with no query ----

/// Per region (below [`THRINFO_OFF`]): `pid << 32 | first_tid_lo16 << 16 | gen << 8 | class << 5 |
/// base`, written by the server (one writer) whenever the process's class, base priority or first
/// thread changes: `class` a `PROCESS_PRIOCLASS_*` value (0: another value, unknown), `base` the
/// process's base priority (1..=31), `first_tid_lo16` the low half of the first thread's id (the
/// one the server gives +1), `gen` counts the writes (a thread compares the word around its own
/// set: a change and back in between still differs). One atomic u64: no seqlock. A region's word
/// of another pid is unknown; [`super::writer::proc_new`] clears it.
pub const PRIOCLASS_OFF: usize = layout::AREAS[layout::area::PRIOCLASS].off;
const _: () = assert!(layout::REGIONS * 8 <= layout::AREAS[layout::area::PRIOCLASS].len);

/// The server: publishes `pid`'s class, base priority and first thread in `region`.
pub fn prio_class_put_in(v: &View, region: usize, pid: u32, class: i32, base: i32, first: u32) {
    if region >= layout::REGIONS || pid == 0 {
        return;
    }
    let Some(a) = v.a64(PRIOCLASS_OFF + region * 8) else {
        return;
    };
    let w = a.load(Ordering::Relaxed);
    let generation = if (w >> 32) as u32 == pid {
        (w >> 8 & 0xff).wrapping_add(1) & 0xff
    } else {
        0
    };
    let class = u8::try_from(class)
        .ok()
        .filter(|c| vmmate_cputopo::class_base(*c).is_some())
        .unwrap_or(0);
    let base = if (1..=31).contains(&base) { base } else { 0 };
    a.store(
        (pid as u64) << 32
            | (first as u64 & 0xffff) << 16
            | generation << 8
            | (class as u64) << 5
            | base as u64,
        Ordering::SeqCst,
    );
}

/// The server: a new process takes `region` (an earlier pid's word must not be read as its own).
pub fn prio_class_clear_in(v: &View, region: usize) {
    if region < layout::REGIONS
        && let Some(a) = v.a64(PRIOCLASS_OFF + region * 8)
    {
        a.store(0, Ordering::SeqCst);
    }
}

/// `pid`'s word in `region`, 0 when none is published for it.
pub fn prio_class_get_in(v: &View, region: usize, pid: u32) -> u64 {
    if region >= layout::REGIONS || pid == 0 {
        return 0;
    }
    match v.a64(PRIOCLASS_OFF + region * 8) {
        Some(a) => {
            let w = a.load(Ordering::SeqCst);
            if (w >> 32) as u32 == pid { w } else { 0 }
        }
        None => 0,
    }
}

/// A word's parts: the first thread's low tid half, whether the class is REALTIME, the base
/// priority. `None` for no word or an unknown class.
pub fn prio_class_parts(w: u64) -> Option<(u16, bool, u8)> {
    let class = (w >> 5 & 7) as u8;
    if w == 0 || class == 0 {
        return None;
    }
    Some((
        (w >> 16) as u16,
        class == vmmate_cputopo::PRIOCLASS_REALTIME,
        (w & 31) as u8,
    ))
}

/// The server: `pid`'s (mirror `region`) class or base priority changed, or its first thread
/// (`first_tid`, 0 for none) did.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_prio_class_publish(
    region: i32,
    pid: u32,
    class: i32,
    base: i32,
    first_tid: u32,
) {
    if region >= 0
        && let Some(v) = super::writer::view()
    {
        prio_class_put_in(&v, region as usize, pid, class, base, first_tid);
    }
}

/// This process's word (0: no mirror, or nothing published for it yet).
pub fn prio_class_word() -> u64 {
    match (super::mirror::view(), super::mirror::region()) {
        (Some(v), Some(r)) => prio_class_get_in(&v, r, super::mirror::pid()),
        _ => 0,
    }
}

/// ntdll, before `new_thread`: this process's first-resume epoch (the note keeps it).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_start_epoch() -> u32 {
    match (super::mirror::view(), super::mirror::region()) {
        (Some(v), Some(r)) => epoch_get(&v, r, super::mirror::pid()),
        _ => 0,
    }
}

/// K8c review (previous-count race): posted first resumes in flight, 4 u64 per region
/// (`tid << 32 | creation generation`, 0 = free), written by the region's client before it posts,
/// in the pages below the epoch words. The take and the server's touch of a thread whose first
/// resume is open form a Dekker pair: the client stores its slot, then reads the epoch; the
/// server bumps the epoch, then claims the thread's slot. The server that finds a slot applies
/// the posted resume first (before the suspend or resume that touched the thread), so the count
/// 1 the creator returned is the true one, and the post that arrives later finds no slot and is
/// ignored; a client that sees the epoch moved and gets its slot back makes the round trip.
pub const POST_OFF: usize = layout::AREAS[layout::area::POST].off;
pub const POST_SLOTS: usize = 4;
const _: () = assert!(layout::REGIONS * POST_SLOTS * 8 <= layout::AREAS[layout::area::POST].len);

fn post_val(tid: u32, tgen: u32) -> u64 {
    (tid as u64) << 32 | tgen as u64
}

/// The client: claims a free slot of its region for (tid, tgen); its offset.
pub fn post_open_in(v: &View, region: usize, tid: u32, tgen: u32) -> Option<usize> {
    if region >= layout::REGIONS || tid == 0 || tgen == 0 {
        return None;
    }
    let val = post_val(tid, tgen);
    (0..POST_SLOTS)
        .map(|i| POST_OFF + (region * POST_SLOTS + i) * 8)
        .find(|&off| {
            v.a64(off).is_some_and(|a| {
                a.compare_exchange(0, val, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            })
        })
}

/// The client: takes its slot back (true), or finds the server claimed it (false: the server
/// resumed the thread already).
pub fn post_cancel_in(v: &View, off: usize, tid: u32, tgen: u32) -> bool {
    v.a64(off).is_some_and(|a| {
        a.compare_exchange(post_val(tid, tgen), 0, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
    })
}

/// The server: claims the slot of (tid, tgen) in `region` (true: a posted first resume of it was
/// in flight; it is the server's to apply now, the post itself will be ignored).
pub fn post_claim_in(v: &View, region: usize, tid: u32, tgen: u32) -> bool {
    if region >= layout::REGIONS || tid == 0 || tgen == 0 {
        return false;
    }
    let val = post_val(tid, tgen);
    (0..POST_SLOTS).any(|i| {
        v.a64(POST_OFF + (region * POST_SLOTS + i) * 8)
            .is_some_and(|a| {
                a.load(Ordering::SeqCst) == val
                    && a.compare_exchange(val, 0, Ordering::SeqCst, Ordering::Relaxed)
                        .is_ok()
            })
    })
}

/// The client, when it attaches its region: slots a previous process of the region left.
pub fn post_reset_in(v: &View, region: usize) {
    if region < layout::REGIONS {
        for i in 0..POST_SLOTS {
            if let Some(a) = v.a64(POST_OFF + (region * POST_SLOTS + i) * 8) {
                a.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// The server: a posted first resume of thread `tid` (creation generation `tgen`) of the process
/// in mirror `region` is in flight; 1 = claimed (apply it now), 0 = none.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_life_post_claim(region: i32, tid: u32, tgen: u32) -> i32 {
    match super::writer::view() {
        Some(v) if region >= 0 => post_claim_in(&v, region as usize, tid, tgen) as i32,
        _ => 0,
    }
}

/// Threads this process created suspended whose first resume may be posted, keyed by the thread
/// object (review F1: any handle of the thread finds its note): (object, thread id, the server's
/// creation generation of the thread, the epoch before `new_thread`). 64 slots; a full table is
/// emptied (a dropped note only means a normal resume).
const HELD: usize = 64;
/// Object word of a slot being filled.
const HELD_BUSY: u64 = u64::MAX;
static HELD_OBJ: [AtomicU64; HELD] = [const { AtomicU64::new(0) }; HELD];
static HELD_TID: [AtomicU32; HELD] = [const { AtomicU32::new(0) }; HELD];
static HELD_GEN: [AtomicU32; HELD] = [const { AtomicU32::new(0) }; HELD];
static HELD_EPOCH: [AtomicU32; HELD] = [const { AtomicU32::new(0) }; HELD];
/// Local first resumes taken, notes that found no entry or no free slot, takes refused (epoch moved).
pub static HELD_TAKEN: AtomicU64 = AtomicU64::new(0);
pub static HELD_MISSED: AtomicU64 = AtomicU64::new(0);
pub static HELD_STALE: AtomicU64 = AtomicU64::new(0);

/// THREAD_SUSPEND_RESUME: a posted resume's error is never seen, so only a handle that has it.
const THREAD_SUSPEND_RESUME: u32 = 0x0002;

fn held_fits(e: &layout::EntryVal) -> bool {
    e.live() && e.ty == ty::THREAD && e.obj != 0 && e.access & THREAD_SUSPEND_RESUME != 0
}

/// The thread object `handle` names in this process's mirror (any access), if it does.
fn thread_obj(handle: u32) -> Option<u64> {
    super::live(handle)
        .filter(|e| e.live() && e.ty == ty::THREAD && e.obj != 0)
        .map(|e| e.obj)
}

/// Drops every note of `obj` (all of them when `obj` is 0); the number dropped.
fn held_drop_obj(obj: u64) -> usize {
    let mut n = 0;
    for slot in &HELD_OBJ {
        let o = slot.load(Ordering::Acquire);
        if o == 0 || o == HELD_BUSY || (obj != 0 && o != obj) {
            continue;
        }
        if slot
            .compare_exchange(o, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

fn held_put(obj: u64, tid: u32, hgen: u32, epoch: u32) -> bool {
    for i in 0..HELD {
        // a slot is claimed with HELD_BUSY, filled, then published by its object word
        if HELD_OBJ[i]
            .compare_exchange(0, HELD_BUSY, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            HELD_TID[i].store(tid, Ordering::Relaxed);
            HELD_GEN[i].store(hgen, Ordering::Relaxed);
            HELD_EPOCH[i].store(epoch, Ordering::Relaxed);
            HELD_OBJ[i].store(obj, Ordering::Release);
            return true;
        }
    }
    false
}

/// ntdll, NtCreateThreadEx of a thread created suspended whose start the server holds: note the
/// thread `handle` names, its id `tid`, the server's creation generation `tgen` (non-zero) and
/// `epoch` ([`vmm_start_epoch`] read before `new_thread`). 1 = noted.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_start_held_note(handle: u32, tid: u32, tgen: u32, epoch: u32) -> i32 {
    if handle == 0 || tid == 0 || tgen == 0 {
        return 0;
    }
    let Some(e) = super::live(handle).filter(held_fits) else {
        HELD_MISSED.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    // a note of an earlier thread object at this address (it died unresumed) goes first
    held_drop_obj(e.obj);
    if held_put(e.obj, tid, tgen, epoch) {
        return 1;
    }
    // full (notes of threads closed unresumed): start over; a dropped note is a normal resume
    held_drop_obj(0);
    if held_put(e.obj, tid, tgen, epoch) {
        return 1;
    }
    HELD_MISSED.fetch_add(1, Ordering::Relaxed);
    0
}

/// ntdll, NtResumeThread(`handle`): the thread id when this is the first resume of a thread noted
/// by [`vmm_start_held_note`] (through any handle with THREAD_SUSPEND_RESUME), and no suspend,
/// resume or kill of a not-yet-resumed thread of this process happened since (the epoch); its
/// creation generation goes to `*tgen`. The caller then posts the resume by (thread id,
/// generation), not by handle: the handle may be closed through another channel before the
/// server reads the posted request; the previous count is 1. `*done` = 1: the server resumed it
/// already (it claimed the in-flight slot, K8c), nothing to post, the count is 1 all the same.
/// 0 = a normal resume. A note of the thread is used up either way.
///
/// # Safety
/// `tgen` and `done` are null or point to a writable u32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_start_held_take(handle: u32, tgen: *mut u32, done: *mut u32) -> u32 {
    if !done.is_null() {
        // SAFETY: the caller's contract.
        unsafe { *done = 0 };
    }
    let Some(e) = super::live(handle).filter(|e| e.live() && e.ty == ty::THREAD && e.obj != 0)
    else {
        return 0;
    };
    if !held_fits(&e) {
        return 0; // no THREAD_SUSPEND_RESUME: the server answers ACCESS_DENIED, the note stays
    }
    let (Some(v), Some(region)) = (super::mirror::view(), super::mirror::region()) else {
        return 0;
    };
    for i in 0..HELD {
        if HELD_OBJ[i].load(Ordering::Acquire) != e.obj {
            continue;
        }
        let tid = HELD_TID[i].load(Ordering::Relaxed);
        let g = HELD_GEN[i].load(Ordering::Relaxed);
        let epoch = HELD_EPOCH[i].load(Ordering::Relaxed);
        // one taker wins the slot
        if HELD_OBJ[i]
            .compare_exchange(e.obj, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            continue;
        }
        // K8c: the in-flight slot first (SeqCst), then the epoch (SeqCst): see POST_OFF
        let Some(off) = post_open_in(&v, region, tid, g) else {
            HELD_STALE.fetch_add(1, Ordering::Relaxed);
            held_drop_obj(e.obj);
            return 0; // no free slot: the round trip
        };
        if epoch != vmm_start_epoch() {
            if post_cancel_in(&v, off, tid, g) {
                HELD_STALE.fetch_add(1, Ordering::Relaxed);
                held_drop_obj(e.obj);
                return 0;
            }
            // the server claimed it: it ran this resume before the event that moved the epoch
            if !done.is_null() {
                // SAFETY: the caller's contract.
                unsafe { *done = 1 };
            }
        }
        HELD_TAKEN.fetch_add(1, Ordering::Relaxed);
        if !tgen.is_null() {
            // SAFETY: the caller's contract.
            unsafe { *tgen = g };
        }
        return tid;
    }
    0
}

/// ntdll, NtSuspendThread(`handle`) (and any other call that must see the real count afterwards):
/// the thread's notes go (its first resume then makes the round trip). A handle the mirror does
/// not resolve drops every note.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_start_held_drop(handle: u32) {
    if (handle as i32) < 0 && (handle as i32) >= -6 {
        return; // a pseudo-handle: the current thread, which runs
    }
    match thread_obj(handle) {
        Some(obj) => {
            held_drop_obj(obj);
        }
        None if super::live(handle).is_none() => {
            held_drop_obj(0);
        }
        None => {} // another type of object: the server fails the call
    }
}

/// Tests: empties the note table.
#[cfg(test)]
pub fn held_reset_for_tests() {
    held_drop_obj(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buf(Vec<u64>);
    impl Buf {
        fn new() -> Buf {
            Buf(vec![0u64; layout::REGIONS_OFF / 8])
        }
        fn view(&mut self) -> View {
            View {
                base: self.0.as_mut_ptr().cast(),
                len: layout::REGIONS_OFF,
            }
        }
    }

    #[test]
    fn prio_class_word_round_trips() {
        let mut b = Buf::new();
        let v = b.view();
        assert_eq!(prio_class_get_in(&v, 5, 77), 0, "nothing published");
        prio_class_put_in(&v, 5, 77, 2, 8, 0x1_0024);
        let w = prio_class_get_in(&v, 5, 77);
        assert_eq!(w >> 32, 77);
        assert_eq!(prio_class_parts(w), Some((0x0024, false, 8)));
        prio_class_put_in(&v, 5, 77, 4, 24, 0x0024);
        let w2 = prio_class_get_in(&v, 5, 77);
        assert_eq!(prio_class_parts(w2), Some((0x0024, true, 24)));
        // the same values again still move the word (its generation)
        prio_class_put_in(&v, 5, 77, 4, 24, 0x0024);
        let w3 = prio_class_get_in(&v, 5, 77);
        assert_ne!(w3, w2);
        assert_eq!(prio_class_parts(w3), prio_class_parts(w2));
        // 256 writes wrap the generation inside its byte
        for _ in 0..256 {
            prio_class_put_in(&v, 5, 77, 4, 24, 0x0024);
        }
        assert_eq!(prio_class_get_in(&v, 5, 77), w3);
        // every class, and a process without threads yet
        for (class, rt) in [
            (1, false),
            (2, false),
            (3, false),
            (4, true),
            (5, false),
            (6, false),
        ] {
            prio_class_put_in(&v, 5, 77, class, 31, 0);
            assert_eq!(
                prio_class_parts(prio_class_get_in(&v, 5, 77)),
                Some((0, rt, 31))
            );
        }
        // a class that is no PROCESS_PRIOCLASS_* value, or a base out of range: unknown
        for class in [0, 7, 260, -1] {
            prio_class_put_in(&v, 5, 77, class, 8, 4);
            assert_eq!(prio_class_parts(prio_class_get_in(&v, 5, 77)), None);
        }
        prio_class_put_in(&v, 5, 77, 2, 32, 4);
        assert_eq!(
            prio_class_parts(prio_class_get_in(&v, 5, 77)),
            Some((4, false, 0))
        );
        assert_eq!(prio_class_parts(0), None);
        // the region a new process takes starts with no word
        prio_class_clear_in(&v, 5);
        assert_eq!(prio_class_get_in(&v, 5, 77), 0);
        // out of range regions: nothing written, nothing read
        prio_class_put_in(&v, layout::REGIONS, 77, 2, 8, 4);
        assert_eq!(prio_class_get_in(&v, layout::REGIONS, 77), 0);
    }

    #[test]
    fn prio_class_word_other_pid_is_unknown() {
        let mut b = Buf::new();
        let v = b.view();
        prio_class_put_in(&v, 9, 77, 2, 8, 0x24);
        assert_eq!(prio_class_get_in(&v, 9, 78), 0);
        assert_eq!(prio_class_get_in(&v, 9, 0), 0);
        assert_eq!(prio_class_get_in(&v, 8, 77), 0, "another region");
        // a new pid in the region restarts the generation; the old pid reads nothing
        prio_class_put_in(&v, 9, 78, 3, 13, 0x30);
        assert_eq!(prio_class_get_in(&v, 9, 77), 0);
        assert_eq!((prio_class_get_in(&v, 9, 78) >> 8) & 0xff, 0);
        prio_class_put_in(&v, 9, 0, 2, 8, 0x24);
        assert_ne!(prio_class_get_in(&v, 9, 78), 0, "pid 0 writes nothing");
    }

    #[test]
    fn thrinfo_changes_with_each_bump_and_ignores_another_pid() {
        let mut b = Buf::new();
        let v = b.view();
        let e0 = thrinfo_get(&v, 3, 77);
        assert_ne!(e0, 0);
        thrinfo_bump_in(&v, 3, 77);
        let e1 = thrinfo_get(&v, 3, 77);
        assert_ne!(e0, e1);
        thrinfo_bump_in(&v, 3, 77);
        assert_ne!(thrinfo_get(&v, 3, 77), e1);
        // a region reused by another process starts over and never reads as the old one's word
        thrinfo_bump_in(&v, 3, 78);
        assert_eq!(thrinfo_get(&v, 3, 78) >> 32, 78);
        assert_eq!(thrinfo_get(&v, 3, 77), (77u64 << 32) | u32::MAX as u64);
        assert_eq!(thrinfo_get(&v, layout::REGIONS, 77), 0);
        assert_eq!(
            thrinfo_get(&v, 4, 77),
            (77u64 << 32) | u32::MAX as u64,
            "another region"
        );
    }

    #[test]
    fn put_get_forget() {
        let mut b = Buf::new();
        let v = b.view();
        let data: Vec<u8> = (0..40u8).collect();
        let obj = 0x6000_1234_5670;
        assert!(put_in(&v, KIND_THREAD, obj, &data));
        let mut out = [0u8; 40];
        assert!(get_in(&v, KIND_THREAD, obj, &mut out));
        assert_eq!(&out[..], &data[..]);
        // wrong kind, wrong size, other object
        assert!(!get_in(&v, KIND_PROCESS, obj, &mut out));
        assert!(!get_in(&v, KIND_THREAD, obj, &mut [0u8; 39]));
        assert!(!get_in(&v, KIND_THREAD, obj + 8, &mut out));
        // forget by another object leaves it, by its own clears it
        forget_in(&v, obj + 8);
        assert!(get_in(&v, KIND_THREAD, obj, &mut out));
        forget_in(&v, obj);
        assert!(!get_in(&v, KIND_THREAD, obj, &mut out));
        // too long, null object
        assert!(!put_in(&v, KIND_THREAD, obj, &[0u8; DATA_MAX + 1]));
        assert!(!put_in(&v, KIND_THREAD, 0, &data));
        assert!(put_in(&v, KIND_THREAD, obj, &[7u8; DATA_MAX]));
        let mut full = [0u8; DATA_MAX];
        assert!(get_in(&v, KIND_THREAD, obj, &mut full));
        assert_eq!(full, [7u8; DATA_MAX]);
    }

    #[test]
    fn collision_overwrites_and_misses() {
        let mut b = Buf::new();
        let v = b.view();
        let a = 0x7000_0000_0010u64;
        let mut c = a + 16;
        while slot_of(c) != slot_of(a) {
            c += 16;
        }
        assert!(put_in(&v, KIND_PROCESS, a, &[1; 16]));
        assert!(put_in(&v, KIND_PROCESS, c, &[2; 16]));
        let mut out = [0u8; 16];
        assert!(!get_in(&v, KIND_PROCESS, a, &mut out));
        assert!(get_in(&v, KIND_PROCESS, c, &mut out));
        assert_eq!(out, [2; 16]);
        // a's destruction does not clear c's record
        forget_in(&v, a);
        assert!(get_in(&v, KIND_PROCESS, c, &mut out));
    }

    #[test]
    fn torn_record_is_not_read() {
        let mut b = Buf::new();
        let v = b.view();
        let obj = 0x1234_5000u64;
        assert!(put_in(&v, KIND_THREAD, obj, &[3; 32]));
        let off = rec_off(slot_of(obj));
        let seq = v.a32(off + R_SEQ).unwrap();
        let s = seq.load(Ordering::Relaxed);
        seq.store(s | 1, Ordering::Relaxed);
        let mut out = [0u8; 32];
        assert!(!get_in(&v, KIND_THREAD, obj, &mut out));
        seq.store(s, Ordering::Relaxed);
        assert!(get_in(&v, KIND_THREAD, obj, &mut out));
        // a writer that left an odd sequence (crash) is repaired by the next put
        seq.store(s | 1, Ordering::Relaxed);
        assert!(put_in(&v, KIND_THREAD, obj, &[4; 32]));
        assert_eq!(seq.load(Ordering::Relaxed) & 1, 0);
        assert!(get_in(&v, KIND_THREAD, obj, &mut out));
        assert_eq!(out, [4; 32]);
    }

    #[test]
    fn running_words() {
        let mut b = Buf::new();
        let v = b.view();
        running_in(&v, 5, 0x104, 3);
        assert_eq!(running_get(&v, 5, 0x104), Some(3));
        assert_eq!(running_get(&v, 5, 0x108), None);
        assert_eq!(running_get(&v, 6, 0x104), None);
        running_in(&v, 5, 0x104, 1);
        assert_eq!(running_get(&v, 5, 0x104), Some(1));
        running_in(&v, layout::REGIONS, 0x104, 1);
        assert_eq!(running_get(&v, layout::REGIONS, 0x104), None);
        assert_eq!(running_get(&v, 7, 0), None);
    }

    #[test]
    fn entries_that_fit() {
        let mk = |ty, access, flags| layout::EntryVal {
            seq: 2,
            hgen: 1,
            access,
            obj: 0x5000,
            ty,
            flags,
        };
        assert!(entry_fits(
            &mk(ty::THREAD, 0x1fffff, layout::F_LIVE),
            KIND_THREAD
        ));
        assert!(entry_fits(
            &mk(ty::THREAD, THREAD_QUERY_LIMITED, layout::F_LIVE),
            KIND_THREAD
        ));
        assert!(!entry_fits(
            &mk(ty::THREAD, 0x40, layout::F_LIVE),
            KIND_THREAD
        ));
        assert!(!entry_fits(
            &mk(ty::PROCESS, 0x1fffff, layout::F_LIVE),
            KIND_THREAD
        ));
        assert!(!entry_fits(&mk(ty::THREAD, 0x1fffff, 0), KIND_THREAD));
        assert!(entry_fits(
            &mk(ty::PROCESS, PROCESS_QUERY_LIMITED, layout::F_LIVE),
            KIND_PROCESS
        ));
        assert!(!entry_fits(
            &mk(ty::PROCESS, 0x400, layout::F_LIVE),
            KIND_PROCESS
        ));
        assert!(!entry_fits(&mk(ty::PROCESS, 0x1fffff, layout::F_LIVE), 9));
    }

    fn cfg(vars: &'static [(&'static str, &'static str)]) -> crate::config::Config {
        crate::config::Config::from_env(&|k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    }

    #[test]
    fn switches() {
        assert_eq!(decide(&cfg(&[])), LIFE_ON);
        assert_eq!(decide(&cfg(&[("VMMATE_NT_OFF", "lifetime")])), 0);
        assert_eq!(decide(&cfg(&[("VMMATE_NT_ON", "lifetime")])), LIFE_ON);
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "lifetime"),
                ("VMMATE_NT_VERIFY", "NtQueryInformationThread")
            ])),
            LIFE_ON | LIFE_VERIFY_THREAD
        );
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "token_info lifetime"),
                ("VMMATE_NT_VERIFY", "OBJ")
            ])),
            LIFE_ON | LIFE_VERIFY_THREAD | LIFE_VERIFY_PROCESS
        );
    }
}
