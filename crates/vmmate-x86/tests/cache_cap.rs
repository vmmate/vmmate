//! code-cache lifetime tests (overflowing `cache::RANGES` without panicking, bounded
//! retired count and RSS under `Config::cache_reclaim`, and exact guest fault-time state in an
//! older retired cache when multiple retired caches coexist).
//!
//! `a_fault_in_an_older_retired_cache_is_exact` installs the guest fault handler and intentionally
//! takes a guest page fault; run this suite under `scripts/nocrash.sh` on macOS.
#![cfg(feature = "test-hooks")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, RECLAIMED, SharedJit, TRACE_HOOK, cache, churn_now, fault, reclaim_soon,
    replace_cache_now, units_now,
};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::{CpuState, Exit, Fault, testkit};

/// One test at a time in this binary: `RANGES`, `RECLAIMED`, `TRACE_HOOK` and process RSS are
/// process-wide.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const CODE_MAP_SIZE: usize = 0x10000;
const SMALL_CACHE: usize = 4 << 20;

fn anon(len: usize) -> u64 {
    // SAFETY: a fresh private anonymous read/write mapping of our own.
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

/// `mov eax, v; nop; nop` at `at` (7 bytes).
fn emit_mov_eax(at: u64, v: u32) {
    let b = v.to_le_bytes();
    for (i, &c) in [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
        .iter()
        .enumerate()
    {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run_mov(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[reg::RSP] = (stack.as_mut_ptr() as u64 + 8 * 52) & !15;
    // SAFETY: the code lies in our mapping, the stack is ours.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(rip + 7));
    cpu.gpr[reg::RAX] & 0xffff_ffff
}

/// A lock and unlock that looks for retired caches to unmap.
fn look(j: &SharedJit) {
    reclaim_soon(&mut j.lock());
    drop(j.lock());
}

#[cfg(target_os = "macos")]
fn resident_bytes() -> u64 {
    // SAFETY: an all-zero rusage_info_v4 is a valid value (plain integers).
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: ri is a writable rusage_info_v4, the struct RUSAGE_INFO_V4 fills.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&mut ri as *mut libc::rusage_info_v4).cast(),
        )
    };
    assert_eq!(rc, 0, "proc_pid_rusage failed");
    ri.ri_resident_size
}

#[cfg(not(target_os = "macos"))]
fn resident_bytes() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let statm = std::fs::read_to_string("/proc/self/statm").expect("read /proc/self/statm");
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .expect("statm resident field")
        .parse()
        .expect("statm resident parse");
    pages * page
}

/// Past the 256-slot primary `RANGES` table with `cache_reclaim: false`, registration spills into
/// lock-free overflow chunks instead of panicking. Fails on main (`47d0d7e846`) around #256.
#[test]
fn more_than_256_replacements_do_not_panic_without_reclaim() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const REPLACEMENTS: usize = 300;
    let code = anon(CODE_MAP_SIZE);
    let entry = code + 0x100;
    emit_mov_eax(entry, 1);
    let shared = SharedJit::new(Config {
        cache_bytes: SMALL_CACHE,
        cache_reclaim: false,
        ..Config::default()
    });
    shared.lock().add_exit(entry + 7);
    let mut th = JitThread::new(shared.clone());
    assert_eq!(run_mov(&mut th, entry), 1);

    for k in 0..REPLACEMENTS {
        replace_cache_now(&mut shared.lock());
        let v = (k + 2) as u32;
        emit_mov_eax(entry, v);
        shared.lock().invalidate(entry, 7);
        assert_eq!(
            run_mov(&mut th, entry),
            u64::from(v),
            "after replacement {k}"
        );
    }

    let (live, retired) = units_now(&shared.lock());
    let (_, churn_retired) = churn_now(&shared.lock());
    assert_eq!(retired, REPLACEMENTS);
    assert_eq!(churn_retired, REPLACEMENTS);
    let overflow_base = live[0].0 as u64;
    assert!(
        cache::contains(overflow_base),
        "cache registered past slot 256 is visible to cache::contains"
    );

    drop(th);
    drop(shared);
    assert!(
        !cache::contains(overflow_base),
        "overflow cache unregistered on drop"
    );
    // SAFETY: our own mapping.
    unsafe { libc::munmap(code as *mut libc::c_void, CODE_MAP_SIZE) };
}

