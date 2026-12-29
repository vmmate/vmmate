//! OPT-X64 S1 Slice 2 targeted tests (plan-v2 §4.1 item 2):
//! 1. `vra=true` with `ywb=false` fallbacks (`clobbers_low_pool` + `vra_low_evict` independent of
//!    `cfg.ywb` and `has_dirty`).
//! 2. `vra=true` with `mmxv=false` (`mmx_body` migrated paths, incl. `cvtps2pi`/`cvttps2pi` under
//!    nearest and directed MXCSR.RC).
//! 3. Mixed f32/f64 deferred NaN run touching 10 YMM values, asserting `DEFER_RETRIES` does not
//!    increase and matching the interpreter bit for bit.
//! 4. `nan_fixup2` with 8 dirty YMM uppers and `fp_exceptions` on (both masked NaN fixup and
//!    unmasked IOE trap), asserting `YWB_RETRIES` does not increase and matching the interpreter.
//! 5. Migrated VEX forms (`L3::Pack`/`Pshufb`/`Phadd`, `Vperm(4)`, `Vpermil(8)`, `P4` var shifts,
//!    `Movmsk`, `Addsub`, `Cvtpd2dq`, `Vzero`, `maddubs_keep` reg/mem/adjacent/dest==mul) under
//!    `vra=true` against the interpreter.

use std::sync::atomic::Ordering;
use vmmate_x86::fpx;
use vmmate_x86::jit::{
    AVXQ_ALL, Config, DEFER_RETRIES, DEFER_RUNS, STATEMAP_CHECKED, STATEMAP_RETRIES, YWB_RETRIES,
    fault, set_statemap_check,
};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const S32: &[u32] = &[
    0x7fc0_0000, // QNaN
    0xffc0_0000, // -QNaN (x86 indefinite)
    0x7fe1_2345, // QNaN payload
    0xff91_0001, // SNaN
    0x7f80_0000, // +inf
    0xff80_0000, // -inf
    0x0000_0000,
    0x8000_0000,
    0x0000_0001, // denormal
    0x3f80_0000, // 1.0
    0xbf80_0000, // -1.0
    0x4040_0000, // 3.0
];

const S64: &[u64] = &[
    0x7ff8_0000_0000_0000,
    0xfff8_0000_0000_0000,
    0x7ffc_0000_1234_0000,
    0xfff4_0000_0000_0001,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0,
    1,
    0x3ff0_0000_0000_0000,
    0xbff0_0000_0000_0000,
    0x4008_0000_0000_0000,
];

fn special(rng: &mut Rng, nan_rate: u64) -> u64 {
    if nan_rate > 0 && rng.below(nan_rate) == 0 {
        match rng.below(3) {
            0 => *rng.pick(S64),
            1 => *rng.pick(S32) as u64 | (*rng.pick(S32) as u64) << 32,
            _ => *rng.pick(S32) as u64 | (0x3f80_0000 + rng.below(0x0100_0000)) << 32,
        }
    } else {
        match rng.below(3) {
            0 => rng.u64(),
            1 => {
                (0x3f80_0000 + rng.below(0x0100_0000))
                    | (0x3f80_0000 + rng.below(0x0100_0000)) << 32
            }
            _ => 0x3ff0_0000_0000_0000 + rng.below(1 << 52),
        }
    }
}

fn mk_state(rng: &mut Rng, nan_rate: u64) -> (CpuState, Vec<u8>) {
    let mut data = Vec::with_capacity(4096);
    while data.len() < 4096 {
        data.extend_from_slice(&special(rng, nan_rate).to_le_bytes());
    }
    let snap = testkit::random_snap(rng, data.len() as u64);
    let mut c = snap.to_cpu(0);
    for k in 0..16 {
        c.xmm[k] = [special(rng, nan_rate), special(rng, nan_rate)];
        c.ymmh[k] = [special(rng, nan_rate), special(rng, nan_rate)];
    }
    (c, data)
}

