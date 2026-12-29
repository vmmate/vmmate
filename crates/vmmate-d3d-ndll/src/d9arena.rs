//! D9N W3a (docs/designs/d3d9-wow64-native.md §6e): the guest arena ([crate::guestheap]) wired into
//! the provider's Direct3D 9 path. Every CPU copy of the native D3D9 core (CpuStore levels and
//! Buffer9 copies through vmmate-d3d9's cpustore::STORE_ALLOC, in-place dynamic buffers through
//! core.rs's DYN_ALLOC) lives in guest memory below 4 GiB that the i686 side VirtualAllocs on a
//! HOST [host_query::ALLOC] query, so a Lock pointer is a guest address with no copy.
//!
//! - One heap for the process: a Mapping's free function carries no context, and every device shares
//!   the one 32-bit space. Allocation is rare (a level's first access, a dynamic buffer's new region).
//! - Need -> HOST tail -> re-issue ([run]): a hook that meets a [Need] records it with its request on
//!   the calling thread and refuses. A call that then failed is discarded and tails HOST ALLOC; its
//!   re-issue adds the answered region, allocates the recorded request at once and parks the block
//!   on the thread, so the retried hook gets it whatever other threads take meanwhile. A call that
//!   succeeded without the memory (a fallback path) keeps its result; the Need is owed, and the
//!   thread's next call asks for it before running anything, even a call that needs no memory (one
//!   extra HOST tail per fallback, never more). An answer of 0 or a refused region:
//!   the re-issue runs with the hooks refusing, so the core answers what com.rs answers when memory
//!   runs out.
//! - Released regions go out as [d9::teardown::FREE] entries of the calling device's teardown queue,
//!   with a WAKE tail of slot kind [vmmate_d3d_w64abi::slot_kind::TEARDOWN] ([take_teardown]); the
//!   wake stub VirtualFrees them. The owed wakes are process-wide ([OWED]): a
//!   wake goes out only at the end of a call on its own device, from whichever thread makes it, and
//!   [forget_block] drops it for every thread before the block is freed.
//! - Row 439 N3: a block that may hold old bytes is zeroed before it is handed out; fresh regions
//!   (zero pages) are not cleared again.
//!
//! Kill switch: VMMATE_D3D9_NATIVE=0 (the native family off; nothing here is installed).

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use vmmate_d3d_w64abi::{d9, host_query};
use vmmate_d3d9::cpustore::{AppMemory, STORE_ALLOC};

use crate::call::{Res, Stop};
use crate::guest::Guest;
use crate::guestheap::{AllocErr, GRAN, GuestHeap, HeapStats, Need, RegionErr};
use crate::recorder::Mapping;

/// VMMATE_D3D9_NATIVE (default on, =0 off): the native D3D9 family.
pub fn native_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_NATIVE"))
}

/// The alignment core.rs's dynamic regions need (its DYN_PAGE: Metal wraps whole 16 KiB pages).
pub const DYN_ALIGN: u32 = 16 << 10;

static HEAP: LazyLock<Mutex<GuestHeap>> = LazyLock::new(Mutex::default);

/// Host address minus guest address: 0 in the engine (guest memory is host memory below 4 GiB);
/// tests place fake guest regions in host memory.
static HOST_DELTA: AtomicUsize = AtomicUsize::new(0);

fn heap() -> MutexGuard<'static, GuestHeap> {
    HEAP.lock().unwrap_or_else(|e| e.into_inner())
}

fn host(addr: u32) -> *mut u8 {
    (addr as usize).wrapping_add(HOST_DELTA.load(Ordering::Relaxed)) as *mut u8
}

fn guest_of(p: *mut u8) -> u32 {
    (p as usize).wrapping_sub(HOST_DELTA.load(Ordering::Relaxed)) as u32
}

/// The heap's counters (d9_arena_kb=, d9_alloc_q=).
pub fn stats() -> HeapStats {
    heap().stats()
}

/// A request a hook could not serve, and the region it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Want {
    len: u32,
    align: u32,
    need: Need,
}

/// The block a re-issue allocated for its recorded request.
#[derive(Clone, Copy, Debug)]
struct Parked {
    len: u32,
    align: u32,
    addr: u32,
    dirty: u32,
}

