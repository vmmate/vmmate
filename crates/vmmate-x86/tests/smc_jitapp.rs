//! XPERF-JITAPP (`Config::jitapp`, `VMMATE_X86_JITAPP=1`; docs/designs/x86-jitapp.md): a JIT
//! guest (V8, .NET) writes new code into pages that already hold hot translated code, so each
//! write fault drops every block of the page. With the switch on, those blocks are parked with
//! their host code and revived at their next miss when their guest bytes are unchanged, instead
//! of being translated again. These tests run V8's patterns on one code page with several
//! threads: new code objects appended next to hot functions, a jump-table slot patched while
//! other threads call through it, and data written next to code. Results must be the same with
//! the switch off and on; the `bench_*` tests (ignored: run them one per process, with
//! `VMMATE_X86_LOCKPROF=1`) print the costs of each arm. Its own test binary: smc and the
//! fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use vmmate_x86::jit::{
    self, Config, JitThread, PUBLISH_HOOK, SharedJit, coverage, fault, lockprof, smc,
};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, testkit};

/// The tests share the fault handler and the smc table: one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

// The page's layout (offsets; the page is at least 4 KiB).
const MAIN: u64 = 0x000;
/// Eight leaf functions, 16 bytes apart: `add eax, i + 1; ret`.
const F: u64 = 0x100;
const NF: u64 = 8;
/// A V8 jump-table slot: `jmp rel32; int3 x3`, aimed at FA or FB.
const SLOT: u64 = 0x200;
const FA: u64 = 0x220;
const FB: u64 = 0x230;
/// `call SLOT; jmp EXIT`.
const CALL_SLOT: u64 = 0x240;
/// New code objects, 32 bytes each: 26 NOPs, `mov eax, v; ret`.
const TAIL: u64 = 0x400;
const TAIL_END: u64 = 0xe00;
const OBJ: u64 = 32;
/// A data word next to the code (a code object's header).
const DATA: u64 = 0xf00;
const EXIT: u64 = 0xff0;

fn page_size() -> u64 {
    smc::page_size()
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size() as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// Plain byte stores (each faults while the page is write-protected, as a guest's would).
fn put(at: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

fn rel32(from_end: u64, to: u64) -> [u8; 4] {
    (to.wrapping_sub(from_end) as u32).to_le_bytes()
}

/// `e8/e9 rel32` at `at` to `to`.
fn branch(op: u8, at: u64, to: u64) -> [u8; 5] {
    let r = rel32(at + 5, to);
    [op, r[0], r[1], r[2], r[3]]
}

/// The page's code: MAIN calls the eight functions `iters` times, then leaves at EXIT
/// (eax = iters * 36).
fn build(p: u64, iters: u32) {
    let mut m = vec![0xb9];
    m.extend_from_slice(&iters.to_le_bytes());
    let l = p + MAIN + 5;
    for i in 0..NF {
        let at = p + MAIN + m.len() as u64;
        m.extend_from_slice(&branch(0xe8, at, p + F + 16 * i));
    }
    // dec ecx; jnz L
    m.extend_from_slice(&[0xff, 0xc9]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&[0x75, (l.wrapping_sub(at + 2)) as u8]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&branch(0xe9, at, p + EXIT));
    put(p + MAIN, &m);
    for i in 0..NF {
        let mut f = vec![0x05];
        f.extend_from_slice(&(i as u32 + 1).to_le_bytes());
        f.push(0xc3);
        put(p + F + 16 * i, &f);
    }
    put(p + FA, &[0xb8, 1, 0, 0, 0, 0xc3]);
    put(p + FB, &[0xb8, 2, 0, 0, 0, 0xc3]);
    aim_slot(p, p + FA);
    let mut c = branch(0xe8, p + CALL_SLOT, p + SLOT).to_vec();
    c.extend_from_slice(&branch(0xe9, p + CALL_SLOT + 5, p + EXIT));
    put(p + CALL_SLOT, &c);
}

/// Patch the slot as V8 does: one 8-byte store of `jmp rel32; int3 x3`.
fn aim_slot(p: u64, to: u64) {
    let r = rel32(p + SLOT + 5, to);
    let w = u64::from_le_bytes([0xe9, r[0], r[1], r[2], r[3], 0xcc, 0xcc, 0xcc]);
    // SAFETY: inside our mapping, 8-byte aligned.
    unsafe { std::ptr::write_volatile((p + SLOT) as *mut u64, w) };
}

/// A new code object at `at`: 26 NOPs, `mov eax, v; ret`, written one byte at a time.
fn code_object(at: u64, v: u32) {
    let mut o = vec![0x90u8; 26];
    o.push(0xb8);
    o.extend_from_slice(&v.to_le_bytes());
    o.push(0xc3);
    put(at, &o);
}

fn translator(p: u64, jitapp: bool) -> Arc<SharedJit> {
    let j = SharedJit::new(Config {
        jitapp,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    j
}

/// Run from `rip` until EXIT (a `ret` at the outermost level returns there too); eax.
fn run(th: &mut JitThread, p: u64, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    stack[56] = p + EXIT;
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(p + EXIT));
    cpu.gpr[0]
}

fn unmap(p: u64) {
    // SAFETY: our own mapping.
    unsafe { libc::munmap(p as *mut _, page_size() as usize) };
}

fn counts() -> [u64; 6] {
    [
        coverage::TRANSLATED_BLOCKS.load(Ordering::Relaxed),
        smc::WRITE_FAULTS.load(Ordering::Relaxed),
        jit::JITAPP_PARKED.load(Ordering::Relaxed),
        jit::JITAPP_REVIVED.load(Ordering::Relaxed),
        jit::JITAPP_STALE.load(Ordering::Relaxed),
        jit::JITAPP_REFUSED.load(Ordering::Relaxed),
    ]
}

/// `VMMATE_X86_LEVERS_FORCE=jitapp` (the smc tests' switch-on pass): every translator here
/// has the switch on, its off arm too.
fn forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "jitapp"))
}

