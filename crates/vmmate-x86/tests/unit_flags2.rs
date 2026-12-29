//! OPT-X64 Slice 1: x64 function units with FLAGS2 (`Config::unit_flags2`),
//! 1-block self-loop refusal (`Refuse::Single`), and back-edge heat gate (`Config::unit_heat`).
//!
//! Own test binary: shares process-wide counters (`UNITS_PUBLISHED`, `LOOP_STEADY`,
//! `UNIT_HEAT_WAITS`, `SAFE_POINT`).

use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    self, Config, JitThread, LOOP_STEADY, SAFE_POINT, SharedJit, UNIT_CAP_DEFAULT,
    UNIT_HEAT_DEFAULT, fault, smc, unitrt,
};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

const ARITH: u64 = fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF;
const CHECK_FLAGS: u64 = ARITH | fl::DF;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    testkit::lock()
}

fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("assemble failed: {e}\n{src}"))
}

fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: fresh inaccessible anonymous mapping for fault injection.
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

/// Does AArch64 word `w` write FOP (`x13`) via MOVZ/MOVN or MOV (ORR)?
fn writes_fop(w: u32) -> bool {
    w & 0x1f == 13 && (w & 0x1f80_0000 == 0x1280_0000 || w & 0x1f20_0000 == 0x0a00_0000)
}

fn unit_cfg(unit_flags2: bool, carrier: bool) -> Config {
    let mut c = Config::default()
        .with_levers("every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flagx,ywb,rmw_pend,narrow,loop_steady,unit")
        .expect("levers");
    c.unit_cap = UNIT_CAP_DEFAULT;
    c.unit_flags2 = unit_flags2;
    c.nzcv_carrier = carrier;
    c
}

fn write_code_window(code: &[u8]) -> testkit::Window {
    let w = testkit::window();
    // SAFETY: testkit::lock held by callers; ensure w.code is writable if SMC protected it.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    w
}

fn run_code(
    code: &[u8],
    mode: Mode,
    cfg: Config,
    init: impl FnOnce(&mut CpuState, u64),
    extra_exit: Option<u64>,
) -> (Exit, Snap, u64, Vec<u8>) {
    let w = write_code_window(code);
    let mut data = vec![0u8; 0x10000];
    for (k, b) in data.iter_mut().enumerate() {
        *b = ((k * 13 + 7) & 0xff) as u8;
    }
    // SAFETY: testkit::lock held by callers.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut c = CpuState::new();
    c.rip = w.code;
    c.gpr[4] = w.data + 0x8000; // RSP
    c.gpr[5] = w.data + 0x4000; // RBP
    c.gpr[3] = w.data + 0x1000; // RBX
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    init(&mut c, w.data);
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    if let Some(ex) = extra_exit {
        emu.add_exit(ex);
    }
    // SAFETY: guest code accesses only testkit window + bad_page.
    let exit = unsafe { emu.run(&mut c) };
    // SAFETY: window data is readable.
    let out = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    (exit, Snap::from_cpu(&c), c.rip, out)
}

fn words_of(code: &[u8], cfg: Config) -> Vec<u32> {
    let w = write_code_window(code);
    jit::block_words(cfg, w.code).expect("translate")
}

/// Fake PE32+ image at a 64 KiB boundary (as tests/unit_hot.rs), read-only.
fn fake_pe_image(chunks: &[(u64, &[u8])], stamp: u32, size: u64) -> u64 {
    // SAFETY: fresh anonymous mapping.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (size + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside our mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, (size - 0x1000) as usize);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = stamp;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = size as u32;
        for (rva, bytes) in chunks {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    let prot_rc =
        // SAFETY: mprotect our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, size as usize, libc::PROT_READ) };
    assert_eq!(prot_rc, 0);
    base
}

/// Refuse::Single: a 1-block self-loop with `unit_cap > 0` must NOT become a 1-block unit;
/// it stays a tier-1 LOOPSTEADY / ycache_loop block (matching unit_cap=0 word count).
#[test]
fn single_block_self_loop_stays_tier1_with_steady_and_ycache() {
    let _g = setup();
    // Counter self-loop (LOOPSTEADY target)
    let counter_obj =
        assemble("1: mov 8(%rbp,%rcx,4),%edx; add %edx,%eax; sub $1,%ecx; jnz 1b; nop");
    let counter = &counter_obj.text[counter_obj.sym("p")..counter_obj.sym("e")];
    // AVX2 self-loop (ycache_loop target: a counted loop of 256-bit adds)
    let avx_obj = assemble(
        "1: vmovdqu (%rbx,%rcx,8),%ymm0; vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm0,%ymm0; vmovdqu %ymm0,(%rbx,%rcx,8); sub $1,%ecx; jg 1b; nop",
    );
    let avx = &avx_obj.text[avx_obj.sym("p")..avx_obj.sym("e")];

    for carrier in [false, true] {
        let mut c_off = unit_cfg(true, carrier);
        c_off.unit_cap = 0;
        let c_on = unit_cfg(true, carrier);

        let w_off = words_of(counter, c_off);
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let s0 = LOOP_STEADY.load(Relaxed);
        let w_on = words_of(counter, c_on);
        assert_eq!(
            w_on.len(),
            w_off.len(),
            "counter self-loop (carrier={carrier}): unit_cap>0 must keep LOOPSTEADY block words"
        );
        assert!(
            LOOP_STEADY.load(Relaxed) > s0,
            "counter self-loop (carrier={carrier}): LOOP_STEADY must fire with unit_cap>0"
        );
        // Also verify execution produces 0 units published
        let (exit, _, _, _) = run_code(
            counter,
            Mode::Jit,
            c_on,
            |cpu, _| {
                cpu.gpr[0] = 0;
                cpu.gpr[1] = 8;
            },
            None,
        );
        assert!(matches!(exit, Exit::Boundary(_)));
        assert_eq!(
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            u0,
            "counter self-loop must not publish a 1-block unit"
        );

        let avx_off = words_of(avx, c_off);
        let avx_on = words_of(avx, c_on);
        assert_eq!(
            avx_on.len(),
            avx_off.len(),
            "AVX2 self-loop (carrier={carrier}): unit_cap>0 must keep ycache_loop block words"
        );
    }
}

/// unit_flags2: multi-block hot loops (a two-latch loop with a load+test+jne head and a
/// multi-branch diamond loop with ALU+load pairs) form units, match the interpreter, and drop
/// eager FOP writes & host words.
#[test]
fn unit_flags2_drops_record_words_on_hot_loop_shapes() {
    let _g = setup();

    // Shape A: multi-block two-latch loop (head load+test+jne -> 14i ALU+load path ->
    // two dec+jge latches + second path).
    let shape3 = assemble(
        "Lhead: movzwl (%r10,%rax,2),%edx; \
         movzbl (%r11,%rax),%ebx; \
         test %edx,%edx; \
         jne Lpath; \
         movzbl (%r8,%rdx),%r9d; \
         add %ebx,%ecx; \
         dec %eax; \
         jge Lhead; \
         jmp Ldone; \
         Lpath: movzbl 1(%r8,%rdx),%r9d; \
         xor $1,%ebx; \
         add %r9d,%ecx; \
         sub %edx,%ebx; \
         movzbl (%r11,%rax),%r9d; \
         add %r9d,%ecx; \
         xor %ebx,%r9d; \
         movzbl 2(%r8,%rdx),%esi; \
         add %esi,%ecx; \
         cmp $1,%edx; \
         jg Lpath2; \
         movzbl (%r8,%rdx),%r9d; \
         dec %eax; \
         jge Lhead; \
         jmp Ldone; \
         Lpath2: add $3,%ecx; \
         sub $1,%edx; \
         movzbl (%r11,%rax),%r9d; \
         add %r9d,%ecx; \
         dec %eax; \
         jge Lhead; \
         Ldone: nop",
    );
    let code3 = &shape3.text[shape3.sym("p")..shape3.sym("e")];

    // Shape B: multi-branch diamond/chain inside a loop with ALU+load pairs.
    let shape10 = assemble(
        "L0: mov (%r8,%rcx,4),%edx; \
         cmp $100,%edx; \
         jge Lhi; \
         add $7,%edx; \
         mov (%r10,%rcx,4),%esi; \
         sub %esi,%edx; \
         mov (%r11,%rcx,4),%edi; \
         xor %edi,%edx; \
         add %edx,%eax; \
         jmp Ljoin; \
         Lhi: sub $3,%edx; \
         mov (%r11,%rcx,4),%esi; \
         add %esi,%edx; \
         mov (%r10,%rcx,4),%edi; \
         and $0xff,%edx; \
         add %edx,%eax; \
         Ljoin: sub $1,%ecx; \
         jnz L0; \
         nop",
    );
    let code10 = &shape10.text[shape10.sym("p")..shape10.sym("e")];

    for (name, code, init_fn) in [
        (
            "shape3_two_latch_loop",
            code3,
            (|cpu: &mut CpuState, d: u64| {
                cpu.gpr[0] = 20; // RAX loop counter
                cpu.gpr[1] = 0; // RCX accumulator
                cpu.gpr[8] = d + 0x200;
                cpu.gpr[10] = d + 0x400;
                cpu.gpr[11] = d + 0x600;
            }) as fn(&mut CpuState, u64),
        ),
        (
            "shape10_diamond_loop",
            code10,
            (|cpu: &mut CpuState, d: u64| {
                cpu.gpr[0] = 0;
                cpu.gpr[1] = 24;
                cpu.gpr[8] = d + 0x200;
                cpu.gpr[10] = d + 0x400;
                cpu.gpr[11] = d + 0x600;
            }) as fn(&mut CpuState, u64),
        ),
    ] {
        let want = run_code(code, Mode::Interp, Config::default(), init_fn, None);
        assert!(matches!(want.0, Exit::Boundary(_)), "{name}: interp");
        for carrier in [false, true] {
            let cfg_no_f2 = unit_cfg(false, carrier);
            let cfg_f2 = unit_cfg(true, carrier);
            let w_no_f2 = words_of(code, cfg_no_f2);
            let w_f2 = words_of(code, cfg_f2);
            let fop_no_f2 = w_no_f2.iter().filter(|&&w| writes_fop(w)).count();
            let fop_f2 = w_f2.iter().filter(|&&w| writes_fop(w)).count();
            eprintln!(
                "{name} (carrier={carrier}): words {} -> {}, FOP writes {} -> {}",
                w_no_f2.len(),
                w_f2.len(),
                fop_no_f2,
                fop_f2
            );
            assert!(
                w_f2.len() < w_no_f2.len(),
                "{name} (carrier={carrier}): unit_flags2 must shrink unit words ({} -> {})",
                w_no_f2.len(),
                w_f2.len()
            );
            assert!(
                fop_f2 < fop_no_f2,
                "{name} (carrier={carrier}): unit_flags2 must eliminate eager FOP writes ({fop_no_f2} -> {fop_f2})"
            );

            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let got = run_code(code, Mode::Jit, cfg_f2, init_fn, None);
            assert_eq!(got.0, want.0, "{name} (carrier={carrier}): exit");
            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "{name} (carrier={carrier}): unit must publish"
            );
            let diff = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
            assert!(diff.is_empty(), "{name} (carrier={carrier}): {diff}");
            assert_eq!(
                got.1.rflags & CHECK_FLAGS,
                want.1.rflags & CHECK_FLAGS,
                "{name} (carrier={carrier}): rflags"
            );
        }
    }
}