thread_local! {
    /// The first Need this thread met and has not asked for yet.
    static WANT: Cell<Option<Want>> = const { Cell::new(None) };
    static PARKED: Cell<Option<Parked>> = const { Cell::new(None) };
    /// The answer failed or was refused: the hooks refuse for the rest of the call.
    static REFUSE: Cell<bool> = const { Cell::new(false) };
    /// The d9 block of the device this thread's current call ran on through [run] (0: none), until
    /// [take_teardown] at the call's end.
    static CALL_BLOCK: Cell<u32> = const { Cell::new(0) };
    /// Inside [run]: only there is a Need recorded (elsewhere nothing would ask for it).
    static IN_RUN: Cell<bool> = const { Cell::new(false) };
    /// HOST ALLOC tails this call has made without completing.
    static ROUNDS: Cell<u32> = const { Cell::new(0) };
    /// The d9 block of a device this thread's call destroyed ([final_teardown]), until
    /// [take_teardown] at the call's end; then [FINAL_SENT] while its tail goes out.
    static FINAL: Cell<u32> = const { Cell::new(0) };
    static FINAL_SENT: Cell<u32> = const { Cell::new(0) };
}

/// Hook requests refused outside [run] (a core entry point a provider path did not wrap; nothing
/// would ask for its region). Expected 0.
static OUTSIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [OUTSIDE]'s count (the D9N stats line's d9_alloc_outside=).
pub fn outside_refusals() -> u64 {
    OUTSIDE.load(Ordering::Relaxed)
}

/// HOST ALLOC rounds one call may take (each adds a region); then it answers the core's own
/// out-of-memory result.
pub const MAX_ROUNDS: u32 = 3;

#[cfg(test)]
thread_local! {
    /// Tests: this thread's hooks serve host memory, as with no hooks installed.
    pub(crate) static HOST_ARM: Cell<bool> = const { Cell::new(false) };
}

/// Installs the hooks (once, with the native family on).
pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if native_on() {
        ONCE.call_once(|| {
            let _ = STORE_ALLOC.set(store_alloc);
            let _ = crate::d3d9::core::DYN_ALLOC.set(dyn_alloc);
        });
    }
}

/// len bytes at align from the arena, zeroed: the parked block, a block of the heap, or None (the
/// Need is recorded).
fn take(len: usize, align: u32) -> Option<u32> {
    let len = u32::try_from(len).ok().filter(|&l| l > 0)?;
    let parked = PARKED
        .get()
        .filter(|p| p.len == len && p.align == align)
        .inspect(|_| PARKED.set(None));
    let (addr, dirty) = match parked {
        Some(p) => (p.addr, p.dirty),
        None if REFUSE.get() => return None,
        None => {
            let got = heap().alloc_dirty(len, align);
            match got {
                Ok(b) => b,
                Err(AllocErr::Need(need)) => {
                    if !IN_RUN.get() {
                        OUTSIDE.fetch_add(1, Ordering::Relaxed);
                    } else if WANT.get().is_none() {
                        WANT.set(Some(Want { len, align, need }));
                    }
                    return None;
                }
                Err(AllocErr::Invalid) => return None,
            }
        }
    };
    if dirty > 0 {
        // SAFETY: the first bytes of a block of len bytes the heap handed to this caller alone, in
        // a region the i686 side committed read/write for the arena.
        unsafe { std::ptr::write_bytes(host(addr), 0, dirty.min(len) as usize) };
    }
    Some(addr)
}

/// A CpuStore's allocation in the arena; back to the heap when the store drops it.
#[derive(Debug)]
struct ArenaMem {
    addr: u32,
    len: usize,
}