fn delta(a: [u64; 6], b: [u64; 6]) -> [u64; 6] {
    std::array::from_fn(|k| b[k] - a[k])
}

/// A data write next to hot code drops it; the next run revives it (no translation) with the
/// switch on, translates it again with the switch off; the result is the same.
#[test]
fn a_data_write_next_to_code_revives_its_blocks() {
    let _g = setup();
    for on in [false, true] {
        let p = map();
        build(p, 3);
        let j = translator(p, on);
        let mut th = JitThread::new(j.clone());
        // first run: translated; a write makes the page WRITTEN; the second run's
        // translations are the ones kept
        assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
        put(p + DATA, &[1]);
        assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
        let c0 = counts();
        put(p + DATA, &[2]);
        assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
        let d = delta(c0, counts());
        assert_eq!(d[1], 1, "one write fault (on {on})");
        if on || forced() {
            assert!(d[2] >= 3 && d[3] >= 3, "blocks parked and revived: {d:?}");
            assert_eq!(d[0], 0, "nothing translated again: {d:?}");
        } else {
            assert_eq!(d[2] + d[3], 0, "nothing parked with the switch off: {d:?}");
            assert!(d[0] >= 3, "translated again: {d:?}");
        }
        drop((th, j));
        unmap(p);
    }
}

/// A function rewritten in place: its parked block must not come back (the new code runs);
/// the blocks whose bytes did not change do come back.
#[test]
fn a_changed_block_is_translated_again() {
    let _g = setup();
    for on in [false, true] {
        let p = map();
        build(p, 2);
        let j = translator(p, on);
        let mut th = JitThread::new(j.clone());
        assert_eq!(run(&mut th, p, p + MAIN), 2 * 36);
        put(p + DATA, &[1]);
        assert_eq!(run(&mut th, p, p + MAIN), 2 * 36);
        let c0 = counts();
        // f0: add eax, 1 -> add eax, 101
        put(p + F + 1, &[101]);
        assert_eq!(
            run(&mut th, p, p + MAIN),
            2 * 136,
            "stale code ran (on {on})"
        );
        let d = delta(c0, counts());
        if on {
            assert!(d[4] >= 1, "the changed block was refused: {d:?}");
            assert!(d[3] >= 2, "the others came back: {d:?}");
        }
        // and again after the next write elsewhere
        put(p + DATA, &[2]);
        assert_eq!(run(&mut th, p, p + MAIN), 2 * 136);
        drop((th, j));
        unmap(p);
    }
}

/// The switch shapes no translation: every block of the page translates to the same code
/// with it off and on (per-translation host values masked).
#[test]
fn the_switch_changes_no_generated_code() {
    let _g = setup();
    let p = map();
    build(p, 2);
    code_object(p + TAIL, 7);
    let j = translator(p, false);
    let mut g = j.lock();
    let mut n = 0;
    for rip in [
        p + MAIN,
        p + MAIN + 5,
        p + F,
        p + F + 16 * 7,
        p + SLOT,
        p + FA,
        p + CALL_SLOT,
        p + TAIL,
    ] {
        assert!(g.jitapp_same_code(rip), "{rip:#x} translates differently");
        n += 1;
    }
    assert_eq!(n, 8);
    drop(g);
    drop(j);
    unmap(p);
}

/// Shared state of the multi-threaded kernels.
struct Mt {
    p: u64,
    stop: AtomicBool,
    failed: std::sync::Mutex<Option<String>>,
    runs: AtomicU64,
}

impl Mt {
    fn new(p: u64) -> Self {
        Mt {
            p,
            stop: AtomicBool::new(false),
            failed: std::sync::Mutex::new(None),
            runs: AtomicU64::new(0),
        }
    }

    fn fail(&self, msg: String) {
        self.failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(msg);
        self.stop.store(true, Ordering::SeqCst);
    }

    fn finish(self) -> u64 {
        if let Some(msg) = self.failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            panic!("{msg}");
        }
        self.runs.load(Ordering::Relaxed)
    }
}

