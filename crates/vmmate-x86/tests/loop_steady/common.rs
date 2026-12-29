//! OPT-X64 LOOPSTEADY (Config::loop_steady): a self-loop block whose entry reads a
//! flag (its first instruction can fault, Config::fault_flags) runs its body once from the
//! entry, then loops in a second copy translated with the record still pending. Every case runs
//! in the interpreter (the oracle) and in the JIT under FLAGS2's lever sets with the switch:
//! - end states equal, with an exit whose target reads the flags and one whose target does not;
//! - with a fault injected at each load of the body, in the first body and in the copy, the
//!   state at the fault equals the interpreter helper's, every RFLAGS bit included;
//! - a suspend request reaches the copy's check, and the thread parks at the entry's safe point
//!   with the guest state of the loop head, then resumes and finishes;
//! - an iteration of the copy is fewer host words than one through the entry, and writes no
//!   lazy-flag record.
//!
//! x64 only. Its own test binary: the safe-point hook is process-wide. The kernel, fault and
//! suspend tests run under the including crate's `configs()`: FLAGS2's lever sets here
//! (tests/loop_steady.rs), the engine's own x64 Config in vmmate-xtajit's
//! tests/loop_steady_engine.rs.

use super::configs;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    Config, JitThread, LOOP_STEADY, LOOP_STEADY_RETRIES, SAFE_POINT, STATEMAP_APPLIED, SharedJit,
    fault,
};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// The lever sets the copy runs under: FLAGS2 alone, the engine's tier-1 levers (loop heads with
/// YMM copies, NZCV into Jcc chains), NZCV-CARRIER, and the MMX switches beside them.
pub(crate) const LEVERS: &[&str] = &[
    "fault_flags,statemap,flags2,loop_steady",
    "every,ic,fault_flags,statemap,flags2,flagx,loop_steady",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,loop_steady",
    "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flagx,mmxv,mmxwb,loop_steady",
];

/// Where the pointer table the fault kernels walk is, from RBP.
const TABLE: usize = 0x9000;

