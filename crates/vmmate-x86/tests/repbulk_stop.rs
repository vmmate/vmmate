//! REPBULK poll: a request pending (`CpuState::pending` byte 0: a suspend, a kick, a
//! split-lock stop) stops a REP MOVS / STOS of the bulk path between two elements, as an x86
//! interrupt does: RIP at the instruction, RCX/RSI/RDI, the flags and memory x86's after the
//! elements done (the interpreter's for that many); resumed, it ends as the interpreter does.
//! Every bulk form: MOVS and STOS of 1, 2, 4 and 8 bytes, DF = 0 and 1, far apart (4 KiB
//! segments, a stop after the first) and MOVS nearer than 64 bytes (the element loop, a stop
//! each 1024 elements); and a stop at a segment boundary whose next segment faults. The guest
//! raises the request itself (a store to its own pending byte just before the REP), so the stop
//! comes at the first check inside the string.
//!
//! Its own test binary: the safe-point hook and the fault handler are process-wide. Run it by
//! hand only through scripts/nocrash.sh (it faults on purpose; no crash may reach the crash
//! reporter).

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::Mutex;
use std::sync::atomic::Ordering::SeqCst;
use vmmate_x86::jit::{Config, JitThread, SAFE_POINT, SharedJit, Tso, fault, smc, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit, Fault};

static SERIAL: Mutex<()> = Mutex::new(());

/// The registers a stop is checked by.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Regs {
    rip: u64,
    rcx: u64,
    rsi: u64,
    rdi: u64,
    rflags: u64,
}

impl Regs {
    fn of(c: &CpuState) -> Regs {
        Regs {
            rip: c.rip,
            rcx: c.gpr[reg::RCX],
            rsi: c.gpr[reg::RSI],
            rdi: c.gpr[reg::RDI],
            rflags: c.rflags(),
        }
    }
}

/// The region the hook copies at each stop (start, bytes) and what it saw.
static REGION: Mutex<(u64, u64)> = Mutex::new((0, 0));
type Stop = (Regs, Vec<u8>);
static STOPS: Mutex<Vec<Stop>> = Mutex::new(Vec::new());

/// [`SAFE_POINT`]: the request served (cleared), the state and the region recorded.
extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    let (at, n) = *REGION.lock().unwrap_or_else(|e| e.into_inner());
    let mem = if n == 0 { Vec::new() } else { bytes(at, n) };
    STOPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((Regs::of(c), mem));
    0
}

fn ps() -> u64 {
    smc::page_size()
}

