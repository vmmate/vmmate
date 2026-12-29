//! Threads in code that a cache replacement retired must find no way back into it (FLK2).
//! Their own test binary: a running JitThread drains process-wide work (the
//! deferred queue) and is kicked with every other one, and the tests below set SAFE_POINT.
//! Guest code runs from the tests' own buffers.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    Config, JitThread, SAFE_POINT, SharedJit, code_range_now, compile_now, data_area, ec_call_now,
    fault, lock_free_hit, replace_cache_now, table_at, table_put,
};
use vmmate_x86::{CpuState, Exit};

/// The gate's forced tier 2 (VMMATE_X86_TIER2_FORCE, or the tier2 lever of
/// VMMATE_X86_LEVERS_FORCE): every Jit runs tier 2 whatever its Config says.
fn tier2_forced() -> bool {
    std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
        || std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2"))
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The state of the thread [`park`] holds (any other thread's suspend request is only
/// cleared, as with no callback).
static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);

/// [`SAFE_POINT`] for [`kicked_thread_returns_through_the_new_cache`]: its thread's
/// first suspend request waits here (in the run loop, its return ring as it stands) until the
/// test lets it go.
extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    if cpu as usize == PARK_CPU.load(SeqCst) && !PARKED.swap(true, SeqCst) {
        let t0 = Instant::now();
        while !RESUME.load(SeqCst) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    0
}

/// A replacement inside compile kicks every running thread and then places
/// new blocks before it unlocks. A kicked thread whose lookup came after that placement but
/// before the unlock found the new block through the lock-free re-entry (the published epoch
/// was still its own) and kept its return ring, so its next RET could go back into the
/// retired cache: to the caller's continuation, linked to the retired translation of the code
/// after the call, with its kick spent. Without Config::call_cont a re-entry starts at the
/// ring's first entry, so the second run below returns once (its first entry moves on) and
/// calls: the call's prediction is in that entry when the thread waits at the callee's RET
/// block (a suspend request). The test replaces the cache, places that block anew, changes the
/// guest code after the call and kicks the thread, all under the lock. The thread must return
/// through the new cache: the code after the call translated again (eax = 2, and in the
/// table), not its retired translation (eax = 1).
#[test]
fn kicked_thread_returns_through_the_new_cache() {
    // 0: push rdx; 1: ret (to 2); 2: call 25; 7: mov eax, 1; 12: inc ecx; 14: cmp ecx, 2;
    // 17: jb 0; 19: jmp 40; 24: ret; 25: cmp ecx, 2; 28: jne 35;
    // 30: mov byte [r12], 1 (a suspend request: CpuState::pending); 35: test r12, r12;
    // 38: jnz 24 (always; a conditional branch ends the block, and a backward one keeps the
    // RET block's entry safe point); 40: an exit
    let mut code: Vec<u8> = vec![
        0x52, 0xc3, 0xe8, 18, 0, 0, 0, 0xb8, 1, 0, 0, 0, 0xff, 0xc1, 0x83, 0xf9, 2, 0x72, 0xed,
        0xe9, 16, 0, 0, 0, 0xc3, 0x83, 0xf9, 2, 0x75, 5, 0x41, 0xc6, 0x04, 0x24, 1, 0x4d, 0x85,
        0xe4, 0x75, 0xf0, 0x90,
    ];
    let base = code.as_mut_ptr() as u64;
    let (after, ret, done) = (base + 7, base + 24, base + 40);
    let mut stack = vec![0u64; 512];
    let rsp = (stack.as_mut_ptr() as u64 + 8 * 512 - 64) & !15;
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(done);
    let data = data_area(&j.lock());
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.gpr[12] = &raw mut cpu.pending as u64;
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // the first run (two rounds) translates and links everything; the second (its
            // round 2) suspends
            let mut runs = [None; 2];
            for (k, r) in runs.iter_mut().enumerate() {
                cpu.rip = base;
                cpu.gpr[1] = 2 * k as u64;
                cpu.gpr[2] = base + 2;
                cpu.gpr[4] = rsp;
                // SAFETY: the code and the stack are the test's, alive until the join.
                *r = Some(unsafe { th.run(&mut cpu) });
            }
            (runs, cpu.gpr[0] as u32)
        })
    };
    wait_for("the thread to wait at its RET", || PARKED.load(SeqCst));
    let mut g = j.lock();
    replace_cache_now(&mut g);
    assert!(compile_now(&mut g, ret));
    // SAFETY: mov eax's immediate in the test's code; nothing translates it meanwhile (the
    // lock is held).
    unsafe { std::ptr::write_volatile((after + 1) as *mut u8, 2) };
    // (the replacement kicked it already where the thread is registered: fault::note_running)
    // SAFETY: the parked thread's live state (it waits in park).
    unsafe { CpuState::kick(PARK_CPU.load(SeqCst) as *mut CpuState) };
    RESUME.store(true, SeqCst);
    // (time for a lock-free way back into the retired cache, which needs no lock)
    std::thread::sleep(Duration::from_secs(1));
    drop(g);
    let (runs, eax) = t.join().expect("the thread");
    SAFE_POINT.store(0, SeqCst);
    let fresh = table_at(data, after).is_some();
    assert_eq!(runs, [Some(Exit::Boundary(done)); 2]);
    assert!(
        eax == 2 && fresh,
        "the kicked thread returned into the retired cache (eax {eax}; the code after the call translated again: {fresh})"
    );
    drop(stack);
    drop(code);
}

