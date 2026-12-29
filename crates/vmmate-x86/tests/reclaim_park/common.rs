//! Retired code caches and threads that are not in generated code, shared
//! by tests/cache_reclaim_park.rs (a bare Config) and vmmate-xtajit's tests/reclaim_engine.rs
//! (the engine's x64_config): each file gives `base()` and `setup()`.
//!
//! A thread parked in a native call made inline from generated code (an x64 call into ARM64EC
//! code through ec_call: a wait, a blocking system call) keeps only the cache it returns into,
//! and its return ring never sends it into an unmapped one; a run whose host frames were
//! abandoned (continuation style: native code called back into x64 code, which the engine
//! enters afresh at the top of the emulator stack) keeps nothing; a thread suspended at the run
//! loop's safe point keeps nothing; a thread running generated code keeps its caches, and a
//! fault in a retired one reports the guest state exactly. The callees are real host code
//! entered through an entry thunk, as in ec_flags.rs; one test at a time (the gates are
//! statics, and a cache one test unmaps may be mapped again by another's).

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, RECLAIM_AFTER_RESTING, RECLAIM_AFTER_SCRUB, RECLAIM_HELD, RECLAIM_HOOK,
    RECLAIMED, SAFE_POINT, SharedJit, TRACE_HOOK, data_area, ec_call_now, fault, harena_now,
    quiet_hold, reclaim_soon, replace_cache_now, rings_now, table_at, table_put_now, units_now,
};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit, Fault, testkit};

macro_rules! native_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            // the park callee's entry thunk: call it, then back into generated code through the
            // state's resume stub (as RetToEntryThunk with saved_sp set)
            ".p2align 4",
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_rcl_park) + 1"),
            concat!(".globl ", $p, "vmm_rcl_park"),
            $alt,
            concat!($p, "vmm_rcl_park:"),
            "stp x29, x30, [sp, #-16]!",
            "bl {wait}",
            "ldp x29, x30, [sp], #16",
            "ret",
            // the escape callee's entry thunk: the host frames of the run are given up, as the
            // engine's ExitToX64 does (saved_sp cleared: the inline call is not resumable), and
            // vmm_rcl_call returns 1 on the frame it saved
            ".p2align 4",
            "8:",
            "str xzr, [x28, #{saved_sp}]",
            "adrp x9, {top}@PAGE",
            "add x9, x9, {top}@PAGEOFF",
            "ldr x10, [x9]",
            "mov sp, x10",
            "mov x0, #1",
            "b 7f",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (8b - ", $p, "vmm_rcl_escape) + 1"),
            concat!(".globl ", $p, "vmm_rcl_escape"),
            concat!($p, "vmm_rcl_escape:"),
            "ret",
            // vmm_rcl_call(f, arg): f(arg) on a saved frame the escape returns to
            ".p2align 2",
            concat!(".globl ", $p, "vmm_rcl_call"),
            concat!($p, "vmm_rcl_call:"),
            "stp x29, x30, [sp, #-16]!",
            "stp x27, x28, [sp, #-16]!",
            "stp x25, x26, [sp, #-16]!",
            "stp x23, x24, [sp, #-16]!",
            "stp x21, x22, [sp, #-16]!",
            "stp x19, x20, [sp, #-16]!",
            "stp d14, d15, [sp, #-16]!",
            "stp d12, d13, [sp, #-16]!",
            "stp d10, d11, [sp, #-16]!",
            "stp d8, d9, [sp, #-16]!",
            "adrp x9, {top}@PAGE",
            "add x9, x9, {top}@PAGEOFF",
            "mov x10, sp",
            "str x10, [x9]",
            "mov x16, x0",
            "mov x0, x1",
            "blr x16",
            "7:",
            "ldp d8, d9, [sp], #16",
            "ldp d10, d11, [sp], #16",
            "ldp d12, d13, [sp], #16",
            "ldp d14, d15, [sp], #16",
            "ldp x19, x20, [sp], #16",
            "ldp x21, x22, [sp], #16",
            "ldp x23, x24, [sp], #16",
            "ldp x25, x26, [sp], #16",
            "ldp x27, x28, [sp], #16",
            "ldp x29, x30, [sp], #16",
            "ret",
            wait = sym vmm_rcl_wait,
            top = sym TOP,
            resume = const std::mem::offset_of!(CpuState, resume),
            saved_sp = const std::mem::offset_of!(CpuState, saved_sp),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_", ".alt_entry _vmm_rcl_park");
#[cfg(not(target_os = "macos"))]
native_code!("", "");

unsafe extern "C" {
    fn vmm_rcl_park();
    fn vmm_rcl_escape();
    fn vmm_rcl_call(f: unsafe extern "C" fn(*mut u8) -> u64, arg: *mut u8) -> u64;
}

/// vmm_rcl_call's saved host sp.
static TOP: AtomicU64 = AtomicU64::new(0);
/// Threads inside vmm_rcl_park, and the gate that lets them return.
static PARKED: AtomicU64 = AtomicU64::new(0);
static OPEN: AtomicBool = AtomicBool::new(false);
static PARK_HOOK: AtomicUsize = AtomicUsize::new(0);

extern "C" fn vmm_rcl_wait() {
    let h = PARK_HOOK.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: installed by a test in this module with this signature.
        let f: extern "C" fn() = unsafe { std::mem::transmute(h) };
        f();
        return;
    }
    PARKED.fetch_add(1, Ordering::SeqCst);
    while !OPEN.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    PARKED.fetch_sub(1, Ordering::SeqCst);
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    super::setup();
    OPEN.store(false, Ordering::SeqCst);
    PARK_HOOK.store(0, Ordering::SeqCst);
    RECLAIM_HOOK.store(0, Ordering::SeqCst);
    g
}

/// Guest code at a fresh mapping of its own: (start, the exit address = its last byte, a nop).
fn place(src: &str) -> (u64, u64) {
    let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec();
    // SAFETY: a fresh private mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (code.len() + 0x3fff) & !0x3fff,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    (m as u64, m as u64 + code.len() as u64 - 1)
}

/// The EC code map (bit (a >> 12) & 7 of byte a >> 15), reserved lazily, marking the callees.
fn ec_map() -> u64 {
    static MAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAP.get_or_init(|| {
        let len = (1usize << 48) >> 15;
        // SAFETY: a fresh anonymous reservation, never unmapped (the emulators read it).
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
        for f in [
            vmm_rcl_park as *const () as u64,
            vmm_rcl_escape as *const () as u64,
        ] {
            // SAFETY: inside the mapping.
            unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
        }
        map as u64
    })
}

/// [rbx]: the callees' addresses (park at +8, escape at +16).
fn callees() -> u64 {
    let b = Box::leak(Box::new([
        0u64,
        vmm_rcl_park as *const () as u64,
        vmm_rcl_escape as *const () as u64,
    ]));
    b.as_ptr() as u64
}

fn translator(cfg: Config, exits: &[u64]) -> std::sync::Arc<SharedJit> {
    let j = SharedJit::new(Config {
        inline_ec: true,
        cache_reclaim: true,
        ..cfg
    });
    assert!(j.lock().config().cache_reclaim);
    // the engine's native predicate (xtajit's is_ec) beside the bitmap: a call that does not go
    // inline (ec_call serving a suspend request first) leaves the run at the callee
    let callees = [park(), vmm_rcl_escape as *const () as u64];
    j.lock()
        .set_native_check(std::sync::Arc::new(move |a| callees.contains(&a)));
    j.lock().set_ec_bitmap(ec_map());
    for &e in exits {
        j.lock().add_exit(e);
    }
    j
}

fn retired(j: &SharedJit) -> usize {
    units_now(&j.lock()).1
}

