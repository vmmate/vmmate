//! Item B5 with `Config::split_lock_exact` (on by default) and a thread in native code: a thread
//! whose generated code called ARM64EC code inline (ec_call) runs no emulated code until it
//! comes back, so a split locked operation of another thread does not wait for it. Before,
//! every such operation waited the whole 50 ms (`mem::SPLIT_STOP_TIMEOUTS`) and then fell
//! back to the striped lock, and a host where some thread always sits in a native wait (any
//! GUI or .NET program) paid that on every split lock. Once the native callee returns, the
//! thread's aligned locked increments race the split ones again and none may be lost (the
//! resume stub orders its in-emulator flag before the next block entry: one DMB, or with
//! `Config::split_asym` the stopper's barrier on the thread).
//!
//! Its own test binary: the EC bitmap is per emulator, the callee blocks a thread.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// The native callee and its entry thunk, as tests/native_fpcr.rs has them: ec_call enters the
// thunk with x9 = the function, x30 = the guest return address and sp = RSP; the thunk returns
// through `CpuState::resume`. The blob from vmm_sl_blob to vmm_sl_blob_end runs only as the copy
// [`callees`] makes below 2^47 (position independent but for the literal at vmm_sl_wait_to,
// which the copy fills). vmm_sl_wait is tagged with the thunk and calls sl_wait;
// vmm_sl_ret, tagged with it too, spins about a microsecond and returns (long enough that a
// stop often finds the thread in native code, its byte clear).
macro_rules! native_code {
    ($p:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_sl_blob"),
            concat!($p, "vmm_sl_blob:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_sl_wait) + 1"),
            concat!(".globl ", $p, "vmm_sl_wait"),
            concat!($p, "vmm_sl_wait:"),
            "ldr x16, 8f",
            "br x16",
            concat!(".globl ", $p, "vmm_sl_wait_to"),
            "8:",
            concat!($p, "vmm_sl_wait_to:"),
            ".quad 0",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_sl_ret) + 1"),
            concat!(".globl ", $p, "vmm_sl_ret"),
            concat!($p, "vmm_sl_ret:"),
            "mov x9, #4000",
            "10:",
            "subs x9, x9, #1",
            "b.ne 10b",
            "ret",
            concat!(".globl ", $p, "vmm_sl_blob_end"),
            concat!($p, "vmm_sl_blob_end:"),
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_");
#[cfg(not(target_os = "macos"))]
native_code!("");

unsafe extern "C" {
    fn vmm_sl_blob();
    fn vmm_sl_wait();
    static vmm_sl_wait_to: u64;
    fn vmm_sl_ret();
    fn vmm_sl_blob_end();
}

/// (vmm_sl_wait, vmm_sl_ret) in a copy of the blob below 2^47, made once. The JIT takes only
/// addresses below 2^47 as ARM64EC code (Windows' user space; its stubs' `lsr #47` check), and a
/// PIE test binary on a 48-bit aarch64 Linux kernel (Docker's linuxkit) is mapped at
/// 0xaaaa_xxxx_xxxx: called in place, the callees were x86 code to the JIT (every
/// call returned through the run loop, or a PageFault at the callee).
fn callees() -> (u64, u64) {
    static AT: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *AT.get_or_init(|| {
        let start = vmm_sl_blob as *const () as usize;
        let len = vmm_sl_blob_end as *const () as usize - start;
        assert!(
            len <= 0x4000,
            "the callees' blob ({len} bytes) is larger than its page"
        );
        // SAFETY: a fresh anonymous mapping, at the hint when it is free.
        let p = unsafe {
            libc::mmap(
                0x10_0000_0000usize as *mut libc::c_void,
                0x4000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let p = p as usize;
        assert!(
            p + len < 1 << 47,
            "the callees' copy at {p:#x} is not below 2^47"
        );
        let at = |sym: usize| p + (sym - start);
        // SAFETY: the blob's bytes into the fresh page, the literal inside it, then the page
        // made executable with the caches cleaned to the point of unification.
        unsafe {
            std::ptr::copy_nonoverlapping(start as *const u8, p as *mut u8, len);
            *(at(&raw const vmm_sl_wait_to as usize) as *mut u64) = sl_wait as *const () as u64;
            for line in (p..p + len).step_by(64) {
                std::arch::asm!("dc cvau, {0}", in(reg) line, options(nostack));
            }
            std::arch::asm!("dsb ish", options(nostack));
            for line in (p..p + len).step_by(64) {
                std::arch::asm!("ic ivau, {0}", in(reg) line, options(nostack));
            }
            std::arch::asm!("dsb ish", "isb", options(nostack));
            assert_eq!(
                libc::mprotect(
                    p as *mut libc::c_void,
                    0x4000,
                    libc::PROT_READ | libc::PROT_EXEC
                ),
                0
            );
        }
        (
            at(vmm_sl_wait as *const () as usize) as u64,
            at(vmm_sl_ret as *const () as usize) as u64,
        )
    })
}

/// 1 once the callee runs, 2 when it may return.
static GATE: AtomicU32 = AtomicU32::new(0);

/// The native callee: a host wait (at most 60 s) until the test lets it go.
extern "C" fn sl_wait() {
    GATE.store(1, Ordering::SeqCst);
    let t = Instant::now();
    while GATE.load(Ordering::SeqCst) != 2 && t.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Guest code in a page of its own (a fresh mapping, unmapped on drop): never on the heap,
/// whose pages translated code would share with the test's own data once the JIT
/// write-protects them (guest faults are installed here).
struct Code {
    p: u64,
    len: usize,
}

impl Code {
    fn new(bytes: &[u8]) -> Code {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        assert!(bytes.len() < 0x4000);
        // SAFETY: the fresh page.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
        Code {
            p: p as u64,
            len: bytes.len(),
        }
    }

    fn as_ptr(&self) -> *const u8 {
        self.p as *const u8
    }

    fn len(&self) -> usize {
        self.len
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; its code no longer runs.
        unsafe { libc::munmap(self.p as *mut libc::c_void, 0x4000) };
    }
}

fn code(src: &str) -> Code {
    let obj = testkit::assemble(&format!(".globl _f\n_f:\n{src}\n_fe:\n")).expect("assemble");
    Code::new(&obj.text[obj.sym("f")..obj.sym("fe")])
}

/// A page of data (the counter at +0x0e, crossing 16 bytes, its upper half the aligned word at
/// +0x10) and a stack below +0x8000, in a fresh 64 KiB mapping (left mapped).
fn region() -> u64 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    (p as u64 + 0x3fff) & !0x3fff
}

/// `n` split `lock incl` on the dword at `at` in a fresh JIT emulator on this thread.
fn split_incs(at: u64, n: u64) {
    let c = code("1: lock incl (%rsi)\ndec %r8\njnz 1b");
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    let entry = c.as_ptr() as u64;
    emu.add_exit(entry + c.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = entry;
    cpu.gpr[6] = at;
    cpu.gpr[8] = n;
    // SAFETY: the code touches only the counter.
    let e = unsafe { emu.run(&mut cpu) };
    assert!(matches!(e, Exit::Boundary(_)), "{e:?}");
}

/// An EC code map (bit (a >> 12) & 7 of byte a >> 15), reserved lazily, with `f`'s page in it.
fn ec_map(f: u64) -> u64 {
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping (left mapped: the emulator's thread may outlive a
    // failed assertion).
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    map as u64
}

/// The emulator's side alone, on every host: a thread inside `Emulator::run` whose in-emulator
/// byte is clear (what ec_call leaves while native code runs) holds no stop, and once the byte
/// is set again it is waited for until it parks (a stop then times out, 50 ms, since this
/// thread runs no run loop).
#[test]
fn a_thread_marked_native_does_not_hold_a_stop() {
    let _g = testkit::lock();
    let base = region();
    let counter = base + 0x0e;
    let _ = Emulator::with_config(Mode::Jit, Config::default());
    let mut cpu = Box::new(CpuState::new());
    let inside = vmmate_x86::mem::Inside::enter(&mut cpu).expect("the switch is on");
    assert_eq!(cpu.pending_byte(1), 1, "inside run");
    let t0 = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    let busy = |cpu: &mut CpuState, v: u8| cpu.set_pending_byte(1, v);
    busy(&mut cpu, 0);
    let t = Instant::now();
    let h = std::thread::spawn(move || split_incs(counter, 100));
    h.join().expect("split thread");
    let in_native = t.elapsed();
    let t1 = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    busy(&mut cpu, 1);
    let h = std::thread::spawn(move || split_incs(counter, 2));
    h.join().expect("split thread");
    let t2 = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    drop(inside);
    assert_eq!(
        cpu.pending_byte(1),
        0,
        "the byte Inside set is cleared again"
    );
    eprintln!("100 split locks beside a thread in native code: {in_native:?}");
    assert_eq!(
        t1 - t0,
        0,
        "stops that waited for the thread in native code"
    );
    assert_eq!(
        t2 - t1,
        2,
        "a thread running emulated code that never parks is waited for"
    );
    // SAFETY: the threads are done.
    let v = unsafe { (counter as *const u32).read_unaligned() };
    assert_eq!(v, 102);
}

/// The whole path: inline ARM64EC calls run in this crate's tests on Linux only, as in
/// tests/native_fpcr.rs (on macOS the call into the test's callee faults before it runs).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "inline ARM64EC calls run on Linux only in the crate tests (as tests/native_fpcr.rs)"
)]
fn a_thread_in_native_code_does_not_hold_a_stop() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    assert!(Config::default().split_lock_exact, "on by default");
    let base = region();
    let counter = base + 0x0e;
    const N: u64 = 20_000;
    let f = callees().0;
    let map = ec_map(f);
    // the native thread: into the callee, then N aligned increments of the counter's upper half
    // (the count is loaded after the call: R8 is volatile across it, and the callee, Rust code,
    // left x2 = R8 as it pleased, so the loop ran on for good under qemu)
    let native = std::thread::spawn(move || {
        let c = code(&format!(
            "movabs ${f:#x},%rax; call *%rax; mov ${N}, %r8; 1: lock incw 0x10(%rbx); dec %r8; jnz 1b"
        ));
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                inline_ec: true,
                ..Config::default()
            },
        );
        emu.set_ec_bitmap(map);
        let entry = c.as_ptr() as u64;
        emu.add_exit(entry + c.len() as u64);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = entry;
        cpu.gpr[3] = base;
        cpu.gpr[4] = base + 0x8000;
        // SAFETY: the code touches only the region; the callee is this binary's.
        let e = unsafe { emu.run(&mut cpu) };
        (e, cpu.rip, cpu.fault_addr)
    });
    let t = Instant::now();
    while GATE.load(Ordering::SeqCst) != 1 {
        if native.is_finished() {
            panic!("the callee never ran: {:?}", native.join());
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the callee never ran"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let timeouts = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    let t = Instant::now();
    split_incs(counter, 200);
    let waited = t.elapsed();
    let timed_out = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed) - timeouts;
    eprintln!("200 split locks with a thread in a native wait: {waited:?}, {timed_out} timed out");
    // then the callee returns while the split increments run: none lost either way
    let split = std::thread::spawn(move || split_incs(counter, N));
    GATE.store(2, Ordering::SeqCst);
    split.join().expect("split thread");
    let (e, ..) = native.join().expect("native thread");
    // SAFETY: both threads are done.
    let v = unsafe { (counter as *const u32).read_unaligned() } as u64;
    let (low, high) = (v & 0xffff, v >> 16);
    assert!(matches!(e, Exit::Boundary(_)), "{e:?}");
    assert_eq!(
        timed_out, 0,
        "stops that waited for the thread in native code"
    );
    assert!(
        waited < Duration::from_secs(2),
        "200 split locks took {waited:?}"
    );
    assert_eq!(
        (low, high),
        (200 + N, N),
        "split increments (low word) and aligned ones (high word)"
    );
}

/// `n` inline calls of a short native callee (vmm_sl_ret), each followed by an aligned
/// `lock incw` of the counter's upper half, beside another thread's `n` split increments of
/// the whole counter (each a stop that must wait for the returning thread): the counter's low
/// and high words after both, and the barriers the stops made. Fails when no call ran its
/// callee inline (each one ended the run at the callee: the race is not there).
fn returns_beside_split_locks(asym: bool, n: u64) -> (u64, u64, u64) {
    fault::install_guest_faults();
    let base = region();
    let counter = base + 0x0e;
    let f = callees().1;
    let map = ec_map(f);
    let barriers = vmmate_x86::mem::SPLIT_ASYM_BARRIERS.load(Ordering::Relaxed);
    let timeouts = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed);
    let native = std::thread::spawn(move || {
        // (the count in R12, which the native call keeps)
        let c = code(&format!(
            "mov ${n}, %r12; 1: movabs ${f:#x},%rax; call *%rax; lock incw 0x10(%rbx); dec %r12; jnz 1b"
        ));
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                inline_ec: true,
                split_asym: asym,
                // (as the engine: the code after the call runs on in the same block, so the
                // resume stub's own look at the kick is the only one before the increment)
                call_cont: true,
                ..Config::default()
            },
        );
        emu.set_ec_bitmap(map);
        // A kick that races the call takes ec_call's late path, which leaves generated code for
        // the run loop at the callee's first instruction; with no native predicate the
        // dispatcher would translate the callee's arm64 words as x86 (the PageFault at the
        // callee seen on macOS). Here it ends the run there, and the test returns from the
        // callee for it (the callee only spins), as the engine's host calls it.
        emu.set_native_check(move |a| a == f);
        let entry = c.as_ptr() as u64;
        let end = entry + c.len() as u64;
        emu.add_exit(end);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = entry;
        cpu.gpr[3] = base;
        cpu.gpr[4] = base + 0x8000;
        let mut late = 0u32;
        loop {
            // SAFETY: the code touches only the region; the callee is this binary's.
            let e = unsafe { emu.run(&mut cpu) };
            if matches!(e, Exit::Boundary(a) if a == f) {
                late += 1;
                // SAFETY: the return address the guest's call pushed, in the region's stack.
                cpu.rip = unsafe { *(cpu.gpr[4] as *const u64) };
                cpu.gpr[4] += 8;
                continue;
            }
            assert!(
                matches!(e, Exit::Boundary(a) if a == end),
                "{e:?} at {:#x} (fault address {:#x}; callee {f:#x}, code {entry:#x})",
                cpu.rip,
                cpu.fault_addr
            );
            break;
        }
        eprintln!("split_asym {asym}: {late} calls the run loop returned from");
        late
    });
    let split = std::thread::spawn(move || split_incs(counter, n));
    split.join().expect("split thread");
    let late = native.join().expect("native thread");
    assert!(
        u64::from(late) < n,
        "split_asym {asym}: none of {n} calls ran its callee {f:#x} inline (ARM64EC code is below 2^47)"
    );
    // SAFETY: both threads are done.
    let v = unsafe { (counter as *const u32).read_unaligned() } as u64;
    let made = vmmate_x86::mem::SPLIT_ASYM_BARRIERS.load(Ordering::Relaxed) - barriers;
    let timed_out = vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed) - timeouts;
    assert_eq!(
        timed_out, 0,
        "split_asym {asym}: stops that timed out (a loaded host): their operations took the striped lock alone, so a lost increment proves nothing; rerun"
    );
    (v & 0xffff, v >> 16, made)
}