/// With `cache_reclaim: true` and no other thread pinning caches, 300 replacements keep both the
/// retired count and resident memory bounded while reclaiming each retired cache.
#[test]
fn more_than_256_replacements_stay_bounded_with_reclaim() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const WARMUP: usize = 10;
    const REPLACEMENTS: usize = 300;
    let code = anon(CODE_MAP_SIZE);
    let entry = code + 0x100;
    emit_mov_eax(entry, 1);
    let shared = SharedJit::new(Config {
        cache_bytes: SMALL_CACHE,
        cache_reclaim: true,
        call_cont: true,
        ..Config::default()
    });
    shared.lock().add_exit(entry + 7);
    let mut th = JitThread::new(shared.clone());

    for k in 0..WARMUP {
        let v = (k + 1) as u32;
        emit_mov_eax(entry, v);
        shared.lock().invalidate(entry, 7);
        assert_eq!(run_mov(&mut th, entry), u64::from(v));
        replace_cache_now(&mut shared.lock());
    }
    look(&shared);

    let rss_before = resident_bytes();
    let freed_before = RECLAIMED.load(Ordering::Relaxed);

    for k in 0..REPLACEMENTS {
        let v = (WARMUP + k + 1) as u32;
        emit_mov_eax(entry, v);
        shared.lock().invalidate(entry, 7);
        assert_eq!(
            run_mov(&mut th, entry),
            u64::from(v),
            "after replacement {k}"
        );
        replace_cache_now(&mut shared.lock());
    }
    look(&shared);

    let (_, retired) = units_now(&shared.lock());
    let freed = RECLAIMED.load(Ordering::Relaxed) - freed_before;
    let rss_after = resident_bytes();
    let rss_growth = rss_after.saturating_sub(rss_before);

    assert!(retired <= 2, "retired caches stayed bounded ({retired})");
    assert!(
        freed >= 298,
        "retired caches were reclaimed ({freed} of {REPLACEMENTS})"
    );
    assert!(
        rss_growth < (64 << 20),
        "RSS grew by {} MiB across {REPLACEMENTS} replacements (before {rss_before}, after {rss_after})",
        rss_growth >> 20
    );

    drop(th);
    drop(shared);
    // SAFETY: our own mapping.
    unsafe { libc::munmap(code as *mut libc::c_void, CODE_MAP_SIZE) };
}

static IN_BLOCK: AtomicU64 = AtomicU64::new(0);
static OPEN: AtomicBool = AtomicBool::new(false);

extern "C" fn hold_in_block() {
    IN_BLOCK.fetch_add(1, Ordering::SeqCst);
    while !OPEN.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    IN_BLOCK.fetch_sub(1, Ordering::SeqCst);
}

struct ResetTraceHook;

impl Drop for ResetTraceHook {
    fn drop(&mut self) {
        TRACE_HOOK.store(0, Ordering::SeqCst);
        OPEN.store(true, Ordering::SeqCst);
    }
}

