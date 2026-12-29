//! Fall-through superblocks (`Config::fallsb`, `Config::fallsb_back`, docs/designs/x86-fallsb.md):
//! the JIT's state where a guest instruction inside a superblock faults (before and after a Jcc it
//! went on after, on a taken exit, a #DE and a #UD) is the interpreter's; a write into the middle of
//! a superblock, from the block itself or from another thread into a superblock that loops on an
//! internal back edge, is seen; JITAPP parks and revives a superblock; a suspension requested
//! while such a loop runs is taken at its back edge; a flag read only on a taken side keeps its
//! producer's record; a LOOPSTEADY candidate stands down; host words of a V8-like loop before and
//! after. The interpreter comparisons also run the engine's default lever set (tier 2 and units
//! on). Its own test binary: smc, the fault handler and the safe-point hook are process-wide.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

/// The switch arms every test runs (the last four with the engine's flag levers, the last two
/// with FALLSB_F2's pending records across a superblock's Jccs).
const ARMS: [&str; 7] = [
    "fallsb",
    "fallsb,fallsb_back",
    "every,ic,fault_flags,fallsb,fallsb_back",
    "every,ic,fault_flags,statemap,flags2,flagx,fallsb,fallsb_back",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,fallsb,fallsb_back",
    "every,ic,fault_flags,statemap,flags2,flagx,fallsb,fallsb_back,fallsb_f2",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,fallsb,fallsb_back,fallsb_f2",
];

/// The engine's default-on levers beside the switches (xtajit's config_from_env: tier 2,
/// units, YWB, RMW_PEND), for the interpreter comparisons.
const ENGINE: &str = "every,ic,fault_flags,statemap,flags2,flagx,ywb,rmw_pend,nzcv_carrier,tier2,unit,fallsb,fallsb_back,fallsb_f2";

/// ARMS' and ENGINE's FALLSB arms with FALLSB's full shape outside images (no
/// Config::fallsb_churn).
const FULL: [&str; 3] = [
    "fallsb,fallsb_back,full",
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,fallsb,fallsb_back,fallsb_f2,full",
    "every,ic,fault_flags,statemap,flags2,flagx,ywb,rmw_pend,nzcv_carrier,tier2,unit,fallsb,fallsb_back,fallsb_f2,full",
];

/// `levers`, and "full": FALLSB's shape without Config::fallsb_churn (as on image code).
fn cfg(levers: &str) -> Config {
    let full = levers.split(',').any(|n| n == "full");
    let levers: Vec<&str> = levers.split(',').filter(|n| *n != "full").collect();
    Config {
        fallsb_churn: !full,
        ..Config::default()
            .with_levers(&levers.join(","))
            .expect("levers")
    }
}

fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{src}: {e}"))
}

/// A mapping of our own that is never accessible.
fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: a fresh anonymous mapping, never accessible.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    })
}

/// Run `src` (x64) in `mode` from RCX = `iters`, RBX = the data, R10 = an inaccessible page,
/// R11 = 0, to its end or to the label `stop`; `during` gets the state and the code's address
/// before the run and may return a helper thread handle, which is joined before the local
/// `CpuState` goes out of scope. How it left, the state, RIP and the data.
fn run_with(
    src: &str,
    iters: u64,
    mode: Mode,
    cfg: Config,
    stop: Option<&str>,
    during: impl FnOnce(
        *mut CpuState,
        &testkit::Object,
        u64,
        u64,
    ) -> Option<std::thread::JoinHandle<()>>,
) -> (Exit, Snap, u64, Vec<u8>) {
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window();
    let data = vec![0u8; 0x1000];
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[10] = bad_page();
    let mut c = s.to_cpu(w.code);
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    if let Some(l) = stop {
        emu.add_exit(w.code + (obj.sym(l) - obj.sym("p")) as u64);
    }
    let helper = during(&mut c as *mut CpuState, &obj, w.code, w.data);
    // SAFETY: the code touches the window's data region and the inaccessible page only.
    let exit = unsafe { emu.run(&mut c) };
    if let Some(h) = helper {
        h.join().expect("helper thread");
    }
    // SAFETY: as above.
    let d = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    (exit, Snap::from_cpu(&c), c.rip, d)
}