/// A lock and unlock that looks for retired caches to unmap.
fn look(j: &SharedJit) {
    reclaim_soon(&mut j.lock());
    drop(j.lock());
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

/// n rounds of: a guest call and return (ring traffic), then a native call to the park callee.
fn park_loop(n: u32) -> String {
    format!(
        "jmp 2f; 1: add $1,%r14d; ret; 2: mov ${n},%r12d; 0: call 1b; call *8(%rbx); add $1,%r13d; dec %r12d; jnz 0b; nop"
    )
}

/// A guest stack that outlives every run on it (leaked: a run's frames may be abandoned).
fn stack() -> u64 {
    let s: &'static mut [u64] = Box::leak(vec![0u64; 1 << 15].into_boxed_slice());
    (s.as_ptr() as u64 + 8 * (1 << 15) - 64) & !15
}

/// Runs p on a fresh state until end; returns (r13d, r14d). The state is published in ${cpu}
/// for a test that pokes it.
fn run_to(
    th: &mut JitThread,
    p: u64,
    end: u64,
    data: u64,
    cpu_out: Option<&AtomicPtr<CpuState>>,
) -> (u32, u32) {
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = p;
    cpu.gpr[reg::RBX] = data;
    cpu.gpr[reg::RSP] = stack();
    if let Some(c) = cpu_out {
        c.store(&mut *cpu, Ordering::SeqCst);
    }
    // SAFETY: the code and the callees' table are ours, the stack lives across the run.
    let e = unsafe { run_host(th, &mut cpu) };
    if let Some(c) = cpu_out {
        c.store(std::ptr::null_mut(), Ordering::SeqCst);
    }
    assert_eq!(e, Exit::Boundary(end), "rip {:#x}", cpu.rip);
    (cpu.gpr[reg::R13] as u32, cpu.gpr[reg::R14] as u32)
}

fn park() -> u64 {
    vmm_rcl_park as *const () as u64
}

/// A run, with the host's call of the park callee when the run leaves at it (as the engine's
/// native call: the callee's effect, the return address popped).
///
/// # Safety
/// As [`JitThread::run`].
unsafe fn run_host(th: &mut JitThread, cpu: &mut CpuState) -> Exit {
    loop {
        // SAFETY: the caller's.
        let e = unsafe { th.run(cpu) };
        if e != Exit::Boundary(park()) {
            return e;
        }
        vmm_rcl_wait();
        let rsp = cpu.gpr[reg::RSP];
        // SAFETY: the guest stack the call pushed its return address on.
        cpu.rip = unsafe { (rsp as *const u64).read() };
        cpu.gpr[reg::RSP] = rsp + 8;
    }
}

fn counts() -> (u64, u64) {
    (
        RECLAIMED.load(Ordering::Relaxed),
        RECLAIM_HELD.load(Ordering::Relaxed),
    )
}

#[test]
fn a_parked_thread_pins_only_the_cache_it_returns_into() {
    let _s = serial();
    let (p, end) = place(&park_loop(3));
    let j = translator(super::base(), &[end]);
    let data = callees();
    let (freed0, held0) = counts();
    let first = units_now(&j.lock()).0[0].0;
    let a = {
        let j = j.clone();
        std::thread::spawn(move || run_to(&mut JitThread::new(j), p, end, data, None))
    };
    wait_for("the park", || PARKED.load(Ordering::SeqCst) == 1);
    for _ in 0..3 {
        replace_cache_now(&mut j.lock());
    }
    look(&j);
    let (now, freed, held) = (retired(&j), counts().0 - freed0, counts().1 - held0);
    println!("parked: {now} retired, {freed} reclaimed, {held} held looks");
    assert_eq!(
        now, 1,
        "a thread parked in a native call keeps only the cache it returns into ({freed} reclaimed, {held} held)"
    );
    assert!(
        vmmate_x86::jit::cache::contains(first as u64),
        "the parked thread's cache is still mapped"
    );
    let (rings, indirect) = rings_now(&j.lock());
    assert!(
        rings
            .iter()
            .flatten()
            .all(|&(k, h)| (k, h) == (0, indirect as u64)),
        "the parked thread's ring was emptied"
    );
    OPEN.store(true, Ordering::SeqCst);
    assert_eq!(
        a.join().expect("runner"),
        (3, 3),
        "the parked thread came back right"
    );
    look(&j);
    assert_eq!(retired(&j), 0, "unmapped once it left");
}

/// The return ring of a parked thread predicts a return into an evicted unit (its caller's
/// continuation) while the native call it made lives in a newer one: the evicted unit goes,
/// and the return after the park is looked up instead of followed into unmapped code.
#[test]
fn a_ring_prediction_into_an_unmapped_unit_is_never_followed() {
    let _s = serial();
    // (RSP 16-byte aligned at the native call, as the x64 ABI keeps it)
    let (g, g_end) = place("sub $8,%rsp; call *8(%rbx); add $8,%rsp; add $1,%r14d; ret; nop");
    let (m, end) = place(&format!("movabs ${g}, %rax; call *%rax; add $1,%r13d; nop"));
    let j = translator(
        Config {
            cache_units: 3,
            ..super::base()
        },
        &[end],
    );
    let data = callees();
    // both translated in the first cache, G calling a guest function where the parked run
    // calls the native callee: the callee's ARM64EC entry (and with it the ec_call stub the
    // thread parks in) comes from the cache current at the park, not from the first one
    let (h, _) = place("ret; nop");
    let guest = Box::leak(Box::new([0u64, h, 0])).as_ptr() as u64;
    assert_eq!(
        run_to(&mut JitThread::new(j.clone()), m, end, guest, None),
        (1, 1)
    );
    let first = units_now(&j.lock()).0[0];
    // the first cache becomes a unit; G goes, so the next call translates it in the new cache
    replace_cache_now(&mut j.lock());
    j.lock().invalidate(g, g_end - g + 1);
    let (freed0, _) = counts();
    let a = {
        let j = j.clone();
        std::thread::spawn(move || run_to(&mut JitThread::new(j), m, end, data, None))
    };
    wait_for("the park", || PARKED.load(Ordering::SeqCst) == 1);
    // two more rotations evict the first unit (M's code, the ring's prediction)
    replace_cache_now(&mut j.lock());
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(
        retired(&j),
        0,
        "the evicted unit was unmapped while the thread was parked"
    );
    assert!(counts().0 > freed0);
    assert!(
        !vmmate_x86::jit::cache::contains(first.0 as u64),
        "the first unit is no longer generated code"
    );
    let (rings, _) = rings_now(&j.lock());
    assert!(
        rings
            .iter()
            .flatten()
            .all(|&(_, h)| !(first.0..first.1).contains(&(h as usize))),
        "no ring entry predicts into the unmapped unit"
    );
    OPEN.store(true, Ordering::SeqCst);
    assert_eq!(
        a.join().expect("runner"),
        (1, 1),
        "the return after the park was looked up"
    );
}

/// As above with the ring run past its bottom: 4500 nested calls (the ring holds 4096) under
/// `Config::ring_fault` push their last predictions into the page below the ring, where they
/// stay while the thread is parked; the evicted unit's predictions go from there too, and
/// every return after the park is looked up.
#[test]
fn a_deep_ring_prediction_into_an_unmapped_unit_is_never_followed() {
    const DEPTH: u32 = 4500;
    let _s = serial();
    let (g, g_end) = place("sub $8,%rsp; call *8(%rbx); add $8,%rsp; add $1,%r14d; ret; nop");
    let (m, end) = place(&format!(
        "mov ${DEPTH},%r12d; movabs ${g},%rax; call 1f; add $1,%r13d; jmp 3f; \
         1: dec %r12d; jz 2f; call 1b; add $1,%r14d; ret; 2: call *%rax; add $1,%r14d; ret; 3: nop"
    ));
    let j = translator(
        Config {
            cache_units: 3,
            dispatch2: true,
            ring_fault: true,
            ..super::base()
        },
        &[end],
    );
    let data = callees();
    let (h, _) = place("ret; nop");
    let guest = Box::leak(Box::new([0u64, h, 0])).as_ptr() as u64;
    assert_eq!(
        run_to(&mut JitThread::new(j.clone()), m, end, guest, None),
        (1, DEPTH + 1)
    );
    let first = units_now(&j.lock()).0[0];
    replace_cache_now(&mut j.lock());
    j.lock().invalidate(g, g_end - g + 1);
    let a = {
        let j = j.clone();
        std::thread::spawn(move || run_to(&mut JitThread::new(j), m, end, data, None))
    };
    wait_for("the park", || PARKED.load(Ordering::SeqCst) == 1);
    let into_first = |rings: &[Vec<(u64, u64)>]| {
        rings
            .iter()
            .flatten()
            .filter(|&&(_, h)| (first.0..first.1).contains(&(h as usize)))
            .count()
    };
    let predicted = into_first(&rings_now(&j.lock()).0);
    assert!(
        predicted > 4096,
        "the parked thread's ring ran past its bottom with predictions into the first unit \
         ({predicted})"
    );
    replace_cache_now(&mut j.lock());
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(
        retired(&j),
        0,
        "the evicted unit was unmapped while the thread was parked"
    );
    assert!(!vmmate_x86::jit::cache::contains(first.0 as u64));
    assert_eq!(
        into_first(&rings_now(&j.lock()).0),
        0,
        "no ring entry, below the ring's bottom included, predicts into the unmapped unit"
    );
    OPEN.store(true, Ordering::SeqCst);
    assert_eq!(
        a.join().expect("runner"),
        (1, DEPTH + 1),
        "every return after the park was looked up"
    );
}

/// A late ARM64EC entry (an indirect stub that read the EcCall slot before a retirement moved
/// it stores `(target, the retired cache's ec_call)` after it) taken by a thread already past
/// the retirement, and overwritten before any reclaim scan could see it: the thread parks in
/// the retired cache's ec_call, and the cache stays until it came back (independent review of
/// a scan that found no entry unmapped it).
#[test]
fn a_late_arm64ec_entry_taken_and_overwritten_keeps_its_cache() {
    let _s = serial();
    let (p, end) = place(&park_loop(1));
    let j = translator(super::base(), &[end]);
    let data = callees();
    let first = units_now(&j.lock()).0[0].0;
    let old_ec = ec_call_now(&j.lock());
    // the late stub's thread, still in the first cache's code: it keeps the cache until it
    // stored its entry and moved on
    let hold = quiet_hold(&mut j.lock(), 0);
    replace_cache_now(&mut j.lock());
    table_put_now(&mut j.lock(), park(), old_ec);
    // a thread past the retirement takes that entry: into the first cache's ec_call, parked
    let cpu = std::sync::Arc::new(AtomicPtr::new(std::ptr::null_mut()));
    let a = {
        let (j, cpu) = (j.clone(), cpu.clone());
        std::thread::spawn(move || run_to(&mut JitThread::new(j), p, end, data, Some(&cpu)))
    };
    wait_for("the park", || PARKED.load(Ordering::SeqCst) == 1);
    let c = cpu.load(Ordering::SeqCst);
    // SAFETY: the runner's state, alive and still while it waits in the callee.
    let (resume, saved_sp) = unsafe { ((*c).resume, (*c).saved_sp) };
    // (the engine's indirect call sites first go through the dispatcher, which makes the
    // call at the native predicate: then the late entry was never taken, and the cache goes)
    let inline = saved_sp != 0;
    assert!(
        inline || !super::BARE,
        "a bare Config's indirect call takes the table's entry"
    );
    if inline {
        assert!(
            (first..first + 0x40_0000).contains(&(resume as usize)),
            "parked in the first cache's ec_call (resume {resume:#x})"
        );
    }
    // the slot is overwritten (another target hashing there, or the same one entered anew)
    let new_ec = ec_call_now(&j.lock());
    assert_ne!(new_ec, old_ec);
    table_put_now(&mut j.lock(), park(), new_ec);
    drop(hold);
    look(&j);
    let (kept, mapped) = (retired(&j), vmmate_x86::jit::cache::contains(first as u64));
    OPEN.store(true, Ordering::SeqCst);
    let back = a.join().expect("runner");
    assert_eq!(
        (kept, mapped),
        (inline as usize, inline),
        "the first cache stays exactly while the parked thread returns into its resume stub"
    );
    assert_eq!(back, (1, 1), "the parked thread came back right");
    look(&j);
    assert_eq!(retired(&j), 0, "unmapped once it left");
}

/// The pair an abandoned run gets (leaked: its frames are given up).
struct Run {
    th: JitThread,
    cpu: CpuState,
}

unsafe extern "C" fn run_it(arg: *mut u8) -> u64 {
    // SAFETY: the Run the test passes, alive (leaked).
    let r = unsafe { &mut *(arg as *mut Run) };
    // SAFETY: the guest code and stack are the test's.
    let e = unsafe { r.th.run(&mut r.cpu) };
    panic!("the escaping run returned {e:?}");
}

#[test]
fn an_abandoned_run_does_not_pin_later_caches() {
    let _s = serial();
    let (esc, esc_end) = place("call *16(%rbx); nop");
    let (p, end) = place("jmp 2f; 1: add $1,%r14d; ret; 2: call 1b; nop");
    let j = translator(super::base(), &[esc_end, end]);
    let data = callees();
    let run = Box::leak(Box::new(Run {
        th: JitThread::new(j.clone()),
        cpu: CpuState::new(),
    }));
    run.cpu.rip = esc;
    run.cpu.gpr[reg::RBX] = data;
    run.cpu.gpr[reg::RSP] = stack();
    // SAFETY: run_it gets the leaked Run; the escape returns 1 through the saved frame with
    // every callee-saved register restored.
    let r = unsafe { vmm_rcl_call(run_it, run as *mut Run as *mut u8) };
    assert_eq!(r, 1, "the run escaped");
    // the same thread enters the emulator afresh (the engine's enter_run_loop, reusing its
    // own CpuState), as after a callback; its runs end normally from here on
    for _ in 0..4 {
        run.cpu.rip = p;
        run.cpu.gpr[reg::RSP] = stack();
        // SAFETY: the code and stack are ours.
        assert_eq!(unsafe { run.th.run(&mut run.cpu) }, Exit::Boundary(end));
        replace_cache_now(&mut j.lock());
        look(&j);
        assert_eq!(
            retired(&j),
            0,
            "no thread is in generated code: the retired cache goes"
        );
    }
}

static SUSPENDED: AtomicU64 = AtomicU64::new(0);

/// The host's safe point (xtajit's suspend::safe_point): the request served, the thread held
/// until the gate opens.
extern "C" fn hold_suspended(cpu: *mut CpuState) -> u64 {
    // SAFETY: the running thread's own state.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    SUSPENDED.fetch_add(1, Ordering::SeqCst);
    while !OPEN.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    SUSPENDED.fetch_sub(1, Ordering::SeqCst);
    0
}

/// SuspendThread on a thread in generated code: the request is served at its next block entry,
/// where the run loop waits in the host's safe point; caches retired meanwhile go, and the
/// thread goes on right when resumed.
#[test]
fn a_thread_suspended_in_generated_code_keeps_nothing() {
    let _s = serial();
    let _reset = ResetHooks;
    let (p, end) = place("jmp 2f; 1: add $1,%r14d; ret; 2: call 1b; cmpq $0,(%rbx); je 2b; nop");
    let j = translator(super::base(), &[end]);
    let data = callees();
    SAFE_POINT.store(hold_suspended as *const () as usize, Ordering::SeqCst);
    let cpu = std::sync::Arc::new(AtomicPtr::new(std::ptr::null_mut()));
    let a = {
        let (j, cpu) = (j.clone(), cpu.clone());
        std::thread::spawn(move || run_to(&mut JitThread::new(j), p, end, data, Some(&cpu)))
    };
    wait_for("the run", || !cpu.load(Ordering::SeqCst).is_null());
    std::thread::sleep(std::time::Duration::from_millis(20));
    let c = cpu.load(Ordering::SeqCst);
    // SAFETY: the runner's state, alive until its run returns (it waits for the gate).
    unsafe {
        std::sync::atomic::AtomicU8::from_ptr((&raw mut (*c).pending).cast::<u8>())
            .store(1, Ordering::SeqCst)
    };
    wait_for("the suspension", || SUSPENDED.load(Ordering::SeqCst) == 1);
    for _ in 0..3 {
        replace_cache_now(&mut j.lock());
    }
    look(&j);
    assert_eq!(retired(&j), 0, "a suspended thread keeps no retired cache");
    // SAFETY: the callees' table's first word, the loop's flag.
    unsafe { (data as *mut u64).write_volatile(1) };
    OPEN.store(true, Ordering::SeqCst);
    let (_, calls) = a.join().expect("runner");
    assert!(calls > 0);
    SAFE_POINT.store(0, Ordering::SeqCst);
}

/// A thread still running a retired cache's block keeps it, and the fault it then takes there
/// reports the guest state exactly (RIP at the faulting instruction, its registers as they
/// were); once it left, the cache goes.
#[test]
fn a_fault_in_a_retired_cache_is_exact() {
    let _s = serial();
    const LEN: usize = 256 << 20;
    let buf = |fill| {
        // SAFETY: a fresh private mapping of our own (leaked).
        let m = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(m, libc::MAP_FAILED);
        if fill {
            // SAFETY: the mapping.
            unsafe { std::ptr::write_bytes(m as *mut u8, 0xab, LEN) };
        }
        m as u64
    };
    let (src, dst) = (buf(true), buf(false));
    let (p, end) = place(&format!(
        "mov ${LEN}, %rcx; movabs ${src}, %rsi; movabs ${dst}, %rdi; cld; rep movsb; mov $7, %r12d; movl 0x10, %eax; nop"
    ));
    let _reset = ResetHooks;
    IN_BLOCK.store(0, Ordering::SeqCst);
    let j = translator(
        Config {
            trace_blocks: true,
            ..super::base()
        },
        &[end],
    );
    TRACE_HOOK.store(hold_in_block as *const () as usize, Ordering::SeqCst);
    let a = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut cpu = CpuState::new();
            cpu.rip = p;
            cpu.gpr[reg::RSP] = stack();
            let mut th = JitThread::new(j);
            // SAFETY: the code and buffers are ours.
            let e = unsafe { th.run(&mut cpu) };
            (e, cpu)
        })
    };
    // SAFETY: reads of the destination the runner writes (bytes; a torn view is fine).
    let at = |k: usize| unsafe { ((dst as *const u8).add(k)).read_volatile() };
    // (held at the block's entry, in the cache the copy and the fault then run in)
    wait_for("the block's entry", || IN_BLOCK.load(Ordering::SeqCst) == 1);
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(retired(&j), 1, "a thread in the retired cache keeps it");
    TRACE_HOOK.store(0, Ordering::SeqCst);
    OPEN.store(true, Ordering::SeqCst);
    let (e, cpu) = a.join().expect("runner");
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    let fault_at = end - 7;
    assert_eq!(
        (
            cpu.rip,
            cpu.fault_addr,
            cpu.gpr[reg::RCX],
            cpu.gpr[reg::R12] as u32
        ),
        (fault_at, 0x10, 0, 7),
        "the fault's guest state"
    );
    assert_eq!(at(LEN - 1), 0xab, "the copy completed before the fault");
    look(&j);
    assert_eq!(retired(&j), 0, "unmapped once the thread left");
}