/// Runner threads call MAIN (`iters` loop) while a writer appends `objects` new code objects
/// next to it, each run once by the writer right after it is written (V8 compiles, then
/// runs). Returns (wall time, runner runs).
fn append_kernel(on: bool, runners: usize, objects: u32, iters: u32) -> (std::time::Duration, u64) {
    let p = map();
    build(p, iters);
    let j = translator(p, on);
    let mt = Mt::new(p);
    let t0 = std::time::Instant::now();
    std::thread::scope(|sc| {
        for k in 0..runners {
            let (j, mt) = (j.clone(), &mt);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !mt.stop.load(Ordering::SeqCst) {
                    let r = run(&mut th, mt.p, mt.p + MAIN);
                    if r != u64::from(iters) * 36 {
                        mt.fail(format!("runner {k}: {r} (want {})", iters * 36));
                    }
                    mt.runs.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let mut th = JitThread::new(j.clone());
        let slots = (TAIL_END - TAIL) / OBJ;
        for v in 0..objects {
            if mt.stop.load(Ordering::SeqCst) {
                break;
            }
            let at = p + TAIL + OBJ * (u64::from(v) % slots);
            code_object(at, v);
            let r = run(&mut th, p, at);
            if r != u64::from(v) {
                mt.fail(format!("code object {v} at {at:#x} returned {r}"));
            }
        }
        mt.stop.store(true, Ordering::SeqCst);
    });
    let wall = t0.elapsed();
    drop(j);
    unmap(p);
    (wall, mt.finish())
}

/// Wait until every runner finished a run that started at `round` or later (bounded).
fn wait_round(mt: &Mt, seen: &[AtomicU32], round: u32) -> bool {
    let t = std::time::Instant::now();
    while seen.iter().any(|s| s.load(Ordering::SeqCst) < round) {
        if mt.stop.load(Ordering::SeqCst) {
            return false;
        }
        if t.elapsed().as_secs() >= 30 {
            mt.fail(format!("a runner made no progress (round {round})"));
            return false;
        }
        std::thread::yield_now();
    }
    true
}

/// Runner threads call through the jump-table slot while a writer re-aims it `rounds` times
/// (FB, FA, FB, ...): a run that starts after a patch is published must see it.
/// Returns (wall time, runner runs).
fn slot_kernel(on: bool, runners: usize, rounds: u32) -> (std::time::Duration, u64) {
    let p = map();
    build(p, 1);
    let j = translator(p, on);
    // `begun`: the round whose patch may have landed (set before it); `cur`: the round whose
    // patch has landed (set after it)
    let begun = AtomicU32::new(1);
    let cur = AtomicU32::new(1);
    let mt = Mt::new(p);
    let seen: Vec<AtomicU32> = (0..runners).map(|_| AtomicU32::new(0)).collect();
    let t0 = std::time::Instant::now();
    std::thread::scope(|sc| {
        for (k, seen) in seen.iter().enumerate() {
            let (j, mt, cur, begun) = (j.clone(), &mt, &cur, &begun);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !mt.stop.load(Ordering::SeqCst) {
                    let round = cur.load(Ordering::SeqCst);
                    let r = run(&mut th, mt.p, mt.p + CALL_SLOT);
                    // (the next round's patch may have landed during the run, before `cur`
                    // names it: its aim is allowed too)
                    std::sync::atomic::fence(Ordering::SeqCst);
                    let want = if round % 2 == 1 { 1 } else { 2 };
                    if r != want && begun.load(Ordering::SeqCst) == round {
                        mt.fail(format!(
                            "runner {k}: stale slot: {r} in round {round} (jitapp {on}; page {})",
                            smc::audit(mt.p + SLOT)
                        ));
                    }
                    mt.runs.fetch_add(1, Ordering::Relaxed);
                    seen.store(round, Ordering::SeqCst);
                }
            });
        }
        for round in 2..=rounds + 1 {
            begun.store(round, Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            aim_slot(p, if round % 2 == 1 { p + FA } else { p + FB });
            cur.store(round, Ordering::SeqCst);
            if !wait_round(&mt, &seen, round) {
                break;
            }
        }
        mt.stop.store(true, Ordering::SeqCst);
    });
    let wall = t0.elapsed();
    drop(j);
    unmap(p);
    (wall, mt.finish())
}

/// Runner threads call MAIN while a writer stores `writes` data words next to it, waiting
/// for every runner to finish a run after each (V8 writing a code object's header). Fewer
/// than `smc::MAX_FAULTS` rounds: the page is not given up. Returns (wall time, runner runs).
fn data_kernel(on: bool, runners: usize, writes: u32, iters: u32) -> (std::time::Duration, u64) {
    assert!(writes < smc::MAX_FAULTS);
    let p = map();
    build(p, iters);
    let j = translator(p, on);
    let mt = Mt::new(p);
    let seen: Vec<AtomicU32> = (0..runners).map(|_| AtomicU32::new(0)).collect();
    let cur = AtomicU32::new(0);
    let t0 = std::time::Instant::now();
    std::thread::scope(|sc| {
        for (k, seen) in seen.iter().enumerate() {
            let (j, mt, cur) = (j.clone(), &mt, &cur);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !mt.stop.load(Ordering::SeqCst) {
                    let w = cur.load(Ordering::SeqCst);
                    let r = run(&mut th, mt.p, mt.p + MAIN);
                    if r != u64::from(iters) * 36 {
                        mt.fail(format!("runner {k}: {r}"));
                    }
                    mt.runs.fetch_add(1, Ordering::Relaxed);
                    seen.store(w, Ordering::SeqCst);
                }
            });
        }
        for w in 1..=writes {
            // SAFETY: inside our mapping, 8-byte aligned.
            unsafe { std::ptr::write_volatile((p + DATA) as *mut u64, u64::from(w)) };
            cur.store(w, Ordering::SeqCst);
            if !wait_round(&mt, &seen, w) {
                break;
            }
        }
        mt.stop.store(true, Ordering::SeqCst);
    });
    let wall = t0.elapsed();
    drop(j);
    unmap(p);
    (wall, mt.finish())
}