/// Exactness across unit joins: different producer kinds (ADD vs SUB vs LOGIC) merging at a
/// live join, a dead join, and RMWPEND (including back-to-back dec [mem] using FOP/FS2)
/// reaching both live and dead joins.
#[test]
fn unit_flags2_exact_flags_across_joins_and_rmwpend() {
    let _g = setup();

    // Case A: two diamond arms producing ADD vs SUB merging at a live join that reads every flag
    // via LAHF + SETO + ADC; run both arm outcomes and verify every RFLAGS bit.
    let diff_kinds = assemble(
        "L0: test $1,%ecx; \
         jnz Lsub; \
         add %r8,%rax; \
         mov (%rbx),%r9; \
         jmp Ljoin; \
         Lsub: sub %r8,%rax; \
         mov 8(%rbx),%r9; \
         Ljoin: seto %dl; \
         adc %r9,%rsi; \
         sub $1,%ecx; \
         jnz L0; \
         nop",
    );
    let code_diff = &diff_kinds.text[diff_kinds.sym("p")..diff_kinds.sym("e")];

    // Case B: dead join (next op overwrites every arithmetic flag without faulting) + RMWPEND
    // back-to-back dec [mem] (2nd record sits in FOP/FS2) reaching a dead join and a live join.
    let rmw_joins = assemble(
        "L0: movq $5,(%rbx); \
         movq $9,8(%rbx); \
         decl (%rbx); \
         decl 8(%rbx); \
         test $1,%ecx; \
         jnz Llive; \
         decl (%rbx); \
         decl 8(%rbx); \
         jmp Ldead; \
         Ldead: xor %r9d,%r9d; \
         jmp Lnext; \
         Llive: decl (%rbx); \
         decl 8(%rbx); \
         Lnext: lahf; \
         seto %dl; \
         adc $0,%rsi; \
         sub $1,%ecx; \
         jnz L0; \
         nop",
    );
    let code_rmw = &rmw_joins.text[rmw_joins.sym("p")..rmw_joins.sym("e")];

    for (name, code) in [("diff_kinds", code_diff), ("rmw_joins", code_rmw)] {
        let init = |cpu: &mut CpuState, _: u64| {
            cpu.gpr[0] = 0x7fff_ffff_ffff_fff0;
            cpu.gpr[1] = 10;
            cpu.gpr[2] = 0;
            cpu.gpr[6] = 0;
            cpu.gpr[8] = 0x25;
        };
        let want = run_code(code, Mode::Interp, Config::default(), init, None);
        assert!(matches!(want.0, Exit::Boundary(_)), "{name}: interp");
        for carrier in [false, true] {
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let got = run_code(code, Mode::Jit, unit_cfg(true, carrier), init, None);
            assert_eq!(got.0, want.0, "{name} (carrier={carrier}): exit");
            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "{name} (carrier={carrier}): unit published"
            );
            let diff = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
            assert!(diff.is_empty(), "{name} (carrier={carrier}): {diff}");
            assert_eq!(
                got.1.rflags & CHECK_FLAGS,
                want.1.rflags & CHECK_FLAGS,
                "{name} (carrier={carrier}): rflags"
            );
        }
    }
}

/// Fault matrix F1-F6 inside unit_flags2 units: exact RIP, GPRs, and all 6 arithmetic RFLAGS
/// bits + DF against the interpreter at each fault site.
#[test]
fn unit_flags2_fault_matrix_f1_to_f5() {
    let _g = setup();
    let bad = bad_page();

    // F1: fault at first instruction of Head::Path with Pend carried across Jcc
    let f1 = assemble(
        "L0: add $0x17,%rax; \
         cmp $5,%ecx; \
         je Lpath; \
         sub $1,%ecx; \
         jnz L0; \
         jmp Lend; \
         Lpath: .globl _f; _f: mov (%r10),%edx; \
         add %rdx,%rax; \
         Lend: nop",
    );
    // F2: fault in Edge::Carry fall-through right after a Taken::Exit Jcc (outside extent via
    // an exit address registered on the emulator).
    let f2 = assemble(
        "L0: add $0x33,%rax; \
         cmp $999,%ecx; \
         je _out; \
         .globl _f; _f: mov (%r10),%edx; \
         sub $1,%ecx; \
         jnz L0; \
         .globl _out; _out: nop",
    );
    // F3: fault at Head::Join entered from a Pend latch
    let f3 = assemble(
        "L0: mov (%r8),%edx; \
         test $1,%ecx; \
         jnz Larm; \
         add $0x11,%rax; \
         jmp Ljoin; \
         Larm: sub $0x05,%rax; \
         Ljoin: .globl _f; _f: mov (%r10),%esi; \
         sub $1,%ecx; \
         jnz L0; \
         nop",
    );
    // F4: fault at unit Edge::Exit target (target outside unit via stop-before x87)
    let f4 = assemble(
        "L0: test $1,%ecx; \
         jnz L1; \
         add $0x29,%rax; \
         jmp L2; \
         L1: sub $0x07,%rax; \
         L2: cmp $1,%ecx; \
         je Lexit; \
         sub $1,%ecx; \
         jnz L0; \
         Lexit: fld1; \
         .globl _f; _f: mov (%r10),%edx; \
         nop",
    );
    // F5: fault right after back-to-back RMWPEND dec [mem] inside a unit (Pend in FOP/FS2)
    let f5 = assemble(
        "L0: movq $3,(%rbx); \
         movq $7,8(%rbx); \
         test $1,%ecx; \
         jnz Lbad; \
         sub $1,%ecx; \
         jnz L0; \
         jmp Lend; \
         Lbad: decl (%rbx); \
         decl 8(%rbx); \
         .globl _f; _f: mov (%r10),%edx; \
         Lend: nop",
    );
    // F6: joined segment whose flags are dead to normal execution
    // (overwritten by `xor %r9d,%r9d`), with a non-faulting insn before a faulting load and a
    // pending producer on each incoming edge. Under `cfg.fault_flags`, `Layout::liveness`
    // `head_live[Ljoin]` must be `fl::ARITH` so `unit_join_flags` writes the pending record on
    // both arms and the fault sees exact interpreter RFLAGS.
    let f6 = assemble(
        "L0: test $1,%ecx; \
         jnz Larm; \
         add $0x19,%rax; \
         jmp Ljoin; \
         Larm: sub $0x0d,%rax; \
         Ljoin: mov %rax,%rdx; \
         .globl _f; _f: mov (%r10),%esi; \
         xor %r9d,%r9d; \
         sub $1,%ecx; \
         jnz L0; \
         nop",
    );

    let cases: [(&str, &testkit::Object, u64, bool); 6] = [
        ("F1_path_pend", &f1, 5, false),
        ("F2_after_taken_exit", &f2, 3, true),
        ("F3_head_join_pend", &f3, 4, false),
        ("F4_unit_exit_target", &f4, 2, false),
        ("F5_rmwpend_in_unit", &f5, 3, false),
        ("F6_dead_join_fault_before_writer", &f6, 3, false),
    ];

    for (name, obj, iters, add_lout_exit) in cases {
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let w = testkit::window();
        let fault_addr = w.code + (obj.sym("f") - obj.sym("p")) as u64;
        let jit_extra = add_lout_exit.then(|| w.code + (obj.sym("out") - obj.sym("p")) as u64);
        let init = |cpu: &mut CpuState, d: u64| {
            cpu.gpr[0] = 0x7fff_fffe;
            cpu.gpr[1] = iters;
            cpu.gpr[8] = d + 0x100;
            cpu.gpr[10] = bad;
        };
        // Interpreter stops at the faulting instruction boundary (Mode::Interp does not trap SIGBUS).
        let want = run_code(
            code,
            Mode::Interp,
            Config::default(),
            init,
            Some(fault_addr),
        );
        assert_eq!(
            want.0,
            Exit::Boundary(fault_addr),
            "{name}: interp stop at fault"
        );
        for carrier in [false, true] {
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let got = run_code(code, Mode::Jit, unit_cfg(true, carrier), init, jit_extra);
            assert_eq!(
                got.0,
                Exit::Fault(Fault::PageFault),
                "{name} (carrier={carrier}): jit fault"
            );
            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "{name} (carrier={carrier}): unit published"
            );
            assert_eq!(got.2, want.2, "{name} (carrier={carrier}): fault RIP");
            let diff = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
            assert!(diff.is_empty(), "{name} (carrier={carrier}): {diff}");
            assert_eq!(
                got.1.rflags & CHECK_FLAGS,
                want.1.rflags & CHECK_FLAGS,
                "{name} (carrier={carrier}): exact fault RFLAGS (got={:#x} want={:#x})",
                got.1.rflags & CHECK_FLAGS,
                want.1.rflags & CHECK_FLAGS
            );
        }
    }
}

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);
static PARKED_RIP: AtomicUsize = AtomicUsize::new(0);
static PARKED_FLAGS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn park_at_safe_point(cpu: *mut CpuState) -> u64 {
    // SAFETY: run loop passes live thread state.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    if cpu as usize == PARK_CPU.load(SeqCst) && !PARKED.load(SeqCst) {
        PARKED_RIP.store(c.rip as usize, SeqCst);
        PARKED_FLAGS.store(c.rflags() as usize, SeqCst);
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.load(SeqCst) && t0.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    0
}