impl AppMemory for ArenaMem {
    fn bytes(&self) -> &[u8] {
        // SAFETY: len bytes of an arena block this value owns until it drops.
        unsafe { std::slice::from_raw_parts(host(self.addr), self.len) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in bytes; the store holds this value mutably.
        unsafe { std::slice::from_raw_parts_mut(host(self.addr), self.len) }
    }
}

impl Drop for ArenaMem {
    fn drop(&mut self) {
        heap().free(self.addr);
    }
}

/// cpustore::STORE_ALLOC: len zeroed bytes on 16.
fn store_alloc(len: usize) -> Option<Box<dyn AppMemory>> {
    #[cfg(test)]
    if HOST_ARM.get() {
        return Some(Box::new(HostMem(vec![0; len].into_boxed_slice())));
    }
    let addr = take(len, GRAN)?;
    Some(Box::new(ArenaMem { addr, len }))
}

/// core::DYN_ALLOC: len zeroed bytes (a 16 KiB multiple) on 16 KiB.
fn dyn_alloc(len: usize) -> Option<Mapping> {
    #[cfg(test)]
    if HOST_ARM.get() {
        return host_mapping(len);
    }
    let addr = take(len, DYN_ALIGN)?;
    // SAFETY: len zeroed bytes at the block's host address, freed by free_dyn once.
    Some(unsafe { Mapping::from_raw(host(addr), len, free_dyn) })
}

/// Frees a [dyn_alloc] block (after its fence: the recorder retires the Mapping).
unsafe fn free_dyn(p: *mut u8, _len: usize) {
    heap().free(guest_of(p));
}

fn failed(eax: u32) -> bool {
    eax & 0x8000_0000 != 0
}

/// The running call recorded a Need and will tail HOST ALLOC and re-run (it has rounds left).
pub(crate) fn will_rerun() -> bool {
    WANT.get().is_some() && ROUNDS.get() < MAX_ROUNDS
}

fn ask(w: Want) -> Stop {
    ROUNDS.set(ROUNDS.get() + 1);
    Stop::Host {
        hwnd: w.need.bytes,
        query: host_query::ALLOC,
    }
}

/// Runs one native D3D9 call f of the device whose d9 block is at guest address block (0: none,
/// e.g. the IDirect3D9 object) inside the arena's tail protocol. A handler that knows what it will
/// allocate calls [reserve] first; the re-run of a call that failed for want of memory is the
/// backstop for the rest (its repeats are idempotent: docs/designs/d3d9-wow64-native.md §6e).
/// f returns an HRESULT (bit 31: failed); a method that returns a count or a pointer never
/// allocates through the hooks. A call that may free the device's d9 block (its final Release)
/// passes block 0 and calls [forget_block] first, so no FREE entry or owed WAKE names a freed block.
pub fn run<G: Guest>(guest: &G, block: u32, f: impl FnOnce() -> Res) -> Res {
    // Only ctx::call::finish ([take_teardown]) clears CALL_BLOCK, so every
    // caller of run ends in finish; otherwise the next call's finish could name a stale device
    debug_assert_eq!(CALL_BLOCK.get(), 0, "d9arena::run without finish");
    install();
    if let Some(w) = WANT.take() {
        match crate::ctx::call::host_answer(host_query::ALLOC) {
            Some(base) => answered(base, w),
            None => {
                WANT.set(Some(w));
                return Err(ask(w));
            }
        }
    }
    IN_RUN.set(true);
    let r = f();
    IN_RUN.set(false);
    REFUSE.set(false);
    if let Some(p) = PARKED.take() {
        heap().unpark(p.addr);
    }
    let r = match (r, WANT.get()) {
        (Ok(eax), Some(w)) if failed(eax) && ROUNDS.get() < MAX_ROUNDS => Err(ask(w)),
        (Ok(eax), Some(_)) if failed(eax) => {
            WANT.set(None);
            Ok(eax)
        }
        (r, _) => r,
    };
    if !matches!(r, Err(Stop::Host { query, .. }) if query == host_query::ALLOC) {
        ROUNDS.set(0);
    }
    if r.is_ok() && block != 0 {
        drain(guest, block);
    }
    CALL_BLOCK.set(if r.is_ok() { block } else { 0 });
    r
}

/// Reserves len bytes at align for the hook call the running call will make (a CpuStore's first
/// access, a dynamic buffer's new region), before it commits anything: Err asks for the region
/// first. The block waits parked for the hook; unused, it goes back at the end of the call.
pub fn reserve(len: usize, align: u32) -> Res<()> {
    #[cfg(test)]
    if HOST_ARM.get() {
        return Ok(());
    }
    let Ok(len) = u32::try_from(len) else {
        return Ok(());
    };
    if PARKED
        .get()
        .is_some_and(|p| p.len == len && p.align == align)
        || REFUSE.get()
    {
        return Ok(());
    }
    if let Some(p) = PARKED.take() {
        heap().unpark(p.addr);
    }
    let got = heap().alloc_dirty(len, align);
    match got {
        Ok((addr, dirty)) => {
            PARKED.set(Some(Parked {
                len,
                align,
                addr,
                dirty,
            }));
            Ok(())
        }
        Err(AllocErr::Need(need)) if ROUNDS.get() < MAX_ROUNDS => {
            let w = Want { len, align, need };
            WANT.set(Some(w));
            Err(ask(w))
        }
        Err(_) => Ok(()),
    }
}

/// The re-issue of a HOST ALLOC: adds the region and parks the recorded request's block; on
/// failure the rest of the call refuses.
fn answered(base: u32, w: Want) {
    let mut h = heap();
    match h.add(base, w.need) {
        Ok(()) => match h.alloc_dirty(w.len, w.align) {
            Ok((addr, dirty)) => PARKED.set(Some(Parked {
                len: w.len,
                align: w.align,
                addr,
                dirty,
            })),
            Err(_) => REFUSE.set(true),
        },
        Err(e) => {
            if matches!(e, RegionErr::Unaligned | RegionErr::Wraps) {
                h.give_back(base);
            }
            REFUSE.set(true);
        }
    }
}

/// Moves the heap's released regions into block's teardown queue as FREE entries; what does not
/// fit (or faults) stays owed. Marks the WAKE TEARDOWN this call owes.
fn drain<G: Guest>(guest: &G, block: u32) {
    // the heap's lock orders every producer of every queue
    let mut h = heap();
    if !h.releases_due() {
        return;
    }
    let bases = h.take_releases();
    let n = push_free(guest, block, &bases);
    if n > 0 {
        owe(block);
    }
    if n < bases.len() {
        h.put_back_releases(bases[n..].to_vec());
    }
}

/// Appends FREE entries for bases to the teardown queue at block (head written here, tail by the
/// wake stub); the number written.
pub fn push_free<G: Guest>(guest: &G, block: u32, bases: &[u32]) -> usize {
    push(guest, block, bases.iter().map(|&b| (d9::teardown::FREE, b)))
}

/// D9N §6f S1: the DEVICE entry of a device's final Release (after its FREE entries). False when
/// the queue is full or faults (the companion then stays owed, `d9_teardown_owed=`).
pub fn push_device<G: Guest>(guest: &G, block: u32, companion: u32) -> bool {
    // the heap's lock orders every producer of every queue
    let _h = heap();
    let ok = push(
        guest,
        block,
        [(d9::teardown::DEVICE, companion)].into_iter(),
    ) == 1;
    if !ok {
        TEARDOWN_OWED.fetch_add(1, Ordering::Relaxed);
    }
    ok
}

/// Appends (kind, id) entries to the teardown queue at block; the number written.
fn push<G: Guest>(guest: &G, block: u32, entries: impl Iterator<Item = (u32, u32)>) -> usize {
    let q = block.wrapping_add(d9::TEARDOWN);
    let (Ok(head), Ok(tail)) = (guest.read_u32(q), guest.read_u32(q.wrapping_add(4))) else {
        return 0;
    };
    let used = head.wrapping_sub(tail);
    if used > d9::TEARDOWN_SLOTS {
        return 0;
    }
    let mut at = head;
    let mut n = 0;
    for (kind, id) in entries.take((d9::TEARDOWN_SLOTS - used) as usize) {
        let e = q.wrapping_add(8 + (at % d9::TEARDOWN_SLOTS) * 8);
        if guest.write_u32(e, kind).is_err() || guest.write_u32(e.wrapping_add(4), id).is_err() {
            break;
        }
        at = at.wrapping_add(1);
        n += 1;
    }
    // the entries before the head (the stub reads them after its acquire load of the head)
    std::sync::atomic::fence(Ordering::Release);
    if n > 0 && guest.write_u32(q, at).is_err() {
        return 0;
    }
    n
}

/// The d9 blocks whose teardown queues hold entries no WAKE TEARDOWN has carried yet, for every
/// thread (a call that filled one may end with a kick instead, or find no wait slot). A small set:
/// one entry per device with owed frees.
static OWED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn owed() -> MutexGuard<'static, Vec<u32>> {
    OWED.lock().unwrap_or_else(|e| e.into_inner())
}

