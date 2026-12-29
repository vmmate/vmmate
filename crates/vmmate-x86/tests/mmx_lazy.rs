//! XPERF-MMXLAZY (`Config::mmx_lazy`): the FPU image of a thread stopped inside
//! translated MMX code is the one the eager path and the interpreter leave, read the way a
//! signal handler or another thread reads it (without syncing first): FSAVE, FXSAVE and the
//! i386 CONTEXT (FLOATING_SAVE_AREA and ExtendedRegisters). Two stops: a page fault in the
//! middle of an MMX run, and a suspend request from another thread (GetThreadContext: the run
//! loop's safe point, the other thread reading the parked thread's state). Then the state after
//! crate::x87::mmx_sync is the eager one. Its own test binary: the fault handler and the
//! safe-point hook are process-wide.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::btcpu::{I386_CONTEXT_SIZE, context_to_i386, ctx32};
use vmmate_x86::jit::{
    Config, JitThread, MMX_WARM_HEADS, MMXR_KEPT, MMXWB_DEFERRED, SAFE_POINT, SharedJit, fault, smc,
};
use vmmate_x86::state::reg;
use vmmate_x86::x87;
use vmmate_x86::{CpuState, Exit, Fault};

fn ps() -> u64 {
    smc::page_size()
}

/// Two pages: code and data on the first (read/write), the second never accessible.
fn map2() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own; then the second page's protection.
    unsafe {
        let m = libc::mmap(
            std::ptr::null_mut(),
            (2 * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(m, libc::MAP_FAILED);
        let t = m as u64 + ps();
        assert_eq!(
            libc::mprotect(t as *mut _, ps() as usize, libc::PROT_NONE),
            0
        );
        m as u64
    }
}

/// MM0..MM7 at the start: doubles of every kind (integer bit clear: the real indefinite; only
/// the integer bit: an infinity; a NaN significand; sign bit set or clear).
const START: [u64; 8] = [
    0x0001_0002_0003_0004,
    0x7fff_8000_0001_ffff,
    0x8000_0000_0000_0000,
    0xc000_0000_0000_0001,
    0x0102_0304_0506_0708,
    0xffff_ffff_ffff_ffff,
    0x8000_0000_0000_0800,
    0x1234_5678_9abc_def0,
];

fn mmx_state() -> CpuState {
    let mut cpu = CpuState::new();
    for (n, v) in START.iter().enumerate() {
        x87::mmx_set(&mut cpu, n as u8, *v);
    }
    cpu
}

/// What a reader of the stopped thread sees: FNSAVE, FXSAVE (64-bit layout) and the i386
/// CONTEXT's floating-point parts.
fn images(c: &CpuState) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut ctx = [0u8; I386_CONTEXT_SIZE];
    context_to_i386(c, &mut ctx);
    let mut fp = ctx[ctx32::FLOAT_SAVE..ctx32::FLOAT_SAVE + 108].to_vec();
    fp.extend_from_slice(&ctx[ctx32::EXTENDED..ctx32::EXTENDED + 512]);
    (
        x87::fsave_image(c).to_vec(),
        x87::fxsave_image(c, 16).to_vec(),
        fp,
    )
}

/// The images of MMX state as the SDM defines them (vol. 1 9.5.1): TOP 0, every register's
/// 80-bit value its MMn with sign and exponent all ones, so every tag "special".
fn check_mmx_images(c: &CpuState, what: &str) {
    let (fs, fx, ctx) = images(c);
    let reg = |n: usize| {
        let mut b = c.x87.exact_m[n].to_le_bytes().to_vec();
        b.extend_from_slice(&[0xff, 0xff]);
        b
    };
    assert_eq!(&fs[8..10], &[0xaa, 0xaa], "{what}: FNSAVE tag word");
    assert_eq!(fx[4], 0xff, "{what}: FXSAVE tags");
    for n in 0..8 {
        assert_eq!(
            fs[28 + 10 * n..38 + 10 * n],
            reg(n)[..],
            "{what}: FNSAVE R{n}"
        );
        assert_eq!(
            fx[32 + 16 * n..42 + 16 * n],
            reg(n)[..],
            "{what}: FXSAVE R{n}"
        );
        assert_eq!(
            ctx[28 + 10 * n..38 + 10 * n],
            reg(n)[..],
            "{what}: CONTEXT FloatSave R{n}"
        );
        let e = 108 + 32 + 16 * n;
        assert_eq!(
            ctx[e..e + 10],
            reg(n)[..],
            "{what}: CONTEXT ExtendedRegisters R{n}"
        );
    }
    assert_eq!(&ctx[8..10], &[0xaa, 0xaa], "{what}: CONTEXT TagWord");
}

