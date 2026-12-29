//! Cross-modifying code: one thread patches guest code in place while other threads
//! run it, the way a JIT such as Java HotSpot does: a call's 4-byte displacement rewritten
//! (`NativeCall::set_destination_mt_safe`), an entry overwritten with a jump in three steps and
//! restored later (`patch_verified_entry`, then a new method in the freed space), and nmethod
//! header fields (data) written next to the code in the same page.
//!
//! The guarantee checked: a run that starts after a patch was published returns the value of
//! that patch or of a later one: never an older one (a translation of bytes that are gone) and
//! never anything else (a mix of old and new bytes, a fault, a hang).
//!
//! Knobs (environment): `XMOD_SECS` seconds per case (default 1.5), `XMOD_RUNNERS` threads
//! running the code (default 3), `XMOD_LOAD` extra busy threads standing in for host load
//! (default 0), `XMOD_PAUSE_US` the patcher's pause between patches (default 200),
//! `XMOD_GIVENUP_CHECK=0` translators without the given-up pages' entry check (as on main).
//! Its own test binary: smc and the fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

/// The tests share the fault handler and the table: one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn page_size() -> usize {
    smc::page_size() as usize
}

/// One read-write page (the JIT's code heap: written and executed, as HotSpot's on Windows).
fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(m: u64) {
    // SAFETY: our own mapping, no translator left.
    unsafe { libc::munmap(m as *mut _, page_size()) };
}

/// Plain stores, as the guest's own (each faults while the page is write-protected).
fn put(at: u64, bytes: &[u8]) {
    for (i, &c) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn put32(at: u64, v: u32) {
    // SAFETY: inside our mapping, 4-aligned (one 32-bit store: x86's atomic patch of a word).
    unsafe { std::ptr::write_volatile(at as *mut u32, v) };
}

fn put64(at: u64, v: u64) {
    // SAFETY: inside our mapping, 8-aligned (one 64-bit store).
    unsafe { std::ptr::write_volatile(at as *mut u64, v) };
}

/// `mov eax, v; nop; nop` (7 bytes).
fn mov_eax(at: u64, v: u32) {
    let b = v.to_le_bytes();
    put(at, &[0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]);
}

/// A translator as the fix runs it: blocks of given-up pages check their bytes at entry
/// (`Config::given_up_checks`, `VMMATE_X86_GIVENUP_CHECK=1`; off by default in the product).
fn translator(exits: &[u64]) -> Arc<SharedJit> {
    let j = SharedJit::new(Config {
        given_up_checks: std::env::var("XMOD_GIVENUP_CHECK").as_deref() != Ok("0"),
        ..Config::default()
    });
    for &e in exits {
        j.lock().add_exit(e);
    }
    j
}

/// Run from `rip` to the exit `end`; eax.
fn run(th: &mut JitThread, rip: u64, end: u64) -> Result<u64, String> {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    if e != Exit::Boundary(end) {
        return Err(format!("{e:?} at rip {:#x}", cpu.rip));
    }
    Ok(cpu.gpr[0] & 0xffff_ffff)
}

/// A page whose writes keep hitting data next to its code (HotSpot's nmethod headers, a global
/// beside a function) stops being write-protected after `smc::MAX_FAULTS` rounds. Code
/// rewritten there afterwards must still run as written: the old translation must not.
#[test]
fn code_rewritten_in_a_page_given_up_runs_new() {
    let _g = setup();
    let m = map();
    let (code, data) = (m + 0x100, m + 0x800);
    mov_eax(code, 1);
    let j = translator(&[code + 7]);
    let mut th = JitThread::new(j.clone());
    let before = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..smc::MAX_FAULTS as u64 + 8 {
        assert_eq!(run(&mut th, code, code + 7), Ok(1));
        // a data write in the code's page: faults while the page is protected
        put64(data, k);
    }
    assert!(
        smc::GIVE_UPS.load(Ordering::Relaxed) > before,
        "the page was never given up: the case does not test what it says"
    );
    for v in 2..6 {
        mov_eax(code, v);
        assert_eq!(
            run(&mut th, code, code + 7),
            Ok(v as u64),
            "stale code ran after the rewrite of a given-up page"
        );
        put64(data, v as u64);
    }
    drop((th, j));
    unmap(m);
}

/// A page given up while its code keeps running in a loop on another thread, then patched: the
/// running thread must see each patch (a run already inside the old code may finish).
#[test]
fn code_rewritten_in_a_page_given_up_reaches_running_threads() {
    let _g = setup();
    let m = map();
    let (code, data) = (m + 0x100, m + 0x800);
    mov_eax(code, 1);
    let j = translator(&[code + 7]);
    let stop = AtomicBool::new(false);
    let want = AtomicU64::new(1);
    let seen = AtomicU64::new(0);
    let bad = std::sync::Mutex::new(None::<String>);
    std::thread::scope(|sc| {
        {
            let (j, stop, want, seen, bad) = (j.clone(), &stop, &want, &seen, &bad);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::SeqCst) {
                    let w = want.load(Ordering::SeqCst);
                    match run(&mut th, code, code + 7) {
                        Ok(v) if v >= w => seen.store(v, Ordering::SeqCst),
                        r => {
                            bad.lock().unwrap().get_or_insert(format!(
                                "ran {r:?} after the rewrite to {w} was published"
                            ));
                            stop.store(true, Ordering::SeqCst);
                        }
                    }
                }
            });
        }
        // data writes until the page is given up (or a bound)
        let before = smc::GIVE_UPS.load(Ordering::Relaxed);
        let t = Instant::now();
        let mut k = 0u64;
        while smc::GIVE_UPS.load(Ordering::Relaxed) == before
            && t.elapsed() < Duration::from_secs(20)
        {
            put64(data, k);
            k += 1;
            std::thread::yield_now();
        }
        for v in 2..20u32 {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            mov_eax(code, v);
            want.store(v as u64, Ordering::SeqCst);
            let t = Instant::now();
            while seen.load(Ordering::SeqCst) < v as u64 && !stop.load(Ordering::SeqCst) {
                if t.elapsed() > Duration::from_secs(10) {
                    bad.lock().unwrap().get_or_insert(format!(
                        "the running thread never saw the rewrite to {v} (it still returns {})",
                        seen.load(Ordering::SeqCst)
                    ));
                    stop.store(true, Ordering::SeqCst);
                }
                put64(data, k);
                k += 1;
                std::thread::yield_now();
            }
        }
        stop.store(true, Ordering::SeqCst);
    });
    if let Some(m) = bad.into_inner().unwrap() {
        panic!("{m}");
    }
    drop(j);
    unmap(m);
}