pub(crate) fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// Every body assembled in one clang run.
fn asm_all(bodies: &[String]) -> Vec<Vec<u8>> {
    let mut src = String::new();
    for (n, b) in bodies.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", b.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
    (0..bodies.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

/// RAX 100, RCX 7, RDX 0; RBX, RSI, RBP and RSP into the data region, RDI 0; R8-R15 values whose
/// sums and differences carry, overflow and change sign.
fn start() -> CpuState {
    let w = testkit::window();
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 7;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[8..16].copy_from_slice(&[
        0x7fff_ffff_ffff_ffff,
        1,
        0x8000_0000,
        0xffff_ffff,
        u64::MAX,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x8000_0000_0000_0000,
    ]);
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

/// The data region: a byte pattern, and at RBP + [`TABLE`] 16 pointers into the data, entry
/// `bad` (if any) 0x10 instead, which faults.
fn data_of(w: &Window, bad: Option<usize>) -> Vec<u8> {
    let mut d: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    for e in 0..16 {
        let p = if bad == Some(e) {
            0x10
        } else {
            w.data + 0x100 + 8 * e as u64
        };
        let at = 0x4000 + TABLE + 8 * e;
        d[at..at + 8].copy_from_slice(&p.to_le_bytes());
    }
    d
}

fn exec(code: &[u8], bad: Option<usize>, mode: Mode, cfg: Config) -> End {
    let w = testkit::window();
    let data = data_of(&w, bad);
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and setup()'s lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(start());
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
    }
}

/// What differs between the oracle's end a and the JIT's b (empty: nothing): RFLAGS whole.
fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    for r in 0..16 {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags(), b.cpu.rflags());
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x}\n");
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

/// The loop's flag producer and its Jcc: SUB, ADD, CMP, AND, TEST, DEC and INC of the counter
/// in ECX, which runs from 9 down to 0. DEC and INC keep CF, so CF after the loop (and at a
/// fault after them) is the body's ADD's, which the first code after the loop reads.
const PRODUCERS: &[(&str, &str)] = &[
    ("sub $1,%ecx", "jnz"),
    ("add $-1,%ecx", "jnz"),
    ("lea -1(%rcx),%ecx; cmp $0,%ecx", "jg"),
    ("lea -1(%rcx),%ecx; and $0xff,%ecx", "jnz"),
    ("lea -1(%rcx),%ecx; test %ecx,%ecx", "jne"),
    ("dec %ecx", "jnz"),
    ("lea -2(%rcx),%ecx; inc %ecx", "jnz"),
];

/// After the loop: code that reads the flags first, and code that writes them all first.
const AFTER: &[&str] = &["adc $0,%eax; setc %dl", "add %edx,%edx; setc %dl"];

/// Counter loops whose head is a load; P is the producer and J its Jcc. RDI walks the pointer
/// table (preloaded with entry 9), so one of the loads (the head, one in the middle, one after
/// the producer) faults in the iteration whose entry holds the bad pointer.
const LOOPS: &[&str] = &[
    "1: mov (%rdi),%edx; add %edx,%eax; P; mov 0x9000(%rbp,%rcx,8),%rdi; J 1b",
    "1: mov 8(%rbp,%rcx,4),%edx; mov (%rdi),%esi; add %edx,%eax; P; mov 0x9000(%rbp,%rcx,8),%rdi; J 1b",
    "1: mov 8(%rbp,%rcx,4),%edx; add %edx,%eax; mov %eax,0x40(%rbp,%rcx,4); P; mov 0x9008(%rbp,%rcx,8),%rdi; mov (%rdi),%esi; J 1b",
    // MMX: the head's MOVQ faults, then one in the middle of the run
    "1: movq (%rdi),%mm0; pavgb 8(%rbp),%mm0; movq %mm0,0x40(%rbp,%rcx,8); add %edx,%eax; P; mov 0x9000(%rbp,%rcx,8),%rdi; J 1b",
    "1: movq 8(%rbp),%mm1; paddb %mm1,%mm0; movq (%rdi),%mm2; pxor %mm2,%mm0; movd %mm0,%edx; add %edx,%eax; P; mov 0x9000(%rbp,%rcx,8),%rdi; J 1b",
    // MMX writing the counter the pending record names (MOVD from MM1, which carries it), so
    // the copy's mmx_keeps_pend refuses to keep the record across it; a load after it faults
    "movd %ecx,%mm1; 1: movq (%rdi),%mm0; paddb %mm0,%mm2; movd %mm1,%ecx; mov 0x9000(%rbp,%rcx,8),%rsi; mov (%rsi),%esi; add %esi,%eax; P; movd %ecx,%mm1; mov 0x9000(%rbp,%rcx,8),%rdi; J 1b",
];

/// ADC/SBB, INC/DEC, and 8/16-bit producers feeding `steady_edge`'s back edge
/// directly (no intervening instruction, so host NZCV reaches `steady_entry` / `slot` live). Every
/// body decrements ECX by 1 per iteration so the fault loop hits table entries 9, 8, 7, 4 (iters
/// 0, 1, 2, 5), and reads CF via `adc $0,%r11d` after the head load so both non-faulting loops and
/// post-back-edge faults observe `steady_entry`'s held carrier.
fn held_back_edge_bodies() -> Vec<String> {
    let mut v = Vec::new();
    for (p, j) in [
        ("setnc %r8b; sbb %r8d,%ecx", "jnz"),
        ("setnc %r8b; lea -2(%r8),%r9d; adc %r9d,%ecx", "jnz"),
        ("dec %ecx", "jnz"),
        ("lea -2(%rcx),%ecx; inc %ecx", "jnz"),
        ("subb $1,%cl", "jnz"),
        ("addw $-1,%cx", "jnz"),
        ("lea -1(%rcx),%ecx; cmpb $0,%cl", "jne"),
        ("lea -1(%rcx),%ecx; testb $0xf,%cl", "jne"),
    ] {
        for a in AFTER {
            v.push(format!(
                "mov $9,%ecx; mov 0x9048(%rbp),%rdi; mov $0x80000000,%eax; xor %r8d,%r8d; \
                 1: mov (%rdi),%edx; adc $0,%r11d; mov 0x8ff8(%rbp,%rcx,8),%rdi; add %edx,%r10d; add $0x80000000,%eax; {p}; {j} 1b; \
                 {a}; pushf; pop %r13"
            ));
        }
    }
    v
}

/// [`LOOPS`] with each producer, after a setup of the counter and RDI, then each code after
/// the loop.
fn bodies() -> Vec<String> {
    let mut v = Vec::new();
    for l in LOOPS {
        for (p, j) in PRODUCERS {
            for a in AFTER {
                let l = l
                    .replace("P;", &format!("{p};"))
                    .replace("J 1b", &format!("{j} 1b"));
                v.push(format!(
                    "mov $9,%ecx; mov 0x9048(%rbp),%rdi; xor %eax,%eax; {l}; {a}; pushf; pop %r13"
                ));
            }
        }
    }
    v.extend(held_back_edge_bodies());
    v
}

/// x264's pixel_avg shape (MOVQ loads, PAVGB, stores, a SUB counter into JG, the head a load)
/// and an SSE loop, each followed by each code after it.
fn vector_bodies() -> Vec<String> {
    let mut v = Vec::new();
    for a in AFTER {
        v.push(format!(
            "mov $8,%r11d; mov %rbp,%r8; lea 0x800(%rbp),%rcx; mov $16,%r9; 1: movq (%r8),%mm0; movq (%r8,%r9),%mm1; pavgb 8(%r8),%mm0; pavgb 24(%r8),%mm1; lea (%r8,%r9,2),%r8; movq %mm0,(%rcx); movq %mm1,(%rcx,%r9); lea (%rcx,%r9,2),%rcx; subl $2,%r11d; jg 1b; emms; {a}; pushf; pop %r13"
        ));
        v.push(format!(
            "mov $16,%ecx; mov %rbp,%rsi; lea 0x800(%rbp),%rdi; 1: movups (%rsi),%xmm0; add $16,%rsi; movups (%rsi),%xmm1; paddd %xmm1,%xmm0; movups %xmm0,(%rdi); add $16,%rdi; sub $1,%ecx; jnz 1b; {a}; pushf; pop %r13"
        ));
    }
    v
}

/// Each body against the oracle under every lever set, the table's entry `bad` faulting.
fn compare(bodies: &[String], bad: Option<usize>) -> Vec<String> {
    let mut out = Vec::new();
    // (the oracle of a fault: every instruction through the interpreter helper, which takes
    // the host fault as generated code does)
    let (oracle_mode, oracle) = if bad.is_some() {
        (
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        )
    } else {
        (Mode::Interp, Config::default())
    };
    for (body, code) in bodies.iter().zip(asm_all(bodies)) {
        let i = exec(&code, bad, oracle_mode, oracle);
        if bad.is_some() {
            assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        }
        for (levers, c) in configs() {
            let j = exec(&code, bad, Mode::Jit, c);
            let d = diff(&i, &j);
            if !d.is_empty() {
                out.push(format!("{body} [{levers}] bad {bad:?}\n{d}"));
            }
        }
    }
    out
}

#[test]
fn end_states_match_the_interpreter() {
    let _g = setup();
    let (s0, r0) = (LOOP_STEADY.load(Relaxed), LOOP_STEADY_RETRIES.load(Relaxed));
    let mut b = bodies();
    b.extend(vector_bodies());
    let bad = compare(&b, None);
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        b.len(),
        bad.join("\n")
    );
    assert!(LOOP_STEADY.load(Relaxed) > s0, "no steady copy was placed");
    assert_eq!(
        LOOP_STEADY_RETRIES.load(Relaxed),
        r0,
        "a copy broke the rule"
    );
}