/// Returns from native code race split locked operations with the stubs' DMB
/// (`Config::split_asym` off) and with the stopper's barrier instead (on): no increment lost.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "inline ARM64EC calls run on Linux only in the crate tests (as tests/native_fpcr.rs)"
)]
fn returns_from_native_code_lose_no_split_increment() {
    let _g = testkit::lock();
    const N: u64 = 50_000;
    for asym in [false, true] {
        let fails = vmmate_x86::mem::SPLIT_ASYM_FAILS.load(Ordering::Relaxed);
        let (low, high, barriers) = returns_beside_split_locks(asym, N);
        eprintln!("split_asym {asym}: {barriers} barriers");
        assert_eq!(
            (low, high),
            (N, N),
            "split_asym {asym}: split (low) and aligned (high)"
        );
        assert_eq!(
            vmmate_x86::mem::SPLIT_ASYM_FAILS.load(Ordering::Relaxed),
            fails,
            "failed barriers"
        );
        if asym && vmmate_x86::mem::split_asym_ready() {
            assert!(barriers > 0, "the stops made no barrier");
        }
    }
}

/// The mutation arm: no barrier (`mem::SPLIT_ASYM_SKIP`) and the resume stub's store-load order
/// broken (`jit::SPLIT_WIDEN`: the kick looked at first, the in-emulator byte stored after a
/// spin, as a store buffer may show the store after the load) must lose increments, so the test
/// above can see the race. As the hardware leaves it the window between the store and the load
/// is a few ns against the callee's 1.3 us, and no run lost one; the spin widens it,
/// and `mem::SPLIT_HOLD` makes each stopped operation hold its read for a while, so that the
/// thread's increment after the spin lands between that read and its write. By hand:
/// `--ignored --exact` on Linux.
#[test]
#[ignore = "mutation check, by hand on Linux: no DMB and no barrier must lose increments"]
fn without_the_dmb_or_the_barrier_increments_are_lost() {
    const WIDEN: u32 = 2000;
    const HOLD: u32 = 20_000;
    let _g = testkit::lock();
    assert!(
        vmmate_x86::mem::split_asym_ready(),
        "no barrier here: the stubs keep the DMB"
    );
    vmmate_x86::mem::SPLIT_ASYM_SKIP.store(true, Ordering::Relaxed);
    vmmate_x86::mem::SPLIT_HOLD.store(HOLD, Ordering::Relaxed);
    vmmate_x86::jit::SPLIT_WIDEN.store(WIDEN, Ordering::Relaxed);
    let lost = (0..10)
        .filter(|_| {
            let (low, high, _) = returns_beside_split_locks(true, 20_000);
            eprintln!("split {low}, aligned {high} of 20000");
            (low, high) != (20_000, 20_000)
        })
        .count();
    vmmate_x86::jit::SPLIT_WIDEN.store(0, Ordering::Relaxed);
    vmmate_x86::mem::SPLIT_HOLD.store(0, Ordering::Relaxed);
    vmmate_x86::mem::SPLIT_ASYM_SKIP.store(false, Ordering::Relaxed);
    eprintln!("increments lost in {lost} of 10 runs");
    assert!(
        lost > 5,
        "increments lost in only {lost} of 10 runs without the DMB or the barrier"
    );
}