/// SEH through a retired cache: a fault in code of a cache that is then retired reports the
/// guest state exactly; the cache goes while the thread is out of generated code (the
/// exception being dispatched), though the thread's return ring and its guest stack still
/// hold returns into its blocks; the handler continues after the fault (as NtContinue, a fresh
/// run entered through a block another thread translated in the new cache) and every return
/// is looked up, never followed into the unmapped cache.
#[test]
fn a_handler_resuming_after_a_fault_in_a_reclaimed_cache_returns_right() {
    let _s = serial();
    let (g, _) = place("movl 0x10, %eax; ret; nop");
    let (f, _) = place(&format!(
        "movabs ${g}, %rax; call *%rax; add $1,%r14d; ret; nop"
    ));
    let (m, end) = place(&format!("movabs ${f}, %rax; call *%rax; add $1,%r13d; nop"));
    let j = translator(super::base(), &[end]);
    let mut a = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = m;
    cpu.gpr[reg::R12] = 5;
    cpu.gpr[reg::RSP] = stack();
    // SAFETY: the code and stack are ours.
    assert_eq!(unsafe { a.run(&mut cpu) }, Exit::Fault(Fault::PageFault));
    assert_eq!(
        (
            cpu.rip,
            cpu.fault_addr,
            cpu.gpr[reg::RAX],
            cpu.gpr[reg::R12]
        ),
        (g, 0x10, g, 5),
        "the fault's guest state"
    );
    let first = units_now(&j.lock()).0[0];
    let stale = |rings: &[Vec<(u64, u64)>]| {
        rings
            .iter()
            .flatten()
            .filter(|&&(_, h)| (first.0..first.1).contains(&(h as usize)))
            .count()
    };
    let before = stale(&rings_now(&j.lock()).0);
    // the dispatch: the cache is retired, another thread translates the handler's
    // continuation (after the faulting instruction) in the new one
    replace_cache_now(&mut j.lock());
    let resume = g + 7;
    {
        let mut b = JitThread::new(j.clone());
        let mut cpu = Box::new(CpuState::new());
        let sp = stack() - 8;
        // SAFETY: a slot of our own stack: the return to the exit.
        unsafe { (sp as *mut u64).write(end) };
        cpu.rip = resume;
        cpu.gpr[reg::RSP] = sp;
        // SAFETY: the code and stack are ours.
        assert_eq!(unsafe { b.run(&mut cpu) }, Exit::Boundary(end));
    }
    look(&j);
    assert_eq!(
        retired(&j),
        0,
        "no thread is in generated code: the retired cache goes"
    );
    assert!(
        !vmmate_x86::jit::cache::contains(first.0 as u64),
        "the first cache is no longer generated code"
    );
    assert!(before > 0, "the thread's ring held returns into the cache");
    // the handler continues at the next instruction, the guest stack as the fault left it
    cpu.rip = resume;
    // SAFETY: the code and stack are ours.
    assert_eq!(unsafe { a.run(&mut cpu) }, Exit::Boundary(end));
    assert_eq!(
        (
            cpu.gpr[reg::R13] as u32,
            cpu.gpr[reg::R14] as u32,
            cpu.gpr[reg::R12]
        ),
        (1, 1, 5),
        "both returns after the handler"
    );
}