/// Stress, both arms: new code next to hot code with three runners.
#[test]
fn appended_code_with_runners() {
    let _g = setup();
    for on in [false, true] {
        append_kernel(on, 3, 120, 20);
    }
}

/// Stress, both arms: the slot patched under three runners calling through it.
#[test]
fn slot_patched_under_runners() {
    let _g = setup();
    for on in [false, true] {
        slot_kernel(on, 3, 150);
    }
}

/// A pause of 0 to ~20 µs at each publish, before its pages are protected (`PUBLISH_HOOK`):
/// widens every window between a translation's read of the guest bytes and its publish.
extern "C" fn jitter(_rip: u64) {
    static SEED: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut x = SEED.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    x ^= x >> 31;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    match x % 4 {
        0 => {}
        1 => std::thread::yield_now(),
        _ => {
            for _ in 0..(x >> 40) % 4000 {
                std::hint::spin_loop();
            }
        }
    }
}

/// `slot_patched_under_runners` with the publish window widened and many more rounds
/// (under load it caught the check itself reading the next round's aim as stale):
/// `[SLOT_RACE_ARM=on|off] [SLOT_RACE_RUNNERS=n] [SLOT_RACE_ROUNDS=n] <bin> --ignored --exact
/// slot_race_widened`.
#[test]
#[ignore]
fn slot_race_widened() {
    let _g = setup();
    PUBLISH_HOOK.store(jitter as extern "C" fn(u64) as usize, Ordering::SeqCst);
    let arms: &[bool] = match std::env::var("SLOT_RACE_ARM").as_deref() {
        Ok("on") => &[true],
        Ok("off") => &[false],
        _ => &[false, true],
    };
    let env = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (runners, rounds) = (env("SLOT_RACE_RUNNERS", 3), env("SLOT_RACE_ROUNDS", 2000));
    for &on in arms {
        slot_kernel(on, runners, rounds as u32);
    }
    PUBLISH_HOOK.store(0, Ordering::SeqCst);
}

/// Stress, both arms: data written next to the code three runners run.
#[test]
fn data_next_to_code_with_runners() {
    let _g = setup();
    for on in [false, true] {
        data_kernel(on, 3, 40, 20);
    }
}

fn report(name: &str, on: bool, c0: [u64; 6], wall: std::time::Duration, runs: u64) {
    let d = delta(c0, counts());
    println!(
        "jitapp-bench {name} {}: wall {:.1} ms runner runs {runs} translations {} write faults {} parked {} revived {} stale {} refused {}",
        if on { "on" } else { "off" },
        wall.as_secs_f64() * 1e3,
        d[0],
        d[1],
        d[2],
        d[3],
        d[4],
        d[5]
    );
    println!("{}", lockprof::line());
}

/// The arm of a `bench_*` run: `JITAPP_BENCH_ARM=on` or off.
fn bench_arm() -> bool {
    std::env::var("JITAPP_BENCH_ARM").as_deref() == Ok("on")
}

/// `JITAPP_BENCH_ARM=on|off VMMATE_X86_LOCKPROF=1 <bin> --ignored --exact bench_append`
#[test]
#[ignore]
fn bench_append() {
    let _g = setup();
    let on = bench_arm();
    let c0 = counts();
    let (wall, runs) = append_kernel(on, 3, 400, 50);
    report("append", on, c0, wall, runs);
}

#[test]
#[ignore]
fn bench_slot() {
    let _g = setup();
    let on = bench_arm();
    let c0 = counts();
    let (wall, runs) = slot_kernel(on, 3, 300);
    report("slot", on, c0, wall, runs);
}

#[test]
#[ignore]
fn bench_data() {
    let _g = setup();
    let on = bench_arm();
    let c0 = counts();
    let (wall, runs) = data_kernel(on, 3, 60, 50);
    report("data", on, c0, wall, runs);
}

// --- Signal context (J-L3): a write fault's drop runs in its signal handler.

/// Counts the process's allocations and frees while `COUNTING` is set (the tests here run one
/// at a time, and the measured write runs on the test's own thread with no other thread of
/// ours running). Plain atomics: the counting adds no frame to an allocation in the signal
/// handler beyond the call, on a stack with little room in debug builds.
struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static FREES: AtomicU64 = AtomicU64::new(0);

