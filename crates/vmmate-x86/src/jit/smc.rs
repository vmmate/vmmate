//! Code written into writable memory after it was translated (JIT compilers inside the guest:
//! PCRE2's sljit, LuaJIT, script engines). x86 needs no instruction-cache flush, so such code is
//! rewritten without any notification (sljit reuses freed space in its RWX chunks): the old
//! translations would keep running. A Qt program using PCRE2's JIT crashed that way.
//!
//! As QEMU's user mode does: once a block is translated from a host page that is writable, the
//! page is made read-only (host protection only; Wine's own view is unchanged). The first write to
//! it from anywhere (generated code, ARM64EC code, Wine's unix side) faults; the fault hook's first
//! stage (or our own SIGSEGV/SIGBUS handler) restores the protection, drops the page's translations
//! and lets the write retry. The page is protected again when code in it is translated again.
//!
//! - Pages whose writes keep missing the code (code and hot data sharing a page: 16 KiB host
//!   pages hold several 4 KiB sections of an x64 image) stop being protected after
//!   [`MAX_FAULTS`] rounds in a row in which every dropped block came back from the same bytes.
//!   Such a page stays given up until a notification finds it gone or under another protection
//!   than it was left with (a free, an unmap, a protection change), which removes its slot.
//! - A page that was not writable when translated is remembered; a write fault on it still drops
//!   its translations (Wine's W^X flip makes an RX page writable on the first write without
//!   telling us) and is then left to Wine.
//! - Writes by the kernel (a `read()` into such a page) fail with EFAULT instead of faulting;
//!   rare for code pages.
//!
//! The table is lock-free for the signal handler: keys (page addresses) are only inserted and
//! removed under a translator's lock and the table's writer lock ([`WRITER`]: one table serves
//! every translator of the process, x86-64 and i386 alike).
//!
//! **Owners** (emu-6, x86-emulator.md 10.35). A page may hold code translated by both of a WoW64
//! process's translators, so a slot records a set of owners ([`MASK`]): one bit per translator
//! that tracked the page, sticky until the slot is removed or the translator goes
//! ([`forget_owner`]). Translators are named by an index into a static registry ([`REG`],
//! [`register`]); the fault handler reads the registry lock-free and announces itself in the
//! entry's hazard count ([`ACTIVE`]) before it dereferences the translator, and
//! [`forget_owner`] unpublishes the entry and waits for the hazard count to reach zero before
//! the translator may be freed. A write fault takes the lock of every owner in the slot (in
//! index order), drops each one's translations of the page, and changes the slot's state and
//! the page's protection in one [`WRITER`] section: a translator that is not an owner yet either
//! joins before that section (the handler sees the set grew and retries the write) or after it
//! (it finds the page writable and protects it afresh). A [`forget`] by one translator that
//! un-tracks a page (its protection changed, or it was freed) tells the slot's other owners to
//! drop their code there too ([`post`], drained by their run loops: [`take_cross`]).
//!
//! **Double-mapped code** (.NET's W^X, on by default since .NET 7: the code heap is a pagefile
//! section mapped once executable and written through other, read-write views). A write through
//! the read-write view never touches the executable view's pages, so their protection cannot see
//! it. Translated pages in shared memory (a file or pagefile section's memory object) are
//! therefore indexed by memory object and offset ([`AliasIndex`], one per [`SharedJit`], under
//! its lock), and every other view of the same bytes that is writable is made read-only too
//! ([`ALIAS`] pages). A write fault on an alias page restores its protection, drops the
//! translations of every code page at the same object offset and retries, as for a code page.
//! Views mapped later (ntdll's mapping hook, `__wine_set_emulator_map_hook`) and views made
//! writable later (protection-change notifications reach [`refresh`] through `Jit::invalidate`)
//! are checked against the index. An alias page that changed behind us (its protection, or the
//! memory under it) drops the code it aliases. Code from shared pages never goes to the
//! persistent cache (marked [`WRITTEN`]). Shared memory is told by the entry's Mach share mode
//! (and, for a writable file mapped once, its pager and maximum protection); views are matched
//! by object id alone (the share mode of a page changes with its residency).
//!
//! **Protection Wine applies again** (emu-12). Wine re-applies protections to host pages in
//! many places no PE-side notification reports (a commit of committed pages, write-watch and
//! guard-page resolution, its unix side, system APCs run for other processes), which gave a
//! write-protected code page its write access back without a fault (emu-11: V8's pooled code
//! pages). The engine's host hook filters each such protection inside Wine before it is
//! applied ([`host_filter_begin`], emu-12b: a tracked page keeps its write access off on the
//! host, its translations stay valid, and its next write faults as usual), re-protects and
//! invalidates a tracked page that became writable when the filter could not run
//! ([`host_writable`]), and reports resets, decommits and unmaps as contents changes
//! ([`host_change_matters`], then a deferred invalidation). Kernel writes into guest buffers
//! (reads, receives, server replies, cross-process reads) are announced first
//! ([`before_kernel_write`]): a write-protected page would fail them with EFAULT.
//! The filter only tries the table's writer lock under Wine's virtual mutex (at most
//! [`HOOK_SPINS_LOCKED`] spins; busy: the deferred re-protect): NtProtectVirtualMemory and commits
//! wait for a busy table before they take the mutex ([`host_prepare`], holding nothing). The
//! fault paths keep their bounded waits: they hold the mutex only when Wine writes guest memory
//! under it (NtGetWriteWatch's address array), which is why nothing may hold the writer lock
//! while it waits for the mutex. `VMMATE_X86_SMC_NOWAIT=0`: the 50 ms wait under the mutex again.
//!
//! **Threads that are not ours**. A write fault on a tracked page by a thread
//! with no thread state of ours (a Wine or plain pthread: [`super::signals_ready`] false) never
//! takes a translator's lock in its handler: that would create its thread-local storage (malloc)
//! and wait on locks inside a signal handler. [`on_foreign_fault`] gives the page its write access
//! back and changes its slot as a resolve would, under [`hook_writer`]'s bounded take of
//! [`WRITER`], records the drop of the page's translations in a fixed queue ([`post_foreign`]) and
//! kicks every emulated thread out of generated code; the retried write then lands. Every thread of
//! ours drops the queued pages ([`drain_foreign`]) at its run loop before it looks any code up, so
//! after the write it runs at most the rest of the block it is in, as after a resolve. A full queue
//! drops every translation instead ([`FOREIGN_FULL`]). The kick is sticky: a thread that
//! translated the page again since such a write leaves that code at its first block entry, so a
//! writer in a loop would keep it from ever running it; after four drains in a row at one address
//! (`STALE_STEP`) the thread runs that instruction in the interpreter ([`FOREIGN_STEPS`]).
//! On by default since the all-on build: `VMMATE_X86_SMC_FOREIGN=0` turns it off (read once, by
//! [`enable`]); off, the handler resolves on any thread, as before.
//!
//! Known limits: writes from other processes into a shared section are not seen; an alias view
//! made writable without a notification (a change that keeps execute and drops write on a
//! neighbouring 4 KiB page of the same host page; the host hook leaves alias pages to a
//! deferred invalidation) is found only at the next mapping or
//! protection notification there, or when its code is translated afresh after a write through
//! a known alias; views mapped into this process by another one are
//! found by the first scan of their section only; a full table leaves an alias writable
//! ([`ALIAS_FULL`]); a code page of a writable executable view that is also another view's
//! alias and reaches [`MAX_FAULTS`] (given up) no longer drops the other view's code when
//! written; alias pages never give up (data written through a read-write view onto a
//! host page of running code faults each time); aliases are tracked per [`SharedJit`] (an
//! x86-64 and an i386 translator sharing double-mapped code do not see each other's).

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use super::{Jit, SharedJit};

/// 65,536 slots: 1 GiB of 16 KiB code pages. A large program filled the 16,384 slots it had
/// with read-only image text alone (256 MiB; cine lane, x86-emulator.md 10.33).
const SLOT_BITS: u32 = 16;
const SLOTS: usize = 1 << SLOT_BITS;
/// Longest probe run: a page lives within this many slots of its home. With the table full,
/// every lookup of an absent page walked all of it, under the owner's lock: a renderer's
/// instruction-cache flushes then held every other thread for seconds (10.33). Linear probing
/// first needs runs this long at about 80 % load (its longest run is about 100 slots at 60 %,
/// 200 at 70 %).
const MAX_PROBE: usize = 512;
/// One more than the largest displacement from home any key has been inserted at (never
/// lowered): lookups probe no further, so they cost what the table's actual clustering costs,
/// not [`MAX_PROBE`]. Raised by [`insert`] before the caller stores the key.
static REACH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
const TOMB: u64 = u64::MAX;
/// Write faults in a row after which no new code appeared in the page (data next to code) that
/// make us stop protecting it.
pub const MAX_FAULTS: u32 = 64;

/// Page state: kind in bits 0..8, the original host protection in bits 8..16, [`CHANGED`], and
/// the count of write faults in a row that changed no code from bit [`COUNT`] on.
const PROTECTED: u32 = 1;
/// Was not writable when translated: Wine may make it writable behind our back.
const READ_ONLY: u32 = 2;
/// Faulted too often: left writable, not tracked for writes. Bits 8..16 hold the protection
/// the page was left with and [`AOBJ`]/[`AOFF`] its memory (object and offset; 0 for memory
/// that is not shared), as the host reported them then, which tell the page from what is
/// mapped at its address next ([`given_up_same`]).
const GIVEN_UP: u32 = 3;
/// Another view's page of translated code (double mapping): made read-only by us; a write
/// drops the translations of the code it aliases ([`AOBJ`]/[`AOFF`]).
const ALIAS: u32 = 4;
/// New code was translated in the page since its last write fault (new block addresses, or
/// dropped blocks that came back from different bytes).
const CHANGED: u32 = 1 << 16;
const COUNT: u32 = 17;
/// Bits of the fault count (it stops at [`MAX_FAULTS`]).
const COUNT_MASK: u32 = 0x1fff;
/// A block that starts in the page was published while the page had a slot
/// ([`note_translation`]): sticky until the slot is removed. A page given up without it took
/// its write faults for other pages' blocks alone (the bytes their flag look-ahead read in
/// it), and is tracked again when a block of its own is translated.
const OWN: u32 = 1 << 30;
/// The page took a write fault (or a kernel write) since it was first tracked: sticky, kept
/// by retranslations (the persistent cache saves no code from such pages).
const WRITTEN: u32 = 1 << 31;
const _: () = assert!(MAX_FAULTS <= COUNT_MASK && (COUNT_MASK << COUNT) & (OWN | WRITTEN) == 0);

static KEYS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static STATE: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
/// Per slot: the owners of the page (bit `r`: registry entry `r`, [`Owner`]). Set (ORed) under
/// [`WRITER`] before the key is stored, cleared by [`remove_slot`] after the key and by
/// [`forget_owner`]; 0 only while the slot is being removed.
static MASK: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static ENABLED: AtomicBool = AtomicBool::new(false);
static USED: AtomicBool = AtomicBool::new(false);
/// Per slot: the memory object (`object_id_full`) and offset of the page when a write to it
/// changes code seen through another view (an [`ALIAS`] page, or a code page that is also
/// another view's alias), or the memory a [`GIVEN_UP`] page was given up in; 0 otherwise.
/// Written under the owner's lock before the key (a given-up page's under [`WRITER`]).
static AOBJ: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static AOFF: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Some code page lies in shared memory (an [`AliasIndex`] is not empty).
static ALIASES: AtomicBool = AtomicBool::new(false);

/// Alias pages write-protected / their write faults / address-space scans (`VMMATE_X86_STATS`).
pub static ALIAS_PROTECTS: AtomicU64 = AtomicU64::new(0);
pub static ALIAS_FAULTS: AtomicU64 = AtomicU64::new(0);
pub static ALIAS_SCANS: AtomicU64 = AtomicU64::new(0);
/// Alias pages that could not be write-protected because the table was full.
pub static ALIAS_FULL: AtomicU64 = AtomicU64::new(0);

/// Pages made read-only / write faults resolved / pages given up (`VMMATE_X86_STATS`).
pub static PROTECTS: AtomicU64 = AtomicU64::new(0);
/// Code pages left untracked because their probe window was full (`VMMATE_X86_STATS`).
pub static TABLE_FULL: AtomicU64 = AtomicU64::new(0);
pub static WRITE_FAULTS: AtomicU64 = AtomicU64::new(0);
pub static GIVE_UPS: AtomicU64 = AtomicU64::new(0);
/// Given-up pages tracked again because the first block of their own was translated
/// ([`note_translation`]).
pub static GIVE_UPS_UNDONE: AtomicU64 = AtomicU64::new(0);
/// Notifications that covered a read-only code page in part and kept it tracked ([`forget`]),
/// and the host protection queries that decided it (one per such page, kept or
/// reset).
pub static PARTIAL_KEPT: AtomicU64 = AtomicU64::new(0);
pub static PARTIAL_QUERIES: AtomicU64 = AtomicU64::new(0);
/// Given-up slots [`forget`] removed because their memory went or its protection changed,
/// the host protection queries that decided it (one per given-up slot a
/// notification covers, kept or removed), and the given-up slots a view mapped under another
/// protection took over ([`protect_alias`]; not among the removed).
pub static GIVEN_UP_REMOVED: AtomicU64 = AtomicU64::new(0);
pub static GIVEN_UP_QUERIES: AtomicU64 = AtomicU64::new(0);
pub static GIVEN_UP_TAKEN: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_X86_UNTRACKED=1` (a diagnostic, off by default): why a page that holds
/// translated code has no slot. The stale scan finds V8's jump-table slots stale on such a page
/// ("untracked"), so their patch never faults. Each way a page can end up there is counted
/// ([`WHY`]) and its newest events kept ([`why`]): a protection that found the probe window full or no
/// region, or a slot removed later (alias slots, an owner that went away).
static WHY_ON: AtomicBool = AtomicBool::new(false);

/// Why a page has no slot, for [`note`]. The discriminants index [`WHY`] and [`WHY_NAMES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    TableFull = 1,
    NoRegion = 2,
    RegionAbove = 3,
    AliasPruned = 4,
    FilterAlias = 5,
    ForgetAlias = 6,
    FaultAlias = 7,
    OwnerGone = 8,
    ProtChanged = 9,
    ReadOnlyReset = 10,
    GivenUpGone = 11,
}

const WHY_NAMES: [&str; 12] = [
    "",
    "table full",
    "no region",
    "region above the page",
    "alias slot pruned",
    "alias slot dropped by a protection change",
    "alias slot dropped by a forget",
    "alias slot dropped by a write fault",
    "owner gone",
    "protection changed (write-protected slot reset by a notification)",
    "read-only slot reset by a flush or protection change",
    "given-up slot removed (its memory went or its protection changed)",
];

/// Events per [`Why`] (`VMMATE_X86_UNTRACKED=1` only; index 0 unused).
pub static WHY: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Blocks published while one of their instruction pages had no slot (`Jit::publish`).
pub static PUBLISHED_UNTRACKED: AtomicU64 = AtomicU64::new(0);

/// The newest untrack events: page; reason (bits 0..8), the slot's kind before (8..16) and the
/// monotonic time in ms (32..64); the thread.
const RING: usize = 1024;
static RPAGE: [AtomicU64; RING] = [const { AtomicU64::new(0) }; RING];
static RINFO: [AtomicU64; RING] = [const { AtomicU64::new(0) }; RING];
static RTID: [AtomicU64; RING] = [const { AtomicU64::new(0) }; RING];
static RNEXT: AtomicU64 = AtomicU64::new(0);

/// Whether `VMMATE_X86_UNTRACKED=1` is on.
pub fn why_on() -> bool {
    WHY_ON.load(Ordering::Relaxed)
}

fn now_ms() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain clock read into a local (async-signal-safe).
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}

/// `page` lost its slot or never got one, for `why` (`st`: the slot's state before, 0 when
/// there was none). Lock-free and async-signal-safe (fault handler, host hook).
fn note(page: u64, why: Why, st: u32) {
    if !why_on() {
        return;
    }
    WHY[why as usize].fetch_add(1, Ordering::Relaxed);
    let n = RNEXT.fetch_add(1, Ordering::Relaxed) as usize % RING;
    RPAGE[n].store(0, Ordering::Release);
    RINFO[n].store(
        why as u64 | u64::from(st & 0xff) << 8 | now_ms() << 32,
        Ordering::Release,
    );
    RTID[n].store(this_thread(), Ordering::Release);
    RPAGE[n].store(page, Ordering::Release);
}

/// Whether the page of `addr` has a slot with a kind (protected, read-only, given up, alias).
pub fn tracked(addr: u64) -> bool {
    find(addr & !(page_size() - 1)).is_some_and(|i| STATE[i].load(Ordering::Acquire) & 0xff != 0)
}

/// Whether SMC write tracking is enabled ([`enable`]).
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Whether the page of `addr` is actively write-tracked (`PROTECTED` or `READ_ONLY`, regardless of
/// whether it was previously `WRITTEN`) with `owner` among its owners. Uses `SeqCst` on `STATE`
/// to pair with [`release_written`] when arming x64-heap guard slots.
pub(crate) fn watching(owner: Owner, addr: u64) -> bool {
    ENABLED.load(Ordering::Acquire)
        && find(addr & !(page_size() - 1)).is_some_and(|i| {
            let st = STATE[i].load(Ordering::SeqCst);
            matches!(st & 0xff, PROTECTED | READ_ONLY)
                && MASK[i].load(Ordering::Acquire) & owner.bit() != 0
        })
}

/// Whether the page of `addr` is write-protected or read-only by us with `owner` among its
/// owners and was never written ([`WRITTEN`]): a write, or a protection change that grants write
/// access, drops `owner`'s code there. A written page may be shared memory whose other views an
/// alias write fault disarmed while this one stayed protected: only [`protect`] arms them again
/// (`retrack`), so it is not skipped. Lock-free (the flag look-ahead's look before it
/// protects a page it reads).
pub(crate) fn owned(owner: Owner, addr: u64) -> bool {
    find(addr & !(page_size() - 1)).is_some_and(|i| {
        let st = STATE[i].load(Ordering::Acquire);
        matches!(st & 0xff, PROTECTED | READ_ONLY)
            && st & WRITTEN == 0
            && MASK[i].load(Ordering::Acquire) & owner.bit() != 0
    })
}

/// Blocks translated with the entry check because a page of theirs was writable on the host with
/// no slot to see its writes (`Jit::publish`, SIG2; `VMMATE_X86_STATS`).
pub static ENTRY_CHECKED: AtomicU64 = AtomicU64::new(0);

/// Single-step blocks on such a page, which have no entry check: dropped after their one run.
pub static ONE_SHOT: AtomicU64 = AtomicU64::new(0);

/// SIG2's rules, on unless `VMMATE_X86_SMC_STRICT=0` (the kill switch): no block is kept
/// unchecked on a host page that is writable without a slot (entry-checked blocks at publish in
/// tier 1, refused regions in tier 2, and the edge host pages of a notification).
static STRICT: AtomicBool = AtomicBool::new(true);

/// Whether SIG2's rules are on ([`STRICT`]).
pub fn strict() -> bool {
    STRICT.load(Ordering::Relaxed)
}

/// The page of `addr` is writable on the host and has no slot (a full probe window, no region
/// when it was protected): a write there faults nowhere, so code translated from it must not be
/// kept (SIG2). False with tracking off. A Mach query only for a page without a slot.
pub(crate) fn untracked_writable(addr: u64) -> bool {
    ENABLED.load(Ordering::Relaxed)
        && strict()
        && !tracked(addr)
        && host_prot(addr & !(page_size() - 1)).is_some_and(|p| p & libc::PROT_WRITE != 0)
}

/// Tests: set [`STRICT`] (after [`enable`], which reads `VMMATE_X86_SMC_STRICT`).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_strict_for_tests(on: bool) {
    STRICT.store(on, Ordering::Relaxed);
}

/// Tests: fill the free slots of `page`'s probe window with keys of no page, so that `page`
/// gets no slot; returns them for [`empty_slots_for_tests`].
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn fill_window_for_tests(page: u64) -> Vec<usize> {
    let _w = writer();
    let ps = page_size();
    let h = home(page);
    let mut filled = Vec::new();
    for k in 0..MAX_PROBE {
        let i = (h + k) % SLOTS;
        if matches!(KEYS[i].load(Ordering::Acquire), 0 | TOMB) {
            KEYS[i].store(0x7c40_0000_0000 + k as u64 * ps, Ordering::Release);
            filled.push(i);
        }
    }
    filled
}

/// Tests: remove the slots [`fill_window_for_tests`] filled.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn empty_slots_for_tests(slots: Vec<usize>) {
    let _w = writer();
    for i in slots {
        remove_slot(i);
    }
}

/// The newest untrack event of the page of `addr` (`VMMATE_X86_UNTRACKED=1`).
pub fn why(addr: u64) -> String {
    let page = addr & !(page_size() - 1);
    let next = RNEXT.load(Ordering::Acquire);
    let now = now_ms();
    for k in 1..=next.min(RING as u64) {
        let n = ((next - k) % RING as u64) as usize;
        if RPAGE[n].load(Ordering::Acquire) != page {
            continue;
        }
        let info = RINFO[n].load(Ordering::Acquire);
        let kind = match (info >> 8) as u32 & 0xff {
            0 => "none",
            PROTECTED => "protected",
            READ_ONLY => "read-only",
            GIVEN_UP => "given-up",
            ALIAS => "alias",
            _ => "other",
        };
        return format!(
            "untracked: {} (slot before: {kind}) {} ms ago, thread {:#x}",
            WHY_NAMES[(info & 0xff) as usize],
            now.saturating_sub(info >> 32),
            RTID[n].load(Ordering::Acquire)
        );
    }
    // no event: what the slot itself says (a write fault leaves a slot without a kind until
    // the page is translated again, and its blocks go with the fault; a page without any slot
    // was never protected)
    match find(page).map(|i| STATE[i].load(Ordering::Acquire)) {
        Some(st) if st & WRITTEN != 0 => {
            "untracked: code dropped by its last write fault (slot without a kind until translated again)".into()
        }
        Some(_) => "untracked: slot without a kind, no event recorded".into(),
        None => "untracked: never protected (no slot, no event recorded)".into(),
    }
}

/// The counts, for the STATS and `LOCKPROF_EVERY` lines.
pub fn why_summary() -> String {
    if !why_on() {
        return "untracked code pages: off".into();
    }
    let mut s = String::from("untracked code pages:");
    for (i, name) in WHY_NAMES.iter().enumerate().skip(1) {
        s += &format!(" {name} {}", WHY[i].load(Ordering::Relaxed));
    }
    s + &format!(
        " published untracked {}",
        PUBLISHED_UNTRACKED.load(Ordering::Relaxed)
    )
}