fn run(
    src: &str,
    iters: u64,
    mode: Mode,
    cfg: Config,
    stop: Option<&str>,
) -> (Exit, Snap, u64, Vec<u8>) {
    run_with(src, iters, mode, cfg, stop, |_, _, _, _| None)
}

/// `src` ends as the interpreter ends it in every arm, and each arm translates a superblock.
/// With `fault`: the interpreter stops at the label `f`, where the JIT raises that fault, with
/// the same state (EFLAGS included).
fn same_as_interp(what: &str, src: &str, iters: u64, fault: Option<Fault>) {
    let want = run(
        src,
        iters,
        Mode::Interp,
        Config::default(),
        fault.map(|_| "f"),
    );
    assert!(matches!(want.0, Exit::Boundary(_)), "{what}: {:?}", want.0);
    for arm in ["off"].into_iter().chain(ARMS).chain([ENGINE]).chain(FULL) {
        let c = if arm == "off" {
            Config::default()
        } else {
            cfg(arm)
        };
        let b0 = jit::FALLSB_BLOCKS.load(Relaxed);
        let got = run(src, iters, Mode::Jit, c, None);
        assert_eq!(
            got.0,
            fault.map_or(want.0, Exit::Fault),
            "{what} [{arm}]: exit"
        );
        // (every arithmetic flag at a fault, after a CMP or SUB, where Config::fault_flags makes
        // them exact; at the end all but AF, which XOR leaves undefined)
        let mask = match fault {
            Some(_) if c.fault_flags => fl::ARITH,
            Some(_) => 0,
            None => fl::ARITH & !fl::AF,
        };
        let d = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), mask);
        assert!(d.is_empty(), "{what} [{arm}]: {d}");
        assert_eq!(got.2, want.2, "{what} [{arm}]: rip");
        // (a unit, when one forms at the entry, holds the code instead)
        if c.fallsb && c.unit_cap == 0 {
            assert!(
                jit::FALLSB_BLOCKS.load(Relaxed) > b0,
                "{what} [{arm}]: no superblock"
            );
        }
    }
}

/// A V8-like loop: a load, deopt checks (`je`/`jz` to stubs 3,500 bytes on, which read PF and
/// CF), a store, the back edge in the middle of the path and code after it.
const V8: &str = "xor %edx,%edx; xor %r9d,%r9d; \
    1: mov (%rbx),%eax; add %ecx,%eax; cmp $7,%ecx; je Ld1; lea 1(%rdx),%rdx; \
    test $15,%cl; jz Ld2; add %eax,%edx; \
    2: mov %eax,(%rbx); dec %rcx; jne 1b; add $7,%rdx; jmp 9f; \
    .skip 3500; Ld1: setp %r9b; add %r9,%rdx; jmp 2b; Ld2: adc $3,%rdx; jmp 2b; \
    9: xor %eax,%eax";

#[test]
fn superblocks_run_as_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let back = jit::FALLSB_BACK.load(Relaxed);
    same_as_interp("v8", V8, 100, None);
    assert!(
        jit::FALLSB_BACK.load(Relaxed) > back,
        "no internal back edge"
    );
    // flags live past a Jcc gone on after: a CF chain, SETcc, LAHF, a Jcc chain ending inside
    same_as_interp(
        "flags across",
        "xor %edx,%edx; 1: cmp $9,%ecx; jb 2f; adc $1,%rdx; sete %al; add %rax,%rdx; \
         test $3,%cl; js 2f; lahf; add %rax,%rdx; cmp $5,%ecx; je 3f; jl 2f; inc %rdx; \
         3: dec %ecx; jnz 1b; jmp 9f; 2: adc $2,%rdx; jmp 3b; 9: xor %eax,%eax",
        40,
        None,
    );
}

