//! OPT-X64 MMX levers under the engine's own configuration
//! (`x64_config`: every switch the engine reads from its environment, the MMX levers on with
//! the NZCV carrier, STATEMAP, FLAGS2, YWB and the rest), against the interpreter: MMX runs
//! with unstored values across loads, stores and raising forms, warm self-loops whose flags
//! are live across the back edge, and a fault and a suspend at an MMX self-loop's head with
//! LOOPSTEADY's steady copy (which owns the back edge: MMXWARM stands down) and without it
//! (`VMMATE_X86_LOOPSTEADY=0`: the warm head).

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    Config, JitThread, LOOP_STEADY, MMX_LOOP_HEADS, MMX_STEADY_HEADS, MMX_WARM_HEADS, SAFE_POINT,
    SharedJit, fault, smc,
};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{CpuState, Exit, Fault, Mode, x87};

const BODIES: &[&str] = &[
    "paddw %mm0,%mm0; psubw %mm0,%mm1; pmullw %mm1,%mm1; movq %mm1,0x80(%rdi)",
    "paddw %mm1,%mm0; psubw %mm3,%mm2; paddb %mm5,%mm4; pxor %mm7,%mm6; paddw %mm0,%mm1; \\
     movq 0x40(%rsi),%mm3; movq %mm1,0x80(%rdi); add 0x48(%rsi),%rax; mov %rax,0x90(%rdi); \\
     movq %mm2,0x88(%rdi); movq %mm4,0x98(%rdi); movq %mm6,0xa0(%rdi)",
    "paddw %mm1,%mm0; movaps 0x40(%rsi),%xmm1; psubw %mm0,%mm2; addps %xmm1,%xmm1; \\
     movq %mm2,0x80(%rdi)",
    "paddw %mm1,%mm0; mov $7,%ecx; xor %edx,%edx; mov $100,%eax; div %ecx; test %eax,%eax; \\
     psubw %mm0,%mm2; movq %mm2,0x80(%rdi)",
    "mov %rsi,%r8; mov %rdi,%rcx; mov $8,%r9; mov $16,%r10; mov $24,%rax; mov $8,%rdx; \\
     mov $6,%r11d; 1: movq (%r8),%mm0; movq (%r8,%r9),%mm1; pavgb (%r8,%r10),%mm0; \\
     pavgb (%r8,%rax),%mm1; leaq (%r8,%r9,2),%r8; movq %mm0,(%rcx); movq %mm1,(%rcx,%rdx); \\
     leaq (%rcx,%rdx,2),%rcx; subl $2,%r11d; jg 1b",
    "mov %rsi,%rax; mov $5,%ecx; stc; 1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; \\
     lea 8(%rax),%rax; add $-1,%ecx; jnz 1b; movq %mm1,0x80(%rdi); adc %edx,%ebx",
    "mov %rsi,%rax; mov $5,%ecx; 1: movq (%rax),%mm0; psubw %mm0,%mm1; sbb %ebx,%edx; \\
     lea 8(%rax),%rax; sub $1,%ecx; ja 1b; movq %mm1,0x80(%rdi); setc %bl",
    "mov $6,%ecx; 1: paddw %mm1,%mm0; test $1,%ecx; jz 2f; psubw %mm0,%mm2; \\
     movq 0x40(%rsi),%mm5; movq %mm2,0x80(%rdi); 2: pxor %mm0,%mm3; movq 0x48(%rsi),%mm4; \\
     paddw %mm4,%mm3; dec %ecx; jnz 1b; movq %mm3,0x88(%rdi); movq %mm2,0x90(%rdi)",
    "paddw %mm1,%mm0; call 3f; psubw %mm0,%mm2; movq %mm2,0x80(%rdi); jmp 4f; \\
     3: paddw %mm0,%mm1; movq 0x40(%rsi),%mm3; pxor %mm3,%mm1; movq %mm1,0x88(%rdi); ret; \\
     4: paddw %mm1,%mm2; movq %mm5,0x90(%rdi)",
    "paddw %mm1,%mm0; movq %mm0,%mm7; fnsave 0x300(%rdi); frstor 0x300(%rdi); \\
     paddw %mm7,%mm0; fxsave 0x400(%rdi); fxrstor 0x400(%rdi); psubw %mm0,%mm7; emms; \\
     fldl 0x40(%rsi); fstpl 0x80(%rdi)",
];