/// A translator ([`SharedJit`]) as the table knows it: its index in the owner registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner(u8);

impl Owner {
    fn bit(self) -> u64 {
        1 << self.0
    }

    fn idx(self) -> usize {
        self.0 as usize
    }
}

/// Registry entries: one per live translator (a WoW64 process has two; test processes more).
const OWNERS: usize = 64;
/// Entries taken ([`register`]) and not yet given back ([`forget_owner`]'s last step).
static CLAIMED: AtomicU64 = AtomicU64::new(0);
/// The translator of each entry; null before [`publish`] and from the start of
/// [`forget_owner`].
///
/// Use-after-free safety (the fault handler dereferences these without a lock): a handler first
/// raises the entry's [`ACTIVE`] count and then reads the pointer, both SeqCst; [`forget_owner`]
/// first nulls the pointer and then waits for the count to be zero, both SeqCst. So either the
/// handler sees null (and skips the translator), or the waiter sees the handler's count and the
/// translator outlives the handler's use. A translator's drop calls [`forget_owner`] before it
/// frees anything. Chosen over owners that are never freed (tests and snipbench create and drop
/// thousands) and over epochs (one counter per entry is the smallest reclamation scheme with a
/// bounded wait: a handler holds it for one fault's work).
static REG: [AtomicPtr<SharedJit>; OWNERS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; OWNERS];
/// Fault handlers using each entry's translator right now (hazard counts, see [`REG`]).
static ACTIVE: [AtomicU32; OWNERS] = [const { AtomicU32::new(0) }; OWNERS];
/// Translators that found the registry full: their writes to code are not tracked
/// (`VMMATE_X86_STATS`).
pub static REGISTRY_FULL: AtomicU64 = AtomicU64::new(0);

/// A registry entry for a new translator; None when all [`OWNERS`] are taken (its pages are
/// then not write-tracked, as with `VMMATE_X86_SMC=0`).
pub(crate) fn register() -> Option<Owner> {
    let mut cur = CLAIMED.load(Ordering::Acquire);
    loop {
        if cur == u64::MAX {
            // its code is translated without write tracking (K5.9: writers keep their code check)
            super::codeword::untracked();
            if REGISTRY_FULL.fetch_add(1, Ordering::Relaxed) == 0 {
                eprintln!(
                    "vmmate-x86: smc: {OWNERS} translators alive: writes to the new one's code are not tracked"
                );
            }
            return None;
        }
        let r = (!cur).trailing_zeros();
        match CLAIMED.compare_exchange_weak(cur, cur | 1 << r, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return Some(Owner(r as u8)),
            Err(v) => cur = v,
        }
    }
}

/// `jit` is `o`'s translator from now on (its address is final: inside its `Arc`).
pub(crate) fn publish(o: Owner, jit: *const SharedJit) {
    REG[o.idx()].store(jit as *mut SharedJit, Ordering::SeqCst);
}

/// Per-owner work left by other translators ([`post`]): drop the code of a page, or the code
/// an alias (object, offset) of the owner's index maps. At most [`PEND_N`] entries; past that
/// the owner drops everything ([`PEND_ALL`]). Written and read under [`WRITER`].
const PEND_N: usize = 8;
static PEND: AtomicU64 = AtomicU64::new(0);
static PEND_ALL: AtomicU64 = AtomicU64::new(0);
static PEND_COUNT: [AtomicU32; OWNERS] = [const { AtomicU32::new(0) }; OWNERS];
/// Entry: (page, 0) or (object id, offset | ALIAS_TAG).
static PEND_A: [[AtomicU64; PEND_N]; OWNERS] =
    [const { [const { AtomicU64::new(0) }; PEND_N] }; OWNERS];
static PEND_B: [[AtomicU64; PEND_N]; OWNERS] =
    [const { [const { AtomicU64::new(0) }; PEND_N] }; OWNERS];
const ALIAS_TAG: u64 = 1 << 63;
/// Cross-owner invalidations posted (`VMMATE_X86_STATS`).
pub static CROSS_POSTS: AtomicU64 = AtomicU64::new(0);

/// Work for another translator's run loop ([`take_cross`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cross {
    /// Drop the translations of this host page.
    Page(u64),
    /// Drop the code pages this (memory object, offset) maps in the owner's alias index.
    Alias(u64, u64),
    /// Too much posted: drop every translation.
    All,
}

/// Tell the owners in `m` to drop `c` ([`WRITER`] held).
fn post(m: u64, c: Cross) {
    if m != 0 {
        // K5.9: another translator keeps code in a page no longer tracked until its run loop
        // drains this (writers keep their code check from now on: rare, WoW64 only)
        super::codeword::untracked();
    }
    let mut m = m;
    while m != 0 {
        let r = m.trailing_zeros() as usize;
        m &= m - 1;
        CROSS_POSTS.fetch_add(1, Ordering::Relaxed);
        let n = PEND_COUNT[r].load(Ordering::Relaxed) as usize;
        let (a, b) = match c {
            Cross::Page(p) => (p, 0),
            Cross::Alias(o, f) => (o, f | ALIAS_TAG),
            Cross::All => (0, 0),
        };
        if a == 0 || n >= PEND_N {
            PEND_ALL.fetch_or(1 << r, Ordering::Relaxed);
        } else if !(0..n).any(|k| {
            PEND_A[r][k].load(Ordering::Relaxed) == a && PEND_B[r][k].load(Ordering::Relaxed) == b
        }) {
            PEND_A[r][n].store(a, Ordering::Relaxed);
            PEND_B[r][n].store(b, Ordering::Relaxed);
            PEND_COUNT[r].store(n as u32 + 1, Ordering::Relaxed);
        }
        PEND.fetch_or(1 << r, Ordering::Release);
    }
}

/// Has another translator left work for `o` ([`post`])? One load: the run loop asks it on every
/// pass.
pub(crate) fn cross_pending(o: Owner) -> bool {
    PEND.load(Ordering::Acquire) & o.bit() != 0
}

/// Take the work left for `o` (its translator's lock held).
pub(crate) fn take_cross(o: Owner) -> Vec<Cross> {
    let _w = writer();
    let r = o.idx();
    let mut v = Vec::new();
    if PEND.fetch_and(!o.bit(), Ordering::AcqRel) & o.bit() == 0 {
        return v;
    }
    if PEND_ALL.fetch_and(!o.bit(), Ordering::Relaxed) & o.bit() != 0 {
        v.push(Cross::All);
    } else {
        for k in 0..PEND_COUNT[r].load(Ordering::Relaxed) as usize {
            let (a, b) = (
                PEND_A[r][k].load(Ordering::Relaxed),
                PEND_B[r][k].load(Ordering::Relaxed),
            );
            v.push(if b & ALIAS_TAG != 0 {
                Cross::Alias(a, b & !ALIAS_TAG)
            } else {
                Cross::Page(a)
            });
        }
    }
    PEND_COUNT[r].store(0, Ordering::Relaxed);
    v
}

/// A write fault by a thread that is not ours takes [`on_foreign_fault`] (`VMMATE_X86_SMC_FOREIGN=1`,
/// read by [`enable`]; off by default: such a thread resolves in its handler like ours).
static FOREIGN: AtomicBool = AtomicBool::new(false);

/// Drops left by write faults of threads that are not ours ([`on_foreign_fault`]): up to
/// [`FQ_N`] pages, each with its owners and its alias identity (object; offset with
/// [`ALIAS_TAG`] when the page is an alias page, whose own code is not the point). Written and
/// copied under [`WRITER`] only; fixed size, no allocation (the writer is a signal handler).
const FQ_N: usize = 32;
static FQ_PAGE: [AtomicU64; FQ_N] = [const { AtomicU64::new(0) }; FQ_N];
static FQ_MASK: [AtomicU64; FQ_N] = [const { AtomicU64::new(0) }; FQ_N];
static FQ_AOBJ: [AtomicU64; FQ_N] = [const { AtomicU64::new(0) }; FQ_N];
static FQ_AOFF: [AtomicU64; FQ_N] = [const { AtomicU64::new(0) }; FQ_N];
static FQ_LEN: AtomicU32 = AtomicU32::new(0);
/// A post found the queue full: the next drain drops every translation of every translator.
static FQ_ALL: AtomicBool = AtomicBool::new(false);
/// Posts in the queue now ([`WRITER`] held).
static FQ_POSTS: AtomicU64 = AtomicU64::new(0);
/// Posts not yet dropped: raised by a post before the faulting thread's write lands, lowered by
/// [`drain_foreign`] only after its drop, so a thread that reads 0 finds no stale code of a
/// write it could have seen, and one that reads more waits for the drain in progress.
static FOREIGN_OPEN: AtomicU64 = AtomicU64::new(0);
/// Drains, one at a time ([`drain_foreign`]; never taken in a signal handler).
static DRAIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Write faults of threads that are not ours / drains / posts that found the queue full
/// (`VMMATE_X86_STATS`).
pub static FOREIGN_FAULTS: AtomicU64 = AtomicU64::new(0);
pub static FOREIGN_DRAINS: AtomicU64 = AtomicU64::new(0);
pub static FOREIGN_FULL: AtomicU64 = AtomicU64::new(0);
/// Instructions a thread of ours ran in the interpreter because such writes kept kicking it out
/// of their fresh translation (module docs).
pub static FOREIGN_STEPS: AtomicU64 = AtomicU64::new(0);

/// Whether write faults of threads that are not ours take the queue (`VMMATE_X86_STATS`).
pub fn foreign_on() -> bool {
    FOREIGN.load(Ordering::Relaxed)
}

/// Queue the drop of `page`'s translations in the owners `m` ([`WRITER`] held; signal context).
fn post_foreign(page: u64, m: u64, aobj: u64, aoff: u64) {
    // before the kick and the write (kick_all_running's first fence orders it before both)
    FOREIGN_OPEN.fetch_add(1, Ordering::SeqCst);
    FQ_POSTS.fetch_add(1, Ordering::Relaxed);
    let n = FQ_LEN.load(Ordering::Relaxed) as usize;
    for k in 0..n {
        if FQ_PAGE[k].load(Ordering::Relaxed) == page
            && FQ_AOBJ[k].load(Ordering::Relaxed) == aobj
            && FQ_AOFF[k].load(Ordering::Relaxed) == aoff
        {
            FQ_MASK[k].fetch_or(m, Ordering::Relaxed);
            return;
        }
    }
    if n == FQ_N {
        FQ_ALL.store(true, Ordering::Relaxed);
        FOREIGN_FULL.fetch_add(1, Ordering::Relaxed);
        return;
    }
    FQ_PAGE[n].store(page, Ordering::Relaxed);
    FQ_MASK[n].store(m, Ordering::Relaxed);
    FQ_AOBJ[n].store(aobj, Ordering::Relaxed);
    FQ_AOFF[n].store(aoff, Ordering::Relaxed);
    FQ_LEN.store(n as u32 + 1, Ordering::Relaxed);
}

/// Has a thread that is not ours left drops ([`on_foreign_fault`])? One load: the run loop asks
/// before every lookup.
pub fn foreign_pending() -> bool {
    FOREIGN_OPEN.load(Ordering::Acquire) != 0
}

/// Drop what [`post_foreign`] queued: each page's translations in each of its owners, as a
/// resolve drops them. From a thread of ours that holds no translator's lock (the run loop).
pub(crate) fn drain_foreign() {
    let _d = super::DeferSignals::new();
    // a second drainer waits here until the drop in progress is done (FOREIGN_OPEN stays up)
    let _g = DRAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut q = [(0u64, 0u64, 0u64, 0u64); FQ_N];
    let (n, all, posts) = {
        let _w = writer();
        let n = FQ_LEN.swap(0, Ordering::Relaxed) as usize;
        for (k, e) in q.iter_mut().enumerate().take(n) {
            *e = (
                FQ_PAGE[k].load(Ordering::Relaxed),
                FQ_MASK[k].load(Ordering::Relaxed),
                FQ_AOBJ[k].load(Ordering::Relaxed),
                FQ_AOFF[k].load(Ordering::Relaxed),
            );
        }
        (
            n,
            FQ_ALL.swap(false, Ordering::Relaxed),
            FQ_POSTS.swap(0, Ordering::Relaxed),
        )
    };
    if posts == 0 {
        return;
    }
    let ps = page_size();
    let mut jits = [std::ptr::null_mut::<Jit>(); OWNERS];
    if all {
        let m = CLAIMED.load(Ordering::Acquire);
        // SAFETY: this thread holds no translator's lock (its run loop, between blocks).
        unsafe {
            lock_owners(m, &mut jits, 0, &mut |jits| {
                each(jits, m, |j| {
                    j.invalidate(0, u64::MAX);
                });
                true
            })
        };
    } else {
        for &(page, m, aobj, aoff) in &q[..n] {
            // SAFETY: as above.
            unsafe {
                lock_owners(m, &mut jits, 0, &mut |jits| {
                    drop_written(jits, m, page, ps, aobj, aoff);
                    true
                })
            };
        }
    }
    FOREIGN_DRAINS.fetch_add(1, Ordering::Relaxed);
    FOREIGN_OPEN.fetch_sub(posts, Ordering::Release);
}

/// `VMMATE_X86_SMC_FOREIGN`'s value: on unless exactly `0` (on by default since the all-on
/// build, docs/release/all-on-switches.md).
fn foreign_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Turn write tracking on (a fault handler that calls [`on_fault`] is installed).
/// `VMMATE_X86_SMC=0` keeps it off.
pub fn enable() {
    if std::env::var("VMMATE_X86_SMC").as_deref() != Ok("0") {
        FOREIGN.store(
            foreign_switch(std::env::var("VMMATE_X86_SMC_FOREIGN").ok().as_deref()),
            Ordering::Relaxed,
        );
        resolve_wine_prot();
        WHY_ON.store(
            std::env::var("VMMATE_X86_UNTRACKED").as_deref() == Ok("1"),
            Ordering::Relaxed,
        );
        STRICT.store(
            std::env::var("VMMATE_X86_SMC_STRICT").as_deref() != Ok("0"),
            Ordering::Relaxed,
        );
        NOWAIT.store(
            std::env::var("VMMATE_X86_SMC_NOWAIT").as_deref() != Ok("0"),
            Ordering::Relaxed,
        );
        ENABLED.store(true, Ordering::SeqCst);
    }
}

/// `int vmm_vm_host_prot(uintptr_t host_page)` from the engine's ntdll.so (engine patch 0057,
/// the Rust VM manager): the PROT_* bits Wine wants on a host page right now (no write while a
/// write watch is armed, no access for a guard page), -1 when it cannot say. Lock-free and
/// async-signal-safe. Null on engines without it.
static WINE_PROT: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Find `vmm_vm_host_prot` once (process init, not a signal handler).
fn resolve_wine_prot() {
    WINE_PROT.store(ntdll_sym(c"vmm_vm_host_prot"), Ordering::Release);
}

/// A symbol of the engine's ntdll.so (process init, not a signal handler): in the global
/// namespace, else in the loaded image whose path ends in `/ntdll.so`. Null if absent.
pub fn ntdll_sym(name: &std::ffi::CStr) -> *mut libc::c_void {
    // SAFETY: dyld queries and dlopen(RTLD_NOLOAD) of an image that is already loaded.
    unsafe {
        #[cfg_attr(
            not(target_os = "macos"),
            allow(unused_mut, reason = "only macOS looks further (dyld's images)")
        )]
        let mut f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        #[cfg(target_os = "macos")]
        if f.is_null() {
            unsafe extern "C" {
                fn _dyld_image_count() -> u32;
                fn _dyld_get_image_name(i: u32) -> *const libc::c_char;
            }
            for i in 0.._dyld_image_count() {
                let p = _dyld_get_image_name(i);
                if p.is_null()
                    || !std::ffi::CStr::from_ptr(p)
                        .to_bytes()
                        .ends_with(b"/ntdll.so")
                {
                    continue;
                }
                let h = libc::dlopen(p, libc::RTLD_NOLOAD | libc::RTLD_LAZY);
                if !h.is_null() {
                    f = libc::dlsym(h, name.as_ptr());
                }
                break;
            }
        }
        f
    }
}

/// What the table and the host say about the page of `addr` (`Config::check_every_block`):
/// its slot's kind (untracked, protected, read-only, given-up, alias), the protection
/// saved for its next write fault, whether it ever took one and its count of faults in a row,
/// the host protection now and the one Wine wants (-1: cannot say). A block found stale in a
/// page that is protected on the host was changed through another view or by the kernel; one
/// in a protected page that is writable on the host lost its write protection without a fault;
/// one in an untracked page was translated without being tracked. Not async-signal-safe.
pub fn audit(addr: u64) -> String {
    let page = addr & !(page_size() - 1);
    let host = host_prot(page).unwrap_or(-1);
    let f = WINE_PROT.load(Ordering::Acquire);
    let wine = if f.is_null() {
        -1
    } else {
        // SAFETY: the engine's export with this signature; it only reads the page's state.
        let f: unsafe extern "C" fn(usize) -> libc::c_int = unsafe { std::mem::transmute(f) };
        // SAFETY: as above.
        unsafe { f(page as usize) }
    };
    let Some(i) = find(page) else {
        return format!("page {page:#x} untracked host {host} wine {wine}");
    };
    let st = STATE[i].load(Ordering::Acquire);
    let kind = match st & 0xff {
        PROTECTED => "protected",
        READ_ONLY => "read-only",
        GIVEN_UP => "given-up",
        ALIAS => "alias",
        _ => "other",
    };
    format!(
        "page {page:#x} {kind} saved {} written {} faults {} host {host} wine {wine}",
        (st >> 8) & 0xff,
        (st & WRITTEN != 0) as u8,
        (st >> COUNT) & COUNT_MASK
    )
}

/// Whether the engine's `vmm_vm_host_prot` was found (`VMMATE_X86_STATS`).
pub fn wine_prot_available() -> bool {
    !WINE_PROT.load(Ordering::Acquire).is_null()
}

/// The protection to give `page` back: what Wine wants on it now, else what it had when we
/// write-protected it (`saved`, from the page state).
fn restore_prot(page: u64, saved: i32) -> i32 {
    let f = WINE_PROT.load(Ordering::Acquire);
    if !f.is_null() {
        // SAFETY: the engine's export with this signature; async-signal-safe.
        let f: unsafe extern "C" fn(usize) -> libc::c_int = unsafe { std::mem::transmute(f) };
        // SAFETY: the engine's export takes a page address and only reads its protection state
        let p = unsafe { f(page as usize) };
        if p >= 0 {
            return p;
        }
    }
    saved
}

pub fn page_size() -> u64 {
    static PS: AtomicU64 = AtomicU64::new(0);
    let p = PS.load(Ordering::Relaxed);
    if p != 0 {
        return p;
    }
    // SAFETY: plain libc query.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    PS.store(p, Ordering::Relaxed);
    p
}

/// The end of a walk over host pages: at most the start of the address space's last page (never
/// mapped), so `page += ps` cannot wrap.
fn walk_end(end: u64) -> u64 {
    end.min(!(page_size() - 1))
}

/// Home slot of `page`: Fibonacci hashing of the page number. The table probes linearly, so
/// the home slots of neighbouring pages must not be neighbours: with `(page >> 12) ^ (page >>
/// 26)` an image's text (thousands of consecutive pages) filled one long run of slots, and every
/// lookup of an untracked page that landed in it walked to the run's end. Firefox's main process
/// had 11,500 keys (70 % full) and spent 5-6 % of a core at idle in [`forget`]'s lookups, for
/// the instruction-cache flushes of its JavaScript JIT (app-perf2 lane).
fn home(page: u64) -> usize {
    ((page >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - SLOT_BITS)) as usize
}

/// Slot of `page` (lock-free read): at most [`REACH`] loads.
fn find(page: u64) -> Option<usize> {
    let h = home(page);
    for k in 0..REACH.load(Ordering::Acquire).min(MAX_PROBE) {
        let i = (h + k) % SLOTS;
        match KEYS[i].load(Ordering::Acquire) {
            0 => return None,
            x if x == page => return Some(i),
            _ => {}
        }
    }
    None
}

/// Pages of `[lo, end)` scanned by [`holds_code`] before it answers true without looking further.
const HOLDS_SCAN_MAX: u64 = 1024;

/// Whether `[lo, end)` may hold tracked translated code (K5.9, `codeword`): some host page in it
/// has a slot that is code (write-protected or read-only by us), an alias of code, or given up.
/// Lock-free and async-signal-safe (Wine's protection hook calls it from a system APC). A page
/// translated without a slot left the process's code word dirty already ([`super::codeword`]).
/// Ranges of more than [`HOLDS_SCAN_MAX`] pages answer true.
pub fn holds_code(lo: u64, end: u64) -> bool {
    if !USED.load(Ordering::Acquire) || end <= lo {
        return false;
    }
    let end = walk_end(end);
    let ps = page_size();
    let first = lo & !(ps - 1);
    if (end - first).div_ceil(ps) > HOLDS_SCAN_MAX {
        return true;
    }
    let mut page = first;
    while page < end {
        if let Some(i) = find(page)
            && matches!(
                STATE[i].load(Ordering::Acquire) & 0xff,
                PROTECTED | READ_ONLY | GIVEN_UP | ALIAS
            )
        {
            return true;
        }
        page += ps;
    }
    false
}

/// Can a commit or reset of `[lo, lo+len)` leave translations stale (emu-11)? A commit makes
/// Wine apply the range's protection to its host pages again, also to pages that were committed
/// already: a page this module write-protected gets its write access back without a fault, and
/// its slot still says PROTECTED, so later writes there change code that keeps running. A reset
/// (MEM_RESET, `madvise`) lets the kernel drop the contents without a fault. Only pages tracked
/// here hold translations, unless tracking is off or some translation went untracked (a full
/// table, a page without a region: [`super::codeword::is_untracked`]); then any range may.
/// Lock-free (called before the translation lock is taken, for every commit of the process).
pub fn commit_may_matter(lo: u64, len: u64) -> bool {
    !ENABLED.load(Ordering::Acquire)
        || super::codeword::is_untracked()
        || holds_code(lo, lo.saturating_add(len))
}

/// Ranges of more pages than this are checked by one pass over the table instead of a lookup
/// per page ([`host_change_matters`]).
const HOST_SCAN_PAGES: u64 = 4096;

