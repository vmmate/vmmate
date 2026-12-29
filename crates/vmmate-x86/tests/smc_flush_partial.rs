//! An instruction-cache flush of one method must not un-track the rest of its host
//! page. Double-mapped code (.NET's W^X) runs from a read-only executable view and is written
//! through writable views that are mapped when needed; CoreCLR flushes each method it compiles
//! (entry and size, a part of a page). The flush reset the page's read-only slot while the
//! page's other methods kept their translations, so a writable view mapped after it was left
//! writable (`smc::refresh` skips a page that is "not a code page"), and a write through it to
//! one of those other methods took no fault: the old translation kept running until some block
//! of the page was translated again.
//!
//! What a Linux host shows: the flushed range is a part of a 4 KiB host page here; on a 16 KiB
//! host (Apple Silicon) the same holds for a flush of whole 4 KiB guest pages inside one host
//! page, which only the Mac can show. Its own test binary: smc and the fault handler are
//! process-wide.

use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;
/// Two methods in one host page (at 4 KiB and at 16 KiB pages).
const A: u64 = 0x2100;
const B: u64 = 0x2800;

/// The tests share the fault handler and the table: one at a time.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A section of `SIZE` bytes (a file: views of it are shared memory).
fn section(name: &str) -> (std::fs::File, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("vmm-smc-c1-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join("section"))
        .unwrap();
    f.set_len(SIZE as u64).unwrap();
    (f, dir)
}

/// A view of `fd` (MAP_SHARED) with `prot`.
fn view(fd: i32, prot: i32) -> u64 {
    // SAFETY: a fresh shared mapping of our own file.
    let m = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, prot, libc::MAP_SHARED, fd, 0) };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(m: u64) {
    // SAFETY: one of our own views.
    unsafe { libc::munmap(m as *mut libc::c_void, SIZE) };
}

