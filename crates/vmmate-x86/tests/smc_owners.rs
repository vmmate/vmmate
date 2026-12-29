//! One code page translated by two translators (a WoW64 process's x86-64 and i386 ones share the
//! process-global smc table; x86-emulator.md 10.35). Before emu-6 a slot had one owner: a write
//! fault dropped only that owner's translations, so the other translator kept running the old
//! code; a flush or protection change told to one translator left the other's code untracked;
//! and the first owner's drop gave the page its write access back while the other still ran
//! code from it. Two x86-64 translators stand in for the pair (the table does not care about the
//! mode, and an i386 guest needs memory below 4 GB, which a macOS test binary's page zero
//! covers). Its own test binary: smc and the fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

/// The tests share the fault handler and the table: one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn page_size() -> usize {
    smc::page_size() as usize
}

fn map(prot: i32) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size(),
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `mov eax, v; nop; nop` at `at` (a plain store: faults when the page is write-protected).
fn emit(at: u64, v: u32) {
    let b = v.to_le_bytes();
    let code = [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90];
    for (i, &c) in code.iter().enumerate() {
        // SAFETY: inside our mapping, writable for Wine's view (ours).
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn translator(exits: &[u64]) -> Arc<SharedJit> {
    let j = SharedJit::new(Config::default());
    for &e in exits {
        j.lock().add_exit(e);
    }
    j
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[0]
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

/// Both translators run code from one page; a write to it must drop both translations, in
/// either order of first translation, and again after each retranslation.
#[test]
fn a_write_drops_both_translators_code() {
    let _g = setup();
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let (pa, pb) = (m + 0x100, m + 0x200);
    emit(pa, 1);
    emit(pb, 1);
    let ja = translator(&[pa + 7, pb + 7]);
    let jb = translator(&[pa + 7, pb + 7]);
    let (mut ta, mut tb) = (JitThread::new(ja.clone()), JitThread::new(jb.clone()));
    for v in 2..40u32 {
        // the first translation by one translator, then the other (alternating)
        let (first, second) = if v % 2 == 0 {
            (&mut ta, &mut tb)
        } else {
            (&mut tb, &mut ta)
        };
        assert_eq!(run(first, pa), v as u64 - 1);
        assert_eq!(run(second, pa), v as u64 - 1);
        assert_eq!(run(second, pb), v as u64 - 1);
        emit(pa, v);
        emit(pb, v);
        assert_eq!(run(&mut ta, pa), v as u64, "translator A ran stale code");
        assert_eq!(run(&mut tb, pa), v as u64, "translator B ran stale code");
        assert_eq!(
            run(&mut tb, pb),
            v as u64,
            "translator B ran stale code (2)"
        );
        // and the next round starts from translations made after the write
    }
    drop((ta, tb, ja, jb));
    // SAFETY: our own mapping (no translator tracks it any more).
    unsafe { libc::munmap(m as *mut _, page_size()) };
}

/// The first translator goes; the page must stay tracked for the second one.
#[test]
fn dropping_one_translator_keeps_the_others_page() {
    let _g = setup();
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let p = m + 0x40;
    emit(p, 5);
    let ja = translator(&[p + 7]);
    let jb = translator(&[p + 7]);
    let (mut ta, mut tb) = (JitThread::new(ja.clone()), JitThread::new(jb.clone()));
    assert_eq!(run(&mut ta, p), 5);
    assert_eq!(run(&mut tb, p), 5);
    drop((ta, ja));
    emit(p, 6);
    assert_eq!(
        run(&mut tb, p),
        6,
        "stale code after the other translator went"
    );
    drop((tb, jb));
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, page_size()) };
}

/// Read-only code made writable and rewritten, with only one translator told (Wine reports a
/// flush or a protection change to the translator whose thread made it): the other one drops
/// its code at its next run.
#[test]
fn a_flush_told_to_one_translator_reaches_the_other() {
    let _g = setup();
    let ps = page_size();
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let p = m + 0x80;
    emit(p, 7);
    // SAFETY: our own mapping: read-only code, as an image's text
    unsafe { libc::mprotect(m as *mut _, ps, libc::PROT_READ) };
    let ja = translator(&[p + 7]);
    let jb = translator(&[p + 7]);
    let (mut ta, mut tb) = (JitThread::new(ja.clone()), JitThread::new(jb.clone()));
    assert_eq!(run(&mut ta, p), 7);
    assert_eq!(run(&mut tb, p), 7);
    // VirtualProtect to writable, the rewrite, back to read-only, FlushInstructionCache: all
    // reported to translator A only
    // SAFETY: as above.
    unsafe { libc::mprotect(m as *mut _, ps, libc::PROT_READ | libc::PROT_WRITE) };
    emit(p, 8);
    // SAFETY: as above.
    unsafe { libc::mprotect(m as *mut _, ps, libc::PROT_READ) };
    ja.lock().invalidate(m, ps as u64);
    assert_eq!(run(&mut ta, p), 8);
    assert_eq!(
        run(&mut tb, p),
        8,
        "translator B ran stale code after A's flush"
    );
    drop((ta, tb, ja, jb));
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, ps) };
}