/// The ways HotSpot patches live code.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Patch {
    /// `call rel32` with its displacement 4-byte aligned, rewritten in one store.
    CallAligned,
    /// The same call with its displacement across a 64-byte line (and a 16-byte boundary): a
    /// store x86 makes no atomicity promise for; the emulator still must not run a mix.
    CallAcrossLine,
    /// An entry overwritten with `jmp` in HotSpot's three steps (`jmp $` twice, the fifth
    /// byte, then the first four) and later restored with new code in one 8-byte store.
    EntryJump,
}

/// Page layout (all inside the first 4 KiB: qemu's pages on an x86 host are 4 KiB).
const TARGETS: u64 = 0x200; // 8 targets `mov eax, k; ret`, 16 bytes apart
const CALL_A: u64 = 0x103; // E8 at 0x103, displacement at 0x104 (aligned), returns to 0x108
const CALL_X: u64 = 0x13d; // E8 at 0x13d, displacement 0x13e..0x142 (across 0x140)
const ENTRY: u64 = 0x300; // 8-aligned entry: mov eax, imm; nop x3; falls to 0x308
const JUMPED: u64 = 0x37f; // mov eax, imm (imm at 0x380); jmp 0x308
const DATA: u64 = 0x800; // the "nmethod header" words

fn call_disp(site: u64, k: u64) -> u32 {
    (TARGETS + 16 * k).wrapping_sub(site + 5) as u32
}

impl Patch {
    fn start(self) -> u64 {
        match self {
            Patch::CallAligned => CALL_A,
            Patch::CallAcrossLine => CALL_X,
            Patch::EntryJump => ENTRY,
        }
    }

    fn end(self) -> u64 {
        match self {
            Patch::CallAligned | Patch::CallAcrossLine => self.start() + 5,
            Patch::EntryJump => ENTRY + 8,
        }
    }

    /// The value a run returns once patch `g` is in place.
    fn value(self, g: u64) -> u64 {
        match self {
            Patch::CallAligned | Patch::CallAcrossLine => g % 8,
            Patch::EntryJump => 1000 + g,
        }
    }

    fn entry_code(v: u32) -> u64 {
        let b = v.to_le_bytes();
        u64::from_le_bytes([0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90, 0x90])
    }