/// A load from the inaccessible page: in the superblock's first instructions (before any Jcc
/// it went on after), after one, on a taken exit's target, and inside a superblock that loops
/// on its internal back edge (round 5); then a #DE and a #UD after a Jcc gone on after. The
/// flags at each are live only through the fault's context.
#[test]
fn faults_inside_a_superblock_see_the_interpreters_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let fault_ = |at: &str| {
        format!(
            "xor %edx,%edx; {}; 1: cmp $3,%ecx; je Lfar; {} add $1,%rdx; test $1,%cl; jz Lfar; \
             {} 2: dec %rcx; jne 1b; jmp 9f; .skip 3000; Lfar: {} add $2,%rdx; jmp 2b; \
             9: xor %eax,%eax",
            if at == "first" {
                "cmp $1,%edx; _f: mov (%r10),%r8"
            } else {
                "nop"
            },
            if at == "after" {
                "cmp $1,%edx; _f: mov 8(%r10),%r8;"
            } else {
                ""
            },
            if at == "loop" {
                "cmp $5,%ecx; jne 2f; cmp $2,%edx; _f: mov 16(%r10),%r8;"
            } else {
                ""
            },
            if at == "taken" {
                "sub $9,%edx; _f: mov 24(%r10),%r8;"
            } else {
                ""
            },
        )
    };
    for at in ["first", "after", "loop", "taken"] {
        same_as_interp(at, &fault_(at), 9, Some(Fault::PageFault));
    }
    let trap = |insn: &str| {
        format!(
            "xor %edx,%edx; 1: cmp $9,%ecx; je Lfar; add $1,%rdx; cmp $4,%ecx; jne 2f; \
             cmp $3,%edx; _f: {insn}; 2: dec %rcx; jne 1b; jmp 9f; .skip 3000; Lfar: jmp 2b; \
             9: xor %eax,%eax"
        )
    };
    same_as_interp("#DE", &trap("div %r11d"), 9, Some(Fault::DivideError));
    same_as_interp("#UD", &trap("ud2"), 9, Some(Fault::InvalidOpcode));
}

/// In round 20 the superblock's fall-through (past two Jccs it went on after) rewrites the
/// immediate of a later ADD of its own (1 -> 9): the block is dropped and the new code runs.
#[test]
fn a_write_into_the_middle_of_a_superblock_is_seen() {
    smc::enable();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: test $1,%cl; jnz Lfar; cmp $20,%ecx; jne 4f; \
               movb $9,Limm(%rip); 4: .byte 0x48,0x83,0xc2; Limm: .byte 0x01; \
               2: dec %ecx; jnz 1b; jmp 9f; .skip 3000; Lfar: add $100,%rdx; jmp 2b; \
               9: xor %eax,%eax";
    let want = run(src, 40, Mode::Interp, Config::default(), None);
    // (20 even rounds: 10 of 1 before the write, in round 20, then 9 each; 20 odd ones of 100)
    assert_eq!(want.1.gpr[2], 20 * 100 + 10 + 10 * 9);
    same_as_interp("self write", src, 40, None);
}

/// The loop's count, and the guest's flag that ends it, for the threads that watch it.
const LOOPER: &str = "xor %edx,%edx; 1: test $0x40000000,%ecx; jnz Lfar; \
    _imm: mov $0,%eax; test %eax,%eax; jnz 9f; incl 0x400(%rbx); 2: dec %rcx; jne 1b; jmp 9f; \
    .skip 3000; Lfar: add $1,%rdx; jmp 2b; 9: xor %eax,%eax";

fn count(data: u64) -> u64 {
    // SAFETY: the window's data region, mapped for the life of the process; read only.
    u64::from(unsafe { std::ptr::read_volatile((data + 0x400) as *const u32) })
}