/// Read-only code at `p` (its page made read-only after the write, as an image's text).
fn ro_code(v: u32) -> (u64, u64) {
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let p = m + 0x40;
    emit(p, v);
    // SAFETY: our own mapping.
    unsafe { libc::mprotect(m as *mut _, page_size(), libc::PROT_READ) };
    (m, p)
}

/// The kernel writes read-only code at `p` the way Wine's W^X path does: the tracker is told
/// first (`before_kernel_write`: a tracked page's translations go), then the bytes change.
fn kernel_rewrite(m: u64, p: u64, v: u32) {
    smc::before_kernel_write(m, page_size() as u64);
    // SAFETY: our own mapping.
    unsafe { libc::mprotect(m as *mut _, page_size(), libc::PROT_READ | libc::PROT_WRITE) };
    emit(p, v);
    // SAFETY: as above.
    unsafe { libc::mprotect(m as *mut _, page_size(), libc::PROT_READ) };
}

/// More than 8 pages posted to B makes its drain drop everything; that drain must not untrack
/// a read-only page only A holds (delta review of bb9a2f56: the drain reset every read-only slot
/// of the process, and A's code there stayed stale after the next kernel write).
#[test]
fn a_full_drain_keeps_the_other_translators_pages() {
    let _g = setup();
    let (qm, q) = ro_code(1);
    let shared: Vec<(u64, u64)> = (0..9).map(|k| ro_code(10 + k)).collect();
    let (rm, r) = ro_code(50);
    let mut exits = vec![q + 7, r + 7];
    exits.extend(shared.iter().map(|&(_, p)| p + 7));
    let ja = translator(&exits);
    let jb = translator(&exits);
    let (mut ta, mut tb) = (JitThread::new(ja.clone()), JitThread::new(jb.clone()));
    assert_eq!(run(&mut ta, q), 1);
    for (k, &(_, p)) in shared.iter().enumerate() {
        assert_eq!(run(&mut ta, p), 10 + k as u64);
        assert_eq!(run(&mut tb, p), 10 + k as u64);
    }
    // nine flushes reported to A only: nine posts to B, past its list
    for &(m, _) in &shared {
        ja.lock().invalidate(m, page_size() as u64);
    }
    // B's next run drains them (a full drop)
    assert_eq!(run(&mut tb, r), 50);
    kernel_rewrite(qm, q, 2);
    assert_eq!(
        run(&mut ta, q),
        2,
        "A ran stale code: B's full drain untracked A's page"
    );
    drop((ta, tb, ja, jb));
    for m in shared.iter().map(|&(m, _)| m).chain([qm, rm]) {
        // SAFETY: our own mappings.
        unsafe { libc::munmap(m as *mut _, page_size()) };
    }
}