    /// Lay out the page with patch 0 in place.
    fn init(self, m: u64) {
        for k in 0..8u64 {
            put(m + TARGETS + 16 * k, &[0xb8, k as u8, 0, 0, 0, 0xc3]);
        }
        for site in [CALL_A, CALL_X] {
            let d = call_disp(site, 0).to_le_bytes();
            put(m + site, &[0xe8, d[0], d[1], d[2], d[3]]);
        }
        put64(m + ENTRY, Self::entry_code(1000));
        let back = (ENTRY + 8).wrapping_sub(JUMPED + 10) as u32;
        let b = back.to_le_bytes();
        put(
            m + JUMPED,
            &[0xb8, 0, 0, 0, 0, 0xe9, b[0], b[1], b[2], b[3]],
        );
    }

    /// Put patch `g` in place (`g` > 0), the way the JIT writes it.
    fn apply(self, m: u64, g: u64) {
        match self {
            Patch::CallAligned => put32(m + CALL_A + 1, call_disp(CALL_A, g % 8)),
            Patch::CallAcrossLine => {
                // SAFETY: inside our mapping (an unaligned 32-bit store: one host instruction).
                unsafe {
                    std::ptr::write_unaligned(
                        (m + CALL_X + 1) as *mut u32,
                        call_disp(CALL_X, g % 8),
                    )
                };
            }
            Patch::EntryJump if g.is_multiple_of(2) => {
                put64(m + ENTRY, Self::entry_code(1000 + g as u32))
            }
            Patch::EntryJump if std::env::var_os("XMOD_ONE_STORE").is_some() => {
                put32(m + JUMPED + 1, 1000 + g as u32);
                let d = (JUMPED.wrapping_sub(ENTRY + 5) as u32).to_le_bytes();
                put64(
                    m + ENTRY,
                    u64::from_le_bytes([0xe9, d[0], d[1], d[2], d[3], 0x90, 0x90, 0x90]),
                );
            }
            Patch::EntryJump => {
                put32(m + JUMPED + 1, 1000 + g as u32);
                let d = (JUMPED.wrapping_sub(ENTRY + 5) as u32).to_le_bytes();
                put32(m + ENTRY, u32::from_le_bytes([0xeb, 0xfe, 0xeb, 0xfe]));
                put(m + ENTRY + 4, &[d[3]]);
                put32(m + ENTRY, u32::from_le_bytes([0xe9, d[0], d[1], d[2]]));
            }
        }
    }
}

struct Outcome {
    runs: u64,
    patches: u64,
    give_ups: u64,
    write_faults: u64,
    failure: Option<String>,
}