/// A drop kicks the running threads only once its blocks are out of the lookup
/// table (FLK2): a kicked thread's lock-free lookup, which checks the epoch published at
/// unlock (still the thread's while the dropping thread holds the lock), must miss them, or it
/// goes back in with its kick spent. A hook holds the kicker right after its kick, still under
/// the Jit lock, and looks up the thread's block as that thread's lock-free path would. Both
/// drops: a cache replacement and an invalidation of a block that loops.
#[test]
fn the_kick_comes_once_the_lookup_misses() {
    // 0: dec rcx; 3: jnz 0; 5: an exit
    let code: Vec<u8> = vec![0x48, 0xff, 0xc9, 0x75, 0xfb, 0x90];
    let base = code.as_ptr() as u64;
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(base + 5);
    let data = data_area(&j.lock());
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    for replace in [true, false] {
        cpu.rip = base;
        cpu.gpr[1] = 100;
        // SAFETY: the test's code (no memory operands).
        assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(base + 5));
        assert!(table_at(data, base).is_some());
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        {
            let seen = seen.clone();
            fault::after_next_kick(Some(Box::new(move || {
                seen.set(Some(table_at(data, base)));
            })));
        }
        let mut g = j.lock();
        if replace {
            replace_cache_now(&mut g);
        } else {
            assert!(g.invalidate(base, 1));
        }
        drop(g);
        fault::after_next_kick(None);
        let what = if replace {
            "replacement"
        } else {
            "invalidation"
        };
        // (the gate's forced tier 2: the loop's back edge is a slot for Jit::t2_wants, linked to
        // the block's own entry, not a branch inside its code (translate::Out::loops), and no
        // region forms here (guest faults are off); the drop restores that link, so the thread
        // leaves through it and the invalidation owes no kick. Tier 1's shape, a branch inside
        // the block, is what this arm tests.)
        if !replace && tier2_forced() {
            assert!(
                table_at(data, base).is_none(),
                "{what}: the dropped block is still in the lookup table"
            );
            continue;
        }
        assert_eq!(
            seen.take(),
            Some(None),
            "{what}: the kicked thread's lock-free lookup at the kick (Some(None): a miss)"
        );
    }
    drop(code);
}

/// Runs `th` from `rip` with eax cleared: its exit and eax.
fn run_at(th: &mut JitThread, cpu: &mut CpuState, rip: u64) -> (Exit, u32) {
    cpu.rip = rip;
    cpu.gpr[0] = 0;
    // SAFETY: the callers' code (no memory operands), alive while they run it.
    (unsafe { th.run(cpu) }, cpu.gpr[0] as u32)
}