fn assemble(body: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"))
}

fn run_one(
    obj: &testkit::Object,
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let code = obj.func("t");
    let stop = obj.sym("end") - obj.sym("t");
    let w = testkit::window();
    // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + stop as u64);
    c.rip = w.code;
    // SAFETY: snippet only addresses window data through RBX/RSI/RDI.
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe {
        std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len());
    }
    (exit, out)
}

fn assert_eq_interp(
    label: &str,
    obj: &testkit::Object,
    init: &CpuState,
    data: &[u8],
    cfg: Config,
    check_mxcsr: bool,
) {
    let mut ic = init.clone();
    let (ie, id) = run_one(obj, data, &mut ic, Mode::Interp, Config::default());
    let mut jc = init.clone();
    let (je, jd) = run_one(obj, data, &mut jc, Mode::Jit, cfg);
    assert_eq!(
        je, ie,
        "{label}: exit mismatch (jit {je:?} vs interp {ie:?})"
    );
    if !check_mxcsr {
        jc.mxcsr = (jc.mxcsr & !0x3f) | (ic.mxcsr & 0x3f);
    } else if !cfg.exact_de {
        // Without Config::exact_de, ARM64 does not set MXCSR.DE (bit 1); check IE/ZE/OE/UE/PE exact.
        jc.mxcsr = (jc.mxcsr & !0x02) | (ic.mxcsr & 0x02);
    }
    assert_eq!(jc.rip, ic.rip, "{label}: rip mismatch");
    assert_eq!(jc.gpr, ic.gpr, "{label}: gpr mismatch");
    assert_eq!(
        jc.flags.rflags() & fl::ARITH,
        ic.flags.rflags() & fl::ARITH,
        "{label}: flags mismatch"
    );
    assert_eq!(
        jc.mxcsr, ic.mxcsr,
        "{label}: mxcsr mismatch ({:#x} vs {:#x})",
        jc.mxcsr, ic.mxcsr
    );
    assert_eq!(jc.xmm, ic.xmm, "{label}: xmm mismatch");
    assert_eq!(jc.ymmh, ic.ymmh, "{label}: ymmh mismatch");
    assert_eq!(jc.x87.exact_m, ic.x87.exact_m, "{label}: mmx mismatch");
    assert_eq!(jd, id, "{label}: memory mismatch");
}

