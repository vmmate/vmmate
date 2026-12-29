//! A thread in a retired block's tail runs a retired indirect stub after a
//! replacement. Its own test binary: it installs its own fault handler (SIGBUS on macOS,
//! SIGSEGV on Linux).

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    Config, JitThread, SharedJit, data_area, ec_call_now, replace_cache_now, table_at,
};
use vmmate_x86::{CpuState, Exit};

#[cfg(target_os = "macos")]
const FAULT_SIG: libc::c_int = libc::SIGBUS;
#[cfg(not(target_os = "macos"))]
const FAULT_SIG: libc::c_int = libc::SIGSEGV;

/// Fault address from `siginfo_t` (field on macOS, method on Linux, as src/jit/host.rs).
unsafe fn fault_addr(info: *mut libc::siginfo_t) -> usize {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the kernel's siginfo for this fault signal.
        unsafe { (*info).si_addr as usize }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: the kernel's siginfo for this fault signal.
        unsafe { (*info).si_addr() as usize }
    }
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

/// Maps `len` bytes of read-write anonymous memory. Never unmapped.
fn map(len: usize) -> u64 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

/// [`retired_indirect_stub_enters_the_current_ec_call`]: the page its guest load
/// faults on, the faulting thread's state, and the hand-over.
static HELD: AtomicUsize = AtomicUsize::new(0);
static HELD_CPU: AtomicUsize = AtomicUsize::new(0);
static FAULTED: AtomicBool = AtomicBool::new(false);
static LET_GO: AtomicBool = AtomicBool::new(false);

/// The fault handler: a fault on [`HELD`]'s page waits until the test lets it go,
/// then makes the page readable and returns, so the faulting block goes on where it was. Any
/// other fault gets the default action. Atomics and system calls only.
extern "C" fn hold(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: the kernel's siginfo for this fault signal.
    let a = unsafe { fault_addr(info) };
    let page = HELD.load(SeqCst);
    if page == 0 || !(page..page + 16384).contains(&a) {
        // SAFETY: the default action; the access faults again and the process ends.
        unsafe { libc::signal(sig, libc::SIG_DFL) };
        return;
    }
    FAULTED.store(true, SeqCst);
    while !LET_GO.load(SeqCst) {
        let ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        // SAFETY: a plain sleep.
        unsafe { libc::nanosleep(&ts, std::ptr::null_mut()) };
    }
    // the replacement's kick comes only after this thread's next lookup (the replacing
    // thread was preempted between its table clear and its kick): no request pending here
    // SAFETY: the faulting thread's live state (this handler runs on it).
    unsafe { (*(HELD_CPU.load(SeqCst) as *mut CpuState)).set_pending_byte(0, 0) };
    // SAFETY: our own mapping.
    unsafe { libc::mprotect(page as *mut libc::c_void, 16384, libc::PROT_READ) };
}

/// The indirect stub enters an ARM64EC target in the table with ec_call as
/// its host code. A thread still in a retired block's tail after a replacement runs the
/// retired stub, which wrote its own cache's ec_call into the cleared table: a thread that
/// took the lock since compares a table hit with the new ec_call, so it entered the retired
/// stub as a block. Here a thread's guest load faults in a block that then jumps
/// through RAX to an ARM64EC target; while its handler waits, the test replaces the cache,
/// then lets it go and, still under the lock, reads the entry the retired stub wrote: it must
/// be the current ec_call. The target has no entry thunk, so ec_call goes back to the
/// dispatcher with no request pending, and the thread has not taken the lock since the
/// replacement: its lock-free lookup must not take the current ec_call for a block either
/// (from there, ec_call exits to the dispatcher again and again, spinning as at an ARM64X
/// image's exit thunk, here until the unlock).
#[test]
fn retired_indirect_stub_enters_the_current_ec_call() {
    // SAFETY: installing this process's own fault handler (a single-test binary).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = hold as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(FAULT_SIG, &sa, std::ptr::null_mut()), 0);
    }
    // 0: mov rdx, [rsi]; 3: jmp rax
    let code: Vec<u8> = vec![0x48, 0x8b, 0x16, 0xff, 0xe0];
    let base = code.as_ptr() as u64;
    // ARM64EC code, a target per run (the second must not be the run loop's last exit,
    // which it returns at without a lookup); [target - 4] = 0: no entry thunk, so ec_call
    // goes back to the dispatcher (no native code runs)
    let low = map(16384);
    let targets = [low + 8, low + 0x2008];
    let ec_len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping (the EC code map, as tests/xunit.rs), unmapped below.
    let ec_map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ec_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(ec_map, libc::MAP_FAILED);
    for t in targets {
        // SAFETY: inside the EC code map (`t` is a 48-bit user address).
        unsafe { *(ec_map as *mut u8).add((t >> 15) as usize) |= 1 << ((t >> 12) & 7) };
    }
    let target = targets[1];
    let page = map(16384);
    let j = SharedJit::new(Config::default());
    {
        let mut g = j.lock();
        g.set_native_check(std::sync::Arc::new(move |a| targets.contains(&a)));
        g.set_ec_bitmap(ec_map as u64);
    }
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            HELD_CPU.store(&raw mut *cpu as usize, SeqCst);
            let mut runs = [None; 2];
            for (k, r) in runs.iter_mut().enumerate() {
                if k == 1 {
                    // SAFETY: our own mapping.
                    unsafe { libc::mprotect(page as *mut libc::c_void, 16384, libc::PROT_NONE) };
                    HELD.store(page as usize, SeqCst);
                }
                cpu.rip = base;
                cpu.gpr[0] = targets[k];
                cpu.gpr[6] = page;
                // SAFETY: the test's code; RSI points at its page (the handler makes it
                // readable again).
                *r = Some(unsafe { th.run(&mut cpu) });
            }
            runs
        })
    };
    // (the first run enters the target through the stub; the second waits in the handler)
    wait_for("the second run's fault", || FAULTED.load(SeqCst));
    let mut g = j.lock();
    let retired = ec_call_now(&g);
    let exits = g.stats().exit_dispatch;
    replace_cache_now(&mut g);
    let current = ec_call_now(&g);
    LET_GO.store(true, SeqCst);
    let data = data_area(&g);
    wait_for("the retired stub's table entry", || {
        table_at(data, target).is_some()
    });
    let entry = table_at(data, target);
    // (time for the thread to take that entry for a block, without the lock)
    std::thread::sleep(Duration::from_millis(200));
    drop(g);
    let runs = t.join().expect("the thread");
    let exits = j.lock().stats().exit_dispatch - exits;
    assert_eq!(runs, targets.map(|t| Some(Exit::Boundary(t))));
    assert_eq!(
        entry,
        Some(current),
        "the retired indirect stub entered its own ec_call ({retired:#x}), not the current one"
    );
    assert!(
        exits < 100,
        "the thread entered the current ec_call as a block: {exits} dispatcher exits"
    );
    drop(j);
    // SAFETY: the EC code map made above, which no emulator reads any more.
    unsafe { libc::munmap(ec_map, ec_len) };
    drop(code);
}