fn note(c: &AtomicU64) {
    if COUNTING.load(Ordering::Relaxed) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: every call goes to the system allocator; the counters are atomics.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        note(&ALLOCS);
        // SAFETY: the caller's contract.
        unsafe { std::alloc::System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
        note(&ALLOCS);
        // SAFETY: the caller's contract.
        unsafe { std::alloc::System.alloc_zeroed(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        note(&FREES);
        // SAFETY: the caller's contract.
        unsafe { std::alloc::System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
        note(&ALLOCS);
        note(&FREES);
        // SAFETY: the caller's contract.
        unsafe { std::alloc::System.realloc(p, l, n) }
    }
}

#[global_allocator]
static COUNTING_ALLOC: Counting = Counting;

/// The allocations and frees made while `f` runs.
fn allocations(f: impl FnOnce()) -> (u64, u64) {
    ALLOCS.store(0, Ordering::Relaxed);
    FREES.store(0, Ordering::Relaxed);
    COUNTING.store(true, Ordering::SeqCst);
    f();
    COUNTING.store(false, Ordering::SeqCst);
    (
        ALLOCS.load(Ordering::Relaxed),
        FREES.load(Ordering::Relaxed),
    )
}

/// A page with hot blocks, run, written next to its code and run again: the second write,
/// measured as `measure` does it, parks the blocks with the switch on (they were translated
/// after the page was written; the next run revives them). Until it, both arms did the same
/// (nothing parked at the first write), so the drop's own containers are in the same state.
/// Returns what `measure` returned and the counts' change over that write.
fn steady_write<T>(on: bool, measure: impl FnOnce(u64) -> T) -> (T, [u64; 6]) {
    let p = map();
    build(p, 3);
    let j = translator(p, on);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
    put(p + DATA, &[1]);
    assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
    let c0 = counts();
    let r = measure(p);
    let d = delta(c0, counts());
    assert_eq!(run(&mut th, p, p + MAIN), 3 * 36);
    drop((th, j));
    unmap(p);
    (r, d)
}

/// With the switch on, a write fault's drop (in its signal handler) makes no allocation or
/// free the switch-off drop does not make: parking moves blocks into room made at publish.
/// (The drop's own allocations, the switch off, are the base's: `smc_dropped`, `dead`,
/// the block's page list.)
#[test]
fn the_switch_adds_no_allocation_to_a_write_fault() {
    let _g = setup();
    let (off, _) = steady_write(false, |p| allocations(|| put(p + DATA, &[2])));
    let (on, d) = steady_write(true, |p| allocations(|| put(p + DATA, &[2])));
    eprintln!("write fault: allocations, frees: switch off {off:?}, on {on:?}; counts {d:?}");
    assert_eq!(d[1], 1, "one write fault: {d:?}");
    assert!(d[2] >= 3, "blocks parked in the measured fault: {d:?}");
    assert!(
        on.0 <= off.0 && on.1 <= off.1,
        "the switch allocates or frees in the write fault: off {off:?}, on {on:?}"
    );
}

/// The deepest stack a write fault's drop uses, signal frame included, on an alternate signal
/// stack of our own in place of the thread's (the handler is SA_ONSTACK: in a Rust thread on
/// Linux it runs on std's, SIGSTKSZ, 16 KiB on aarch64). Bytes from the top, and the size of
/// the thread's own alternate stack (0: none).
fn signal_stack_used(write: impl FnOnce()) -> (usize, usize) {
    const SIZE: usize = 64 << 10;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    // SAFETY: our mapping.
    unsafe { std::ptr::write_bytes(m as *mut u8, 0xa5, SIZE) };
    let ss = libc::stack_t {
        ss_sp: m,
        ss_flags: 0,
        ss_size: SIZE,
    };
    // SAFETY: a plain C struct, all zeroes valid.
    let mut old: libc::stack_t = unsafe { std::mem::zeroed() };
    // SAFETY: our mapping, live until the old stack is restored below.
    assert_eq!(unsafe { libc::sigaltstack(&ss, &mut old) }, 0);
    write();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::sigaltstack(&old, std::ptr::null_mut()) }, 0);
    // SAFETY: our mapping, no handler runs on it any more.
    let bytes = unsafe { std::slice::from_raw_parts(m as *const u8, SIZE) };
    let low = bytes.iter().position(|&b| b != 0xa5).unwrap_or(SIZE);
    // SAFETY: our mapping.
    unsafe { libc::munmap(m, SIZE) };
    let own = if old.ss_flags & libc::SS_DISABLE != 0 {
        0
    } else {
        old.ss_size
    };
    (SIZE - low, own)
}

/// A write fault, parking blocks or not, fits the smallest alternate signal stack an emulator
/// thread runs its handlers on with `HEADROOM` bytes to spare: the thread's own when it has one,
/// else the least the engine installs (jit::ALT_STACK_MIN, 64 KiB, or Wine's own signal stack,
/// 64 KiB less the TEB's 0x3800: jit/mod.rs `is_wine_signal_stack`). Debug builds, under qemu in
/// the pregate, are the deep ones: the first version overran std's 16 KiB stack there. (The
/// two arms are not compared with each other: the switch-on depth varies from run to run with
/// the drop's `dead` B-tree state, 11,664 to 12,224 bytes against 12,016 off in a debug build.)
#[test]
fn a_parking_write_fault_fits_the_signal_stack() {
    const HEADROOM: usize = 512;
    let _g = setup();
    let ((off, own_off), _) = steady_write(false, |p| signal_stack_used(|| put(p + DATA, &[2])));
    let ((on, own), d) = steady_write(true, |p| signal_stack_used(|| put(p + DATA, &[2])));
    eprintln!(
        "write fault: signal stack used: switch off {off} bytes, on {on} bytes (the thread's \
         own alternate stack: {own} bytes)"
    );
    assert!(d[2] >= 3, "blocks parked in the measured fault: {d:?}");
    assert!(on > 1024, "the handler ran on our stack ({on} bytes used)");
    let least = jit::ALT_STACK_MIN.min(0x1_0000 - 0x3800);
    for (arm, used, own) in [("off", off, own_off), ("on", on, own)] {
        let limit = if own > 0 { own } else { least };
        assert!(
            used + HEADROOM <= limit,
            "a write fault (switch {arm}) used {used} bytes of a {limit}-byte alternate signal stack"
        );
    }
}

/// The switches of the J-L5 test: JITAPP, DISPATCH2's return ring, REGION, and the call
/// continuations that keep a region's path going after its CALL.
const J_L5_LEVERS: &str = "jitapp,call_cont,dispatch2,region";
/// Where the J-L5 kernel's callee starts: a page of its own with 4 and 16 KiB pages.
const J_L5_F: usize = 0x4000;

/// A fresh anonymous mapping of `len` bytes (page aligned).
fn map_span(len: usize) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// The J-L5 kernel (x64, AT&T): a loop at `1:` that the region switch makes one tier-1 region
/// (an out-of-line path for its odd rounds, a side exit to `Lfar` past the window whose block
/// jumps back to the head through a link); every round calls `_f`, 16 KiB on (a page of its
/// own, which the drop leaves alone), through the return ring, and `_f` stores CL to `Lw` while
/// its caller's continuation is on the ring: a write fault that drops every block of the first
/// page, the region with it, after which `_f` goes on and its RET pops that ring entry. `Lw` is
/// a data byte (`stale` false) or the immediate of the ADD at the region's call continuation
/// (`stale` true).
fn ring_region_kernel(stale: bool) -> testkit::Object {
    let target = if stale { "Lw" } else { "Ld" };
    let src = format!(
        ".globl _p\n_p:\nxor %eax,%eax\n\
         1: test $1,%cl\njnz 3f\nadd $1,%eax\n\
         3: cmp $3,%ecx\nje Lfar\n\
         call _f\nadd $2,%eax\nLw = . - 1\n\
         2: dec %ecx\njnz 1b\njmp _done\n\
         .skip 2500, 0xcc\n\
         Lfar: add $7,%eax\njmp 2b\n\
         .p2align 6, 0xcc\n.globl _done\n_done: int3\n\
         Ld: .byte 0\n\
         .p2align 14, 0xcc\n.globl _f\n_f: add $3,%eax\nmovb %cl,{target}(%rip)\nret\n\
         .globl _e\n_e:\n"
    );
    testkit::assemble(&src).unwrap_or_else(|e| panic!("{src}: {e}"))
}

/// Run the kernel copied to the start of `p` from RCX = `iters` to `_done` with `emu`: EAX and
/// the kernel's bytes after the run.
fn ring_region_run(
    emu: &mut vmmate_x86::Emulator,
    p: u64,
    len: usize,
    iters: u64,
) -> (u64, Vec<u8>) {
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = p;
    cpu.gpr[1] = iters;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
    // SAFETY: the kernel lies in our mapping and touches only it and the stack, which is ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert!(matches!(e, Exit::Boundary(_)), "{e:?}");
    // SAFETY: inside our mapping.
    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, len) }.to_vec();
    (cpu.gpr[0] & 0xffff_ffff, bytes)
}