/// A thread in a retired block's tail runs the retired indirect stub, which
/// can load the old EcCall before a replacement and store its table entry after the clear.
/// The lock-free re-entry must refuse a hit outside the current cache's blocks. Here a stale
/// entry for y points at x's retired translation (mov eax, 1), as such a store would: the
/// thread must take the lock and run y's own (mov eax, 2).
/// (Without the hit index, VMMATE_X86_LOCKFREE_HITS=0: the table is the only lock-free source.)
#[test]
fn lock_free_reentry_refuses_a_retired_host() {
    retired_host_refused(false);
}

/// The same with the hit index (Config::lockfree_hits): the table's stale entry is
/// still refused, and the lock-free lookup finds y's own current block through the index.
#[test]
fn lock_free_reentry_refuses_a_retired_host_and_the_index_finds_the_current_one() {
    retired_host_refused(true);
}

fn retired_host_refused(index: bool) {
    // 0: mov eax, 1; 5: an exit / 0: mov eax, 2; 5: an exit
    let x: Vec<u8> = vec![0xb8, 1, 0, 0, 0, 0x90];
    let y: Vec<u8> = vec![0xb8, 2, 0, 0, 0, 0x90];
    let (xa, ya) = (x.as_ptr() as u64, y.as_ptr() as u64);
    let j = SharedJit::new(Config {
        lockfree_hits: index,
        ..Config::default()
    });
    j.lock().add_exit(xa + 5);
    j.lock().add_exit(ya + 5);
    let data = data_area(&j.lock());
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    assert_eq!(run_at(&mut th, &mut cpu, xa), (Exit::Boundary(xa + 5), 1));
    let retired = table_at(data, xa).expect("x's block in the table");
    replace_cache_now(&mut j.lock());
    assert_eq!(run_at(&mut th, &mut cpu, ya), (Exit::Boundary(ya + 5), 2));
    let current = table_at(data, ya).expect("y's block in the table");
    assert_eq!(lock_free_hit(&th, ya), Some(current));
    // SAFETY: the Jit's own data area; the host is a translation in the retired cache, which
    // stays mapped.
    unsafe { table_put(data, ya, retired) };
    assert_eq!(
        lock_free_hit(&th, ya),
        index.then_some(current),
        "the lock-free lookup took the retired host {retired:#x}"
    );
    let (exit, eax) = run_at(&mut th, &mut cpu, ya);
    assert!(
        exit == Exit::Boundary(ya + 5) && eax == 2,
        "the lock-free re-entry entered x's retired translation ({exit:?}, eax {eax})"
    );
    drop((x, y));
}

/// Set in the child process that runs [`lock_free_reentry_keeps_the_current_cache_s_blocks`].
const KEEPS_CHILD: &str = "VMMATE_X86_RETIRE_KEEPS_CHILD";

