//! The "untracked code" word (own runtime K5.9, docs/designs/k5-sections.md §21.9): what another
//! process's ntdll may assume about this process's translations after it wrote here.
//!
//! A remote `NtWriteVirtualMemory` that fully succeeds on its first Mach write touched no host
//! page we keep write-protected for self-modifying-code tracking ([`super::smc`]): such a page
//! fails the write. So the written bytes had no live translation, unless a translated page was
//! writable without being tracked, or a translated page was made writable by another process's
//! protection change whose invalidation is still queued ([`super::deferred`]). Engine patch
//! arm64/0019 asked after every such write whether the range was code (an APC into this
//! process, ~150 us) and if so bumped the PEB nonce and suspended and resumed us. The writer now
//! reads this word first (4 bytes through the task port it holds) and skips the code check and
//! the notice when it equals [`CLEAN`].
//!
//! The word is the 64-bit PEB's `SpareUlongs[2]` (offset 0x34c, next to 0019's nonce at 0x348;
//! Wine leaves both unused). The engine's ntdll.so hands us its address
//! (`vmm_peb_code_word`, engine lane patch K5.9) and stores [`CLEAN`] there itself only in
//! processes that run no x86 code. In an emulated process it stays 0 (the writer's slow path)
//! until [`attach`] stores [`CLEAN`] at the emulator's process init, before any translation, so
//! an emulator without this protocol (another emulator DLL, an older build) leaves it 0.
//!
//! Value: `CLEAN + DIRTY * untracked + queued`, in wrapping arithmetic:
//! - [`untracked`] (sticky, added once): a translated page left writable without tracking: given
//!   up after `MAX_FAULTS` ([`super::smc::GIVE_UPS`]), a full probe window
//!   ([`super::smc::TABLE_FULL`]), a full alias table ([`super::smc::ALIAS_FULL`]), a translator
//!   without a registry entry ([`super::smc::REGISTRY_FULL`]), tracking off
//!   (`VMMATE_X86_SMC=0`), a page whose region could not be read.
//! - queued: one per [`super::deferred::push`] whose range may hold tracked code
//!   ([`super::smc::holds_code`]: a page of it has a slot; pages translated without one made the
//!   word dirty already), added right after the push claimed its index and before the APC that
//!   pushed returns, and taken off by [`settled`] once a run loop applied every entry up to a head
//!   it read after counting, and kicked the threads out of generated code. Other pushes (a
//!   broker's VirtualAllocEx in a child, frees of data) leave the word clean: they cannot touch
//!   live translations. A child whose threads wait in native code drains nothing, so a counted
//!   push keeps its word dirty until one runs emulated code again (the slow path meanwhile).
//!
//! Ordering: every change is made before the state it reports exists (the store precedes the
//! `mprotect` that leaves a page writable, and the protection hook's push runs inside the APC,
//! before the remote `NtProtectVirtualMemory` returns to its caller), and the writer reads the
//! word after its own write completed. If the writer reads [`CLEAN`], every page its write
//! changed had no live translation then (or one that a translation in flight finds changed when
//! it rehashes its bytes after protecting them, `Jit::publish`), and later translations read the
//! new bytes. `VMMATE_X86_CODEWORD=0` never attaches (writers keep the code check).

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

/// The value that lets a writer skip its code check ("K59" and a zero count).
pub const CLEAN: u32 = 0x4b59_0000;
/// Added once by [`untracked`].
const DIRTY: u32 = 0x0001_0000;

static WORD: AtomicPtr<AtomicU32> = AtomicPtr::new(std::ptr::null_mut());
/// [`untracked`] happened (before [`attach`] too: then [`attach`] adds it).
static UNTRACKED: AtomicBool = AtomicBool::new(false);
/// Pushes counted while no word was attached (added at [`attach`]).
static EARLY: AtomicU32 = AtomicU32::new(0);