/// NZCV-CARRIER with MMXWARM: MMX self-loops whose flags are live
/// across the back edge (ADC/SBB read the CF the iteration before left; the last producer a
/// DEC, SUB, CMP or ADD before a Jcc, or a DEC before a JMP) and whose first instruction
/// faults on the fourth iteration, entered through the warm head: the fault's flags,
/// registers, RIP and MMX images are the interpreter's, with the carrier on and off.
#[test]
fn fault_at_a_warm_head_with_live_flags_shows_the_loops_flags() {
    fault::install_guest_faults();
    const BODIES: &[&str] = &[
        "1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; lea 0x800(%rax),%rax; dec %ecx; jnz 1b",
        "1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; lea 0x800(%rax),%rax; sub $1,%ecx; jnz 1b",
        "1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; lea 0x800(%rax),%rax; inc %ebx; cmp %ebx,%ecx; jne 1b",
        "1: movq (%rax),%mm0; psubw %mm0,%mm1; sbb %esi,%edx; lea 0x800(%rax),%rax; add $-1,%ecx; jnz 1b",
        "1: movq (%rax),%mm0; paddw %mm0,%mm1; adc %edx,%edx; lea 0x800(%rax),%rax; dec %ecx; jmp 1b",
    ];
    const ARITH: u64 = 0x8d5;
    let warm = Config {
        mmx_lazy: true,
        mmx_warm: true,
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        statemap: true,
        ..Config::default()
    };
    let arms = [
        (
            "interp",
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
        ("jit", Config::default()),
        ("jit-warm", warm),
        (
            "jit-carrier",
            Config {
                nzcv_carrier: true,
                ..Config::default()
            },
        ),
        (
            "jit-carrier-warm",
            Config {
                nzcv_carrier: true,
                ..warm
            },
        ),
    ];
    for body in BODIES {
        let obj = vmmate_x86::testkit::assemble(&format!(
            ".globl _t\n_t:\n{}\n.globl _end\n_end:\nnop\n",
            body.replace("; ", "\n")
        ))
        .unwrap_or_else(|e| panic!("{body}: {e}"));
        let code = &obj.text[obj.sym("t")..obj.sym("end") + 1];
        let mut got = Vec::new();
        for (name, cfg) in arms {
            let m = map2();
            // SAFETY: the first page of our mapping
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
            let j = SharedJit::new(cfg);
            j.lock().add_exit(m + code.len() as u64);
            let mut th = JitThread::new(j.clone());
            let heads = MMX_WARM_HEADS.load(SeqCst);
            let mut cpu = mmx_state();
            cpu.rip = m;
            cpu.gpr[reg::RAX] = m + ps() - 3 * 0x800;
            cpu.gpr[reg::RCX] = 100;
            cpu.gpr[reg::RDX] = 0xc000_0001;
            cpu.gpr[reg::RSI] = 0x8000_0007;
            // (CF, ZF and SF set: the entry's flags differ from every iteration's)
            cpu.set_rflags(0x2 | 0x1 | 0x40 | 0x80);
            // SAFETY: the code lies in our mapping; page 1 faults as intended.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Fault(Fault::PageFault), "{body} [{name}]");
            assert_eq!(cpu.rip, m, "{body} [{name}]: the fault is the MOVQ load's");
            if cfg.mmx_warm {
                assert!(
                    MMX_WARM_HEADS.load(SeqCst) > heads,
                    "{body} [{name}]: no warm head: the case does not test what it says"
                );
            }
            got.push((
                name,
                cpu.rflags() & ARITH,
                cpu.gpr[reg::RCX],
                cpu.gpr[reg::RDX],
                images(&cpu),
            ));
            fault::forget_cpu(&mut cpu);
            drop((th, j));
            // SAFETY: our own mapping.
            unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
        }
        let (_, f0, c0, d0, i0) = &got[0];
        for (name, f, c, d, i) in &got[1..] {
            assert_eq!(
                (f, c, d),
                (f0, c0, d0),
                "{body} [{name}]: flags {f:#x}, rcx {c}, rdx {d:#x} (interp {f0:#x}, {c0}, {d0:#x})"
            );
            assert!(
                i == i0,
                "{body} [{name}]: the MMX images differ from the interpreter's"
            );
        }
    }
}

/// A page fault in the middle of an MMX run (after four writes, before a fifth): the
/// interpreter, the eager JIT and the lazy JIT stop with the same images; the lazy JIT's
/// doubles were stale (the test reaches the lazy path) and mmx_sync makes its state the eager
/// one.
#[test]
fn fault_in_an_mmx_run_shows_the_eager_image() {
    fault::install_guest_faults();
    // paddw %mm1,%mm0; psubw %mm2,%mm3; pmullw %mm4,%mm5; movq %mm6,%mm7; movq (%rax),%mm6
    // (faults); paddw %mm0,%mm7; nop
    let code: &[u8] = &[
        0x0f, 0xfd, 0xc1, 0x0f, 0xf9, 0xda, 0x0f, 0xd5, 0xec, 0x0f, 0x6f, 0xfe, 0x0f, 0x6f, 0x30,
        0x0f, 0xfd, 0xf8, 0x90,
    ];
    let mut got = Vec::new();
    for (name, interp_only, mmx_lazy, mmxv, mmxwb, mmxr) in [
        ("interp", true, false, false, false, false),
        ("jit", false, false, false, false, false),
        ("jit-mmxlazy", false, true, false, false, false),
        // OPT-X64 MMXV / MMXWB: the copies written through, and the writes before the fault
        // kept unstored until the MOVQ's flush
        ("jit-mmxv", false, true, true, false, false),
        ("jit-mmxwb", false, true, true, true, false),
        // (OPT-X64 MMXR: the fault finds the unstored values through the state record)
        ("jit-mmxr", false, true, true, true, true),
        ("jit-mmxwb-eager", false, false, true, true, false),
    ] {
        let m = map2();
        // SAFETY: the first page of our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
        let j = SharedJit::new(Config {
            interp_only,
            mmx_lazy,
            mmxv,
            mmxwb,
            mmxr,
            statemap: mmxr,
            ..Config::default()
        });
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let mut cpu = mmx_state();
        cpu.rip = m;
        cpu.gpr[reg::RAX] = m + ps();
        // SAFETY: the code lies in our mapping; page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}");
        assert_eq!(cpu.rip, m + 12, "{name}: the fault is the MOVQ load's");
        check_mmx_images(&cpu, name);
        if mmx_lazy {
            assert_ne!(cpu.x87.st_stale, 0, "{name}: no stale double");
            assert!(
                (0..8)
                    .any(|p| cpu.x87.st[p].to_bits()
                        != x87::mmx_double(cpu.x87.exact_m[p]).to_bits()),
                "{name}: every double written (the lazy path did not run)"
            );
        }
        let img = images(&cpu);
        x87::mmx_sync(&mut cpu);
        assert_eq!(cpu.x87.st_stale, 0, "{name}");
        assert_eq!(images(&cpu), img, "{name}: mmx_sync changed an image");
        got.push((name, img, x87_bits(&cpu.x87)));
        fault::forget_cpu(&mut cpu);
        drop((th, j));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
    }
    for (name, img, x) in &got[1..] {
        assert_eq!(
            *img, got[0].1,
            "{name}: images differ from the interpreter's"
        );
        assert_eq!(
            *x, got[0].2,
            "{name}: the synced x87 state differs from the interpreter's"
        );
    }
}

/// MMn as the i386 CONTEXT shows it (FloatSave and ExtendedRegisters, TOP 0), both checked
/// equal.
fn ctx_mm(c: &CpuState, n: usize) -> u64 {
    let mut ctx = [0u8; I386_CONTEXT_SIZE];
    context_to_i386(c, &mut ctx);
    let fs = ctx32::FLOAT_SAVE + 28 + 10 * n;
    let ex = ctx32::EXTENDED + 32 + 16 * n;
    let a = u64::from_le_bytes(ctx[fs..fs + 8].try_into().unwrap());
    let b = u64::from_le_bytes(ctx[ex..ex + 8].try_into().unwrap());
    assert_eq!(a, b, "CONTEXT FloatSave and ExtendedRegisters MM{n}");
    a
}

fn words(a: u64, b: u64, f: impl Fn(u16, u16) -> u16) -> u64 {
    (0..4).fold(0, |r, k| {
        let s = 16 * k;
        r | (f((a >> s) as u16, (b >> s) as u16) as u64) << s
    })
}

fn paddw(a: u64, b: u64) -> u64 {
    words(a, b, u16::wrapping_add)
}

fn psubw(a: u64, b: u64) -> u64 {
    words(a, b, u16::wrapping_sub)
}

/// A fault with MMXWB values still unstored. PADDW and PSUBW leave MM0 and
/// MM2 only in their copies; the MOVQ store to the inaccessible page flushes them before it
/// faults, so the exception context shows both new values (and the untouched MM1, MM3), in
/// every mode.
#[test]
fn fault_with_unstored_mmx_values_shows_them_in_the_context() {
    fault::install_guest_faults();
    // paddw %mm1,%mm0; psubw %mm3,%mm2; movq %mm0,(%rax) (faults); nop
    let code: &[u8] = &[0x0f, 0xfd, 0xc1, 0x0f, 0xf9, 0xd3, 0x0f, 0x7f, 0x00, 0x90];
    let mm0 = paddw(START[0], START[1]);
    let mm2 = psubw(START[2], START[3]);
    for (name, interp_only, mmx_lazy, mmxv, mmxwb, mmxr) in [
        ("interp", true, false, false, false, false),
        ("jit", false, false, false, false, false),
        ("jit-mmxv", false, true, true, false, false),
        ("jit-mmxwb", false, true, true, true, false),
        // (OPT-X64 MMXR: the MOVQ store faults with MM0 and MM2 still unstored; the state record
        // gives them)
        ("jit-mmxr", false, true, true, true, true),
        ("jit-mmxwb-eager", false, false, true, true, false),
    ] {
        let m = map2();
        // SAFETY: the first page of our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
        let j = SharedJit::new(Config {
            interp_only,
            mmx_lazy,
            mmxv,
            mmxwb,
            mmxr,
            statemap: mmxr,
            ..Config::default()
        });
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let mut cpu = mmx_state();
        cpu.rip = m;
        cpu.gpr[reg::RAX] = m + ps();
        let deferred = MMXWB_DEFERRED.load(SeqCst);
        let kept = MMXR_KEPT.load(SeqCst);
        // SAFETY: the code lies in our mapping; page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}");
        assert_eq!(cpu.rip, m + 6, "{name}: the fault is the MOVQ store's");
        if mmxr {
            assert!(
                MMXR_KEPT.load(SeqCst) > kept,
                "{name}: no value kept across the store (the MMXR path did not run)"
            );
        }
        if mmxwb {
            assert!(
                MMXWB_DEFERRED.load(SeqCst) > deferred,
                "{name}: no store deferred (the MMXWB path did not run)"
            );
        }
        for (n, want) in [(0, mm0), (1, START[1]), (2, mm2), (3, START[3])] {
            assert_eq!(cpu.x87.exact_m[n], want, "{name}: MM{n}");
            assert_eq!(ctx_mm(&cpu, n), want, "{name}: CONTEXT MM{n}");
        }
        check_mmx_images(&cpu, name);
        fault::forget_cpu(&mut cpu);
        drop((th, j));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
    }
}

/// Every field of the x87 state, the doubles as bits.
fn x87_bits(x: &x87::X87) -> ([u64; 8], u32, u32, [u64; 8], [u16; 8], u32, u32) {
    (
        x.st.map(f64::to_bits),
        x.top,
        x.tags,
        x.exact_m,
        x.exact_se,
        x.exact_mask,
        x.st_stale,
    )
}

/// The suspend tests share the safe-point hook and its statics: one at a time.
static SUSPEND: std::sync::Mutex<()> = std::sync::Mutex::new(());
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

/// [`SAFE_POINT`]: the suspended thread waits here, as in Wine's suspend handler, until the
/// test has read its context from the other thread.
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

/// NZCV-CARRIER with MMXWARM: a suspend at an MMX warm loop head
/// whose flags are live across the back edge (ADC reads the CF the iteration before left; an
/// ADD before the Jcc writes it): the parked CONTEXT's flags are the loop's last producer's
/// (`add $-1` of 0: SF and PF), with the carrier on and off.
#[test]
fn suspend_at_a_warm_head_with_live_flags_shows_the_loops_flags() {
    let _s = SUSPEND.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let obj = vmmate_x86::testkit::assemble(
        "_p:\n1: paddw %mm1,%mm0\npsubw %mm0,%mm2\npxor %mm2,%mm3\nadc %r14,%r15\nincq (%r12)\n\
         movzbl (%r13),%eax\nadd $-1,%eax\njnc 1b\n_e:\n",
    )
    .expect("assemble");
    let code = obj.func("p");
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let warm = Config {
        mmx_lazy: true,
        mmx_warm: true,
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        statemap: true,
        ..Config::default()
    };
    for (name, cfg) in [
        ("warm", warm),
        (
            "carrier-warm",
            Config {
                nzcv_carrier: true,
                ..warm
            },
        ),
    ] {
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let base = map2();
        // SAFETY: the first page of our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len()) };
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(base + code.len() as u64);
        let warm0 = MMX_WARM_HEADS.load(SeqCst);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(mmx_state());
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
        wait_for("two laps of the loop", || unsafe {
            std::ptr::read_volatile(laps as *const u64) >= 2
        });
        let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &*cpu };
        assert!(
            parked.rip == base,
            "{name}: parked at {:#x}, not the loop head {base:#x}",
            parked.rip
        );
        assert_eq!(
            parked.rflags() & 0x8d5,
            0x84,
            "{name}: the parked flags are not the loop's ADD's"
        );
        check_mmx_images(parked, name);
        // SAFETY: the stop byte the guest loop reads; written while the thread waits.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, _cpu) = t.join().expect("the thread");
        assert!(
            MMX_WARM_HEADS.load(SeqCst) > warm0,
            "{name}: no warm loop head (MMXWARM did not run)"
        );
        assert_eq!(e, Exit::Boundary(base + code.len() as u64), "{name}");
        drop(j);
        // SAFETY: our own mapping and boxes, which nothing uses any more (the thread ended).
        unsafe {
            libc::munmap(base as *mut _, (2 * ps()) as usize);
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
    }
    SAFE_POINT.store(0, SeqCst);
}

/// GetThreadContext from another thread while the thread loops in MMX code: a suspend request
/// (`CpuState::pending`) stops it at its next block entry, where it waits in the safe-point
/// hook; the requesting thread reads its CONTEXT, FNSAVE and FXSAVE images from its live state
/// (stale doubles included, with the switch) and finds MMX state's images; the thread then
/// leaves the loop and ends with them too, and mmx_sync's doubles are mmx_double's. The
/// request goes out only once the loop has run twice (its counter): a request that reached the
/// thread before its first MMX instruction would find the start's x87 state, empty tags, which
/// is right but not this test's case (a slow first translation under load did that).
#[test]
fn get_context_from_another_thread_during_an_mmx_loop() {
    let _s = SUSPEND.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    // 1: incq (%r12); paddw %mm1,%mm0; psubw %mm0,%mm2; pxor %mm2,%mm3; cmpb $0,(%r13); je 1b;
    // nop
    let gpr_first: &[u8] = &[
        0x49, 0xff, 0x04, 0x24, 0x0f, 0xfd, 0xc1, 0x0f, 0xf9, 0xd0, 0x0f, 0xef, 0xda, 0x41, 0x80,
        0x7d, 0x00, 0x00, 0x74, 0xec, 0x90,
    ];
    // (OPT-X64 MMXWARM: the same loop starting with its MMX run, whose back edge branches past
    // the run's prologue to a suspend check of its own)
    // 1: paddw %mm1,%mm0; psubw %mm0,%mm2; pxor %mm2,%mm3; incq (%r12); cmpb $0,(%r13); je 1b;
    // nop
    let mmx_first: &[u8] = &[
        0x0f, 0xfd, 0xc1, 0x0f, 0xf9, 0xd0, 0x0f, 0xef, 0xda, 0x49, 0xff, 0x04, 0x24, 0x41, 0x80,
        0x7d, 0x00, 0x00, 0x74, 0xec, 0x90,
    ];
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    // (OPT-X64 MMXV / MMXWB: the loop's copies, unstored ones included, stored before the
    // block entry's safe point)
    for (code, mmx_lazy, mmxv, mmxwb, mmx_warm, mmxr) in [
        (gpr_first, false, false, false, false, false),
        (gpr_first, true, false, false, false, false),
        (gpr_first, true, true, false, false, false),
        (gpr_first, true, true, true, false, false),
        (gpr_first, true, true, true, false, true),
        (gpr_first, false, true, true, false, false),
        (mmx_first, false, false, false, false, false),
        (mmx_first, true, false, false, true, false),
        (mmx_first, false, false, false, true, false),
        (mmx_first, true, true, true, true, false),
        (mmx_first, true, true, true, true, true),
    ] {
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        // (the code on a page of its own, which the JIT may write-protect; the stop byte on the
        // heap)
        let base = map2();
        // SAFETY: the first page of our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len()) };
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(Config {
            mmx_lazy,
            mmxv,
            mmxwb,
            mmx_warm,
            mmxr,
            statemap: mmxr,
            ..Config::default()
        });
        j.lock().add_exit(base + code.len() as u64);
        let warm0 = MMX_WARM_HEADS.load(SeqCst);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(mmx_state());
                cpu.rip = base;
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
        wait_for("two laps of the loop", || unsafe {
            std::ptr::read_volatile(laps as *const u64) >= 2
        });
        let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in `park` and touches nothing until RESUME.
        let parked = unsafe { &*cpu };
        let what = format!(
            "parked, mmx_lazy {mmx_lazy} mmxv {mmxv} mmxwb {mmxwb} warm {mmx_warm} mmxr {mmxr} mmx_first {}",
            code[0] == 0x0f
        );
        check_mmx_images(parked, &what);
        // (the values themselves, after the laps the counter shows; each lap
        // is mm0 += mm1, mm2 -= mm0, mm3 ^= mm2)
        // SAFETY: the counter; the parked thread writes nothing until RESUME.
        let n = unsafe { std::ptr::read_volatile(laps as *const u64) };
        let mut want = START;
        for _ in 0..n {
            want[0] = paddw(want[0], want[1]);
            want[2] = psubw(want[2], want[0]);
            want[3] ^= want[2];
        }
        for (k, &w) in want.iter().enumerate().take(4) {
            assert_eq!(parked.x87.exact_m[k], w, "{what}: MM{k} after {n} laps");
            assert_eq!(ctx_mm(parked, k), w, "{what}: CONTEXT MM{k} after {n} laps");
        }
        if mmx_lazy {
            assert_ne!(parked.x87.st_stale, 0, "{what}: no stale double");
        }
        // SAFETY: the stop byte the guest loop reads; written while the thread waits.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, mut cpu) = t.join().expect("the thread");
        if mmx_warm && code[0] == 0x0f {
            assert!(
                MMX_WARM_HEADS.load(SeqCst) > warm0,
                "no warm loop head (MMXWARM did not run)"
            );
        }
        assert_eq!(e, Exit::Boundary(base + code.len() as u64), "{what}");
        let what = format!(
            "ended, mmx_lazy {mmx_lazy} mmxv {mmxv} mmxwb {mmxwb} warm {mmx_warm} mmxr {mmxr} mmx_first {}",
            code[0] == 0x0f
        );
        check_mmx_images(&cpu, &what);
        x87::mmx_sync(&mut cpu);
        for p in 0..8 {
            assert_eq!(
                cpu.x87.st[p].to_bits(),
                x87::mmx_double(cpu.x87.exact_m[p]).to_bits(),
                "{what}: R{p}'s double"
            );
        }
        drop(j);
        // SAFETY: our own mapping and box, which nothing uses any more (the thread ended).
        unsafe {
            libc::munmap(base as *mut _, (2 * ps()) as usize);
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
    }
    SAFE_POINT.store(0, SeqCst);
}