/// Many threads translate and run a large program through small caches (replaced as they
/// fill, and by force), with guest calls and inline native calls: every result is right,
/// retired caches are unmapped, and their number stays bounded. The bound holds for any
/// scheduling: the forced replacements come in batches, and each batch waits until every
/// runner started and finished two runs after it (one quiescence for each of reclaim's two
/// rounds), however long a loaded machine takes.
#[test]
fn many_threads_through_small_caches_stay_bounded() {
    let _s = serial();
    OPEN.store(true, Ordering::SeqCst);
    const BLOCKS: u32 = 6000;
    let mut src = String::from("jmp 9f; 8: add $1,%r14d; ret; 9:");
    // (the sum in r15d: callee-saved across the native calls, as x64 code keeps it)
    let mut want: u32 = 0;
    let mut calls = 0u32;
    for i in 0..BLOCKS {
        let k = i.wrapping_mul(2654435761) >> 8;
        src.push_str(&format!(" add ${k}, %r15d; rol $3, %r15d;"));
        want = want.wrapping_add(k).rotate_left(3);
        if i % 97 == 0 {
            src.push_str(" call *8(%rbx);");
        }
        if i % 31 == 0 {
            src.push_str(" call 8b;");
            calls += 1;
        }
        src.push_str(" jmp 1f; 1:");
    }
    src.push_str(" nop");
    let (p, end) = place(&src.replace(';', "\n"));
    let j = translator(
        Config {
            cache_bytes: 4 << 20,
            ..super::base()
        },
        &[end],
    );
    let data = callees();
    let (freed0, _) = counts();
    let stop = AtomicBool::new(false);
    let most = AtomicU64::new(0);
    let runs: [AtomicU64; 6] = Default::default();
    std::thread::scope(|sc| {
        for k in 0..6 {
            let (j, stop, runs) = (j.clone(), &stop, &runs);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                let sp = stack();
                while !stop.load(Ordering::Relaxed) {
                    let mut cpu = Box::new(CpuState::new());
                    cpu.rip = p;
                    cpu.gpr[reg::RBX] = data;
                    cpu.gpr[reg::RSP] = sp;
                    // SAFETY: the code, table and stack are ours.
                    let e = unsafe { run_host(&mut th, &mut cpu) };
                    assert_eq!(
                        e,
                        Exit::Boundary(end),
                        "rip {:#x} (code {p:#x}..={end:#x}), fault at {:#x}, rsp {:#x}",
                        cpu.rip,
                        cpu.fault_addr,
                        cpu.gpr[reg::RSP]
                    );
                    assert_eq!(
                        (
                            cpu.gpr[reg::R15] as u32,
                            cpu.gpr[reg::R13] as u32,
                            cpu.gpr[reg::R14] as u32
                        ),
                        (want, 0, calls),
                        "a run's result"
                    );
                    runs[k].fetch_add(1, Ordering::SeqCst);
                }
            });
        }
        // (each runner finishes the run it is in, then a whole run that started after now)
        let two_runs = || {
            let at: Vec<u64> = runs.iter().map(|r| r.load(Ordering::SeqCst)).collect();
            wait_for("every runner's next two runs", || {
                runs.iter()
                    .zip(&at)
                    .all(|(r, &a)| r.load(Ordering::SeqCst) >= a + 2)
            });
            look(&j);
        };
        for _ in 0..15 {
            for _ in 0..8 {
                replace_cache_now(&mut j.lock());
                most.fetch_max(retired(&j) as u64, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            two_runs();
            two_runs();
        }
        stop.store(true, Ordering::Relaxed);
    });
    look(&j);
    let freed = counts().0 - freed0;
    println!(
        "stress: {freed} reclaimed, at most {} retired at once",
        most.load(Ordering::Relaxed)
    );
    assert!(freed >= 100, "retired caches were unmapped ({freed})");
    assert!(
        most.load(Ordering::Relaxed) <= 16,
        "retired caches stayed bounded ({})",
        most.load(Ordering::Relaxed)
    );
    assert_eq!(
        retired(&j),
        0,
        "every retired cache unmapped once the runners stopped"
    );
}

