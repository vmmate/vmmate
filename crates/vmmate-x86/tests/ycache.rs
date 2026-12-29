//! The JIT's copies of YMM upper halves in host registers (x86-emulator.md 10.25,
//! `jit/translate/avx.rs` YCache): runs that reuse, alias, evict and forget the copies agree
//! with the interpreter (YMM upper halves compared directly, not through memory); a guest
//! fault in generated code, in a helper and at a #GP check sees the upper halves the
//! instructions before it wrote; a write that faults on a write-protected code page (the SMC
//! path, which resumes the block) and signals delivered mid-run leave the copies intact.
//! Its own test binary: the guest fault handler and smc are process-wide.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, Tso, fault, smc};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

/// The gate's forced tier 2 (VMMATE_X86_TIER2_FORCE, or the tier2 lever of
/// VMMATE_X86_LEVERS_FORCE): every Jit runs tier 2 whatever its Config says.
fn tier2_forced() -> bool {
    std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
        || std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2"))
}

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-tso-fence",
            Mode::Jit,
            Config {
                tso: Tso::Fence,
                ..Config::default()
            },
        ),
        (
            "jit-exact-de",
            Mode::Jit,
            Config {
                exact_de: true,
                ..Config::default()
            },
        ),
        // XPERF-AVX: unstored upper halves (AVXQ_DEFER) and three-operand lanes
        (
            "jit-avxq",
            Mode::Jit,
            Config {
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ..Config::default()
            },
        ),
        (
            "jit-avxq-loop",
            Mode::Jit,
            Config {
                avxq: vmmate_x86::jit::AVXQ_ALL,
                ycache_loop: true,
                native_forms: true,
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ]
}

/// Special singles and doubles (NaNs of both kinds and signs, infinities, zeros, denormals,
/// ordinary values) and random bits, per 8-byte slot.
fn special(rng: &mut Rng) -> u64 {
    const S32: &[u32] = &[
        0x7fc0_0000,
        0xffc0_0000,
        0x7fa0_0001,
        0x7f80_0000,
        0xff80_0000,
        0,
        0x8000_0000,
        0x0000_0001,
        0x3f80_0000,
        0xbf80_0000,
        0x4040_0000,
        0x3f00_0000,
    ];
    const S64: &[u64] = &[
        0x7ff8_0000_0000_0000,
        0xfff8_0000_0000_0000,
        0x7ff4_0000_0000_0001,
        0x7ff0_0000_0000_0000,
        0,
        1,
        0x3ff0_0000_0000_0000,
        0xbff0_0000_0000_0000,
        0x4008_0000_0000_0000,
    ];
    match rng.below(6) {
        0 => rng.u64(),
        1 => *rng.pick(S64),
        // ordinary values most of the time, so most FMAs take their fast path
        2 => (0x3f80_0000 + rng.below(0x0100_0000)) | (0x3f80_0000 + rng.below(0x0100_0000)) << 32,
        3 => 0x3ff0_0000_0000_0000 + rng.below(1 << 52),
        _ => *rng.pick(S32) as u64 | (*rng.pick(S32) as u64) << 32,
    }
}

/// A random starting state with special values in XMM, the YMM upper halves and the data.
fn start(rng: &mut Rng, data: &mut Vec<u8>) -> CpuState {
    data.clear();
    while data.len() < 4096 {
        let v = special(rng);
        data.extend_from_slice(&v.to_le_bytes());
    }
    let snap = testkit::random_snap(rng, data.len() as u64);
    let mut c = snap.to_cpu(0);
    for k in 0..16 {
        c.xmm[k] = [special(rng), special(rng)];
        c.ymmh[k] = [special(rng), special(rng)];
    }
    c
}

fn code_of(body: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"))
}

/// Run `code` (placed at the window's code region) from `c` with `data` at the data region
/// until `stop` (an offset in the code). Returns the exit and the data region afterwards.
fn run(
    code: &[u8],
    stop: usize,
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + stop as u64);
    c.rip = w.code;
    // SAFETY: the code touches the window's data region only (or the pages a test maps).
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len()) };
    (exit, out)
}