/// One case: `XMOD_RUNNERS` threads run the patched code in a loop while this thread patches
/// it and (with `data`) another thread writes data words in the same page; `XMOD_LOAD`
/// busy threads beside them.
fn stress(patch: Patch, data: bool) -> Outcome {
    let secs: f64 = env("XMOD_SECS", 1.5);
    let runners: usize = env("XMOD_RUNNERS", 3);
    let load: usize = env("XMOD_LOAD", 0);
    // (with data writes, a slower patcher: dozens of data-only write faults between two
    // patches give the page up, as HotSpot's header writes do)
    let pause = Duration::from_micros(env("XMOD_PAUSE_US", if data { 5000 } else { 200 }));
    let m = map();
    patch.init(m);
    let (start, end) = (m + patch.start(), m + patch.end());
    let j = translator(&[end]);
    let published = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let runs = AtomicU64::new(0);
    let failure = std::sync::Mutex::new(None::<String>);
    let give_ups0 = smc::GIVE_UPS.load(Ordering::Relaxed);
    let faults0 = smc::WRITE_FAULTS.load(Ordering::Relaxed);
    let fail = |msg: String| {
        failure.lock().unwrap().get_or_insert(msg);
        stop.store(true, Ordering::SeqCst);
    };
    let mut patches = 0;
    std::thread::scope(|sc| {
        for _ in 0..load {
            let stop = &stop;
            sc.spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..1000 {
                        x = std::hint::black_box(
                            x.wrapping_mul(6364136223846793005).wrapping_add(1),
                        );
                    }
                }
            });
        }
        if data {
            let stop = &stop;
            sc.spawn(move || {
                let mut k = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    put64(m + DATA + 8 * (k % 4), k);
                    k += 1;
                    std::hint::spin_loop();
                }
            });
        }
        for r in 0..runners {
            let (j, published, stop, runs, fail) = (j.clone(), &published, &stop, &runs, &fail);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::SeqCst) {
                    let g0 = published.load(Ordering::SeqCst);
                    let got = run(&mut th, start, end);
                    let g1 = published.load(Ordering::SeqCst);
                    // the patch published before the run, a later one, or the one in flight
                    let ok = matches!(got, Ok(v) if (g0..=g1 + 1).any(|g| patch.value(g) == v));
                    if !ok {
                        fail(format!(
                            "{patch:?}: runner {r} got {got:?} with patches {g0}..={g1} published (want one of {:?})",
                            (g0..=(g1 + 1).min(g0 + 8))
                                .map(|g| patch.value(g))
                                .collect::<Vec<_>>()
                        ));
                    }
                    runs.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let t = Instant::now();
        while t.elapsed().as_secs_f64() < secs && !stop.load(Ordering::SeqCst) {
            let g = published.load(Ordering::SeqCst) + 1;
            patch.apply(m, g);
            published.store(g, Ordering::SeqCst);
            patches += 1;
            // let the runners take the new code before the next patch
            let w = Instant::now();
            while w.elapsed() < pause {
                std::hint::spin_loop();
            }
        }
        // a runner stuck in code patched away (`jmp $`, a stale loop) never ends its run:
        // fail instead of hanging the gate
        let t = Instant::now();
        let n = runs.load(Ordering::SeqCst);
        while runs.load(Ordering::SeqCst) < n + runners as u64 && !stop.load(Ordering::SeqCst) {
            if t.elapsed() > Duration::from_secs(20) {
                eprintln!(
                    "xmod {patch:?}: a runner is stuck in code patched away (no run ended in 20 s; pages given up {}): FAIL",
                    smc::GIVE_UPS.load(Ordering::Relaxed) - give_ups0
                );
                // SAFETY: our mapping.
                let bytes =
                    unsafe { std::slice::from_raw_parts((m + patch.start()) as *const u8, 8) };
                eprintln!(
                    "xmod: published {} bytes at start {:02x?} write faults {}",
                    published.load(Ordering::SeqCst),
                    bytes,
                    smc::WRITE_FAULTS.load(Ordering::Relaxed)
                );
                std::process::exit(1);
            }
            std::thread::yield_now();
        }
        stop.store(true, Ordering::SeqCst);
    });
    drop(j);
    unmap(m);
    Outcome {
        runs: runs.into_inner(),
        patches,
        give_ups: smc::GIVE_UPS.load(Ordering::Relaxed) - give_ups0,
        write_faults: smc::WRITE_FAULTS.load(Ordering::Relaxed) - faults0,
        failure: failure.into_inner().unwrap(),
    }
}

fn check(patch: Patch, data: bool) {
    let _g = setup();
    let o = stress(patch, data);
    eprintln!(
        "xmod {patch:?} data {data}: {} runs, {} patches, write faults {}, pages given up {}",
        o.runs, o.patches, o.write_faults, o.give_ups
    );
    if let Some(f) = o.failure {
        panic!("{f}");
    }
    assert!(o.runs > 0 && o.patches > 0, "nothing ran");
}

#[test]
fn call_displacement_aligned() {
    check(Patch::CallAligned, false);
}

#[test]
fn call_displacement_across_a_line() {
    check(Patch::CallAcrossLine, false);
}

#[test]
fn entry_jump_and_restore() {
    check(Patch::EntryJump, false);
}

#[test]
fn call_displacement_aligned_with_data_writes() {
    check(Patch::CallAligned, true);
}

#[test]
fn call_displacement_across_a_line_with_data_writes() {
    check(Patch::CallAcrossLine, true);
}

#[test]
fn entry_jump_and_restore_with_data_writes() {
    check(Patch::EntryJump, true);
}