static IN_BLOCK: AtomicU64 = AtomicU64::new(0);

extern "C" fn hold_in_block() {
    IN_BLOCK.fetch_add(1, Ordering::SeqCst);
    while !OPEN.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    IN_BLOCK.fetch_sub(1, Ordering::SeqCst);
}

struct ResetHooks;

impl Drop for ResetHooks {
    fn drop(&mut self) {
        TRACE_HOOK.store(0, Ordering::SeqCst);
        SAFE_POINT.store(0, Ordering::SeqCst);
        RECLAIM_HOOK.store(0, Ordering::SeqCst);
        PARK_HOOK.store(0, Ordering::SeqCst);
        OPEN.store(true, Ordering::SeqCst);
        trace_gate_release(u64::MAX);
    }
}

/// Retiring and reclaiming a cache frees its interpreter-helper `HInst` arena together with
/// the cache (never at retirement alone), so repeated churn stays bounded.
#[test]
fn harena_shrinks_after_retire_and_reclaim() {
    let _s = serial();
    // carried_entry-eligible prefix followed by 64-bit rclq (always runs via helper_interp)
    let (p, end) = place("mov %r12,%r15; add $1,%r15; stc; rclq $1,%r15; stc; rclq $1,%r15; nop");
    let j = translator(super::base(), &[end]);
    let mut th = JitThread::new(j.clone());
    let mut run_one = || {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = p;
        cpu.gpr[reg::R12] = 5;
        cpu.gpr[reg::RSP] = stack();
        // SAFETY: the code and stack are ours.
        assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(end));
        assert_eq!(cpu.gpr[reg::R15], 27);
    };
    run_one();
    assert!(j.lock().stats().helper_insts >= 2);
    let (boxes, bytes) = harena_now(&j.lock());
    assert!(
        boxes >= 2 && bytes > 0,
        "helper instructions allocated ({boxes}, {bytes})"
    );
    {
        let mut g = j.lock();
        replace_cache_now(&mut g);
        assert_eq!(
            harena_now(&g),
            (boxes, bytes),
            "retirement alone keeps harena until reclaim"
        );
    }
    look(&j);
    assert_eq!(retired(&j), 0, "retired cache unmapped");
    assert_eq!(
        harena_now(&j.lock()),
        (0, 0),
        "harena freed together with the reclaimed cache"
    );
    for _ in 0..5 {
        run_one();
        assert!(harena_now(&j.lock()).0 >= 2);
        replace_cache_now(&mut j.lock());
        look(&j);
        assert_eq!(retired(&j), 0);
        assert_eq!(harena_now(&j.lock()), (0, 0));
    }
}

/// Under `Config::cache_units`, evicting and reclaiming the oldest unit frees only that unit's
/// `HInst`s; surviving units keep theirs and continue running their helper instructions.
#[test]
fn harena_units_evict_frees_only_reclaimed_unit() {
    let _s = serial();
    let (p0, e0) = place("mov $0x10, %r15; stc; rclq $1, %r15; stc; rclq $1, %r15; nop");
    let (p1, e1) = place("mov $0x20, %r15; stc; rclq $1, %r15; stc; rclq $1, %r15; nop");
    let (p2, e2) = place("mov $0x30, %r15; stc; rclq $1, %r15; stc; rclq $1, %r15; nop");
    let j = translator(
        Config {
            cache_units: 3,
            ..super::base()
        },
        &[e0, e1, e2],
    );
    let mut th = JitThread::new(j.clone());
    let mut run_one = |p: u64, end: u64, want: u64| {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = p;
        cpu.gpr[reg::RSP] = stack();
        // SAFETY: the code and stack are ours.
        assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(end));
        assert_eq!(cpu.gpr[reg::R15], want);
    };
    run_one(p0, e0, 0x43);
    let h0 = harena_now(&j.lock()).0;
    assert!(h0 >= 2);
    replace_cache_now(&mut j.lock());
    run_one(p1, e1, 0x83);
    let h01 = harena_now(&j.lock()).0;
    assert!(h01 > h0);
    replace_cache_now(&mut j.lock());
    run_one(p2, e2, 0xc3);
    let h012 = harena_now(&j.lock()).0;
    assert!(h012 > h01);
    {
        let mut g = j.lock();
        replace_cache_now(&mut g);
        assert_eq!(
            harena_now(&g).0,
            h012,
            "eviction alone keeps harena until reclaim"
        );
    }
    look(&j);
    assert_eq!(retired(&j), 0, "evicted unit unmapped");
    assert_eq!(
        harena_now(&j.lock()).0,
        h012 - h0,
        "only the evicted unit's harena was freed"
    );
    run_one(p1, e1, 0x83);
    run_one(p2, e2, 0xc3);
    assert_eq!(
        harena_now(&j.lock()).0,
        h012 - h0,
        "surviving units ran their existing HInsts without retranslating"
    );
}