/// The lock-free re-entry's bounds keep every block of the current cache,
/// its first and its last, and refuse the stubs before them, the data area and a retired
/// cache's block.
/// The checks run in a child process holding only this test: its lock-free entry must stay
/// the one its own lookups took, and another test's kick or epoch bump in the same process
/// (a replace_cache, deferred SMC work) clears it.
#[test]
fn lock_free_reentry_keeps_the_current_cache_s_blocks() {
    if std::env::var_os(KEEPS_CHILD).is_some() {
        keeps_the_current_cache_s_blocks();
        println!("child: the current cache's blocks were kept");
        return;
    }
    let test = "lock_free_reentry_keeps_the_current_cache_s_blocks";
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(KEEPS_CHILD, "1")
        .output()
        .expect("child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("child: the current cache's blocks were kept"),
        "the child failed ({}): {stdout}{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn keeps_the_current_cache_s_blocks() {
    // 0: mov eax, 1; 5: an exit; 6: mov eax, 2; 11: an exit; 12: mov eax, 3; 17: an exit
    let code: Vec<u8> = vec![
        0xb8, 1, 0, 0, 0, 0x90, 0xb8, 2, 0, 0, 0, 0x90, 0xb8, 3, 0, 0, 0, 0x90,
    ];
    let base = code.as_ptr() as u64;
    let blocks = [base, base + 6, base + 12];
    let j = SharedJit::new(Config::default());
    for b in blocks {
        j.lock().add_exit(b + 5);
    }
    let data = data_area(&j.lock());
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    assert_eq!(
        run_at(&mut th, &mut cpu, base),
        (Exit::Boundary(base + 5), 1)
    );
    let retired = table_at(data, base).expect("the first block in the table");
    replace_cache_now(&mut j.lock());
    for (k, b) in blocks.into_iter().enumerate() {
        assert_eq!(
            run_at(&mut th, &mut cpu, b),
            (Exit::Boundary(b + 5), k as u32 + 1)
        );
    }
    let hosts = blocks.map(|b| table_at(data, b).expect("a block in the table"));
    let (lo, hi) = code_range_now(&j.lock());
    let (ec_call, first, last) = (ec_call_now(&j.lock()), hosts[0], hosts[2]);
    assert!(
        lo <= first && first < last && last < hi,
        "{lo:#x} {hosts:x?} {hi:#x}"
    );
    assert_eq!(
        first, lo,
        "the first block of the new cache starts its range"
    );
    for (b, h) in blocks.into_iter().zip(hosts) {
        assert_eq!(lock_free_hit(&th, b), Some(h), "the block at {h:#x}");
    }
    // (a guest address nothing runs: its entry is only looked up)
    let g = base + 1;
    let put = |host: usize| {
        // SAFETY: the Jit's own data area; nothing enters `g`.
        unsafe { table_put(data, g, host) };
        lock_free_hit(&th, g)
    };
    for (what, host) in [
        ("the range's first word", lo),
        ("the range's last word", hi - 4),
    ] {
        assert_eq!(put(host), Some(host), "{what} ({host:#x})");
    }
    for (what, host) in [
        ("past the range", hi),
        ("the stubs' last word", lo - 4),
        ("ec_call", ec_call),
        ("the data area", data),
        ("the retired cache's block", retired),
    ] {
        assert_eq!(put(host), None, "{what} ({host:#x}) was taken");
    }
    drop(code);
}

/// Measurement only (ignored): what one lock-free re-entry costs. Each of
/// RETIRE_BENCH_RUNS runs (default 5 M) is the run loop's lock-free lookup, one block
/// (mov eax, 1) and its exit; RETIRE_BENCH_ROUNDS rounds (default 5) print their ns per run.
/// The hit is the lock-free one before and after each round. Run it alone, with --release
/// (VMMATE_X86_LOCKPROF=1 also prints the lock's takes).
#[test]
#[ignore]
fn lock_free_reentry_bench() {
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (runs, rounds) = (
        env("RETIRE_BENCH_RUNS", 5_000_000),
        env("RETIRE_BENCH_ROUNDS", 5),
    );
    // 0: mov eax, 1; 5: an exit
    let x: Vec<u8> = vec![0xb8, 1, 0, 0, 0, 0x90];
    let xa = x.as_ptr() as u64;
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(xa + 5);
    let data = data_area(&j.lock());
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    assert_eq!(run_at(&mut th, &mut cpu, xa), (Exit::Boundary(xa + 5), 1));
    let host = table_at(data, xa).expect("x's block in the table");
    for r in 0..rounds {
        assert_eq!(lock_free_hit(&th, xa), Some(host), "round {r}: before");
        let t0 = Instant::now();
        for _ in 0..runs {
            cpu.rip = xa;
            // SAFETY: x's code (no memory operands), alive while it runs.
            std::hint::black_box(unsafe { th.run(&mut cpu) });
        }
        let ns = t0.elapsed().as_nanos() as f64 / runs as f64;
        assert_eq!(lock_free_hit(&th, xa), Some(host), "round {r}: after");
        println!("lock_free_reentry_bench: round {r} {ns:.2} ns per run");
    }
    if vmmate_x86::jit::lockprof::on() {
        println!("{}", vmmate_x86::jit::lockprof::line());
    }
    drop(x);
}