/// Plan §4.1 item 2: `vra=true` with `ywb=false` fallbacks (both clean and AVXQ_DEFER dirty copies
/// across `clobbers_low_pool` ops: `lanes()`, direct `sse()`, `vptest`, `vpcmpistri`, `vcvtps2dq`,
/// `vdpps`, `de_check`).
#[test]
fn vra_ywb_off_fallbacks_match_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        // Fill YCache with clean + AVXQ_DEFER dirty copies, then run lanes() & sse() fallbacks.
        "vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm3,%ymm2,%ymm2; vpaddd %ymm5,%ymm4,%ymm4; \
         vpxor %ymm7,%ymm6,%ymm6; vshufps $0x1b,%ymm0,%ymm2,%ymm8; vpshufd $0x4e,%ymm4,%ymm9; \
         vpermilps $0x93,%ymm6,%ymm10; vsqrtps %ymm8,%ymm11; vmovq %xmm0,%rax; \
         vcomisd %xmm2,%xmm4; vcvtdq2pd %xmm6,%xmm12; vmovd %xmm1,%ecx; \
         vpaddd %ymm0,%ymm2,%ymm13; vpaddd %ymm4,%ymm6,%ymm14; \
         vmovdqu %ymm8,0x40(%rdi); vmovdqu %ymm9,0x60(%rdi); vmovdqu %ymm13,0x80(%rdi)",
        // vptest, vtestps, vpcmpistri, vcvtps2dq, vdpps with live YMM copies before and after.
        "vpaddq %ymm1,%ymm0,%ymm0; vpsubd %ymm3,%ymm2,%ymm2; vpaddw %ymm5,%ymm4,%ymm4; \
         vptest %ymm0,%ymm2; setz %al; vtestps %ymm2,%ymm4; setc %dl; \
         vpcmpistri $0x08,%xmm0,%xmm2; mov %ecx,%r8d; \
         vcvtps2dq %ymm4,%ymm6; vdpps $0xf1,%ymm0,%ymm2,%ymm7; \
         vpaddq %ymm0,%ymm6,%ymm8; vpaddd %ymm2,%ymm7,%ymm9; \
         vmovdqu %ymm8,0x40(%rdi); vmovdqu %ymm9,0x60(%rdi)",
        // exact_de de_check VEX forms with live YMM copies and ywb=false.
        "vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm3,%ymm2,%ymm2; \
         vcvtps2pd %xmm0,%ymm4; vaddsubps %ymm0,%ymm2,%ymm5; vhaddpd %ymm2,%ymm4,%ymm6; \
         vcvtpd2ps %ymm6,%xmm7; vcvtps2ph $0,%ymm5,%xmm8; \
         vaddps %ymm0,%ymm2,%ymm9; vfmadd231ps %ymm4,%ymm5,%ymm9; \
         vpaddd %ymm0,%ymm2,%ymm10; vmovdqu %ymm9,0x40(%rdi); vmovdqu %ymm10,0x60(%rdi)",
    ];
    let cfgs = [
        (
            "vra-noywb-default",
            Config {
                vra: true,
                ywb: false,
                ..Config::default()
            },
        ),
        (
            "vra-noywb-avxq-native",
            Config {
                vra: true,
                ywb: false,
                avxq: AVXQ_ALL,
                native_forms: true,
                ..Config::default()
            },
        ),
        (
            "vra-noywb-exactde",
            Config {
                vra: true,
                ywb: false,
                avxq: AVXQ_ALL,
                native_forms: true,
                exact_de: true,
                ..Config::default()
            },
        ),
    ];
    for (bi, body) in bodies.iter().enumerate() {
        let obj = assemble(body);
        for seed in 1..=4u64 {
            let mut rng = Rng((seed * 0x517c_c1b7) ^ bi as u64);
            let (init, data) = mk_state(&mut rng, 4);
            for (name, cfg) in cfgs {
                assert_eq_interp(
                    &format!("{name} body#{bi} seed {seed}"),
                    &obj,
                    &init,
                    &data,
                    cfg,
                    cfg.exact_de,
                );
            }
        }
    }
}

