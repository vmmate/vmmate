//! OCTANE-JIT under the engine's own configuration (`x64_config`: every switch the
//! engine reads from its environment, STAGE-JIT, SMC_TRIM and PARK_RANGE, with FALLSB opted in
//! (off by default) and FALLSB_BACK and FALLSB_F2,
//! with the NZCV carrier, STATEMAP, FLAGS2, JITAPP and the rest): fall-through superblocks match
//! the interpreter, fault exactly after a Jcc they went on past and run a write into their
//! middle; a miss outside any image staged outside the lock
//! runs what memory holds (a write before the publish refuses it, one after drops it, a fault
//! in it reports RIP and EFLAGS as a block compiled under the lock does), and a flush of one
//! page keeps another page's parked blocks while a flush of their own page forgets them, every
//! result the code's. Its own test binary: smc, the fault handler and the counters are
//! process-wide.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use vmmate_x86::jit::{
    self, Config, JitThread, SharedJit, coverage, fault, lockfree_counts, smc, stage,
};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    stage::test_reset();
    stage::JIT_HOOK.store(0, SeqCst);
    g
}

/// The engine's configuration with FALLSB opted in (`VMMATE_X86_FALLSB=1`; off by default),
/// STAGE-JIT as ON says.
fn engine(on: bool) -> Config {
    let cfg = vmmate_xtajit::x64_config();
    assert!(
        cfg.stage_jit
            && cfg.smc_trim
            && cfg.park_range
            && cfg.jitapp
            && !cfg.fallsb
            && cfg.fallsb_back
            && cfg.fallsb_f2
            && cfg.nzcv_into_jcc
            && cfg.ind_probe,
        "the engine's defaults: {cfg:?}"
    );
    Config {
        stage_jit: on,
        fallsb: true,
        ..cfg
    }
}

/// A fresh anonymous read-write mapping of LEN bytes (code a JIT writes).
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