/// A thread spinning in `jmp $` (HotSpot's `NativeCall::replace_mt_safe` parks callers on
/// that while it rewrites a call) or in any loop that is one block (its back edge a branch
/// inside the translation, no link a drop could undo) must leave when another thread rewrites
/// the loop's code. Before XS1 the drop restored links only and the thread spun on in the
/// dropped translation for good.
#[test]
fn a_thread_spinning_in_code_another_thread_rewrites_leaves() {
    let _g = setup();
    let m = map();
    let code = m + 0x100;
    // jmp $; then the exit at code + 8
    put64(
        code,
        u64::from_le_bytes([0xeb, 0xfe, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    );
    let j = translator(&[code + 8]);
    let done = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let (j, done) = (j.clone(), &done);
        let h = sc.spawn(move || {
            let mut th = JitThread::new(j);
            let r = run(&mut th, code, code + 8);
            done.store(true, Ordering::SeqCst);
            r
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !done.load(Ordering::SeqCst),
            "the spinner left before the rewrite"
        );
        // mov eax, 7; nop x3 (one 8-byte store), falling through to the exit
        put64(code, Patch::entry_code(7));
        let t = Instant::now();
        while !done.load(Ordering::SeqCst) {
            if t.elapsed() > Duration::from_secs(10) {
                eprintln!("xmod: the spinner never left the rewritten jmp $ (10 s): FAIL");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(h.join().unwrap(), Ok(7));
    });
    drop(j);
    unmap(m);
}

/// OPT-X64 MMXWARM: a thread spinning in an MMX loop whose
/// back edge takes the warm loop head (past the entry's run prologue and suspend check) must
/// leave when another thread rewrites the loop's code, as the plain self-loop above does,
/// with the full MMX set (MMXV, MMXWB, MMXR) or the warm head alone.
#[test]
fn a_thread_in_a_warm_mmx_loop_another_thread_rewrites_leaves() {
    use vmmate_x86::jit::MMX_WARM_HEADS;
    let _g = setup();
    let warm = Config {
        given_up_checks: true,
        mmx_lazy: true,
        mmx_warm: true,
        ..Config::default()
    };
    let full = Config {
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        statemap: true,
        ..warm
    };
    for (name, cfg) in [("warm", warm), ("full", full)] {
        let m = map();
        let code = m + 0x100;
        // paddw %mm1,%mm0; jmp (its own entry); then the exit at code + 8
        put64(
            code,
            u64::from_le_bytes([0x0f, 0xfd, 0xc1, 0xeb, 0xfb, 0x90, 0x90, 0x90]),
        );
        let j = SharedJit::new(cfg);
        j.lock().add_exit(code + 8);
        let heads = MMX_WARM_HEADS.load(Ordering::SeqCst);
        let done = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let (j, done) = (j.clone(), &done);
            let h = sc.spawn(move || {
                let mut th = JitThread::new(j);
                let r = run(&mut th, code, code + 8);
                done.store(true, Ordering::SeqCst);
                r
            });
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !done.load(Ordering::SeqCst),
                "{name}: the spinner left before the rewrite"
            );
            assert!(
                MMX_WARM_HEADS.load(Ordering::SeqCst) > heads,
                "{name}: the loop took no warm head: the case does not test what it says"
            );
            // mov eax, 7; nop x3 (one 8-byte store), falling through to the exit
            put64(code, Patch::entry_code(7));
            let t = Instant::now();
            while !done.load(Ordering::SeqCst) {
                if t.elapsed() > Duration::from_secs(10) {
                    eprintln!(
                        "xmod: {name}: the spinner never left the rewritten MMX loop (10 s): FAIL"
                    );
                    std::process::exit(1);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(h.join().unwrap(), Ok(7), "{name}");
        });
        drop(j);
        unmap(m);
    }
}

/// A guest fault taken in a block that another thread's write already dropped (the thread is
/// still inside the old translation: a loop, or descheduled mid-block) must report the
/// faulting instruction's address. Windows and Wine resume a resolved fault there (a stack
/// guard page, HotSpot's safepoint poll and implicit null checks map the pc to a handler):
/// before XS1 a dropped block had no host-to-guest map, and the fault reported whatever rip
/// the thread last entered generated code at (a stale context: HotSpot's "AV in compiled code").
/// The loop: `nop`, 60 x `test [rsi], eax` (a safepoint poll on the page at rsi), `jmp`
/// back: one block. Another thread writes data in the loop's page (drop), then arms the poll
/// page (no access).
#[test]
fn a_fault_in_code_dropped_by_another_threads_write_reports_its_instruction() {
    let _g = setup();
    for round in 0..8 {
        let m = map();
        let poll = map();
        let (code, data) = (m + 0x100, m + 0x800);
        let mut body = vec![0x90u8];
        for _ in 0..60 {
            body.extend_from_slice(&[0x85, 0x06]);
        }
        let back = (code as i64 - (code + body.len() as u64 + 2) as i64) as i8;
        body.extend_from_slice(&[0xeb, back as u8]);
        put(code, &body);
        let j = translator(&[]);
        std::thread::scope(|sc| {
            let j = j.clone();
            let h = sc.spawn(move || {
                let mut th = JitThread::new(j);
                let mut stack = [0u64; 64];
                let mut cpu = CpuState::new();
                cpu.rip = code;
                cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
                cpu.gpr[6] = poll;
                // SAFETY: the code and the poll page are ours; the run ends at the armed poll.
                let e = unsafe { th.run(&mut cpu) };
                (e, cpu.rip, cpu.fault_addr)
            });
            std::thread::sleep(Duration::from_millis(100));
            // a write in the loop's page (faults: the page holds the running translation)
            put64(data, round);
            // arm the poll
            // SAFETY: our own mapping.
            unsafe { libc::mprotect(poll as *mut _, page_size(), libc::PROT_NONE) };
            let (e, rip, addr) = h.join().unwrap();
            assert_eq!(
                e,
                Exit::Fault(vmmate_x86::Fault::PageFault),
                "round {round}"
            );
            assert_eq!(addr, poll, "round {round}: fault address");
            let k = rip.wrapping_sub(code + 1);
            assert!(
                rip > code && k < 120 && k % 2 == 0,
                "round {round}: the fault reported rip {rip:#x}, not one of the polls at {:#x}..{:#x} (the loop's entry is {code:#x})",
                code + 1,
                code + 121
            );
        });
        drop(j);
        unmap(poll);
        unmap(m);
    }
}

static HOOK_CODE_PAGE: AtomicU64 = AtomicU64::new(0);
static HOOK_POLL: AtomicU64 = AtomicU64::new(0);

/// The block-entry hook of `Config::trace_blocks` (runs on the thread entering the block, past
/// its safe point): once, another thread writes data in the block's page (dropping the block
/// this thread is inside) and the poll page is armed.
extern "C" fn drop_while_inside() {
    let page = HOOK_CODE_PAGE.swap(0, Ordering::SeqCst);
    if page == 0 {
        return;
    }
    std::thread::spawn(move || put64(page + 0x800, 1))
        .join()
        .unwrap();
    // SAFETY: the test's own mapping.
    unsafe {
        libc::mprotect(
            HOOK_POLL.load(Ordering::SeqCst) as *mut _,
            page_size(),
            libc::PROT_NONE,
        )
    };
}

/// The same without a loop, so without help from the kick: the thread is inside the block
/// (past its entry, as one descheduled mid-block) when another thread's write drops it, and its
/// next instruction faults. The fault must report that instruction, not the block's entry.
#[test]
fn a_fault_in_a_block_dropped_while_the_thread_is_inside_reports_its_instruction() {
    let _g = setup();
    let m = map();
    let poll = map();
    let code = m + 0x100;
    // nop; test [rsi], eax; (the exit)
    put(code, &[0x90, 0x85, 0x06]);
    let cfg = Config {
        trace_blocks: true,
        ..Config::default()
    };
    let j = SharedJit::new(cfg);
    j.lock().add_exit(code + 3);
    HOOK_POLL.store(poll, Ordering::SeqCst);
    HOOK_CODE_PAGE.store(m, Ordering::SeqCst);
    vmmate_x86::jit::TRACE_HOOK.store(
        drop_while_inside as extern "C" fn() as usize,
        Ordering::SeqCst,
    );
    let mut th = JitThread::new(j.clone());
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = code;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    cpu.gpr[6] = poll;
    // SAFETY: the code and the poll page are ours.
    let e = unsafe { th.run(&mut cpu) };
    vmmate_x86::jit::TRACE_HOOK.store(0, Ordering::SeqCst);
    assert_eq!(
        HOOK_CODE_PAGE.load(Ordering::SeqCst),
        0,
        "the hook never ran"
    );
    assert_eq!(e, Exit::Fault(vmmate_x86::Fault::PageFault));
    assert_eq!(cpu.fault_addr, poll);
    assert_eq!(
        cpu.rip,
        code + 1,
        "the fault in the dropped block reported rip {:#x}, not its test instruction (the block's entry is {code:#x})",
        cpu.rip
    );
    drop((th, j));
    unmap(poll);
    unmap(m);
}

/// An instruction that is not its block's first, within 15 bytes of the end
/// of a tracked page whose neighbour is given up. The translator and publish must agree on
/// whether it may lie in the given-up page (smc::given_up_inst), or the block is refused and
/// translated again without end (it overflowed the stack under the translation lock).
#[test]
fn an_instruction_reaching_into_a_given_up_page_is_translated_once() {
    let _g = setup();
    let ps = page_size();
    // SAFETY: a fresh anonymous mapping of our own (two pages).
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    let m = m as u64;
    let b = m + ps as u64;
    // page B: code (so it is tracked) and data next to it, written until B is given up
    let (b_code, b_data) = (b + 0x100, b + 0x800);
    mov_eax(b_code, 7);
    // page A's last 16 bytes: mov eax, 1 at -16, nops at -11..-9, the exit at -8
    let a_code = b - 16;
    put(a_code, &[0xb8, 1, 0, 0, 0, 0x90, 0x90, 0x90]);
    let j = translator(&[b_code + 7, b - 8]);
    let mut th = JitThread::new(j.clone());
    let before = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..smc::MAX_FAULTS as u64 + 8 {
        assert_eq!(run(&mut th, b_code, b_code + 7), Ok(7));
        put64(b_data, k);
    }
    assert!(
        smc::GIVE_UPS.load(Ordering::Relaxed) > before,
        "page B was never given up: the case does not test what it says"
    );
    // the block at b-16 is published at its first translation: no refusal (the block end and
    // publish agree on where its instructions may lie)
    let retries = vmmate_x86::jit::GIVEN_UP_RETRIES.load(Ordering::Relaxed);
    for _ in 0..3 {
        assert_eq!(run(&mut th, a_code, b - 8), Ok(1));
    }
    assert_eq!(
        vmmate_x86::jit::GIVEN_UP_RETRIES.load(Ordering::Relaxed),
        retries,
        "the block at b-16 was refused at publish and translated again"
    );
    drop((th, j));
    // SAFETY: our own mapping, no translator left.
    unsafe { libc::munmap(m as *mut _, 2 * ps) };
}

/// HotSpot on x64 patches live code with plain stores and then runs its ICache stub: an
/// mfence-fenced CLFLUSH loop over the patched lines (CLFLUSHOPT in JDK 25 when the CPU has
/// it). In a page that stopped being write-protected the stores raise nothing, so the flush is
/// what must drop the line's translations: a thread already running that code must see each
/// patch, with the given-up pages' entry check off (the product default).
#[test]
fn a_flushed_patch_in_a_given_up_page_reaches_running_threads() {
    flushed_patch(false);
}

/// The same with the patcher's instructions run by the interpreter (MXCSR with DAZ and no FTZ,
/// which FPCR cannot express, so the run loop interprets every instruction).
#[test]
fn a_flush_run_by_the_interpreter_reaches_running_threads() {
    flushed_patch(true);
}

fn flushed_patch(interp: bool) {
    let _g = setup();
    let m = map();
    // the patched immediate is 4-aligned (one store) and starts a 64-byte line the block's
    // first byte is not in
    let (code, data) = (m + 0xff, m + 0x800);
    mov_eax(code, 1);
    let p = map();
    // mov [rdi], esi; clflush [rdi] / clflushopt [rdi], alternating
    put(p, &[0x89, 0x37, 0x0f, 0xae, 0x3f]);
    put(p + 0x40, &[0x89, 0x37, 0x66, 0x0f, 0xae, 0x3f]);
    let j = SharedJit::new(Config {
        given_up_checks: false,
        ..Config::default()
    });
    for e in [code + 7, p + 5, p + 0x46] {
        j.lock().add_exit(e);
    }
    let mut th = JitThread::new(j.clone());
    let before = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..smc::MAX_FAULTS as u64 + 8 {
        assert_eq!(run(&mut th, code, code + 7), Ok(1));
        put64(data, k);
    }
    assert!(
        smc::GIVE_UPS.load(Ordering::Relaxed) > before,
        "the page was never given up: the case does not test what it says"
    );
    let flushed = vmmate_x86::jit::FLUSHED_LINES.load(Ordering::Relaxed);
    let daz = vmmate_x86::jit::DAZ_STEPS.load(Ordering::Relaxed);
    let stop = AtomicBool::new(false);
    let want = AtomicU64::new(1);
    let seen = AtomicU64::new(0);
    let bad = std::sync::Mutex::new(None::<String>);
    std::thread::scope(|sc| {
        {
            let (j, stop, want, seen, bad) = (j.clone(), &stop, &want, &seen, &bad);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::SeqCst) {
                    let w = want.load(Ordering::SeqCst);
                    match run(&mut th, code, code + 7) {
                        Ok(v) if v >= w => seen.store(v, Ordering::SeqCst),
                        r => {
                            bad.lock().unwrap().get_or_insert(format!(
                                "ran {r:?} after the flushed patch to {w} was published"
                            ));
                            stop.store(true, Ordering::SeqCst);
                        }
                    }
                }
            });
        }
        for v in 2..20u32 {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let at = if v % 2 == 0 { p } else { p + 0x40 };
            let mut stack = [0u64; 64];
            let mut cpu = CpuState::new();
            cpu.rip = at;
            cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
            cpu.gpr[7] = code + 1;
            cpu.gpr[6] = v as u64;
            if interp {
                cpu.mxcsr = 0x1f80 | 0x40;
            }
            // SAFETY: the patcher and the code lie in our mappings, the stack is ours.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(at + if v % 2 == 0 { 5 } else { 6 }));
            want.store(v as u64, Ordering::SeqCst);
            let t = Instant::now();
            while seen.load(Ordering::SeqCst) < v as u64 && !stop.load(Ordering::SeqCst) {
                if t.elapsed() > Duration::from_secs(10) {
                    bad.lock().unwrap().get_or_insert(format!(
                        "the running thread never saw the flushed patch to {v} (it still returns {})",
                        seen.load(Ordering::SeqCst)
                    ));
                    stop.store(true, Ordering::SeqCst);
                }
                std::thread::yield_now();
            }
        }
        stop.store(true, Ordering::SeqCst);
    });
    if let Some(m) = bad.into_inner().unwrap() {
        panic!("{m}");
    }
    assert!(
        vmmate_x86::jit::FLUSHED_LINES.load(Ordering::Relaxed) > flushed,
        "no flush dropped a line"
    );
    assert_eq!(
        vmmate_x86::jit::DAZ_STEPS.load(Ordering::Relaxed) > daz,
        interp,
        "the patcher did not run where the case says (interpreter: {interp})"
    );
    drop((th, j));
    unmap(p);
    unmap(m);
}