/// The differences between two final states that matter (arithmetic flags only).
fn state_diff(a: &CpuState, b: &CpuState) -> String {
    let mut d = String::new();
    for k in 0..16 {
        if a.gpr[k] != b.gpr[k] {
            d += &format!("r{k} {:#x} vs {:#x}\n", a.gpr[k], b.gpr[k]);
        }
        if a.xmm[k] != b.xmm[k] {
            d += &format!("xmm{k} {:x?} vs {:x?}\n", a.xmm[k], b.xmm[k]);
        }
        if a.ymmh[k] != b.ymmh[k] {
            d += &format!("ymmh{k} {:x?} vs {:x?}\n", a.ymmh[k], b.ymmh[k]);
        }
    }
    if (a.rflags() ^ b.rflags()) & fl::ARITH != 0 {
        d += &format!("rflags {:#x} vs {:#x}\n", a.rflags(), b.rflags());
    }
    if a.mxcsr != b.mxcsr {
        d += &format!("mxcsr {:#x} vs {:#x}\n", a.mxcsr, b.mxcsr);
    }
    if a.rip != b.rip {
        d += &format!("rip {:#x} vs {:#x}\n", a.rip, b.rip);
    }
    d
}

/// Sequences whose translations hit, alias, evict and forget the copies.
const BODIES: &[&str] = &[
    // integer code between VEX instructions keeps the copies (ADC may call the flags helper)
    "vaddps %ymm1,%ymm2,%ymm3; add %rcx,%rax; vmulps %ymm3,%ymm1,%ymm4; lea 8(%rax),%rdx; \
     vsubpd %ymm4,%ymm3,%ymm5; adc %rcx,%rdx; vdivps %ymm5,%ymm2,%ymm6; dec %r8; \
     vfmadd231ps %ymm6,%ymm3,%ymm1; cmp %rax,%rdx; vmovaps %ymm1,%ymm7",
    // interpreter helpers in the middle (VPERMILPS by vector, VPHADDD ymm): the copies are
    // reloaded
    "vaddps %ymm1,%ymm2,%ymm3; vpermilps %ymm3,%ymm1,%ymm4; vaddps %ymm3,%ymm4,%ymm5; \
     vphaddd %ymm1,%ymm5,%ymm6; vmovaps %ymm6,%ymm7; vaddps %ymm7,%ymm3,%ymm8",
    // VPERMD/VPERMPS (translated, 10.27) reading and writing copies, the destination as the
    // index and as the source
    "vaddps %ymm1,%ymm2,%ymm3; vpermps %ymm3,%ymm1,%ymm4; vpermd %ymm4,%ymm4,%ymm5; \
     vpermd %ymm5,%ymm6,%ymm6; vpermps 0x40(%rbx),%ymm5,%ymm5; vaddps %ymm4,%ymm5,%ymm7",
    // x87, legacy SSE and MMX between VEX instructions
    "vmulpd %ymm1,%ymm2,%ymm3; fldl 0x10(%rbx); fstpl 0x18(%rbx); vaddpd %ymm3,%ymm1,%ymm4; \
     addps %xmm1,%xmm3; vaddpd %ymm3,%ymm4,%ymm5; paddb %mm0,%mm1; emms; vxorps %ymm5,%ymm3,%ymm6",
    // equal halves sharing a register, then one of them written
    "vmovaps %ymm1,%ymm2; vmovaps %ymm2,%ymm3; vaddps %ymm1,%ymm1,%ymm1; vaddps %ymm2,%ymm3,%ymm4; \
     vmovaps %ymm4,%ymm2; vsubps %ymm2,%ymm3,%ymm5; vperm2f128 $0x21,%ymm2,%ymm3,%ymm3; \
     vinsertf128 $1,%xmm1,%ymm3,%ymm6; vextractf128 $1,%ymm6,%xmm7; vinsertf128 $0,%xmm1,%ymm6,%ymm6; \
     vaddps %ymm6,%ymm3,%ymm8",
    // more live upper halves than pool registers: evictions
    "vaddps %ymm0,%ymm1,%ymm2; vaddps %ymm2,%ymm3,%ymm4; vaddps %ymm4,%ymm5,%ymm6; \
     vaddps %ymm6,%ymm7,%ymm8; vaddps %ymm8,%ymm9,%ymm10; vaddps %ymm10,%ymm11,%ymm12; \
     vaddps %ymm12,%ymm13,%ymm14; vaddps %ymm14,%ymm15,%ymm0; vfmadd231ps %ymm1,%ymm3,%ymm5; \
     vfmadd231ps %ymm7,%ymm9,%ymm11; vaddps %ymm0,%ymm2,%ymm13; vblendvps %ymm1,%ymm2,%ymm3,%ymm15; \
     vfmadd132pd 0x40(%rsi),%ymm4,%ymm6; vblendps $0x5a,0x60(%rsi),%ymm10,%ymm9; vaddps %ymm15,%ymm9,%ymm1",
    // VEX.128 writes and VZEROUPPER/VZEROALL zero upper halves the pool may hold
    "vaddps %ymm1,%ymm2,%ymm3; vaddps %xmm3,%xmm1,%xmm3; vaddps %ymm3,%ymm1,%ymm4; \
     vmovaps %xmm4,%xmm5; vaddps %ymm5,%ymm5,%ymm6; vzeroupper; vaddps %ymm6,%ymm1,%ymm7; \
     vmovups %ymm1,%ymm8; vaddps %ymm8,%ymm8,%ymm9; vzeroall; vaddps %ymm8,%ymm1,%ymm9; \
     vmovaps %ymm9,%ymm10",
    // memory operands, broadcasts, stores
    "vmovups 0x20(%rsi),%ymm1; vaddps 0x40(%rsi),%ymm1,%ymm2; vmovups %ymm2,0x60(%rdi); \
     vfmadd213pd 0x80(%rsi),%ymm2,%ymm1; vmovups %ymm1,0xa0(%rdi); vbroadcastss 0x4(%rsi),%ymm3; \
     vmulps %ymm3,%ymm1,%ymm4; vbroadcastsd %xmm4,%ymm5; vpaddd %ymm5,%ymm4,%ymm6; \
     vpmovmskb %ymm6,%eax; vmovdqu %ymm6,0xc0(%rdi)",
    // a loop within the block's reach (the copies of each pass come from the state)
    "mov $5,%ecx; 1: vfmadd231ps %ymm1,%ymm2,%ymm3; vaddps %ymm3,%ymm4,%ymm4; add $1,%rax; \
     dec %ecx; jnz 1b; vmovaps %ymm4,%ymm5; vmulps %ymm5,%ymm3,%ymm6",
    // FMA escapes (NaN addends and results: the interpreter) followed by reads of the copies
    "vfmadd231pd %ymm1,%ymm2,%ymm3; vaddpd %ymm3,%ymm1,%ymm4; vfnmadd132ps %ymm4,%ymm2,%ymm1; \
     vaddps %ymm1,%ymm2,%ymm5; vfmsub213ps %ymm5,%ymm5,%ymm5; vmovaps %ymm5,%ymm6; \
     vfmadd231ss %xmm6,%xmm1,%xmm2; vaddps %ymm2,%ymm6,%ymm7; vfnmsub231pd %ymm7,%ymm3,%ymm4",
    // AVXQ (XPERF-AVX): integer lanes writing more upper halves than pool registers (unstored
    // ones evicted), LEA and register MOVs between them, then an interpreter helper, a flags
    // helper (ADC), a store, a VEX.128 write and a load reading them back
    "vpaddw %ymm0,%ymm1,%ymm2; vpsubw %ymm2,%ymm3,%ymm4; vpmaddubsw %ymm4,%ymm5,%ymm6; \
     lea 8(%rax),%rax; vpabsw %ymm6,%ymm7; vpblendw $0x96,%ymm7,%ymm0,%ymm8; mov %rax,%r9; \
     vpsrld $5,%ymm8,%ymm9; vpunpcklqdq %ymm9,%ymm2,%ymm10; vpmulhrsw %ymm10,%ymm4,%ymm11; \
     vpmaxsw %ymm11,%ymm6,%ymm12; vpor %ymm12,%ymm1,%ymm13; vpalignr $7,%ymm13,%ymm3,%ymm14; \
     vpsadbw %ymm14,%ymm12,%ymm15; vpermilps %ymm1,%ymm2,%ymm3; vpaddd %ymm3,%ymm15,%ymm1; \
     adc $1,%r10; vpmaddwd %ymm1,%ymm9,%ymm0; vmovdqu %ymm0,0x20(%rdi); vpaddw %xmm0,%xmm2,%xmm2; \
     vpblendd $0x5c,%ymm2,%ymm13,%ymm5; vpaddb 0x20(%rdi),%ymm5,%ymm6; vmovdqa %ymm6,%ymm7; \
     vpxor %ymm8,%ymm8,%ymm8; vpcmpgtw %ymm7,%ymm11,%ymm8",
    // A NaN-deferred run begins on a VEX register move after unstored upper halves
    // (debug: the run took ACC with them; release: ACC was their only holder)
    "vpaddw %ymm0,%ymm1,%ymm2; vmovaps %ymm3,%ymm4; vaddps %ymm5,%ymm6,%ymm7; \
     vmulps %ymm7,%ymm6,%ymm8; vaddps %ymm8,%ymm1,%ymm9",
    "vpaddw %ymm0,%ymm1,%ymm2; vpaddw %ymm2,%ymm2,%ymm3; vpaddw %ymm3,%ymm3,%ymm4; \
     vpaddw %ymm4,%ymm4,%ymm5; vpaddw %ymm5,%ymm5,%ymm6; vpaddw %ymm6,%ymm6,%ymm7; \
     vmovaps %ymm8,%ymm9; vaddps %ymm10,%ymm11,%ymm12; vmulps %ymm12,%ymm11,%ymm13; \
     vaddps %ymm13,%ymm11,%ymm14",
    // lane operations through the legacy translation with every source shape
    "vpshufd $0x1b,%ymm1,%ymm2; vunpcklps %ymm2,%ymm1,%ymm1; vshufpd $0x5,%ymm1,%ymm2,%ymm3; \
     vpsllq %xmm4,%ymm3,%ymm5; vpaddq 0x20(%rsi),%ymm5,%ymm5; vpsubw %ymm5,%ymm5,%ymm6; \
     vcmpps $1,%ymm6,%ymm1,%ymm7; vminps %ymm7,%ymm1,%ymm8; vsqrtpd %ymm8,%ymm9; \
     vpalignr $3,%ymm9,%ymm1,%ymm10; vandnps %ymm10,%ymm1,%ymm1",
];

