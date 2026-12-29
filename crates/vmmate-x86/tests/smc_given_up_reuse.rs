//! A given-up page must not stay given up for whatever is mapped at its address
//! next. A page whose writes kept missing its code (`smc::MAX_FAULTS` rounds) is left writable
//! and unwatched; its slot outlived the memory, so new code at the same address was never
//! tracked (`protect_page`), and a writable view of double-mapped code mapped there was never
//! write-protected (`protect_alias`). A notification that finds the page gone or with another
//! protection or memory than it was given up with (a free, an unmap, a protection change, a
//! view mapped there; not an instruction-cache flush) now removes the slot, and a view mapped
//! there takes it over. A given-up slot is told from what replaced it by its memory (object
//! and offset) as well as its protection: on a macOS host a writable code page and a writable
//! view are both read-write.
//!
//! What a Linux host shows: the slot's life over munmap, mprotect and a fixed mmap, with the
//! notifications called by hand in the order the engine sends them. Mac only: that Wine sends
//! them (NotifyMemoryFree after the free, the host hook's deferred invalidation after an
//! unmap), and the host protections Wine gives a writable code page and a .NET writable view.
//! Writable code is mapped read-write, as Wine leaves it on a macOS host (patches-arm64 0001
//! drops PROT_EXEC from W+X; anonymous W+X without MAP_JIT fails there); the Linux-only
//! variant of the view test gives the page up read-write-execute.
//! Its own test binary: smc and the fault handler are process-wide.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;
/// A method and a data word in one host page (at 4 KiB and at 16 KiB pages).
const CODE: u64 = 0x2100;
const DATA: u64 = 0x2800;
const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
#[cfg(not(target_os = "macos"))]
const RWX: i32 = RW | libc::PROT_EXEC;

/// The tests share the fault handler and the table: one at a time.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = TURN.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