/// Suspend at an inner loop head's safe point inside a `unit_flags2` unit + SMC invalidation
/// of a unit's code page + `Canon` `prev_rdtsc` reset.
#[test]
fn unit_flags2_suspend_at_safe_point_and_smc_invalidation() {
    let _g = setup();

    // (a) Suspend inside an inner loop head (head != entry) with Pend flags before back edge
    let obj = assemble(
        "xor %eax,%eax; \
         .globl _inner; _inner: movzbl (%r13),%edx; \
         test $1,%eax; \
         jz Leven; \
         add $2,%rax; \
         jmp Lchk; \
         Leven: add $1,%rax; \
         Lchk: mov %rax,(%r12); \
         cmp $0,%edx; \
         je _inner; \
         nop",
    );
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let head_off = (obj.sym("inner") - obj.sym("p")) as u64;
    let prev = SAFE_POINT.swap(park_at_safe_point as *const () as usize, SeqCst);
    for carrier in [false, true] {
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let w = write_code_window(code);
        let base = w.code;
        let end = base + code.len() as u64;
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(unit_cfg(true, carrier));
        j.lock().add_exit(end);
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(CpuState::new());
                cpu.rip = base;
                cpu.gpr[4] = w.data + 0x8000;
                cpu.gpr[12] = laps;
                cpu.gpr[13] = stop;
                cpu.set_rflags(0x202);
                cpu.mxcsr = 0x1f80;
                PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
                // SAFETY: code and boxes stay alive until join.
                let e = unsafe { th.run(&mut cpu) };
                fault::forget_cpu(&mut *cpu);
                (e, cpu)
            })
        };
        let t0 = Instant::now();
        // SAFETY: `laps` is a live boxed u64 until after thread join.
        while unsafe { std::ptr::read_volatile(laps as *const u64) } < 100 {
            assert!(t0.elapsed() < Duration::from_secs(30), "loop did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let cpu_ptr = PARK_CPU.load(SeqCst) as *mut CpuState;
        assert_ne!(cpu_ptr as usize, 0);
        // SAFETY: cpu box alive until thread join.
        unsafe { (*cpu_ptr).set_pending_byte(0, 1) };
        let t1 = Instant::now();
        while !PARKED.load(SeqCst) {
            assert!(t1.elapsed() < Duration::from_secs(30), "suspend timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            PARKED_RIP.load(SeqCst) as u64,
            base + head_off,
            "carrier={carrier}: parked at inner loop head"
        );
        // cmp $0, %edx with edx==0 sets ZF|PF, clears CF|AF|SF|OF
        let pf = PARKED_FLAGS.load(SeqCst) as u64 & ARITH;
        assert_eq!(
            pf,
            fl::ZF | fl::PF,
            "carrier={carrier}: safe-point RFLAGS exact (got={pf:#x})"
        );
        // SAFETY: stop box alive until after join.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (exit, _cpu) = t.join().expect("join");
        assert_eq!(exit, Exit::Boundary(end));
        assert!(unitrt::UNITS_PUBLISHED.load(Relaxed) > u0);
        // SAFETY: thread joined, reclaim boxes.
        unsafe {
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
    }
    SAFE_POINT.store(prev, SeqCst);

    // (b) SMC invalidation of a unit_flags2 unit (write to its code page drops the unit)
    let smc_obj = assemble(
        "L0: test $1,%ecx; \
         jz L1; \
         .globl _patch; _patch: add $1,%eax; \
         jmp L2; \
         L1: add $2,%eax; \
         L2: sub $1,%ecx; \
         jnz L0; \
         nop",
    );
    let smc_code = &smc_obj.text[smc_obj.sym("p")..smc_obj.sym("e")];
    let patch_off = smc_obj.sym("patch") - smc_obj.sym("p");
    // Fresh writable page for SMC test (separate from read-only fake images)
    // SAFETY: anonymous mapping of 16 KiB owned by this test.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(page, libc::MAP_FAILED as u64);
    // SAFETY: `page` is a fresh writable 16 KiB mapping larger than `smc_code`.
    unsafe {
        std::ptr::write_bytes(page as *mut u8, 0xcc, 0x4000);
        std::ptr::copy_nonoverlapping(smc_code.as_ptr(), page as *mut u8, smc_code.len());
    }
    let j = SharedJit::new(unit_cfg(true, false));
    j.lock().add_exit(page + smc_code.len() as u64);
    let mut emu = Emulator::with_shared(j.clone());
    let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    let d0 = unitrt::UNIT_DROPS.load(Relaxed);
    let mut cpu = CpuState::new();
    cpu.rip = page;
    cpu.gpr[0] = 0;
    cpu.gpr[1] = 4; // odd: +1, even: +2 => 1+2+1+2 = 6
    cpu.set_rflags(0x202);
    // SAFETY: guest code only accesses registers and stays within `page`.
    let ex1 = unsafe { emu.run(&mut cpu) };
    assert_eq!(ex1, Exit::Boundary(page + smc_code.len() as u64));
    assert_eq!(cpu.gpr[0], 6);
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
        "SMC test unit published"
    );
    // Patch `add $1, %eax` (83 c0 01) -> `add $10, %eax` (83 c0 0a) and invalidate
    // SAFETY: `page` is owned by this test; re-enable writes before patching one immediate byte.
    unsafe {
        libc::mprotect(
            page as *mut libc::c_void,
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        let imm = (page as *mut u8).add(patch_off + 2);
        assert_eq!(*imm, 1);
        *imm = 10;
    }
    j.lock().invalidate(page, 0x1000);
    assert!(
        unitrt::UNIT_DROPS.load(Relaxed) > d0,
        "SMC invalidation dropped unit"
    );
    let mut cpu2 = CpuState::new();
    cpu2.rip = page;
    cpu2.gpr[0] = 0;
    cpu2.gpr[1] = 4; // 10+2+10+2 = 24
    cpu2.set_rflags(0x202);
    // SAFETY: patched guest code accesses only registers and stays within `page`.
    let ex2 = unsafe { emu.run(&mut cpu2) };
    assert_eq!(ex2, Exit::Boundary(page + smc_code.len() as u64));
    assert_eq!(cpu2.gpr[0], 24, "patched code ran after unit invalidation");
    // SAFETY: `page` was mapped above and is no longer referenced.
    unsafe { libc::munmap(page as *mut libc::c_void, 0x4000) };

    // (c) Canon prev_rdtsc hygiene: rdtsc in seg 0 before a Head::Join starting with lfence
    let rdtsc_join = assemble(
        "test $1,%ecx; \
         jnz Lalt; \
         rdtsc; \
         jmp Ljoin; \
         Lalt: add $1,%eax; \
         Ljoin: lfence; \
         sub $1,%ecx; \
         jnz Lalt; \
         nop",
    );
    let rcode = &rdtsc_join.text[rdtsc_join.sym("p")..rdtsc_join.sym("e")];
    let (ex, _, _, _) = run_code(
        rcode,
        Mode::Jit,
        unit_cfg(true, false),
        |c, _| c.gpr[1] = 4,
        None,
    );
    assert!(matches!(ex, Exit::Boundary(_)));
}

/// Heat gate: under `unit_hot=true, unit_heat=16`, a 4-iteration cold loop forms 0 units,
/// a 24-iteration hot loop forms 1 unit, and 64 distinct 1-trip multi-block loops (the
/// Octane/ImageGlass shape from 13ec7e9639) form 0 units and keep code-cache growth bounded.
#[test]
fn unit_heat_skips_cold_loops_and_bounds_one_trip_churn() {
    let _g = setup();
    // Multi-block loop body (diamond inside loop, 24 bytes):
    // H: add eax, 2; test cl, 1; jz +3; add eax, 1; dec ecx; jnz H; ret
    let loop_body: &[u8] = &[
        0x83, 0xc0, 0x02, // add eax, 2
        0xf6, 0xc1, 0x01, // test cl, 1
        0x74, 0x03, // jz +3
        0x83, 0xc0, 0x01, // add eax, 1
        0xff, 0xc9, // dec ecx
        0x75, 0xf1, // jnz -15 (back to H)
        0xc3, // ret
    ];
    let n_cold = 64u64;
    let exit_rva = 0x1000u64;
    let mut chunks: Vec<(u64, &[u8])> = Vec::new();
    // Place 64 distinct multi-block loops at 0x2000 + k*0x100, plus a hot loop at 0x10000
    for k in 0..n_cold {
        chunks.push((0x2000 + k * 0x100, loop_body));
    }
    let hot_rva = 0x10000u64;
    chunks.push((hot_rva, loop_body));
    let base = fake_pe_image(&chunks, 0x9930_0001, 0x20000);

    let mut cfg = unit_cfg(true, false);
    cfg.unit_heat = UNIT_HEAT_DEFAULT; // 16
    let j = SharedJit::new(cfg);
    j.lock().set_unit_hot(true);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(base + exit_rva);

    let run_fn = |emu: &mut Emulator, rva: u64, iters: u64| -> u64 {
        let mut stack = vec![0u64; 256];
        let sp = stack.as_mut_ptr() as u64 + 8 * 250;
        // SAFETY: `sp` points to slot 250 of the 256-u64 stack vec.
        unsafe { *(sp as *mut u64) = base + exit_rva };
        let mut cpu = CpuState::new();
        cpu.rip = base + rva;
        cpu.gpr[0] = 0;
        cpu.gpr[1] = iters;
        cpu.gpr[4] = sp;
        cpu.set_rflags(0x202);
        // SAFETY: guest loop accesses only registers and pops the return address from `stack`.
        let e = unsafe { emu.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(base + exit_rva));
        cpu.gpr[0]
    };

    // (a) 64 distinct 2-iteration (1 back-edge) cold loops: must publish 0 units!
    let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    let w0 = unitrt::UNIT_HEAT_WAITS.load(Relaxed);
    for k in 0..n_cold {
        let r = run_fn(&mut emu, 0x2000 + k * 0x100, 2);
        assert_eq!(r, 5); // iter 1 (cl=2 even): +2; iter 2 (cl=1 odd): +2+1 => 5
    }
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
        0,
        "64 cold 1-back-edge loops must form 0 units under unit_heat=16"
    );
    assert!(
        unitrt::UNIT_HEAT_WAITS.load(Relaxed) > w0,
        "cold loops must increment UNIT_HEAT_WAITS"
    );

    // (b) A 4-iteration loop at hot_rva: still below heat 16 -> 0 units
    assert_eq!(run_fn(&mut emu, hot_rva, 4), 10);
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
        0,
        "4-iteration loop must not form a unit before heat 16"
    );

    // (c) 24-iteration loop at hot_rva: crosses heat 16 -> forms 1 unit!
    assert_eq!(run_fn(&mut emu, hot_rva, 24), 60);
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
        1,
        "hot loop past heat 16 must publish exactly 1 unit"
    );
    assert!(
        unitrt::block_shape(&j.lock(), base + hot_rva).is_some_and(|s| s.0),
        "hot_rva must now be a unit"
    );
}