/// Another thread rewrites the immediate in the middle of a superblock that loops on its
/// internal back edge (`mov $0,%eax` -> `mov $1,%eax`) once the loop has run 1,000 rounds: the
/// write drops the block, which loops (`Block::loops`), so the running thread is kicked out of
/// it and runs the new code, which leaves the loop.
#[test]
fn another_threads_write_into_a_looping_superblock_is_seen() {
    smc::enable();
    fault::install_guest_faults();
    let _g = testkit::lock();
    for arm in &ARMS[1..] {
        let back = jit::FALLSB_BACK.load(Relaxed);
        let got = run_with(
            LOOPER,
            1 << 40,
            Mode::Jit,
            cfg(arm),
            None,
            |_, obj, code, data| {
                let imm = code + (obj.sym("imm") - obj.sym("p")) as u64 + 1;
                Some(std::thread::spawn(move || {
                    let t0 = std::time::Instant::now();
                    while count(data) < 1000 {
                        assert!(t0.elapsed().as_secs() < 120, "the loop never ran");
                        std::thread::yield_now();
                    }
                    // SAFETY: the window's code, which the JIT write-protects (smc takes the fault).
                    unsafe { std::ptr::write_volatile(imm as *mut u8, 1) };
                }))
            },
        );
        assert!(matches!(got.0, Exit::Boundary(_)), "[{arm}]: {:?}", got.0);
        assert_eq!(got.1.gpr[0], 0, "[{arm}]: left through the new code");
        assert!(count(testkit::window().data) >= 1000, "[{arm}]");
        assert!(
            jit::FALLSB_BACK.load(Relaxed) > back,
            "[{arm}]: no internal back edge"
        );
    }
}

/// A looping superblock for suspension tests: `r11` is 0, so the Jcc to `Lfar` is never taken and
/// every round loops on the internal back edge (`jne 1b`) while incrementing the 64-bit counter at
/// `0x400(%rbx)`; a nonzero stop flag at `0x408(%rbx)` ends it cleanly on timeout.
const SUSP_LOOPER: &str = "xor %edx,%edx; 1: test %r11d,%r11d; jnz Lfar; \
    mov 0x408(%rbx),%eax; test %eax,%eax; jnz 9f; add $1,%edx; incq 0x400(%rbx); \
    2: dec %rcx; jne 1b; jmp 9f; .skip 3000; Lfar: add $7,%rdx; jmp 2b; 9: xor %eax,%eax";

fn count64(data: u64) -> u64 {
    // SAFETY: the window's data region, mapped for the life of the process; read only.
    unsafe { std::ptr::read_volatile((data + 0x400) as *const u64) }
}

const SAFE_TAIL: u64 = 10_000;

static SAFE_CALLS: AtomicU64 = AtomicU64::new(0);
static SAFE_AT: AtomicU64 = AtomicU64::new(0);
static SAFE_DATA: AtomicU64 = AtomicU64::new(0);

/// SAFE_POINT: take the request (as the host's suspend would), note the loop's count, shorten the
/// remaining iterations to `SAFE_TAIL` so the loop runs `SAFE_TAIL` more rounds on its internal
/// back edge after resuming, and go on.
extern "C" fn safe_point(cpu: *mut CpuState) -> u64 {
    SAFE_CALLS.fetch_add(1, SeqCst);
    SAFE_AT.store(count64(SAFE_DATA.load(SeqCst)), SeqCst);
    // SAFETY: the running thread's own state.
    unsafe {
        (*cpu).set_pending_byte(0, 0);
        (*cpu).gpr[1] = SAFE_TAIL;
    }
    0
}