/// `SIZE` bytes mapped with `prot`: anonymous memory (`fd` -1) or a shared view of `fd`, at
/// `at` (replacing nothing: the caller unmapped that range) or anywhere.
fn map(at: Option<u64>, prot: i32, fd: i32) -> u64 {
    let flags = if fd < 0 {
        libc::MAP_PRIVATE | libc::MAP_ANON
    } else {
        libc::MAP_SHARED
    } | if at.is_some() { libc::MAP_FIXED } else { 0 };
    let hint = at.map_or(std::ptr::null_mut(), |a| a as *mut libc::c_void);
    // SAFETY: a fresh mapping of our own; a fixed one goes where we just unmapped our own.
    let m = unsafe { libc::mmap(hint, SIZE, prot, flags, fd, 0) };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(m: u64) {
    // SAFETY: one of our own mappings.
    unsafe { libc::munmap(m as *mut libc::c_void, SIZE) };
}

/// `mov eax, v; nop; nop` at `at` (plain stores: each faults while its page is protected).
fn mov_eax(at: u64, v: u32) {
    let b = v.to_le_bytes();
    for (i, &c) in [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
        .iter()
        .enumerate()
    {
        // SAFETY: inside our writable mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our mappings, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[0] & 0xffff_ffff
}

fn given_up(addr: u64) -> bool {
    smc::audit(addr).contains(" given-up ")
}

/// Writable memory mapped with `prot` whose page of `CODE` (one method, returning 1) was given
/// up: data writes next to the method, each a fault that drops it, until the table stops watching.
fn a_given_up_page(j: &Arc<SharedJit>, th: &mut JitThread, prot: i32) -> u64 {
    let m = map(None, prot, -1);
    mov_eax(m + CODE, 1);
    j.lock().add_exit(m + CODE + 7);
    let before = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..u64::from(smc::MAX_FAULTS) + 8 {
        assert_eq!(run(th, m + CODE), 1);
        // SAFETY: inside our mapping, 8-aligned.
        unsafe { std::ptr::write_volatile((m + DATA) as *mut u64, k) };
    }
    assert!(
        smc::GIVE_UPS.load(Ordering::Relaxed) > before && given_up(m + CODE),
        "the page was never given up: {}",
        smc::audit(m + CODE)
    );
    m
}

/// New code at `m + CODE` (5), run, rewritten with plain stores and no notification (6), run
/// again: what the second run returns (6 when the page's writes are seen).
fn rewritten(th: &mut JitThread, m: u64) -> u64 {
    mov_eax(m + CODE, 5);
    assert_eq!(run(th, m + CODE), 5);
    mov_eax(m + CODE, 6);
    run(th, m + CODE)
}

#[test]
fn a_freed_given_up_page_is_tracked_afresh() {
    let _g = setup();
    let j = SharedJit::new(Config::default());
    let mut th = JitThread::new(j.clone());
    let m = a_given_up_page(&j, &mut th, RW);
    // an instruction-cache flush changes nothing: the same page, as hot as it was
    j.lock().invalidate(m + CODE, 7);
    j.lock().invalidate(m, SIZE as u64);
    assert!(
        given_up(m + CODE),
        "a flush reset the slot: {}",
        smc::audit(m + CODE)
    );
    // released (NotifyMemoryFree follows the free), then new memory at the same address
    unmap(m);
    let (removed, queries) = (
        smc::GIVEN_UP_REMOVED.load(Ordering::Relaxed),
        smc::GIVEN_UP_QUERIES.load(Ordering::Relaxed),
    );
    j.lock().invalidate(m, SIZE as u64);
    let counted = smc::GIVEN_UP_REMOVED.load(Ordering::Relaxed) > removed
        && smc::GIVEN_UP_QUERIES.load(Ordering::Relaxed) > queries;
    let still = given_up(m + CODE);
    assert_eq!(map(Some(m), RW, -1), m);
    let b = rewritten(&mut th, m);
    assert!(
        !still && b == 6,
        "after the free the slot was still given up {still}; code rewritten in the new mapping returns {b} (6: as rewritten; 5: its old translation, the writes took no fault); {}",
        smc::audit(m + CODE)
    );
    assert!(
        counted,
        "the removal was not counted (the stats line's given-up slots removed, host queries)"
    );
    drop((th, j));
    unmap(m);
}

#[test]
fn a_protection_change_resets_a_given_up_page() {
    let _g = setup();
    let j = SharedJit::new(Config::default());
    let mut th = JitThread::new(j.clone());
    let m = a_given_up_page(&j, &mut th, RW);
    let ps = smc::page_size();
    let page = (m + CODE) & !(ps - 1);
    // NotifyMemoryProtect after each change (the notified range: a part of a 16 KiB host page)
    for prot in [libc::PROT_READ, RW] {
        // SAFETY: our own mapping.
        let r = unsafe { libc::mprotect(page as *mut libc::c_void, ps as usize, prot) };
        assert_eq!(r, 0);
        j.lock().invalidate(page, 0x1000);
    }
    let still = given_up(m + CODE);
    let b = rewritten(&mut th, m);
    assert!(
        !still && b == 6,
        "after the protection changes the slot was still given up {still}; rewritten code returns {b} (6: as rewritten); {}",
        smc::audit(m + CODE)
    );
    drop((th, j));
    unmap(m);
}

/// A file of `SIZE` bytes for shared views (a section), in a directory of its own.
fn section() -> (std::path::PathBuf, std::fs::File) {
    let dir = std::env::temp_dir().join(format!("vmm-smc-c2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join("section"))
        .unwrap();
    f.set_len(SIZE as u64).unwrap();
    (dir, f)
}

/// A writable view of double-mapped code mapped where a page given up under `prot` was, before
/// any notification saw that page gone (NotifyUnmapViewOfSection comes before the unmap, and
/// the host hook's invalidation is applied only at the next run loop): the mapping hook must
/// still write-protect it.
fn a_view_over_a_given_up_page(prot: i32) {
    let _g = setup();
    let (dir, f) = section();
    let fd = f.as_raw_fd();
    let j = SharedJit::new(Config::default());
    let mut th = JitThread::new(j.clone());
    // double-mapped code: written through a view that goes away, run from a read-only view
    let w0 = map(None, RW, fd);
    mov_eax(w0 + CODE, 1);
    unmap(w0);
    let x = map(None, libc::PROT_READ, fd);
    j.lock().add_exit(x + CODE + 7);
    assert_eq!(run(&mut th, x + CODE), 1);
    // elsewhere, a page of a writable code heap is given up, and the heap is unmapped
    let m = a_given_up_page(&j, &mut th, prot);
    j.lock().invalidate(m, SIZE as u64);
    unmap(m);
    // a writable view of the section lands at the same address: its page of CODE is the page
    // the stale slot names
    assert_eq!(map(Some(m), RW, fd), m);
    let taken = smc::GIVEN_UP_TAKEN.load(Ordering::Relaxed);
    j.lock().alias_refresh(m, SIZE as u64);
    let taken = smc::GIVEN_UP_TAKEN.load(Ordering::Relaxed) > taken;
    let faults = smc::ALIAS_FAULTS.load(Ordering::Relaxed);
    mov_eax(m + CODE, 3);
    let faulted = smc::ALIAS_FAULTS.load(Ordering::Relaxed) > faults;
    let b = run(&mut th, x + CODE);
    assert!(
        faulted && b == 3,
        "the write through the view mapped over a given-up page faulted {faulted}; the method returns {b} (3: as rewritten; 1: its old translation); {}",
        smc::audit(m + CODE)
    );
    assert!(
        taken,
        "the take-over was not counted (the stats line's views taken over)"
    );
    drop((th, j));
    unmap(m);
    unmap(x);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The view and the given-up page under the same protection, read-write, as on a macOS host
/// (Wine leaves writable code read-write there): the stale slot is told by its memory, private
/// memory then, a view of the section now.
#[test]
fn a_view_mapped_over_a_given_up_page_is_write_protected() {
    a_view_over_a_given_up_page(RW);
}

/// The same with the page given up read-write-execute (a Linux host's writable code; a macOS
/// host cannot map anonymous W+X without MAP_JIT): told by its protection as well.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_view_mapped_over_a_given_up_page_under_another_protection_is_write_protected() {
    a_view_over_a_given_up_page(RWX);
}

/// A notification that comes after a view of other memory was mapped where a given-up page
/// was, under the same protection (read-write): the slot goes, told by its memory, and code
/// written in the view is tracked afresh.
#[test]
fn a_notification_after_a_view_replaced_a_given_up_page_resets_it() {
    let _g = setup();
    let (dir, f) = section();
    let j = SharedJit::new(Config::default());
    let mut th = JitThread::new(j.clone());
    let m = a_given_up_page(&j, &mut th, RW);
    unmap(m);
    assert_eq!(map(Some(m), RW, f.as_raw_fd()), m);
    let removed = smc::GIVEN_UP_REMOVED.load(Ordering::Relaxed);
    j.lock().invalidate(m, SIZE as u64);
    let counted = smc::GIVEN_UP_REMOVED.load(Ordering::Relaxed) > removed;
    let still = given_up(m + CODE);
    let b = rewritten(&mut th, m);
    assert!(
        !still && counted && b == 6,
        "after the notification the slot was still given up {still} (removal counted {counted}); rewritten code returns {b} (6: as rewritten); {}",
        smc::audit(m + CODE)
    );
    drop((th, j));
    unmap(m);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The claim of the candidate table: with
/// `VMMATE_X86_GIVENUP_CHECK=1` code at a reused given-up address is safe without any reset,
/// because a block of a given-up page compares its bytes at entry. No notification is sent
/// here, so the slot stays given up over the remap with or without the fix above.
#[test]
fn the_entry_check_covers_code_at_a_reused_given_up_address() {
    let _g = setup();
    let j = SharedJit::new(Config {
        given_up_checks: true,
        ..Config::default()
    });
    let mut th = JitThread::new(j.clone());
    let m = a_given_up_page(&j, &mut th, RW);
    assert_eq!(run(&mut th, m + CODE), 1);
    unmap(m);
    assert_eq!(map(Some(m), RW, -1), m);
    assert!(given_up(m + CODE), "{}", smc::audit(m + CODE));
    assert_eq!(rewritten(&mut th, m), 6);
    assert!(given_up(m + CODE), "{}", smc::audit(m + CODE));
    drop((th, j));
    unmap(m);
}