/// With JITAPP, DISPATCH2 (the return ring) and REGION on, a write
/// fault from a callee drops the tier-1 region whose CALL pushed the ring entry it will
/// return through, and the blocks are parked. With the bytes unchanged, the RET's ring entry
/// leads into the parked region, whose call continuation the drop turned into a branch to its
/// exit: the thread leaves, and the region is revived in place, not translated again. With the
/// continuation's own bytes rewritten, the ring entry and the far block's link back into the
/// old region must never run it: the region is refused as stale and the new code runs. Each
/// case ends as the interpreter does, on a mapping of its own.
#[test]
fn a_region_parked_under_a_ring_return_comes_back_or_goes() {
    let _g = setup();
    let cfg = Config::default()
        .with_levers(J_L5_LEVERS)
        .unwrap_or_else(|| panic!("levers {J_L5_LEVERS}"));
    for stale in [false, true] {
        let obj = ring_region_kernel(stale);
        let text = obj.text[obj.sym("p")..obj.sym("e")].to_vec();
        let done = (obj.sym("done") - obj.sym("p")) as u64;
        assert_eq!(obj.sym("f") - obj.sym("p"), J_L5_F, "the callee's page");
        let (pi, pj) = (map_span(2 * J_L5_F), map_span(2 * J_L5_F));
        // (the JIT's copy stands for a mapped PE image: tier-1 regions form only there)
        jit::test_image(pj, 2 * J_L5_F as u64);
        put(pi, &text);
        put(pj, &text);
        let mut interp =
            vmmate_x86::Emulator::with_config(vmmate_x86::Mode::Interp, Config::default());
        interp.add_exit(pi + done);
        let mut jit = vmmate_x86::Emulator::with_config(vmmate_x86::Mode::Jit, cfg);
        jit.add_exit(pj + done);
        let (r0, c0) = (jit::REGIONS.load(Ordering::Relaxed), counts());
        let mut seen = [0u64; 6];
        for round in 0..4 {
            let want = ring_region_run(&mut interp, pi, text.len(), 8);
            let c = counts();
            let got = ring_region_run(&mut jit, pj, text.len(), 8);
            let d = delta(c, counts());
            assert_eq!(got.0, want.0, "eax (stale {stale}, round {round}): {d:?}");
            assert!(
                got.1 == want.1,
                "the kernel's bytes (stale {stale}, round {round})"
            );
            if round > 0 {
                seen = std::array::from_fn(|k| seen[k] + d[k]);
            }
        }
        let d = delta(c0, counts());
        eprintln!(
            "J-L5 (stale {stale}): [translated, write faults, parked, revived, stale, refused] {d:?}, after round 0 {seen:?}"
        );
        // (tier 2 owns the loop when it is forced on, through the tier-2 pass's switch or the
        // tier2 lever: no tier-1 region forms there)
        assert!(
            jit::REGIONS.load(Ordering::Relaxed) > r0
                || std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
                || std::env::var("VMMATE_X86_LEVERS_FORCE")
                    .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2")),
            "no region formed (stale {stale})"
        );
        assert!(d[1] >= 4, "write faults (stale {stale}): {d:?}");
        assert!(seen[2] >= 1, "nothing parked (stale {stale}): {seen:?}");
        assert!(seen[3] >= 1, "nothing revived (stale {stale}): {seen:?}");
        if stale {
            assert!(
                seen[4] >= 1,
                "the rewritten region was not refused: {seen:?}"
            );
        }
        drop((interp, jit));
        // SAFETY: our own mappings.
        unsafe {
            libc::munmap(pi as *mut _, 2 * J_L5_F);
            libc::munmap(pj as *mut _, 2 * J_L5_F);
        }
    }
}