/// A suspension requested from another thread while a superblock loops on its internal back
/// edge is taken once, mid-loop (the back edge goes through the entry's safe point), and the run
/// resumes for `SAFE_TAIL` more rounds and ends as an uninterrupted run of the same count.
#[test]
fn a_looping_superblock_takes_a_suspension() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for arm in &ARMS[1..] {
        let back = jit::FALLSB_BACK.load(Relaxed);
        SAFE_CALLS.store(0, SeqCst);
        SAFE_AT.store(0, SeqCst);
        SAFE_DATA.store(testkit::window().data, SeqCst);
        jit::SAFE_POINT.store(safe_point as *const () as usize, SeqCst);
        let got = run_with(
            SUSP_LOOPER,
            1u64 << 40,
            Mode::Jit,
            cfg(arm),
            None,
            |cpu, _, _, data| {
                let cpu = cpu as usize;
                Some(std::thread::spawn(move || {
                    let t0 = std::time::Instant::now();
                    while count64(data) < 1000 {
                        if t0.elapsed().as_secs() >= 30 {
                            // SAFETY: window's data region; stops the loop before panicking.
                            unsafe { std::ptr::write_volatile((data + 0x408) as *mut u32, 1) };
                            panic!("the loop never reached 1000 rounds");
                        }
                        std::thread::yield_now();
                    }
                    // SAFETY: run_with joins this thread before `c` goes out of scope; byte 0 of
                    // pending takes single-byte stores from other threads (CpuState::kick).
                    unsafe { (*(cpu as *mut CpuState)).set_pending_byte(0, 1) };
                    let t1 = std::time::Instant::now();
                    while SAFE_CALLS.load(SeqCst) == 0 {
                        if t1.elapsed().as_secs() >= 30 {
                            // SAFETY: window's data region; stops the loop before panicking.
                            unsafe { std::ptr::write_volatile((data + 0x408) as *mut u32, 1) };
                            panic!("suspension was never taken");
                        }
                        std::thread::yield_now();
                    }
                }))
            },
        );
        jit::SAFE_POINT.store(0, SeqCst);
        assert!(
            jit::FALLSB_BACK.load(Relaxed) > back,
            "[{arm}]: no internal back edge"
        );
        assert_eq!(SAFE_CALLS.load(SeqCst), 1, "[{arm}]");
        let at = SAFE_AT.load(SeqCst);
        let total = u64::from_le_bytes(got.3[0x400..0x408].try_into().unwrap());
        assert!(at >= 1000, "[{arm}]: taken too early at {at}");
        assert_eq!(
            total,
            at + SAFE_TAIL,
            "[{arm}]: resumed count {total} != {at} + {SAFE_TAIL}"
        );
        let want = run(SUSP_LOOPER, total, Mode::Jit, cfg(arm), None);
        let d = testkit::diff(
            &(want.1, want.3.clone()),
            &(got.1, got.3.clone()),
            fl::ARITH,
        );
        assert!(d.is_empty(), "[{arm}]: {d}");
    }
}

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// A superblock's page written with the bytes it holds (a V8 code object appended next to it):
/// JITAPP parks the superblock and revives it at its next miss, unchanged.
#[test]
fn jitapp_parks_and_revives_a_superblock() {
    smc::enable();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = assemble(V8);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let m = map();
    // SAFETY: inside our mapping (written before any translation of it).
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    let end = m + code.len() as u64;
    let data = map();
    let j = SharedJit::new(Config {
        jitapp: true,
        ..cfg(ARMS[3])
    });
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut go = || {
        // SAFETY: our data mapping (the loop keeps its value at RBX).
        unsafe { std::ptr::write_volatile(data as *mut u32, 0) };
        let mut cpu = CpuState::new();
        cpu.rip = m;
        cpu.gpr[1] = 50;
        cpu.gpr[3] = data;
        cpu.gpr[4] = data + 0x8000;
        // SAFETY: the code lies in our mapping and touches our data mapping only.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(end));
        cpu.gpr[2]
    };
    // (the byte after the code, in its page: a write drops every block of it; the first write
    // marks the page written, and the blocks translated after it are the ones parked)
    // SAFETY: inside our mapping, write-protected by the JIT (smc takes the fault).
    let poke = || unsafe { std::ptr::write_volatile(end as *mut u8, 0xcc) };
    let first = go();
    poke();
    assert_eq!(go(), first);
    let (p0, r0) = (
        jit::JITAPP_PARKED.load(Relaxed),
        jit::JITAPP_REVIVED.load(Relaxed),
    );
    poke();
    assert!(jit::JITAPP_PARKED.load(Relaxed) > p0, "nothing parked");
    assert_eq!(go(), first);
    assert!(jit::JITAPP_REVIVED.load(Relaxed) > r0, "nothing revived");
    drop((th, j));
}

/// Words of the translation at `at` of `bytes` (placed in a fresh mapping) under `c`, and whether
/// it is a region (never persisted). (A shared translator with smc on, as every test here
/// runs: a plain Jit owns no page, so its flag look-ahead into a writable page it does not
/// track, once another test turned smc on, keeps every flag live.)
fn words(bytes: &[u8], at: usize, c: Config) -> (Vec<u32>, bool) {
    let m = map();
    // SAFETY: inside our mapping, leaked (the JIT's memos keep its addresses).
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), m as *mut u8, bytes.len()) };
    smc::enable();
    let j = SharedJit::new(c);
    let mut g = j.lock();
    jit::test_translate_code(&mut g, m + at as u64).expect("a translation")
}