fn put(at: u64, code: &[u8]) {
    for (i, &b) in code.iter().enumerate() {
        // SAFETY: inside a mapping of ours; a write-protected page faults to the smc handler,
        // which makes it writable again.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

/// A translator with CFG and EXITS that stages every miss.
fn jit(cfg: Config, exits: &[u64]) -> Arc<SharedJit> {
    let s = SharedJit::new(cfg);
    {
        let mut j = s.lock();
        for &e in exits {
            j.add_exit(e);
        }
        j.set_stage_always(true);
    }
    s
}

/// Run from RIP on TH with SET applied to a fresh state: the exit and the state.
fn go(th: &mut JitThread, rip: u64, set: &dyn Fn(&mut CpuState)) -> (Exit, Box<CpuState>) {
    let mut stack = vec![0u64; 1024];
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = rip;
    cpu.gpr[4] = &mut stack[1000] as *mut u64 as u64;
    set(&mut cpu);
    // SAFETY: code and stack are ours; guest faults are caught.
    let e = unsafe { th.run(&mut cpu) };
    fault::forget_cpu(&mut *cpu);
    (e, cpu)
}

/// mov eax, 7; jmp +0; add eax, 3; then the exit.
const TWO_BLOCKS: [u8; 10] = [0xb8, 7, 0, 0, 0, 0xeb, 0x00, 0x83, 0xc0, 0x03];

#[test]
fn staged_misses_publish_under_the_engine_config() {
    let _g = serial();
    let m = map(0x8000);
    put(m, &TWO_BLOCKS);
    let s = jit(engine(true), &[m + 10]);
    let mut th = JitThread::new(s.clone());
    let (e, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(e, Exit::Boundary(m + 10));
    assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
    let j = stage::test_jit_counts();
    assert!(j[stage::J_PUBLISHED] >= 1, "{}", stage::summary());
    let c = stage::test_counts();
    assert_eq!(
        s.lock().stats().compiled,
        c[stage::NOREC] + c[stage::REFUSED],
        "a staged block compiled under the lock: {}",
        stage::summary()
    );
}

static AT: AtomicU64 = AtomicU64::new(0);

/// After the translation of AT, before its publish: its immediate becomes 9.
extern "C" fn rewrite(rip: u64) {
    let a = AT.load(SeqCst);
    if rip == a && AT.compare_exchange(a, 0, SeqCst, SeqCst).is_ok() {
        // SAFETY: our own page, not protected yet (nothing has been published from it).
        unsafe { std::ptr::write_volatile((a + 1) as *mut u8, 9) };
    }
}

#[test]
fn a_write_racing_a_staged_translation_refuses_it_under_the_engine_config() {
    let _g = serial();
    let m = map(0x4000);
    put(m, &[0xb8, 7, 0, 0, 0]);
    let s = jit(engine(true), &[m + 5]);
    AT.store(m, SeqCst);
    stage::JIT_HOOK.store(rewrite as extern "C" fn(u64) as usize, SeqCst);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|_| {});
    stage::JIT_HOOK.store(0, SeqCst);
    assert_eq!(AT.load(SeqCst), 0, "the hook never ran");
    assert_eq!(e, Exit::Boundary(m + 5));
    assert_eq!(cpu.gpr[0], 9, "the staged block ran its old bytes");
    assert_eq!(
        stage::test_jit_counts()[stage::JR_BYTES],
        1,
        "{}",
        stage::summary()
    );
    // a write after the publish faults and drops the block
    let (_, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(cpu.gpr[0], 9);
    put(m + 1, &[5]);
    let (_, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(
        cpu.gpr[0], 5,
        "a staged block outlived a write to its bytes"
    );
}

/// add eax, ebx; mov ecx, [rdx] (rdx: an inaccessible page), then the exit: the exit, rip,
/// fault address and arithmetic flags, and whether it was staged.
fn fault_case(on: bool) -> (Exit, u64, u64, u64, bool) {
    stage::test_reset();
    let m = map(0x4000);
    let bad = map(0x4000);
    // SAFETY: our own mapping.
    let r = unsafe { libc::mprotect(bad as *mut _, 0x4000, libc::PROT_NONE) };
    assert_eq!(r, 0);
    put(m, &[0x01, 0xd8, 0x8b, 0x0a]);
    let s = jit(engine(on), &[m + 4]);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|c| {
        c.gpr[0] = 0xffff_ffff;
        c.gpr[3] = 1;
        c.gpr[2] = bad + 0x10;
    });
    (
        e,
        cpu.rip.wrapping_sub(m),
        cpu.fault_addr.wrapping_sub(bad),
        cpu.rflags() & ARITH,
        stage::test_jit_counts()[stage::J_PUBLISHED] >= 1,
    )
}

#[test]
fn a_fault_in_a_staged_block_is_exact_under_the_engine_config() {
    let _g = serial();
    let (e, rip, addr, flags, staged) = fault_case(true);
    assert!(staged, "not staged: {}", stage::summary());
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    assert_eq!(rip, 2, "fault RIP");
    assert_eq!(addr, 0x10, "fault address");
    // 0xffffffff + 1: CF PF AF ZF
    assert_eq!(flags, 0x55, "EFLAGS at the fault");
    let (e0, rip0, addr0, flags0, _) = fault_case(false);
    assert_eq!((e, rip, addr, flags), (e0, rip0, addr0, flags0));
}

/// Two code pages, A (`mov eax, 7`) and B (`mov eax, 1`), each followed by its exit; a data
/// byte at A + 0x800.
struct Two {
    a: u64,
    b: u64,
}

fn two() -> Two {
    let ps = smc::page_size();
    let m = map(2 * ps);
    let t = Two { a: m, b: m + ps };
    put(t.a, &[0xb8, 7, 0, 0, 0]);
    put(t.b, &[0xb8, 1, 0, 0, 0]);
    t
}

fn counts() -> [u64; 3] {
    [
        coverage::TRANSLATED_BLOCKS.load(SeqCst),
        jit::JITAPP_REVIVED.load(SeqCst),
        jit::JITAPP_FORGOTTEN.load(SeqCst),
    ]
}

/// A's block parked by a write fault (its page written once before its last translation, so
/// its keep holds what reviving needs, then written again), B's translated.
fn parked(t: &Two) -> JitThread {
    let s = jit(engine(true), &[t.a + 5, t.b + 5]);
    s.lock().set_stage_always(false);
    let mut th = JitThread::new(s);
    assert_eq!(go(&mut th, t.a, &|_| {}).1.gpr[0], 7);
    put(t.a + 0x800, &[1]);
    assert_eq!(go(&mut th, t.a, &|_| {}).1.gpr[0], 7);
    assert_eq!(go(&mut th, t.b, &|_| {}).1.gpr[0], 1);
    put(t.a + 0x800, &[2]);
    th
}

#[test]
fn a_flush_of_another_page_keeps_parked_blocks_under_the_engine_config() {
    let _g = serial();
    let t = two();
    let mut th = parked(&t);
    let shared = th.shared().clone();
    assert!(shared.lock().invalidate(t.b, 5));
    let c0 = counts();
    assert_eq!(go(&mut th, t.a, &|_| {}).1.gpr[0], 7);
    let c1 = counts();
    assert_eq!(
        c1[0] - c0[0],
        0,
        "A was translated again after a flush of B"
    );
    assert_eq!(c1[1] - c0[1], 1, "A was not revived");
    assert_eq!(go(&mut th, t.b, &|_| {}).1.gpr[0], 1);
}

#[test]
fn a_flush_of_their_own_page_forgets_parked_blocks_under_the_engine_config() {
    let _g = serial();
    let t = two();
    let mut th = parked(&t);
    let shared = th.shared().clone();
    let c0 = counts();
    shared.lock().invalidate(t.a, 5);
    assert!(counts()[2] - c0[2] >= 1, "A's parked block was kept");
    put(t.a + 1, &[8]);
    let c1 = counts();
    assert_eq!(go(&mut th, t.a, &|_| {}).1.gpr[0], 8);
    assert_eq!(counts()[1] - c1[1], 0, "a forgotten block was revived");
}

#[test]
fn a_parked_block_whose_bytes_changed_is_translated_again_under_the_engine_config() {
    let _g = serial();
    let t = two();
    let mut th = parked(&t);
    put(t.a + 1, &[6]);
    assert_eq!(go(&mut th, t.a, &|_| {}).1.gpr[0], 6);
    assert_eq!(go(&mut th, t.b, &|_| {}).1.gpr[0], 1);
}

/// V8-shaped code: deopt checks (a Jcc to a far stub) inside straight-line code and loops, with
/// flags the stubs read and flags only the fall-through reads.
const BODIES: &[&str] = &[
    "mov 0x40(%rsi),%rax; cmp 0x48(%rsi),%rax; jae 9f; add 0x50(%rsi),%rax; jo 9f; \
     mov %rax,0x80(%rdi); sub $3,%rax; js 9f; mov %rax,0x88(%rdi); jmp 8f; \
     9: setc %bl; seto %bh; mov %rbx,0x90(%rdi); 8: adc $0,%rcx",
    "mov $9,%ecx; xor %eax,%eax; 1: add 0x40(%rsi,%rcx,8),%rax; jo 9f; cmp $0x7fff,%rax; \
     ja 9f; dec %ecx; jnz 1b; mov %rax,0x80(%rdi); jmp 8f; 9: mov %ecx,0x88(%rdi); \
     setc %dl; 8: sbb %rdx,%rdx",
    "mov $5,%ecx; 1: mov 0x40(%rsi,%rcx,8),%rax; test $1,%al; jz 9f; shr $1,%rax; \
     cmp 0x48(%rsi),%rax; jb 9f; mov %rax,0x80(%rdi,%rcx,8); sub $1,%ecx; jg 1b; \
     jmp 8f; 9: lea 1(%rcx),%rdx; 8: cmc",
    "mov 0x40(%rsi),%eax; mov 0x44(%rsi),%edx; mov $40,%ecx; 1: cmp %edx,%eax; je 8f; \
     jl 2f; sub %edx,%eax; jo 9f; dec %ecx; jnz 1b; jmp 9f; 2: sub %eax,%edx; jo 9f; \
     dec %ecx; jnz 1b; 9: mov $1,%ebx; 8: mov %eax,0x80(%rdi); mov %edx,0x84(%rdi)",
];

/// Each body under the interpreter and under the engine's configuration: the same state and
/// memory, with at least one superblock formed over all of them.
#[test]
fn fallsb_bodies_under_the_engine_config_match_the_interpreter() {
    let _g = serial();
    let _t = testkit::lock();
    let cfg = engine(true);
    let b0 = jit::FALLSB_BLOCKS.load(SeqCst);
    let mut failures = Vec::new();
    for body in BODIES {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .unwrap_or_else(|e| panic!("{body}: {e}"));
        for seed in 1..=6u64 {
            let mut rng = Rng(seed * 0x9e37_79b9);
            let mut data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            if seed % 2 == 0 {
                // (small values: the loops run and the checks mostly fall through)
                for k in (0x40..0x100).step_by(8) {
                    data[k..k + 8].copy_from_slice(&(rng.below(0x400) + 1).to_le_bytes());
                }
            }
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name: "fallsb",
                code: obj.func("p"),
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
            let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, fl::ARITH);
            if !d.is_empty() {
                failures.push(format!("{body} seed {seed}:\n{d}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        jit::FALLSB_BLOCKS.load(SeqCst) > b0,
        "no superblock formed under the engine config"
    );
}

/// FALLSB is off in the engine's defaults, and FALLSB_BACK and FALLSB_F2 (still on) act
/// only under it: the bodies form no superblock and match the interpreter.
#[test]
fn fallsb_back_and_f2_are_inert_without_fallsb() {
    let _g = serial();
    let _t = testkit::lock();
    let cfg = vmmate_xtajit::x64_config();
    assert!(!cfg.fallsb && cfg.fallsb_back && cfg.fallsb_f2, "{cfg:?}");
    let b0 = jit::FALLSB_BLOCKS.load(SeqCst);
    let mut failures = Vec::new();
    for body in BODIES {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .unwrap_or_else(|e| panic!("{body}: {e}"));
        let mut rng = Rng(0x9e37_79b9);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let case = Case {
            name: "fallsb-off",
            code: obj.func("p"),
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
        let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
        let d = testkit::diff(&want, &got, fl::ARITH);
        if !d.is_empty() {
            failures.push(format!("{body}:\n{d}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(
        jit::FALLSB_BLOCKS.load(SeqCst),
        b0,
        "a superblock formed with FALLSB off"
    );
}

/// add eax, ebx; jc +0x40 (a far stub); mov ecx, [rdx] (rdx: an inaccessible page); then the
/// exit, the stub at +0x44 an exit too: the exit (a boundary relative to the code), rip, fault
/// address and arithmetic flags.
fn fallsb_fault(on: bool, carry: bool) -> (Exit, u64, u64, u64) {
    let m = map(0x4000);
    let bad = map(0x4000);
    // SAFETY: our own mapping.
    let r = unsafe { libc::mprotect(bad as *mut _, 0x4000, libc::PROT_NONE) };
    assert_eq!(r, 0);
    put(m, &[0x01, 0xd8, 0x0f, 0x82, 0x3c, 0, 0, 0, 0x8b, 0x0a]);
    let s = jit(
        Config {
            fallsb: on,
            fallsb_back: on,
            ..engine(true)
        },
        &[m + 10, m + 0x44],
    );
    s.lock().set_stage_always(false);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|c| {
        c.gpr[0] = if carry { 0xffff_ffff } else { 0x7fff_ffff };
        c.gpr[3] = 1;
        c.gpr[2] = bad + 0x10;
    });
    (
        match e {
            Exit::Boundary(a) => Exit::Boundary(a.wrapping_sub(m)),
            e => e,
        },
        cpu.rip.wrapping_sub(m),
        cpu.fault_addr.wrapping_sub(bad),
        cpu.rflags() & ARITH,
    )
}

#[test]
fn a_fault_after_a_fallsb_jcc_is_exact_under_the_engine_config() {
    let _g = serial();
    let (e, rip, addr, flags) = fallsb_fault(true, false);
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    assert_eq!(rip, 8, "fault RIP");
    assert_eq!(addr, 0x10, "fault address");
    // 0x7fffffff + 1: OF SF AF PF
    assert_eq!(flags, 0x894, "EFLAGS at the fault");
    assert_eq!(fallsb_fault(false, false), (e, rip, addr, flags));
    // taken: the stub's exit, with the producer's flags
    let (e, rip, _, flags) = fallsb_fault(true, true);
    assert_eq!(e, Exit::Boundary(0x44));
    assert_eq!((rip, flags), (0x44, 0x55));
    let (e0, rip0, _, flags0) = fallsb_fault(false, true);
    assert_eq!((e0, rip0, flags0), (e, rip, flags));
}

/// cmp eax, ebx; je +0x40 (a far stub); mov ecx, 5; add ecx, eax; then the exit: a write into
/// the middle of the superblock (the immediate after its Jcc) from outside it, then from inside
/// one (mov byte [rip + d], imm before the Jcc), runs the new bytes.
#[test]
fn a_write_into_the_middle_of_a_superblock_runs_the_new_bytes_under_the_engine_config() {
    let _g = serial();
    let m = map(0x4000);
    let code = [
        0x39, 0xd8, 0x0f, 0x84, 0x3a, 0, 0, 0, 0xb9, 5, 0, 0, 0, 0x01, 0xc1,
    ];
    put(m, &code);
    let s = jit(engine(true), &[m + code.len() as u64, m + 0x42]);
    s.lock().set_stage_always(false);
    let mut th = JitThread::new(s.clone());
    let b0 = jit::FALLSB_BLOCKS.load(SeqCst);
    let set = |c: &mut CpuState| {
        c.gpr[0] = 1;
        c.gpr[3] = 2;
    };
    assert_eq!(go(&mut th, m, &set).1.gpr[1], 6);
    assert!(jit::FALLSB_BLOCKS.load(SeqCst) > b0, "no superblock formed");
    put(m + 9, &[9]);
    assert_eq!(
        go(&mut th, m, &set).1.gpr[1],
        10,
        "an outside write was missed"
    );
    // the same code behind a store into its own middle: mov byte [rip + 9], 20
    let m2 = map(0x4000);
    let mut own = vec![0xc6, 0x05, 9, 0, 0, 0, 20];
    own.extend_from_slice(&code);
    put(m2, &own);
    let s2 = jit(engine(true), &[m2 + own.len() as u64, m2 + 7 + 0x42]);
    s2.lock().set_stage_always(false);
    let mut th2 = JitThread::new(s2);
    assert_eq!(
        go(&mut th2, m2, &set).1.gpr[1],
        21,
        "its own write was missed"
    );
    assert_eq!(go(&mut th2, m2, &set).1.gpr[1], 21);
}

/// Run SRC (x64, assembled between `_p` and `_e`) in the window under MODE and CFG from R10 = an
/// inaccessible page (the same one every run), to its end or, with STOP, to the label `f`: how it left (a boundary
/// relative to the code), the state and RIP relative to the code.
fn f2_run(src: &str, mode: Mode, cfg: Config, stop: bool) -> (Exit, Snap, u64) {
    let obj = testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{src}: {e}"));
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    static BAD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let bad = *BAD.get_or_init(|| {
        let bad = map(0x4000);
        // SAFETY: our own mapping.
        let r = unsafe { libc::mprotect(bad as *mut _, 0x4000, libc::PROT_NONE) };
        assert_eq!(r, 0);
        bad
    });
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[10] = bad;
    let mut c = s.to_cpu(w.code);
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    if stop {
        emu.add_exit(w.code + (obj.sym("f") - obj.sym("p")) as u64);
    }
    // SAFETY: the code touches the window and the inaccessible page only.
    let exit = unsafe { emu.run(&mut c) };
    fault::forget_cpu(&mut c);
    (
        match exit {
            Exit::Boundary(a) => Exit::Boundary(a.wrapping_sub(w.code)),
            e => e,
        },
        Snap::from_cpu(&c),
        c.rip.wrapping_sub(w.code),
    )
}

/// FALLSB_F2 under the engine's configuration, against the interpreter: a superblock's Jccs keep
/// the producer's FLAGS2 record pending, written on a taken exit alone. A fault right after the
/// Jcc on the fall-through, a fault at the taken target's first instruction, a taken target that
/// reads every flag, and two Jccs in a row with the record pending across both: the same exit,
/// RIP and state (EFLAGS at a fault included).
#[test]
fn fallsb_f2_records_are_exact_under_the_engine_config() {
    let _g = serial();
    let _t = testkit::lock();
    let cfg = engine(true);
    assert!(cfg.flags2 && cfg.statemap && cfg.fault_flags, "{cfg:?}");
    let two = |edi: &str, esi: &str| {
        format!(
            "mov ${edi},%edi; mov ${esi},%esi; cmp %esi,%edi; ja 1f; jg 2f; f: mov (%r10),%eax; \
             jmp 9f; .skip 64; 1: lahf; seto %al; jmp 9f; .skip 64; 2: lahf; seto %al; \
             mov $5,%ebx; 9: nop"
        )
    };
    let cases: Vec<(&str, String, bool)> = vec![
        (
            "a fault right after the Jcc",
            "mov $7,%edi; mov $9,%esi; cmp %esi,%edi; jg 1f; f: mov (%r10),%eax; jmp 9f; \
             .skip 64; 1: lahf; seto %al; 9: nop"
                .into(),
            true,
        ),
        (
            "a fault at the taken target",
            "mov $9,%edi; mov $7,%esi; sub %esi,%edi; jg 1f; add $1,%ecx; jmp 9f; .skip 64; 1:; \
             f: mov (%r10),%eax; 9: nop"
                .into(),
            true,
        ),
        (
            "a taken target that reads every flag",
            "mov $0x7fffffff,%edi; add $1,%edi; jo 1f; mov %edi,%edx; jmp 9f; .skip 64; \
             1: lahf; seto %al; mov %eax,%edx; 9: nop"
                .into(),
            false,
        ),
        (
            "... not taken",
            "mov $0x7ffffff0,%edi; add $1,%edi; jo 1f; mov %edi,%edx; jmp 9f; .skip 64; \
             1: lahf; seto %al; mov %eax,%edx; 9: nop"
                .into(),
            false,
        ),
        ("two Jccs, neither taken, then a fault", two("7", "9"), true),
        ("two Jccs, the first taken", two("9", "7"), false),
        ("two Jccs, the second taken", two("1", "-1"), false),
    ];
    let b0 = jit::FALLSB_BLOCKS.load(SeqCst);
    let mut failures = Vec::new();
    for (what, src, fault) in &cases {
        let want = f2_run(src, Mode::Interp, Config::default(), *fault);
        let got = f2_run(src, Mode::Jit, cfg, false);
        let mask = if *fault { ARITH } else { ARITH & !fl::AF };
        let want_exit = if *fault {
            Exit::Fault(Fault::PageFault)
        } else {
            want.0
        };
        let d = testkit::diff(&(want.1, Vec::new()), &(got.1, Vec::new()), mask);
        if got.0 != want_exit || got.2 != want.2 || !d.is_empty() {
            failures.push(format!(
                "{what}: exit {:?} (want {want_exit:?}), rip {:#x} (want {:#x}) {d}",
                got.0, got.2, want.2
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        jit::FALLSB_BLOCKS.load(SeqCst) > b0,
        "no superblock formed under the engine config"
    );
}

/// FALLSB_F2 beside LOOPSTEADY under the engine's configuration, against the interpreter: a
/// superblock's Jcc (its record pending, `Tr::fallsb_fork_jcc`) whose taken side is the entry of a
/// self-loop that gets a steady copy (`Tr::steady_jcc`), taken and not, and with a fault at that
/// entry's first instruction (EFLAGS from the taken exit's record). (The loop's head loads into
/// DH, which tier 2 does not lower: with smc on, LOOPSTEADY leaves heads tier 2 can take to it.)
#[test]
fn a_fallsb_fork_into_a_loopsteady_loop_is_exact_under_the_engine_config() {
    let _g = serial();
    let _t = testkit::lock();
    let cfg = engine(true);
    assert!(cfg.loop_steady && cfg.fallsb_f2, "{cfg:?}");
    let src = |edi: &str, entry: &str| {
        format!(
            "mov %r10,%rbp; mov $9,%ecx; mov ${edi},%edi; mov $5,%esi; cmp %esi,%edi; jb 2f; \
             add $1,%eax; jmp 9f; .skip 64; 2:; {entry}; movzbl %dh,%edx; add %edx,%eax; \
             sub $1,%ecx; jnz 2b; 9: nop"
        )
    };
    let cases = [
        (
            "taken into the loop",
            src("3", "mov (%rbx,%rcx,4),%dh"),
            false,
        ),
        ("not taken", src("7", "mov (%rbx,%rcx,4),%dh"), false),
        (
            "a fault at the loop's entry",
            src("3", "f: mov (%rbp),%dh"),
            true,
        ),
    ];
    let (b0, s0) = (
        jit::FALLSB_BLOCKS.load(SeqCst),
        jit::LOOP_STEADY.load(SeqCst),
    );
    let mut failures = Vec::new();
    for (what, src, fault) in &cases {
        let want = f2_run(src, Mode::Interp, Config::default(), *fault);
        let got = f2_run(src, Mode::Jit, cfg, false);
        let mask = if *fault { ARITH } else { ARITH & !fl::AF };
        let want_exit = if *fault {
            Exit::Fault(Fault::PageFault)
        } else {
            want.0
        };
        let d = testkit::diff(&(want.1, Vec::new()), &(got.1, Vec::new()), mask);
        if got.0 != want_exit || got.2 != want.2 || !d.is_empty() {
            failures.push(format!(
                "{what}: exit {:?} (want {want_exit:?}), rip {:#x} (want {:#x}) {d}",
                got.0, got.2, want.2
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        jit::FALLSB_BLOCKS.load(SeqCst) > b0,
        "no superblock formed under the engine config"
    );
    assert!(
        jit::LOOP_STEADY.load(SeqCst) > s0,
        "no steady copy placed under the engine config"
    );
}

/// OCTANE-JIT 2.1 part 2 (IND_PROBE): `jmp rcx` to eight targets that share one slot of the
/// indirect table, under the engine's Config: once translated, each is entered from the shared
/// indirect stub's probe of the hit index (none comes back to the run loop's index lookup;
/// `ind_probe: false` sends them there), each run returns its own target's code, and a write into
/// one target (the smc drop) is what the next jump to it runs.
#[test]
fn colliding_indirect_targets_from_the_probe_under_the_engine_config() {
    let _g = serial();
    for on in [true, false] {
        let m = map(0x80_0000);
        let (l, exit) = (m + 0x100, m + 0x300);
        put(l, &[0xff, 0xe1]);
        let base = ((m + 0x3f_ffff) & !0x3f_ffff) + 0x1000;
        let t: Vec<u64> = (0..8u64).map(|k| base ^ (k << 18 | k << 6)).collect();
        let build = |a: u64, v: u32| {
            let mut c = vec![0xb8];
            c.extend_from_slice(&v.to_le_bytes());
            c.push(0xe9);
            c.extend_from_slice(&(exit.wrapping_sub(a + 10) as u32).to_le_bytes());
            put(a, &c);
        };
        for (k, &a) in t.iter().enumerate() {
            build(a, k as u32 + 1);
        }
        let s = jit(
            Config {
                ind_probe: on,
                ..engine(true)
            },
            &[exit],
        );
        let mut th = JitThread::new(s.clone());
        let jump = |th: &mut JitThread, a: u64| {
            let (e, cpu) = go(th, l, &|c| c.gpr[1] = a);
            assert_eq!(e, Exit::Boundary(exit));
            cpu.gpr[0] as u32
        };
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(jump(&mut th, a), k as u32 + 1);
        }
        let c0 = lockfree_counts(&th)[1];
        for _ in 0..3 {
            for (k, &a) in t.iter().enumerate() {
                assert_eq!(jump(&mut th, a), k as u32 + 1);
            }
        }
        let c1 = lockfree_counts(&th)[1] - c0;
        let probe = on || forced("ind_probe");
        assert_eq!(c1 == 0, probe, "on {on}: run-loop index hits {c1}");
        build(t[3], 77);
        assert_eq!(jump(&mut th, t[3]), 77, "on {on}: the rewritten target");
        assert_eq!(jump(&mut th, t[4]), 5);
    }
}

/// `lever` is in VMMATE_X86_LEVERS_FORCE.
fn forced(lever: &str) -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.split(',').any(|l| l.trim() == lever))
}