/// The race above with each stopped split operation held between its read and its write
/// (`mem::SPLIT_HOLD`, in spins), so a thread wrongly taken as stopped lands in it: split_asym
/// on and off, no increment lost. By hand on Linux (inline ARM64EC calls; macOS runs it too
/// with the callees below 2^47). Until the run loop parked again after taking a request,
/// split_asym off lost aligned increments here in about half the runs (Tso::None, Rcpc and
/// AcqRel alike, Linux and macOS): a stopper's kick merged into a pending one was taken with it
/// and lost, and the thread's next return from native code ran guest code inside the stop.
#[test]
#[ignore = "by hand on Linux: the race with long stops, no increment lost"]
fn with_held_stops_no_increment_is_lost() {
    const HOLD: u32 = 20_000;
    let _g = testkit::lock();
    vmmate_x86::mem::SPLIT_HOLD.store(HOLD, Ordering::Relaxed);
    let got: Vec<_> = [false, true]
        .into_iter()
        .map(|asym| (asym, returns_beside_split_locks(asym, 20_000)))
        .collect();
    vmmate_x86::mem::SPLIT_HOLD.store(0, Ordering::Relaxed);
    for (asym, (low, high, barriers)) in got {
        eprintln!("split_asym {asym}: {barriers} barriers");
        assert_eq!(
            (low, high),
            (20_000, 20_000),
            "split_asym {asym}: split and aligned"
        );
    }
}