/// Plan §4.1 item 2: `vra=true` with `mmxv=false` (`mmx_body` path, all migrated ops + `cvtps2pi`
/// under nearest and directed MXCSR.RC, plus mixed AVX/MMX).
#[test]
fn vra_mmxv_off_mmx_body_matches_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "movq 0x40(%rsi),%mm0; movq 0x48(%rsi),%mm1; movq 0x50(%rsi),%mm2; \
                psignb %mm1,%mm0; psignw 0x58(%rsi),%mm1; psignd %mm2,%mm0; \
                pmaddubsw %mm1,%mm0; pmaddubsw 0x60(%rsi),%mm2; \
                phaddsw %mm2,%mm0; phsubw %mm0,%mm1; phsubd 0x68(%rsi),%mm2; phsubsw %mm1,%mm2; \
                pshufb %mm0,%mm1; pshufb 0x70(%rsi),%mm2; \
                cvtps2pi %xmm0,%mm3; cvttps2pi 0x78(%rsi),%mm4; cvtps2pi 0x80(%rsi),%mm5; \
                paddw %mm3,%mm4; paddw %mm4,%mm5; \
                movq %mm0,0x40(%rdi); movq %mm1,0x48(%rdi); movq %mm2,0x50(%rdi); \
                movq %mm5,0x58(%rdi)";
    // Mix AVX YMM copies right before mmx_body to verify YCache + mmx_body interaction.
    let mixed = "vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm3,%ymm2,%ymm2; \
                 movq 0x40(%rsi),%mm0; movq 0x48(%rsi),%mm1; \
                 psignb %mm1,%mm0; pmaddubsw %mm1,%mm0; phsubsw %mm1,%mm0; pshufb %mm1,%mm0; \
                 cvtps2pi %xmm4,%mm2; paddw %mm0,%mm2; movq %mm2,0x60(%rdi); \
                 emms; vpaddd %ymm0,%ymm2,%ymm4; vmovdqu %ymm4,0x80(%rdi)";
    let cfgs = [
        (
            "vra-nommxv",
            Config {
                vra: true,
                mmxv: false,
                mmx_lazy: true,
                ..Config::default()
            },
        ),
        (
            "vra-nommxv-ywb",
            Config {
                vra: true,
                mmxv: false,
                mmx_lazy: true,
                statemap: true,
                ywb: true,
                avxq: AVXQ_ALL,
                ..Config::default()
            },
        ),
    ];
    for (bi, src) in [body, mixed].iter().enumerate() {
        let obj = assemble(src);
        for (seed, mxcsr) in [(1u64, 0x1f80u32), (2, 0x3f80), (3, 0x5f80), (4, 0x7f80)] {
            let mut rng = Rng((seed * 0x9e37_79b9) ^ bi as u64);
            let (mut init, data) = mk_state(&mut rng, 4);
            init.mxcsr = mxcsr;
            for (name, cfg) in cfgs {
                assert_eq_interp(
                    &format!("{name} body#{bi} rc={mxcsr:#x}"),
                    &obj,
                    &init,
                    &data,
                    cfg,
                    false,
                );
            }
        }
    }
}

/// Plan §4.1 item 2: mixed f32/f64 deferred NaN run touching 10 YMM values, asserting
/// `DEFER_RETRIES` does not increase and matching the interpreter (both fast path and NaN replay).
#[test]
fn vra_mixed_f32_f64_defer_10_ymms_zero_retries() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // 10 YMM values (ymm0..ymm9) live across an f32 deferred run containing interspersed f64 ops
    // 10 YMM values (ymm0..ymm9) live across an f32 deferred run followed immediately by an f64
    // deferred run (each with defs > 2 * saves and non-zero save_hi so run_begin/run_replays VT
    // paths and defer_acc/acc_nan VB paths both execute), with both ordinary and NaN inputs.
    let body = "vaddps %ymm1,%ymm0,%ymm10; vmulps %ymm2,%ymm10,%ymm10; \
                vsubps %ymm3,%ymm10,%ymm10; vaddps %ymm4,%ymm10,%ymm10; \
                vmulps %ymm5,%ymm10,%ymm0; vaddps %ymm6,%ymm0,%ymm10; \
                vaddpd %ymm7,%ymm8,%ymm11; vmulpd %ymm9,%ymm11,%ymm11; \
                vsubpd %ymm1,%ymm11,%ymm11; vaddpd %ymm2,%ymm11,%ymm11; \
                vmulpd %ymm3,%ymm11,%ymm7; vaddpd %ymm4,%ymm7,%ymm11; \
                vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm7,0x20(%rdi); \
                vmovdqu %ymm10,0x40(%rdi); vmovdqu %ymm11,0x60(%rdi)";
    let obj = assemble(body);
    for nan_acc2 in [false, true] {
        let cfg = Config {
            vra: true,
            nan_defer: true,
            nan_acc2,
            exact_nan: true,
            avxq: AVXQ_ALL,
            statemap: true,
            ywb: true,
            ..Config::default()
        };
        let runs0 = DEFER_RUNS.load(Ordering::Relaxed);
        let retries0 = DEFER_RETRIES.load(Ordering::Relaxed);
        for (seed, nan_rate) in [(1u64, 0u64), (2, 2), (3, 3), (4, 1)] {
            let mut rng = Rng((seed * 0x2545_f491) ^ nan_acc2 as u64);
            let (mut init, data) = mk_state(&mut rng, nan_rate);
            if seed == 4 {
                // Force NaNs in both the f32 and f64 runs so both rollbacks + replays run.
                init.ymmh[3][0] = (0x7fc0_0000u64 << 32) | 0x3f80_0000;
                init.ymmh[9][0] = 0x7ff8_0000_0000_0001;
            }
            assert_eq_interp(
                &format!("vra-defer nan_acc2={nan_acc2} seed={seed}"),
                &obj,
                &init,
                &data,
                cfg,
                true,
            );
        }
        let runs1 = DEFER_RUNS.load(Ordering::Relaxed);
        let retries1 = DEFER_RETRIES.load(Ordering::Relaxed);
        assert!(
            runs1 >= runs0 + 2,
            "expected both f32 and f64 deferred runs to execute (nan_acc2={nan_acc2}, delta={})",
            runs1 - runs0
        );
        assert_eq!(
            retries1, retries0,
            "DEFER_RETRIES increased from {retries0} to {retries1} (nan_acc2={nan_acc2})"
        );
    }
}