/// A flushes a shared page (posted to B), then translates it again (tracked again); B's drain of
/// the post must leave A's tracking alone.
#[test]
fn a_drain_keeps_a_page_the_other_translator_tracked_again() {
    let _g = setup();
    let (pm, p) = ro_code(3);
    let (rm, r) = ro_code(60);
    let ja = translator(&[p + 7, r + 7]);
    let jb = translator(&[p + 7, r + 7]);
    let (mut ta, mut tb) = (JitThread::new(ja.clone()), JitThread::new(jb.clone()));
    assert_eq!(run(&mut ta, p), 3);
    assert_eq!(run(&mut tb, p), 3);
    ja.lock().invalidate(pm, page_size() as u64);
    // A translates it again before B drains
    assert_eq!(run(&mut ta, p), 3);
    assert_eq!(run(&mut tb, r), 60);
    kernel_rewrite(pm, p, 4);
    assert_eq!(
        run(&mut ta, p),
        4,
        "A ran stale code: B's drain untracked the page A tracked again"
    );
    assert_eq!(run(&mut tb, p), 4);
    drop((ta, tb, ja, jb));
    for m in [pm, rm] {
        // SAFETY: our own mappings.
        unsafe { libc::munmap(m as *mut _, page_size()) };
    }
}

/// Writers and both translators at once: a run that starts after a write was published must
/// return that write's value (or the next one: the writer moves on once every runner finished a
/// run that started after its last write was published). Covers the window between a write fault's protection change and
/// its slot update (another translator that translated in between kept the page writable and
/// its code went stale), and the two-translator drops under contention. Only the immediate's
/// low byte changes (one store: no torn value).
#[test]
fn concurrent_writes_and_two_translators() {
    let _g = setup();
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let p = m + 0x300;
    emit(p, 0);
    let ja = translator(&[p + 7]);
    let jb = translator(&[p + 7]);
    const ROUNDS: u32 = 2000;
    const RUNNERS: usize = 4;
    let cur = AtomicU32::new(0);
    let stop = AtomicBool::new(false);
    let done: [AtomicU64; RUNNERS] = [const { AtomicU64::new(0) }; RUNNERS];
    // the first failure (every thread stops on it, so a failure never hangs the test)
    let failed = std::sync::Mutex::new(None::<String>);
    let fail = |msg: String| {
        failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(msg);
        stop.store(true, Ordering::SeqCst);
    };
    std::thread::scope(|sc| {
        for (k, j) in [&ja, &jb, &ja, &jb].into_iter().enumerate() {
            let (j, cur, stop, done, fail) = (j.clone(), &cur, &stop, &done[k], &fail);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::SeqCst) {
                    let want = cur.load(Ordering::SeqCst);
                    let got = run(&mut th, p) as u8;
                    if got != want as u8 && got != (want as u8).wrapping_add(1) {
                        fail(format!(
                            "runner {k}: stale code: {got} after the write of {want} ({}) was published",
                            want as u8
                        ));
                    }
                    // (the newest write a finished run started after)
                    done.store(want as u64, Ordering::SeqCst);
                }
            });
        }
        'rounds: for v in 1..=ROUNDS {
            // SAFETY: inside our mapping (faults while the page is write-protected).
            unsafe { std::ptr::write_volatile((p + 1) as *mut u8, v as u8) };
            cur.store(v, Ordering::SeqCst);
            let t = std::time::Instant::now();
            while done.iter().any(|d| d.load(Ordering::SeqCst) < v as u64) {
                if stop.load(Ordering::SeqCst) {
                    break 'rounds;
                }
                if t.elapsed().as_secs() >= 20 {
                    fail(format!("a runner made no progress (round {v})"));
                    break 'rounds;
                }
                std::thread::yield_now();
            }
        }
        stop.store(true, Ordering::SeqCst);
    });
    if let Some(msg) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        panic!("{msg}");
    }
    drop((ja, jb));
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, page_size()) };
}

/// Translators created and dropped while another thread keeps writing their page: a write fault
/// handler may hold a translator the moment its last reference goes (the registry's hazard
/// count makes the drop wait; before, the handler dereferenced a pointer it had read lock-free,
/// which a drop in between freed).
#[test]
fn translators_dropped_during_write_faults() {
    let _g = setup();
    let m = map(libc::PROT_READ | libc::PROT_WRITE);
    let p = m + 0x500;
    emit(p, 0);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let writer = sc.spawn(|| {
            let mut v = 0u32;
            while !stop.load(Ordering::SeqCst) {
                v = v.wrapping_add(1);
                emit(p, v & 0xffff);
            }
        });
        for _ in 0..300 {
            let j = translator(&[p + 7]);
            let mut th = JitThread::new(j.clone());
            run(&mut th, p);
            drop((th, j));
        }
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
    });
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, page_size()) };
}