/// A block whose only state records come from `Tr::carried_entry` is kept,
/// parked across an SMC write fault, and revived when its bytes are written back (not
/// translated again); a guest fault inside its entry range after revive still applies the
/// preserved `FlagsAt::Nzcv` record and restores the exact flags. A block with epilogue
/// `Tr::carried_keep` records (identical `FlagsAt::Nzcv` records) stays unparked.
#[test]
fn a_carrier_entry_block_revives_and_restores_flags_at_a_fault() {
    if !jit::has_flagm() {
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        return;
    }
    let _g = setup();
    let cfg = Config::default()
        .with_levers("jitapp,fault_flags,statemap,flags2,nzcv_carrier,carrier_rec")
        .unwrap();
    let obj = testkit::assemble(
        ".globl _caller\n_caller:\n\
         add %r9,%r8\n\
         ret\n\
         .globl _exit\n_exit:\n\
         int3\n\
         .globl _entry\n_entry:\n\
         movl (%rdi),%ecx\n\
         addl %ecx,%eax\n\
         shl $2,%eax\n\
         ret\n\
         .globl _entry_alt\n_entry_alt:\n\
         movl (%rdi),%ecx\n\
         addl %ecx,%eax\n\
         shl $3,%eax\n\
         ret\n\
         .globl _epilogue\n_epilogue:\n\
         push %rbx\n\
         addl %ebx,%eax\n\
         pop %rbx\n\
         ret\n\
         .globl _end\n_end:\n",
    )
    .unwrap();
    let caller_code = obj.func("caller");
    let entry_code = obj.func("entry");
    let entry_alt = obj.func("entry_alt");
    let epilogue_code = obj.func("epilogue");
    assert_eq!(entry_code.len(), entry_alt.len());

    let (p_call, p_entry, p_neg) = (map(), map(), map());
    const CALLER: u64 = 0x000;
    const TARGET: u64 = 0x000;
    put(p_call + CALLER, caller_code);
    put(p_call + EXIT, &[0xcc]);
    put(p_entry + TARGET, entry_code);
    put(p_neg + TARGET, epilogue_code);

    let mut interp = Emulator::with_config(Mode::Interp, Config::default());
    interp.add_exit(p_entry + TARGET);
    let j = SharedJit::new(cfg);
    j.lock().add_exit(p_call + EXIT);
    let mut th = JitThread::new(j.clone());

    let val: u32 = 17;
    let run_cpu = |target: u64, rdi: u64, r8: u64, r9: u64, stack: &mut [u64; 64]| {
        stack[56] = target;
        stack[57] = p_call + EXIT;
        let mut cpu = CpuState::new();
        cpu.rip = p_call + CALLER;
        cpu.gpr[0] = 5;
        cpu.gpr[3] = 9;
        cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
        cpu.gpr[7] = rdi;
        cpu.gpr[8] = r8;
        cpu.gpr[9] = r9;
        cpu.set_rflags(0x202);
        cpu
    };
    let run_jit = |th: &mut JitThread, target: u64, rdi: u64, r8: u64, r9: u64| {
        let mut stack = [0u64; 64];
        let mut cpu = run_cpu(target, rdi, r8, r9, &mut stack);
        // SAFETY: mappings and stack belong to this test; `rdi` is either `&val` or unmapped 0x10.
        let exit = unsafe { th.run(&mut cpu) };
        (exit, cpu)
    };
    let run_interp = |interp: &mut Emulator, target: u64, rdi: u64, r8: u64, r9: u64| {
        let mut stack = [0u64; 64];
        let mut cpu = run_cpu(target, rdi, r8, r9, &mut stack);
        // SAFETY: as above.
        let exit = unsafe { interp.run(&mut cpu) };
        (exit, cpu)
    };

    let val_ptr = std::ptr::addr_of!(val) as u64;
    let (e, cpu) = run_jit(&mut th, p_entry + TARGET, val_ptr, 1, 2);
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], (5 + 17) << 2);

    // Mark `p_entry` WRITTEN, then republish `ENTRY` so JITAPP keeps it.
    put(p_entry + DATA, &[1]);
    let (e, cpu) = run_jit(&mut th, p_entry + TARGET, val_ptr, 1, 2);
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], (5 + 17) << 2);

    // Overwrite `ENTRY` (triggers one SMC write fault and parks it), then write the original bytes
    // back: the next run must revive `ENTRY` with zero retranslations.
    let c0 = counts();
    put(p_entry + TARGET, entry_alt);
    put(p_entry + TARGET, entry_code);
    let (e, cpu) = run_jit(&mut th, p_entry + TARGET, val_ptr, 1, 2);
    let d = delta(c0, counts());
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], (5 + 17) << 2);
    assert_eq!(d[1], 1, "one write fault: {d:?}");
    assert_eq!(d[2], 1, "entry-carrier block parked: {d:?}");
    assert_eq!(d[3], 1, "entry-carrier block revived: {d:?}");
    assert_eq!(d[0], 0, "entry-carrier block not retranslated: {d:?}");

    // Fault at `movl (%rdi), %ecx` (bounds 0, inside `cform_entry`) after revive: `FOP/FS2` stayed
    // stale across `CALLER`'s `ret`, so exact RFLAGS prove `Block::states` survived revive.
    const ARITH_FLAGS: u64 = 0x8d5;
    let flag_cases: [(u64, u64); 6] = [
        (0, 0),
        (u64::MAX, 1),
        (0x7fff_ffff_ffff_ffff, 1),
        (0x8000_0000_0000_0000, 0x8000_0000_0000_0000),
        (0x0f, 0x01),
        (0x01, 0x02),
    ];
    let a0 = jit::STATEMAP_APPLIED[0].load(Ordering::Relaxed);
    let t0 = coverage::TRANSLATED_BLOCKS.load(Ordering::Relaxed);
    for (r8, r9) in flag_cases {
        let (we, wcpu) = run_interp(&mut interp, p_entry + TARGET, 0x10, r8, r9);
        let (ge, gcpu) = run_jit(&mut th, p_entry + TARGET, 0x10, r8, r9);
        assert_eq!(we, Exit::Boundary(p_entry + TARGET));
        assert_eq!(ge, Exit::Fault(Fault::PageFault));
        assert_eq!(gcpu.rip, p_entry + TARGET);
        assert_eq!(
            gcpu.rflags() & ARITH_FLAGS,
            wcpu.rflags() & ARITH_FLAGS,
            "flags after revive for r8={r8:#x} r9={r9:#x}"
        );
    }
    assert_eq!(
        jit::STATEMAP_APPLIED[0].load(Ordering::Relaxed) - a0,
        flag_cases.len() as u64,
        "state record applied on every fault after revive"
    );
    assert_eq!(
        coverage::TRANSLATED_BLOCKS.load(Ordering::Relaxed),
        t0,
        "faulting after revive did not retranslate"
    );

    // Genuinely modified bytes must be refused as stale and retranslated.
    let c1 = counts();
    put(p_entry + TARGET, entry_alt);
    let (e, cpu) = run_jit(&mut th, p_entry + TARGET, val_ptr, 1, 2);
    let d1 = delta(c1, counts());
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], (5 + 17) << 3);
    assert_eq!(d1[2], 1, "parked on second write: {d1:?}");
    assert_eq!(
        d1[4], 1,
        "modified entry-carrier block refused as stale: {d1:?}"
    );
    assert!(d1[0] >= 1, "modified block retranslated: {d1:?}");

    // Negative control: `EPILOGUE` has `carried_keep` `FlagsAt::Nzcv` records at `pop`/`ret`
    // (`other_records == true`), so JITAPP must not keep or park it.
    let (e, cpu) = run_jit(&mut th, p_neg + TARGET, val_ptr, 1, 2);
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], 5 + 9);
    put(p_neg + DATA, &[1]);
    let (e, _) = run_jit(&mut th, p_neg + TARGET, val_ptr, 1, 2);
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    let c2 = counts();
    put(p_neg + DATA, &[2]);
    let (e, cpu) = run_jit(&mut th, p_neg + TARGET, val_ptr, 1, 2);
    let d2 = delta(c2, counts());
    assert_eq!(e, Exit::Boundary(p_call + EXIT));
    assert_eq!(cpu.gpr[0], 5 + 9);
    assert_eq!(d2[1], 1, "one write fault on epilogue page: {d2:?}");
    assert_eq!(d2[2], 0, "carried_keep block must not be parked: {d2:?}");
    assert_eq!(d2[3], 0, "carried_keep block must not be revived: {d2:?}");
    assert!(d2[0] >= 1, "carried_keep block retranslated: {d2:?}");

    drop((th, j, interp));
    unmap(p_call);
    unmap(p_entry);
    unmap(p_neg);
}