/// Wine applied a protection to the host pages of `[lo, end)` that grants write access to some
/// of them (`contents` false), or their contents may have changed (`contents`: a reset, a
/// decommit, an unmap): does the range hold a page whose translations this leaves stale (emu-12,
/// the engine's host hook, `__wine_set_emulator_host_hook`)? A page we write-protected
/// ([`PROTECTED`], [`ALIAS`]) or translated while it was not writable ([`READ_ONLY`]) loses
/// the fault its next write relied on; a page given up ([`GIVEN_UP`]: written without faults
/// anyway) matters only when its contents go. Pages without a slot hold no tracked code (code
/// translated without one made the K5.9 word dirty already, and its writes are never seen).
/// Exact, unlike [`holds_code`]: large ranges (heap commits, frees of big views) are checked by
/// one pass over the table. Lock-free and async-signal-safe (the hook runs with Wine's virtual
/// mutex held, possibly inside a signal handler).
pub fn host_change_matters(lo: u64, end: u64, contents: bool) -> bool {
    if !USED.load(Ordering::Acquire) || end <= lo {
        return false;
    }
    let hit = |st: u32| match st & 0xff {
        PROTECTED | READ_ONLY | ALIAS => true,
        GIVEN_UP => contents,
        _ => false,
    };
    let ps = page_size();
    let first = lo & !(ps - 1);
    if (end - first).div_ceil(ps) > HOST_SCAN_PAGES {
        return (0..SLOTS).any(|i| {
            let k = KEYS[i].load(Ordering::Acquire);
            k != 0 && k != TOMB && k >= first && k < end && hit(STATE[i].load(Ordering::Acquire))
        });
    }
    let mut page = first;
    while page < end {
        if let Some(i) = find(page)
            && hit(STATE[i].load(Ordering::Acquire))
        {
            return true;
        }
        page += ps;
    }
    false
}

/// Slots whose code pages Wine gave write access back without a fault, and the emulator
/// write-protected again at once ([`host_writable`]; `VMMATE_X86_STATS`).
pub static REPROTECTS: AtomicU64 = AtomicU64::new(0);
/// [`host_writable`] calls that found [`WRITER`] busy and left the range to a deferred
/// invalidation.
pub static REPROTECT_BUSY: AtomicU64 = AtomicU64::new(0);
/// Bumped twice by every [`protect_range`] (under [`WRITER`]): odd while it may add pages.
static PROTECT_GEN: AtomicU64 = AtomicU64::new(0);

/// Wine just applied a protection to the host pages of `[lo, end)` that grants write access to
/// some of them (the engine's host hook, emu-12): commits of committed pages (V8's pooled code
/// pages, emu-11), protection changes, write-watch and guard-page resolution, from any thread
/// or process. A page we keep write-protected for self-modifying-code tracking ([`PROTECTED`])
/// or translated while it was not writable ([`READ_ONLY`]) whose host protection now allows
/// writes is write-protected again right here, with the protection Wine gave it as the one to
/// restore at its next write fault; the page becomes [`PROTECTED`], and the next write to it,
/// from whichever thread, faults and drops its translations as usual. With the engine's filter
/// ([`host_filter_begin`], emu-12b) a tracked page never gets here writable unless the filter
/// could not run (a busy table, a translation that added the page while Wine worked): it was
/// writable for a moment, a write may have landed unseen, so its translations go too. Returns
/// whether the range must be invalidated the deferred way ([`super::deferred::push`]): a page
/// was re-protected, [`WRITER`] was busy (the hook may interrupt its holder: it never waits),
/// an alias page ([`ALIAS`]: other views' code, left to the invalidation's alias checks) or a
/// page whose protection could not be read lies in it.
///
/// Async-signal-safe in practice: a try-lock (one atomic exchange, never a wait), Mach region
/// queries and `mprotect`; no allocation. Called with Wine's virtual mutex held.
pub fn host_writable(lo: u64, end: u64) -> bool {
    if !USED.load(Ordering::Acquire) || end <= lo {
        return false;
    }
    // Lock-free first look (most of Wine's protection changes touch no code: heaps, stacks): no
    // tracked page in the range, and no translation was adding pages meanwhile (one that reads
    // the page's protection after Wine changed it protects it right; one in flight while we
    // looked makes PROTECT_GEN odd or moves it, and we look again under the lock).
    let g = PROTECT_GEN.load(Ordering::SeqCst);
    let quiet = g & 1 == 0;
    let matters = host_change_matters(lo, end, false);
    let settled = quiet && PROTECT_GEN.load(Ordering::SeqCst) == g;
    if !matters && settled {
        return false;
    }
    let Some(_w) = hook_writer(NOWAIT.load(Ordering::Relaxed)) else {
        REPROTECT_BUSY.fetch_add(1, Ordering::Relaxed);
        // (a translation in flight: the deferred invalidation covers whatever it tracks)
        return matters || !settled;
    };
    let ps = page_size();
    let first = lo & !(ps - 1);
    let mut fallback = false;
    let mut one = |i: usize, page: u64| {
        let st = STATE[i].load(Ordering::Acquire);
        match st & 0xff {
            PROTECTED | READ_ONLY => {}
            ALIAS => {
                fallback = true;
                return;
            }
            _ => return,
        }
        let Some(p) = host_prot(page) else {
            fallback = true;
            return;
        };
        if p & libc::PROT_WRITE == 0 {
            // (not writable: a write still faults, and resolves to what Wine wants then)
            return;
        }
        // state before the protection, as protect_page: a racing write faults after the
        // mprotect and finds the page tracked
        STATE[i].store(
            st & !0xffff | (p as u32 & 0xff) << 8 | PROTECTED,
            Ordering::Release,
        );
        // SAFETY: our own process's page; read-only keeps its contents.
        unsafe {
            libc::mprotect(
                page as *mut libc::c_void,
                ps as usize,
                p & !libc::PROT_WRITE,
            )
        };
        REPROTECTS.fetch_add(1, Ordering::Relaxed);
        // (emu-12b) the page was writable for a moment without the filter
        // ([`host_filter_begin`]): a write from another thread may have landed in it, and
        // its translations go too
        fallback = true;
    };
    if (end - first).div_ceil(ps) > HOST_SCAN_PAGES {
        for (i, key) in KEYS.iter().enumerate() {
            let k = key.load(Ordering::Acquire);
            if k != 0 && k != TOMB && k >= first && k < end {
                one(i, k);
            }
        }
    } else {
        let mut page = first;
        while page < end {
            if let Some(i) = find(page) {
                one(i, page);
            }
            page += ps;
        }
    }
    fallback
}

/// Code pages whose write access Wine's protection change would have restored, kept
/// write-protected instead by the filter ([`host_filter_page`]; `VMMATE_X86_STATS`).
pub static FILTERED: AtomicU64 = AtomicU64::new(0);
/// [`host_filter_begin`] calls that found [`WRITER`] busy (the closing [`host_writable`] then
/// re-protects and invalidates).
pub static FILTER_BUSY: AtomicU64 = AtomicU64::new(0);