/// forced-carrier unit test where an exit-record producer (CMP/TEST/SUB-imm)
/// precedes a unit fork whose taken edge leaves the unit (`Taken::Exit`). Verifies both
/// guest-visible EFLAGS on the taken target and fault-time EFLAGS on a faulting taken target match
/// the interpreter under the engine's x64 default lever set with forced `nzcv_carrier`.
#[test]
fn unit_flags2_taken_exit_with_exit_rec_producers_under_carrier() {
    let _g = setup();
    let bad = bad_page();

    // Real x64 default lever set (matching vmmate-xtajit::x64_config) with nzcv_carrier forced on.
    let engine_x64_carrier = || {
        let mut c = Config::default()
            .with_levers(
                "every,ic,fault_flags,dispatch2,region,avxq,align,statemap,flags2,ywb,unit,\
                 unit_flags2,callinl,callinl_unit,callinl_x87,simdlower,shuf1,maddkeep,repchunk,\
                 shuf2,blendm,intfast,flagx,rmw_pend,narrow,flags_nzcv,shld_fast,zeroidiom,\
                 rdtsc_plain,loop_steady,fscope,nzcv_carrier",
            )
            .expect("x64 engine levers");
        c.unit_cap = UNIT_CAP_DEFAULT;
        c
    };

    // Each case forms a multi-block unit, runs an exit-record-shaped producer right before a Jcc
    // whose taken target sits outside the unit (stopped before `fld1`, which leaves all RFLAGS
    // intact), then reads all arithmetic flags (or faults before any flag writer) at the target.
    let cmp_live = assemble(
        "L0: test $1,%edx; \
         jnz L1; \
         add $3,%rax; \
         jmp L2; \
         L1: add $5,%rax; \
         L2: cmp $1,%ecx; \
         je Lout; \
         sub $1,%ecx; \
         jnz L0; \
         jmp Lend; \
         Lout: fld1; \
         lahf; \
         seto %dl; \
         adc $0,%rsi; \
         fstp %st(0); \
         Lend: nop",
    );
    let test_live = assemble(
        "L0: test $1,%edx; \
         jnz L1; \
         add $7,%rax; \
         jmp L2; \
         L1: add $11,%rax; \
         L2: test $0xff,%ecx; \
         jnz Lout; \
         sub $1,%ecx; \
         jnz L0; \
         jmp Lend; \
         Lout: fld1; \
         lahf; \
         seto %dl; \
         adc $0,%rsi; \
         fstp %st(0); \
         Lend: nop",
    );
    let sub_imm_live = assemble(
        "L0: test $1,%edx; \
         jnz L1; \
         add $13,%rax; \
         jmp L2; \
         L1: add $17,%rax; \
         L2: sub $2,%ecx; \
         jle Lout; \
         sub $1,%edx; \
         jnz L0; \
         jmp Lend; \
         Lout: fld1; \
         lahf; \
         seto %dl; \
         adc $0,%rsi; \
         fstp %st(0); \
         Lend: nop",
    );
    let sub_imm_fault = assemble(
        "L0: test $1,%edx; \
         jnz L1; \
         add $19,%rax; \
         jmp L2; \
         L1: add $23,%rax; \
         L2: sub $3,%ecx; \
         jle Lout; \
         sub $1,%edx; \
         jnz L0; \
         jmp Lend; \
         Lout: fld1; \
         .globl _f; _f: mov (%r10),%r9d; \
         Lend: nop",
    );

    for (name, obj, iters, edx_init) in [
        ("cmp_imm_taken_exit", &cmp_live, 3u64, 5u64),
        ("test_imm_taken_exit", &test_live, 3u64, 5u64),
        ("sub_imm_taken_exit", &sub_imm_live, 3u64, 5u64),
    ] {
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let init = |cpu: &mut CpuState, _: u64| {
            cpu.gpr[0] = 0x7fff_fff0;
            cpu.gpr[1] = iters;
            cpu.gpr[2] = edx_init;
            cpu.gpr[6] = 0;
        };
        let want = run_code(code, Mode::Interp, Config::default(), init, None);
        assert!(matches!(want.0, Exit::Boundary(_)), "{name}: interp");
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let got = run_code(code, Mode::Jit, engine_x64_carrier(), init, None);
        assert_eq!(got.0, want.0, "{name}: exit");
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "{name}: unit must publish"
        );
        let diff = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
        assert!(diff.is_empty(), "{name}: {diff}");
        assert_eq!(
            got.1.rflags & CHECK_FLAGS,
            want.1.rflags & CHECK_FLAGS,
            "{name}: exact RFLAGS"
        );
    }

    // Fault on the taken target after SUB-imm Taken::Exit
    let code = &sub_imm_fault.text[sub_imm_fault.sym("p")..sub_imm_fault.sym("e")];
    let w = testkit::window();
    let fault_addr = w.code + (sub_imm_fault.sym("f") - sub_imm_fault.sym("p")) as u64;
    let init = |cpu: &mut CpuState, _: u64| {
        cpu.gpr[0] = 0x7fff_fff0;
        cpu.gpr[1] = 2;
        cpu.gpr[2] = 5;
        cpu.gpr[10] = bad;
    };
    let want = run_code(
        code,
        Mode::Interp,
        Config::default(),
        init,
        Some(fault_addr),
    );
    assert_eq!(want.0, Exit::Boundary(fault_addr), "sub_imm_fault: interp");
    let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    let got = run_code(code, Mode::Jit, engine_x64_carrier(), init, None);
    assert_eq!(got.0, Exit::Fault(Fault::PageFault), "sub_imm_fault: jit");
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
        "sub_imm_fault: unit must publish"
    );
    assert_eq!(got.2, want.2, "sub_imm_fault: fault RIP");
    let diff = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
    assert!(diff.is_empty(), "sub_imm_fault: {diff}");
    assert_eq!(
        got.1.rflags & CHECK_FLAGS,
        want.1.rflags & CHECK_FLAGS,
        "sub_imm_fault: exact fault RFLAGS"
    );
}