/// `len` bytes (whole host pages), readable and writable.
fn map(len: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(at: u64, len: u64) {
    // SAFETY: a mapping of our own, no longer used.
    unsafe { libc::munmap(at as *mut _, len as usize) };
}

fn protect(at: u64, prot: libc::c_int) {
    // SAFETY: one host page inside our own mapping.
    let r = unsafe { libc::mprotect(at as *mut _, ps() as usize, prot) };
    assert_eq!(r, 0);
}

fn put(at: u64, b: &[u8]) {
    // SAFETY: inside the callers' mappings.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), at as *mut u8, b.len()) };
}

fn bytes(at: u64, n: u64) -> Vec<u8> {
    // SAFETY: inside the callers' readable mappings.
    unsafe { std::slice::from_raw_parts(at as *const u8, n as usize) }.to_vec()
}

/// REP MOVS / STOS of each element size: (code, size, movs).
const OPS: [(&[u8], u64, bool); 8] = [
    (&[0xf3, 0xa4], 1, true),
    (&[0x66, 0xf3, 0xa5], 2, true),
    (&[0xf3, 0xa5], 4, true),
    (&[0xf3, 0x48, 0xa5], 8, true),
    (&[0xf3, 0xaa], 1, false),
    (&[0x66, 0xf3, 0xab], 2, false),
    (&[0xf3, 0xab], 4, false),
    (&[0xf3, 0x48, 0xab], 8, false),
];

/// movb $1,(%r11): the guest raises its own request (R11 = its pending byte, or a dummy).
const RAISE: [u8; 4] = [0x41, 0xc6, 0x03, 0x01];
/// Arithmetic flags set before the REP (CF ZF SF OF), which it must keep.
const FLAGS: u64 = 0x202 | 0x8c1;

/// One run of RAISE; rep op; nop over `region` (pattern-filled first) from `s0`/`d0` with
/// RCX = count: the exit, the end registers, the region, the stops the hook saw.
#[allow(clippy::too_many_arguments, reason = "one case's parameters")]
fn run(
    code: u64,
    op: &[u8],
    back: bool,
    region: (u64, u64),
    s0: u64,
    d0: u64,
    count: u64,
    cfg: Config,
    raise: bool,
    bad: Option<u64>,
) -> (Exit, Regs, CpuState, Vec<u8>, Vec<Stop>) {
    let pat: Vec<u8> = (0..region.1).map(|i| (i * 7 + 3 + i / 251) as u8).collect();
    put(region.0, &pat);
    if let Some(b) = bad {
        protect(b, libc::PROT_NONE);
    }
    let first = code + 0x100;
    put(first, &RAISE);
    put(first + RAISE.len() as u64, op);
    let end = first + (RAISE.len() + op.len()) as u64;
    put(end, &[0x90]);
    // (a protected page in the region: the hook copies nothing)
    *REGION.lock().unwrap_or_else(|e| e.into_inner()) = if bad.is_some() { (0, 0) } else { region };
    STOPS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let j = SharedJit::new(cfg);
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    let mut dummy = Box::new(0u64);
    cpu.rip = first;
    cpu.gpr[reg::RSI] = s0;
    cpu.gpr[reg::RDI] = d0;
    cpu.gpr[reg::RCX] = count;
    cpu.gpr[reg::RAX] = 0x0102_0304_0506_0708;
    cpu.gpr[11] = if raise {
        &raw mut cpu.pending as u64
    } else {
        &raw mut *dummy as u64
    };
    cpu.set_rflags(FLAGS | if back { 0x400 } else { 0 });
    // SAFETY: the code and the region are our mappings (a protected page faults as intended).
    let e = unsafe { th.run(&mut cpu) };
    let stops = std::mem::take(&mut *STOPS.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(b) = bad {
        protect(b, libc::PROT_READ | libc::PROT_WRITE);
    }
    let out = (
        e,
        Regs::of(&cpu),
        (*cpu).clone(),
        bytes(region.0, region.1),
        stops,
    );
    fault::forget_cpu(&mut *cpu);
    drop((th, j, dummy));
    out
}

fn interp() -> Config {
    Config {
        interp_only: true,
        ..Config::default()
    }
}

/// The configurations: REPBULK alone, under emulated TSO (the stop's fence), and the shipping
/// set (allon.txt: repbulk with every default-on lever).
fn configs() -> Vec<(&'static str, Config)> {
    let bulk = Config {
        rep_bulk: true,
        ..Config::default()
    };
    let mut all = allon::config();
    all.rep_bulk = true;
    vec![
        ("repbulk", bulk),
        (
            "repbulk+tso",
            Config {
                tso: Tso::Rcpc,
                ..bulk
            },
        ),
        ("allon", all),
    ]
}

/// One case under `cfg` against the interpreter: one stop, at the REP, between two elements,
/// with x86's registers, flags and memory for the elements done (`want_rcx`: the RCX it must
/// stop at), and the interpreter's end. Returns a failure description, if any.
#[allow(clippy::too_many_arguments, reason = "one case's parameters")]
fn case(
    code: u64,
    what: &str,
    op: &[u8],
    size: u64,
    movs: bool,
    back: bool,
    region: (u64, u64),
    s0: u64,
    d0: u64,
    count: u64,
    want_rcx: Option<u64>,
    cfg: Config,
) -> Option<String> {
    let (re, rend, _, rmem, _) = run(code, op, back, region, s0, d0, count, interp(), false, None);
    let (e, end, _, mem, stops) = run(code, op, back, region, s0, d0, count, cfg, true, None);
    let mut fail = Vec::new();
    if e != re || end != rend {
        fail.push(format!("end {e:?} {end:x?}, interpreter {re:?} {rend:x?}"));
    }
    if mem != rmem {
        let i = mem.iter().zip(&rmem).position(|(a, b)| a != b);
        fail.push(format!("end memory differs at {i:?}"));
    }
    let rep = rend.rip - op.len() as u64;
    match stops.as_slice() {
        [(r, smem)] => {
            let step = |x: u64, n: u64| if back { x - n * size } else { x + n * size };
            let done = count.wrapping_sub(r.rcx);
            if r.rip != rep || r.rcx == 0 || r.rcx >= count {
                fail.push(format!("stop at {:#x} (REP {rep:#x}) rcx {}", r.rip, r.rcx));
            } else if want_rcx.is_some_and(|w| w != r.rcx) {
                fail.push(format!("stop at rcx {} want {want_rcx:?}", r.rcx));
            } else {
                if r.rdi != step(d0, done) || (movs && r.rsi != step(s0, done)) {
                    fail.push(format!(
                        "stop rsi/rdi {:#x}/{:#x} after {done}",
                        r.rsi, r.rdi
                    ));
                }
                if r.rflags != end.rflags {
                    fail.push(format!("stop flags {:#x} want {:#x}", r.rflags, end.rflags));
                }
                let (_, rpart, _, rpmem, _) =
                    run(code, op, back, region, s0, d0, done, interp(), false, None);
                if (rpart.rsi, rpart.rdi) != (r.rsi, r.rdi) || &rpmem != smem {
                    fail.push(format!(
                        "stop state against the interpreter after {done}: rsi/rdi {:#x}/{:#x}, memory equal {}",
                        rpart.rsi,
                        rpart.rdi,
                        &rpmem == smem
                    ));
                }
            }
        }
        s => fail.push(format!("{} stops", s.len())),
    }
    (!fail.is_empty()).then(|| format!("{what}: {}", fail.join("; ")))
}

fn report(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    g
}

#[test]
fn a_request_stops_every_bulk_form_between_two_segments() {
    let _g = setup();
    const R: u64 = 0x10000;
    let m = map(R);
    let code = map(ps());
    let mut failures = Vec::new();
    for (name, cfg) in configs() {
        for &(op, size, movs) in &OPS {
            for back in [false, true] {
                // (source offset, destination offset): aligned, both off, one off
                for (so, d_o) in [(0u64, 0u64), (0x13, 0x29), (0, 0x6)] {
                    let (s0, d0) = if back {
                        (m + 0x7000 + so - size, m + 0xf000 + d_o - size)
                    } else {
                        (m + 0x1000 + so, m + 0x8000 + d_o)
                    };
                    let count = (0x2a00 + 3) / size;
                    let what = format!("{name} {op:x?} back {back} offsets {so:#x}/{d_o:#x}");
                    failures.extend(case(
                        code,
                        &what,
                        op,
                        size,
                        movs,
                        back,
                        (m, R),
                        s0,
                        d0,
                        count,
                        None,
                        cfg,
                    ));
                }
            }
        }
    }
    unmap(code, ps());
    unmap(m, R);
    report(failures);
}

#[test]
fn a_request_stops_the_near_element_loop_each_1024_elements() {
    let _g = setup();
    const R: u64 = 0x10000;
    let m = map(R);
    let code = map(ps());
    let mut failures = Vec::new();
    for (name, cfg) in configs() {
        for &(op, size, movs) in &OPS {
            if !movs {
                continue;
            }
            for back in [false, true] {
                for (dist, count) in [
                    (1i64, 3000u64),
                    (8, 3001),
                    (63, 2999),
                    (-1, 3001),
                    (-8, 3000),
                    (-63, 2051),
                ] {
                    let s0 = if back { m + 0xe005 } else { m + 0x2005 };
                    let d0 = s0.wrapping_add_signed(dist);
                    // two elements per iteration, the check where RCX's bits 1..9 are clear
                    let want = (1..)
                        .map(|k| count - 2 * k)
                        .find(|r| r & 0x3fe == 0)
                        .expect("a check");
                    let what = format!("{name} {op:x?} back {back} RDI-RSI {dist}");
                    failures.extend(case(
                        code,
                        &what,
                        op,
                        size,
                        movs,
                        back,
                        (m, R),
                        s0,
                        d0,
                        count,
                        Some(want),
                        cfg,
                    ));
                }
            }
        }
    }
    unmap(code, ps());
    unmap(m, R);
    report(failures);
}

/// The first segment ends where an inaccessible page starts (forward: above it; backward:
/// below), on the destination or (MOVS) the source side: the stop there, then the resumed REP
/// faults in its next segment with x86's registers and fault address (the interpreter's), then
/// with the page accessible it ends as the interpreter does.
#[test]
fn a_stop_at_a_boundary_then_a_fault_in_the_next_segment() {
    let _g = setup();
    let p = ps();
    let len = 3 * p;
    let code = map(p);
    let mut failures = Vec::new();
    for (name, cfg) in configs() {
        for &(op, size, movs) in &OPS {
            for back in [false, true] {
                for src_side in [false, true] {
                    if src_side && !movs {
                        continue;
                    }
                    let what = format!("{name} {op:x?} back {back} source side {src_side}");
                    let (sm, dm) = (map(len), map(len));
                    // the side that faults starts one 4 KiB segment from its bad page, the
                    // other aligned in the middle page, so the first segment is that 4 KiB
                    let near = |b: u64| {
                        if back {
                            b + p + 0x1000 - size
                        } else {
                            b + 2 * p - 0x1000
                        }
                    };
                    let mid = |b: u64| if back { b + 2 * p - size } else { b + p };
                    let (s0, d0) = if src_side {
                        (near(sm), mid(dm))
                    } else {
                        (mid(sm), near(dm))
                    };
                    let bad = |b: u64| if back { b } else { b + 2 * p };
                    let badp = bad(if src_side { sm } else { dm });
                    let count = 0x1000 / size + 40;
                    let mut outs = Vec::new();
                    for (c, raise) in [(interp(), false), (cfg, true)] {
                        put(dm, &vec![0xee; len as usize]);
                        let (e, r, mut cpu, _, stops) = run(
                            code,
                            op,
                            back,
                            (sm, len),
                            s0,
                            d0,
                            count,
                            c,
                            raise,
                            Some(badp),
                        );
                        let at_fault = (e, r, cpu.fault_addr, bytes(dm, len));
                        // resumed from the fault (RIP at the REP), every page accessible
                        let j = SharedJit::new(c);
                        j.lock().add_exit(r.rip + op.len() as u64);
                        let mut th = JitThread::new(j.clone());
                        // SAFETY: as in run(); every page accessible now.
                        let e2 = unsafe { th.run(&mut cpu) };
                        fault::forget_cpu(&mut cpu);
                        drop((th, j));
                        outs.push((
                            at_fault,
                            stops,
                            e2,
                            Regs::of(&cpu),
                            bytes(dm, len),
                            bytes(sm, len),
                        ));
                    }
                    let (rf, _, re2, rend, rdm, rsm) = &outs[0];
                    let (jf, stops, je2, jend, jdm, jsm) = &outs[1];
                    let mut fail = Vec::new();
                    if rf.0 != Exit::Fault(Fault::PageFault) {
                        fail.push(format!("interpreter: {:?}", rf.0));
                    }
                    // x86's fault: the 4 KiB before the page done, the faulting element's
                    // registers and address (the interpreter's forward REP STOSB runs one
                    // write_bytes for the whole string and reports none of it done, interp.rs
                    // string_op: compared only where it gives x86's registers)
                    let done = 0x1000 / size;
                    let step = |x: u64| {
                        if back {
                            x - done * size
                        } else {
                            x + done * size
                        }
                    };
                    let want = Regs {
                        rip: rf.1.rip,
                        rcx: count - done,
                        rsi: if movs { step(s0) } else { s0 },
                        rdi: step(d0),
                        rflags: rf.1.rflags,
                    };
                    let want_at = if src_side { want.rsi } else { want.rdi };
                    if (jf.0, jf.1, jf.2) != (Exit::Fault(Fault::PageFault), want, want_at) {
                        fail.push(format!(
                            "fault {:?} {:x?} at {:#x}, x86 {want:x?} at {want_at:#x}",
                            jf.0, jf.1, jf.2
                        ));
                    }
                    if rf.1 == want && (rf.2 != want_at || jf.3 != rf.3) {
                        fail.push(
                            "fault address or memory at the fault against the interpreter".into(),
                        );
                    }
                    match stops.as_slice() {
                        [(r, _)]
                            if (r.rip, r.rcx, r.rdi, r.rsi)
                                == (want.rip, want.rcx, want.rdi, want.rsi) => {}
                        s => fail.push(format!(
                            "stops {:x?}, want one at the fault's registers",
                            s.iter().map(|x| x.0).collect::<Vec<_>>()
                        )),
                    }
                    if (je2, jend) != (re2, rend) || jdm != rdm || jsm != rsm {
                        fail.push(format!(
                            "resumed end {je2:?} {jend:x?}, interpreter {re2:?} {rend:x?}"
                        ));
                    }
                    if !fail.is_empty() {
                        failures.push(format!("{what}: {}", fail.join("; ")));
                    }
                    unmap(sm, len);
                    unmap(dm, len);
                }
            }
        }
    }
    unmap(code, p);
    report(failures);
}

/// A lap loop (R8 the lap, R9 the laps) whose REP `op` of COUNT elements (above the tier-2
/// profile's 4096-element slice) stores to the destination the table at RBX holds for its lap.
/// Tier 2 stops its region before the REP (not lowered) and refuses an x64 loop region with no
/// back edge when fewer than 16 instructions run inside it per iteration (`tier2::NO_LOOP` /
/// `hot_exit`), so the body runs 17 lowered instructions before the REP (the 3 setup MOVs plus 14
/// LEAs on RDX). Under `cfg` (tier 2 at 32 iterations: laps 1 to 33 are profiled): the exit, the
/// state and the tier-2 counters it moved (regions, profile faults, given up: "pending work").
fn t2_loop(cfg: Config, op: &str, table: u64, laps: u64) -> (Exit, CpuState, [u64; 3]) {
    let work = "lea 1(%rdx),%rdx\n".repeat(14);
    let text = format!(
        ".text\n_p:\n1:\nmov (%rbx,%r8,8),%rdi\nmov ${T2_COUNT},%ecx\nmov %r8d,%eax\n{work}rep {op}\ninc %r8\ncmp %r9,%r8\njne 1b\n_e:\n"
    );
    let code = testkit::assemble(&text)
        .expect("assemble")
        .func("p")
        .to_vec();
    let at = map(ps());
    put(at, &code);
    let end = at + code.len() as u64;
    put(end, &[0x90]);
    let j = SharedJit::new(cfg);
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = at;
    cpu.gpr[3] = table;
    cpu.gpr[9] = laps;
    cpu.set_rflags(0x202);
    let s0 = tier2_stats();
    // SAFETY: the code, the table and its destinations are our mappings (a protected page
    // faults as intended).
    let e = unsafe { th.run(&mut cpu) };
    let s1 = tier2_stats();
    let out = (
        e,
        (*cpu).clone(),
        [
            s1.regions - s0.regions,
            s1.profile_faults - s0.profile_faults,
            s1.given_up[0] - s0.given_up[0],
        ],
    );
    fault::forget_cpu(&mut *cpu);
    drop((th, j));
    unmap(at, ps());
    out
}

/// Elements of [`t2_loop`]'s REP.
const T2_COUNT: u64 = 5000;

/// A loop around a REP STOS longer than the tier-2 profile's slice tiers up, under REPBULK and
/// under the shipping set; and a fault in a later slice of a profiled lap (its destination
/// 4500 elements below an inaccessible page) is raised at the REP, at the interpreter's lap
/// and fault address, the first slice's elements kept, with x86's registers (RCX the elements
/// left, RDI and the fault address the page's start) for both STOSB and STOSQ.
#[test]
fn a_long_rep_loop_tiers_up_and_a_fault_in_a_profile_slice_is_x86s() {
    let _g = setup();
    const LAPS: u64 = 100;
    const BAD: u64 = 10;
    const DONE: u64 = 4500;
    let mut all = allon::config();
    all.rep_bulk = true;
    all.tier2 = 32;
    // Test-fixture override: the engine's x64 default enables hot-entry units (gated by
    // unit_heat), whereas this fixture clears unit_cap to 0 so the loop's head does not lie in
    // a unit (which Jit::t2_wants never asks to profile, leaving 0 regions and nothing given up
    // or refused) and tier 2 can profile it directly.
    all.unit_cap = 0;
    let cfgs = [
        (
            "repbulk",
            Config {
                rep_bulk: true,
                tier2: 32,
                ..Config::default()
            },
        ),
        ("allon", all),
    ];
    let len = 0x10000;
    let buf = map(len + ps());
    let table = map(ps());
    let mut failures = Vec::new();
    for (name, cfg) in cfgs {
        for (op, size) in [("stosb", 1u64), ("stosq", 8)] {
            for fault in [false, true] {
                for k in 0..LAPS {
                    let d = if fault && k == BAD {
                        buf + len - DONE * size
                    } else {
                        buf
                    };
                    put(table + 8 * k, &d.to_le_bytes());
                }
                protect(buf + len, libc::PROT_NONE);
                let (e, c, n) = t2_loop(cfg, op, table, LAPS);
                let (ie, ic, _) = t2_loop(interp(), op, table, LAPS);
                protect(buf + len, libc::PROT_READ | libc::PROT_WRITE);
                let what = format!("{name} rep {op} fault {fault}");
                if !fault {
                    if e != Exit::Boundary(c.rip) || c.gpr[8] != LAPS || n[0] == 0 {
                        failures.push(format!(
                            "{what}: {e:?} at lap {}, {} regions: {:?}",
                            c.gpr[8],
                            n[0],
                            tier2_stats()
                        ));
                    }
                    continue;
                }
                let state = |e: Exit, c: &CpuState| {
                    (
                        e,
                        c.rip,
                        c.gpr[8],
                        c.gpr[reg::RCX],
                        c.gpr[reg::RDI],
                        c.fault_addr,
                    )
                };
                let (got, int) = (state(e, &c), state(ie, &ic));
                // (RCX, RDI, fault address): x86's exact faulting element for both STOSB and
                // STOSQ (the interpreter fills in page-bounded runs).
                let want = (T2_COUNT - DONE, buf + len, buf + len);
                if got != int || n[1] != 1 || (got.3, got.4, got.5) != want {
                    failures.push(format!(
                        "{what}: (exit, RIP, lap, RCX, RDI, fault address) {got:x?}, the interpreter's {int:x?}, {} profile faults; want (RCX, RDI, fault address) {want:x?}",
                        n[1]
                    ));
                }
            }
        }
    }
    unmap(buf, len + ps());
    unmap(table, ps());
    report(failures);
}

/// Not a test: GB/s of REPBULK strings, to price the stop checks (run it with and without them):
/// cargo test -p vmmate-x86 --release --test repbulk_stop bench_poll -- --ignored --nocapture.
/// Rows: 256 MiB MOVS / STOS of bytes and quadwords (one check per 4 KiB segment), 4 KiB MOVSB
/// (one segment, no check), a 16 MiB MOVSB 8 bytes apart (the element loop: a TST per element,
/// a check per 1024). Each row: the median of 9 timed runs of `laps` REPs, prefaulted.
#[test]
#[ignore]
fn bench_poll() {
    let _g = setup();
    let cfg = Config {
        rep_bulk: true,
        ..Config::default()
    };
    const BIG: u64 = 256 << 20;
    let src = map(BIG + 0x10000);
    let dst = map(BIG + 0x10000);
    put(src, &vec![0x5a; (BIG + 0x10000) as usize]);
    put(dst, &vec![0xa5; (BIG + 0x10000) as usize]);
    let code = map(ps());
    let rows: [(&str, &str, u64, u64, u64, u64, u64); 7] = [
        ("stosb 256M", "stosb", BIG, 0, 0, 1, 4),
        ("stosq 256M", "stosq", BIG / 8, 0, 0, 8, 4),
        ("movsb 256M", "movsb", BIG, 0, 0, 1, 2),
        ("movsq 256M", "movsq", BIG / 8, 0, 0, 8, 2),
        ("movsb 256M unaligned", "movsb", BIG - 64, 3, 1, 1, 2),
        ("movsb 4K", "movsb", 4096, 0, 0, 1, 20000),
        ("movsb 16M near (+8)", "movsb", 16 << 20, 0, 0, 1, 1),
    ];
    for (name, op, count, so, d_o, size, laps) in rows {
        let near = name.contains("near");
        let (s0, d0) = if near {
            (src, src + 8)
        } else {
            (src + so, dst + d_o)
        };
        let text = format!(
            ".text\n_p:\nmov ${laps},%r9d\n1:\nmov %r10,%rsi\nmov %r11,%rdi\nmov ${count},%ecx\nrep {op}\ndec %r9d\njnz 1b\n_e:\n"
        );
        let b = vmmate_x86::testkit::assemble(&text)
            .expect("assemble")
            .func("p")
            .to_vec();
        put(code, &b);
        put(code + b.len() as u64, &[0x90]);
        let end = code + b.len() as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut ts = Vec::new();
        for _ in 0..10 {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = code;
            cpu.gpr[10] = s0;
            cpu.gpr[11] = d0;
            cpu.gpr[0] = 0x0101_0101_0101_0101;
            let t = std::time::Instant::now();
            // SAFETY: the code and the buffers are our mappings.
            let e = unsafe { th.run(&mut cpu) };
            ts.push(t.elapsed().as_secs_f64());
            assert_eq!(e, Exit::Boundary(end));
            fault::forget_cpu(&mut *cpu);
        }
        // (the first run translates)
        ts.remove(0);
        ts.sort_by(f64::total_cmp);
        let med = ts[ts.len() / 2];
        let movs = if op.starts_with("movs") { 2.0 } else { 1.0 };
        let bytes = (count * size * laps) as f64 * movs;
        eprintln!(
            "{name:24} {:7.2} GB/s (median of 9, best {:.2})",
            bytes / med / 1e9,
            bytes / ts[0] / 1e9
        );
        drop((th, j));
    }
    unmap(code, ps());
    unmap(src, BIG + 0x10000);
    unmap(dst, BIG + 0x10000);
}