/// Plan §4.1 item 2: `nan_fixup2` with 8 dirty YMM uppers and `fp_exceptions` on, asserting
/// `YWB_RETRIES` does not increase and matching the interpreter (both masked NaN fixup and
/// unmasked IOE trap).
#[test]
fn vra_nan_fixup2_with_8_dirty_uppers_and_fp_exceptions_zero_retries() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // Make 8 dirty YMM uppers (ymm0..ymm7), then run 256-bit vaddps/vsubpd/vmulps (nan_fixup2
    // via nan_defer=false) with NaN operands/inf-inf, then store all 8 dirty uppers to verify
    // FRAME_NAN save/restore and overlap flush kept every single upper half intact.
    let body = "vpaddd %ymm8,%ymm0,%ymm0; vpaddd %ymm9,%ymm1,%ymm1; \
                vpaddd %ymm10,%ymm2,%ymm2; vpaddd %ymm11,%ymm3,%ymm3; \
                vpaddd %ymm12,%ymm4,%ymm4; vpaddd %ymm13,%ymm5,%ymm5; \
                vpaddd %ymm14,%ymm6,%ymm6; vpaddd %ymm15,%ymm7,%ymm7; \
                vaddps %ymm9,%ymm8,%ymm10; vsubpd %ymm11,%ymm12,%ymm13; \
                vmulps %ymm14,%ymm15,%ymm14; \
                vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm1,0x20(%rdi); \
                vmovdqu %ymm2,0x40(%rdi); vmovdqu %ymm3,0x60(%rdi); \
                vmovdqu %ymm4,0x80(%rdi); vmovdqu %ymm5,0xa0(%rdi); \
                vmovdqu %ymm6,0xc0(%rdi); vmovdqu %ymm7,0xe0(%rdi); \
                vmovdqu %ymm10,0x100(%rdi); vmovdqu %ymm13,0x120(%rdi); vmovdqu %ymm14,0x140(%rdi)";
    let obj = assemble(body);
    let cfg = Config {
        vra: true,
        statemap: true,
        ywb: true,
        avxq: AVXQ_ALL,
        nan_defer: false,
        exact_nan: true,
        fp_exceptions: fpx::Switch::On,
        ..Config::default()
    };
    let retries0 = YWB_RETRIES.load(Ordering::Relaxed);
    for (seed, mxcsr) in [
        (1u64, 0x1f80u32), // all masked: takes nan_fixup2 -> FRAME_NAN -> b ret
        (2, 0x1f80),       // SNaN + QNaN in both lanes
        (3, 0x1f00),       // IM unmasked: FPCR.IOE traps on invalid op with dirty uppers
    ] {
        let mut rng = Rng(seed * 0x6a09_e667);
        let (mut init, data) = mk_state(&mut rng, 0);
        init.mxcsr = mxcsr;
        // Inject inf - inf and NaN payloads in ymm8..ymm15 so nan_fixup2 is guaranteed taken.
        init.xmm[8] = [0x7f80_0000_7fc0_1234, 0xff80_0000_3f80_0000];
        init.ymmh[8] = [0x7f80_0000_7f80_0000, 0x7fa0_0005_3f80_0000];
        init.xmm[9] = [0xff80_0000_3f80_0000, 0x7f80_0000_7fc0_0001];
        init.ymmh[9] = [0xff80_0000_ff80_0000, 0x3f80_0000_ff90_0002];
        init.xmm[11] = [0x7ff0_0000_0000_0000, 0x7ff8_0000_0000_0007];
        init.ymmh[11] = [0x7ff0_0000_0000_0000, 0xfff4_0000_0000_0003];
        init.xmm[12] = [0x7ff0_0000_0000_0000, 0x3ff0_0000_0000_0000];
        init.ymmh[12] = [0x7ff0_0000_0000_0000, 0x3ff0_0000_0000_0000];
        assert_eq_interp(
            &format!("vra-nanfixup2-fpx seed={seed} mxcsr={mxcsr:#x}"),
            &obj,
            &init,
            &data,
            cfg,
            true,
        );
    }
    let retries1 = YWB_RETRIES.load(Ordering::Relaxed);
    assert_eq!(
        retries1, retries0,
        "YWB_RETRIES increased from {retries0} to {retries1}"
    );
}

