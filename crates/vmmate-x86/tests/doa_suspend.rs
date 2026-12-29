//! DEFAULT-ON AUDIT: GetThreadContext and SetThreadContext from another thread in
//! the middle of a loop whose flags cross every edge in the NZCV carrier. The loop's head reads
//! the flags its tail produced (PUSHF, then ADC's carry), so they are live across the back edge
//! and, with the carrier, held only in host NZCV, FRES and FS1 there. Another thread suspends it
//! again and again (a suspend request in `CpuState::pending`, parked in the safe-point hook as
//! Wine's suspend handler parks), checks the parked state against a model of the loop run from
//! the previous suspension, then changes the flags and RAX in the parked state (SetThreadContext)
//! and resumes it: the next lap must read the new flags, not the carrier's old ones. The model
//! is the loop's eight instructions in Rust, so a stop at any of them is checked.
//!
//! Lever sets: the carrier alone, with FLAGS2/STATEMAP and the edge levers, the shipping set
//! (tests/difforacle/allon.txt) and the shipping set over tier 2 (the loop compiles as a region
//! and the stops land on its loop safe points). Its own test binary: the safe-point hook and the
//! fault handler are process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::Mutex;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{Config, JitThread, SAFE_POINT, SharedJit, fault};
use vmmate_x86::{CpuState, Exit};

/// L0: pushfq; pop %r9; adc %rdi,%rax; add %rsi,%rdx; lea 1(%r8),%r8; mov %r8,(%r12);
/// mov (%r13),%ecx; jrcxz L0; nop
const CODE: [u8; 24] = [
    0x9c, 0x41, 0x59, 0x48, 0x11, 0xf8, 0x48, 0x01, 0xf2, 0x4d, 0x8d, 0x40, 0x01, 0x4d, 0x89, 0x04,
    0x24, 0x41, 0x8b, 0x4d, 0x00, 0xe3, 0xe9, 0x90,
];
/// The offsets of its instructions (the last: the exit).
const OFFS: [u64; 9] = [0, 1, 3, 6, 9, 13, 17, 21, 23];
const RSI: u64 = 0x3333_3333_3333_3333;
const RDI: u64 = 0x9e37_79b9_7f4a_7c15;
/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;
const PARKS: usize = 40;

/// The loop's state as the model follows it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct M {
    off: u64,
    rax: u64,
    rdx: u64,
    r8: u64,
    r9: u64,
    rcx: u64,
    /// The arithmetic flags.
    fl: u64,
    /// The value PUSHF left on the stack (a stop between PUSHF and POP).
    stk: u64,
}

fn add_flags(a: u64, b: u64, c: u64) -> (u64, u64) {
    let wide = a as u128 + b as u128 + c as u128;
    let r = wide as u64;
    let mut f = 0;
    if wide >> 64 != 0 {
        f |= 1;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        f |= 4;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        f |= 0x10;
    }
    if r == 0 {
        f |= 0x40;
    }
    if r >> 63 != 0 {
        f |= 0x80;
    }
    if ((a ^ r) & (b ^ r)) >> 63 != 0 {
        f |= 0x800;
    }
    (r, f)
}

/// One instruction; `stop_at`: the lap whose load reads the stop byte as 1.
fn step(m: &mut M, stop_at: u64) {
    match m.off {
        0 => {
            m.stk = m.fl;
            m.off = 1;
        }
        1 => {
            m.r9 = m.stk;
            m.off = 3;
        }
        3 => {
            (m.rax, m.fl) = add_flags(m.rax, RDI, m.fl & 1);
            m.off = 6;
        }
        6 => {
            (m.rdx, m.fl) = add_flags(m.rdx, RSI, 0);
            m.off = 9;
        }
        9 => {
            m.r8 += 1;
            m.off = 13;
        }
        13 => m.off = 17,
        17 => {
            m.rcx = (m.r8 == stop_at) as u64;
            m.off = 21;
        }
        21 => m.off = if m.rcx == 0 { 0 } else { 23 },
        o => panic!("model stepped past the exit (+{o:#x})"),
    }
}

/// Run the model from `from` to `to`'s lap and instruction; the model's state there.
fn run_to(from: M, to: &M, stop_at: u64) -> M {
    let mut m = from;
    let mut n = 0u64;
    while !(m.r8 == to.r8 && m.off == to.off) {
        assert!(
            m.r8 <= to.r8 && n < 1 << 34,
            "the model never reaches lap {} at +{:#x} from {from:x?}",
            to.r8,
            to.off
        );
        step(&mut m, stop_at);
        n += 1;
    }
    m
}