/// A fault at each load, in the first body (iteration 0, table entry 9) and in the copy
/// (iterations 1, 2 and 5).
#[test]
fn flags_at_a_fault_in_either_copy() {
    let _g = setup();
    let (s0, r0) = (LOOP_STEADY.load(Relaxed), LOOP_STEADY_RETRIES.load(Relaxed));
    let applied = STATEMAP_APPLIED[0].load(Relaxed);
    let b = bodies();
    let mut bad = Vec::new();
    for e in [9, 8, 7, 4] {
        bad.extend(compare(&b, Some(e)));
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert!(LOOP_STEADY.load(Relaxed) > s0, "no steady copy was placed");
    assert_eq!(
        LOOP_STEADY_RETRIES.load(Relaxed),
        r0,
        "a copy broke the rule"
    );
    assert!(
        STATEMAP_APPLIED[0].load(Relaxed) > applied,
        "no pending record was applied at a fault"
    );
}

/// Words of the loop's hot path: from the target of its first backward B.cond to that B.cond.
fn hot_loop(w: &[u32]) -> &[u32] {
    let (k, off) = w
        .iter()
        .enumerate()
        .find_map(|(k, &x)| {
            if x & 0xff00_0010 != 0x5400_0000 {
                return None;
            }
            let off = ((x as i32) << 8 >> 13) as isize;
            (off <= 0).then_some((k, -off as usize))
        })
        .unwrap_or_else(|| panic!("no backward B.cond in {w:08x?}"));
    &w[k - off..=k]
}

/// The words of the block at the window's start.
fn block_words_of(body: &str, levers: &str) -> Vec<u32> {
    let code = &asm_all(&[body.into()])[0];
    let w = testkit::window();
    // SAFETY: as in exec
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    vmmate_x86::jit::block_words(cfg(levers), w.code).expect("block")
}

/// Does word w write the lazy-flag record's kind register FOP (x13): a MOVZ/MOVN or a MOV
/// (ORR) into it?
fn writes_fop(w: u32) -> bool {
    w & 0x1f == 13 && (w & 0x1f80_0000 == 0x1280_0000 || w & 0x1f20_0000 == 0x0a00_0000)
}

/// The counter loop with a load at its head and pixel_avg's MMX loop: an iteration of the copy
/// is fewer words than one through the entry, and writes no record.
#[test]
fn the_copy_drops_the_record_words() {
    let _g = setup();
    let kernels = [
        (
            "counter",
            "1: mov 8(%rbp,%rcx,4),%edx; add %edx,%eax; sub $1,%ecx; jnz 1b; ret",
        ),
        (
            "pixel_avg",
            "1: movq (%r8),%mm0; movq (%r8,%r9),%mm1; pavgb (%r8,%r10),%mm0; pavgb (%r8,%rax),%mm1; lea (%r8,%r9,2),%r8; movq %mm0,(%rcx); movq %mm1,(%rcx,%rdx); lea (%rcx,%rdx,2),%rcx; subl $2,%r11d; jg 1b; ret",
        ),
    ];
    let mut out = Vec::new();
    for (name, body) in kernels {
        for base in [
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier",
        ] {
            let before = block_words_of(body, base);
            let after = block_words_of(body, &format!("{base},loop_steady"));
            let (b, a) = (hot_loop(&before), hot_loop(&after));
            out.push(format!(
                "{name} [{base}]: {} -> {} host words per iteration",
                b.len(),
                a.len()
            ));
            assert!(
                a.len() < b.len(),
                "{name} [{base}]: {} -> {}",
                b.len(),
                a.len()
            );
            assert!(
                !a.iter().any(|&w| writes_fop(w)),
                "{name} [{base}]: the copy writes the record: {a:08x?}"
            );
        }
    }
    eprintln!("{}", out.join("\n"));
}

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);
static PARKED_AT: AtomicUsize = AtomicUsize::new(0);
static PARKED_FLAGS: AtomicUsize = AtomicUsize::new(0);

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