/// The words a B.cond at the first one in `w` skips.
fn first_skip(w: &[u32]) -> u32 {
    let b = w
        .iter()
        .find(|&&x| x & 0xff00_0010 == 0x5400_0000)
        .expect("a B.cond");
    (b >> 5) & 0x7ffff
}

/// `cmp; jb far; add; ...; ret` where only the taken side reads the flags (ADC) against a taken
/// side that reads none (ADD): the CMP's record is written only for the first (the fall-through
/// writes every flag before anything reads one), with and without FLAGS2. (Under FLAGS2 a Jcc is
/// canonical at its start, XPERF-XLATECUT's rule, so the record is written before the Jcc rather
/// than on the taken exit alone.) Superblocks are no regions (the persistent cache keeps them).
#[test]
fn a_flag_read_only_on_the_taken_side_keeps_its_record() {
    let _g = testkit::lock();
    let src = |far: &str| {
        let o = assemble(&format!(
            "cmp %esi,%edi; jb 1f; add $1,%eax; xor %ecx,%ecx; mov (%rbx),%edx; ret; .skip 64; 1: {far}; ret"
        ));
        o.text[o.sym("p")..o.sym("e")].to_vec()
    };
    let (reads, none) = (src("adc $0,%eax"), src("add $1,%eax"));
    for arm in [ARMS[0], ARMS[3]] {
        let (a, ra) = words(&reads, 0, cfg(arm));
        let (b, rb) = words(&none, 0, cfg(arm));
        assert!(!ra && !rb, "[{arm}]: a region");
        eprintln!(
            "[{arm}] words: taken side reads {} none {}, B.cond skips {} / {}",
            a.len(),
            b.len(),
            first_skip(&a),
            first_skip(&b)
        );
        assert!(
            a.len() > b.len(),
            "[{arm}]: the taken side's flags never written"
        );
    }
}

/// A self-loop whose body went on past a Jcc is a LOOPSTEADY candidate: with FALLSB alone it
/// stands down to the switch-off block, word for word; with FALLSB_BACK its back edge is not at
/// its end, so it stays a superblock.
#[test]
fn a_loopsteady_candidate_stands_down() {
    // (VMMATE_X86_LEVERS_FORCE's fallsb_back turns the back edge into an internal one)
    if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some() {
        return;
    }
    let _g = testkit::lock();
    let o = assemble(
        "1: cmp %esi,%eax; jae 2f; add $1,%eax; dec %ecx; jne 1b; ret; .skip 3000; 2: ret",
    );
    let code = o.text[o.sym("p")..o.sym("e")].to_vec();
    let s0 = jit::FALLSB_STEADY.load(Relaxed);
    let off = words(&code, 0, cfg("nzcv_jcc"));
    let on = words(&code, 0, cfg("fallsb"));
    assert!(jit::FALLSB_STEADY.load(Relaxed) > s0, "no stand-down");
    // (host addresses particular to each Jit, as MOVZ/MOVK immediates, masked)
    let mask = |v: Vec<u32>| -> Vec<u32> {
        v.into_iter()
            .map(|w| match w & 0x7f80_0000 {
                0x5280_0000 | 0x7280_0000 => w & !(0xffff << 5),
                _ => w,
            })
            .collect()
    };
    assert_eq!(on.1, off.1);
    assert_eq!(
        mask(on.0),
        mask(off.0),
        "the stood-down block differs from the switch-off one"
    );
}