/// A thread parked in an inline native call keeps its own cache's `HInst`s alive while newer
/// retired caches' `HInst`s are freed; once it returns and leaves, its cache's `HInst`s go too.
#[test]
fn parked_thread_pins_its_caches_hinsts_while_newer_caches_free() {
    let _s = serial();
    let _reset = ResetHooks;
    let (p, end) = place(
        "jmp 2f; 1: add $1,%r14d; ret; 2: mov $3,%r12d; 0: call 1b; stc; rclq $1,%r15; call *8(%rbx); add $1,%r13d; dec %r12d; jnz 0b; nop",
    );
    let (other, other_end) = place("mov $0x55, %r15; stc; rclq $1, %r15; nop");
    let j = translator(super::base(), &[end, other_end]);
    let data = callees();
    let a = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = p;
            cpu.gpr[reg::RBX] = data;
            cpu.gpr[reg::RSP] = stack();
            let mut th = JitThread::new(j);
            // SAFETY: the code, table and stack are ours.
            let e = unsafe { run_host(&mut th, &mut cpu) };
            assert_eq!(e, Exit::Boundary(end), "rip {:#x}", cpu.rip);
            (
                cpu.gpr[reg::R13] as u32,
                cpu.gpr[reg::R14] as u32,
                cpu.gpr[reg::R15],
            )
        })
    };
    wait_for("the park", || PARKED.load(Ordering::SeqCst) == 1);
    let (h0, b0) = harena_now(&j.lock());
    assert!(h0 >= 1 && b0 > 0, "parked cache's HInsts allocated");
    let mut b = JitThread::new(j.clone());
    let mut run_other = || {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = other;
        cpu.gpr[reg::RSP] = stack();
        // SAFETY: the code and stack are ours.
        assert_eq!(unsafe { b.run(&mut cpu) }, Exit::Boundary(other_end));
        assert_eq!(cpu.gpr[reg::R15], 0xab);
    };
    for _ in 0..2 {
        replace_cache_now(&mut j.lock());
        run_other();
        assert!(harena_now(&j.lock()).0 > h0);
    }
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(
        retired(&j),
        1,
        "parked thread pins only the cache it returns into"
    );
    assert_eq!(
        harena_now(&j.lock()),
        (h0, b0),
        "newer retired caches' harena freed; parked cache's kept"
    );
    OPEN.store(true, Ordering::SeqCst);
    assert_eq!(
        a.join().expect("runner"),
        (3, 3, 7),
        "parked thread finished with exact helper results"
    );
    look(&j);
    assert_eq!(retired(&j), 0, "parked cache unmapped once it left");
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(retired(&j), 0);
    assert_eq!(
        harena_now(&j.lock()),
        (0, 0),
        "all harena memory freed once every cache is reclaimed"
    );
}

/// A thread suspended at the run loop's safe point keeps neither retired caches nor their
/// `HInst`s; after resume it retranslates into the new cache and runs its helper instruction.
#[test]
fn suspended_thread_at_safe_point_releases_harena() {
    let _s = serial();
    let _reset = ResetHooks;
    let (p, end) = place(
        "jmp 2f; 1: stc; rclq $1,%r15; add $1,%r14d; ret; 2: call 1b; cmpq $0,(%rbx); je 2b; nop",
    );
    let j = translator(super::base(), &[end]);
    let data = callees();
    SAFE_POINT.store(hold_suspended as *const () as usize, Ordering::SeqCst);
    let cpu = std::sync::Arc::new(AtomicPtr::new(std::ptr::null_mut()));
    let a = {
        let (j, cpu) = (j.clone(), cpu.clone());
        std::thread::spawn(move || {
            let mut st = Box::new(CpuState::new());
            st.rip = p;
            st.gpr[reg::RBX] = data;
            st.gpr[reg::RSP] = stack();
            cpu.store(&mut *st, Ordering::SeqCst);
            let mut th = JitThread::new(j);
            // SAFETY: the code, table and stack are ours.
            let e = unsafe { run_host(&mut th, &mut st) };
            cpu.store(std::ptr::null_mut(), Ordering::SeqCst);
            assert_eq!(e, Exit::Boundary(end), "rip {:#x}", st.rip);
            (st.gpr[reg::R14] as u32, st.gpr[reg::R15])
        })
    };
    wait_for("the run", || !cpu.load(Ordering::SeqCst).is_null());
    wait_for("the helper translated", || harena_now(&j.lock()).0 >= 1);
    let c = cpu.load(Ordering::SeqCst);
    // SAFETY: the runner's state, alive until its run returns (it waits for the gate).
    unsafe {
        std::sync::atomic::AtomicU8::from_ptr((&raw mut (*c).pending).cast::<u8>())
            .store(1, Ordering::SeqCst)
    };
    wait_for("the suspension", || SUSPENDED.load(Ordering::SeqCst) == 1);
    assert!(harena_now(&j.lock()).0 >= 1);
    for _ in 0..3 {
        replace_cache_now(&mut j.lock());
    }
    look(&j);
    assert_eq!(retired(&j), 0, "a suspended thread keeps no retired cache");
    assert_eq!(
        harena_now(&j.lock()),
        (0, 0),
        "a suspended thread keeps no retired harena"
    );
    OPEN.store(true, Ordering::SeqCst);
    wait_for("the helper retranslated", || harena_now(&j.lock()).0 >= 1);
    // SAFETY: the callees' table's first word, the loop's flag.
    unsafe { (data as *mut u64).write_volatile(1) };
    let (calls, r15) = a.join().expect("runner");
    assert!(calls > 0 && r15 != 0);
}

/// A thread paused mid-block inside a retired cache keeps that cache and its `HInst`s alive so
/// helper-executed instructions (`rclq`) in the retired block still run and return exact results.
#[test]
fn a_helper_inst_in_a_retired_pinned_cache_still_runs() {
    let _s = serial();
    let _reset = ResetHooks;
    IN_BLOCK.store(0, Ordering::SeqCst);
    let (p, end) = place("mov $0x1234, %r15; stc; rclq $1, %r15; stc; rclq $1, %r15; nop");
    let j = translator(
        Config {
            trace_blocks: true,
            ..super::base()
        },
        &[end],
    );
    TRACE_HOOK.store(hold_in_block as *const () as usize, Ordering::SeqCst);
    let a = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = p;
            cpu.gpr[reg::RSP] = stack();
            let mut th = JitThread::new(j);
            // SAFETY: the code and stack are ours.
            let e = unsafe { th.run(&mut cpu) };
            (e, cpu.gpr[reg::R15])
        })
    };
    wait_for("block entry", || IN_BLOCK.load(Ordering::SeqCst) == 1);
    let (h0, b0) = harena_now(&j.lock());
    assert!(h0 >= 2 && b0 > 0, "block's HInsts allocated ({h0}, {b0})");
    replace_cache_now(&mut j.lock());
    look(&j);
    assert_eq!(retired(&j), 1, "running thread pins its retired cache");
    assert_eq!(
        harena_now(&j.lock()),
        (h0, b0),
        "pinned cache's HInsts are not freed early"
    );
    TRACE_HOOK.store(0, Ordering::SeqCst);
    OPEN.store(true, Ordering::SeqCst);
    let (e, r15) = a.join().expect("runner");
    assert_eq!(e, Exit::Boundary(end));
    assert_eq!(
        r15, 0x48d3,
        "helper_interp executed both rclq HInsts in the retired cache"
    );
    look(&j);
    assert_eq!(retired(&j), 0, "retired cache unmapped once thread left");
    assert_eq!(
        harena_now(&j.lock()),
        (0, 0),
        "retired cache's HInsts freed at reclaim"
    );
}

struct ParkTwiceState {
    first_lo: AtomicUsize,
    first_hi: AtomicUsize,
    fired: AtomicBool,
    timed_out: AtomicBool,
    parks_before: AtomicU32,
    parks_after: AtomicU32,
    resume_before: AtomicU64,
    resume_after: AtomicU64,
    saved_count: AtomicUsize,
    saved_slot: [AtomicUsize; 4],
    saved_key: [AtomicU64; 4],
    saved_host: [AtomicU64; 4],
}

static PARK_TWICE: ParkTwiceState = ParkTwiceState {
    first_lo: AtomicUsize::new(0),
    first_hi: AtomicUsize::new(0),
    fired: AtomicBool::new(false),
    timed_out: AtomicBool::new(false),
    parks_before: AtomicU32::new(0),
    parks_after: AtomicU32::new(0),
    resume_before: AtomicU64::new(0),
    resume_after: AtomicU64::new(0),
    saved_count: AtomicUsize::new(0),
    saved_slot: [const { AtomicUsize::new(0) }; 4],
    saved_key: [const { AtomicU64::new(0) }; 4],
    saved_host: [const { AtomicU64::new(0) }; 4],
};