/// `Tr::unit_join_flags` drops a pending FLAGS2 record whose operands name no
/// lazy-flag register at a dead, non-safe join head (`head_live == 0 && !safe`). If an earlier
/// `Config::rmw_pend` producer in the unit wrote a guest value into `FOP` (`Tr::fop_dirty`), that
/// guest value must not survive into the dead join segment (Contract B): `FOP` must be
/// reset to `MATERIALIZED` (`0`) so a safe-point context read or fault never rebuilds EFLAGS from
/// guest data (`FlagState::rflags()` panics on guest sum `8` = `SAR` size `0`).
///
/// Mirrors `jcc_sink::rmw_pend_fop_named_all_jcc_sink_layouts` and runs under both `unit_cfg`
/// (plain unit config + fault-at-dead-head with `fault_flags=false`) and an engine-default x64
/// `Config` (`xlate_jcc=true`, `fault_flags=true`, `rmw_pend=true`, `flags2=true`,
/// `unit_flags2=true`, `unit_cap=512`, `unit_heat=16`, `nzcv_carrier=false`).
#[test]
fn unit_join_flags_dead_resets_fop_dirty() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use vmmate_x86::flags::FlagState;

    static SEEN_FLAGS: Mutex<Option<FlagState>> = Mutex::new(None);
    static SEEN_HITS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn capture_flags(cpu: *mut CpuState) -> u64 {
        // SAFETY: `cpu` is the running thread's `CpuState` at the block-entry safe point.
        unsafe {
            *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = Some((*cpu).flags);
            SEEN_HITS.fetch_add(1, SeqCst);
            (*cpu).set_pending_byte(0, 0);
        }
        0
    }
    struct SafePointGuard;
    impl Drop for SafePointGuard {
        fn drop(&mut self) {
            SAFE_POINT.store(0, SeqCst);
        }
    }

    let _g = setup();
    let _sp = SafePointGuard;
    let bad = bad_page();
    let carrier_forced = std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));

    let assert_valid_dead_fop = |label: &str, saved: FlagState| {
        assert_ne!(
            saved.op, 8,
            "{label}: guest value 8 leaked in FOP across dead unit join"
        );
        assert!(
            std::panic::catch_unwind(|| saved.rflags()).is_ok(),
            "{label}: FlagState::rflags() panicked on FOP={:#x}",
            saved.op
        );
        if carrier_forced && jit::has_flagm() {
            let (kind, size) = (saved.op & 0xff, saved.op >> 8);
            assert!(
                saved.op == 0 || (kind <= vmmate_x86::flags::NZCV && matches!(size, 1 | 2 | 4 | 8)),
                "{label}: expected MATERIALIZED or well-formed record in FOP under forced carrier, got {:#x}",
                saved.op
            );
        } else {
            assert_eq!(
                saved.op,
                vmmate_x86::flags::MATERIALIZED,
                "{label}: expected MATERIALIZED (0) in FOP at dead unit join, got {:#x}",
                saved.op
            );
        }
    };

    // Unit shape for safe-point context check (reachable under BOTH unit_cfg AND real engine
    // x64_config with xlate_jcc=true, fault_flags=true, unit_heat=16):
    // - Lout (at `_p`, > 4096 B BEFORE L0): `xor %r10d,%r10d` (`live_in(Lout, 2) == 0` even under
    //   `fault_flags=true`) + `jmp Lwarm`. Because `Lout < Ldead`, `jmp Lout` is a backward link
    //   that ALWAYS enters `Lout`'s entry `SAFE_POINT` before `xor %r10d,%r10d` executes.
    // - L0 (`_entry`) -> JNZ Lalt (`add $3,%r13d`, falls into Ldead) vs Arm A:
    //     1. `add %esi,%edi`    -> pending f2 naming FS1 (live!=0: next is faulting mem RMW)
    //     2. `add %eax,(%rbx)`  -> rmw_pend places guest sum 8 into FOP, sets fop_dirty=true
    //     3. `mov (%rbx),%r9d`  -> keeps f2; makes previous RMW live!=0 under fault_flags
    //     4. `or %eax,%edx`     -> pending LOGIC record naming NO lazy-flag reg; FOP still 8
    //     5. `movb $1,(%r11)`   -> sets cpu.pending=1; keeps f2; makes `or` live!=0
    //     6. `jmp Ldead`        -> unconditional Edge::Join(Ldead) (xlate_jcc does NOT fire)
    // - Ldead (2 predecessors, 8 insts > TAIL_MAX so it is NOT tail-duplicated -> real
    //   `Head::Join { safe: false }`; non-faulting xor -> `head_live == 0`):
    //     `xor %r8d,%r8d` (zero-idiom: never touches FOP); 6x `nop`; `jmp Lout`
    // - Lwarm (> 4096 B AFTER Ldead): `sub $1,%r12d; jnz L0; nop` — external backward edge
    //   (`L0 < Lwarm`) that warms `L0` past `unit_heat=16` under `region=true`.
    let sp_obj = assemble(
        "Lout: xor %r10d,%r10d; \
         jmp Lwarm; \
         .skip 4100; \
         .globl _entry; _entry: \
         L0: test $1,%ecx; \
         jnz Lalt; \
         add %esi,%edi; \
         add %eax,(%rbx); \
         mov (%rbx),%r9d; \
         or %eax,%edx; \
         movb $1,(%r11); \
         jmp Ldead; \
         Lalt: add $3,%r13d; \
         Ldead: xor %r8d,%r8d; \
         nop; nop; nop; nop; nop; nop; \
         jmp Lout; \
         .skip 4100; \
         Lwarm: sub $1,%r12d; \
         jnz L0; \
         nop",
    );
    let sp_code = &sp_obj.text[sp_obj.sym("p")..sp_obj.sym("e")];
    let sp_entry_off = (sp_obj.sym("entry") - sp_obj.sym("p")) as u64;

    // Variant 1: usual unit_cfg (immediate unit formation, unit_flags2=true, rmw_pend=true)
    {
        SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);
        *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        SEEN_HITS.store(0, SeqCst);
        let w = write_code_window(sp_code);
        // SAFETY: testkit::lock held; zero guest memory slot at w.data + 0x1000.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000) };
        let j = SharedJit::new(unit_cfg(true, false));
        j.lock().add_exit(w.code + sp_code.len() as u64);
        let mut th = JitThread::new(j);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = w.code + sp_entry_off;
        cpu.gpr[0] = 8; // RAX -> sum into (%rbx) = 8 (invalid SAR size 0)
        cpu.gpr[1] = 0; // RCX even -> take Arm A directly
        cpu.gpr[2] = 1; // RDX
        cpu.gpr[3] = w.data + 0x1000; // RBX
        cpu.gpr[4] = w.data + 0x8000; // RSP
        cpu.gpr[6] = 3; // RSI
        cpu.gpr[7] = 5; // RDI
        cpu.gpr[11] = (&raw mut cpu.pending) as u64;
        cpu.gpr[12] = 1;
        cpu.set_rflags(0x202);
        cpu.mxcsr = 0x1f80;
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let j0 = jit::UNIT_JOINS.load(Relaxed);
        // SAFETY: code in w.code, data/stack in w.data, R11 points at cpu.pending.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(w.code + sp_code.len() as u64));
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "unit_cfg: unit must publish"
        );
        assert!(
            jit::UNIT_JOINS.load(Relaxed) > j0,
            "unit_cfg: Ldead must stay a real Head::Join (not tail-duplicated)"
        );
        assert!(
            SEEN_HITS.load(SeqCst) > 0,
            "unit_cfg: safe point at Lout did not fire"
        );
        let saved = SEEN_FLAGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("captured flags");
        assert_valid_dead_fop("unit_cfg_dead_join_safepoint", saved);
        SAFE_POINT.store(0, SeqCst);
    }

    // Variant 2: faulting dead join head before any flag writer (fault_flags=false so
    // `head_live[Ldead] == 0` even though Ldead's first instruction faults on `bad_page()`).
    {
        let fault_obj = assemble(
            "L0: test $1,%ecx; \
             jnz Lalt; \
             add %esi,%edi; \
             add %eax,(%rbx); \
             mov (%rbx),%r9d; \
             or %eax,%edx; \
             mov (%rbx),%r9d; \
             jmp Ldead; \
             Lalt: sub $1,%r12d; \
             jnz L0; \
             Ldead: .globl _f; _f: mov (%r10),%r9d; \
             xor %r8d,%r8d; \
             nop; nop; nop; nop; nop; nop; \
             nop",
        );
        let fcode = &fault_obj.text[fault_obj.sym("p")..fault_obj.sym("e")];
        let w = write_code_window(fcode);
        let fault_addr = w.code + (fault_obj.sym("f") - fault_obj.sym("p")) as u64;
        // SAFETY: testkit::lock held.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000) };
        let mut cfg = unit_cfg(true, false);
        cfg.fault_flags = false;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(w.code + fcode.len() as u64);
        let mut th = JitThread::new(j);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = w.code;
        cpu.gpr[0] = 8;
        cpu.gpr[1] = 0;
        cpu.gpr[2] = 1;
        cpu.gpr[3] = w.data + 0x1000;
        cpu.gpr[4] = w.data + 0x8000;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 5;
        cpu.gpr[10] = bad;
        cpu.gpr[12] = 1;
        cpu.set_rflags(0x202);
        cpu.mxcsr = 0x1f80;
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        // SAFETY: code in w.code, data/stack in w.data, R10 = bad_page().
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Fault(Fault::PageFault));
        assert_eq!(cpu.rip, fault_addr);
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "fault_dead_join: unit must publish"
        );
        assert_valid_dead_fop("unit_cfg_dead_join_fault", cpu.flags);
    }

    // Variant 3: Config built exactly as vmmate-xtajit::x64_config() builds it
    // (xlate_jcc=true, fault_flags=true, rmw_pend=true, flags2=true, unit_flags2=true,
    // unit_cap=512, unit_heat=16, carrier off by x64 default). Warm the back edge 20 times in a
    // fake PE image under `set_unit_hot(true)` so the unit tiers up past heat 16, then take Arm A.
    {
        let mut cfg = Config::default()
            .with_levers(
                "every,ic,fault_flags,dispatch2,region,avxq,align,statemap,flags2,ywb,unit,\
                 unit_flags2,unit_heat,callinl,callinl_big,callinl_tail,callinl_unit,callinl_x87,\
                 simdlower,shuf1,maddkeep,maddkeep_wide,avx2_fast,savecf_stub,repchunk,repbulk,\
                 shuf2,blendm,intfast,flagx,rmw_pend,narrow,flags_nzcv,shld_fast,zeroidiom,\
                 rdtsc_plain,loop_steady,fscope,ind_probe,nanacc2",
            )
            .expect("x64 engine levers");
        cfg.xlate_jcc = true;
        cfg.unit_cap = UNIT_CAP_DEFAULT;
        cfg.unit_flags2 = true;
        cfg.unit_heat = UNIT_HEAT_DEFAULT;
        cfg.nzcv_carrier = false;

        let rva = 0x2000u64;
        let base = fake_pe_image(&[(rva, sp_code)], 0x9930_0870, 0x10000);
        let entry_rip = base + rva + sp_entry_off;
        let j = SharedJit::new(cfg);
        j.lock().set_unit_hot(true);
        j.lock().add_exit(base + rva + sp_code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let w = testkit::window();
        // SAFETY: testkit::lock held.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000) };

        // Warm up back edge past unit_heat (16): r12d = 20, rcx = 1 (odd -> Lalt -> Ldead ->
        // Lout -> Lwarm -> jnz L0).
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let j0 = jit::UNIT_JOINS.load(Relaxed);
        let mut warm = Box::new(CpuState::new());
        warm.rip = entry_rip;
        warm.gpr[1] = 1;
        warm.gpr[3] = w.data + 0x1000;
        warm.gpr[4] = w.data + 0x8000;
        warm.gpr[11] = (&raw mut warm.pending) as u64;
        warm.gpr[12] = 20;
        warm.set_rflags(0x202);
        warm.mxcsr = 0x1f80;
        // SAFETY: code in fake PE image, data/stack in w.data.
        let we = unsafe { th.run(&mut warm) };
        assert_eq!(we, Exit::Boundary(base + rva + sp_code.len() as u64));
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "x64_config: unit must publish after warming past unit_heat=16"
        );
        assert!(
            jit::UNIT_JOINS.load(Relaxed) > j0,
            "x64_config: Ldead must stay a real Head::Join (not tail-duplicated)"
        );
        assert!(
            unitrt::block_shape(&j.lock(), entry_rip).is_some_and(|s| s.0),
            "x64_config: entry must now be a unit"
        );

        // Now execute the published unit down Arm A -> JMP Ldead -> Lout safe point.
        SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);
        *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        SEEN_HITS.store(0, SeqCst);
        // SAFETY: testkit::lock held; reset (%rbx) to 0 so sum = 8.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000) };
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = entry_rip;
        cpu.gpr[0] = 8;
        cpu.gpr[1] = 0; // RCX even -> take Arm A
        cpu.gpr[2] = 1;
        cpu.gpr[3] = w.data + 0x1000;
        cpu.gpr[4] = w.data + 0x8000;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 5;
        cpu.gpr[11] = (&raw mut cpu.pending) as u64;
        cpu.gpr[12] = 1;
        cpu.set_rflags(0x202);
        cpu.mxcsr = 0x1f80;
        // SAFETY: code in fake PE image, data/stack in w.data, R11 = &cpu.pending.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(base + rva + sp_code.len() as u64));
        assert!(
            SEEN_HITS.load(SeqCst) > 0,
            "x64_config: safe point at Lout did not fire"
        );
        let saved = SEEN_FLAGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("captured flags");
        assert_valid_dead_fop("x64_config_dead_join_safepoint", saved);
        SAFE_POINT.store(0, SeqCst);
    }
}