/// [`SAFE_POINT`]: the suspended thread records where it stopped and its flags, then waits
/// until the test resumes it.
extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    if cpu as usize == PARK_CPU.load(SeqCst) && !PARKED.load(SeqCst) {
        PARKED_AT.store(c.rip as usize, SeqCst);
        PARKED_FLAGS.store(c.rflags() as usize, SeqCst);
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.load(SeqCst) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    0
}

/// A suspend request while the thread loops in the copy: the copy's check sends it through the
/// entry's safe point, where it parks with RIP at the loop head and the CMP's flags (equal: ZF
/// and PF); resumed, the loop goes on until its stop byte is set, then ends.
#[test]
fn a_suspend_request_leaves_the_copy() {
    let _g = setup();
    let body = "1: movzbl (%r13),%edx; add $1,%rax; mov %rax,(%r12); cmp $0,%edx; je 1b; nop";
    let code = asm_all(&[body.into()]).remove(0);
    let prev = SAFE_POINT.swap(park as *const () as usize, SeqCst);
    for (levers, c) in configs() {
        let s0 = LOOP_STEADY.load(Relaxed);
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let w = testkit::window();
        // SAFETY: the window, this test's alone under the lock
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let (base, end) = (w.code, w.code + code.len() as u64);
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(c);
        j.lock().add_exit(end);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(start());
                cpu.rip = base;
                cpu.gpr[0] = 0;
                cpu.gpr[13] = stop;
                cpu.gpr[12] = laps;
                PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
                // SAFETY: the code and the stop byte are the test's, alive until the join.
                let e = unsafe { th.run(&mut cpu) };
                fault::forget_cpu(&mut *cpu);
                (e, cpu)
            })
        };
        wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
        // SAFETY: the loop's counter (boxed above, freed after the join), written by the guest.
        wait_for("laps in the copy", || unsafe {
            std::ptr::read_volatile(laps as *const u64) >= 4
        });
        let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        assert_eq!(
            PARKED_AT.load(SeqCst) as u64,
            base,
            "[{levers}] parked away from the head"
        );
        assert_eq!(
            PARKED_FLAGS.load(SeqCst) as u64 & 0x8d5,
            0x44,
            "[{levers}] the CMP's flags at the safe point"
        );
        // SAFETY: the stop byte the guest loop reads; written while the thread waits.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, cpu) = t.join().expect("the thread");
        assert_eq!(e, Exit::Boundary(end), "[{levers}]");
        // SAFETY: the counter, after the join
        let n = unsafe { std::ptr::read_volatile(laps as *const u64) };
        assert_eq!(cpu.gpr[0], n, "[{levers}] RAX is the lap count");
        assert_eq!(cpu.rflags() & 0x8d5, 0, "[{levers}] the last CMP's flags");
        assert!(LOOP_STEADY.load(Relaxed) > s0, "[{levers}] no steady copy");
        // SAFETY: boxed above, the thread is gone
        unsafe {
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
    }
    SAFE_POINT.store(prev, SeqCst);
}