fn of(cpu: &CpuState, base: u64) -> M {
    let off = cpu.rip.wrapping_sub(base);
    assert!(
        OFFS.contains(&off),
        "stopped inside an instruction: +{off:#x}"
    );
    M {
        off,
        rax: cpu.gpr[0],
        rdx: cpu.gpr[2],
        r8: cpu.gpr[8],
        r9: cpu.gpr[9] & ARITH,
        rcx: cpu.gpr[1],
        fl: cpu.rflags() & ARITH,
        // SAFETY: RSP points into the test's stack buffer (a stop between PUSHF and POP: the
        // pushed word is at RSP).
        stk: unsafe { std::ptr::read_volatile(cpu.gpr[4] as *const u64) } & ARITH,
    }
}

static SERIAL: Mutex<()> = Mutex::new(());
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
    let base = map(0x10000);
    // SAFETY: the start of our mapping.
    unsafe { std::ptr::copy_nonoverlapping(CODE.as_ptr(), base as *mut u8, CODE.len()) };
    base
}

fn map(len: usize) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own, kept for the process.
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

fn suspend_loop(what: &str, cfg: Config) {
    PARKED.store(false, SeqCst);
    RESUME.store(false, SeqCst);
    PARK_CPU.store(0, SeqCst);
    let base = map_code();
    let stop = Box::into_raw(Box::new(0u32)) as u64;
    let laps = Box::into_raw(Box::new(0u64)) as u64;
    let stack = Box::into_raw(Box::new([0u64; 64])) as u64;
    let j = SharedJit::new(cfg);
    j.lock().add_exit(base + 23);
    let mut start = CpuState::new();
    start.rip = base;
    start.gpr[0] = 0x0123_4567_89ab_cdef;
    start.gpr[2] = 0x8000_0000_0000_0000u64.wrapping_sub(RSI.wrapping_mul(7));
    start.gpr[4] = stack + 32 * 8;
    start.gpr[6] = RSI;
    start.gpr[7] = RDI;
    start.gpr[12] = laps;
    start.gpr[13] = stop;
    start.set_rflags(0x203);
    let (gpr, rip, rflags) = (start.gpr, start.rip, start.rflags());
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.gpr = gpr;
            cpu.rip = rip;
            cpu.set_rflags(rflags);
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // SAFETY: the code, the stop word, the counter and the stack are the test's, alive
            // until the join.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            (e, cpu)
        })
    };
    wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
    // SAFETY: the loop's counter, written by the guest.
    let count = || unsafe { std::ptr::read_volatile(laps as *const u64) };
    wait_for("two laps", || count() >= 2);
    let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
    let mut prev: Option<M> = None;
    let mut heads = 0;
    for k in 0..PARKS {
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &mut *cpu };
        let now = of(parked, base);
        heads += (now.off == 0) as usize;
        if let Some(p) = prev {
            let want = run_to(p, &now, u64::MAX);
            assert_eq!(
                (want.rax, want.rdx, want.r9, want.fl),
                (now.rax, now.rdx, now.r9, now.fl),
                "{what}: suspension {k} at lap {} +{:#x}: (rax, rdx, r9 flags, flags) want left \
                 (the model from the state the previous SetThreadContext left), got right",
                now.r8,
                now.off
            );
        } else if now.off == 0 && now.r8 > 0 {
            let (_, f) = add_flags(now.rdx.wrapping_sub(RSI), RSI, 0);
            assert_eq!(
                now.fl, f,
                "{what}: the flags at the loop head are not ADD's"
            );
        }
        // SetThreadContext: other arithmetic flags and another RAX
        let flip = [0x1, 0x8d5, 0x40, 0x800, 0x14, 0x81][k % 6];
        let mut next = now;
        next.fl ^= flip;
        next.rax ^= 0x5555u64 << k;
        parked.set_rflags((parked.rflags() & !ARITH) | next.fl);
        parked.gpr[0] = next.rax;
        prev = Some(next);
        let at = count();
        RESUME.store(true, SeqCst);
        wait_for("the thread to resume", || !PARKED.load(SeqCst));
        wait_for("two laps from the new state", || count() >= at + 2);
    }
    // SAFETY: the stop word the guest loop reads.
    unsafe { std::ptr::write_volatile(stop as *mut u32, 1) };
    let (e, end) = t.join().expect("the thread");
    assert_eq!(e, Exit::Boundary(base + 23), "{what}");
    let mut fin = of(&end, base);
    fin.off = 23;
    let want = run_to(prev.expect("parked"), &fin, end.gpr[8]);
    assert_eq!(
        (want.rax, want.rdx, want.r9, want.fl),
        (fin.rax, fin.rdx, fin.r9, fin.fl),
        "{what}: the end (rax, rdx, r9 flags, flags): want left, got right"
    );
    eprintln!(
        "{what}: {PARKS} suspensions, {heads} at the loop head, {} laps",
        end.gpr[8]
    );
    // SAFETY: boxed above, the thread is gone.
    unsafe {
        drop(Box::from_raw(stop as *mut u32));
        drop(Box::from_raw(laps as *mut u64));
        drop(Box::from_raw(stack as *mut [u64; 64]));
    }
}