/// `Tr::unit_fall` `Edge::Exit(a)` must keep `bounds` statemap-invariant when no non-canonical
/// state record is active (`VMMATE_X86_STATEMAP_CHECK` pair 0), while still avoiding
/// `STATEMAP_EAGER` retries when a pending FLAGS2 / statemap record is active on the preceding
/// Jcc (`M4`).
#[test]
fn unit_edge_exit_is_statemap_check_invariant() {
    struct CheckReset;
    impl Drop for CheckReset {
        fn drop(&mut self) {
            jit::set_statemap_check(None);
        }
    }

    let _g = setup();
    let _reset = CheckReset;
    jit::set_statemap_check(Some(true));

    // Shape 1: diamond loop whose loop-closing Jcc falls through to an `Edge::Exit` outside
    // `WINDOW = 4096` (covers both non-carrier and carrier-on `unit:64` under `STATEMAP_CHECK`).
    let loop_obj = assemble(
        "Lhead: mov (%rdi), %edx; \
         test $1, %cl; \
         jz Ljoin; \
         add $3, %eax; \
         Ljoin: sub $1, %ecx; \
         jne Lhead; \
         .org _p + 4096, 0x90; \
         xor %r8d, %r8d; \
         nop",
    );
    let loop_code = &loop_obj.text[loop_obj.sym("p")..loop_obj.sym("e")];

    // Shape 2: M4-style unit with pending FLAGS2 across a Jcc falling through to `Edge::Exit`
    // (must pass both `STATEMAP_CHECK` and zero `STATEMAP_EAGER` retries).
    let m4_obj = assemble(
        "Lhead: mov (%rsi), %r8d; \
         test $1, %cl; \
         jz L2; \
         add $1, %eax; \
         jmp L2; \
         .org _p + 4084, 0x90; \
         L2: sub $1, %ecx; \
         mov %r9d, %r10d; \
         jnz Lhead; \
         xor %ebx, %ebx; \
         nop",
    );
    let m4_code = &m4_obj.text[m4_obj.sym("p")..m4_obj.sym("e")];

    let configs: &[(&str, Config)] = &[
        (
            "unit64_plain",
            Config::default()
                .with_levers("every,fault_flags,unit:64")
                .expect("levers"),
        ),
        (
            "unit64_carrier",
            Config::default()
                .with_levers("every,fault_flags,unit:64,nzcv_carrier")
                .expect("levers"),
        ),
        ("unit_flags2", unit_cfg(true, false)),
    ];

    for (label, cfg) in configs {
        for (shape, code) in [
            ("diamond_edge_exit", loop_code),
            ("m4_pending_edge_exit", m4_code),
        ] {
            let w = write_code_window(code);
            // SAFETY: testkit::lock held; zero guest data region.
            unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000) };
            let j = SharedJit::new(*cfg);
            j.lock().add_exit(w.code + code.len() as u64);
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[0] = 7;
            cpu.gpr[1] = 3; // RCX: 3 iterations
            cpu.gpr[2] = 5;
            cpu.gpr[4] = w.data + 0x8000;
            cpu.gpr[6] = w.data + 0x1000; // RSI
            cpu.gpr[7] = w.data + 0x1000; // RDI
            cpu.set_rflags(0x202);
            cpu.mxcsr = 0x1f80;
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let c0 = jit::STATEMAP_CHECKED.load(Relaxed);
            let e0 = jit::STATEMAP_EAGER.load(Relaxed);
            // SAFETY: code in w.code, data/stack in w.data.
            let exit = unsafe { th.run(&mut cpu) };
            assert_eq!(
                exit,
                Exit::Boundary(w.code + code.len() as u64),
                "{label}/{shape}: unexpected exit"
            );
            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "{label}/{shape}: unit must publish"
            );
            assert!(
                jit::STATEMAP_CHECKED.load(Relaxed) > c0,
                "{label}/{shape}: STATEMAP_CHECK must have run"
            );
            assert_eq!(
                jit::STATEMAP_EAGER.load(Relaxed) - e0,
                0,
                "{label}/{shape}: unexpected STATEMAP_EAGER retries"
            );
        }
    }
}