/// 9 dirty YMM uppers + 256-bit and 128-bit memory `nan_fixup2`/`nan_fixup`
/// (guaranteeing `sc` overlap flush + narrowed `st_stub` bounds entry) with
/// `set_statemap_check(Some(true))` and an `FPCR.IOE` trap *inside* the fixup stub (masked QNaN
/// in lane 0 + unmasked SNaN in an upper lane).
#[test]
fn vra_nan_fixup2_9_dirty_statemap_check_and_fpcr_ioe_trap() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // 9 dirty uppers (ymm0..ymm8), then 256-bit mem vaddps (nan_fixup2) and 128-bit mem vaddps
    // (nan_fixup) using cold operands ymm10..ymm13, then store all 9 dirty uppers back.
    let body256 = "vpaddd %ymm0,%ymm0,%ymm0; vpaddd %ymm0,%ymm1,%ymm1; \
                   vpaddd %ymm0,%ymm2,%ymm2; vpaddd %ymm0,%ymm3,%ymm3; \
                   vpaddd %ymm0,%ymm4,%ymm4; vpaddd %ymm0,%ymm5,%ymm5; \
                   vpaddd %ymm0,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; \
                   vpaddd %ymm0,%ymm8,%ymm8; \
                   vaddps 0x40(%rsi),%ymm10,%ymm11; \
                   vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm1,0x20(%rdi); \
                   vmovdqu %ymm2,0x40(%rdi); vmovdqu %ymm3,0x60(%rdi); \
                   vmovdqu %ymm4,0x80(%rdi); vmovdqu %ymm5,0xa0(%rdi); \
                   vmovdqu %ymm6,0xc0(%rdi); vmovdqu %ymm7,0xe0(%rdi); \
                   vmovdqu %ymm8,0x100(%rdi); vmovdqu %ymm11,0x120(%rdi)";
    let body128 = "vpaddd %ymm0,%ymm0,%ymm0; vpaddd %ymm0,%ymm1,%ymm1; \
                   vpaddd %ymm0,%ymm2,%ymm2; vpaddd %ymm0,%ymm3,%ymm3; \
                   vpaddd %ymm0,%ymm4,%ymm4; vpaddd %ymm0,%ymm5,%ymm5; \
                   vpaddd %ymm0,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; \
                   vpaddd %ymm0,%ymm8,%ymm8; \
                   vaddps 0x40(%rsi),%xmm10,%xmm11; \
                   vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm8,0x20(%rdi); \
                   vmovdqu %ymm11,0x40(%rdi)";

    // Keep mmxr/mmx_lazy false so statemap_check's off-config matches cleanly.
    let cfg = Config {
        vra: true,
        statemap: true,
        ywb: true,
        avxq: AVXQ_ALL,
        nan_defer: false,
        exact_nan: true,
        mmxr: false,
        mmx_lazy: false,
        fp_exceptions: fpx::Switch::On,
        ..Config::default()
    };

    let retries0 = YWB_RETRIES.load(Ordering::Relaxed);
    let sm_r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let sm_c0 = STATEMAP_CHECKED.load(Ordering::Relaxed);
    set_statemap_check(Some(true));

    for (name, src) in [("nan_fixup2_256", body256), ("nan_fixup_128", body128)] {
        let obj = assemble(src);
        for (tag, mxcsr, mem_snan_hi) in [
            ("masked-qnan-snan", 0x1f80u32, false),
            ("ioe-trap-qnan-lo-snan-hi", 0x1f00u32, true),
        ] {
            let mut rng = Rng(0x9a11_f129 ^ mxcsr as u64 ^ src.len() as u64);
            let (mut init, mut data) = mk_state(&mut rng, 0);
            init.mxcsr = mxcsr;
            // Lane 0: QNaN (no IOE on main path for lane 0 alone); upper lanes: SNaN + inf-inf
            // so nan_fixup2 / nan_fixup enters the stub and raises FPCR.IOE when IM=0.
            init.xmm[10] = [0x3f80_0000_7fc0_1234, 0x3f80_0000_3f80_0000];
            init.ymmh[10] = [0x3f80_0000_3f80_0000, 0x7f80_0000_3f80_0000];
            let mem_words: [u32; 8] = if mem_snan_hi {
                // QNaN in lane 0, SNaN in lane 3 (128-bit) and lane 4 (256-bit upper).
                [
                    0x3f80_0000,
                    0x3f80_0000,
                    0x3f80_0000,
                    0x7fa0_0005,
                    0xff90_0003,
                    0x3f80_0000,
                    0xff80_0000,
                    0x3f80_0000,
                ]
            } else {
                [
                    0x7fc0_0007,
                    0xff80_0000,
                    0x7fa0_0001,
                    0x3f80_0000,
                    0xff90_0002,
                    0x7fc0_0099,
                    0xff80_0000,
                    0x3f80_0000,
                ]
            };
            for (k, &w) in mem_words.iter().enumerate() {
                data[0x40 + 4 * k..0x44 + 4 * k].copy_from_slice(&w.to_le_bytes());
            }
            assert_eq_interp(&format!("{name} [{tag}]"), &obj, &init, &data, cfg, true);
        }
    }

    set_statemap_check(None);
    assert_eq!(
        YWB_RETRIES.load(Ordering::Relaxed),
        retries0,
        "YWB_RETRIES increased on 9-dirty nan_fixup2/nan_fixup"
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        sm_r0,
        "STATEMAP_RETRIES increased on 9-dirty nan_fixup2/nan_fixup"
    );
    assert!(
        STATEMAP_CHECKED.load(Ordering::Relaxed) > sm_c0,
        "STATEMAP_CHECKED did not advance"
    );
}

