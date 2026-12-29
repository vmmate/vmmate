//! DEFAULT-ON AUDIT: SetThreadContext of the MM registers from another thread in
//! the middle of an MMX loop, under every MMX switch that keeps MM values in host registers or
//! copies across instructions and back edges (MMXLAZY, MMXV, MMXWB, and MMXWARM / MMXR where
//! this tree has them). A suspend request (`CpuState::pending`) parks the thread in the
//! safe-point hook as Wine's suspend handler does; the other thread checks MM0..MM3 against a
//! model of the loop run from the previous suspension (GetThreadContext: the live state, the
//! FXSAVE image the CONTEXT carries), then writes new values for all four through the FXSAVE
//! image (SetThreadContext's x87 path, `x87::load_fxsave_image`) and resumes it: the next laps
//! must start from the new values, MM1 (only read by the loop) included, not from a copy the
//! switch kept. Its own test binary: the safe-point hook and the fault handler are process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{Config, JitThread, SAFE_POINT, SharedJit, fault};
use vmmate_x86::x87;
use vmmate_x86::{CpuState, Exit};

/// L0: incq (%r12); paddw %mm1,%mm0; psubw %mm0,%mm2; pxor %mm2,%mm3; cmpb $0,(%r13); je L0;
/// nop
const CODE: [u8; 21] = [
    0x49, 0xff, 0x04, 0x24, 0x0f, 0xfd, 0xc1, 0x0f, 0xf9, 0xd0, 0x0f, 0xef, 0xda, 0x41, 0x80, 0x7d,
    0x00, 0x00, 0x74, 0xec, 0x90,
];
const START: [u64; 4] = [
    0x0001_0002_0003_0004,
    0x7fff_8000_0001_ffff,
    0x8000_0000_0000_0000,
    0xc000_0000_0000_0001,
];
const PARKS: usize = 40;

fn words(a: u64, b: u64, f: impl Fn(u16, u16) -> u16) -> u64 {
    (0..4).fold(0, |r, k| {
        let s = 16 * k;
        r | (f((a >> s) as u16, (b >> s) as u16) as u64) << s
    })
}

/// The loop's MMX instructions `from..to` (counted from the start, three a lap) from `m`.
fn ops(mut m: [u64; 4], from: u64, to: u64) -> [u64; 4] {
    for i in from..to {
        match i % 3 {
            0 => m[0] = words(m[0], m[1], u16::wrapping_add),
            1 => m[2] = words(m[2], m[0], u16::wrapping_sub),
            _ => m[3] ^= m[2],
        }
    }
    m
}

/// MMX instructions done at a stop at `off` with the counter at `n` (INCQ is each lap's
/// first instruction). A stop lands on an instruction end: the loop head, or with tier 2 a loop
/// safe point inside the lap.
fn done_at(what: &str, k: usize, off: u64, n: u64) -> u64 {
    let in_lap = match off {
        0 | 13 | 18 => 3,
        4 => 0,
        7 => 1,
        10 => 2,
        _ => panic!("{what}: suspension {k} inside an instruction or past the loop: +{off:#x}"),
    };
    (3 * n + in_lap)
        .checked_sub(3)
        .expect("a stop inside lap 0")
}

/// MM0..MM3 as GetThreadContext reads them: the FXSAVE image the CONTEXT carries. (Not
/// `x87::mmx_get`: after an image load that keeps no exact value, a register a double holds
/// exactly, its kept value is the old one until the next MMX instruction enters MMX state.)
fn mm(c: &CpuState) -> [u64; 4] {
    let img = x87::fxsave_image(c, 16);
    std::array::from_fn(|n| {
        let o = 32 + 16 * n;
        u64::from_le_bytes(img[o..o + 8].try_into().unwrap())
    })
}

/// SetThreadContext's x87 path: MM0..MM3 written into the FXSAVE image and loaded back.
fn set_mm(c: &mut CpuState, v: [u64; 4]) {
    let mut img = x87::fxsave_image(c, 16);
    for (n, x) in v.iter().enumerate() {
        let o = 32 + 16 * n;
        img[o..o + 8].copy_from_slice(&x.to_le_bytes());
        img[o + 8..o + 10].copy_from_slice(&0xffffu16.to_le_bytes());
    }
    x87::load_fxsave_image(c, &img, 16);
}

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        std::thread::yield_now();
    }
}

/// [`SAFE_POINT`]: the suspended thread waits here until the other thread resumes it.
extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    if cpu as usize == PARK_CPU.load(SeqCst) {
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.swap(false, SeqCst) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::yield_now();
        }
        PARKED.store(false, SeqCst);
    }
    0
}

fn map_code() -> u64 {
    map_with(&CODE)
}