fn owe(block: u32) {
    let mut o = owed();
    if !o.contains(&block) {
        o.push(block);
    }
}

/// At the end of every call ([crate::ctx::call::finish]): the d9 block of the device this call ran
/// on when its teardown queue is owed a WAKE and the call can carry one (eligible: it has no kick),
/// so the call ends with a WAKE tail of slot kind TEARDOWN naming it; else None. Only the call's own
/// device: the app holds that device for the length of the call, so the block outlives the stub,
/// while another device's block may be freed by a final Release on another thread. Always ends the
/// thread's call (a later call that does not go through [run] never sees this one's device).
pub fn take_teardown(eligible: bool) -> Option<u32> {
    FINAL_SENT.set(0);
    let f = FINAL.replace(0);
    if f != 0 {
        CALL_BLOCK.set(0);
        if !eligible {
            TEARDOWN_OWED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        FINAL_SENT.set(f);
        TEARDOWNS.fetch_add(1, Ordering::Relaxed);
        return Some(f);
    }
    let b = CALL_BLOCK.replace(0);
    if !eligible || b == 0 {
        return None;
    }
    let mut o = owed();
    let i = o.iter().position(|&x| x == b)?;
    o.swap_remove(i);
    Some(b)
}

/// The device's d9 block goes away (its final Release, before the i686 side frees the block): an
/// owed WAKE TEARDOWN naming it is dropped for every thread (the queue dies with the block; its
/// FREE entries were claimed by no stub and the regions stay reserved, a bounded leak at device
/// teardown).
pub fn forget_block(block: u32) {
    owed().retain(|&x| x != block);
    if CALL_BLOCK.get() == block {
        CALL_BLOCK.set(0);
    }
}

/// D9N §6f S1 (rev 2 M1): the call that ran the device's final Release ends with a WAKE TEARDOWN
/// naming its block (the FREE entries the arena drained, then the DEVICE entry), whatever is owed:
/// forget_block first, so no other thread's call names the block from here on.
pub fn final_teardown(block: u32) {
    forget_block(block);
    FINAL.set(block);
}

/// A WAKE TEARDOWN the call could not send (no wait slot, or the tail failed): it stays owed to the
/// next call on that device (the queue keeps its entries). Runs within the call on that device, so
/// the block is still alive. A final Release's block has no next call: its entries wait in the
/// queue and are counted (`d9_teardown_owed=`).
pub fn put_back_teardown(block: u32) {
    if FINAL_SENT.replace(0) == block {
        TEARDOWNS.fetch_sub(1, Ordering::Relaxed);
        TEARDOWN_OWED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    owe(block);
}

/// Final Releases whose WAKE TEARDOWN went out (`d9_teardown=`) and whose did not or whose DEVICE
/// entry did not fit (`d9_teardown_owed=`).
static TEARDOWNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TEARDOWN_OWED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// (`d9_teardown=`, `d9_teardown_owed=`).
pub fn teardown_counts() -> (u64, u64) {
    (
        TEARDOWNS.load(Ordering::Relaxed),
        TEARDOWN_OWED.load(Ordering::Relaxed),
    )
}

/// Tests that touch the process-wide heap or the teardown queues run one at a time.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// Tests (under [TEST_SERIAL]): an empty heap, nothing owed, and the given region releases due.
#[cfg(test)]
pub(crate) fn reset_for_tests(releases: Vec<u32>) {
    let mut h = heap();
    *h = GuestHeap::default();
    h.put_back_releases(releases);
    owed().clear();
    FINAL.set(0);
    CALL_BLOCK.set(0);
}

#[cfg(test)]
#[derive(Debug)]
struct HostMem(Box<[u8]>);

#[cfg(test)]
impl AppMemory for HostMem {
    fn bytes(&self) -> &[u8] {
        &self.0
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

#[cfg(test)]
fn host_mapping(len: usize) -> Option<Mapping> {
    let layout = std::alloc::Layout::from_size_align(len, DYN_ALIGN as usize).ok()?;
    // SAFETY: nonzero size; freed by free_host with the same layout.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    // SAFETY: len zeroed bytes at p.
    (!p.is_null()).then(|| unsafe { Mapping::from_raw(p, len, free_host) })
}

#[cfg(test)]
unsafe fn free_host(p: *mut u8, len: usize) {
    if let Ok(layout) = std::alloc::Layout::from_size_align(len, DYN_ALIGN as usize) {
        // SAFETY: allocated by host_mapping with this layout.
        unsafe { std::alloc::dealloc(p, layout) };
    }
}

#[cfg(test)]
#[path = "d9arena_tests.rs"]
mod tests;