/// L0: mov %r10,%rdi; mov $REP_LEN,%ecx; mov %r8d,%eax; rep stosb; inc %r8; mov %r8,(%r12);
/// mov (%r13),%ecx; jrcxz L0; nop. Lap n fills the buffer with byte n.
const REP_CODE: [u8; 27] = [
    0x4c, 0x89, 0xd7, 0xb9, 0x00, 0x00, 0x10, 0x00, 0x44, 0x89, 0xc0, 0xf3, 0xaa, 0x49, 0xff, 0xc0,
    0x4d, 0x89, 0x04, 0x24, 0x41, 0x8b, 0x4d, 0x00, 0xe3, 0xe6, 0x90,
];
const REP_OFFS: [u64; 9] = [0, 3, 8, 11, 13, 16, 20, 24, 26];
const REP_AT: u64 = 11;
const REP_LEN: u64 = 0x10_0000;
/// Suspensions after the first PARKS that look for one inside the string.
const REP_SEEK: usize = 400;

/// The parked state of the REP STOSB loop against x86's: the registers of the instruction it
/// stopped at and the buffer (bytes before RDI of this lap's value, the rest the previous lap's).
/// Whether it stopped inside the string (RIP at the REP, some but not every byte stored).
fn rep_check(what: &str, k: usize, cpu: &CpuState, base: u64, buf: u64) -> bool {
    let off = cpu.rip.wrapping_sub(base);
    assert!(
        REP_OFFS.contains(&off),
        "{what}: suspension {k} inside an instruction: +{off:#x}"
    );
    let lap = cpu.gpr[8];
    // SAFETY: the test's buffer; the thread is parked and stores nothing until resumed.
    let b = unsafe { std::slice::from_raw_parts(buf as *const u8, REP_LEN as usize) };
    let old = (if off == 13 { lap } else { lap.wrapping_sub(1) }) as u8;
    let done = if off == REP_AT {
        let left = cpu.gpr[1];
        assert!(
            left <= REP_LEN,
            "{what}: suspension {k}: RCX {left:#x} at the REP"
        );
        let done = REP_LEN - left;
        assert_eq!(
            cpu.gpr[7],
            buf + done,
            "{what}: suspension {k} at the REP of lap {lap}: RDI against RCX {left:#x}"
        );
        assert_eq!(cpu.gpr[0] as u8, lap as u8, "{what}: suspension {k}: AL");
        done
    } else {
        if off == 3 || off == 8 {
            assert_eq!(cpu.gpr[7], buf, "{what}: suspension {k} at +{off:#x}: RDI");
        }
        0
    };
    let bad = b[..done as usize]
        .iter()
        .position(|&x| x != lap as u8)
        .map(|i| (i, lap as u8))
        .or_else(|| {
            b[done as usize..]
                .iter()
                .position(|&x| x != old)
                .map(|i| (i + done as usize, old))
        });
    assert_eq!(
        bad.map(|(i, want)| (i, want, b[i])),
        None,
        "{what}: suspension {k} at lap {lap} +{off:#x} ({done:#x} bytes stored): (offset, want,          got) in the buffer"
    );
    off == REP_AT && done > 0 && done < REP_LEN
}

