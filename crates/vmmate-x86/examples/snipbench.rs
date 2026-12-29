//! Micro-benchmark: small instruction loops under Rosetta 2 (oracle, runtime-generated code)
//! and in vmmate-x86's JIT, in ns per loop iteration. Used to measure native JIT paths for
//! ops that otherwise go through the interpreter helper (x87, SSSE3).
//!
//! `cargo run --release -p vmmate-x86 --example snipbench [filter]`

use std::time::Instant;

use vmmate_x86::jit::{Config, maskmov_switch};
use vmmate_x86::testkit::{self, Oracle, Rng, Snap};
use vmmate_x86::{Emulator, Exit, Mode};

const ITERS: u64 = 2_000_000;

/// (name, loop body; R8 is the counter, RSI/RDI point into the data region)
const SNIPS: &[(&str, &str)] = &[
    ("empty loop", "nop"),
    ("fnop x4 (helper round trip)", "fnop; fnop; fnop; fnop"),
    (
        "paddb x4 (native baseline)",
        "paddb %xmm1,%xmm0; paddb %xmm2,%xmm3; paddb %xmm1,%xmm4; paddb %xmm2,%xmm5",
    ),
    (
        "phaddw x4 (interpreter helper)",
        "phaddw %xmm1,%xmm0; phaddw %xmm2,%xmm3; phaddw %xmm1,%xmm4; phaddw %xmm2,%xmm5",
    ),
    (
        "fld st/fstp st x4 (x87 minimal)",
        "fld %st(0); fstp %st(0); fld %st(0); fstp %st(0)",
    ),
    (
        "pshufb x4",
        "pshufb %xmm1,%xmm0; pshufb %xmm2,%xmm3; pshufb %xmm1,%xmm4; pshufb %xmm2,%xmm5",
    ),
    (
        "palignr x4",
        "palignr $3,%xmm1,%xmm0; palignr $7,%xmm2,%xmm3; palignr $12,%xmm1,%xmm4; palignr $1,%xmm2,%xmm5",
    ),
    // MXCSR's controls (x86-emulator.md 10.15): a float kernel, timed at the default MXCSR
    // and with SNIPBENCH_MXCSR=0x9fc0 (FTZ|DAZ) or 0x7f80 (RC = toward zero)
    (
        "sse float kernel (mul/add/min/max/sqrt/cvt)",
        "movaps (%rsi),%xmm0; mulps %xmm1,%xmm0; addps %xmm2,%xmm0; minps %xmm3,%xmm0; \
         maxps %xmm4,%xmm0; sqrtps %xmm0,%xmm5; mulss %xmm1,%xmm6; addsd %xmm2,%xmm7; \
         cvtps2pd %xmm0,%xmm8; cvtpd2ps %xmm8,%xmm9; divps %xmm1,%xmm10; movaps %xmm0,(%rdi)",
    ),
    (
        "avx float kernel (vfmadd/vmul/vmax ymm)",
        "vmovups (%rsi),%ymm0; vfmadd231ps %ymm1,%ymm2,%ymm0; vmulps %ymm3,%ymm0,%ymm4; \
         vmaxps %ymm5,%ymm4,%ymm6; vaddps %ymm6,%ymm0,%ymm7; vmovups %ymm7,(%rdi)",
    ),
    (
        "x87 + sse mix (x87 runs)",
        "fldl (%rsi); fmull 8(%rsi); fstpl 32(%rdi); mulps %xmm1,%xmm0; \
         fldl 8(%rsi); faddl 16(%rsi); fstpl 40(%rdi); addps %xmm2,%xmm0",
    ),
    (
        "stmxcsr/ldmxcsr pair",
        "stmxcsr 64(%rdi); ldmxcsr 64(%rdi); addps %xmm2,%xmm0",
    ),
    (
        "move 32 B (fild/fistp m64)",
        "fildll (%rsi); fildll 8(%rsi); fildll 16(%rsi); fildll 24(%rsi); \
         fistpll 24(%rdi); fistpll 16(%rdi); fistpll 8(%rdi); fistpll (%rdi)",
    ),
    (
        "x87 arith (fld/fmul/fadd/fstp m64)",
        "fldl (%rsi); fmull 8(%rsi); faddl 16(%rsi); fstpl 32(%rdi); \
         fldl 8(%rsi); fmul %st(0),%st; fsqrt; fstpl 40(%rdi)",
    ),
    (
        "x87 reg stack (fld st/fxch/faddp)",
        "fldl (%rsi); fldl 8(%rsi); fld %st(1); fmul %st(1),%st; fxch %st(2); faddp; faddp; fstpl 48(%rdi)",
    ),
    (
        "x87 compare (fcomip/fucomip)",
        "fldl (%rsi); fldl 8(%rsi); fcomi %st(1),%st; fucomip %st(1),%st; fstp %st(0); seta %al",
    ),
    (
        "x87 int convert (fild m32/fistp m32)",
        "fildl 64(%rsi); fistpl 64(%rdi); fildl 68(%rsi); fimull 72(%rsi); fistpl 68(%rdi)",
    ),
    // AVX (x86-emulator.md 10.24): zeroed operands (no NaN escapes)
    (
        "vaddps ymm x4",
        "vxorps %ymm8,%ymm8,%ymm8; vaddps %ymm8,%ymm9,%ymm10; vaddps %ymm8,%ymm8,%ymm11; \
         vaddps %ymm8,%ymm8,%ymm12; vaddps %ymm8,%ymm8,%ymm13",
    ),
    (
        "vaddps xmm x4",
        "vxorps %xmm8,%xmm8,%xmm8; vaddps %xmm8,%xmm8,%xmm10; vaddps %xmm8,%xmm8,%xmm11; \
         vaddps %xmm8,%xmm8,%xmm12; vaddps %xmm8,%xmm8,%xmm13",
    ),
    (
        "vfmadd231ps ymm x4",
        "vxorps %ymm8,%ymm8,%ymm8; vfmadd231ps %ymm8,%ymm8,%ymm8; vfmadd231ps %ymm8,%ymm8,%ymm8; \
         vfmadd231ps %ymm8,%ymm8,%ymm8; vfmadd231ps %ymm8,%ymm8,%ymm8",
    ),
    (
        "vmovups ymm load/store x2",
        "vmovups (%rsi),%ymm0; vmovups %ymm0,(%rdi); vmovups 32(%rsi),%ymm1; vmovups %ymm1,32(%rdi)",
    ),
    (
        "vpaddd/vpand/vpcmpeqb ymm",
        "vpaddd %ymm1,%ymm2,%ymm3; vpand %ymm3,%ymm4,%ymm5; vpcmpeqb %ymm5,%ymm6,%ymm7; vpmovmskb %ymm7,%eax",
    ),
    ("vzeroupper", "vzeroupper"),
    ("vpermps (helper)", "vpermps %ymm1,%ymm2,%ymm3"),
    // emu-4 (x86-emulator.md 10.31); FNINIT's control word: 64-bit precision
    (
        "fsincos",
        "fldl (%rsi); fsincos; fstpl 32(%rdi); fstpl 40(%rdi)",
    ),
    ("fsin", "fldl 8(%rsi); fsin; fstpl 32(%rdi)"),
    (
        "fptan",
        "fldl 8(%rsi); fptan; fstpl 32(%rdi); fstpl 40(%rdi)",
    ),
    (
        "pc64 fmul m64/faddp/fcom/fstp m64",
        "fldl (%rsi); fmull 24(%rsi); fldl 8(%rsi); faddl 24(%rsi); fcom %st(1); fstp %st(0); \
         fstpl 32(%rdi)",
    ),
    // emu-5 (x86-emulator.md 10.34): AVX/BMI helper forms (10.33)
    (
        "vcvtpd2ps xmm/ymm x4",
        "vcvtpd2psx (%rsi),%xmm0; vcvtpd2ps %xmm1,%xmm2; vcvtpd2ps %xmm3,%xmm4; \
         vcvtpd2psy (%rsi),%xmm5",
    ),
    (
        "vpbroadcastb/w x4",
        "vpbroadcastb %xmm1,%xmm0; vpbroadcastw %xmm2,%xmm3; vpbroadcastb 64(%rsi),%xmm4; \
         vpbroadcastw 64(%rsi),%ymm5",
    ),
    (
        "andn x4",
        "andn %eax,%ecx,%edx; andn %rbx,%r9,%r10; andn %r11d,%r12d,%r13d; andn (%rsi),%rax,%r14",
    ),
    (
        "mulx x4",
        "mulx %rcx,%r9,%r10; mulx %rbx,%r11,%r12; mulx %ecx,%r13d,%r14d; mulx 8(%rsi),%r15,%rax",
    ),
    (
        "vpsllv/vpsrlv/vpsrav x4",
        "vpsllvd %xmm1,%xmm2,%xmm3; vpsrlvq %xmm4,%xmm5,%xmm6; vpsravd %ymm7,%ymm8,%ymm9; \
         vpsllvq (%rsi),%ymm10,%ymm11",
    ),
    (
        "movbe x4",
        "movbe (%rsi),%eax; movbe %eax,(%rdi); movbe 8(%rsi),%rcx; movbe %cx,16(%rdi)",
    ),
    (
        "popcnt x4",
        "popcnt %eax,%ecx; popcnt %rbx,%r9; popcnt (%rsi),%r10d; popcnt %r11,%r12",
    ),
    (
        "ptest/vptest x4",
        "ptest %xmm1,%xmm2; vptest %xmm3,%xmm4; vptest %ymm5,%ymm6; ptest (%rsi),%xmm7",
    ),
    // emu-7 (x86-emulator.md 10.37)
    (
        "vtestps/vtestpd x4",
        "vtestps %xmm1,%xmm2; vtestpd %xmm3,%xmm4; vtestps %ymm5,%ymm6; vtestpd (%rsi),%ymm7",
    ),
    (
        "vtestps x2 + setz/adc (flags read)",
        "vtestps %xmm1,%xmm2; setz %al; vtestps (%rsi),%ymm3; adc $0,%ecx",
    ),
    (
        "lzcnt x4",
        "lzcnt %eax,%ecx; lzcnt %rbx,%r9; lzcnt (%rsi),%r10d; lzcnt %r11,%r12",
    ),
    (
        "rorx x4",
        "rorx $3,%eax,%ecx; rorx $17,%rbx,%r9; rorx $9,(%rsi),%r10d; rorx $63,%r11,%r12",
    ),
    (
        "vpinsrw x4",
        "vpinsrw $1,%eax,%xmm1,%xmm2; vpinsrw $7,%ecx,%xmm3,%xmm3; vpinsrw $3,(%rsi),%xmm4,%xmm5; \
         vpinsrw $0,%ebx,%xmm6,%xmm7",
    ),
    (
        "vpermilpd x4",
        "vpermilpd $1,%xmm1,%xmm2; vpermilpd $5,%ymm3,%ymm4; vpermilpd %xmm5,%xmm6,%xmm7; \
         vpermilpd (%rsi),%ymm8,%ymm9",
    ),
    // emu-7: mask, reciprocal, branch-flag, F16C and slab-test kernels (x86-emulator.md 10.37)
    (
        "vmovmskps/pd ymm x4",
        "vmovmskps %ymm1,%eax; vmovmskpd %ymm2,%ecx; vmovmskps %ymm3,%edx; vmovmskpd %ymm4,%ebx",
    ),
    (
        "vrcpps/vrsqrtps ymm x2",
        "vrcpps %ymm1,%ymm2; vrsqrtps %ymm3,%ymm4",
    ),
    (
        "rcpps/rsqrtps xmm x2",
        "rcpps %xmm1,%xmm2; rsqrtps %xmm3,%xmm4",
    ),
    // (after an inexact division, as in float code: PE already set; prices the FPSR save and
    // restore, x86-emulator.md 10.37)
    (
        "vrcpps/vrsqrtps ymm x2, PE set",
        "vdivps (%rsi),%xmm6,%xmm7; vrcpps %ymm1,%ymm2; vrsqrtps %ymm3,%ymm4",
    ),
    (
        "rcpps/rsqrtps xmm x2, PE set",
        "divps (%rsi),%xmm7; rcpps %xmm1,%xmm2; rsqrtps %xmm3,%xmm4",
    ),
    ("divps (PE set baseline)", "divps (%rsi),%xmm7"),
    (
        "test/and + jcc x2 (LOGIC flags at exits)",
        "test %eax,%ecx; jne 2f; 2: and $0x7ff,%edx; je 3f; 3: nop",
    ),
    (
        "vcvtph2ps/vcvtps2ph x4",
        "vcvtph2ps (%rsi),%xmm1; vcvtps2ph $4,%xmm1,%xmm2; vcvtph2ps %xmm2,%ymm3; \
         vcvtps2ph $4,%ymm3,%xmm4",
    ),
    (
        "vcvttps2dq/vhaddps x3 (+ vcvtph2ps)",
        "vcvtph2ps (%rsi),%xmm1; vcvttps2dq %xmm1,%xmm2; vhaddps %xmm1,%xmm1,%xmm3; \
         vhaddps %xmm3,%xmm1,%xmm4",
    ),
    (
        "slab test",
        "vmovaps (%rsi),%ymm0; vmovaps 32(%rsi),%ymm1; vsubps %ymm10,%ymm0,%ymm0; \
         vsubps %ymm10,%ymm1,%ymm1; vmulps %ymm11,%ymm0,%ymm0; vmulps %ymm11,%ymm1,%ymm1; \
         vminps %ymm1,%ymm0,%ymm2; vmaxps %ymm1,%ymm0,%ymm3; vcmpleps %ymm3,%ymm2,%ymm4; \
         vmovmskps %ymm4,%eax",
    ),
    // emu-8: runs of float operations with one NaN check (x86-emulator.md 10.38)
    (
        "mulps/addps xmm x4 (a run)",
        "mulps %xmm1,%xmm2; addps %xmm3,%xmm2; mulps %xmm4,%xmm5; addps %xmm6,%xmm5",
    ),
    (
        "vmulss/vaddss x4 (a run)",
        "vmulss %xmm1,%xmm2,%xmm3; vaddss %xmm3,%xmm4,%xmm5; vmulss %xmm5,%xmm1,%xmm6; \
         vaddss %xmm6,%xmm2,%xmm7",
    ),
    (
        "vmulpd/vaddpd ymm x4 (a run)",
        "vmulpd %ymm1,%ymm2,%ymm3; vaddpd %ymm3,%ymm4,%ymm5; vmulpd %ymm5,%ymm1,%ymm6; \
         vaddpd %ymm6,%ymm2,%ymm7",
    ),
    // (a NaN operand every iteration: the run's rollback and second pass each time)
    (
        "NaN in a run every iteration",
        "vmovaps 96(%rsi),%ymm2; vmulps %ymm2,%ymm3,%ymm4; vaddps %ymm4,%ymm5,%ymm6",
    ),
];

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let _g = testkit::lock();
    // SNIPBENCH_NO_ORACLE=1: VMMate's JIT only, no Rosetta (scripts/perf-smoke.py; native-only rule)
    let no_oracle = std::env::var_os("SNIPBENCH_NO_ORACLE").is_some();
    eprintln!(
        "(jit runs: maskmov_inline {}, as the engine with VMMATE_X86_MASKMOV as set)",
        maskmov_switch()
    );
    let mut oracle = if no_oracle {
        None
    } else {
        Some(Oracle::start().expect("x86 oracle (Rosetta) not available"))
    };
    println!(
        "{:<38} {:>12} {:>12} {:>8}",
        "loop body", "Rosetta ns", "vmmate ns", "ratio"
    );
    for (name, body) in SNIPS {
        if !name.contains(filter.as_str()) {
            continue;
        }
        let src = format!(
            ".globl _snip\n_snip:\nfninit\nfldz\nmov ${ITERS},%r8d\n1:\n{body}\ndec %r8d\njnz 1b\nfninit\n"
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("snip");
        let mut rng = Rng(7);
        let mut data = vec![0u8; 4096];
        // finite doubles at 0/8/16/24, small ints at 64.., the rest random bytes
        for (k, v) in [1.5f64, 0.75, -3.25, 1.0 / 3.0].iter().enumerate() {
            data[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
        }
        for k in 0..4 {
            data[64 + 4 * k..68 + 4 * k].copy_from_slice(&(k as i32 * 7 - 3).to_le_bytes());
        }
        // quiet NaNs with payloads at 96..128 (32-byte aligned)
        for k in 0..8 {
            data[96 + 4 * k..100 + 4 * k]
                .copy_from_slice(&(0x7fc0_1234u32 + k as u32).to_le_bytes());
        }
        for b in data[128..].iter_mut() {
            *b = rng.u64() as u8;
        }
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[vmmate_x86::state::reg::RSI] = testkit::window().data;
        snap.gpr[vmmate_x86::state::reg::RDI] = testkit::window().data + 1024;
        if let Ok(v) = std::env::var("SNIPBENCH_MXCSR") {
            snap.mxcsr = u64::from_str_radix(v.trim_start_matches("0x"), 16).expect("hex MXCSR");
        }
        let ns = oracle.as_mut().map(|o| o.bench(code, &data, &snap, 3).2);
        let mut best = u128::MAX;
        let mut stats = None;
        for _ in 0..3 {
            let (t, st) = run_jit(code, &data, &snap);
            best = best.min(t);
            stats = st;
        }
        if std::env::var_os("SNIPBENCH_STATS").is_some() {
            println!("  {stats:?}");
        }
        let e = best as f64 / ITERS as f64;
        match ns {
            Some(ns) => {
                let r = ns as f64 / ITERS as f64;
                println!("{name:<38} {r:>12.2} {e:>12.2} {:>8.2}", e / r);
            }
            None => println!("{name:<38} {:>12} {e:>12.2} {:>8}", "-", "-"),
        }
    }
    if "smc rewrite".contains(filter.as_str()) {
        smc_rewrite();
    }
}

/// Self-modifying code (x86-emulator.md 10.34: the smc table's writer lock): each iteration
/// calls a stub two host pages away in the code window (`mov $k,%al; ret`) and then rewrites its
/// immediate with the loop counter. The write faults, the stub's translation is dropped, and the
/// next call translates it again and write-protects its page: one write fault, two protection
/// changes and one translation per iteration, all through the smc table. JIT only (the oracle
/// runs code from a page it cannot write); guest fault handling and write tracking are turned
/// on for this loop, the last one.
fn smc_rewrite() {
    const N: u64 = 20_000;
    const STUB: usize = 0x8000;
    vmmate_x86::jit::fault::install_guest_faults();
    let w = testkit::window();
    let src = format!(
        ".globl _snip\n_snip:\nmov ${N},%r8d\n1:\ncall *%r9\nmov %r8b,1(%r9)\ndec %r8d\njnz 1b\n"
    );
    let obj = testkit::assemble(&src).expect("assemble");
    let code = obj.func("snip").to_vec();
    let mut best = u128::MAX;
    let mut stats = None;
    for _ in 0..3 {
        // SAFETY: the test window is mapped read/write for the process; we hold testkit::lock();
        // the previous run's emulator is gone, and with it the write protection of these pages.
        let c = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
        c.fill(0xcc);
        c[..code.len()].copy_from_slice(&code);
        c[STUB..STUB + 3].copy_from_slice(&[0xb0, 0x00, 0xc3]);
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                maskmov_inline: maskmov_switch(),
                ..Config::default()
            },
        );
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        let mut rng = Rng(7);
        let mut snap = testkit::random_snap(&mut rng, 4096);
        snap.gpr[9] = w.code + STUB as u64;
        let mut cpu = snap.to_cpu(w.code);
        let t = Instant::now();
        // SAFETY: the loop only touches the window's code and stack.
        let exit = unsafe { emu.run(&mut cpu) };
        best = best.min(t.elapsed().as_nanos());
        assert!(
            matches!(exit, Exit::Boundary(a) if a == end),
            "smc loop stopped: {exit:?}"
        );
        stats = emu.jit_stats();
    }
    if std::env::var_os("SNIPBENCH_STATS").is_some() {
        println!("  {stats:?}");
    }
    let e = best as f64 / N as f64;
    println!(
        "{:<38} {:>12} {e:>12.2} {:>8}",
        "smc rewrite (fault+retranslate)", "-", "-"
    );
}