/// Static host words of a V8-like loop's hot path (`cmp; jae far; ...; jo far; ...; je back`):
/// the three blocks it is cut into without FALLSB against the one superblock, under the engine's
/// flag levers.
#[test]
fn host_words_of_a_v8_loop() {
    let _g = testkit::lock();
    let o = assemble(
        "1: mov (%rdi),%eax; cmp %esi,%eax; jae 3f; add %eax,%edx; add $1,%eax; jo 4f; \
         mov %eax,(%rdi); cmp $0,%edx; je 1b; ret; .skip 3500; 3: ret; 4: ret",
    );
    let code = o.text[o.sym("p")..o.sym("e")].to_vec();
    // (the block starts without the switch: the entry, past the JAE, past the JO)
    let starts = [0usize, 10, 21];
    let base = "every,ic,fault_flags,statemap,flags2,flagx";
    let off: usize = starts
        .iter()
        .map(|&s| words(&code, s, cfg(base)).0.len())
        .sum();
    let on = words(&code, 0, cfg(&format!("{base},fallsb,fallsb_back")))
        .0
        .len();
    let lone = words(&code, 0, cfg(&format!("{base},fallsb"))).0.len();
    let f2 = words(
        &code,
        0,
        cfg(&format!("{base},fallsb,fallsb_back,fallsb_f2")),
    )
    .0
    .len();
    eprintln!(
        "V8 loop host words: off {off} (3 blocks), fallsb {lone}, fallsb+back {on}, +fallsb_f2 {f2}"
    );
    assert!(on < off, "{on} >= {off}");
    assert!(f2 < off, "{f2} >= {off}");
}

/// FALLSB_F2 (`Config::fallsb_f2`): a superblock's Jcc keeps the producer's FLAGS2 record
/// pending. Fall-through and taken target, both against the interpreter (EFLAGS at a fault
/// included): a fault right after the Jcc on the fall-through (the record still pending), a fault
/// at the taken target's first instruction (the taken exit wrote it), a taken target that reads
/// every flag (LAHF, SETO), and two Jccs in a row with the record pending across both, each of
/// them taken or neither.
#[test]
fn fallsb_f2_records_stay_exact_across_a_superblocks_jccs() {
    let _g = testkit::lock();
    same_as_interp(
        "a fault right after the Jcc",
        "mov $7,%edi; mov $9,%esi; cmp %esi,%edi; jg 1f; f: mov (%r10),%eax; jmp 9f; \
         .skip 64; 1: lahf; seto %al; 9: nop",
        1,
        Some(Fault::PageFault),
    );
    same_as_interp(
        "a fault at the taken target",
        "mov $9,%edi; mov $7,%esi; sub %esi,%edi; jg 1f; add $1,%ecx; jmp 9f; .skip 64; 1:; \
         f: mov (%r10),%eax; 9: nop",
        1,
        Some(Fault::PageFault),
    );
    for (what, v) in [("taken", "0x7fffffff"), ("not taken", "0x7ffffff0")] {
        same_as_interp(
            &format!("a taken target that reads every flag ({what})"),
            &format!(
                "mov ${v},%edi; add $1,%edi; jo 1f; mov %edi,%edx; jmp 9f; .skip 64; \
                 1: lahf; seto %al; mov %eax,%edx; 9: nop"
            ),
            1,
            None,
        );
    }
    let two = |edi: &str, esi: &str| {
        format!(
            "mov ${edi},%edi; mov ${esi},%esi; cmp %esi,%edi; ja 1f; jg 2f; f: mov (%r10),%eax; \
             jmp 9f; .skip 64; 1: lahf; seto %al; jmp 9f; .skip 64; 2: lahf; seto %al; \
             mov $5,%ebx; 9: nop"
        )
    };
    same_as_interp(
        "two Jccs, neither taken, then a fault",
        &two("7", "9"),
        1,
        Some(Fault::PageFault),
    );
    same_as_interp("two Jccs, the first taken", &two("9", "7"), 1, None);
    same_as_interp("two Jccs, the second taken", &two("1", "-1"), 1, None);
}