/// Each body under the interpreter and under the engine's configuration: the same state
/// and memory.
#[test]
fn mmx_bodies_under_the_engine_config_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = vmmate_xtajit::x64_config();
    let mut failures = Vec::new();
    for body in BODIES {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .unwrap_or_else(|e| panic!("{body}: {e}"));
        for seed in 1..=3u64 {
            let mut rng = Rng(seed * 0x9e37_79b9);
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name: "mmx",
                code: obj.func("p"),
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, cfg).expect("interp");
            let mut got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
            got.0.mxcsr = (got.0.mxcsr & !0x3f) | (want.0.mxcsr & 0x3f);
            let d = testkit::diff(&want, &got, fl::ARITH);
            if !d.is_empty() {
                failures.push(format!("{body} seed {seed}:\n{d}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The engine's x64 Config with the carrier on (its i386 default, x64's
/// VMMATE_X86_NZCV_CARRIER=1), the same with MMXLOOP off (a steady copy whose head assumes no MMX
/// copy), and with LOOPSTEADY off (MMXWARM's loops).
fn engine_configs() -> [(&'static str, Config); 3] {
    let c = Config {
        nzcv_carrier: true,
        ..vmmate_xtajit::x64_config()
    };
    assert!(
        c.loop_steady && c.mmx_warm,
        "the engine's Config runs LOOPSTEADY and MMXWARM: {c:?}"
    );
    [
        ("engine", c),
        (
            "engine-nommxloop",
            Config {
                mmx_loop: false,
                ..c
            },
        ),
        (
            "engine-nosteady",
            Config {
                loop_steady: false,
                ..c
            },
        ),
    ]
}

/// Which lever took the loop: the steady copy with no warm head, or the warm head (with
/// `Config::mmx_loop`, either keeping the MMX copies).
fn check_lever(name: &str, cfg: &Config, steady0: u64, (heads0, loops0, sheads0): (u64, u64, u64)) {
    let (steady, heads) = (
        LOOP_STEADY.load(SeqCst) > steady0,
        MMX_WARM_HEADS.load(SeqCst) > heads0,
    );
    let loops = MMX_LOOP_HEADS.load(SeqCst) > loops0;
    // (Config::mmx_loop: the steady copy's head keeps the MMX copies its back edge held)
    let sheads = MMX_STEADY_HEADS.load(SeqCst) > sheads0;
    assert_eq!(
        sheads,
        cfg.loop_steady && cfg.mmx_loop,
        "{name}: MMX copies at the steady copy's head {sheads}"
    );
    assert!(
        !loops || heads && cfg.mmx_loop,
        "{name}: MMXLOOP head {loops}, warm head {heads}"
    );
    if cfg.mmx_loop && !cfg.loop_steady {
        assert!(loops, "{name}: no MMXLOOP head");
    }
    if cfg.loop_steady {
        assert!(
            steady && !heads,
            "{name}: steady copy {steady}, warm head {heads}"
        );
    } else {
        assert!(
            !steady && heads,
            "{name}: steady copy {steady}, warm head {heads}"
        );
    }
}

/// A fault at an MMX self-loop's head whose flags are live across the back edge
/// (the NZCV carrier's record form), in LOOPSTEADY's copy and at MMXWARM's warm
/// head: the engine's configuration reports the interpreter's flags, registers and MMX values.
#[test]
fn fault_at_a_warm_head_under_the_engine_config() {
    fault_in_an_mmx_loop(
        "1: movq (%rax),%mm0; psubw %mm0,%mm1; sbb %esi,%edx; lea 0x800(%rax),%rax; \\
         add $-1,%ecx; jnz 1b",
        true,
    );
}

/// A fault inside the steady copy's body after its MMX writes (the steady copy
/// keeping MMX copies): the engine's configuration reports the interpreter's MMX values.
#[test]
fn fault_after_mmx_writes_in_a_steady_copy_under_the_engine_config() {
    fault_in_an_mmx_loop(
        "1: paddw %mm1,%mm0; psubw %mm0,%mm2; movq (%rax),%mm3; paddw %mm3,%mm1; \\
         sbb %esi,%edx; lea 0x800(%rax),%rax; add $-1,%ecx; jnz 1b",
        false,
    );
}

/// `body`, an MMX self-loop walking RAX by 0x800 into an inaccessible page, faults there under
/// the interpreter and each engine configuration (at the loop's first instruction when
/// `at_head`), with the interpreter's flags, RIP, RCX, RDX and MMX values.
fn fault_in_an_mmx_loop(body: &str, at_head: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let ps = smc::page_size();
    let obj = testkit::assemble(&format!("_p:\n{}\n_e:\nnop\n", body.replace("; ", "\n")))
        .unwrap_or_else(|e| panic!("{body}: {e}"));
    let code = obj.func("p");
    let mut got = Vec::new();
    let [engine, nomloop, nosteady] = engine_configs();
    for (name, cfg) in [
        (
            "interp",
            Config {
                interp_only: true,
                ..vmmate_xtajit::x64_config()
            },
        ),
        engine,
        nomloop,
        nosteady,
    ] {
        // SAFETY: a fresh anonymous mapping of our own; its second page made inaccessible.
        let m = unsafe {
            let m = libc::mmap(
                std::ptr::null_mut(),
                (2 * ps) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(m, libc::MAP_FAILED);
            assert_eq!(
                libc::mprotect((m as u64 + ps) as *mut _, ps as usize, libc::PROT_NONE),
                0
            );
            std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len());
            m as u64
        };
        let j = SharedJit::new(cfg);
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let (steady0, heads0) = (
            LOOP_STEADY.load(SeqCst),
            (
                MMX_WARM_HEADS.load(SeqCst),
                MMX_LOOP_HEADS.load(SeqCst),
                MMX_STEADY_HEADS.load(SeqCst),
            ),
        );
        let mut cpu = CpuState::new();
        for n in 0..8u8 {
            x87::mmx_set(
                &mut cpu,
                n,
                0x0102_0304_0506_0708u64.wrapping_mul(n as u64 + 3),
            );
        }
        cpu.rip = m;
        cpu.gpr[reg::RAX] = m + ps - 3 * 0x800;
        cpu.gpr[reg::RCX] = 100;
        cpu.gpr[reg::RDX] = 0xc000_0001;
        cpu.gpr[reg::RSI] = 0x8000_0007;
        cpu.set_rflags(0x2 | 0x1 | 0x40 | 0x80);
        // SAFETY: the code lies in our mapping; page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}");
        if at_head {
            assert_eq!(cpu.rip, m, "{name}: the fault is the MOVQ load's");
        }
        if name != "interp" {
            check_lever(name, &cfg, steady0, heads0);
        }
        x87::mmx_sync(&mut cpu);
        got.push((
            cpu.rip - m,
            cpu.rflags() & 0x8d5,
            cpu.gpr[reg::RCX],
            cpu.gpr[reg::RDX],
            cpu.x87.exact_m,
        ));
        fault::forget_cpu(&mut cpu);
        drop((th, j));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, (2 * ps) as usize) };
    }
    for (k, name) in ["engine", "engine-nommxloop", "engine-nosteady"]
        .iter()
        .enumerate()
    {
        assert_eq!(
            got[k + 1],
            got[0],
            "{name} vs interp: (rip, flags, rcx, rdx, mm)"
        );
    }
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
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// [`SAFE_POINT`]: the suspended thread waits here until the test has read its state.
extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    if cpu as usize == PARK_CPU.load(SeqCst) && !PARKED.swap(true, SeqCst) {
        let t0 = Instant::now();
        while !RESUME.load(SeqCst) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    0
}

/// MM0..MM3 after `laps` iterations of the suspend loop's MMX part (PADDW, PSUBW, PXOR).
fn mmx_after(start: [u64; 4], laps: u64) -> [u64; 4] {
    let words = |f: fn(u16, u16) -> u16, a: u64, b: u64| {
        (0..4).fold(0u64, |r, k| {
            r | (f((a >> (16 * k)) as u16, (b >> (16 * k)) as u16) as u64) << (16 * k)
        })
    };
    let mut m = start;
    for _ in 0..laps {
        m[0] = words(u16::wrapping_add, m[0], m[1]);
        m[2] = words(u16::wrapping_sub, m[2], m[0]);
        m[3] ^= m[2];
    }
    m
}

/// A suspend request while an MMX self-loop whose flags are live across its back edge runs
/// (ADC reads the CF the iteration before left), in LOOPSTEADY's copy and at MMXWARM's warm
/// head under the engine's configuration: the thread parks at the loop's head with the flags of
/// the loop's last producer (`add $-1` of 0: SF and PF) and the MMX values of the iterations
/// it ran.
#[test]
fn suspend_in_an_mmx_self_loop_under_the_engine_config() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = testkit::assemble(
        "_p:\n1: paddw %mm1,%mm0\npsubw %mm0,%mm2\npxor %mm2,%mm3\nadc %r14,%r15\nincq (%r12)\n\
         movzbl (%r13),%eax\nadd $-1,%eax\njnc 1b\n_e:\n",
    )
    .expect("assemble");
    let code = obj.func("p");
    let start = [
        0x0001_0002_0003_0004u64,
        0x7fff_8000_0001_ffff,
        0x8000_0000_0000_0800,
        0x1234_5678_9abc_def0,
    ];
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    for (name, cfg) in engine_configs() {
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let ps = smc::page_size();
        // SAFETY: a fresh anonymous mapping of our own.
        let base = unsafe {
            let m = libc::mmap(
                std::ptr::null_mut(),
                ps as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(m, libc::MAP_FAILED);
            std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len());
            m as u64
        };
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(base + code.len() as u64);
        let (steady0, heads0) = (
            LOOP_STEADY.load(SeqCst),
            (
                MMX_WARM_HEADS.load(SeqCst),
                MMX_LOOP_HEADS.load(SeqCst),
                MMX_STEADY_HEADS.load(SeqCst),
            ),
        );
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(CpuState::new());
                for (n, v) in start.iter().enumerate() {
                    x87::mmx_set(&mut cpu, n as u8, *v);
                }
                cpu.rip = base;
                cpu.gpr[13] = stop;
                cpu.gpr[12] = laps;
                cpu.set_rflags(0x2 | 0x1 | 0x40);
                PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
                // SAFETY: the code and the stop byte are the test's, alive until the join.
                let e = unsafe { th.run(&mut cpu) };
                fault::forget_cpu(&mut *cpu);
                (e, cpu)
            })
        };
        wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
        // SAFETY: the loop's counter (boxed above, freed after the join), written by the guest.
        wait_for("three laps of the loop", || unsafe {
            std::ptr::read_volatile(laps as *const u64) >= 3
        });
        let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &*cpu };
        assert_eq!(parked.rip, base, "{name}: parked away from the loop head");
        assert_eq!(
            parked.rflags() & 0x8d5,
            0x84,
            "{name}: the parked flags are not the loop's ADD's"
        );
        // SAFETY: the counter; the guest is parked.
        let n = unsafe { std::ptr::read_volatile(laps as *const u64) };
        assert_eq!(
            parked.x87.exact_m[..4],
            mmx_after(start, n)[..],
            "{name}: MM0..MM3 after {n} laps"
        );
        // SAFETY: the stop byte the guest loop reads; written while the thread waits.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, _cpu) = t.join().expect("the thread");
        assert_eq!(e, Exit::Boundary(base + code.len() as u64), "{name}");
        check_lever(name, &cfg, steady0, heads0);
        drop(j);
        // SAFETY: our own mapping and boxes, which nothing uses any more (the thread ended).
        unsafe {
            libc::munmap(base as *mut _, ps as usize);
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
    }
    SAFE_POINT.store(0, SeqCst);
}