/// The same patch with tier 2 on (`VMMATE_X86_TIER2`, review B M1): the patcher's loop is
/// profiled, so its second iteration (the first to store to the code) runs in the tier-2
/// profiler's interpreter. The profile stops at the CLFLUSH, which the run loop then executes
/// and which drops the line; interpreted inside the profile, the flush was noted and never acted
/// on, and another thread kept running the old translation.
#[test]
fn a_flush_in_a_tier2_profiled_loop_reaches_other_threads() {
    let _g = setup();
    let m = map();
    let (code, data) = (m + 0xff, m + 0x800);
    mov_eax(code, 1);
    let p = map();
    // L: mov [rdi], esi; clflush [rdi]; mov rdi, rbx; dec ecx; jnz L
    // (the first iteration stores to data, the second to the code)
    put(
        p,
        &[
            0x89, 0x37, 0x0f, 0xae, 0x3f, 0x48, 0x89, 0xdf, 0xff, 0xc9, 0x75, 0xf4,
        ],
    );
    let j = SharedJit::new(Config {
        given_up_checks: false,
        tier2: 32,
        ..Config::default()
    });
    for e in [code + 7, p + 12] {
        j.lock().add_exit(e);
    }
    let mut th = JitThread::new(j.clone());
    let before = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..smc::MAX_FAULTS as u64 + 8 {
        assert_eq!(run(&mut th, code, code + 7), Ok(1));
        put64(data, k);
    }
    assert!(
        smc::GIVE_UPS.load(Ordering::Relaxed) > before,
        "the page was never given up: the case does not test what it says"
    );
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = p;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    cpu.gpr[7] = data;
    cpu.gpr[3] = code + 1;
    cpu.gpr[6] = 7;
    cpu.gpr[1] = 2;
    // SAFETY: the patcher and the code lie in our mappings, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(p + 12));
    let profiled = format!("profile {p:#x}");
    assert!(
        vmmate_x86::jit::tier2_log()
            .iter()
            .any(|l| l.starts_with(&profiled)),
        "the patcher's loop was never profiled: the case does not test what it says"
    );
    let other = std::thread::scope(|sc| {
        sc.spawn(|| run(&mut JitThread::new(j.clone()), code, code + 7))
            .join()
            .unwrap()
    });
    assert_eq!(
        other,
        Ok(7),
        "another thread ran the translation from before the flushed patch"
    );
    drop((th, j));
    unmap(p);
    unmap(m);
}