#[test]
fn copies_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for (b, body) in BODIES.iter().enumerate() {
        let obj = code_of(body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for seed in 0..6u64 {
            let mut rng = Rng(0x7963_6163_6865 ^ (b as u64 * 977 + seed));
            let mut data = Vec::new();
            let c0 = start(&mut rng, &mut data);
            let mut first: Option<(CpuState, Vec<u8>)> = None;
            for (name, mode, cfg) in modes() {
                let mut c = c0.clone();
                let (exit, mem) = run(code, code.len(), &data, &mut c, mode, cfg);
                assert!(
                    matches!(exit, Exit::Boundary(_)),
                    "{body} [{name}]: {exit:?}"
                );
                match &first {
                    None => first = Some((c, mem)),
                    Some((w, wm)) => {
                        // (MXCSR.DE: generated code raises it with exact_de only)
                        let mut w = w.clone();
                        if !cfg.exact_de {
                            w.mxcsr &= !2;
                            c.mxcsr &= !2;
                        }
                        let mut d = state_diff(&w, &c);
                        if *wm != mem {
                            d += "memory differs\n";
                        }
                        if !d.is_empty() {
                            failures.push(format!("body {b} seed {seed} [{name}]:\n{d}"));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// x87 slow tails emitted inline (their branches' reach, x87_tails_if_far) between
/// VEX lanes that keep upper halves unstored (AVXQ_DEFER). A tail runs at its x87 instruction,
/// so it must store nothing the later lanes left in the pool; each lane reads its destination's
/// upper half from the state before writing it. `n` slow x87 loads (random 80-bit data) move
/// where in the lanes the tails land.
#[test]
fn inline_x87_tails_store_no_deferred_halves() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    for n in 1..=16usize {
        let mut body: Vec<String> = (0..n)
            .map(|j| format!("fldt {}(%rsi); fstp %st(0)", 0x10 * j + 0x100))
            .collect();
        for k in 0..(62 - 2 * n).min(40) {
            let (d, s) = (k % 14 + 1, (k * 5 + 3) % 16);
            body.push(format!("vpmaddubsw %ymm{s},%ymm{d},%ymm{d}"));
        }
        body.push("vmovdqu %ymm1,0x20(%rdi)".into());
        let body = body.join("; ");
        let obj = code_of(&body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for seed in 0..3u64 {
            let mut rng = Rng(0x0078_3837_7461 ^ (n as u64 * 131 + seed));
            let mut data = Vec::new();
            let c0 = start(&mut rng, &mut data);
            let mut want = c0.clone();
            let (exit, wmem) = run(
                code,
                code.len(),
                &data,
                &mut want,
                Mode::Interp,
                Config::default(),
            );
            assert!(
                matches!(exit, Exit::Boundary(_)),
                "n {n} [interp]: {exit:?}"
            );
            for (name, mode, cfg) in modes().into_iter().skip(1) {
                let mut c = c0.clone();
                let (exit, mem) = run(code, code.len(), &data, &mut c, mode, cfg);
                assert!(
                    matches!(exit, Exit::Boundary(_)),
                    "n {n} [{name}]: {exit:?}"
                );
                let mut w = want.clone();
                w.mxcsr &= !2;
                c.mxcsr &= !2;
                let mut d = state_diff(&w, &c);
                if wmem != mem {
                    d += "memory differs\n";
                }
                if !d.is_empty() {
                    failures.push(format!("n {n} seed {seed} [{name}]:\n{d}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A tier-1 region's out-of-line path (Config::region_max) that
/// ends on a VEX lane which leaves its upper half unstored (AVXQ_DEFER) and links to where it
/// stopped: the link must store the half, which the next path's start (the fork's state) would
/// otherwise drop. The path stops before an x87 instruction or an MMX one, after a lane, a lane
/// pair, or a lane and a VEX register move; the code past the link reads the halves.
#[test]
fn region_path_ends_store_deferred_halves() {
    use vmmate_x86::jit::{AVXQ_ALL, REGION_DEFAULT, REGIONS};
    fault::install_guest_faults();
    let _g = testkit::lock();
    // (path A, the first fork's, stops before what a region does not hold, an x87 or MMX
    // instruction, and links to it; path B, translated after it, starts from its fork's state)
    let bodies = [
        "mov $9,%ecx; 1: test $1,%cl; jnz 3f; test $2,%cl; jnz 5f; vpaddw %ymm1,%ymm2,%ymm3; \
         2: dec %ecx; jnz 1b; jmp 9f; \
         3: vpmaddubsw %ymm4,%ymm5,%ymm6; fldz; fstp %st(0); vpaddw %ymm6,%ymm1,%ymm7; jmp 2b; \
         5: vpsubw %ymm1,%ymm2,%ymm3; jmp 2b; 9:",
        "mov $9,%ecx; 1: test $1,%cl; jnz 3f; test $2,%cl; jnz 5f; vpaddw %ymm1,%ymm2,%ymm3; \
         2: dec %ecx; jnz 1b; jmp 9f; \
         3: vpabsw %ymm4,%ymm6; vpmaddubsw %ymm6,%ymm5,%ymm8; paddw %mm0,%mm1; emms; \
         vpaddw %ymm8,%ymm6,%ymm7; jmp 2b; 5: vpsubw %ymm1,%ymm2,%ymm3; jmp 2b; 9:",
        "mov $9,%ecx; 1: test $4,%cl; jnz 4f; test $1,%cl; jnz 3f; vpaddw %ymm1,%ymm2,%ymm3; \
         2: dec %ecx; jnz 1b; jmp 9f; \
         3: vpmaddubsw %ymm4,%ymm5,%ymm6; vmovdqa %ymm6,%ymm9; fld1; fstp %st(0); \
         vpaddw %ymm9,%ymm6,%ymm7; jmp 2b; 4: vpsubw %ymm7,%ymm6,%ymm3; jmp 2b; 9:",
    ];
    let both = |cap: usize| Config {
        region_max: cap,
        avxq: AVXQ_ALL,
        ..Config::default()
    };
    let cfgs = [
        (
            "region",
            Config {
                region_max: REGION_DEFAULT,
                ..Config::default()
            },
        ),
        (
            "avxq",
            Config {
                avxq: AVXQ_ALL,
                ..Config::default()
            },
        ),
        ("region,avxq", both(REGION_DEFAULT)),
        ("region 16,avxq", both(16)),
        (
            "every,ic,region,avxq",
            Config::default()
                .with_levers("every,ic,region,avxq")
                .unwrap(),
        ),
        (
            "every,ic,fault_flags,region,avxq,dispatch2",
            Config::default()
                .with_levers("every,ic,fault_flags,region,avxq,dispatch2")
                .unwrap(),
        ),
    ];
    let mut failures = Vec::new();
    for (b, body) in bodies.iter().enumerate() {
        let obj = code_of(body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for seed in 0..3u64 {
            let mut rng = Rng(0x0052_4d31 ^ (b as u64 * 389 + seed));
            let mut data = Vec::new();
            let c0 = start(&mut rng, &mut data);
            let mut want = c0.clone();
            let (exit, wmem) = run(
                code,
                code.len(),
                &data,
                &mut want,
                Mode::Interp,
                Config::default(),
            );
            assert!(
                matches!(exit, Exit::Boundary(_)),
                "body {b} [interp]: {exit:?}"
            );
            for (name, cfg) in &cfgs {
                let r0 = REGIONS.load(Ordering::Relaxed);
                let mut c = c0.clone();
                let (exit, mem) = run(code, code.len(), &data, &mut c, Mode::Jit, *cfg);
                assert!(
                    matches!(exit, Exit::Boundary(_)),
                    "body {b} [{name}]: {exit:?}"
                );
                // (the tier-2 pass, VMMATE_X86_TIER2_FORCE or the tier2 lever: tier 2 owns the
                // loop, so no tier-1 region forms; the state is still compared)
                if cfg.region_max != 0
                    && std::env::var_os("TIER2_PASS").is_none()
                    && !tier2_forced()
                {
                    assert!(
                        REGIONS.load(Ordering::Relaxed) > r0,
                        "body {b} [{name}]: no region"
                    );
                }
                let mut w = want.clone();
                w.mxcsr &= !2;
                c.mxcsr &= !2;
                let mut d = state_diff(&w, &c);
                if wmem != mem {
                    d += "memory differs\n";
                }
                if !d.is_empty() {
                    failures.push(format!("body {b} seed {seed} [{name}]:\n{d}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// FMA with exact DE: inf * 0 with a denormal addend is invalid (IE) and raises no DE, in
/// the interpreter and in generated code (whose escape leaves DE to the interpreter).
#[test]
fn fma_invalid_lane_raises_no_de() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let exact = Config {
        exact_de: true,
        ..Config::default()
    };
    for body in [
        "vfmadd231ps %xmm1,%xmm2,%xmm0",
        "vfmadd231ps %ymm1,%ymm2,%ymm0",
        "vfmadd213pd %ymm1,%ymm2,%ymm0",
        "vfmadd231ss %xmm1,%xmm2,%xmm0",
        "vfnmadd231pd %xmm1,%xmm2,%xmm0",
    ] {
        let obj = code_of(body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        let mut c0 = testkit::random_snap(&mut Rng(1), 4096).to_cpu(0);
        // lane 0 (and the upper half's lane 0): a = inf, b = 0, c = the smallest denormal,
        // in whichever registers the order makes the product and the addend
        let dbl = body.contains("pd");
        let (inf, den) = if dbl {
            (0x7ff0_0000_0000_0000u64, 1u64)
        } else {
            (0x7f80_0000u64, 1u64)
        };
        let (x1, x2, x0) = if body.contains("213") {
            (den, inf, 0)
        } else {
            (inf, 0, den)
        };
        for k in 0..16 {
            c0.xmm[k] = [0, 0];
            c0.ymmh[k] = [0, 0];
        }
        c0.xmm[1] = [x1, 0];
        c0.xmm[2] = [x2, 0];
        c0.xmm[0] = [x0, 0];
        c0.ymmh[1] = [x1, 0];
        c0.ymmh[2] = [x2, 0];
        c0.ymmh[0] = [x0, 0];
        c0.mxcsr = 0x1f80;
        let data = vec![0u8; 4096];
        let mut want = c0.clone();
        run(
            code,
            code.len(),
            &data,
            &mut want,
            Mode::Interp,
            Config::default(),
        );
        assert_eq!(want.mxcsr & 3, 1, "{body}: the interpreter raises IE only");
        let mut got = c0.clone();
        run(code, code.len(), &data, &mut got, Mode::Jit, exact);
        let d = state_diff(&want, &got);
        assert!(d.is_empty(), "{body}:\n{d}");
    }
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

/// A guest fault after a run that wrote upper halves into the pool: the state at the fault
/// (RIP at the faulting instruction) is the interpreter's after the instructions before it.
#[test]
fn faults_see_the_upper_halves() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // (the float run; then AVXQ's three-operand integer lanes, whose upper halves stay
    // unstored until the faulting instruction)
    for prefix in [
        "vaddps %ymm1,%ymm2,%ymm3; vmulps %ymm3,%ymm3,%ymm4; vmovaps %ymm4,%ymm5; \
         add $8,%rax; vfmadd231ps %ymm5,%ymm1,%ymm6; vinsertf128 $1,%xmm2,%ymm7,%ymm7; \
         vblendps $0x33,%ymm6,%ymm4,%ymm8",
        "vpaddw %ymm1,%ymm2,%ymm3; vpmaddubsw %ymm3,%ymm3,%ymm4; vmovdqa %ymm4,%ymm5; \
         lea 8(%rax),%rax; vpabsw %ymm5,%ymm6; vpblendw $0x33,%ymm6,%ymm4,%ymm8; \
         vpslld $3,%ymm8,%ymm7",
    ] {
        faults_after(prefix);
    }
}

fn faults_after(prefix: &str) {
    // (RBX = the inaccessible page; RSI + 1 is not 32-byte aligned)
    let faulting = [
        ("generated code", "vmovups (%rbx),%ymm9", Fault::PageFault),
        (
            "generated store",
            "vmovups %ymm4,0x20(%rbx)",
            Fault::PageFault,
        ),
        ("helper", "vpermilps (%rbx),%ymm1,%ymm9", Fault::PageFault),
        (
            "VPERMPS memory operand",
            "vpermps (%rbx),%ymm1,%ymm9",
            Fault::PageFault,
        ),
        (
            "#GP check",
            "vmovaps 1(%rsi),%ymm9",
            Fault::GeneralProtection,
        ),
        (
            "FMA memory operand",
            "vfmadd213ps 0x40(%rbx),%ymm3,%ymm4",
            Fault::PageFault,
        ),
    ];
    for (what, f, kind) in faulting {
        let obj = code_of(&format!(
            "{prefix}; .globl _f; _f: {f}; vaddps %ymm4,%ymm4,%ymm4"
        ));
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        let at = obj.sym("f") - obj.sym("t");
        for seed in 0..4u64 {
            let mut rng = Rng(0x0066_6175_6c74 + seed);
            let mut data = Vec::new();
            let mut c0 = start(&mut rng, &mut data);
            c0.gpr[reg::RBX] = bad_page();
            for (name, mode, cfg) in modes().into_iter().skip(1) {
                let mut jit = c0.clone();
                let (exit, _) = run(code, code.len(), &data, &mut jit, mode, cfg);
                assert_eq!(exit, Exit::Fault(kind), "{what} [{name}]");
                let mut want = c0.clone();
                let (exit, _) = run(code, at, &data, &mut want, Mode::Interp, Config::default());
                assert!(matches!(exit, Exit::Boundary(_)));
                // (DE: only exact_de raises it in generated code)
                want.mxcsr &= !2;
                jit.mxcsr &= !2;
                let d = state_diff(&want, &jit);
                assert!(d.is_empty(), "{what} seed {seed} [{name}]:\n{d}");
            }
        }
    }
}

/// A store from a run that holds copies, to the code page the block was translated from: the
/// write faults (smc), the handler drops the page's translations and resumes the store, and
/// the block goes on with its copies.
#[test]
fn a_write_to_the_code_page_keeps_the_copies() {
    fault::install_guest_faults();
    smc::enable();
    let _g = testkit::lock();
    // (RBX = the code page + 0x800, written while its block runs)
    let body = "vaddps %ymm1,%ymm2,%ymm3; vmulps %ymm3,%ymm3,%ymm4; vmovups %ymm4,(%rbx); \
                vaddps %ymm4,%ymm3,%ymm5; vmovups %ymm5,0x20(%rbx); vfmadd231ps %ymm5,%ymm4,%ymm3; \
                vmovaps %ymm3,%ymm6";
    let obj = code_of(body);
    let code = &obj.text[obj.sym("t")..obj.sym("end")];
    let w = testkit::window();
    for seed in 0..4u64 {
        let mut rng = Rng(0x0073_6d63 + seed);
        let mut data = Vec::new();
        let mut c0 = start(&mut rng, &mut data);
        c0.gpr[reg::RBX] = w.code + 0x800;
        let mut want = c0.clone();
        run(
            code,
            code.len(),
            &data,
            &mut want,
            Mode::Interp,
            Config::default(),
        );
        let faults = smc::WRITE_FAULTS.load(Ordering::Relaxed);
        let mut jit = c0.clone();
        let (exit, _) = run(
            code,
            code.len(),
            &data,
            &mut jit,
            Mode::Jit,
            Config::default(),
        );
        assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
        assert!(
            smc::WRITE_FAULTS.load(Ordering::Relaxed) > faults,
            "the store did not fault on the protected code page"
        );
        want.mxcsr &= !2;
        jit.mxcsr &= !2;
        let d = state_diff(&want, &jit);
        assert!(d.is_empty(), "seed {seed}:\n{d}");
    }
}

static SIGNALS: AtomicU64 = AtomicU64::new(0);

extern "C" fn busy_handler(_: libc::c_int) {
    // vector and float work of its own (the kernel restores the interrupted registers)
    let mut v = [1.5f64; 8];
    for (k, x) in v.iter_mut().enumerate() {
        *x = std::hint::black_box(*x * 3.25 + k as f64);
    }
    std::hint::black_box(v);
    SIGNALS.fetch_add(1, Ordering::Relaxed);
}

/// Signals delivered while a loop keeps upper halves in the pool (each lands somewhere in its
/// generated code) change nothing.
#[test]
fn signals_mid_run_leave_the_copies() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // SAFETY: installing a handler for SIGUSR2, which nothing else in this binary uses.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = busy_handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut());
    }
    // finite operands of moderate size: no escapes, no overflow in 200 K passes
    let body = "mov $0x3f000000,%eax; vmovd %eax,%xmm1; vbroadcastss %xmm1,%ymm1; \
                mov $0x3e800000,%eax; vmovd %eax,%xmm2; vbroadcastss %xmm2,%ymm2; \
                vxorps %ymm3,%ymm3,%ymm3; vxorps %ymm4,%ymm4,%ymm4; mov $200000,%ecx; \
                1: vfmadd231ps %ymm1,%ymm2,%ymm3; vmulps %ymm1,%ymm3,%ymm3; vaddps %ymm3,%ymm4,%ymm4; \
                vmulps %ymm2,%ymm4,%ymm4; dec %ecx; jnz 1b";
    let obj = code_of(body);
    let code = &obj.text[obj.sym("t")..obj.sym("end")];
    let mut rng = Rng(0x0073_6967);
    let mut data = Vec::new();
    let c0 = start(&mut rng, &mut data);
    let mut want = c0.clone();
    run(
        code,
        code.len(),
        &data,
        &mut want,
        Mode::Jit,
        Config::default(),
    );
    // the same run with a thread signalling this one every 20 µs. Under host load the
    // signaller may not be scheduled before a short run ends ("no signal landed"),
    // so wait until it is delivering, then repeat the run (each one must match) until a
    // signal landed between its start and its end, within a bounded time.
    // SAFETY: pthread_self is always valid.
    let me = unsafe { libc::pthread_self() } as usize;
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let before = SIGNALS.load(Ordering::Relaxed);
    let t = std::thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            // SAFETY: the target thread outlives this loop (joined below).
            unsafe { libc::pthread_kill(me as libc::pthread_t, libc::SIGUSR2) };
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while SIGNALS.load(Ordering::Relaxed) == before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut runs = 0u32;
    let mut mid_run = 0u64;
    while mid_run == 0 && std::time::Instant::now() < deadline {
        let mut got = c0.clone();
        let s0 = SIGNALS.load(Ordering::Relaxed);
        run(
            code,
            code.len(),
            &data,
            &mut got,
            Mode::Jit,
            Config::default(),
        );
        mid_run = SIGNALS.load(Ordering::Relaxed) - s0;
        runs += 1;
        let d = state_diff(&want, &got);
        assert!(d.is_empty(), "run {runs} ({mid_run} signals mid-run):\n{d}");
    }
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    assert!(
        mid_run > 0,
        "no signal landed mid-run in {runs} runs within 60 s"
    );
    // and the interpreter agrees with the undisturbed run
    let mut interp = c0.clone();
    run(
        code,
        code.len(),
        &data,
        &mut interp,
        Mode::Interp,
        Config::default(),
    );
    interp.mxcsr &= !2;
    want.mxcsr &= !2;
    let d = state_diff(&interp, &want);
    assert!(d.is_empty(), "{d}");
}