static PARK_GATE: std::sync::OnceLock<(std::sync::Mutex<(u64, u64)>, std::sync::Condvar)> =
    std::sync::OnceLock::new();

fn park_gate() -> &'static (std::sync::Mutex<(u64, u64)>, std::sync::Condvar) {
    PARK_GATE.get_or_init(|| (std::sync::Mutex::new((0, 0)), std::sync::Condvar::new()))
}

fn park_gate_reset() {
    let (m, _) = park_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    *g = (0, 0);
}

fn park_gate_release(up_to: u64) {
    let (m, cv) = park_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    g.1 = g.1.max(up_to);
    cv.notify_all();
}

fn park_gate_wait(want: u64) -> bool {
    let (m, cv) = park_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while g.0 < want {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return false;
        }
        let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
        g = ng;
    }
    true
}

static TRACE_GATE: std::sync::OnceLock<(std::sync::Mutex<(u64, u64)>, std::sync::Condvar)> =
    std::sync::OnceLock::new();
static TRACE_CALLS: AtomicU32 = AtomicU32::new(0);

fn trace_gate() -> &'static (std::sync::Mutex<(u64, u64)>, std::sync::Condvar) {
    TRACE_GATE.get_or_init(|| (std::sync::Mutex::new((0, 0)), std::sync::Condvar::new()))
}

fn trace_gate_reset() {
    TRACE_CALLS.store(0, Ordering::SeqCst);
    let (m, _) = trace_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    *g = (0, 0);
}

fn trace_gate_release(up_to: u64) {
    let (m, cv) = trace_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    g.1 = g.1.max(up_to);
    cv.notify_all();
}

fn trace_gate_wait(want: u64) -> bool {
    let (m, cv) = trace_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while g.0 < want {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return false;
        }
        let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
        g = ng;
    }
    true
}