fn map_with(code: &[u8]) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own, kept for the process.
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
    // SAFETY: the start of our mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len()) };
    p as u64
}

/// MM values whose 80-bit image (sign and exponent all ones) is a NaN or infinity a double
/// holds exactly (the significand's low 11 bits zero), so loading the image keeps no exact
/// value; then values a double rounds.
const EXACT_IN_A_DOUBLE: [u64; 4] = [
    0xc809_080a_0803_0800,
    0x8000_0000_0000_0000,
    0xffff_ffff_ffff_f800,
    0x0000_0000_0000_0000,
];
const ROUNDED: u64 = 0x0123_4567_89ab_cdef;

fn mmx_configs() -> Vec<(&'static str, Config)> {
    vec![
        (
            "interp",
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
        ("eager", Config::default()),
        (
            "mmx_lazy",
            Config {
                mmx_lazy: true,
                ..Config::default()
            },
        ),
        ("allon", allon::config()),
    ]
}

/// Run `code` (ending at its last byte, a NOP) from `cpu` under `cfg`; the exit.
fn run_code(code: &[u8], cfg: Config, cpu: &mut CpuState) {
    let base = map_with(code);
    let j = SharedJit::new(cfg);
    j.lock().add_exit(base + code.len() as u64 - 1);
    let mut th = JitThread::new(j);
    cpu.rip = base;
    // SAFETY: the code is ours; its memory operands are the caller's buffers.
    let e = unsafe { th.run(cpu) };
    fault::forget_cpu(cpu);
    assert_eq!(e, Exit::Boundary(base + code.len() as u64 - 1));
}

/// A 16-byte aligned scratch block (data, FXSAVE area, result), leaked for the process.
fn scratch() -> u64 {
    map_with(&[])
}

/// Guest FXSAVE, another MOVQ to MM3, FXRSTOR, then MOVQ MM3 out: the stored value is the one
/// FXSAVE saw, for MM values a double holds exactly too (FXRSTOR keeps no exact value for
/// them; a read of the MM register must not see the value from before the FXRSTOR).
#[test]
fn fxrstor_of_an_mmx_value_a_double_holds_reaches_the_next_mmx_read() {
    // movq (%rsi),%mm3; fxsave (%rdi); movq 8(%rsi),%mm3; fxrstor (%rdi); movq %mm3,(%rdx);
    // nop
    let code: &[u8] = &[
        0x0f, 0x6f, 0x1e, 0x0f, 0xae, 0x07, 0x0f, 0x6f, 0x5e, 0x08, 0x0f, 0xae, 0x0f, 0x0f, 0x7f,
        0x1a, 0x90,
    ];
    fault::install_guest_faults();
    let mut bad = vec![];
    for (what, cfg) in mmx_configs() {
        for a in EXACT_IN_A_DOUBLE.into_iter().chain([ROUNDED]) {
            let s = scratch();
            // SAFETY: our scratch mapping: A and B at +0, the result at +0x10, FXSAVE at +0x100.
            unsafe {
                std::ptr::write_volatile(s as *mut u64, a);
                std::ptr::write_volatile((s + 8) as *mut u64, ROUNDED ^ 0x5a5a);
            }
            let mut cpu = CpuState::new();
            cpu.gpr[6] = s;
            cpu.gpr[7] = s + 0x100;
            cpu.gpr[2] = s + 0x10;
            run_code(code, cfg, &mut cpu);
            // SAFETY: as above, the run is over.
            let got = unsafe { std::ptr::read_volatile((s + 0x10) as *const u64) };
            if got != a {
                bad.push(format!(
                    "{what}: MM3 {a:#018x} after FXRSTOR read as {got:#018x}"
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The host side of the same: SetThreadContext (the FXSAVE image loaded into a stopped
/// thread's state, as NtSetContextThread and NtContinue load it) of MM3, then the thread's next
/// MOVQ of MM3 stores the new value.
#[test]
fn a_context_load_of_an_mmx_value_a_double_holds_reaches_the_next_mmx_read() {
    // movq %mm3,(%rdx); nop
    let code: &[u8] = &[0x0f, 0x7f, 0x1a, 0x90];
    fault::install_guest_faults();
    let mut bad = vec![];
    for (what, cfg) in mmx_configs() {
        for a in EXACT_IN_A_DOUBLE.into_iter().chain([ROUNDED]) {
            let s = scratch();
            let mut cpu = CpuState::new();
            for (n, v) in START.iter().enumerate() {
                x87::mmx_set(&mut cpu, n as u8, *v);
            }
            x87::mmx_set(&mut cpu, 3, ROUNDED ^ 0x5a5a);
            set_mm(&mut cpu, [START[0], START[1], START[2], a]);
            let img = x87::fxsave_image(&cpu, 16);
            let fx = u64::from_le_bytes(img[80..88].try_into().unwrap());
            let kept = x87::mmx_get(&cpu, 3);
            cpu.gpr[2] = s + 0x10;
            run_code(code, cfg, &mut cpu);
            // SAFETY: our scratch mapping, the run is over.
            let got = unsafe { std::ptr::read_volatile((s + 0x10) as *const u64) };
            if got != a {
                bad.push(format!(
                    "{what}: MM3 {a:#018x} loaded (FXSAVE image {fx:#018x}, mmx_get {kept:#018x}) \
                     read as {got:#018x}"
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

fn set_context_loop(what: &str, cfg: Config) {
    PARKED.store(false, SeqCst);
    RESUME.store(false, SeqCst);
    PARK_CPU.store(0, SeqCst);
    let base = map_code();
    let end_at = base + CODE.len() as u64;
    let stop = Box::into_raw(Box::new(0u8)) as u64;
    let count = Box::into_raw(Box::new(0u64)) as u64;
    let j = SharedJit::new(cfg);
    j.lock().add_exit(end_at);
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            for (n, v) in START.iter().enumerate() {
                x87::mmx_set(&mut cpu, n as u8, *v);
            }
            cpu.rip = base;
            cpu.gpr[12] = count;
            cpu.gpr[13] = stop;
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // SAFETY: the code, the stop byte and the counter are the test's, alive until the
            // join.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            (e, cpu)
        })
    };
    wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
    // SAFETY: the loop's counter, written by the guest.
    let read_count = || unsafe { std::ptr::read_volatile(count as *const u64) };
    wait_for("two laps", || read_count() >= 2);
    let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
    let (mut prev, mut prev_n) = (START, 0u64);
    let mut inside = 0;
    for k in 0..PARKS {
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &mut *cpu };
        let off = parked.rip.wrapping_sub(base);
        inside += (off != 0) as usize;
        let n = done_at(what, k, off, read_count());
        let want = ops(prev, prev_n, n);
        assert_eq!(
            mm(parked),
            want,
            "{what}: suspension {k} at +{off:#x} after {} MMX instructions since the previous \
             SetThreadContext: MM0..MM3 (got left, want right)",
            n - prev_n
        );
        let next: [u64; 4] = std::array::from_fn(|i| {
            want[i] ^ (0x0101_0101_0101_0101u64 << (i as u32 + k as u32 % 7)) ^ k as u64
        });
        set_mm(parked, next);
        assert_eq!(mm(parked), next, "{what}: SetThreadContext did not take");
        (prev, prev_n) = (next, n);
        let at = read_count();
        RESUME.store(true, SeqCst);
        wait_for("the thread to resume", || !PARKED.load(SeqCst));
        wait_for("two laps from the new values", || read_count() >= at + 2);
    }
    // SAFETY: the stop byte the guest loop reads.
    unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
    let (e, end) = t.join().expect("the thread");
    assert_eq!(e, Exit::Boundary(end_at), "{what}");
    let n = read_count();
    assert_eq!(
        mm(&end),
        ops(prev, prev_n, 3 * n),
        "{what}: the end after {} MMX instructions since the last SetThreadContext: MM0..MM3",
        3 * n - prev_n
    );
    eprintln!("{what}: {PARKS} SetThreadContexts ({inside} inside a lap), {n} laps");
    drop(j);
    // SAFETY: boxed above, the thread is gone.
    unsafe {
        drop(Box::from_raw(stop as *mut u8));
        drop(Box::from_raw(count as *mut u64));
    }
}

#[test]
fn set_thread_context_of_mm_registers_mid_loop() {
    fault::install_guest_faults();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let mut t2 = allon::config();
    t2.tier2 = 2;
    t2.tier2_i386 = true;
    let mut cases = vec![("eager", Config::default())];
    for l in [
        "mmx_lazy",
        "mmx_lazy,mmxv",
        "mmx_lazy,mmxv,mmxwb",
        "mmxv,mmxwb",
        "mmx_lazy,mmxv,mmxwb,mmxwarm",
        "mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr",
        "mmxv,mmxwb,mmxwarm,mmxr",
    ] {
        match Config::default().with_levers(l) {
            Some(c) => cases.push((l, c)),
            None => eprintln!("doa_mmx_ctx: {l}: a lever this tree lacks, skipped"),
        }
    }
    cases.push(("allon", allon::config()));
    cases.push(("allon-t2", t2));
    for (what, cfg) in cases {
        set_context_loop(what, cfg);
    }
    SAFE_POINT.store(0, SeqCst);
}