/// Find the word through the engine's ntdll.so and publish [`CLEAN`] (plus what happened
/// before) when it is still 0. Process init, before any translation; idempotent.
pub fn attach() {
    if !WORD.load(Ordering::Acquire).is_null()
        || std::env::var("VMMATE_X86_CODEWORD").as_deref() == Ok("0")
    {
        return;
    }
    let f = super::smc::ntdll_sym(c"vmm_peb_code_word");
    if f.is_null() {
        return;
    }
    // SAFETY: `uint32_t *vmm_peb_code_word(void)` (engine lane patch K5.9).
    let get: extern "C" fn() -> *mut u32 = unsafe { std::mem::transmute(f) };
    let p = get();
    if p.is_null() || !(p as usize).is_multiple_of(4) {
        return;
    }
    // SAFETY: the PEB is mapped for the life of the process; the word is only accessed
    // atomically by us (the writers read it with a Mach read).
    let w = unsafe { AtomicU32::from_ptr(p) };
    // (the hooks that queue invalidations are installed after this: EARLY is 0 in practice)
    let mut v = CLEAN.wrapping_add(EARLY.swap(0, Ordering::SeqCst));
    let dirty = UNTRACKED.load(Ordering::SeqCst);
    if dirty {
        v = v.wrapping_add(DIRTY);
    }
    if w.compare_exchange(0, v, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        WORD.store(w as *const AtomicU32 as *mut AtomicU32, Ordering::SeqCst);
        // an untracked() between the load above and the publish found no word: add it now (if
        // it came after the publish it added it too: twice DIRTY is just as far from CLEAN)
        if !dirty && UNTRACKED.load(Ordering::SeqCst) {
            w.fetch_add(DIRTY, Ordering::SeqCst);
        }
    }
}

fn word() -> Option<&'static AtomicU32> {
    let p = WORD.load(Ordering::Acquire);
    // SAFETY: set by `attach` from the PEB's address, mapped for the life of the process.
    (!p.is_null()).then(|| unsafe { &*p })
}

/// A translated page is (or is about to be) writable without write tracking: from now on every
/// remote write keeps its code check. Async-signal-safe (the fault handler's give-up).
pub fn untracked() {
    if UNTRACKED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(w) = word() {
        w.fetch_add(DIRTY, Ordering::SeqCst);
    }
}

/// Whether [`untracked`] happened (`VMMATE_X86_STATS`, tests).
pub fn is_untracked() -> bool {
    UNTRACKED.load(Ordering::Relaxed)
}

/// Queued invalidations that may cover tracked code, counted into the word ([`queued`]), and how
/// many of them were taken off again ([`settled`]).
static COUNTED: AtomicU32 = AtomicU32::new(0);
static SETTLED: AtomicU32 = AtomicU32::new(0);

/// A deferred invalidation was just queued (its index claimed, [`super::deferred::push`]) for a
/// range that may hold tracked code ([`super::smc::holds_code`]). Async-signal-safe.
pub(crate) fn queued() {
    COUNTED.fetch_add(1, Ordering::SeqCst);
    match word() {
        Some(w) => {
            w.fetch_add(1, Ordering::SeqCst);
        }
        None => {
            EARLY.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// For a drain: the queued count read before it reads the ring's head (every invalidation
/// counted in it claimed its index before that read: [`queued`] runs after the claim).
pub(crate) fn counted() -> u32 {
    COUNTED.load(Ordering::SeqCst)
}

/// A drain that applied every entry up to a head read after [`counted`] gave `upto`, and kicked
/// the threads out of generated code: those invalidations come off the word. Drains of the two
/// translators of a WoW64 process may overlap: each count comes off once.
pub(crate) fn settled(upto: u32) {
    let prev = SETTLED.fetch_max(upto, Ordering::SeqCst);
    // (wrapping: after 2^31 counted invalidations the comparison would turn: never in practice)
    let n = upto.wrapping_sub(prev);
    if n == 0 || n > i32::MAX as u32 {
        return;
    }
    match word() {
        Some(w) => {
            w.fetch_sub(n, Ordering::SeqCst);
        }
        None => {
            EARLY.fetch_sub(n, Ordering::SeqCst);
        }
    }
}

/// The word's current value (0: not attached), for `VMMATE_X86_STATS`.
pub fn value() -> u32 {
    word().map_or(0, |w| w.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arithmetic_comes_back_to_clean() {
        let w = AtomicU32::new(CLEAN);
        // a drain that applied an entry whose increment is still in flight
        w.fetch_sub(1, Ordering::SeqCst);
        assert_ne!(w.load(Ordering::SeqCst), CLEAN);
        w.fetch_add(1, Ordering::SeqCst);
        assert_eq!(w.load(Ordering::SeqCst), CLEAN);
        // dirty stays dirty whatever the count does
        w.fetch_add(DIRTY, Ordering::SeqCst);
        for n in [1u32, 5, 0x7fff, 0x1_0000] {
            w.fetch_add(n, Ordering::SeqCst);
            assert_ne!(w.load(Ordering::SeqCst), CLEAN);
            w.fetch_sub(n, Ordering::SeqCst);
            assert_ne!(w.load(Ordering::SeqCst), CLEAN);
        }
    }
}