/// Composed Jcc taken edge (`translate.rs` plain `Op::Jcc` + unit-fork `Taken::Exit`) under
/// `unit + unit_flags2 + bcond_exact + nzcv_carrier`:
/// - (a) units' `held2` (`Tr::taken_edge_held`): keeps held host-NZCV on a flag-live taken edge
///   when `!had_exit_rec` (zero redundant re-compare words emitted on the taken edge) and drops
///   held NZCV when an exit record was pending (`had_exit_rec`).
/// - (b) J2b's `slot_bcond` (`Config::bcond_exact`): retargets `B.cond` directly to a flag-dead
///   taken target across a multi-word flag-live fall-through (`exit_record()` + `carrier_edge`),
///   and leaves `B.cond` unretargeted when `bcond_exact = false`.
///
/// All sub-cases compare GPRs and arithmetic RFLAGS against `Mode::Interp` and assert the
/// word-level properties directly (fails if either `taken_edge_held` or `slot_bcond` is dropped).
#[test]
fn unit_jcc_taken_edge_composes_held2_and_bcond_exact() {
    if !jit::has_flagm() {
        return;
    }
    let _g = setup();
    let w = testkit::window();
    let sp = (w.data + 0x8000) & !15;

    let bcond_target = |word: u32, from: usize| -> Option<usize> {
        if word & 0xff00_0010 != 0x5400_0000 {
            return None;
        }
        let off = (((word >> 5) & 0x7ffff) << 13) as i32 >> 11;
        Some((from as i64 + off as i64) as usize)
    };
    let is_re_cmp = |x: u32| {
        x & 0x1f == 0x1f
            && (matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
                || matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
                || (x & 0x3fe0_fc00) == 0x3a00_0000)
    };

    let init_cpu = |rip: u64, sentinel: u64, rax: u64, rcx: u64, rdx: u64, rsi: u64, r8: u64| {
        // SAFETY: `sp` lies inside `testkit::window()` RW data under `testkit::lock()`.
        unsafe { *(sp as *mut u64) = sentinel };
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = rip;
        cpu.gpr[0] = rax;
        cpu.gpr[1] = rcx;
        cpu.gpr[2] = rdx;
        cpu.gpr[4] = sp;
        cpu.gpr[6] = rsi;
        cpu.gpr[8] = r8;
        cpu.set_rflags(0x202);
        cpu.mxcsr = 0x1f80;
        cpu
    };
    let run_interp = |rip: u64, sentinel: u64, rax: u64, rcx: u64, rdx: u64, rsi: u64, r8: u64| {
        let mut cpu = init_cpu(rip, sentinel, rax, rcx, rdx, rsi, r8);
        let mut emu = Emulator::with_config(Mode::Interp, Config::default());
        emu.add_exit(sentinel);
        // SAFETY: code lies in read-only PE image and stack in `w.data`.
        let ex = unsafe { emu.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel), "interp exit");
        cpu
    };
    let run_jit = |th: &mut JitThread,
                   rip: u64,
                   sentinel: u64,
                   rax: u64,
                   rcx: u64,
                   rdx: u64,
                   rsi: u64,
                   r8: u64| {
        let mut cpu = init_cpu(rip, sentinel, rax, rcx, rdx, rsi, r8);
        // SAFETY: code lies in read-only PE image and stack in `w.data`.
        let ex = unsafe { th.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel), "jit exit");
        cpu
    };
    let assert_same = |label: &str, want: &CpuState, got: &CpuState| {
        assert_eq!(got.gpr, want.gpr, "{label}: GPR mismatch");
        assert_eq!(
            got.rflags() & CHECK_FLAGS,
            want.rflags() & CHECK_FLAGS,
            "{label}: RFLAGS mismatch"
        );
    };

    // Sub-case 1: published unit jumps to a plain `Op::Jcc` block with pending `exit_rec`
    // (`sub $1, %ecx; jz _taken`), multi-word flag-live fall-through (`adc $0, %rax; add $7, %rax`),
    // and flag-dead `_taken` (`xor %eax, %eax; add $42, %eax`). Exercises `had_exit_rec = true`
    // (`taken_edge_held` drops held NZCV) and J2b `slot_bcond` exact B.cond retargeting.
    {
        let obj = assemble(
            ".globl _unit; _unit: \
             L0: test $1, %edx; \
             jnz L1; \
             add $3, %rax; \
             jmp L2; \
             L1: add $5, %rax; \
             L2: sub $1, %r8d; \
             jnz L0; \
             jmp _jcc; \
             .org _p + 0x4000, 0x90; \
             .globl _jcc; _jcc: \
             sub $1, %ecx; \
             jz _taken; \
             adc $0, %rax; \
             add $7, %rax; \
             ret; \
             .org _p + 0x8000, 0x90; \
             .globl _taken; _taken: \
             xor %eax, %eax; \
             add $42, %eax; \
             ret",
        );
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let base = fake_pe_image(&[(0x1000, code)], 0x9930_b001, 0x20000);
        let unit_rip = base + 0x1000 + (obj.sym("unit") - obj.sym("p")) as u64;
        let jcc_rip = base + 0x1000 + (obj.sym("jcc") - obj.sym("p")) as u64;
        let taken_rip = base + 0x1000 + (obj.sym("taken") - obj.sym("p")) as u64;
        let sentinel = base + 0x18000;

        let want_taken = run_interp(unit_rip, sentinel, 10, 1, 5, 0, 2);
        let want_fall = run_interp(unit_rip, sentinel, 10, 2, 5, 0, 2);

        for bcond_exact in [true, false] {
            let mut cfg = unit_cfg(true, true);
            cfg.unit_heat = UNIT_HEAT_DEFAULT;
            cfg.bcond_exact = bcond_exact;
            cfg.link = true;
            cfg.tier2 = 0;

            let j = SharedJit::new(cfg);
            j.lock().set_unit_hot(true);
            j.lock().add_exit(sentinel);
            let mut th = JitThread::new(j.clone());
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);

            // Warm `_unit` past `unit_heat = 16` and link `_jcc -> _taken`.
            let _ = run_jit(&mut th, unit_rip, sentinel, 10, 1, 5, 0, 20);
            let _ = run_jit(&mut th, unit_rip, sentinel, 10, 1, 5, 0, 20);
            let got_taken = run_jit(&mut th, unit_rip, sentinel, 10, 1, 5, 0, 2);
            let got_fall = run_jit(&mut th, unit_rip, sentinel, 10, 2, 5, 0, 2);
            assert_same(
                &format!("subcase1_taken[bcond_exact={bcond_exact}]"),
                &want_taken,
                &got_taken,
            );
            assert_same(
                &format!("subcase1_fall[bcond_exact={bcond_exact}]"),
                &want_fall,
                &got_fall,
            );

            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "subcase1[bcond_exact={bcond_exact}]: unit must publish"
            );
            let (is_unit, is_jcc_unit, jcc_host, words, taken_host) = {
                let g = j.lock();
                let u_shape = unitrt::block_shape(&g, unit_rip).map(|s| s.0);
                let j_shape = unitrt::block_shape(&g, jcc_rip).map(|s| s.0);
                let (jh, w) = jit::test_block_host(&g, jcc_rip).expect("jcc block host");
                let (th_addr, _) = jit::test_block_host(&g, taken_rip).expect("taken block host");
                (u_shape, j_shape, jh, w, th_addr)
            };
            assert_eq!(is_unit, Some(true), "subcase1: _unit must be a unit");
            assert_eq!(
                is_jcc_unit,
                Some(false),
                "subcase1: _jcc must be a plain tier-1 block"
            );

            let direct_targets = [taken_host, taken_host + 8];
            let retargeted = words.iter().enumerate().any(|(idx, &word)| {
                let at = jcc_host + idx * 4;
                bcond_target(word, at).is_some_and(|t| direct_targets.contains(&t))
            });
            assert_eq!(
                retargeted, bcond_exact,
                "subcase1[bcond_exact={bcond_exact}]: B.cond retarget={retargeted} expected={bcond_exact} (taken_host={taken_host:#x} / +8); words={words:#x?}"
            );
        }
    }

    // Sub-case 2: plain `Op::Jcc` (`cmp %esi, %ecx; je _live`) reached from a published unit,
    // with flag-dead fall-through (`!had_exit_rec`) and flag-live `_live` under `bcond_exact = true`.
    // `taken_edge_held` must keep `Some(SUB)` so `carrier_edge(_live)` emits zero re-compare words
    // on the taken path.
    {
        let obj = assemble(
            ".globl _unit; _unit: \
             L0: test $1, %edx; \
             jnz L1; \
             add $3, %rax; \
             jmp L2; \
             L1: add $5, %rax; \
             L2: sub $1, %r8d; \
             jnz L0; \
             jmp _jcc; \
             .org _p + 0x4000, 0x90; \
             .globl _jcc; _jcc: \
             cmp %esi, %ecx; \
             je _live; \
             xor %eax, %eax; \
             ret; \
             .org _p + 0x8000, 0x90; \
             .globl _live; _live: \
             lahf; \
             seto %dl; \
             adc $0, %rax; \
             ret",
        );
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let base = fake_pe_image(&[(0x1000, code)], 0x9930_b002, 0x20000);
        let unit_rip = base + 0x1000 + (obj.sym("unit") - obj.sym("p")) as u64;
        let jcc_rip = base + 0x1000 + (obj.sym("jcc") - obj.sym("p")) as u64;
        let sentinel = base + 0x18000;

        let want_taken = run_interp(unit_rip, sentinel, 10, 5, 5, 5, 2);
        let want_fall = run_interp(unit_rip, sentinel, 10, 5, 5, 6, 2);

        let mut cfg = unit_cfg(true, true);
        cfg.unit_heat = UNIT_HEAT_DEFAULT;
        cfg.bcond_exact = true;
        cfg.link = true;
        cfg.tier2 = 0;

        let j = SharedJit::new(cfg);
        j.lock().set_unit_hot(true);
        j.lock().add_exit(sentinel);
        let mut th = JitThread::new(j.clone());
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);

        let _ = run_jit(&mut th, unit_rip, sentinel, 10, 5, 5, 5, 20);
        let _ = run_jit(&mut th, unit_rip, sentinel, 10, 5, 5, 5, 20);
        let got_taken = run_jit(&mut th, unit_rip, sentinel, 10, 5, 5, 5, 2);
        let got_fall = run_jit(&mut th, unit_rip, sentinel, 10, 5, 5, 6, 2);
        assert_same("subcase2_taken", &want_taken, &got_taken);
        assert_same("subcase2_fall", &want_fall, &got_fall);
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "subcase2: unit must publish"
        );

        let (jcc_host, words) = {
            let g = j.lock();
            assert_eq!(
                unitrt::block_shape(&g, jcc_rip).map(|s| s.0),
                Some(false),
                "subcase2: _jcc must be a plain tier-1 block"
            );
            jit::test_block_host(&g, jcc_rip).expect("jcc block host")
        };
        let jcc_end = jcc_host + words.len() * 4;
        // Find `B.eq` (cc == 0) jumping forward to the taken path inside `_jcc`.
        let taken_start = words
            .iter()
            .enumerate()
            .find_map(|(idx, &word)| {
                if word & 0xff00_001f != 0x5400_0000 {
                    return None;
                }
                let at = jcc_host + idx * 4;
                let t = bcond_target(word, at)?;
                (t > at && t < jcc_end).then_some((t - jcc_host) / 4)
            })
            .expect("subcase2: expected B.eq to internal taken edge");
        let slot_idx = words[taken_start..]
            .iter()
            .position(|&word| word & 0xfc00_0000 == 0x1400_0000)
            .map(|rel| taken_start + rel)
            .expect("subcase2: expected unconditional B slot on taken edge");
        let re_cmps: Vec<u32> = words[taken_start..slot_idx]
            .iter()
            .copied()
            .filter(|&w| is_re_cmp(w))
            .collect();
        assert!(
            re_cmps.is_empty(),
            "subcase2: held2 must avoid re-compare on taken edge, found {re_cmps:#x?} in {:x?}",
            &words[taken_start..slot_idx]
        );
    }

    // Sub-case 3: published multi-block unit's own `Taken::Exit` (`sub $2, %ecx; jle _live`,
    // which holds a pending FLAGS2 record across the fork) under `unit_flags2 + bcond_exact +
    // nzcv_carrier`: verifies `Taken::Exit`'s `taken_edge_held` avoids a redundant re-compare
    // inside the `B.gt` skip window and matches `Mode::Interp`.
    {
        let obj = assemble(
            ".globl _unit; _unit: \
             L0: test $1, %edx; \
             jnz L1; \
             add $3, %rax; \
             jmp L2; \
             L1: add $5, %rax; \
             L2: nop; nop; nop; nop; nop; nop; \
             sub $2, %ecx; \
             jle _live; \
             sub $1, %r8d; \
             jnz L0; \
             ret; \
             .org _p + 0x4000, 0x90; \
             .globl _live; _live: \
             lahf; \
             seto %dl; \
             adc $0, %rax; \
             ret",
        );
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let base = fake_pe_image(&[(0x1000, code)], 0x9930_b003, 0x20000);
        let unit_rip = base + 0x1000 + (obj.sym("unit") - obj.sym("p")) as u64;
        let sentinel = base + 0x18000;

        let want_taken = run_interp(unit_rip, sentinel, 10, 3, 5, 0, 3);
        let want_fall = run_interp(unit_rip, sentinel, 10, 10, 5, 0, 2);

        let mut cfg = unit_cfg(true, true);
        cfg.unit_heat = 0;
        cfg.xlate_jcc = false;
        cfg.bcond_exact = true;
        cfg.link = true;
        cfg.tier2 = 0;

        let j = SharedJit::new(cfg);
        j.lock().add_exit(sentinel);
        let mut th = JitThread::new(j.clone());
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);

        let got_taken = run_jit(&mut th, unit_rip, sentinel, 10, 3, 5, 0, 3);
        let got_fall = run_jit(&mut th, unit_rip, sentinel, 10, 10, 5, 0, 2);
        assert_same("subcase3_taken", &want_taken, &got_taken);
        assert_same("subcase3_fall", &want_fall, &got_fall);
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "subcase3: unit must publish"
        );

        let (unit_host, words) = {
            let g = j.lock();
            assert_eq!(
                unitrt::block_shape(&g, unit_rip).map(|s| s.0),
                Some(true),
                "subcase3: _unit must be a unit"
            );
            jit::test_block_host(&g, unit_rip).expect("unit block host")
        };
        let unit_end = unit_host + words.len() * 4;
        // `jle _live` emits `B.gt` (cc == 12 = 0xc) skipping over the `Taken::Exit` edge + slot.
        let (skip_idx, t_idx) = words
            .iter()
            .enumerate()
            .find_map(|(idx, &word)| {
                if word & 0xff00_001f != 0x5400_000c {
                    return None;
                }
                let at = unit_host + idx * 4;
                let t = bcond_target(word, at)?;
                if t <= at + 4 || t >= unit_end {
                    return None;
                }
                let ti = (t - unit_host) / 4;
                (words[ti - 1] & 0xfc00_0000 == 0x1400_0000).then_some((idx, ti))
            })
            .expect("subcase3: expected B.gt skipping Taken::Exit slot");
        let re_cmps: Vec<u32> = words[skip_idx + 1..t_idx - 1]
            .iter()
            .copied()
            .filter(|&w| is_re_cmp(w))
            .collect();
        assert!(
            re_cmps.is_empty(),
            "subcase3: unit Taken::Exit held2 must avoid re-compare, found {re_cmps:#x?} in {:x?}",
            &words[skip_idx + 1..t_idx - 1]
        );
    }
}