/// Run the snippet in the JIT (as `testkit::run_emulated`), returning wall ns and JIT stats.
fn run_jit(code: &[u8], data: &[u8], snap: &Snap) -> (u128, Option<vmmate_x86::jit::Stats>) {
    let w = testkit::window();
    // SAFETY: the test window is mapped read/write for the process; we hold testkit::lock().
    let (c, d) = unsafe {
        (
            std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION),
            std::slice::from_raw_parts_mut(w.data as *mut u8, data.len()),
        )
    };
    c.fill(0xcc);
    c[..code.len()].copy_from_slice(code);
    d.copy_from_slice(data);
    // SNIPBENCH_NO_EXACT_NAN=1: without x86's NaN results (Config::exact_nan off), to price
    // the NaN checks (x86-emulator.md 10.37)
    let cfg = Config {
        exact_nan: std::env::var_os("SNIPBENCH_NO_EXACT_NAN").is_none(),
        // SNIPBENCH_NO_NAN_DEFER=1: a check per float operation (x86-emulator.md 10.38's base)
        nan_defer: std::env::var_os("SNIPBENCH_NO_NAN_DEFER").is_none(),
        // SNIPBENCH_ENTRY_CHECKS=all: every link enters past nothing (10.38's base)
        back_edge_checks: std::env::var("SNIPBENCH_ENTRY_CHECKS").as_deref() != Ok("all"),
        // the engine's MASKMOVDQU default (on unless VMMATE_X86_MASKMOV=0)
        maskmov_inline: maskmov_switch(),
        ..Config::default()
    };
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = snap.to_cpu(w.code);
    let t = Instant::now();
    // SAFETY: the snippet only touches the window's code and data regions.
    let exit = unsafe { emu.run(&mut cpu) };
    let ns = t.elapsed().as_nanos();
    assert!(
        matches!(exit, Exit::Boundary(a) if a == end),
        "snippet stopped: {exit:?}"
    );
    (ns, emu.jit_stats())
}