/// [`host_prepare`] calls (V1), those that found [`WRITER`] held and waited, and their wait.
pub static PREP_CALLS: AtomicU64 = AtomicU64::new(0);
pub static PREP_WAITS: AtomicU64 = AtomicU64::new(0);
pub static PREP_WAIT_NS: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_X86_SMC_NOWAIT` (on unless exactly `0`): the host hook never waits under
/// Wine's virtual mutex; off, its 50 ms wait comes back and [`host_prepare`] does nothing.
static NOWAIT: AtomicBool = AtomicBool::new(true);

/// NtProtectVirtualMemory or a commit of `[lo, end)` is about to take Wine's virtual
/// mutex (engine patch arm64ec/0091, `VMM_HOST_PREPARE`, no lock held; possibly a system APC in a
/// signal handler). A range holding pages we track waits here, holding nothing, until [`WRITER`] is
/// free (spinning, then yielding, at most [`HOOK_WAIT_NS`]), so the filter under the mutex
/// ([`host_filter_begin`], which only tries) almost always finds it free. Nothing is taken, so no
/// lock-order edge is added: a thread that holds the mutex may wait for [`WRITER`] in its fault
/// handler (NtGetWriteWatch writes the caller's array under the mutex), and a holder that comes
/// back meanwhile costs one fallback (the filter's deferred re-protect), which is correct.
/// Async-signal-safe.
pub fn host_prepare(lo: u64, end: u64) {
    if !USED.load(Ordering::Acquire) || end <= lo || !NOWAIT.load(Ordering::Relaxed) {
        return;
    }
    let me = this_thread();
    if WRITER_TID.load(Ordering::Acquire) == me {
        return;
    }
    let g = PROTECT_GEN.load(Ordering::SeqCst);
    let quiet = g & 1 == 0;
    if !host_change_matters(lo, end, false) && quiet && PROTECT_GEN.load(Ordering::SeqCst) == g {
        return;
    }
    PREP_CALLS.fetch_add(1, Ordering::Relaxed);
    if WRITER_TID.load(Ordering::Acquire) == 0 && WRITER.try_lock().is_ok() {
        return;
    }
    PREP_WAITS.fetch_add(1, Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    let mut n = 0u32;
    // (on WRITER_TID alone: a try_lock would take WRITER for an instant and make a filter under
    // the mutex fall back)
    while WRITER_TID.load(Ordering::Acquire) != 0 {
        n += 1;
        if n < HOOK_SPINS_LOCKED {
            std::hint::spin_loop();
            continue;
        }
        if t0.elapsed().as_nanos() > HOOK_WAIT_NS {
            break;
        }
        // SAFETY: no preconditions; async-signal-safe
        unsafe { libc::sched_yield() };
    }
    PREP_WAIT_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// [`WRITER`]'s guard while Wine applies a protection we filter, from [`host_filter_begin`] to
/// [`host_filter_end`] (both on the thread that runs Wine's `mprotect_range`, with Wine's
/// virtual mutex held). Only the holder of [`WRITER`] touches it.
struct HeldWriter(std::cell::UnsafeCell<Option<Writer>>);
// SAFETY: accessed only by the thread holding WRITER (see above).
unsafe impl Sync for HeldWriter {}
static HELD: HeldWriter = HeldWriter(std::cell::UnsafeCell::new(None));

/// What [`host_filter_begin`] decided: no filter, filter each page, or the table is held with
/// no tracked page in the range (no per-page calls; the closing call releases it).
pub const FILTER_OFF: u32 = 0;
pub const FILTER_PAGES: u32 = 1;
pub const FILTER_HELD: u32 = 2;

/// Wine is about to apply protections to the host pages of `[lo, end)` (emu-12b, the engine's
/// host hook `VMM_HOST_BEGIN` in `mprotect_range`, Wine's virtual mutex held, possibly in a
/// signal handler). A range holding pages we track takes [`WRITER`] ([`hook_writer`]: a
/// bounded wait, never for itself) and keeps it until [`host_filter_end`], so no page joins or leaves the table meanwhile and a
/// write fault's resolution (which restores protections under it) cannot interleave with Wine's
/// `mprotect`; each page then goes through [`host_filter_page`], which keeps write access off
/// the pages we track: they never become writable on the host, so no write from any thread can
/// change their code unseen (emu-12's [`host_writable`] re-protected them only after Wine's
/// `mprotect`, a window in which another thread's write took no fault). A range with nothing
/// tracked (the usual case: heaps, stacks) returns [`FILTER_OFF`] from a lock-free look, as
/// does a busy table; the closing [`host_writable`] then re-protects any tracked page that got
/// write access (one a translation added meanwhile) and has its translations invalidated.
pub fn host_filter_begin(lo: u64, end: u64) -> u32 {
    if !USED.load(Ordering::Acquire) || end <= lo {
        return FILTER_OFF;
    }
    let g = PROTECT_GEN.load(Ordering::SeqCst);
    let quiet = g & 1 == 0;
    let matters = host_change_matters(lo, end, false);
    if !matters && quiet && PROTECT_GEN.load(Ordering::SeqCst) == g {
        return FILTER_OFF;
    }
    let Some(w) = hook_writer(NOWAIT.load(Ordering::Relaxed)) else {
        FILTER_BUSY.fetch_add(1, Ordering::Relaxed);
        return FILTER_OFF;
    };
    let r = if host_change_matters(lo, end, false) {
        FILTER_PAGES
    } else {
        FILTER_HELD
    };
    // SAFETY: we hold WRITER: nobody else touches HELD.
    unsafe { *HELD.0.get() = Some(w) };
    r
}

/// The host protection `prot` (PROT_* bits) Wine is about to apply to `page`, between
/// [`host_filter_begin`] (which returned [`FILTER_PAGES`]) and [`host_filter_end`]: a page we
/// keep write-protected ([`PROTECTED`]), translated while it was not writable ([`READ_ONLY`]) or
/// an alias of such code ([`ALIAS`]) gets `prot` without write access, and `prot` becomes the
/// protection to restore at its next write fault (a [`READ_ONLY`] page becomes [`PROTECTED`]);
/// its translations stay valid. Other pages keep `prot`.
pub fn host_filter_page(page: u64, prot: i32) -> i32 {
    if prot & libc::PROT_WRITE == 0 {
        return prot;
    }
    let Some(i) = find(page) else {
        return prot;
    };
    let st = STATE[i].load(Ordering::Acquire);
    let kind = match st & 0xff {
        PROTECTED | READ_ONLY => PROTECTED,
        // an alias slot of a view that is gone (another mapping at its address now): stale, so
        // not ours to keep read-only (compat-triage1: .NET's freed RW views); the slot goes
        // (WRITER is held from host_filter_begin)
        ALIAS if !alias_same_memory(i, page) => {
            note(page, Why::FilterAlias, st);
            remove_slot(i);
            return prot;
        }
        ALIAS => ALIAS,
        _ => return prot,
    };
    STATE[i].store(
        st & !0xffff | (prot as u32 & 0xff) << 8 | kind,
        Ordering::Release,
    );
    FILTERED.fetch_add(1, Ordering::Relaxed);
    prot & !libc::PROT_WRITE
}

/// Wine applied the protections [`host_filter_begin`] filtered: [`WRITER`] goes.
pub fn host_filter_end() {
    // SAFETY: called by the thread whose host_filter_begin stored the guard (it holds WRITER).
    drop(unsafe { (*HELD.0.get()).take() });
}

/// Insert `page` (caller holds [`WRITER`] until it has stored the key) within its probe window;
/// None when the window is full. A new slot raises [`REACH`] to cover it before the caller
/// stores the key.
fn insert(page: u64) -> Option<usize> {
    let h = home(page);
    let mut free = None;
    // (no key lies [`REACH`] or more slots from its home, and REACH cannot change while the
    // writer lock is held: past it the scan only looks for a free slot)
    let reach = REACH.load(Ordering::Acquire);
    for k in 0..MAX_PROBE {
        let i = (h + k) % SLOTS;
        match KEYS[i].load(Ordering::Acquire) {
            0 => {
                free.get_or_insert((i, k));
                break;
            }
            TOMB => {
                free.get_or_insert((i, k));
            }
            x if x == page => return Some(i),
            _ => {}
        }
        if free.is_some() && k + 1 >= reach {
            break;
        }
    }
    let (i, k) = free?;
    REACH.fetch_max(k + 1, Ordering::AcqRel);
    Some(i)
}

/// [`insert`], or when `page`'s probe window is full, after dropping the alias slots there whose
/// view went away (no write can reach the code through them any more). [`WRITER`] held.
fn insert_or_prune(page: u64) -> Option<usize> {
    insert(page).or_else(|| {
        let h = home(page);
        for k in 0..MAX_PROBE {
            let i = (h + k) % SLOTS;
            let key = KEYS[i].load(Ordering::Acquire);
            if key != 0
                && key != TOMB
                && STATE[i].load(Ordering::Acquire) & 0xff == ALIAS
                && !alias_same_memory(i, key)
            {
                note(key, Why::AliasPruned, ALIAS);
                remove_slot(i);
            }
        }
        insert(page)
    })
}

/// Host protection of the page at `page` (PROT_* bits), None if unmapped.
#[cfg(not(target_os = "macos"))]
pub(super) fn host_prot(page: u64) -> Option<i32> {
    super::host::maps::entry_at(page)
        .filter(|e| e.start <= page)
        .map(|e| e.prot)
}

/// Host protection of the page at `page` (PROT_* bits), None if unmapped.
#[cfg(target_os = "macos")]
pub(super) fn host_prot(page: u64) -> Option<i32> {
    host_region(page).and_then(|(start, _, prot, _)| (start <= page).then_some(prot))
}

/// The host map entry at or above `addr` (`mach_vm_region`): its start, end, current and maximum
/// protection.
#[cfg(target_os = "macos")]
pub(crate) fn host_region(addr: u64) -> Option<(u64, u64, i32, i32)> {
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct BasicInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: u32,
        shared: u32,
        reserved: u32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
    }
    unsafe extern "C" {
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut BasicInfo64,
            count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
        static mach_task_self_: u32;
    }
    const VM_REGION_BASIC_INFO_64: i32 = 9;
    let mut addr = addr;
    let mut size = 0u64;
    let mut info = BasicInfo64::default();
    let mut count = (std::mem::size_of::<BasicInfo64>() / 4) as u32;
    let mut obj = 0u32;
    // SAFETY: querying our own task; out-parameters are local.
    let kr = unsafe {
        mach_vm_region(
            mach_task_self_,
            &mut addr,
            &mut size,
            VM_REGION_BASIC_INFO_64,
            &mut info,
            &mut count,
            &mut obj,
        )
    };
    (kr == 0).then(|| {
        (
            addr,
            addr.saturating_add(size),
            info.protection,
            info.max_protection,
        )
    })
}

/// A VM map entry of this task (`mach_vm_region_recurse`, top level).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub start: u64,
    pub end: u64,
    /// Current protection (PROT_* bits).
    pub prot: i32,
    /// The memory object (`object_id_full`): views of one section share it. 0 for a submap and for
    /// an entry the short query already calls not shared ([`region_at`]); an entry only the full
    /// query calls not shared keeps its id (identity is compared only for shared entries).
    pub obj: u64,
    /// The entry maps memory other views may write ([`region_at`]'s share-mode rule): code
    /// translated from it is tracked by memory object ([`AliasIndex`]).
    pub shared: bool,
    /// The object offset of `start`.
    pub off: u64,
}

impl Region {
    /// The object offset of `addr` (inside the entry).
    fn off_of(&self, addr: u64) -> u64 {
        self.off + (addr - self.start)
    }

    /// The address of object offset `off` in this entry, if it maps it.
    fn addr_of(&self, off: u64) -> Option<u64> {
        (off >= self.off && off - self.off < self.end - self.start)
            .then(|| self.start + (off - self.off))
    }
}

/// The entry holding `addr`, or the first one above it; None past the last one.
/// Async-signal-safe (one or two Mach calls).
///
/// The cheap short flavor first (`VM_REGION_SUBMAP_SHORT_INFO_64`, about 1.3 us on an M2), the
/// full one (`VM_REGION_SUBMAP_INFO_64`) only for an entry the short answer says may be shared
/// memory, which needs its 64-bit object id. The full flavor walks the entry's pages to count
/// resident and dirty ones (XNU vm_map_region_walk): about 10 us for a 16 MiB entry and 73 us from
/// 256 MiB up. Called for every page that gets its first translation and once per address-space
/// entry in the alias scans, with the translator's lock held, it took 45 % of VSCodium's browser
/// thread and 80-100 % of a core in each of its Node utility processes.
#[cfg(target_os = "macos")]
pub(crate) fn region_at(addr: u64) -> Option<Region> {
    let (start, size, s) = region_query(addr, Flavor::Short)?;
    // vm_region_submap_short_info_64 (pack 4), by byte offset: protection 0, max_protection 4,
    // offset 12, external_pager 30, share_mode 31, is_submap 32 (object_id 40 is the low half of
    // the full flavor's object_id_full)
    let short = Shape::read(&s, 30, 31, 32);
    if short.submap || !short.shared() {
        // (an entry that is not shared memory: its identity is never compared, `obj` stays 0;
        // views of a shared object are shared themselves, their object's reference count is
        // above 1, or the view is a writable mapping of a file)
        return Some(Region {
            start,
            end: start.saturating_add(size),
            prot: s[0] as i32,
            obj: 0,
            shared: false,
            off: u64_at(&s, 12),
        });
    }
    // the full flavor of that entry: its object id, and the share mode the alias rule was
    // written against (the short flavor's comes from reference counts, the full one's from
    // residency as well). Asked at `addr` (not the short answer's start): an entry split or
    // trimmed by another thread in between must not be answered with a part below `addr`.
    let (start, size, f) = region_query(addr.max(start), Flavor::Full)?;
    // vm_region_submap_info_64 (pack 4), by byte offset: protection 0, max_protection 4,
    // offset 12, external_pager 46, share_mode 47, is_submap 48, object_id_full 68
    let full = Shape::read(&f, 46, 47, 48);
    Some(Region {
        start,
        end: start.saturating_add(size),
        prot: f[0] as i32,
        obj: if full.submap { 0 } else { u64_at(&f, 68) },
        shared: !full.submap && full.shared(),
        off: u64_at(&f, 12),
    })
}

/// The entry holding `addr`, or the first one above it, from /proc/self/maps (Linux, the test
/// build): a MAP_SHARED entry is shared memory, its object the backing (device, inode) (memfd and
/// SysV segments have their own inodes); private entries are never compared, `obj` 0.
#[cfg(not(target_os = "macos"))]
pub(crate) fn region_at(addr: u64) -> Option<Region> {
    let e = super::host::maps::entry_at(addr)?;
    Some(Region {
        start: e.start,
        end: e.end,
        prot: e.prot,
        obj: if e.shared {
            e.dev.rotate_left(17) ^ e.inode
        } else {
            0
        },
        shared: e.shared,
        off: e.off,
    })
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    /// `VM_REGION_SUBMAP_SHORT_INFO_COUNT_64` (12 words): no page walk.
    Short,
    /// `VM_REGION_SUBMAP_INFO_COUNT_64` (21 words): walks the entry's pages.
    Full,
}

#[cfg(target_os = "macos")]
/// The fields of the share-mode rule, from either flavor.
struct Shape {
    share: u32,
    external_pager: bool,
    max_write: bool,
    submap: bool,
}

#[cfg(target_os = "macos")]
impl Shape {
    fn read(info: &[u32; 21], ext_at: usize, share_at: usize, submap_at: usize) -> Shape {
        let byte_at = |o: usize| (info[o / 4] >> ((o % 4) * 8)) & 0xff;
        Shape {
            share: byte_at(share_at),
            external_pager: byte_at(ext_at) != 0,
            max_write: info[1] as i32 & libc::PROT_WRITE != 0,
            submap: info[submap_at / 4] != 0,
        }
    }

    /// The entry maps memory other views may write.
    /// SM_SHARED 4, SM_TRUESHARED 5, SM_SHARED_ALIASED 7; and SM_PRIVATE 2 / SM_PRIVATE_ALIASED 6
    /// (mapped once / more than once by this task only) for a file mapping that could be written:
    /// a MAP_SHARED view of a writable file, such as a pagefile section's (.NET's executable view
    /// before its read-write view is mapped). A MAP_PRIVATE file view is SM_COW until written,
    /// then an anonymous shadow; read-only files (DLLs) have no write in their maximum protection.
    /// (the share mode of one entry changes with residency: a page just made read-only and not
    /// yet touched again reads SM_EMPTY 3, so identity checks use the object id alone)
    fn shared(&self) -> bool {
        matches!(self.share, 4 | 5 | 7)
            || matches!(self.share, 2 | 3 | 6) && self.external_pager && self.max_write
    }
}

#[cfg(target_os = "macos")]
fn u64_at(info: &[u32; 21], o: usize) -> u64 {
    info[o / 4] as u64 | (info[o / 4 + 1] as u64) << 32
}

#[cfg(target_os = "macos")]
/// One top-level `mach_vm_region_recurse` of this task: (start, size, info words); None past the
/// last entry or on an error.
fn region_query(addr: u64, flavor: Flavor) -> Option<(u64, u64, [u32; 21])> {
    unsafe extern "C" {
        fn mach_vm_region_recurse(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            depth: *mut u32,
            info: *mut u32,
            count: *mut u32,
        ) -> i32;
        static mach_task_self_: u32;
    }
    let mut info = [0u32; 21];
    let mut count = match flavor {
        Flavor::Short => 12u32,
        Flavor::Full => 21u32,
    };
    let mut depth = 0u32;
    let (mut a, mut size) = (addr, 0u64);
    #[cfg(test)]
    tests::REGION_QUERIES.with(|n| {
        let (s, f) = n.get();
        n.set(match flavor {
            Flavor::Short => (s + 1, f),
            Flavor::Full => (s, f + 1),
        })
    });
    // SAFETY: querying our own task; out-parameters are local and sized for the flavor.
    let kr = unsafe {
        mach_vm_region_recurse(
            mach_task_self_,
            &mut a,
            &mut size,
            &mut depth,
            info.as_mut_ptr(),
            &mut count,
        )
    };
    (kr == 0 && size != 0).then_some((a, size, info))
}

/// Translated code pages in shared memory and the views of that memory (one per
/// [`SharedJit`], under its lock).
#[derive(Default)]
pub(crate) struct AliasIndex {
    objs: std::collections::HashMap<u64, AliasObj>,
    /// Code pages whose other views' writable pages were all write-protected by their last
    /// [`track_code`] and have not been written or lifted since ([`AliasIndex::targets`]
    /// disarms them): retranslations in them skip the re-check (Mach calls under the lock).
    armed: std::collections::HashSet<u64>,
}

#[derive(Default)]
struct AliasObj {
    /// Entries mapping the object: start -> (end, object offset of start). Checked again
    /// before each use (views go away without telling us).
    regions: std::collections::BTreeMap<u64, (u64, u64)>,
    /// (object offset, page) of the code pages with translations (pruned when the page's
    /// translations are gone).
    code: std::collections::BTreeSet<(u64, u64)>,
}

impl AliasIndex {
    /// The code pages that hold object `obj`'s offset `off` (their translations change when
    /// it is written).
    /// Every caller is about to drop that code because an alias of it was written or lifted,
    /// so the pages are disarmed: their next translation watches the aliases again.
    pub(crate) fn targets(&mut self, obj: u64, off: u64) -> Vec<u64> {
        let t: Vec<u64> = self.objs.get(&obj).map_or_else(Vec::new, |o| {
            o.code
                .range((off, 0)..=(off, u64::MAX))
                .map(|&(_, p)| p)
                .collect()
        });
        for p in &t {
            self.armed.remove(p);
        }
        t
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.objs.is_empty()
    }
}

/// Is `page` tracked as a code page (it has translations: its kind is set)?
fn is_code_page(page: u64) -> bool {
    find(page).is_some_and(|i| {
        KEYS[i].load(Ordering::Acquire) == page
            && matches!(
                STATE[i].load(Ordering::Acquire) & 0xff,
                PROTECTED | READ_ONLY
            )
    })
}

/// `page` of entry `r` (shared memory) now holds translated code (owner's lock held): index
/// it, find the object's other views (a scan of the address space the first time), and
/// write-protect the writable pages that alias it.
fn track_code(owner: Owner, idx: &mut AliasIndex, page: u64, r: &Region, ps: u64) {
    let off = r.off_of(page);
    // (a lifted alias of this very offset: the code being tracked was just translated from the
    // current bytes, so nothing older runs from it)
    if let std::collections::hash_map::Entry::Vacant(v) = idx.objs.entry(r.obj) {
        let mut o = AliasObj::default();
        ALIAS_SCANS.fetch_add(1, Ordering::Relaxed);
        let mut a = 0u64;
        for _ in 0..1 << 20 {
            let Some(e) = region_at(a) else { break };
            if e.obj == r.obj {
                o.regions.insert(e.start, (e.end, e.off));
            }
            if e.end <= a {
                break;
            }
            a = e.end;
        }
        v.insert(o);
        ALIASES.store(true, Ordering::Release);
    }
    let Some(o) = idx.objs.get_mut(&r.obj) else {
        return;
    };
    o.regions.insert(r.start, (r.end, r.off));
    o.code.insert((off, page));
    let views: Vec<(u64, u64, u64)> = o.regions.iter().map(|(&s, &(e, f))| (s, e, f)).collect();
    let full = ALIAS_FULL.load(Ordering::Relaxed);
    for (start, end, roff) in views {
        let v = Region {
            start,
            end,
            prot: 0,
            obj: r.obj,
            shared: true,
            off: roff,
        };
        let Some(a) = v.addr_of(off) else { continue };
        if a == page {
            continue;
        }
        match region_at(a) {
            Some(e) if e.start <= a && e.obj == r.obj && e.off_of(a) == off => {
                // a lifted alias of this offset needs no drop: `page` was just translated from
                // the current bytes (other code pages at the offset are rare; refresh and the
                // write faults cover them)
                protect_alias(owner, a, r.obj, off, e.prot, ps);
            }
            _ => {
                // that view is gone (or the entry changed): found afresh when mapped again
                if let Some(o) = idx.objs.get_mut(&r.obj) {
                    o.regions.remove(&start);
                }
            }
        }
    }
    if ALIAS_FULL.load(Ordering::Relaxed) == full {
        idx.armed.insert(page);
    } else {
        idx.armed.remove(&page);
    }
}

/// Make `a`, a writable page of another view of code at object offset `off`, read-only
/// (owner's lock held). A code page that is also an alias gets the alias identity. Returns true
/// when `a` was already watched for that offset but writable again (Wine changed its protection
/// without a notification, e.g. a commit): writes may have been missed, so the caller drops the
/// code at `off`.
fn protect_alias(owner: Owner, a: u64, obj: u64, off: u64, prot: i32, ps: u64) -> bool {
    let mut lifted = false;
    let i = match find(a) {
        Some(i) if KEYS[i].load(Ordering::Acquire) == a => {
            let st = STATE[i].load(Ordering::Acquire);
            match st & 0xff {
                ALIAS
                    if AOBJ[i].load(Ordering::Acquire) == obj
                        && AOFF[i].load(Ordering::Acquire) == off =>
                {
                    // (this translator's index has code there too: its write drops that)
                    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
                    if prot & libc::PROT_WRITE == 0 {
                        return false; // still read-only (by us, or Wine's own read-only)
                    }
                    lifted = true;
                    i
                }
                PROTECTED => {
                    // code itself, read-only by us already: its write fault drops the aliased
                    // code too
                    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
                    AOFF[i].store(off, Ordering::Release);
                    AOBJ[i].store(obj, Ordering::Release);
                    return false;
                }
                // read-only code (making it writable notifies us)
                READ_ONLY => return false,
                // given up (hot data next to code, left writable), while the page is the memory
                // it was given up in, with the protection it was left with
                GIVEN_UP if given_up_same(i, prot, obj, off) => return false,
                // a given-up slot whose memory went (this view was mapped where it was before
                // any notification saw it gone; on a macOS host a writable view and
                // a writable code page are both read-write: told by memory): reused below
                GIVEN_UP => {
                    GIVEN_UP_TAKEN.fetch_add(1, Ordering::Relaxed);
                    i
                }
                // a stale alias of other memory, or a forgotten code page: reused below
                _ => i,
            }
        }
        _ => match insert_or_prune(a) {
            Some(i) => i,
            None => {
                // a full table: this view's writes are not seen (counted; a known limit; K5.9:
                // writers keep their code check)
                super::codeword::untracked();
                ALIAS_FULL.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    if prot & libc::PROT_WRITE == 0 {
        return false; // not writable now: making it writable notifies us (refresh)
    }
    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
    AOFF[i].store(off, Ordering::Release);
    AOBJ[i].store(obj, Ordering::Release);
    // state, then key, then the protection change (as protect_page)
    STATE[i].store((prot as u32 & 0xff) << 8 | ALIAS, Ordering::Release);
    KEYS[i].store(a, Ordering::Release);
    USED.store(true, Ordering::Release);
    // SAFETY: our own process's page; read-only keeps its contents.
    unsafe {
        libc::mprotect(
            a as *mut libc::c_void,
            ps as usize,
            prot & !libc::PROT_WRITE,
        )
    };
    ALIAS_PROTECTS.fetch_add(1, Ordering::Relaxed);
    lifted
}

/// Is the memory under alias slot `i` (page `page`) still the object offset it was taken for?
fn alias_same_memory(i: usize, page: u64) -> bool {
    region_at(page).is_some_and(|e| {
        e.start <= page
            && e.obj != 0
            && e.obj == AOBJ[i].load(Ordering::Acquire)
            && e.off_of(page) == AOFF[i].load(Ordering::Acquire)
    })
}

/// Is alias slot `i` (page `page`) still as we left it: the same memory under it and our
/// read-only protection? Async-signal-safe.
fn alias_intact(i: usize, page: u64) -> bool {
    let st = STATE[i].load(Ordering::Acquire);
    region_at(page).is_some_and(|e| {
        e.start <= page
            && e.obj != 0
            && e.obj == AOBJ[i].load(Ordering::Acquire)
            && e.off_of(page) == AOFF[i].load(Ordering::Acquire)
            && e.prot == ((st >> 8) & 0xff) as i32 & !libc::PROT_WRITE
    })
}

/// Is given-up slot `i` the page it was given up in: `prot` the protection it was left with,
/// and `obj`/`off` (its memory now: object and object offset, obj 0 for memory that is not
/// shared) the memory it was given up in? Async-signal-safe.
fn given_up_same(i: usize, prot: i32, obj: u64, off: u64) -> bool {
    let saved = AOBJ[i].load(Ordering::Acquire);
    prot == ((STATE[i].load(Ordering::Acquire) >> 8) & 0xff) as i32
        && obj == saved
        && (saved == 0 || off == AOFF[i].load(Ordering::Acquire))
}

/// The host entry [`given_up_here`] read last, for the next page of the same notification
/// (one query per entry, not per page).
#[cfg(target_os = "macos")]
type EntryMemo = Option<(u64, u64, [u32; 21])>;
#[cfg(not(target_os = "macos"))]
type EntryMemo = Option<Region>;

/// Is `page` still given-up slot `i`'s memory with its protection ([`given_up_same`]), as
/// [`region_at`] would answer, from the short query alone: no full query (a page walk of the
/// entry, up to 73 us under [`WRITER`]) on a notification's path (.NET flushes the
/// instruction cache per method). Private memory is told by the short answer; shared memory by
/// the short answer's object id, the low half of the full one, and the object offset (a different
/// object whose id has the same low half, mapped at the same address with the same offset and
/// protection, would pass). Async-signal-safe.
#[cfg(target_os = "macos")]
fn given_up_here(i: usize, page: u64, memo: &mut EntryMemo) -> bool {
    let cached = memo.filter(|&(start, size, _)| start <= page && page - start < size);
    let Some((start, _, s)) = cached.or_else(|| {
        *memo = region_query(page, Flavor::Short);
        *memo
    }) else {
        return false;
    };
    if start > page {
        return false;
    }
    let short = Shape::read(&s, 30, 31, 32);
    let off = u64_at(&s, 12) + (page - start);
    let saved = AOBJ[i].load(Ordering::Acquire);
    if short.submap || !short.shared() {
        return given_up_same(i, s[0] as i32, 0, off);
    }
    saved != 0 && s[10] == saved as u32 && given_up_same(i, s[0] as i32, saved, off)
}

/// [`given_up_same`] for `page` from /proc/self/maps, one parse per entry.
#[cfg(not(target_os = "macos"))]
fn given_up_here(i: usize, page: u64, memo: &mut EntryMemo) -> bool {
    let cached = memo.filter(|r| r.start <= page && page < r.end);
    cached
        .or_else(|| {
            *memo = region_at(page);
            *memo
        })
        .is_some_and(|r| r.start <= page && given_up_same(i, r.prot, r.obj, r.off_of(page)))
}

/// Remove slot `i` from the table ([`WRITER`] held).
fn remove_slot(i: usize) {
    // state and key first, the owners last: a fault handler that still saw the slot tracked and
    // then finds no owner knows the slot went meanwhile (on_fault retries the access)
    STATE[i].store(0, Ordering::Release);
    KEYS[i].store(TOMB, Ordering::Release);
    AOBJ[i].store(0, Ordering::Release);
    MASK[i].store(0, Ordering::Release);
    trim_tombstones(i);
}

/// Tombstones that end a probe run become empty again (table writer lock held): when the slot
/// after `i` is empty, no key lies beyond `i` in a run through it (an insert stops at the first
/// empty slot), so `i` and the tombstones right before it can be emptied too. Without this a
/// process that frees and retranslates code only ever loses empty slots, and lookups of absent
/// pages drift towards [`REACH`] loads (delta review). A reader that sees the new 0 stops where
/// it would have found nothing. Safe with two translators: every writer holds [`WRITER`], so no
/// insert runs beside a trim (emu-5; the cine lane turned trimming off once a second translator
/// wrote the table).
fn trim_tombstones(i: usize) {
    trim_run(i);
}

/// The table's writer lock. The table is process-global, while each [`SharedJit`] serializes
/// only its own translations: in a WoW64 process an x86-64 and an i386 translator, each under
/// its own lock, could pick the same free slot for two pages (the later key store won, and the
/// other page stayed write-protected but untracked: its next write fault reached Wine), or a
/// remove could race an insert. Every insert (from the slot's choice to its key store), remove,
/// trim and state change takes this lock; readers ([`find`], the fault handler's first look)
/// stay lock-free. Taken after the owners' locks, never before them, and never while an owner's
/// lock is being waited for (x86-emulator.md 10.34). Its takes, waits and holds are the
/// `smc-writer` site of `VMMATE_X86_LOCKPROF` (10.35).
static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// [`WRITER`] held (and timed for the lock profile when that is on).
struct Writer {
    _g: std::sync::MutexGuard<'static, ()>,
    prof: Option<(std::time::Instant, u64)>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        // (before the guard below unlocks; counted before the holder is cleared: [`table_moved`])
        SECTIONS.fetch_add(1, Ordering::SeqCst);
        WRITER_TID.store(0, Ordering::Release);
        if let Some((t, wait)) = self.prof {
            super::lockprof::record(
                super::lockprof::SMC_WRITER,
                wait,
                t.elapsed().as_nanos() as u64,
            );
        }
    }
}

fn writer() -> Writer {
    if !super::lockprof::on() {
        let g = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        WRITER_TID.store(this_thread(), Ordering::Release);
        return Writer { _g: g, prof: None };
    }
    let asked = std::time::Instant::now();
    let g = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    WRITER_TID.store(this_thread(), Ordering::Release);
    let t = std::time::Instant::now();
    Writer {
        _g: g,
        prof: Some((t, (t - asked).as_nanos() as u64)),
    }
}

/// The thread holding [`WRITER`] (`pthread_self`), 0 when free or not known yet (set right after
/// the lock is taken, cleared right before it is released).
static WRITER_TID: AtomicU64 = AtomicU64::new(0);

/// [`WRITER`] sections ended (counted at the end of each, before [`WRITER_TID`] is cleared).
static SECTIONS: AtomicU64 = AtomicU64::new(0);

/// Did the table or a tracked page's protection change since a fault handler read
/// [`SECTIONS`] as `seen`, or is another thread changing them now? Then the handler's verdict
/// "not ours" may join two moments, and [`decide`] looks again. Every change of
/// the table and of a tracked page's protection happens under [`WRITER`], whose holder is
/// recorded before its first change and whose end is counted before the holder is cleared, so a
/// change that overlaps the look is seen here. Async-signal-safe.
fn table_moved(seen: u64) -> bool {
    let holder = WRITER_TID.load(Ordering::SeqCst);
    SECTIONS.load(Ordering::SeqCst) != seen || holder != 0 && holder != this_thread()
}

fn this_thread() -> u64 {
    // SAFETY: pthread_self has no preconditions (async-signal-safe in practice: a register read)
    unsafe { libc::pthread_self() as u64 }
}

/// How long the host hook waits for a busy [`WRITER`] (emu-12b) outside Wine's virtual mutex.
const HOOK_WAIT_NS: u128 = 50_000_000;
/// Spins for a busy [`WRITER`] under Wine's virtual mutex (never a wait there).
const HOOK_SPINS_LOCKED: u32 = 64;

/// [`WRITER`] for the engine's host hook, which runs with Wine's virtual mutex held, possibly in
/// a signal handler (emu-12b): a busy table is waited for, spinning, unless this thread is its
/// holder (a signal handler on top of a [`WRITER`] section: it would wait for itself), and at
/// most [`HOOK_WAIT_NS`]. Every holder's section is short and waits for nothing the hook's
/// caller holds (Mach queries, `mprotect`, Wine's lock-free `vmm_vm_host_prot`; never Wine's
/// virtual mutex), and holders defer the suspend signals, so the wait ends. None: busy (the
/// caller falls back to the deferred way). `locked` (Wine's virtual mutex held: the host filter
/// and [`host_writable`], unless `VMMATE_X86_SMC_NOWAIT=0`): [`HOOK_SPINS_LOCKED`] spins and no
/// yield, so the mutex is never held across a wait (NtProtectVirtualMemory and commits
/// wait for a busy table before the mutex instead, [`host_prepare`]).
fn hook_writer(locked: bool) -> Option<Writer> {
    let me = this_thread();
    let mut t0: Option<std::time::Instant> = None;
    let mut n = 0u32;
    loop {
        match WRITER.try_lock() {
            Ok(g) => {
                WRITER_TID.store(me, Ordering::Release);
                return Some(Writer { _g: g, prof: None });
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                WRITER_TID.store(me, Ordering::Release);
                return Some(Writer {
                    _g: e.into_inner(),
                    prof: None,
                });
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if WRITER_TID.load(Ordering::Acquire) == me {
            return None;
        }
        n += 1;
        if n < HOOK_SPINS_LOCKED {
            std::hint::spin_loop();
            continue;
        }
        if locked {
            return None;
        }
        let start = *t0.get_or_insert_with(std::time::Instant::now);
        if start.elapsed().as_nanos() > HOOK_WAIT_NS {
            return None;
        }
        // SAFETY: no preconditions; async-signal-safe
        unsafe { libc::sched_yield() };
    }
}

fn trim_run(i: usize) {
    if KEYS[(i + 1) % SLOTS].load(Ordering::Acquire) != 0 {
        return;
    }
    let mut j = i;
    for _ in 0..SLOTS {
        if KEYS[j].load(Ordering::Acquire) != TOMB {
            break;
        }
        KEYS[j].store(0, Ordering::Release);
        j = (j + SLOTS - 1) % SLOTS;
    }
}

/// Pages of `[addr, addr+len)` were mapped, or their protection changed (owner's lock held):
/// views there of shared memory that holds translated code get their alias pages
/// write-protected. Returns the (object, offset) pairs whose alias protection had been lifted
/// behind us: their code must be dropped.
pub(crate) fn refresh(owner: Owner, idx: &mut AliasIndex, addr: u64, len: u64) -> Vec<(u64, u64)> {
    let mut lost = Vec::new();
    if idx.objs.is_empty() || len == 0 || !ENABLED.load(Ordering::Relaxed) {
        return lost;
    }
    let _w = writer();
    let ps = page_size();
    let end = addr.saturating_add(len);
    let mut a = addr & !(ps - 1);
    for _ in 0..4096 {
        if a >= end {
            break;
        }
        let Some(e) = region_at(a) else { break };
        if e.start >= end || e.end <= a {
            break;
        }
        if e.obj != 0
            && let Some(o) = idx.objs.get_mut(&e.obj)
        {
            o.regions.insert(e.start, (e.end, e.off));
            let lo = e.off_of(e.start.max(a));
            let hi = e.off_of(e.end.min(end));
            let code: Vec<(u64, u64)> = o.code.range((lo, 0)..(hi, 0)).copied().collect();
            for (off, page) in code {
                if !is_code_page(page) {
                    o.code.remove(&(off, page));
                    idx.armed.remove(&page);
                    continue;
                }
                if let Some(p) = e.addr_of(off)
                    && p != page
                    && protect_alias(owner, p, e.obj, off, e.prot, ps)
                {
                    lost.push((e.obj, off));
                }
            }
        }
        a = e.end;
    }
    lost
}

/// Whether any code page lies in shared memory (the mapping hook has work).
pub fn aliases_active() -> bool {
    ALIASES.load(Ordering::Acquire)
}

/// Code in `[lo, end)` was just translated by `owner` (whose lock the caller holds): make its
/// writable pages read-only so writes to them are seen, and the writable pages of other views
/// of the same memory (double mapping, [`AliasIndex`]).
pub(crate) fn protect(owner: Owner, idx: &mut AliasIndex, lo: u64, end: u64) {
    if !ENABLED.load(Ordering::Relaxed) {
        // translated code in pages nobody tracks (K5.9: writers keep their code check)
        super::codeword::untracked();
        return;
    }
    protect_range(owner, idx, lo, end);
}

/// [`protect`] of the host page of each address in `addrs` (any order, repeats allowed), under
/// one [`WRITER`] hold: `addrs` becomes those pages, ascending and without repeats
/// ([`super::Config::xlate_pool`]: a publish's pages in one section instead of one per page).
pub(crate) fn protect_each(owner: Owner, idx: &mut AliasIndex, addrs: &mut Vec<u64>) {
    let ps = page_size();
    for a in addrs.iter_mut() {
        *a &= !(ps - 1);
    }
    addrs.sort_unstable();
    addrs.dedup();
    if addrs.is_empty() {
        return;
    }
    if !ENABLED.load(Ordering::Relaxed) {
        super::codeword::untracked();
        return;
    }
    let _w = writer();
    PROTECT_GEN.fetch_add(1, Ordering::SeqCst);
    for &page in addrs.iter() {
        protect_page(owner, idx, page, ps);
    }
    PROTECT_GEN.fetch_add(1, Ordering::SeqCst);
}

/// [`protect`]'s work: every host page of `[lo, end)`, under [`WRITER`].
fn protect_range(owner: Owner, idx: &mut AliasIndex, lo: u64, end: u64) {
    let _w = writer();
    // odd while pages may be joining the table ([`host_writable`]'s lock-free first look)
    PROTECT_GEN.fetch_add(1, Ordering::SeqCst);
    let ps = page_size();
    let mut page = lo & !(ps - 1);
    while page < end {
        protect_page(owner, idx, page, ps);
        page += ps;
    }
    PROTECT_GEN.fetch_add(1, Ordering::SeqCst);
}

/// `page`, tracked already, holds new translations: if it lies in shared memory, the writable
/// pages of the other views of its bytes are write-protected again (owner's lock held).
fn retrack(owner: Owner, idx: &mut AliasIndex, page: u64, ps: u64) {
    if !aliases_active() || idx.armed.contains(&page) {
        return;
    }
    if let Some(r) = region_at(page).filter(|r| r.start <= page && r.shared) {
        track_code(owner, idx, page, &r, ps);
    }
}

fn protect_page(owner: Owner, idx: &mut AliasIndex, page: u64, ps: u64) {
    let i = match find(page) {
        Some(i) => {
            let st = STATE[i].load(Ordering::Acquire);
            match st & 0xff {
                GIVEN_UP => return,
                // already tracked (by this translator or the other one: this one joins the
                // owners, so a write drops its code too); code in shared memory gets its
                // aliases watched again (an alias write fault gave one its write access back,
                // and this page, still read-only by us, kept its state)
                PROTECTED | READ_ONLY => {
                    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
                    if st & WRITTEN != 0 {
                        retrack(owner, idx, page, ps);
                    }
                    return;
                }
                // an alias page that now holds translated code itself: a code page, read-only
                // by us already, that keeps its alias identity, while the slot is still ours
                // (the same memory with our protection); a slot left by a view that went away
                // is taken afresh below
                ALIAS if alias_intact(i, page) => {
                    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
                    STATE[i].store(st & !0xff | PROTECTED, Ordering::Release);
                    retrack(owner, idx, page, ps);
                    return;
                }
                _ => i,
            }
        }
        // (a full window: alias pages of views that went away make room first)
        None => match insert_or_prune(page) {
            Some(i) => i,
            None => {
                // K5.9: before the translation is published (a write before this is caught by
                // its rehash, one after it by the writer's code check)
                super::codeword::untracked();
                TABLE_FULL.fetch_add(1, Ordering::Relaxed);
                note(page, Why::TableFull, 0);
                return;
            }
        },
    };
    let r = match region_at(page) {
        Some(r) if r.start <= page => r,
        other => {
            // (not tracked either)
            super::codeword::untracked();
            let why = if other.is_none() {
                Why::NoRegion
            } else {
                Why::RegionAbove
            };
            note(page, why, STATE[i].load(Ordering::Acquire));
            return;
        }
    };
    let prot = r.prot;
    // code in shared memory: other views may write it, and the persistent cache must not keep it
    let keep = STATE[i].load(Ordering::Acquire) & !0xffff | if r.shared { WRITTEN } else { 0 };
    // (only when set: a store dirties the page of a slot that never held an alias)
    if AOBJ[i].load(Ordering::Acquire) != 0 {
        AOBJ[i].store(0, Ordering::Release);
    }
    // (ORed: a slot kept by a forget may still have the other translator's code)
    MASK[i].fetch_or(owner.bit(), Ordering::AcqRel);
    if prot & libc::PROT_WRITE == 0 {
        STATE[i].store(
            keep | (prot as u32 & 0xff) << 8 | READ_ONLY,
            Ordering::Release,
        );
        KEYS[i].store(page, Ordering::Release);
        USED.store(true, Ordering::Release);
        if r.shared {
            track_code(owner, idx, page, &r, ps);
        }
        return;
    }
    // state before key, key before the protection change: a write racing with us finds the
    // page in the table when it faults
    STATE[i].store(
        keep | (prot as u32 & 0xff) << 8 | PROTECTED,
        Ordering::Release,
    );
    KEYS[i].store(page, Ordering::Release);
    USED.store(true, Ordering::Release);
    // SAFETY: our own process's page, read-only keeps its contents.
    unsafe {
        libc::mprotect(
            page as *mut libc::c_void,
            ps as usize,
            prot & !libc::PROT_WRITE,
        )
    };
    PROTECTS.fetch_add(1, Ordering::Relaxed);
    if r.shared {
        track_code(owner, idx, page, &r, ps);
    }
}

/// Translations in `[addr, addr+len)` are being dropped by translator `me` (None: a translator
/// that tracks nothing), whose lock the caller holds: forget what we know about those pages
/// (their protection may have changed, or they were freed).
///
/// A page that stops being tracked here also stops being tracked for the slot's other owners,
/// whose code there may have gone stale the same way (Wine tells only the translator whose
/// thread flushed or changed the memory): they are told to drop it ([`post`]), except those in
/// `quiet` (the owners a write fault is dropping the page for right now).
///
/// `drain`: the caller is draining work other owners posted to it ([`take_cross`]). It drops
/// only its own code: a slot another owner also holds is left as it is (that owner re-tracked
/// the page, or never stopped tracking it: resetting the slot would leave its live code
/// untracked, and nothing would tell it), and nothing is posted back. A slot only `me` holds is
/// forgotten as usual (delta review of bb9a2f56: a drain's full drop reset every read-only
/// slot of the process, the other translator's too).
///
/// Returns the (object, offset) pairs of alias pages in the range whose protection was lifted
/// behind us (a protection change): the code they alias must be dropped too; whether other
/// owners were told to drop code (their threads must be kicked out of it); and the host pages
/// whose write-protected slot it reset (or whose read-only slot it reset while the range
/// covers them only in part, or whose given-up slot it removed). The caller drops every block
/// of those pages, not only
/// the blocks in `[addr, addr+len)`: a 4 KiB notification resets the slot of its whole 16 KiB
/// host page, and a block left in the rest of a page that was writable would run from a page
/// whose writes fault nowhere (SIG2: V8's jump-table slot next to a 4 KiB commit, patched
/// without a fault, compiled for ever).
pub(crate) fn forget(
    me: Option<Owner>,
    quiet: u64,
    drain: bool,
    addr: u64,
    len: u64,
) -> (Vec<(u64, u64)>, bool, Vec<u64>) {
    let mut lost = Vec::new();
    let mut told = false;
    let mut reset = Vec::new();
    if !USED.load(Ordering::Acquire) {
        return (lost, told, reset);
    }
    let _w = writer();
    let ps = page_size();
    let end = walk_end(addr.saturating_add(len));
    let lo = addr & !(ps - 1);
    let n = (end - lo).div_ceil(ps);
    let mine = me.map_or(0, Owner::bit);
    let mut entry = EntryMemo::default();
    let mut drop_slot = |i: usize, page: u64| {
        let st = STATE[i].load(Ordering::Acquire);
        let alias = AOBJ[i].load(Ordering::Acquire);
        let owners = MASK[i].load(Ordering::Acquire);
        if drain && (owners & mine == 0 || owners & !mine != 0) {
            // (the drain's own bit stays: masks are sticky, and its code there is gone)
            return;
        }
        let others = owners & !mine & !quiet;
        match st & 0xff {
            // given up: left writable and unwatched, and it stays so while the page is as it
            // was given up (an instruction-cache flush, a view about to be unmapped). Gone, under
            // another protection or other memory (a free, an unmap, a protection change, a view
            // mapped there: on a macOS host its protection is the same), the slot
            // goes: it outlived its memory, and what was mapped at the address next was never
            // tracked. The other owners drop their code there and the caller
            // drops every block of the page; its next translation tracks it afresh.
            GIVEN_UP
                if {
                    GIVEN_UP_QUERIES.fetch_add(1, Ordering::Relaxed);
                    given_up_here(i, page, &mut entry)
                } => {}
            GIVEN_UP => {
                GIVEN_UP_REMOVED.fetch_add(1, Ordering::Relaxed);
                if others != 0 {
                    post(others, Cross::Page(page));
                    told = true;
                }
                note(page, Why::GivenUpGone, st);
                reset.push(page);
                remove_slot(i);
            }
            // still read-only by us (an instruction-cache flush, not a protection change or a
            // free): keep tracking it, or its next write would reach Wine as a real fault
            PROTECTED
                if host_prot(page)
                    == Some(restore_prot(page, ((st >> 8) & 0xff) as i32) & !libc::PROT_WRITE) => {}
            // an alias page as we left it (a flush, or a view about to be unmapped: kept, a
            // remapped address is told apart by its memory); otherwise its protection changed:
            // the aliased code goes when that memory is still there (a write may follow, or
            // have happened), for every owner, and the slot goes
            ALIAS => {
                if !alias_intact(i, page) {
                    if alias_same_memory(i, page) {
                        let off = AOFF[i].load(Ordering::Acquire);
                        lost.push((alias, off));
                        if others != 0 {
                            post(others, Cross::Alias(alias, off));
                            told = true;
                        }
                    }
                    note(page, Why::ForgetAlias, st);
                    remove_slot(i);
                }
            }
            // read-only code on a host page the range covers only in part, the page still
            // without write access on the host (an instruction-cache flush of one method, a
            // notification for a neighbouring 4 KiB page): its other blocks stay, so it stays
            // tracked. Reset, it left them on a page that was no code page: a writable view of
            // the same memory mapped next was left writable ([`refresh`]) and a commit over it
            // did not matter ([`commit_may_matter`]) until a block was translated there again.
            // A page wholly in the range has lost every block and is reset
            // below, as before.
            READ_ONLY
                if (page < addr || end - page < ps) && {
                    PARTIAL_QUERIES.fetch_add(1, Ordering::Relaxed);
                    // (mapped and not writable: PROT_NONE is what Wine leaves after a free or
                    // an unmap, and a slot kept over released memory would leave the next
                    // mapping there untracked)
                    host_prot(page).is_some_and(|p| {
                        p & libc::PROT_WRITE == 0 && p & (libc::PROT_READ | libc::PROT_EXEC) != 0
                    })
                } =>
            {
                PARTIAL_KEPT.fetch_add(1, Ordering::Relaxed);
            }
            // keep the fault count of a page that is merely being retranslated
            kind => {
                if alias != 0 {
                    let off = AOFF[i].load(Ordering::Acquire);
                    lost.push((alias, off));
                    if others != 0 {
                        post(others, Cross::Alias(alias, off));
                        told = true;
                    }
                    AOBJ[i].store(0, Ordering::Release);
                }
                if kind != 0 && others != 0 {
                    // untracked from now on: the other owners' code in it goes too
                    post(others, Cross::Page(page));
                    told = true;
                }
                // (a read-only page comes here wholly covered, with no block left, or covered
                // in part and writable on the host now, or gone: then its other blocks go too,
                // like a write-protected page's, C1)
                if kind == PROTECTED {
                    note(page, Why::ProtChanged, st);
                    reset.push(page);
                } else if kind == READ_ONLY {
                    note(page, Why::ReadOnlyReset, st);
                    if page < addr || end - page < ps {
                        reset.push(page);
                    }
                }
                STATE[i].store(st & !0xffff, Ordering::Release);
            }
        }
    };
    // a lookup per page, or one pass over the table when that is cheaper (a lookup of an absent
    // page costs up to MAX_PROBE loads)
    if (n as usize) <= SLOTS / 16 {
        let mut page = lo;
        while page < end {
            if let Some(i) = find(page) {
                drop_slot(i, page);
            }
            page += ps;
        }
    } else {
        for (i, key) in KEYS.iter().enumerate() {
            let k = key.load(Ordering::Acquire);
            if k != 0 && k != TOMB && k >= lo && k < end {
                drop_slot(i, k);
            }
        }
    }
    (lost, told, reset)
}

/// Translator `o` is going away (its drop, before anything is freed): no fault handler may use
/// it any more ([`REG`]); its protections are put back and its pages dropped where it was the
/// last owner; its registry entry is free again.
pub(crate) fn forget_owner(o: Owner) {
    let r = o.idx();
    REG[r].store(std::ptr::null_mut(), Ordering::SeqCst);
    // a handler that read the pointer before the store above holds the count until it is done
    // with the translator (one fault's work: it waits for no lock this thread holds)
    while ACTIVE[r].load(Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    {
        // SIGUSR1/SIGQUIT deferred while WRITER is held: a thread ended inside the pass would
        // leave it locked for the whole process (delta review)
        let _d = super::DeferSignals::new();
        let _w = writer();
        if USED.load(Ordering::Acquire) {
            let ps = page_size();
            for i in 0..SLOTS {
                let m = MASK[i].load(Ordering::Acquire);
                if m & o.bit() == 0 {
                    continue;
                }
                if m != o.bit() {
                    // the other translator's code is still tracked here
                    MASK[i].fetch_and(!o.bit(), Ordering::AcqRel);
                    continue;
                }
                let k = KEYS[i].load(Ordering::Acquire);
                let st = STATE[i].load(Ordering::Acquire);
                if k != 0
                    && k != TOMB
                    && (st & 0xff == PROTECTED || st & 0xff == ALIAS && alias_intact(i, k))
                {
                    // SAFETY: restoring the protection we took away (as Wine wants it now: a
                    // write watch armed or a guard page set meanwhile stays in force).
                    unsafe {
                        libc::mprotect(
                            k as *mut libc::c_void,
                            ps as usize,
                            restore_prot(k, ((st >> 8) & 0xff) as i32),
                        )
                    };
                }
                note(k, Why::OwnerGone, st);
                remove_slot(i);
            }
        }
        PEND.fetch_and(!o.bit(), Ordering::AcqRel);
        PEND_ALL.fetch_and(!o.bit(), Ordering::Relaxed);
        PEND_COUNT[r].store(0, Ordering::Relaxed);
    }
    CLAIMED.fetch_and(!o.bit(), Ordering::AcqRel);
}

/// From a SIGSEGV/SIGBUS handler, before anyone else looks at the fault: a write to a page we
/// track. Returns true when the fault is resolved (protection restored: retry the access).
///
/// # Safety
/// Signal context of the faulting thread.
pub unsafe fn on_fault(addr: u64) -> bool {
    // SAFETY: as on_fault_access.
    unsafe { on_fault_access(addr, false) }
}

/// A write permission fault on `page` that is no longer ours to resolve: if the page is
/// writable now, another thread resolved the same tracked page between the fault and our look
/// at the table (its protection restored, its slot changed or removed): the access is retried.
/// Not for read-write-execute pages (MAP_JIT memory faults writes by its per-thread write
/// protection while it reports write access: a retry would loop). Async-signal-safe (one Mach
/// call, atomics).
///
/// Bounded: retries are counted per hash bucket of the page and the count starts again when a
/// tracked write fault there is resolved ([`retry_reset`]); after [`MAX_STALE_RETRIES`] in a
/// row the fault goes to Wine, so a write that keeps faulting on a writable page for another
/// reason (a file mapping past its end, an I/O error) does not loop. Threads racing on one
/// page each count once per resolution, far below the bound.
fn stale_write(page: u64, write: bool) -> bool {
    if !write {
        return false;
    }
    match host_prot(page) {
        Some(p) if p & libc::PROT_WRITE != 0 && p & libc::PROT_EXEC == 0 => {}
        Some(p) if p & libc::PROT_WRITE == 0 => match lost_write_access(page) {
            // resolved like a tracked write fault: the bucket's stale count starts again (a
            // long-lived .NET process restores many such pages; counting them would end in
            // access violations after MAX_STALE_RETRIES)
            Lost::Restored => {
                retry_reset(page);
                return true;
            }
            Lost::Retry => {}
            Lost::No => return false,
        },
        _ => return false,
    }
    #[cfg(test)]
    tests::RETRIES_SPENT.with(|n| n.set(n.get() + 1));
    RETRY_COUNT[retry_slot(page)].fetch_add(1, Ordering::AcqRel) < MAX_STALE_RETRIES
}

/// Write access we took away from `page` and never gave back, with no slot left to give it back
/// at a write fault: Wine wants the page writable now (`vmm_vm_host_prot`), the host page is not,
/// and the table no longer tracks it. Such a page is restored to Wine's protection here and the
/// write retried ([`Lost::Restored`]); [`Lost::Retry`]: the access is retried as a stale write
/// (tracked again, restored by another thread, or the table busy); [`Lost::No`]: Wine's fault.
///
/// How it happens (compat-triage1 2026-11-02, .NET's W^X double mapping: several .NET apps
/// died with "Internal CLR error" on a write to their code heap's read-write view): an
/// alias slot outlives the view it was taken for (views are unmapped without a notification that
/// drops alias slots); the filter ([`host_filter_page`]) then keeps write access off whatever is
/// mapped at that address next, and the write fault finds the alias no longer intact
/// ([`resolve`]), removes the slot, and has nothing to restore. Async-signal-safe (a Mach query,
/// the engine's lock-free export, [`hook_writer`], `mprotect`).
enum Lost {
    Restored,
    Retry,
    No,
}

fn lost_write_access(page: u64) -> Lost {
    let f = WINE_PROT.load(Ordering::Acquire);
    if f.is_null() {
        return Lost::No;
    }
    let wine = |page: u64| -> i32 {
        // SAFETY: the engine's export `vmm_vm_host_prot` has this signature (engine patch 0057).
        let f: unsafe extern "C" fn(usize) -> libc::c_int = unsafe { std::mem::transmute(f) };
        // SAFETY: it takes a page address and only reads its protection state; lock-free and
        // async-signal-safe
        unsafe { f(page as usize) }
    };
    let wants_write =
        |want: i32| want >= 0 && want & libc::PROT_WRITE != 0 && want & libc::PROT_EXEC == 0;
    if !wants_write(wine(page)) {
        // not writable for Wine (a write watch, a guard page, read-only memory): Wine's fault
        return Lost::No;
    }
    // Under WRITER: no translation adds the page meanwhile (one that read it read-only would
    // otherwise count on a notification that this mprotect never sends). A bounded wait, never
    // for this thread itself (a fault on top of its own WRITER section goes to Wine); busy:
    // retried (bounded by the caller's count).
    let Some(_w) = hook_writer(false) else {
        return if WRITER_TID.load(Ordering::Acquire) != this_thread() {
            Lost::Retry
        } else {
            Lost::No
        };
    };
    let want = wine(page);
    if !wants_write(want) {
        return Lost::No;
    }
    // Tracked again since the fault (a translation between our first look and WRITER): its
    // slot, not this function, gives the write access back. A [`READ_ONLY`] slot (translated
    // while the host page lacked write access: exactly this lost state) expects to hear of
    // Wine's next protection through the host filter, which an `mprotect` here would bypass
    // (later writes unseen, stale translations run; review of 49ad08d6): it becomes
    // [`PROTECTED`] with Wine's protection to restore, as [`host_filter_page`] makes it, and the
    // retried write faults on it and is resolved like any tracked write.
    if let Some(i) = find(page).filter(|&i| KEYS[i].load(Ordering::Acquire) == page) {
        let st = STATE[i].load(Ordering::Acquire);
        match st & 0xff {
            0 | GIVEN_UP => {}
            READ_ONLY => {
                STATE[i].store(
                    st & !0xffff | (want as u32 & 0xff) << 8 | PROTECTED,
                    Ordering::Release,
                );
                return Lost::Retry;
            }
            _ => return Lost::Retry,
        }
    }
    if host_prot(page).is_some_and(|p| p & libc::PROT_WRITE != 0) {
        return Lost::Retry; // another thread restored it
    }
    let ps = page_size() as usize;
    // SAFETY: our own process's page, given the protection Wine wants on it now.
    if unsafe { libc::mprotect(page as *mut libc::c_void, ps, want) } != 0 {
        return Lost::No;
    }
    // Wine may have changed the page meanwhile without WRITER (an untracked range passes its
    // host filter lock-free: [`FILTER_OFF`]), e.g. armed a write watch and made it read-only
    // after our read of `want`: our `mprotect` would undo it (a missed GetWriteWatch). Wine
    // stores the page bytes `vmm_vm_host_prot` reads before its own `mprotect` (set_vprot, then
    // mprotect_range), so a change whose bytes we see after our `mprotect` is re-applied here,
    // and one whose bytes land after that read is followed by Wine's own `mprotect`, after ours.
    // Remaining window: a read answering -1 (a view change in progress, or the view went) stops
    // the loop and leaves our protection until Wine's next change of the page.
    let mut cur = want;
    for _ in 0..4 {
        let now = wine(page);
        if now < 0 || now == cur {
            break;
        }
        // SAFETY: as above, Wine's newer protection.
        if unsafe { libc::mprotect(page as *mut libc::c_void, ps, now) } != 0 {
            break;
        }
        cur = now;
    }
    if !wants_write(cur) {
        // not writable for Wine any more (the write watch it armed): Wine's fault after all
        return Lost::No;
    }
    LOST_WRITES.fetch_add(1, Ordering::Relaxed);
    Lost::Restored
}

/// Test hook: the engine's `vmm_vm_host_prot` replaced by `f` (null: none), for tests that
/// mock Wine's protection state (feature `test-hooks`, on only for this crate's tests).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_wine_prot_for_tests(f: Option<unsafe extern "C" fn(usize) -> libc::c_int>) {
    WINE_PROT.store(
        f.map_or(std::ptr::null_mut(), |f| f as *mut libc::c_void),
        Ordering::Release,
    );
}

/// Pages [`lost_write_access`] gave their write access back (`VMMATE_X86_STATS`).
pub static LOST_WRITES: AtomicU64 = AtomicU64::new(0);

fn retry_slot(page: u64) -> usize {
    ((page >> 12) as usize ^ (page >> 24) as usize) % RETRY_SLOTS
}

/// A tracked write fault on `page` was resolved: the stale-retry count of its bucket starts
/// again.
fn retry_reset(page: u64) {
    RETRY_COUNT[retry_slot(page)].store(0, Ordering::Release);
}

const RETRY_SLOTS: usize = 64;
/// Stale retries in a row in one bucket with no tracked write fault resolved there.
const MAX_STALE_RETRIES: u32 = 256;
static RETRY_COUNT: [AtomicU32; RETRY_SLOTS] = [const { AtomicU32::new(0) }; RETRY_SLOTS];

/// [`on_fault`] knowing whether the fault is a write permission fault (`write`, from the
/// signal's ESR): such a fault on a page that a racing thread already gave back its write
/// access is retried instead of reaching Wine (where it became an access violation).
///
/// # Safety
/// Signal context of the faulting thread.
pub unsafe fn on_fault_access(addr: u64, write: bool) -> bool {
    // A thread holding a translator's lock (or deferring signals as if it did) never takes
    // the owners' locks here, nor retries: it would wait for itself (a backpatch, a native
    // landing, an HInst decode faulting on a tracked page; review J2, 2026-10-27). Not ours:
    // the host reports it. (`holds_lock_signal`: a signal handler must not create a thread's
    // thread-locals. It is no gap: every lock is taken through `lock_enter`, which makes the
    // thread ready before it counts the lock, so a thread that is not ready holds none.)
    if !USED.load(Ordering::Acquire) || super::holds_lock_signal() {
        return false;
    }
    // SAFETY: as this function.
    unsafe { decide(addr, write, SECTIONS.load(Ordering::SeqCst)) }
}

/// Looks again at a fault whose "not ours" verdict raced a table change (see [`decide`]).
const RELOOKS: u32 = 4;

/// [`on_fault_access`]'s work, from a first look that starts after [`SECTIONS`] read `seen`.
/// A "not ours" verdict stands only when the table did not move during the look
/// ([`table_moved`]); otherwise the look is made again, after a section in progress ends
/// ([`wait_for_writer`]), at most [`RELOOKS`] times. FX1 (smc_owners exit 138): the look found
/// no slot between one translator's drop and the next one's protection of the page, then read
/// the page's protection after that protection: "untracked and read-only", which went to Wine
/// (no engine: SIGBUS). The access itself is not retried for that, so a genuine fault (Wine's
/// write watch, a guard page, read-only memory) that lands during a section still goes to Wine
/// and costs nothing of the [`MAX_STALE_RETRIES`] budget.
///
/// # Safety
/// Signal context of the faulting thread.
unsafe fn decide(addr: u64, write: bool, mut seen: u64) -> bool {
    let page = addr & !(page_size() - 1);
    for n in 0..=RELOOKS {
        #[cfg(test)]
        if n > 0 {
            tests::RELOOK_HOOK.with(|h| h.get().map(|f| f(page)));
        }
        // SAFETY: as this function.
        if unsafe { on_fault_once(addr, write) } {
            return true;
        }
        // Not ours when we looked, but tracked now: the page was released and write-protected
        // again by other threads (a resolve, then a retranslation) between our look at the table
        // and the look at its protection. The retried write faults again and finds it tracked.
        // Bounded: a slot that fails its own checks is removed on the way.
        if write && tracked_write_page(page) {
            return true;
        }
        if !write || n == RELOOKS || !table_moved(seen) {
            return false;
        }
        wait_for_writer();
        seen = SECTIONS.load(Ordering::SeqCst);
    }
    false
}

/// While another thread holds [`WRITER`], wait (yielding, at most [`HOOK_WAIT_NS`], as
/// [`hook_writer`] does). Async-signal-safe.
fn wait_for_writer() {
    let me = this_thread();
    let t0 = std::time::Instant::now();
    loop {
        let h = WRITER_TID.load(Ordering::SeqCst);
        if h == 0 || h == me || t0.elapsed().as_nanos() >= HOOK_WAIT_NS {
            return;
        }
        std::thread::yield_now();
    }
}

/// Is the host page of `addr` one the table gave up on ([`GIVEN_UP`]: written without faults,
/// its translations never dropped by a write)? Lock-free (a translation's look, XS1).
pub(crate) fn given_up(addr: u64) -> bool {
    given_up_page(addr)
}

/// Can an instruction at addr (up to 15 bytes) lie in a given-up page? The one test the
/// translator ends an unchecked block at, makes a block checked by, and publish refuses an
/// unchecked block by (Config::given_up_checks): one predicate, so a retranslation converges.
pub(crate) fn given_up_inst(addr: u64) -> bool {
    given_up_page(addr) || given_up_page(addr.wrapping_add(15))
}

fn given_up_page(addr: u64) -> bool {
    if !USED.load(Ordering::Acquire) {
        return false;
    }
    let page = addr & !(page_size() - 1);
    find(page).is_some_and(|i| {
        KEYS[i].load(Ordering::Acquire) == page
            && STATE[i].load(Ordering::Acquire) & 0xff == GIVEN_UP
    })
}

/// `Config::call_inline_big`: was the host page of `addr` not writable when it was tracked and
/// never written since ([`READ_ONLY`] without [`WRITTEN`]; a page Wine made writable is
/// [`PROTECTED`] by then), or, with no slot or an untracked one (kind 0: its blocks dropped,
/// as by a flush; never [`WRITTEN`]), is it not writable now? Lock-free; a host query only for
/// a page without a tracked slot.
pub(crate) fn read_only_unwritten(addr: u64) -> bool {
    let page = addr & !(page_size() - 1);
    if USED.load(Ordering::Acquire)
        && let Some(i) = find(page)
    {
        let st = STATE[i].load(Ordering::Acquire);
        match st & 0xff {
            _ if st & WRITTEN != 0 => return false,
            READ_ONLY => return true,
            0 => {}
            _ => return false,
        }
    }
    host_prot(page).is_some_and(|p| p & libc::PROT_WRITE == 0)
}

/// Has the host page of `addr` taken a write fault (or a kernel write) since it was first
/// tracked ([`WRITTEN`])? Lock-free (Config::jitapp keeps the bytes of blocks there only).
pub(crate) fn written(addr: u64) -> bool {
    if !USED.load(Ordering::Acquire) {
        return false;
    }
    let page = addr & !(page_size() - 1);
    find(page).is_some_and(|i| {
        KEYS[i].load(Ordering::Acquire) == page && STATE[i].load(Ordering::Acquire) & WRITTEN != 0
    })
}

/// Is `page` in the table as a page we write-protected ([`PROTECTED`] or [`ALIAS`])?
fn tracked_write_page(page: u64) -> bool {
    find(page).is_some_and(|i| {
        KEYS[i].load(Ordering::Acquire) == page
            && matches!(STATE[i].load(Ordering::Acquire) & 0xff, PROTECTED | ALIAS)
    })
}

unsafe fn on_fault_once(addr: u64, write: bool) -> bool {
    if !USED.load(Ordering::Acquire) {
        return false;
    }
    let ps = page_size();
    let page = addr & !(ps - 1);
    let Some(i) = find(page) else {
        return stale_write(page, write);
    };
    let kind = STATE[i].load(Ordering::Acquire) & 0xff;
    if kind == 0 || kind == GIVEN_UP {
        return stale_write(page, write);
    }
    let m = MASK[i].load(Ordering::Acquire);
    if m == 0 {
        // the slot was removed after we saw it tracked (remove_slot clears the owners last):
        // retried when the page is writable again (threads that wrote to one alias page together
        // raced like this, and the losers' writes reached .NET as access violations)
        return stale_write(page, write);
    }
    if FOREIGN.load(Ordering::Relaxed) && !super::signals_ready() {
        // a thread that is not ours: no thread-local, no translator lock in its handler
        return on_foreign_fault(i, page, ps, write);
    }
    // SAFETY: as this function.
    unsafe { on_tracked_fault(i, page, ps, m, write) }
}

/// The write fault on tracked slot `i` (`page`) of a thread that is not ours (module docs):
/// the page's state and protection change as [`resolve`] makes them, in one [`WRITER`] section
/// taken through [`hook_writer`] (bounded; never waits for this thread itself), with the drop of
/// its translations queued and every emulated thread kicked before the page is writable again.
/// No thread-local, no translator lock, no allocation: async-signal-safe.
fn on_foreign_fault(i: usize, page: u64, ps: u64, write: bool) -> bool {
    let Some(w) = hook_writer(false) else {
        // busy: the write faults again; held by this thread (the host filter's section, on top of
        // which this write faulted): not ours to wait for
        return WRITER_TID.load(Ordering::Acquire) != this_thread();
    };
    let st = STATE[i].load(Ordering::Acquire);
    let kind = st & 0xff;
    let m = MASK[i].load(Ordering::Acquire);
    if KEYS[i].load(Ordering::Acquire) != page
        || m == 0
        || !matches!(kind, PROTECTED | READ_ONLY | ALIAS)
    {
        // resolved, removed or re-keyed since the first look: the write is retried
        return true;
    }
    let alias = AOBJ[i].load(Ordering::Acquire);
    let alias_off = AOFF[i].load(Ordering::Acquire);
    FOREIGN_FAULTS.fetch_add(1, Ordering::Relaxed);
    if kind == ALIAS {
        let intact = alias_intact(i, page);
        if intact || alias_same_memory(i, page) {
            post_foreign(page, m, alias, alias_off | ALIAS_TAG);
            super::fault::kick_all_running();
        }
        if intact {
            release_alias(i, page, ps, st);
            return true;
        }
        note(page, Why::FaultAlias, st);
        remove_slot(i);
        drop(w);
        return stale_write(page, write);
    }
    post_foreign(page, m, alias, alias_off);
    super::fault::kick_all_running();
    let mut gave_up = false;
    let r = release_written(i, page, ps, st, write, w, &mut gave_up);
    if gave_up {
        report_give_up(page);
    }
    r
}

/// The fault on tracked slot `i` (`page`, owners `m`) of a thread of ours: its owners locked,
/// then resolved. Not inlined: the thread-local it touches (lockprof's site) stays in here,
/// where a release build cannot compute its address in a caller before that caller's tests (a
/// fault of a thread not ours would create its thread-local storage with malloc in the signal
/// handler).
#[inline(never)]
unsafe fn on_tracked_fault(i: usize, page: u64, ps: u64, m: u64, write: bool) -> bool {
    let _s = super::lockprof::Site::new(super::lockprof::SMC);
    let mut jits = [std::ptr::null_mut::<Jit>(); OWNERS];
    // SIGUSR1/SIGQUIT stay deferred until every hazard count is down and WRITER is free (a
    // translator guard's own unlock would let them in after the first owner's release: Wine's
    // SIGQUIT handler never returns, and a count left raised hangs that translator's drop;
    // review finding)
    super::lock_enter();
    let mut gave_up = false;
    // SAFETY: as lock_owners. The faulting thread holds no translator's lock (checked above).
    let r = unsafe {
        lock_owners(m, &mut jits, 0, &mut |jits| {
            super::lockprof::smc_begin();
            let r = resolve(i, page, ps, m, write, jits, &mut gave_up);
            super::lockprof::smc_end();
            r
        })
    };
    super::lock_leave();
    if gave_up {
        // (outside every translator's lock: a stalled stderr holds up this thread only)
        report_give_up(page);
    }
    r
}

/// Take every owner of `m` (lowest index first: two handlers of one page never wait on each
/// other's locks in a cycle), each under its hazard count ([`REG`]), then run `f` with their
/// translators locked. An owner whose entry is already unpublished is skipped: it is going
/// away, and its code never runs again.
///
/// # Safety
/// Signal context (or none) of a thread that holds no translator's lock.
unsafe fn lock_owners(
    m: u64,
    jits: &mut [*mut Jit; OWNERS],
    n: usize,
    f: &mut dyn FnMut(&[*mut Jit]) -> bool,
) -> bool {
    if m == 0 {
        return f(&jits[..n]);
    }
    let r = m.trailing_zeros() as usize;
    let rest = m & (m - 1);
    ACTIVE[r].fetch_add(1, Ordering::SeqCst);
    let p = REG[r].load(Ordering::SeqCst);
    if p.is_null() {
        // going away: nothing of it is used, so its count goes down before the next owners
        // (forget_owner need not wait for them)
        ACTIVE[r].fetch_sub(1, Ordering::SeqCst);
        // SAFETY: as this function.
        return unsafe { lock_owners(rest, jits, n, f) };
    }
    // SAFETY: a published translator is not freed while its hazard count is raised
    // (forget_owner waits for it).
    let mut g = unsafe { (*p).lock() };
    jits[n] = &mut *g as *mut Jit;
    // SAFETY: as this function.
    let res = unsafe { lock_owners(rest, jits, n + 1, f) };
    drop(g);
    ACTIVE[r].fetch_sub(1, Ordering::SeqCst);
    res
}

/// Run `f` on each locked translator, with the owners `m` (all handled by this fault) kept
/// from being told to drop the page again ([`forget`]'s `quiet`).
fn each(jits: &[*mut Jit], m: u64, mut f: impl FnMut(&mut Jit)) {
    for &j in jits {
        // SAFETY: locked by lock_owners for the duration of the fault (each pointer is a
        // distinct translator's guard).
        let j = unsafe { &mut *j };
        let q = std::mem::replace(&mut j.smc_quiet, m);
        f(j);
        j.smc_quiet = q;
    }
}

/// The write fault on slot `i` (`page`) with every owner in `m` locked.
fn resolve(
    i: usize,
    page: u64,
    ps: u64,
    m: u64,
    write: bool,
    jits: &[*mut Jit],
    gave_up_out: &mut bool,
) -> bool {
    let st = STATE[i].load(Ordering::Acquire);
    let kind = st & 0xff;
    if KEYS[i].load(Ordering::Acquire) != page
        || kind == 0
        || kind == GIVEN_UP
        || MASK[i].load(Ordering::Acquire) & !m != 0
    {
        // another thread resolved it meanwhile, or another translator joined the page's owners
        // (retried with it: the page is still read-only, so the write faults again); if it
        // faults again for a real reason, the page is no longer tracked and Wine gets it
        return true;
    }
    let alias = AOBJ[i].load(Ordering::Acquire);
    let alias_off = AOFF[i].load(Ordering::Acquire);
    // the slot is still this page's and no owner beyond `m` joined it: checked again under
    // WRITER, right before the state and protection change (a translator that is not locked
    // here may join meanwhile; it then still sees the page read-only and tracked)
    let still =
        || KEYS[i].load(Ordering::Acquire) == page && MASK[i].load(Ordering::Acquire) & !m == 0;
    if kind == ALIAS {
        // another view's page of translated code: ours only while the same memory is there
        // with our protection (else the view changed: the fault is Wine's)
        if !alias_intact(i, page) {
            if alias_same_memory(i, page) {
                // protection changed behind us: the code may be stale
                drop_written(jits, m, page, ps, alias, alias_off | ALIAS_TAG);
            }
            let w = writer();
            if still() {
                note(page, Why::FaultAlias, st);
                remove_slot(i);
            }
            drop(w);
            return stale_write(page, write);
        }
        // Drop the code seen through the other views first, then give the page its write
        // access back: once it is writable, other threads may write new code through it and
        // run it before we could drop the old translations.
        drop_written(jits, m, page, ps, alias, alias_off | ALIAS_TAG);
        let _w = writer();
        if !still() || STATE[i].load(Ordering::Acquire) & 0xff != ALIAS {
            return true;
        }
        release_alias(i, page, ps, st);
        return true;
    }
    // Drop the page's translations now, before it is writable again: the writer (or another
    // thread writing through the page once it is writable) may run the new code right after
    // the write, through table entries and links of the old one. Every owner's: code in one
    // page can come from both of a WoW64 process's translators.
    drop_written(jits, m, page, ps, alias, alias_off);
    super::lockprof::lap(super::lockprof::SP_REST);
    // The state change and the protection change in one WRITER section: a translator that
    // protects the page after it finds the page writable and untracked and write-protects it
    // again; one that came before it joined the owners, and the check below sends the write
    // round again (before, the page was made writable first and its slot updated later: a
    // translation in between saw it PROTECTED, kept it writable, and its code went stale).
    let w = writer();
    if !still() {
        return true;
    }
    let r = release_written(i, page, ps, st, write, w, gave_up_out);
    super::lockprof::lap(super::lockprof::SP_PROTECT);
    r
}

/// Drop, in each locked owner of `m`, the translations a write to `page` makes stale: the page's
/// own and, when it is also another view's alias (`aobj`), the code at that object offset
/// (`aoff` with [`ALIAS_TAG`]: `page` is an alias page, its own translations are not the point).
fn drop_written(jits: &[*mut Jit], m: u64, page: u64, ps: u64, aobj: u64, aoff: u64) {
    let alias_page = aoff & ALIAS_TAG != 0;
    let aoff = aoff & !ALIAS_TAG;
    each(jits, m, |j| {
        if !alias_page {
            j.invalidate_written(page, ps);
        }
        if aobj != 0 {
            // the page is also another view's alias: that code goes too
            for t in j.alias.targets(aobj, aoff) {
                if alias_page || t != page {
                    j.invalidate_written(t, ps);
                }
            }
        }
    });
}

/// An intact alias slot `i` (`page`, state `st`) was written ([`WRITER`] held, its aliased code
/// dropped or queued): its write access goes back and the slot goes.
fn release_alias(i: usize, page: u64, ps: u64, st: u32) {
    // SAFETY: restoring the page's own protection, as Wine wants it now (as below).
    unsafe {
        libc::mprotect(
            page as *mut libc::c_void,
            ps as usize,
            restore_prot(page, ((st >> 8) & 0xff) as i32),
        )
    };
    ALIAS_FAULTS.fetch_add(1, Ordering::Relaxed);
    retry_reset(page);
    note(page, Why::FaultAlias, st);
    remove_slot(i);
}

/// A tracked code page `i` (`page`, state `st` when the fault was taken) was written, its
/// translations dropped or queued ([`WRITER`] held as `w`): its state and protection change in
/// this section. Async-signal-safe.
fn release_written(
    i: usize,
    page: u64,
    ps: u64,
    st: u32,
    write: bool,
    w: Writer,
    gave_up_out: &mut bool,
) -> bool {
    let resolved = st & 0xff == PROTECTED;
    // (its alias identity went with the code it aliased: set again when that is retranslated;
    // the state is read again under the lock: a CHANGED set meanwhile counts)
    let cur = STATE[i].load(Ordering::Acquire);
    let n = if cur & CHANGED != 0 {
        0
    } else {
        ((cur >> COUNT) & COUNT_MASK) + 1
    };
    AOBJ[i].store(0, Ordering::Release);
    if n >= MAX_FAULTS {
        // K5.9: before the page is writable again below (async-signal-safe)
        super::codeword::untracked();
        GIVE_UPS.fetch_add(1, Ordering::Relaxed);
        STATE[i].store(
            WRITTEN | cur & OWN | n << COUNT | GIVEN_UP,
            Ordering::SeqCst,
        );
    } else {
        STATE[i].store(WRITTEN | cur & OWN | n << COUNT, Ordering::SeqCst);
    }
    // N1 inline-hook safety: disarm any x64-heap guard watching this page BEFORE write access
    // returns (also covers foreign-thread write faults where `Jit::invalidate_written` is
    // deferred to `drain_foreign`). Ordered after the SeqCst STATE store above so it pairs with
    // `Jit::x64_heap_arm_*`'s SeqCst guard store + `watching()` check.
    super::native::x64_heap_disarm_range(page, page.saturating_add(ps));
    *gave_up_out = n >= MAX_FAULTS;
    if resolved {
        // SAFETY: restoring the page's own protection, as Wine wants it now: if that is not
        // writable (a write watch armed, a guard page), the retried write faults again, the
        // page is no longer ours, and Wine's handler takes it.
        unsafe {
            libc::mprotect(
                page as *mut libc::c_void,
                ps as usize,
                restore_prot(page, ((st >> 8) & 0xff) as i32),
            )
        };
    }
    if n >= MAX_FAULTS
        && let Some(r) = region_at(page).filter(|r| r.start <= page)
    {
        // a given-up slot keeps the protection its page is left with and its memory, as the
        // host reports them ([`GIVEN_UP`]; one query per give-up, async-signal-safe)
        AOFF[i].store(
            if r.obj != 0 { r.off_of(page) } else { 0 },
            Ordering::Release,
        );
        AOBJ[i].store(r.obj, Ordering::Release);
        STATE[i].fetch_or((r.prot as u32 & 0xff) << 8, Ordering::AcqRel);
    }
    if resolved {
        WRITE_FAULTS.fetch_add(1, Ordering::Relaxed);
        retry_reset(page);
        return true;
    }
    // A READ_ONLY page (translated while the host page lacked write access): we never took its
    // write access away, but it may be the lost state (Wine wants it writable, the host page
    // is not: a protection change that never reached the host): its code is dropped above and
    // the slot untracked, and the write goes through [`stale_write`] like an untracked page's
    // (review of 9df8acc1: it reached Wine with the page still read-only, .NET's CLR AV).
    // WRITER first goes ([`lost_write_access`] takes it itself).
    drop(w);
    stale_write(page, write)
}

/// One line on stderr when a page is given up (once per give-up: the slot stays GIVEN_UP until
/// it is freed), so a run that dies before the exit statistics still shows it (always on: a
/// page is given up at most once per mapping; async-signal-safe: write(2) of a stack buffer).
fn report_give_up(page: u64) {
    const PRE: &[u8] = b"vmmate-x86: smc: page 0x";
    const MID: &[u8] = b" given up, its code is no longer write-tracked (thread port 0x";
    const POST: &[u8] = b")
";
    let mut b = [0u8; 128];
    let mut n = 0;
    let mut put = |part: &[u8]| {
        b[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    };
    put(PRE);
    let mut hex = [0u8; 16];
    for (k, h) in hex.iter_mut().enumerate() {
        *h = b"0123456789abcdef"[((page >> (60 - 4 * k)) & 15) as usize];
    }
    put(&hex);
    put(MID);
    let port = super::host::thread_port();
    for (k, h) in hex[..8].iter_mut().enumerate() {
        *h = b"0123456789abcdef"[((port >> (28 - 4 * k)) & 15) as usize];
    }
    put(&hex[..8]);
    put(POST);
    // never blocks: dropped when stderr cannot take it now (a full pipe)
    let mut p = libc::pollfd {
        fd: 2,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: poll(2) and write(2) are async-signal-safe; b[..n] is initialised.
    unsafe {
        if libc::poll(&mut p, 1, 0) == 1 && p.revents & libc::POLLOUT != 0 {
            libc::write(2, b.as_ptr().cast(), n);
        }
    }
}

/// `[addr, addr+len)` is about to be written by the kernel (Wine's NtReadFile notification
/// before a guest ReadFile): a write-protected tracked page would make read() fail with EFAULT,
/// so give such pages their protection back and drop their translations now, as a write fault
/// would. Not for signal handlers (takes the owners' locks).
pub fn before_kernel_write(addr: u64, len: u64) {
    if !USED.load(Ordering::Acquire) || len == 0 {
        return;
    }
    let ps = page_size();
    let mut page = addr & !(ps - 1);
    let end = walk_end(addr.saturating_add(len));
    while page < end {
        // SAFETY: on_fault only takes the page owner's lock and restores our own protection.
        unsafe { on_fault(page) };
        page += ps;
    }
}

/// Was every host page of `[lo, end)` read-only when code in it was translated, with no
/// write since (tracked, not writable, never written; caller holds the owner's lock)? The
/// persistent cache saves code only from such pages (x86-emulator.md 10.10). False when
/// write tracking is off.
pub(crate) fn clean(lo: u64, end: u64) -> bool {
    if !ENABLED.load(Ordering::Relaxed) {
        return false;
    }
    let ps = page_size();
    let mut page = lo & !(ps - 1);
    while page < end {
        match find(page) {
            Some(i) => {
                let st = STATE[i].load(Ordering::Acquire);
                if st & 0xff != READ_ONLY || st & WRITTEN != 0 {
                    return false;
                }
            }
            None => return false,
        }
        page += ps;
    }
    true
}

/// A block that starts in `page` was translated (caller holds the owner's lock); `same`: it is
/// a block a write fault dropped, translated again from the same bytes. Anything else is new
/// code ([`CHANGED`]).
///
/// Either way the page now holds code of its own ([`OWN`]). A page given up before it did
/// took its `MAX_FAULTS` write faults for other pages' blocks only: each write dropped the
/// callers whose flag look-ahead had read bytes in it, and their next translation protected
/// it again. Giving up was right for them (they keep every flag from then on), but the slot
/// stayed given up for the code translated in the page later, whose writes were never seen.
/// Such a slot starts again here, before the caller protects the block's pages:
/// the page is tracked like one that was written and never given up.
pub(crate) fn note_translation(page: u64, same: bool) {
    if !USED.load(Ordering::Acquire) {
        return;
    }
    let page = page & !(page_size() - 1);
    // (a block that came back the same notes no new code: only the first one marks the page,
    // found lock-free every time after)
    if same && find(page).is_none_or(|i| STATE[i].load(Ordering::Acquire) & OWN != 0) {
        return;
    }
    let _w = writer();
    let Some(i) = find(page) else { return };
    let st = STATE[i].load(Ordering::Acquire);
    if st & (0xff | OWN) == GIVEN_UP {
        GIVE_UPS_UNDONE.fetch_add(1, Ordering::Relaxed);
        AOBJ[i].store(0, Ordering::Release);
        STATE[i].store(WRITTEN | OWN, Ordering::Release);
    } else {
        STATE[i].fetch_or(if same { OWN } else { OWN | CHANGED }, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slot table, [`WRITER`] and the filter's held guard are process-wide: the tests that
    /// use them take turns. Run in parallel under load, one test's held writer lock or a slot it
    /// reset made another fail, and a test that failed while the filter held the writer lock
    /// left it held, so every later test that takes it waited for ever. Tests elsewhere in the
    /// crate still take [`WRITER`] for their own translators: [`unbusy`] covers that.
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn table_turn() -> std::sync::MutexGuard<'static, ()> {
        TABLE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `f` again while it took the busy way (counted in `busy`): another test's translator held
    /// [`WRITER`] for a moment, which defers the work by design.
    fn unbusy<T>(busy: &AtomicU64, mut f: impl FnMut() -> T) -> T {
        for _ in 0..100_000 {
            let n = busy.load(Ordering::Relaxed);
            let r = f();
            if busy.load(Ordering::Relaxed) == n {
                return r;
            }
            std::thread::yield_now();
        }
        panic!("the table stayed busy");
    }

    #[test]
    fn foreign_writes_are_tracked_unless_exactly_0() {
        assert!(foreign_switch(None), "on since the all-on build");
        assert!(foreign_switch(Some("1")));
        assert!(!foreign_switch(Some("0")), "the kill switch");
    }

    fn map(len: usize, prot: i32, flags: i32, fd: i32) -> u64 {
        // SAFETY: a fresh mapping of our own.
        let m = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, 0) };
        assert_ne!(m, libc::MAP_FAILED);
        m as u64
    }

    /// An image's text (consecutive pages, at 16 KiB and 4 KiB page sizes) inserted the way
    /// [`insert`] probes leaves short runs: a lookup of an absent page probes a few slots, not
    /// a run as long as the image (the old `(page >> 12) ^ (page >> 26)` home: hundreds).
    #[test]
    fn home_spreads_consecutive_pages() {
        for (ps, base) in [(0x4000u64, 0x6fff_e9dd_0000u64), (0x1000, 0x1_4000_0000)] {
            let mut used = vec![false; SLOTS];
            // two images, 70 % of the table in all (Firefox's main process)
            let n = SLOTS * 7 / 10;
            let pages = (0..n as u64 / 2)
                .map(|k| base + k * ps)
                .chain((0..n as u64 - n as u64 / 2).map(|k| 0x7ffe_0000_0000 + k * ps));
            for p in pages {
                let mut i = home(p);
                while used[i] {
                    i = (i + 1) % SLOTS;
                }
                used[i] = true;
            }
            // absent pages: other addresses in and around the images
            let (mut probes, mut worst) = (0usize, 0usize);
            let misses = 4096u64;
            for k in 0..misses {
                let p = 0x2_0000_0000 + k * 7 * ps;
                let mut i = home(p);
                let mut c = 1;
                while used[i] {
                    i = (i + 1) % SLOTS;
                    c += 1;
                }
                probes += c;
                worst = worst.max(c);
            }
            let mean = probes as f64 / misses as f64;
            assert!(
                mean < 12.0 && worst < 200,
                "ps {ps:#x}: mean {mean} worst {worst}"
            );
        }
    }

    /// `VMMATE_X86_UNTRACKED=1`: a translated page left without a slot is counted and
    /// named, here the two ways a protection can leave one: the page's probe window is full, and
    /// the region found starts above the page (the page was unmapped). Holds [`WRITER`] across the
    /// full window, as `probe_window_is_bounded` does, so no other test's insert sees it.
    #[test]
    fn untracked_pages_are_named() {
        let _t = table_turn();
        let was = WHY_ON.swap(true, Ordering::Relaxed);
        let ps = page_size();
        let o = register().unwrap();
        let mut idx = AliasIndex::default();
        let before = |w: Why| WHY[w as usize].load(Ordering::Relaxed);
        let (full0, above0) = (before(Why::TableFull), before(Why::RegionAbove));
        // a page whose region starts above it: two pages mapped, the first unmapped again, far
        // from where mmap places mappings (Linux puts the next one right below the lowest: a
        // mapping of a test running beside this one could take the hole before the protection,
        // and the page was tracked)
        let at = 0x7a20_0000_0000u64;
        // SAFETY: a fresh anonymous mapping of our own; the address is a hint, checked below.
        let m = unsafe {
            libc::mmap(
                at as *mut libc::c_void,
                2 * ps as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        } as u64;
        assert_eq!(m, at, "the hint was not taken");
        // SAFETY: the first page of our own fresh mapping.
        let gone = unsafe { libc::munmap(m as *mut libc::c_void, ps as usize) };
        assert_eq!(gone, 0);
        {
            let _w = writer();
            protect_page(o, &mut idx, m, ps);
        }
        assert!(!tracked(m));
        assert_eq!(before(Why::RegionAbove), above0 + 1);
        let w = why(m + 0xf8);
        assert!(
            w.starts_with("untracked: region above the page (slot before: none)"),
            "{w}"
        );
        // a page whose probe window is full
        let absent = 0x7a40_0000_0000u64;
        let h = home(absent);
        {
            let _w = writer();
            let mut filled = Vec::new();
            for k in 0..MAX_PROBE {
                let i = (h + k) % SLOTS;
                if matches!(KEYS[i].load(Ordering::Acquire), 0 | TOMB) {
                    KEYS[i].store(0x7b40_0000_0000 + k as u64 * ps, Ordering::Release);
                    filled.push(i);
                }
            }
            protect_page(o, &mut idx, absent, ps);
            assert!(!tracked(absent));
            for i in filled {
                remove_slot(i);
            }
        }
        assert_eq!(before(Why::TableFull), full0 + 1);
        let w = why(absent);
        assert!(
            w.starts_with("untracked: table full (slot before: none)"),
            "{w}"
        );
        assert_eq!(
            why(absent + 16 * ps),
            "untracked: never protected (no slot, no event recorded)"
        );
        assert!(why_summary().contains(" table full "), "{}", why_summary());
        // SAFETY: the second page of the mapping above.
        unsafe { libc::munmap((m + ps) as *mut libc::c_void, ps as usize) };
        forget_owner(o);
        WHY_ON.store(was, Ordering::Relaxed);
    }

    /// A full probe window: an insert is refused (with the whole table full, it and every lookup
    /// of an absent page walked all of it: 10.33); the keys in the window are still
    /// found, and a tombstone there is reused. The table is process-global: pages far above any
    /// real mapping, in a window that holds no key (with the slot after it) when the test takes
    /// the writer lock, and it leaves the window empty again. A far address alone was not enough:
    /// its home is a hash, and a page another test's translator kept tracked could live in the
    /// window, so the trim at the end stopped at that key (slot 0 left a tombstone, FLK2).
    #[test]
    fn probe_window_is_bounded() {
        let _t = table_turn();
        let _w = writer();
        let ps = 0x4000u64;
        let h = (0x7a00_0000_0000u64 / ps..)
            .map(|n| home(n * ps))
            .find(|&h| (0..=MAX_PROBE).all(|k| KEYS[(h + k) % SLOTS].load(Ordering::Acquire) == 0))
            .unwrap();
        // three real pages that share the home, then filler keys up to the window's end
        let mut same = (0x7a00_0000_0000u64 / ps..)
            .map(|n| n * ps)
            .filter(|&p| home(p) == h);
        let pages: Vec<u64> = same.by_ref().take(3).collect();
        let absent = same.next().unwrap();
        let slots: Vec<usize> = pages
            .iter()
            .map(|&p| {
                let i = insert(p).expect("room in the window");
                KEYS[i].store(p, Ordering::Release);
                i
            })
            .collect();
        assert!(REACH.load(Ordering::Acquire) >= 3);
        let mut filled = Vec::new();
        for k in 0..MAX_PROBE {
            let i = (h + k) % SLOTS;
            if KEYS[i].load(Ordering::Acquire) == 0 {
                KEYS[i].store(0x7b00_0000_0000 + k as u64 * ps, Ordering::Release);
                filled.push(i);
            }
        }
        assert_eq!(insert(absent), None, "a full window refuses the insert");
        assert_eq!(find(absent), None);
        for (&p, &i) in pages.iter().zip(&slots) {
            assert_eq!(find(p), Some(i));
        }
        remove_slot(slots[1]);
        assert_eq!(
            insert(absent),
            Some(slots[1]),
            "a tombstone in the window is reused"
        );
        for i in slots.into_iter().chain(filled) {
            remove_slot(i);
        }
        // the run ends in the empty slot after the window: its tombstones are trimmed back to
        // empty
        for k in 0..MAX_PROBE {
            assert_eq!(KEYS[(h + k) % SLOTS].load(Ordering::Acquire), 0, "slot {k}");
        }
    }

    /// Two translators (a WoW64 process's x86-64 and i386 ones), each under its own lock only,
    /// protect pages whose homes share one probe window at the same time: every page ends in a
    /// slot of its own (none lost, none sharing one), and the slots go again with their owners.
    /// Before the writer lock both could pick the same free slot and the later key store won
    /// (x86-emulator.md 10.33 "Open"): the other page stayed read-only and untracked.
    #[test]
    fn two_writers_keep_every_page() {
        let _t = table_turn();
        let ps = page_size();
        // two private mappings, never touched (the pages are only made read-only and back)
        let len = (16384 * ps) as usize;
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let maps = [
            map(len, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1),
            map(len, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1),
        ];
        // a window of 48 home slots both mappings have pages in: up to 24 pages of each
        let h0 = home(maps[0] + 1000 * ps);
        let pick = |m: u64| -> Vec<u64> {
            (0..len as u64 / ps)
                .map(|k| m + k * ps)
                .filter(|&p| (home(p) + SLOTS - h0) % SLOTS < 48)
                .take(24)
                .collect()
        };
        let sets = [pick(maps[0]), pick(maps[1])];
        assert!(sets[0].len() >= 8 && sets[1].len() >= 8, "{sets:?}");
        for round in 0..40 {
            // owners: registered, never published (nothing writes these pages)
            let owners = [register().unwrap(), register().unwrap()];
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|sc| {
                for (set, &owner) in sets.iter().zip(&owners) {
                    let barrier = &barrier;
                    sc.spawn(move || {
                        let mut idx = AliasIndex::default();
                        barrier.wait();
                        for &p in set {
                            protect_range(owner, &mut idx, p, p + 1);
                        }
                    });
                }
            });
            let mut seen = std::collections::HashSet::new();
            for (set, &owner) in sets.iter().zip(&owners) {
                for &p in set {
                    let i = find(p).unwrap_or_else(|| panic!("round {round}: {p:#x} lost"));
                    assert_eq!(KEYS[i].load(Ordering::Acquire), p);
                    assert!(seen.insert(i), "round {round}: slot {i} twice");
                    assert_eq!(STATE[i].load(Ordering::Acquire) & 0xff, PROTECTED);
                    assert_eq!(MASK[i].load(Ordering::Acquire), owner.bit());
                    assert_eq!(host_prot(p), Some(libc::PROT_READ));
                }
            }
            for &owner in &owners {
                forget_owner(owner);
            }
            for set in &sets {
                for &p in set {
                    assert_eq!(find(p), None, "round {round}: {p:#x} kept");
                    assert_eq!(host_prot(p), Some(rw));
                }
            }
        }
        for m in maps {
            // SAFETY: our own mappings.
            unsafe { libc::munmap(m as *mut _, len) };
        }
    }

    /// One page tracked by two translators: both are owners; when one goes, the page stays
    /// read-only and tracked for the other (before, the slot had one owner, and that one's drop
    /// gave the page its write access back while the other still ran code from it); when the
    /// last goes, the protection comes back.
    #[test]
    fn a_page_keeps_every_owner() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        let (a, b) = (register().unwrap(), register().unwrap());
        let (mut ia, mut ib) = (AliasIndex::default(), AliasIndex::default());
        protect_range(a, &mut ia, m, m + 1);
        protect_range(b, &mut ib, m + 8, m + 9);
        let i = find(m).expect("tracked");
        assert_eq!(MASK[i].load(Ordering::Acquire), a.bit() | b.bit());
        assert_eq!(STATE[i].load(Ordering::Acquire) & 0xff, PROTECTED);
        forget_owner(a);
        assert_eq!(find(m), Some(i), "the other owner's page went");
        assert_eq!(MASK[i].load(Ordering::Acquire), b.bit());
        assert_eq!(host_prot(m), Some(libc::PROT_READ));
        forget_owner(b);
        assert_eq!(find(m), None);
        assert_eq!(host_prot(m), Some(rw));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, ps as usize) };
    }

    /// emu-11: a commit over translated code (Wine applies the protection again: the page is
    /// writable while its slot still says PROTECTED, and no write faults any more) is a range
    /// that may matter (`commit_may_matter`, the PE side's NotifyMemoryAlloc flush); the flush
    /// it leads to (`forget`) stops claiming the page, and the next translation there protects it
    /// again. A commit elsewhere holds no tracked page.
    #[test]
    fn a_commit_over_tracked_code_is_seen() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(2 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        protect_range(a, &mut ia, m, m + 1);
        let i = find(m).expect("tracked");
        assert_eq!(STATE[i].load(Ordering::Acquire) & 0xff, PROTECTED);
        assert_eq!(host_prot(m), Some(libc::PROT_READ));
        // Wine's commit of the committed page (set_protection -> mprotect_range)
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, rw) };
        assert!(holds_code(m, m + ps) && commit_may_matter(m, ps));
        assert!(
            !holds_code(m + ps, m + 2 * ps),
            "the neighbour holds no code"
        );
        let _ = forget(Some(a), 0, false, m, ps);
        assert_eq!(
            find(m).map_or(0, |i| STATE[i].load(Ordering::Acquire) & 0xff),
            0,
            "a page written behind the table is no longer claimed"
        );
        protect_range(a, &mut ia, m, m + 1);
        assert_eq!(host_prot(m), Some(libc::PROT_READ), "protected again");
        forget_owner(a);
        assert_eq!(host_prot(m), Some(rw));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 2 * ps as usize) };
    }

    /// An instruction-cache flush of a part of a read-only code page (CoreCLR
    /// flushes each method it compiles) keeps the page tracked while the host page has no
    /// write access: the page's other blocks stay, so a writable view mapped later is still
    /// checked against it ([`is_code_page`]) and a commit over it still matters; nothing is
    /// reported for the caller to drop, and the other owner is not told. A part-page
    /// notification that finds the page writable resets the slot and reports the page, whose
    /// other blocks then go; a range over the whole page resets it as before. (A part of a
    /// 4 KiB host page here; on a 16 KiB host also whole 4 KiB pages.)
    #[test]
    fn a_flush_of_a_part_of_a_read_only_page_keeps_it_tracked() {
        let _t = table_turn();
        let ps = page_size();
        let m = map(
            2 * ps as usize,
            libc::PROT_READ | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
        );
        let (a, b) = (register().unwrap(), register().unwrap());
        let (mut ia, mut ib) = (AliasIndex::default(), AliasIndex::default());
        protect_range(a, &mut ia, m, m + 1);
        protect_range(b, &mut ib, m, m + 1);
        let i = find(m).expect("tracked");
        let kind = || STATE[i].load(Ordering::Acquire) & 0xff;
        assert_eq!(kind(), READ_ONLY);
        // a method at the page's start, in its middle, at its end, and one that runs into the
        // next page
        for (lo, len) in [
            (m, 0x40),
            (m + 0x800, 0x100),
            (m + ps - 0x10, 0x10),
            (m + ps - 8, 16),
        ] {
            let (lost, told, reset) = forget(Some(a), 0, false, lo, len);
            assert!(lost.is_empty() && !told && reset.is_empty(), "{lo:#x}");
            assert_eq!(kind(), READ_ONLY, "{lo:#x} +{len:#x}");
        }
        // (also under another protection without write access: a neighbouring 4 KiB page's
        // change that leaves the host page read-only)
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, libc::PROT_READ) };
        let (_, told, reset) = forget(Some(a), 0, false, m + 0x800, 0x100);
        assert!(!told && reset.is_empty() && kind() == READ_ONLY);
        assert!(is_code_page(m) && commit_may_matter(m + 0x800, 1) && !cross_pending(b));
        // the same notification after the page was made writable
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, libc::PROT_READ | libc::PROT_WRITE) };
        let (_, told, reset) = forget(Some(a), 0, false, m + 0x800, 0x100);
        assert!(told, "the other owner's code there goes too");
        assert_eq!(reset, vec![m], "the page's other blocks go");
        assert_eq!(kind(), 0);
        assert_eq!(take_cross(b), vec![Cross::Page(m)]);
        // tracked again by the next translation; a flush of the whole page resets it
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, libc::PROT_READ) };
        protect_range(a, &mut ia, m, m + 1);
        assert_eq!(kind(), READ_ONLY);
        let _ = forget(Some(a), 0, false, m, ps);
        assert_eq!(kind(), 0, "wholly covered: no block left, no slot kind");
        forget_owner(a);
        forget_owner(b);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 2 * ps as usize) };
    }

    /// A given-up slot lives as long as its page. A notification that finds the
    /// page as it was given up (an instruction-cache flush of a part or all of it, the
    /// notification before an unmap) keeps the slot; one that finds another protection, or no
    /// memory, removes it, reports the page (its blocks go) and tells the other owner. The page
    /// is read-write, as Wine leaves writable code on a macOS host (no W+X there).
    #[test]
    fn a_given_up_slot_goes_with_its_memory() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(2 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        let (a, b) = (register().unwrap(), register().unwrap());
        let (mut ia, mut ib) = (AliasIndex::default(), AliasIndex::default());
        // the slot as the write fault that gives a page up leaves it: writable again, the
        // protection it got back remembered
        let give_up = |ia: &mut AliasIndex, ib: &mut AliasIndex| {
            protect_range(a, ia, m, m + 1);
            protect_range(b, ib, m, m + 1);
            let i = find(m).expect("tracked");
            let st = STATE[i].load(Ordering::Acquire);
            assert_eq!(st & 0xffff, (rw as u32) << 8 | PROTECTED);
            let _w = writer();
            STATE[i].store(
                WRITTEN | MAX_FAULTS << COUNT | st & 0xff00 | GIVEN_UP,
                Ordering::Release,
            );
            // SAFETY: our own mapping.
            unsafe { libc::mprotect(m as *mut _, ps as usize, rw) };
        };
        give_up(&mut ia, &mut ib);
        // (a flush of the whole process is not tried here: it walks every slot of the
        // process-wide table, other tests' pages too; tests/btcpu.rs covers it)
        for (lo, len) in [(m + 0x100, 7), (m, ps), (m, 2 * ps)] {
            let (lost, told, reset) = forget(Some(a), 0, false, lo, len);
            assert!(lost.is_empty() && !told && reset.is_empty(), "{lo:#x}");
            assert!(given_up(m), "{lo:#x} +{len:#x}: {}", audit(m));
        }
        // a protection change, notified for a part of the page
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, libc::PROT_READ) };
        let (lost, told, reset) = forget(Some(a), 0, false, m + 0x800, 0x100);
        assert!(
            lost.is_empty() && told,
            "the other owner's code there goes too"
        );
        assert_eq!(reset, vec![m], "the page's blocks go");
        assert_eq!(find(m), None, "{}", audit(m));
        assert_eq!(take_cross(b), vec![Cross::Page(m)]);
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, ps as usize, rw) };
        // freed: the notification finds no memory there
        give_up(&mut ia, &mut ib);
        // SAFETY: the first page of our own mapping.
        unsafe { libc::munmap(m as *mut _, ps as usize) };
        let (_, told, reset) = forget(Some(a), 0, false, m, ps);
        assert!(
            told && reset == vec![m] && find(m).is_none(),
            "{}",
            audit(m)
        );
        assert_eq!(take_cross(b), vec![Cross::Page(m)]);
        forget_owner(a);
        forget_owner(b);
        // SAFETY: the second page of the mapping above.
        unsafe { libc::munmap((m + ps) as *mut _, ps as usize) };
    }

    /// A page given up before any block of its own was published (its faults
    /// dropped other pages' blocks, whose look-ahead read it) starts again when one is: the
    /// slot loses its kind and its count, and the caller's protect tracks the page. A page
    /// that held code of its own when it was given up stays given up. A block that came back
    /// the same marks the page too, and notes no new code.
    #[test]
    fn a_page_given_up_before_its_own_code_starts_again() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(2 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        note_translation(m, false);
        assert_eq!(find(m), None, "no slot: nothing to note");
        // (the look-ahead's protect of a page it reads)
        protect_range(a, &mut ia, m, m + 2 * ps);
        let i = find(m).expect("tracked");
        let st = || STATE[i].load(Ordering::Acquire);
        assert_eq!(st() & (OWN | CHANGED | 0xff), PROTECTED);
        // the slot as the write fault that gives a page up leaves it
        let give_up = || {
            let _w = writer();
            STATE[i].store(
                WRITTEN | st() & OWN | MAX_FAULTS << COUNT | (rw as u32) << 8 | GIVEN_UP,
                Ordering::Release,
            );
            // SAFETY: our own mapping.
            unsafe { libc::mprotect(m as *mut _, ps as usize, rw) };
        };
        give_up();
        assert!(audit(m).contains(" given-up ") && audit(m).contains(" faults 64 "));
        let undone = GIVE_UPS_UNDONE.load(Ordering::Relaxed);
        note_translation(m + 0x40, false);
        assert_eq!(st(), WRITTEN | OWN, "{}", audit(m));
        assert_eq!(GIVE_UPS_UNDONE.load(Ordering::Relaxed), undone + 1);
        protect_range(a, &mut ia, m, m + 1);
        assert_eq!(st() & (OWN | 0xff), OWN | PROTECTED);
        assert_eq!(host_prot(m), Some(libc::PROT_READ), "write-protected again");
        // given up again, now with code of its own: for good
        give_up();
        assert!(audit(m).contains(" faults 64 "), "{}", audit(m));
        note_translation(m + 0x80, false);
        note_translation(m + 0x40, true);
        assert!(given_up(m), "{}", audit(m));
        assert_eq!(GIVE_UPS_UNDONE.load(Ordering::Relaxed), undone + 1);
        // a block that came back the same: the page holds code of its own, nothing new
        let j = find(m + ps).expect("tracked");
        note_translation(m + ps + 8, true);
        assert_eq!(STATE[j].load(Ordering::Acquire) & (OWN | CHANGED), OWN);
        note_translation(m + ps + 8, false);
        assert_eq!(
            STATE[j].load(Ordering::Acquire) & (OWN | CHANGED),
            OWN | CHANGED
        );
        forget_owner(a);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 2 * ps as usize) };
    }

    /// emu-12: Wine gives a tracked code page its write access back (a commit of committed
    /// memory, from any thread or process: the engine's host hook) and the page is
    /// write-protected again at once, still tracked, with Wine's protection as the one to
    /// restore; a page translated while read-only that Wine makes writable becomes PROTECTED the
    /// same way. A range of untracked pages needs nothing; an alias page or busy table asks for
    /// the deferred invalidation. Contents changes (reset, decommit, unmap) matter also for a
    /// given-up page, protection changes do not.
    #[test]
    fn a_page_made_writable_behind_us_is_protected_again() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(3 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        // SAFETY: our own mapping.
        unsafe { libc::mprotect((m + ps) as *mut _, ps as usize, libc::PROT_READ) };
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        protect_range(a, &mut ia, m, m + 2 * ps);
        let i = find(m).expect("tracked");
        let j = find(m + ps).expect("tracked");
        assert_eq!(STATE[j].load(Ordering::Acquire) & 0xff, READ_ONLY);
        assert!(!host_change_matters(m + 2 * ps, m + 3 * ps, true));
        assert!(
            !host_writable(m + 2 * ps, m + 3 * ps),
            "nothing tracked there"
        );
        // Wine's commit of both pages (set_protection -> mprotect_range), then its host hook
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(m as *mut _, 2 * ps as usize, rw) };
        assert!(host_change_matters(m, m + 2 * ps, false));
        assert!(
            unbusy(&REPROTECT_BUSY, || host_writable(m, m + 2 * ps)),
            "both handled at once; writable for a moment: their translations go too"
        );
        assert_eq!(host_prot(m), Some(libc::PROT_READ), "write-protected again");
        assert_eq!(host_prot(m + ps), Some(libc::PROT_READ));
        for (k, page) in [(i, m), (j, m + ps)] {
            let st = STATE[k].load(Ordering::Acquire);
            assert_eq!(KEYS[k].load(Ordering::Acquire), page);
            assert_eq!(st & 0xff, PROTECTED);
            assert_eq!(((st >> 8) & 0xff) as i32, rw, "Wine's protection kept");
        }
        // an instruction-cache flush keeps tracking a page still read-only by us
        let _ = forget(Some(a), 0, false, m, 2 * ps);
        assert_eq!(
            STATE[i].load(Ordering::Acquire) & 0xff,
            PROTECTED,
            "a flush keeps a page still read-only by us"
        );
        // a given-up page: only contents changes matter
        let st = STATE[i].load(Ordering::Acquire);
        STATE[i].store(st & !0xff | GIVEN_UP, Ordering::Release);
        STATE[j].store(0, Ordering::Release);
        assert!(!host_change_matters(m, m + 2 * ps, false));
        assert!(host_change_matters(m, m + 2 * ps, true));
        // a busy table: the deferred way
        STATE[i].store(st, Ordering::Release);
        {
            let _w = writer();
            assert!(host_writable(m, m + ps), "WRITER busy: deferred");
        }
        forget_owner(a);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 3 * ps as usize) };
    }

    /// Under Wine's virtual mutex the filter and host_writable never wait for a busy
    /// table (the deferred way at once, counted); host_prepare, before the mutex, waits for it
    /// holding nothing (another thread can take it the moment it is free) and returns at once on
    /// an untracked range or when this thread is the holder.
    #[test]
    fn the_hook_never_waits_under_the_mutex_and_prepare_holds_nothing() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(2 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        protect_range(a, &mut ia, m, m + ps);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _w = writer();
            held_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));
        });
        held_rx.recv().unwrap();
        let (busy, rbusy) = (
            FILTER_BUSY.load(Ordering::Relaxed),
            REPROTECT_BUSY.load(Ordering::Relaxed),
        );
        let t0 = std::time::Instant::now();
        assert_eq!(
            host_filter_begin(m, m + 2 * ps),
            FILTER_OFF,
            "busy: no filter"
        );
        assert!(host_writable(m, m + 2 * ps), "busy: deferred");
        let took = t0.elapsed();
        assert!(
            took < std::time::Duration::from_millis(25),
            "no 50 ms wait under the mutex: {took:?}"
        );
        assert!(FILTER_BUSY.load(Ordering::Relaxed) > busy);
        assert!(REPROTECT_BUSY.load(Ordering::Relaxed) > rbusy);
        let (calls, waits) = (
            PREP_CALLS.load(Ordering::Relaxed),
            PREP_WAITS.load(Ordering::Relaxed),
        );
        host_prepare(m + ps, m + 2 * ps);
        assert_eq!(
            PREP_CALLS.load(Ordering::Relaxed),
            calls,
            "untracked: no wait"
        );
        go_tx.send(()).unwrap();
        host_prepare(m, m + 2 * ps);
        assert!(
            PREP_WAITS.load(Ordering::Relaxed) > waits,
            "waited for the holder"
        );
        holder.join().unwrap();
        assert!(WRITER.try_lock().is_ok(), "prepare holds nothing");
        {
            let _w = writer();
            let calls = PREP_CALLS.load(Ordering::Relaxed);
            host_prepare(m, m + 2 * ps);
            assert_eq!(
                PREP_CALLS.load(Ordering::Relaxed),
                calls,
                "never for itself"
            );
        }
        // the fallback heals: the slot of the page host_writable re-protected stays tracked, and a
        // translation's protect_range keeps it write-protected
        protect_range(a, &mut ia, m, m + ps);
        assert!(find(m).is_some(), "still tracked after the fallback");
        assert_eq!(
            region_at(m).unwrap().prot & libc::PROT_WRITE,
            0,
            "write-protected again"
        );
        forget_owner(a);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 2 * ps as usize) };
    }

    /// emu-12b: Wine's protection change goes through the filter before it is applied: a range
    /// with tracked pages holds the table, a tracked page asked for write access gets it
    /// without, with Wine's protection kept as the one to restore (a READ_ONLY page becomes
    /// PROTECTED), other pages and protections pass unchanged; nothing tracked: no filter; a
    /// busy table: no filter (the closing host_writable takes over).
    #[test]
    fn the_filter_keeps_code_pages_write_protected() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let m = map(3 * ps as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        // SAFETY: our own mapping.
        unsafe { libc::mprotect((m + ps) as *mut _, ps as usize, libc::PROT_READ) };
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        protect_range(a, &mut ia, m, m + 2 * ps);
        let i = find(m).expect("tracked");
        let j = find(m + ps).expect("tracked");
        assert_eq!(host_filter_begin(m + 2 * ps, m + 3 * ps), FILTER_OFF);
        {
            let _w = writer();
            assert_eq!(host_filter_begin(m, m + 3 * ps), FILTER_OFF, "busy");
        }
        let r = unbusy(&FILTER_BUSY, || host_filter_begin(m, m + 3 * ps));
        // (the writer lock is held until host_filter_end: a failed assertion before it must not
        // leave it held, or every later test that takes it waits for ever)
        struct End(bool);
        impl Drop for End {
            fn drop(&mut self) {
                if self.0 {
                    host_filter_end();
                }
            }
        }
        let end = End(r != FILTER_OFF);
        assert_eq!(r, FILTER_PAGES);
        assert!(
            matches!(WRITER.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
            "held until the end"
        );
        let rx = libc::PROT_READ | libc::PROT_EXEC;
        assert_eq!(host_filter_page(m, rw), libc::PROT_READ);
        assert_eq!(host_filter_page(m + ps, rw), libc::PROT_READ);
        assert_eq!(host_filter_page(m + 2 * ps, rw), rw, "untracked");
        assert_eq!(host_filter_page(m, rx), rx, "no write access asked");
        drop(end);
        drop(writer()); // (released: would wait forever otherwise)
        for k in [i, j] {
            let st = STATE[k].load(Ordering::Acquire);
            assert_eq!(st & 0xff, PROTECTED);
            assert_eq!(
                ((st >> 8) & 0xff) as i32,
                rw,
                "Wine's protection to restore"
            );
        }
        forget_owner(a);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 3 * ps as usize) };
    }

    /// A page one translator stops tracking (here: read-only code it flushed, whose protection
    /// may have changed) is posted to the other owner, which drops its code there at its next
    /// run-loop pass; nothing is posted to the forgetting translator itself or to `quiet` ones.
    #[test]
    fn forget_tells_the_other_owner() {
        let _t = table_turn();
        let ps = page_size();
        let m = map(
            ps as usize,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
        );
        let (a, b) = (register().unwrap(), register().unwrap());
        let (mut ia, mut ib) = (AliasIndex::default(), AliasIndex::default());
        protect_range(a, &mut ia, m, m + 1);
        protect_range(b, &mut ib, m, m + 1);
        let i = find(m).expect("tracked");
        assert_eq!(STATE[i].load(Ordering::Acquire) & 0xff, READ_ONLY);
        // a write fault's own drops: every owner is handled there, nothing is posted
        let (_, told, _) = forget(Some(a), a.bit() | b.bit(), false, m, ps);
        assert!(!told && !cross_pending(a) && !cross_pending(b));
        protect_range(a, &mut ia, m, m + 1);
        let (_, told, _) = forget(Some(a), 0, false, m, ps);
        assert!(told);
        assert!(!cross_pending(a));
        assert!(cross_pending(b));
        assert_eq!(take_cross(b), vec![Cross::Page(m)]);
        assert!(!cross_pending(b));
        assert_eq!(take_cross(b), vec![]);
        // more than PEND_N pages: everything goes
        for k in 0..PEND_N as u64 + 1 {
            post(b.bit(), Cross::Page(m + (k + 1) * ps));
        }
        assert_eq!(take_cross(b), vec![Cross::All]);
        forget_owner(a);
        forget_owner(b);
        assert_eq!(find(m), None);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, ps as usize) };
    }

    /// forget_owner unpublishes the translator at once and returns only after every fault
    /// handler that may still use it (its hazard count) is done: the translator is freed after.
    #[test]
    fn forget_owner_waits_for_handlers() {
        let _t = table_turn();
        let o = register().unwrap();
        publish(o, 0x10 as *const SharedJit);
        // a handler in the middle of a fault (lock_owners raised the count, read the pointer)
        ACTIVE[o.idx()].fetch_add(1, Ordering::SeqCst);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                forget_owner(o);
                done.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(REG[o.idx()].load(Ordering::SeqCst).is_null());
            assert!(
                !done.load(Ordering::SeqCst),
                "returned while a handler used it"
            );
            assert_ne!(CLAIMED.load(Ordering::SeqCst) & o.bit(), 0);
            ACTIVE[o.idx()].fetch_sub(1, Ordering::SeqCst);
        });
        assert!(done.load(Ordering::SeqCst));
    }

    thread_local! {
        /// Run by [`decide`] before each second look (a table change between two looks).
        pub(super) static RELOOK_HOOK: std::cell::Cell<Option<fn(u64)>> =
            const { std::cell::Cell::new(None) };
        /// Stale retries this thread spent ([`RETRY_COUNT`] is shared by every test thread).
        pub(super) static RETRIES_SPENT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// Short and full region queries this thread made ([`region_query`]).
        pub(super) static REGION_QUERIES: std::cell::Cell<(u32, u32)> =
            const { std::cell::Cell::new((0, 0)) };
    }

    /// FX1 (smc_owners exit 138): a write fault that saw its page untracked and read-only while
    /// a [`WRITER`] section ended (one translator's drop, the next one's protection) looks again
    /// and finds the page writable now: retried, not passed on (no engine here: passed on, the
    /// process dies of SIGBUS).
    #[test]
    fn a_not_ours_verdict_across_a_table_change_looks_again() {
        let _t = table_turn();
        let ps = page_size() as usize;
        let m = map(ps, libc::PROT_READ, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        USED.store(true, Ordering::Release);
        retry_reset(m);
        let seen = SECTIONS.load(Ordering::SeqCst);
        drop(writer());
        RELOOK_HOOK.with(|h| {
            h.set(Some(|page| {
                // SAFETY: the test's own page (the drop that gives its write access back)
                unsafe {
                    libc::mprotect(
                        page as *mut _,
                        page_size() as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                    )
                };
            }))
        });
        // SAFETY: no signal context is needed for an untracked page.
        let got = unsafe { decide(m, true, seen) };
        RELOOK_HOOK.with(|h| h.set(None));
        assert!(got, "the second look sees the page writable");
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, ps) };
    }

    /// A genuine write fault on an untracked read-only page that lands during
    /// a table change still goes to Wine, and takes nothing from the stale-retry budget.
    #[test]
    fn a_genuine_fault_during_a_table_change_costs_no_retry() {
        let _t = table_turn();
        let ps = page_size() as usize;
        let m = map(ps, libc::PROT_READ, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        USED.store(true, Ordering::Release);
        retry_reset(m);
        let seen = SECTIONS.load(Ordering::SeqCst);
        drop(writer());
        RETRIES_SPENT.with(|n| n.set(0));
        // SAFETY: as above.
        assert!(!unsafe { decide(m, true, seen) });
        assert_eq!(RETRIES_SPENT.with(|n| n.get()), 0);
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, ps) };
    }

    /// Private anonymous memory is answered by the short query alone (no object id); two
    /// MAP_SHARED views of one file are shared with the same full object id, a third file's view
    /// with another; the answers cover the right entries.
    #[cfg(target_os = "macos")]
    #[test]
    fn region_at_short_and_full() {
        let len = 4 << 20;
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let anon = map(len, rw, libc::MAP_PRIVATE | libc::MAP_ANON, -1);
        // SAFETY: inside the mapping.
        unsafe { std::ptr::write_volatile(anon as *mut u8, 1) };
        let r = region_at(anon).expect("anon entry");
        assert!(r.start <= anon && r.end >= anon + len as u64, "{r:?}");
        assert!(
            !r.shared && r.obj == 0 && r.prot & libc::PROT_WRITE != 0,
            "{r:?}"
        );

        let file = |n: usize| {
            let p = std::env::temp_dir().join(format!("smc-region-{}-{n}", std::process::id()));
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let _ = std::fs::remove_file(&p);
            f.set_len(1 << 20).unwrap();
            f
        };
        use std::os::fd::AsRawFd;
        let (f1, f2) = (file(1), file(2));
        let a = map(1 << 20, rw, libc::MAP_SHARED, f1.as_raw_fd());
        let b = map(1 << 20, libc::PROT_READ, libc::MAP_SHARED, f1.as_raw_fd());
        let c = map(1 << 20, rw, libc::MAP_SHARED, f2.as_raw_fd());
        // SAFETY: inside the mappings.
        unsafe {
            std::ptr::write_volatile(a as *mut u8, 1);
            std::ptr::read_volatile(b as *const u8);
            std::ptr::write_volatile(c as *mut u8, 1);
        }
        let (ra, rb, rc) = (
            region_at(a).unwrap(),
            region_at(b).unwrap(),
            region_at(c).unwrap(),
        );
        assert!(ra.shared && rb.shared, "{ra:?} {rb:?}");
        assert!(ra.obj != 0 && ra.obj == rb.obj, "{ra:?} {rb:?}");
        // (one writable view of a file: short SM_PRIVATE with an external pager, then the full query)
        assert!(
            rc.shared && rc.obj != 0 && rc.obj != ra.obj,
            "{ra:?} {rc:?}"
        );
        assert_eq!((ra.start, rb.start, ra.off_of(a + 0x5000)), (a, b, 0x5000));
        assert_eq!(rb.prot & libc::PROT_WRITE, 0);
        // (the short answer's object id is the low half of the full one: given_up_here)
        for (p, r) in [(a, ra), (b, rb), (c, rc)] {
            assert_eq!(region_query(p, Flavor::Short).unwrap().2[10], r.obj as u32);
        }
        // SAFETY: our own mappings.
        unsafe {
            libc::munmap(anon as *mut _, len);
            libc::munmap(a as *mut _, 1 << 20);
            libc::munmap(b as *mut _, 1 << 20);
            libc::munmap(c as *mut _, 1 << 20);
        }
    }

    /// A notification over given-up pages of shared memory (.NET's double-mapped code
    /// heap flushes per method) asks the host once per entry and never walks it (the full
    /// query): the pages are kept while their memory is the same, and go once a view of other
    /// memory is mapped there under the same protection; private given-up pages likewise.
    #[test]
    fn a_notification_over_given_up_pages_queries_each_entry_once() {
        let _t = table_turn();
        let ps = page_size();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let n = 4u64;
        let section = |k: usize| {
            let p = std::env::temp_dir().join(format!("smc-gu-{}-{k}", std::process::id()));
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let _ = std::fs::remove_file(&p);
            f.set_len(n * ps).unwrap();
            f
        };
        use std::os::fd::AsRawFd;
        let (f1, f2) = (section(1), section(2));
        let m = map((n * ps) as usize, rw, libc::MAP_SHARED, f1.as_raw_fd());
        let p = map(
            (n * ps) as usize,
            rw,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
        );
        let a = register().unwrap();
        let mut ia = AliasIndex::default();
        // every page given up as `resolve` leaves it: writable, its protection and memory saved
        let give_up = |ia: &mut AliasIndex, base: u64| {
            for k in 0..n {
                let page = base + k * ps;
                // SAFETY: inside our mapping.
                unsafe { std::ptr::write_volatile(page as *mut u8, 1) };
                protect_range(a, ia, page, page + 1);
                let i = find(page).expect("tracked");
                let r = region_at(page).unwrap();
                let _w = writer();
                AOBJ[i].store(r.obj, Ordering::Release);
                AOFF[i].store(
                    if r.obj != 0 { r.off_of(page) } else { 0 },
                    Ordering::Release,
                );
                STATE[i].store(
                    WRITTEN | MAX_FAULTS << COUNT | (rw as u32) << 8 | GIVEN_UP,
                    Ordering::Release,
                );
                // SAFETY: our own mapping.
                unsafe { libc::mprotect(page as *mut _, ps as usize, rw) };
            }
        };
        give_up(&mut ia, m);
        give_up(&mut ia, p);
        assert!(region_at(m).unwrap().obj != 0 && region_at(p).unwrap().obj == 0);
        let queries = || {
            let q = REGION_QUERIES.with(|n| n.get());
            REGION_QUERIES.with(|n| n.set((0, 0)));
            q
        };
        for base in [m, p] {
            let _ = queries();
            let (_, _, reset) = forget(Some(a), 0, false, base, n * ps);
            let q = queries();
            assert!(reset.is_empty(), "{base:#x}: {reset:x?} {}", audit(base));
            assert!((0..n).all(|k| given_up(base + k * ps)), "{}", audit(base));
            #[cfg(target_os = "macos")]
            assert_eq!(
                q,
                (1, 0),
                "{base:#x}: one short query for the entry, no full one"
            );
            let _ = q;
        }
        // another section's view where the shared pages were, and new private memory where the
        // private ones were: the same protection, other memory
        // SAFETY: replacing our own mappings.
        unsafe {
            libc::mmap(
                m as *mut _,
                (n * ps) as usize,
                rw,
                libc::MAP_SHARED | libc::MAP_FIXED,
                f2.as_raw_fd(),
                0,
            );
            libc::mmap(
                p as *mut _,
                (n * ps) as usize,
                rw,
                libc::MAP_SHARED | libc::MAP_FIXED,
                f1.as_raw_fd(),
                0,
            );
        }
        for base in [m, p] {
            let _ = queries();
            let (_, _, reset) = forget(Some(a), 0, false, base, n * ps);
            let q = queries();
            assert_eq!(reset.len() as u64, n, "{base:#x}: {}", audit(base));
            assert!(
                (0..n).all(|k| find(base + k * ps).is_none()),
                "{}",
                audit(base)
            );
            #[cfg(target_os = "macos")]
            assert_eq!(q.1, 0, "{base:#x}: no full query");
            let _ = q;
        }
        forget_owner(a);
        // SAFETY: our own mappings.
        unsafe {
            libc::munmap(m as *mut _, (n * ps) as usize);
            libc::munmap(p as *mut _, (n * ps) as usize);
        }
    }
}

/// [`host_region`] reports a mapping's span and maximum protection: the addr32 guard
/// (`jit::addr32_guard`) takes the loader's `VMM_A32GUARD` segment, one entry with maximum
/// protection none, as reserved.
#[cfg(all(test, target_os = "macos"))]
mod region_tests {
    use super::host_region;

    #[test]
    fn host_region_reports_the_maximum_protection() {
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_vm_protect(task: u32, addr: u64, size: u64, set_max: i32, prot: i32) -> i32;
        }
        const LEN: usize = 64 << 10;
        // SAFETY: a fresh anonymous mapping of our own, unmapped at the end.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let a = p as u64;
        let (start, end, prot, max) = host_region(a).expect("the mapping");
        assert!(start <= a && end >= a + LEN as u64);
        assert_eq!(prot, libc::PROT_READ | libc::PROT_WRITE);
        assert_ne!(max, 0);
        // SAFETY: our own task and mapping; the maximum protection drops to none for good.
        let kr = unsafe { mach_vm_protect(mach_task_self_, a, LEN as u64, 1, 0) };
        assert_eq!(kr, 0);
        let (start, end, prot, max) = host_region(a).expect("the mapping");
        assert!(start <= a && end >= a + LEN as u64);
        assert_eq!((prot, max), (0, 0));
        // SAFETY: the mapping above.
        unsafe { libc::munmap(p, LEN) };
    }
}