/// Set by [`after_request_read`]: the split thread of [`a_kick_taken_after_the_request_read_parks`]
/// may start its stop.
static STOPPER_GO: AtomicU32 = AtomicU32::new(0);

/// The counter of the test below, and mem::PARKS before its stop.
static FORCED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// jit::AFTER_REQUEST_READ for the test below: the run loop has read its request byte (clear);
/// the stopper starts, and the loop goes on only once the stopper's kick is in the byte.
extern "C" fn after_request_read(cpu: *mut CpuState) {
    STOPPER_GO.store(1, Ordering::SeqCst);
    let t = Instant::now();
    // SAFETY: the running thread's own state; the kick is a single-byte store.
    while unsafe { &*cpu }.pending_byte(0) != vmmate_x86::state::PENDING_KICK {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the stopper never kicked"
        );
        std::hint::spin_loop();
    }
}

/// mem::SPLIT_HOLD_HOOK for the test below, inside the stop between its read and its write:
/// the thread is either parked (the fix: return) or in the native callee, taken as stopped by
/// its byte 0 (the window): the callee returns, and the hold lasts until the thread's aligned
/// increment landed (lost by the write after this) or 10 s.
extern "C" fn in_the_hold() {
    let t = Instant::now();
    let counter = FORCED[0].load(Ordering::SeqCst);
    loop {
        if vmmate_x86::mem::PARKS.load(Ordering::SeqCst) != FORCED[1].load(Ordering::SeqCst) {
            return;
        }
        if GATE.load(Ordering::SeqCst) == 1 {
            GATE.store(2, Ordering::SeqCst);
            // SAFETY: the test's counter, in its live region; read as atomics.
            let high = unsafe { AtomicU16::from_ptr((counter + 2) as *mut u16) };
            while high.load(Ordering::SeqCst) != 2 && t.elapsed() < Duration::from_secs(10) {
                std::hint::spin_loop();
            }
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "in the stop: the thread neither parked nor in native code"
        );
        std::hint::spin_loop();
    }
}