/// FALLSB_F2's words on `a_flag_read_only_on_the_taken_side_keeps_its_record`'s code under
/// FLAGS2: the CMP's record is no longer written before the Jcc but behind its B.cond, on the
/// taken exit alone, so the fall-through runs fewer words to reach the Jcc's condition and the
/// B.cond skips the record's words with the slot (without the switch both B.conds skip the slot
/// alone); the statemap check takes the translations as they are (no eager retranslation).
#[test]
fn fallsb_f2_writes_the_record_on_the_taken_exit_alone() {
    // (VMMATE_X86_LEVERS_FORCE's fallsb_f2 turns the switch-off arm on too; lazy_fault_flags
    // adds a 1-word f2_drop on FALLSB_F2's fall-through when dead `add` drops `cmp`'s FRES)
    let forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "fallsb_f2"));
    let forced_lazy = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "lazy_fault_flags"));
    let _g = testkit::lock();
    let src = |far: &str| {
        let o = assemble(&format!(
            "cmp %esi,%edi; jb 1f; add $1,%eax; xor %ecx,%ecx; mov (%rbx),%edx; ret; .skip 64; 1: {far}; ret"
        ));
        o.text[o.sym("p")..o.sym("e")].to_vec()
    };
    let (reads, none) = (src("adc $0,%eax"), src("add $1,%eax"));
    for (off, on) in [(ARMS[3], ARMS[5]), (ARMS[4], ARMS[6])] {
        let e0 = jit::STATEMAP_EAGER.load(Relaxed);
        let (a_on, ra) = words(&reads, 0, cfg(on));
        let (b_on, rb) = words(&none, 0, cfg(on));
        assert_eq!(
            jit::STATEMAP_EAGER.load(Relaxed),
            e0,
            "[{on}]: an eager retranslation"
        );
        assert!(!ra && !rb, "[{on}]: a region");
        let (a_off, b_off) = (words(&reads, 0, cfg(off)).0, words(&none, 0, cfg(off)).0);
        let bcond = |w: &[u32]| {
            w.iter()
                .position(|&x| x & 0xff00_0010 == 0x5400_0000)
                .expect("a B.cond")
        };
        eprintln!(
            "[{on}] words: taken side reads {} (without FALLSB_F2 {}), none {} ({}); words to the B.cond {} ({}), it skips {} / {} ({} / {})",
            a_on.len(),
            a_off.len(),
            b_on.len(),
            b_off.len(),
            bcond(&a_on),
            bcond(&a_off),
            first_skip(&a_on),
            first_skip(&b_on),
            first_skip(&a_off),
            first_skip(&b_off)
        );
        assert!(
            a_on.len() > b_on.len(),
            "[{on}]: the taken side's flags never written"
        );
        assert!(
            first_skip(&a_on) > first_skip(&b_on),
            "[{on}]: the record is not behind the B.cond"
        );
        if !forced {
            assert!(
                bcond(&a_on) < bcond(&a_off),
                "[{on}]: the record still before the Jcc"
            );
            assert!(
                a_on.len() <= a_off.len() + usize::from(forced_lazy),
                "[{on}]: longer"
            );
            assert!(b_on.len() <= b_off.len(), "[{on}]: longer without a record");
        }
    }
}

/// Regression: an internal back edge (FALLSB_BACK) with NZCV-CARRIER on,
/// FLAGS2 off (and the production FLAGS2+STATEMAP pair) and an inlined leaf call at the loop head under the x64 ABI rule (no flags across
/// calls) keeps the producer's flag record live for the head's consumer.
#[test]
fn back_edge_carrier_keeps_flags_across_inlined_call() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; test %ecx,%ecx; \
        1: call Lleaf; jz Lfar; add $1,%rdx; dec %rcx; jne 1b; add $7,%rdx; jmp 9f; \
        Lleaf: nop; ret; Lfar: jmp 9f; 9: xor %eax,%eax";
    let want = run(src, 10, Mode::Interp, Config::default(), None);
    for levers in [
        "fallsb,fallsb_back,callinl,nzcv_carrier,x64_flags_calls_off",
        "fallsb,fallsb_back,callinl,nzcv_carrier,x64_flags_calls_off,fault_flags",
    ] {
        for flags2 in [false, true] {
            let c = Config {
                flags2,
                statemap: flags2,
                ..Config::default().with_levers(levers).unwrap()
            };
            let got = run(src, 10, Mode::Jit, c, None);
            assert_eq!(got.0, want.0, "{levers} flags2={flags2}: exit");
            assert_eq!(got.1.gpr, want.1.gpr, "{levers} flags2={flags2}: gpr");
            let f = (got.1.rflags & 0x8d5, want.1.rflags & 0x8d5);
            assert_eq!(f.0, f.1, "{levers} flags2={flags2}: flags");
        }
    }
}