extern "C" fn pause_second_block() {
    if TRACE_CALLS.fetch_add(1, Ordering::SeqCst) != 1 {
        return;
    }
    let (m, cv) = trace_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    g.0 += 1;
    let me = g.0;
    cv.notify_all();
    while g.1 < me {
        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

extern "C" fn park_step() {
    let (m, cv) = park_gate();
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    g.0 += 1;
    let me = g.0;
    cv.notify_all();
    while g.1 < me {
        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

extern "C" fn park_twice_hook(
    point: u32,
    cpu: *mut CpuState,
    ring: usize,
    ring_lo: usize,
    ring_hi: usize,
) {
    if point == RECLAIM_AFTER_RESTING {
        if ring == 0 || PARK_TWICE.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        // SAFETY: `cpu` is the parked thread's live CpuState (inside QUIET_READERS).
        unsafe {
            let p1 = AtomicU32::from_ptr(&raw mut (*cpu).ec_parks).load(Ordering::Acquire);
            let r1 = AtomicU64::from_ptr(&raw mut (*cpu).resume).load(Ordering::Acquire);
            PARK_TWICE.parks_before.store(p1, Ordering::SeqCst);
            PARK_TWICE.resume_before.store(r1, Ordering::SeqCst);
            // Clear the eviction kick so the runner wakes through its ring into the retired
            // cache and reaches its second park without taking the Jit lock we hold.
            std::sync::atomic::AtomicU8::from_ptr((&raw mut (*cpu).pending).cast::<u8>())
                .store(0, Ordering::SeqCst);
        }
        park_gate_release(1);
        if !park_gate_wait(2) {
            PARK_TWICE.timed_out.store(true, Ordering::SeqCst);
            return;
        }
        // SAFETY: `cpu` is blocked at park #2 (inside QUIET_READERS), and `[ring_lo, ring_hi)`
        // is its live ring mapping.
        unsafe {
            let p2 = AtomicU32::from_ptr(&raw mut (*cpu).ec_parks).load(Ordering::Acquire);
            let r2 = AtomicU64::from_ptr(&raw mut (*cpu).resume).load(Ordering::Acquire);
            PARK_TWICE.parks_after.store(p2, Ordering::SeqCst);
            PARK_TWICE.resume_after.store(r2, Ordering::SeqCst);
            let lo = PARK_TWICE.first_lo.load(Ordering::Acquire);
            let hi = PARK_TWICE.first_hi.load(Ordering::Acquire);
            let mut n = 0usize;
            for p in (ring_lo..ring_hi).step_by(16) {
                let ptr = p as *const u64;
                let key = ptr.read_volatile();
                let host = ptr.add(1).read_volatile();
                if (lo..hi).contains(&(host as usize)) && n < PARK_TWICE.saved_slot.len() {
                    PARK_TWICE.saved_slot[n].store(p, Ordering::Relaxed);
                    PARK_TWICE.saved_key[n].store(key, Ordering::Relaxed);
                    PARK_TWICE.saved_host[n].store(host, Ordering::Relaxed);
                    n += 1;
                }
            }
            PARK_TWICE.saved_count.store(n, Ordering::Release);
        }
    } else if point == RECLAIM_AFTER_SCRUB {
        let n = PARK_TWICE.saved_count.load(Ordering::Acquire);
        for i in 0..n {
            let p = PARK_TWICE.saved_slot[i].load(Ordering::Relaxed);
            let k = PARK_TWICE.saved_key[i].load(Ordering::Relaxed);
            let h = PARK_TWICE.saved_host[i].load(Ordering::Relaxed);
            if p != 0 {
                // SAFETY: `p` is a 16-byte-aligned slot of the live ring (inside QUIET_READERS);
                // write back the second park's push as a delayed store landing after `ring_scrub`.
                unsafe {
                    std::arch::asm!(
                        "stp {k}, {h}, [{p}]",
                        k = in(reg) k,
                        h = in(reg) h,
                        p = in(reg) p,
                        options(nostack, preserves_flags)
                    );
                }
            }
        }
    }
}

/// Park-twice seqlock: a thread parked through cache 1's `ec_call`/`resume`
/// wakes after reclaim's first `resting()`, returns through its ring into retired cache 0 (via
/// block-ending call link slots, which single-cache `replace_cache` keeps linked), runs cache 0's
/// `rclq` `HInst`, pushes a new cache-0 continuation onto its ring, and parks again through the
/// same `ec_call`/`resume` stub — all in generated and native code without taking the Jit lock —
/// while that push lands after `ring_scrub`. Because `ec_parks` is read before the first
/// `resting()`, reclaim rejects the stale snapshot and keeps cache 0 (and its `HInst`s) mapped
/// until the thread leaves.
#[test]
fn a_thread_that_wakes_and_reparks_keeps_its_retired_cache() {
    let _s = serial();
    let _reset = ResetHooks;
    let base = super::base();
    let cap = base.max_block_insts;
    assert!(cap >= 4, "max_block_insts {cap}");
    let nops = |n: usize| std::iter::repeat_n("nop", n).collect::<Vec<_>>().join("; ");
    // Place each `call` at the `cap`-th instruction of its block (`Tr::at_end`), so `call_return`
    // emits a block link slot (`self.slot(next)`) instead of a `call_cont` NOP word. Single-cache
    // `replace_cache` patches `b.conts` but leaves intra-cache block link slots linked, so the
    // runner stays in retired cache 0 (and native code) from park #1 through park #2 without
    // exiting to the dispatcher or taking the Jit lock held by `Jit::reclaim`.
    let (g, _) = place(&format!(
        "sub $8,%rsp; {}; call *8(%rbx); add $8,%rsp; add $1,%r14d; ret; nop",
        nops(cap - 2)
    ));
    let (m, end) = place(&format!(
        "movabs ${g},%rax; {}; call *%rax; \
         add $1,%r13d; stc; rclq $1,%r15; {}; call *8(%rbx); \
         add $1,%r13d; stc; rclq $1,%r15; nop",
        nops(cap - 2),
        nops(cap - 4)
    ));
    let j = translator(
        Config {
            cache_units: 0,
            trace_blocks: true,
            ..base
        },
        &[end],
    );
    let data = callees();
    let (h, _) = place("ret; nop");
    let guest = Box::leak(Box::new([0u64, h, 0])).as_ptr() as u64;
    let run_once = |th: &mut JitThread, tbl: u64| {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = m;
        cpu.gpr[reg::RBX] = tbl;
        cpu.gpr[reg::RSP] = stack();
        // SAFETY: the code, table and stack are ours.
        let e = unsafe { run_host(th, &mut cpu) };
        assert_eq!(e, Exit::Boundary(end), "rip {:#x}", cpu.rip);
        (
            cpu.gpr[reg::R13] as u32,
            cpu.gpr[reg::R14] as u32,
            cpu.gpr[reg::R15],
        )
    };
    // Warmup: translate `m1 -> m2 -> m3` and `g1 -> g2` (and `m`'s `rclq` HInsts) in cache 0,
    // link every post-call slot (`m1 -> m2`, `g1 -> g2`, `m2 -> m3`), and fill the indirect-call
    // ICs with `g` / `h` (bit 63 clear) so later calls to `park()` probe the table lock-free.
    {
        let mut w = JitThread::new(j.clone());
        for _ in 0..3 {
            assert_eq!(run_once(&mut w, guest), (2, 1, 3));
        }
    }
    let first = units_now(&j.lock()).0[0];
    // Arm the gates (no sleeps) and reset hook state: pause the runner at `g1`'s block entry
    // (after `m1` has pushed its cache-0 continuation onto the ring, while still running in
    // cache 0 so `replace_cache_now` retires cache 0 without scrubbing the runner's ring).
    OPEN.store(false, Ordering::SeqCst);
    trace_gate_reset();
    park_gate_reset();
    PARK_TWICE.first_lo.store(first.0, Ordering::SeqCst);
    PARK_TWICE.first_hi.store(first.1, Ordering::SeqCst);
    PARK_TWICE.fired.store(false, Ordering::SeqCst);
    PARK_TWICE.timed_out.store(false, Ordering::SeqCst);
    PARK_TWICE.parks_before.store(0, Ordering::SeqCst);
    PARK_TWICE.parks_after.store(0, Ordering::SeqCst);
    PARK_TWICE.resume_before.store(0, Ordering::SeqCst);
    PARK_TWICE.resume_after.store(0, Ordering::SeqCst);
    PARK_TWICE.saved_count.store(0, Ordering::SeqCst);
    TRACE_HOOK.store(pause_second_block as *const () as usize, Ordering::SeqCst);
    PARK_HOOK.store(park_step as *const () as usize, Ordering::SeqCst);

    let cpu = std::sync::Arc::new(AtomicPtr::new(std::ptr::null_mut()));
    let a = {
        let (j, cpu) = (j.clone(), cpu.clone());
        std::thread::spawn(move || {
            let mut st = Box::new(CpuState::new());
            st.rip = m;
            st.gpr[reg::RBX] = data;
            st.gpr[reg::RSP] = stack();
            cpu.store(&mut *st, Ordering::SeqCst);
            let mut th = JitThread::new(j);
            // SAFETY: the code, table and stack are ours.
            let e = unsafe { run_host(&mut th, &mut st) };
            cpu.store(std::ptr::null_mut(), Ordering::SeqCst);
            assert_eq!(e, Exit::Boundary(end), "rip {:#x}", st.rip);
            (
                st.gpr[reg::R13] as u32,
                st.gpr[reg::R14] as u32,
                st.gpr[reg::R15],
            )
        })
    };
    assert!(trace_gate_wait(1), "runner paused at g's block entry");
    let c = cpu.load(Ordering::SeqCst);
    assert!(!c.is_null(), "runner published CpuState");
    // Retire cache 0 while the runner is running in generated code (`pending[1] == 1`), so
    // `Jit::reclaim` sees it running, leaves its ring unscrubbed, and keeps cache 0 pinned.
    // Publish `(park(), cache1.ec_call)` in the cleared table so both `g1` and `m2` enter
    // cache 1's `ec_call` / `resume` stub lock-free.
    let (second, c_a_ec) = {
        let mut guard = j.lock();
        replace_cache_now(&mut guard);
        let second = units_now(&guard).0[0];
        let c_a_ec = ec_call_now(&guard);
        table_put_now(&mut guard, park(), c_a_ec);
        assert_eq!(
            table_at(data_area(&guard), park()),
            Some(c_a_ec),
            "cache 1's ARM64EC entry is in the table"
        );
        (second, c_a_ec)
    };
    assert_eq!(
        retired(&j),
        1,
        "cache 0 retired and pinned by running thread"
    );
    TRACE_HOOK.store(0, Ordering::SeqCst);
    // Clear the retirement kick so `g1 -> park #1 -> g2 -> m2 -> park #2` stays lock-free.
    // SAFETY: the runner's state, alive and still while blocked in `pause_second_block`.
    unsafe {
        std::sync::atomic::AtomicU8::from_ptr((&raw mut (*c).pending).cast::<u8>())
            .store(0, Ordering::SeqCst);
    }
    trace_gate_release(1);

    assert!(park_gate_wait(1), "runner reached park #1");
    // SAFETY: the runner's state, alive and still while blocked in `park_step`.
    let (saved_sp, resume1) = unsafe { ((*c).saved_sp, (*c).resume) };
    assert_ne!(saved_sp, 0, "park #1 entered inline through ec_call");
    assert!(
        (second.0..second.1).contains(&(resume1 as usize)),
        "park #1 resume {resume1:#x} lies in cache 1 ({:#x}..{:#x})",
        second.0,
        second.1
    );
    // Arm the hook and trigger `Jit::reclaim` on unlock while the runner is parked at park #1.
    {
        let mut guard = j.lock();
        assert_eq!(
            table_at(data_area(&guard), park()),
            Some(c_a_ec),
            "cache 1's ARM64EC entry stayed in the table"
        );
        reclaim_soon(&mut guard);
        RECLAIM_HOOK.store(park_twice_hook as *const () as usize, Ordering::SeqCst);
    }
    RECLAIM_HOOK.store(0, Ordering::SeqCst);
    assert!(
        PARK_TWICE.fired.load(Ordering::SeqCst),
        "reclaim inspected the parked thread"
    );
    assert!(
        !PARK_TWICE.timed_out.load(Ordering::SeqCst),
        "runner woke from park #1, ran retired cache, and reached park #2"
    );
    let p1 = PARK_TWICE.parks_before.load(Ordering::SeqCst);
    let p2 = PARK_TWICE.parks_after.load(Ordering::SeqCst);
    let r1 = PARK_TWICE.resume_before.load(Ordering::SeqCst);
    let r2 = PARK_TWICE.resume_after.load(Ordering::SeqCst);
    assert_eq!(p2, p1 + 1, "runner parked a second time ({p1} -> {p2})");
    assert_eq!(r2, r1, "both parks recorded the same resume stub");
    assert!(
        PARK_TWICE.saved_count.load(Ordering::SeqCst) > 0,
        "the second park pushed a continuation into the retired cache"
    );
    let mapped = vmmate_x86::jit::cache::contains(first.0 as u64);
    let ret = retired(&j);
    let stale = rings_now(&j.lock())
        .0
        .iter()
        .flatten()
        .filter(|&&(_, h)| (first.0..first.1).contains(&(h as usize)))
        .count();
    assert!(
        mapped,
        "retired cache was unmapped while a delayed ring push still predicted into it \
         (retired {ret}, stale ring entries {stale})"
    );
    assert_eq!(ret, 1, "retired cache stayed pinned after wake-and-repark");
    assert!(
        stale > 0,
        "the delayed ring push into the still-mapped retired cache is present"
    );
    park_gate_release(2);
    assert_eq!(
        a.join().expect("runner"),
        (2, 1, 3),
        "runner returned through the retired cache and its HInst with exact results"
    );
    look(&j);
    assert_eq!(retired(&j), 0, "retired cache unmapped once runner left");
    assert!(!vmmate_x86::jit::cache::contains(first.0 as u64));
}