/// A stopper's kick that lands after the run loop read its request byte
/// (clear) is taken by the loop's KICK take, which must park; without that park the thread ran
/// on into an inline native call (its byte 0, so the stopper went ahead), and its return ran
/// the aligned increment inside the stop, which the stopper's write then lost. The kick is
/// forced into that window (jit::AFTER_REQUEST_READ) and, inside the stop (mem::SPLIT_HOLD_HOOK),
/// a thread found in the native callee is let return and its increment awaited: deterministic
/// either way, whatever the load.
#[test]
fn a_kick_taken_after_the_request_read_parks() {
    let _g = testkit::lock();
    fault::install_guest_faults();
    let base = region();
    let counter = base + 0x0e;
    let f = callees().0;
    let map = ec_map(f);
    GATE.store(0, Ordering::SeqCst);
    STOPPER_GO.store(0, Ordering::SeqCst);
    FORCED[0].store(counter, Ordering::SeqCst);
    let native = std::thread::spawn(move || {
        let c = code(&format!(
            "movabs ${f:#x},%rax; call *%rax; lock incw 0x10(%rbx)"
        ));
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                inline_ec: true,
                ..Config::default()
            },
        );
        emu.set_ec_bitmap(map);
        emu.set_native_check(move |a| a == f);
        let entry = c.as_ptr() as u64;
        let end = entry + c.len() as u64;
        emu.add_exit(end);
        let mut cpu = Box::new(CpuState::new());
        // a first run translates the blocks, so the second meets no translation (whose lock
        // waits park) between the request read and the call
        cpu.rip = entry;
        cpu.gpr[3] = base;
        cpu.gpr[4] = base + 0x8000;
        // SAFETY: the code touches only the region; the callee is the test's copy.
        let e = unsafe { emu.run(&mut cpu) };
        assert!(
            matches!(e, Exit::Boundary(a) if a == end),
            "warm run: {e:?}"
        );
        GATE.store(0, Ordering::SeqCst);
        cpu.rip = entry;
        cpu.gpr[4] = base + 0x8000;
        FORCED[1].store(
            vmmate_x86::mem::PARKS.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        vmmate_x86::mem::SPLIT_HOLD_HOOK
            .store(in_the_hold as extern "C" fn() as usize, Ordering::SeqCst);
        vmmate_x86::jit::AFTER_REQUEST_READ.store(
            after_request_read as extern "C" fn(*mut CpuState) as usize,
            Ordering::SeqCst,
        );
        // SAFETY: as above.
        let e = unsafe { emu.run(&mut cpu) };
        (e, end)
    });
    // the warm run's call returns at once
    let t = Instant::now();
    while GATE.load(Ordering::SeqCst) != 1 {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the warm run's callee never ran"
        );
        std::thread::sleep(Duration::from_micros(100));
    }
    GATE.store(2, Ordering::SeqCst);
    let t = Instant::now();
    while STOPPER_GO.load(Ordering::SeqCst) == 0 {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the run loop never read its request"
        );
        std::thread::sleep(Duration::from_micros(100));
    }
    split_incs(counter, 1);
    // parked through the stop (the fix): the callee runs after it and returns here
    let t = Instant::now();
    while GATE.load(Ordering::SeqCst) == 0 {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the callee never ran"
        );
        std::thread::sleep(Duration::from_micros(100));
    }
    GATE.store(2, Ordering::SeqCst);
    let (e, end) = native.join().expect("native thread");
    vmmate_x86::mem::SPLIT_HOLD_HOOK.store(0, Ordering::SeqCst);
    vmmate_x86::jit::AFTER_REQUEST_READ.store(0, Ordering::SeqCst);
    assert!(matches!(e, Exit::Boundary(a) if a == end), "{e:?}");
    // SAFETY: both threads are done.
    let v = unsafe { (counter as *const u32).read_unaligned() } as u64;
    assert_eq!(
        (v & 0xffff, v >> 16),
        (1, 2),
        "the split increment (low) and the two runs' aligned ones (high)"
    );
}