/// Exercise every newly migrated inline VEX form and L3 arm (`Pack`, `Pshufb`, `Phadd`, `Vperm(4)`,
/// `Vpermil(8)`, `P4(ShlE|ShrE|SarE)`, `Movmsk`, `Addsub`, `Cvtpd2dq`, `Vzero`, `maddubs_keep`
/// isolated/mem/adjacent/triple/dest==mul) under `vra=true` against the interpreter.
#[test]
fn vra_migrated_vex_forms_match_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        // L3::Pack (including vd == b aliasing), L3::Pshufb, L3::Phadd
        "vpacksswb %ymm1,%ymm0,%ymm2; vpacksswb %ymm2,%ymm0,%ymm2; \
         vpackssdw %ymm3,%ymm1,%ymm4; vpackssdw %ymm4,%ymm4,%ymm4; \
         vpackuswb %ymm5,%ymm2,%ymm6; vpackuswb 0x40(%rsi),%ymm6,%ymm7; \
         vpshufb %ymm0,%ymm1,%ymm8; vpshufb %ymm8,%ymm8,%ymm8; vpshufb 0x60(%rsi),%ymm3,%ymm9; \
         vphaddw %ymm2,%ymm1,%ymm10; vphaddd %ymm4,%ymm3,%ymm11; \
         vphaddsw %ymm6,%ymm5,%ymm12; vphsubw %ymm8,%ymm7,%ymm13; \
         vphsubd %ymm10,%ymm9,%ymm14; vphsubsw 0x80(%rsi),%ymm11,%ymm15",
        // Vperm(4) reg+mem + aliasing (dn==vreg, dn==src), Vpermil(8) by vector reg+mem
        "vpermd %ymm1,%ymm0,%ymm2; vpermd %ymm3,%ymm2,%ymm2; vpermd %ymm4,%ymm5,%ymm4; \
         vpermps 0x40(%rsi),%ymm6,%ymm7; vpermd 0x60(%rsi),%ymm7,%ymm7; \
         vpermilpd %ymm1,%ymm0,%ymm8; vpermilpd %ymm8,%ymm8,%ymm8; \
         vpermilpd 0x80(%rsi),%ymm3,%ymm9; vpermilpd %xmm4,%xmm5,%xmm10",
        // P4 variable shifts (ShlE, ShrE, SarE) reg+mem, Movmsk, Addsub, Cvtpd2dq, Vzero
        "vpsllvd %ymm1,%ymm0,%ymm2; vpsllvq 0x40(%rsi),%ymm2,%ymm3; \
         vpsrlvd %ymm4,%ymm3,%ymm5; vpsrlvq 0x60(%rsi),%ymm5,%ymm6; \
         vpsravd %ymm7,%ymm6,%ymm8; vpsravd 0x80(%rsi),%ymm8,%ymm9; \
         vmovmskps %ymm2,%eax; vmovmskpd %ymm3,%ecx; \
         vaddsubps %ymm5,%ymm6,%ymm10; vaddsubpd 0xa0(%rsi),%ymm8,%ymm11; \
         vcvttpd2dq %ymm11,%xmm12; vcvtpd2dq %ymm10,%xmm13; \
         vzeroupper; vpaddd %ymm0,%ymm1,%ymm14",
        // maddubs_keep: isolated reg, memory source, adjacent pair, triple, 128->256, 256->128, dest==mul
        "vpmaddubsw %ymm7,%ymm0,%ymm1; vpaddw %ymm1,%ymm1,%ymm1; \
         vpmaddubsw 0x40(%rsi),%ymm2,%ymm3; \
         vpmaddubsw %ymm7,%ymm4,%ymm5; vpmaddubsw %ymm7,%ymm6,%ymm8; vpmaddubsw %ymm7,%ymm9,%ymm10; \
         vpmaddubsw %xmm11,%xmm0,%xmm12; vpmaddubsw %ymm11,%ymm1,%ymm13; \
         vpmaddubsw %ymm11,%ymm2,%ymm11; vpmaddubsw %xmm11,%xmm3,%xmm14",
    ];
    let cfg = Config {
        vra: true,
        statemap: true,
        ywb: true,
        avxq: AVXQ_ALL,
        native_forms: true,
        maddubs_keep: true,
        shuf_single: true,
        ..Config::default().with_levers("every").expect("every")
    };
    for (bi, body) in bodies.iter().enumerate() {
        let obj = assemble(body);
        for seed in 1..=4u64 {
            let mut rng = Rng((seed * 0xd1b5_4a32) ^ bi as u64);
            let (init, data) = mk_state(&mut rng, 4);
            assert_eq_interp(
                &format!("vra-migrated body#{bi} seed {seed}"),
                &obj,
                &init,
                &data,
                cfg,
                false,
            );
        }
    }
}