/// `mov eax, v; nop; nop` at `w + off` (written through the view at `w`).
fn emit(w: u64, off: u64, v: u32) {
    let b = v.to_le_bytes();
    for (i, &c) in [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
        .iter()
        .enumerate()
    {
        // SAFETY: inside our writable view.
        unsafe { std::ptr::write_volatile((w + off + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our views, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[0] & 0xffff_ffff
}

/// The executable view `x` of a fresh section with methods A (1) and B (2) translated, and
/// its translator; the view they were written through is unmapped again.
fn two_methods(name: &str, cfg: Config) -> (std::fs::File, std::path::PathBuf, u64, JitThread) {
    smc::enable();
    fault::install_guest_faults();
    let (f, dir) = section(name);
    let x = view(f.as_raw_fd(), libc::PROT_READ);
    let w = view(f.as_raw_fd(), libc::PROT_READ | libc::PROT_WRITE);
    emit(w, A, 1);
    emit(w, B, 2);
    unmap(w);
    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(x + A + 7);
    shared.lock().add_exit(x + B + 7);
    let mut th = JitThread::new(shared);
    assert_eq!((run(&mut th, x + A), run(&mut th, x + B)), (1, 2));
    assert!(smc::tracked(x + B), "{}", smc::audit(x + B));
    (f, dir, x, th)
}

#[test]
fn a_flush_of_one_method_keeps_the_rest_of_its_page_tracked() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (f, dir, x, mut th) = two_methods("flush", Config::default());
    let shared = th.shared().clone();
    let (kept, queries) = (
        smc::PARTIAL_KEPT.load(Ordering::Relaxed),
        smc::PARTIAL_QUERIES.load(Ordering::Relaxed),
    );
    // CoreCLR's flush of method A after it compiled it: entry and size
    shared.lock().invalidate(x + A, 7);
    let (tracked, commit) = (smc::tracked(x + B), smc::commit_may_matter(x + B, 7));
    let counted = smc::PARTIAL_KEPT.load(Ordering::Relaxed) > kept
        && smc::PARTIAL_QUERIES.load(Ordering::Relaxed) > queries;
    // a writable view mapped after the flush (ntdll's mapping hook reports it), and method B
    // rewritten through it with no flush (a backpatched stub)
    let w = view(f.as_raw_fd(), libc::PROT_READ | libc::PROT_WRITE);
    shared.lock().alias_refresh(w, SIZE as u64);
    let faults = smc::ALIAS_FAULTS.load(Ordering::Relaxed);
    emit(w, B, 3);
    let faulted = smc::ALIAS_FAULTS.load(Ordering::Relaxed) > faults;
    let b = run(&mut th, x + B);
    assert!(
        tracked && commit && faulted && b == 3,
        "after a flush of method A: B's page tracked {tracked}, a commit over B matters {commit}, the write through the new view faulted {faulted}, B returns {b} (3: as rewritten; 2: its old translation); {}",
        smc::audit(x + B)
    );
    assert!(
        counted,
        "the flush that kept B's page was not counted (the stats line's partial flushes kept, host queries)"
    );
    // the flushed method itself runs as rewritten too
    emit(w, A, 4);
    assert_eq!(run(&mut th, x + A), 4);
    unmap(w);
    drop(th);
    drop(shared);
    unmap(x);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A protection change is still a reset: the page made writable (a flush of a part of it, as
/// NotifyMemoryProtect sends) loses its read-only slot and every block, and its next
/// translation write-protects it.
#[test]
fn a_page_made_writable_is_still_tracked_afresh() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (f, dir, x, mut th) = two_methods("protect", Config::default());
    let shared = th.shared().clone();
    let ps = smc::page_size();
    let page = (x + A) & !(ps - 1);
    // SAFETY: our own view (the file is open read-write).
    let r = unsafe {
        libc::mprotect(
            page as *mut libc::c_void,
            ps as usize,
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    assert_eq!(r, 0);
    shared.lock().invalidate(x + A, 7);
    assert!(!smc::tracked(x + B), "{}", smc::audit(x + B));
    // B is translated again from a page that is writable now: write-protected, so a plain
    // store to it faults and drops it
    assert_eq!(run(&mut th, x + B), 2);
    emit(x, B, 5);
    assert_eq!(run(&mut th, x + B), 5, "{}", smc::audit(x + B));
    drop(th);
    drop(shared);
    unmap(x);
    drop(f);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A flush that covers a part of a read-only page whose memory went (Wine leaves PROT_NONE
/// after a free or an unmap) is a reset, not a keep: a slot kept over released memory stayed
/// READ_ONLY, so the page's other blocks kept running and a writable mapping placed there next
/// with no notification seen was never write-protected (a view whose
/// end is not host-page aligned, unmapped; the pre-unmap flush and the post-unmap invalidation
/// cover its last host page only in part).
#[test]
fn a_part_flush_of_a_page_whose_memory_went_resets_it() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (f, dir, x, mut th) = two_methods("released", Config::default());
    let shared = th.shared().clone();
    let anon = |prot: i32| {
        // SAFETY: replaces our own view at the same address.
        let m = unsafe {
            libc::mmap(
                x as *mut libc::c_void,
                SIZE,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        assert_eq!(m as u64, x);
    };
    // the view unmapped and its range left reserved, as Wine does
    anon(libc::PROT_NONE);
    // the flush that covers a part of the page (method A's range)
    shared.lock().invalidate(x + A, 7);
    let tracked = smc::tracked(x + B);
    // new writable memory at the address, mapped with no notification the translator sees,
    // and a method at B's offset
    anon(libc::PROT_READ | libc::PROT_WRITE);
    emit(x, B, 7);
    let b = run(&mut th, x + B);
    // translated from the new memory, so write-protected: a plain store faults and drops it
    emit(x, B, 8);
    let b2 = run(&mut th, x + B);
    assert!(
        !tracked && b == 7 && b2 == 8,
        "after the memory went: B's old slot kept {tracked}, B returns {b} (7: the new memory; 2: the old translation), then {b2} (8: the rewrite seen; 7: the page not write-protected); {}",
        smc::audit(x + B)
    );
    drop(th);
    drop(shared);
    unmap(x);
    drop(f);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The claim of the candidate table: with every block checking its
/// bytes at entry (`VMMATE_X86_GIVENUP_CHECK=all`) a method changed with no fault is found at
/// its next entry. The write goes through a view the translator was never told about, so no
/// fault can drop the block, with or without the fix above.
#[test]
fn the_every_block_check_finds_a_method_changed_without_a_fault() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = Config {
        given_up_checks: true,
        check_every_block: true,
        ..Config::default()
    };
    let (f, dir, x, mut th) = two_methods("check", cfg);
    let shared = th.shared().clone();
    shared.lock().invalidate(x + A, 7);
    let w = view(f.as_raw_fd(), libc::PROT_READ | libc::PROT_WRITE);
    let faults = smc::ALIAS_FAULTS.load(Ordering::Relaxed);
    emit(w, B, 3);
    assert_eq!(
        smc::ALIAS_FAULTS.load(Ordering::Relaxed),
        faults,
        "the write faulted: the case does not test the entry check"
    );
    assert_eq!(run(&mut th, x + B), 3, "{}", smc::audit(x + B));
    unmap(w);
    drop(th);
    drop(shared);
    unmap(x);
    let _ = std::fs::remove_dir_all(&dir);
}