/// Suspensions of a loop around a 1 MiB REP STOSB: every parked state is x86's for the
/// instruction it stopped at. Then one stop inside the string (when the build stops there) gets
/// a SetThreadContext of RCX (half the rest) and AL, and the string must end with them: RCX's
/// new count of AL's new byte after the bytes already stored, the rest untouched.
fn suspend_rep(what: &str, cfg: Config) {
    PARKED.store(false, SeqCst);
    RESUME.store(false, SeqCst);
    PARK_CPU.store(0, SeqCst);
    let base = map(0x10000);
    // SAFETY: the start of our mapping.
    unsafe { std::ptr::copy_nonoverlapping(REP_CODE.as_ptr(), base as *mut u8, REP_CODE.len()) };
    let buf = map(REP_LEN as usize);
    let stop = Box::into_raw(Box::new(0u32)) as u64;
    let laps = Box::into_raw(Box::new(0u64)) as u64;
    let stack = Box::into_raw(Box::new([0u64; 64])) as u64;
    let j = SharedJit::new(cfg);
    j.lock().add_exit(base + 26);
    let mut gpr = [0u64; 16];
    gpr[4] = stack + 32 * 8;
    gpr[10] = buf;
    gpr[12] = laps;
    gpr[13] = stop;
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.gpr = gpr;
            cpu.rip = base;
            cpu.set_rflags(0x202);
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // SAFETY: the code, the buffer, the stop word, the counter and the stack are the
            // test's, alive until the join.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            (e, cpu)
        })
    };
    wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
    // SAFETY: the loop's counter, written by the guest.
    let count = || unsafe { std::ptr::read_volatile(laps as *const u64) };
    wait_for("two laps", || count() >= 2);
    let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
    let mut inside = 0;
    let mut edited = None;
    for k in 0..PARKS + REP_SEEK {
        // SAFETY: as in suspend_loop.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &mut *cpu };
        let mid = rep_check(what, k, parked, base, buf);
        inside += mid as usize;
        if mid && k >= PARKS {
            let lap = parked.gpr[8];
            let done = REP_LEN - parked.gpr[1];
            let half = parked.gpr[1] / 2;
            let al = lap as u8 ^ 0x5a;
            parked.gpr[1] = half;
            parked.gpr[0] = (parked.gpr[0] & !0xff) | al as u64;
            edited = Some((lap, done, half, al));
            // SAFETY: the stop word the guest loop reads; this lap is the last.
            unsafe { std::ptr::write_volatile(stop as *mut u32, 1) };
            RESUME.store(true, SeqCst);
            break;
        }
        let last = k == PARKS + REP_SEEK - 1;
        if last {
            // SAFETY: as above.
            unsafe { std::ptr::write_volatile(stop as *mut u32, 1) };
        }
        let at = count();
        RESUME.store(true, SeqCst);
        wait_for("the thread to resume", || !PARKED.load(SeqCst));
        if !last && k < PARKS {
            wait_for("a lap from the resume", || count() > at);
        }
    }
    let (e, end) = t.join().expect("the thread");
    assert_eq!(e, Exit::Boundary(base + 26), "{what}");
    match edited {
        Some((lap, done, half, al)) => {
            // SAFETY: the test's buffer, the thread is gone.
            let b = unsafe { std::slice::from_raw_parts(buf as *const u8, REP_LEN as usize) };
            let (d, h) = (done as usize, (done + half) as usize);
            let want = |i: usize| {
                if i < d {
                    lap as u8
                } else if i < h {
                    al
                } else {
                    lap.wrapping_sub(1) as u8
                }
            };
            let bad = (0..REP_LEN as usize).find(|&i| b[i] != want(i));
            assert_eq!(
                bad.map(|i| (i, want(i), b[i])),
                None,
                "{what}: after SetThreadContext RCX {half:#x} AL {al:#x} at {done:#x} bytes:                  (offset, want, got)"
            );
            assert_eq!(
                (end.gpr[7], end.gpr[8]),
                (buf + done + half, lap + 1),
                "{what}: the end (RDI, laps)"
            );
            eprintln!(
                "{what}: {inside} stops inside the string, SetThreadContext at {done:#x} of                  {REP_LEN:#x} bytes"
            );
        }
        None => eprintln!(
            "{what}: {} suspensions, none inside the string: SetThreadContext mid-string not reached",
            PARKS + REP_SEEK
        ),
    }
    // SAFETY: boxed or mapped above, the thread is gone.
    unsafe {
        libc::munmap(buf as *mut libc::c_void, REP_LEN as usize);
        drop(Box::from_raw(stop as *mut u32));
        drop(Box::from_raw(laps as *mut u64));
        drop(Box::from_raw(stack as *mut [u64; 64]));
    }
}

#[test]
fn suspensions_around_a_long_rep_keep_x86_state() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let mut t2 = allon::config();
    t2.tier2 = 2;
    t2.tier2_i386 = true;
    for (what, cfg) in [
        ("rep default", Config::default()),
        ("rep repbulk", levers("repbulk")),
        ("rep allon", allon::config()),
        ("rep allon-t2", t2),
    ] {
        suspend_rep(what, cfg);
    }
}

fn levers(l: &str) -> Config {
    Config::default()
        .with_levers(l)
        .unwrap_or_else(|| panic!("unknown lever in {l}"))
}

#[test]
fn set_thread_context_mid_loop_reaches_the_carried_flags() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !vmmate_x86::jit::has_flagm() {
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        eprintln!("doa_suspend: no FEAT_FlagM, the carrier reads as off: skipped");
        return;
    }
    fault::install_guest_faults();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let mut t2 = allon::config();
    t2.tier2 = 2;
    t2.tier2_i386 = true;
    for (what, cfg) in [
        ("default", Config::default()),
        ("nzcv_carrier", levers("nzcv_carrier")),
        (
            "edges+flags2+carrier",
            levers(
                "every,ic,fault_flags,dispatch2,region,statemap,flags2,flagx,flaginl,nzcv_carrier",
            ),
        ),
        ("allon", allon::config()),
        ("allon-t2", t2),
    ] {
        suspend_loop(what, cfg);
    }
}