fn place(src: &str) -> (u64, u64, usize) {
    let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec();
    let map_len = (code.len() + 0x3fff) & !0x3fff;
    let m = anon(map_len);
    // SAFETY: inside the fresh mapping of `map_len >= code.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    (m, m + code.len() as u64 - 1, map_len)
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A thread held in cache 0's block keeps cache 0 mapped across two replacements (cache 0 is
/// retired, then cache 1 is filled and retired, so cache 0 is no longer the last retired cache).
/// When the thread faults in cache 0, its guest RIP, registers and flags must still be exact.
/// Fails on main (`47d0d7e846`), where `Jit::dead_retired` kept only cache 1's guest maps.
#[test]
fn a_fault_in_an_older_retired_cache_is_exact() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let _reset = ResetTraceHook;
    IN_BLOCK.store(0, Ordering::SeqCst);
    OPEN.store(false, Ordering::SeqCst);

    const LEN: usize = 64 << 10;
    let src = anon(LEN);
    let dst = anon(LEN);
    // SAFETY: `src` is our writable mapping of `LEN` bytes.
    unsafe { std::ptr::write_bytes(src as *mut u8, 0xab, LEN) };

    let (p, end, p_len) = place(&format!(
        "mov ${LEN}, %rcx; movabs ${src}, %rsi; movabs ${dst}, %rdi; cld; rep movsb; mov $7, %r12d; cmp $7, %r12d; movl 0x10, %eax; nop"
    ));
    let other_code = anon(CODE_MAP_SIZE);
    let other_entry = other_code + 0x100;
    emit_mov_eax(other_entry, 42);

    let j = SharedJit::new(Config {
        cache_bytes: SMALL_CACHE,
        cache_reclaim: true,
        call_cont: true,
        statemap: true,
        flags2: true,
        trace_blocks: true,
        ..Config::default()
    });
    {
        let mut g = j.lock();
        g.add_exit(end);
        g.add_exit(other_entry + 7);
    }

    let cache0_base = units_now(&j.lock()).0[0].0 as u64;
    TRACE_HOOK.store(hold_in_block as *const () as usize, Ordering::SeqCst);
    let a = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut stack = [0u64; 1024];
            let mut cpu = CpuState::new();
            cpu.rip = p;
            cpu.gpr[reg::RSP] = (stack.as_mut_ptr() as u64 + 8 * 960) & !15;
            let mut th = JitThread::new(j);
            // SAFETY: guest code and buffers are our mappings.
            let e = unsafe { th.run(&mut cpu) };
            (e, cpu)
        })
    };

    // Wait until thread `a` is inside cache 0's block, then clear the trace hook so the main
    // thread can translate and run a block in cache 1 without pausing.
    wait_for("thread a in cache 0's block", || {
        IN_BLOCK.load(Ordering::SeqCst) == 1
    });
    TRACE_HOOK.store(0, Ordering::SeqCst);

    // 1st replacement: retire cache 0.
    replace_cache_now(&mut j.lock());
    // Populate cache 1 with a real block so its retirement builds a non-empty guest map.
    let mut main_th = JitThread::new(j.clone());
    assert_eq!(run_mov(&mut main_th, other_entry), 42);
    // 2nd replacement: retire cache 1. Cache 0 is now an older retired cache.
    replace_cache_now(&mut j.lock());
    look(&j);

    let n = units_now(&j.lock()).1;
    assert!(
        (1..=2).contains(&n),
        "cache 0 stays retired while thread a is in it (got {n}; cache 1 may be kept or freed depending on whether thread a is treated as parked)"
    );
    assert!(
        cache::contains(cache0_base),
        "cache 0 stays mapped while thread a runs in it"
    );

    OPEN.store(true, Ordering::SeqCst);
    let (e, cpu) = a.join().expect("runner");
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    // `movl 0x10, %eax` is 7 bytes (`8b 04 25 10 00 00 00`) immediately before the final `nop`.
    let fault_at = end - 7;
    assert_eq!(
        (
            cpu.rip,
            cpu.fault_addr,
            cpu.gpr[reg::RCX],
            cpu.gpr[reg::R12] as u32,
            cpu.rflags() & fl::ARITH,
        ),
        (fault_at, 0x10, 0, 7, fl::ZF | fl::PF),
        "exact fault-time state in an older retired cache"
    );
    // SAFETY: `dst` is our mapping of `LEN` bytes.
    let last_byte = unsafe { ((dst as *const u8).add(LEN - 1)).read_volatile() };
    assert_eq!(last_byte, 0xab, "the copy completed before the fault");

    drop(main_th);
    look(&j);
    assert_eq!(
        units_now(&j.lock()).1,
        0,
        "both retired caches unmapped once thread a left"
    );

    drop(j);
    // SAFETY: our own mappings.
    unsafe {
        libc::munmap(src as *mut libc::c_void, LEN);
        libc::munmap(dst as *mut libc::c_void, LEN);
        libc::munmap(p as *mut libc::c_void, p_len);
        libc::munmap(other_code as *mut libc::c_void, CODE_MAP_SIZE);
    }
}
